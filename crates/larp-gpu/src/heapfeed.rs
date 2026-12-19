//! The title's graphics heap as one buffer in the card's memory, fed from
//! title memory at the moments the title states a range of it written.
//!
//! Title memory stays what the title reads and writes. The heap's title
//! buffer (the title's resource over its transient pool, frame heaps and
//! pools) gets one buffer in the card's memory, which shaders bind and
//! which is the layer's only copy of it (`crate::shadow`, the fed heap).
//! Its whole range goes up once when it is made ([`fill`]). After that the
//! title-side hooks call [`written`] with each range the title announces:
//! the bytes are taken from title memory into upload memory at once, on the
//! caller's thread, and a copy of them into the card buffer is queued.
//! Ahead of every host submission the copies queued so far go to the copy
//! queue (`crate::host`, `Host::copy_send`), and the submission's queue
//! waits for them (`Host::behind_copies`). Nothing comes back from the card
//! and nothing is compared: the card's own writes live in the card buffer
//! alone, and the ranges the card alone writes (the title's frame heaps 4
//! and 5, [`cards_own`]) are never a copy's destination.
//!
//! The feed knows nothing of the title's structures: the hooks turn the
//! title's calls into byte ranges.
//!
//! The feed's lock protects what the feed holds; upload memory is made with
//! no lock held, since every submission takes the lock, and the range it
//! was made for is worked out again under the lock before it is cut
//! (`Feed`).
//!
//! Diagnostics builds, `LARP_HEAP_CHECK=1`: the feed keeps a model in
//! the PC's memory of every byte it queued, the first fill's included, and
//! at each flip ([`flipped`]) compares title memory with it over the heap's
//! range but the transient pool ([`transient_pool`]), whose pages of
//! contexts still recording differ rightly. A difference is a CPU write no
//! announcement carried; one in the card's own ranges is a CPU write where
//! the design has the CPU write nothing. And at each list's submission
//! ([`Reads`]) it compares title memory with the model over the ranges of
//! the heap the list's binds read, the transient pool's included: a
//! difference there is bytes a list is sent to read that had not gone up
//! as they are, announced after the list or written after their
//! announcement.
//!
//! Such a difference is one of three things, which the submission alone
//! cannot tell apart: bytes the title wrote for the list's frame and
//! announced only after the submission (the card is stale for the list);
//! bytes inside a wide view that no shader of the list reads; bytes the
//! title already wrote for a later frame, or a list submitted late (a part
//! a queue held behind a wait). So each differing range is said with the
//! list's host queue, whether it is a released part, how many frame-heap
//! flips lie between the recording of its binds and its submission, the
//! program whose bind asked and the runs of differing bytes in it (where in
//! a view they lie); and it is followed ([`Follow`]) to the announcements
//! that cover its runs afterwards: which announcement, before the list's
//! flight landed or by which flip, and whether it carried the bytes the
//! list was sent beside, or never within [`FOLLOW_FLIPS`] flips.

use std::collections::BinaryHeap;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use crate::host::{CopyClass, CopyUp};
use crate::shadow::Shadow;
use crate::staging::{Made, Piece, Staging, Want};

/// Opportunistic writes in place on devices with mapped upload heaps.
mod direct;

/// `LARP_HEAP_DIRECT`: whether the fed heap is asked for in card memory the
/// CPU maps ([`direct`]).
pub(crate) fn direct_wanted() -> bool {
    direct::wanted()
}

/// Mapping active, ranges and bytes written, and whole sharded batches
/// sent without an upload. Four relaxed counter reads at session end.
pub fn direct_totals() -> [u64; 4] {
    direct::totals()
}

pub(crate) fn record_direct_route(direct_requested: bool, gpu_upload_supported: bool, mapped_ok: bool) {
    direct::record_route(direct_requested, gpu_upload_supported, mapped_ok);
}

pub(crate) fn direct_route_stats() -> [u64; 4] {
    direct::route_stats()
}

static DIRTY_DEFERRED: AtomicU64 = AtomicU64::new(0);

pub(crate) fn dirty_deferred_ranges() -> u64 {
    DIRTY_DEFERRED.load(Ordering::Relaxed)
}

/// Whether the fed heap may be made in card memory the CPU maps
/// ([`direct::mapped_heap_allowed`]).
pub(crate) fn mapped_heap_allowed(upload_heaps: bool) -> bool {
    direct::mapped_heap_allowed(upload_heaps)
}

/// `Host::submit`, under the submission lock, right after its last take of
/// the queued copies ([`send`]) and of the buffer objects' uploads
/// (`crate::shadow::owned_sends`): host submission `number` is cut, and a
/// write in place decided from here on is first seen by the next one; waits
/// for the bytes of those decided before ([`direct`]).
/// Nothing with `LARP_HEAP_DIRECT` and `LARP_OBJECT_DIRECT` off (two loads).
pub(crate) fn cut(number: u64) {
    let heap = direct::in_use();
    let obj = crate::bufobj::direct_wanted();
    if !heap && !obj {
        return;
    }
    // Single-lock producer decisions meet the cut under FEED. Sharded
    // direct writes occur on this very submitter before the cut.
    let epoch = if heap && !use_shards() {
        let _feed = feed();
        direct::cut_locked(number)
    } else {
        direct::cut_locked(number)
    };
    // P2: a second epoch bump serialized against object-direct closes (under
    // `OWNED_SENDS`), so the waits below cannot miss one in flight.
    let obj_epoch = if obj { Some(crate::shadow::cut_objdirect_epoch()) } else { None };
    direct::wait_written(epoch);
    if let Some(obj_epoch) = obj_epoch {
        direct::wait_written(obj_epoch);
    }
}

/// Submission `number`'s lists were handed to the card (`Host::submit`,
/// right after `send_groups` / `send_lists`, on every path past [`cut`]
/// via a guard): closes the post-cut window ([`direct`]).
pub(crate) fn executed(number: u64) {
    direct::executed(number);
}

/// Whether a cut submission has not been handed to the card yet: writes in
/// place must fall back to their queued copies meanwhile ([`direct`]).
pub(crate) fn post_cut() -> bool {
    direct::post_cut()
}

/// The cut's second epoch bump for object-direct closes
/// (`crate::shadow`, which holds `OWNED_SENDS` across it).
pub(crate) fn bump_direct_epoch() -> u64 {
    direct::bump_epoch_locked()
}

/// An object-direct close enters the shared write epoch: `n` writes decided
/// (call with `OWNED_SENDS` held, before dropping it).
pub(crate) fn direct_write_enter(n: usize) -> u64 {
    direct::writing(n)
}

/// The `n` writes of `epoch` entered by [`direct_write_enter`] have landed.
pub(crate) fn direct_write_done(epoch: u64, n: usize) {
    direct::written(epoch, n)
}

/// The newest host submission past its cut ([`cut`]): a write in place now
/// is first seen by the next one.
pub(crate) fn direct_cut() -> u64 {
    direct::cut_now()
}

/// The rule of a write in place ([`direct`]), for the buffer objects'
/// (`crate::shadow`, `LARP_OBJECT_DIRECT`): marks `copy` and `direct`
/// against the submissions finished and cut.
pub(crate) fn direct_may_write(copy: u64, direct: u64, finished: u64, cut: u64) -> bool {
    direct::may_write(copy, direct, finished, cut)
}

/// What the title's announcement was (for the counts only).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    /// A cache write-back of cached heap memory.
    WriteBack,
    /// The frame heaps' flip: what was allocated after the write-back job.
    Flip,
    /// A transient page released.
    TransientRelease,
    /// A kept transient page at a kick, up to its cursor.
    TransientKick,
    /// A transient page its context retired and still holds, at the enqueue
    /// of lists that read it.
    TransientRetired,
    /// The material constants pool.
    Material,
    /// The record pool.
    RecordPool,
    /// The instance lists a view's finish job fills (frame heap 5).
    InstanceLists,
    /// A write of the layer's own into title memory ([`layer_wrote`]).
    Layer,
}

#[cfg(feature = "diagnostics")]
impl Event {
    /// The announcement in words, for the check's lines.
    fn words(self) -> &'static str {
        match self {
            Event::WriteBack => "a cache write-back",
            Event::Flip => "the frame heaps' flip",
            Event::TransientRelease => "a transient release",
            Event::TransientKick => "a transient kick",
            Event::TransientRetired => "a retired transient page at an enqueue",
            Event::Material => "the material constants",
            Event::RecordPool => "the record pool",
            Event::InstanceLists => "a view's instance lists",
            Event::Layer => "a write of ours",
        }
    }
}

/// How many [`Event`]s there are.
const EVENTS: usize = 9;

/// Whether the title-side hooks are all in ([`hooked`]).
static HOOKED: AtomicBool = AtomicBool::new(false);

/// Whether the heap is not fed: said once, at the first ask for its title
/// buffer that finds it cannot be ([`feeding`], [`refused`]).
static NOT_FED: AtomicBool = AtomicBool::new(false);

/// The title-side hooks are all in: announcements will come. Without this
/// the heap is not fed.
pub fn hooked() {
    HOOKED.store(true, Ordering::Relaxed);
}

/// Whether the heap is fed here (or is to be, once its title buffer is
/// asked for): otherwise a hook has nothing to tell.
pub fn on() -> bool {
    HOOKED.load(Ordering::Relaxed) && !NOT_FED.load(Ordering::Acquire)
}

/// A title buffer `[start, start + len)` of the graphics heap is asked for
/// a copy (`crate::shadow`): whether the heap is fed. Says once why not.
pub(crate) fn feeding(start: u64, len: u64) -> bool {
    if NOT_FED.load(Ordering::Acquire) {
        return false;
    }
    if made() {
        return true;
    }
    if !HOOKED.load(Ordering::Relaxed) {
        refused(
            start,
            len,
            "the heap events' hooks, the title's statements that a range of the heap is written, are not all in \
             for this build (`apps/larp` `heap_events`)",
        );
        return false;
    }
    if !crate::titleviews::shown(start as usize, len as usize) {
        refused(start, len, "the runtime's views do not show all of its memory");
        return false;
    }
    true
}

/// The heap is not fed from now on, for `why`: each title buffer in it has
/// a host copy of its own, as other title memory (said once).
pub(crate) fn refused(start: u64, len: u64, why: &str) {
    if !NOT_FED.swap(true, Ordering::AcqRel) {
        tracing::warn!("the title's graphics heap {start:#x}+{len:#x} is not fed, its buffers have host copies of their own: {why}");
    }
}

/// Whether the card buffer is made ([`fill`]).
pub(crate) fn made() -> bool {
    RANGE[1].load(Ordering::Acquire) != 0
}

/// A title buffer `[start, start + len)` of the graphics heap that the fed
/// heap does not hold has a host copy of its own beside it (said once: the
/// heap has one title buffer over all of it, and that is what is fed).
pub(crate) fn beside(start: u64, len: u64) {
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| {
        tracing::warn!(
            "the title's graphics heap: a title buffer {start:#x}+{len:#x} outside the fed heap's range has a host copy of its own (said once)"
        )
    });
}

/// A named part of the heap's title memory, `[from, to)`, for the check's
/// report ([`regions`]).
#[derive(Clone, Copy, Debug)]
pub struct Region {
    pub name: &'static str,
    pub from: usize,
    pub to: usize,
}

/// A copy queued: `len` bytes from `offset` of upload buffer `buffer` (cut
/// from arena `arena`, `crate::staging::Piece`), to offset `at` of the card
/// buffer.
struct Queued {
    /// Its place among all copies queued, whichever shard queued it
    /// ([`SEQ`]): copies go to the card in this order.
    seq: u64,
    buffer: ID3D12Resource,
    offset: u64,
    arena: Option<usize>,
    /// Mapped address at the start of this piece, writable under the feed
    /// lock only while the copy is still queued.
    data: usize,
    at: u64,
    len: u64,
    /// Number of staging cuts this copy holds.
    pieces: u32,
    /// Mapped bytes available through the end of the last cut's padding.
    room: u64,
}

/// A later upload can update the last staged snapshot in place if it
/// starts inside it or directly after it and fits its arena reservation
/// (`Staging::cut` rounds arena pieces to 16 bytes). A gap would copy
/// unannounced bytes over the card's data.
fn staged_offset(at: u64, len: u64, room: u64, next: u64, bytes: u64) -> Option<u64> {
    let offset = next.checked_sub(at)?;
    (offset <= len && bytes <= room - offset).then_some(offset)
}

/// The card buffer and what it is of.
struct Heap {
    /// Title memory `[start, end)`: the heap's title buffer.
    start: usize,
    end: usize,
    /// Its copy, the fed heap (`Shadow::fed`), which holds the card buffer.
    #[allow(dead_code)]
    shadow: Arc<Shadow>,
}

/// Maximum announcement size buffered into cached RAM for coalescing before
/// upload staging (`heapfeed` small-write coalescer).
const SMALL_MAX: usize = 4096;
/// Default maximum byte gap between two small fed-heap writes that may be
/// bridged (from CPU title memory, only when outside `cards_own`) into a single
/// sequential staging write and `CopyBufferRegion`.
/// City-spin `LARP_CARD_TIMES` showed ~2,000–3,100 fed-heap copies/frame with
/// ~593 B average gap (`> 512 B`), stalling the graphics queue 0.73 ms behind
/// the copy queue; 2048 B + 1 MiB budget cuts copy-queue waits nearly in half.
const COALESCE_GAP: u64 = 2048;
/// Maximum cached-RAM scratch buffered before forcing a flush to upload staging.
const SCRATCH_CAP: usize = 4 << 20;
/// Maximum cached-RAM scratch buffered per shard between submissions before
/// falling back to the unlocked direct staging path for that piece.
const SHARD_SCRATCH_CAP: usize = 1 << 20;
/// Maximum length of a single coalesced upload span (caps both fallback assembly and
/// per-block upload staging allocation even under sparse 1-byte writes).
const MAX_SPAN_BYTES: u64 = 256 << 10;
/// Maximum total gap bytes bridged across one flush batch.
const MAX_BRIDGED_GAP_BYTES: u64 = 1024 << 10;

fn coalesce_gap() -> u64 {
    static GAP: OnceLock<u64> = OnceLock::new();
    *GAP.get_or_init(|| {
        std::env::var("LARP_HEAP_GAP")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .unwrap_or(COALESCE_GAP)
    })
}

fn coalesce_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        !std::env::var("LARP_HEAP_COALESCE")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
    })
}

/// Common interface for snapshotted small writes (`SmallWrite` in the single-lock
/// feed and `ShardedSmallWrite` in the 8-shard path) so both share the exact
/// same coalescing and block-assembly logic.
trait SmallEntry: Copy {
    fn at(&self) -> u64;
    fn len(&self) -> u32;
    fn order_key(&self) -> u64;
}

/// A snapshotted small fed-heap write buffered in `Feed::scratch`.
/// Every entry has `len > 0`, so `scratch_off` is strictly monotonically
/// increasing in chronological capture order across partial flush retries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SmallWrite {
    at: u64,
    scratch_off: u32,
    len: u32,
}

impl SmallEntry for SmallWrite {
    #[inline]
    fn at(&self) -> u64 {
        self.at
    }
    #[inline]
    fn len(&self) -> u32 {
        self.len
    }
    #[inline]
    fn order_key(&self) -> u64 {
        u64::from(self.scratch_off)
    }
}

/// A snapshotted small fed-heap write buffered in a shard's cached-RAM scratch
/// buffer, tagged with its global [`SEQ`] number and owning shard index so
/// cross-shard coalescing preserves exact chronological last-writer-wins order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ShardedSmallWrite {
    at: u64,
    seq: u64,
    scratch_off: usize,
    len: u16,
    shard: u8,
}

static SHARD_TAIL_JOINS: AtomicU64 = AtomicU64::new(0);
static SHARD_TAIL_BYTES: AtomicU64 = AtomicU64::new(0);

pub(crate) fn tail_join_totals() -> [u64; 2] {
    [SHARD_TAIL_JOINS.load(Ordering::Relaxed), SHARD_TAIL_BYTES.load(Ordering::Relaxed)]
}

fn tail_join_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::enabled_by_default("DAIRI_HEAP_TAIL_JOIN"))
}

/// Fold a contained or right-extending announcement into the preceding
/// cached snapshot only if we can claim its immediately following global
/// sequence number. A different shard or a staged upload between them
/// defeats the claim, preserving the cross-shard last-writer order.
fn join_shard_tail(
    scratch: &mut Vec<u8>,
    previous: &mut ShardedSmallWrite,
    sequence: &AtomicU64,
    at: u64,
    source: usize,
    len: usize,
) -> Option<usize> {
    let before = usize::from(previous.len);
    let offset = previous.scratch_off as usize;
    let relative = usize::try_from(at.checked_sub(previous.at)?).ok()?;
    if relative > before || offset + before != scratch.len() {
        return None;
    }
    let after = before.max(relative.checked_add(len)?);
    let grow = after - before;
    let end = scratch.len().checked_add(grow)?;
    // The conflict search looks back by SMALL_MAX; keep that invariant.
    if after > SMALL_MAX || end > SHARD_SCRATCH_CAP {
        return None;
    }
    let next = previous.seq.checked_add(1)?;
    sequence.compare_exchange(next, next.checked_add(1)?, Ordering::Relaxed, Ordering::Relaxed).ok()?;
    scratch.reserve(grow);
    // SAFETY: the old tail and its reserved extension exclusively belong to
    // this shard under its lock. take initializes any newly exposed bytes.
    unsafe {
        take(source, scratch.as_mut_ptr().add(offset + relative), len);
        scratch.set_len(end);
    }
    previous.len = after as u16;
    previous.seq = next;
    Some(len - grow)
}

impl SmallEntry for ShardedSmallWrite {
    #[inline]
    fn at(&self) -> u64 {
        self.at
    }
    #[inline]
    fn len(&self) -> u32 {
        u32::from(self.len)
    }
    #[inline]
    fn order_key(&self) -> u64 {
        self.seq
    }
}

/// A coalesced `[start, end)` upload span referencing a contiguous slice
/// `writes[first..first + count]` inside the sorted `writes` buffer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CoalescedBlock {
    start: u64,
    end: u64,
    first: usize,
    count: usize,
    snapshot_bytes: u64,
    has_overlap: bool,
}

/// Returns whether `[from, to)` intersects any sorted, disjoint range in `skip`.
fn intersects_sorted(from: usize, to: usize, skip: &[(usize, usize)]) -> bool {
    let idx = skip.partition_point(|&(_, end)| end <= from);
    idx < skip.len() && skip[idx].0 < to
}

/// Groups `writes` in-place into strictly disjoint coalesced `[start, end)`
/// blocks appended to `out`.
///
/// Strictly overlapping writes (`w.at < last.end`) always merge into the active
/// block so adjacent emitted blocks never overlap (preserving chronological
/// last-writer-wins across `copy_runs`). Touching writes merge while the span
/// stays within `max_span`. Gaps up to `max_gap` merge when `max_gap > 0`, the
/// title-memory gap `[heap_start + last.end, heap_start + w.at)` does not
/// intersect `cards_own`, the resulting span stays within `max_span`, and
/// cumulative bridged gap bytes stay within `max_total_gap` (reserving 25% of
/// `max_total_gap` for narrow `<= 64` B gaps so high-address pools are not
/// starved under large `max_gap`).
fn coalesce_spans_into<W: SmallEntry>(
    writes: &mut [W],
    heap_start: usize,
    cards_own: &[(usize, usize)],
    max_gap: u64,
    max_span: u64,
    max_total_gap: u64,
    out: &mut Vec<CoalescedBlock>,
) {
    out.clear();
    if writes.is_empty() {
        return;
    }
    writes.sort_unstable_by_key(|w| (w.at(), w.order_key()));
    let mut bridged_gap_total: u64 = 0;
    let large_gap_budget = (max_total_gap * 3) / 4;
    for (idx, &w) in writes.iter().enumerate() {
        let w_at = w.at();
        let w_end = w_at + u64::from(w.len());
        let merged = if let Some(last) = out.last_mut() {
            if w_at < last.end {
                if w_end > last.end {
                    last.end = w_end;
                }
                last.count += 1;
                last.has_overlap = true;
                true
            } else if w_at == last.end {
                if w_end - last.start <= max_span {
                    last.end = w_end;
                    last.count += 1;
                    true
                } else {
                    false
                }
            } else {
                let gap = w_at - last.end;
                let gap_cap = if gap <= 64 { max_total_gap } else { large_gap_budget };
                if max_gap > 0
                    && gap <= max_gap
                    && w_end - last.start <= max_span
                    && bridged_gap_total.saturating_add(gap) <= gap_cap
                {
                    let gap_from = heap_start.saturating_add(last.end as usize);
                    let gap_to = heap_start.saturating_add(w_at as usize);
                    if !intersects_sorted(gap_from, gap_to, cards_own) {
                        bridged_gap_total += gap;
                        last.end = w_end;
                        last.count += 1;
                        true
                    } else {
                        false
                    }
                } else {
                    false
                }
            }
        } else {
            false
        };
        if merged {
            out.last_mut().unwrap().snapshot_bytes += u64::from(w.len());
        } else {
            out.push(CoalescedBlock {
                start: w_at, end: w_end, first: idx, count: 1,
                snapshot_bytes: u64::from(w.len()), has_overlap: false,
            });
        }
    }
    // Split any oversized overlap chain into strictly disjoint `<= max_span`
    // windows so fallback assembly and upload staging stay bounded while preserving
    // chronological last-writer-wins semantics across the shared `group`.
    let cap = max_span.max(1);
    if out.iter().any(|b| b.end - b.start > cap) {
        let mut split = Vec::with_capacity(out.len());
        for b in out.drain(..) {
            if b.end - b.start <= cap {
                split.push(b);
            } else {
                let mut cur = b.start;
                while cur < b.end {
                    let next = cur.saturating_add(cap).min(b.end);
                    split.push(CoalescedBlock {
                        start: cur,
                        end: next,
                        first: b.first,
                        count: b.count,
                        snapshot_bytes: b.snapshot_bytes,
                        has_overlap: b.has_overlap,
                    });
                    cur = next;
                }
            }
        }
        *out = split;
    }
}

/// Assembles the exact bytes for coalesced block `[span_start, span_end)` into
/// `out`: scans `group` to fill uncovered gaps via `read_gap(heap_offset, dst)`
/// (only called for gaps verified outside `cards_own`, where title memory is
/// CPU-owned), then sorts `group` by chronological `order_key` and replays
/// all snapshotted writes clipped to `[span_start, span_end)` so later
/// overlapping writes win byte-for-byte.
fn assemble_block_with<'a, W: SmallEntry>(
    span_start: u64,
    span_end: u64,
    group: &mut [W],
    out: &mut Vec<u8>,
    bytes_of: impl Fn(&W) -> &'a [u8],
    mut read_gap: impl FnMut(u64, &mut [u8]),
) {
    let block_len = (span_end - span_start) as usize;
    out.resize(block_len, 0);
    if group.len() > 1 && !group.is_sorted_by_key(|w| w.at()) {
        group.sort_unstable_by_key(|w| w.at());
    }
    let mut cursor = span_start;
    for w in group.iter() {
        let w_at = w.at();
        let a = w_at.max(span_start);
        let b = (w_at + u64::from(w.len())).min(span_end);
        if a >= b {
            continue;
        }
        if a > cursor {
            let gap_len = (a - cursor) as usize;
            let dst_off = (cursor - span_start) as usize;
            read_gap(cursor, &mut out[dst_off..dst_off + gap_len]);
        }
        if b > cursor {
            cursor = b;
        }
    }
    if cursor < span_end {
        let gap_len = (span_end - cursor) as usize;
        let dst_off = (cursor - span_start) as usize;
        read_gap(cursor, &mut out[dst_off..dst_off + gap_len]);
    }
    if group.len() > 1 {
        group.sort_unstable_by_key(|w| w.order_key());
    }
    for w in group.iter() {
        let w_at = w.at();
        let a = w_at.max(span_start);
        let b = (w_at + u64::from(w.len())).min(span_end);
        if a >= b {
            continue;
        }
        let dst_off = (a - span_start) as usize;
        let trim = (a - w_at) as usize;
        let len = (b - a) as usize;
        let src = bytes_of(w);
        out[dst_off..dst_off + len].copy_from_slice(&src[trim..trim + len]);
    }
}

#[cfg(test)]
fn assemble_block(
    span_start: u64,
    span_end: u64,
    group: &mut [SmallWrite],
    scratch: &[u8],
    out: &mut Vec<u8>,
    read_gap: impl FnMut(u64, &mut [u8]),
) {
    assemble_block_with(
        span_start,
        span_end,
        group,
        out,
        |w| &scratch[w.scratch_off as usize..w.scratch_off as usize + w.len as usize],
        read_gap,
    );
}

/// Bounded metadata used to resolve overlapping snapshots before a mapped write.
/// Very dense overlap chains retain the bounded byte-buffer assembly path.
const OVERLAP_WRITE_LIMIT: usize = 2048;
// Short writes cost less to merge in cached memory. A write-combined copy
// benchmark favors resolving winners directly for larger snapshots.
const DIRECT_OVERLAP_MIN_AVG_BYTES: u64 = 1024;

struct OverlapScratch {
    active: BinaryHeap<(u64, usize)>,
    bytes: Vec<u8>,
}

impl OverlapScratch {
    const fn new() -> Self {
        Self { active: BinaryHeap::new(), bytes: Vec::new() }
    }
}

/// Visit each final run in address order. The highest capture sequence wins
/// among snapshots covering the current address. Expired snapshots below the
/// winner can stay queued until they reach the top.
fn winning_runs<W: SmallEntry>(
    span: Range<u64>,
    group: &[W],
    active: &mut BinaryHeap<(u64, usize)>,
    mut emit: impl FnMut(Range<u64>, Option<&W>),
) {
    debug_assert!(active.is_empty());
    debug_assert!(group.is_sorted_by_key(SmallEntry::at));
    let end = |w: &W| w.at() + u64::from(w.len());
    let mut cursor = span.start;
    let mut run_start = cursor;
    let mut run_winner: Option<usize> = None;
    let mut next = 0;
    while cursor < span.end {
        while let Some(w) = group.get(next).filter(|w| w.at() <= cursor) {
            if end(w) > cursor {
                active.push((w.order_key(), next));
            }
            next += 1;
        }
        while active.peek().is_some_and(|&(_, index)| end(&group[index]) <= cursor) {
            active.pop();
        }
        let winner = active.peek().map(|&(_, index)| index);
        if winner != run_winner {
            if run_start < cursor {
                emit(run_start..cursor, run_winner.map(|index| &group[index]));
            }
            run_start = cursor;
            run_winner = winner;
        }
        let next_write = group.get(next).map_or(span.end, SmallEntry::at);
        let winner_end = winner.map_or(span.end, |index| end(&group[index]));
        cursor = span.end.min(next_write).min(winner_end);
    }
    if run_start < span.end {
        emit(run_start..span.end, run_winner.map(|index| &group[index]));
    }
    active.clear();
}

/// The caller owns the mapped destination for the whole block. Snapshot runs
/// and CPU-owned gaps fill it left to right, without a second pass over the bytes.
unsafe fn write_overlapping_block<'a, W: SmallEntry>(
    block: &CoalescedBlock,
    group: &mut [W],
    scratch: &mut OverlapScratch,
    bytes_of: impl Fn(&W) -> &'a [u8],
    heap_start: usize,
    mapped: *mut u8,
) {
    let len = (block.end - block.start) as usize;
    if let [first, .., last] = group
        && first.at() == last.at()
        && last.at() == block.start
        && u64::from(last.len()) == block.end - block.start
    {
        // Equal starts are already sorted by capture order. The newest whole
        // snapshot makes every prior write in the block irrelevant.
        let src = &bytes_of(last)[..len];
        // SAFETY: the snapshot and the exclusively held mapping are disjoint.
        unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), mapped, len) };
        return;
    }
    // The winner sweep saves traffic on larger snapshots and sustains that
    // advantage for smaller writes when there are many overlapping captures.
    let min_avg = if group.len() < 64 { SMALL_MAX as u64 } else { DIRECT_OVERLAP_MIN_AVG_BYTES };
    if group.len() > OVERLAP_WRITE_LIMIT || block.snapshot_bytes < min_avg * group.len() as u64 {
        if scratch.bytes.capacity() < len {
            scratch.bytes.reserve_exact(len - scratch.bytes.len());
        }
        assemble_block_with(block.start, block.end, group, &mut scratch.bytes, bytes_of, |at, bytes| {
            take(heap_start + at as usize, bytes.as_mut_ptr(), bytes.len());
        });
        // SAFETY: the assembled block is exactly the length of the live upload range.
        unsafe { std::ptr::copy_nonoverlapping(scratch.bytes.as_ptr(), mapped, scratch.bytes.len()) };
        return;
    }
    winning_runs(block.start..block.end, group, &mut scratch.active, |range, winner| {
        let len = (range.end - range.start) as usize;
        // SAFETY: winning_runs yields disjoint subranges within the live upload range.
        let dst = unsafe { mapped.add((range.start - block.start) as usize) };
        if let Some(w) = winner {
            let at = (range.start - w.at()) as usize;
            let src = &bytes_of(w)[at..at + len];
            // SAFETY: the snapshot and mapped destination are disjoint.
            unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), dst, len) };
        } else {
            take(heap_start + range.start as usize, dst, len);
        }
    });
}

/// Compacts `scratch` in-place to retain only the bytes referenced by `pending`,
/// preserving chronological `scratch_off` ordering.
fn compact_pending_writes(pending: &mut [SmallWrite], scratch: &mut Vec<u8>) {
    if pending.is_empty() {
        scratch.clear();
        return;
    }
    pending.sort_unstable_by_key(|w| w.scratch_off);
    let mut new_off = 0usize;
    for w in pending.iter_mut() {
        let old_off = w.scratch_off as usize;
        let len = w.len as usize;
        if old_off != new_off {
            scratch.copy_within(old_off..old_off + len, new_off);
        }
        w.scratch_off = new_off as u32;
        new_off += len;
    }
    scratch.truncate(new_off);
}

/// Returns whether a direct write `[rel_from, rel_to)` intersects any buffered
/// small write or lies within `pad` bytes of one (which could be bridged during
/// coalescing). `[min_at, max_end)` is the bounding envelope of `pending`.
fn pending_conflicts(
    pending: &[SmallWrite],
    min_at: u64,
    max_end: u64,
    rel_from: u64,
    rel_to: u64,
    pad: u64,
) -> bool {
    let lo = rel_from.saturating_sub(pad);
    let hi = rel_to.saturating_add(pad);
    if lo >= max_end || hi <= min_at {
        return false;
    }
    pending.iter().any(|w| w.at < hi && w.at + u64::from(w.len) > lo)
}

/// Keeps the unflushed bytes, including the tail of a split overlap group.
fn retain_unflushed_writes(writes: &mut Vec<SmallWrite>, first: usize, start: u64) {
    writes.drain(..first);
    writes.retain_mut(|write| {
        if write.at + u64::from(write.len) <= start {
            return false;
        }
        if write.at < start {
            let trim = (start - write.at) as u32;
            write.at = start;
            write.scratch_off += trim;
            write.len -= trim;
        }
        true
    });
}

/// What the feed holds, under one lock: an announcement takes its bytes and
/// queues its copy under it, so the copies are queued in the order the
/// bytes were taken, whatever threads announce.
///
/// The lock protects what the feed holds; the host's calls that make memory
/// (upload memory, `crate::staging`) are made with no lock held, since every
/// submission takes this lock ([`send`]). Where a range needs upload memory
/// not yet made, the announcement lets the lock go, has it made, takes the
/// lock again and goes on from that range ([`written`], [`fill`]).
struct Feed {
    heap: Option<Heap>,
    /// `LARP_HEAP_DIRECT`: where the CPU maps the card buffer, when
    /// announcements are written in place ([`direct`]); 0 otherwise.
    direct: usize,
    queued: Vec<Queued>,
    pending_small: Vec<SmallWrite>,
    pending_min_at: u64,
    pending_max_end: u64,
    coalesced_blocks: Vec<CoalescedBlock>,
    scratch: Vec<u8>,
    overlap: OverlapScratch,
    staging: Staging,
    /// The ranges the card alone writes, `[from, to)`, sorted and apart
    /// ([`cards_own`]).
    cards_own: Vec<(usize, usize)>,
    /// The heap's named parts ([`regions`]), for the check's report.
    #[cfg(feature = "diagnostics")]
    regions: Vec<Region>,
    /// With the check ([`check_on`]): the heap's bytes as the feed queued
    /// them, from the heap's start.
    #[cfg(feature = "diagnostics")]
    model: Option<Vec<u8>>,
    /// With the check: the differing ranges of lists' reads being followed
    /// to the announcements that cover them.
    #[cfg(feature = "diagnostics")]
    follow: Follow,
}

static FEED: Mutex<Feed> = Mutex::new(Feed {
    heap: None,
    direct: 0,
    queued: Vec::new(),
    pending_small: Vec::new(),
    pending_min_at: u64::MAX,
    pending_max_end: 0,
    coalesced_blocks: Vec::new(),
    scratch: Vec::new(),
    overlap: OverlapScratch::new(),
    staging: Staging::new("upload memory of the fed graphics heap", uploads_made),
    cards_own: Vec::new(),
    #[cfg(feature = "diagnostics")]
    regions: Vec::new(),
    #[cfg(feature = "diagnostics")]
    model: None,
    #[cfg(feature = "diagnostics")]
    follow: Follow::new(),
});

/// The transient pool's title range `[from, to)` ([`transient_pool`]).
static TRANSIENT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The title's transient pool is `[range.0, range.1)` of title memory: the
/// check leaves it out ([`flipped`]).
pub fn transient_pool(range: (usize, usize)) {
    TRANSIENT[0].store(range.0 as u64, Ordering::Relaxed);
    TRANSIENT[1].store(range.1 as u64, Ordering::Relaxed);
}

/// `LARP_HEAP_CHECK=1` (diagnostics builds): the check of what went up
/// against title memory, at each flip and at each list's submission.
#[cfg(feature = "diagnostics")]
pub(crate) fn check_on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("LARP_HEAP_CHECK").is_some_and(|v| v == "1"))
}

fn feed() -> std::sync::MutexGuard<'static, Feed> {
    FEED.lock().unwrap_or_else(|e| e.into_inner())
}

/// Releases idle upload arenas of the feed, its shards, and the coalescer
/// strictly outside all locks, and trims coalescer scratch under pressure.
pub(crate) fn trim_uploads(finished: u64, now: u64) {
    let mut released = Vec::new();
    if let Ok(mut feed) = FEED.try_lock() {
        feed.staging.trim_into_released(finished, now, &mut released);
    }
    for shard in shards() {
        if let Ok(mut shard) = shard.try_lock() {
            shard.staging.trim_into_released(finished, now, &mut released);
        }
    }
    let pressed = crate::pressure::pressed() || crate::memory_critical();
    if let Ok(mut sc) = SUBMIT_COALESCE.try_lock() {
        sc.staging.trim_into_released(finished, now, &mut released);
        if pressed {
            sc.trim_scratch(true);
        }
    }
    let count = released.len();
    drop(released);
    if count != 0 {
        tracing::debug!(arenas = count, "fed graphics heap: released idle upload arenas");
    }
}

/// The heap's title range `[start, end)` once its card buffer is made (0, 0
/// before): asked with no lock. Set once, under the feed's lock.
static RANGE: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Whether copies are queued (asked at every submission).
static QUEUED: AtomicBool = AtomicBool::new(false);

/// Since the last frame line: per [`Event`], copies queued and their bytes;
/// then ranges refused (in the card's own memory) and their bytes; ranges
/// dropped before the card buffer was made and their bytes; reads of title
/// memory that faulted and went through the kernel; microseconds the
/// feed's lock was held by announcements.
static COUNTS: [AtomicU64; 2 * EVENTS + 6] = [const { AtomicU64::new(0) }; 2 * EVENTS + 6];
const REFUSED: usize = 2 * EVENTS;
const DROPPED: usize = 2 * EVENTS + 2;
const FAULTED: usize = 2 * EVENTS + 4;
const HELD_US: usize = 2 * EVENTS + 5;

fn count(at: usize, n: u64) {
    COUNTS[at].fetch_add(n, Ordering::Relaxed);
}

/// Upload buffers made for the feed since the start: arenas, buffers of
/// their own; and their bytes.
static MADE: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// [`Staging`]'s note of an upload buffer made.
fn uploads_made(arena: bool, bytes: u64) {
    let i = usize::from(!arena);
    MADE[i].fetch_add(1, Ordering::Relaxed);
    MADE[2 + i].fetch_add(bytes, Ordering::Relaxed);
}

/// Copies `len` bytes of title memory at `src` into `dst` (upload memory
/// of ours). The source lies in the heap's range, which the runtime's views
/// showed whole when the card buffer was made and which stays reserved for
/// the run, so it is read where it is; a fault all the same goes to the
/// kernel's read, and a range the kernel cannot read either is zeros.
fn take(src: usize, dst: *mut u8, len: usize) {
    if crate::safecopy::copy_known(src as *const u8, dst, len) {
        return;
    }
    count(FAULTED, 1);
    // SAFETY: `dst` is mapped upload memory of `len` bytes, written only
    // by this thread under the feed's lock.
    let into = unsafe {
        // The destination can be uninitialized vector capacity. Initialize
        // it before lending a typed slice to the kernel fallback.
        std::ptr::write_bytes(dst, 0, len);
        std::slice::from_raw_parts_mut(dst, len)
    };
    if !crate::host::read_title(src as *const u8, into) {
        into.fill(0);
    }
}

/// Append a fully initialized snapshot without a redundant zeroing pass.
fn append_snapshot(scratch: &mut Vec<u8>, source: usize, len: usize) -> usize {
    let offset = scratch.len();
    scratch.reserve(len);
    // SAFETY: the spare capacity covers len bytes. take initializes the full
    // reservation before it becomes part of the vector.
    unsafe {
        take(source, scratch.as_mut_ptr().add(offset), len);
        scratch.set_len(offset + len);
    }
    offset
}
/// Whether a consecutive queued copy `(arena, offset, at, len)` from the same
/// staging arena buffer can be coalesced into the previous entry `(prev_arena,
/// prev_offset, prev_at, prev_len, prev_pieces)` without introducing any gap.
#[inline]
fn can_coalesce_span(
    prev_arena: Option<usize>,
    prev_offset: u64,
    prev_at: u64,
    prev_len: u64,
    prev_pieces: u32,
    arena: Option<usize>,
    offset: u64,
    at: u64,
    len: u64,
) -> Option<u64> {
    if arena.is_some()
        && prev_arena == arena
        && prev_offset.checked_add(prev_len) == Some(offset)
        && prev_at.checked_add(prev_len) == Some(at)
        && prev_pieces < u32::MAX
    {
        prev_len.checked_add(len)
    } else {
        None
    }
}

impl Feed {
    fn reset_pending_bounds(&mut self) {
        self.pending_min_at = u64::MAX;
        self.pending_max_end = 0;
    }

    fn recompute_pending_bounds(&mut self) {
        self.reset_pending_bounds();
        for w in &self.pending_small {
            self.pending_min_at = self.pending_min_at.min(w.at);
            self.pending_max_end = self.pending_max_end.max(w.at + u64::from(w.len));
        }
    }

    /// Flushes `pending_small` into `self.queued` as coalesced sequential
    /// upload-staging writes. Returns `Err(want)` if upload staging needs a new
    /// buffer; remaining blocks stay in `pending_small` to resume on retry.
    fn flush_pending(&mut self, made: &mut Option<Made>) -> Result<(), Want> {
        if self.pending_small.is_empty() {
            return Ok(());
        }
        let Some(heap) = &self.heap else {
            self.pending_small.clear();
            self.reset_pending_bounds();
            self.scratch.clear();
            return Ok(());
        };
        let heap_start = heap.start;
        let check_active = {
            #[cfg(feature = "diagnostics")]
            {
                self.model.is_some()
            }
            #[cfg(not(feature = "diagnostics"))]
            {
                false
            }
        };
        // Keep gap bridging disabled while `cards_own` is empty (before the first
        // frame-heap flip registers GPU-written heaps 4 & 5) or when LARP_HEAP_CHECK=1
        // is active, so CPU-side gap reads can never overwrite GPU-owned ranges.
        let max_gap = if self.cards_own.is_empty() || check_active { 0 } else { coalesce_gap() };
        let mut writes = std::mem::take(&mut self.pending_small);
        let mut blocks = std::mem::take(&mut self.coalesced_blocks);
        coalesce_spans_into(
            &mut writes,
            heap_start,
            &self.cards_own,
            max_gap,
            MAX_SPAN_BYTES,
            MAX_BRIDGED_GAP_BYTES,
            &mut blocks,
        );
        for block in &blocks {
            let block_len = (block.end - block.start) as usize;
            let piece = match self.staging.cut_from(block_len as u64, made) {
                Ok(p) => p,
                Err(want) => {
                    // Keep remaining un-flushed writes in `pending_small` so
                    // retrying after `want.make()` emits them in exact order.
                    retain_unflushed_writes(&mut writes, block.first, block.start);
                    compact_pending_writes(&mut writes, &mut self.scratch);
                    self.pending_small = writes;
                    self.recompute_pending_bounds();
                    blocks.clear();
                    self.coalesced_blocks = blocks;
                    return Err(want);
                }
            };
            let data = piece.data;
            let group = &mut writes[block.first..block.first + block.count];
            if !block.has_overlap {
                // Non-overlapping writes are already sorted by `w.at`: stream
                // strictly sequentially into write-combined upload memory.
                let mut cursor = block.start;
                for w in group.iter() {
                    if w.at > cursor {
                        let gap_len = (w.at - cursor) as usize;
                        let dst_off = (cursor - block.start) as usize;
                        // SAFETY: `data` is mapped upload memory of `block_len` bytes,
                        // written sequentially left-to-right.
                        take(heap_start + cursor as usize, unsafe { data.add(dst_off) }, gap_len);
                    }
                    let dst_off = (w.at - block.start) as usize;
                    let len = w.len as usize;
                    // SAFETY: `data` is mapped upload memory of `block_len` bytes,
                    // written sequentially left-to-right.
                    unsafe {
                        std::ptr::copy_nonoverlapping(self.scratch.as_ptr().add(w.scratch_off as usize), data.add(dst_off), len);
                    }
                    cursor = w.at + u64::from(w.len);
                }
            } else {
                // SAFETY: the staging piece exclusively owns the whole block.
                unsafe {
                    write_overlapping_block(block, group, &mut self.overlap, |w| {
                        let at = w.scratch_off as usize;
                        &self.scratch[at..at + w.len as usize]
                    }, heap_start, data);
                }
            }
            self.push_queued(piece, block.start, block_len as u64);
        }
        writes.clear();
        if writes.capacity() > 65536 {
            writes.shrink_to(65536);
        }
        self.pending_small = writes;
        self.reset_pending_bounds();
        blocks.clear();
        if blocks.capacity() > 65536 {
            blocks.shrink_to(65536);
        }
        self.coalesced_blocks = blocks;
        self.scratch.clear();
        if self.scratch.capacity() > SCRATCH_CAP {
            self.scratch.shrink_to(SCRATCH_CAP / 2);
        }

        Ok(())
    }

    /// Appends a queued copy, coalescing with the previous entry when both
    /// come from the same staging arena and touch contiguously in both upload
    /// offset and card-buffer destination.
    fn push_queued(&mut self, piece: Piece, at: u64, len: u64) {
        let Piece { buffer, offset, data, arena } = piece;
        let room = if arena.is_some() { len.next_multiple_of(16) } else { len };
        let seq = next_seq();
        let merged = merge_if_next(&mut self.queued, seq, |q| q.seq, |prev| {
            if prev.buffer == buffer
                && let Some(merged_len) =
                    can_coalesce_span(prev.arena, prev.offset, prev.at, prev.len, prev.pieces, arena, offset, at, len)
            {
                prev.room = prev.len + room;
                prev.len = merged_len;
                prev.pieces += 1;
                true
            } else {
                false
            }
        });
        // Both new and merged copies can touch a fresh stripe.
        if self.direct != 0 {
            direct::queued(at as usize, (at + len) as usize);
        }
        if merged {
            return;
        }
        let was_empty = self.queued.is_empty();
        self.queued.push(Queued { seq, buffer, offset, arena, data: data as usize, at, len, pieces: 1, room });
        if was_empty {
            QUEUED.store(true, Ordering::Release);
        }
    }

    /// Title bytes `[from, to)` of the heap into upload memory, and their
    /// copy queued, in this one section of the feed's lock. `made`: upload
    /// memory made for this range's [`Want`] with the lock let go, taken
    /// first; what of it is not used stays there for the caller to drop
    /// with the lock let go. `Err`: the range needs upload memory not yet
    /// made, and nothing was taken or queued.
    fn queue(&mut self, start: usize, from: usize, to: usize, made: &mut Option<Made>) -> Result<(), Want> {
        let byte_len = to - from;
        debug_assert!(byte_len > 0);
        if coalesce_on() && byte_len <= SMALL_MAX {
            if self.scratch.len() + byte_len > SCRATCH_CAP {
                self.flush_pending(made)?;
            }
            let scratch_off = append_snapshot(&mut self.scratch, from, byte_len);
            #[cfg(feature = "diagnostics")]
            if let Some(model) = &mut self.model {
                model[from - start..to - start].copy_from_slice(&self.scratch[scratch_off..scratch_off + byte_len]);
            }
            let at = (from - start) as u64;
            self.pending_min_at = self.pending_min_at.min(at);
            self.pending_max_end = self.pending_max_end.max(at + byte_len as u64);
            self.pending_small.push(SmallWrite {
                at,
                scratch_off: scratch_off as u32,
                len: byte_len as u32,
            });
            if self.pending_small.len() == 1 {
                QUEUED.store(true, Ordering::Release);
            }
            return Ok(());
        }
        // Preserve strict chronological ordering only when the direct large
        // write overlaps or lies within a bridgeable gap of buffered writes.
        let rel_from = (from - start) as u64;
        let rel_to = (to - start) as u64;
        let pad = if self.cards_own.is_empty() { 0 } else { COALESCE_GAP };
        if !self.pending_small.is_empty()
            && pending_conflicts(
                &self.pending_small,
                self.pending_min_at,
                self.pending_max_end,
                rel_from,
                rel_to,
                pad,
            )
        {
            self.flush_pending(made)?;
        }
        let at = rel_from;
        let len = byte_len as u64;
        let extend = self.queued.last_mut().and_then(|last| {
            let offset = staged_offset(last.at, last.len, last.room, at, len)?;
            last.len = last.len.max(offset + len);
            Some((last.data + offset as usize) as *mut u8)
        });
        let data = if let Some(data) = extend {
            // An extension into the staging reservation's last 15 bytes
            // can cross a stripe boundary even though it needs no new cut.
            if self.direct != 0 {
                direct::queued(from - start, to - start);
            }
            data
        } else {
            let piece = self.staging.cut_from(len, made)?;
            let data = piece.data;
            self.push_queued(piece, at, len);
            data
        };
        // With the check: take into the model first, then upload memory.
        // A queued snapshot remains private until send takes the feed lock.
        #[cfg(feature = "diagnostics")]
        if let Some(model) = &mut self.model {
            let beside = &mut model[from - start..to - start];
            take(from, beside.as_mut_ptr(), to - from);
            // SAFETY: `data` is mapped upload memory of `to - from` bytes,
            // apart from the model.
            unsafe { std::ptr::copy_nonoverlapping(beside.as_ptr(), data, to - from) };
            return Ok(());
        }
        take(from, data, to - from);
        Ok(())
    }

    /// `LARP_HEAP_DIRECT`: title bytes `[from, to)` of the heap to be written
    /// in place into the card buffer, where [`direct::may`] allows it. The
    /// decision and the stripes' marks are made in this section of the
    /// feed's lock, so in order with the copies queued around it (never the
    /// shard path: announcements travel the feed's lock while in use); the bytes
    /// themselves are written by the caller once the lock is let go
    /// (`later`, counted in [`direct::writing`] so a cut waits for them).
    /// With the check they are written here, through the model. False: not
    /// taken (always, with the switch off); the caller queues the range.
    fn put_direct(
        &mut self,
        start: usize,
        from: usize,
        to: usize,
        made: &mut Option<Made>,
        later: &mut Vec<(usize, *mut u8, usize)>,
    ) -> Result<bool, Want> {
        // Sharded mode has a *single* map writer, the submitter. Even a
        // call that raced the publication of RANGE must not bypass it.
        if self.direct == 0 || use_shards() {
            return Ok(false);
        }
        // Buffered small writes hold older bytes: queue them first (marked
        // pending, so `may` below holds the stripe if they overlap).
        self.flush_pending(made)?;
        if !direct::may(from - start, to - start) {
            return Ok(false);
        }
        let dst = (self.direct + (from - start)) as *mut u8;
        direct::wrote(from - start, to - start);
        // With the check: take into the model first, then the card buffer
        // (write-combined: not read back).
        #[cfg(feature = "diagnostics")]
        if let Some(model) = &mut self.model {
            let beside = &mut model[from - start..to - start];
            take(from, beside.as_mut_ptr(), to - from);
            // SAFETY: `dst` maps `to - from` bytes of the card buffer (the
            // heap's range lies in it), apart from the model.
            unsafe { std::ptr::copy_nonoverlapping(beside.as_ptr(), dst, to - from) };
            direct::drain();
            return Ok(true);
        }
        later.push((from, dst, to - from));
        Ok(true)
    }
}

/// The order of every copy queued, across the feed and its shards.
static SEQ: AtomicU64 = AtomicU64::new(0);

fn next_seq() -> u64 {
    SEQ.fetch_add(1, Ordering::Relaxed)
}

/// Merges a copy numbered `seq` into `queue`'s last copy (`merge`, which
/// changes it only when it returns true) when `seq` directly follows that
/// copy's number: a merged copy keeps the earlier number, so it may merge only
/// when no copy anywhere was numbered between the two.
fn merge_if_next<T>(queue: &mut [T], seq: u64, seq_of: impl Fn(&T) -> u64, merge: impl FnOnce(&mut T) -> bool) -> bool {
    match queue.last_mut() {
        Some(prev) if seq_of(prev) + 1 == seq => merge(prev),
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Shards (larpcity/larp#3859). Each title thread announces through one shard
// of its own choosing (round robin at its first announcement): a lock, upload
// memory and a queue of its own, so title job threads announcing thousands of
// ranges a frame do not all contend on one global lock, and copies happen
// outside the shard lock.
// ---------------------------------------------------------------------------
const SHARDS_MADE: usize = 8;

struct Shard {
    staging: Staging,
    queued: Vec<Queued>,
    /// Small announcements (`<= SMALL_MAX`) snapshotted into cached RAM under
    /// this shard's uncontended lock, then coalesced across all shards at
    /// `send()` time into a handful of large sequential `CopyBufferRegion`s.
    pending_small: Vec<ShardedSmallWrite>,
    scratch: Vec<u8>,
    pending_min_at: u64,
    pending_max_end: u64,
    /// [`COUNTS`] of this shard's announcements, counted under its lock
    /// and folded into the frame line ([`line`]).
    counts: [u64; 2 * EVENTS + 6],
}

/// Submitter-side coalescer for sharded small writes (`written_sharded`).
/// Lives behind its own mutex so coalescing, gap bridging, and upload-staging
/// bursts run completely outside `FEED` and all 8 `Shard` locks.
struct SubmitCoalescer {
    staging: Staging,
    writes: Vec<ShardedSmallWrite>,
    overlap_writes: Vec<ShardedSmallWrite>,
    scratch_pool: Vec<Vec<u8>>,
    deferred_writes: Vec<ShardedSmallWrite>,
    deferred_scratch: Vec<u8>,
    blocks: Vec<CoalescedBlock>,
    overlap: OverlapScratch,
    skip_ranges: Vec<(usize, usize)>,
    conflict_spans: Vec<(u64, u64)>,
    conflict_seqs: Vec<u64>,
    cards_own_gen: u64,
    cards_own: Option<Arc<Vec<(usize, usize)>>>,
}

impl SubmitCoalescer {
    fn trim_scratch(&mut self, pressed: bool) {
        const CAP: usize = 4096;
        if pressed || self.writes.capacity() > 65536 {
            if pressed { self.writes = Vec::new(); } else { self.writes.shrink_to(65536); }
        }
        if pressed || self.overlap_writes.capacity() > CAP {
            self.overlap_writes = Vec::new();
        }
        if pressed || self.blocks.capacity() > CAP {
            self.blocks = Vec::new();
        }
        if pressed || self.skip_ranges.capacity() > CAP {
            self.skip_ranges = Vec::new();
        }
        if pressed || self.conflict_spans.capacity() > CAP {
            self.conflict_spans = Vec::new();
        }
        if pressed || self.conflict_seqs.capacity() > CAP {
            self.conflict_seqs = Vec::new();
        }
        for buf in self.scratch_pool.iter_mut() {
            if buf.is_empty() && (pressed || buf.capacity() > SHARD_SCRATCH_CAP) {
                if pressed {
                    *buf = Vec::new();
                } else {
                    buf.shrink_to(SHARD_SCRATCH_CAP / 2);
                }
            }
        }
        if pressed || self.overlap.active.capacity() > CAP || self.overlap.bytes.capacity() > SHARD_SCRATCH_CAP {
            self.overlap = OverlapScratch::new();
        }
        if self.deferred_writes.is_empty()
            && (pressed || self.deferred_writes.capacity() > CAP || self.deferred_scratch.capacity() > SHARD_SCRATCH_CAP)
        {
            self.deferred_writes = Vec::new();
            self.deferred_scratch = Vec::new();
        }
    }
}

/// On allocation failure some newer copies may already be committed to this
/// submission. Include them as masks in the same last-writer sweep used for
/// upload assembly. Keep only live snapshot bytes across repeated retries.
fn defer_unflushed_writes(
    unflushed: &[ShardedSmallWrite],
    issued: impl Iterator<Item = (u64, u64, u64)>,
    scratches: &[Vec<u8>],
    deferred_slot: u8,
    out_writes: &mut Vec<ShardedSmallWrite>,
    out_scratch: &mut Vec<u8>,
) {
    #[derive(Clone, Copy)]
    struct Candidate {
        at: u64,
        len: u32,
        seq: u64,
        source: Option<usize>,
    }
    impl SmallEntry for Candidate {
        fn at(&self) -> u64 { self.at }
        fn len(&self) -> u32 { self.len }
        fn order_key(&self) -> u64 { self.seq }
    }

    let mut candidates = Vec::with_capacity(unflushed.len());
    let mut lo = u64::MAX;
    let mut hi = 0;
    for (i, w) in unflushed.iter().enumerate() {
        lo = lo.min(w.at);
        hi = hi.max(w.at + u64::from(w.len));
        candidates.push(Candidate { at: w.at, len: w.len.into(), seq: w.seq, source: Some(i) });
    }
    for (seq, start, bytes) in issued {
        let mut at = start.max(lo);
        let end = start.saturating_add(bytes).min(hi);
        while at < end {
            let len = (end - at).min(u64::from(u32::MAX)) as u32;
            candidates.push(Candidate { at, len, seq, source: None });
            at += u64::from(len);
        }
    }
    candidates.sort_unstable_by_key(|c| c.at);
    winning_runs(lo..hi, &candidates, &mut BinaryHeap::new(), |run, winner| {
        let Some(i) = winner.and_then(|c| c.source) else { return };
        let w = unflushed[i];
        let off = w.scratch_off as usize + (run.start - w.at) as usize;
        let len = (run.end - run.start) as usize;
        let scratch_off = out_scratch.len();
        out_scratch.extend_from_slice(&scratches[usize::from(w.shard)][off..off + len]);
        out_writes.push(ShardedSmallWrite {
            at: run.start, seq: w.seq, scratch_off, len: len as u16, shard: deferred_slot,
        });
    });
}

static SUBMIT_COALESCE: Mutex<SubmitCoalescer> = Mutex::new(SubmitCoalescer {
    staging: Staging::new(crate::staging::COALESCED_HEAP_ARENA, uploads_made),
    writes: Vec::new(),
    overlap_writes: Vec::new(),
    scratch_pool: Vec::new(),
    deferred_writes: Vec::new(),
    deferred_scratch: Vec::new(),
    blocks: Vec::new(),
    overlap: OverlapScratch::new(),
    skip_ranges: Vec::new(),
    conflict_spans: Vec::new(),
    conflict_seqs: Vec::new(),
    cards_own_gen: 0,
    cards_own: None,
});

/// Merges `cards_own` with every large `queued` write's title-address span (and
/// any `extra` small-write spans) into sorted, disjoint non-bridgeable barrier
/// ranges in `out`. Passing `out` to `coalesce_spans_into` guarantees no bridged
/// gap can ever overwrite `cards_own` OR an adjacent large/overlapping write,
/// allowing full `COALESCE_GAP` coalescing even when large writes sit right next
/// to small writes.
fn build_skip_ranges(
    cards_own: &[(usize, usize)],
    heap_start: usize,
    queued: &[Queued],
    extra: &[ShardedSmallWrite],
    out: &mut Vec<(usize, usize)>,
) {
    out.clear();
    out.extend_from_slice(cards_own);
    for q in queued {
        let a = heap_start.saturating_add(q.at as usize);
        let b = a.saturating_add(q.len as usize);
        if a < b {
            out.push((a, b));
        }
    }
    for w in extra {
        let a = heap_start.saturating_add(w.at as usize);
        let b = a.saturating_add(usize::from(w.len));
        if a < b {
            out.push((a, b));
        }
    }
    if out.len() <= 1 {
        return;
    }
    out.sort_unstable();
    let mut write = 0usize;
    for read in 1..out.len() {
        let (a, b) = out[read];
        if a <= out[write].1 {
            out[write].1 = out[write].1.max(b);
        } else {
            write += 1;
            out[write] = (a, b);
        }
    }
    out.truncate(write + 1);
}

/// Merges sorted/unsorted `[lo, hi)` spans in place into sorted disjoint intervals.
fn merge_u64_spans(spans: &mut Vec<(u64, u64)>) {
    if spans.len() <= 1 {
        return;
    }
    spans.sort_unstable();
    let mut write = 0usize;
    for read in 1..spans.len() {
        let (a, b) = spans[read];
        if a <= spans[write].1 {
            spans[write].1 = spans[write].1.max(b);
        } else {
            write += 1;
            spans[write] = (a, b);
        }
    }
    spans.truncate(write + 1);
}

#[inline]
fn intersects_u64_spans(lo: u64, hi: u64, sorted: &[(u64, u64)]) -> bool {
    let idx = sorted.partition_point(|&(_, end)| end <= lo);
    idx < sorted.len() && sorted[idx].0 < hi
}

/// Partitions `writes` in-place into:
/// - `writes` (clean): small writes strictly disjoint from every large write in
///   `queued` AND from every write moved to `overlap_out`. These commute with
///   everything and coalesce in one pass with full `COALESCE_GAP` (using
///   `build_skip_ranges` to avoid bridging across `queued` or `overlap_out`).
/// - `overlap_out`: the rare small writes that literally overlap a large write
///   in `queued` (or another write in `overlap_out`), with the conflicting large
///   writes' sorted `seq` boundaries written to `conflict_seqs`.
fn partition_overlapping_small_writes(
    queued: &[Queued],
    writes: &mut Vec<ShardedSmallWrite>,
    small_min: u64,
    small_max: u64,
    overlap_out: &mut Vec<ShardedSmallWrite>,
    conflict_spans: &mut Vec<(u64, u64)>,
    conflict_seqs: &mut Vec<u64>,
) {
    overlap_out.clear();
    conflict_spans.clear();
    conflict_seqs.clear();
    if queued.is_empty() || writes.is_empty() {
        return;
    }
    // Collect only large writes whose span enters `[small_min, small_max)`.
    for q in queued {
        let lo = q.at;
        let hi = q.at.saturating_add(q.len);
        if lo < small_max && hi > small_min {
            conflict_spans.push((lo, hi));
        }
    }
    if conflict_spans.is_empty() {
        return;
    }
    merge_u64_spans(conflict_spans);
    // O(W log Q) binary-search probe instead of O(Q * W) linear scan.
    let mut any_hit = false;
    for w in writes.iter() {
        if intersects_u64_spans(w.at, w.at + u64::from(w.len), conflict_spans) {
            any_hit = true;
            break;
        }
    }
    if !any_hit {
        conflict_spans.clear();
        return;
    }
    // Now extract exact conflicting large-write spans + seq boundaries.
    conflict_spans.clear();
    // Sort `writes` once by `at` so each large write checks overlap in O(log W).
    writes.sort_unstable_by_key(|w| w.at);
    for q in queued {
        let lo = q.at;
        let hi = q.at.saturating_add(q.len);
        if lo >= small_max || hi <= small_min {
            continue;
        }
        // Any small write intersecting `[lo, hi)` must have `w.at < hi` and `w.end > lo`.
        // Since `w.len <= SMALL_MAX`, start searching from `lo.saturating_sub(SMALL_MAX as u64)`.
        let start = writes.partition_point(|w| w.at < lo.saturating_sub(SMALL_MAX as u64));
        let mut hit = false;
        for w in &writes[start..] {
            if w.at >= hi {
                break;
            }
            if w.at + u64::from(w.len) > lo {
                hit = true;
                break;
            }
        }
        if hit {
            conflict_seqs.push(q.seq);
            conflict_spans.push((lo, hi));
        }
    }
    if conflict_seqs.is_empty() {
        conflict_spans.clear();
        return;
    }
    conflict_seqs.sort_unstable();
    conflict_seqs.dedup();
    merge_u64_spans(conflict_spans);
    partition_components(writes, conflict_spans, overlap_out);
    conflict_spans.clear();
}

/// Sorted writes form contiguous overlap components. Classify each whole
/// component once, keeping the binary-search input immutable and disjoint.
fn partition_components(
    writes: &mut Vec<ShardedSmallWrite>,
    conflicts: &[(u64, u64)],
    overlap: &mut Vec<ShardedSmallWrite>,
) {
    let mut clean = 0;
    let mut first = 0;
    while first < writes.len() {
        let start = writes[first].at;
        let mut end = start + u64::from(writes[first].len);
        let mut next = first + 1;
        while next < writes.len() && writes[next].at < end {
            end = end.max(writes[next].at + u64::from(writes[next].len));
            next += 1;
        }
        if intersects_u64_spans(start, end, conflicts) {
            overlap.extend_from_slice(&writes[first..next]);
        } else {
            if clean != first {
                writes.copy_within(first..next, clean);
            }
            clean += next - first;
        }
        first = next;
    }
    writes.truncate(clean);
}

/// Coalesces a batch of `ShardedSmallWrite`s (all lying within one conflict-free
/// epoch) into sequential upload-staging cuts appended to `queued`.
#[allow(clippy::too_many_arguments)]
fn flush_sharded_batch(
    writes: &mut [ShardedSmallWrite],
    scratches: &[Vec<u8>],
    heap_start: usize,
    cards_own: &[(usize, usize)],
    max_gap: u64,
    number: u64,
    staging: &mut Staging,
    mapped: Option<(usize, usize, direct::BatchCopies<'_>)>,
    blocks: &mut Vec<CoalescedBlock>,
    overlap: &mut OverlapScratch,
    queued: &mut Vec<Queued>,
    made: &mut Option<Made>,
) -> Option<usize> {
    if writes.is_empty() {
        return None;
    }
    coalesce_spans_into(writes, heap_start, cards_own, max_gap, MAX_SPAN_BYTES, MAX_BRIDGED_GAP_BYTES, blocks);
    let mut mapped_bytes = 0;
    let mut mapped_ranges = 0;
    let mut unflushed_first = None;
    'blocks: for block in blocks.iter() {
        let block_len = (block.end - block.start) as usize;
        let direct = mapped.filter(|&(_, _, copies)| copies.clear(block.start as usize, block.end as usize));
        let piece = if let Some((_, len, _)) = direct {
            // The same coalescer supplies both destinations. No unbounded
            // span or out-of-heap pointer can reach the copy below.
            assert!(block.start < block.end && block.end <= len as u64);
            direct::mark_batch_written(block.start as usize, block.end as usize);
            mapped_bytes += block_len as u64;
            mapped_ranges += block.count;
            None
        } else {
            if mapped.is_some() {
                direct::note_stripe_reject();
            }
            Some(loop {
                match staging.cut_from(block_len as u64, made) {
                    Ok(p) => break p,
                    Err(want) => {
                        drop(made.take());
                        match want.make() {
                            Some(m) => *made = Some(m),
                            None => {
                                no_upload_memory();
                                unflushed_first = Some(block.first);
                                break 'blocks;
                            }
                        }
                    }
                }
            })
        };
        // A live feed owns the mapping for the entire submission. The
        // submission lock excludes all other map writers in sharded mode.
        let data = match &piece {
            Some(p) => p.data,
            None => (direct.expect("mapped block").0 + block.start as usize) as *mut u8,
        };
        let group = &mut writes[block.first..block.first + block.count];
        if !block.has_overlap {
            let mut cursor = block.start;
            for w in group.iter() {
                if w.at > cursor {
                    let gap_len = (w.at - cursor) as usize;
                    let dst_off = (cursor - block.start) as usize;
                    // SAFETY: `data` is mapped upload memory of `block_len` bytes,
                    // written sequentially left-to-right.
                    take(heap_start + cursor as usize, unsafe { data.add(dst_off) }, gap_len);
                }
                let dst_off = (w.at - block.start) as usize;
                let len = usize::from(w.len);
                let src = &scratches[usize::from(w.shard)];
                // SAFETY: `data` is mapped upload memory of `block_len` bytes,
                // written sequentially left-to-right.
                unsafe {
                    std::ptr::copy_nonoverlapping(src.as_ptr().add(w.scratch_off as usize), data.add(dst_off), len);
                }
                cursor = w.at + u64::from(w.len);
            }
        } else {
            // SAFETY: the staging piece or checked direct range owns this block.
            unsafe {
                write_overlapping_block(block, group, overlap, |w| {
                    let src = &scratches[usize::from(w.shard)];
                    let at = w.scratch_off as usize;
                    &src[at..at + usize::from(w.len)]
                }, heap_start, data);
            }
        }
        let Some(Piece { buffer, offset, arena, .. }) = piece else { continue };
        if mapped.is_some() {
            direct::staged(block.count, block_len as u64, true);
        }
        let block_seq = group.iter().map(|w| w.seq).max().unwrap_or(0);
        staging.taken(arena, number);
        let len_u64 = block_len as u64;
        let room = if arena.is_some() { len_u64.next_multiple_of(16) } else { len_u64 };
        queued.push(Queued {
            seq: block_seq,
            buffer,
            offset,
            arena,
            data: data as usize,
            at: block.start,
            len: len_u64,
            pieces: 1,
            room,
        });
    }
    if mapped_ranges != 0 {
        direct::batch_written(mapped_ranges, mapped_bytes);
    }
    blocks.clear();
    unflushed_first
}

/// Writers of a shard still taking bytes, by the parity of their generation.
#[repr(align(128))]
struct ShardWriting([std::sync::atomic::AtomicUsize; 2]);

static SHARD_WRITING: [ShardWriting; MAX_SHARDS] =
    [const { ShardWriting([const { std::sync::atomic::AtomicUsize::new(0) }; 2]) }; MAX_SHARDS];
const MAX_SHARDS: usize = 32;

/// Whether [`CARDS_OWN`] holds any range: when not, an announcement skips it.
static CARDS_OWN_ANY: AtomicBool = AtomicBool::new(false);

fn shards() -> &'static [Mutex<Shard>] {
    static SHARDS: OnceLock<Box<[Mutex<Shard>]>> = OnceLock::new();
    SHARDS.get_or_init(|| {
        let n = SHARDS_MADE.min(MAX_SHARDS);
        tracing::info!(shards = n, "the fed graphics heap: announcements through shards of their own");
        (0..n)
            .map(|_| {
                Mutex::new(Shard {
                    staging: Staging::new("upload memory of the fed graphics heap", uploads_made),
                    queued: Vec::new(),
                    pending_small: Vec::new(),
                    scratch: Vec::new(),
                    pending_min_at: u64::MAX,
                    pending_max_end: 0,
                    counts: [0; 2 * EVENTS + 6],
                })
            })
            .collect()
    })
}

/// This thread's shard, and its index.
fn my_shard(shards: &'static [Mutex<Shard>]) -> (usize, &'static Mutex<Shard>) {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    thread_local! {
        static MINE: std::cell::Cell<usize> = const { std::cell::Cell::new(usize::MAX) };
    }
    let i = MINE.with(|m| {
        if m.get() == usize::MAX {
            m.set(NEXT.fetch_add(1, Ordering::Relaxed));
        }
        m.get()
    });
    let i = i % shards.len();
    (i, &shards[i])
}

/// The card's own ranges as last told ([`cards_own`]), read without the feed's lock.
static CARDS_OWN: std::sync::RwLock<Option<Arc<Vec<(usize, usize)>>>> = std::sync::RwLock::new(None);

/// Moved each time [`CARDS_OWN`] changes (after it is written).
static CARDS_OWN_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// `f` given [`CARDS_OWN`] as this thread last took it, refreshed when
/// [`CARDS_OWN_GEN`] has moved.
fn cards_own_mine<R>(f: impl FnOnce(Option<&[(usize, usize)]>) -> R) -> R {
    thread_local! {
        static MINE: std::cell::RefCell<(u64, Option<Arc<Vec<(usize, usize)>>>)> = const { std::cell::RefCell::new((0, None)) };
    }
    let generation = CARDS_OWN_GEN.load(Ordering::Acquire);
    MINE.with(|m| {
        let mut m = m.borrow_mut();
        if m.0 != generation {
            m.1 = CARDS_OWN.read().unwrap_or_else(|e| e.into_inner()).clone();
            m.0 = generation;
        }
        f(m.1.as_deref().map(Vec::as_slice))
    })
}

/// The mode is immutable after startup. In sharded mode producers never
/// write to the map, even if they started an announcement before fill.
fn use_shards() -> bool {
    #[cfg(feature = "diagnostics")]
    if check_on() {
        return false;
    }
    outside_lock() && !shards().is_empty()
}

/// [`written`] through this thread's shard, the heap made: false when the
/// shards are off (the caller goes the feed's way).
fn written_sharded(address: usize, end: usize, event: Event) -> bool {
    if !use_shards() {
        return false;
    }
    let shards = shards();
    let (start, stop) = (RANGE[0].load(Ordering::Acquire) as usize, RANGE[1].load(Ordering::Acquire) as usize);
    if stop == 0 {
        return false;
    }
    let (from, to) = (address.max(start), end.min(stop));
    if from >= to {
        return true;
    }
    // The usual case, no card's own range met: one piece, nothing allocated.
    let split = if CARDS_OWN_ANY.load(Ordering::Acquire) {
        cards_own_mine(|own| {
            let own = own?;
            let i = own.partition_point(|&(_, b)| b <= from);
            own.get(i).is_some_and(|&(a, _)| a < to).then(|| outside(from, to, own).into_iter().collect::<Vec<_>>())
        })
    } else {
        None
    };
    let single = [(from, to)];
    let pieces: &[(usize, usize)] = split.as_deref().unwrap_or(&single);
    let kept: usize = pieces.iter().map(|&(a, b)| b - a).sum();
    if kept < to - from {
        count(REFUSED, 1);
        count(REFUSED + 1, (to - from - kept) as u64);
    }
    let (index, shard) = my_shard(shards);
    let writing = &SHARD_WRITING[index].0;
    let coalesce = coalesce_on();
    let mut made: Option<Made> = None;
    let mut pending: [Option<Pending>; 4] = [const { None }; 4];
    let mut i = 0;
    while i < pieces.len() {
        let mut want = None;
        let mut n = 0;
        {
            let mut s = shard.lock().unwrap_or_else(|e| e.into_inner());
            while i < pieces.len() && n < pending.len() {
                let (a, b) = pieces[i];
                let byte_len = b - a;
                // Fast path: snapshot small writes directly into this shard's
                // cached-RAM scratch buffer under its uncontended lock — zero
                // write-combined stalls, zero `writers_done` waits, and full
                // cross-shard coalescing at `send()` time.
                if coalesce && byte_len <= SMALL_MAX && s.scratch.len() + byte_len <= SHARD_SCRATCH_CAP {
                    let at = (a - start) as u64;
                    s.pending_min_at = s.pending_min_at.min(at);
                    s.pending_max_end = s.pending_max_end.max(at + byte_len as u64);
                    let saved = if tail_join_enabled() {
                        let Shard { pending_small, scratch, .. } = &mut *s;
                        pending_small.last_mut().and_then(|previous| join_shard_tail(scratch, previous, &SEQ, at, a, byte_len))
                    } else {
                        None
                    };
                    if let Some(saved) = saved {
                        SHARD_TAIL_JOINS.fetch_add(1, Ordering::Relaxed);
                        SHARD_TAIL_BYTES.fetch_add(saved as u64, Ordering::Relaxed);
                    } else {
                        let scratch_off = append_snapshot(&mut s.scratch, a, byte_len);
                        let seq = next_seq();
                        s.pending_small.push(ShardedSmallWrite {
                            at,
                            seq,
                            scratch_off,
                            len: byte_len as u16,
                            shard: index as u8,
                        });
                    }
                    s.counts[2 * event as usize] += 1;
                    s.counts[2 * event as usize + 1] += byte_len as u64;
                    i += 1;
                    continue;
                }
                match s.staging.cut_from(byte_len as u64, &mut made) {
                    Ok(Piece { buffer, offset, data, arena }) => {
                        let generation = GENERATION.load(Ordering::Relaxed) & 1;
                        writing[generation].fetch_add(1, Ordering::AcqRel);
                        let (at, len) = ((a - start) as u64, byte_len as u64);
                        let room = if arena.is_some() { len.next_multiple_of(16) } else { len };
                        let seq = next_seq();
                        let merged = merge_if_next(&mut s.queued, seq, |q| q.seq, |prev| {
                            if prev.buffer == buffer
                                && let Some(merged) = can_coalesce_span(
                                    prev.arena, prev.offset, prev.at, prev.len, prev.pieces, arena, offset, at, len,
                                )
                            {
                                prev.room = prev.len + room;
                                prev.len = merged;
                                prev.pieces += 1;
                                true
                            } else {
                                false
                            }
                        });
                        if !merged {
                            s.queued.push(Queued { seq, buffer, offset, arena, data: data as usize, at, len, pieces: 1, room });
                        }
                        pending[n] = Some(Pending { src: a, dst: data, len: byte_len, writer: &writing[generation] });
                        n += 1;
                        i += 1;
                        s.counts[2 * event as usize] += 1;
                        s.counts[2 * event as usize + 1] += byte_len as u64;
                    }
                    Err(w) => {
                        want = Some(w);
                        break;
                    }
                }
            }
            if !QUEUED.load(Ordering::Relaxed) {
                QUEUED.store(true, Ordering::Release);
            }
        }
        for p in pending.iter_mut().take(n) {
            if let Some(p) = p.take() {
                p.take();
            }
        }
        drop(made.take());
        if let Some(w) = want {
            match w.make() {
                Some(m) => made = Some(m),
                None => {
                    no_upload_memory();
                    return true;
                }
            }
        }
    }
    true
}

/// Every shard's large-write queue and small-write scratch, taken for submission
/// `number` with all shards held briefly and released immediately; large writes
/// are merged into `feed_queued` in [`SEQ`] order, while small writes are moved
/// into `sc` to be coalesced completely outside the shard locks.
/// Returns `(generation, small_min_at, small_max_end)`.
fn take_all(number: u64, feed_queued: &mut Vec<Queued>, sc: &mut SubmitCoalescer) -> (usize, u64, u64) {
    let shards = shards();
    let deferred_slot = shards.len();
    if sc.scratch_pool.len() <= deferred_slot {
        sc.scratch_pool.resize_with(deferred_slot + 1, Vec::new);
    }
    sc.writes.clear();
    let mut small_min = u64::MAX;
    let mut small_max = 0u64;
    if !sc.deferred_writes.is_empty() {
        std::mem::swap(&mut sc.deferred_scratch, &mut sc.scratch_pool[deferred_slot]);
        sc.deferred_scratch.clear();
        for w in sc.deferred_writes.drain(..) {
            small_min = small_min.min(w.at);
            small_max = small_max.max(w.at.saturating_add(u64::from(w.len)));
            sc.writes.push(w);
        }
    }
    let mut held: [Option<std::sync::MutexGuard<'static, Shard>>; SHARDS_MADE] = [const { None }; SHARDS_MADE];
    for (slot, m) in held.iter_mut().zip(shards.iter()) {
        *slot = Some(m.lock().unwrap_or_else(|e| e.into_inner()));
    }
    let generation = next_generation();
    let mut any_shard_queued = false;
    for (idx, slot) in held.iter_mut().enumerate() {
        let Some(s) = slot.as_mut() else { continue };
        if !s.queued.is_empty() {
            let Shard { queued, staging, .. } = &mut **s;
            take_queued_pieces(queued, |x| (x.arena, x.pieces), |arena| staging.taken(arena, number));
            // Drain directly into `feed_queued` so each shard retains its Vec capacity
            // across submissions with zero per-submission heap allocation.
            feed_queued.extend(queued.drain(..));
            any_shard_queued = true;
        }
        if !s.pending_small.is_empty() {
            std::mem::swap(&mut s.scratch, &mut sc.scratch_pool[idx]);
            s.scratch.clear();
            sc.writes.extend(s.pending_small.drain(..));
            small_min = small_min.min(s.pending_min_at);
            small_max = small_max.max(s.pending_max_end);
            s.pending_min_at = u64::MAX;
            s.pending_max_end = 0;
        }
    }
    drop(held);
    if any_shard_queued && feed_queued.len() > 1 && !feed_queued.is_sorted_by_key(|q| q.seq) {
        feed_queued.sort_unstable_by_key(|q| q.seq);
    }
    (generation, small_min, small_max)
}

/// The feed's queue (`into`) with the shards' queues merged in, in [`SEQ`] order.
#[cfg(test)]
fn merge_in_seq<T>(into: &mut Vec<T>, queues: impl IntoIterator<Item = Vec<T>>, seq: impl Fn(&T) -> u64) {
    let mut any = false;
    for q in queues {
        any |= !q.is_empty();
        into.extend(q);
    }
    if any {
        into.sort_unstable_by_key(|x| seq(x));
    }
}

/// A range queued under a shard's lock whose bytes are copied with the lock released.
struct Pending {
    src: usize,
    dst: *mut u8,
    len: usize,
    writer: &'static std::sync::atomic::AtomicUsize,
}

impl Pending {
    fn take(self) {
        take(self.src, self.dst, self.len);
        writer_finished(self.writer, &FEED_WAITERS, &FEED_DONE);
    }
}

/// Submissions in the sleeping part of [`writers_done`].
static FEED_WAITERS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Moved on by a writer that finished while a submission slept in
/// [`writers_done`]: the address the submission waits on.
static FEED_DONE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// A writer's bytes are copied: its count goes down and, when it reaches
/// zero while a submission sleeps waiting for the writers, `done` moves on
/// and wakes it. (SeqCst on both sides, with [`sleep_until_written`]: a
/// writer that does not see the waiter is one the waiter sees finished.)
fn writer_finished(
    writer: &std::sync::atomic::AtomicUsize,
    waiters: &std::sync::atomic::AtomicUsize,
    done: &std::sync::atomic::AtomicU32,
) {
    if writer.fetch_sub(1, Ordering::SeqCst) == 1 && waiters.load(Ordering::SeqCst) != 0 {
        done.fetch_add(1, Ordering::SeqCst);
        crate::fence::wake_address(std::ptr::from_ref(done).cast());
    }
}

/// Sleeps at most `most_ms` for the writers `busy` says are copying: until
/// one finishes ([`writer_finished`]), not a whole timer tick past it.
fn sleep_until_written(
    busy: impl Fn() -> bool,
    waiters: &std::sync::atomic::AtomicUsize,
    done: &std::sync::atomic::AtomicU32,
    most_ms: u32,
) {
    let seen = done.load(Ordering::SeqCst);
    waiters.fetch_add(1, Ordering::SeqCst);
    if busy() {
        // SAFETY: `done` and `seen` are live, aligned 4-byte values for the
        // whole call; 4 is a width `WaitOnAddress` takes.
        unsafe {
            crate::fence::wait_on_address(
                std::ptr::from_ref(done).cast(),
                std::ptr::from_ref(&seen).cast(),
                4,
                most_ms,
            );
        }
    }
    waiters.fetch_sub(1, Ordering::SeqCst);
}

/// Whether announcements use the 8-shard unlocked-copy path: `LARP_OPT_FEED_UNLOCKED`,
/// on by default; set `=0` to fall back to the single-lock feed coalescer.
fn outside_lock() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = !std::env::var("LARP_OPT_FEED_UNLOCKED")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"));
        if !on {
            tracing::info!("the fed graphics heap: bytes taken under the feed's lock (LARP_OPT_FEED_UNLOCKED=0), no shards");
        }
        on
    })
}

/// The queue's generation: moved on by each submission that takes the queue.
static GENERATION: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
/// Writers still taking bytes, by the parity of their generation.
static WRITING: [std::sync::atomic::AtomicUsize; 2] =
    [const { std::sync::atomic::AtomicUsize::new(0) }; 2];

fn next_generation() -> usize {
    GENERATION.fetch_add(1, Ordering::Relaxed) & 1
}

/// Gives an already-running writer a chance to finish, then releases the
/// processor to runnable writers. A scheduler yield can leave a higher
/// priority submitter running on the very CPU its producer needs.
fn wait_for_writers(
    busy: impl Fn() -> bool,
    waiters: &std::sync::atomic::AtomicUsize,
    done: &std::sync::atomic::AtomicU32,
    park_early: bool,
) {
    if park_early {
        for _ in 0..32 {
            if !busy() {
                return;
            }
            std::hint::spin_loop();
        }
        while busy() {
            sleep_until_written(&busy, waiters, done, 1);
        }
        return;
    }

    let start = std::time::Instant::now();
    let mut spin_budget = 1;
    while busy() {
        let elapsed = start.elapsed().as_micros();
        if elapsed < 50 {
            for _ in 0..spin_budget {
                std::hint::spin_loop();
            }
            spin_budget = (spin_budget * 2).min(64);
        } else if elapsed < 250 {
            std::thread::yield_now();
        } else {
            sleep_until_written(&busy, waiters, done, 1);
        }
    }
}

/// Wait for the sealed generation's uploads with the feed locks released.
/// The writer's wake and the waiter's recheck cover completion before park.
fn writers_done(generation: usize) {
    let active = &SHARD_WRITING[..SHARDS_MADE];
    let busy = || {
        WRITING[generation].load(Ordering::SeqCst) != 0
            || active.iter().any(|w| w.0[generation].load(Ordering::SeqCst) != 0)
    };
    if !busy() {
        return;
    }

    static PARK_EARLY: OnceLock<bool> = OnceLock::new();
    let park_early = *PARK_EARLY.get_or_init(|| crate::enabled_by_default("DAIRI_HEAP_WRITER_PARK"));
    let _part = crate::submitzones::part(crate::submitzones::Part::HeapWriterWait);
    let start = std::time::Instant::now();
    wait_for_writers(busy, &FEED_WAITERS, &FEED_DONE, park_early);
    let elapsed = start.elapsed();
    if elapsed.as_micros() >= 50 {
        crate::host::note_hitch_us(crate::host::HITCH_HEAPFEED, elapsed.as_micros() as u64);
        waited_long(elapsed);
    }
}

const LONG_WAIT: std::time::Duration = std::time::Duration::from_millis(2);

fn waited_long(waited: std::time::Duration) {
    if waited < LONG_WAIT {
        return;
    }
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| {
        tracing::warn!(
            waited_ms = waited.as_secs_f64() * 1e3,
            "the fed graphics heap: a submission waited for title threads still copying (said once; \
             LARP_OPT_FEED_UNLOCKED=0 takes the bytes under the lock instead, with no wait)"
        );
    });
}

/// No upload memory could be made for a range of the heap: it did not go
/// up (said once).
fn no_upload_memory() {
    static SAID: std::sync::Once = std::sync::Once::new();
    SAID.call_once(|| tracing::warn!("the fed graphics heap: no upload memory; a range did not go up (said once)"));
}

/// The fed heap `shadow` (`Shadow::fed`) is made: it is registered, and its
/// whole range goes up from title memory, under the feed's lock (an
/// announcement is then either before it, and inside it, or after it, and
/// queued). Its upload memory is made first with no lock held
/// ([`Feed`]); the lock is then taken again, and if another fill came first
/// what was made is dropped with the lock let go. False if no upload memory
/// could be had for it (the heap is then not fed), or if another fill came
/// first.
pub(crate) fn fill(shadow: &Arc<Shadow>) -> bool {
    let (start, len) = shadow.span();
    let (start, end) = (start as usize, (start + len) as usize);
    let mut made: Option<Made> = None;
    loop {
        let mut feed = feed();
        if feed.heap.is_some() {
            drop(feed);
            drop(made);
            return false;
        }
        #[cfg(feature = "diagnostics")]
        if check_on() {
            feed.model = Some(vec![0; end - start]);
        }
        if let Some(mapped) = shadow.fed_mapping() {
            #[cfg(feature = "diagnostics")]
            if let Some(model) = feed.model.as_mut() {
                take(start, model.as_mut_ptr(), end - start);
                // SAFETY: the mapping belongs to this not-yet-published heap.
                unsafe { std::ptr::copy_nonoverlapping(model.as_ptr(), mapped, end - start) };
            } else {
                take(start, mapped, end - start);
            }
            #[cfg(not(feature = "diagnostics"))]
            take(start, mapped, end - start);
            direct::start(end - start);
            feed.direct = mapped as usize;
        } else if let Err(want) = feed.queue(start, start, end, &mut made) {
            #[cfg(feature = "diagnostics")]
            {
                feed.model = None;
            }
            drop(feed);
            drop(made.take());
            match want.make() {
                Some(m) => {
                    made = Some(m);
                    continue;
                }
                None => {
                    no_upload_memory();
                    return false;
                }
            }
        }
        #[cfg(feature = "diagnostics")]
        if check_on() {
            tracing::debug!(
                "the fed graphics heap's check (LARP_HEAP_CHECK=1): title memory against what went up, at each flip and at \
                 each list's submission over the ranges its binds read"
            );
        }
        feed.heap = Some(Heap { start, end, shadow: shadow.clone() });
        if feed.direct != 0 {
            tracing::info!(sharded = use_shards(), "fed heap filled in place");
        }
        // (Before the range: a caller that finds the range finds the copy.)
        let _ = FED.set(shadow.clone());
        RANGE[0].store(start as u64, Ordering::Release);
        RANGE[1].store(end as u64, Ordering::Release);
        drop(feed);
        drop(made);
        tracing::info!(
            "the title's graphics heap {start:#x}+{len:#x}: one buffer in the card's memory, fed from title memory at the \
             title's announcements through the copy queue; nothing compared, nothing fetched back, no guards"
        );
        return true;
    }
}

/// The fed heap, if it holds title memory `[start, start + len)`: another
/// title buffer inside the heap's shares its copy. Lock-free via [`FED`] and
/// [`RANGE`] (set once in [`fill`] before [`RANGE`] is published).
pub(crate) fn holding(start: u64, len: u64) -> Option<Arc<Shadow>> {
    holds(start, len).then(|| FED.get().cloned()).flatten()
}

/// Whether title memory `[at, at + len)` lies in the fed heap (two loads).
pub(crate) fn holds(at: u64, len: u64) -> bool {
    let end = RANGE[1].load(Ordering::Acquire);
    end != 0 && at >= RANGE[0].load(Ordering::Acquire) && at.saturating_add(len) <= end
}

/// The fed heap's copy once its card buffer is made, with no lock: it is
/// made once and never let go (the feed holds it for the run), so what
/// is made on its buffer or answers with it needs no count of its own.
static FED: OnceLock<Arc<Shadow>> = OnceLock::new();

/// [`FED`], if title memory `[at, at + len)` lies in the fed heap.
pub(crate) fn copy_holding(at: u64, len: u64) -> Option<&'static Arc<Shadow>> {
    if !holds(at, len) {
        return None;
    }
    FED.get()
}

/// The card buffer, with the title range it is of (start, bytes), once it
/// is made. Lock-free: `fill` initializes [`FED`] and `RANGE[0]` before
/// releasing `RANGE[1]`.
pub(crate) fn card_buffer() -> Option<(ID3D12Resource, u64, u64)> {
    let end = RANGE[1].load(Ordering::Acquire);
    if end == 0 {
        return None;
    }
    let start = RANGE[0].load(Ordering::Acquire);
    let fed = FED.get()?;
    Some((fed.buffer.clone(), start, end - start))
}

const OUTSIDE_INLINE: usize = 4;

/// Stack-first storage for the disjoint pieces returned by [`outside`].
/// `cards_own` holds only frame heaps 4 and 5 (typically 2–4 ranges), so
/// announcements never heap-allocate under `FEED`.
struct OutsidePieces {
    inline: [(usize, usize); OUTSIDE_INLINE],
    inline_len: usize,
    spilled: Vec<(usize, usize)>,
}

impl OutsidePieces {
    #[inline]
    fn new() -> Self {
        Self { inline: [(0, 0); OUTSIDE_INLINE], inline_len: 0, spilled: Vec::new() }
    }

    #[inline]
    fn push(&mut self, piece: (usize, usize)) {
        if self.inline_len < OUTSIDE_INLINE {
            self.inline[self.inline_len] = piece;
            self.inline_len += 1;
        } else {
            self.spilled.push(piece);
        }
    }

    #[cfg(any(feature = "diagnostics", test))]
    fn iter(&self) -> impl Iterator<Item = &(usize, usize)> {
        self.inline[..self.inline_len].iter().chain(self.spilled.iter())
    }
}

struct OutsideIntoIter {
    inline: [(usize, usize); OUTSIDE_INLINE],
    inline_idx: usize,
    inline_len: usize,
    spilled: std::vec::IntoIter<(usize, usize)>,
}

impl Iterator for OutsideIntoIter {
    type Item = (usize, usize);

    #[inline]
    fn next(&mut self) -> Option<Self::Item> {
        if self.inline_idx < self.inline_len {
            let item = self.inline[self.inline_idx];
            self.inline_idx += 1;
            Some(item)
        } else {
            self.spilled.next()
        }
    }
}

impl IntoIterator for OutsidePieces {
    type Item = (usize, usize);
    type IntoIter = OutsideIntoIter;

    #[inline]
    fn into_iter(self) -> Self::IntoIter {
        OutsideIntoIter {
            inline: self.inline,
            inline_idx: 0,
            inline_len: self.inline_len,
            spilled: self.spilled.into_iter(),
        }
    }
}

/// `[from, to)` without the ranges in `skip` (sorted and apart), in order.
fn outside(from: usize, to: usize, skip: &[(usize, usize)]) -> OutsidePieces {
    let mut out = OutsidePieces::new();
    if from >= to {
        return out;
    }
    if skip.is_empty() || to <= skip[0].0 || from >= skip[skip.len() - 1].1 {
        out.push((from, to));
        return out;
    }
    let mut at = from;
    for &(a, b) in skip {
        if b <= at {
            continue;
        }
        if a >= to {
            break;
        }
        if a > at {
            out.push((at, a));
        }
        at = at.max(b);
        if at >= to {
            break;
        }
    }
    if at < to {
        out.push((at, to));
    }
    out
}

/// These bytes of title memory, `[address, address + len)`, are final now
/// (`event`: what the title's announcement was). Cut to the heap's range:
/// their copy into the card buffer is queued, with the bytes as they are
/// now, ahead of the next host submission; what lies in the card's own
/// ranges ([`cards_own`]) is refused (counted). Before the card buffer is
/// made they are dropped (counted): its first fill carries them. Called
/// from any title thread.
///
/// Where a range needs upload memory not yet made, the feed's lock is let
/// go while it is made ([`Feed`]) and the announcement goes on from that
/// range with the lock taken again, the ranges worked out again with the
/// card's own ranges as they are then. Each range's bytes are taken and
/// its copy queued in one section of the lock, so a later copy of the same
/// bytes holds later bytes.
pub fn written(address: usize, len: usize, event: Event) {
    if len == 0 || !on() {
        return;
    }
    let end = address.saturating_add(len);
    // Outside the heap, once its range is known: no lock.
    let (start, stop) = (RANGE[0].load(Ordering::Acquire) as usize, RANGE[1].load(Ordering::Acquire) as usize);
    if stop != 0 && (address >= stop || end <= start) {
        return;
    }
    if written_sharded(address, end, event) {
        return;
    }
    // Where the bytes not yet queued begin, and upload memory made for the
    // range there.
    let mut at = address;
    let mut made: Option<Made> = None;
    // Whether this announcement is counted among those refused in part.
    let mut refused = false;
    // `LARP_HEAP_DIRECT`: ranges taken for writing in place, written once the lock is let go.
    let mut in_place: Vec<(usize, *mut u8, usize)> = Vec::new();
    loop {
        let mut feed = feed();
        let held = std::time::Instant::now();
        let Some(heap) = &feed.heap else {
            drop(feed);
            drop(made);
            count(DROPPED, 1);
            count(DROPPED + 1, len as u64);
            return;
        };
        let (start, from, to) = (heap.start, at.max(heap.start), end.min(heap.end));
        // The range that wants upload memory, and where it begins.
        let mut wanted: Option<(Want, usize)> = None;
        if from < to {
            let pieces = outside(from, to, &feed.cards_own);
            let mut kept = 0;
            for (a, b) in pieces {
                let direct = match feed.put_direct(start, a, b, &mut made, &mut in_place) {
                    Ok(direct) => direct,
                    Err(want) => {
                        wanted = Some((want, a));
                        break;
                    }
                };
                if !direct {
                    match feed.queue(start, a, b, &mut made) {
                        Ok(()) => {}
                        Err(want) => {
                            wanted = Some((want, a));
                            break;
                        }
                    }
                }
                {
                    kept += b - a;
                    count(2 * event as usize, 1);
                    count(2 * event as usize + 1, (b - a) as u64);
                    // With the check: the differing runs this covers are stated.
                    #[cfg(feature = "diagnostics")]
                    if let Feed { follow, model: Some(model), .. } = &mut *feed {
                        follow.stated(a, b, event, model, start);
                    }
                }
            }
            // The card's own bytes passed over in this section.
            let passed = wanted.as_ref().map_or(to, |w| w.1) - from;
            if kept < passed {
                if !refused {
                    count(REFUSED, 1);
                    refused = true;
                }
                count(REFUSED + 1, (passed - kept) as u64);
            }
        }
        // `LARP_HEAP_DIRECT`: the memcpy order taken while the feed's lock
        // is still held (P1: concurrent announcements' bytes land in
        // decision order, never interleaved), the epoch entered under it
        // too so the cut waits for these bytes.
        let direct = if in_place.is_empty() {
            None
        } else {
            Some((direct::write_order(), direct::writing(in_place.len())))
        };
        drop(feed);
        count(HELD_US, held.elapsed().as_micros() as u64);
        // `LARP_HEAP_DIRECT`: the bytes taken in place, with no feed lock
        // held but serialized against each other in announcement order.
        if let Some((order, direct_epoch)) = direct {
            for &(from, dst, len) in &in_place {
                take(from, dst, len);
            }
            direct::written(direct_epoch, in_place.len());
            drop(order);
            in_place.clear();
        }
        // Made for a range that came out otherwise: dropped unlocked.
        drop(made.take());
        let Some((want, a)) = wanted else { return };
        match want.make() {
            Some(m) => made = Some(m),
            None => {
                no_upload_memory();
                return;
            }
        }
        at = a;
    }
}

/// The layer itself wrote title memory `[at, at + len)` on the CPU (a value
/// a title list writes when it has run, what a card wrote put back, a title
/// copy carried out in memory: `crate::watch::our_write`,
/// `crate::queue::Written`): what of it lies in the fed heap goes up to the
/// card buffer as an announcement does, since title memory is the truth of
/// every byte the CPU writes there.
///
/// Cut to the heap and announced in pieces of at most [`LAYER_PIECE`]: since
/// v1.5.0 a file or storage read into the heap and a title copy carried out
/// in memory come here too (`crate::watch`'s `write_told`), megabytes at a
/// time. A large piece's bytes go into write-combined upload memory with its
/// writer counted in the queue's generation, and each submission waits for
/// those writers ([`writers_done`]); one long copy held every submission
/// behind it, past the 250 us after which that wait sleeps a millisecond at
/// a time. Pieces keep each writer short. The bytes are final when told, and
/// every piece is queued before this returns, so a submission after it still
/// takes them all.
pub(crate) fn layer_wrote(at: usize, len: usize) {
    #[cfg(test)]
    LAYER_TOLD.with(|t| t.borrow_mut().push((at, len)));
    let (start, end) = (RANGE[0].load(Ordering::Acquire) as usize, RANGE[1].load(Ordering::Acquire) as usize);
    if end != 0 && at < end && at.saturating_add(len) > start {
        for (a, b) in layer_pieces(at.max(start), at.saturating_add(len).min(end)) {
            written(a, b - a, Event::Layer);
        }
    }
}

/// The most of a layer write one writer takes at once ([`layer_wrote`]):
/// some tens of microseconds into write-combined memory, inside the
/// submission wait's first spin.
const LAYER_PIECE: usize = 256 << 10;

/// `[from, to)` in consecutive pieces of at most [`LAYER_PIECE`].
fn layer_pieces(from: usize, to: usize) -> impl Iterator<Item = (usize, usize)> {
    (from..to).step_by(LAYER_PIECE).map(move |a| (a, a.saturating_add(LAYER_PIECE).min(to)))
}

// Tests: every range `layer_wrote` was told on this thread.
#[cfg(test)]
thread_local! {
    pub(crate) static LAYER_TOLD: std::cell::RefCell<Vec<(usize, usize)>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The set of title address ranges `[from, to)` the card alone writes (the
/// title's frame heaps 4 and 5) is now `ranges`: what an announcement holds
/// there is refused ([`written`]). The hooks tell it at each frame flip.
pub fn cards_own(ranges: &[(usize, usize)]) {
    let mut own: Vec<(usize, usize)> = ranges.iter().copied().filter(|&(a, b)| a < b).collect();
    own.sort_unstable();
    let mut joined: Vec<(usize, usize)> = Vec::with_capacity(own.len());
    for (a, b) in own {
        match joined.last_mut() {
            Some(last) if a <= last.1 => last.1 = last.1.max(b),
            _ => joined.push((a, b)),
        }
    }
    {
        let mut shared = CARDS_OWN.write().unwrap_or_else(|e| e.into_inner());
        // Told at every frame flip, mostly the same: kept, so the threads' copies stay good.
        if shared.as_deref() != Some(&joined) {
            *shared = Some(Arc::new(joined.clone()));
            CARDS_OWN_GEN.fetch_add(1, Ordering::Release);
        }
    }
    CARDS_OWN_ANY.store(!joined.is_empty(), Ordering::Release);
    feed().cards_own = joined;
}

/// The heap's named parts are now `named` (the title's frame heaps' buffers
/// and pools, as the hooks know them): the check reports the bytes that
/// differ by them. The hooks tell it at each frame flip.
pub fn regions(named: &[Region]) {
    #[cfg(feature = "diagnostics")]
    if check_on() {
        let mut feed = feed();
        if feed.regions.len() != named.len() || feed.regions.iter().zip(named).any(|(a, b)| (a.from, a.to) != (b.from, b.to)) {
            feed.regions = named.to_vec();
        }
    }
    #[cfg(not(feature = "diagnostics"))]
    let _ = named;
}

/// The title's frame heaps flipped (after the flip's own [`written`]
/// calls): with the check, title memory is compared with what went up, the
/// flip is counted ([`FLIPS`]), and the differing ranges of lists' reads
/// that are followed far enough are settled ([`Follow::flipped`]).
pub fn flipped() {
    #[cfg(feature = "diagnostics")]
    crate::passrec::flip();
    #[cfg(feature = "diagnostics")]
    if check_on() && on() {
        check();
        let flips = FLIPS.fetch_add(1, Ordering::Relaxed) + 1;
        let lines = feed().follow.flipped(flips);
        for line in lines {
            tracing::debug!("{line}");
        }
    }
}

/// The check's counts since the last report: flips checked, bytes that
/// differed, the 4 KiB pages they lay in, and of the bytes those in the
/// card's own ranges.
#[cfg(feature = "diagnostics")]
static CHECKED: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];

/// At a flip, with the check: title memory over the heap's range but the
/// transient pool against the model, under the feed's lock (no announcement
/// changes either meanwhile). One line when something differs: the bytes,
/// the 4 KiB pages they lie in, those in the card's own ranges, and the
/// first sixteen differing bytes with what went up and what is there now.
#[cfg(feature = "diagnostics")]
fn check() {
    const CHUNK: usize = 1 << 20;
    let feed = feed();
    let (Some(heap), Some(model)) = (&feed.heap, &feed.model) else { return };
    let transient = (TRANSIENT[0].load(Ordering::Relaxed) as usize, TRANSIENT[1].load(Ordering::Relaxed) as usize);
    // Not before the transient pool is known: its pages would be compared.
    if transient.0 >= transient.1 {
        return;
    }
    let skip = [transient];
    // The bytes that differ, by named part; the last count is of those in
    // none.
    let mut by_part = vec![0u64; feed.regions.len() + 1];
    let own = |at: usize| {
        let i = feed.cards_own.partition_point(|&(_, b)| b <= at);
        feed.cards_own.get(i).is_some_and(|&(a, _)| a <= at)
    };
    let mut now = vec![0u8; CHUNK];
    let (mut bytes, mut pages, mut in_own, mut unread) = (0u64, 0u64, 0u64, 0u64);
    let mut last_page = usize::MAX;
    // The first differing bytes: the address, what went up, what title
    // memory holds.
    let mut first: Vec<(usize, u8, u8)> = Vec::new();
    for (a, b) in outside(heap.start, heap.end, &skip) {
        let mut at = a;
        while at < b {
            let n = (b - at).min(CHUNK);
            let now = &mut now[..n];
            if !crate::safecopy::copy_known(at as *const u8, now.as_mut_ptr(), n) && !crate::host::read_title(at as *const u8, now) {
                unread += n as u64;
                at += n;
                continue;
            }
            let was = &model[at - heap.start..at - heap.start + n];
            if now != was {
                for (i, (&is, &went)) in now.iter().zip(was).enumerate().filter(|(_, (x, y))| x != y) {
                    let address = at + i;
                    bytes += 1;
                    if address >> 12 != last_page {
                        last_page = address >> 12;
                        pages += 1;
                    }
                    in_own += u64::from(own(address));
                    let part = feed.regions.iter().position(|r| (r.from..r.to).contains(&address));
                    by_part[part.unwrap_or(feed.regions.len())] += 1;
                    if first.len() < 16 {
                        first.push((address, went, is));
                    }
                }
            }
            at += n;
        }
    }
    let parts: Vec<String> = by_part
        .iter()
        .enumerate()
        .filter(|(_, n)| **n > 0)
        .map(|(i, n)| format!("{} {n}", feed.regions.get(i).map_or("elsewhere in the heap", |r| r.name)))
        .collect();
    drop(feed);
    for (c, v) in CHECKED.iter().zip([1, bytes, pages, in_own]) {
        c.fetch_add(v, Ordering::Relaxed);
    }
    if bytes > 0 || unread > 0 {
        let first: Vec<String> = first.iter().map(|(a, went, is)| format!("{a:#x} {went:02x}>{is:02x}")).collect();
        tracing::debug!(
            "the fed graphics heap at the flip: {bytes} bytes of title memory differ from what went up, in {pages} pages \
             of 4 KiB, {in_own} of them in the card's own ranges; by part: {}; the first (address, the byte that went \
             up > the byte there now) {}; {unread} bytes could not be read",
            parts.join(", "),
            first.join(", ")
        );
    }
}

/// The frame heaps' flips since the check began ([`flipped`]): the clock
/// the check measures lists and announcements by. The title records the
/// lists of frame k between the flip that begins k and the next one, and
/// states frame k's frame-heap bytes final at its write-back job (after
/// the first flip) and at the next flip's ranges.
#[cfg(feature = "diagnostics")]
static FLIPS: AtomicU64 = AtomicU64::new(0);

/// A program whose bind asked for a range: its stage and the first 8 bytes
/// of its hash, as other lines print programs.
#[cfg(feature = "diagnostics")]
#[derive(Clone, Copy, PartialEq, Eq)]
struct Program {
    stage: &'static str,
    hash: u64,
}

#[cfg(feature = "diagnostics")]
fn program_words(program: Option<Program>) -> String {
    match program {
        Some(p) => format!("{} {:016x}", p.stage, p.hash),
        None => "no program (a bind outside a stage's roots and tables)".to_owned(),
    }
}

#[cfg(feature = "diagnostics")]
thread_local! {
    /// With the check: the program whose stage this thread binds
    /// ([`Binding`]).
    static PROGRAM: std::cell::Cell<Option<Program>> = const { std::cell::Cell::new(None) };
    /// With the check: the submission this thread prepares: its host
    /// queue ([`Submitting`], `usize::MAX` none), and whether its lists are
    /// a part a queue held behind a wait and released ([`Released`]).
    static SUBMITTING: std::cell::Cell<(usize, bool)> = const { std::cell::Cell::new((usize::MAX, false)) };
}

/// With the check, while a stage of a draw or dispatch is bound
/// (`crate::draw`, `State::bind`): the asks of the fed heap this thread
/// makes meanwhile are that stage's program's. Nothing without the check.
#[cfg(feature = "diagnostics")]
#[must_use]
pub(crate) struct Binding(Option<Option<Program>>);

#[cfg(feature = "diagnostics")]
impl Binding {
    /// The stage `stage` of the program whose hash is `hash` (as logged).
    pub(crate) fn stage(stage: &'static str, hash: &str) -> Binding {
        if !check_on() {
            return Binding(None);
        }
        let hash = hash.get(..16).and_then(|h| u64::from_str_radix(h, 16).ok()).unwrap_or(0);
        Binding(Some(PROGRAM.replace(Some(Program { stage, hash }))))
    }
}

#[cfg(feature = "diagnostics")]
impl Drop for Binding {
    fn drop(&mut self) {
        if let Some(before) = self.0.take() {
            PROGRAM.set(before);
        }
    }
}

/// With the check, while `Host::submit` prepares a submission on this
/// thread: the host queue its lists go to (`crate::queues`).
#[cfg(feature = "diagnostics")]
#[must_use]
pub(crate) struct Submitting(Option<usize>);

#[cfg(feature = "diagnostics")]
impl Submitting {
    pub(crate) fn to(queue: usize) -> Submitting {
        if !check_on() {
            return Submitting(None);
        }
        let (before, held) = SUBMITTING.get();
        SUBMITTING.set((queue, held));
        Submitting(Some(before))
    }
}

#[cfg(feature = "diagnostics")]
impl Drop for Submitting {
    fn drop(&mut self) {
        if let Some(before) = self.0.take() {
            SUBMITTING.set((before, SUBMITTING.get().1));
        }
    }
}

/// With the check, while a part a queue held behind a wait is submitted
/// (`crate::queue::release_held`): its lists are such a part.
#[cfg(feature = "diagnostics")]
#[must_use]
pub(crate) struct Released(Option<bool>);

#[cfg(feature = "diagnostics")]
impl Released {
    pub(crate) fn part() -> Released {
        if !check_on() {
            return Released(None);
        }
        let (queue, before) = SUBMITTING.get();
        SUBMITTING.set((queue, true));
        Released(Some(before))
    }
}

#[cfg(feature = "diagnostics")]
impl Drop for Released {
    fn drop(&mut self) {
        if let Some(before) = self.0.take() {
            SUBMITTING.set((SUBMITTING.get().0, before));
        }
    }
}

/// Who asked for a range: the bind's kind (`crate::askwhy`), and the
/// program whose bind it was.
#[cfg(feature = "diagnostics")]
type Asker = (&'static str, Option<Program>);

/// With the check: the ranges of the fed heap a list's binds read (each
/// ask of the fed heap's copy, `Shadow::refresh`), each once, compared with
/// the model at the list's submission ([`Reads::check`]). Left out: asks
/// that declare no size, asks of what the card writes (unordered views, a
/// copy's destination), asks spanning a whole copy, and asks of more than
/// [`reads::WIDEST`] bytes (a view of a pool, a frame heap or the heap
/// itself that its stage reads a part of by an index: most of it is other
/// lists' memory, some still being written), each counted. A range asked
/// for twice in a list is its first asker's.
#[cfg(feature = "diagnostics")]
#[derive(Default)]
pub(crate) struct Reads {
    /// The first address, the bytes, and who asked.
    ranges: Vec<(u64, u64, Asker)>,
    seen: std::collections::HashSet<(u64, u64)>,
    /// [`FLIPS`] when the first range was noted: the frame the list's
    /// binds were recorded in.
    recorded: u64,
}

/// The reads' counts since the last report: ranges compared and their
/// bytes; ranges that differed, their differing bytes, and of the ranges
/// those in the transient pool; asks left out for no size, for their kind;
/// ranges cut for the card's own memory; ranges that could not be read;
/// asks left out for their width.
#[cfg(feature = "diagnostics")]
static READS: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];
#[cfg(feature = "diagnostics")]
mod reads {
    pub(super) const RANGES: usize = 0;
    pub(super) const BYTES: usize = 1;
    pub(super) const DIFFER: usize = 2;
    pub(super) const DIFFER_BYTES: usize = 3;
    pub(super) const DIFFER_TRANSIENT: usize = 4;
    pub(super) const NO_SIZE: usize = 5;
    pub(super) const KIND: usize = 6;
    pub(super) const OWN: usize = 7;
    pub(super) const UNREAD: usize = 8;
    pub(super) const WIDE: usize = 9;
    /// The bytes of the widest ask compared.
    pub(super) const WIDEST: u64 = 1 << 20;
    /// The differing ranges said in full between two reports, at most:
    /// this many for each part of the heap, none of them said before (the
    /// ranges of a run's start do not use up the world's).
    pub(super) const SAID_MOST: u32 = 8;
    /// And in a whole run, at most: each differing range is looked for
    /// among those said.
    pub(super) const SAID_IN_ALL: usize = 1024;
    /// The readers the report names, the most differing ranges first.
    pub(super) const READERS_SAID: usize = 16;
}

/// The list being submitted, for the check ([`Reads::check`]): its host
/// queue (`usize::MAX`: not known), whether it is a part a queue held and
/// released, its submission's number (`crate::host::started`), and
/// [`FLIPS`] when its binds were recorded.
#[cfg(feature = "diagnostics")]
#[derive(Clone, Copy)]
struct Sent {
    queue: usize,
    held: bool,
    number: u64,
    recorded: u64,
}

/// A reader of a differing range in the tally: who asked, the heap's part,
/// the host queue, whether the list was a released part, and whether it was
/// submitted after a flip that followed the recording of its binds.
#[cfg(feature = "diagnostics")]
type ReaderKey = (Asker, &'static str, usize, bool, bool);

/// The differing ranges and their differing bytes since the last report, by
/// reader.
#[cfg(feature = "diagnostics")]
static READS_BY: Mutex<Vec<(ReaderKey, (u64, u64))>> = Mutex::new(Vec::new());

/// The differing ranges said in full so far (their first address and
/// bytes), and how many of each part of the heap since the last report
/// ([`reads::SAID_MOST`]).
#[cfg(feature = "diagnostics")]
type Said = (Vec<(usize, usize)>, Vec<(&'static str, u32)>);
#[cfg(feature = "diagnostics")]
static READS_SAID: Mutex<Said> = Mutex::new((Vec::new(), Vec::new()));

/// Whether the differing range `[a, b)` in `part` is to be said in full:
/// not said before, and its part's count not full.
#[cfg(feature = "diagnostics")]
fn say(a: usize, b: usize, part: &'static str) -> bool {
    let mut said = READS_SAID.lock().unwrap_or_else(|e| e.into_inner());
    let (ranges, parts) = &mut *said;
    if ranges.len() >= reads::SAID_IN_ALL || ranges.contains(&(a, b - a)) {
        return false;
    }
    let at = match parts.iter().position(|(p, _)| *p == part) {
        Some(at) => at,
        None => {
            parts.push((part, 0));
            parts.len() - 1
        }
    };
    if parts[at].1 >= reads::SAID_MOST {
        return false;
    }
    parts[at].1 += 1;
    ranges.push((a, b - a));
    true
}

#[cfg(feature = "diagnostics")]
impl Reads {
    /// A bind asks for `len` bytes at title address `address` of the fed
    /// heap (cut to the heap's end), by `ask`, for the program this thread
    /// binds ([`Binding`]).
    pub(crate) fn note(&mut self, address: u64, len: u64, ask: crate::askwhy::Ask) {
        use crate::askwhy::Who;
        if matches!(ask.who(), Who::RootUav | Who::TableUav | Who::CopyDest | Who::HeapViews | Who::RtWhole) {
            READS[reads::KIND].fetch_add(1, Ordering::Relaxed);
            return;
        }
        let Some(declared) = ask.declared() else {
            READS[reads::NO_SIZE].fetch_add(1, Ordering::Relaxed);
            return;
        };
        let len = len.min(declared);
        if len > reads::WIDEST {
            READS[reads::WIDE].fetch_add(1, Ordering::Relaxed);
            return;
        }
        if len != 0 && self.seen.insert((address, len)) {
            if self.ranges.is_empty() {
                self.recorded = FLIPS.load(Ordering::Relaxed);
            }
            self.ranges.push((address, len, (ask.who_words(), PROGRAM.get())));
        }
    }

    /// At the list's submission, before the copies queued are sent: each
    /// range's bytes in title memory against the model, the submission
    /// as this thread prepares it ([`Submitting`], [`Released`]).
    pub(crate) fn check(&mut self) {
        if !self.ranges.is_empty() {
            let (queue, held) = SUBMITTING.get();
            compare(&self.ranges, Sent { queue, held, number: crate::host::started(), recorded: self.recorded });
        }
        self.ranges.clear();
        self.seen.clear();
    }

    /// At the list's reset.
    pub(crate) fn reuse(&mut self) {
        use crate::host::Reuse;
        self.ranges.reuse();
        self.seen.reuse();
    }
}

/// Differing bytes less than this far apart are one run.
#[cfg(feature = "diagnostics")]
const RUN_GAP: usize = 16;
/// The runs of a differing range said and followed, at most: its first.
#[cfg(feature = "diagnostics")]
const RUNS: usize = 8;
/// The bytes of title memory kept from a run's start at the submission,
/// against which an announcement's are held ([`Stated::same`]).
#[cfg(feature = "diagnostics")]
const SAMPLE: usize = 16;
/// The flips after a submission over which its differing ranges are
/// followed: as many as a frame heap has buffers at most, so a range of a
/// frame heap is not followed into its buffer's next frame.
#[cfg(feature = "diagnostics")]
const FOLLOW_FLIPS: u64 = 3;
/// The differing ranges followed at once, at most; more are counted.
#[cfg(feature = "diagnostics")]
const FOLLOW_MOST: usize = 4096;

/// An announcement ([`written`]) that covered the first byte of a run of
/// differing bytes after the list's submission.
#[cfg(feature = "diagnostics")]
#[derive(Clone, Copy)]
struct Stated {
    event: Event,
    /// Whether the list's flight had landed (`crate::host::finished`).
    landed: bool,
    /// Flips between the submission and the announcement.
    flips: u64,
    /// Whether the announcement carried, from the run's start, the bytes
    /// title memory held at the submission: the bytes the list was sent
    /// beside are the ones the title stated final then.
    same: bool,
}

/// A run of differing bytes of a followed range: title memory `[from, to)`,
/// the first [`SAMPLE`] bytes from `from` at the submission (`n` of them),
/// and the first announcement that covered `from`.
#[cfg(feature = "diagnostics")]
struct Run {
    from: usize,
    to: usize,
    now: [u8; SAMPLE],
    n: u8,
    stated: Option<Stated>,
}

/// A differing range of a list's reads, followed from the list's
/// submission until each of its runs is stated or [`FOLLOW_FLIPS`] flips
/// have passed.
#[cfg(feature = "diagnostics")]
struct Followed {
    /// Its number in the lines.
    id: u64,
    /// Whether the range was said in full: its outcome is said too.
    said: bool,
    /// Title memory `[at, at + len)`, in the heap's part `part`.
    at: usize,
    len: usize,
    part: &'static str,
    asker: Asker,
    sent: Sent,
    /// [`FLIPS`] at the submission.
    flip: u64,
    runs: Vec<Run>,
    /// The range's runs beyond those followed.
    more: u32,
}

#[cfg(feature = "diagnostics")]
impl Followed {
    /// The line said when a range said in full is settled.
    fn line(&self) -> String {
        let stated = self.runs.iter().filter(|r| r.stated.is_some()).count();
        let runs: Vec<String> = self
            .runs
            .iter()
            .map(|r| {
                let place = format!("+{:#x} ({} bytes)", r.from - self.at, r.to - r.from);
                match r.stated {
                    None => format!("{place}: not stated"),
                    Some(s) => format!(
                        "{place}: {} {} {} flips after the submission, {} bytes",
                        s.event.words(),
                        if s.landed { "after its flight landed," } else { "before its flight landed," },
                        s.flips,
                        if s.same { "the same" } else { "other" },
                    ),
                }
            })
            .collect();
        format!(
            "the fed graphics heap's range {} ({:#x} bytes at {:#x} in {}, read by a {} of {}, submission {}) followed to the \
             title's statements: {stated} of its first {} runs of differing bytes (of {}) stated by the flip {FOLLOW_FLIPS} \
             after the submission: {}",
            self.id,
            self.len,
            self.at,
            self.part,
            self.asker.0,
            program_words(self.asker.1),
            self.sent.number,
            self.runs.len(),
            self.runs.len() + self.more as usize,
            runs.join(", "),
        )
    }
}

/// The outcome of a settled range, by its first run: stated before the
/// list's flight landed (the same bytes, other bytes), after it landed and
/// before the next flip (same, other), by flip [`FOLLOW_FLIPS`] (same,
/// other), or not by then.
#[cfg(feature = "diagnostics")]
const OUTCOMES: usize = 7;

#[cfg(feature = "diagnostics")]
fn outcome(stated: Option<Stated>) -> usize {
    match stated {
        Some(s) if !s.landed => usize::from(!s.same),
        Some(s) if s.flips == 0 => 2 + usize::from(!s.same),
        Some(s) => 4 + usize::from(!s.same),
        None => 6,
    }
}

/// The ranges settled since the last report, by the heap's part, whether
/// the list was submitted after a flip that followed its recording, and
/// whether it was a released part ([`outcome`]); and the differing ranges
/// not followed ([`FOLLOW_MOST`]).
#[cfg(feature = "diagnostics")]
type OutcomeKey = (&'static str, bool, bool);
#[cfg(feature = "diagnostics")]
static SETTLED: Mutex<Vec<(OutcomeKey, [u64; OUTCOMES])>> = Mutex::new(Vec::new());
#[cfg(feature = "diagnostics")]
static UNFOLLOWED: AtomicU64 = AtomicU64::new(0);

/// The differing ranges being followed, under the feed's lock: a range is
/// added at its list's submission ([`compare`]), every announcement queued
/// marks the runs whose first byte it covers ([`Follow::stated`]), and at
/// each flip the ranges whose runs are all stated, or whose
/// [`FOLLOW_FLIPS`] flips have passed, are settled ([`Follow::flipped`]).
#[cfg(feature = "diagnostics")]
struct Follow {
    ranges: Vec<Followed>,
    /// Each followed run's first byte, its range's place in `ranges` and
    /// its place in that range's runs; sorted by the first byte when
    /// `sorted`.
    index: Vec<(usize, u32, u8)>,
    sorted: bool,
    next: u64,
}

#[cfg(feature = "diagnostics")]
impl Follow {
    const fn new() -> Follow {
        Follow { ranges: Vec::new(), index: Vec::new(), sorted: true, next: 0 }
    }

    /// A differing range `[at, at + now.len())` of a list's reads at its
    /// submission: `runs` its first runs of differing bytes (offsets from
    /// `at`), `more` the others, `now` title memory over it. Its number,
    /// unless [`FOLLOW_MOST`] are followed already.
    #[allow(clippy::too_many_arguments)]
    fn add(
        &mut self,
        at: usize,
        now: &[u8],
        part: &'static str,
        asker: Asker,
        sent: Sent,
        runs: &[(usize, usize)],
        more: u32,
        said: bool,
    ) -> Option<u64> {
        if self.ranges.len() >= FOLLOW_MOST {
            UNFOLLOWED.fetch_add(1, Ordering::Relaxed);
            return None;
        }
        let id = self.next;
        self.next += 1;
        let place = self.ranges.len() as u32;
        let index = &mut self.index;
        let runs = runs
            .iter()
            .enumerate()
            .map(|(k, &(from, to))| {
                let n = SAMPLE.min(now.len() - from);
                let mut sample = [0; SAMPLE];
                sample[..n].copy_from_slice(&now[from..from + n]);
                index.push((at + from, place, k as u8));
                Run { from: at + from, to: at + to, now: sample, n: n as u8, stated: None }
            })
            .collect();
        self.sorted = false;
        self.ranges.push(Followed {
            id,
            said,
            at,
            len: now.len(),
            part,
            asker,
            sent,
            flip: FLIPS.load(Ordering::Relaxed),
            runs,
            more,
        });
        Some(id)
    }

    /// An announcement `event` of `[from, to)` was queued, its bytes now in
    /// `model` (the heap's from `start`): each followed run whose first
    /// byte it covers and that nothing stated yet is stated by it.
    fn stated(&mut self, from: usize, to: usize, event: Event, model: &[u8], start: usize) {
        if self.index.is_empty() {
            return;
        }
        if !self.sorted {
            self.index.sort_unstable_by_key(|r| r.0);
            self.sorted = true;
        }
        let Follow { ranges, index, .. } = self;
        let (flips, finished) = (FLIPS.load(Ordering::Relaxed), crate::host::finished());
        let first = index.partition_point(|r| r.0 < from);
        for &(at, place, k) in index[first..].iter().take_while(|r| r.0 < to) {
            let range = &mut ranges[place as usize];
            let run = &mut range.runs[usize::from(k)];
            if run.stated.is_some() {
                continue;
            }
            let n = usize::from(run.n).min(to - at);
            run.stated = Some(Stated {
                event,
                landed: finished >= range.sent.number,
                flips: flips.saturating_sub(range.flip),
                same: model[at - start..at - start + n] == run.now[..n],
            });
        }
    }

    /// Flip `now` ([`FLIPS`]): the ranges whose runs are all stated, or
    /// whose [`FOLLOW_FLIPS`] flips have passed, are settled and counted;
    /// the lines of those said in full come back.
    fn flipped(&mut self, now: u64) -> Vec<String> {
        let mut lines = Vec::new();
        let before = self.ranges.len();
        let mut settled = SETTLED.lock().unwrap_or_else(|e| e.into_inner());
        self.ranges.retain(|r| {
            if now < r.flip + FOLLOW_FLIPS && r.runs.iter().any(|run| run.stated.is_none()) {
                return true;
            }
            let key = (r.part, r.flip > r.sent.recorded, r.sent.held);
            let at = match settled.iter().position(|(k, _)| *k == key) {
                Some(at) => at,
                None => {
                    settled.push((key, [0; OUTCOMES]));
                    settled.len() - 1
                }
            };
            settled[at].1[outcome(r.runs.first().and_then(|run| run.stated))] += 1;
            if r.said {
                lines.push(r.line());
            }
            false
        });
        if self.ranges.len() != before {
            self.index.clear();
            for (place, r) in self.ranges.iter().enumerate() {
                for (k, run) in r.runs.iter().enumerate() {
                    self.index.push((run.from, place as u32, k as u8));
                }
            }
            self.sorted = false;
        }
        lines
    }
}

/// The ranges a list being submitted reads in the fed heap (the first
/// address, the bytes, who asked), outside the card's own: title memory now
/// against the model, under the feed's lock (every announcement so far is
/// in the model, and its copy goes ahead of the submission). A range that
/// differs is counted by its reader ([`ReaderKey`]), followed ([`Follow`]),
/// and the first [`reads::SAID_MOST`] apart ones of each part since the
/// last report are said with
/// the list's submission, the runs of differing bytes, and sixteen bytes of
/// both from the first that differs.
#[cfg(feature = "diagnostics")]
fn compare(ranges: &[(u64, u64, Asker)], sent: Sent) {
    let add = |at: usize, n: u64| {
        READS[at].fetch_add(n, Ordering::Relaxed);
    };
    let mut feed = feed();
    let Feed { heap, model, follow, cards_own, regions, .. } = &mut *feed;
    let (Some(heap), Some(model)) = (heap.as_ref(), model.as_ref()) else { return };
    let transient = (TRANSIENT[0].load(Ordering::Relaxed) as usize, TRANSIENT[1].load(Ordering::Relaxed) as usize);
    let late = FLIPS.load(Ordering::Relaxed).saturating_sub(sent.recorded);
    let mut now: Vec<u8> = Vec::new();
    for &(address, len, asker) in ranges {
        let (from, to) = ((address as usize).max(heap.start), (address.saturating_add(len) as usize).min(heap.end));
        if from >= to {
            continue;
        }
        let pieces = outside(from, to, cards_own.as_slice());
        if pieces.iter().map(|&(a, b)| b - a).sum::<usize>() < to - from {
            add(reads::OWN, 1);
        }
        for (a, b) in pieces {
            now.resize(b - a, 0);
            if !crate::safecopy::copy_known(a as *const u8, now.as_mut_ptr(), b - a) && !crate::host::read_title(a as *const u8, &mut now) {
                add(reads::UNREAD, 1);
                continue;
            }
            add(reads::RANGES, 1);
            add(reads::BYTES, (b - a) as u64);
            let went = &model[a - heap.start..b - heap.start];
            if now.as_slice() == went {
                continue;
            }
            // The differing bytes, and their runs (offsets from `a`): the
            // first [`RUNS`] kept, the others counted.
            let mut runs: Vec<(usize, usize)> = Vec::new();
            let (mut differing, mut more, mut end, mut kept) = (0u64, 0u32, None::<usize>, false);
            for (i, _) in now.iter().zip(went).enumerate().filter(|(_, (x, y))| x != y) {
                differing += 1;
                if end.is_some_and(|e| i < e + RUN_GAP) {
                    if kept && let Some(run) = runs.last_mut() {
                        run.1 = i + 1;
                    }
                } else {
                    kept = runs.len() < RUNS;
                    if kept {
                        runs.push((i, i + 1));
                    } else {
                        more += 1;
                    }
                }
                end = Some(i + 1);
            }
            let first = runs.first().map_or(0, |r| r.0);
            let in_transient = (transient.0..transient.1).contains(&a);
            let part = if in_transient {
                "the transient pool"
            } else {
                regions.iter().find(|r| (r.from..r.to).contains(&a)).map_or("elsewhere in the heap", |r| r.name)
            };
            add(reads::DIFFER, 1);
            add(reads::DIFFER_BYTES, differing);
            add(reads::DIFFER_TRANSIENT, u64::from(in_transient));
            {
                let key = (asker, part, sent.queue, sent.held, late > 0);
                let mut by = READS_BY.lock().unwrap_or_else(|e| e.into_inner());
                match by.iter_mut().find(|(k, _)| *k == key) {
                    Some((_, n)) => {
                        n.0 += 1;
                        n.1 += differing;
                    }
                    None => by.push((key, (1, differing))),
                }
            }
            let said = say(a, b, part);
            let id = follow.add(a, &now, part, asker, sent, &runs, more, said);
            if said {
                let hex = |bytes: &[u8]| bytes[first..bytes.len().min(first + 16)].iter().map(|b| format!("{b:02x}")).collect::<String>();
                let places: Vec<String> = runs.iter().map(|&(x, y)| format!("+{x:#x} ({} bytes)", y - x)).collect();
                tracing::warn!(
                    "the fed graphics heap at a list's submission (frame {}, submission {} to the {} queue{}, {late} flips after \
                     its binds were recorded): the {:#x} bytes at {a:#x} in {part} that a {} of {} reads differ from what \
                     went up in {differing} bytes, in {} runs (bytes under {RUN_GAP} apart are one run), the first {}; at \
                     +{first:#x}: went up {}, there now {}; the ask was {len:#x} bytes at {address:#x}; {}",
                    crate::frame::current(),
                    sent.number,
                    queue_words(sent.queue),
                    if sent.held { ", a part held behind a wait and released" } else { "" },
                    b - a,
                    asker.0,
                    program_words(asker.1),
                    runs.len() + more as usize,
                    places.join(", "),
                    hex(went),
                    hex(&now),
                    match id {
                        Some(id) => format!("followed as range {id}"),
                        None => format!("not followed ({FOLLOW_MOST} are)"),
                    },
                );
            }
        }
    }
}

/// A host queue's name for the check's lines.
#[cfg(feature = "diagnostics")]
fn queue_words(queue: usize) -> &'static str {
    if queue == usize::MAX { "unknown" } else { crate::queues::name(queue) }
}

/// The diagnostics report's lines of the check ([`CHECKED`], [`READS`],
/// [`SETTLED`]), per frame.
#[cfg(feature = "diagnostics")]
pub(crate) fn report(frames: f64) {
    if !check_on() {
        return;
    }
    let [flips, bytes, pages, own] = CHECKED.each_ref().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames);
    tracing::debug!(
        "the fed graphics heap's check per frame: {flips:.2} flips checked, {bytes:.0} bytes of title memory differing \
         from what went up, in {pages:.1} pages of 4 KiB, {own:.0} of the bytes in the card's own ranges"
    );
    let r = READS.each_ref().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames);
    let mut by = std::mem::take(&mut *READS_BY.lock().unwrap_or_else(|e| e.into_inner()));
    by.sort_unstable_by_key(|&(_, (ranges, _))| std::cmp::Reverse(ranges));
    let (named, rest) = by.split_at(by.len().min(reads::READERS_SAID));
    let mut readers: Vec<String> = named
        .iter()
        .map(|&(((who, program), part, queue, held, late), (ranges, bytes))| {
            format!(
                "a {who} of {} in {part}, {} queue{}{}: {ranges} ({bytes} bytes)",
                program_words(program),
                queue_words(queue),
                if held { ", released parts" } else { "" },
                if late { ", submitted after a flip since their recording" } else { "" },
            )
        })
        .collect();
    if !rest.is_empty() {
        readers.push(format!(
            "{} other readers: {} ({} bytes)",
            rest.len(),
            rest.iter().map(|(_, (n, _))| n).sum::<u64>(),
            rest.iter().map(|(_, (_, b))| b).sum::<u64>()
        ));
    }
    tracing::debug!(
        "the fed graphics heap's reads at lists' submissions per frame: {:.1} ranges ({:.2} MB) of binds compared with \
         what went up, {:.2} differing ({:.1} bytes), {:.2} of them in the transient pool; not compared: {:.1} asks with \
         no size, {:.1} of what the card writes or of a whole copy, {:.1} wider than {} bytes, {:.2} ranges cut for the \
         card's own memory, {:.2} not readable; differing since the last line, by reader (ranges, not per frame): [{}]; \
         said in full since the start {} (at most {} apart ones of each part between two lines)",
        r[reads::RANGES],
        r[reads::BYTES] / 1e6,
        r[reads::DIFFER],
        r[reads::DIFFER_BYTES],
        r[reads::DIFFER_TRANSIENT],
        r[reads::NO_SIZE],
        r[reads::KIND],
        r[reads::WIDE],
        reads::WIDEST,
        r[reads::OWN],
        r[reads::UNREAD],
        readers.join(", "),
        READS_SAID.lock().unwrap_or_else(|e| e.into_inner()).0.len(),
        reads::SAID_MOST,
    );
    READS_SAID.lock().unwrap_or_else(|e| e.into_inner()).1.clear();
    let settled = std::mem::take(&mut *SETTLED.lock().unwrap_or_else(|e| e.into_inner()));
    let settled: Vec<String> = settled
        .iter()
        .map(|&((part, late, held), n)| {
            format!(
                "{part}, lists submitted {}{}: before their flights landed {}/{}, after and before the next flip {}/{}, by \
                 flip {FOLLOW_FLIPS} {}/{}, not stated {}",
                if late { "after a flip since their recording" } else { "in the frame they were recorded in" },
                if held { ", released parts" } else { "" },
                n[0],
                n[1],
                n[2],
                n[3],
                n[4],
                n[5],
                n[6],
            )
        })
        .collect();
    tracing::debug!(
        "the fed graphics heap's differing ranges settled since the last line (ranges, not per frame), by the first \
         announcement after the submission that covered the first byte of their first run of differing bytes, the \
         same/other bytes as title memory held there at the submission: [{}]; {} differing ranges not followed",
        settled.join("; "),
        UNFOLLOWED.swap(0, Ordering::Relaxed),
    );
}

/// For the frame line, when the heap is fed: per frame, the copies queued
/// and their megabytes by [`Event`], the ranges refused and dropped, and
/// the microseconds announcements held the feed's lock. (What the copy
/// queue was sent, and the submissions put behind it: `crate::host`
/// `copy_line`.)
pub(crate) fn line(frames: f64) {
    let mut c: [u64; 2 * EVENTS + 6] = std::array::from_fn(|i| COUNTS[i].swap(0, Ordering::Relaxed));
    for shard in shards() {
        let mut s = shard.lock().unwrap_or_else(|e| e.into_inner());
        for (sum, n) in c.iter_mut().zip(std::mem::replace(&mut s.counts, [0; 2 * EVENTS + 6])) {
            *sum += n;
        }
    }
    if !made() {
        return;
    }
    let n = |v: u64| v as f64 / frames;
    let mb = |v: u64| v as f64 / 1e6 / frames;
    let e = |event: Event| (n(c[2 * event as usize]), mb(c[2 * event as usize + 1]));
    let [w, f, r, k, t, m, p, i, l] = [
        Event::WriteBack,
        Event::Flip,
        Event::TransientRelease,
        Event::TransientKick,
        Event::TransientRetired,
        Event::Material,
        Event::RecordPool,
        Event::InstanceLists,
        Event::Layer,
    ]
    .map(e);
    tracing::debug!(
        "the fed graphics heap per frame: copies queued (MB) at cache write-backs {:.1} ({:.2}), the frame heaps' flip \
         {:.1} ({:.2}), transient releases {:.1} ({:.2}), transient kicks {:.1} ({:.2}), retired transient pages still held at an \
         enqueue {:.1} ({:.2}), the material constants {:.1} \
         ({:.2}), the record pool {:.1} ({:.2}), views' instance lists {:.1} ({:.2}), writes of ours {:.1} ({:.2}); ranges refused in the card's own \
         memory {:.2} ({:.3} MB), dropped before \
         the card buffer was made {:.2} ({:.3} MB); the feed's lock held by announcements {:.0} microseconds; reads of \
         title memory that faulted {:.2}",
        w.0,
        w.1,
        f.0,
        f.1,
        r.0,
        r.1,
        k.0,
        k.1,
        t.0,
        t.1,
        m.0,
        m.1,
        p.0,
        p.1,
        i.0,
        i.1,
        l.0,
        l.1,
        n(c[REFUSED]),
        mb(c[REFUSED + 1]),
        n(c[DROPPED]),
        mb(c[DROPPED + 1]),
        n(c[HELD_US]),
        n(c[FAULTED]),
    );
    lie_line(frames);
    direct::line(frames);
}

/// How the copies of the sends since the last line lie in the card buffer
/// ([`lie`]): sends, their copies; of the copies, sorted by where they go
/// in their send and each held against the furthest byte those before it
/// reach, those that begin before it, at it (and of these, those whose
/// upload piece also begins where that copy's ends), within [`LIE_NEAR`]
/// bytes behind it and those bytes, within [`LIE_CLOSE`] and those bytes,
/// and further.
static LIE: [AtomicU64; 10] = [const { AtomicU64::new(0) }; 10];
const LIE_NEAR: u64 = 64;
const LIE_CLOSE: u64 = 4096;

/// Counts how the copies of one send lie in the card buffer ([`LIE`]), for
/// what fewer and larger copies could be: copies that touch are one copy
/// if their upload pieces touch as well; copies with a gap between are one
/// only by a copy that writes the gap too.
fn lie(queued: &[Queued]) {
    let mut order: Vec<&Queued> = queued.iter().collect();
    order.sort_unstable_by_key(|q| q.at);
    let mut counts = [0u64; 10];
    (counts[0], counts[1]) = (1, order.len() as u64);
    // The copy before that reaches furthest.
    let mut reach: Option<&Queued> = None;
    for q in order {
        if let Some(r) = reach {
            let end = r.at + r.len;
            match q.at.checked_sub(end) {
                None => counts[2] += 1,
                Some(0) => {
                    counts[3] += 1;
                    counts[4] += u64::from(q.buffer == r.buffer && q.offset == r.offset + r.len);
                }
                Some(gap) if gap <= LIE_NEAR => (counts[5], counts[6]) = (counts[5] + 1, counts[6] + gap),
                Some(gap) if gap <= LIE_CLOSE => (counts[7], counts[8]) = (counts[7] + 1, counts[8] + gap),
                Some(_) => counts[9] += 1,
            }
            if q.at + q.len <= end {
                continue;
            }
        }
        reach = Some(q);
    }
    for (sum, n) in LIE.iter().zip(counts) {
        sum.fetch_add(n, Ordering::Relaxed);
    }
}

/// Behind [`line`], where sends were counted ([`lie`]).
fn lie_line(frames: f64) {
    let c = LIE.each_ref().map(|c| c.swap(0, Ordering::Relaxed) as f64 / frames);
    if c[0] == 0.0 {
        return;
    }
    tracing::info!(
        "the fed graphics heap's copies by where they lie (LARP_CARD_TIMES), per frame: {:.1} sends of {:.1} copies; sorted by where they go in their send, each against the furthest byte those before it reach: {:.1} begin          before it, {:.1} at it ({:.1} of them with their upload pieces touching too), {:.1} within {LIE_NEAR} bytes          behind it ({:.0} bytes between), {:.1} within {LIE_CLOSE} ({:.1} KB between), {:.1} further; the first of          each send and those further make {:.1} blocks",
        c[0],
        c[1],
        c[2],
        c[3],
        c[4],
        c[5],
        c[6],
        c[7],
        c[8] / 1e3,
        c[9],
        c[0] + c[9],
    );
}

/// Whether copies wait for a submission ([`send`]).
pub(crate) fn queued() -> bool {
    QUEUED.load(Ordering::Acquire)
}

/// Invokes `on_taken(arena)` once per original staging cut represented by
/// `queued` (accounting for coalesced [`Queued::pieces`]).
fn take_queued_pieces<T>(
    queued: &[T],
    mut arena_and_pieces: impl FnMut(&T) -> (Option<usize>, u32),
    mut on_taken: impl FnMut(Option<usize>),
) {
    for q in queued {
        let (arena, pieces) = arena_and_pieces(q);
        for _ in 0..pieces {
            on_taken(arena);
        }
    }
}

/// Sends the queued heap bytes ahead of submission `number`. Staging cuts
/// remain alive until that submission finishes on its own queue.
pub(crate) fn send(number: u64, send: impl FnOnce(&[CopyUp<&ID3D12Resource>])) {
    if !QUEUED.load(Ordering::Acquire) {
        return;
    }
    thread_local! {
        static SPARE: std::cell::RefCell<Vec<Queued>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let drain_part = crate::submitzones::part(crate::submitzones::Part::HeapDrain);
    let mut queued = SPARE.take();
    let mut made = None;
    let (mut guard, held) = loop {
        let mut guard = feed();
        let held = std::time::Instant::now();
        let Err(want) = guard.flush_pending(&mut made) else {
            break (guard, held);
        };
        drop(guard);
        count(HELD_US, held.elapsed().as_micros() as u64);
        drop(made.take());
        match want.make() {
            Some(upload) => made = Some(upload),
            None => {
                no_upload_memory();
                // Leave the unflushed writes buffered for the next drain.
                let guard = feed();
                break (guard, std::time::Instant::now());
            }
        }
    };
    let mut sc = SUBMIT_COALESCE.lock().unwrap_or_else(|e| e.into_inner());
    QUEUED.store(!guard.pending_small.is_empty(), Ordering::Release);
    std::mem::swap(&mut queued, &mut guard.queued);
    take_queued_pieces(&queued, |q| (q.arena, q.pieces), |arena| guard.staging.taken(arena, number));
    let (generation, small_min, small_max) = take_all(number, &mut queued, &mut sc);
    if guard.direct != 0 && !queued.is_empty() {
        // Record pre-existing large queued copies before `batch_copies` so
        // sharded direct routing sees stripes already claimed by this submission,
        // and both sharded and single-lock routes update `LAST_SEND`.
        direct::copies_issued(queued.iter().map(|q| (q.at, q.len)), number);
    }
    let heap_info = (!queued.is_empty() || !sc.writes.is_empty()).then(|| {
        let heap = guard.heap.as_ref().expect("queued copies have a fed heap");
        // The partition below keeps every write conflicting with a queued
        // copy on the staged path. Only earlier submissions can still be
        // reading the remaining writes when the GPU has not retired.
        let mapped = (guard.direct != 0 && !sc.writes.is_empty())
            .then(|| direct::batch_copies(!guard.pending_small.is_empty()))
            .flatten()
            .map(|copies| (guard.direct, heap.end - heap.start, copies));
        if guard.direct != 0 && use_shards() {
            let queued_bytes = queued.iter().map(|q| q.len).sum::<u64>();
            if mapped.is_none() {
                let scratch_bytes = sc.scratch_pool.iter().map(|s| s.len() as u64).sum::<u64>();
                direct::staged(sc.writes.len(), scratch_bytes, false);
            }
            direct::staged(queued.len(), queued_bytes, true);
        }
        (heap.start, heap.shadow.buffer.clone(), mapped)
    });
    drop(guard);
    count(HELD_US, held.elapsed().as_micros() as u64);
    drop(drain_part);
    let Some((heap_start, buffer, mapped)) = heap_info else {
        drop(sc);
        drop(made);
        writers_done(generation);
        SPARE.set(queued);
        return;
    };
    if !sc.writes.is_empty() {
        let _part = crate::submitzones::part(crate::submitzones::Part::HeapPack);
        let own_gen = CARDS_OWN_GEN.load(Ordering::Acquire);
        if sc.cards_own_gen != own_gen {
            sc.cards_own = CARDS_OWN.read().unwrap_or_else(|e| e.into_inner()).clone();
            sc.cards_own_gen = own_gen;
        }
        let deferred_slot = shards().len() as u8;
        let SubmitCoalescer {
            staging,
            writes,
            overlap_writes,
            scratch_pool,
            deferred_writes,
            deferred_scratch,
            blocks,
            overlap,
            skip_ranges,
            conflict_spans,
            conflict_seqs,
            cards_own,
            ..
        } = &mut *sc;
        let cards_own_slice: &[(usize, usize)] = cards_own.as_deref().map_or(&[], Vec::as_slice);
        let max_gap = if cards_own_slice.is_empty() { 0 } else { coalesce_gap() };
        partition_overlapping_small_writes(&queued, writes, small_min, small_max, overlap_writes, conflict_spans, conflict_seqs);
        if !writes.is_empty() {
            // Merge `cards_own`, all large `queued` spans, and any `overlap_writes`
            // spans into non-bridgeable barriers so every clean small write gets
            // full `COALESCE_GAP` coalescing in one pass without ever crossing a
            // large or overlapping write.
            let barriers: &[(usize, usize)] = if max_gap == 0 || (queued.is_empty() && overlap_writes.is_empty()) {
                cards_own_slice
            } else {
                build_skip_ranges(cards_own_slice, heap_start, &queued, overlap_writes, skip_ranges);
                skip_ranges.as_slice()
            };
            if let Some(unflushed) = flush_sharded_batch(
                writes,
                scratch_pool,
                heap_start,
                barriers,
                max_gap,
                number,
                staging,
                mapped,
                blocks,
                overlap,
                &mut queued,
                &mut made,
            ) {
                deferred_writes.extend_from_slice(&writes[unflushed..]);
            }
        }
        if !overlap_writes.is_empty() {
            if mapped.is_some() {
                let bytes = overlap_writes.iter().map(|w| u64::from(w.len)).sum();
                direct::staged(overlap_writes.len(), bytes, true);
            }
            // Only the rare small writes that literally overlap a large write
            // are epoch-partitioned around conflicting `q.seq`s with `max_gap = 0`.
            overlap_writes.sort_unstable_by_key(|w| w.seq);
            let mut cursor = 0usize;
            let mut deferred_tail = false;
            for &boundary in conflict_seqs.iter() {
                let split = cursor + overlap_writes[cursor..].partition_point(|w| w.seq < boundary);
                if split > cursor {
                    if let Some(unflushed) = flush_sharded_batch(
                        &mut overlap_writes[cursor..split],
                        scratch_pool,
                        heap_start,
                        cards_own_slice,
                        0,
                        number,
                        staging,
                        None,
                        blocks,
                        overlap,
                        &mut queued,
                        &mut made,
                    ) {
                        deferred_writes.extend_from_slice(&overlap_writes[cursor + unflushed..]);
                        deferred_tail = true;
                        break;
                    }
                }
                cursor = split;
            }
            if !deferred_tail && cursor < overlap_writes.len() {
                if let Some(unflushed) = flush_sharded_batch(
                    &mut overlap_writes[cursor..],
                    scratch_pool,
                    heap_start,
                    cards_own_slice,
                    0,
                    number,
                    staging,
                    None,
                    blocks,
                    overlap,
                    &mut queued,
                    &mut made,
                ) {
                    deferred_writes.extend_from_slice(&overlap_writes[cursor + unflushed..]);
                }
            }
            queued.sort_unstable_by_key(|q| q.seq);
            overlap_writes.clear();
        }
        writes.clear();
        if !deferred_writes.is_empty() {
            std::mem::swap(writes, deferred_writes);
            defer_unflushed_writes(
                writes, queued.iter().map(|q| (q.seq, q.at, q.len)), scratch_pool,
                deferred_slot, deferred_writes, deferred_scratch,
            );
            writes.clear();
            if !deferred_writes.is_empty() {
                DIRTY_DEFERRED.fetch_add(deferred_writes.len() as u64, Ordering::Relaxed);
                QUEUED.store(true, Ordering::Release);
            }
        }
        for buf in scratch_pool.iter_mut() {
            buf.clear();
        }
        conflict_seqs.clear();
        sc.trim_scratch(crate::pressure::pressed());
    }
    drop(sc);
    drop(made);
    writers_done(generation);
    if queued.is_empty() {
        if crate::pressure::pressed() || queued.capacity() > 2048 {
            queued = Vec::new();
        }
        SPARE.set(queued);
        return;
    }
    if direct::in_use() {
        direct::copies_issued(queued.iter().map(|q| (q.at, q.len)), number);
    }
    if crate::cardzones::times() {
        lie(&queued);
    }
    let copy_part = crate::submitzones::part(crate::submitzones::Part::HeapCopy);
    const STACK_COPIES: usize = 64;
    if queued.len() <= STACK_COPIES {
        const { assert!(!std::mem::needs_drop::<CopyUp<&ID3D12Resource>>()); }
        let mut stack = [const { std::mem::MaybeUninit::<CopyUp<&ID3D12Resource>>::uninit() }; STACK_COPIES];
        for (dst, q) in stack.iter_mut().zip(queued.iter()) {
            dst.write(CopyUp {
                class: CopyClass::Heap,
                to: &buffer,
                from: &q.buffer,
                offset: q.offset,
                at: q.at,
                len: q.len,
            });
        }
        // SAFETY: the first `queued.len()` entries were just initialized, and
        // `CopyUp<&ID3D12Resource>` has no drop glue.
        let copies = unsafe {
            std::slice::from_raw_parts(stack.as_ptr().cast::<CopyUp<&ID3D12Resource>>(), queued.len())
        };
        send(copies);
    } else {
        let copies: Vec<_> = queued
            .iter()
            .map(|q| CopyUp {
                class: CopyClass::Heap,
                to: &buffer,
                from: &q.buffer,
                offset: q.offset,
                at: q.at,
                len: q.len,
            })
            .collect();
        send(&copies);
    }
    drop(copy_part);
    // A buffer of its own is kept until this submission has finished (its
    // queue ran behind the copy); an arena's piece by its arena.
    for q in queued.drain(..) {
        if q.arena.is_none() {
            crate::host::retire(q.buffer);
        }
    }
    if crate::pressure::pressed() || queued.capacity() > 2048 {
        queued = Vec::new();
    }
    SPARE.set(queued);
}

#[cfg(test)]
mod staged_tests {
    use super::staged_offset;

    #[test]
    fn last_staged_upload_absorbs_overwrites_and_adjacent_bytes_without_crossing_gaps() {
        assert_eq!(staged_offset(100, 23, 32, 105, 4), Some(5));
        assert_eq!(staged_offset(100, 23, 32, 118, 14), Some(18));
        assert_eq!(staged_offset(100, 23, 32, 123, 9), Some(23));
        assert_eq!(staged_offset(100, 23, 32, 124, 1), None);
        assert_eq!(staged_offset(100, 23, 32, 123, 10), None);
        assert_eq!(staged_offset(100, 23, 32, 99, 8), None);
        assert_eq!(staged_offset(100, 23, 23, 123, 1), None);
        assert_eq!(staged_offset(100, 23, 23, 120, 3), Some(20));
    }
}

#[cfg(test)]
pub(crate) fn bench_native_mapped(host: &crate::host::Host) {
    use crate::hostmem::Pool;
    use windows::Win32::Graphics::Direct3D12::D3D12_RANGE;

    const UPPER: usize = 128 << 10;
    const BYTES: usize = 4096;
    assert!(host.card_mapped_supported());
    let start = std::time::Instant::now();
    let (buffer, heap, base) =
        host.uav_buffer_in_mapped_heap(Pool::FedHeap, 174 << 20).expect("field-sized mapped local heap");
    let mut props = windows::Win32::Graphics::Direct3D12::D3D12_HEAP_PROPERTIES::default();
    unsafe { buffer.GetHeapProperties(Some(&mut props), None) }.unwrap();
    assert_eq!(props.Type, windows::Win32::Graphics::Direct3D12::D3D12_HEAP_TYPE_GPU_UPLOAD);
    println!("mapped local UAV 174 MiB create/map {:.2} ms", start.elapsed().as_secs_f64() * 1e3);

    let scratch = [vec![0x11; BYTES], vec![0x88; BYTES]];
    let mut staging = Staging::new("mapped native fixture", uploads_made);
    let mut blocks = Vec::new();
    let mut overlap = OverlapScratch::new();
    let mut queued = Vec::new();
    let mut made = None;
    let mut duration = [std::time::Duration::ZERO; 2];
    for _ in 0..32 {
        for direct in [false, true, true, false] {
            let mut writes = [
                ShardedSmallWrite { at: 0, seq: 1, scratch_off: 0, len: BYTES as u16, shard: 0 },
                ShardedSmallWrite { at: UPPER as u64, seq: 2, scratch_off: 0, len: BYTES as u16, shard: 1 },
            ];
            queued.clear();
            let mapping = direct.then_some((base as usize, 174 << 20, direct::bench_early_copy()));
            let start = std::time::Instant::now();
            flush_sharded_batch(&mut writes, &scratch, 0, &[], 0, 2, &mut staging,
                mapping, &mut blocks, &mut overlap, &mut queued, &mut made);
            duration[usize::from(direct)] += start.elapsed();
            assert_eq!(queued.len(), if direct { 1 } else { 2 });
            assert_eq!(queued[0].at, 0);
        }
    }
    // End with a mixed drain, then execute its staged piece and read the
    // staged and direct stripes back from the GPU-visible buffer.
    queued.clear();
    let mut writes = [
        ShardedSmallWrite { at: 0, seq: 1, scratch_off: 0, len: BYTES as u16, shard: 0 },
        ShardedSmallWrite { at: UPPER as u64, seq: 2, scratch_off: 0, len: BYTES as u16, shard: 1 },
    ];
    flush_sharded_batch(&mut writes, &scratch, 0, &[], 0, 2, &mut staging,
        Some((base as usize, 174 << 20, direct::bench_early_copy())),
        &mut blocks, &mut overlap, &mut queued, &mut made);
    let copy = host.new_list().unwrap();
    // SAFETY: live buffers with checked offsets and a fresh recording.
    unsafe { copy.list.CopyBufferRegion(&buffer, 0, &queued[0].buffer, queued[0].offset, BYTES as u64) };
    copy.note_gpu_work();
    copy.close();
    host.execute(&[&copy]);
    let readback = host.read_back_buffer(Pool::FedHeap, (BYTES * 2) as u64).unwrap();
    let read = host.new_list().unwrap();
    unsafe {
        read.list.CopyBufferRegion(&readback, 0, &buffer, 0, BYTES as u64);
        read.list.CopyBufferRegion(&readback, BYTES as u64, &buffer, UPPER as u64, BYTES as u64);
    }
    read.note_gpu_work();
    read.close();
    host.execute(&[&read]);
    let mut bytes: *mut std::ffi::c_void = std::ptr::null_mut();
    let span = D3D12_RANGE { Begin: 0, End: 2 * BYTES };
    unsafe {
        readback.Map(0, Some(&span), Some(&mut bytes)).unwrap();
        let got = std::slice::from_raw_parts(bytes.cast::<u8>(), 2 * BYTES);
        assert_eq!(&got[..BYTES], &scratch[0]);
        assert_eq!(&got[BYTES..], &scratch[1]);
        readback.Unmap(0, Some(&D3D12_RANGE::default()));
        buffer.Unmap(0, None);
    }
    drop(buffer);
    drop(heap);
    println!("two stripes, staged copies 2 -> 1, pack_us {:.2} -> {:.2}, exact bytes={}",
        duration[0].as_secs_f64() * 1e6 / 64.0, duration[1].as_secs_f64() * 1e6 / 64.0, BYTES * 2);
}

#[cfg(test)]
mod coalesce_tests {
    use super::*;

    #[test]
    fn mapped_batch_preserves_scratch_order_and_skips_card_bytes() {
        // Two independent producers publish out of order. Newer partial
        // overlaps must win even when the older write sorts behind them.
        let scratch = [vec![0x11; 8], vec![0x22; 8]];
        let mut writes = [
            ShardedSmallWrite { at: 1, seq: 4, scratch_off: 0, len: 4, shard: 1 },
            ShardedSmallWrite { at: 9, seq: 3, scratch_off: 4, len: 4, shard: 1 },
            ShardedSmallWrite { at: 3, seq: 2, scratch_off: 0, len: 4, shard: 0 },
        ];
        let mut mapped = [0xa5u8; 14];
        let mut queued = Vec::new();
        let mut staging = Staging::new("mapped test", |_, _| panic!("unexpected staging"));
        flush_sharded_batch(
            &mut writes, &scratch, 0, &[(7, 9)], 16, 1, &mut staging,
            Some((mapped.as_mut_ptr() as usize, mapped.len(), direct::no_batch_copies())),
            &mut Vec::new(), &mut OverlapScratch::new(), &mut queued, &mut None,
        );
        assert!(queued.is_empty());
        assert_eq!(mapped, [0xa5, 34, 34, 34, 34, 17, 17, 0xa5, 0xa5, 34, 34, 34, 34, 0xa5]);
    }

    #[test]
    fn coalesces_overlapping_touching_and_nearby_outside_cards_own() {
        let heap_start = 0x1000_0000usize;
        let cards_own = vec![(heap_start + 500, heap_start + 600)];
        let mut writes = vec![
            SmallWrite { at: 0, scratch_off: 0, len: 64 },
            // Overlaps first write (later scratch_off wins)
            SmallWrite { at: 32, scratch_off: 64, len: 64 },
            // Gap of 128 bytes (<= 512, outside cards_own) -> merges
            SmallWrite { at: 224, scratch_off: 128, len: 64 },
            // Gap crosses cards_own [500, 600) -> MUST NOT merge
            SmallWrite { at: 620, scratch_off: 192, len: 32 },
            // Touching [620, 652) -> merges
            SmallWrite { at: 652, scratch_off: 224, len: 32 },
            // Gap > 512 -> separate block
            SmallWrite { at: 2000, scratch_off: 256, len: 16 },
        ];
        let mut blocks = Vec::new();
        coalesce_spans_into(&mut writes, heap_start, &cards_own, 512, MAX_SPAN_BYTES, MAX_BRIDGED_GAP_BYTES, &mut blocks);
        assert_eq!(blocks.len(), 3);
        assert_eq!((blocks[0].start, blocks[0].end, blocks[0].has_overlap), (0, 288, true));
        assert_eq!(
            writes[blocks[0].first..blocks[0].first + blocks[0].count]
                .iter()
                .map(|w| w.scratch_off)
                .collect::<Vec<_>>(),
            vec![0, 64, 128]
        );
        assert_eq!((blocks[1].start, blocks[1].end, blocks[1].has_overlap), (620, 684, false));
        assert_eq!(
            writes[blocks[1].first..blocks[1].first + blocks[1].count]
                .iter()
                .map(|w| w.scratch_off)
                .collect::<Vec<_>>(),
            vec![192, 224]
        );
        assert_eq!((blocks[2].start, blocks[2].end, blocks[2].has_overlap), (2000, 2016, false));
    }

    #[test]
    fn upload_writes_each_final_byte_once_across_split_overlap_blocks() {
        let title: Vec<u8> = (0..40).collect();
        let scratch: Vec<u8> = (100..142).collect();
        let mut writes = [
            SmallWrite { at: 4, scratch_off: 0, len: 16 },
            SmallWrite { at: 8, scratch_off: 16, len: 4 },
            SmallWrite { at: 31, scratch_off: 20, len: 10 },
            SmallWrite { at: 26, scratch_off: 30, len: 12 },
        ];
        let mut want = title.clone();
        for w in writes {
            let src = w.scratch_off as usize;
            let dst = w.at as usize;
            let len = w.len as usize;
            let end = (dst + len).min(want.len());
            want[dst..end].copy_from_slice(&scratch[src..src + end - dst]);
        }
        let mut actual = [0u8; 40];
        let mut active = BinaryHeap::new();
        writes.sort_unstable_by_key(|w| (w.at, w.order_key()));
        for span in [0..10, 10..34, 34..40] {
            let mut cursor = span.start;
            let end = span.end;
            winning_runs(span, &writes, &mut active, |run, winner| {
                assert_eq!(run.start, cursor);
                cursor = run.end;
                let len = (run.end - run.start) as usize;
                let src = match winner {
                    Some(w) => {
                        let at = w.scratch_off as usize + (run.start - w.at) as usize;
                        &scratch[at..at + len]
                    }
                    None => &title[run.start as usize..run.end as usize],
                };
                actual[run.start as usize..run.end as usize].copy_from_slice(src);
            });
            assert_eq!(cursor, end);
        }
        assert_eq!(actual.as_slice(), want);

        let mut same_range = [
            SmallWrite { at: 4, scratch_off: 0, len: 4 },
            SmallWrite { at: 4, scratch_off: 16, len: 4 },
        ];
        let block = CoalescedBlock {
            start: 4, end: 8, first: 0, count: 2, snapshot_bytes: 8, has_overlap: true,
        };
        let mut output = [0; 4];
        // SAFETY: the output is a live four-byte mapping stand-in and both
        // snapshots fully cover it. There are no gaps to read from the heap.
        unsafe {
            write_overlapping_block(
                &block, &mut same_range, &mut OverlapScratch::new(),
                |w| {
                    let at = w.scratch_off as usize;
                    &scratch[at..at + w.len as usize]
                },
                0, output.as_mut_ptr(),
            );
        }
        assert_eq!(output, scratch[16..20]);
    }

    #[test]
    fn assemble_block_replays_snapshots_chronologically_and_bridges_gaps() {
        let heap_start = 0x2000_0000usize;
        // Simulated CPU title memory (mutated after snapshots to prove snapshot isolation).
        let mut title_mem = vec![0xAAu8; 64];
        // cards_own covers [40, 48): must never be bridged or read.
        let cards_own = vec![(heap_start + 40, heap_start + 48)];
        let mut scratch = Vec::new();
        let mut push_write = |at: u64, bytes: &[u8]| -> SmallWrite {
            let off = scratch.len() as u32;
            scratch.extend_from_slice(bytes);
            SmallWrite { at, scratch_off: off, len: bytes.len() as u32 }
        };
        // 0: [0..8) = 0x11
        let w0 = push_write(0, &[0x11; 8]);
        // 1: [4..12) = 0x22 (overlaps w0 on [4..8), must win)
        let w1 = push_write(4, &[0x22; 8]);
        // gap [12..20) in CPU title_mem = 0x77 (outside cards_own)
        title_mem[12..20].fill(0x77);
        // 2: [20..28) = 0x33
        let w2 = push_write(20, &[0x33; 8]);
        // 3: late write landing inside the gap [14..18) = 0x44 (must override gap read!)
        let w3 = push_write(14, &[0x44; 4]);
        // Touching write [28..32) = 0x55
        let w4 = push_write(28, &[0x55; 4]);
        // Separate write after cards_own [50..54) = 0x66
        let w5 = push_write(50, &[0x66; 4]);

        // Mutate title_mem at snapshotted offsets to prove snapshots (not live memory) win.
        title_mem[0..12].fill(0xEE);
        title_mem[14..18].fill(0xEE);
        title_mem[20..32].fill(0xEE);

        let mut writes = vec![w0, w1, w2, w3, w4, w5];
        let mut blocks = Vec::new();
        coalesce_spans_into(&mut writes, heap_start, &cards_own, 64, MAX_SPAN_BYTES, MAX_BRIDGED_GAP_BYTES, &mut blocks);
        assert_eq!(blocks.len(), 2, "cards_own must split the two blocks");
        assert_eq!((blocks[0].start, blocks[0].end), (0, 32));
        assert_eq!((blocks[1].start, blocks[1].end), (50, 54));

        let mut out = Vec::new();
        let mut gap_reads = Vec::new();
        let group = &mut writes[blocks[0].first..blocks[0].first + blocks[0].count];
        assemble_block(blocks[0].start, blocks[0].end, group, &scratch, &mut out, |at, dst| {
            gap_reads.push((at, at + dst.len() as u64));
            dst.copy_from_slice(&title_mem[at as usize..at as usize + dst.len()]);
        });
        // Only uncovered gaps [12..14) and [18..20) are read from title_mem (never [40..48)).
        assert_eq!(gap_reads, vec![(12, 14), (18, 20)]);
        let mut expected = Vec::new();
        expected.extend_from_slice(&[0x11; 4]); // [0..4)
        expected.extend_from_slice(&[0x22; 8]); // [4..12) w1 overwrote w0 on [4..8)
        expected.extend_from_slice(&[0x77; 2]); // [12..14) bridged gap from title_mem
        expected.extend_from_slice(&[0x44; 4]); // [14..18) w3 snapshot wins over title_mem
        expected.extend_from_slice(&[0x77; 2]); // [18..20) bridged gap from title_mem
        expected.extend_from_slice(&[0x33; 8]); // [20..28) w2
        expected.extend_from_slice(&[0x55; 4]); // [28..32) w4 touching
        assert_eq!(out, expected);
    }

    #[test]
    fn caps_coalesced_span_and_total_bridged_gap_budget() {
        let heap_start = 0x3000_0000usize;
        // 2,000 sparse 1-byte writes separated by COALESCE_GAP (512 B):
        // without caps this would amplify 2 KiB of scratch into a ~1 MiB single span!
        let mut writes: Vec<SmallWrite> = (0..2000u32)
            .map(|i| SmallWrite { at: u64::from(i) * (COALESCE_GAP + 1), scratch_off: i, len: 1 })
            .collect();
        let max_span = 64 << 10;
        let max_total_gap = 128 << 10;
        let mut blocks = Vec::new();
        coalesce_spans_into(&mut writes, heap_start, &[], COALESCE_GAP, max_span, max_total_gap, &mut blocks);
        let mut total_gap = 0u64;
        for b in &blocks {
            assert!(b.end - b.start <= max_span, "span {} exceeded cap {}", b.end - b.start, max_span);
            let group = &writes[b.first..b.first + b.count];
            let payload: u64 = group.iter().map(|w| u64::from(w.len)).sum();
            total_gap += (b.end - b.start).saturating_sub(payload);
        }
        assert!(total_gap <= max_total_gap, "total bridged gap {total_gap} exceeded budget {max_total_gap}");
        assert!(blocks.len() > 2, "sparse writes must split once span/gap caps are hit");
    }

    #[test]
    fn retry_after_partial_flush_preserves_chronological_order() {
        let heap_start = 0x4000_0000usize;
        let mut scratch = Vec::new();
        let mut pending = Vec::new();
        let push = |pending: &mut Vec<SmallWrite>, scratch: &mut Vec<u8>, at: u64, bytes: &[u8]| {
            let off = scratch.len() as u32;
            scratch.extend_from_slice(bytes);
            pending.push(SmallWrite { at, scratch_off: off, len: bytes.len() as u32 });
        };
        // 3 early blocks that will "flush" before Err(want)
        push(&mut pending, &mut scratch, 0, &[0x01; 16]);
        push(&mut pending, &mut scratch, 2000, &[0x02; 16]);
        push(&mut pending, &mut scratch, 4000, &[0x03; 16]);
        // 2 later blocks that stay pending after Err(want)
        push(&mut pending, &mut scratch, 10_000, &[0xAA; 16]);
        push(&mut pending, &mut scratch, 20_000, &[0xBB; 16]);

        let mut blocks = Vec::new();
        coalesce_spans_into(&mut pending, heap_start, &[], 0, MAX_SPAN_BYTES, MAX_BRIDGED_GAP_BYTES, &mut blocks);
        assert_eq!(blocks.len(), 5);
        // Simulate Err(want) on block index 3: keep remaining tail [3..].
        retain_unflushed_writes(&mut pending, blocks[3].first, blocks[3].start);
        assert_eq!(pending.len(), 2);

        // While the Feed lock is dropped for want.make(), another thread writes
        // newer bytes overlapping the pending write at 10_000.
        push(&mut pending, &mut scratch, 10_000, &[0xCC; 16]);

        coalesce_spans_into(&mut pending, heap_start, &[], 0, MAX_SPAN_BYTES, MAX_BRIDGED_GAP_BYTES, &mut blocks);
        assert_eq!(blocks.len(), 2);
        assert_eq!((blocks[0].start, blocks[0].end, blocks[0].has_overlap), (10_000, 10_016, true));

        let mut out = Vec::new();
        let group = &mut pending[blocks[0].first..blocks[0].first + blocks[0].count];
        assemble_block(blocks[0].start, blocks[0].end, group, &scratch, &mut out, |_, _| unreachable!());
        assert_eq!(out, vec![0xCCu8; 16], "newer write arriving during retry must beat older pending snapshot");
    }

    #[test]
    fn overlapping_writes_across_max_span_boundary_keep_last_writer_wins() {
        let heap_start = 0x5000_0000usize;
        let max_span = 128u64;
        let mut scratch = Vec::new();
        let mut push = |at: u64, bytes: &[u8]| -> SmallWrite {
            let off = scratch.len() as u32;
            scratch.extend_from_slice(bytes);
            SmallWrite { at, scratch_off: off, len: bytes.len() as u32 }
        };
        // Older write straddling the max_span boundary [104..144) = 0x11
        let w_old = push(104, &[0x11; 40]);
        // Leading write [0..96) = 0x22
        let w_head = push(0, &[0x22; 96]);
        // Newer write [96..120) = 0x99 (touching w_head, overlapping w_old on [104..120))
        let w_new = push(96, &[0x99; 24]);

        let mut writes = vec![w_old, w_head, w_new];
        let mut blocks = Vec::new();
        coalesce_spans_into(&mut writes, heap_start, &[], 0, max_span, MAX_BRIDGED_GAP_BYTES, &mut blocks);

        // Emitted blocks must be strictly disjoint so copy_runs never reorders overlaps.
        for pair in blocks.windows(2) {
            assert!(pair[0].end <= pair[1].start, "emitted blocks overlapped: {:?} vs {:?}", pair[0], pair[1]);
        }

        // Apply all blocks sequentially to a simulated GPU buffer and verify byte-for-byte result.
        let mut gpu = vec![0u8; 160];
        let mut out = Vec::new();
        for b in &blocks {
            let group = &mut writes[b.first..b.first + b.count];
            assemble_block(b.start, b.end, group, &scratch, &mut out, |_, _| unreachable!());
            gpu[b.start as usize..b.end as usize].copy_from_slice(&out);
        }
        assert_eq!(&gpu[0..96], &[0x22; 96]);
        assert_eq!(&gpu[96..120], &[0x99; 24], "newer write must win over older write on [104..120)");
        assert_eq!(&gpu[120..144], &[0x11; 24]);

        let next = blocks.iter().find(|block| block.start == 128).unwrap();
        retain_unflushed_writes(&mut writes, next.first, next.start);
        compact_pending_writes(&mut writes, &mut scratch);
        assert_eq!(writes, [SmallWrite { at: 128, scratch_off: 0, len: 16 }]);
        assert_eq!(scratch, [0x11; 16]);
    }

    #[test]
    fn zero_max_gap_merges_only_overlapping_and_touching() {
        let heap_start = 0x6000_0000usize;
        let mut writes = vec![
            SmallWrite { at: 0, scratch_off: 0, len: 32 },
            SmallWrite { at: 16, scratch_off: 32, len: 32 },  // overlaps -> merges
            SmallWrite { at: 48, scratch_off: 64, len: 16 },  // touching -> merges
            SmallWrite { at: 65, scratch_off: 80, len: 16 },  // 1-byte gap -> MUST NOT merge when max_gap == 0
        ];
        let mut blocks = Vec::new();
        coalesce_spans_into(&mut writes, heap_start, &[], 0, MAX_SPAN_BYTES, MAX_BRIDGED_GAP_BYTES, &mut blocks);
        assert_eq!(blocks.len(), 2);
        assert_eq!((blocks[0].start, blocks[0].end, blocks[0].has_overlap), (0, 64, true));
        assert_eq!((blocks[1].start, blocks[1].end, blocks[1].has_overlap), (65, 81, false));
    }

    #[test]
    fn compact_pending_reclaims_flushed_scratch_and_preserves_order() {
        let mut scratch = Vec::new();
        scratch.extend_from_slice(&[0xFF; 100]); // dead flushed bytes [0..100)
        let off1 = scratch.len() as u32;
        scratch.extend_from_slice(&[0x11; 8]);
        scratch.extend_from_slice(&[0xEE; 50]); // dead flushed bytes
        let off2 = scratch.len() as u32;
        scratch.extend_from_slice(&[0x22; 12]);

        // Unsorted by scratch_off (e.g. after coalesce_spans_into sorted by `at`)
        let mut pending = vec![
            SmallWrite { at: 10, scratch_off: off2, len: 12 },
            SmallWrite { at: 500, scratch_off: off1, len: 8 },
        ];
        compact_pending_writes(&mut pending, &mut scratch);
        assert_eq!(scratch.len(), 20);
        assert_eq!(pending[0], SmallWrite { at: 500, scratch_off: 0, len: 8 });
        assert_eq!(pending[1], SmallWrite { at: 10, scratch_off: 8, len: 12 });
        assert_eq!(&scratch[0..8], &[0x11; 8]);
        assert_eq!(&scratch[8..20], &[0x22; 12]);
    }

    #[test]
    fn pending_conflicts_skips_disjoint_large_writes_and_catches_overlap_or_gap() {
        let pending = vec![
            SmallWrite { at: 1000, scratch_off: 0, len: 64 },
            SmallWrite { at: 5000, scratch_off: 64, len: 32 },
        ];
        // Far away in both directions -> no flush needed (O(1) envelope skip)
        assert!(!pending_conflicts(&pending, 1000, 5032, 20_000, 30_000, 512));
        assert!(!pending_conflicts(&pending, 1000, 5032, 0, 400, 512));
        // Strictly outside pad (1064 + 512 = 1576) -> no conflict
        assert!(!pending_conflicts(&pending, 1000, 5032, 1576, 4488, 512));
        // Within pad of [1000, 1064) -> conflict
        assert!(pending_conflicts(&pending, 1000, 5032, 1500, 4000, 512));
        // Direct overlap with [5000, 5032) even with pad == 0 -> conflict
        assert!(pending_conflicts(&pending, 1000, 5032, 5016, 12_000, 0));
    }

    #[test]
    fn long_overlap_chain_stays_within_max_span_and_preserves_order() {
        let heap_start = 0x7000_0000usize;
        let max_span = 128u64;
        let mut scratch = Vec::new();
        let mut writes = Vec::new();
        let mut expected = vec![0u8; 512];

        // Build an overlapping staircase [0..448) > 3 * max_span, then add an
        // older write straddling a split boundary followed by a newer override.
        for i in 0..27u64 {
            let at = i * 16;
            let val = (i as u8).wrapping_add(1);
            let bytes = [val; 32];
            let off = scratch.len() as u32;
            scratch.extend_from_slice(&bytes);
            writes.push(SmallWrite { at, scratch_off: off, len: 32 });
            expected[at as usize..at as usize + 32].fill(val);
        }
        // Newer write straddling the 128-byte and 256-byte boundaries ([120..264)).
        let override_bytes = [0xFEu8; 144];
        let off = scratch.len() as u32;
        scratch.extend_from_slice(&override_bytes);
        writes.push(SmallWrite { at: 120, scratch_off: off, len: 144 });
        expected[120..264].fill(0xFE);

        let mut blocks = Vec::new();
        coalesce_spans_into(&mut writes, heap_start, &[], 0, max_span, MAX_BRIDGED_GAP_BYTES, &mut blocks);
        assert!(blocks.len() >= 4, "long overlap chain must split into <= max_span windows");
        for pair in blocks.windows(2) {
            assert!(pair[0].end <= pair[1].start, "split blocks overlapped: {:?} vs {:?}", pair[0], pair[1]);
        }

        let mut gpu = vec![0u8; 512];
        let mut out = Vec::new();
        for b in &blocks {
            assert!(b.end - b.start <= max_span, "span {} exceeded cap {max_span}", b.end - b.start);
            let group = &mut writes[b.first..b.first + b.count];
            assemble_block(b.start, b.end, group, &scratch, &mut out, |_, _| unreachable!());
            gpu[b.start as usize..b.end as usize].copy_from_slice(&out);
        }
        assert_eq!(gpu, expected);
    }
}

#[cfg(test)]
mod layer_piece_tests {
    use super::{LAYER_PIECE, layer_pieces};

    #[test]
    fn large_layer_writes_go_up_in_short_pieces_covering_every_byte_once() {
        // A 4 MiB + 5 storage read into the heap: 17 pieces, in order, no gap.
        let (from, to) = (0x7000_0010usize, 0x7000_0010 + (4 << 20) + 5);
        let pieces: Vec<_> = layer_pieces(from, to).collect();
        assert_eq!(pieces.len(), 17);
        assert_eq!(pieces[0].0, from);
        assert_eq!(pieces[16], (from + 16 * LAYER_PIECE, to));
        for w in pieces.windows(2) {
            assert_eq!(w[0].1, w[1].0);
        }
        assert!(pieces.iter().all(|&(a, b)| a < b && b - a <= LAYER_PIECE));
        // Small writes stay one announcement, as before.
        assert_eq!(layer_pieces(0x100, 0x180).collect::<Vec<_>>(), [(0x100, 0x180)]);
        assert_eq!(layer_pieces(0, LAYER_PIECE).collect::<Vec<_>>(), [(0, LAYER_PIECE)]);
        // Nothing for an empty or reversed range.
        assert_eq!(layer_pieces(0x100, 0x100).count(), 0);
        assert_eq!(layer_pieces(0x200, 0x100).count(), 0);
        // Near the top of the address space, never an overflow.
        let top = usize::MAX - 10;
        assert_eq!(layer_pieces(top, usize::MAX).collect::<Vec<_>>(), [(top, usize::MAX)]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shard_tail_joins_keep_the_latest_bytes_and_never_cross_another_producer() {
        let sequence = AtomicU64::new(5);
        let mut scratch = vec![1, 2, 3, 4];
        let mut previous = ShardedSmallWrite {
            at: 100, seq: 4, scratch_off: 0, len: 4, shard: 0,
        };
        let next = [8u8, 9, 10, 11];
        assert_eq!(join_shard_tail(&mut scratch, &mut previous, &sequence, 102, next.as_ptr() as usize, next.len()), Some(2));
        assert_eq!(scratch, [1, 2, 8, 9, 10, 11]);
        assert_eq!((previous.seq, previous.len), (5, 6));
        let overwrite = [7u8, 6];
        assert_eq!(join_shard_tail(&mut scratch, &mut previous, &sequence, 101, overwrite.as_ptr() as usize, overwrite.len()), Some(2));
        assert_eq!(scratch, [1, 7, 6, 9, 10, 11]);
        // A different shard accepted sequence seven.
        sequence.fetch_add(1, Ordering::Relaxed);
        assert_eq!(join_shard_tail(&mut scratch, &mut previous, &sequence, 101, overwrite.as_ptr() as usize, overwrite.len()), None);
        assert_eq!(previous.seq, 6);
        assert_eq!(scratch, [1, 7, 6, 9, 10, 11]);
    }

    #[test]
    fn a_finishing_writer_wakes_the_sleeping_submission_before_its_timer() {
        use std::sync::atomic::{AtomicU32, AtomicUsize};
        use std::sync::Arc;
        use std::time::{Duration, Instant};
        let writer = Arc::new(AtomicUsize::new(1));
        let waiters = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(AtomicU32::new(0));
        let (w, n, d) = (writer.clone(), waiters.clone(), done.clone());
        let thread = std::thread::spawn(move || {
            // Finishes once the submission sleeps.
            while n.load(Ordering::SeqCst) == 0 {
                std::thread::yield_now();
            }
            std::thread::sleep(Duration::from_millis(20));
            writer_finished(&w, &n, &d);
        });
        let at = Instant::now();
        // A 10 s timer: only the writer's wake ends this sleep early.
        sleep_until_written(|| writer.load(Ordering::SeqCst) != 0, &waiters, &done, 10_000);
        let slept = at.elapsed();
        thread.join().unwrap();
        assert_eq!(writer.load(Ordering::SeqCst), 0);
        assert_eq!(done.load(Ordering::SeqCst), 1);
        assert_eq!(waiters.load(Ordering::SeqCst), 0);
        assert!(slept < Duration::from_secs(5), "{slept:?}");
    }

    #[test]
    fn no_sleep_when_the_writers_finished_and_no_wake_without_a_sleeper() {
        use std::sync::atomic::{AtomicU32, AtomicUsize};
        use std::time::{Duration, Instant};
        let writer = AtomicUsize::new(2);
        let waiters = AtomicUsize::new(0);
        let done = AtomicU32::new(0);
        // No one sleeps: the counts go down with no wake.
        writer_finished(&writer, &waiters, &done);
        writer_finished(&writer, &waiters, &done);
        assert_eq!((writer.load(Ordering::SeqCst), done.load(Ordering::SeqCst)), (0, 0));
        // Nothing copying: back at once, whatever the timer.
        let at = Instant::now();
        sleep_until_written(|| writer.load(Ordering::SeqCst) != 0, &waiters, &done, 10_000);
        assert!(at.elapsed() < Duration::from_secs(5));
        assert_eq!(waiters.load(Ordering::SeqCst), 0);
        // A writer done while another still copies wakes no one either.
        writer.store(2, Ordering::SeqCst);
        waiters.store(1, Ordering::SeqCst);
        writer_finished(&writer, &waiters, &done);
        assert_eq!(done.load(Ordering::SeqCst), 0);
        writer_finished(&writer, &waiters, &done);
        assert_eq!(done.load(Ordering::SeqCst), 1);
    }

    /// The time from a writer finishing to the sleeping submission going on:
    /// a 1 ms sleep's (as before) against the wake's. `cargo test --release
    /// -p larp-gpu --lib timing_of_feed_sleeps -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn timing_of_feed_sleeps() {
        use std::sync::atomic::{AtomicU32, AtomicUsize};
        use std::sync::Arc;
        use std::time::{Duration, Instant};
        let late = |woken: bool| {
            let mut lates = Vec::new();
            for _ in 0..200 {
                let writer = Arc::new(AtomicUsize::new(1));
                let waiters = Arc::new(AtomicUsize::new(0));
                let done = Arc::new(AtomicU32::new(0));
                let finished = Arc::new(std::sync::Mutex::new(None));
                let (w, n, d, f) = (writer.clone(), waiters.clone(), done.clone(), finished.clone());
                let thread = std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_micros(300));
                    *f.lock().unwrap() = Some(Instant::now());
                    writer_finished(&w, &n, &d);
                });
                while writer.load(Ordering::SeqCst) != 0 {
                    if woken {
                        sleep_until_written(|| writer.load(Ordering::SeqCst) != 0, &waiters, &done, 1);
                    } else {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                }
                let back = Instant::now();
                thread.join().unwrap();
                let at = finished.lock().unwrap().unwrap();
                lates.push(back.saturating_duration_since(at).as_secs_f64() * 1e6);
            }
            lates.sort_by(f64::total_cmp);
            (lates[lates.len() / 2], lates[lates.len() * 99 / 100])
        };
        let (sleep_med, sleep_p99) = late(false);
        let (wake_med, wake_p99) = late(true);
        println!(
            "after the writer finished: 1 ms sleeps median {sleep_med:.0} us, p99 {sleep_p99:.0} us; \
             woken median {wake_med:.0} us, p99 {wake_p99:.0} us"
        );
    }

    #[test]
    fn many_writers_and_sleeps_never_lose_a_finish() {
        use std::sync::atomic::{AtomicU32, AtomicUsize};
        use std::sync::Arc;
        use std::time::{Duration, Instant};
        // Rounds of 4 writers each; the waiter sleeps with a 10 s timer, so a
        // lost wake shows as a round past 5 s.
        let waiters = Arc::new(AtomicUsize::new(0));
        let done = Arc::new(AtomicU32::new(0));
        for round in 0..200 {
            let writer = Arc::new(AtomicUsize::new(4));
            let threads: Vec<_> = (0..4)
                .map(|i| {
                    let (w, n, d) = (writer.clone(), waiters.clone(), done.clone());
                    std::thread::spawn(move || {
                        if (round + i) % 3 == 0 {
                            std::thread::yield_now();
                        }
                        writer_finished(&w, &n, &d);
                    })
                })
                .collect();
            let at = Instant::now();
            while writer.load(Ordering::SeqCst) != 0 {
                sleep_until_written(|| writer.load(Ordering::SeqCst) != 0, &waiters, &done, 10_000);
                assert!(at.elapsed() < Duration::from_secs(5), "round {round}: a finish was lost");
            }
            for t in threads {
                t.join().unwrap();
            }
            assert_eq!(waiters.load(Ordering::SeqCst), 0);
        }
    }

    /// Replays a sealed generation with a runnable staged-upload producer.
    /// Run alone with --ignored --nocapture. Affinity confines only the fixture.
    #[cfg(windows)]
    #[test]
    #[ignore = "manual submit preparation benchmark"]
    fn bench_heapfeed_writer_ready_delay() {
        use std::sync::atomic::{AtomicU32, AtomicUsize};
        use std::sync::mpsc::{channel, sync_channel};
        use std::time::{Duration, Instant};
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, GetCurrentThread, GetProcessAffinityMask, SetThreadAffinityMask,
            SetThreadPriority, SetThreadPriorityBoost, THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_NORMAL,
        };

        let mut allowed = 0usize;
        let mut system = 0usize;
        // SAFETY: the pseudo-handle and both output pointers are valid.
        assert_ne!(unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut allowed, &mut system) }, 0);
        let first = 1 << allowed.trailing_zeros();
        let other = allowed & !first;
        let separate = if other == 0 { first } else { 1 << other.trailing_zeros() };
        let pin = |mask, priority| unsafe {
            let thread = GetCurrentThread();
            assert_ne!(SetThreadAffinityMask(thread, mask), 0);
            assert_ne!(SetThreadPriorityBoost(thread, 1), 0);
            assert_ne!(SetThreadPriority(thread, priority), 0);
        };

        const ROUNDS: usize = 800;
        let replay = |writer_core, priority, park_early| {
            std::thread::scope(|scope| {
                let caller = scope.spawn(move || {
                    pin(first, priority);
                    let writer = AtomicUsize::new(0);
                    let waiters = AtomicUsize::new(0);
                    let done = AtomicU32::new(0);
                    let (ready, start) = channel::<(usize, Instant)>();
                    let (alive, online) = sync_channel(0);
                    let mut elapsed = Vec::with_capacity(ROUNDS);
                    let timings = std::thread::scope(|scope| {
                        let producer = scope.spawn(|| {
                            pin(writer_core, THREAD_PRIORITY_NORMAL);
                            let mut ready_delay = Vec::with_capacity(ROUNDS);
                            let mut copy_time = Vec::with_capacity(ROUNDS);
                            let mut published = Vec::with_capacity(ROUNDS);
                            let mut src = [0u8; 16 * 1024];
                            let mut dst = [0u8; 16 * 1024];
                            alive.send(()).unwrap();
                            for (round, requested) in start {
                                let began = Instant::now();
                                src[0] = round as u8;
                                dst.copy_from_slice(std::hint::black_box(&src));
                                std::hint::black_box(&dst);
                                let copied = Instant::now();
                                writer_finished(&writer, &waiters, &done);
                                assert_eq!(dst, src);
                                ready_delay.push(began - requested);
                                copy_time.push(copied - began);
                                published.push(copied);
                            }
                            (ready_delay, copy_time, published)
                        });
                        online.recv().unwrap();
                        for round in 0..ROUNDS {
                            writer.store(1, Ordering::SeqCst);
                            let requested = Instant::now();
                            ready.send((round, requested)).unwrap();
                            wait_for_writers(
                                || writer.load(Ordering::SeqCst) != 0, &waiters, &done, park_early,
                            );
                            let returned = Instant::now();
                            elapsed.push((requested, returned));
                        }
                        drop(ready);
                        producer.join().unwrap()
                    });
                    assert_eq!(writer.load(Ordering::SeqCst), 0);
                    assert_eq!(waiters.load(Ordering::SeqCst), 0);
                    let (mut ready_delay, mut copy_time, published) = timings;
                    let mut wall = Vec::with_capacity(ROUNDS);
                    let mut wake = Vec::with_capacity(ROUNDS);
                    for ((requested, returned), copied) in elapsed.into_iter().zip(published) {
                        assert!(returned >= copied);
                        wall.push(returned - requested);
                        wake.push(returned - copied);
                    }
                    let percentiles = |samples: &mut [Duration]| {
                        samples.sort_unstable();
                        [50, 95].map(|p| samples[(samples.len() - 1) * p / 100].as_secs_f64() * 1e6)
                    };
                    [
                        percentiles(&mut ready_delay),
                        percentiles(&mut copy_time),
                        percentiles(&mut wake),
                        percentiles(&mut wall),
                    ]
                });
                caller.join().unwrap()
            })
        };

        let mut cases = vec![("shared core, submitter above normal", first, THREAD_PRIORITY_ABOVE_NORMAL)];
        if separate != first {
            cases.push(("separate logical processors, equal priority", separate, THREAD_PRIORITY_NORMAL));
        }
        for (label, core, priority) in cases {
            for park_early in [false, true, true, false] {
                let [ready, copy, wake, prep] = replay(core, priority, park_early);
                println!(
                    "heap writer {label}, early park={park_early}, p50/p95 us: ready={ready:.1?} copy={copy:.1?} publish-to-return={wake:.1?} prep={prep:.1?}"
                );
            }
        }
    }

    fn old_outside(from: usize, to: usize, skip: &[(usize, usize)]) -> Vec<(usize, usize)> {
        let mut out = Vec::new();
        let mut at = from;
        for &(a, b) in skip.iter().filter(|&&(a, b)| a < to && b > from) {
            if a > at {
                out.push((at, a));
            }
            at = at.max(b);
        }
        if at < to {
            out.push((at, to));
        }
        out
    }

    #[test]
    fn outside_stack_first_matches_reference_and_avoids_heap_alloc() {
        // Common no-overlap fast path: 0 heap allocation.
        let skip = [(0x1000, 0x2000), (0x5000, 0x6000)];
        let pieces = outside(0x2000, 0x5000, &skip);
        assert_eq!(pieces.spilled.capacity(), 0);
        assert_eq!(pieces.into_iter().collect::<Vec<_>>(), vec![(0x2000, 0x5000)]);

        // Empty range or fully skipped range.
        assert!(outside(0x1200, 0x1800, &skip).into_iter().collect::<Vec<_>>().is_empty());
        assert!(outside(0x3000, 0x3000, &skip).into_iter().collect::<Vec<_>>().is_empty());

        // Spill past OUTSIDE_INLINE (7 disjoint pieces).
        let many_skip: Vec<(usize, usize)> = (0..6).map(|i| (100 + i * 20, 110 + i * 20)).collect();
        let got: Vec<_> = outside(90, 230, &many_skip).into_iter().collect();
        let expected = old_outside(90, 230, &many_skip);
        assert_eq!(got, expected);
        assert_eq!(got.len(), 7);

        // Randomized equivalence over 500 cases.
        let mut seed = 0xCAFE_BABE_1357_2468u64;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        for _ in 0..500 {
            let mut skip = Vec::new();
            let mut cur = (next() % 40) as usize;
            let n = (next() % 10) as usize;
            for _ in 0..n {
                let len = 1 + (next() % 20) as usize;
                skip.push((cur, cur + len));
                cur += len + 1 + (next() % 20) as usize;
            }
            let from = (next() % 250) as usize;
            let to = from + (next() % 200) as usize;
            let pieces = outside(from, to, &skip);
            let got: Vec<_> = pieces.iter().copied().collect();
            let got_into: Vec<_> = pieces.into_iter().collect();
            let expected = old_outside(from, to, &skip);
            assert_eq!(got, expected, "from={from} to={to} skip={skip:?}");
            assert_eq!(got_into, expected);
        }
    }

    #[test]
    fn coalesce_span_merges_only_contiguous_arena_copies_and_tracks_pieces() {
        // Touching arena cuts merge cleanly.
        assert_eq!(can_coalesce_span(Some(0), 0, 1024, 256, 1, Some(0), 256, 1280, 512), Some(768));
        // Non-16-aligned previous length -> next staging cut padded, offset does not touch -> no merge.
        assert_eq!(can_coalesce_span(Some(0), 0, 1024, 20, 1, Some(0), 32, 1044, 16), None);
        // Destination gap -> no merge (never overwrites gap bytes).
        assert_eq!(can_coalesce_span(Some(0), 0, 1024, 256, 1, Some(0), 256, 1280 + 64, 256), None);
        // Overlapping / out-of-order destination -> no merge.
        assert_eq!(can_coalesce_span(Some(0), 0, 1024, 256, 1, Some(0), 256, 1024, 256), None);
        // Different staging arena -> no merge.
        assert_eq!(can_coalesce_span(Some(0), 0, 1024, 256, 1, Some(1), 256, 1280, 256), None);
        // Standalone upload buffer (`arena: None`) -> never merged (each must retire separately).
        assert_eq!(can_coalesce_span(None, 0, 1024, 256, 1, None, 256, 1280, 256), None);
        // Piece count saturation guard.
        assert_eq!(can_coalesce_span(Some(0), 0, 1024, 256, u32::MAX, Some(0), 256, 1280, 256), None);

        // Simulate a stream of cuts and verify total `pieces` equals total cuts (preserving Staging::waiting).
        struct FakeQueued {
            arena: Option<usize>,
            offset: u64,
            at: u64,
            len: u64,
            pieces: u32,
        }
        let mut q: Vec<FakeQueued> = Vec::new();
        let mut staging_offset = 0u64;
        let mut total_cuts = 0u32;
        for i in 0..200u64 {
            let len: u64 = if i % 11 == 0 { 20 } else { 256 };
            let at = if i % 25 == 0 { i * 1024 } else { q.last().map_or(0, |p| p.at + p.len) };
            let offset = staging_offset;
            staging_offset += len.next_multiple_of(16);
            total_cuts += 1;
            if let Some(prev) = q.last_mut()
                && let Some(merged_len) =
                    can_coalesce_span(prev.arena, prev.offset, prev.at, prev.len, prev.pieces, Some(0), offset, at, len)
            {
                prev.len = merged_len;
                prev.pieces += 1;
            } else {
                q.push(FakeQueued { arena: Some(0), offset, at, len, pieces: 1 });
            }
        }
        assert!(q.len() < 40, "expected substantial coalescing, got {} entries from 200 cuts", q.len());
        assert_eq!(q.iter().map(|e| e.pieces).sum::<u32>(), total_cuts);
    }

    #[test]
    fn staging_taken_decremented_once_per_coalesced_cut() {
        // Mirrors `Staging::cut_current` (+1 waiting per cut) and `Staging::taken`
        // (-1 waiting per call) across 2 arenas plus standalone (`arena: None`) cuts,
        // exercising the exact `take_queued_pieces` drain helper used by `send`.
        struct Entry {
            arena: Option<usize>,
            offset: u64,
            at: u64,
            len: u64,
            pieces: u32,
        }

        let mut waiting = [0u32; 2];
        let mut cuts_per_arena = [0u32; 2];
        let mut standalone_cuts = 0u32;
        let mut arena_off = [0u64; 2];
        let mut queued: Vec<Entry> = Vec::new();

        let mut push_cut = |arena: Option<usize>, at: u64, len: u64| {
            let offset = match arena {
                Some(i) => {
                    waiting[i] += 1;
                    cuts_per_arena[i] += 1;
                    let off = arena_off[i];
                    arena_off[i] += len.max(1).next_multiple_of(16);
                    off
                }
                None => {
                    standalone_cuts += 1;
                    0
                }
            };
            if let Some(prev) = queued.last_mut()
                && let Some(merged_len) =
                    can_coalesce_span(prev.arena, prev.offset, prev.at, prev.len, prev.pieces, arena, offset, at, len)
            {
                prev.len = merged_len;
                prev.pieces += 1;
            } else {
                queued.push(Entry { arena, offset, at, len, pieces: 1 });
            }
        };

        // 5 contiguous cuts in arena 0 -> coalesced into 1 entry with pieces == 5.
        for i in 0..5u64 {
            push_cut(Some(0), 0x1000 + i * 256, 256);
        }
        // Standalone cut (`arena: None`) -> never merges.
        push_cut(None, 0x1500, 256);
        // 4 contiguous cuts in arena 1 -> coalesced into 1 entry with pieces == 4.
        for i in 0..4u64 {
            push_cut(Some(1), 0x4000 + i * 512, 512);
        }
        // Non-16-aligned tail merges into the preceding aligned run, while the cut
        // AFTER it (offset padded to 16 bytes) does NOT merge across the 12-byte pad.
        push_cut(Some(1), 0x4800, 20);
        push_cut(Some(1), 0x4814, 64);

        assert_eq!(queued.len(), 4);
        assert_eq!(queued[0].pieces, 5);
        assert_eq!(queued[1].pieces, 1);
        assert_eq!(queued[2].pieces, 5);
        assert_eq!(queued[3].pieces, 1);
        assert_eq!(waiting, [5, 6]);

        let mut taken_per_arena = [0u32; 2];
        let mut taken_none = 0u32;
        take_queued_pieces(
            &queued,
            |e| (e.arena, e.pieces),
            |arena| match arena {
                Some(i) => {
                    assert!(waiting[i] > 0, "Staging::taken underflow on arena {i}");
                    waiting[i] -= 1;
                    taken_per_arena[i] += 1;
                }
                None => taken_none += 1,
            },
        );
        assert_eq!(waiting, [0, 0]);
        assert_eq!(taken_per_arena, cuts_per_arena);
        assert_eq!(taken_none, standalone_cuts);
    }

    #[test]
    fn queued_mirror_concurrent_append_and_drain_never_hides_nonempty_queue() {
        use std::sync::atomic::AtomicUsize;

        // Mirrors the exact `FEED` + `QUEUED` protocol:
        // - Producers hold mutex, either coalesce into `last_mut()` or push and
        //   set `flag.store(true, Release)` only when transitioning empty -> non-empty.
        // - Drainers gate on `flag.load(Acquire)`, take mutex, store `flag.store(false, Release)`,
        //   and drain via `mem::take`.
        struct MockFeed {
            flag: AtomicBool,
            queue: Mutex<Vec<(u64, u64, u32)>>, // (at, len, pieces)
        }

        let feed = Arc::new(MockFeed { flag: AtomicBool::new(false), queue: Mutex::new(Vec::new()) });
        let stop = Arc::new(AtomicBool::new(false));
        let drained_pieces = Arc::new(AtomicUsize::new(0));

        const PRODUCERS: usize = 4;
        const ITEMS_PER_PRODUCER: usize = 4_000;

        let mut consumers = Vec::new();
        for _ in 0..2 {
            let f = Arc::clone(&feed);
            let stop = Arc::clone(&stop);
            let drained = Arc::clone(&drained_pieces);
            consumers.push(std::thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    if f.flag.load(Ordering::Acquire) {
                        let batch = {
                            let mut q = f.queue.lock().unwrap();
                            f.flag.store(false, Ordering::Release);
                            if q.is_empty() {
                                continue;
                            }
                            std::mem::take(&mut *q)
                        };
                        let pieces: usize = batch.iter().map(|&(_, _, p)| p as usize).sum();
                        drained.fetch_add(pieces, Ordering::Relaxed);
                    } else {
                        std::thread::yield_now();
                    }
                }
            }));
        }

        let mut producers = Vec::new();
        for tid in 0..PRODUCERS {
            let f = Arc::clone(&feed);
            producers.push(std::thread::spawn(move || {
                for i in 0..ITEMS_PER_PRODUCER {
                    let mut q = f.queue.lock().unwrap();
                    let at = ((tid * ITEMS_PER_PRODUCER + i) as u64) * 256;
                    // Exercise both the coalescing branch (no flag write) and the empty -> non-empty branch.
                    if let Some(prev) = q.last_mut()
                        && prev.0 + prev.1 == at
                    {
                        prev.1 += 256;
                        prev.2 += 1;
                    } else {
                        let was_empty = q.is_empty();
                        q.push((at, 256, 1));
                        if was_empty {
                            f.flag.store(true, Ordering::Release);
                        }
                    }
                }
            }));
        }

        for p in producers {
            p.join().unwrap();
        }
        stop.store(true, Ordering::Release);
        for c in consumers {
            c.join().unwrap();
        }

        // One final check using ONLY the `QUEUED` mirror: if anything remained in the queue,
        // `flag` MUST be true (never hidden behind `false`).
        if feed.flag.load(Ordering::Acquire) {
            let batch = {
                let mut q = feed.queue.lock().unwrap();
                feed.flag.store(false, Ordering::Release);
                std::mem::take(&mut *q)
            };
            let pieces: usize = batch.iter().map(|&(_, _, p)| p as usize).sum();
            drained_pieces.fetch_add(pieces, Ordering::Relaxed);
        }

        assert!(
            feed.queue.lock().unwrap().is_empty(),
            "non-empty queue was hidden behind QUEUED == false"
        );
        assert!(!feed.flag.load(Ordering::Acquire));
        assert_eq!(drained_pieces.load(Ordering::Relaxed), PRODUCERS * ITEMS_PER_PRODUCER);
    }

    #[test]
    #[ignore = "manual release benchmark"]
    fn benchmark_heapfeed_outside_and_coalesce() {
        use std::hint::black_box;
        use std::time::Instant;

        // 1. outside() on 4 cards_own ranges x 2,000,000 announcements.
        const ANNOUNCE: usize = 2_000_000;
        let skip = [(0x10_0000, 0x20_0000), (0x40_0000, 0x50_0000), (0x80_0000, 0x90_0000), (0xC0_0000, 0xD0_0000)];
        let ranges = [(0x25_0000, 0x25_1000), (0x35_0000, 0x45_0000), (0x01_0000, 0x02_0000), (0xE0_0000, 0xE1_0000)];

        let t0 = Instant::now();
        let mut old_bytes = 0usize;
        for i in 0..ANNOUNCE {
            let (from, to) = ranges[i & 3];
            for (a, b) in old_outside(black_box(from), black_box(to), black_box(&skip)) {
                old_bytes += b - a;
            }
        }
        let old_outside_ms = t0.elapsed().as_secs_f64() * 1000.0;

        let t1 = Instant::now();
        let mut new_bytes = 0usize;
        for i in 0..ANNOUNCE {
            let (from, to) = ranges[i & 3];
            for (a, b) in outside(black_box(from), black_box(to), black_box(&skip)) {
                new_bytes += b - a;
            }
        }
        let new_outside_ms = t1.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(old_bytes, new_bytes);

        println!(
            "heapfeed outside() ({ANNOUNCE} announcements, 4 cards_own ranges): old={old_outside_ms:.2} ms -> new={new_outside_ms:.2} ms ({:.2}x)",
            old_outside_ms / new_outside_ms
        );
    }

    #[derive(Clone, Copy, Debug)]
    struct Card {
        seq: u64,
        at: usize,
        len: usize,
        value: u8,
    }

    fn apply(card: &mut [u8], copies: &[Card]) {
        for c in copies {
            card[c.at..c.at + c.len].fill(c.value);
        }
    }

    #[test]
    fn copies_from_separate_shards_reach_the_card_in_the_order_they_were_numbered() {
        let steps: [(usize, usize, usize); 12] = [
            (1, 0, 32),
            (2, 8, 16),
            (0, 4, 8),
            (3, 0, 4),
            (1, 12, 8),
            (2, 0, 64),
            (3, 30, 10),
            (0, 16, 16),
            (1, 31, 1),
            (3, 2, 4),
            (2, 40, 8),
            (1, 44, 20),
        ];
        let mut queues: [Vec<Card>; 4] = Default::default();
        let mut in_order = Vec::new();
        for (step, &(queue, at, len)) in steps.iter().enumerate() {
            let c = Card { seq: next_seq(), at, len, value: step as u8 + 1 };
            queues[queue].push(c);
            in_order.push(c);
        }

        let mut expected = [0u8; 64];
        apply(&mut expected, &in_order);

        let [feed, a, b, c] = queues;
        let mut unmerged = feed.clone();
        unmerged.extend(a.iter().chain(&b).chain(&c).copied());
        let mut naive = [0u8; 64];
        apply(&mut naive, &unmerged);
        assert_ne!(naive, expected, "the steps must overlap so that the order shows");

        let mut drained = feed;
        merge_in_seq(&mut drained, [a, b, c], |c| c.seq);
        assert_eq!(drained.len(), steps.len());
        assert!(drained.windows(2).all(|w| w[0].seq < w[1].seq));
        let values: Vec<u8> = drained.iter().map(|c| c.value).collect();
        assert_eq!(values, (1..=steps.len() as u8).collect::<Vec<_>>());
        let mut card = [0u8; 64];
        apply(&mut card, &drained);
        assert_eq!(card, expected);
    }

    #[derive(Clone, Debug)]
    struct Run {
        seq: u64,
        at: usize,
        bytes: Vec<u8>,
    }

    fn queue_run(queue: &mut Vec<Run>, seq: u64, at: usize, bytes: &[u8]) -> bool {
        let merged = merge_if_next(queue, seq, |r| r.seq, |prev| {
            if prev.at + prev.bytes.len() == at {
                prev.bytes.extend_from_slice(bytes);
                true
            } else {
                false
            }
        });
        if !merged {
            queue.push(Run { seq, at, bytes: bytes.to_vec() });
        }
        merged
    }

    #[test]
    fn a_merge_never_puts_a_copy_ahead_of_one_numbered_before_it() {
        for c_first in [true, false] {
            let mut one = Vec::new();
            let mut two = Vec::new();
            let a = 0;
            assert!(!queue_run(&mut one, a, 0, &[1; 8]));
            let (c, b) = if c_first { (1, 2) } else { (2, 1) };
            assert!(!queue_run(&mut two, b, 8, &[2; 8]));
            assert_eq!(queue_run(&mut one, c, 8, &[3; 8]), c_first, "C merges into A only when numbered next after it");

            let mut drained = one;
            merge_in_seq(&mut drained, [two], |r| r.seq);
            assert!(drained.windows(2).all(|w| w[0].seq < w[1].seq));
            let mut card = [0u8; 16];
            for r in &drained {
                card[r.at..r.at + r.bytes.len()].copy_from_slice(&r.bytes);
            }
            let last = if c_first { 2 } else { 3 };
            assert_eq!(card[..8], [1; 8]);
            assert_eq!(card[8..], [last; 8], "c_first {c_first}: the copy numbered last must win");
        }
    }

    #[test]
    fn copies_numbered_under_shard_locks_on_many_threads_merge_into_one_order() {
        const THREADS: usize = 8;
        const EACH: usize = 2_000;
        let shards: Vec<Mutex<Vec<(Card, usize, usize)>>> = (0..THREADS / 2).map(|_| Mutex::new(Vec::new())).collect();
        std::thread::scope(|s| {
            for t in 0..THREADS {
                let shard = &shards[t % shards.len()];
                s.spawn(move || {
                    for i in 0..EACH {
                        let mut q = shard.lock().unwrap();
                        let c = Card { seq: next_seq(), at: (i % 7) * 2, len: 8, value: (t * 31 + i) as u8 };
                        q.push((c, t, i));
                    }
                });
            }
        });
        let mut queues: Vec<Vec<(Card, usize, usize)>> = shards.into_iter().map(|m| m.into_inner().unwrap()).collect();
        let mut drained = queues.remove(0);
        merge_in_seq(&mut drained, queues, |x| x.0.seq);

        assert_eq!(drained.len(), THREADS * EACH);
        assert!(drained.windows(2).all(|w| w[0].0.seq < w[1].0.seq));
        let mut next = [0usize; THREADS];
        for &(_, t, i) in &drained {
            assert_eq!(i, next[t], "thread {t}'s copies out of its own order");
            next[t] += 1;
        }
        let copies: Vec<Card> = drained.iter().map(|x| x.0).collect();
        let mut card = [0u8; 24];
        apply(&mut card, &copies);
        for (byte, &got) in card.iter().enumerate() {
            let last = copies.iter().filter(|c| (c.at..c.at + c.len).contains(&byte)).max_by_key(|c| c.seq);
            assert_eq!(got, last.map_or(0, |c| c.value), "byte {byte}");
        }
    }

    #[test]
    fn every_copy_taken_has_its_bytes_once_writers_done_returns() {
        const WRITERS: usize = 6;
        const EACH: usize = 400;
        const LEN: usize = 16 * 1024;
        struct Taken {
            dst: usize,
            value: u8,
        }
        let sources: Vec<Vec<u8>> = (0..WRITERS).map(|t| vec![t as u8 + 1; LEN]).collect();
        let mut uploads: Vec<Vec<u8>> = (0..WRITERS * EACH).map(|_| vec![0u8; LEN]).collect();
        let dsts: Vec<usize> = uploads.iter_mut().map(|u| u.as_mut_ptr() as usize).collect();
        let shards: Vec<Mutex<Vec<Taken>>> = (0..WRITERS).map(|_| Mutex::new(Vec::new())).collect();
        let stop = AtomicBool::new(false);
        let mut checked = 0usize;
        std::thread::scope(|s| {
            let writers: Vec<_> = (0..WRITERS)
                .map(|t| {
                    let (shards, sources, dsts) = (&shards, &sources, &dsts);
                    s.spawn(move || {
                        let writing = &SHARD_WRITING[t].0;
                        for i in 0..EACH {
                            let dst = dsts[t * EACH + i];
                            let pending = {
                                let mut q = shards[t].lock().unwrap();
                                let generation = GENERATION.load(Ordering::Relaxed) & 1;
                                writing[generation].fetch_add(1, Ordering::AcqRel);
                                q.push(Taken { dst, value: t as u8 + 1 });
                                Pending { src: sources[t].as_ptr() as usize, dst: dst as *mut u8, len: LEN, writer: &writing[generation] }
                            };
                            pending.take();
                        }
                    })
                })
                .collect();
            let submitter = s.spawn(|| {
                let mut seen = 0usize;
                while !stop.load(Ordering::Acquire) || seen < WRITERS * EACH {
                    let (taken, generation) = {
                        let mut held: Vec<_> = shards.iter().map(|m| m.lock().unwrap()).collect();
                        let generation = next_generation();
                        let taken: Vec<Taken> = held.iter_mut().flat_map(|q| std::mem::take(&mut **q)).collect();
                        (taken, generation)
                    };
                    writers_done(generation);
                    for c in &taken {
                        // SAFETY: an upload of `LEN` bytes, kept for the test.
                        let bytes = unsafe { std::slice::from_raw_parts(c.dst as *const u8, LEN) };
                        assert!(bytes.iter().all(|&b| b == c.value), "a copy taken before its bytes were all written");
                    }
                    seen += taken.len();
                    std::thread::yield_now();
                }
                seen
            });
            for w in writers {
                w.join().unwrap();
            }
            stop.store(true, Ordering::Release);
            checked = submitter.join().unwrap();
        });
        assert_eq!(checked, WRITERS * EACH);
        drop(uploads);
    }

    #[test]
    fn sharded_coalesce_preserves_cross_shard_seq_order_and_cards_own_boundaries() {
        let heap_start = 0x4000_0000usize;
        let mut title_mem = vec![0xAAu8; 128];
        title_mem[12..20].fill(0x77);
        let cards_own = vec![(heap_start + 40, heap_start + 48)];

        // Two independent shard scratch buffers
        let mut scratches = vec![Vec::<u8>::new(), Vec::<u8>::new()];
        let mut push = |shard: u8, seq: u64, at: u64, bytes: &[u8]| -> ShardedSmallWrite {
            let buf = &mut scratches[usize::from(shard)];
            let off = buf.len() as u32;
            buf.extend_from_slice(bytes);
            ShardedSmallWrite { at, seq, scratch_off: off as usize, len: bytes.len() as u16, shard }
        };

        // Shard 1 writes [4..12) at seq 20 (LATER than shard 0's seq 10, even though
        // shard 1's scratch_off is 0 and shard 0's scratch_off is 0!)
        let w0 = push(0, 10, 0, &[0x11; 8]);
        let w1 = push(1, 20, 4, &[0x22; 8]);
        // Shard 0 writes [20..28) at seq 25 (bridges [12..20) outside cards_own)
        let w2 = push(0, 25, 20, &[0x33; 8]);
        // Shard 1 writes [14..18) at seq 30 (lands inside gap, must beat gap read!)
        let w3 = push(1, 30, 14, &[0x44; 4]);
        // Shard 0 writes [4..8) AGAIN at seq 35 (later than shard 1's seq 20!)
        let w4 = push(0, 35, 4, &[0x55; 4]);
        // Shard 1 writes [50..58) across cards_own [40..48) -> must split
        let w5 = push(1, 40, 50, &[0x66; 8]);

        let mut writes = vec![w5, w3, w1, w4, w0, w2];
        let mut blocks = Vec::new();
        coalesce_spans_into(&mut writes, heap_start, &cards_own, 64, MAX_SPAN_BYTES, MAX_BRIDGED_GAP_BYTES, &mut blocks);
        assert_eq!(blocks.len(), 2, "cards_own must prevent bridging [28..50)");
        assert_eq!((blocks[0].start, blocks[0].end, blocks[0].has_overlap), (0, 28, true));
        assert_eq!((blocks[1].start, blocks[1].end, blocks[1].has_overlap), (50, 58, false));

        let mut out = Vec::new();
        let group = &mut writes[blocks[0].first..blocks[0].first + blocks[0].count];
        assemble_block_with(
            blocks[0].start,
            blocks[0].end,
            group,
            &mut out,
            |w| {
                let s = &scratches[usize::from(w.shard)];
                &s[w.scratch_off as usize..w.scratch_off as usize + usize::from(w.len)]
            },
            |at, dst| dst.copy_from_slice(&title_mem[at as usize..at as usize + dst.len()]),
        );

        let mut expected = Vec::new();
        expected.extend_from_slice(&[0x11; 4]); // [0..4)  w0 (seq 10)
        expected.extend_from_slice(&[0x55; 4]); // [4..8)  w4 (seq 35) beat w1 (seq 20) & w0 (seq 10)
        expected.extend_from_slice(&[0x22; 4]); // [8..12) w1 (seq 20)
        expected.extend_from_slice(&[0x77; 2]); // [12..14) bridged gap
        expected.extend_from_slice(&[0x44; 4]); // [14..18) w3 (seq 30) beat bridged gap
        expected.extend_from_slice(&[0x77; 2]); // [18..20) bridged gap
        expected.extend_from_slice(&[0x33; 8]); // [20..28) w2 (seq 25)
        assert_eq!(out, expected);
    }

    #[test]
    fn sharded_epoch_partitioning_matches_strict_seq_order_with_interleaved_large_writes() {
        // Simulate interleaved small writes (across 2 shards) and large writes:
        //   seq 10: small [0..16) = 0x11
        //   seq 20: LARGE [8..24) = 0xAA  (overlaps small!)
        //   seq 30: small [16..32) = 0x22 (overlaps LARGE on [16..24)!)
        //   seq 35: small [0..4)   = 0x33 (overlaps earlier small on [0..4))
        //   seq 40: LARGE [40..60) = 0xBB (disjoint from all small writes)
        let mut scratches = vec![Vec::<u8>::new(), Vec::<u8>::new()];
        let mut push = |shard: u8, seq: u64, at: u64, bytes: &[u8]| -> ShardedSmallWrite {
            let buf = &mut scratches[usize::from(shard)];
            let off = buf.len() as u32;
            buf.extend_from_slice(bytes);
            ShardedSmallWrite { at, seq, scratch_off: off as usize, len: bytes.len() as u16, shard }
        };
        let mut small = vec![
            push(0, 35, 0, &[0x33; 4]),
            push(1, 30, 16, &[0x22; 16]),
            push(0, 10, 0, &[0x11; 16]),
        ];
        // Large write metadata: (seq, at, len, byte)
        let larges: Vec<(u64, u64, u64, u8)> = vec![(20, 8, 16, 0xAA), (40, 40, 20, 0xBB)];

        // Compute exact reference by replaying every event in strict seq order.
        let mut expected = [0u8; 64];
        expected[0..16].fill(0x11);  // seq 10
        expected[8..24].fill(0xAA);  // seq 20
        expected[16..32].fill(0x22); // seq 30
        expected[0..4].fill(0x33);   // seq 35
        expected[40..60].fill(0xBB); // seq 40

        // Partition small writes around conflicting large seq = 20 (seq 40 does not overlap [0..32))
        let boundaries = [20u64];
        small.sort_unstable_by_key(|w| w.seq);
        let mut emitted: Vec<(u64, u64, Vec<u8>)> = Vec::new();
        for &(seq, at, len, val) in &larges {
            emitted.push((seq, at, vec![val; len as usize]));
        }
        let mut blocks = Vec::new();
        let mut emit_epoch = |slice: &mut [ShardedSmallWrite]| {
            coalesce_spans_into(slice, 0, &[], 0, MAX_SPAN_BYTES, 0, &mut blocks);
            for b in &blocks {
                let group = &mut slice[b.first..b.first + b.count];
                let block_seq = group.iter().map(|w| w.seq).max().unwrap();
                let mut buf = Vec::new();
                assemble_block_with(
                    b.start,
                    b.end,
                    group,
                    &mut buf,
                    |w| {
                        let s = &scratches[usize::from(w.shard)];
                        &s[w.scratch_off as usize..w.scratch_off as usize + usize::from(w.len)]
                    },
                    |_, _| panic!("max_gap=0 must never read gaps"),
                );
                emitted.push((block_seq, b.start, buf));
            }
        };
        let mut cur = 0;
        for &boundary in &boundaries {
            let split = cur + small[cur..].partition_point(|w| w.seq < boundary);
            if split > cur {
                emit_epoch(&mut small[cur..split]);
            }
            cur = split;
        }
        if cur < small.len() {
            emit_epoch(&mut small[cur..]);
        }
        emitted.sort_unstable_by_key(|e| e.0);
        let mut actual = [0u8; 64];
        for (_, at, bytes) in emitted {
            actual[at as usize..at as usize + bytes.len()].copy_from_slice(&bytes);
        }
        assert_eq!(actual, expected);
    }

    #[test]
    fn merged_u64_span_binary_search_matches_linear_overlap_reference() {
        let mut spans = vec![(100, 150), (20, 40), (35, 60), (200, 220), (150, 175)];
        merge_u64_spans(&mut spans);
        assert_eq!(spans, vec![(20, 60), (100, 175), (200, 220)]);
        for lo in 0u64..240 {
            for len in [1u64, 5, 19, 45] {
                let hi = lo + len;
                let expected = spans.iter().any(|&(a, b)| lo < b && hi > a);
                assert_eq!(
                    intersects_u64_spans(lo, hi, &spans),
                    expected,
                    "mismatch for [{lo}, {hi})"
                );
            }
        }
    }

    #[test]
    fn retry_matches_ordered_bytes_after_partial_and_full_overwrites() {
        // Exhaust all placements of two already issued ranges around three
        // pending snapshots, including a newer snapshot inside an issued span.
        let sources = [vec![1; 10], vec![3; 4], vec![5; 2]];
        let pending = [
            ShardedSmallWrite { at: 6, seq: 5, scratch_off: 0, len: 2, shard: 2 },
            ShardedSmallWrite { at: 2, seq: 1, scratch_off: 0, len: 10, shard: 0 },
            ShardedSmallWrite { at: 4, seq: 3, scratch_off: 0, len: 4, shard: 1 },
        ];
        for a in 0..=12 {
            for b in 0..=6 {
                let mut expected = [0; 16];
                expected[2..12].fill(1);
                expected[a..a + 4].fill(2);
                expected[4..8].fill(3);
                expected[b..b + 10].fill(4);
                expected[6..8].fill(5);
                let mut actual = [0; 16];
                actual[a..a + 4].fill(2);
                actual[b..b + 10].fill(4);
                let issued = [(2, a as u64, 4), (4, b as u64, 10)];
                let (mut retry, mut bytes) = (Vec::new(), Vec::new());
                defer_unflushed_writes(&pending, issued.into_iter(), &sources, 3, &mut retry, &mut bytes);
                assert_eq!(bytes.len(), expected.iter().filter(|&&v| v % 2 == 1).count());
                for w in retry {
                    let at = w.at as usize;
                    let off = w.scratch_off as usize;
                    let n = usize::from(w.len);
                    actual[at..at + n].copy_from_slice(&bytes[off..off + n]);
                }
                assert_eq!(actual, expected, "a={a} b={b}");
            }
        }
        let (mut retry, mut bytes) = (Vec::new(), Vec::new());
        defer_unflushed_writes(&pending, std::iter::once((6, 0, u64::MAX)), &sources, 3, &mut retry, &mut bytes);
        assert!(retry.is_empty() && bytes.is_empty());
    }

    #[test]
    fn conflict_at_chain_end_moves_all_overlaps_but_leaves_touching_neighbors() {
        let mut writes: Vec<_> = (0..4096).map(|at| ShardedSmallWrite {
            at, seq: at, len: 2, shard: 0, scratch_off: 0,
        }).collect();
        writes[0].len = 1;
        writes.push(ShardedSmallWrite { at: 4097, seq: 4097, len: 1, shard: 0, scratch_off: 0 });
        let mut overlap = Vec::new();
        partition_components(&mut writes, &[(4096, 4097)], &mut overlap);
        assert_eq!(overlap.len(), 4095);
        assert_eq!(writes.iter().map(|w| w.at).collect::<Vec<_>>(), [0, 4097]);
    }

    #[test]
    fn defer_unflushed_writes_preserves_exact_order_and_bytes_across_shards() {
        let scratches = vec![
            vec![0xAA, 0xBB, 0xCC, 0xDD, 0xEE],
            vec![0x11, 0x22, 0x33, 0x44],
        ];
        let unflushed = [
            ShardedSmallWrite { at: 64, seq: 10, scratch_off: 1, len: 3, shard: 0 },
            ShardedSmallWrite { at: 128, seq: 11, scratch_off: 0, len: 4, shard: 1 },
            ShardedSmallWrite { at: 256, seq: 12, scratch_off: 4, len: 1, shard: 0 },
        ];
        let mut deferred_writes = Vec::new();
        let mut deferred_scratch = Vec::new();
        defer_unflushed_writes(&unflushed, std::iter::empty(), &scratches, 2, &mut deferred_writes, &mut deferred_scratch);
        assert_eq!(deferred_writes.len(), 3);
        assert!(deferred_writes.iter().all(|w| w.shard == 2));
        assert_eq!(deferred_writes[0].seq, 10);
        assert_eq!(&deferred_scratch[deferred_writes[0].scratch_off as usize..][..3], &[0xBB, 0xCC, 0xDD]);
        assert_eq!(deferred_writes[1].seq, 11);
        assert_eq!(&deferred_scratch[deferred_writes[1].scratch_off as usize..][..4], &[0x11, 0x22, 0x33, 0x44]);
        assert_eq!(deferred_writes[2].seq, 12);
        assert_eq!(&deferred_scratch[deferred_writes[2].scratch_off as usize..][..1], &[0xEE]);
    }

    #[test]
    fn direct_route_records_capability_and_rejection_states() {
        record_direct_route(false, true, false);
        assert_eq!(direct_route_stats()[0], 2);
        record_direct_route(true, false, false);
        assert_eq!(direct_route_stats()[0], 3);
        record_direct_route(true, true, false);
        assert_eq!(direct_route_stats()[0], 4);
        record_direct_route(true, true, true);
        assert_eq!(direct_route_stats()[0], 1);
    }

    #[test]
    fn coalescer_trim_scratch_releases_buffers_under_pressure() {
        let mut sc = SubmitCoalescer {
            staging: Staging::new("test", |_, _| {}),
            writes: Vec::with_capacity(1024),
            overlap_writes: Vec::with_capacity(1024),
            scratch_pool: vec![Vec::with_capacity(4096)],
            deferred_writes: Vec::with_capacity(128),
            deferred_scratch: Vec::with_capacity(4096),
            blocks: Vec::with_capacity(256),
            overlap: OverlapScratch::new(),
            skip_ranges: Vec::with_capacity(256),
            conflict_spans: Vec::with_capacity(256),
            conflict_seqs: Vec::with_capacity(256),
            cards_own_gen: 0,
            cards_own: None,
        };
        sc.trim_scratch(false);
        assert!(sc.writes.capacity() >= 1024);
        sc.trim_scratch(true);
        assert_eq!(sc.writes.capacity(), 0);
        assert_eq!(sc.overlap_writes.capacity(), 0);
        assert_eq!(sc.scratch_pool[0].capacity(), 0);
        assert_eq!(sc.deferred_writes.capacity(), 0);
        assert_eq!(sc.deferred_scratch.capacity(), 0);
        assert_eq!(sc.blocks.capacity(), 0);
    }
}
