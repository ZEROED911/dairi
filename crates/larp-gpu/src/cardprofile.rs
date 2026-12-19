//! The card's profile every 5 s (`DAIRI_CARD_PROFILE`, on unless 0): the
//! ten host lists that took the card longest by its own clock, each with
//! what it held, and the title's barriers over all lists.
//!
//! Each host list already takes a timestamp at its start and its close for
//! the card's busy time (`crate::cardzones::busy`). The profile adds no
//! timestamp: it counts, while a list is recorded, its draws and
//! dispatches, its ray-tracing structure builds and the title's barriers in
//! it ([`Profile`]), and names, at each change of pipeline, the pipeline
//! (its programs' hashes) and the draws' targets when they changed. When
//! the list lands, its span goes against the ten longest of the 5 s.
//!
//! Cost, stated: a draw or dispatch with the pipeline it had before adds
//! one count (two relaxed atomics); a change of pipeline takes an
//! uncontended lock and compares two words; a change of targets in a list
//! makes their name (one `GetDesc` and a short string). A landed list is
//! compared with the shortest of ten. Measured on the 2.5.1 field log's
//! figures (about 7000 draws and 130 lists a frame) this is well under
//! 0.1 ms of CPU a frame, spread over the recording threads.
//!
//! Barriers counted are the title's (`crate::barriers::title_groups` and its
//! waits for earlier work): the calls, their global barriers, how many of
//! those are a full wait (everything before, everything after), their
//! texture barriers and how many of those leave a texture in the common
//! layout. The layer's own waits are not counted.

use std::borrow::Cow;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};

/// Whether lists are profiled: on unless `DAIRI_CARD_PROFILE=0`, and only
/// while the card's busy time is measured.
#[inline(always)]
pub(crate) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::enabled_by_default("DAIRI_CARD_PROFILE")) && crate::cardzones::busy()
}

// Session totals and report deltas. Two relaxed adds per queue execution,
// one per combined prelude, timed list or compute submission. Never query
// the driver or acquire another lock on the submit path.
static TOTAL: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
static LAST: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];

pub(crate) fn totals() -> [u64; 5] {
    TOTAL.each_ref().map(|a| a.load(Relaxed))
}

pub(crate) fn executed(lists: usize) {
    TOTAL[0].fetch_add(1, Relaxed);
    TOTAL[1].fetch_add(lists as u64, Relaxed);
}

pub(crate) fn saved(calls: usize) {
    TOTAL[2].fetch_add(calls as u64, Relaxed);
}

pub(crate) fn compute_submitted() {
    TOTAL[4].fetch_add(1, Relaxed);
}

/// Barrier counts: calls, globals, full waits, textures, to common.
const BARRIER_KINDS: usize = 5;

/// What one host list held, counted while it was recorded.
#[derive(Default)]
pub(crate) struct Profile {
    draws: AtomicU32,
    dispatches: AtomicU32,
    builds: AtomicU32,
    foreign: AtomicU32,
    barriers: [AtomicU32; BARRIER_KINDS],
    /// The pipeline of the calls now, by key, and its calls in a row.
    run_key: AtomicU64,
    run_target: AtomicU64,
    run: AtomicU32,
    names: Mutex<Names>,
}

#[derive(Default)]
struct Names {
    /// The pipeline of the run now, and the longest run's with its calls.
    now: Cow<'static, str>,
    longest: (u32, Cow<'static, str>),
    /// The targets the draws were last given, by key, and their name; the
    /// first targets of the list.
    targets_key: u64,
    targets: Cow<'static, str>,
    first_targets: Cow<'static, str>,
    /// The targets of the longest run.
    longest_targets: Cow<'static, str>,
    /// Last compute dispatch and foreign/layer pass recorded in this list.
    last_compute: Cow<'static, str>,
    last_foreign: Cow<'static, str>,
}

impl Names {
    fn close_run(&mut self, run: u32) {
        if run > self.longest.0 {
            self.longest = (run, self.now.clone());
            self.longest_targets = self.targets.clone();
        }
    }
}

impl Profile {
    /// For a list taken into use again.
    pub(crate) fn reset(&self) {
        for a in [&self.draws, &self.dispatches, &self.builds, &self.foreign, &self.run] {
            a.store(0, Relaxed);
        }
        for b in &self.barriers {
            b.store(0, Relaxed);
        }
        self.run_key.store(0, Relaxed);
        self.run_target.store(0, Relaxed);
        *self.names.lock().unwrap_or_else(|e| e.into_inner()) = Names::default();
    }
}

/// A draw (`compute` false) or dispatch recorded into `list` with the
/// pipeline of key `key`; `pipeline` names it, `targets` the draws'
/// targets of key `targets_key`.
#[inline(always)]
pub(crate) fn call(
    list: &crate::host::HostList,
    compute: bool,
    key: u64,
    pipeline: impl FnOnce() -> Cow<'static, str>,
    targets_key: u64,
    targets: impl FnOnce() -> Cow<'static, str>,
) {
    if !on() {
        return;
    }
    let p = list.zones.profile();
    if compute { &p.dispatches } else { &p.draws }.fetch_add(1, Relaxed);
    let target = if compute { 0 } else { targets_key };
    if p.run_key.load(Relaxed) == key && p.run_target.load(Relaxed) == target {
        p.run.fetch_add(1, Relaxed);
        return;
    }
    let mut n = p.names.lock().unwrap_or_else(|e| e.into_inner());
    n.close_run(p.run.swap(1, Relaxed));
    p.run_key.store(key, Relaxed);
    p.run_target.store(target, Relaxed);
    n.now = pipeline();
    if compute {
        n.last_compute = n.now.clone();
    }
    if !compute && n.targets_key != targets_key {
        n.targets_key = targets_key;
        n.targets = targets();
        if n.first_targets.is_empty() {
            n.first_targets = n.targets.clone();
        }
    }
}

/// A ray-tracing structure build call recorded into `list`.
pub(crate) fn build(list: &crate::host::HostList) {
    if on() {
        list.zones.profile().builds.fetch_add(1, Relaxed);
    }
}

/// A foreign SDK or layer GPU pass (upscaler, denoiser, sharpener, RT build)
/// recorded into `list`.
pub(crate) fn foreign(list: &crate::host::HostList, name: &'static str) {
    if !on() {
        return;
    }
    let p = list.zones.profile();
    p.foreign.fetch_add(1, Relaxed);
    let mut n = p.names.lock().unwrap_or_else(|e| e.into_inner());
    n.close_run(p.run.swap(0, Relaxed));
    p.run_key.store(0, Relaxed);
    n.last_foreign = Cow::Borrowed(name);
}

/// The global barriers that wait for everything before and hold
/// everything after.
fn is_full(g: &crate::barriers::Global) -> bool {
    *g == crate::barriers::FULL
}

/// One call of the title's barriers recorded into `list`.
pub(crate) fn barriers(list: &crate::host::HostList, globals: &[crate::barriers::Global], textures: &[crate::barriers::Texture]) {
    if !on() {
        return;
    }
    let counts = count_barriers(globals, textures);
    let p = list.zones.profile();
    for (a, n) in p.barriers.iter().zip(counts) {
        a.fetch_add(n, Relaxed);
    }
}

/// `[calls, globals, full waits, textures, to common]` of one call.
fn count_barriers(globals: &[crate::barriers::Global], textures: &[crate::barriers::Texture]) -> [u32; BARRIER_KINDS] {
    [
        1,
        globals.len() as u32,
        globals.iter().filter(|g| is_full(g)).count() as u32,
        textures.len() as u32,
        textures.iter().filter(|t| t.layout[1] == crate::barriers::LAYOUT_COMMON).count() as u32,
    ]
}

/// One landed list for the report.
struct Entry {
    /// The list's span, start to close, in its queue's clock ticks.
    ticks: u64,
    queue: usize,
    draws: u32,
    dispatches: u32,
    builds: u32,
    foreign: u32,
    barriers: [u32; BARRIER_KINDS],
    pipeline: (u32, Cow<'static, str>),
    targets: Cow<'static, str>,
    last_compute: Cow<'static, str>,
    last_foreign: Cow<'static, str>,
    // Only for detailed card timing, never inferred from draw counts.
    spans: Vec<(Cow<'static, str>, u64)>,
}

struct Window {
    top: Vec<Entry>,
    barriers: [u64; BARRIER_KINDS],
    lists: u64,
}

static WINDOW: Mutex<Window> = Mutex::new(Window { top: Vec::new(), barriers: [0; BARRIER_KINDS], lists: 0 });

/// Lists kept for the report.
const TOP: usize = 10;

/// A list of `profile` landed on host queue `queue`, `ticks` of its clock
/// from its start to its close.
pub(crate) fn landed(
    queue: usize,
    profile: &Profile,
    ticks: u64,
    spans: impl Iterator<Item = (Cow<'static, str>, u64)>,
) {
    if !on() {
        return;
    }
    let barriers: [u32; BARRIER_KINDS] = std::array::from_fn(|i| profile.barriers[i].load(Relaxed));
    let mut w = WINDOW.lock().unwrap_or_else(|e| e.into_inner());
    w.lists += 1;
    if crate::cardzones::draws_by_pipeline() {
        TOTAL[3].fetch_add(1, Relaxed);
    }
    for (sum, n) in w.barriers.iter_mut().zip(barriers) {
        *sum += u64::from(n);
    }
    if w.top.len() == TOP && w.top.last().is_some_and(|last| last.ticks >= ticks) {
        return;
    }
    let mut n = profile.names.lock().unwrap_or_else(|e| e.into_inner());
    n.close_run(profile.run.swap(0, Relaxed));
    let targets = if n.longest_targets.is_empty() { n.first_targets.clone() } else { n.longest_targets.clone() };
    let entry = Entry {
        ticks,
        queue,
        draws: profile.draws.load(Relaxed),
        dispatches: profile.dispatches.load(Relaxed),
        builds: profile.builds.load(Relaxed),
        foreign: profile.foreign.load(Relaxed),
        barriers,
        pipeline: n.longest.clone(),
        targets,
        last_compute: n.last_compute.clone(),
        last_foreign: n.last_foreign.clone(),
        spans: if crate::cardzones::draws_by_pipeline() {
            spans.take(crate::cardzones::PROFILE_SPANS).collect()
        } else {
            Vec::new()
        },
    };
    drop(n);
    insert(&mut w.top, entry);
}

/// Milliseconds of `ticks` on a clock of `hz` (0: unknown).
fn ms(ticks: u64, hz: u64) -> f64 {
    if hz == 0 { 0.0 } else { ticks as f64 * 1e3 / hz as f64 }
}

/// Into the ten longest, longest first.
fn insert(top: &mut Vec<Entry>, entry: Entry) {
    let at = top.partition_point(|e| e.ticks >= entry.ticks);
    if at >= TOP {
        return;
    }
    top.insert(at, entry);
    top.truncate(TOP);
}

fn entry_text(e: &Entry, hz: [u64; 2]) -> String {
    let [calls, globals, full, textures, common] = e.barriers;
    let mut text = format!(
        "{:.2}ms {} draws={} dispatches={} rt_builds={} barriers={calls}(globals={globals} full={full} textures={textures} to_common={common})",
        ms(e.ticks, hz[e.queue.min(1)]),
        ["graphics", "compute"][e.queue.min(1)],
        e.draws,
        e.dispatches,
        e.builds,
    );
    if !e.targets.is_empty() {
        text.push_str(&format!(" targets=\"{}\"", e.targets));
    }
    if !e.pipeline.1.is_empty() {
        text.push_str(&format!(" longest_run={}x\"{}\"", e.pipeline.0, e.pipeline.1));
    }
    if e.dispatches > 0 && !e.last_compute.is_empty() && !e.pipeline.1.starts_with("compute") {
        text.push_str(&format!(" compute=\"{}\"", e.last_compute));
    }
    if e.foreign > 0 && !e.last_foreign.is_empty() {
        text.push_str(&format!(" foreign=\"{}\"", e.last_foreign));
    }
    if !e.spans.is_empty() {
        use std::fmt::Write;
        if let Some((max_name, max_ticks)) = e.spans.iter().max_by_key(|(_, t)| *t) {
            let _ = write!(text, " max_span_us={:.0}\"{max_name}\"", ms(*max_ticks, hz[e.queue.min(1)]) * 1e3);
        }
        // Only report measured intervals. The longest run by count need
        // not be the most expensive, and the profile can be truncated.
        if !e.pipeline.1.is_empty() {
            let mut runs = 0;
            let mut total = 0u64;
            for (name, ticks) in &e.spans {
                if *name == e.pipeline.1 {
                    runs += 1;
                    total = total.saturating_add(*ticks);
                }
            }
            if runs != 0 {
                let _ = write!(text, " pipeline_spans={runs} pipeline_span_us={:.0}", ms(total, hz[e.queue.min(1)]) * 1e3);
            }
        }
        text.push_str(" first_spans_us=[");
        for (i, (name, ticks)) in e.spans.iter().enumerate() {
            if i != 0 {
                text.push_str(", ");
            }
            let _ = write!(text, "{:.0} {name}", ms(*ticks, hz[e.queue.min(1)]) * 1e3);
        }
        text.push(']');
    }
    text
}

/// The last 5 s: a line, and the window back to empty. From the report
/// thread; `frames` presented in the 5 s.
pub(crate) fn report(frames: f64) {
    if !on() {
        return;
    }
    let w = std::mem::replace(
        &mut *WINDOW.lock().unwrap_or_else(|e| e.into_inner()),
        Window { top: Vec::new(), barriers: [0; BARRIER_KINDS], lists: 0 },
    );
    if w.lists == 0 {
        return;
    }
    let frames = frames.max(1.0);
    let per = |n: u64| format!("{:.1}", n as f64 / frames);
    let hz = [0, 1].map(|q| crate::host::host().and_then(|h| h.queue_clock(q)).map_or(0, |(_, hz)| hz));
    let top: Vec<String> = w.top.iter().enumerate().map(|(i, e)| format!("{}) {}", i + 1, entry_text(e, hz))).collect();
    let totals = totals();
    let [executes, submitted_lists, saved, timed, compute] =
        std::array::from_fn(|i| totals[i].saturating_sub(LAST[i].swap(totals[i], Relaxed)));
    tracing::info!(
        queue_executes_per_frame = per(executes),
        queue_lists_per_frame = per(submitted_lists),
        barrier_calls_saved_per_frame = per(saved),
        profile_timed_lists = timed,
        compute_submissions = compute,
        lists_per_frame = per(w.lists),
        barrier_calls_per_frame = per(w.barriers[0]),
        globals_per_frame = per(w.barriers[1]),
        full_waits_per_frame = per(w.barriers[2]),
        texture_barriers_per_frame = per(w.barriers[3]),
        to_common_per_frame = per(w.barriers[4]),
        top = %top.join(" | "),
        "card profile: the last 5 s (the ten longest host lists by the card's clock; the title's barriers; DAIRI_CARD_PROFILE=0 turns it off)"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(ticks: u64) -> Entry {
        Entry {
            ticks,
            queue: 0,
            draws: 1,
            dispatches: 0,
            builds: 0,
            foreign: 0,
            barriers: [0; BARRIER_KINDS],
            pipeline: (0, Cow::Borrowed("")),
            targets: Cow::Borrowed(""),
            last_compute: Cow::Borrowed(""),
            last_foreign: Cow::Borrowed(""),
            spans: Vec::new(),
        }
    }

    #[test]
    fn repeated_pipeline_counts_only_its_measured_intervals() {
        let mut e = entry(100);
        e.pipeline = (4, Cow::Borrowed("pair"));
        e.spans = vec![("pair".into(), 12), ("other".into(), 60), ("pair".into(), 8)];
        assert!(entry_text(&e, [1_000_000; 2]).contains("pipeline_spans=2 pipeline_span_us=20 "));
    }

    #[test]
    fn mixed_list_keeps_dispatch_times_separate_from_longest_run() {
        let mut e = entry(8200);
        e.dispatches = 2;
        e.foreign = 1;
        e.pipeline = (1, Cow::Borrowed("draws: pixel 1"));
        e.last_compute = Cow::Borrowed("compute 2");
        e.last_foreign = Cow::Borrowed("layer: DLSS upscale");
        e.spans = vec![
            (Cow::Borrowed("draws: pixel 1"), 100),
            (Cow::Borrowed("compute 2"), 7500),
            (Cow::Borrowed("compute 3"), 600),
        ];
        let line = entry_text(&e, [1_000_000, 1]);
        assert!(line.contains("compute=\"compute 2\""), "{line}");
        assert!(line.contains("foreign=\"layer: DLSS upscale\""), "{line}");
        assert!(line.contains("max_span_us=7500\"compute 2\""), "{line}");
        assert!(line.contains("first_spans_us=[100 draws: pixel 1, 7500 compute 2, 600 compute 3]"), "{line}");
    }

    #[test]
    fn the_ten_longest_lists_are_kept_longest_first() {
        let mut top = Vec::new();
        for ticks in [3, 1, 7, 2, 9, 4, 8, 6, 5, 10, 0, 11] {
            insert(&mut top, entry(ticks));
        }
        let kept: Vec<u64> = top.iter().map(|e| e.ticks).collect();
        assert_eq!(kept, [11, 10, 9, 8, 7, 6, 5, 4, 3, 2]);
    }

    #[test]
    fn the_longest_run_of_one_pipeline_names_the_list() {
        let mut n = Names { now: Cow::Borrowed("vs 1 + ps 2"), targets: Cow::Borrowed("draws 8x8, 1 target"), ..Default::default() };
        n.close_run(5);
        n.now = Cow::Borrowed("cs 3");
        n.targets = Cow::Borrowed("other");
        n.close_run(2);
        assert_eq!(n.longest, (5, Cow::Borrowed("vs 1 + ps 2")));
        assert_eq!(n.longest_targets, "draws 8x8, 1 target");
    }

    #[test]
    fn full_waits_and_textures_left_common_are_told_apart() {
        use crate::barriers::{FULL, Global};
        let other = Global { sync: [1, 1], access: [8, 8] };
        let counts = count_barriers(&[FULL, other, FULL], &[]);
        assert_eq!(counts, [1, 3, 2, 0, 0]);
        let e = Entry { barriers: [2, 3, 1, 4, 1], ..entry(1500) };
        let text = entry_text(&e, [1_000_000, 0]);
        assert!(text.starts_with("1.50ms graphics"), "{text}");
        assert!(text.contains("barriers=2(globals=3 full=1 textures=4 to_common=1)"), "{text}");
    }
}
