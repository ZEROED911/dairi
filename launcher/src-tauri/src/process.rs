use std::{
    fs::{self, File, OpenOptions},
    io::{BufRead, BufReader, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Child, Command, ExitStatus, Stdio},
    sync::{Arc, Mutex, mpsc},
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};

use crate::{
    config::{self, Config, GAME_EXE},
    settings::{self, DEFAULT, SETTINGS, Values},
};

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
    Play,
    Shaders,
    Profile,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Play => "Play",
            Self::Shaders => "Prepare Shaders",
            Self::Profile => "NVIDIA Shader Profile",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CrashReport {
    pub category: String,
    pub title: String,
    pub summary: String,
    pub suggestion: String,
    pub exit_code: String,
    pub sanitized_report: String,
    pub culprit_module: Option<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct Status {
    kind: Kind,
    active: bool,
    message: String,
    done: Option<u64>,
    total: Option<u64>,
    /// Seconds left of the title's pipelines while it is held, by its rate.
    eta_s: Option<u64>,
    failed: bool,
    crash_report: Option<CrashReport>,
}

#[derive(Serialize, Clone)]
pub struct Line {
    pub source: &'static str,
    pub text: String,
}

#[derive(Default)]
struct Active {
    kind: Option<Kind>,
    child: Option<Child>,
    cancelled: bool,
}

#[derive(Clone, Default)]
pub struct Runner {
    active: Arc<Mutex<Active>>,
}

/// How long a game asked to close has before it is ended outright: its
/// own end takes the title's suspend (1 s at most), its saves (3 s at
/// most) and the pipeline list's last write.
const CLOSE_GRACE: Duration = Duration::from_secs(15);

/// Ends the game `pid` if it is still the one running `grace` from now;
/// returns as soon as it has ended or another run has replaced it.
fn end_after_grace(active: &Mutex<Active>, pid: u32, grace: Duration) {
    let deadline = Instant::now() + grace;
    loop {
        {
            let mut active = active.lock().unwrap();
            let Some(child) = active.child.as_mut().filter(|c| c.id() == pid) else {
                return;
            };
            if !matches!(child.try_wait(), Ok(None)) {
                return;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                return;
            }
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// Sends the close command (`WM_SYSCOMMAND` `SC_CLOSE`, what the close
/// button and Alt+F4 send) to the game's windows that the layer took over
/// (they carry its `larp.wndproc` property): the layer ends the title
/// from there. Whether one was sent.
#[cfg(windows)]
fn ask_game_to_close(pid: u32) -> bool {
    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumWindows, GetPropW, GetWindowThreadProcessId, PostMessageW, SC_CLOSE, WM_SYSCOMMAND,
    };
    use windows::core::{BOOL, w};

    struct Ask {
        pid: u32,
        sent: bool,
    }
    extern "system" fn each(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` is the `Ask` below, alive for the whole enumeration.
        let ask = unsafe { &mut *(lparam.0 as *mut Ask) };
        let mut owner = 0;
        // SAFETY: a window handle the system enumerated; `owner` is ours.
        unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner)) };
        // SAFETY: a property query of an enumerated window; nothing is read
        // through the handle it returns.
        if owner == ask.pid && !unsafe { GetPropW(hwnd, w!("larp.wndproc")) }.is_invalid() {
            // SAFETY: posts a message; nothing is passed by pointer.
            ask.sent |= unsafe { PostMessageW(Some(hwnd), WM_SYSCOMMAND, WPARAM(SC_CLOSE as usize), LPARAM(0)) }.is_ok();
        }
        BOOL(1)
    }
    let mut ask = Ask { pid, sent: false };
    // SAFETY: `each` reads `ask` only during this call.
    let _ = unsafe { EnumWindows(Some(each), LPARAM(&raw mut ask as isize)) };
    ask.sent
}

#[cfg(not(windows))]
fn ask_game_to_close(_pid: u32) -> bool {
    false
}

pub fn command(path: impl AsRef<std::ffi::OsStr>) -> Command {
    let mut command = Command::new(path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    command
}

fn ps_single_quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', "''"))
}

/// A declined UAC prompt exits 1223 (ERROR_CANCELLED), not `exit $null` (0).
#[cfg(windows)]
pub(crate) fn run_nvprofile_elevated(exe: &Path, root: &Path) -> bool {
    run_nvprofile_elevated_with(exe, root, "'nvprofile'")
}

/// [`run_nvprofile_elevated`] with PowerShell's `-ArgumentList` as given.
#[cfg(windows)]
fn run_nvprofile_elevated_with(exe: &Path, root: &Path, arguments: &str) -> bool {
    let script = format!(
        "try {{ $p = Start-Process -FilePath {} -ArgumentList {arguments} -WorkingDirectory {} -Verb RunAs -WindowStyle Hidden -Wait -PassThru -ErrorAction Stop }} catch {{ exit 1223 }}; if (-not $p) {{ exit 1223 }}; exit $p.ExitCode",
        ps_single_quote(&exe.to_string_lossy()),
        ps_single_quote(&root.to_string_lossy()),
    );
    command("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-Command", &script])
        .status()
        .is_ok_and(|s| s.success() || s.code() == Some(3))
}

#[cfg(not(windows))]
pub(crate) fn run_nvprofile_elevated(_exe: &Path, _root: &Path) -> bool {
    false
}

#[cfg(not(windows))]
fn run_nvprofile_elevated_with(_exe: &Path, _root: &Path, _arguments: &str) -> bool {
    false
}

/// Warns in the launcher console before Play / Prepare Shaders when foreign
/// files (such as Victory/ReVictory or LarpCity shader packs) are mixed into
/// VODKA's `shader-replace/` folder.
fn warn_foreign_shaders(config: &Config, root: &Path, output: &mut Output) {
    let Some(dir) = crate::pcsetup::resolve_shader_replace_dir(config, root) else {
        return;
    };
    let audit = crate::pcsetup::audit_shader_replace(&dir);
    if audit.foreign_files.is_empty() {
        return;
    }
    let marker = if audit.has_victory_marker {
        " (Victory / ReVictory shader pack detected)"
    } else {
        ""
    };
    output.note(&format!(
        "Warning: found {} foreign file(s) in shader-replace{marker} — foreign shader packs can cause missing pipelines or a black 3D world. Open PC Setup -> Remove foreign shaders to clean it.",
        audit.foreign_files.len(),
    ));
}

/// "Maximum performance" (`maxperf.rs`) before the game starts: the power
/// plan and processor settings, then the settings only reported and the
/// programs busy in the background, each in a line of the log.
fn maximum_performance_on(base: &Path, output: &mut Output) {
    crate::maxperf::apply(base, &mut crate::maxperf::System, &mut |line| output.note(line));
    let lines = crate::maxperf::report_lines(
        crate::pcsetup::hags_mode(),
        crate::pcsetup::game_mode_off(),
        crate::pcsetup::memory_integrity(),
    );
    for line in lines {
        output.note(line);
    }
    let busy = crate::maxperf::background_programs(Duration::from_millis(750));
    output.note(if busy.is_empty() {
        "Report: no other program takes 2% or more of the processor.".to_owned()
    } else {
        format!(
            "Report: busy in the background (share of the whole processor; nothing is closed): {}",
            busy.iter().map(|b| format!("{} {:.1}%", b.name, b.percent)).collect::<Vec<_>>().join(", ")
        )
    });
}

fn is_nvidia() -> bool {
    crate::hardware::detect().gpu.is_some_and(|gpu| gpu.to_ascii_lowercase().contains("nvidia"))
}

/// `larp nvprofile --power <power>`, as the user and, where it needs
/// administrator rights, again elevated (one Windows prompt): whether it
/// was set, and the value the profile had (`power_before=`).
fn nvprofile_power(exe: &Path, root: &Path, power: &str) -> (bool, Option<u32>) {
    let Ok(out) = command(exe).current_dir(root).args(["nvprofile", "--power", power]).output() else {
        return (false, None);
    };
    let before = crate::maxperf::nvidia_before(&String::from_utf8_lossy(&out.stdout));
    let done = match out.status.code() {
        Some(0) => true,
        Some(2) => run_nvprofile_elevated_with(exe, root, &format!("'nvprofile','--power','{power}'")),
        _ => false,
    };
    (done, before)
}

/// The NVIDIA part of "Maximum performance": the game's own driver profile
/// prefers maximum performance while the switch is on (the driver applies it
/// only while the game runs), and gets back its value at the first start
/// with the switch off.
fn nvidia_power(config: &Config, root: &Path, base: &Path, output: &mut Output) {
    let exe = &config.paths.larp_exe;
    let saved = crate::maxperf::nvidia_saved(base);
    if !exe.is_file() || !is_nvidia() {
        return;
    }
    match (config.launch.maximum_performance, saved) {
        (true, None) => {
            output.message("Maximum performance: NVIDIA profile (may ask for administrator approval)…");
            let (done, before) = nvprofile_power(exe, root, "max");
            match (done, before) {
                (true, Some(before)) => {
                    let _ = crate::maxperf::nvidia_save(base, before);
                    output.note(format!(
                        "Maximum performance: the game's NVIDIA profile prefers maximum performance (power mode {before:#x} -> 0x1); put back when the switch is turned off."
                    ));
                }
                _ => output.note("Maximum performance: the game's NVIDIA profile was not changed (declined or not possible)."),
            }
        }
        (false, Some(before)) => {
            output.message("Putting back the NVIDIA profile (may ask for administrator approval)…");
            let (done, _) = nvprofile_power(exe, root, &format!("{before:#x}"));
            if done {
                crate::maxperf::nvidia_forget(base);
                output.note(format!("Maximum performance undone: the game's NVIDIA power mode is back to {before:#x}."));
            } else {
                output.note("Maximum performance: the game's NVIDIA power mode could not be put back yet; tried again at the next start.");
            }
        }
        _ => {}
    }
}

/// Silently ensures the NVIDIA driver shader-heap profile is registered for
/// `vodka.exe` before launching Play; prompts UAC once only when exit code 2
/// indicates the profile needs administrator privileges to be created/updated.
fn ensure_nvprofile(exe: &Path, root: &Path, output: &mut Output) {
    let is_nvidia = crate::hardware::detect()
        .gpu
        .is_some_and(|gpu| gpu.to_ascii_lowercase().contains("nvidia"));
    if !is_nvidia || !exe.is_file() {
        return;
    }
    let Ok(status) = command(exe).current_dir(root).arg("nvprofile").status() else {
        return;
    };
    if status.code() == Some(2) {
        output.message("Applying NVIDIA driver shader profile (UAC prompt)…");
        output.note("NVIDIA driver shader heap profile needs one-time administrator approval.");
        if run_nvprofile_elevated(exe, root) {
            output.note("NVIDIA driver shader heap profile applied.");
        } else {
            output.note("Skipped NVIDIA driver shader heap profile (elevation canceled or failed); continuing launch.");
        }
    }
}

pub fn runtime_dir(exe: &Path) -> Result<PathBuf> {
    config::validate_path("larpExe", exe)?;
    Ok(exe
        .parent()
        .context("The LARP executable needs a parent directory")?
        .to_owned())
}

fn resolve_runtime_dir(root: &Path, game_dir: &Path, subdir: &str, marker: &str) -> Option<PathBuf> {
    [root.join(subdir), game_dir.join("bin").join(subdir)]
        .into_iter()
        .find(|dir| dir.join(marker).is_file())
}

fn resolve_mfg_unlocker(
    root: &Path,
    game_dir: &Path,
    launch: &config::LaunchOptions,
    streamline_present: bool,
    native_mfg_gpu: bool,
) -> Result<Option<PathBuf>> {
    if !launch.use_mfg_unlocker || !streamline_present || native_mfg_gpu {
        return Ok(None);
    }
    if !launch.mfg_unlocker.as_os_str().is_empty() {
        config::validate_path("mfgUnlocker", &launch.mfg_unlocker)?;
        return Ok(Some(launch.mfg_unlocker.clone()));
    }
    Ok([
        root.join("mfg").join("MFGUnlocker.dll"),
        game_dir.join("bin").join("mfg").join("MFGUnlocker.dll"),
    ]
    .into_iter()
    .find(|file| file.is_file()))
}

/// The MFG Unlocker's overlay settings, beside the working directory.
const MFG_UI_INI: &str = "RTX40MFG-UI.ini";

/// `text` (an `RTX40MFG-UI.ini`) with `[Overlay] FirstLaunchMenuShown=1`, so
/// the unlocker does not open its menu over the game on the first start, or
/// `None` when it already says so. Users still open it with its hotkey.
fn mfg_menu_marked_seen(text: &str) -> Option<String> {
    let mut lines: Vec<String> = text.lines().map(str::to_owned).collect();
    let mut section = String::new();
    let mut overlay_end = None;
    for (i, line) in lines.iter_mut().enumerate() {
        let trimmed = line.trim();
        if trimmed.starts_with('[') {
            section = trimmed.to_ascii_lowercase();
            continue;
        }
        if section == "[overlay]" {
            overlay_end = Some(i + 1);
            if let Some((key, value)) = trimmed.split_once('=') {
                if key.trim().eq_ignore_ascii_case("FirstLaunchMenuShown") {
                    if value.trim() == "1" {
                        return None;
                    }
                    *line = "FirstLaunchMenuShown=1".to_owned();
                    return Some(lines.join("\r\n") + "\r\n");
                }
            }
        }
    }
    match overlay_end.or_else(|| lines.iter().position(|l| l.trim().eq_ignore_ascii_case("[overlay]")).map(|i| i + 1)) {
        Some(at) => lines.insert(at, "FirstLaunchMenuShown=1".to_owned()),
        None => {
            if lines.last().is_some_and(|l| !l.trim().is_empty()) {
                lines.push(String::new());
            }
            lines.push("[Overlay]".to_owned());
            lines.push("FirstLaunchMenuShown=1".to_owned());
        }
    }
    Some(lines.join("\r\n") + "\r\n")
}

fn overlay_theme_env(theme: &config::Theme) -> String {
    let mut parts = Vec::with_capacity(1 + theme.colors.len());
    parts.push(theme.preset.clone());
    for (key, value) in &theme.colors {
        parts.push(format!("{key}={value}"));
    }
    parts.join(";")
}

/// The `LARP_*` variables `prepare_command` sets (or leaves unset on purpose) from the
/// launcher's settings. The settings page's own launch keys (`SETTINGS` entries with an `env`,
/// such as `LARP_RESOLUTION`) are managed too, through [`is_managed_larp_env`].
const MANAGED_LARP_ENV_KEYS: &[&str] = &[
    "LARP_LOG",
    "LARP_GAME_DIR",
    "LARP_CACHE_DIR",
    "LARP_SHADER_REPLACE",
    "LARP_DATA_DIR",
    "LARP_DLSS_PATH",
    "LARP_FSR_PATH",
    "LARP_XESS_PATH",
    "LARP_STREAMLINE_DIR",
    "LARP_MNK_BINDINGS",
    "LARP_OVERLAY_THEME",
    "LARP_XESS_FG",
    "LARP_MFG_UNLOCKER",
    "LARP_DLSS_PRESET",
    "LARP_DLSS_INT8",
    "LARP_DLSS_INT8_DIR",
    "LARP_OWNED",
    "LARP_RT",
    "LARP_SUBRENDER_WORKERS",
    "LARP_LAZY_PIPELINES",
    "LARP_PERF_OVERLAY",
    "LARP_HIDE_PIPELINE_BANNER",
    "LARP_GAME_LANGUAGE",
    "LARP_ULTRAWIDE",
    "LARP_NO_TEARING",
    "LARP_VSYNC",
    "LARP_ASYNC_COMPUTE",
    "LARP_WEATHER_FIX",
    "LARP_DS_TRIGGERS",
    "LARP_DS_HAPTICS",
    "LARP_DS_TRIGGER_STRENGTH",
    "LARP_DS_LIGHTBAR",
    "LARP_MIP_BIAS",
    "LARP_KEPT_MIPS_MB",
    "LARP_DSTORAGE_CACHE_GB",
    "LARP_SUBMIT_AHEAD",
    "LARP_FIRST_PERSON_FOV",
];

/// A `LARP_*` or `DAIRI_*` variable (its name in upper case) the launcher owns: cleared
/// before each launch so a value from an earlier run cannot leak into this one.
/// Any other variable is a user's diagnostic or tuning override and passes through.
fn is_managed_larp_env(upper_name: &str) -> bool {
    // `DAIRI_EXP_*` A/B experiments belong to the user: never cleared or set.
    if upper_name.starts_with(EXP_PREFIX) {
        return false;
    }
    let canonical = upper_name
        .strip_prefix("DAIRI_")
        .map(|suffix| format!("LARP_{suffix}"));
    let check = canonical.as_deref().unwrap_or(upper_name);
    check == "LARP_KEEP_MESH_PIPELINES"
        || MANAGED_LARP_ENV_KEYS.contains(&check)
        || SETTINGS
            .iter()
            .filter_map(|def| def.env)
            .any(|key| key.eq_ignore_ascii_case(check))
}

/// The prefix of the `DAIRI_EXP_*` A/B experiment switches.
const EXP_PREFIX: &str = "DAIRI_EXP_";

/// The `DAIRI_EXP_*` overrides dairi.exe starts with, as sorted `KEY=value`:
/// the launcher's own environment (`parent`) as the command changes it
/// (`set`: a value set, e.g. from Custom Env, or `None` for a key removed).
/// Keys are matched without regard to case, as Windows does.
fn active_exp_overrides<'a>(
    parent: impl IntoIterator<Item = (String, String)>,
    set: impl IntoIterator<Item = (&'a std::ffi::OsStr, Option<&'a std::ffi::OsStr>)>,
) -> Vec<String> {
    let mut env: std::collections::BTreeMap<String, (String, String)> = parent
        .into_iter()
        .map(|(key, value)| (key.to_ascii_uppercase(), (key, value)))
        .collect();
    for (key, value) in set {
        let key = key.to_string_lossy().into_owned();
        match value {
            Some(value) => {
                env.insert(key.to_ascii_uppercase(), (key, value.to_string_lossy().into_owned()));
            }
            None => {
                env.remove(&key.to_ascii_uppercase());
            }
        }
    }
    env.into_iter()
        .filter(|(upper, _)| upper.starts_with(EXP_PREFIX))
        .map(|(_, (key, value))| format!("{key}={value}"))
        .collect()
}

/// Parses newline-separated `KEY=VALUE` custom environment overrides (#1026).
/// Blank lines and `#`-comment lines are ignored; malformed or invalid env keys
/// are skipped cleanly.
fn parse_custom_env(raw: &str) -> Vec<(String, String)> {
    let mut pairs = Vec::new();
    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, val)) = trimmed.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let valid_key = !key.is_empty()
            && key.bytes().enumerate().all(|(i, b)| {
                if i == 0 {
                    b.is_ascii_alphabetic() || b == b'_'
                } else {
                    b.is_ascii_alphanumeric() || b == b'_'
                }
            });
        if valid_key && !val.contains('\0') {
            pairs.push((key.to_owned(), unquote_env_value(val).to_owned()));
        }
    }
    pairs
}

/// The runtime gives canonical DAIRI keys priority over their legacy aliases.
/// A deliberate custom legacy gate must therefore override an inherited
/// canonical gate, unless the custom configuration also names the canonical
/// one explicitly. Other user environment variables retain their spelling.
fn custom_env_for_launch(raw: &str) -> Vec<(String, String)> {
    let mut pairs = parse_custom_env(raw);
    for suffix in [
        "BARRIER_BATCH", "BARRIER_MERGE", "HEAP_DIRECT", "HEAP_RING",
        "HEAP_TAIL_JOIN", "INDEXED_HEAP_BATCH", "ASYNC_COMPUTE",
        "PRESERVE_ASYNC", "SUBMIT_MERGE",
    ] {
        let canonical = format!("DAIRI_{suffix}");
        if pairs.iter().any(|(key, _)| key.eq_ignore_ascii_case(&canonical)) {
            continue;
        }
        let legacy = format!("LARP_{suffix}");
        if let Some(value) = pairs.iter().rev().find(|(key, _)| key.eq_ignore_ascii_case(&legacy))
            .map(|(_, value)| value.clone())
        {
            pairs.push((canonical, value));
        }
    }
    pairs
}

/// A Custom Env value as meant: trimmed, and out of one pair of matching
/// surrounding quotes, so `KEY="1"` and `KEY='1'` pass `1` as `KEY=1` does
/// (the quotes reached dairi.exe as part of the value before).
fn unquote_env_value(value: &str) -> &str {
    let value = value.trim();
    let quoted = value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"')) || (value.starts_with('\'') && value.ends_with('\'')));
    if quoted { value[1..value.len() - 1].trim() } else { value }
}

fn prepare_command(config: &Config, root: &Path, kind: Kind) -> Result<Command> {
    let paths = &config.paths;
    ensure!(
        !config::is_launcher_exe(&paths.larp_exe),
        "DAIRI Executable is set to dairi-launcher.exe (the launcher itself). Select dairi.exe in Settings -> Game & Paths."
    );
    let mut child = command(&paths.larp_exe);
    child.current_dir(root);
    child
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    // Clear only the launcher's own `LARP_*` keys: user overrides such as
    // `LARP_PIPELINE_WORKERS` or `LARP_RT_FAST_TRACE` reach the game (#57, #66).
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy().to_ascii_uppercase();
        if is_managed_larp_env(&name) {
            child.env_remove(key);
        }
    }
    child.env("LARP_LOG", "info").env("NO_COLOR", "1");
    if kind == Kind::Profile {
        return Ok(child);
    }

    config::validate_path("gameDir", &paths.game_dir)?;
    config::validate_path("cacheDir", &paths.cache_dir)?;
    config::validate_path("shaderReplace", &paths.shader_replace)?;

    fs::create_dir_all(&paths.cache_dir).context("Creating the shader cache directory")?;
    child
        .env("LARP_GAME_DIR", &paths.game_dir)
        .env("LARP_CACHE_DIR", &paths.cache_dir);
    let shader_replace = if !paths.shader_replace.as_os_str().is_empty() {
        if !paths.shader_replace.is_dir() {
            anyhow::bail!(
                "The configured shader-replace folder does not exist: {}. Extract the full dairi-win64.zip archive or fix Shader Replacements in Settings -> Advanced.",
                paths.shader_replace.display()
            );
        }
        Some(paths.shader_replace.clone())
    } else {
        let bundled = root.join("shader-replace");
        if bundled.is_dir() {
            Some(bundled)
        } else {
            #[cfg(debug_assertions)]
            {
                let source_shaders =
                    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../shaders/replace");
                source_shaders.is_dir().then_some(source_shaders)
            }
            #[cfg(not(debug_assertions))]
            {
                None
            }
        }
    };
    let Some(dir) = shader_replace else {
        anyhow::bail!(
            "Missing 'shader-replace' folder next to dairi.exe ({}). Extract the full dairi-win64.zip archive (including the shader-replace folder) into one folder, not just the .exe files.",
            root.join("shader-replace").display()
        );
    };
    child.env("LARP_SHADER_REPLACE", dir);
    if kind == Kind::Shaders {
        return Ok(child);
    }

    // A moved game folder can leave a stale, automatically saved path (#311).
    // Only a missing file should fall back. Keep reporting invalid or inaccessible paths.
    let saved_bindings = !paths.bindings.as_os_str().is_empty()
        && paths
            .bindings
            .try_exists()
            .context("Checking the key bindings file (Settings -> Keybinds)")?;
    if saved_bindings {
        config::validate_path("bindings", &paths.bindings)
            .context("Key bindings file (Settings -> Keybinds)")?;
    }
    let data = config::data_dir(&paths.data_dir)?;
    child.env("LARP_DATA_DIR", data);
    let dlss_dir = resolve_runtime_dir(root, &paths.game_dir, "dlss", "nvngx_dlss.dll")
        .unwrap_or_else(|| root.join("dlss"));
    let fsr_dir = resolve_runtime_dir(
        root,
        &paths.game_dir,
        "fsr",
        "amd_fidelityfx_loader_dx12.dll",
    )
    .unwrap_or_else(|| root.join("fsr"));
    let xess_dir = resolve_runtime_dir(root, &paths.game_dir, "xess", "libxess.dll")
        .or_else(|| resolve_runtime_dir(root, &paths.game_dir, "xess", "libxess_fg.dll"))
        .unwrap_or_else(|| root.join("xess"));
    let streamline_dir =
        resolve_runtime_dir(root, &paths.game_dir, "streamline", "sl.interposer.dll");
    child
        .env("LARP_DLSS_PATH", dlss_dir)
        .env("LARP_FSR_PATH", fsr_dir)
        .env("LARP_XESS_PATH", &xess_dir);
    if let Some(ref dir) = streamline_dir {
        child.env("LARP_STREAMLINE_DIR", dir);
    }
    let bindings_file = if saved_bindings {
        Some(paths.bindings.clone())
    } else {
        let candidate = paths.game_dir.join("bindings.ini");
        if candidate.is_file() {
            Some(candidate)
        } else if crate::bindings::save(&candidate, crate::bindings::Bindings::default()).is_ok() {
            Some(candidate)
        } else {
            let fallback = paths.data_dir.join("bindings.ini");
            if fallback.is_file()
                || crate::bindings::save(&fallback, crate::bindings::Bindings::default()).is_ok()
            {
                Some(fallback)
            } else {
                None
            }
        }
    };
    if let Some(bindings) = bindings_file {
        child.env("LARP_MNK_BINDINGS", bindings);
    }
    child.env("LARP_OVERLAY_THEME", overlay_theme_env(&config.theme));

    let launch = &config.launch;
    let saved_settings = crate::settings::load(&paths.data_dir).unwrap_or_default();
    let xess_fg_mult = if saved_settings
        .get("frame_generator")
        .map(String::as_str)
        == Some("xess")
    {
        match saved_settings.get("frame_generation").map(String::as_str) {
            Some("2x") => Some("2"),
            Some("3x") => Some("3"),
            Some("4x") => Some("4"),
            _ => None,
        }
    } else {
        None
    };
    if let Some(mult) = xess_fg_mult {
        child.env("LARP_XESS_FG", mult);
    } else if let Some(mfg) = resolve_mfg_unlocker(
        root,
        &paths.game_dir,
        launch,
        streamline_dir.is_some(),
        crate::hardware::detect().native_mfg,
    )?
    {
        child.env("LARP_MFG_UNLOCKER", mfg);
        // VODKA already configures the unlocker: keep its first-launch menu closed.
        let ini = root.join(MFG_UI_INI);
        let text = fs::read_to_string(&ini).unwrap_or_default();
        if let Some(seen) = mfg_menu_marked_seen(&text) {
            if let Err(error) = fs::write(&ini, seen) {
                eprintln!("could not write {}: {error}", ini.display());
            }
        }
    }
    if launch.resolution != DEFAULT {
        let resolution = SETTINGS.iter().find(|def| def.key == "resolution").unwrap();
        child.env(resolution.env.unwrap(), &launch.resolution);
    }
    if launch.dlss_preset != DEFAULT {
        child.env("LARP_DLSS_PRESET", &launch.dlss_preset);
    }
    if launch.dlss_int8 != "off" {
        let dir = resolve_runtime_dir(root, &paths.game_dir, "dlss-int8", "dlssg_sm86.dll")
            .unwrap_or_else(|| root.join("dlss-int8"));
        child
            .env("LARP_DLSS_INT8", &launch.dlss_int8)
            .env("LARP_DLSS_INT8_DIR", dir);
    }
    let owned = [
        (launch.ultimate_edition, "9PN4LLBR8RCH"),
        (launch.vice_city_pack, "9PLVSSH8849X"),
    ]
    .into_iter()
    .filter_map(|(owned, id)| owned.then_some(id))
    .collect::<Vec<_>>();
    if !owned.is_empty() {
        child.env("LARP_OWNED", owned.join(","));
    }

    let workers_str = if launch.subrender_workers == 0 {
        "auto".to_owned()
    } else {
        launch.subrender_workers.to_string()
    };
    let rt_val = if launch.rt == "off" { "off" } else { "hardware" };
    child
        .env("LARP_RT", rt_val)
        .env("DAIRI_RT", rt_val)
        .env("LARP_SUBRENDER_WORKERS", &workers_str)
        .env("DAIRI_SUBRENDER_WORKERS", &workers_str)
        .env(
            "LARP_LAZY_PIPELINES",
            if launch.lazy_pipelines { "1" } else { "0" },
        )
        .env(
            "LARP_PERF_OVERLAY",
            if launch.perf_overlay { "1" } else { "0" },
        )
        .env("LARP_ULTRAWIDE", if launch.ultrawide { "1" } else { "0" });
    if launch.hide_pipeline_banner {
        child.env("LARP_HIDE_PIPELINE_BANNER", "1");
    }
    if !launch.game_language.is_empty() && launch.game_language != "auto" {
        child.env("LARP_GAME_LANGUAGE", &launch.game_language);
    }
    if !launch.allow_tearing {
        child.env("LARP_NO_TEARING", "1");
    }
    if launch.vsync {
        child.env("LARP_VSYNC", "1");
    }
    if !launch.async_compute {
        child.env("LARP_ASYNC_COMPUTE", "0");
    }
    if launch.weather_fix {
        child.env("LARP_WEATHER_FIX", "1");
    }
    // DualSense: left unset when on, so they turn on only while a PlayStation
    // pad is connected (`1` would force the PS5 rumble curve on Xbox pads too).
    if !launch.ds_triggers {
        child.env("LARP_DS_TRIGGERS", "0");
    }
    if !launch.ds_haptics {
        child.env("LARP_DS_HAPTICS", "0");
    }
    if matches!(launch.ds_trigger_strength.as_str(), "strong" | "medium" | "weak" | "off") {
        child.env("LARP_DS_TRIGGER_STRENGTH", &launch.ds_trigger_strength);
    }
    if launch.ds_lightbar != "dynamic" && !launch.ds_lightbar.is_empty() {
        child.env("LARP_DS_LIGHTBAR", &launch.ds_lightbar);
    }
    if let Some(bias) = launch.mip_bias {
        child.env("LARP_MIP_BIAS", bias.to_string());
    }
    if let Some(mb) = launch.kept_mips_mb {
        child.env("LARP_KEPT_MIPS_MB", mb.to_string());
    }
    if let Some(cap) = launch.dstorage_cache_gb {
        child.env("LARP_DSTORAGE_CACHE_GB", cap.to_string());
    }
    match launch.keep_mesh_pipelines.as_str() {
        "on" => {
            child.env("DAIRI_KEEP_MESH_PIPELINES", "1");
        }
        "off" => {
            child.env("DAIRI_KEEP_MESH_PIPELINES", "0");
        }
        _ => {}
    }
    match launch.submit_ahead.as_str() {
        "on" => {
            child.env("DAIRI_SUBMIT_AHEAD", "1");
        }
        "off" => {
            child.env("DAIRI_SUBMIT_AHEAD", "0");
        }
        _ => {
            child.env("DAIRI_SUBMIT_AHEAD", "auto");
        }
    }
    if let Some(fov) = launch.first_person_fov {
        let deg = fov.clamp(60, 110).to_string();
        child.env("DAIRI_FIRST_PERSON_FOV", &deg);
        child.env("LARP_FIRST_PERSON_FOV", &deg);
    }
    if let Some(pct) = launch.custom_upscaler_scale {
        let scale = format!("{:.2}", f64::from(pct.clamp(33, 100)) / 100.0);
        child.env("DAIRI_UPSCALER_SCALE", scale);
    }
    for (key, val) in custom_env_for_launch(&launch.custom_env) {
        child.env(key, val);
    }

    child
        .arg("run")
        .arg(paths.game_dir.join(GAME_EXE))
        .arg("--execute")
        .args(["--console", &launch.console]);
    for (flag, value) in [
        ("--stream-budget", launch.stream_budget),
        ("--card-budget", launch.card_budget),
    ] {
        if let Some(value) = value {
            child.arg(flag).arg(value.to_string());
        }
    }
    child.arg("--");
    if launch.skip_intro {
        child.arg("-skipToIIS");
    }
    Ok(child)
}

/// Applies single-run recovery overrides for **Launch Safe Mode** without
/// mutating saved launcher config or deleting anything in `mods\`.
pub(crate) fn apply_safe_mode_overrides(child: &mut Command) {
    child
        .env("DAIRI_NO_MODS", "1")
        .env("LARP_NO_MODS", "1")
        .env("DAIRI_SUBMIT_AHEAD", "0")
        .env("LARP_SUBMIT_AHEAD", "0");
}

/// The seconds left a `PROGRESS` line of the held title gives (`eta_s=`).
fn eta(text: &str) -> Option<u64> {
    let text = text.trim();
    text.strip_prefix("PROGRESS ")?
        .split_whitespace()
        .find_map(|word| word.strip_prefix("eta_s="))?
        .parse()
        .ok()
}

fn progress(text: &str) -> Option<(u64, u64)> {
    let text = text.trim();
    if let Some(rest) = text.strip_prefix("PROGRESS ") {
        let (done, total) = rest.split_whitespace().next()?.split_once('/')?;
        let (done, total): (u64, u64) = (done.parse().ok()?, total.parse().ok()?);
        return (total > 0).then_some((done.min(total), total));
    }
    if let Some(rest) = text.strip_prefix("programs ") {
        let (done, total) = rest.trim().split_once(" translated of ")?;
        let (done, total): (u64, u64) = (
            done.parse().ok()?,
            total.split_whitespace().next()?.parse().ok()?,
        );
        return (total > 0).then_some((done.min(total), total));
    }
    None
}

fn read_lines(stream: impl Read, source: &'static str, output: mpsc::Sender<Line>) {
    let mut reader = BufReader::new(stream);
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        match reader.read_until(b'\n', &mut bytes) {
            Ok(0) => break,
            Ok(_) => {
                let text = String::from_utf8_lossy(&bytes)
                    .trim_end_matches(['\n', '\r'])
                    .to_owned();
                if output.send(Line { source, text }).is_err() {
                    break;
                }
            }
            Err(error) => {
                let _ = output.send(Line {
                    source,
                    text: format!("Reading process output: {error}"),
                });
                break;
            }
        }
    }
}

struct RunReport {
    exit: ExitStatus,
    pid: u32,
    started: u64,
    unknown_prepare: bool,
    compatibility_mode: bool,
    /// The most recent Rust panic. Earlier panics may have been caught.
    panic: Option<String>,
    /// The latest runtime fault header and any following title output.
    fault: Vec<String>,
}

struct Output {
    app: AppHandle,
    log: File,
    status: Status,
}

impl Output {
    fn message(&mut self, message: impl Into<String>) {
        self.status.message = message.into();
        let _ = self.app.emit("process-status", &self.status);
    }

    fn lines(&mut self, lines: &[Line]) {
        for line in lines {
            let _ = writeln!(self.log, "[{}] {}", line.source, line.text);
        }
        let _ = self.app.emit("process-log", lines);
    }

    fn note(&mut self, text: impl Into<String>) {
        self.lines(&[Line {
            source: "launcher",
            text: text.into(),
        }]);
    }
}

impl Runner {
    pub fn busy(&self) -> bool {
        self.active.lock().unwrap().kind.is_some()
    }

    /// Stops what runs. A game is asked to close as its window's close
    /// button does (the title suspends, its pending saves are written, the
    /// pipelines it compiled are kept and the session's summary is logged),
    /// and ended outright only if it is still running [`CLOSE_GRACE`] later
    /// or has no window to ask. Anything else is ended at once.
    pub fn stop(&self) -> Result<()> {
        self.stop_with(true)
    }

    /// Ends what runs at once: the launcher is closing and would not be
    /// there to end a game that did not close.
    pub fn end_now(&self) -> Result<()> {
        self.stop_with(false)
    }

    fn stop_with(&self, ask_first: bool) -> Result<()> {
        let mut active = self.active.lock().unwrap();
        if active.kind.is_some() {
            active.cancelled = true;
            let play = active.kind == Some(Kind::Play);
            if let Some(child) = active.child.as_mut()
                && child.try_wait()?.is_none()
            {
                let pid = child.id();
                if ask_first && play && ask_game_to_close(pid) {
                    let active = Arc::clone(&self.active);
                    thread::spawn(move || end_after_grace(&active, pid, CLOSE_GRACE));
                } else {
                    child.kill().context("Stopping dairi.exe")?;
                }
            }
        }
        Ok(())
    }

    pub fn start(
        &self,
        app: AppHandle,
        base: &Path,
        config: Config,
        kind: Kind,
        changes: Values,
        safe_mode: bool,
    ) -> Result<()> {
        let mut active = self.active.lock().unwrap();
        ensure!(active.kind.is_none(), "An operation is already running");
        config.validate()?;
        let root = runtime_dir(&config.paths.larp_exe)?;
        let mut first = prepare_command(&config, &root, kind)?;
        if safe_mode && kind == Kind::Play {
            apply_safe_mode_overrides(&mut first);
        }
        let exp_overrides = active_exp_overrides(
            std::env::vars_os().map(|(k, v)| (k.to_string_lossy().into_owned(), v.to_string_lossy().into_owned())),
            first.get_envs(),
        );
        if kind == Kind::Play && !safe_mode {
            settings::save(&config.paths.data_dir, &changes)?;
        }
        let logs = base.join("logs");
        fs::create_dir_all(&logs)?;
        let log_path = logs.join("launcher.log");
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)?;
        let mut output = Output {
            app,
            log,
            status: Status {
                kind,
                active: true,
                message: String::new(),
                done: None,
                total: None,
                eta_s: None,
                failed: false,
                crash_report: None,
            },
        };
        *active = Active {
            kind: Some(kind),
            child: None,
            cancelled: false,
        };
        drop(active);
        let runner = self.clone();
        let base = base.to_path_buf();
        output.message(format!("Starting {}", kind.label()));
        if kind == Kind::Play && prior_assertion(&read_tail(&log_path, 512 * 1024)) {
            output.note("The previous session stopped at an assertion. Its recent frame times are in the log.");
        }
        thread::spawn(move || {
            output.note(format!(
                "{}{} • {}",
                kind.label(),
                if safe_mode && kind == Kind::Play { " (Safe Mode)" } else { "" },
                config.paths.larp_exe.display()
            ));
            if safe_mode && kind == Kind::Play {
                output.note(
                    "Safe Mode active: DAIRI_NO_MODS=1, DAIRI_SUBMIT_AHEAD=0 (your mods folder and saved settings are untouched).",
                );
            }
            if !exp_overrides.is_empty() {
                output.note(format!("Experiment overrides active: {}", exp_overrides.join(" ")));
            }
            let result = runner.run(first, &config, &root, &base, &mut output);
            if kind == Kind::Play && config.launch.auto_minimize {
                if let Some(window) = output.app.get_webview_window("main") {
                    let _ = window.unminimize();
                    let _ = window.set_focus();
                }
            }
            let cancelled = runner.active.lock().unwrap().cancelled;
            if kind == Kind::Play
                && !cancelled
                && let Ok(report) = &result
            {
                let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
                if crate::power::is_clean_session(
                    report.exit.success(),
                    safe_mode,
                    report.panic.is_some(),
                    !report.fault.is_empty(),
                    now.saturating_sub(report.started),
                ) {
                    match crate::power::snapshot_last_good(&config, &base) {
                        Ok(()) => output.note("Saved this configuration as the last good one (clean session)."),
                        Err(error) => output.note(format!("Could not save the last good configuration: {error:#}")),
                    }
                }
            }
            let mut active = runner.active.lock().unwrap();
            output.status.active = false;
            let message = if active.cancelled {
                if kind == Kind::Play {
                    "Game stopped".into()
                } else {
                    "Operation canceled".into()
                }
            } else {
                match result {
                    Ok(report) if report.exit.success() && report.compatibility_mode => {
                        "Shader translation finished in compatibility mode".into()
                    }
                    Ok(report) if report.exit.success() => format!("{} finished", kind.label()),
                    Ok(report) if kind == Kind::Profile && report.exit.code() == Some(3) => {
                        "NVIDIA shader profile needs no changes".into()
                    }
                    Ok(report) => {
                        output.status.failed = true;
                        if kind == Kind::Profile && report.exit.code() == Some(2) {
                            "NVIDIA shader profile requires administrator rights".into()
                        } else {
                            let diag = diagnose_exit(kind, &report, &root, &config.paths.data_dir);
                            if matches!(kind, Kind::Play | Kind::Shaders) {
                                output.status.crash_report = Some(build_crash_doctor_report(
                                    kind,
                                    &report,
                                    &diag,
                                    &root,
                                    &config.paths.data_dir,
                                    &log_path,
                                ));
                            }
                            diag
                        }
                    }
                    Err(error) => {
                        output.status.failed = true;
                        format!("{error:#}")
                    }
                }
            };
            output.note(&message);
            output.message(message);
            *active = Active::default();
        });
        Ok(())
    }

    fn run(
        &self,
        mut first: Command,
        config: &Config,
        root: &Path,
        base: &Path,
        output: &mut Output,
    ) -> Result<RunReport> {
        let kind = output.status.kind;
        match kind {
            Kind::Play => {
                let bindings = &config.paths.bindings;
                if !bindings.as_os_str().is_empty() && !bindings.exists() {
                    output.note(format!(
                        "Saved key bindings file {} is missing. Using default bindings location.",
                        bindings.display()
                    ));
                }
                warn_foreign_shaders(config, root, output);
                ensure_nvprofile(&config.paths.larp_exe, root, output);
                nvidia_power(config, root, base, output);
                if config.launch.maximum_performance {
                    output.message("Maximum performance: setting up…");
                    maximum_performance_on(base, output);
                }
            }
            Kind::Shaders => {
                warn_foreign_shaders(config, root, output);
                first
                    .arg("prepare-shaders")
                    .arg(&config.paths.game_dir)
                    .arg("--pipelines");
            }
            Kind::Profile => {
                first.arg("nvprofile");
            }
        };
        let raise = kind == Kind::Play && config.launch.maximum_performance;
        let report = self.execute(first, output, kind == Kind::Play && config.launch.auto_minimize, raise);
        if raise {
            crate::maxperf::undo(base, &mut crate::maxperf::System, &mut |line| output.note(line));
        }
        let report = report?;
        if kind == Kind::Profile
            && report.exit.code() == Some(2)
            && !self.active.lock().unwrap().cancelled
        {
            output.message("Applying NVIDIA shader profile (UAC prompt)…");
            if run_nvprofile_elevated(&config.paths.larp_exe, root) {
                let mut recheck = prepare_command(config, root, kind)?;
                recheck.arg("nvprofile");
                return self.execute(recheck, output, false, false);
            }
        }
        if kind == Kind::Shaders
            && !report.exit.success()
            && report.unknown_prepare
            && !self.active.lock().unwrap().cancelled
        {
            output.status.done = None;
            output.status.total = None;
            output.message("Translating shaders in compatibility mode");
            output.note("This LARP build uses translate --pipelines. Compatibility mode reports shader and pipeline results, and may leave the gameplay cache unchanged.");
            let mut fallback = prepare_command(config, root, kind)?;
            fallback
                .arg("translate")
                .arg(&config.paths.game_dir)
                .arg("--pipelines");
            let mut report = self.execute(fallback, output, false, false)?;
            report.compatibility_mode = true;
            return Ok(report);
        }
        Ok(report)
    }

    fn execute(&self, mut command: Command, output: &mut Output, minimize_window: bool, raise: bool) -> Result<RunReport> {
        let mut active = self.active.lock().unwrap();
        ensure!(!active.cancelled, "Operation canceled");
        let started = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let mut child = command.spawn().context("Starting dairi.exe")?;
        if raise {
            let raised = crate::maxperf::raise_priority(&child);
            output.note(if raised {
                "Maximum performance: the game runs at above-normal priority (ends with the game)."
            } else {
                "Maximum performance: the game's priority could not be raised."
            });
        }
        let pid = child.id();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        active.child = Some(child);
        drop(active);

        if output.status.kind == Kind::Play {
            output.message("Game running");
            if minimize_window {
                if let Some(window) = output.app.get_webview_window("main") {
                    let _ = window.minimize();
                }
            }
        } else if output.status.kind == Kind::Profile {
            output.message("Applying NVIDIA shader profile");
        } else if !output.status.message.starts_with("Translating") {
            output.message("Preparing shaders");
        }
        let (send, receive) = mpsc::channel();
        let error_send = send.clone();
        thread::spawn(move || read_lines(stdout, "stdout", send));
        thread::spawn(move || read_lines(stderr, "stderr", error_send));
        let mut unknown_prepare = false;
        let mut panic: Option<String> = None;
        let mut fault: Vec<String> = Vec::new();
        let mut exit = None;
        let mut disconnected = false;
        let mut exited_at = None;
        while exit.is_none() || !disconnected {
            let mut lines = Vec::new();
            match receive.recv_timeout(Duration::from_millis(60)) {
                Ok(line) => lines.push(line),
                Err(mpsc::RecvTimeoutError::Disconnected) => disconnected = true,
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
            for _ in 0..255 {
                match receive.try_recv() {
                    Ok(line) => lines.push(line),
                    Err(mpsc::TryRecvError::Disconnected) => {
                        disconnected = true;
                        break;
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                }
            }
            let mut update = None;
            for line in &lines {
                let lower = line.text.to_ascii_lowercase();
                if let Some(at) = lower.find("panicked at ") {
                    panic = Some(line.text[at..].trim().to_owned());
                }
                let trimmed = lower.trim_start();
                if trimmed.starts_with("larp: unhandled exception ")
                    || trimmed.starts_with("larp: host gpu failure:")
                    || trimmed.starts_with("larp: windows commit limit reached")
                    || trimmed.starts_with("llvm error: out of memory")
                {
                    fault.clear();
                    fault.push(line.text.trim().trim_start_matches("larp: ").to_owned());
                } else if !fault.is_empty() && fault.len() < 9 && trimmed.starts_with("title said:") {
                    fault.push(line.text.trim().to_owned());
                }
                unknown_prepare |= lower.contains("prepare-shaders")
                    && (lower.contains("unrecognized subcommand")
                        || lower.contains("unknown command")
                        || lower.contains("unexpected argument")
                        || lower.contains("unknown subcommand"));
                if output.status.kind == Kind::Play
                    && let Some((done, total)) = progress(&line.text)
                {
                    // The title held while its pipelines are made.
                    output.status.done = Some(done);
                    output.status.total = Some(total);
                    output.status.eta_s = eta(&line.text);
                    update = Some(line.text.clone());
                }
                if output.status.kind == Kind::Shaders {
                    if let Some((done, total)) = progress(&line.text) {
                        output.status.done = Some(done);
                        output.status.total = Some(total);
                        update = Some(line.text.clone());
                    } else if lower.starts_with("containers ") || lower.starts_with("programs ") {
                        update = Some(line.text.clone());
                    }
                }
            }
            if !lines.is_empty() {
                output.lines(&lines);
            }
            if let Some(message) = update {
                output.message(message);
            }
            if exit.is_none() {
                exit = self
                    .active
                    .lock()
                    .unwrap()
                    .child
                    .as_mut()
                    .unwrap()
                    .try_wait()?;
                if exit.is_some() {
                    exited_at = Some(Instant::now());
                }
            }
            if exited_at.is_some_and(|time| time.elapsed() > Duration::from_secs(1)) {
                break;
            }
            if disconnected && exit.is_none() {
                thread::sleep(Duration::from_millis(60));
            }
        }
        self.active.lock().unwrap().child = None;
        Ok(RunReport {
            exit: exit.unwrap(),
            pid,
            started,
            unknown_prepare,
            compatibility_mode: false,
            panic,
            fault,
        })
    }
}

/// The loader appends one timestamped record per panic or fault. A stack alone
/// can exceed 24 lines, and the previous run can be just seconds old.
fn latest_crash_record(text: &str, pid: u32, started: u64) -> Option<&str> {
    text.rsplit("unix time ").find_map(|record| {
        let (header, body) = record.split_once('\n')?;
        let (time, process) = header.trim_end().split_once(", process ")?;
        (process.parse::<u32>().ok()? == pid && time.parse::<u64>().ok()? >= started)
            .then_some(body.trim())
    })
}

fn diagnose_exit(kind: Kind, report: &RunReport, root: &Path, data_dir: &Path) -> String {
    // Prefer the child's own output. It survives a fault before the file was flushed.
    if !report.fault.is_empty() {
        return diagnose_run(kind, report.exit.code(), report.panic.as_deref(), &report.fault.join("\n"));
    }
    let tail = [data_dir, root]
        .into_iter()
        .filter(|dir| !dir.as_os_str().is_empty())
        .find_map(|dir| {
            let mut file = File::open(dir.join("7952987A").join("crashes.log")).ok()?;
            let start = file.metadata().ok()?.len().saturating_sub(64 * 1024);
            file.seek(SeekFrom::Start(start)).ok()?;
            let mut bytes = Vec::new();
            file.read_to_end(&mut bytes).ok()?;
            latest_crash_record(&String::from_utf8_lossy(&bytes), report.pid, report.started)
                .map(str::to_owned)
        })
        .unwrap_or_default();
    diagnose_run(kind, report.exit.code(), report.panic.as_deref(), &tail)
}

/// DAIRI stopped on an internal error of its own (a Rust panic). Those also
/// end with 0xC0000409 (a panic on a thread that cannot unwind) or exit code
/// 101, which must not be reported as a VRAM, pagefile or GPU problem.
fn diagnose_panic(kind: Kind, code: Option<i32>, panic: &str) -> String {
    let code = code.map(|raw| format!(" ({:#010x})", raw as u32)).unwrap_or_default();
    let mut at: String = panic.chars().take(160).collect();
    if at.len() < panic.len() {
        at.push('…');
    }
    format!(
        "{} stopped on an internal DAIRI error{code}: {at}. Check your logs (Console → Open Logs Folder) for details.",
        kind.label()
    )
}

/// Match only the last unhandled exception header, never a caller or a
/// first-chance exception. The loader prints optional details after the site.
fn fault_site(lower: &str, code: u32) -> Option<(&str, u64)> {
    let header = lower.lines().rev().find_map(|line| {
        let line = line.trim();
        line.strip_prefix("larp: ")
            .unwrap_or(line)
            .strip_prefix("unhandled exception ")
    })?;
    let (reported, location) = header.split_once(" at ")?;
    if u32::from_str_radix(reported.strip_prefix("0x")?, 16).ok()? != code {
        return None;
    }
    let token = location.split_whitespace().next()?;
    let (module, offset) = token.rsplit_once("+0x")?;
    if token.len() > 120 || module.is_empty() || !offset.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    Some((module, u64::from_str_radix(offset, 16).ok()?))
}

/// Scans the exception header and every stack frame (`#0`, `#5 dxgi.dll+0x...`)
/// for an external proxy DLL (`dxgi.dll`, `version.dll`, `dinput8.dll`, `winmm.dll`,
/// `d3d12.dll`) or a loaded `mods\` `.dll`/`.asi` module. Returns `(module_name, is_proxy_dll)`.
fn detect_proxy_or_mod_stack_module(crash_tail: &str, log_tail: &str) -> Option<(String, bool)> {
    const PROXY_DLLS: &[&str] = &["dxgi.dll", "version.dll", "dinput8.dll", "winmm.dll", "d3d12.dll"];
    let mut loaded_mods: Vec<String> = Vec::new();
    for line in log_tail.lines().chain(crash_tail.lines()) {
        let lower = line.to_ascii_lowercase();
        for sep in ["mods\\", "mods/"] {
            let mut rest = lower.as_str();
            while let Some(idx) = rest.find(sep) {
                let tail = &rest[idx + sep.len()..];
                let name: String = tail
                    .chars()
                    .take_while(|c| {
                        !matches!(c, '\\' | '/' | ' ' | '\t' | '\r' | '\n' | '"' | '\'' | ')' | ']' | ',' | ';')
                    })
                    .collect();
                if (name.ends_with(".dll") || name.ends_with(".asi")) && !loaded_mods.contains(&name) {
                    loaded_mods.push(name);
                }
                rest = tail;
            }
        }
    }
    let mut first_proxy: Option<String> = None;
    let mut first_mod: Option<String> = None;
    for line in crash_tail.lines().chain(log_tail.lines()) {
        let trimmed = line.trim();
        let is_stack_or_fault = trimmed.starts_with('#')
            || trimmed.to_ascii_lowercase().contains("unhandled exception ");
        if !is_stack_or_fault {
            continue;
        }
        for raw_token in trimmed.split_whitespace() {
            let token = raw_token.trim_matches(|c: char| matches!(c, '(' | ')' | ',' | ';' | ':'));
            let Some((module_raw, offset)) = token.rsplit_once("+0x") else {
                continue;
            };
            if offset.is_empty() || !offset.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            let module = module_raw
                .rsplit(['\\', '/'])
                .next()
                .unwrap_or(module_raw)
                .trim();
            let lower = module.to_ascii_lowercase();
            if lower.is_empty() || lower.starts_with("larp-image-") || lower == "d3d12core.dll" {
                continue;
            }
            if lower.contains("nighthawk")
                || lower.ends_with(".asi")
                || loaded_mods.iter().any(|m| m == &lower)
            {
                if first_mod.is_none() {
                    first_mod = Some(module.to_owned());
                }
            } else if PROXY_DLLS.contains(&lower.as_str()) && first_proxy.is_none() {
                first_proxy = Some(module.to_owned());
            }
        }
    }
    if let Some(m) = first_mod {
        return Some((m, false));
    }
    first_proxy.map(|p| (p, true))
}

fn diagnose_run(kind: Kind, code: Option<i32>, panic: Option<&str>, crash_tail: &str) -> String {
    let Some(raw) = code else {
        return format!("{} ended unexpectedly", kind.label());
    };
    let hex = raw as u32;
    let lower = crash_tail.to_ascii_lowercase();
    if matches!(hex, 0x887A_0005..=0x887A_0007) {
        return format!("GPU failure (0x{hex:08X}). Check the driver and see launcher.log for details.");
    }
    if lower.contains("os error 1455")
        || lower.contains("paging file is too small")
        || lower.contains("windows commit limit reached")
    {
        return "Windows ran out of virtual memory / pagefile (os error 1455): Your Windows commit limit was exhausted. Set Windows pagefile to System Managed in PC Setup (with 20+ GB free on your Windows drive), close heavy background apps, and restart Windows.".into();
    }
    if lower.contains("llvm error: out of memory") {
        return format!("{} stopped because LLVM ran out of memory (0x{hex:08X}). Close heavy apps and check the Windows pagefile.", kind.label());
    }
    // Mip and audio workers can recover from panics. A subsequent fault,
    // GPU failure or unrelated exit code takes precedence over that panic.
    if matches!(hex, 101 | 0xC000_0409) && !lower.contains("unhandled exception ") {
        if lower.contains("host gpu failure")
            || lower.contains("device removed")
            || ["0x887a0005", "0x887a0006", "0x887a0007"]
                .iter()
                .any(|code| lower.contains(code))
        {
            return format!("{} stopped after a reported GPU failure (exit 0x{hex:08X}). Check launcher.log for the device error.", kind.label());
        }
        if let Some(panic) = panic {
            return diagnose_panic(kind, code, panic);
        }
    }
    let site = fault_site(&lower, hex);
    let module = site.map_or("", |(name, _)| name);
    let game_offset = site.and_then(|(name, offset)| {
        (name.starts_with("larp-image-") && name.ends_with(".dll")).then_some(offset)
    });
    match hex {
        0xC000_001D => {
            let location = site
                .map(|(name, offset)| format!(" at {name}+0x{offset:x}"))
                .unwrap_or_default();
            format!(
                "{} stopped on an illegal instruction (0xC000001D){location}. Include your CPU model and launcher.log in the report (Console → Open Logs Folder).",
                kind.label()
            )
        }
        0xC000_0005 if kind == Kind::Shaders => {
            "Shader preparation crashed (0xC0000005). Click Prepare Shaders again: finished shaders are kept, so it continues where it stopped. If it keeps crashing, update your GPU driver, set your Windows pagefile to System Managed, and close other heavy apps.".into()
        }
        0xC000_0005 => {
            if let Some((culprit, is_proxy)) = detect_proxy_or_mod_stack_module(crash_tail, "") {
                if is_proxy && culprit.eq_ignore_ascii_case("dxgi.dll") {
                    format!(
                        "External Mod / Proxy DLL Crash (0xC0000005 in {culprit}): An external dxgi.dll proxy mod collided with D3D12/Streamline. Rename/switch dxgi.dll to version.dll or remove the conflicting mod, or use Launch Safe Mode."
                    )
                } else {
                    format!(
                        "External Mod / Proxy DLL Crash (0xC0000005 in {culprit}): Disable or update {culprit} in the Mods tab, or use Launch Safe Mode to confirm."
                    )
                }
            } else if matches!(game_offset, Some(0x2215c35 | 0x23cf683)) {
                "30-Second Hang Watchdog (0xC0000005): A game frame or shader/pipeline compile stalled for over 30s. Click Play again — compiled shaders are already saved. If it happens mid-game, close heavy background apps and check crashes.log.".into()
            } else if module == "amdxc64.dll" {
                "Crash (0xC0000005 in AMD shader compiler): Update your AMD Radeon driver, delete the cache folder, and try Series S.".into()
            } else if matches!(module, "nvwgf2umx.dll" | "sl.interposer.dll") || module.contains("mfgunlocker") {
                "Crash (0xC0000005 in NVIDIA / Frame Gen driver): Try turning off Built-in MFG-Unlocker or Frame Generation, and update your NVIDIA driver.".into()
            } else if game_offset.is_some() {
                "Crash (0xC0000005 inside game code): Check that your Windows pagefile is System Managed (at least 2x RAM) and verify your game .rpf files are not corrupted.".into()
            } else {
                "Crash (0xC0000005 access violation): Ensure Windows pagefile is System Managed, test Launch Safe Mode if you use mods, and check crashes.log in Open Logs Folder.".into()
            }
        }
        0xC000_0409 => {
            format!("{} stopped unexpectedly (0xC0000409). This code alone does not identify the cause. Check launcher.log for the last error (Console → Open Logs Folder).", kind.label())
        }
        0x8000_0003 => {
            if game_offset == Some(0x3e42541) {
                "Game Assertion (0x80000003): Missing data\\ttdb\\graphics\\ttdb_graphics.ttpf in your game folder. Re-verify your game dump.".into()
            } else if matches!(game_offset, Some(0x2237178 | 0x2237320)) {
                "Game Assertion (0x80000003): Missing or corrupted appdata0.rpf. Ensure game_scarlett_master.exe is in the same folder as your .rpf files.".into()
            } else if game_offset == Some(0x2219650) {
                "Game assertion at +0x2219650 (0x80000003). If you use Native/DLAA on Series S, try Quality or Performance. Otherwise check crashes.log for details.".into()
            } else if matches!(game_offset, Some(0x1ce6e13 | 0x29defb1)) {
                "Game Assertion (0x80000003): Corrupted or truncated .rpf archive in your game folder. Re-copy your game files.".into()
            } else if matches!(game_offset, Some(0x2215c35 | 0x23cf683)) {
                "30-Second Hang Watchdog (0x80000003): First-time shader/pipeline compile took over 30s. Simply click Play again — compiled shaders are already saved!".into()
            } else {
                "Game Assertion / Breakpoint (0x80000003): Check data\\7952987A\\crashes.log for the +0x offset, or verify your game files.".into()
            }
        }
        0xE06D_7363 => diagnose_cpp_exception(kind, crash_tail),
        78 => {
            "Unsupported GPU (exit 78): Your GPU does not support DirectX 12 Hardware Ray Tracing (DXR), which the game requires (RTX 20-series / RX 6000-series or newer).".into()
        }
        _ => format!("{} ended with exit code {raw} ({hex:#010x})", kind.label()),
    }
}

/// An unhandled C++ exception (0xE06D7363): thrown by the game or by a graphics
/// component (driver, Streamline, frame generation). VODKA's crash line names
/// what was thrown; it is shown, with a hint for the causes it points to.
fn diagnose_cpp_exception(kind: Kind, crash_tail: &str) -> String {
    let lower = crash_tail.to_ascii_lowercase();
    let thrown = crash_tail
        .lines()
        .find(|l| l.contains("0xe06d7363") || l.contains("0xE06D7363"))
        .and_then(|l| l.split_once("(C++ "))
        .map(|(_, rest)| rest.trim_end_matches(')').trim_end_matches(" thrown").to_owned());
    let said = crash_tail
        .lines()
        .filter_map(|l| l.trim().strip_prefix("title said:"))
        .map(str::trim)
        .find(|l| !l.is_empty());
    let mut message = format!(
        "{} stopped on an error the game or a graphics component did not handle (0xE06D7363)",
        kind.label()
    );
    if let Some(said) = said {
        let said: String = said.chars().take(140).collect();
        message.push_str(&format!(": the game said \"{said}\""));
    } else if let Some(thrown) = thrown {
        message.push_str(&format!(" ({thrown})"));
    }
    message.push_str(". ");
    let hint = if lower.contains("887a0005") || lower.contains("887a0006") || lower.contains("887a0007") {
        "The GPU driver reset: run Apply NVIDIA Profile in Settings -> Advanced, use Series S on 8 GB cards, and close browsers and overlays."
    } else if lower.contains("d3d12 xdxr error") || lower.contains("887e0003") {
        "D3D12 / Agility SDK initialization failed: open Runtimes -> verify Direct3D 12 Agility SDK, set dairi.exe to High Performance NVIDIA GPU in Windows Graphics Settings, and close overlays (RivaTuner/MSI Afterburner)."
    } else if lower.contains("8007000e") || lower.contains("bad_alloc") || lower.contains("out of memory") {
        "Windows ran out of memory: set your pagefile to System Managed and close other heavy apps."
    } else if lower.contains("sl.") || lower.contains("mfgunlocker") || lower.contains("nvngx") {
        "It came from DLSS / Frame Generation: turn off Built-in MFG-Unlocker or Frame Generation and update your NVIDIA driver."
    } else {
        "Update your GPU driver, try with Frame Generation and Built-in MFG-Unlocker off, and click Play again. If it keeps happening, report it on GitHub with your logs (Console -> Open Logs Folder)."
    };
    message.push_str(hint);
    message
}

/// Strips Windows/Unix local user profile paths (`C:\Users\<name>\`, `/Users/<name>/`,
/// `/home/<name>/`) and literal `%USERNAME%` occurrences before sharing a bug report.
pub(crate) fn sanitize_bug_report(raw: &str, username: Option<&str>) -> String {
    let mut out = String::with_capacity(raw.len());
    let bytes = raw.as_bytes();
    let lower = raw.to_ascii_lowercase();
    let lbytes = lower.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        // Match `<Drive>:\users\<seg>` or `<Drive>:/users/<seg>`
        if i + 9 < bytes.len()
            && bytes[i].is_ascii_alphabetic()
            && bytes[i + 1] == b':'
            && (bytes[i + 2] == b'\\' || bytes[i + 2] == b'/')
            && lbytes[i + 3..].starts_with(b"users")
            && (bytes[i + 8] == b'\\' || bytes[i + 8] == b'/')
        {
            let sep = bytes[i + 2] as char;
            let mut end = i + 9;
            while end < bytes.len()
                && !matches!(
                    bytes[end],
                    b'\\' | b'/' | b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'' | b')' | b']' | b',' | b';'
                )
            {
                end += 1;
            }
            if end > i + 9 {
                out.push(bytes[i] as char);
                out.push(':');
                out.push(sep);
                out.push_str("Users");
                out.push(sep);
                out.push_str("<REDACTED>");
                i = end;
                continue;
            }
        }
        // Match `/users/<seg>` or `/home/<seg>`
        for prefix in ["/users/", "/home/"] {
            if lbytes[i..].starts_with(prefix.as_bytes()) {
                let mut end = i + prefix.len();
                while end < bytes.len()
                    && !matches!(
                        bytes[end],
                        b'/' | b'\\' | b' ' | b'\t' | b'\r' | b'\n' | b'"' | b'\'' | b')' | b']' | b',' | b';'
                    )
                {
                    end += 1;
                }
                if end > i + prefix.len() {
                    out.push_str(prefix);
                    out.push_str("<REDACTED>");
                    i = end;
                    break;
                }
            }
        }
        if i >= bytes.len() {
            break;
        }
        let ch = raw[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    if let Some(user) = username.map(str::trim).filter(|u| u.len() >= 3) {
        let needle = user.to_ascii_lowercase();
        let mut scrubbed = String::with_capacity(out.len());
        let out_lower = out.to_ascii_lowercase();
        let mut pos = 0usize;
        while let Some(found) = out_lower[pos..].find(&needle) {
            let abs = pos + found;
            scrubbed.push_str(&out[pos..abs]);
            scrubbed.push_str("<REDACTED>");
            pos = abs + user.len();
        }
        scrubbed.push_str(&out[pos..]);
        return scrubbed;
    }
    out
}

fn prior_assertion(tail: &str) -> bool {
    tail.lines().rev().take_while(|s| !s.contains("DAIRI-BUILD-ID:") && !s.contains("SESSION SUMMARY:"))
        .any(|s| s.contains("assertion history private_mb="))
}

#[test]
fn crash_notice_stops_at_a_new_session() {
    let note = "assertion history private_mb=123";
    assert!(prior_assertion(note));
    assert!(!prior_assertion(&format!("{note}\nDAIRI-BUILD-ID:dev;")));
    assert!(!prior_assertion(&format!("{note}\nSESSION SUMMARY: secs=1")));
}

pub(crate) fn read_tail(path: &Path, max_bytes: u64) -> String {
    let Ok(mut file) = File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(max_bytes);
    if file.seek(SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// Classifies a non-zero exit into a structured Crash Doctor diagnostic card and
/// builds a privacy-sanitized bug report ready to copy to clipboard.
pub(crate) fn analyze_crash_doctor(
    kind: Kind,
    code: Option<i32>,
    diag_summary: &str,
    crash_tail: &str,
    log_tail: &str,
    hw_line: &str,
    username: Option<&str>,
) -> CrashReport {
    let hex = code.map(|c| c as u32);
    let exit_code = match (code, hex) {
        (Some(raw), Some(h)) => format!("{raw} (0x{h:08X})"),
        _ => "unknown".into(),
    };
    let combined = format!("{diag_summary}\n{crash_tail}\n{log_tail}").to_ascii_lowercase();
    let proxy_or_mod = detect_proxy_or_mod_stack_module(crash_tail, log_tail);
    let culprit_module = proxy_or_mod.as_ref().map(|(m, _)| m.clone());
    let (category, title, suggestion): (String, String, String) = if matches!(hex, Some(0x887A_0005..=0x887A_0007))
        || combined.contains("dred")
        || combined.contains("aftermath")
        || combined.contains("host gpu failure")
        || combined.contains("device removed")
        || combined.contains("dxgi_error_device_hung")
    {
        (
            "GPU TDR".into(),
            "GPU Timeout / Device Removed".into(),
            "Apply NVIDIA Shader Profile in Settings -> Game & Paths, update GPU drivers, lower VRAM preset if on 6-8 GB cards, and disable conflicting overlays (RivaTuner/Afterburner).".into(),
        )
    } else if combined.contains("os error 1455")
        || combined.contains("paging file is too small")
        || combined.contains("windows commit limit reached")
        || combined.contains("out of video memory")
        || combined.contains("out of memory")
        || combined.contains("bad_alloc")
        || combined.contains("8007000e")
    {
        (
            "VRAM Pressure".into(),
            "Memory or Pagefile Exhausted".into(),
            "Set Windows pagefile to System Managed (20+ GB free on OS drive), close browsers/heavy apps, and select the matching VRAM preset on the Play tab.".into(),
        )
    } else if let Some((culprit, is_proxy)) = proxy_or_mod {
        let advice = if is_proxy && culprit.eq_ignore_ascii_case("dxgi.dll") {
            format!(
                "External proxy DLL '{culprit}' appeared in the crash stack. Switch your proxy loader from dxgi.dll to version.dll (or remove dxgi.dll beside dairi.exe), check the Mods tab, or click Launch Safe Mode."
            )
        } else if is_proxy {
            format!(
                "External proxy DLL '{culprit}' appeared in the crash stack. Remove or update '{culprit}' beside dairi.exe, disable conflicting mods in the Mods tab, or click Launch Safe Mode."
            )
        } else {
            format!(
                "Mod module '{culprit}' appeared in the crash stack. Open the Mods tab to temporarily disable '{culprit}', or click Launch Safe Mode to verify stock stability."
            )
        };
        (
            "External Mod / Proxy DLL Crash".into(),
            format!("External Mod / Proxy DLL Fault ({culprit})"),
            advice,
        )
    } else if combined.contains("mod load") || combined.contains(".asi+") {
        (
            "External Mod / Proxy DLL Crash".into(),
            "External Mod Compatibility Fault Detected".into(),
            "Open the Mods tab to temporarily disable recently added .dll/.asi mods, or click Launch Safe Mode to verify.".into(),
        )
    } else if hex == Some(0xC000_0135)
        || combined.contains("d3d12 xdxr error")
        || combined.contains("887e0003")
        || combined.contains("sl.interposer.dll")
        || combined.contains("d3d12core.dll")
        || combined.contains("missing 'shader-replace'")
        || combined.contains("dll not found")
    {
        (
            "Missing Runtime".into(),
            "Required Runtime or DLL Missing".into(),
            "Open the Runtimes tab to verify Direct3D 12 Agility SDK, SDL3, and DLSS/Streamline files, and ensure the full dairi-win64.zip archive was extracted.".into(),
        )
    } else if combined.contains("nvwgf2umx.dll")
        || combined.contains("amdxc64.dll")
        || combined.contains("mfgunlocker")
        || combined.contains("dxgi_error_device_reset")
        || combined.contains("driver reset")
    {
        (
            "Driver Reset".into(),
            "Graphics Driver or Frame Gen Reset".into(),
            "Update your GPU driver, test with Frame Generation / MFG-Unlocker turned off, and click Play again.".into(),
        )
    } else {
        (
            "Crash".into(),
            "Unexpected Process Exit".into(),
            "Review the summary below, try Launch Safe Mode if you use mods, or click Copy Sanitized Bug Report to share safely without personal paths.".into(),
        )
    };

    let tail_excerpt: String = log_tail
        .lines()
        .rev()
        .take(35)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect::<Vec<_>>()
        .join("\n");
    let raw_report = format!(
        "DAIRI v{} Crash Doctor Report\n\
         Operation: {}\n\
         Category:  {} ({})\n\
         Exit Code: {}\n\
         Hardware:  {}\n\
         Summary:   {}\n\
         \n--- Crash Record ---\n{}\n\
         \n--- Recent Log Tail ---\n{}\n",
        crate::updater::CURRENT_VERSION,
        kind.label(),
        category,
        title,
        exit_code,
        hw_line,
        diag_summary,
        if crash_tail.trim().is_empty() { "(none)" } else { crash_tail.trim() },
        if tail_excerpt.trim().is_empty() { "(none)" } else { tail_excerpt.trim() },
    );

    CrashReport {
        category: category.into(),
        title: title.into(),
        summary: sanitize_bug_report(diag_summary, username),
        suggestion: suggestion.into(),
        exit_code,
        sanitized_report: sanitize_bug_report(&raw_report, username),
        culprit_module,
    }
}

fn build_crash_doctor_report(
    kind: Kind,
    report: &RunReport,
    diag_summary: &str,
    root: &Path,
    data_dir: &Path,
    log_path: &Path,
) -> CrashReport {
    let crash_tail = if !report.fault.is_empty() {
        report.fault.join("\n")
    } else {
        [data_dir, root]
            .into_iter()
            .filter(|dir| !dir.as_os_str().is_empty())
            .find_map(|dir| {
                let text = read_tail(&dir.join("7952987A").join("crashes.log"), 64 * 1024);
                latest_crash_record(&text, report.pid, report.started).map(str::to_owned)
            })
            .unwrap_or_default()
    };
    let log_tail = read_tail(log_path, 32 * 1024);
    let hw = crate::hardware::detect();
    let vram_gb = hw.vram_bytes.map_or(0, |b| b >> 30);
    let ram_gb = hw.total_ram_bytes.map_or(0, |b| b >> 30);
    let hw_line = format!(
        "{} ({} GB VRAM) | {} GB RAM | {}T | {}",
        hw.gpu.as_deref().unwrap_or("Unknown GPU"),
        vram_gb,
        ram_gb,
        hw.logical_cores,
        hw.os,
    );
    let username = std::env::var("USERNAME").ok();
    analyze_crash_doctor(
        kind,
        report.exit.code(),
        diag_summary,
        &crash_tail,
        &log_tail,
        &hw_line,
        username.as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A child that would run 60 s, as a game does until it is stopped.
    fn long_child() -> Child {
        Command::new("cmd.exe")
            .args(["/c", "ping -n 60 localhost >nul"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap()
    }

    #[test]
    fn the_close_command_reaches_only_a_window_the_layer_took_over() {
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, MSG, PM_REMOVE, PeekMessageW, SC_CLOSE, SetPropW, WINDOW_EX_STYLE,
            WM_SYSCOMMAND, WS_OVERLAPPED,
        };
        use windows::core::w;

        // SAFETY: two hidden windows of this test's own, on this thread,
        // destroyed below; the property is a marker, never read through.
        unsafe {
            let make = || {
                CreateWindowExW(WINDOW_EX_STYLE(0), w!("STATIC"), w!(""), WS_OVERLAPPED, 0, 0, 10, 10, None, None, None, None)
                    .unwrap()
            };
            let (layer, plain) = (make(), make());
            SetPropW(layer, w!("larp.wndproc"), Some(HANDLE(1 as _))).unwrap();
            assert!(ask_game_to_close(std::process::id()));
            // The posted commands, read off this thread's queue.
            let mut closed = Vec::new();
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_SYSCOMMAND && msg.wParam.0 & 0xFFF0 == SC_CLOSE as usize {
                    closed.push(msg.hwnd);
                }
            }
            assert_eq!(closed, [layer]);
            let _ = DestroyWindow(layer);
            let _ = DestroyWindow(plain);
        }
    }

    #[test]
    fn a_game_is_ended_outright_once_its_grace_is_over_and_a_finished_one_is_left_alone() {
        let child = long_child();
        let pid = child.id();
        let active = Arc::new(Mutex::new(Active { kind: Some(Kind::Play), child: Some(child), cancelled: true }));
        // No window of the layer's to ask: nothing is sent.
        assert!(!ask_game_to_close(pid));
        let started = Instant::now();
        end_after_grace(&active, pid, Duration::from_millis(300));
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(300) && waited < Duration::from_secs(5), "{waited:?}");
        let mut guard = active.lock().unwrap();
        let ended = guard.child.as_mut().unwrap().wait().unwrap();
        assert!(!ended.success());
        drop(guard);
        // Another run's child (another pid): returns at once, nothing ended.
        let other = long_child();
        let mut active = Active { kind: Some(Kind::Play), child: Some(other), cancelled: false };
        let shared = Mutex::new(Active { kind: None, child: active.child.take(), cancelled: false });
        let started = Instant::now();
        end_after_grace(&shared, pid, Duration::from_secs(30));
        assert!(started.elapsed() < Duration::from_secs(1));
        let mut guard = shared.lock().unwrap();
        let child = guard.child.as_mut().unwrap();
        assert!(child.try_wait().unwrap().is_none());
        child.kill().unwrap();
    }

    #[test]
    fn breakpoint_hints_require_the_actual_game_fault_site() {
        let diagnose = |tail: &str| diagnose_run(Kind::Play, Some(0x8000_0003_u32 as i32), None, tail);
        let direct = "unhandled exception 0x80000003 at larp-image-test.dll+0x2219650";
        // #485: +0x2219650 was frame 1. The breakpoint was at +0x22106e0.
        let frame = "larp: unhandled exception 0x80000003 at larp-image-test.dll+0x22106e0\n\
                     #1  larp-image-test.dll+0x2219650\n#2  larp-image-test.dll+0x2237178";
        for tail in [
            frame.to_owned(),
            format!("{direct}\n{frame}"),
            format!("{direct}0"),
            direct.replace("larp-image-test", "other"),
            direct.replace("0x80000003", "0xc0000005"),
            direct.replace("unhandled exception", "first-chance exception"),
        ] {
            let message = diagnose(&tail);
            assert!(!message.contains("DLAA") && !message.contains("appdata0"), "{message}");
        }
        for header in [direct.to_owned(), format!("larp: {direct}")] {
            assert!(diagnose(&header).contains("If you use Native/DLAA"));
        }
    }

    #[test]
    fn crash_record_is_scoped_to_this_process_and_launch() {
        let log = format!(
            "unix time 17, process 42\nlarp: panic on thread \"worker\": os error 1455\n\
             unix time 19, process 42\nlarp: unhandled exception 0xc000001d at vodka.exe+0x28589f\n{}\
             unix time 20, process 142\nlarp: host GPU failure: device removed\n",
            "  #1  other.dll+0x1\n".repeat(40)
        );
        let record = latest_crash_record(&log, 42, 18).unwrap();
        assert!(record.starts_with("larp: unhandled exception"));
        assert!(!record.contains("1455") && !record.contains("device removed"));
        assert_eq!(latest_crash_record(&log, 42, 20), None);
        assert_eq!(latest_crash_record(&log, 2, 18), None);
    }

    #[test]
    fn illegal_instruction_only_reports_a_matching_site() {
        let code = Some(0xC000_001D_u32 as i32);
        let tail = "larp: unhandled exception 0xc000001d at vodka.exe+0x28589f (code 07 85 e9)";
        let message = diagnose_run(Kind::Play, code, None, tail);
        assert!(message.contains("illegal instruction (0xC000001D) at vodka.exe+0x28589f"));
        assert!(!message.contains("07 85"));
        for invalid in [
            String::new(),
            tail.replace("28589f", "xyz"),
            format!("{tail}\nlarp: unhandled exception 0xc0000005 at other.dll+0x1"),
        ] {
            let text = diagnose_run(Kind::Shaders, code, None, &invalid);
            assert!(text.starts_with("Prepare Shaders stopped on an illegal instruction (0xC000001D)."));
        }
    }

    #[test]
    fn gpu_exits_keep_their_code_even_after_a_caught_panic() {
        for code in [0x887A_0005_u32, 0x887A_0006, 0x887A_0007] {
            for kind in [Kind::Play, Kind::Shaders] {
                let text = diagnose_run(kind, Some(code as i32), Some("panicked at mips.rs:42"), "");
                assert!(text.starts_with(&format!("GPU failure (0x{code:08X})")), "{text}");
            }
        }
    }

    #[test]
    fn fast_fail_needs_evidence_before_identifying_a_cause() {
        let panic = Some("panicked at mips.rs:42");
        let code = Some(0xC000_0409_u32 as i32);
        for exit in [code, Some(101)] {
            let text = diagnose_run(Kind::Play, exit, panic, "");
            assert!(text.contains("internal DAIRI error") && text.contains("mips.rs:42"));
            let pagefile = diagnose_run(Kind::Play, exit, panic, "The paging file is too small (os error 1455)");
            assert!(pagefile.contains("os error 1455"));
            let memory = diagnose_run(Kind::Play, exit, panic, "LLVM ERROR: out of memory");
            assert!(memory.contains("LLVM") && !memory.contains("1455"));
            let gpu = diagnose_run(Kind::Play, exit, panic, "larp: host GPU failure: device removed");
            assert!(gpu.contains("GPU failure") && !gpu.contains("internal DAIRI error"));
        }
        let fault = "unhandled exception 0xc0000409 at other.dll+0x1234";
        for text in [
            diagnose_run(Kind::Play, code, None, ""),
            diagnose_run(Kind::Play, code, panic, fault),
            diagnose_run(Kind::Play, Some(0xC000_0005_u32 as i32), panic, ""),
        ] {
            assert!(!text.contains("internal DAIRI error") && !text.contains("VRAM"), "{text}");
        }
    }

    #[test]
    fn cpp_exceptions_show_what_was_thrown() {
        let tail = "unhandled exception 0xe06d7363 at KERNELBASE.dll+0xc569a (C++ .J = 0x887e0003 thrown)\ntitle said: D3D12 XDXR Error:";
        let message = diagnose_run(Kind::Play, Some(0xE06D_7363_u32 as i32), None, tail);
        assert!(message.contains("0xE06D7363"), "{message}");
        assert!(message.contains("D3D12 XDXR Error:"), "{message}");
        let message = diagnose_run(Kind::Play, Some(0xE06D_7363_u32 as i32), None, "");
        assert!(message.contains("Update your GPU driver"), "{message}");
        assert!(!message.contains("exit code"), "{message}");
    }

    #[test]
    fn shader_prepare_crashes_get_their_own_advice() {
        let message = diagnose_run(Kind::Shaders, Some(0xC000_0005_u32 as i32), None, "");
        assert!(message.contains("Prepare Shaders again"), "{message}");
        assert!(!message.contains("MFG"), "{message}");
    }

    #[test]
    fn panics_are_not_reported_as_vram_problems() {
        let text = diagnose_panic(
            Kind::Shaders,
            Some(101),
            "panicked at crates\\larp-shader\\src\\emit\\bitcode\\opt.rs:4211:27:",
        );
        assert!(text.contains("internal DAIRI error (0x00000065)"));
        assert!(text.contains("opt.rs:4211"));
        assert!(!text.contains("VRAM"));
    }

    #[test]
    fn shader_progress_accepts_both_cli_formats() {
        assert_eq!(progress("PROGRESS 4/12 compiling"), Some((4, 12)));
        assert_eq!(
            progress("programs     59 translated of 60 (600 IR instructions)"),
            Some((59, 60))
        );
        assert_eq!(progress("PROGRESS 0/0"), None);
        // The held title's line.
        let held = "PROGRESS 25234/80583 pipelines eta_s=1317";
        assert_eq!(progress(held), Some((25_234, 80_583)));
        assert_eq!(eta(held), Some(1_317));
        assert_eq!(eta("PROGRESS 900/80900 pipelines"), None);
        assert_eq!(eta("programs 59 translated of 60 eta_s=4"), None);
        assert_eq!(progress("containers   10 (1 duplicates skipped)"), None);
    }

    #[test]
    fn play_falls_back_only_for_missing_saved_bindings() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let game = root.join("game");
        fs::create_dir_all(&game).unwrap();
        fs::create_dir_all(root.join("shader-replace")).unwrap();
        fs::write(game.join(GAME_EXE), b"exe").unwrap();
        let mut config = Config {
            paths: config::Paths {
                game_dir: game.clone(),
                larp_exe: root.join("vodka.exe"),
                data_dir: root.join("data"),
                cache_dir: root.join("cache"),
                bindings: root.join("moved").join("bindings.ini"),
                ..Default::default()
            },
            ..Default::default()
        };
        let selected = |cfg: &Config| {
            let child = prepare_command(cfg, root, Kind::Play).unwrap();
            child
                .get_envs()
                .find(|(k, _)| *k == "LARP_MNK_BINDINGS")
                .and_then(|(_, v)| v.map(PathBuf::from))
                .unwrap()
        };
        let default = game.join("bindings.ini");
        assert_eq!(selected(&config), default);
        assert!(default.is_file() && !config.paths.bindings.exists());
        fs::write(&default, b"existing custom bindings").unwrap();
        assert_eq!(selected(&config), default);
        assert_eq!(fs::read(&default).unwrap(), b"existing custom bindings");
        config.paths.bindings = root.join("custom.ini");
        fs::write(&config.paths.bindings, b"custom").unwrap();
        assert_eq!(selected(&config), config.paths.bindings);
        config.paths.bindings = game.join(GAME_EXE);
        let err = prepare_command(&config, root, Kind::Play).unwrap_err();
        assert!(format!("{err:#}").contains("Key bindings file"));
    }

    #[test]
    fn play_sets_dlss_int8_environment_only_when_enabled() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("launcher");
        let game = temp.path().join("game");
        let runtime = game.join("bin").join("dlss-int8");
        fs::create_dir_all(&runtime).unwrap();
        fs::write(runtime.join("dlssg_sm86.dll"), b"marker").unwrap();
        fs::write(game.join(GAME_EXE), b"exe").unwrap();
        let mut config = Config {
            paths: config::Paths {
                game_dir: game,
                larp_exe: root.join("vodka.exe"),
                data_dir: temp.path().join("data"),
                cache_dir: temp.path().join("cache"),
                ..Default::default()
            },
            ..Default::default()
        };

        let child = prepare_command(&config, &root, Kind::Play).unwrap();
        assert!(child.get_envs().all(|(key, value)| {
            !key.to_string_lossy().starts_with("LARP_DLSS_INT8") || value.is_none()
        }));

        config.launch.dlss_int8 = "m-int8".into();
        let child = prepare_command(&config, &root, Kind::Play).unwrap();
        let env: std::collections::HashMap<_, _> = child.get_envs().collect();
        assert_eq!(
            env[std::ffi::OsStr::new("LARP_DLSS_INT8")],
            Some(std::ffi::OsStr::new("m-int8"))
        );
        assert_eq!(
            env[std::ffi::OsStr::new("LARP_DLSS_INT8_DIR")],
            Some(runtime.as_os_str())
        );
    }

    #[test]
    fn mfg_first_launch_menu_is_marked_seen() {
        assert_eq!(mfg_menu_marked_seen("").unwrap(), "[Overlay]\r\nFirstLaunchMenuShown=1\r\n");
        assert_eq!(
            mfg_menu_marked_seen("[Overlay]\nLayoutScale=1.5\n[Diagnostics]\nLogging=0\n").unwrap(),
            "[Overlay]\r\nLayoutScale=1.5\r\nFirstLaunchMenuShown=1\r\n[Diagnostics]\r\nLogging=0\r\n"
        );
        assert_eq!(
            mfg_menu_marked_seen("[Overlay]\r\nFirstLaunchMenuShown=0\r\n").unwrap(),
            "[Overlay]\r\nFirstLaunchMenuShown=1\r\n"
        );
        assert_eq!(mfg_menu_marked_seen("[overlay]\nFirstLaunchMenuShown = 1\n"), None);
        assert_eq!(
            mfg_menu_marked_seen("[Diagnostics]\nLogging=0").unwrap(),
            "[Diagnostics]\r\nLogging=0\r\n\r\n[Overlay]\r\nFirstLaunchMenuShown=1\r\n"
        );
    }

    #[test]
    fn mfg_unlocker_auto_resolves_and_requires_streamline() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("bin");
        let game = temp.path().join("game");
        let mfg = root.join("mfg").join("MFGUnlocker.dll");
        fs::create_dir_all(mfg.parent().unwrap()).unwrap();
        fs::write(&mfg, b"dll").unwrap();

        let mut launch = config::LaunchOptions::default();
        assert!(!launch.use_mfg_unlocker);
        assert_eq!(resolve_mfg_unlocker(&root, &game, &launch, true, false).unwrap(), None);
        launch.use_mfg_unlocker = true;
        assert_eq!(
            resolve_mfg_unlocker(&root, &game, &launch, false, false).unwrap(),
            None
        );
        assert_eq!(
            resolve_mfg_unlocker(&root, &game, &launch, true, false).unwrap(),
            Some(mfg.clone())
        );
        // Blackwell (RTX 50-series) uses native Streamline MFG and must skip MFGUnlocker.dll (#1070).
        assert_eq!(
            resolve_mfg_unlocker(&root, &game, &launch, true, true).unwrap(),
            None
        );

        launch.use_mfg_unlocker = false;
        assert_eq!(
            resolve_mfg_unlocker(&root, &game, &launch, true, false).unwrap(),
            None
        );
    }

    /// Every `"LARP_*"` key literal in `prepare_command`'s source, so a key added there later
    /// without adding it to [`MANAGED_LARP_ENV_KEYS`] fails this test.
    fn prepare_command_literal_keys() -> Vec<String> {
        let source = include_str!("process.rs");
        let start = source.find("fn prepare_command(").expect("prepare_command in process.rs");
        // (up to its closing brace, the first line that is only `}`, whatever the line endings)
        let mut keys = Vec::new();
        let mut closed = false;
        for line in source[start..].lines() {
            if line.trim_end() == "}" {
                closed = true;
                break;
            }
            let mut rest = line;
            while let Some(at) = rest.find("\"LARP_") {
                let tail = &rest[at + 1..];
                let end = tail.find('"').expect("closing quote");
                keys.push(tail[..end].to_owned());
                rest = &tail[end + 1..];
            }
        }
        assert!(closed, "end of prepare_command");
        keys
    }

    #[test]
    fn every_key_prepare_command_sets_is_managed() {
        let literals = prepare_command_literal_keys();
        // (a sanity check that the scan found the body: these are set on every launch)
        for key in ["LARP_LOG", "LARP_GAME_DIR", "LARP_RT", "LARP_NO_TEARING", "LARP_XESS_FG", "LARP_XESS_PATH"] {
            assert!(literals.iter().any(|k| k == key), "{key} not found in prepare_command");
        }
        for key in &literals {
            assert!(is_managed_larp_env(key), "{key} is set by prepare_command but not managed");
        }
        for def in SETTINGS {
            if let Some(key) = def.env {
                assert!(is_managed_larp_env(&key.to_ascii_uppercase()), "SETTINGS env key {key} not managed");
            }
        }

        // And what a launch with every optional key turned on really sets.
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("launcher");
        let game = temp.path().join("game");
        let runtime = game.join("bin").join("dlss-int8");
        fs::create_dir_all(&runtime).unwrap();
        fs::write(runtime.join("dlssg_sm86.dll"), b"marker").unwrap();
        fs::write(game.join(GAME_EXE), b"exe").unwrap();
        let mut config = Config {
            paths: config::Paths {
                game_dir: game,
                larp_exe: root.join("vodka.exe"),
                data_dir: temp.path().join("data"),
                cache_dir: temp.path().join("cache"),
                ..Default::default()
            },
            ..Default::default()
        };
        let launch = &mut config.launch;
        launch.resolution = "1920x1080".into();
        launch.dlss_preset = "k".into();
        launch.dlss_int8 = "m-int8".into();
        launch.ultimate_edition = true;
        launch.allow_tearing = false;
        launch.ds_triggers = false;
        launch.ds_haptics = false;
        launch.ds_trigger_strength = "weak".into();
        launch.ds_lightbar = "off".into();
        launch.mip_bias = Some(-0.5);
        launch.kept_mips_mb = Some(1024);
        launch.dstorage_cache_gb = Some(4);
        let child = prepare_command(&config, &root, Kind::Play).unwrap();
        let set: Vec<String> = child
            .get_envs()
            .filter(|(_, value)| value.is_some())
            .map(|(key, _)| key.to_string_lossy().to_ascii_uppercase())
            .filter(|key| key.starts_with("LARP_"))
            .collect();
        for key in ["LARP_RESOLUTION", "LARP_NO_TEARING", "LARP_MIP_BIAS", "LARP_KEPT_MIPS_MB", "LARP_DSTORAGE_CACHE_GB"] {
            assert!(set.iter().any(|k| k == key), "{key} not set by the test launch");
        }
        for key in &set {
            assert!(is_managed_larp_env(key), "{key} is set by prepare_command but not managed");
        }
    }

    #[test]
    fn unmanaged_larp_overrides_pass_through() {
        for key in [
            "LARP_PIPELINE_WORKERS",
            "LARP_SL_BUFFERS",
            "LARP_RT_FAST_TRACE",
            "LARP_SLFG_NO_CAMERA",
            "LARP_SHADER_OPT",
            "LARP_NO_MODS",
        ] {
            assert!(!is_managed_larp_env(key), "{key} is a user override and must not be cleared");
        }
        // (a managed key matches whatever case the variable was set in)
        assert!(is_managed_larp_env("LARP_RESOLUTION"));
        assert!(is_managed_larp_env("DAIRI_RESOLUTION"));
        assert!(is_managed_larp_env("DAIRI_KEEP_MESH_PIPELINES"));
        assert!(is_managed_larp_env("LARP_CACHE_DIR"));
    }

    #[test]
    fn dairi_exp_overrides_pass_through_untouched_and_are_listed() {
        use std::ffi::OsStr;
        // Never cleared from the launcher's environment, never set by it.
        for key in ["DAIRI_EXP_THIN_SHARDS8", "DAIRI_EXP_DSTORAGE_SLOTS", "DAIRI_EXP_SENDPREP_CPU_BOUND"] {
            assert!(!is_managed_larp_env(key), "{key} would be cleared");
        }
        // Custom Env keeps them as typed.
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("launcher");
        let game = temp.path().join("game");
        fs::create_dir_all(&game).unwrap();
        fs::write(game.join(GAME_EXE), b"exe").unwrap();
        let mut config = Config {
            paths: config::Paths {
                game_dir: game,
                larp_exe: root.join("dairi.exe"),
                data_dir: temp.path().join("data"),
                cache_dir: temp.path().join("cache"),
                ..Default::default()
            },
            ..Default::default()
        };
        config.launch.custom_env = "DAIRI_EXP_DSTORAGE_SLOTS=8\nDAIRI_EXP_THIN_FAST_PROMOTE=1\n".into();
        let child = prepare_command(&config, &root, Kind::Play).unwrap();
        let env: std::collections::HashMap<_, _> = child.get_envs().collect();
        assert_eq!(env[OsStr::new("DAIRI_EXP_DSTORAGE_SLOTS")], Some(OsStr::new("8")));
        assert_eq!(env[OsStr::new("DAIRI_EXP_THIN_FAST_PROMOTE")], Some(OsStr::new("1")));
        assert!(child.get_envs().all(|(key, value)| {
            !key.to_string_lossy().to_ascii_uppercase().starts_with(EXP_PREFIX) || value.is_some()
        }), "a DAIRI_EXP_* key was removed");

        // What dairi.exe starts with: the parent's, overridden by Custom Env.
        let parent = [
            ("DAIRI_EXP_THIN_SHARDS8".to_owned(), "1".to_owned()),
            ("dairi_exp_dstorage_slots".to_owned(), "4".to_owned()),
            ("DAIRI_EXP_GONE".to_owned(), "1".to_owned()),
            ("DAIRI_TRAINER".to_owned(), "1".to_owned()),
            ("PATH".to_owned(), "x".to_owned()),
        ];
        let set = [
            (OsStr::new("DAIRI_EXP_DSTORAGE_SLOTS"), Some(OsStr::new("8"))),
            (OsStr::new("DAIRI_EXP_GONE"), None),
            (OsStr::new("LARP_LOG"), Some(OsStr::new("info"))),
        ];
        assert_eq!(
            active_exp_overrides(parent, set),
            ["DAIRI_EXP_DSTORAGE_SLOTS=8", "DAIRI_EXP_THIN_SHARDS8=1"]
        );
        assert!(active_exp_overrides(Vec::new(), child.get_envs()).len() == 2);
        assert!(active_exp_overrides([("PATH".to_owned(), "x".to_owned())], []).is_empty());
    }

    #[test]
    fn custom_env_strips_matching_quotes_so_quoted_and_plain_values_match() {
        let parsed = parse_custom_env(
            "DAIRI_EXP_SENDPREP_CPU_BOUND=\"1\"\nDAIRI_EXP_THIN_SHARDS8='1'\nDAIRI_EXP_THIN_FAST_PROMOTE = \" 1 \" \nDAIRI_EXP_DSTORAGE_SLOTS=8\nHALF=\"1\nMIXED=\"1'\nEMPTY=\"\"\nINNER=a\"b\"c\n",
        );
        assert_eq!(
            parsed,
            vec![
                ("DAIRI_EXP_SENDPREP_CPU_BOUND".into(), "1".into()),
                ("DAIRI_EXP_THIN_SHARDS8".into(), "1".into()),
                ("DAIRI_EXP_THIN_FAST_PROMOTE".into(), "1".into()),
                ("DAIRI_EXP_DSTORAGE_SLOTS".into(), "8".into()),
                ("HALF".into(), "\"1".into()),
                ("MIXED".into(), "\"1'".into()),
                ("EMPTY".into(), "".into()),
                ("INNER".into(), "a\"b\"c".into()),
            ]
        );
        assert_eq!(unquote_env_value("\""), "\"");
    }

    #[test]
    fn custom_env_parser_handles_comments_and_rejects_malformed_keys() {
        let parsed = parse_custom_env(
            "# comment\nDAIRI_TRAINER=1\n\n  LARP_PIPELINE_WORKERS = 12 \n123BAD=nope\nNO_EQUALS\nDAIRI_LOG=debug\n",
        );
        assert_eq!(
            parsed,
            vec![
                ("DAIRI_TRAINER".into(), "1".into()),
                ("LARP_PIPELINE_WORKERS".into(), "12".into()),
                ("DAIRI_LOG".into(), "debug".into()),
            ]
        );
    }

    #[test]
    fn custom_legacy_gpu_gate_overrides_inherited_canonical_gate() {
        let pairs = custom_env_for_launch("larp_barrier_batch=off\nLARP_HEAP_RING=0\nDAIRI_HEAP_RING=1\nLARP_BARRIER_BATCH=on\nLARP_OTHER=4");
        assert!(pairs.contains(&("DAIRI_BARRIER_BATCH".into(), "on".into())));
        assert_eq!(pairs.iter().filter(|(key, _)| key == "DAIRI_HEAP_RING").count(), 1);
        assert!(pairs.contains(&("DAIRI_HEAP_RING".into(), "1".into())));
        assert!(!pairs.iter().any(|(key, _)| key == "DAIRI_OTHER"));
    }

    #[test]
    fn crash_doctor_categorizes_faults_and_sanitizes_user_paths() {
        assert!(is_managed_larp_env("DAIRI_SUBMIT_AHEAD"));
        assert!(is_managed_larp_env("LARP_SUBMIT_AHEAD"));

        // Sanitizer must scrub drive user paths, POSIX user paths, and literal %USERNAME%.
        let dirty = "Fault at C:\\Users\\SecretUser\\Downloads\\dairi\\dairi.exe and d:/users/AnotherName/game plus user SecretUser";
        let clean = sanitize_bug_report(dirty, Some("SecretUser"));
        assert!(!clean.contains("SecretUser"), "username leaked: {clean}");
        assert!(!clean.contains("AnotherName"), "path user leaked: {clean}");
        assert!(clean.contains("C:\\Users\\<REDACTED>\\Downloads\\dairi\\dairi.exe"), "{clean}");
        assert!(clean.contains("d:/Users/<REDACTED>/game"), "{clean}");

        // Category 1: GPU TDR
        let tdr = analyze_crash_doctor(
            Kind::Play,
            Some(0x887A_0006_u32 as i32),
            "GPU failure (0x887A0006)",
            "DRED breadcrumb fault at C:\\Users\\Alice\\dairi",
            "",
            "RTX 5060 Ti (16 GB VRAM) | 32 GB RAM | 16T",
            Some("Alice"),
        );
        assert_eq!(tdr.category, "GPU TDR");
        assert!(!tdr.sanitized_report.contains("Alice"));

        // Category 2: VRAM Pressure
        let oom = analyze_crash_doctor(
            Kind::Play,
            Some(101),
            "Windows ran out of virtual memory / pagefile (os error 1455)",
            "",
            "LLVM ERROR: out of memory",
            "RTX 3070 (8 GB VRAM)",
            Some("Bob"),
        );
        assert_eq!(oom.category, "VRAM Pressure");

        // Category 3: External Mod / Proxy DLL Crash (NightHAWK.dll)
        let mod_crash = analyze_crash_doctor(
            Kind::Play,
            Some(0xC000_0005_u32 as i32),
            "Crash (0xC0000005)",
            "larp: unhandled exception 0xc0000005 at NightHAWK.dll+0x4210",
            "",
            "RTX 4080 (16 GB VRAM)",
            None,
        );
        assert_eq!(mod_crash.category, "External Mod / Proxy DLL Crash");
        assert!(mod_crash.title.contains("NightHAWK.dll"));

        // Category 3b: Exact v1.2.0 regression — #5 dxgi.dll+0x1d0f7c proxy crash MUST NOT blame MFG-Unlocker.
        let dxgi_stack = concat!(
            "larp: unhandled exception 0xc0000005 at ntdll.dll+0x44a10\n",
            "  #0  ntdll.dll+0x44a10\n",
            "  #1  dairi.exe+0x110200\n",
            "  #5  dxgi.dll+0x1d0f7c\n",
        );
        let dxgi_diag = diagnose_run(Kind::Play, Some(0xC000_0005_u32 as i32), None, dxgi_stack);
        assert!(dxgi_diag.contains("dxgi.dll"), "{dxgi_diag}");
        assert!(dxgi_diag.contains("version.dll"), "{dxgi_diag}");
        assert!(!dxgi_diag.contains("MFG-Unlocker"), "must never falsely blame MFG-Unlocker: {dxgi_diag}");

        let dxgi_report = analyze_crash_doctor(
            Kind::Play,
            Some(0xC000_0005_u32 as i32),
            &dxgi_diag,
            dxgi_stack,
            "",
            "RTX 5060 Ti (16 GB VRAM)",
            None,
        );
        assert_eq!(dxgi_report.category, "External Mod / Proxy DLL Crash");
        assert!(dxgi_report.title.contains("dxgi.dll"));
        assert_eq!(dxgi_report.culprit_module.as_deref(), Some("dxgi.dll"));
        assert!(dxgi_report.suggestion.contains("version.dll"));
        assert!(!dxgi_report.suggestion.contains("MFG-Unlocker"));

        // Category 4: Missing Runtime
        let rt = analyze_crash_doctor(
            Kind::Play,
            Some(0xC000_0135_u32 as i32),
            "Missing runtime DLL",
            "",
            "D3D12Core.dll not found",
            "RTX 4070 (12 GB VRAM)",
            None,
        );
        assert_eq!(rt.category, "Missing Runtime");

        // Category 5: Driver Reset
        let drv = analyze_crash_doctor(
            Kind::Play,
            Some(0xC000_0005_u32 as i32),
            "Crash in NVIDIA driver",
            "larp: unhandled exception 0xc0000005 at nvwgf2umx.dll+0x112233",
            "",
            "RTX 4090 (24 GB VRAM)",
            None,
        );
        assert_eq!(drv.category, "Driver Reset");
    }

    #[test]
    fn safe_mode_and_rt_off_apply_expected_env_without_mutating_config() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("bin");
        let game = temp.path().join("game");
        fs::create_dir_all(root.join("shader-replace")).unwrap();
        fs::create_dir_all(&game).unwrap();
        fs::write(game.join(GAME_EXE), b"exe").unwrap();

        let mut config = Config {
            paths: config::Paths {
                game_dir: game,
                larp_exe: root.join("dairi.exe"),
                data_dir: temp.path().join("data"),
                cache_dir: temp.path().join("cache"),
                ..Default::default()
            },
            ..Default::default()
        };
        config.launch.rt = "off".into();
        config.launch.submit_ahead = "on".into();
        let saved_before = config.clone();

        let mut cmd = prepare_command(&config, &root, Kind::Play).unwrap();
        apply_safe_mode_overrides(&mut cmd);
        let envs: std::collections::HashMap<_, _> = cmd.get_envs().collect();
        assert_eq!(envs[std::ffi::OsStr::new("DAIRI_RT")], Some(std::ffi::OsStr::new("off")));
        assert_eq!(envs[std::ffi::OsStr::new("LARP_RT")], Some(std::ffi::OsStr::new("off")));
        assert_eq!(envs[std::ffi::OsStr::new("DAIRI_NO_MODS")], Some(std::ffi::OsStr::new("1")));
        assert_eq!(envs[std::ffi::OsStr::new("LARP_NO_MODS")], Some(std::ffi::OsStr::new("1")));
        assert_eq!(envs[std::ffi::OsStr::new("DAIRI_SUBMIT_AHEAD")], Some(std::ffi::OsStr::new("0")));
        assert_eq!(config, saved_before, "safe mode must not mutate saved config");
    }
}
