//! What limits a session, said in one line, and the programs other than the
//! title that take the processors.
//!
//! Both playtesters of v2.0.0 were held back by the CPU on a PC whose
//! processors were 95% busy; in a trace of 73 s the title was 70% of that
//! and other programs (a launcher's browser, a chat client, a vendor's
//! lighting service, a task manager) a tenth. Nothing in the layer's own
//! log said so: its figures named the title's waits, not the PC's.
//!
//! * [`sample`] reads every process's processor time (one call of the system
//!   that the performance panel already makes for its own threads) every ten
//!   seconds, on the memory line's thread, and keeps the busiest programs
//!   but the title for the panel, which shows their names on screen only.
//!   No name goes into the log: the summary holds shares, never names.
//! * [`judge`] reads what the session measured (the waits the meter counts,
//!   the card's emergency passes, the system's commit, the PC's busy share)
//!   and names the limit: the CPU (alone or shared with other programs), the
//!   card, the card's memory, the PC's memory, or streaming.

use std::collections::HashMap;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::Instant;

/// Between two readings of the processes' times.
pub(crate) const EVERY_SECS: u64 = 10;

/// A PC at or above this share of processor time busy has no processor to
/// spare: the title is not the only one waiting for one.
const SATURATED: f32 = 90.0;

/// Other programs this share of the PC's processors or more are worth
/// naming as a cause.
const OTHERS_WORTH: f32 = 10.0;

/// What holds the title back.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Limit {
    /// The title's own threads: the card waits for the title.
    Cpu,
    /// The same, on a PC whose processors other programs take a good part of.
    CpuShared,
    /// The title waits for the card.
    Gpu,
    /// The card's memory ran out and the layer purged it.
    Vram,
    /// The PC's memory (its commit) nearly ran out.
    Memory,
    /// The title waits for streamed data (lists, heaps).
    Streaming,
    /// The figures do not say.
    Unclear,
}

impl Limit {
    /// The word of the session summary (`limit=`).
    pub(crate) fn key(self) -> &'static str {
        match self {
            Limit::Cpu => "cpu",
            Limit::CpuShared => "cpu_shared",
            Limit::Gpu => "gpu",
            Limit::Vram => "vram",
            Limit::Memory => "memory",
            Limit::Streaming => "streaming",
            Limit::Unclear => "unclear",
        }
    }

    /// A short word for the performance panel (at most 12 characters).
    pub(crate) fn short(self) -> &'static str {
        match self {
            Limit::Cpu => "CPU",
            Limit::CpuShared => "CPU+others",
            Limit::Gpu => "GPU",
            Limit::Vram => "VRAM",
            Limit::Memory => "RAM",
            Limit::Streaming => "streaming",
            Limit::Unclear => "unclear",
        }
    }
}

/// What a session measured, for [`judge`]. A figure the layer did not have
/// is NaN (or `u64::MAX` for a count).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Evidence {
    /// The title's frame time, milliseconds, before frame generation.
    pub frame_ms: f64,
    /// Per frame: the CPU's wait for the card, the wait for thin lists and
    /// for the heap's feed.
    pub gpu_wait_ms: f64,
    pub thin_wait_ms: f64,
    pub heapfeed_ms: f64,
    /// The PC's processors busy, percent, and the programs other than the
    /// title's share of all of them, percent.
    pub busy_percent: f32,
    pub others_percent: f32,
    /// Purges of the card's memory in an emergency.
    pub vram_emergencies: u64,
    /// The least commit the PC had free, megabytes.
    pub commit_free_least_mb: u64,
}

/// The least free commit that is a PC in trouble: the title can make no
/// allocation it does not already hold, and the system pages.
const COMMIT_LOW_MB: u64 = 1024;
/// Emergency passes that say the card's memory is a limit and not an accident.
const VRAM_PASSES: u64 = 3;

/// The limit the evidence names. Memory first (a PC out of memory or a card
/// out of memory shows as waits of every other kind), then the card, the
/// streaming waits, and the processors.
pub(crate) fn judge(e: &Evidence) -> Limit {
    if e.commit_free_least_mb < COMMIT_LOW_MB {
        return Limit::Memory;
    }
    if e.vram_emergencies >= VRAM_PASSES {
        return Limit::Vram;
    }
    if !(e.frame_ms.is_finite() && e.frame_ms > 0.0) {
        return Limit::Unclear;
    }
    let share = |ms: f64| if ms.is_finite() { ms / e.frame_ms } else { 0.0 };
    if e.gpu_wait_ms.is_finite() && e.gpu_wait_ms >= 2.0 && share(e.gpu_wait_ms) >= 0.25 {
        return Limit::Gpu;
    }
    let streamed = e.thin_wait_ms.max(0.0) + e.heapfeed_ms.max(0.0);
    if streamed >= 3.0 && share(streamed) >= 0.25 {
        return Limit::Streaming;
    }
    // The card waits for the title (its wait is a tenth of the frame or less).
    if e.gpu_wait_ms.is_finite() && share(e.gpu_wait_ms) < 0.1 {
        return if e.busy_percent >= SATURATED && e.others_percent >= OTHERS_WORTH {
            Limit::CpuShared
        } else {
            Limit::Cpu
        };
    }
    Limit::Unclear
}

/// One program's processor use: its name (without the `.exe`) and its
/// share of all the PC's processors, percent.
pub(crate) type Share = (String, f32);

/// One process's reading.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Proc {
    pub(crate) pid: u32,
    pub(crate) name: String,
    /// Kernel plus user time, 100 ns.
    pub(crate) time: u64,
}

/// The processes of a `SystemProcessInformation` snapshot `buf`, which the
/// system wrote at address `base` (the image names point into it).
pub(crate) fn processes(buf: &[u8], base: usize) -> Vec<Proc> {
    const HEADER: usize = 0x100;
    let mut out = Vec::new();
    let mut at = 0usize;
    while buf.len().saturating_sub(at) >= HEADER {
        let rec = &buf[at..];
        let next = u32::from_le_bytes(rec[..4].try_into().unwrap()) as usize;
        let size = if next == 0 { rec.len() } else { next };
        if size < HEADER || size > rec.len() {
            break;
        }
        let user = u64::from_le_bytes(rec[0x28..0x30].try_into().unwrap());
        let kernel = u64::from_le_bytes(rec[0x30..0x38].try_into().unwrap());
        let name_bytes = u16::from_le_bytes(rec[0x38..0x3a].try_into().unwrap()) as usize;
        let name_ptr = u64::from_le_bytes(rec[0x40..0x48].try_into().unwrap()) as usize;
        let pid = u64::from_le_bytes(rec[0x50..0x58].try_into().unwrap()) as u32;
        let name = name_ptr
            .checked_sub(base)
            .filter(|&o| name_ptr != 0 && o.checked_add(name_bytes).is_some_and(|end| end <= buf.len()))
            .map(|o| {
                let units: Vec<u16> = buf[o..o + (name_bytes & !1)].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                String::from_utf16_lossy(&units)
            })
            .unwrap_or_default();
        out.push(Proc { pid, name: short_name(&name), time: user.saturating_add(kernel) });
        if next == 0 {
            break;
        }
        at += size;
    }
    out
}

/// A program's name for the screen: no folder, no `.exe`, at most 16
/// characters.
fn short_name(name: &str) -> String {
    let file = name.rsplit(['\\', '/']).next().unwrap_or(name);
    let stem = if file.len() > 4 && file[file.len() - 4..].eq_ignore_ascii_case(".exe") { &file[..file.len() - 4] } else { file };
    stem.chars().filter(|c| !c.is_control()).take(16).collect()
}

/// The programs but `me` that used the processors between two readings
/// `wall` (100 ns) apart on a PC of `cpus` logical processors: each program
/// (its processes' times summed by name) as a share of all the processors,
/// the biggest `top` of them, and all of them together. Processes that are
/// new in `now` count from nothing; idle (pid 0) is not a program.
pub(crate) fn others_between(before: &[Proc], now: &[Proc], me: u32, wall: u64, cpus: u32, top: usize) -> (Vec<Share>, f32) {
    if wall == 0 || cpus == 0 {
        return (Vec::new(), 0.0);
    }
    let was: HashMap<u32, u64> = before.iter().map(|p| (p.pid, p.time)).collect();
    let mut by_name: HashMap<String, u64> = HashMap::new();
    let mut all = 0u64;
    for p in now.iter().filter(|p| p.pid != 0 && p.pid != me) {
        let used = p.time.saturating_sub(was.get(&p.pid).copied().unwrap_or(p.time));
        all = all.saturating_add(used);
        if used > 0 && !p.name.is_empty() {
            *by_name.entry(p.name.to_lowercase()).or_default() += used;
        }
    }
    let percent = |t: u64| (t as f64 * 100.0 / (wall as f64 * f64::from(cpus))).clamp(0.0, 100.0) as f32;
    // The names were folded to compare; the first spelling seen is shown.
    let mut spelled: HashMap<String, &str> = HashMap::new();
    for p in now {
        spelled.entry(p.name.to_lowercase()).or_insert(p.name.as_str());
    }
    let mut shares: Vec<Share> = by_name.into_iter().map(|(k, t)| (spelled.get(&k).copied().unwrap_or(&k).to_owned(), percent(t))).collect();
    shares.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    shares.truncate(top);
    (shares, percent(all))
}

/// The last reading, for the panel.
#[derive(Clone, Debug, Default)]
pub(crate) struct Latest {
    pub(crate) busy: f32,
    pub(crate) others: f32,
    pub(crate) top: Vec<Share>,
}

static LATEST: Mutex<Option<Latest>> = Mutex::new(None);

/// The readings of the session: how many, the sums and the greatest of the
/// PC's busy share and of the other programs' share, in tenths of a percent,
/// and how many readings found the PC saturated.
static READINGS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];
static GAMEPLAY_BUSY_PREV: AtomicU64 = AtomicU64::new(0);
static GAMEPLAY_READINGS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

pub(crate) fn latest() -> Option<Latest> {
    LATEST.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Notes a reading: the PC `busy` and the programs `others`, percent.
pub(crate) fn note(busy: f32, others: f32) {
    let tenths = |p: f32| (p.clamp(0.0, 100.0) * 10.0).round() as u64;
    let busy_t = tenths(busy);
    READINGS[0].fetch_add(1, Relaxed);
    READINGS[1].fetch_add(busy_t, Relaxed);
    READINGS[2].fetch_max(busy_t, Relaxed);
    READINGS[3].fetch_add(tenths(others), Relaxed);
    READINGS[4].fetch_max(tenths(others), Relaxed);
    if busy >= SATURATED {
        READINGS[5].fetch_add(1, Relaxed);
    }
    let gp_now = crate::reflex::gameplay_presents();
    if gp_now > GAMEPLAY_BUSY_PREV.swap(gp_now, Relaxed) {
        GAMEPLAY_READINGS[0].fetch_add(1, Relaxed);
        GAMEPLAY_READINGS[1].fetch_add(busy_t, Relaxed);
        if busy >= SATURATED {
            GAMEPLAY_READINGS[2].fetch_add(1, Relaxed);
        }
    }
}

/// The session's reading figures for the summary: how many readings, the
/// PC's busy share (average, greatest), the other programs' share (average,
/// greatest) and the share of readings that found the PC saturated, all in
/// percent (whole numbers).
pub(crate) fn summary() -> [u64; 6] {
    let n = READINGS[0].load(Relaxed);
    let avg = |sum: u64| if n == 0 { 0 } else { (sum as f64 / n as f64 / 10.0).round() as u64 };
    [
        n,
        avg(READINGS[1].load(Relaxed)),
        (READINGS[2].load(Relaxed) as f64 / 10.0).round() as u64,
        avg(READINGS[3].load(Relaxed)),
        (READINGS[4].load(Relaxed) as f64 / 10.0).round() as u64,
        if n == 0 { 0 } else { (READINGS[5].load(Relaxed) as f64 * 100.0 / n as f64).round() as u64 },
    ]
}

/// Gameplay-scoped CPU readings: `[readings, avg_busy_pct, saturated_pct]`.
pub(crate) fn gameplay_summary() -> [u64; 3] {
    let n = GAMEPLAY_READINGS[0].load(Relaxed);
    if n == 0 {
        return [0; 3];
    }
    [
        n,
        (GAMEPLAY_READINGS[1].load(Relaxed) as f64 / n as f64 / 10.0).round() as u64,
        (GAMEPLAY_READINGS[2].load(Relaxed) as f64 * 100.0 / n as f64).round() as u64,
    ]
}

/// The average busy and others shares of the session, percent, for [`judge`].
pub(crate) fn averages() -> (f32, f32) {
    let s = summary();
    if s[0] == 0 { (f32::NAN, 0.0) } else { (s[1] as f32, s[3] as f32) }
}

#[cfg(windows)]
mod read {
    use super::Proc;
    use std::sync::Mutex;

    /// The PC's idle and kernel + user time (100 ns units).
    pub(super) fn system_times() -> Option<(u64, u64)> {
        use windows_sys::Win32::Foundation::FILETIME;
        use windows_sys::Win32::System::Threading::GetSystemTimes;
        let ticks = |f: FILETIME| (u64::from(f.dwHighDateTime) << 32) | u64::from(f.dwLowDateTime);
        let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
        let (mut idle, mut kernel, mut user) = (zero, zero, zero);
        // SAFETY: plain query filling the FILETIMEs given.
        let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } != 0;
        // The PC's kernel time includes its idle time.
        ok.then(|| (ticks(idle), ticks(kernel) + ticks(user)))
    }

    pub(super) fn cpus() -> u32 {
        use windows_sys::Win32::System::SystemInformation::{GetSystemInfo, SYSTEM_INFO};
        // SAFETY: plain data, zero is valid for every field; the call fills it.
        let mut info: SYSTEM_INFO = unsafe { std::mem::zeroed() };
        // SAFETY: the structure given is the one the call fills.
        unsafe { GetSystemInfo(&mut info) };
        info.dwNumberOfProcessors.max(1)
    }

    pub(super) fn me() -> u32 {
        // SAFETY: a plain query.
        unsafe { windows_sys::Win32::System::Threading::GetCurrentProcessId() }
    }

    #[cfg(target_arch = "x86_64")]
    pub(super) fn processes() -> Vec<Proc> {
        use std::ffi::c_void;
        #[link(name = "ntdll", kind = "raw-dylib")]
        unsafe extern "system" {
            fn NtQuerySystemInformation(class: u32, info: *mut c_void, len: u32, ret_len: *mut u32) -> i32;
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
            // SAFETY: querying SystemProcessInformation into a buffer of the length given.
            let status = unsafe { NtQuerySystemInformation(SYSTEM_PROCESS_INFORMATION, buf.as_mut_ptr().cast(), buf.len() as u32, &mut ret_len) };
            if status >= 0 {
                let base = buf.as_ptr() as usize;
                return super::processes(&buf[..(ret_len as usize).min(buf.len())], base);
            }
            if status == STATUS_INFO_LENGTH_MISMATCH {
                let next = (ret_len as usize).max(buf.len() * 2).min(32 * 1024 * 1024);
                buf.resize(next, 0);
            } else {
                break;
            }
        }
        Vec::new()
    }
    #[cfg(not(target_arch = "x86_64"))]
    pub(super) fn processes() -> Vec<Proc> {
        Vec::new()
    }
}

/// What the last reading left: when it was taken, the PC's idle and total
/// time then, and the processes then.
struct Before {
    at: Instant,
    idle: u64,
    total: u64,
    procs: Vec<Proc>,
}

static BEFORE: Mutex<Option<Before>> = Mutex::new(None);

/// Reads the processes and the PC's times; from the second reading on, notes
/// the PC's busy share and the programs' and keeps them for the panel.
#[cfg(windows)]
pub(crate) fn sample() {
    let Some((idle, total)) = read::system_times() else { return };
    let procs = read::processes();
    if procs.is_empty() {
        return;
    }
    let now = Instant::now();
    let mut before = BEFORE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(b) = before.as_ref() {
        let wall = u64::try_from(now.duration_since(b.at).as_nanos() / 100).unwrap_or(u64::MAX);
        let span = total.saturating_sub(b.total);
        if span > 0 {
            let busy = (span.saturating_sub(idle.saturating_sub(b.idle)) as f64 * 100.0 / span as f64).clamp(0.0, 100.0) as f32;
            let (top, others) = others_between(&b.procs, &procs, read::me(), wall, read::cpus(), 3);
            note(busy, others);
            *LATEST.lock().unwrap_or_else(|e| e.into_inner()) = Some(Latest { busy, others, top });
        }
    }
    *before = Some(Before { at: now, idle, total, procs });
}

#[cfg(not(windows))]
pub(crate) fn sample() {}

/// The limit of the session so far, for the summary line, from the meter's
/// per-frame sums `[prep, thin wait, heap feed, gpu wait, draws]` and the
/// session's frame rate.
pub(crate) fn session_limit(fps_avg: f64, per_frame: [f64; 5]) -> Limit {
    let (busy, others) = averages();
    judge(&Evidence {
        frame_ms: if fps_avg > 0.0 { 1000.0 / fps_avg } else { f64::NAN },
        gpu_wait_ms: per_frame[3],
        thin_wait_ms: per_frame[1],
        heapfeed_ms: per_frame[2],
        busy_percent: busy,
        others_percent: others,
        vram_emergencies: crate::cardmem::passes()[0],
        commit_free_least_mb: crate::memline::commit_free_least() >> 20,
    })
}

/// The limit of the last second (a [`Limit`] as its position), for the panel.
static LIVE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(u8::MAX);

const ALL: [Limit; 7] = [Limit::Cpu, Limit::CpuShared, Limit::Gpu, Limit::Vram, Limit::Memory, Limit::Streaming, Limit::Unclear];

/// The meter's second: `frame_ms` is the frame time of that second, the rest
/// per frame. The limit is judged with the PC's last reading.
pub(crate) fn live_second(frame_ms: f64, gpu_wait_ms: f64, thin_wait_ms: f64, heapfeed_ms: f64) {
    let last = latest().unwrap_or_default();
    let limit = judge(&Evidence {
        frame_ms,
        gpu_wait_ms,
        thin_wait_ms,
        heapfeed_ms,
        busy_percent: if latest().is_some() { last.busy } else { f32::NAN },
        others_percent: last.others,
        vram_emergencies: crate::cardmem::passes()[0],
        commit_free_least_mb: crate::memline::commit_free_least() >> 20,
    });
    LIVE.store(ALL.iter().position(|l| *l == limit).map_or(u8::MAX, |i| i as u8), Relaxed);
}

/// The limit of the last second, if there was one.
pub(crate) fn live() -> Option<Limit> {
    ALL.get(usize::from(LIVE.load(Relaxed))).copied()
}

/// The panel's rows' values: the live limit's word, and the programs'
/// shares as text. The second is empty unless the PC is saturated and other
/// programs take a worthwhile share.
pub(crate) fn panel(limit: Limit) -> (&'static str, String) {
    let others = latest()
        .filter(|l| l.busy >= SATURATED && l.others >= OTHERS_WORTH)
        .map(|l| l.top.iter().map(|(n, p)| format!("{n} {p:.0}")).collect::<Vec<_>>().join(" "))
        .unwrap_or_default();
    (limit.short(), others)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn evidence() -> Evidence {
        Evidence {
            frame_ms: 50.0,
            gpu_wait_ms: 0.2,
            thin_wait_ms: 0.5,
            heapfeed_ms: 0.5,
            busy_percent: 60.0,
            others_percent: 2.0,
            vram_emergencies: 0,
            commit_free_least_mb: 8000,
        }
    }

    #[test]
    fn a_title_the_card_waits_for_is_cpu_limited() {
        assert_eq!(judge(&evidence()), Limit::Cpu);
    }

    #[test]
    fn a_saturated_pc_with_other_programs_is_cpu_shared() {
        let e = Evidence { busy_percent: 96.0, others_percent: 25.0, ..evidence() };
        assert_eq!(judge(&e), Limit::CpuShared);
        // A saturated PC that the title alone saturates is still the title's.
        let e = Evidence { busy_percent: 96.0, others_percent: 3.0, ..evidence() };
        assert_eq!(judge(&e), Limit::Cpu);
        // Other programs on a PC with room to spare are not the cause.
        let e = Evidence { busy_percent: 55.0, others_percent: 30.0, ..evidence() };
        assert_eq!(judge(&e), Limit::Cpu);
    }

    #[test]
    fn a_title_that_waits_for_the_card_is_gpu_limited() {
        let e = Evidence { gpu_wait_ms: 20.0, ..evidence() };
        assert_eq!(judge(&e), Limit::Gpu);
        // A wait of a quarter of the frame is the edge; below it, or under 2 ms, is not.
        assert_eq!(judge(&Evidence { gpu_wait_ms: 12.5, ..evidence() }), Limit::Gpu);
        assert_ne!(judge(&Evidence { gpu_wait_ms: 12.4, ..evidence() }), Limit::Gpu);
        assert_ne!(judge(&Evidence { frame_ms: 6.0, gpu_wait_ms: 1.9, ..evidence() }), Limit::Gpu);
    }

    #[test]
    fn memory_outranks_every_wait() {
        let e = Evidence { gpu_wait_ms: 30.0, vram_emergencies: 5, commit_free_least_mb: 200, ..evidence() };
        assert_eq!(judge(&e), Limit::Memory);
        let e = Evidence { gpu_wait_ms: 30.0, vram_emergencies: 5, ..evidence() };
        assert_eq!(judge(&e), Limit::Vram);
        // One or two purges are not a limit.
        let e = Evidence { vram_emergencies: 2, ..evidence() };
        assert_eq!(judge(&e), Limit::Cpu);
    }

    #[test]
    fn waits_for_streaming_are_named_when_they_are_a_quarter_of_a_frame() {
        let e = Evidence { thin_wait_ms: 10.0, heapfeed_ms: 4.0, ..evidence() };
        assert_eq!(judge(&e), Limit::Streaming);
        let e = Evidence { thin_wait_ms: 10.0, heapfeed_ms: 1.0, ..evidence() };
        assert_eq!(judge(&e), Limit::Cpu);
    }

    #[test]
    fn missing_figures_say_unclear_and_never_panic() {
        assert_eq!(judge(&Evidence { frame_ms: f64::NAN, ..evidence() }), Limit::Unclear);
        assert_eq!(judge(&Evidence { frame_ms: 0.0, ..evidence() }), Limit::Unclear);
        assert_eq!(judge(&Evidence { gpu_wait_ms: f64::NAN, ..evidence() }), Limit::Unclear);
        let e = Evidence { busy_percent: f32::NAN, others_percent: f32::NAN, ..evidence() };
        assert_eq!(judge(&e), Limit::Cpu);
        // Waits that are between a tenth and a quarter of the frame fit nothing.
        assert_eq!(judge(&Evidence { gpu_wait_ms: 8.0, ..evidence() }), Limit::Unclear);
    }

    #[test]
    fn the_live_limit_is_none_until_a_second_is_judged_and_names_the_last() {
        assert_eq!(ALL.len(), 7);
        live_second(50.0, 0.1, 0.1, 0.1);
        assert!(live().is_some());
        live_second(50.0, 30.0, 0.1, 0.1);
        assert_eq!(live(), Some(Limit::Gpu));
        live_second(f64::NAN, 0.0, 0.0, 0.0);
        assert_eq!(live(), Some(Limit::Unclear));
    }

    #[test]
    fn the_panel_names_programs_only_on_a_saturated_pc_with_a_worthwhile_share() {
        let top = vec![("Chat".to_owned(), 6.4f32), ("Lights".to_owned(), 3.0)];
        *LATEST.lock().unwrap() = Some(Latest { busy: 97.0, others: 11.0, top: top.clone() });
        assert_eq!(panel(Limit::CpuShared), ("CPU+others", "Chat 6 Lights 3".to_owned()));
        *LATEST.lock().unwrap() = Some(Latest { busy: 80.0, others: 11.0, top: top.clone() });
        assert_eq!(panel(Limit::Cpu).1, "");
        *LATEST.lock().unwrap() = Some(Latest { busy: 97.0, others: 4.0, top });
        assert_eq!(panel(Limit::Cpu).1, "");
        *LATEST.lock().unwrap() = None;
        assert_eq!(panel(Limit::Unclear), ("unclear", String::new()));
    }

    #[test]
    fn every_limit_has_a_key_and_a_short_word_that_fits_the_panel() {
        for l in [Limit::Cpu, Limit::CpuShared, Limit::Gpu, Limit::Vram, Limit::Memory, Limit::Streaming, Limit::Unclear] {
            assert!(l.key().chars().all(|c| c.is_ascii_lowercase() || c == '_'));
            assert!(l.short().len() <= 12);
        }
    }

    /// A snapshot of `list`: each (pid, image name, user, kernel), with the
    /// names after the records, as the system lays it out.
    fn snapshot(list: &[(u64, &str, u64, u64)], base: usize) -> Vec<u8> {
        let mut buf = vec![0u8; 0x100 * list.len()];
        let mut names = Vec::new();
        for (i, (pid, name, user, kernel)) in list.iter().enumerate() {
            let units: Vec<u8> = name.encode_utf16().flat_map(u16::to_le_bytes).collect();
            let at = 0x100 * list.len() + names.len();
            names.extend_from_slice(&units);
            let rec = &mut buf[0x100 * i..0x100 * (i + 1)];
            let next = if i + 1 == list.len() { 0 } else { 0x100u32 };
            rec[..4].copy_from_slice(&next.to_le_bytes());
            rec[0x28..0x30].copy_from_slice(&user.to_le_bytes());
            rec[0x30..0x38].copy_from_slice(&kernel.to_le_bytes());
            rec[0x38..0x3a].copy_from_slice(&(units.len() as u16).to_le_bytes());
            let ptr = if name.is_empty() { 0 } else { (base + at) as u64 };
            rec[0x40..0x48].copy_from_slice(&ptr.to_le_bytes());
            rec[0x50..0x58].copy_from_slice(&pid.to_le_bytes());
        }
        buf.extend_from_slice(&names);
        buf
    }

    #[test]
    fn processes_are_read_with_their_names_and_times() {
        let buf = snapshot(&[(0, "", 0, 900), (4, "System", 1, 2), (77, "Discord.exe", 30, 12)], 0x7000_0000);
        let list = processes(&buf, 0x7000_0000);
        assert_eq!(
            list,
            [
                Proc { pid: 0, name: String::new(), time: 900 },
                Proc { pid: 4, name: "System".into(), time: 3 },
                Proc { pid: 77, name: "Discord".into(), time: 42 },
            ]
        );
    }

    #[test]
    fn a_hostile_snapshot_gives_no_name_and_no_panic() {
        let mut buf = snapshot(&[(9, "Razer.exe", 5, 5)], 0x1000);
        // A name pointer outside the buffer, and one whose length runs past it.
        let mut outside = buf.clone();
        outside[0x40..0x48].copy_from_slice(&0xdead_0000_0000u64.to_le_bytes());
        assert_eq!(processes(&outside, 0x1000)[0].name, "");
        buf[0x38..0x3a].copy_from_slice(&0xffffu16.to_le_bytes());
        assert_eq!(processes(&buf, 0x1000)[0].name, "");
        // A pointer below the base, a next offset past the end, a short buffer.
        let mut below = snapshot(&[(9, "A.exe", 1, 1)], 0x1000);
        assert_eq!(processes(&below, 0x2000)[0].name, "");
        below[..4].copy_from_slice(&0x9000u32.to_le_bytes());
        assert!(processes(&below, 0x1000).is_empty());
        assert!(processes(&[0u8; 40], 0).is_empty());
        assert!(processes(&[], 0).is_empty());
    }

    #[test]
    fn names_lose_their_folder_extension_control_characters_and_length() {
        assert_eq!(short_name("C:\\Program Files\\Chat\\Chat.EXE"), "Chat");
        assert_eq!(short_name("a\u{7}b.exe"), "ab");
        assert_eq!(short_name("averyveryverylongprogramname.exe"), "averyveryverylon");
        assert_eq!(short_name(".exe"), ".exe");
        assert_eq!(short_name(""), "");
    }

    #[test]
    fn programs_are_summed_by_name_and_the_title_and_idle_are_left_out() {
        let p = |pid: u32, name: &str, time: u64| Proc { pid, name: name.into(), time };
        let before = [p(0, "", 0), p(10, "Title", 0), p(20, "Chat", 0), p(21, "chat", 0), p(30, "Lights", 0)];
        // 10 s of wall time on 4 processors: 40 s of processor time is 100%.
        let wall = 10 * 10_000_000;
        let s = 10_000_000u64;
        let now = [p(0, "", 38 * s), p(10, "Title", 20 * s), p(20, "Chat", 2 * s), p(21, "chat", 2 * s), p(30, "Lights", s), p(40, "Fresh", 7 * s)];
        let (top, all) = others_between(&before, &now, 10, wall, 4, 2);
        // Chat: 4 s of 40 = 10%; Lights 2.5%; Fresh is new, so counts from nothing; the title and idle are not programs.
        assert_eq!(top.len(), 2);
        assert_eq!(top[0].0, "Chat");
        assert!((top[0].1 - 10.0).abs() < 0.01);
        assert_eq!(top[1].0, "Lights");
        assert!((all - 12.5).abs() < 0.01, "{all}");
    }

    #[test]
    fn a_zero_span_or_no_processors_give_nothing() {
        let p = Proc { pid: 5, name: "X".into(), time: 9 };
        assert_eq!(others_between(&[], &[p.clone()], 1, 0, 8, 3), (Vec::new(), 0.0));
        assert_eq!(others_between(&[], &[p], 1, 100, 0, 3), (Vec::new(), 0.0));
    }

    #[test]
    fn the_summary_averages_and_counts_saturated_readings() {
        for r in &READINGS {
            r.store(0, Relaxed);
        }
        assert_eq!(summary(), [0; 6]);
        note(100.0, 20.0);
        note(50.0, 0.0);
        assert_eq!(summary(), [2, 75, 100, 10, 20, 50]);
        assert_eq!(averages(), (75.0, 10.0));
        for r in &READINGS {
            r.store(0, Relaxed);
        }
    }
}
