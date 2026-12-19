//! Which threads the processors go to while a frame is prepared.
//!
//! The v2.4 playtest was held back by the CPU on a PC 92% busy: its hitches
//! found up to 25 threads ready to run and none running ("who held it":
//! `ready_most=25`), and the busiest threads had no name. Raising the
//! frame's threads above the rest only moves the queue: the threads that
//! wait for them (the title's job workers) fall behind instead. What helps is
//! fewer of our own threads asking for a processor at the moment the frame
//! needs them all.
//!
//! * Every thread says what it is ([`register`]): frame-critical (the
//!   title's threads, made through the layer's `CreateThread`, and ours that
//!   the frame waits on), near-frame (ours that the next frame needs soon:
//!   the list workers) and background (streaming ahead, pipelines built
//!   ahead, upload release).
//! * A thread of its own samples system idle time and the registered threads.
//!   Recent frame and recording demand reserves processors across prep bursts.
//! * Between jobs, background workers outside the current capacity park during
//!   submission prep. They recheck when prep ends, storage demand arrives, or
//!   processor capacity improves. Jobs the title is waiting on bypass pacing.
//! * Every five seconds the governor reports CPU time, waits and wakeups.
//!
//! `DAIRI_GOVERNOR=0` turns the waits off (the measure and the line stay).
//! `DAIRI_GOVERNOR_WAKE=0` restores the single scheduler yield.

use std::collections::HashMap;
use std::os::windows::io::{AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed, Ordering::SeqCst};
use std::sync::Mutex;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::{Duration, Instant};

mod placement;

pub(crate) fn compiler_sets() -> Vec<u32> {
    if crate::enabled_by_default("DAIRI_PIPELINE_CORE_PLACEMENT")
        && !std::env::var("LARP_CORES").is_ok_and(|mode| mode.trim() == "free")
    {
        placement::compiler_sets()
    } else {
        Vec::new()
    }
}

pub(crate) fn place_compiler(id: Option<u32>) -> bool {
    placement::place_compiler(id)
}

/// What a thread is to the frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Class {
    /// The frame waits for it: the title's threads, the submitting thread.
    FrameCritical,
    /// The next frame needs it soon: the list workers.
    NearFrame,
    /// Work ahead of need: streaming ahead, pipelines built ahead.
    Background,
}

/// The target maximum, also the timeout for the optional condition wait.
pub const YIELD_MOST: Duration = Duration::from_millis(4);

/// Threads registered at most; past it a thread is not measured.
const MOST: usize = 1024;

const LOOK: Duration = Duration::from_millis(200);
const DEMAND_SAMPLES: usize = 5;

static REGISTRATIONS: Mutex<Option<SyncSender<ThreadSample>>> = Mutex::new(None);
static TITLE: [AtomicU32; MOST] = [const { AtomicU32::new(0) }; MOST];

/// One coherent snapshot of available processors (tenths) and frame demand.
static CPU_LOAD: AtomicU64 = AtomicU64::new(u32::MAX as u64);

fn cpu_load() -> (u32, u32) {
    let snapshot = CPU_LOAD.load(Relaxed);
    (snapshot as u32, (snapshot >> 32) as u32)
}

fn publish_load(free: u32, demand: u32) {
    let old = CPU_LOAD.swap((u64::from(demand) << 32) | u64::from(free), Relaxed);
    let (old_free, old_demand) = (old as u32, (old >> 32) as u32);
    let shortfall = |free: u32, demand: u32| demand.saturating_mul(10).saturating_sub(free).div_ceil(10);
    if demand < old_demand || shortfall(free, demand) < shortfall(old_free, old_demand) {
        WAKE.ended();
    }
}

/// Yields, their microseconds, the longest one, those the end of the
/// preparing woke; for the five-second line (taken) and the session (kept).
static YIELDS: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
static SESSION: [AtomicU64; 11] = [const { AtomicU64::new(0) }; 11];

/// Successful scheduling changes on thread startup or a focus transition.
/// One relaxed increment each, no work on the frame path.
#[derive(Clone, Copy)]
#[repr(usize)]
pub enum SchedulingEvent {
    FrameHint = 5,
    BackgroundHint,
    Games,
    TimerBegin,
    TimerEnd,
    BackgroundIo,
}

pub fn note_scheduling(event: SchedulingEvent) {
    SESSION[event as usize].fetch_add(1, Relaxed);
}

type Focus = fn(usize, bool);
static ON_FOCUS: std::sync::OnceLock<Focus> = std::sync::OnceLock::new();

/// Called on actual window focus transitions, even before input starts.
pub fn on_window_focus(callback: Focus) {
    let _ = ON_FOCUS.set(callback);
}

pub(crate) fn window_focus(hwnd: *mut std::ffi::c_void, message: u32) {
    use windows::Win32::UI::WindowsAndMessaging::{WM_KILLFOCUS, WM_NCDESTROY, WM_SETFOCUS};
    if matches!(message, WM_SETFOCUS | WM_KILLFOCUS | WM_NCDESTROY)
        && let Some(changed) = ON_FOCUS.get()
    {
        changed(hwnd as usize, message == WM_SETFOCUS);
    }
}
fn wanted() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::enabled_by_default("DAIRI_GOVERNOR"))
}

fn cpus() -> u32 {
    crate::cpu_topology().logical_threads as u32
}

/// Registers the calling thread, once (a second call changes its class).
pub fn register(class: Class) {
    // SAFETY: a plain query of the calling thread.
    let id = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
    if let Some(thread) = ThreadSample::open(id, class) {
        put(thread);
    }
}

/// A thread the title's image made (the layer's `CreateThread`): frame-critical.
pub fn note_title_thread(thread: BorrowedHandle<'_>) {
    use windows_sys::Win32::Foundation::DuplicateHandle;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetThreadId, THREAD_QUERY_LIMITED_INFORMATION, THREAD_SET_LIMITED_INFORMATION, THREAD_SYNCHRONIZE};
    // SAFETY: the borrowed handle stays open while we query and duplicate it.
    let (id, handle) = unsafe {
        let id = GetThreadId(thread.as_raw_handle());
        let process = GetCurrentProcess();
        let mut handle = std::ptr::null_mut();
        let query = THREAD_QUERY_LIMITED_INFORMATION | THREAD_SYNCHRONIZE;
        let mut duplicate = |rights| DuplicateHandle(
            process, thread.as_raw_handle(), process, &mut handle, rights, 0, 0,
        );
        if id == 0 || duplicate(query | THREAD_SET_LIMITED_INFORMATION) == 0 && duplicate(query) == 0 {
            return;
        }
        (id, OwnedHandle::from_raw_handle(handle))
    };
    put(ThreadSample::new(id, Class::FrameCritical, true, handle));
}

/// Whether the title's image made the thread (for the hitch lines' names).
pub(crate) fn is_title_thread(id: u32) -> bool {
    id != 0 && TITLE.iter().any(|slot| slot.load(Relaxed) == id)
}

fn put(thread: ThreadSample) {
    let mut registrations = REGISTRATIONS.lock().unwrap_or_else(|e| e.into_inner());
    if registrations.is_none() {
        let (send, receive) = sync_channel(MOST);
        if std::thread::Builder::new().name("larp-governor".into()).spawn(move || run(receive)).is_err() {
            return;
        }
        *registrations = Some(send);
    }
    if let Some(send) = registrations.as_ref() {
        // Keep registrations bounded even if the sampler is descheduled.
        let _ = send.try_send(thread);
    }
}

/// How many workers a pool of `configured` may run while a frame is
/// prepared: the PC's processors less those the frame used, at least one.
pub fn workers_for(cpus: u32, demand: u32, configured: usize) -> usize {
    (cpus.saturating_sub(demand) as usize).clamp(1, configured.max(1))
}

/// The same, as measured now.
pub fn allowed_workers(configured: usize) -> usize {
    workers_for(cpus(), cpu_load().1, configured)
}

/// Stay within the pool's capacity and park one additional worker for each
/// processor the frame needs beyond the measured idle capacity.
pub fn should_yield(preparing: bool, free_tenths: u32, demand: u32, worker: usize, allowed: usize) -> bool {
    let shortfall = demand.saturating_mul(10).saturating_sub(free_tenths).div_ceil(10);
    preparing && worker >= allowed.saturating_sub(shortfall as usize)
}

static RECORDING_PREPS: AtomicU32 = AtomicU32::new(0);

pub(crate) struct RecordingPrep<'a>(&'a AtomicU32);

impl RecordingPrep<'_> {
    fn begin(counter: &AtomicU32) -> RecordingPrep<'_> {
        counter.fetch_add(1, SeqCst);
        RecordingPrep(counter)
    }
}

impl Drop for RecordingPrep<'_> {
    fn drop(&mut self) {
        if self.0.fetch_sub(1, SeqCst) == 1 {
            WAKE.ended();
        }
    }
}

/// List recording can block submission before host preparation begins.
pub(crate) fn recording_prep() -> RecordingPrep<'static> {
    RecordingPrep::begin(&RECORDING_PREPS)
}

fn preparing() -> bool {
    RECORDING_PREPS.load(SeqCst) != 0 || crate::host::preparing()
}

/// From a background worker between two pieces of work: `worker` is its
/// place in its pool of `configured`. Gives up one slice under pressure.
pub fn pace(worker: usize, configured: usize) {
    pace_until(worker, configured, || false);
}

/// As [`pace`], ending the wait early once `stop` says so (a read ahead the
/// title has begun to wait on).
pub fn pace_until(worker: usize, configured: usize, stop: impl Fn() -> bool) {
    if !wanted() || !preparing() {
        return;
    }
    let ask = || {
        let (free, demand) = cpu_load();
        !stop() && should_yield(preparing(), free, demand, worker, workers_for(cpus(), demand, configured))
    };
    if !ask() {
        return;
    }
    let began = Instant::now();
    let woken = handoff(wake_wanted(), ask);
    let us = began.elapsed().as_micros() as u64;
    YIELDS[0].fetch_add(1, Relaxed);
    YIELDS[1].fetch_add(us, Relaxed);
    YIELDS[2].fetch_max(us, Relaxed);
    YIELDS[3].fetch_add(u64::from(woken), Relaxed);
    SESSION[0].fetch_add(1, Relaxed);
    SESSION[1].fetch_max(us, Relaxed);
    if us > YIELD_MOST.as_micros() as u64 {
        SESSION[4].fetch_add(1, Relaxed);
    }
}

/// A single handoff lets another ready thread run without parking a worker
/// or holding a priority boost. The OS may still delay rescheduling, so
/// measure the whole interval, including any time spent off CPU.
fn handoff(wake: bool, ask: impl Fn() -> bool) -> bool {
    if wake {
        let _lift = Lift::normal();
        wait_for_end(&WAKE, YIELD_MOST, ask)
    } else {
        if ask() {
            std::thread::yield_now();
        }
        false
    }
}

fn wake_wanted() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        crate::env_var("DAIRI_GOVERNOR_WAKE")
            .map_or_else(|_| !crate::host::on_wine(), |s| crate::exp_value_on(&s))
    })
}

/// A generation changes whenever preparation ends or a demand read arrives.
pub struct Wake {
    generation: AtomicU32,
    waiters: AtomicU32,
}

impl Wake {
    pub const fn new() -> Self {
        Self { generation: AtomicU32::new(0), waiters: AtomicU32::new(0) }
    }

    pub fn ended(&self) {
        // Pair with `wait_for_end`'s `waiters.fetch_add(1, SeqCst)` so any
        // prior state store (including `Relaxed` load snapshots) is visible
        // before observing `waiters == 0`, without dirtying `generation` when
        // no worker is parked.
        std::sync::atomic::fence(SeqCst);
        if self.waiters.load(std::sync::atomic::Ordering::Acquire) != 0 {
            self.generation.fetch_add(1, SeqCst);
            crate::fence::wake_address(self.generation.as_ptr().cast());
        }
    }
}

impl Default for Wake {
    fn default() -> Self {
        Self::new()
    }
}

static WAKE: Wake = Wake::new();

/// From the submitting thread as it stops preparing a frame.
pub(crate) fn prep_ended() {
    WAKE.ended();
}

/// Lets a background storage read recheck whether the title is waiting on it.
pub fn storage_demand_changed() {
    WAKE.ended();
}

/// Wait until the caller's work becomes runnable or its time budget expires.
pub fn wait_for_end(wake: &Wake, budget: Duration, ask: impl Fn() -> bool) -> bool {
    let began = Instant::now();
    let first = wake.generation.load(SeqCst);
    wake.waiters.fetch_add(1, SeqCst);
    loop {
        let seen = wake.generation.load(SeqCst);
        if !ask() {
            break;
        }
        let Some(left) = budget.checked_sub(began.elapsed()).filter(|d| !d.is_zero()) else {
            break;
        };
        let timeout = left.as_nanos().div_ceil(1_000_000).min(u128::from(u32::MAX - 1)) as u32;
        // SAFETY: both addresses refer to live, aligned u32 values for the call.
        unsafe {
            crate::fence::wait_on_address(
                wake.generation.as_ptr().cast(),
                (&raw const seen).cast(),
                size_of::<u32>(),
                timeout,
            );
        }
    }
    let notified = wake.generation.load(SeqCst) != first;
    wake.waiters.fetch_sub(1, SeqCst);
    notified
}
/// The calling thread's priority lifted to normal while it lives, when it
/// was below; set back as it goes. A thread below normal that a wait ends
/// for runs at once instead of behind every normal thread ready.
struct Lift(Option<i32>);

impl Lift {
    fn normal() -> Self {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, GetThreadPriority, SetThreadPriority, THREAD_PRIORITY_NORMAL,
        };
        /// `GetThreadPriority`'s failure (`THREAD_PRIORITY_ERROR_RETURN`, MAXLONG).
        const ERROR_RETURN: i32 = i32::MAX;
        // SAFETY: the calling thread's own pseudo handle; plain calls.
        unsafe {
            let was = GetThreadPriority(GetCurrentThread());
            if was == ERROR_RETURN || was >= THREAD_PRIORITY_NORMAL {
                return Self(None);
            }
            let lifted = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL) != 0;
            Self(lifted.then_some(was))
        }
    }
}

impl Drop for Lift {
    fn drop(&mut self) {
        if let Some(was) = self.0 {
            // SAFETY: as above.
            unsafe {
                windows_sys::Win32::System::Threading::SetThreadPriority(
                    windows_sys::Win32::System::Threading::GetCurrentThread(),
                    was,
                );
            }
        }
    }
}

/// The summary's `governor_yields`, `governor_yield_most_us`,
/// `governor_background_cpu_ms`, `governor_frame_cpu_ms`.
pub(crate) fn summary() -> [u64; 11] {
    std::array::from_fn(|i| SESSION[i].load(Relaxed))
}

struct ThreadSample {
    id: u32,
    class: Class,
    title: bool,
    handle: OwnedHandle,
    last_cpu: Option<u64>,
    profile_us: u64,
    name: Option<String>,
    placement: placement::Thread,
}

impl ThreadSample {
    fn open(id: u32, class: Class) -> Option<Self> {
        use windows_sys::Win32::System::Threading::{OpenThread, THREAD_QUERY_LIMITED_INFORMATION, THREAD_SYNCHRONIZE};
        // SAFETY: OpenThread returns a handle owned by this caller on success.
        let handle = unsafe { OpenThread(THREAD_QUERY_LIMITED_INFORMATION | THREAD_SYNCHRONIZE, 0, id) };
        if handle.is_null() {
            return None;
        }
        let handle = unsafe { OwnedHandle::from_raw_handle(handle) };
        Some(Self::new(id, class, false, handle))
    }

    fn new(id: u32, class: Class, title: bool, handle: OwnedHandle) -> Self {
        let last_cpu = cpu_us(&handle);
        Self { id, class, title, handle, last_cpu, profile_us: 0, name: None, placement: Default::default() }
    }

    fn exited(&self) -> bool {
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        // SAFETY: the owned, synchronizable thread handle stays open for the call.
        (unsafe { WaitForSingleObject(self.handle.as_raw_handle(), 0) }) == WAIT_OBJECT_0
    }

    fn read(&mut self) -> u64 {
        let now = cpu_us(&self.handle);
        let before = std::mem::replace(&mut self.last_cpu, now);
        now.zip(before).map_or(0, |(now, before)| now.saturating_sub(before))
    }

    fn report(&mut self, pools: &mut CpuPools) {
        let us = std::mem::take(&mut self.profile_us);
        if us != 0 {
            let name = self.name.get_or_insert_with(|| thread_name(&self.handle));
            record_cpu(pools, name, us);
        }
    }
}

/// The thread's processor time in microseconds, including a valid zero.
fn cpu_us(handle: &OwnedHandle) -> Option<u64> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetThreadTimes;
    let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut created, mut exited, mut kernel, mut user) = (zero, zero, zero, zero);
    // SAFETY: the handle is owned, and all four output structures are valid.
    let ok = unsafe { GetThreadTimes(handle.as_raw_handle(), &mut created, &mut exited, &mut kernel, &mut user) };
    let ticks = |f: FILETIME| u64::from(f.dwHighDateTime) << 32 | u64::from(f.dwLowDateTime);
    (ok != 0).then(|| (ticks(kernel) + ticks(user)) / 10)
}

/// The system's idle and wall time so far, 100 ns.
fn idle_now() -> Option<u64> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::Threading::GetSystemTimes;
    let zero = FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 };
    let (mut idle, mut kernel, mut user) = (zero, zero, zero);
    // SAFETY: plain queries into locals.
    let ok = unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } != 0;
    ok.then(|| u64::from(idle.dwHighDateTime) << 32 | u64::from(idle.dwLowDateTime))
}

/// Processors that `used_us` of processor time over `wall_us` kept busy,
/// rounded up.
pub fn demand_of(used_us: u64, wall_us: u64) -> u32 {
    if wall_us == 0 { 0 } else { used_us.div_ceil(wall_us) as u32 }
}

fn run(registrations: Receiver<ThreadSample>) {
    let profile = cpu_profile_wanted();
    let short_samples = crate::enabled_by_default("DAIRI_GOVERNOR_SAMPLER");
    let mut threads: [Option<ThreadSample>; MOST] = std::array::from_fn(|_| None);
    let mut by_pool = CpuPools::new();
    let logical_cpus = cpus();
    let mut idle_before = idle_now();
    let mut look_at = Instant::now();
    let mut last_sample = look_at;
    let mut five = look_at;
    let mut by_class_5s = [0u64; 3];
    let mut demand_history = [0; DEMAND_SAMPLES];
    let mut demand_index = 0;
    let mut free = u32::MAX;
    let mut placement = placement::Topology::new();
    let mut placed = 0;
    loop {
        std::thread::sleep(LOOK);
        let now = Instant::now();
        if logical_cpus <= 64 {
            // GetSystemTimes covers only the calling processor group on larger machines.
            let idle = idle_now();
            let wall = (now - look_at).as_nanos() as u64 / 100;
            free = idle.zip(idle_before).filter(|_| wall != 0).map_or(u32::MAX, |(end, start)| {
                (end.saturating_sub(start) * 10 / wall).min(u64::from(logical_cpus) * 10) as u32
            });
            idle_before = idle;
        }
        look_at = now;
        let wall = now - last_sample;
        if !short_samples && wall < Duration::from_secs(1) {
            publish_load(free, cpu_load().1);
            continue;
        }
        last_sample = now;

        let mut by_class = [0u64; 3];
        for (slot, entry) in threads.iter_mut().enumerate() {
            let Some(thread) = entry else { continue };
            let exited = thread.exited();
            let cpu = thread.read();
            by_class[thread.class as usize] += cpu;
            if profile {
                thread.profile_us += cpu;
            }
            if thread.title && !exited && placement.is_some() {
                thread.placement.sample(cpu, wall.as_micros() as u64);
            }
            if exited {
                thread.report(&mut by_pool);
                TITLE[slot].store(0, Relaxed);
                *entry = None;
            }
        }
        // Bound the drain even when more producers refill the queue concurrently.
        for incoming in registrations.try_iter().take(MOST) {
            if let Some((slot, entry)) = threads.iter_mut().enumerate()
                .find(|(_, entry)| entry.as_ref().is_some_and(|thread| thread.id == incoming.id))
            {
                let thread = entry.as_mut().unwrap();
                thread.class = incoming.class;
                thread.title |= incoming.title;
                if thread.title {
                    TITLE[slot].store(thread.id, Relaxed);
                }
            } else if let Some((slot, entry)) = threads.iter_mut().enumerate().find(|(_, entry)| entry.is_none()) {
                if incoming.title {
                    TITLE[slot].store(incoming.id, Relaxed);
                }
                *entry = Some(incoming);
            }
        }

        if let Some(topology) = &mut placement {
            placed = topology.place(&mut threads, now);
        }
        let frame = by_class[Class::FrameCritical as usize];
        let near = by_class[Class::NearFrame as usize];
        let used = if short_samples { frame + near } else { frame };
        let demand = demand_of(used, wall.as_micros() as u64).min(logical_cpus);
        demand_history[demand_index] = demand;
        demand_index = (demand_index + 1) % DEMAND_SAMPLES;
        let demand = if short_samples { demand_history.into_iter().max().unwrap_or(0) } else { demand };
        publish_load(free, demand);
        SESSION[2].fetch_add(by_class[Class::Background as usize] / 1000, Relaxed);
        SESSION[3].fetch_add(frame / 1000, Relaxed);
        for k in 0..3 {
            by_class_5s[k] += by_class[k];
        }
        if five.elapsed() >= Duration::from_secs(5) {
            five = Instant::now();
            let yields = YIELDS[0].swap(0, Relaxed);
            let yield_us = YIELDS[1].swap(0, Relaxed);
            let longest = YIELDS[2].swap(0, Relaxed);
            let woken = YIELDS[3].swap(0, Relaxed);
            tracing::info!(
                background_cpu_ms = by_class_5s[Class::Background as usize] / 1000,
                frame_cpu_ms = by_class_5s[Class::FrameCritical as usize] / 1000,
                near_frame_cpu_ms = by_class_5s[Class::NearFrame as usize] / 1000,
                demand_cpus = demand,
                free_cpus = format_args!("{:.1}", free.min(logical_cpus * 10) as f32 / 10.0),
                idle_sample_valid = free != u32::MAX,
                yields,
                yield_ms = format_args!("{:.1}", yield_us as f64 / 1e3),
                longest_yield_ms = format_args!("{:.1}", longest as f64 / 1e3),
                woken_by_event = woken,
                title_physical_core_assignments = placed,
                on = wanted(),
                wake = wake_wanted(),
                "governor: the last 5 s"
            );
            by_class_5s = [0; 3];
            if profile {
                for thread in threads.iter_mut().flatten() {
                    thread.report(&mut by_pool);
                }
                let groups = sorted_pools(&mut by_pool);
                let total_ms: u64 = groups.iter().map(|g| g.1).sum::<u64>() / 1000;
                let top: Vec<String> = groups
                    .iter()
                    .take(CPU_PROFILE_TOP)
                    .map(|(name, us, n)| format!("{name}x{n}={}ms", us / 1000))
                    .collect();
                tracing::info!(
                    registered_cpu_ms = total_ms,
                    top = %top.join(" "),
                    "cpu profile: the last 5 s (processor time of the threads the governor knows, by name; \
                     DAIRI_CPU_PROFILE=0 turns it off)"
                );
            }
        }
    }
}

/// Whether the governor's thread adds the CPU profile line: on unless
/// `DAIRI_CPU_PROFILE=0`.
///
/// Naming and aggregation run on the sampler using its existing handles.
fn cpu_profile_wanted() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::enabled_by_default("DAIRI_CPU_PROFILE"))
}

/// Names in the CPU profile line.
const CPU_PROFILE_TOP: usize = 14;

/// A thread's name (`SetThreadDescription`), or `thread` if it has none.
fn thread_name(handle: &OwnedHandle) -> String {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::System::Threading::GetThreadDescription;
    // SAFETY: the owned handle stays open; the name the system gave is read
    // up to its terminator and freed.
    unsafe {
        let mut text: *mut u16 = std::ptr::null_mut();
        let ok = GetThreadDescription(handle.as_raw_handle(), &mut text) >= 0;
        if !ok || text.is_null() {
            return "thread".to_owned();
        }
        let len = (0..).take_while(|&i| *text.add(i) != 0).count();
        let name = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
        LocalFree(text.cast());
        let name = name.trim();
        if name.is_empty() { "thread".to_owned() } else { name.to_owned() }
    }
}

/// A thread name without its trailing number: the pool it belongs to.
fn pool_of(name: &str) -> &str {
    let cut = name.trim_end_matches(|c: char| c.is_ascii_digit()).trim_end_matches([' ', '-', '_', '#']);
    if cut.is_empty() { name } else { cut }
}

type CpuPools = HashMap<String, (u64, u32)>;

fn record_cpu(pools: &mut CpuPools, name: &str, us: u64) {
    let name = pool_of(name);
    let totals = if let Some(totals) = pools.get_mut(name) {
        totals
    } else {
        // A burst of short-lived, uniquely named threads cannot grow the profile without bound.
        let key = if pools.len() < MOST { name } else { "thread" };
        pools.entry(key.to_owned()).or_default()
    };
    totals.0 += us;
    totals.1 += 1;
}

/// Processor time by pool, most first: the pool's name, microseconds and threads.
fn sorted_pools(pools: &mut CpuPools) -> Vec<(String, u64, u32)> {
    let mut groups: Vec<_> = pools.drain().map(|(name, (us, n))| (name, us, n)).collect();
    groups.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    groups
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::sync::atomic::AtomicBool;

    #[test]
    fn threads_of_one_pool_add_up_under_its_name() {
        let threads = [
            ("worker 0".to_owned(), 4_000),
            ("worker 7".to_owned(), 6_000),
            ("larp-governor".to_owned(), 100),
            ("larp-thin-3".to_owned(), 9_000),
            ("larp-thin-1".to_owned(), 2_000),
        ];
        let mut pools = CpuPools::new();
        for (name, us) in threads {
            record_cpu(&mut pools, &name, us);
        }
        let pools = sorted_pools(&mut pools);
        assert_eq!(pools[0], ("larp-thin".to_owned(), 11_000, 2));
        assert_eq!(pools[1], ("worker".to_owned(), 10_000, 2));
        assert_eq!(pools[2], ("larp-governor".to_owned(), 100, 1));
        assert_eq!(pool_of("7"), "7");
    }

    #[test]
    fn the_calling_threads_name_is_read() {
        std::thread::Builder::new()
            .name("profile-name-check".into())
            .spawn(|| {
                use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadDescription};
                let wide: Vec<u16> = "profile-name-check 3".encode_utf16().chain([0]).collect();
                // SAFETY: the calling thread's pseudo handle; a terminated name.
                unsafe { SetThreadDescription(GetCurrentThread(), wide.as_ptr()) };
                // SAFETY: a plain query of the calling thread.
                let id = unsafe { windows_sys::Win32::System::Threading::GetCurrentThreadId() };
                let thread = ThreadSample::open(id, Class::Background).unwrap();
                assert_eq!(thread_name(&thread.handle), "profile-name-check 3");
            })
            .unwrap()
            .join()
            .unwrap();
    }

    #[test]
    fn a_suspended_thread_has_zero_cpu_and_is_still_registered_as_live() {
        use windows_sys::Win32::Foundation::WAIT_OBJECT_0;
        use windows_sys::Win32::System::Threading::{CREATE_SUSPENDED, CreateThread, ResumeThread, WaitForSingleObject};

        unsafe extern "system" fn finish(_: *mut std::ffi::c_void) -> u32 { 0 }

        let mut id = 0;
        // SAFETY: a native thread with a static entry point and no argument.
        let raw = unsafe {
            CreateThread(std::ptr::null(), 0, Some(finish), std::ptr::null(), CREATE_SUSPENDED, &mut id)
        };
        assert!(!raw.is_null());
        let handle = unsafe { OwnedHandle::from_raw_handle(raw) };
        let mut thread = ThreadSample::new(id, Class::FrameCritical, true, handle);
        let before_resume = thread.last_cpu;
        let was_alive = !thread.exited();
        // SAFETY: the owned handle names the thread just created.
        let (resumed, finished) = unsafe {
            (ResumeThread(raw), WaitForSingleObject(raw, 5000))
        };
        assert_eq!(resumed, 1);
        assert_eq!(finished, WAIT_OBJECT_0);
        assert_eq!(before_resume, Some(0));
        assert!(was_alive);
        assert!(thread.exited());
        thread.read();
        assert!(thread.last_cpu.is_some());
    }

    #[test]
    fn workers_follow_the_processors_the_frame_leaves() {
        // 16 processors, the frame used 6: 10 of a pool of 12 may run.
        assert_eq!(workers_for(16, 6, 12), 10);
        // Never more than the pool, never fewer than one.
        assert_eq!(workers_for(16, 0, 4), 4);
        assert_eq!(workers_for(8, 12, 4), 1);
    }

    #[test]
    fn a_background_worker_waits_only_while_the_frame_is_prepared_and_short_of_processors() {
        // Not preparing: never.
        assert!(!should_yield(false, 0, 8, 9, 1));
        // Preparing, plenty idle, within the allowed: no.
        assert!(!should_yield(true, 60, 4, 0, 4));
        // A deficit of 1.5 processors parks two out of four workers.
        assert!(!should_yield(true, 25, 4, 1, 4));
        assert!(should_yield(true, 25, 4, 2, 4));
        assert!(should_yield(true, 0, 4, 0, 4));
        // Preparing, past the allowed workers: yes.
        assert!(should_yield(true, 60, 4, 4, 4));
    }

    #[test]
    fn overlapping_recording_preparations_keep_the_gate_active_until_the_last_one_ends() {
        let count = AtomicU32::new(0);
        let first = RecordingPrep::begin(&count);
        let second = RecordingPrep::begin(&count);
        drop(first);
        assert_eq!(count.load(SeqCst), 1);
        drop(second);
        assert_eq!(count.load(SeqCst), 0);
    }

    #[test]
    fn one_handoff_cannot_loop_or_wait_for_prep() {
        for keep_waiting in [true, false] {
            let calls = Cell::new(0);
            assert!(!handoff(false, || {
                calls.set(calls.get() + 1);
                assert_eq!(calls.get(), 1);
                keep_waiting
            }));
            assert_eq!(calls.get(), 1);
        }
    }

    #[test]
    #[ignore = "manual handoff benchmark while prep remains busy"]
    fn busy_handoff_cost() {
        for wake in [true, false] {
            let mut samples = [0u128; 256];
            for us in &mut samples {
                let began = Instant::now();
                std::hint::black_box(handoff(wake, || std::hint::black_box(true)));
                *us = began.elapsed().as_nanos();
            }
            samples.sort_unstable();
            eprintln!("wake={wake} n=256 median_ns={} p99_ns={} max_ns={}", samples[128], samples[253], samples[255]);
        }
    }

    #[test]
    fn a_waiter_wakes_when_the_preparing_ends_not_when_its_budget_does() {
        static W: Wake = Wake::new();
        static PREPARING: AtomicBool = AtomicBool::new(true);
        let ender = std::thread::spawn(|| {
            // Until the waiter waits, then end the preparing.
            while W.waiters.load(SeqCst) == 0 {
                std::thread::yield_now();
            }
            std::thread::sleep(Duration::from_millis(5));
            PREPARING.store(false, SeqCst);
            W.ended();
        });
        let began = Instant::now();
        let woken = wait_for_end(&W, Duration::from_secs(10), || PREPARING.load(SeqCst));
        ender.join().unwrap();
        assert!(woken);
        assert!(began.elapsed() < Duration::from_secs(5), "{:?}", began.elapsed());
        assert_eq!(W.waiters.load(SeqCst), 0);
        // Nothing to wait for: back at once, not woken.
        assert!(!wait_for_end(&W, Duration::from_secs(10), || false));
        // Never ended: back at the budget.
        let began = Instant::now();
        assert!(!wait_for_end(&W, Duration::from_millis(20), || true));
        assert!(began.elapsed() >= Duration::from_millis(20));
    }

    #[test]
    fn a_lift_sets_a_low_thread_to_normal_and_back() {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, GetThreadPriority, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
            THREAD_PRIORITY_NORMAL,
        };
        std::thread::spawn(|| unsafe {
            SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
            {
                let _lift = Lift::normal();
                assert_eq!(GetThreadPriority(GetCurrentThread()), THREAD_PRIORITY_NORMAL);
            }
            assert_eq!(GetThreadPriority(GetCurrentThread()), THREAD_PRIORITY_BELOW_NORMAL);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn demand_is_processor_time_over_wall_time_rounded_up() {
        assert_eq!(demand_of(0, 1_000_000), 0);
        assert_eq!(demand_of(1, 1_000_000), 1);
        assert_eq!(demand_of(5_500_000, 1_000_000), 6);
        assert_eq!(demand_of(5, 0), 0);
    }

    #[test]
    fn wake_ended_skips_generation_write_without_waiters_and_never_misses_a_waiter() {
        static W: Wake = Wake::new();
        assert_eq!(W.generation.load(SeqCst), 0);
        W.ended();
        assert_eq!(W.generation.load(SeqCst), 0, "idle ended() must not dirty generation");

        static BUSY: AtomicBool = AtomicBool::new(false);
        for _ in 0..64 {
            BUSY.store(true, SeqCst);
            let before = W.generation.load(SeqCst);
            let ender = std::thread::spawn(|| {
                while W.waiters.load(SeqCst) == 0 {
                    std::thread::yield_now();
                }
                BUSY.store(false, Relaxed);
                W.ended();
            });
            let began = Instant::now();
            let woken = wait_for_end(&W, Duration::from_secs(2), || BUSY.load(Relaxed));
            ender.join().unwrap();
            assert!(woken);
            assert!(W.generation.load(SeqCst) != before);
            assert!(began.elapsed() < Duration::from_secs(1), "{:?}", began.elapsed());
        }
    }
}
