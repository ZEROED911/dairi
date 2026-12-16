//! The process's memory, in every build: a line every five seconds and
//! what each owner holds of the private bytes.
//!
//! Both playtest machines ran 5 to 11 GB of private bytes past the layer's
//! own commit ceiling (`private_mb=24997` against `ceiling_mb=19581`,
//! `private_mb=31110` against `ceiling_mb=19617`) with nothing in the log to
//! say what those bytes were, and with multi-second frames no timed step of
//! the layer explained. The line here ([`log_line`]) says, each five seconds:
//! - private bytes, working set, the system's free commit and free physical
//!   memory;
//! - page faults per second (`GetProcessMemoryInfo`), and hard faults per
//!   second (the system's process list, one call);
//! - the private bytes by owner ([`Owner`]): the title's own reservations,
//!   the streamed-memory arena, the layer's own allocator (`heap_mb`, of
//!   which the DirectStorage caches are part), and the rest (the driver and
//!   the runtimes), of which the card's own memory in use (`card_mb`: the
//!   driver commits every buffer and texture on the card in the process),
//!   the kept pipelines and the card pools placed in the PC's memory are
//!   named from their own counts, and what is left is said as
//!   `host_other_mb`.
//!
//! The 2.4 playtest left 5.3 GB as `host_other_mb`. Three facts of the
//! host's share now come with it, each counted on its own (they overlap
//! the named parts, so they are not subtracted): `host_modules_mb`, the
//! modules' copied and copy-on-write pages; `host_heaps_mb`, what the
//! process's Windows heaps have committed (the C runtimes' and the
//! driver's small allocations; `HeapSummary`, one call a heap); and
//! `host_large_mb` over `host_large_count`, the host's reservations with
//! [`LARGE`] or more committed (the driver's own blocks are of this kind).
//!
//! The owners come from one walk of the address space ([`walk`]): every
//! private committed region, by the reservation it lies in. A walk takes a
//! `VirtualQuery` per region, so it is done once every
//! [`WALK_EVERY`] lines, on this module's own thread at below-normal
//! priority.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

/// Between two lines.
const EVERY: Duration = Duration::from_secs(5);
/// A walk of the address space every this many lines (30 s).
const WALK_EVERY: u64 = 6;
/// Lines between two logs of the session so far: a minute.
const SO_FAR_EVERY: u64 = 12;

/// One look at the process's and the system's memory, in bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Sample {
    pub(crate) private: u64,
    pub(crate) working_set: u64,
    /// Page faults since the process began, soft and hard.
    pub(crate) faults: u64,
    pub(crate) avail_commit: u64,
    pub(crate) avail_phys: u64,
}

/// [`Sample`] now; `None` where the system answers nothing.
pub(crate) fn sample() -> Option<Sample> {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS_EX};
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: plain data, zero is a valid value of every field.
    let mut c: PROCESS_MEMORY_COUNTERS_EX = unsafe { std::mem::zeroed() };
    c.cb = size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32;
    // SAFETY: our own process's pseudo handle and a structure of the size `cb` says.
    if unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut c).cast(), c.cb) } == 0 {
        return None;
    }
    let mut m = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    // SAFETY: `dwLength` is set to the structure's size; the system fills the rest.
    let system = unsafe { GlobalMemoryStatusEx(&mut m) } != 0;
    Some(Sample {
        private: c.PrivateUsage as u64,
        working_set: c.WorkingSetSize as u64,
        faults: u64::from(c.PageFaultCount),
        avail_commit: if system { m.ullAvailPageFile } else { 0 },
        avail_phys: if system { m.ullAvailPhys } else { 0 },
    })
}

/// The process's page faults since it began (soft and hard): one cheap
/// call, for a hitch's faults ([`note_frame`]).
pub(crate) fn faults() -> u64 {
    sample().map_or(0, |s| s.faults)
}

#[link(name = "ntdll")]
unsafe extern "system" {
    fn NtQuerySystemInformation(class: u32, info: *mut core::ffi::c_void, len: u32, returned: *mut u32) -> i32;
}

/// `SystemProcessInformation`.
const SYSTEM_PROCESS_INFORMATION: u32 = 5;
/// `STATUS_INFO_LENGTH_MISMATCH`.
const INFO_LENGTH_MISMATCH: i32 = 0xC000_0004_u32 as i32;
/// Offsets in an entry of the system's process list (`SYSTEM_PROCESS_INFORMATION`,
/// x64): the next entry's offset, the hard faults, the process id.
const NEXT_AT: usize = 0;
const HARD_FAULTS_AT: usize = 16;
const PID_AT: usize = 80;

/// The hard faults of process `pid` in a buffer the system filled with its
/// process list (`SystemProcessInformation`).
fn hard_faults_in(list: &[u8], pid: usize) -> Option<u64> {
    let mut at = 0usize;
    loop {
        let entry = list.get(at..at.checked_add(PID_AT + 8)?)?;
        let word = |off: usize| u32::from_le_bytes(entry[off..off + 4].try_into().unwrap_or_default());
        let id = usize::from_le_bytes(entry[PID_AT..PID_AT + 8].try_into().unwrap_or_default());
        if id == pid {
            return Some(u64::from(word(HARD_FAULTS_AT)));
        }
        let next = word(NEXT_AT) as usize;
        if next == 0 {
            return None;
        }
        at = at.checked_add(next)?;
    }
}

/// This process's hard faults since it began (pages read from disk): one
/// call into the system's process list. `None` where it answers nothing.
pub(crate) fn hard_faults() -> Option<u64> {
    with_process_list(|list| hard_faults_in(list, std::process::id() as usize)).flatten()
}

/// `f` of the system's process list (`SystemProcessInformation`, one call);
/// `None` where the system answers nothing.
pub(crate) fn with_process_list<R>(f: impl FnOnce(&[u8]) -> R) -> Option<R> {
    // One buffer for every call (a megabyte or more, every five seconds, at
    // long hitches and during long frames, `crate::hitchwatch`): not made
    // and zeroed again each time.
    static BUFFER: std::sync::Mutex<Vec<u8>> = std::sync::Mutex::new(Vec::new());
    let mut guard = BUFFER.lock().unwrap_or_else(|e| e.into_inner());
    let buffer: &mut Vec<u8> = &mut guard;
    if buffer.is_empty() {
        buffer.resize(1 << 20, 0);
    }
    for _ in 0..4 {
        let mut needed = 0u32;
        // SAFETY: a writable buffer of the length passed; the system writes
        // at most that much and says how much it needed.
        let status = unsafe {
            NtQuerySystemInformation(SYSTEM_PROCESS_INFORMATION, buffer.as_mut_ptr().cast(), buffer.len() as u32, &mut needed)
        };
        if status == INFO_LENGTH_MISMATCH {
            buffer.resize((needed as usize).max(buffer.len() * 2) + (64 << 10), 0);
            continue;
        }
        if status < 0 {
            return None;
        }
        return Some(f(buffer));
    }
    None
}

/// Whom a private region belongs to ([`walk`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Owner {
    /// The title's own reservations (`crate::regions`).
    Title = 0,
    /// The streamed-memory arena (`crate::pager`).
    Arena = 1,
    /// Everything else: the driver, the runtimes, the card's memory.
    Host = 2,
    /// The layer's own allocator ([`on_heap_test`]).
    Heap = 3,
}

const OWNERS: usize = 4;

/// Whether an address is in the layer's allocator's memory (`apps/larp`:
/// mimalloc's `mi_is_in_heap_region`).
static HEAP_TEST: OnceLock<fn(usize) -> bool> = OnceLock::new();

/// `apps/larp` says how to tell its allocator's memory ([`Owner::Heap`]).
pub fn on_heap_test(test: fn(usize) -> bool) {
    let _ = HEAP_TEST.set(test);
}

/// The private committed bytes of the address space by [`Owner`], and
/// their sum; of the host's, the modules' charged pages and the
/// reservations with [`LARGE`] or more committed (their bytes, their count).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Walked {
    pub(crate) by: [u64; OWNERS],
    pub(crate) total: u64,
    pub(crate) modules: u64,
    pub(crate) large: u64,
    pub(crate) large_count: u64,
}

/// A host reservation with this much committed counts as large.
pub(crate) const LARGE: u64 = 64 << 20;

impl Walked {
    /// One host reservation's committed private bytes, done.
    fn host_reservation(&mut self, bytes: u64) {
        if bytes >= LARGE {
            self.large += bytes;
            self.large_count += 1;
        }
    }
}

/// Walks the address space once: every committed private region, given
/// to the owner `owner` names for its reservation's base and length; a
/// region of a reservation that is the host's goes to the layer's
/// allocator when `heap` holds at the region's own base. An allocator's
/// reservation begins with its bookkeeping, not with memory it gave out
/// (mimalloc v3: its page map has no page there), so the reservation's
/// base alone never says it is the allocator's: asked that way, the heap's
/// share of the last playtest read 0 MB and its bytes were the host's.
pub(crate) fn walk(owner: impl Fn(usize, usize) -> Owner, heap: impl Fn(usize) -> bool) -> Walked {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_PRIVATE, MEMORY_BASIC_INFORMATION, VirtualQuery};
    let mut walked = Walked::default();
    let mut at = 0usize;
    // (One reservation's owner is asked once, for its first region.)
    let mut last: Option<(usize, Owner)> = None;
    // The host reservation being walked and its private bytes so far.
    let mut host: (usize, u64) = (usize::MAX, 0);
    loop {
        // SAFETY: plain data; `VirtualQuery` fills it.
        let mut info: MEMORY_BASIC_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: any address may be asked about; the answer goes in `info`, of the size passed.
        let got = unsafe { VirtualQuery(at as *const _, &mut info, size_of::<MEMORY_BASIC_INFORMATION>()) };
        if got == 0 {
            break;
        }
        let (base, len) = (info.BaseAddress as usize, info.RegionSize);
        if info.State == MEM_COMMIT && info.Type == MEM_PRIVATE {
            let reservation = info.AllocationBase as usize;
            let who = match last {
                Some((r, who)) if r == reservation => who,
                _ => {
                    let who = owner(reservation, base + len - reservation);
                    last = Some((reservation, who));
                    who
                }
            };
            let who = if who == Owner::Host && heap(base) { Owner::Heap } else { who };
            walked.by[who as usize] += len as u64;
            walked.total += len as u64;
            if who == Owner::Host {
                if host.0 != reservation {
                    walked.host_reservation(host.1);
                    host = (reservation, 0);
                }
                host.1 += len as u64;
            }
        } else if info.State == MEM_COMMIT && charged_view(info.Type, info.Protect) {
            // A mapped image's or view's pages that a write would copy, or
            // that were copied: the system charges them to the process's
            // private bytes too (they are the host's modules).
            walked.by[Owner::Host as usize] += len as u64;
            walked.total += len as u64;
            walked.modules += len as u64;
        }
        match base.checked_add(len) {
            Some(next) if next > at => at = next,
            _ => break,
        }
    }
    walked.host_reservation(host.1);
    walked
}

/// What the process's Windows heaps have committed, in bytes (0 where the
/// system answers nothing).
pub(crate) fn heaps_committed() -> u64 {
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Memory::{GetProcessHeaps, HEAP_SUMMARY, HeapSummary};
    let mut heaps: Vec<HANDLE> = vec![std::ptr::null_mut(); 64];
    // SAFETY: a buffer of the length passed; the system says how many there are.
    let mut n = unsafe { GetProcessHeaps(heaps.len() as u32, heaps.as_mut_ptr()) } as usize;
    if n > heaps.len() {
        heaps.resize(n, std::ptr::null_mut());
        // SAFETY: as above, with room for all.
        n = unsafe { GetProcessHeaps(heaps.len() as u32, heaps.as_mut_ptr()) } as usize;
    }
    heaps[..n.min(heaps.len())]
        .iter()
        .map(|&h| {
            let mut sum = HEAP_SUMMARY { cb: size_of::<HEAP_SUMMARY>() as u32, ..Default::default() };
            // SAFETY: a heap of this process the system just listed; `cb` set.
            if unsafe { HeapSummary(h, 0, &mut sum) } != 0 { sum.cbCommitted as u64 } else { 0 }
        })
        .sum()
}

/// Whether the process's private bytes are charged for a committed region
/// that is not private memory: copy-on-write pages of an image or a view
/// (charged when mapped), and an image's pages already written (copied).
/// A writable view of a shared section is not: the section is charged once,
/// to the system, which is why the title's pagefile-backed pages are not
/// in the private bytes.
fn charged_view(kind: u32, protect: u32) -> bool {
    use windows_sys::Win32::System::Memory::{
        MEM_IMAGE, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY, PAGE_READWRITE, PAGE_WRITECOPY,
    };
    let base = protect & 0xff;
    base == PAGE_WRITECOPY
        || base == PAGE_EXECUTE_WRITECOPY
        || (kind == MEM_IMAGE && (base == PAGE_READWRITE || base == PAGE_EXECUTE_READWRITE))
}

/// The owner of a private reservation of the running title: the title's
/// reservations, the arena, else the host ([`walk`] then finds the
/// allocator's regions among the host's, with [`heap_now`]).
fn owner_now(base: usize, len: usize) -> Owner {
    if crate::pager::in_arena(base, len.min(1 << 16).max(1)) {
        Owner::Arena
    } else if crate::regions::in_title_reservation(base) {
        Owner::Title
    } else {
        Owner::Host
    }
}

/// Whether a region's base is in the layer's allocator's memory.
fn heap_now(at: usize) -> bool {
    HEAP_TEST.get().is_some_and(|test| test(at))
}

/// What the shares hold by their own counts, in bytes: of the host's, the
/// card's own memory in use (`crate::cardmem`), the kept pipelines (their
/// count times the measured bytes of a pipeline's cached blob) and the card
/// pools placed in the PC's memory (`crate::hostmem`); of the layer's
/// allocator, the DirectStorage caches (`larp-hle`, [`on_dstorage_bytes`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Named {
    pub(crate) card: u64,
    pub(crate) pipelines: u64,
    pub(crate) dstorage: u64,
    pub(crate) pc_pools: u64,
    /// The process's Windows heaps' committed bytes ([`heaps_committed`]).
    pub(crate) heaps: u64,
}

impl Named {
    fn now() -> Named {
        Named {
            card: crate::cardmem::figures().map_or(0, |f| f.used),
            pipelines: crate::pipeline::kept_bytes(),
            dstorage: DSTORAGE_BYTES.get().map_or(0, |f| f()),
            pc_pools: crate::hostmem::now().placed(crate::hostmem::Place::Pc),
            heaps: heaps_committed(),
        }
    }

    /// What the host's share holds that none of these names.
    pub(crate) fn host_other(&self, host: u64) -> u64 {
        host.saturating_sub(self.card.saturating_add(self.pipelines).saturating_add(self.pc_pools))
    }
}

/// `larp-hle`'s DirectStorage bytes now (the decoded working set kept for
/// re-reads and the store writer's queue).
static DSTORAGE_BYTES: OnceLock<fn() -> u64> = OnceLock::new();

/// `larp-hle` says how to count its DirectStorage caches' bytes.
pub fn on_dstorage_bytes(count: fn() -> u64) {
    let _ = DSTORAGE_BYTES.set(count);
}

/// The most private bytes seen (the session summary's `private_mb_most`).
static PRIVATE_MOST: AtomicU64 = AtomicU64::new(0);

pub(crate) fn private_most() -> u64 {
    PRIVATE_MOST.load(Relaxed)
}

/// The least commit the system had free at a line, bytes (`u64::MAX` before
/// the first): a PC near the end of its commit pages and fails allocations.
static COMMIT_FREE_LEAST: AtomicU64 = AtomicU64::new(u64::MAX);

pub(crate) fn commit_free_least() -> u64 {
    COMMIT_FREE_LEAST.load(Relaxed)
}

/// The line's text from two samples `secs` apart, the hard faults in
/// that time (if known), and the owners (on the lines with a walk).
pub(crate) fn line(
    now: &Sample,
    before: &Sample,
    secs: f64,
    hard: Option<u64>,
    owners: Option<(&Walked, &Named)>,
) -> String {
    let mb = |b: u64| b >> 20;
    let per_s = |n: u64| if secs > 0.0 { n as f64 / secs } else { 0.0 };
    let mut text = format!(
        "memory: private_mb={} working_set_mb={} avail_commit_mb={} avail_phys_mb={} faults_per_s={:.0}",
        mb(now.private),
        mb(now.working_set),
        mb(now.avail_commit),
        mb(now.avail_phys),
        per_s(now.faults.saturating_sub(before.faults)),
    );
    match hard {
        Some(h) => text.push_str(&format!(" hard_faults_per_s={:.0}", per_s(h))),
        None => text.push_str(" hard_faults_per_s=unknown"),
    }
    if let Some((w, n)) = owners {
        let host = w.by[Owner::Host as usize];
        text.push_str(&format!(
            " walked_private_mb={} title_mb={} arena_mb={} heap_mb={} dstorage_mb={} host_mb={} card_mb={} \
             pipelines_mb={} pc_pools_mb={} host_other_mb={} host_modules_mb={} host_heaps_mb={} host_large_mb={} \
             host_large_count={}",
            mb(w.total),
            mb(w.by[Owner::Title as usize]),
            mb(w.by[Owner::Arena as usize]),
            mb(w.by[Owner::Heap as usize]),
            mb(n.dstorage),
            mb(host),
            mb(n.card),
            mb(n.pipelines),
            mb(n.pc_pools),
            mb(n.host_other(host)),
            mb(w.modules),
            mb(n.heaps),
            mb(w.large),
            w.large_count,
        ));
    }
    text
}

/// Starts the line's thread, once.
pub(crate) fn start() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let _ = std::thread::Builder::new().name("larp-memory-line".into()).spawn(run);
    });
}

fn run() {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL};
    // SAFETY: the calling thread's pseudo handle and a valid priority.
    unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL) };
    let Some(mut before) = sample() else { return };
    let mut hard_before = hard_faults();
    let mut then = Instant::now();
    let mut lines = 0u64;
    loop {
        std::thread::sleep(EVERY);
        let Some(now) = sample() else { continue };
        PRIVATE_MOST.fetch_max(now.private, Relaxed);
        if now.avail_commit > 0 {
            COMMIT_FREE_LEAST.fetch_min(now.avail_commit, Relaxed);
        }
        crate::pressure::line(now.private, now.avail_commit);
        // Most of what the game touches stays in RAM before others' pages
        // (`crate::wsfloor`): the soft faults of v2.3.0 were trims.
        crate::wsfloor::line(now.working_set, now.avail_phys);
        // The programs other than the title take processors too: every
        // other line (10 s) the system's process list is read (`crate::busy`).
        if lines % (crate::busy::EVERY_SECS / EVERY.as_secs()) == 0 {
            crate::busy::sample();
        }
        let hard_now = hard_faults();
        let hard = hard_now.zip(hard_before).map(|(n, b)| n.saturating_sub(b));
        lines += 1;
        let walked = (lines % WALK_EVERY == 0).then(|| (walk(owner_now, heap_now), Named::now()));
        let text = line(&now, &before, then.elapsed().as_secs_f64(), hard, walked.as_ref().map(|(w, n)| (w, n)));
        tracing::info!("{text}");
        // Every minute, the session so far (`crate::host`).
        if lines % SO_FAR_EVERY == 0 {
            crate::host::log_session_so_far();
        }
        *LAST_HARD.lock().unwrap_or_else(|e| e.into_inner()) = hard_now.map(|h| (h, Instant::now()));
        before = now;
        hard_before = hard_now;
        then = Instant::now();
    }
}

/// The hard faults at the last line, and when: a long hitch says those
/// since ([`hitch_hard_faults`]).
static LAST_HARD: std::sync::Mutex<Option<(u64, Instant)>> = std::sync::Mutex::new(None);

/// The page faults at the last frame (for [`hitch_hard_faults`]).
static FAULTS_AT_FRAME: AtomicU64 = AtomicU64::new(0);

/// A frame was presented: the page faults now are its end's. Returns the
/// faults during that frame.
pub(crate) fn note_frame() -> u64 {
    let now = faults();
    now.saturating_sub(FAULTS_AT_FRAME.swap(now, Relaxed))
}

/// A hitch of over half a second: the hard faults since the last line,
/// and the seconds since it (one call into the system's process list).
pub(crate) fn hitch_hard_faults() -> Option<(u64, f64)> {
    let (at_line, when) = (*LAST_HARD.lock().unwrap_or_else(|e| e.into_inner()))?;
    let now = hard_faults()?;
    Some((now.saturating_sub(at_line), when.elapsed().as_secs_f64()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_owners_of_a_walk_add_up_to_the_process_private_bytes_within_a_tenth() {
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree};
        const LEN: usize = 256 << 20;
        // A reservation of our own, committed, standing for the title's.
        // SAFETY: a fresh allocation of the system's choice.
        let mine = unsafe { VirtualAlloc(std::ptr::null(), LEN, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as usize;
        assert_ne!(mine, 0);
        let owner = |base: usize, _len: usize| if base == mine { Owner::Title } else { Owner::Host };
        let walked = walk(owner, |_| false);
        let private = sample().expect("the process's memory").private;
        // SAFETY: the reservation made above, released once.
        unsafe { VirtualFree(mine as *mut _, 0, MEM_RELEASE) };
        // Every committed byte of it is the title's, and nothing else is.
        assert_eq!(walked.by[Owner::Title as usize], LEN as u64);
        // The host's large reservations and modules are within its share.
        assert!(walked.large + walked.modules <= walked.by[Owner::Host as usize]);
        assert_eq!(walked.by[Owner::Arena as usize], 0);
        assert_eq!(walked.by.iter().sum::<u64>(), walked.total);
        // The parts add up to the system's private bytes within 10%.
        let (a, b) = (walked.total as f64, private as f64);
        assert!((a - b).abs() <= b * 0.10, "walked {a} against private {b}");
    }

    #[test]
    fn the_allocator_s_regions_are_found_past_its_reservation_s_first_one() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READONLY, PAGE_READWRITE, VirtualAlloc, VirtualFree, VirtualProtect,
        };
        const PAGE: usize = 4096;
        // A reservation laid out as an allocator's: a first region of its
        // own bookkeeping, then the memory it gives out (another region:
        // another protection).
        // SAFETY: a fresh allocation of the system's choice.
        let base = unsafe { VirtualAlloc(std::ptr::null(), 4 * PAGE, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as usize;
        assert_ne!(base, 0);
        let mut old = 0;
        // SAFETY: the first page of the reservation made above.
        assert_ne!(unsafe { VirtualProtect(base as *const _, PAGE, PAGE_READONLY, &mut old) }, 0);
        let given = base + PAGE;
        // The allocator's own test: an address of memory it gave out.
        let its = |at: usize| (given..base + 4 * PAGE).contains(&at);
        // Asked at the reservation's base, as before: none of it was found.
        let at_base = walk(|res, _| if its(res) { Owner::Heap } else { Owner::Host }, |_| false);
        // Asked at each region's base: the three pages it gave out.
        let by_region = walk(|_, _| Owner::Host, its);
        // SAFETY: the reservation made above, released once.
        unsafe { VirtualFree(base as *mut _, 0, MEM_RELEASE) };
        assert_eq!(at_base.by[Owner::Heap as usize], 0);
        assert_eq!(by_region.by[Owner::Heap as usize], 3 * PAGE as u64);
        assert_eq!(by_region.by.iter().sum::<u64>(), by_region.total);
    }

    #[test]
    fn a_shared_view_is_not_charged_but_copy_on_write_and_written_image_pages_are() {
        use windows_sys::Win32::System::Memory::{
            MEM_IMAGE, MEM_MAPPED, PAGE_EXECUTE_READ, PAGE_GUARD, PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOPY,
        };
        // The title's pagefile-backed pages: a writable view of a section.
        assert!(!charged_view(MEM_MAPPED, PAGE_READWRITE));
        assert!(charged_view(MEM_MAPPED, PAGE_WRITECOPY));
        assert!(charged_view(MEM_IMAGE, PAGE_WRITECOPY));
        assert!(charged_view(MEM_IMAGE, PAGE_READWRITE | PAGE_GUARD));
        assert!(!charged_view(MEM_IMAGE, PAGE_EXECUTE_READ));
        assert!(!charged_view(MEM_IMAGE, PAGE_READONLY));
    }

    #[test]
    fn hard_faults_are_found_by_process_id_in_the_system_list() {
        // Three entries: ids 4, 1234 (the one asked) and 99, chained by
        // their next offsets; the last's next is 0.
        let mut list = vec![0u8; 3 * 128];
        for (i, (pid, hard)) in [(4usize, 7u32), (1234, 4242), (99, 1)].into_iter().enumerate() {
            let at = i * 128;
            let next: u32 = if i < 2 { 128 } else { 0 };
            list[at..at + 4].copy_from_slice(&next.to_le_bytes());
            list[at + HARD_FAULTS_AT..at + HARD_FAULTS_AT + 4].copy_from_slice(&hard.to_le_bytes());
            list[at + PID_AT..at + PID_AT + 8].copy_from_slice(&pid.to_le_bytes());
        }
        assert_eq!(hard_faults_in(&list, 1234), Some(4242));
        assert_eq!(hard_faults_in(&list, 99), Some(1));
        assert_eq!(hard_faults_in(&list, 5), None);
        // A next offset past the end stops, never reads out of bounds.
        list[0..4].copy_from_slice(&10_000u32.to_le_bytes());
        assert_eq!(hard_faults_in(&list, 1234), None);
        // A truncated list is not read past its end.
        assert_eq!(hard_faults_in(&list[..50], 4), None);
    }

    #[test]
    fn a_large_host_reservation_is_counted_once_with_all_its_regions() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READONLY, PAGE_READWRITE, VirtualAlloc, VirtualFree, VirtualProtect,
        };
        const LEN: usize = 96 << 20;
        // SAFETY: a fresh allocation of the system's choice.
        let mine = unsafe { VirtualAlloc(std::ptr::null(), LEN, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as usize;
        assert_ne!(mine, 0);
        // Two regions (another protection in the middle half), one reservation.
        let mut old = 0;
        // SAFETY: pages of the reservation above.
        unsafe { VirtualProtect((mine + LEN / 4) as *const _, LEN / 2, PAGE_READONLY, &mut old) };
        let only = |base: usize, _: usize| if base == mine { Owner::Host } else { Owner::Title };
        let walked = walk(only, |_| false);
        let heaps = heaps_committed();
        // SAFETY: the reservation made above, released once.
        unsafe { VirtualFree(mine as *mut _, 0, MEM_RELEASE) };
        assert_eq!(walked.by[Owner::Host as usize] - walked.modules, LEN as u64);
        assert_eq!((walked.large, walked.large_count), (LEN as u64, 1));
        // The test process has a heap with something in it.
        assert!(heaps > 0);
    }

    #[test]
    fn this_process_hard_faults_are_known() {
        // The real call: this test process is in the system's list.
        assert!(hard_faults().is_some());
    }

    #[test]
    fn the_line_says_rates_and_names_what_the_host_holds() {
        let before = Sample { private: 20 << 30, working_set: 10 << 30, faults: 1_000, avail_commit: 4 << 30, avail_phys: 2 << 30 };
        let now = Sample { faults: 6_000, ..before };
        let walked = Walked {
            by: [2 << 30, 512 << 20, 15 << 30, 2 << 30],
            total: (19 << 30) + (512 << 20),
            modules: 300 << 20,
            large: 9 << 30,
            large_count: 40,
        };
        let named = Named { card: 4 << 30, pipelines: 6 << 30, dstorage: 1 << 30, pc_pools: 2 << 30, heaps: 700 << 20 };
        let text = line(&now, &before, 5.0, Some(500), Some((&walked, &named)));
        assert_eq!(
            text,
            "memory: private_mb=20480 working_set_mb=10240 avail_commit_mb=4096 avail_phys_mb=2048 faults_per_s=1000 \
             hard_faults_per_s=100 walked_private_mb=19968 title_mb=2048 arena_mb=512 heap_mb=2048 dstorage_mb=1024 \
             host_mb=15360 card_mb=4096 pipelines_mb=6144 pc_pools_mb=2048 host_other_mb=3072 host_modules_mb=300 \
             host_heaps_mb=700 host_large_mb=9216 host_large_count=40"
        );
        // Without a walk, no owners; without hard faults, said so.
        let text = line(&now, &before, 5.0, None, None);
        assert!(text.ends_with("hard_faults_per_s=unknown"), "{text}");
        // Named parts past the host's share leave nothing, never an underflow.
        assert_eq!(Named { pipelines: 1 << 40, ..named }.host_other(1 << 30), 0);
    }
}
