//! Correlate input with the actual present intervals. The input path publishes
//! edges with atomics. Only the present meter touches the bounded windows.
//! Each present samples cumulative counters once. No added GPU queries,
//! thread enumeration or waits. Each completed window emits one line.
//! Landed graphics time can lag the CPU by the outstanding queue depth.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::Instant;

const WINDOW_US: u64 = 2_000_000;
const SAMPLES: usize = 512;
const WINDOWS: usize = 16;

static EPOCH: LazyLock<Instant> = LazyLock::new(Instant::now);
static AIM: LazyLock<bool> = LazyLock::new(|| crate::enabled_by_default("DAIRI_AIM_TRACE"));
static MAP: LazyLock<bool> = LazyLock::new(|| crate::enabled_by_default("DAIRI_MAP_TRACE"));
static PAD: LazyLock<bool> = LazyLock::new(|| crate::enabled_by_default("DAIRI_PAD_TRACE"));

static AIM_STREAM: LazyLock<bool> =
    LazyLock::new(|| crate::enabled_by_default("DAIRI_AIM_PREFETCH"));
static AIM_STREAM_UNTIL: AtomicU64 = AtomicU64::new(0);

pub fn aim_streaming() -> bool {
    let until = AIM_STREAM_UNTIL.load(Relaxed);
    until != 0 && now_us() < until
}

static AIM_SIGNALS: AtomicU64 = AtomicU64::new(0);
static PAN: AtomicBool = AtomicBool::new(false);
static STARTS: AtomicU64 = AtomicU64::new(0);
static FINISHED: AtomicU64 = AtomicU64::new(0);
static LOST: AtomicU64 = AtomicU64::new(0);
static AIM_MAX: AtomicU64 = AtomicU64::new(0);
static AIM_MISSES: AtomicU64 = AtomicU64::new(0);
static PAN_FRAMES: AtomicU64 = AtomicU64::new(0);
static PAN_MAX: AtomicU64 = AtomicU64::new(0);
static PAN_MISSES: AtomicU64 = AtomicU64::new(0);
static PAD_USES: AtomicU64 = AtomicU64::new(0);
static PAD_MAX: AtomicU64 = AtomicU64::new(0);
static PAD_SUM: AtomicU64 = AtomicU64::new(0);
static FAST_POLLS: AtomicU64 = AtomicU64::new(0);

pub fn aim_enabled() -> bool {
    *AIM || *AIM_STREAM
}

pub fn pad_enabled() -> bool {
    *PAD
}

fn now_us() -> u64 {
    EPOCH.elapsed().as_micros() as u64 + 1
}

/// Coalesce simultaneous inputs consumed by one camera frame.
pub fn aim_start() {
    if *AIM_STREAM {
        AIM_STREAM_UNTIL.store(now_us().saturating_add(WINDOW_US), Relaxed);
    }
    if *AIM {
        let _ = AIM_SIGNALS.compare_exchange(0, now_us(), Relaxed, Relaxed);
    }
}

/// The map camera applied a nonzero drag.
pub fn map_pan() {
    if *MAP {
        PAN.store(true, Relaxed);
    }
}

/// Age of the last current moving-stick sample read before live camera look.
pub fn pad_camera(age_us: u64) {
    if *PAD {
        PAD_USES.fetch_add(1, Relaxed);
        PAD_MAX.fetch_max(age_us, Relaxed);
        PAD_SUM.fetch_add(age_us, Relaxed);
    }
}

pub fn fast_poll() {
    FAST_POLLS.fetch_add(1, Relaxed);
}

pub(crate) fn summary() -> [(&'static str, u64); 12] {
    let uses = PAD_USES.load(Relaxed);
    [
        ("aim_starts", STARTS.load(Relaxed)),
        ("aim_windows", FINISHED.load(Relaxed)),
        ("aim_windows_dropped", LOST.load(Relaxed)),
        ("aim_max_us", AIM_MAX.load(Relaxed)),
        ("aim_over_50ms", AIM_MISSES.load(Relaxed)),
        ("map_pan_frames", PAN_FRAMES.load(Relaxed)),
        ("map_pan_max_us", PAN_MAX.load(Relaxed)),
        ("map_pan_over_25ms", PAN_MISSES.load(Relaxed)),
        ("pad_camera_samples", uses),
        ("pad_camera_age_avg_us", PAD_SUM.load(Relaxed) / uses.max(1)),
        ("pad_camera_age_max_us", PAD_MAX.load(Relaxed)),
        ("pad_fast_polls", FAST_POLLS.load(Relaxed)),
    ]
}

#[derive(Clone, Copy, Default)]
struct Totals {
    reads: u64,
    late: u64,
    gpu: u64,
    cpu: u64,
    ticks: u64,
}

struct Window {
    id: u64,
    start_us: u64,
    baseline: Totals,
    times: [u32; SAMPLES],
    frames: usize,
    max_us: u32,
    over: u32,
    prep: u64,
    pso_wait: u64,
}

impl Window {
    const EMPTY: Self = Self {
        id: 0,
        start_us: 0,
        baseline: Totals {
            reads: 0,
            late: 0,
            gpu: 0,
            cpu: 0,
            ticks: 0,
        },
        times: [0; SAMPLES],
        frames: 0,
        max_us: 0,
        over: 0,
        prep: 0,
        pso_wait: 0,
    };

    fn record(&mut self, now: u64, dt_us: u32, prep: u64, pso_wait: u64) -> bool {
        if let Some(t) = self.times.get_mut(self.frames) {
            *t = dt_us;
        }
        self.frames += 1;
        self.max_us = self.max_us.max(dt_us);
        self.over += u32::from(dt_us > 50_000);
        self.prep += prep;
        self.pso_wait += pso_wait;
        now.saturating_sub(self.start_us) >= WINDOW_US
    }

    fn report(&self, counts: Totals, hz: u64) {
        let ticks = counts.ticks.wrapping_sub(self.baseline.ticks);
        let card_us = (u128::from(ticks) * 1_000_000).checked_div(u128::from(hz));
        tracing::info!(
            id = self.id,
            frames = self.frames,
            max_us = self.max_us,
            over_50ms = self.over,
            prep_us = self.prep,
            pso_wait_us = self.pso_wait,
            card_us = card_us.unwrap_or_default() as u64,
            card_valid = card_us.is_some(),
            reads = counts.reads.saturating_sub(self.baseline.reads),
            late_reads = counts.late.saturating_sub(self.baseline.late),
            cpu_detiles = counts.cpu.saturating_sub(self.baseline.cpu),
            gpu_detiles = counts.gpu.saturating_sub(self.baseline.gpu),
            truncated = self.frames > SAMPLES,
            dt_us = ?&self.times[..self.frames.min(SAMPLES)],
            "aim window"
        );
    }
}

struct Meter {
    previous: Option<Totals>,
    windows: [Window; WINDOWS],
}

impl Meter {
    fn start(&mut self, id: u64, at: u64, counts: Totals) -> bool {
        let Some(w) = self.windows.iter_mut().find(|w| w.id == 0) else {
            return false;
        };
        *w = Window {
            id,
            start_us: at,
            baseline: self.previous.unwrap_or(counts),
            ..Window::EMPTY
        };
        true
    }
}

// Only the present meter takes this lock. No other thread can hold it.
static METER: Mutex<Meter> = Mutex::new(Meter {
    previous: None,
    windows: [const { Window::EMPTY }; WINDOWS],
});

pub(crate) fn frame(dt_us: u32, prep: u64, pso_wait: u64, reads: u64, late: u64) {
    if PAN.swap(false, Relaxed) {
        PAN_FRAMES.fetch_add(1, Relaxed);
        PAN_MAX.fetch_max(u64::from(dt_us), Relaxed);
        PAN_MISSES.fetch_add(u64::from(dt_us > 25_000), Relaxed);
    }
    if !*AIM {
        return;
    }
    let start = AIM_SIGNALS.swap(0, Relaxed);
    let (ticks, hz) = crate::cardzones::landed_graphics();
    let [gpu, cpu, _] = crate::detile_gpu::totals();
    let counts = Totals {
        reads,
        late,
        gpu,
        cpu,
        ticks,
    };
    let mut meter = METER.lock().unwrap_or_else(PoisonError::into_inner);
    if start != 0 {
        let id = STARTS.fetch_add(1, Relaxed) + 1;
        if !meter.start(id, start, counts) {
            LOST.fetch_add(1, Relaxed);
        }
    }
    meter.previous = Some(counts);
    let mut now = None;
    for w in &mut meter.windows {
        if w.id == 0 {
            continue;
        }
        if now.is_none() {
            AIM_MAX.fetch_max(u64::from(dt_us), Relaxed);
            AIM_MISSES.fetch_add(u64::from(dt_us > 50_000), Relaxed);
        }
        // Include both boundary frames, even if the very first hitch
        // stalled presentation for longer than the entire window.
        if w.record(*now.get_or_insert_with(now_us), dt_us, prep, pso_wait) {
            w.report(counts, hz);
            w.id = 0;
            FINISHED.fetch_add(1, Relaxed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_hitch_and_both_boundaries_are_counted() {
        let mut w = Window {
            start_us: 25,
            ..Window::EMPTY
        };
        assert!(!w.record(25, 50_000, 2, 1));
        assert!(!w.record(24 + WINDOW_US, 50_001, 4, 2));
        assert!(w.record(25 + WINDOW_US, 3_313_200, 6, 3));
        assert_eq!((w.frames, w.max_us, w.over), (3, 3_313_200, 2));
        assert_eq!((w.prep, w.pso_wait), (12, 6));
        assert_eq!(&w.times[..3], &[50_000, 50_001, 3_313_200]);
    }

    #[test]
    fn repeated_starts_are_bounded_and_never_overwrite_an_active_window() {
        let mut meter = Meter {
            previous: Some(Totals {
                reads: 9,
                ..Totals::default()
            }),
            windows: [const { Window::EMPTY }; WINDOWS],
        };
        for id in 1..=WINDOWS as u64 {
            assert!(meter.start(id, id * 100, Totals::default()));
        }
        assert!(!meter.start(33, 4_000, Totals::default()));
        assert_eq!(meter.windows[0].id, 1);
        assert_eq!(meter.windows[0].baseline.reads, 9);
        meter.windows[0].id = 0;
        assert!(meter.start(34, 4_001, Totals::default()));
        assert_eq!(meter.windows[1].id, 2);
    }

    #[test]
    fn high_refresh_truncates_only_the_raw_trace() {
        let mut w = Window::EMPTY;
        for i in 0..SAMPLES {
            assert!(!w.record(i as u64 * 1_000, 1_000, 1, 0));
        }
        assert!(w.record(WINDOW_US, 51_000, 1, 0));
        assert_eq!(w.frames, SAMPLES + 1);
        assert_eq!(w.over, 1);
        assert_eq!(w.max_us, 51_000);
    }
}
