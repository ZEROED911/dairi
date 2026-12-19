//! `DAIRI_HEAP_DIRECT` (default on where GPU upload heaps can be mapped).
//! Sharded producers keep their snapshots in cached RAM. The submitter
//! streams an eligible batch directly to mapped memory, in the same order,
//! using the same coalescing as the copy path. Other batches stay queued.
//! Single-lock producers can write in place at announcement instead.
//!
//! The queued copy (`Feed::queue`) puts the bytes up on the copy queue just
//! ahead of the next submission, and every submission waits for the copy
//! queue (`Host::behind_copies`): much of the graphics queue's idle a frame
//! is that wait. Written in place, the bytes need no copy and no wait.
//!
//! The cut. A queued copy goes with the first host submission that takes
//! the feed's copies after it was queued (`heapfeed::send`, inside
//! `Host::submit`, under the submission lock). Since submit-ahead the
//! title's `ExecuteCommandLists` usually returns before that: its calls wait
//! in submit-ahead's line or on a queue held at a wait for a memory value,
//! and `Host::submit` runs later on the submit thread. So the moment that
//! decides which submission sees a queued copy is the host submission's cut,
//! not the title's call. Writes in place are numbered by the same moment:
//! [`cut_locked`] is called in every `Host::submit` right after its last
//! take of the feed's copies, under the feed's lock, and it waits for the
//! bytes of every write in place decided before it. A write in place decided
//! before submission `n`'s cut is seen by `n` whole, exactly as a copy queued
//! then would be.
//!
//! Per [`SPAN`]-byte stripe of the heap, two marks, each a host submission
//! number:
//! - `COPY`: the submission whose cut took the newest queued copy into the
//!   stripe, or [`PENDING`] while that copy waits for a cut. Its copy has run
//!   once that submission has finished (`crate::host::finished`). Until then
//!   a write in place could be overwritten by that older copy, so the stripe
//!   is queued.
//! - `DIRECT`: the first submission that can see the stripe's newest write
//!   in place: the one after the newest cut when the write was decided. While
//!   that submission is cut and not finished, a write in place could change
//!   bytes it reads, so the stripe is queued instead, as today: its copy goes
//!   with the next cut.
//!
//! Title submissions waiting in submit-ahead's line (or held at a memory
//! wait) are not counted as in flight, on purpose: none of them is cut yet,
//! so a write in place before their cut reaches each of them whole, and the
//! queued copy that would replace it would be taken by the very same cut and
//! reach the same submission.
//!
//! Needs GPU upload heaps: Windows 11 24H2 or later with a large BAR (on
//! older releases the runtime has none, and the heap is fed through the copy
//! queue whatever the switch says).
//!
//! No list retains a complete read set outside diagnostics. A second
//! submission can still be reading the bytes after their first viewer
//! finishes. Require *all* previous cuts retired before writing in place.
//! Never wait for retirement on this path.
//!
//! In sharded mode only the submitter writes to the map. Its two drains
//! within one submission are ordered by the staged stripes as well as CUT. In
//! single-lock mode every queue, mark and cut meets under the feed lock.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering::Acquire, Ordering::Relaxed, Ordering::Release};

/// Bytes of a stripe: the heap's title range is cut into stripes of this
/// size from address 0.
const SPAN: usize = 64 << 10;

fn enabled(value: Option<&str>) -> bool {
    value.is_none_or(|v| {
        let v = v.trim();
        v == "1" || v.eq_ignore_ascii_case("on") || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("auto")
    })
}

/// Try the mapped heap by default. Failure to create or map it leaves
/// the normal copy path in use.
pub(crate) fn wanted() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let value = std::env::var_os("DAIRI_HEAP_DIRECT").or_else(|| std::env::var_os("LARP_HEAP_DIRECT"));
        enabled(value.as_ref().map(|v| v.to_str().unwrap_or_default()))
    })
}

/// Whether the fed heap may be made in CPU-mapped card memory: requires
/// D3D12 GPU upload heap support (`D3D12_FEATURE_D3D12_OPTIONS16::GPUUploadHeapSupported`).
pub(crate) fn mapped_heap_allowed(upload_heaps: bool) -> bool {
    upload_heaps
}

/// A stripe's `COPY` mark while its newest queued copy waits for a cut.
const PENDING: u64 = u64::MAX;

/// Whether a write in place is safe for a stripe whose marks are `copy` and
/// `direct`, with submissions up to `cut` cut and up to `finished` done.
pub(crate) fn may_write(copy: u64, direct: u64, finished: u64, cut: u64) -> bool {
    let copy_landed = copy <= finished;
    // Every previous cut must be complete, not just the first one.
    // The only unretired mark allowed is another write for the same
    // not-yet-cut submission.
    let same_batch = direct == cut.saturating_add(1);
    copy_landed && cut <= finished && (direct <= finished || same_batch)
}

/// Why a range may not be written in place ([`Marks::check`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    InPlace,
    /// A queued copy into a stripe has not run (or not been cut).
    CopyPending,
    /// A submission in flight is the first to see a stripe's newest write in place.
    InFlight,
}

/// The two marks of every stripe of the heap.
struct Marks {
    copy: Box<[AtomicU64]>,
    direct: Box<[AtomicU64]>,
}

fn stripes_of(from: usize, to: usize) -> std::ops::RangeInclusive<usize> {
    from / SPAN..=(to - 1) / SPAN
}

impl Marks {
    /// For a heap of `heap_len` bytes whose first fill is queued: every
    /// stripe waits for its cut.
    fn new(heap_len: usize, initial_copy: u64) -> Marks {
        let stripes = heap_len.div_ceil(SPAN);
        Marks {
            copy: (0..stripes).map(|_| AtomicU64::new(initial_copy)).collect(),
            direct: (0..stripes).map(|_| AtomicU64::new(0)).collect(),
        }
    }

    /// Heap offsets `[from, to)` (`from < to`) against submissions cut up to
    /// `cut` and finished up to `finished`.
    fn check(&self, from: usize, to: usize, finished: u64, cut: u64) -> Verdict {
        let mut verdict = Verdict::InPlace;
        for s in stripes_of(from, to) {
            let (Some(c), Some(d)) = (self.copy.get(s), self.direct.get(s)) else { return Verdict::CopyPending };
            let (c, d) = (c.load(Relaxed), d.load(Relaxed));
            if !may_write(c, d, finished, cut) {
                if c > finished {
                    return Verdict::CopyPending;
                }
                verdict = Verdict::InFlight;
            }
        }
        verdict
    }

    /// `[from, to)` written in place with submissions up to `cut` cut: the
    /// next one is the first to see it.
    fn wrote(&self, from: usize, to: usize, cut: u64) {
        for s in stripes_of(from, to) {
            if let Some(d) = self.direct.get(s) {
                d.fetch_max(cut + 1, Relaxed);
            }
        }
    }

    /// `[from, to)` queued for a copy: pending until a cut takes it.
    fn queued(&self, from: usize, to: usize) {
        for s in stripes_of(from, to) {
            if let Some(c) = self.copy.get(s) {
                c.store(PENDING, Relaxed);
            }
        }
    }

    /// Submission `number`'s cut took the queued copies into `[at, at + len)`
    /// of `ranges`: every copy queued so far (a take empties the feed's list, all
    /// under its lock), so each stripe's newest copy is among them.
    fn sent(&self, ranges: impl Iterator<Item = (u64, u64)>, number: u64) {
        for (at, len) in ranges.filter(|&(_, len)| len > 0) {
            for s in stripes_of(at as usize, (at + len) as usize) {
                if let Some(c) = self.copy.get(s) {
                    c.store(number, Relaxed);
                }
            }
        }
    }
}

static MARKS: OnceLock<Marks> = OnceLock::new();
// Under the submission lock. A queued early drain can still be writing
// even if every previous submission has completed.
static LAST_SEND: AtomicU64 = AtomicU64::new(0);
static TOTAL_RANGES: AtomicU64 = AtomicU64::new(0);
static TOTAL_BYTES: AtomicU64 = AtomicU64::new(0);
static TOTAL_BATCHES: AtomicU64 = AtomicU64::new(0);
/// Mapped fed-heap route state: 0=uninit, 1=active, 2=disabled, 3=unsupported, 4=alloc_failed.
static ROUTE_STATE: AtomicU64 = AtomicU64::new(0);
/// Sharded direct-route rejection counters: [unflushed_pending, in_flight_submissions, stripe_copy_pending].
static BATCH_REJECTS: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

pub(super) fn record_route(direct_requested: bool, gpu_upload_supported: bool, mapped_ok: bool) {
    let state = if mapped_ok {
        1
    } else if !direct_requested {
        2
    } else if !gpu_upload_supported {
        3
    } else {
        4
    };
    ROUTE_STATE.store(state, Relaxed);
}

pub(super) fn route_stats() -> [u64; 4] {
    [
        ROUTE_STATE.load(Relaxed),
        BATCH_REJECTS[0].load(Relaxed),
        BATCH_REJECTS[1].load(Relaxed),
        BATCH_REJECTS[2].load(Relaxed),
    ]
}

pub(super) fn note_stripe_reject() {
    BATCH_REJECTS[2].fetch_add(1, Relaxed);
}

pub(super) fn totals() -> [u64; 4] {
    [u64::from(in_use()), TOTAL_RANGES.load(Relaxed), TOTAL_BYTES.load(Relaxed), TOTAL_BATCHES.load(Relaxed)]
}

/// Completion snapshot for the only mapped writer in sharded mode. The
/// submit lock excludes new cuts and sends until this drain is finished.
#[derive(Clone, Copy)]
pub(super) struct BatchCopies<'a> {
    pending: Option<&'a Marks>,
    finished: u64,
}

impl BatchCopies<'_> {
    pub(super) fn clear(self, from: usize, to: usize) -> bool {
        self.pending.is_none_or(|marks| stripes_of(from, to).all(|i| {
            marks.copy.get(i).is_some_and(|mark| mark.load(Relaxed) <= self.finished)
        }))
    }
}

pub(super) fn batch_copies(unflushed: bool) -> Option<BatchCopies<'static>> {
    let finished = crate::host::finished();
    if unflushed {
        BATCH_REJECTS[0].fetch_add(1, Relaxed);
        return None;
    }
    if cut_now() > finished {
        BATCH_REJECTS[1].fetch_add(1, Relaxed);
        return None;
    }
    let pending = if LAST_SEND.load(Relaxed) > finished { Some(MARKS.get()?) } else { None };
    Some(BatchCopies { pending, finished })
}

#[cfg(test)]
pub(super) fn bench_early_copy() -> BatchCopies<'static> {
    static TEST: OnceLock<Marks> = OnceLock::new();
    let marks = TEST.get_or_init(|| {
        let marks = Marks::new(3 * SPAN, 0);
        marks.sent(std::iter::once((0, 4096)), 2);
        marks
    });
    BatchCopies { pending: Some(marks), finished: 1 }
}

#[cfg(test)]
pub(super) fn no_batch_copies() -> BatchCopies<'static> {
    BatchCopies { pending: None, finished: 0 }
}

pub(super) fn staged(ranges: usize, bytes: u64, pending: bool) {
    if ranges == 0 {
        return;
    }
    let i = if pending { 2 } else { 4 };
    COUNTS[i].fetch_add(ranges as u64, Relaxed);
    COUNTS[i + 1].fetch_add(bytes, Relaxed);
}

pub(super) fn copies_issued(ranges: impl Iterator<Item = (u64, u64)>, number: u64) {
    sent(ranges, number);
    LAST_SEND.store(number, Relaxed);
}

/// Records a sharded direct write's stripe ownership so both sharded and
/// single-lock routes maintain identical `MARKS.direct` generations.
pub(super) fn mark_batch_written(from: usize, to: usize) {
    if from < to
        && let Some(m) = MARKS.get()
    {
        m.wrote(from, to, cut_now());
    }
}

/// The submission lock is still held, so no write epoch is needed here.
pub(super) fn batch_written(ranges: usize, bytes: u64) {
    drain();
    count_written(ranges as u64, bytes);
    TOTAL_BATCHES.fetch_add(1, Relaxed);
}

fn count_written(ranges: u64, bytes: u64) {
    COUNTS[0].fetch_add(ranges, Relaxed);
    COUNTS[1].fetch_add(bytes, Relaxed);
    TOTAL_RANGES.fetch_add(ranges, Relaxed);
    TOTAL_BYTES.fetch_add(bytes, Relaxed);
}

/// The newest host submission past its cut ([`cut_locked`]). Set under the
/// feed's lock.
static CUT: AtomicU64 = AtomicU64::new(0);

/// The newest host submission whose lists were handed to the card
/// ([`executed`], fired from `Host::submit` right after `send_groups` /
/// `send_lists`, on every path past the cut via a guard). P0 (#5707): a
/// write in place decided while `CUT > EXECUTED` would be stamped
/// `CUT + 1` ("first seen by N+1") yet land in card memory ahead of
/// submission N's GPU reads, tearing across them; while the window is open
/// every write falls back to its queued copy instead.
static EXECUTED: AtomicU64 = AtomicU64::new(0);

/// Serializes the card-buffer memcpys of writes decided in place, in
/// announcement order. P1 (#5707): concurrent `written` calls otherwise race
/// each other's write-combining stores over overlapping ranges. Taken while
/// the feed's lock is still held (so memcpy order matches decision order)
/// and released after the bytes land and drain; never the reverse order
/// (the feed's lock is never acquired while this is held).
static WRITE_ORDER: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Raised at each cut, under the feed's lock; writes in place decided under
/// it are counted in [`WRITING`] by its parity until their bytes are written.
static EPOCH: AtomicU64 = AtomicU64::new(0);
static WRITING: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Writes in place and bytes; announcements queued instead because of a
/// mark (copy pending, submission in flight) and bytes; since the last line.
static COUNTS: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

/// Whether writes in place are in use (the heap is in card memory the CPU
/// maps and was filled): one load.
pub(super) fn in_use() -> bool {
    MARKS.get().is_some()
}

/// Publish the first fill after the CPU's mapped writes have drained.
pub(super) fn start(heap_len: usize) {
    drain();
    let _ = MARKS.set(Marks::new(heap_len, 0));
    count_written(1, heap_len as u64);
}

/// Whether a cut submission has not been handed to the card yet (P0,
/// #5707): writes in place must fall back to their queued copies meanwhile.
pub(super) fn post_cut() -> bool {
    CUT.load(Acquire) != EXECUTED.load(Acquire)
}

/// Heap offsets `[from, to)` (`from < to`): whether they may be written in
/// place now. Under the feed's lock. Counted.
pub(super) fn may(from: usize, to: usize) -> bool {
    let Some(m) = MARKS.get() else { return false };
    // P0: decided after a cut but before its execute, a write stamped
    // `CUT + 1` would land ahead of that submission's GPU reads.
    if post_cut() {
        COUNTS[4].fetch_add(1, Relaxed);
        COUNTS[5].fetch_add((to - from) as u64, Relaxed);
        return false;
    }
    let verdict = m.check(from, to, crate::host::finished(), CUT.load(Relaxed));
    let bytes = (to - from) as u64;
    match verdict {
        Verdict::InPlace => {}
        Verdict::CopyPending => {
            COUNTS[2].fetch_add(1, Relaxed);
            COUNTS[3].fetch_add(bytes, Relaxed);
        }
        Verdict::InFlight => {
            COUNTS[4].fetch_add(1, Relaxed);
            COUNTS[5].fetch_add(bytes, Relaxed);
        }
    }
    verdict == Verdict::InPlace
}

/// Heap offsets `[from, to)` are to be written in place: marked, under the
/// feed's lock.
pub(super) fn wrote(from: usize, to: usize) {
    count_written(1, (to - from) as u64);
    if let Some(m) = MARKS.get() {
        m.wrote(from, to, CUT.load(Relaxed));
    }
}

/// Heap offsets `[from, to)` were queued for a copy. Under the feed's lock.
pub(super) fn queued(from: usize, to: usize) {
    if let Some(m) = MARKS.get() {
        m.queued(from, to);
    }
}

/// Submission `number`'s take of the queued copies (heap-relative offsets).
/// Under the feed's lock.
pub(super) fn sent(ranges: impl Iterator<Item = (u64, u64)>, number: u64) {
    if let Some(m) = MARKS.get() {
        m.sent(ranges, number);
    }
}

/// `n` writes in place decided under the feed's lock (held): counted until
/// their bytes are written ([`written`]); the epoch to give it.
pub(super) fn writing(n: usize) -> u64 {
    let epoch = EPOCH.load(Relaxed);
    WRITING[(epoch & 1) as usize].fetch_add(n as u64, Release);
    epoch
}

/// The `n` writes of `epoch` ([`writing`]) have their bytes in the card
/// buffer. The fence drains the processor's write-combining buffers first:
/// an `SFENCE` on x86-64 (cheaper than a full `SeqCst` fence, and enough:
/// only the CPU's WC stores must land before the GPU is told), a `SeqCst`
/// fence elsewhere.
pub(super) fn written(epoch: u64, n: usize) {
    drain();
    WRITING[(epoch & 1) as usize].fetch_sub(n as u64, Release);
}

pub(super) fn drain() {
    #[cfg(target_arch = "x86_64")]
    // SAFETY: `SFENCE` only orders the CPU's own stores; no memory is
    // touched.
    unsafe {
        std::arch::x86_64::_mm_sfence()
    };
    #[cfg(not(target_arch = "x86_64"))]
    std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
}

/// Submission `number` is past its last take of the feed's copies, under the
/// feed's lock (held when the heap is written in place; with buffer objects'
/// writes in place alone, not needed: theirs are decided under their own
/// lock and written inside the close's call): from here on a write in place
/// is first seen by the next one. The epoch whose writes the cut waits for
/// ([`wait_written`]).
pub(super) fn cut_locked(number: u64) -> u64 {
    CUT.fetch_max(number, Relaxed);
    EPOCH.fetch_add(1, Relaxed)
}

/// The newest host submission past its cut ([`cut_locked`]).
pub(super) fn cut_now() -> u64 {
    CUT.load(Relaxed)
}

/// Submission `number`'s lists were handed to the card: from here on a write
/// decided in place is first seen by a later submission, so the post-cut
/// window closes. Fired on every path past the cut (a guard in
/// `Host::submit`); `fetch_max` so a stale fire can never move it back.
pub(super) fn executed(number: u64) {
    EXECUTED.fetch_max(number, Relaxed);
}

/// The cut's second epoch bump, for object-direct closes: call while holding
/// `OWNED_SENDS` (`crate::shadow`), after [`cut_locked`]. Closes enter their
/// write epoch under that same lock, so one is either counted in an epoch
/// the cut waits for or enters the next one (decided after the cut, hence
/// covered by the [`post_cut`] gate). Returns the waited epoch.
pub(super) fn bump_epoch_locked() -> u64 {
    EPOCH.fetch_add(1, Relaxed)
}

/// The card-buffer memcpy order of writes decided in place (P1, #5707):
/// take while the feed's lock is still held, hold across the bytes landing
/// and draining. Never acquire the feed's lock while this is held.
pub(super) fn write_order() -> std::sync::MutexGuard<'static, ()> {
    WRITE_ORDER.lock().unwrap_or_else(|e| e.into_inner())
}

/// Waits until the writes in place of `epoch` (decided before its cut) have
/// their bytes in the card buffer: a short spin, then yields, then 1 ms sleep
/// backoff to avoid Windows priority-inversion starvation. The feed's lock is
/// not held.
pub(super) fn wait_written(epoch: u64) {
    let writing = &WRITING[(epoch & 1) as usize];
    for _ in 0..2_000 {
        if writing.load(Acquire) == 0 {
            return;
        }
        std::hint::spin_loop();
    }
    let mut yields = 0u32;
    while writing.load(Acquire) != 0 {
        if yields < 256 {
            yields += 1;
            std::thread::yield_now();
        } else {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
}

/// The meter's line (`heapfeed::line`), when in use.
pub(super) fn line(frames: f64) {
    let c: [u64; 6] = std::array::from_fn(|i| COUNTS[i].swap(0, Relaxed));
    if MARKS.get().is_none() {
        return;
    }
    let all = c[0] + c[2] + c[4];
    tracing::info!(
        "the fed graphics heap written in place (DAIRI_HEAP_DIRECT=1) per frame: {:.0} ranges ({:.2} MB); \
         queued instead, a copy into the stripe still pending {:.1} ({:.3} MB), \
         the stripe seen by a submission in flight {:.1} ({:.3} MB); {:.2} % in place",
        c[0] as f64 / frames,
        c[1] as f64 / 1e6 / frames,
        c[2] as f64 / frames,
        c[3] as f64 / 1e6 / frames,
        c[4] as f64 / frames,
        c[5] as f64 / 1e6 / frames,
        if all == 0 { 0.0 } else { 100.0 * c[0] as f64 / all as f64 },
    );
}

#[cfg(test)]
mod tests {
    use super::{Marks, PENDING, SPAN, Verdict, mapped_heap_allowed, may_write};

    #[test]
    fn auto_mode_respects_explicit_opt_out_and_capability() {
        for value in [None, Some("1"), Some(" on "), Some("TRUE"), Some("auto")] {
            assert!(super::enabled(value));
        }
        for value in ["0", "off", "false", "unspecified", ""] {
            assert!(!super::enabled(Some(value)));
        }
        assert!(!mapped_heap_allowed(false));
    }

    #[test]
    fn a_merged_or_padded_copy_must_reserve_both_stripes() {
        let m = Marks::new(2 * SPAN, PENDING);
        m.sent([(0, 2 * SPAN as u64)].into_iter(), 1);
        m.queued(SPAN - 32, SPAN - 2);
        m.queued(SPAN - 2, SPAN + 4);
        assert_eq!(m.check(SPAN, SPAN + 1, 1, 1), Verdict::CopyPending);
        m.sent([((SPAN - 32) as u64, 36)].into_iter(), 2);
        assert_eq!(m.check(SPAN, SPAN + 1, 1, 2), Verdict::CopyPending);
        assert_eq!(m.check(SPAN, SPAN + 1, 2, 2), Verdict::InPlace);
    }

    #[test]
    fn a_retired_first_viewer_does_not_prove_later_readers_are_done() {
        assert!(!may_write(1, 3, 3, 4));
        assert!(!may_write(1, 0, 3, 4));
        assert!(may_write(1, 3, 4, 4));
    }

    #[test]
    fn an_early_copy_blocks_only_its_stripes_during_the_late_drain() {
        let marks = Marks::new(3 * SPAN, 0);
        marks.sent(std::iter::once((SPAN as u64, 4)), 8);
        let pending = super::BatchCopies { pending: Some(&marks), finished: 7 };
        assert!(pending.clear(0, SPAN));
        assert!(!pending.clear(SPAN - 1, SPAN + 1));
        assert!(!pending.clear(SPAN + 4, SPAN + 8));
        assert!(pending.clear(2 * SPAN, 3 * SPAN));
        assert!(super::BatchCopies { finished: 8, ..pending }.clear(0, 3 * SPAN));
    }

    #[test]
    fn a_pending_copy_keeps_the_stripe_queued() {
        // Copy cut by submission 10; 9 finished: not yet run.
        assert!(!may_write(10, 0, 9, 9));
        assert!(!may_write(10, 0, 9, 12));
        // 10 finished: the copy has run.
        assert!(may_write(10, 0, 10, 10));
        // Not cut yet: never landed, whatever has finished.
        assert!(!may_write(PENDING, 0, u64::MAX - 1, u64::MAX - 1));
    }

    #[test]
    fn a_submission_in_flight_that_sees_the_stripe_keeps_it_queued() {
        // Written in place for submission 7, which is cut (7) and not finished (6).
        assert!(!may_write(0, 7, 6, 7));
        // Not yet cut (waiting in submit-ahead's line, say): more writes for it are fine.
        assert!(may_write(0, 7, 6, 6));
        // Finished: fine.
        assert!(may_write(0, 7, 7, 7));
    }

    #[test]
    fn untouched_stripes_are_written_in_place() {
        assert!(may_write(0, 0, 0, 0));
        assert!(may_write(3, 2, 5, 5));
    }

    #[test]
    fn a_copy_not_cut_yet_holds_past_finished_submissions() {
        let m = Marks::new(4 * SPAN, PENDING);
        m.sent([(0, 4 * SPAN as u64)].into_iter(), 10);
        m.queued(SPAN + 5, SPAN + 9);
        assert_eq!(m.check(SPAN, SPAN + 16, 11, 11), Verdict::CopyPending);
        assert_eq!(m.check(0, 16, 11, 11), Verdict::InPlace);
        m.sent([((SPAN + 5) as u64, 4)].into_iter(), 12);
        assert_eq!(m.check(SPAN, SPAN + 16, 11, 12), Verdict::CopyPending);
        assert_eq!(m.check(SPAN, SPAN + 16, 12, 12), Verdict::InPlace);
        // A range over two stripes is held by either.
        assert_eq!(m.check(SPAN - 4, SPAN + 4, 11, 12), Verdict::CopyPending);
    }

    #[test]
    fn the_first_fill_holds_every_stripe_until_it_has_run() {
        let m = Marks::new(3 * SPAN + 1, PENDING);
        assert_eq!(m.check(0, 1, 50, 50), Verdict::CopyPending);
        assert_eq!(m.check(3 * SPAN, 3 * SPAN + 1, 50, 50), Verdict::CopyPending);
        m.sent([(0, (3 * SPAN + 1) as u64)].into_iter(), 51);
        assert_eq!(m.check(0, 3 * SPAN + 1, 50, 51), Verdict::CopyPending);
        assert_eq!(m.check(0, 3 * SPAN + 1, 51, 51), Verdict::InPlace);
        // Past the heap: not in place.
        assert_eq!(m.check(4 * SPAN, 4 * SPAN + 1, 51, 51), Verdict::CopyPending);
    }

    #[test]
    fn a_write_in_place_holds_its_stripe_while_its_first_viewer_runs() {
        let m = Marks::new(2 * SPAN, PENDING);
        m.sent([(0, 2 * SPAN as u64)].into_iter(), 1);
        // Written with submissions cut up to 7: 8 sees it first.
        m.wrote(10, 20, 7);
        // 8 not cut (its call waits in submit-ahead's line): still in place.
        assert_eq!(m.check(0, 30, 7, 7), Verdict::InPlace);
        // 8 cut and running: queued.
        assert_eq!(m.check(0, 30, 7, 8), Verdict::InFlight);
        // Even the other stripe could be read by a later list.
        assert_eq!(m.check(SPAN, SPAN + 30, 7, 8), Verdict::InFlight);
        // 8 finished.
        assert_eq!(m.check(0, 30, 8, 8), Verdict::InPlace);
        // A copy queued meanwhile wins over the in-flight reason.
        m.wrote(10, 20, 9);
        m.queued(0, 4);
        assert_eq!(m.check(0, 30, 9, 10), Verdict::CopyPending);
    }

    #[test]
    fn the_first_viewer_is_the_queued_copys_submission_under_submit_ahead() {
        let m = Marks::new(SPAN, PENDING);
        let mut x = 0x2545_F491_4F6C_DD1Du64;
        let (mut cut, mut calls) = (0u64, 0u64);
        let mut line: std::collections::VecDeque<u64> = std::collections::VecDeque::new();
        let mut waiting: Vec<(u64, Option<u64>)> = Vec::new();
        let mut seen_by_waiting_call = 0;
        for _ in 0..20_000 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            match x % 7 {
                0 | 1 => {
                    calls += 1;
                    line.push_back(calls);
                }
                2..=4 if !line.is_empty() || x.is_multiple_of(5) => {
                    let call = line.pop_front();
                    cut += 1;
                    for (marked, oldest) in waiting.drain(..) {
                        assert_eq!(marked, cut, "the queued copy would go with cut {cut}");
                        if oldest.is_some() {
                            assert_eq!(call, oldest, "a call made before the write gets its bytes");
                            seen_by_waiting_call += 1;
                        }
                    }
                }
                _ => {
                    m.wrote(0, 8, cut);
                    waiting.push((m.direct[0].load(std::sync::atomic::Ordering::Relaxed), line.front().copied()));
                }
            }
        }
        assert!(seen_by_waiting_call > 0);
    }

    #[test]
    fn no_upload_heaps_falls_back_to_the_copy_queue() {
        assert!(!mapped_heap_allowed(false));
        assert!(mapped_heap_allowed(true));
    }

    #[test]
    fn post_cut_window_and_epoch_wait() {
        use std::sync::atomic::Ordering::Relaxed;
        // P0: CUT past EXECUTED reads as post-cut until the execute fires.
        // (Kept in one test so no other test can interleave on the globals.)
        let cut = super::CUT.load(Relaxed).max(super::EXECUTED.load(Relaxed)) + 1;
        super::cut_locked(cut);
        assert!(super::post_cut(), "a cut without an execute must read as post-cut");
        super::executed(cut);
        assert!(!super::post_cut(), "the execute must close the window");
        // P2: the shared epoch carries an in-flight write past a cut: the
        // cut's waited epoch is the entered one, and its wait blocks until
        // the bytes land. (This is the exact pattern `objdirect::written`
        // and `heapfeed::cut` use.)
        let epoch = super::writing(1);
        let waited = super::cut_locked(super::CUT.load(Relaxed) + 1);
        assert_eq!(waited, epoch);
        std::thread::scope(|s| {
            let waiter = s.spawn(|| super::wait_written(waited));
            std::thread::sleep(std::time::Duration::from_millis(20));
            assert!(!waiter.is_finished(), "the cut must wait for the entered write's bytes");
            super::written(epoch, 1);
            waiter.join().unwrap();
        });
        // Leave no trace: close the second cut's window again.
        super::executed(super::CUT.load(Relaxed));
        assert!(!super::post_cut());
    }
}
