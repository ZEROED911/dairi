//! One tracing setup for every binary.
//!
//! Filter with `LARP_LOG` (falls back to `RUST_LOG`), e.g.
//! `LARP_LOG=larp_loader=trace,info`. A plain release build logs info
//! and above whatever the filter asks for; a build with the `diagnostics`
//! feature can log every level and by default logs the layer's own debug
//! lines too.
//!
//! # Levels
//!
//! - `error`: something failed and has consequences the layer cannot
//!   cover (the device is removed, a call with no fallback fails).
//! - `warn`: something went wrong or is not supported and the layer fell
//!   back in a way that may show (a feature refused, a file missing, a view
//!   left null). Once per kind, with a count if it repeats; never for an
//!   expected event.
//! - `info`, what a release build shows: what is running (build, console,
//!   title, device, the settings and switches in effect, the upscaler),
//!   milestones (the world is running, the title exited), and the periodic
//!   frame line with the presents' timing. A few dozen lines at the start,
//!   then a few lines each report.
//! - `debug`, what a diagnostics build shows: the periodic reports of
//!   counters, once-per-kind notes, the debugging switches' states, and
//!   events that come at most a few hundred times a run.
//! - `trace`: one line per object, call or frame beyond that; shown only
//!   when `LARP_LOG` asks for it.
//!
//! # Form
//!
//! - A message starts with its subject and a colon (`copy queue: ...`,
//!   `pipelines: ...`): the thing it is about, in plain words, not the
//!   module, which the target already names.
//! - Then what happened, in plain words. A report says what it counts and
//!   over what (`per frame`, `since the last line`).
//! - Every number has a label and a unit (`sent 12.3 MB/frame`,
//!   `waited 0.4 ms`); identifiers are fields (`hash=...`).
//! - No history and no commentary: no "as before", run names, or why the
//!   code is as it is. That is for comments.
//! - A count that shows a wrong premise when it is not 0 says `expected 0`.
//! - A long report continues on lines indented two spaces; no line much
//!   past 200 characters.

use tracing_subscriber::EnvFilter;
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

/// The most verbose level this build can log.
const CAP: LevelFilter = if cfg!(feature = "diagnostics") {
    LevelFilter::TRACE
} else {
    LevelFilter::INFO
};

/// The filter without `LARP_LOG`: info, and in a diagnostics build the
/// debug lines of the layer's own crates (every target starting `larp`).
const DEFAULT: &str = if cfg!(feature = "diagnostics") {
    "info,larp=debug"
} else {
    "info"
};

use std::io::{self, Write};
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock, mpsc};

static WRITES: AtomicU64 = AtomicU64::new(0);
static COST_NS: AtomicU64 = AtomicU64::new(0);
static DIRECT: AtomicU64 = AtomicU64::new(0);
static BACKGROUND: OnceLock<Background> = OnceLock::new();

enum Job {
    Line(Vec<u8>),
    Drain(mpsc::Sender<()>),
}

struct Background {
    send: mpsc::SyncSender<Job>,
    pool: Mutex<mpsc::Receiver<Vec<u8>>>,
}

impl Background {
    fn start() -> io::Result<Self> {
        let (send, jobs) = mpsc::sync_channel(129);
        let (recycle, pool) = mpsc::sync_channel(128);
        for _ in 0..128 {
            let _ = recycle.try_send(Vec::<u8>::with_capacity(4096));
        }
        std::thread::Builder::new()
            .name("log output".into())
            .spawn(move || {
                for job in jobs {
                    match job {
                        Job::Line(mut line) => {
                            let _ = io::stderr().write_all(&line);
                            line.clear();
                            let _ = recycle.try_send(line);
                        }
                        Job::Drain(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            })?;
        Ok(Self {
            send,
            pool: Mutex::new(pool),
        })
    }

    fn enqueue(&self, bytes: &[u8]) -> bool {
        if bytes.len() > 4096 {
            return false;
        }
        let Some(mut line) = self.pool.try_lock().ok().and_then(|p| p.try_recv().ok()) else {
            return false;
        };
        line.extend_from_slice(bytes);
        self.send.try_send(Job::Line(line)).is_ok()
    }
}

pub fn drain() {
    if let Some(bg) = BACKGROUND.get() {
        let (done, wait) = mpsc::channel();
        if bg.send.try_send(Job::Drain(done)).is_ok() {
            let _ = wait.recv_timeout(std::time::Duration::from_secs(2));
        }
    }
}

pub fn stats() -> [u64; 4] {
    [
        WRITES.load(Relaxed),
        COST_NS.load(Relaxed) / 1000,
        DIRECT.load(Relaxed),
        u64::from(BACKGROUND.get().is_some()),
    ]
}

struct Output;
struct Sink(bool);

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Output {
    type Writer = Sink;
    fn make_writer(&'a self) -> Sink {
        Sink(false)
    }
    fn make_writer_for(&'a self, meta: &tracing::Metadata<'_>) -> Sink {
        Sink(*meta.level() >= tracing::Level::INFO)
    }
}

impl Write for Sink {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let start = std::time::Instant::now();
        let queued = self.0 && BACKGROUND.get().is_some_and(|bg| bg.enqueue(bytes));
        if !queued {
            DIRECT.fetch_add(1, Relaxed);
            io::stderr().write_all(bytes)?;
        }
        WRITES.fetch_add(1, Relaxed);
        COST_NS.fetch_add(start.elapsed().as_nanos() as u64, Relaxed);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        drain();
        io::stderr().flush()
    }
}

pub fn init() {
    if std::env::var("DAIRI_LOG_ASYNC").as_deref() == Ok("1") {
        if let Ok(bg) = Background::start() {
            let _ = BACKGROUND.set(bg);
        }
    }
    let filter = std::env::var("LARP_LOG")
        .or_else(|_| std::env::var("RUST_LOG"))
        .ok()
        .and_then(|v| EnvFilter::try_new(v).ok())
        .unwrap_or_else(|| EnvFilter::new(DEFAULT));
    let _ = tracing_subscriber::registry()
        .with(CAP)
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .with_target(true)
                .with_writer(Output),
        )
        .try_init();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_preserves_bytes_and_falls_back_under_pressure() {
        let (send, jobs) = mpsc::sync_channel(1);
        let (recycle, pool) = mpsc::sync_channel(1);
        recycle.send(Vec::with_capacity(4096)).unwrap();
        let bg = Background {
            send,
            pool: Mutex::new(pool),
        };
        assert!(!bg.enqueue(&[0; 4097]));
        assert!(bg.enqueue(b"one\n"));
        assert!(!bg.enqueue(b"two\n"));
        let Job::Line(line) = jobs.try_recv().unwrap() else {
            panic!()
        };
        assert_eq!(line, b"one\n");
    }
}
