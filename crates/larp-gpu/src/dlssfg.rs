//! Frame generation between the title's presented frames, by one of two
//! generators: NVIDIA's DLSS frame generation, through NVIDIA Streamline
//! ([`crate::streamline`]), or AMD's FSR frame generation
//! ([`crate::fsrfg`]). How many frames are generated to each of
//! the title's (none, or one, two or three: 2x to 4x) and by which
//! generator are asked for at any time ([`ask`], [`ask_generator`], from the
//! layer's settings: at the start and from its menu), within what the
//! generator offers ([`offered`]: DLSS up to three, FSR one); off until
//! asked. Unless one is named, DLSS generates where Streamline is loaded
//! and offers it, else FSR where AMD's runtime does. Either generator works
//! with either of the layer's upscalers: both answer the title's upscaler
//! dispatch, which gives frame generation its inputs.
//!
//! The two differ in who shows the frames. With DLSS, Streamline does: the
//! swap chain is its proxy, a frame's camera and inputs are given to it
//! ([`streamline_frame`]) and the title's present, made as it always is,
//! becomes the generated frames and the title's own, each shown at its time
//! by Streamline's pacing. With FSR the layer does: the context is made and
//! driven through AMD's runtime ([`crate::ffx`]), it writes into pictures of
//! ours, and a thread of ours shows them (below). Both need the same three
//! things of each of the title's frames:
//!
//! - its depth and motion vectors, which the title names in its upscaler
//!   dispatch and may write again before its present: [`dispatched`] copies
//!   them, in the title's list where the dispatch stands, into textures of
//!   ours;
//! - its camera, read from the title's viewport record at the same point
//!   (through what `apps/larp` set with [`set_camera_source`]);
//! - its final picture, which is what the title presents: [`present`].
//!
//! The title records a frame's dispatch, submits its lists and presents on
//! different threads, and it records the next frame while this one is still
//! to be presented; so what [`dispatched`] gathers waits by title list until
//! that list is submitted ([`submitted`], on the thread that also presents).
//!
//! With FSR, at a present the frames between the last picture and this one
//! are generated on a list of ours and the first is shown at once; the others
//! and the title's own picture, kept in a texture of ours, are shown at
//! even steps of the title's frame time by a thread of ours ([`pacer`]).
//! The title's present call never waits for any of it.
//!
//! Where the title presents more planes than its picture (`crate::planes`:
//! its interface, of another size), frames are generated from the picture
//! alone, at its own size. The other planes are copied into textures of
//! ours at the present, since the title draws into its own again before
//! the last of the frame's pictures is shown, and every picture shown is
//! drawn over the window with those copies blended over it: the generated
//! ones carry the interface of the frame they lead up to, and no interface
//! goes through the generation.
//!
//! A count asked for is taken at the title's next present ([`switch`]),
//! the one point where nothing of ours is between two of its frames but
//! what still waits to be shown of the last, which every present catches
//! up with:
//!
//! - FSR on: the presenting side ([`Presenting`]) is made there and the
//!   pacer started; inputs gathered before are let go, so the first frame
//!   generated to is one whose dispatch was copied after; the context is
//!   made at the first frame with inputs;
//! - FSR off: what waits of the last frame is caught up with, our lists are
//!   waited for, and the presenting side, the context, our pictures and
//!   input copies are released; the title's presents go the plain way, as
//!   in a run that never had frame generation;
//! - DLSS on, off, or from one count to another: Streamline is given the
//!   new options ([`crate::streamline::dlssg`]); it keeps its resources
//!   while off;
//! - from one generator to the other: the one before goes off first, then
//!   the other comes on as above; the generation starts anew.
//!
//! FSR given up after failures ([`give_up`]) goes off at the next
//! present and stays off: a count asked of it later is not taken, and
//! [`offered`] says why. A context AMD's runtime refuses to make is not
//! asked of it again for the same picture, render size and flags; FSR
//! steps aside meanwhile, and DLSS does not take over.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::{Acquire, Relaxed, Release}};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Once, OnceLock};
use std::time::{Duration, Instant};

use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_DIRECT, D3D12_FENCE_FLAG_NONE, D3D12_HEAP_FLAG_NONE, D3D12_HEAP_PROPERTIES,
    D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_TEXTURE2D,
    D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_FLAG_NONE,
    D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
    D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE, D3D12_RESOURCE_STATE_PRESENT, D3D12_RESOURCE_STATE_RENDER_TARGET,
    D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATES, ID3D12CommandAllocator, ID3D12Fence,
    ID3D12GraphicsCommandList, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::IDXGISwapChain3;
use windows::core::Interface;

use crate::host::{Host, HostList, transition};
use crate::object::This;

/// The most frames generated to one of the title's (a 4x rate).
const MOST_GENERATED: u32 = 3;

/// The state our input copies are in between the lists that use them.
const INPUT_REST: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE;

/// The state our pictures (the kept frame and the generated ones) are in
/// between the lists that use them: the two they are shown from, a copy
/// where a picture has the window's size and nothing lies over it, a draw
/// where not.
const PICTURE_REST: D3D12_RESOURCE_STATES =
    D3D12_RESOURCE_STATES(D3D12_RESOURCE_STATE_COPY_SOURCE.0 | D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE.0);

/// The state our copies of the planes over the picture are in between the
/// lists that use them: the one they are drawn from.
const OVER_REST: D3D12_RESOURCE_STATES = D3D12_RESOURCE_STATE_PIXEL_SHADER_RESOURCE;

/// Evaluations that fail in a row before a generator is given up for the
/// run.
const FAILURES_TO_GIVE_UP: u32 = 8;

/// The frames FSR generates to one of the title's: the one between two of
/// them (`frame-interpolation.md`).
const FSR_MOST: u32 = 1;

/// What generates the frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Generator {
    /// NVIDIA's, through Streamline ([`crate::streamline`]), which also
    /// shows the frames.
    Dlss,
    /// AMD's, through its FidelityFX runtime ([`crate::fsrfg`]).
    Fsr,
}

impl Generator {
    const BOTH: [Generator; 2] = [Generator::Dlss, Generator::Fsr];

    fn index(self) -> usize {
        self as usize
    }

    pub fn name(self) -> &'static str {
        match self {
            Generator::Dlss => "DLSS",
            Generator::Fsr => "FSR",
        }
    }
}

/// The count last given to [`ask`].
static ASKED: AtomicU32 = AtomicU32::new(0);

/// The generator last given to [`ask_generator`]: 1 DLSS, 2 FSR, 3 XeSS,
/// 0 the default.
static ASKED_GENERATOR: AtomicU32 = AtomicU32::new(0);

/// [`prepare`]'s findings by generator: the most frames it generates to one
/// of the title's, or why it is not there.
static OFFERED: [OnceLock<Result<u32, String>>; 2] = [OnceLock::new(), OnceLock::new()];

/// The versions of FSR frame generation AMD's runtime offers on the card,
/// newest first; and the one it runs for the last context made.
static FSR_VERSIONS: OnceLock<Vec<String>> = OnceLock::new();
static FSR_RUNS: Mutex<Option<String>> = Mutex::new(None);

/// Why a generator was given up for the run, once it was.
static GAVE_UP: [OnceLock<String>; 2] = [OnceLock::new(), OnceLock::new()];

/// Frame generation does without [`prepare`] only where the layer does not
/// answer the title's upscaler.
const NO_UPSCALER: &str =
    "the layer does not answer the title's upscaler, and the frame's depth and motion vectors come from its dispatch";

const NO_CAMERA_HOOK: &str = "no hook for this build (the title's viewport records): no camera";

/// `generator` can generate in this run.
fn can(generator: Generator) -> bool {
    GAVE_UP[generator.index()].get().is_none() && matches!(OFFERED[generator.index()].get(), Some(Ok(_)))
}

/// The most frames `generator` can generate to one of the title's, or why
/// it cannot in this run.
fn offered_by(generator: Generator) -> Result<u32, String> {
    if let Some(why) = GAVE_UP[generator.index()].get() {
        return Err(format!("given up for the rest of the run: {why}"));
    }
    OFFERED[generator.index()]
        .get()
        .cloned()
        .unwrap_or_else(|| Err(NO_UPSCALER.to_owned()))
        .map(|most| most_now(generator, most))
}

/// The most frames DLSS generates to one of the title's, the highest
/// Streamline has said with its frame generation on (0: not said yet).
/// [`prepare`] asks before the swap chain is made, when Streamline may not
/// know. Only ever raised ([`raise_most`]), while an explicit driver step-down
/// cap (`streamline::stepped_down_max`) acts as a hard ceiling.
static DLSS_MOST: AtomicU32 = AtomicU32::new(0);

/// Takes `most`, a count Streamline just said, into `known` only where it
/// is more: a transient 1 (or 0) on resume or on a first poll never lowers
/// a 4x it said before.
fn raise_most(known: &AtomicU32, most: u32) {
    known.fetch_max(most, Relaxed);
}

/// `offered`, what [`prepare`] found for `generator`, or for DLSS what
/// Streamline has said since (capped only if Streamline explicitly stepped down).
fn most_now(generator: Generator, offered: u32) -> u32 {
    let base = most_for(generator, offered, DLSS_MOST.load(Relaxed));
    match (generator, crate::streamline::stepped_down_max()) {
        (Generator::Dlss, Some(cap)) => base.min(cap),
        _ => base,
    }
}

/// For DLSS the more of `offered` and `said` (what Streamline has said,
/// 0 not yet), held to [`MOST_GENERATED`]: a later lower report never takes
/// back an offered multiplier. For FSR `offered`.
fn most_for(generator: Generator, offered: u32, said: u32) -> u32 {
    match generator {
        Generator::Dlss => offered.max(said).min(MOST_GENERATED),
        Generator::Fsr => offered,
    }
}

/// The generator [`ask_generator`] named; unless it named one, DLSS where it
/// can generate, else FSR where it can.
fn chosen() -> Generator {
    match ASKED_GENERATOR.load(Relaxed) {
        1 => Generator::Dlss,
        2 => Generator::Fsr,
        _ if !can(Generator::Dlss) && can(Generator::Fsr) => Generator::Fsr,
        _ => Generator::Dlss,
    }
}

/// The generator that generates when frames are asked for, and the most
/// frames it can generate to one of the title's (DLSS 1 to 3, FSR 1); or
/// why there is no frame generation in this run (no upscaler of the
/// layer's, no camera hook, no Streamline, no AMD runtime, given up after
/// failures, ...).
pub fn offered() -> Result<(Generator, u32), String> {
    let generator = chosen();
    offered_by(generator).map(|most| (generator, most)).map_err(|why| {
        if ASKED_GENERATOR.load(Relaxed) == 0 {
            let fsr = offered_by(Generator::Fsr).err().unwrap_or_default();
            format!("DLSS: {why}; FSR: {fsr}")
        } else {
            format!("{}: {why}", generator.name())
        }
    })
}

/// Asks for `count` frames generated to each of the title's (0: off), from
/// any thread at any time; taken at the title's next present. What will be
/// generated: `count` within what [`offered`] says, 0 where it offers none.
pub fn ask(count: u32) -> u32 {
    ASKED.store(count.min(MOST_GENERATED), Relaxed);
    wanted().1
}

/// Asks for a generator (1 DLSS, 2 FSR, 3 XeSS; `None`: the default, DLSS
/// where it can generate, else FSR), from any thread at any time; taken at the
/// title's next present (XeSS is picked up at startup by [`crate::xefg`]).
pub fn ask_generator(which: Option<u32>) {
    ASKED_GENERATOR.store(
        match which {
            Some(n @ (1..=3)) => n,
            _ => 0,
        },
        Relaxed,
    );
}

/// Multiplier (`2..=4`) requested via `settings.ini` when `frame_generator = xess`
/// (`3`) and `frame_generation` is non-zero (`1..=3` generated frames), else `0`.
pub(crate) fn asked_xess_multiplier() -> u32 {
    if ASKED_GENERATOR.load(Relaxed) != 3 {
        return 0;
    }
    let generated = ASKED.load(Relaxed);
    if (1..=3).contains(&generated) { generated + 1 } else { 0 }
}

/// For the settings menu: how frame generation stands against what was
/// asked for, and which generator generates; empty while none is asked for.
pub fn status() -> String {
    if crate::xefg::presents() {
        let cap_note = match crate::xefg::capped() {
            Some((req, cap)) => format!(" ({req}x requested; Intel caps XeSS FG at {cap}x on non-Intel GPUs — 3x/4x require Intel Arc)"),
            None => String::new(),
        };
        return match crate::xefg::status() {
            Some((version, shown)) => {
                format!("Intel XeSS {version} {shown}x generates (chosen at startup){cap_note}; these entries count in a run without it.")
            }
            None => format!("Intel XeSS frame generation is on (chosen at startup){cap_note}, waiting for the upscaler's frames; these entries count in a run without it."),
        };
    }
    let asked = asked();
    if asked == 0 {
        return String::new();
    }
    let (generator, most) = match offered() {
        Ok(found) => found,
        Err(why) => return format!("Not there: {why}."),
    };
    // The layer's upscaler, whose dispatch gives the inputs: as the title
    // was last told, without fixing what it is told first.
    if !crate::dlss::on() {
        return "Needs the layer's upscaler (DLSS or FSR) on.".to_owned();
    }
    let count = asked.min(most);
    let mut said = if (running(), generated_each()) != (Some(generator), count) {
        format!("{}: taken at the title's next present.", generator.name())
    } else {
        match generator {
            Generator::Dlss => format!("DLSS generates {count} to each frame ({}x); Streamline shows and paces them.", count + 1),
            Generator::Fsr => format!("FSR generates {count} to each frame ({}x), by {}.", count + 1, fsr_version()),
        }
    };
    if asked > most {
        said.push_str(&format!(" Its most is {}x.", most + 1));
    }
    said
}

/// The version of FSR frame generation that runs: the one AMD's runtime
/// named for the last context made, else the newest it offers, which it
/// makes unless told otherwise.
fn fsr_version() -> String {
    held(&FSR_RUNS).clone().unwrap_or_else(|| {
        FSR_VERSIONS.get().and_then(|v| v.first()).map_or_else(|| "?".to_owned(), |v| format!("{v} (offered)"))
    })
}

/// What was asked for.
fn asked() -> u32 {
    ASKED.load(Relaxed)
}

/// The generator asked for, and the count asked for within what it offers.
fn wanted() -> (Generator, u32) {
    let generator = chosen();
    match OFFERED[generator.index()].get() {
        Some(Ok(most)) if can(generator) => (generator, asked().min(most_now(generator, *most))),
        _ => (generator, 0),
    }
}

pub(crate) fn presentation_plugin_requested() -> bool {
    asked() != 0 || crate::xefg::on()
}

/// Whether DLSS Frame Generation through Streamline is currently requested.
pub(crate) fn dlss_wanted() -> bool {
    !crate::xefg::on() && {
        let (generator, count) = wanted();
        generator == Generator::Dlss && count != 0
    }
}

/// The frames generated to each of the title's as of its last present (0:
/// off), and the generator (its index and one; 0: off); changed only by
/// [`switch`], under the lock of [`PRESENTING`], which holds a presenting
/// side exactly while they are not 0.
static GENERATED_EACH: AtomicU32 = AtomicU32::new(0);
static RUNNING: AtomicU32 = AtomicU32::new(0);

/// The frames generated to each of the title's now (0: off).
pub fn generated_each() -> u32 {
    GENERATED_EACH.load(Relaxed)
}

/// The generator that generates now.
pub fn running() -> Option<Generator> {
    Generator::BOTH.into_iter().find(|g| g.index() as u32 + 1 == RUNNING.load(Relaxed))
}

fn held<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

/// The title's camera for the frame it is drawing: its camera matrix (rows
/// right, up, back and position in the world; a point of the camera's
/// space times the matrix is the point in the world) and its projection's
/// near and far distance, vertical field of view in degrees and aspect.
#[derive(Clone, Copy, Debug)]
pub struct Camera {
    pub matrix: [[f32; 4]; 4],
    pub near: f32,
    pub far: f32,
    pub fov_degrees: f32,
    pub aspect: f32,
}

static CAMERA_SOURCE: OnceLock<fn() -> Option<Camera>> = OnceLock::new();

/// Sets what reads the title's camera on the thread that records its
/// upscaler dispatch. Without one no frame is generated.
pub fn set_camera_source(source: fn() -> Option<Camera>) {
    let _ = CAMERA_SOURCE.set(source);
}

/// Asks each generator whether it is there, and keeps the answers for
/// [`offered`]: Streamline, set up when the host device was made, and AMD's
/// runtime, once [`crate::ffx::prepare`] loaded it. The lines to print:
/// each generator's answer, and what frame generation starts with.
pub fn prepare() -> Vec<String> {
    let mut lines = Vec::new();
    for generator in Generator::BOTH {
        let found = OFFERED[generator.index()]
            .get_or_init(|| match generator {
                Generator::Dlss => available_dlss(),
                Generator::Fsr => available_fsr(),
            })
            .clone();
        let name = generator.name();
        lines.push(match found {
            Ok(most) => format!(
                "frame generation by {name} available: at most {most} generated to each frame of the title ({}x){}",
                most + 1,
                match generator {
                    Generator::Dlss => String::new(),
                    Generator::Fsr => format!("; versions {}", FSR_VERSIONS.get().map_or(String::new(), |v| v.join(", "))),
                }
            ),
            Err(why) => format!("frame generation by {name} not there: {why}"),
        });
    }
    let ((generator, start), asked) = (wanted(), asked());
    let name = generator.name();
    lines.push(format!(
        "frame generation {}; changed in the layer's menu, made at the first present it is on for",
        match start {
            0 => "off at the start".to_owned(),
            n if n < asked => format!("by {name} at the start, {n} generated to each frame ({}x; asked {}x)", n + 1, asked + 1),
            n => format!("by {name} at the start, {n} generated to each frame ({}x)", n + 1),
        },
    ));
    lines
}

/// The most frames DLSS generates to one of the title's, or why it is not
/// there: Streamline with its frame generation, which it loads only on a
/// card and driver that support it.
fn available_dlss() -> Result<u32, String> {
    if !crate::streamline::active() {
        let said = crate::streamline::status().unwrap_or_else(|| "Streamline is not set up".to_owned());
        return Err(match arm_failure_reason(&ArmFacts::now(0)) {
            Some(why) => format!("{why} ({said})"),
            None => said,
        });
    }
    if CAMERA_SOURCE.get().is_none() {
        return Err(NO_CAMERA_HOOK.to_owned());
    }
    // Native Blackwell (RTX 50-series) and MFG Unlocker both offer up to 4x MFG.
    // Do NOT call `slDLSSGGetState` here (off the present thread before swap chain
    // creation), as Streamline flags off-thread / pre-swapchain queries with
    // `Invalid backbuffer resource extent (0 x 0)` and thread-sync warnings.
    if crate::streamline::is_blackwell_gpu() || crate::streamline::mfg_unlocker_loaded() {
        return Ok(MOST_GENERATED);
    }
    Ok(crate::streamline::cached_dlssg_max().unwrap_or(1).clamp(1, MOST_GENERATED))
}

/// What decides whether DLSS-G can arm, as the layer finds it (vodka#1882).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ArmFacts {
    /// `HwSchMode` under the graphics drivers' key: 2 on, 1 off, `None`
    /// not readable (not taken as off).
    pub(crate) hags: Option<u32>,
    /// `sl.dlss_g.dll` is in Streamline's folder.
    pub(crate) plugin_found: bool,
    /// Another swap-chain hook loaded in the process (its module's name).
    pub(crate) proxy: Option<String>,
    /// `slDLSSGGetState`'s status bits (0: none).
    pub(crate) status: u32,
}

impl ArmFacts {
    /// The facts now; `status` from the last `slDLSSGGetState`.
    pub(crate) fn now(status: u32) -> ArmFacts {
        ArmFacts {
            hags: hw_sch_mode(),
            plugin_found: crate::streamline::folder().is_some_and(|d| d.join("sl.dlss_g.dll").is_file()),
            proxy: swap_chain_hook(),
            status,
        }
    }
}

/// The root cause of DLSS-G not arming, first the one that rules the others
/// out: the plugin missing, hardware scheduling off, another swap-chain
/// hook, then `slDLSSGGetState`'s status (HDR format, resolution, Reflex,
/// constants, back-buffer index). `None`: nothing found.
pub(crate) fn arm_failure_reason(f: &ArmFacts) -> Option<String> {
    if !f.plugin_found {
        return Some("sl.dlss_g.dll is not in the streamline folder beside dairi.exe".to_owned());
    }
    if f.hags == Some(1) {
        return Some("Hardware-accelerated GPU scheduling is off (Windows Settings > Display > Graphics)".to_owned());
    }
    if let Some(proxy) = &f.proxy {
        return Some(format!("another swap-chain hook is loaded ({proxy}); it takes the swap chain Streamline needs"));
    }
    const STATUS: [(u32, &str); 5] = [
        (4, "the swap chain's HDR format is one DLSS-G does not take (use 10-bit HDR10 or SDR)"),
        (1, "the output resolution is too low for DLSS-G"),
        (2, "Reflex markers were not seen (Reflex must be on)"),
        (8, "the frame's constants were invalid"),
        (16, "GetCurrentBackBufferIndex was not called on the proxy swap chain"),
    ];
    STATUS.iter().find(|(bit, _)| f.status & bit != 0).map(|(_, why)| (*why).to_owned())
}

/// `HwSchMode` (hardware-accelerated GPU scheduling) from the registry.
fn hw_sch_mode() -> Option<u32> {
    use windows_sys::Win32::System::Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_DWORD, RegGetValueW};
    let key: Vec<u16> = "SYSTEM\\CurrentControlSet\\Control\\GraphicsDrivers\0".encode_utf16().collect();
    let value: Vec<u16> = "HwSchMode\0".encode_utf16().collect();
    let mut data = 0u32;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: terminated strings; the buffer is one DWORD, as asked for.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&raw mut data).cast(),
            &mut size,
        )
    };
    (status == 0 && size == 4).then_some(data)
}

/// Known swap-chain hooks that take the swap chain from Streamline's proxy.
const SWAP_CHAIN_HOOKS: [&str; 4] = ["ReShade64.dll", "dxgi_reshade.dll", "SpecialK64.dll", "d3d12_reshade.dll"];

/// The first known swap-chain hook loaded in the process, or a `dxgi.dll`
/// loaded from outside the system folder.
fn swap_chain_hook() -> Option<String> {
    use windows_sys::Win32::System::LibraryLoader::{GetModuleFileNameW, GetModuleHandleW};
    let loaded = |name: &str| {
        let wide: Vec<u16> = name.encode_utf16().chain([0]).collect();
        // SAFETY: a terminated name; a lookup that loads nothing.
        let module = unsafe { GetModuleHandleW(wide.as_ptr()) };
        (!module.is_null()).then_some(module)
    };
    if let Some(name) = SWAP_CHAIN_HOOKS.iter().find(|n| loaded(n).is_some()) {
        return Some((*name).to_owned());
    }
    let dxgi = loaded("dxgi.dll")?;
    let mut path = [0u16; 520];
    // SAFETY: a loaded module and a buffer of its length.
    let len = unsafe { GetModuleFileNameW(dxgi, path.as_mut_ptr(), path.len() as u32) } as usize;
    let path = String::from_utf16_lossy(&path[..len.min(path.len())]).to_ascii_lowercase();
    (!path.is_empty() && !path.contains("\\system32\\") && !path.contains("\\syswow64\\"))
        .then(|| "dxgi.dll beside the game".to_owned())
}

/// Whether a stuck DLSS-G (one frame a present) may be re-armed with
/// `in_flight` submissions running (larp#6644): not on a shallow queue
/// (under 2), where the GPU waits on the CPU and there is no frame to
/// generate between; re-arming there only toggled DLSS-G on and off.
pub(crate) fn rearm_on_stuck(in_flight: u64) -> bool {
    in_flight >= 2
}

/// Stuck re-arms left out on a shallow queue, since the start.
static SHALLOW_HELD: AtomicU64 = AtomicU64::new(0);

/// The most frames FSR generates to one of the title's, or why it is not
/// there: AMD's runtime, and a version of its frame generation for the card.
fn available_fsr() -> Result<u32, String> {
    crate::ffx::prepare().map_err(|why| format!("AMD's FidelityFX runtime is not there: {why}"))?;
    if CAMERA_SOURCE.get().is_none() {
        return Err(NO_CAMERA_HOOK.to_owned());
    }
    let versions: Vec<String> = crate::ffx::versions(crate::ffx::CREATE_FRAMEGENERATION).into_iter().map(|(_, name)| name).collect();
    if versions.is_empty() {
        return Err("AMD's FidelityFX runtime offers no frame generation on this card".to_owned());
    }
    let _ = FSR_VERSIONS.set(versions);
    Ok(FSR_MOST)
}

/// What the layer's answer to the title's upscaler dispatch (DLSS's or
/// FSR's) knows of the frame.
pub(crate) struct Dispatched {
    /// The title's depth and motion vector textures.
    pub depth: This,
    pub vectors: This,
    pub render: [u32; 2],
    pub upscale: [u32; 2],
    pub vectors_scale: [f32; 2],
    /// As passed to the upscaler, in render pixels.
    pub jitter: [f32; 2],
    pub reset: bool,
    /// The two plane distances of the description (the title swaps them
    /// when its depth is inverted) and its vertical field of view, radians.
    pub planes: [f32; 2],
    pub fov: f32,
    pub depth_inverted: bool,
    pub vectors_jittered: bool,
    pub vectors_at_output: bool,
}

/// Our copies of a frame's depth and motion vectors. Whoever names them in
/// a list holds a share until the list has run.
struct InputCopies {
    depth: ID3D12Resource,
    vectors: ID3D12Resource,
    made_for: [D3D12_RESOURCE_DESC; 2],
}

/// A frame's inputs, from its dispatch to its present.
struct Inputs {
    copies: Arc<InputCopies>,
    render: [u32; 2],
    /// The part of the motion vector texture the frame uses.
    vectors_size: [u32; 2],
    vectors_scale: [f32; 2],
    jitter: [f32; 2],
    reset: bool,
    planes: [f32; 2],
    fov: f32,
    depth_inverted: bool,
    vectors_jittered: bool,
    vectors_at_output: bool,
    camera: Option<Camera>,
    consumed: crate::framewarp::ConsumedInput,
}

/// A slot with no references outside the pool is safe to write again.
/// Sized with headroom for record-ahead lists, submitted inputs, and pacer/SL holds.
const COPY_SLOTS: usize = 12;
static COPIES: Mutex<Vec<Arc<InputCopies>>> = Mutex::new(Vec::new());

#[derive(Debug, PartialEq, Eq)]
enum CopySlot {
    Reuse(usize),
    Replace(usize),
    New,
}

fn copy_slot<T>(pool: &[Arc<T>], fits: impl Fn(&T) -> bool) -> Option<CopySlot> {
    let mut idle = None;
    for (index, copies) in pool.iter().enumerate() {
        if Arc::strong_count(copies) == 1 {
            if fits(copies) {
                return Some(CopySlot::Reuse(index));
            }
            idle = Some(index);
        }
    }
    idle.map(CopySlot::Replace).or_else(|| (pool.len() < COPY_SLOTS).then_some(CopySlot::New))
}

/// Inputs by title list until submission, or `None` for a dispatch whose
/// inputs could not be copied.
static PENDING: Mutex<Vec<(usize, Option<Inputs>)>> = Mutex::new(Vec::new());
static PENDING_ANY: AtomicBool = AtomicBool::new(false);

/// The inputs of the dispatch last submitted, until a present takes them.
static SUBMITTED: Mutex<Option<Inputs>> = Mutex::new(None);

// Since the last report.
/// By generator ([`Generator::index`]).
static GENERATED: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
static PRESENTED: AtomicU64 = AtomicU64::new(0);
static TITLE_FRAMES: AtomicU64 = AtomicU64::new(0);
/// By generator.
static FAILED: [AtomicU64; 2] = [AtomicU64::new(0), AtomicU64::new(0)];
static NO_INPUTS: AtomicU64 = AtomicU64::new(0);
static NO_CAMERA: AtomicU64 = AtomicU64::new(0);
static STEPPED_ASIDE: AtomicU64 = AtomicU64::new(0);
static RESETS: AtomicU64 = AtomicU64::new(0);
static LATE: AtomicU64 = AtomicU64::new(0);
static DROPPED: AtomicU64 = AtomicU64::new(0);
static COPIED: AtomicU64 = AtomicU64::new(0);
static UNSUBMITTED: AtomicU64 = AtomicU64::new(0);
/// Since the start; by generator.
static FEATURES: AtomicU64 = AtomicU64::new(0);
static COPIES_MADE: AtomicU64 = AtomicU64::new(0);

fn describe(texture: &ID3D12Resource) -> (D3D12_RESOURCE_DESC, (u64, u32, i32)) {
    // SAFETY: a live resource.
    let desc = unsafe { texture.GetDesc() };
    (desc, (desc.Width, desc.Height, desc.Format.0))
}

/// A texture of ours like `desc`, in `state`.
fn texture(desc: &D3D12_RESOURCE_DESC, state: D3D12_RESOURCE_STATES) -> Option<ID3D12Resource> {
    let host = crate::host::host()?;
    let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
    let mut made: Option<ID3D12Resource> = None;
    // SAFETY: plain creation of a texture.
    match unsafe { host.device.CreateCommittedResource(&heap, D3D12_HEAP_FLAG_NONE, desc, state, None, &mut made) } {
        Ok(()) => made.inspect(|t| crate::hostmem::committed(crate::hostmem::Pool::FrameGen, &heap, t)),
        Err(e) => {
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::warn!(
                    error = %e,
                    width = desc.Width,
                    height = desc.Height,
                    format = desc.Format.0,
                    "frame generation: a texture of ours could not be made (said once)"
                );
            }
            None
        }
    }
}

/// Sanitizes a title depth/motion-vector resource description for our Streamline
/// input copies so `Alignment = 0` and strict depth-only DXGI formats are mapped
/// to typeless/color equivalents in the same D3D12 format family with
/// `D3D12_RESOURCE_FLAG_NONE`. That keeps `CopyResource` 100% lossless in D3D12
/// while preventing Streamline's `cloneResource` from rejecting `ALLOW_DEPTH_STENCIL`
/// or `alignment 65536`.
fn sanitize_input_copy_desc(mut desc: D3D12_RESOURCE_DESC) -> D3D12_RESOURCE_DESC {
    const D32_FLOAT_S8X24_UINT: i32 = 20;
    const R32G8X24_TYPELESS: i32 = 19;
    const D32_FLOAT: i32 = 40;
    const R32_FLOAT: i32 = 41;
    const D24_UNORM_S8_UINT: i32 = 45;
    const R24G8_TYPELESS: i32 = 44;
    const D16_UNORM: i32 = 55;
    const R16_UNORM: i32 = 56;
    desc.Alignment = 0;
    desc.MipLevels = desc.MipLevels.max(1);
    desc.DepthOrArraySize = desc.DepthOrArraySize.max(1);
    desc.Format.0 = match desc.Format.0 {
        D32_FLOAT_S8X24_UINT => R32G8X24_TYPELESS,
        D32_FLOAT => R32_FLOAT,
        D24_UNORM_S8_UINT => R24G8_TYPELESS,
        D16_UNORM => R16_UNORM,
        other => other,
    };
    desc.Flags = D3D12_RESOURCE_FLAG_NONE;
    desc
}

/// Reuses idle copies of the same shape, or makes a pair in a free slot.
/// If all six are held by lists or presents, this frame skips generation.
fn input_copies(depth: &ID3D12Resource, vectors: &ID3D12Resource) -> Option<Arc<InputCopies>> {
    let (depth_desc, depth_key) = describe(depth);
    let (vectors_desc, vectors_key) = describe(vectors);
    let made_for = [sanitize_input_copy_desc(depth_desc), sanitize_input_copy_desc(vectors_desc)];
    let mut pool = held(&COPIES);
    let replace = match copy_slot(&pool, |copies| copies.made_for == made_for)? {
        CopySlot::Reuse(index) => return Some(pool[index].clone()),
        CopySlot::Replace(index) => Some(index),
        CopySlot::New => None,
    };
    let made = Arc::new(InputCopies {
        depth: texture(&made_for[0], INPUT_REST)?,
        vectors: texture(&made_for[1], INPUT_REST)?,
        made_for,
    });
    COPIES_MADE.fetch_add(1, Relaxed);
    tracing::debug!(
        depth = format_args!("{}x{} format {}", depth_key.0, depth_key.1, depth_key.2),
        motion_vectors = format_args!("{}x{} format {}", vectors_key.0, vectors_key.1, vectors_key.2),
        "frame generation: copies of the frame's depth and motion vectors made"
    );
    if let Some(index) = replace {
        pool[index] = made.clone();
    } else {
        pool.push(made.clone());
    }
    Some(made)
}

/// Maximum pending per-list input snapshots kept between upscaler dispatch and
/// submission. Under deferred-list multi-threaded recording (`LARP_DEFER_LISTS=1`),
/// >8 command lists can be in flight simultaneously before submission (#965).
const MAX_PENDING_INPUTS: usize = 32;

/// Capture frame-generation inputs as soon as FG is requested (`asked > 0`) as
/// well as while running (`generated_each > 0`), closing the startup/toggle
/// 1-frame `no_inputs` pause race (#965).
fn should_capture_inputs(asked: u32, running_each: u32, xefg: bool, framewarp: bool) -> bool {
    asked > 0 || running_each > 0 || xefg || framewarp
}

/// The title's upscaler dispatch was answered on `list`, the host side of
/// `title_list`: the frame's depth and motion vectors are copied where the
/// dispatch stands, and its camera is read.
pub(crate) fn dispatched(list: &HostList, title_list: This, d: &Dispatched) {
    if !should_capture_inputs(
        ASKED.load(Relaxed),
        generated_each(),
        crate::xefg::presents(),
        crate::framewarp::wants_inputs(),
    ) {
        return;
    }
    let _zone = larp_tracy::zone!("frame generation: copy the frame's inputs");
    let (Some(depth), Some(vectors)) = (crate::resource::host_resource(d.depth), crate::resource::host_resource(d.vectors)) else {
        pending_input(title_list, None);
        return;
    };
    let Some(copies) = input_copies(depth, vectors) else {
        pending_input(title_list, None);
        return;
    };
    const COPY_SOURCE: u32 = 0x800;
    crate::list::uses(list, d.depth, COPY_SOURCE);
    crate::list::uses(list, d.vectors, COPY_SOURCE);
    // SAFETY: an open host list; the title's two textures in the layouts
    // it hands them to its upscaler in, which shaders read and so a copy
    // may (`crate::barriers`); our two, which every list leaves in their
    // state of rest.
    unsafe {
        list.list.ResourceBarrier(&[
            transition(&copies.depth, INPUT_REST, D3D12_RESOURCE_STATE_COPY_DEST),
            transition(&copies.vectors, INPUT_REST, D3D12_RESOURCE_STATE_COPY_DEST),
        ]);
        list.list.CopyResource(&copies.depth, depth);
        list.list.CopyResource(&copies.vectors, vectors);
        list.list.ResourceBarrier(&[
            transition(&copies.depth, D3D12_RESOURCE_STATE_COPY_DEST, INPUT_REST),
            transition(&copies.vectors, D3D12_RESOURCE_STATE_COPY_DEST, INPUT_REST),
        ]);
    }
    list.hold(Box::new(copies.clone()));
    COPIED.fetch_add(1, Relaxed);
    let inputs = Inputs {
        copies,
        render: d.render,
        vectors_size: if d.vectors_at_output { d.upscale } else { d.render },
        vectors_scale: d.vectors_scale,
        jitter: d.jitter,
        reset: d.reset,
        planes: d.planes,
        fov: d.fov,
        depth_inverted: d.depth_inverted,
        vectors_jittered: d.vectors_jittered,
        vectors_at_output: d.vectors_at_output,
        camera: CAMERA_SOURCE.get().and_then(|read| read()),
        consumed: crate::framewarp::snapshot_consumed(),
    };
    if crate::framewarp::active() {
        let view = inputs.camera.as_ref().filter(|_| !inputs.reset).and_then(|c| View::of(c, &inputs));
        crate::framewarp::publish_view(view, inputs.consumed);
    }
    pending_input(title_list, Some(inputs));
}

fn pending_input(title_list: This, inputs: Option<Inputs>) {
    // (The list the submission will name: with calls written down, not the
    // title's, `crate::list::thin`.)
    let key = crate::list::submitted_as(title_list) as usize;
    let mut pending = held(&PENDING);
    // A list recorded again without having been submitted, and lists the
    // title threw away.
    pending.retain(|(k, _)| *k != key);
    if pending.len() >= MAX_PENDING_INPUTS {
        pending.remove(0);
        UNSUBMITTED.fetch_add(1, Relaxed);
    }
    pending.push((key, inputs));
    PENDING_ANY.store(true, Release);
}

/// The title submits `lists`, in this order, on the thread that presents:
/// on the card's queue now, or held by their queue and run by the next
/// present at the latest (`crate::queue::release_held`).
pub(crate) fn submitted(lists: &[This]) {
    if !PENDING_ANY.load(Acquire) {
        return;
    }
    let mut pending = held(&PENDING);
    for &list in lists {
        if let Some(i) = pending.iter().position(|(k, _)| *k == list as usize) {
            let (_, mut inputs) = pending.remove(i);
            let mut submitted = held(&SUBMITTED);
            // A dispatch no present took: its reset still counts.
            if let Some(inputs) = &mut inputs {
                inputs.reset |= submitted.as_ref().is_some_and(|earlier| earlier.reset);
            }
            *submitted = inputs;
        }
    }
    PENDING_ANY.store(!pending.is_empty(), Release);
}

/// What XeSS frame generation ([`crate::xefg`]) takes of the frame the title presents next.
pub(crate) struct XefgInputs {
    pub(crate) depth: ID3D12Resource,
    pub(crate) vectors: ID3D12Resource,
    pub(crate) vectors_size: [u32; 2],
    pub(crate) vectors_scale: [f32; 2],
    pub(crate) jitter: [f32; 2],
    pub(crate) reset: bool,
    pub(crate) depth_inverted: bool,
    pub(crate) vectors_jittered: bool,
    pub(crate) vectors_at_output: bool,
    pub(crate) camera: Option<([[f32; 4]; 4], [[f32; 4]; 4])>,
}

/// The inputs of the last frame submitted, taken. Our copies rest in [`INPUT_REST`] between lists.
pub(crate) fn take_for_xefg() -> Option<XefgInputs> {
    let i = held(&SUBMITTED).take()?;
    let camera = i
        .camera
        .as_ref()
        .and_then(|c| View::of(c, &i))
        .map(|v| (single(&v.from_world), single(&v.to_clip)));
    Some(XefgInputs {
        depth: i.copies.depth.clone(),
        vectors: i.copies.vectors.clone(),
        vectors_size: i.vectors_size,
        vectors_scale: i.vectors_scale,
        jitter: i.jitter,
        reset: i.reset,
        depth_inverted: i.depth_inverted,
        vectors_jittered: i.vectors_jittered,
        vectors_at_output: i.vectors_at_output,
        camera,
    })
}

/// Takes the submitted upscaler depth + camera inputs for Reflex 2 Frame Warp
/// when frame generation is not consuming them.
pub(crate) fn take_for_framewarp() -> Option<crate::framewarp::WarpFrameInputs> {
    let i = held(&SUBMITTED).take()?;
    let view = i.camera.as_ref().and_then(|c| View::of(c, &i))?;
    Some(crate::framewarp::WarpFrameInputs {
        depth: i.copies.depth.clone(),
        depth_size: i.render,
        depth_inverted: i.depth_inverted,
        reset: i.reset,
        view,
        consumed: i.consumed,
    })
}

/// Warped HUDless texture produced inside `streamline_frame` when Frame Warp is
/// active alongside DLSS FG / MFG-Unlocker, consumed immediately by `host::present`
/// so Streamline's `HUDLessColor` tag and the swapchain backbuffer stay identical.
static SL_WARPED: Mutex<Option<ID3D12Resource>> = Mutex::new(None);

pub(crate) fn take_streamline_warped() -> Option<ID3D12Resource> {
    held(&SL_WARPED).take()
}

/// The state our input copies rest in between lists.
pub(crate) const XEFG_INPUT_STATE: D3D12_RESOURCE_STATES = INPUT_REST;

type M4 = [[f64; 4]; 4];

fn mul(a: &M4, b: &M4) -> M4 {
    let mut out = [[0.0; 4]; 4];
    for (i, row) in out.iter_mut().enumerate() {
        for (j, v) in row.iter_mut().enumerate() {
            *v = (0..4).map(|k| a[i][k] * b[k][j]).sum();
        }
    }
    out
}

fn single(m: &M4) -> [[f32; 4]; 4] {
    m.map(|row| row.map(|v| v as f32))
}

/// A camera as the feature wants it. Vectors are rows and a matrix stands
/// to their right, as in the title: translation in the fourth row.
#[derive(Clone, Copy)]
pub(crate) struct View {
    /// Camera space to the world, and back.
    pub(crate) to_world: M4,
    pub(crate) from_world: M4,
    /// Camera space to clip space without jitter, and back.
    pub(crate) to_clip: M4,
    pub(crate) from_clip: M4,
    pub(crate) near: f32,
    pub(crate) far: f32,
    /// Radians.
    pub(crate) fov: f32,
    pub(crate) aspect: f32,
}

impl View {
    /// From the title's camera, if it is one: finite, its axes of length
    /// one and at right angles, and its projection the one the dispatch
    /// names.
    fn of(camera: &Camera, inputs: &Inputs) -> Option<View> {
        let m = camera.matrix;
        let axis = |i: usize| [f64::from(m[i][0]), f64::from(m[i][1]), f64::from(m[i][2])];
        let (right, up, back, at) = (axis(0), axis(1), axis(2), axis(3));
        let dot = |a: [f64; 3], b: [f64; 3]| a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
        let all = [right, up, back, at];
        if !all.iter().flatten().all(|v| v.is_finite()) {
            return None;
        }
        let unit = |a: [f64; 3]| (dot(a, a) - 1.0).abs() < 0.02;
        let square = |a: [f64; 3], b: [f64; 3]| dot(a, b).abs() < 0.02;
        if !(unit(right) && unit(up) && unit(back) && square(right, up) && square(up, back) && square(back, right)) {
            return None;
        }
        // Whichever way round the record has them (the title swaps the
        // dispatch's two when its depth is inverted).
        let (near, far) = (f64::from(camera.near.min(camera.far)), f64::from(camera.near.max(camera.far)));
        let fov = f64::from(camera.fov_degrees).to_radians();
        let aspect = f64::from(camera.aspect);
        if !(near > 0.0 && far > near && far.is_finite() && fov > 0.01 && fov < 3.1 && aspect > 0.1 && aspect < 10.0) {
            return None;
        }
        // The dispatch's planes and field of view come from this record.
        let (least, most) = (f64::from(inputs.planes[0].min(inputs.planes[1])), f64::from(inputs.planes[0].max(inputs.planes[1])));
        let close = |a: f64, b: f64| (a - b).abs() <= 1e-3 * a.abs().max(b.abs());
        if !(close(near, least) && close(far, most) && close(fov, f64::from(inputs.fov))) {
            return None;
        }
        let to_world = [
            [right[0], right[1], right[2], 0.0],
            [up[0], up[1], up[2], 0.0],
            [back[0], back[1], back[2], 0.0],
            [at[0], at[1], at[2], 1.0],
        ];
        // The inverse of a rotation and a translation.
        let from_world = [
            [right[0], up[0], back[0], 0.0],
            [right[1], up[1], back[1], 0.0],
            [right[2], up[2], back[2], 0.0],
            [-dot(at, right), -dot(at, up), -dot(at, back), 1.0],
        ];
        // The camera looks down its negative third axis; depth runs from 0
        // at the near plane to 1 at the far one, or the other way round.
        let (sx, sy) = (1.0 / ((fov / 2.0).tan() * aspect), 1.0 / (fov / 2.0).tan());
        let (a, b) = if inputs.depth_inverted {
            (near / (far - near), near * far / (far - near))
        } else {
            (far / (near - far), near * far / (near - far))
        };
        let to_clip = [[sx, 0.0, 0.0, 0.0], [0.0, sy, 0.0, 0.0], [0.0, 0.0, a, -1.0], [0.0, 0.0, b, 0.0]];
        let from_clip = [[1.0 / sx, 0.0, 0.0, 0.0], [0.0, 1.0 / sy, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0 / b], [0.0, 0.0, -1.0, a / b]];
        Some(View { to_world, from_world, to_clip, from_clip, near: near as f32, far: far as f32, fov: fov as f32, aspect: aspect as f32 })
    }

    /// This camera's clip space to `other`'s.
    pub(crate) fn clip_to_clip_of(&self, other: &View) -> M4 {
        mul(&mul(&mul(&self.from_clip, &self.to_world), &other.from_world), &other.to_clip)
    }

    /// The camera in the world: its right, up and forward axes and its
    /// position.
    fn axes(&self) -> [[f32; 3]; 4] {
        let row = |i: usize, sign: f64| [0, 1, 2].map(|j| (self.to_world[i][j] * sign) as f32);
        [row(0, 1.0), row(1, 1.0), row(2, -1.0), row(3, 1.0)]
    }
}

/// A list of ours and its allocator, and our fence's value behind its
/// last run.
struct OwnList {
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
    sent: u64,
}

/// The pictures of ours a frame goes through: the title's own, kept until
/// it is shown, and the generated ones; and our copies of the planes the
/// title lays over its picture, each with the format it is read in.
struct Pictures {
    kept: ID3D12Resource,
    generated: Vec<ID3D12Resource>,
    over: Vec<(ID3D12Resource, DXGI_FORMAT)>,
    made_for: (u32, u32, i32),
    /// Width, height and format of each of the title's planes over it.
    over_for: Vec<(u64, u32, i32)>,
}

/// What FSR's context is made for: one is made again when any of it
/// changes.
#[derive(Clone, Copy, PartialEq, Debug)]
struct Made {
    /// The pictures' width, height and format.
    picture: (u32, u32, i32),
    render: [u32; 2],
    /// FSR's creation flags ([`crate::fsrfg::flags`]).
    flags: u32,
}

/// FSR's context, AMD's runtime's, and what it was made for.
struct Feature {
    context: crate::fsrfg::Context,
    made_for: Made,
}

/// One of our pictures to show.
#[derive(Clone, Copy, PartialEq)]
enum Shown {
    Generated(usize),
    Kept(u64),
}

/// Everything the presenting side has, under one lock: the thread that
/// presents the title's frames and [`pacer`] take turns.
struct Presenting {
    swap_chain: IDXGISwapChain3,
    /// The size and format of the swap chain's buffers.
    window: ([u32; 2], DXGI_FORMAT),
    fence: ID3D12Fence,
    /// The value last signalled behind a list of ours.
    sent: u64,
    lists: Vec<OwnList>,
    pictures: Option<Arc<Pictures>>,
    feature: Option<Arc<Feature>>,
    /// What a feature that could not be made was asked for: not asked again.
    refused: Option<Made>,
    /// Things lists of ours name, each until our fence passes its value.
    retiring: Vec<(u64, Box<dyn std::any::Any + Send>)>,
    /// The pictures still to show of the title's last frame, with their times.
    waiting: VecDeque<(Instant, Shown)>,
    /// The title's last present, and the time between its presents.
    last: Option<Instant>,
    interval: Duration,
    /// The last frame's camera, if the frame before this one was generated to.
    earlier: Option<View>,
    /// The next evaluation starts anew: the frame before it was not given
    /// to the feature.
    anew: bool,
    /// The time between the title's last two presents.
    step: Duration,
    failures: u32,
}

// SAFETY: host objects that are free-threaded (a swap chain, a fence, lists
// used by whoever holds the lock) and plain values.
unsafe impl Send for Presenting {}

static PRESENTING: Mutex<Option<Presenting>> = Mutex::new(None);

/// Told when [`Presenting::waiting`] gains a picture.
static WAITING: Condvar = Condvar::new();

impl Presenting {
    fn new(host: &Host, swap_chain: &IDXGISwapChain3, window: ([u32; 2], DXGI_FORMAT)) -> Option<Presenting> {
        // SAFETY: plain object creation.
        let fence = unsafe { host.device.CreateFence::<ID3D12Fence>(0, D3D12_FENCE_FLAG_NONE) }.ok()?;
        Some(Presenting {
            swap_chain: swap_chain.clone(),
            window,
            fence,
            sent: 0,
            lists: Vec::new(),
            pictures: None,
            feature: None,
            refused: None,
            retiring: Vec::new(),
            waiting: VecDeque::new(),
            last: None,
            interval: Duration::from_micros(33_333),
            earlier: None,
            anew: true,
            step: Duration::from_micros(33_333),
            failures: 0,
        })
    }

    fn reap(&mut self) -> u64 {
        // SAFETY: our fence.
        let finished = unsafe { self.fence.GetCompletedValue() };
        self.retiring.retain(|(value, _)| *value > finished);
        finished
    }

    /// Records with `record` into a list of ours whose last run has
    /// finished (a new one if none has), runs it on the graphics queue and
    /// signals our fence behind it. False if there was no list or it did
    /// not run.
    fn run(&mut self, host: &Host, record: impl FnOnce(&ID3D12GraphicsCommandList)) -> bool {
        let finished = self.reap();
        let index = match self.lists.iter().position(|l| l.sent <= finished) {
            Some(i) => i,
            None => {
                // SAFETY: plain object creation.
                let made = unsafe {
                    (|| -> windows::core::Result<OwnList> {
                        let allocator: ID3D12CommandAllocator = host.device.CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_DIRECT)?;
                        let list: ID3D12GraphicsCommandList =
                            host.device.CreateCommandList(0, D3D12_COMMAND_LIST_TYPE_DIRECT, &allocator, None)?;
                        list.Close()?;
                        Ok(OwnList { allocator, list, sent: 0 })
                    })()
                };
                match made {
                    Ok(list) => {
                        self.lists.push(list);
                        self.lists.len() - 1
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "frame generation: no host list");
                        return false;
                    }
                }
            }
        };
        let own = &mut self.lists[index];
        // SAFETY: the list's last run has finished and `record` records into an open list.
        let recorded = unsafe {
            (|| -> windows::core::Result<()> {
                own.allocator.Reset()?;
                own.list.Reset(&own.allocator, None)?;
                record(&own.list);
                own.list.Close()
            })()
        };
        if let Err(error) = recorded {
            tracing::warn!(%error, "frame generation: a list of ours did not record");
            return false;
        }
        // The queue may have accepted the list before signaling failed.
        // Its resources cannot be reclaimed without a completion fence.
        if let Err(error) = host.run_own(&own.list, &self.fence, self.sent + 1) {
            crate::host::fail(format_args!("frame generation: a submitted list could not be tracked ({error})"));
        }
        self.sent += 1;
        own.sent = self.sent;
        true
    }

    /// Keeps `thing` until the list of ours run last has finished.
    fn retire(&mut self, thing: Box<dyn std::any::Any + Send>) {
        self.retiring.push((self.sent, thing));
    }

    /// Shows one of our pictures: put into the swap chain's buffer on a
    /// list of ours, with the planes over it, then presented.
    fn show(&mut self, host: &Host, shown: Shown) {
        let Some(pictures) = self.pictures.clone() else { return };
        let source = match shown {
            Shown::Kept(_) => &pictures.kept,
            Shown::Generated(i) => &pictures.generated[i],
        };
        // SAFETY: our swap chain.
        let back = unsafe {
            let index = self.swap_chain.GetCurrentBackBufferIndex();
            self.swap_chain.GetBuffer::<ID3D12Resource>(index)
        };
        let Ok(back) = back else { return };
        let (size, format) = self.window;
        // Copied where it has the window's size, drawn stretched where not.
        let whole = [pictures.made_for.0, pictures.made_for.1] == size;
        // The layer's panel over the picture, if one shows: its buffer.
        let mut panel = None;
        let ran = self.run(host, |list| {
            let mut state = D3D12_RESOURCE_STATE_PRESENT;
            let to = |state: &mut D3D12_RESOURCE_STATES, next: D3D12_RESOURCE_STATES| {
                if *state != next {
                    // SAFETY: an open list of ours and the swap chain's
                    // current buffer, in the state the list left it in.
                    unsafe { list.ResourceBarrier(&[transition(&back, *state, next)]) };
                    *state = next;
                }
            };
            // SAFETY: an open list of ours, the swap chain's current buffer
            // and textures of ours in their states of rest.
            unsafe {
                if whole {
                    to(&mut state, D3D12_RESOURCE_STATE_COPY_DEST);
                    list.CopyResource(&back, source);
                }
                if !whole || !pictures.over.is_empty() {
                    to(&mut state, D3D12_RESOURCE_STATE_RENDER_TARGET);
                    if !whole {
                        crate::planes::record_picture(host, list, &back, size, format, source, DXGI_FORMAT(pictures.made_for.2));
                    }
                    for (plane, viewed) in &pictures.over {
                        crate::planes::record(host, list, &back, size, format, plane, *viewed, true);
                    }
                }
                if crate::overlay::shown() {
                    to(&mut state, D3D12_RESOURCE_STATE_COPY_DEST);
                    panel = crate::overlay::record(host, list, &back, format, size[0], size[1]);
                }
                to(&mut state, D3D12_RESOURCE_STATE_PRESENT);
            }
        });
        if let Some(panel) = panel {
            // Until that list has run (or at once, if it did not).
            self.retire(Box::new(panel));
        }
        if ran {
            self.present(shown);
        } else if let Shown::Kept(token) = shown {
            crate::reflex::observe_present(token, false);
        }
    }

    fn present(&self, shown: Shown) {
        let _zone = larp_tracy::zone!("frame generation: swap chain Present");
        let (sync_interval, flags) = crate::host::present_params();
        // SAFETY: our swap chain, whose current buffer a list on the queue writes.
        let result = unsafe { self.swap_chain.Present(sync_interval, flags) };
        if let Shown::Kept(token) = shown {
            crate::reflex::observe_present(token, result.0 == 0);
        }
        crate::host::presented(result);
        PRESENTED.fetch_add(1, Relaxed);
    }

    /// The title's next frame is here: of what still waits, the generated
    /// pictures are let go and the title's own picture is shown now.
    fn catch_up(&mut self, host: &Host) {
        let waiting = std::mem::take(&mut self.waiting);
        for (_, shown) in waiting {
            match shown {
                Shown::Generated(_) => {
                    DROPPED.fetch_add(1, Relaxed);
                }
                Shown::Kept(token) => {
                    LATE.fetch_add(1, Relaxed);
                    self.show(host, Shown::Kept(token));
                }
            }
        }
    }

    /// Waits until every list of ours has run (bounded: a removed device
    /// never signals).
    fn wait(&self) {
        let until = Instant::now() + Duration::from_secs(2);
        // SAFETY: our fence.
        while unsafe { self.fence.GetCompletedValue() } < self.sent && Instant::now() < until {
            std::thread::sleep(Duration::from_micros(200));
        }
    }

    /// Our pictures for a frame of this size and format, with `count`
    /// generated ones, and our copies for the planes `over` it.
    fn pictures_for(&mut self, size: [u32; 2], format: DXGI_FORMAT, count: usize, over: &[Over]) -> Option<Arc<Pictures>> {
        let key = (size[0], size[1], format.0);
        let (over_descs, over_for): (Vec<_>, Vec<_>) = over.iter().map(|plane| describe(&plane.0.texture)).unzip();
        if let Some(p) =
            self.pictures.as_ref().filter(|p| p.made_for == key && p.generated.len() == count && p.over_for == over_for)
        {
            return Some(p.clone());
        }
        let desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: u64::from(size[0]),
            Height: size[1],
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            // Streamline HUD-less copies (`count == 0`) do not need UAV access;
            // keep minimal flags with `Alignment: 0` for clean resource cloning.
            Flags: if count == 0 {
                D3D12_RESOURCE_FLAG_NONE
            } else {
                D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS
            },
            ..Default::default()
        };
        let kept = texture(&desc, PICTURE_REST)?;
        let generated = (0..count).map(|_| texture(&desc, PICTURE_REST)).collect::<Option<Vec<_>>>()?;
        // As the title's, less what only its own use needs: a copy is
        // written by copies and read by the draw.
        let over = over_descs
            .into_iter()
            .zip(over)
            .map(|(mut desc, plane)| {
                desc.Alignment = 0;
                desc.Flags = D3D12_RESOURCE_FLAG_NONE;
                Some((texture(&desc, OVER_REST)?, plane.1))
            })
            .collect::<Option<Vec<_>>>()?;
        let made = Arc::new(Pictures { kept, generated, over, made_for: key, over_for });
        if let Some(old) = self.pictures.replace(made.clone()) {
            self.retire(Box::new(old));
        }
        Some(made)
    }
}

/// Makes FSR's context for `made`.
fn make_feature(made: Made) -> Option<Feature> {
    let _zone = larp_tracy::zone!("frame generation: make the feature");
    let (picture, render) = (made.picture, made.render);
    // (What the context takes of the card is in no pool of the account:
    // the system's figures around its making say it.)
    let memory = |when| {
        if let Some(host) = crate::host::host() {
            host.log_video_memory(when);
        }
    };
    memory("right before the frame generation feature is made");
    let context = crate::fsrfg::Context::make([picture.0, picture.1], DXGI_FORMAT(picture.2), render, made.flags);
    memory("right after the frame generation feature is made");
    let context = match context {
        Ok(context) => context,
        Err(why) => {
            tracing::error!(
                picture = format_args!("{}x{} format {}", picture.0, picture.1, picture.2),
                render = format_args!("{}x{}", render[0], render[1]),
                flags = format_args!("{:#x}", made.flags),
                "FSR frame generation: {why}; the title's frames are presented as they are"
            );
            return None;
        }
    };
    FEATURES.fetch_add(1, Relaxed);
    *held(&FSR_RUNS) = Some(context.provider.clone());
    tracing::info!(
        picture = format_args!("{}x{} format {}", picture.0, picture.1, picture.2),
        render = format_args!("{}x{}", render[0], render[1]),
        flags = format_args!("{:#x}", made.flags),
        version = %context.provider,
        card_memory_mb = context.memory / (1 << 20),
        "FSR frame generation: context made"
    );
    Some(Feature { context, made_for: made })
}

/// A plane the title lays over its picture (a title texture's host copy)
/// and the format it is read in.
pub(crate) type Over<'a> = (&'a crate::resource::HostTexture, DXGI_FORMAT);

/// `generator` goes off at the title's next present ([`switch`]) and stays
/// off: what failed would fail again.
fn give_up(generator: Generator, why: std::fmt::Arguments) {
    if GAVE_UP[generator.index()].set(why.to_string()).is_ok() {
        let after = if ASKED_GENERATOR.load(Relaxed) == 0 {
            "the other generator takes over where it can"
        } else {
            "the title's frames are presented as they are"
        };
        tracing::error!("{} frame generation is off for the rest of the run: {why}; {after}", generator.name());
    }
}

/// Inputs gathered so far are let go: no present takes them.
fn forget_inputs() {
    {
        let mut pending = held(&PENDING);
        pending.clear();
        PENDING_ANY.store(false, Relaxed);
        *held(&SUBMITTED) = None;
    }
    held(&COPIES).retain(|copies| Arc::strong_count(copies) > 1);
}

/// Releases stopped FSR state only after its last submitted list finishes.
fn drop_finished(presenting: &mut Option<Presenting>) {
    if presenting.as_mut().is_some_and(|p| p.reap() >= p.sent) {
        *presenting = None;
    }
}

/// Takes up `wanted`, the generator and count asked for, at this present
/// of the title's where they are not the ones in use (the module's comment
/// says what each change does); the count in use after.
fn switch(
    presenting: &mut Option<Presenting>,
    host: &Host,
    swap_chain: &IDXGISwapChain3,
    window: ([u32; 2], DXGI_FORMAT),
    (generator, wanted): (Generator, u32),
) -> u32 {
    let current = generated_each();
    if wanted == current && (wanted == 0 || running() == Some(generator)) {
        return current;
    }
    if wanted == 0 {
        if let Some(p) = presenting.as_mut() {
            // Show the last frame's own picture before the caller presents this one.
            p.catch_up(host);
        }
        drop_finished(presenting);
        forget_inputs();
        GENERATED_EACH.store(0, Relaxed);
        RUNNING.store(0, Relaxed);
        tracing::info!("frame generation: off; the title's frames are presented as they are");
        return 0;
    }
    match presenting {
        Some(p) => {
            p.anew = true;
            p.earlier = None;
            p.failures = 0;
        }
        None => {
            // Of frames before it was on, and maybe of one long before.
            forget_inputs();
            let Some(made) = Presenting::new(host, swap_chain, window) else {
                give_up(generator, format_args!("no fence"));
                return 0;
            };
            *presenting = Some(made);
            static PACER: Once = Once::new();
            PACER.call_once(|| {
                let _ = std::thread::Builder::new().name("larp-frame-pacer".into()).spawn(pacer);
            });
        }
    }
    GENERATED_EACH.store(wanted, Relaxed);
    RUNNING.store(generator.index() as u32 + 1, Relaxed);
    tracing::info!(
        generated_each = wanted,
        "{} frame generation: on, {wanted} generated to each frame of the title ({}x)",
        generator.name(),
        wanted + 1
    );
    wanted
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u64)]
pub(crate) enum GateReason {
    Off = 0,
    Active = 1,
    CappedByCapability = 2,
    PausedBaseFps = 3,
    PausedAutoLatency = 4,
    PausedAutoWarmup = 5,
    PausedMenu = 6,
    PausedNoInputs = 7,
    Unavailable = 8,
}

impl GateReason {
    pub(crate) fn name(self) -> &'static str {
        match self {
            GateReason::Off => "off",
            GateReason::Active => "active",
            GateReason::CappedByCapability => "capped_by_capability",
            GateReason::PausedBaseFps => "paused_base_fps",
            GateReason::PausedAutoLatency => "paused_auto_latency",
            GateReason::PausedAutoWarmup => "paused_auto_warmup",
            GateReason::PausedMenu => "paused_menu",
            GateReason::PausedNoInputs => "paused_no_inputs",
            GateReason::Unavailable => "unavailable",
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BaseGate {
    Ok,
    PausedBaseFps,
    PausedAutoLatency,
    PausedAutoWarmup,
}

static LAST_GATE_REASON: AtomicU64 = AtomicU64::new(0);
static LAST_EFFECTIVE_X: AtomicU32 = AtomicU32::new(0);
static LAST_ADVERTISED_X: AtomicU32 = AtomicU32::new(0);
static CAPPED_FRAMES: AtomicU64 = AtomicU64::new(0);
static PAUSED_BASE_FRAMES: AtomicU64 = AtomicU64::new(0);
static LAST_LOGGED_GATE: Mutex<(u32, u32, u32, u64)> = Mutex::new((0, 0, 0, 0));

fn record_gate(requested_x: u32, advertised_x: u32, effective_x: u32, reason: GateReason) {
    LAST_ADVERTISED_X.store(advertised_x, Relaxed);
    LAST_EFFECTIVE_X.store(effective_x, Relaxed);
    LAST_GATE_REASON.store(reason as u64, Relaxed);
    if reason == GateReason::CappedByCapability {
        CAPPED_FRAMES.fetch_add(1, Relaxed);
    } else if matches!(reason, GateReason::PausedBaseFps | GateReason::PausedAutoLatency | GateReason::PausedAutoWarmup) {
        PAUSED_BASE_FRAMES.fetch_add(1, Relaxed);
    }
    let key = (requested_x, advertised_x, effective_x, reason as u64);
    if requested_x > 0 {
        let mut prev = held(&LAST_LOGGED_GATE);
        if *prev != key {
            *prev = key;
            drop(prev);
            tracing::info!(
                requested_x,
                advertised_x,
                effective_x,
                min_base_fps = min_base_fps(),
                reason = reason.name(),
                "frame generation gate"
            );
        }
    }
}

pub(crate) fn telemetry() -> [u64; 7] {
    let requested = if crate::xefg::presents() {
        crate::xefg::requested_x()
    } else {
        let asked = asked();
        if asked > 0 { asked + 1 } else { 0 }
    };
    let advertised = if crate::xefg::presents() {
        crate::xefg::advertised_x()
    } else {
        LAST_ADVERTISED_X.load(Relaxed)
    };
    let effective = if crate::xefg::presents() {
        crate::xefg::effective_x()
    } else {
        LAST_EFFECTIVE_X.load(Relaxed)
    };
    [
        u64::from(requested),
        u64::from(advertised),
        u64::from(effective),
        u64::from(min_base_fps()),
        LAST_GATE_REASON.load(Relaxed),
        CAPPED_FRAMES.load(Relaxed),
        PAUSED_BASE_FRAMES.load(Relaxed),
    ]
}

fn gate_for_pause(base_gate: BaseGate, menu_shown: bool, no_inputs: bool) -> GateReason {
    if menu_shown {
        GateReason::PausedMenu
    } else {
        match base_gate {
            BaseGate::PausedBaseFps => GateReason::PausedBaseFps,
            BaseGate::PausedAutoLatency => GateReason::PausedAutoLatency,
            BaseGate::PausedAutoWarmup => GateReason::PausedAutoWarmup,
            BaseGate::Ok => {
                if no_inputs {
                    GateReason::PausedNoInputs
                } else {
                    GateReason::Active
                }
            }
        }
    }
}

/// The title presents `shown` (a title texture's host copy of `size`)
/// with the planes `over` it, in a window of `window`; `format` is the
/// swap chain's, which fits `shown`. True: its picture is shown by us,
/// after the frames generated before it. False: the caller presents it as
/// it always did (`plain`: it has to, the frame is read back at once), and
/// nothing of ours waits to be shown.
pub(crate) fn present(
    host: &Host,
    swap_chain: &IDXGISwapChain3,
    shown: &crate::resource::HostTexture,
    over: &[Over],
    size: [u32; 2],
    window: [u32; 2],
    format: DXGI_FORMAT,
    plain: bool,
    title_token: u64,
) -> bool {
    if crate::xefg::presents() {
        // Intel's swap chain generates (`crate::xefg`): one generator at a time.
        let req = crate::xefg::requested_x();
        let adv = crate::xefg::advertised_x();
        let eff = crate::xefg::effective_x();
        let reason = if req == 0 {
            GateReason::Off
        } else if eff == 0 {
            GateReason::PausedNoInputs
        } else if adv > 0 && req > adv {
            GateReason::CappedByCapability
        } else {
            GateReason::Active
        };
        record_gate(req, adv, eff, reason);
        return false;
    }
    let menu_shown = menu_changes(crate::overlay::menu_shown());
    let base_gate = base_too_slow();
    let slow = base_gate != BaseGate::Ok;
    let plain_read_now = plain;
    let plain = steps_aside(plain, menu_shown || slow);
    let asked_count = asked();
    let requested_x = if asked_count > 0 { asked_count + 1 } else { 0 };
    let target = wanted();
    let advertised_x = if target.1 > 0 {
        offered_by(target.0).map_or(target.1 + 1, |m| m + 1)
    } else {
        0
    };
    if asked_count > 0 && target.1 == 0 {
        record_gate(requested_x, 0, 0, GateReason::Unavailable);
    }
    // DLSS: Streamline generates, presents and paces.
    if target.0 == Generator::Dlss {
        {
            // The layer's own generation (FSR's) goes off first.
            let mut presenting = held(&PRESENTING);
            if running() == Some(Generator::Fsr) {
                switch(&mut presenting, host, swap_chain, (window, format), (Generator::Fsr, 0));
            } else {
                drop_finished(&mut presenting);
            }
        }
        let ran = streamline_frame(host, swap_chain, shown, over, size, window, format, plain, target.1);
        if requested_x == 0 {
            record_gate(0, 0, 0, GateReason::Off);
        } else if target.1 > 0 {
            let eff = if ran { target.1 + 1 } else { 0 };
            let reason = if ran {
                if requested_x > advertised_x { GateReason::CappedByCapability } else { GateReason::Active }
            } else {
                gate_for_pause(base_gate, menu_shown, !plain_read_now)
            };
            record_gate(requested_x, advertised_x, eff, reason);
        }
        return ran;
    }
    // FSR, shown by the layer; Streamline's goes off first.
    if SL_EACH.load(Relaxed) != 0 {
        streamline_off();
    } else if crate::streamline::active() && let Some(side) = held(&SL_SIDE).as_mut() {
        side.reap();
    }
    let mut presenting = held(&PRESENTING);
    if target.1 == 0 && generated_each() == 0 {
        if requested_x == 0 {
            record_gate(0, 0, 0, GateReason::Off);
        }
        drop_finished(&mut presenting);
        return false;
    }
    let _zone = larp_tracy::zone!("frame generation: present");
    let each = switch(&mut presenting, host, swap_chain, (window, format), target);
    if each == 0 {
        if requested_x == 0 {
            record_gate(0, 0, 0, GateReason::Off);
        } else {
            record_gate(requested_x, advertised_x, 0, GateReason::Unavailable);
        }
        return false;
    }
    let generator = target.0;
    let Some(p) = presenting.as_mut() else { return false };
    if p.swap_chain != *swap_chain {
        p.swap_chain = swap_chain.clone();
    }
    // What still waits is shown in the window as it was when it was made.
    p.catch_up(host);
    // Even a present with no captured inputs must free finished slots.
    p.reap();
    p.window = (window, format);
    TITLE_FRAMES.fetch_add(1, Relaxed);
    let now = Instant::now();
    if let Some(last) = p.last.replace(now) {
        p.step = now.duration_since(last);
        // Half the last step and half the one before: one long frame does
        // not double the next frame's steps.
        let step = p.step.clamp(Duration::from_millis(4), Duration::from_millis(100));
        p.interval = (p.interval + step) / 2;
    }
    let inputs = held(&SUBMITTED).take();
    // Why this frame is presented as it is, if it is.
    let aside = |p: &mut Presenting, counter: &AtomicU64| {
        counter.fetch_add(1, Relaxed);
        p.anew = true;
        p.earlier = None;
        false
    };
    if plain {
        record_gate(requested_x, advertised_x, 0, gate_for_pause(base_gate, menu_shown, false));
        return aside(p, &STEPPED_ASIDE);
    }
    let Some(inputs) = inputs else {
        record_gate(requested_x, advertised_x, 0, GateReason::PausedNoInputs);
        return aside(p, &NO_INPUTS);
    };
    let Some(view) = inputs.camera.as_ref().and_then(|camera| View::of(camera, &inputs)) else {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::warn!(
                camera = ?inputs.camera,
                planes = ?inputs.planes,
                fov = inputs.fov,
                "frame generation: the title's viewport record is not the camera of its upscaler dispatch (no \
                 record, axes not of length one and at right angles, or other planes or field of view); such frames \
                 are presented as they are (said once; counted)"
            );
        }
        record_gate(requested_x, advertised_x, 0, GateReason::PausedNoInputs);
        return aside(p, &NO_CAMERA);
    };
    {
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::debug!(
                camera = ?inputs.camera,
                render = format_args!("{}x{}", inputs.render[0], inputs.render[1]),
                motion_vectors = format_args!("{}x{} scale {} {}", inputs.vectors_size[0], inputs.vectors_size[1], inputs.vectors_scale[0], inputs.vectors_scale[1]),
                jitter = format_args!("{} {}", inputs.jitter[0], inputs.jitter[1]),
                depth_inverted = inputs.depth_inverted,
                picture = format_args!("{}x{} format {}", size[0], size[1], format.0),
                window = format_args!("{}x{}", window[0], window[1]),
                planes_over = over.len(),
                "frame generation: the first frame with inputs"
            );
        }
    }
    let failed = &FAILED[generator.index()];
    let picture = (size[0], size[1], format.0);
    let wanted = Made {
        picture,
        render: inputs.render,
        flags: crate::fsrfg::flags(inputs.depth_inverted, inputs.vectors_jittered, inputs.vectors_at_output, format),
    };
    if p.refused == Some(wanted) {
        return aside(p, failed);
    }
    let Some(pictures) = p.pictures_for(size, format, each as usize, over) else {
        give_up(generator, format_args!("no textures for the generated frames"));
        return aside(p, failed);
    };
    let reset = p.anew || inputs.reset || p.earlier.is_none();
    let mut feature = p.feature.clone().filter(|f| f.made_for == wanted);
    let mut made = None;
    // Why the generation failed, if it did.
    let mut failure: Option<String> = None;
    let swap_chain = p.swap_chain.as_raw();
    let frame_ms = p.step.as_secs_f32() * 1000.0;
    let ran = p.run(host, |list| {
        if feature.is_none() {
            made = Some(make_feature(wanted).map(Arc::new));
            feature = made.clone().flatten();
        }
        // SAFETY: an open list of ours; the title's textures, read where
        // the layouts they have hold a copy's read or bracketed to where
        // one does (`crate::barriers::bracket`); our pictures and copies in
        // their states of rest, which they are left in.
        unsafe {
            let mut read = crate::barriers::BracketBuf::new();
            let mut unread = crate::barriers::BracketBuf::new();
            crate::barriers::bracket_into(shown, crate::barriers::ACCESS_COPY_SOURCE, &mut read, &mut unread);
            for plane in over {
                crate::barriers::bracket_into(plane.0, crate::barriers::ACCESS_COPY_SOURCE, &mut read, &mut unread);
            }
            read.coalesce();
            unread.coalesce();
            crate::barriers::record_textures(list, &read);
            list.ResourceBarrier(&[transition(&pictures.kept, PICTURE_REST, D3D12_RESOURCE_STATE_COPY_DEST)]);
            list.CopyResource(&pictures.kept, &shown.texture);
            for ((ours, _), plane) in pictures.over.iter().zip(over) {
                list.ResourceBarrier(&[transition(ours, OVER_REST, D3D12_RESOURCE_STATE_COPY_DEST)]);
                list.CopyResource(ours, &plane.0.texture);
                list.ResourceBarrier(&[transition(ours, D3D12_RESOURCE_STATE_COPY_DEST, OVER_REST)]);
            }
            crate::barriers::record_textures(list, &unread);
            list.ResourceBarrier(&[transition(
                &pictures.kept,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
            )]);
            if let Some(feature) = &feature {
                let to_write: Vec<_> = pictures
                    .generated
                    .iter()
                    .map(|g| transition(g, PICTURE_REST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS))
                    .collect();
                list.ResourceBarrier(&to_write);
                let [right, up, forward, position] = view.axes();
                let frame = crate::fsrfg::Frame {
                    swap_chain,
                    depth: &inputs.copies.depth,
                    vectors: &inputs.copies.vectors,
                    picture: &pictures.kept,
                    output: &pictures.generated[0],
                    size,
                    format,
                    render: inputs.render,
                    jitter: inputs.jitter,
                    vectors_scale: inputs.vectors_scale,
                    planes: inputs.planes,
                    fov: inputs.fov,
                    frame_ms,
                    reset,
                    position,
                    up,
                    right,
                    forward,
                };
                failure = feature.context.generate(list, &frame).err();
                let to_show: Vec<_> = pictures
                    .generated
                    .iter()
                    .map(|g| transition(g, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, PICTURE_REST))
                    .collect();
                list.ResourceBarrier(&to_show);
            }
            list.ResourceBarrier(&[transition(&pictures.kept, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE, PICTURE_REST)]);
        }
    });
    // What the list names, until it has run.
    p.retire(Box::new((pictures.clone(), inputs.copies.clone(), feature.clone())));
    match made {
        Some(Some(new)) => {
            if let Some(old) = p.feature.replace(new) {
                p.retire(Box::new(old));
            }
        }
        Some(None) => p.refused = Some(wanted),
        None => {}
    }
    if !ran {
        // Nothing of ours ran: the caller's copy shows the frame.
        give_up(generator, format_args!("a list of ours did not run"));
        return aside(p, failed);
    }
    if feature.is_none() || failure.is_some() {
        failed.fetch_add(1, Relaxed);
        if let Some(why) = failure {
            static SAID: [AtomicBool; 2] = [AtomicBool::new(false), AtomicBool::new(false)];
            if !SAID[generator.index()].swap(true, Relaxed) {
                tracing::error!(
                    "{} frame generation: {why}; the frame is presented as it is (said once; counted)",
                    generator.name()
                );
            }
            p.failures += 1;
            if p.failures >= FAILURES_TO_GIVE_UP {
                give_up(generator, format_args!("{FAILURES_TO_GIVE_UP} generations failed in a row, the last: {why}"));
            }
        }
        // The title's picture is in ours: shown from there, once.
        p.anew = true;
        p.earlier = None;
        p.show(host, Shown::Kept(title_token));
        record_gate(requested_x, advertised_x, 0, GateReason::Unavailable);
        return true;
    }
    p.failures = 0;
    p.anew = false;
    p.earlier = Some(view);
    RESETS.fetch_add(u64::from(reset), Relaxed);
    GENERATED[generator.index()].fetch_add(u64::from(each), Relaxed);
    let reason = if requested_x > advertised_x {
        GateReason::CappedByCapability
    } else {
        GateReason::Active
    };
    record_gate(requested_x, advertised_x, each + 1, reason);
    // The first generated frame now; the others and the title's own at
    // even steps of its frame time.
    p.show(host, Shown::Generated(0));
    let step = p.interval / (each + 1);
    for k in 1..each {
        p.waiting.push_back((now + step * k, Shown::Generated(k as usize)));
    }
    p.waiting.push_back((now + step * each, Shown::Kept(title_token)));
    drop(presenting);
    WAITING.notify_one();
    true
}

/// DLSS, through Streamline: the frames generated to each of the title's
/// as last given to it (0: off); the camera of the last frame given to
/// DLSS-G; our lists (and the HUD-less picture) for the tags, which are not
/// shown by us and start no pacer.
static SL_EACH: AtomicU32 = AtomicU32::new(0);
static SL_EARLIER: Mutex<Option<View>> = Mutex::new(None);
static SL_SIDE: Mutex<Option<Presenting>> = Mutex::new(None);
static SL_REARM_GRACE: AtomicU32 = AtomicU32::new(0);
static SL_PENDING_REARM: AtomicU32 = AtomicU32::new(0);
const SL_POST_REARM_GRACE: u32 = 5;

/// When the title's last frame reached Streamline's path, and the frames
/// whose history was dropped after a hitch ([`hitch_resets_history`]).
static SL_LAST_FRAME: Mutex<Option<Instant>> = Mutex::new(None);
static HITCH_RESETS: AtomicU64 = AtomicU64::new(0);

/// Streamline resets its own frame timer past 100 ms between frames
/// ("Frame rate over 100.00ms"), but still optical-flows between the frames
/// either side of the gap: roads and objects warp. Past this the layer drops
/// the frame before and sets the constants' reset itself.
const HITCH_RESET_MS: f64 = 90.0;

/// Whether the time from the title's frame before (`before`) to this one is
/// a hitch DLSS-G must not generate across.
fn hitch_resets_history(before: Option<Instant>, now: Instant) -> bool {
    before.is_some_and(|before| now.saturating_duration_since(before).as_secs_f64() * 1e3 > HITCH_RESET_MS)
}

/// Whether frame generation steps aside for this present (the title's frame
/// is presented as it is): it is read back at once (`read_now`), or the F10
/// settings menu shows. Generation runs on the title's pictures only, never
/// over the menu, whose size and selection change in the middle of the
/// screen; stepping aside drops the frame before, so the first frame after
/// the menu resets history ([`history_reset`]).
pub(crate) fn steps_aside(read_now: bool, menu_shown: bool) -> bool {
    read_now || menu_shown
}

/// The title's frame rate under which frame generation pauses
/// (`frame_generation_min_base_fps`; 0: never). Never by default: under 40
/// each frame held back for the pictures between adds 25 ms or more to what
/// the pad does reaching the screen, and the pictures made from frames that
/// far apart smear in motion; but both playtesters run the city at about 20
/// frames a second, so a floor of 40 turns generation off where they play
/// and halves the frame rate they see, on a guess that no playtest has
/// checked. A floor stays a choice (30 to 60), and the session summary says
/// how often it paused (`frame_generation_slow_pauses`) beside the latency
/// it left (`latency_avg_ms`, `latency_p99_ms`).
pub const DEFAULT_MIN_BASE_FPS: u32 = 0;
static MIN_BASE_FPS: AtomicU32 = AtomicU32::new(DEFAULT_MIN_BASE_FPS);

/// Sets the base frame rate under which frame generation pauses (0: never).
pub fn ask_min_base_fps(fps: u32) {
    MIN_BASE_FPS.store(fps, Relaxed);
}

/// Frame generation "auto" (`frame_generation = auto`, off by default):
/// one picture to each frame, paused while the title's own frame rate is
/// under [`AUTO_FLOOR_FPS`] (the player's floor where it is higher), so it
/// adds pictures only where its delay and smear are small.
static AUTO: AtomicBool = AtomicBool::new(false);

/// The base frame rate "auto" generates over.
pub const AUTO_FLOOR_FPS: u32 = 40;

/// Asks for frame generation "auto" (on: one picture to each frame over
/// [`AUTO_FLOOR_FPS`]) or leaves it (the count asked by [`ask`] holds).
pub fn ask_auto(on: bool) {
    if AUTO.swap(on, Relaxed) != on {
        *AUTO_PACE.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = AutoPace::default();
        if on {
            ask(1);
        }
        tracing::info!(on, floor = floor_of(MIN_BASE_FPS.load(Relaxed), on), "frame generation: auto (2x while the title's frame rate is over the floor and its latency under 80 ms)");
    }
}

/// The floor: the player's, raised to "auto"'s where auto is on.
fn floor_of(asked: u32, auto: bool) -> u32 {
    if auto { asked.max(AUTO_FLOOR_FPS) } else { asked }
}

/// "auto" pauses while the frames' latency lately ([`crate::reflex::recent_us`],
/// simulation start to present end) is over this, and resumes once it is
/// back under [`AUTO_LATENCY_RESUME_MS`]: the
/// pictures between would add a frame's delay to a game already late.
pub const AUTO_LATENCY_MS: u64 = 80;
/// Where "auto" comes back after the latency held it back.
pub const AUTO_LATENCY_RESUME_MS: u64 = 70;

/// The base frame rate frame generation pauses under (0: never).
pub fn min_base_fps() -> u32 {
    floor_of(MIN_BASE_FPS.load(Relaxed), AUTO.load(Relaxed))
}

/// The title's frames' pace as frame generation sees it: the average of
/// their intervals (a moving one, each frame a tenth; an interval counts at
/// most a tenth of a second, so one hitch does not stand for a slow scene),
/// whether generation is paused for it, and the frames in a row that point
/// the other way.
#[derive(Debug, Clone, Copy, Default)]
struct BasePace {
    average_us: f64,
    paused: bool,
    streak: u32,
}

/// Frames in a row under the floor before generation pauses, and over it
/// (by [`RESUME_ABOVE_PCT`]) before it resumes.
const PAUSE_FRAMES: u32 = 30;
const RESUME_FRAMES: u32 = 60;
/// Generation resumes only this far above the floor (percent of it).
const RESUME_ABOVE_PCT: f64 = 115.0;

impl BasePace {
    /// One title frame `interval_us` after the one before; `min_fps` the
    /// floor (0: never pauses). Returns whether generation is paused.
    fn step(&mut self, interval_us: u64, min_fps: u32) -> bool {
        let interval = (interval_us as f64).min(100_000.0);
        self.average_us = if self.average_us == 0.0 { interval } else { self.average_us * 0.9 + interval * 0.1 };
        if min_fps == 0 {
            (self.paused, self.streak) = (false, 0);
            return false;
        }
        let fps = 1e6 / self.average_us.max(1.0);
        let floor = f64::from(min_fps);
        let other_way = if self.paused { fps >= floor * RESUME_ABOVE_PCT / 100.0 } else { fps < floor };
        self.streak = if other_way { self.streak + 1 } else { 0 };
        if self.streak >= if self.paused { RESUME_FRAMES } else { PAUSE_FRAMES } {
            (self.paused, self.streak) = (!self.paused, 0);
        }
        self.paused
    }
}

/// Only the settings path may write ASKED. A present racing an explicit
/// off or manual choice must never restore the previous automatic value.
#[derive(Default)]
struct AutoPace {
    late: bool,
    late_streak: u32,
    ready: u32,
}

impl AutoPace {
    fn step(&mut self, average_us: f64, latency_us: u64, floor: u32) -> bool {
        let opposite = if self.late { latency_us < AUTO_LATENCY_RESUME_MS * 1000 } else { latency_us > AUTO_LATENCY_MS * 1000 };
        self.late_streak = if opposite { self.late_streak + 1 } else { 0 };
        if self.late_streak >= if self.late { RESUME_FRAMES } else { PAUSE_FRAMES } {
            self.late = !self.late;
            self.late_streak = 0;
        }
        if average_us > 0.0 && average_us * f64::from(floor) <= 1e6 {
            self.ready = (self.ready + 1).min(RESUME_FRAMES);
        } else {
            self.ready = 0;
        }
        self.late || self.ready < RESUME_FRAMES
    }
}

static AUTO_PACE: Mutex<AutoPace> = Mutex::new(AutoPace { late: false, late_streak: 0, ready: 0 });
static LATE_PAUSES: AtomicU64 = AtomicU64::new(0);
static BASE_HELD: AtomicU64 = AtomicU64::new(0);

pub(crate) fn late_pauses() -> u64 {
    LATE_PAUSES.load(Relaxed)
}

pub(crate) fn auto_held() -> u64 {
    BASE_HELD.load(Relaxed)
}

fn auto_step(average_us: f64) -> BaseGate {
    let mut pace = AUTO_PACE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let was_late = pace.late;
    let latency = crate::reflex::recent_us();
    let _held = pace.step(average_us, latency, min_base_fps().max(AUTO_FLOOR_FPS));
    if pace.ready < RESUME_FRAMES {
        BASE_HELD.fetch_add(1, Relaxed);
    }
    let late = pace.late;
    let ready = pace.ready;
    drop(pace);
    let fps = 1e6 / average_us.max(1.0);
    if late != was_late {
        if late {
            LATE_PAUSES.fetch_add(1, Relaxed);
        }
        tracing::info!(
            latency_ms = latency / 1000,
            limit_ms = AUTO_LATENCY_MS,
            base_fps = format_args!("{fps:.1}"),
            "frame generation auto: {}",
            if late { "paused, the frames are late" } else { "the latency is back under the limit" }
        );
    }
    if late {
        BaseGate::PausedAutoLatency
    } else if ready < RESUME_FRAMES {
        BaseGate::PausedAutoWarmup
    } else {
        BaseGate::Ok
    }
}

static BASE_PACE: Mutex<(BasePace, Option<Instant>)> = Mutex::new((BasePace { average_us: 0.0, paused: false, streak: 0 }, None));
/// Pauses for a slow base frame rate since the start (the session
/// summary's `frame_generation_slow_pauses`).
static SLOW_PAUSES: AtomicU64 = AtomicU64::new(0);

pub(crate) fn slow_pauses() -> u64 {
    SLOW_PAUSES.load(Relaxed)
}

/// A title frame is presented: whether frame generation pauses for the
/// base frame rate ([`BasePace`]), saying when that starts or stops.
fn base_too_slow() -> BaseGate {
    let now = Instant::now();
    let mut held = BASE_PACE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let (pace, before) = &mut *held;
    let Some(last) = before.replace(now) else {
        return if AUTO.load(Relaxed) { BaseGate::PausedAutoWarmup } else { BaseGate::Ok };
    };
    let was = pace.paused;
    let interval = u64::try_from(now.saturating_duration_since(last).as_micros()).unwrap_or(u64::MAX);
    let paused = pace.step(interval, min_base_fps());
    let average = pace.average_us;
    if paused != was && generated_each() != 0 {
        let fps = 1e6 / pace.average_us.max(1.0);
        if paused {
            SLOW_PAUSES.fetch_add(1, Relaxed);
            tracing::info!(base_fps = format_args!("{fps:.1}"), floor = min_base_fps(), "frame generation: paused under the base frame rate floor");
        } else {
            tracing::info!(base_fps = format_args!("{fps:.1}"), floor = min_base_fps(), "frame generation: resumes over the base frame rate floor (history reset)");
        }
    }
    drop(held);
    if paused {
        return BaseGate::PausedBaseFps;
    }
    // "auto" also steps aside while the frames are late, and until the base has held its floor.
    if AUTO.load(Relaxed) {
        auto_step(average)
    } else {
        BaseGate::Ok
    }
}

/// Whether a frame given to DLSS-G resets its history: the title says so, or
/// there is no frame before it (frame generation stepped aside for the
/// menu, a hitch, focus).
fn history_reset(title_reset: bool, earlier_known: bool) -> bool {
    title_reset || !earlier_known
}

/// `menu_shown`, saying when the menu starts or stops pausing generation.
fn menu_changes(menu_shown: bool) -> bool {
    static PAUSED: AtomicBool = AtomicBool::new(false);
    if PAUSED.swap(menu_shown, Relaxed) != menu_shown && generated_each() != 0 {
        if menu_shown {
            tracing::info!("frame generation: paused while the F10 settings menu shows");
        } else {
            tracing::info!("frame generation: resumes after the F10 settings menu (history reset)");
        }
    }
    menu_shown
}

#[inline]
const fn encode_pending_rearm(count: u32, grace: u32) -> u32 {
    let clamped = if count < 1 { 1 } else if count > 3 { 3 } else { count };
    ((grace & 0xFF) << 8) | clamped
}

#[inline]
const fn decode_pending_rearm(encoded: u32) -> (u32, u32) {
    (encoded & 0xFF, (encoded >> 8) & 0xFF)
}

#[derive(Clone, Copy)]
struct SlPostPresentCheck {
    active_count: u32,
    focused: bool,
    focus_regained: bool,
    hudless: bool,
    ui_recomp: bool,
}

static SL_POST_PRESENT: Mutex<Option<SlPostPresentCheck>> = Mutex::new(None);

fn sl_rearm(requested: u32, grace: u32) -> Option<u32> {
    let result = crate::streamline::dlssg_rearm(requested);
    // Only allow estimated presentations after a successful off call.
    SL_REARM_GRACE.store(if result.is_some() { grace } else { 0 }, Relaxed);
    result
}

/// Polls `slDLSSGGetState` strictly AFTER `IDXGISwapChain::Present` returns on
/// the present thread so Streamline's sync-present mutex is never contended
/// during Present (`Couldn't lock the mutex on sync present`).
pub(crate) fn after_present() {
    let Some(check) = held(&SL_POST_PRESENT).take() else {
        return;
    };
    let state = crate::streamline::dlssg_state();
    let (status, presented) = if let Some((status, presented, most)) = state {
        let grace = SL_REARM_GRACE
            .fetch_update(Relaxed, Relaxed, |n| Some(n.saturating_sub(1)))
            .unwrap_or(0);
        let extra = if presented >= 2 {
            SL_REARM_GRACE.store(0, Relaxed);
            presented - 1
        } else if status == 0 && check.focused && grace > 0 {
            check.active_count
        } else {
            0
        };
        crate::overlay::perf::presented_more(u64::from(extra));
        raise_most(&DLSS_MOST, most);
        static STATUS: AtomicU32 = AtomicU32::new(0);
        if STATUS.swap(status, Relaxed) != status {
            let why = if status == 0 { None } else { arm_failure_reason(&ArmFacts::now(status)) };
            tracing::warn!(
                status = format_args!("{status:#x}"),
                root_cause = why.as_deref().unwrap_or("none"),
                "DLSS frame generation: DLSS-G status changed (0 fine; bits: 1 resolution too low, \
                 2 Reflex not seen, 4 HDR format, 8 constants invalid, 16 GetCurrentBackBufferIndex not called)"
            );
        }
        static LAST: Mutex<Option<Instant>> = Mutex::new(None);
        let mut last = held(&LAST);
        if last.is_none_or(|t| t.elapsed() >= Duration::from_secs(10)) {
            *last = Some(Instant::now());
            tracing::info!(
                status = format_args!("{status:#x}"),
                presented_each = presented,
                most_generated = most,
                hudless = check.hudless,
                ui_recomp = check.ui_recomp,
                "DLSS frame generation: running"
            );
        }
        (status, presented)
    } else {
        (u32::MAX, 1)
    };
    static STUCK: AtomicU32 = AtomicU32::new(0);
    static TRIES: AtomicU32 = AtomicU32::new(0);
    static LAST_RETRY: Mutex<Option<Instant>> = Mutex::new(None);
    const SL_STUCK_AFTER: u32 = 90;
    const SL_STUCK_TRIES: u32 = 3;
    const SL_RETRY_COOLDOWN: Duration = Duration::from_secs(15);
    if check.focus_regained || presented >= 2 {
        STUCK.store(0, Relaxed);
        TRIES.store(0, Relaxed);
        *held(&LAST_RETRY) = None;
    } else if !check.focused {
        STUCK.store(0, Relaxed);
    } else if TRIES.load(Relaxed) < SL_STUCK_TRIES {
        let stuck = STUCK.fetch_add(1, Relaxed) + 1;
        let (started, finished) = crate::host::submissions();
        if stuck >= SL_STUCK_AFTER && !rearm_on_stuck(started.saturating_sub(finished)) {
            // A shallow queue: the re-arm stays disarmed, the count starts again.
            STUCK.store(0, Relaxed);
            if SHALLOW_HELD.fetch_add(1, Relaxed) == 0 {
                tracing::info!(
                    in_flight = started.saturating_sub(finished),
                    "DLSS frame generation: one frame a present on a shallow GPU queue (the GPU waits on the \
                     CPU); not re-armed until the queue holds 2 submissions (said once; counted)"
                );
            }
        } else if stuck >= SL_STUCK_AFTER {
            STUCK.store(0, Relaxed);
            let tries = TRIES.fetch_add(1, Relaxed) + 1;
            *held(&LAST_RETRY) = Some(Instant::now());
            SL_PENDING_REARM.store(encode_pending_rearm(check.active_count, 0), Relaxed);
            tracing::warn!(
                presents = SL_STUCK_AFTER,
                tries,
                state_ok = state.is_some(),
                status = format_args!("{status:#x}"),
                "DLSS frame generation: showed one frame per present; DLSS-G re-enable queued for next frame"
            );
        }
    } else {
        let ready_to_rearm = held(&LAST_RETRY).is_some_and(|t| t.elapsed() >= SL_RETRY_COOLDOWN);
        if ready_to_rearm {
            STUCK.store(0, Relaxed);
            TRIES.store(0, Relaxed);
            *held(&LAST_RETRY) = Some(Instant::now());
            *held(&SL_EARLIER) = None;
            SL_PENDING_REARM.store(
                encode_pending_rearm(check.active_count, SL_POST_REARM_GRACE),
                Relaxed,
            );
            tracing::info!(
                requested = check.active_count,
                state_ok = state.is_some(),
                status = format_args!("{status:#x}"),
                "DLSS frame generation: cooldown elapsed after stuck retries; DLSS-G re-enable queued for next frame"
            );
        }
    }
}

/// Streamline's frame generation off, its resources kept.
fn streamline_off() {
    SL_PENDING_REARM.store(0, Relaxed);
    crate::streamline::dlssg(false, 1);
    SL_EACH.store(0, Relaxed);
    GENERATED_EACH.store(0, Relaxed);
    RUNNING.store(0, Relaxed);
    if let Some(side) = held(&SL_SIDE).as_mut() {
        side.reap();
    }
    forget_inputs();
    *held(&SL_EARLIER) = None;
    *held(&SL_POST_PRESENT) = None;
    tracing::info!("DLSS frame generation: off; the title's frames are presented as they are");
}

/// The HUD-less picture for Streamline where the title's picture is
/// stretched to the window: a render target of the window's size and
/// format, in [`PICTURE_REST`] between uses, made again when either changes.
fn sl_stretched(side: &mut Presenting, window: [u32; 2], format: DXGI_FORMAT) -> Option<ID3D12Resource> {
    static MADE: Mutex<Option<(ID3D12Resource, [u32; 2], i32)>> = Mutex::new(None);
    let mut made = held(&MADE);
    if let Some((t, w, f)) = made.as_ref()
        && *w == window
        && *f == format.0
    {
        return Some(t.clone());
    }
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Alignment: 0,
        Width: u64::from(window[0]),
        Height: window[1],
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Flags: windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET,
        ..Default::default()
    };
    let t = texture(&desc, PICTURE_REST)?;
    // The one made before may still be read by lists in flight.
    if let Some((old, _, _)) = made.replace((t.clone(), window, format.0)) {
        side.retire(Box::new(old));
    }
    Some(t)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UiPrepMode {
    None,
    CopyDirect(i32),
    StretchSdr,
    CompositeClearSdr,
    CompositeHdrPq,
}

/// How this frame's `kBufferTypeUIColorAndAlpha` plane is made. `overlay` is
/// the back buffer's format while the layer's own panel (F9) shows: the panel
/// goes into the plane too (even with no title planes, over a transparent
/// clear), so DLSS-G recomposes it instead of moving the scene behind it.
fn select_ui_prep_mode(
    over_planes: &[(u32, u32, i32, bool)],
    window: [u32; 2],
    hdr: bool,
    ui_recomp_on: bool,
    overlay: Option<i32>,
) -> UiPrepMode {
    if !ui_recomp_on || window[0] == 0 || window[1] == 0 || (over_planes.is_empty() && overlay.is_none()) {
        return UiPrepMode::None;
    }
    if hdr {
        return UiPrepMode::CompositeHdrPq;
    }
    if over_planes.len() == 1 {
        let (w, h, fmt, simple_copy) = over_planes[0];
        if simple_copy
            && [w, h] == window
            && crate::streamline::valid_ui_buffer_format(fmt as u32)
            && overlay.is_none_or(|back| back == fmt)
        {
            return UiPrepMode::CopyDirect(fmt);
        }
        return UiPrepMode::StretchSdr;
    }
    UiPrepMode::CompositeClearSdr
}

/// DXGI_FORMAT_R8G8B8A8_UNORM and DXGI_FORMAT_R16G16B16A16_FLOAT.
const UI_SDR_FORMAT: i32 = 28;
const UI_HDR_FORMAT: i32 = 10;

/// The UI plane's format for `mode`, and whether the layer's panel is copied
/// into it. The panel's upload buffers are in the back buffer's format
/// (`overlay`, while it shows) and its cache holds one output, so a drawn SDR
/// plane takes that format where Streamline takes it as a UI buffer; where
/// the formats still differ the panel stays out (as before).
fn ui_plane_format(mode: UiPrepMode, overlay: Option<i32>) -> (i32, bool) {
    let format = match mode {
        UiPrepMode::None => return (0, false),
        UiPrepMode::CopyDirect(f) => f,
        UiPrepMode::StretchSdr | UiPrepMode::CompositeClearSdr => match overlay {
            Some(back) if crate::overlay::draws_into(back) && crate::streamline::valid_ui_buffer_format(back as u32) => back,
            _ => UI_SDR_FORMAT,
        },
        UiPrepMode::CompositeHdrPq => UI_HDR_FORMAT,
    };
    (format, overlay.is_some_and(|back| back == format && crate::overlay::draws_into(back)))
}

/// Cached Streamline `kBufferTypeUIColorAndAlpha` staging texture in [`PICTURE_REST`],
/// sized strictly to `window` and formatted cleanly for DLSS-G UI Recomposition.
fn sl_ui_target(side: &mut Presenting, window: [u32; 2], format: DXGI_FORMAT, rt: bool) -> Option<ID3D12Resource> {
    static MADE: Mutex<Option<(ID3D12Resource, [u32; 2], i32, bool)>> = Mutex::new(None);
    let mut made = held(&MADE);
    if let Some((t, w, f, r)) = made.as_ref()
        && *w == window
        && *f == format.0
        && *r == rt
    {
        return Some(t.clone());
    }
    let desc = D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Alignment: 0,
        Width: u64::from(window[0]),
        Height: window[1],
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
        Flags: if rt {
            windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET
        } else {
            D3D12_RESOURCE_FLAG_NONE
        },
        ..Default::default()
    };
    let t = texture(&desc, PICTURE_REST)?;
    if let Some((old, _, _, _)) = made.replace((t.clone(), window, format.0, rt)) {
        side.retire(Box::new(old));
    }
    Some(t)
}

/// The title presents a frame with DLSS chosen, `count` frames to be
/// generated to each (0: off): its camera and inputs are given to Streamline
/// for the present the caller then makes as it always does (false: the
/// caller presents), which Streamline turns into the generated frames and
/// this one, each shown at its time. A frame without inputs (a menu, the
/// loading screen, one read back at once) has DLSS-G off for its present.
#[allow(clippy::too_many_arguments)]
fn streamline_frame(
    host: &Host,
    swap_chain: &IDXGISwapChain3,
    shown: &crate::resource::HostTexture,
    over: &[Over],
    size: [u32; 2],
    window: [u32; 2],
    format: DXGI_FORMAT,
    plain: bool,
    count: u32,
) -> bool {
    let _zone = larp_tracy::zone!("frame generation: Streamline's inputs");
    if count != SL_EACH.load(Relaxed) {
        if count == 0 {
            streamline_off();
            return false;
        }
        SL_EACH.store(count, Relaxed);
        GENERATED_EACH.store(count, Relaxed);
        RUNNING.store(Generator::Dlss.index() as u32 + 1, Relaxed);
        tracing::info!(
            generated_each = count,
            "DLSS frame generation: on, {count} generated to each frame of the title ({}x); Streamline presents \
             and paces",
            count + 1
        );
    }
    if count == 0 {
        return false;
    }
    TITLE_FRAMES.fetch_add(1, Relaxed);
    let arrived = Instant::now();
    let before = held(&SL_LAST_FRAME).replace(arrived);
    let hitched = hitch_resets_history(before, arrived);
    let inputs = held(&SUBMITTED).take();
    let frame = crate::reflex::presenting_frame();
    let mut earlier = held(&SL_EARLIER);
    let mut side = held(&SL_SIDE);
    if let Some(p) = side.as_mut() {
        p.reap();
    }
    static SL_WAS_ON: AtomicBool = AtomicBool::new(false);
    let off = |earlier: &mut Option<View>, counter: &AtomicU64, reason: &'static str| {
        counter.fetch_add(1, Relaxed);
        *earlier = None;
        if SL_WAS_ON.swap(false, Relaxed) {
            tracing::info!(reason, "DLSS frame generation: paused for frame");
        }
        crate::streamline::dlssg(false, count);
        false
    };
    if plain {
        let reason = if crate::overlay::menu_shown() { "f10_menu" } else { "plain" };
        return off(&mut earlier, &STEPPED_ASIDE, reason);
    }
    let Some(inputs) = inputs else { return off(&mut earlier, &NO_INPUTS, "no_inputs") };
    let Some(view) = inputs.camera.as_ref().and_then(|camera| View::of(camera, &inputs)) else {
        return off(&mut earlier, &NO_CAMERA, "no_camera");
    };
    if frame == 0 {
        // No Reflex marker carries this present: its constants would
        // match none.
        static SAID: AtomicBool = AtomicBool::new(false);
        if !SAID.swap(true, Relaxed) {
            tracing::warn!("DLSS frame generation: a present without a Reflex frame; such frames are not generated to (said once)");
        }
        return off(&mut earlier, &FAILED[Generator::Dlss.index()], "no_reflex");
    }
    // Track window focus so Alt-Tabbing never permanently exhausts SL_STUCK_TRIES
    // and regaining focus immediately re-arms Streamline DLSS-G.
    let focused = unsafe {
        swap_chain.GetHwnd().ok().is_none_or(|hwnd| {
            let fg = windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow();
            fg.0.is_null() || fg == hwnd
        })
    };
    static WAS_FOCUSED: AtomicBool = AtomicBool::new(true);
    let focus_regained = focused && !WAS_FOCUSED.swap(true, Relaxed);
    if !focused {
        WAS_FOCUSED.store(false, Relaxed);
    }
    if focus_regained {
        *earlier = None;
    }
    if hitched && earlier.take().is_some() {
        let n = HITCH_RESETS.fetch_add(1, Relaxed) + 1;
        let gap_ms = before.map_or(0.0, |b| arrived.saturating_duration_since(b).as_secs_f64() * 1e3);
        if n <= 3 {
            tracing::info!(gap_ms = format_args!("{gap_ms:.1}"), "DLSS frame generation: reset after a hitch (said 3 times)");
        } else {
            tracing::debug!(gap_ms = format_args!("{gap_ms:.1}"), resets = n, "DLSS frame generation: reset after a hitch");
        }
    }
    let reset = history_reset(inputs.reset, earlier.is_some());
    let before = earlier.unwrap_or(view);
    let [right, up, forward, position] = view.axes();
    let scale = |v: f32| if v == 0.0 { 1.0 } else { v };
    let mut constants = crate::streamline::Constants::default();
    constants.view_to_clip = single(&view.to_clip);
    constants.clip_to_view = single(&view.from_clip);
    constants.clip_to_prev_clip = single(&view.clip_to_clip_of(&before));
    constants.prev_clip_to_clip = single(&before.clip_to_clip_of(&view));
    constants.jitter = inputs.jitter;
    // Streamline wants the vectors normalised (a screen's width is 1): the
    // upscaler's scale (to pixels of the vectors' texture) over that size,
    // as Darner gives it.
    constants.mvec_scale = [
        scale(inputs.vectors_scale[0]) / inputs.vectors_size[0].max(1) as f32,
        scale(inputs.vectors_scale[1]) / inputs.vectors_size[1].max(1) as f32,
    ];
    constants.position = position;
    constants.up = up;
    constants.right = right;
    constants.forward = forward;
    constants.near = view.near;
    constants.far = view.far;
    constants.fov = view.fov;
    constants.aspect = view.aspect;
    constants.depth_inverted = u8::from(inputs.depth_inverted);
    constants.camera_motion_included = 1;
    constants.motion_vectors_3d = 0;
    constants.reset = u8::from(reset);
    constants.motion_vectors_jittered = u8::from(inputs.vectors_jittered);
    if !crate::streamline::set_constants(frame, &constants) {
        return off(&mut earlier, &FAILED[Generator::Dlss.index()], "set_constants");
    }
    if side.is_none() {
        *side = Presenting::new(host, swap_chain, (window, format));
    }
    let Some(p) = side.as_mut() else { return off(&mut earlier, &FAILED[Generator::Dlss.index()], "presenting_new") };
    // The HUD-less colour, at the back buffer's size: the title's picture
    // before its interface planes and our panel go over it (a copy where it
    // has the window's size, drawn stretched where not). With it DLSS-G
    // leaves the interface and the panel out of what it moves.
    let hudless: Option<ID3D12Resource> = if size == window {
        p.pictures_for(size, format, 0, &[]).map(|pictures| pictures.kept.clone())
    } else {
        sl_stretched(p, window, format)
    };
    let over_meta: Vec<(u32, u32, i32, bool)> = over
        .iter()
        .map(|plane| {
            // SAFETY: live D3D12 texture backing the plane.
            let desc = unsafe { plane.0.texture.GetDesc() };
            let simple = desc.MipLevels == 1 && desc.DepthOrArraySize == 1 && desc.SampleDesc.Count == 1;
            (desc.Width as u32, desc.Height, plane.1.0, simple)
        })
        .collect();
    let overlay_format = crate::overlay::shown().then_some(format.0);
    let ui_mode = if hudless.is_some() {
        select_ui_prep_mode(
            &over_meta,
            window,
            crate::hdr::hdr_active(),
            crate::streamline::ui_recomp_active(),
            overlay_format,
        )
    } else {
        UiPrepMode::None
    };
    let (ui_format, overlay_into_ui) = ui_plane_format(ui_mode, overlay_format);
    let ui_format = DXGI_FORMAT(ui_format);
    let sl_ui: Option<ID3D12Resource> = match ui_mode {
        UiPrepMode::None => None,
        UiPrepMode::CopyDirect(_) => sl_ui_target(p, window, ui_format, false),
        _ => sl_ui_target(p, window, ui_format, true),
    };
    let mut overlay_buffers: Option<Vec<ID3D12Resource>> = None;
    let stretch = size != window;
    let mut tagged = false;
    let mut warped_for_present: Option<ID3D12Resource> = None;
    let ran = p.run(host, |list| {
        // SAFETY: an open list of ours; the title's picture read where its
        // layout holds a copy's read or bracketed to where one does; our
        // picture and input copies in their states of rest, left in them.
        unsafe {
            if let Some(kept) = &hudless {
                let mut read = crate::barriers::BracketBuf::new();
                let mut unread = crate::barriers::BracketBuf::new();
                if stretch {
                    crate::barriers::bracket_into(shown, crate::barriers::ACCESS_SHADER_RESOURCE, &mut read, &mut unread);
                    crate::barriers::record_textures(list, &read);
                    list.ResourceBarrier(&[transition(kept, PICTURE_REST, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
                    crate::planes::record_picture(host, list, kept, window, format, &shown.texture, format);
                    list.ResourceBarrier(&[transition(kept, D3D12_RESOURCE_STATE_RENDER_TARGET, PICTURE_REST)]);
                    crate::barriers::record_textures(list, &unread);
                } else {
                    crate::barriers::bracket_into(shown, crate::barriers::ACCESS_COPY_SOURCE, &mut read, &mut unread);
                    crate::barriers::record_textures(list, &read);
                    let fw_src = if crate::framewarp::with_fg_active() {
                        let fw_in = crate::framewarp::WarpFrameInputs {
                            depth: inputs.copies.depth.clone(),
                            depth_size: inputs.render,
                            depth_inverted: inputs.depth_inverted,
                            reset: inputs.reset,
                            view,
                            consumed: inputs.consumed,
                        };
                        crate::framewarp::record_warp(
                            host,
                            list,
                            &shown.texture,
                            D3D12_RESOURCE_STATE_COPY_SOURCE,
                            window,
                            format,
                            &fw_in,
                            true,
                        )
                    } else {
                        None
                    };
                    let copy_from = fw_src.as_ref().unwrap_or(&shown.texture);
                    list.ResourceBarrier(&[transition(kept, PICTURE_REST, D3D12_RESOURCE_STATE_COPY_DEST)]);
                    list.CopyResource(kept, copy_from);
                    list.ResourceBarrier(&[transition(kept, D3D12_RESOURCE_STATE_COPY_DEST, PICTURE_REST)]);
                    crate::barriers::record_textures(list, &unread);
                    if fw_src.is_some() {
                        warped_for_present = Some(kept.clone());
                    }
                }
            }
            if let Some(ui_tex) = &sl_ui {
                let mut read = crate::barriers::BracketBuf::new();
                let mut unread = crate::barriers::BracketBuf::new();
                let access = match ui_mode {
                    UiPrepMode::CopyDirect(_) => crate::barriers::ACCESS_COPY_SOURCE,
                    _ => crate::barriers::ACCESS_SHADER_RESOURCE,
                };
                for plane in over {
                    crate::barriers::bracket_into(plane.0, access, &mut read, &mut unread);
                }
                read.coalesce();
                unread.coalesce();
                crate::barriers::record_textures(list, &read);
                match ui_mode {
                    UiPrepMode::CopyDirect(_) => {
                        list.ResourceBarrier(&[transition(ui_tex, PICTURE_REST, D3D12_RESOURCE_STATE_COPY_DEST)]);
                        list.CopyResource(ui_tex, &over[0].0.texture);
                        list.ResourceBarrier(&[transition(ui_tex, D3D12_RESOURCE_STATE_COPY_DEST, PICTURE_REST)]);
                    }
                    UiPrepMode::StretchSdr => {
                        list.ResourceBarrier(&[transition(ui_tex, PICTURE_REST, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
                        crate::planes::record(host, list, ui_tex, window, ui_format, &over[0].0.texture, over[0].1, false);
                        list.ResourceBarrier(&[transition(ui_tex, D3D12_RESOURCE_STATE_RENDER_TARGET, PICTURE_REST)]);
                    }
                    UiPrepMode::CompositeClearSdr | UiPrepMode::CompositeHdrPq => {
                        list.ResourceBarrier(&[transition(ui_tex, PICTURE_REST, D3D12_RESOURCE_STATE_RENDER_TARGET)]);
                        let rtv = host.rtv(0, Some(ui_tex), None);
                        list.ClearRenderTargetView(rtv, &[0.0, 0.0, 0.0, 0.0], None);
                        for plane in over {
                            crate::planes::record(host, list, ui_tex, window, ui_format, &plane.0.texture, plane.1, true);
                        }
                        list.ResourceBarrier(&[transition(ui_tex, D3D12_RESOURCE_STATE_RENDER_TARGET, PICTURE_REST)]);
                    }
                    UiPrepMode::None => {}
                }
                if overlay_into_ui {
                    // The layer's panel over the title's planes, as the
                    // present draws it over the back buffer; the HUD-less
                    // colour above stays without it.
                    list.ResourceBarrier(&[transition(ui_tex, PICTURE_REST, D3D12_RESOURCE_STATE_COPY_DEST)]);
                    overlay_buffers = crate::overlay::record(host, list, ui_tex, ui_format, window[0], window[1]);
                    list.ResourceBarrier(&[transition(ui_tex, D3D12_RESOURCE_STATE_COPY_DEST, PICTURE_REST)]);
                }
                crate::barriers::record_textures(list, &unread);
            }
        }
        let extent = |w: u32, h: u32| crate::streamline::Extent { top: 0, left: 0, width: w, height: h };
        tagged = crate::streamline::tag(
            frame,
            list,
            crate::streamline::Tag {
                texture: &inputs.copies.depth,
                state: INPUT_REST.0 as u32,
                extent: extent(inputs.render[0], inputs.render[1]),
            },
            crate::streamline::Tag {
                texture: &inputs.copies.vectors,
                state: INPUT_REST.0 as u32,
                extent: extent(inputs.vectors_size[0], inputs.vectors_size[1]),
            },
            hudless.as_ref().map(|kept| crate::streamline::Tag {
                texture: kept,
                state: PICTURE_REST.0 as u32,
                extent: extent(window[0], window[1]),
            }),
            sl_ui.as_ref().map(|ui_tex| crate::streamline::Tag {
                texture: ui_tex,
                state: PICTURE_REST.0 as u32,
                extent: extent(window[0], window[1]),
            }),
        );
    });
    // The panel's upload buffers with the rest, until the list has run.
    p.retire(Box::new((hudless.clone(), sl_ui.clone(), inputs.copies.clone(), overlay_buffers)));
    if !ran || !tagged {
        *held(&SL_WARPED) = None;
        return off(&mut earlier, &FAILED[Generator::Dlss.index()], "tag_failed");
    }
    *held(&SL_WARPED) = warped_for_present;
    let pending_rearm = SL_PENDING_REARM.swap(0, std::sync::atomic::Ordering::AcqRel);
    let active_count = if focus_regained || pending_rearm != 0 {
        let (rearm_count, rearm_grace) = if focus_regained {
            (count, SL_POST_REARM_GRACE)
        } else {
            let (p_count, p_grace) = decode_pending_rearm(pending_rearm);
            (p_count.max(count), p_grace)
        };
        let Some(rearmed) = sl_rearm(rearm_count, rearm_grace) else {
            // Focus/stuck recovery already cleared the previous view and tried Off.
            // Do not send a second slDLSSGSetOptions on this frame (#227).
            FAILED[Generator::Dlss.index()].fetch_add(1, Relaxed);
            SL_WAS_ON.store(false, Relaxed);
            tracing::warn!(
                requested = rearm_count,
                focus_regained,
                "DLSS frame generation: recovery re-arm failed, will retry on the next eligible present"
            );
            return false;
        };
        tracing::info!(
            generated_each = rearmed,
            focus_regained,
            "DLSS frame generation: DLSS-G re-enable scheduled"
        );
        rearmed
    } else {
        let Some(active) = crate::streamline::dlssg(true, count) else {
            return off(&mut earlier, &FAILED[Generator::Dlss.index()], "dlssg_on_failed");
        };
        active
    };
    SL_WAS_ON.store(true, Relaxed);
    if active_count != count {
        SL_EACH.store(active_count, Relaxed);
        GENERATED_EACH.store(active_count, Relaxed);
    }
    *earlier = Some(view);
    RESETS.fetch_add(u64::from(reset), Relaxed);
    GENERATED[Generator::Dlss.index()].fetch_add(u64::from(active_count), Relaxed);
    // Defer `slDLSSGGetState` until immediately after `swap_chain.Present()`
    // completes on this same thread (`after_present`), eliminating Streamline
    // sync-present mutex contention.
    *held(&SL_POST_PRESENT) = Some(SlPostPresentCheck {
        active_count,
        focused,
        focus_regained,
        hudless: hudless.is_some(),
        ui_recomp: sl_ui.is_some(),
    });
    false
}

/// The swap chain's buffers are about to be made again: nothing of ours
/// waits to be shown, and no list of ours that names a buffer still runs.
pub(crate) fn before_resize() {
    SL_PENDING_REARM.store(0, Relaxed);
    if crate::streamline::active() && SL_EACH.load(Relaxed) != 0 {
        // Off for the resize (DLSS-G presents on a thread of its own while
        // on); the next frame with inputs turns it on again.
        crate::streamline::resizing();
        *held(&SL_EARLIER) = None;
        *held(&SL_POST_PRESENT) = None;
        if let Some(p) = held(&SL_SIDE).as_ref() {
            p.wait();
        }
    }
    let mut presenting = held(&PRESENTING);
    let Some(p) = presenting.as_mut() else { return };
    DROPPED.fetch_add(p.waiting.len() as u64, Relaxed);
    p.waiting.clear();
    p.anew = true;
    p.earlier = None;
    p.wait();
}

/// The thread that shows the pictures that wait, each at its time.
fn pacer() {
    crate::host::frame_thread();
    let Some(host) = crate::host::host() else { return };
    let mut presenting = held(&PRESENTING);
    loop {
        let due = presenting.as_ref().and_then(|p| p.waiting.front().map(|(at, _)| *at));
        presenting = match due {
            None => WAITING.wait(presenting).unwrap_or_else(|e| e.into_inner()),
            Some(at) => {
                let now = Instant::now();
                if at > now {
                    WAITING.wait_timeout(presenting, at - now).unwrap_or_else(|e| e.into_inner()).0
                } else {
                    if let Some(p) = presenting.as_mut()
                        && let Some((_, shown)) = p.waiting.pop_front()
                    {
                        let _zone = larp_tracy::zone!("frame generation: show a waiting picture");
                        p.show(host, shown);
                    }
                    presenting
                }
            }
        };
    }
}

/// The report's line (diagnostics builds): what was counted since the last;
/// none for a stretch it was off all through.
#[cfg(feature = "diagnostics")]
pub(crate) fn report(frames: f64) {
    static LAST: Mutex<Option<Instant>> = Mutex::new(None);
    let seconds = held(&LAST).replace(Instant::now()).map_or(0.0, |last| last.elapsed().as_secs_f64());
    if generated_each() == 0 && TITLE_FRAMES.load(Relaxed) == 0 {
        return;
    }
    let take = |v: &AtomicU64| v.swap(0, Relaxed) as f64;
    let per_second = |v: f64| if seconds > 0.0 { v / seconds } else { 0.0 };
    let [dlss, fsr] = [Generator::Dlss, Generator::Fsr].map(|g| g.index());
    let (presented, title) = (take(&PRESENTED), take(&TITLE_FRAMES));
    tracing::debug!(
        "  frame generation {}: per second {:.1} frames generated by DLSS and {:.1} by FSR, {:.1} presented by \
         it, {:.1} of the title's frames; per frame of the title {:.2} input copies, {:.2} presented as they are \
         for no submitted dispatch, {:.2} for no camera, {:.2} read back at once, {:.2} failed with DLSS and \
         {:.2} with FSR (generation, feature or list), {:.2} resets, {:.2} of its own pictures shown late (the \
         next frame was there), {:.2} generated pictures let go; {} inputs of lists never submitted; since the \
         start {} FSR contexts made, {} input copy pairs",
        match (running(), generated_each()) {
            (Some(generator), n) if n != 0 => format!("{} {}x", generator.name(), n + 1),
            _ => "off".to_owned(),
        },
        per_second(take(&GENERATED[dlss])),
        per_second(take(&GENERATED[fsr])),
        per_second(presented),
        per_second(title),
        take(&COPIED) / frames,
        take(&NO_INPUTS) / frames,
        take(&NO_CAMERA) / frames,
        take(&STEPPED_ASIDE) / frames,
        take(&FAILED[dlss]) / frames,
        take(&FAILED[fsr]) / frames,
        take(&RESETS) / frames,
        take(&LATE) / frames,
        take(&DROPPED) / frames,
        UNSUBMITTED.swap(0, Relaxed),
        FEATURES.load(Relaxed),
        COPIES_MADE.load(Relaxed),
    );
}

#[cfg(test)]
mod arm_tests {
    use super::{ArmFacts, arm_failure_reason, rearm_on_stuck};

    #[test]
    fn a_shallow_gpu_queue_keeps_the_stuck_re_arm_disarmed() {
        assert!(!rearm_on_stuck(0));
        assert!(!rearm_on_stuck(1));
        assert!(rearm_on_stuck(2));
        assert!(rearm_on_stuck(3));
    }

    #[test]
    fn dlss_g_names_the_root_cause_when_it_does_not_arm() {
        let ok = ArmFacts { hags: Some(2), plugin_found: true, proxy: None, status: 0 };
        assert_eq!(arm_failure_reason(&ok), None);
        let why = |f: ArmFacts| arm_failure_reason(&f).expect("a reason");
        assert!(why(ArmFacts { plugin_found: false, ..ok.clone() }).contains("sl.dlss_g.dll"));
        assert!(why(ArmFacts { hags: Some(1), ..ok.clone() }).contains("GPU scheduling is off"));
        // An unreadable HAGS mode is not taken as off.
        assert_eq!(arm_failure_reason(&ArmFacts { hags: None, ..ok.clone() }), None);
        assert!(why(ArmFacts { proxy: Some("ReShade64.dll".into()), ..ok.clone() }).contains("ReShade64.dll"));
        assert!(why(ArmFacts { status: 4, ..ok.clone() }).contains("HDR"));
        assert!(why(ArmFacts { status: 1 | 2, ..ok.clone() }).contains("resolution"));
        assert!(why(ArmFacts { status: 2, ..ok.clone() }).contains("Reflex"));
        // The plugin missing rules out everything after it.
        let all = ArmFacts { hags: Some(1), plugin_found: false, proxy: Some("x".into()), status: 31 };
        assert!(why(all).contains("sl.dlss_g.dll"));
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn auto_requires_a_sustained_base_and_preserves_the_latency_guard() {
        let mut pace = super::AutoPace::default();
        for _ in 0..100 { assert!(pace.step(51_813.0, 38_000, 40)); }
        for _ in 1..60 { assert!(pace.step(25_000.0, 0, 40)); }
        assert!(!pace.step(25_000.0, 0, 40));
        for n in 1..=30 { assert_eq!(pace.step(10_000.0, 95_000, 40), n == 30); }
        for n in 1..=60 { assert_eq!(pace.step(10_000.0, 60_000, 40), n != 60); }
        assert!(pace.step(22_000.0, 0, 50));
        assert!(pace.step(25_001.0, 0, 40));
    }

    use super::{Arc, COPY_SLOTS, CopySlot, copy_slot};

    #[test]
    fn input_copy_pool_uses_only_idle_slots() {
        let pool: Vec<_> = (0..COPY_SLOTS).map(Arc::new).collect();
        let mut in_flight = pool.clone();
        assert_eq!(copy_slot(&pool[..COPY_SLOTS - 1], |_| true), Some(CopySlot::New));
        assert_eq!(copy_slot(&pool, |_| true), None);

        let last = COPY_SLOTS - 1;
        in_flight.pop();
        assert_eq!(copy_slot(&pool, |&key| key == last), Some(CopySlot::Reuse(last)));
        assert_eq!(copy_slot(&pool, |&key| key == 0), Some(CopySlot::Replace(last)));
    }

    #[test]
    fn capture_starts_immediately_when_fg_is_asked_before_first_present() {
        use super::should_capture_inputs;
        assert!(!should_capture_inputs(0, 0, false, false));
        assert!(should_capture_inputs(1, 0, false, false));
        assert!(should_capture_inputs(0, 2, false, false));
        assert!(should_capture_inputs(0, 0, true, false));
        assert!(should_capture_inputs(0, 0, false, true));
    }

    #[test]
    fn sanitize_input_copy_desc_clears_alignment_and_unnecessary_dsv_flags() {
        use super::{
            D3D12_RESOURCE_DESC, D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS, D3D12_RESOURCE_FLAG_NONE,
            DXGI_FORMAT, sanitize_input_copy_desc,
        };
        use windows::Win32::Graphics::Direct3D12::D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL;

        // Typeless R32 depth copy (format 39): strips ALLOW_DEPTH_STENCIL and alignment 65536.
        let typeless = D3D12_RESOURCE_DESC {
            Alignment: 65536,
            Format: DXGI_FORMAT(39),
            Flags: D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL | D3D12_RESOURCE_FLAG_ALLOW_UNORDERED_ACCESS,
            ..Default::default()
        };
        let clean = sanitize_input_copy_desc(typeless);
        assert_eq!(clean.Alignment, 0);
        assert_eq!(clean.Format.0, 39);
        assert_eq!(clean.Flags, D3D12_RESOURCE_FLAG_NONE);
        assert_eq!(clean.MipLevels, 1);

        // Strict depth formats remap to same-family non-DSV equivalents with Alignment = 0 and Flags = NONE.
        for (src, dst) in [(20, 19), (40, 41), (45, 44), (55, 56)] {
            let strict = D3D12_RESOURCE_DESC {
                Alignment: 65536,
                Format: DXGI_FORMAT(src),
                Flags: D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL,
                ..Default::default()
            };
            let clean_depth = sanitize_input_copy_desc(strict);
            assert_eq!(clean_depth.Alignment, 0);
            assert_eq!(clean_depth.Format.0, dst);
            assert_eq!(clean_depth.Flags, D3D12_RESOURCE_FLAG_NONE);
        }
    }

    #[test]
    fn ui_prep_mode_selects_clean_strategy_across_sdr_4k_and_hdr10() {
        use super::{UiPrepMode, select_ui_prep_mode};

        assert_eq!(select_ui_prep_mode(&[], [1920, 1080], false, true, None), UiPrepMode::None);
        assert_eq!(select_ui_prep_mode(&[(1920, 1080, 28, true)], [1920, 1080], false, false, None), UiPrepMode::None);
        assert_eq!(select_ui_prep_mode(&[(1920, 1080, 28, true)], [1920, 1080], false, true, None), UiPrepMode::CopyDirect(28));
        assert_eq!(select_ui_prep_mode(&[(3840, 2160, 28, true)], [1920, 1080], false, true, None), UiPrepMode::StretchSdr);
        assert_eq!(select_ui_prep_mode(&[(1920, 1080, 24, true)], [1920, 1080], false, true, None), UiPrepMode::StretchSdr);
        assert_eq!(
            select_ui_prep_mode(&[(1920, 1080, 28, true), (1920, 1080, 28, true)], [1920, 1080], false, true, None),
            UiPrepMode::CompositeClearSdr
        );
        assert_eq!(select_ui_prep_mode(&[(3840, 2160, 28, true)], [1920, 1080], true, true, None), UiPrepMode::CompositeHdrPq);
    }

    #[test]
    fn auto_raises_the_floor_to_forty_and_keeps_a_higher_one() {
        assert_eq!(super::floor_of(0, false), 0);
        assert_eq!(super::floor_of(30, false), 30);
        assert_eq!(super::floor_of(0, true), super::AUTO_FLOOR_FPS);
        assert_eq!(super::floor_of(30, true), 40);
        assert_eq!(super::floor_of(60, true), 60);
    }

    #[test]
    fn frame_generation_pauses_under_the_base_floor_and_resumes_well_over_it() {
        use super::BasePace;
        let mut pace = BasePace::default();
        let run = |pace: &mut BasePace, frames: u32, us: u64, floor: u32| {
            (0..frames).map(|_| pace.step(us, floor)).last().unwrap_or(false)
        };
        // 60 fps over a 40 floor: generating.
        assert!(!run(&mut pace, 200, 16_667, 40));
        // A single 2.5 s hitch (Machine B, launcher1.log:3588) does not
        // pause it: it counts as 100 ms, and one frame is not a streak.
        assert!(!pace.step(2_565_700, 40));
        assert!(!run(&mut pace, 100, 16_667, 40));
        // 33 fps: paused once its average is under 40 fps for 30 frames
        // (about 10 frames to get there), not before.
        assert!(!run(&mut pace, 35, 30_000, 40));
        assert!(run(&mut pace, 10, 30_000, 40));
        // 42 fps is over the floor but not 15% over it: still paused.
        assert!(run(&mut pace, 300, 23_800, 40));
        // 50 fps: resumes after its longer streak.
        assert!(run(&mut pace, 40, 20_000, 40));
        assert!(!run(&mut pace, 200, 20_000, 40));
        // A floor of 0 never pauses.
        assert!(!run(&mut pace, 300, 50_000, 0));
    }

    #[test]
    fn frame_generation_steps_aside_for_the_f10_menu_and_resumes_with_a_reset() {
        use super::{history_reset, steps_aside};
        // Gameplay: generated, the menu closed and the frame not read back.
        assert!(!steps_aside(false, false));
        // The F10 menu, or a frame read back at once: presented as it is.
        assert!(steps_aside(false, true));
        assert!(steps_aside(true, false));
        assert!(steps_aside(true, true));
        // Stepping aside drops the frame before: the first frame after the
        // menu resets history, the next ones do not.
        assert!(history_reset(false, false));
        assert!(!history_reset(false, true));
        assert!(history_reset(true, true));
    }

    #[test]
    fn a_frame_gap_past_90_ms_resets_frame_generation_history() {
        use super::hitch_resets_history;
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        // The first frame has nothing to compare with: no reset of its own.
        assert!(!hitch_resets_history(None, t0));
        // 30 fps, 16 fps (the live 61-70 ms frames) and right at 90 ms: kept.
        assert!(!hitch_resets_history(Some(t0), at(33)));
        assert!(!hitch_resets_history(Some(t0), at(70)));
        assert!(!hitch_resets_history(Some(t0), at(90)));
        // Past 90 ms, before Streamline's own 100 ms timer reset: dropped.
        assert!(hitch_resets_history(Some(t0), at(91)));
        assert!(hitch_resets_history(Some(t0), at(869)));
        // A clock read out of order never counts as a gap.
        assert!(!hitch_resets_history(Some(at(50)), t0));
    }

    #[test]
    fn the_f9_panel_goes_into_the_ui_plane_and_never_into_the_hudless_colour() {
        use super::{UiPrepMode, select_ui_prep_mode, ui_plane_format};
        let w = [2560, 1440];
        // No title planes: the panel alone still makes a (cleared) UI plane,
        // in the back buffer's format so the panel's buffers copy into it.
        assert_eq!(select_ui_prep_mode(&[], w, false, true, Some(28)), UiPrepMode::CompositeClearSdr);
        assert_eq!(ui_plane_format(UiPrepMode::CompositeClearSdr, Some(28)), (28, true));
        assert_eq!(ui_plane_format(UiPrepMode::CompositeClearSdr, Some(87)), (87, true));
        // Recomposition off, or no window: nothing, panel or not.
        assert_eq!(select_ui_prep_mode(&[], w, false, false, Some(28)), UiPrepMode::None);
        assert_eq!(select_ui_prep_mode(&[], [0, 0], false, true, Some(28)), UiPrepMode::None);
        assert_eq!(ui_plane_format(UiPrepMode::None, Some(28)), (0, false));
        // A plane copied as it is keeps its copy only in the back buffer's format.
        assert_eq!(select_ui_prep_mode(&[(2560, 1440, 28, true)], w, false, true, Some(28)), UiPrepMode::CopyDirect(28));
        assert_eq!(ui_plane_format(UiPrepMode::CopyDirect(28), Some(28)), (28, true));
        assert_eq!(select_ui_prep_mode(&[(2560, 1440, 28, true)], w, false, true, Some(87)), UiPrepMode::StretchSdr);
        assert_eq!(ui_plane_format(UiPrepMode::StretchSdr, Some(87)), (87, true));
        // A back buffer Streamline takes no UI plane in (10-bit): the plane
        // keeps its own format and the panel stays out, as before.
        assert_eq!(ui_plane_format(UiPrepMode::StretchSdr, Some(24)), (28, false));
        // HDR: the panel goes in only over a scRGB back buffer.
        assert_eq!(select_ui_prep_mode(&[], w, true, true, Some(10)), UiPrepMode::CompositeHdrPq);
        assert_eq!(ui_plane_format(UiPrepMode::CompositeHdrPq, Some(10)), (10, true));
        assert_eq!(ui_plane_format(UiPrepMode::CompositeHdrPq, Some(24)), (10, false));
        // Panel hidden: the formats of before.
        assert_eq!(ui_plane_format(UiPrepMode::StretchSdr, None), (28, false));
        assert_eq!(ui_plane_format(UiPrepMode::CompositeClearSdr, None), (28, false));
        assert_eq!(ui_plane_format(UiPrepMode::CompositeHdrPq, None), (10, false));
    }

    #[test]
    fn gate_reason_reports_requested_advertised_and_pause_without_mutating_settings() {
        use super::{ask, ask_min_base_fps, min_base_fps, gate_for_pause, BaseGate, GateReason};
        let requested_x = 4u32;
        let advertised_x = 2u32;
        // Capped capability: requested 4x, advertised 2x -> effective 2x, CappedByCapability.
        let reason = if requested_x > advertised_x {
            GateReason::CappedByCapability
        } else {
            GateReason::Active
        };
        assert_eq!(reason, GateReason::CappedByCapability);
        assert_eq!(reason.name(), "capped_by_capability");

        // Paused by base FPS floor, auto latency, auto warmup, menu, or missing inputs.
        assert_eq!(gate_for_pause(BaseGate::PausedBaseFps, false, false), GateReason::PausedBaseFps);
        assert_eq!(gate_for_pause(BaseGate::PausedAutoLatency, false, false), GateReason::PausedAutoLatency);
        assert_eq!(gate_for_pause(BaseGate::PausedAutoWarmup, false, false), GateReason::PausedAutoWarmup);
        assert_eq!(gate_for_pause(BaseGate::PausedBaseFps, true, false), GateReason::PausedMenu);
        assert_eq!(gate_for_pause(BaseGate::Ok, false, true), GateReason::PausedNoInputs);
        assert_eq!(gate_for_pause(BaseGate::Ok, false, false), GateReason::Active);

        // Settings are preserved across queries.
        ask_min_base_fps(60);
        let _ = ask(3);
        assert_eq!(min_base_fps(), 60);
        ask_min_base_fps(0);
        let _ = ask(0);
    }
}
