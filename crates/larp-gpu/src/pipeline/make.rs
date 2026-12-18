//! Host pipelines are made by workers, from the start on: every pipeline
//! the list of an earlier run names ([`listed`], `super::created`) and
//! every one the title creates is queued at once. Startup workers continue
//! until the queue drains ([`startup_active`]), with the count
//! across the top of the picture ([`progress`]). Translating a shader and
//! the host driver's compile take from milliseconds to seconds each, and
//! the title draws with any of its 84,000 pipelines with no word before:
//! made at the first draw, each held the title's thread for its making
//! (one run: 1,050 first uses in 19 minutes of driving, 809 made by
//! title threads).
//!
//! A draw or dispatch whose pipeline is still not made (a first run has no
//! list, and the title creates its second batch 23 s before its world)
//! asks for it ahead of the queue and waits ([`ready`]).
//!
//! A graphics pipeline made before any draw asked for it is released as
//! soon as it is made ([`Pending::make`]): what its making leaves is its
//! cached blob on disk (`super::blobs`), compiled if the host had none or
//! refused the one it had, and the first draw with it makes it again from
//! that blob, in milliseconds, on the thread that asks ([`claim`]). Kept
//! alive, each of the 95,000 held its own cache of the driver's code and
//! its SPIR-V in the host's memory for the whole run (11.7 GB resident in
//! one run, the size of the blobs on disk), for the few thousand a
//! session draws with.
//!
//! A compute pipeline is kept from its making on, as the title holds its
//! own: it creates each of its few thousand before its world. They are the
//! slowest to make again from a blob, a thread that dispatches with one not
//! made makes it itself, and a dispatch dropped meanwhile loses what later
//! passes and frames read ([`Pending::lasting`]).

use std::collections::{BTreeSet, HashSet, VecDeque};
use crate::FastMap as HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

mod dependencies;

use super::Shader;
use super::host::{GraphicsState, HostPipeline};

/// Startup preload priority tiers for graphics pipelines kept resident in RAM.
const TIER_NONE: u8 = 0;
/// Previously drawn in an earlier session (`drawn-pipelines.txt`), bake, or cull.
const TIER_DRAWN: u8 = 1;
/// Depth-only shadow casters (`graphics_no_depth` with `NumRenderTargets == 0`).
const TIER_NO_DEPTH_SHADOW: u8 = 2;
/// Remaining non-depth-tested graphics pipelines (lighting, post-FX, UI, decals).
const TIER_NO_DEPTH_OTHER: u8 = 3;

/// `LARP_PRELOAD_NO_DEPTH` policy for keeping non-async graphics pipelines
/// resident in RAM during startup to eliminate mid-gameplay draw stalls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PreloadNoDepthMode {
    /// Default on native Windows: preload previously drawn/bake/cull pipelines
    /// plus all `rts == 0` depth-only shadow-caster `graphics_no_depth` PSOs
    /// (~18k PSOs, ~15 s startup, ~600 MB RAM), stopping unseen preloads if
    /// RAM/commit headroom drops below the safety floor.
    Auto,
    /// Preload `drawn` + all `graphics_no_depth` (~73k PSOs, ~2 min startup)
    /// guarded by the 4 GiB RAM floor (`force` lowers floor to 1.5 GiB).
    All,
    /// Preload `drawn` + all `graphics_no_depth` down to an emergency 1.5 GiB floor.
    Force,
    /// Preload only previously drawn, bake, and cull pipelines (default on Wine).
    Drawn,
    /// Legacy behavior: only compute pipelines stay resident at startup.
    Off,
}

fn parse_preload_no_depth_mode(val: Option<&str>, on_wine: bool) -> PreloadNoDepthMode {
    let default = if on_wine {
        PreloadNoDepthMode::Drawn
    } else {
        PreloadNoDepthMode::Auto
    };
    let Some(raw) = val else {
        return default;
    };
    let s = raw.trim().to_ascii_lowercase();
    if s.is_empty() {
        return default;
    }
    match s.as_str() {
        "auto" | "1" | "on" | "true" | "yes" | "shadows" | "shadow" | "rts0" => {
            PreloadNoDepthMode::Auto
        }
        "all" => PreloadNoDepthMode::All,
        "force" => PreloadNoDepthMode::Force,
        "drawn" | "used" => PreloadNoDepthMode::Drawn,
        "0" | "off" | "false" | "no" => PreloadNoDepthMode::Off,
        _ => {
            tracing::warn!(
                value = raw,
                "LARP_PRELOAD_NO_DEPTH: unrecognized value (expected auto, shadows, all, force, drawn, or off); using default"
            );
            default
        }
    }
}

fn preload_no_depth_mode() -> PreloadNoDepthMode {
    static MODE: OnceLock<PreloadNoDepthMode> = OnceLock::new();
    *MODE.get_or_init(|| {
        let env = std::env::var("LARP_PRELOAD_NO_DEPTH").ok();
        let mode = parse_preload_no_depth_mode(env.as_deref(), crate::host::on_wine());
        tracing::info!(?mode, "pipelines: graphics_no_depth startup preload mode");
        mode
    })
}

/// Minimum free physical RAM and Windows commit headroom required to keep
/// unseen `graphics_no_depth` PSOs resident in RAM (4 GiB in `Auto`, 1.5 GiB
/// in `All`; `drawn`/bake/cull use 2 GiB in `Auto`/`Shadows`/`Drawn`).
const PRELOAD_UNSEEN_FLOOR_BYTES: u64 = 4 << 30;
const PRELOAD_DRAWN_FLOOR_BYTES: u64 = 2 << 30;
const PRELOAD_ALL_FLOOR_BYTES: u64 = 1536 << 20;

fn preload_floor_for(mode: PreloadNoDepthMode, tier: u8) -> Option<u64> {
    match (mode, tier) {
        (PreloadNoDepthMode::Off, _) | (_, TIER_NONE) => None,
        (PreloadNoDepthMode::Drawn, TIER_DRAWN) => Some(PRELOAD_DRAWN_FLOOR_BYTES),
        (PreloadNoDepthMode::Drawn, _) => None,
        (PreloadNoDepthMode::Auto, TIER_DRAWN) => Some(PRELOAD_DRAWN_FLOOR_BYTES),
        (PreloadNoDepthMode::Auto, TIER_NO_DEPTH_SHADOW) => Some(PRELOAD_UNSEEN_FLOOR_BYTES),
        (PreloadNoDepthMode::Auto, _) => None,
        (PreloadNoDepthMode::All, TIER_DRAWN) => Some(PRELOAD_DRAWN_FLOOR_BYTES),
        (PreloadNoDepthMode::All, TIER_NO_DEPTH_SHADOW | TIER_NO_DEPTH_OTHER) => {
            Some(PRELOAD_UNSEEN_FLOOR_BYTES)
        }
        (PreloadNoDepthMode::Force, TIER_DRAWN | TIER_NO_DEPTH_SHADOW | TIER_NO_DEPTH_OTHER) => {
            Some(PRELOAD_ALL_FLOOR_BYTES)
        }
        _ => None,
    }
}

fn headroom_allows_preload(headroom: Option<(u64, u64)>, floor: u64) -> bool {
    match headroom {
        Some((commit, phys)) => commit >= floor && phys >= floor,
        None => true,
    }
}

// Tequila's optional broader retention, with the same physical and commit
// safeguards as normal preloading. Quad variants are substantially more
// expensive, so only the explicit "all" mode includes them.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Retention { Default, Base, All }

fn retention(raw: &str) -> Retention {
    match raw.trim().to_ascii_lowercase().as_str() {
        "base" => Retention::Base,
        "all" | "1" | "on" => Retention::All,
        _ => Retention::Default,
    }
}

fn extra_retention(variant: bool) -> bool {
    static MODE: OnceLock<Retention> = OnceLock::new();
    let mode = *MODE.get_or_init(|| {
        retention(&crate::env_var("KEEP_GRAPHICS_PIPELINES").unwrap_or_default())
    });
    if mode == Retention::Default || (variant && mode != Retention::All) {
        return false;
    }
    static EXHAUSTED: AtomicBool = AtomicBool::new(false);
    if EXHAUSTED.load(Ordering::Relaxed) { return false; }
    if !avail_memory_headroom().is_some_and(|(commit, physical)| commit.min(physical) >= PRELOAD_UNSEEN_FLOOR_BYTES) {
        if !EXHAUSTED.swap(true, Ordering::Relaxed) {
            tracing::info!("pipelines: stopped extra graphics retention at the 4 GiB memory floor");
        }
        return false;
    }
    true
}

/// Universal mesh-stage pipeline residency policy (`LarpCity #2443` / `DAIRI_KEEP_MESH_PIPELINES`):
/// keeps non-variant mesh/amplification pipelines resident in RAM at startup so
/// driving into new city blocks does not stall 250–1,100 ms compiling mesh PSOs.
/// Auto-enabled on native Windows PCs with >= 32 GB RAM (`total_ram_gib >= 30`),
/// disabled by default on 16 GB PCs and Wine, and overrideable via `0`/`1`/`auto`.
fn keep_mesh_pipelines_for(raw: Option<&str>, total_ram_gib: Option<u64>, on_wine: bool) -> bool {
    let auto = !on_wine && total_ram_gib.is_some_and(|gb| gb >= 30);
    match raw.map(str::trim) {
        None | Some("") => auto,
        Some(v) if v.eq_ignore_ascii_case("auto") => auto,
        Some(v)
            if v.eq_ignore_ascii_case("1")
                || v.eq_ignore_ascii_case("on")
                || v.eq_ignore_ascii_case("true")
                || v.eq_ignore_ascii_case("yes") =>
        {
            true
        }
        Some(v)
            if v.eq_ignore_ascii_case("0")
                || v.eq_ignore_ascii_case("off")
                || v.eq_ignore_ascii_case("false")
                || v.eq_ignore_ascii_case("no") =>
        {
            false
        }
        Some(_) => auto,
    }
}

fn keep_mesh_pipelines() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let raw = crate::env_var("KEEP_MESH_PIPELINES").ok();
        let ram = total_ram_gib();
        let on = keep_mesh_pipelines_for(raw.as_deref(), ram, crate::host::on_wine());
        tracing::info!(
            on,
            ram_gib = ?ram,
            "pipelines: mesh-stage residency (DAIRI_KEEP_MESH_PIPELINES)"
        );
        on
    })
}

/// The share of the commit ceiling ([`compile_commit_ceiling`]) at which no
/// pipeline is kept ahead of its first ask (preloaded, mesh-stage or extra
/// retention), and the share it must fall under before they are again.
const RETAIN_STOP_PCT: u128 = 80;
const RETAIN_RESUME_PCT: u128 = 70;

/// Whether keeping pipelines ahead of their first ask stays stopped, from
/// whether it was and the process's private bytes against the ceiling.
fn retention_stopped_step(stopped: bool, private: u64, ceiling: u64) -> bool {
    if ceiling == 0 {
        return false;
    }
    let share = |pct: u128| ((u128::from(ceiling) * pct) / 100) as u64;
    if stopped { private >= share(RETAIN_RESUME_PCT) } else { private >= share(RETAIN_STOP_PCT) }
}

static RETAIN_CHECKS: AtomicU64 = AtomicU64::new(0);
static RETAIN_STOPPED: AtomicBool = AtomicBool::new(false);
/// Pipelines made without being kept because private bytes were near the
/// ceiling (the session summary's `pipelines_unkept_at_ceiling`).
static UNKEPT_AT_CEILING: AtomicU64 = AtomicU64::new(0);

pub(crate) fn unkept_at_ceiling() -> u64 {
    UNKEPT_AT_CEILING.load(Ordering::Relaxed)
}

/// Whether a pipeline may be kept ahead of its first ask: the process's
/// private bytes (sampled every 32nd ask) are under [`RETAIN_STOP_PCT`] of
/// the ceiling, or have fallen under [`RETAIN_RESUME_PCT`] since.
fn retention_under_ceiling() -> bool {
    const SAMPLE_STRIDE: u64 = 32;
    let was = RETAIN_STOPPED.load(Ordering::Relaxed);
    let stopped = if RETAIN_CHECKS.fetch_add(1, Ordering::Relaxed).is_multiple_of(SAMPLE_STRIDE) {
        let (private, ceiling) = (crate::host::private_commit(), compile_commit_ceiling());
        let now = retention_stopped_step(was, private, ceiling);
        if now != was && RETAIN_STOPPED.swap(now, Ordering::Relaxed) != now {
            tracing::info!(
                private_mb = private >> 20,
                ceiling_mb = ceiling >> 20,
                kept = kept_now(),
                stopped = now,
                "pipelines: keeping pipelines ahead of their first ask {} at the commit ceiling",
                if now { "stopped" } else { "resumed" }
            );
        }
        now
    } else {
        was
    };
    let stopped = stopped || crate::pressure::pressed();
    if stopped {
        UNKEPT_AT_CEILING.fetch_add(1, Ordering::Relaxed);
    }
    !stopped
}

fn retain_after_make(preload: bool, pressed: bool) -> bool {
    preload && !pressed
}

#[test]
fn pressure_arriving_during_driver_work_cancels_only_speculative_retention() {
    assert!(!retain_after_make(true, true));
    assert!(retain_after_make(true, false));
    assert!(!retain_after_make(false, false));
}

static MESH_RAM_CHECKS: AtomicU64 = AtomicU64::new(0);
static MESH_PAUSED: AtomicBool = AtomicBool::new(false);

const MESH_PAUSE_COMMIT_PCT: u128 = 88;
const MESH_RESUME_COMMIT_PCT: u128 = 78;
const MESH_PAUSE_HEADROOM_FLOOR_BYTES: u64 = PRELOAD_DRAWN_FLOOR_BYTES; // 2 GiB
const MESH_RESUME_HEADROOM_FLOOR_BYTES: u64 = 3 << 30; // 3 GiB

/// Evaluates mesh-stage residency hysteresis:
/// - Pauses retention when private commit hits `>= 88%` of `ceiling` or
///   available physical/commit headroom falls below `2 GiB`.
/// - Resumes retention once private commit drops below `78%` of `ceiling`
///   and available headroom recovers to `>= 3 GiB`.
fn mesh_retention_step(paused: bool, private_commit: u64, ceiling: u64, headroom: Option<(u64, u64)>) -> bool {
    if !paused {
        let priv_hot = ceiling > 0
            && private_commit >= ((u128::from(ceiling) * MESH_PAUSE_COMMIT_PCT) / 100) as u64;
        let low_headroom = !headroom_allows_preload(headroom, MESH_PAUSE_HEADROOM_FLOOR_BYTES);
        priv_hot || low_headroom
    } else {
        let priv_cool = ceiling == 0
            || private_commit < ((u128::from(ceiling) * MESH_RESUME_COMMIT_PCT) / 100) as u64;
        let headroom_ok = headroom_allows_preload(headroom, MESH_RESUME_HEADROOM_FLOOR_BYTES);
        !(priv_cool && headroom_ok)
    }
}

fn mesh_retention_allowed() -> bool {
    if !keep_mesh_pipelines() {
        return false;
    }
    const SAMPLE_STRIDE: u64 = 32;
    let was_paused = MESH_PAUSED.load(Ordering::Relaxed);
    if MESH_RAM_CHECKS.fetch_add(1, Ordering::Relaxed).is_multiple_of(SAMPLE_STRIDE) {
        let ceiling = compile_commit_ceiling();
        let private_commit = crate::host::private_commit();
        let headroom = avail_memory_headroom();
        let now_paused = mesh_retention_step(was_paused, private_commit, ceiling, headroom);
        if now_paused != was_paused {
            let prev = MESH_PAUSED.swap(now_paused, Ordering::Relaxed);
            if prev != now_paused {
                let (avail_commit_mb, avail_phys_mb) = headroom.map_or((0, 0), |(c, p)| (c >> 20, p >> 20));
                if now_paused {
                    tracing::info!(
                        private_mb = private_commit >> 20,
                        ceiling_mb = ceiling >> 20,
                        avail_commit_mb,
                        avail_phys_mb,
                        "pipelines: paused mesh-stage residency at memory safety floor; will auto-resume when headroom recovers"
                    );
                } else {
                    tracing::info!(
                        private_mb = private_commit >> 20,
                        ceiling_mb = ceiling >> 20,
                        avail_commit_mb,
                        avail_phys_mb,
                        "pipelines: resumed mesh-stage residency after memory headroom recovered"
                    );
                }
            }
        }
        return !now_paused;
    }
    !was_paused
}

static PRELOAD_RAM_CHECKS: AtomicU64 = AtomicU64::new(0);
static PRELOAD_UNSEEN_EXHAUSTED: AtomicBool = AtomicBool::new(false);
static PRELOAD_DRAWN_EXHAUSTED: AtomicBool = AtomicBool::new(false);
static PRELOAD_RAM_SKIPPED: AtomicU64 = AtomicU64::new(0);

fn preload_allowed_for(tier: u8) -> bool {
    let mode = preload_no_depth_mode();
    let Some(floor) = preload_floor_for(mode, tier) else {
        return false;
    };
    let exhausted = if tier == TIER_DRAWN {
        &PRELOAD_DRAWN_EXHAUSTED
    } else {
        &PRELOAD_UNSEEN_EXHAUSTED
    };
    if exhausted.load(Ordering::Relaxed) {
        PRELOAD_RAM_SKIPPED.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    const SAMPLE_STRIDE: u64 = 32;
    if PRELOAD_RAM_CHECKS.fetch_add(1, Ordering::Relaxed).is_multiple_of(SAMPLE_STRIDE) {
        let headroom = avail_memory_headroom();
        if !headroom_allows_preload(headroom, floor) {
            if !exhausted.swap(true, Ordering::Relaxed) {
                let (commit_mb, phys_mb) = headroom.map_or((0, 0), |(c, p)| (c >> 20, p >> 20));
                tracing::info!(
                    tier,
                    floor_mb = floor >> 20,
                    avail_commit_mb = commit_mb,
                    avail_phys_mb = phys_mb,
                    "pipelines: RAM headroom reached preload safety floor; remaining unseen graphics_no_depth PSOs will load on demand"
                );
            }
            PRELOAD_RAM_SKIPPED.fetch_add(1, Ordering::Relaxed);
            return false;
        }
    }
    true
}

/// What a host pipeline is made from, and the host pipeline once made.
pub(crate) struct Pending {
    shaders: Vec<Arc<Shader>>,
    pub(crate) graphics: Option<Box<GraphicsState>>,
    queue_state: AtomicU8,
    warm_candidate: AtomicBool,
    /// Startup preload tier ([`TIER_NONE`]..=[`TIER_NO_DEPTH_OTHER`]).
    preload_tier: AtomicU8,
    made: OnceLock<Option<HostPipeline>>,
    /// What identifies it across runs (shader containers and state).
    key: String,
    /// The frame a draw or dispatch first asked for it in ([`first_ask`]).
    asked: AtomicU64,
    /// It was made with nothing asking for it and released
    /// ([`Pending::make`]): the title's creation of it queues it no more
    /// ([`queue`]), the first draw or dispatch with it does.
    warmed: AtomicBool,
    /// Draws and dispatches dropped while it was being made: how many, the
    /// first and the last frame ([`note_dropped`]).
    #[cfg(feature = "diagnostics")]
    dropped: Mutex<Option<(u64, u64, u64)>>,
    /// The quad mask variant of this one's pipeline ([`Pending::quad_of`]),
    /// made with its graphics state.
    base: Option<Arc<Pending>>,
}

// SAFETY: D3D12 objects are free-threaded; the graphics state (whose input
// elements point into its own names) is only read after creation.
unsafe impl Send for Pending {}
// SAFETY: as above.
unsafe impl Sync for Pending {}

impl Pending {
    #[cfg(test)]
    pub(super) fn fixture(host: HostPipeline) -> Self {
        let pending = Self::new(Vec::new(), None);
        assert!(pending.made.set(Some(host)).is_ok());
        pending
    }

    pub(crate) fn new(shaders: Vec<Arc<Shader>>, graphics: Option<Box<GraphicsState>>) -> Pending {
        Self::new_keyed(shaders, graphics, None)
    }

    fn new_keyed(shaders: Vec<Arc<Shader>>, graphics: Option<Box<GraphicsState>>, key: Option<String>) -> Pending {
        let key = key.unwrap_or_else(|| key_of(shaders.iter().map(|s| (s.stage, s.hash.as_str())), graphics.as_deref()));
        let is_compute = matches!(shaders.as_slice(), [only] if only.stage == "compute");
        let tier = if is_compute {
            TIER_NONE
        } else if shaders
            .iter()
            .any(|s| s.cull || crate::draw::BAKE_PIXEL_SHADERS.contains(&s.hash.as_str()))
        {
            TIER_DRAWN
        } else if graphics
            .as_deref()
            .is_some_and(GraphicsState::is_depth_tested_geometry)
        {
            TIER_NONE
        } else if graphics
            .as_deref()
            .is_some_and(|g| g.targets.NumRenderTargets == 0)
        {
            TIER_NO_DEPTH_SHADOW
        } else {
            TIER_NO_DEPTH_OTHER
        };
        Pending {
            shaders,
            graphics,
            queue_state: AtomicU8::new(NOT_QUEUED),
            warm_candidate: AtomicBool::new(false),
            preload_tier: AtomicU8::new(tier),
            made: OnceLock::new(),
            key,
            asked: AtomicU64::new(u64::MAX),
            warmed: AtomicBool::new(false),
            #[cfg(feature = "diagnostics")]
            dropped: Mutex::new(None),
            base: None,
        }
    }

    /// What the quad mask variant of `base`'s host pipeline is made from
    /// (`super::quad_pipeline`): the same shaders and graphics state, and a key
    /// of its own.
    pub(crate) fn quad_of(base: &Arc<Pending>) -> Pending {
        Pending {
            shaders: base.shaders.clone(),
            graphics: None,
            queue_state: AtomicU8::new(NOT_QUEUED),
            warm_candidate: AtomicBool::new(false),
            preload_tier: AtomicU8::new(TIER_NONE),
            made: OnceLock::new(),
            key: quad_key(&base.key),
            asked: AtomicU64::new(u64::MAX),
            warmed: AtomicBool::new(false),
            #[cfg(feature = "diagnostics")]
            dropped: Mutex::new(None),
            base: Some(base.clone()),
        }
    }

    fn preload_tier(&self) -> u8 {
        self.preload_tier.load(Ordering::Relaxed)
    }

    fn mark_preload_drawn(&self) {
        if !self.computes() {
            self.preload_tier.store(TIER_DRAWN, Ordering::Relaxed);
        }
    }

    fn is_mesh_pipeline(&self) -> bool {
        self.shaders
            .iter()
            .any(|s| s.stage == "mesh" || s.stage == "amplification")
    }

    fn should_preload_keep(&self) -> bool {
        if self.computes() {
            return false;
        }
        let tier = self.preload_tier();
        let wanted = (tier != TIER_NONE && preload_allowed_for(tier))
            || (self.base.is_none() && self.is_mesh_pipeline() && mesh_retention_allowed())
            || (self.asked.load(Ordering::Relaxed) == u64::MAX && extra_retention(self.base.is_some()));
        // Each reason keeps a pipeline nothing may ask for this session; a
        // kept pipeline is never released (draws hold it unbounded), so none
        // is kept near the commit ceiling: it is made for its blob only.
        wanted && retention_under_ceiling()
    }

    /// What identifies it across runs ([`key_of`]).
    pub(crate) fn key(&self) -> &str {
        &self.key
    }

    /// Makes the host pipeline, and keeps it if it is a compute pipeline,
    /// if a draw has asked for it or if it cannot be made (which is kept
    /// as the answer); a graphics pipeline nothing has asked for is
    /// released, its blob on disk, and stands as not queued again. That
    /// choice is made under the queue's lock, where a first ask queues it
    /// ([`start`]): an ask before the choice is seen by it, and one after
    /// finds the pipeline not queued.
    fn make(&self) {
        if self.made.get().is_some() {
            return;
        }
        let host = || match &self.base {
            None => HostPipeline::new(&self.shaders, self.graphics.as_deref(), false),
            Some(base) => {
                let made = HostPipeline::new(&self.shaders, base.graphics.as_deref(), true);
                if let Some(p) = &made {
                    tracing::debug!(shaders = ?self.shaders, pixel_stage_added = p.quad_stage, "quad mask variant: made");
                    #[cfg(feature = "diagnostics")]
                    crate::draw::quad_variant_made(p.quad_stage);
                }
                made
            }
        };
        // A graphics pipeline nothing has asked for is made only for its
        // blob (released below), so not at all when its blob is there
        // already (`super::blobs::unless_on_disk` or `super::manifest`): at a
        // start after the first, the listed ones with a blob on disk are passed
        // over undescribed (no shader translation, no root signature).
        // Non-async (`graphics_no_depth`, bake, cull) and previously drawn
        // pipelines bypass warming (`keep_preload`) so their host PSOs are
        // loaded from disk blobs into RAM at startup, eliminating multi-second
        // mid-gameplay draw-thread stalls.
        let keep_preload = self.should_preload_keep();
        let is_compute = self.computes();
        let warming = !is_compute && !keep_preload && self.asked.load(Ordering::Relaxed) == u64::MAX;
        let expected = if warming { super::manifest::expected(&self.key) } else { None };
        let decision = super::manifest::warm_decision(
            super::manifest::mode(),
            warming,
            expected.is_some(),
            expected.as_deref().is_some_and(super::blobs::on_disk),
        );
        let skip = decision == super::manifest::Warm::Skip;
        let warmed = warm_or_make(
            skip,
            || {
                forget_described();
                let (made, passed) = super::blobs::unless_on_disk(warming, host);
                let name = super::blobs::take_last_name();
                let checked = match (decision, expected.as_deref()) {
                    (super::manifest::Warm::Verify, Some(expected)) => {
                        super::manifest::verified(&self.key, expected, name.as_deref())
                    }
                    _ => true,
                };
                // Only graphics and mesh pipelines can ever use a manifest entry.
                if !is_compute && (made.is_some() || passed) {
                    super::manifest::note(&self.key, name, super::samplers::take_run_own());
                } else if !checked {
                    super::manifest::forget(&self.key);
                }
                (made, passed)
            },
            || self.release_if_unasked(),
            || {
                forget_described();
                let made = host();
                if made.is_some() {
                    let name = super::blobs::take_last_name();
                    super::manifest::note(&self.key, name, super::samplers::take_run_own());
                }
                made
            },
        );
        let (passed_over, skipped) = passed_over_counted(skip, warmed.is_none());
        if passed_over {
            super::blobs::PASSED_OVER.fetch_add(1, Ordering::Relaxed);
        }
        if skipped {
            super::manifest::SKIPPED.fetch_add(1, Ordering::Relaxed);
        }
        let Some(made) = warmed else {
            notify_done();
            return;
        };
        let compute = made.is_some() && is_compute;
        // The driver can finish after the pressure transition. Recheck
        // before publishing an unasked PSO. Once published, peek/ready
        // borrow the immutable OnceLock and eviction would invalidate draws.
        let keep_preload = retain_after_make(keep_preload, crate::pressure::pressed());
        let keep = made.is_none() || compute || keep_preload || {
            let _queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            let asked = self.asked.load(Ordering::Relaxed) != u64::MAX;
            if !asked {
                self.warmed.store(true, Ordering::Relaxed);
                self.queue_state.store(NOT_QUEUED, Ordering::Relaxed);
            }
            asked
        };
        if keep {
            let kept = if compute {
                &KEPT_COMPUTE
            } else if keep_preload && self.asked.load(Ordering::Relaxed) == u64::MAX {
                &KEPT_PRELOADED
            } else {
                &KEPT_FOR_DRAWS
            };
            kept.fetch_add(u64::from(made.is_some()), Ordering::Relaxed);
            let _ = self.made.set(made);
            // Full fence before reading `DONE_WAITERS` in `notify_done` so a waiter
            // that increments `DONE_WAITERS` before re-checking `self.made.get()`
            // can never miss a wakeup.
            std::sync::atomic::fence(Ordering::SeqCst);
        } else {
            RELEASED.fetch_add(1, Ordering::Relaxed);
            drop(made);
        }
        notify_done();
        #[cfg(feature = "diagnostics")]
        if let Some((count, first, last)) = self.dropped.lock().unwrap_or_else(|e| e.into_inner()).take() {
            tracing::debug!(
                count,
                first,
                last,
                shaders = %self.named(),
                "pipeline: made after draws or dispatches with it were dropped while it was being made"
            );
        }
    }

    /// Whether it is a compute pipeline.
    fn computes(&self) -> bool {
        matches!(self.shaders.as_slice(), [only] if only.stage == "compute")
    }

    /// Releases a passed-over warming pipeline if no draw asked for it
    /// meanwhile; returns `true` when released.
    fn release_if_unasked(&self) -> bool {
        let _queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        let asked = self.asked.load(Ordering::Relaxed) != u64::MAX;
        if !asked {
            self.warmed.store(true, Ordering::Relaxed);
            self.queue_state.store(NOT_QUEUED, Ordering::Relaxed);
        }
        !asked
    }

    /// What the host driver compiles for it, one key per shader ([`Queue::pop`]):
    /// the shared container (never freed), and the low bit for a quad mask
    /// variant's pixel stage, which is a program of its own.
    fn stage_keys(&self) -> impl Iterator<Item = usize> + '_ {
        let quad = self.base.is_some();
        self.shaders
            .iter()
            .map(move |s| Arc::as_ptr(s) as usize | usize::from(quad && s.stage == "pixel"))
    }

    /// Whether what a draw or dispatch with it would have written can be
    /// lost for good when it is dropped ([`wait_lasting`]): a dispatch's
    /// results are read by later passes and frames, and the title's
    /// decoration bake draws its characters' skin once, while it loads.
    fn lasting(&self) -> bool {
        self.computes()
            || self.shaders.iter().any(|s| crate::draw::BAKE_PIXEL_SHADERS.contains(&s.hash.as_str()))
    }

    /// Graphics state of this pipeline, following `base` for quad-mask
    /// variants whose state lives on the base pipeline.
    fn graphics_state(&self) -> Option<&GraphicsState> {
        self.graphics
            .as_deref()
            .or_else(|| self.base.as_deref().and_then(|b| b.graphics.as_deref()))
    }

    /// Whether this pipeline is a non-lasting depth-tested world geometry,
    /// depth-only/shadow, or quad-mask geometry pipeline that can compile
    /// asynchronously without stalling the frame.
    fn is_async_geometry(&self) -> bool {
        !self.lasting()
            && self
                .graphics_state()
                .is_some_and(GraphicsState::is_depth_tested_geometry)
    }

    /// Its shaders with the title's names for them, from their containers
    /// (diagnostics).
    #[cfg(feature = "diagnostics")]
    fn named(&self) -> String {
        let named: Vec<String> = self
            .shaders
            .iter()
            .map(|s| format!("{} {} {}", s.stage, s.hash, entry_name(&s.container).unwrap_or("?")))
            .collect();
        named.join(", ")
    }
}

/// What identifies a title pipeline across runs: its shaders, by stage and
/// container hash, and all its graphics state holds.
pub(crate) fn key_of<'a>(shaders: impl Iterator<Item = (&'a str, &'a str)>, graphics: Option<&GraphicsState>) -> String {
    let mut key = blake3::Hasher::new();
    for (stage, hash) in shaders {
        key.update(stage.as_bytes());
        key.update(hash.as_bytes());
    }
    key.update(graphics.map(GraphicsState::describe).unwrap_or_default().as_bytes());
    key.finalize().to_hex()[..32].to_owned()
}

/// The host pipeline [`Pending::make`] ends with for a pipeline, or `None`
/// if it was passed over for its blob and released ([`Pending::release_if_unasked`]).
fn warm_or_make<P>(
    skip: bool,
    describe: impl FnOnce() -> (Option<P>, bool),
    release: impl FnOnce() -> bool,
    make: impl FnOnce() -> Option<P>,
) -> Option<Option<P>> {
    let (made, passed) = if skip { (None, true) } else { describe() };
    if passed {
        if release() {
            return None;
        }
        return Some(make());
    }
    Some(made)
}

/// Which counters a pipeline [`warm_or_make`] passed over adds to:
/// `super::blobs::PASSED_OVER`, and `super::manifest::SKIPPED` when the warm
/// manifest passed it over (`skip`). Neither unless it was `released`.
fn passed_over_counted(skip: bool, released: bool) -> (bool, bool) {
    (released, released && skip)
}

/// Forgets what this thread's last description left for the warm manifest
/// before [`Pending::make`] describes a pipeline.
fn forget_described() {
    let _ = super::blobs::take_last_name();
    let _ = super::samplers::take_run_own();
}

/// The title's name of a shader (`PS_<name>_<hash>_Wrapped`), as its
/// container holds it (diagnostics).
#[cfg(feature = "diagnostics")]
fn entry_name(container: &[u8]) -> Option<&str> {
    const END: &[u8] = b"_Wrapped";
    let end = container.windows(END.len()).position(|w| w == END)? + END.len();
    let start = container[..end]
        .iter()
        .rposition(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))
        .map_or(0, |i| i + 1);
    std::str::from_utf8(&container[start..end]).ok()
}

/// A draw or dispatch with `p` was dropped while it was being made
/// (diagnostics): its first such drop is said at once, with the shaders'
/// names; how many there were, and in which frames, when it is made. (The
/// frame lines' counts of drops by reason cover one second in five.)
#[cfg(feature = "diagnostics")]
pub(crate) fn note_dropped(p: &Pending) {
    let frame = crate::frame::current();
    let mut dropped = p.dropped.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((count, _, last)) = dropped.as_mut() {
        *count += 1;
        *last = frame;
        return;
    }
    *dropped = Some((1, frame, frame));
    drop(dropped);
    tracing::debug!(
        frame,
        lasting = p.lasting(),
        shaders = %p.named(),
        "pipeline: a draw or dispatch dropped while it is being made (the first with this pipeline)"
    );
}

/// Why a pipeline has no host pipeline (diagnostics): its shaders that do
/// not translate, else "refused" or "being made"; `None` if it has one.
#[cfg(feature = "diagnostics")]
pub(crate) fn missing(p: &Pending) -> Option<String> {
    match p.made.get() {
        Some(Some(_)) => None,
        None => Some("being made".into()),
        Some(None) => {
            let failed: Vec<String> = p
                .shaders
                .iter()
                .filter(|s| matches!(s.translated.get(), Some(None)))
                .map(|s| format!("{} {}", s.stage, s.hash))
                .collect();
            Some(if failed.is_empty() {
                format!("refused {:?}", p.shaders)
            } else {
                failed.join(" + ")
            })
        }
    }
}

/// Graphics pipelines kept for the draws that asked for them, graphics
/// pipelines preloaded into RAM at startup (`graphics_no_depth` + previously
/// drawn), compute pipelines (all kept), and the graphics pipelines released
/// as soon as made because nothing had asked ([`Pending::make`]).
static KEPT_FOR_DRAWS: AtomicU64 = AtomicU64::new(0);
static KEPT_PRELOADED: AtomicU64 = AtomicU64::new(0);
static KEPT_COMPUTE: AtomicU64 = AtomicU64::new(0);
static RELEASED: AtomicU64 = AtomicU64::new(0);

/// Host pipelines kept now: for draws, preloaded and compute.
pub(crate) fn kept_now() -> u64 {
    [&KEPT_FOR_DRAWS, &KEPT_PRELOADED, &KEPT_COMPUTE].iter().map(|n| n.load(Ordering::Relaxed)).sum()
}

/// Signalled whenever a worker has made a pipeline.
static DONE: (Mutex<()>, Condvar) = (Mutex::new(()), Condvar::new());
/// Active waiters sleeping on [`DONE`], updated with `SeqCst` so
/// [`notify_done`] skips locking [`DONE`] when 0 without losing a wakeup (`#4037`).
static DONE_WAITERS: AtomicUsize = AtomicUsize::new(0);

struct DoneWaiter;
impl DoneWaiter {
    fn enter() -> Self {
        DONE_WAITERS.fetch_add(1, Ordering::SeqCst);
        Self
    }
}
impl Drop for DoneWaiter {
    fn drop(&mut self) {
        DONE_WAITERS.fetch_sub(1, Ordering::SeqCst);
    }
}

fn notify_done() {
    if DONE_WAITERS.load(Ordering::SeqCst) != 0 {
        let (lock, done) = &DONE;
        let _held = lock.lock().unwrap_or_else(|e| e.into_inner());
        done.notify_all();
    }
}

/// Waiting allowed per title frame, over all threads.
const WAIT_BUDGET: Duration = Duration::from_millis(500);

/// Pipelines queued and not made yet.
static WAITING: AtomicU64 = AtomicU64::new(0);

/// Pipelines queued and not made yet (for the frame line).
pub(crate) fn waiting() -> u64 {
    WAITING.load(Ordering::Relaxed)
}

/// Non-blocking peek: returns the host pipeline only if already compiled,
/// without queuing, waiting, or advancing drop/quad tracking.
pub(crate) fn peek(p: &Arc<Pending>) -> Option<&HostPipeline> {
    p.made.get().and_then(Option::as_ref)
}

/// The host pipeline if it is made (or is made within the frame's budget);
/// queues it on first use.
pub(crate) fn ready(p: &Arc<Pending>) -> Option<&HostPipeline> {
    if let Some(made) = p.made.get() {
        if p.asked.load(Ordering::Relaxed) == u64::MAX {
            let frame = crate::frame::current();
            if p.asked.compare_exchange(u64::MAX, frame, Ordering::Relaxed, Ordering::Relaxed).is_ok() {
                if !p.computes() {
                    super::created::note_drawn(&p.key);
                }
                if let Some(base) = &p.base {
                    // The next start makes the variant with its pipeline ([`listed`]).
                    super::created::note_quad(&base.key);
                }
            }
        }
        return made.as_ref();
    }
    let frame = crate::frame::current();
    if p.asked.load(Ordering::Relaxed) == u64::MAX
        && p.asked.compare_exchange(u64::MAX, frame, Ordering::Relaxed, Ordering::Relaxed).is_ok()
    {
        if !p.computes() {
            super::created::note_drawn(&p.key);
        }
        if let Some(base) = &p.base {
            // The next start makes the variant with its pipeline ([`listed`]).
            super::created::note_quad(&base.key);
        }
    }
    start(p, REQUESTED);
    if p.shaders.iter().any(|shader| shader.cull) {
        wait_for(p, frame);
    } else if waits_for_all() {
        // Non-lasting quad mask variants seamlessly fall back to their base
        // pipeline (`draw::State::quad_pipeline`) while workers finish building
        // them (#1640), eliminating multi-second title-thread stalls.
        let skip_quad = p.base.is_some() && !p.lasting() && !quad_variant_waits();
        if !skip_quad && (!p.is_async_geometry() || wait_all_graphics()) {
            wait_for(p, frame);
        }
    } else {
        wait(p, frame);
        if p.made.get().is_none() && p.lasting() && p.asked.load(Ordering::Relaxed) == frame {
            wait_lasting(p, frame);
        }
    }
    p.made.get()?.as_ref()
}

/// `LARP_WAIT_PIPELINES=1` forces synchronous waits even on depth-tested world
/// geometry and shadow PSOs (useful for deterministic benchmarks or debugging).
fn wait_all_graphics() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("LARP_WAIT_PIPELINES").is_some_and(|v| v == "1"))
}

/// `LARP_QUAD_VARIANT_WAIT=1` restores synchronous waiting on non-lasting quad
/// mask PSO variants (#1640). Off by default so draws fall back to the base PSO
/// while background workers compile unseen variants.
fn quad_variant_waits() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = std::env::var_os("LARP_QUAD_VARIANT_WAIT").is_some_and(|v| v == "1");
        if on {
            tracing::info!("pipelines: draws wait for their quad mask variant being made (LARP_QUAD_VARIANT_WAIT)");
        }
        on
    })
}

/// Whether a draw or dispatch whose pipeline is being made waits for it,
/// however long that takes: nothing is dropped for a pipeline that is
/// being made. On where the title's watchdog can be fed
/// ([`feed_watchdog_at`]: this build of the title); otherwise the frame's
/// budget ([`wait`]) and the waits past it ([`wait_lasting`]).
///
/// Two cold runs dropped the first frames of work the title
/// sets up once and then carries from frame to frame (hair strands, the
/// sky's and the lights' caches), and stayed wrong minutes after every
/// pipeline was made (hair broken, the scene darker); a warm run,
/// same build, dropped almost nothing and was right. A warm run's late
/// pipeline is rare (18 first drops in all of it) and costs one load or
/// compile (a tenth of a second mostly; graphics ones are made on the
/// waiting thread), so it is waited for too.
fn waits_for_all() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = HEARTBEAT.load(Ordering::Relaxed) != 0;
        tracing::info!(
            on,
            "pipelines: draws and dispatches wait for every pipeline being made, however long (where the title's \
             watchdog is fed)"
        );
        on
    })
}

/// The title's watchdog heartbeat (0: not known for this build).
static HEARTBEAT: AtomicUsize = AtomicUsize::new(0);

/// The title's watchdog heartbeat is at `at` (`larp_loader::watchdog_heartbeat`).
pub(crate) fn feed_watchdog_at(at: usize) {
    HEARTBEAT.store(at, Ordering::Relaxed);
    feeder();
}

/// Whether the watchdog is fed for the whole run and not only while a title
/// thread waits for a pipeline: with GPU-based validation on
/// (`LARP_D3D12_GBV` with the debug layer; `crate::host`). Validation
/// patches every shader, a pipeline's first use then takes a third of a
/// second to a second with no title thread in [`wait_for`], and the
/// world's first frame outlasts the watchdog's 30 seconds (one run
/// was ended by the watchdog). A frame's time under validation
/// says nothing the watchdog should judge.
fn feeds_always() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var_os("LARP_D3D12_DEBUG").is_some()
            && std::env::var_os("LARP_D3D12_GBV").is_some()
    })
}

/// Title threads waiting in [`wait_for`] now.
static IN_WAIT: AtomicU64 = AtomicU64::new(0);

/// A stretch of time in which title threads waited for pipelines
/// ([`wait_for`]), from the first wait to the last one's end with less
/// than a second between waits.
struct Episode {
    began: Instant,
    frame: u64,
    /// Library loads and compiles so far when it began, and those made by
    /// title threads ([`MADE_HERE`]).
    made: u64,
    here: u64,
    waits: u64,
    longest: Duration,
    /// When the last wait ended (`None` while one is under way).
    ended: Option<Instant>,
    /// When it was last said while under way ([`tell_episode`]).
    told: Option<Instant>,
}

static EPISODE: Mutex<Option<Episode>> = Mutex::new(None);

/// Library loads and compiles so far.
fn made_so_far() -> u64 {
    super::blobs::MADE.load(Ordering::Relaxed) + super::blobs::LOADED.load(Ordering::Relaxed)
}

/// Episodes under a second, and their milliseconds (said in the
/// "host pipelines: all made" line).
static SHORT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Waits for `p` until it is made: on this thread if no worker has taken
/// it, else until the worker is done. The watchdog is fed meanwhile
/// ([`feeder`]).
///
/// A compute pipeline is made here too, not put at the front of the queue
/// for a worker: in one cold run a thread that waited hid the title's next
/// dispatch, so one pipeline was made at a time (240 compute
/// pipelines, one or two in flight, 7 of the 8 workers idle). With every
/// pipeline queued at creation ([`created`]) the workers are all busy, and
/// a pipeline put at the front waited for one of them to come free; made
/// here, the title's next need is a compiler of its own beside the
/// workers. (The budgeted waits leave compute to the workers: a compile
/// can take many seconds, and those waits can end.)
fn wait_for(p: &Arc<Pending>, frame: u64) {
    let _zone = larp_tracy::zone!("pipeline: wait until made");
    feeder();
    if IN_WAIT.fetch_add(1, Ordering::Relaxed) == 0 {
        let mut episode = EPISODE.lock().unwrap_or_else(|e| e.into_inner());
        match episode.as_mut() {
            Some(e) => e.ended = None,
            None => {
                *episode = Some(Episode {
                    began: Instant::now(),
                    frame,
                    made: made_so_far(),
                    here: MADE_HERE.load(Ordering::Relaxed),
                    waits: 0,
                    longest: Duration::ZERO,
                    ended: None,
                    told: None,
                })
            }
        }
    }
    let started = Instant::now();
    let made_here_flag = claim(p);
    if made_here_flag {
        let _noted = crate::stall::doing(crate::stall::Doing::PipelineMake, frame);
        make_here(p);
    } else if p.made.get().is_none() {
        let _noted = crate::stall::doing(crate::stall::Doing::PipelineWait, frame);
        let _waiter = DoneWaiter::enter();
        let (lock, done) = &DONE;
        let mut held = lock.lock().unwrap_or_else(|e| e.into_inner());
        let mut said = Duration::from_secs(60);
        while p.made.get().is_none() {
            held = done.wait_timeout(held, Duration::from_secs(1)).unwrap_or_else(|e| e.into_inner()).0;
            if started.elapsed() >= said {
                said *= 2;
                tracing::warn!(
                    s = started.elapsed().as_secs(),
                    being_made = waiting(),
                    shaders = ?p.shaders,
                    "pipeline: a draw or dispatch is still waiting for it"
                );
            }
        }
    }
    let waited = started.elapsed();
    crate::framehistory::waited(waited);
    crate::host::note_hitch_us(crate::host::HITCH_PSO_WAIT, waited.as_micros() as u64);
    if waited >= Duration::from_millis(50) {
        let kind = if p.computes() {
            "compute"
        } else if p.lasting() {
            "bake"
        } else if p
            .graphics_state()
            .is_some_and(GraphicsState::is_depth_tested_geometry)
        {
            "graphics_depth"
        } else {
            "graphics_no_depth"
        };
        let rts = p
            .graphics_state()
            .map_or(0, |g| g.targets.NumRenderTargets);
        tracing::info!(
            ms = waited.as_millis() as u64,
            kind,
            rts,
            made_here = made_here_flag,
            frame,
            being_made = waiting(),
            shaders = ?p.shaders,
            "pipeline: stall on draw/dispatch"
        );
    }
    let mut episode = EPISODE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(e) = episode.as_mut() {
        e.waits += 1;
        e.longest = e.longest.max(waited);
        if IN_WAIT.fetch_sub(1, Ordering::Relaxed) == 1 {
            e.ended = Some(Instant::now());
        }
    } else {
        IN_WAIT.fetch_sub(1, Ordering::Relaxed);
    }
}

/// Ends the episode if no wait is under way and the last ended a second
/// ago or more: said in a line if it took a second or more.
fn end_episode() {
    let mut episode = EPISODE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(e) = episode.as_ref() else { return };
    let Some(ended) = e.ended else { return };
    if IN_WAIT.load(Ordering::Relaxed) != 0 || ended.elapsed() < Duration::from_secs(1) {
        return;
    }
    let took = ended.duration_since(e.began);
    if took >= Duration::from_secs(1) {
        tracing::debug!(
            frames_begun_meanwhile = crate::frame::current().saturating_sub(e.frame),
            first_frame = e.frame,
            s = format_args!("{:.1}", took.as_secs_f64()),
            pipelines_made_meanwhile = made_so_far().saturating_sub(e.made),
            made_by_title_threads = MADE_HERE.load(Ordering::Relaxed).saturating_sub(e.here),
            waits = e.waits,
            longest_s = format_args!("{:.1}", e.longest.as_secs_f64()),
            still_being_made = waiting(),
            "pipelines: title threads waited for pipelines being made"
        );
    } else {
        SHORT[0].fetch_add(1, Ordering::Relaxed);
        SHORT[1].fetch_add(took.as_millis() as u64, Ordering::Relaxed);
    }
    *episode = None;
}

/// Says an episode under way every 30 s (its end is said by
/// [`end_episode`]; in one run it never ended, and no single wait reached
/// the minute that [`wait_for`] warns at): how long so far, the pipelines
/// made meanwhile (by anyone: loaded or compiled), and who is making what.
fn tell_episode() {
    const EVERY: Duration = Duration::from_secs(30);
    let mut episode = EPISODE.lock().unwrap_or_else(|e| e.into_inner());
    let Some(e) = episode.as_mut() else { return };
    if e.told.unwrap_or(e.began).elapsed() < EVERY {
        return;
    }
    e.told = Some(Instant::now());
    let workers = WORKERS.load(Ordering::Relaxed);
    let busy = BUSY.load(Ordering::Relaxed);
    tracing::debug!(
        s = e.began.elapsed().as_secs(),
        first_frame = e.frame,
        frames_begun_meanwhile = crate::frame::current().saturating_sub(e.frame),
        pipelines_made_meanwhile = made_so_far().saturating_sub(e.made),
        made_by_title_threads = MADE_HERE.load(Ordering::Relaxed).saturating_sub(e.here),
        waits_ended = e.waits,
        title_threads_waiting = IN_WAIT.load(Ordering::Relaxed),
        title_threads_making = HERE_NOW.load(Ordering::Relaxed),
        workers_making = busy,
        workers_idle = workers.saturating_sub(busy),
        being_made = waiting(),
        "pipelines: title threads are waiting for pipelines being made (every 30 s while it lasts)"
    );
}

/// Starts, once, the thread that feeds the title's watchdog twice a second
/// while pipelines are queued or being made ([`WAITING`]) or a title thread
/// waits for one, or all the time ([`feeds_always`]) (its heartbeat changes,
/// as when the title advances: the watchdog ends the title after 30 seconds
/// without a change), and ends the wait episodes ([`end_episode`]).
///
/// While the queue is not empty, and not only while a title thread waits
/// in here: at its start the title maps its memory pool for some hundred
/// frames' worth of time without ending a frame, in no call of ours, and
/// that stretch grows with what the workers compile beside it (2.3 s with
/// every pipeline loaded from its blob in one run; with the blobs refused
/// and compiled anew, 88 s in another, and three more were ended by
/// the watchdog 30 s into it with no wait of ours under way).
fn feeder() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let spawned = std::thread::Builder::new().name("larp-watchdog-feed".into()).spawn(|| {
            let mut fed = false;
            loop {
                std::thread::sleep(Duration::from_millis(500));
                let at = HEARTBEAT.load(Ordering::Relaxed);
                if at != 0
                    && (WAITING.load(Ordering::Relaxed) != 0
                        || IN_WAIT.load(Ordering::Relaxed) != 0
                        || AT_PHASES.load(Ordering::Relaxed)
                        || feeds_always())
                {
                    // SAFETY: the heartbeat of this build of the title
                    // (`larp_loader::watchdog_heartbeat`), an aligned
                    // 8-byte value in its mapped data; the title only
                    // stores times there and compares them.
                    unsafe { (*(at as *const AtomicU64)).fetch_add(1, Ordering::Relaxed) };
                    FEEDS.fetch_add(1, Ordering::Relaxed);
                    if !fed {
                        fed = true;
                        if feeds_always() {
                            tracing::info!("title's watchdog: fed for the whole run (GPU-based validation is on)");
                        } else {
                            tracing::info!("title's watchdog: fed while pipelines are being made");
                        }
                    }
                }
                end_episode();
                tell_episode();
            }
        });
        if let Err(e) = spawned {
            tracing::warn!(error = %e, "title's watchdog: no thread to feed it");
        }
    });
}

/// Times the watchdog was fed ([`feeder`]).
static FEEDS: AtomicU64 = AtomicU64::new(0);

/// The waits past the frame's budget ([`wait_lasting`]) go only to work
/// the title asks for once (as first made they did not):
///
/// - Only in the frame a pipeline is first asked for. A program the title
///   runs every frame asks again in the next one and loses one frame's
///   output; one it runs once has no next frame. At world entry in one cold run
///   753 pipelines' lasting work and 562 others
///   were dropped in one frame; "made after drops" showed most of them
///   running every frame (CS_ComputeImposterTransform: 16,294 dispatches
///   dropped over 54 frames), and 15 of the 17 waits were lost, at
///   4 s a frame, until the 60 s the run had were gone.
/// - The pipeline waited for goes to the front of the queue: it waited
///   behind the 1,145 asked for before it, which a 4 s wait cannot outlast.
/// - In place of 60 s per run: waits bank a quarter of the time that
///   passes, up to this, so later once-work (a character baked as it
///   streams in) still finds some, and frames are held for no more than a
///   quarter of any long stretch.
const LASTING_BANK: Duration = Duration::from_secs(8);

/// Puts `p`, asked for and not taken by a worker yet, at the front of the queue.
fn bump(p: &Arc<Pending>) {
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if p.queue_state.load(Ordering::Relaxed) == REQUESTED {
        // The entry further back is passed over once a worker has taken it.
        if let Some(graph) = &mut queue.dependencies {
            graph.bump(p);
        } else {
            queue.requested.push_front(p.clone());
        }
    }
}

/// A draw or dispatch keeps what it would write when its pipeline is still
/// being made:
///
/// - A graphics pipeline no worker has taken yet is made by the title's
///   thread that waits for it, within the frame's wait ([`wait`]), not
///   behind the queued ones. In one run the workers were
///   at the compute programs a change had made new (1,757 queued), and the
///   decoration bake's first draw (`PS_BakeDecorations`) waited
///   its 500 ms for one of them to come free and was dropped: its pipeline
///   was made 0.8 s after its first bind, the driver's part in 11 ms.
///   Graphics pipelines took a driver at most 2.1 s in those runs
///   (90% under 0.45 s); compute pipelines up to 14 s (90% under 2.6 s),
///   and are left to the workers.
/// - A draw or dispatch whose loss lasts ([`Pending::lasting`]) waits on
///   past the frame's wait ([`wait_lasting`]).
///
/// Takes `p` from the queue for the calling thread to make, if it is queued
/// and no worker has taken it ([`Queue::pop`] passes it over then); whether
/// it did.
fn claim(p: &Pending) -> bool {
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    let state = p.queue_state.load(Ordering::Relaxed);
    if state != QUEUED && state != REQUESTED {
        return false;
    }
    p.queue_state.store(MAKING, Ordering::Relaxed);
    if let Some(graph) = &mut queue.dependencies { graph.claim(p); }
    true
}

/// RAII guard guaranteeing that a claimed or popped pipeline always updates
/// `BUSY`/`HERE_NOW`, clears `Queue::compiling`, wakes `DONE` waiters with a
/// terminal `None` result on panic, and decrements `WAITING` via `finished()`.
struct MakeGuard<'a> {
    pending: &'a Pending,
    worker: Option<usize>,
    counter: &'static AtomicU64,
    completed: bool,
    stage_uses: Vec<usize>,
}

impl<'a> MakeGuard<'a> {
    fn enter(pending: &'a Pending, worker: Option<usize>, counter: &'static AtomicU64) -> Self {
        counter.fetch_add(1, Ordering::Relaxed);
        let stage_uses = QUEUE.lock().unwrap_or_else(|e| e.into_inner()).dependencies.as_mut()
            .map_or_else(Vec::new, |graph| graph.take_active(pending));
        Self { pending, worker, counter, completed: false, stage_uses }
    }

    fn finish(mut self) {
        self.completed = true;
        self.counter.fetch_sub(1, Ordering::Relaxed);
        release_compile_uses(std::mem::take(&mut self.stage_uses), self.worker);
        finished();
    }
}

impl Drop for MakeGuard<'_> {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        self.counter.fetch_sub(1, Ordering::Relaxed);
        release_compile_uses(std::mem::take(&mut self.stage_uses), self.worker);
        if let Some(w) = self.worker {
            QUEUE.lock().unwrap_or_else(|e| e.into_inner()).done(w);
        }
        let _ = self.pending.made.set(None);
        std::sync::atomic::fence(Ordering::SeqCst);
        notify_done();
        finished();
    }
}

/// Makes `p` on this thread ([`claim`]ed): counted as a worker counts it,
/// and the last one made says the queue ran out as a worker would (in one run
/// title threads made the last ones of world entry, and the "all
/// made" line after it never came).
fn make_here(p: &Pending) {
    let guard = MakeGuard::enter(p, None, &HERE_NOW);
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| p.make())) {
        Ok(()) => {
            MADE_HERE.fetch_add(1, Ordering::Relaxed);
            guard.finish();
        }
        Err(_) => {
            tracing::error!(
                key = p.key(),
                shaders = ?p.shaders,
                "pipeline: title-thread compile panicked; marking pipeline unavailable so waiters cannot deadlock"
            );
            drop(guard);
        }
    }
}

/// Pipelines made by the title's threads that waited for them ([`claim`]).
static MADE_HERE: AtomicU64 = AtomicU64::new(0);
/// Title threads making a pipeline now ([`make_here`]), workers making one
/// now, and workers started ([`workers`]).
static HERE_NOW: AtomicU64 = AtomicU64::new(0);
static BUSY: AtomicU64 = AtomicU64::new(0);
static WORKERS: AtomicU64 = AtomicU64::new(0);

/// Pipelines being made now, by workers and by title threads.
pub(crate) fn making_now() -> u64 {
    BUSY.load(Ordering::Relaxed) + HERE_NOW.load(Ordering::Relaxed)
}

/// What all of a frame's waits past its budget may take ([`wait_lasting`]).
const LASTING_FRAME: Duration = Duration::from_secs(4);

/// Waits on for `p` after the frame's budget ([`wait`]) when what its draw
/// or dispatch writes would be lost for good: up to [`LASTING_FRAME`] for
/// all of a frame's such waits together, and what is banked
/// ([`LASTING_BANK`]), so no frame is held anywhere near the title's watchdog (about 30 s
/// without its main thread advancing, `larp-loader` `hooks`). A compute
/// pipeline is waited for, not made here: one can take a driver many
/// seconds, and a wait can end.
fn wait_lasting(p: &Arc<Pending>, frame: u64) {
    let _zone = larp_tracy::zone!("pipeline: wait past the frame's budget");
    /// The frame `frame_spent` is of; what was taken of it; what is
    /// banked ([`LASTING_BANK`]) and when that was last counted.
    struct Spent {
        frame: u64,
        frame_spent: Duration,
        bank: Option<(Duration, Instant)>,
    }
    static SPENT: Mutex<Spent> = Mutex::new(Spent {
        frame: u64::MAX,
        frame_spent: Duration::ZERO,
        bank: None,
    });
    let left = {
        let mut spent = SPENT.lock().unwrap_or_else(|e| e.into_inner());
        if spent.frame != frame {
            (spent.frame, spent.frame_spent) = (frame, Duration::ZERO);
        }
        let now = Instant::now();
        let (banked, at) = spent.bank.unwrap_or((LASTING_BANK, now));
        let room = (banked + now.duration_since(at) / 4).min(LASTING_BANK);
        spent.bank = Some((room, now));
        let left = LASTING_FRAME.saturating_sub(spent.frame_spent).min(room);
        spent.frame_spent += left;
        if let Some((banked, _)) = spent.bank.as_mut() {
            *banked = banked.saturating_sub(left);
        }
        left
    };
    if left.is_zero() {
        return;
    }
    let started = Instant::now();
    if !p.computes() && claim(p) {
        make_here(p);
    } else {
        bump(p);
        until_made(p, left);
    }
    let elapsed = started.elapsed();
    crate::framehistory::waited(elapsed);
    let waited = elapsed.min(left);
    {
        let mut spent = SPENT.lock().unwrap_or_else(|e| e.into_inner());
        if spent.frame == frame {
            spent.frame_spent = spent.frame_spent.saturating_sub(left - waited);
        }
        if let Some((banked, _)) = spent.bank.as_mut() {
            *banked = (*banked + (left - waited)).min(LASTING_BANK);
        }
    }
    let kept = p.made.get().is_some();
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        tracing::debug!(
            frame,
            ms = waited.as_millis() as u64,
            kept,
            "pipeline: a draw or dispatch whose loss would last waited for it past the frame's budget (the first)"
        );
    });
    KEPT[usize::from(!kept)].fetch_add(1, Ordering::Relaxed);
    KEPT_MS.fetch_add(waited.as_millis() as u64, Ordering::Relaxed);
}

/// Waits past the frames' budgets ([`wait_lasting`]) that ended with the
/// pipeline made, and those that did not; and their milliseconds.
static KEPT: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
static KEPT_MS: AtomicU64 = AtomicU64::new(0);

/// Waits until `p` is made or `left` has passed.
fn until_made(p: &Pending, left: Duration) {
    if p.made.get().is_some() {
        return;
    }
    let started = Instant::now();
    let _waiter = DoneWaiter::enter();
    let (lock, done) = &DONE;
    let mut held = lock.lock().unwrap_or_else(|e| e.into_inner());
    while p.made.get().is_none() {
        let rest = left.saturating_sub(started.elapsed());
        if rest.is_zero() {
            break;
        }
        held = done.wait_timeout(held, rest).unwrap_or_else(|e| e.into_inner()).0;
    }
}

/// The key of the quad mask variant of the pipeline with `key`.
fn quad_key(key: &str) -> String {
    blake3::hash(format!("{key} quad mask").as_bytes()).to_hex()[..32].to_owned()
}

/// Title pipelines by key: the title's creation of one the list named
/// gets the one queued or made already, and so does a second creation of
/// the same.
static SHARED: std::sync::LazyLock<[Mutex<HashMap<String, Arc<Pending>>>; 32]> =
    std::sync::LazyLock::new(|| std::array::from_fn(|_| Mutex::new(HashMap::default())));

/// The one pipeline with `p`'s key.
pub(crate) fn shared(p: Pending) -> Arc<Pending> {
    let shard = (usize::from(p.key.as_bytes()[0]) * 31 + usize::from(p.key.as_bytes()[1])) % SHARED.len();
    SHARED[shard].lock().unwrap_or_else(|e| e.into_inner())
        .entry(p.key.clone()).or_insert_with(|| Arc::new(p)).clone()
}

/// Hands `p` to the workers unless it is queued or made, or one of its
/// shaders is skipped (`LARP_SKIP_PIPELINES`).
fn queue(p: &Arc<Pending>) {
    // One made and released already has its blob: its first draw makes it.
    if p.warmed.load(Ordering::Relaxed) {
        return;
    }
    if super::skipped_shader(&p.shaders).is_none() && !p.shaders.is_empty() {
        start(p, QUEUED);
    }
}

/// Lazy mode skips replay of the full creation list. Still prepare the
/// pipelines a cutscene cannot afford to wait on during its first shots.
fn lazy_pipelines() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        std::env::var("LARP_LAZY_PIPELINES")
            .is_ok_and(|v| matches!(v.trim(), "1" | "on" | "true"))
    })
}

/// Share one snapshot with the list reader. A title creation can win the
/// race with listed() and put a pipeline on the workers' queue first.
/// Mark it *before* either path can warm and discard a previously used PSO.
fn prior_draws() -> &'static HashSet<String> {
    static DRAWN: OnceLock<HashSet<String>> = OnceLock::new();
    DRAWN.get_or_init(super::created::drawn)
}

fn preload_on_creation(lazy: bool, compute: bool, tier: u8) -> bool {
    !lazy || compute || tier == TIER_DRAWN
}

/// Compute dispatches are synchronous. Deferring them to their first
/// dispatch can cost seconds of the opening sequence while its clock runs.
/// In lazy mode use the title's own two creation batches, with the usual
/// startup workers and render-phase fence, without replaying every permutation.
pub(crate) fn created(p: Pending) -> Arc<Pending> {
    static START: std::sync::Once = std::sync::Once::new();
    let lazy = lazy_pipelines();
    START.call_once(|| {
        HOLD.store(true, Ordering::Release);
        // The title can queue its creations immediately. Establish the warm
        // manifest before those submissions acquire shader dependencies.
        if std::panic::catch_unwind(super::manifest::load).is_err() {
            tracing::warn!("pipeline warm manifest: loading failed, continuing with ordinary preparation");
        }
        if lazy {
            HOLD.store(true, Ordering::Relaxed);
            LISTED_QUEUED.store(true, Ordering::Relaxed);
            tracing::info!(drawn = prior_draws().len(), "pipelines: selective startup for lazy compilation");
            progress();
        } else {
            listed();
        }
    });
    CREATED[usize::from(p.computes())].fetch_add(1, Ordering::Relaxed);
    let p = shared(p);
    if !p.computes() && prior_draws().contains(p.key()) {
        p.mark_preload_drawn();
    }
    if preload_on_creation(lazy, p.computes(), p.preload_tier()) {
        queue(&p);
    }
    if lazy && !p.computes() {
        static QUADS: OnceLock<HashSet<String>> = OnceLock::new();
        if QUADS.get_or_init(super::created::quads).contains(p.key()) {
            let q = shared(Pending::quad_of(&p));
            q.mark_preload_drawn();
            queue(&q);
        }
    }
    p
}

/// Queues every pipeline the list of earlier runs names
/// (`super::created`), on a thread of its own, and starts the progress
/// ([`progress`]). The title creates its first pipelines in its first
/// seconds, before its menu; from then the workers have the whole set, the
/// second batch included, which the title itself creates only when its
/// world loads.
///
/// With each listed pipeline the quad mask variant ([`Pending::quad_of`])
/// if it draws to a target set a variant was drawn with. The title sets a
/// quad sample mask for the fading draws of its G-buffer draw lists, LOD
/// cross-fades and entity alpha, and one title pipeline serves its masked
/// and unmasked draws:
/// which pipelines fade is said only at the draw, but a creation
/// says what it draws to. In one run 382 of the 451 pipelines with a
/// variant drew to the two six-target sets, which 6,924 of the listed
/// creations do.
fn listed() {
    HOLD.store(true, Ordering::Release);
    LISTED_STARTED.store(true, Ordering::Release);
    struct ListedGuard;
    impl Drop for ListedGuard {
        fn drop(&mut self) {
            LISTED_QUEUED.store(true, Ordering::Release);
            wake_all();
        }
    }
    let spawned = std::thread::Builder::new().name("larp-pipelines-listed".into()).spawn(|| {
        let _guard = ListedGuard;
        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let began = Instant::now();
            let list = super::created::list();
            let listed_count = list.len();
            let mut containers = super::created::containers();
            let mut interned = HashMap::<String, Arc<Shader>>::default();
            let with_variant = super::created::quads();
            let drawn_keys = prior_draws();
            // Variant groups need a prepass only when a previous session
            // actually used them. Decode each graphics state once, consuming
            // the raw record instead of keeping a second copy of the list.
            let mut records = list.into_iter();
            let mut decoded = Vec::new();
            let mut target_sets = HashSet::new();
            if !with_variant.is_empty() {
                for listed in records.by_ref() {
                    let graphics = listed.graphics();
                    let key = key_of(listed.shaders.iter().map(|(stage, hash)| (*stage, hash.as_str())), graphics.as_deref());
                    if with_variant.contains(&key) && let Some(graphics) = &graphics {
                        target_sets.insert(graphics.target_set());
                    }
                    decoded.push((listed.shaders, graphics, Some(key)));
                }
            }
            let records = decoded.into_iter().chain(records.map(|listed| {
                let graphics = listed.graphics();
                (listed.shaders, graphics, None)
            }));
            let [mut queued, mut variants, mut without_shader, mut drawn_marked] = [0u64; 4];
            for (stages, graphics, key) in records {
                let shaders: Option<Vec<Arc<Shader>>> = stages.iter().map(|(stage, hash)| {
                    if let Some(shader) = interned.get(hash) {
                        return (shader.stage == *stage).then(|| shader.clone());
                    }
                    // Transfer each unique on-disk container once. Every PSO
                    // permutation gets its existing pointer without rehashing.
                    let shader = super::shader_owned(stage, containers.remove(hash)?);
                    if shader.hash != *hash || shader.stage != *stage { return None; }
                    interned.insert(hash.clone(), shader.clone());
                    Some(shader)
                }).collect();
                let Some(shaders) = shaders else {
                    without_shader += 1;
                    continue;
                };
                let variant = graphics.as_ref().is_some_and(|g| target_sets.contains(&g.target_set()));
                let p = shared(Pending::new_keyed(shaders, graphics, key));
                if drawn_keys.contains(p.key()) {
                    p.mark_preload_drawn();
                    drawn_marked += 1;
                }
                queue(&p);
                queued += 1;
                if variant {
                    let q = shared(Pending::quad_of(&p));
                    if drawn_keys.contains(q.key()) {
                        q.mark_preload_drawn();
                        drawn_marked += 1;
                    }
                    queue(&q);
                    variants += 1;
                }
            }
            tracing::info!(
                listed = listed_count,
                queued,
                quad_mask_variants = variants,
                drawn_preloads = drawn_marked,
                their_target_sets = target_sets.len(),
                without_a_stored_shader = without_shader,
                ms = began.elapsed().as_millis() as u64,
                "pipelines: those of the title's creations in earlier runs are queued"
            );
        }));
        if res.is_err() {
            tracing::error!("pipelines: listed pre-queue thread panicked; using the title creation batches");
        }
    });
    if let Err(e) = spawned {
        tracing::warn!(error = %e, "pipelines: no thread to queue the listed ones");
        LISTED_QUEUED.store(true, Ordering::Release);
    }
    progress();
}

/// Whether [`listed`] was started (so [`wait_until_all_made`] knows whether to
/// wait for [`LISTED_QUEUED`] before inspecting [`WAITING`]).
static LISTED_STARTED: AtomicBool = AtomicBool::new(false);

/// Whether [`listed`] has queued all it had.
static LISTED_QUEUED: AtomicBool = AtomicBool::new(false);

/// Zero-progress watchdog timeout during startup / render-phase compilation
/// (`DAIRI_STARTUP_PIPELINE_TIMEOUT_S`, default 180 s; `0` disables).
fn startup_watchdog_timeout() -> Option<Duration> {
    static TIMEOUT: OnceLock<Option<Duration>> = OnceLock::new();
    *TIMEOUT.get_or_init(|| {
        let raw = crate::env_var("STARTUP_PIPELINE_TIMEOUT_S").ok();
        parse_watchdog_timeout(raw.as_deref())
    })
}

fn parse_watchdog_timeout(raw: Option<&str>) -> Option<Duration> {
    const DEFAULT_SECS: u64 = 180;
    match raw.map(str::trim) {
        None | Some("") => Some(Duration::from_secs(DEFAULT_SECS)),
        Some(v) => match v.parse::<u64>() {
            Ok(0) => None,
            Ok(s) => Some(Duration::from_secs(s.max(10))),
            Err(_) => Some(Duration::from_secs(DEFAULT_SECS)),
        },
    }
}

fn watchdog_stalled(
    waiting: u64,
    finished_now: u64,
    last_finished: &mut u64,
    last_progress: &mut Instant,
    now: Instant,
    timeout: Option<Duration>,
) -> bool {
    if waiting == 0 || finished_now != *last_finished {
        *last_finished = finished_now;
        *last_progress = now;
        return false;
    }
    timeout.is_some_and(|limit| now.saturating_duration_since(*last_progress) >= limit)
}

/// Initial compilation stays in burst mode through the first uninterrupted
/// empty interval, including when the player has already pressed Start.
static HOLD: AtomicBool = AtomicBool::new(false);

pub(super) fn startup_active() -> bool {
    bulk_building()
}

const HOLD_EMPTY: Duration = Duration::from_secs(3);

/// Whether the title stands in [`wait_until_all_made`] (its watchdog is
/// fed meanwhile, [`feeder`]).
static AT_PHASES: AtomicBool = AtomicBool::new(false);

pub(super) fn begin_render_phases() {
    feeder();
    AT_PHASES.store(true, Ordering::Release);
    wake_all();
    sync_driver_compiler_priority(true);
}

/// Returns when no pipeline is queued or being made: called on the
/// title's thread where the title itself waits for all its pipeline jobs,
/// at the end of the routine that builds its render phases
/// (`frame_render_phases_create`).
/// That routine's constructors create the
/// title's second batch, some 23,500 pipelines, after the start is
/// pressed, and then wait with no limit for the console's compiles; here
/// a creation returns at once, so that wait is over at once and the world
/// started 23 s later with the batch still being made. In a run whose
/// list named the batch ([`listed`]) the queue is empty by then, and this
/// returns at once; in a first run the title stands on its loading screen
/// until the batch is made, the count at the top ([`progress`]).
pub fn wait_until_all_made() {
    let began = Instant::now();
    let waiting = WAITING.load(Ordering::Relaxed);
    begin_render_phases();
    let timeout = startup_watchdog_timeout();
    let mut last_finished = FINISHED.load(Ordering::Relaxed);
    let mut last_progress = Instant::now();
    let finished_at_start = last_finished;
    let mut said = Instant::now();
    let mut said_any = false;
    while (LISTED_STARTED.load(Ordering::Acquire) && !LISTED_QUEUED.load(Ordering::Acquire))
        || WAITING.load(Ordering::Acquire) > 0
    {
        let w = WAITING.load(Ordering::Relaxed);
        let f = FINISHED.load(Ordering::Relaxed);
        if w > 0 && said.elapsed() >= Duration::from_secs(1) {
            said = Instant::now();
            said_any = true;
            let done = f.saturating_sub(finished_at_start);
            say_progress(&progress_line(done, w, began.elapsed()));
        }
        if LISTED_QUEUED.load(Ordering::Acquire)
            && watchdog_stalled(w, f, &mut last_finished, &mut last_progress, Instant::now(), timeout)
        {
            tracing::error!(
                waiting = w,
                finished = f,
                workers_busy = BUSY.load(Ordering::Relaxed),
                title_making = HERE_NOW.load(Ordering::Relaxed),
                timeout_s = timeout.map_or(0, |d| d.as_secs()),
                "pipelines: zero-progress watchdog expired in wait_until_all_made; gameplay remains held"
            );
            last_progress = Instant::now();
            wake_all();
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    if said_any {
        let done = FINISHED.load(Ordering::Relaxed).saturating_sub(finished_at_start);
        say_progress(&progress_line(done, 0, began.elapsed()));
    }
    HOLD.store(false, Ordering::Release);
    AT_PHASES.store(false, Ordering::Release);
    wake_all();
    sync_driver_compiler_priority(false);
    if dependency_mode() {
        // Dependency completions have already reclaimed the idle code over
        // budget, so do not reload every cache entry serially at world entry.
        shed_compile_idle(false);
    } else {
        super::shed_dxil();
    }
    tracing::info!(
        queued_at_its_start = waiting,
        ms = began.elapsed().as_millis() as u64,
        "pipelines: the title's render phases are built, it was held until every queued pipeline was made"
    );
}

/// The line the launcher reads while the title is held (`PROGRESS
/// <done>/<total>`, the launcher's format): pipelines made since the hold
/// began of those made and still waiting, and the seconds left at the rate
/// so far (once 5 s have gone by, so the first bursts of blobs loaded from
/// disk do not promise a short wait).
fn progress_line(done: u64, waiting: u64, elapsed: Duration) -> String {
    let total = done.saturating_add(waiting);
    let secs = elapsed.as_secs_f64();
    let eta = (secs >= 5.0 && done > 0).then(|| (waiting as f64 * secs / done as f64).ceil() as u64);
    match eta {
        Some(eta) => format!("PROGRESS {done}/{total} pipelines eta_s={eta}"),
        None => format!("PROGRESS {done}/{total} pipelines"),
    }
}

/// Writes a progress line to the standard output, whatever it is: a
/// launcher that closed its end, or no console at all, is not an error of
/// the title's (`println!` would panic on the first).
fn say_progress(line: &str) {
    use std::io::Write as _;
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{line}");
    let _ = out.flush();
}

/// Pipelines made of those ever queued (by workers and by title threads).
static FINISHED: AtomicU64 = AtomicU64::new(0);

/// One left the queue made.
fn finished() {
    FINISHED.fetch_add(1, Ordering::Relaxed);
    if WAITING.fetch_sub(1, Ordering::Release) == 1 {
        say_drained();
    }
}

/// `DAIRI_HIDE_PIPELINE_BANNER` / `LARP_HIDE_PIPELINE_BANNER`: hides the
/// top-of-screen "Compiling pipelines" progress banner while keeping startup
/// holding and background compilation intact (#966).
fn hide_pipeline_banner() -> bool {
    static HIDE: OnceLock<bool> = OnceLock::new();
    *HIDE.get_or_init(|| {
        crate::env_var("LARP_HIDE_PIPELINE_BANNER").ok().is_some_and(|v| {
            matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes")
        })
    })
}

/// Starts the thread that shows the queue's progress across the top of
/// the picture while pipelines are being made, a bar and "made / of" for
/// the batch since the queue was last empty (while the title is held, and
/// later for a batch of [`SHOWN_FROM`] or more), and that ends the hold.
fn progress() {
    /// A batch smaller than this after the hold is not shown: a handful
    /// made in play would flash the bar.
    const SHOWN_FROM: u64 = 10;
    let banner = crate::env_var("LARP_PIPELINE_BANNER").unwrap_or_default().trim().to_ascii_lowercase();
    let hide_banner = hide_pipeline_banner() || matches!(banner.as_str(), "off" | "0");
    let startup_only = banner == "startup";
    let spawned = std::thread::Builder::new().name("larp-pipelines-progress".into()).spawn(move || {
        // What was finished when the batch began, and since when the queue is empty.
        let mut batch_from = FINISHED.load(Ordering::Relaxed);
        let mut empty_since: Option<Instant> = None;
        let mut shown: Option<(u64, u64)> = None;
        let timeout = startup_watchdog_timeout();
        let mut last_finished = FINISHED.load(Ordering::Relaxed);
        let mut last_progress = Instant::now();
        loop {
            std::thread::sleep(Duration::from_millis(250));
            let waiting = WAITING.load(Ordering::Relaxed);
            let finished_now = FINISHED.load(Ordering::Relaxed);
            let made = finished_now.saturating_sub(batch_from);
            let of = made + waiting;
            let hold = HOLD.load(Ordering::Acquire);
            if waiting == 0 {
                last_finished = finished_now;
                last_progress = Instant::now();
                let since = *empty_since.get_or_insert_with(Instant::now);
                if hold && !AT_PHASES.load(Ordering::Acquire) && LISTED_QUEUED.load(Ordering::Acquire) && since.elapsed() >= HOLD_EMPTY {
                    HOLD.store(false, Ordering::Release);
                    wake_all();
                    sync_driver_compiler_priority(false);
                    let (isolated_attempts, isolated_accepted, isolated_worker_us) = super::driver::totals();
                    tracing::info!(
                        made,
                        isolated_attempts, isolated_accepted, isolated_worker_ms = isolated_worker_us / 1000,
                        skipped_with_blob = super::blobs::PASSED_OVER.load(Ordering::Relaxed),
                        manifest_skipped = super::manifest::SKIPPED.load(Ordering::Relaxed),
                        kept_compute = KEPT_COMPUTE.load(Ordering::Relaxed),
                        kept_preloaded = KEPT_PRELOADED.load(Ordering::Relaxed),
                        preload_ram_skipped = PRELOAD_RAM_SKIPPED.load(Ordering::Relaxed),
                        "pipelines: startup queue drained, switching to steady workers"
                    );
                    super::shed_dxil();
                }
                if !bulk_building() {
                    batch_from = FINISHED.load(Ordering::Relaxed);
                    if shown.take().is_some() {
                        crate::overlay::hide_top();
                    }
                    continue;
                }
            } else {
                empty_since = None;
                if bulk_building()
                    && LISTED_QUEUED.load(Ordering::Acquire)
                    && watchdog_stalled(
                        waiting,
                        finished_now,
                        &mut last_finished,
                        &mut last_progress,
                        Instant::now(),
                        timeout,
                    )
                {
                    tracing::error!(
                        waiting,
                        made,
                        workers_busy = BUSY.load(Ordering::Relaxed),
                        title_making = HERE_NOW.load(Ordering::Relaxed),
                        timeout_s = timeout.map_or(0, |d| d.as_secs()),
                        "pipelines: startup zero-progress watchdog expired; startup remains held"
                    );
                    last_progress = Instant::now();
                    wake_all();
                }
            }
            let visible = !hide_banner && (bulk_building() || (!startup_only && of >= SHOWN_FROM));
            if visible && shown != Some((made, of)) {
                shown = Some((made, of));
                crate::overlay::show_at_top(progress_panel(made, of));
            } else if !visible && shown.take().is_some() {
                crate::overlay::hide_top();
            }
        }
    });
    if let Err(e) = spawned {
        crate::host::fail(format_args!("could not start pipeline progress: {e}"));
    }
}

/// The progress panel: the count, and a bar under it.
fn progress_panel(made: u64, of: u64) -> crate::overlay::Panel {
    use crate::overlay::{Band, Panel, Row, Span, Tone};
    const COLUMNS: u16 = 40;
    let count = format!("{made} / {of}");
    let filled = if of == 0 { u16::MAX } else { (made * u64::from(u16::MAX) / of) as u16 };
    Panel {
        columns: COLUMNS,
        rows: vec![
            Row {
                band: Band::Plain,
                spans: vec![
                    Span { column: 0, text: "Compiling pipelines".into(), tone: Tone::Text },
                    Span { column: COLUMNS - count.len() as u16, text: count, tone: Tone::Value },
                ],
            },
            Row {
                band: Band::Meter { parts: vec![(filled, crate::overlay::accent_rgb())], mark: None, thick: 4 },
                spans: Vec::new(),
            },
        ],
    }
}

/// Title pipelines created (with shaders): graphics and mesh, compute.
static CREATED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// Waits for `p` while frame `frame` has budget left ([`WAIT_BUDGET`]).
///
/// The frame's budget is one for all threads together: a thread that
/// waits takes what is left of it and gives back what it did not use.
/// Counted only when a wait had ended, the budget was one per thread: each
/// of the title's five recording threads began its first wait of a frame
/// with nothing counted yet and waited the whole half second, 2.5 s of
/// waiting in every frame in which pipelines were being made (several runs:
/// "2504 ms waiting for pipelines" in each such frame).
fn wait(p: &Pending, frame: u64) {
    let _zone = larp_tracy::zone!("pipeline: wait in the frame's budget");
    // The frame the budget belongs to, and what was waited of it (or is
    // taken by a thread waiting now).
    static SPENT: Mutex<(u64, Duration)> = Mutex::new((u64::MAX, Duration::ZERO));
    let left = {
        let mut spent = SPENT.lock().unwrap_or_else(|e| e.into_inner());
        if spent.0 != frame {
            *spent = (frame, Duration::ZERO);
        }
        let left = WAIT_BUDGET.saturating_sub(spent.1);
        spent.1 += left;
        left
    };
    if left.is_zero() {
        return;
    }
    let started = Instant::now();
    // (A graphics pipeline takes a driver well under the budget mostly;
    // one made here can take longer, and the frame's budget is spent then.)
    if !p.computes() && claim(p) {
        make_here(p);
    } else {
        until_made(p, left);
    }
    let elapsed = started.elapsed();
    crate::framehistory::waited(elapsed);
    let waited = elapsed.min(left);
    {
        let mut spent = SPENT.lock().unwrap_or_else(|e| e.into_inner());
        // A frame that began meanwhile has its own budget.
        if spent.0 == frame {
            spent.1 = spent.1.saturating_sub(left - waited);
        }
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::add(
        crate::copystat::C::PipelineWaitUs,
        started.elapsed().as_micros() as u64,
    );
}

/// Where a pipeline stands with the makers.
const NOT_QUEUED: u8 = 0;
/// Listed, or created by the title, and asked for by nothing yet.
const QUEUED: u8 = 1;
/// A draw or dispatch asks for it now ([`ready`]): ahead of the queued.
const REQUESTED: u8 = 2;
const MAKING: u8 = 3;

/// How far into the graphics lane [`Queue::pop`] looks for a pipeline
/// whose new shaders no other worker is compiling: a material's variants
/// run to more than 64 in the world's load.
const GRAPHICS_SCAN: usize = 256;

enum Work {
    Pipeline(Arc<Pending>),
    Shader { shader: Arc<Shader>, key: usize, quad: bool, urgent: bool },
}

/// Tail translations discovered once when the ordinary cold window runs
/// out of work. A shader shared by thousands of variants occupies one entry.
#[derive(Default)]
struct ColdStages {
    seen: BTreeSet<usize>,
    pending: VecDeque<(Arc<Shader>, usize, bool)>,
}

impl ColdStages {
    fn add(&mut self, pipeline: &Pending) {
        for (shader, key) in pipeline.shaders.iter().zip(pipeline.stage_keys()) {
            if !matches!(shader.stage, "compute" | "vertex" | "pixel" | "mesh") {
                continue;
            }
            let quad = key & 1 != 0;
            let translated = if quad { shader.quad.get().is_some() } else { shader.translated.get().is_some() };
            if !translated && self.seen.insert(key) {
                self.pending.push_back((shader.clone(), key, quad));
            }
        }
    }
}

struct Queue {
    /// Compute pipelines, made ahead of the graphics variants: the slowest
    /// to make start with every worker free, not as the last few.
    compute_queued: VecDeque<Arc<Pending>>,
    /// Previously drawn, bake, and cull graphics pipelines (highest graphics
    /// preload priority).
    preload_drawn: VecDeque<Arc<Pending>>,
    /// Depth-only shadow casters (`graphics_no_depth`, `rts == 0`).
    preload_shadows: VecDeque<Arc<Pending>>,
    /// Remaining non-depth-tested graphics pipelines (`graphics_no_depth`).
    preload_other: VecDeque<Arc<Pending>>,
    queued: VecDeque<Arc<Pending>>,
    requested: VecDeque<Arc<Pending>>,
    /// Every shader a popped pipeline had ([`Pending::stage_keys`]): the
    /// first pipeline with one has the driver compile it.
    started: BTreeSet<usize>,
    /// Of those, the ones the first pipeline is still being made with, and
    /// by which worker: until that worker pops again ([`Queue::done`]).
    compiling: Vec<(usize, usize)>,
    preparing: BTreeSet<usize>,
    failed_preparation: BTreeSet<usize>,
    cold_stages: Option<ColdStages>,
    dependencies: Option<dependencies::Graph>,
}

impl Queue {
    const fn new() -> Self {
        Self {
            compute_queued: VecDeque::new(),
            preload_drawn: VecDeque::new(),
            preload_shadows: VecDeque::new(),
            preload_other: VecDeque::new(),
            queued: VecDeque::new(),
            requested: VecDeque::new(),
            started: BTreeSet::new(),
            compiling: Vec::new(),
            preparing: BTreeSet::new(),
            failed_preparation: BTreeSet::new(),
            cold_stages: None,
            dependencies: None,
        }
    }

    /// Worker `worker` made what it popped last.
    fn done(&mut self, worker: usize) {
        self.compiling.retain(|&(w, _)| w != worker);
    }

    /// Queues a pipeline, or puts a queued one among those asked for.
    /// Returns whether it is new to the queue, or `None` if nothing changed.
    fn push(&mut self, p: &Arc<Pending>, priority: u8) -> Option<bool> {
        let prev = p.queue_state.load(Ordering::Relaxed);
        if prev >= priority {
            return None;
        }
        p.queue_state.store(priority, Ordering::Relaxed);
        if let Some(graph) = &mut self.dependencies {
            graph.add(p.clone());
            return Some(prev == NOT_QUEUED);
        }
        if let Some(stages) = &mut self.cold_stages {
            stages.add(p);
        }
        if priority == REQUESTED {
            self.requested.push_back(p.clone());
        } else if p.computes() {
            self.compute_queued.push_back(p.clone());
        } else {
            match p.preload_tier() {
                TIER_DRAWN => self.preload_drawn.push_back(p.clone()),
                TIER_NO_DEPTH_SHADOW => self.preload_shadows.push_back(p.clone()),
                TIER_NO_DEPTH_OTHER => self.preload_other.push_back(p.clone()),
                _ => self.queued.push_back(p.clone()),
            }
        }
        Some(prev == NOT_QUEUED)
    }

    fn pop_dependency(&mut self, worker: usize, bulk: bool) -> Option<Work> {
        self.done(worker);
        let graph = self.dependencies.get_or_insert_with(|| {
            let mut graph = dependencies::Graph::default();
            for lane in [&mut self.requested, &mut self.compute_queued, &mut self.preload_drawn,
                &mut self.preload_shadows, &mut self.preload_other, &mut self.queued]
            {
                for pending in lane.drain(..) { graph.add(pending); }
            }
            graph
        });
        let work = graph.pop(bulk, &self.compiling)?;
        if let Work::Pipeline(pending) = &work {
            for key in pending.stage_keys() {
                if self.started.insert(key) { self.compiling.push((worker, key)); }
            }
        }
        Some(work)
    }

    fn pop_requested(&mut self, worker: usize) -> Option<Arc<Pending>> {
        self.done(worker);
        let p = std::iter::from_fn(|| self.requested.pop_front())
            .find(|p| p.queue_state.load(Ordering::Relaxed) == REQUESTED)?;
        for key in p.stage_keys() {
            if self.started.insert(key) {
                self.compiling.push((worker, key));
            }
        }
        p.queue_state.store(MAKING, Ordering::Relaxed);
        Some(p)
    }

    fn pop(&mut self, worker: usize) -> Option<Arc<Pending>> {
        self.done(worker);
        // A requested entry can have been claimed by a title thread ([`claim`]).
        let requested = std::iter::from_fn(|| self.requested.pop_front())
            .find(|p| p.queue_state.load(Ordering::Relaxed) == REQUESTED);
        // Compute pipelines ahead of graphics preloads (drawn -> rts=0 shadows
        // -> other graphics_no_depth -> async depth-tested geometry), using
        // lookahead to avoid compiling the same brand-new shader on two workers.
        let p = requested
            .or_else(|| {
                std::iter::from_fn(|| self.compute_queued.pop_front())
                    .find(|p| p.queue_state.load(Ordering::Relaxed) == QUEUED)
            })
            .or_else(|| Self::pop_from_graphics(&mut self.preload_drawn, &self.compiling))
            .or_else(|| Self::pop_from_graphics(&mut self.preload_shadows, &self.compiling))
            .or_else(|| Self::pop_from_graphics(&mut self.preload_other, &self.compiling))
            .or_else(|| Self::pop_from_graphics(&mut self.queued, &self.compiling))?;
        for key in p.stage_keys() {
            if self.started.insert(key) {
                self.compiling.push((worker, key));
            }
        }
        p.queue_state.store(MAKING, Ordering::Relaxed);
        Some(p)
    }

    /// During an empty-cache build, a worker translates a unique shader
    /// before taking a pipeline that would wait for that translation.
    /// Ready PSOs remain eligible in the same worker pool.
    fn pop_cold(&mut self, worker: usize) -> Option<Work> {
        if let Some(pending) = self.pop_requested(worker) { return Some(Work::Pipeline(pending)); }
        if let Some(work) = self.pop_cold_range(worker, 0, GRAPHICS_SCAN) {
            return Some(work);
        }
        static INDEXED: OnceLock<bool> = OnceLock::new();
        if *INDEXED.get_or_init(|| crate::enabled_by_default("DAIRI_PIPELINE_COLD_INDEX")) {
            let stages = self.cold_stages.get_or_insert_with(|| {
                let mut stages = ColdStages::default();
                for lane in [&self.compute_queued, &self.preload_drawn, &self.preload_shadows,
                    &self.preload_other, &self.queued]
                {
                    for p in lane.iter().skip(GRAPHICS_SCAN) {
                        if p.queue_state.load(Ordering::Relaxed) == QUEUED {
                            stages.add(p);
                        }
                    }
                }
                stages
            });
            while let Some((shader, key, quad)) = stages.pending.pop_front() {
                let translated = if quad { shader.quad.get().is_some() } else { shader.translated.get().is_some() };
                if !translated && !self.failed_preparation.contains(&key) && self.preparing.insert(key) {
                    return Some(Work::Shader { shader, key, quad, urgent: false });
                }
            }
        }
        // With no pending tail translations, a PSO outside the normal
        // window can still be ready. Keep the existing ready-work search.
        self.pop_cold_range(worker, GRAPHICS_SCAN, usize::MAX)
    }

    /// Only look beyond the normal window when no worker can claim useful
    /// work there. A block of permutations sharing a shader still in flight
    /// must not leave every other cold-build worker idle.
    fn pop_cold_range(&mut self, worker: usize, start: usize, limit: usize) -> Option<Work> {
        for lane in [&mut self.compute_queued, &mut self.preload_drawn, &mut self.preload_shadows,
            &mut self.preload_other, &mut self.queued]
        {
            while lane.front().is_some_and(|p| p.queue_state.load(Ordering::Relaxed) != QUEUED) {
                lane.pop_front();
            }
            let mut prepare = None;
            let mut ready = None;
            for (at, pending) in lane.iter().enumerate().skip(start).take(limit) {
                if pending.queue_state.load(Ordering::Relaxed) != QUEUED { continue; }
                let mut missing = false;
                for (shader, key) in pending.shaders.iter().zip(pending.stage_keys()) {
                    if !matches!(shader.stage, "compute" | "vertex" | "pixel" | "mesh") { continue; }
                    let quad = key & 1 != 0;
                    let translated = if quad { shader.quad.get().is_some() } else { shader.translated.get().is_some() };
                    if translated || self.failed_preparation.contains(&key) { continue; }
                    missing = true;
                    if prepare.is_none() && !self.preparing.contains(&key) {
                        prepare = Some((shader.clone(), key, quad));
                    }
                }
                if start != 0 && prepare.is_some() { break; }
                if !missing {
                    ready.get_or_insert(at);
                    if !pending.stage_keys().any(|key| self.compiling.iter().any(|&(_, compiling)| compiling == key)) {
                        ready = Some(at);
                        break;
                    }
                }
            }
            if let Some(at) = ready {
                let p = lane.remove(at).unwrap();
                for key in p.stage_keys() {
                    if self.started.insert(key) { self.compiling.push((worker, key)); }
                }
                p.queue_state.store(MAKING, Ordering::Relaxed);
                return Some(Work::Pipeline(p));
            }
            if let Some((shader, key, quad)) = prepare {
                self.preparing.insert(key);
                return Some(Work::Shader { shader, key, quad, urgent: false });
            }
        }
        None
    }

    /// The first queued graphics pipeline in `lane` none of whose shaders
    /// another worker is compiling for the first time, within [`GRAPHICS_SCAN`]
    /// of the front; else the front one (larpcity/larp#4434: -14% cold CPU).
    fn pop_from_graphics(
        lane: &mut VecDeque<Arc<Pending>>,
        compiling: &[(usize, usize)],
    ) -> Option<Arc<Pending>> {
        while lane.front().is_some_and(|p| p.queue_state.load(Ordering::Relaxed) != QUEUED) {
            lane.pop_front();
        }
        let at = if compiling.is_empty() {
            0
        } else {
            lane.iter()
                .take(GRAPHICS_SCAN)
                .position(|p| {
                    p.queue_state.load(Ordering::Relaxed) == QUEUED
                        && !p.stage_keys().any(|k| compiling.iter().any(|&(_, c)| c == k))
                })
                .unwrap_or(0)
        };
        lane.remove(at)
    }
}

static QUEUE: Mutex<Queue> = Mutex::new(Queue::new());
/// Always-eligible workers (`worker < in_world_worker_cap()`) sleep here so
/// wakeups for queued/requested work can never be stolen by parked workers.
static AVAILABLE: Condvar = Condvar::new();
/// Workers eligible for `REQUESTED` work during gameplay (`cap <= worker < req_cap`)
/// sleep here so `QUEUED` pushes never waste a wakeup on them.
static REQ_AVAILABLE: Condvar = Condvar::new();
/// Burst workers (`worker >= req_cap`) only eligible during `bulk_building()`
/// sleep here so steady-state gameplay wakeups never hit an ineligible worker.
static BULK_AVAILABLE: Condvar = Condvar::new();

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkerLane {
    All,
    Requested,
    BulkOnly,
}

fn worker_lane(worker: usize, cap: usize, req_cap: usize) -> WorkerLane {
    if worker < cap {
        WorkerLane::All
    } else if worker < req_cap {
        WorkerLane::Requested
    } else {
        WorkerLane::BulkOnly
    }
}

fn wake_all() {
    // Pair phase changes with the mutex used to enter a condition wait.
    let _queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    AVAILABLE.notify_all();
    REQ_AVAILABLE.notify_all();
    BULK_AVAILABLE.notify_all();
}

/// Queues `p`, or puts it ahead of the queued for a draw that asks. Queue
/// changes and worker claims happen under the same lock.
fn dependency_mode() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| crate::enabled_by_default("DAIRI_PIPELINE_PRETRANSLATE")
        && crate::enabled_by_default("DAIRI_PIPELINE_DEPENDENCIES"))
}

fn start(p: &Arc<Pending>, priority: u8) {
    // An ask looks under the lock ([`Queue::push`]): a worker may be about
    // to release the pipeline it is making ([`Pending::make`]).
    if priority != REQUESTED && p.queue_state.load(Ordering::Relaxed) >= priority {
        return;
    }
    if !workers() {
        if p.queue_state.swap(MAKING, Ordering::Relaxed) == NOT_QUEUED {
            p.make();
        }
        return;
    }
    if dependency_mode() && priority == QUEUED && !p.computes() && !p.should_preload_keep()
        && p.asked.load(Ordering::Relaxed) == u64::MAX && super::manifest::mode() == super::manifest::Mode::On
    {
        let skip = super::manifest::expected(&p.key).as_deref().is_some_and(super::blobs::on_disk);
        p.warm_candidate.store(skip, Ordering::Relaxed);
    }
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(new) = queue.push(p, priority) {
        if new {
            PEAK.fetch_max(WAITING.fetch_add(1, Ordering::Relaxed) + 1, Ordering::Relaxed);
        }
        AVAILABLE.notify_one();
        if priority == REQUESTED || bulk_building() {
            REQ_AVAILABLE.notify_one();
        }
        if bulk_building() {
            BULK_AVAILABLE.notify_one();
        }
    }
}

/// How many pipeline workers may run concurrently during active gameplay
/// (`!bulk_building()`): `(logical / 6).clamp(1, 3)` (MiniXS #501 — 2 on 6C/12T),
/// overrideable via `LARP_IN_WORLD_PIPELINE_WORKERS`.
fn in_world_worker_cap() -> usize {
    static CAP: OnceLock<usize> = OnceLock::new();
    *CAP.get_or_init(|| {
        let logical = std::thread::available_parallelism().map_or(4, |n| n.get());
        let default = (logical / 6).clamp(1, 3);
        let cap = std::env::var("LARP_IN_WORLD_PIPELINE_WORKERS")
            .ok()
            .and_then(|s| s.trim().parse::<usize>().ok())
            .map(|n| n.max(1))
            .unwrap_or(default);
        tracing::info!(in_world_cap = cap, logical, "host pipeline workers: in-world concurrency cap");
        cap
    })
}

fn in_world_requested_cap() -> usize {
    static CAP: OnceLock<usize> = OnceLock::new();
    *CAP.get_or_init(|| {
        let logical = std::thread::available_parallelism().map_or(4, |n| n.get());
        (logical / 3).clamp(2, 3).max(in_world_worker_cap())
    })
}

/// Workers above the steady budget sleep between loading batches. They
/// remain available for the next render phase without a respawn.
fn burst_parked(index: usize, steady: usize, bulk: bool) -> bool {
    index >= steady && !bulk
}

fn next(worker: usize, steady: usize) -> Work {
    static PRETRANSLATE: OnceLock<bool> = OnceLock::new();
    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
    let lane = worker_lane(worker, in_world_worker_cap(), in_world_requested_cap());
    let mut checked_headroom = false;
    loop {
        let bulk = bulk_building();
        if burst_parked(worker, steady, bulk) {
            queue.done(worker);
            queue = BULK_AVAILABLE.wait(queue).unwrap_or_else(|e| e.into_inner());
            checked_headroom = false;
            continue;
        }
        if bulk && !checked_headroom {
            drop(queue);
            wait_for_commit_headroom(worker);
            queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
            checked_headroom = true;
            continue;
        }
        let cold = bulk && LISTED_QUEUED.load(Ordering::Acquire) && super::manifest::initially_empty()
            && *PRETRANSLATE.get_or_init(|| crate::enabled_by_default("DAIRI_PIPELINE_PRETRANSLATE"));
        if !cold && queue.cold_stages.is_some() {
            queue.cold_stages = None;
        }
        let work = if dependency_mode() && (bulk || lane != WorkerLane::BulkOnly) {
            queue.pop_dependency(worker, bulk || lane == WorkerLane::All)
        } else if cold {
            queue.pop_cold(worker)
        } else if bulk || lane == WorkerLane::All {
            queue.pop(worker).map(Work::Pipeline)
        } else if lane == WorkerLane::Requested {
            queue.pop_requested(worker).map(Work::Pipeline)
        } else {
            None
        };
        if let Some(work) = work { return work; }
        let cond = match lane {
            WorkerLane::All => &AVAILABLE,
            WorkerLane::Requested => &REQ_AVAILABLE,
            WorkerLane::BulkOnly => &BULK_AVAILABLE,
        };
        queue = cond.wait(queue).unwrap_or_else(|e| e.into_inner());
        checked_headroom = false;
    }
}

#[repr(C)]
struct MemoryStatusEx {
    dw_length: u32,
    dw_memory_load: u32,
    ull_total_phys: u64,
    ull_avail_phys: u64,
    ull_total_page_file: u64,
    ull_avail_page_file: u64,
    ull_total_virtual: u64,
    ull_avail_virtual: u64,
    ull_avail_extended_virtual: u64,
}

fn memory_status() -> Option<MemoryStatusEx> {
    unsafe extern "system" {
        fn GlobalMemoryStatusEx(lp_buffer: *mut MemoryStatusEx) -> i32;
    }
    let mut mem = MemoryStatusEx {
        dw_length: size_of::<MemoryStatusEx>() as u32,
        dw_memory_load: 0,
        ull_total_phys: 0,
        ull_avail_phys: 0,
        ull_total_page_file: 0,
        ull_avail_page_file: 0,
        ull_total_virtual: 0,
        ull_avail_virtual: 0,
        ull_avail_extended_virtual: 0,
    };
    // SAFETY: valid initialized MEMORYSTATUSEX with dw_length == 64.
    (unsafe { GlobalMemoryStatusEx(&mut mem) } != 0).then_some(mem)
}

/// Installed physical RAM in GiB (rounded down), or `None` if unavailable.
pub(super) fn total_ram_gib() -> Option<u64> {
    memory_status().filter(|m| m.ull_total_phys > 0).map(|m| m.ull_total_phys >> 30)
}

/// The most pipeline workers a PC's physical memory lets compile concurrently
/// (~400–600 MB driver working set each; 32 GiB capped at 8 so PCs with
/// background apps open do not exhaust physical RAM and thrash the pagefile, #239).
fn memory_cap(ram_gib: Option<u64>) -> usize {
    match ram_gib {
        Some(gb) if gb <= 16 => 4,
        Some(gb) if gb <= 24 => 6,
        Some(gb) if gb <= 32 => 8,
        Some(gb) if gb <= 64 => 16,
        Some(_) => 24,
        None => 8,
    }
}

/// Steady worker count: three quarters of logical processors, capped by RAM.
fn default_workers_for(logical: usize, ram_gib: Option<u64>) -> usize {
    (logical * 3 / 4).clamp(2, 24).min(memory_cap(ram_gib)).max(2)
}

/// Startup menu-hold burst worker count: up to 100% of logical processors
/// (capped at 24 and by RAM) while the title waits at its menu; extra workers
/// past `steady` exit once the hold ends (`larpcity/larp`).
/// Workers while the title is held: all logical processors but two (the
/// title's waiting thread and the system's), capped by [`held_memory_cap`],
/// and never fewer than the steady count.
fn hold_workers_for(logical: usize, ram_gib: Option<u64>) -> usize {
    logical.saturating_sub(2).max(2).min(held_memory_cap(ram_gib)).max(default_workers_for(logical, ram_gib))
}

/// The most workers while the title is held. Nothing of the title runs
/// then, so more of the PC's memory is the compilers' than in play
/// ([`memory_cap`]); the commit ceiling still throttles them
/// (`wait_for_commit_headroom`). A 16 GB PC keeps its 4.
fn held_memory_cap(ram_gib: Option<u64>) -> usize {
    match ram_gib {
        Some(gb) if gb <= 16 => 4,
        Some(gb) if gb <= 24 => 8,
        Some(gb) if gb <= 32 => 14,
        Some(gb) if gb <= 64 => 24,
        Some(_) => 30,
        None => 8,
    }
}

/// How many workers make pipelines: returns `(steady, while_held)`.
/// `LARP_PIPELINE_WORKERS` (or `LARP_PRELOAD_THREADS` / `LARP_PRELOAD_CPU`:
/// `low`, `medium`, `high`, `max`, or a number) overrides both counts.
fn worker_count() -> (usize, usize) {
    let logical = std::thread::available_parallelism().map_or(4, |n| n.get());
    let ram_gib = total_ram_gib();
    let env_val = std::env::var("LARP_PIPELINE_WORKERS")
        .or_else(|_| std::env::var("LARP_PRELOAD_THREADS"))
        .or_else(|_| std::env::var("LARP_PRELOAD_CPU"))
        .ok();
    let asked = match env_val.as_deref().map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("low") => Some((logical / 4).max(1)),
        Some("medium" | "med") => Some((logical / 2).max(2)),
        Some("high") => Some((logical * 3 / 4).clamp(2, 24)),
        Some("max" | "full") => Some(logical.clamp(2, 32)),
        Some(n) => n.parse::<usize>().ok().map(|v| v.clamp(1, 32)),
        None => None,
    };
    let (steady, while_held) = match asked {
        Some(n) => (n, n),
        None => {
            let (s, h) = (default_workers_for(logical, ram_gib), hold_workers_for(logical, ram_gib));
            if crate::host::host().is_some_and(|host| host.is_amd_rdna2_or_navi33()) {
                (s.min(2), h.min(4))
            } else {
                (s, h)
            }
        }
    };
    let workers = std::env::var("LARP_IN_WORLD_PIPELINE_WORKERS")
        .ok().and_then(|n| n.trim().parse::<usize>().ok())
        .map_or(steady, |n| n.clamp(1, while_held.max(1)));
    tracing::info!(workers, while_held, logical, ram_gib = ?ram_gib, "host pipeline workers: started");
    (workers, while_held)
}

/// Tightest of Windows virtual commit headroom (`ullAvailPageFile`) and
/// physical free RAM (`ullAvailPhys`): monitoring both prevents high-core
/// compile bursts from exhausting physical RAM and disk-thrashing a System
/// Managed pagefile while virtual commit still looks healthy (#239).
fn avail_memory_headroom() -> Option<(u64, u64)> {
    memory_status().map(|m| (m.ull_avail_page_file, m.ull_avail_phys))
}

/// The commit/physical RAM headroom under which bulk compilation is throttled to
/// [`THROTTLED_WORKERS`] ([`wait_for_commit_headroom`], and offline
/// [`effective_compile_slots`]).
const COMMIT_LOW_BYTES: u64 = 2 << 30;
/// The workers that keep compiling while memory headroom is low.
const THROTTLED_WORKERS: usize = 2;
/// Minimum compile commit ceiling (6 GiB, protecting 16 GB PCs while allowing
/// LLVM/driver compiles to finish cleanly).
const MIN_COMPILE_COMMIT_BYTES: u64 = 6 << 30;

/// Computes the universal process private-commit ceiling for shader/pipeline
/// compilation (`DAIRI_MAX_COMPILE_COMMIT_MB` / `LARP_MAX_COMPILE_COMMIT_MB`,
/// else [`compile_commit_pct`] of physical RAM, at least 6 GiB, or 12 GiB if
/// RAM cannot be queried).
fn compile_commit_ceiling_for(total_phys: Option<u64>, override_mb: Option<&str>) -> u64 {
    if let Some(raw) = override_mb
        && let Ok(mb) = raw.trim().parse::<u64>()
        && mb >= 2048
    {
        return mb.saturating_mul(1 << 20);
    }
    match total_phys {
        Some(phys) if phys > 0 => ((u128::from(phys) * u128::from(compile_commit_pct(phys))) / 100)
            .max(u128::from(MIN_COMPILE_COMMIT_BYTES)) as u64,
        _ => 12 << 30,
    }
}

/// The share of physical RAM the compile ceiling is: 55% on PCs of 16 GB
/// or less (vodka#1885), whose title, driver and browser leave the least
/// for the driver's compilers before Windows pages over a long session;
/// 60% on the others, as before.
fn compile_commit_pct(total_phys: u64) -> u64 {
    if total_phys >> 30 <= 16 { 55 } else { 60 }
}

pub(crate) fn compile_commit_ceiling() -> u64 {
    static CEILING: OnceLock<u64> = OnceLock::new();
    *CEILING.get_or_init(|| {
        let total = memory_status().map(|m| m.ull_total_phys);
        let raw = crate::env_var("MAX_COMPILE_COMMIT_MB").ok();
        let ceiling = compile_commit_ceiling_for(total, raw.as_deref());
        tracing::info!(
            ceiling_mb = ceiling >> 20,
            total_ram_mb = total.unwrap_or(0) >> 20,
            "host pipeline workers: universal compile commit ceiling"
        );
        ceiling
    })
}

/// Universal offline `--pipelines` worker cap scaled by physical RAM so 16–32 GB
/// PCs never exhaust commit/pagefile under parallel driver LLVM compilers (#1079 / #1025).
pub(crate) fn offline_worker_cap_for(logical: usize, ram_gib: Option<u64>) -> usize {
    let cpu_target = (logical * 3 / 4).clamp(2, 12);
    let ram_cap = match ram_gib {
        Some(gb) if gb <= 16 => 4,
        Some(gb) if gb <= 24 => 5,
        Some(gb) if gb <= 32 => 6,
        Some(_) => 12,
        None => 6,
    };
    cpu_target.min(ram_cap).max(1)
}

pub(crate) fn offline_worker_cap(logical: usize) -> usize {
    offline_worker_cap_for(logical, total_ram_gib())
}

/// How many of `max_threads` compile threads may run concurrently given BOTH
/// Windows headroom (`avail_commit`, `avail_phys`) AND the process's real
/// committed private bytes (`private_commit` vs `ceiling`). When process
/// `PrivateUsage` hits >= 80% of `ceiling`, hard-throttles to 1 worker even if
/// System-Managed Pagefile reports hundreds of GiB free (#1079 / #1025).
pub(crate) fn compile_slots_with_commit(
    max_threads: usize,
    avail_commit: Option<u64>,
    avail_phys: Option<u64>,
    private_commit: u64,
    ceiling: u64,
) -> usize {
    let max = max_threads.max(1);
    let soft_ceiling = ((u128::from(ceiling) * 80) / 100) as u64;
    if ceiling > 0 && private_commit >= soft_ceiling {
        return 1;
    }
    if avail_commit.is_some_and(|h| h < COMMIT_LOW_BYTES)
        || avail_phys.is_some_and(|h| h < COMMIT_LOW_BYTES)
    {
        return max.min(THROTTLED_WORKERS);
    }
    max
}

/// How many of `max_threads` offline compile threads (`larp` `translate` /
/// `prepare-shaders --pipelines`) may compile at once with
/// `commit_headroom` bytes left: all of them when it is not known or at
/// [`COMMIT_LOW_BYTES`] and over, [`THROTTLED_WORKERS`] under it, as a
/// run's bulk compile ([`wait_for_commit_headroom`]). Never none.
#[cfg(test)]
pub(crate) fn effective_compile_slots(max_threads: usize, commit_headroom: Option<u64>) -> usize {
    compile_slots_with_commit(max_threads, commit_headroom, commit_headroom, 0, 0)
}

/// Issue #129 / #239 / #1079 / #1025: during bulk first-time pipeline compilation,
/// throttle extra workers whenever Windows commit/physical headroom drops below
/// 2 GiB OR this process's own `PrivateUsage` crosses 80% of the universal
/// compile commit ceiling (immune to System-Managed 120 GB pagefile growth).
/// Under private-commit pressure, throttles down to 1 active compiler (`worker >= 1`)
/// and trims the process working set so driver LLVM heaps drain safely.
/// Idle DXIL is reproducible from the persistent translation cache. Drop it
/// as the last admitted PSO releases it, before the compilation gate parks.
fn release_compile_uses(keys: Vec<usize>, worker: Option<usize>) {
    {
        let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(worker) = worker { queue.done(worker); }
        if !keys.is_empty() && let Some(graph) = queue.dependencies.as_mut() { graph.release(keys, true); }
    }
    // A draw-thread claim must not perform cache I/O after completing its PSO.
    if worker.is_some() { shed_compile_idle(crate::pressure::pressed()); }
}

fn shed_compile_idle(force: bool) {
    static SHEDDING: AtomicBool = AtomicBool::new(false);
    let budget = (compile_commit_ceiling() / 32).clamp(128 << 20, 768 << 20);
    if !force && super::resident_dxil_bytes() <= budget { return; }
    if SHEDDING.swap(true, Ordering::AcqRel) { return; }
    struct Trim;
    impl Drop for Trim { fn drop(&mut self) { SHEDDING.store(false, Ordering::Release); } }
    let _trim = Trim;
    let idle = QUEUE.lock().unwrap_or_else(|e| e.into_inner()).dependencies.as_mut()
        .map_or_else(Vec::new, |graph| graph.take_idle(if force { 32 } else { 8 }, force));
    for (shader, quad) in idle {
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            shader.shed_dxil_if_safe(quad);
            if !quad { shader.shed_unreplaced_if_safe(); }
        })).is_err() {
            tracing::warn!(hash = %shader.hash, "shader cache: pressure reclaim failed");
        }
    }
}

fn wait_for_commit_headroom(worker: usize) {
    const RESUME_BYTES: u64 = 3 << 30;
    const SAMPLE_STRIDE: u64 = 8;

    static CHECKS: AtomicU64 = AtomicU64::new(0);
    static THROTTLED: AtomicBool = AtomicBool::new(false);
    static WARNED: AtomicBool = AtomicBool::new(false);

    if worker == 0 {
        return;
    }
    let already = THROTTLED.load(Ordering::Relaxed);
    if !already && !CHECKS.fetch_add(1, Ordering::Relaxed).is_multiple_of(SAMPLE_STRIDE) {
        return;
    }
    let ceiling = compile_commit_ceiling();
    let soft_ceiling = ((u128::from(ceiling) * 80) / 100) as u64;
    let resume_ceiling = ((u128::from(ceiling) * 70) / 100) as u64;
    let mut priv_commit = crate::host::private_commit();
    let over_private = ceiling > 0 && priv_commit >= soft_ceiling;

    let headroom = avail_memory_headroom();
    let (mut commit, mut phys) = headroom.unwrap_or((u64::MAX, u64::MAX));
    let low_headroom = headroom.is_some() && (commit < COMMIT_LOW_BYTES || phys < COMMIT_LOW_BYTES);

    // Workers 1..THROTTLED_WORKERS only pause under private-commit ceiling pressure;
    // workers >= THROTTLED_WORKERS pause under either headroom or private-commit pressure.
    if !over_private && (worker < THROTTLED_WORKERS || (!already && !low_headroom)) {
        return;
    }
    if !already && !over_private && !low_headroom {
        return;
    }
    shed_compile_idle(true);
    THROTTLED.store(true, Ordering::Relaxed);
    if over_private {
        crate::host::trim_working_set();
    }
    if !WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            avail_commit_mb = commit >> 20,
            avail_phys_mb = phys >> 20,
            private_commit_mb = priv_commit >> 20,
            ceiling_mb = ceiling >> 20,
            "host pipeline workers: memory/commit ceiling reached; throttling bulk compile until memory drains"
        );
    }
    while bulk_building() {
        let priv_hot = ceiling > 0 && priv_commit >= resume_ceiling;
        let head_low = worker >= THROTTLED_WORKERS
            && headroom.is_some()
            && (commit < RESUME_BYTES || phys < RESUME_BYTES);
        if !priv_hot && !head_low {
            break;
        }
        shed_compile_idle(true);
        std::thread::sleep(Duration::from_millis(100));
        priv_commit = crate::host::private_commit();
        if let Some((c, p)) = avail_memory_headroom() {
            commit = c;
            phys = p;
        } else if !priv_hot {
            break;
        }
    }
    THROTTLED.store(false, Ordering::Relaxed);
}

/// Whether bulk startup/loading pipeline compilation is active (menu hold or
/// render-phase wait, before gameplay). During bulk builds workers run at
/// normal priority so Alt-Tabbing to another app (like a browser) does not
/// starve or EcoQoS-throttle compilation; during gameplay they drop back to
/// below-normal so stray compiles never preempt title render/audio threads.
/// The blob writers follow it too (`super::blobs`).
pub(super) fn bulk_building() -> bool {
    HOLD.load(Ordering::Relaxed) || AT_PHASES.load(Ordering::Relaxed)
}

/// Keeps a pipeline worker (or a blob writer, `super::blobs`) at
/// `THREAD_PRIORITY_NORMAL` during bulk startup /
/// loading builds (`bulk == true`) and `THREAD_PRIORITY_BELOW_NORMAL` during
/// gameplay (`bulk == false`), avoiding redundant syscalls in steady state.
pub(super) fn sync_worker_priority(bulk: bool, current_bulk: &mut Option<bool>) {
    if *current_bulk == Some(bulk) {
        return;
    }
    *current_bulk = Some(bulk);
    // SAFETY: a plain call on our own thread.
    unsafe {
        use windows::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_BELOW_NORMAL,
            THREAD_PRIORITY_NORMAL,
        };
        let prio = if bulk { THREAD_PRIORITY_NORMAL } else { THREAD_PRIORITY_BELOW_NORMAL };
        let _ = SetThreadPriority(GetCurrentThread(), prio);
    }
    crate::host::background_thread(!bulk);
}

/// Opt-in driver shader compiler thread throttling (`LARP_THROTTLE_NV_COMPILER=1`).
/// Disabled by default: lowering `"D3D Background Thread 0..N"` below `NORMAL`
/// causes multi-second priority-inversion stalls whenever `larp-list-*` waits
/// synchronously inside `CreateGraphicsPipelineState`.
fn sync_driver_compiler_priority(bulk: bool) {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    if !*ENABLED.get_or_init(|| {
        std::env::var("LARP_THROTTLE_NV_COMPILER")
            .is_ok_and(|v| v.trim() == "1" || v.trim().eq_ignore_ascii_case("on"))
    }) {
        return;
    }
    #[cfg(all(windows, target_arch = "x86_64"))]
    {
        use std::collections::HashMap;
        use std::ffi::c_void;
        use std::sync::atomic::AtomicU64;
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE, LocalFree};
        use windows_sys::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First,
            Thread32Next,
        };
        use windows_sys::Win32::System::LibraryLoader::GetModuleHandleA;
        use windows_sys::Win32::System::ProcessStatus::{K32GetModuleInformation, MODULEINFO};
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, GetCurrentProcessId, OpenThread, SetThreadPriority,
            THREAD_PRIORITY_BELOW_NORMAL, THREAD_PRIORITY_NORMAL,
            THREAD_QUERY_LIMITED_INFORMATION, THREAD_SET_LIMITED_INFORMATION,
        };

        #[link(name = "ntdll", kind = "raw-dylib")]
        unsafe extern "system" {
            fn NtQueryInformationThread(
                thread: *mut c_void,
                class: u32,
                info: *mut c_void,
                len: u32,
                ret_len: *mut u32,
            ) -> i32;
        }

        #[link(name = "kernelbase", kind = "raw-dylib")]
        unsafe extern "system" {
            fn GetThreadDescription(thread: *mut c_void, description: *mut *mut u16) -> i32;
        }

        // Throttle periodic sweeps to at most once every 5s when the state didn't change.
        static LAST_STATE: AtomicU8 = AtomicU8::new(u8::MAX);
        static LAST_SWEEP_MS: AtomicU64 = AtomicU64::new(0);
        static LAST_CHANGED: AtomicUsize = AtomicUsize::new(0);
        static START: OnceLock<Instant> = OnceLock::new();
        let now_ms = START.get_or_init(Instant::now).elapsed().as_millis() as u64;
        let want_state = u8::from(bulk);
        let prev_state = LAST_STATE.load(Ordering::Relaxed);
        let prev_ms = LAST_SWEEP_MS.load(Ordering::Relaxed);
        if prev_state == want_state && now_ms.saturating_sub(prev_ms) < 5_000 {
            return;
        }
        LAST_SWEEP_MS.store(now_ms, Ordering::Relaxed);
        LAST_STATE.store(want_state, Ordering::Relaxed);

        let module_range = |name: &std::ffi::CStr| -> Option<(usize, usize)> {
            // SAFETY: querying module bounds in our own process.
            unsafe {
                let h = GetModuleHandleA(name.as_ptr().cast());
                if h.is_null() {
                    return None;
                }
                let mut mi: MODULEINFO = std::mem::zeroed();
                if K32GetModuleInformation(
                    GetCurrentProcess(),
                    h,
                    &mut mi,
                    size_of::<MODULEINFO>() as u32,
                ) == 0
                {
                    return None;
                }
                let base = mi.lpBaseOfDll as usize;
                Some((base, base.saturating_add(mi.SizeOfImage as usize)))
            }
        };

        let nvcomp = module_range(c"nvgpucomp64.dll");
        let nvwgf = module_range(c"nvwgf2umx.dll");

        // Enumerate all threads belonging to our own process via ToolHelp32.
        let me = unsafe { GetCurrentProcessId() };
        let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
        if snap == INVALID_HANDLE_VALUE || snap.is_null() {
            return;
        }
        let mut tids: Vec<u32> = Vec::with_capacity(128);
        let mut entry: THREADENTRY32 = unsafe { std::mem::zeroed() };
        entry.dwSize = size_of::<THREADENTRY32>() as u32;
        if unsafe { Thread32First(snap, &mut entry) } != 0 {
            loop {
                if entry.th32OwnerProcessID == me && entry.th32ThreadID != 0 {
                    tids.push(entry.th32ThreadID);
                }
                entry.dwSize = size_of::<THREADENTRY32>() as u32;
                if unsafe { Thread32Next(snap, &mut entry) } == 0 {
                    break;
                }
            }
        }
        unsafe { CloseHandle(snap) };

        // UTF-16 prefix for "D3D Background Thread" (D3D12Core.dll background shader compiler pool).
        const D3D_BG_PREFIX: &[u16] = &[
            b'D' as u16, b'3' as u16, b'D' as u16, b' ' as u16,
            b'B' as u16, b'a' as u16, b'c' as u16, b'k' as u16,
            b'g' as u16, b'r' as u16, b'o' as u16, b'u' as u16,
            b'n' as u16, b'd' as u16, b' ' as u16, b'T' as u16,
            b'h' as u16, b'r' as u16, b'e' as u16, b'a' as u16,
            b'd' as u16,
        ];

        // Inspect thread descriptions ("D3D Background Thread *") and Win32 start addresses.
        const THREAD_QUERY_SET_WIN32_START_ADDRESS: u32 = 9;
        let mut direct_targets: Vec<u32> = Vec::new();
        let mut d3d_bg_count = 0usize;
        let mut nvwgf_by_start: HashMap<usize, Vec<u32>> = Default::default();
        for tid in tids {
            // SAFETY: querying description and start address of a thread in our own process.
            let h = unsafe { OpenThread(THREAD_QUERY_LIMITED_INFORMATION, 0, tid) };
            if h.is_null() {
                continue;
            }
            let mut desc_ptr: *mut u16 = std::ptr::null_mut();
            let mut matched_desc = false;
            if unsafe { GetThreadDescription(h, &mut desc_ptr) } >= 0 && !desc_ptr.is_null() {
                // SAFETY: GetThreadDescription returns a NUL-terminated UTF-16 string.
                unsafe {
                    let mut len = 0usize;
                    while len < D3D_BG_PREFIX.len() && *desc_ptr.add(len) != 0 {
                        len += 1;
                    }
                    if len == D3D_BG_PREFIX.len()
                        && std::slice::from_raw_parts(desc_ptr, len) == D3D_BG_PREFIX
                    {
                        matched_desc = true;
                    }
                    LocalFree(desc_ptr.cast());
                }
            }
            if matched_desc {
                unsafe { CloseHandle(h) };
                direct_targets.push(tid);
                d3d_bg_count += 1;
                continue;
            }
            let mut start_addr = 0usize;
            let st = unsafe {
                NtQueryInformationThread(
                    h,
                    THREAD_QUERY_SET_WIN32_START_ADDRESS,
                    (&raw mut start_addr).cast(),
                    size_of::<usize>() as u32,
                    std::ptr::null_mut(),
                )
            };
            unsafe { CloseHandle(h) };
            if st < 0 || start_addr == 0 {
                continue;
            }
            if nvcomp.is_some_and(|(lo, hi)| start_addr >= lo && start_addr < hi) {
                direct_targets.push(tid);
            } else if nvwgf.is_some_and(|(lo, hi)| start_addr >= lo && start_addr < hi) {
                nvwgf_by_start.entry(start_addr).or_default().push(tid);
            }
        }
        for (_addr, group) in nvwgf_by_start {
            if group.len() >= 3 {
                direct_targets.extend(group);
            }
        }
        if direct_targets.is_empty() {
            return;
        }
        static IN_WORLD_PRIO: OnceLock<i32> = OnceLock::new();
        let in_world_prio = *IN_WORLD_PRIO.get_or_init(|| {
            std::env::var("LARP_NV_COMPILER_PRIO")
                .ok()
                .and_then(|s| s.trim().parse::<i32>().ok())
                .map(|p| p.clamp(-15, 0))
                .unwrap_or(THREAD_PRIORITY_BELOW_NORMAL)
        });
        let target_prio = if bulk { THREAD_PRIORITY_NORMAL } else { in_world_prio };
        let mut changed = 0usize;
        for tid in direct_targets {
            let h = unsafe { OpenThread(THREAD_SET_LIMITED_INFORMATION, 0, tid) };
            if !h.is_null() {
                if unsafe { SetThreadPriority(h, target_prio) } != 0 {
                    changed += 1;
                }
                unsafe { CloseHandle(h) };
            }
        }
        let prev_changed = LAST_CHANGED.swap(changed, Ordering::Relaxed);
        if changed > 0 && (prev_state != want_state || prev_changed != changed) {
            tracing::info!(
                threads = changed,
                d3d_bg = d3d_bg_count,
                bulk,
                priority = target_prio,
                "D3D12/NVIDIA driver shader compiler pool priority adjusted"
            );
        }
    }
}

/// Starts the workers ([`worker_count`]) on first use.
fn workers() -> bool {
    static RUNNING: OnceLock<bool> = OnceLock::new();
    *RUNNING.get_or_init(|| {
        let mut running = false;
        let (steady, while_held) = worker_count();
        let cpu_sets = crate::governor::compiler_sets();
        tracing::info!(eligible_cpu_sets = cpu_sets.len(), "pipeline workers: topology placement");
        for i in 0..while_held {
            let cpu_set = cpu_sets.get(i).copied();
            let spawned = std::thread::Builder::new()
                .name(format!("larp-pipelines-{i}"))
                .spawn(move || {
                    crate::host::disable_thread_power_throttling();
                    crate::governor::register(crate::governor::Class::Background);
                    if crate::deadline::enabled() { let _ = crate::deadline::Producer::register(); }
                    // Its blobs wait for room in the writers' queue; a
                    // title thread's do not (`super::blobs::queue`).
                    super::blobs::waits_for_room();
                    let mut current_bulk = None;
                    sync_worker_priority(bulk_building(), &mut current_bulk);
                    let mut placed_bulk = current_bulk == Some(true);
                    if let Some(cpu) = cpu_set && placed_bulk { let _ = crate::governor::place_compiler(Some(cpu)); }
                    loop {
                        let asked = Instant::now();
                        let work = next(i, steady);
                        let bulk = bulk_building();
                        sync_worker_priority(bulk, &mut current_bulk);
                        if bulk != placed_bulk && let Some(cpu) = cpu_set {
                            let _ = crate::governor::place_compiler(bulk.then_some(cpu));
                            placed_bulk = bulk;
                        }
                        if !bulk { sync_driver_compiler_priority(false); }
                        let p = match work {
                            Work::Pipeline(p) => p,
                            Work::Shader { shader, key, quad, urgent } => {
                                if urgent { sync_worker_priority(true, &mut current_bulk); }
                                let began = Instant::now();
                                BUSY.fetch_add(1, Ordering::Relaxed);
                                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                                    if quad { shader.quad_translated(); } else { shader.translated(); }
                                }));
                                BUSY.fetch_sub(1, Ordering::Relaxed);
                                WORKER_NS[0].fetch_add((began - asked).as_nanos() as u64, Ordering::Relaxed);
                                WORKER_NS[1].fetch_add(began.elapsed().as_nanos() as u64, Ordering::Relaxed);
                                if result.is_err() {
                                    tracing::error!(hash = %shader.hash, quad, "shader stage producer panicked");
                                    if quad { let _ = shader.quad.set(None); } else { let _ = shader.translated.set(None); }
                                }
                                {
                                    let mut queue = QUEUE.lock().unwrap_or_else(|e| e.into_inner());
                                    if let Some(graph) = &mut queue.dependencies {
                                        graph.complete(key, result.is_err());
                                    } else {
                                        queue.preparing.remove(&key);
                                        if result.is_err() { queue.failed_preparation.insert(key); }
                                    }
                                }
                                sync_worker_priority(bulk_building(), &mut current_bulk);
                                wake_all();
                                continue;
                            }
                        };
                        let began = Instant::now();
                        let guard = MakeGuard::enter(&p, Some(i), &BUSY);
                        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            p.make();
                        }));
                        let ns = |d: Duration| u64::try_from(d.as_nanos()).unwrap_or(u64::MAX);
                        WORKER_NS[0].fetch_add(ns(began - asked), Ordering::Relaxed);
                        WORKER_NS[1].fetch_add(ns(began.elapsed()), Ordering::Relaxed);
                        match res {
                            Ok(()) => guard.finish(),
                            Err(_) => {
                                tracing::error!(
                                    worker = i,
                                    key = p.key(),
                                    shaders = ?p.shaders,
                                    "pipeline worker panicked while compiling; recovering worker and unblocking waiters"
                                );
                                drop(guard);
                            }
                        }
                    }
                });
            if let Err(e) = spawned {
                tracing::warn!(error = %e, "host pipeline workers: one not started");
            } else {
                WORKERS.fetch_add(1, Ordering::Relaxed);
                running = true;
            }
        }
        running
    })
}

/// The workers' time since the start, in ns: waiting for a pipeline to
/// make, and making them (of which the translations' and the host's are
/// `TRANSLATION_NS` and the blobs' counts). Read by [`say_drained`].
static WORKER_NS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The most pipelines waiting at once since the workers last ran out.
static PEAK: AtomicU64 = AtomicU64::new(0);

/// The workers ran out of work: the "host pipelines: all made" line, after
/// a batch of 10 or more.
fn say_drained() {
    use super::blobs::{LOADED, MADE};
    let peak = PEAK.swap(0, Ordering::Relaxed);
    if peak >= 10 {
        super::shed_dxil();
        tracing::debug!(
            made = MADE.load(Ordering::Relaxed),
            loaded = LOADED.load(Ordering::Relaxed),
            made_by_title_threads = MADE_HERE.load(Ordering::Relaxed),
            kept_for_draws = KEPT_FOR_DRAWS.load(Ordering::Relaxed),
            kept_preloaded = KEPT_PRELOADED.load(Ordering::Relaxed),
            preload_ram_skipped = PRELOAD_RAM_SKIPPED.load(Ordering::Relaxed),
            kept_compute = KEPT_COMPUTE.load(Ordering::Relaxed),
            released_unasked = RELEASED.load(Ordering::Relaxed),
            not_made_blob_on_disk = super::blobs::PASSED_OVER.load(Ordering::Relaxed),
            manifest_skipped = super::manifest::SKIPPED.load(Ordering::Relaxed),
            lasting_waits_kept = KEPT[0].load(Ordering::Relaxed),
            lasting_waits_lost = KEPT[1].load(Ordering::Relaxed),
            lasting_wait_ms = KEPT_MS.load(Ordering::Relaxed),
            created_graphics = CREATED[0].load(Ordering::Relaxed),
            created_compute = CREATED[1].load(Ordering::Relaxed),
            short_wait_episodes = SHORT[0].load(Ordering::Relaxed),
            short_wait_episode_ms = SHORT[1].load(Ordering::Relaxed),
            watchdog_feeds = FEEDS.load(Ordering::Relaxed),
            resident_gb = format_args!("{:.1}", crate::host::private_resident() as f64 / 1e9),
            workers_waiting_s = WORKER_NS[0].load(Ordering::Relaxed) / 1_000_000_000,
            workers_making_s = WORKER_NS[1].load(Ordering::Relaxed) / 1_000_000_000,
            translating_s = super::TRANSLATION_NS[0].load(Ordering::Relaxed) / 1_000_000_000,
            waiting_for_translations_s =
                super::TRANSLATION_NS[1].load(Ordering::Relaxed) / 1_000_000_000,
            "host pipelines: all made"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1 << 30;

    #[test]
    fn dependency_queue_unblocks_shared_stages_and_promotes_foreground() {
        let shader = |hash: &str| Arc::new(Shader { stage: "compute", hash: hash.into(), cull: false,
            container: Vec::new(), builder_spilled: OnceLock::new(), translated: OnceLock::new(),
            unreplaced: OnceLock::new(), quad: OnceLock::new() });
        let a = shader("a"); let b = shader("b");
        let first = Arc::new(Pending::new(vec![a.clone()], None));
        let shared = Arc::new(Pending::new(vec![a.clone()], None));
        let independent = Arc::new(Pending::new(vec![b.clone()], None));
        let mut queue = Queue::new();
        for p in [&first, &shared, &independent] { assert_eq!(queue.push(p, QUEUED), Some(true)); }
        let Some(Work::Shader { key, shader: picked, .. }) = queue.pop_dependency(0, true) else { panic!() };
        assert!(Arc::ptr_eq(&a, &picked));
        assert_eq!(queue.push(&shared, REQUESTED), Some(false));
        assert!(queue.pop_dependency(1, false).is_none(), "one stage producer per dependency");
        let Some(Work::Shader { key: b_key, shader: picked, .. }) = queue.pop_dependency(1, true) else { panic!() };
        assert!(Arc::ptr_eq(&b, &picked));
        assert!(queue.pop_dependency(2, true).is_none());
        a.translated.set(None).ok().unwrap();
        queue.dependencies.as_mut().unwrap().complete(key, false);
        let Some(Work::Pipeline(p)) = queue.pop_dependency(2, false) else { panic!() };
        assert!(Arc::ptr_eq(&p, &shared));
        b.translated.set(None).ok().unwrap();
        queue.dependencies.as_mut().unwrap().complete(b_key, false);
        let Some(Work::Pipeline(p)) = queue.pop_dependency(1, true) else { panic!() };
        assert!(Arc::ptr_eq(&p, &independent));
        let Some(Work::Pipeline(p)) = queue.pop_dependency(2, true) else { panic!() };
        assert!(Arc::ptr_eq(&p, &first));
        assert!(queue.pop_dependency(0, true).is_none());
    }

    #[test]
    fn dependency_queue_waits_for_normal_before_quad_translation() {
        let shader = Arc::new(Shader { stage: "pixel", hash: "a".into(), cull: false,
            container: Vec::new(), builder_spilled: OnceLock::new(), translated: OnceLock::new(),
            unreplaced: OnceLock::new(), quad: OnceLock::new() });
        let base = Arc::new(Pending::new(vec![shader.clone()], None));
        let variant = Arc::new(Pending::quad_of(&base));
        let mut queue = Queue::new();
        queue.push(&variant, REQUESTED);
        let Some(Work::Shader { key, quad: false, .. }) = queue.pop_dependency(0, false) else { panic!() };
        assert!(queue.pop_dependency(1, false).is_none());
        shader.translated.set(None).ok().unwrap();
        queue.dependencies.as_mut().unwrap().complete(key, false);
        let Some(Work::Shader { key, quad: true, .. }) = queue.pop_dependency(1, false) else { panic!() };
        shader.quad.set(None).ok().unwrap();
        queue.dependencies.as_mut().unwrap().complete(key, false);
        assert!(matches!(queue.pop_dependency(0, false), Some(Work::Pipeline(p)) if Arc::ptr_eq(&p, &variant)));
    }

    #[test]
    fn dependency_queue_retains_code_until_requeued_generation_finishes() {
        let shader = Arc::new(Shader { stage: "compute", hash: "a".into(), cull: false,
            container: Vec::new(), builder_spilled: OnceLock::new(), translated: OnceLock::new(),
            unreplaced: OnceLock::new(), quad: OnceLock::new() });
        shader.translated.set(None).ok().unwrap();
        let pending = Arc::new(Pending::new(vec![shader.clone()], None));
        let mut queue = Queue::new();
        assert_eq!(queue.push(&pending, QUEUED), Some(true));
        assert!(matches!(queue.pop_dependency(0, true), Some(Work::Pipeline(_))));
        let first = queue.dependencies.as_mut().unwrap().take_active(&pending);
        pending.queue_state.store(NOT_QUEUED, Ordering::Relaxed);
        assert_eq!(queue.push(&pending, REQUESTED), Some(true));
        assert!(matches!(queue.pop_dependency(1, false), Some(Work::Pipeline(_))));
        let graph = queue.dependencies.as_mut().unwrap();
        let second = graph.take_active(&pending);
        graph.release(first, true);
        assert!(graph.take_idle(4, false).is_empty());
        graph.release(second, true);
        let idle = graph.take_idle(4, false);
        assert_eq!(idle.len(), 1);
        assert!(Arc::ptr_eq(&idle[0].0, &shader));
    }

    #[test]
    fn cold_worker_queue_claims_distinct_translations_before_driver_work() {
        let shader = |hash: &str| Arc::new(Shader { stage: "compute", hash: hash.into(), cull: false,
            container: Vec::new(), builder_spilled: OnceLock::new(), translated: OnceLock::new(),
            unreplaced: OnceLock::new(), quad: OnceLock::new() });
        let a = shader("a"); let b = shader("b");
        let first = Arc::new(Pending::new(vec![a.clone()], None));
        let shared = Arc::new(Pending::new(vec![a.clone()], None));
        let independent = Arc::new(Pending::new(vec![b.clone()], None));
        let mut queue = Queue::new();
        for p in [&first, &shared, &independent] { assert_eq!(queue.push(p, QUEUED), Some(true)); }
        let Some(Work::Shader { key: a_key, shader, quad: false, .. }) = queue.pop_cold(0) else { panic!() };
        assert!(Arc::ptr_eq(&shader, &a));
        let Some(Work::Shader { key: b_key, shader, quad: false, .. }) = queue.pop_cold(1) else { panic!() };
        assert!(Arc::ptr_eq(&shader, &b));
        assert!(queue.pop_cold(2).is_none());
        assert!(a.translated.set(None).is_ok()); queue.preparing.remove(&a_key);
        let Some(Work::Pipeline(p)) = queue.pop_cold(2) else { panic!() };
        assert!(Arc::ptr_eq(&p, &first));
        let Some(Work::Pipeline(p)) = queue.pop_cold(0) else { panic!() };
        assert!(Arc::ptr_eq(&p, &shared));
        assert!(b.translated.set(None).is_ok()); queue.preparing.remove(&b_key);
        let Some(Work::Pipeline(p)) = queue.pop_cold(1) else { panic!() };
        assert!(Arc::ptr_eq(&p, &independent));
    }

    #[test]
    fn cold_queue_does_not_idle_behind_many_shared_shader_permutations() {
        let shader = |hash: &str| Arc::new(Shader { stage: "compute", hash: hash.into(), cull: false,
            container: Vec::new(), builder_spilled: OnceLock::new(), translated: OnceLock::new(),
            unreplaced: OnceLock::new(), quad: OnceLock::new() });
        let common = shader("shared");
        let independent = shader("independent");
        let mut queue = Queue::new();
        for _ in 0..GRAPHICS_SCAN + 4 {
            let pending = Arc::new(Pending::new(vec![common.clone()], None));
            assert_eq!(queue.push(&pending, QUEUED), Some(true));
        }
        let pending = Arc::new(Pending::new(vec![independent.clone()], None));
        assert_eq!(queue.push(&pending, QUEUED), Some(true));
        let Some(Work::Shader { shader, .. }) = queue.pop_cold(0) else { panic!() };
        assert!(Arc::ptr_eq(&shader, &common));
        let Some(Work::Shader { shader, .. }) = queue.pop_cold(1) else { panic!() };
        assert!(Arc::ptr_eq(&shader, &independent));
        // More cold variants can arrive after the first tail traversal.
        let late = Arc::new(Shader { stage: "compute", hash: "late".into(), cull: false,
            container: Vec::new(), builder_spilled: OnceLock::new(), translated: OnceLock::new(),
            unreplaced: OnceLock::new(), quad: OnceLock::new() });
        let pending = Arc::new(Pending::new(vec![late.clone()], None));
        assert_eq!(queue.push(&pending, QUEUED), Some(true));
        let Some(Work::Shader { shader, .. }) = queue.pop_cold(2) else { panic!() };
        assert!(Arc::ptr_eq(&shader, &late));
        assert!(queue.pop_cold(2).is_none());
    }

    #[test]
    fn selective_startup_keeps_blocking_dispatches_and_draw_history() {
        assert!(preload_on_creation(true, true, TIER_NONE));
        assert!(preload_on_creation(true, false, TIER_DRAWN));
        for tier in [TIER_NONE, TIER_NO_DEPTH_SHADOW, TIER_NO_DEPTH_OTHER] {
            assert!(!preload_on_creation(true, false, tier));
            assert!(preload_on_creation(false, false, tier));
        }
    }

    #[test]
    fn broad_graphics_retention_requires_an_explicit_request() {
        for raw in ["", "auto", "off", "0", "unknown"] {
            assert!(retention(raw) == Retention::Default);
        }
        assert!(retention(" BASE ") == Retention::Base);
        assert!(retention("all") == Retention::All);
    }

    #[test]
    fn offline_compile_slots_follow_the_bulk_throttle() {
        // Not known, or at the throttle's line and over: every thread.
        assert_eq!(effective_compile_slots(24, None), 24);
        assert_eq!(effective_compile_slots(24, Some(64 * GIB)), 24);
        assert_eq!(effective_compile_slots(24, Some(COMMIT_LOW_BYTES)), 24);
        // Under it: as many as a throttled run keeps compiling.
        assert_eq!(effective_compile_slots(24, Some(COMMIT_LOW_BYTES - 1)), THROTTLED_WORKERS);
        assert_eq!(effective_compile_slots(24, Some(0)), THROTTLED_WORKERS);
        // Never more than asked, never none.
        assert_eq!(effective_compile_slots(1, Some(0)), 1);
        assert_eq!(effective_compile_slots(0, None), 1);
        assert_eq!(effective_compile_slots(0, Some(0)), 1);
    }

    #[test]
    fn the_held_title_says_its_progress_and_time_left_to_the_launcher() {
        let secs = Duration::from_secs;
        // The first seconds: no time left promised.
        assert_eq!(progress_line(900, 80_000, secs(2)), "PROGRESS 900/80900 pipelines");
        assert_eq!(progress_line(0, 80_583, secs(30)), "PROGRESS 0/80583 pipelines");
        // Machine B's first start: 80,583 pipelines in 1,913 s, about 42 a
        // second; 600 s in at that rate, 55,349 left is 1,317 s.
        assert_eq!(progress_line(25_234, 55_349, secs(600)), "PROGRESS 25234/80583 pipelines eta_s=1317");
        // Done: nothing left.
        assert_eq!(progress_line(80_583, 0, secs(1_913)), "PROGRESS 80583/80583 pipelines eta_s=0");
        // Said to a standard output whose reader is gone: no panic.
        say_progress("PROGRESS 1/2 pipelines");
    }

    #[test]
    fn worker_counts_scale_with_cpu_and_ram() {
        // 16 GB PCs cap at 4 workers even on high-core CPUs.
        assert_eq!(default_workers_for(16, Some(15)), 4);
        assert_eq!(hold_workers_for(16, Some(15)), 4);
        // 32 GB, 12-thread PC: 8 steady (#239); held, all but two: 10.
        assert_eq!(default_workers_for(12, Some(31)), 8);
        assert_eq!(hold_workers_for(12, Some(31)), 10);
        // Both playtest machines, 32 GB and 16 threads: held with 8 workers,
        // Machine B's first start took 1,913,178 ms for 80,583 pipelines
        // with no commit throttling (launcher1.log 64 and 1874); now 14.
        assert_eq!(default_workers_for(16, Some(31)), 8);
        assert_eq!(hold_workers_for(16, Some(31)), 14);
        // An 8-thread 32 GB PC: 6 held; a 4-thread one keeps its steady 3.
        assert_eq!(hold_workers_for(8, Some(31)), 6);
        assert_eq!(hold_workers_for(4, Some(31)), default_workers_for(4, Some(31)).max(2));
        // 64 GB, 16-thread PC: 12 steady, 14 held.
        assert_eq!(default_workers_for(16, Some(63)), 12);
        assert_eq!(hold_workers_for(16, Some(63)), 14);
        // 128 GB, 32-thread PC: 24 steady and 30 held.
        assert_eq!(default_workers_for(32, Some(127)), 24);
        assert_eq!(hold_workers_for(32, Some(127)), 30);
        // The same burst workers become eligible for each loading batch.
        assert!(!burst_parked(15, 12, true));
        assert!(burst_parked(15, 12, false));
        assert!(!burst_parked(15, 12, true));
        assert!(!burst_parked(11, 12, false));
    }

    #[test]
    fn preload_no_depth_mode_parsing_and_ram_floors() {
        assert_eq!(parse_preload_no_depth_mode(None, false), PreloadNoDepthMode::Auto);
        assert_eq!(parse_preload_no_depth_mode(None, true), PreloadNoDepthMode::Drawn);
        assert_eq!(parse_preload_no_depth_mode(Some("all"), true), PreloadNoDepthMode::All);
        assert_eq!(parse_preload_no_depth_mode(Some("force"), false), PreloadNoDepthMode::Force);
        assert_eq!(parse_preload_no_depth_mode(Some("shadows"), false), PreloadNoDepthMode::Auto);
        assert_eq!(parse_preload_no_depth_mode(Some("drawn"), false), PreloadNoDepthMode::Drawn);
        assert_eq!(parse_preload_no_depth_mode(Some("0"), false), PreloadNoDepthMode::Off);
        assert_eq!(parse_preload_no_depth_mode(Some("off"), false), PreloadNoDepthMode::Off);

        // Auto preloads drawn and rts=0 shadow casters, skipping unseen non-shadow and graphics_depth.
        assert_eq!(preload_floor_for(PreloadNoDepthMode::Auto, TIER_NONE), None);
        assert_eq!(
            preload_floor_for(PreloadNoDepthMode::Auto, TIER_DRAWN),
            Some(PRELOAD_DRAWN_FLOOR_BYTES)
        );
        assert_eq!(
            preload_floor_for(PreloadNoDepthMode::Auto, TIER_NO_DEPTH_SHADOW),
            Some(PRELOAD_UNSEEN_FLOOR_BYTES)
        );
        assert_eq!(preload_floor_for(PreloadNoDepthMode::Auto, TIER_NO_DEPTH_OTHER), None);

        // All includes TIER_NO_DEPTH_OTHER at 4 GiB floor; Force lowers floor to 1.5 GiB.
        assert_eq!(
            preload_floor_for(PreloadNoDepthMode::All, TIER_NO_DEPTH_OTHER),
            Some(PRELOAD_UNSEEN_FLOOR_BYTES)
        );
        assert_eq!(
            preload_floor_for(PreloadNoDepthMode::Force, TIER_NO_DEPTH_OTHER),
            Some(PRELOAD_ALL_FLOOR_BYTES)
        );

        // Drawn skips both unseen tiers; Off skips all.
        assert_eq!(preload_floor_for(PreloadNoDepthMode::Drawn, TIER_NO_DEPTH_SHADOW), None);
        assert!(preload_floor_for(PreloadNoDepthMode::Drawn, TIER_DRAWN).is_some());
        assert_eq!(preload_floor_for(PreloadNoDepthMode::Off, TIER_DRAWN), None);

        // RAM headroom check enforces both commit and physical free RAM floors.
        assert!(headroom_allows_preload(Some((8 * GIB, 8 * GIB)), PRELOAD_UNSEEN_FLOOR_BYTES));
        assert!(!headroom_allows_preload(Some((3 * GIB, 8 * GIB)), PRELOAD_UNSEEN_FLOOR_BYTES));
        assert!(!headroom_allows_preload(Some((8 * GIB, 3 * GIB)), PRELOAD_UNSEEN_FLOOR_BYTES));
        assert!(headroom_allows_preload(None, PRELOAD_UNSEEN_FLOOR_BYTES));
    }

    #[test]
    fn worker_lanes_isolate_parked_workers_from_steady_wakeups() {
        assert_eq!(worker_lane(0, 2, 3), WorkerLane::All);
        assert_eq!(worker_lane(1, 2, 3), WorkerLane::All);
        assert_eq!(worker_lane(2, 2, 3), WorkerLane::Requested);
        assert_eq!(worker_lane(3, 2, 3), WorkerLane::BulkOnly);
        assert_eq!(worker_lane(7, 2, 3), WorkerLane::BulkOnly);
    }

    #[test]
    fn startup_watchdog_detects_zero_progress_and_resets_on_advancement() {
        assert_eq!(parse_watchdog_timeout(None), Some(Duration::from_secs(180)));
        assert_eq!(parse_watchdog_timeout(Some("0")), None);
        assert_eq!(parse_watchdog_timeout(Some("5")), Some(Duration::from_secs(10)));
        assert_eq!(parse_watchdog_timeout(Some("90")), Some(Duration::from_secs(90)));

        let t0 = Instant::now();
        let mut last_fin = 10;
        let mut last_prog = t0;
        let limit = Some(Duration::from_secs(30));

        // Still within window.
        assert!(!watchdog_stalled(
            5,
            10,
            &mut last_fin,
            &mut last_prog,
            t0 + Duration::from_secs(29),
            limit,
        ));
        // Exceeded window with zero progress.
        assert!(watchdog_stalled(
            5,
            10,
            &mut last_fin,
            &mut last_prog,
            t0 + Duration::from_secs(30),
            limit,
        ));
        // Progress resets clock.
        assert!(!watchdog_stalled(
            4,
            11,
            &mut last_fin,
            &mut last_prog,
            t0 + Duration::from_secs(31),
            limit,
        ));
        assert_eq!(last_fin, 11);
        // Empty queue never triggers watchdog.
        assert!(!watchdog_stalled(
            0,
            11,
            &mut last_fin,
            &mut last_prog,
            t0 + Duration::from_secs(1000),
            limit,
        ));
    }

    #[test]
    fn make_guard_unblocks_waiters_and_clears_counters_on_panic() {
        let p = Pending::new(Vec::new(), None);
        static TEST_BUSY: AtomicU64 = AtomicU64::new(0);
        TEST_BUSY.store(0, Ordering::Relaxed);
        // Simulate an enqueued pipeline entering MakeGuard and unwinding.
        WAITING.fetch_add(1, Ordering::Relaxed);
        let waiting_before = WAITING.load(Ordering::Relaxed);
        let finished_before = FINISHED.load(Ordering::Relaxed);

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = MakeGuard::enter(&p, None, &TEST_BUSY);
            assert_eq!(TEST_BUSY.load(Ordering::Relaxed), 1);
            panic!("simulated driver compile panic");
        }));
        assert!(panicked.is_err());
        assert_eq!(TEST_BUSY.load(Ordering::Relaxed), 0);
        assert!(matches!(p.made.get(), Some(None)), "panic must publish terminal None result");
        assert_eq!(WAITING.load(Ordering::Relaxed), waiting_before - 1);
        assert_eq!(FINISHED.load(Ordering::Relaxed), finished_before + 1);
    }

    #[test]
    fn high_private_commit_throttles_to_one_worker_even_with_huge_system_pagefile() {
        // Universal compile commit ceiling: 60% of physical RAM, min 6 GiB.
        assert_eq!(compile_commit_ceiling_for(Some(16 * GIB), None), (16 * GIB * 55) / 100);
        // A "16 GB" PC reports a little under 16 GiB: the same tier.
        assert_eq!(compile_commit_ceiling_for(Some(15 * GIB + GIB / 2), None), ((15 * GIB + GIB / 2) * 55) / 100);
        assert_eq!(compile_commit_ceiling_for(Some(24 * GIB), None), (24 * GIB * 60) / 100);
        assert_eq!(compile_commit_ceiling_for(Some(32 * GIB), None), (32 * GIB * 60) / 100);
        assert_eq!(compile_commit_ceiling_for(Some(64 * GIB), None), (64 * GIB * 60) / 100);
        assert_eq!(compile_commit_ceiling_for(Some(8 * GIB), None), MIN_COMPILE_COMMIT_BYTES);
        assert_eq!(compile_commit_ceiling_for(Some(32 * GIB), Some("10240")), 10240 << 20);

        let ceiling = compile_commit_ceiling_for(Some(32 * GIB), None); // ~19.2 GiB
        // Synthetic Windows System-Managed Pagefile reporting 200 GiB free commit
        // + 16 GiB free RAM, while THIS process's PrivateUsage hit 85% of ceiling (#1079):
        let private_hot = (ceiling * 85) / 100;
        assert_eq!(
            compile_slots_with_commit(12, Some(200 * GIB), Some(16 * GIB), private_hot, ceiling),
            1,
            "must hard-throttle to 1 worker when PrivateUsage crosses 80% of RAM ceiling"
        );
        // Under ceiling and healthy headroom: full threads allowed.
        assert_eq!(
            compile_slots_with_commit(12, Some(200 * GIB), Some(16 * GIB), 4 * GIB, ceiling),
            12
        );
        // Offline RAM-aware caps scale cleanly across 16 / 24 / 32 / 64 GB PCs.
        assert_eq!(offline_worker_cap_for(16, Some(16)), 4);
        assert_eq!(offline_worker_cap_for(16, Some(24)), 5);
        assert_eq!(offline_worker_cap_for(16, Some(32)), 6);
        assert_eq!(offline_worker_cap_for(16, Some(64)), 12);
    }

    #[test]
    fn mesh_pipeline_residency_auto_enables_on_32gb_plus_native_windows_only() {
        assert!(!keep_mesh_pipelines_for(None, Some(16), false));
        assert!(!keep_mesh_pipelines_for(None, Some(24), false));
        assert!(keep_mesh_pipelines_for(None, Some(31), false));
        assert!(keep_mesh_pipelines_for(None, Some(63), false));
        assert!(!keep_mesh_pipelines_for(None, Some(63), true));
        assert!(keep_mesh_pipelines_for(Some("1"), Some(16), true));
        assert!(!keep_mesh_pipelines_for(Some("0"), Some(64), false));
        assert!(keep_mesh_pipelines_for(Some("auto"), Some(32), false));
    }

    #[test]
    fn keeping_ahead_of_an_ask_stops_at_80pct_of_the_ceiling_on_16_and_32_gb_and_resumes_under_70pct() {
        const MIB: u64 = 1 << 20;
        for ram in [16 * GIB, 32 * GIB] {
            let ceiling = compile_commit_ceiling_for(Some(ram), None);
            let at = |pct: u64| ceiling / 100 * pct;
            assert!(!retention_stopped_step(false, at(79), ceiling), "{ram}");
            assert!(retention_stopped_step(false, at(80) + MIB, ceiling), "{ram}");
            // Hysteresis: one release under 80% does not restart keeping.
            assert!(retention_stopped_step(true, at(75), ceiling), "{ram}");
            assert!(!retention_stopped_step(true, at(69), ceiling), "{ram}");
        }
        // The 16 GB ceiling binds where the 32 GB one would not: 8 GiB of
        // private bytes is over 80% of 55% of 16 GiB (7.04 GiB).
        assert!(retention_stopped_step(false, 8 * GIB, compile_commit_ceiling_for(Some(16 * GIB), None)));
        assert!(!retention_stopped_step(false, 8 * GIB, compile_commit_ceiling_for(Some(32 * GIB), None)));
        // Machine B (launcher1.log:3183): private 24,997 MB against a
        // ceiling of 19,581 MB kept pipelines; it stops well before.
        assert!(retention_stopped_step(false, 24_997 * MIB, 19_581 * MIB));
        assert!(retention_stopped_step(false, 15_665 * MIB, 19_581 * MIB));
        assert!(!retention_stopped_step(false, 15_664 * MIB, 19_581 * MIB));
        // No ceiling known: nothing is stopped.
        assert!(!retention_stopped_step(true, u64::MAX, 0));
    }

    #[test]
    fn mesh_pipeline_residency_hysteresis_pauses_at_88pct_and_resumes_below_78pct() {
        let ceiling = compile_commit_ceiling_for(Some(32 * GIB), None); // 19.2 GiB
        let healthy = Some((12 * GIB, 10 * GIB));

        // 75%..87% must STAY active (no premature cutoff at 14.7 GiB on 32 GB PC).
        assert!(!mesh_retention_step(false, (ceiling * 75) / 100, ceiling, healthy));
        assert!(!mesh_retention_step(false, (ceiling * 87) / 100, ceiling, healthy));

        // 88% pauses retention.
        assert!(mesh_retention_step(false, (ceiling * 88) / 100, ceiling, healthy));

        // Inside 78%..88% hysteresis band stays paused.
        assert!(mesh_retention_step(true, (ceiling * 82) / 100, ceiling, healthy));
        assert!(mesh_retention_step(true, (ceiling * 78) / 100, ceiling, healthy));

        // Below 78% with low physical headroom (< 3 GiB) stays paused.
        assert!(mesh_retention_step(true, (ceiling * 70) / 100, ceiling, Some((10 * GIB, 2 * GIB))));

        // Below 78% AND >= 3 GiB headroom resumes retention automatically.
        assert!(!mesh_retention_step(true, (ceiling * 77) / 100, ceiling, Some((6 * GIB, 4 * GIB))));

        // Low physical headroom (< 2 GiB) pauses even when private commit is modest.
        assert!(mesh_retention_step(false, (ceiling * 50) / 100, ceiling, Some((10 * GIB, 1 * GIB))));
    }
}
