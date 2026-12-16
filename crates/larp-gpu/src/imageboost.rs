//! Image boost: while the card's own clock says it idles through most of a
//! frame, DLSS renders at a larger size than the player chose, a rung at a
//! time towards native (DLAA), and steps back a rung once the card fills.
//! Never under the player's own scale: the player's choice is the floor,
//! and a choice the player makes later is the new floor.
//!
//! On by default (`image_boost`, `LARP_IMAGE_BOOST`). Each step is one of
//! the title's frame resets (the targets and the upscaler's feature made
//! again), so steps are few: none in the first [`FIRST_AFTER_S`], at least
//! [`BETWEEN_S`] apart, at most [`MOST_UPS`] up a session, and never back
//! up to a rung the card could not hold. Each step is logged.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::Instant;

/// The rungs above the player's scale: ultra quality, then native.
const RUNGS: [f32; 2] = [0.77, 1.0];
/// No step before this many seconds of frames.
const FIRST_AFTER_S: f64 = 120.0;
/// The least time between two steps up.
const BETWEEN_S: f64 = 120.0;
/// Reports in a row (5 s each) with room before a step up.
const ROOM_REPORTS: u32 = 6;
/// Reports in a row with the card full before a step down.
const TIGHT_REPORTS: u32 = 2;
/// A step up only while the next rung's estimated busy time stays under
/// this share of the frame.
const ROOM_SHARE: f64 = 0.75;
/// A step down once the card is busy over this share of the frame.
const TIGHT_SHARE: f64 = 0.90;
/// Steps up a session, at most.
const MOST_UPS: u32 = 3;

static ON: AtomicBool = AtomicBool::new(true);

/// Steps up and down so far (the summary's `image_boost_ups`/`_downs`).
static STEPS: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];

/// The setting: on (default) or off. Off drops a boost in place at the
/// title's next frame reset.
pub fn ask(on: bool) {
    let was = ON.swap(on, Relaxed);
    if was && !on {
        crate::dlss::boost_to(None);
        *PACE.lock().unwrap_or_else(|e| e.into_inner()) = None;
        tracing::info!("image boost: off; the render scale is the player's again");
    }
}

/// For the settings menu.
pub fn status() -> String {
    match crate::dlss::boost() {
        Some(s) if ON.load(Relaxed) => format!("boosted to {:.0}% of the output", s * 100.0),
        _ if ON.load(Relaxed) => "on; at the player's render scale".to_owned(),
        _ => String::new(),
    }
}

/// The summary's `image_boost_ups` and `image_boost_downs`.
pub(crate) fn summary() -> [u64; 2] {
    [0, 1].map(|i| STEPS[i].load(Relaxed))
}

#[derive(Debug, PartialEq)]
enum Step {
    Up(usize),
    Down(usize),
}

/// The boost's state between reports; the ladder is the player's scale
/// (rung 0) and the rungs above it.
#[derive(Debug, Default)]
struct Pace {
    level: usize,
    last_up_s: Option<f64>,
    room: u32,
    tight: u32,
    ups: u32,
    /// The highest rung allowed: one under a rung the card could not hold.
    ceiling: Option<usize>,
    /// The report after a step spans its frame reset: not judged.
    skip: bool,
}

impl Pace {
    /// At a report `t_s` seconds into the frames: the card busy `card_ms` a
    /// frame of `frame_ms` at `ladder[self.level]`.
    fn step(&mut self, t_s: f64, card_ms: f64, frame_ms: f64, ladder: &[f32]) -> Option<Step> {
        if ladder.is_empty() || frame_ms <= 0.0 || card_ms <= 0.0 {
            self.room = 0;
            self.tight = 0;
            return None;
        }
        self.level = self.level.min(ladder.len() - 1);
        if std::mem::take(&mut self.skip) {
            return None;
        }
        let cur = ladder[self.level];
        if self.level > 0 && card_ms > TIGHT_SHARE * frame_ms {
            self.tight += 1;
            self.room = 0;
            if self.tight >= TIGHT_REPORTS {
                self.level -= 1;
                self.ceiling = Some(self.level);
                self.tight = 0;
                self.skip = true;
                return Some(Step::Down(self.level));
            }
            return None;
        }
        self.tight = 0;
        let next = self.level + 1;
        if next >= ladder.len() || self.ceiling.is_some_and(|c| next > c) || self.ups >= MOST_UPS {
            self.room = 0;
            return None;
        }
        let grow = f64::from(ladder[next] / cur);
        if card_ms * grow * grow < ROOM_SHARE * frame_ms {
            self.room += 1;
        } else {
            self.room = 0;
        }
        let waited = t_s >= FIRST_AFTER_S && self.last_up_s.is_none_or(|l| t_s - l >= BETWEEN_S);
        if self.room >= ROOM_REPORTS && waited {
            self.level = next;
            self.last_up_s = Some(t_s);
            self.ups += 1;
            self.room = 0;
            self.skip = true;
            return Some(Step::Up(next));
        }
        None
    }
}

/// The player's scale and the rungs above it that resolve to a larger
/// render than it (`resolves`: the scale the title would be given).
fn ladder(base: f32, resolves: impl Fn(f32) -> f32) -> Vec<f32> {
    let floor = resolves(base);
    let mut out = vec![base];
    let mut last = floor;
    for r in RUNGS {
        let to = resolves(r);
        if r > base && to > last + 0.005 {
            out.push(r);
            last = to;
        }
    }
    out
}

struct State {
    pace: Pace,
    /// The player's scale this ladder is built on (its bits).
    base: u32,
    started: Instant,
}

static PACE: Mutex<Option<State>> = Mutex::new(None);

/// At each report: steps the boost, and says where it stands for the
/// card line.
pub(crate) fn report(busy: Option<crate::cardzones::Busy>) -> String {
    if !ON.load(Relaxed) {
        return "off".to_owned();
    }
    if !crate::dlss::boostable() {
        crate::dlss::boost_to(None);
        return "idle: DLSS is not the upscaler".to_owned();
    }
    let base = crate::dlss::asked_scale();
    let mut guard = PACE.lock().unwrap_or_else(|e| e.into_inner());
    let state = guard.get_or_insert_with(|| State { pace: Pace::default(), base: base.to_bits(), started: Instant::now() });
    if state.base != base.to_bits() {
        // The player chose another scale: the new floor, from its rung 0.
        let ups = state.pace.ups;
        state.pace = Pace { ups, ..Pace::default() };
        state.base = base.to_bits();
        if crate::dlss::boost().is_some() {
            crate::dlss::boost_to(None);
            tracing::info!(scale = base, "image boost: the player chose another render scale; boost dropped, that is the floor now");
        }
    }
    let ladder = ladder(base, crate::dlss::resolves);
    let Some(b) = busy else {
        return format!("rung {} of {} at {:.2}", state.pace.level, ladder.len() - 1, ladder[state.pace.level.min(ladder.len() - 1)]);
    };
    let t_s = state.started.elapsed().as_secs_f64();
    let card_ms = b.card_ms();
    let from = ladder[state.pace.level.min(ladder.len() - 1)];
    match state.pace.step(t_s, card_ms, b.frame_ms, &ladder) {
        Some(Step::Up(level)) => {
            let to = ladder[level];
            crate::dlss::boost_to((level > 0).then_some(to));
            STEPS[0].fetch_add(1, Relaxed);
            tracing::info!(
                from,
                to,
                card_ms = format_args!("{card_ms:.2}"),
                frame_ms = format_args!("{:.2}", b.frame_ms),
                player_scale = base,
                "image boost: a step up (the card had room; one frame reset of the title's)"
            );
        }
        Some(Step::Down(level)) => {
            let to = ladder[level];
            crate::dlss::boost_to((level > 0).then_some(to));
            STEPS[1].fetch_add(1, Relaxed);
            tracing::info!(
                from,
                to,
                card_ms = format_args!("{card_ms:.2}"),
                frame_ms = format_args!("{:.2}", b.frame_ms),
                player_scale = base,
                "image boost: a step down (the card was full; it will not climb back to that rung)"
            );
        }
        None => {}
    }
    let level = state.pace.level.min(ladder.len() - 1);
    format!("rung {} of {} at {:.2}", level, ladder.len() - 1, ladder[level])
}

#[cfg(test)]
mod tests {
    use super::*;

    const LADDER: [f32; 3] = [2.0 / 3.0, 0.77, 1.0];

    /// Reports every 5 s from `t0` with the same card and frame times.
    fn run(p: &mut Pace, t0: f64, n: usize, card: f64, frame: f64) -> Vec<(f64, Step)> {
        (0..n)
            .filter_map(|i| {
                let t = t0 + i as f64 * 5.0;
                p.step(t, card, frame, &LADDER).map(|s| (t, s))
            })
            .collect()
    }

    #[test]
    fn an_idle_card_steps_up_a_rung_at_a_time_after_the_first_two_minutes() {
        let mut p = Pace::default();
        // 10 ms of a 50 ms frame: room for both rungs.
        let steps = run(&mut p, 0.0, 80, 10.0, 50.0);
        assert_eq!(steps.len(), 2, "{steps:?}");
        assert_eq!(steps[0].1, Step::Up(1));
        assert!(steps[0].0 >= FIRST_AFTER_S);
        assert_eq!(steps[1].1, Step::Up(2));
        assert!(steps[1].0 - steps[0].0 >= BETWEEN_S);
    }

    #[test]
    fn a_busy_card_is_never_boosted() {
        let mut p = Pace::default();
        // 30 ms of 50: the next rung's estimate (about 40 ms) is over 75%.
        assert!(run(&mut p, 0.0, 200, 30.0, 50.0).is_empty());
        assert_eq!(p.level, 0);
    }

    #[test]
    fn a_full_card_steps_down_and_never_climbs_back_to_that_rung() {
        let mut p = Pace { level: 2, ..Pace::default() };
        // Two full reports: down a rung, then the report over the reset
        // is not judged.
        assert!(p.step(300.0, 48.0, 50.0, &LADDER).is_none());
        assert_eq!(p.step(305.0, 48.0, 50.0, &LADDER), Some(Step::Down(1)));
        assert!(p.step(310.0, 48.0, 50.0, &LADDER).is_none());
        // Idle again for a long time: rung 1 is the ceiling.
        assert!(run(&mut p, 315.0, 200, 5.0, 50.0).is_empty());
        assert_eq!(p.level, 1);
    }

    #[test]
    fn never_under_the_players_scale() {
        let mut p = Pace::default();
        // Full at rung 0: no step down below the player's own scale.
        assert!(run(&mut p, 0.0, 50, 49.0, 50.0).is_empty());
        assert_eq!(p.level, 0);
    }

    #[test]
    fn a_ladder_holds_only_rungs_that_render_larger_than_the_players() {
        let same = |s: f32| s;
        assert_eq!(ladder(0.5, same), vec![0.5, 0.77, 1.0]);
        assert_eq!(ladder(0.77, same), vec![0.77, 1.0]);
        assert_eq!(ladder(1.0, same), vec![1.0]);
        // Native refused (it would resolve under the player's): left out.
        let no_native = |s: f32| if s >= 0.98 { 2.0 / 3.0 } else { s };
        assert_eq!(ladder(0.5, no_native), vec![0.5, 0.77]);
        assert_eq!(ladder(0.77, no_native), vec![0.77]);
    }
}
