//! Which of the host's processors the title runs on.
//!
//! The console is uniform: eight cores of one kind with two hardware
//! threads each, seven of them the title's, which are the fourteen
//! processors its masks count. The title places its threads by those
//! numbers with `SetThreadGroupAffinity`, its only placement call (the five
//! recording threads share 8 to 12). On the console that only keeps groups
//! of threads apart; it says nothing about which of a host's cores are the
//! better ones, and a host has kinds: cores with a larger shared cache, or
//! cores of a faster class.
//!
//! `LARP_CORES` says what is done:
//! - `fast`, the default: the threads that run the title are bound to the
//!   host's better cores ([`better`]), with the layer's threads that do a
//!   frame's work beside them, and the title's masks are not passed on: the
//!   host's scheduler spreads those threads over those cores. Every other
//!   thread runs on all the processors the process was started with, so
//!   that compiles and writes do not take processors from the title's
//!   threads while the others idle: the layer's pipeline workers, its
//!   writers and watchers, the emulated console units (storage, XMA), and
//!   the host libraries' threads (the host D3D12's, the card driver's, the
//!   host's thread pool). The process itself is not bound: a thread's mask
//!   must lie inside its process's. A new thread starts with its process's
//!   mask, not its creator's (on Windows; Wine's server does the same), so
//!   each thread is bound by itself, before it runs anything of its own:
//!   - the title's main thread first thing (`spawn_main`'s start, [`title_thread`]);
//!   - every thread a title image creates: the title's `CreateThread` is
//!     this module's, which creates it suspended and binds it ([`CreateThread`]);
//!   - the layer's threads that run title code (the task queues' workers,
//!     delayed deliveries and completions, input callbacks, suspend
//!     routines) as each starts ([`title_thread`]);
//!   - the layer's frame threads as each starts (`larp_gpu::on_frame_thread`).
//!
//!   A mask a title image gives a thread with `SetThreadAffinityMask` (the
//!   video library's, for its own threads: one console processor) is not
//!   passed on either ([`SetThreadAffinityMask`]): it would take the thread
//!   off those cores, or put it on one processor of them.
//!
//!   A thread the card driver starts from the host's own side under Proton
//!   is not a Windows thread: it takes its creator's mask (Linux), which is
//!   all of the process's processors unless a bound thread created it. A host
//!   whose cores are all alike to the process binds nothing.
//! - `title`: the process is not bound, and a mask of console processors is
//!   translated: each console processor is one host core, taken in the
//!   host's order, and the thread may run on every hardware thread of the
//!   cores its mask names. (The call as it was put the five recording
//!   threads on two cores and a half on Windows, which numbers a core's two
//!   hardware threads next to each other: the other hardware thread of a
//!   recording thread's core busy for 76 to 84% of its running time, kernel
//!   traces.) A host that cannot give each console processor
//!   a core of its own gets no placement.
//! - `free`: nothing is bound and no mask is passed on.
#![allow(non_snake_case)]
// Title code calls this through its import table, passing pointers the real
// API would trust.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::c_void;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Mutex, OnceLock};

use larp_gpu::governor::{SchedulingEvent, note_scheduling};

use crate::modules::files::host;
use crate::{HleModule, hle_export};

/// `GROUP_AFFINITY`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct GroupAffinity {
    mask: usize,
    group: u16,
    reserved: [u16; 3],
}

/// Processors the console gives a title, numbered from 0.
const CONSOLE_PROCESSORS: usize = 14;

/// Why the host has no core for each console processor.
#[derive(Clone, Copy)]
enum NoCores {
    /// The host would not describe its cores.
    NotTold,
    /// Its processors are in more than one group: a thread's mask names
    /// processors of one group only.
    Groups,
    /// It has this many cores of its fastest kind, fewer than the console
    /// has processors.
    Few(usize),
}

/// The host's cores of its fastest kind in the host's order, as the mask of
/// each core's processors: the first [`CONSOLE_PROCESSORS`] of them, one
/// for each console processor.
fn cores() -> &'static Result<[u64; CONSOLE_PROCESSORS], NoCores> {
    static CORES: OnceLock<Result<[u64; CONSOLE_PROCESSORS], NoCores>> = OnceLock::new();
    CORES.get_or_init(|| {
        let cores = host_cores();
        match &cores {
            Ok(cores) => tracing::info!(
                "thread placement: a console processor is a host core; console processors 0 to {} are the host's \
                 processors {}",
                CONSOLE_PROCESSORS - 1,
                cores.iter().map(|&core| listed(core)).collect::<Vec<_>>().join(", ")
            ),
            Err(why) => tracing::info!(
                "thread placement: the host has no core for each of the console's {CONSOLE_PROCESSORS} processors \
                 ({}); the title's placement of its threads is not passed on",
                match why {
                    NoCores::NotTold => "it would not describe its cores".to_owned(),
                    NoCores::Groups => "its processors are in more than one group".to_owned(),
                    NoCores::Few(cores) => format!("it has {cores} cores of its fastest kind"),
                }
            ),
        }
        cores
    })
}

/// `RelationProcessorCore`.
const CORE: u32 = 0;
/// `RelationCache`.
const CACHE: u32 = 2;

/// The host's description of itself by `relation`
/// (`GetLogicalProcessorInformationEx`): of each entry, its bytes.
fn described(relation: u32) -> Option<Vec<Vec<u8>>> {
    let describe = host!("kernel32.dll", "GetLogicalProcessorInformationEx": extern "system" fn(u32, *mut u8, *mut u32) -> i32);
    let mut len = 0u32;
    describe(relation, std::ptr::null_mut(), &mut len);
    // (In 8-byte words: the entries hold 8-byte masks.)
    let mut words = vec![0u64; (len as usize).div_ceil(8)];
    if len == 0 || describe(relation, words.as_mut_ptr().cast(), &mut len) == 0 {
        return None;
    }
    let bytes: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).take(len as usize).collect();
    let mut entries = Vec::new();
    let mut at = 0;
    while at + 8 <= bytes.len() {
        let size = word(&bytes, at + 4, 4) as usize;
        if size < 8 || at + size > bytes.len() {
            return None;
        }
        if word(&bytes, at, 4) as u32 == relation {
            entries.push(bytes[at..at + size].to_vec());
        }
        at += size;
    }
    Some(entries)
}

/// The `n` bytes of `bytes` at `at` as a number.
fn word(bytes: &[u8], at: usize, n: usize) -> u64 {
    bytes[at..at + n].iter().rev().fold(0u64, |v, &b| v << 8 | u64::from(b))
}

/// The host's cores: of each, its efficiency class and its processors.
fn classed_cores() -> Result<Vec<(u8, u64)>, NoCores> {
    /// A `SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX` of a core with one group:
    /// relationship and size, flags, efficiency class, 20 reserved bytes,
    /// the group count at 30, the group's mask at 32 and its number at 40.
    const ENTRY: usize = 48;
    let mut found = Vec::new();
    for entry in described(CORE).ok_or(NoCores::NotTold)? {
        if entry.len() < ENTRY {
            return Err(NoCores::NotTold);
        }
        if word(&entry, 30, 2) != 1 || word(&entry, 40, 2) != 0 {
            return Err(NoCores::Groups);
        }
        found.push((entry[9], word(&entry, 32, 8)));
    }
    Ok(found)
}

/// The processors under the largest L3 cache(s), restricted to the fastest core class.
///
/// On symmetric multi-CCD CPUs, equally sized L3 domains would otherwise be
/// unioned and disable `fast` placement. Pick the lowest-numbered domain only
/// when it can provide all console processors; otherwise preserve the union.
fn largest_cache_mask(caches: &[(u64, u64)], fast: u64) -> u64 {
    let largest = caches
        .iter()
        .filter(|(_, mask)| *mask & fast != 0)
        .map(|(size, _)| *size)
        .max();
    let Some(largest) = largest else {
        return 0;
    };
    let mut masks: Vec<u64> = caches
        .iter()
        .filter(|(size, mask)| *size == largest && *mask & fast != 0)
        .map(|(_, mask)| *mask & fast)
        .collect();
    masks.sort_unstable();
    masks.dedup();
    masks.sort_unstable_by_key(|mask| mask.trailing_zeros());
    if masks.len() > 1
        && let Some(mask) = masks
            .iter()
            .copied()
            .find(|mask| mask.count_ones() >= CONSOLE_PROCESSORS as u32)
    {
        return mask;
    }
    masks.into_iter().fold(0, |all, mask| all | mask)
}

/// `PROCESSOR_NUMBER` for `SetThreadIdealProcessorEx`.
#[repr(C)]
#[derive(Clone, Copy)]
struct ProcessorNumber {
    group: u16,
    number: u8,
    reserved: u8,
}

/// Pure L3-cache-domain & core-class topology plan derived from
/// `GetLogicalProcessorInformationEx` without mutating host state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct L3TopologyPlan {
    /// Distinct non-empty L3 cache domains within `allowed`, sorted by
    /// descending cache size then lowest processor index.
    pub(crate) domains: Vec<u64>,
    /// Preferred L3 domain for latency-critical GPU relay/submit threads
    /// (`Some(mask)` when >= 2 distinct L3 domains exist; soft ideal-processor hint).
    pub(crate) relay_domain: Option<u64>,
    /// Secondary L3 domain for background workers when >= 2 distinct L3 domains
    /// exist and no dedicated E-cores are present.
    pub(crate) background_domain: Option<u64>,
    /// Hard affinity mask for title & frame threads when cores are asymmetric
    /// or a single CCD holds >= `CONSOLE_PROCESSORS`; `None` on uniform/dual-CCX CPUs.
    pub(crate) hard_bound: Option<u64>,
    /// Dedicated E-core mask on hybrid CPUs (e.g. Intel 12th–15th Gen).
    pub(crate) background_ecores: u64,
}

/// Classifies host cores and L3 cache domains into an [`L3TopologyPlan`].
/// Handles single-L3, dual-CCX (e.g. 2x4C Zen 2), dual-CCD (e.g. 2x8C Zen 3/4/5/X3D),
/// and Intel Hybrid topologies cleanly without ever hard-locking away cores a title needs.
pub(crate) fn l3_topology_plan(cores: &[(u8, u64)], caches: &[(u64, u64)], allowed: u64) -> Option<L3TopologyPlan> {
    if allowed == 0 {
        return None;
    }
    let fastest = cores.iter().map(|core| core.0).max()?;
    let fast = cores
        .iter()
        .filter(|core| core.0 == fastest)
        .fold(0u64, |all, core| all | core.1);
    let fast_allowed = fast & allowed;
    if fast_allowed == 0 {
        return None;
    }

    // Collect distinct non-empty L3 domains overlapping `allowed`.
    let mut ranked: Vec<(u64, u64)> = caches
        .iter()
        .filter_map(|&(size, mask)| {
            let masked = mask & allowed;
            (masked != 0).then_some((size, masked))
        })
        .collect();
    ranked.sort_unstable_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.trailing_zeros().cmp(&b.1.trailing_zeros()))
    });
    let mut domains: Vec<u64> = Vec::new();
    for &(_, mask) in &ranked {
        if !domains.contains(&mask) {
            domains.push(mask);
        }
    }

    let under = largest_cache_mask(caches, fast);
    let preferred = if under & fast != 0 { under & fast } else { fast };
    let wanted = preferred & allowed;
    let hard_bound = if wanted != 0 && wanted != allowed {
        Some(wanted)
    } else {
        None
    };
    let background_ecores = spare_cores(allowed, fast);

    let (relay_domain, background_domain) = if domains.len() >= 2 {
        let primary = domains[0];
        let secondary = domains[1..].iter().copied().fold(0u64, |a, b| a | b);
        (Some(primary), (secondary != 0).then_some(secondary))
    } else {
        (None, None)
    };

    Some(L3TopologyPlan {
        domains,
        relay_domain,
        background_domain,
        hard_bound,
        background_ecores,
    })
}

/// What a thread waiting for another should do next ([`Backoff`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pause {
    /// A pause instruction: the wait is likely a few hundred cycles.
    Spin,
    /// `SwitchToThread`: another ready thread of this processor runs.
    Yield,
    /// A 1 ms kernel sleep: any thread may run, whatever its priority.
    Sleep,
}

/// Pause instructions before a [`Backoff`] yields.
pub const BACKOFF_SPINS: u32 = 64;
/// Yields before a [`Backoff`] sleeps.
pub const BACKOFF_YIELDS: u32 = 32;

/// A bounded spin-then-yield-then-sleep wait (vodka#1889).
///
/// A title thread (normal to above-normal priority, bound to the console's
/// cores) that only spins and yields while it waits for a worker made
/// `THREAD_PRIORITY_BELOW_NORMAL` ([`configure_background_worker`]) can keep
/// that worker off its core: `SwitchToThread` gives the rest of the slice
/// only to a thread ready on the same processor, and the scheduler always
/// prefers the spinner. After [`BACKOFF_SPINS`] spins and
/// [`BACKOFF_YIELDS`] yields the waiter sleeps, so the worker runs and the
/// wait ends; title waits of 15–30 minutes that tripped the watchdog were
/// such a spinner over a worker holding what it waited for.
#[derive(Debug, Default)]
pub struct Backoff {
    rounds: u32,
}

impl Backoff {
    pub const fn new() -> Self {
        Backoff { rounds: 0 }
    }

    /// The next step of the wait.
    pub fn next(&mut self) -> Pause {
        let step = if self.rounds < BACKOFF_SPINS {
            Pause::Spin
        } else if self.rounds < BACKOFF_SPINS + BACKOFF_YIELDS {
            Pause::Yield
        } else {
            Pause::Sleep
        };
        self.rounds = self.rounds.saturating_add(1);
        step
    }

    /// Takes the next step of the wait.
    pub fn pause(&mut self) {
        match self.next() {
            Pause::Spin => std::hint::spin_loop(),
            Pause::Yield => std::thread::yield_now(),
            Pause::Sleep => std::thread::sleep(std::time::Duration::from_millis(1)),
        }
    }

    /// Whether the wait has gone past its spins (for a caller's counts).
    pub fn waited(&self) -> bool {
        self.rounds > 0
    }
}

/// Parses `DAIRI_BG_PRIORITY` (fallback `LARP_BG_PRIORITY`).
/// Defaults to `true` (`THREAD_PRIORITY_BELOW_NORMAL`) so background pipeline
/// compilers and bulk `dstorage` workers never preempt `larp-relay` or title
/// render threads; set `DAIRI_BG_PRIORITY=normal` (or `0`/`off`) to opt out.
pub(crate) fn bg_priority_below_normal(raw: Option<&str>) -> bool {
    !matches!(
        raw.map(|s| s.trim().to_ascii_lowercase()).as_deref(),
        Some("normal" | "0" | "off" | "false" | "no")
    )
}

fn bg_priority_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let raw = std::env::var("DAIRI_BG_PRIORITY")
            .or_else(|_| std::env::var("LARP_BG_PRIORITY"))
            .ok();
        bg_priority_below_normal(raw.as_deref())
    })
}

/// Picks the `slot`-th logical processor bit in `mask` (stepping across even
/// SMT siblings first so multiple threads spread across physical cores in the
/// same L3 domain rather than crowding one core).
fn pick_ideal_cpu(mask: u64, slot: u64) -> Option<u8> {
    if mask == 0 {
        return None;
    }
    let mut primary = [0u8; 64];
    let mut pn = 0usize;
    let mut secondary = [0u8; 64];
    let mut sn = 0usize;
    let mut m = mask;
    while m != 0 {
        let bit = m.trailing_zeros() as u8;
        m &= m - 1;
        if bit % 2 == 0 {
            primary[pn] = bit;
            pn += 1;
        } else {
            secondary[sn] = bit;
            sn += 1;
        }
    }
    let total = pn + sn;
    let idx = (slot as usize) % total;
    Some(if idx < pn { primary[idx] } else { secondary[idx - pn] })
}

static RELAY_L3_MASK: AtomicU64 = AtomicU64::new(0);
static BG_L3_MASK: AtomicU64 = AtomicU64::new(0);
static RELAY_IDEAL_NEXT: AtomicU64 = AtomicU64::new(0);
static BG_IDEAL_NEXT: AtomicU64 = AtomicU64::new(0);

/// Applies a soft `SetThreadIdealProcessorEx` L3-domain hint to `thread`
/// without altering its affinity mask.
fn set_ideal_processor_hint(thread: *mut c_void, mask: u64, counter: &AtomicU64) -> Option<u8> {
    let slot = counter.fetch_add(1, Relaxed);
    let cpu = pick_ideal_cpu(mask, slot)?;
    let ideal = ProcessorNumber {
        group: 0,
        number: cpu,
        reserved: 0,
    };
    let set = host!("kernel32.dll", "SetThreadIdealProcessorEx": extern "system" fn(*mut c_void, *const ProcessorNumber, *mut ProcessorNumber) -> i32);
    if set(thread, &ideal, std::ptr::null_mut()) != 0 {
        note_scheduling(if std::ptr::eq(counter, &BG_IDEAL_NEXT) {
            SchedulingEvent::BackgroundHint
        } else {
            SchedulingEvent::FrameHint
        });
        Some(cpu)
    } else {
        None
    }
}

/// Reads host core + L3 cache topology once.
fn topology_plan() -> Option<&'static L3TopologyPlan> {
    static PLAN: OnceLock<Option<L3TopologyPlan>> = OnceLock::new();
    PLAN.get_or_init(|| {
        /// A cache's entry: its level at 8, its size at 12, its processors'
        /// mask at 40 and their group at 48.
        const ENTRY: usize = 56;
        let process = host!("kernel32.dll", "GetCurrentProcess": extern "system" fn() -> *mut c_void)();
        let get = host!("kernel32.dll", "GetProcessAffinityMask": extern "system" fn(*mut c_void, *mut usize, *mut usize) -> i32);
        let (mut allowed, mut system) = (0usize, 0usize);
        if get(process, &mut allowed, &mut system) == 0 {
            tracing::warn!("thread placement: the host would not say the process's processors; nothing is bound");
            return None;
        }
        let Ok(cores) = classed_cores() else {
            tracing::info!("thread placement: the host does not describe its cores in one group; nothing is bound");
            return None;
        };
        let caches: Vec<(u64, u64)> = described(CACHE)
            .unwrap_or_default()
            .iter()
            .filter(|entry| entry.len() >= ENTRY && entry[8] == 3 && word(entry, 48, 2) == 0)
            .map(|entry| (word(entry, 12, 4), word(entry, 40, 8)))
            .collect();
        l3_topology_plan(&cores, &caches, allowed as u64)
    })
    .as_ref()
}

/// What `LARP_CORES` asks for (the module's text).
#[derive(Clone, Copy, PartialEq)]
enum Mode {
    Fast,
    Title,
    Free,
}

/// The mode, read when first asked ([`start`]).
fn mode() -> Mode {
    static MODE: OnceLock<Mode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let mode = match std::env::var("LARP_CORES").as_deref().map(str::trim) {
            Ok("title") => Mode::Title,
            Ok("free") => Mode::Free,
            Ok("fast") | Err(_) => Mode::Fast,
            Ok(other) => {
                tracing::warn!("thread placement: LARP_CORES={other} is none of fast, title and free; fast is used");
                Mode::Fast
            }
        };
        if mode == Mode::Free {
            tracing::info!("thread placement: LARP_CORES=free; nothing is bound");
        }
        mode
    })
}

/// Reads the mode and host L3/core topology, registering frame-thread L3
/// placement and background-worker isolation hooks before any title code runs.
pub fn start() {
    let bound = bound_to();
    if let Some(mask) = bound {
        larp_gpu::set_frame_threads(mask.count_ones() as usize);
    }
    if bound.is_some() || RELAY_L3_MASK.load(Relaxed) != 0 {
        larp_gpu::on_frame_thread(frame_thread);
    }
    if bound.is_some() || RELAY_L3_MASK.load(Relaxed) != 0 || mmcss_enabled() {
        larp_gpu::on_latency_critical_thread(latency_critical_thread);
    }
    if let Some(plan) = topology_plan() {
        let physical_cores = classed_cores().map_or(0, |c| c.len());
        let logical_threads = plan
            .domains
            .iter()
            .fold(0u64, |acc, &m| acc | m)
            .count_ones() as usize;
        let logical_threads = logical_threads.max(
            std::thread::available_parallelism().map_or(8, |n| n.get()),
        );
        larp_gpu::set_cpu_topology(larp_gpu::CpuTopology {
            physical_cores: if physical_cores > 0 { physical_cores } else { (logical_threads / 2).max(1) },
            logical_threads,
            l3_domains: plan.domains.len().max(1),
            ecores: plan.background_ecores.count_ones() as usize,
        });
    }
    if background_ecores_mask().is_some() || BG_L3_MASK.load(Relaxed) != 0 || bg_priority_enabled() {
        larp_gpu::on_background_thread(configure_background_worker);
    }
    #[cfg(feature = "diagnostics")]
    if bound.is_some() {
        larp_gpu::on_report(report);
    }
}

static BACKGROUND_MASK: AtomicU64 = AtomicU64::new(0);
fn spare_cores(allowed: u64, fast: u64) -> u64 {
    let slow = allowed & !fast;
    if slow.count_ones() >= 4 && (allowed & fast).count_ones() >= 4 { slow } else { 0 }
}

fn background_ecores_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        !matches!(
            std::env::var("LARP_BG_ECORES").ok().as_deref().map(str::trim),
            Some("0" | "off" | "false" | "OFF" | "FALSE")
        )
    })
}

fn background_ecores_mask() -> Option<usize> {
    if !background_ecores_enabled() {
        return None;
    }
    let bg = BACKGROUND_MASK.load(Relaxed);
    if bg.count_ones() >= 4 {
        Some(bg as usize)
    } else {
        None
    }
}

/// Number of background E-cores available for offload (0 when disabled or non-hybrid).
pub(crate) fn background_ecores_count() -> usize {
    background_ecores_mask().map_or(0, |m| m.count_ones() as usize)
}

/// Isolates (`isolate = true`) or restores (`false`) the current background
/// worker thread (in-world pipeline compilers, bulk `dstorage` workers):
/// 1) On Intel Hybrid CPUs, binds to E-cores (`LARP_BG_ECORES=1`).
/// 2) On multi-CCX / multi-CCD CPUs without E-cores, sets a soft ideal-processor
///    hint onto the secondary L3 domain (without locking affinity).
/// 3) Lowers thread priority to `THREAD_PRIORITY_BELOW_NORMAL` (opt-out via
///    `DAIRI_BG_PRIORITY=normal`) so background jobs never preempt `larp-relay`
///    or title render threads.
pub(crate) fn configure_background_worker(isolate: bool) {
    configure_worker_priority(isolate);
}

/// Dedicated writer only. Never lower the priority of a demand read.
pub(crate) fn configure_writer_thread() {
    configure_worker_priority(true);
    if larp_gpu::env_var("DAIRI_BG_IO").is_ok_and(|v| v == "1") {
        const THREAD_MODE_BACKGROUND_BEGIN: i32 = 0x00010000;
        let set = host!("kernel32.dll", "SetThreadPriority": extern "system" fn(*mut c_void, i32) -> i32);
        if set(current_thread(), THREAD_MODE_BACKGROUND_BEGIN) != 0 {
            note_scheduling(SchedulingEvent::BackgroundIo);
        }
    }
}

fn configure_worker_priority(isolate: bool) {
    bind_background_ecores(isolate);
    if isolate {
        let bg_l3 = BG_L3_MASK.load(Relaxed);
        if bg_l3 != 0 && background_ecores_mask().is_none() {
            let _ = set_ideal_processor_hint(current_thread(), bg_l3, &BG_IDEAL_NEXT);
        }
    }
    if bg_priority_enabled() {
        const THREAD_PRIORITY_BELOW_NORMAL: i32 = -1;
        const THREAD_PRIORITY_NORMAL: i32 = 0;
        let set_prio = host!("kernel32.dll", "SetThreadPriority": extern "system" fn(*mut c_void, i32) -> i32);
        let _ = set_prio(
            current_thread(),
            if isolate { THREAD_PRIORITY_BELOW_NORMAL } else { THREAD_PRIORITY_NORMAL },
        );
    }
}

/// The thread priority of an isolated background worker: BELOW_NORMAL, or
/// for `urgent` work (a DirectStorage read the title is blocked on)
/// ABOVE_NORMAL when it `holds` one of the places above the title's threads
/// ([`above_places`]), else NORMAL.
fn background_priority(urgent: bool, holds: bool) -> i32 {
    const THREAD_PRIORITY_BELOW_NORMAL: i32 = -1;
    const THREAD_PRIORITY_NORMAL: i32 = 0;
    const THREAD_PRIORITY_ABOVE_NORMAL: i32 = 1;
    match (urgent, holds) {
        (false, _) => THREAD_PRIORITY_BELOW_NORMAL,
        (true, false) => THREAD_PRIORITY_NORMAL,
        (true, true) => THREAD_PRIORITY_ABOVE_NORMAL,
    }
}

/// How many workers may serve a blocked read above the title's NORMAL
/// threads at once: a quarter of the logical processors, at least two.
///
/// **Why.** A read the title is blocked on is the title's critical path:
/// its thread sleeps until the bytes land. At NORMAL such a read took its
/// turn among up to 37 ready threads of the process (the v2.3.0 watcher),
/// so the waits for a worker reached 573 ms and one read 2,003 ms while the
/// world stood still. ABOVE_NORMAL lets the decode preempt; the bound keeps
/// a burst of blocked reads from taking every core from the frame. 0 (by
/// `DAIRI_BLOCKED_READS=normal`) keeps v2.3.0's NORMAL.
pub(crate) fn above_places(logical: usize, raw: Option<&str>) -> usize {
    if matches!(raw.map(|s| s.trim().to_ascii_lowercase()).as_deref(), Some("normal" | "0" | "off")) {
        return 0;
    }
    (logical / 4).max(2)
}

fn above_cap() -> usize {
    static CAP: OnceLock<usize> = OnceLock::new();
    *CAP.get_or_init(|| {
        let logical = std::thread::available_parallelism().map_or(8, |n| n.get());
        let raw = std::env::var("DAIRI_BLOCKED_READS").ok();
        let cap = above_places(logical, raw.as_deref());
        tracing::info!(places = cap, logical, "dstorage: reads the title is blocked on run above its threads (DAIRI_BLOCKED_READS=normal: at NORMAL)");
        cap
    })
}

/// Places above the title's threads held now ([`above_places`]).
static ABOVE_HELD: AtomicU64 = AtomicU64::new(0);

/// Takes a place of `cap` from `held`, if one is free.
pub(crate) fn take_place(held: &AtomicU64, cap: usize) -> bool {
    held.fetch_update(Relaxed, Relaxed, |n| (n < cap as u64).then_some(n + 1)).is_ok()
}

/// What a DirectStorage worker asks of [`set_background_urgent`], if
/// anything: when `starting`, idle (`job` none) or about to run a read
/// (`job`: whether the title is blocked on it).
///
/// A worker kept for blocked reads (`reserved`) is urgent from its start
/// and stays so while idle: it runs only blocked reads, and one woken at
/// BELOW_NORMAL took its turn behind the title's NORMAL threads (up to 37
/// ready in a playtest) before it could raise itself; that wait was what
/// the 573 ms waits for a worker measured. Its place above the title's
/// threads counts against the same [`above_places`] bound. Any other
/// worker is raised only for a blocked read and gives its place back when
/// idle.
pub(crate) fn worker_urgency(reserved: bool, job: Option<bool>, starting: bool) -> Option<bool> {
    match (job, starting) {
        (Some(blocked), _) => Some(reserved || blocked),
        (None, true) => reserved.then_some(true),
        (None, false) => (!reserved).then_some(false),
    }
}

/// A worker's urgency: whether its work is urgent and whether it holds a
/// place above the title's threads.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Urgency {
    pub urgent: bool,
    pub holds: bool,
}

/// The next [`Urgency`] for `urgent` work from `was`: an urgent worker
/// keeps its place or takes one of `cap` from `held` if one is free; one
/// no longer urgent gives its place back.
pub(crate) fn urgency_step(was: Urgency, urgent: bool, held: &AtomicU64, cap: usize) -> Urgency {
    let holds = urgent && (was.holds || take_place(held, cap));
    if was.holds && !holds {
        held.fetch_sub(1, Relaxed);
    }
    Urgency { urgent, holds }
}

/// Raises the current isolated background worker for `urgent` work
/// ([`background_priority`]: ABOVE_NORMAL while a place is free, else
/// NORMAL), or lowers it back to BELOW_NORMAL
/// ([`configure_background_worker`]), only when that changes and
/// background priorities are on (`DAIRI_BG_PRIORITY`). Returns whether a
/// change was asked of the system.
pub(crate) fn set_background_urgent(urgent: bool) -> bool {
    thread_local! {
        static NOW: std::cell::Cell<Urgency> = const { std::cell::Cell::new(Urgency { urgent: false, holds: false }) };
    }
    if !bg_priority_enabled() {
        return false;
    }
    let was = NOW.get();
    let next = urgency_step(was, urgent, &ABOVE_HELD, above_cap());
    if next == was {
        return false;
    }
    NOW.set(next);
    let set_prio = host!("kernel32.dll", "SetThreadPriority": extern "system" fn(*mut c_void, i32) -> i32);
    let _ = set_prio(current_thread(), background_priority(next.urgent, next.holds));
    true
}

#[cfg(test)]
mod urgent_tests {
    use super::*;

    #[test]
    fn blocked_reads_run_above_normal_while_a_place_is_free() {
        assert_eq!(background_priority(true, true), 1);
        assert_eq!(background_priority(true, false), 0);
        assert_eq!(background_priority(false, true), -1);
        assert_eq!(background_priority(false, false), -1);
    }

    #[test]
    fn a_quarter_of_the_processors_at_least_two_may_run_above() {
        assert_eq!(above_places(16, None), 4);
        assert_eq!(above_places(32, None), 8);
        assert_eq!(above_places(4, None), 2);
        assert_eq!(above_places(16, Some(" Normal ")), 0);
        assert_eq!(above_places(16, Some("0")), 0);
    }

    #[test]
    fn places_are_never_taken_past_the_cap() {
        let held = AtomicU64::new(0);
        assert!(take_place(&held, 2));
        assert!(take_place(&held, 2));
        assert!(!take_place(&held, 2));
        held.fetch_sub(1, Relaxed);
        assert!(take_place(&held, 2));
        assert!(!take_place(&AtomicU64::new(0), 0));
    }

    #[test]
    fn kept_workers_wait_above_the_title_and_stay_within_the_bound() {
        // Started, a kept worker asks to be urgent; idle it asks nothing
        // (it keeps its place); any other worker idles at BELOW_NORMAL.
        assert_eq!(worker_urgency(true, None, true), Some(true));
        assert_eq!(worker_urgency(true, None, false), None);
        assert_eq!(worker_urgency(false, None, true), None);
        assert_eq!(worker_urgency(false, None, false), Some(false));
        assert_eq!(worker_urgency(false, Some(true), false), Some(true));
        assert_eq!(worker_urgency(false, Some(false), false), Some(false));
        assert_eq!(worker_urgency(true, Some(true), false), Some(true));

        // 12 workers, 2 kept, 3 places (a 12-processor PC), every worker
        // driven through starts, idles and reads as the pool runs them.
        let (cap, held) = (3usize, AtomicU64::new(0));
        let kept = |i: usize| i >= 10;
        let mut now = [Urgency::default(); 12];
        let ask = |i: usize, job: Option<bool>, starting: bool, now: &mut [Urgency; 12]| {
            if let Some(urgent) = worker_urgency(kept(i), job, starting) {
                now[i] = urgency_step(now[i], urgent, &held, cap);
            }
        };
        for i in 0..12 {
            ask(i, None, true, &mut now);
        }
        // Both kept workers hold a place before any read arrives...
        assert!(now[10].holds && now[11].holds);
        assert_eq!(held.load(Relaxed), 2);
        let mut seed = 0x2545_f491_u64;
        for _ in 0..10_000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let i = (seed % 12) as usize;
            let job = match (seed >> 8) % 3 {
                0 => None,
                1 => Some(true),
                _ => Some(kept(i)),
            };
            ask(i, job, false, &mut now);
            // ...never more places are held than the bound, each counted once...
            let holders = now.iter().filter(|u| u.holds).count() as u64;
            assert_eq!(held.load(Relaxed), holders);
            assert!(holders <= cap as u64);
            // ...and a kept worker, once above, stays above while idle.
            assert!(now[10].holds && now[11].holds);
        }
        // More kept workers than places: the rest wait at NORMAL, not below.
        let (held, cap) = (AtomicU64::new(0), 1);
        let a = urgency_step(Urgency::default(), true, &held, cap);
        let b = urgency_step(Urgency::default(), true, &held, cap);
        assert_eq!((background_priority(a.urgent, a.holds), background_priority(b.urgent, b.holds)), (1, 0));
    }
}

/// Binds (`ecores_only = true`) or unbinds (`false`) the current background worker
/// thread onto non-frame E-cores so background decompression/compiles never preempt
/// P-core title/render threads on hybrid CPUs (e.g. i5-14600KF 6P+8E).
pub(crate) fn bind_background_ecores(ecores_only: bool) {
    let Some(bg_mask) = background_ecores_mask() else { return };
    set_background_affinity(ecores_only.then_some(bg_mask));
}

pub(crate) fn storage_placement_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| larp_gpu::enabled_by_default("DAIRI_DSTORAGE_BACKGROUND_CORES"))
}

/// Bulk storage uses the background domain on uniform multi-L3 CPUs too.
/// A demand read can use the worker's original processors.
pub(crate) fn place_storage_worker(blocked: bool) {
    let mask = if blocked {
        None
    } else {
        background_ecores_mask().or_else(|| {
            let mask = BG_L3_MASK.load(Relaxed) as usize;
            (mask != 0).then_some(mask)
        })
    };
    set_background_affinity(mask);
}

fn current_group_affinity(thread: *mut c_void) -> Option<GroupAffinity> {
    let get = host!("kernel32.dll", "GetThreadGroupAffinity": extern "system" fn(*mut c_void, *mut GroupAffinity) -> i32);
    let mut affinity = GroupAffinity { mask: 0, group: 0, reserved: [0; 3] };
    (get(thread, &mut affinity) != 0).then_some(affinity)
}

fn set_background_affinity(mask: Option<usize>) {
    thread_local! { static OLD: std::cell::Cell<usize> = const { std::cell::Cell::new(0) }; }
    let previous = OLD.get();
    if mask.is_some() == (previous != 0) {
        return;
    }
    let thread = current_thread();
    let target = if let Some(mask) = mask {
        let Some(current) = current_group_affinity(thread).filter(|current| current.group == 0) else {
            return;
        };
        let allowed = current.mask & mask;
        if allowed == 0 || allowed == current.mask {
            return;
        }
        allowed
    } else {
        previous
    };
    let set = host!("kernel32.dll", "SetThreadAffinityMask": extern "system" fn(*mut c_void, usize) -> usize);
    let old = set(thread, target);
    if old == 0 {
        tracing::debug!("thread placement: background affinity request declined");
        return;
    }
    OLD.set(if mask.is_some() { old } else { 0 });
    if mask.is_some() {
        let mask = target as u64;
        static LOGGED: AtomicU64 = AtomicU64::new(0);
        if LOGGED.fetch_or(mask, Relaxed) & mask != mask {
            tracing::info!(processors = listed(mask), "thread placement: background affinity applied");
        }
    }
}

/// The processors the title's threads and the layer's frame threads are
/// bound to (the module's text): in [`Mode::Fast`] the host's better cores
/// within the process's processors, where they are fewer than those;
/// otherwise none, and nothing is bound.
fn bound_to() -> Option<usize> {
    static BOUND: OnceLock<Option<usize>> = OnceLock::new();
    *BOUND.get_or_init(|| if mode() == Mode::Fast { chosen() } else { None })
}

fn chosen() -> Option<usize> {
    let plan = topology_plan()?;
    BACKGROUND_MASK.store(plan.background_ecores, Relaxed);
    if let Some(relay) = plan.relay_domain {
        RELAY_L3_MASK.store(relay, Relaxed);
    }
    if let Some(bg) = plan.background_domain {
        BG_L3_MASK.store(bg, Relaxed);
    }
    let Some(wanted) = plan.hard_bound else {
        if let (Some(relay), Some(bg)) = (plan.relay_domain, plan.background_domain) {
            tracing::info!(
                domains = plan.domains.len(),
                relay_l3 = listed(relay),
                background_l3 = listed(bg),
                bg_below_normal = bg_priority_enabled(),
                "thread placement: detected multi-CCX L3 domains on uniform cores; using soft ideal-processor L3 hints without hard affinity lock"
            );
        } else {
            let all = plan.domains.first().copied().unwrap_or(0);
            tracing::info!(
                processors = listed(all),
                bg_below_normal = bg_priority_enabled(),
                "thread placement: single L3 uniform cores; no hard affinity lock (background priority isolation active)"
            );
        }
        return None;
    };
    tracing::info!(
        bound = listed(wanted),
        domains = plan.domains.len(),
        background = ?background_ecores_mask().map(|m| listed(m as u64)),
        bg_l3 = ?plan.background_domain.map(listed),
        bg_below_normal = bg_priority_enabled(),
        "thread placement: selected title and background processors"
    );
    Some(wanted as usize)
}

/// Whose a bound thread is.
#[derive(Clone, Copy)]
enum Side {
    Title,
    Layer,
}

/// Threads bound so far: the title's, the layer's frame threads; and binds
/// the host refused.
static BOUND_THREADS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

/// Binds `thread` to [`bound_to`]'s processors, if any.
fn bind(thread: *mut c_void, side: Side) {
    let Some(mask) = bound_to() else { return };
    let set = host!("kernel32.dll", "SetThreadAffinityMask": extern "system" fn(*mut c_void, usize) -> usize);
    if set(thread, mask) == 0 {
        if BOUND_THREADS[2].fetch_add(1, Relaxed) == 0 {
            tracing::warn!(
                error = %std::io::Error::last_os_error(),
                "thread placement: the host refused to bind a thread; it runs on all of the process's processors"
            );
        }
        return;
    }
    BOUND_THREADS[side as usize].fetch_add(1, Relaxed);
}

fn current_thread() -> *mut c_void {
    host!("kernel32.dll", "GetCurrentThread": extern "system" fn() -> *mut c_void)()
}

/// Binds the calling thread, one that runs title code, where the title's
/// threads run and sets the console's floating-point mode. Called first by such a thread.
pub fn title_thread() {
    console_float_mode();
    bind(current_thread(), Side::Title);
}

/// The image entry thread is created by the loader, outside the title CreateThread hook.
pub fn main_title_thread() {
    title_thread();
    // SAFETY: the calling thread pseudo-handle remains valid for the governor to duplicate.
    let thread = unsafe { std::os::windows::io::BorrowedHandle::borrow_raw(current_thread()) };
    larp_gpu::governor::note_title_thread(thread);
}

/// MXCSR's flush-to-zero (results) and denormals-are-zero (inputs) bits.
#[cfg(target_arch = "x86_64")]
const FTZ_DAZ: u32 = 0x8000 | 0x0040;

/// Whether title threads get [`FTZ_DAZ`]: on unless `LARP_DENORMALS=keep`.
fn flush_denormals() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let keep = std::env::var("LARP_DENORMALS").is_ok_and(|v| v.trim().eq_ignore_ascii_case("keep"));
        tracing::info!(
            flush = !keep,
            "title threads: denormal floats flushed to zero as on the console (LARP_DENORMALS=keep turns it off)"
        );
        !keep
    })
}

/// Enables the console's denormal handling to avoid slow subnormal arithmetic
/// in the title's mixer and the XMA decoder.
pub(crate) fn console_float_mode() {
    if !flush_denormals() {
        return;
    }
    #[cfg(target_arch = "x86_64")]
    {
        let mut csr = 0u32;
        // SAFETY: reads and writes this thread's SSE control word; only the
        // two denormal bits change.
        unsafe {
            std::arch::asm!("stmxcsr [{}]", in(reg) &raw mut csr, options(nostack));
            csr |= FTZ_DAZ;
            std::arch::asm!("ldmxcsr [{}]", in(reg) &raw const csr, options(nostack));
        }
    }
}

/// A title thread's start routine and its parameter, for [`title_start`].
struct Start {
    start: extern "system" fn(*mut c_void) -> u32,
    parameter: *mut c_void,
}

/// Where a title image's new thread starts: the console's floating point
/// mode first, then the title's own start routine.
extern "system" fn title_start(start: *mut c_void) -> u32 {
    // SAFETY: made by `CreateThread` below with `Box::into_raw`, for this
    // thread alone.
    let Start { start, parameter } = *unsafe { Box::from_raw(start.cast::<Start>()) };
    console_float_mode();
    start(parameter)
}

fn high_res_timer_requested(override_raw: Option<&str>) -> bool {
    !matches!(
        override_raw.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "off" | "false" | "no")
    )
}

fn mmcss_requested(override_raw: Option<&str>) -> bool {
    !matches!(
        override_raw.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("0" | "off" | "false" | "no")
    )
}

fn mmcss_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let raw = std::env::var("DAIRI_MMCSS")
            .or_else(|_| std::env::var("LARP_MMCSS"))
            .ok();
        mmcss_requested(raw.as_deref())
    })
}

/// One outstanding request across all presentation windows. Window focus may
/// move directly between two of them before a delayed loss message arrives.
#[derive(Default)]
struct FocusTimer {
    sessions: usize,
    owner: Option<usize>,
}

impl FocusTimer {
    fn change(
        &mut self,
        hwnd: usize,
        focused: bool,
        begin: fn() -> bool,
        end: fn() -> bool,
    ) {
        if self.sessions == 0 || hwnd == 0 {
            return;
        }
        if focused {
            if self.owner.is_some() || begin() {
                self.owner = Some(hwnd);
            }
        } else if self.owner == Some(hwnd) && end() {
            self.owner = None;
        }
    }

    fn close(&mut self, end: fn() -> bool) {
        self.sessions = self.sessions.saturating_sub(1);
        if self.sessions == 0 && self.owner.is_some() && end() {
            self.owner = None;
        }
    }
}

static TIMER: Mutex<FocusTimer> = Mutex::new(FocusTimer { sessions: 0, owner: None });

fn begin_period() -> bool {
    // SAFETY: scalar duration in milliseconds. The TIMER mutex serializes
    // this request and the matching release. Neither call stores pointers.
    let ok = unsafe { windows_sys::Win32::Media::timeBeginPeriod(1) } == 0;
    if ok {
        note_scheduling(SchedulingEvent::TimerBegin);
    }
    ok
}

fn end_period() -> bool {
    // SAFETY: one outstanding 1 ms request tracked by TIMER. The scalar
    // argument exactly matches begin_period, no callback or data outlives it.
    let ok = unsafe { windows_sys::Win32::Media::timeEndPeriod(1) } == 0;
    if ok {
        note_scheduling(SchedulingEvent::TimerEnd);
    }
    ok
}

/// Arms focus messages for this session. No timer request until WM_SETFOCUS.
#[must_use]
pub struct HighResTimerGuard(bool);

impl Drop for HighResTimerGuard {
    fn drop(&mut self) {
        if self.0 {
            TIMER.lock().unwrap_or_else(|e| e.into_inner()).close(end_period);
        }
    }
}

pub fn acquire_high_res_timer() -> HighResTimerGuard {
    let raw = larp_gpu::env_var("DAIRI_HIGH_RES_TIMER").ok();
    let enabled = high_res_timer_requested(raw.as_deref().map(larp_gpu::env_value_unquoted));
    if enabled {
        TIMER.lock().unwrap_or_else(|e| e.into_inner()).sessions += 1;
        larp_gpu::governor::on_window_focus(|hwnd, focused| {
            TIMER.lock().unwrap_or_else(|e| e.into_inner()).change(hwnd, focused, begin_period, end_period);
        });
    }
    tracing::info!(enabled, "timing: request 1 ms only while the window has focus");
    HighResTimerGuard(enabled)
}

struct MmcssApi {
    set: extern "system" fn(*const u16, *mut u32) -> *mut c_void,
    revert: Option<extern "system" fn(*mut c_void) -> i32>,
}

fn mmcss_api() -> Option<&'static MmcssApi> {
    static API: OnceLock<Option<MmcssApi>> = OnceLock::new();
    API.get_or_init(|| {
        let load_lib = host!("kernel32.dll", "LoadLibraryA": extern "system" fn(*const i8) -> *mut c_void);
        let get_proc = host!("kernel32.dll", "GetProcAddress": extern "system" fn(*mut c_void, *const i8) -> *const c_void);
        let module = load_lib(c"avrt.dll".as_ptr());
        if module.is_null() {
            return None;
        }
        let set_ptr = get_proc(module, c"AvSetMmThreadCharacteristicsW".as_ptr());
        if set_ptr.is_null() {
            return None;
        }
        let revert_ptr = get_proc(module, c"AvRevertMmThreadCharacteristics".as_ptr());
        // SAFETY: `avrt.dll` exports `AvSetMmThreadCharacteristicsW` and `AvRevertMmThreadCharacteristics` with stdcall ABI.
        let set: extern "system" fn(*const u16, *mut u32) -> *mut c_void = unsafe { std::mem::transmute(set_ptr) };
        let revert = (!revert_ptr.is_null()).then(|| unsafe { std::mem::transmute(revert_ptr) });
        Some(MmcssApi { set, revert })
    })
    .as_ref()
}

struct MmcssThreadGuard {
    handle: *mut c_void,
    revert: Option<extern "system" fn(*mut c_void) -> i32>,
}

impl Drop for MmcssThreadGuard {
    fn drop(&mut self) {
        if !self.handle.is_null()
            && let Some(revert) = self.revert
        {
            let _ = revert(self.handle);
        }
    }
}

/// Registers the calling latency-critical GPU relay/present thread with Windows
/// MMCSS (`"Games"` task profile) using dynamic `avrt.dll` resolution with
/// graceful fallback and automatic cleanup on thread exit.
fn register_mmcss_games_thread() {
    if !mmcss_enabled() {
        return;
    }
    thread_local! {
        static MMCSS_GUARD: std::cell::RefCell<Option<MmcssThreadGuard>> = const { std::cell::RefCell::new(None) };
    }
    let _ = MMCSS_GUARD.try_with(|slot| {
        let mut guard = slot.borrow_mut();
        if guard.is_some() {
            return;
        }
        let Some(api) = mmcss_api() else {
            return;
        };
        const GAMES_UTF16: [u16; 6] = [b'G' as u16, b'a' as u16, b'm' as u16, b'e' as u16, b's' as u16, 0];
        let mut task_index: u32 = 0;
        let handle = (api.set)(GAMES_UTF16.as_ptr(), &raw mut task_index);
        if !handle.is_null() {
            static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
            if !LOGGED.swap(true, Relaxed) {
                tracing::info!(
                    task_index,
                    "thread placement: registered GPU relay/present thread with Windows MMCSS (\"Games\")"
                );
            }
            note_scheduling(SchedulingEvent::Games);
            *guard = Some(MmcssThreadGuard { handle, revert: api.revert });
        }
    });
}

/// Places a layer frame worker thread (`larp_gpu::on_frame_thread`): applies
/// hard binding when configured and, on multi-CCX CPUs, sets a soft
/// `SetThreadIdealProcessorEx` preference on the primary L3 domain.
fn frame_thread() {
    let thread = current_thread();
    bind(thread, Side::Layer);
    let relay_l3 = RELAY_L3_MASK.load(Relaxed);
    if relay_l3 != 0 {
        let _ = set_ideal_processor_hint(thread, relay_l3, &RELAY_IDEAL_NEXT);
    }
}

/// Places a latency-critical GPU relay/lander/submit-ahead thread: applies
/// L3/affinity placement via [`frame_thread`] AND registers Windows MMCSS
/// (`"Games"` task profile) on both single-L3 and multi-CCX CPUs.
fn latency_critical_thread() {
    frame_thread();
    register_mmcss_games_thread();
}

/// The report's line, when threads were bound since the last one.
#[cfg(feature = "diagnostics")]
fn report() {
    static SAID: Mutex<[u64; 3]> = Mutex::new([0; 3]);
    let now: [u64; 3] = std::array::from_fn(|i| BOUND_THREADS[i].load(Relaxed));
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if *said == now {
        return;
    }
    *said = now;
    tracing::debug!(
        "thread placement: bound to the better cores so far: {} title threads, {} of the layer's frame threads; \
         {} binds refused",
        now[0],
        now[1],
        now[2]
    );
}

/// `CREATE_SUSPENDED`.
const CREATE_SUSPENDED: u32 = 4;

/// A title image's new thread, bound where the title's threads run (the
/// module's text) before it runs: created suspended, bound, then let go
/// unless the title asked for it suspended.
pub extern "system" fn CreateThread(
    attributes: *const c_void,
    stack: usize,
    start: *const c_void,
    parameter: *mut c_void,
    flags: u32,
    id: *mut u32,
) -> *mut c_void {
    let create = host!("kernel32.dll", "CreateThread": extern "system" fn(*const c_void, usize, *const c_void, *mut c_void, u32, *mut u32) -> *mut c_void);
    let (start, parameter, wrapped) = if !start.is_null() && flush_denormals() {
        // SAFETY: the title passes a thread start routine with this signature.
        let routine = unsafe { std::mem::transmute::<*const c_void, extern "system" fn(*mut c_void) -> u32>(start) };
        let wrapped = Box::into_raw(Box::new(Start { start: routine, parameter }));
        (title_start as *const c_void, wrapped.cast::<c_void>(), Some(wrapped))
    } else {
        (start, parameter, None)
    };
    let bind_before_start = bound_to().is_some();
    let host_flags = if bind_before_start { flags | CREATE_SUSPENDED } else { flags };
    let thread = create(attributes, stack, start, parameter, host_flags, id);
    if !thread.is_null() {
        // Frame-critical to the CPU governor, and named \"title\" in the
        // hitch lines when the title gives it no name.
        use std::os::windows::io::BorrowedHandle;
        // SAFETY: CreateThread succeeded and the caller still owns the handle.
        larp_gpu::governor::note_title_thread(unsafe { BorrowedHandle::borrow_raw(thread) });
    }
    if thread.is_null() {
        if let Some(wrapped) = wrapped {
            // SAFETY: Windows did not create a thread to take ownership.
            drop(unsafe { Box::from_raw(wrapped) });
        }
    } else if bind_before_start {
        bind(thread, Side::Title);
        if flags & CREATE_SUSPENDED == 0 {
            host!("kernel32.dll", "ResumeThread": extern "system" fn(*mut c_void) -> u32)(thread);
        }
    }
    thread
}

/// A title image's mask for a thread: in [`Mode::Fast`] not passed on (the
/// module's text; the answer is the mask the thread is taken to have, the
/// better cores); in the other modes the host's call as it is.
pub extern "system" fn SetThreadAffinityMask(thread: *mut c_void, mask: usize) -> usize {
    static SAID: std::sync::Once = std::sync::Once::new();
    match bound_to() {
        Some(bound) => {
            SAID.call_once(|| {
                tracing::debug!(
                    asked = listed(mask as u64),
                    "thread placement: a title image places a thread with SetThreadAffinityMask; not passed on"
                )
            });
            bound
        }
        None => host!("kernel32.dll", "SetThreadAffinityMask": extern "system" fn(*mut c_void, usize) -> usize)(thread, mask),
    }
}

fn host_cores() -> Result<[u64; CONSOLE_PROCESSORS], NoCores> {
    // (efficiency class, the core's processors)
    let found = classed_cores()?;
    // On a host with two kinds of core, the faster kind (the higher class).
    let fastest = found.iter().map(|core| core.0).max().ok_or(NoCores::NotTold)?;
    let mut masks: Vec<u64> = found.iter().filter(|core| core.0 == fastest && core.1 != 0).map(|core| core.1).collect();
    masks.sort_unstable_by_key(|mask| mask.trailing_zeros());
    if masks.len() < CONSOLE_PROCESSORS {
        return Err(NoCores::Few(masks.len()));
    }
    Ok(std::array::from_fn(|k| masks[k]))
}

/// The processors of `mask` as text: "8-12", "0-7, 13".
fn listed(mask: u64) -> String {
    let mut out: Vec<String> = Vec::new();
    let mut n = 0;
    while n < 64 {
        if mask >> n & 1 == 0 {
            n += 1;
            continue;
        }
        let first = n;
        while n < 64 && mask >> n & 1 == 1 {
            n += 1;
        }
        out.push(if n - 1 == first { format!("{first}") } else { format!("{first}-{}", n - 1) });
    }
    out.join(", ")
}

/// What the layer does with a mask the title places a thread with, in
/// [`Mode::Title`].
enum Placed {
    /// A mask of console processors: these host processors.
    Host(u64),
    /// A mask of console processors on a host with no core for each: the
    /// thread is not placed.
    Dropped,
    /// Not console processors (no processor, or one past the console's:
    /// the title's mask of "all", which it makes from the host's own
    /// count): to the host as it is.
    AsItIs,
}

fn placed(mask: u64) -> Placed {
    if mask == 0 || mask >> CONSOLE_PROCESSORS != 0 {
        return Placed::AsItIs;
    }
    match cores() {
        Ok(cores) => Placed::Host(
            (0..CONSOLE_PROCESSORS).filter(|k| mask >> k & 1 == 1).fold(0, |host, k| host | cores[k]),
        ),
        Err(_) => Placed::Dropped,
    }
}

/// Says each mask of console processors the title places threads with once,
/// with what became of it.
fn said(mask: u64, host: Option<u64>, done: bool) {
    static SAID: Mutex<Vec<u64>> = Mutex::new(Vec::new());
    let mut said = SAID.lock().unwrap_or_else(|e| e.into_inner());
    if said.contains(&mask) {
        return;
    }
    said.push(mask);
    match host {
        Some(host) => tracing::debug!(
            console = listed(mask),
            host = listed(host),
            accepted = done,
            "thread placement: the title places a thread on console processors; it runs on the host's"
        ),
        None => tracing::debug!(console = listed(mask), "thread placement: the title places a thread on console processors; not passed on"),
    }
}

/// The title's placement of a thread: not passed on, or translated from the
/// console's processors to the host's, by the mode (the module's text).
pub extern "system" fn SetThreadGroupAffinity(
    thread: *mut c_void,
    affinity: *const GroupAffinity,
    previous: *mut GroupAffinity,
) -> i32 {
    let set = host!("kernel32.dll", "SetThreadGroupAffinity": extern "system" fn(*mut c_void, *const GroupAffinity, *mut GroupAffinity) -> i32);
    if affinity.is_null() {
        return set(thread, affinity, previous);
    }
    // SAFETY: the title passes a `GROUP_AFFINITY`.
    let asked = unsafe { affinity.read_unaligned() };
    let placed = if mode() == Mode::Title { placed(asked.mask as u64) } else { Placed::Dropped };
    match placed {
        Placed::AsItIs => set(thread, affinity, previous),
        Placed::Host(mask) => {
            // (The group as the title has it: it reads the thread's own
            // first, and the cores are all of group 0.)
            let host = GroupAffinity { mask: mask as usize, ..asked };
            let done = set(thread, &host, previous);
            said(asked.mask as u64, Some(mask), done != 0);
            done
        }
        Placed::Dropped => {
            said(asked.mask as u64, None, true);
            if previous.is_null() {
                return 1;
            }
            // What the thread has, as the call would have told it.
            let get = host!("kernel32.dll", "GetThreadGroupAffinity": extern "system" fn(*mut c_void, *mut GroupAffinity) -> i32);
            get(thread, previous)
        }
    }
}

/// Caps title thread priority requests on 6-core/12-thread and smaller CPUs
/// (`LARP_TITLE_PRIORITY_MAX`, default `1` = `THREAD_PRIORITY_ABOVE_NORMAL` on
/// <=12 logical processors, unclamped on larger CPUs; MiniXS #501).
fn title_priority_max() -> Option<i32> {
    static MAX: OnceLock<Option<i32>> = OnceLock::new();
    *MAX.get_or_init(|| {
        if let Ok(raw) = std::env::var("LARP_TITLE_PRIORITY_MAX") {
            let s = raw.trim();
            if s.eq_ignore_ascii_case("off") || s.eq_ignore_ascii_case("none") {
                return None;
            }
            if let Ok(v) = s.parse::<i32>() {
                tracing::info!(max_priority = v, "title thread priority cap set via LARP_TITLE_PRIORITY_MAX");
                return Some(v.clamp(-2, 15));
            }
        }
        let logical = bound_to()
            .map(|m| m.count_ones() as usize)
            .unwrap_or_else(|| std::thread::available_parallelism().map_or(8, |n| n.get()));
        if logical <= 12 {
            tracing::info!(
                max_priority = 1,
                logical,
                "title thread priority capped at ABOVE_NORMAL (+1) on <=12T bound/logical pool (MiniXS #501; LARP_TITLE_PRIORITY_MAX=off disables)"
            );
            Some(1)
        } else {
            None
        }
    })
}

/// Clamps non-realtime title `SetThreadPriority` requests to [`title_priority_max`]
/// so high-priority Xbox worker threads cannot starve D3D12/submit threads on 6C/12T,
/// while ALWAYS preserving `THREAD_PRIORITY_TIME_CRITICAL` (`>= 15`) so the title's
/// real-time audio mixer never drops below audio priority (fixes v0.5.0 audio crackle).
pub extern "system" fn SetThreadPriority(thread: *mut c_void, priority: i32) -> i32 {
    const THREAD_PRIORITY_TIME_CRITICAL: i32 = 15;
    let clamped = if priority >= THREAD_PRIORITY_TIME_CRITICAL {
        priority
    } else {
        match title_priority_max() {
            Some(max_p) if priority > max_p => max_p,
            _ => priority,
        }
    };
    host!("kernel32.dll", "SetThreadPriority": extern "system" fn(*mut c_void, i32) -> i32)(thread, clamped)
}

/// Keeps Windows wake boosts active when the title tries to disable them.
pub extern "system" fn SetProcessPriorityBoost(process: *mut c_void, disable: i32) -> i32 {
    static KEEP: OnceLock<bool> = OnceLock::new();
    let keep = *KEEP.get_or_init(|| {
        !std::env::var("LARP_PRIORITY_BOOST")
            .is_ok_and(|value| value.trim() == "0" || value.trim().eq_ignore_ascii_case("allow"))
    });
    if keep && disable != 0 {
        tracing::debug!("priority boost: kept Windows wake boosts enabled");
        return 1;
    }
    host!("kernel32.dll", "SetProcessPriorityBoost": extern "system" fn(*mut c_void, i32) -> i32)(process, disable)
}

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "placement",
        dlls: &[
            "kernel32.dll",
            "kernelbase.dll",
            "api-ms-win-core-processtopology-*",
            "api-ms-win-core-processthreads-*",
        ],
        exports: vec![
            hle_export!(SetThreadGroupAffinity),
            hle_export!(SetThreadAffinityMask),
            hle_export!(CreateThread),
            hle_export!(SetThreadPriority),
            hle_export!(SetProcessPriorityBoost),
        ],
    }
}

#[cfg(test)]
mod backoff_tests {
    use super::{BACKOFF_SPINS, BACKOFF_YIELDS, Backoff, Pause};

    #[test]
    fn a_waiting_title_thread_spins_then_yields_then_sleeps_and_never_spins_unbounded() {
        let mut b = Backoff::new();
        assert!(!b.waited());
        let steps: Vec<Pause> = (0..10_000).map(|_| b.next()).collect();
        assert!(b.waited());
        let spins = steps.iter().take_while(|&&p| p == Pause::Spin).count();
        let yields = steps[spins..].iter().take_while(|&&p| p == Pause::Yield).count();
        assert_eq!(spins as u32, BACKOFF_SPINS);
        assert_eq!(yields as u32, BACKOFF_YIELDS);
        // Every step past the bounded spin and yield phases is a real sleep.
        assert!(steps[spins + yields..].iter().all(|&p| p == Pause::Sleep));
        let mut long = Backoff { rounds: u32::MAX - 1 };
        assert_eq!(long.next(), Pause::Sleep);
        assert_eq!(long.next(), Pause::Sleep, "no wrap back to spinning");
    }

    #[test]
    fn a_below_normal_worker_finishes_while_a_title_thread_waits_on_it() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};
        let done = Arc::new(AtomicBool::new(false));
        let worker = {
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
                // SAFETY: the pseudo-handle of this thread, valid for the call.
                unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
                std::thread::sleep(std::time::Duration::from_millis(5));
                done.store(true, Ordering::Release);
            })
        };
        let mut b = Backoff::new();
        let started = std::time::Instant::now();
        while !done.load(Ordering::Acquire) {
            b.pause();
            assert!(started.elapsed() < std::time::Duration::from_secs(10), "the worker starved");
        }
        worker.join().expect("worker");
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CONSOLE_PROCESSORS, current_group_affinity, current_thread, largest_cache_mask,
        place_storage_worker, set_background_affinity,
    };

    #[test]
    fn demand_work_restores_the_inherited_worker_affinity() {
        std::thread::spawn(|| {
            let thread = current_thread();
            let Some(inherited) = current_group_affinity(thread)
                .filter(|affinity| affinity.group == 0 && affinity.mask.count_ones() > 1)
            else {
                return;
            };
            let one_core = 1usize << inherited.mask.trailing_zeros();
            set_background_affinity(Some(one_core));
            assert_eq!(current_group_affinity(thread).unwrap().mask, one_core);
            place_storage_worker(true);
            assert_eq!(current_group_affinity(thread).unwrap().mask, inherited.mask);
        })
        .join()
        .unwrap();
    }

    #[test]
    fn background_affinity_respects_classes_and_process_restrictions() {
        assert_eq!(super::spare_cores(0xffff, 0x0fff), 0xf000);
        assert_eq!(super::spare_cores(0x7fff, 0x0fff), 0);
        assert_eq!(super::spare_cores(0xffff, 0xffff), 0);
        assert_eq!(super::spare_cores(0xf001, 0x0fff), 0);
    }

    #[test]
    fn symmetric_l3_domains_choose_one_console_sized_domain() {
        let first = 0xffff;
        let second = 0xffff_0000;
        assert_eq!(
            largest_cache_mask(&[(32, second), (32, first)], first | second),
            first
        );
    }

    #[test]
    fn symmetric_l3_domains_smaller_than_console_keep_the_union() {
        let first = 0x0fff;
        let second = 0x0fff_0000;
        assert_eq!(
            largest_cache_mask(&[(32, first), (32, second)], first | second),
            first | second
        );
    }

    #[test]
    fn symmetric_l3_tie_uses_the_exact_console_processor_threshold() {
        let fourteen = (1u64 << CONSOLE_PROCESSORS) - 1;
        let second_fourteen = fourteen << 16;
        assert_eq!(
            largest_cache_mask(
                &[(32, second_fourteen), (32, fourteen)],
                fourteen | second_fourteen
            ),
            fourteen
        );

        let thirteen = (1u64 << (CONSOLE_PROCESSORS - 1)) - 1;
        let second_thirteen = thirteen << 16;
        assert_eq!(
            largest_cache_mask(
                &[(32, second_thirteen), (32, thirteen)],
                thirteen | second_thirteen
            ),
            thirteen | second_thirteen
        );
    }

    #[test]
    fn unequal_l3_sizes_keep_the_largest_domain() {
        let first = 0xffff;
        let second = 0xffff_0000;
        assert_eq!(
            largest_cache_mask(&[(32, first), (96, second)], first | second),
            second
        );
    }

    #[test]
    fn a_single_largest_l3_domain_keeps_existing_selection() {
        let larger_cache = 0x0fff;
        let smaller_cache = 0xffff_0000;
        assert_eq!(
            largest_cache_mask(
                &[(96, larger_cache), (32, smaller_cache)],
                larger_cache | smaller_cache
            ),
            larger_cache
        );
    }

    #[test]
    fn selected_l3_mask_is_limited_to_the_fastest_class() {
        let first = 0xffff;
        let fastest = 0x00ff;
        assert_eq!(largest_cache_mask(&[(96, first)], fastest), fastest);
    }

    #[test]
    fn no_l3_cache_data_returns_an_empty_mask() {
        assert_eq!(largest_cache_mask(&[], u64::MAX), 0);
    }

    #[test]
    fn l3_topology_plan_handles_single_l3_dual_ccx_dual_ccd_and_intel_hybrid() {
        use super::{bg_priority_below_normal, l3_topology_plan, pick_ideal_cpu};

        // 1. Single-L3 uniform 8C/16T (e.g. Zen 3/4/5 single CCD)
        let single_cores: Vec<(u8, u64)> = (0..8).map(|c| (0, 0b11u64 << (c * 2))).collect();
        let single = l3_topology_plan(&single_cores, &[(32 << 20, 0xffff)], 0xffff).unwrap();
        assert_eq!(single.domains, vec![0xffff]);
        assert_eq!(single.relay_domain, None);
        assert_eq!(single.background_domain, None);
        assert_eq!(single.hard_bound, None);
        assert_eq!(single.background_ecores, 0);

        // 2. Dual-CCX 2x4C Zen 2 (8C/16T with two 16 MB L3 domains):
        // Never hard-locks away the second CCX, but identifies relay & background L3 domains.
        let ccx0 = 0x00ffu64;
        let ccx1 = 0xff00u64;
        let dual_ccx = l3_topology_plan(&single_cores, &[(16 << 20, ccx1), (16 << 20, ccx0)], 0xffff).unwrap();
        assert_eq!(dual_ccx.domains, vec![ccx0, ccx1]);
        assert_eq!(dual_ccx.hard_bound, None);
        assert_eq!(dual_ccx.relay_domain, Some(ccx0));
        assert_eq!(dual_ccx.background_domain, Some(ccx1));
        assert_eq!(dual_ccx.background_ecores, 0);

        // 3. Dual-CCD 2x8C (16C/32T, e.g. X3D 96 MB on CCD1 + 32 MB on CCD0):
        // Picks largest L3 domain as primary hard-bound & relay domain, other CCD as background.
        let ccd0 = 0x0000_ffffu64;
        let ccd1 = 0xffff_0000u64;
        let dual_ccd_cores: Vec<(u8, u64)> = (0..16).map(|c| (0, 0b11u64 << (c * 2))).collect();
        let dual_ccd = l3_topology_plan(
            &dual_ccd_cores,
            &[(32 << 20, ccd0), (96 << 20, ccd1)],
            ccd0 | ccd1,
        )
        .unwrap();
        assert_eq!(dual_ccd.domains, vec![ccd1, ccd0]);
        assert_eq!(dual_ccd.hard_bound, Some(ccd1));
        assert_eq!(dual_ccd.relay_domain, Some(ccd1));
        assert_eq!(dual_ccd.background_domain, Some(ccd0));

        // 4. Intel Hybrid (6P+8E = 20T, shared L3):
        // Hard-binds title/frame threads to P-cores and offloads background to E-cores.
        let mut hybrid_cores: Vec<(u8, u64)> = (0..6).map(|c| (1, 0b11u64 << (c * 2))).collect();
        for e in 12..20 {
            hybrid_cores.push((0, 1u64 << e));
        }
        let all_20 = (1u64 << 20) - 1;
        let hybrid = l3_topology_plan(&hybrid_cores, &[(24 << 20, all_20)], all_20).unwrap();
        assert_eq!(hybrid.domains, vec![all_20]);
        assert_eq!(hybrid.hard_bound, Some(0x0fff));
        assert_eq!(hybrid.background_ecores, 0xff000);
        assert_eq!(hybrid.relay_domain, None);

        // Ideal CPU round-robin spreads across physical cores (even SMT threads first).
        assert_eq!(pick_ideal_cpu(ccx0, 0), Some(0));
        assert_eq!(pick_ideal_cpu(ccx0, 1), Some(2));
        assert_eq!(pick_ideal_cpu(ccx0, 2), Some(4));
        assert_eq!(pick_ideal_cpu(ccx0, 3), Some(6));
        assert_eq!(pick_ideal_cpu(ccx0, 4), Some(1));

        // DAIRI_BG_PRIORITY defaults to BELOW_NORMAL with clean opt-out.
        assert!(bg_priority_below_normal(None));
        assert!(bg_priority_below_normal(Some("below_normal")));
        assert!(!bg_priority_below_normal(Some("normal")));
        assert!(!bg_priority_below_normal(Some("0")));
        assert!(!bg_priority_below_normal(Some("off")));
    }

    #[test]
    fn high_res_timer_and_mmcss_env_defaults_and_raii_cleanup() {
        use super::{FocusTimer, high_res_timer_requested, mmcss_requested};
        use std::sync::atomic::{AtomicU32, Ordering};

        assert!(high_res_timer_requested(None));
        assert!(high_res_timer_requested(Some("1")));
        assert!(!high_res_timer_requested(Some("0")));
        assert!(!high_res_timer_requested(Some("off")));

        assert!(mmcss_requested(None));
        assert!(mmcss_requested(Some("1")));
        assert!(!mmcss_requested(Some("0")));
        assert!(!mmcss_requested(Some("false")));

        static BEGAN: AtomicU32 = AtomicU32::new(0);
        static ENDED: AtomicU32 = AtomicU32::new(0);
        let begin = || { BEGAN.fetch_add(1, Ordering::SeqCst); true };
        let end = || { ENDED.fetch_add(1, Ordering::SeqCst); true };
        let mut timer = FocusTimer::default();
        timer.change(1, true, begin, end);
        assert_eq!(BEGAN.load(Ordering::SeqCst), 0);
        timer.sessions = 1;
        timer.change(1, true, || false, end);
        assert_eq!(timer.owner, None);
        for id in [1, 1, 2] {
            timer.change(id, true, begin, end);
        }
        timer.change(1, false, begin, end);
        assert_eq!(timer.owner, Some(2));
        assert_eq!(BEGAN.load(Ordering::SeqCst), 1);
        assert_eq!(ENDED.load(Ordering::SeqCst), 0);
        timer.change(2, false, begin, || false);
        assert_eq!(timer.owner, Some(2));
        timer.change(2, false, begin, end);
        timer.change(2, false, begin, end);
        assert_eq!(ENDED.load(Ordering::SeqCst), 1);
        timer.change(1, true, begin, end);
        timer.close(end);
        timer.change(1, true, begin, end);
        assert_eq!(BEGAN.load(Ordering::SeqCst), 2);
        assert_eq!(ENDED.load(Ordering::SeqCst), 2);
    }
}
