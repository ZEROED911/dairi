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
    pub reasons: Vec<String>,
    pub summary: String,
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

    // 3. VRAM tier, Console Profile & Ray Tracing.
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

    let summary = reasons.join(" · ");
    AutoTuneResult {
        launch,
        reasons,
        summary,
    }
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

    for line in raw.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if lower.contains(" warn ") || trimmed.contains("WARN ") {
            out.warn_count += 1;
        }
        if lower.contains(" error ") || trimmed.contains("ERROR ") {
            out.error_count += 1;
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

#[cfg(test)]
mod tests {
    use super::*;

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

        // Session analyzer flags submit-ahead saturation on 8C/16T hosts.
        let log = "INFO frame fps=19.3 prep_ms=18.3 thin_wait_ms=38.2 used_mb=10062\n[HLE-WATCHDOG] stalled\n";
        let analysis = analyze_session_log(log, &mk_hw("NVIDIA GeForce RTX 5060 Ti", 0x10DE, 0x2C05, 16, 32, 16, 8, true), "on", 8, None);
        assert!(analysis.found);
        assert_eq!(analysis.peak_vram_mb, 10062);
        assert_eq!(analysis.watchdog_alerts, 1);
        assert!(analysis.hints.iter().any(|h| h.contains("Submit-Ahead")));

        // Proxy quarantine renames dinput8.dll safely and blocks traversal.
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("dinput8.dll"), b"proxy").unwrap();
        assert!(quarantine_proxy_dll(temp.path(), "../dinput8.dll").is_err());
        assert_eq!(quarantine_proxy_dll(temp.path(), "dinput8.dll").unwrap(), "dinput8.dll.disabled");
        assert!(temp.path().join("dinput8.dll.disabled").is_file());
    }
}
