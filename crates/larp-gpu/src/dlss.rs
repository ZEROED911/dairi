//! NVIDIA DLSS or AMD FSR in place of the title's FidelityFX upscaler
//! (on by default; `LARP_UPSCALER=off` leaves the title as it is).
//!
//! The title calls FidelityFX through four imports of
//! `amd_fidelityfx_loader_xbox.dll`; `apps/larp` puts [`create_context`],
//! [`destroy_context`], [`query`] and [`dispatch`] in their slots, so the
//! console's FidelityFX code never runs. The descriptions are FidelityFX's
//! public API (`ffx_api.h`, `ffx_upscale.h`): a context is an object of
//! ours, made for DLSS or for FSR ([`crate::fsr`]) as the upscaler taken
//! when the title makes it. On a DLSS context the jitter queries are
//! answered as FSR answers them, and a dispatch is a DLSS evaluation
//! recorded into the title's host list where the dispatch stands; on an
//! FSR context both are AMD's runtime's. The title picks the FidelityFX path
//! only on a Series S; `apps/larp` detours its pick, after [`prepare`]
//! or [`crate::fsr::prepare`] said one of the two is ready.
//!
//! Which upscaler answers (the title's own, DLSS or FSR), and at what part
//! of the output size the title renders for DLSS or FSR, is asked for at any
//! time ([`ask_upscaler`], [`ask_scale`]: the layer's settings) and taken up
//! where the title takes up its own
//! settings: at its start and at its frame reset, which makes the
//! render-size targets, the upscaler and its context again from sizes it
//! asks for anew: every reset
//! destroys the title's FidelityFX context and makes it again (its callback
//! 18, "FidelityFX upscaler (FSR)"), so a change between DLSS and FSR is
//! a context of the other kind. The reset's
//! callback that sets those sizes is detoured ([`resetting`]) and what is
//! asked is taken there, so every size the reset reads is the new one and
//! none read before it is; outside a reset the title is answered as it was
//! at the last. A change asks the title for the reset by the request its
//! own settings raise, on the title's render thread as it begins a frame
//! ([`render_frame_begins`]). The thread matters: the render thread tests
//! the request twice at a frame's end, before and after it lets the update
//! thread go on. A reset found at the first test runs while the update
//! thread waits; one found only at the second runs while the update thread
//! builds the next frame, which is then recorded with pointers the reset
//! freed (the cascade shadows' shader instance, for one). Raised on the
//! render thread at its frame's begin, the request is there at the first test.
//!
//! NGX is called by function pointer from the driver's core library
//! (`_nvngx.dll`), not linked: nothing of NVIDIA's is part of this program.
//! Its parameter maps are a C++ interface, called through its table of
//! virtual functions, whose layout is checked at start ([`Layout`]).

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex, OnceLock};

use windows::Win32::Graphics::Direct3D12::ID3D12Resource;
use windows::core::Interface;

use crate::console::Console;
use crate::object::This;

/// The title's upscaler is answered by DLSS or FSR where the host has one
/// (checked when the title loads; with neither, the title keeps its own).
/// `LARP_UPSCALER=off` leaves the title's own, unhooked.
pub fn wanted() -> bool {
    // Title startup checks this before preparing either upscaler on the host device.
    crate::streamline::load_mfg_unlocker();
    crate::streamline::load_dlss_int8();
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::env_var("LARP_UPSCALER").map_or(true, |v| !v.trim().eq_ignore_ascii_case("off")))
}

/// The upscalers: the title's own (TAA2), DLSS, FSR, XeSS.
pub const OWN: u32 = 0;
pub const DLSS: u32 = 1;
pub const FSR: u32 = 2;
pub const XESS: u32 = 3;
/// Asked for: the default ([`ask_upscaler`]).
const DEFAULT: u32 = u32::MAX;

/// What is asked for: the upscaler, and the render size as a part of the
/// output size (an `f32`'s bits).
static ASKED_UPSCALER: AtomicU32 = AtomicU32::new(DEFAULT);
static ASKED_SCALE: AtomicU32 = AtomicU32::new(0x3F00_0000);

/// What the title is answered with: the scale's bits, the upscaler above
/// them ([`UPSCALER_SHIFT`]); nothing until the title first asks.
static TAKEN: AtomicU64 = AtomicU64::new(NOT_TAKEN);
const NOT_TAKEN: u64 = u64::MAX;
const UPSCALER_SHIFT: u32 = 32;
static RENDER_RATIO: AtomicU32 = AtomicU32::new(0);

/// Why DLSS, FSR and XeSS, by their number less one, cannot answer in this run.
static MISSING: [OnceLock<String>; 3] = [const { OnceLock::new() }; 3];

/// The title's request for its frame reset (`g_frame_reset_request`, a
/// byte), as an address; 0 where the reset is not hooked, and what is asked
/// later than the start is then for the next start.
static RESET_REQUEST: AtomicUsize = AtomicUsize::new(0);

/// The title's render thread tells its frames' begins
/// ([`render_frame_begins`]); without them the request is not raised.
static RENDER_THREAD: AtomicBool = AtomicBool::new(false);

/// Why neither DLSS nor FSR answers in this run, where neither can.
static NOT_USED: OnceLock<String> = OnceLock::new();

/// Tile edge used by the title's spatial filters and sixteenth-size targets.
const GRID: i32 = 16;

/// Whether `upscaler` can answer in this run.
fn ready(upscaler: u32) -> bool {
    match upscaler {
        DLSS => NGX.get().is_some(),
        FSR => crate::fsr::ready(),
        XESS => crate::xess::ready(),
        _ => true,
    }
}

fn name(upscaler: u32) -> &'static str {
    match upscaler {
        DLSS => "DLSS",
        FSR => "FSR",
        XESS => "XeSS",
        _ => "the title's own",
    }
}

/// The upscaler of what is asked or taken.
fn upscaler_of(taken: u64) -> u32 {
    (taken >> UPSCALER_SHIFT) as u32
}

/// The upscaler asked for, as it can answer: the default is DLSS where it
/// is ready, else FSR where it is, else the title's own; one asked that is
/// not ready leaves the title's own ([`status`] says why).
fn asked_upscaler() -> u32 {
    match ASKED_UPSCALER.load(Relaxed) {
        DEFAULT => [DLSS, FSR].into_iter().find(|&u| ready(u)).unwrap_or(OWN),
        u if ready(u) => u,
        _ => OWN,
    }
}

/// The settled output, only after the host has enlarged the write-combined
/// heap and alias pool and checked the back-buffer budget for this size.
/// Missing hooks, a partial patch or an unknown build leave this unset.
static BUDGETED_OUTPUT: OnceLock<(u32, u32)> = OnceLock::new();

/// Called once by the host's first settings apply after all budget patches succeed.
pub fn render_pools_ready(width: u32, height: u32) {
    let _ = BUDGETED_OUTPUT.set((width, height));
}

/// Series S needs the enlarged pools even when the output is a stock size.
/// Limit native mode to the output presets through 1440p.
fn native_allowed(console: Console, upscaler: u32, output: Option<(u32, u32)>) -> bool {
    console == Console::SeriesX
        || (upscaler == DLSS
            && matches!(output, Some((1280, 720 | 800) | (1664, 936) | (1680, 1050) | (1920, 1080 | 1200) | (2560, 1440))))
}

/// The same decision for F10 and the next frame reset, including Auto's
/// actual backend and the output the title settled on.
pub fn native_available() -> bool {
    let backend = if NOT_USED.get().is_some() { OWN } else { asked_upscaler() };
    native_allowed(crate::console::current(), backend, BUDGETED_OUTPUT.get().copied())
}

// Keep the previous Series S guard for custom near-native scales. Only
// exactly 1.0 opts into DLAA, including LARP_UPSCALER_SCALE overrides.
const NATIVE: f32 = 0.98;
const QUALITY: f32 = 2.0 / 3.0;
const MIN_SCALE: f32 = 0.25;
/// Maximum safe internal render dimensions on Series S profiles (#1013):
/// internal G-buffer/alias-pool targets above 2560x1440 (e.g. 4K Ultra Quality
/// 2960x1664 or custom >0.67 scales at 4K/ultrawide) corrupt DLSS output.
const SERIES_S_MAX_RENDER: (i32, i32) = (2560, 1440);

fn sanitize_scale(scale: f32) -> f32 {
    if scale.is_finite() && scale > 0.0 {
        scale.clamp(MIN_SCALE, 1.0)
    } else {
        QUALITY
    }
}

fn series_s_scale_cap(width: u32, height: u32) -> f32 {
    if width == 0 || height == 0 {
        return 1.0;
    }
    let sx = f64::from(SERIES_S_MAX_RENDER.0) / f64::from(width);
    let sy = f64::from(SERIES_S_MAX_RENDER.1) / f64::from(height);
    sx.min(sy).min(1.0) as f32
}

fn resolved_scale(scale: f32, console: Console, upscaler: u32, output: Option<(u32, u32)>) -> f32 {
    let scale = sanitize_scale(scale);
    if console == Console::SeriesS {
        if scale >= NATIVE && (scale != 1.0 || !native_allowed(console, upscaler, output)) {
            if let Some((w, h)) = output {
                return QUALITY.min(series_s_scale_cap(w, h));
            }
            return QUALITY;
        }
        if let Some((w, h)) = output
            && w > 0
            && h > 0
        {
            let (rw, rh) = scaled_size(w as i32, h as i32, scale, upscaler);
            if rw > SERIES_S_MAX_RENDER.0 || rh > SERIES_S_MAX_RENDER.1 {
                return scale.min(series_s_scale_cap(w, h));
            }
        }
    }
    scale
}

/// The image boost's scale over the player's ([`crate::imageboost`]):
/// an `f32`'s bits, 0 for none.
static BOOST_SCALE: AtomicU32 = AtomicU32::new(0);

/// The scale asked: the player's, or the boost's where it is larger.
fn boosted(asked: f32, boost: u32) -> f32 {
    match boost {
        0 => asked,
        b => asked.max(f32::from_bits(b)),
    }
}

/// The image boost asks for `scale` over the player's (`None`: the
/// player's); taken at the title's next frame reset, as the player's is.
pub(crate) fn boost_to(scale: Option<f32>) {
    BOOST_SCALE.store(scale.map_or(0, |s| sanitize_scale(s).to_bits()), Relaxed);
}

/// The image boost's scale, where one is asked.
pub(crate) fn boost() -> Option<f32> {
    match BOOST_SCALE.load(Relaxed) {
        0 => None,
        b => Some(f32::from_bits(b)),
    }
}

/// The player's own scale.
pub(crate) fn asked_scale() -> f32 {
    f32::from_bits(ASKED_SCALE.load(Relaxed))
}

/// Whether the image boost may step: DLSS answers the title and its frame
/// reset is hooked (a step is taken there).
pub(crate) fn boostable() -> bool {
    RESET_REQUEST.load(Relaxed) != 0 && TAKEN.load(Relaxed) != NOT_TAKEN && upscaler_of(TAKEN.load(Relaxed)) == DLSS
}

/// The scale the title would be given for `scale` with the upscaler and
/// output as they are (native only where it is allowed).
pub(crate) fn resolves(scale: f32) -> f32 {
    resolved_scale(scale, crate::console::current(), asked_upscaler(), BUDGETED_OUTPUT.get().copied())
}

fn asked_for() -> u64 {
    let upscaler = asked_upscaler();
    let scale = boosted(f32::from_bits(ASKED_SCALE.load(Relaxed)), BOOST_SCALE.load(Relaxed));
    let scale = resolved_scale(scale, crate::console::current(), upscaler, BUDGETED_OUTPUT.get().copied());
    u64::from(scale.to_bits()) | u64::from(upscaler) << UPSCALER_SHIFT
}

fn native_fallback(taken: u64) -> bool {
    crate::console::current() == Console::SeriesS
        && upscaler_of(taken) != OWN
        && f32::from_bits(ASKED_SCALE.load(Relaxed)) >= NATIVE
        && f32::from_bits(taken as u32) == QUALITY
}

/// Asks for an upscaler: [`OWN`], [`DLSS`] or [`FSR`]; `None` (or any other
/// number) for the default. From any thread, taken at the title's frame
/// reset (module comment).
pub fn ask_upscaler(which: Option<u32>) {
    let which = which.filter(|w| matches!(*w, OWN | DLSS | FSR | XESS)).unwrap_or(DEFAULT);
    ASKED_UPSCALER.store(which, Relaxed);
}

/// `upscaler` ([`DLSS`] or [`FSR`]) cannot answer in this run: why, for
/// [`status`].
pub fn missing(upscaler: u32, why: &str) {
    if let Some(slot) = upscaler.checked_sub(1).and_then(|i| MISSING.get(i as usize)) {
        let _ = slot.set(why.to_owned());
    }
}

/// Asks for a render size of `scale` of the output size (see
/// [`render_size`]); from any thread, taken at the title's frame
/// reset.
pub fn ask_scale(scale: f64) {
    ASKED_SCALE.store(sanitize_scale(scale as f32).to_bits(), Relaxed);
}

/// The title's frame reset is hooked ([`resetting`] is called from it) and
/// its request is the byte at `request`.
pub fn reset_hooked(request: usize) {
    RESET_REQUEST.store(request, Relaxed);
}

/// The begin of the render thread's frames is hooked
/// ([`render_frame_begins`] is called from it).
pub fn render_thread_hooked() {
    RENDER_THREAD.store(true, Relaxed);
}

/// Neither DLSS nor FSR can answer in this run: why, for [`status`].
pub fn not_used(why: &str) {
    let _ = NOT_USED.set(why.to_owned());
}

/// What is asked for is taken while the title runs.
pub fn live() -> bool {
    NOT_USED.get().is_none() && RESET_REQUEST.load(Relaxed) != 0 && RENDER_THREAD.load(Relaxed)
}

/// For the settings menu: how the upscaler stands against what was asked
/// for: which answers (and FSR's version), why one asked is not there, or
/// when what is asked is taken; empty with nothing to say.
pub fn status() -> String {
    if let Some(why) = NOT_USED.get() {
        return format!("Not there: {why}.");
    }
    let mut said = Vec::new();
    let asked = ASKED_UPSCALER.load(Relaxed);
    if matches!(asked, DLSS | FSR | XESS) && !ready(asked) {
        let why = MISSING[asked as usize - 1].get().map_or("not readied", String::as_str);
        said.push(format!("{} not there: {why}.", name(asked)));
    }
    match TAKEN.load(Relaxed) {
        taken if taken != NOT_TAKEN && taken != asked_for() => {
            said.push(if live() { "Waits for the title's frame reset." } else { "Taken at the next start." }.to_owned());
        }
        taken if taken != NOT_TAKEN && native_fallback(taken) => {
            said.push("Series S native mode unavailable. Using Quality.".to_owned());
        }
        taken => match upscaler_of(if taken == NOT_TAKEN { asked_for() } else { taken }) {
            DLSS => said.push("DLSS answers.".to_owned()),
            FSR => said.push(crate::fsr::version().map_or("FSR answers.".to_owned(), |v| format!("FSR {v} answers."))),
            XESS => said.push(crate::xess::version().map_or("XeSS answers.".to_owned(), |v| format!("XeSS {v} answers."))),
            _ => {}
        },
    }
    said.join(" ")
}

/// What the title is answered with: at its first question what is asked,
/// from then on what its last frame reset took ([`resetting`]).
fn taken() -> u64 {
    let asked = asked_for();
    match TAKEN.compare_exchange(NOT_TAKEN, asked, Relaxed, Relaxed) {
        Ok(_) => asked,
        Err(taken) => taken,
    }
}

/// The title's render thread begins a frame: while what is asked is not
/// what the title was answered with, its request for the frame reset is
/// raised, here and on this thread so that the frame's end finds it at its
/// first test (module comment), and at every frame until the reset has
/// taken it.
pub fn render_frame_begins() {
    let request = RESET_REQUEST.load(Relaxed);
    let taken = TAKEN.load(Relaxed);
    if request != 0 && taken != NOT_TAKEN && taken != asked_for() {
        // SAFETY: the title's global in its mapped image, a byte its own
        // code sets to 1 (`frame_reset_request`) and reads on its update
        // and render threads.
        unsafe { (request as *mut u8).write_volatile(1) };
    }
}

/// The upscaler that answers as the title was last told, or as asked
/// before it was told anything (for the settings menu): [`OWN`], [`DLSS`]
/// or [`FSR`].
pub(crate) fn upscaler() -> u32 {
    upscaler_of(selection())
}

fn selection() -> u64 {
    match TAKEN.load(Relaxed) {
        NOT_TAKEN => asked_for(),
        taken => taken,
    }
}

/// DLSS or FSR answers as the title was last told, or as asked before it
/// was told anything (for the settings menu).
pub(crate) fn on() -> bool {
    upscaler() != OWN
}

/// The DLSS render-to-output width ratio. Before the title sizes its targets,
/// use the selected scale for samplers created during startup.
pub(crate) fn render_ratio() -> Option<f32> {
    let selected = selection();
    if upscaler_of(selected) != DLSS {
        return None;
    }
    let measured = RENDER_RATIO.load(Relaxed);
    let ratio = f32::from_bits(if measured == 0 { selected as u32 } else { measured });
    (ratio.is_finite() && ratio > 0.0).then_some(ratio)
}

/// The title's frame reset is about to set its output and render size, the
/// first thing it makes again: what is asked is taken from here on.
pub fn resetting() {
    SIZES.store(0, Relaxed);
    crate::slotfree::frame_reset();
    bias_mask::release_targets();
    let asked = asked_for();
    let active = wanted() && NOT_USED.get().is_none() && upscaler_of(asked) != OWN;
    crate::mip_bias::set_scale(active.then(|| f32::from_bits(asked as u32)));
    let was = TAKEN.swap(asked, Relaxed);
    if was != asked {
        // Release cached Ray Reconstruction guide textures immediately on
        // upscaler/scale transitions so old-resolution targets do not linger (#1062).
        crate::rr::release_guides();
        RENDER_RATIO.store(0, Relaxed);
        tracing::info!(
            upscaler = name(upscaler_of(asked)),
            scale = f32::from_bits(asked as u32),
            "upscaler: the settings' choice taken at the title's frame reset"
        );
    }
}

/// DLSS or FSR answers in place of the title's own upscaler (for the
/// detour of its pick): the layer answers the title's FidelityFX path.
pub fn answers() -> bool {
    upscaler_of(taken()) != OWN
}

/// Ask the title for the active image size before it builds its render targets.
/// NGX receives the actual dispatch rectangle, independent of context capacity.
pub fn render_size(width: i32, height: i32) -> (i32, i32) {
    let selected = taken();
    let backend = upscaler_of(selected);
    let console = crate::console::current();
    let mut scale = sanitize_scale(f32::from_bits(selected as u32));
    // Check the hook arguments too: a changed or substituted output must
    // never inherit a different size's permission to render natively.
    let mismatch = scale == 1.0
        && console == Console::SeriesS
        && BUDGETED_OUTPUT.get().copied() != Some((width as u32, height as u32));
    if mismatch {
        scale = QUALITY;
    }
    if mismatch || native_fallback(selected) {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::warn!(
                width, height, upscaler = name(backend),
                "Series S native mode unavailable. Using Quality. DLAA requires DLSS, scale 1.0 \
                 and verified render pools at a supported output up to 2560x1440."
            );
        }
    }
    let render = render_size_for(console, width, height, scale, backend);
    if console == Console::SeriesS && render != scaled_size(width, height, scale, backend) {
        static CLAMPED: AtomicBool = AtomicBool::new(false);
        if !CLAMPED.swap(true, Relaxed) {
            tracing::warn!(
                output = format_args!("{width}x{height}"),
                render = format_args!("{}x{}", render.0, render.1),
                scale,
                "Series S internal render size clamped to <= 2560x1440 to prevent DLSS target corruption (#1013)"
            );
        }
    }
    if width > 0 {
        RENDER_RATIO.store((render.0 as f32 / width as f32).to_bits(), Relaxed);
    }
    render
}

/// Computes the active render dimensions for `console`, enforcing the Series S
/// `2560x1440` internal ceiling with aspect-preserving 16-pixel tile alignment (#1013).
fn render_size_for(console: Console, width: i32, height: i32, scale: f32, backend: u32) -> (i32, i32) {
    let scale = sanitize_scale(scale);
    let (w, h) = scaled_size(width, height, scale, backend);
    if console != Console::SeriesS || width <= 0 || height <= 0 || (w <= SERIES_S_MAX_RENDER.0 && h <= SERIES_S_MAX_RENDER.1) {
        return (w, h);
    }
    let cap = (f64::from(SERIES_S_MAX_RENDER.0) / f64::from(width))
        .min(f64::from(SERIES_S_MAX_RENDER.1) / f64::from(height))
        .min(f64::from(scale));
    let floor_tile = |output: i32, max_side: i32| {
        let lines = (f64::from(output) * cap / f64::from(GRID)).floor() as i32;
        lines.min(max_side / GRID).min(output / GRID).max(1) * GRID
    };
    (floor_tile(width, SERIES_S_MAX_RENDER.0), floor_tile(height, SERIES_S_MAX_RENDER.1))
}

fn scaled_size(width: i32, height: i32, scale: f32, backend: u32) -> (i32, i32) {
    // Scaled render targets must agree with the number of full 16x16 tiles.
    // For example, 3440x1440 Balanced rounded to 1995x835 in 0.6.2 (#807).
    // Native DLAA uses the output rectangle itself, including 1080-line modes.
    let unit = if backend == DLSS && scale == 1.0 { 1 } else { GRID };
    let side = |output: i32| {
        let lines = (f64::from(output) * f64::from(scale) / f64::from(unit)).round() as i32;
        lines.min(output / unit).max(1) * unit
    };
    (side(width), side(height))
}

// FidelityFX API constants (`ffx_api.h`, `ffx_upscale.h`).
const FFX_OK: u32 = 0;
const FFX_ERROR: u32 = 1;
const FFX_UNKNOWN_DESCTYPE: u32 = 2;
const FFX_PARAMETER: u32 = 6;
const CREATE_UPSCALE: u64 = 0x0001_0000;
const DISPATCH_UPSCALE: u64 = 0x0001_0001;
const QUERY_PHASE_COUNT: u64 = 0x0001_0004;
const QUERY_JITTER_OFFSET: u64 = 0x0001_0005;
const QUERY_GPU_MEMORY: u64 = 0x0001_0008;
/// `FFX_UPSCALE_ENABLE_*` create flags.
const FFX_HDR: u32 = 1 << 0;
const FFX_DISPLAY_RESOLUTION_MV: u32 = 1 << 1;
const FFX_MV_JITTERED: u32 = 1 << 2;
const FFX_DEPTH_INVERTED: u32 = 1 << 3;
const FFX_AUTO_EXPOSURE: u32 = 1 << 5;

// NGX constants (`nvsdk_ngx_defs.h`).
const NGX_VERSION_API: u32 = 0x15;
const NGX_ENGINE_CUSTOM: i32 = 0;
const NGX_FEATURE_SUPER_SAMPLING: i32 = 1;
const NGX_FEATURE_SUPER_SAMPLING_DENOISING: i32 = 13;
const DLSS_IS_HDR: i32 = 1 << 0;
const DLSS_MV_LOW_RES: i32 = 1 << 1;
const DLSS_MV_JITTERED: i32 = 1 << 2;
const DLSS_DEPTH_INVERTED: i32 = 1 << 3;
const DLSS_AUTO_EXPOSURE: i32 = 1 << 6;
/// `NVSDK_NGX_DLSS_Hint_Render_Preset_K`: the transformer model's default
/// for DLAA, Quality and Balanced.
const PRESET_K: u32 = 11;

/// `NVSDK_NGX_SUCCEED`.
pub(crate) fn succeeded(result: u32) -> bool {
    result & 0xFFF0_0000 != 0xBAD0_0000
}

// The core's exports (`nvsdk_ngx.h`; `__cdecl`, the Win64 convention).
type InitProjectId = unsafe extern "C" fn(
    project: *const u8,
    engine: i32,
    engine_version: *const u8,
    data_path: *const u16,
    device: *mut c_void,
    version: u32,
    info: *const CommonInfo,
) -> u32;
pub(crate) type GetParams = unsafe extern "C" fn(out: *mut *mut Params) -> u32;
pub(crate) type DestroyParams = unsafe extern "C" fn(params: *mut Params) -> u32;
pub(crate) type CreateFeature =
    unsafe extern "C" fn(list: *mut c_void, feature: i32, params: *mut Params, handle: *mut *mut c_void) -> u32;
pub(crate) type EvaluateFeature =
    unsafe extern "C" fn(list: *mut c_void, handle: *const c_void, params: *const Params, progress: *const c_void) -> u32;
pub(crate) type ReleaseFeature = unsafe extern "C" fn(handle: *mut c_void) -> u32;
type LogCallback = unsafe extern "C" fn(message: *const u8, level: u32, feature: i32);

/// `NVSDK_NGX_FeatureCommonInfo`.
#[repr(C)]
struct CommonInfo {
    paths: *const *const u16,
    path_count: u32,
    internal: *mut c_void,
    log: Option<LogCallback>,
    log_level: u32,
    other_sinks_off: bool,
}

/// `NVSDK_NGX_Parameter`: a C++ object, its virtual function table first.
#[repr(C)]
pub(crate) struct Params {
    vtable: *const usize,
}

/// Where each `Set` and `Get` overload of `NVSDK_NGX_Parameter` is in its
/// table. Declared: `Set` for u64, f32, f64, u32, i32, D3D11, D3D12,
/// pointer, the same eight `Get`, then `Reset`. MSVC places the overloads
/// of one name in reverse order of declaration; which layout the core has
/// is found at start ([`probe`]).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Layout {
    set_u32: usize,
    set_i32: usize,
    set_f32: usize,
    set_d3d12: usize,
    set_pointer: usize,
    get_u32: usize,
    get_i32: usize,
    get_f32: usize,
    name: &'static str,
}

const LAYOUTS: [Layout; 2] = [
    Layout {
        set_u32: 4,
        set_i32: 3,
        set_f32: 6,
        set_d3d12: 1,
        set_pointer: 0,
        get_u32: 12,
        get_i32: 11,
        get_f32: 14,
        name: "overloads in reverse order",
    },
    Layout {
        set_u32: 3,
        set_i32: 4,
        set_f32: 1,
        set_d3d12: 6,
        set_pointer: 7,
        get_u32: 11,
        get_i32: 12,
        get_f32: 9,
        name: "overloads in declared order",
    },
];

/// A parameter map of NGX's and the layout of its table.
#[derive(Clone, Copy)]
pub(crate) struct Map {
    pub(crate) params: *mut Params,
    pub(crate) layout: Layout,
}

impl Map {
    fn slot(&self, index: usize) -> usize {
        // SAFETY: a live map from the core; its table has 17 entries and
        // every index here is below that.
        unsafe { (*self.params).vtable.add(index).read() }
    }

    pub(crate) fn set_u32(&self, name: &std::ffi::CStr, value: u32) {
        // SAFETY: the table's entry for this overload ([`Layout`]).
        let f: unsafe extern "C" fn(*mut Params, *const u8, u32) =
            unsafe { std::mem::transmute(self.slot(self.layout.set_u32)) };
        // SAFETY: a live map and a terminated name.
        unsafe { f(self.params, name.as_ptr().cast(), value) };
    }

    pub(crate) fn set_i32(&self, name: &std::ffi::CStr, value: i32) {
        // SAFETY: as `set_u32`.
        let f: unsafe extern "C" fn(*mut Params, *const u8, i32) =
            unsafe { std::mem::transmute(self.slot(self.layout.set_i32)) };
        // SAFETY: as `set_u32`.
        unsafe { f(self.params, name.as_ptr().cast(), value) };
    }

    pub(crate) fn set_f32(&self, name: &std::ffi::CStr, value: f32) {
        // SAFETY: as `set_u32`.
        let f: unsafe extern "C" fn(*mut Params, *const u8, f32) =
            unsafe { std::mem::transmute(self.slot(self.layout.set_f32)) };
        // SAFETY: as `set_u32`.
        unsafe { f(self.params, name.as_ptr().cast(), value) };
    }

    pub(crate) fn set_resource(&self, name: &std::ffi::CStr, value: *mut c_void) {
        // SAFETY: as `set_u32`.
        let f: unsafe extern "C" fn(*mut Params, *const u8, *mut c_void) =
            unsafe { std::mem::transmute(self.slot(self.layout.set_d3d12)) };
        // SAFETY: as `set_u32`; NGX holds no reference to the resource.
        unsafe { f(self.params, name.as_ptr().cast(), value) };
    }

    pub(crate) fn set_pointer(&self, name: &std::ffi::CStr, value: *const c_void) {
        // SAFETY: this is the void-pointer setter, with a live map and a terminated name.
        let f: unsafe extern "C" fn(*mut Params, *const u8, *const c_void) =
            unsafe { std::mem::transmute(self.slot(self.layout.set_pointer)) };
        unsafe { f(self.params, name.as_ptr().cast(), value) };
    }

    /// A `Get` overload into eight bytes (wider than any of the kinds read).
    fn get(&self, index: usize, name: &std::ffi::CStr) -> Option<u64> {
        let mut out = 0u64;
        // SAFETY: the table's entry; every overload takes a pointer to at
        // most eight bytes.
        let f: unsafe extern "C" fn(*const Params, *const u8, *mut u64) -> u32 =
            unsafe { std::mem::transmute(self.slot(index)) };
        // SAFETY: a live map, a terminated name and eight writable bytes.
        let result = unsafe { f(self.params, name.as_ptr().cast(), &mut out) };
        succeeded(result).then_some(out)
    }

    pub(crate) fn get_i32(&self, name: &std::ffi::CStr) -> Option<i32> {
        self.get(self.layout.get_i32, name).map(|v| v as u32 as i32)
    }

    pub(crate) fn get_u32(&self, name: &std::ffi::CStr) -> Option<u32> {
        self.get(self.layout.get_u32, name).map(|v| v as u32)
    }
}

/// The core's functions and what init gave.
pub(crate) struct Ngx {
    pub(crate) allocate: GetParams,
    pub(crate) destroy: DestroyParams,
    pub(crate) create: CreateFeature,
    pub(crate) evaluate: EvaluateFeature,
    pub(crate) release: ReleaseFeature,
    pub(crate) layout: Layout,
    preset: u32,
    negate_jitter: bool,
    rr_available: bool,
}

// SAFETY: function pointers into the core, and plain values.
unsafe impl Send for Ngx {}
// SAFETY: as above; calls into NGX go under [`LOCK`].
unsafe impl Sync for Ngx {}

static NGX: OnceLock<Ngx> = OnceLock::new();

pub(crate) fn ngx() -> Option<&'static Ngx> {
    NGX.get()
}

pub fn rr_available() -> bool {
    NGX.get().is_some_and(|ngx| ngx.rr_available)
}

/// Whether startup would use DLSS with the RR runtime available.
pub fn rr_at_start() -> bool {
    rr_available() && asked_upscaler() == DLSS
}

pub(crate) fn evaluated_count() -> u64 {
    EVALUATED.load(Relaxed)
}

/// NGX's calls are not thread-safe: every one goes under this.
static LOCK: Mutex<()> = Mutex::new(());

pub(crate) fn lock() -> std::sync::MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// A UTF-16 string, terminated.
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// The folders the registry names for NGX's core, in the order NVIDIA's
/// own loader reads them (`nvsdk_ngx_loader.h`): the driver's keys (a
/// driver installed into the driver store), then the older location, which
/// is the one Wine and Proton set. The loader's first source, a query of
/// the adapter for the same path, is not made.
fn core_folders() -> Vec<String> {
    [
        (r"SYSTEM\CurrentControlSet\Services\nvlddmkm\Parameters\NGXCore", "NGXPath"),
        (r"SYSTEM\CurrentControlSet\Services\nvlddmkm\NGXCore", "NGXPath"),
        (r"SOFTWARE\NVIDIA Corporation\Global\NGXCore", "FullPath"),
    ]
    .into_iter()
    .filter_map(|(key, value)| registry_text(key, value))
    .collect()
}

/// A text value under `HKEY_LOCAL_MACHINE`.
fn registry_text(key: &str, value: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW};
    let key = wide(key);
    let value = wide(value);
    let mut buffer = vec![0u16; 1024];
    let mut bytes = (buffer.len() * 2) as u32;
    // SAFETY: terminated strings and a buffer of `bytes` bytes.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            std::ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if status != 0 {
        return None;
    }
    let len = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
    Some(String::from_utf16_lossy(&buffer[..len]))
}

/// Loads NGX's core: from the registry's folders, else by name.
fn load_core() -> Result<(usize, String), String> {
    use windows_sys::Win32::System::LibraryLoader::LoadLibraryW;
    let mut tried = Vec::new();
    let named = core_folders().into_iter().map(|folder| format!(r"{}\_nvngx.dll", folder.trim_end_matches('\\')));
    for path in named.chain(["_nvngx.dll".to_owned(), "nvngx.dll".to_owned()]) {
        let w = wide(&path);
        // SAFETY: a terminated path.
        let module = unsafe { LoadLibraryW(w.as_ptr()) };
        if !module.is_null() {
            return Ok((module as usize, path));
        }
        tried.push(path);
    }
    Err(format!("no NGX core ({})", tried.join(", ")))
}

fn export(module: usize, name: &std::ffi::CStr) -> Result<usize, String> {
    use windows_sys::Win32::System::LibraryLoader::GetProcAddress;
    // SAFETY: a loaded module and a terminated name.
    match unsafe { GetProcAddress(module as _, name.as_ptr().cast()) } {
        Some(f) => Ok(f as usize),
        None => Err(format!("the NGX core has no {}", name.to_string_lossy())),
    }
}

/// NGX's own log lines (`LARP_DLSS_LOG=1`).
unsafe extern "C" fn ngx_log(message: *const u8, _level: u32, _feature: i32) {
    if message.is_null() {
        return;
    }
    // SAFETY: NGX passes a terminated string, valid for the call.
    let text = unsafe { std::ffi::CStr::from_ptr(message.cast()) };
    tracing::debug!("NGX: the library says: {}", text.to_string_lossy().trim_end());
}

/// Which layout the core's parameter maps have: an integer and a float set
/// and read back on a map of its own. None if neither layout reads them.
fn probe(allocate: GetParams, destroy: DestroyParams) -> Option<Layout> {
    for layout in LAYOUTS {
        let mut params = std::ptr::null_mut();
        // SAFETY: the core's export; it writes the map's pointer.
        if !succeeded(unsafe { allocate(&mut params) }) || params.is_null() {
            return None;
        }
        let map = Map { params, layout };
        map.set_u32(c"larp.probe.u32", 0x1234_5678);
        map.set_f32(c"larp.probe.f32", 2.5);
        let whole = map.get_u32(c"larp.probe.u32") == Some(0x1234_5678)
            && map.get(layout.get_f32, c"larp.probe.f32").map(|v| v as u32) == Some(2.5f32.to_bits());
        // SAFETY: a map from `allocate`.
        unsafe { destroy(params) };
        if whole {
            return Some(layout);
        }
    }
    None
}

/// The preset asked (`DAIRI_DLSS_PRESET` / `LARP_DLSS_PRESET`: a letter or the number), else K.
fn preset() -> u32 {
    match crate::env_var("LARP_DLSS_PRESET") {
        Ok(v) => {
            let v = v.trim();
            match v.parse::<u32>() {
                Ok(n) => n,
                Err(_) => match v.to_ascii_uppercase().as_bytes() {
                    [c @ b'A'..=b'O'] => u32::from(c - b'A') + 1,
                    _ => PRESET_K,
                },
            }
        }
        Err(_) => PRESET_K,
    }
}

fn preset_name(preset: u32) -> String {
    match preset {
        1..=15 => char::from(b'A' + (preset - 1) as u8).to_string(),
        n => n.to_string(),
    }
}

/// NGX searches the executable and the optional model directory. An
/// already-loaded runtime can also come from the driver or an interposer.
fn rr_runtime_present(model: Option<&str>) -> bool {
    const DLL: &str = "nvngx_dlssd.dll";
    let name = wide(DLL);
    // SAFETY: the module name is terminated; this lookup leaves NGX in charge of loading it.
    let loaded = unsafe { windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(name.as_ptr()) };
    !loaded.is_null()
        || model.is_some_and(|dir| std::path::Path::new(dir).join(DLL).is_file())
        || std::env::current_exe().ok().is_some_and(|exe| exe.with_file_name(DLL).is_file())
        || std::path::Path::new(DLL).is_file()
}

/// Makes NGX ready on the host device, before the title runs: loads the
/// core, initialises it with a project identifier, asks whether DLSS is
/// there and checks the parameter maps' layout. Ok: the line to print;
/// Err: why DLSS is not used.
pub fn prepare() -> Result<String, String> {
    let _zone = larp_tracy::zone!("upscaler: prepare");
    crate::streamline::load_dlss_int8();
    let host = crate::host::host().ok_or("no host D3D12 device")?;
    let (module, core) = load_core()?;
    let init = export(module, c"NVSDK_NGX_D3D12_Init_ProjectID")?;
    let get_capability = export(module, c"NVSDK_NGX_D3D12_GetCapabilityParameters")?;
    let allocate = export(module, c"NVSDK_NGX_D3D12_AllocateParameters")?;
    let destroy = export(module, c"NVSDK_NGX_D3D12_DestroyParameters")?;
    let create = export(module, c"NVSDK_NGX_D3D12_CreateFeature")?;
    let evaluate = export(module, c"NVSDK_NGX_D3D12_EvaluateFeature")?;
    let release = export(module, c"NVSDK_NGX_D3D12_ReleaseFeature")?;
    // SAFETY: the core's exports, of these signatures (`nvsdk_ngx.h`).
    let (init, get_capability, allocate, destroy, create, evaluate, release): (
        InitProjectId,
        GetParams,
        GetParams,
        DestroyParams,
        CreateFeature,
        EvaluateFeature,
        ReleaseFeature,
    ) = unsafe {
        (
            std::mem::transmute::<usize, InitProjectId>(init),
            std::mem::transmute::<usize, GetParams>(get_capability),
            std::mem::transmute::<usize, GetParams>(allocate),
            std::mem::transmute::<usize, DestroyParams>(destroy),
            std::mem::transmute::<usize, CreateFeature>(create),
            std::mem::transmute::<usize, EvaluateFeature>(evaluate),
            std::mem::transmute::<usize, ReleaseFeature>(release),
        )
    };
    // The model's folder (plus any Reflex 2 latewarp folder), searched after the program's own.
    let model = std::env::var("LARP_DLSS_PATH").ok().filter(|p| !p.trim().is_empty());
    let mut search_dirs: Vec<String> = Vec::new();
    if let Some(ref p) = model {
        search_dirs.push(p.clone());
    }
    for extra in [
        std::env::var("LARP_LATEWARP_PATH").ok(),
        std::env::var("LARP_STREAMLINE_DIR").ok(),
        crate::framewarp::latewarp_search_dir(),
    ]
    .into_iter()
    .flatten()
    {
        let t = extra.trim();
        if !t.is_empty() && !search_dirs.iter().any(|d| d.eq_ignore_ascii_case(t)) {
            search_dirs.push(t.to_owned());
        }
    }
    // Kept for the run: NGX may look in these folders after init returns.
    let paths: &'static [*const u16] = Box::leak(
        search_dirs
            .iter()
            .map(|p| Box::leak(wide(p).into_boxed_slice()).as_ptr())
            .collect::<Vec<_>>()
            .into_boxed_slice(),
    );
    let log = std::env::var_os("LARP_DLSS_LOG").is_some_and(|v| v == "1");
    let info: &'static CommonInfo = Box::leak(Box::new(CommonInfo {
        paths: if paths.is_empty() { std::ptr::null() } else { paths.as_ptr() },
        path_count: paths.len() as u32,
        internal: std::ptr::null_mut(),
        log: log.then_some(ngx_log as LogCallback),
        log_level: u32::from(log),
        other_sinks_off: false,
    }));
    // NGX writes its own files (logs) under this folder.
    let data = wide(&std::env::temp_dir().to_string_lossy());
    // A project identifier of ours (GUID form), engine "custom".
    const PROJECT: &std::ffi::CStr = c"6e0c1f52-5b0a-4c1e-9d63-2f1a7c9b4d10";
    // SAFETY: the export, with terminated strings, the live host device and
    // an information block that outlives the call.
    let result = unsafe {
        init(
            PROJECT.as_ptr().cast(),
            NGX_ENGINE_CUSTOM,
            c"1.0".as_ptr().cast(),
            data.as_ptr(),
            host.device.as_raw(),
            NGX_VERSION_API,
            info,
        )
    };
    if !succeeded(result) {
        return Err(format!("NGX init refused ({result:#x}; core {core})"));
    }
    let layout = probe(allocate, destroy).ok_or("NGX's parameter maps have neither known layout")?;
    let mut caps = std::ptr::null_mut();
    // SAFETY: the export; it writes the map's pointer.
    let result = unsafe { get_capability(&mut caps) };
    if !succeeded(result) || caps.is_null() {
        return Err(format!("NGX gave no capability parameters ({result:#x})"));
    }
    let map = Map { params: caps, layout };
    let available = map.get_i32(c"SuperSampling.Available");
    let old_driver = map.get_i32(c"SuperSampling.NeedsUpdatedDriver");
    let init_result = map.get_i32(c"SuperSampling.FeatureInitResult");
    let rr_capable = map.get_i32(c"SuperSamplingDenoising.Available") == Some(1);
    let rr_available = rr_capable && rr_runtime_present(model.as_deref());
    // SAFETY: a map from `get_capability`, which the caller destroys.
    unsafe { destroy(caps) };
    if old_driver.is_some_and(|v| v != 0) {
        return Err("DLSS needs a newer driver".to_owned());
    }
    if available != Some(1) {
        return Err(format!(
            "DLSS is not available (SuperSampling.Available {available:?}, FeatureInitResult {init_result:?}; \
             model folder {})",
            model.as_deref().unwrap_or("none: LARP_DLSS_PATH unset")
        ));
    }
    let preset = preset();
    let negate_jitter = crate::env_var("LARP_DLSS_JITTER").as_deref() == Ok("negate");
    let _ = NGX.set(Ngx {
        allocate,
        destroy,
        create,
        evaluate,
        release,
        layout,
        preset,
        negate_jitter,
        rr_available,
    });
    Ok(format!(
        "NGX core {core}, model folder {}, preset {}, RR {}, parameter maps with {}{}",
        model.as_deref().unwrap_or("none (the program's own)"),
        preset_name(preset),
        if rr_available { "available" } else { "unavailable" },
        layout.name,
        if negate_jitter { ", jitter negated (LARP_DLSS_JITTER=negate)" } else { "" }
    ))
}

/// The title's mode pick went through the detour: `picked` is what the
/// title's function gave, `answered` what the title is told.
pub fn mode_picked(picked: u32, answered: u32) {
    static SAID: AtomicBool = AtomicBool::new(false);
    if picked != answered && !SAID.swap(true, Relaxed) {
        tracing::debug!(picked, answered, "upscaler: the title's mode pick answered with FidelityFX in place of its own, run by DLSS or FSR");
    }
    FORCED.fetch_add(u64::from(picked != answered), Relaxed);
}

/// A DLSS feature and the parameter map it is evaluated with. Released
/// when the last share goes: the context's, and each host list's that
/// evaluated it ([`crate::host::HostList::hold`]), let go once it has run.
struct Feature {
    handle: usize,
    params: usize,
    /// Render and output size it was made for.
    render: [u32; 2],
    output: [u32; 2],
    quality: i32,
    /// Made to find the exposure itself (the context's flag, or a dispatch
    /// without an exposure texture).
    auto_exposure: bool,
    /// None for Super Resolution, or whether RR packs roughness with normals.
    packed: Option<bool>,
    last_evaluated: AtomicU64,
    /// Made ahead ([`early`]) and not yet taken by a frame.
    early: AtomicBool,
}

impl Drop for Feature {
    fn drop(&mut self) {
        let Some(ngx) = NGX.get() else { return };
        let _held = lock();
        // SAFETY: a handle and a map from the core, used by nothing that is
        // still to run (every list that evaluated it held a share).
        unsafe {
            let result = (ngx.release)(self.handle as *mut c_void);
            if !succeeded(result) {
                tracing::warn!(result = format_args!("{result:#x}"), "DLSS: a feature could not be released");
            }
            (ngx.destroy)(self.params as *mut Params);
        }
        RELEASED.fetch_add(1, Relaxed);
    }
}

/// A context the title made.
struct Context {
    flags: u32,
    max_render: [u32; 2],
    max_upscale: [u32; 2],
    /// Shared with the thread that makes the features early ([`early`]).
    feature: Arc<Mutex<FeatureSlot>>,
    rr_feature: Arc<Mutex<FeatureSlot>>,
    dispatches: AtomicU64,
    /// Made for FSR: the runtime's side ([`crate::fsr`]); none, for DLSS.
    fsr: Option<crate::fsr::Context>,
    /// Made for XeSS: the runtime's side ([`crate::xess`]).
    xess: Option<crate::xess::Context>,
}

/// Since the start: features made and released, the detour's answers that
/// were not the title's.
static CREATED: AtomicU64 = AtomicU64::new(0);
static RELEASED: AtomicU64 = AtomicU64::new(0);
/// The longest a feature took the driver to make, in microseconds.
static MAKE_MOST_US: AtomicU64 = AtomicU64::new(0);

/// A feature took `us` to make: keeps the longest.
fn note_make(us: u64) -> u64 {
    MAKE_MOST_US.fetch_max(us, Relaxed).max(us)
}

/// The longest a feature took the driver to make since the start, in ms
/// (the session summary's `dlss_feature_make_most_ms`). The title's change
/// of upscaler mode resets its frame and has the feature made again: on
/// Machine B the reset came 788-803 ms before the feature was made and
/// each was followed by a hitch of 1,214-1,625 ms (launcher1.log
/// 3232-3238, 3243-3248, 3768-3772); this says the driver's share.
/// Features made early and taken by a frame, frames that skipped their
/// upscale while one was made, and ms frames waited for one (the summary's
/// `dlss_early_*`).
pub(crate) fn early_counts() -> (u64, u64, u32, u64) {
    early::counts()
}

pub(crate) fn feature_make_most_ms() -> u64 {
    MAKE_MOST_US.load(Relaxed).saturating_add(500) / 1000
}
static FORCED: AtomicU64 = AtomicU64::new(0);
/// Since the last report: evaluations, failed evaluations or creations,
/// resets asked, dispatches with nothing recorded (no host list or
/// resource), dispatches without an exposure texture, queries by type
/// (phase count, jitter, memory, other), and descriptions not known.
static EVALUATED: AtomicU64 = AtomicU64::new(0);
static FAILED: AtomicU64 = AtomicU64::new(0);
static RESETS: AtomicU64 = AtomicU64::new(0);
static SKIPPED: AtomicU64 = AtomicU64::new(0);
static NO_EXPOSURE: AtomicU64 = AtomicU64::new(0);
static QUERIES: [AtomicU64; 4] = [const { AtomicU64::new(0) }; 4];
/// One snapshot so the overlay never mixes two dispatches during a resize.
static SIZES: AtomicU64 = AtomicU64::new(0);

fn pack_sizes(sizes: [u32; 4]) -> u64 {
    if sizes.iter().any(|&side| side == 0 || side > u16::MAX as u32) {
        return 0;
    }
    sizes.into_iter().fold(0, |bits, side| (bits << 16) | u64::from(side))
}

fn unpack_sizes(bits: u64) -> [u32; 4] {
    [48, 32, 16, 0].map(|shift| ((bits >> shift) & 0xffff) as u32)
}

pub(crate) fn dispatch_sizes() -> Option<[u32; 4]> {
    let bits = SIZES.load(Relaxed);
    (bits != 0).then(|| unpack_sizes(bits))
}

/// The jitter passed since the last report: x and y, least and most.
static JITTER: Mutex<Option<[f32; 4]>> = Mutex::new(None);
/// Diagnostics: the pre-exposure passed since the last report, least and
/// most, and how many were not finite.
#[cfg(feature = "diagnostics")]
static PRE_EXPOSURE: Mutex<Option<([f32; 2], u64)>> = Mutex::new(None);

/// Diagnostics: what a dispatch asks, as far as it stays the same from
/// frame to frame: the five resources (colour, depth, motion vectors,
/// exposure, output), the render and output sizes, a reset, and whether
/// the pre-exposure and the frame's time are finite and above 0.
#[cfg(feature = "diagnostics")]
#[derive(Clone, Copy, PartialEq, Eq)]
struct Asked {
    resources: [usize; 5],
    sizes: [u32; 4],
    reset: bool,
    sound: [bool; 2],
}

/// Diagnostics: a line at each dispatch that asks something other than the
/// one before it ([`Asked`]), the first 200: the log then has the frame at
/// which the title changed a resource, asked a reset or passed a value no
/// evaluation can use (a picture that goes black and stays so after a
/// change of scene is one of these, or is not the upscaler's).
#[cfg(feature = "diagnostics")]
fn asked(now: Asked, pre_exposure: f32, frame_ms: f32) {
    static LAST: Mutex<Option<Asked>> = Mutex::new(None);
    static SAID: AtomicU64 = AtomicU64::new(0);
    {
        let mut p = PRE_EXPOSURE.lock().unwrap_or_else(|e| e.into_inner());
        let p = p.get_or_insert(([f32::MAX, f32::MIN], 0));
        if pre_exposure.is_finite() {
            p.0 = [p.0[0].min(pre_exposure), p.0[1].max(pre_exposure)];
        } else {
            p.1 += 1;
        }
    }
    let mut last = LAST.lock().unwrap_or_else(|e| e.into_inner());
    if *last == Some(now) {
        return;
    }
    let first = last.is_none();
    *last = Some(now);
    drop(last);
    if first || SAID.fetch_add(1, Relaxed) >= 200 {
        return;
    }
    let [colour, depth, vectors, exposure, output] = now.resources;
    tracing::debug!(
        frame = crate::frame::current(),
        colour = format_args!("{colour:#x}"),
        depth = format_args!("{depth:#x}"),
        motion_vectors = format_args!("{vectors:#x}"),
        exposure = format_args!("{exposure:#x}"),
        output = format_args!("{output:#x}"),
        render = format_args!("{}x{}", now.sizes[0], now.sizes[1]),
        upscale = format_args!("{}x{}", now.sizes[2], now.sizes[3]),
        reset = now.reset,
        pre_exposure,
        frame_ms,
        "upscaler: a dispatch asks other than the one before it"
    );
}

fn header_type(desc: *const u8) -> u64 {
    // SAFETY: the title passes a description, its type first.
    unsafe { desc.cast::<u64>().read_unaligned() }
}

fn read<T: Copy>(desc: *const u8, offset: usize) -> T {
    // SAFETY: a field of the description the title passed, by the layout
    // of `ffx_upscale.h`.
    unsafe { desc.add(offset).cast::<T>().read_unaligned() }
}

/// `ffxCreateContext(context, description, allocator)`: a context for the
/// upscaler taken ([`upscaler_of`]), fixed for its life; with the title's
/// own taken (the title took the FidelityFX path itself), for the default.
/// A context is written whatever the runtime answered: the title does not
/// test the result (`gctx_ffx_fsr_create_context_q`).
pub extern "system" fn create_context(context: *mut *mut c_void, desc: *const u8, _alloc: *const c_void) -> u32 {
    let _zone = larp_tracy::zone!("upscaler: create context");
    if context.is_null() || desc.is_null() {
        return FFX_PARAMETER;
    }
    if header_type(desc) != CREATE_UPSCALE {
        once_unknown("create", header_type(desc));
        return FFX_UNKNOWN_DESCTYPE;
    }
    let upscaler = match upscaler_of(taken()) {
        OWN => [DLSS, FSR].into_iter().find(|&u| ready(u)).unwrap_or(DLSS),
        u => u,
    };
    let (fsr, xess, code) = match upscaler {
        FSR => {
            let (fsr, code) = crate::fsr::create(desc);
            (Some(fsr), None, code)
        }
        XESS => {
            let (xess, code) = crate::xess::create(desc);
            (None, Some(xess), code)
        }
        _ => (None, None, FFX_OK),
    };
    let ctx = Context {
        flags: read(desc, 0x10),
        max_render: [read(desc, 0x14), read(desc, 0x18)],
        max_upscale: [read(desc, 0x1C), read(desc, 0x20)],
        feature: Arc::default(),
        rr_feature: Arc::default(),
        dispatches: AtomicU64::new(0),
        fsr,
        xess,
    };
    if upscaler == DLSS {
        early::start(&ctx);
    }
    tracing::info!(
        upscaler = name(upscaler),
        flags = format_args!("{:#x}", ctx.flags),
        hdr = ctx.flags & FFX_HDR != 0,
        depth_inverted = ctx.flags & FFX_DEPTH_INVERTED != 0,
        auto_exposure = ctx.flags & FFX_AUTO_EXPOSURE != 0,
        max_render = format_args!("{}x{}", ctx.max_render[0], ctx.max_render[1]),
        max_upscale = format_args!("{}x{}", ctx.max_upscale[0], ctx.max_upscale[1]),
        "upscaler: the title made its FidelityFX context"
    );
    // SAFETY: the title's slot for the context.
    unsafe { context.write(Box::into_raw(Box::new(ctx)).cast()) };
    code
}

/// `ffxDestroyContext(context, allocator)`.
pub extern "system" fn destroy_context(context: *mut *mut c_void, _alloc: *const c_void) -> u32 {
    if context.is_null() {
        return FFX_PARAMETER;
    }
    // SAFETY: the title's slot, holding what `create_context` wrote.
    let ctx = unsafe { context.read() };
    if ctx.is_null() {
        return FFX_PARAMETER;
    }
    // SAFETY: made by `create_context`; the title destroys it once.
    drop(unsafe { Box::from_raw(ctx.cast::<Context>()) });
    // SAFETY: the title's slot.
    unsafe { context.write(std::ptr::null_mut()) };
    tracing::debug!("upscaler: the title destroyed its FidelityFX context");
    FFX_OK
}

/// FSR's Halton number (`ffx_fsr3upscaler.cpp` `halton`).
fn halton(index: i32, base: i32) -> f32 {
    let (mut f, mut result) = (1.0f32, 0.0f32);
    let mut current = index;
    while current > 0 {
        f /= base as f32;
        result += f * (current % base) as f32;
        current = (current as f32 / base as f32).floor() as i32;
    }
    result
}

/// `ffxQuery(context, description)`: on an FSR context the runtime's
/// answer ([`crate::fsr::query`]), else answered here.
pub extern "system" fn query(context: *mut *mut c_void, desc: *mut u8) -> u32 {
    if desc.is_null() {
        return FFX_PARAMETER;
    }
    // SAFETY: the title's slot, holding what `create_context` wrote.
    let ctx = if context.is_null() { std::ptr::null_mut() } else { unsafe { context.read() } };
    if !ctx.is_null() {
        // SAFETY: made by `create_context`, alive until the title destroys
        // it.
        let ctx = unsafe { &*ctx.cast::<Context>() };
        if let Some(fsr) = &ctx.fsr
            && let Some(code) = crate::fsr::query(fsr, desc)
        {
            let i = match header_type(desc) {
                QUERY_PHASE_COUNT => 0,
                QUERY_JITTER_OFFSET => 1,
                _ => 2,
            };
            QUERIES[i].fetch_add(1, Relaxed);
            return code;
        }
    }
    let desc = desc.cast_const();
    match header_type(desc) {
        QUERY_PHASE_COUNT => {
            QUERIES[0].fetch_add(1, Relaxed);
            let render: u32 = read(desc, 0x10);
            let display: u32 = read(desc, 0x14);
            let out: *mut i32 = read(desc, 0x18);
            if render == 0 || out.is_null() {
                return FFX_PARAMETER;
            }
            // As FSR: 8 times the ratio of pixel areas.
            let count = (8.0f32 * (display as f32 / render as f32).powf(2.0)) as i32;
            // SAFETY: the title's out pointer.
            unsafe { out.write(count) };
            FFX_OK
        }
        QUERY_JITTER_OFFSET => {
            QUERIES[1].fetch_add(1, Relaxed);
            let index: i32 = read(desc, 0x10);
            let count: i32 = read(desc, 0x14);
            let (x, y): (*mut f32, *mut f32) = (read(desc, 0x18), read(desc, 0x20));
            if count <= 0 || x.is_null() || y.is_null() {
                return FFX_PARAMETER;
            }
            let i = index.rem_euclid(count) + 1;
            // SAFETY: the title's out pointers.
            unsafe {
                x.write(halton(i, 2) - 0.5);
                y.write(halton(i, 3) - 0.5);
            }
            FFX_OK
        }
        QUERY_GPU_MEMORY => {
            QUERIES[2].fetch_add(1, Relaxed);
            let out: *mut u64 = read(desc, 0x10);
            if out.is_null() {
                return FFX_PARAMETER;
            }
            // SAFETY: `FfxApiEffectMemoryUsage`: total, aliasable.
            unsafe {
                out.write_unaligned(0);
                out.add(1).write_unaligned(0);
            }
            FFX_OK
        }
        other => {
            QUERIES[3].fetch_add(1, Relaxed);
            once_unknown("query", other);
            FFX_UNKNOWN_DESCTYPE
        }
    }
}

fn once_unknown(call: &str, kind: u64) {
    static SAID: AtomicBool = AtomicBool::new(false);
    if !SAID.swap(true, Relaxed) {
        tracing::warn!(call, kind = format_args!("{kind:#x}"), "DLSS: a FidelityFX description of a kind not answered (said once)");
    }
}

fn once_failed(what: &str, result: u32) {
    FAILED.fetch_add(1, Relaxed);
    static SAID: AtomicBool = AtomicBool::new(false);
    if !SAID.swap(true, Relaxed) {
        tracing::error!(
            what,
            result = format_args!("{result:#x}"),
            "DLSS: a call failed; the title's upscaled picture is not written (said once; counted)"
        );
    }
}

/// NGX `PerfQualityValue` for MaxQuality (0.667).
const PERF_MAX_QUALITY: i32 = 2;
/// NGX `PerfQualityValue` for UltraQuality (0.77 and custom scales up to DLAA).
const PERF_ULTRA_QUALITY: i32 = 4;

/// Set once a driver refuses to make a feature with UltraQuality (some NGX
/// builds answer 0xBAD00010 for DLSS and Ray Reconstruction alike). Every
/// later request then asks for MaxQuality, which takes any render size up to
/// the output's, so the refusal costs one failed creation per session.
static ULTRA_QUALITY_REFUSED: AtomicBool = AtomicBool::new(false);

fn ultra_quality_refused() -> bool {
    ULTRA_QUALITY_REFUSED.load(Relaxed)
}

/// The perf-quality value for a render-to-output ratio. Ultra Quality (0.77)
/// and custom scales between Quality and DLAA are told as UltraQuality (4);
/// [`ngx_quality`] falls back to MaxQuality (2) where the driver refuses it.
fn perf_quality(ratio: f32) -> i32 {
    match ratio {
        r if r >= NATIVE => 5,                   // DLAA
        r if r >= 0.72 => PERF_ULTRA_QUALITY,    // UltraQuality (0.77, custom 0.85/0.95)
        r if r >= 0.65 => PERF_MAX_QUALITY,      // MaxQuality (0.667)
        r if r >= 0.57 => 1,                     // Balanced (0.58)
        r if r >= 0.49 => 0,                     // MaxPerf (0.5)
        _ => 3,                                  // UltraPerformance (0.333)
    }
}

/// The value a feature is made with: DLAA only where native is allowed, and
/// UltraQuality only until a driver has refused it.
fn ngx_quality(ratio: f32, native: bool, ultra_refused: bool) -> i32 {
    match perf_quality(ratio) {
        5 if !native => PERF_MAX_QUALITY,
        PERF_ULTRA_QUALITY if ultra_refused => PERF_MAX_QUALITY,
        mode => mode,
    }
}

/// The value to retry a refused creation with, if any.
fn quality_fallback(quality: i32) -> Option<i32> {
    (quality == PERF_ULTRA_QUALITY).then_some(PERF_MAX_QUALITY)
}

/// Makes a feature on `list` for a render size up to `render` and an output
/// of `output`.
fn make_feature(
    ngx: &Ngx,
    ctx_flags: u32,
    list: *mut c_void,
    request: FeatureRequest,
) -> Option<Feature> {
    let FeatureRequest { render, output, quality, auto_exposure, packed } = request;
    let _zone = larp_tracy::zone!("upscaler: make the feature");
    let mut params = std::ptr::null_mut();
    // SAFETY: the export; it writes the map's pointer.
    let result = unsafe { (ngx.allocate)(&mut params) };
    if !succeeded(result) || params.is_null() {
        once_failed("allocating a parameter map", result);
        return None;
    }
    let map = Map { params, layout: ngx.layout };
    let mut flags = 0;
    if ctx_flags & FFX_HDR != 0 {
        flags |= DLSS_IS_HDR;
    }
    if ctx_flags & FFX_DISPLAY_RESOLUTION_MV == 0 {
        flags |= DLSS_MV_LOW_RES;
    }
    if ctx_flags & FFX_MV_JITTERED != 0 {
        flags |= DLSS_MV_JITTERED;
    }
    if ctx_flags & FFX_DEPTH_INVERTED != 0 {
        flags |= DLSS_DEPTH_INVERTED;
    }
    if auto_exposure {
        flags |= DLSS_AUTO_EXPOSURE;
    }
    map.set_u32(c"CreationNodeMask", 1);
    map.set_u32(c"VisibilityNodeMask", 1);
    map.set_u32(c"Width", render[0]);
    map.set_u32(c"Height", render[1]);
    map.set_u32(c"OutWidth", output[0]);
    map.set_u32(c"OutHeight", output[1]);
    map.set_i32(c"PerfQualityValue", quality);
    map.set_i32(c"DLSS.Feature.Create.Flags", flags);
    map.set_i32(c"DLSS.Enable.Output.Subrects", 0);
    map.set_i32(c"FreeMemOnReleaseFeature", 1);
    let (feature_id, hints, preset_val) = if let Some(is_packed) = packed {
        map.set_i32(c"DLSS.Denoise.Mode", 1);
        map.set_i32(c"DLSS.Roughness.Mode", i32::from(is_packed));
        map.set_i32(c"DLSS.Use.HW.Depth", 1);
        (
            NGX_FEATURE_SUPER_SAMPLING_DENOISING,
            [
                c"RayReconstruction.Hint.Render.Preset.DLAA",
                c"RayReconstruction.Hint.Render.Preset.Quality",
                c"RayReconstruction.Hint.Render.Preset.Balanced",
                c"RayReconstruction.Hint.Render.Preset.Performance",
                c"RayReconstruction.Hint.Render.Preset.UltraPerformance",
                c"RayReconstruction.Hint.Render.Preset.UltraQuality",
            ],
            crate::rr::preset(),
        )
    } else {
        (
            NGX_FEATURE_SUPER_SAMPLING,
            [
                c"DLSS.Hint.Render.Preset.DLAA",
                c"DLSS.Hint.Render.Preset.Quality",
                c"DLSS.Hint.Render.Preset.Balanced",
                c"DLSS.Hint.Render.Preset.Performance",
                c"DLSS.Hint.Render.Preset.UltraPerformance",
                c"DLSS.Hint.Render.Preset.UltraQuality",
            ],
            ngx.preset,
        )
    };
    for hint in hints {
        map.set_u32(hint, preset_val);
    }
    let mut handle = std::ptr::null_mut();
    // (What the feature takes of the card is in no pool of the account:
    // the system's figures around its making say it.)
    let memory = |when| {
        if let Some(host) = crate::host::host() {
            host.log_video_memory(when);
        }
    };
    memory(if packed.is_some() {
        "right before the DLSS Ray Reconstruction feature is made"
    } else {
        "right before the DLSS feature is made"
    });
    let making = std::time::Instant::now();
    // SAFETY: an open host list, a map of the core's and its out pointer.
    let result = unsafe { (ngx.create)(list, feature_id, params, &mut handle) };
    let make_us = u64::try_from(making.elapsed().as_micros()).unwrap_or(u64::MAX);
    note_make(make_us);
    memory(if packed.is_some() {
        "right after the DLSS Ray Reconstruction feature is made"
    } else {
        "right after the DLSS feature is made"
    });
    if !succeeded(result) || handle.is_null() {
        // SAFETY: a map from `allocate`.
        unsafe { (ngx.destroy)(params) };
        if let Some(fallback) = quality_fallback(quality) {
            if !ULTRA_QUALITY_REFUSED.swap(true, Relaxed) {
                tracing::info!(
                    result = format_args!("{result:#x}"),
                    ray_reconstruction = packed.is_some(),
                    "DLSS: the driver refused NGX UltraQuality (4); using MaxQuality (2) for this session"
                );
            }
            return make_feature(ngx, ctx_flags, list, FeatureRequest { quality: fallback, ..request });
        }
        once_failed(if packed.is_some() { "creating Ray Reconstruction feature" } else { "creating the feature" }, result);
        return None;
    }
    CREATED.fetch_add(1, Relaxed);
    tracing::info!(
        render = format_args!("{}x{}", render[0], render[1]),
        output = format_args!("{}x{}", output[0], output[1]),
        perf_quality = quality,
        preset = preset_name(preset_val),
        flags = format_args!("{flags:#x}"),
        ray_reconstruction = packed.is_some(),
        packed_roughness = packed,
        ms = format_args!("{:.1}", make_us as f64 / 1000.0),
        "DLSS: feature made"
    );
    Some(Feature {
        handle: handle as usize,
        params: params as usize,
        render,
        output,
        quality,
        auto_exposure,
        packed,
        last_evaluated: AtomicU64::new(0),
        early: AtomicBool::new(false),
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FeatureRequest {
    render: [u32; 2],
    output: [u32; 2],
    quality: i32,
    auto_exposure: bool,
    packed: Option<bool>,
}

/// Choose the NGX mode from the active rectangle, never the allocation ceiling.
/// A near-native or one-axis match is still super resolution.
fn feature_request(
    console: Console,
    native_output: Option<(u32, u32)>,
    maximum: [u32; 2],
    render: [u32; 2],
    output: [u32; 2],
    auto_exposure: bool,
) -> FeatureRequest {
    let render = [render[0].min(output[0]), render[1].min(output[1])];
    let native = render == output
        && !output.contains(&0)
        && native_allowed(console, DLSS, native_output)
        && (console == Console::SeriesX || native_output == Some((output[0], output[1])));
    let quality = ngx_quality(render[0] as f32 / output[0].max(1) as f32, native, ultra_quality_refused());
    FeatureRequest {
        render: if native {
            render
        } else {
            std::array::from_fn(|i| maximum[i].max(render[i]).min(output[i]))
        },
        output,
        quality,
        auto_exposure,
        packed: None,
    }
}

#[derive(Default)]
struct FeatureSlot {
    feature: Option<Arc<Feature>>,
    /// A refused creation is only retried with a different request.
    refused: Option<FeatureRequest>,
}

fn ensure_feature(
    ngx: &Ngx,
    ctx: &Context,
    slot: &Mutex<FeatureSlot>,
    raw: *mut c_void,
    render: [u32; 2],
    request: FeatureRequest,
) -> (Option<Arc<Feature>>, bool) {
    let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
    if slot.feature.as_ref().is_some_and(|f| {
        f.output == request.output
            && f.quality == request.quality
            && render[0] <= f.render[0]
            && render[1] <= f.render[1]
            && (f.auto_exposure || !request.auto_exposure)
            && f.packed == request.packed
    }) {
        if slot.feature.as_ref().is_some_and(|f| f.early.swap(false, Relaxed)) {
            early::USED.fetch_add(1, Relaxed);
            tracing::info!(ray_reconstruction = request.packed.is_some(), "DLSS: a frame took the feature made early");
        }
        return (slot.feature.clone(), false);
    }
    let make = slot.refused != Some(request);
    let feature = if make {
        let _held = lock();
        make_feature(ngx, ctx.flags, raw, request).map(Arc::new)
    } else {
        None
    };
    slot.refused = feature.is_none().then_some(request);
    let old = std::mem::replace(&mut slot.feature, feature.clone());
    // Dropping the last share calls NGX and takes its lock.
    drop(slot);
    drop(old);
    (feature, make)
}

fn release_idle(slot: &Mutex<FeatureSlot>) -> bool {
    let feature = slot.lock().unwrap_or_else(|e| e.into_inner()).feature.take();
    feature.is_some()
}

/// Keep the DLSS Super Resolution feature resident in VRAM while DLSS Ray
/// Reconstruction is active (`LARP_DLSS_KEEP_SR`: default on; set `0`/`off`
/// to free SR when RR runs). Prevents synchronous NGX feature re-creation
/// freezes on cutscenes and black fades that briefly drop back from RR to SR
/// (credit: Xmarc / @recompdev).
fn keep_sr_with_rr() -> bool {
    static KEEP: OnceLock<bool> = OnceLock::new();
    *KEEP.get_or_init(|| crate::enabled_by_default("LARP_DLSS_KEEP_SR"))
}

// A first frame rendered with RR can leave the SR slot empty until a
// cutscene. Create that fallback once alongside the first RR feature when
// the adapter has room. Never extend G-buffer lifetimes across scene cuts.
fn prewarm_room(budget: u64, used: u64) -> bool {
    budget >= 10 << 30 && budget.saturating_sub(used) >= 2 << 30
}

fn prewarm_sr() -> bool {
    keep_sr_with_rr() && crate::enabled_by_default("LARP_RR_PREWARM_SR")
        && crate::cardmem::figures().is_some_and(|m| prewarm_room(m.budget, m.used))
}

impl Feature {
    fn needs_reset(&self, dispatch: u64, reset: bool) -> bool {
        reset || self.last_evaluated.load(Relaxed).checked_add(1) != Some(dispatch)
    }

    fn evaluated(&self, dispatch: u64, result: u32) {
        self.last_evaluated.store(if succeeded(result) { dispatch } else { 0 }, Relaxed);
    }
}

fn view_to_clip(planes: [f32; 2], fov: f32, aspect: f32, depth_inverted: bool) -> Option<[[f32; 4]; 4]> {
    let near = planes[0].min(planes[1]);
    let far = planes[0].max(planes[1]);
    if !(near > 0.0 && far > near && far.is_finite() && fov > 0.01 && fov < 3.1 && aspect > 0.1 && aspect < 10.0) {
        return None;
    }
    let sx = 1.0 / ((fov / 2.0).tan() * aspect);
    let sy = 1.0 / (fov / 2.0).tan();
    let (a, b) = if depth_inverted {
        (near / (far - near), near * far / (far - near))
    } else {
        (far / (near - far), near * far / (near - far))
    };
    Some([[sx, 0.0, 0.0, 0.0], [0.0, sy, 0.0, 0.0], [0.0, 0.0, a, -1.0], [0.0, 0.0, b, 0.0]])
}

#[allow(clippy::too_many_arguments)]
fn set_eval_common(
    map: &Map,
    color: *mut c_void,
    out: *mut c_void,
    depth: *mut c_void,
    vectors: *mut c_void,
    exposure: Option<*mut c_void>,
    jitter: [f32; 2],
    scale: [f32; 2],
    render: [u32; 2],
    frame_ms: f32,
    pre_exposure: f32,
    reset: bool,
) {
    map.set_resource(c"Color", color);
    map.set_resource(c"Output", out);
    map.set_resource(c"Depth", depth);
    map.set_resource(c"MotionVectors", vectors);
    map.set_resource(c"ExposureTexture", exposure.unwrap_or(std::ptr::null_mut()));
    map.set_f32(c"Jitter.Offset.X", jitter[0]);
    map.set_f32(c"Jitter.Offset.Y", jitter[1]);
    map.set_f32(c"MV.Scale.X", if scale[0] == 0.0 { 1.0 } else { scale[0] });
    map.set_f32(c"MV.Scale.Y", if scale[1] == 0.0 { 1.0 } else { scale[1] });
    map.set_i32(c"Reset", i32::from(reset));
    map.set_f32(c"Sharpness", 0.0);
    map.set_u32(c"DLSS.Render.Subrect.Dimensions.Width", render[0]);
    map.set_u32(c"DLSS.Render.Subrect.Dimensions.Height", render[1]);
    map.set_f32(c"DLSS.Pre.Exposure", sanitize_pre_exposure(pre_exposure));
    map.set_f32(c"DLSS.Exposure.Scale", 1.0);
    map.set_f32(c"FrameTimeDeltaInMsec", frame_ms);
}

static DISPATCH_EPOCH: OnceLock<std::time::Instant> = OnceLock::new();
static LAST_DISPATCH_US: AtomicU64 = AtomicU64::new(0);

fn measure_dispatch_ms() -> Option<f32> {
    let epoch = *DISPATCH_EPOCH.get_or_init(std::time::Instant::now);
    let now_us = (epoch.elapsed().as_micros() as u64).max(1);
    let prev_us = LAST_DISPATCH_US.swap(now_us, Relaxed);
    if prev_us == 0 {
        return None;
    }
    Some(now_us.saturating_sub(prev_us) as f32 / 1000.0)
}

/// Sanitizes `FrameTimeDeltaInMsec`: rejects `0`/NaN/negative/huge spikes and
/// automatically rescues callers passing frame deltas in seconds (e.g. `0.0167`
/// or `0.0333` when measured wall-clock time is `>= 2 ms`), returning
/// `(sanitized_ms, was_corrected)`.
fn sanitize_frame_ms(title_ms: f32, measured_ms: Option<f32>) -> (f32, bool) {
    let fallback = measured_ms
        .filter(|m| m.is_finite() && (1.0..=250.0).contains(m))
        .unwrap_or(16.666_666);
    if !title_ms.is_finite() || title_ms <= 0.0 {
        return (fallback, true);
    }
    if title_ms < 1.0 {
        if measured_ms.is_none_or(|m| m >= 2.0) {
            let as_ms = title_ms * 1000.0;
            if (1.0..=500.0).contains(&as_ms) {
                return (as_ms.clamp(1.0, 250.0), true);
            }
            return (fallback, true);
        }
        return (title_ms.max(0.25), false);
    }
    if title_ms > 250.0 {
        return (250.0, true);
    }
    (title_ms, false)
}

fn parse_reactive_boost(raw: Option<&str>) -> f32 {
    raw.and_then(|s| s.trim().parse::<f32>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .map_or(1.0, |v| v.clamp(1.0, 4.0))
}

pub(crate) fn reactive_boost() -> f32 {
    static BOOST: OnceLock<f32> = OnceLock::new();
    *BOOST.get_or_init(|| parse_reactive_boost(crate::env_var("LARP_DLSS_REACTIVE_BOOST").ok().as_deref()))
}

fn use_transparency_mask() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| crate::enabled_by_default("LARP_DLSS_TRANSPARENCY_MASK"))
}

/// Resolves a concrete SRV format when the title's reactive/transparency mask
/// resource was created typeless (`DXGI_FORMAT_*_TYPELESS`).
pub(crate) fn mask_srv_format(
    tex_format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
    ffx_format: u32,
) -> windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT {
    use windows::Win32::Graphics::Dxgi::Common::*;
    if !crate::rr::typeless(tex_format.0 as u32) {
        return tex_format;
    }
    if let Some(concrete) = crate::ffx::dxgi_from_surface_format(ffx_format) {
        return concrete;
    }
    match tex_format {
        DXGI_FORMAT_R8_TYPELESS => DXGI_FORMAT_R8_UNORM,
        DXGI_FORMAT_R16_TYPELESS => DXGI_FORMAT_R16_UNORM,
        DXGI_FORMAT_R32_TYPELESS => DXGI_FORMAT_R32_FLOAT,
        DXGI_FORMAT_R8G8B8A8_TYPELESS => DXGI_FORMAT_R8G8B8A8_UNORM,
        DXGI_FORMAT_B8G8R8A8_TYPELESS => DXGI_FORMAT_B8G8R8A8_UNORM,
        DXGI_FORMAT_R16G16B16A16_TYPELESS => DXGI_FORMAT_R16G16B16A16_FLOAT,
        DXGI_FORMAT_R8G8_TYPELESS => DXGI_FORMAT_R8G8_UNORM,
        DXGI_FORMAT_R16G16_TYPELESS => DXGI_FORMAT_R16G16_FLOAT,
        _ => DXGI_FORMAT_R8_UNORM,
    }
}

/// The title's reactive and transparency masks combined into one mask of
/// the render size (the larger of the two, boosted as DLSS's is), for an
/// upscaler with one mask input (XeSS's responsive mask). `always`: a mask
/// of zeros where the title hands neither (a context made to take a mask
/// takes one each dispatch). `None`: no mask, or the combiner refused.
pub(crate) fn combined_mask(
    list: &crate::host::HostList,
    render: [u32; 2],
    reactive: (This, u32),
    transparency: (This, u32),
    always: bool,
) -> Option<ID3D12Resource> {
    let srv = |(mask, ffx_format): (This, u32)| {
        input_resource(list, mask).map(|r| {
            // SAFETY: a live host resource.
            let format = unsafe { r.GetDesc() }.Format;
            (r, mask_srv_format(format, ffx_format))
        })
    };
    let reactive = srv(reactive);
    let transparency = srv(transparency).filter(|_| use_transparency_mask());
    bias_mask::record(list, render, reactive, transparency, reactive_boost(), always)
}

fn direct_bias_mask_usable(desc_w: u64, desc_h: u32, format: i32, render: [u32; 2], has_trans: bool, boost: f32) -> bool {
    !has_trans
        && (boost - 1.0).abs() < 1e-4
        && desc_w == u64::from(render[0])
        && desc_h == render[1]
        && matches!(format, 61 | 54 | 41 | 28 | 29 | 87 | 91 | 10)
}

/// The features made ahead of the first frame that needs them (2.5).
///
/// The v2.4 playtest made the Ray Reconstruction feature inside the first
/// world frame, on the presenting thread, while the PC paged: 8,765 ms,
/// then the standby Super Resolution feature right behind it (822 ms), and
/// the frame took 10,458 ms. The title makes its upscaler context about
/// 90 s before that (at its menus), with the output, the largest render
/// size and the flags the features need. So the features are made then, on
/// a thread of their own, at the largest render size, Super Resolution
/// first (it is also the stand-in while Ray Reconstruction is still being
/// made: the same switch the cutscenes make), Ray Reconstruction second.
///
/// NGX's calls go one at a time ([`lock`]): while one is being made a
/// frame that would upscale skips the upscale (its output keeps the
/// picture before) instead of waiting, for at most [`SKIP_MOST`] frames,
/// each counted and the first said; past that it waits for the making to
/// end, as before 2.5, and says how long. `DAIRI_DLSS_EARLY=0` turns it off.
mod early {
    use super::*;
    use std::sync::atomic::AtomicU32;
    use windows::Win32::Graphics::Direct3D12::*;

    /// Frames that may skip their upscale while a feature is made.
    pub(super) const SKIP_MOST: u32 = 30;
    /// The longest a frame past [`SKIP_MOST`] waits for the making to end.
    const WAIT_MOST: std::time::Duration = std::time::Duration::from_secs(3);

    static BUSY: AtomicBool = AtomicBool::new(false);
    static SKIPPED: AtomicU32 = AtomicU32::new(0);
    pub(super) static MADE: AtomicU64 = AtomicU64::new(0);
    pub(super) static USED: AtomicU64 = AtomicU64::new(0);
    static WAITED_MS: AtomicU64 = AtomicU64::new(0);

    pub(super) fn wanted() -> bool {
        crate::enabled_by_default("DAIRI_DLSS_EARLY")
    }

    /// Which features to make, in order: `None` for Super Resolution,
    /// `Some(packed)` for Ray Reconstruction. Super Resolution comes first
    /// whenever it is made, so a frame that comes while Ray Reconstruction
    /// is being made has a stand-in; it is made beside Ray Reconstruction
    /// only where the standby copy would be ([`prewarm_sr`]). The
    /// converted G-buffer (the playtest's case) packs roughness.
    pub(super) fn plan(rr: bool, sr_beside_rr: bool) -> Vec<Option<bool>> {
        match (rr, sr_beside_rr) {
            (false, _) => vec![None],
            (true, true) => vec![None, Some(true)],
            (true, false) => vec![Some(true)],
        }
    }

    /// Whether a frame skips its upscale: only while a feature is being
    /// made, and for at most [`SKIP_MOST`] frames in all.
    pub(super) fn may_skip(busy: bool, skipped: u32) -> bool {
        busy && skipped < SKIP_MOST
    }

    /// From the dispatch: true when this frame skips its upscale. Past the
    /// skips allowed it waits here for the making to end.
    pub(super) fn skip_frame() -> bool {
        if !BUSY.load(Relaxed) {
            return false;
        }
        let skipped = SKIPPED.load(Relaxed);
        if may_skip(true, skipped) {
            let n = SKIPPED.fetch_add(1, Relaxed) + 1;
            if n == 1 {
                tracing::info!(
                    most = SKIP_MOST,
                    "DLSS: a frame came while a feature made early was still being made; it keeps the picture before \
                     (skipped, counted) instead of waiting"
                );
            }
            return true;
        }
        // Bounded: NGX's own calls are under [`lock`] anyway, so past this
        // the frame goes on and takes its turn there.
        let started = std::time::Instant::now();
        while BUSY.load(Relaxed) && started.elapsed() < WAIT_MOST {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let ms = started.elapsed().as_millis() as u64;
        WAITED_MS.fetch_add(ms, Relaxed);
        tracing::info!(ms, skipped, "DLSS: waited for a feature made early, past the frames allowed to skip");
        false
    }

    /// The summary's `dlss_early_made`, `dlss_early_used`,
    /// `dlss_early_skipped_frames`, `dlss_early_waited_ms`.
    pub(crate) fn counts() -> (u64, u64, u32, u64) {
        (MADE.load(Relaxed), USED.load(Relaxed), SKIPPED.load(Relaxed), WAITED_MS.load(Relaxed))
    }

    /// From [`create_context`] for a DLSS context.
    pub(super) fn start(ctx: &Context) {
        if !wanted() || NGX.get().is_none() || ctx.max_upscale.contains(&0) || ctx.max_render.contains(&0) {
            return;
        }
        if BUSY.swap(true, Relaxed) {
            return;
        }
        let flags = ctx.flags;
        let (max_render, max_upscale) = (ctx.max_render, ctx.max_upscale);
        let slots = (ctx.feature.clone(), ctx.rr_feature.clone());
        let spawned = std::thread::Builder::new().name("larp-dlss-early".into()).spawn(move || {
            crate::governor::register(crate::governor::Class::Background);
            make_all(flags, max_render, max_upscale, &slots.0, &slots.1);
            BUSY.store(false, Relaxed);
        });
        if spawned.is_err() {
            BUSY.store(false, Relaxed);
        }
    }

    fn make_all(
        flags: u32,
        max_render: [u32; 2],
        max_upscale: [u32; 2],
        sr: &Mutex<FeatureSlot>,
        rr: &Mutex<FeatureSlot>,
    ) {
        let (Some(ngx), Some(host)) = (NGX.get(), crate::host::host()) else { return };
        let native_output = BUDGETED_OUTPUT.get().copied().filter(|_| f32::from_bits(selection() as u32) == 1.0);
        let auto_exposure = flags & FFX_AUTO_EXPOSURE != 0;
        let base = feature_request(crate::console::current(), native_output, max_render, max_render, max_upscale, auto_exposure);
        let rr_on = crate::rr::ready();
        for packed in plan(rr_on, !rr_on || prewarm_sr()) {
            let slot = if packed.is_some() { rr } else { sr };
            let request = FeatureRequest { packed, ..base };
            if covered(slot, request) {
                continue;
            }
            let Some(feature) = make_on_own_list(ngx, host, flags, request) else { continue };
            MADE.fetch_add(1, Relaxed);
            let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
            if slot.feature.is_none() {
                slot.feature = Some(Arc::new(feature));
            }
        }
    }

    fn covered(slot: &Mutex<FeatureSlot>, request: FeatureRequest) -> bool {
        let slot = slot.lock().unwrap_or_else(|e| e.into_inner());
        slot.feature.as_ref().is_some_and(|f| f.output == request.output && f.quality == request.quality && f.packed == request.packed)
    }

    /// Makes one feature on a list of ours, runs it on the graphics queue
    /// and waits for it there, so the title's frames that use it come after.
    fn make_on_own_list(ngx: &Ngx, host: &crate::host::Host, flags: u32, request: FeatureRequest) -> Option<Feature> {
        // SAFETY: plain object creation; the list is ours until it has run.
        unsafe {
            let allocator: ID3D12CommandAllocator = host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT).ok()?;
            let list: ID3D12GraphicsCommandList =
                host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None).ok()?;
            let fence: ID3D12Fence = host.device.CreateFence(0, D3D12_FENCE_FLAG_NONE).ok()?;
            let feature = {
                let _held = lock();
                make_feature(ngx, flags, list.as_raw(), request)
            };
            list.Close().ok()?;
            if let Err(error) = host.run_own(&list, &fence, 1) {
                tracing::warn!(%error, "DLSS: the list of a feature made early did not run");
                return feature;
            }
            // A null event: the call returns once the fence has reached 1.
            let _ = fence.SetEventOnCompletion(1, windows::Win32::Foundation::HANDLE::default());
            if let Some(feature) = &feature {
                feature.early.store(true, Relaxed);
                tracing::info!(ray_reconstruction = request.packed.is_some(), "DLSS: feature made early, before the first frame that needs it");
            }
            feature
        }
    }
}

mod bias_mask {
    use std::sync::{Arc, Mutex, OnceLock};

    use windows::Win32::Graphics::Direct3D12::*;
    use windows::Win32::Graphics::Dxgi::Common::*;

    use crate::barriers::{record_textures, srv_to_uav_around};
    use crate::host::HostList;

    const SOURCE: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), DescriptorTable(SRV(t0, numDescriptors=2), UAV(u0, numDescriptors=1))"
cbuffer Constants : register(b0) {
    uint width;
    uint height;
    uint flags;
    float boost;
};
Texture2D<float4> reactive_in : register(t0);
Texture2D<float4> trans_in : register(t1);
RWTexture2D<unorm float> bias_out : register(u0);

[RootSignature(RS)]
[numthreads(8, 8, 1)]
void main(uint3 id : SV_DispatchThreadID) {
    if (id.x >= width || id.y >= height) {
        return;
    }
    float r = 0.0;
    if ((flags & 1u) != 0u) {
        uint2 sz;
        reactive_in.GetDimensions(sz.x, sz.y);
        uint2 p = (sz.x > 0u && sz.y > 0u) ? min(id.xy * sz / uint2(width, height), sz - 1u) : uint2(0u, 0u);
        float v = reactive_in[p].r;
        r = isfinite(v) ? saturate(v) : 0.0;
    }
    float t = 0.0;
    if ((flags & 2u) != 0u) {
        uint2 sz;
        trans_in.GetDimensions(sz.x, sz.y);
        uint2 p = (sz.x > 0u && sz.y > 0u) ? min(id.xy * sz / uint2(width, height), sz - 1u) : uint2(0u, 0u);
        float v = trans_in[p].r;
        t = isfinite(v) ? saturate(v) : 0.0;
    }
    bias_out[id.xy] = saturate(max(r, t) * boost);
}
"#;

    const VIEWS: usize = 3;
    const RING_SLOTS: usize = 32;
    const GROUP: u32 = 8;

    #[cfg(test)]
    pub(super) fn source() -> &'static str {
        SOURCE
    }

    struct Made {
        root: ID3D12RootSignature,
        pso: ID3D12PipelineState,
    }

    // SAFETY: D3D12 root signatures and PSOs are free-threaded.
    unsafe impl Send for Made {}
    unsafe impl Sync for Made {}

    fn made(device: &ID3D12Device) -> Result<&'static Made, String> {
        static MADE: OnceLock<Result<Made, String>> = OnceLock::new();
        MADE.get_or_init(|| {
            let code = crate::host::compile(SOURCE, windows::core::s!("main"), windows::core::s!("cs_5_1"))
                .map_err(|e| format!("HLSL compile: {e}"))?;
            // SAFETY: compiled DXBC blob contains `[RootSignature(RS)]`.
            unsafe {
                let root: ID3D12RootSignature = device
                    .CreateRootSignature(0, &code)
                    .map_err(|e| format!("CreateRootSignature: {e}"))?;
                let pso: ID3D12PipelineState = device
                    .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                        pRootSignature: std::mem::transmute_copy(&root),
                        CS: D3D12_SHADER_BYTECODE { pShaderBytecode: code.as_ptr().cast(), BytecodeLength: code.len() },
                        ..Default::default()
                    })
                    .map_err(|e| format!("CreateComputePipelineState: {e}"))?;
                Ok(Made { root, pso })
            }
        })
        .as_ref()
        .map_err(Clone::clone)
    }

    struct Ring {
        heap: ID3D12DescriptorHeap,
        tokens: Vec<Arc<()>>,
        next: usize,
    }

    // SAFETY: D3D12 descriptor heaps are free-threaded under `RING` mutex.
    unsafe impl Send for Ring {}

    static RING: Mutex<Option<Ring>> = Mutex::new(None);
    static TARGET: Mutex<Option<([u32; 2], ID3D12Resource)>> = Mutex::new(None);

    pub(super) fn release_targets() {
        drop(TARGET.lock().unwrap_or_else(|e| e.into_inner()).take());
        drop(RING.lock().unwrap_or_else(|e| e.into_inner()).take());
    }

    fn take_slot(list: &HostList, device: &ID3D12Device) -> windows::core::Result<(ID3D12DescriptorHeap, usize)> {
        let mut guard = RING.lock().unwrap_or_else(|e| e.into_inner());
        let ring = match guard.as_mut() {
            Some(r) => r,
            None => {
                // SAFETY: plain shader-visible descriptor heap creation.
                let heap = unsafe {
                    device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                        Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                        NumDescriptors: (VIEWS * RING_SLOTS) as u32,
                        Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                        ..Default::default()
                    })?
                };
                guard.insert(Ring { heap, tokens: (0..RING_SLOTS).map(|_| Arc::new(())).collect(), next: 0 })
            }
        };
        let len = ring.tokens.len();
        if let Some(slot) = (0..len).map(|i| (ring.next + i) % len).find(|&s| Arc::strong_count(&ring.tokens[s]) == 1) {
            std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
            ring.next = (slot + 1) % len;
            list.hold(Box::new(ring.tokens[slot].clone()));
            return Ok((ring.heap.clone(), slot));
        }
        // SAFETY: fallback dedicated descriptor heap when all ring slots are in flight.
        let heap = unsafe {
            device.CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                NumDescriptors: VIEWS as u32,
                Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                ..Default::default()
            })?
        };
        Ok((heap, 0))
    }

    fn target(device: &ID3D12Device, size: [u32; 2]) -> Option<ID3D12Resource> {
        let mut guard = TARGET.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((s, tex)) = guard.as_ref()
            && *s == size
        {
            return Some(tex.clone());
        }
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let mut tex: Option<ID3D12Resource> = None;
        // SAFETY: committed R8_UNORM texture resting in `D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE`.
        unsafe {
            device
                .CreateCommittedResource(
                    &heap,
                    D3D12_HEAP_FLAG_NONE,
                    &D3D12_RESOURCE_DESC {
                        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
                        Width: u64::from(size[0]),
                        Height: size[1],
                        DepthOrArraySize: 1,
                        MipLevels: 1,
                        Format: DXGI_FORMAT_R8_UNORM,
                        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                        Flags: D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
                        ..Default::default()
                    },
                    D3D12_RESOURCE_STATE_ALL_SHADER_RESOURCE,
                    None,
                    &mut tex,
                )
                .ok()?;
        }
        let tex = tex?;
        crate::hostmem::committed(crate::hostmem::Pool::Sharpen, &heap, &tex);
        *guard = Some((size, tex.clone()));
        Some(tex)
    }

    pub(super) fn record(
        list: &HostList,
        render: [u32; 2],
        reactive: Option<(&ID3D12Resource, DXGI_FORMAT)>,
        trans: Option<(&ID3D12Resource, DXGI_FORMAT)>,
        boost: f32,
        always: bool,
    ) -> Option<ID3D12Resource> {
        if (reactive.is_none() && trans.is_none() && !always) || render[0] == 0 || render[1] == 0 {
            return None;
        }
        let host = crate::host::host()?;
        let made = match made(&host.device) {
            Ok(m) => m,
            Err(why) => {
                static SAID: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
                if !SAID.swap(true, std::sync::atomic::Ordering::Relaxed) {
                    tracing::warn!("DLSS: bias-mask combiner disabled ({why})");
                }
                return None;
            }
        };
        let out = target(&host.device, render)?;
        let (heap, slot) = take_slot(list, &host.device).ok()?;
        let srv = |format: DXGI_FORMAT| D3D12_SHADER_RESOURCE_VIEW_DESC {
            Format: format,
            ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
            Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
            Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_SRV { MipLevels: 1, ..Default::default() } },
        };
        let uav = D3D12_UNORDERED_ACCESS_VIEW_DESC {
            Format: DXGI_FORMAT_R8_UNORM,
            ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
            Anonymous: D3D12_UNORDERED_ACCESS_VIEW_DESC_0 { Texture2D: D3D12_TEX2D_UAV::default() },
        };
        // SAFETY: live device, resources, and isolated descriptor ring slot.
        let gpu_table = unsafe {
            let step = host.device.GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV) as usize;
            let offset = slot * VIEWS * step;
            let start = heap.GetCPUDescriptorHandleForHeapStart().ptr + offset;
            let at = |i: usize| D3D12_CPU_DESCRIPTOR_HANDLE { ptr: start + i * step };
            let (r_res, r_fmt) = match reactive {
                Some((r, f)) => (Some(r), f),
                None => (None, DXGI_FORMAT_R8_UNORM),
            };
            let (t_res, t_fmt) = match trans {
                Some((r, f)) => (Some(r), f),
                None => (None, DXGI_FORMAT_R8_UNORM),
            };
            host.device.CreateShaderResourceView(r_res, Some(&srv(r_fmt)), at(0));
            host.device.CreateShaderResourceView(t_res, Some(&srv(t_fmt)), at(1));
            host.device.CreateUnorderedAccessView(&out, None, Some(&uav), at(2));
            D3D12_GPU_DESCRIPTOR_HANDLE { ptr: heap.GetGPUDescriptorHandleForHeapStart().ptr + offset as u64 }
        };
        let flags = u32::from(reactive.is_some()) | (u32::from(trans.is_some()) << 1);
        let boost = if boost.is_finite() { boost.clamp(1.0, 4.0) } else { 1.0 };
        let words = [render[0], render[1], flags, boost.to_bits()];
        let [to_uav, to_srv] = srv_to_uav_around(&out);
        list.keep(&out);
        list.keep(&heap);
        list.note_gpu_work();
        record_textures(&list.list, &[to_uav]);
        // SAFETY: open host command list, live root signature/PSO and descriptor heap.
        unsafe {
            list.list.SetDescriptorHeaps(&[Some(heap)]);
            list.list.SetComputeRootSignature(&made.root);
            list.list.SetPipelineState(&made.pso);
            list.list.SetComputeRoot32BitConstants(0, 4, words.as_ptr().cast(), 0);
            list.list.SetComputeRootDescriptorTable(1, gpu_table);
            list.list.Dispatch(render[0].div_ceil(GROUP), render[1].div_ceil(GROUP), 1);
        }
        record_textures(&list.list, &[to_srv]);
        Some(out)
    }
}

/// The title's pre-exposure where DLSS can use it (finite and above 0),
/// else 1: a NaN, an infinity, a 0 or a negative one would darken or blank
/// the picture DLSS hands back.
fn sanitize_pre_exposure(pre_exposure: f32) -> f32 {
    if pre_exposure.is_finite() && pre_exposure > 0.0 { pre_exposure } else { 1.0 }
}

/// A title resource's host copy, made readable as a draw's shader view is
/// (`draw.rs` `readable`): the title hands its upscaler inputs in a layout
/// shaders read them in.
fn input(list: &crate::host::HostList, resource: This) -> Option<*mut c_void> {
    input_resource(list, resource).map(ID3D12Resource::as_raw)
}

/// As [`input`], the host copy itself (for [`crate::fsr`]).
pub(crate) fn input_resource<'a>(list: &crate::host::HostList, resource: This) -> Option<&'a ID3D12Resource> {
    const NON_PIXEL_SHADER_RESOURCE: u32 = 0x40;
    if resource.is_null() {
        return None;
    }
    let aliased = crate::resource::alias_of(resource).is_some_and(|source| crate::texture::alias(list, resource, source));
    #[cfg(feature = "diagnostics")]
    if !aliased
        && let Some(t) = crate::resource::host_resource(resource)
        && crate::texture::title_written(t)
    {
        crate::texture::used(resource);
    }
    #[cfg(not(feature = "diagnostics"))]
    let _ = aliased;
    crate::list::uses(list, resource, NON_PIXEL_SHADER_RESOURCE);
    crate::resource::host_resource(resource)
}

/// The output's host copy: the title hands its upscaler an output in the
/// unordered access layout.
fn output(list: &crate::host::HostList, resource: This) -> Option<*mut c_void> {
    output_resource(list, resource).map(ID3D12Resource::as_raw)
}

/// As [`output`], the host copy itself (for [`crate::fsr`]).
pub(crate) fn output_resource<'a>(list: &crate::host::HostList, resource: This) -> Option<&'a ID3D12Resource> {
    const UNORDERED_ACCESS: u32 = 0x8;
    if resource.is_null() {
        return None;
    }
    crate::list::uses(list, resource, UNORDERED_ACCESS);
    crate::resource::host_resource(resource)
}

/// `ffxDispatch(context, description)`: on an FSR context the runtime's
/// dispatch ([`crate::fsr::dispatch`]), else DLSS evaluated where the
/// title's list stands.
pub extern "system" fn dispatch(context: *mut *mut c_void, desc: *const u8) -> u32 {
    let _zone = larp_tracy::zone!("upscaler: evaluate");
    if context.is_null() || desc.is_null() {
        return FFX_PARAMETER;
    }
    if header_type(desc) != DISPATCH_UPSCALE {
        once_unknown("dispatch", header_type(desc));
        return FFX_UNKNOWN_DESCTYPE;
    }
    // SAFETY: the title's slot, holding what `create_context` wrote.
    let ctx = unsafe { context.read() };
    if ctx.is_null() {
        return FFX_PARAMETER;
    }
    // SAFETY: made by `create_context`, alive until the title destroys it.
    let ctx = unsafe { &*ctx.cast::<Context>() };
    let title_list = read::<usize>(desc, 0x10) as This;
    // `FfxApiResource`: the resource first, `format` at +0x0C, `state` at +0x28 (0x30 bytes each).
    let resource = |offset: usize| read::<usize>(desc, offset) as This;
    let res_fmt = |offset: usize| read::<u32>(desc, offset + 0x0C);
    let res_state = |offset: usize| read::<u32>(desc, offset + 0x28);
    let (color, depth, vectors, exposure, out) =
        (resource(0x18), resource(0x48), resource(0x78), resource(0xA8), resource(0x138));
    let reactive = resource(0xD8);
    let transparency = resource(0x108);
    let (color_state, depth_state, vectors_state, exposure_state, reactive_state, trans_state) = (
        res_state(0x18),
        res_state(0x48),
        res_state(0x78),
        res_state(0xA8),
        res_state(0xD8),
        res_state(0x108),
    );
    let reactive_ffx_fmt = res_fmt(0xD8);
    let trans_ffx_fmt = res_fmt(0x108);
    let mut jitter: [f32; 2] = [read(desc, 0x168), read(desc, 0x16C)];
    if ctx.fsr.is_none() && NGX.get().is_some_and(|ngx| ngx.negate_jitter) {
        jitter = [-jitter[0], -jitter[1]];
    }
    let scale: [f32; 2] = [read(desc, 0x170), read(desc, 0x174)];
    let render: [u32; 2] = [read(desc, 0x178), read(desc, 0x17C)];
    let upscale: [u32; 2] = [read(desc, 0x180), read(desc, 0x184)];
    let raw_frame_ms: f32 = read(desc, 0x190);
    let measured_ms = measure_dispatch_ms();
    let (frame_ms, frame_ms_fixed) = sanitize_frame_ms(raw_frame_ms, measured_ms);
    if frame_ms_fixed {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::info!(
                raw_frame_ms,
                sanitized_frame_ms = frame_ms,
                ?measured_ms,
                upscaler = if ctx.fsr.is_some() { "FSR" } else if ctx.xess.is_some() { "XeSS" } else { "DLSS" },
                "upscaler: sanitized invalid or non-millisecond FrameTimeDeltaInMsec (said once)"
            );
        }
    }
    let pre_exposure: f32 = read(desc, 0x194);
    let reset = read::<u8>(desc, 0x198) != 0;
    let dispatch_flags: u32 = read(desc, 0x1AC);
    if dispatch_flags != 0 && ctx.fsr.is_none() && ctx.xess.is_none() {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::warn!(flags = format_args!("{dispatch_flags:#x}"), "DLSS: a dispatch has FidelityFX flags DLSS has no input for (said once)");
        }
    }
    SIZES.store(pack_sizes([render[0], render[1], upscale[0], upscale[1]]), Relaxed);
    if upscale[0] > 0 && render[0] > 0 {
        crate::mip_bias::set_scale(Some(render[0] as f32 / upscale[0] as f32));
    }
    {
        let mut j = JITTER.lock().unwrap_or_else(|e| e.into_inner());
        let j = j.get_or_insert([f32::MAX, f32::MIN, f32::MAX, f32::MIN]);
        *j = [j[0].min(jitter[0]), j[1].max(jitter[0]), j[2].min(jitter[1]), j[3].max(jitter[1])];
    }
    {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::debug!(
                render = format_args!("{}x{}", render[0], render[1]),
                upscale = format_args!("{}x{}", upscale[0], upscale[1]),
                jitter = format_args!("{} {}", jitter[0], jitter[1]),
                motion_scale = format_args!("{} {}", scale[0], scale[1]),
                frame_ms,
                raw_frame_ms,
                pre_exposure,
                reset,
                exposure_given = !exposure.is_null(),
                reactive_given = !reactive.is_null(),
                reactive_state = format_args!("{reactive_state:#x}"),
                transparency_given = !transparency.is_null(),
                trans_state = format_args!("{trans_state:#x}"),
                upscaler = if ctx.fsr.is_some() {
                    "FSR"
                } else if ctx.xess.is_some() {
                    "XeSS"
                } else {
                    "DLSS"
                },
                "upscaler: the title's first upscaler dispatch"
            );
        }
    }
    #[cfg(feature = "diagnostics")]
    asked(
        Asked {
            resources: [color, depth, vectors, exposure, out].map(|r| r as usize),
            sizes: [render[0], render[1], upscale[0], upscale[1]],
            reset,
            sound: [pre_exposure.is_finite() && pre_exposure > 0.0, frame_ms.is_finite() && frame_ms > 0.0],
        },
        pre_exposure,
        frame_ms,
    );
    if let Some(fsr) = &ctx.fsr {
        return crate::fsr::dispatch(fsr, ctx.flags, desc, title_list, frame_ms);
    }
    if let Some(xess) = &ctx.xess {
        let mut code = FFX_ERROR;
        let mut ran = false;
        crate::list::with_state(title_list, |list, state| {
            ran = true;
            let asked = crate::xess::Dispatch {
                color,
                depth,
                vectors,
                exposure,
                reactive: (reactive, reactive_ffx_fmt),
                transparency: (transparency, trans_ffx_fmt),
                output: out,
                jitter,
                vectors_scale: scale,
                render,
                upscale,
                pre_exposure,
                reset,
            };
            if crate::xess::dispatch(xess, list, state, &asked).is_err() {
                return;
            }
            code = FFX_OK;
            crate::dlssfg::dispatched(
                list,
                title_list,
                &crate::dlssfg::Dispatched {
                    depth,
                    vectors,
                    render,
                    upscale,
                    vectors_scale: scale,
                    jitter,
                    reset,
                    planes: [read(desc, 0x19C), read(desc, 0x1A0)],
                    fov: read(desc, 0x1A4),
                    depth_inverted: ctx.flags & FFX_DEPTH_INVERTED != 0,
                    vectors_jittered: ctx.flags & FFX_MV_JITTERED != 0,
                    vectors_at_output: ctx.flags & FFX_DISPLAY_RESOLUTION_MV != 0,
                },
            );
        });
        if !ran {
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::warn!(
                    list = format_args!("{:#x}", title_list as usize),
                    "XeSS: a dispatch recorded nothing; the list the title named has no host list (said once)"
                );
            }
        }
        return code;
    }
    let Some(ngx) = NGX.get() else { return FFX_ERROR };
    if early::skip_frame() {
        return FFX_ERROR;
    }
    let mut code = FFX_ERROR;
    let mut ran = false;
    let (title_color, title_depth, title_vectors) = (color, depth, vectors);
    let dispatch = ctx.dispatches.fetch_add(1, Relaxed) + 1;
    crate::list::with_state(title_list, |list, state| {
        ran = true;
        // The colour's host copy once, for the upscaler and Ray Reconstruction both.
        let color_res = input_resource(list, title_color).cloned();
        let found = (color_res.as_ref().map(Interface::as_raw), input(list, depth), input(list, vectors), output(list, out));
        let (Some(color), Some(depth), Some(vectors), Some(out)) = found else {
            SKIPPED.fetch_add(1, Relaxed);
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::warn!(
                    colour = found.0.is_some(),
                    depth = found.1.is_some(),
                    motion_vectors = found.2.is_some(),
                    output = found.3.is_some(),
                    "DLSS: a dispatch recorded nothing; a resource the title named has no host copy (false), and the \
                     output keeps what it had (said once; counted)"
                );
            }
            return;
        };
        let want_trans = use_transparency_mask();
        let moved: Vec<(This, u32, u32)> = [
            (title_color, color_state),
            (title_depth, depth_state),
            (title_vectors, vectors_state),
            (exposure, exposure_state),
            (reactive, reactive_state),
            (if want_trans { transparency } else { std::ptr::null_mut() }, trans_state),
        ]
        .into_iter()
        .filter(|&(res, st)| {
            !res.is_null()
                && st != 0
                && st & crate::ffx::STATE_COMPUTE_READ == 0
                && crate::resource::host_side(res).is_some()
        })
        .filter_map(|(res, st)| {
            let from = crate::ffx::legacy_state(st);
            let to = 0x40u32; // D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE
            (from != to).then_some((res, from, to))
        })
        .collect();
        for &(res, from, to) in &moved {
            crate::barriers::title_transition(list, res as usize, u32::MAX, from, to);
        }

        let exposure = input(list, exposure);
        let reactive_res = input_resource(list, reactive).cloned();
        let trans_res = want_trans.then(|| input_resource(list, transparency).cloned()).flatten();
        if let Some(ref r) = reactive_res {
            list.keep(r);
        }
        if let Some(ref t) = trans_res {
            list.keep(t);
        }
        if exposure.is_none() {
            NO_EXPOSURE.fetch_add(1, Relaxed);
        }
        let raw = list.list.as_raw();
        let auto_exposure = ctx.flags & FFX_AUTO_EXPOSURE != 0 || exposure.is_none();
        let native_output = BUDGETED_OUTPUT.get().copied().filter(|_| f32::from_bits(selection() as u32) == 1.0);
        let request = feature_request(crate::console::current(), native_output, ctx.max_render, render, upscale, auto_exposure);
        let hdr = ctx.flags & FFX_HDR != 0;
        let planes = [read(desc, 0x19C), read(desc, 0x1A0)];
        let fov = read(desc, 0x1A4);
        let depth_inverted = ctx.flags & FFX_DEPTH_INVERTED != 0;
        let sharpen_src = crate::sharpen::prepare_dlss_target(out, hdr);
        let dlss_out = sharpen_src.as_ref().map_or(out, |(r, _, _)| {
            list.keep(r);
            r.as_raw()
        });
        let boost = reactive_boost();
        // SAFETY: live D3D12 resources returned by `input_resource`.
        let reactive_srv = reactive_res.as_ref().map(|r| (r, mask_srv_format(unsafe { r.GetDesc() }.Format, reactive_ffx_fmt)));
        // SAFETY: live D3D12 resources returned by `input_resource`.
        let trans_srv = trans_res.as_ref().map(|r| (r, mask_srv_format(unsafe { r.GetDesc() }.Format, trans_ffx_fmt)));

        if let Some(guides) = crate::rr::gather(
            list,
            render,
            ctx.flags,
            color_res.as_ref(),
            reactive_srv.as_ref().map(|(r, f)| (*r, *f)),
            trans_srv.as_ref().map(|(r, f)| (*r, *f)),
            boost,
        ) {
            let request = FeatureRequest { packed: Some(guides.packed), ..request };
            let (feature, made) = ensure_feature(ngx, ctx, &ctx.rr_feature, raw, render, request);
            if let Some(feature) = feature {
                crate::cardzones::own(list, "layer: DLSS Ray Reconstruction");
                let map = Map { params: feature.params as *mut Params, layout: ngx.layout };
                let wtv = guides.view.map(|v| v.world_to_view);
                let vtc = view_to_clip(planes, fov, render[0] as f32 / render[1].max(1) as f32, depth_inverted);
                let rr_reset = reset || crate::rr::switching(true);
                let rr_reactive = guides
                    .reactive
                    .as_ref()
                    .map(Interface::as_raw)
                    .or_else(|| reactive_res.as_ref().map(Interface::as_raw));
                let (result, rr_reset) = {
                    let _held = lock();
                    let rr_reset = feature.needs_reset(dispatch, rr_reset);
                    set_eval_common(&map, color, dlss_out, depth, vectors, exposure, jitter, scale, render, frame_ms, pre_exposure, rr_reset);
                    map.set_resource(c"DLSS.Input.DiffuseAlbedo", guides.albedo.as_raw());
                    map.set_resource(c"DLSS.Input.SpecularAlbedo", guides.specular.as_raw());
                    map.set_resource(c"GBuffer.Normals", guides.normals.as_raw());
                    map.set_resource(c"GBuffer.Roughness", guides.roughness.as_ref().map_or(std::ptr::null_mut(), Interface::as_raw));
                    map.set_resource(c"DLSSD.SpecularHitDistance", guides.hit.as_ref().map_or(std::ptr::null_mut(), Interface::as_raw));
                    map.set_resource(c"DLSS.Input.Bias.Current.Color.Mask", rr_reactive.unwrap_or(std::ptr::null_mut()));
                    if rr_reactive.is_some() {
                        map.set_u32(c"DLSS.Input.Bias.Current.Color.Subrect.Base.X", 0);
                        map.set_u32(c"DLSS.Input.Bias.Current.Color.Subrect.Base.Y", 0);
                    }
                    map.set_resource(c"GBuffer.SpecularMvec", guides.specular_mv.as_ref().map_or(std::ptr::null_mut(), Interface::as_raw));
                    map.set_pointer(c"WorldToViewMatrix", wtv.as_ref().map_or(std::ptr::null(), |m| m.as_ptr().cast()));
                    map.set_pointer(c"ViewToClipMatrix", vtc.as_ref().map_or(std::ptr::null(), |m| m.as_ptr().cast()));
                    // SAFETY: open host list, live RR feature, guide textures and parameter map.
                    let result = unsafe { (ngx.evaluate)(raw, feature.handle as *const c_void, map.params, std::ptr::null()) };
                    feature.evaluated(dispatch, result);
                    (result, rr_reset)
                };
                state.after_foreign(list);
                list.hold(Box::new(feature));
                if succeeded(result) {
                    if !keep_sr_with_rr() {
                        release_idle(&ctx.feature);
                    } else if made && dispatch == 1 && prewarm_sr() {
                        let sr = FeatureRequest { packed: None, ..request };
                        let (standby, created) = ensure_feature(ngx, ctx, &ctx.feature, raw, render, sr);
                        if created {
                            state.after_foreign(list);
                        }
                        if let Some(standby) = standby {
                            list.hold(Box::new(standby));
                        } else if created {
                            // A speculative failure must not prevent a later real SR request.
                            let mut slot = ctx.feature.lock().unwrap_or_else(|e| e.into_inner());
                            if slot.refused == Some(sr) {
                                slot.refused = None;
                            }
                        }
                    }
                    crate::rr::took(true);
                    crate::rr::eval_succeeded();
                    EVALUATED.fetch_add(1, Relaxed);
                    RESETS.fetch_add(u64::from(rr_reset), Relaxed);
                    code = FFX_OK;
                } else {
                    crate::rr::eval_failed(result);
                }
            } else {
                if made || guides.converted {
                    state.after_foreign(list);
                }
                crate::rr::creation_failed();
            }
        }

        if code != FFX_OK {
            if !crate::rr::ready() && release_idle(&ctx.rr_feature) {
                crate::rr::release_guides();
            }
            let (feature, made) = ensure_feature(ngx, ctx, &ctx.feature, raw, render, request);
            let mut sr_bias_ran = false;
            if let Some(feature) = feature {
                let sr_bias = match reactive_res.as_ref() {
                    Some(r) => {
                        // SAFETY: live D3D12 resource.
                        let d = unsafe { r.GetDesc() };
                        if direct_bias_mask_usable(d.Width, d.Height, d.Format.0, render, trans_srv.is_some(), boost) {
                            Some(r.clone())
                        } else {
                            let combined = bias_mask::record(
                                list,
                                render,
                                reactive_srv.as_ref().map(|(res, fmt)| (*res, *fmt)),
                                trans_srv.as_ref().map(|(res, fmt)| (*res, *fmt)),
                                boost,
                                false,
                            );
                            sr_bias_ran = combined.is_some();
                            combined.or_else(|| Some(r.clone()))
                        }
                    }
                    None if trans_srv.is_some() => {
                        let combined = bias_mask::record(
                            list,
                            render,
                            None,
                            trans_srv.as_ref().map(|(res, fmt)| (*res, *fmt)),
                            boost,
                            false,
                        );
                        sr_bias_ran = combined.is_some();
                        combined
                    }
                    None => None,
                };
                if let Some(ref mask) = sr_bias {
                    list.keep(mask);
                }
                let _ = sr_bias_ran;
                let map = Map { params: feature.params as *mut Params, layout: ngx.layout };
                crate::cardzones::own(list, "layer: DLSS upscale");
                let sr_reset = reset || crate::rr::switching(false);
                let (result, sr_reset) = {
                    let _held = lock();
                    let sr_reset = feature.needs_reset(dispatch, sr_reset);
                    set_eval_common(&map, color, dlss_out, depth, vectors, exposure, jitter, scale, render, frame_ms, pre_exposure, sr_reset);
                    map.set_resource(
                        c"DLSS.Input.Bias.Current.Color.Mask",
                        sr_bias.as_ref().map_or(std::ptr::null_mut(), Interface::as_raw),
                    );
                    if sr_bias.is_some() {
                        map.set_u32(c"DLSS.Input.Bias.Current.Color.Subrect.Base.X", 0);
                        map.set_u32(c"DLSS.Input.Bias.Current.Color.Subrect.Base.Y", 0);
                    }
                    // SAFETY: an open host list, a live feature and its map.
                    let result = unsafe { (ngx.evaluate)(raw, feature.handle as *const c_void, map.params, std::ptr::null()) };
                    feature.evaluated(dispatch, result);
                    (result, sr_reset)
                };
                state.after_foreign(list);
                list.hold(Box::new(feature));
                if succeeded(result) {
                    crate::rr::took(false);
                    EVALUATED.fetch_add(1, Relaxed);
                    RESETS.fetch_add(u64::from(sr_reset), Relaxed);
                    code = FFX_OK;
                } else {
                    once_failed("evaluating", result);
                }
            } else if made || sr_bias_ran {
                state.after_foreign(list);
            }
        }

        for &(res, from, to) in &moved {
            crate::barriers::title_transition(list, res as usize, u32::MAX, to, from);
        }

        if code == FFX_OK {
            if dispatch == 1 {
                tracing::info!(
                    input = format_args!("{}x{}", render[0], render[1]),
                    output = format_args!("{}x{}", upscale[0], upscale[1]),
                    perf_quality = request.quality,
                    "DLSS: first frame evaluated"
                );
            }
            if let Some((src, strength, mode)) = sharpen_src {
                crate::sharpen::record_from(list, state, &src, out, hdr, strength, mode);
            }
            // The frame's depth, motion vectors and camera, for the frame
            // generated at its present.
            crate::dlssfg::dispatched(
                list,
                title_list,
                &crate::dlssfg::Dispatched {
                    depth: title_depth,
                    vectors: title_vectors,
                    render,
                    upscale,
                    vectors_scale: scale,
                    jitter,
                    reset,
                    planes,
                    fov,
                    depth_inverted,
                    vectors_jittered: ctx.flags & FFX_MV_JITTERED != 0,
                    vectors_at_output: ctx.flags & FFX_DISPLAY_RESOLUTION_MV != 0,
                },
            );
        }
    });
    if !ran {
        SKIPPED.fetch_add(1, Relaxed);
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::warn!(
                list = format_args!("{:#x}", title_list as usize),
                "DLSS: a dispatch recorded nothing; the list the title named has no host list, and the output keeps \
                 what it had (said once; counted)"
            );
        }
    }
    code
}

// SAFETY: two integers that name NGX objects; they are used under `LOCK`.
unsafe impl Send for Feature {}
// SAFETY: as above.
unsafe impl Sync for Feature {}

/// The report's line (diagnostics builds): what was counted since the last.
#[cfg(feature = "diagnostics")]
pub(crate) fn report(frames: f64) {
    if NGX.get().is_none() && !crate::fsr::ready() && !crate::xess::ready() {
        return;
    }
    let per = |v: &AtomicU64| v.swap(0, Relaxed) as f64 / frames;
    let jitter = JITTER.lock().unwrap_or_else(|e| e.into_inner()).take();
    let jitter = jitter.map_or("none".to_owned(), |j| format!("x {:.3}..{:.3}, y {:.3}..{:.3}", j[0], j[1], j[2], j[3]));
    let s = unpack_sizes(SIZES.load(Relaxed));
    let pre = PRE_EXPOSURE.lock().unwrap_or_else(|e| e.into_inner()).take();
    let pre = pre.map_or("none".to_owned(), |(p, bad)| format!("{}..{}, {bad} not finite", p[0], p[1]));
    let fsr = crate::fsr::report(frames);
    let xess = crate::xess::report(frames);
    tracing::debug!(
        "  upscaler (LARP_UPSCALER) per frame: DLSS {:.2} evaluated, {:.2} failed, {:.2} resets, {:.2} dispatches \
         with nothing recorded (no host list or resource), {:.2} without an exposure texture; {fsr}; {xess}; queries {:.2} \
         phase counts, {:.2} jitters, {:.2} memory, {:.2} other; jitter passed {jitter}; pre-exposure passed {pre}; \
         last render {}x{}, output {}x{}; since the start {} DLSS features made, {} released, {} mode picks answered \
         with FidelityFX",
        per(&EVALUATED),
        per(&FAILED),
        per(&RESETS),
        per(&SKIPPED),
        per(&NO_EXPOSURE),
        per(&QUERIES[0]),
        per(&QUERIES[1]),
        per(&QUERIES[2]),
        per(&QUERIES[3]),
        s[0],
        s[1],
        s[2],
        s[3],
        CREATED.load(Relaxed),
        RELEASED.load(Relaxed),
        FORCED.load(Relaxed),
    );
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_boost_only_ever_raises_the_players_scale() {
        assert_eq!(super::boosted(0.5, 0), 0.5);
        assert_eq!(super::boosted(0.5, 0.77f32.to_bits()), 0.77);
        // A player's scale over the boost's wins.
        assert_eq!(super::boosted(1.0, 0.77f32.to_bits()), 1.0);
    }

    #[test]
    fn early_features_come_super_resolution_first_and_skips_are_bounded() {
        assert_eq!(super::early::plan(false, true), vec![None]);
        assert_eq!(super::early::plan(false, false), vec![None]);
        assert_eq!(super::early::plan(true, true), vec![None, Some(true)]);
        assert_eq!(super::early::plan(true, false), vec![Some(true)]);
        assert!(!super::early::may_skip(false, 0));
        assert!(super::early::may_skip(true, 0));
        assert!(super::early::may_skip(true, super::early::SKIP_MOST - 1));
        assert!(!super::early::may_skip(true, super::early::SKIP_MOST));
    }

    #[test]
    fn the_longest_feature_make_is_kept_and_said_in_whole_ms() {
        // The tests of this module make no feature: only these notes.
        super::note_make(120_400);
        assert_eq!(super::note_make(80_000), 120_400, "a shorter make does not lower it");
        assert_eq!(super::note_make(640_600), 640_600);
        assert_eq!(super::feature_make_most_ms(), 641);
    }

    use super::{
        Console, DLSS, FSR, OWN, QUALITY, XESS, feature_request, scaled_size, native_allowed, perf_quality,
        resolved_scale, sanitize_pre_exposure, ngx_quality, quality_fallback,
    };

    #[test]
    fn aligned_dlss_sizes_and_ngx_modes_do_not_depend_on_capacity() {
        for (scale, expected, mode) in [
            (1.0, (1920, 1080), 5), (0.77, (1472, 832), 4), (QUALITY, (1280, 720), 2),
            (0.58, (1120, 624), 1), (0.5, (960, 544), 0), (1.0 / 3.0, (640, 368), 3),
        ] {
            let (w, h) = scaled_size(1920, 1080, scale, DLSS);
            assert_eq!((w, h), expected);
            for console in [Console::SeriesS, Console::SeriesX] {
                let request = feature_request(console, Some((1920, 1080)), [1920, 1088], [w as u32, h as u32], [1920, 1080], true);
                assert_eq!(request.quality, mode);
                assert_eq!(request.render, [1920, 1080]);
            }
        }
        for backend in [FSR, XESS] {
            assert_eq!(scaled_size(1920, 1080, 0.5, backend), (960, 544));
        }
    }

    #[test]
    fn scaled_reflection_buffers_have_no_partial_tiles() {
        assert_eq!(scaled_size(3440, 1440, 0.58, DLSS), (2000, 832));
        assert_eq!(scaled_size(2560, 1440, 0.58, DLSS), (1488, 832));
        assert_eq!(scaled_size(3440, 1440, 0.6003, DLSS), (2064, 864));
        for (width, height) in [(1920, 1080), (2560, 1440), (3440, 1440), (3840, 2160)] {
            for scale in [0.77, QUALITY, 0.58, 0.5, 1.0 / 3.0] {
                let (w, h) = scaled_size(width, height, scale, DLSS);
                assert_eq!((w % 16, h % 16), (0, 0));
                assert!(w <= width && h <= height);
            }
            assert_eq!(scaled_size(width, height, 1.0, DLSS), (width, height));
        }
    }

    #[test]
    fn overlay_reads_one_complete_dispatch() {
        let sizes = [1707, 960, 2560, 1440];
        assert_eq!(super::unpack_sizes(super::pack_sizes(sizes)), sizes);
        assert_eq!(super::pack_sizes([1920, 0, 1920, 1080]), 0);
        assert_eq!(super::pack_sizes([65536, 720, 1920, 1080]), 0);
    }

    #[test]
    fn series_s_native_requires_checked_pools_dlss_and_an_exact_supported_output() {
        let s = Console::SeriesS;
        for (w, h) in [(1280, 720), (1280, 800), (1664, 936), (1680, 1050), (1920, 1080), (1920, 1200), (2560, 1440)] {
            assert_eq!(resolved_scale(1.0, s, DLSS, Some((w, h))), 1.0);
            assert_eq!(scaled_size(w as i32, h as i32, 1.0, DLSS), (w as i32, h as i32));
        }
        for output in [None, Some((0, 0)), Some((2560, 1600)), Some((3840, 2160))] {
            assert!(!native_allowed(s, DLSS, output));
            assert_eq!(resolved_scale(1.0, s, DLSS, output), QUALITY);
        }
        let ok = Some((1280, 720));
        for backend in [OWN, FSR, XESS] {
            assert_eq!(resolved_scale(1.0, s, backend, ok), QUALITY);
        }
        for scale in [0.98, 0.99] {
            assert_eq!(resolved_scale(scale, s, DLSS, ok), QUALITY);
        }
        for scale in [0.77, QUALITY, 0.58, 0.5, 1.0 / 3.0] {
            assert_eq!(resolved_scale(scale, s, DLSS, None), scale);
        }
        assert_eq!(resolved_scale(1.0, Console::SeriesX, DLSS, None), 1.0);
        assert_eq!(resolved_scale(1.0, Console::SeriesX, FSR, None), 1.0);
    }

    #[test]
    fn series_s_ngx_does_not_infer_dlaa_from_capacity_or_width_alone() {
        let output = [1280, 720];
        for render in [[1280, 704], [1264, 720], [848, 480]] {
            let request = feature_request(Console::SeriesS, Some((1280, 720)), output, render, output, false);
            assert_eq!(request.quality, 2);
        }
        for budget in [None, Some((1280, 800))] {
            let request = feature_request(Console::SeriesS, budget, output, output, output, false);
            assert_eq!(request.quality, 2);
        }
    }

    #[test]
    fn sr_prewarm_respects_budget_and_available_room() {
        assert!(!super::prewarm_room(8 << 30, 1 << 30));
        assert!(!super::prewarm_room(11 << 30, 10 << 30));
        assert!(!super::prewarm_room(11 << 30, 12 << 30));
        assert!(super::prewarm_room(11 << 30, 9 << 30));
    }

    #[test]
    fn sanitize_pre_exposure_guards_non_finite_and_non_positive() {
        assert_eq!(sanitize_pre_exposure(0.0), 1.0);
        assert_eq!(sanitize_pre_exposure(-0.0), 1.0);
        assert_eq!(sanitize_pre_exposure(-2.5), 1.0);
        assert_eq!(sanitize_pre_exposure(f32::NAN), 1.0);
        assert_eq!(sanitize_pre_exposure(f32::INFINITY), 1.0);
        assert_eq!(sanitize_pre_exposure(f32::NEG_INFINITY), 1.0);
        assert_eq!(sanitize_pre_exposure(f32::MIN_POSITIVE), f32::MIN_POSITIVE);
        assert_eq!(sanitize_pre_exposure(0.25), 0.25);
        assert_eq!(sanitize_pre_exposure(4.0), 4.0);
    }

    #[test]
    fn dlss_above_1440p_internal_clamps_series_s_safely_and_preserves_series_x_4k() {
        let s = Console::SeriesS;
        let x = Console::SeriesX;
        // Series S at 4K Ultra Quality (0.77) or custom 0.85/0.95 must stay <= 2560x1440 & 16-px aligned.
        for scale in [1.0f32, 0.95, 0.85, 0.77, QUALITY, 0.58, 0.5] {
            for (ow, oh) in [(1920, 1080), (2560, 1440), (3440, 1440), (3840, 2160), (5120, 2160)] {
                let eff = resolved_scale(scale, s, DLSS, Some((ow, oh)));
                let (rw, rh) = super::render_size_for(s, ow as i32, oh as i32, eff, DLSS);
                assert!(rw <= 2560 && rh <= 1440, "Series S {ow}x{oh} @{scale} -> {rw}x{rh}");
                if eff < 1.0 {
                    assert_eq!((rw % 16, rh % 16), (0, 0), "16-px alignment for {ow}x{oh} @{scale}");
                }
                let req = feature_request(s, Some((ow, oh)), [ow, oh], [rw as u32, rh as u32], [ow, oh], true);
                assert!(req.render[0] <= ow && req.render[1] <= oh);
            }
        }
        // Series S 4K Ultra Quality specifically clamps cleanly to 2560x1440 (exact 16:9).
        assert_eq!(super::render_size_for(s, 3840, 2160, 0.77, DLSS), (2560, 1440));
        assert_eq!(super::render_size_for(s, 3440, 1440, 0.77, DLSS), (2560, 1056));
        // Series X keeps full 4K Ultra Quality (2960x1664) and 4K DLAA (3840x2160) intact.
        assert_eq!(super::render_size_for(x, 3840, 2160, 0.77, DLSS), (2960, 1664));
        assert_eq!(super::render_size_for(x, 3840, 2160, 1.0, DLSS), (3840, 2160));
        let req_4k_dlaa = feature_request(x, Some((3840, 2160)), [3840, 2160], [3840, 2160], [3840, 2160], true);
        assert_eq!((req_4k_dlaa.quality, req_4k_dlaa.render), (5, [3840, 2160]));
        // Non-finite or out-of-range scales sanitize cleanly instead of corrupting targets.
        assert_eq!(resolved_scale(f32::NAN, x, DLSS, Some((3840, 2160))), QUALITY);
        assert_eq!(resolved_scale(0.0, x, DLSS, Some((3840, 2160))), QUALITY);
        assert_eq!(resolved_scale(2.5, x, DLSS, Some((3840, 2160))), 1.0);
        // FeatureRequest never emits Width > OutWidth even if caller passes oversized render.
        let clamped = feature_request(x, None, [4096, 2304], [4096, 2304], [3840, 2160], false);
        assert_eq!(clamped.render, [3840, 2160]);
    }

    /// Each mode's render width on the title's grid, at the common output
    /// widths, gives that mode's perf-quality value.
    #[test]
    fn perf_quality_by_mode_on_the_grid() {
        let modes = [(1.0, 5), (0.77, 4), (2.0 / 3.0, 2), (0.58, 1), (0.5, 0), (1.0 / 3.0, 3)];
        for output in [1280, 1920, 2560, 3440, 3840] {
            for (scale, expected) in modes {
                let lines = (f64::from(output) * scale / 16.0 + 0.5).floor() as i32;
                let width = lines.min(output / 16).max(1) * 16;
                assert_eq!(perf_quality(width as f32 / output as f32), expected, "{output} at {scale}");
            }
        }
    }

    #[test]
    fn ultra_quality_maps_to_ngx_4_and_falls_back_to_2_once_refused() {
        // 0.77 and custom 0.85/0.95 scales are UltraQuality (4), not MaxQuality (2).
        for ratio in [0.77, 0.85, 0.95] {
            assert_eq!(ngx_quality(ratio, false, false), 4, "{ratio}");
            assert_eq!(ngx_quality(ratio, true, false), 4, "{ratio}");
            // After a driver refusal every later request asks for MaxQuality,
            // so a made fallback feature matches and is never re-made.
            assert_eq!(ngx_quality(ratio, false, true), 2, "{ratio}");
        }
        // Quality and below never change with the refusal.
        for (ratio, mode) in [(2.0 / 3.0, 2), (0.58, 1), (0.5, 0), (1.0 / 3.0, 3)] {
            assert_eq!(ngx_quality(ratio, false, false), mode);
            assert_eq!(ngx_quality(ratio, false, true), mode);
        }
        // DLAA stays DLAA where native is allowed, MaxQuality where it is not.
        assert_eq!(ngx_quality(1.0, true, true), 5);
        assert_eq!(ngx_quality(1.0, false, false), 2);
        // Only UltraQuality has a fallback; every other refusal is final.
        assert_eq!(quality_fallback(4), Some(2));
        for q in [0, 1, 2, 3, 5] {
            assert_eq!(quality_fallback(q), None);
        }
    }

    #[test]
    fn sanitize_frame_ms_catches_seconds_zero_nan_and_spikes() {
        use super::sanitize_frame_ms;

        // Zero / negative / NaN / Inf fallback to measured wall-clock ms or 16.667 ms.
        assert_eq!(sanitize_frame_ms(0.0, Some(20.0)), (20.0, true));
        assert_eq!(sanitize_frame_ms(-5.0, None), (16.666_666, true));
        assert_eq!(sanitize_frame_ms(f32::NAN, Some(33.3)), (33.3, true));
        assert_eq!(sanitize_frame_ms(f32::INFINITY, Some(25.0)), (25.0, true));

        // Caller passing seconds instead of milliseconds (0.0167s, 0.0333s) gets scaled cleanly to ms.
        let (ms60, fixed60) = sanitize_frame_ms(1.0 / 60.0, Some(16.7));
        assert!(fixed60 && (ms60 - 16.666_666).abs() < 0.01);
        let (ms30, fixed30) = sanitize_frame_ms(1.0 / 30.0, Some(33.3));
        assert!(fixed30 && (ms30 - 33.333_332).abs() < 0.01);

        // Genuine >500 FPS host (`measured_ms < 2.0`) keeps sub-ms delta.
        assert_eq!(sanitize_frame_ms(0.8, Some(0.9)), (0.8, false));

        // Normal ms & spike clamp.
        assert_eq!(sanitize_frame_ms(16.5, Some(16.6)), (16.5, false));
        assert_eq!(sanitize_frame_ms(900.0, Some(20.0)), (250.0, true));
    }

    #[test]
    fn reactive_boost_and_mask_formats_and_hlsl_compile() {
        use super::{bias_mask, direct_bias_mask_usable, mask_srv_format, parse_reactive_boost};
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_R16_UNORM, DXGI_FORMAT_R8_TYPELESS, DXGI_FORMAT_R8_UNORM,
        };

        assert_eq!(parse_reactive_boost(None), 1.0);
        assert_eq!(parse_reactive_boost(Some("bad")), 1.0);
        assert_eq!(parse_reactive_boost(Some("-2.0")), 1.0);
        assert_eq!(parse_reactive_boost(Some("1.75")), 1.75);
        assert_eq!(parse_reactive_boost(Some("10.0")), 4.0);

        assert_eq!(mask_srv_format(DXGI_FORMAT_R8_TYPELESS, 0), DXGI_FORMAT_R8_UNORM);
        assert_eq!(mask_srv_format(DXGI_FORMAT_R8_TYPELESS, 23), DXGI_FORMAT_R16_UNORM);
        assert_eq!(mask_srv_format(DXGI_FORMAT_R8_UNORM, 23), DXGI_FORMAT_R8_UNORM);

        assert!(direct_bias_mask_usable(1920, 1080, 61, [1920, 1080], false, 1.0));
        assert!(!direct_bias_mask_usable(1920, 1080, 61, [1920, 1080], true, 1.0));
        assert!(!direct_bias_mask_usable(1920, 1080, 61, [1920, 1080], false, 1.5));
        assert!(!direct_bias_mask_usable(960, 540, 61, [1920, 1080], false, 1.0));
        assert!(!direct_bias_mask_usable(1920, 1080, 60, [1920, 1080], false, 1.0));

        let code = crate::host::compile(bias_mask::source(), windows::core::s!("main"), windows::core::s!("cs_5_1"))
            .expect("DLSS bias mask combiner HLSL must compile under FXC cs_5_1");
        assert!(!code.is_empty());
    }
}
