//! The performance panel, in the output's top left corner
//! ([`super::show_in_corner`]): the title's frame rate and frame time over
//! the last second (with the rate frame generation presents at, while it
//! runs, in brackets after the title's) and a graph of the last frames'
//! times, the same pair
//! for the slowest hundredth and thousandth of the last minute's frames and
//! for its longest frame, how busy the card is and what a frame copies, how
//! busy the processors are (this process and the whole PC), the
//! process's and the card's memory (VRAM use, streaming target and DXGI
//! budget), what of the card's memory each of the layer's
//! pools holds (`crate::hostmem`), and the host pipelines made and being
//! made. Toggled with F9 (`larp_hle`'s
//! gameinput), shown from the start with `LARP_PERF_OVERLAY=1`. The
//! settings menu, in the middle, shows beside it.
//!
//! Hidden, a present reads one atomic here. Shown, each of the title's
//! frames at the host's present notes its time ([`frame`]), and four times a
//! second a worker makes and draws the panel from the recorded times, the
//! frame line's figures ([`second`]), and the system's memory queries.

use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};

/// Live status of the HLE mission-hang watchdog shown on the F9 HUD.
#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HleWatchdogStatus {
    Off = 0,
    Armed = 1,
    Rescuing = 2,
}

static HLE_WATCHDOG_STATE: AtomicU8 = AtomicU8::new(HleWatchdogStatus::Off as u8);
static HLE_WATCHDOG_RESCUES: AtomicU32 = AtomicU32::new(0);
static UNSTICK_30FPS_ACTIVE: AtomicBool = AtomicBool::new(false);
static UNSTICK_30FPS_COUNT: AtomicU32 = AtomicU32::new(0);

/// Publishes live HLE mission-hang watchdog state into the lock-free F9 HUD slots.
pub fn set_hle_watchdog(status: HleWatchdogStatus, rescues: u32) {
    HLE_WATCHDOG_STATE.store(status as u8, Ordering::Release);
    HLE_WATCHDOG_RESCUES.store(rescues, Ordering::Relaxed);
}

pub(crate) fn hle_watchdog_snapshot() -> (HleWatchdogStatus, u32) {
    let status = match HLE_WATCHDOG_STATE.load(Ordering::Acquire) {
        1 => HleWatchdogStatus::Armed,
        2 => HleWatchdogStatus::Rescuing,
        _ => HleWatchdogStatus::Off,
    };
    (status, HLE_WATCHDOG_RESCUES.load(Ordering::Relaxed))
}

/// Publishes live 30 FPS Mission Unstick active state and activation count to F9 HUD.
pub fn set_unstick_30fps(active: bool, count: u32) {
    UNSTICK_30FPS_ACTIVE.store(active, Ordering::Release);
    UNSTICK_30FPS_COUNT.store(count, Ordering::Relaxed);
}

pub(crate) fn unstick_30fps_snapshot() -> (bool, u32) {
    (
        UNSTICK_30FPS_ACTIVE.load(Ordering::Acquire),
        UNSTICK_30FPS_COUNT.load(Ordering::Relaxed),
    )
}

/// The panel's size: off, simple (FPS, frame time, 1% low), or full.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Size {
    Off = 0,
    Simple = 1,
    Full = 2,
}

impl Size {
    pub fn of(n: u32) -> Size {
        match n % 3 {
            1 => Size::Simple,
            2 => Size::Full,
            _ => Size::Off,
        }
    }
}

/// Presses of F9 so far (`Size::of(TOGGLES)` cycles Off -> Simple -> Full -> Off);
/// [`UNREAD`] until the environment was read.
static TOGGLES: AtomicU32 = AtomicU32::new(UNREAD);
const UNREAD: u32 = u32::MAX;

/// [`TOGGLES`], read from the environment the first time.
fn toggles() -> u32 {
    let t = TOGGLES.load(Ordering::Acquire);
    if t != UNREAD {
        return t;
    }
    let start = match crate::env_var("PERF_OVERLAY").unwrap_or_default().trim().to_ascii_lowercase().as_str() {
        "" | "0" | "off" => Size::Off,
        "mini" | "small" | "simple" => Size::Simple,
        _ => Size::Full,
    };
    let _ = TOGGLES.compare_exchange(UNREAD, start as u32, Ordering::AcqRel, Ordering::Acquire);
    TOGGLES.load(Ordering::Acquire)
}

/// Cycles the performance overlay: Off -> Simple -> Full -> Off.
pub fn toggle() {
    toggles();
    // Under the sampler's lock, so that a panel being made as it is hidden
    // is not shown after.
    let mut held = sampler::lock();
    let next = TOGGLES.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
    match Size::of(next) {
        Size::Off => {
            *held = None;
            sampler::clear();
            super::hide_corner();
        }
        Size::Simple | Size::Full => {
            // Preserve collected frame history when switching Simple -> Full
            // and force an immediate redraw on the next frame.
            if let Some(s) = held.as_mut() {
                s.switch_session(next);
            }
        }
    }
}

/// Swap chain presents so far, on either path (the title's frames, and
/// frame generation's own with them).
static PRESENTS: AtomicU64 = AtomicU64::new(0);

/// A swap chain present was made.
pub(crate) fn presented() {
    PRESENTS.fetch_add(1, Ordering::Relaxed);
}

/// Frames shown by a present beyond the one it was given: those Streamline's
/// frame generation adds to it.
pub(crate) fn presented_more(n: u64) {
    PRESENTS.fetch_add(n, Ordering::Relaxed);
}

/// The frame line's figures of its last second, as f32 bits (NaN before
/// the first): the card's busy share in percent, the megabytes of title
/// memory a frame copied, per-frame CPU submission prep ms, and GPU wait ms.
static BUSY: AtomicU32 = AtomicU32::new(u32::MAX);
static COPIED: AtomicU32 = AtomicU32::new(u32::MAX);
static CPU_PREP_MS: AtomicU32 = AtomicU32::new(u32::MAX);
static GPU_WAIT_MS: AtomicU32 = AtomicU32::new(u32::MAX);

/// The last second's per-frame milliseconds waited for thin lists and for
/// the heap's feed, as f32 bits (NaN before the first).
static THIN_WAIT_MS: AtomicU32 = AtomicU32::new(u32::MAX);
static HEAPFEED_MS: AtomicU32 = AtomicU32::new(u32::MAX);

/// The waits of the second just counted (`host`'s meter).
pub(crate) fn waits_second(thin_wait_ms: f64, heapfeed_ms: f64) {
    THIN_WAIT_MS.store((thin_wait_ms as f32).to_bits(), Ordering::Relaxed);
    HEAPFEED_MS.store((heapfeed_ms as f32).to_bits(), Ordering::Relaxed);
}

/// The frame line's figures of the second just counted (`host`'s meter).
pub(crate) fn second(busy_percent: f64, copied_mb: f64, cpu_prep_ms: f64, gpu_wait_ms: f64) {
    BUSY.store((busy_percent as f32).to_bits(), Ordering::Relaxed);
    COPIED.store((copied_mb as f32).to_bits(), Ordering::Relaxed);
    CPU_PREP_MS.store((cpu_prep_ms as f32).to_bits(), Ordering::Relaxed);
    GPU_WAIT_MS.store((gpu_wait_ms as f32).to_bits(), Ordering::Relaxed);
}

/// Thread IDs and kernel + user times from a Windows x64 SystemProcessInformation snapshot.
#[cfg(any(test, all(windows, target_arch = "x86_64")))]
fn process_threads(mut buf: &[u8], me: u32) -> Vec<(u32, u64)> {
    const HEADER: usize = 0x100;
    const THREAD: usize = 0x50;
    while buf.len() >= HEADER {
        let next = u32::from_le_bytes(buf[..4].try_into().unwrap()) as usize;
        let end = if next == 0 { buf.len() } else { next };
        if !(HEADER..=buf.len()).contains(&end) {
            break;
        }
        // UniqueProcessId is at +0x50. +0x68 is the process key (#315).
        let pid = u64::from_le_bytes(buf[0x50..0x58].try_into().unwrap());
        if pid == u64::from(me) {
            let count = u32::from_le_bytes(buf[4..8].try_into().unwrap()) as usize;
            let mut out = Vec::with_capacity(count.min((end - HEADER) / THREAD));
            for thread in buf[HEADER..end].chunks_exact(THREAD).take(count) {
                let tid = u64::from_le_bytes(thread[0x30..0x38].try_into().unwrap()) as u32;
                if tid != 0 {
                    let kernel = i64::from_le_bytes(thread[..8].try_into().unwrap()).max(0) as u64;
                    let user = i64::from_le_bytes(thread[8..16].try_into().unwrap()).max(0) as u64;
                    out.push((tid, kernel + user));
                }
            }
            return out;
        }
        buf = &buf[end..];
    }
    Vec::new()
}

#[cfg(test)]
#[test]
fn thread_sample_matches_the_process_id_and_stays_within_its_record() {
    let mut buf = [0u8; 0x350];
    buf[..4].copy_from_slice(&0x100u32.to_le_bytes());
    buf[0x68..0x70].copy_from_slice(&42u64.to_le_bytes()); // Decoy process key.
    let process = &mut buf[0x100..];
    process[..4].copy_from_slice(&0x150u32.to_le_bytes());
    process[4..8].copy_from_slice(&2u32.to_le_bytes()); // Only one complete thread fits.
    process[0x50..0x58].copy_from_slice(&42u64.to_le_bytes());
    process[0x100..0x108].copy_from_slice(&7i64.to_le_bytes());
    process[0x108..0x110].copy_from_slice(&11i64.to_le_bytes());
    process[0x130..0x138].copy_from_slice(&17u64.to_le_bytes());
    process[0x180..0x188].copy_from_slice(&99u64.to_le_bytes()); // In the next process.
    assert_eq!(process_threads(&buf, 42), [(17, 18)]);
    assert!(process_threads(&buf, 43).is_empty());
}

type CpuPercentages = (f32, f32, Option<f32>);

/// CPU use over the last second or more: this process's and the whole PC's,
/// in percent of all the PC's logical processors, and the busiest thread of
/// this process, in percent of one processor (near 100% that thread is what
/// holds the frame rate back). `None` until two readings a second apart.
/// The thread percentage needs at least one thread common to both readings.
fn cpu_percent() -> Option<CpuPercentages> {
    use std::sync::Mutex;
    use std::time::Instant;

    /// One reading: when, this process's kernel + user time, and the PC's
    /// idle and kernel + user time (all in 100 ns units).
    #[derive(Clone, Copy)]
    struct Reading {
        at: Instant,
        process: u64,
        idle: u64,
        total: u64,
    }
    /// The last reading, the figures of the last full second, and each
    /// thread's kernel + user time at the last reading.
    static LAST: Mutex<(Option<Reading>, Option<CpuPercentages>, Vec<(u32, u64)>)> = Mutex::new((None, None, Vec::new()));

    /// Each thread of this process: its id and kernel + user time (100 ns units).
    /// Uses `NtQuerySystemInformation(SystemProcessInformation)` directly instead
    /// of `CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD)` so it avoids mapping and
    /// unmapping a kernel section (`ZwUnmapViewOfSection`) and ~100 OpenThread
    /// syscalls every second while the F9 overlay is open.
    #[cfg(all(windows, target_arch = "x86_64"))]
    fn threads() -> Vec<(u32, u64)> {
        use std::ffi::c_void;
        use windows_sys::Win32::System::Threading::GetCurrentProcessId;

        #[link(name = "ntdll", kind = "raw-dylib")]
        unsafe extern "system" {
            fn NtQuerySystemInformation(
                class: u32,
                info: *mut c_void,
                len: u32,
                ret_len: *mut u32,
            ) -> i32;
        }

        const SYSTEM_PROCESS_INFORMATION: u32 = 5;
        const STATUS_INFO_LENGTH_MISMATCH: i32 = -1073741820; // 0xC0000004
        static BUF: Mutex<Vec<u8>> = Mutex::new(Vec::new());
        let mut buf = BUF.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if buf.len() < 256 * 1024 {
            buf.resize(256 * 1024, 0);
        }
        let mut ret_len = 0u32;
        for _ in 0..4 {
            // SAFETY: querying SystemProcessInformation into a reusable buffer.
            let st = unsafe {
                NtQuerySystemInformation(
                    SYSTEM_PROCESS_INFORMATION,
                    buf.as_mut_ptr().cast(),
                    buf.len() as u32,
                    &mut ret_len,
                )
            };
            if st >= 0 {
                // SAFETY: plain process ID query.
                let me = unsafe { GetCurrentProcessId() };
                return process_threads(&buf[..ret_len as usize], me);
            }
            if st == STATUS_INFO_LENGTH_MISMATCH {
                let next_len = (ret_len as usize).max(buf.len() * 2).min(32 * 1024 * 1024);
                buf.resize(next_len, 0);
            } else {
                break;
            }
        }
        Vec::new()
    }
    #[cfg(not(all(windows, target_arch = "x86_64")))]
    fn threads() -> Vec<(u32, u64)> {
        Vec::new()
    }

    #[cfg(windows)]
    fn read() -> Option<Reading> {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes, GetSystemTimes};
        let ticks = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
        let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
        let (mut idle, mut sys_kernel, mut sys_user) = (zero, zero, zero);
        // SAFETY: plain queries filling the FILETIMEs given.
        let ok = unsafe {
            GetProcessTimes(GetCurrentProcess(), &mut created, &mut exited, &mut kernel, &mut user) != 0
                && GetSystemTimes(&mut idle, &mut sys_kernel, &mut sys_user) != 0
        };
        // The PC's kernel time includes its idle time.
        ok.then(|| Reading {
            at: Instant::now(),
            process: ticks(kernel) + ticks(user),
            idle: ticks(idle),
            total: ticks(sys_kernel) + ticks(sys_user),
        })
    }
    #[cfg(not(windows))]
    fn read() -> Option<Reading> {
        None
    }

    let mut last = LAST.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let now = read()?;
    match last.0 {
        Some(before) if now.at.duration_since(before.at).as_secs_f32() >= 1.0 => {
            let total = now.total.saturating_sub(before.total);
            let wall = now.at.duration_since(before.at).as_secs_f64() * 1e7;
            let threads = threads();
            if total > 0 {
                let busy = total.saturating_sub(now.idle.saturating_sub(before.idle));
                let process = now.process.saturating_sub(before.process);
                let pct = |part: u64| (part as f64 * 100.0 / total as f64).clamp(0.0, 100.0) as f32;
                let busiest = threads
                    .iter()
                    .filter_map(|&(id, t)| last.2.iter().find(|p| p.0 == id).map(|p| t.saturating_sub(p.1)))
                    .max();
                let one_core = busiest.map(|t| (t as f64 * 100.0 / wall).clamp(0.0, 100.0) as f32);
                last.1 = Some((pct(process), pct(busy), one_core));
            }
            last.0 = Some(now);
            last.2 = threads;
        }
        Some(_) => {}
        None => {
            last.0 = Some(now);
            last.2 = threads();
        }
    }
    last.1
}

pub(crate) use sampler::frame;
pub(super) use sampler::{drawn, off_present};
pub use bench::toggle_benchmark;

/// Frame times (ms) for the 1% low, 0.1% low, and longest frame. Uses
/// `select_nth_unstable_by` for the mean duration of the slowest fraction.
pub(super) fn frame_lows(times: impl ExactSizeIterator<Item = f32>) -> Option<[f32; 3]> {
    let count = times.len();
    if count < 100 {
        return None;
    }
    let mut samples: Vec<_> = times.collect();
    let one = count.div_ceil(100);
    let tenth = count.div_ceil(1000);
    let descending = |a: &f32, b: &f32| b.total_cmp(a);
    samples.select_nth_unstable_by(one - 1, descending);
    let tail = &mut samples[..one];
    tail.sort_unstable_by(descending);
    Some([
        tail.iter().sum::<f32>() / one as f32,
        tail[..tenth].iter().sum::<f32>() / tenth as f32,
        tail[0],
    ])
}

#[cfg(test)]
#[test]
fn frame_lows_match_the_sorted_tail_across_cutoffs_and_ties() {
    for n in [0usize, 99, 100, 101, 200, 999, 1000, 1001, 3600] {
        let mut times: Vec<_> = (0..n).map(|i| (i * 37 % 53 + 5) as f32).collect();
        let got = frame_lows(times.iter().copied());
        if n < 100 {
            assert_eq!(got, None);
            continue;
        }
        times.sort_by(|a, b| b.total_cmp(a));
        let mean = |k: usize| times[..k].iter().sum::<f32>() / k as f32;
        assert_eq!(got, Some([mean(n.div_ceil(100)), mean(n.div_ceil(1000)), times[0]]));
    }
}

mod sampler {
    use std::collections::VecDeque;
    use std::sync::{Condvar, Mutex, MutexGuard, OnceLock};
    use std::time::{Duration, Instant};

    use super::super::{Band, CornerOutput, Panel, Place as OverlayPlace, Prepared, Row, Span, Tone, mark_shown, prepare_corner};
    use crate::hostmem::{Place, Pool};
    use super::{BUSY, COPIED, CPU_PREP_MS, GPU_WAIT_MS, HEAPFEED_MS, Ordering, PRESENTS, Size, THIN_WAIT_MS, TOGGLES, toggles};

    /// The panel's width in characters. The graph has a bar for each three
    /// pixels of it before scaling ([`GRAPH`] frames).
    const COLUMNS: u16 = 30;
    const GRAPH: usize = COLUMNS as usize * 4;
    /// How often the panel is made anew.
    const REFRESH: Duration = Duration::from_millis(250);
    /// The frames the rate and the time are of: the last second's.
    const RATE_OVER_MS: f32 = 1000.0;
    /// The frames the lows and the longest frame are of: the last minute's.
    const LOWS_OVER_MS: f32 = 60_000.0;
    /// The samples of the presents' count the presented rate is over (the
    /// last second's, at [`REFRESH`]).
    const PRESENT_SAMPLES: usize = 5;

    /// What the panel is made from, kept while it shows.
    pub(super) struct Sampler {
        /// The [`TOGGLES`] it was started at: shown again, it starts anew.
        toggles: u32,
        last: Instant,
        /// The last frames' times, milliseconds, oldest first.
        times: VecDeque<f32>,
        /// The times of the last [`LOWS_OVER_MS`] of frames, oldest first,
        /// and their sum.
        minute: VecDeque<f32>,
        minute_ms: f32,
        refreshed: Option<Instant>,
        /// The presents' count at the last refreshes, oldest first.
        presents: VecDeque<(Instant, u64)>,
    }

    impl Sampler {
        fn new(toggles: u32, now: Instant) -> Self {
            Self {
                toggles,
                last: now,
                times: VecDeque::with_capacity(GRAPH + 1),
                minute: VecDeque::new(),
                minute_ms: 0.0,
                refreshed: None,
                presents: VecDeque::with_capacity(PRESENT_SAMPLES + 1),
            }
        }

        pub(super) fn switch_session(&mut self, toggles: u32) {
            self.toggles = toggles;
            // Force refresh on the very next present without discarding samples.
            self.refreshed = Some(self.last.checked_sub(REFRESH).unwrap_or(self.last));
        }

        /// Copies into previously used buffers when the worker has returned them.
        fn copy_from(&mut self, from: &Self) {
            self.toggles = from.toggles;
            self.last = from.last;
            self.minute_ms = from.minute_ms;
            self.refreshed = from.refreshed;
            self.times.clone_from(&from.times);
            self.minute.clone_from(&from.minute);
            self.presents.clone_from(&from.presents);
        }
    }

    static SAMPLER: Mutex<Option<Sampler>> = Mutex::new(None);

    pub(super) fn lock() -> MutexGuard<'static, Option<Sampler>> {
        SAMPLER.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The latest work and last prepared upload for the current show of F9.
    /// Rasterization, memory queries, and D3D12 allocation all run outside
    /// this lock.
    #[derive(Default)]
    struct Work {
        session: u32,
        output: Option<CornerOutput>,
        pending: Option<Sampler>,
        spare: Option<Sampler>,
        drawn: Option<Prepared>,
        changed: bool,
    }

    static WORK: Mutex<Work> = Mutex::new(Work {
        session: 0,
        output: None,
        pending: None,
        spare: None,
        drawn: None,
        changed: false,
    });
    static WAKE: Condvar = Condvar::new();
    static WORKER: OnceLock<bool> = OnceLock::new();

    pub(in crate::overlay) fn off_present() -> bool {
        WORKER.get().copied().unwrap_or(false)
    }

    fn start_worker() -> bool {
        *WORKER.get_or_init(|| {
            match std::thread::Builder::new().name("larp-perf-overlay".into()).spawn(draw_panels) {
                Ok(_) => true,
                Err(error) => {
                    tracing::warn!(%error, "performance overlay: falling back to drawing on present");
                    false
                }
            }
        })
    }

    pub(in crate::overlay) fn drawn(output: CornerOutput) -> Option<Prepared> {
        let mut work = WORK.lock().unwrap_or_else(|e| e.into_inner());
        if Size::of(work.session) == Size::Off {
            return None;
        }
        if work.output == Some(output) {
            return work.drawn.clone();
        }
        work.output = Some(output);
        let previous = work.drawn.take();
        work.changed = true;
        WAKE.notify_one();
        drop(work);
        drop(previous);
        None
    }

    pub(super) fn clear() {
        let previous = {
            let mut work = WORK.lock().unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *work)
        };
        drop(previous);
    }

    fn stage(sampler: &Sampler) {
        let mut work = WORK.lock().unwrap_or_else(|e| e.into_inner());
        let new_session = work.session != sampler.toggles;
        work.session = sampler.toggles;
        let mut figures = work.pending.take().or_else(|| work.spare.take())
            .unwrap_or_else(|| Sampler::new(sampler.toggles, sampler.last));
        figures.copy_from(sampler);
        work.pending = Some(figures);
        work.changed = true;
        WAKE.notify_one();
        drop(work);
        if new_session {
            mark_shown(OverlayPlace::Corner);
        }
    }

    fn draw_panels() {
        let mut panel = None;
        loop {
            let (session, output, figures) = {
                let work = WORK.lock().unwrap_or_else(|e| e.into_inner());
                let mut work = WAKE.wait_while(work, |work| !work.changed).unwrap_or_else(|e| e.into_inner());
                work.changed = false;
                (work.session, work.output, work.pending.take())
            };
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if let Some(figures) = &figures {
                    panel = Some((session, figures.panel()));
                }
                let (made_for, panel) = panel.as_ref()?;
                if *made_for != session {
                    return None;
                }
                prepare_corner(panel, output?)
            }));
            let ready = result.unwrap_or_else(|_| {
                tracing::warn!("performance overlay: drawing panicked");
                None
            });
            let previous = {
                let mut work = WORK.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(figures) = figures
                    && work.spare.is_none()
                {
                    work.spare = Some(figures);
                }
                match ready {
                    Some(ready) if work.session == session && work.output == output => work.drawn.replace(ready),
                    other => other,
                }
            };
            drop(previous);
        }
    }

    /// One of the title's frames reached the host's present (on either
    /// path). Also feeds the built-in F11 30-second benchmark when active.
    pub(crate) fn frame(prep_us: u64, thin_wait_us: u64) {
        let now = Instant::now();
        super::bench::on_frame(now, prep_us, thin_wait_us);
        if Size::of(toggles()) == Size::Off {
            return;
        }
        let mut held = lock();
        let t = TOGGLES.load(Ordering::Acquire);
        if Size::of(t) == Size::Off {
            return;
        }
        if held.as_ref().is_none_or(|s| s.toggles != t) {
            *held = Some(Sampler::new(t, now));
        }
        let s = held.as_mut().expect("made above");
        if s.refreshed.is_some() {
            let ms = now.duration_since(s.last).as_secs_f32() * 1000.0;
            s.times.push_back(ms);
            if s.times.len() > GRAPH {
                s.times.pop_front();
            }
            s.minute.push_back(ms);
            s.minute_ms += ms;
            while s.minute.len() > 1 && s.minute_ms - s.minute[0] >= LOWS_OVER_MS {
                s.minute_ms -= s.minute.pop_front().unwrap_or(0.0);
            }
        }
        s.last = now;
        if s.refreshed.is_some_and(|at| now.duration_since(at) < REFRESH) {
            return;
        }
        s.refreshed = Some(now);
        s.presents.push_back((now, PRESENTS.load(Ordering::Relaxed)));
        if s.presents.len() > PRESENT_SAMPLES {
            s.presents.pop_front();
        }
        if start_worker() {
            stage(s);
        } else {
            super::super::show_in_corner(s.panel());
        }
    }

    fn span(column: u16, text: impl Into<String>, tone: Tone) -> Span {
        Span {
            column,
            text: text.into(),
            tone,
        }
    }

    /// A span that ends at the panel's right edge.
    fn right(text: impl Into<String>, tone: Tone) -> Span {
        let text = text.into();
        span(COLUMNS.saturating_sub(text.chars().count() as u16), text, tone)
    }

    /// A row of a label at the left and its value at the right.
    fn line(label: &str, value: impl Into<String>, tone: Tone) -> Row {
        Row {
            band: Band::Plain,
            spans: vec![span(0, label, Tone::Dim), right(value, tone)],
        }
    }

    /// A thin line across the panel between its groups (frame times,
    /// upscaling and streaming, the processors and the card, memory,
    /// pipelines).
    fn rule() -> Row {
        Row { band: Band::Rule, spans: Vec::new() }
    }

    /// The share of `times` (the last frames, in ms) within 8% of their
    /// median, and at least 1 ms either side: how evenly the frames come,
    /// whatever the rate. `None` under 30 frames.
    fn evenness(times: &[f32]) -> Option<f32> {
        let mut sorted: Vec<f32> = times.iter().copied().filter(|t| t.is_finite() && *t > 0.0).collect();
        if sorted.len() < 30 {
            return None;
        }
        sorted.sort_unstable_by(f32::total_cmp);
        let median = sorted[sorted.len() / 2];
        let near = (median * 0.08).max(1.0);
        let even = sorted.iter().filter(|t| (**t - median).abs() <= near).count();
        Some(100.0 * even as f32 / sorted.len() as f32)
    }

    /// The pacing row of [`evenness`]: green from 90%, amber below 75%.
    fn evenness_row(even: Option<f32>) -> Option<(&'static str, String, Tone)> {
        let even = even?;
        let tone = if even >= 90.0 {
            Tone::Rgb(super::super::ok_rgb())
        } else if even < 75.0 {
            Tone::Rgb(AMBER_RGB)
        } else {
            Tone::Value
        };
        Some(("pacing", format!("{even:.0}% even"), tone))
    }

    /// The upscaler answering (`crate::dlss::upscaler`) and the frame
    /// generator running, if one is.
    fn upscale_row(upscaler: u32, generator: Option<&str>) -> (&'static str, String, Tone) {
        let name = match upscaler {
            crate::dlss::DLSS => "DLSS",
            crate::dlss::FSR => "FSR",
            _ => "native",
        };
        match generator {
            Some(g) => ("upscale", format!("{name} + {g} FG"), Tone::Value),
            None => ("upscale", name.to_owned(), if upscaler == crate::dlss::OWN { Tone::Dim } else { Tone::Value }),
        }
    }

    /// The RAM row's value: the private memory in physical memory and the
    /// process's commit charge (what a 16 GB PC runs out of first).
    fn ram_value(resident: u64, commit: u64) -> String {
        format!("{:.1} GB  commit {:.1}", gb(resident), gb(commit))
    }

    /// A frame time as the rate it makes and itself, in the columns every
    /// such row shares: "<rate> fps  <time> ms", the time with a decimal
    /// under 100 ms.
    fn rate_and_time(ms: f32) -> String {
        let time = if ms < 99.95 { format!("{ms:.1}") } else { format!("{ms:.0}") };
        format!("{:>3.0} fps {time:>6} ms", 1000.0 / ms.max(0.001))
    }

    fn gb(bytes: u64) -> f64 {
        bytes as f64 / f64::from(1u32 << 30)
    }

    fn vram_rows(used: u64, target: Option<u64>, budget: u64) -> [Row; 2] {
        let tone = if used > budget { Tone::Fixed } else { Tone::Value };
        let used = gb(used);
        let usage = match target.map(gb) {
            Some(target) => {
                // Keep both figures within four columns, even on cards over 99 GB.
                let precision = usize::from(used.max(target) < 99.95);
                format!("used {used:.precision$}  target {target:.precision$} GB")
            }
            None => format!("used {used:.1} GB"),
        };
        [line("VRAM", usage, tone), line("DXGI budget", format!("{:.1} GB", gb(budget)), Tone::Value)]
    }

    /// A size as the pools' rows give it: GB with a decimal from 1 GB on,
    /// else MB.
    fn size(bytes: u64) -> String {
        if bytes >= 1 << 30 { format!("{:.1} GB", gb(bytes)) } else { format!("{} MB", bytes >> 20) }
    }

    /// A pool's colour, harmonized with the DAIRI launcher theme palette.
    fn colour(pool: Pool) -> [u8; 3] {
        match pool {
            Pool::Streamed => [0xe1, 0x1d, 0x48],   // Crimson Carbon accent
            Pool::Textures => [0xfb, 0xbf, 0x24],   // Warm amber
            Pool::Copies => [0x4a, 0xde, 0x80],     // Ready green
            Pool::FedHeap => [0x38, 0xbd, 0xf8],    // Crisp sky
            Pool::Geometry => [0xc0, 0x84, 0xfc],   // Soft violet
            Pool::RayTracing => [0xf8, 0x71, 0x71], // Coral red
            Pool::Bind => [0x2d, 0xd4, 0xbf],       // Teal
            Pool::FrameGen => [0xf4, 0x72, 0xb6],   // Rose
            Pool::Sharpen => [0x86, 0xef, 0xac],    // Mint
            Pool::RayReconstruction => [0x81, 0x8c, 0xf8], // Periwinkle
            Pool::Upload => [0xa3, 0xe6, 0x35],     // Lime
            Pool::ReadBack => [0xd6, 0xb2, 0x8a],   // Sand
            Pool::Diagnostics => [0xa8, 0x9f, 0x96],// Warm stone
            Pool::AliasPool => [0xfd, 0xe0, 0x47],  // Bright gold
        }
    }

    /// A pool with less than this on the card has no row of its own.
    const ROW_LEAST: u64 = 64 << 20;

    /// The card's memory by the layer's pools, under the `VRAM` row: a bar
    /// of the pools and the free space of the layer's heaps stacked,
    /// largest first, and the memory no pool names after them, on a scale
    /// whose whole width is the larger of `budget` and `used` (or of what
    /// the pools hold), with a mark at the budget; then, largest first, a
    /// row for each of these of [`ROW_LEAST`] or more, its name in its
    /// colour and its size, with a bar of its share of the same scale
    /// under it; the smaller ones, whatever they are, in one row.
    fn memory(rows: &mut Vec<Row>, budget: u64, used: u64) {
        let free = super::super::free_rgb();
        let other = super::super::other_rgb();
        let unnamed_c = super::super::unnamed_rgb();
        let a = crate::hostmem::now();
        let mut parts: Vec<(&str, u64, [u8; 3])> =
            a.largest(Place::Card).into_iter().map(|(p, bytes)| (p.name(), bytes, colour(p))).collect();
        if a.free[Place::Card as usize] > 0 {
            parts.push(("heaps' free space", a.free[Place::Card as usize], free));
        }
        parts.sort_by_key(|&(_, bytes, _)| std::cmp::Reverse(bytes));
        let named = a.total(Place::Card);
        let unnamed = used.saturating_sub(named);
        let scale = budget.max(used).max(named).max(1);
        let share = |bytes: u64| (u128::from(bytes) * u128::from(u16::MAX) / u128::from(scale)) as u16;
        let meter = |parts: Vec<(u16, [u8; 3])>, mark: Option<u16>, thick: u8| Row {
            band: Band::Meter { parts, mark, thick },
            spans: Vec::new(),
        };
        let stacked = parts.iter().map(|&(_, bytes, c)| (share(bytes), c)).chain([(share(unnamed), unnamed_c)]).collect();
        rows.push(meter(stacked, Some(share(budget)), 4));
        if unnamed > 0 {
            let at = parts.iter().position(|p| p.1 < unnamed).unwrap_or(parts.len());
            parts.insert(at, ("named by no pool", unnamed, unnamed_c));
        }
        let small: u64 = parts.iter().filter(|p| p.1 < ROW_LEAST).map(|p| p.1).sum();
        parts.retain(|p| p.1 >= ROW_LEAST);
        if small > 0 {
            parts.push(("the smaller ones", small, other));
        }
        for (name, bytes, c) in parts {
            // The remainder's name in the panel's dim tone: its colour is
            // dimmer, as its bar's place is.
            let tone = if c == unnamed_c { Tone::Dim } else { Tone::Rgb(c) };
            let spans = vec![span(0, name, tone), right(size(bytes), Tone::Text)];
            rows.push(Row { band: Band::Plain, spans });
            rows.push(meter(vec![(share(bytes), c)], None, 2));
        }
    }

    impl Sampler {
        fn panel(&self) -> Panel {
            // The title's frames: the last second's rate, large, and its
            // frame time; after the rate, in brackets, what the swap chain
            // was given while frame generation runs.
            let each = crate::dlssfg::generated_each();
            let xess = crate::xefg::status().map(|(_, shown_each)| shown_each);
            let shown = match (self.presents.front(), self.presents.back()) {
                (Some(&(t0, c0)), Some(&(t1, c1))) if (each > 0 || xess.is_some()) && t1 > t0 => {
                    let rate = (c1 - c0) as f64 / t1.duration_since(t0).as_secs_f64();
                    Some(match xess {
                        Some(shown_each) => rate * f64::from(shown_each),
                        None => rate,
                    })
                }
                _ => None,
            };
            let (mut n, mut sum) = (0u32, 0.0f32);
            for &ms in self.times.iter().rev() {
                if sum >= RATE_OVER_MS {
                    break;
                }
                (n, sum) = (n + 1, sum + ms);
            }
            let mut head = Vec::new();
            if n > 0 {
                let rate = format!("{:.0}", n as f32 * 1000.0 / sum);
                let mut after = rate.chars().count() as u16 * 2 + 1;
                head.push(span(0, rate, Tone::Heading));
                if let Some(shown) = shown {
                    let shown = format!("({shown:.0})");
                    let width = shown.chars().count() as u16;
                    head.push(span(after, shown, Tone::Rgb(super::super::ok_rgb())));
                    after += width + 1;
                }
                head.push(span(after, "fps", Tone::Dim));
                head.push(right(format!("{:.1} ms", sum / n as f32), Tone::Value));
            } else {
                head.push(span(0, "-", Tone::Dim));
                head.push(span(3, "fps", Tone::Dim));
            }
            let unstick = super::unstick_30fps_snapshot();
            let (title_badge, title_badge_tone) = title_hud_badge(unstick.0);
            let mut rows = vec![
                Row {
                    band: Band::Title,
                    spans: vec![
                        span(0, "DAIRI", Tone::Heading),
                        right(title_badge, title_badge_tone),
                    ],
                },
                Row { band: Band::Head, spans: head },
            ];
            if let Some([rw, rh, ow, oh]) = crate::dlss::dispatch_sizes() {
                rows.push(line("Render", format!("{rw}x{rh} > {ow}x{oh}"), Tone::Value));
            }
            if Size::of(self.toggles) == Size::Simple {
                if let Some([one, tenth, _]) = super::frame_lows(self.minute.iter().copied()) {
                    rows.push(line("1% low", rate_and_time(one), Tone::Value));
                    rows.push(line("0.1% low", rate_and_time(tenth), Tone::Value));
                } else {
                    rows.push(line("1% low", "-", Tone::Dim));
                    rows.push(line("0.1% low", "-", Tone::Dim));
                }
                let cpu_prep = f32::from_bits(CPU_PREP_MS.load(Ordering::Relaxed));
                let gpu_wait = f32::from_bits(GPU_WAIT_MS.load(Ordering::Relaxed));
                if let Some((label, value, tone)) = compact_pacing_row(cpu_prep, gpu_wait) {
                    rows.push(line(label, value, tone));
                }
                if let Some((label, value, tone)) = waits_row(last_waits()) {
                    rows.push(line(label, value, tone));
                }
                rows.extend(limit_rows().into_iter().map(|(label, value, tone)| line(label, value, tone)));
                return Panel { columns: COLUMNS, rows };
            }
            // Live 120-frame frametime sparkline in Crimson Carbon #e11d48
            // with 16.7 ms (60 FPS) and 33.3 ms (30 FPS) horizontal reference guides.
            let recent: Vec<f32> = self.times.iter().copied().collect();
            let (samples, guides, top_ms) = build_frametime_sparkline(&recent);
            rows.push(rule());
            rows.push(line("frametime", format!("16.7 / 33.3 ms (top {top_ms:.0})"), Tone::Dim));
            rows.push(Row {
                band: Band::Sparkline { samples, guides },
                spans: Vec::new(),
            });
            if let Some((label, value, tone)) = evenness_row(evenness(&recent)) {
                rows.push(line(label, value, tone));
            }
            // The last minute's frames: the slowest hundredth and the
            // slowest thousandth of them, each as the mean of those
            // frames' times (at least one frame), and the longest.
            if let Some([one, tenth, longest]) = super::frame_lows(self.minute.iter().copied()) {
                rows.push(line("1% low", rate_and_time(one), Tone::Value));
                rows.push(line("0.1% low", rate_and_time(tenth), Tone::Value));
                rows.push(line("longest", rate_and_time(longest), Tone::Dim));
            } else {
                for label in ["1% low", "0.1% low", "longest"] {
                    rows.push(line(label, "-", Tone::Dim));
                }
            }
            for (label, value, tone) in diagnostic_status_rows(
                self.minute.iter().copied(),
                super::hle_watchdog_snapshot(),
            ) {
                rows.push(line(label, value, tone));
            }
            rows.push(rule());
            {
                let (label, value, tone) = upscale_row(
                    crate::dlss::upscaler(),
                    crate::dlssfg::running().map(crate::dlssfg::Generator::name),
                );
                rows.push(line(label, value, tone));
            }
            for (label, value, tone) in streaming_status_rows(
                crate::cardmem::pressure_level(),
                crate::dlssfg::running() == Some(crate::dlssfg::Generator::Dlss),
                crate::streamline::ui_recomp_active(),
            ) {
                rows.push(line(label, value, tone));
            }
            // The card's last second, from the frame line, plus CPU prep vs GPU wait bottleneck.
            rows.push(rule());
            let [busy, copied, cpu_prep, gpu_wait] = [&BUSY, &COPIED, &CPU_PREP_MS, &GPU_WAIT_MS]
                .map(|v| f32::from_bits(v.load(Ordering::Relaxed)));
            if let Some(pacing) = pacing_rows(cpu_prep, gpu_wait) {
                for (label, value, tone) in pacing {
                    rows.push(line(label, value, tone));
                }
            }
            if let Some((label, value, tone)) = waits_row(last_waits()) {
                rows.push(line(label, value, tone));
            }
            rows.extend(limit_rows().into_iter().map(|(label, value, tone)| line(label, value, tone)));
            if !busy.is_nan() {
                rows.push(line("GPU", format!("{busy:.0}%  {copied:.0} MB/frame"), Tone::Value));
            }
            // The processors: this process's share of all of them, and the
            // whole PC's (near 100% the PC is the limit, not the card).
            if let Some((own, pc, busiest)) = super::cpu_percent() {
                let tone = if pc >= 90.0 { Tone::Fixed } else { Tone::Value };
                rows.push(line("CPU", format!("{own:.0}%  PC {pc:.0}%"), tone));
                if let Some(busiest) = busiest {
                    let tone = if busiest >= 90.0 { Tone::Fixed } else { Tone::Value };
                    rows.push(line("busiest thread", format!("{busiest:.0}%"), tone));
                } else {
                    rows.push(line("busiest thread", "-", Tone::Dim));
                }
            }
            // Memory: the process's private memory in the PC's physical
            // memory (`crate::host::private_resident`); the card's own memory in
            // use, the target the layer aims to stay under
            // (`crate::cardmem`) and the budget, then that memory by the
            // layer's pools ([`memory`]); and the PC's memory shared with
            // the card once it is used.
            rows.push(rule());
            rows.push(line("RAM", ram_value(crate::host::private_resident(), crate::host::private_commit()), Tone::Value));
            if let Some(g) = crate::host::host().and_then(|h| h.video_memory_groups()) {
                let target = crate::cardmem::figures().map(|f| f.target());
                rows.extend(vram_rows(g[0][1], target, g[0][0]));
                memory(&mut rows, g[0][0], g[0][1]);
                if g[1][1] >= 1 << 29 {
                    let tone = if g[1][1] > g[1][0] { Tone::Fixed } else { Tone::Value };
                    rows.push(line("shared", format!("{:.1} / {:.1} GB", gb(g[1][1]), gb(g[1][0])), tone));
                }
            }
            // Reflex 2 Frame Warp metrics (only shown in the expanded panel when enabled).
            if let Some(fw) = crate::framewarp::overlay_stats() {
                for (label, value, tone) in framewarp_rows(fw) {
                    rows.push(line(label, value, tone));
                }
            }
            // Host pipelines made and loaded so far; and, while any is being
            // made, those being made now and those queued behind them (the
            // queue's count holds both).
            let [made, loaded, making, waiting] = crate::pipeline::host_counts();
            rows.push(rule());
            rows.push(line("pipelines", format!("{}", made + loaded), Tone::Value));
            if waiting > 0 {
                rows.push(line("compiling", format!("{making} now, {} queued", waiting.saturating_sub(making)), Tone::Fixed));
            }
            Panel { columns: COLUMNS, rows }
        }
    }

    const CRIMSON_RGB: [u8; 3] = [0xe1, 0x1d, 0x48];
    const AMBER_RGB: [u8; 3] = [0xfb, 0xbf, 0x24];
    const GUIDE_60_RGB: [u8; 3] = [0x33, 0x73, 0x4c];
    const GUIDE_30_RGB: [u8; 3] = [0x82, 0x62, 0x20];
    const SPARKLINE_MIN_TOP_MS: f32 = 40.0;
    const TARGET_60_MS: f32 = 1000.0 / 60.0;
    const TARGET_30_MS: f32 = 1000.0 / 30.0;

    fn title_hud_badge(unstick_active: bool) -> (&'static str, Tone) {
        if unstick_active {
            ("30FPS UNSTICK", Tone::Rgb(CRIMSON_RGB))
        } else {
            ("F9 HUD", Tone::Dim)
        }
    }

    fn diagnostic_status_rows(
        minute_ms: impl IntoIterator<Item = f32>,
        watchdog: (super::HleWatchdogStatus, u32),
    ) -> [(&'static str, String, Tone); 2] {
        let stutters_50ms = minute_ms.into_iter().filter(|&ms| ms > 50.0).count();
        let stutter_tone = if stutters_50ms == 0 {
            Tone::Rgb(super::super::ok_rgb())
        } else if stutters_50ms <= 3 {
            Tone::Rgb(AMBER_RGB)
        } else {
            Tone::Fixed
        };
        let (wd_val, wd_tone) = match watchdog {
            (super::HleWatchdogStatus::Off, 0) => ("OK".to_owned(), Tone::Rgb(super::super::ok_rgb())),
            (super::HleWatchdogStatus::Off, n) => (format!("OK ({n})"), Tone::Rgb(super::super::ok_rgb())),
            (super::HleWatchdogStatus::Armed, 0) => ("ARMED".to_owned(), Tone::Rgb(super::super::ok_rgb())),
            (super::HleWatchdogStatus::Armed, n) => (format!("WARN ({n})"), Tone::Rgb(AMBER_RGB)),
            (super::HleWatchdogStatus::Rescuing, n) => (format!("STALL ({n})"), Tone::Fixed),
        };
        [
            ("Stutters (>50ms)", format!("{stutters_50ms}/min"), stutter_tone),
            ("HLE Watchdog", wd_val, wd_tone),
        ]
    }

    /// The streaming pressure level (0 none; 1 the layer trims; 2 and up the
    /// card pages to system memory and frames stall) and whether DLSS frame
    /// generation recomposes the HUD unsmeared (`kBufferTypeUIColorAndAlpha`).
    fn streaming_status_rows(level: u32, dlss_fg: bool, ui_recomp: bool) -> [(&'static str, String, Tone); 2] {
        let level_tone = match level {
            0 => Tone::Rgb(super::super::ok_rgb()),
            1 => Tone::Rgb(AMBER_RGB),
            _ => Tone::Fixed,
        };
        let level_text = match level {
            0 => "0 OK".to_owned(),
            1 => "1 trim".to_owned(),
            n => format!("{n} paging"),
        };
        let (recomp, recomp_tone) = match (dlss_fg, ui_recomp) {
            (false, _) => ("- (no DLSS-G)".to_owned(), Tone::Dim),
            (true, true) => ("ON".to_owned(), Tone::Rgb(super::super::ok_rgb())),
            (true, false) => ("OFF".to_owned(), Tone::Rgb(AMBER_RGB)),
        };
        [("VRAM level", level_text, level_tone), ("UI recomp", recomp, recomp_tone)]
    }

    fn build_frametime_sparkline(times: &[f32]) -> (Vec<(u8, Tone)>, Vec<(u8, [u8; 3])>, f32) {
        let slice = if times.len() > GRAPH { &times[times.len() - GRAPH..] } else { times };
        let mut sorted: Vec<f32> = slice.to_vec();
        sorted.sort_by(f32::total_cmp);
        let median = sorted.get(sorted.len() / 2).copied().unwrap_or(0.0);
        let longest = slice.iter().copied().fold(0.0f32, f32::max);
        let top = longest.max(SPARKLINE_MIN_TOP_MS);
        let to_u8 = |ms: f32| ((ms / top * 255.0).round().clamp(0.0, 255.0)) as u8;
        let samples = slice
            .iter()
            .map(|&ms| {
                let tone = if ms > 1.5 * median && ms > 20.0 {
                    Tone::Fixed
                } else {
                    Tone::Rgb(CRIMSON_RGB)
                };
                (to_u8(ms), tone)
            })
            .collect();
        let guides = vec![
            (to_u8(TARGET_60_MS), GUIDE_60_RGB),
            (to_u8(TARGET_30_MS), GUIDE_30_RGB),
        ];
        (samples, guides, top)
    }

    fn bottleneck_tag(cpu_prep_ms: f32, gpu_wait_ms: f32) -> (&'static str, Tone) {
        if cpu_prep_ms >= 4.0 && cpu_prep_ms > gpu_wait_ms * 1.25 {
            ("CPU-lim", Tone::Rgb(CRIMSON_RGB))
        } else if gpu_wait_ms >= 4.0 && gpu_wait_ms > cpu_prep_ms * 1.25 {
            ("GPU-lim", Tone::Value)
        } else {
            ("even", Tone::Rgb(super::super::ok_rgb()))
        }
    }

    /// Compact single-line readout for the Simple F9 HUD: CPU submission
    /// prep and the CPU's wait for the GPU (`SUBMISSION_US[1]`), which is
    /// not the GPU's busy time, hence "GWt".
    fn compact_pacing_row(cpu_prep_ms: f32, gpu_wait_ms: f32) -> Option<(&'static str, String, Tone)> {
        if cpu_prep_ms.is_nan() || gpu_wait_ms.is_nan() {
            return None;
        }
        let (_, tone) = bottleneck_tag(cpu_prep_ms, gpu_wait_ms);
        Some(("Prep/GWt", format!("{cpu_prep_ms:.1} / {gpu_wait_ms:.1} ms"), tone))
    }

    /// What limits the title this second (`crate::busy`), and, on a PC whose
    /// processors are saturated, the programs other than the title that take
    /// a worthwhile share of them: their names are shown here and written
    /// nowhere.
    fn limit_rows() -> Vec<(&'static str, String, Tone)> {
        let Some(limit) = crate::busy::live() else { return Vec::new() };
        let (word, others) = crate::busy::panel(limit);
        let tone = match limit {
            crate::busy::Limit::Cpu | crate::busy::Limit::CpuShared | crate::busy::Limit::Vram | crate::busy::Limit::Memory => Tone::Rgb(CRIMSON_RGB),
            crate::busy::Limit::Gpu | crate::busy::Limit::Streaming => Tone::Value,
            crate::busy::Limit::Unclear => Tone::Dim,
        };
        let mut rows = vec![("Limit", word.to_owned(), tone)];
        if !others.is_empty() {
            rows.push(("Others", others.chars().take(20).collect(), Tone::Fixed));
        }
        rows
    }

    /// The last second's per-frame thin-list and heap-feed waits.
    fn last_waits() -> (f32, f32) {
        let [thin, heap] = [&THIN_WAIT_MS, &HEAPFEED_MS].map(|v| f32::from_bits(v.load(Ordering::Relaxed)));
        (thin, heap)
    }

    /// Per-frame ms waited for thin lists to be recorded and for the heap's
    /// feed (`Thin/Heap`), in both F9 HUDs (<= 30 cols); amber from 5 ms,
    /// crimson from 20 ms.
    fn waits_row((thin_ms, heap_ms): (f32, f32)) -> Option<(&'static str, String, Tone)> {
        if thin_ms.is_nan() || heap_ms.is_nan() {
            return None;
        }
        let worst = thin_ms.max(heap_ms);
        let tone = if worst >= 20.0 {
            Tone::Rgb(CRIMSON_RGB)
        } else if worst >= 5.0 {
            Tone::Rgb(AMBER_RGB)
        } else {
            Tone::Value
        };
        Some(("Thin/Heap", format!("{thin_ms:.1} / {heap_ms:.1} ms"), tone))
    }

    /// Detailed CPU prep vs GPU wait bottleneck rows for the Full F9 HUD (<= 30 cols).
    fn pacing_rows(cpu_prep_ms: f32, gpu_wait_ms: f32) -> Option<[(&'static str, String, Tone); 2]> {
        if cpu_prep_ms.is_nan() || gpu_wait_ms.is_nan() {
            return None;
        }
        let (tag, tag_tone) = bottleneck_tag(cpu_prep_ms, gpu_wait_ms);
        let cpu_tone = if tag == "CPU-lim" { Tone::Rgb(CRIMSON_RGB) } else { Tone::Value };
        Some([
            ("CPU prep", format!("{cpu_prep_ms:.1} ms"), cpu_tone),
            ("GPU wait", format!("{gpu_wait_ms:.1} ms  {tag}"), tag_tone),
        ])
    }

    /// Formats 1–2 compact Reflex 2 Frame Warp rows guaranteed to fit in [`COLUMNS`] (30).
    fn framewarp_rows(fw: crate::framewarp::OverlayStats) -> Vec<(&'static str, String, Tone)> {
        let mut out = Vec::with_capacity(2);
        if fw.missing_dll {
            out.push(("frame warp", "no latewarp DLL".into(), Tone::Fixed));
            return out;
        }
        if !fw.trusted {
            out.push(("frame warp", "calibrating".into(), Tone::Dim));
            return out;
        }
        if fw.backend == 0 && fw.warped_frames == 0 {
            out.push(("frame warp", "Reflex 2 ready".into(), Tone::Dim));
            return out;
        }
        out.push(("frame warp", "Reflex 2".into(), Tone::Rgb(super::super::ok_rgb())));
        out.push(("input age", format!("{:.1} ms", fw.age_ms), Tone::Value));
        let gpu_ms = fw.gpu_us as f64 / 1000.0;
        out.push(("warp gpu", format!("{gpu_ms:.2} ms  {:.1} deg", fw.warp_deg), Tone::Value));
        out
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use crate::framewarp::OverlayStats;

        #[test]
        fn vram_rows_distinguish_target_from_dxgi_budget() {
            let rows = vram_rows(10 << 30, Some(8 << 30), 9 << 30);
            assert_eq!(rows[0], line("VRAM", "used 10.0  target 8.0 GB", Tone::Fixed));
            assert_eq!(rows[1], line("DXGI budget", "9.0 GB", Tone::Value));
            let rows = vram_rows(9 << 30, Some(8 << 30), 9 << 30);
            assert_eq!(rows[0].spans[1].tone, Tone::Value);
            let rows = vram_rows(8 << 30, None, 9 << 30);
            assert_eq!(rows[0], line("VRAM", "used 8.0 GB", Tone::Value));
        }

        #[test]
        fn vram_rows_fit_columns() {
            for capacity in [96u64, 128, 192] {
                for row in vram_rows(capacity << 30, Some((capacity - 6) << 30), (capacity - 1) << 30) {
                    let value = &row.spans[1];
                    assert!(row.spans[0].text.len() < value.column as usize);
                    assert_eq!(value.column as usize + value.text.len(), COLUMNS as usize);
                }
            }
        }

        #[test]
        fn framewarp_overlay_rows_fit_columns() {
            let cases = [
                OverlayStats {
                    backend: 0,
                    missing_dll: true,
                    trusted: false,
                    gpu_us: 0,
                    age_ms: 0.0,
                    warp_deg: 0.0,
                    warped_frames: 0,
                },
                OverlayStats {
                    backend: 0,
                    missing_dll: false,
                    trusted: false,
                    gpu_us: 0,
                    age_ms: 0.0,
                    warp_deg: 0.0,
                    warped_frames: 0,
                },
                OverlayStats {
                    backend: 1,
                    missing_dll: false,
                    trusted: true,
                    gpu_us: 120,
                    age_ms: 21.6,
                    warp_deg: 1.4,
                    warped_frames: 100,
                },
            ];
            for stats in cases {
                for (label, value, _) in framewarp_rows(stats) {
                    assert!(
                        label.len() + 1 + value.len() <= COLUMNS as usize,
                        "row too wide: '{label}' + '{value}' > {COLUMNS}"
                    );
                }
            }
        }

        #[test]
        fn thin_heap_row_shows_both_waits_within_columns_and_prep_row_says_gpu_wait() {
            assert!(waits_row((f32::NAN, 1.0)).is_none());
            assert!(waits_row((1.0, f32::NAN)).is_none());
            assert_eq!(waits_row((0.4, 1.2)), Some(("Thin/Heap", "0.4 / 1.2 ms".to_owned(), Tone::Value)));
            assert_eq!(waits_row((32.4, 10.8)).map(|r| r.2), Some(Tone::Rgb(CRIMSON_RGB)));
            assert_eq!(waits_row((2.0, 6.9)).map(|r| r.2), Some(Tone::Rgb(AMBER_RGB)));
            for (thin, heap) in [(0.0f32, 0.0f32), (32.4, 10.8), (869.0, 999.9), (1234.5, 4321.0)] {
                let (label, value, _) = waits_row((thin, heap)).unwrap();
                assert!(label.len() + 1 + value.len() <= COLUMNS as usize, "row too wide: {label} {value}");
            }
            assert_eq!(compact_pacing_row(20.5, 0.0).unwrap().0, "Prep/GWt");
        }

        #[test]
        fn evenness_counts_frames_near_the_median_at_any_rate() {
            assert_eq!(evenness(&[16.7; 29]), None, "too few frames");
            assert_eq!(evenness(&[16.7; 120]), Some(100.0));
            assert_eq!(evenness(&[6.9; 120]), Some(100.0), "high rates keep a 1 ms band");
            // Every fourth frame a hitch: three in four even.
            let hitchy: Vec<f32> = (0..120).map(|i| if i % 4 == 3 { 40.0 } else { 16.7 }).collect();
            assert_eq!(evenness(&hitchy), Some(75.0));
            // Alternating 10 / 30 ms: the median is one of them, half even.
            let judder: Vec<f32> = (0..120).map(|i| if i % 2 == 0 { 10.0 } else { 30.0 }).collect();
            assert_eq!(evenness(&judder), Some(50.0));
            // Not-a-number and zero frames are left out.
            let mut odd = vec![16.7; 40];
            odd.extend([f32::NAN, 0.0, f32::INFINITY]);
            assert_eq!(evenness(&odd), Some(100.0));
            assert_eq!(evenness_row(Some(96.0)).unwrap().2, Tone::Rgb(crate::overlay::ok_rgb()));
            assert_eq!(evenness_row(Some(80.0)).unwrap().2, Tone::Value);
            assert_eq!(evenness_row(Some(50.0)).unwrap().2, Tone::Rgb(AMBER_RGB));
            assert!(evenness_row(None).is_none());
        }

        #[test]
        fn upscale_and_ram_rows_name_what_runs_and_fit_columns() {
            assert_eq!(upscale_row(crate::dlss::OWN, None).1, "native");
            assert_eq!(upscale_row(crate::dlss::DLSS, Some("DLSS")).1, "DLSS + DLSS FG");
            assert_eq!(upscale_row(crate::dlss::FSR, Some("FSR")).1, "FSR + FSR FG");
            for (u, g) in [(crate::dlss::DLSS, Some("DLSS")), (crate::dlss::FSR, None), (crate::dlss::OWN, Some("FSR"))] {
                let (label, value, _) = upscale_row(u, g);
                assert!(label.len() + 1 + value.chars().count() <= usize::from(COLUMNS));
            }
            assert_eq!(ram_value(3 << 30, 10 << 30), "3.0 GB  commit 10.0");
            assert!("RAM".len() + 1 + ram_value(99 << 30, 199 << 30).len() <= usize::from(COLUMNS));
        }

        #[test]
        fn pacing_rows_report_cpu_vs_gpu_bottleneck_and_fit_columns() {
            assert!(compact_pacing_row(f32::NAN, 0.0).is_none());
            assert!(pacing_rows(0.0, f32::NAN).is_none());

            for (cpu, gpu, expected_tag) in [
                (24.4f32, 0.0f32, "CPU-lim"),
                (3.1, 14.5, "GPU-lim"),
                (6.0, 6.2, "even"),
                (120.5, 110.2, "even"),
                (140.0, 0.2, "CPU-lim"),
            ] {
                let (clabel, cval, _) = compact_pacing_row(cpu, gpu).unwrap();
                assert!(clabel.len() + 1 + cval.len() <= COLUMNS as usize, "compact too wide: {clabel} {cval}");
                let rows = pacing_rows(cpu, gpu).unwrap();
                assert!(rows[1].1.ends_with(expected_tag), "expected {expected_tag} in {}", rows[1].1);
                for (label, value, _) in rows {
                    assert!(label.len() + 1 + value.len() <= COLUMNS as usize, "row too wide: {label} {value}");
                }
            }
        }

        #[test]
        fn diagnostic_status_rows_and_unstick_badge_fit_hud_columns() {
            assert_eq!(title_hud_badge(false).0, "F9 HUD");
            assert_eq!(title_hud_badge(true).0, "30FPS UNSTICK");

            for wd in [
                (super::super::HleWatchdogStatus::Off, 0),
                (super::super::HleWatchdogStatus::Armed, 0),
                (super::super::HleWatchdogStatus::Armed, 2),
                (super::super::HleWatchdogStatus::Rescuing, 14),
            ] {
                let rows = diagnostic_status_rows([16.0, 52.0, 12.0, 80.5], wd);
                assert_eq!(rows[0].1, "2/min");
                for (label, value, _) in rows {
                    assert!(
                        label.len() + 1 + value.len() <= COLUMNS as usize,
                        "row too wide: '{label}' + '{value}' > {COLUMNS}"
                    );
                }
            }
        }

        #[test]
        fn streaming_rows_show_vram_level_and_ui_recomposition_within_hud_columns() {
            let rows = streaming_status_rows(0, false, true);
            assert_eq!((rows[0].1.as_str(), rows[1].1.as_str()), ("0 OK", "- (no DLSS-G)"));
            let rows = streaming_status_rows(2, true, true);
            assert_eq!((rows[0].1.as_str(), rows[0].2, rows[1].1.as_str()), ("2 paging", Tone::Fixed, "ON"));
            assert_eq!(streaming_status_rows(1, true, false)[1].1, "OFF");
            for level in [0, 1, 2, 3, 99] {
                for (fg, recomp) in [(false, false), (true, true), (true, false)] {
                    for (label, value, _) in streaming_status_rows(level, fg, recomp) {
                        assert!(label.len() + 1 + value.len() <= COLUMNS as usize, "'{label}' + '{value}'");
                    }
                }
            }
        }

        #[test]
        fn frametime_sparkline_caps_at_120_frames_with_crimson_and_16_7_33_3_guides() {
            let mut times = vec![12.0f32; 90];
            times.extend(std::iter::repeat_n(22.0f32, 59));
            times.push(35.0); // spike at newest frame (> 1.5 * median)
            let (samples, guides, top) = build_frametime_sparkline(&times);
            assert_eq!(samples.len(), 120);
            assert!((top - 40.0).abs() < 0.01);
            assert_eq!(samples[0].1, Tone::Rgb([0xe1, 0x1d, 0x48]));
            assert_eq!(samples[119].1, Tone::Fixed);
            assert_eq!(guides.len(), 2);
            // 16.6667 / 40.0 * 255 ~= 106; 33.3333 / 40.0 * 255 ~= 213.
            assert!((i32::from(guides[0].0) - 106).abs() <= 1);
            assert!((i32::from(guides[1].0) - 213).abs() <= 1);
            // Guide Y order: 33.3 ms guide sits higher (smaller Y) than 16.7 ms guide.
            let y60 = super::super::super::sparkline_y(43, 42, guides[0].0);
            let y30 = super::super::super::sparkline_y(43, 42, guides[1].0);
            assert!(y30 < y60 && y60 < 43);
            // Rasterize end-to-end with Band::Sparkline and verify Crimson Carbon pixels exist.
            let panel = Panel {
                columns: COLUMNS,
                rows: vec![Row {
                    band: Band::Sparkline { samples, guides },
                    spans: Vec::new(),
                }],
            };
            let pic = super::super::super::raster(&panel, super::super::super::Look::corner(1.0));
            assert!(pic.pixels.contains(&[0xe1, 0x1d, 0x48]));
            assert!(pic.pixels.contains(&GUIDE_60_RGB));
            assert!(pic.pixels.contains(&GUIDE_30_RGB));
        }
    }
}

/// Built-in 30-second live benchmark (`F11`): shows a Crimson Carbon top banner
/// while sampling, writes a sanitized JSON summary on completion, and displays
/// a 10-second on-screen summary card before hiding cleanly.
mod bench {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use super::super::{Band, Panel, Row, Span, Tone};

    const BENCH_DURATION_SECS: f64 = 30.0;
    const SUMMARY_DISPLAY: Duration = Duration::from_secs(10);
    const BANNER_REFRESH: Duration = Duration::from_millis(200);
    const CRIMSON_RGB: [u8; 3] = [0xe1, 0x1d, 0x48];
    const BENCH_COLUMNS: u16 = 36;

    static ACTIVE: AtomicBool = AtomicBool::new(false);

    #[derive(Clone, Debug, PartialEq)]
    pub(super) struct BenchSummary {
        pub duration_s: f64,
        pub frames: usize,
        pub avg_fps: f64,
        pub one_percent_low_fps: f64,
        pub point_one_percent_low_fps: f64,
        pub avg_prep_ms: f64,
        pub max_thin_wait_ms: f64,
        pub vram_peak_mb: u64,
        pub gpu_tier: String,
        pub cpu_tier: String,
        pub timestamp_unix: u64,
    }

    impl BenchSummary {
        /// Serializes to clean JSON with zero local user paths.
        pub(super) fn to_json(&self) -> String {
            let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
            format!(
                "{{\n  \"tool\": \"DAIRI\",\n  \"timestamp_unix\": {},\n  \"duration_s\": {:.2},\n  \"frames\": {},\n  \"avg_fps\": {:.2},\n  \"one_percent_low_fps\": {:.2},\n  \"point_one_percent_low_fps\": {:.2},\n  \"avg_prep_ms\": {:.2},\n  \"max_thin_wait_ms\": {:.2},\n  \"vram_peak_mb\": {},\n  \"gpu_tier\": \"{}\",\n  \"cpu_tier\": \"{}\"\n}}\n",
                self.timestamp_unix,
                self.duration_s,
                self.frames,
                self.avg_fps,
                self.one_percent_low_fps,
                self.point_one_percent_low_fps,
                self.avg_prep_ms,
                self.max_thin_wait_ms,
                self.vram_peak_mb,
                esc(&self.gpu_tier),
                esc(&self.cpu_tier),
            )
        }
    }

    fn detect_gpu_tier(budget_bytes: Option<u64>) -> String {
        match budget_bytes.map(|b| b >> 30) {
            Some(gb) if gb >= 13 => "16+ GB".into(),
            Some(gb) if gb >= 9 => "10-12 GB".into(),
            Some(gb) if gb > 0 => "6-8 GB".into(),
            _ => "unknown".into(),
        }
    }

    fn detect_cpu_tier(logical_threads: usize) -> String {
        format!("{logical_threads}T")
    }

    /// Computes exact benchmark percentiles and timing statistics from captured samples.
    pub(super) fn compute_benchmark_summary(
        frame_ms: &[f32],
        prep_ms: &[f32],
        thin_wait_ms: &[f32],
        vram_peak_mb: u64,
        duration_s: f64,
        gpu_tier: &str,
        cpu_tier: &str,
        timestamp_unix: u64,
    ) -> BenchSummary {
        let frames = frame_ms.len();
        let total_ms: f64 = frame_ms.iter().map(|&v| f64::from(v)).sum();
        let effective_s = if duration_s > 0.001 {
            duration_s
        } else {
            (total_ms / 1000.0).max(0.001)
        };
        let avg_fps = if frames > 0 { frames as f64 / effective_s } else { 0.0 };
        let (one_low_ms, tenth_low_ms) = if let Some([one, tenth, _]) = super::frame_lows(frame_ms.iter().copied()) {
            (f64::from(one), f64::from(tenth))
        } else if frames > 0 {
            let mut sorted = frame_ms.to_vec();
            sorted.sort_by(|a, b| b.total_cmp(a));
            let k1 = frames.div_ceil(100).max(1);
            let k01 = frames.div_ceil(1000).max(1);
            let m1 = sorted[..k1].iter().map(|&v| f64::from(v)).sum::<f64>() / k1 as f64;
            let m01 = sorted[..k01].iter().map(|&v| f64::from(v)).sum::<f64>() / k01 as f64;
            (m1, m01)
        } else {
            (0.0, 0.0)
        };
        let to_fps = |ms: f64| if ms > 0.001 { 1000.0 / ms } else { 0.0 };
        let avg_prep_ms = if !prep_ms.is_empty() {
            prep_ms.iter().map(|&v| f64::from(v)).sum::<f64>() / prep_ms.len() as f64
        } else {
            0.0
        };
        let max_thin_wait_ms = thin_wait_ms
            .iter()
            .copied()
            .fold(0.0f32, f32::max) as f64;
        BenchSummary {
            duration_s: effective_s,
            frames,
            avg_fps,
            one_percent_low_fps: to_fps(one_low_ms),
            point_one_percent_low_fps: to_fps(tenth_low_ms),
            avg_prep_ms,
            max_thin_wait_ms,
            vram_peak_mb,
            gpu_tier: gpu_tier.to_owned(),
            cpu_tier: cpu_tier.to_owned(),
            timestamp_unix,
        }
    }

    /// Resolves benchmark log output directory: beside `dairi-portable.txt` in portable
    /// mode, otherwise `%LOCALAPPDATA%\larp\logs`.
    pub(super) fn bench_log_dir(exe_dir: Option<&Path>, local_app_data: Option<&Path>) -> Option<PathBuf> {
        if let Some(dir) = exe_dir
            && dir.join("dairi-portable.txt").is_file()
        {
            return Some(dir.join("logs"));
        }
        local_app_data.map(|p| p.join("larp").join("logs"))
    }

    fn save_summary_json(summary: &BenchSummary) -> String {
        let filename = format!("dairi-bench-{}.json", summary.timestamp_unix);
        let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(Path::to_path_buf));
        let local_app = std::env::var_os("LOCALAPPDATA").map(PathBuf::from);
        let Some(dir) = bench_log_dir(exe_dir.as_deref(), local_app.as_deref()) else {
            return filename;
        };
        if std::fs::create_dir_all(&dir).is_ok() {
            let path = dir.join(&filename);
            if let Err(err) = std::fs::write(&path, summary.to_json()) {
                tracing::warn!(%err, file = %filename, "benchmark: failed to write summary JSON");
            }
        }
        filename
    }

    fn span(column: u16, text: impl Into<String>, tone: Tone) -> Span {
        Span { column, text: text.into(), tone }
    }

    fn right(columns: u16, text: impl Into<String>, tone: Tone) -> Span {
        let text = text.into();
        span(columns.saturating_sub(text.chars().count() as u16), text, tone)
    }

    fn row_kv(label: &str, value: impl Into<String>, tone: Tone) -> Row {
        Row {
            band: Band::Plain,
            spans: vec![span(0, label, Tone::Dim), right(BENCH_COLUMNS, value, tone)],
        }
    }

    pub(super) fn running_panel(elapsed_s: f64, live_fps: f64) -> Panel {
        let banner = format!("BENCHMARK {:.1}s / {:.0}s", elapsed_s.min(BENCH_DURATION_SECS), BENCH_DURATION_SECS);
        let fps_text = if live_fps > 0.1 { format!("{live_fps:.0} fps") } else { "sampling".into() };
        Panel {
            columns: BENCH_COLUMNS,
            rows: vec![
                Row {
                    band: Band::Title,
                    spans: vec![
                        span(0, "DAIRI", Tone::Heading),
                        right(BENCH_COLUMNS, "F11 STOP", Tone::Rgb(CRIMSON_RGB)),
                    ],
                },
                Row {
                    band: Band::Plain,
                    spans: vec![
                        span(0, banner, Tone::Rgb(CRIMSON_RGB)),
                        right(BENCH_COLUMNS, fps_text, Tone::Value),
                    ],
                },
            ],
        }
    }

    pub(super) fn summary_panel(summary: &BenchSummary, file_name: &str) -> Panel {
        let short_file = if file_name.chars().count() > 26 {
            let tail: String = file_name.chars().rev().take(23).collect::<Vec<_>>().into_iter().rev().collect();
            format!("...{tail}")
        } else {
            file_name.to_owned()
        };
        Panel {
            columns: BENCH_COLUMNS,
            rows: vec![
                Row {
                    band: Band::Title,
                    spans: vec![
                        span(0, "DAIRI BENCHMARK", Tone::Heading),
                        right(BENCH_COLUMNS, format!("{:.1}s DONE", summary.duration_s), Tone::Rgb(super::super::ok_rgb())),
                    ],
                },
                row_kv("Avg FPS", format!("{:.1} fps ({} f)", summary.avg_fps, summary.frames), Tone::Value),
                row_kv("1% / 0.1% Low", format!("{:.1} / {:.1} fps", summary.one_percent_low_fps, summary.point_one_percent_low_fps), Tone::Rgb(CRIMSON_RGB)),
                row_kv("Prep / Max thin", format!("{:.1} / {:.1} ms", summary.avg_prep_ms, summary.max_thin_wait_ms), Tone::Value),
                row_kv("VRAM Peak", format!("{} MB", summary.vram_peak_mb), Tone::Value),
                row_kv("HW Tier", format!("{} / {}", summary.gpu_tier, summary.cpu_tier), Tone::Dim),
                row_kv("Saved", short_file, Tone::Dim),
            ],
        }
    }

    enum State {
        Idle,
        Running {
            started: Instant,
            last_frame: Instant,
            last_banner: Instant,
            frame_ms: Vec<f32>,
            prep_ms: Vec<f32>,
            thin_wait_ms: Vec<f32>,
            vram_peak_mb: u64,
        },
        Summary {
            until: Instant,
        },
    }

    static BENCH: Mutex<State> = Mutex::new(State::Idle);

    fn finalize_and_show(
        started: Instant,
        now: Instant,
        frame_ms: &[f32],
        prep_ms: &[f32],
        thin_wait_ms: &[f32],
        vram_peak_mb: u64,
    ) -> State {
        let duration_s = now.duration_since(started).as_secs_f64();
        let budget = crate::host::host().and_then(|h| h.video_memory_groups()).map(|g| g[0][0]);
        let gpu_tier = detect_gpu_tier(budget);
        let threads = std::thread::available_parallelism().map(std::num::NonZeroUsize::get).unwrap_or(1);
        let cpu_tier = detect_cpu_tier(threads);
        let ts = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let summary = compute_benchmark_summary(
            frame_ms,
            prep_ms,
            thin_wait_ms,
            vram_peak_mb,
            duration_s,
            &gpu_tier,
            &cpu_tier,
            ts,
        );
        let filename = save_summary_json(&summary);
        tracing::info!(
            duration_s = format_args!("{:.2}", summary.duration_s),
            frames = summary.frames,
            avg_fps = format_args!("{:.1}", summary.avg_fps),
            one_pct_low = format_args!("{:.1}", summary.one_percent_low_fps),
            point_one_pct_low = format_args!("{:.1}", summary.point_one_percent_low_fps),
            avg_prep_ms = format_args!("{:.2}", summary.avg_prep_ms),
            max_thin_wait_ms = format_args!("{:.2}", summary.max_thin_wait_ms),
            vram_peak_mb = summary.vram_peak_mb,
            gpu_tier = %summary.gpu_tier,
            cpu_tier = %summary.cpu_tier,
            file = %filename,
            "benchmark: 30s run completed"
        );
        super::super::show_at_top(summary_panel(&summary, &filename));
        State::Summary { until: now + SUMMARY_DISPLAY }
    }

    /// Starts or stops the built-in 30-second DAIRI benchmark (`F11`).
    pub fn toggle_benchmark() {
        let now = Instant::now();
        let mut guard = BENCH.lock().unwrap_or_else(|e| e.into_inner());
        match std::mem::replace(&mut *guard, State::Idle) {
            State::Running {
                started,
                frame_ms,
                prep_ms,
                thin_wait_ms,
                vram_peak_mb,
                ..
            } => {
                if frame_ms.is_empty() {
                    ACTIVE.store(false, Ordering::Release);
                    super::super::hide_top();
                    *guard = State::Idle;
                } else {
                    *guard = finalize_and_show(started, now, &frame_ms, &prep_ms, &thin_wait_ms, vram_peak_mb);
                    ACTIVE.store(true, Ordering::Release);
                }
            }
            State::Idle | State::Summary { .. } => {
                let vram_mb = crate::host::host()
                    .and_then(|h| h.video_memory_groups())
                    .map_or(0, |g| g[0][1] >> 20);
                super::super::show_at_top(running_panel(0.0, 0.0));
                *guard = State::Running {
                    started: now,
                    last_frame: now,
                    last_banner: now,
                    frame_ms: Vec::with_capacity(4096),
                    prep_ms: Vec::with_capacity(4096),
                    thin_wait_ms: Vec::with_capacity(4096),
                    vram_peak_mb: vram_mb,
                };
                ACTIVE.store(true, Ordering::Release);
                tracing::info!("benchmark: started 30s F11 capture");
            }
        }
    }

    /// Per-present benchmark tick; lock-free 1-atomic fast path when inactive.
    pub(super) fn on_frame(now: Instant, prep_us: u64, thin_wait_us: u64) {
        if !ACTIVE.load(Ordering::Acquire) {
            return;
        }
        let mut guard = BENCH.lock().unwrap_or_else(|e| e.into_inner());
        match &mut *guard {
            State::Idle => {
                ACTIVE.store(false, Ordering::Release);
            }
            State::Summary { until } => {
                if now >= *until {
                    *guard = State::Idle;
                    ACTIVE.store(false, Ordering::Release);
                    super::super::hide_top();
                }
            }
            State::Running {
                started,
                last_frame,
                last_banner,
                frame_ms,
                prep_ms,
                thin_wait_ms,
                vram_peak_mb,
            } => {
                let dt_ms = now.duration_since(*last_frame).as_secs_f32() * 1000.0;
                *last_frame = now;
                if dt_ms > 0.0 {
                    frame_ms.push(dt_ms);
                    prep_ms.push(prep_us as f32 / 1000.0);
                    thin_wait_ms.push(thin_wait_us as f32 / 1000.0);
                }
                let elapsed_s = now.duration_since(*started).as_secs_f64();
                if now.duration_since(*last_banner) >= BANNER_REFRESH {
                    *last_banner = now;
                    if let Some(g) = crate::host::host().and_then(|h| h.video_memory_groups()) {
                        *vram_peak_mb = (*vram_peak_mb).max(g[0][1] >> 20);
                    }
                    let live_fps = if elapsed_s > 0.1 { frame_ms.len() as f64 / elapsed_s } else { 0.0 };
                    super::super::show_at_top(running_panel(elapsed_s, live_fps));
                }
                if elapsed_s >= BENCH_DURATION_SECS {
                    let s_start = *started;
                    let f_copy = std::mem::take(frame_ms);
                    let p_copy = std::mem::take(prep_ms);
                    let t_copy = std::mem::take(thin_wait_ms);
                    let peak = *vram_peak_mb;
                    *guard = finalize_and_show(s_start, now, &f_copy, &p_copy, &t_copy, peak);
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn benchmark_summary_math_and_sanitized_json_export() {
            // 990 frames at 16.0 ms (~62.5 fps) + 9 frames at 40.0 ms + 1 spike at 100.0 ms.
            let mut frames = vec![16.0f32; 990];
            frames.extend(std::iter::repeat_n(40.0f32, 9));
            frames.push(100.0f32);
            let preps = vec![8.5f32; 1000];
            let mut thins = vec![4.0f32; 999];
            thins.push(42.5f32);

            let summary = compute_benchmark_summary(
                &frames,
                &preps,
                &thins,
                9840,
                16.3,
                "16+ GB",
                "16T",
                1_750_000_000,
            );
            assert_eq!(summary.frames, 1000);
            assert!((summary.avg_fps - (1000.0 / 16.3)).abs() < 0.01);
            // Slowest 1% (10 frames) = 9*40 + 1*100 = 460 ms -> mean 46.0 ms -> 21.739 fps.
            assert!((summary.one_percent_low_fps - (1000.0 / 46.0)).abs() < 0.02);
            // Slowest 0.1% (1 frame) = 100.0 ms -> 10.0 fps.
            assert!((summary.point_one_percent_low_fps - 10.0).abs() < 0.01);
            assert!((summary.avg_prep_ms - 8.5).abs() < 0.01);
            assert!((summary.max_thin_wait_ms - 42.5).abs() < 0.01);
            assert_eq!(summary.vram_peak_mb, 9840);

            let json = summary.to_json();
            assert!(json.contains("\"tool\": \"DAIRI\""));
            assert!(json.contains("\"avg_fps\": 61.35"));
            assert!(json.contains("\"one_percent_low_fps\": 21.74"));
            assert!(json.contains("\"point_one_percent_low_fps\": 10.00"));
            assert!(json.contains("\"vram_peak_mb\": 9840"));
            assert!(!json.contains("C:\\Users\\"), "JSON must never embed local user paths");
            assert!(!json.contains("Users/"), "JSON must never embed local user paths");

            // Running & summary panels must fit cleanly inside BENCH_COLUMNS.
            for panel in [running_panel(14.2, 62.4), summary_panel(&summary, "dairi-bench-1750000000.json")] {
                for row in &panel.rows {
                    for s in &row.spans {
                        assert!(
                            s.column as usize + s.text.chars().count() <= panel.columns as usize,
                            "span overflow: {:?}",
                            s
                        );
                    }
                }
            }
        }

        #[test]
        fn benchmark_log_dir_prefers_portable_over_local_appdata() {
            let tmp = std::env::temp_dir().join(format!("dairi-bench-dir-test-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&tmp);
            std::fs::create_dir_all(&tmp).unwrap();
            let appdata = PathBuf::from("X:\\FakeLocalAppData");

            // Without dairi-portable.txt -> falls back to %LOCALAPPDATA%\larp\logs.
            assert_eq!(
                bench_log_dir(Some(&tmp), Some(&appdata)),
                Some(appdata.join("larp").join("logs"))
            );

            // With dairi-portable.txt beside exe -> writes to <exe_dir>/logs.
            std::fs::write(tmp.join("dairi-portable.txt"), "").unwrap();
            assert_eq!(
                bench_log_dir(Some(&tmp), Some(&appdata)),
                Some(tmp.join("logs"))
            );
            let _ = std::fs::remove_dir_all(&tmp);
        }
    }
}
