//! Frame pacing: the title sets a frame interval and waits for each frame
//! to begin. Ours is a clock started by the first interval set, ticking
//! once per interval; the token is the frame number. Each event kind
//! (origin, vblank, flip) happens once per tick, so two waits for the same
//! kind never end on the same tick: the title polls the origin
//! with "token on time-out" (starting its next frame at once) and is paced
//! by a blocking wait for the flip before each present.
//!
//! shortcut: event offsets are ignored (every event is at the tick); tie
//! the clock to presentation if a title paces by them.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crate::object::{HRESULT, S_FALSE, S_OK, This};

/// What a wait returns when its time is up first.
const TIMEOUT: HRESULT = S_FALSE;
/// The frame-origin event: the one that starts frames and makes tokens.
const ORIGIN: u32 = 0;
/// Make the frame's token even if the wait times out (the title starts the
/// frame early).
const TOKEN_ON_TIMEOUT: u32 = 2;
const SIXTIETH: Duration = Duration::from_micros(16_667);
const THIRTIETH_US: u64 = 33_333;
/// Final spin-wait margin before a frame-wait deadline (`1.5 ms`), absorbing
/// Windows `sleep()` timer overshoot (~0.5–1.5 ms) for smooth 30/40/60 FPS cap
/// frame pacing.
const SPIN_MARGIN: Duration = Duration::from_micros(1500);

/// Splits a wait duration into `(coarse_sleep, spin_tail)`: sleeps up to
/// [`SPIN_MARGIN`] before the deadline and spins the remaining tail.
fn sleep_spin_split(wait: Duration) -> (Duration, Duration) {
    if wait.is_zero() {
        return (Duration::ZERO, Duration::ZERO);
    }
    if wait > SPIN_MARGIN {
        (wait - SPIN_MARGIN, SPIN_MARGIN)
    } else {
        (Duration::ZERO, wait)
    }
}

/// Hybrid sleep + `SPIN_MARGIN` spin tail wait; returns immediately when
/// `wait` is zero.
fn sleep_then_spin(wait: Duration) {
    if wait.is_zero() {
        return;
    }
    let Some(deadline) = Instant::now().checked_add(wait) else {
        return;
    };
    let (coarse, _) = sleep_spin_split(wait);
    if !coarse.is_zero() {
        std::thread::sleep(coarse);
    }
    while Instant::now() < deadline {
        std::hint::spin_loop();
    }
}

struct Clock {
    start: Instant,
    interval: Duration,
    /// The tick number at `start` (ticks go on across interval changes).
    first: u64,
}

static CLOCK: Mutex<Option<Clock>> = Mutex::new(None);
static FRAME: AtomicU64 = AtomicU64::new(0);
/// Persistent `frame_rate` override from `settings.ini`, `DAIRI_FRAME_RATE` /
/// `LARP_FRAME_RATE`, or the F10 menu (#219 / #1023): while non-zero, shields
/// the pacing clock against the title's boot/reset `SetFrameIntervalX` calls
/// (which default to stock 30/60 Hz and otherwise wipe custom caps like 40 FPS).
/// Cleared to `0` when the user switches back to Game Default (`None`), which
/// restores [`TITLE_ASKED_US`].
static PERSISTENT_FPS_US: AtomicU64 = AtomicU64::new(0);
/// Last frame interval explicitly requested by the title via `SetFrameIntervalX`.
static TITLE_ASKED_US: AtomicU64 = AtomicU64::new(0);
/// The frame-rate match's cap ([`crate::fpsmatch`]), as an interval in
/// microseconds (0: none): never shorter than the player's.
static MATCH_US: AtomicU64 = AtomicU64::new(0);

/// The cap in force: the player's, or the match's where it is lower.
fn cap_us() -> u64 {
    let persistent = PERSISTENT_FPS_US.load(Ordering::Acquire);
    match MATCH_US.load(Ordering::Acquire) {
        0 => persistent,
        matched => matched.max(persistent),
    }
}

/// The frame rate the match may rise to: the player's cap, else the
/// title's own interval (a sixtieth before it asks one).
pub(crate) fn ceiling_fps() -> u32 {
    let us = match PERSISTENT_FPS_US.load(Ordering::Acquire) {
        0 => match TITLE_ASKED_US.load(Ordering::Relaxed) {
            0 => SIXTIETH.as_micros() as u64,
            asked => asked,
        },
        persistent => persistent,
    };
    (1_000_000 / us.max(1)) as u32
}

/// The frame-rate match sets its cap (`None`: clears it); the clock is set
/// where its interval changes.
pub(crate) fn match_cap(fps: Option<u32>) {
    let us = fps.filter(|&f| f > 0).map_or(0, |f| (1_000_000u64 + u64::from(f) / 2) / u64::from(f));
    MATCH_US.store(us, Ordering::Release);
    let title_us = match TITLE_ASKED_US.load(Ordering::Relaxed) {
        0 => SIXTIETH.as_micros() as u64,
        t => t,
    };
    let interval = interval_for(title_us, cap_us(), check_unstick_state().0);
    if interval != clock_interval() {
        set_clock_interval(interval);
    }
}

#[derive(Clone, Copy)]
enum MissionUnstickMode {
    Off,
    Continuous,
    Burst(Instant),
}

static UNSTICK: Mutex<MissionUnstickMode> = Mutex::new(MissionUnstickMode::Off);

fn restored_interval() -> Duration {
    let persistent = cap_us();
    if persistent != 0 {
        return Duration::from_micros(persistent);
    }
    let asked = TITLE_ASKED_US.load(Ordering::Relaxed);
    if asked != 0 {
        return Duration::from_micros(asked);
    }
    SIXTIETH
}

fn sync_unstick_overlay(active: bool, remaining_secs: u32) {
    crate::overlay::perf::set_unstick_30fps(active, remaining_secs);
}

fn check_unstick_state() -> (bool, u32) {
    let mut mode = UNSTICK.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    match *mode {
        MissionUnstickMode::Off => (false, 0),
        MissionUnstickMode::Continuous => (true, 0),
        MissionUnstickMode::Burst(until) => {
            if now >= until {
                *mode = MissionUnstickMode::Off;
                drop(mode);
                sync_unstick_overlay(false, 0);
                set_clock_interval(restored_interval());
                tracing::info!("mission unstick: 30 FPS burst finished; restored FPS cap");
                (false, 0)
            } else {
                let rem = (until.saturating_duration_since(now).as_secs() + 1).min(99) as u32;
                (true, rem)
            }
        }
    }
}

/// Toggles continuous 30 FPS (`33.333 ms`) script-tick unstick mode (`Ctrl+Shift+F10`
/// or `F10 -> Quick`). Returns the new active state.
pub fn toggle_mission_unstick() -> bool {
    let active = {
        let mut mode = UNSTICK.lock().unwrap_or_else(|e| e.into_inner());
        let next = match *mode {
            MissionUnstickMode::Off => MissionUnstickMode::Continuous,
            MissionUnstickMode::Continuous | MissionUnstickMode::Burst(_) => MissionUnstickMode::Off,
        };
        *mode = next;
        matches!(next, MissionUnstickMode::Continuous)
    };
    sync_unstick_overlay(active, 0);
    if active {
        set_clock_interval(Duration::from_micros(THIRTIETH_US));
        tracing::info!("mission unstick: 30 FPS script-tick mode ENABLED");
    } else {
        set_clock_interval(restored_interval());
        tracing::info!("mission unstick: 30 FPS script-tick mode DISABLED");
    }
    active
}

/// Temporarily locks frame intervals to 30 FPS (`33.333 ms`) for `secs` seconds
/// so 30 Hz-locked mission scripts/triggers advance cleanly without restarting.
pub fn trigger_mission_unstick_burst(secs: u64) {
    let secs = secs.clamp(1, 120);
    let until = Instant::now() + Duration::from_secs(secs);
    {
        let mut mode = UNSTICK.lock().unwrap_or_else(|e| e.into_inner());
        *mode = MissionUnstickMode::Burst(until);
    }
    sync_unstick_overlay(true, secs as u32);
    set_clock_interval(Duration::from_micros(THIRTIETH_US));
    tracing::info!(secs, "mission unstick: activated 30 FPS script-tick burst");
}

/// Snapshot of `(active, burst_remaining_secs)` for F9 HUD and `F10 -> Quick`.
pub fn mission_unstick_snapshot() -> (bool, u32) {
    let (active, rem) = check_unstick_state();
    sync_unstick_overlay(active, rem);
    (active, rem)
}

/// Applies a persistent `frame_rate` cap from startup settings or F10 immediately
/// and holds it across title `SetFrameIntervalX` boot/reset calls (#219 / #1023).
/// Passing `None` restores the title's own interval.
pub fn apply_live_fps(fps: Option<u32>) {
    let Some(fps) = fps.filter(|&f| f > 0) else {
        PERSISTENT_FPS_US.store(0, Ordering::Release);
        let asked = TITLE_ASKED_US.load(Ordering::Relaxed);
        if asked != 0 {
            set_clock_interval(Duration::from_micros(asked));
        }
        return;
    };
    let us = (1_000_000u64 + u64::from(fps) / 2) / u64::from(fps);
    PERSISTENT_FPS_US.store(us, Ordering::Release);
    let interval = Duration::from_micros(us);
    tracing::info!(fps, ?interval, "frame interval: applied persistent frame_rate setting");
    set_clock_interval(interval);
}

fn set_clock_interval(interval: Duration) {
    // A new interval starts from now, after the last tick handed out.
    let first = LAST
        .iter()
        .map(|t| t.load(Ordering::Relaxed))
        .max()
        .unwrap_or(0);
    *clock() = Some(Clock {
        start: Instant::now(),
        interval,
        first,
    });
}

fn effective_interval_us(asked_us: u32) -> Duration {
    let title_us = match asked_us {
        0 => SIXTIETH.as_micros() as u64,
        us => u64::from(us),
    };
    TITLE_ASKED_US.store(title_us, Ordering::Relaxed);
    interval_for(title_us, cap_us(), check_unstick_state().0)
}

/// The clock's interval for the title's own `title_us`, the persistent cap
/// `cap_us` (0: none) and whether the mission unstick holds 30 FPS.
fn interval_for(title_us: u64, cap_us: u64, unstick: bool) -> Duration {
    if unstick {
        return Duration::from_micros(THIRTIETH_US);
    }
    if cap_us != 0 {
        return Duration::from_micros(cap_us);
    }
    Duration::from_micros(title_us)
}

/// Times a title's interval crossed a cap set at the same moment
/// ([`set_interval`]) and the cap was set again.
static CAP_SET_AGAIN: AtomicU64 = AtomicU64::new(0);

/// After [`set_interval`] set `set`: the interval to set again when a cap
/// set (or cleared) between its read of the cap and its own set left the
/// clock at the old one; `None` when `set` is still what the cap says.
/// [`apply_live_fps`] stores the cap before it sets the clock, so a cap
/// stored after this read is set after `set` by its own call.
fn crossed(set: Duration, title_us: u64, cap_us: u64, unstick: bool) -> Option<Duration> {
    let now = interval_for(title_us, cap_us, unstick);
    (now != set).then_some(now)
}

fn clock() -> std::sync::MutexGuard<'static, Option<Clock>> {
    CLOCK.lock().unwrap_or_else(|e| e.into_inner())
}

/// Device method: a frame every `length` microseconds. The period is how
/// many intervals a frame may take to reach the display (pipeline depth),
/// not part of the rate.
pub(crate) extern "system" fn set_interval(
    _: This,
    _output: This,
    length: u32,
    _period: u32,
    _flags: u32,
) -> HRESULT {
    let interval = effective_interval_us(length);
    tracing::info!(?interval, asked_us = length, "frame interval: asked by the title");
    set_clock_interval(interval);
    // The boot race: the settings' cap stored and set between the read
    // above and this set would be left under the title's 60 Hz.
    let title_us = TITLE_ASKED_US.load(Ordering::Relaxed);
    let cap_us = cap_us();
    if let Some(again) = crossed(interval, title_us, cap_us, check_unstick_state().0) {
        set_clock_interval(again);
        let times = CAP_SET_AGAIN.fetch_add(1, Ordering::Relaxed) + 1;
        tracing::info!(
            title = ?interval,
            set = ?again,
            times,
            "frame interval: the cap was set again after a title's interval crossed it"
        );
    }
    S_OK
}

/// The clock's interval now (a sixtieth before the title set one).
fn clock_interval() -> Duration {
    clock().as_ref().map_or(SIXTIETH, |c| c.interval)
}

/// Device method: events are scheduled at every tick.
pub(crate) extern "system" fn schedule(
    _: This,
    _kind: u32,
    _offset: u32,
    _list: *const u8,
    _flags: u32,
) -> HRESULT {
    S_OK
}

/// Frames begun so far (frame waits that ended).
pub fn current() -> u64 {
    FRAME.load(Ordering::Relaxed)
}

/// Per event kind (origin, vblank, flip and later kinds): the last tick a
/// wait for it ended on.
static LAST: [AtomicU64; 3] = [const { AtomicU64::new(0) }; 3];

fn last(kind: u32) -> &'static AtomicU64 {
    &LAST[(kind as usize).min(LAST.len() - 1)]
}

/// The next tick after now and after the last one a wait for `kind` ended
/// on (an event happens once per tick: a wait woken a little early must not
/// let the next one end on the same tick), and how long until it.
fn next_tick(kind: u32) -> (u64, Duration) {
    let mut clock = clock();
    let c = clock.get_or_insert_with(|| Clock {
        start: Instant::now(),
        interval: SIXTIETH,
        first: 0,
    });
    let elapsed = c.start.elapsed().as_nanos();
    let interval = c.interval.as_nanos().max(1);
    let tick =
        (c.first + (elapsed / interval + 1) as u64).max(last(kind).load(Ordering::Relaxed) + 1);
    let at = u128::from(tick - c.first) * interval;
    (
        tick,
        Duration::from_nanos(at.saturating_sub(elapsed) as u64),
    )
}

/// Device method: blocks until the next tick (or the time-out); an origin
/// wait then hands out the new frame's token. Other events keep the token
/// the title passes. Ticks are absolute (start plus whole intervals), so
/// lateness never accumulates.
pub(crate) extern "system" fn wait(
    _: This,
    kind: u32,
    timeout_ms: u32,
    _list: *const u8,
    flags: u32,
    token: *mut u64,
) -> HRESULT {
    larp_tracy::title_thread_name("title: waits for frame events");
    let _zones = crate::submitzones::enter(crate::submitzones::Place::FrameWait);
    let origin = kind == ORIGIN;
    let (mut tick, mut wait) = next_tick(kind);
    let limit = Duration::from_millis(u64::from(timeout_ms));
    // A poll: its time is up before the clock's next tick can come.
    let _timed = crate::framewaits::call(if limit < clock_interval() {
        crate::framewaits::Call::EventPoll
    } else {
        crate::framewaits::Call::EventWait
    });
    // A blocking wait for an event that has happened since the last wait
    // for it ended (a frame took longer than a tick) ends at once, on the
    // tick that passed: sleeping on to the next one cost 17 ms of every
    // 730 ms frame (one run: "2.0 frame waits sleeping 16.8 ms"). Polls (a
    // time-out shorter than a tick) answer as before.
    if limit >= wait
        && tick > last(kind).load(Ordering::Relaxed) + 1
    {
        tick -= 1;
        wait = Duration::ZERO;
    }
    let wait_us = wait.min(limit).as_micros() as u64;
    crate::framewaits::slept(wait_us);
    crate::host::note_hitch_us(crate::host::HITCH_FRAME_WAIT, wait_us);
    let hr = if wait > limit {
        sleep_then_spin(limit);
        TIMEOUT
    } else {
        sleep_then_spin(wait);
        last(kind).fetch_max(tick, Ordering::Relaxed);
        S_OK
    };
    #[cfg(feature = "diagnostics")]
    {
        use crate::copystat::{C, add};
        add(C::PaceWaits, 1);
        add(C::PaceUs, wait.min(limit).as_micros() as u64);
    }
    // A frame begun on a time-out takes no tick: its flip still does.
    if origin && (hr == S_OK || flags & TOKEN_ON_TIMEOUT != 0) {
        let (unstick_on, unstick_rem) = check_unstick_state();
        if unstick_on {
            sync_unstick_overlay(true, unstick_rem);
        }
        // Tokens count frames (consecutive), not ticks.
        let frame = FRAME.fetch_add(1, Ordering::Relaxed) + 1;
        // The title's frame as it begins one: the origin event's new token.
        larp_tracy::frame_mark_named!("title frame (origin event)");
        crate::host::tick();
        crate::cardmem::pressure_tick(frame);
        crate::stall::start();
        crate::reflex::submit_begin(frame);
        if !token.is_null() {
            // SAFETY: checked non-null; the title passes its token.
            unsafe { token.write(frame) };
        }
    }
    #[cfg(feature = "diagnostics")]
    tracing::trace!(
        kind,
        timeout_ms,
        flags,
        hr,
        tick,
        wait_us = wait.as_micros() as u64,
        frame = current(),
        "frame wait: returned"
    );
    hr
}

/// Device method: no statistics are kept, so none are returned.
pub(crate) extern "system" fn statistics(
    _: This,
    _token: u64,
    _kinds: u32,
    count: *mut u32,
    _out: *mut u8,
) -> HRESULT {
    if !count.is_null() {
        // SAFETY: checked non-null.
        unsafe { count.write(0) };
    }
    S_OK
}

#[cfg(test)]
mod tests {
    use super::*;

    static FRAME_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn sleep_spin_split_keeps_zero_overhead_and_caps_spin_tail_at_1500us() {
        assert_eq!(sleep_spin_split(Duration::ZERO), (Duration::ZERO, Duration::ZERO));
        assert_eq!(
            sleep_spin_split(Duration::from_micros(500)),
            (Duration::ZERO, Duration::from_micros(500))
        );
        assert_eq!(
            sleep_spin_split(Duration::from_micros(1500)),
            (Duration::ZERO, Duration::from_micros(1500))
        );
        assert_eq!(
            sleep_spin_split(Duration::from_micros(1501)),
            (Duration::from_micros(1), Duration::from_micros(1500))
        );
        assert_eq!(
            sleep_spin_split(SIXTIETH),
            (Duration::from_micros(16_667 - 1500), Duration::from_micros(1500))
        );

        let t0 = Instant::now();
        sleep_then_spin(Duration::ZERO);
        assert!(t0.elapsed() < Duration::from_millis(5));

        sleep_then_spin(Duration::MAX);
    }

    #[test]
    fn persistent_fps_cap_survives_boot_and_reset_set_interval_until_cleared() {
        let _guard = FRAME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let saved_frame = FRAME.load(Ordering::Relaxed);
        FRAME.store(0, Ordering::Relaxed);

        // Boot with frame_rate = 40 (25,000 us): title's stock 60 Hz or 0 SetFrameIntervalX must not override it (#1023).
        apply_live_fps(Some(40));
        assert_eq!(effective_interval_us(16_667), Duration::from_micros(25_000));
        assert_eq!(effective_interval_us(0), Duration::from_micros(25_000));
        // Still holds thousands of frames later across cutscenes / resets.
        FRAME.store(5_000, Ordering::Relaxed);
        assert_eq!(effective_interval_us(16_667), Duration::from_micros(25_000));
        // Live 40 -> 30 change applies immediately.
        apply_live_fps(Some(30));
        assert_eq!(effective_interval_us(16_667), Duration::from_micros(33_333));
        // Clearing back to Game Default restores the title's SetFrameIntervalX.
        apply_live_fps(None);
        assert_eq!(effective_interval_us(16_667), Duration::from_micros(16_667));
        assert_eq!(effective_interval_us(33_333), Duration::from_micros(33_333));

        FRAME.store(saved_frame, Ordering::Relaxed);
    }

    #[test]
    fn a_cap_stored_while_the_title_sets_its_interval_is_set_again() {
        // The title read no cap (60 Hz) and set it; the cap (40) was stored
        // and set in between: set again.
        assert_eq!(
            crossed(Duration::from_micros(16_667), 16_667, 25_000, false),
            Some(Duration::from_micros(25_000))
        );
        // The cap cleared in between: the title's own interval again.
        assert_eq!(
            crossed(Duration::from_micros(25_000), 16_667, 0, false),
            Some(Duration::from_micros(16_667))
        );
        // Nothing crossed: nothing set again.
        assert_eq!(crossed(Duration::from_micros(25_000), 16_667, 25_000, false), None);
        assert_eq!(crossed(Duration::from_micros(16_667), 16_667, 0, false), None);
        // The unstick holds 30 FPS whatever the cap.
        assert_eq!(crossed(Duration::from_micros(THIRTIETH_US), 16_667, 25_000, true), None);
    }

    #[test]
    fn mission_unstick_clamps_to_30fps_and_restores_prior_fps_cleanly() {
        let _guard = FRAME_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        *UNSTICK.lock().unwrap_or_else(|e| e.into_inner()) = MissionUnstickMode::Off;
        apply_live_fps(Some(60));
        assert_eq!(effective_interval_us(16_667), Duration::from_micros(16_667));

        assert!(toggle_mission_unstick());
        assert_eq!(effective_interval_us(16_667), Duration::from_micros(33_333));
        assert_eq!(mission_unstick_snapshot(), (true, 0));

        assert!(!toggle_mission_unstick());
        assert_eq!(effective_interval_us(16_667), Duration::from_micros(16_667));
        assert_eq!(mission_unstick_snapshot(), (false, 0));

        trigger_mission_unstick_burst(5);
        let (active, rem) = mission_unstick_snapshot();
        assert!(active);
        assert!(rem >= 4 && rem <= 5);
        assert_eq!(effective_interval_us(16_667), Duration::from_micros(33_333));

        // Simulating elapsed burst restores persistent cap immediately.
        *UNSTICK.lock().unwrap_or_else(|e| e.into_inner()) =
            MissionUnstickMode::Burst(Instant::now() - Duration::from_secs(1));
        assert_eq!(mission_unstick_snapshot(), (false, 0));
        assert_eq!(effective_interval_us(16_667), Duration::from_micros(16_667));

        apply_live_fps(None);
    }
}
