//! The console's DirectStorage (`XCRDAPI.dll`): a factory that opens files
//! and creates request queues and status arrays the title polls. Its
//! interfaces have grown since 2020 (new interface ids, new slots); the
//! slots here are the ones the title calls, read from its call
//! sites. Slots nobody has needed yet log their offset.
//!
//! Submitted requests of every queue run on one pool of workers, as the
//! console's hardware runs them: in parallel, started in queue order,
//! queues served by weighted round robin over their priorities (about 10x
//! per level, counted in bytes), with at most the staging buffer's worth of
//! compressed source in flight. Each request reads its source (a file or
//! memory), inflates zlib data and/or unpacks BCPack data, and writes the
//! destination, an address (a request whose destination is physical pages
//! fails, [`execute`]). Completion is what stays
//! in order: a status entry is written once every request enqueued before
//! it on its queue has finished, with the first failure (in queue order)
//! since the previous status entry, or success.
//!
//! A BCPack request from a file is served from the decoded-result store
//! when it holds the same request's bytes, and its decoded bytes are kept
//! there when not ([`store`]). Plain zlib reads may reuse decoded bytes in RAM.
//! Diagnostics builds count the requests and their time ([`stats`]).
#![allow(non_snake_case)]
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::{CStr, c_char, c_void};
use std::os::windows::fs::FileExt;
use std::os::windows::io::FromRawHandle;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock};

use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
use windows_sys::Win32::System::Threading::{CreateEventW, ResetEvent, SetEvent};

use larp_formats::bcpack::{self, Tables};
use larp_gpu::mips::Destination;

mod inflate_cache;
mod join;
mod scratch;
mod stats;
mod store;
mod waits;
mod predict;

use stats::{Phase, Served, Stamp};

use super::xasync::{E_INVALIDARG, E_NOTIMPL, E_PENDING};
use super::xgameruntime::{Guid, HRESULT, Methods, Object, S_OK, add_ref, missing, put};
use crate::{HleModule, hle_export};

/// The factory interface the title asks for.
const FACTORY: Guid = Guid::new(
    0x6295_9d11,
    0xd45f,
    0x4884,
    [0xa0, 0xa3, 0xf7, 0x86, 0x2e, 0xa2, 0x43, 0xae],
);
const E_NOINTERFACE: HRESULT = 0x8000_4002_u32 as i32;
const E_ABORT: HRESULT = 0x8000_4004_u32 as i32;
const E_FAIL: HRESULT = 0x8000_4005_u32 as i32;
const E_OUTOFMEMORY: HRESULT = 0x8007_000E_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_HANDLE_EOF)`: the source ends early.
const END_OF_FILE: HRESULT = 0x8007_0026_u32 as i32;
/// `HRESULT_FROM_WIN32(ERROR_INVALID_DATA)`: a bad compressed stream.
const INVALID_DATA: HRESULT = 0x8007_000D_u32 as i32;

type Out = *mut *mut c_void;

static FACTORY_OBJECT: Object = Object::new("dstorage factory", &FACTORY_VTABLE);

pub extern "system" fn DStorageGetFactory(iid: *const Guid, out: Out) -> HRESULT {
    // SAFETY: the title passes a GUID (null tolerated).
    match unsafe { iid.as_ref() } {
        Some(&iid) if iid == FACTORY => {
            put(out, std::ptr::from_ref(&FACTORY_OBJECT).cast_mut().cast())
        }
        iid => {
            tracing::warn!(iid = ?iid.map(Guid::to_string), "DStorageGetFactory: unknown interface");
            E_NOINTERFACE
        }
    }
}

/// One of our objects with state: the runtime's object header (method
/// table first), a reference count, then `T`.
#[repr(C)]
struct Instance<T> {
    base: Object,
    refs: AtomicU32,
    state: T,
}

impl<T> Instance<T> {
    fn create(base: Object, state: T) -> *mut c_void {
        Box::into_raw(Box::new(Instance {
            base,
            refs: AtomicU32::new(1),
            state,
        }))
        .cast()
    }
}

extern "system" fn add_ref_instance<T>(this: *const Instance<T>) -> u32 {
    // SAFETY: an instance we created and the title still holds.
    unsafe { &*this }.refs.fetch_add(1, Ordering::Relaxed) + 1
}

extern "system" fn release<T>(this: *mut Instance<T>) -> u32 {
    // SAFETY: as above.
    let left = unsafe { &*this }.refs.fetch_sub(1, Ordering::AcqRel) - 1;
    if left == 0 {
        // SAFETY: the last reference; created by `Instance::create`.
        drop(unsafe { Box::from_raw(this) });
    }
    left
}

fn iid_text(iid: *const Guid) -> String {
    // SAFETY: the title passes a GUID (null tolerated).
    unsafe { iid.as_ref() }.map_or_else(|| "null".into(), Guid::to_string)
}

/// `HRESULT_FROM_WIN32` of a host error.
fn from_win32(error: &std::io::Error) -> HRESULT {
    error
        .raw_os_error()
        .map_or(E_INVALIDARG, |e| (0x8007_0000 | (e as u32 & 0xffff)) as i32)
}

// The factory.

type Factory = *const Object;

/// Opens `path` for reading; the file object owns the handle.
extern "system" fn open_file(_: Factory, path: *const u16, iid: *const Guid, out: Out) -> HRESULT {
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_SHARE_READ: u32 = 1;
    const OPEN_EXISTING: u32 = 3;
    if path.is_null() {
        return E_INVALIDARG;
    }
    // Goes through `files`, so paths on our virtual drives work too.
    let handle = super::files::CreateFileW(
        path,
        GENERIC_READ,
        FILE_SHARE_READ,
        std::ptr::null(),
        OPEN_EXISTING,
        0,
        std::ptr::null_mut(),
    );
    // SAFETY: the title passes a NUL-terminated path.
    let name = unsafe {
        let len = (0..).take_while(|&i| *path.add(i) != 0).count();
        String::from_utf16_lossy(std::slice::from_raw_parts(path, len))
    };
    if handle as isize == -1 {
        let error = std::io::Error::last_os_error();
        tracing::warn!(path = name, %error, "dstorage: opening a file failed");
        return from_win32(&error);
    }
    tracing::debug!(path = name, iid = iid_text(iid), "dstorage: file opened");
    // SAFETY: a handle we just opened and nobody else owns.
    let file = unsafe { std::fs::File::from_raw_handle(handle) };
    let id = store::FileId::of(&name, &file);
    let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), File::new(file, id));
    put(out, file)
}

/// `(capacity, name, iid, out)`.
extern "system" fn create_status_array(
    _: Factory,
    capacity: u32,
    name: *const c_char,
    iid: *const Guid,
    out: Out,
) -> HRESULT {
    tracing::debug!(
        capacity,
        name = text(name),
        iid = iid_text(iid),
        "dstorage: status array"
    );
    let entries = (0..capacity).map(|_| AtomicI32::new(S_OK)).collect();
    let waited = (0..capacity).map(|_| AtomicBool::new(false)).collect();
    let array = Instance::create(
        Object::new("dstorage status array", &STATUS_VTABLE),
        StatusArray { entries, waited },
    );
    put(out, array)
}

/// The queue's description: as in 2020 (source type, capacity, priority,
/// name), plus a field the title sets to 1.
#[repr(C)]
struct QueueDesc {
    source_type: u64,
    capacity: u16,
    priority: i8,
    name: *const c_char,
    unknown: u64,
}

extern "system" fn create_queue(
    _: Factory,
    desc: *const QueueDesc,
    iid: *const Guid,
    out: Out,
) -> HRESULT {
    // SAFETY: the title passes its description (null tolerated).
    let Some(desc) = (unsafe { desc.as_ref() }) else {
        return E_INVALIDARG;
    };
    let name = text(desc.name);
    tracing::info!(
        source = desc.source_type,
        capacity = desc.capacity,
        priority = desc.priority,
        name,
        unknown = desc.unknown,
        iid = iid_text(iid),
        "dstorage: queue"
    );
    let Some(scheduler) = scheduler() else {
        return E_OUTOFMEMORY;
    };
    let error_event = Arc::new(AtomicUsize::new(0));
    let mut lanes = scheduler.lock();
    let id = lanes.next_id;
    lanes.next_id += 1;
    let lane = Lane::with_desc(
        desc.source_type,
        desc.priority,
        desc.capacity,
        desc.unknown,
        Arc::clone(&error_event),
    );
    lanes.lanes.insert(id, lane);
    drop(lanes);
    put(
        out,
        Instance::create(
            Object::new("dstorage queue", &QUEUE_VTABLE),
            Queue { id, error_event },
        ),
    )
}

/// The title asks for 32 MiB and stops if this fails.
extern "system" fn set_staging_buffer_size(_: Factory, size: u32) -> HRESULT {
    tracing::debug!(size, "dstorage: staging buffer size");
    if let Some(scheduler) = scheduler() {
        let mut lanes = scheduler.lock();
        lanes.set_staging(u64::from(size), staging_floor());
        tracing::debug!(staging_bytes = lanes.staging, ahead_bytes = lanes.ahead_staging,
            "dstorage: effective staging budget");
        scheduler.wake(&lanes);
    }
    S_OK
}

fn text(name: *const c_char) -> String {
    if name.is_null() {
        return String::new();
    }
    // SAFETY: a NUL-terminated name from the title.
    unsafe { CStr::from_ptr(name) }
        .to_string_lossy()
        .into_owned()
}

static FACTORY_VTABLE: Methods<16> = Methods([
    missing::<0> as *const (),
    add_ref as *const (),
    add_ref as *const (),
    missing::<3> as *const (),            // 0x18 (2020: queue creation)
    open_file as *const (),               // 0x20
    create_status_array as *const (),     // 0x28
    missing::<6> as *const (),            // 0x30 (2020: CPU affinity)
    missing::<7> as *const (),            // 0x38 (2020: debug flags)
    set_staging_buffer_size as *const (), // 0x40
    missing::<9> as *const (),
    create_queue as *const (), // 0x50
    missing::<11> as *const (),
    missing::<12> as *const (),
    missing::<13> as *const (),
    missing::<14> as *const (),
    missing::<15> as *const (),
]);

// Files.

struct File {
    generation: u64,
    file: std::fs::File,
    /// Per-worker reopened handles so concurrent `seek_read` calls don't
    /// serialize on Windows' kernel `FILE_OBJECT` lock (#3951, ~4x faster).
    readers: Mutex<Vec<std::fs::File>>,
    no_readers: AtomicBool,
    /// What the decoded-result store knows it by (`None`: its size and
    /// time could not be read; nothing of it is stored).
    id: Option<store::FileId>,
}

impl File {
    fn new(file: std::fs::File, id: Option<store::FileId>) -> Self {
        static NEXT_OPEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        Self {
            generation: NEXT_OPEN.fetch_add(1, Ordering::Relaxed),
            file,
            readers: Mutex::new(Vec::new()),
            no_readers: AtomicBool::new(false),
            id,
        }
    }

    fn reader(&self) -> Option<std::fs::File> {
        if let Some(reader) = self.readers.lock().unwrap_or_else(|e| e.into_inner()).pop() {
            return Some(reader);
        }
        if self.no_readers.load(Ordering::Relaxed) {
            return None;
        }
        match reopen_read(&self.file) {
            Ok(file) => Some(file),
            Err(error) => {
                if !self.no_readers.swap(true, Ordering::Relaxed) {
                    tracing::debug!(%error, "dstorage: ReOpenFile failed; using shared handle");
                }
                None
            }
        }
    }
}

fn reopen_read(file: &std::fs::File) -> std::io::Result<std::fs::File> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, ReOpenFile};
    const GENERIC_READ: u32 = 0x8000_0000;
    // SAFETY: file is live, and ReOpenFile returns a separately owned handle.
    let handle = unsafe { ReOpenFile(file.as_raw_handle(), GENERIC_READ, FILE_SHARE_READ, 0) };
    if handle.is_null() || handle == INVALID_HANDLE_VALUE {
        return Err(std::io::Error::last_os_error());
    }
    Ok(unsafe { std::fs::File::from_raw_handle(handle) })
}

static FILE_VTABLE: Methods<8> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<File> as *const (),
    release::<File> as *const (),
    missing::<3> as *const (),
    missing::<4> as *const (),
    missing::<5> as *const (),
    missing::<6> as *const (),
    missing::<7> as *const (),
]);

// Status arrays.

struct StatusArray {
    entries: Box<[AtomicI32]>,
    /// The title asked for the entry while it was pending: it is blocked on
    /// the reads before it ([`Lane::blocked_before`]). Cleared when the
    /// entry is enqueued again.
    waited: Box<[AtomicBool]>,
}

type Array = *mut Instance<StatusArray>;

/// The result of the requests before entry `index`: pending, the first
/// failure, or success.
extern "system" fn status_result(this: Array, index: u32) -> HRESULT {
    // SAFETY: an array we created and the title still holds.
    let state = &unsafe { &*this }.state;
    let result = state
        .entries
        .get(index as usize)
        .map_or(E_INVALIDARG, |e| e.load(Ordering::Acquire));
    if result == E_PENDING
        && let Some(waited) = state.waited.get(index as usize)
        && !waited.swap(true, Ordering::AcqRel)
        && let Some(scheduler) = scheduler()
    {
        // The first ask while pending: its reads go first now, and a worker
        // kept for such reads may start one. Taken under the lock, so a
        // worker that looked before the flag was set is waiting already.
        let mut lanes = scheduler.lock();
        waits::asked(lanes.moved_up(this, index));
        lanes.lend_to_reads(this, index);
        scheduler.wake(&lanes);
    }
    result
}

/// The title polls this (entry 0, a `Sleep(1)` loop) and never
/// reads the result itself.
extern "system" fn is_complete(this: Array, index: u32) -> bool {
    status_result(this, index) != E_PENDING
}

static STATUS_VTABLE: Methods<5> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<StatusArray> as *const (),
    release::<StatusArray> as *const (),
    is_complete as *const (),   // 0x18
    status_result as *const (), // 0x20
]);

// Queues.

/// A queue object: its lane in the scheduler.
struct Queue {
    id: u64,
    error_event: Arc<AtomicUsize>,
}

impl Drop for Queue {
    fn drop(&mut self) {
        close_lane(self.id);
        let h = self.error_event.swap(0, Ordering::AcqRel);
        if h != 0 {
            // SAFETY: Win32 event created by `CreateEventW` on this queue and owned until `Drop`.
            unsafe { CloseHandle(h as HANDLE) };
        }
    }
}

/// Retained title D3D12 fence to signal once earlier DirectStorage requests complete.
struct FenceSignal {
    retained: usize,
    value: u64,
}

impl FenceSignal {
    fn signal(mut self) {
        let retained = std::mem::replace(&mut self.retained, 0);
        if retained != 0 {
            larp_gpu::fence::signal_title_fence(retained, self.value);
        }
    }
}

impl Drop for FenceSignal {
    fn drop(&mut self) {
        if self.retained != 0 {
            larp_gpu::fence::release_title_fence(self.retained);
            self.retained = 0;
        }
    }
}

// Keep each lane's fence signals in submission order without holding the
// storage scheduler across a signal (which can release held GPU work).
#[derive(Default)]
struct SignalDispatch {
    pending: std::sync::Mutex<(bool, VecDeque<FenceSignal>)>,
}

impl SignalDispatch {
    fn enqueue(self: &Arc<Self>, signal: FenceSignal, ready: &mut Vec<Arc<Self>>) {
        let mut state = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        state.1.push_back(signal);
        if !state.0 {
            state.0 = true;
            ready.push(self.clone());
        }
    }

    fn drain(&self, scheduler: &Scheduler) {
        loop {
            let mut state = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            let Some(signal) = state.1.pop_front() else {
                state.0 = false;
                drop(state);
                // Pair with the queue's capacity predicate under its lock.
                let _lanes = scheduler.lock();
                scheduler.finished.notify_all();
                return;
            };
            drop(state);
            signal.signal();
        }
    }

    fn entries(&self) -> usize {
        let state = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        // A dispatcher that owns the lane also counts its in-hand signal.
        state.1.len() + usize::from(state.0)
    }
}

type QueueRef = *const Instance<Queue>;

/// Every queue's requests, run by a pool of workers.
struct Scheduler {
    lanes: Mutex<Lanes>,
    /// Requests to start, or staging space freed: for the workers that
    /// start any read.
    work: Condvar,
    /// The same, for the workers kept for blocked reads
    /// ([`reserved_workers`]).
    blocked_work: Condvar,
    /// A request finished (for full queues and `close`).
    finished: Condvar,
}

/// Priority weights per class (low, normal, high and real-time), as the
/// console's: about 10x per level, counted against request sizes.
const COST: [u64; 4] = [1000, 100, 10, 1];
/// The console's default staging buffer.
const STAGING: u64 = 32 << 20;

fn staging_floor_for(ram_gib: Option<u64>) -> u64 {
    match ram_gib {
        Some(32..) => 128 << 20,
        Some(16..) => 64 << 20,
        _ => STAGING,
    }
}

fn staging_floor() -> Option<u64> {
    static FLOOR: OnceLock<Option<u64>> = OnceLock::new();
    *FLOOR.get_or_init(|| {
        larp_gpu::enabled_by_default("DAIRI_DSTORAGE_ADAPTIVE_STAGING")
            .then(|| staging_floor_for(total_ram_gib()))
    })
}
/// Maximum smaller requests that may bypass a blocked minimum-virtual-time
/// winner before `Lanes::start` pauses bypasses so in-flight staging drains.
const MAX_HOL_BYPASS: usize = 4;

#[derive(Clone, Copy)]
struct BlockedWinner {
    lane: u64,
    seq: u64,
    bypasses: usize,
}

struct Lanes {
    lanes: HashMap<u64, Lane>,
    next_id: u64,
    /// Submission order over all queues.
    next_seq: u64,
    /// Bytes of staging held by running requests, and the limit for the
    /// reads the title is blocked on.
    staged: u64,
    staging: u64,
    /// Of `staged`, the bytes held by reads ahead of need, and their own
    /// limit (half the staging buffer): a burst of reads ahead never
    /// leaves a blocked read waiting for staging space, which blocked reads
    /// have a full buffer's worth of to themselves.
    staged_ahead: u64,
    ahead_staging: u64,
    adaptive_staging: bool,
    /// A start waited for staging space since the last finish.
    starved: bool,
    /// Blocked minimum-virtual-time winner and its bypass count for HoL fairness.
    blocked: Option<BlockedWinner>,
    /// Weighted round robin: each class's virtual time (bytes × cost), and
    /// the time of the last start; within a class, the lane clock of the
    /// last start.
    clock: [u64; 4],
    now: u64,
    lane_now: [u64; 4],
    /// A lane whose oldest read waited this long offers it next, newest
    /// first or not ([`Lane::next_read`]).
    oldest_first_after: std::time::Duration,
    /// A blocked read that waited this long goes before the other blocked
    /// reads ([`BLOCKED_AGED`]).
    blocked_aged: std::time::Duration,
}

/// A read the title is blocked on that has waited this long goes before
/// every other blocked read, oldest first: the summary counts a read this
/// late (`larp_gpu::note_dstorage_read`). Younger blocked reads go those of
/// the status nearest done first ([`Lane::blocked_left`]).
const BLOCKED_AGED: std::time::Duration = std::time::Duration::from_millis(250);

/// A read no status the title waits on covers, older than this, goes
/// before newer ones of its queue: the summary's queue wait target is a
/// tenth of a second.
const OLDEST_FIRST_AFTER: std::time::Duration = std::time::Duration::from_millis(100);

/// A queue's requests in the scheduler.
struct Lane {
    desc_source_type: u64,
    desc_priority: i8,
    desc_unknown: u64,
    class: usize,
    capacity: usize,
    /// Bytes started, for round robin among the lanes of a class.
    clock: u64,
    /// Enqueued, not yet submitted.
    unsubmitted: Vec<Command>,
    /// Submitted, by sequence number: reads not started (with when they
    /// were submitted, and their destination: [`Command::Read`]), status
    /// entries not written, fence signals, reads running, and failures not yet reported.
    reads: VecDeque<(u64, QueuedRequest, Stamp, Option<Destination>)>,
    statuses: VecDeque<(u64, Status)>,
    signals: VecDeque<(u64, FenceSignal)>,
    dispatch: Arc<SignalDispatch>,
    /// Reads running, each with its destination range if it names an
    /// address ([`Request::address_destination`]).
    running: BTreeMap<u64, RunningRead>,
    // Cancelled submitted mip reads still completing their destination holds.
    retiring: BTreeSet<u64>,
    failures: BTreeMap<u64, HRESULT>,
    error_event: Arc<AtomicUsize>,
    error_count: u32,
    first_error: HRESULT,
    closed: bool,
}

// SAFETY: requests point into title memory and our own objects, which stay
// valid until the title has seen them complete; status arrays count their
// references atomically.
unsafe impl Send for Lane {}

struct RunningRead {
    destination: Option<(usize, usize)>,
    producer: Option<larp_gpu::deadline::Producer>,
    loan: Option<larp_gpu::deadline::Loan>,
    tag: u64,
    cancel: Option<Arc<join::Cancellation>>,
}

/// A read a worker runs.
struct Job {
    lane: u64,
    /// Its queue's priority class: 0 low, 1 normal, 2 high, 3 real-time.
    class: usize,
    seq: u64,
    request: QueuedRequest,
    /// Its destination ([`Command::Read`]), taken when it has run.
    into: Option<Destination>,
    staging: u64,
    queued: Stamp,
    /// The title was waiting on a status entry after it when it started.
    blocked: bool,
    cancel: Option<Arc<join::Cancellation>>,
}

// SAFETY: as for `Lane`.
unsafe impl Send for Job {}

#[cfg(windows)]
fn total_ram_gib() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut mem = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: `dwLength` is initialized to the struct size and Windows fills the buffer.
    (unsafe { GlobalMemoryStatusEx(&mut mem) } != 0).then_some(mem.ullTotalPhys >> 30)
}

#[cfg(not(windows))]
fn total_ram_gib() -> Option<u64> {
    None
}

/// Physical-RAM worker tiers matching `larp_gpu::pipeline::make::memory_cap`.
///
/// RAM shared with pipeline compilation, staging and per-worker decode
/// buffers limits the default worker pool. Explicit worker overrides
/// still take precedence. Workers run at normal priority for streaming.
fn memory_cap(ram_gib: Option<u64>) -> usize {
    match ram_gib {
        Some(gb) if gb <= 16 => 4,
        Some(gb) if gb <= 24 => 6,
        Some(gb) if gb <= 32 => 12,
        Some(gb) if gb <= 64 => 16,
        Some(_) => 24,
        None => 8,
    }
}

fn dstorage_workers_for(ram_gib: Option<u64>, parallelism: usize) -> usize {
    parallelism.max(1).min(memory_cap(ram_gib))
}

// On smaller CPUs a burst of ordinary reads can occupy every logical
// processor alongside title recording and list translation. Keep normal
// priority for audio and streaming progress, and leave dedicated E-core
// placement and explicit worker overrides alone. Two workers on a 6C/12T
// host kept the camera transition smooth even on the initial cache miss.
fn streaming_workers(base: usize, parallelism: usize, ecores: usize) -> usize {
    if ecores >= 4 {
        base.min(ecores)
    } else if parallelism <= 12 {
        base.min(2)
    } else {
        base
    }
}

/// Workers that may inflate or unpack at once ([`decode_slots`]): the
/// others wait for a slot at the decode, still free to read their next
/// sources. A worker's read is I/O; its decode is a core's worth of work
/// for as long as it lasts.
///
/// By default every started worker may decode: the workers run at
/// BELOW_NORMAL priority (or on E-cores, [`work`]), so they cannot preempt
/// the title's render threads or the list translators, and a cap below the
/// workers only made decodes queue for a slot (1,300 waits, 733 ms over an
/// 8-minute drive with 8 slots on an 8C/16T CPU) while vehicle and world
/// streaming waited behind them. `DAIRI_EXP_DSTORAGE_SLOTS=<1..=16>`
/// (`overridden`) caps the count for A/B runs; never more than the workers.
fn decode_slots(workers: usize, overridden: Option<usize>) -> usize {
    let workers = workers.max(1);
    overridden.map_or(workers, |n| n.min(workers))
}

/// `DAIRI_EXP_DSTORAGE_SLOTS`'s value: a count of 1 to 16, quoted or not,
/// else none.
fn slots_override(value: Option<&str>) -> Option<usize> {
    larp_gpu::env_value_unquoted(value?).parse::<usize>().ok().filter(|n| (1..=16).contains(n))
}

/// A counting gate over the decodes ([`decode_slots`]): a decode for a
/// read the title is blocked on takes the next free slot before any read
/// ahead waiting for one.
struct Slots {
    /// Free slots, and decodes for blocked reads waiting for one.
    free: Mutex<(usize, usize)>,
    freed: Condvar,
}

impl Slots {
    const fn new(n: usize) -> Self {
        Slots { free: Mutex::new((n, 0)), freed: Condvar::new() }
    }

    /// Whether a decode may take a slot now: one is free, and a read ahead
    /// leaves it to any blocked read waiting.
    fn may_take(free: usize, blocked_waiting: usize, blocked: bool) -> bool {
        free > 0 && (blocked || blocked_waiting == 0)
    }

    #[cfg(test)]
    fn take(&self, blocked: bool) -> SlotHeld<'_> {
        self.take_with(|| blocked)
    }

    /// As [`Slots::take`], re-reading `blocked` at each wake: a read ahead
    /// whose shared decode a blocked read joined meanwhile ([`join`]) is
    /// counted and served as blocked from then on. Blocked never reverts.
    fn take_with(&self, blocked: impl Fn() -> bool) -> SlotHeld<'_> {
        let mut free = self.free.lock().unwrap_or_else(|e| e.into_inner());
        let mut counted = false;
        let mut waiting = None;
        loop {
            let now_blocked = counted || blocked();
            if Self::may_take(free.0, free.1, now_blocked) {
                break;
            }
            if now_blocked && !counted {
                free.1 += 1;
                counted = true;
            }
            // A decode waits for a slot: counted for the session summary.
            waiting.get_or_insert_with(std::time::Instant::now);
            free = self.freed.wait(free).unwrap_or_else(|e| e.into_inner());
        }
        free.1 -= usize::from(counted);
        if let Some(waiting) = waiting {
            larp_gpu::note_dstorage_slot_wait(waiting.elapsed());
        }
        free.0 -= 1;
        SlotHeld(self)
    }

    /// Wakes every slot waiter to re-read its demand, under the lock so a
    /// waiter between its check and its wait cannot miss it.
    fn wake(&self) {
        drop(self.free.lock().unwrap_or_else(|e| e.into_inner()));
        self.freed.notify_all();
    }
}

/// A decode slot, given back when dropped.
struct SlotHeld<'a>(&'a Slots);

impl Drop for SlotHeld<'_> {
    fn drop(&mut self) {
        self.0.free.lock().unwrap_or_else(|e| e.into_inner()).0 += 1;
        // Blocked decodes and reads ahead wait on the one condition: all
        // look, the blocked one takes it.
        self.0.freed.notify_all();
    }
}

thread_local! {
    /// Whether this worker's read is one the title is blocked on, for its
    /// decode slot ([`Slots::take`]).
    static DECODING_BLOCKED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// The decode slots, sized when the workers start ([`scheduler`]); until
/// then (and with no scheduler) a decode takes none.
static DECODE: OnceLock<Slots> = OnceLock::new();

/// Holds a decode slot for an inflate or an unpack ([`decode_slots`]).
fn decode_slot() -> Option<SlotHeld<'static>> {
    DECODE.get().map(|slots| slots.take_with(|| DECODING_BLOCKED.get() || join::leader_demanded()))
}

/// A blocked read joined a shared decode: its leader may wait for a slot.
fn wake_decode_slots() {
    if let Some(slots) = DECODE.get() {
        slots.wake();
    }
}

/// The scheduler, with its workers started on first use; `None` if not
/// even one worker could start.
fn scheduler() -> Option<&'static Scheduler> {
    static SCHEDULER: OnceLock<Option<Scheduler>> = OnceLock::new();
    static STARTED: std::sync::Once = std::sync::Once::new();
    let scheduler = SCHEDULER
        .get_or_init(|| {
            Some(Scheduler {
                lanes: Mutex::new(Lanes {
                    lanes: HashMap::new(),
                    next_id: 0,
                    next_seq: 0,
                    staged: 0,
                    staging: staging_floor().unwrap_or(STAGING),
                    staged_ahead: 0,
                    ahead_staging: staging_floor().unwrap_or(STAGING) / 2,
                    adaptive_staging: staging_floor().is_some(),
                    starved: false,
                    blocked: None,
                    clock: [0; 4],
                    now: 0,
                    lane_now: [0; 4],
                    oldest_first_after: OLDEST_FIRST_AFTER,
                    blocked_aged: BLOCKED_AGED,
                }),
                work: Condvar::new(),
                blocked_work: Condvar::new(),
                finished: Condvar::new(),
            })
        })
        .as_ref()?;
    STARTED.call_once(|| {
        let parallelism = std::thread::available_parallelism().map_or(4, |n| n.get());
        let ecores = crate::modules::placement::background_ecores_count();
        let explicit = std::env::var("LARP_DSTORAGE_WORKERS")
            .or_else(|_| std::env::var("DARNER_DSTORAGE_WORKERS"))
            .ok()
            .and_then(|n| n.trim().parse::<usize>().ok());
        let workers = explicit
            .map_or_else(
                || {
                    let base = dstorage_workers_for(total_ram_gib(), parallelism);
                    streaming_workers(base, parallelism, ecores)
                },
                |n| n.clamp(1, 64),
            );
        let reserved = reserved_workers(workers);
        let started = (0..workers)
            .filter(|&i| {
                let kept = i >= workers - reserved;
                std::thread::Builder::new()
                    .name(if kept { format!("dstorage {i} blocked") } else { format!("dstorage {i}") })
                    .spawn(move || work(scheduler, kept, i, workers - reserved))
                    .is_ok()
            })
            .count();
        let asked = std::env::var("DAIRI_EXP_DSTORAGE_SLOTS").ok();
        let overridden = slots_override(asked.as_deref());
        if asked.is_some() && overridden.is_none() {
            tracing::warn!(value = ?asked, "dstorage: DAIRI_EXP_DSTORAGE_SLOTS is not a count of 1 to 16; ignored");
        }
        let slots = decode_slots(started, overridden);
        // Each worker decodes at most one request at a time and the stages
        // release their slots before handing off. Gate only a smaller pool.
        if slots < started || started == 0 {
            let _ = DECODE.set(Slots::new(slots));
        }
        tracing::info!(
            staging_floor_bytes = staging_floor().unwrap_or(STAGING),
            adaptive_staging = staging_floor().is_some(),
            decode_gate = DECODE.get().is_some(),
            "dstorage: staging policy"
        );
        // What the memory line names as DirectStorage's: decoded data kept
        // for re-reads and data waiting for the store's writer.
        larp_gpu::on_dstorage_bytes(|| inflate_cache::held() + store::pending_bytes() + join::held());
        // Under memory pressure the decoded working set shrinks to a quarter.
        let _ = RUNNING.set(scheduler);
        larp_gpu::on_pressure(storage_pressure);
        if overridden.is_some() {
            tracing::info!(workers = started, decode_slots = slots, "dstorage: decode slots set by DAIRI_EXP_DSTORAGE_SLOTS");
        } else {
            tracing::info!(workers = started, kept_for_blocked_reads = reserved, decode_slots = slots, "dstorage: workers");
        }
        larp_gpu::on_every_report(waits::report);
        larp_gpu::on_every_report(store::line);
        #[cfg(feature = "diagnostics")]
        larp_gpu::on_report(stats::report);
    });
    Some(scheduler)
}

/// The DirectStorage giver: shrinks the shared and inflate working sets and
/// stops workers keeping scratch. Idle workers keep theirs until woken, so
/// they are woken once when pressure begins, under the lock: a worker
/// deciding to sleep sees the new state or is already waiting.
/// The scheduler once its workers started, for the pressure giver: never
/// `scheduler()`, whose start-up may be waiting on the givers' lock.
static RUNNING: OnceLock<&'static Scheduler> = OnceLock::new();

fn storage_pressure(pressed: bool) -> u64 {
    join::pressure(pressed);
    if scratch::pressure(pressed)
        && let Some(scheduler) = RUNNING.get()
    {
        drop(scheduler.lock());
        scheduler.work.notify_all();
        scheduler.blocked_work.notify_all();
    }
    inflate_cache::pressure(pressed)
}

impl Scheduler {
    fn lock(&self) -> MutexGuard<'_, Lanes> {
        self.lanes.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Wakes one idle worker if a read waits, and one kept for blocked
    /// reads if a blocked read waits ([`Lanes::wanted`]), under the lock.
    /// A worker that starts a read calls this again, so a burst wakes
    /// workers one by one as they are needed and never all of them for each
    /// read (until 2.4.0 every submit and every first ask of a status woke
    /// the whole pool, and the workers with nothing to do went back to
    /// sleep after taking a turn on a crowded processor).
    fn wake(&self, lanes: &Lanes) {
        let (any, blocked) = lanes.wanted();
        if any {
            self.work.notify_one();
        }
        if blocked {
            self.blocked_work.notify_one();
        }
    }
}

/// Keeps BCPack and zlib requests' decoded bytes in `dir` (a folder of the
/// cache) across runs ([`store`]).
pub fn use_cache(dir: std::path::PathBuf) {
    store::open(dir);
    larp_gpu::on_every_report(predict::report);
}

/// Requests waiting for a worker and running, over every queue.
#[cfg(feature = "diagnostics")]
fn depth_now() -> (usize, usize) {
    let Some(scheduler) = scheduler() else {
        return (0, 0);
    };
    let lanes = scheduler.lock();
    lanes
        .lanes
        .values()
        .fold((0, 0), |(w, r), l| (w + l.reads.len(), r + l.running.len()))
}

/// Whether reads of priority class `class` are urgent: high (2) and
/// real-time (3) queues.
fn urgent_class(class: usize) -> bool {
    class >= 2
}

/// Workers that start only reads the title is blocked on, so one is free
/// for them while the others decode a burst: one in six, at least one when
/// there are two or more workers. The decode slots stay one per worker.
fn reserved_workers(workers: usize) -> usize {
    if workers < 2 { 0 } else { (workers / 6).max(1) }
}

/// A worker: runs the next read of the most deserving queue; one kept for
/// blocked reads (`reserved`) runs only those.
fn work(scheduler: &'static Scheduler, reserved: bool, index: usize, ahead: usize) {
    // A worker kept for blocked reads serves the title's waits; the others
    // read ahead (`larp_gpu::governor`).
    larp_gpu::governor::register(if reserved {
        larp_gpu::governor::Class::FrameCritical
    } else {
        larp_gpu::governor::Class::Background
    });
    if larp_gpu::deadline::enabled() {
        let _ = larp_gpu::deadline::Producer::register();
    }
    let isolate_bulk = crate::modules::placement::storage_placement_enabled();
    crate::modules::placement::configure_background_worker(!reserved || !isolate_bulk);
    // A worker kept for blocked reads waits for one above the title's
    // threads (`placement::worker_urgency`): woken at BELOW_NORMAL it would
    // queue behind them before it could raise itself.
    if let Some(urgent) = crate::modules::placement::worker_urgency(reserved, None, true) {
        crate::modules::placement::set_background_urgent(urgent);
    }
    let wakes = if reserved { &scheduler.blocked_work } else { &scheduler.work };
    let mut lanes = scheduler.lock();
    loop {
        let Some(mut job) = lanes.start_for(reserved) else {
            // Any other idle worker gives back its place above the title's
            // threads (`placement::above_places`) for the next blocked read.
            if let Some(urgent) = crate::modules::placement::worker_urgency(reserved, None, false) {
                crate::modules::placement::set_background_urgent(urgent);
            }
            scratch::release_if_pressed();
            lanes = wakes.wait(lanes).unwrap_or_else(|e| e.into_inner());
            continue;
        };
        // More to start: the next idle worker takes it.
        scheduler.wake(&lanes);
        let asks = waits::asks();
        drop(lanes);
        // A read the title is blocked on runs above the title's NORMAL
        // threads while one of a bounded number of places is free, else at
        // NORMAL (`placement::set_background_urgent`): the title's thread
        // sleeps until its bytes land, so it is the frame's critical path.
        // The rest stay BELOW_NORMAL. Every late read of both playtests
        // came from a high or real-time queue (dstorage_reads_late equal to
        // dstorage_urgent_reads_late), so the class alone raised them all.
        if let Some(urgent) = crate::modules::placement::worker_urgency(reserved, Some(job.blocked), false) {
            crate::modules::placement::set_background_urgent(urgent);
        }
        // A read ahead of need gives the processors to the frame while it
        // is prepared and short of them; a blocked read never waits here.
        if !job.blocked {
            larp_gpu::governor::pace_until(index, ahead, || waits::asks() != asks);
        }
        // Recheck after pacing and after source I/O. A title wait can begin
        // during either and should boost the decode before it starts.
        let (lane, seq, staging) = (job.lane, job.seq, job.staging);
        let mut checked_asks = asks;
        let mut refresh_demand = |blocked: &mut bool| {
            let asks = waits::asks();
            // A blocked follower joined the shared decode this worker leads.
            let demanded = !*blocked && join::leader_demanded();
            if *blocked || (!demanded && checked_asks == asks) {
                return;
            }
            checked_asks = asks;
            let promoted = scheduler.lock().promote(lane, seq, staging, blocked, demanded);
            if promoted {
                waits::promoted_running();
                crate::modules::placement::set_background_urgent(true);
                if isolate_bulk {
                    crate::modules::placement::place_storage_worker(true);
                }
                DECODING_BLOCKED.set(true);
            }
        };
        refresh_demand(&mut job.blocked);
        if isolate_bulk && !reserved {
            crate::modules::placement::place_storage_worker(job.blocked);
        }
        let waited = job.queued.elapsed();
        waits::queued(job.blocked, waited);
        DECODING_BLOCKED.set(job.blocked);
        stats::started(job.queued);
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let mut result = execute(&job.request, job.into.as_ref(), job.cancel.as_deref(), || {
                refresh_demand(&mut job.blocked);
            });
            // Release source staging budget before synchronous mip landing so another
            // queued read can enter staging without waiting on GPU upload scheduling.
            if matches!(job.into, Some(Destination::Buffer(_))) && job.staging > 0 {
                let mut lanes = scheduler.lock();
                lanes.release_staging(&mut job);
                if std::mem::take(&mut lanes.starved) {
                    scheduler.wake(&lanes);
                }
            }
            // A read into a mip handle's transient buffer: its bytes are in
            // (or failed), and the buffer it completes is detiled and its copy
            // queued here, before the status entry after it is written
            // (`Lanes::finish`): a view the title writes after the status never
            // names a level whose copy is not queued. Its hold on the buffer's
            // memory goes with it.
            if let Some(into @ Destination::Buffer(_)) = job.into.take() {
                let start = std::time::Instant::now();
                if !larp_gpu::mips::landed(into, result.is_ok()) && result.is_ok() {
                    result = Err(E_FAIL);
                }
                waits::mip_landed(start.elapsed());
            }
            result
        }));
        let result = match caught {
            Ok(result) => result,
            Err(_) => {
                tracing::error!("dstorage: worker panicked executing request; failing with E_FAIL");
                if let Some(into) = job.into.take() {
                    larp_gpu::mips::landed(into, false);
                }
                Err(E_FAIL)
            }
        };
        // From its submission to its bytes landed (a mip read's detiled and
        // its copy queued), and how long of that it waited for a worker.
        larp_gpu::note_dstorage_read(urgent_class(job.class), job.blocked, waited, job.queued.elapsed());
        stats::finished(&job.request, *result.as_ref().unwrap_or(&Served::Failed));
        // Release the file handle before taking the scheduler lock and before
        // `Lanes::finish` publishes status completion (larp #5461).
        job.request.release_file();
        let mut ready_signals: Vec<Arc<SignalDispatch>> = Vec::new();
        lanes = scheduler.lock();
        lanes.finish_with_signals(&job, result.map(drop), &mut ready_signals);
        if std::mem::take(&mut lanes.starved) {
            scheduler.wake(&lanes);
        }
        scheduler.finished.notify_all();
        if !ready_signals.is_empty() {
            drop(lanes);
            for sig in ready_signals {
                sig.drain(scheduler);
            }
            lanes = scheduler.lock();
        }
    }
}

impl Lanes {
    fn set_staging(&mut self, requested: u64, floor: Option<u64>) {
        self.staging = requested;
        if let Some(floor) = floor {
            if requested != 0 {
                self.staging = requested.max(floor);
            }
            self.ahead_staging = self.staging / 2;
        }
    }

    fn staging_budget(&self, pressured: bool) -> (u64, u64) {
        if self.adaptive_staging && pressured {
            return (self.staging.min(STAGING), self.ahead_staging.min(STAGING / 2));
        }
        (self.staging, self.ahead_staging)
    }
    /// Starts the next read of the class with the least virtual time, from
    /// its lane that has started the fewest bytes, if the staging buffer
    /// has room for it (or nothing else holds any). If the winning lane's
    /// front request exceeds remaining staging, allows up to `MAX_HOL_BYPASS`
    /// smaller requests from a bounded lookahead in any lane to bypass, then pauses bypasses
    /// until in-flight staging drains enough for the blocked winner (or
    /// `staged == 0` for oversized requests).
    #[cfg(test)]
    fn start(&mut self) -> Option<Job> {
        self.start_for(false)
    }

    /// Whether a read waits for a worker, and whether one the title is
    /// blocked on does (one a worker kept for those may start), as
    /// [`Lanes::start_for`] picks them.
    fn wanted(&self) -> (bool, bool) {
        let after = self.oldest_first_after;
        self.lanes.values().fold((false, false), |(any, blocked), l| match l.next_read(after) {
            Some((_, _, waits)) => (true, blocked || waits),
            None => (any, blocked),
        })
    }

    /// As [`Lanes::start`], for a worker: one kept for blocked reads
    /// (`reserved`) starts only a read the title waits on.
    ///
    /// Reads the title is blocked on (a status entry after them asked for
    /// while pending) go first, by the weighted round robin among them;
    /// then the rest by it, each lane offering its newest read unless its
    /// oldest has waited [`OLDEST_FIRST_AFTER`] ([`Lane::next_read`]).
    fn start_for(&mut self, reserved: bool) -> Option<Job> {
        let after = self.oldest_first_after;
        if let Some(blocked) = self.blocked {
            let still_next = self
                .lanes
                .get(&blocked.lane)
                .and_then(|l| l.next_read(after))
                .is_some_and(|(seq, ..)| seq == blocked.seq);
            if !still_next {
                self.blocked = None;
            }
        }

        let clock = self.clock;
        let aged = self.blocked_aged;
        let (staged, ahead) = (self.staged, self.staged_ahead);
        let (staging, ahead_staging) = self.staging_budget(scratch::pressured());
        // Reads the title is blocked on first. Among them, one that has
        // waited BLOCKED_AGED goes first, the oldest; else the read of the
        // queue with the fewest reads left before the status the title
        // waits on, so a status lands as soon as it can instead of every
        // waited status creeping forward together (the weighted round robin
        // spread the workers over all of them, and each waited the longest).
        // The reads ahead go by the weighted round robin, on equal virtual
        // time the higher class first.
        let key = |l: &Lane, seq: u64, at: usize, waits: bool| {
            let (young, order) = if !waits {
                (false, 0)
            } else {
                let age = l.reads[at].2.elapsed();
                if age >= aged {
                    (false, u64::MAX - u64::try_from(age.as_micros()).unwrap_or(u64::MAX))
                } else {
                    (true, l.blocked_left() as u64)
                }
            };
            (!waits, young, order, clock[l.class], std::cmp::Reverse(l.class), l.clock, seq)
        };
        let fits = |bytes: u64, waits: bool| {
            if waits {
                let held = staged - ahead;
                held == 0 || held.saturating_add(bytes) <= staging
            } else {
                staged == 0 || (ahead.saturating_add(bytes) <= ahead_staging && staged.saturating_add(bytes) <= staging)
            }
        };

        let (_, winner_id, winner_seq, winner_at, winner_staging, winner_waits) = self
            .lanes
            .iter()
            .filter_map(|(&id, l)| {
                let (seq, at, waits) = l.next_read(after)?;
                (waits || !reserved).then(|| (key(l, seq, at, waits), id, seq, at, staging_bytes(&l.reads[at].1), waits))
            })
            .min_by_key(|e| e.0)?;

        let (id, at, blocked) = if fits(winner_staging, winner_waits) {
            if self.blocked.is_some_and(|b| b.seq == winner_seq) {
                self.blocked = None;
            }
            (winner_id, winner_at, winner_waits)
        } else {
            // Preserve accumulated bypasses if another blocked leader takes
            // over while `staged > 0` so alternating leaders cannot starve.
            let bypasses = self.blocked.map_or(0, |b| b.bypasses);
            if self.blocked.is_none_or(|b| b.seq != winner_seq) {
                self.blocked = Some(BlockedWinner {
                    lane: winner_id,
                    seq: winner_seq,
                    bypasses,
                });
            }
            if bypasses >= MAX_HOL_BYPASS {
                self.starved = true;
                stats::refused();
                waits::refused(winner_waits);
                return None;
            }
            // A read ahead never passes a blocked read waiting for space.
            let Some(bypass) = self
                .lanes
                .iter()
                .filter_map(|(&id, l)| {
                    let (_, preferred, _) = l.next_read(after)?;
                    let before = l.blocked_before();
                    // Search from the lane's preferred end. The existing
                    // bypass limit still protects the staging winner.
                    (0..l.reads.len().min(16)).find_map(|step| {
                        let at = if preferred == 0 { step } else { l.reads.len() - 1 - step };
                        let (seq, request, _, _) = &l.reads[at];
                        let waits = before.is_some_and(|before| *seq < before);
                        ((waits || !reserved) && (waits || !winner_waits) && fits(staging_bytes(request), waits))
                            .then_some((key(l, *seq, at, waits), id, at, waits))
                    })
                })
                .min_by_key(|e| e.0)
                .map(|(_, id, at, waits)| (id, at, waits))
            else {
                self.starved = true;
                stats::refused();
                waits::refused(winner_waits);
                return None;
            };
            if let Some(blocked) = &mut self.blocked {
                blocked.bypasses += 1;
            }
            bypass
        };
        let lane = self.lanes.get_mut(&id)?;
        let class = lane.class;
        let (seq, request, queued, into) = lane.reads.remove(at)?;
        let staging = staging_bytes(&request);
        let producer = larp_gpu::deadline::Producer::registered();
        let loan = if blocked { producer.as_ref().and_then(|p| p.critical()) } else { None };
        let cancel = Some(Arc::new(join::Cancellation::default()));
        lane.running.insert(seq, RunningRead { destination: request.address_destination(), producer, loan, tag: request.tag, cancel: cancel.clone() });
        self.staged += staging;
        if !blocked {
            self.staged_ahead += staging;
        }
        let size = u64::from(request.destination_size.max(request.source_size)).max(1);
        self.now = self.clock[class];
        self.clock[class] += size * COST[class];
        self.lane_now[class] = lane.clock;
        lane.clock += size;
        Some(Job {
            lane: id,
            class,
            seq,
            request,
            into,
            staging,
            queued,
            blocked,
            cancel,
        })
    }

    fn release_staging(&mut self, job: &mut Job) {
        let bytes = std::mem::take(&mut job.staging);
        self.give_back(bytes, job.blocked);
    }

    fn give_back(&mut self, bytes: u64, blocked: bool) {
        self.staged -= bytes;
        if !blocked {
            self.staged_ahead -= bytes;
        }
    }

    /// Move an in-flight read's staging to the blocked readers' share
    /// when the title asks for a status that depends on it, or when a
    /// blocked read waits on the shared decode it leads (`demanded`).
    fn promote(&mut self, lane: u64, seq: u64, staging: u64, blocked: &mut bool, demanded: bool) -> bool {
        if *blocked {
            return false;
        }
        let waited = demanded
            || self
                .lanes
                .get(&lane)
                .and_then(Lane::blocked_before)
                .is_some_and(|before| seq < before);
        if waited {
            *blocked = true;
            self.staged_ahead -= staging;
        }
        waited
    }

    /// Reads not started that the title's first ask of `index` of `array`
    /// moved up: those before that status and after any status asked
    /// before it.
    fn moved_up(&self, array: Array, index: u32) -> usize {
        for lane in self.lanes.values() {
            let Some(&(seq, _)) = lane.statuses.iter().find(|(_, s)| s.array == array && s.index == index) else {
                continue;
            };
            let since = lane
                .statuses
                .iter()
                .filter(|(earlier, s)| *earlier < seq && s.waited())
                .map(|&(earlier, _)| earlier)
                .max()
                .unwrap_or(0);
            return lane.reads.partition_point(|r| r.0 < seq) - lane.reads.partition_point(|r| r.0 < since);
        }
        0
    }

    fn lend_to_reads(&mut self, array: Array, index: u32) {
        for lane in self.lanes.values_mut() {
            let Some(&(seq, _)) = lane.statuses.iter().find(|(_, s)| s.array == array && s.index == index) else {
                continue;
            };
            for (_, read) in lane.running.range_mut(..seq) {
                if read.loan.is_none() {
                    read.loan = read.producer.as_ref().and_then(|p| p.waiting());
                }
            }
        }
    }

    fn finish_with_signals(
        &mut self,
        job: &Job,
        result: Result<(), HRESULT>,
        ready_signals: &mut Vec<Arc<SignalDispatch>>,
    ) {
        self.give_back(job.staging, job.blocked);
        if let Some(lane) = self.lanes.get_mut(&job.lane) {
            lane.running.remove(&job.seq);
            if let Err(hr) = result
                && !(hr == E_ABORT && job.cancel.as_ref().is_some_and(|cancel| cancel.cancelled()))
            {
                lane.failures.insert(job.seq, hr);
                lane.record_error(hr);
            }
            lane.flush(ready_signals);
        }
    }

    #[cfg(test)]
    fn finish(&mut self, job: &Job, result: Result<(), HRESULT>) {
        let mut ready = Vec::new();
        self.finish_with_signals(job, result, &mut ready);
    }

    /// Moves a queue's enqueued commands to the workers (on the title's
    /// Submit, or because the queue fills).
    fn submit_with_signals(&mut self, id: u64, ready_signals: &mut Vec<Arc<SignalDispatch>>) {
        let Some(class) = self.lanes.get(&id).map(|l| l.class) else {
            return;
        };
        // A class that had nothing waiting starts from now, not from the
        // credit it left behind.
        if !self
            .lanes
            .values()
            .any(|l| l.class == class && !l.reads.is_empty())
        {
            self.clock[class] = self.clock[class].max(self.now);
        }
        let Some(lane) = self.lanes.get_mut(&id) else {
            return;
        };
        if lane.reads.is_empty() {
            lane.clock = lane.clock.max(self.lane_now[class]);
        }
        let now = Stamp::now();
        for command in std::mem::take(&mut lane.unsubmitted) {
            let seq = self.next_seq;
            self.next_seq += 1;
            match command {
                Command::Read(request, into) => lane.reads.push_back((seq, request, now, into)),
                Command::Status(mut status) => {
                    status.submitted = now;
                    lane.statuses.push_back((seq, status));
                }
                Command::Signal(sig) => lane.signals.push_back((seq, sig)),
            }
        }
        lane.flush(ready_signals);
        stats::depth(self.lanes.values().map(|l| l.reads.len()).sum());
    }

    #[cfg(test)]
    fn submit(&mut self, id: u64) {
        let mut ready = Vec::new();
        self.submit_with_signals(id, &mut ready);
    }
}

impl Lane {
    #[cfg(test)]
    fn new(priority: i8, capacity: u16) -> Lane {
        Self::with_desc(0, priority, capacity, 0, Arc::new(AtomicUsize::new(0)))
    }

    fn with_desc(
        desc_source_type: u64,
        priority: i8,
        capacity: u16,
        desc_unknown: u64,
        error_event: Arc<AtomicUsize>,
    ) -> Lane {
        Lane {
            desc_source_type,
            desc_priority: priority,
            desc_unknown,
            // 4 priority classes: -1=Low(0), 0=Normal(1), 1=High(2), 2=Realtime(3) (larpcity #4014).
            class: priority.clamp(-1, 2).wrapping_add(1) as usize,
            capacity: usize::from(capacity),
            clock: 0,
            unsubmitted: Vec::new(),
            reads: VecDeque::new(),
            statuses: VecDeque::new(),
            signals: VecDeque::new(),
            dispatch: Arc::new(SignalDispatch::default()),
            running: BTreeMap::new(),
            retiring: BTreeSet::new(),
            failures: BTreeMap::new(),
            error_event,
            error_count: 0,
            first_error: S_OK,
            closed: false,
        }
    }

    fn record_error(&mut self, hr: HRESULT) {
        if self.error_count == 0 {
            self.first_error = hr;
        }
        self.error_count = self.error_count.saturating_add(1);
        let h = self.error_event.load(Ordering::Acquire);
        if h != 0 {
            // SAFETY: Win32 event handle owned by `Queue` until `Queue::drop` after `close_lane`.
            unsafe { SetEvent(h as HANDLE) };
        }
    }

    /// Requests, status entries, and signals held, submitted or not.
    fn entries(&self) -> usize {
        self.unsubmitted.len()
            + self.reads.len()
            + self.statuses.len()
            + self.signals.len()
            + self.dispatch.entries()
            + self.running.len()
            + self.retiring.len()
    }

    /// The sequence number after which no read is waited on: that of the
    /// last status entry the title asked for while pending.
    fn blocked_before(&self) -> Option<u64> {
        self.statuses.iter().rev().find(|(_, s)| s.waited()).map(|&(seq, _)| seq)
    }

    /// Reads not started before the status the title waits on (`reads`
    /// stays in sequence order even after bounded staging bypasses).
    fn blocked_left(&self) -> usize {
        self.blocked_before().map_or(0, |before| self.reads.partition_point(|r| r.0 < before))
    }

    /// The read this lane offers next: its sequence number, its index in
    /// `reads` and whether the title waits on it. Its oldest when the
    /// title waits on that one or it has waited `after`; else its newest
    /// (the title's latest view of what it needs). A status entry still
    /// waits for every read before it, whatever their order.
    fn next_read(&self, after: std::time::Duration) -> Option<(u64, usize, bool)> {
        let (oldest, _, submitted, _) = self.reads.front()?;
        let waits = self.blocked_before().is_some_and(|before| *oldest < before);
        if waits || submitted.elapsed() >= after {
            return Some((*oldest, 0, waits));
        }
        let at = self.reads.len() - 1;
        Some((self.reads[at].0, at, false))
    }

    fn has_earlier_read(&self, seq: u64) -> bool {
        let waiting = self.reads.front().map(|r| r.0);
        waiting
            .into_iter()
            .chain(self.running.first_key_value().map(|r| *r.0))
            .chain(self.retiring.first().copied())
            .any(|s| s < seq)
    }

    /// Writes the status entries and collects fence signals whose earlier reads have all finished.
    fn flush(&mut self, ready_signals: &mut Vec<Arc<SignalDispatch>>) {
        loop {
            let mut progressed = false;
            if let Some(&(seq, _)) = self.statuses.front()
                && !self.has_earlier_read(seq)
            {
                let Some((_, status)) = self.statuses.pop_front() else {
                    break;
                };
                let later = self.failures.split_off(&seq);
                let first = std::mem::replace(&mut self.failures, later)
                    .into_values()
                    .next();
                status
                    .entry()
                    .store(first.unwrap_or(S_OK), Ordering::Release);
                stats::status_written(status.submitted);
                progressed = true;
            }
            if let Some(&(seq, _)) = self.signals.front()
                && !self.has_earlier_read(seq)
            {
                if let Some((_, sig)) = self.signals.pop_front() {
                    self.dispatch.enqueue(sig, ready_signals);
                }
                progressed = true;
            }
            if !progressed {
                break;
            }
        }
    }
}

/// Account for both scratch buffers a worker can hold concurrently.
/// Raw file reads also bounce through scratch to preserve GPU write guards.
fn staging_bytes(request: &Request) -> u64 {
    let source = if request.options & MEMORY_SOURCE == 0 { u64::from(request.source_size) } else { 0 };
    let packed = if request.options & ZLIB != 0 && request.options & BCPACK != 0 {
        u64::from(request.intermediate_size)
    } else { 0 };
    source + packed
}

/// Notifies `larp_gpu::mips` that an unrun read's transient mip buffer failed
/// so its buffer and open mip-change counter are released. Must be called
/// without holding the scheduler lock.
fn drop_unrun(command: Command) {
    match command {
        Command::Read(_, Some(into)) => { larp_gpu::mips::landed(into, false); }
        Command::Read(_, None) => {}
        Command::Status(status) => {
            status.entry().store(E_ABORT, Ordering::Release);
        }
        Command::Signal(sig) => drop(sig),
    }
}

/// Ends a queue: what was not started is dropped (transitioning pending statuses
/// to `E_ABORT` so pollers never hang), and this waits for the reads already running.
fn close_lane(id: u64) {
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut dropped = Vec::new();
    let mut dropped_requests = Vec::new();
    let mut dropped_signals = Vec::new();
    let mut lanes = scheduler.lock();
    let Some(lane) = lanes.lanes.get_mut(&id) else {
        return;
    };
    lane.closed = true;
    for command in lane.unsubmitted.drain(..) {
        match command {
            Command::Read(r, into) => {
                dropped_requests.push(r);
                if let Some(into) = into {
                    dropped.push(into);
                }
            }
            Command::Status(status) => {
                status.entry().store(E_ABORT, Ordering::Release);
            }
            Command::Signal(sig) => dropped_signals.push(sig),
        }
    }
    for (_, r, _, into) in lane.reads.drain(..) {
        dropped_requests.push(r);
        if let Some(into) = into {
            dropped.push(into);
        }
    }
    for (_, status) in lane.statuses.drain(..) {
        status.entry().store(E_ABORT, Ordering::Release);
    }
    for (_, sig) in lane.signals.drain(..) {
        dropped_signals.push(sig);
    }
    let mut watchdog = crate::watchdog::StallScope::new("DStorage");
    let wait_since = std::time::Instant::now();
    while lanes.lanes.get(&id).is_some_and(|l| !l.running.is_empty() || !l.retiring.is_empty()) {
        let (next, res) = scheduler
            .finished
            .wait_timeout(lanes, std::time::Duration::from_secs(1))
            .unwrap_or_else(|e| e.into_inner());
        lanes = next;
        if res.timed_out() && wait_since.elapsed() >= crate::watchdog::STALL_THRESHOLD {
            watchdog.note_stall("close_lane", wait_since.elapsed());
        }
    }
    lanes.lanes.remove(&id);
    scheduler.finished.notify_all();
    drop(lanes);
    drop(dropped_signals);
    drop(dropped_requests);
    for into in dropped {
        larp_gpu::mips::landed(into, false);
    }
}

/// A read request as the title builds it, 0x48 bytes.
#[repr(C)]
#[derive(Clone, Copy)]
struct Request {
    options: u64,
    /// An address, or with `PAGE_DESTINATION` an array of 64 KiB page
    /// numbers (such a request fails, [`execute`]).
    destination: *mut c_void,
    /// With `PAGE_DESTINATION`, the low 16 bits are where in the first page
    /// the destination starts.
    _page_offset: u64,
    destination_size: u32,
    /// Our file object, or with `MEMORY_SOURCE` an address.
    source: *const c_void,
    offset: u64,
    source_size: u32,
    /// Compressed size between two decompression stages; unused here.
    intermediate_size: u32,
    /// Matched by cancellation; the title leaves it 0.
    tag: u64,
    name: *const c_char,
}

impl Request {
    /// The range of title memory the read writes, if it names it by address
    /// (not with `PAGE_DESTINATION`).
    fn address_destination(&self) -> Option<(usize, usize)> {
        (self.options & PAGE_DESTINATION == 0).then_some((self.destination as usize, self.destination_size as usize))
    }

    /// Our file object for a file-backed request (`None` for memory sources,
    /// unsupported options that never dereference `source`, or null; larp #5461).
    fn file_source(&self) -> Option<*mut Instance<File>> {
        (self.options & !(ZLIB | BCPACK) == 0 && !self.source.is_null())
            .then(|| self.source.cast_mut().cast())
    }

    fn shared_key(&self) -> Option<join::Key> {
        if self.options & (ZLIB | BCPACK) == 0 || self.destination.is_null() { return None; }
        let file = self.file_source()?;
        // SAFETY: each queued request holds a file reference. The file is
        // opened read-only with FILE_SHARE_READ, and each open has a generation.
        let generation = unsafe { &*file }.state.generation;
        Some(join::Key { generation, offset: self.offset, source_size: self.source_size,
            destination_size: self.destination_size, intermediate_size: self.intermediate_size, options: self.options })
    }
}

/// A queued read request, holding a reference on its file source (if any) so
/// releasing an `IDStorageFile` after enqueueing cannot free it while the
/// request is still queued or running (larp #5461).
struct QueuedRequest {
    request: Request,
}

impl QueuedRequest {
    fn new(request: Request) -> Self {
        if let Some(file) = request.file_source() {
            add_ref_instance(file);
        }
        Self { request }
    }

    /// Releases the held file reference early (outside the scheduler lock and
    /// before status completion is published).
    fn release_file(&mut self) {
        if let Some(file) = self.request.file_source() {
            self.request.source = std::ptr::null();
            release(file);
        }
    }
}

impl Drop for QueuedRequest {
    fn drop(&mut self) {
        self.release_file();
    }
}

impl std::ops::Deref for QueuedRequest {
    type Target = Request;

    fn deref(&self) -> &Request {
        &self.request
    }
}

/// Whether a read the layer serves, enqueued and not finished or dropped,
/// writes title memory in `[at, at + len)` by address: the streaming
/// allocator's question before it hands a released block out again
/// (`larp_gpu::pager` `install`).
pub fn destination_in_flight(at: usize, len: usize) -> bool {
    let Some(scheduler) = scheduler() else {
        return false;
    };
    let end = at.saturating_add(len.max(1));
    let meets = |d: Option<(usize, usize)>| d.is_some_and(|(a, n)| a < end && at < a.saturating_add(n.max(1)));
    let lanes = scheduler.lock();
    lanes.lanes.values().any(|l| {
        l.unsubmitted.iter().any(|c| matches!(c, Command::Read(r, _) if meets(r.address_destination())))
            || l.reads.iter().any(|r| meets(r.1.address_destination()))
            || l.running.values().any(|read| meets(read.destination))
    })
}

// Request options.
/// Inflate zlib (RFC 1950) data.
const ZLIB: u64 = 1;
/// Bits 1-4: decode BCPack data of this BC format number (0: none).
const BCPACK: u64 = 0xf << 1;
/// The destination is physical pages: the title's streaming pager's pool
/// named its pages so, and it does not run (`larp_gpu::pager`), so every
/// read names its destination by address. A request with it fails, said
/// once ([`execute`]).
const PAGE_DESTINATION: u64 = 1 << 21;
const MEMORY_SOURCE: u64 = 1 << 22;
// Bits 5-20 select a further transform, bit 23 a source in physical pages;
// The title's packages need neither, so requests with them fail.

enum Command {
    /// A read, with where its address destination lies, asked at its
    /// enqueue (`larp_gpu::mips::destination`; none for page
    /// destinations): from then on the request names that memory, and one
    /// in a mip handle's transient buffer holds the buffer's memory until
    /// the request has run (`larp_gpu::mips::landed`) or is dropped
    /// unrun (a queue closed).
    Read(QueuedRequest, Option<Destination>),
    Status(Status),
    Signal(FenceSignal),
}


/// A status entry to write, holding a reference on its array.
struct Status {
    array: Array,
    index: u32,
    /// When the title submitted it.
    submitted: Stamp,
}

impl Drop for Status {
    fn drop(&mut self) {
        release(self.array);
    }
}

impl Status {
    fn entry(&self) -> &AtomicI32 {
        // SAFETY: we hold a reference; the index was checked when enqueued.
        &unsafe { &*self.array }.state.entries[self.index as usize]
    }

    /// Whether the title has asked for it while pending.
    fn waited(&self) -> bool {
        // SAFETY: as in `entry`; `waited` is as long as `entries`.
        unsafe { &*self.array }.state.waited[self.index as usize].load(Ordering::Acquire)
    }
}

extern "system" fn enqueue_request(this: QueueRef, request: *const Request) {
    // SAFETY: the title passes its request (null tolerated).
    let Some(&request) = (unsafe { request.as_ref() }) else {
        return;
    };
    let into = request
        .address_destination()
        .map(|(at, len)| larp_gpu::mips::destination(at, len));
    queue(this, Command::Read(QueuedRequest::new(request), into));
}

extern "system" fn enqueue_status(this: QueueRef, array: Array, index: u32) {
    // SAFETY: the title passes an array we created (null tolerated).
    let Some(entries) = (unsafe { array.as_ref() }).map(|a| &a.state.entries) else {
        return;
    };
    let Some(entry) = entries.get(index as usize) else {
        tracing::warn!(index, "dstorage: status entry out of range");
        return;
    };
    // SAFETY: as above; `waited` is as long as `entries`.
    if let Some(waited) = unsafe { &*array }.state.waited.get(index as usize) {
        waited.store(false, Ordering::Release);
    }
    entry.store(E_PENDING, Ordering::Release);
    add_ref_instance(array);
    queue(
        this,
        Command::Status(Status {
            array,
            index,
            submitted: Stamp::now(),
        }),
    );
}

/// Adds a command to the queue; blocks while the queue is full. A queue's
/// requests start at the title's Submit and not before.
///
/// The title fills a batch of up to 4,095 requests into a queue of 4,159
/// (`g_xmem_stream_batch_request_limit` 4095, set by sub_1428CB7D0; the
/// queue line in the log says its capacity) and only at its own Submit
/// (`xmem_pager_submit_vfn` 0x1400E88F0) makes their destinations: first
/// `xmem_pager_flush` 0x140F2C470 maps the batch's pages in its CPU window
/// (`XMemMapPhysicalPagesScatter`) and its GPU window (the page-mapping
/// copies) and writes each mapped page's physical frame into
/// `g_xmem_pager_page_frames` (`xmem_pager_set_page_frame` 0x1455AA6A0,
/// called only there), the array a page-destination request names; then
/// it enqueues the status entry and submits. A request started before
/// that reads the page array of the last mapping of those pages (no code
/// clears an entry when a page is unmapped: `xmem_pager_take_page_frame`
/// 0x14221BA60 leaves it) or zeros (`filled`), and an address destination
/// in the CPU window is written before its pages are mapped there: the
/// bytes go to the pages of the range's previous owner, and the pages the
/// title's resource gets keep what they held. The title sees the request
/// complete all the same and places the resource.
///
/// A queue submits on its own only when it is full and the title could
/// otherwise wait for room forever (never with the title's batches, which
/// fit).
fn queue(this: QueueRef, command: Command) {
    // SAFETY: a queue we created and the title still holds.
    let id = unsafe { &*this }.state.id;
    let Some(scheduler) = scheduler() else {
        drop_unrun(command);
        return;
    };
    let mut ready_signals: Vec<Arc<SignalDispatch>> = Vec::new();
    let mut lanes = scheduler.lock();
    let mut watchdog = crate::watchdog::StallScope::new("DStorage");
    let wait_since = std::time::Instant::now();
    loop {
        let Some(lane) = lanes.lanes.get(&id).filter(|l| !l.closed) else {
            drop(lanes);
            for sig in ready_signals {
                sig.drain(scheduler);
            }
            drop_unrun(command);
            return; // closed: dropped (a status releases its array; mip reads land failed)
        };
        // One slot stays free, as the console's count of empty slots says.
        if lane.entries() + 1 < lane.capacity.max(2) {
            break;
        }
        // Full with commands the title has not submitted: nothing would
        // ever make room. They go now.
        if !lane.unsubmitted.is_empty() {
            lanes.submit_with_signals(id, &mut ready_signals);
            scheduler.wake(&lanes);
            continue;
        }
        if !ready_signals.is_empty() {
            drop(lanes);
            for dispatch in ready_signals.drain(..) { dispatch.drain(scheduler); }
            lanes = scheduler.lock();
            continue;
        }
        let (next, res) = scheduler
            .finished
            .wait_timeout(lanes, std::time::Duration::from_secs(1))
            .unwrap_or_else(|e| e.into_inner());
        lanes = next;
        if res.timed_out() && wait_since.elapsed() >= crate::watchdog::STALL_THRESHOLD {
            watchdog.note_stall("queue_full", wait_since.elapsed());
        }
    }
    let Some(lane) = lanes.lanes.get_mut(&id) else {
        drop(lanes);
        for sig in ready_signals {
            sig.drain(scheduler);
        }
        drop_unrun(command);
        return;
    };
    lane.unsubmitted.push(command);
    drop(lanes);
    for sig in ready_signals {
        sig.drain(scheduler);
    }
}

extern "system" fn enqueue_signal(this: QueueRef, fence: *mut c_void, value: u64) {
    let Some(retained) = larp_gpu::fence::retain_title_fence(fence) else {
        tracing::warn!("dstorage: EnqueueSignal ignored non-fence or null pointer");
        return;
    };
    queue(this, Command::Signal(FenceSignal { retained, value }));
}

extern "system" fn cancel_requests_with_tag(this: QueueRef, mask: u64, value: u64) {
    // SAFETY: a queue we created and the title still holds.
    let id = unsafe { &*this }.state.id;
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut dropped = Vec::new();
    let mut dropped_requests = Vec::new();
    let mut retiring = Vec::new();
    let mut ready_signals: Vec<Arc<SignalDispatch>> = Vec::new();
    let mut lanes = scheduler.lock();
    if let Some(lane) = lanes.lanes.get_mut(&id) {
        let unsub = std::mem::take(&mut lane.unsubmitted);
        for cmd in unsub {
            match cmd {
                Command::Read(r, into) if (r.tag & mask) == value => {
                    dropped_requests.push(r);
                    if let Some(into) = into {
                        dropped.push(into);
                    }
                }
                other => lane.unsubmitted.push(other),
            }
        }
        let mut kept = VecDeque::with_capacity(lane.reads.len());
        while let Some(item) = lane.reads.pop_front() {
            if (item.1.tag & mask) == value {
                dropped_requests.push(item.1);
                if let Some(into @ Destination::Buffer(_)) = item.3 {
                    lane.retiring.insert(item.0);
                    retiring.push((item.0, into));
                }
            } else {
                kept.push_back(item);
            }
        }
        lane.reads = kept;
        for running in lane.running.values() {
            if running.tag & mask == value && let Some(cancel) = &running.cancel { cancel.cancel(); }
        }
        lane.flush(&mut ready_signals);
    }
    scheduler.finished.notify_all();
    scheduler.wake(&lanes);
    drop(lanes);
    drop(dropped_requests);
    for into in dropped {
        larp_gpu::mips::landed(into, false);
    }
    for dispatch in ready_signals.drain(..) { dispatch.drain(scheduler); }
    if !retiring.is_empty() {
        let mut retired = Vec::with_capacity(retiring.len());
        for (seq, into) in retiring {
            larp_gpu::mips::landed(into, false);
            retired.push(seq);
        }
        let mut lanes = scheduler.lock();
        if let Some(lane) = lanes.lanes.get_mut(&id) {
            for seq in retired { lane.retiring.remove(&seq); }
            lane.flush(&mut ready_signals);
        }
        scheduler.finished.notify_all();
        scheduler.wake(&lanes);
    }
    for sig in ready_signals {
        sig.drain(scheduler);
    }
}

extern "system" fn get_error_event(this: QueueRef) -> *mut c_void {
    if this.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: queue created by `create_queue`.
    let error_event = &unsafe { &*this }.state.error_event;
    let existing = error_event.load(Ordering::Acquire);
    if existing != 0 {
        return existing as *mut c_void;
    }
    // SAFETY: plain Win32 manual-reset event.
    let created = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
    if created.is_null() {
        return std::ptr::null_mut();
    }
    match error_event.compare_exchange(0, created as usize, Ordering::AcqRel, Ordering::Acquire) {
        Ok(_) => {
            if let Some(scheduler) = scheduler() {
                let id = unsafe { &*this }.state.id;
                let lanes = scheduler.lock();
                if lanes.lanes.get(&id).is_some_and(|l| l.error_count > 0) {
                    // SAFETY: event just installed above.
                    unsafe { SetEvent(created) };
                }
            }
            created
        }
        Err(winner) => {
            // SAFETY: losing handle never exposed.
            unsafe { CloseHandle(created) };
            winner as *mut c_void
        }
    }
}

#[repr(C)]
struct ErrorRecordHeader {
    failure_count: u32,
    first_failure_hr: HRESULT,
}

extern "system" fn retrieve_error_record(this: QueueRef, record: *mut c_void) {
    if this.is_null() {
        return;
    }
    // SAFETY: queue created by `create_queue`.
    let q = unsafe { &*this };
    let (count, hr) = if let Some(scheduler) = scheduler() {
        let mut lanes = scheduler.lock();
        if let Some(lane) = lanes.lanes.get_mut(&q.state.id) {
            let count = std::mem::take(&mut lane.error_count);
            let hr = std::mem::replace(&mut lane.first_error, S_OK);
            (count, hr)
        } else {
            (0, S_OK)
        }
    } else {
        (0, S_OK)
    };
    let h = q.state.error_event.load(Ordering::Acquire);
    if h != 0 {
        // SAFETY: manual-reset Win32 event owned by `Queue`.
        unsafe { ResetEvent(h as HANDLE) };
    }
    if !record.is_null() {
        // SAFETY: title provides `DSTORAGE_ERROR_RECORD` whose leading fields are `FailureCount` + `FirstFailure.HResult`.
        unsafe {
            record
                .cast::<ErrorRecordHeader>()
                .write_unaligned(ErrorRecordHeader {
                    failure_count: count,
                    first_failure_hr: hr,
                });
        }
    }
}

#[repr(C)]
struct QueueInfoSnapshot {
    desc: QueueDesc,
    empty_slot_count: u16,
    request_count_until_auto_submit: u16,
}

extern "system" fn query(this: QueueRef, info: *mut c_void) {
    if this.is_null() || info.is_null() {
        return;
    }
    // SAFETY: queue created by `create_queue`.
    let id = unsafe { &*this }.state.id;
    let snapshot = scheduler().and_then(|s| {
        let lanes = s.lock();
        lanes.lanes.get(&id).map(|l| {
            let cap = l.capacity.min(usize::from(u16::MAX));
            let empty = cap.saturating_sub(l.entries() + 1) as u16;
            QueueInfoSnapshot {
                desc: QueueDesc {
                    source_type: l.desc_source_type,
                    capacity: cap as u16,
                    priority: l.desc_priority,
                    name: std::ptr::null(),
                    unknown: l.desc_unknown,
                },
                empty_slot_count: empty,
                request_count_until_auto_submit: empty,
            }
        })
    });
    if let Some(snapshot) = snapshot {
        // SAFETY: caller passes writable `DSTORAGE_QUEUE_INFO*`.
        unsafe { info.cast::<QueueInfoSnapshot>().write_unaligned(snapshot) };
    }
}

extern "system" fn submit(this: QueueRef) {
    let _zone = larp_tracy::zone!("dstorage: the title submits");
    // SAFETY: as above.
    let id = unsafe { &*this }.state.id;
    let Some(scheduler) = scheduler() else {
        return;
    };
    let mut ready_signals: Vec<Arc<SignalDispatch>> = Vec::new();
    let mut lanes = scheduler.lock();
    let pending = lanes.lanes.get(&id).map_or(0, |l| l.unsubmitted.len());
    tracing::trace!(commands = pending, "dstorage: submit");
    lanes.submit_with_signals(id, &mut ready_signals);
    scheduler.wake(&lanes);
    drop(lanes);
    for sig in ready_signals {
        sig.drain(scheduler);
    }
}

/// Ends the queue whatever its reference count: what was not started never
/// completes, and this returns once the reads already running have
/// finished. The title calls this, not `Release`.
extern "system" fn close(this: QueueRef) {
    // SAFETY: as above.
    close_lane(unsafe { &*this }.state.id);
}

/// Says why a request failed; its result.
fn fail(request: &Request, hr: HRESULT, why: &str) -> HRESULT {
    tracing::warn!(
        options = format_args!("{:#x}", request.options),
        offset = request.offset,
        source_size = request.source_size,
        destination_size = request.destination_size,
        intermediate_size = request.intermediate_size,
        tag = request.tag,
        name = text(request.name),
        hr = format_args!("{:#010x}", hr as u32),
        "dstorage: request failed: {why}"
    );
    hr
}

/// Reads, inflates and/or unpacks, and writes one request; how it was
/// served.
fn execute(
    request: &Request,
    into: Option<&Destination>,
    cancel: Option<&join::Cancellation>,
    mut refresh_demand: impl FnMut(),
) -> Result<Served, HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: request", "{} B", request.destination_size);
    let options = request.options;
    let fail = |hr: HRESULT, why: &str| fail(request, hr, why);
    if options & PAGE_DESTINATION != 0 {
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| {
            tracing::error!(
                options = format_args!("{options:#x}"),
                destination_size = request.destination_size,
                name = text(request.name),
                "dstorage: requests that name their destination by physical pages are not supported: they fail \
                 with their destinations unwritten"
            );
        });
        return Err(E_NOTIMPL);
    }
    if options & !(ZLIB | BCPACK | MEMORY_SOURCE) != 0 {
        return Err(fail(E_NOTIMPL, "unsupported options"));
    }
    if request.source.is_null() || request.destination.is_null() {
        return Err(fail(E_INVALIDARG, "no source or destination"));
    }
    let bc = ((options & BCPACK) >> 1) as u8;
    let size = request.destination_size as usize;
    if options & (ZLIB | BCPACK) == 0 {
        if request.source_size > request.destination_size {
            return Err(fail(E_INVALIDARG, "source larger than destination"));
        }
        let size = request.source_size as usize;
        // A file read into a title address is the kernel's write, and the
        // kernel does not fault into the GPU side's guard: a block guarded
        // again between `kernel_write_begins` and the read (the guard over all
        // the views of a page protects other views from other threads) made
        // the read fail with ERROR_INVALID_USER_BUFFER, and the title stops
        // at the failed request (runs amd-C and amd-C2, seconds after the
        // world's first frame). It is read beside and copied in: our copy
        // faults into the guard like the title's own writes.
        let bounce = options & MEMORY_SOURCE == 0;
        let claim = || {
            if cancel.is_some_and(|cancel| !cancel.begin_write()) { Err(E_ABORT) } else { Ok(()) }
        };
        return if bounce {
            scratch::with(scratch::Kind::Source, size, |data| {
                read_into(request, data)?;
                refresh_demand();
                claim()?;
                stats::timed(Phase::Write, || into_destination(request, into, size, |out| {
                    out.copy_from_slice(data);
                    Ok(size)
                }))
            })
        } else {
            claim().and_then(|()| stats::timed(Phase::Write, || {
                into_destination(request, into, size, |out| read_into(request, out).map(|()| size))
            }))
        }
        .map(|()| Served::Plain)
        .map_err(|hr| fail(hr, "copying"));
    }
    // The store: a request of a kind it keeps, from a file it holds, is
    // written from there through the same destination path as a decode;
    // zlib alone through the RAM working set first.
    let wanted = store::wanted(request, file_id(request));
    if let Some(cancel) = cancel {
        if matches!(into, Some(Destination::Title | Destination::Buffer(_)))
            && let Some(key) = request.shared_key()
            && let Some(result) = join::decode(key, &mut refresh_demand, || cancel.cancelled(), |refresh| {
                decode_shared(request, bc, wanted.as_ref(), || refresh())
            })
        {
            let decoded = result?;
            // The tag may have been cancelled during read, decode or fanout.
            // Claim this destination before touching its memory.
            if !cancel.begin_write() { return Err(E_ABORT); }
            refresh_demand();
            let data = decoded.bytes();
            stats::timed(Phase::Write, || into_destination(request, into, size, |out| {
                out[..data.len()].copy_from_slice(data);
                Ok(data.len())
            }))?;
            return Ok(decoded.served());
        }
    }
    // A non-shared request claims its destination only at the write boundary.
    let claim = || {
        if cancel.is_some_and(|cancel| !cancel.begin_write()) { Err(E_ABORT) } else { Ok(()) }
    };
    if let Some(result) = inflate_cache::serve(request, wanted.as_ref(), &mut refresh_demand) {
        let data = result?;
        refresh_demand();
        claim()?;
        stats::timed(Phase::Write, || {
            into_destination(request, into, size, |out| {
                out[..data.len()].copy_from_slice(&data);
                Ok(data.len())
            })
        })?;
        return Ok(Served::Decoded);
    }
    let tables = if bc != 0 { Some(bcpack_tables()?) } else { None };
    let stored = wanted.as_ref().and_then(|w| stats::timed(Phase::Store, || w.get()));
    if let (Some(wanted), Some(stored)) = (&wanted, stored) {
        refresh_demand();
        let bytes = stored.bytes();
        if store::check() {
            let mut decoded = vec![0; size];
            let n = with_unpacked_source(request, bc, &mut refresh_demand, |source| {
                unpack(request, bc, tables, source, &mut decoded)
            })
            .ok();
            wanted.checked(request, bytes, n.map(|n| &decoded[..n]));
        }
        let n = bytes.len().min(size);
        claim()?;
        let copying = std::time::Instant::now();
        stats::timed(Phase::Write, || {
            into_destination(request, into, size, |out| {
                out[..n].copy_from_slice(&bytes[..n]);
                Ok(n)
            })
        })?;
        wanted.copied(copying.elapsed());
        return Ok(Served::Stored);
    }
    let mut kept = None;
    let mut made = 0;
    let decoding = std::time::Instant::now();
    with_unpacked_source(request, bc, &mut refresh_demand, |source| {
        claim()?;
        stats::timed(Phase::Write, || {
            into_destination(request, into, size, |out| {
                let n = unpack(request, bc, tables, source, out)?;
                made = n;
                if let Some(wanted) = &wanted {
                    kept = stats::timed(Phase::Store, || wanted.keep(&out[..n]));
                }
                Ok(n)
            })
        })
    })?;
    if let Some(wanted) = &wanted {
        wanted.made(made, decoding.elapsed());
        if let Some(kept) = kept {
            wanted.put(kept);
        }
    }
    tracing::trace!(
        options = format_args!("{options:#x}"),
        offset = request.offset,
        size,
        "dstorage: request done"
    );
    Ok(Served::Decoded)
}

/// Decode one immutable request independently of every destination. This
/// executes the same cache, packed-source and codec paths as the ordinary read.
fn decode_shared(
    request: &Request, bc: u8, wanted: Option<&store::Wanted<'_>>,
    mut refresh: impl FnMut(),
) -> join::Decoded {
    let size = request.destination_size as usize;
    if let Some(result) = inflate_cache::serve(request, wanted, &mut refresh) {
        return result.map(|bytes| (bytes, Served::Decoded));
    }
    let tables = if bc != 0 { Some(bcpack_tables()?) } else { None };
    if let Some(wanted) = wanted && let Some(stored) = stats::timed(Phase::Store, || wanted.get()) {
        refresh();
        let bytes = stored.bytes();
        if store::check() {
            let mut decoded = vec![0; size];
            let n = with_unpacked_source(request, bc, &mut refresh, |source| unpack(request, bc, tables, source, &mut decoded)).ok();
            wanted.checked(request, bytes, n.map(|n| &decoded[..n]));
        }
        let copying = std::time::Instant::now();
        let decoded = Arc::new(bytes[..bytes.len().min(size)].to_vec());
        wanted.copied(copying.elapsed());
        return Ok((decoded, Served::Stored));
    }
    let decoding = std::time::Instant::now();
    let mut decoded = Vec::new();
    decoded.try_reserve_exact(size).map_err(|_| E_OUTOFMEMORY)?;
    decoded.resize(size, 0);
    let n = with_unpacked_source(request, bc, &mut refresh, |source| unpack(request, bc, tables, source, &mut decoded))?;
    decoded.truncate(n);
    let decoded = Arc::new(decoded);
    if let Some(wanted) = wanted {
        wanted.made(n, decoding.elapsed());
        if let Some(kept) = stats::timed(Phase::Store, || wanted.keep_shared(&decoded)) { wanted.put(kept); }
    }
    Ok((decoded, Served::Decoded))
}

/// The store's name for a request's file (none for a memory source).
fn file_id(request: &Request) -> Option<&store::FileId> {
    if request.options & MEMORY_SOURCE != 0 {
        return None;
    }
    // SAFETY: a file object we created; the title keeps it open until the
    // request completes.
    unsafe { &*request.source.cast::<Instance<File>>() }
        .state
        .id
        .as_ref()
}

/// `f` of a compressed request's source as the last stage takes it: read
/// (into this worker's kept buffer, [`scratch`]), and with zlib before
/// BCPack (the console's order) inflated (into the other).
fn with_unpacked_source<R>(
    request: &Request,
    bc: u8,
    refresh_demand: &mut impl FnMut(),
    f: impl FnOnce(&[u8]) -> Result<R, HRESULT>,
) -> Result<R, HRESULT> {
    with_source(request, |source| {
        refresh_demand();
        if bc != 0 && request.options & ZLIB != 0 {
            return scratch::with(scratch::Kind::Packed, request.intermediate_size as usize, |packed| {
                let n = inflate(source, packed).map_err(|hr| fail(request, hr, "zlib"))?;
                refresh_demand();
                f(&packed[..n])
            });
        }
        f(source)
    })
}

/// The last stage into `out` (the destination's size): BCPack with
/// `tables`, else zlib. Returns the bytes it produced.
fn unpack(request: &Request, bc: u8, tables: Option<&Tables>, source: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
    match tables {
        Some(tables) => stats::timed(Phase::Unpack, || {
            let _slot = decode_slot();
            let start = std::time::Instant::now();
            let decoded = bcpack::decode(bc, source, out, tables);
            larp_gpu::note_dstorage_decode(true, start.elapsed());
            decoded
        })
            .map(|()| out.len())
            .map_err(|e| fail(request, INVALID_DATA, &e.to_string())),
        None => inflate(source, out).map_err(|hr| fail(request, hr, "zlib")),
    }
}

/// Inflates a zlib stream into `out`, returning the bytes written. A stream
/// that ends short of `out` passes: the title's chunks fill it exactly, and
/// nothing says that is required.
fn inflate(source: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: inflate");
    stats::timed(Phase::Inflate, || {
        let _slot = decode_slot();
        let start = std::time::Instant::now();
        let inflated = inflate_into(source, out);
        larp_gpu::note_dstorage_decode(false, start.elapsed());
        inflated
    })
}

/// Whether `libdeflate` is used for whole-buffer zlib decompression (default ON;
/// set `LARP_INFLATE=zlib` to fall back to `zlib-rs`).
fn use_libdeflate() -> bool {
    static USE: OnceLock<bool> = OnceLock::new();
    *USE.get_or_init(|| {
        let on = !matches!(
            std::env::var("LARP_INFLATE").as_deref().map(str::trim),
            Ok("zlib") | Ok("zlib-rs") | Ok("0")
        );
        if on {
            tracing::info!("dstorage: zlib streams inflated with libdeflate 1.27 (set LARP_INFLATE=zlib for zlib-rs)");
        }
        on
    })
}

fn inflate_into(source: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
    if use_libdeflate() {
        return inflate_libdeflate(source, out);
    }
    inflate_zlib(source, out)
}

fn inflate_libdeflate(source: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
    thread_local! {
        static DECOMP: std::cell::RefCell<Option<larp_deflate::Decompressor>> =
            std::cell::RefCell::new(larp_deflate::Decompressor::new());
    }
    DECOMP.with_borrow_mut(|slot| {
        let Some(d) = slot.as_mut() else {
            return inflate_zlib(source, out);
        };
        let out_len = out.len();
        let mut scratch = [0u8; 1];
        let dest = if out_len == 0 { &mut scratch[..] } else { out };
        match d.zlib(source, dest) {
            Ok(written) if written <= out_len => Ok(written),
            other => {
                tracing::debug!(?other, "dstorage: libdeflate zlib stream");
                Err(INVALID_DATA)
            }
        }
    })
}

fn inflate_zlib(source: &[u8], out: &mut [u8]) -> Result<usize, HRESULT> {
    thread_local! {
        static INFLATE: std::cell::RefCell<zlib_rs::Inflate> =
            std::cell::RefCell::new(zlib_rs::Inflate::new(true, 15));
    }
    INFLATE.with_borrow_mut(|state| {
        state.reset(true);
        // `Inflate::decompress` cannot distinguish a valid empty stream from
        // an insufficient buffer when `avail_out == 0`, so use a 1-byte scratch
        // destination and verify `written <= out_len` afterward.
        let out_len = out.len();
        let mut scratch = [0u8; 1];
        let dest = if out_len == 0 { &mut scratch[..] } else { out };
        let (mut in_pos, mut out_pos) = (0usize, 0usize);
        let status = loop {
            match state.decompress(
                &source[in_pos..],
                &mut dest[out_pos..],
                zlib_rs::InflateFlush::NoFlush,
            ) {
                Ok(zlib_rs::Status::StreamEnd) => break Ok(zlib_rs::Status::StreamEnd),
                Ok(zlib_rs::Status::Ok) => {
                    let next_in = state.total_in() as usize;
                    let next_out = state.total_out() as usize;
                    if next_in == in_pos && next_out == out_pos {
                        break Ok(zlib_rs::Status::BufError);
                    }
                    in_pos = next_in;
                    out_pos = next_out;
                }
                other => break other,
            }
        };
        let written = state.total_out() as usize;
        match status {
            Ok(zlib_rs::Status::StreamEnd) if written <= out_len => Ok(written),
            other => {
                tracing::debug!(?other, "dstorage: zlib stream");
                Err(INVALID_DATA)
            }
        }
    })
}

/// The BCPack format's constant tables, parsed once for the process. If
/// they do not parse every BCPack request fails: one warning, then debug.
fn bcpack_tables() -> Result<&'static Tables, HRESULT> {
    static TABLES: OnceLock<Result<Tables, String>> = OnceLock::new();
    static WARNED: AtomicBool = AtomicBool::new(false);
    match TABLES.get_or_init(load_bcpack_tables) {
        Ok(tables) => Ok(tables),
        Err(why) if !WARNED.swap(true, Ordering::Relaxed) => {
            tracing::warn!("dstorage: BCPack requests fail: {why}");
            Err(E_NOTIMPL)
        }
        Err(_) => {
            tracing::trace!("dstorage: BCPack request failed: no tables");
            Err(E_NOTIMPL)
        }
    }
}

/// The tables larp ships with.
fn load_bcpack_tables() -> Result<Tables, String> {
    Tables::builtin().map_err(|e| format!("the built-in BCPack tables: {e}"))
}

/// `f` of a compressed request's source: the title's memory, or read from
/// the file into this worker's kept buffer ([`scratch`]).
fn with_source<R>(request: &Request, f: impl FnOnce(&[u8]) -> Result<R, HRESULT>) -> Result<R, HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: read the source");
    let size = request.source_size as usize;
    if request.options & MEMORY_SOURCE != 0 {
        // SAFETY: the title's source holds `size` bytes until completion.
        let bytes = unsafe { std::slice::from_raw_parts(request.source.cast(), size) };
        return f(bytes);
    }
    scratch::with(scratch::Kind::Source, size, |bytes| {
        read_into(request, bytes).map_err(|hr| fail(request, hr, "reading the source"))?;
        f(bytes)
    })
}

/// Fills `out` (the source size) from the request's file or memory.
fn read_into(request: &Request, out: &mut [u8]) -> Result<(), HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: read");
    stats::timed(Phase::Read, || read_from(request, out))
}

fn read_from(request: &Request, out: &mut [u8]) -> Result<(), HRESULT> {
    if request.options & MEMORY_SOURCE != 0 {
        // SAFETY: the title's source holds `out.len()` bytes until completion.
        out.copy_from_slice(unsafe { std::slice::from_raw_parts(request.source.cast(), out.len()) });
        return Ok(());
    }
    // SAFETY: a file object we created; the title keeps it open.
    let entry = &unsafe { &*request.source.cast::<Instance<File>>() }.state;
    let owned = entry.reader();
    let file = owned.as_ref().unwrap_or(&entry.file);
    let mut done = 0;
    let result = loop {
        if done == out.len() {
            break Ok(());
        }
        match file.seek_read(&mut out[done..], request.offset + done as u64) {
            Ok(0) => break Err(END_OF_FILE),
            Ok(n) => done += n,
            Err(error) => break Err(from_win32(&error)),
        }
    };
    if let Some(reader) = owned {
        entry.readers.lock().unwrap_or_else(|e| e.into_inner()).push(reader);
    }
    if result.is_ok() {
        predict::observe(entry, request.offset, request.source_size);
    }
    result
}

/// Runs `fill` on the destination's first `len` bytes; `fill` returns how
/// many it produced. GPU-visible destinations are host memory like the
/// rest (GPU address = CPU address), so the address is written in place.
/// `into` is where the destination lies, asked at the request's enqueue
/// ([`Command::Read`]). One inside a mip handle's transient buffer
/// (`larp_gpu::mips::read_into`) is the layer's own memory: written
/// there, with nothing announced. One that is a handle, or that runs past
/// such a buffer, is no memory to write: the request fails.
fn into_destination(
    request: &Request,
    into: Option<&Destination>,
    len: usize,
    fill: impl FnOnce(&mut [u8]) -> Result<usize, HRESULT>,
) -> Result<(), HRESULT> {
    let _zone = larp_tracy::zone!("dstorage: into the destination");
    match into {
        Some(Destination::Title) => {}
        Some(Destination::Buffer(_)) => {
            // SAFETY: the buffer holds the request's `destination_size`
            // bytes, at least `len`, and the request's hold keeps them until
            // it has run.
            let whole = request.destination_size as usize;
            let out = unsafe { std::slice::from_raw_parts_mut(request.destination.cast::<u8>(), whole) };
            let written = fill(&mut out[..len])?;
            // Every byte of the destination is written: those the request
            // does not bring are zeros. The buffer's bytes are not zeroed
            // when it is made (`larp_gpu::mips`, a pooled buffer holds an
            // earlier read's), and its detiling reads every byte.
            zero_rest(out, written);
            return Ok(());
        }
        // (None: a page destination, which `execute` fails before.)
        Some(Destination::Refused) | None => return Err(E_INVALIDARG),
    }
    // Opens the guarded blocks. `fill` writes from user mode (a file read is
    // read beside first, see `execute`), so a block guarded again meanwhile
    // faults into the guard instead of failing the write.
    larp_gpu::kernel_write_begins(request.destination as usize, len);
    // SAFETY: the title's destination holds `destination_size` bytes, at
    // least `len`, and nothing else writes it until completion.
    let out = unsafe { std::slice::from_raw_parts_mut(request.destination.cast::<u8>(), len) };
    let done = fill(out);
    // The GPU side is told the bytes changed once they are in: `fill` reads
    // the file and decodes, and told before it a submission or a texture
    // drain that began meanwhile took the destination half written, with
    // nothing to tell it again. (After a failure too: part may be written.)
    larp_gpu::kernel_wrote(request.destination as usize, len);
    done.map(drop)
}

/// Zeroes `out` from `written` on (nothing when the bytes written fill it).
fn zero_rest(out: &mut [u8], written: usize) {
    if let Some(rest) = out.get_mut(written..) {
        rest.fill(0);
    }
}

/// Slots by the 2020 order, which the argument shapes at
/// the title's call sites match (0x18, 0x20, 0x30 and 0x40 are called).
static QUEUE_VTABLE: Methods<12> = Methods([
    missing::<0> as *const (),
    add_ref_instance::<Queue> as *const (),
    release::<Queue> as *const (),
    enqueue_request as *const (),          // 0x18
    enqueue_status as *const (),           // 0x20
    enqueue_signal as *const (),           // 0x28 (2020: fence signal)
    submit as *const (),                   // 0x30
    cancel_requests_with_tag as *const (), // 0x38 (2020: cancel by tag)
    close as *const (),                    // 0x40
    get_error_event as *const (),          // 0x48 (2020: error event)
    retrieve_error_record as *const (),    // 0x50 (2020: error record)
    query as *const (),                    // 0x58 (2020: queue info)
]);

pub(crate) fn module() -> HleModule {
    HleModule {
        name: "dstorage",
        dlls: &["xcrdapi.dll"],
        exports: vec![hle_export!(DStorageGetFactory)],
    }
}

#[cfg(test)]
mod queue_tests {
    use super::*;

    /// A mip buffer's destination is written whole: what the request does
    /// not bring is zeros, whatever the buffer held before.
    #[test]
    fn the_rest_of_a_buffer_destination_is_zeroed() {
        let mut out = [0xA5u8; 16];
        zero_rest(&mut out, 10);
        assert_eq!(out[..10], [0xA5; 10]);
        assert_eq!(out[10..], [0; 6]);
        let mut full = [0xA5u8; 4];
        zero_rest(&mut full, 4);
        assert_eq!(full, [0xA5; 4]);
        zero_rest(&mut full, 9);
        assert_eq!(full, [0xA5; 4]);
    }

    #[test]
    fn file_decode_fans_out_exact_bytes_without_writing_cancelled_destination() {
        use std::os::windows::fs::OpenOptionsExt;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};

        let path = std::env::temp_dir().join(format!("dairi-storage-proof-{}.zlib", std::process::id()));
        let compressed = [120u8, 156, 237, 193, 1, 13, 0, 0, 0, 194, 160, 108, 239,
            95, 202, 30, 14, 40, 0, 0, 0, 160, 115, 3, 255, 173, 16, 61];
        std::fs::write(&path, compressed).unwrap();
        let file = std::fs::OpenOptions::new().read(true).share_mode(1).open(&path).unwrap();
        let file = Instance::create(Object::new("dstorage file", &FILE_VTABLE), File::new(file, None)) as usize;
        let make_request = |out: &mut [u8]| {
            let mut request = test_req(compressed.len() as u32, ZLIB);
            request.destination = out.as_mut_ptr().cast();
            request.destination_size = out.len() as u32;
            request.source = file as *const c_void;
            request
        };
        let mut scratch = [0u8; 8192];
        let key = make_request(&mut scratch).shared_key().unwrap();
        let ready = AtomicBool::new(false);
        let release_decode = AtomicBool::new(false);
        let cancel = join::Cancellation::default();
        let started = Instant::now();
        std::thread::scope(|threads| {
            let leader = threads.spawn(|| {
                let mut out = [0xA5u8; 8192];
                let request = make_request(&mut out);
                let cancellation = join::Cancellation::default();
                let result = execute(&request, Some(&Destination::Title), Some(&cancellation), || {
                    ready.store(true, Ordering::Release);
                    while !release_decode.load(Ordering::Acquire) {
                        assert!(started.elapsed() < Duration::from_secs(5));
                        std::thread::yield_now();
                    }
                });
                assert!(result.is_ok());
                assert_eq!(&out[..4096], &[0x41; 4096]);
                assert_eq!(&out[4096..], &[0xA5; 4096]);
            });
            while !ready.load(Ordering::Acquire) {
                assert!(started.elapsed() < Duration::from_secs(5));
                std::thread::yield_now();
            }
            let mut followers = Vec::new();
            for i in 0..7 {
                let make_request = &make_request;
                let cancel = &cancel;
                followers.push(threads.spawn(move || {
                    let mut out = [0xA5u8; 8192];
                    let request = make_request(&mut out);
                    let local = join::Cancellation::default();
                    let cancellation = if i == 0 { cancel } else { &local };
                    let result = execute(&request, Some(&Destination::Title), Some(cancellation), || {});
                    if i == 0 {
                        assert!(matches!(result, Err(E_ABORT)));
                        assert_eq!(out, [0xA5; 8192]);
                    } else {
                        assert!(result.is_ok());
                        assert_eq!(&out[..4096], &[0x41; 4096]);
                        assert_eq!(&out[4096..], &[0xA5; 4096]);
                    }
                }));
            }
            while join::member_count(key) != 8 {
                assert!(started.elapsed() < Duration::from_secs(5));
                std::thread::yield_now();
            }
            cancel.cancel();
            release_decode.store(true, Ordering::Release);
            leader.join().unwrap();
            for follower in followers { follower.join().unwrap(); }
        });
        release(file as *mut Instance<File>);
        std::fs::remove_file(path).unwrap();
        assert_eq!(join::member_count(key), 0);
    }

    #[test]
    fn only_high_and_real_time_queues_count_as_urgent() {
        // Priority -1..=2 maps to class 0..=3 (low, normal, high, real-time).
        assert!(!urgent_class(0));
        assert!(!urgent_class(1));
        assert!(urgent_class(2));
        assert!(urgent_class(3));
    }

    #[test]
    fn by_default_every_started_worker_decodes_at_once() {
        // 8C/16T with 32 GB: 12 workers read and all 12 decode (no slot waits).
        assert_eq!(decode_slots(12, None), 12);
        for workers in [1, 2, 6, 8, 16, 64] {
            assert_eq!(decode_slots(workers, None), workers);
        }
        // No worker started: the gate still lets one decode through.
        assert_eq!(decode_slots(0, None), 1);
        // The gate built from it never makes a worker wait.
        let gate = Slots::new(decode_slots(12, None));
        let held: Vec<_> = (0..12).map(|i| gate.take(i % 2 == 0)).collect();
        assert_eq!(gate.free.lock().unwrap().0, 0);
        drop(held);
        assert_eq!(gate.free.lock().unwrap().0, 12);
    }

    #[test]
    fn the_dstorage_slots_experiment_sets_the_count_for_ab_runs() {
        assert_eq!(slots_override(None), None);
        for (value, n) in [("4", 4), (" 8 ", 8), ("12", 12), ("1", 1), ("16", 16), ("\"8\"", 8), ("'12'", 12)] {
            assert_eq!(slots_override(Some(value)), Some(n), "{value}");
        }
        for bad in ["0", "17", "-1", "eight", "", "\"\"", "\"8'"] {
            assert_eq!(slots_override(Some(bad)), None, "{bad}");
        }
        // The count asked for caps the default, within the workers.
        assert_eq!(decode_slots(12, Some(4)), 4);
        assert_eq!(decode_slots(12, Some(8)), 8);
        assert_eq!(decode_slots(12, Some(12)), 12);
        assert_eq!(decode_slots(12, Some(16)), 12);
    }

    #[test]
    fn the_decode_gate_never_lets_more_than_its_slots_run() {
        use std::sync::atomic::AtomicUsize;
        let slots: &'static Slots = Box::leak(Box::new(Slots::new(3)));
        let running: &'static AtomicUsize = Box::leak(Box::new(AtomicUsize::new(0)));
        let most: &'static AtomicUsize = Box::leak(Box::new(AtomicUsize::new(0)));
        let threads: Vec<_> = (0..12)
            .map(|t| {
                std::thread::spawn(move || {
                    for _ in 0..20 {
                        let _held = slots.take(t % 3 == 0);
                        let now = running.fetch_add(1, Ordering::SeqCst) + 1;
                        most.fetch_max(now, Ordering::SeqCst);
                        std::thread::yield_now();
                        running.fetch_sub(1, Ordering::SeqCst);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().expect("a decoding thread");
        }
        assert!(most.load(Ordering::SeqCst) <= 3);
        assert_eq!(*slots.free.lock().unwrap(), (3, 0), "every slot given back, no blocked decode left waiting");
    }

    #[test]
    fn dstorage_workers_are_capped_by_installed_memory() {
        assert_eq!(streaming_workers(12, 12, 0), 2);
        assert_eq!(streaming_workers(4, 8, 0), 2);
        assert_eq!(streaming_workers(1, 1, 0), 1);
        assert_eq!(streaming_workers(2, 2, 0), 2);
        assert_eq!(streaming_workers(12, 12, 6), 6);
        assert_eq!(streaming_workers(12, 16, 0), 12);
        assert_eq!(dstorage_workers_for(Some(15), 16), 4);
        assert_eq!(dstorage_workers_for(Some(16), 16), 4);
        assert_eq!(dstorage_workers_for(Some(17), 16), 6);
        assert_eq!(dstorage_workers_for(Some(23), 16), 6);
        assert_eq!(dstorage_workers_for(Some(24), 16), 6);
        assert_eq!(dstorage_workers_for(Some(25), 16), 12);
        assert_eq!(dstorage_workers_for(Some(31), 24), 12);
        assert_eq!(dstorage_workers_for(Some(32), 16), 12);
        assert_eq!(dstorage_workers_for(Some(33), 32), 16);
        assert_eq!(dstorage_workers_for(Some(63), 32), 16);
        assert_eq!(dstorage_workers_for(Some(64), 32), 16);
        assert_eq!(dstorage_workers_for(Some(65), 32), 24);
        assert_eq!(dstorage_workers_for(Some(128), 32), 24);
        assert_eq!(dstorage_workers_for(None, 12), 8);
        assert_eq!(dstorage_workers_for(Some(32), 4), 4);
        assert_eq!(dstorage_workers_for(Some(16), 0), 1);
    }

    fn test_lanes(staging: u64) -> Lanes {
        Lanes {
            lanes: HashMap::new(),
            next_id: 0,
            next_seq: 0,
            staged: 0,
            staging,
            // The reads ahead may take the whole buffer, as these tests of
            // staging were written for.
            staged_ahead: 0,
            ahead_staging: staging,
            adaptive_staging: false,
            starved: false,
            blocked: None,
            clock: [0; 4],
            now: 0,
            lane_now: [0; 4],
            // Oldest first, as these tests of staging were written for.
            oldest_first_after: std::time::Duration::ZERO,
            blocked_aged: BLOCKED_AGED,
        }
    }

    fn test_req(source_size: u32, options: u64) -> Request {
        Request {
            options,
            destination: std::ptr::null_mut(),
            _page_offset: 0,
            destination_size: source_size,
            source: std::ptr::null(),
            offset: 0,
            source_size,
            intermediate_size: 0,
            tag: 0,
            name: std::ptr::null(),
        }
    }

    fn push_read(lanes: &mut Lanes, id: u64, source_size: u32) {
        lanes
            .lanes
            .get_mut(&id)
            .unwrap()
            .unsubmitted
            .push(Command::Read(QueuedRequest::new(test_req(source_size, ZLIB)), None));
        lanes.submit(id);
    }

    #[test]
    fn staging_accounts_for_raw_bounce_and_both_decode_buffers() {
        let mut req = test_req(1024, 0);
        assert_eq!(staging_bytes(&req), 1024);
        req.options = MEMORY_SOURCE;
        assert_eq!(staging_bytes(&req), 0);
        req.options = ZLIB | 2;
        req.intermediate_size = 4096;
        assert_eq!(staging_bytes(&req), 5120);
        req.options |= MEMORY_SOURCE;
        assert_eq!(staging_bytes(&req), 4096);
    }

    #[test]
    fn start_bypasses_head_of_line_blocking_across_lanes_and_allows_first_large_request() {
        let mut lanes = test_lanes(16 << 20);
        lanes.lanes.insert(1, Lane::new(1, 8));
        lanes.lanes.insert(2, Lane::new(0, 8));

        // First large request (> staging) is still allowed when staged == 0.
        push_read(&mut lanes, 1, 20 << 20);
        let mut large = lanes.start().expect("first large request allowed");
        assert_eq!(large.lane, 1);
        assert_eq!(lanes.staged, 20 << 20);
        lanes.release_staging(&mut large);
        assert_eq!(lanes.staged, 0);
        assert_eq!(large.staging, 0);
        lanes.finish(&large, Ok(()));
        assert_eq!(lanes.staged, 0);

        // Hold 10 MiB in flight; high-priority lane 1 wants 12 MiB (doesn't fit),
        // normal-priority lane 2 wants 4 MiB (fits) -> lane 2 starts instead of HoL blocking.
        push_read(&mut lanes, 2, 10 << 20);
        let hold = lanes.start().expect("10 MiB request fits");
        assert_eq!(lanes.staged, 10 << 20);

        push_read(&mut lanes, 1, 12 << 20);
        push_read(&mut lanes, 2, 4 << 20);

        let small = lanes.start().expect("smaller lane 2 request bypasses HoL");
        assert_eq!(small.lane, 2);
        assert_eq!(lanes.staged, 14 << 20);
        assert!(!lanes.starved);

        // Now only lane 1's 12 MiB remains and doesn't fit -> starved.
        assert!(lanes.start().is_none());
        assert!(lanes.starved);

        lanes.finish(&hold, Ok(()));
        lanes.finish(&small, Ok(()));
        assert_eq!(lanes.staged, 0);
        let now_fits = lanes.start().expect("lane 1 fits once staging freed");
        assert_eq!(now_fits.lane, 1);
        lanes.finish(&now_fits, Ok(()));
    }

    #[test]
    fn start_prevents_hol_starvation_under_sustained_small_requests() {
        // 1. Sustained stream of small requests while a holding job keeps staging > 0.
        let mut lanes = test_lanes(16 << 20);
        lanes.lanes.insert(1, Lane::new(1, 32));
        lanes.lanes.insert(2, Lane::new(0, 64));

        push_read(&mut lanes, 2, 10 << 20);
        let hold = lanes.start().expect("10 MiB hold starts");
        assert_eq!(lanes.staged, 10 << 20);

        push_read(&mut lanes, 1, 12 << 20);
        for _ in 0..8 {
            push_read(&mut lanes, 2, 2 << 20);
        }

        let mut bypasses = 0usize;
        for _ in 0..(MAX_HOL_BYPASS + 4) {
            if let Some(job) = lanes.start() {
                assert_eq!(job.lane, 2, "only small fitting requests may bypass hold");
                bypasses += 1;
                lanes.finish(&job, Ok(()));
                push_read(&mut lanes, 2, 2 << 20);
            } else {
                assert!(lanes.starved);
                break;
            }
        }
        assert_eq!(bypasses, MAX_HOL_BYPASS);

        lanes.finish(&hold, Ok(()));
        assert_eq!(lanes.staged, 0);
        let large = lanes
            .start()
            .expect("blocked large winner starts immediately after drain");
        assert_eq!(large.lane, 1);
        assert_eq!(large.staging, 12 << 20);
        lanes.finish(&large, Ok(()));

        // 2. Partial drain where hold finishes while a 6 MiB bypass stays in flight:
        //    subsequent 6 MiB requests cannot keep staged >= 6 MiB forever.
        let mut lanes = test_lanes(16 << 20);
        lanes.lanes.insert(1, Lane::new(1, 32));
        lanes.lanes.insert(2, Lane::new(0, 64));

        push_read(&mut lanes, 2, 8 << 20);
        let hold = lanes.start().expect("8 MiB hold starts");
        push_read(&mut lanes, 1, 12 << 20);
        push_read(&mut lanes, 2, 6 << 20);
        push_read(&mut lanes, 2, 6 << 20);

        let mut in_flight = lanes.start().expect("first 6 MiB bypasses hold");
        assert_eq!(in_flight.lane, 2);
        lanes.finish(&hold, Ok(()));
        assert_eq!(lanes.staged, 6 << 20);

        let mut total_bypasses = 1usize;
        for _ in 0..MAX_HOL_BYPASS {
            push_read(&mut lanes, 2, 6 << 20);
            if let Some(next) = lanes.start() {
                assert_eq!(next.lane, 2);
                total_bypasses += 1;
                lanes.finish(&in_flight, Ok(()));
                in_flight = next;
            } else {
                assert!(lanes.starved);
                break;
            }
        }
        assert_eq!(total_bypasses, MAX_HOL_BYPASS);
        assert!(lanes.start().is_none());
        assert!(lanes.starved);

        lanes.finish(&in_flight, Ok(()));
        assert_eq!(lanes.staged, 0);
        let large = lanes
            .start()
            .expect("12 MiB winner starts once remaining bypass drains");
        assert_eq!(large.lane, 1);
        lanes.finish(&large, Ok(()));

        // 3. Oversized winner (> staging) still starts at staged == 0 even with small stream.
        let mut lanes = test_lanes(16 << 20);
        lanes.lanes.insert(1, Lane::new(1, 32));
        lanes.lanes.insert(2, Lane::new(0, 64));

        push_read(&mut lanes, 2, 10 << 20);
        let hold = lanes.start().expect("10 MiB hold starts");
        push_read(&mut lanes, 1, 20 << 20);
        for _ in 0..8 {
            push_read(&mut lanes, 2, 2 << 20);
        }

        for _ in 0..MAX_HOL_BYPASS {
            let job = lanes.start().expect("bypass within budget");
            assert_eq!(job.lane, 2);
            lanes.finish(&job, Ok(()));
            push_read(&mut lanes, 2, 2 << 20);
        }
        assert!(lanes.start().is_none());
        assert!(lanes.starved);

        lanes.finish(&hold, Ok(()));
        assert_eq!(lanes.staged, 0);
        let oversized = lanes
            .start()
            .expect("oversized request starts when staged == 0");
        assert_eq!(oversized.lane, 1);
        assert_eq!(lanes.staged, 20 << 20);
        lanes.finish(&oversized, Ok(()));

        let resumed = lanes
            .start()
            .expect("small stream resumes once oversized finishes");
        assert_eq!(resumed.lane, 2);
        lanes.finish(&resumed, Ok(()));
    }

    #[test]
    fn enqueue_signal_orders_behind_preceding_reads_and_closes_aborted_statuses() {
        let mut lanes = test_lanes(16 << 20);
        lanes.lanes.insert(1, Lane::new(0, 16));
        push_read(&mut lanes, 1, 1024);
        let read_job = lanes.start().expect("read starts");

        lanes.lanes.get_mut(&1).unwrap().unsubmitted.push(Command::Signal(FenceSignal {
            retained: 0,
            value: 42,
        }));
        let mut ready = Vec::new();
        lanes.submit_with_signals(1, &mut ready);
        assert!(ready.is_empty(), "signal must wait until preceding read finishes");

        lanes.finish_with_signals(&read_job, Ok(()), &mut ready);
        assert_eq!(ready.len(), 1);
        assert_eq!(ready[0].pending.lock().unwrap().1.front().unwrap().value, 42);
        // A later completion must join the same dispatcher, even while
        // the earlier owner has dropped the scheduler lock.
        let mut later = Vec::new();
        lanes.lanes.get_mut(&1).unwrap().unsubmitted.push(Command::Signal(FenceSignal { retained: 0, value: 43 }));
        lanes.submit_with_signals(1, &mut later);
        assert!(later.is_empty());
        let state = ready[0].pending.lock().unwrap();
        assert_eq!(state.1.iter().map(|s| s.value).collect::<Vec<_>>(), [42, 43]);
    }

    fn test_array(entries: usize) -> Array {
        let pending = (0..entries).map(|_| AtomicI32::new(S_OK)).collect();
        let waited = (0..entries).map(|_| AtomicBool::new(false)).collect();
        Instance::create(Object::new("test status", &STATUS_VTABLE), StatusArray { entries: pending, waited }).cast()
    }

    fn push_status(lanes: &mut Lanes, id: u64, array: Array, index: u32) {
        // SAFETY: an array made by `test_array` with more than `index` entries.
        unsafe { &*array }.state.entries[index as usize].store(E_PENDING, Ordering::Release);
        add_ref_instance(array);
        let status = Status { array, index, submitted: Stamp::now() };
        lanes.lanes.get_mut(&id).unwrap().unsubmitted.push(Command::Status(status));
        lanes.submit(id);
    }

    #[test]
    fn cancelled_mip_retirement_blocks_status_and_fence_publication() {
        let mut lanes = test_lanes(STAGING);
        lanes.lanes.insert(1, Lane::new(0, 16));
        lanes.next_seq = 1;
        let array = test_array(1);
        lanes.lanes.get_mut(&1).unwrap().retiring.insert(0);
        push_status(&mut lanes, 1, array, 0);
        let lane = lanes.lanes.get_mut(&1).unwrap();
        lane.signals.push_back((2, FenceSignal { retained: 0, value: 42 }));
        let mut ready = Vec::new();
        lane.flush(&mut ready);
        assert!(ready.is_empty());
        assert!(!is_complete(array, 0));
        assert!(lane.retiring.remove(&0));
        lane.flush(&mut ready);
        assert!(is_complete(array, 0));
        assert_eq!(ready.len(), 1);
        release(array);
    }

    #[test]
    fn one_lane_bypasses_oversized_head_without_starving_it() {
        let mut lanes = test_lanes(16 << 20);
        lanes.oldest_first_after = std::time::Duration::from_secs(3600);
        lanes.lanes.insert(1, Lane::new(0, 16));
        push_read(&mut lanes, 1, 4 << 20);
        let hold = lanes.start().unwrap();
        push_read(&mut lanes, 1, 1 << 20);
        push_read(&mut lanes, 1, 20 << 20);
        let small = lanes.start().expect("small read behind oversized winner");
        assert_eq!(small.staging, 1 << 20);
        lanes.finish(&small, Ok(()));
        assert!(lanes.start().is_none());
        lanes.finish(&hold, Ok(()));
        let oversized = lanes.start().unwrap();
        assert_eq!(oversized.staging, 20 << 20);
        lanes.finish(&oversized, Ok(()));
    }

    #[test]
    fn reads_the_title_waits_on_go_first_then_each_queue_newest_first_and_its_status_waits_for_all() {
        let mut lanes = test_lanes(STAGING);
        lanes.oldest_first_after = std::time::Duration::from_secs(3600);
        // A real-time queue with three reads and nothing waited on, and a
        // low queue with one read and a status entry after it.
        lanes.lanes.insert(1, Lane::new(2, 16));
        lanes.lanes.insert(2, Lane::new(-1, 16));
        let array = test_array(2);
        for _ in 0..3 {
            push_read(&mut lanes, 1, 4096);
        }
        push_read(&mut lanes, 2, 4096);
        push_status(&mut lanes, 2, array, 0);
        push_status(&mut lanes, 1, array, 1);
        // Reads wait, none blocked: one worker is woken, none kept for
        // blocked reads.
        assert_eq!(lanes.wanted(), (true, false));
        // Nothing waited on: the real-time queue first, its newest read.
        let newest = lanes.start().expect("a read");
        assert_eq!((newest.lane, newest.seq, newest.blocked), (1, 2, false));
        // A worker kept for blocked reads starts none of the others.
        assert!(lanes.start_for(true).is_none());
        // The title asks for the low queue's status: its read goes first,
        // before the real-time queue's, and a kept worker may start it.
        assert_eq!(status_result(array, 0), E_PENDING);
        assert_eq!(lanes.wanted(), (true, true));
        let waited = lanes.start_for(true).expect("the blocked read");
        assert_eq!((waited.lane, waited.seq, waited.blocked), (2, 3, true));
        lanes.finish(&waited, Ok(()));
        assert!(is_complete(array, 0));
        // The status entry after reads run newest first is written only
        // once all of them have finished.
        let middle = lanes.start().expect("a read");
        assert_eq!((middle.lane, middle.seq), (1, 1));
        lanes.finish(&newest, Ok(()));
        lanes.finish(&middle, Ok(()));
        assert!(!is_complete(array, 1));
        // Its oldest, past the age guard, comes next all the same.
        lanes.oldest_first_after = std::time::Duration::ZERO;
        let oldest = lanes.start().expect("a read");
        assert_eq!((oldest.lane, oldest.seq, oldest.blocked), (1, 0, true));
        lanes.finish(&oldest, Ok(()));
        assert!(is_complete(array, 1));
        assert!(lanes.start().is_none());
        // Nothing left: nobody is woken.
        assert_eq!(lanes.wanted(), (false, false));
        release(array);
    }

    /// Two queues the title waits on: one with three reads before its
    /// status, one with one.
    fn two_waited_queues() -> (Lanes, Array) {
        let mut lanes = test_lanes(STAGING);
        lanes.lanes.insert(1, Lane::new(1, 16));
        lanes.lanes.insert(2, Lane::new(1, 16));
        let array = test_array(2);
        for _ in 0..3 {
            push_read(&mut lanes, 1, 4096);
        }
        push_status(&mut lanes, 1, array, 0);
        push_read(&mut lanes, 2, 4096);
        push_status(&mut lanes, 2, array, 1);
        assert_eq!(status_result(array, 0), E_PENDING);
        assert_eq!(status_result(array, 1), E_PENDING);
        assert_eq!(lanes.moved_up(array, 0), 3);
        assert_eq!(lanes.moved_up(array, 1), 1);
        (lanes, array)
    }

    #[test]
    fn of_the_blocked_reads_the_status_nearest_done_goes_first_unless_one_is_late() {
        let (mut lanes, array) = two_waited_queues();
        assert_eq!((lanes.lanes[&1].blocked_left(), lanes.lanes[&2].blocked_left()), (3, 1));
        // The one read before queue 2's status first: it lands at once,
        // instead of both statuses creeping forward a read at a time.
        let first = lanes.start().expect("a blocked read");
        assert_eq!((first.lane, first.blocked), (2, true));
        lanes.finish(&first, Ok(()));
        assert!(is_complete(array, 1));
        for _ in 0..3 {
            let next = lanes.start().expect("queue 1's reads");
            assert_eq!((next.lane, next.blocked), (1, true));
            lanes.finish(&next, Ok(()));
        }
        assert!(is_complete(array, 0));
        release(array);

        // Past the age bound the oldest blocked read goes first, however
        // many its status still waits for.
        let (mut lanes, array) = two_waited_queues();
        lanes.blocked_aged = std::time::Duration::ZERO;
        let oldest = lanes.start().expect("a blocked read");
        assert_eq!((oldest.lane, oldest.seq), (1, 0));
        lanes.finish(&oldest, Ok(()));
        while let Some(job) = lanes.start() {
            lanes.finish(&job, Ok(()));
        }
        release(array);
    }

    #[test]
    fn adaptive_staging_preserves_large_requests_and_shrinks_under_pressure() {
        assert_eq!(staging_floor_for(None), STAGING);
        assert_eq!(staging_floor_for(Some(16)), 64 << 20);
        assert_eq!(staging_floor_for(Some(32)), 128 << 20);
        let mut lanes = test_lanes(STAGING);
        lanes.adaptive_staging = true;
        lanes.set_staging(STAGING, Some(128 << 20));
        assert_eq!(lanes.staging_budget(false), (128 << 20, 64 << 20));
        assert_eq!(lanes.staging_budget(true), (STAGING, STAGING / 2));
        lanes.set_staging(256 << 20, Some(128 << 20));
        assert_eq!(lanes.staging_budget(false), (256 << 20, 128 << 20));
        lanes.set_staging(0, Some(128 << 20));
        assert_eq!(lanes.staging_budget(false), (0, 0));
        assert_eq!(lanes.staging_budget(true), (0, 0));
        lanes.adaptive_staging = false;
        lanes.set_staging(4 << 20, None);
        assert_eq!(lanes.staging_budget(true), (4 << 20, 0));
    }

    #[test]
    fn reads_ahead_hold_half_the_staging_and_never_pass_a_blocked_read_waiting_for_it() {
        let mut lanes = test_lanes(16 << 20);
        lanes.ahead_staging = 8 << 20;
        lanes.lanes.insert(1, Lane::new(1, 16));
        lanes.lanes.insert(2, Lane::new(1, 16));
        // Reads ahead: 6 MiB starts, another 6 MiB would pass half.
        push_read(&mut lanes, 2, 6 << 20);
        push_read(&mut lanes, 2, 6 << 20);
        let ahead = lanes.start().expect("6 MiB ahead fits");
        assert!(!ahead.blocked);
        assert_eq!((lanes.staged, lanes.staged_ahead), (6 << 20, 6 << 20));
        assert!(lanes.start().is_none(), "past half the staging for reads ahead");
        // A blocked 14 MiB read has the buffer's worth of its own.
        let array = test_array(1);
        push_read(&mut lanes, 1, 14 << 20);
        push_status(&mut lanes, 1, array, 0);
        assert_eq!(status_result(array, 0), E_PENDING);
        let mut blocked = lanes.start().expect("the blocked read beside the reads ahead");
        assert_eq!((blocked.lane, blocked.blocked), (1, true));
        assert_eq!((lanes.staged, lanes.staged_ahead), (20 << 20, 6 << 20));
        // A second blocked read that does not fit beside it waits, and no
        // read ahead passes it in the meantime.
        let second = test_array(1);
        push_read(&mut lanes, 1, 4 << 20);
        push_status(&mut lanes, 1, second, 0);
        assert_eq!(status_result(second, 0), E_PENDING);
        lanes.finish(&ahead, Ok(()));
        push_read(&mut lanes, 2, 1 << 20);
        assert!(lanes.start().is_none(), "a read ahead passed a blocked read waiting for space");
        lanes.release_staging(&mut blocked);
        assert_eq!((lanes.staged, lanes.staged_ahead), (0, 0));
        let next = lanes.start().expect("the blocked read once space is back");
        assert_eq!((next.lane, next.blocked), (1, true));
        lanes.finish(&blocked, Ok(()));
        lanes.finish(&next, Ok(()));
        while let Some(job) = lanes.start() {
            assert!(!job.blocked);
            lanes.finish(&job, Ok(()));
        }
        assert_eq!((lanes.staged, lanes.staged_ahead), (0, 0));
        release(array);
        release(second);
    }

    #[test]
    fn a_read_ahead_held_by_a_worker_is_promoted_in_place_when_the_title_waits_on_it() {
        let mut lanes = test_lanes(STAGING);
        lanes.lanes.insert(1, Lane::new(1, 16));
        let array = test_array(1);
        push_read(&mut lanes, 1, 1 << 20);
        let mut job = lanes.start().expect("a read ahead");
        assert!(!job.blocked);
        assert_eq!(lanes.staged_ahead, 1 << 20);
        assert!(!lanes.promote(job.lane, job.seq, job.staging, &mut job.blocked, false), "nothing waited on yet");
        push_status(&mut lanes, 1, array, 0);
        let asks = waits::asks();
        assert_eq!(status_result(array, 0), E_PENDING);
        assert!(waits::asks() > asks, "a first ask is counted");
        assert!(lanes.promote(job.lane, job.seq, job.staging, &mut job.blocked, false));
        assert!(job.blocked);
        assert_eq!((lanes.staged, lanes.staged_ahead), (1 << 20, 0));
        assert!(!lanes.promote(job.lane, job.seq, job.staging, &mut job.blocked, false), "once");
        lanes.finish(&job, Ok(()));
        assert_eq!((lanes.staged, lanes.staged_ahead), (0, 0));
        assert!(is_complete(array, 0));
        release(array);
    }

    #[test]
    fn a_blocked_decode_takes_the_next_slot_before_reads_ahead() {
        assert!(Slots::may_take(1, 0, false));
        assert!(!Slots::may_take(1, 1, false), "a read ahead leaves the slot to a blocked decode");
        assert!(Slots::may_take(1, 1, true));
        assert!(!Slots::may_take(0, 0, true));
        let slots = Slots::new(1);
        let held = slots.take(true);
        drop(held);
        let _again = slots.take(false);
    }

    #[test]
    fn a_read_ahead_decode_turned_blocked_while_waiting_takes_the_next_slot_first() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let slots = Slots::new(1);
        let held = slots.take(false);
        let demanded = AtomicBool::new(false);
        let order = std::sync::Mutex::new(Vec::new());
        std::thread::scope(|s| {
            s.spawn(|| {
                let _slot = slots.take(false);
                order.lock().unwrap().push("ahead");
            });
            s.spawn(|| {
                let _slot = slots.take_with(|| demanded.load(Ordering::Acquire));
                order.lock().unwrap().push("leader");
            });
            std::thread::sleep(std::time::Duration::from_millis(30));
            // A blocked follower joins the waiting leader's shared decode.
            demanded.store(true, Ordering::Release);
            slots.wake();
            while slots.free.lock().unwrap().1 != 1 {
                std::thread::yield_now();
            }
            drop(held);
        });
        assert_eq!(*order.lock().unwrap(), ["leader", "ahead"]);
        assert_eq!(*slots.free.lock().unwrap(), (1, 0));
    }

    #[test]
    fn a_running_read_ahead_leading_a_demanded_decode_moves_to_the_blocked_share() {
        let mut lanes = test_lanes(1 << 20);
        lanes.staged = 300;
        lanes.staged_ahead = 300;
        let mut blocked = false;
        assert!(!lanes.promote(7, 3, 300, &mut blocked, false));
        assert!(lanes.promote(7, 3, 300, &mut blocked, true));
        assert!(blocked);
        assert_eq!((lanes.staged, lanes.staged_ahead), (300, 0));
        // Once blocked, never promoted (and never counted) twice.
        assert!(!lanes.promote(7, 3, 300, &mut blocked, true));
        assert_eq!(lanes.staged_ahead, 0);
    }

    #[test]
    fn one_worker_in_six_is_kept_for_blocked_reads() {
        assert_eq!(reserved_workers(1), 0);
        assert_eq!(reserved_workers(2), 1);
        assert_eq!(reserved_workers(6), 1);
        // Both playtest machines ran 12 workers.
        assert_eq!(reserved_workers(12), 2);
        assert_eq!(reserved_workers(64), 10);
    }

    #[test]
    fn a_burst_woken_one_worker_at_a_time_is_served_to_the_last_read() {
        // The real pool: each submit wakes one worker and each worker that
        // starts a read wakes the next, so no read is left waiting for a
        // wake that never comes. Reads with no source fail at once.
        let scheduler = scheduler().expect("scheduler");
        for blocked in [false, true] {
            let array = test_array(1);
            let id = {
                let mut lanes = scheduler.lock();
                let id = lanes.next_id;
                lanes.next_id += 1;
                lanes.lanes.insert(id, Lane::new(1, 256));
                for _ in 0..100 {
                    push_read(&mut lanes, id, 4096);
                }
                id
            };
            {
                let mut lanes = scheduler.lock();
                push_status(&mut lanes, id, array, 0);
                scheduler.wake(&lanes);
            }
            if blocked {
                // The title asks: a kept worker is woken for these too.
                status_result(array, 0);
            }
            let start = std::time::Instant::now();
            while !is_complete(array, 0) {
                assert!(start.elapsed() < std::time::Duration::from_secs(20), "reads left waiting (blocked: {blocked})");
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
            close_lane(id);
            release(array);
        }
    }

    #[test]
    fn close_lane_aborts_pending_status_entries_instead_of_leaving_pending() {
        let scheduler = scheduler().expect("scheduler");
        let error_event = Arc::new(AtomicUsize::new(0));
        let entries = vec![AtomicI32::new(E_PENDING)].into_boxed_slice();
        let waited = vec![AtomicBool::new(false)].into_boxed_slice();
        let array: Array = Instance::create(
            Object::new("test status", &STATUS_VTABLE),
            StatusArray { entries, waited },
        )
        .cast();
        let id = {
            let mut lanes = scheduler.lock();
            let id = lanes.next_id;
            lanes.next_id += 1;
            let mut lane = Lane::with_desc(0, 0, 16, 0, Arc::clone(&error_event));
            add_ref_instance(array);
            lane.unsubmitted.push(Command::Status(Status {
                array,
                index: 0,
                submitted: Stamp::now(),
            }));
            lanes.lanes.insert(id, lane);
            id
        };
        assert_eq!(status_result(array, 0), E_PENDING);
        close_lane(id);
        assert_eq!(status_result(array, 0), E_ABORT);
        assert!(is_complete(array, 0));
        release(array);
    }

    #[test]
    fn get_error_event_returns_valid_win32_handle() {
        let q: *mut Instance<Queue> = Instance::create(
            Object::new("dstorage queue", &QUEUE_VTABLE),
            Queue {
                id: u64::MAX,
                error_event: Arc::new(AtomicUsize::new(0)),
            },
        )
        .cast();
        let h = get_error_event(q);
        assert!(!h.is_null(), "GetErrorEvent must return a valid Win32 event handle");
        assert_eq!(get_error_event(q), h, "subsequent GetErrorEvent calls reuse the same handle");
        let mut rec = ErrorRecordHeader {
            failure_count: 99,
            first_failure_hr: E_FAIL,
        };
        retrieve_error_record(q, (&raw mut rec).cast());
        assert_eq!(rec.failure_count, 0);
        assert_eq!(rec.first_failure_hr, S_OK);
        release(q);
    }
}
