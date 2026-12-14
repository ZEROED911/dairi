//! Host copies of memory the GPU owns outside the title's alias pool
//! (`crate::shadow`'s owned copies), placed in heaps shared by many.
//!
//! Each such copy was a committed buffer of its own. Making one is a call
//! into the kernel, 1 to 3 ms on an RTX 5060, on the title's render thread
//! that binds the view asking for it. A frame reset made about 210 of them
//! in one frame (190 to 370 ms of the reset's stall), and the world's entry
//! 2,320 (640 ms). Placing a buffer in a heap made already takes
//! microseconds.
//!
//! A copy is placed at the next free offset of the heap made last, and a
//! range is never placed twice: a heap is zeroed when it is made, so a copy
//! starts with zeroed bytes, as a committed buffer did. When a copy does not
//! fit, a new heap is made and the last one is let go here: each placed copy
//! holds its heap (`crate::poolheap::hold`), so a heap goes with the last
//! copy in it, after the card is done with that copy. A copy larger than
//! [`LARGEST`] is committed as before, and so is one whose heap or placement
//! the host refuses.
//!
//! **What heaps keep.** A copy that lives on keeps its whole heap, with the
//! ranges of copies gone before it. So the bytes of the copies alive
//! (`Counts::live`) and of the heaps they keep (`Counts::kept`) are
//! counted, and a heap is made only while the heaps kept, with it, stay
//! within twice the copies alive and [`SLACK`] ([`may_grow`]). Past that a
//! copy is committed on its own until copies are let go. So the heaps
//! kept never pass twice the most bytes of copies alive at once, the slack
//! and the heap being filled; a committed buffer each kept the bytes alive.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_HEAP_DESC, D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS, D3D12_HEAP_PROPERTIES,
    D3D12_HEAP_TYPE_DEFAULT, ID3D12Heap,
};

/// The bytes of a heap.
const HEAP: u64 = 16 << 20;
/// The largest copy placed: one heap holds 16 of them at least.
const LARGEST: u64 = 1 << 20;
/// A buffer's placement alignment.
const ALIGN: u64 = 1 << 16;
/// What the heaps kept may hold past twice the copies alive.
const SLACK: u64 = 64 << 20;

/// The bytes of copies placed and alive, and of the heaps that hold them
/// (with the one placed in now).
#[derive(Default)]
struct Counts {
    live: AtomicU64,
    kept: AtomicU64,
}

static COUNTS: Counts = Counts {
    live: AtomicU64::new(0),
    kept: AtomicU64::new(0),
};

/// A heap's share of `Counts::kept`, given back when the last copy in it
/// and the heap's turn as the one placed in are over.
struct Book {
    counts: &'static Counts,
}

impl Drop for Book {
    fn drop(&mut self) {
        self.counts.kept.fetch_sub(HEAP, Relaxed);
    }
}

/// A copy's place: kept with the copy, it counts the copy's bytes as alive
/// and its heap as kept until the copy is let go.
pub(crate) struct Placed {
    book: Arc<Book>,
    bytes: u64,
}

impl Drop for Placed {
    fn drop(&mut self) {
        self.book.counts.live.fetch_sub(self.bytes, Relaxed);
    }
}

/// Where in a heap whose next free offset is `next` a buffer of `size`
/// bytes goes (the offset, and the next free one after it); `None` if it
/// does not fit.
fn fit(next: u64, size: u64) -> Option<(u64, u64)> {
    let at = next.checked_next_multiple_of(ALIGN)?;
    let end = at.checked_add(size.checked_next_multiple_of(ALIGN)?)?;
    (end <= HEAP).then_some((at, end))
}

/// Whether one more heap may be made for a copy of `size` bytes, with
/// `live` bytes of copies alive and `kept` bytes of heaps kept.
fn may_grow(live: u64, kept: u64, size: u64) -> bool {
    kept.saturating_add(HEAP)
        <= live
            .saturating_add(size)
            .saturating_mul(2)
            .saturating_add(SLACK)
}

/// The heap placed in now, and its next free offset.
struct Now<H> {
    heap: H,
    next: u64,
    book: Arc<Book>,
}

/// The heaps copies are placed in, of `H` (a host heap; a stand-in in the
/// tests).
///
/// A heap is made off the lock: making one is a call into the kernel of 1
/// to 3 ms that also zeroes its 16 MiB, and every thread placing a copy
/// waited on it. Its share of [`Counts::kept`] is counted before the lock
/// is given back, so threads deciding meanwhile see it. Once the heap
/// placed in now is half full, the next one is made ahead on a thread of
/// its own ([`Slabs::ahead`]), so the thread that fills the heap finds the
/// next one ready.
struct Slabs<H> {
    counts: &'static Counts,
    now: Option<Now<H>>,
    /// The next heap, made ahead, with its share of `kept`.
    spare: Option<(H, Arc<Book>)>,
    /// Whether the next heap is being made ahead (its share of `kept`
    /// counted).
    making: bool,
}

/// What [`Slabs::take`] found for a copy.
enum Took<H> {
    /// A place in a heap made already.
    Placed(H, u64, Placed),
    /// No heap holds it: make one off the lock (its share of `kept` is
    /// counted) and give it to [`Slabs::made`], or say so to
    /// [`Slabs::unmade`].
    Make,
    /// Commit the copy on its own.
    Commit,
}

impl<H: Clone> Slabs<H> {
    const fn new(counts: &'static Counts) -> Self {
        Self { counts, now: None, spare: None, making: false }
    }

    /// A place for a buffer of `size` bytes under the lock: what was found,
    /// the heap let go (to drop once the lock is given back) and whether to
    /// make the next heap ahead now.
    fn take(&mut self, size: u64) -> (Took<H>, Option<Now<H>>, bool) {
        if size == 0 || size > LARGEST {
            return (Took::Commit, None, false);
        }
        let bytes = size.next_multiple_of(ALIGN);
        let counts = self.counts;
        if let Some(n) = self.now.as_mut()
            && let Some((at, end)) = fit(n.next, bytes)
        {
            n.next = end;
            counts.live.fetch_add(bytes, Relaxed);
            let placed = Placed {
                book: n.book.clone(),
                bytes,
            };
            let took = Took::Placed(n.heap.clone(), at, placed);
            return (took, None, self.ahead());
        }
        // The last heap is let go: the copies in it hold it.
        let old = self.now.take();
        if let Some((heap, book)) = self.spare.take() {
            let took = self.start(heap, book, bytes);
            return (took, old, self.ahead());
        }
        if !may_grow(counts.live.load(Relaxed), counts.kept.load(Relaxed), bytes) {
            return (Took::Commit, old, false);
        }
        counts.kept.fetch_add(HEAP, Relaxed);
        (Took::Make, old, false)
    }

    /// Places `bytes` at the start of `heap`, which becomes the one placed
    /// in now.
    fn start(&mut self, heap: H, book: Arc<Book>, bytes: u64) -> Took<H> {
        let Some((at, end)) = fit(0, bytes) else {
            return Took::Commit;
        };
        self.counts.live.fetch_add(bytes, Relaxed);
        let placed = Placed {
            book: book.clone(),
            bytes,
        };
        self.now = Some(Now {
            heap: heap.clone(),
            next: end,
            book,
        });
        Took::Placed(heap, at, placed)
    }

    /// The heap made for [`Took::Make`]: the copy of `size` bytes is placed
    /// at its start and it becomes the one placed in now. Returns the place
    /// and the heap it replaces (made meanwhile by another thread; to drop
    /// once the lock is given back).
    fn made(&mut self, heap: H, size: u64) -> (Option<(H, u64, Placed)>, Option<Now<H>>) {
        let book = Arc::new(Book { counts: self.counts });
        let old = self.now.take();
        match self.start(heap, book, size.next_multiple_of(ALIGN)) {
            Took::Placed(h, at, p) => (Some((h, at, p)), old),
            _ => (None, old),
        }
    }

    /// No heap could be made for [`Took::Make`]: its share is given back.
    fn unmade(&mut self) {
        self.counts.kept.fetch_sub(HEAP, Relaxed);
    }

    /// Whether to make the next heap ahead: the one placed in now is half
    /// full, none is made or being made, and the heaps kept may grow. Its
    /// share of `kept` is counted here.
    fn ahead(&mut self) -> bool {
        let half = self.now.as_ref().is_some_and(|n| n.next >= HEAP / 2);
        if !half || self.spare.is_some() || self.making {
            return false;
        }
        let counts = self.counts;
        if !may_grow(counts.live.load(Relaxed), counts.kept.load(Relaxed), 0) {
            return false;
        }
        counts.kept.fetch_add(HEAP, Relaxed);
        self.making = true;
        true
    }

    /// The heap made ahead, or none if the host refused it.
    fn ahead_made(&mut self, heap: Option<H>) {
        self.making = false;
        let book = Arc::new(Book { counts: self.counts });
        match heap {
            Some(heap) if self.spare.is_none() => self.spare = Some((heap, book)),
            // Its share of `kept` goes with `book`.
            _ => drop(book),
        }
    }
}

/// A fresh range for a buffer of `size` bytes in `slabs`' heaps, or None
/// to commit it on its own. `make` makes a heap; `spawn` runs the making of
/// the next heap ahead (on a thread of its own; in the tests, at once).
fn place_in<H: Clone + Send + 'static>(
    slabs: &'static Mutex<Slabs<H>>,
    size: u64,
    make: fn(bool) -> Option<H>,
    shared: bool,
    spawn: impl FnOnce(Box<dyn FnOnce() + Send>),
) -> Option<(H, u64, Placed)> {
    let (took, old, ahead) = lock_static(slabs).take(size);
    drop(old);
    if ahead {
        spawn(Box::new(move || {
            let heap = make(shared);
            lock_static(slabs).ahead_made(heap);
        }));
    }
    match took {
        Took::Placed(heap, at, placed) => Some((heap, at, placed)),
        Took::Commit => None,
        Took::Make => match make(shared) {
            Some(heap) => {
                let (placed, old) = lock_static(slabs).made(heap, size);
                drop(old);
                placed
            }
            None => {
                lock_static(slabs).unmade();
                None
            }
        },
    }
}

fn lock_static<H>(slabs: &'static Mutex<Slabs<H>>) -> std::sync::MutexGuard<'static, Slabs<H>> {
    slabs.lock().unwrap_or_else(|e| e.into_inner())
}

/// Runs the making of a heap ahead on a thread of its own; at once if no
/// thread can be had.
fn spawn_ahead(job: Box<dyn FnOnce() + Send>) {
    let job = std::sync::Arc::new(Mutex::new(Some(job)));
    let theirs = job.clone();
    let spawned = std::thread::Builder::new()
        .name("dairi heap ahead".into())
        .spawn(move || {
            if let Some(job) = theirs.lock().unwrap_or_else(|e| e.into_inner()).take() {
                job();
            }
        });
    if spawned.is_err()
        && let Some(job) = job.lock().unwrap_or_else(|e| e.into_inner()).take()
    {
        job();
    }
}

// The two heap types have different budgets and mapping requirements.
// Do not let system memory occupancy prevent a VRAM allocation or vice
// versa. A slab never reuses a range, so a partial copy still starts zeroed.
static SHARED_COUNTS: Counts = Counts {
    live: AtomicU64::new(0),
    kept: AtomicU64::new(0),
};
static SLABS: Mutex<Slabs<ID3D12Heap>> = Mutex::new(Slabs::new(&COUNTS));
static SHARED: Mutex<Slabs<ID3D12Heap>> = Mutex::new(Slabs::new(&SHARED_COUNTS));

fn copy_slab_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        if let Ok(v) = crate::env_var("COPY_SLAB") {
            let trimmed = v.trim();
            if matches!(trimmed.to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no") {
                return false;
            }
            if matches!(trimmed.to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes") {
                return true;
            }
        }
        !crate::host::host().is_some_and(|h| h.glass_safe_device())
    })
}

/// A fresh range for an owned copy, or None to commit on its own.
pub(crate) fn place(size: u64) -> Option<(ID3D12Heap, u64, Placed)> {
    if !copy_slab_enabled() {
        return None;
    }
    place_in(&SLABS, size, make, false, spawn_ahead)
}

/// Adapted from larpcity/larp#5400. Retain the heap on the resource
/// itself before publishing it, including when it is a staging buffer
/// whose lifetime can extend past the shadow's.
pub(crate) fn shadow_buffer(size: u64, shared: bool) -> Option<(windows::Win32::Graphics::Direct3D12::ID3D12Resource, Placed)> {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if size == 0 || size > LARGEST || !crate::perf_flags::env_bool(&ON, "LARP_SHADOW_SLABS", "pool small shadow buffers") {
        return None;
    }
    let (heap, offset, placed) = if shared {
        place_in(&SHARED, size, make, true, spawn_ahead)?
    } else {
        place(size)?
    };
    let buffer = crate::host::host()?.uav_buffer_from(&heap, offset, size)?;
    if !crate::poolheap::hold(&buffer, &heap) {
        return None;
    }
    crate::host::note_buffer(if shared { "shared" } else { "unordered access" }, &buffer, size);
    Some((buffer, placed))
}

fn properties(shared: bool) -> D3D12_HEAP_PROPERTIES {
    use windows::Win32::Graphics::Direct3D12::{
        D3D12_CPU_PAGE_PROPERTY_WRITE_BACK, D3D12_HEAP_TYPE_CUSTOM, D3D12_MEMORY_POOL_L0,
    };
    if shared {
        D3D12_HEAP_PROPERTIES {
            Type: D3D12_HEAP_TYPE_CUSTOM,
            CPUPageProperty: D3D12_CPU_PAGE_PROPERTY_WRITE_BACK,
            MemoryPoolPreference: D3D12_MEMORY_POOL_L0,
            ..Default::default()
        }
    } else {
        D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() }
    }
}

fn make(shared: bool) -> Option<ID3D12Heap> {
    let host = crate::host::host()?;
    let counts = if shared { &SHARED_COUNTS } else { &COUNTS };
    let desc = D3D12_HEAP_DESC {
        SizeInBytes: HEAP,
        Properties: properties(shared),
        Alignment: 0,
        Flags: D3D12_HEAP_FLAG_ALLOW_ONLY_BUFFERS,
    };
    let mut heap: Option<ID3D12Heap> = None;
    // SAFETY: plain creation.
    let made = unsafe { host.device.CreateHeap(&desc, &mut heap) };
    let Some(heap) = made.as_ref().ok().and(heap) else {
        static SAID: [std::sync::Once; 2] = [const { std::sync::Once::new() }; 2];
        SAID[usize::from(shared)].call_once(|| {
            tracing::warn!(error = ?made.err(), shared, "host copies: no heap to place them in: each is made on its own (said once)")
        });
        return None;
    };
    crate::hostmem::heap(crate::hostmem::Pool::Copies, &heap);
    crate::host::name(&heap, || if shared { "shared buffer copies".to_owned() } else { "GPU buffer copies".to_owned() });
    tracing::debug!(
        shared,
        live_mb = counts.live.load(Relaxed) >> 20,
        kept_mb = counts.kept.load(Relaxed) >> 20,
        "host copies: a heap made for buffer copies"
    );
    Some(heap)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts() -> &'static Counts {
        Box::leak(Box::default())
    }

    #[test]
    fn shared_placements_match_the_committed_buffer_mapping_and_have_their_own_budget() {
        use windows::Win32::Graphics::Direct3D12::*;
        let shared = properties(true);
        assert_eq!(shared.Type, D3D12_HEAP_TYPE_CUSTOM);
        assert_eq!(shared.CPUPageProperty, D3D12_CPU_PAGE_PROPERTY_WRITE_BACK);
        assert_eq!(shared.MemoryPoolPreference, D3D12_MEMORY_POOL_L0);
        assert_eq!(properties(false).Type, D3D12_HEAP_TYPE_DEFAULT);
        assert!(!std::ptr::eq(&COUNTS, &SHARED_COUNTS));
        assert!(shadow_buffer(0, true).is_none());
        assert!(shadow_buffer(LARGEST + 1, false).is_none());
    }

    #[test]
    fn copies_are_placed_one_after_another_on_64_kib() {
        assert_eq!(fit(0, 1), Some((0, ALIGN)));
        assert_eq!(fit(ALIGN, 3 * ALIGN), Some((ALIGN, 4 * ALIGN)));
        assert_eq!(fit(ALIGN + 1, ALIGN), Some((2 * ALIGN, 3 * ALIGN)));
    }

    #[test]
    fn a_copy_that_does_not_fit_asks_for_a_new_heap() {
        assert_eq!(fit(HEAP - ALIGN, ALIGN), Some((HEAP - ALIGN, HEAP)));
        assert_eq!(fit(HEAP - ALIGN, ALIGN + 1), None);
        assert_eq!(fit(HEAP, 1), None);
        assert_eq!(fit(u64::MAX - 1, ALIGN), None);
    }

    #[test]
    fn the_largest_copy_fits_a_fresh_heap_many_times() {
        const { assert!(LARGEST <= HEAP / 16) };
        assert_eq!(fit(0, LARGEST), Some((0, LARGEST)));
    }

    static MADE: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);

    fn heap(_: bool) -> Option<u32> {
        Some(MADE.fetch_add(1, Relaxed))
    }

    fn no_heap(_: bool) -> Option<u32> {
        None
    }

    fn slabs(c: &'static Counts) -> &'static Mutex<Slabs<u32>> {
        Box::leak(Box::new(Mutex::new(Slabs::new(c))))
    }

    /// Places with the heap ahead made at once.
    fn place(s: &'static Mutex<Slabs<u32>>, size: u64, make: fn(bool) -> Option<u32>) -> Option<(u32, u64, Placed)> {
        place_in(s, size, make, false, |job| job())
    }

    #[test]
    fn copies_and_heaps_are_counted_until_let_go() {
        let c = counts();
        let s = slabs(c);
        let a = place(s, 1, heap).unwrap();
        let b = place(s, ALIGN + 1, no_heap).unwrap();
        assert_eq!((a.0, a.1, b.0, b.1), (a.0, 0, a.0, ALIGN));
        assert_eq!(
            (c.live.load(Relaxed), c.kept.load(Relaxed)),
            (3 * ALIGN, HEAP)
        );
        assert!(place(s, LARGEST + 1, no_heap).is_none());
        drop((a, b));
        assert_eq!(c.live.load(Relaxed), 0);
        // The heap placed in now is still kept.
        assert_eq!(c.kept.load(Relaxed), HEAP);
        lock_static(s).now = None;
        assert_eq!(c.kept.load(Relaxed), 0);
    }

    /// Past half the heap the next is made ahead and counted; the copy that
    /// does not fit goes in it with no heap made then.
    #[test]
    fn the_next_heap_is_made_ahead_and_taken_when_the_last_is_full() {
        let c = counts();
        let s = slabs(c);
        let mut held = Vec::new();
        held.push(place(s, LARGEST, heap).unwrap());
        let first = held[0].0;
        for _ in 1..HEAP / LARGEST {
            // In the same heap; past its half, the next is made ahead.
            let p = place(s, LARGEST, heap).unwrap();
            assert_eq!(p.0, first);
            held.push(p);
        }
        // Full, and the next heap made ahead.
        assert!(lock_static(s).spare.is_some());
        assert_eq!(c.kept.load(Relaxed), 2 * HEAP);
        // No heap may be made now: the one made ahead is taken.
        let next = place(s, LARGEST, no_heap).unwrap();
        assert_ne!(next.0, first);
        assert_eq!(next.1, 0);
        drop(held);
        drop(next);
        let mut g = lock_static(s);
        g.now = None;
        g.spare = None;
        drop(g);
        assert_eq!((c.live.load(Relaxed), c.kept.load(Relaxed)), (0, 0));
    }

    /// A heap the host refuses gives its share back, made ahead or not.
    #[test]
    fn a_heap_refused_gives_its_share_back() {
        let c = counts();
        let s = slabs(c);
        assert!(place(s, ALIGN, no_heap).is_none());
        assert_eq!(c.kept.load(Relaxed), 0);
        let mut g = lock_static(s);
        g.now = Some(Now {
            heap: 7,
            next: HEAP / 2,
            book: Arc::new(Book { counts: c }),
        });
        c.kept.fetch_add(HEAP, Relaxed);
        assert!(g.ahead());
        assert_eq!(c.kept.load(Relaxed), 2 * HEAP);
        g.ahead_made(None);
        assert!(!g.making && g.spare.is_none());
        assert_eq!(c.kept.load(Relaxed), HEAP);
    }

    /// Threads placing at once all get distinct ranges, and the counts
    /// come back to nothing.
    #[test]
    fn threads_placing_at_once_never_share_a_range() {
        let c = counts();
        let s = slabs(c);
        let all: Vec<Vec<(u32, u64, Placed)>> = std::thread::scope(|scope| {
            let workers: Vec<_> = (0..8)
                .map(|_| scope.spawn(move || (0..400).filter_map(|_| place_in(s, ALIGN, heap, false, spawn_ahead)).collect()))
                .collect();
            workers.into_iter().map(|w| w.join().unwrap()).collect()
        });
        let mut ranges: Vec<(u32, u64)> = all.iter().flatten().map(|p| (p.0, p.1)).collect();
        let n = ranges.len();
        assert!(n > 0);
        ranges.sort_unstable();
        ranges.dedup();
        assert_eq!(ranges.len(), n, "a range placed twice");
        drop(all);
        // Wait for a heap made ahead on its thread to land.
        for _ in 0..1000 {
            if !lock_static(s).making {
                break;
            }
            std::thread::yield_now();
        }
        let mut g = lock_static(s);
        g.now = None;
        g.spare = None;
        drop(g);
        assert_eq!((c.live.load(Relaxed), c.kept.load(Relaxed)), (0, 0));
    }

    /// Places 200,000 copies of 64 KiB, the `n`th let go `life(n)` copies
    /// later (never for `None`), and checks after each that the heaps kept
    /// stay within twice the most copies alive so far, the slack and the
    /// heap being filled. Returns the copies placed, those left to commit,
    /// and the bytes of copies alive and of heaps kept at the end.
    fn churn(life: impl Fn(u32) -> Option<u32>) -> (u32, u32, u64, u64) {
        let c = counts();
        let s = slabs(c);
        let mut alive: std::collections::BTreeMap<u32, Vec<Placed>> = Default::default();
        let mut forever = Vec::new();
        let (mut placed, mut committed, mut most) = (0, 0, 0);
        for n in 0..200_000u32 {
            alive.remove(&n);
            match place(s, ALIGN, heap) {
                Some((_, _, p)) => {
                    placed += 1;
                    match life(n) {
                        Some(l) => alive.entry(n + l.max(1)).or_default().push(p),
                        None => forever.push(p),
                    }
                }
                None => committed += 1,
            }
            let (live, kept) = (c.live.load(Relaxed), c.kept.load(Relaxed));
            most = most.max(live);
            assert!(
                kept <= 2 * most + SLACK + HEAP,
                "kept {kept} most alive {most} at {n}"
            );
        }
        (
            placed,
            committed,
            c.live.load(Relaxed),
            c.kept.load(Relaxed),
        )
    }

    /// Copies let go after a few hundred others, as a frame's are: all are
    /// placed.
    #[test]
    fn short_lived_copies_are_all_placed() {
        let (placed, committed, _, kept) = churn(|n| Some(200 + n % 300));
        assert_eq!((placed, committed), (200_000, 0));
        // The copies of about two heaps alive at the end.
        assert!(kept <= 3 * HEAP, "kept {kept}");
    }

    /// Lifetimes from one copy to about 100,000, spread: the heaps kept stay
    /// within the bound, and every copy is placed or committed.
    #[test]
    fn staggered_lifetimes_stay_within_the_bound() {
        let (placed, committed, _, _) = churn(|n| Some(n.wrapping_mul(2_654_435_761) % 100_000));
        assert_eq!(placed + committed, 200_000);
    }

    /// One copy in seven kept for good pins every heap: past the bound the
    /// rest are committed on their own, and the heaps kept stay within it.
    #[test]
    fn copies_kept_for_good_fall_back_to_their_own_buffers() {
        let (placed, committed, _, _) = churn(|n| (n % 7 != 0).then_some(300));
        assert!(
            placed > 0 && committed > 0,
            "placed {placed} committed {committed}"
        );
    }
}
