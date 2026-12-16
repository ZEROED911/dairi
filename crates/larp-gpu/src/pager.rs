//! The layer's allocator of streamed memory, in place of the title's pager.
//!
//! **What it replaces.** The title's pager hands streamed resources
//! address ranges in two windows (A for the CPU, B for the GPU) and
//! maps pool pages under them with page-mapping calls on its own copy
//! queue. Here the windows are one
//! arena of ordinary title memory, write-watched like any plain reservation
//! (`crate::watch`), and nothing is mapped or unmapped in it: the
//! front end replaces the pager's entry points whole (`apps/larp`
//! `hooks::stream_pager`) and they call this module. `xmem_pager_init`
//! publishes the arena as both windows, so every address the title derives
//! from them (window B to A and back) is the arena address itself; the
//! title's own windows stay reserved and idle.
//!
//! **The arena.** A reservation of the window's size in the title's own
//! window's address range, made by the runtime as the title's plain
//! reservations are (`larp_hle` xmem `XMemVirtualAlloc`, registered in
//! `crate::regions`). Its pages are committed where the title's pager
//! mapped pool pages and decommitted where it unmapped them: a block's
//! first pages, as many as its chunk's size rounded to 64 KiB (the title
//! maps no more of a block), and a small page, at the hand-out; all of them
//! when the block or the emptied small page goes back to the free ones
//! (one a storage read still writes: when it leaves its rest). So what the
//! process has committed of the arena is what is handed out, and a title
//! or layer access to memory given back faults as it would on the console
//! once the unmap ran, where it read whatever the next owner wrote. The
//! layer's own reads of title memory at an address it holds from before a
//! release go through the kernel and fail there (`crate::safecopy`). Two
//! of its accesses come after the recording. The rectangle expansion
//! (`crate::draw`) reads its vertices at the submission: a streamed
//! buffer's only where a pipeline got no rectangle stage and its vertex
//! buffer is a piece (the pieces' line counts those reads). It reads a
//! piece's system copy with a copy that fails instead of faulting
//! (`crate::safecopy` `copy_known`): a page decommitted by then leaves the
//! rectangles zeroed and not drawn (counted in the pieces' line), and one
//! handed out again holds the next owner's bytes, as on the console. A
//! read-back's rows (`crate::host` `read_backs`) are written to the
//! address of the title's buffer object, which for a streamed buffer is
//! its piece's and no memory at all (`crate::pieces`).
//!
//! **The shapes.** As the title's pager hands them out:
//! - A chunk of over 61441 bytes gets a block of its own: 64 KiB pages, a
//!   power of two of them, aligned to the block's size, from a buddy
//!   allocator over the arena's pages ([`Buddy`]); the lowest free address
//!   that fits is taken.
//! - A smaller chunk gets 4 KiB slots in a small page (one 64 KiB page of 16
//!   slots); a chunk of the CPU (a resource map's virtual chunk) and one of
//!   the GPU (a physical chunk) never share a page. The first run of free
//!   slots that fits is taken, in the lowest page that has one.
//! - A map with a page count (`small_pages`, the trim of its last virtual
//!   chunk) gives back all of that chunk but its first slots: its page
//!   becomes a small page whose first `small_pages` slots stay handed out.
//!
//! **The budget.** The title's counter `g_mem_stream_pool_used` is kept as
//! the title's pager keeps it, under the title's own lock
//! (`g_xmem_pager_lock`, through the title's lock functions): a block costs
//! its chunk's size rounded to 64 KiB, a new small page adds 64 KiB, and an
//! emptied small page takes it back. A map reserves its
//! blocks' budget first; small chunks reuse existing pages before charging
//! for a new one. Any budget refusal sets `g_mem_stream_starved`, and a
//! failed map returns its reservation and all its hand-outs. The peak is
//! kept. This module keeps its own count from what it holds, for the frame
//! line beside the title's.
//!
//! **The GPU side.** Nothing of the arena is on the card: a buffer whose
//! memory lies in it has a piece of the layer's buffers (`crate::pieces`),
//! made from its bytes there and released when the memory comes back here
//! (a block, a small page's slots), and the ray-tracing structures named
//! in that memory end with it (`crate::rt::released`). Mip levels hold no
//! range of the arena: they are held under handles (`crate::mips`). A
//! loaded texture's bytes come with its chunk and go to the card under a
//! handle at the place; the pages that hold nothing else stay handed out
//! and committed, their content given up (`crate::streamed::placed`). Where
//! the title's pager would have unmapped pages of window B, the texture
//! events hear it (`crate::texevents::unmapped`).
//!
//! **Reads in flight.** The title's pager counts a block's users: a storage
//! read into a block holds it from its enqueue to its batch's poll, so a
//! block released meanwhile is not handed out again until the read is done.
//! Here a block or an emptied small page that a read the layer serves still
//! writes ([`install`]'s question, answered by the storage queue) rests
//! until it does not, and is looked at again before the next block is taken.
//! The title's count leaves at the release, as the title's does.
//!
//! **Checks.** A wrong hand-out corrupts memory silently. Every hand-out is
//! taken from free space only, so two live ones cannot overlap; every
//! release is checked against what is live there (a block of that shape, or
//! slots all handed out), and one that does not match is refused and said
//! loudly ([`breach`]).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::{self, Relaxed}};
use std::sync::{Mutex, OnceLock};

/// The pager's page and a small page's slot.
pub const PAGE: usize = 64 << 10;
const SLOT: usize = 4 << 10;
/// The smallest chunk that gets a block of its own (the title's
/// `xmem_pager_alloc_resource_map`: a chunk of 0 to 61441 bytes gets slots).
const BIG: u64 = 61442;
/// Orders of the buddy allocator: blocks of 1 to 2^MAX_ORDER pages.
const MAX_ORDER: usize = 20;

/// Where the title keeps what the allocator works with: offsets resolved to
/// addresses in its image.
#[derive(Clone, Copy, Debug)]
pub struct Title {
    /// `g_xmem_pager_lock` and the title's functions that take and give
    /// it (`fn(&lock)`).
    pub lock: usize,
    pub lock_fn: usize,
    pub unlock_fn: usize,
    /// `g_mem_stream_pool_used`, `g_mem_stream_pool_budget` (eight bytes
    /// each), `g_mem_stream_starved` (a byte) and the peak of the used
    /// count (eight bytes).
    pub used: usize,
    pub budget: usize,
    pub starved: usize,
    pub peak: usize,
    /// `g_mem_stream_category_budgets`: [`CATEGORIES`] budgets of eight
    /// bytes each.
    pub categories: usize,
}

/// The title's streaming categories, each with a budget of its own.
const CATEGORIES: usize = 10;

/// Where the title keeps the allocator's lock and counters ([`install`]).
static TITLE: OnceLock<Title> = OnceLock::new();
/// The category-scaling target in bytes. Zero uses the automatic target.
static ASKED: AtomicU64 = AtomicU64::new(0);
/// Whether a storage read the layer serves, not finished, writes `[at, at +
/// len)` (`larp_hle` dstorage `destination_in_flight`).
static IN_FLIGHT: OnceLock<fn(usize, usize) -> bool> = OnceLock::new();
/// The arena's start and length, from [`open`].
static ARENA: [AtomicUsize; 2] = [AtomicUsize::new(0), AtomicUsize::new(0)];
/// The length of the reservation [`open`] was given, which the title is told as its windows'
/// size (the arena is its whole 64 KiB pages).
static RESERVED: AtomicUsize = AtomicUsize::new(0);

/// Whether any of `[at, at + len)` lies in the address range of streamed memory: the
/// reservation published as the pager's windows, `[base, base + its size)` as the title tests
/// an address against them (false before [`open`]). No buffer of `crate::rt` that holds
/// ray-tracing structures has a card range that meets it, so a structure's card address is
/// never a prebuilt structure's title address, nor an address the title would rebase as one
/// of its windows'.
pub(crate) fn meets_window(at: u64, len: u64) -> bool {
    let (base, size) = (ARENA[0].load(Relaxed) as u64, RESERVED.load(Relaxed) as u64);
    size != 0 && at < base + size && base < at.saturating_add(len.max(1))
}

/// Whether `[at, at + len)` lies in the arena (none before [`open`]).
pub(crate) fn in_arena(at: usize, len: usize) -> bool {
    let (base, size) = (ARENA[0].load(Relaxed), ARENA[1].load(Relaxed));
    size != 0 && at >= base && at.checked_add(len).is_some_and(|end| end <= base + size)
}

/// The front end replaced the pager's entry points; `title` is where the
/// title keeps its lock and counters, `in_flight` whether a storage read
/// still writes a range, and `budget` the launch's category-scaling target.
/// Call before the title runs.
pub fn install(title: Title, in_flight: fn(usize, usize) -> bool, budget: Option<u64>) {
    let _ = TITLE.set(title);
    let _ = IN_FLIGHT.set(in_flight);
    ASKED.store(budget.unwrap_or(0), Relaxed);
}

/// The target for scaling streaming categories. Use the explicit target when
/// present. For an adapter under 10 GiB, otherwise use a third of the lesser
/// of its dedicated memory and the current process budget, rounded to 64 KiB.
fn auto_category_target(asked: u64, process_budget: u64, physical: u64) -> u64 {
    if asked != 0 {
        return asked;
    }
    if physical == 0 || physical >= (10 << 30) {
        return 0;
    }
    (process_budget.min(physical) / 3) & !0xFFFF
}

/// The target the launch asked for (`larp run --stream-budget`) lowers
/// the category budgets in its ratio to the console pool. Where the
/// launch asked for none and the adapter's dedicated
/// memory is under 10 GiB, a third of the smaller of that and the
/// process's card budget is used instead ([`auto_category_target`]).
///
/// The title's budgets are constants its graphics init sets by the console
/// it sees (`xmem_set_stream_budgets`). When a category is over budget,
/// the title lowers the level caps of the lowest-priority owners in it.
///
/// Keep the native total pool: it also admits loads that category fitting
/// cannot discard, including the resources needed to finish opening a map
/// or phone. Lowering that pool to the card's streaming target can leave
/// those loads retrying forever even after category caps have been lowered.
/// The total pool is host memory, not a hard limit on host VRAM; the card's
/// allocations still obey the separate card-memory budget.
///
/// Called from [`open`]: the title's init calls the pager's init right
/// after it has set the budgets and has read the pool's for nothing but
/// that call's arguments, and no hand-out comes before it. A budget is a
/// multiple of 64 KiB. A target at or above the native pool changes nothing.
fn lower_categories() {
    let asked = ASKED.load(Relaxed) & !0xFFFF;
    let source = if asked != 0 { "--stream-budget" } else { "auto for this card's memory" };
    let physical = crate::host::host().map_or(0, |h| h.adapter_memory());
    let process = crate::cardmem::figures().map_or(0, |f| f.budget);
    let asked = auto_category_target(asked, process, physical);
    if asked == 0 {
        return;
    }
    let t = title();
    // SAFETY: init is paused and the title's native pool counter is live.
    let own = unsafe { (t.budget as *const u64).read_volatile() };
    if own == 0 || asked >= own {
        tracing::warn!(
            asked_mb = asked >> 20,
            title_mb = own >> 20,
            "streamed memory: the category target ({}) is not below the native pool; category budgets stay unchanged",
            source
        );
        return;
    }
    // SAFETY: init is paused in the pager's open, before any hand-out;
    // the resolved counters and ten categories are live title memory.
    let Some(categories) = (unsafe { scale_categories(t, asked) }) else { return };
    let mb = |i: usize| categories.iter().map(|c| format!("{:.1}", c[i] as f64 / 1048576.0)).collect::<Vec<_>>().join(", ");
    tracing::info!(
        "streamed memory: the native total pool stays {} MB; category target {} MB ({}), category budgets from {} MB to {} MB",
        own >> 20,
        asked >> 20,
        source,
        mb(0),
        mb(1)
    );
}

/// Lowers category targets without restricting the admission of required loads.
/// Returns each category's old and new budget, or None for no reduction.
///
/// # Safety
/// The title's counters and category array are live and init is paused
/// before any streaming worker can use them.
unsafe fn scale_categories(t: &Title, asked: u64) -> Option<[[u64; 2]; CATEGORIES]> {
    // SAFETY: the caller provides the native total pool counter.
    let own = unsafe { (t.budget as *const u64).read_volatile() };
    if asked == 0 || own == 0 || asked >= own {
        return None;
    }
    let mut categories = [[0u64; 2]; CATEGORIES];
    for (i, c) in categories.iter_mut().enumerate() {
        let at = (t.categories + i * 8) as *mut u64;
        // SAFETY: the title's ten budgets, eight bytes each, in its mapped
        // image; its init thread is in the pager's init and nothing reads
        // them before a hand-out.
        unsafe {
            c[0] = at.read_volatile();
            c[1] = ((u128::from(c[0]) * u128::from(asked) / u128::from(own)) as u64) & !0xFFFF;
            at.write_volatile(c[1]);
        }
    }
    Some(categories)
}

/// The arena `[base, base + len)` was reserved (in place of
/// `xmem_pager_init`): hand-outs come from it from now on.
pub fn open(base: usize, len: usize) {
    let pages = (len / PAGE) as u32;
    RESERVED.store(len, Relaxed);
    ARENA[0].store(base, Relaxed);
    ARENA[1].store(pages as usize * PAGE, Relaxed);
    *state() = Some(State::new(base, pages));
    lower_categories();
    elastic_arm(pages as u64 * PAGE as u64);
    tracing::debug!(
        base = format_args!("{base:#x}"),
        len = format_args!("{:#x}", pages as usize * PAGE),
        "streamed memory: the layer's allocator serves the pager's hand-outs from this arena (both of the pager's \
         windows)"
    );
    // A structure buffer made before the range was known may meet it (counted).
    crate::rt::window_opened(base as u64, len as u64);
}

/// The arena of `len` bytes could not be reserved: the pager's windows
/// stay unset (said).
pub fn not_reserved(len: usize) {
    tracing::error!(
        len = format_args!("{len:#x}"),
        "streamed memory: the arena could not be reserved; the pager's windows stay unset"
    );
}

fn title() -> &'static Title {
    TITLE.get().expect("the allocator is installed before the title runs")
}

/// The title's lock, held while this lives.
struct Locked<'a>(&'a Title);

impl Locked<'static> {
    fn take() -> Self {
        let t = title();
        // SAFETY: the title's lock function on its lock, as its pager calls it.
        let lock: extern "system" fn(usize) = unsafe { std::mem::transmute(t.lock_fn) };
        lock(t.lock);
        Locked(t)
    }
}

impl Drop for Locked<'_> {
    fn drop(&mut self) {
        // SAFETY: as above.
        let unlock: extern "system" fn(usize) = unsafe { std::mem::transmute(self.0.unlock_fn) };
        unlock(self.0.lock);
    }
}

impl Locked<'_> {
    fn used(&self) -> u64 {
        // SAFETY: the title's counter, eight bytes in its image; written
        // under the lock this holds.
        unsafe { (self.0.used as *const u64).read_volatile() }
    }
    fn set_used(&self, v: u64) {
        // SAFETY: as above.
        unsafe { (self.0.used as *mut u64).write_volatile(v) }
    }
    fn budget(&self) -> u64 {
        // SAFETY: as above.
        unsafe { (self.0.budget as *const u64).read_volatile() }
    }
    /// Checks additional committed bytes, not space reused in a small page.
    fn allows(&self, bytes: u64) -> bool {
        if self.used().checked_add(bytes).is_some_and(|used| used <= self.budget()) {
            return true;
        }
        self.starve();
        add(REFUSED_BUDGET, 1);
        refused_for_budget();
        false
    }
    fn starve(&self) {
        // SAFETY: the title's flag, a byte in its image.
        unsafe { (self.0.starved as *mut u8).write_volatile(1) }
    }
    fn peak(&self) {
        let used = self.used();
        // SAFETY: the title's peak, eight bytes in its image.
        unsafe {
            let peak = self.0.peak as *mut u64;
            if peak.read_volatile() < used {
                peak.write_volatile(used);
            }
        }
    }
}

/// What a block was handed out for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Kind {
    /// A resource map's virtual chunk: the CPU's.
    Cpu,
    /// A physical chunk: the GPU's.
    Gpu,
}

#[derive(Clone, Copy, Debug)]
struct Block {
    order: u8,
    kind: Kind,
    /// Its first pages that are committed: its chunk's.
    committed: u32,
}

/// A small page: whether it holds GPU chunks, and which of its 16 slots are
/// handed out.
#[derive(Clone, Copy, Debug)]
struct Small {
    gpu: bool,
    used: u16,
}

/// The longest run of free slots in a small page's bitmap: its start and
/// length.
fn longest_free(used: u16) -> (u32, u32) {
    let (mut best, mut at, mut run) = ((0, 0), 0, 0);
    for slot in 0..16 {
        if used >> slot & 1 == 0 {
            if run == 0 {
                at = slot;
            }
            run += 1;
            if run > best.1 {
                best = (at, run);
            }
        } else {
            run = 0;
        }
    }
    best
}

/// The first run of `n` free slots in a small page's bitmap.
fn first_fit(used: u16, n: u32) -> Option<u32> {
    let mask = ((1u32 << n) - 1) as u16;
    (0..=16 - n).find(|&slot| used & (mask << slot) == 0)
}

/// The buddy allocator over the arena's pages: free blocks by order, each
/// at a page aligned to its size.
struct Buddy {
    free: Vec<BTreeSet<u32>>,
}

impl Buddy {
    fn new(pages: u32) -> Buddy {
        let mut free = vec![BTreeSet::new(); MAX_ORDER + 1];
        let mut at = 0u32;
        while at < pages {
            let order = (0..=MAX_ORDER as u32)
                .rev()
                .find(|&k| at % (1 << k) == 0 && at as u64 + (1u64 << k) <= pages as u64)
                .unwrap_or(0);
            free[order as usize].insert(at);
            at += 1 << order;
        }
        Buddy { free }
    }

    /// A block of 2^`order` pages: the lowest free one that fits.
    fn take(&mut self, order: usize) -> Option<u32> {
        let (mut k, at) =
            (order..=MAX_ORDER).filter_map(|k| Some((k, *self.free[k].first()?))).min_by_key(|&(_, at)| at)?;
        self.free[k].remove(&at);
        while k > order {
            k -= 1;
            self.free[k].insert(at + (1 << k));
        }
        Some(at)
    }

    fn give(&mut self, mut at: u32, mut order: usize) {
        while order < MAX_ORDER {
            let buddy = at ^ (1 << order);
            if !self.free[order].remove(&buddy) {
                break;
            }
            at = at.min(buddy);
            order += 1;
        }
        self.free[order].insert(at);
    }
}

/// The order of the block for `bytes`: the power of two of pages that holds
/// them.
fn order_for(bytes: u64) -> usize {
    let pages = bytes.div_ceil(PAGE as u64).max(1);
    pages.next_power_of_two().trailing_zeros() as usize
}

fn round64k(bytes: u64) -> u64 {
    bytes.wrapping_add(0xFFFF) & !0xFFFF
}

struct State {
    base: usize,
    pages: u32,
    buddy: Buddy,
    /// Live blocks by first page.
    blocks: BTreeMap<u32, Block>,
    /// Small pages by page, and per class (CPU 0, GPU 1) and longest free
    /// run (1 to 16) the pages that have it.
    small: BTreeMap<u32, Small>,
    runs: [[BTreeSet<u32>; 17]; 2],
    /// Blocks given back while a storage read still wrote them (first
    /// page, order and committed pages): free again once it does not
    /// ([`State::settle`]).
    resting: Vec<(u32, usize, u32)>,
    /// What is handed out, by the allocator's own count: blocks of chunks
    /// (their chunks' bytes rounded to 64 KiB), small pages (64 KiB each).
    counted: u64,
    /// Free pages kept committed after being given back ([`Kept`]).
    kept: Kept,
    /// Pages handed out that were kept (warm) and that were committed fresh.
    warm: u64,
    fresh: u64,
}

/// Free pages of the arena that stay committed after being given back, so
/// that a hand-out over them commits nothing new and its first writes take
/// no demand-zero faults (the system zeroing a fresh page on first touch).
/// At most `limit` pages ([`keep_pages`]).
///
/// Which pages: the lowest ones. The buddy hands out the lowest free block
/// that fits, so the lowest free pages are the next to be handed out. Until
/// v2.2.0 a page given back was kept only while the count was under the
/// limit; the pages kept were whichever came back first, and once those
/// sat higher than the hand-outs reached, every page given back was
/// decommitted and every hand-out committed fresh pages (a fault per 4 KiB
/// on the storage worker that writes them). Now a page given back is kept
/// and, past the limit, the highest kept pages are decommitted instead.
/// Where blocks are handed out does not change; only which free pages stay
/// committed. `LARP_ARENA_KEEP_LOWEST=0` keeps the v2.2.0 rule.
struct Kept {
    bits: Vec<u64>,
    count: u32,
    limit: u32,
    lowest: bool,
}

impl Kept {
    fn new(pages: u32, limit: u32, lowest: bool) -> Kept {
        Kept { bits: vec![0; (pages as usize).div_ceil(64)], count: 0, limit, lowest }
    }

    fn has(&self, p: u32) -> bool {
        self.bits.get((p / 64) as usize).is_some_and(|w| w & (1 << (p % 64)) != 0)
    }

    /// Every page of `[page, page + pages)` is kept.
    fn all(&self, page: u32, pages: u32) -> bool {
        self.count >= pages && (page..page + pages).all(|p| self.has(p))
    }

    /// The kept pages of `[page, page + pages)` are handed out: no longer
    /// kept. How many there were.
    fn take(&mut self, page: u32, pages: u32) -> u32 {
        if self.count == 0 {
            return 0;
        }
        let mut taken = 0u32;
        for p in page..page + pages {
            if let Some(word) = self.bits.get_mut((p / 64) as usize)
                && *word & (1 << (p % 64)) != 0
            {
                *word &= !(1 << (p % 64));
                taken += 1;
            }
        }
        self.count -= taken;
        taken
    }

    fn mark(&mut self, page: u32, pages: u32) {
        for p in page..page + pages {
            if let Some(word) = self.bits.get_mut((p / 64) as usize)
                && *word & (1 << (p % 64)) == 0
            {
                *word |= 1 << (p % 64);
                self.count += 1;
            }
        }
    }

    /// `[page, page + pages)`, committed, are free again. The runs of pages
    /// to decommit (first page, pages), highest first.
    fn let_go(&mut self, page: u32, pages: u32) -> Vec<(u32, u32)> {
        if self.limit == 0 || pages == 0 {
            return if pages == 0 { Vec::new() } else { vec![(page, pages)] };
        }
        if !self.lowest {
            if self.count + pages <= self.limit {
                self.mark(page, pages);
                return Vec::new();
            }
            return vec![(page, pages)];
        }
        self.mark(page, pages);
        self.shrink_to(self.limit)
    }

    /// Decommits the highest kept pages until at most `most` are kept: the
    /// runs (first page, pages), highest first.
    fn shrink_to(&mut self, most: u32) -> Vec<(u32, u32)> {
        let mut runs: Vec<(u32, u32)> = Vec::new();
        let mut w = self.bits.len();
        while self.count > most && w > 0 {
            w -= 1;
            while self.bits[w] != 0 && self.count > most {
                let b = 63 - self.bits[w].leading_zeros();
                self.bits[w] &= !(1u64 << b);
                self.count -= 1;
                let p = w as u32 * 64 + b;
                match runs.last_mut() {
                    Some((first, n)) if *first == p + 1 => {
                        *first = p;
                        *n += 1;
                    }
                    _ => runs.push((p, 1)),
                }
            }
        }
        runs
    }
}

/// Whether the arena keeps its lowest free pages committed ([`Kept`]):
/// `LARP_ARENA_KEEP_LOWEST=0` keeps the v2.2.0 rule (the first that come
/// back, until the limit).
fn keep_lowest() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::enabled_by_default("LARP_ARENA_KEEP_LOWEST"))
}

/// Pages handed out since the start that were kept committed (warm: no
/// fault at their first writes) and that were committed fresh: the session
/// summary's `arena_warm_mb` and `arena_fresh_mb`.
static WARM_PAGES: AtomicU64 = AtomicU64::new(0);
static FRESH_PAGES: AtomicU64 = AtomicU64::new(0);

/// The memory pressure's giver (`crate::pressure`): the arena's kept free
/// pages, decommitted under pressure ([`State::pressure`]).
pub(crate) fn pressure(pressed: bool) -> u64 {
    state().as_mut().map_or(0, |s| s.pressure(pressed))
}

/// [`WARM_PAGES`] and [`FRESH_PAGES`] in bytes.
pub(crate) fn warm_and_fresh() -> (u64, u64) {
    (WARM_PAGES.load(Relaxed) * PAGE as u64, FRESH_PAGES.load(Relaxed) * PAGE as u64)
}

/// The megabytes of returned arena pages kept committed: `LARP_ARENA_KEEP`
/// where it is set, else by the PC's RAM (vodka#1885): 64 MB at 8 GB or
/// less, 128 MB at 16 GB or less, 256 MB above, so a 16 GB PC's
/// commit charge over a long session does not take the pagefile.
fn arena_keep_mb_for(raw: Option<&str>, ram_gib: Option<u64>) -> u64 {
    if let Some(mb) = raw.and_then(|v| v.trim().parse().ok()) {
        return mb;
    }
    match ram_gib {
        Some(gb) if gb <= 8 => 64,
        Some(gb) if gb <= 16 => 128,
        _ => 256,
    }
}

/// Up to this many arena pages given back stay committed instead of being
/// decommitted (`VirtualFree`) and re-committed on the next allocation.
/// By RAM ([`arena_keep_mb_for`]); set `LARP_ARENA_KEEP=0` to disable.
fn keep_pages() -> u32 {
    static PAGES: OnceLock<u32> = OnceLock::new();
    *PAGES.get_or_init(|| {
        let raw = std::env::var("LARP_ARENA_KEEP").ok();
        let mb = arena_keep_mb_for(raw.as_deref(), crate::pipeline::total_ram_gib());
        let pages = (mb.min(1 << 20) << 20) / PAGE as u64;
        if pages > 0 {
            tracing::info!(
                mb,
                "streamed memory: up to {mb} MB of returned arena pages stay committed (set LARP_ARENA_KEEP=0 to disable)"
            );
        }
        pages as u32
    })
}

/// The pages kept while memory is pressed: a quarter of `keep` (64 MB of a
/// 32 GB PC's 256), so the commit given back is most of it, or none
/// (`DAIRI_ARENA_KEEP_UNDER_PRESSURE=0`, the rule until 2.5.1).
///
/// Why: in the 2.5.1 field session the pressure began at 251 s and never
/// ended (free commit stayed under 5 GB). Up to then half the pages handed
/// out were kept ones (6,767 MB warm, 6,667 MB fresh); from then on none
/// were (82,371 MB more fresh in 806 s, 102 MB a second: some 26,000 demand-
/// zero faults a second, each zeroing 4 KiB on the thread that wrote it).
/// The lowest pages kept are the next handed out ([`Kept`]), so a few
/// cover much of the churn.
fn pressed_keep(keep: u32, on: bool) -> u32 {
    if on { keep / 4 } else { 0 }
}

/// [`pressed_keep`]'s switch: on unless `DAIRI_ARENA_KEEP_UNDER_PRESSURE=0`.
fn keep_under_pressure() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::enabled_by_default("DAIRI_ARENA_KEEP_UNDER_PRESSURE"))
}

/// Settles resting blocks in place, keeping the vector's allocation for later waits.
fn settle_resting(
    resting: &mut Vec<(u32, usize, u32)>,
    mut written: impl FnMut(u32, usize) -> bool,
    mut release: impl FnMut(u32, usize, u32),
) {
    let mut i = 0;
    while i < resting.len() {
        let (page, order, committed) = resting[i];
        if written(page, order) {
            i += 1;
        } else {
            resting.swap_remove(i);
            release(page, order, committed);
        }
    }
}

static STATE: Mutex<Option<State>> = Mutex::new(None);

fn state() -> std::sync::MutexGuard<'static, Option<State>> {
    STATE.lock().unwrap_or_else(|e| e.into_inner())
}

impl State {
    fn new(base: usize, pages: u32) -> State {
        State {
            base,
            pages,
            buddy: Buddy::new(pages),
            blocks: BTreeMap::new(),
            small: BTreeMap::new(),
            runs: std::array::from_fn(|_| std::array::from_fn(|_| BTreeSet::new())),
            resting: Vec::new(),
            counted: 0,
            kept: Kept::new(pages, keep_pages(), keep_lowest()),
            warm: 0,
            fresh: 0,
        }
    }

    /// `[page, page + pages)`, committed, are free again: kept, or
    /// decommitted, by [`Kept`].
    fn let_go_at(base: usize, kept: &mut Kept, page: u32, pages: u32) {
        for (first, n) in kept.let_go(page, pages) {
            Self::decommit_at(base, first, n);
        }
    }

    /// Under memory pressure (`crate::pressure`) no free page stays
    /// committed: those kept are decommitted, and none is kept until it
    /// ends. The bytes decommitted.
    fn pressure(&mut self, pressed: bool) -> u64 {
        self.kept.limit = if pressed { pressed_keep(keep_pages(), keep_under_pressure()) } else { keep_pages() };
        let mut pages = 0u64;
        for (first, n) in self.kept.shrink_to(self.kept.limit) {
            Self::decommit_at(self.base, first, n);
            pages += u64::from(n);
        }
        pages * PAGE as u64
    }

    fn address(&self, page: u32) -> usize {
        self.base + page as usize * PAGE
    }

    /// The arena page of `address`, if it lies in the arena.
    fn page_of(&self, address: usize) -> Option<u32> {
        let off = address.checked_sub(self.base)?;
        let page = (off / PAGE) as u32;
        (page < self.pages).then_some(page)
    }

    /// Whether a storage read still writes the block of 2^`order` pages at
    /// `page`. Each ask walks the storage requests under the scheduler's
    /// lock, with this allocator's held: counted, with its time.
    fn written(&self, page: u32, order: usize) -> bool {
        Self::written_at(self.base, page, order)
    }

    fn written_at(base: usize, page: u32, order: usize) -> bool {
        let Some(f) = IN_FLIGHT.get() else { return false };
        let started = std::time::Instant::now();
        let written = f(base + page as usize * PAGE, PAGE << order);
        add(IN_FLIGHT_ASKS, 1);
        add(IN_FLIGHT_NS, started.elapsed().as_nanos() as u64);
        written
    }

    /// A block nothing holds any more, its first `committed` pages
    /// committed, goes back to the free ones and its pages to the system,
    /// unless a storage read still writes it: then it rests as it is.
    fn give(&mut self, page: u32, order: usize, committed: u32) {
        if self.written(page, order) {
            self.resting.push((page, order, committed));
            add(RESTED, 1);
        } else {
            Self::let_go_at(self.base, &mut self.kept, page, committed);
            self.buddy.give(page, order);
        }
    }

    /// The resting blocks whose reads are done go back to the free ones.
    fn settle(&mut self) {
        let base = self.base;
        let (resting, buddy, kept) = (&mut self.resting, &mut self.buddy, &mut self.kept);
        settle_resting(
            resting,
            |page, order| Self::written_at(base, page, order),
            |page, order, committed| {
                Self::let_go_at(base, kept, page, committed);
                buddy.give(page, order);
            },
        );
    }

    /// Commits `pages` pages from `page`, which a hand-out takes from the
    /// free ones (none of them committed); false if the host refused.
    fn commit(&mut self, page: u32, pages: u32) -> bool {
        if self.kept.all(page, pages) {
            self.kept.take(page, pages);
            self.warm += u64::from(pages);
            WARM_PAGES.fetch_add(u64::from(pages), Relaxed);
            return true;
        }
        use windows_sys::Win32::System::Memory::{MEM_COMMIT, PAGE_READWRITE, VirtualAlloc};
        let _zone = larp_tracy::zone_fine!("streamed: arena pages committed");
        let started = std::time::Instant::now();
        let (at, len) = (self.address(page), pages as usize * PAGE);
        // SAFETY: inside the arena's reservation, which is ours.
        let done = unsafe { VirtualAlloc(at as *const _, len, MEM_COMMIT, PAGE_READWRITE) };
        add(SYSTEM_NS, started.elapsed().as_nanos() as u64);
        if done.is_null() {
            tracing::error!(
                at = format_args!("{at:#x}"),
                len = format_args!("{len:#x}"),
                error = std::io::Error::last_os_error().to_string(),
                "streamed memory: the host refused to commit pages of the arena; the hand-out is refused"
            );
            return false;
        }
        add(COMMITS, 1);
        let kept_taken = self.kept.take(page, pages);
        self.warm += u64::from(kept_taken);
        self.fresh += u64::from(pages - kept_taken);
        WARM_PAGES.fetch_add(u64::from(kept_taken), Relaxed);
        FRESH_PAGES.fetch_add(u64::from(pages - kept_taken), Relaxed);
        COMMITTED.fetch_add(len as u64 - u64::from(kept_taken) * PAGE as u64, Relaxed);
        true
    }

    fn decommit_at(base: usize, page: u32, pages: u32) {
        use windows_sys::Win32::System::Memory::{MEM_DECOMMIT, VirtualFree};
        let _zone = larp_tracy::zone_fine!("streamed: arena pages decommitted");
        let started = std::time::Instant::now();
        let (at, len) = (base + page as usize * PAGE, pages as usize * PAGE);
        // SAFETY: pages of the arena's reservation that nothing is handed
        // out in and no storage read writes (`give`, `settle`).
        let done = unsafe { VirtualFree(at as *mut _, len, MEM_DECOMMIT) } != 0;
        add(SYSTEM_NS, started.elapsed().as_nanos() as u64);
        if !done {
            tracing::error!(
                at = format_args!("{at:#x}"),
                len = format_args!("{len:#x}"),
                error = std::io::Error::last_os_error().to_string(),
                "streamed memory: the host refused to decommit pages of the arena; they stay committed"
            );
            return;
        }
        add(DECOMMITS, 1);
        COMMITTED.fetch_sub(len as u64, Relaxed);
    }

    /// A block that holds `bytes`, handed out as `kind`: it counts `bytes`
    /// (a multiple of 64 KiB).
    fn block(&mut self, bytes: u64, kind: Kind) -> Option<usize> {
        let order = order_for(bytes);
        self.settle();
        let Some(page) = self.buddy.take(order) else {
            add(REFUSED_ROOM, 1);
            refused_any();
            return None;
        };
        let committed = (round64k(bytes) / PAGE as u64) as u32;
        if !self.commit(page, committed) {
            self.buddy.give(page, order);
            add(REFUSED_ROOM, 1);
            refused_any();
            return None;
        }
        self.blocks.insert(page, Block { order: order as u8, kind, committed });
        self.counted += round64k(bytes);
        Some(self.address(page))
    }

    /// Gives back the block at `address` that was handed out as `kind` for
    /// `bytes`: its bytes counted, or None (said) if no such block is live.
    fn unblock(&mut self, address: usize, bytes: u64, kind: Kind, what: &str) -> Option<Block> {
        let page = self.page_of(address).filter(|&p| self.address(p) == address);
        let Some((page, b)) = page.and_then(|p| Some((p, *self.blocks.get(&p)?))) else {
            breach(format_args!("{what}: {address:#x}+{bytes:#x} is no block handed out; nothing is given back"));
            return None;
        };
        if b.kind != kind || (PAGE << b.order) < round64k(bytes) as usize {
            breach(format_args!(
                "{what}: {address:#x}+{bytes:#x} does not match the block handed out there ({:?}, {:#x} bytes); \
                 nothing is given back",
                b.kind,
                PAGE << b.order
            ));
            return None;
        }
        self.blocks.remove(&page);
        self.give(page, b.order as usize, b.committed);
        self.counted = self.counted.saturating_sub(round64k(bytes));
        // The buffers whose memory lies in it have their pieces released, and the
        // ray-tracing structures named in it end.
        crate::pieces::released(address, PAGE << b.order);
        crate::rt::released(address, PAGE << b.order);
        Some(b)
    }

    fn index(&mut self, page: u32, s: Small, on: bool) {
        let run = if s.used == u16::MAX { 0 } else { longest_free(s.used).1 } as usize;
        if run == 0 {
            return;
        }
        let set = &mut self.runs[usize::from(s.gpu)][run];
        if on {
            set.insert(page);
        } else {
            set.remove(&page);
        }
    }

    fn set_small(&mut self, page: u32, s: Small) {
        if let Some(old) = self.small.insert(page, s) {
            self.index(page, old, false);
        }
        self.index(page, s, true);
    }

    /// `n` slots (1 to 16) in a small page of the class, from an existing
    /// page if one has them; a new page adds 64 KiB to the title's count,
    /// if that fits within the budget.
    fn slots(&mut self, t: &Locked, n: u32, gpu: bool) -> Option<usize> {
        if n <= 15 {
            let found = (n as usize..=16)
                .filter_map(|run| self.runs[usize::from(gpu)][run].first().copied())
                .min();
            if let Some(page) = found {
                let mut s = self.small[&page];
                let slot = first_fit(s.used, n).expect("a page indexed by its longest free run has it");
                s.used |= (((1u32 << n) - 1) as u16) << slot;
                self.set_small(page, s);
                return Some(self.address(page) + slot as usize * SLOT);
            }
        }
        if !t.allows(PAGE as u64) {
            return None;
        }
        self.settle();
        let Some(page) = self.buddy.take(0) else {
            add(REFUSED_ROOM, 1);
            refused_any();
            return None;
        };
        if !self.commit(page, 1) {
            self.buddy.give(page, 0);
            add(REFUSED_ROOM, 1);
            refused_any();
            return None;
        }
        t.set_used(t.used() + PAGE as u64);
        self.counted += PAGE as u64;
        self.set_small(page, Small { gpu, used: ((1u32 << n) - 1) as u16 });
        add(SMALL_PAGES, 1);
        Some(self.address(page))
    }

    /// Gives back `n` slots from `address` (the title's
    /// `xmem_pager_free_small`): a page handed out as a one-page block
    /// becomes a small page first, all of its slots handed out; a small page
    /// emptied goes back, and takes 64 KiB from the title's count. Returns the
    /// resulting contiguous free slot run on the touched small-page class.
    fn unslot(&mut self, t: &Locked, address: usize, n: u32, what: &str) -> FreedSlots {
        let Some(page) = self.page_of(address) else {
            breach(format_args!("{what}: {address:#x} is outside the arena; nothing is given back"));
            return FreedSlots::default();
        };
        let slot = ((address - self.address(page)) / SLOT) as u32;
        if n == 0 || slot + n > 16 || address % SLOT != 0 {
            breach(format_args!(
                "{what}: {n} slots from {address:#x} do not lie in one small page; nothing is given back"
            ));
            return FreedSlots::default();
        }
        if !self.small.contains_key(&page) {
            match self.blocks.get(&page) {
                Some(b) if b.order == 0 => {
                    let gpu = b.kind == Kind::Gpu;
                    self.blocks.remove(&page);
                    // Its 64 KiB stay counted, as the small page's.
                    self.set_small(page, Small { gpu, used: u16::MAX });
                    add(MADE_SMALL, 1);
                }
                _ => {
                    breach(format_args!(
                        "{what}: {n} slots from {address:#x}, a page that is no small page; nothing is given back"
                    ));
                    return FreedSlots::default();
                }
            }
        }
        let mut s = self.small[&page];
        let mask = (((1u32 << n) - 1) as u16) << slot;
        if s.used & mask != mask {
            breach(format_args!(
                "{what}: {n} slots from {address:#x}, of which some were not handed out (page {:#06x}); nothing is \
                 given back",
                s.used
            ));
            return FreedSlots::default();
        }
        s.used &= !mask;
        // The buffers whose memory lies in the slots have their pieces
        // released, and the ray-tracing structures named in them end.
        crate::pieces::released(address, (n as usize) << 12);
        crate::rt::released(address, (n as usize) << 12);
        if s.used != 0 {
            self.set_small(page, s);
            return FreedSlots::single(s.gpu, longest_free(s.used).1);
        }
        self.index(page, self.small[&page], false);
        self.small.remove(&page);
        self.give(page, 0, 1);
        t.set_used(t.used().wrapping_sub(PAGE as u64));
        self.counted = self.counted.saturating_sub(PAGE as u64);
        add(SMALL_EMPTIED, 1);
        // The title's pager unmaps it for both processors.
        let at = self.address(page);
        crate::texevents::unmapped(at, PAGE);
        FreedSlots::single(s.gpu, MAX_REUSABLE_SLOTS as u32)
    }
}

/// A chunk of a resource map, 24 bytes from +16: `{source, destination,
/// size}`; the virtual chunks first.
///
/// # Safety
/// `map` is a live resource map with at least `i + 1` chunks.
unsafe fn chunk(map: *mut u8, i: usize) -> *mut u64 {
    // SAFETY: by the contract.
    unsafe { map.add(16 + 24 * i).cast::<u64>() }
}

/// Maximum contiguous slot run that can fit inside an already-charged small
/// page. A 16-slot request (`61441` bytes) always needs a fresh 64 KiB page
/// and therefore waits on [`BUDGET_FREE`] rather than slot releases.
const MAX_REUSABLE_SLOTS: usize = 15;
const REFUSAL_KINDS: usize = 1 + 2 * MAX_REUSABLE_SLOTS;

/// Largest contiguous free slot run left in a small page touched by
/// [`free_map`], split by CPU (`gpu = false`) and GPU (`gpu = true`) class.
#[derive(Clone, Copy, Default)]
struct FreedSlots {
    cpu_run: u32,
    gpu_run: u32,
}

impl FreedSlots {
    fn single(gpu: bool, run: u32) -> Self {
        if gpu {
            Self { cpu_run: 0, gpu_run: run }
        } else {
            Self { cpu_run: run, gpu_run: 0 }
        }
    }

    fn merge(&mut self, other: Self) {
        self.cpu_run = self.cpu_run.max(other.cpu_run);
        self.gpu_run = self.gpu_run.max(other.gpu_run);
    }
}

/// Generations moved on by [`free_map`] after releasing the title's pager
/// lock (`larpcity/larp#3746`): a refused kind's streak starts again once
/// memory of its kind is freed, and a refused call's yields end early.
struct FreeSignal<const N: usize> {
    generations: [AtomicU64; N],
}

impl<const N: usize> FreeSignal<N> {
    const fn new() -> Self {
        Self { generations: [const { AtomicU64::new(0) }; N] }
    }

    fn epoch(&self, idx: usize) -> u64 {
        self.generations[idx].load(Ordering::Acquire)
    }

    fn notify_up_to(&self, count: usize) {
        for g in &self.generations[..count.min(N)] {
            g.fetch_add(1, Ordering::Release);
        }
    }
}

static BUDGET_FREE: FreeSignal<1> = FreeSignal::new();
static CPU_SLOT_FREE: FreeSignal<MAX_REUSABLE_SLOTS> = FreeSignal::new();
static GPU_SLOT_FREE: FreeSignal<MAX_REUSABLE_SLOTS> = FreeSignal::new();

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RefusalKind {
    Budget,
    CpuSlots(u32),
    GpuSlots(u32),
}

impl RefusalKind {
    fn for_failed_chunk(size: u64, gpu: bool) -> Self {
        if size >= BIG {
            return Self::Budget;
        }
        let slots = slots_for(size);
        if slots > MAX_REUSABLE_SLOTS as u32 {
            return Self::Budget;
        }
        if gpu { Self::GpuSlots(slots) } else { Self::CpuSlots(slots) }
    }

    fn slot_index(n: u32) -> usize {
        (n as usize).saturating_sub(1).min(MAX_REUSABLE_SLOTS - 1)
    }

    fn spin_index(self) -> usize {
        match self {
            Self::Budget => 0,
            Self::CpuSlots(n) => 1 + Self::slot_index(n),
            Self::GpuSlots(n) => 1 + MAX_REUSABLE_SLOTS + Self::slot_index(n),
        }
    }

    fn epoch(self) -> u64 {
        match self {
            Self::Budget => BUDGET_FREE.epoch(0),
            Self::CpuSlots(n) => CPU_SLOT_FREE.epoch(Self::slot_index(n)),
            Self::GpuSlots(n) => GPU_SLOT_FREE.epoch(Self::slot_index(n)),
        }
    }
}

const REFUSAL_SPIN_THRESHOLD: u32 = 16;
/// Past a streak, the most `yield_now`s one refused call gives
/// ([`backoff_refusal`]).
const REFUSAL_YIELDS: u32 = 8;
/// Refusals in a row, with no memory of the kind freed, past which each
/// further refusal also sleeps [`REFUSAL_SLEEP`] once: a streaming loop
/// stuck on a pool that never frees must not keep a core busy yielding,
/// which starved the title's traffic and AI threads (vehicles stopping
/// mid-road). Short streaks, where memory comes back within a few
/// retries, never sleep.
const REFUSAL_SLEEP_STREAK: u32 = 64;
const REFUSAL_SLEEP: std::time::Duration = std::time::Duration::from_millis(1);

fn notify_freed(freed_budget: bool, freed_slots: FreedSlots) {
    if freed_budget {
        BUDGET_FREE.notify_up_to(1);
        CPU_SLOT_FREE.notify_up_to(MAX_REUSABLE_SLOTS);
        GPU_SLOT_FREE.notify_up_to(MAX_REUSABLE_SLOTS);
    } else {
        CPU_SLOT_FREE.notify_up_to(freed_slots.cpu_run as usize);
        GPU_SLOT_FREE.notify_up_to(freed_slots.gpu_run as usize);
    }
}

#[derive(Clone, Copy, Default)]
struct RefusalSpin {
    epoch: u64,
    streak: u32,
}

thread_local! {
    static REFUSAL_SPIN: std::cell::RefCell<[RefusalSpin; REFUSAL_KINDS]> = const {
        std::cell::RefCell::new([RefusalSpin { epoch: 0, streak: 0 }; REFUSAL_KINDS])
    };
    static REFUSAL_SPIN_ACTIVE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

fn reset_refusal_spin() {
    if REFUSAL_SPIN_ACTIVE.replace(false) {
        REFUSAL_SPIN.with(|cell| {
            for spin in cell.borrow_mut().iter_mut() {
                spin.streak = 0;
            }
        });
    }
}

/// Whether this thread's refusals of `kind` are past a streak (more than
/// [`REFUSAL_SPIN_THRESHOLD`] since memory of its kind was last freed).
fn refusal_streak(kind: RefusalKind, epoch: u64) -> u32 {
    let idx = kind.spin_index();
    let streak = REFUSAL_SPIN.with(|cell| {
        let mut spins = cell.borrow_mut();
        let spin = &mut spins[idx];
        if spin.streak == 0 || spin.epoch != epoch {
            spin.epoch = epoch;
            spin.streak = 1;
        } else {
            spin.streak = spin.streak.saturating_add(1);
        }
        spin.streak
    });
    REFUSAL_SPIN_ACTIVE.set(true);
    streak
}

/// Throttles tight title streaming spin-loops that hammer [`alloc_map`] after
/// the pool budget or arena room is exhausted. Must be called AFTER dropping
/// [`Locked`] and [`state()`]. Past a streak the title's thread yields its
/// time slice at most [`REFUSAL_YIELDS`] times, ending early once memory of
/// the kind is freed; it never parks on a condition variable's timeout.
/// Parking the title's streaming thread a millisecond per retry from the
/// start of a streak froze the title for seconds at high driving speed
/// (`larpcity/larp#6659`). Only a streak past [`REFUSAL_SLEEP_STREAK`]
/// with nothing freed sleeps [`REFUSAL_SLEEP`] once per refusal, so a
/// stuck loop cannot pin a core. Returns the yields given.
fn backoff_refusal(kind: RefusalKind) -> u32 {
    backoff_refusal_with(kind, std::thread::sleep)
}

/// [`backoff_refusal`], sleeping with `sleep`.
fn backoff_refusal_with(kind: RefusalKind, sleep: impl FnOnce(std::time::Duration)) -> u32 {
    let epoch = kind.epoch();
    let streak = refusal_streak(kind, epoch);
    if streak <= REFUSAL_SPIN_THRESHOLD {
        return 0;
    }
    for given in 0..REFUSAL_YIELDS {
        if kind.epoch() != epoch {
            return given;
        }
        std::thread::yield_now();
    }
    if streak > REFUSAL_SLEEP_STREAK && kind.epoch() == epoch {
        sleep(REFUSAL_SLEEP);
    }
    REFUSAL_YIELDS
}

/// In place of `xmem_pager_alloc_resource_map(cmds, map)`: every chunk of
/// the map gets its memory (the destination of each written in the map,
/// the map's base the first chunk's), or none does. True if they did.
///
/// # Safety
/// `map` is the title's resource map (`virtual_count` at +0,
/// `physical_count` at +1, the base at +8, the chunks from +16), alive and
/// the caller's for the call.
pub unsafe fn alloc_map(map: *mut u8) -> bool {
    let t = Locked::take();
    let mut g = state();
    let Some(st) = g.as_mut() else {
        breach(format_args!("a resource map's hand-out before the arena was opened; it is refused"));
        return false;
    };
    // SAFETY: the caller's map, with the title's lock held.
    let result = unsafe { alloc_map_locked_inner(&t, st, map) };
    drop(g);
    drop(t);
    match result {
        Ok(()) => {
            reset_refusal_spin();
            true
        }
        Err(kind) => {
            let _ = backoff_refusal(kind);
            false
        }
    }
}

/// Allocates a resource map while the title's lock and allocator state are held.
///
/// # Safety
/// As [`alloc_map`].
#[cfg(test)]
unsafe fn alloc_map_locked(t: &Locked, st: &mut State, map: *mut u8) -> bool {
    // SAFETY: as [`alloc_map`].
    unsafe { alloc_map_locked_inner(t, st, map) }.is_ok()
}

/// Allocates a resource map while the title's lock and allocator state are held,
/// returning the refusal kind on failure so [`alloc_map`] can back off after
/// releasing all locks.
///
/// # Safety
/// As [`alloc_map`].
unsafe fn alloc_map_locked_inner(t: &Locked, st: &mut State, map: *mut u8) -> Result<(), RefusalKind> {
    // SAFETY: the map's header and chunks, by the contract.
    let (virtuals, physicals) = unsafe { (usize::from(map.read()), usize::from(map.add(1).read())) };
    let count = virtuals + physicals;
    // SAFETY: as above.
    let size = |i: usize| unsafe { chunk(map, i).add(2).read_unaligned() };
    let mut blocks = 0u64;
    for i in 0..count {
        let s = size(i);
        if s >= BIG {
            let Some(total) = s
                .checked_add(0xFFFF)
                .and_then(|rounded| blocks.checked_add(rounded & !0xFFFF))
            else {
                t.starve();
                add(REFUSED_BUDGET, 1);
                refused_for_budget();
                return Err(RefusalKind::Budget);
            };
            blocks = total;
        }
    }
    if !t.allows(blocks) {
        return Err(RefusalKind::Budget);
    }
    t.set_used(t.used() + blocks);
    let mut done = 0;
    for i in 0..count {
        let s = size(i);
        let gpu = i >= virtuals;
        let at = if s < BIG {
            st.slots(t, slots_for(s), gpu)
        } else {
            st.block(round64k(s), if gpu { Kind::Gpu } else { Kind::Cpu })
        };
        let Some(at) = at else { break };
        // SAFETY: the current chunk belongs to the caller's live map.
        unsafe { chunk(map, i).add(1).write_unaligned(at as u64) };
        done += 1;
    }
    if done < count {
        let refusal_kind = RefusalKind::for_failed_chunk(size(done), done >= virtuals);
        for i in (0..done).rev() {
            let s = size(i);
            // SAFETY: as above.
            let at = unsafe { chunk(map, i).add(1).read_unaligned() } as usize;
            if s < BIG {
                let _ = st.unslot(t, at, slots_for(s), "a refused map's hand-out back");
            } else {
                let kind = if i >= virtuals { Kind::Gpu } else { Kind::Cpu };
                let _ = st.unblock(at, round64k(s), kind, "a refused map's hand-out back");
            }
        }
        t.set_used(t.used() - blocks);
        add(REFUSED_MAPS, 1);
        return Err(refusal_kind);
    }
    for i in 0..count {
        let s = size(i);
        let gpu = i >= virtuals;
        if s >= BIG {
            add(if gpu { BLOCKS_GPU } else { BLOCKS_CPU }, 1);
        } else {
            add(if gpu { SLOTS_GPU } else { SLOTS_CPU }, 1);
        }
    }
    t.peak();
    // SAFETY: as above; the title's map takes its first chunk's address as
    // its base (whatever +24 holds when the map is empty).
    unsafe { map.add(8).cast::<u64>().write_unaligned(map.add(24).cast::<u64>().read_unaligned()) };
    Ok(())
}

/// The slots of a small chunk of `size` bytes; a chunk of no bytes takes
/// one, so that its address is its own.
fn slots_for(size: u64) -> u32 {
    (size.wrapping_add(4095) >> 12).clamp(1, 16) as u32
}

/// In place of `xmem_pager_free_resource_map(cmds, map)`: the map's chunks
/// go back, but with a page count at +2 (`small_pages`) the last virtual
/// chunk keeps its first `small_pages` slots (as a small page), and the
/// title's loop then walks one chunk fewer from the first.
///
/// # Safety
/// As [`alloc_map`].
pub unsafe fn free_map(map: *mut u8) {
    let t = Locked::take();
    // SAFETY: the map's header, by the contract.
    let (mut virtuals, physicals, kept) =
        unsafe { (usize::from(map.read()), usize::from(map.add(1).read()), map.add(2).cast::<u16>().read_unaligned()) };
    // SAFETY: the map's chunks.
    let field = |i: usize, f: usize| unsafe { chunk(map, i).add(f).read_unaligned() };
    let mut g = state();
    let Some(st) = g.as_mut() else {
        breach(format_args!("a resource map's release before the arena was opened; nothing is given back"));
        return;
    };
    let used_before = t.used();
    let mut freed_slots = FreedSlots::default();
    // The first physical chunk, as the header says.
    let first_physical = virtuals;
    if kept != 0 && virtuals != 0 {
        let i = virtuals - 1;
        let (at, size) = (field(i, 1) as usize, field(i, 2));
        freed_slots.merge(trim(st, &t, at, size, kept));
        virtuals -= 1;
    } else if kept != 0 {
        breach(format_args!("a map with a page count and no virtual chunk; the count is not read"));
    }
    if kept != 0 && physicals != 0 {
        breach(format_args!(
            "a map with a page count and {physicals} physical chunks: the title's release walks its chunks from the \
             first to one before the last, as here"
        ));
    }
    for i in 0..virtuals + physicals {
        let (at, size) = (field(i, 1) as usize, field(i, 2));
        let gpu = i >= first_physical;
        if size < BIG {
            freed_slots.merge(st.unslot(&t, at, slots_for(size), "a map's small chunk"));
            add(if gpu { FREED_SLOTS_GPU } else { FREED_SLOTS_CPU }, 1);
            continue;
        }
        let bytes = round64k(size);
        if st.unblock(at, bytes, if gpu { Kind::Gpu } else { Kind::Cpu }, "a map's chunk").is_none() {
            continue;
        }
        t.set_used(t.used().wrapping_sub(bytes));
        add(if gpu { FREED_GPU } else { FREED_CPU }, 1);
        if gpu {
            crate::texevents::unmapped(at, bytes as usize);
        }
    }
    let freed_budget = t.used() < used_before;
    drop(g);
    drop(t);
    notify_freed(freed_budget, freed_slots);
}

/// The trim of the chunk at `at`, `size` bytes, to its first `kept` slots
/// (the title's release of a map with a page count): the 64 KiB pages past
/// the kept slots' go back (and leave the title's count), and the kept
/// slots' last page becomes a small page whose slots past them go back.
/// Returns any resulting free slot run on the touched small-page class.
fn trim(st: &mut State, t: &Locked, at: usize, size: u64, kept: u16) -> FreedSlots {
    add(TRIMS, 1);
    let keep = (u64::from(kept) << 12).wrapping_add(0xFFFF) & 0x1FFF_0000;
    let gone = (size.wrapping_add(4095) & !0xFFFF).wrapping_sub(keep);
    if size >= BIG {
        let Some(page) = st.page_of(at).filter(|&p| st.address(p) == at) else {
            breach(format_args!("a trim of {at:#x}+{size:#x}, which is no block; nothing is given back"));
            return FreedSlots::default();
        };
        let Some(b) = st.blocks.get(&page).copied() else {
            breach(format_args!("a trim of {at:#x}+{size:#x}, which is no block; nothing is given back"));
            return FreedSlots::default();
        };
        if b.order != 0 || gone != 0 {
            // The title's trim writer trims chunks of at most 64 KiB, which
            // are one page.
            breach(format_args!(
                "a trim of {at:#x}+{size:#x} to {kept} slots, a block of {} pages: not a shape the title makes; the \
                 chunk is kept whole",
                1u32 << b.order
            ));
            return FreedSlots::default();
        }
        if kept & 0xF != 0 {
            return st.unslot(t, at + (usize::from(kept) << 12), 16 - u32::from(kept & 0xF), "a trim");
        }
        return FreedSlots::default();
    }
    // A chunk of slots: the slots past the kept ones go back. Under 61441
    // bytes the title's own arithmetic would also give back a range of
    // pages that is not there (its 64 KiB rounding of the size is 0 and of
    // the kept slots is not).
    if gone != 0 {
        breach(format_args!(
            "a trim of the small chunk {at:#x}+{size:#x} to {kept} slots, which the title's release would mishandle; \
             its slots past those go back"
        ));
    }
    let n = slots_for(size);
    if u32::from(kept) < n {
        return st.unslot(t, at + (usize::from(kept) << 12), n - u32::from(kept), "a trim of a small chunk");
    }
    FreedSlots::default()
}

/// Something the allocator was asked that does not match what it holds:
/// said loudly (the first [`SAID`] of them), counted for the report.
fn breach(what: std::fmt::Arguments) {
    const SAID: u64 = 64;
    let n = BREACHES.fetch_add(1, Relaxed);
    if n < SAID {
        tracing::error!("streamed memory: {what} (an invariant of the allocator broken; {} so far)", n + 1);
    } else if n == SAID {
        tracing::error!("streamed memory: further broken invariants are counted in the report only");
    }
}

// Per-frame counts.
const BLOCKS_CPU: usize = 0;
const BLOCKS_GPU: usize = 1;
const SLOTS_CPU: usize = 2;
const SLOTS_GPU: usize = 3;
const FREED_CPU: usize = 5;
const FREED_GPU: usize = 6;
const FREED_SLOTS_CPU: usize = 7;
const FREED_SLOTS_GPU: usize = 8;
const SMALL_PAGES: usize = 10;
const SMALL_EMPTIED: usize = 11;
const MADE_SMALL: usize = 12;
const TRIMS: usize = 13;
const REFUSED_BUDGET: usize = 14;
const REFUSED_MAPS: usize = 15;
const REFUSED_ROOM: usize = 16;
const RESTED: usize = 21;
const COMMITS: usize = 22;
const DECOMMITS: usize = 23;
/// Nanoseconds in the system's commits and decommits.
const SYSTEM_NS: usize = 24;
/// Asks whether a storage read writes a block ([`State::written`]), and
/// the nanoseconds in them.
const IN_FLIGHT_ASKS: usize = 25;
const IN_FLIGHT_NS: usize = 26;
const COUNTS: usize = 27;

static FRAME: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];
static BREACHES: AtomicU64 = AtomicU64::new(0);
/// Bytes of the arena committed now.
static COMMITTED: AtomicU64 = AtomicU64::new(0);

fn add(i: usize, n: u64) {
    FRAME[i].fetch_add(n, Relaxed);
}
// ---------------------------------------------------------------------------
// The streaming pressure's figures and the elastic budget.
// (LarpCity PR #5691.)
//
// Refusals are counted twice: per reason above, and here as totals since
// the start that never reset, so a reader takes differences (`crate::cardmem`
// `pressure_tick`).

/// A hand-out refused, for any counted reason: never reset, so a reader
/// takes differences.
static REFUSED_TOTAL: AtomicU64 = AtomicU64::new(0);

/// Hand-outs refused for the title's budget since the start (of
/// [`REFUSED_TOTAL`]).
static REFUSED_FOR_BUDGET: AtomicU64 = AtomicU64::new(0);

/// A hand-out refused: counted in the total.
fn refused_any() {
    REFUSED_TOTAL.fetch_add(1, Relaxed);
}

/// A hand-out refused for the title's budget: counted, with [`REFUSED_TOTAL`].
fn refused_for_budget() {
    REFUSED_TOTAL.fetch_add(1, Relaxed);
    REFUSED_FOR_BUDGET.fetch_add(1, Relaxed);
}

/// The title's pool use and budget, in bytes; read without its lock, for
/// the pressure.
fn title_use() -> (u64, u64) {
    let t = title();
    // SAFETY: the title's counters, eight bytes each in its image.
    unsafe { ((t.used as *const u64).read_volatile(), (t.budget as *const u64).read_volatile()) }
}

/// The streamed pool as the streaming pressure reads it: hand-outs refused
/// since the start, and the title's pool use and budget in bytes. `None`
/// before the arena is open (the title's counters are not known yet).
pub(crate) fn pressure_sample() -> Option<(u64, u64, u64)> {
    if ARENA[1].load(Relaxed) == 0 {
        return None;
    }
    let (used, budget) = title_use();
    Some((REFUSED_TOTAL.load(Relaxed), used, budget))
}

// ---------------------------------------------------------------------------
// The elastic budget.
//
// The pool budget the title runs with is its own; a new scene asks for more
// at once, while the old one's memory is still held. At the budget the
// title's pager refuses, and the title retries until its own fit has let the
// old scene go. So while the title is refused for the budget and the card
// has room under its target, the budget rises by [`ELASTIC_STEP`] a frame,
// up to the arena (within which hand-outs come), and once the refusals have
// stopped for [`ELASTIC_CALM`] frames, or the card is past its target, it
// goes back down by a step a frame toward the title's own, never under what
// the pool holds then: a budget lowered under the pool's use had the title
// retry tens of thousands of times a frame and shed slowly
// (`crate::cardmem` module comment), one at its use refuses only what is
// new, as at any budget.
//
// The card's use counts the free space in the texture heaps
// (`crate::texheap`), which the pool's next textures are placed in before
// any heap is made. That room, less the allocator's one spare heap, counts
// as room under the target.

/// The title's own pool budget, and the most the elastic one rises to (the
/// arena's size where it is larger); 0: the arena is not open, nothing moves.
static ELASTIC_BASE: AtomicU64 = AtomicU64::new(0);
static ELASTIC_MOST: AtomicU64 = AtomicU64::new(0);
/// Refusals for the budget at the last step, and frames since one.
static ELASTIC_SEEN: AtomicU64 = AtomicU64::new(0);
static ELASTIC_CALM_FRAMES: AtomicU64 = AtomicU64::new(0);
const ELASTIC_STEP: u64 = 32 << 20;
const ELASTIC_CALM: u64 = 300;

/// Arms the elastic budget when the arena of `arena` bytes opens: the
/// title's own pool budget is the floor, the arena's size the ceiling
/// where it is larger (else nothing moves).
fn elastic_arm(arena: u64) {
    // SAFETY: the title's pool budget, eight bytes in its image; read
    // without its lock, for the elastic budget's bounds.
    let own = unsafe { (title().budget as *const u64).read_volatile() };
    ELASTIC_BASE.store(own, Relaxed);
    ELASTIC_MOST.store(own.max(arena), Relaxed);
}

/// The elastic budget's next value: `budget` now, `base` and `most` its
/// bounds, the pool's use `used`, refusals for the budget this frame,
/// `calm` frames without any, and the card's use against its target, of it
/// `room` free in the texture heaps for the pool's next textures.
#[allow(clippy::too_many_arguments)]
fn elastic_next(
    budget: u64,
    base: u64,
    most: u64,
    used: u64,
    refused: u64,
    calm: u64,
    card: u64,
    room: u64,
    target: u64,
) -> u64 {
    if refused > 0 && card.saturating_sub(room) + ELASTIC_STEP <= target && budget < most {
        return (budget + ELASTIC_STEP).min(most);
    }
    if budget > base && refused == 0 && (calm >= ELASTIC_CALM || card > target) {
        // Never under the pool's use, rounded up to a step.
        let floor = base.max(used.div_ceil(ELASTIC_STEP) * ELASTIC_STEP);
        return budget.saturating_sub(ELASTIC_STEP).max(floor).min(budget);
    }
    budget
}

/// One frame's step of the elastic budget (comment above), with the card's
/// use, the free space in the texture heaps and the target: the new budget
/// if it moved.
pub(crate) fn elastic_tick(card: u64, room: u64, target: u64) -> Option<u64> {
    let base = ELASTIC_BASE.load(Relaxed);
    if base == 0 || ARENA[1].load(Relaxed) == 0 {
        return None;
    }
    let total = REFUSED_FOR_BUDGET.load(Relaxed);
    let refused = total.saturating_sub(ELASTIC_SEEN.swap(total, Relaxed));
    let calm = if refused > 0 {
        ELASTIC_CALM_FRAMES.store(0, Relaxed);
        0
    } else {
        ELASTIC_CALM_FRAMES.fetch_add(1, Relaxed) + 1
    };
    let (used, budget) = title_use();
    let next = elastic_next(budget, base, ELASTIC_MOST.load(Relaxed), used, refused, calm, card, room, target);
    if next == budget {
        return None;
    }
    let l = Locked::take();
    // SAFETY: the title's pool budget, eight bytes in its image, written
    // under its lock as its pager reads it.
    unsafe { (l.0.budget as *mut u64).write_volatile(next) };
    drop(l);
    Some(next)
}

/// The allocator's frame line, in every build, beside the line of changes
/// of title memory's mapping (`crate::host`).
pub(crate) fn line(frames: f64) {
    if ARENA[1].load(Relaxed) == 0 {
        return;
    }
    let c: [f64; COUNTS] = std::array::from_fn(|i| FRAME[i].swap(0, Relaxed) as f64 / frames);
    let (counted, resting) = state().as_ref().map_or((0, 0), |s| (s.counted, s.resting.len()));
    let t = title();
    // SAFETY: the title's counters, eight bytes each in its image; read
    // without its lock, for the log.
    let (used, budget) =
        unsafe { ((t.used as *const u64).read_volatile(), (t.budget as *const u64).read_volatile()) };
    let mb = |b: u64| b as f64 / (1 << 20) as f64;
    let (textures, texture_bytes, texture_pages) =
        crate::texevents::placed_in(ARENA[0].load(Relaxed) as u64, ARENA[1].load(Relaxed) as u64);
    tracing::debug!(
        "streamed memory per frame (the layer's allocator): handed out {:.1} CPU blocks, {:.1} GPU blocks, {:.1} CPU \
         slot runs, {:.1} GPU slot runs ({:.1} new small pages); given back {:.1} CPU blocks, {:.1} GPU blocks, \
         {:.1} CPU slot runs, {:.1} GPU slot runs ({:.1} small pages emptied, {:.2} trims, {:.2} blocks made small \
         pages); refused {:.2} for the budget, {:.2} maps undone, {:.2} for room in the arena; blocks given back \
         under a read {:.2} (resting now {}); now in use {:.1} MB by its count, {:.1} MB by the title's \
         (g_mem_stream_pool_used, budget {:.1} MB), arena committed {:.1} MB ({:.1} commits and {:.1} decommits a \
         frame, {:.3} ms in them); {:.1} asks whether a storage read writes a block, {:.3} ms in them; \
         textures placed in it now {} of \
         {:.1} MB, {:.1} MB of that on pages that hold nothing else; loaded textures' pages given up to the system \
         since the start {:.1} MB; broken invariants since the start {}",
        c[BLOCKS_CPU],
        c[BLOCKS_GPU],
        c[SLOTS_CPU],
        c[SLOTS_GPU],
        c[SMALL_PAGES],
        c[FREED_CPU],
        c[FREED_GPU],
        c[FREED_SLOTS_CPU],
        c[FREED_SLOTS_GPU],
        c[SMALL_EMPTIED],
        c[TRIMS],
        c[MADE_SMALL],
        c[REFUSED_BUDGET],
        c[REFUSED_MAPS],
        c[REFUSED_ROOM],
        c[RESTED],
        resting,
        mb(counted),
        mb(used),
        mb(budget),
        mb(COMMITTED.load(Relaxed)),
        c[COMMITS],
        c[DECOMMITS],
        c[SYSTEM_NS] / 1e6,
        c[IN_FLIGHT_ASKS],
        c[IN_FLIGHT_NS] / 1e6,
        textures,
        mb(texture_bytes),
        mb(texture_pages),
        mb(crate::mips::given_up_bytes()),
        BREACHES.load(Relaxed),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// A streaming workload over the buddy, with [`Kept`] beside it as
    /// [`State`] uses it (commit takes the kept pages of a hand-out; a give
    /// back lets go of its committed pages): the pages handed out that were
    /// committed fresh, of all handed out.
    fn fresh_share(lowest: bool, seed: u64) -> (u64, u64) {
        fresh_share_with(lowest, 2048, seed) // 128 MB kept, a 16 GB PC's
    }

    fn fresh_share_kept(limit: u32, seed: u64) -> (u64, u64) {
        fresh_share_with(true, limit, seed)
    }

    fn fresh_share_with(lowest: bool, limit: u32, seed: u64) -> (u64, u64) {
        let pages = 32 * 1024; // a 2 GiB arena
        let mut buddy = Buddy::new(pages);
        let mut kept = Kept::new(pages, limit, lowest);
        let mut live: std::collections::VecDeque<(u32, usize, u32)> = std::collections::VecDeque::new();
        let mut state = seed;
        let mut next = move || {
            state ^= state >> 12;
            state ^= state << 25;
            state ^= state >> 27;
            state.wrapping_mul(0x2545_F491_4F6C_DD1D)
        };
        let (mut fresh, mut handed) = (0u64, 0u64);
        for step in 0..200_000u32 {
            // About 1.5 GB live, mostly chunks of 64 KiB to 1 MiB; the
            // oldest released first, with some released out of order.
            let r = next();
            let used: u32 = live.iter().map(|&(_, _, c)| c).sum();
            if used > 24 * 1024 || (!live.is_empty() && r % 100 < 48) {
                let at = if r % 8 == 0 { (r as usize >> 8) % live.len() } else { 0 };
                let Some((page, order, committed)) = live.remove(at) else { continue };
                kept.let_go(page, committed);
                buddy.give(page, order);
                continue;
            }
            let committed = 1 + (next() % 16) as u32;
            let order = (committed.next_power_of_two().trailing_zeros()) as usize;
            let Some(page) = buddy.take(order) else { continue };
            let taken = kept.take(page, committed);
            if step > 20_000 {
                handed += u64::from(committed);
                fresh += u64::from(committed - taken);
            }
            live.push_back((page, order, committed));
        }
        (fresh, handed)
    }

    /// A quarter of the keep, lowest pages, still takes a large share of
    /// the hand-outs off fresh commits, where pressure kept none before.
    #[test]
    fn a_quarter_kept_under_pressure_still_spares_fresh_commits() {
        assert_eq!(pressed_keep(4096, true), 1024);
        assert_eq!(pressed_keep(4096, false), 0);
        assert_eq!(pressed_keep(0, true), 0);
        for seed in [3u64, 99, 0xC0FFEE] {
            let (none, handed) = fresh_share_kept(0, seed);
            let (quarter, _) = fresh_share_kept(pressed_keep(2048, true), seed);
            println!(
                "seed {seed}: fresh of handed out, none kept {:.1}%, a quarter kept {:.1}%",
                none as f64 * 100.0 / handed as f64,
                quarter as f64 * 100.0 / handed as f64
            );
            assert_eq!(none, handed, "nothing kept: every page fresh");
            assert!(quarter * 10 <= none * 8, "seed {seed}: {quarter} of {handed}");
        }
    }

    /// Keeping the lowest free pages (v2.3.0) commits far fewer fresh pages
    /// than keeping whichever came back first until the limit (v2.2.0), on
    /// the same hand-outs at the same places.
    #[test]
    fn keeping_the_lowest_free_pages_cuts_the_fresh_commits_by_two_fifths_at_least() {
        for seed in [3u64, 99, 0xC0FFEE] {
            let (old_fresh, handed) = fresh_share(false, seed);
            let (new_fresh, handed_again) = fresh_share(true, seed);
            assert_eq!(handed, handed_again, "the same hand-outs");
            println!(
                "seed {seed}: fresh pages of those handed out: v2.2.0 rule {:.1}%, lowest kept {:.1}%",
                old_fresh as f64 * 100.0 / handed as f64,
                new_fresh as f64 * 100.0 / handed as f64
            );
            assert!(new_fresh * 10 <= old_fresh * 6, "seed {seed}: {new_fresh} of {handed} against {old_fresh}");
        }
    }

    #[test]
    fn kept_pages_stay_under_the_limit_and_leave_the_highest_first() {
        let mut kept = Kept::new(256, 8, true);
        assert!(kept.let_go(100, 4).is_empty());
        assert!(kept.let_go(10, 4).is_empty());
        // Past the limit the highest go, in one run per stretch.
        assert_eq!(kept.let_go(0, 4), vec![(100, 4)]);
        assert_eq!(kept.count, 8);
        assert!(kept.all(0, 4) && kept.all(10, 4) && !kept.has(100));
        // A hand-out over kept pages takes them; a part of one too.
        assert_eq!(kept.take(2, 4), 2);
        assert_eq!(kept.count, 6);
        // The memory pressure's trim: down to 2, highest first.
        assert_eq!(kept.shrink_to(2), vec![(10, 4)]);
        assert!(kept.all(0, 2) && kept.count == 2);
        // No limit: everything is decommitted at once.
        let mut none = Kept::new(64, 0, true);
        assert_eq!(none.let_go(5, 3), vec![(5, 3)]);
        // The v2.2.0 rule: kept while under the limit, else decommitted.
        let mut old = Kept::new(256, 8, false);
        assert!(old.let_go(100, 6).is_empty());
        assert_eq!(old.let_go(0, 4), vec![(0, 4)]);
    }

    #[test]
    fn the_arena_keep_scales_down_on_sixteen_gb_pcs() {
        assert_eq!(arena_keep_mb_for(None, Some(7)), 64);
        assert_eq!(arena_keep_mb_for(None, Some(8)), 64);
        // A "16 GB" PC reports 15 GiB and change.
        assert_eq!(arena_keep_mb_for(None, Some(15)), 128);
        assert_eq!(arena_keep_mb_for(None, Some(16)), 128);
        assert_eq!(arena_keep_mb_for(None, Some(31)), 256);
        assert_eq!(arena_keep_mb_for(None, None), 256, "unknown RAM: as before");
        // LARP_ARENA_KEEP still says it for the run, 0 included.
        assert_eq!(arena_keep_mb_for(Some("0"), Some(15)), 0);
        assert_eq!(arena_keep_mb_for(Some(" 512 "), Some(15)), 512);
        assert_eq!(arena_keep_mb_for(Some("lots"), Some(15)), 128);
    }

    fn with_map_pool(budget: u64, pages: u32, test: impl FnOnce(&Locked, &mut State)) {
        use windows_sys::Win32::System::Memory::{
            MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };

        struct Arena(*mut std::ffi::c_void);
        impl Drop for Arena {
            fn drop(&mut self) {
                // SAFETY: the reservation made below, no longer in use.
                assert_ne!(unsafe { VirtualFree(self.0, 0, MEM_RELEASE) }, 0);
            }
        }
        // SAFETY: reserves a private arena; State commits only its pages.
        let arena = Arena(unsafe {
            VirtualAlloc(std::ptr::null(), pages as usize * PAGE, MEM_RESERVE, PAGE_READWRITE)
        });
        assert!(!arena.0.is_null());
        let (mut used, mut peak, mut starved) = (0u64, 0u64, 0u8);
        extern "system" fn unlock(_: usize) {}
        let title = Title {
            lock: 0,
            lock_fn: 0,
            unlock_fn: unlock as *const () as usize,
            used: (&raw mut used) as usize,
            budget: (&raw const budget) as usize,
            starved: (&raw mut starved) as usize,
            peak: (&raw mut peak) as usize,
            categories: 0,
        };
        // This isolated pool has no concurrent users and needs no title lock.
        let t = Locked(&title);
        let mut st = State::new(arena.0 as usize, pages);
        test(&t, &mut st);
        assert!(t.used() <= t.budget());
        assert_eq!(t.used(), st.counted);
    }

    fn resource_map(virtuals: u8, sizes: &[u64]) -> Vec<u64> {
        let mut map = vec![0; 2 + 3 * sizes.len()];
        map[0] = u64::from(virtuals) | ((sizes.len() as u64 - u64::from(virtuals)) << 8);
        for (i, &size) in sizes.iter().enumerate() {
            map[4 + 3 * i] = size;
        }
        map
    }

    #[test]
    fn the_elastic_budget_rises_for_a_scene_while_the_card_has_room_and_never_drops_under_the_use() {
        // (LarpCity PR #5691: the elastic budget.)
        const MB: u64 = 1 << 20;
        let (base, most) = (2400 * MB, 3968 * MB);
        let target = 4899 * MB;
        // Refused at the budget, the card with room: one step up a frame.
        assert_eq!(elastic_next(base, base, most, base, 500, 0, 2700 * MB, 0, target), base + ELASTIC_STEP);
        // Not past the title's own.
        assert_eq!(elastic_next(most, base, most, most, 500, 0, 2700 * MB, 0, target), most);
        // The card at its target: refused as before, no rise.
        assert_eq!(elastic_next(base, base, most, base, 500, 0, target, 0, target), base);
        // At its target with room in the texture heaps: that room counts.
        assert_eq!(elastic_next(base, base, most, base, 500, 0, target, 200 * MB, target), base + ELASTIC_STEP);
        // Less room than a step: no rise.
        assert_eq!(elastic_next(base, base, most, base, 500, 0, target, ELASTIC_STEP / 2, target), base);
        // Room never lowers it: calm or past the target it goes down as before.
        assert_eq!(elastic_next(3000 * MB, base, most, 1500 * MB, 0, 1, target + MB, 500 * MB, target), 3000 * MB - ELASTIC_STEP);
        // Calm: a step down a frame, toward the lowered budget.
        let raised = 3000 * MB;
        assert_eq!(elastic_next(raised, base, most, 1500 * MB, 0, ELASTIC_CALM, 4000 * MB, 0, target), raised - ELASTIC_STEP);
        // Never under the pool's use (rounded up to a step).
        assert_eq!(elastic_next(raised, base, most, 2990 * MB, 0, ELASTIC_CALM, 4000 * MB, 0, target), raised);
        // The card past its target lowers it without the calm, still not under the use.
        assert_eq!(elastic_next(raised, base, most, 2500 * MB, 0, 1, 5000 * MB, 0, target), raised - ELASTIC_STEP);
        // Not calm yet and the card with room: it stays.
        assert_eq!(elastic_next(raised, base, most, 1500 * MB, 0, 10, 4000 * MB, 0, target), raised);
        // At the lowered budget nothing goes lower.
        assert_eq!(elastic_next(base, base, most, 100 * MB, 0, ELASTIC_CALM, 6000 * MB, 0, target), base);
    }

    #[test]
    fn category_scaling_preserves_the_native_pool_for_required_loads() {
        const MIB: u64 = 1 << 20;
        with_map_pool(3977 * MIB, 2, |t, _| {
            // Captured from the Series S session that stalled at a 2500 MiB
            // total pool and recovered with only that total restored.
            let mut categories = [1029, 96, 100, 80, 100, 16, 8, 16, 1, 0].map(|mb| mb * MIB);
            let title = Title { categories: (&raw mut categories) as usize, ..*t.0 };
            // SAFETY: isolated live counters and category array, no workers.
            let changed = unsafe { scale_categories(&title, 2500 * MIB) }.unwrap();
            assert_eq!(categories, [
                678232064, 63242240, 65863680, 52690944, 65863680,
                10485760, 5242880, 10485760, 655360, 0,
            ]);
            assert_eq!(changed[0], [1029 * MIB, categories[0]]);
            assert_eq!(t.budget(), 3977 * MIB);
            // The recovered session needed about 3799 MiB despite those
            // reduced category targets. Its required loads must still fit.
            assert!(t.allows(3799 * MIB));
        });
    }

    #[test]
    fn category_scaling_leaves_default_and_nonreducing_targets_alone() {
        const MIB: u64 = 1 << 20;
        for (native, target) in [
            (3977 * MIB, 0),
            (3977 * MIB, 3977 * MIB),
            (3977 * MIB, 6000 * MIB),
            (0, 2500 * MIB),
        ] {
            with_map_pool(native, 1, |t, _| {
                let original = [1029, 96, 100, 80, 100, 16, 8, 16, 1, 0].map(|mb| mb * MIB);
                let mut categories = original;
                let title = Title { categories: (&raw mut categories) as usize, ..*t.0 };
                // SAFETY: isolated live counters and category array.
                assert_eq!(unsafe { scale_categories(&title, target) }, None);
                assert_eq!(categories, original);
                assert_eq!(t.budget(), native);
            });
        }
    }

    #[test]
    fn map_reuses_both_small_page_classes_at_the_budget() {
        with_map_pool(2 * PAGE as u64, 4, |t, st| {
            let cpu = st.slots(t, 1, false).unwrap();
            let gpu = st.slots(t, 1, true).unwrap();
            assert_eq!(t.used(), t.budget());
            let mut map = resource_map(1, &[SLOT as u64, SLOT as u64]);
            // SAFETY: a live map with two chunks and an isolated pool.
            assert!(unsafe { alloc_map_locked(t, st, map.as_mut_ptr().cast()) });
            assert_eq!(map[3] as usize, cpu + SLOT);
            assert_eq!(map[6] as usize, gpu + SLOT);
            assert_eq!(t.used(), 2 * PAGE as u64);
        });
    }

    #[test]
    fn map_reserves_blocks_before_charging_small_pages() {
        with_map_pool(2 * PAGE as u64, 4, |t, st| {
            // One block and separate CPU/GPU small pages need three pages.
            let mut map = resource_map(2, &[PAGE as u64, SLOT as u64, SLOT as u64]);
            // SAFETY: a live map with three chunks and an isolated pool.
            assert!(!unsafe { alloc_map_locked(t, st, map.as_mut_ptr().cast()) });
            assert_eq!(t.used(), 0);
            assert!(st.blocks.is_empty());
            assert!(st.small.is_empty());
        });
        with_map_pool(3 * PAGE as u64, 4, |t, st| {
            let mut map = resource_map(2, &[PAGE as u64, SLOT as u64, SLOT as u64]);
            // SAFETY: the same map fits when all three pages can be charged.
            assert!(unsafe { alloc_map_locked(t, st, map.as_mut_ptr().cast()) });
            assert_eq!(t.used(), 3 * PAGE as u64);
            assert_eq!(st.blocks.len(), 1);
            assert_eq!(st.small.len(), 2);
        });
    }

    #[test]
    fn map_signals_pressure_when_separate_small_pages_exhaust_the_budget() {
        with_map_pool(PAGE as u64, 4, |t, st| {
            let mut map = resource_map(1, &[SLOT as u64, SLOT as u64]);
            // SAFETY: a live map with two chunks and an isolated pool.
            assert!(!unsafe { alloc_map_locked(t, st, map.as_mut_ptr().cast()) });
            assert_eq!(t.used(), 0);
            assert!(st.small.is_empty());
            // SAFETY: the fixture's live pressure byte.
            assert_eq!(unsafe { (t.0.starved as *const u8).read() }, 1);
        });
    }

    #[test]
    fn map_does_not_treat_fragmented_slots_as_a_free_page() {
        with_map_pool(PAGE as u64, 4, |t, st| {
            let live = st.slots(t, 15, false).unwrap();
            let mut map = resource_map(1, &[2 * SLOT as u64]);
            // SAFETY: a live map with one chunk and an isolated pool.
            assert!(!unsafe { alloc_map_locked(t, st, map.as_mut_ptr().cast()) });
            assert_eq!(t.used(), PAGE as u64);
            assert_eq!(st.small[&st.page_of(live).unwrap()].used, 0x7fff);
        });
    }

    #[test]
    fn map_rollback_preserves_slots_owned_by_an_earlier_map() {
        with_map_pool(PAGE as u64, 4, |t, st| {
            let live = st.slots(t, 1, false).unwrap();
            let mut map = resource_map(1, &[SLOT as u64, SLOT as u64]);
            // SAFETY: CPU slots fit, but the GPU chunk needs another page.
            assert!(!unsafe { alloc_map_locked(t, st, map.as_mut_ptr().cast()) });
            assert_eq!(t.used(), PAGE as u64);
            assert_eq!(st.small.len(), 1);
            assert_eq!(st.small[&st.page_of(live).unwrap()].used, 1);
        });
    }

    #[test]
    fn map_returns_reserved_block_budget_after_arena_exhaustion() {
        with_map_pool(4 * PAGE as u64, 2, |t, st| {
            let mut map = resource_map(1, &[PAGE as u64; 3]);
            // SAFETY: a live map with three chunks and an isolated pool.
            assert!(!unsafe { alloc_map_locked(t, st, map.as_mut_ptr().cast()) });
            assert_eq!(t.used(), 0);
            assert!(st.blocks.is_empty());
        });
    }

    fn assert_overflowing_map_refused_before_allocation(sizes: &[u64]) {
        with_map_pool(u64::MAX, 4, |t, st| {
            let mut map = resource_map(1, sizes);
            let before = map.clone();
            // SAFETY: a live map and isolated pool; rejected sizes must not
            // reach the arena allocator, even with an unrestricted budget.
            assert!(!unsafe { alloc_map_locked(t, st, map.as_mut_ptr().cast()) });
            assert_eq!(t.used(), 0);
            assert!(st.blocks.is_empty());
            assert!(st.small.is_empty());
            // SAFETY: the fixture's live pressure byte.
            assert_eq!(unsafe { (t.0.starved as *const u8).read() }, 1);
            assert_eq!(map, before, "even an earlier valid chunk must stay untouched");
        });
    }

    #[test]
    fn map_refuses_chunk_rounding_overflow_before_allocating() {
        for size in [u64::MAX, u64::MAX - 4095, u64::MAX - 0xFFFE] {
            assert_overflowing_map_refused_before_allocation(&[PAGE as u64, size]);
        }
    }

    #[test]
    fn map_refuses_block_reservation_sum_overflow_before_allocating() {
        // Each chunk can be rounded individually, but their sum cannot.
        assert_overflowing_map_refused_before_allocation(&[1 << 63, 1 << 63]);
        assert_overflowing_map_refused_before_allocation(&[
            PAGE as u64,
            u64::MAX - 0xFFFF,
        ]);
    }

    #[test]
    fn map_accepts_largest_roundable_size_before_checking_arena_capacity() {
        with_map_pool(u64::MAX, 2, |t, st| {
            let mut map = resource_map(1, &[u64::MAX - 0xFFFF]);
            let before = map.clone();
            // SAFETY: the size can be rounded and reserved without overflow;
            // the isolated two-page arena must refuse it for lack of room.
            assert!(!unsafe { alloc_map_locked(t, st, map.as_mut_ptr().cast()) });
            assert_eq!(t.used(), 0);
            assert!(st.blocks.is_empty());
            // SAFETY: the fixture's live pressure byte. This is an arena
            // capacity refusal, not an invalid budget estimate.
            assert_eq!(unsafe { (t.0.starved as *const u8).read() }, 0);
            assert_eq!(map, before);
        });
    }

    #[test]
    fn auto_category_target_only_lowers_small_cards_without_an_asked_budget() {
        const MIB: u64 = 1 << 20;
        assert_eq!(auto_category_target(2000 * MIB, 8 << 30, 8 << 30), 2000 * MIB);
        assert_eq!(auto_category_target(2000 * MIB, 16 << 30, 16 << 30), 2000 * MIB);
        assert_eq!(auto_category_target(0, 8 << 30, 8 << 30), ((8 << 30) / 3) & !0xFFFF);
        assert_eq!(auto_category_target(0, 6 << 30, 8 << 30), 2 << 30);
        assert_eq!(auto_category_target(0, 8 << 30, 16 << 30), 0);
        assert_eq!(auto_category_target(0, 4 << 30, 16 << 30), 0);
        assert_eq!(auto_category_target(0, 10 << 30, 10 << 30), 0);
        assert_eq!(auto_category_target(0, 16 << 30, 16 << 30), 0);
        assert_eq!(auto_category_target(0, 0, 0), 0);
        assert_eq!(auto_category_target(0, 8 << 30, 0), 0);
    }

    static TEST_SERIAL: Mutex<()> = Mutex::new(());
    static TEST_TITLE_LOCK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    static TEST_USED: AtomicU64 = AtomicU64::new(0);
    static TEST_BUDGET: AtomicU64 = AtomicU64::new(0);
    static TEST_STARVED: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);
    static TEST_PEAK: AtomicU64 = AtomicU64::new(0);
    static TEST_CATEGORIES: [AtomicU64; CATEGORIES] = [const { AtomicU64::new(0) }; CATEGORIES];

    extern "system" fn test_lock(addr: usize) {
        let flag = unsafe { &*(addr as *const std::sync::atomic::AtomicBool) };
        while flag.compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed).is_err() {
            std::hint::spin_loop();
        }
    }

    extern "system" fn test_unlock(addr: usize) {
        let flag = unsafe { &*(addr as *const std::sync::atomic::AtomicBool) };
        flag.store(false, Ordering::Release);
    }

    struct TestArena {
        base: usize,
    }

    impl TestArena {
        fn open(pages: usize, budget: u64) -> Self {
            use windows_sys::Win32::System::Memory::{MEM_RESERVE, PAGE_NOACCESS, VirtualAlloc};
            TEST_TITLE_LOCK.store(false, Ordering::Release);
            TEST_USED.store(0, Relaxed);
            TEST_BUDGET.store(budget, Relaxed);
            TEST_STARVED.store(0, Relaxed);
            TEST_PEAK.store(0, Relaxed);
            install(
                Title {
                    lock: std::ptr::addr_of!(TEST_TITLE_LOCK) as usize,
                    lock_fn: (test_lock as extern "system" fn(usize)) as usize,
                    unlock_fn: (test_unlock as extern "system" fn(usize)) as usize,
                    used: TEST_USED.as_ptr() as usize,
                    budget: TEST_BUDGET.as_ptr() as usize,
                    starved: TEST_STARVED.as_ptr() as usize,
                    peak: TEST_PEAK.as_ptr() as usize,
                    categories: TEST_CATEGORIES[0].as_ptr() as usize,
                },
                |_, _| false,
                None,
            );
            let len = pages * PAGE;
            let ptr = unsafe { VirtualAlloc(std::ptr::null(), len, MEM_RESERVE, PAGE_NOACCESS) };
            assert!(!ptr.is_null(), "VirtualAlloc reserve failed");
            let base = ptr as usize;
            open(base, len);
            Self { base }
        }
    }

    impl Drop for TestArena {
        fn drop(&mut self) {
            use windows_sys::Win32::System::Memory::{MEM_RELEASE, VirtualFree};
            *state() = None;
            ARENA[0].store(0, Relaxed);
            ARENA[1].store(0, Relaxed);
            RESERVED.store(0, Relaxed);
            let ok = unsafe { VirtualFree(self.base as *mut _, 0, MEM_RELEASE) };
            assert_ne!(ok, 0, "VirtualFree release failed");
        }
    }

    fn single_virtual_map(size: u64) -> [u8; 40] {
        let mut map = [0u8; 40];
        map[0] = 1;
        map[1] = 0;
        map[32..40].copy_from_slice(&size.to_le_bytes());
        map
    }

    fn single_physical_map(size: u64) -> [u8; 40] {
        let mut map = [0u8; 40];
        map[0] = 0;
        map[1] = 1;
        map[32..40].copy_from_slice(&size.to_le_bytes());
        map
    }

    fn mixed_small_map(virtual_size: u64, physical_size: u64) -> [u8; 64] {
        let mut map = [0u8; 64];
        map[0] = 1;
        map[1] = 1;
        map[32..40].copy_from_slice(&virtual_size.to_le_bytes());
        map[56..64].copy_from_slice(&physical_size.to_le_bytes());
        map
    }

    fn map_dest(map: &[u8; 40]) -> usize {
        u64::from_le_bytes(map[24..32].try_into().expect("destination slice is 8 bytes")) as usize
    }

    #[test]
    fn refusal_streaks_yield_and_never_park_the_title_thread() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        reset_refusal_spin();
        // Short bursts go straight back.
        for _ in 0..REFUSAL_SPIN_THRESHOLD {
            assert_eq!(backoff_refusal(RefusalKind::Budget), 0);
        }
        // Past the streak: a few yields per refusal, no sleep up to the
        // long-streak mark (refusals 17..=64 parked a millisecond each before).
        let t0 = std::time::Instant::now();
        let mut slept = Vec::new();
        for _ in REFUSAL_SPIN_THRESHOLD..REFUSAL_SLEEP_STREAK {
            assert_eq!(backoff_refusal_with(RefusalKind::Budget, |d| slept.push(d)), REFUSAL_YIELDS);
        }
        let took = t0.elapsed();
        assert!(slept.is_empty(), "a short streak slept: {slept:?}");
        assert!(took < Duration::from_millis(100), "refusals past the streak took {took:?}");
        // `reset_refusal_spin` (a hand-out) restores the burst budget.
        reset_refusal_spin();
        for _ in 0..REFUSAL_SPIN_THRESHOLD {
            assert_eq!(backoff_refusal(RefusalKind::Budget), 0);
        }
        assert_eq!(backoff_refusal(RefusalKind::Budget), REFUSAL_YIELDS);
        // A free of the kind starts its streak again.
        notify_freed(true, FreedSlots::default());
        for _ in 0..REFUSAL_SPIN_THRESHOLD {
            assert_eq!(backoff_refusal(RefusalKind::Budget), 0);
        }
        reset_refusal_spin();
    }

    #[test]
    fn an_extended_refusal_streak_sleeps_a_millisecond_instead_of_pinning_a_core() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        reset_refusal_spin();
        let mut slept = Vec::new();
        for _ in 0..REFUSAL_SLEEP_STREAK {
            backoff_refusal_with(RefusalKind::Budget, |d| slept.push(d));
        }
        assert!(slept.is_empty(), "no sleep within {REFUSAL_SLEEP_STREAK} refusals");
        // Every refusal past it, with nothing freed, sleeps once, 1 ms.
        for _ in 0..10 {
            assert_eq!(backoff_refusal_with(RefusalKind::Budget, |d| slept.push(d)), REFUSAL_YIELDS);
        }
        assert_eq!(slept, vec![REFUSAL_SLEEP; 10]);
        assert_eq!(REFUSAL_SLEEP, Duration::from_millis(1));
        // A free of the kind ends the streak: fast again, no sleep.
        notify_freed(true, FreedSlots::default());
        slept.clear();
        for _ in 0..REFUSAL_SLEEP_STREAK {
            backoff_refusal_with(RefusalKind::Budget, |d| slept.push(d));
        }
        assert!(slept.is_empty());
        // The real sleep is bounded: one refusal past the mark takes about 1 ms.
        let t0 = std::time::Instant::now();
        assert_eq!(backoff_refusal(RefusalKind::Budget), REFUSAL_YIELDS);
        assert!(t0.elapsed() >= Duration::from_millis(1));
        assert!(t0.elapsed() < Duration::from_millis(100));
        reset_refusal_spin();
    }

    #[test]
    fn slot_only_free_keeps_budget_backoff_throttled_until_last_slot_empties_page() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let breaches_before = BREACHES.load(Relaxed);
        let _arena = TestArena::open(4, (2 * PAGE) as u64);

        let mut map_a = single_virtual_map(SLOT as u64);
        let mut map_b = single_virtual_map(SLOT as u64);
        assert!(unsafe { alloc_map(map_a.as_mut_ptr()) });
        assert!(unsafe { alloc_map(map_b.as_mut_ptr()) });
        assert_eq!(map_dest(&map_a) / PAGE, map_dest(&map_b) / PAGE, "both small chunks must share one 64 KiB page");
        assert_eq!(TEST_USED.load(Relaxed), PAGE as u64);

        let mut map_big = single_virtual_map((2 * PAGE) as u64);
        reset_refusal_spin();
        for _ in 0..REFUSAL_SPIN_THRESHOLD {
            assert!(!unsafe { alloc_map(map_big.as_mut_ptr()) });
        }
        assert_eq!(TEST_STARVED.load(Relaxed), 1);

        let budget_epoch_before = BUDGET_FREE.epoch(0);
        let cpu_epoch_before = CPU_SLOT_FREE.epoch(0);
        let gpu_epoch_before = GPU_SLOT_FREE.epoch(0);

        for _ in 0..REFUSAL_SPIN_THRESHOLD {
            backoff_refusal(RefusalKind::CpuSlots(1));
            backoff_refusal(RefusalKind::Budget);
        }

        unsafe { free_map(map_a.as_mut_ptr()) };

        assert_eq!(TEST_USED.load(Relaxed), PAGE as u64, "partially occupied small page stays charged");
        assert_eq!(BUDGET_FREE.epoch(0), budget_epoch_before, "slot-only free must not advance BUDGET_FREE");
        assert_eq!(GPU_SLOT_FREE.epoch(0), gpu_epoch_before, "CPU slot-only free must not advance GPU_SLOT_FREE");
        assert_eq!(CPU_SLOT_FREE.epoch(0), cpu_epoch_before + 1, "CPU slot-only free must advance CPU_SLOT_FREE");

        // The CPU slot streak starts again; the budget's stays throttled.
        assert_eq!(backoff_refusal(RefusalKind::CpuSlots(1)), 0);
        assert_eq!(backoff_refusal(RefusalKind::Budget), REFUSAL_YIELDS);

        unsafe { free_map(map_b.as_mut_ptr()) };
        assert_eq!(TEST_USED.load(Relaxed), 0);
        assert_eq!(BUDGET_FREE.epoch(0), budget_epoch_before + 1);
        // The page emptied: the budget's streak starts again.
        assert_eq!(backoff_refusal(RefusalKind::Budget), 0);

        assert!(unsafe { alloc_map(map_big.as_mut_ptr()) });
        unsafe { free_map(map_big.as_mut_ptr()) };
        assert_eq!(TEST_USED.load(Relaxed), 0);
        assert_eq!(BREACHES.load(Relaxed), breaches_before);
    }

    #[test]
    fn partial_handout_budget_refusal_stays_throttled_across_unrelated_slot_churn() {
        let _serial = TEST_SERIAL.lock().unwrap_or_else(|e| e.into_inner());
        let breaches_before = BREACHES.load(Relaxed);
        let _arena = TestArena::open(6, (3 * PAGE) as u64);

        let mut cpu_pinned = single_virtual_map((15 * SLOT) as u64);
        let mut gpu_pinned_a = single_physical_map((15 * SLOT) as u64);
        let mut gpu_pinned_b = single_physical_map(SLOT as u64);
        assert!(unsafe { alloc_map(cpu_pinned.as_mut_ptr()) });
        assert!(unsafe { alloc_map(gpu_pinned_a.as_mut_ptr()) });
        assert!(unsafe { alloc_map(gpu_pinned_b.as_mut_ptr()) });
        assert_eq!(TEST_USED.load(Relaxed), (2 * PAGE) as u64);

        let mut mixed = mixed_small_map((2 * SLOT) as u64, SLOT as u64);
        reset_refusal_spin();
        for _ in 0..REFUSAL_SPIN_THRESHOLD {
            assert!(!unsafe { alloc_map(mixed.as_mut_ptr()) });
        }
        assert_eq!(TEST_USED.load(Relaxed), (2 * PAGE) as u64);

        let budget_epoch_before = BUDGET_FREE.epoch(0);
        let gpu1_epoch_before = GPU_SLOT_FREE.epoch(0);

        for _ in 0..REFUSAL_SPIN_THRESHOLD {
            backoff_refusal(RefusalKind::GpuSlots(1));
        }
        unsafe { free_map(gpu_pinned_b.as_mut_ptr()) };
        assert_eq!(BUDGET_FREE.epoch(0), budget_epoch_before);
        assert_eq!(GPU_SLOT_FREE.epoch(0), gpu1_epoch_before + 1);
        // The GPU slot streak starts again after the slot's free.
        assert_eq!(backoff_refusal(RefusalKind::GpuSlots(1)), 0);
        assert!(unsafe { alloc_map(mixed.as_mut_ptr()) });
        unsafe {
            free_map(mixed.as_mut_ptr());
            free_map(gpu_pinned_a.as_mut_ptr());
            free_map(cpu_pinned.as_mut_ptr());
        }
        assert_eq!(TEST_USED.load(Relaxed), 0);
        assert_eq!(BREACHES.load(Relaxed), breaches_before);
    }
}
