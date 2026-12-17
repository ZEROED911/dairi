//! Bounded read-order prediction for the OS file cache. A speculative read
//! never writes a game destination or owns a scheduler slot.
use super::File;
use std::os::windows::fs::FileExt;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{LazyLock, Mutex, mpsc};
use std::time::{Duration, Instant};

const WINDOW: usize = 1024;
const BYTE_LIMIT: u32 = 65536;
static ENABLED: LazyLock<bool> =
    LazyLock::new(|| std::env::var("DAIRI_STREAM_PREDICT").is_ok_and(|value| value.trim() == "1"));
static READS: AtomicU64 = AtomicU64::new(0);
static BYTES: AtomicU64 = AtomicU64::new(0);
static HITS: AtomicU64 = AtomicU64::new(0);
static AIM_HINTS: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct ReadKey {
    file: u64,
    offset: u64,
    length: u32,
}

impl ReadKey {
    fn bucket(self) -> usize {
        let mixed = self.offset.rotate_left(24) ^ self.file ^ u64::from(self.length);
        ((mixed.wrapping_mul(0x9e3779b97f4a7c15) >> 54) as usize) & (WINDOW - 1)
    }
}

#[derive(Clone, Copy, Default)]
struct Transition {
    from: ReadKey,
    to: ReadKey,
    observations: u8,
}

struct Model {
    last: ReadKey,
    last_hint: ReadKey,
    ordered: [Transition; WINDOW],
    admitted: Option<Instant>,
}

impl Model {
    fn predict(&mut self, read: ReadKey) -> Option<ReadKey> {
        let last = std::mem::replace(&mut self.last, read);
        if last.file != 0 && last.file == read.file && last != read {
            let known = &mut self.ordered[last.bucket()];
            if known.from == last && known.to == read {
                known.observations = known.observations.saturating_add(1);
            } else {
                *known = Transition {
                    from: last,
                    to: read,
                    observations: 1,
                };
            }
        }
        let trained = self.ordered[read.bucket()];
        if trained.from == read && trained.observations >= 2 {
            return Some(trained.to);
        }
        // Two adjacent actual requests justify trying the next chunk.
        if last.file == read.file
            && last.offset.checked_add(u64::from(last.length)) == Some(read.offset)
        {
            return Some(ReadKey {
                offset: read.offset.checked_add(u64::from(read.length))?,
                ..read
            });
        }
        None
    }
}

struct Hint {
    file: std::fs::File,
    generation: u64,
    offset: u64,
    length: u32,
}

static MODEL: LazyLock<Mutex<Model>> = LazyLock::new(|| {
    Mutex::new(Model {
        last: ReadKey::default(),
        last_hint: ReadKey::default(),
        ordered: [Transition::default(); WINDOW],
        admitted: None,
    })
});
static WORKER: LazyLock<Option<mpsc::SyncSender<Hint>>> = LazyLock::new(|| {
    let (send, recv) = mpsc::sync_channel::<Hint>(1);
    std::thread::Builder::new()
        .name("file read ahead".into())
        .spawn(move || {
            crate::modules::placement::set_background_urgent(false);
            let mut bytes = vec![0; BYTE_LIMIT as usize];
            let mut reader = None::<(u64, std::fs::File)>;
            while let Ok(hint) = recv.recv() {
                if larp_gpu::memory_critical() {
                    continue;
                }
                if reader
                    .as_ref()
                    .is_none_or(|(open, _)| *open != hint.generation)
                {
                    reader = super::reopen_read(&hint.file)
                        .ok()
                        .map(|file| (hint.generation, file));
                }
                let Some((_, file)) = &reader else { continue };
                match file.seek_read(&mut bytes[..hint.length as usize], hint.offset) {
                    Ok(n) if n > 0 => {
                        READS.fetch_add(1, Relaxed);
                        BYTES.fetch_add(n as u64, Relaxed);
                    }
                    Ok(_) | Err(_) => {}
                }
            }
        })
        .ok()?;
    Some(send)
});

pub(super) fn observe(file: &File, offset: u64, length: u32) {
    if !*ENABLED || length == 0 || larp_gpu::memory_critical() {
        return;
    }
    let Ok(mut model) = MODEL.try_lock() else {
        return;
    };
    let read = ReadKey {
        file: file.generation,
        offset,
        length,
    };
    if read == model.last_hint {
        HITS.fetch_add(1, Relaxed);
        model.last_hint = ReadKey::default();
    }
    let Some(next) = model.predict(read) else {
        return;
    };
    let aiming = larp_gpu::inputtrace::aim_streaming();
    let interval = Duration::from_millis(if aiming { 16 } else { 50 });
    let now = Instant::now();
    if next == model.last_hint || model.admitted.is_some_and(|last| now - last < interval) {
        return;
    }
    model.admitted = Some(now);
    drop(model);
    let Ok(handle) = file.file.try_clone() else {
        return;
    };
    let limit = next.length.min(BYTE_LIMIT);
    if next.offset.checked_add(u64::from(limit)).is_none() {
        return;
    }
    let Some(send) = WORKER.as_ref() else { return };
    if send
        .try_send(Hint {
            file: handle,
            generation: next.file,
            offset: next.offset,
            length: limit,
        })
        .is_ok()
    {
        if aiming {
            AIM_HINTS.fetch_add(1, Relaxed);
        }
        if let Ok(mut model) = MODEL.try_lock() {
            model.last_hint = next;
        }
    }
}

pub(super) fn report() {
    tracing::info!(
        enabled = *ENABLED,
        reads = READS.load(Relaxed),
        bytes = BYTES.load(Relaxed),
        matched_requests = HITS.load(Relaxed),
        aim_hints = AIM_HINTS.load(Relaxed),
        "stream prediction"
    );
}

#[test]
fn prediction_learns_repeats_without_crossing_files() {
    let mut model = Model {
        last: ReadKey::default(),
        last_hint: ReadKey::default(),
        ordered: [Transition::default(); WINDOW],
        admitted: None,
    };
    let a = ReadKey {
        file: 1,
        offset: 0,
        length: 32,
    };
    let b = ReadKey { offset: 160, ..a };
    let c = ReadKey { file: 2, ..a };
    assert_eq!(model.predict(a), None);
    assert_eq!(model.predict(b), None);
    assert_eq!(model.predict(a), None);
    model.predict(b);
    assert_eq!(model.predict(a), Some(b));
    assert_eq!(model.predict(c), None);
    assert_eq!(
        model.predict(ReadKey { offset: 32, ..c }),
        Some(ReadKey { offset: 64, ..c })
    );
}
