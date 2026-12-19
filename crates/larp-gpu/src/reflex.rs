//! Reflex (NVIDIA's low latency mode): the driver holds the title's update
//! thread at the start of a game tick until the card can take the frame that
//! tick makes, so the frame's input is read as late as it can be and no
//! frame waits in the queue behind another.
//!
//! The driver needs two things from an application: a call in which it may
//! sleep, just before a frame's simulation reads its input, and markers that
//! say where a frame's simulation, its submission and its present begin and
//! end, each with the frame's number. The title has neither (a console has
//! no such driver), so the layer gives both from what it knows of the
//! title's frame:
//!
//! - The sleep and the simulation's markers stand around the title's
//!   in-game tick (`larp_game::hooks::Hooks::ingame_tick`), on its update
//!   thread: the tick runs the job graph that reads the pads, updates the
//!   game, then waits for the render thread and builds the frame's draws.
//! - The submission begins where the title's submit thread begins a frame
//!   (the origin event, [`crate::frame`]) and ends at its present; the
//!   present's markers stand around the layer's present of it. With frame
//!   generation that is where the frame is handed over: the driver puts the
//!   number on the swap chain's next present, whichever picture that shows.
//!
//! A frame's number is given at its tick and has to stand on its present,
//! which another thread makes a tick or two later. It goes there with the
//! frame, by the three places where the title hands a frame on:
//!
//! - The update thread flips the frame heaps once in the tick, when the
//!   render thread has finished the frame before and before it is let into
//!   this one ([`frame_built`]): the tick's number waits there for the
//!   render thread. A number still waiting from an earlier flip is of a
//!   frame the render thread never began.
//! - The render thread begins a frame by posting its token item to the
//!   submit thread ([`frame_posted`], `Hooks::post_frame_token`): the
//!   number joins a queue in the items' order, or with no number waiting
//!   (a frame no tick built: the loading screen) a new one does.
//! - The submit thread runs that item as the origin event and takes the
//!   queue's oldest number; the present that follows carries it.
//!
//! A tick that builds no frame (a change of the game's state) marks a
//! simulation whose number no present takes.
//!
//! The calls are NVAPI's (`nvapi64.dll`): the driver's own on Windows, and
//! under Proton dxvk-nvapi's, which hands them to vkd3d-proton's low latency
//! device (`VK_NV_low_latency2`). dxvk-nvapi numbers the frames anew in the
//! order it first sees each; vkd3d-proton takes the number 0 as none,
//! expects the presents' numbers to rise, and gives each submission the
//! lowest number of a simulation start above the last present's end. Numbers
//! from one counter, first marked at their ticks and presented in the ticks'
//! order, meet all of it; where frames of ticks and frames of none mix (into
//! and out of the loading screen) a present can come out of order, and
//! vkd3d-proton then leaves it without a number.
//!
//! The mode is asked for ([`set`]: off, on, or on with boost, which also
//! holds the card at its highest clock whatever the load) by the layer's
//! settings, at the start and from its menu while the title runs. What is
//! asked for is given to the driver by the title's thread that next comes
//! to a tick, an origin event or a present, so these calls are first made
//! where the host device is sure to be there. Under Proton NVAPI is not
//! loaded at all while the mode stays off; on Windows the driver profile
//! has loaded it before the device (`crate::nvprofile`).

use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Instant;

use windows::core::Interface;

/// NVAPI's functions, by their numbers for `nvapi_QueryInterface`.
const INITIALIZE: u32 = 0x0150_E828;
const SET_SLEEP_MODE: u32 = 0xAC1C_A9E0;
const SLEEP: u32 = 0x852C_D1D2;
const SET_LATENCY_MARKER: u32 = 0xD998_4C05;

/// `NV_SET_SLEEP_MODE_PARAMS_V1`.
#[repr(C)]
struct SleepMode {
    version: u32,
    low_latency: u8,
    boost: u8,
    /// The shortest frame the driver's sleep allows, 0 for no limit.
    minimum_interval_us: u32,
    use_markers: u8,
    use_min_queue_time: u8,
    reserved: [u8; 30],
}

/// `NV_LATENCY_MARKER_PARAMS_V1`.
#[repr(C)]
struct Marker {
    version: u32,
    frame: u64,
    kind: u32,
    reserved0: u64,
    reserved: [u8; 56],
}

const _: () = assert!(size_of::<SleepMode>() == 44 && size_of::<Marker>() == 88);

/// A structure's version word: its size, and version 1 above it.
pub(crate) const fn version<T>() -> u32 {
    size_of::<T>() as u32 | 1 << 16
}

/// `NV_LATENCY_MARKER_TYPE`.
#[derive(Clone, Copy)]
#[repr(u32)]
enum Kind {
    SimulationStart = 0,
    SimulationEnd = 1,
    SubmitStart = 2,
    SubmitEnd = 3,
    PresentStart = 4,
    PresentEnd = 5,
}

struct Api {
    /// The host device (it lives as long as the process), as NVAPI takes it.
    device: usize,
    set_sleep_mode: unsafe extern "C" fn(*mut c_void, *mut SleepMode) -> i32,
    sleep: unsafe extern "C" fn(*mut c_void) -> i32,
    marker: unsafe extern "C" fn(*mut c_void, *mut Marker) -> i32,
}

/// What the driver's low latency mode is asked to be.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
#[repr(u8)]
pub enum Mode {
    Off = 0,
    On = 1,
    /// On, and the card held at its highest clock.
    Boost = 2,
}

/// NVAPI's calls, or why there are none; looked for when the mode is first
/// asked to be on.
static API: OnceLock<Result<Api, String>> = OnceLock::new();
/// The mode asked for, the one last given to the driver (`NONE` before the
/// first), and whether the driver has the mode on.
static WANTED: AtomicU8 = AtomicU8::new(Mode::On as u8);
static GIVEN: AtomicU8 = AtomicU8::new(NONE);
static ACTIVE: AtomicBool = AtomicBool::new(false);
const NONE: u8 = u8::MAX;

/// Asks for `mode`, from any thread at any time.
pub fn set(mode: Mode) {
    WANTED.store(mode as u8, Relaxed);
}

/// For the settings menu: how the mode stands now.
pub fn status() -> String {
    let wanted = WANTED.load(Relaxed);
    if crate::xefg::on() && !reflex_with_xefg() {
        return if wanted != Mode::Off as u8 {
            "Paused while XeSS frame generation uses Intel XeLL.".to_owned()
        } else {
            String::new()
        };
    }
    if GIVEN.load(Relaxed) != wanted {
        return "Given to the driver at the title's next frame.".to_owned();
    }
    match API.get() {
        Some(Err(why)) if wanted != Mode::Off as u8 => format!("Not there: {why}."),
        _ if wanted != Mode::Off as u8 && !ACTIVE.load(Relaxed) => "The driver refused the mode.".to_owned(),
        _ => String::new(),
    }
}

/// `LARP_REFLEX_WITH_XEFG=1` overrides the automatic pause of NVAPI Reflex while
/// Intel XeSS Frame Generation (which runs its own XeLL pacer and doubles DXGI
/// presents) is active.
fn reflex_with_xefg() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("LARP_REFLEX_WITH_XEFG").is_some_and(|v| v == "1"))
}

/// Where the calls go: Streamline's where it is set up
/// (`crate::streamline`: DLSS frame generation needs Reflex to go through
/// it), else NVAPI's.
#[derive(Clone, Copy)]
enum Backend {
    Nvapi(&'static Api),
    Streamline,
}

/// Effective Reflex mode:
/// - While Intel XeSS FG is active (running its own XeLL pacer on a proxy swap
///   chain), pause raw NVAPI Reflex so the two sleepers do not fight over
///   mismatched DXGI present counts (#224).
/// - While NVIDIA DLSS Frame Generation through Streamline is enabled, promote
///   `Off` to `On` because DLSS-G requires Reflex.
fn wanted_now() -> u8 {
    let wanted = WANTED.load(Relaxed);
    if crate::xefg::on() && !reflex_with_xefg() {
        if wanted != Mode::Off as u8 {
            static SAID: AtomicBool = AtomicBool::new(false);
            if !SAID.swap(true, Relaxed) {
                tracing::info!(
                    "Reflex: paused while XeSS frame generation uses Intel XeLL (set LARP_REFLEX_WITH_XEFG=1 to force both)"
                );
            }
        }
        return Mode::Off as u8;
    }
    if wanted == Mode::Off as u8 && crate::streamline::active() && crate::dlssfg::dlss_wanted() {
        Mode::On as u8
    } else {
        wanted
    }
}

/// The calls while the mode is on. A change of what is asked for is given
/// to the driver first.
fn api() -> Option<Backend> {
    let wanted = wanted_now();
    if GIVEN.load(Relaxed) != wanted {
        give(wanted);
    }
    if !ACTIVE.load(Relaxed) {
        return None;
    }
    if crate::streamline::active() {
        return Some(Backend::Streamline);
    }
    API.get()?.as_ref().ok().map(Backend::Nvapi)
}

/// The frame the present being made carries (0: none), for its constants
/// (`crate::dlssfg`, with Streamline).
static PRESENTING: AtomicU64 = AtomicU64::new(0);

pub(crate) fn presenting_frame() -> u64 {
    PRESENTING.load(Relaxed)
}

/// Gives the mode asked for to the driver: one thread at a time.
#[cold]
fn give(wanted: u8) {
    static GIVING: Mutex<()> = Mutex::new(());
    let _one = GIVING.lock().unwrap_or_else(PoisonError::into_inner);
    if GIVEN.load(Relaxed) == wanted {
        return;
    }
    let on = wanted != Mode::Off as u8;
    if crate::streamline::active() {
        // Through Streamline, whose markers DLSS-G needs whatever the mode:
        // they are given with the mode off too.
        let given = crate::streamline::reflex_mode(u32::from(wanted));
        if given {
            tracing::info!(
                mode = ?[Mode::Off, Mode::On, Mode::Boost][usize::from(wanted.min(2))],
                "Reflex: through Streamline; the update thread sleeps before each game tick as it says"
            );
        } else {
            tracing::warn!("Reflex: Streamline refused the mode; no sleep and no markers");
        }
        ACTIVE.store(given, Relaxed);
        GIVEN.store(wanted, Relaxed);
        return;
    }
    // Off with NVAPI never loaded: nothing to tell the driver.
    let api = if on { Some(API.get_or_init(load)) } else { API.get() };
    let active = match api {
        None => false,
        Some(Err(why)) => {
            if on {
                tracing::info!("Reflex: not available: {why}");
            }
            false
        }
        Some(Ok(api)) => {
            let boost = wanted == Mode::Boost as u8;
            let mut mode = SleepMode {
                version: version::<SleepMode>(),
                low_latency: u8::from(on),
                boost: u8::from(boost),
                minimum_interval_us: 0,
                use_markers: 1,
                use_min_queue_time: 0,
                reserved: [0; 30],
            };
            // SAFETY: the host device and a structure of the version it
            // names. The mode is the device's: a swap chain made later
            // takes it.
            let status = unsafe { (api.set_sleep_mode)(api.device as *mut c_void, &mut mode) };
            if status != 0 {
                tracing::warn!(status, "Reflex: NvAPI_D3D_SetSleepMode refused the low latency mode (status -3: the driver has none)");
                false
            } else if on {
                tracing::info!(
                    boost,
                    "Reflex: low latency mode on; the update thread sleeps before each game tick for as long as the driver says"
                );
                true
            } else {
                tracing::info!("Reflex: low latency mode off");
                false
            }
        }
    };
    ACTIVE.store(active, Relaxed);
    GIVEN.store(wanted, Relaxed);
}

/// NVAPI's one export, which takes a function's number and returns the
/// function or null.
pub(crate) type Query = unsafe extern "C" fn(u32) -> *mut c_void;

/// NVAPI (`nvapi64.dll`), loaded and initialised: its export, for this
/// module's calls and the driver profile's (`crate::nvprofile`). `Err`
/// where the library or its driver is not there.
pub(crate) fn interface() -> Result<Query, String> {
    static QUERY: OnceLock<Result<Query, String>> = OnceLock::new();
    QUERY
        .get_or_init(|| {
            use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
            let name: Vec<u16> = "nvapi64.dll\0".encode_utf16().collect();
            // SAFETY: a terminated name.
            let module = unsafe { LoadLibraryW(name.as_ptr()) };
            if module.is_null() {
                return Err("no nvapi64.dll: the card's driver is not NVIDIA's".into());
            }
            // SAFETY: a loaded module and a terminated name.
            let query = unsafe { GetProcAddress(module, c"nvapi_QueryInterface".as_ptr().cast()) }
                .ok_or("nvapi64.dll has no nvapi_QueryInterface")?;
            // SAFETY: the export is of that signature.
            let query: Query = unsafe { std::mem::transmute(query) };
            // SAFETY: as above.
            let initialize = unsafe { query(INITIALIZE) };
            if initialize.is_null() {
                return Err("NVAPI has no NvAPI_Initialize".into());
            }
            // SAFETY: NVAPI's initialisation, which takes nothing.
            let status = unsafe { std::mem::transmute::<*mut c_void, unsafe extern "C" fn() -> i32>(initialize)() };
            if status != 0 {
                return Err(format!("NvAPI_Initialize: status {status}"));
            }
            Ok(query)
        })
        .clone()
}

fn load() -> Result<Api, String> {
    let host = crate::host::host().ok_or("no host device")?;
    let query = interface()?;
    let find = |id: u32, name: &str| {
        // SAFETY: NVAPI's export ([`Query`]).
        let f = unsafe { query(id) };
        if f.is_null() { Err(format!("NVAPI has no {name}")) } else { Ok(f) }
    };
    // SAFETY: each is NVAPI's function of that number, with its signature
    // from NVAPI's header.
    let (set_sleep_mode, sleep, marker) = unsafe {
        (
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void, *mut SleepMode) -> i32>(find(
                SET_SLEEP_MODE,
                "NvAPI_D3D_SetSleepMode",
            )?),
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void) -> i32>(find(SLEEP, "NvAPI_D3D_Sleep")?),
            std::mem::transmute::<*mut c_void, unsafe extern "C" fn(*mut c_void, *mut Marker) -> i32>(find(
                SET_LATENCY_MARKER,
                "NvAPI_D3D_SetLatencyMarker",
            )?),
        )
    };
    Ok(Api { device: host.device.as_raw() as usize, set_sleep_mode, sleep, marker })
}

/// The counter the frames' numbers come from (the first is 1).
static LAST: AtomicU64 = AtomicU64::new(0);

fn number() -> u64 {
    LAST.fetch_add(1, Relaxed) + 1
}

/// The frame of the tick being run (only the update thread ticks), and the
/// last one whose heaps flipped.
static TICK: AtomicU64 = AtomicU64::new(0);
static FLIPPED: AtomicU64 = AtomicU64::new(0);

/// The frame the update thread has built and the render thread has not
/// begun, 0 for none.
static BUILT: AtomicU64 = AtomicU64::new(0);

/// A frame's number, and whether a tick gave it.
type Frame = (u64, bool);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EngineKind {
    Empty,
    Gameplay,
    NonGameplay,
    Ambiguous,
    Consumed,
}

#[derive(Clone, Copy, Debug)]
struct EngineSlot {
    title: u64,
    sim: u64,
    kind: EngineKind,
}

impl EngineSlot {
    const EMPTY: Self = Self { title: 0, sim: 0, kind: EngineKind::Empty };
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum EngineTake {
    Gameplay(u64),
    NonGameplay,
    Ambiguous,
    Duplicate,
    Mismatch,
}

/// Frames whose token item the render thread has posted and the submit
/// thread has not run, oldest first, and the frame the submit thread is in.
struct Submitting {
    posted: VecDeque<Frame>,
    current: Option<Frame>,
    engine: [EngineSlot; ENGINE_FRAMES],
    sim_starts: [(u64, Option<Instant>); ENGINE_FRAMES],
    ambiguous: bool,
    last_origin: u64,
    last_gameplay_present: Option<(u64, Instant)>,
}

/// The render thread ends a frame only when the submit thread has made the
/// present before last (one present is in flight), so more posted frames
/// than this are of items that did not come to the origin event.
const POSTED: usize = 4;
const ENGINE_FRAMES: usize = 64;

impl Default for Submitting {
    fn default() -> Self {
        Self {
            posted: VecDeque::with_capacity(POSTED + 1),
            current: None,
            engine: [EngineSlot::EMPTY; ENGINE_FRAMES],
            sim_starts: [(0, None); ENGINE_FRAMES],
            ambiguous: false,
            last_origin: 0,
            last_gameplay_present: None,
        }
    }
}

impl Submitting {
    fn bind_engine(&mut self, title: u64, frame: Frame) -> bool {
        let at = title as usize % ENGINE_FRAMES;
        let evicted_gameplay = self.engine[at].kind == EngineKind::Gameplay;
        if evicted_gameplay {
            UNMATCHED.fetch_add(1, Relaxed);
        }
        // After a lost origin the order alone cannot identify later posts.
        // Keep vendor markers but refuse ambiguous engine samples.
        self.engine[at] = if self.ambiguous {
            EngineSlot { title, sim: 0, kind: EngineKind::Ambiguous }
        } else if frame.1 {
            EngineSlot { title, sim: frame.0, kind: EngineKind::Gameplay }
        } else {
            EngineSlot { title, sim: 0, kind: EngineKind::NonGameplay }
        };
        self.last_origin = title;
        evicted_gameplay
    }

    fn take_engine(&mut self, title: u64, success: bool) -> EngineTake {
        if title == 0 {
            return EngineTake::Mismatch;
        }
        let slot = &mut self.engine[title as usize % ENGINE_FRAMES];
        if slot.title != title || slot.kind == EngineKind::Empty {
            return EngineTake::Mismatch;
        }
        // Once the latest real origin has reached Present and the render
        // handoff is empty, the old ambiguous prefix has drained.
        if success && self.ambiguous && self.last_origin == title && self.posted.is_empty() {
            self.ambiguous = false;
        }
        match slot.kind {
            EngineKind::Empty => EngineTake::Mismatch,
            EngineKind::Consumed => EngineTake::Duplicate,
            EngineKind::NonGameplay => {
                slot.kind = EngineKind::Consumed;
                EngineTake::NonGameplay
            }
            EngineKind::Ambiguous => {
                slot.kind = EngineKind::Consumed;
                EngineTake::Ambiguous
            }
            EngineKind::Gameplay => {
                slot.kind = EngineKind::Consumed;
                EngineTake::Gameplay(std::mem::take(&mut slot.sim))
            }
        }
    }

    fn is_gameplay_origin(&self, title: u64) -> bool {
        if title == 0 {
            return false;
        }
        let slot = &self.engine[title as usize % ENGINE_FRAMES];
        slot.title == title && slot.kind == EngineKind::Gameplay
    }
}

fn submitting() -> std::sync::MutexGuard<'static, Submitting> {
    static SUBMITTING: OnceLock<Mutex<Submitting>> = OnceLock::new();
    SUBMITTING.get_or_init(Mutex::default).lock().unwrap_or_else(PoisonError::into_inner)
}

/// Since the last line: sleeps, their microseconds and the longest; presents
/// that carried a tick's number and those that carried their own; built
/// frames the render thread did not begin and posted ones the submit thread
/// did not; calls NVAPI refused.
static SLEEPS: AtomicU64 = AtomicU64::new(0);
static SLEPT_US: AtomicU64 = AtomicU64::new(0);
static LONGEST_US: AtomicU64 = AtomicU64::new(0);
static OF_A_TICK: AtomicU64 = AtomicU64::new(0);
static OF_THEIR_OWN: AtomicU64 = AtomicU64::new(0);
static NOT_BEGUN: AtomicU64 = AtomicU64::new(0);
static NOT_RUN: AtomicU64 = AtomicU64::new(0);
static REFUSED: AtomicU64 = AtomicU64::new(0);

/// Bounded histogram of complete engine observations. The latency summary
/// measures simulation start through the successful Present of the matched
/// title frame; it does not include display scanout.
pub(crate) struct Latency {
    /// By [`LATENCY_STEP_US`] to [`LATENCY_FINE_US`], then by
    /// [`LATENCY_COARSE_STEP_US`] to [`LATENCY_TOP_US`]; the last holds
    /// every longer one ([`Latency::bucket`]).
    buckets: [AtomicU64; LATENCY_BUCKETS],
    count: AtomicU64,
    sum_us: AtomicU64,
    most_us: AtomicU64,
}

const LATENCY_STEP_US: u64 = 250;
/// The fine buckets end here. The v2.2.0 histogram ended here too, and a
/// session with more than 1% of its frames past it said its longest frame
/// as its 99th percentile (`latency_p99_ms=1386` = `latency_most_ms`).
const LATENCY_FINE_US: u64 = 250_000;
const LATENCY_COARSE_STEP_US: u64 = 10_000;
/// Past this, the last bucket: the 99th percentile is said as the longest.
const LATENCY_TOP_US: u64 = 4_000_000;
const LATENCY_FINE: usize = (LATENCY_FINE_US / LATENCY_STEP_US) as usize;
const LATENCY_BUCKETS: usize =
    LATENCY_FINE + ((LATENCY_TOP_US - LATENCY_FINE_US) / LATENCY_COARSE_STEP_US) as usize + 1;

impl Latency {
    pub(crate) const fn new() -> Latency {
        Latency {
            buckets: [const { AtomicU64::new(0) }; LATENCY_BUCKETS],
            count: AtomicU64::new(0),
            sum_us: AtomicU64::new(0),
            most_us: AtomicU64::new(0),
        }
    }

    /// The bucket of `us`.
    fn bucket(us: u64) -> usize {
        if us < LATENCY_FINE_US {
            (us / LATENCY_STEP_US) as usize
        } else {
            let coarse = (us - LATENCY_FINE_US) / LATENCY_COARSE_STEP_US;
            LATENCY_FINE + usize::try_from(coarse).unwrap_or(usize::MAX).min(LATENCY_BUCKETS - 1 - LATENCY_FINE)
        }
    }

    /// The top of bucket `at` (below the last).
    fn top(at: usize) -> u64 {
        if at < LATENCY_FINE {
            (at as u64 + 1) * LATENCY_STEP_US
        } else {
            LATENCY_FINE_US + (at - LATENCY_FINE + 1) as u64 * LATENCY_COARSE_STEP_US
        }
    }

    pub(crate) fn record(&self, us: u64) {
        let at = Self::bucket(us);
        self.buckets[at].fetch_add(1, Relaxed);
        self.sum_us.fetch_add(us, Relaxed);
        self.most_us.fetch_max(us, Relaxed);
        self.count.fetch_add(1, std::sync::atomic::Ordering::Release);
    }

    /// Average, 99th percentile (the top of its bucket) and longest, in
    /// microseconds; zeros with none recorded.
    pub(crate) fn summary(&self) -> [u64; 3] {
        let count = self.count.load(std::sync::atomic::Ordering::Acquire);
        if count == 0 {
            return [0; 3];
        }
        let most = self.most_us.load(Relaxed);
        let rank = count - count / 100;
        let mut seen = 0;
        let p99 = self
            .buckets
            .iter()
            .position(|b| {
                seen += b.load(Relaxed);
                seen >= rank
            })
            .filter(|&at| at < LATENCY_BUCKETS - 1)
            .map_or(most, |at| Self::top(at).min(most));
        [self.sum_us.load(Relaxed) / count, p99, most]
    }
}

static LATENCY: Latency = Latency::new();
static VENDOR_STARTS: Mutex<[(u64, Option<Instant>); 16]> = Mutex::new([(0, None); 16]);
static SIMULATIONS: AtomicU64 = AtomicU64::new(0);
static PRESENT_ATTEMPTS: AtomicU64 = AtomicU64::new(0);
static PRESENT_FAILURES: AtomicU64 = AtomicU64::new(0);
static UNMATCHED: AtomicU64 = AtomicU64::new(0);
static POST_OVERFLOW: AtomicU64 = AtomicU64::new(0);
static NON_GAMEPLAY: AtomicU64 = AtomicU64::new(0);
static GAMEPLAY: Latency = Latency::new();
static GAMEPLAY_LONG: AtomicU64 = AtomicU64::new(0);
static GAMEPLAY_SEVERE: AtomicU64 = AtomicU64::new(0);
static GAMEPLAY_OVER250: AtomicU64 = AtomicU64::new(0);
static GAMEPLAY_PRESENTS: AtomicU64 = AtomicU64::new(0);
static GAMEPLAY_ACTIVE: AtomicBool = AtomicBool::new(false);

fn sim_started(frame: u64) {
    SIMULATIONS.fetch_add(1, Relaxed);
    submitting().sim_starts[frame as usize % ENGINE_FRAMES] = (frame, Some(Instant::now()));
}

/// Returns whether `title` currently maps to an unconsumed gameplay origin.
pub(crate) fn is_gameplay_origin(title: u64) -> bool {
    submitting().is_gameplay_origin(title)
}

/// Monotonic count of successfully matched gameplay presents.
pub(crate) fn gameplay_presents() -> u64 {
    GAMEPLAY_PRESENTS.load(Relaxed)
}

/// Whether the most recently observed present was a matched gameplay frame.
pub(crate) fn gameplay_active() -> bool {
    GAMEPLAY_ACTIVE.load(Relaxed)
}

/// Called after the real host Present, independent of the Reflex mode.
/// The plane's frame token must match its origin event; repeated presents,
/// stale slots and unsuccessful presents never manufacture a latency sample.
/// Returns `true` when `title` matched a gameplay simulation and succeeded.
pub(crate) fn observe_present(title: u64, success: bool) -> bool {
    PRESENT_ATTEMPTS.fetch_add(1, Relaxed);
    let now = Instant::now();
    let (us, dt, is_gameplay) = {
        let mut state = submitting();
        let take = state.take_engine(title, success);
        if !success {
            if take != EngineTake::Duplicate {
                state.last_gameplay_present = None;
            }
            drop(state);
            PRESENT_FAILURES.fetch_add(1, Relaxed);
            return false;
        }
        match take {
            EngineTake::NonGameplay => {
                state.last_gameplay_present = None;
                drop(state);
                NON_GAMEPLAY.fetch_add(1, Relaxed);
                GAMEPLAY_ACTIVE.store(false, Relaxed);
                return false;
            }
            EngineTake::Duplicate => {
                if state.last_gameplay_present.is_some_and(|(last, _)| last != title) {
                    state.last_gameplay_present = None;
                }
                drop(state);
                UNMATCHED.fetch_add(1, Relaxed);
                return false;
            }
            EngineTake::Ambiguous | EngineTake::Mismatch => {
                state.last_gameplay_present = None;
                drop(state);
                UNMATCHED.fetch_add(1, Relaxed);
                return false;
            }
            EngineTake::Gameplay(simulation) => {
                let start_slot = &mut state.sim_starts[simulation as usize % ENGINE_FRAMES];
                let start = (start_slot.0 == simulation)
                    .then(|| start_slot.1.take())
                    .flatten();
                let Some(start) = start else {
                    state.last_gameplay_present = None;
                    drop(state);
                    UNMATCHED.fetch_add(1, Relaxed);
                    return false;
                };
                let us = now.saturating_duration_since(start).as_micros() as u64;
                let previous = match state.last_gameplay_present {
                    Some((prior, _)) if prior < title => state.last_gameplay_present.replace((title, now)),
                    None => {
                        state.last_gameplay_present = Some((title, now));
                        None
                    }
                    Some(_) => None,
                };
                let dt = previous.and_then(|(prior_token, prior_time)| {
                    (prior_token.checked_add(1) == Some(title)).then(|| {
                        now.saturating_duration_since(prior_time).as_micros() as u64
                    })
                });
                (us, dt, true)
            }
        }
    };
    if is_gameplay {
        LATENCY.record(us);
        if let Some(dt) = dt.filter(|&dt| dt != 0) {
            GAMEPLAY.record(dt);
            if dt > 100_000 {
                GAMEPLAY_LONG.fetch_add(1, Relaxed);
            }
            if dt >= 150_000 {
                GAMEPLAY_SEVERE.fetch_add(1, Relaxed);
            }
            if dt > 250_000 {
                GAMEPLAY_OVER250.fetch_add(1, Relaxed);
            }
        }
        GAMEPLAY_PRESENTS.fetch_add(1, Relaxed);
        GAMEPLAY_ACTIVE.store(true, Relaxed);
    }
    is_gameplay
}

/// [`Latency::summary`] of the session so far.
pub(crate) fn latency() -> [u64; 3] {
    LATENCY.summary()
}

pub(crate) fn coverage() -> [u64; 7] {
    [
        LATENCY.count.load(Relaxed),
        SIMULATIONS.load(Relaxed),
        PRESENT_ATTEMPTS.load(Relaxed),
        PRESENT_FAILURES.load(Relaxed),
        UNMATCHED.load(Relaxed),
        POST_OVERFLOW.load(Relaxed),
        NON_GAMEPLAY.load(Relaxed),
    ]
}

/// Interval-based gameplay FPS in milli-FPS, with inverse frame-time
/// quantiles as in the existing low-FPS report, plus severe and >250ms counts.
pub(crate) fn gameplay() -> [u64; 8] {
    let frames = GAMEPLAY.count.load(std::sync::atomic::Ordering::Acquire);
    let total = GAMEPLAY.sum_us.load(Relaxed);
    if frames == 0 || total == 0 {
        return [0; 8];
    }
    let inverse = |us: u64| 1_000_000_000 / us.max(1);
    let slowest = |denominator: u64| {
        let rank = frames - frames.div_ceil(denominator) + 1;
        let mut seen = 0;
        let most = GAMEPLAY.most_us.load(Relaxed);
        let at = GAMEPLAY.buckets.iter().position(|b| {
            seen += b.load(Relaxed);
            seen >= rank
        });
        inverse(at.filter(|&at| at < LATENCY_BUCKETS - 1).map_or(most, |at| Latency::top(at).min(most)))
    };
    [
        frames,
        frames.saturating_mul(1_000_000_000) / total,
        slowest(2),
        slowest(100),
        slowest(1000),
        GAMEPLAY_LONG.load(Relaxed),
        GAMEPLAY_SEVERE.load(Relaxed),
        GAMEPLAY_OVER250.load(Relaxed),
    ]
}

fn mark(api: Backend, frame: u64, kind: Kind) {
    // Preserve the driver's marker-based recent metric for the existing
    // frame-generation controller, separately from engine observation.
    let at = frame as usize % 16;
    match kind {
        Kind::SimulationStart => {
            VENDOR_STARTS.lock().unwrap_or_else(PoisonError::into_inner)[at] = (frame, Some(Instant::now()));
        }
        Kind::PresentEnd => {
            let mut starts = VENDOR_STARTS.lock().unwrap_or_else(PoisonError::into_inner);
            if starts[at].0 == frame && let Some(start) = starts[at].1.take() {
                recent_note(start.elapsed().as_micros() as u64);
            }
        }
        _ => {}
    }
    let given = match api {
        Backend::Streamline => crate::streamline::marker(kind as u32, frame),
        Backend::Nvapi(api) => {
            let mut marker = Marker { version: version::<Marker>(), frame, kind: kind as u32, reserved0: 0, reserved: [0; 56] };
            // SAFETY: the host device and a structure of the version it names.
            unsafe { (api.marker)(api.device as *mut c_void, &mut marker) == 0 }
        }
    };
    if !given {
        REFUSED.fetch_add(1, Relaxed);
    }
}

/// The title's update thread is about to run a game tick: the driver's
/// sleep, then the simulation of a new frame begins.
pub fn tick_begin() {
    let api = api();
    // Numbered first: Streamline's sleep is for the frame about to begin.
    let frame = number();
    if let Some(api) = api {
        let _zone = larp_tracy::zone!("Reflex: the driver's sleep before the game tick");
        let before = Instant::now();
        let slept_ok = match api {
            Backend::Streamline => crate::streamline::reflex_sleep(frame),
            // SAFETY: the host device.
            Backend::Nvapi(api) => unsafe { (api.sleep)(api.device as *mut c_void) == 0 },
        };
        if !slept_ok {
            REFUSED.fetch_add(1, Relaxed);
        }
        let slept = before.elapsed().as_micros() as u64;
        crate::host::note_hitch_us(crate::host::HITCH_REFLEX, slept);
        SLEEPS.fetch_add(1, Relaxed);
        SLEPT_US.fetch_add(slept, Relaxed);
        LONGEST_US.fetch_max(slept, Relaxed);
    }
    TICK.store(frame, Relaxed);
    sim_started(frame);
    if let Some(api) = api {
        mark(api, frame, Kind::SimulationStart);
    }
}

/// The game tick [`tick_begin`] opened has returned.
pub fn tick_end() {
    let frame = TICK.swap(0, Relaxed);
    if frame != 0
        && let Some(api) = api()
    {
        mark(api, frame, Kind::SimulationEnd);
    }
}

/// The update thread flips the frame heaps: the tick it is in has a frame
/// for the render thread. Outside a tick (the title's start and end) and at
/// a tick's second flip, nothing.
pub fn frame_built() {
    let frame = TICK.load(Relaxed);
    if frame != 0 {
        if FLIPPED.swap(frame, Relaxed) != frame && BUILT.swap(frame, Relaxed) != 0 {
            NOT_BEGUN.fetch_add(1, Relaxed);
        }
    }
}

/// The render thread posts a frame's token item, with the token the frame's
/// record has: 0 for a new frame, whose item the submit thread runs as the
/// origin event. A record that has its token is shown again with no origin
/// event; its present takes a number of its own.
pub fn frame_posted(token: u64) {
    let built = BUILT.swap(0, Relaxed);
    if token != 0 {
        NOT_BEGUN.fetch_add(u64::from(built != 0), Relaxed);
        return;
    }
    let frame = if built != 0 { (built, true) } else { (number(), false) };
    let mut submitting = submitting();
    submitting.posted.push_back(frame);
    while submitting.posted.len() > POSTED {
        submitting.posted.pop_front();
        NOT_RUN.fetch_add(1, Relaxed);
        POST_OVERFLOW.fetch_add(1, Relaxed);
        submitting.ambiguous = true;
    }
}

/// The title's submit thread begins a frame at the origin event: the oldest
/// posted one, or with none posted one of its own.
pub(crate) fn submit_begin(title: u64) {
    let frame = {
        let mut submitting = submitting();
        let frame = submitting.posted.pop_front().unwrap_or_else(|| (number(), false));
        submitting.current = Some(frame);
        submitting.bind_engine(title, frame);
        frame.0
    };
    if let Some(api) = api() {
        mark(api, frame, Kind::SubmitStart);
    }
}

/// Monotonic floor of presented frame tokens so Reflex + Streamline never see
/// an out-of-order frame number (`Out of order frame - will skip the present`).
static LAST_PRESENTED: AtomicU64 = AtomicU64::new(0);

/// Ensures every presented frame token is strictly greater than `last_presented`.
fn monotonic_present_frame(candidate: u64, last_presented: u64, alloc: impl FnOnce() -> u64) -> u64 {
    if candidate > last_presented {
        candidate
    } else {
        alloc().max(last_presented.saturating_add(1))
    }
}

/// The title presents: the frame its submission ends and its present
/// begins with, for [`present_end`]; 0 without the mode.
pub(crate) fn present_begin() -> u64 {
    let Some(api) = api() else { return 0 };
    let (candidate, ticked) = submitting().current.take().unwrap_or_else(|| (number(), false));
    let prev = LAST_PRESENTED.load(Relaxed);
    let frame = monotonic_present_frame(candidate, prev, number);
    LAST_PRESENTED.fetch_max(frame, Relaxed);
    if ticked && frame == candidate { &OF_A_TICK } else { &OF_THEIR_OWN }.fetch_add(1, Relaxed);
    mark(api, frame, Kind::SubmitEnd);
    mark(api, frame, Kind::PresentStart);
    PRESENTING.store(frame, Relaxed);
    frame
}

/// The present [`present_begin`] opened has been made.
pub(crate) fn present_end(frame: u64) {
    PRESENTING.store(0, Relaxed);
    if frame != 0
        && let Some(api) = api()
    {
        mark(api, frame, Kind::PresentEnd);
    }
}

/// The log's line of what was counted since the last, while the mode is on.
pub(crate) fn line() {
    if !ACTIVE.load(Relaxed) {
        return;
    }
    let sleeps = SLEEPS.swap(0, Relaxed);
    let slept = SLEPT_US.swap(0, Relaxed);
    tracing::debug!(
        "Reflex since the last line: {} sleeps before a game tick, {:.1} ms on average, the longest {:.1} ms; presents with a tick's frame number {} and with one of their own {}; built frames the render thread did not begin {} and posted ones the submit thread did not {}; calls refused {}",
        sleeps,
        slept as f64 / 1e3 / sleeps.max(1) as f64,
        LONGEST_US.swap(0, Relaxed) as f64 / 1e3,
        OF_A_TICK.swap(0, Relaxed),
        OF_THEIR_OWN.swap(0, Relaxed),
        NOT_BEGUN.swap(0, Relaxed),
        NOT_RUN.swap(0, Relaxed),
        REFUSED.swap(0, Relaxed),
    );
}

#[cfg(test)]
mod latency_tests {
    use super::{EngineTake, Latency, Submitting, ENGINE_FRAMES};
    use std::time::{Duration, Instant};

    #[test]
    fn engine_tokens_match_once_across_wrap_and_recover_after_a_drained_prefix() {
        let mut s = Submitting::default();
        assert!(!s.bind_engine(1, (10, true)));
        assert!(s.bind_engine(1 + ENGINE_FRAMES as u64, (20, true)));
        assert_eq!(s.take_engine(1, true), EngineTake::Mismatch);
        assert_eq!(s.take_engine(1 + ENGINE_FRAMES as u64, true), EngineTake::Gameplay(20));
        assert_eq!(s.take_engine(1 + ENGINE_FRAMES as u64, true), EngineTake::Duplicate);
        s.ambiguous = true;
        s.posted.push_back((30, true));
        assert!(!s.bind_engine(100, (25, true)));
        assert_eq!(s.take_engine(100, true), EngineTake::Ambiguous);
        assert!(s.ambiguous);
        s.posted.pop_front();
        assert!(!s.bind_engine(101, (30, true)));
        assert_eq!(s.take_engine(101, false), EngineTake::Ambiguous);
        assert!(s.ambiguous);
        assert_eq!(s.take_engine(101, true), EngineTake::Duplicate);
        assert!(!s.ambiguous);
        assert!(!s.bind_engine(102, (40, true)));
        assert!(s.is_gameplay_origin(102));
        assert_eq!(s.take_engine(102, true), EngineTake::Gameplay(40));
        assert!(!s.is_gameplay_origin(102));
    }

    #[test]
    fn non_gameplay_duplicate_and_non_consecutive_tokens_are_separated() {
        let mut s = Submitting::default();
        let t0 = Instant::now();
        s.sim_starts[10 % ENGINE_FRAMES] = (10, Some(t0));
        s.bind_engine(10, (10, true));
        assert_eq!(s.take_engine(10, true), EngineTake::Gameplay(10));
        s.last_gameplay_present = Some((10, t0 + Duration::from_millis(16)));

        // Non-gameplay frame (menu/loading) must be distinct from unmatched and break the interval.
        s.bind_engine(11, (0, false));
        assert!(!s.is_gameplay_origin(11));
        assert_eq!(s.take_engine(11, true), EngineTake::NonGameplay);
        assert_eq!(s.take_engine(11, true), EngineTake::Duplicate);

        // Non-consecutive gameplay token (10 -> 12) must not manufacture an interval.
        s.sim_starts[12 % ENGINE_FRAMES] = (12, Some(t0 + Duration::from_millis(50)));
        s.bind_engine(12, (12, true));
        assert_eq!(s.take_engine(12, true), EngineTake::Gameplay(12));
        assert_eq!(s.take_engine(12, true), EngineTake::Duplicate);
        assert_eq!(s.take_engine(0, true), EngineTake::Mismatch);

        // Wrapped sim_starts slot must not match a stale simulation id.
        let mut wrapped = Submitting::default();
        wrapped.sim_starts[5 % ENGINE_FRAMES] = (5 + ENGINE_FRAMES as u64, Some(t0));
        wrapped.bind_engine(5, (5, true));
        assert_eq!(wrapped.take_engine(5, true), EngineTake::Gameplay(5));
        let slot = &mut wrapped.sim_starts[5 % ENGINE_FRAMES];
        assert_ne!(slot.0, 5);
    }

    #[test]
    fn latency_says_its_average_99th_percentile_and_longest() {
        let l = Latency::new();
        assert_eq!(l.summary(), [0, 0, 0]);
        // 990 frames of 20 ms and 10 of 80 ms: the 99th is still 20 ms (the
        // top of its quarter-millisecond bucket), the longest 80 ms.
        for _ in 0..990 {
            l.record(20_000);
        }
        for _ in 0..10 {
            l.record(80_000);
        }
        assert_eq!(l.summary(), [20_600, 20_250, 80_000]);
        // Eleven slow ones out of 1,001 move it.
        l.record(80_000);
        assert_eq!(l.summary()[1], 80_000);
        // A session with 2% of its frames past a quarter second (hitches)
        // and one of 1.4 s: the 99th percentile is the top of its 10 ms
        // bucket, not the longest (v2.2.0 said 1,386 ms for both).
        let hitchy = Latency::new();
        for _ in 0..980 {
            hitchy.record(120_000);
        }
        for _ in 0..19 {
            hitchy.record(400_000 + 1_000);
        }
        hitchy.record(1_386_000);
        assert_eq!(hitchy.summary()[1], 410_000);
        assert_eq!(hitchy.summary()[2], 1_386_000);
        // Every bucket's top is above what it holds, and the buckets meet.
        for us in [0, 249, 250, 249_999, 250_000, 259_999, 260_000, 3_999_999] {
            let at = Latency::bucket(us);
            assert!(Latency::top(at) > us, "{us}");
            assert!(at == 0 || Latency::top(at - 1) <= us, "{us}");
        }
        assert_eq!(Latency::bucket(4_000_000), super::LATENCY_BUCKETS - 1);
        // Longer than the last bucket: counted there, the longest kept.
        let long = Latency::new();
        long.record(u64::MAX / 2);
        assert_eq!(long.summary(), [u64::MAX / 2, u64::MAX / 2, u64::MAX / 2]);
    }
}

/// The latency of the frames lately: a moving average (each frame an
/// eighth) of simulation start to present end, in microseconds; 0 until a
/// frame was measured. Frame generation "auto" reads it ([`recent_us`]).
/// Cost: one load and one store a frame.
static RECENT_US: AtomicU64 = AtomicU64::new(0);

fn recent_note(us: u64) {
    let us = us.min(1_000_000);
    let before = RECENT_US.load(Relaxed);
    RECENT_US.store(if before == 0 { us } else { before - before / 8 + us / 8 }, Relaxed);
}

/// [`RECENT_US`]: the frames' latency lately (0: none measured, as with
/// Reflex markers off).
pub(crate) fn recent_us() -> u64 {
    RECENT_US.load(Relaxed)
}

#[cfg(test)]
mod tests {
    use super::monotonic_present_frame;

    #[test]
    fn present_frame_tokens_never_go_backwards_or_repeat() {
        let mut seq = 102u64;
        let mut next = || {
            seq += 1;
            seq
        };
        // Normal increasing frame is preserved as-is.
        assert_eq!(monotonic_present_frame(103, 102, &mut next), 103);
        // Stale posted frame (100 < 103) allocates a strictly newer token.
        assert_eq!(monotonic_present_frame(100, 103, &mut next), 104);
        // Duplicate frame (104 == 104) also advances strictly past 104.
        assert_eq!(monotonic_present_frame(104, 104, &mut next), 105);
        // Zero token advances safely past last_presented.
        assert_eq!(monotonic_present_frame(0, 105, &mut next), 106);
    }
}
