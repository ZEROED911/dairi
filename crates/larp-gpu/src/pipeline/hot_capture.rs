//! Save ranked shader inputs and pre-replacement DXIL in the background.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};
use std::sync::{OnceLock, mpsc};

const RANKED: &str = include_str!("../../../../tools/bench/hot-shaders.txt");
const MAX_PENDING_BYTES: usize = 16 * 1024 * 1024;
static DEFAULT_DIR: OnceLock<PathBuf> = OnceLock::new();
static PENDING_BYTES: AtomicUsize = AtomicUsize::new(0);
static SAVED: AtomicUsize = AtomicUsize::new(0);
static SKIPPED: AtomicUsize = AtomicUsize::new(0);

struct Capture {
    stem: String,
    container: Vec<u8>,
    dxil: Option<Vec<u8>>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        let size = self.container.len() + self.dxil.as_ref().map_or(0, Vec::len);
        PENDING_BYTES.fetch_sub(size, Relaxed);
    }
}

pub(super) fn enable() {
    if let Some(base) = std::env::var_os("LOCALAPPDATA").filter(|v| !v.is_empty()) {
        let dir = PathBuf::from(base).join("larp").join("hot-shaders");
        if DEFAULT_DIR.set(dir).is_ok() {
            crate::on_every_report(report);
        }
    }
}

pub(super) fn save(hash: &str, stage: &str, container: &[u8], dxil: Option<&[u8]>) {
    static FULL_DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    if let Some(dir) = FULL_DIR.get_or_init(|| std::env::var_os("LARP_SHADER_SAVE").map(PathBuf::from)) {
        let _ = write_pair(dir, &format!("{hash}.{stage}"), container, dxil);
        return;
    }
    if !RANKED.lines().any(|ranked| ranked == hash) {
        return;
    }
    static WRITER: OnceLock<Option<mpsc::SyncSender<Capture>>> = OnceLock::new();
    let Some(writer) = WRITER.get_or_init(start_writer) else {
        return;
    };
    let size = container.len() + dxil.map_or(0, <[u8]>::len);
    let reserve = |used: usize| used.checked_add(size).filter(|&total| total <= MAX_PENDING_BYTES);
    if crate::memory_critical() || PENDING_BYTES.fetch_update(Relaxed, Relaxed, reserve).is_err() {
        SKIPPED.fetch_add(1, Relaxed);
        return;
    }

    let record = Capture {
        stem: format!("{hash}.{stage}"),
        container: container.to_vec(),
        dxil: dxil.map(<[u8]>::to_vec),
    };
    if writer.try_send(record).is_err() {
        SKIPPED.fetch_add(1, Relaxed);
    }
}

fn start_writer() -> Option<mpsc::SyncSender<Capture>> {
    let dir = match std::env::var_os("DAIRI_HOT_SHADER_SAVE") {
        Some(value) if value == "0" => return None,
        Some(value) if !value.is_empty() => PathBuf::from(value),
        _ => DEFAULT_DIR.get()?.clone(),
    };
    let (sender, receiver) = mpsc::sync_channel::<Capture>(16);
    std::thread::Builder::new()
        .name("ranked shader writer".into())
        .spawn(move || {
            crate::host::background_thread(false);
            while let Ok(record) = receiver.recv() {
                if crate::memory_critical()
                    || write_pair(&dir, &record.stem, &record.container, record.dxil.as_deref()).is_err()
                {
                    SKIPPED.fetch_add(1, Relaxed);
                } else {
                    SAVED.fetch_add(1, Relaxed);
                }
            }
        })
        .ok()?;
    Some(sender)
}

fn report() {
    let saved = SAVED.swap(0, Relaxed);
    let skipped = SKIPPED.swap(0, Relaxed);
    if saved != 0 || skipped != 0 {
        tracing::info!(saved, skipped, "ranked shader capture");
    }
}

fn write_pair(dir: &Path, stem: &str, container: &[u8], dxil: Option<&[u8]>) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    write(dir, stem, "cdxil", container)?;
    if let Some(dxil) = dxil {
        write(dir, stem, "dxil", dxil)?;
    }
    Ok(())
}

fn write(dir: &Path, stem: &str, ext: &str, bytes: &[u8]) -> std::io::Result<()> {
    static SEQUENCE: AtomicUsize = AtomicUsize::new(0);
    let final_path = dir.join(format!("{stem}.{ext}"));
    let id = std::process::id();
    let sequence = SEQUENCE.fetch_add(1, Relaxed);
    let temporary = dir.join(format!("{stem}.{ext}.{id}.{sequence}.tmp"));
    let result = std::fs::write(&temporary, bytes)
        .and_then(|()| std::fs::rename(&temporary, final_path));
    if result.is_err() {
        let _ = std::fs::remove_file(temporary);
    }
    result
}
