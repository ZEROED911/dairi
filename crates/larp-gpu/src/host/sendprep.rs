//! Split a large immediate title submission at dependency-closed list
//! boundaries so the GPU can run one group while the CPU prepares the next.
//! Each group uses the normal late flight path. The title queue and host
//! submission locks keep the groups ordered across concurrent calls.
//!
//! A cut must keep unknown title writes and setup syncs in the first group.
//! Later preparations must neither change what an earlier preparation
//! reads nor consume writes produced by an earlier group's flight. Duplicate
//! title lists use the original batch so they share their detached recording.
//!
//! `LARP_SEND_AS_PREPARED` defaults to live. Set it to `0` or `off` to disable
//! splitting, or `report` to time proposed cuts in a single submission.
//! `LARP_SEND_AS_PREPARED_PARTS` allows two or three groups. The default three
//! target a quarter, a quarter and a half of the batch's preparation weight.
//!
//! Experiment, default off (`DAIRI_EXP_SENDPREP_CPU_BOUND=1` turns it on):
//! calls go whole while the last second was CPU-bound ([`cpu_bound_bypass`]).
//! It was on by default in v1.6.0 and lost: an A/B field run went from
//! 21.6 to 18.2 fps average, per-frame prep from 15.4 to 19.5 ms and severe
//! hitches from 10 to 26, as a call sent whole puts its whole preparation
//! in one stall where the split sends overlapped it with the card's work.

use std::cell::RefCell;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use super::Reuse;
use crate::object::This;

const OFF: u8 = 0;
const REPORT: u8 = 1;
const LIVE: u8 = 2;

/// A call below this weight (steps and 64 KiB units of bytes) is not split.
/// Defaults to 512 on <=12T CPUs to avoid over-splitting into 6-8 submits/frame
/// while CPU-bound, and 256 on larger CPUs (`LARP_SEND_AS_PREPARED_MIN_WEIGHT`).
fn min_weight() -> u64 {
    static MIN: OnceLock<u64> = OnceLock::new();
    *MIN.get_or_init(|| {
        std::env::var("LARP_SEND_AS_PREPARED_MIN_WEIGHT")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or_else(|| {
                let logical = crate::host::effective_frame_threads();
                if logical <= 12 { 512 } else { 256 }
            })
    })
}

/// `DAIRI_EXP_SENDPREP_CPU_BOUND`, read once (default off).
fn cpu_bound_exp() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        let on = crate::exp_flag("SENDPREP_CPU_BOUND");
        if on {
            tracing::info!(
                "send as prepared: DAIRI_EXP_SENDPREP_CPU_BOUND=1, calls go whole while a second's GPU wait is under \
                 {CPU_BOUND_GPU_WAIT_MS} ms and its prep over {CPU_BOUND_PREP_MS} ms a frame"
            );
        }
        on
    })
}

/// The host meter's last second, per frame: submission prep ms and the CPU's
/// wait for the GPU ms (`SUBMISSION_US`), as f32 bits (NaN before the first).
static LAST_PREP_MS: AtomicU32 = AtomicU32::new(u32::MAX);
static LAST_GPU_WAIT_MS: AtomicU32 = AtomicU32::new(u32::MAX);
/// Whether calls go whole now (the experiment, CPU-bound).
static BYPASSING: AtomicBool = AtomicBool::new(false);
/// Calls sent whole by the experiment, since the start.
static BYPASSED: AtomicU64 = AtomicU64::new(0);

/// CPU-bound: the CPU waited under this for the GPU a frame...
const CPU_BOUND_GPU_WAIT_MS: f32 = 0.5;
/// ...while preparing submissions took over this.
const CPU_BOUND_PREP_MS: f32 = 10.0;

/// Whether a call goes whole: the experiment on and the last second
/// CPU-bound. NaN (no second yet) never is.
fn cpu_bound_bypass(exp_on: bool, prep_ms: f32, gpu_wait_ms: f32) -> bool {
    exp_on && gpu_wait_ms < CPU_BOUND_GPU_WAIT_MS && prep_ms > CPU_BOUND_PREP_MS
}

/// The host meter's second (`host`'s `Meter`): per-frame prep and GPU-wait
/// ms. With the experiment on, says when calls start or stop going whole.
pub(crate) fn second(prep_ms: f64, gpu_wait_ms: f64) {
    LAST_PREP_MS.store((prep_ms as f32).to_bits(), Relaxed);
    LAST_GPU_WAIT_MS.store((gpu_wait_ms as f32).to_bits(), Relaxed);
    if !cpu_bound_exp() {
        return;
    }
    let now = cpu_bound_bypass(true, prep_ms as f32, gpu_wait_ms as f32);
    if BYPASSING.swap(now, Relaxed) != now {
        tracing::info!(
            prep_ms = format_args!("{prep_ms:.1}"),
            gpu_wait_ms = format_args!("{gpu_wait_ms:.1}"),
            sent_whole = BYPASSED.load(Relaxed),
            "send as prepared (DAIRI_EXP_SENDPREP_CPU_BOUND): {}",
            if now { "CPU-bound, calls go whole" } else { "not CPU-bound, calls split again" }
        );
    }
}

/// Boundaries looked at and found not closed, at most, in one call.
const MAX_TRIES: usize = 4;

/// The switch's value, read once.
fn mode() -> u8 {
    static MODE: OnceLock<u8> = OnceLock::new();
    *MODE.get_or_init(|| {
        let m = match std::env::var("LARP_SEND_AS_PREPARED").unwrap_or_default().trim().to_ascii_lowercase().as_str() {
            "0" | "off" => OFF,
            "report" => REPORT,
            _ => LIVE,
        };
        if m != OFF {
            FIRST_FRAME.store(crate::frame::current(), Relaxed);
            tracing::info!(
                mode = name(m),
                parts = parts(),
                min_weight = min_weight(),
                "send as prepared: {}",
                if m == REPORT {
                    "groups planned and timed, behaviour unchanged"
                } else {
                    "each group of a submission goes to the queue once prepared"
                }
            );
        }
        m
    })
}

fn name(m: u8) -> &'static str {
    match m {
        REPORT => "report",
        LIVE => "1",
        _ => "off",
    }
}

/// `LARP_SEND_AS_PREPARED_PARTS`: the most groups a call is split into.
/// Defaults to 2 on <=12T CPUs (cuts extra ExecuteCommandLists overhead while
/// still overlapping GPU work) and 3 on >12T CPUs.
fn parts() -> usize {
    static PARTS: OnceLock<usize> = OnceLock::new();
    *PARTS.get_or_init(|| {
        let default = if crate::host::effective_frame_threads() <= 12 {
            2usize
        } else {
            3usize
        };
        std::env::var("LARP_SEND_AS_PREPARED_PARTS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(default)
            .clamp(2, 3)
    })
}

// The counters, since the start.
const CALLS: usize = 0;
const SMALL: usize = 1;
const SPLIT: usize = 2;
const GROUPS: usize = 3;
const EARLY: usize = 4;
const ADVANCE_US: usize = 5;
const SUBMITS: usize = 6;
const OUTSIDE_US: usize = 7;
const PLAN_US: usize = 8;
// Cut-offs: a boundary where a cut was due and could not be made, by the
// first reason found (in this order).
const CUT_TWICE: usize = 9;
const CUT_RUN: usize = 10;
const CUT_TITLE_WRITE: usize = 11;
const CUT_READ_REFRESH: usize = 12;
const CUT_READ_FILL: usize = 13;
const CUT_READ_HOST: usize = 14;
const CUT_READ_COPY: usize = 15;
const MISSED: usize = 16;
const LATER_BLOCKED: usize = 17;
const UNMATCHED: usize = 18;
const ORDER_BAD: usize = 19;
const DEP_UNSENT: usize = 20;
const N: usize = 21;

static TOTAL: [AtomicU64; N] = [const { AtomicU64::new(0) }; N];
static FIRST_FRAME: AtomicU64 = AtomicU64::new(0);

fn add(i: usize, n: u64) {
    TOTAL[i].fetch_add(n, Relaxed);
}

/// Says a must-be-zero event, the first few times.
fn said(counter: &str, what: std::fmt::Arguments) {
    static SAID: AtomicU64 = AtomicU64::new(0);
    if SAID.fetch_add(1, Relaxed) < 40 {
        tracing::warn!("send as prepared (LARP_SEND_AS_PREPARED={}): {counter}: {what}", name(mode()));
    }
}

fn reason_name(r: usize) -> &'static str {
    match r {
        CUT_TWICE => "a list named twice",
        CUT_RUN => "a later list may write unknown title memory or order the submission across queues",
        CUT_TITLE_WRITE => "a later preparation writes what an earlier list reads",
        CUT_READ_REFRESH => "a later refresh of another copy over what an earlier list's shaders write",
        CUT_READ_FILL => "a later fill reads what an earlier list writes",
        CUT_READ_HOST => "a later read on the CPU of what an earlier list writes",
        CUT_READ_COPY => "a later title buffer copy touches what an earlier list writes",
        _ => "?",
    }
}

// Read kinds of a list's steps.
const K_REFRESH: u8 = 0;
const K_FILL: u8 = 1;
const K_HOST: u8 = 2;
const K_COPY: u8 = 3;

/// What a title list's host lists do at submission, as the checks need it.
#[derive(Default)]
struct Summary {
    weight: u64,
    /// A step that may write title memory anywhere.
    run: bool,
    /// What its steps read: (copy for a refresh, else 0; from; to; kind).
    reads: Vec<(usize, usize, usize, u8)>,
    /// What it writes for later preparation to see: shaders' declared
    /// writes, read-backs, card copies (owner, from, to; owner 0 matches
    /// every copy).
    writes: Vec<(usize, usize, usize)>,
    /// Title memory its buffer copies write (from, to).
    title_writes: Vec<(usize, usize)>,
}

/// Maximum retained element capacity per TLS scratch buffer in `sendprep`.
const SCRATCH_CAP: usize = 2048;

fn trim_vec<T>(v: &mut Vec<T>, pressed: bool) {
    v.clear();
    if pressed || v.capacity() > SCRATCH_CAP {
        *v = Vec::new();
    }
}

impl Summary {
    fn refresh(&mut self, copy: &std::sync::Arc<crate::shadow::Shadow>, from: usize, to: usize,
        can_plan: bool, line: Option<(&[(usize, usize)], &[(usize, usize, usize)])>) {
        let mine = std::sync::Arc::as_ptr(copy) as usize;
        self.reads.push((mine, from, to, K_REFRESH));
        if can_plan && let Some((w, by)) = line
            && super::touches_other(w, by, mine, from, to)
        {
            self.title_writes.push((from, to));
            for &(o, a, b) in by.iter().filter(|&&(o, a, b)| o != mine && a < to && from < b) {
                self.writes.push((o, a.max(from), b.min(to)));
            }
        }
    }

    fn accumulate_host(
        &mut self,
        h: &super::HostList,
        snapshots: &mut super::FastSet<usize>,
        line: Option<(&[(usize, usize)], &[(usize, usize, usize)])>,
    ) {
        use super::Step;
        let d = h.deferred();
        self.weight += 1;
        for step in &d.copies {
            self.weight += 1;
            match step {
                &Step::Copy(dst, src, len, _) => {
                    self.weight += (len >> 16) as u64;
                    self.reads.push((0, src, src + len, K_COPY));
                    self.reads.push((0, dst, dst + len, K_COPY));
                    self.title_writes.push((dst, dst + len));
                    // A copy may move to the card when it meets a flight.
                    self.writes.push((0, dst, dst + len));
                }
                &Step::Fill(_, src, len, _) => {
                    self.weight += (len >> 16) as u64;
                    self.reads.push((0, src, src + len, K_FILL));
                }
                &Step::HostRead(src, len, _) => self.reads.push((0, src, src + len, K_HOST)),
                Step::Refresh(copy, address, len, _) | Step::Exact(copy, address, len, _) => {
                    self.refresh(copy, *address, *address + *len, matches!(step, Step::Refresh(..)), line);
                }
                Step::HeapRefresh(spans) => {
                    if snapshots.insert(std::sync::Arc::as_ptr(spans).cast::<()>() as usize) {
                        self.weight += spans.len() as u64;
                        for (copy, from, to) in spans.iter() {
                            self.refresh(copy, *from as usize, *to as usize, !copy.only_held(), line);
                        }
                    }
                }
                Step::GpuWrite(copy, address, len) => {
                    self.writes.push((std::sync::Arc::as_ptr(copy) as usize, *address, *address + *len));
                }
                Step::Run(_) => self.run = true,
                Step::Host(_) => {}
            }
        }
        self.writes.extend(d.writes.iter().map(|&(at, _, len)| (0, at, at.saturating_add(len))));
        for &(_, at, [row, rows, pitch]) in d.backs.iter() {
            if row > 0 && rows > 0 {
                let span = rows.saturating_sub(1).saturating_mul(pitch).saturating_add(row);
                self.writes.push((0, at, at.saturating_add(span)));
            }
        }
    }
}

/// Reusable, capacity-bounded TLS scratch for `plan_with`, `cut_bounds_with`,
/// and `sent` so split submissions avoid per-call heap churn while yielding
/// memory back under pressure or after oversized spike batches.
#[derive(Default)]
struct PlanScratch {
    written: Vec<(usize, usize)>,
    by_copy: Vec<(usize, usize, usize)>,
    snapshots: super::FastSet<usize>,
    prefix: Prefix,
    more: Vec<(usize, usize, usize)>,
}

impl PlanScratch {
    fn finish(&mut self, pressed: bool) {
        trim_vec(&mut self.written, pressed);
        trim_vec(&mut self.by_copy, pressed);
        if pressed || self.snapshots.capacity() > SCRATCH_CAP {
            self.snapshots = super::FastSet::default();
        } else {
            self.snapshots.reuse();
        }
        self.prefix.trim(pressed);
        trim_vec(&mut self.more, pressed);
    }
}

thread_local! {
    static PLAN_SCRATCH: RefCell<PlanScratch> = RefCell::new(PlanScratch::default());
}

/// The prefix's writes and reads, joined, for the checks of what follows.
#[derive(Default)]
struct Prefix {
    written: Vec<(usize, usize)>,
    by_copy: Vec<(usize, usize, usize)>,
    read: Vec<(usize, usize)>,
}

impl Prefix {
    fn clear(&mut self) {
        self.written.clear();
        self.by_copy.clear();
        self.read.clear();
    }

    fn trim(&mut self, pressed: bool) {
        trim_vec(&mut self.written, pressed);
        trim_vec(&mut self.by_copy, pressed);
        trim_vec(&mut self.read, pressed);
    }

    fn take(&mut self, summaries: &[Summary]) {
        let writes = || summaries.iter().flat_map(|s| s.writes.iter().copied());
        super::join_ranges(&mut self.written, writes().map(|(_, a, b)| (a, b)));
        super::join_copy_ranges(&mut self.by_copy, writes());
        super::join_ranges(
            &mut self.read,
            summaries.iter().flat_map(|s| s.reads.iter().map(|&(_, a, b, _)| (a, b))),
        );
    }
}

/// Whether `copy`'s refresh of `[from, to)` meets a write of another copy
/// (owner 0, a read-back or a card copy of unknown copy, is another to every
/// copy: a copy is never at address 0).
fn meets_other(p: &Prefix, copy: usize, from: usize, to: usize) -> bool {
    super::touches_other(&p.written, &p.by_copy, copy, from, to)
}

/// Why `rest` is not closed against the prefix `p`, if it is not.
fn rest_reason(p: &Prefix, rest: &[Summary]) -> Option<usize> {
    if rest.iter().any(|s| s.run) {
        return Some(CUT_RUN);
    }
    if rest.iter().flat_map(|s| s.title_writes.iter()).any(|&(a, b)| super::touches(&p.read, a, b)) {
        return Some(CUT_TITLE_WRITE);
    }
    if p.written.is_empty() {
        return None;
    }
    for s in rest {
        for &(copy, a, b, kind) in &s.reads {
            let hit = match kind {
                K_REFRESH => meets_other(p, copy, a, b),
                _ => super::touches(&p.written, a, b),
            };
            if hit {
                return Some(match kind {
                    K_REFRESH => CUT_READ_REFRESH,
                    K_FILL => CUT_READ_FILL,
                    K_HOST => CUT_READ_HOST,
                    _ => CUT_READ_COPY,
                });
            }
        }
    }
    None
}

/// The groups of a call: title-list boundaries `[0, .., n]`, and per title
/// list its host lists' count.
struct Plan {
    bounds: Vec<usize>,
    hosts: Vec<usize>,
    summaries: Vec<Summary>,
}

/// Zero-allocation fast-path summary of a candidate batch before locking
/// `host.submitted`, cloning `line()`, or allocating `Summary` vectors.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct QuickProbe {
    total_weight: u64,
    prefix_weight: u64,
    last_blocks_cuts: bool,
}

/// Evaluates whether a batch probed without allocations can possibly split into
/// >= 2 valid groups. Returns `false` for trivial single-group calls (below
/// `threshold`, trailing `Step::Run`/`setup_sync` which forces `CUT_RUN` on
/// every cut `1..n`, or prefix `0..n-1` unable to reach the first split target).
#[inline]
fn can_ever_split(probe: QuickProbe, groups: usize, threshold: u64) -> bool {
    if probe.total_weight < threshold || probe.last_blocks_cuts {
        return false;
    }
    let first_target = probe.total_weight >> (groups.saturating_sub(1).max(1));
    probe.prefix_weight >= first_target
}

/// Fast zero-allocation batch probe using `visit_host_lists_of` so the ~487
/// small/single-group calls per 5s skip `Vec<&HostList>`, `FastSet`, `line()`
/// locking/cloning, and per-list `Summary` heap allocations completely.
fn quick_probe(lists: &[This], threshold: u64) -> QuickProbe {
    use super::Step;
    let n = lists.len();
    if n < 2 {
        return QuickProbe::default();
    }
    let last_list = lists[n - 1];
    let mut last_blocks_cuts = crate::list::has_setup_sync(last_list);
    if !last_blocks_cuts {
        crate::list::visit_host_lists_of(last_list, |h| {
            if h.deferred().copies.iter().any(|s| matches!(s, Step::Run(_))) {
                last_blocks_cuts = true;
                return false;
            }
            true
        });
    }
    if last_blocks_cuts {
        return QuickProbe { total_weight: threshold, prefix_weight: 0, last_blocks_cuts: true };
    }
    let mut total_weight = 0u64;
    let mut prefix_weight = 0u64;
    for (idx, &l) in lists.iter().enumerate() {
        let is_prefix = idx + 1 < n;
        crate::list::visit_host_lists_of(l, |h| {
            let d = h.deferred();
            let mut w = 1 + d.copies.len() as u64;
            for step in &d.copies {
                match step {
                    &Step::Copy(_, _, len, _) | &Step::Fill(_, _, len, _) => {
                        w += (len >> 16) as u64;
                    }
                    Step::HeapRefresh(spans) => {
                        w += spans.len() as u64;
                    }
                    _ => {}
                }
            }
            total_weight += w;
            if is_prefix {
                prefix_weight += w;
            }
            true
        });
    }
    QuickProbe { total_weight, prefix_weight, last_blocks_cuts: false }
}

/// Stack-only duplicate check for small slices (avoids `FastSet` heap alloc).
#[inline]
fn has_duplicate_list(lists: &[This]) -> bool {
    if lists.len() <= 8 {
        for i in 0..lists.len() {
            let a = lists[i];
            if a.is_null() {
                continue;
            }
            for &b in &lists[i + 1..] {
                if a == b {
                    return true;
                }
            }
        }
        return false;
    }
    let mut seen = super::FastSet::<This>::default();
    lists.iter().copied().filter(|list| !list.is_null()).any(|list| !seen.insert(list))
}

/// Plans the cuts of `lists` (the call's lists that run at once).
#[cfg(test)]
fn plan(lists: &[This]) -> Plan {
    plan_with(lists, min_weight(), true)
}

fn plan_with(lists: &[This], threshold: u64, need_counts: bool) -> Plan {
    let n = lists.len();
    if has_duplicate_list(lists) {
        add(CUT_TWICE, 1);
        return Plan { bounds: vec![0, n], hosts: Vec::new(), summaries: Vec::new() };
    }
    let mut scratch = PLAN_SCRATCH.take();
    scratch.written.clear();
    scratch.by_copy.clear();
    {
        let line = super::line();
        scratch.written.extend_from_slice(&line.written);
        scratch.by_copy.extend_from_slice(&line.by_copy);
    }
    let mut counts = if need_counts { Vec::with_capacity(n) } else { Vec::new() };
    let mut sums = Vec::with_capacity(n);
    for &list in lists {
        let mut s = Summary::default();
        scratch.snapshots.reuse();
        let mut count = 0usize;
        crate::list::visit_host_lists_of(list, |h| {
            count += 1;
            s.accumulate_host(h, &mut scratch.snapshots, Some((&scratch.written, &scratch.by_copy)));
            true
        });
        // Keep setup syncs in the first group because they order the whole
        // submission behind earlier work on the other queue.
        s.run |= crate::list::has_setup_sync(list);
        if need_counts {
            counts.push(count);
        }
        sums.push(s);
    }
    scratch.prefix.clear();
    let bounds = cut_bounds_with_prefix(&sums, parts(), threshold, &mut scratch.prefix);
    scratch.finish(crate::pressure::pressed());
    PLAN_SCRATCH.set(scratch);
    Plan { bounds, hosts: counts, summaries: sums }
}

#[cfg(test)]
fn cut_bounds(sums: &[Summary], groups: usize) -> Vec<usize> {
    cut_bounds_with(sums, groups, 256)
}

#[cfg(test)]
fn cut_bounds_with(sums: &[Summary], groups: usize, threshold: u64) -> Vec<usize> {
    let mut prefix = Prefix::default();
    cut_bounds_with_prefix(sums, groups, threshold, &mut prefix)
}

fn cut_bounds_with_prefix(sums: &[Summary], groups: usize, threshold: u64, prefix: &mut Prefix) -> Vec<usize> {
    let n = sums.len();
    let total: u64 = sums.iter().map(|s| s.weight).sum();
    if total < threshold {
        add(SMALL, 1);
        return vec![0, n];
    }
    let target_count = groups.saturating_sub(1);
    let mut stack_targets = [0u64; 3];
    let mut heap_targets = Vec::new();
    let targets: &[u64] = if target_count <= stack_targets.len() {
        for k in 1..groups {
            stack_targets[k - 1] = total >> (groups - k);
        }
        &stack_targets[..target_count]
    } else {
        heap_targets.extend((1..groups).map(|k| total >> (groups - k)));
        &heap_targets
    };
    let mut bounds = Vec::with_capacity(groups + 1);
    bounds.push(0);
    let mut t = 0;
    let mut weight = 0u64;
    prefix.clear();
    let mut covered = 0;
    let mut tries = 0;
    for j in 1..n {
        weight += sums[j - 1].weight;
        if t >= targets.len() {
            break;
        }
        if weight < targets[t] {
            continue;
        }
        prefix.take(&sums[covered..j]);
        covered = j;
        match rest_reason(prefix, &sums[j..]) {
            None => {
                bounds.push(j);
                while t < targets.len() && weight >= targets[t] {
                    t += 1;
                }
            }
            Some(why) => {
                add(why, 1);
                // Each look scans what follows: a few, then the rest goes
                // as one group.
                tries += 1;
                if tries >= MAX_TRIES {
                    break;
                }
            }
        }
    }
    add(MISSED, (targets.len() - t) as u64);
    bounds.push(n);
    bounds
}

/// The call this thread is sending, for the hooks in `Host::submit`.
struct Call {
    mode: u8,
    bounds: Vec<usize>,
    summaries: Vec<Summary>,
    /// Report: where each group's runs end in the one submission.
    run_ends: Vec<usize>,
    /// Live: the group being submitted.
    group: usize,
    /// The last group sent, and the fence value behind it.
    last_sent: Option<(usize, u64)>,
    /// Live: when each group was sent.
    sends: Vec<Instant>,
    /// The submission under way: its start, and each run's preparation's end.
    begun: Option<Instant>,
    prepared: Vec<Instant>,
}

thread_local! {
    static CALL: RefCell<Option<Call>> = const { RefCell::new(None) };
}

/// Clears this thread's call when the send is over, however it ends.
struct Clear;
impl Drop for Clear {
    fn drop(&mut self) {
        CALL.with(|c| *c.borrow_mut() = None);
    }
}

/// From `crate::queue`'s `submit_cut`, for the lists of a call that run at
/// once, sent ahead ([`super::late`]): `false` with the switch off (the
/// caller sends them as before), else they are sent here.
pub(crate) fn execute(host: &super::Host, lists: &[This], queue: usize) -> bool {
    let m = mode();
    if m == OFF {
        return false;
    }
    line_due();
    add(CALLS, 1);
    if lists.len() < 2 {
        add(SMALL, 1);
        return false;
    }
    if cpu_bound_exp() {
        let last = |v: &AtomicU32| f32::from_bits(v.load(Relaxed));
        if cpu_bound_bypass(true, last(&LAST_PREP_MS), last(&LAST_GPU_WAIT_MS)) {
            BYPASSED.fetch_add(1, Relaxed);
            return false;
        }
    }
    let threshold = min_weight();
    let probe = quick_probe(lists, threshold);
    if !can_ever_split(probe, parts(), threshold) {
        add(if probe.last_blocks_cuts { CUT_RUN } else { SMALL }, 1);
        return false;
    }
    let planning = Instant::now();
    let mut submitted = Some(host.submitted.lock().unwrap_or_else(|e| e.into_inner()));
    let plan = plan_with(lists, threshold, m == REPORT);
    add(PLAN_US, planning.elapsed().as_micros() as u64);
    let groups = plan.bounds.len() - 1;
    if groups == 1 {
        return false;
    }
    let _clear = Clear;
    if m == REPORT {
        let (taken, order) = crate::list::detach(lists);
        let mut run_ends = Vec::with_capacity(groups);
        let mut at = 0;
        for g in 0..groups {
            at += plan.hosts[plan.bounds[g]..plan.bounds[g + 1]].iter().sum::<usize>();
            run_ends.push(at);
        }
        if at == order.len() && order.iter().enumerate().all(|(i, &o)| i == o) {
            CALL.with(|c| {
                *c.borrow_mut() = Some(Call {
                    mode: m,
                    bounds: plan.bounds,
                    summaries: Vec::new(),
                    run_ends,
                    group: 0,
                    last_sent: None,
                    sends: Vec::new(),
                    begun: None,
                    prepared: Vec::new(),
                })
            });
        } else {
            add(UNMATCHED, 1);
        }
        drop(host.execute_late_group(taken, order, queue, [0; 2], submitted));
        return true;
    }
    CALL.with(|c| {
        *c.borrow_mut() = Some(Call {
            mode: m,
            bounds: plan.bounds.clone(),
            summaries: plan.summaries,
            run_ends: Vec::new(),
            group: 0,
            last_sent: None,
            sends: Vec::new(),
            begun: None,
            prepared: Vec::new(),
        })
    });
    for g in 0..groups {
        CALL.with(|c| {
            if let Some(call) = c.borrow_mut().as_mut() {
                call.group = g;
            }
        });
        let (taken, order) = crate::list::detach(&lists[plan.bounds[g]..plan.bounds[g + 1]]);
        submitted = host.execute_late_group(taken, order, queue, [0; 2], submitted);
    }
    drop(submitted);
    let sends = CALL.with(|c| c.borrow_mut().as_mut().map(|call| std::mem::take(&mut call.sends))).unwrap_or_default();
    add(GROUPS, sends.len() as u64);
    if sends.len() > 1 {
        add(SPLIT, 1);
        add(EARLY, (sends.len() - 1) as u64);
        let last = sends[sends.len() - 1];
        let advance: u64 = sends[..sends.len() - 1].iter().map(|&t| last.duration_since(t).as_micros() as u64).sum();
        add(ADVANCE_US, advance);
    }
    true
}

/// `Host::submit`, on entry.
pub(super) fn begin() {
    if mode() == OFF {
        return;
    }
    CALL.with(|c| {
        if let Some(call) = c.borrow_mut().as_mut() {
            call.begun = Some(Instant::now());
            call.prepared.clear();
        }
    });
}

/// `Host::submit`: a run's steps have run.
pub(super) fn prepared() {
    if mode() == OFF {
        return;
    }
    CALL.with(|c| {
        if let Some(call) = c.borrow_mut().as_mut() {
            call.prepared.push(Instant::now());
        }
    });
}

/// `Host::submit`: the submission's preparing waits for flights or settles
/// them (a read of what they write, a step that may write title memory, a
/// stale refresh under their writes, a fill's wait, the card's compare
/// results low). Counted for the later groups of a split call: the cost the
/// checks did not foresee.
pub(super) fn blocked() {
    if mode() != LIVE {
        return;
    }
    CALL.with(|c| {
        if let Some(call) = c.borrow().as_ref()
            && call.group > 0
        {
            add(LATER_BLOCKED, 1);
        }
    });
}

/// `Host::submit`: the group was sent with its fence signalled behind it.
pub(super) fn sent(sent: &super::Sent, runs: usize) {
    if mode() == OFF {
        return;
    }
    let super::Sent { queue, fence, back, backs, closed, .. } = sent;
    CALL.with(|c| {
        let mut c = c.borrow_mut();
        let Some(call) = c.as_mut() else { return };
        let now = Instant::now();
        if let Some(begun) = call.begun.take() {
            let outside = match (call.prepared.first(), call.prepared.last()) {
                (Some(&first), Some(&last)) => first.duration_since(begun) + now.duration_since(last),
                _ => now.duration_since(begun),
            };
            add(SUBMITS, 1);
            add(OUTSIDE_US, outside.as_micros() as u64);
        }
        if call.mode == REPORT {
            let groups = call.run_ends.len();
            add(GROUPS, groups as u64);
            if groups > 1 {
                add(SPLIT, 1);
                add(EARLY, (groups - 1) as u64);
            }
            if call.prepared.len() != runs || call.run_ends.last() != Some(&runs) {
                add(UNMATCHED, 1);
                return;
            }
            let advance: u64 = call.run_ends[..groups - 1]
                .iter()
                .filter(|&&end| end > 0)
                .map(|&end| now.duration_since(call.prepared[end - 1]).as_micros() as u64)
                .sum();
            add(ADVANCE_US, advance);
            return;
        }
        // Live: in order, above the group before.
        let g = call.group;
        if let Some((before, value)) = call.last_sent
            && (g <= before || *fence <= value)
        {
            add(ORDER_BAD, 1);
            said(
                "order_violations",
                format_args!("group {g} sent after group {before} (fence {fence} after {value}) on host queue {queue}"),
            );
        }
        call.last_sent = Some((g, *fence));
        call.sends.push(now);
        let end = call.bounds[g + 1];
        let rest = &call.summaries[end..];
        if rest.is_empty() {
            return;
        }
        // Check against this group's actual write ranges, including
        // the card copies that preparation added, reusing bounded TLS scratch.
        let mut scratch = PLAN_SCRATCH.take();
        scratch.prefix.clear();
        scratch.prefix.take(&call.summaries[call.bounds[g]..end]);
        scratch.more.clear();
        scratch.more.extend(
            back.iter()
                .flat_map(|(s, r)| {
                    let o = std::sync::Arc::as_ptr(s) as usize;
                    r.iter().map(move |&(a, b)| (o, a, b))
                })
                .chain(backs.iter().map(|&(a, b)| (0, a, b)))
                .chain(super::closed_in_line(closed)),
        );
        super::join_ranges(&mut scratch.prefix.written, scratch.more.iter().map(|&(_, a, b)| (a, b)));
        super::join_copy_ranges(&mut scratch.prefix.by_copy, scratch.more.iter().copied());
        if let Some(why) = rest_reason(&scratch.prefix, rest) {
            add(DEP_UNSENT, 1);
            said("sent_with_unsent_dependency", format_args!("group {g} of {}: {}", call.bounds.len() - 1, reason_name(why)));
        }
        scratch.finish(crate::pressure::pressed());
        PLAN_SCRATCH.set(scratch);
        add(PLAN_US, now.elapsed().as_micros() as u64);
    });
}

/// The interval's line every 5 s; called at each call with the switch on.
fn line_due() {
    static LINE_MS: AtomicU64 = AtomicU64::new(0);
    static SHOWN: Mutex<([u64; N], u64, u64)> = Mutex::new(([0; N], 0, 0));
    let now = super::now_ms();
    let last = LINE_MS.load(Relaxed);
    if now < last + 5_000 || LINE_MS.compare_exchange(last, now, Relaxed, Relaxed).is_err() {
        return;
    }
    let total: [u64; N] = std::array::from_fn(|i| TOTAL[i].load(Relaxed));
    let frame = crate::frame::current();
    let (d, frames, secs) = {
        let mut shown = SHOWN.lock().unwrap_or_else(|e| e.into_inner());
        let d: [u64; N] = std::array::from_fn(|i| total[i].saturating_sub(shown.0[i]));
        let since = if shown.2 == 0 { FIRST_FRAME.load(Relaxed) } else { shown.1 };
        let secs = (if shown.2 == 0 { 0 } else { now.saturating_sub(shown.2) }) as f64 / 1e3;
        *shown = (total, frame, now.max(1));
        (d, frame.saturating_sub(since).max(1) as f64, secs)
    };
    say(&d, frames, &format!("last {secs:.0} s"));
}

fn say(d: &[u64; N], frames: f64, when: &str) {
    let per = |n: u64| n as f64 / frames;
    let ms = |us: u64| us as f64 / 1e3 / frames;
    let outside = if d[SUBMITS] == 0 { 0.0 } else { d[OUTSIDE_US] as f64 / 1e3 / d[SUBMITS] as f64 };
    tracing::info!(
        "send as prepared (LARP_SEND_AS_PREPARED={}) {when}: frames={frames:.0} calls={} split_calls={} small_calls={} \
         groups_per_frame={:.2} sent_early_per_frame={:.2} ms_gained_per_frame={:.2} ({}) \
         outside_steps_ms_per_submission={outside:.3} submissions={} plan_check_ms_per_frame={:.3} \
         later_groups_waited_for_flights={} unmatched={}; cut-offs: named_twice={} run={} title_write={} read_refresh={} \
         read_fill={} read_host={} read_copy={} targets_missed={}; must be zero: order_violations={} \
         sent_with_unsent_dependency={}",
        name(mode()),
        d[CALLS],
        d[SPLIT],
        d[SMALL],
        per(d[GROUPS]),
        per(d[EARLY]),
        ms(d[ADVANCE_US]),
        if mode() == REPORT {
            "upper bound: planned groups' last list prepared to the send"
        } else {
            "early groups on the queue ahead of their call's last"
        },
        d[SUBMITS],
        ms(d[PLAN_US]),
        d[LATER_BLOCKED],
        d[UNMATCHED],
        d[CUT_TWICE],
        d[CUT_RUN],
        d[CUT_TITLE_WRITE],
        d[CUT_READ_REFRESH],
        d[CUT_READ_FILL],
        d[CUT_READ_HOST],
        d[CUT_READ_COPY],
        d[MISSED],
        d[ORDER_BAD],
        d[DEP_UNSENT],
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_bound_bypass_is_off_by_default_and_only_on_cpu_bound_seconds() {
        // Off by default: unset in this test run, calls keep being split.
        if std::env::var_os("DAIRI_EXP_SENDPREP_CPU_BOUND").is_none() {
            assert!(!cpu_bound_exp());
        }
        // Flag off: never, whatever the second was.
        for (prep, gpu) in [(20.5f32, 0.0f32), (84.2, 0.0), (3.0, 12.0), (f32::NAN, f32::NAN)] {
            assert!(!cpu_bound_bypass(false, prep, gpu));
        }
        // Flag on: the live CPU-bound second (prep 20.5 ms, GPU wait 0.0 ms) goes whole.
        assert!(cpu_bound_bypass(true, 20.5, 0.0));
        assert!(cpu_bound_bypass(true, 10.1, 0.49));
        // Waiting for the GPU, or light prep: split as before.
        assert!(!cpu_bound_bypass(true, 20.5, 0.5));
        assert!(!cpu_bound_bypass(true, 20.5, 6.0));
        assert!(!cpu_bound_bypass(true, 10.0, 0.0));
        assert!(!cpu_bound_bypass(true, 4.0, 0.0));
        // No second measured yet: split as before.
        assert!(!cpu_bound_bypass(true, f32::NAN, 0.0));
        assert!(!cpu_bound_bypass(true, 20.0, f32::NAN));
    }

    #[test]
    fn only_heavy_batches_are_split_at_title_list_boundaries() {
        let mut lists = [63, 64, 128].map(|weight| Summary { weight, ..Summary::default() });
        assert_eq!(cut_bounds(&lists, 3), [0, 3]);
        lists[0].weight += 1;
        assert_eq!(cut_bounds(&lists, 3), [0, 1, 2, 3]);
        assert_eq!(cut_bounds(&lists, 2), [0, 2, 3]);
    }

    #[test]
    fn duplicate_title_lists_keep_their_single_submission() {
        // The duplicate guard returns before the title lists are inspected.
        let list: This = std::ptr::dangling();
        assert_eq!(plan(&[list, list]).bounds, [0, 2]);
    }

    #[test]
    fn rejects_a_cut_with_a_dependency_in_either_direction() {
        let mut prefix = Prefix::default();
        prefix.take(&[Summary {
            reads: vec![(1, 10, 20, K_REFRESH)],
            writes: vec![(1, 30, 40)],
            ..Summary::default()
        }]);
        assert_eq!(rest_reason(&prefix, &[Summary { run: true, ..Summary::default() }]), Some(CUT_RUN));
        let write = Summary { title_writes: vec![(19, 22)], ..Summary::default() };
        assert_eq!(rest_reason(&prefix, &[write]), Some(CUT_TITLE_WRITE));
        for (kind, reason) in [(K_REFRESH, CUT_READ_REFRESH), (K_FILL, CUT_READ_FILL), (K_HOST, CUT_READ_HOST), (K_COPY, CUT_READ_COPY)] {
            let read = Summary { reads: vec![(2, 35, 45, kind)], ..Summary::default() };
            assert_eq!(rest_reason(&prefix, &[read]), Some(reason));
        }
        let read = Summary { reads: vec![(1, 35, 45, K_REFRESH), (0, 40, 50, K_HOST)], ..Summary::default() };
        assert_eq!(rest_reason(&prefix, &[read]), None);
    }

    #[test]
    fn small_call_fast_path_skips_trivial_single_groups_with_zero_violations() {
        // Below threshold -> trivial single group.
        assert!(!can_ever_split(
            QuickProbe { total_weight: 200, prefix_weight: 100, last_blocks_cuts: false },
            3,
            256,
        ));
        // Trailing Step::Run / setup_sync -> CUT_RUN blocks every cut 1..n.
        assert!(!can_ever_split(
            QuickProbe { total_weight: 1000, prefix_weight: 800, last_blocks_cuts: true },
            3,
            256,
        ));
        // Prefix weight below first split target (total >> (groups-1)) -> guaranteed 1 group.
        assert!(!can_ever_split(
            QuickProbe { total_weight: 1000, prefix_weight: 200, last_blocks_cuts: false },
            3,
            256,
        ));
        // Heavy splittable batch passes fast-path probe cleanly.
        assert!(can_ever_split(
            QuickProbe { total_weight: 1000, prefix_weight: 400, last_blocks_cuts: false },
            3,
            256,
        ));

        // Verify split groups maintain strictly monotonic order and zero unsent dependencies.
        let summaries = vec![
            Summary { weight: 200, writes: vec![(1, 0x1000, 0x2000)], ..Summary::default() },
            Summary { weight: 200, reads: vec![(2, 0x4000, 0x5000, K_HOST)], ..Summary::default() },
            Summary { weight: 400, reads: vec![(3, 0x8000, 0x9000, K_FILL)], ..Summary::default() },
        ];
        let bounds = cut_bounds_with(&summaries, 3, 256);
        assert!(bounds.len() >= 3);
        let mut last_group = None;
        for g in 0..(bounds.len() - 1) {
            if let Some(prev) = last_group {
                assert!(g > prev, "order_violations must remain 0");
            }
            last_group = Some(g);
            let mut prefix = Prefix::default();
            prefix.take(&summaries[bounds[g]..bounds[g + 1]]);
            let rest = &summaries[bounds[g + 1]..];
            if !rest.is_empty() {
                assert_eq!(rest_reason(&prefix, rest), None, "sent_with_unsent_dependency must remain 0");
            }
        }
    }

    #[test]
    fn plan_scratch_reuses_bounded_capacity_and_evicts_oversize_or_pressed() {
        let mut scratch = PlanScratch::default();
        scratch.written.reserve(64);
        scratch.by_copy.reserve(64);
        scratch.more.reserve(64);
        scratch.prefix.written.reserve(64);
        scratch.written.push((0, 16));
        scratch.finish(false);
        assert!(scratch.written.is_empty());
        assert!(scratch.written.capacity() >= 64);
        assert!(scratch.prefix.written.capacity() >= 64);

        // Oversized spike buffer is evicted on finish.
        scratch.written.reserve(SCRATCH_CAP + 512);
        scratch.more.reserve(SCRATCH_CAP + 512);
        scratch.finish(false);
        assert_eq!(scratch.written.capacity(), 0);
        assert_eq!(scratch.more.capacity(), 0);
        assert!(scratch.by_copy.capacity() >= 64);

        // Pressure evicts all scratch buffers.
        scratch.finish(true);
        assert_eq!(scratch.by_copy.capacity(), 0);
        assert_eq!(scratch.prefix.written.capacity(), 0);
    }
}

