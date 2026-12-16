//! Frame-rate match: a frame-rate cap that follows what the PC holds. Every
//! 5 s the frame rate the slowest tenth of the frames ran at (the 5-s p10)
//! is measured; two reports in a row well under the cap bring it down to
//! that rate, two at the cap raise it [`STEP`] frames a second, up to the
//! player's own cap (or the title's). Even frames at a rate the PC holds,
//! in place of fast ones with slow ones between; the picture is untouched.
//!
//! Off by default (`frame_rate_match`, `LARP_FRAME_RATE_MATCH`); the
//! launcher's Steady preset turns it on. Each change is logged; the summary
//! has `frame_match_changes` and `frame_match_cap_least`.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};

/// Frame-time buckets of a quarter millisecond, to 200 ms (the last holds
/// every longer frame).
const BUCKET_US: u64 = 250;
const BUCKETS: usize = 800;
/// The least cap the match sets.
const MIN_FPS: u32 = 20;
/// A step up, in frames a second.
const STEP: u32 = 2;
/// The p10 under this share of the cap is a report the PC did not hold it.
const UNDER: f64 = 0.90;
/// The p10 at or over this share of the cap is a report it held.
const HELD: f64 = 0.97;
/// Reports in a row either way before the cap moves.
const REPORTS: u32 = 2;

static ON: AtomicBool = AtomicBool::new(false);
static TIMES: [AtomicU32; BUCKETS] = [const { AtomicU32::new(0) }; BUCKETS];
static CHANGES: AtomicU64 = AtomicU64::new(0);
static LEAST: AtomicU32 = AtomicU32::new(0);
static STATE: Mutex<Match> = Mutex::new(Match { cap: 0, under: 0, held: 0 });

/// The setting: on or off (default). Off clears the cap at once.
pub fn ask(on: bool) {
    if ON.swap(on, Relaxed) == on {
        return;
    }
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    *state = Match::default();
    for t in &TIMES {
        t.store(0, Relaxed);
    }
    crate::frame::match_cap(None);
    tracing::info!(on, "frame-rate match: {}", if on { "on (the cap follows the 5-s p10)" } else { "off" });
}

/// For the settings menu.
pub fn status() -> String {
    if !ON.load(Relaxed) {
        return String::new();
    }
    match STATE.lock().unwrap_or_else(|e| e.into_inner()).cap {
        0 => "on; measuring".to_owned(),
        cap => format!("capped at {cap} fps (what the PC held)"),
    }
}

/// The summary's `frame_match_changes` and `frame_match_cap_least`.
pub(crate) fn summary() -> [u64; 2] {
    [CHANGES.load(Relaxed), u64::from(LEAST.load(Relaxed))]
}

/// A frame of `dt_us` was presented (after start-up).
pub(crate) fn note(dt_us: u64) {
    if ON.load(Relaxed) {
        let i = usize::try_from(dt_us / BUCKET_US).unwrap_or(usize::MAX).min(BUCKETS - 1);
        TIMES[i].fetch_add(1, Relaxed);
    }
}

/// The frame rate the slowest tenth of the frames ran at or below, from
/// the middle of its bucket; 0 without frames.
fn p10(buckets: &[u32]) -> f64 {
    let total: u64 = buckets.iter().map(|&n| u64::from(n)).sum();
    if total == 0 {
        return 0.0;
    }
    let slowest = (total as f64 * 0.10).ceil().max(1.0) as u64;
    let mut seen = 0;
    for (i, &n) in buckets.iter().enumerate().rev() {
        seen += u64::from(n);
        if seen >= slowest {
            return 1e6 / ((i as f64 + 0.5) * BUCKET_US as f64);
        }
    }
    0.0
}

#[derive(Debug, Default, Clone, Copy, PartialEq)]
struct Match {
    /// The cap set, frames a second (0: none yet).
    cap: u32,
    under: u32,
    held: u32,
}

impl Match {
    /// A report's p10 with the player's (or the title's) cap `ceiling`:
    /// the cap to set, where it changes.
    fn step(&mut self, p10: f64, ceiling: u32) -> Option<u32> {
        if p10 <= 0.0 || ceiling == 0 {
            return None;
        }
        let ceiling = ceiling.max(MIN_FPS);
        let fit = (p10.floor() as u32).clamp(MIN_FPS, ceiling);
        let to = if self.cap == 0 {
            fit
        } else if p10 < f64::from(self.cap) * UNDER {
            self.held = 0;
            self.under += 1;
            if self.under < REPORTS {
                return None;
            }
            fit
        } else if p10 >= f64::from(self.cap) * HELD {
            self.under = 0;
            self.held += 1;
            if self.held < REPORTS {
                return None;
            }
            (self.cap + STEP).min(ceiling)
        } else {
            self.under = 0;
            self.held = 0;
            return None;
        };
        let to = to.min(ceiling);
        self.under = 0;
        self.held = 0;
        (to != self.cap).then(|| {
            self.cap = to;
            to
        })
    }
}

/// Every 5 s: the cap follows the last 5 s.
pub(crate) fn report() {
    if !ON.load(Relaxed) {
        return;
    }
    let buckets: Vec<u32> = TIMES.iter().map(|t| t.swap(0, Relaxed)).collect();
    let p10 = p10(&buckets);
    let ceiling = crate::frame::ceiling_fps();
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let from = state.cap;
    if let Some(to) = state.step(p10, ceiling) {
        CHANGES.fetch_add(1, Relaxed);
        let least = LEAST.load(Relaxed);
        if least == 0 || to < least {
            LEAST.store(to, Relaxed);
        }
        tracing::info!(
            from,
            to,
            p10 = format_args!("{p10:.1}"),
            ceiling,
            "frame-rate match: the cap follows what the PC held the last 5 s"
        );
    }
    let cap = state.cap;
    drop(state);
    // Set each report: a frame_rate the player sets meanwhile resets the
    // clock to theirs, and this is the lower.
    crate::frame::match_cap((cap != 0).then_some(cap));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(us: u64, n: u32) -> Vec<u32> {
        let mut b = vec![0u32; BUCKETS];
        b[usize::try_from(us / BUCKET_US).unwrap().min(BUCKETS - 1)] += n;
        b
    }

    #[test]
    fn the_p10_is_the_rate_of_the_slowest_tenth() {
        let mut b = frames(16_667, 90);
        b[usize::try_from(40_000 / BUCKET_US).unwrap()] += 10;
        let p = p10(&b);
        assert!((p - 1e6 / 40_125.0).abs() < 0.01, "{p}");
        assert_eq!(p10(&vec![0; BUCKETS]), 0.0);
    }

    #[test]
    fn the_first_report_sets_what_the_pc_held_then_two_in_a_row_move_it() {
        let mut m = Match::default();
        assert_eq!(m.step(27.6, 60), Some(27));
        // One slow report is not enough; two are.
        assert_eq!(m.step(22.0, 60), None);
        assert_eq!(m.step(22.4, 60), Some(22));
        // Held twice: up a step, not past the ceiling.
        assert_eq!(m.step(21.9, 60), None);
        assert_eq!(m.step(21.8, 60), Some(24));
        let mut top = Match { cap: 59, ..Match::default() };
        assert_eq!(top.step(58.9, 60), None);
        assert_eq!(top.step(59.5, 60), Some(60));
    }

    #[test]
    fn a_rate_between_the_bands_holds_the_cap() {
        let mut m = Match { cap: 30, ..Match::default() };
        for _ in 0..10 {
            assert_eq!(m.step(28.0, 60), None);
        }
        assert_eq!(m.cap, 30);
    }

    #[test]
    fn never_under_twenty_or_over_the_players_cap() {
        let mut m = Match::default();
        assert_eq!(m.step(12.0, 60), Some(MIN_FPS));
        let mut n = Match::default();
        assert_eq!(n.step(55.0, 40), Some(40));
        assert_eq!(Match::default().step(0.0, 60), None);
    }
}
