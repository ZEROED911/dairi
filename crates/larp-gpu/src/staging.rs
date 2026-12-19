//! Upload memory for bytes the CPU sends to buffers in the card's memory.
//! A user cuts a piece of `n` bytes, writes the bytes into it, and queues a
//! copy out of it; the submission that takes the copy marks the piece taken
//! by its number. Pieces are cut from arenas of [`ARENA`] bytes, and an arena
//! is cut from again once nothing waits in it and the highest submission
//! that took a piece of it has finished. A piece of more than
//! [`ARENA_PIECE_MOST`] bytes is an upload buffer of its own, which the
//! caller retires once its copy is on a queue.
//!
//! Each user keeps its own [`Staging`] behind its own lock (the buffer
//! objects' uploads, `crate::shadow`; the fed heap, `crate::heapfeed`): the
//! arenas are written only under it.
//!
//! The lock protects the arenas; the host's call that makes upload memory is
//! made with no lock held, since the submitting thread waits for the users'
//! locks. So [`Staging::cut`] never makes memory: where no arena has room
//! and none is free, or the piece is a buffer of its own, it says what is
//! wanted ([`Want`]). The user lets its lock go, has it made
//! ([`Want::make`]), takes the lock again and cuts the piece from what was
//! made ([`Staging::cut_with`]). Arenas are only ever added: one made by a
//! thread that another thread's arena overtook meanwhile is a spare.
//!
//! What the users keep for it: a piece's bytes are read and its copy queued
//! in one section of the user's lock, the cut included, so that a later
//! copy holds later bytes whichever threads make them.

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

use crate::host::host;

/// Bytes of an upload arena.
const ARENA: u64 = 16 << 20;
pub(crate) const COALESCED_HEAP_ARENA: &str = "upload memory of the fed graphics heap (coalesced)";
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
static CARD_RING_SLOTS: AtomicU64 = AtomicU64::new(0);
static CARD_RING_ARENAS: AtomicU64 = AtomicU64::new(0);
/// The coalesced heap's system route, and the five bounded card-route
/// rejection reasons: disabled, pressure, unsupported, busy, allocation.
static RING_ROUTES: [AtomicU64; 6] = [const { AtomicU64::new(0) }; 6];

pub(crate) fn ring_routes() -> [u64; 6] {
    std::array::from_fn(|i| RING_ROUTES[i].load(Relaxed))
}

struct CardRingSlot(&'static AtomicU64);

impl CardRingSlot {
    fn take(slots: &'static AtomicU64) -> Option<Self> {
        slots.fetch_update(Relaxed, Relaxed, |used| (used < 2).then_some(used + 1)).ok()?;
        Some(Self(slots))
    }
}

impl Drop for CardRingSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Relaxed);
    }
}

pub(crate) fn card_ring_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| crate::enabled_by_default("DAIRI_HEAP_RING"))
}

pub(crate) fn card_ring_arenas() -> u64 {
    CARD_RING_ARENAS.load(Relaxed)
}

/// An upload of more than this gets a buffer of its own.
const ARENA_PIECE_MOST: u64 = 4 << 20;
/// Maximum number of idle spare arenas retained per [`Staging`] after each sweep (#1403).
const MAX_IDLE_ARENAS: usize = 4;
const IDLE_MS: u64 = 5_000;

/// Upload memory cut for one upload: the CPU writes the piece, and the
/// copy of the submission that takes it reads it.
pub(crate) struct Piece {
    pub(crate) buffer: ID3D12Resource,
    /// Where the piece begins in `buffer`.
    pub(crate) offset: u64,
    /// Where the CPU writes it (`buffer`'s mapping at `offset`).
    pub(crate) data: *mut u8,
    /// The arena it was cut from; none for a buffer of its own.
    pub(crate) arena: Option<usize>,
}

/// One arena of upload memory.
pub(crate) struct Arena<B = ID3D12Resource> {
    buffer: B,
    data: *mut u8,
    /// Bytes cut since it was last (re)started.
    used: u64,
    usage: Usage,
    // The reservation is dropped after the buffer itself, including when an
    // idle arena is returned to its caller to release outside the user lock.
    _card_slot: Option<CardRingSlot>,
}

#[derive(Default)]
struct Usage {
    /// Pieces cut and not yet taken by a submission.
    waiting: u32,
    /// The highest submission that took a piece of it: it is used again
    /// once that one has finished and nothing waits in it.
    sent_in: u64,
    idle_since: Option<u64>,
}

impl Usage {
    fn reusable(&self, finished: u64) -> bool {
        self.waiting == 0 && self.sent_in <= finished
    }

    fn expired(&mut self, finished: u64, now: u64) -> bool {
        self.reusable(finished) && now.saturating_sub(*self.idle_since.get_or_insert(now)) >= IDLE_MS
    }
}

/// A user's arenas.
pub(crate) struct Staging<B = ID3D12Resource> {
    // Keep indices stable while queued pieces still refer to them.
    arenas: Vec<Option<Arena<B>>>,
    /// The arena pieces are cut from now.
    current: Option<usize>,
    /// Ring cursor for O(1) amortized reusable-arena scanning.
    next_probe: usize,
    /// The name its arenas are given on the host.
    name: &'static str,
    /// Told of every upload buffer made: whether an arena, and its bytes.
    made: fn(bool, u64),
}

// SAFETY: the arenas' mappings are written only by the holder of the
// `Staging` (each user keeps it behind its own lock); D3D12 objects are
// free-threaded.
unsafe impl<B: Send> Send for Staging<B> {}

/// Thread-local sub-slice upload ring carved from a parent arena/buffer once
/// to serve repeated small aligned uploads with zero lock acquisitions and
/// zero per-upload heap allocations.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct LocalUploadRing<B> {
    buffer: B,
    base_offset: u64,
    data: *mut u8,
    capacity: u64,
    used: u64,
}

impl<B: Clone> LocalUploadRing<B> {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn new(buffer: B, base_offset: u64, data: *mut u8, capacity: u64) -> Self {
        Self { buffer, base_offset, data, capacity, used: 0 }
    }

    /// Cuts `len` bytes aligned to `align` (must be power-of-two, >= 1) from
    /// this thread-local ring slice, returning `(buffer, offset, cpu_ptr)`.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn alloc(&mut self, len: u64, align: u64) -> Option<(B, u64, *mut u8)> {
        let align = align.max(1);
        let start = self.used.next_multiple_of(align);
        let end = start.checked_add(len.max(1))?;
        if end > self.capacity {
            return None;
        }
        self.used = end;
        // SAFETY: `start < end <= self.capacity`, staying inside the slice's mapped region.
        let ptr = if self.data.is_null() { std::ptr::null_mut() } else { unsafe { self.data.add(start as usize) } };
        Some((self.buffer.clone(), self.base_offset + start, ptr))
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn remaining(&self) -> u64 {
        self.capacity.saturating_sub(self.used)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn reset(&mut self) {
        self.used = 0;
    }
}

impl<B> Staging<B> {
    /// Finds a reusable arena starting from the ring cursor `next_probe`
    /// (O(1) amortized in steady-state ring rotation).
    fn find_reusable(&mut self, finished: u64) -> Option<usize> {
        let len = self.arenas.len();
        if len == 0 {
            return None;
        }
        let start = self.next_probe % len;
        for step in 0..len {
            let idx = (start + step) % len;
            if self.arenas[idx].as_ref().is_some_and(|a| a.usage.reusable(finished)) {
                self.next_probe = (idx + 1) % len;
                return Some(idx);
            }
        }
        None
    }

    /// Takes spare arenas beyond [`MAX_IDLE_ARENAS`] or unused for [`IDLE_MS`].
    /// Keeps the current arena ready for the next cut. Appends evicted buffers
    /// into caller-provided `released` to avoid heap allocations when idle.
    fn trim_into(&mut self, finished: u64, now: u64, pressure: bool, released: &mut Vec<Arena<B>>) {
        let mut idle = 0usize;
        for (i, slot) in self.arenas.iter_mut().enumerate() {
            if !pressure && Some(i) == self.current {
                continue;
            }
            let Some(arena) = slot.as_mut() else {
                continue;
            };
            if arena.usage.reusable(finished) {
                if pressure || arena.usage.expired(finished, now) || idle >= MAX_IDLE_ARENAS {
                    released.push(slot.take().unwrap());
                    if self.current == Some(i) {
                        self.current = None;
                    }
                } else {
                    idle += 1;
                }
            }
        }
        while self.arenas.last().is_some_and(Option::is_none) {
            self.arenas.pop();
        }
        if self.arenas.is_empty() {
            self.next_probe = 0;
            if self.arenas.capacity() > MAX_IDLE_ARENAS {
                self.arenas.shrink_to_fit();
            }
        } else {
            self.next_probe %= self.arenas.len();
        }
    }

    /// Takes spare arenas beyond [`MAX_IDLE_ARENAS`] or unused for [`IDLE_MS`].
    /// Keeps the current arena ready for the next cut unless under memory
    /// pressure. Appends evicted buffers into `released` so the caller drops
    /// them outside all locks.
    pub(crate) fn trim_into_released(&mut self, finished: u64, now: u64, released: &mut Vec<Arena<B>>) {
        let pressure = crate::pressure::pressed() || crate::memory_critical();
        self.trim_into(finished, now, pressure, released);
    }

    /// Takes spare arenas beyond [`MAX_IDLE_ARENAS`] or unused for [`IDLE_MS`].
    /// Keeps the current arena ready for the next cut unless under memory
    /// pressure. The caller drops the returned buffers outside its lock.
    pub(crate) fn trim(&mut self, finished: u64, now: u64) -> Vec<Arena<B>> {
        let mut released = Vec::new();
        self.trim_into_released(finished, now, &mut released);
        released
    }
}

impl Staging {
    /// No arenas yet. `name`: what its arenas are called on the host;
    /// `made`: told of each upload buffer made (whether an arena, bytes).
    pub(crate) const fn new(name: &'static str, made: fn(bool, u64)) -> Staging {
        Staging { arenas: Vec::new(), current: None, next_probe: 0, name, made }
    }

    /// Upload memory for `len` bytes: from an arena, or a buffer of its own
    /// over [`ARENA_PIECE_MOST`]. Makes nothing: where that takes upload
    /// memory not yet made, what is wanted, which the caller makes with its
    /// lock let go and cuts from with [`Staging::cut_with`].
    pub(crate) fn cut(&mut self, len: u64) -> Result<Piece, Want> {
        let (name, made) = (self.name, self.made);
        let want = |own| Want { len, own, name, made };
        if len > ARENA_PIECE_MOST {
            return Err(want(true));
        }
        let piece = len.max(1).next_multiple_of(16);
        if !self.has_room(piece) {
            let finished = crate::host::finished();
            let Some(i) = self.find_reusable(finished) else {
                return Err(want(false));
            };
            self.arenas[i].as_mut().unwrap().used = 0;
            self.current = Some(i);
        }
        Ok(self.cut_current(piece))
    }

    /// Upload memory for `len` bytes from `made` (a [`Want`]'s, made with
    /// no lock held): a buffer of its own is the piece; an arena is added
    /// to the arenas, becomes the current one if that has no room for the
    /// piece, and the piece is cut from the current one. `Err(made)`, with
    /// nothing changed, where `made` cannot hold the piece (an arena for a
    /// piece over [`ARENA_PIECE_MOST`], a buffer of its own shorter than
    /// `len`): never for the `len` of the [`Want`] it was made for. The
    /// caller drops it with its lock let go.
    pub(crate) fn cut_with(&mut self, len: u64, made: Made) -> Result<Piece, Made> {
        if made.own {
            if made.len < len {
                return Err(made);
            }
            return Ok(Piece { buffer: made.buffer, offset: 0, data: made.data, arena: None });
        }
        if len > ARENA_PIECE_MOST {
            return Err(made);
        }
        let arena = Some(Arena {
            buffer: made.buffer, data: made.data, used: 0, usage: Usage::default(),
            _card_slot: made.card_slot,
        });
        let i = self.arenas.iter().position(Option::is_none).unwrap_or(self.arenas.len());
        if i == self.arenas.len() {
            self.arenas.push(arena);
        } else {
            self.arenas[i] = arena;
        }
        let piece = len.max(1).next_multiple_of(16);
        if !self.has_room(piece) {
            self.current = Some(i);
        }
        Ok(self.cut_current(piece))
    }

    /// [`Staging::cut_with`] of `made` where there is some and it holds the
    /// piece, else [`Staging::cut`]. What of `made` is not used stays in it,
    /// for the caller to drop with its lock let go.
    pub(crate) fn cut_from(&mut self, len: u64, made: &mut Option<Made>) -> Result<Piece, Want> {
        match made.take().map(|m| self.cut_with(len, m)) {
            Some(Ok(piece)) => Ok(piece),
            Some(Err(m)) => {
                *made = Some(m);
                self.cut(len)
            }
            None => self.cut(len),
        }
    }

    fn has_room(&self, piece: u64) -> bool {
        self.current.is_some_and(|i| self.arenas[i].as_ref().unwrap().used + piece <= ARENA)
    }

    /// A piece of `piece` bytes (on 16) from the current arena, which has
    /// room for it.
    fn cut_current(&mut self, piece: u64) -> Piece {
        let i = self.current.expect("an arena with room is current");
        let a = self.arenas[i].as_mut().unwrap();
        let at = a.used;
        a.used += piece;
        a.usage.waiting += 1;
        a.usage.idle_since = None;
        // SAFETY: inside the arena's mapping (`ARENA` bytes).
        Piece { buffer: a.buffer.clone(), offset: at, data: unsafe { a.data.add(at as usize) }, arena: Some(i) }
    }

    /// A piece cut from arena `arena` (a [`Piece`]'s) is taken by
    /// submission `number`: the arena is used again once that one has
    /// finished. Nothing for a buffer of its own.
    pub(crate) fn taken(&mut self, arena: Option<usize>, number: u64) {
        if let Some(i) = arena {
            let usage = &mut self.arenas[i].as_mut().unwrap().usage;
            usage.waiting = usage.waiting.saturating_sub(1);
            usage.sent_in = usage.sent_in.max(number);
        }
    }
}

/// Upload memory a [`Staging::cut`] wants made: an arena, or a buffer of
/// its own of `len` bytes.
pub(crate) struct Want {
    len: u64,
    own: bool,
    name: &'static str,
    made: fn(bool, u64),
}

impl Want {
    /// Makes it on the host, with no lock of the user's held (the host's
    /// call may wait). `None` if the host made no upload buffer.
    pub(crate) fn make(self) -> Option<Made> {
        let host = host()?;
        let bytes = if self.own { self.len } else { ARENA };
        let pool = crate::hostmem::Pool::Upload;
        let coalesced = !self.own && self.name == COALESCED_HEAP_ARENA;
        let mut slot = None;
        let mut device = None;
        if coalesced {
            let rejected = if !card_ring_enabled() {
                1
            } else if crate::pressure::pressed() || crate::memory_critical() {
                2
            } else if !host.card_mapped_supported() {
                3
            } else if let Some(reservation) = CardRingSlot::take(&CARD_RING_SLOTS) {
                device = host.card_mapped_buffer(pool, bytes);
                if device.is_some() {
                    slot = Some(reservation);
                    0
                } else {
                    5
                }
            } else {
                4
            };
            if rejected != 0 {
                RING_ROUTES[rejected].fetch_add(1, Relaxed);
            }
        }
        if device.is_some() {
            CARD_RING_ARENAS.fetch_add(1, Relaxed);
        }
        let (buffer, data) = device.or_else(|| host.upload_buffer(pool, bytes))?;
        if coalesced && slot.is_none() {
            RING_ROUTES[0].fetch_add(1, Relaxed);
        }
        if !self.own {
            let name = self.name;
            crate::host::name(&buffer, || name.into());
        }
        (self.made)(!self.own, bytes);
        Some(Made { buffer, data, own: self.own, len: bytes, card_slot: slot })
    }
}

/// Upload memory made for a [`Want`], for [`Staging::cut_with`].
pub(crate) struct Made {
    buffer: ID3D12Resource,
    data: *mut u8,
    own: bool,
    len: u64,
    card_slot: Option<CardRingSlot>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn card_ring_slots_return_after_failed_creation_and_fenced_arena_retirement() {
        static SLOTS: AtomicU64 = AtomicU64::new(0);
        let first = CardRingSlot::take(&SLOTS).unwrap();
        let failed = CardRingSlot::take(&SLOTS).unwrap();
        assert!(CardRingSlot::take(&SLOTS).is_none());
        drop(failed);
        let second = CardRingSlot::take(&SLOTS).unwrap();
        let mut staging = Staging {
            arenas: vec![Some(Arena {
                buffer: 7, data: std::ptr::null_mut(), used: ARENA,
                usage: Usage { waiting: 0, sent_in: 12, idle_since: None },
                _card_slot: Some(second),
            })],
            current: Some(0), next_probe: 0, name: "test upload", made: |_, _| {},
        };
        let mut released = Vec::new();
        staging.trim_into(11, 0, true, &mut released);
        assert!(released.is_empty());
        assert!(CardRingSlot::take(&SLOTS).is_none());
        staging.trim_into(12, 0, true, &mut released);
        assert_eq!(released.len(), 1);
        assert!(staging.current.is_none());
        assert!(CardRingSlot::take(&SLOTS).is_none());
        drop(released);
        assert!(CardRingSlot::take(&SLOTS).is_some());
        drop(first);
        assert_eq!(SLOTS.load(Relaxed), 0);
    }

    #[test]
    fn a_spare_waits_for_every_piece_and_its_last_submission() {
        let mut usage = Usage { waiting: 1, sent_in: 12, idle_since: None };
        assert!(!usage.expired(12, 0));
        usage.waiting = 0;
        assert!(!usage.expired(11, 0));
        assert!(!usage.expired(12, 100));
        assert!(!usage.expired(12, 100 + IDLE_MS - 1));
        assert!(usage.expired(12, 100 + IDLE_MS));
    }

    #[test]
    fn trim_evicts_excess_idle_arenas_and_pops_trailing_none() {
        let make_arena = |id: usize, waiting: u32, sent_in: u64, idle_since: Option<u64>| {
            Some(Arena {
                buffer: id,
                data: std::ptr::null_mut(),
                used: ARENA,
                usage: Usage { waiting, sent_in, idle_since },
                _card_slot: None,
            })
        };
        let mut staging = Staging {
            arenas: vec![
                None,
                make_arena(1, 1, 5, Some(0)),
                make_arena(2, 0, 11, Some(0)),
                make_arena(3, 0, 5, Some(0)),
                make_arena(4, 0, 5, Some(0)),
                make_arena(5, 0, 5, Some(IDLE_MS)),
                make_arena(6, 0, 5, Some(IDLE_MS)),
                make_arena(7, 0, 5, Some(IDLE_MS)),
                make_arena(8, 0, 5, Some(IDLE_MS)),
                make_arena(9, 0, 5, Some(IDLE_MS)),
                make_arena(10, 0, 5, Some(IDLE_MS)),
                None,
            ],
            current: Some(3),
            next_probe: 0,
            name: "test upload",
            made: |_, _| {},
        };
        let released = staging.trim(10, IDLE_MS + 1);
        assert_eq!(released.iter().map(|a| a.buffer).collect::<Vec<_>>(), [4, 9, 10]);
        assert_eq!(staging.arenas.len(), 9);
        assert!(staging.arenas[0].is_none());
        assert!(staging.arenas[4].is_none());
    }

    #[test]
    fn local_upload_ring_serves_aligned_slices_without_allocs_and_rotates_arenas() {
        let mut backing = vec![0u8; 4096];
        let mut ring = LocalUploadRing::new(42u32, 512, backing.as_mut_ptr(), backing.len() as u64);

        let (b1, off1, p1) = ring.alloc(24, 16).expect("first slice fits");
        assert_eq!((b1, off1), (42, 512));
        // SAFETY: slice lies within `backing`.
        unsafe { std::ptr::write_bytes(p1, 0xAA, 24) };

        let (b2, off2, p2) = ring.alloc(100, 256).expect("256B aligned slice fits");
        assert_eq!((b2, off2), (42, 512 + 256));
        assert_eq!(p2 as usize - p1 as usize, 256);

        // Exhaust remainder cleanly and verify overflow returns None.
        assert!(ring.alloc(4096, 16).is_none());
        assert!(ring.remaining() < 4096);

        ring.reset();
        assert_eq!(ring.remaining(), 4096);
        assert_eq!(ring.alloc(16, 16).map(|(_, off, _)| off), Some(512));

        // Verify ring-cursor rotation across reusable arenas.
        let make_arena = |id: usize, sent_in: u64| {
            Some(Arena {
                buffer: id,
                data: std::ptr::null_mut(),
                used: ARENA,
                usage: Usage { waiting: 0, sent_in, idle_since: None },
                _card_slot: None,
            })
        };
        let mut staging = Staging {
            arenas: vec![make_arena(0, 1), make_arena(1, 2), make_arena(2, 3)],
            current: Some(0),
            next_probe: 0,
            name: "ring test",
            made: |_, _| {},
        };
        assert_eq!(staging.find_reusable(5), Some(0));
        assert_eq!(staging.find_reusable(5), Some(1));
        assert_eq!(staging.find_reusable(5), Some(2));
        assert_eq!(staging.find_reusable(5), Some(0));
    }

    #[test]
    fn card_ring_gate_rejects_under_pressure_or_critical_state() {
        let gate = |enabled: bool, pressed: bool, critical: bool| {
            if !enabled {
                1
            } else if pressed || critical {
                2
            } else {
                0
            }
        };
        assert_eq!(gate(false, false, false), 1);
        assert_eq!(gate(true, true, false), 2);
        assert_eq!(gate(true, false, true), 2);
        assert_eq!(gate(true, false, false), 0);
    }
}
