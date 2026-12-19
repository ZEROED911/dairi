//! Every build: how long reads waited for a worker, those the title was
//! blocked on apart from those read ahead, and how often the title's wait
//! moved reads up. One line with each report (`larp_gpu::on_every_report`):
//!
//! `dstorage queue: the last 5 s blocked=… p50_ms p99_ms max_ms ahead=… …
//! promotions promoted_running refused_blocked refused_ahead`
//!
//! The 2.4 playtest's summary had `dstorage_queue_most_ms=2069` and 43,270
//! blocked reads late, but no line said which reads waited: this one does.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

/// Quarter-octave buckets of microseconds: enough for 2^30 µs (about 18
/// minutes), each bound at most a fifth above what it holds.
const BUCKETS: usize = 4 * 31;

/// The bucket of `us`: the values below 4 their own, then four a doubling.
pub(super) fn bucket(us: u64) -> usize {
    if us < 4 {
        return us as usize;
    }
    let top = us.ilog2();
    let quarter = (us >> (top - 2)) & 3;
    (4 * top as usize + quarter as usize - 4).min(BUCKETS - 1)
}

/// The largest value bucket `at` holds.
pub(super) fn bound(at: usize) -> u64 {
    if at < 4 {
        return at as u64;
    }
    let top = (at + 4) / 4;
    let quarter = ((at + 4) % 4) as u64;
    ((4 + quarter + 1) << (top - 2)) - 1
}

struct Spread {
    counts: [AtomicU64; BUCKETS],
    most: AtomicU64,
}

impl Spread {
    const fn new() -> Self {
        Spread { counts: [const { AtomicU64::new(0) }; BUCKETS], most: AtomicU64::new(0) }
    }

    fn note(&self, us: u64) {
        self.counts[bucket(us)].fetch_add(1, Relaxed);
        self.most.fetch_max(us, Relaxed);
    }

    /// How many, the median's and 99th percentile's bounds and the worst,
    /// in microseconds; taken, so the next report starts afresh.
    fn take(&self) -> (u64, u64, u64, u64) {
        let counts: [u64; BUCKETS] = std::array::from_fn(|i| self.counts[i].swap(0, Relaxed));
        let most = self.most.swap(0, Relaxed);
        let (n, p50, p99) = quantiles(&counts);
        (n, p50.min(most), p99.min(most), most)
    }
}

/// How many, and the bounds of the buckets the median and the 99th
/// percentile fall in.
pub(super) fn quantiles(counts: &[u64]) -> (u64, u64, u64) {
    let n: u64 = counts.iter().sum();
    if n == 0 {
        return (0, 0, 0);
    }
    let at = |q: u64| {
        // The rank (1-based) of the q-th percentile, rounded up.
        let rank = (n * q).div_ceil(100).max(1);
        let mut seen = 0;
        for (i, &c) in counts.iter().enumerate() {
            seen += c;
            if seen >= rank {
                return bound(i);
            }
        }
        bound(counts.len() - 1)
    };
    (n, at(50), at(99))
}

static BLOCKED: Spread = Spread::new();
static AHEAD: Spread = Spread::new();
// Exclusive worker time of completed requests, in Phase order.
static STAGES: [AtomicU64; 5] = [const { AtomicU64::new(0) }; 5];
static COMPLETED: AtomicU64 = AtomicU64::new(0);
static MIP_NS: AtomicU64 = AtomicU64::new(0);

pub(super) fn mip_landed(spent: std::time::Duration) {
    MIP_NS.fetch_add(spent.as_nanos() as u64, Relaxed);
}

pub(super) fn stages(ns: [u64; 5]) {
    for (total, elapsed) in STAGES.iter().zip(ns) { total.fetch_add(elapsed, Relaxed); }
    COMPLETED.fetch_add(1, Relaxed);
}
/// Reads the title's first ask of a status moved up while they waited,
/// reads moved up while a worker held them, and starts refused for
/// staging space: blocked reads, reads ahead.
static PROMOTED: AtomicU64 = AtomicU64::new(0);
/// Followers of a shared decode, from join to its result (the fanout's
/// wait), and shared decodes promoted by a blocked follower.
static SHARED: Spread = Spread::new();
static SHARED_DEMANDED: AtomicU64 = AtomicU64::new(0);
static PROMOTED_RUNNING: AtomicU64 = AtomicU64::new(0);
static REFUSED: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// First asks of a status while pending, ever: a worker holding a read
/// ahead looks whether this moved since it took it.
static ASKS: AtomicU64 = AtomicU64::new(0);

/// A worker took a read that waited `waited` for one.
pub(super) fn queued(blocked: bool, waited: std::time::Duration) {
    let us = u64::try_from(waited.as_micros()).unwrap_or(u64::MAX);
    if blocked { BLOCKED.note(us) } else { AHEAD.note(us) }
}

/// The title's first ask of a status while pending moved `reads` up.
pub(super) fn asked(reads: usize) {
    ASKS.fetch_add(1, Relaxed);
    PROMOTED.fetch_add(reads as u64, Relaxed);
    larp_gpu::governor::storage_demand_changed();
}

/// First asks so far ([`asked`]).
pub(super) fn asks() -> u64 {
    ASKS.load(Relaxed)
}

/// The title began waiting on a read already held by a worker.
pub(super) fn promoted_running() {
    PROMOTED_RUNNING.fetch_add(1, Relaxed);
}

/// A follower waited `waited` for its shared decode's result.
pub(super) fn shared_waited(waited: std::time::Duration) {
    SHARED.note(u64::try_from(waited.as_micros()).unwrap_or(u64::MAX));
}

/// A blocked follower promoted the read-ahead leading its shared decode.
pub(super) fn shared_demanded() {
    SHARED_DEMANDED.fetch_add(1, Relaxed);
}

/// A start was refused for staging space.
pub(super) fn refused(blocked: bool) {
    REFUSED[usize::from(!blocked)].fetch_add(1, Relaxed);
}

/// The line (`larp_gpu::on_every_report`); none while no read ran.
pub(super) fn report() {
    let (bn, b50, b99, bmost) = BLOCKED.take();
    let (an, a50, a99, amost) = AHEAD.take();
    let promoted = PROMOTED.swap(0, Relaxed);
    let running = PROMOTED_RUNNING.swap(0, Relaxed);
    let refused = REFUSED.each_ref().map(|r| r.swap(0, Relaxed));
    let (sn, _, s99, smost) = SHARED.take();
    let demanded = SHARED_DEMANDED.swap(0, Relaxed);
    let completed = COMPLETED.swap(0, Relaxed);
    let mip_ns = MIP_NS.swap(0, Relaxed);
    let stage = STAGES.each_ref().map(|total| total.swap(0, Relaxed));
    if bn + an + completed == 0 && mip_ns == 0 && stage.iter().all(|&ns| ns == 0) {
        return;
    }
    let ms = |us: u64| us as f64 / 1e3;
    tracing::info!(
        blocked = bn,
        blocked_p50_ms = format!("{:.1}", ms(b50)),
        blocked_p99_ms = format!("{:.1}", ms(b99)),
        blocked_max_ms = format!("{:.1}", ms(bmost)),
        ahead = an,
        ahead_p50_ms = format!("{:.1}", ms(a50)),
        ahead_p99_ms = format!("{:.1}", ms(a99)),
        ahead_max_ms = format!("{:.1}", ms(amost)),
        promotions = promoted,
        promoted_running = running,
        refused_blocked = refused[0],
        refused_ahead = refused[1],
        shared_waits = sn,
        shared_p99_ms = format!("{:.1}", ms(s99)),
        shared_max_ms = format!("{:.1}", ms(smost)),
        shared_demanded = demanded,
        completed,
        read_worker_ms = format!("{:.1}", stage[0] as f64 / 1e6),
        inflate_worker_ms = format!("{:.1}", stage[1] as f64 / 1e6),
        unpack_worker_ms = format!("{:.1}", stage[2] as f64 / 1e6),
        write_worker_ms = format!("{:.1}", stage[3] as f64 / 1e6),
        store_worker_ms = format!("{:.1}", stage[4] as f64 / 1e6),
        mip_landing_worker_ms = format!("{:.1}", mip_ns as f64 / 1e6),
        "dstorage queue: the last 5 s"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bucket_bounds_what_it_holds_within_a_fifth() {
        let mut last = 0;
        for us in (0..5_000u64).chain([65_535, 1 << 20, 2_069_000, (1 << 30) - 1]) {
            let at = bucket(us);
            assert!(at >= last, "buckets rise with the value");
            last = at;
            let b = bound(at);
            assert!(b >= us, "{us} µs: bound {b} below it");
            assert!(b <= us + us / 4 + 1, "{us} µs: bound {b} too far above it");
            if at > 0 {
                assert!(bound(at - 1) < us, "{us} µs belongs in a lower bucket");
            }
        }
    }

    #[test]
    fn the_median_and_99th_come_from_the_counts() {
        let mut counts = [0u64; BUCKETS];
        assert_eq!(quantiles(&counts), (0, 0, 0));
        // 98 reads near 1 ms, two near 2 s.
        counts[bucket(1_000)] = 98;
        counts[bucket(2_000_000)] = 2;
        let (n, p50, p99) = quantiles(&counts);
        assert_eq!(n, 100);
        assert_eq!(p50, bound(bucket(1_000)));
        assert_eq!(p99, bound(bucket(2_000_000)));
    }
}
