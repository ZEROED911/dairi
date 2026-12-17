//! The submit path's zones in the profiler (builds that are its client,
//! `larp_tracy::ON`; nothing otherwise): the title's queue calls and
//! present, the frame event wait, the layer's places around a submission
//! ([`enter`]), the stages of a submission one after another inside it
//! ([`submission`], [`to`]), and the waits and host calls inside those
//! ([`within`], [`host`]).
//!
//! A place entered is a zone until its guard goes; a stage is a zone from
//! its [`to`] until the next one or the end of the place it is in. A place
//! entered inside a stage is a zone inside the stage's, its own stages end
//! with it, and the stage goes on after it: zones end in the order they
//! began.
//! A reader of the trace finds the frames by "the title's present".

use std::cell::{Cell, RefCell};
use std::sync::atomic::{AtomicU64, Ordering};
use larp_tracy::Zone;

/// A place or stage that has a zone.
#[derive(Clone, Copy)]
pub(crate) enum Place {
    // `Host::submit`, stage by stage.
    /// Waiting for the submission lock.
    Lock,
    /// `plan_card_order`.
    Plan,
    /// `late_blocked` and the settle or wait it asks for.
    Blocked,
    /// The sweep, with the settle made for it.
    Sweep,
    /// `make_waiting`, `shadow::preparing`.
    Begin,
    /// The one write-watch asking, its rechecks and the settles they ask for.
    AskOnce,
    /// `run_deferred` of each list (with its planned fills' wait).
    Steps,
    /// `prelude` of each list.
    Preludes,
    /// `Batch::flush`.
    Flush,
    /// `ask_once_end`, `take_snapshots`, the settle for card results.
    Snapshots,
    PiecesSend,
    TextureSend,
    SmallSend,
    CardBefore,
    /// The host's `ExecuteCommandLists` of the lists, its `Signal`, the
    /// card clock's signal.
    Execute,
    /// After the send: the ranges the flight declares, until the return.
    After,
    /// A submission that is waited for: from its execute to the return.
    Sync,
    // Outside `Host::submit`.
    /// The title's `ExecuteCommandLists`, outside what is below.
    Queue,
    /// `execute_late` around its submission: joining the line of flights.
    Join,
    /// `execute_late` after the join: the settle or wait it asks for
    /// (fewer than 256 lists in the air; bottom-of-pipe writes).
    Most,
    /// `land`: landed flights' lists reset and kept.
    Land,
    /// `queue::release_held`, outside the submissions it makes.
    Release,
    /// The title's present, outside the above.
    Present,
    /// The title's queue `Signal`.
    Signal,
    /// The title's queue `Wait`.
    Wait,
    /// The frame event wait (`frame::wait`, sleeping to the tick).
    FrameWait,
}

/// A wait or host call inside a place ([`within`]).
#[derive(Clone, Copy)]
pub(crate) enum Kind {
    /// Waiting for flights to land, or for the card.
    Landings,
    /// Waiting for the submission lock outside a submission.
    Lock,
    /// A host call of the layer's own: list resets and closes,
    /// `ExecuteCommandLists`, `UpdateTileMappings`, signals.
    Host,
}

thread_local! {
    /// The zone of the stage this thread is in.
    static STAGE: RefCell<Option<Zone>> = const { RefCell::new(None) };
    /// In every build: the stage of `Host::submit` this thread is in and
    /// when it began ([`STAGE_US`]); none outside a submission.
    static TIMED: Cell<Option<(usize, std::time::Instant)>> = const { Cell::new(None) };
}

/// The stages of `Host::submit` that are timed, `Place::Lock` to
/// `Place::Sync` in order.
pub(crate) const STAGES: usize = 17;

/// Their names on the "prep stages" line ([`report`]).
pub(crate) const STAGE_NAMES: [&str; STAGES] = [
    "lock", "plan", "blocked", "sweep", "begin", "ask_once", "steps", "preludes", "flush", "snapshots", "pieces_send",
    "texture_send", "small_send", "card_before", "execute", "after", "sync",
];

/// The time spent in each stage of `Host::submit` (µs, all threads), in
/// every build: one clock read a stage, about 15 a submission. The 2.4
/// log gave preparing as one figure (16 ms a frame); this is where it goes.
pub(crate) static STAGE_US: [AtomicU64; STAGES] = [const { AtomicU64::new(0) }; STAGES];

/// Submissions timed by stage.
pub(crate) static SUBMISSIONS: AtomicU64 = AtomicU64::new(0);

/// The time since the stage began goes to it; `next` begins now.
fn time_to(next: Option<usize>) {
    TIMED.with(|t| {
        if let Some((stage, at)) = t.get() {
            let now = std::time::Instant::now();
            STAGE_US[stage].fetch_add((now - at).as_micros() as u64, Ordering::Relaxed);
            t.set(next.map(|n| (n, now)));
        }
    });
}

/// The last 5 s by stage, a line and the sums back to zero. In every
/// build, from the report thread.
pub(crate) fn report() {
    let taken: [u64; STAGES] = std::array::from_fn(|i| STAGE_US[i].swap(0, Ordering::Relaxed));
    let submissions = SUBMISSIONS.swap(0, Ordering::Relaxed);
    if submissions == 0 {
        return;
    }
    let (lookups, hits) = crate::host::batch_lookups_taken();
    tracing::info!(
        submissions,
        stages = %stages_text(&taken),
        batch_lookups = lookups,
        batch_last_hits = hits,
        "prep stages: the last 5 s (ms, all submissions)"
    );
}

/// The parts of the two heaviest stages of the 2.5.1 log, small_send
/// (about 1 ms a submission) and preludes, timed one by one
/// (`DAIRI_PREP_PARTS`, on unless 0): [`part`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Part {
    /// Early in the submission: the fed heap's queued writes.
    HeapEarly,
    /// Early: the pieces' uploads.
    PiecesEarly,
    /// Early: taken buffers' and buffer objects' bytes.
    OwnedEarly,
    /// Early: the copy queue's signal.
    SignalEarly,
    /// small_send: taken buffers' and buffer objects' bytes.
    Owned,
    /// small_send: the fed heap's writes announced during the preparing.
    Heap,
    /// small_send: the cut of writes in place.
    Cut,
    /// small_send: the copy queue's signal.
    Signal,
    /// small_send: tile mappings of reserved buffers.
    Sparse,
    /// small_send: tile mappings of the alias pool's copies.
    PoolTiles,
    /// preludes: each list's fills queued.
    QueuePrelude,
    /// preludes: each list's barriers folded into the prelude.
    Fold,
    /// preludes: a prelude recorded and sent ahead of a title list.
    FlushPrelude,
    /// preludes: the marks of the layer's own lists.
    Layers,
    /// preludes: the trailing prelude, opened or flushed.
    Trailing,
    /// preludes: copies of textures the title reads by raw address.
    Copyback,
    // Subparts included in HeapEarly and Heap.
    HeapDrain,
    HeapPack,
    HeapWriterWait,
    HeapCopy,
}

pub(crate) const PARTS: usize = 20;

const PART_NAMES: [&str; PARTS] = [
    "heap_early",
    "pieces_early",
    "owned_early",
    "signal_early",
    "owned",
    "heap",
    "cut",
    "signal",
    "sparse",
    "pool_tiles",
    "queue_prelude",
    "fold",
    "flush_prelude",
    "layers",
    "trailing",
    "copyback",
    "heap_drain",
    "heap_pack",
    "heap_writer_wait",
    "heap_copy",
];

static PART_US: [AtomicU64; PARTS] = [const { AtomicU64::new(0) }; PARTS];
static PART_CALLS: [AtomicU64; PARTS] = [const { AtomicU64::new(0) }; PARTS];

/// Whether [`part`] times: on unless `DAIRI_PREP_PARTS=0`.
///
/// Cost, stated: two clock reads (about 25 ns each) and two relaxed adds a
/// part. The 2.5.1 log's figures, about 12 submissions and 130 lists a
/// frame with 10 parts a submission and 4 a list, make about 650 parts a
/// frame: under 0.04 ms of CPU a frame.
pub(crate) fn parts_on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::enabled_by_default("DAIRI_PREP_PARTS"))
}

/// A part being timed: its time goes to it as the guard goes. A part's
/// time holds what is called inside it.
pub(crate) struct PartTimer(Option<(Part, std::time::Instant)>);

impl Drop for PartTimer {
    fn drop(&mut self) {
        if let Some((part, at)) = self.0 {
            PART_US[part as usize].fetch_add(at.elapsed().as_micros() as u64, Ordering::Relaxed);
            PART_CALLS[part as usize].fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Times `part` until the guard goes.
#[inline]
pub(crate) fn part(part: Part) -> PartTimer {
    PartTimer(parts_on().then(|| (part, std::time::Instant::now())))
}

/// Times `f` as `part`.
#[inline]
pub(crate) fn timed<R>(which: Part, f: impl FnOnce() -> R) -> R {
    let _part = part(which);
    f()
}

/// The last 5 s by part, a line and the sums back to zero: per frame of
/// the `frames` presented, from the report thread.
pub(crate) fn parts_report(frames: f64) {
    if !parts_on() {
        return;
    }
    let us: [u64; PARTS] = std::array::from_fn(|i| PART_US[i].swap(0, Ordering::Relaxed));
    let calls: [u64; PARTS] = std::array::from_fn(|i| PART_CALLS[i].swap(0, Ordering::Relaxed));
    if calls.iter().all(|&c| c == 0) {
        return;
    }
    tracing::info!(
        parts = %parts_text(&us, &calls, frames.max(1.0)),
        "prep parts: the last 5 s (ms a frame and calls a frame of the parts of small_send and preludes; \
         DAIRI_PREP_PARTS=0 turns it off)"
    );
}

/// `name=ms/calls` a frame for each part that ran, in order.
fn parts_text(us: &[u64; PARTS], calls: &[u64; PARTS], frames: f64) -> String {
    let mut text = String::new();
    for ((name, &us), &calls) in PART_NAMES.iter().zip(us).zip(calls) {
        if calls == 0 {
            continue;
        }
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(&format!("{name}={:.2}/{:.1}", us as f64 / 1e3 / frames, calls as f64 / frames));
    }
    text
}

/// `name=ms` for each stage that took any time, in order.
fn stages_text(us: &[u64; STAGES]) -> String {
    let mut text = String::new();
    for (name, &us) in STAGE_NAMES.iter().zip(us) {
        if us == 0 {
            continue;
        }
        if !text.is_empty() {
            text.push(' ');
        }
        text.push_str(&format!("{name}={:.1}", us as f64 / 1e3));
    }
    text
}

fn of(place: Place) -> Zone {
    use larp_tracy::location as at;
    if !larp_tracy::connected() {
        return Zone::off();
    }
    Zone::at(match place {
        Place::Lock => at!("submit: the submission lock"),
        Place::Plan => at!("submit: plan_card_order"),
        Place::Blocked => at!("submit: late_blocked"),
        Place::Sweep => at!("submit: sweep"),
        Place::Begin => at!("submit: make_waiting"),
        Place::AskOnce => at!("submit: the write-watch asking"),
        Place::Steps => at!("submit: steps (copies, refreshes, fills)"),
        Place::Preludes => at!("submit: preludes"),
        Place::Flush => at!("submit: flushes"),
        Place::Snapshots => at!("submit: snapshots"),
        Place::PiecesSend => at!("submit: pieces_send"),
        Place::TextureSend => at!("submit: texture_send"),
        Place::SmallSend => at!("submit: small_send"),
        Place::CardBefore => at!("submit: card_before"),
        Place::Execute => at!("submit: execute and signal"),
        Place::After => at!("submit: after the send"),
        Place::Sync => at!("submit: waited-for submission"),
        Place::Queue => at!("the title's ExecuteCommandLists"),
        Place::Join => at!("execute_late: join the line"),
        Place::Most => at!("execute_late: the wait under 256 lists"),
        Place::Land => at!("land: lists reset"),
        Place::Release => at!("release_held"),
        Place::Present => at!("the title's present"),
        Place::Signal => at!("the title's queue Signal"),
        Place::Wait => at!("the title's queue Wait"),
        Place::FrameWait => at!("frame event wait"),
    })
}

/// A place's zone and the stage it interrupts, until the guard goes.
#[must_use]
pub(crate) struct Opened {
    zone: Option<Zone>,
    outer: Option<Zone>,
    /// A submission's: the timing it interrupted, given back at its end.
    timed: Option<Option<(usize, std::time::Instant)>>,
}

/// In `place` until the guard goes.
pub(crate) fn enter(place: Place) -> Opened {
    if !larp_tracy::ON {
        return Opened { zone: None, outer: None, timed: None };
    }
    let zone = of(place);
    let outer = STAGE.with(|s| s.take());
    Opened { zone: Some(zone), outer, timed: None }
}

/// `Host::submit` until the guard goes: its first stage is the lock.
pub(crate) fn submission() -> Opened {
    SUBMISSIONS.fetch_add(1, Ordering::Relaxed);
    // The stage this one came inside gets its time so far.
    let outer = TIMED.with(|t| t.get());
    time_to(Some(Place::Lock as usize));
    TIMED.with(|t| t.set(Some((Place::Lock as usize, std::time::Instant::now()))));
    let timed = Some(outer);
    if !larp_tracy::ON {
        return Opened { zone: None, outer: None, timed };
    }
    let zone = larp_tracy::zone!("submission");
    let outer = STAGE.with(|s| s.replace(Some(of(Place::Lock))));
    Opened { zone: Some(zone), outer, timed }
}

impl Drop for Opened {
    fn drop(&mut self) {
        // A submission's last stage ends; the stage of a submission it
        // came inside (a settle's) goes on from now, without its time.
        if let Some(outer) = self.timed.take() {
            time_to(None);
            let now = std::time::Instant::now();
            TIMED.with(|t| t.set(outer.map(|(stage, _)| (stage, now))));
        }
        if !larp_tracy::ON {
            return;
        }
        // Its last stage, then itself, then the stage it interrupted
        // goes on: zones end in the order they began.
        drop(STAGE.with(|s| s.take()));
        drop(self.zone.take());
        let outer = self.outer.take();
        STAGE.with(|s| *s.borrow_mut() = outer);
    }
}

/// The next stage of a submission (or the next part of a place).
pub(crate) fn to(place: Place) {
    if (place as usize) < STAGES {
        time_to(Some(place as usize));
    }
    if !larp_tracy::ON {
        return;
    }
    drop(STAGE.with(|s| s.take()));
    let next = of(place);
    STAGE.with(|s| *s.borrow_mut() = Some(next));
}

/// A wait or host call, a zone until it goes.
pub(crate) fn within(kind: Kind) -> Zone {
    use larp_tracy::location as at;
    if !larp_tracy::connected() {
        return Zone::off();
    }
    Zone::at(match kind {
        Kind::Landings => at!("wait: landings or the card"),
        Kind::Lock => at!("wait: the submission lock"),
        Kind::Host => at!("host call"),
    })
}

/// `f`, a host call of the layer's own ([`Kind::Host`]).
pub(crate) fn host<R>(f: impl FnOnce() -> R) -> R {
    let _host = within(Kind::Host);
    f()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_stage_of_a_submission_gets_its_time_and_one_inside_a_stage_not_twice() {
        assert_eq!(STAGE_NAMES.len(), Place::Sync as usize + 1);
        assert_eq!(STAGE_NAMES[Place::Steps as usize], "steps");
        let before: [u64; STAGES] = std::array::from_fn(|i| STAGE_US[i].load(Ordering::Relaxed));
        {
            let _outer = submission();
            to(Place::Steps);
            std::thread::sleep(std::time::Duration::from_millis(20));
            {
                // A submission made inside the steps (a settle's).
                let _inner = submission();
                to(Place::Flush);
                std::thread::sleep(std::time::Duration::from_millis(30));
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let got = |p: Place| STAGE_US[p as usize].load(Ordering::Relaxed) - before[p as usize];
        assert!(got(Place::Flush) >= 30_000);
        // The steps had 25 ms of their own; the inner 30 ms is not theirs.
        assert!(got(Place::Steps) >= 25_000 && got(Place::Steps) < 50_000, "{}", got(Place::Steps));
        // Outside a submission nothing is timed.
        to(Place::Steps);
        assert!(TIMED.with(|t| t.get()).is_none());
        let mut us = [0; STAGES];
        us[Place::Steps as usize] = 1500;
        us[Place::Sync as usize] = 250;
        assert_eq!(stages_text(&us), "steps=1.5 sync=0.2");
    }

    #[test]
    fn parts_are_named_in_order_and_given_a_frame() {
        assert_eq!(PART_NAMES.len(), Part::HeapCopy as usize + 1);
        let mut us = [0; PARTS];
        let mut calls = [0; PARTS];
        us[Part::Owned as usize] = 20_000;
        calls[Part::Owned as usize] = 240;
        calls[Part::Cut as usize] = 20;
        assert_eq!(parts_text(&us, &calls, 20.0), "owned=1.00/12.0 cut=0.00/1.0");
        let before = PART_CALLS[Part::Trailing as usize].load(Ordering::Relaxed);
        timed(Part::Trailing, || std::thread::sleep(std::time::Duration::from_millis(2)));
        if parts_on() {
            assert!(PART_CALLS[Part::Trailing as usize].load(Ordering::Relaxed) > before);
        }
    }
}
