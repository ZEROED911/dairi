//! The pad's way to the title in one line every 5 s ("pad: the last 5 s",
//! every build), and the poll timed to the title's reads (late sampling).
//!
//! The line gives, of the polls in which the joined pad's right stick was
//! read: how far it was pushed (five bins of its reach), how far it moved
//! from one poll to the next against the time between them, how many
//! distinct values its x axis took (a coarse source reads as few), and the
//! time from the poll thread's last read of the host to the title's read
//! of the current reading (poll to use).
//!
//! The title reads the pad once per input update, at a steady rhythm. The
//! poll thread reads the host every [`super::POLL`] (8 ms) and at a reader's
//! wake, so the state the title took was up to 8 ms old. It now also reads
//! the host [`LEAD_US`] before the title's next read is due, learnt from
//! the time between its last reads: the right stick the title turns the
//! camera by is as fresh as a poll can make it, and nothing of the image
//! is changed. The mouse's path is not this one, and what routes the mouse
//! to the stick (`STICK_ROUTED`, `RIGHT_STICK_OVERRIDE`, the minigames)
//! goes on as it did: only when the poll runs changes.
//! `DAIRI_PAD_LATE=0` turns the timed poll off.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use larp_gpu::inputtrace;

use super::{PadState, now};

/// How long before the title's next read is due the poll runs (µs): what a
/// poll takes, with room.
pub(super) const LEAD_US: u64 = 1_000;
/// The reach bins' upper bounds (the last bin is the rest).
const BINS: [f32; 4] = [0.1, 0.3, 0.6, 0.9];
/// Samples kept per measure and line.
const CAP: usize = 4096;
/// The title's read intervals the rhythm is learnt from.
const RHYTHM: usize = 16;
/// Read intervals counted as a rhythm (µs): faster is a second read in one
/// update, slower a pause.
const RHYTHM_FROM: u64 = 2_000;
const RHYTHM_TO: u64 = 100_000;

/// Whether the timed poll is on (`DAIRI_PAD_LATE`, on unless 0, off or false).
pub(super) fn late_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| {
        !std::env::var("DAIRI_PAD_LATE").is_ok_and(|v| {
            let v = v.trim().trim_matches('"');
            v == "0" || v.eq_ignore_ascii_case("off") || v.eq_ignore_ascii_case("false")
        })
    })
}

/// The time between the title's reads, learnt from the last ones.
#[derive(Clone, Copy, Default)]
pub(super) struct Rhythm {
    last: u64,
    intervals: [u32; RHYTHM],
    n: usize,
    at: usize,
}

impl Rhythm {
    /// The title read the current reading at `at` (µs).
    pub(super) fn read(&mut self, at: u64) {
        let since = at.saturating_sub(self.last);
        if self.last != 0 && (RHYTHM_FROM..=RHYTHM_TO).contains(&since) {
            self.intervals[self.at] = since as u32;
            self.at = (self.at + 1) % RHYTHM;
            self.n = (self.n + 1).min(RHYTHM);
        }
        if self.last == 0 || since >= RHYTHM_FROM {
            self.last = at;
        }
    }

    /// The median interval, once there are four.
    pub(super) fn interval(&self) -> Option<u64> {
        if self.n < 4 {
            return None;
        }
        let mut v = self.intervals;
        v[..self.n].sort_unstable();
        Some(u64::from(v[self.n / 2]))
    }

    /// When the title's next read is due after `now`, if it reads at a rhythm
    /// and has read within the last few intervals.
    pub(super) fn next_after(&self, now: u64) -> Option<u64> {
        let interval = self.interval()?;
        let mut due = self.last + interval;
        // A title that stopped reading (a load) has no rhythm.
        if now > self.last + 4 * interval {
            return None;
        }
        while due <= now {
            due += interval;
        }
        Some(due)
    }
}

/// How long the poll thread waits from `now`, its last poll having begun at
/// `began` (µs): until the regular poll, or until [`LEAD_US`] before the
/// title's next read when that comes first and at least `least` after
/// `began`. With whether the wait ends at the timed poll.
pub(super) fn wait_us(now: u64, began: u64, next_read: Option<u64>, poll: u64, least: u64) -> (u64, bool) {
    let regular = began + poll;
    if let Some(due) = next_read {
        let at = due.saturating_sub(LEAD_US).max(began + least);
        if at < regular && at <= due {
            return (at.saturating_sub(now), true);
        }
    }
    (regular.saturating_sub(now), false)
}

#[derive(Default)]
struct Line {
    polls: u64,
    bins: [u64; 5],
    /// The last poll's right stick and time.
    last: Option<(u64, f32, f32)>,
    /// While it moved: the step between polls (1e-4 of full reach), the time
    /// between them (µs), and the rate (1e-3 reach per second).
    steps: Vec<u32>,
    dts: Vec<u32>,
    rates: Vec<u32>,
    /// The x axis's values as a 16-bit source has them.
    xs: BTreeSet<i32>,
    /// Poll to use (µs).
    uses: Vec<u32>,
    timed_polls: u64,
    rhythm: Rhythm,
}

static LINE: Mutex<Line> = Mutex::new(Line {
    polls: 0,
    bins: [0; 5],
    last: None,
    steps: Vec::new(),
    dts: Vec::new(),
    rates: Vec::new(),
    xs: BTreeSet::new(),
    uses: Vec::new(),
    timed_polls: 0,
    rhythm: Rhythm { last: 0, intervals: [0; RHYTHM], n: 0, at: 0 },
});

/// The title's next read, as learnt (µs since start).
static NEXT_READ: AtomicU64 = AtomicU64::new(0);

fn line() -> MutexGuard<'static, Line> {
    LINE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn push(v: &mut Vec<u32>, x: u64) {
    if v.len() < CAP {
        v.push(x.min(u64::from(u32::MAX)) as u32);
    }
}

/// The bin of a reach.
fn bin(reach: f32) -> usize {
    BINS.iter().position(|&b| reach < b).unwrap_or(BINS.len())
}

/// Whether the poll under way is the timed one.
static TIMED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The poll about to run is the timed one.
pub(super) fn timed_poll() {
    TIMED.store(true, Ordering::Relaxed);
}

/// A poll read the host: `pad` the joined pad as the title gets it.
pub(super) fn polled(pad: &PadState) {
    let timed = TIMED.swap(false, Ordering::Relaxed);
    let at = now();
    let mut l = line();
    l.polls += 1;
    l.timed_polls += u64::from(timed);
    let (x, y) = (pad.right_x, pad.right_y);
    let reach = (x * x + y * y).sqrt();
    l.bins[bin(reach)] += 1;
    if reach >= BINS[0] && l.xs.len() < CAP {
        l.xs.insert((x * 32767.0).round() as i32);
    }
    if let Some((then, px, py)) = l.last {
        let step = ((x - px).powi(2) + (y - py).powi(2)).sqrt();
        let dt = at.saturating_sub(then);
        if step > 0.0 && dt > 0 {
            push(&mut l.steps, (step * 1e4) as u64);
            push(&mut l.dts, dt);
            push(&mut l.rates, (f64::from(step) * 1e9 / dt as f64) as u64);
        }
    }
    l.last = Some((at, x, y));
}

// No new reads of title structures on the hub's locked path. A moving
// stick's timestamp follows the actual current reading to the next live
// camera, never a newer poll the title has not seen.
static STICK_POLL: AtomicU64 = AtomicU64::new(0);
static AIM_HELD: AtomicBool = AtomicBool::new(false);
static VEHICLE_HELD: AtomicBool = AtomicBool::new(false);
static FAST_UNTIL: AtomicU64 = AtomicU64::new(0);
static PAD_READ_UNTIL: AtomicU64 = AtomicU64::new(0);
static FAST: LazyLock<bool> =
    LazyLock::new(|| larp_gpu::enabled_by_default("DAIRI_PAD_FAST"));

/// The title read the pad's current reading.
pub(super) fn used(pad: &PadState, polled_at: u64) {
    let at = now();
    if *FAST {
        PAD_READ_UNTIL.store(at.saturating_add(125_000), Ordering::Relaxed);
    }
    if inputtrace::aim_enabled() {
        // Hysteresis on the joined trigger. The camera checks the context,
        // since brakes, map zoom and aim share this input.
        if pad.left_trigger > 0.25 {
            AIM_HELD.store(true, Ordering::Release);
        } else if pad.left_trigger < 0.15 {
            AIM_HELD.store(false, Ordering::Release);
        }
    }
    if inputtrace::pad_enabled() || *FAST {
        let moving = pad.right_x.abs().max(pad.right_y.abs()) > 0.1;
        STICK_POLL.store(if moving { polled_at } else { 0 }, Ordering::Release);
        if !moving {
            FAST_UNTIL.store(0, Ordering::Relaxed);
        }
    }

    let mut l = line();
    if polled_at != 0 {
        push(&mut l.uses, at.saturating_sub(polled_at));
    }
    l.rhythm.read(at);
    NEXT_READ.store(l.rhythm.next_after(at).unwrap_or(0), Ordering::Relaxed);
}

/// The title's next read as learnt, for the poll thread (µs since start).
pub(super) fn next_read() -> Option<u64> {
    if !late_on() {
        return None;
    }
    let next = NEXT_READ.load(Ordering::Relaxed);
    (next != 0).then_some(next)
}

/// The title's native drive-by action, independent of LT (brake).
pub(crate) fn vehicle_aim(active: bool) {
    if inputtrace::aim_enabled() {
        VEHICLE_HELD.store(active, Ordering::Release);
    }
}

fn entering_aim(held: bool, vehicle: bool, playing: bool, on_foot: impl FnOnce() -> bool) -> bool {
    playing && (vehicle || (held && on_foot()))
}

/// At an unlocked camera update, before consuming any mouse counts. There
/// is no second stick injection here. The title still applies its own
/// deadzone, acceleration, inversion and response curve exactly once.
pub(crate) fn live_camera() {
    static WAS_HELD: AtomicBool = AtomicBool::new(false);
    let held = AIM_HELD.load(Ordering::Acquire);
    let vehicle = VEHICLE_HELD.load(Ordering::Acquire);
    let down = held || vehicle;
    let rising = !WAS_HELD.swap(down, Ordering::Relaxed) && down;
    let polled_at = STICK_POLL.swap(0, Ordering::AcqRel);
    if !rising && polled_at == 0 {
        return;
    }
    let at = now();
    let playing = !super::f10_open()
        && crate::mouselook::menu_or_paused().is_none()
        && !crate::mouselook::radial_wheel_active();
    if rising && entering_aim(held, vehicle, playing, || {
        matches!(crate::vehicle::seat(), crate::vehicle::Seat::None | crate::vehicle::Seat::Passenger)
    }) {
        inputtrace::aim_start();
    }
    if playing && polled_at != 0 {
        inputtrace::pad_camera(at.saturating_sub(polled_at));
        if *FAST {
            // A short lease prevents a paused camera keeping the input
            // thread at high rate. Renew only while the stick is moving.
            FAST_UNTIL.store(at.saturating_add(125_000), Ordering::Relaxed);
        }
    } else {
        FAST_UNTIL.store(0, Ordering::Relaxed);
    }
}

fn high_rate(at: u64, until: u64, in_menu: impl FnOnce() -> bool) -> bool {
    at < until && !in_menu()
}

pub(super) fn poll_period(at: u64, normal: Duration, least: Duration) -> u64 {
    let until = FAST_UNTIL.load(Ordering::Relaxed).max(PAD_READ_UNTIL.load(Ordering::Relaxed));
    if high_rate(at, until, || {
        super::f10_open() || crate::mouselook::menu_or_paused().is_some()
    }) {
        inputtrace::fast_poll();
        least.as_micros() as u64
    } else {
        normal.as_micros() as u64
    }
}

/// The median and 99th of `v`, sorted in place.
fn p50_p99(v: &mut [u32]) -> (u32, u32) {
    if v.is_empty() {
        return (0, 0);
    }
    v.sort_unstable();
    let at = |q: f64| v[((v.len() - 1) as f64 * q).round() as usize];
    (at(0.5), at(0.99))
}

/// The line, and the sums back to zero.
pub(super) fn report() {
    // Never sort or write the log with the lock that the title's
    // current-reading path takes. Keep continuity across reports.
    let mut l = {
        let mut live = line();
        if live.polls == 0 {
            return;
        }
        let next = Line { rhythm: live.rhythm, last: live.last, ..Line::default() };
        std::mem::replace(&mut *live, next)
    };
    let (step, _) = p50_p99(&mut l.steps);
    let (dt, dt99) = p50_p99(&mut l.dts);
    let (rate, _) = p50_p99(&mut l.rates);
    let (use50, use99) = p50_p99(&mut l.uses);
    let interval = l.rhythm.interval().unwrap_or(0);
    tracing::info!(
        polls = l.polls,
        timed_polls = l.timed_polls,
        rs_bins = ?l.bins,
        rs_moving_polls = l.steps.len(),
        rs_step_p50 = f64::from(step) / 1e4,
        rs_dt_p50_ms = f64::from(dt) / 1e3,
        rs_dt_p99_ms = f64::from(dt99) / 1e3,
        rs_rate_p50 = f64::from(rate) / 1e3,
        rs_x_values = l.xs.len(),
        poll_to_use_p50_ms = f64::from(use50) / 1e3,
        poll_to_use_p99_ms = f64::from(use99) / 1e3,
        reads = l.uses.len(),
        read_interval_ms = interval as f64 / 1e3,
        late = late_on(),
        "pad: the last 5 s (right stick reach bins <0.1 <0.3 <0.6 <0.9 rest; step and rate per poll while it moves)"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rhythm_is_the_median_read_interval_and_a_second_read_in_an_update_is_not_one() {
        let mut r = Rhythm::default();
        assert_eq!(r.interval(), None);
        let mut at = 1_000_000;
        for i in 0..8 {
            r.read(at);
            // A second read 300 µs after, in the same update.
            r.read(at + 300);
            at += if i == 3 { 20_000 } else { 16_667 };
        }
        assert_eq!(r.interval(), Some(16_667));
        // Due after the last read, a whole interval on; past it, the next.
        let last = r.last;
        assert_eq!(r.next_after(last + 1), Some(last + 16_667));
        assert_eq!(r.next_after(last + 20_000), Some(last + 2 * 16_667));
        // A title that stopped reading has none.
        assert_eq!(r.next_after(last + 5 * 16_667), None);
    }

    #[test]
    fn the_poll_runs_a_lead_before_the_read_when_that_comes_before_the_regular_one() {
        let (poll, least) = (8_000, 2_000);
        // The read due 5 ms after the last poll: the poll at 4 ms.
        assert_eq!(wait_us(1_000, 0, Some(5_000), poll, least), (3_000, true));
        // Due after the regular poll: the regular one.
        assert_eq!(wait_us(1_000, 0, Some(9_500), poll, least), (7_000, false));
        // Due too soon after the last poll began: no earlier than `least`
        // after it, and only if that is still before the read.
        assert_eq!(wait_us(500, 0, Some(2_500), poll, least), (1_500, true));
        assert_eq!(wait_us(500, 0, Some(1_500), poll, least), (7_500, false));
        // No rhythm: the regular poll.
        assert_eq!(wait_us(1_000, 0, None, poll, least), (7_000, false));
    }

    #[test]
    fn a_brake_or_menu_press_never_arms_an_aim_window() {
        assert!(!entering_aim(true, false, true, || false));
        assert!(!entering_aim(true, true, false, || panic!("no seat query on menus")));
        assert!(entering_aim(true, false, true, || true));
        assert!(entering_aim(false, true, true, || panic!("native action")));
    }

    #[test]
    fn faster_sampling_yields_to_menus_and_expires_without_another_camera() {
        assert!(high_rate(124_999, 125_000, || false));
        assert!(!high_rate(124_999, 125_000, || true));
        assert!(!high_rate(125_000, 125_000, || panic!("expired")));
        assert!(!high_rate(0, 0, || panic!("off")));
        // The regular two-millisecond poll still respects the lower bound.
        assert_eq!(wait_us(100, 0, Some(900), 2_000, 2_000), (1_900, false));
    }

    #[test]
    fn reach_goes_in_its_bin() {
        assert_eq!(bin(0.0), 0);
        assert_eq!(bin(0.2), 1);
        assert_eq!(bin(0.59), 2);
        assert_eq!(bin(0.75), 3);
        assert_eq!(bin(1.0), 4);
        let mut v = vec![5, 1, 3, 2, 4];
        assert_eq!(p50_p99(&mut v), (3, 5));
    }
}
