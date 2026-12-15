//! The card's memory as one budget for the whole layer: what the system
//! allows, what the layer aims to stay under, and what each pool may be
//! asked to give up for it.
//!
//! The system accounts a budget of the card's own memory to the process and
//! does not refuse what goes past it: it moves the excess to the PC's
//! memory, the card then reads it from there, and frames take seconds until
//! the device is removed (two release runs on a card with a budget of
//! 7.1 GB, as a Series S: 11.8 and 13.6 GB in use at the removal). Nothing
//! of the title's sizes itself by the host's card (its budgets are constants
//! by console), so the bound is the layer's to keep. `crate::hostmem` is
//! the account of what each pool holds; this module is what is done with it.
//!
//! **The figures.** The system's budget and use ([`figures`]) are asked once
//! a frame and held: every reader in a frame goes by the same figures, and
//! a copy made on a title thread costs no call into the system. The launch
//! may name a lower budget (`larp run --card-budget`, [`ask`]): for a
//! card other programs share, and for a run on a large card that is to
//! behave as a small one.
//!
//! **The target** is the budget less a margin ([`Figures::target`]): the
//! system's budget moves by hundreds of MB while a title runs, and what no
//! pool names (the runtime's and the driver's own) grows with it. The layer
//! aims to keep the use at or under the target.
//!
//! **The classes.** A pool is of one class ([`Class`]), which says what is
//! done with it when the use nears the target, in this order:
//! - a cache is dropped (the kept mip textures, `crate::mips` `Store::trim`;
//!   free space of the layer's heaps);
//! - what can be placed in the PC's memory instead is placed there
//!   ([`may_place`], asked when a copy is made);
//! - the title's own demand is left to the title, which bounds it by its
//!   stream budget: that budget stepped down while the world ran had the
//!   title retry refused loads tens of thousands of times a frame and shed
//!   slowly, so nothing here moves it; the player can ask for coarser
//!   streamed textures (the texture detail, [`ask_texture_drop`]), and the
//!   streaming pressure ([`Pressure`]) thins far textures first while the
//!   pool refuses or the card is past its target, which the title then
//!   streams by its own level choice;
//! - the rest is required and is never refused.
//!
//! What was given up is counted in every build and said with the account's
//! line ([`line`]).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

use crate::hostmem::Pool;

pub(crate) mod placeline;

/// What may be done with a pool's memory when the use nears the target
/// (module comment), in the order it is done.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
pub(crate) enum Class {
    /// Held to save work, made again from what the title or the layer still
    /// has: dropped first.
    Cache = 0,
    /// On the card for speed, with a variant in the PC's memory.
    Placeable,
    /// What the title streams, bounded by its own stream budget.
    TitleDemand,
    /// What the title's frame cannot do without.
    Required,
}

/// Every class, in [`Class`]'s order, with its name in the line.
pub(crate) const CLASSES: [(Class, &str); 4] = [
    (Class::Cache, "cache"),
    (Class::Placeable, "placeable"),
    (Class::TitleDemand, "the title's streaming"),
    (Class::Required, "required"),
];

/// The class of `pool`'s memory on the card. The streamed textures are two
/// classes in one pool: the kept ones are a cache, counted apart by the
/// caller (`crate::mips::kept_bytes`).
pub(crate) fn class(pool: Pool) -> Class {
    match pool {
        Pool::Streamed | Pool::Geometry => Class::TitleDemand,
        Pool::Copies | Pool::Bind => Class::Placeable,
        Pool::Textures
        | Pool::FedHeap
        | Pool::RayTracing
        | Pool::FrameGen
        | Pool::Sharpen
        | Pool::RayReconstruction
        | Pool::Upload
        | Pool::ReadBack
        | Pool::Diagnostics
        | Pool::AliasPool => Class::Required,
    }
}

/// The budget the launch asked for, in bytes; 0: the system's.
static ASKED: AtomicU64 = AtomicU64::new(0);

/// The launch names a budget of the card's memory (`larp run
/// --card-budget`), in bytes: it takes the place of the system's where it
/// is lower. Call before the title runs.
pub fn ask(budget: Option<u64>) {
    ASKED.store(budget.unwrap_or(0), Relaxed);
    if let Some(b) = budget {
        tracing::info!("card memory: budget {} MB (--card-budget); the lower of it and the system's holds", b >> 20);
    }
}

/// The card's memory as the layer goes by it, in bytes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Figures {
    /// The budget: the system's, or the launch's where that is lower.
    pub(crate) budget: u64,
    /// The system's own budget.
    pub(crate) system: u64,
    /// The card's own memory in use, by the system's count.
    pub(crate) used: u64,
}

impl Figures {
    /// What the layer aims to stay under: the budget less a thirty-second
    /// of it, at least [`MARGIN_LEAST`].
    /// (LarpCity PR #5691.)
    ///
    /// On an AMD (`0x1002`) or Intel (`0x8086`) card the margin also holds
    /// [`vendor_headroom`]; NVIDIA's (and an unknown vendor's) is as it was.
    pub(crate) fn target(&self) -> u64 {
        self.target_for(vendor())
    }

    /// [`Figures::target`] for a card of PCI vendor `vendor`.
    pub(crate) fn target_for(&self, vendor: u32) -> u64 {
        let margin = (self.budget / 32).max(MARGIN_LEAST) + vendor_headroom(self.budget, vendor);
        self.budget.saturating_sub(margin)
    }

    /// The free space the streamed textures' heaps are held at while the
    /// use is near the target (`crate::mips` `Store::trim`): what the
    /// textures of the next frames take with no heap made. A sixteenth of
    /// the budget, between [`RESERVE_LEAST`] and [`RESERVE_MOST`].
    pub(crate) fn reserve(&self) -> u64 {
        (self.budget / 16).clamp(RESERVE_LEAST, RESERVE_MOST)
    }
}

/// The least margin between the budget and the target. (A sixteenth of the
/// budget, at least 256 MB, held a 6 GB card at 4.7-4.8 GB of a budget of
/// 5226 MB that never moved, with streamed textures thinned for want of
/// room.)
/// (LarpCity PR #5691.)
const MARGIN_LEAST: u64 = 160 << 20;
/// The bounds of [`Figures::reserve`].
/// High-VRAM GPUs (16–32 GB) benefit from up to 1.5 GiB stream headroom to
/// absorb rapid streaming bursts without PCIe spillover.
const RESERVE_LEAST: u64 = 256 << 20;
const RESERVE_MOST: u64 = 1536 << 20;

/// PCI vendor ids of the vendor-scoped budgets below. Nothing here reads or
/// changes a shader or pipeline cache key.
pub(crate) const VENDOR_NVIDIA: u32 = 0x10de;
pub(crate) const VENDOR_AMD: u32 = 0x1002;
pub(crate) const VENDOR_INTEL: u32 = 0x8086;

/// The host adapter's PCI vendor id; 0 until a look found the host.
static VENDOR: AtomicU32 = AtomicU32::new(0);

/// The host adapter's PCI vendor id (0: not known yet).
pub(crate) fn vendor() -> u32 {
    VENDOR.load(Relaxed)
}

/// Extra margin under the budget, by vendor (larp#5612, vodka#1883/#1905):
/// - AMD (`0x1002`) under [`SHARE_UNDER`] (6–8 GB RDNA 2/3/4 cards): 256 MB.
///   The driver's own residency (its paging buffers and shader uploads) is
///   not in the process's count, and an 8 GB RDNA card that is let reach
///   the budget pages and has hung (TDR) where an NVIDIA card stalls.
/// - Intel (`0x8086`, Arc): 256 MB under [`SHARE_UNDER`], 128 MB over it,
///   for the same reason (and Arc's budget is reported before its own).
/// - Every other vendor (NVIDIA `0x10de`, unknown 0): none.
pub(crate) fn vendor_headroom(budget: u64, vendor: u32) -> u64 {
    match vendor {
        VENDOR_AMD if budget < SHARE_UNDER => 256 << 20,
        VENDOR_INTEL if budget < SHARE_UNDER => 256 << 20,
        VENDOR_INTEL => 128 << 20,
        _ => 0,
    }
}

/// How long figures are held when no frame begins (a load).
const HELD: Duration = Duration::from_millis(50);

/// The last look at the system: the frame and the time of it, what it
/// gave, and the bytes of the streamed textures' heaps then.
struct Look {
    frame: u64,
    at: Option<Instant>,
    figures: Option<Figures>,
    heaps: u64,
    placed: u64,
}

static LOOK: Mutex<Look> = Mutex::new(Look { frame: 0, at: None, figures: None, heaps: 0, placed: 0 });

/// The figures of this frame and the streamed textures' heaps' bytes at the
/// look that gave them; the system is asked at the first call of a frame
/// (and after [`HELD`] where none begins). `None`: the system reports none.
fn look() -> (Option<Figures>, u64) {
    let mut l = LOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    refresh_look(&mut l);
    (l.figures, l.heaps)
}

fn refresh_look(l: &mut Look) {
    let frame = crate::frame::current();
    if l.at.is_some_and(|at| l.frame == frame && at.elapsed() < HELD) {
        return;
    }
    let asked = ASKED.load(Relaxed);
    if VENDOR.load(Relaxed) == 0
        && let Some(h) = crate::host::host()
    {
        VENDOR.store(h.vendor_id(), Relaxed);
    }
    l.figures = crate::host::host().and_then(|h| h.video_memory()).map(|[system, used, ..]| Figures {
        budget: if asked == 0 { system } else { system.min(asked) },
        system,
        used,
    });
    l.heaps = crate::texheap::bytes().map_or(0, |[heaps, _]| heaps);
    l.placed = 0;
    (l.frame, l.at) = (frame, Some(Instant::now()));
    add(LOOKS, 1);
    if l.figures.is_some_and(|f| f.used > f.target()) {
        add(LOOKS_OVER, 1);
    }
}

/// The card's memory as the layer goes by it this frame; `None`: the
/// system reports no figures.
pub(crate) fn figures() -> Option<Figures> {
    look().0
}

/// The texture detail the player asked for (`larp_game` `settings.rs`
/// `Target::TextureDetail`): how many levels below the title's choice every
/// streamed texture is asked for, 0 to 2. The title's own band choice is
/// replaced whole by one that takes this many bands off its answer
/// (`apps/larp` `hooks.rs` `stream_band`); the title then drops the
/// levels through its own jobs and sets its own views. Textures loaded
/// whole with their resource have no bands and keep every level.
static TEXTURE_DROP: AtomicU64 = AtomicU64::new(0);

/// Whether the title's band choice is the layer's (`stream_band` placed).
static TEXTURE_DROP_PLACED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The player's texture detail: `levels` below the title's choice.
pub fn ask_texture_drop(levels: u32) {
    let levels = levels.min(MOST_TEXTURE_DROP);
    if TEXTURE_DROP.swap(u64::from(levels), Relaxed) != u64::from(levels) {
        tracing::info!("card memory: streamed textures {levels} levels below the title's choice");
    }
}

/// The most levels [`ask_texture_drop`] takes: the bands are four, and the
/// coarsest stays.
const MOST_TEXTURE_DROP: u32 = 2;

/// The levels below the title's choice; read at every band the title
/// chooses.
pub fn texture_drop() -> u32 {
    TEXTURE_DROP.load(Relaxed) as u32
}

/// The levels below the title's choice for a texture the title put in
/// `band` (0 the coarsest, 3 the finest and nearest): the player's texture
/// detail, or the streaming pressure's where that asks for more
/// ([`Pressure`]). Called at every band the title chooses; the pressure is
/// stepped by the frame ([`pressure_tick`]), not here: the title chooses
/// bands only when it looks at a texture again, which may be seldom.
/// (LarpCity PR #5691.)
pub fn band_drop(band: u32) -> u32 {
    BAND_CALLS.fetch_add(1, Relaxed);
    texture_drop().max(adaptive_drop(PRESSURE_LEVEL.load(Relaxed) as u32, band))
}

/// Bands chosen since the start, for the pressure's periodic line.
static BAND_CALLS: AtomicU64 = AtomicU64::new(0);

/// The levels the streaming pressure `level` takes off a texture in `band`:
/// the farthest bands first, the nearest last, so what is in front of the
/// camera keeps its detail longest.
///
/// | level | bands 0-1 (far) | band 2 | band 3 (near) |
/// |-------|-----------------|--------|---------------|
/// | 0     | 0               | 0      | 0             |
/// | 1     | 1               | 0      | 0             |
/// | 2     | 1               | 1      | 0             |
/// | 3     | 2               | 1      | 1             |
/// | 4     | 2               | 2      | 2             |
/// (LarpCity PR #5691.)
pub(crate) fn adaptive_drop(level: u32, band: u32) -> u32 {
    let far = band <= 1;
    match level {
        0 => 0,
        1 => u32::from(far),
        2 => u32::from(band <= 2),
        3 => 1 + u32::from(far),
        _ => MOST_TEXTURE_DROP,
    }
}

/// The streaming pressure: how far the streamed textures are thinned below
/// the title's choice, by distance ([`adaptive_drop`]), so the title's
/// streamed pool and the card hold what is near and needed now.
///
/// The title's streaming is sized for a console's memory. On a small card
/// its pool fills, and the title then retries the loads refused at the
/// pool's budget without end: tens of millions of refusals a minute, each
/// under its pager's lock, the CPU spent on them and the refused models
/// (roads, faces) and their lighting left out (#3080). Thinning far textures
/// gives that room back to what is near, which the title then streams by its
/// own jobs; its own priorities and prefetch by motion stay its own.
///
/// Stepped once a frame: up one level after [`RAISE_FRAMES`] frames in a row
/// with refusals at the pool's budget or the card's use past its target;
/// down one after a calm of [`LOWER_FRAMES`] frames (no refusals, the pool
/// under nine tenths of its budget, the card under its target), the calm
/// asked for doubling each time a lowering is undone soon after
/// ([`BOUNCE_FRAMES`]), up to [`MOST_BOUNCES`] doublings. A card with room
/// stays at level 0: nothing changes there.
/// (LarpCity PR #5691.)
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Pressure {
    pub(crate) level: u32,
    /// Frames in a row under pressure, and calm.
    hot: u32,
    calm: u32,
    /// Lowerings undone soon after, which lengthen the calm asked for.
    bounces: u32,
    /// Frames since the last lowering (saturating).
    since_lower: u32,
}

/// One frame's figures for [`Pressure::step`].
/// (LarpCity PR #5691.)
#[derive(Debug, Clone, Copy)]
pub(crate) struct Sample {
    /// Hand-outs refused at the pool's budget or for room since the last step.
    pub(crate) refused: u64,
    /// The pool's use in thousandths of its budget.
    pub(crate) pool_milli: u64,
    /// The card's use is past the layer's target.
    pub(crate) card_over: bool,
}

pub(crate) const MOST_PRESSURE: u32 = 4;
/// The most the card past its target raises the pressure to (far and middle
/// bands thinned, the nearest whole).
const CARD_OVER_MOST: u32 = 2;
const RAISE_FRAMES: u32 = 8;
const LOWER_FRAMES: u32 = 450;
const BOUNCE_FRAMES: u32 = 300;
const MOST_BOUNCES: u32 = 3;

impl Default for Pressure {
    fn default() -> Self {
        Self::NEW
    }
}

impl Pressure {
    /// At level 0, with no lowering behind it.
    const NEW: Pressure = Pressure { level: 0, hot: 0, calm: 0, bounces: 0, since_lower: u32::MAX };

    /// Steps by one frame's figures; the new level if it changed.
    pub(crate) fn step(&mut self, s: Sample) -> Option<u32> {
        self.since_lower = self.since_lower.saturating_add(1);
        // The card past its target raises only to CARD_OVER_MOST and holds
        // there: much of its use is no streamed texture's (the runtime's,
        // the title's targets and geometry), and thinning the near ones for
        // it would leave them blurred for good. Refusals raise to the top.
        let card_pressed = s.card_over && self.level < CARD_OVER_MOST;
        let pressed = s.refused > 0 || card_pressed;
        if pressed {
            self.calm = 0;
            self.hot += 1;
            if self.hot >= RAISE_FRAMES && self.level < MOST_PRESSURE {
                self.hot = 0;
                if self.since_lower <= BOUNCE_FRAMES {
                    self.bounces = (self.bounces + 1).min(MOST_BOUNCES);
                }
                self.level += 1;
                return Some(self.level);
            }
            return None;
        }
        self.hot = 0;
        if s.pool_milli >= 900 || (s.card_over && self.level <= CARD_OVER_MOST) {
            // Full but taking what it asks: hold.
            self.calm = 0;
            return None;
        }
        self.calm += 1;
        if self.level > 0 && self.calm >= LOWER_FRAMES << self.bounces {
            self.calm = 0;
            self.level -= 1;
            self.since_lower = 0;
            if self.level == 0 {
                self.bounces = self.bounces.saturating_sub(1);
            }
            return Some(self.level);
        }
        None
    }
}

/// [`Pressure::level`], read at every band.
static PRESSURE_LEVEL: AtomicU64 = AtomicU64::new(0);
/// The frame the pressure was last stepped in.
static PRESSURE_FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
/// The pressure and the refusal count at its last step.
static PRESSURE: Mutex<(Pressure, u64)> = Mutex::new((Pressure::NEW, 0));

/// Steps the pressure once for the title's frame `frame`; called as the
/// frame begins (`crate::frame`). A second call for the same frame does
/// nothing.
/// (LarpCity PR #5691: compaction cadence hook.)
pub(crate) fn pressure_tick(frame: u64) {
    let last = PRESSURE_FRAME.load(Relaxed);
    if last == frame || PRESSURE_FRAME.compare_exchange(last, frame, Relaxed, Relaxed).is_err() {
        return;
    }
    if take_manual_purge_request() {
        execute_emergency_purge(figures(), "manual");
    }
    let Some((refused_total, used, budget)) = crate::pager::pressure_sample() else { return };
    let Ok(mut g) = PRESSURE.try_lock() else { return };
    let (p, seen) = &mut *g;
    let refused = refused_total.saturating_sub(*seen);
    *seen = refused_total;
    let card_over = figures().is_some_and(|f| f.used > f.target());
    let pool_milli = if budget == 0 { 0 } else { (u128::from(used) * 1000 / u128::from(budget)) as u64 };
    if frame % SUMMARY_FRAMES == 0 {
        summary(p.level, used, budget, refused);
    }
    if let Some(level) = p.step(Sample { refused, pool_milli, card_over }) {
        PRESSURE_LEVEL.store(u64::from(level), Relaxed);
        tracing::info!(
            level,
            pool_mb = used >> 20,
            budget_mb = budget >> 20,
            refused,
            card_over,
            "streaming pressure: far streamed textures thinned to level {level} of {MOST_PRESSURE} (0: as the title \
             chooses); the nearest keep their detail longest"
        );
    }
    drop(g);
    // The pool's budget follows a new scene's demand while the card has room
    // (`crate::pager` "The elastic budget"), outside the pressure's lock.
    if let Some(f) = figures() {
        crate::pager::elastic_tick(f.used, texture_heap_room(), f.target());
        budget_drop_tick(f);
        overflow_tick(f);
        pre_overflow_tick(f);
    }
}

/// Sustained VRAM overflow recovery (#989 / LarpCity #3789): when GPU memory
/// stays above the system budget for `OVERFLOW_TRIGGER_FRAMES` consecutive
/// frames, trigger an emergency reclamation pass (drop kept mip textures, trim
/// ALL idle DEFAULT heaps across all VRAM tiers, flush spare GPU_UPLOAD scratch
/// chunks, and sweep idle shadows) with cooldown so 6/8/12 GB cards break out
/// of permanent 5 FPS WDDM paging lockups instead of staying stuck.
const OVERFLOW_TRIGGER_FRAMES: u32 = 12;
const OVERFLOW_COOLDOWN_FRAMES: u32 = 180;

#[derive(Debug, Clone, Copy, Default)]
struct OverflowGuard {
    over_streak: u32,
    cooldown: u32,
    active: bool,
}

impl OverflowGuard {
    fn step(&mut self, used: u64, budget: u64, target: u64) -> bool {
        if self.cooldown > 0 {
            self.cooldown -= 1;
        }
        if used > budget {
            self.active = true;
            self.over_streak = self.over_streak.saturating_add(1);
            if self.over_streak >= OVERFLOW_TRIGGER_FRAMES && self.cooldown == 0 {
                self.over_streak = 0;
                self.cooldown = OVERFLOW_COOLDOWN_FRAMES;
                return true;
            }
        } else {
            self.over_streak = 0;
            if used <= target {
                self.active = false;
            }
        }
        false
    }
}

static OVERFLOW: Mutex<OverflowGuard> = Mutex::new(OverflowGuard {
    over_streak: 0,
    cooldown: 0,
    active: false,
});
static IN_OVERFLOW: AtomicBool = AtomicBool::new(false);
static MANUAL_PURGE_REQUESTED: AtomicBool = AtomicBool::new(false);
static LAST_PURGE_SUMMARY: Mutex<Option<String>> = Mutex::new(None);

/// Schedules a safe frame-boundary emergency VRAM purge (drops kept mip caches,
/// trims idle card heaps & GPU_UPLOAD scratch chunks, sweeps idle shadows, and
/// trims idle staging arenas) to rescue tight 6–12 GB GPUs without restarting.
/// Triggered via F10 menu or `Ctrl+Shift+F9`.
pub fn request_emergency_purge() {
    MANUAL_PURGE_REQUESTED.store(true, std::sync::atomic::Ordering::Release);
}

fn take_manual_purge_request() -> bool {
    MANUAL_PURGE_REQUESTED.swap(false, std::sync::atomic::Ordering::AcqRel)
}

/// Human-readable status of the most recent emergency VRAM purge (for F10 menu).
pub fn last_purge_summary() -> Option<String> {
    LAST_PURGE_SUMMARY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
}

/// Sheds card memory, cheapest to lose first: the idle shadow copies of
/// title memory and their uploads (remade on use), the upload scratch
/// chunks, the idle spare heaps, and last the kept far mip levels (the
/// title asks for them again); the textures being drawn are not touched.
/// Returns the mips' bytes, the heaps and the scratch bytes let go.
fn shed(trim_mips: bool) -> (u64, usize, u64) {
    crate::shadow::let_go_idle();
    crate::shadow::trim_uploads(crate::host::finished(), crate::host::now_ms());
    let trimmed_scratch = crate::host::trim_card_spare_chunks();
    let trimmed_heaps = crate::heaps::trim_all_idle_card_spares();
    let dropped_mips = if trim_mips { crate::mips::emergency_trim() } else { 0 };
    (dropped_mips, trimmed_heaps, trimmed_scratch)
}

/// Emergency passes (overflow and manual), rescue passes before an
/// overflow, and drops of the card's budget reacted to (the session
/// summary's `vram_emergency_passes`, `vram_rescue_passes`,
/// `vram_budget_drops`).
static PASSES: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

pub(crate) fn passes() -> [u64; 3] {
    PASSES.each_ref().map(|n| n.load(Relaxed))
}

fn execute_emergency_purge(f: Option<Figures>, reason: &'static str) {
    PASSES[0].fetch_add(1, Relaxed);
    let (dropped_mips, trimmed_heaps, trimmed_scratch) = shed(true);
    let summary_text = format!(
        "Purged {} MB mips, {} idle heaps, {} MB scratch",
        dropped_mips >> 20,
        trimmed_heaps,
        trimmed_scratch >> 20,
    );
    *LAST_PURGE_SUMMARY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(summary_text);
    if let Some(f) = f {
        tracing::warn!(
            reason,
            used_mb = f.used >> 20,
            budget_mb = f.budget >> 20,
            target_mb = f.target() >> 20,
            dropped_mips_mb = dropped_mips >> 20,
            trimmed_heaps,
            trimmed_scratch_mb = trimmed_scratch >> 20,
            "card memory: executed emergency VRAM reclamation pass"
        );
    } else {
        tracing::info!(
            reason,
            dropped_mips_mb = dropped_mips >> 20,
            trimmed_heaps,
            trimmed_scratch_mb = trimmed_scratch >> 20,
            "card memory: executed manual emergency VRAM reclamation pass"
        );
    }
}

/// True while the card is actively recovering from VRAM overflow (used > budget
/// until dropping back to target). Used by scratch/upload allocators to keep
/// new transient chunks in PC `UPLOAD` memory instead of `GPU_UPLOAD` VRAM.
pub(crate) fn in_overflow() -> bool {
    IN_OVERFLOW.load(Relaxed)
}

fn overflow_tick(f: Figures) {
    let trigger = {
        let mut g = OVERFLOW.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let fire = g.step(f.used, f.budget, f.target());
        IN_OVERFLOW.store(g.active, Relaxed);
        fire
    };
    if trigger {
        execute_emergency_purge(Some(f), "overflow");
    }
}

/// A budget this much under the last frame's (in percent) is a drop.
const BUDGET_DROP_PCT: u128 = 5;
/// After a drop, the use at this share of the new budget sheds at once.
const BUDGET_DROP_USE_PCT: u128 = 80;

/// The budget of the last frame, for [`budget_drop_step`].
static LAST_BUDGET: AtomicU64 = AtomicU64::new(0);

/// Whether the card's budget fell from `last` to `budget` (by
/// [`BUDGET_DROP_PCT`] or more) with `used` at [`BUDGET_DROP_USE_PCT`] of
/// the new budget or more: then `Some(trim_mips)`, the far mips only when
/// the use is at the tier's mip share of it.
fn budget_drop_step(last: u64, budget: u64, used: u64, tier: PreTier) -> Option<bool> {
    let (last, budget, used) = (u128::from(last), u128::from(budget), u128::from(used));
    if budget == 0 || last == 0 || budget * 100 > last * (100 - BUDGET_DROP_PCT) {
        return None;
    }
    (used * 100 >= budget * BUDGET_DROP_USE_PCT).then_some(used * 100 >= budget * tier.mip)
}

/// The budget the system gives the process can fall in a frame (another
/// program took the card's memory): the use is then near or over the new
/// budget before the rescue pass's 20 or 30 frames have gone by and the
/// system pages the card's memory. Sheds at once ([`shed`]).
fn budget_drop_tick(f: Figures) {
    let last = LAST_BUDGET.swap(f.budget, Relaxed);
    let Some(trim_mips) = budget_drop_step(last, f.budget, f.used, pre_tier(f.budget)) else {
        return;
    };
    PASSES[2].fetch_add(1, Relaxed);
    let (dropped_mips, trimmed_heaps, trimmed_scratch) = shed(trim_mips);
    tracing::warn!(
        last_budget_mb = last >> 20,
        budget_mb = f.budget >> 20,
        used_mb = f.used >> 20,
        trim_mips,
        dropped_mips_mb = dropped_mips >> 20,
        trimmed_heaps,
        trimmed_scratch_mb = trimmed_scratch >> 20,
        "card memory: the budget fell; shed copies, scratch and idle heaps (far mips last)"
    );
}

const PRE_OVERFLOW_TRIGGER_PCT: u128 = 90;
const PRE_OVERFLOW_CLEAR_PCT: u128 = 82;
const PRE_OVERFLOW_MIP_PCT: u128 = 93;
const PRE_OVERFLOW_TRIGGER_FRAMES: u32 = 30;
const PRE_OVERFLOW_COOLDOWN_FRAMES: u32 = 600;

/// A card under this budget (8 and 10 GB cards: their budgets are about
/// 7.1 and 9.2 GB) gets the earlier pre-overflow pass ([`PreTier::SMALL`]).
const SMALL_CARD_UNDER: u64 = 11 << 30;

/// When [`PreOverflowGuard`] fires: percentages of the budget, and frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PreTier {
    trigger: u128,
    clear: u128,
    mip: u128,
    frames: u32,
    cooldown: u32,
    /// Whether a streaming pressure of level 1 (trim) counts as hot from
    /// `clear` on, and asks for the kept mips' trim.
    pressure_counts: bool,
}

impl PreTier {
    const STANDARD: PreTier = PreTier {
        trigger: PRE_OVERFLOW_TRIGGER_PCT,
        clear: PRE_OVERFLOW_CLEAR_PCT,
        mip: PRE_OVERFLOW_MIP_PCT,
        frames: PRE_OVERFLOW_TRIGGER_FRAMES,
        cooldown: PRE_OVERFLOW_COOLDOWN_FRAMES,
        pressure_counts: false,
    };
    /// 8 and 10 GB cards (vodka#1905, larp#5612): the cold kept textures
    /// are demoted and the idle heaps and scratch compacted from 86% (and
    /// from 80% while the streaming pressure is at 1), within 20 frames,
    /// before the use reaches level 2 and the system pages the card's
    /// memory over PCIe (15–38 ms GPU stalls a frame on these cards).
    const SMALL: PreTier = PreTier {
        trigger: 86,
        clear: 80,
        mip: 89,
        frames: 20,
        cooldown: 300,
        pressure_counts: true,
    };
}

/// The pre-overflow tier of a card of `budget`.
fn pre_tier(budget: u64) -> PreTier {
    if budget > 0 && budget < SMALL_CARD_UNDER { PreTier::SMALL } else { PreTier::STANDARD }
}

#[derive(Debug, Clone, Copy, Default)]
struct PreOverflowGuard {
    streak: u32,
    cooldown: u32,
    armed: bool,
}

impl PreOverflowGuard {
    #[cfg(test)]
    fn step(&mut self, used: u64, budget: u64) -> Option<bool> {
        self.step_with(used, budget, PreTier::STANDARD, 0)
    }

    /// One frame: `Some(trim_mips)` when the rescue pass is due.
    fn step_with(&mut self, used: u64, budget: u64, tier: PreTier, level: u32) -> Option<bool> {
        if self.cooldown > 0 {
            self.cooldown -= 1;
        }
        if budget == 0 {
            self.streak = 0;
            return None;
        }
        let used_128 = u128::from(used);
        let budget_128 = u128::from(budget);
        if used_128 * 100 <= budget_128 * tier.clear {
            self.armed = false;
            self.streak = 0;
            return None;
        }
        let pressed = tier.pressure_counts && level >= 1;
        if used <= budget && (pressed || used_128 * 100 >= budget_128 * tier.trigger) {
            self.streak = self.streak.saturating_add(1);
            if !self.armed && self.cooldown == 0 && self.streak >= tier.frames {
                self.armed = true;
                self.streak = 0;
                self.cooldown = tier.cooldown;
                let trim_mips = pressed || used_128 * 100 >= budget_128 * tier.mip;
                return Some(trim_mips);
            }
        } else {
            self.streak = 0;
        }
        None
    }
}

static PRE_OVERFLOW: Mutex<PreOverflowGuard> = Mutex::new(PreOverflowGuard {
    streak: 0,
    cooldown: 0,
    armed: false,
});

fn auto_vram_rescue_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        !crate::env_var("AUTO_VRAM_RESCUE")
            .ok()
            .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no"))
    })
}

fn pre_overflow_tick(f: Figures) {
    if !auto_vram_rescue_enabled() {
        return;
    }
    let Some(trim_mips) = PRE_OVERFLOW
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .step_with(f.used, f.budget, pre_tier(f.budget), pressure_level())
    else {
        return;
    };
    PASSES[1].fetch_add(1, Relaxed);
    let (dropped_mips, trimmed_heaps, trimmed_scratch) = shed(trim_mips);
    let summary_text = format!(
        "Auto-rescue (>={}%): {} MB mips, {} idle heaps, {} MB scratch",
        pre_tier(f.budget).trigger,
        dropped_mips >> 20,
        trimmed_heaps,
        trimmed_scratch >> 20,
    );
    *LAST_PURGE_SUMMARY
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(summary_text);
    tracing::info!(
        used_mb = f.used >> 20,
        budget_mb = f.budget >> 20,
        trim_mips,
        dropped_mips_mb = dropped_mips >> 20,
        trimmed_heaps,
        trimmed_scratch_mb = trimmed_scratch >> 20,
        "card memory: executed auto VRAM pressure rescue pass (>=90% budget)"
    );
}

/// Free space in the texture heaps the pool's next textures are placed in,
/// less one heap (the allocator keeps one empty): room under the card's
/// target for the elastic budget (`crate::pager`).
/// (LarpCity PR #5691.)
fn texture_heap_room() -> u64 {
    crate::texheap::bytes().map_or(0, |[heaps, taken]| {
        heaps.saturating_sub(taken).saturating_sub(crate::texheap::block())
    })
}

/// Frames between two [`summary`] lines (about half a minute at 30).
const SUMMARY_FRAMES: u64 = 900;

/// The card's memory in one line, in every build: the use against the
/// budget and target, the streamed textures' heaps and what they hold, the
/// compaction (`crate::mips` `compact`), the pool and the pressure. The
/// figures a run on a small card is judged by.
/// (LarpCity PR #5691.)
fn summary(level: u32, pool: u64, pool_budget: u64, refused: u64) {
    let mb = |b: u64| b >> 20;
    let Some(f) = figures() else { return };
    let (heaps, taken) = crate::texheap::blocks()
        .zip(crate::texheap::bytes())
        .map_or((0, 0), |([_, pooled, all], [_, taken])| (pooled, taken.saturating_sub(all.saturating_sub(pooled))));
    let [moved, moved_bytes, dropped, no_room] = crate::mips::compacted();
    let a = crate::hostmem::now();
    let pools = a
        .largest(crate::hostmem::Place::Card)
        .iter()
        .map(|(pool, bytes)| format!("{pool:?} {}", mb(*bytes)))
        .collect::<Vec<_>>()
        .join(", ");
    let free = mb(a.free[crate::hostmem::Place::Card as usize]);
    tracing::info!(
        pools = %pools,
        free_in_layer_heaps_mb = free,
        card_mb = mb(f.used),
        budget_mb = mb(f.budget),
        target_mb = mb(f.target()),
        heaps_mb = mb(heaps),
        taken_mb = mb(taken),
        kept_mb = mb(crate::mips::kept_bytes()),
        moved,
        moved_mb = mb(moved_bytes),
        dropped,
        no_room,
        pool_mb = mb(pool),
        pool_budget_mb = mb(pool_budget),
        refused,
        level,
        // (Each host pipeline's code lies in the card's memory in no pool:
        // what the driver holds grows with them.)
        pipelines = { let [made, loaded, ..] = crate::pipeline::host_counts(); made + loaded },
        "card memory summary"
    );
}

/// The streaming pressure's level now, for the menu and the panel.
/// (LarpCity PR #5691.)
pub fn pressure_level() -> u32 {
    PRESSURE_LEVEL.load(Relaxed) as u32
}

/// The title's band choice is the layer's: [`ask_texture_drop`] reaches it.
pub fn texture_drop_placed() {
    TEXTURE_DROP_PLACED.store(true, Relaxed);
}

/// The texture detail's line for the menu: empty when it takes effect.
pub fn texture_drop_status() -> String {
    if TEXTURE_DROP_PLACED.load(Relaxed) {
        String::new()
    } else {
        "not in effect: the title's band choice is not the layer's on this build".to_owned()
    }
}

/// Whether the streamed textures' heaps may grow by `bytes`: the use, with
/// what those heaps grew by since the frame's look, stays at or under the
/// target. With no figures, they may.
pub(crate) fn may_grow(bytes: u64) -> bool {
    let (Some(f), at_look) = look() else { return true };
    let grown = crate::texheap::bytes().map_or(0, |[heaps, _]| heaps.saturating_sub(at_look));
    f.used + grown + bytes <= f.target()
}

/// Whether a copy of title memory of `bytes` may be made in the card's
/// memory instead of the PC's (`crate::shadow`): with it the use stays
/// under four fifths of the budget ([`placement_cap`]). Copies are made as
/// the world loads, before its textures and targets are on the card: the
/// fifth is theirs.
/// With no figures, it may. What was allowed since the frame's look is
/// counted with the use: a load makes many copies between two looks.
pub(crate) fn may_place(bytes: u64) -> bool {
    let mut look = LOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    refresh_look(&mut look);
    let Some(f) = look.figures else { return true };
    if bytes > placement_room_since(f, look.placed, upscaler_on()) {
        return false;
    }
    look.placed += bytes;
    true
}

fn placement_room_since(f: Figures, placed: u64, upscaler: bool) -> u64 {
    placement_cap(f.budget, upscaler).saturating_sub(f.used.saturating_add(placed))
}

/// What the copies leave on a card under [`SHARE_UNDER`] for Ray
/// Reconstruction or frame generation, past the fifth: their own targets
/// and input copies, and what NGX and Streamline make for themselves, which
/// no pool names. An estimate, not a measurement: at a 1440p render the
/// guides are about 100 MB and frame generation's input copies 30 to 45 MB
/// a frame held, and the runtimes' own share is not reported.
const UPSCALER_ROOM: u64 = 512 << 20;

/// Universal VRAM tiering thresholds:
/// - Tight (`budget < SHARE_UNDER` = 10 GiB): 6–8 GB GPUs.
/// - Mid (`10 GiB <= budget < HIGH_VRAM_FROM` = 13 GiB): 10–12 GB GPUs.
/// - High (`budget >= HIGH_VRAM_FROM` = 13 GiB): 16–32 GB GPUs (both ReBAR ON and OFF).
const HIGH_VRAM_FROM: u64 = 13 << 30;
/// Minimum headroom preserved on High-VRAM GPUs for driver, NGX/DLSS, FG, and swapchain.
const HIGH_VRAM_MARGIN: u64 = 2 << 30;

fn configured_placement_pct() -> Option<u64> {
    static PCT: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *PCT.get_or_init(|| {
        crate::env_var("PLACEMENT_CAP_PCT")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .map(|p| p.clamp(50, 92))
    })
}

/// The use the copies placed on the card may bring the card's to:
/// - Tight (< 10 GiB): 80%, minus `UPSCALER_ROOM` (512 MiB) when RR or FG is active.
/// - Mid (10–13 GiB): 80%.
/// - High (>= 13 GiB, e.g. 16–32 GB GPUs, ReBAR ON & OFF): 86% (configurable via
///   `DAIRI_PLACEMENT_CAP_PCT`), always leaving at least `HIGH_VRAM_MARGIN` (2 GiB)
///   for driver/NGX/FG overhead.
fn placement_cap_with_pct(budget: u64, upscaler: bool, override_pct: Option<u64>) -> u64 {
    let pct = override_pct.unwrap_or(if budget >= HIGH_VRAM_FROM { 86 } else { 80 });
    let mut cap = ((u128::from(budget) * u128::from(pct)) / 100) as u64;
    if budget >= HIGH_VRAM_FROM {
        cap = cap.min(budget.saturating_sub(HIGH_VRAM_MARGIN));
    } else if upscaler && budget < SHARE_UNDER {
        cap = cap.saturating_sub(UPSCALER_ROOM);
    }
    cap
}

/// [`placement_cap_with_pct`] for a card of PCI vendor `vendor`: with no
/// `PLACEMENT_CAP_PCT`, an AMD card under [`SHARE_UNDER`] places to 76%
/// and an Intel card under [`HIGH_VRAM_FROM`] to 78% (their drivers' own
/// residency, [`vendor_headroom`]). Every other vendor's cap is unchanged.
fn placement_cap_for(budget: u64, upscaler: bool, override_pct: Option<u64>, vendor: u32) -> u64 {
    let vendor_pct = match vendor {
        VENDOR_AMD if budget < SHARE_UNDER => Some(76),
        VENDOR_INTEL if budget < HIGH_VRAM_FROM => Some(78),
        _ => None,
    };
    placement_cap_with_pct(budget, upscaler, override_pct.or(vendor_pct))
}

fn placement_cap(budget: u64, upscaler: bool) -> u64 {
    placement_cap_for(budget, upscaler, configured_placement_pct(), vendor())
}

/// Whether Ray Reconstruction or frame generation is on, so takes card
/// memory of its own ([`placement_cap`]).
fn upscaler_on() -> bool {
    crate::rr::ready() || crate::dlssfg::generated_each() > 0
}

fn placement_room() -> u64 {
    let mut look = LOOK.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    refresh_look(&mut look);
    look.figures.map_or(0, |f| placement_room_since(f, look.placed, upscaler_on()))
}

/// Whether the host copies of the title's alias pool share memory as the
/// title's resources share pages (`crate::poolheap`): on a card whose
/// budget is under [`SHARE_UNDER`]. Sharing saves memory and nothing else,
/// so a card with room keeps a host copy of its own for each resource.
/// `LARP_ALIAS_SHARE=1` or `0` says it for the run, whatever the card.
pub(crate) fn share_pool() -> bool {
    static ASKED: std::sync::LazyLock<Option<bool>> =
        std::sync::LazyLock::new(|| match crate::env_var("ALIAS_SHARE").as_deref() {
            Ok("1") => Some(true),
            Ok("0") => Some(false),
            _ => None,
        });
    // By the first figures there are, and then for the run: the budget
    // moves while the title runs, and a pool laid out is not taken apart.
    static BY_BUDGET: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    ASKED.unwrap_or_else(|| match BY_BUDGET.get() {
        Some(&share) => share,
        None => figures().is_some_and(|f| *BY_BUDGET.get_or_init(|| f.budget < SHARE_UNDER)),
    })
}

/// The budget under which the alias pool's host copies share memory
/// ([`share_pool`]): as a Series S, with a host copy each, the layer held
/// 9.4 to 9.7 GB on the card. (The system's budget is under the card's
/// size: a card of 10 GB has about 9.)
const SHARE_UNDER: u64 = 10 << 30;

// What was given up and what went past the target, since the last line.
const LOOKS: usize = 0;
const LOOKS_OVER: usize = 1;
/// Kept textures dropped for the target, and their bytes.
pub(crate) const KEPT_DROPPED: usize = 2;
pub(crate) const KEPT_DROPPED_BYTES: usize = 3;
/// Textures placed in a heap made past the target (no room in the heaps
/// there were), and textures larger than a heap, given one of their own.
pub(crate) const PAST_TARGET: usize = 4;
pub(crate) const OWN_HEAP: usize = 5;
/// Streamed textures placed; those of them placed on 4 KiB, and the bytes
/// that took less than the default alignment would have
/// (`crate::texheap`).
pub(crate) const PLACED: usize = 6;
pub(crate) const PLACED_SMALL: usize = 7;
pub(crate) const PLACED_SMALL_SAVED: usize = 8;
const COUNTS: usize = 9;

static COUNT: [AtomicU64; COUNTS] = [const { AtomicU64::new(0) }; COUNTS];

/// Counts `n` of `what` (one of the constants above).
pub(crate) fn add(what: usize, n: u64) {
    COUNT[what].fetch_add(n, Relaxed);
}

/// The budget's part of the account's line (`crate::hostmem` `line`), with
/// `kept` bytes of kept textures and the account `a`; the counts are since
/// the last call.
pub(crate) fn line(a: &crate::hostmem::Account, kept: u64) -> String {
    let c: [u64; COUNTS] = std::array::from_fn(|i| COUNT[i].swap(0, Relaxed));
    let mb = |b: u64| b >> 20;
    let Some(f) = figures() else {
        return "; the card's budget: the system reports no figures, so nothing is bounded".to_owned();
    };
    let mut by = [0u64; CLASSES.len()];
    for (pool, bytes) in a.largest(crate::hostmem::Place::Card) {
        by[class(pool) as usize] += bytes;
    }
    // The kept textures are the streamed pool's cache; the heaps' free
    // space is nobody's.
    let kept = kept.min(by[Class::TitleDemand as usize]);
    by[Class::TitleDemand as usize] -= kept;
    by[Class::Cache as usize] += kept + a.free[crate::hostmem::Place::Card as usize];
    let named: u64 = by.iter().sum();
    by[Class::Required as usize] += f.used.saturating_sub(named);
    let classes = CLASSES.iter().map(|&(class, name)| format!("{name} {}", mb(by[class as usize]))).collect::<Vec<_>>().join(", ");
    let heaps = crate::texheap::blocks().map_or(String::new(), |[blocks, pooled, all]| {
        let taken = crate::texheap::bytes().map_or(0, |[_, taken]| taken.saturating_sub(all.saturating_sub(pooled)));
        let [moved, moved_bytes, dropped, no_room] = crate::mips::compacted();
        format!(
            "; the streamed textures' heaps: {blocks} blocks ({} MB pooled, {} MB of them taken), {} MB in heaps of one \
             texture; compacted since the start: {moved} textures moved ({} MB), {dropped} kept ones dropped from \
             sparse heaps, {no_room} moves with no room",
            mb(pooled),
            mb(taken),
            mb(all.saturating_sub(pooled)),
            mb(moved_bytes)
        )
    });
    format!(
        "; the card's budget: target {} of a budget of {}{}, the use {} it by {}; by class: {classes} (what no pool names \
         is with the required){heaps}; since the last line: {} of {} looks over the target, {} kept textures dropped for \
         it ({} MB), {} textures placed in a heap made past it, {} given a heap of their own; of {} streamed textures \
         placed {} on 4 KiB, {} MB less than at 64 KiB",
        mb(f.target()),
        mb(f.budget),
        if f.budget < f.system { " (--card-budget)" } else { "" },
        if f.used > f.target() { "over" } else { "under" },
        mb(f.used.abs_diff(f.target())),
        c[LOOKS_OVER],
        c[LOOKS],
        c[KEPT_DROPPED],
        mb(c[KEPT_DROPPED_BYTES]),
        c[PAST_TARGET],
        c[OWN_HEAP],
        c[PLACED],
        c[PLACED_SMALL],
        mb(c[PLACED_SMALL_SAVED]),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;
    /// A Series S-like budget: what the system gives an 8 GB card.
    const EIGHT_GB_BUDGET: u64 = 71 * GIB / 10;

    #[test]
    fn a_fallen_budget_sheds_at_once_and_far_mips_only_near_its_end() {
        const MIB: u64 = 1 << 20;
        let at = |last: u64, budget: u64, used: u64| {
            budget_drop_step(last * MIB, budget * MIB, used * MIB, pre_tier(budget * MIB))
        };
        // Machine B (launcher1.log 2894 to 2958): 11,345 MB fell to 8,145
        // MB with 7,092 MB in use, 87%: shed now, its far mips kept (the
        // tier of a card under 11 GB trims mips from 89%).
        assert_eq!(at(11_345, 8_145, 7_092), Some(false));
        // 9,093 MB to 8,217 MB with 8,256 MB in use (3904): over the new
        // budget, far mips too.
        assert_eq!(at(9_093, 8_217, 8_256), Some(true));
        // A budget that falls with little in use, a fall under 5%, a rise,
        // the first look and no figures: nothing.
        assert_eq!(at(11_345, 8_145, 1_206), None);
        assert_eq!(at(9_070, 9_067, 8_900), None);
        assert_eq!(at(8_145, 11_345, 7_092), None);
        assert_eq!(at(0, 8_145, 8_000), None);
        assert_eq!(at(11_345, 0, 8_000), None);
        // A large card's standard tier trims mips from 93%.
        assert_eq!(at(14_000, 12_000, 11_000), Some(false));
        assert_eq!(at(14_000, 12_000, 11_200), Some(true));
    }

    #[test]
    fn an_eight_gb_card_keeps_room_for_the_upscaler_and_frame_generation() {
        let plain = placement_cap(EIGHT_GB_BUDGET, false);
        let upscaled = placement_cap(EIGHT_GB_BUDGET, true);
        assert_eq!(plain, EIGHT_GB_BUDGET / 10 * 8, "with neither on, as before");
        assert_eq!(plain - upscaled, UPSCALER_ROOM);
        let f = Figures { budget: EIGHT_GB_BUDGET, system: EIGHT_GB_BUDGET, used: 4 * GIB };
        assert_eq!(placement_room_since(f, 0, true), upscaled - 4 * GIB);
        assert_eq!(placement_room_since(f, 0, false), plain - 4 * GIB);
        // A placement that fits under four fifths but eats the upscaler's room is refused.
        let f = Figures { used: upscaled, ..f };
        assert_eq!(placement_room_since(f, 0, true), 0);
        assert!(placement_room_since(f, 0, false) >= UPSCALER_ROOM);
    }

    #[test]
    fn cards_with_room_scale_across_mid_and_high_vram_tiers() {
        // Mid tier (10–12 GB budgets): stays at 80% with or without upscaler.
        for budget in [SHARE_UNDER, 11 * GIB, 12 * GIB] {
            let expected = (u128::from(budget) * 80 / 100) as u64;
            assert_eq!(placement_cap_with_pct(budget, true, None), expected, "budget {} MB", budget >> 20);
            assert_eq!(placement_cap_with_pct(budget, false, None), expected);
        }
        // High tier (>= 13 GiB budgets, 16–32 GB GPUs): lifts to 86% while preserving >= 2 GiB driver margin.
        for budget in [14 * GIB, 15 * GIB, 16 * GIB, 22 * GIB, 24 * GIB, 30 * GIB] {
            let expected = ((u128::from(budget) * 86 / 100) as u64).min(budget - HIGH_VRAM_MARGIN);
            assert_eq!(placement_cap_with_pct(budget, true, None), expected, "budget {} MB", budget >> 20);
            assert_eq!(placement_cap_with_pct(budget, false, None), expected);
            assert!(budget - expected >= HIGH_VRAM_MARGIN, "must retain >= 2 GiB margin");
        }
        // Explicit override percentage respected (clamped by caller, margin still enforced on high tier).
        assert_eq!(placement_cap_with_pct(16 * GIB, false, Some(90)), 14 * GIB);
        // Reserve reaches 1.5 GiB on 24–32 GB cards while staying bounded on 6–8 GB cards.
        let f6 = Figures { budget: 5226 << 20, system: 5226 << 20, used: 0 };
        assert!(f6.reserve() >= RESERVE_LEAST && f6.reserve() <= 512 << 20);
        let f24 = Figures { budget: 24 * GIB, system: 24 * GIB, used: 0 };
        assert_eq!(f24.reserve(), RESERVE_MOST);
    }

    #[test]
    fn overflow_guard_triggers_after_sustained_budget_breach_with_cooldown_and_hysteresis() {
        let mut g = OverflowGuard::default();
        let budget = 8 * GIB;
        let target = Figures { budget, system: budget, used: 0 }.target();

        // Transient spike under trigger threshold does not fire recovery.
        for _ in 0..(OVERFLOW_TRIGGER_FRAMES - 1) {
            assert!(!g.step(budget + 1, budget, target));
            assert!(g.active);
        }
        // Next frame crosses sustained threshold -> fires recovery!
        assert!(g.step(budget + 1, budget, target));
        // Cooldown prevents thrashing during recovery.
        for _ in 0..50 {
            assert!(!g.step(budget + 1, budget, target));
        }
        // Hysteresis keeps `active` true while between target and budget, clears at target.
        assert!(!g.step(target + (1 << 20), budget, target));
        assert!(g.active);
        assert!(!g.step(target, budget, target));
        assert!(!g.active);
    }

    #[test]
    fn the_target_is_unchanged_by_the_upscaler_room() {
        // (LarpCity PR #5691: the margin is a thirty-second now.)
        let f = Figures { budget: EIGHT_GB_BUDGET, system: EIGHT_GB_BUDGET, used: 0 };
        assert_eq!(f.target(), EIGHT_GB_BUDGET - EIGHT_GB_BUDGET / 32);
    }

    // LarpCity PR #5691: the streaming pressure.
    const PRESSED: Sample = Sample { refused: 1000, pool_milli: 1000, card_over: false };
    const CALM: Sample = Sample { refused: 0, pool_milli: 700, card_over: false };

    fn run(p: &mut Pressure, s: Sample, frames: u32) -> Vec<u32> {
        (0..frames).filter_map(|_| p.step(s)).collect()
    }

    #[test]
    fn far_bands_are_thinned_first_and_the_nearest_last() {
        for level in 0..=MOST_PRESSURE {
            for band in 0..3 {
                assert!(adaptive_drop(level, band) >= adaptive_drop(level, band + 1), "level {level} band {band}");
            }
            if level < MOST_PRESSURE {
                for band in 0..=3 {
                    assert!(adaptive_drop(level, band) <= adaptive_drop(level + 1, band));
                }
            }
        }
        assert_eq!((0..=3).map(|b| adaptive_drop(0, b)).collect::<Vec<_>>(), [0, 0, 0, 0]);
        assert_eq!((0..=3).map(|b| adaptive_drop(1, b)).collect::<Vec<_>>(), [1, 1, 0, 0]);
        assert_eq!((0..=3).map(|b| adaptive_drop(MOST_PRESSURE, b)).collect::<Vec<_>>(), [2, 2, 2, 2]);
    }

    #[test]
    fn a_card_with_room_is_never_thinned() {
        let mut p = Pressure::default();
        assert!(run(&mut p, CALM, 10_000).is_empty());
        assert!(run(&mut p, Sample { refused: 0, pool_milli: 950, card_over: false }, 10_000).is_empty());
        assert_eq!(p.level, 0);
    }

    #[test]
    fn refusals_raise_fast_and_calm_lowers_slowly() {
        let mut p = Pressure::default();
        assert_eq!(run(&mut p, PRESSED, RAISE_FRAMES * MOST_PRESSURE), [1, 2, 3, 4]);
        // Held at the most.
        assert!(run(&mut p, PRESSED, 1000).is_empty());
        // A full pool that takes what it asks for holds the level.
        assert!(run(&mut p, Sample { refused: 0, pool_milli: 990, card_over: false }, 10_000).is_empty());
        assert_eq!(run(&mut p, CALM, LOWER_FRAMES - 1), Vec::<u32>::new());
        assert_eq!(run(&mut p, CALM, 1), [3]);
        // The card past its target presses as refusals do.
        let mut q = Pressure::default();
        assert_eq!(run(&mut q, Sample { refused: 0, pool_milli: 500, card_over: true }, RAISE_FRAMES), [1]);
    }

    #[test]
    fn a_small_cards_target_leaves_a_thirty_second_of_its_budget() {
        let f = |budget: u64| Figures { budget, system: budget, used: 0 };
        // A 6 GB laptop's budget: 5226 MB, the target 163 MB under it.
        assert_eq!(f(5226 << 20).target() >> 20, 5226 - 5226 / 32 - 1);
        // A small budget keeps the least margin.
        assert_eq!(f(4096 << 20).target(), (4096 - 160) << 20);
        // A large one a thirty-second.
        assert_eq!(f(16 << 30).target(), (16 << 30) - (512 << 20));
    }

    #[test]
    fn the_card_past_its_target_thins_far_bands_only_and_holds() {
        const OVER: Sample = Sample { refused: 0, pool_milli: 500, card_over: true };
        let mut p = Pressure::default();
        // Raised to the card's most and held there, however long.
        assert_eq!(run(&mut p, OVER, 100_000), (1..=CARD_OVER_MOST).collect::<Vec<_>>());
        // Refusals raise past it; the card past its target alone then
        // lowers back to its most, not below.
        let hot = Sample { refused: 5, pool_milli: 1000, card_over: true };
        assert_eq!(run(&mut p, hot, RAISE_FRAMES * 2), [3, 4]);
        let levels = run(&mut p, OVER, 1_000_000);
        assert_eq!(levels.last(), Some(&CARD_OVER_MOST));
        assert!(levels.iter().all(|&l| l >= CARD_OVER_MOST));
    }

    #[test]
    fn a_lowering_undone_soon_after_asks_for_a_longer_calm() {
        let mut p = Pressure::default();
        run(&mut p, PRESSED, RAISE_FRAMES * 2);
        assert_eq!(p.level, 2);
        assert_eq!(run(&mut p, CALM, LOWER_FRAMES), [1]);
        // Pressed again at once: a bounce.
        assert_eq!(run(&mut p, PRESSED, RAISE_FRAMES), [2]);
        assert_eq!(p.bounces, 1);
        assert!(run(&mut p, CALM, LOWER_FRAMES * 2 - 1).is_empty());
        assert_eq!(run(&mut p, CALM, 1), [1]);
        // Bounces are bounded.
        for _ in 0..10 {
            run(&mut p, PRESSED, RAISE_FRAMES);
            run(&mut p, CALM, LOWER_FRAMES << MOST_BOUNCES);
        }
        assert!(p.bounces <= MOST_BOUNCES);
    }

    #[test]
    fn pre_overflow_guard_triggers_at_90pct_with_hysteresis_and_cooldown() {
        let mut g = PreOverflowGuard::default();
        let budget = 10_000u64;

        // 89% never triggers.
        for _ in 0..60 {
            assert_eq!(g.step(8_900, budget), None);
        }
        // 90% for 29 frames stays quiet; frame 30 triggers gentle rescue (without mip drop).
        for _ in 0..(PRE_OVERFLOW_TRIGGER_FRAMES - 1) {
            assert_eq!(g.step(9_000, budget), None);
        }
        assert_eq!(g.step(9_000, budget), Some(false));

        // Staying in 83..99% hysteresis band never re-triggers even after cooldown.
        for _ in 0..(PRE_OVERFLOW_COOLDOWN_FRAMES + 50) {
            assert_eq!(g.step(9_500, budget), None);
        }

        // Dropping <= 82% disarms; next >=93% streak triggers full trim including mips.
        assert_eq!(g.step(8_200, budget), None);
        assert!(!g.armed);
        for _ in 0..(PRE_OVERFLOW_TRIGGER_FRAMES - 1) {
            assert_eq!(g.step(9_300, budget), None);
        }
        assert_eq!(g.step(9_300, budget), Some(true));
    }

    #[test]
    fn eight_and_ten_gb_cards_are_rescued_before_level_two_paging() {
        const TEN_GB_BUDGET: u64 = 92 * GIB / 10;
        assert_eq!(pre_tier(EIGHT_GB_BUDGET), PreTier::SMALL);
        assert_eq!(pre_tier(TEN_GB_BUDGET), PreTier::SMALL);
        assert_eq!(pre_tier(12 * GIB), PreTier::STANDARD);
        assert_eq!(pre_tier(0), PreTier::STANDARD);
        let pct = |p: u64| EIGHT_GB_BUDGET / 100 * p;

        // 87% of an 8 GB card: the standard guard never fires, the small one
        // does within 20 frames (heaps and scratch compacted, mips kept).
        let (mut small, mut standard) = (PreOverflowGuard::default(), PreOverflowGuard::default());
        let mut fired = None;
        for frame in 1..=60 {
            assert_eq!(standard.step_with(pct(87), EIGHT_GB_BUDGET, PreTier::STANDARD, 0), None);
            if let Some(mips) = small.step_with(pct(87), EIGHT_GB_BUDGET, pre_tier(EIGHT_GB_BUDGET), 0) {
                fired.get_or_insert((frame, mips));
            }
        }
        assert_eq!(fired, Some((PreTier::SMALL.frames, false)));

        // Streaming pressure at 1 (trim) from 81%: fires and demotes the cold kept mips.
        let mut g = PreOverflowGuard::default();
        let hits: Vec<_> =
            (0..PreTier::SMALL.frames).filter_map(|_| g.step_with(pct(81), EIGHT_GB_BUDGET, PreTier::SMALL, 1)).collect();
        assert_eq!(hits, [true]);
        // Under the clear line nothing counts, pressure or not; it disarms.
        assert_eq!(g.step_with(pct(79), EIGHT_GB_BUDGET, PreTier::SMALL, 1), None);
        assert!(!g.armed);
        // 89% asks for the mips' trim too.
        let mut g = PreOverflowGuard::default();
        let hits: Vec<_> =
            (0..PreTier::SMALL.frames).filter_map(|_| g.step_with(pct(90), EIGHT_GB_BUDGET, PreTier::SMALL, 0)).collect();
        assert_eq!(hits, [true]);
    }

    #[test]
    fn amd_and_intel_headroom_is_vendor_scoped_and_nvidia_is_unchanged() {
        const NVIDIA: u32 = 0x10de;
        let f8 = Figures { budget: EIGHT_GB_BUDGET, system: EIGHT_GB_BUDGET, used: 0 };
        let f16 = Figures { budget: 15 * GIB, system: 15 * GIB, used: 0 };
        // NVIDIA and an unknown vendor: target and placement exactly as before.
        for v in [NVIDIA, 0] {
            assert_eq!(f8.target_for(v), EIGHT_GB_BUDGET - EIGHT_GB_BUDGET / 32);
            assert_eq!(vendor_headroom(EIGHT_GB_BUDGET, v), 0);
            for budget in [EIGHT_GB_BUDGET, 11 * GIB, 16 * GIB] {
                for up in [false, true] {
                    assert_eq!(placement_cap_for(budget, up, None, v), placement_cap_with_pct(budget, up, None));
                }
            }
        }
        // AMD 8 GB: 256 MB more margin, placement to 76%; AMD 16 GB unchanged.
        assert_eq!(f8.target_for(VENDOR_AMD), f8.target_for(NVIDIA) - (256 << 20));
        assert_eq!(placement_cap_for(EIGHT_GB_BUDGET, false, None, VENDOR_AMD), (u128::from(EIGHT_GB_BUDGET) * 76 / 100) as u64);
        assert!(placement_cap_for(EIGHT_GB_BUDGET, false, None, VENDOR_AMD) < placement_cap_for(EIGHT_GB_BUDGET, false, None, NVIDIA));
        assert_eq!(f16.target_for(VENDOR_AMD), f16.target_for(NVIDIA));
        assert_eq!(placement_cap_for(15 * GIB, true, None, VENDOR_AMD), placement_cap_for(15 * GIB, true, None, NVIDIA));
        // Intel Arc: 256 MB on 8 GB, 128 MB on 16 GB; placement to 78% under 13 GB.
        assert_eq!(f8.target_for(VENDOR_INTEL), f8.target_for(NVIDIA) - (256 << 20));
        assert_eq!(f16.target_for(VENDOR_INTEL), f16.target_for(NVIDIA) - (128 << 20));
        assert!(placement_cap_for(EIGHT_GB_BUDGET, false, None, VENDOR_INTEL) < placement_cap_for(EIGHT_GB_BUDGET, false, None, NVIDIA));
        assert_eq!(placement_cap_for(15 * GIB, false, None, VENDOR_INTEL), placement_cap_for(15 * GIB, false, None, NVIDIA));
        // An explicit PLACEMENT_CAP_PCT wins on every vendor.
        assert_eq!(placement_cap_for(16 * GIB, false, Some(90), VENDOR_AMD), 14 * GIB);
    }

    #[test]
    fn manual_emergency_purge_request_arms_once_and_drains_cleanly() {
        assert!(!super::take_manual_purge_request());
        super::request_emergency_purge();
        assert!(super::take_manual_purge_request());
        assert!(!super::take_manual_purge_request());
    }
}
