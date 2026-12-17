//! Single presenter. No locks, allocations or clock reads at presentation.
//! Snapshot only on a fatal assertion. A concurrent frame may be omitted.
use std::sync::atomic::{
    AtomicU32, AtomicU64,
    Ordering::{Acquire, Relaxed, Release},
};

const CAP: usize = 16_384;
static TIMES: [AtomicU32; CAP] = [const { AtomicU32::new(0) }; CAP];
static HEAD: AtomicU64 = AtomicU64::new(0);
static LAST: AtomicU32 = AtomicU32::new(0);
static LONG: AtomicU64 = AtomicU64::new(0);
static OVER: AtomicU64 = AtomicU64::new(0);
static VARIANCE: AtomicU64 = AtomicU64::new(0);
static PRIVATE: AtomicU64 = AtomicU64::new(0);
static FREE: AtomicU64 = AtomicU64::new(0);

pub(crate) fn memory(private: u64, free: u64) {
    PRIVATE.store(private >> 20, Relaxed);
    FREE.store(free >> 20, Relaxed);
}

#[derive(Default)]
pub(crate) struct Moments {
    count: u64,
    mean: f64,
    m2: f64,
}

impl Moments {
    fn push(&mut self, us: u32) -> u64 {
        self.count += 1;
        let delta = f64::from(us) - self.mean;
        self.mean += delta / self.count as f64;
        self.m2 += delta * (f64::from(us) - self.mean);
        (self.m2 / self.count as f64).round() as u64
    }
}

pub(crate) fn enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| crate::enabled_by_default("LARP_FRAME_HISTORY"))
}

pub(crate) fn frame(moments: &mut Moments, us: u32) {
    if !enabled() {
        return;
    }
    VARIANCE.store(moments.push(us), Relaxed);
    let head = HEAD.load(Relaxed);
    TIMES[head as usize % CAP].store(us, Relaxed);
    HEAD.store(head.wrapping_add(1), Release);
    if us > 100_000 {
        LAST.store(us, Relaxed);
        LONG.fetch_add(1, Relaxed);
        if us > 250_000 {
            OVER.fetch_add(1, Relaxed);
        }
    }
}

pub(crate) fn summary() -> [u64; 3] {
    [
        VARIANCE.load(Relaxed),
        LONG.load(Relaxed),
        OVER.load(Relaxed),
    ]
}

fn recent(head: u64, ring: &[AtomicU32]) -> Vec<u32> {
    let mut times = Vec::new();
    let mut total = 0u64;
    for i in (head.saturating_sub(ring.len() as u64)..head).rev() {
        let us = ring[i as usize % ring.len()].load(Relaxed);
        times.push(us);
        total += u64::from(us);
        if total >= 30_000_000 {
            break;
        }
    }
    times.reverse();
    times
}

/// Uses only previously recorded values. Never queries drivers or the allocator's heaps.
pub fn assertion_note() -> String {
    if HEAD.load(Acquire) == 0 {
        return String::new();
    }
    format!(
        "assertion history private_mb={} free_commit_mb={} last_hitch_us={} dt_us={:?}",
        PRIVATE.load(Relaxed),
        FREE.load(Relaxed),
        LAST.load(Relaxed),
        recent(HEAD.load(Acquire), &TIMES)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wraps_in_order_and_preserves_the_boundary_interval() {
        let ring = [12_000_000, 3_000_000, 19_000_000, 17_000_000].map(AtomicU32::new);
        assert_eq!(recent(0, &ring), Vec::<u32>::new());
        assert_eq!(recent(6, &ring), [17_000_000, 12_000_000, 3_000_000]);
        assert_eq!(recent(7, &ring), [12_000_000, 3_000_000, 19_000_000]);
    }
    #[test]
    fn variance_distinguishes_identical_average_rates() {
        let mut m = Moments::default();
        assert_eq!(m.push(25_000), 0);
        assert_eq!(m.push(25_000), 0);
        let mut m = Moments::default();
        assert_eq!(m.push(10_000), 0);
        assert_eq!(m.push(40_000), 225_000_000);
    }
}
