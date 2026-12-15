//! Who held a long frame, looked at while it was being held.
//!
//! The hitch lines said what the layer's timed steps took; in the v2.2.0
//! log 65 to 77% of the severe hitches were explained by none of them
//! (`hitches_unaccounted`), and a line made after the frame cannot say what
//! the threads were doing during it. Here a thread of ours ([`start`]) looks
//! at the frame in progress: once it has run past [`WATCH_FROM`] without a
//! present, at first a [`STEP`] apart and then further apart the longer it
//! runs ([`until_next_look`]), to [`WATCH_UNTIL`]. Each look takes, from one call into the
//! system's process list, every thread of the process (its scheduler state,
//! the reason it waits, the CPU time it has used) and the CPU time used by
//! every other program, and from `crate::stall` the waits our own threads
//! noted at our locks and conditions. When the frame is presented, the
//! looks are judged ([`judge`]): the presenting thread's states, the threads
//! that used the most CPU, the thread most often held by paging or a kernel
//! lock, how many threads stood ready with no CPU free, and our own longest
//! noted wait. The judgement names one cause ([`Cause`]) for the session's
//! counts. A frame shorter than [`WATCH_FROM`] costs two atomic loads a
//! step on this thread and nothing elsewhere.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// A frame this long without a present is looked at.
const WATCH_FROM: Duration = Duration::from_millis(100);
/// Between the first two looks.
const STEP: Duration = Duration::from_millis(16);
/// Between two looks at most.
const STEP_MOST: Duration = Duration::from_millis(256);
/// A frame this long (a menu, the window minimized) is not looked at
/// further.
const WATCH_UNTIL: Duration = Duration::from_secs(2);

/// One thread at one look.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ThreadLook {
    pub(crate) id: u32,
    pub(crate) kind: Kind,
    /// Kernel and user time since the thread began, in 100 ns units.
    pub(crate) cpu: u64,
    /// When the thread was made (the system's 100 ns clock).
    pub(crate) created: i64,
}

/// One look at the process.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Look {
    pub(crate) threads: Vec<ThreadLook>,
    /// Kernel and user time of every other program (the idle process
    /// aside), 100 ns units.
    pub(crate) others_cpu: u64,
    /// Our threads' noted waits ([`crate::stall`]): thread, what, for how
    /// many milliseconds.
    pub(crate) ours: Vec<(u32, crate::stall::Doing, u64)>,
}

/// What a thread was doing at a look, from its scheduler state and its
/// wait reason (`KTHREAD_STATE`, `KWAIT_REASON`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum Kind {
    /// On a CPU, or chosen to go on one next.
    Running = 0,
    /// Ready to run with no CPU given it.
    Ready,
    /// Waiting for memory: a page read in, a free page, the address space.
    Paging,
    /// Waiting for a lock of the system's own (a push lock, a mutex, a
    /// resource).
    KernelLock,
    /// Parked by a user-mode lock or condition (`WaitOnAddress`, keyed
    /// events): our locks, the title's, an idle worker alike.
    Parked,
    /// Waiting for an object (an event, a fence's event, a file read).
    Object,
    /// Sleeping.
    Sleep,
    /// Anything else (starting, ending, swapped out).
    Other,
}

const KINDS: usize = 8;

/// [`Kind`] from a thread's state and wait reason.
pub(crate) fn kind(state: u32, reason: u32) -> Kind {
    match state {
        // Running, Standby.
        2 | 3 => Kind::Running,
        // Ready, DeferredReady.
        1 | 7 => Kind::Ready,
        // Waiting.
        5 => match reason {
            // FreePage, PageIn, WrFreePage, WrPageIn, WrVirtualMemory,
            // WrPageOut, WrPhysicalFault.
            1 | 2 | 8 | 9 | 18 | 19 | 39 => Kind::Paging,
            // WrResource, WrPushLock, WrMutex, WrFastMutex, WrGuardedMutex.
            27 | 28 | 29 | 34 | 35 => Kind::KernelLock,
            // WrKeyedEvent, WrAlertByThreadId.
            21 | 37 => Kind::Parked,
            // DelayExecution, WrDelayExecution.
            4 | 11 => Kind::Sleep,
            // Executive, UserRequest, WrExecutive, WrUserRequest, WrQueue.
            0 | 6 | 7 | 13 | 15 => Kind::Object,
            _ => Kind::Other,
        },
        _ => Kind::Other,
    }
}

/// Offsets in the system's process list (x64): an entry
/// (`SYSTEM_PROCESS_INFORMATION`) and the threads that follow it
/// (`SYSTEM_THREAD_INFORMATION`).
const NEXT_AT: usize = 0x00;
const THREADS_AT: usize = 0x04;
const USER_AT: usize = 0x28;
const KERNEL_AT: usize = 0x30;
const PID_AT: usize = 0x50;
const ENTRY_LEN: usize = 0x100;
const THREAD_LEN: usize = 0x50;
const T_KERNEL_AT: usize = 0x00;
const T_USER_AT: usize = 0x08;
const T_CREATED_AT: usize = 0x10;
const T_TID_AT: usize = 0x30;
const T_STATE_AT: usize = 0x44;
const T_REASON_AT: usize = 0x48;

fn u32_at(list: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(list.get(at..at.checked_add(4)?)?.try_into().ok()?))
}

fn u64_at(list: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(list.get(at..at.checked_add(8)?)?.try_into().ok()?))
}

/// Process `pid`'s threads and the CPU time of every other process but the
/// idle one (id 0), from a buffer the system filled with its process list.
/// `None` where `pid` is not in it or the list is cut short.
pub(crate) fn read_list(list: &[u8], pid: usize) -> Option<(Vec<ThreadLook>, u64)> {
    let mut at = 0usize;
    let mut mine = None;
    let mut others = 0u64;
    loop {
        let id = u64_at(list, at.checked_add(PID_AT)?)? as usize;
        if id == pid {
            let n = u32_at(list, at + THREADS_AT)? as usize;
            let mut threads = Vec::with_capacity(n);
            for i in 0..n {
                let t = at.checked_add(ENTRY_LEN)?.checked_add(i.checked_mul(THREAD_LEN)?)?;
                let state = u32_at(list, t + T_STATE_AT)?;
                let reason = u32_at(list, t + T_REASON_AT)?;
                threads.push(ThreadLook {
                    id: u64_at(list, t + T_TID_AT)? as u32,
                    kind: kind(state, reason),
                    cpu: u64_at(list, t + T_KERNEL_AT)?.saturating_add(u64_at(list, t + T_USER_AT)?),
                    created: u64_at(list, t + T_CREATED_AT)? as i64,
                });
            }
            mine = Some(threads);
        } else if id != 0 {
            others = others.saturating_add(u64_at(list, at + USER_AT)?).saturating_add(u64_at(list, at + KERNEL_AT)?);
        }
        let next = u32_at(list, at + NEXT_AT)? as usize;
        if next == 0 {
            break;
        }
        at = at.checked_add(next)?;
    }
    mine.map(|m| (m, others))
}

/// Why a long frame was held, by the looks at it ([`judge`]), first match
/// first.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Cause {
    /// One of our threads noted a wait at our locks or conditions for at
    /// least half the frame (`crate::stall`): the layer held it.
    OurWait = 0,
    /// The presenting thread waited for memory in most looks, or two or
    /// more threads did at one look (a fault storm).
    Paging,
    /// The presenting thread stood ready with no CPU in most looks, or half
    /// the CPUs' worth of threads did at one look.
    Starved,
    /// The presenting thread ran in most looks: work on it (the title's own
    /// or ours on its thread).
    PresenterBusy,
    /// The presenting thread waited (an object, a lock) in most looks,
    /// with none of the above.
    PresenterWaits,
}

pub(crate) const CAUSES: usize = 5;

/// What the looks at one frame say ([`judge`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Judged {
    pub(crate) looks: usize,
    pub(crate) cause: Cause,
    /// Looks at which the presenting thread was each [`Kind`].
    pub(crate) presenter: [u32; KINDS],
    /// Looks at which the process's first thread (its oldest) was each
    /// [`Kind`], and its id.
    pub(crate) first: (u32, [u32; KINDS]),
    /// The threads that used the most CPU between the first look and the
    /// last (up to three): id, microseconds.
    pub(crate) busiest: Vec<(u32, u64)>,
    /// The thread held most often by paging or a kernel lock: id, looks.
    pub(crate) most_held: Option<(u32, u32)>,
    /// The most threads ready with no CPU, and waiting for memory, at one
    /// look.
    pub(crate) ready_most: u32,
    pub(crate) paging_most: u32,
    /// Other programs' CPU time between the first look and the last, in
    /// microseconds.
    pub(crate) others_us: u64,
    /// Our longest noted wait: thread, what, milliseconds.
    pub(crate) our_wait: Option<(u32, crate::stall::Doing, u64)>,
}

/// Judges the looks at a frame of `frame_ms` presented by thread
/// `presenter` on a machine of `cpus` logical CPUs. `None` with no look.
pub(crate) fn judge(looks: &[Look], presenter: u32, cpus: u32, frame_ms: u64) -> Option<Judged> {
    let (first_look, last_look) = (looks.first()?, looks.last()?);
    let count = |id: u32| {
        let mut by = [0u32; KINDS];
        for look in looks {
            if let Some(t) = look.threads.iter().find(|t| t.id == id) {
                by[t.kind as usize] += 1;
            }
        }
        by
    };
    let presenter_by = count(presenter);
    let first_id = last_look.threads.iter().min_by_key(|t| (t.created, t.id)).map_or(0, |t| t.id);
    let first_by = count(first_id);

    let mut busiest: Vec<(u32, u64)> = last_look
        .threads
        .iter()
        .map(|t| {
            let before = first_look.threads.iter().find(|b| b.id == t.id).map_or(t.cpu, |b| b.cpu);
            (t.id, t.cpu.saturating_sub(before) / 10)
        })
        .filter(|&(_, us)| us > 0)
        .collect();
    busiest.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    busiest.truncate(3);

    let mut held: Vec<(u32, u32)> = Vec::new();
    let (mut ready_most, mut paging_most) = (0u32, 0u32);
    for look in looks {
        let (mut ready, mut paging) = (0u32, 0u32);
        for t in &look.threads {
            match t.kind {
                Kind::Ready => ready += 1,
                Kind::Paging => paging += 1,
                _ => {}
            }
            if matches!(t.kind, Kind::Paging | Kind::KernelLock) {
                match held.iter_mut().find(|(id, _)| *id == t.id) {
                    Some((_, n)) => *n += 1,
                    None => held.push((t.id, 1)),
                }
            }
        }
        ready_most = ready_most.max(ready);
        paging_most = paging_most.max(paging);
    }
    let most_held = held.into_iter().max_by(|a, b| a.1.cmp(&b.1).then(b.0.cmp(&a.0)));
    let our_wait = looks
        .iter()
        .flat_map(|l| l.ours.iter().copied())
        .max_by(|a, b| a.2.cmp(&b.2).then(b.0.cmp(&a.0)));

    let half = |n: u32| u64::from(n) * 2 > looks.len() as u64;
    let waited = presenter_by[Kind::KernelLock as usize]
        + presenter_by[Kind::Parked as usize]
        + presenter_by[Kind::Object as usize]
        + presenter_by[Kind::Sleep as usize];
    let cause = if our_wait.is_some_and(|(_, _, ms)| ms * 2 >= frame_ms) {
        Cause::OurWait
    } else if half(presenter_by[Kind::Paging as usize]) || paging_most >= 2 {
        Cause::Paging
    } else if half(presenter_by[Kind::Ready as usize]) || u64::from(ready_most) * 2 >= u64::from(cpus.max(2)) {
        Cause::Starved
    } else if half(presenter_by[Kind::Running as usize]) {
        Cause::PresenterBusy
    } else if half(waited) {
        Cause::PresenterWaits
    } else {
        // Split states: the one seen most.
        let most = (0..KINDS).max_by_key(|&k| (presenter_by[k], usize::MAX - k)).unwrap_or(0);
        match most {
            k if k == Kind::Paging as usize => Cause::Paging,
            k if k == Kind::Ready as usize => Cause::Starved,
            k if k == Kind::Running as usize => Cause::PresenterBusy,
            _ => Cause::PresenterWaits,
        }
    };
    Some(Judged {
        looks: looks.len(),
        cause,
        presenter: presenter_by,
        first: (first_id, first_by),
        busiest,
        most_held,
        ready_most,
        paging_most,
        others_us: last_look.others_cpu.saturating_sub(first_look.others_cpu) / 10,
        our_wait,
    })
}

/// The frame being looked at: the looks, and the frame they belong to.
struct Watch {
    frame: u64,
    looks: Vec<Look>,
}

static WATCH: Mutex<Watch> = Mutex::new(Watch { frame: 0, looks: Vec::new() });
/// Frames presented, and when the last was (microseconds of [`clock`]).
static PRESENTED: AtomicU64 = AtomicU64::new(0);
static PRESENTED_AT: AtomicU64 = AtomicU64::new(0);

/// Severe hitches looked at, and by [`Cause`]: the session summary's
/// `hitches_watched` and `hitch_our_wait` .. `hitch_presenter_waits`.
static COUNTS: [AtomicU64; 1 + CAUSES] = [const { AtomicU64::new(0) }; 1 + CAUSES];

fn clock() -> u64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64
}

fn watching() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::enabled_by_default("LARP_HITCH_WATCH"))
}

/// One look now; `None` where the system answers nothing.
fn look() -> Option<Look> {
    let pid = std::process::id() as usize;
    let (threads, others_cpu) = crate::memline::with_process_list(|list| read_list(list, pid))??;
    let mut ours = Vec::new();
    crate::stall::waits_now(&mut ours);
    Some(Look { threads, others_cpu, ours })
}

/// Starts the looking thread, once (`LARP_HITCH_WATCH=0`: never).
fn start() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    if !watching() {
        return;
    }
    ONCE.call_once(|| {
        let _ = std::thread::Builder::new().name("larp-hitchwatch".into()).spawn(|| {
            loop {
                // Until the frame in progress could be long, then a look
                // each step: a frame presented in time wakes this thread
                // once, not every step.
                let since = clock().saturating_sub(PRESENTED_AT.load(Relaxed));
                std::thread::sleep(until_next_look(since));
                let frame = PRESENTED.load(Relaxed);
                let since = clock().saturating_sub(PRESENTED_AT.load(Relaxed));
                if since < WATCH_FROM.as_micros() as u64 || since > WATCH_UNTIL.as_micros() as u64 {
                    continue;
                }
                let Some(look) = look() else { continue };
                let mut w = WATCH.lock().unwrap_or_else(|e| e.into_inner());
                if w.frame != frame {
                    w.frame = frame;
                    w.looks.clear();
                }
                // A present between the frame read and the look: the look
                // belongs to no frame that is still running.
                if PRESENTED.load(Relaxed) == frame {
                    w.looks.push(look);
                }
            }
        });
    });
}

/// How long the looking thread sleeps when the frame in progress has run
/// `since_us`: to [`WATCH_FROM`]; past it, as long as the frame has been
/// watched and a [`STEP`] more, at most [`STEP_MOST`]. A look takes the
/// whole system's process list (4.6 to 12.4 ms of a CPU on the build
/// machine, 393 processes), and a frame is judged by the shares of the
/// looks, so a long frame is looked at less often as it goes on: at 100,
/// 116, 148, 212 ms and so on, rather than every 16 ms.
fn until_next_look(since_us: u64) -> Duration {
    let watch = WATCH_FROM.as_micros() as u64;
    if since_us < watch {
        return Duration::from_micros(watch - since_us).max(STEP);
    }
    (Duration::from_micros(since_us - watch) + STEP).clamp(STEP, STEP_MOST)
}

/// A frame was presented on this thread, `dt_us` after the one before:
/// the judgement of the looks at it if there were any.
pub(crate) fn presented(dt_us: u64) -> Option<Judged> {
    start();
    let frame = PRESENTED.fetch_add(1, Relaxed);
    PRESENTED_AT.store(clock(), Relaxed);
    let looks = {
        let mut w = WATCH.lock().unwrap_or_else(|e| e.into_inner());
        if w.frame != frame || w.looks.is_empty() {
            return None;
        }
        std::mem::take(&mut w.looks)
    };
    let cpus = std::thread::available_parallelism().map_or(8, |n| n.get() as u32);
    // The looks were at the frame this thread presents now.
    judge(&looks, this_thread(), cpus, dt_us / 1000)
}

fn this_thread() -> u32 {
    // SAFETY: a plain query.
    unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() }
}

/// Counts a severe hitch's judgement ([`COUNTS`]).
pub(crate) fn count(judged: &Judged) {
    COUNTS[0].fetch_add(1, Relaxed);
    COUNTS[1 + judged.cause as usize].fetch_add(1, Relaxed);
}

/// [`COUNTS`]: severe hitches looked at, then by [`Cause`].
pub(crate) fn counts() -> [u64; 1 + CAUSES] {
    std::array::from_fn(|i| COUNTS[i].load(Relaxed))
}

/// The line of a judged hitch: the cause, the presenting and the first
/// thread's states, the busiest threads with their names, the thread most
/// held, our longest wait.
pub(crate) fn line(j: &Judged, name: impl Fn(u32) -> String) -> String {
    let states = |by: &[u32; KINDS]| {
        const NAMES: [&str; KINDS] = ["running", "ready", "paging", "kernel_lock", "parked", "object", "sleep", "other"];
        let mut s = String::new();
        for (k, n) in by.iter().enumerate().filter(|(_, n)| **n > 0) {
            if !s.is_empty() {
                s.push(',');
            }
            s.push_str(&format!("{}:{n}", NAMES[k]));
        }
        if s.is_empty() { "unseen".to_owned() } else { s }
    };
    let busiest: Vec<String> =
        j.busiest.iter().map(|&(id, us)| format!("{id} \"{}\" {:.1} ms", name(id), us as f64 / 1e3)).collect();
    let held = j.most_held.map_or_else(|| "none".to_owned(), |(id, n)| format!("{id} \"{}\" {n} looks", name(id)));
    let ours = j
        .our_wait
        .map_or_else(|| "none".to_owned(), |(id, what, ms)| format!("{id} \"{}\" {what:?} {ms} ms", name(id)));
    format!(
        "cause={:?} looks={} presenter=[{}] first_thread={} [{}] busiest=[{}] most_held={held} ready_most={} paging_most={} others_cpu_ms={:.1} our_longest_wait={ours}",
        j.cause,
        j.looks,
        states(&j.presenter),
        j.first.0,
        states(&j.first.1),
        busiest.join("; "),
        j.ready_most,
        j.paging_most,
        j.others_us as f64 / 1e3,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stall::Doing;

    fn t(id: u32, kind: Kind, cpu: u64) -> ThreadLook {
        ThreadLook { id, kind, cpu, created: i64::from(id) }
    }

    fn at(threads: Vec<ThreadLook>, others_cpu: u64) -> Look {
        Look { threads, others_cpu, ours: Vec::new() }
    }

    /// The cost of one look on this machine (`cargo test -p larp-gpu --lib
    /// time_a_look -- --ignored --nocapture`).
    #[test]
    #[ignore]
    fn time_a_look() {
        let _ = look();
        let n = 200;
        let started = Instant::now();
        for _ in 0..n {
            std::hint::black_box(look());
        }
        let per = started.elapsed() / n;
        let threads = look().map_or(0, |l| l.threads.len());
        let started = Instant::now();
        let mut len = 0;
        for _ in 0..n {
            len = crate::memline::with_process_list(|list| list.len()).unwrap_or(0);
        }
        let query = started.elapsed() / n;
        println!("one look: {per:?} ({threads} threads of ours); the system's list alone {query:?} ({len} bytes)");
    }

    #[test]
    fn the_looking_thread_sleeps_to_the_watch_then_by_steps() {
        assert_eq!(until_next_look(0), WATCH_FROM);
        assert_eq!(until_next_look(45_000), Duration::from_millis(55));
        assert_eq!(until_next_look(95_000), STEP);
        assert_eq!(until_next_look(100_000), STEP);
        assert_eq!(until_next_look(116_000), Duration::from_millis(32));
        assert_eq!(until_next_look(400_000), STEP_MOST);
    }

    /// The looks a frame of `ms` gets: at every 16 ms before, now further
    /// apart as it goes on.
    fn looks_in(ms: u64) -> usize {
        let (mut at, mut looks) = (0u64, 0);
        loop {
            at += until_next_look(at).as_micros() as u64;
            if at > ms * 1000 {
                return looks;
            }
            if at >= WATCH_FROM.as_micros() as u64 && at <= WATCH_UNTIL.as_micros() as u64 {
                looks += 1;
            }
        }
    }

    #[test]
    fn a_long_frame_is_looked_at_less_often_as_it_goes_on() {
        // The last playtest's severe frames: 173 ms on average; its longest
        // 6.8 s. Before: 5 looks, 4 at 150 ms, and 119 (125 at most).
        assert_eq!(looks_in(173), 3);
        assert_eq!(looks_in(150), 3);
        assert_eq!(looks_in(6_800), 11);
        // Still a look at once past the watch, and the next a step later.
        assert_eq!(looks_in(100), 1);
        assert_eq!(looks_in(116), 2);
    }

    #[test]
    fn states_and_wait_reasons_sort_into_kinds() {
        assert_eq!(kind(2, 0), Kind::Running);
        assert_eq!(kind(3, 0), Kind::Running);
        assert_eq!(kind(1, 0), Kind::Ready);
        assert_eq!(kind(7, 0), Kind::Ready);
        assert_eq!(kind(5, 2), Kind::Paging);
        assert_eq!(kind(5, 9), Kind::Paging);
        assert_eq!(kind(5, 18), Kind::Paging);
        assert_eq!(kind(5, 28), Kind::KernelLock);
        assert_eq!(kind(5, 37), Kind::Parked);
        assert_eq!(kind(5, 6), Kind::Object);
        assert_eq!(kind(5, 4), Kind::Sleep);
        assert_eq!(kind(5, 24), Kind::Other);
        assert_eq!(kind(4, 0), Kind::Other);
    }

    /// A process list as the system lays it out: two processes, the second
    /// with `threads`.
    fn list(threads: &[(u32, u32, u32, u64)]) -> Vec<u8> {
        let first = ENTRY_LEN;
        let mut l = vec![0u8; first + ENTRY_LEN + threads.len() * THREAD_LEN];
        // Process 4 (another program): 3 + 5 units of CPU.
        l[NEXT_AT..NEXT_AT + 4].copy_from_slice(&(first as u32).to_le_bytes());
        l[PID_AT..PID_AT + 8].copy_from_slice(&4u64.to_le_bytes());
        l[USER_AT..USER_AT + 8].copy_from_slice(&3u64.to_le_bytes());
        l[KERNEL_AT..KERNEL_AT + 8].copy_from_slice(&5u64.to_le_bytes());
        // Process 77, the last (next 0).
        let p = first;
        l[p + PID_AT..p + PID_AT + 8].copy_from_slice(&77u64.to_le_bytes());
        l[p + THREADS_AT..p + THREADS_AT + 4].copy_from_slice(&(threads.len() as u32).to_le_bytes());
        for (i, &(tid, state, reason, cpu)) in threads.iter().enumerate() {
            let a = p + ENTRY_LEN + i * THREAD_LEN;
            l[a + T_KERNEL_AT..a + T_KERNEL_AT + 8].copy_from_slice(&cpu.to_le_bytes());
            l[a + T_USER_AT..a + T_USER_AT + 8].copy_from_slice(&1u64.to_le_bytes());
            l[a + T_CREATED_AT..a + T_CREATED_AT + 8].copy_from_slice(&u64::from(tid).to_le_bytes());
            l[a + T_TID_AT..a + T_TID_AT + 8].copy_from_slice(&u64::from(tid).to_le_bytes());
            l[a + T_STATE_AT..a + T_STATE_AT + 4].copy_from_slice(&state.to_le_bytes());
            l[a + T_REASON_AT..a + T_REASON_AT + 4].copy_from_slice(&reason.to_le_bytes());
        }
        l
    }

    #[test]
    fn the_process_list_gives_our_threads_and_the_others_cpu() {
        let l = list(&[(10, 2, 0, 100), (11, 5, 9, 7)]);
        let (threads, others) = read_list(&l, 77).expect("found");
        assert_eq!(others, 8);
        assert_eq!(
            threads,
            vec![
                ThreadLook { id: 10, kind: Kind::Running, cpu: 101, created: 10 },
                ThreadLook { id: 11, kind: Kind::Paging, cpu: 8, created: 11 },
            ]
        );
        assert_eq!(read_list(&l, 5).map(|(t, _)| t.len()), None);
        // Cut short inside the last thread's wait reason: not read past
        // the end (its last 4 bytes are padding, never read).
        assert_eq!(read_list(&l[..l.len() - 5], 77), None);
        assert!(read_list(&l[..l.len() - 4], 77).is_some());
        assert_eq!(read_list(&l[..20], 77), None);
    }

    #[test]
    fn a_hitch_is_put_down_to_paging_starvation_work_or_a_wait_in_that_order() {
        // Presenter 7 waits for pages in two of three looks.
        let paging = [
            at(vec![t(1, Kind::Object, 0), t(7, Kind::Paging, 0)], 0),
            at(vec![t(1, Kind::Object, 0), t(7, Kind::Paging, 0)], 0),
            at(vec![t(1, Kind::Object, 0), t(7, Kind::Running, 0)], 0),
        ];
        assert_eq!(judge(&paging, 7, 16, 300).map(|j| j.cause), Some(Cause::Paging));
        // Two threads waiting for pages at one look is a storm, whatever
        // the presenter did.
        let storm = [
            at(vec![t(7, Kind::Running, 0)], 0),
            at(vec![t(7, Kind::Running, 0), t(2, Kind::Paging, 0), t(3, Kind::Paging, 0)], 0),
        ];
        assert_eq!(judge(&storm, 7, 16, 300).map(|j| j.cause), Some(Cause::Paging));
        // Eight threads ready on 16 CPUs: starved.
        let ready: Vec<ThreadLook> = (20..28).map(|id| t(id, Kind::Ready, 0)).chain([t(7, Kind::Running, 0)]).collect();
        let starved = [at(ready, 0)];
        assert_eq!(judge(&starved, 7, 16, 300).map(|j| j.cause), Some(Cause::Starved));
        // The presenter runs: busy.
        let busy = [at(vec![t(7, Kind::Running, 10)], 0), at(vec![t(7, Kind::Running, 50_000)], 0)];
        let j = judge(&busy, 7, 16, 300).expect("judged");
        assert_eq!(j.cause, Cause::PresenterBusy);
        assert_eq!(j.busiest, vec![(7, 4999)]);
        // The presenter waits for an object.
        let waits = [at(vec![t(7, Kind::Object, 0)], 0), at(vec![t(7, Kind::Parked, 0)], 0)];
        assert_eq!(judge(&waits, 7, 16, 300).map(|j| j.cause), Some(Cause::PresenterWaits));
        // No look: nothing judged.
        assert_eq!(judge(&[], 7, 16, 300), None);
    }

    #[test]
    fn our_own_wait_of_half_the_frame_comes_first() {
        let mut l = at(vec![t(7, Kind::Paging, 0)], 0);
        l.ours = vec![(30, Doing::LineWait, 160), (31, Doing::CardWait, 40)];
        let j = judge(std::slice::from_ref(&l), 7, 16, 300).expect("judged");
        assert_eq!(j.cause, Cause::OurWait);
        assert_eq!(j.our_wait, Some((30, Doing::LineWait, 160)));
        // Shorter than half the frame: the presenter's state decides.
        let j = judge(std::slice::from_ref(&l), 7, 16, 400).expect("judged");
        assert_eq!(j.cause, Cause::Paging);
    }

    #[test]
    fn the_judgement_names_the_first_thread_the_most_held_and_the_others_cpu() {
        let looks = [
            at(vec![t(3, Kind::Running, 0), t(9, Kind::KernelLock, 0), t(7, Kind::Object, 0)], 1_000),
            at(vec![t(3, Kind::Ready, 0), t(9, Kind::Paging, 0), t(7, Kind::Object, 0)], 41_000),
        ];
        let j = judge(&looks, 7, 16, 200).expect("judged");
        assert_eq!(j.first.0, 3);
        assert_eq!(j.first.1[Kind::Running as usize], 1);
        assert_eq!(j.first.1[Kind::Ready as usize], 1);
        assert_eq!(j.most_held, Some((9, 2)));
        assert_eq!(j.others_us, 4_000);
        let line = line(&j, |id| format!("t{id}"));
        assert!(line.starts_with("cause=PresenterWaits looks=2 presenter=[object:2] first_thread=3 [running:1,ready:1]"), "{line}");
        assert!(line.contains("most_held=9 \"t9\" 2 looks"), "{line}");
        assert!(line.contains("others_cpu_ms=4.0"), "{line}");
    }
}
