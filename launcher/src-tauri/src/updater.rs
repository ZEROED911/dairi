use std::{
    cmp::Ordering,
    fs::{self, File},
    io::{Read, Seek, Write},
    path::{Component, Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter};
use tempfile::NamedTempFile;
use zip::ZipArchive;

pub const ASSET_NAME: &str = "dairi-win64.zip";
pub const CHECKSUMS_NAME: &str = "SHA256SUMS.txt";
pub const CURRENT_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Official DAIRI GitHub Releases endpoint (no third-party mirror or foreign fallbacks).
pub const LATEST_RELEASE_URL: &str =
    "https://api.github.com/repos/ZEROED911/dairi/releases/latest";
pub const REPO_RELEASES_URL: &str = "https://github.com/ZEROED911/dairi/releases";
pub const GITHUB_SOURCE: &str = "GitHub (ZEROED911/dairi)";

const MAX_RELEASE_ARCHIVE: u64 = 256 * 1024 * 1024;
const MAX_RELEASE_MEMBER: u64 = 128 * 1024 * 1024;
const CHECK_TIMEOUT: Duration = Duration::from_secs(10);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub update_available: bool,
    pub release_name: String,
    pub release_url: String,
    pub notes: String,
    pub asset_url: Option<String>,
    pub asset_size: Option<u64>,
    pub checksums_url: Option<String>,
    pub source: String,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProgress {
    pub stage: String,
    pub message: String,
    pub bytes: u64,
    pub total: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct GitHubRelease {
    tag_name: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    html_url: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<GitHubAsset>,
}

#[derive(Debug, Deserialize)]
struct GitHubAsset {
    name: String,
    browser_download_url: String,
    #[serde(default)]
    size: Option<u64>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct SemVer {
    major: u64,
    minor: u64,
    patch: u64,
    pre: String,
}

impl Ord for SemVer {
    fn cmp(&self, other: &Self) -> Ordering {
        (self.major, self.minor, self.patch)
            .cmp(&(other.major, other.minor, other.patch))
            .then_with(|| match (self.pre.is_empty(), other.pre.is_empty()) {
                (true, true) => Ordering::Equal,
                (true, false) => Ordering::Greater,
                (false, true) => Ordering::Less,
                (false, false) => compare_prerelease(&self.pre, &other.pre),
            })
    }
}

/// Orders two non-empty pre-release strings by SemVer 2.0.0 rule 11.4.
fn compare_prerelease(a: &str, b: &str) -> Ordering {
    let mut left = a.split('.');
    let mut right = b.split('.');
    loop {
        match (left.next(), right.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => {
                let ord = compare_identifier(x, y);
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

fn compare_identifier(a: &str, b: &str) -> Ordering {
    let numeric = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    match (numeric(a), numeric(b)) {
        (true, true) => {
            let x = a.trim_start_matches('0');
            let y = b.trim_start_matches('0');
            x.len()
                .cmp(&y.len())
                .then_with(|| x.cmp(y))
                .then_with(|| a.cmp(b))
        }
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => a.cmp(b),
    }
}

impl PartialOrd for SemVer {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

fn parse_semver(raw: &str) -> Option<SemVer> {
    let trimmed = raw.trim();
    let stripped = trimmed
        .strip_prefix('v')
        .or_else(|| trimmed.strip_prefix('V'))
        .unwrap_or(trimmed);
    let stripped = stripped.split_once('+').map_or(stripped, |(v, _)| v);
    let (core, pre) = match stripped.split_once('-') {
        Some((c, p)) => (c, p.to_owned()),
        None => (stripped, String::new()),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(SemVer {
        major,
        minor,
        patch,
        pre,
    })
}

pub fn is_newer(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    }
}

fn parse_checksum(contents: &str, filename: &str) -> Option<String> {
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let hash = parts.next()?;
        let name = parts.next().unwrap_or("").trim_start_matches('*');
        if hash.len() == 64
            && hash.bytes().all(|b| b.is_ascii_hexdigit())
            && (name.eq_ignore_ascii_case(filename)
                || Path::new(name)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.eq_ignore_ascii_case(filename)))
        {
            return Some(hash.to_ascii_lowercase());
        }
    }
    None
}

/// Ensures update downloads only originate from trusted GitHub release hosts for `ZEROED911/dairi`.
fn is_trusted_release_url(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    let host = rest.split('/').next().unwrap_or("").to_ascii_lowercase();
    if host == "github.com" {
        return rest
            .to_ascii_lowercase()
            .starts_with("github.com/zeroed911/dairi/");
    }
    matches!(
        host.as_str(),
        "objects.githubusercontent.com" | "release-assets.githubusercontent.com"
    )
}

/// Remove any `.old` / `.new` launcher artifact left behind by a previous self-update.
pub fn cleanup_old_launcher() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let old = append_suffix(&exe, ".old");
    if old.is_file() {
        let _ = fs::remove_file(&old);
    }
    let staged = append_suffix(&exe, ".new");
    if staged.is_file() {
        let _ = fs::remove_file(&staged);
    }
}

fn append_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

fn up_to_date_info(notes: impl Into<String>) -> UpdateInfo {
    UpdateInfo {
        current_version: CURRENT_VERSION.to_owned(),
        latest_version: CURRENT_VERSION.to_owned(),
        update_available: false,
        release_name: format!("DAIRI v{CURRENT_VERSION}"),
        release_url: REPO_RELEASES_URL.to_owned(),
        notes: notes.into(),
        asset_url: None,
        asset_size: None,
        checksums_url: None,
        source: GITHUB_SOURCE.to_owned(),
    }
}

fn http_client(timeout: Duration) -> Result<Client> {
    Client::builder()
        .timeout(timeout)
        .user_agent(format!("DAIRI-Launcher/{CURRENT_VERSION}"))
        .build()
        .context("Initializing HTTPS update client")
}

fn interpret_release_response(status: u16, body: &str) -> Result<UpdateInfo> {
    if status == 404 {
        return Ok(up_to_date_info(
            "Up to date — no public release published yet.",
        ));
    }
    if !(200..300).contains(&status) {
        return Ok(up_to_date_info(format!(
            "Up to date (GitHub returned HTTP {status})."
        )));
    }
    let release: GitHubRelease =
        serde_json::from_str(body).context("Parsing GitHub release JSON")?;
    let latest_version = release
        .tag_name
        .trim()
        .trim_start_matches(['v', 'V'])
        .to_owned();
    let asset = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(ASSET_NAME))
        .filter(|a| is_trusted_release_url(&a.browser_download_url));
    let checksums = release
        .assets
        .iter()
        .find(|a| a.name.eq_ignore_ascii_case(CHECKSUMS_NAME))
        .filter(|a| is_trusted_release_url(&a.browser_download_url));
    let update_available = is_newer(CURRENT_VERSION, &latest_version) && asset.is_some();
    Ok(UpdateInfo {
        current_version: CURRENT_VERSION.to_owned(),
        latest_version: if latest_version.is_empty() {
            CURRENT_VERSION.to_owned()
        } else {
            latest_version
        },
        update_available,
        release_name: release
            .name
            .filter(|n| !n.trim().is_empty())
            .unwrap_or_else(|| format!("DAIRI {}", release.tag_name.trim())),
        release_url: release
            .html_url
            .filter(|u| u.starts_with("https://github.com/ZEROED911/dairi"))
            .unwrap_or_else(|| REPO_RELEASES_URL.to_owned()),
        notes: if update_available {
            release.body.unwrap_or_default()
        } else {
            "Up to date.".to_owned()
        },
        asset_url: asset.map(|a| a.browser_download_url.clone()),
        asset_size: asset.and_then(|a| a.size),
        checksums_url: checksums.map(|a| a.browser_download_url.clone()),
        source: GITHUB_SOURCE.to_owned(),
    })
}

fn check_endpoint(url: &str) -> Result<UpdateInfo> {
    let client = match http_client(CHECK_TIMEOUT) {
        Ok(c) => c,
        Err(_) => return Ok(up_to_date_info("Up to date — update check unavailable.")),
    };
    let response = match client
        .get(url)
        .header("Accept", "application/vnd.github+json")
        .send()
    {
        Ok(resp) => resp,
        Err(_) => {
            return Ok(up_to_date_info(
                "Up to date — could not reach ZEROED911/dairi (offline).",
            ));
        }
    };
    let status = response.status().as_u16();
    let body = response.text().unwrap_or_default();
    match interpret_release_response(status, &body) {
        Ok(info) => Ok(info),
        Err(_) => Ok(up_to_date_info(
            "Up to date — release metadata unavailable.",
        )),
    }
}

/// Checks `https://api.github.com/repos/ZEROED911/dairi/releases/latest` safely.
/// Handles 404 (no published release yet) and offline errors gracefully without failing.
pub fn check() -> Result<UpdateInfo> {
    check_endpoint(LATEST_RELEASE_URL)
}

/// Relative path allowed to be extracted from a DAIRI release archive.
/// Never touches `data/`, `cache/`, `mods/`, runtime DLL folders, `launcher-config.json`, or game files.
fn allowed_release_entry(raw: &str) -> Option<PathBuf> {
    let normalized = raw.replace('\\', "/");
    let trimmed = normalized.trim_start_matches("./");
    if trimmed.is_empty() || trimmed.ends_with('/') {
        return None;
    }
    let path = Path::new(trimmed);
    let mut clean = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::Normal(part) => clean.push(part),
            _ => return None,
        }
    }
    let mut iter = clean.components();
    let first = iter.next()?.as_os_str().to_str()?;
    let second = iter.next();
    match (first, second) {
        (
            "dairi.exe" | "larp.exe" | "dairi-launcher.exe" | "LICENSE" | "README.md"
            | "CHANGELOG.md",
            None,
        ) => Some(clean),
        ("scripts" | "licenses" | "shader-replace", Some(_)) => Some(clean),
        _ => None,
    }
}

fn write_atomic_file(dest: &Path, bytes: &[u8]) -> Result<()> {
    let parent = dest
        .parent()
        .context("Missing destination parent directory")?;
    fs::create_dir_all(parent)
        .with_context(|| format!("Creating folder {}", parent.display()))?;
    let mut temp = NamedTempFile::new_in(parent)
        .with_context(|| format!("Creating temp file in {}", parent.display()))?;
    temp.write_all(bytes)
        .with_context(|| format!("Writing {}", dest.display()))?;
    temp.flush()?;
    match temp.persist(dest) {
        Ok(_) => Ok(()),
        Err(err) => {
            let file = err.file;
            if dest.exists() {
                fs::remove_file(dest).with_context(|| {
                    format!(
                        "Could not replace {} — close DAIRI / the game before updating",
                        dest.display()
                    )
                })?;
            }
            file.persist(dest)
                .map(|_| ())
                .map_err(|e| anyhow!("Replacing {}: {}", dest.display(), e.error))
        }
    }
}

/// Extract validated payload entries from `archive_file` into `install_dir`.
/// Returns any new `dairi-launcher.exe` bytes separately so the caller can perform
/// self-replacement only after every non-launcher file (including `dairi.exe`) succeeds.
fn apply_archive(archive_file: File, install_dir: &Path) -> Result<(Option<Vec<u8>>, bool)> {
    let mut archive = ZipArchive::new(archive_file).context("Opening downloaded ZIP archive")?;
    let mut entries: Vec<(PathBuf, Vec<u8>)> = Vec::new();
    let mut launcher_bytes: Option<Vec<u8>> = None;
    let mut installed_dairi_exe = false;

    for i in 0..archive.len() {
        let mut member = archive.by_index(i).context("Reading ZIP entry")?;
        if member.is_dir() {
            continue;
        }
        let Some(rel) = allowed_release_entry(member.name()) else {
            continue;
        };
        ensure!(
            member.size() <= MAX_RELEASE_MEMBER,
            "Archive member {} exceeds size limit",
            rel.display()
        );
        let mut bytes = Vec::with_capacity(member.size().min(MAX_RELEASE_MEMBER) as usize);
        member
            .by_ref()
            .take(MAX_RELEASE_MEMBER + 1)
            .read_to_end(&mut bytes)
            .with_context(|| format!("Extracting {}", rel.display()))?;
        ensure!(
            bytes.len() as u64 <= MAX_RELEASE_MEMBER,
            "Archive member {} exceeded size limit",
            rel.display()
        );
        if rel == Path::new("dairi.exe")
            || rel == Path::new("larp.exe")
            || rel == Path::new("dairi-launcher.exe")
        {
            ensure!(
                !bytes.is_empty(),
                "Empty executable in update: {}",
                rel.display()
            );
        }
        if rel == Path::new("dairi-launcher.exe") {
            launcher_bytes = Some(bytes);
        } else {
            if rel == Path::new("dairi.exe") {
                installed_dairi_exe = true;
            }
            entries.push((rel, bytes));
        }
    }

    ensure!(
        installed_dairi_exe || entries.iter().any(|(path, _)| path == Path::new("larp.exe")),
        "Downloaded release archive is missing the core executable"
    );
    ensure!(
        !installed_dairi_exe || launcher_bytes.is_some(),
        "Downloaded DAIRI release is missing dairi-launcher.exe"
    );

    let core = if installed_dairi_exe {
        "dairi.exe"
    } else {
        "larp.exe"
    };
    entries.sort_by_key(|(rel, _)| rel != Path::new(core));

    let mut new_shader_files = std::collections::HashSet::new();
    for (rel, bytes) in entries {
        if let Ok(inner) = rel.strip_prefix("shader-replace") {
            if let Some(name) = inner.file_name().map(|name| name.to_ascii_lowercase())
                && name.to_str().is_some_and(crate::pcsetup::release_shader_name)
            {
                new_shader_files.insert(name);
            }
        }
        let dest = install_dir.join(&rel);
        write_atomic_file(&dest, &bytes)?;
    }
    if !new_shader_files.is_empty() {
        let shader_dir = install_dir.join("shader-replace");
        if let Ok(read_dir) = fs::read_dir(&shader_dir) {
            for entry in read_dir.flatten() {
                let path = entry.path();
                let name = entry.file_name().to_ascii_lowercase();
                if path.is_file()
                    && name.to_str().is_some_and(crate::pcsetup::release_shader_name)
                    && !new_shader_files.contains(&name)
                {
                    let _ = fs::remove_file(&path);
                }
            }
        }
    }

    Ok((launcher_bytes, installed_dairi_exe))
}

fn emit_progress(app: &AppHandle, stage: &str, message: impl Into<String>, bytes: u64, total: Option<u64>) {
    let _ = app.emit(
        "update-progress",
        UpdateProgress {
            stage: stage.to_owned(),
            message: message.into(),
            bytes,
            total,
        },
    );
}

/// Downloads, SHA-256 verifies, and installs the latest release from `ZEROED911/dairi`,
/// then replaces and restarts `dairi-launcher.exe`.
pub fn install_and_restart(app: &AppHandle, base: &Path, core_exe: &Path) -> Result<UpdateInfo> {
    let info = check()?;
    ensure!(
        info.update_available,
        "DAIRI v{CURRENT_VERSION} is already up to date."
    );
    let asset_url = info
        .asset_url
        .as_deref()
        .filter(|u| is_trusted_release_url(u))
        .context("Release is missing a verified dairi-win64.zip download URL")?;
    let checksums_url = info
        .checksums_url
        .as_deref()
        .filter(|u| is_trusted_release_url(u))
        .context("Release is missing SHA256SUMS.txt; refusing unverified update")?;

    let install_dir = core_exe
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(base);

    emit_progress(
        app,
        "checksums",
        format!("Fetching checksums for v{}…", info.latest_version),
        0,
        None,
    );
    let client = http_client(DOWNLOAD_TIMEOUT)?;
    let sums_resp = client
        .get(checksums_url)
        .send()
        .context("Downloading SHA256SUMS.txt")?;
    ensure!(
        sums_resp.status().is_success(),
        "SHA256SUMS.txt download returned HTTP {}",
        sums_resp.status().as_u16()
    );
    let sums_text = sums_resp.text().context("Reading SHA256SUMS.txt")?;
    let expected_hash = parse_checksum(&sums_text, ASSET_NAME)
        .context("SHA256SUMS.txt does not contain a valid SHA-256 entry for dairi-win64.zip")?;

    emit_progress(
        app,
        "download",
        format!("Downloading DAIRI v{}…", info.latest_version),
        0,
        info.asset_size,
    );
    let mut resp = client
        .get(asset_url)
        .send()
        .context("Downloading dairi-win64.zip")?;
    ensure!(
        resp.status().is_success(),
        "Release archive download returned HTTP {}",
        resp.status().as_u16()
    );
    let total = resp.content_length().or(info.asset_size);
    if let Some(len) = total {
        ensure!(
            len <= MAX_RELEASE_ARCHIVE,
            "Update archive exceeds size limit"
        );
    }

    let mut temp = NamedTempFile::new_in(install_dir)
        .with_context(|| format!("Creating temporary archive in {}", install_dir.display()))?;
    let mut hasher = Sha256::new();
    let mut downloaded = 0u64;
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = resp.read(&mut buf).context("Reading release archive")?;
        if n == 0 {
            break;
        }
        downloaded += n as u64;
        ensure!(
            downloaded <= MAX_RELEASE_ARCHIVE,
            "Update archive exceeded size limit"
        );
        hasher.update(&buf[..n]);
        temp.write_all(&buf[..n])
            .context("Writing release archive")?;
        emit_progress(
            app,
            "download",
            format!("Downloading DAIRI v{}…", info.latest_version),
            downloaded,
            total,
        );
    }
    temp.flush()?;
    let actual_hash = format!("{:x}", hasher.finalize());
    ensure!(
        actual_hash.eq_ignore_ascii_case(&expected_hash),
        "SHA-256 mismatch for {ASSET_NAME}. Expected {expected_hash}, received {actual_hash}"
    );

    emit_progress(
        app,
        "install",
        format!("Installing DAIRI v{}…", info.latest_version),
        downloaded,
        total,
    );
    let mut archive_file = temp.reopen().context("Reopening downloaded archive")?;
    archive_file.rewind()?;
    let (launcher_bytes, _) = apply_archive(archive_file, install_dir)?;

    if let Some(bytes) = launcher_bytes {
        let current_exe = std::env::current_exe().context("Locating current launcher executable")?;
        let old_exe = append_suffix(&current_exe, ".old");
        let staged_exe = append_suffix(&current_exe, ".new");
        write_atomic_file(&staged_exe, &bytes)?;
        if old_exe.is_file() {
            let _ = fs::remove_file(&old_exe);
        }
        fs::rename(&current_exe, &old_exe)
            .context("Moving current launcher executable aside for update")?;
        if let Err(err) = fs::rename(&staged_exe, &current_exe) {
            let _ = fs::rename(&old_exe, &current_exe);
            bail!("Activating updated launcher executable: {err}");
        }
        emit_progress(
            app,
            "restart",
            format!("Updated to v{} — restarting DAIRI…", info.latest_version),
            downloaded,
            total,
        );
        let _ = crate::process::command(&current_exe).spawn();
        app.exit(0);
    }

    Ok(info)
}

#[cfg(test)]
mod tests {
    use std::net::TcpListener;
    use std::thread;

    use super::*;
    use zip::write::SimpleFileOptions;

    fn serve_once(status_line: &str, body: &str) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let response = format!(
            "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        );
        thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req = [0u8; 1024];
                let _ = stream.read(&mut req);
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
        });
        format!("http://{addr}/repos/ZEROED911/dairi/releases/latest")
    }

    #[test]
    fn endpoint_targets_zeroed911_dairi_only() {
        assert_eq!(
            LATEST_RELEASE_URL,
            "https://api.github.com/repos/ZEROED911/dairi/releases/latest"
        );
        for url in [LATEST_RELEASE_URL, REPO_RELEASES_URL, GITHUB_SOURCE] {
            let lower = url.to_ascii_lowercase();
            assert!(!lower.contains("skuza"));
            assert!(!lower.contains("vodka"));
            assert!(!lower.contains("gtahub"));
        }
        assert!(is_trusted_release_url(
            "https://github.com/ZEROED911/dairi/releases/download/v0.6.4/dairi-win64.zip"
        ));
        assert!(is_trusted_release_url(
            "https://objects.githubusercontent.com/github-production-release-asset/dairi.zip"
        ));
        assert!(!is_trusted_release_url(
            "https://github.com/skuza-oss/vodka/releases/download/v0.7.0/vodka-win64.zip"
        ));
        assert!(!is_trusted_release_url(
            "http://github.com/ZEROED911/dairi/releases/download/v0.6.4/dairi-win64.zip"
        ));
    }

    #[test]
    fn handles_404_and_no_release_gracefully() {
        let direct = interpret_release_response(404, r#"{"message":"Not Found"}"#).unwrap();
        assert!(!direct.update_available);
        assert_eq!(direct.current_version, CURRENT_VERSION);
        assert_eq!(direct.latest_version, CURRENT_VERSION);
        assert_eq!(direct.source, GITHUB_SOURCE);
        assert!(direct.notes.to_ascii_lowercase().contains("up to date"));

        let url = serve_once("404 Not Found", r#"{"message":"Not Found"}"#);
        let live = check_endpoint(&url).unwrap();
        assert!(!live.update_available);
        assert_eq!(live.latest_version, CURRENT_VERSION);
        assert!(live.asset_url.is_none());
    }

    #[test]
    fn parses_github_200_release_payload_and_assets() {
        let body = r#"{
            "tag_name": "v9.9.9",
            "name": "DAIRI v9.9.9",
            "html_url": "https://github.com/ZEROED911/dairi/releases/tag/v9.9.9",
            "body": "Release notes",
            "assets": [
                {
                    "name": "dairi-win64.zip",
                    "browser_download_url": "https://github.com/ZEROED911/dairi/releases/download/v9.9.9/dairi-win64.zip",
                    "size": 123456
                },
                {
                    "name": "SHA256SUMS.txt",
                    "browser_download_url": "https://github.com/ZEROED911/dairi/releases/download/v9.9.9/SHA256SUMS.txt",
                    "size": 128
                }
            ]
        }"#;
        let url = serve_once("200 OK", body);
        let info = check_endpoint(&url).unwrap();
        assert!(info.update_available);
        assert_eq!(info.latest_version, "9.9.9");
        assert_eq!(info.release_name, "DAIRI v9.9.9");
        assert_eq!(
            info.asset_url.as_deref(),
            Some("https://github.com/ZEROED911/dairi/releases/download/v9.9.9/dairi-win64.zip")
        );
        assert_eq!(
            info.checksums_url.as_deref(),
            Some("https://github.com/ZEROED911/dairi/releases/download/v9.9.9/SHA256SUMS.txt")
        );
    }

    #[test]
    fn semver_ordering_handles_v_prefix_and_prereleases() {
        assert!(is_newer("0.1.1", "0.2.0"));
        assert!(is_newer("0.1.1", "v0.2.0"));
        assert!(is_newer("0.2.9", "0.2.10"));
        assert!(is_newer("0.2.0-beta.1", "0.2.0"));
        assert!(!is_newer("0.2.0", "0.2.0"));
        assert!(!is_newer("0.2.0", "0.1.9"));
        assert!(!is_newer("0.2.0", "0.2.0-rc.1"));
        assert!(!is_newer("0.2.0", "not-a-version"));
    }

    #[test]
    fn prerelease_numbers_compare_by_value() {
        assert!(is_newer("0.6.0-beta.2", "0.6.0-beta.10"));
        assert!(!is_newer("0.6.0-beta.10", "0.6.0-beta.2"));
        assert!(is_newer("0.6.0-rc.9", "0.6.0-rc.11"));
        assert!(is_newer("1.0.0-1", "1.0.0-2"));
        assert!(is_newer("1.0.0-9", "1.0.0-10"));
        assert!(!is_newer("0.6.0-beta.10", "0.6.0-beta.10"));
        assert!(is_newer(
            "1.0.0-alpha.99999999999999999999998",
            "1.0.0-alpha.99999999999999999999999"
        ));
    }

    #[test]
    fn prerelease_ordering_follows_semver_spec_example() {
        let chain = [
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
        ];
        for (i, older) in chain.iter().enumerate() {
            for newer in &chain[i + 1..] {
                assert!(
                    is_newer(older, newer),
                    "{newer} should be newer than {older}"
                );
                assert!(
                    !is_newer(newer, older),
                    "{older} should not be newer than {newer}"
                );
            }
        }
    }

    #[test]
    fn build_metadata_is_ignored_for_ordering() {
        assert!(!is_newer("0.6.0", "0.6.0+build.5"));
        assert!(!is_newer("0.6.0+build.5", "0.6.0"));
        assert!(is_newer("0.6.0-beta.2+abc", "0.6.0-beta.10+abc"));
        assert!(is_newer("0.5.5+win64", "v0.6.0"));
    }

    #[test]
    fn parses_sha256sums_lines() {
        let hash = "6d8e088e9e26c112fccf49f4655b974637f537947412da59fe8942ec71a720ae";
        let text = format!("# release sums\n{hash}  dairi-win64.zip\n");
        assert_eq!(parse_checksum(&text, ASSET_NAME).as_deref(), Some(hash));
        let star = format!("{} *dist/dairi-win64.zip\n", hash.to_uppercase());
        assert_eq!(parse_checksum(&star, ASSET_NAME).as_deref(), Some(hash));
        assert_eq!(parse_checksum("badhash  dairi-win64.zip", ASSET_NAME), None);
    }

    #[test]
    fn incomplete_release_does_not_touch_installed_files() {
        for (core, launcher) in [
            (None, Some("launcher")),
            (Some(""), Some("launcher")),
            (Some("new"), Some("")),
            (Some("new"), None),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let exe = dir.path().join("dairi.exe");
            let readme = dir.path().join("README.md");
            fs::write(&exe, b"installed").unwrap();
            fs::write(&readme, b"original").unwrap();
            let zip = tempfile::tempfile().unwrap();
            let mut writer = zip::ZipWriter::new(zip);
            let options = SimpleFileOptions::default();
            writer.start_file("README.md", options).unwrap();
            writer.write_all(b"update").unwrap();
            if let Some(bytes) = launcher {
                writer.start_file("dairi-launcher.exe", options).unwrap();
                writer.write_all(bytes.as_bytes()).unwrap();
            }
            if let Some(bytes) = core {
                writer.start_file("dairi.exe", options).unwrap();
                writer.write_all(bytes.as_bytes()).unwrap();
            }
            assert!(apply_archive(writer.finish().unwrap(), dir.path()).is_err());
            assert_eq!(fs::read(&exe).unwrap(), b"installed");
            assert_eq!(fs::read(&readme).unwrap(), b"original");
        }
    }

    #[test]
    fn legacy_core_archive_still_installs() {
        let dir = tempfile::tempdir().unwrap();
        let mut writer = zip::ZipWriter::new(tempfile::tempfile().unwrap());
        writer
            .start_file("larp.exe", SimpleFileOptions::default())
            .unwrap();
        writer.write_all(b"legacy").unwrap();
        let (launcher, migrated) = apply_archive(writer.finish().unwrap(), dir.path()).unwrap();
        assert!(launcher.is_none() && !migrated);
        assert_eq!(fs::read(dir.path().join("larp.exe")).unwrap(), b"legacy");
    }

    #[test]
    fn archive_extraction_updates_release_files_and_preserves_user_data() {
        let dir = tempfile::tempdir().unwrap();
        let shaders = dir.path().join("shader-replace");
        fs::create_dir(&shaders).unwrap();
        let retired = [
            "adc5c689b0552cc2.mesh.dxil",
            "adc5c689b0552cc2.mesh.views",
            "adc5c689b0552cc2.mesh.interface",
        ];
        let custom = [
            "notes.txt",
            "custom.dxil",
            "0123456789abcdef.pixel.dxil.bak",
            "not-a-valid-hash.pixel.dxil",
        ];
        for name in retired.into_iter().chain(custom) {
            fs::write(shaders.join(name), b"old").unwrap();
        }
        let data_dir = dir.path().join("data");
        fs::create_dir_all(&data_dir).unwrap();
        let save_file = data_dir.join("settings.ini");
        fs::write(&save_file, b"heat_haze=off\n").unwrap();

        let zip_path = dir.path().join("release.zip");
        {
            let f = File::create(&zip_path).unwrap();
            let mut zw = zip::ZipWriter::new(f);
            let opts = SimpleFileOptions::default();
            zw.start_file("dairi.exe", opts).unwrap();
            zw.write_all(b"NEW-DAIRI-CORE").unwrap();
            zw.start_file("dairi-launcher.exe", opts).unwrap();
            zw.write_all(b"NEW-LAUNCHER").unwrap();
            zw.start_file("shader-replace/0123456789abcdef.pixel.dxil", opts)
                .unwrap();
            zw.write_all(b"SHADER").unwrap();
            zw.start_file("../escape.txt", opts).unwrap();
            zw.write_all(b"NOPE").unwrap();
            zw.start_file("data/settings.ini", opts).unwrap();
            zw.write_all(b"OVERWRITE").unwrap();
            zw.finish().unwrap();
        }

        let (launcher, installed_dairi) =
            apply_archive(File::open(&zip_path).unwrap(), dir.path()).unwrap();
        assert!(installed_dairi);
        assert_eq!(launcher.as_deref(), Some(b"NEW-LAUNCHER".as_slice()));
        assert_eq!(
            fs::read(dir.path().join("dairi.exe")).unwrap(),
            b"NEW-DAIRI-CORE"
        );
        assert_eq!(
            fs::read(dir.path().join("shader-replace/0123456789abcdef.pixel.dxil")).unwrap(),
            b"SHADER"
        );
        for name in custom {
            assert_eq!(fs::read(shaders.join(name)).unwrap(), b"old", "{name}");
        }
        for name in retired {
            assert!(!shaders.join(name).exists(), "{name}");
        }
        assert_eq!(fs::read(&save_file).unwrap(), b"heat_haze=off\n");
        assert!(!dir.path().parent().unwrap().join("escape.txt").exists());
    }
}
