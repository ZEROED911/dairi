//! List calls that only write down their arguments (`LARP_DEFER_LISTS=1`);
//! what they mean is worked out by threads of ours, beside the title's.
//!
//! Why: the title's render workers spend most of their time inside our
//! translation of its list calls. An xperf at a heavy spot (12/07,
//! larp-r4-720p): six recording threads about 55% busy each, 72% of their
//! time inside larp and the driver below it, 28% in the title's own code;
//! the title's submitting thread hands them a phase of work and waits for
//! all of them (66% of its time), so the frame is that loop, while the rest
//! of a 36-thread processor sits idle. On the console such a call writes a
//! few words into the list's memory and the card reads them when the list
//! runs. So it is here now: a call appends its arguments (and copies of what
//! they point at) to a stream of words; threads of ours run the stream, call
//! by call and in order, through the list methods there were before, on a
//! list of ours ([`Recording::back`]) the title never sees. They begin while
//! the title still records (every [`CHUNK`] words are handed over), many
//! lists at a time. A submission waits until its lists are translated
//! (`crate::queue` takes the lists of ours in their place).
//!
//! The design is ReVictory's thin lists (`victory_gpu::list::thin`), made
//! for larp's lists without its line of submissions: the title's submitting
//! thread waits at its submission, and translates the list itself if no
//! thread of ours has begun it.
//!
//! What may be looked at later than before, and why that is all right: all
//! that the console's card looks at when the list runs (descriptor heaps,
//! tables, constants, upload memory, indirect arguments) must stay as it is
//! until the list has run. What D3D12 reads at the call is copied at the
//! call: the arrays and structures passed, and the render target, depth and
//! clear views, whose slots may be written again right after. What the
//! title's thread told us just before the call (a table it filled,
//! `crate::tablefill::noted`; a root view's size, `crate::rootsize`) is
//! taken at the call. A rewrite of a global block's table, once a frame,
//! excludes draws taking snapshots of that table until the rewrite ends
//! ([`drain`]). The rewrite puts a null entry there for a moment.
//!
//! A method not written down here still works: its function reaches the
//! list through `with_state` / `host_list`, which wait until the stream so
//! far is translated and give it the list of ours ([`for_external`]).
//!
//! `LARP_DEFER_LISTS=auto`: lists are written down, and whether threads of
//! ours or the title's own translate them is tried and chosen while the
//! title runs ([`adapt`]).
//!
//! Translating threads: the logical processors less two, at most 8 (the
//! best of 4, 8, 16 and 32 at a heavy spot; more contend inside
//! translation).

use super::*;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::*};
use std::sync::{Arc, Condvar, Mutex, OnceLock};

use crate::draw::{IndexView, VertexView};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D12::D3D12_VIEWPORT;

/// Words after which a stream is handed to the translating threads (384:
/// the best of 128, 384, 1024 and 4096 at a heavy spot).
const CHUNK: usize = 384;
/// Tighter chunk thresholds under queue backlog or active submission waits so
/// workers and waiting relay threads split streams into finer units and avoid
/// multi-hundred-millisecond tail stalls.
const CHUNK_MEDIUM: usize = 256;
const CHUNK_FINE: usize = 192;

static PACER_CHUNK: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(CHUNK);
static PREP_EMA_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static THIN_WAIT_EMA_US: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn chunk() -> usize {
    CHUNK
}

#[inline]
fn adaptive_chunk_words(backlog: usize, has_waiters: bool) -> usize {
    if has_waiters || backlog > 6 {
        CHUNK_FINE
    } else if backlog >= 3 {
        CHUNK_MEDIUM
    } else {
        CHUNK
    }
}

fn update_pacer_ema(prep_us: u64, thin_wait_us: u64) -> usize {
    // 1/8 exponential moving average (~8-frame smoothing window).
    let prev_prep = PREP_EMA_US.load(Relaxed);
    let next_prep = if prev_prep == 0 {
        prep_us
    } else {
        (prev_prep * 7 + prep_us) / 8
    };
    PREP_EMA_US.store(next_prep, Relaxed);

    let prev_wait = THIN_WAIT_EMA_US.load(Relaxed);
    let next_wait = if prev_wait == 0 {
        thin_wait_us
    } else {
        (prev_wait * 7 + thin_wait_us) / 8
    };
    THIN_WAIT_EMA_US.store(next_wait, Relaxed);

    let target = if next_wait >= 4_000 || next_wait.saturating_mul(2) >= next_prep.max(1_000) {
        CHUNK_FINE
    } else if next_wait >= 1_500 {
        CHUNK_MEDIUM
    } else {
        CHUNK
    };
    PACER_CHUNK.store(target, Relaxed);
    target
}

#[inline]
fn adaptive_chunk_limit() -> usize {
    adaptive_chunk_words(READY_QUEUES.backlog(), READY_QUEUES.has_waiters())
        .min(PACER_CHUNK.load(Relaxed))
}

/// Translating threads with a lock of their own of each table ([`LOCKS`]);
/// more share the last.
const MOST_THREADS: usize = 32;

/// Whether list calls are only written down (`LARP_DEFER_LISTS=1`, with a
/// host device).
pub(crate) fn on() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let asked = crate::env_var("DEFER_LISTS").ok().map(|v| v.trim().to_ascii_lowercase());
        let auto = asked.as_deref() == Some("auto");
        // Default ON in VODKA (benchmarked +6.8% city FPS, 100% GPU util); opt out via `LARP_DEFER_LISTS=0`/`off`.
        let enabled = match asked.as_deref() {
            Some("0" | "off" | "false" | "no") => false,
            _ => true,
        };
        if !enabled {
            return false;
        }
        // Asked for but no host device yet: said, so a tester does not take a run without it
        // for one with it (jfm1894 on #3863; every caller today comes after the device).
        if crate::host::host().is_none() {
            tracing::warn!(asked = asked.as_deref(), "LARP_DEFER_LISTS asked for before the host device was made: off for this run");
            return false;
        }
        let _ = AUTO.set(auto);
        start();
        true
    })
}

mod adapt;
mod program;
pub(crate) use program::{Key as ProgramReplay, landed as program_landed};

/// `LARP_DEFER_LISTS=auto` ([`adapt`]).
static AUTO: OnceLock<bool> = OnceLock::new();
/// Whether threads of ours translate what is handed over now (always with
/// `LARP_DEFER_LISTS=1`; as [`adapt`] decides with `auto`).
static DEFERRING: AtomicBool = AtomicBool::new(true);
static ADAPT: Mutex<Option<adapt::Adapt>> = Mutex::new(None);

fn deferring() -> bool {
    DEFERRING.load(Relaxed)
}

/// A frame the title presented (`crate::host`'s meter): with
/// `LARP_DEFER_LISTS=auto`, tells [`adapt`], which may switch who translates.
pub(crate) fn frame(now: std::time::Instant, prep_us: u64, thin_wait_us: u64) {
    thread_local! {
        static REPLAY_REPORT: std::cell::Cell<Option<std::time::Instant>> = const { std::cell::Cell::new(None) };
    }
    if REPLAY_REPORT.get().is_none_or(|next| now >= next) {
        REPLAY_REPORT.set(Some(now + std::time::Duration::from_secs(5)));
        super::replay::report();
    }
    let _ = update_pacer_ema(prep_us, thin_wait_us);
    if !AUTO.get().copied().unwrap_or(false) {
        return;
    }
    let mut adapt = held(&ADAPT);
    let adapt = adapt.get_or_insert_with(|| {
        tracing::info!("deferred lists (auto): trying threads of ours and the title's own in turn");
        adapt::Adapt::new(now)
    });
    let verdict = adapt.frame(now, crate::draw::drawn());
    DEFERRING.store(adapt.defer(), Relaxed);
    if let Some(v) = verdict {
        tracing::info!(
            ours = v.defer,
            pairs = v.pairs,
            ours_better_in = v.wins,
            score_ours_over_titles = format_args!("{:.3}", v.ratio),
            "deferred lists (auto): {} translate for the next {} s",
            if v.defer { "threads of ours" } else { "the title's threads" },
            adapt::HOLD.as_secs(),
        );
    }
}

fn held<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Calls COM `IUnknown::AddRef` (vtable slot 1) on a non-null object pointer.
///
/// # Safety
/// `ptr` must be null or point to a live COM `Object` whose vtable slot 1 is `AddRef`.
#[inline]
unsafe fn com_add_ref(ptr: This) {
    if ptr.is_null() {
        return;
    }
    // SAFETY: every console/host COM object starts with a vtable pointer whose
    // slot 1 is `extern "system" fn(This) -> u32` (`AddRef`).
    let vtable = unsafe { (*ptr).table() };
    let add_ref: extern "system" fn(This) -> u32 = unsafe { std::mem::transmute(*vtable.add(1)) };
    add_ref(ptr);
}

/// Calls COM `IUnknown::Release` (vtable slot 2) on a non-null object pointer.
///
/// # Safety
/// `ptr` must match a prior [`com_add_ref`] call on a live COM `Object`.
#[inline]
unsafe fn com_release(ptr: This) {
    if ptr.is_null() {
        return;
    }
    let vtable = unsafe { (*ptr).table() };
    let release: extern "system" fn(This) -> u32 = unsafe { std::mem::transmute(*vtable.add(2)) };
    release(ptr);
}

fn release_refs(refs: Vec<usize>) {
    for ptr in refs {
        // SAFETY: every entry came from `Front::retain`, which called `com_add_ref`.
        unsafe { com_release(ptr as This) };
    }
}

/// 2-way set-associative COM pointer cache (`32 x 2 = 64` slots = 512 B) on
/// [`Front`] so alternating PSO/heap/resource binds never evict each other
/// even when two addresses hash to the same set.
const SEEN_REFS_SETS: usize = 32;

#[inline]
fn seen_ref_slot(addr: usize) -> usize {
    ((addr >> 4) ^ (addr >> 12)) & (SEEN_REFS_SETS - 1)
}

/// What a title list keeps: the recording being written and its words not
/// handed over yet.
pub(super) struct Front {
    recording: Option<Arc<Recording>>,
    words: Vec<u64>,
    /// COM objects (`Pipeline`, `Resource`, `Heap`, `Signature`, ...) referenced
    /// by `words` that have been `AddRef`d on the title thread and will move
    /// into [`Recording`]'s `inner.refs` at [`Self::hand_over`].
    refs: Vec<usize>,
    /// 2-way cache of COM pointers already retained for the active recording
    /// (cleared in [`Self::leave`]), slashing atomic refcount traffic across
    /// alternating PSO/heap/resource binds.
    seen_refs: [[usize; 2]; SEEN_REFS_SETS],
    closed: bool,
    submitted: bool,
    copy_candidate: bool,
    program_candidate: bool,
    program_ops: u16,
    /// Blocks [`allocate_upload`] handed out while nothing was recorded (the
    /// list closed): kept until the next reset, as without the deferral.
    unrecorded: Vec<Vec<u8>>,
}

impl Default for Front {
    fn default() -> Self {
        Front {
            recording: None,
            words: Vec::new(),
            refs: Vec::new(),
            seen_refs: [[0; 2]; SEEN_REFS_SETS],
            closed: false,
            submitted: false,
            copy_candidate: false,
            program_candidate: false,
            program_ops: 0,
            unrecorded: Vec::new(),
        }
    }
}

impl Drop for Front {
    fn drop(&mut self) {
        self.leave();
    }
}

impl Front {
    #[cfg(test)]
    pub(super) fn fixture_program(
        this: This, pipeline: This, compute: bool, target: u64, rect: RECT,
        bindings: Option<(This, [u64; 2], u64)>,
    ) {
        front(this).begin(0, pipeline);
        if !compute {
            topology(this, 4);
            let viewport = D3D12_VIEWPORT {
                Width: rect.right as f32, Height: rect.bottom as f32, MaxDepth: 1.0, ..Default::default()
            };
            viewports(this, 1, &viewport);
            scissors(this, 1, &rect);
            targets(this, 1, &target, 0, std::ptr::null());
        }
        if let Some((heap, _, output)) = bindings && compute {
            heaps(this, 1, &heap);
            compute_uav(this, 1, output);
        }
        for i in 0..32 {
            if let Some((_, inputs, _)) = bindings {
                if i % 16 == 0 {
                    let address = inputs[(i / 16) as usize];
                    root_view(this, compute, false, 0, address);
                    root_view(this, compute, false, 3, address);
                }
                if compute {
                    compute_constant(this, 2, i, 0);
                }
            }
            if compute { dispatch(this, 1, 1, 1); } else { draw(this, 3, 1, 0, 0); }
        }
    }

    #[cfg(test)]
    pub(super) fn fixture_compute_program(
        this: This, kind: u32, pipeline: This, heap: This, inputs: [u64; 2], output: u64,
    ) {
        front(this).begin(kind, pipeline);
        heaps(this, 1, &heap);
        compute_uav(this, 1, output);
        for i in 0..32 {
            if i % 16 == 0 {
                let address = inputs[(i / 16) as usize];
                compute_view(this, 0, address);
                root_view(this, true, false, 3, address);
            }
            compute_constant(this, 2, i, 0);
            dispatch(this, 1, 1, 1);
        }
    }

    #[cfg(test)]
    pub(super) fn fixture_image_program(this: This, pipeline: This, target: u64, heap: This, table: u64, layout: u64) {
        front(this).begin(0, pipeline);
        topology(this, 4);
        viewports(this, 1, &D3D12_VIEWPORT { Width: 64., Height: 4., MaxDepth: 1., ..Default::default() });
        scissors(this, 1, &RECT { left: 0, top: 0, right: 64, bottom: 4 });
        targets(this, 1, &target, 0, std::ptr::null());
        heaps(this, 1, &heap);
        crate::tablefill::filled(table, layout);
        graphics_table(this, 0, table);
        for _ in 0..32 { draw(this, 3, 1, 0, 0); }
    }

    #[cfg(test)]
    pub(super) fn fixture_async_program(this: This, pipeline: This, kind: u32, dst: This, src: This, handoff: bool) {
        use windows::Win32::Graphics::Direct3D12::{D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_RENDER_TARGET};
        front(this).begin(kind, pipeline);
        dispatch(this, 1, 1, 1);
        copy_resource(this, dst, src);
        if handoff {
            let transition = Barrier { kind: 0, flags: 0, first: dst,
                second: (D3D12_RESOURCE_STATE_COPY_DEST.0 as u64) << 32 | u64::from(u32::MAX),
                last: D3D12_RESOURCE_STATE_RENDER_TARGET.0 as u64 };
            barrier(this, 1, &transition);
            dispatch(this, 1, 1, 1);
        }
    }

    /// Pins a COM object pointer (`Pipeline`, `Resource`, `Heap`, `Signature`, ...)
    /// until this recording finishes translating or drops, preventing UAF on
    /// `larp-list-*` translator threads if the title frees the object early.
    #[inline]
    fn retain(&mut self, ptr: This) {
        if self.closed || self.recording.is_none() || ptr.is_null() {
            return;
        }
        let addr = ptr as usize;
        let slot = seen_ref_slot(addr);
        let pair = &mut self.seen_refs[slot];
        if pair[0] == addr || pair[1] == addr {
            return;
        }
        // SAFETY: title is actively passing this COM pointer into a list call.
        unsafe { com_add_ref(ptr) };
        self.refs.push(addr);
        let prev = self.seen_refs[slot][0];
        self.seen_refs[slot] = [addr, prev];
    }

    /// Lets go of the recording there is: one never submitted is not run
    /// any further (its calls are passed over).
    fn leave(&mut self) {
        if let Some(recording) = self.recording.take()
            && !self.submitted
        {
            recording.abandoned.store(true, Release);
        }
        self.words.clear();
        self.seen_refs.fill([0; 2]);
        let refs = std::mem::take(&mut self.refs);
        if !refs.is_empty() {
            release_refs(refs);
        }
    }

    /// Begins a recording, with `pipeline` bound.
    pub(super) fn begin(&mut self, kind: u32, pipeline: This) {
        self.leave();
        let recording = Arc::new(Recording::new(kind));
        self.recording = Some(recording);
        self.unrecorded.clear();
        self.closed = false;
        self.submitted = false;
        self.copy_candidate = kind == 0 && pipeline.is_null() && super::replay::enabled();
        self.program_candidate = (kind == 0 || kind == 2) && program::enabled();
        self.program_ops = 0;
        self.retain(pipeline);
        self.put(RESET, &[pipeline as u64]);
    }

    #[inline]
    fn put(&mut self, op: u64, args: &[u64]) {
        if self.closed || self.recording.is_none() {
            return;
        }
        if self.copy_candidate {
            let eligible = matches!(op, RESET | CLOSE)
                || op == Plain::COPY_RESOURCE as u64
                || op == Plain::COPY_RESOURCE_X as u64 && args[2] == 0;
            if !eligible || self.words.len() + args.len() + 2 > super::replay::MAX_WORDS {
                self.copy_candidate = false;
            }
        }
        self.check_program(op, 1 + args.len());
        self.words.push(op | (args.len() as u64) << 16);
        self.words.extend_from_slice(args);
        if !self.copy_candidate && !self.program_candidate && self.words.len() >= adaptive_chunk_limit() {
            self.hand_over();
        }
    }

    /// [`Self::put`] of some words and then the bytes of some things.
    fn put_with(&mut self, op: u64, args: &[u64], blobs: &[&[u8]]) {
        if self.closed || self.recording.is_none() {
            return;
        }
        self.copy_candidate = false;
        let limit = adaptive_chunk_limit();
        let needed = 1 + args.len() + blobs.iter().map(|b| b.len().div_ceil(8)).sum::<usize>();
        self.check_program(op, needed);
        if !self.program_candidate && !self.words.is_empty() && self.words.len().saturating_add(needed) > limit {
            self.hand_over();
        }
        let at = self.words.len();
        self.words.push(0);
        self.words.extend_from_slice(args);
        for blob in blobs {
            let from = self.words.len();
            self.words.resize(from + blob.len().div_ceil(8), 0);
            // SAFETY: the words just made hold the bytes; plain data.
            unsafe {
                std::ptr::copy_nonoverlapping(blob.as_ptr(), self.words.as_mut_ptr().add(from).cast(), blob.len())
            };
        }
        let len = (self.words.len() - at - 1) as u64;
        self.words[at] = op | len << 16;
        if !self.program_candidate && self.words.len() >= limit {
            self.hand_over();
        }
    }

    fn check_program(&mut self, op: u64, words: usize) {
        self.program_candidate = self.program_candidate
            && self.words.len() + words <= program::MAX_WORDS
            && program::packet(op);
        if self.program_candidate && matches!(op, n if n == Plain::DRAW as u64 || n == Plain::DISPATCH as u64) {
            self.program_ops = self.program_ops.saturating_add(1);
        }
    }

    fn hand_over(&mut self) {
        self.copy_candidate = false;
        self.program_candidate = false;
        let Some(recording) = &self.recording else { return };
        if self.words.is_empty() {
            return;
        }
        let fresh = take_word_buf();
        let words = std::mem::replace(&mut self.words, fresh);
        recording.handed.fetch_add(1, Release);
        let schedule = {
            let mut inner = held(&recording.inner);
            inner.chunks.push_back(words);
            if !inner.active && inner.chunks.len() == 1 {
                inner.notify_batch();
                if recording.waiters.load(Acquire) != 0 {
                    recording.moved.notify_all();
                }
            }
            if !self.refs.is_empty() {
                inner.refs.extend(self.refs.drain(..));
            }
            if !inner.active && !inner.queued {
                inner.queued = true;
                true
            } else {
                false
            }
        };
        if !schedule {
            // A thread (of ours, or the title's) is on it or it is already queued
            // and takes this chunk too, in order.
            return;
        }
        // Not deferring: translated here, at once, as without the deferral
        // ([`adapt`]). Not while this thread rewrites a global table: the
        // translation would wait for the rewrite it is inside.
        if !deferring() && !REWRITING.get() {
            {
                let mut inner = held(&recording.inner);
                inner.queued = false;
            }
            recording.clone().run_guarded();
            return;
        }
        READY_QUEUES.push(recording.clone());
    }

    fn close(&mut self) {
        if self.closed {
            return;
        }
        self.put(CLOSE, &[]);
        self.closed = true;
        self.program_candidate &= self.program_ops >= 2;
        if !self.program_candidate && (!self.copy_candidate || self.words.len() < super::replay::MIN_WORDS) {
            self.hand_over();
        }
    }

    fn prepare_submit(&mut self, recording: &Recording, eligible: bool) -> Option<Box<program::Key>> {
        if !self.copy_candidate && !self.program_candidate {
            return None;
        }
        if eligible && !REWRITING.get() {
            if self.copy_candidate && super::replay::install(&self.words, recording) {
                self.replayed();
                return None;
            }
            if self.program_candidate && let Some(probe) = program::Probe::resolve(recording.kind, &self.words) {
                if let Some(host) = probe.take(recording) {
                    program::install(recording, host, &probe);
                    self.replayed();
                    return None;
                }
                let key = probe.admit().map(Box::new);
                if let Some(key) = &key {
                    program::prepare(recording, key);
                }
                self.hand_over();
                return key;
            }
        }
        self.hand_over();
        None
    }

    fn replayed(&mut self) {
        self.copy_candidate = false;
        self.program_candidate = false;
        self.words.clear();
        release_refs(std::mem::take(&mut self.refs));
    }
}

/// Streams' memory to use again.
static WORDS: Mutex<Pool> = Mutex::new(Pool::new());

/// The most bytes of streams [`WORDS`] keeps: a stream is usually made with
/// `chunk() + 256` words (5 KiB), so 1,024 of them are 5 MiB. Without a
/// ceiling in bytes, 1,024 streams grown to `16 * CHUNK` words would be kept
/// for good (48 MiB).
const POOL_BYTES: usize = 8 << 20;

/// Streams kept to use again, at most 1,024 and [`POOL_BYTES`].
struct Pool {
    streams: Vec<Vec<u64>>,
    bytes: usize,
}

impl Pool {
    const fn new() -> Self {
        Pool { streams: Vec::new(), bytes: 0 }
    }

    fn take(&mut self) -> Option<Vec<u64>> {
        let s = self.streams.pop()?;
        self.bytes -= s.capacity() * 8;
        Some(s)
    }

    /// Keeps `s` if it fits; else it is freed.
    fn keep(&mut self, mut s: Vec<u64>) {
        let bytes = s.capacity() * 8;
        if self.streams.len() < 1024 && s.capacity() <= 16 * CHUNK && self.bytes + bytes <= POOL_BYTES {
            s.clear();
            self.bytes += bytes;
            self.streams.push(s);
        }
    }
}

/// Thread-local word-buffer cache so recording & translator threads recycle
/// 384-word chunks without hitting the global `WORDS` mutex on every hand-over.
const TLS_WORDS_MAX: usize = 8;
const TLS_WORDS_BATCH: usize = 4;

thread_local! {
    static TLS_WORDS: std::cell::RefCell<Vec<Vec<u64>>> = const { std::cell::RefCell::new(Vec::new()) };
}

fn take_word_buf() -> Vec<u64> {
    if let Ok(Some(buf)) = TLS_WORDS.try_with(|c| c.borrow_mut().pop()) {
        return buf;
    }
    let mut pulled = [const { None }; TLS_WORDS_BATCH];
    let mut n = 0;
    {
        let mut pool = held(&WORDS);
        while n < TLS_WORDS_BATCH {
            if let Some(s) = pool.take() {
                pulled[n] = Some(s);
                n += 1;
            } else {
                break;
            }
        }
    }
    if n == 0 {
        return Vec::with_capacity(chunk() + 256);
    }
    let first = pulled[0].take().unwrap();
    if n > 1 {
        let _ = TLS_WORDS.try_with(|c| {
            let mut local = c.borrow_mut();
            for slot in &mut pulled[1..n] {
                if let Some(s) = slot.take() {
                    local.push(s);
                }
            }
        });
    }
    first
}

fn give_back(streams: Vec<Vec<u64>>) {
    if streams.is_empty() {
        return;
    }
    let mut spill = Vec::new();
    let kept_local = TLS_WORDS.try_with(|c| {
        let mut local = c.borrow_mut();
        for mut s in streams {
            if s.capacity() <= 16 * CHUNK && local.len() < TLS_WORDS_MAX {
                s.clear();
                local.push(s);
            } else {
                spill.push(s);
            }
        }
    });
    if kept_local.is_err() || !spill.is_empty() {
        let mut words = held(&WORDS);
        for s in spill {
            words.keep(s);
        }
    }
}

/// Sharded work-stealing ready queues: eliminates single-mutex contention
/// across recording threads and translator workers while giving blocking
/// submissions a dedicated urgent queue drained first by every worker and thief.
const READY_SHARDS: usize = 4;
/// Shards made: [`READY_SHARDS`] are used unless `DAIRI_EXP_THIN_SHARDS8`.
const READY_SHARDS_MAX: usize = 8;

#[repr(align(64))]
struct ReadyShard {
    q: Mutex<VecDeque<Arc<Recording>>>,
    /// The queue's length, kept under its lock where [`ReadyMode::track_len`]:
    /// read without the lock to pass an empty shard.
    len: std::sync::atomic::AtomicUsize,
}

/// The ready queues' experiments, read once; both on by default since
/// v1.6.0, each turned off by its `DAIRI_EXP_*=0`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReadyMode {
    /// `DAIRI_EXP_THIN_SHARDS8` (default on): 8 shards instead of 4, empty shards passed
    /// by their atomic length, and Acquire/Release on the queued count with
    /// SeqCst fences where a worker parks and a push wakes it (in place of
    /// SeqCst on every count change).
    shards8: bool,
    /// `DAIRI_EXP_THIN_FAST_PROMOTE` (default on): a blocking submission's promotion
    /// ([`ReadyQueues::promote_batch`]) takes no shard lock when every
    /// recording it waits for is already done, and passes empty shards by
    /// their atomic length before taking their mutex.
    fast_promote: bool,
}

impl ReadyMode {
    const DEFAULT: ReadyMode = ReadyMode { shards8: true, fast_promote: true };
    /// Both turned off: the four shards up to v1.5.0.
    #[cfg(test)]
    const OFF: ReadyMode = ReadyMode { shards8: false, fast_promote: false };

    fn from_env() -> ReadyMode {
        let mode = ReadyMode {
            shards8: crate::exp_flag_default_on("THIN_SHARDS8"),
            fast_promote: crate::exp_flag_default_on("THIN_FAST_PROMOTE"),
        };
        if mode != ReadyMode::DEFAULT {
            tracing::info!(?mode, shards = mode.shards(), "thin lists: ready queue defaults turned off by DAIRI_EXP_*=0");
        }
        mode
    }

    fn shards(self) -> usize {
        if self.shards8 { READY_SHARDS_MAX } else { READY_SHARDS }
    }

    fn track_len(self) -> bool {
        self.shards8 || self.fast_promote
    }
}

struct ReadyQueues {
    urgent: Mutex<VecDeque<Arc<Recording>>>,
    shards: [ReadyShard; READY_SHARDS_MAX],
    mode: OnceLock<ReadyMode>,
    next_shard: std::sync::atomic::AtomicUsize,
    queued_count: std::sync::atomic::AtomicUsize,
    active_waiters: std::sync::atomic::AtomicUsize,
    sleeping: std::sync::atomic::AtomicUsize,
    wake_lock: Mutex<()>,
    work: Condvar,
}

impl ReadyQueues {
    const fn new() -> Self {
        ReadyQueues {
            urgent: Mutex::new(VecDeque::new()),
            shards: [const { ReadyShard { q: Mutex::new(VecDeque::new()), len: std::sync::atomic::AtomicUsize::new(0) } };
                READY_SHARDS_MAX],
            mode: OnceLock::new(),
            next_shard: std::sync::atomic::AtomicUsize::new(0),
            queued_count: std::sync::atomic::AtomicUsize::new(0),
            active_waiters: std::sync::atomic::AtomicUsize::new(0),
            sleeping: std::sync::atomic::AtomicUsize::new(0),
            wake_lock: Mutex::new(()),
            work: Condvar::new(),
        }
    }

    #[inline]
    fn mode(&self) -> ReadyMode {
        *self.mode.get_or_init(ReadyMode::from_env)
    }

    /// The shards in use.
    #[inline]
    fn shard_count(&self) -> usize {
        self.mode().shards()
    }

    /// One recording taken off a queue.
    #[inline]
    fn taken(&self, mode: ReadyMode) {
        self.queued_count.fetch_sub(1, if mode.shards8 { AcqRel } else { SeqCst });
    }

    /// Whether a worker may be parked, after this thread's change to the
    /// queued count (a push's, or a promotion's).
    #[inline]
    fn any_sleeping(&self, mode: ReadyMode) -> bool {
        if mode.shards8 {
            // Pairs with the fence in `wait_for_work`: of a push and a
            // worker going to sleep, one sees the other's change.
            std::sync::atomic::fence(SeqCst);
            self.sleeping.load(Relaxed) > 0
        } else {
            self.sleeping.load(SeqCst) > 0
        }
    }

    #[inline]
    fn backlog(&self) -> usize {
        self.queued_count.load(Relaxed)
    }

    #[inline]
    fn has_waiters(&self) -> bool {
        self.active_waiters.load(Relaxed) > 0
    }

    fn push(&self, rec: Arc<Recording>) {
        let mode = self.mode();
        let index = self.next_shard.fetch_add(1, Relaxed) & (mode.shards() - 1);
        let shard = &self.shards[index];
        {
            let mut q = held(&shard.q);
            rec.ready_shard.store(index as u8, Release);
            q.push_back(rec);
            if mode.track_len() {
                shard.len.fetch_add(1, Release);
            }
        }
        self.queued_count.fetch_add(1, if mode.shards8 { Release } else { SeqCst });
        if self.any_sleeping(mode) {
            let _guard = held(&self.wake_lock);
            self.work.notify_one();
        }
    }

    fn pop_or_steal(&self, preferred_shard: usize) -> Option<Arc<Recording>> {
        let mode = self.mode();
        if self.queued_count.load(Acquire) == 0 {
            return None;
        }
        if let Some(rec) = held(&self.urgent).pop_front() {
            self.taken(mode);
            return Some(rec);
        }
        let n = mode.shards();
        let base = preferred_shard & (n - 1);
        for offset in 0..n {
            let shard = &self.shards[(base + offset) & (n - 1)];
            // A push counts its shard's length before the queued count, so
            // a recording the count above holds shows in its shard's length.
            if mode.track_len() && shard.len.load(Acquire) == 0 {
                continue;
            }
            let popped = {
                let mut q = held(&shard.q);
                let popped = q.pop_front();
                if popped.is_some() && mode.track_len() {
                    shard.len.fetch_sub(1, Relaxed);
                }
                popped
            };
            if let Some(rec) = popped {
                self.taken(mode);
                return Some(rec);
            }
        }
        None
    }

    fn wait_for_work(&self, preferred_shard: usize) -> Arc<Recording> {
        loop {
            if let Some(rec) = self.pop_or_steal(preferred_shard) {
                return rec;
            }
            let mode = self.mode();
            let guard = held(&self.wake_lock);
            let queued = if mode.shards8 {
                self.sleeping.fetch_add(1, Relaxed);
                // Pairs with the fence in `any_sleeping`.
                std::sync::atomic::fence(SeqCst);
                self.queued_count.load(Relaxed)
            } else {
                self.sleeping.fetch_add(1, SeqCst);
                self.queued_count.load(SeqCst)
            };
            let order = if mode.shards8 { Relaxed } else { SeqCst };
            if queued > 0 {
                self.sleeping.fetch_sub(1, order);
                drop(guard);
                continue;
            }
            let _guard = self.work.wait(guard).unwrap_or_else(|e| e.into_inner());
            self.sleeping.fetch_sub(1, order);
        }
    }

    /// Promotes any still-queued recordings in `pending` from worker shards into
    /// the front of `urgent` (preserving batch order) so workers drain blocking
    /// submissions ahead of next-frame lists.
    fn promote_batch(&self, pending: &[Arc<Recording>], scratch: &mut Vec<Arc<Recording>>) {
        scratch.clear();
        let mode = self.mode();
        if self.queued_count.load(Acquire) == 0 {
            return;
        }
        let mut candidates = 0u16;
        if mode.fast_promote {
            for rec in pending {
                let index = rec.ready_shard.load(Acquire) as usize;
                if index < mode.shards() && !rec.done() {
                    candidates |= 1 << index;
                }
            }
        }
        for (index, shard) in self.shards[..mode.shards()].iter().enumerate() {
            if mode.fast_promote && (candidates & (1 << index) == 0 || shard.len.load(Acquire) == 0) {
                continue;
            }
            let mut q = held(&shard.q);
            if q.is_empty() {
                continue;
            }
            for rec in pending {
                if (!mode.fast_promote || rec.ready_shard.load(Acquire) as usize == index)
                    && !rec.done()
                    && let Some(pos) = q.iter().position(|r| Arc::ptr_eq(r, rec))
                    && let Some(r) = q.remove(pos)
                {
                    if mode.track_len() {
                        shard.len.fetch_sub(1, Relaxed);
                    }
                    scratch.push(r);
                }
            }
        }
        if !scratch.is_empty() {
            let mut urgent = held(&self.urgent);
            for r in scratch.iter().rev() {
                urgent.push_front(r.clone());
            }
            drop(urgent);
            if self.any_sleeping(mode) {
                let _guard = held(&self.wake_lock);
                self.work.notify_all();
            }
        }
    }
}

/// Recordings with words to translate, waiting for a thread.
static READY_QUEUES: ReadyQueues = ReadyQueues::new();


/// Lists of ours no recording uses.
static BACKS: Mutex<Vec<usize>> = Mutex::new(Vec::new());

/// A title list's calls, handed over in chunks, and the list of ours they
/// are made on.
pub(crate) struct Recording {
    #[cfg(test)]
    synthetic: bool,
    kind: u32,
    inner: Mutex<Inner>,
    /// Translated to its end.
    done: AtomicBool,
    /// Number of threads currently waiting on [`Self::moved`]; avoids calling
    /// `Condvar::notify_all()` on every chunk when no submitter is waiting.
    waiters: std::sync::atomic::AtomicU32,
    observers: std::sync::atomic::AtomicU32,
    // Promotion hint only. A racing requeue still runs on its normal shard.
    ready_shard: std::sync::atomic::AtomicU8,
    /// Mirror of `inner.back` for lock-free reads once created.
    back_ptr: std::sync::atomic::AtomicUsize,
    /// Told when chunks are translated and when it is done.
    moved: Condvar,
    abandoned: AtomicBool,
    /// Chunks handed over, and translated.
    handed: AtomicU64,
    translated: AtomicU64,
}

#[derive(Default)]
struct Inner {
    chunks: VecDeque<Vec<u64>>,
    /// Streams translated (commands may name places in them until the end).
    kept: Vec<Vec<u64>>,
    /// COM objects (`This`) pinned via `AddRef` for the duration of this
    /// recording; released after `CLOSE` finishes translating or on `Drop`.
    refs: Vec<usize>,
    /// Strictly `true` while one thread is actively executing chunks on `back`
    /// (guarantees single-threaded FIFO access to the host command list).
    active: bool,
    owner_epoch: u64,
    worker: Option<crate::deadline::Producer>,
    batch_waiters: smallvec::SmallVec<[Arc<BatchProgress>; 1]>,
    /// `true` while an `Arc<Recording>` entry is queued in global [`READY`].
    queued: bool,
    /// The list of ours (0: none yet).
    back: usize,
    /// That list was closed by the stream.
    closed: bool,
}

fn event_wait() -> bool {
    static EVENT_WAIT: OnceLock<bool> = OnceLock::new();
    *EVENT_WAIT.get_or_init(|| crate::enabled_by_default("DAIRI_THIN_EVENT_WAIT"))
}

impl Inner {
    fn release(&mut self) {
        self.owner_epoch = self.owner_epoch.wrapping_add(1);
        self.worker = None;
        self.active = false;
        self.notify_batch();
    }

    fn notify_batch(&self) {
        for batch in &self.batch_waiters {
            batch.notify();
        }
    }

    #[cfg(test)]
    fn boost_worker(&self) -> Option<crate::deadline::Loan> {
        self.worker.as_ref()?.waiting()
    }
}

/// RAII guard for a thread waiting on a [`Recording`]. Tracks active waiters
/// and ensures that if a background worker yielded the baton to a waiter that
/// subsequently exited without claiming it, any remaining chunks are re-queued
/// to [`READY`] so work can never be stranded.
struct WaiterGuard<'a>(&'a Arc<Recording>);

impl<'a> WaiterGuard<'a> {
    fn new(rec: &'a Arc<Recording>) -> Self {
        rec.waiters.fetch_add(1, AcqRel);
        READY_QUEUES.active_waiters.fetch_add(1, Relaxed);
        Self(rec)
    }
}

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        READY_QUEUES.active_waiters.fetch_sub(1, Relaxed);
        if self.0.waiters.fetch_sub(1, AcqRel) == 1 {
            let requeue = {
                let mut inner = held(&self.0.inner);
                if !inner.active && !inner.chunks.is_empty() && !inner.queued {
                    inner.queued = true;
                    true
                } else {
                    false
                }
            };
            if requeue {
                READY_QUEUES.push(self.0.clone());
            }
        }
    }
}

/// RAII guard for a thread observing a [`Recording`] without requesting a
/// worker handoff (for example, while `REWRITING` forbids inline stealing).
struct ObserverGuard<'a>(&'a Recording);

impl<'a> ObserverGuard<'a> {
    fn new(rec: &'a Recording) -> Self {
        rec.observers.fetch_add(1, AcqRel);
        Self(rec)
    }
}

impl Drop for ObserverGuard<'_> {
    fn drop(&mut self) {
        self.0.observers.fetch_sub(1, AcqRel);
    }
}

impl Recording {
    fn new(kind: u32) -> Self {
        Recording {
            kind,
            inner: Mutex::default(),
            done: AtomicBool::new(false),
            waiters: std::sync::atomic::AtomicU32::new(0),
            #[cfg(test)]
            synthetic: false,
            observers: std::sync::atomic::AtomicU32::new(0),
            ready_shard: std::sync::atomic::AtomicU8::new(u8::MAX),
            back_ptr: std::sync::atomic::AtomicUsize::new(0),
            moved: Condvar::new(),
            abandoned: AtomicBool::new(false),
            handed: AtomicU64::new(0),
            translated: AtomicU64::new(0),
        }
    }

    pub(super) fn replay_back(&self) -> This {
        let mut inner = held(&self.inner);
        if inner.back == 0 {
            inner.back = back_list(self.kind) as usize;
            self.back_ptr.store(inner.back, Release);
        }
        inner.back as This
    }

    pub(super) fn replay_done(&self) {
        let mut inner = held(&self.inner);
        inner.closed = true;
        self.done.store(true, Release);
        inner.notify_batch();
        drop(inner);
        self.moved.notify_all();
    }

    fn done(&self) -> bool {
        self.done.load(Acquire)
    }

    /// The list of ours it went to (null: none yet).
    fn back(&self) -> This {
        let p = self.back_ptr.load(Acquire);
        if p != 0 {
            return p as This;
        }
        held(&self.inner).back as This
    }

    fn claim(&self, inner: &mut Inner) {
        inner.active = true;
        inner.owner_epoch = inner.owner_epoch.wrapping_add(1);
        inner.worker = crate::deadline::Producer::registered();
        if self.waiters.load(Acquire) != 0 || self.observers.load(Acquire) != 0 {
            self.moved.notify_all();
        }
        inner.notify_batch();
    }

    /// Claims and translates the remaining chunks of an idle recording.
    fn try_steal_inline(
        self: &Arc<Self>,
        exec: &mut impl FnMut(This, &[u64], &AtomicBool) -> (u64, bool),
    ) -> bool {
        if REWRITING.get() {
            return false;
        }
        let stolen = {
            let mut inner = held(&self.inner);
            if !inner.active && !inner.chunks.is_empty() {
                self.claim(&mut inner);
                true
            } else {
                false
            }
        };
        if !stolen {
            return false;
        }
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.run_active_with(false, None, exec);
        }))
        .is_err()
        {
            crate::host::fail(format_args!("a thread that translates lists panicked"));
        }
        true
    }

    /// Executes at most one pending chunk from a stolen recording (outside the
    /// current blocking batch) on a waiting relay thread, then re-queues any
    /// remaining chunks to `queues` so the waiter promptly re-checks its own
    /// batch without getting trapped in a long unrelated stream.
    fn run_one_chunk_stolen_with<F>(self: &Arc<Self>, queues: &ReadyQueues, mut exec: F) -> bool
    where
        F: FnMut(This, &[u64], &AtomicBool) -> (u64, bool),
    {
        struct ActiveCleanup<'a>(&'a Recording, bool);
        impl Drop for ActiveCleanup<'_> {
            fn drop(&mut self) {
                if self.1 {
                    let mut inner = held(&self.0.inner);
                    inner.release();
                    drop(inner);
                    self.0.moved.notify_all();
                }
            }
        }
        let (chunk, back) = {
            let mut inner = held(&self.inner);
            inner.queued = false;
            if inner.active || inner.chunks.is_empty() {
                return false;
            }
            self.claim(&mut inner);
            let chunk = inner.chunks.pop_front().unwrap();
            if inner.back == 0 {
                let b = back_list(self.kind) as usize;
                inner.back = b;
                self.back_ptr.store(b, Release);
            }
            (chunk, inner.back as This)
        };
        let mut active_guard = ActiveCleanup(self, true);
        let (_calls, closed) = exec(back, &chunk, &self.abandoned);
        let (wake, kept, refs, requeue) = {
            let mut inner = held(&self.inner);
            inner.kept.push(chunk);
            self.translated.fetch_add(1, Release);
            let wake = self.waiters.load(Acquire) != 0 || self.observers.load(Acquire) != 0;
            inner.release();
            active_guard.1 = false;
            let has_more = !inner.chunks.is_empty();
            if closed {
                inner.closed = true;
                let kept = std::mem::take(&mut inner.kept);
                let refs = if !has_more { std::mem::take(&mut inner.refs) } else { Vec::new() };
                self.done.store(true, Release);
                let requeue = has_more && !inner.queued;
                if requeue {
                    inner.queued = true;
                }
                (wake, kept, refs, requeue)
            } else {
                let requeue = has_more && !inner.queued;
                if requeue {
                    inner.queued = true;
                }
                (wake, Vec::new(), Vec::new(), requeue)
            }
        };
        if wake {
            self.moved.notify_all();
        }
        if requeue {
            queues.push(self.clone());
        }
        give_back(kept);
        if !refs.is_empty() {
            release_refs(refs);
        }
        true
    }

    fn try_steal_one_chunk(
        self: &Arc<Self>,
        queues: &ReadyQueues,
        exec: &mut impl FnMut(This, &[u64], &AtomicBool) -> (u64, bool),
    ) -> bool {
        if REWRITING.get() {
            return false;
        }
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.run_one_chunk_stolen_with(queues, exec)
        })) {
            Ok(ran) => ran,
            Err(_) => {
                crate::host::fail(format_args!("a thread that translates lists panicked"));
            }
        }
    }

    /// Waits until the chunks handed over so far are translated (and with
    /// `whole`, until it is done); steals and translates pending chunks inline
    /// on the waiting thread whenever possible instead of sleeping passively.
    fn wait(self: &Arc<Self>, whole: bool) {
        self.wait_with(whole, translate);
    }

    fn wait_with<F>(self: &Arc<Self>, whole: bool, mut exec: F)
    where
        F: FnMut(This, &[u64], &AtomicBool) -> (u64, bool),
    {
        let target = self.handed.load(Acquire);
        let finished = || if whole { self.done() } else { self.translated.load(Acquire) >= target };
        if finished() {
            return;
        }
        // A rewriter can observe progress but must never request a handoff.
        let rewrite = REWRITING.get();
        let _observer = rewrite.then(|| ObserverGuard::new(self));
        let _waiter = (!rewrite).then(|| WaiterGuard::new(self));
        let timeout = std::time::Duration::from_millis(if event_wait() { 8 } else { 1 });
        while !finished() {
            let mut inner = held(&self.inner);
            if finished() {
                return;
            }
            if !rewrite && !inner.active && !inner.chunks.is_empty() {
                self.claim(&mut inner);
                drop(inner);
                self.run_active_with(false, (!whole).then_some(target), &mut exec);
                continue;
            }
            let epoch = inner.owner_epoch;
            let loan = if let Some(worker) = inner.worker.clone() {
                drop(inner);
                let loan = worker.waiting();
                inner = held(&self.inner);
                loan
            } else {
                None
            };
            // Recheck after lending outside the lock. Keep the loan across
            // unrelated chunk completions while the same worker owns it.
            drop(self.moved.wait_timeout_while(inner, timeout, |state| {
                !finished() && state.owner_epoch == epoch
                    && (rewrite || state.active || state.chunks.is_empty())
            }));
            drop(loan);
        }
    }

    fn needs_back_list(&self) -> bool {
        #[cfg(test)]
        if self.synthetic { return false; }
        true
    }

    fn run_guarded(self: &Arc<Self>) {
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.run())).is_err() {
            crate::host::fail(format_args!("a thread that translates lists panicked"));
        }
    }

    /// Worker entrypoint popped from [`READY`] (or invoked inline when not deferring).
    fn run(self: &Arc<Self>) {
        self.run_from_worker_with(TRANSLATOR.get(), translate);
    }

    fn run_from_worker_with<F>(self: &Arc<Self>, yield_to_waiter: bool, exec: F)
    where
        F: FnMut(This, &[u64], &AtomicBool) -> (u64, bool),
    {
        let acquired = {
            let mut inner = held(&self.inner);
            inner.queued = false;
            if inner.active || inner.chunks.is_empty() {
                false
            } else {
                self.claim(&mut inner);
                true
            }
        };
        if acquired {
            self.run_active_with(yield_to_waiter, None, exec);
        }
    }

    /// Translates chunks while `self.inner.active == true`. Combines recording
    /// the previous chunk's completion with popping the next chunk under a
    /// single `self.inner` lock. When `yield_to_waiter` is true (background
    /// translator thread) and a submitter/relay thread is waiting on this
    /// recording, yields ownership after the current chunk so the waiting
    /// thread can finish remaining chunks inline with zero priority inversion.
    /// A partial inline waiter releases ownership at its captured chunk target.
    fn run_active_with<F>(self: &Arc<Self>, yield_to_waiter: bool, target: Option<u64>, mut exec: F)
    where
        F: FnMut(This, &[u64], &AtomicBool) -> (u64, bool),
    {
        struct ActiveCleanup<'a>(&'a Recording, bool);
        impl Drop for ActiveCleanup<'_> {
            fn drop(&mut self) {
                if self.1 {
                    let mut inner = held(&self.0.inner);
                    inner.release();
                    drop(inner);
                    self.0.moved.notify_all();
                }
            }
        }
        let mut active_guard = ActiveCleanup(self, true);
        let mut prev: Option<(Vec<u64>, bool)> = None;
        let mut back: This = std::ptr::null();
        loop {
            let (chunk, wake_done) = {
                let mut inner = held(&self.inner);
                if let Some((done_chunk, closed)) = prev.take() {
                    inner.kept.push(done_chunk);
                    let translated = self.translated.fetch_add(1, Release) + 1;
                    let reached_target = target.is_some_and(|target| translated >= target);
                    let handoff = self.waiters.load(Acquire) != 0;
                    let wake = handoff || self.observers.load(Acquire) != 0;
                    if closed {
                        inner.closed = true;
                        let kept = std::mem::take(&mut inner.kept);
                        let next_chunk = if (reached_target || (yield_to_waiter && handoff)) && !inner.chunks.is_empty() {
                            None
                        } else {
                            inner.chunks.pop_front()
                        };
                        let still_has_chunks = !inner.chunks.is_empty();
                        let refs = if next_chunk.is_none() && !still_has_chunks {
                            std::mem::take(&mut inner.refs)
                        } else {
                            Vec::new()
                        };
                        if next_chunk.is_none() {
                            inner.release();
                            active_guard.1 = false;
                        }
                        self.done.store(true, Release);
                        if inner.active {
                            inner.notify_batch();
                        }
                        drop(inner);
                        // Wake waiting submitters immediately before taking the
                        // global `WORDS` mutex or running COM `Release` destructors.
                        if wake {
                            self.moved.notify_all();
                        }
                        give_back(kept);
                        if !refs.is_empty() {
                            release_refs(refs);
                        }
                        let Some(next_chunk) = next_chunk else {
                            return;
                        };
                        (next_chunk, false)
                    } else {
                        // Cooperative handoff: if a submitting/relay thread is
                        // actively waiting on this list, yield after this chunk
                        // so it steals and finishes remaining chunks inline.
                        if (reached_target || (yield_to_waiter && handoff)) && !inner.chunks.is_empty() {
                            inner.release();
                            active_guard.1 = false;
                            let requeue = self.waiters.load(Acquire) == 0 && !inner.queued;
                            if requeue {
                                inner.queued = true;
                            }
                            drop(inner);
                            self.moved.notify_all();
                            if requeue {
                                READY_QUEUES.push(self.clone());
                            }
                            return;
                        }
                        let next_chunk = inner.chunks.pop_front();
                        if next_chunk.is_none() {
                            inner.release();
                            active_guard.1 = false;
                            drop(inner);
                            if wake {
                                self.moved.notify_all();
                            }
                            return;
                        }
                        (next_chunk.unwrap(), wake)
                    }
                } else {
                    let Some(chunk) = inner.chunks.pop_front() else {
                        inner.release();
                        active_guard.1 = false;
                        let wake = self.waiters.load(Acquire) != 0 || self.observers.load(Acquire) != 0;
                        drop(inner);
                        if wake {
                            self.moved.notify_all();
                        }
                        return;
                    };
                    if inner.back == 0 && self.needs_back_list() {
                        let b = back_list(self.kind) as usize;
                        inner.back = b;
                        self.back_ptr.store(b, Release);
                    }
                    back = inner.back as This;
                    (chunk, false)
                }
            };
            if wake_done {
                self.moved.notify_all();
            }
            // (A global table is read under [`reading`], at each draw.)
            let (_calls, closed) = exec(back, &chunk, &self.abandoned);
            prev = Some((chunk, closed));
        }
    }
}

impl Drop for Recording {
    fn drop(&mut self) {
        let inner = self.inner.get_mut().unwrap_or_else(|e| e.into_inner());
        give_back(inner.chunks.drain(..).chain(std::mem::take(&mut inner.kept)).collect());
        if inner.back != 0 {
            if !inner.closed {
                // Left in the middle.
                super::close(inner.back as This);
            }
            // Replay recordings go to the cache only when a detached flight lands.
            // Discard a recording that could not be detached before pooling its wrapper.
            let back = unsafe { &mut *(inner.back as *mut List) };
            if back.host.as_ref().is_some_and(|host| host.replay.is_some() || host.program_replay.is_some()) {
                back.host = super::spare_list(back.kind == 2);
            }
            const BACKS_MOST: usize = 256;
            let keep = {
                let mut backs = held(&BACKS);
                (backs.len() < BACKS_MOST).then(|| backs.push(inner.back)).is_some()
            };
            if !keep {
                // SAFETY: `back_list` made it with `Box::into_raw`; nobody uses it.
                unsafe { drop(Box::from_raw(inner.back as *mut List)) };
            }
        }
        let refs = std::mem::take(&mut inner.refs);
        if !refs.is_empty() {
            release_refs(refs);
        }
    }
}

/// A list of ours, closed (opened by its stream's first call, a reset).
fn back_list(kind: u32) -> This {
    if let Some(back) = held(&BACKS).pop() {
        // SAFETY: a list of ours nobody uses.
        let list = unsafe { &mut *(back as *mut List) };
        let compute = crate::queues::allocator_kind(kind == 2) == crate::allocators::COMPUTE;
        if list.host.as_ref().is_none_or(|host| host.compute != compute) {
            if let Some(old) = list.host.take() { super::keep_idle(old); }
            list.host = super::spare_list(kind == 2);
        }
        list.kind = kind;
        return back as This;
    }
    Box::into_raw(super::back_list_boxed(kind)).cast_const().cast()
}

thread_local! {
    /// This thread is one of ours that translates.
    static TRANSLATOR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Scales deferred-list translator workers across all modern CPUs without
/// oversubscribing physical cores alongside the title's 8 recording threads:
/// `<=4T -> 2`, `<=8T -> 4`, `<=12T -> 5`, `<=16T -> 7`, `<=20T -> 8`,
/// `<=24T -> 10`, `>24T -> 12`.
/// Overrideable via `DAIRI_TRANSLATE_WORKERS` / `LARP_DEFER_THREADS` / `LARP_THIN_THREADS`.
fn threads_for(cpus: usize, override_raw: Option<&str>) -> usize {
    if let Some(raw) = override_raw
        && let Ok(n) = raw.trim().parse::<usize>()
        && n >= 1
    {
        return n.min(MOST_THREADS);
    }
    match cpus {
        0..=4 => 2,
        5..=8 => 4,
        9..=12 => 5,
        13..=16 => 7,
        17..=20 => 8,
        21..=24 => 10,
        _ => 12,
    }
}

fn threads() -> usize {
    let override_raw = crate::env_var("TRANSLATE_WORKERS")
        .or_else(|_| crate::env_var("DEFER_THREADS"))
        .or_else(|_| crate::env_var("THIN_THREADS"))
        .ok();
    if let Some(raw) = override_raw.as_deref()
        && let Ok(n) = raw.trim().parse::<usize>()
        && n >= 1
    {
        return threads_for(crate::cpu_topology().logical_threads, Some(raw));
    }
    crate::thread_budget().translate_workers.clamp(1, MOST_THREADS)
}

/// Logical processors from which the translators run above normal by
/// default: with fewer, seven above-normal translators beside the title's
/// recording threads (8C/16T) left the BELOW_NORMAL streaming workers no
/// time during driving bursts, and the world streamed in late.
const BOOST_FROM_LOGICAL: usize = 20;

/// Parses translator thread priority (`LARP_DEFER_LISTS_PRIORITY`, or the
/// older `DEFER_PRIORITY` / `THIN_PRIORITY`, `=above_normal|normal`) on a
/// CPU of `logical` logical processors. An explicit value wins: an
/// above-normal spelling (`above_normal`, `high`, `1`, `on`, ...) boosts,
/// `normal`, `0`, `off`, `false` or `no` does not. Otherwise the
/// translators run above normal only with [`BOOST_FROM_LOGICAL`] or more,
/// where cores are left for the streaming workers.
fn explicit_defer_priority(override_raw: Option<&str>) -> Option<bool> {
    let value = override_raw.map(|v| crate::env_value_unquoted(v).to_ascii_lowercase());
    match value.as_deref() {
        Some("above_normal" | "above-normal" | "high" | "1" | "on" | "true" | "yes") => Some(true),
        Some("normal" | "0" | "off" | "false" | "no") => Some(false),
        _ => None,
    }
}

fn defer_priority_boost(override_raw: Option<&str>, logical: usize) -> bool {
    explicit_defer_priority(override_raw).unwrap_or(logical >= BOOST_FROM_LOGICAL)
}

fn start() {
    let n = threads();
    let prio_raw = crate::env_var("DEFER_LISTS_PRIORITY")
        .or_else(|_| crate::env_var("DEFER_PRIORITY"))
        .or_else(|_| crate::env_var("THIN_PRIORITY"))
        .ok();
    let boost_prio = defer_priority_boost(prio_raw.as_deref(), crate::cpu_topology().logical_threads);
    let boost_on_wait = !boost_prio && explicit_defer_priority(prio_raw.as_deref()).is_none()
        && crate::enabled_by_default("DAIRI_THIN_WAIT_PRIORITY");
    let fast_cores = matches!(
        crate::env_var("THIN_CORES").ok().as_deref().map(str::trim),
        Some("1" | "fast" | "pcores" | "FAST" | "PCORES")
    );
    for i in 0..n {
        let worker = move || {
            TRANSLATOR.set(true);
            SHARD.set(i.min(MOST_THREADS - 1));
            crate::governor::register(crate::governor::Class::NearFrame);
            if fast_cores {
                crate::host::frame_thread();
            }
            crate::host::disable_thread_power_throttling();
            if boost_prio {
                // SAFETY: plain call on our own translator thread.
                unsafe {
                    use windows::Win32::System::Threading::{
                        GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
                    };
                    let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
                }
            }
            if boost_on_wait || boost_prio {
                let _ = crate::deadline::Producer::register();
            }
            loop {
                let recording = READY_QUEUES.wait_for_work(i);
                recording.run_guarded();
            }
        };
        if let Err(e) = std::thread::Builder::new().name(format!("larp-list-{i}")).spawn(worker) {
            tracing::warn!(error = %e, "deferred lists: a thread less to translate them");
        }
    }
    tracing::info!(
        threads = n,
        priority = if boost_prio { "above_normal" } else if boost_on_wait { "boost_on_wait" } else { "normal" },
        cores = if fast_cores { "fast" } else { "all" },
        "deferred lists: list calls are written down and translated by threads of ours (LARP_DEFER_LISTS=1, or auto: as tried)"
    );
}

/// The front of a title list whose calls are written down.
fn front<'a>(this: This) -> &'a mut Front {
    // SAFETY: the title passes one of our lists; a list is recorded by one
    // thread at a time.
    unsafe { &mut (*this.cast_mut().cast::<List>()).thin }
}

/// Whether `this` is a title list whose calls are written down.
pub(crate) fn is_front(this: This) -> bool {
    if this.is_null() {
        return false;
    }
    // SAFETY: an object whose first field is its function table.
    let table = unsafe { this.cast::<*const ()>().read() };
    table == super::THIN_FUNCTIONS.0.as_ptr().cast() || table == super::NEWER_THIN_FUNCTIONS.0.as_ptr().cast()
}

/// The list of ours to use for `this` now, for a call made outside the
/// stream (a method not written down, an upscaler's or a ray tracing
/// build's recording): what was handed over before is translated first, so
/// the call takes its place in order. `this` itself if it is not a title
/// list written down; null if it has no recording.
pub(crate) fn for_external(this: This) -> This {
    if !is_front(this) {
        return this;
    }
    let front = front(this);
    front.hand_over();
    let Some(recording) = front.recording.clone() else {
        return std::ptr::null();
    };
    recording.wait(false);
    recording.back()
}

/// The list a submission of `this` will name in its place ([`submitted`]):
/// the list of ours of its recording so far (no wait), else `this`.
pub(crate) fn submitted_as(this: This) -> This {
    if !is_front(this) {
        return this;
    }
    let front = front(this);
    if front.copy_candidate {
        front.hand_over();
    }
    match &front.recording {
        Some(recording) => recording.back(),
        None => this,
    }
}

#[derive(Default)]
struct BatchProgress {
    generation: Mutex<u64>,
    moved: Condvar,
}

impl BatchProgress {
    fn notify(&self) {
        let mut generation = held(&self.generation);
        *generation = generation.wrapping_add(1);
        self.moved.notify_one();
    }

    fn wait(self: &Arc<Self>, pending: &[Arc<Recording>]) {
        struct Registered<'a> {
            batch: &'a Arc<BatchProgress>,
            recordings: smallvec::SmallVec<[&'a Recording; 8]>,
        }

        impl Drop for Registered<'_> {
            fn drop(&mut self) {
                for rec in &self.recordings {
                    held(&rec.inner).batch_waiters.retain(|batch| !Arc::ptr_eq(batch, self.batch));
                }
            }
        }

        let generation = *held(&self.generation);
        // Keep the existing cooperative handoff on the first recording.
        // Other workers keep translating unless they already yield or finish.
        // Rewrite forbids stealing. A baton with no eligible receiver
        // would sit idle until the last waiter drops its guard.
        let _handoff = (!REWRITING.get()).then(|| WaiterGuard::new(&pending[0]));
        let mut registered = Registered { batch: self, recordings: Default::default() };
        let mut loans = smallvec::SmallVec::<[crate::deadline::Loan; 8]>::new();
        for rec in pending {
            let mut inner = held(&rec.inner);
            // Recheck under the worker's lock. Work may have become available
            // since the steal scan, before this recording could signal us.
            if rec.done() || (!REWRITING.get() && !inner.active && !inner.chunks.is_empty()) {
                return;
            }
            if inner.batch_waiters.iter().any(|batch| Arc::ptr_eq(batch, self)) {
                continue;
            }
            let producer = inner.worker.clone();
            inner.batch_waiters.push(self.clone());
            registered.recordings.push(rec);
            drop(inner);
            // Graph updates can change OS priorities. Keep them out of the
            // recording lock. A concurrent release changes generation below.
            if let Some(worker) = producer {
                loans.extend(worker.waiting());
            }
        }

        // Worker lock order is recording -> generation. Never hold generation
        // while collecting or dropping registrations.
        let since = std::time::Instant::now();
        // Publication, worker claim, release (including unwind), and replay
        // completion all bump generation. Keep registrations and priority
        // loans intact through quiet periods. Retain a bounded recovery poll.
        let timeout = if event_wait() {
            std::time::Duration::from_millis(8)
        } else {
            std::time::Duration::from_micros(500)
        };
        let result = self.moved.wait_timeout_while(
            held(&self.generation),
            timeout,
            |current| *current == generation,
        );
        let timed_out = result.as_ref().is_ok_and(|(_, state)| state.timed_out());
        drop(result);
        crate::framehistory::recording_wait(since.elapsed(), timed_out);
    }
}

const SUBMISSION_SCRATCH_CAP: usize = 2048;

#[derive(Default)]
struct SubmissionScratch {
    slots: Vec<(Option<Arc<Recording>>, This, Option<Box<program::Key>>)>,
    pending: Vec<Arc<Recording>>,
    promoted: Vec<Arc<Recording>>,
    progress: Option<Arc<BatchProgress>>,
}

thread_local! {
    static SUBMISSION_SCRATCH: std::cell::RefCell<SubmissionScratch> = Default::default();
}

impl SubmissionScratch {
    fn take() -> Self {
        SUBMISSION_SCRATCH.take()
    }

    fn restore(mut self, pressed: bool) {
        self.slots.clear();
        self.pending.clear();
        self.promoted.clear();
        if self.progress.as_ref().is_some_and(|p| Arc::strong_count(p) != 1) {
            self.progress = None;
        }
        if pressed {
            SUBMISSION_SCRATCH.set(Self::default());
            return;
        }
        let max_cap = self.slots.capacity().max(self.pending.capacity()).max(self.promoted.capacity());
        if max_cap <= SUBMISSION_SCRATCH_CAP {
            SUBMISSION_SCRATCH.set(self);
        }
    }
}

#[cfg(test)]
fn drain_submission(
    pending: &mut Vec<Arc<Recording>>,
    queues: &ReadyQueues,
    batch_park: bool,
    exec: impl FnMut(This, &[u64], &AtomicBool) -> (u64, bool),
) {
    let mut progress = None;
    drain_submission_with_progress(pending, queues, batch_park, &mut progress, exec);
}

fn drain_submission_with_progress(
    pending: &mut Vec<Arc<Recording>>,
    queues: &ReadyQueues,
    batch_park: bool,
    progress: &mut Option<Arc<BatchProgress>>,
    mut exec: impl FnMut(This, &[u64], &AtomicBool) -> (u64, bool),
) {
    let mut steal_cursor = 0usize;
    loop {
        pending.retain(|r| !r.done());
        if pending.is_empty() {
            break;
        }
        if pending.iter().any(|rec| !rec.done() && rec.try_steal_inline(&mut exec)) {
            continue;
        }
        if batch_park {
            // A foreign chunk can outlast the entire submission. Park until
            // a recording in this batch finishes or releases its remaining work.
            progress.get_or_insert_with(|| Arc::new(BatchProgress::default())).wait(pending);
            continue;
        }
        let rewrite = REWRITING.get();
        if !rewrite {
            let mut helped = false;
            for _ in 0..queues.shard_count() {
                let Some(other) = queues.pop_or_steal(steal_cursor) else {
                    break;
                };
                steal_cursor = steal_cursor.wrapping_add(1);
                if other.try_steal_one_chunk(queues, &mut exec) {
                    helped = true;
                    break;
                }
            }
            if helped {
                continue;
            }
        }
        let target = &pending[0];
        let _observer = rewrite.then(|| ObserverGuard::new(target));
        let _waiter = (!rewrite).then(|| WaiterGuard::new(target));
        let mut inner = held(&target.inner);
        if !target.done() && (rewrite || inner.active || inner.chunks.is_empty()) {
            let epoch = inner.owner_epoch;
            let loan = if let Some(worker) = inner.worker.clone() {
                drop(inner);
                let loan = worker.waiting();
                inner = held(&target.inner);
                loan
            } else {
                None
            };
            let parked = if !target.done()
                && inner.owner_epoch == epoch
                && (rewrite || inner.active || inner.chunks.is_empty())
            {
                let park = std::time::Instant::now();
                let timeout = if event_wait() && pending.len() == 1 {
                    std::time::Duration::from_millis(8)
                } else {
                    std::time::Duration::from_micros(500)
                };
                let res = target.moved.wait_timeout_while(inner, timeout, |state| {
                    !target.done()
                        && state.owner_epoch == epoch
                        && (rewrite || state.active || state.chunks.is_empty())
                });
                let timed_out = res.as_ref().is_ok_and(|(_, state)| state.timed_out());
                drop(res);
                Some((park.elapsed(), timed_out))
            } else {
                drop(inner);
                None
            };
            drop(loan);
            if let Some((elapsed, timed_out)) = parked {
                crate::framehistory::recording_wait(elapsed, timed_out);
            }
        }
    }
}

/// The lists of ours for the title lists of a submission, in order, each
/// translated to its end (lists not written down as they are).
///
/// Batch-aware submission drain (VODKA Wave 8): closes and marks every front
/// list in the batch upfront, promotes still-queued recordings of this
/// blocking submission to the front of [`READY`] ahead of next-frame lists,
/// and lets the submitting thread steal & translate any queued recording in
/// the batch before ever sleeping on a condvar.
pub(crate) fn submitted(lists: &[This], can_detach: bool) -> Vec<This> {
    let thin_t0 = std::time::Instant::now();
    // Take ownership across translation so nested submissions are independent.
    let mut scratch = SubmissionScratch::take();
    scratch.slots.reserve(lists.len());
    for (index, &l) in lists.iter().enumerate() {
        if !is_front(l) {
            scratch.slots.push((None, l, None));
            continue;
        }
        let front = front(l);
        front.close();
        front.submitted = true;
        if let Some(recording) = front.recording.clone() {
            let can_replay = can_detach && crate::host::late();
            let single = can_replay && (front.copy_candidate || front.program_candidate)
                && !lists[..index].contains(&l) && !lists[index + 1..].contains(&l);
            let program = front.prepare_submit(&recording, single);
            if !recording.done() {
                scratch.pending.push(recording.clone());
            }
            scratch.slots.push((Some(recording), std::ptr::null(), program));
        }
    }
    if !scratch.pending.is_empty() {
        let _prep = crate::governor::recording_prep();
        // Promote every queued recording in this blocking submission from worker
        // shards into the front of `urgent` (preserving batch order) so workers
        // focus on this submission first while the submitting thread steals
        // chunks inline.
        READY_QUEUES.promote_batch(&scratch.pending, &mut scratch.promoted);
        scratch.promoted.clear();

        static BATCH_PARK: OnceLock<bool> = OnceLock::new();
        let batch_park = *BATCH_PARK.get_or_init(|| crate::enabled_by_default("DAIRI_THIN_BATCH_PARK"));
        drain_submission_with_progress(
            &mut scratch.pending,
            &READY_QUEUES,
            batch_park,
            &mut scratch.progress,
            translate,
        );
    }

    let mut final_out = Vec::with_capacity(scratch.slots.len());
    for (slot, direct, program) in scratch.slots.drain(..) {
        match slot {
            None => final_out.push(direct),
            Some(recording) => {
                let back = recording.back();
                if !back.is_null() {
                    if let Some(key) = program {
                        program::seal(back, key);
                    }
                    final_out.push(back);
                }
            }
        }
    }
    // Never retain a pathological submission or live recording references.
    debug_assert!(scratch.pending.is_empty() && scratch.promoted.is_empty());
    scratch.restore(crate::pressure::pressed());
    crate::host::note_hitch_us(crate::host::HITCH_THIN_WAIT, thin_t0.elapsed().as_micros() as u64);
    final_out
}

/// Before the title rewrites a global block's table (once a frame): while the
/// returned guard lives, each persistent table this thread writes is kept from
/// the draws being translated, from its first write on ([`table_writing`]).
/// The caller lets one rewrite run at a time (the front end's lock): a rewrite
/// takes tables' locks in the order it writes them. (Waiting first for
/// everything handed over to be translated cost the title's threads ~119 ms a
/// frame at a heavy spot.)
pub(crate) fn drain() -> Option<Rewriting> {
    on().then(Rewriting::begin)
}

/// The title's persistent tables: 62 global blocks, two frame halves each. A
/// set of them is a `u128`; more tables would share locks.
const TABLES: usize = 128;

/// Per persistent table, a lock per translating thread (and one for the
/// others), each on its own cache line: a draw being translated reads a table
/// under its thread's ([`reading`]); a rewrite takes them all. With one lock
/// for all tables every draw stayed out of any rewrite: in a trace of a heavy
/// spot, seven or eight of eight translating threads stood at it a quarter of
/// the time a submission waited for them. A draw holds one table's lock at a
/// time and waits for no other, so a rewrite may take them in any order.
#[repr(align(64))]
struct Shard(std::sync::RwLock<()>);
const SHARDS: usize = MOST_THREADS + 1;
static LOCKS: [[Shard; SHARDS]; TABLES] = [const { [const { Shard(std::sync::RwLock::new(())) }; SHARDS] }; TABLES];

/// The locks a table has in use: one for each translating thread and one for
/// the others.
fn lanes() -> usize {
    static LANES: OnceLock<usize> = OnceLock::new();
    *LANES.get_or_init(|| threads().min(MOST_THREADS) + 1)
}

thread_local! {
    /// This thread's lock of each table.
    static SHARD: std::cell::Cell<usize> = const { std::cell::Cell::new(MOST_THREADS) };
    /// A rewrite is under way on this thread (what it hands over then goes to
    /// threads of ours, whatever [`adapt`] says), the tables it has locked,
    /// and their locks.
    static REWRITING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static LOCKED: std::cell::Cell<u128> = const { std::cell::Cell::new(0) };
    static HELD: std::cell::RefCell<Vec<std::sync::RwLockWriteGuard<'static, ()>>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// A rewrite of a global table under way on this thread (not `Send`: the locks
/// it takes are the thread's).
pub(crate) struct Rewriting(std::marker::PhantomData<*const ()>);

impl Rewriting {
    fn begin() -> Self {
        REWRITING.set(true);
        Rewriting(std::marker::PhantomData)
    }
}

impl Drop for Rewriting {
    fn drop(&mut self) {
        REWRITING.set(false);
        LOCKED.set(0);
        HELD.with_borrow_mut(Vec::clear);
    }
}

/// Whether this thread is rewriting a global table.
pub(crate) fn rewriting() -> bool {
    REWRITING.get()
}

/// Persistent table `i` is about to be written on this thread: in a rewrite,
/// no draw reads it until the rewrite ends.
pub(crate) fn table_writing(i: u32) {
    if i as usize >= TABLES {
        // Tables past the locks' count share them (more waiting, no lock missed): said once.
        static SAID: std::sync::Once = std::sync::Once::new();
        SAID.call_once(|| tracing::info!(table = i, locks = TABLES, "deferred lists: a table past the lock count; it shares a lock"));
    }
    let table = i as usize % TABLES;
    if !REWRITING.get() || LOCKED.get() >> table & 1 != 0 {
        return;
    }
    HELD.with_borrow_mut(|held| {
        let shards = &LOCKS[table][..lanes()];
        // Grow before taking the first lane so allocation never stalls
        // readers behind a partially acquired table.
        held.reserve(shards.len());
        held.extend(shards.iter().map(|s| s.0.write().unwrap_or_else(|e| e.into_inner())));
    });
    LOCKED.set(LOCKED.get() | 1 << table);
}

/// Protect a draw's snapshot of table `i` and its write count. Descriptor
/// construction can proceed from those words after releasing this guard.
pub(crate) fn reading(i: u32) -> Option<std::sync::RwLockReadGuard<'static, ()>> {
    if !on() {
        return None;
    }
    let lane = SHARD.get().min(lanes() - 1);
    Some(LOCKS[i as usize % TABLES][lane].0.read().unwrap_or_else(|e| e.into_inner()))
}

// ---------------------------------------------------------------------------
// The words of a call.

/// An argument as a word.
trait Word: Copy {
    fn word(self) -> u64;
    fn unword(w: u64) -> Self;
    /// Retain any COM object pointer carried by this argument.
    #[inline]
    fn retain(self, _front: &mut Front) {}
}
macro_rules! words {
    ($($t:ty),*) => { $(impl Word for $t {
        #[inline]
        fn word(self) -> u64 { self as u64 }
        #[inline]
        fn unword(w: u64) -> Self { w as $t }
    })* };
}
words!(u8, u32, i32, u64);
impl Word for This {
    #[inline]
    fn word(self) -> u64 {
        self as u64
    }
    #[inline]
    fn unword(w: u64) -> Self {
        w as This
    }
    #[inline]
    fn retain(self, front: &mut Front) {
        front.retain(self);
    }
}
impl Word for f32 {
    #[inline]
    fn word(self) -> u64 {
        u64::from(self.to_bits())
    }
    #[inline]
    fn unword(w: u64) -> Self {
        f32::from_bits(w as u32)
    }
}

/// The methods whose arguments are all plain values: the one the title
/// calls, and the call made of it later.
macro_rules! plain {
    ($($op:ident $name:ident = $was:path, ($($a:ident: $t:ty),*);)*) => {
        #[allow(clippy::upper_case_acronyms, non_camel_case_types)]
        #[repr(u64)]
        pub(super) enum Plain { $($op),* , END }
        $(extern "system" fn $name(this: This $(, $a: $t)*) {
            let f = front(this);
            $(Word::retain($a, f);)*
            f.put(Plain::$op as u64, &[$(Word::word($a)),*]);
        })*
        /// Whether `op` was one of them; made on `list`.
        #[inline]
        fn run_plain(op: u64, list: This, w: &[u64]) -> bool {
            match op {
                $(n if n == Plain::$op as u64 => {
                    let mut words = w.iter();
                    $(let $a: $t = Word::unword(words.next().copied().unwrap_or(0));)*
                    let _ = words;
                    let _ = $was(list $(, $a)*);
                })*
                _ => return false,
            }
            true
        }
    };
}

plain! {
    TOPOLOGY topology = state::topology, (v: u32);
    STENCIL_REF stencil_ref = state::stencil_ref, (v: u32);
    DEPTH_BOUNDS depth_bounds = state::depth_bounds, (min: f32, max: f32);
    QUAD_MASK quad_mask = state::quad_mask, (mask: u64);
    COMPUTE_CONSTANT compute_constant = state::compute_constant, (slot: u32, value: u32, offset: u32);
    GRAPHICS_CONSTANT graphics_constant = state::graphics_constant, (slot: u32, value: u32, offset: u32);
    COMPUTE_VIEW compute_view = state::compute_view, (slot: u32, address: u64);
    GRAPHICS_VIEW graphics_view = state::graphics_view, (slot: u32, address: u64);
    SET_PIPELINE set_pipeline = super::set_pipeline, (pipeline: This);
    DRAW draw = state::draw, (vertices: u32, instances: u32, first: u32, first_instance: u32);
    DRAW_INDEXED draw_indexed = state::draw_indexed, (indices: u32, instances: u32, first: u32, base: i32, first_instance: u32);
    DISPATCH dispatch = state::dispatch, (x: u32, y: u32, z: u32);
    DISPATCH_X dispatch_x = super::dispatch_x, (x: u32, y: u32, z: u32, flags: u32);
    DISPATCH_MESH dispatch_mesh = state::dispatch_mesh, (x: u32, y: u32, z: u32);
    DISPATCH_MESH_X dispatch_mesh_x = state::dispatch_mesh_x, (x: u32, flags: u64, indirect: u64, payload: u64);
    COPY_BUFFER copy_buffer_region = super::copy_buffer_region, (dst: This, dst_offset: u64, src: This, src_offset: u64, len: u64);
    COPY_RESOURCE copy_resource = super::copy_resource, (dst: This, src: This);
    COPY_RESOURCE_X copy_resource_x = super::copy_resource_x, (dst: This, src: This, flags: u32);
    COPY_MEMORY copy_memory = super::copy_memory, (dst: u64, src: u64, len: u64, flags: u32);
    RESOLVE resolve = super::resolve, (dst: This, dst_sub: u32, src: This, src_sub: u32, format: u32);
    BEGIN_QUERY begin_query = super::begin_query, (heap: This, kind: u32, index: u32);
    END_QUERY end_query = super::end_query, (heap: This, kind: u32, index: u32);
    RESOLVE_QUERIES resolve_queries = super::resolve_queries, (heap: This, kind: u32, first: u32, count: u32, buffer: This, offset: u64);
    EXECUTE_INDIRECT execute_indirect = super::execute_indirect, (signature: This, max: u32, arguments: This, offset: u64, count: This, count_offset: u64);
    WRITE32 write32 = super::write32, (address: u64, value: u32, flush: u32, flags: u32);
    WRITE64 write64 = super::write64, (address: u64, value: u64, flush: u32, flags: u32);
    WAIT_VALUE wait_value = super::wait_value, (address: u64, comparison: u32, reference: u32, mask: u32, flags: u32);
    WAIT_VALUE64 wait_value64 = super::wait_value64, (address: u64, comparison: u32, reference: u64, flags: u32);
    SYNC_CACHE sync_cache = super::sync_cache, (flags: u32, control: u32, address: u64, size: u64);
    SYNC_WAIT sync_wait = super::sync_wait, (flags: u32, control: u32, address: u64, size: u64);
}

const fn after(n: u64) -> u64 {
    Plain::END as u64 + n
}
const RESET: u64 = after(0);
const CLOSE: u64 = after(1);
const UPLOAD: u64 = after(2);
const BARRIER: u64 = after(3);
const BARRIER_GROUPS: u64 = after(4);
const VIEWPORTS: u64 = after(5);
const SCISSORS: u64 = after(6);
const BLEND_FACTOR: u64 = after(7);
const HEAPS: u64 = after(8);
const COMPUTE_CONSTANTS: u64 = after(9);
const GRAPHICS_CONSTANTS: u64 = after(10);
const INDEX_BUFFER: u64 = after(11);
const VERTEX_BUFFERS: u64 = after(12);
const TARGETS: u64 = after(13);
const CLEAR_RTV: u64 = after(14);
const CLEAR_DSV: u64 = after(15);
const COPY_TEXTURE: u64 = after(16);
const TABLE: u64 = after(17);
const ROOT_VIEW: u64 = after(18);
// after(19) .. after(21): UAV clears and discards, recorded where the list has them (not in this line:
// its list table leaves those methods unimplemented, so they are not written down).

/// The bytes of `count` things at `items` (none if null).
fn bytes_of<'a, T>(items: *const T, count: usize) -> &'a [u8] {
    if items.is_null() || count == 0 {
        return &[];
    }
    // SAFETY: the title passes `count` items.
    unsafe { std::slice::from_raw_parts(items.cast(), count * size_of::<T>()) }
}

/// Where the things are in a stream (null for none).
fn at<T>(w: &[u64], from: usize, count: usize) -> *const T {
    if count == 0 || from >= w.len() { std::ptr::null() } else { w[from..].as_ptr().cast() }
}

/// [`at`] where an empty array is not null.
fn at_or<T>(w: &[u64], from: usize) -> *const T {
    // SAFETY: at most one past the end.
    unsafe { w.as_ptr().add(from.min(w.len())).cast() }
}

/// A render target or depth view's record: as large as `RtvRecord` (the
/// title's view slots are 128 bytes apart).
const RECORD: usize = size_of::<crate::descriptor::RtvRecord>().div_ceil(8);
fn record(handle: u64) -> [u64; RECORD] {
    let mut words = [0u64; RECORD];
    if handle != 0 {
        // SAFETY: a view slot the title passes (larger than a record).
        unsafe {
            std::ptr::copy_nonoverlapping(
                handle as *const u8,
                words.as_mut_ptr().cast(),
                size_of::<crate::descriptor::RtvRecord>(),
            )
        };
    }
    words
}

// ---------------------------------------------------------------------------
// The methods that write their calls down.

extern "system" fn list_close(this: This) -> HRESULT {
    front(this).close();
    S_OK
}
extern "system" fn list_reset(this: This, allocator: This, pipeline: This) -> HRESULT {
    if allocator.is_null() {
        return E_INVALIDARG;
    }
    // SAFETY: the title passes one of our lists.
    let kind = unsafe { (*this.cast::<List>()).kind };
    front(this).begin(kind, pipeline);
    S_OK
}
extern "system" fn list_reset_x(this: This, allocator: This, pipeline: This, _flags: u32) -> HRESULT {
    list_reset(this, allocator, pipeline)
}

/// A block handed out by [`allocate_upload`]: ours until the list of ours
/// takes it (its stream's `UPLOAD`).
struct Upload(Vec<u8>, u64, u64);

/// As [`super::allocate_upload`]: the block is made now (the title writes
/// it at once); the list of ours keeps it and its state is told its range
/// in order.
extern "system" fn allocate_upload(this: This, size: u32, alignment: u32) -> *mut u8 {
    let (size, align) = (u64::from(size), (alignment as usize).max(16));
    let Some(len) = usize::try_from(size).ok().and_then(|s| s.checked_add(align)) else {
        return std::ptr::null_mut();
    };
    if this.is_null() || !align.is_power_of_two() {
        return std::ptr::null_mut();
    }
    let f = front(this);
    let mut block = vec![0u8; len];
    let start = block.as_mut_ptr();
    // SAFETY: the offset is below `align`, so `size` bytes fit after it.
    let place = unsafe { start.add(start.align_offset(align)) };
    if f.closed || f.recording.is_none() {
        // Not null: without the deferral a block is handed out whatever the
        // list's state, and the title reads through what it is given.
        f.unrecorded.push(block);
        return place;
    }
    // (Moving the vector keeps its heap block where it is.)
    let upload = Box::new(Upload(block, place as u64, size));
    f.put(UPLOAD, &[Box::into_raw(upload) as u64]);
    place
}

extern "system" fn barrier(this: This, count: u32, barriers: *const Barrier) -> u32 {
    if !barriers.is_null() {
        let f = front(this);
        // SAFETY: the title passes `count` barriers.
        let slice = unsafe { std::slice::from_raw_parts(barriers, count as usize) };
        for b in slice {
            f.retain(b.first);
            if b.kind == 1 {
                f.retain(b.second as This);
            }
        }
        f.put_with(BARRIER, &[u64::from(count)], &[bytes_of(barriers, count as usize)]);
    }
    0
}

/// `D3D12_BARRIER_GROUP` as the title builds it (`crate::barriers`): its
/// records' size by kind (global, texture, buffer).
#[repr(C)]
#[derive(Clone, Copy)]
struct Group {
    kind: u32,
    count: u32,
    records: *const u8,
}
const _: () = assert!(size_of::<Group>() == 16);
fn group_record_size(kind: u32) -> Option<usize> {
    match kind {
        0 => Some(16),
        1 => Some(64),
        2 => Some(40),
        _ => None,
    }
}
/// The most groups and records a call has (as `crate::barriers` reads them).
const MOST_GROUPS: u32 = 256;
const MOST_RECORDS: u32 = 1024;

/// The groups and their records copied: `(count, carried)`, then per group
/// its kind and count, then the records. Not carried (a group of a kind
/// unknown, too many): null groups, which `crate::barriers` takes as a full
/// barrier.
extern "system" fn barrier_groups(this: This, count: u32, groups: *const u8) {
    let carried = !groups.is_null() && count > 0 && count <= MOST_GROUPS && {
        // SAFETY: the title passes `count` groups.
        let gs = unsafe { std::slice::from_raw_parts(groups.cast::<Group>(), count as usize) };
        gs.iter().all(|g| {
            group_record_size(g.kind).is_some() && (g.count == 0 || (!g.records.is_null() && g.count <= MOST_RECORDS))
        })
    };
    if !carried {
        front(this).put(BARRIER_GROUPS, &[u64::from(count), 0]);
        return;
    }
    // SAFETY: as above.
    let gs = unsafe { std::slice::from_raw_parts(groups.cast::<Group>(), count as usize) };
    let f = front(this);
    let mut heads: Vec<u64> = Vec::with_capacity(gs.len());
    let mut blobs: Vec<&[u8]> = Vec::with_capacity(gs.len());
    for g in gs {
        heads.push(u64::from(g.kind) | u64::from(g.count) << 32);
        let size = group_record_size(g.kind).unwrap_or(0);
        let bytes = bytes_of(g.records, size * g.count as usize);
        // Retain every `ID3D12Resource*` referenced by texture (offset 24, stride 64)
        // or buffer (offset 16, stride 40) barrier records.
        let res_off = match g.kind {
            1 => Some(24usize),
            2 => Some(16usize),
            _ => None,
        };
        if let Some(off) = res_off
            && size >= off + size_of::<usize>()
        {
            for rec in bytes.chunks_exact(size) {
                let raw = usize::from_ne_bytes(rec[off..off + size_of::<usize>()].try_into().unwrap());
                f.retain(raw as This);
            }
        }
        blobs.push(bytes);
    }
    let mut args = vec![u64::from(count), 1];
    args.extend_from_slice(&heads);
    f.put_with(BARRIER_GROUPS, &args, &blobs);
}

extern "system" fn viewports(this: This, count: u32, items: *const D3D12_VIEWPORT) {
    let count = if items.is_null() { 0 } else { count };
    front(this).put_with(VIEWPORTS, &[u64::from(count)], &[bytes_of(items, count as usize)]);
}
extern "system" fn scissors(this: This, count: u32, items: *const RECT) {
    let count = if items.is_null() { 0 } else { count };
    front(this).put_with(SCISSORS, &[u64::from(count)], &[bytes_of(items, count as usize)]);
}
extern "system" fn blend_factor(this: This, factor: *const [f32; 4]) {
    let given = !factor.is_null();
    front(this).put_with(BLEND_FACTOR, &[u64::from(given)], &[bytes_of(factor, usize::from(given))]);
}
extern "system" fn heaps(this: This, count: u32, items: *const This) {
    let count = if items.is_null() { 0 } else { count };
    let f = front(this);
    if count > 0 {
        // SAFETY: the title passes `count` descriptor heap pointers.
        for &heap in unsafe { std::slice::from_raw_parts(items, count as usize) } {
            f.retain(heap);
        }
    }
    f.put_with(HEAPS, &[u64::from(count)], &[bytes_of(items, count as usize)]);
}
fn constants(this: This, op: u64, slot: u32, count: u32, values: *const u32, offset: u32) {
    let count = if values.is_null() { 0 } else { count };
    front(this).put_with(
        op,
        &[u64::from(slot) | u64::from(offset) << 32, u64::from(count)],
        &[bytes_of(values, count as usize)],
    );
}
extern "system" fn compute_constants(this: This, slot: u32, count: u32, values: *const u32, offset: u32) {
    constants(this, COMPUTE_CONSTANTS, slot, count, values, offset);
}
extern "system" fn graphics_constants(this: This, slot: u32, count: u32, values: *const u32, offset: u32) {
    constants(this, GRAPHICS_CONSTANTS, slot, count, values, offset);
}

/// A table bound: with the layout of the fill this thread made just before
/// (`crate::tablefill::noted`, taken now: it is this thread's).
fn bind_table(this: This, compute: bool, slot: u32, handle: u64) {
    let noted = crate::tablefill::noted(handle);
    front(this).put(
        TABLE,
        &[u64::from(compute) | u64::from(noted.is_some()) << 1 | u64::from(slot) << 32, handle, noted.unwrap_or(0)],
    );
}
extern "system" fn compute_table(this: This, slot: u32, handle: u64) {
    bind_table(this, true, slot, handle);
}
extern "system" fn graphics_table(this: This, slot: u32, handle: u64) {
    bind_table(this, false, slot, handle);
}

/// A root shader resource or unordered access view: with the size the
/// engine's setter stored on this thread (`crate::rootsize`, taken now).
fn root_view(this: This, compute: bool, uav: bool, slot: u32, address: u64) {
    let size = state::root_size(compute, uav, slot, address);
    front(this).put(ROOT_VIEW, &[u64::from(compute) | u64::from(slot) << 32, address, size]);
}
extern "system" fn compute_srv(this: This, slot: u32, address: u64) {
    root_view(this, true, false, slot, address);
}
extern "system" fn graphics_srv(this: This, slot: u32, address: u64) {
    root_view(this, false, false, slot, address);
}
extern "system" fn compute_uav(this: This, slot: u32, address: u64) {
    root_view(this, true, true, slot, address);
}
extern "system" fn graphics_uav(this: This, slot: u32, address: u64) {
    root_view(this, false, true, slot, address);
}

extern "system" fn index_buffer(this: This, view: *const IndexView) {
    let given = !view.is_null();
    front(this).put_with(INDEX_BUFFER, &[u64::from(given)], &[bytes_of(view, usize::from(given))]);
}
extern "system" fn vertex_buffers(this: This, start: u32, count: u32, views: *const VertexView) {
    let given = !views.is_null();
    front(this).put_with(
        VERTEX_BUFFERS,
        &[u64::from(start) | u64::from(count) << 32, u64::from(given)],
        &[bytes_of(views, if given { count as usize } else { 0 })],
    );
}
extern "system" fn targets(this: This, count: u32, handles: *const u64, one_range: i32, depth: *const u64) {
    let count = if handles.is_null() { 0 } else { (count as usize).min(8) };
    // SAFETY: the title passes a handle or null.
    let depth = unsafe { depth.as_ref() }.copied().unwrap_or(0);
    let mut records = [0u64; RECORD * 9];
    let mut present = 0u64;
    for i in 0..count {
        // SAFETY: the title passes `count` handles, or the first of a range
        // of views 128 bytes apart.
        let handle = unsafe { if one_range != 0 { *handles + 128 * i as u64 } else { *handles.add(i) } };
        present |= u64::from(handle != 0) << i;
        records[i * RECORD..(i + 1) * RECORD].copy_from_slice(&record(handle));
    }
    records[count * RECORD..(count + 1) * RECORD].copy_from_slice(&record(depth));
    let records = &records[..(count + 1) * RECORD];
    let f = front(this);
    if f.program_candidate {
        for slot in records[..count * RECORD].chunks_exact(RECORD) {
            if let Some(record) = crate::descriptor::rtv_record(slot.as_ptr() as u64) {
                f.retain(record.resource);
            }
        }
    }
    f.put_with(
        TARGETS,
        &[count as u64, present, u64::from(depth != 0)],
        &[bytes_of(records.as_ptr(), records.len())],
    );
}
extern "system" fn clear_rtv(this: This, handle: u64, color: *const [f32; 4], count: u32, rects: *const Rect) {
    if handle == 0 || color.is_null() {
        return;
    }
    let count = if rects.is_null() { 0 } else { count };
    let view = record(handle);
    front(this).put_with(
        CLEAR_RTV,
        &[u64::from(count)],
        &[bytes_of(view.as_ptr(), RECORD), bytes_of(color, 1), bytes_of(rects, count as usize)],
    );
}
extern "system" fn clear_dsv(
    this: This,
    handle: u64,
    flags: u32,
    depth: f32,
    stencil: u8,
    count: u32,
    rects: *const Rect,
) {
    if handle == 0 {
        return;
    }
    let count = if rects.is_null() { 0 } else { count };
    let view = record(handle);
    front(this).put_with(
        CLEAR_DSV,
        &[u64::from(count), u64::from(flags) | u64::from(stencil) << 32, Word::word(depth)],
        &[bytes_of(view.as_ptr(), RECORD), bytes_of(rects, count as usize)],
    );
}
extern "system" fn copy_texture_region(
    this: This,
    dst: *const CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: *const CopyLocation,
    source_box: *const [u32; 6],
) {
    if dst.is_null() || src.is_null() {
        return;
    }
    let f = front(this);
    // SAFETY: checked non-null; the title passes copy locations.
    unsafe {
        f.retain((*dst).resource);
        f.retain((*src).resource);
    }
    let boxed = !source_box.is_null();
    f.put_with(
        COPY_TEXTURE,
        &[u64::from(x) | u64::from(y) << 32, u64::from(z) | u64::from(boxed) << 32],
        &[bytes_of(dst, 1), bytes_of(src, 1), bytes_of(source_box, usize::from(boxed))],
    );
}
#[allow(clippy::too_many_arguments)] // the method's own arguments
extern "system" fn copy_texture_region_x(
    this: This,
    dst: *const CopyLocation,
    x: u32,
    y: u32,
    z: u32,
    src: *const CopyLocation,
    source_box: *const [u32; 6],
    _flags: u32,
) {
    copy_texture_region(this, dst, x, y, z, src, source_box);
}

// ---------------------------------------------------------------------------
// The calls made of the words.

/// Makes the calls of a stream on `list`: how many, and whether the last
/// one closed it. A recording let go of passes its calls over (all but
/// its reset and close, and the upload blocks it took).
fn translate(list: This, stream: &[u64], abandoned: &AtomicBool) -> (u64, bool) {
    struct DeferGuard;
    impl Drop for DeferGuard {
        fn drop(&mut self) {
            crate::barriers::end_defer_list();
        }
    }
    let _defer_guard = DeferGuard;
    let is_cpu_only = |op: u64| -> bool {
        matches!(
            op,
            UPLOAD
                | BARRIER
                | BARRIER_GROUPS
                | HEAPS
                | COMPUTE_CONSTANTS
                | GRAPHICS_CONSTANTS
                | TABLE
                | ROOT_VIEW
        ) || op == Plain::SYNC_WAIT as u64
            || op == Plain::COMPUTE_CONSTANT as u64
            || op == Plain::GRAPHICS_CONSTANT as u64
            || op == Plain::COMPUTE_VIEW as u64
            || op == Plain::GRAPHICS_VIEW as u64
            || op == Plain::QUAD_MASK as u64
            || op == Plain::SET_PIPELINE as u64
    };
    let (mut i, mut calls, mut closed) = (0, 0, false);
    let mut skip = abandoned.load(Acquire);
    while i < stream.len() {
        let (op, len) = (stream[i] & 0xffff, (stream[i] >> 16) as usize);
        let w = &stream[i + 1..(i + 1 + len).min(stream.len())];
        i += 1 + len;
        calls += 1;
        if calls % 64 == 0 {
            skip = abandoned.load(Acquire);
        }
        if !is_cpu_only(op) {
            crate::barriers::flush_deferred_before_command();
        }
        if op == UPLOAD {
            // SAFETY: made by `allocate_upload`, named once.
            let Upload(block, place, size) = *unsafe { Box::from_raw(w[0] as *mut Upload) };
            // SAFETY: a list of ours, which this thread translates.
            let back = unsafe { &mut *list.cast_mut().cast::<List>() };
            back.uploads.lock().unwrap_or_else(|e| e.into_inner()).push(block);
            if back.host.is_some() && !skip {
                back.state.lock().unwrap_or_else(|e| e.into_inner()).upload_block(place, size);
            }
            continue;
        }
        if skip && op != CLOSE && op != RESET {
            continue;
        }
        if op == Plain::SYNC_WAIT as u64
            && let Some(host) = super::host_list(list)
        {
            crate::barriers::begin_defer_list(host, host.has_non_barrier_commands());
        }
        if run_plain(op, list, w) {
            continue;
        }
        let n = w.first().map_or(0, |&n| n as usize);
        match op {
            RESET => {
                // (Only whether there is an allocator is looked at.)
                let allocator: This = std::ptr::NonNull::<u64>::dangling().as_ptr().cast_const().cast();
                super::reset(list, allocator, w[0] as This);
            }
            CLOSE => {
                super::close(list);
                closed = true;
            }
            BARRIER => {
                if let Some(host) = super::host_list(list) {
                    crate::barriers::begin_defer_list(host, host.has_non_barrier_commands());
                }
                super::barrier(list, n as u32, at_or(w, 1));
            }
            BARRIER_GROUPS => {
                if let Some(host) = super::host_list(list) {
                    crate::barriers::begin_defer_list(host, host.has_non_barrier_commands());
                }
                let carried = w.get(1) == Some(&1);
                if !carried {
                    super::barrier_groups(list, n as u32, std::ptr::null());
                    continue;
                }
                let mut groups: Vec<Group> = Vec::with_capacity(n);
                let mut from = 2 + n;
                for k in 0..n {
                    let head = w[2 + k];
                    let (kind, count) = (head as u32, (head >> 32) as u32);
                    let bytes = group_record_size(kind).unwrap_or(0) * count as usize;
                    groups.push(Group { kind, count, records: at(w, from, bytes) });
                    from += bytes.div_ceil(8);
                }
                super::barrier_groups(list, n as u32, groups.as_ptr().cast());
            }
            VIEWPORTS => state::viewports(list, n as u32, at(w, 1, n)),
            SCISSORS => state::scissors(list, n as u32, at(w, 1, n)),
            BLEND_FACTOR => state::blend_factor(list, at(w, 1, n)),
            HEAPS => state::heaps(list, n as u32, at(w, 1, n)),
            COMPUTE_CONSTANTS => {
                state::compute_constants(list, w[0] as u32, w[1] as u32, at(w, 2, w[1] as usize), (w[0] >> 32) as u32)
            }
            GRAPHICS_CONSTANTS => {
                state::graphics_constants(list, w[0] as u32, w[1] as u32, at(w, 2, w[1] as usize), (w[0] >> 32) as u32)
            }
            TABLE => {
                let (compute, noted, slot) = (w[0] & 1 != 0, w[0] & 2 != 0, (w[0] >> 32) as u32);
                let (handle, layout) = (w[1], noted.then_some(w[2]));
                with_state(list, |_, s| s.set_table_noted(compute, slot, handle, layout));
            }
            ROOT_VIEW => {
                let (compute, slot) = (w[0] & 1 != 0, (w[0] >> 32) as u32);
                let (address, size) = (w[1], w[2]);
                with_state(list, |_, s| s.set_view(compute, slot, address, size));
            }
            INDEX_BUFFER => state::index_buffer(list, at(w, 1, n)),
            VERTEX_BUFFERS => {
                let views = if w[1] != 0 { at_or(w, 2) } else { std::ptr::null() };
                state::vertex_buffers(list, w[0] as u32, (w[0] >> 32) as u32, views);
            }
            TARGETS => {
                let mut handles = [0u64; 8];
                let place = |k: usize| w[3 + k * RECORD..].as_ptr() as u64;
                for (k, h) in handles.iter_mut().enumerate().take(n) {
                    if w[1] >> k & 1 != 0 {
                        *h = place(k);
                    }
                }
                let depth = if w[2] != 0 { place(n) } else { 0 };
                state::targets(list, n as u32, handles.as_ptr(), 0, &depth);
            }
            CLEAR_RTV => {
                super::clear_rtv(list, w[1..].as_ptr() as u64, at_or(w, 1 + RECORD), n as u32, at(w, 1 + RECORD + 2, n));
            }
            CLEAR_DSV => {
                super::clear_dsv(
                    list,
                    w[3..].as_ptr() as u64,
                    w[1] as u32,
                    Word::unword(w[2]),
                    (w[1] >> 32) as u8,
                    n as u32,
                    at(w, 3 + RECORD, n),
                );
            }
            COPY_TEXTURE => {
                let step = size_of::<CopyLocation>().div_ceil(8);
                let boxed = (w[1] >> 32) as usize;
                super::copy_texture_region(
                    list,
                    at_or(w, 2),
                    w[0] as u32,
                    (w[0] >> 32) as u32,
                    w[1] as u32,
                    at_or(w, 2 + step),
                    at(w, 2 + 2 * step, boxed),
                );
            }
            _ => {}
        }
    }
    (calls, closed)
}

/// The table of a list whose calls are written down: that of the others
/// with the methods that record replaced (slots as in [`super::METHODS`]).
pub(super) const fn table(newer: bool) -> [*const (); 160] {
    let mut f = super::list_table(newer);
    let mut i = 0;
    while i < MINE.len() {
        let (slot, method) = MINE[i];
        f[if newer { newer_slot(slot) } else { slot }] = method;
        i += 1;
    }
    if newer {
        f[142] = quad_mask as *const ();
        f[146] = barrier_groups as *const ();
        f[148] = allocate_upload as *const ();
    }
    f
}

const MINE: [(usize, *const ()); 56] = [
    (9, list_close as *const ()),
    (10, list_reset as *const ()),
    (12, draw as *const ()),
    (13, draw_indexed as *const ()),
    (14, dispatch as *const ()),
    (15, copy_buffer_region as *const ()),
    (16, copy_texture_region as *const ()),
    (17, copy_resource as *const ()),
    (19, resolve as *const ()),
    (20, topology as *const ()),
    (21, viewports as *const ()),
    (22, scissors as *const ()),
    (23, blend_factor as *const ()),
    (24, stencil_ref as *const ()),
    (25, set_pipeline as *const ()),
    (26, barrier as *const ()),
    (28, begin_query as *const ()),
    (29, end_query as *const ()),
    (30, resolve_queries as *const ()),
    (32, heaps as *const ()),
    (35, compute_table as *const ()),
    (36, graphics_table as *const ()),
    (37, compute_constant as *const ()),
    (38, graphics_constant as *const ()),
    (39, compute_constants as *const ()),
    (40, graphics_constants as *const ()),
    (41, compute_view as *const ()),
    (42, graphics_view as *const ()),
    (43, compute_srv as *const ()),
    (44, graphics_srv as *const ()),
    (45, compute_uav as *const ()),
    (46, graphics_uav as *const ()),
    (47, index_buffer as *const ()),
    (48, vertex_buffers as *const ()),
    (50, targets as *const ()),
    (51, clear_dsv as *const ()),
    (52, clear_rtv as *const ()),
    (59, execute_indirect as *const ()),
    (60, copy_memory as *const ()),
    (68, depth_bounds as *const ()),
    (69, write32 as *const ()),
    (70, write64 as *const ()),
    (71, wait_value as *const ()),
    (72, wait_value64 as *const ()),
    (78, dispatch_x as *const ()),
    (83, copy_texture_region_x as *const ()),
    (84, copy_resource_x as *const ()),
    (98, dispatch_mesh_x as *const ()),
    (127, dispatch_mesh as *const ()),
    (129, sync_cache as *const ()),
    (130, sync_wait as *const ()),
    (137, list_reset_x as *const ()),
    // (Kept as they are, written here so the table says so: they do not
    // touch the list.)
    (33, super::ignored_state as *const ()),
    (34, super::ignored_state as *const ()),
    (73, super::ignored_state as *const ()),
    (124, super::ignored_state as *const ()),
];

#[cfg(test)]
mod submission_tests {
    use super::*;
    use std::sync::{Barrier, mpsc};
    use std::time::{Duration, Instant};

    #[derive(Clone, Copy, Debug)]
    enum Case {
        EarlyClose,
        LaterHandoff,
        ParallelTail,
        ForeignChunk,
    }

        fn recording(chunks: &[u64]) -> Arc<Recording> {
        // Synthetic callbacks never record GPU commands or close a host list.
        let mut recording = Recording::new(0);
        recording.synthetic = true;
        let rec = Arc::new(recording);
        held(&rec.inner).chunks.extend(chunks.iter().map(|&tag| vec![tag]));
        rec.handed.store(chunks.len() as u64, Release);
        rec
    }

    #[test]
    fn d_axis_single_rewrite_observes_partial_and_whole_without_stealing() {
        for whole in [false, true] {
            let rec = recording(&[1, 2]);
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    REWRITING.set(true);
                    rec.wait_with(whole, |_, _, _| panic!("rewrite stole work"));
                    REWRITING.set(false);
                    assert_eq!(rec.done(), whole);
                    assert_eq!(rec.translated.load(Acquire), 2);
                });
                let deadline = Instant::now() + Duration::from_secs(3);
                while rec.observers.load(Acquire) == 0 {
                    assert!(Instant::now() < deadline);
                    std::thread::yield_now();
                }
                assert_eq!(rec.waiters.load(Acquire), 0);
                rec.run_from_worker_with(true, |_, words, _| (1, whole && words == [2]));
                assert_eq!(rec.translated.load(Acquire), 2);
            });
            assert_eq!(rec.observers.load(Acquire), 0);
        }
    }

    #[test]
    fn d_axis_partial_inline_wait_stops_at_snapshot() {
        let rec = recording(&[1]);
        // Model a pending READY entry without publishing to the global test pool.
        held(&rec.inner).queued = true;
        rec.wait_with(false, |_, words, _| {
            assert_eq!(words, [1]);
            let mut inner = held(&rec.inner);
            inner.chunks.push_back(vec![2]);
            rec.handed.fetch_add(1, Release);
            (1, false)
        });
        assert_eq!(rec.translated.load(Acquire), 1);
        assert!(!held(&rec.inner).active);

        let (started, active) = mpsc::channel();
        let (finish, release) = mpsc::channel();
        std::thread::scope(|scope| {
            let rec = &rec;
            scope.spawn(move || {
                rec.run_from_worker_with(false, |_, words, _| {
                    assert_eq!(words, [2]);
                    started.send(()).unwrap();
                    release.recv_timeout(Duration::from_secs(3)).unwrap();
                    (1, true)
                });
            });
            active.recv_timeout(Duration::from_secs(3)).unwrap();
            assert!(held(&rec.inner).active);
            finish.send(()).unwrap();
        });
        assert!(rec.done());
        assert_eq!(rec.translated.load(Acquire), 2);
    }

    #[test]
    fn d_axis_rewrite_loan_moves_to_next_owner() {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_NORMAL,
        };
        let rec = recording(&[1, 2]);
        let (owner, owners) = mpsc::channel();
        let (next, go) = mpsc::channel();
        let (first_finish, first_done) = mpsc::channel::<()>();
        let (finish, done) = mpsc::channel();
        std::thread::scope(|scope| {
            let first_rec = &rec;
            let first_owner = owner.clone();
            scope.spawn(move || {
                assert_ne!(unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL) }, 0);
                let producer = crate::deadline::Producer::register().unwrap();
                // First owner yields with a later chunk still queued.
                first_rec.run_from_worker_with(true, |_, words, _| {
                    assert_eq!(words, [1]);
                    first_owner.send(producer.clone()).unwrap();
                    go.recv_timeout(Duration::from_secs(3)).unwrap();
                    // A normal waiter supplies the handoff; the rewrite observer
                    // is registered independently and cannot claim the baton.
                    first_rec.waiters.fetch_add(1, AcqRel);
                    (1, false)
                });
                first_rec.waiters.fetch_sub(1, AcqRel);
                first_owner.send(producer).unwrap();
                first_done.recv_timeout(Duration::from_secs(3)).unwrap();
            });
            let first = owners.recv_timeout(Duration::from_secs(3)).unwrap();
            scope.spawn(|| {
                REWRITING.set(true);
                rec.wait_with(true, |_, _, _| panic!("rewrite stole work"));
                REWRITING.set(false);
            });
            let await_priority = |producer: &crate::deadline::Producer, priority| {
                let deadline = Instant::now() + Duration::from_secs(3);
                while producer.priority() != priority {
                    assert!(Instant::now() < deadline, "producer priority never changed");
                    std::thread::yield_now();
                }
            };
            await_priority(&first, THREAD_PRIORITY_ABOVE_NORMAL);
            next.send(()).unwrap();
            owners.recv_timeout(Duration::from_secs(3)).unwrap();
            await_priority(&first, THREAD_PRIORITY_NORMAL);
            first_finish.send(()).unwrap();
            let second_rec = &rec;
            scope.spawn(move || {
                assert_ne!(unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL) }, 0);
                let producer = crate::deadline::Producer::register().unwrap();
                second_rec.run_from_worker_with(false, |_, words, _| {
                    assert_eq!(words, [2]);
                    owner.send(producer.clone()).unwrap();
                    done.recv_timeout(Duration::from_secs(3)).unwrap();
                    (1, true)
                });
                owner.send(producer).unwrap();
                done.recv_timeout(Duration::from_secs(3)).unwrap();
            });
            let second = owners.recv_timeout(Duration::from_secs(3)).unwrap();
            await_priority(&second, THREAD_PRIORITY_ABOVE_NORMAL);
            finish.send(()).unwrap();
            owners.recv_timeout(Duration::from_secs(3)).unwrap();
            await_priority(&second, THREAD_PRIORITY_NORMAL);
            finish.send(()).unwrap();
        });
        assert!(rec.done());
        assert_eq!(rec.waiters.load(Acquire), 0);
        assert_eq!(rec.observers.load(Acquire), 0);
    }

    #[test]
    fn d_axis_legacy_drain_rewrite_observes_without_baton_and_transfers_loan() {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_NORMAL,
        };
        let rec = recording(&[1, 2]);
        let queues = ReadyQueues::new();
        let (owner, owners) = mpsc::channel();
        let (next, go) = mpsc::channel();
        let (first_finish, first_done) = mpsc::channel::<()>();
        let (finish, done) = mpsc::channel();
        std::thread::scope(|scope| {
            let first_rec = &rec;
            let first_owner = owner.clone();
            scope.spawn(move || {
                assert_ne!(unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL) }, 0);
                let producer = crate::deadline::Producer::register().unwrap();
                first_rec.run_from_worker_with(true, |_, words, _| {
                    assert_eq!(words, [1]);
                    first_owner.send(producer.clone()).unwrap();
                    go.recv_timeout(Duration::from_secs(3)).unwrap();
                    // Legacy rewrite observer must NOT have registered a waiter baton.
                    assert_eq!(first_rec.waiters.load(Acquire), 0);
                    assert_eq!(first_rec.observers.load(Acquire), 1);
                    // Simulate a separate normal waiter so worker yields after chunk 1.
                    first_rec.waiters.fetch_add(1, AcqRel);
                    (1, false)
                });
                first_rec.waiters.fetch_sub(1, AcqRel);
                first_owner.send(producer).unwrap();
                first_done.recv_timeout(Duration::from_secs(3)).unwrap();
            });
            let first = owners.recv_timeout(Duration::from_secs(3)).unwrap();
            let drain_rec = Arc::clone(&rec);
            let drain_queues = &queues;
            scope.spawn(move || {
                REWRITING.set(true);
                let mut pending = vec![drain_rec];
                drain_submission(&mut pending, drain_queues, false, |_, _, _| {
                    panic!("legacy rewrite drain must not steal work");
                });
                REWRITING.set(false);
                assert!(pending.is_empty());
            });
            let await_priority = |producer: &crate::deadline::Producer, priority| {
                let deadline = Instant::now() + Duration::from_secs(3);
                while producer.priority() != priority {
                    assert!(Instant::now() < deadline, "producer priority never changed");
                    std::thread::yield_now();
                }
            };
            await_priority(&first, THREAD_PRIORITY_ABOVE_NORMAL);
            next.send(()).unwrap();
            owners.recv_timeout(Duration::from_secs(3)).unwrap();
            await_priority(&first, THREAD_PRIORITY_NORMAL);
            first_finish.send(()).unwrap();
            let second_rec = &rec;
            scope.spawn(move || {
                assert_ne!(unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL) }, 0);
                let producer = crate::deadline::Producer::register().unwrap();
                second_rec.run_from_worker_with(false, |_, words, _| {
                    assert_eq!(words, [2]);
                    owner.send(producer.clone()).unwrap();
                    done.recv_timeout(Duration::from_secs(3)).unwrap();
                    (1, true)
                });
                owner.send(producer).unwrap();
                done.recv_timeout(Duration::from_secs(3)).unwrap();
            });
            let second = owners.recv_timeout(Duration::from_secs(3)).unwrap();
            await_priority(&second, THREAD_PRIORITY_ABOVE_NORMAL);
            finish.send(()).unwrap();
            owners.recv_timeout(Duration::from_secs(3)).unwrap();
            await_priority(&second, THREAD_PRIORITY_NORMAL);
            finish.send(()).unwrap();
        });
        assert!(rec.done());
        assert_eq!(rec.waiters.load(Acquire), 0);
        assert_eq!(rec.observers.load(Acquire), 0);
    }

    #[test]
    fn d_axis_submission_scratch_reuses_and_bounds_tls() {
        // Start clean on this thread.
        SubmissionScratch::take().restore(true);

        let mut first = SubmissionScratch::take();
        first.slots.reserve(32);
        first.pending.reserve(16);
        first.promoted.reserve(8);
        let progress = Arc::new(BatchProgress::default());
        let progress_ptr = Arc::as_ptr(&progress);
        first.progress = Some(progress);
        let slots_ptr = first.slots.as_ptr();
        first.restore(false);

        // Consecutive submission reuses both vector allocations and BatchProgress.
        let mut reused = SubmissionScratch::take();
        assert_eq!(reused.slots.as_ptr(), slots_ptr);
        assert!(reused.slots.capacity() >= 32);
        assert!(reused.pending.capacity() >= 16);
        assert!(reused.promoted.capacity() >= 8);
        assert_eq!(reused.progress.as_ref().map(Arc::as_ptr), Some(progress_ptr));

        // Nested take gets an independent scratch; oversized outer drop must not clobber it.
        let mut nested = SubmissionScratch::take();
        assert_eq!(nested.slots.capacity(), 0);
        nested.slots.reserve(16);
        let nested_ptr = nested.slots.as_ptr();
        nested.restore(false);

        reused.slots.reserve(SUBMISSION_SCRATCH_CAP + 1);
        reused.restore(false);
        let kept_nested = SubmissionScratch::take();
        assert_eq!(kept_nested.slots.as_ptr(), nested_ptr);
        assert!(kept_nested.slots.capacity() <= SUBMISSION_SCRATCH_CAP);

        // Pressure clears both the returning scratch and anything resident in TLS.
        kept_nested.restore(false);
        let mut temp = SubmissionScratch::take();
        temp.pending.push(recording(&[1]));
        temp.restore(true);
        let after_pressure = SubmissionScratch::take();
        assert_eq!(after_pressure.slots.capacity(), 0);
        assert_eq!(after_pressure.pending.capacity(), 0);
        assert_eq!(after_pressure.promoted.capacity(), 0);
        assert!(after_pressure.progress.is_none());
        after_pressure.restore(true);
    }

    #[test]
    fn d_axis_promote_skips_busy_unrelated_shard() {
        let queues = ReadyQueues::new();
        queues.mode.set(ReadyMode { shards8: true, fast_promote: true }).unwrap();
        let other = recording(&[1]);
        let wanted = recording(&[2]);
        queues.push(other.clone());
        queues.push(wanted.clone());
        let locked = held(&queues.shards[0].q);
        queues.promote_batch(&[wanted.clone(), wanted.clone()], &mut Vec::new());
        drop(locked);
        assert!(Arc::ptr_eq(&queues.pop_or_steal(0).unwrap(), &wanted));
        assert!(Arc::ptr_eq(&queues.pop_or_steal(0).unwrap(), &other));
        assert!(queues.pop_or_steal(0).is_none());
    }

    #[test]
    fn rewrite_batch_never_requests_a_baton_and_cleans_duplicate_waits() {
        let rec = recording(&[1, 2]);
        let batch = Arc::new(BatchProgress::default());
        std::thread::scope(|scope| {
            scope.spawn(|| {
                REWRITING.set(true);
                while !rec.done() {
                    batch.wait(&[rec.clone(), rec.clone()]);
                }
                REWRITING.set(false);
            });
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let inner = held(&rec.inner);
                if !inner.batch_waiters.is_empty() {
                    assert_eq!(inner.batch_waiters.len(), 1);
                    assert_eq!(rec.waiters.load(Acquire), 0);
                    break;
                }
                drop(inner);
                assert!(Instant::now() < deadline);
                std::thread::yield_now();
            }
            rec.run_from_worker_with(true, |_, words, _| (1, words == [2]));
        });
        assert!(held(&rec.inner).batch_waiters.is_empty());
        assert_eq!(rec.translated.load(Acquire), 2);
    }

    #[test]
    fn abandoned_batch_releases_registration_on_worker_unwind() {
        let rec = recording(&[1]);
        rec.abandoned.store(true, Release);
        let batch = Arc::new(BatchProgress::default());
        std::thread::scope(|scope| {
            let worker = scope.spawn(|| {
                rec.run_from_worker_with(true, |_, _, abandoned| {
                    assert!(abandoned.load(Acquire));
                    let deadline = Instant::now() + Duration::from_secs(3);
                    while held(&rec.inner).batch_waiters.is_empty() {
                        assert!(Instant::now() < deadline);
                        std::thread::yield_now();
                    }
                    panic!("test worker unwind");
                });
            });
            while !worker.is_finished() {
                batch.wait(std::slice::from_ref(&rec));
                std::thread::yield_now();
            }
            let err = worker.join().unwrap_err();
            assert_eq!(err.downcast_ref::<&str>(), Some(&"test worker unwind"));
        });
        let inner = held(&rec.inner);
        assert!(!inner.active && inner.worker.is_none() && inner.batch_waiters.is_empty());
        assert_eq!(rec.waiters.load(Acquire), 0);
        assert!(!rec.done());
    }

    fn burn_for(micros: u64) {
        let until = Instant::now() + Duration::from_micros(micros);
        while Instant::now() < until {
            std::hint::spin_loop();
        }
    }

    fn sample(case: Case, batch_park: bool) -> Duration {
        let has_tail = matches!(case, Case::LaterHandoff | Case::ParallelTail);
        let first = recording(&[1]);
        let later = if has_tail {
            recording(&[2, 3])
        } else {
            recording(&[2])
        };
        let foreign = recording(&[4]);
        let foreign_started = AtomicBool::new(false);
        let queues = ReadyQueues::new();
        if matches!(case, Case::ForeignChunk) {
            held(&foreign.inner).queued = true;
            queues.push(foreign.clone());
        }
        let ready = Barrier::new(3);
        let (finish_first, finishing) = mpsc::sync_channel(1);

        let elapsed = std::thread::scope(|scope| {
            let ready = &ready;
            let first = &first;
            let later = &later;
            let queues = &queues;
            let foreign_started = &foreign_started;
            let early_close = &finish_first;
            let worker = scope.spawn(move || {
                first.run_from_worker_with(true, |_, words, _| {
                    assert_eq!(words, &[1]);
                    ready.wait();
                    finishing.recv_timeout(Duration::from_secs(5)).unwrap();
                    if matches!(case, Case::ParallelTail) {
                        burn_for(400);
                    }
                    (1, true)
                });
            });
            let other = scope.spawn(move || {
                let mut exec = |_: This, words: &[u64], _: &AtomicBool| {
                    assert_eq!(words, &[2]);
                    ready.wait();
                    let deadline = Instant::now() + Duration::from_secs(5);
                    // The later recording makes progress after the submitter
                    // starts waiting or enters the unrelated chunk.
                    loop {
                        let waiting = if batch_park {
                            !held(&later.inner).batch_waiters.is_empty()
                        } else {
                            first.waiters.load(Acquire) != 0
                        };
                        if waiting || foreign_started.load(Acquire) {
                            break;
                        }
                        assert!(Instant::now() < deadline);
                        std::thread::yield_now();
                    }
                    (1, !has_tail)
                };
                if has_tail {
                    assert!(later.run_one_chunk_stolen_with(queues, &mut exec));
                    if matches!(case, Case::ParallelTail) {
                        early_close.send(()).unwrap();
                    }
                } else {
                    later.run_from_worker_with(true, &mut exec);
                    assert!(later.done());
                    early_close.send(()).unwrap();
                }
            });
            ready.wait();

            let mut pending = vec![first.clone(), later.clone()];
            let start = Instant::now();
            drain_submission(&mut pending, queues, batch_park, |_, words, _| {
                match words {
                    [3] if matches!(case, Case::LaterHandoff) => finish_first.send(()).unwrap(),
                    [3] => burn_for(650),
                    [4] => {
                        foreign_started.store(true, Release);
                        burn_for(1500);
                    }
                    _ => panic!("unexpected inline work: {words:?}"),
                }
                (1, true)
            });
            let elapsed = start.elapsed();
            worker.join().unwrap();
            other.join().unwrap();
            elapsed
        });

        assert!(first.done() && later.done());
        assert_eq!(first.translated.load(Acquire), 1);
        assert_eq!(later.translated.load(Acquire), later.handed.load(Acquire));
        assert_eq!(foreign.done(), matches!(case, Case::ForeignChunk) && !batch_park);
        assert!(held(&first.inner).batch_waiters.is_empty());
        assert!(held(&later.inner).batch_waiters.is_empty());
        elapsed
    }

    #[test]
    fn submission_drain_handles_later_progress_without_running_foreign_chunks() {
        for case in [Case::EarlyClose, Case::LaterHandoff, Case::ParallelTail, Case::ForeignChunk] {
            sample(case, true);
        }
    }

    #[test]
    #[ignore = "timing benchmark for contention between command list recordings"]
    fn bench_thin_submission_wait() {
        const ROUNDS: usize = 80;
        for case in [Case::EarlyClose, Case::LaterHandoff, Case::ParallelTail, Case::ForeignChunk] {
            let mut times = [Vec::new(), Vec::new()];
            for _ in 0..ROUNDS {
                for batch_park in [false, true, true, false] {
                    times[usize::from(batch_park)].push(sample(case, batch_park).as_secs_f64() * 1e6);
                }
            }
            for (batch_park, times) in times.iter_mut().enumerate() {
                times.sort_unstable_by(f64::total_cmp);
                let median = times[times.len() / 2];
                let p95 = times[times.len() * 95 / 100 - 1];
                println!("{case:?} batch_park={batch_park} n={} median_us={median:.1} p95_us={p95:.1}", times.len());
            }
        }
    }
}

#[cfg(test)]
mod pool_tests {
    #[test]
    fn blocking_wait_boosts_only_the_recording_owner_until_it_releases() {
        use std::sync::mpsc::sync_channel;
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
            THREAD_PRIORITY_NORMAL,
        };

        let (send, receive) = sync_channel(0);
        let (release, released) = sync_channel::<()>(0);
        let worker = std::thread::spawn(move || {
            // SAFETY: this thread sets only its own priority.
            assert_ne!(unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_NORMAL) }, 0);
            send.send(crate::deadline::Producer::register().unwrap()).unwrap();
            let _ = released.recv();
        });
        let handle = receive.recv().unwrap();
        // SAFETY: the Arc keeps the worker's handle valid for every query.
        let priority = || handle.priority();
        let mut recording = super::Inner {
            active: true,
            worker: Some(handle.clone()),
            ..Default::default()
        };
        assert_eq!(priority(), THREAD_PRIORITY_NORMAL);
        let loan = recording.boost_worker();
        let other = recording.boost_worker();
        assert_eq!(priority(), THREAD_PRIORITY_ABOVE_NORMAL);
        recording.release();
        drop(loan);
        drop(other);
        assert_eq!(priority(), THREAD_PRIORITY_NORMAL);
        release.send(()).unwrap();
        worker.join().unwrap();
    }

    use super::*;

    #[test]
    fn the_pool_keeps_at_most_its_bytes() {
        let mut pool = Pool::new();
        // 1,024 streams grown to the most a stream may be kept at: 48 MiB
        // without the ceiling.
        for _ in 0..1024 {
            pool.keep(Vec::with_capacity(16 * CHUNK));
        }
        assert!(pool.bytes <= POOL_BYTES, "{} bytes kept", pool.bytes);
        assert_eq!(pool.bytes, pool.streams.iter().map(|s| s.capacity() * 8).sum::<usize>());
        // Bigger than a stream is kept at: freed.
        let before = pool.streams.len();
        let mut pool2 = Pool::new();
        pool2.keep(Vec::with_capacity(16 * CHUNK + 1));
        assert!(pool2.streams.is_empty() && pool2.bytes == 0);
        // Taking gives the bytes back, and room for another.
        let s = pool.take().expect("a stream kept");
        assert!(s.is_empty());
        assert_eq!(pool.streams.len(), before - 1);
        assert_eq!(pool.bytes, pool.streams.iter().map(|s| s.capacity() * 8).sum::<usize>());
        pool.keep(s);
        assert_eq!(pool.streams.len(), before);
        assert!(pool.bytes <= POOL_BYTES);
    }

    #[test]
    fn streams_of_the_usual_size_are_kept_as_before() {
        let mut pool = Pool::new();
        for _ in 0..2000 {
            pool.keep(Vec::with_capacity(chunk() + 256));
        }
        // The count, not the bytes, is what stops them (5 MiB < 8 MiB).
        assert_eq!(pool.streams.len(), 1024);
        assert!(pool.bytes <= POOL_BYTES);
        while pool.take().is_some() {}
        assert_eq!(pool.bytes, 0);
    }
}

#[cfg(test)]
mod table_tests {
    use super::*;

    /// Methods of the list table that a list written down may keep as they
    /// are: they do not touch the list's host side, or only for PIX (a
    /// front list has no host list, so its markers are logged only).
    fn kept_as_is() -> [*const (); 6] {
        [
            super::super::list_query as *const (),
            super::super::list_release as *const (),
            object::parent_device as *const (),
            super::super::list_type as *const (),
            super::super::ignored_state as *const (),
            super::super::driver_hint as *const (),
        ]
    }

    /// Every method the list table implements is written down by a list
    /// whose calls are written down, or is one of [`kept_as_is`]: a method
    /// added to the table later and not written down would reach the front
    /// list, which has no host list, and its call would be lost.
    #[test]
    fn every_implemented_list_method_is_written_down_or_kept_on_purpose() {
        let missing = object::d3d12_object(object::missing_table::<LIST, 160>());
        let kept = kept_as_is();
        for newer in [false, true] {
            let plain = super::super::list_table(newer);
            let thin = table(newer);
            for slot in 0..160 {
                if plain[slot] == missing[slot] {
                    assert_eq!(thin[slot], missing[slot], "slot {slot} (newer {newer}) is new in the thin table only");
                    continue;
                }
                if kept.contains(&plain[slot]) {
                    continue;
                }
                assert_ne!(
                    thin[slot], plain[slot],
                    "slot {slot} (newer {newer}): implemented by the list table but not written down (thin::MINE)"
                );
            }
        }
    }
}

#[cfg(test)]
mod table_lock_tests {
    use super::*;

    /// No lock of table `i` is held for writing.
    fn free(i: usize) -> bool {
        LOCKS[i][..lanes()].iter().all(|s| s.0.try_read().is_ok())
    }

    #[test]
    fn a_rewrite_covers_the_inline_lane_and_every_worker_until_drop() {
        const TABLE: usize = 23;
        let rewrite = Rewriting::begin();
        table_writing(TABLE as u32);
        table_writing(TABLE as u32);
        assert_eq!(HELD.with_borrow(Vec::len), lanes());
        for shard in &LOCKS[TABLE][..lanes()] {
            assert!(matches!(shard.0.try_read(), Err(std::sync::TryLockError::WouldBlock)));
        }
        drop(rewrite);
        assert!(free(TABLE));
        assert!(HELD.with_borrow(Vec::is_empty));
    }

    #[test]
    fn a_rewrite_keeps_draws_from_the_tables_it_writes_and_no_others() {
        // Outside a rewrite nothing is taken.
        table_writing(6);
        assert!(free(6));
        let rewrite = Rewriting::begin();
        assert!(free(6) && free(9));
        table_writing(6);
        table_writing(6);
        assert!(!free(6) && free(9));
        // A second table of the same rewrite (a block's setter binding another).
        table_writing(9);
        assert!(!free(6) && !free(9));
        drop(rewrite);
        assert!(free(6) && free(9) && !rewriting());
    }
}

#[cfg(test)]
mod upload_tests {
    use super::super::*;

    fn closed_list() -> Box<List> {
        let mut list = Box::new(List {
            object: Object::new(&NEWER_LIST_FUNCTIONS),
            kind: 0,
            put: [0; 5],
            reserved: [0; 64],
            graphics_root_headers: [0; 128],
            compute_root_headers: [0; 128],
            pipeline_shadow: [0; 8],
            newer: [0; 256],
            uploads: Default::default(),
            host: None,
            state: Default::default(),
            earlier: Vec::new(),
            gate: Vec::new(),
            taken: std::sync::atomic::AtomicBool::new(false),
            worked: std::sync::atomic::AtomicBool::new(false),
            syncs: std::sync::atomic::AtomicU32::new(0),
            thin: thin::Front::default(),
        });
        list.thin.closed = true;
        list
    }

    /// A list closed (or never recorded) still gets a block, aligned and
    /// kept until its next reset, as without the deferral: the title reads
    /// through the pointer it is given.
    #[test]
    fn a_closed_list_still_gets_an_upload_block() {
        let list = closed_list();
        let this: This = (&*list as *const List).cast();
        let place = super::allocate_upload(this, 100, 256);
        assert!(!place.is_null());
        assert_eq!(place as usize % 256, 0);
        // SAFETY: 100 bytes were handed out.
        unsafe { std::ptr::write_bytes(place, 0xab, 100) };
        assert_eq!(list.thin.unrecorded.len(), 1);
        assert!(list.thin.words.is_empty(), "nothing is written down on a closed list");
    }

    #[test]
    fn deferred_recording_pins_com_objects_until_drop() {
        use std::sync::atomic::{AtomicBool, Ordering};
        #[repr(C)]
        struct Dummy {
            object: Object,
            dropped: *const AtomicBool,
        }
        impl Drop for Dummy {
            fn drop(&mut self) {
                unsafe { (*self.dropped).store(true, Ordering::SeqCst) };
            }
        }
        extern "system" fn dummy_release(this: This) -> u32 {
            object::release_boxed::<Dummy>(this)
        }
        static DUMMY_TABLE: Table<8> = {
            let mut f = object::missing_table::<{ object::PIPELINE }, 8>();
            f[2] = dummy_release as *const ();
            Table(f)
        };

        let dropped = AtomicBool::new(false);
        let dummy = Box::into_raw(Box::new(Dummy {
            object: Object::new(&DUMMY_TABLE),
            dropped: &dropped,
        }))
        .cast_const()
        .cast::<Object>();
        object::add_ref(dummy); // title's initial ref = 1

        let mut list = closed_list();
        let this: This = (&*list as *const List).cast();
        // Closed list must not retain.
        list.thin.retain(dummy);
        assert!(list.thin.refs.is_empty());

        // Begin a recording and bind `dummy` as pipeline.
        list.thin.begin(0, dummy);
        // Repeated consecutive bind is deduplicated (still 1 retained ref).
        super::set_pipeline(this, dummy);
        assert_eq!(list.thin.refs.len(), 1);

        // Simulate title releasing its own reference while the deferred recording is still live!
        assert_eq!(dummy_release(dummy), 1);
        assert!(!dropped.load(Ordering::SeqCst), "recording must keep COM object alive");

        // Leaving/dropping the recording must release the pinned ref and free `Dummy`.
        list.thin.leave();
        assert!(dropped.load(Ordering::SeqCst), "pinned COM object must be released when recording ends");
    }

    #[test]
    fn deferred_translator_threads_scale_across_cpu_tiers_and_respect_override() {
        use super::{MOST_THREADS, defer_priority_boost, threads_for};
        assert_eq!(threads_for(4, None), 2);
        assert_eq!(threads_for(8, None), 4);
        assert_eq!(threads_for(12, None), 5);
        assert_eq!(threads_for(16, None), 7);
        assert_eq!(threads_for(20, None), 8);
        assert_eq!(threads_for(24, None), 10);
        assert_eq!(threads_for(32, None), 12);
        assert_eq!(threads_for(12, Some("9")), 9);
        assert_eq!(threads_for(12, Some("999")), MOST_THREADS);
        assert_eq!(threads_for(12, Some("0")), 5);

        assert!(defer_priority_boost(Some("above_normal"), 16));
        assert!(defer_priority_boost(Some("ABOVE_NORMAL"), 16));
        assert!(defer_priority_boost(Some("1"), 16));
    }

    #[test]
    fn translator_threads_run_normal_unless_cores_are_spare_or_asked() {
        use super::defer_priority_boost;
        // Unset: normal on 6C/12T and 8C/16T, so the streaming workers get time;
        // above normal from 20 logical processors.
        for logical in [8, 12, 16, 19] {
            assert!(!defer_priority_boost(None, logical), "{logical}");
            assert!(!defer_priority_boost(Some("bogus"), logical), "{logical}");
        }
        for logical in [20, 24, 32] {
            assert!(defer_priority_boost(None, logical), "{logical}");
        }
        // LARP_DEFER_LISTS_PRIORITY wins either way (quoted or not).
        for raw in ["above_normal", "above-normal", "high", "1", "on", "\"above_normal\""] {
            assert!(defer_priority_boost(Some(raw), 16), "{raw}");
        }
        for raw in ["normal", "NORMAL", " normal ", "\"normal\"", "'normal'", "0", "off", "false", "no"] {
            assert!(!defer_priority_boost(Some(raw), 32), "{raw}");
        }
    }

    #[test]
    fn deferred_recording_deduplicates_alternating_com_refs() {
        use std::sync::atomic::{AtomicBool, Ordering};
        #[repr(C)]
        struct Dummy {
            object: Object,
            dropped: *const AtomicBool,
        }
        impl Drop for Dummy {
            fn drop(&mut self) {
                unsafe { (*self.dropped).store(true, Ordering::SeqCst) };
            }
        }
        extern "system" fn dummy_release(this: This) -> u32 {
            object::release_boxed::<Dummy>(this)
        }
        static DUMMY_TABLE: Table<8> = {
            let mut f = object::missing_table::<{ object::PIPELINE }, 8>();
            f[2] = dummy_release as *const ();
            Table(f)
        };
        let make = |flag: &AtomicBool| -> This {
            let ptr = Box::into_raw(Box::new(Dummy {
                object: Object::new(&DUMMY_TABLE),
                dropped: flag,
            }))
            .cast_const()
            .cast::<Object>();
            object::add_ref(ptr);
            ptr
        };
        let (da, db) = (AtomicBool::new(false), AtomicBool::new(false));
        let (a, b) = (make(&da), make(&db));
        let mut list = closed_list();
        let this: This = (&*list as *const List).cast();
        list.thin.begin(0, a);
        for _ in 0..8 {
            super::set_pipeline(this, b);
            super::set_pipeline(this, a);
        }
        // Only 2 refs pinned (one for `a`, one for `b`), not 17!
        assert_eq!(list.thin.refs.len(), 2);
        assert_eq!(dummy_release(a), 1);
        assert_eq!(dummy_release(b), 1);
        assert!(!da.load(Ordering::SeqCst) && !db.load(Ordering::SeqCst));
        list.thin.leave();
        assert!(da.load(Ordering::SeqCst) && db.load(Ordering::SeqCst));
    }

    #[test]
    fn inline_work_stealing_completes_chunks_once_in_order_with_safe_com_lifetime() {
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::{Arc, Barrier, Mutex};

        #[repr(C)]
        struct Dummy {
            object: Object,
            dropped: *const AtomicBool,
        }
        impl Drop for Dummy {
            fn drop(&mut self) {
                // SAFETY: `dropped` lives on the test stack until after all threads join.
                unsafe { (*self.dropped).store(true, Ordering::SeqCst) };
            }
        }
        extern "system" fn dummy_release(this: This) -> u32 {
            object::release_boxed::<Dummy>(this)
        }
        static DUMMY_TABLE: Table<8> = {
            let mut f = object::missing_table::<{ object::PIPELINE }, 8>();
            f[2] = dummy_release as *const ();
            Table(f)
        };

        // Run multiple concurrent rounds proving:
        // 1) A worker running chunk 0 cooperatively yields chunks 1..N to the waiting thread.
        // 2) Every chunk executes strictly once in FIFO order (zero double execution, zero race).
        // 3) Pinned COM objects remain alive throughout every stolen chunk and release after CLOSE.
        for round in 0..8u64 {
            const CHUNKS: u64 = 12;
            let dropped = Arc::new(AtomicBool::new(false));
            let dummy = Box::into_raw(Box::new(Dummy {
                object: Object::new(&DUMMY_TABLE),
                dropped: Arc::as_ptr(&dropped),
            }))
            .cast_const()
            .cast::<Object>();
            object::add_ref(dummy); // recording's pinned ref

            let rec = Arc::new(super::Recording::new(0));
            {
                let mut inner = super::held(&rec.inner);
                // Non-zero sentinel so `run_active_with` does not allocate a real D3D12 back list.
                inner.back = 0x1000;
                rec.back_ptr.store(0x1000, Ordering::Release);
                inner.refs.push(dummy as usize);
                for seq in 0..CHUNKS {
                    inner.chunks.push_back(vec![seq, u64::from(seq + 1 == CHUNKS)]);
                }
                inner.queued = true;
            }
            rec.handed.store(CHUNKS, Ordering::Release);

            let executed = Arc::new(Mutex::new(Vec::<u64>::new()));
            let in_flight = Arc::new(AtomicUsize::new(0));
            let stolen_by_waiter = Arc::new(AtomicUsize::new(0));
            let worker_started = Arc::new(Barrier::new(2));
            let waiter_registered = Arc::new(AtomicBool::new(false));

            let rec_w = Arc::clone(&rec);
            let exec_w = Arc::clone(&executed);
            let inf_w = Arc::clone(&in_flight);
            let drop_w = Arc::clone(&dropped);
            let bar_w = Arc::clone(&worker_started);
            let reg_w = Arc::clone(&waiter_registered);

            let worker = std::thread::spawn(move || {
                rec_w.run_from_worker_with(true, |_back, chunk, _abandoned| {
                    // Single-thread exclusivity check on host command list.
                    assert_eq!(inf_w.fetch_add(1, Ordering::SeqCst), 0, "concurrent chunk execution detected");
                    assert!(!drop_w.load(Ordering::SeqCst), "COM object released before chunk completed");
                    let seq = chunk[0];
                    let closed = chunk[1] != 0;
                    if seq == 0 {
                        bar_w.wait();
                        // Give the waiter a moment to register on `rec.waiters` so handoff fires.
                        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(50);
                        while !reg_w.load(Ordering::Acquire) && std::time::Instant::now() < deadline {
                            std::thread::yield_now();
                        }
                        std::thread::sleep(std::time::Duration::from_millis(2));
                    }
                    exec_w.lock().unwrap().push(seq);
                    assert_eq!(inf_w.fetch_sub(1, Ordering::SeqCst), 1);
                    (1, closed)
                });
            });

            // Wait until the worker is inside chunk 0, then wait + steal remaining chunks inline!
            worker_started.wait();
            waiter_registered.store(true, Ordering::Release);
            let exec_m = Arc::clone(&executed);
            let inf_m = Arc::clone(&in_flight);
            let drop_m = Arc::clone(&dropped);
            let stole_m = Arc::clone(&stolen_by_waiter);
            rec.wait_with(true, |_back, chunk, _abandoned| {
                assert_eq!(inf_m.fetch_add(1, Ordering::SeqCst), 0, "concurrent chunk execution detected");
                assert!(!drop_m.load(Ordering::SeqCst), "COM object released before stolen chunk completed");
                let seq = chunk[0];
                let closed = chunk[1] != 0;
                stole_m.fetch_add(1, Ordering::Relaxed);
                exec_m.lock().unwrap().push(seq);
                assert_eq!(inf_m.fetch_sub(1, Ordering::SeqCst), 1);
                (1, closed)
            });

            worker.join().expect("worker thread must not panic");
            assert!(rec.done(), "round {round}: recording must be marked done");
            assert!(
                stolen_by_waiter.load(Ordering::Relaxed) >= 1,
                "round {round}: waiting thread should have stolen remaining chunks inline"
            );
            let seqs = executed.lock().unwrap().clone();
            let expected: Vec<u64> = (0..CHUNKS).collect();
            assert_eq!(seqs, expected, "round {round}: chunks must execute exactly once in strict FIFO order");
            assert!(dropped.load(Ordering::SeqCst), "round {round}: COM object must be released after CLOSE");

            // Clear sentinel back pointer so `Recording::drop` does not close or free `0x1000`.
            super::held(&rec.inner).back = 0;
            rec.back_ptr.store(0, Ordering::Release);
        }
    }

    #[test]
    fn adaptive_chunk_words_shrinks_under_backlog_and_waiters() {
        assert_eq!(super::adaptive_chunk_words(0, false), super::CHUNK);
        assert_eq!(super::adaptive_chunk_words(2, false), super::CHUNK);
        assert_eq!(super::adaptive_chunk_words(3, false), super::CHUNK_MEDIUM);
        assert_eq!(super::adaptive_chunk_words(6, false), super::CHUNK_MEDIUM);
        assert_eq!(super::adaptive_chunk_words(7, false), super::CHUNK_FINE);
        assert_eq!(super::adaptive_chunk_words(0, true), super::CHUNK_FINE);
    }

    #[test]
    fn ema_frame_pacer_shrinks_chunk_under_high_thin_wait_and_recovers_when_calm() {
        use std::sync::atomic::Ordering::Relaxed;
        super::PREP_EMA_US.store(0, Relaxed);
        super::THIN_WAIT_EMA_US.store(0, Relaxed);
        super::PACER_CHUNK.store(super::CHUNK, Relaxed);

        for _ in 0..8 {
            super::update_pacer_ema(12_000, 18_000);
        }
        assert_eq!(super::PACER_CHUNK.load(Relaxed), super::CHUNK_FINE);
        assert_eq!(super::adaptive_chunk_limit(), super::CHUNK_FINE);

        for _ in 0..32 {
            super::update_pacer_ema(14_000, 200);
        }
        assert_eq!(super::PACER_CHUNK.load(Relaxed), super::CHUNK);
    }

    #[test]
    fn multi_queue_stealing_drains_urgent_first_and_requeues_remaining_chunks() {
        stealing_round(super::ReadyMode::OFF);
    }

    #[test]
    fn eight_shard_experiment_keeps_urgent_first_and_requeues_remaining_chunks() {
        stealing_round(super::ReadyMode { shards8: true, fast_promote: false });
    }

    #[test]
    fn fast_promote_experiment_keeps_urgent_first_and_requeues_remaining_chunks() {
        stealing_round(super::ReadyMode { shards8: false, fast_promote: true });
        stealing_round(super::ReadyMode { shards8: true, fast_promote: true });
    }

    #[test]
    fn fast_promote_takes_no_shard_lock_when_the_batch_is_done() {
        use std::sync::Arc;
        use std::sync::atomic::Ordering;
        for mode in [super::ReadyMode::OFF, super::ReadyMode { shards8: false, fast_promote: true }] {
            let queues = super::ReadyQueues::new();
            queues.mode.set(mode).expect("a fresh queue's mode");
            let queued = Arc::new(super::Recording::new(0));
            let finished = Arc::new(super::Recording::new(0));
            finished.done.store(true, Ordering::Release);
            queues.push(Arc::clone(&queued));
            // Every recording the batch waits for is done.
            // The shard the push used (the first): any lock of it here would never return.
            let held_shard = super::held(&queues.shards[0].q);
            let mut scratch = Vec::new();
            if mode.fast_promote {
                // Returns with a shard's lock held elsewhere: it took none.
                queues.promote_batch(&[Arc::clone(&finished)], &mut scratch);
                assert!(scratch.is_empty());
            }
            drop(held_shard);
            queues.promote_batch(&[Arc::clone(&finished)], &mut scratch);
            assert!(scratch.is_empty());
            assert!(super::held(&queues.urgent).is_empty());
            // One not done is still promoted ahead, past the empty shards.
            queues.promote_batch(&[Arc::clone(&queued)], &mut scratch);
            assert_eq!(scratch.len(), 1);
            assert!(Arc::ptr_eq(&super::held(&queues.urgent)[0], &queued));
            if mode.track_len() {
                assert!(queues.shards.iter().all(|s| s.len.load(Ordering::Acquire) == 0));
            }
            assert!(Arc::ptr_eq(&queues.pop_or_steal(0).expect("the promoted one"), &queued));
            assert_eq!(queues.backlog(), 0);
        }
    }

    #[test]
    fn ready_modes_default_to_eight_shards_and_fast_promote_and_turn_off_by_flag() {
        let default = super::ReadyMode::DEFAULT;
        assert_eq!(default, super::ReadyMode { shards8: true, fast_promote: true });
        assert_eq!((default.shards(), default.track_len()), (8, true));
        let off = super::ReadyMode::OFF;
        assert_eq!((off.shards(), off.track_len()), (4, false));
        let eight = super::ReadyMode { shards8: true, fast_promote: false };
        assert_eq!((eight.shards(), eight.track_len()), (8, true));
        let fast = super::ReadyMode { shards8: false, fast_promote: true };
        assert_eq!((fast.shards(), fast.track_len()), (4, true));
        // Unset (as in this test run): the default.
        if std::env::var_os("DAIRI_EXP_THIN_SHARDS8").is_none() && std::env::var_os("DAIRI_EXP_THIN_FAST_PROMOTE").is_none() {
            assert_eq!(super::ReadyMode::from_env(), default);
        }
    }

    /// Producers push while workers park and wake (`wait_for_work`): every
    /// recording is taken once and no wake-up is lost, in either mode.
    fn producers_and_parked_workers(mode: super::ReadyMode) {
        use std::sync::Arc;
        use std::sync::mpsc;
        use std::time::Duration;
        const EACH: usize = 200;
        const THREADS: usize = 4;
        let queues = Arc::new(super::ReadyQueues::new());
        queues.mode.set(mode).expect("a fresh queue's mode");
        let (done, finished) = mpsc::channel();
        for w in 0..THREADS {
            let (queues, done) = (Arc::clone(&queues), done.clone());
            std::thread::spawn(move || {
                for _ in 0..EACH {
                    drop(queues.wait_for_work(w));
                }
                let _ = done.send(());
            });
        }
        for _ in 0..THREADS {
            let queues = Arc::clone(&queues);
            std::thread::spawn(move || {
                for i in 0..EACH {
                    queues.push(Arc::new(super::Recording::new(0)));
                    if i % 16 == 0 {
                        std::thread::yield_now();
                    }
                }
            });
        }
        for _ in 0..THREADS {
            finished.recv_timeout(Duration::from_secs(20)).expect("a worker never woke for a pushed recording");
        }
        assert_eq!(queues.backlog(), 0);
        assert!(queues.shards.iter().all(|s| super::held(&s.q).is_empty()));
        if mode.track_len() {
            assert!(queues.shards.iter().all(|s| s.len.load(std::sync::atomic::Ordering::Acquire) == 0));
        }
    }

    #[test]
    fn parked_workers_never_miss_a_push_in_either_mode() {
        producers_and_parked_workers(super::ReadyMode::OFF);
        producers_and_parked_workers(super::ReadyMode { shards8: true, fast_promote: false });
        producers_and_parked_workers(super::ReadyMode { shards8: true, fast_promote: true });
    }

    fn stealing_round(mode: super::ReadyMode) {
        use std::sync::atomic::Ordering;
        use std::sync::{Arc, Mutex};

        let queues = super::ReadyQueues::new();
        queues.mode.set(mode).expect("a fresh queue's mode");
        let make_rec = |chunks: &[u64]| {
            let rec = Arc::new(super::Recording::new(0));
            {
                let mut inner = super::held(&rec.inner);
                inner.back = 0x2000;
                rec.back_ptr.store(0x2000, Ordering::Release);
                for (idx, &tag) in chunks.iter().enumerate() {
                    inner.chunks.push_back(vec![tag, u64::from(idx + 1 == chunks.len())]);
                }
                inner.queued = true;
            }
            rec.handed.store(chunks.len() as u64, Ordering::Release);
            rec
        };

        let bg0 = make_rec(&[10, 11]);
        let bg1 = make_rec(&[20, 21]);
        let urgent_rec = make_rec(&[99]);
        queues.push(Arc::clone(&bg0));
        queues.push(Arc::clone(&bg1));
        queues.push(Arc::clone(&urgent_rec));
        assert_eq!(queues.backlog(), 3);

        // Promote `urgent_rec` into the urgent queue: any worker shard pops it first.
        let mut scratch = Vec::new();
        queues.promote_batch(&[Arc::clone(&urgent_rec)], &mut scratch);
        let first = queues.pop_or_steal(2).expect("urgent recording must pop first");
        assert!(Arc::ptr_eq(&first, &urgent_rec));

        // Steal strictly ONE chunk from the next ready recording and verify its
        // second chunk is automatically re-queued back into `queues`.
        let next = queues.pop_or_steal(3).expect("should steal across shards");
        let executed = Arc::new(Mutex::new(Vec::<u64>::new()));
        let exec_log = Arc::clone(&executed);
        assert!(next.run_one_chunk_stolen_with(&queues, |_back, chunk, _abandoned| {
            exec_log.lock().unwrap().push(chunk[0]);
            (1, chunk[1] != 0)
        }));
        assert!(!next.done(), "only one of two chunks should have run");
        assert_eq!(executed.lock().unwrap().len(), 1);
        assert_eq!(queues.backlog(), 2, "remaining chunk must be re-queued");

        // Drain all remaining chunks across all shards.
        while let Some(rec) = queues.pop_or_steal(0) {
            let exec_log = Arc::clone(&executed);
            rec.run_one_chunk_stolen_with(&queues, |_back, chunk, _abandoned| {
                exec_log.lock().unwrap().push(chunk[0]);
                (1, chunk[1] != 0)
            });
        }
        assert!(bg0.done() && bg1.done());
        assert_eq!(queues.backlog(), 0);
        let mut seen = executed.lock().unwrap().clone();
        seen.sort_unstable();
        assert_eq!(seen, vec![10, 11, 20, 21]);

        for rec in [bg0, bg1, urgent_rec] {
            super::held(&rec.inner).back = 0;
            rec.back_ptr.store(0, Ordering::Release);
        }
    }
}
