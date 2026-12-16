use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use crate::{
    bindings,
    config::{Config, LaunchOptions, Theme},
    process::sanitize_bug_report,
    settings,
    updater,
};

/// Maximum custom backdrop file size accepted by the launcher UI (12 MiB).
const MAX_BACKDROP_BYTES: u64 = 12 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModConflict {
    pub code: String,
    pub severity: String,
    pub title: String,
    pub detail: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub culprit_file: Option<String>,
}

const ROOT_PROXY_DLLS: &[&str] = &["dxgi.dll", "dinput8.dll", "version.dll", "xinput1_3.dll", "winmm.dll"];

/// Detects pre-launch mod conflicts:
/// 1. External proxy DLLs (`dxgi.dll`, `dinput8.dll`, `version.dll`, `xinput1_3.dll`, `winmm.dll`) beside `dairi.exe`.
/// 2. Multiple trainer `.dll`/`.asi` modules enabled simultaneously inside `mods\`.
pub fn detect_mod_conflicts(runtime_root: &Path, enabled_mod_names: &[String]) -> Vec<ModConflict> {
    const TRAINER_MARKERS: &[&str] = &[
        "nighthawk",
        "trainer",
        "menyoo",
        "rampage",
        "simpletrainer",
        "scripthook",
    ];
    let mut conflicts = Vec::new();
    for &proxy in ROOT_PROXY_DLLS {
        let proxy_path = runtime_root.join(proxy);
        if !proxy_path.is_file() {
            continue;
        }
        if proxy == "dxgi.dll" {
            let detail = if enabled_mod_names.is_empty() {
                "Found an external dxgi.dll beside dairi.exe. Proxy dxgi.dll injectors frequently collide with D3D12/Streamline (0xC0000005). Rename it to version.dll or remove it if crashes occur.".to_owned()
            } else {
                format!(
                    "Found an external dxgi.dll beside dairi.exe alongside {} active mod(s) in mods\\. Rename the proxy loader from dxgi.dll to version.dll or remove dxgi.dll to prevent 0xC0000005 crashes.",
                    enabled_mod_names.len()
                )
            };
            conflicts.push(ModConflict {
                code: "dxgi-proxy".into(),
                severity: "warn".into(),
                title: "External dxgi.dll Proxy Detected".into(),
                detail,
                culprit_file: Some("dxgi.dll".into()),
            });
        } else {
            let stem = proxy.trim_end_matches(".dll");
            conflicts.push(ModConflict {
                code: format!("proxy-{stem}"),
                severity: "warn".into(),
                title: format!("External {proxy} Proxy Detected"),
                detail: format!(
                    "Found {proxy} beside dairi.exe. If you encounter startup hangs, controller issues, or crashes, click Quarantine to rename {proxy} safely to {proxy}.disabled."
                ),
                culprit_file: Some(proxy.to_owned()),
            });
        }
    }
    let trainers: Vec<&str> = enabled_mod_names
        .iter()
        .filter(|name| {
            let lower = name.to_ascii_lowercase();
            TRAINER_MARKERS.iter().any(|m| lower.contains(m))
        })
        .map(String::as_str)
        .collect();
    if trainers.len() >= 2 {
        conflicts.push(ModConflict {
            code: "multi-trainer".into(),
            severity: "warn".into(),
            title: "Multiple Trainers Enabled Simultaneously".into(),
            detail: format!(
                "Enabled trainers: {}. Running more than one trainer DLL/ASI at once can cause hotkey collisions or memory corruption — keep only one enabled.",
                trainers.join(", ")
            ),
            culprit_file: None,
        });
    }
    conflicts
}

/// Safely quarantines a root proxy DLL beside `dairi.exe` by renaming `<file>.dll` -> `<file>.dll.disabled`.
pub fn quarantine_proxy_dll(runtime_root: &Path, file_name: &str) -> Result<String> {
    ensure!(
        !file_name.is_empty()
            && !file_name.contains('/')
            && !file_name.contains('\\')
            && !file_name.contains(':')
            && !file_name.contains(".."),
        "Unsafe proxy DLL file name"
    );
    let lower = file_name.to_ascii_lowercase();
    ensure!(
        ROOT_PROXY_DLLS.contains(&lower.as_str()),
        "Only external proxy DLLs beside dairi.exe can be quarantined here"
    );
    let src = runtime_root.join(file_name);
    ensure!(src.is_file(), "Proxy DLL not found: {file_name}");
    let disabled_name = format!("{file_name}.disabled");
    let dst = runtime_root.join(&disabled_name);
    ensure!(!dst.exists(), "Quarantined file already exists: {disabled_name}");
    fs::rename(&src, &dst)
        .with_context(|| format!("Quarantining {file_name} to {disabled_name}"))?;
    Ok(disabled_name)
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AutoTuneResult {
    pub launch: LaunchOptions,
    /// `settings.ini` changes to apply with it: only on AMD (`0x1002`) and
    /// Intel (`0x8086`) cards, so NVIDIA settings are never touched.
    pub settings: settings::Values,
    pub reasons: Vec<String>,
    pub summary: String,
}

/// The upscaler Auto-Tune picks for a non-NVIDIA card by PCI vendor id:
/// XeSS (XMX path) on Intel Arc, FSR on AMD. `None` leaves the user's choice
/// alone (NVIDIA and unknown vendors).
pub fn vendor_upscaler(vendor_id: Option<u32>) -> Option<&'static str> {
    match vendor_id {
        Some(0x8086) => Some("xess"),
        Some(0x1002) => Some("fsr"),
        _ => None,
    }
}

/// Computes optimal universal DAIRI launch configuration across 4C–32T CPUs,
/// 6–32 GB GPUs (NVIDIA/AMD/Intel), and 16–64 GB RAM hosts.
pub fn compute_auto_tune(hw: &crate::hardware::Hardware, current: &Config) -> AutoTuneResult {
    let mut launch = current.launch.clone();
    let mut reasons = Vec::new();
    let vram_gib = hw.vram_bytes.map_or(8.0, |b| b as f64 / (1024.0 * 1024.0 * 1024.0));
    let ram_gib = hw
        .total_ram_bytes
        .map_or(16.0, |b| b as f64 / (1024.0 * 1024.0 * 1024.0));
    let logical = hw.logical_cores.max(1);
    let physical = hw.physical_cores.max(1);

    // 1. Dynamic thread budget + smart Submit-Ahead.
    launch.subrender_workers = 0;
    launch.submit_ahead = "auto".into();
    if physical >= 12 || logical >= 20 {
        reasons.push(format!(
            "CPU ({physical}C/{logical}T): Auto threads + Submit-Ahead auto-ON for high core count"
        ));
    } else {
        reasons.push(format!(
            "CPU ({physical}C/{logical}T): Dynamic thread budget + Submit-Ahead auto-OFF to avoid single-core choke"
        ));
    }

    // 2. Mesh pipeline residency vs RAM headroom.
    launch.keep_mesh_pipelines = "auto".into();
    if ram_gib >= 30.0 {
        reasons.push(format!("RAM ({ram_gib:.0} GB): Auto-enables mesh pipeline residency"));
    } else {
        reasons.push(format!("RAM ({ram_gib:.0} GB): Lean mesh mode to protect pagefile"));
    }

    // 3. VRAM tier, Console Profile & Ray Tracing: never lower than the
    // player's own unless "Performance over quality" is ticked.
    let (console_was, rt_was) = (launch.console.clone(), launch.rt.clone());
    if vram_gib < 9.5 {
        launch.console = "series-s".into();
        launch.rt = "off".into();
        reasons.push(format!("VRAM ({vram_gib:.1} GB): Series S + RT Off for rock-solid pacing"));
    } else if vram_gib < 13.5 {
        launch.console = "series-x".into();
        launch.rt = if logical >= 12 { "hardware".into() } else { "off".into() };
        reasons.push(format!(
            "VRAM ({vram_gib:.1} GB): Series X + {}",
            if launch.rt == "hardware" { "Hardware RT" } else { "RT Off" }
        ));
    } else {
        launch.console = "series-x".into();
        launch.rt = "hardware".into();
        reasons.push(format!("VRAM ({vram_gib:.1} GB): Series X + Hardware RT + high residency cap"));
    }
    if !current.launch.perf_over_quality {
        let console_rank = |c: &str| u8::from(c != "series-s");
        let rt_rank = |r: &str| u8::from(r != "off");
        let mut kept = false;
        if console_rank(&launch.console) < console_rank(&console_was) {
            launch.console = console_was;
            kept = true;
        }
        if rt_rank(&launch.rt) < rt_rank(&rt_was) {
            launch.rt = rt_was;
            kept = true;
        }
        if kept {
            reasons.push("Picture kept as it was: tick Performance over quality to let Auto-Tune lower it".into());
        }
    }

    // 4. GPU Vendor / Architecture specialization.
    let is_nvidia = hw.vendor_id == Some(0x10DE) || hw.gpu_arch.starts_with("NVIDIA");
    if is_nvidia {
        launch.dlss_preset = "K".into();
        launch.use_mfg_unlocker = !hw.native_mfg;
        if hw.gpu_arch.contains("RTX 30") || hw.gpu_arch.contains("RTX 20") {
            launch.dlss_int8 = "auto-precision".into();
        } else {
            launch.dlss_int8 = "off".into();
        }
        if hw.native_mfg {
            reasons.push("Blackwell RTX 50: Native Streamline MFG active (MFG-Unlocker disabled)".into());
        } else {
            reasons.push(format!("{}: DLSS Preset K enabled", hw.gpu_arch));
        }
    } else {
        launch.dlss_preset = "default".into();
        launch.dlss_int8 = "off".into();
        launch.use_mfg_unlocker = false;
        reasons.push(format!("{}: Universal FSR / XeSS + GPU safety guards active", hw.gpu_arch));
    }

    let mut settings = settings::Values::new();
    if let Some(upscaler) = vendor_upscaler(hw.vendor_id) {
        settings.insert("upscaler".into(), upscaler.into());
        settings.insert("upscaler_mode".into(), "quality".into());
        reasons.push(format!(
            "{}: {} Quality upscaling",
            hw.gpu_arch,
            if upscaler == "xess" { "XeSS" } else { "FSR" }
        ));
    }

    let summary = reasons.join(" · ");
    AutoTuneResult {
        launch,
        settings,
        reasons,
        summary,
    }
}

/// One part of [`SessionTune`]'s reason: a code the launcher turns into
/// its text, and the numbers in it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TuneReason {
    pub code: &'static str,
    pub args: Vec<String>,
}

/// "Tune from Last Session": settings.ini changes from the last session's
/// summary and GOALS line, and why, in one line.
#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionTune {
    pub found: bool,
    pub settings: settings::Values,
    pub reasons: Vec<TuneReason>,
    /// The reason as one English line (the log's and the tests').
    pub reason: String,
}

/// A number `key=` of a summary or GOALS line (keys matched whole).
fn line_number(line: &str, key: &str) -> Option<f64> {
    let at = line.find(&format!(" {key}="))?;
    let rest = &line[at + key.len() + 2..];
    rest.split(|c: char| !(c.is_ascii_digit() || c == '.')).next()?.parse().ok()
}

/// The upscaler modes from the sharpest; a step down is the next one.
const UPSCALER_MODES: [&str; 5] = ["native", "ultra quality", "quality", "balanced", "performance"];

/// Tunes settings.ini from the last session in `raw` (launcher.log): its
/// `SESSION SUMMARY:` (or `SESSION SO FAR:`) and `GOALS:` lines. Without
/// `perf_over_quality` only what leaves the picture as it is changes:
/// frame-rate match where the frames were uneven, Reflex where input lag
/// was high, frame generation auto over a steady 45 fps, image boost where
/// the CPU held the frames. With it, a slow session also gets fewer crowds
/// (CPU-bound) or the next upscaler mode (card-bound).
pub fn tune_from_session(raw: &str, current: &settings::Values, perf_over_quality: bool) -> SessionTune {
    let (mut summary, mut goals): (Option<&str>, Option<&str>) = (None, None);
    for line in raw.lines() {
        if line.contains("dairi: dairi build") {
            (summary, goals) = (None, None);
        }
        if line.contains("SESSION SUMMARY:") || (line.contains("SESSION SO FAR:") && summary.is_none_or(|s| !s.contains("SESSION SUMMARY:"))) {
            summary = Some(line);
        }
        if line.contains("GOALS:") {
            goals = Some(line);
        }
    }
    let mut out = SessionTune::default();
    let Some(summary) = summary else {
        out.reasons.push(TuneReason { code: "none", args: vec![] });
        out.reason = "No finished session in the log yet: play a few minutes first".into();
        return out;
    };
    out.found = true;
    let both = format!("{summary} {}", goals.unwrap_or_default());
    let n = |key: &str| line_number(&both, key);
    let avg = n("fps_avg").unwrap_or(0.0);
    let low1 = n("fps_low1").unwrap_or(avg);
    let severe = n("severe_per_min").unwrap_or(0.0);
    let latency = n("latency_avg_ms").unwrap_or(0.0);
    let cpu_bound = both.contains(" limit=cpu");
    let gpu_bound = both.contains(" limit=gpu");
    let is = |key: &str, value: &str| current.get(key).is_some_and(|v| v.eq_ignore_ascii_case(value));
    let unset_or = |key: &str, value: &str| current.get(key).is_none_or(|v| v.eq_ignore_ascii_case(value) || v.eq_ignore_ascii_case("default"));
    let mut english = Vec::new();
    let mut set = |out: &mut SessionTune, key: &str, value: &str, code: &'static str, args: Vec<String>, text: String| {
        out.settings.insert(key.into(), value.into());
        out.reasons.push(TuneReason { code, args });
        english.push(text);
    };
    let fmt1 = |v: f64| format!("{v:.1}");
    if avg > 0.0 && (low1 < avg * 0.5 || severe > 0.5) && !is("frame_rate_match", "on") {
        set(
            &mut out,
            "frame_rate_match",
            "on",
            "uneven",
            vec![fmt1(low1), fmt1(avg), fmt1(severe)],
            format!("uneven frames (1% low {low1:.1} of {avg:.1} fps, {severe:.1} severe hitches a minute): frame-rate match on"),
        );
    }
    if latency > 90.0 && unset_or("reflex", "off") {
        set(
            &mut out,
            "reflex",
            "on",
            "latency",
            vec![format!("{latency:.0}")],
            format!("input lag {latency:.0} ms: Reflex on"),
        );
    }
    if avg >= 45.0 && low1 >= 40.0 && latency <= 90.0 && unset_or("frame_generation", "off") {
        set(
            &mut out,
            "frame_generation",
            "auto",
            "fg_auto",
            vec![fmt1(avg)],
            format!("a steady {avg:.1} fps base: frame generation auto"),
        );
    }
    if cpu_bound && is("image_boost", "off") {
        set(&mut out, "image_boost", "on", "boost", vec![], "the processor held the frames and the card had room: image boost on".into());
    }
    if perf_over_quality && avg > 0.0 && avg < 30.0 {
        if cpu_bound {
            let crowd = current.get("crowd_density").and_then(|v| v.trim_end_matches('%').parse::<f64>().ok()).unwrap_or(100.0);
            if crowd > 75.0 {
                set(&mut out, "crowd_density", "75%", "crowd", vec![fmt1(avg)], format!("{avg:.1} fps, processor-bound: crowds at 75%"));
            }
        } else if gpu_bound {
            let at = current
                .get("upscaler_mode")
                .and_then(|m| UPSCALER_MODES.iter().position(|x| x.eq_ignore_ascii_case(m)))
                .unwrap_or(2);
            if let Some(next) = UPSCALER_MODES.get(at + 1) {
                set(
                    &mut out,
                    "upscaler_mode",
                    next,
                    "upscaler",
                    vec![fmt1(avg), (*next).to_owned()],
                    format!("{avg:.1} fps, card-bound: upscaler {next}"),
                );
            }
        }
    }
    if out.settings.is_empty() {
        out.reasons.push(TuneReason { code: "even", args: vec![fmt1(low1), fmt1(avg)] });
        english.push(format!("nothing to change: the last session ran evenly enough (1% low {low1:.1} of {avg:.1} fps)"));
    }
    out.reason = english.join("; ");
    out
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionAnalysis {
    pub found: bool,
    pub sample_count: usize,
    pub duration_secs: f64,
    pub median_fps: f64,
    pub mean_fps: f64,
    pub p95_fps: f64,
    pub avg_prep_ms: f64,
    pub max_prep_ms: f64,
    pub max_thin_wait_ms: f64,
    pub peak_vram_mb: u64,
    pub warn_count: usize,
    pub error_count: usize,
    pub watchdog_alerts: usize,
    pub hints: Vec<String>,
}

fn extract_metric_f64(line: &str, key: &str) -> Option<f64> {
    let idx = line.find(key)?;
    let rest = &line[idx + key.len()..];
    let token: String = rest
        .chars()
        .skip_while(|c| *c == ' ' || *c == '=')
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    token.parse::<f64>().ok()
}

/// A count `key=` of a `SESSION SUMMARY:` line (keys are matched whole).
fn summary_count(line: &str, key: &str) -> Option<u64> {
    let at = line.find(&format!(" {key}="))?;
    let rest = &line[at + key.len() + 2..];
    rest.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

/// What the runtime's session summary (2.3.0 and later) says of memory and
/// of other programs: why the long frames it looked at were held
/// (`hitches_watched`, `hitch_paging`, `hitch_starved`, `hitch_our_wait`)
/// and the memory pressure it met (`pressure_lines`, `pressure_given_mb`,
/// `commit_free_least_mb`). A cause is said when it held at least three in
/// ten of at least five long frames looked at.
fn summary_hints(line: &str) -> Vec<String> {
    let n = |key: &str| summary_count(line, key).unwrap_or(0);
    let mut hints = Vec::new();
    let watched = n("hitches_watched");
    if watched >= 5 {
        let share = |k: u64| k * 10 >= watched * 3;
        let (paging, starved, ours) = (n("hitch_paging"), n("hitch_starved"), n("hitch_our_wait"));
        if share(paging) {
            hints.push(format!(
                "{paging} of {watched} long frames waited for memory (pages read in or made). Close programs that hold a lot of memory before playing; on 16 GB or less, lower Stream budget."
            ));
        }
        if share(starved) {
            hints.push(format!(
                "{starved} of {watched} long frames had threads ready with no CPU free. Close programs that use the CPU while playing (browsers, recorders, updaters)."
            ));
        }
        if share(ours) {
            hints.push(format!(
                "{ours} of {watched} long frames were held by the runtime's own waits. Please attach a diagnostics bundle to a bug report."
            ));
        }
    }
    let pressure = n("pressure_lines");
    if pressure > 0 {
        hints.push(format!(
            "Memory ran low {pressure} time(s) (free commit fell to {} MB); the runtime gave back {} MB of its caches. A larger page file or closing other programs avoids it.",
            n("commit_free_least_mb"),
            n("pressure_given_mb")
        ));
    }
    hints
}

/// Parses `launcher.log` telemetry into structured session metrics and actionable hints.
pub fn analyze_session_log(
    raw: &str,
    hw: &crate::hardware::Hardware,
    submit_ahead_setting: &str,
    subrender_workers_setting: u8,
    username: Option<&str>,
) -> SessionAnalysis {
    let mut out = SessionAnalysis {
        found: !raw.trim().is_empty(),
        ..Default::default()
    };
    if !out.found {
        return out;
    }
    let mut fps_samples = Vec::new();
    let mut prep_samples = Vec::new();
    let mut submit_ahead_active = submit_ahead_setting == "on";
    // The last session's summary line, and its last `SESSION SO FAR:` line
    // (logged every minute of play) for a session that ended without one:
    // both forgotten at each start (`dairi build`), so an earlier session's
    // never stands for the last one.
    let mut summary: Option<&str> = None;
    let mut so_far: Option<&str> = None;

    for line in raw.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains(" warn ") || trimmed.contains("WARN ") {
            out.warn_count += 1;
        }
        if lower.contains(" error ") || trimmed.contains("ERROR ") {
            out.error_count += 1;
        }
        if trimmed.contains("dairi: dairi build") {
            (summary, so_far) = (None, None);
        }
        if trimmed.contains("SESSION SUMMARY:") {
            summary = Some(trimmed);
        }
        if trimmed.contains("SESSION SO FAR:") {
            so_far = Some(trimmed);
        }
        if trimmed.contains("[HLE-WATCHDOG]") {
            out.watchdog_alerts += 1;
        }
        if lower.contains("submit_ahead=1") || lower.contains("larp-submit-ahead") {
            submit_ahead_active = true;
        }

        // Periodic telemetry line patterns emitted by `larp-gpu::host::frame` / benchmarks.
        if (lower.contains("fps=") || lower.contains("base fps") || lower.contains("frames/s"))
            && let Some(fps) = extract_metric_f64(trimmed, "fps=")
                .or_else(|| extract_metric_f64(trimmed, "base_fps="))
                .or_else(|| extract_metric_f64(&lower, "fps="))
            && fps > 0.5
            && fps < 1000.0
        {
            fps_samples.push(fps);
        }
        if let Some(prep) = extract_metric_f64(trimmed, "prep_ms=")
            .or_else(|| extract_metric_f64(trimmed, "avg_prep_ms="))
        {
            prep_samples.push(prep);
            out.max_prep_ms = out.max_prep_ms.max(prep);
        }
        if let Some(thin) = extract_metric_f64(trimmed, "thin_wait_ms=")
            .or_else(|| extract_metric_f64(trimmed, "max_thin_wait_ms="))
        {
            out.max_thin_wait_ms = out.max_thin_wait_ms.max(thin);
        }
        if let Some(vram) = extract_metric_f64(trimmed, "used_mb=")
            .or_else(|| extract_metric_f64(trimmed, "vram_peak_mb="))
        {
            out.peak_vram_mb = out.peak_vram_mb.max(vram.round() as u64);
        }
    }

    out.sample_count = fps_samples.len();
    if !fps_samples.is_empty() {
        fps_samples.sort_by(f64::total_cmp);
        let n = fps_samples.len();
        out.mean_fps = fps_samples.iter().sum::<f64>() / n as f64;
        out.median_fps = fps_samples[n / 2];
        out.p95_fps = fps_samples[((n * 95) / 100).min(n - 1)];
        // Typical telemetry sample cadence ~1s when present; fall back gracefully.
        out.duration_secs = out.sample_count as f64;
    }
    if !prep_samples.is_empty() {
        out.avg_prep_ms = prep_samples.iter().sum::<f64>() / prep_samples.len() as f64;
    }

    if submit_ahead_active && hw.logical_cores <= 16 {
        out.hints.push(sanitize_bug_report(
            "Async Submit-Ahead was active on <=16 logical threads; switch it to Auto or Off to prevent single-thread saturation.",
            username,
        ));
    }
    if usize::from(subrender_workers_setting) > hw.logical_cores && subrender_workers_setting > 0 {
        out.hints.push(format!(
            "Rendering threads ({subrender_workers_setting}) exceeds CPU logical threads ({}); set Rendering threads to Auto.",
            hw.logical_cores
        ));
    }
    if out.max_thin_wait_ms > 25.0 {
        out.hints.push(format!(
            "Detected high deferred command wait ({:.1} ms); ensure Submit-Ahead is Auto and Rendering threads is Auto.",
            out.max_thin_wait_ms
        ));
    }
    if out.watchdog_alerts > 0 {
        out.hints.push(format!(
            "[HLE-WATCHDOG] logged {} mission stall warning(s); press Ctrl+Shift+F10 in-game to pulse 30 FPS Mission Unstick.",
            out.watchdog_alerts
        ));
    }
    if let Some(line) = summary.or(so_far) {
        out.hints.extend(summary_hints(line));
    }
    if out.hints.is_empty() && out.warn_count == 0 && out.error_count == 0 {
        out.hints.push("Clean session telemetry with zero critical warnings.".into());
    }
    out
}

fn encode_base64(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 { u32::from(chunk[1]) } else { 0 };
        let b2 = if chunk.len() > 2 { u32::from(chunk[2]) } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3F) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3F) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 0x3F) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 0x3F) as usize] as char } else { '=' });
    }
    out
}

fn detect_image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.len() >= 3 && bytes[0] == 0xFF && bytes[1] == 0xD8 && bytes[2] == 0xFF {
        Some("image/jpeg")
    } else if bytes.len() >= 8 && bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// Validates and reads a user-picked local backdrop image into a safe `data:image/...;base64,...` URI.
pub fn read_custom_backdrop_data_uri(path: &Path) -> Result<String> {
    ensure!(path.is_absolute() && path.is_file(), "Select an existing image file (.jpg, .png, or .webp)");
    let meta = fs::metadata(path).with_context(|| format!("Reading {}", path.display()))?;
    ensure!(
        meta.len() > 0 && meta.len() <= MAX_BACKDROP_BYTES,
        "Backdrop image must be between 1 byte and 12 MB"
    );
    let bytes = fs::read(path).with_context(|| format!("Reading {}", path.display()))?;
    let Some(mime) = detect_image_mime(&bytes) else {
        bail!("Unsupported image format. Choose a JPEG, PNG, or WebP image.");
    };
    Ok(format!("data:{mime};base64,{}", encode_base64(&bytes)))
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchmarkRun {
    pub file_name: String,
    pub timestamp: String,
    pub duration_secs: f64,
    pub frames: u64,
    pub avg_fps: f64,
    pub low_1_fps: f64,
    pub low_01_fps: f64,
    pub avg_prep_ms: f64,
    pub max_thin_wait_ms: f64,
    pub vram_peak_mb: u64,
    pub gpu: String,
    pub cpu: String,
    pub version: String,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchmarkDelta {
    pub fps_delta_pct: f64,
    pub low_1_delta_pct: f64,
    pub prep_delta_ms: f64,
    pub thin_wait_delta_ms: f64,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BenchmarkHistory {
    pub runs: Vec<BenchmarkRun>,
    pub delta: Option<BenchmarkDelta>,
    pub benchmark_card_text: String,
    pub portwatch_markdown: String,
}

fn parse_benchmark_json(file_name: &str, raw: &str, username: Option<&str>) -> Option<BenchmarkRun> {
    let v: serde_json::Value = serde_json::from_str(raw).ok()?;
    let f64_at = |keys: &[&str]| -> f64 {
        for &k in keys {
            if let Some(n) = v.get(k).and_then(serde_json::Value::as_f64) {
                return n;
            }
        }
        0.0
    };
    let u64_at = |keys: &[&str]| -> u64 {
        for &k in keys {
            if let Some(n) = v.get(k).and_then(serde_json::Value::as_u64) {
                return n;
            }
            if let Some(n) = v.get(k).and_then(serde_json::Value::as_f64) {
                return n.max(0.0).round() as u64;
            }
        }
        0
    };
    let str_at = |keys: &[&str], fallback: &str| -> String {
        for &k in keys {
            if let Some(s) = v.get(k).and_then(serde_json::Value::as_str)
                && !s.trim().is_empty()
            {
                return sanitize_bug_report(s.trim(), username);
            }
        }
        fallback.to_owned()
    };
    let avg_fps = f64_at(&["avg_fps", "avgFps"]);
    let frames = u64_at(&["frames", "frame_count"]);
    if avg_fps <= 0.0 && frames == 0 {
        return None;
    }
    let fallback_ts = v
        .get("timestamp_unix")
        .and_then(serde_json::Value::as_u64)
        .map(|n| n.to_string())
        .unwrap_or_else(|| {
            file_name
                .strip_prefix("dairi-bench-")
                .and_then(|s| s.strip_suffix(".json"))
                .unwrap_or(file_name)
                .to_owned()
        });
    Some(BenchmarkRun {
        file_name: file_name.to_owned(),
        timestamp: str_at(&["timestamp", "timestamp_utc", "recorded_at"], &fallback_ts),
        duration_secs: f64_at(&["duration_secs", "duration_s", "durationSecs"]),
        frames,
        avg_fps,
        low_1_fps: f64_at(&["low_1_fps", "p1_low_fps", "one_percent_low_fps", "low1Fps"]),
        low_01_fps: f64_at(&[
            "low_01_fps",
            "p01_low_fps",
            "point_one_percent_low_fps",
            "zero_point_one_percent_low_fps",
            "low01Fps",
        ]),
        avg_prep_ms: f64_at(&["avg_prep_ms", "prep_ms", "avgPrepMs"]),
        max_thin_wait_ms: f64_at(&["max_thin_wait_ms", "thin_wait_max_ms", "maxThinWaitMs"]),
        vram_peak_mb: u64_at(&["vram_peak_mb", "peak_vram_mb", "vramPeakMb"]),
        gpu: str_at(&["gpu", "gpu_tier", "adapter"], "Detected GPU"),
        cpu: str_at(&["cpu", "cpu_tier"], "x86-64-v3"),
        version: str_at(&["version", "build"], &format!("DAIRI v{}", updater::CURRENT_VERSION)),
    })
}

pub fn build_benchmark_history(dirs: &[PathBuf], hw_gpu: &str, hw_ram_gb: u64, hw_threads: usize, username: Option<&str>) -> BenchmarkHistory {
    let mut seen_names = HashSet::new();
    let mut found: Vec<(u128, BenchmarkRun)> = Vec::new();
    for dir in dirs {
        let Ok(rd) = fs::read_dir(dir) else { continue };
        for entry in rd.flatten() {
            let path = entry.path();
            if !path.is_file() {
                continue;
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.starts_with("dairi-bench-") || !name.ends_with(".json") {
                continue;
            }
            if !seen_names.insert(name.to_ascii_lowercase()) {
                continue;
            }
            let Ok(raw) = fs::read_to_string(&path) else {
                continue;
            };
            let Some(run) = parse_benchmark_json(name, &raw, username) else {
                continue;
            };
            let mtime = entry
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            found.push((mtime, run));
        }
    }
    // Sort newest first by filename timestamp (lexicographic descending), breaking ties by mtime.
    found.sort_by(|a, b| b.1.file_name.cmp(&a.1.file_name).then_with(|| b.0.cmp(&a.0)));
    let runs: Vec<BenchmarkRun> = found.into_iter().take(10).map(|(_, r)| r).collect();
    if runs.is_empty() {
        return BenchmarkHistory::default();
    }
    let latest = &runs[0];
    let delta = runs.get(1).map(|prev| {
        let pct = |cur: f64, old: f64| if old > 0.01 { ((cur - old) / old) * 100.0 } else { 0.0 };
        BenchmarkDelta {
            fps_delta_pct: pct(latest.avg_fps, prev.avg_fps),
            low_1_delta_pct: pct(latest.low_1_fps, prev.low_1_fps),
            prep_delta_ms: latest.avg_prep_ms - prev.avg_prep_ms,
            thin_wait_delta_ms: latest.max_thin_wait_ms - prev.max_thin_wait_ms,
        }
    });
    let delta_line = match &delta {
        Some(d) => format!(
            " | Delta vs prev: {:+.1}% FPS, {:+.1} ms prep",
            d.fps_delta_pct, d.prep_delta_ms
        ),
        None => String::new(),
    };
    let gpu_label = if latest.gpu == "Detected GPU" && !hw_gpu.is_empty() {
        hw_gpu.to_owned()
    } else {
        latest.gpu.clone()
    };
    let benchmark_card_text = sanitize_bug_report(
        &format!(
            "DAIRI v{} Benchmark ({:.1}s, {} frames)\n\
             Avg FPS: {:.1} | 1% Low: {:.1} | 0.1% Low: {:.1}{}\n\
             CPU prep: {:.2} ms | Max thin_wait: {:.2} ms | VRAM Peak: {} MB\n\
             Hardware: {} | {} GB RAM | {}T",
            updater::CURRENT_VERSION,
            latest.duration_secs,
            latest.frames,
            latest.avg_fps,
            latest.low_1_fps,
            latest.low_01_fps,
            delta_line,
            latest.avg_prep_ms,
            latest.max_thin_wait_ms,
            latest.vram_peak_mb,
            gpu_label,
            hw_ram_gb,
            hw_threads,
        ),
        username,
    );
    let portwatch_markdown = sanitize_bug_report(
        &format!(
            "### DAIRI v{} — PortWatch Lab Benchmark Report\n\
             - **GPU:** {}\n\
             - **System:** {} GB RAM / {} logical threads\n\
             - **Duration:** {:.1}s ({} frames)\n\n\
             | Metric | Result | Delta vs Prev |\n\
             | --- | ---: | ---: |\n\
             | **Avg FPS** | {:.1} | {} |\n\
             | **1% Low FPS** | {:.1} | {} |\n\
             | **0.1% Low FPS** | {:.1} | — |\n\
             | **Avg CPU `prep_ms`** | {:.2} ms | {} |\n\
             | **Max `thin_wait_ms`** | {:.2} ms | {} |\n\
             | **VRAM Peak** | {} MB | — |\n",
            updater::CURRENT_VERSION,
            gpu_label,
            hw_ram_gb,
            hw_threads,
            latest.duration_secs,
            latest.frames,
            latest.avg_fps,
            delta.as_ref().map_or_else(|| "—".into(), |d| format!("{:+.1}%", d.fps_delta_pct)),
            latest.low_1_fps,
            delta.as_ref().map_or_else(|| "—".into(), |d| format!("{:+.1}%", d.low_1_delta_pct)),
            latest.low_01_fps,
            latest.avg_prep_ms,
            delta.as_ref().map_or_else(|| "—".into(), |d| format!("{:+.2} ms", d.prep_delta_ms)),
            latest.max_thin_wait_ms,
            delta.as_ref().map_or_else(|| "—".into(), |d| format!("{:+.2} ms", d.thin_wait_delta_ms)),
            latest.vram_peak_mb,
        ),
        username,
    );
    BenchmarkHistory {
        runs,
        delta,
        benchmark_card_text,
        portwatch_markdown,
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProfileBundle {
    pub schema_version: u32,
    pub app_version: String,
    pub language: String,
    pub launch: LaunchOptions,
    pub theme: Theme,
    pub settings_ini: Option<String>,
    pub bindings_ini: Option<String>,
}

/// Exports launcher preferences (`launch`, `theme`, `language`) + `settings.ini` + `bindings.ini`
/// into a portable `.dairi-profile.json` file (omitting machine-specific absolute paths).
pub fn export_profile_bundle(
    dest: &Path,
    config: &Config,
    base: &Path,
) -> Result<()> {
    let settings_path = config.paths.data_dir.join("7952987A").join("settings.ini");
    let settings_ini = fs::read_to_string(&settings_path).ok();
    let bindings_path = bindings::resolve_path(&config.paths.bindings, &config.paths.game_dir, base);
    let bindings_ini = fs::read_to_string(&bindings_path).ok();
    let mut clean_theme = config.theme.clone();
    clean_theme.custom_backdrop_path = PathBuf::new();
    if clean_theme.backdrop_mode == "custom" {
        clean_theme.backdrop_mode = "classic".into();
    }
    let mut clean_launch = config.launch.clone();
    clean_launch.mfg_unlocker = PathBuf::new();
    let bundle = ProfileBundle {
        schema_version: 1,
        app_version: updater::CURRENT_VERSION.to_owned(),
        language: config.language.clone(),
        launch: clean_launch,
        theme: clean_theme,
        settings_ini,
        bindings_ini,
    };
    let mut bytes = serde_json::to_vec_pretty(&bundle)?;
    bytes.push(b'\n');
    settings::atomic_write(dest, &bytes)
}

fn backup_if_exists(path: &Path, stamp: u64) {
    if path.is_file() {
        let mut bak_name = path.file_name().unwrap_or_default().to_os_string();
        bak_name.push(format!(".bak-{stamp}"));
        let bak_path = path.with_file_name(bak_name);
        let _ = fs::copy(path, bak_path);
    }
}

/// Imports a `.dairi-profile.json` bundle safely: validates schema & config,
/// backs up existing `launcher-config.json` / `settings.ini` / `bindings.ini`,
/// preserves local machine `paths`, and writes everything atomically.
pub fn import_profile_bundle(
    src: &Path,
    current: &Config,
    base: &Path,
) -> Result<Config> {
    let raw = fs::read(src).with_context(|| format!("Reading {}", src.display()))?;
    let bundle: ProfileBundle =
        serde_json::from_slice(&raw).with_context(|| format!("Parsing {}", src.display()))?;
    ensure!(
        bundle.schema_version == 1,
        "Unsupported DAIRI profile schema version {}",
        bundle.schema_version
    );
    let mut merged = current.clone();
    merged.language = bundle.language;
    merged.launch = bundle.launch;
    merged.launch.mfg_unlocker = current.launch.mfg_unlocker.clone();
    merged.theme = bundle.theme;
    merged.validate().context("Profile contains invalid launcher settings")?;

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    backup_if_exists(&base.join("launcher-config.json"), stamp);
    merged.save(base)?;

    if let Some(ini_text) = bundle.settings_ini
        && !merged.paths.data_dir.as_os_str().is_empty()
    {
        let settings_path = merged.paths.data_dir.join("7952987A").join("settings.ini");
        backup_if_exists(&settings_path, stamp);
        settings::atomic_write(&settings_path, ini_text.as_bytes())?;
    }
    if let Some(bind_text) = bundle.bindings_ini {
        let bind_path = bindings::resolve_path(&merged.paths.bindings, &merged.paths.game_dir, base);
        backup_if_exists(&bind_path, stamp);
        settings::atomic_write(&bind_path, bind_text.as_bytes())?;
    }
    Ok(merged)
}

/// The snapshot of launcher preferences, `settings.ini` and `bindings.ini`
/// taken after the last clean play session, beside `launcher-config.json`.
pub const LAST_GOOD_FILE: &str = "last-good-config.json";

/// A play session long enough to count as a known-good configuration.
pub const LAST_GOOD_MIN_SECS: u64 = 120;

/// Whether a play session proves its configuration good: it ran at least
/// [`LAST_GOOD_MIN_SECS`], was not Safe Mode (whose overrides are not the
/// saved configuration), and ended with a clean exit, no panic and no fault.
pub fn is_clean_session(exit_ok: bool, safe_mode: bool, panicked: bool, faulted: bool, secs: u64) -> bool {
    exit_ok && !safe_mode && !panicked && !faulted && secs >= LAST_GOOD_MIN_SECS
}

/// Snapshots the current configuration as the last good one (the same
/// OpSec-clean bundle as a profile export: no custom backdrop or unlocker
/// paths).
pub fn snapshot_last_good(config: &Config, base: &Path) -> Result<()> {
    export_profile_bundle(&base.join(LAST_GOOD_FILE), config, base)
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LastGoodInfo {
    pub available: bool,
    /// Seconds since the Unix epoch when the snapshot was taken.
    pub saved_at: u64,
}

pub fn last_good_info(base: &Path) -> LastGoodInfo {
    let path = base.join(LAST_GOOD_FILE);
    match fs::metadata(&path) {
        Ok(meta) if meta.is_file() && meta.len() > 0 => LastGoodInfo {
            available: true,
            saved_at: meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_secs()),
        },
        _ => LastGoodInfo::default(),
    }
}

/// Restores the last good snapshot, backing up the files it replaces and
/// keeping this machine's paths ([`import_profile_bundle`]).
pub fn restore_last_good(current: &Config, base: &Path) -> Result<Config> {
    let path = base.join(LAST_GOOD_FILE);
    ensure!(path.is_file(), "No last good configuration yet: play for 2 minutes and exit cleanly first.");
    import_profile_bundle(&path, current, base)
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StorageInfo {
    pub shader_cache_bytes: u64,
    pub compiled_pipeline_count: u64,
    pub dstorage_cache_bytes: u64,
    pub stale_temp_bytes: u64,
    pub stale_temp_files: u64,
}

fn is_stale_temp_file(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if name.ends_with(".tmp") || name.ends_with(".part") || name.contains(".tmp.") || name.contains(".bak-") {
        return true;
    }
    path.ancestors().skip(1).take(2).any(|dir| {
        dir.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|d| d.eq_ignore_ascii_case("temp") || d.eq_ignore_ascii_case("tmp"))
    })
}

fn walk_dir_files(dir: &Path, out: &mut Vec<(PathBuf, u64)>, depth: usize) {
    if depth > 6 {
        return;
    }
    let Ok(rd) = fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        let path = entry.path();
        let Ok(meta) = entry.metadata() else { continue };
        if meta.is_dir() {
            walk_dir_files(&path, out, depth + 1);
        } else if meta.is_file() {
            out.push((path, meta.len()));
        }
    }
}

pub fn inspect_storage(cache_dir: &Path, data_dir: &Path, base: &Path) -> StorageInfo {
    let mut info = StorageInfo::default();
    let mut cache_files = Vec::new();
    if cache_dir.is_dir() {
        walk_dir_files(cache_dir, &mut cache_files, 0);
    }
    let mut dstorage_seen = HashSet::new();
    for (path, len) in cache_files {
        let lower_path = path.to_string_lossy().to_ascii_lowercase();
        let is_dstorage = lower_path.contains("\\dstorage\\") || lower_path.contains("/dstorage/");
        if is_stale_temp_file(&path) {
            info.stale_temp_bytes = info.stale_temp_bytes.saturating_add(len);
            info.stale_temp_files += 1;
        } else if is_dstorage {
            info.dstorage_cache_bytes = info.dstorage_cache_bytes.saturating_add(len);
            dstorage_seen.insert(path);
        } else {
            info.shader_cache_bytes = info.shader_cache_bytes.saturating_add(len);
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .map(str::to_ascii_lowercase)
                .unwrap_or_default();
            if matches!(ext.as_str(), "bin" | "pso" | "dxil" | "cache" | "spv" | "cso") {
                info.compiled_pipeline_count += 1;
            }
        }
    }
    for extra in [data_dir.join("dstorage"), data_dir.join("7952987A").join("dstorage")] {
        if extra.is_dir() {
            let mut extra_files = Vec::new();
            walk_dir_files(&extra, &mut extra_files, 0);
            for (path, len) in extra_files {
                if dstorage_seen.contains(&path) {
                    continue;
                }
                if is_stale_temp_file(&path) {
                    info.stale_temp_bytes = info.stale_temp_bytes.saturating_add(len);
                    info.stale_temp_files += 1;
                } else {
                    info.dstorage_cache_bytes = info.dstorage_cache_bytes.saturating_add(len);
                }
            }
        }
    }
    let logs_dir = base.join("logs");
    if logs_dir.is_dir() {
        let mut log_files = Vec::new();
        walk_dir_files(&logs_dir, &mut log_files, 0);
        for (path, len) in log_files {
            if is_stale_temp_file(&path) {
                info.stale_temp_bytes = info.stale_temp_bytes.saturating_add(len);
                info.stale_temp_files += 1;
            }
        }
    }
    info
}

/// Removes ONLY stale temporary files (`.tmp`, `.part`, `.bak-*`, or files inside
/// `temp/`/`tmp/` folders) without deleting compiled shader or pipeline caches.
pub fn clear_stale_temp_files(cache_dir: &Path, data_dir: &Path, base: &Path) -> StorageInfo {
    let roots = [
        cache_dir.to_path_buf(),
        data_dir.join("dstorage"),
        data_dir.join("7952987A").join("dstorage"),
        base.join("logs"),
    ];
    for root in &roots {
        if !root.is_dir() {
            continue;
        }
        let mut files = Vec::new();
        walk_dir_files(root, &mut files, 0);
        for (path, _) in files {
            if is_stale_temp_file(&path) {
                let _ = fs::remove_file(&path);
            }
        }
    }
    inspect_storage(cache_dir, data_dir, base)
}

/// Empties the DirectStorage store (`<cache>\\dstorage\\data.bin` and
/// `index.bin`, the decoded results kept across runs): the next run starts
/// a new one. Nothing else in the cache is touched.
pub fn clear_dstorage_store(cache_dir: &Path, data_dir: &Path, base: &Path) -> Result<StorageInfo> {
    let dir = cache_dir.join("dstorage");
    for name in ["data.bin", "index.bin"] {
        let path = dir.join(name);
        match fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error).with_context(|| format!("Cannot remove {}", path.display())),
        }
    }
    Ok(inspect_storage(cache_dir, data_dir, base))
}

/// On, off, or not known.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Tri {
    On,
    Off,
    Unknown,
}

impl Tri {
    fn of(value: Option<bool>) -> Self {
        match value {
            Some(true) => Tri::On,
            Some(false) => Tri::Off,
            None => Tri::Unknown,
        }
    }
}

/// The DirectStorage store's files as the runtime would find them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum StoreState {
    /// No store yet (the game has not streamed with it).
    Missing,
    Healthy,
    /// Made by another decoder or format: emptied at the next start.
    Rebuild,
    /// An index write the last run did not finish: trimmed at the next start.
    Torn,
    /// Records whose own CRC does not match: skipped, and their entries
    /// decoded and stored again as the game runs.
    Damaged,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StoreHealth {
    pub state: StoreState,
    pub entries: u64,
    pub damaged: u64,
    pub bytes: u64,
}

/// The Storage & Streaming Health summary.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamingHealth {
    pub hags: Tri,
    pub rebar: Tri,
    pub pagefile: crate::pcsetup::Status,
    pub store: StoreHealth,
    /// Files in the active `shader-replace` folder, and those of them not DAIRI's.
    pub shader_replacements: u64,
    pub foreign_shader_files: u64,
}

/// The store's layout (`larp-hle` `dstorage/store.rs`): read here, never written.
const STORE_MAGIC: &[u8; 16] = b"larp dstorage\0\0\0";
const STORE_HEADER: usize = 48;
const STORE_KEY: usize = 48;
const STORE_INDEX_RECORD: usize = STORE_KEY + 8 + 4 + 4 + 4 + 4;

/// CRC-32 (IEEE, as zlib's): the index records' own check.
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

/// Reads `dir`'s `data.bin` and `index.bin` as the runtime would at its
/// start: the two headers, the index's whole records and their CRCs.
pub fn inspect_store(dir: &Path) -> StoreHealth {
    use std::io::Read;
    let mut health = StoreHealth { state: StoreState::Missing, entries: 0, damaged: 0, bytes: 0 };
    let (data, index) = (dir.join("data.bin"), dir.join("index.bin"));
    let (Ok(data_len), Ok(mut index_file)) = (fs::metadata(&data).map(|m| m.len()), fs::File::open(&index)) else {
        return health;
    };
    health.bytes = data_len.saturating_add(index_file.metadata().map_or(0, |m| m.len()));
    let header = |path: &Path| {
        let mut h = [0u8; STORE_HEADER];
        fs::File::open(path).and_then(|mut f| f.read_exact(&mut h)).ok().map(|()| h)
    };
    let (Some(data_header), Some(index_header)) = (header(&data), header(&index)) else {
        health.state = StoreState::Rebuild;
        return health;
    };
    if &data_header[..16] != STORE_MAGIC || data_header != index_header {
        health.state = StoreState::Rebuild;
        return health;
    }
    let mut chunk = vec![0u8; STORE_INDEX_RECORD * 8192];
    let mut tail = 0usize;
    let _ = index_file.read_exact(&mut [0u8; STORE_HEADER]);
    loop {
        let read = match index_file.read(&mut chunk[tail..]) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let filled = tail + read;
        let whole = filled / STORE_INDEX_RECORD * STORE_INDEX_RECORD;
        for record in chunk[..whole].chunks_exact(STORE_INDEX_RECORD) {
            let own = u32::from_le_bytes(record[STORE_INDEX_RECORD - 4..].try_into().unwrap_or_default());
            let offset = u64::from_le_bytes(record[STORE_KEY..STORE_KEY + 8].try_into().unwrap_or_default());
            if crc32(&record[..STORE_INDEX_RECORD - 4]) != own || offset < STORE_HEADER as u64 || offset >= data_len {
                health.damaged += 1;
            } else {
                health.entries += 1;
            }
        }
        chunk.copy_within(whole..filled, 0);
        tail = filled - whole;
    }
    health.state = if health.damaged > 0 {
        StoreState::Damaged
    } else if tail > 0 {
        StoreState::Torn
    } else {
        StoreState::Healthy
    };
    health
}

/// The summary from its parts (the live parts read by [`streaming_health`]).
pub fn assess_streaming_health(
    hags_mode: Option<u32>,
    rebar: Option<bool>,
    pagefile: crate::pcsetup::Status,
    store_dir: &Path,
    shader_dir: Option<&Path>,
) -> StreamingHealth {
    let audit = shader_dir.map(crate::pcsetup::audit_shader_replace).unwrap_or_default();
    StreamingHealth {
        // A missing override or an unknown mode cannot establish Off.
        hags: match hags_mode {
            Some(2) => Tri::On,
            Some(1) => Tri::Off,
            _ => Tri::Unknown,
        },
        rebar: Tri::of(rebar),
        pagefile,
        store: inspect_store(store_dir),
        shader_replacements: (audit.vodka_files + audit.foreign_files.len()) as u64,
        foreign_shader_files: audit.foreign_files.len() as u64,
    }
}

/// The summary for this PC and `config`.
pub fn streaming_health(config: &Config, root: &Path) -> StreamingHealth {
    let shader_dir = crate::pcsetup::resolve_shader_replace_dir(config, root);
    assess_streaming_health(
        crate::pcsetup::hags_mode(),
        crate::pcsetup::rebar(),
        crate::pcsetup::pagefile_status(),
        &config.paths.cache_dir.join("dstorage"),
        shader_dir.as_deref(),
    )
}

/// Removes the user's name and profile path from `raw`: `C:\Users\<name>\`
/// (any drive, either slash), `/home/<name>/`, the profile folder where it
/// is elsewhere (`D:\Profiles\<name>`), and the name itself.
pub fn scrub_for_sharing(raw: &str, username: Option<&str>, profile: Option<&str>) -> String {
    let mut text = raw.to_owned();
    if let Some(profile) = profile.map(|p| p.trim().trim_end_matches(['\\', '/'])).filter(|p| p.len() >= 4) {
        for form in [profile.to_owned(), profile.replace('\\', "/")] {
            let lower = text.to_ascii_lowercase();
            let needle = form.to_ascii_lowercase();
            let mut out = String::with_capacity(text.len());
            let mut pos = 0;
            while let Some(found) = lower[pos..].find(&needle) {
                out.push_str(&text[pos..pos + found]);
                out.push_str("<PROFILE>");
                pos += found + needle.len();
            }
            out.push_str(&text[pos..]);
            text = out;
        }
    }
    sanitize_bug_report(&text, username)
}

/// What the bundle keeps out besides the user's name and profile: the PC's
/// name, and folders the user chose (the game's, the data and cache
/// folders), each named by its role.
#[derive(Debug, Default)]
pub struct Private<'a> {
    pub username: Option<&'a str>,
    pub profile: Option<&'a str>,
    pub machine: Option<&'a str>,
    pub folders: Vec<(String, &'static str)>,
}

/// Replaces `needle` in `text`, any case; with `whole`, only where it is
/// not part of a longer word.
fn replace_any_case(text: &str, needle: &str, with: &str, whole: bool) -> String {
    let lower = text.to_ascii_lowercase();
    let needle = needle.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut pos = 0;
    let word = |c: Option<char>| c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    while let Some(found) = lower[pos..].find(&needle) {
        let at = pos + found;
        let end = at + needle.len();
        if whole && (word(text[..at].chars().next_back()) || word(text[end..].chars().next())) {
            out.push_str(&text[pos..end]);
        } else {
            out.push_str(&text[pos..at]);
            out.push_str(with);
        }
        pos = end;
    }
    out.push_str(&text[pos..]);
    out
}

/// [`scrub_for_sharing`], and the PC's name and the chosen folders.
pub fn scrub_private(raw: &str, private: &Private) -> String {
    let mut text = raw.to_owned();
    let mut folders: Vec<&(String, &str)> = private.folders.iter().filter(|(f, _)| f.trim().len() >= 4).collect();
    // The longest first: a cache folder inside the data folder.
    folders.sort_by_key(|(f, _)| std::cmp::Reverse(f.len()));
    for (folder, role) in folders {
        let folder = folder.trim().trim_end_matches(['\\', '/']);
        for form in [folder.to_owned(), folder.replace('\\', "/")] {
            text = replace_any_case(&text, &form, &format!("<{role}>"), false);
        }
    }
    if let Some(machine) = private.machine.map(str::trim).filter(|m| m.len() >= 2) {
        text = replace_any_case(&text, machine, "<PC>", true);
    }
    scrub_for_sharing(&text, private.username, private.profile)
}

/// The `SESSION SUMMARY` lines of a log, the last `keep` of them, each as
/// its `key=value` text without the line's time and level: every play
/// session ends with one, and the end of a long log (the part the bundle
/// carries) can hold none of them.
pub fn session_summaries(raw: &str, keep: usize) -> Vec<String> {
    let mut found: Vec<String> = raw
        .lines()
        .filter_map(|line| line.find("SESSION SUMMARY:").map(|at| line[at..].trim().to_owned()))
        .collect();
    let drop = found.len().saturating_sub(keep);
    found.drain(..drop);
    found
}

/// The text of the "Copy Sanitized Diagnostic Bundle" button: the launcher
/// version, the PC, the health summary, the Setup checks, the session
/// summaries of the whole log and the end of the launcher and runtime logs,
/// all of it scrubbed ([`scrub_for_sharing`]).
#[allow(clippy::too_many_arguments)]
pub fn diagnostic_bundle(
    version: &str,
    hardware: &str,
    pc: &[(&str, String)],
    health: &StreamingHealth,
    checks: &[(String, String, String)],
    summaries: &[String],
    settings_ini: &str,
    logs: &[(&str, String)],
    private: &Private,
) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    let _ = writeln!(out, "DAIRI diagnostic bundle (user, PC and folder names removed)");
    let _ = writeln!(out, "launcher       {version}");
    let _ = writeln!(out, "{hardware}");
    for (name, value) in pc {
        let _ = writeln!(out, "{name:<14} {value}");
    }
    let _ = writeln!(out, "\n[storage & streaming]");
    let _ = writeln!(out, "hags           {:?}", health.hags);
    let _ = writeln!(out, "rebar          {:?}", health.rebar);
    let _ = writeln!(out, "pagefile       {:?}", health.pagefile);
    let s = &health.store;
    let _ = writeln!(
        out,
        "dstorage store {:?}: {} entries, {} damaged, {} MB",
        s.state,
        s.entries,
        s.damaged,
        s.bytes >> 20
    );
    let _ = writeln!(
        out,
        "shader-replace {} files ({} not DAIRI's)",
        health.shader_replacements, health.foreign_shader_files
    );
    let _ = writeln!(out, "\n[setup checks]");
    for (title, status, detail) in checks {
        let _ = writeln!(out, "{status:<5} {title}: {detail}");
    }
    let _ = writeln!(out, "\n[session summaries (the last {}; limit= names what held the session back)]", summaries.len());
    for line in summaries {
        let _ = writeln!(out, "{line}");
    }
    let _ = writeln!(out, "\n[settings.ini]");
    if settings_ini.trim().is_empty() {
        let _ = writeln!(out, "(none: every option at its default)");
    } else {
        out.push_str(settings_ini.trim_end());
        out.push('\n');
    }
    for (name, tail) in logs {
        let _ = writeln!(out, "\n[{name} (last lines)]");
        out.push_str(tail);
        if !tail.ends_with('\n') {
            out.push('\n');
        }
    }
    scrub_private(&out, private)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store_record(offset: u64, damaged: bool) -> Vec<u8> {
        let mut r = vec![7u8; STORE_KEY];
        r.extend_from_slice(&offset.to_le_bytes());
        r.extend_from_slice(&[0u8; 12]);
        let crc = crc32(&r) ^ u32::from(damaged);
        r.extend_from_slice(&crc.to_le_bytes());
        r
    }

    #[test]
    fn crc32_is_zlibs() {
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn streaming_health_reads_the_store_as_the_runtime_would() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        assert_eq!(inspect_store(dir).state, StoreState::Missing);
        let mut header = STORE_MAGIC.to_vec();
        header.extend_from_slice(&[3u8; 32]);
        let mut data = header.clone();
        data.extend_from_slice(&[0u8; 4096]);
        fs::write(dir.join("data.bin"), &data).unwrap();
        let mut index = header.clone();
        for i in 0..3 {
            index.extend(store_record(48 + i * 100, false));
        }
        fs::write(dir.join("index.bin"), &index).unwrap();
        let healthy = inspect_store(dir);
        assert_eq!((healthy.state, healthy.entries, healthy.damaged), (StoreState::Healthy, 3, 0));
        // A record whose CRC is off, and one pointing past the data.
        index.extend(store_record(48, true));
        index.extend(store_record(1 << 40, false));
        fs::write(dir.join("index.bin"), &index).unwrap();
        let damaged = inspect_store(dir);
        assert_eq!((damaged.state, damaged.entries, damaged.damaged), (StoreState::Damaged, 3, 2));
        // A torn last record.
        let mut torn = header.clone();
        torn.extend(store_record(48, false));
        torn.extend_from_slice(&[1, 2, 3]);
        fs::write(dir.join("index.bin"), &torn).unwrap();
        assert_eq!(inspect_store(dir).state, StoreState::Torn);
        // Another decoder's index: rebuilt at the next start.
        let mut other = STORE_MAGIC.to_vec();
        other.extend_from_slice(&[4u8; 32]);
        fs::write(dir.join("index.bin"), &other).unwrap();
        assert_eq!(inspect_store(dir).state, StoreState::Rebuild);

        let health = assess_streaming_health(Some(2), None, crate::pcsetup::Status::Ok, dir, None);
        assert_eq!((health.hags, health.rebar), (Tri::On, Tri::Unknown));
        assert_eq!(assess_streaming_health(Some(1), Some(true), crate::pcsetup::Status::Warn, dir, None).hags, Tri::Off);
        assert_eq!(assess_streaming_health(Some(0), Some(true), crate::pcsetup::Status::Warn, dir, None).hags, Tri::Unknown);
        assert_eq!(health.shader_replacements, 0);
    }

    #[test]
    fn the_diagnostic_bundle_carries_no_user_name_or_profile_path() {
        let health = assess_streaming_health(Some(2), Some(true), crate::pcsetup::Status::Ok, Path::new("Z:/none"), None);
        let checks = vec![(
            "Game files".to_owned(),
            "ok".to_owned(),
            r"C:\Users\JaneDoe\Games\dump is fine".to_owned(),
        )];
        let logs = vec![
            ("launcher.log", "opened c:/users/janedoe/AppData/Local/larp\nuser JaneDoe started\n".to_owned()),
            ("larp.log", r"cache D:\Profiles\JaneDoe\cache and D:/Profiles/JaneDoe/x".to_owned()),
        ];
        let raw = "[stderr] 2026-12-15T09:22:17Z  INFO larp_gpu::host: SESSION SUMMARY: secs=242 fps_avg=27.2 limit=cpu exp_flags=[]\n\
                   [stderr] x WARN a: opened C:\\Users\\JaneDoe\\x\n\
                   [stderr] 2026-12-15T10:00:00Z  INFO larp_gpu::host: SESSION SUMMARY: secs=9 fps_avg=60.0 limit=gpu exp_flags=[]\n";
        let summaries = session_summaries(raw, 8);
        assert_eq!(summaries.len(), 2);
        assert!(summaries[0].starts_with("SESSION SUMMARY: secs=242") && summaries[1].contains("limit=gpu"));
        assert_eq!(session_summaries(raw, 1).len(), 1);
        assert!(session_summaries(raw, 0).is_empty());
        assert!(session_summaries("", 8).is_empty());
        let private = Private {
            username: Some("JaneDoe"),
            profile: Some(r"D:\Profiles\JaneDoe"),
            machine: Some("DESK-7"),
            folders: vec![(r"E:\Play\SomeTitle".to_owned(), "GAME"), (r"E:\Play\SomeTitle\cache".to_owned(), "CACHE")],
        };
        let pc = [("cpu", "Test CPU".to_owned()), ("power plan", "Balanced (381b4222-f694-41f0-9685-ff5bb260df2e)".to_owned())];
        let logs = [
            logs.as_slice(),
            &[("larp.log", r"host DESK-7 (desk-7) game E:\Play\SomeTitle\x.exe cache e:/play/sometitle/cache/y; DESK-77 stays".to_owned())],
        ]
        .concat();
        let bundle = diagnostic_bundle(
            "1.5.0",
            "gpu            Test GPU",
            &pc,
            &health,
            &checks,
            &summaries,
            "[picture]\nimage_boost = on\n",
            &logs,
            &private,
        );
        assert!(!bundle.to_ascii_lowercase().contains("janedoe"), "{bundle}");
        assert!(!bundle.to_ascii_lowercase().contains("sometitle"), "{bundle}");
        assert!(!bundle.contains("DESK-7 ") && !bundle.contains("(desk-7)") && bundle.contains("DESK-77 stays"), "{bundle}");
        assert!(bundle.contains("host <PC> (<PC>) game <GAME>\\x.exe cache <CACHE>/y"), "{bundle}");
        assert!(bundle.contains("cpu            Test CPU") && bundle.contains("power plan     Balanced"));
        assert!(bundle.contains("[settings.ini]\n[picture]\nimage_boost = on"), "{bundle}");
        assert!(!bundle.to_ascii_lowercase().contains(r"profiles\"), "{bundle}");
        assert!(bundle.contains("<REDACTED>") && bundle.contains("<PROFILE>"));
        assert!(bundle.contains("dstorage store Missing"));
        assert!(bundle.contains("hags           On"));
        assert!(bundle.contains("[launcher.log (last lines)]"));
        assert!(bundle.contains("limit=cpu") && bundle.contains("[session summaries (the last 2;"), "{bundle}");
    }

    #[test]
    fn mod_conflict_guard_detects_dxgi_proxy_and_multiple_trainers() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();

        // Clean setup: single trainer, no external dxgi.dll -> 0 conflicts.
        let clean = detect_mod_conflicts(root, &["NightHAWK.dll".into(), "camera.asi".into()]);
        assert!(clean.is_empty(), "{clean:?}");

        // External dxgi.dll beside dairi.exe + two trainers enabled -> both warnings fire.
        fs::write(root.join("dxgi.dll"), b"proxy").unwrap();
        let conflicts = detect_mod_conflicts(
            root,
            &["NightHAWK.dll".into(), "SimpleTrainer.asi".into()],
        );
        assert_eq!(conflicts.len(), 2);
        assert_eq!(conflicts[0].code, "dxgi-proxy");
        assert!(conflicts[0].detail.contains("version.dll"));
        assert_eq!(conflicts[1].code, "multi-trainer");
        assert!(conflicts[1].detail.contains("NightHAWK.dll"));
        assert!(conflicts[1].detail.contains("SimpleTrainer.asi"));
    }

    #[test]
    fn custom_backdrop_validates_magic_bytes_and_encodes_data_uri() {
        let temp = tempfile::tempdir().unwrap();
        let png = temp.path().join("hero.png");
        fs::write(&png, b"\x89PNG\r\n\x1a\n1234").unwrap();
        let uri = read_custom_backdrop_data_uri(&png).unwrap();
        assert!(uri.starts_with("data:image/png;base64,"), "{uri}");

        let bad = temp.path().join("not_image.png");
        fs::write(&bad, b"plain text").unwrap();
        assert!(read_custom_backdrop_data_uri(&bad).is_err());
    }

    #[test]
    fn benchmark_history_computes_deltas_and_sanitizes_portwatch_report() {
        let temp = tempfile::tempdir().unwrap();
        let logs = temp.path().join("logs");
        fs::create_dir_all(&logs).unwrap();
        fs::write(
            logs.join("dairi-bench-20261213-100000.json"),
            r#"{"timestamp":"2026-12-13T10:00:00Z","duration_secs":30.0,"frames":540,"avg_fps":18.0,"low_1_fps":12.0,"low_01_fps":9.5,"avg_prep_ms":18.0,"max_thin_wait_ms":80.0,"vram_peak_mb":9800,"gpu":"NVIDIA RTX 5060 Ti (C:\\Users\\SecretUser\\gpu)"}"#,
        )
        .unwrap();
        fs::write(
            logs.join("dairi-bench-20261213-110000.json"),
            r#"{"timestamp":"2026-12-13T11:00:00Z","duration_secs":30.0,"frames":648,"avg_fps":21.6,"low_1_fps":15.0,"low_01_fps":11.2,"avg_prep_ms":13.5,"max_thin_wait_ms":18.5,"vram_peak_mb":9400,"gpu":"NVIDIA RTX 5060 Ti"}"#,
        )
        .unwrap();

        let history = build_benchmark_history(&[logs], "RTX 5060 Ti", 32, 16, Some("SecretUser"));
        assert_eq!(history.runs.len(), 2);
        assert_eq!(history.runs[0].file_name, "dairi-bench-20261213-110000.json");
        let delta = history.delta.as_ref().expect("delta computed");
        assert!((delta.fps_delta_pct - 20.0).abs() < 0.01);
        assert!((delta.prep_delta_ms - (-4.5)).abs() < 0.01);
        assert!(history.portwatch_markdown.contains("PortWatch Lab Benchmark Report"));
        assert!(history.portwatch_markdown.contains("+20.0%"));
        assert!(!history.portwatch_markdown.contains("SecretUser"));
        assert!(!history.benchmark_card_text.contains("SecretUser"));
    }

    #[test]
    fn profile_export_and_import_round_trip_with_backups_and_preserve_local_paths() {
        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("base");
        let data = temp.path().join("data");
        let game = temp.path().join("game");
        fs::create_dir_all(data.join("7952987A")).unwrap();
        fs::create_dir_all(&game).unwrap();
        fs::create_dir_all(&base).unwrap();
        fs::write(data.join("7952987A").join("settings.ini"), "upscaler = dlss\n").unwrap();
        fs::write(game.join("bindings.ini"), "[General]\nEnabled = 1\n").unwrap();

        let mut cfg = Config::default();
        cfg.paths.data_dir = data.clone();
        cfg.paths.game_dir = game.clone();
        cfg.launch.rt = "off".into();
        cfg.launch.dlss_preset = "K".into();
        cfg.theme.backdrop_mode = "carbon".into();
        cfg.save(&base).unwrap();

        let bundle_path = temp.path().join("my.dairi-profile.json");
        export_profile_bundle(&bundle_path, &cfg, &base).unwrap();

        let mut local_cfg = Config::default();
        local_cfg.paths.data_dir = data.clone();
        local_cfg.paths.game_dir = game.clone();
        local_cfg.paths.larp_exe = temp.path().join("custom_dairi.exe");
        let imported = import_profile_bundle(&bundle_path, &local_cfg, &base).unwrap();
        assert_eq!(imported.launch.rt, "off");
        assert_eq!(imported.launch.dlss_preset, "K");
        assert_eq!(imported.theme.backdrop_mode, "carbon");
        assert_eq!(imported.paths.larp_exe, local_cfg.paths.larp_exe);
    }

    #[test]
    fn last_good_snapshot_needs_a_clean_two_minute_session_and_restores_it() {
        assert!(is_clean_session(true, false, false, false, 120));
        assert!(!is_clean_session(true, false, false, false, 119));
        assert!(!is_clean_session(false, false, false, false, 600));
        assert!(!is_clean_session(true, true, false, false, 600));
        assert!(!is_clean_session(true, false, true, false, 600));
        assert!(!is_clean_session(true, false, false, true, 600));

        let temp = tempfile::tempdir().unwrap();
        let base = temp.path().join("base");
        let data = temp.path().join("data");
        let ini = data.join("7952987A").join("settings.ini");
        fs::create_dir_all(ini.parent().unwrap()).unwrap();
        fs::create_dir_all(&base).unwrap();
        fs::write(&ini, "upscaler = dlss\n").unwrap();

        let mut good = Config::default();
        good.paths.data_dir = data.clone();
        good.launch.rt = "off".into();
        good.save(&base).unwrap();
        assert!(!last_good_info(&base).available);
        assert!(restore_last_good(&good, &base).is_err());
        snapshot_last_good(&good, &base).unwrap();
        let info = last_good_info(&base);
        assert!(info.available && info.saved_at > 0);

        // A later bad edit is undone by the restore, with the bad file backed up.
        fs::write(&ini, "upscaler = fsr\n").unwrap();
        let mut bad = good.clone();
        bad.launch.rt = "hardware".into();
        let restored = restore_last_good(&bad, &base).unwrap();
        assert_eq!(restored.launch.rt, "off");
        assert_eq!(fs::read_to_string(&ini).unwrap(), "upscaler = dlss\n");
        let backups = fs::read_dir(ini.parent().unwrap())
            .unwrap()
            .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains(".bak-"))
            .count();
        assert_eq!(backups, 1);
    }

    #[test]
    fn storage_inspector_counts_caches_and_clears_only_stale_temp_files() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("cache");
        let data = temp.path().join("data");
        let base = temp.path().join("base");
        fs::create_dir_all(cache.join("dstorage")).unwrap();
        fs::create_dir_all(cache.join("temp")).unwrap();
        fs::create_dir_all(base.join("logs")).unwrap();

        let pso = cache.join("pipelines.bin");
        let ds = cache.join("dstorage").join("chunk0.dat");
        let stale1 = cache.join("partial.tmp");
        let stale2 = cache.join("temp").join("scratch.dat");
        fs::write(&pso, vec![1u8; 4096]).unwrap();
        fs::write(&ds, vec![2u8; 2048]).unwrap();
        fs::write(&stale1, vec![3u8; 512]).unwrap();
        fs::write(&stale2, vec![4u8; 256]).unwrap();

        let before = inspect_storage(&cache, &data, &base);
        assert_eq!(before.shader_cache_bytes, 4096);
        assert_eq!(before.compiled_pipeline_count, 1);
        assert_eq!(before.dstorage_cache_bytes, 2048);
        assert_eq!(before.stale_temp_bytes, 768);
        assert_eq!(before.stale_temp_files, 2);

        let after = clear_stale_temp_files(&cache, &data, &base);
        assert_eq!(after.stale_temp_files, 0);
        assert_eq!(after.stale_temp_bytes, 0);
        assert_eq!(after.shader_cache_bytes, 4096);
        assert_eq!(after.dstorage_cache_bytes, 2048);
        assert!(pso.is_file() && ds.is_file());
        assert!(!stale1.exists() && !stale2.exists());

        // The store's two files go; the rest of the cache stays.
        let store_data = cache.join("dstorage").join("data.bin");
        let store_index = cache.join("dstorage").join("index.bin");
        fs::write(&store_data, vec![5u8; 1024]).unwrap();
        fs::write(&store_index, vec![6u8; 64]).unwrap();
        let cleared = clear_dstorage_store(&cache, &data, &base).unwrap();
        assert!(!store_data.exists() && !store_index.exists());
        assert!(pso.is_file() && ds.is_file());
        assert_eq!(cleared.dstorage_cache_bytes, 2048);
        assert_eq!(cleared.shader_cache_bytes, 4096);
        // Clearing an empty store is not an error.
        assert!(clear_dstorage_store(&cache, &data, &base).is_ok());
    }

    #[test]
    fn the_last_session_tunes_only_what_keeps_the_picture_unless_asked() {
        let playtest = "x dairi: dairi build 2.4.0\n\
            INFO SESSION SUMMARY: secs=900 fps_avg=20.2 fps_low1=8.1 limit=cpu severe_hitches=23\n\
            INFO GOALS: smooth severe_per_min=1.5 fps_low01=6.2 | fast fps_avg=20.2 fps_low1=8.1 | instant latency_avg_ms=183 latency_p99_ms=330\n";
        let mut current = settings::Values::new();
        current.insert("image_boost".into(), "off".into());
        let tune = tune_from_session(playtest, &current, false);
        assert!(tune.found);
        let keys: Vec<&str> = tune.settings.keys().map(String::as_str).collect();
        assert_eq!(keys, ["frame_rate_match", "image_boost", "reflex"]);
        assert!(!tune.settings.contains_key("crowd_density") && !tune.settings.contains_key("frame_generation"));
        assert!(!tune.reason.contains('\n') && tune.reason.contains("1% low 8.1 of 20.2 fps"), "{}", tune.reason);
        assert_eq!(tune.reasons[0], TuneReason { code: "uneven", args: vec!["8.1".into(), "20.2".into(), "1.5".into()] });

        // Ticked: fewer crowds for a processor-bound 20 fps.
        let tune = tune_from_session(playtest, &current, true);
        assert_eq!(tune.settings.get("crowd_density").map(String::as_str), Some("75%"));
        // Card-bound: the next upscaler mode.
        let card = playtest.replace("limit=cpu", "limit=gpu");
        let tune = tune_from_session(&card, &settings::Values::new(), true);
        assert_eq!(tune.settings.get("upscaler_mode").map(String::as_str), Some("balanced"));

        // A fast even session: frame generation auto, nothing lowered.
        let fast = "INFO SESSION SUMMARY: fps_avg=58.0 fps_low1=47.0 limit=gpu\nINFO GOALS: smooth severe_per_min=0.1 | instant latency_avg_ms=60\n";
        let tune = tune_from_session(fast, &settings::Values::new(), true);
        assert_eq!(tune.settings.into_iter().collect::<Vec<_>>(), [("frame_generation".to_owned(), "auto".to_owned())]);

        // An even session at what the player set: nothing.
        let mut on = settings::Values::new();
        on.insert("frame_generation".into(), "off".into());
        on.insert("reflex".into(), "on".into());
        let even = "INFO SESSION SUMMARY: fps_avg=40.0 fps_low1=33.0 limit=gpu\nINFO GOALS: smooth severe_per_min=0.2 | instant latency_avg_ms=95\n";
        let tune = tune_from_session(even, &on, false);
        assert!(tune.settings.is_empty() && tune.reasons[0].code == "even", "{tune:?}");
        // The last session only, and none before the first summary.
        assert!(!tune_from_session("x dairi: dairi build 2.5.0\n", &on, false).found);
        assert!(!tune_from_session(&format!("{playtest}x dairi: dairi build 2.5.0\n"), &on, false).found);
    }

    #[test]
    fn auto_tune_adapts_across_vram_and_cpu_matrix_and_quarantines_proxies_safely() {
        let mk_hw = |gpu: &str, vid: u32, did: u32, vram_gb: usize, ram_gb: u64, log: usize, phys: usize, native_mfg: bool| crate::hardware::Hardware {
            gpu: Some(gpu.into()),
            vendor_id: Some(vid),
            device_id: Some(did),
            gpu_arch: crate::hardware::classify_gpu_arch(Some(vid), Some(did), Some(gpu)),
            vram_bytes: Some(vram_gb * 1024 * 1024 * 1024),
            total_ram_bytes: Some(ram_gb * 1024 * 1024 * 1024),
            logical_cores: log,
            physical_cores: phys,
            os: "Windows 11".into(),
            native_mfg,
        };
        let cfg = Config::default();

        // Without "Performance over quality" the picture is never lowered:
        // the default's hardware RT stays on an 8 GB card.
        let kept = compute_auto_tune(&mk_hw("NVIDIA GeForce RTX 3060 Ti", 0x10DE, 0x2489, 8, 16, 12, 6, false), &cfg);
        assert_eq!((kept.launch.console.as_str(), kept.launch.rt.as_str()), ("series-s", "hardware"));
        assert!(kept.reasons.iter().any(|r| r.contains("Performance over quality")));
        let mut cfg = cfg;
        cfg.launch.perf_over_quality = true;

        // 8 GB RTX 3060 Ti + 6C/12T + 16 GB RAM -> Series S, RT Off, INT8 Auto, Submit-Ahead Auto.
        let low = compute_auto_tune(&mk_hw("NVIDIA GeForce RTX 3060 Ti", 0x10DE, 0x2489, 8, 16, 12, 6, false), &cfg);
        assert_eq!(low.launch.console, "series-s");
        assert_eq!(low.launch.rt, "off");
        assert_eq!(low.launch.dlss_int8, "auto-precision");
        assert_eq!(low.launch.submit_ahead, "auto");

        // 16 GB RTX 5060 Ti + 16C/32T + 32 GB RAM -> Series X, Hardware RT, native MFG (Unlocker OFF).
        let high = compute_auto_tune(&mk_hw("NVIDIA GeForce RTX 5060 Ti", 0x10DE, 0x2C05, 16, 32, 32, 16, true), &cfg);
        assert_eq!(high.launch.console, "series-x");
        assert_eq!(high.launch.rt, "hardware");
        assert!(!high.launch.use_mfg_unlocker);
        assert_eq!(high.launch.dlss_preset, "K");

        // AMD RDNA 2 12 GB + 8C/16T + 32 GB RAM -> Series X, AMD arch, MFG unlocker OFF.
        let amd = compute_auto_tune(&mk_hw("AMD Radeon RX 6700 XT", 0x1002, 0x73DF, 12, 32, 16, 8, false), &cfg);
        assert_eq!(amd.launch.console, "series-x");
        assert_eq!(amd.launch.dlss_preset, "default");
        assert!(!amd.launch.use_mfg_unlocker);
        assert_eq!(amd.settings.get("upscaler").map(String::as_str), Some("fsr"));

        // Intel Arc A770 16 GB -> XeSS Quality; NVIDIA settings are never touched.
        let arc = compute_auto_tune(&mk_hw("Intel(R) Arc(TM) A770 Graphics", 0x8086, 0x56A0, 16, 32, 16, 8, false), &cfg);
        assert_eq!(arc.settings.get("upscaler").map(String::as_str), Some("xess"));
        assert_eq!(arc.settings.get("upscaler_mode").map(String::as_str), Some("quality"));
        assert_eq!(arc.launch.dlss_preset, "default");
        assert!(low.settings.is_empty() && high.settings.is_empty());
        assert_eq!(vendor_upscaler(Some(0x10DE)), None);
        assert_eq!(vendor_upscaler(None), None);

        // Session analyzer flags submit-ahead saturation on 8C/16T hosts.
        let log = "INFO frame fps=19.3 prep_ms=18.3 thin_wait_ms=38.2 used_mb=10062\n[HLE-WATCHDOG] stalled\n";
        let analysis = analyze_session_log(log, &mk_hw("NVIDIA GeForce RTX 5060 Ti", 0x10DE, 0x2C05, 16, 32, 16, 8, true), "on", 8, None);
        assert!(analysis.found);
        assert_eq!(analysis.peak_vram_mb, 10062);
        assert_eq!(analysis.watchdog_alerts, 1);
        assert!(analysis.hints.iter().any(|h| h.contains("Submit-Ahead")));

        // The session summary's long-frame causes and memory pressure.
        let log = "INFO SESSION SUMMARY: severe_hitches=40 hitches_watched=20 hitch_our_wait=1 hitch_paging=9 hitch_starved=2 \
                   hitch_presenter_busy=5 hitch_presenter_waits=3 commit_free_least_mb=612 pressure_lines=3 pressure_given_mb=1840\n";
        let analysis = analyze_session_log(log, &mk_hw("NVIDIA GeForce RTX 5060 Ti", 0x10DE, 0x2C05, 16, 32, 16, 8, true), "auto", 0, None);
        assert!(analysis.hints.iter().any(|h| h.starts_with("9 of 20 long frames waited for memory")), "{:?}", analysis.hints);
        assert!(!analysis.hints.iter().any(|h| h.contains("no CPU free")), "{:?}", analysis.hints);
        assert!(!analysis.hints.iter().any(|h| h.contains("runtime's own waits")), "{:?}", analysis.hints);
        assert!(analysis.hints.iter().any(|h| h.contains("Memory ran low 3 time(s) (free commit fell to 612 MB); the runtime gave back 1840 MB")), "{:?}", analysis.hints);
        // The last session ended without its summary: its last line so far
        // is read, and the session before it is not.
        let log = "INFO dairi: dairi build build=a\nINFO SESSION SUMMARY: hitches_watched=20 hitch_paging=9\n\
                   INFO dairi: dairi build build=b\nINFO SESSION SO FAR: hitches_watched=10 hitch_starved=6\n\
                   INFO SESSION SO FAR: hitches_watched=30 hitch_starved=20\n";
        let analysis = analyze_session_log(log, &mk_hw("NVIDIA GeForce RTX 5060 Ti", 0x10DE, 0x2C05, 16, 32, 16, 8, true), "auto", 0, None);
        assert!(analysis.hints.iter().any(|h| h.starts_with("20 of 30 long frames had threads ready")), "{:?}", analysis.hints);
        assert!(!analysis.hints.iter().any(|h| h.contains("waited for memory")), "{:?}", analysis.hints);
        // Too few long frames looked at: no cause said; whole keys only.
        assert!(summary_hints(" hitches_watched=4 hitch_paging=4").is_empty());
        assert_eq!(summary_count(" xhitch_paging=7 hitch_paging=2", "hitch_paging"), Some(2));
        assert_eq!(summary_count(" hitch_paging=", "hitch_paging"), None);

        // Proxy quarantine renames dinput8.dll safely and blocks traversal.
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("dinput8.dll"), b"proxy").unwrap();
        assert!(quarantine_proxy_dll(temp.path(), "../dinput8.dll").is_err());
        assert_eq!(quarantine_proxy_dll(temp.path(), "dinput8.dll").unwrap(), "dinput8.dll.disabled");
        assert!(temp.path().join("dinput8.dll.disabled").is_file());
    }
}
