#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod bindings;
mod config;
mod hardware;
mod maxperf;
mod pcsetup;
mod power;
mod process;
mod runtimes;
mod save_import;
mod settings;
mod updater;

use std::{
    fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result, ensure};
use config::{Config, LaunchOptions, validate_path};
use serde::Serialize;
use settings::Values;
use tauri::{AppHandle, Manager, State, WindowEvent, async_runtime};

#[derive(Clone)]
struct Launcher {
    base: PathBuf,
    operations: Arc<Mutex<()>>,
    settings_io: Arc<Mutex<()>>,
    runner: process::Runner,
}

type Reply<T> = std::result::Result<T, String>;

fn reply<T>(result: Result<T>) -> Reply<T> {
    result.map_err(|error| format!("{error:#}"))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Bootstrap {
    app_version: String,
    system_language: Option<String>,
    config: Config,
    config_path: PathBuf,
    default_launch: LaunchOptions,
    definitions: Vec<settings::Definition>,
    notice: Option<String>,
}

#[tauri::command]
fn bootstrap(state: State<'_, Launcher>) -> Bootstrap {
    let (config, notice) = match Config::load(&state.base) {
        Ok(config) => (config, None),
        Err(error) => (Config::initial(&state.base), Some(format!("{error:#}"))),
    };
    Bootstrap {
        app_version: updater::CURRENT_VERSION.to_owned(),
        system_language: config::system_language(),
        config,
        config_path: state.base.join("launcher-config.json"),
        default_launch: LaunchOptions::default(),
        definitions: settings::definitions(),
        notice,
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct ModEntry {
    name: String,
    file_name: String,
    enabled: bool,
    size_bytes: u64,
    is_nighthawk: bool,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ModsStatus {
    count: usize,
    disabled_count: usize,
    has_nighthawk: bool,
    dir: String,
    entries: Vec<ModEntry>,
    conflicts: Vec<power::ModConflict>,
}

/// Validates a single-segment mod filename (no path traversal) and returns
/// `(display_name, enabled)`. Accepts `.dll`, `.asi`, `.dll.disabled`, `.asi.disabled`.
fn parse_mod_filename(file_name: &str) -> Option<(String, bool)> {
    if file_name.is_empty()
        || file_name.contains('/')
        || file_name.contains('\\')
        || file_name.contains(':')
        || file_name.contains("..")
    {
        return None;
    }
    let lower = file_name.to_ascii_lowercase();
    if let Some(stem) = lower
        .strip_suffix(".dll.disabled")
        .or_else(|| lower.strip_suffix(".asi.disabled"))
    {
        if stem.is_empty() {
            return None;
        }
        let base_len = file_name.len() - ".disabled".len();
        return Some((file_name[..base_len].to_owned(), false));
    }
    if lower.ends_with(".dll") || lower.ends_with(".asi") {
        let stem_len = file_name.len() - 4;
        if stem_len == 0 {
            return None;
        }
        return Some((file_name.to_owned(), true));
    }
    None
}

fn toggled_mod_filename(file_name: &str) -> Result<(String, bool)> {
    let (display, enabled) =
        parse_mod_filename(file_name).context("Unsupported or unsafe mod file name")?;
    if enabled {
        Ok((format!("{file_name}.disabled"), false))
    } else {
        Ok((display, true))
    }
}

fn resolve_mods_dir(state: &Launcher, larp_exe: &Path) -> PathBuf {
    if let Some(extra) = std::env::var_os("DAIRI_MODS_DIR")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("LARP_MODS_DIR").filter(|v| !v.is_empty()))
    {
        return PathBuf::from(extra);
    }
    let root = process::runtime_dir(larp_exe).unwrap_or_else(|_| state.base.clone());
    root.join("mods")
}

fn scan_mods_dir(dir: &Path, runtime_root: &Path) -> ModsStatus {
    let mut entries = Vec::new();
    let mut count = 0usize;
    let mut disabled_count = 0usize;
    let mut has_nighthawk = false;
    let mut enabled_names = Vec::new();
    if let Ok(read_dir) = fs::read_dir(dir) {
        for entry in read_dir.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Some((name, enabled)) = parse_mod_filename(file_name) else {
                continue;
            };
            let is_nighthawk = name.to_ascii_lowercase().contains("nighthawk");
            let size_bytes = entry.metadata().map(|m| m.len()).unwrap_or(0);
            if enabled {
                count += 1;
                has_nighthawk |= is_nighthawk;
                enabled_names.push(name.clone());
            } else {
                disabled_count += 1;
            }
            entries.push(ModEntry {
                name,
                file_name: file_name.to_owned(),
                enabled,
                size_bytes,
                is_nighthawk,
            });
        }
    }
    entries.sort_by(|a, b| {
        b.enabled
            .cmp(&a.enabled)
            .then_with(|| b.is_nighthawk.cmp(&a.is_nighthawk))
            .then_with(|| a.name.to_ascii_lowercase().cmp(&b.name.to_ascii_lowercase()))
    });
    let conflicts = power::detect_mod_conflicts(runtime_root, &enabled_names);
    ModsStatus {
        count,
        disabled_count,
        has_nighthawk,
        dir: dir.to_string_lossy().into_owned(),
        entries,
        conflicts,
    }
}

fn toggle_mod_in_dir(dir: &Path, runtime_root: &Path, file_name: &str) -> Result<ModsStatus> {
    let (next_name, _) = toggled_mod_filename(file_name)?;
    let src = dir.join(file_name);
    let dst = dir.join(&next_name);
    ensure!(src.is_file(), "Mod file not found: {file_name}");
    ensure!(!dst.exists(), "Target mod file already exists: {next_name}");
    fs::rename(&src, &dst)
        .with_context(|| format!("Renaming {file_name} to {next_name}"))?;
    Ok(scan_mods_dir(dir, runtime_root))
}

#[tauri::command]
fn mods_status(state: State<'_, Launcher>, larp_exe: PathBuf) -> ModsStatus {
    let root = process::runtime_dir(&larp_exe).unwrap_or_else(|_| state.base.clone());
    let dir = resolve_mods_dir(&state, &larp_exe);
    scan_mods_dir(&dir, &root)
}

#[tauri::command]
fn toggle_mod(state: State<'_, Launcher>, larp_exe: PathBuf, file_name: String) -> Reply<ModsStatus> {
    reply((|| {
        ensure!(
            !state.runner.busy(),
            "Stop DAIRI before enabling or disabling mods."
        );
        let root = process::runtime_dir(&larp_exe).unwrap_or_else(|_| state.base.clone());
        let dir = resolve_mods_dir(&state, &larp_exe);
        toggle_mod_in_dir(&dir, &root, &file_name)
    })())
}

#[tauri::command]
fn open_mods_folder(state: State<'_, Launcher>, larp_exe: PathBuf) -> Reply<()> {
    reply((|| {
        let dir = resolve_mods_dir(&state, &larp_exe);
        fs::create_dir_all(&dir).context("Creating the mods folder")?;
        let explorer = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .context("The Windows folder could not be located")?
            .join("explorer.exe");
        process::command(explorer)
            .arg(dir)
            .spawn()
            .context("Opening the mods folder")?;
        Ok(())
    })())
}

#[tauri::command]
fn quarantine_runtime_dll(
    state: State<'_, Launcher>,
    larp_exe: PathBuf,
    file_name: String,
) -> Reply<ModsStatus> {
    reply((|| {
        ensure!(
            !state.runner.busy(),
            "Stop DAIRI before quarantining proxy DLLs."
        );
        let root = process::runtime_dir(&larp_exe).unwrap_or_else(|_| state.base.clone());
        power::quarantine_proxy_dll(&root, &file_name)?;
        let dir = resolve_mods_dir(&state, &larp_exe);
        Ok(scan_mods_dir(&dir, &root))
    })())
}

#[tauri::command]
fn hardware_info() -> hardware::Hardware {
    hardware::detect()
}

#[tauri::command]
fn auto_tune_hardware(config: Config) -> power::AutoTuneResult {
    let hw = hardware::detect();
    power::compute_auto_tune(&hw, &config)
}

#[tauri::command]
fn analyze_last_session(state: State<'_, Launcher>, config: Config) -> power::SessionAnalysis {
    let hw = hardware::detect();
    let log_path = state.base.join("logs").join("launcher.log");
    let raw = fs::read_to_string(log_path).unwrap_or_default();
    let username = std::env::var("USERNAME").ok();
    power::analyze_session_log(
        &raw,
        &hw,
        &config.launch.submit_ahead,
        config.launch.subrender_workers,
        username.as_deref(),
    )
}

#[tauri::command]
fn tune_from_last_session(state: State<'_, Launcher>, config: Config) -> power::SessionTune {
    let raw = fs::read_to_string(state.base.join("logs").join("launcher.log")).unwrap_or_default();
    let current = settings::load(&config.paths.data_dir).unwrap_or_default();
    power::tune_from_session(&raw, &current, config.launch.perf_over_quality)
}

#[tauri::command]
fn check_path(key: String, path: PathBuf) -> Reply<()> {
    reply(validate_path(&key, &path))
}

#[tauri::command]
fn save_config(state: State<'_, Launcher>, config: Config) -> Reply<()> {
    let _lock = state.settings_io.lock().unwrap();
    reply(config.save(&state.base))
}

#[tauri::command]
fn load_settings(state: State<'_, Launcher>, data_dir: PathBuf) -> Reply<Values> {
    let _lock = state.settings_io.lock().unwrap();
    reply(config::data_dir(&data_dir).and_then(|dir| settings::load(&dir)))
}

#[tauri::command]
fn save_settings(state: State<'_, Launcher>, data_dir: PathBuf, changes: Values) -> Reply<Values> {
    let _lock = state.settings_io.lock().unwrap();
    reply(config::data_dir(&data_dir).and_then(|dir| settings::save(&dir, &changes)))
}

#[tauri::command]
fn load_bindings(
    state: State<'_, Launcher>,
    bindings_path: PathBuf,
    game_dir: PathBuf,
) -> Reply<bindings::BindingsPayload> {
    let _lock = state.settings_io.lock().unwrap();
    let target = bindings::resolve_path(&bindings_path, &game_dir, &state.base);
    reply(bindings::load(&target))
}

#[tauri::command]
fn save_bindings(
    state: State<'_, Launcher>,
    bindings_path: PathBuf,
    game_dir: PathBuf,
    bindings: bindings::Bindings,
) -> Reply<bindings::BindingsPayload> {
    let _lock = state.settings_io.lock().unwrap();
    let target = bindings::resolve_path(&bindings_path, &game_dir, &state.base);
    reply(bindings::save(&target, bindings))
}

#[tauri::command]
fn reset_bindings(
    state: State<'_, Launcher>,
    bindings_path: PathBuf,
    game_dir: PathBuf,
) -> Reply<bindings::BindingsPayload> {
    let _lock = state.settings_io.lock().unwrap();
    let target = bindings::resolve_path(&bindings_path, &game_dir, &state.base);
    reply(bindings::reset(&target))
}

#[tauri::command]
fn start_process(
    app: AppHandle,
    state: State<'_, Launcher>,
    config: Config,
    kind: process::Kind,
    changes: Values,
    safe_mode: Option<bool>,
) -> Reply<()> {
    let _operation = state
        .operations
        .try_lock()
        .map_err(|_| "Runtime installation is in progress".to_owned())?;
    let _settings = state.settings_io.lock().unwrap();
    reply(state.runner.start(
        app,
        &state.base,
        config,
        kind,
        changes,
        safe_mode.unwrap_or(false),
    ))
}

#[tauri::command]
fn stop_process(state: State<'_, Launcher>) -> Reply<()> {
    reply(state.runner.stop())
}

#[tauri::command]
async fn runtime_status(larp_exe: PathBuf) -> Reply<Vec<runtimes::Status>> {
    async_runtime::spawn_blocking(move || {
        let root = process::runtime_dir(&larp_exe).ok();
        runtimes::list(root.as_deref())
    })
    .await
    .map_err(|error| error.to_string())
}

fn runtime_operation(
    state: &Launcher,
    exe: &Path,
    action: impl FnOnce(&Path) -> Result<()>,
) -> Result<Vec<runtimes::Status>> {
    let _operation = state
        .operations
        .try_lock()
        .map_err(|_| anyhow::anyhow!("An installation is already in progress"))?;
    ensure!(
        !state.runner.busy(),
        "Stop the current DAIRI operation before installing runtimes"
    );
    let root = process::runtime_dir(exe)?;
    action(&root)?;
    Ok(runtimes::list(Some(&root)))
}

#[tauri::command]
async fn install_runtimes(
    app: AppHandle,
    state: State<'_, Launcher>,
    larp_exe: PathBuf,
    id: Option<String>,
) -> Reply<Vec<runtimes::Status>> {
    let state = state.inner().clone();
    async_runtime::spawn_blocking(move || {
        reply(runtime_operation(&state, &larp_exe, |root| {
            runtimes::install(&app, root, id.as_deref())
        }))
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
async fn import_runtime(
    app: AppHandle,
    state: State<'_, Launcher>,
    larp_exe: PathBuf,
    id: String,
    files: Vec<PathBuf>,
) -> Reply<Vec<runtimes::Status>> {
    let state = state.inner().clone();
    async_runtime::spawn_blocking(move || {
        reply(runtime_operation(&state, &larp_exe, |root| {
            runtimes::import(&app, root, &id, &files)
        }))
    })
    .await
    .map_err(|error| error.to_string())?
}

#[tauri::command]
async fn check_update() -> Reply<updater::UpdateInfo> {
    async_runtime::spawn_blocking(|| reply(updater::check()))
        .await
        .map_err(|error| error.to_string())?
}

#[tauri::command]
async fn install_update(
    app: AppHandle,
    state: State<'_, Launcher>,
    larp_exe: PathBuf,
) -> Reply<updater::UpdateInfo> {
    let state = state.inner().clone();
    async_runtime::spawn_blocking(move || {
        reply((|| {
            let _operation = state
                .operations
                .try_lock()
                .map_err(|_| anyhow::anyhow!("Another installation or update is already in progress"))?;
            ensure!(
                !state.runner.busy(),
                "Stop DAIRI before installing an update"
            );
            updater::install_and_restart(&app, &state.base, &larp_exe)
        })())
    })
    .await
    .map_err(|error| error.to_string())?
}

/// External utility links the launcher may open. Only these fixed URLs are accepted.
const COMMUNITY_LINKS: &[(&str, &str)] = &[
    ("larpcity-releases", "https://github.com/larpcity/larp/releases"),
    ("nvidia-driver", "https://www.nvidia.com/en-us/geforce/drivers/"),
];

/// The folder `dairi.exe` runs from (its runtimes, the MFG ini), or the
/// launcher's own folder when dairi.exe is not chosen yet.
fn runtime_root(state: &Launcher, config: &Config) -> PathBuf {
    process::runtime_dir(&config.paths.larp_exe).unwrap_or_else(|_| state.base.clone())
}

#[tauri::command]
async fn pc_checks(state: State<'_, Launcher>, config: Config, console: String, texture: String) -> Reply<Vec<pcsetup::Check>> {
    let root = runtime_root(&state, &config);
    async_runtime::spawn_blocking(move || pcsetup::run_checks(&config, &root, &console, &texture))
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn pc_fix(state: State<'_, Launcher>, config: Config, id: String) -> Reply<String> {
    let root = runtime_root(&state, &config);
    let result = async_runtime::spawn_blocking(move || pcsetup::apply(&id, &config, &root))
        .await
        .map_err(|error| error.to_string())?;
    reply(result)
}

#[tauri::command]
async fn streaming_health(state: State<'_, Launcher>, config: Config) -> Reply<power::StreamingHealth> {
    let root = runtime_root(&state, &config);
    async_runtime::spawn_blocking(move || power::streaming_health(&config, &root))
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
async fn diagnostic_bundle(state: State<'_, Launcher>, config: Config) -> Reply<String> {
    let root = runtime_root(&state, &config);
    let base = state.base.clone();
    async_runtime::spawn_blocking(move || {
        let hw = hardware::detect();
        let hardware = format!(
            "gpu            {} (vendor {:#06x}, {} GB)\nram            {} GB, {} logical cores\nos             {}",
            hw.gpu.as_deref().unwrap_or("unknown"),
            hw.vendor_id.unwrap_or(0),
            hw.vram_bytes.map_or(0, |b| b >> 30),
            hw.total_ram_bytes.map_or(0, |b| b >> 30),
            hw.logical_cores,
            hw.os,
        );
        let health = power::streaming_health(&config, &root);
        // The preset check compares the Setup tab's choice, not known here.
        let checks: Vec<(String, String, String)> = pcsetup::run_checks(&config, &root, "", "")
            .into_iter()
            .filter(|c| c.id != "preset")
            .map(|c| (c.title.to_owned(), format!("{:?}", c.status).to_ascii_lowercase(), c.detail))
            .collect();
        let crashes = [config.paths.data_dir.as_path(), root.as_path()]
            .into_iter()
            .filter(|dir| !dir.as_os_str().is_empty())
            .map(|dir| process::read_tail(&dir.join("7952987A").join("crashes.log"), 16 * 1024))
            .find(|text| !text.is_empty())
            .unwrap_or_default();
        // Every session ends with its summary: those are read from far more
        // of the log than the tail the bundle carries.
        let summaries = power::session_summaries(&process::read_tail(&base.join("logs").join("launcher.log"), 16 * 1024 * 1024), 8);
        let settings_ini = std::fs::read_to_string(settings::path(&config.paths.data_dir)).unwrap_or_default();
        let pc = pcsetup::bundle_lines();
        let logs = [
            ("launcher.log", process::read_tail(&base.join("logs").join("launcher.log"), 48 * 1024)),
            ("crashes.log", crashes),
        ];
        let (username, profile, machine) =
            (std::env::var("USERNAME").ok(), std::env::var("USERPROFILE").ok(), std::env::var("COMPUTERNAME").ok());
        let folders = [
            (&config.paths.game_dir, "GAME"),
            (&config.paths.data_dir, "DATA"),
            (&config.paths.cache_dir, "CACHE"),
            (&config.paths.shader_replace, "SHADERS"),
            (&root, "RUNTIME"),
            (&base, "LAUNCHER"),
        ]
        .into_iter()
        .map(|(path, role)| (path.display().to_string(), role))
        .collect();
        let private = power::Private {
            username: username.as_deref(),
            profile: profile.as_deref(),
            machine: machine.as_deref(),
            folders,
        };
        power::diagnostic_bundle(
            updater::CURRENT_VERSION,
            &hardware,
            &pc,
            &health,
            &checks,
            &summaries,
            &settings_ini,
            &logs,
            &private,
        )
    })
    .await
    .map_err(|error| error.to_string())
}

#[tauri::command]
fn find_saves(data_dir: PathBuf, extra: Option<PathBuf>) -> Vec<pcsetup::SaveSource> {
    pcsetup::find_saves(&data_dir, extra.as_deref())
}

#[tauri::command]
fn import_saves(state: State<'_, Launcher>, source: PathBuf, data_dir: PathBuf) -> Reply<String> {
    // Match start_process's lock order and hold both locks through the swap.
    let _operation = state
        .operations
        .try_lock()
        .map_err(|_| "Another launcher operation is in progress".to_owned())?;
    let _settings = state.settings_io.lock().unwrap();
    if state.runner.busy() {
        return Err("Stop the current operation before importing saves.".into());
    }
    reply(save_import::import_saves(&source, &data_dir))
}

#[tauri::command]
fn open_link(name: String) -> Reply<()> {
    reply((|| {
        let url = COMMUNITY_LINKS
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, url)| *url)
            .context("Unknown link")?;
        let explorer = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .context("The Windows folder could not be located")?
            .join("explorer.exe");
        process::command(explorer)
            .arg(url)
            .spawn()
            .context("Opening the link in your browser")?;
        Ok(())
    })())
}

#[tauri::command]
fn open_logs(state: State<'_, Launcher>) -> Reply<()> {
    reply((|| {
        let logs = state.base.join("logs");
        fs::create_dir_all(&logs).context("Creating the logs folder")?;
        let explorer = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .context("The Windows folder could not be located")?
            .join("explorer.exe");
        process::command(explorer)
            .arg(logs)
            .spawn()
            .context("Opening the logs folder")?;
        Ok(())
    })())
}

#[tauri::command]
fn open_quick_folder(state: State<'_, Launcher>, config: Config, target: String) -> Reply<()> {
    reply((|| {
        let dir = match target.as_str() {
            "logs" => state.base.join("logs"),
            "saves" => config.paths.data_dir.join("7952987A"),
            "cache" => config.paths.cache_dir.clone(),
            "root" => process::runtime_dir(&config.paths.larp_exe).unwrap_or_else(|_| state.base.clone()),
            _ => anyhow::bail!("Unknown folder target"),
        };
        fs::create_dir_all(&dir).with_context(|| format!("Creating {}", dir.display()))?;
        let explorer = std::env::var_os("WINDIR")
            .map(PathBuf::from)
            .context("The Windows folder could not be located")?
            .join("explorer.exe");
        process::command(explorer)
            .arg(dir)
            .spawn()
            .context("Opening folder in Explorer")?;
        Ok(())
    })())
}

#[tauri::command]
fn read_custom_backdrop(path: PathBuf) -> Reply<String> {
    reply(power::read_custom_backdrop_data_uri(&path))
}

#[tauri::command]
fn list_benchmarks(state: State<'_, Launcher>, config: Config) -> power::BenchmarkHistory {
    let mut dirs = vec![state.base.join("logs")];
    if let Ok(root) = process::runtime_dir(&config.paths.larp_exe) {
        dirs.push(root.join("logs"));
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        dirs.push(PathBuf::from(local).join("larp").join("logs"));
    }
    let hw = hardware::detect();
    let gpu = hw.gpu.as_deref().unwrap_or("Detected GPU");
    let ram_gb = hw.total_ram_bytes.map_or(0, |b| b >> 30);
    let username = std::env::var("USERNAME").ok();
    power::build_benchmark_history(&dirs, gpu, ram_gb, hw.logical_cores, username.as_deref())
}

#[tauri::command]
fn export_profile(state: State<'_, Launcher>, config: Config, path: PathBuf) -> Reply<()> {
    let _lock = state.settings_io.lock().unwrap();
    reply(power::export_profile_bundle(&path, &config, &state.base))
}

#[tauri::command]
fn import_profile(state: State<'_, Launcher>, config: Config, path: PathBuf) -> Reply<Config> {
    let _lock = state.settings_io.lock().unwrap();
    reply(power::import_profile_bundle(&path, &config, &state.base))
}

#[tauri::command]
fn last_good_config(state: State<'_, Launcher>) -> power::LastGoodInfo {
    power::last_good_info(&state.base)
}

#[tauri::command]
fn restore_last_good_config(state: State<'_, Launcher>, config: Config) -> Reply<Config> {
    reply((|| {
        ensure!(!state.runner.busy(), "Stop DAIRI before restoring a configuration.");
        let _lock = state.settings_io.lock().unwrap();
        power::restore_last_good(&config, &state.base)
    })())
}

#[tauri::command]
fn storage_info(state: State<'_, Launcher>, config: Config) -> power::StorageInfo {
    power::inspect_storage(&config.paths.cache_dir, &config.paths.data_dir, &state.base)
}

#[tauri::command]
fn clear_stale_temp(state: State<'_, Launcher>, config: Config) -> Reply<power::StorageInfo> {
    reply((|| {
        ensure!(
            !state.runner.busy(),
            "Stop DAIRI before clearing temporary files."
        );
        Ok(power::clear_stale_temp_files(
            &config.paths.cache_dir,
            &config.paths.data_dir,
            &state.base,
        ))
    })())
}

#[tauri::command]
fn clear_dstorage_cache(state: State<'_, Launcher>, config: Config) -> Reply<power::StorageInfo> {
    reply((|| {
        ensure!(
            !state.runner.busy(),
            "Stop DAIRI before clearing the DirectStorage cache."
        );
        power::clear_dstorage_store(&config.paths.cache_dir, &config.paths.data_dir, &state.base)
    })())
}

/// The build's identity (`build.rs`), kept in the executable as
/// `DAIRI-BUILD-ID:<id>;` for scripts/build-release.ps1 to check.
#[used]
static BUILD_ID: &str = concat!("DAIRI-BUILD-ID:", env!("DAIRI_BUILD_ID"), ";");

fn main() {
    std::hint::black_box(BUILD_ID);
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            updater::cleanup_old_launcher();
            let user_data = Path::new("F:/UserData");
            let portable = std::env::current_exe()
                .ok()
                .and_then(|exe| exe.parent().map(Path::to_owned))
                .filter(|dir| portable_directory(dir));
            let base = if let Some(dir) = portable {
                dir
            } else if user_data.is_dir() {
                user_data.join("larp-launcher")
            } else {
                app.path().app_config_dir()?
            };
            // "Maximum performance" left on by a launcher or PC that stopped
            // while the game ran is put back now (maxperf.rs).
            if base.join(maxperf::UNDO_FILE).is_file() {
                let mut lines = Vec::new();
                maxperf::undo_left_over(&base, &mut maxperf::System, &mut |line| lines.push(line));
                let _ = fs::create_dir_all(base.join("logs"));
                if let Ok(mut log) =
                    fs::OpenOptions::new().create(true).append(true).open(base.join("logs").join("launcher.log"))
                {
                    use std::io::Write as _;
                    for line in lines {
                        let _ = writeln!(log, "[launcher] {line}");
                    }
                }
            }
            let logs = base.join("logs");
            async_runtime::spawn_blocking(move || {
                use std::io::Write as _;
                let profile = pcsetup::machine_profile();
                let _ = fs::create_dir_all(&logs);
                if let Ok(mut log) = fs::OpenOptions::new().create(true).append(true).open(logs.join("launcher.log")) {
                    let _ = writeln!(log, "[launcher] {profile}");
                }
            });
            let webview_data = base.join("webview");
            fs::create_dir_all(&webview_data)?;
            app.manage(Launcher {
                base,
                operations: Arc::default(),
                settings_io: Arc::default(),
                runner: process::Runner::default(),
            });
            let window = &app.config().app.windows[0];
            tauri::WebviewWindowBuilder::from_config(app, window)?
                .data_directory(webview_data)
                .build()?;
            Ok(())
        })
        .on_window_event(|window, event| {
            if matches!(event, WindowEvent::CloseRequested { .. }) {
                let _ = window.state::<Launcher>().runner.end_now();
            }
        })
        .invoke_handler(tauri::generate_handler![
            bootstrap,
            hardware_info,
            auto_tune_hardware,
            analyze_last_session,
            tune_from_last_session,
            mods_status,
            toggle_mod,
            quarantine_runtime_dll,
            open_mods_folder,
            check_path,
            save_config,
            load_settings,
            save_settings,
            load_bindings,
            save_bindings,
            reset_bindings,
            start_process,
            stop_process,
            runtime_status,
            install_runtimes,
            import_runtime,
            check_update,
            install_update,
            open_logs,
            open_quick_folder,
            read_custom_backdrop,
            list_benchmarks,
            export_profile,
            import_profile,
            last_good_config,
            restore_last_good_config,
            storage_info,
            clear_stale_temp,
            clear_dstorage_cache,
            open_link,
            pc_checks,
            pc_fix,
            streaming_health,
            diagnostic_bundle,
            find_saves,
            import_saves,
        ])
        .run(tauri::generate_context!())
        .expect("DAIRI Launcher failed to start");
}

fn portable_directory(dir: &Path) -> bool {
    dir.join("launcher-config.json").is_file()
        || dir.join("dairi-portable.txt").is_file()
        || dir.join("vodka-portable.txt").is_file()
}

#[test]
fn portable_mode_accepts_a_marker_or_an_existing_configuration() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    assert!(!portable_directory(dir));
    let marker = dir.join("dairi-portable.txt");
    fs::write(&marker, b"").unwrap();
    assert!(portable_directory(dir));
    assert!(!dir.join("launcher-config.json").exists());
    fs::remove_file(&marker).unwrap();
    let legacy = dir.join("vodka-portable.txt");
    fs::write(&legacy, b"").unwrap();
    assert!(portable_directory(dir));
    fs::remove_file(&legacy).unwrap();
    fs::create_dir(&marker).unwrap();
    assert!(!portable_directory(dir));
    fs::write(dir.join("launcher-config.json"), b"{}").unwrap();
    assert!(portable_directory(dir));
}

#[test]
fn mods_scan_and_toggle_enable_disable_safely_and_reject_traversal() {
    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path();
    fs::write(dir.join("NightHAWK.dll"), b"nh").unwrap();
    fs::write(dir.join("camera.asi.disabled"), b"cam").unwrap();
    fs::write(dir.join("readme.txt"), b"ignore").unwrap();

    let st = scan_mods_dir(dir, dir);
    assert_eq!(st.count, 1);
    assert_eq!(st.disabled_count, 1);
    assert!(st.has_nighthawk);
    assert!(st.conflicts.is_empty());
    assert_eq!(st.entries.len(), 2);
    assert_eq!(st.entries[0].name, "NightHAWK.dll");
    assert!(st.entries[0].enabled && st.entries[0].is_nighthawk);
    assert_eq!(st.entries[1].name, "camera.asi");
    assert!(!st.entries[1].enabled);

    // Disable NightHAWK.dll -> NightHAWK.dll.disabled
    let st2 = toggle_mod_in_dir(dir, dir, "NightHAWK.dll").unwrap();
    assert_eq!(st2.count, 0);
    assert_eq!(st2.disabled_count, 2);
    assert!(!st2.has_nighthawk);
    assert!(dir.join("NightHAWK.dll.disabled").is_file());

    // Re-enable camera.asi.disabled -> camera.asi
    let st3 = toggle_mod_in_dir(dir, dir, "camera.asi.disabled").unwrap();
    assert_eq!(st3.count, 1);
    assert_eq!(st3.disabled_count, 1);
    assert!(dir.join("camera.asi").is_file());

    // Reject path traversal and non-mod extensions
    assert!(toggle_mod_in_dir(dir, dir, "../NightHAWK.dll").is_err());
    assert!(toggle_mod_in_dir(dir, dir, "sub\\mod.dll").is_err());
    assert!(toggle_mod_in_dir(dir, dir, "readme.txt").is_err());
}
