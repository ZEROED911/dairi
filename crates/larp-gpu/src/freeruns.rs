//! Free runs of a buffer's units, first fit by address, with an index that
//! finds the first fitting run without walking the runs before it.
//!
//! `crate::pieces` places every piece at the lowest free address that has
//! room (low pieces keep a reserved buffer's mapped chunks few). It kept
//! its free space as a map of runs and walked it from the bottom for each
//! piece: a v2.1.0 trace put that walk (`BTreeMap<u32, u32>` iteration
//! under `pieces::State`) at 14% of the thread that makes pieces, a thread
//! preempted 1,900 times a second while it held the pieces' lock. A buffer
//! with no run long enough was walked whole before the next one was tried.
//!
//! Here the runs are the same map, and each [`GROUP`] units of the buffer
//! keep the length of the longest run that starts in them. A search reads
//! those lengths in address order and walks runs only in the first group
//! whose longest run fits: the run it finds is the one the walk from the
//! bottom finds (the first run that fits starts in the first group that
//! holds one), so where pieces go does not change. A buffer with no room
//! answers from the lengths alone. A group's length is made again from its
//! runs only when its longest run left and the group is read.

use std::collections::BTreeMap;

/// Units of a group of the index: 4,096 units of 256 bytes, 1 MiB.
const GROUP: u32 = 4096;

/// A buffer's free units: first unit → units, apart and not touching.
pub(crate) struct FreeRuns {
    runs: BTreeMap<u32, u32>,
    /// The longest run that starts in each group, where `stale` is clear.
    longest: Vec<u32>,
    /// Groups whose longest run left: `longest` is made again when read.
    stale: Vec<bool>,
}

impl FreeRuns {
    /// `units` free units from 0.
    pub(crate) fn new(units: u32) -> FreeRuns {
        let groups = units.div_ceil(GROUP).max(1) as usize;
        let mut free = FreeRuns { runs: BTreeMap::new(), longest: vec![0; groups], stale: vec![false; groups] };
        if units > 0 {
            free.insert(0, units);
        }
        free
    }

    fn group(first: u32) -> usize {
        (first / GROUP) as usize
    }

    fn insert(&mut self, first: u32, n: u32) {
        self.runs.insert(first, n);
        let g = Self::group(first);
        if !self.stale[g] && self.longest[g] < n {
            self.longest[g] = n;
        }
    }

    fn remove(&mut self, first: u32) -> Option<u32> {
        let n = self.runs.remove(&first)?;
        let g = Self::group(first);
        if n >= self.longest[g] {
            self.stale[g] = true;
        }
        Some(n)
    }

    /// The longest run that starts in group `g`.
    fn longest_in(&mut self, g: usize) -> u32 {
        if self.stale[g] {
            let from = g as u32 * GROUP;
            let to = from.saturating_add(GROUP);
            self.longest[g] = self.runs.range(from..to).map(|(_, &n)| n).max().unwrap_or(0);
            self.stale[g] = false;
        }
        self.longest[g]
    }

    /// `n` units from the first free run that has them (lowest address).
    pub(crate) fn take(&mut self, n: u32) -> Option<u32> {
        let g = (0..self.longest.len()).find(|&g| self.longest_in(g) >= n)?;
        let from = g as u32 * GROUP;
        let (&first, &len) = self.runs.range(from..).find(|&(_, &len)| len >= n)?;
        self.remove(first);
        if len > n {
            self.insert(first + n, len - n);
        }
        Some(first)
    }

    /// Units `[first, first + n)` free again, joined with their neighbours.
    pub(crate) fn give(&mut self, mut first: u32, mut n: u32) {
        if let Some((&a, &len)) = self.runs.range(..first).next_back()
            && a + len == first
        {
            self.remove(a);
            first = a;
            n += len;
        }
        if let Some(len) = self.remove(first + n) {
            n += len;
        }
        self.insert(first, n);
    }

    #[cfg(test)]
    fn runs(&self) -> Vec<(u32, u32)> {
        self.runs.iter().map(|(&a, &n)| (a, n)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The walk from the bottom `crate::pieces` did before (v2.2.0), the
    /// reference the index must agree with.
    fn take_by_walk(free: &mut BTreeMap<u32, u32>, n: u32) -> Option<u32> {
        let (&first, &len) = free.iter().find(|&(_, &len)| len >= n)?;
        free.remove(&first);
        if len > n {
            free.insert(first + n, len - n);
        }
        Some(first)
    }

    fn give_by_walk(free: &mut BTreeMap<u32, u32>, mut first: u32, mut n: u32) {
        if let Some((&a, &len)) = free.range(..first).next_back()
            && a + len == first
        {
            free.remove(&a);
            first = a;
            n += len;
        }
        if let Some(&len) = free.get(&(first + n)) {
            free.remove(&(first + n));
            n += len;
        }
        free.insert(first, n);
    }

    /// A small deterministic generator (xorshift64*).
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    const UNITS: u32 = ((256u64 << 20) - (1 << 20)) as u32 / 256;

    #[test]
    fn places_every_piece_where_the_walk_from_the_bottom_did() {
        for seed in [1u64, 7, 0xDEAD_BEEF, 42_424_242] {
            let mut rng = Rng(seed);
            let mut walk = BTreeMap::from([(0u32, UNITS)]);
            let mut index = FreeRuns::new(UNITS);
            let mut live: Vec<(u32, u32)> = Vec::new();
            for step in 0..12_000 {
                // Mostly small pieces, some large, as constants and vertex
                // copies are; releases in random order.
                let give_now = !live.is_empty() && (rng.below(100) < 45 || live.len() > 2_000);
                if give_now {
                    let (first, n) = live.swap_remove(rng.below(live.len() as u64) as usize);
                    give_by_walk(&mut walk, first, n);
                    index.give(first, n);
                } else {
                    let n = if rng.below(50) == 0 { 1 + rng.below(40_000) as u32 } else { 1 + rng.below(64) as u32 };
                    let a = take_by_walk(&mut walk, n);
                    let b = index.take(n);
                    assert_eq!(a, b, "seed {seed} step {step} n {n}");
                    if let Some(first) = a {
                        live.push((first, n));
                    }
                }
                if step % 997 == 0 {
                    assert_eq!(index.runs(), walk.iter().map(|(&a, &n)| (a, n)).collect::<Vec<_>>());
                }
            }
            assert_eq!(index.runs(), walk.iter().map(|(&a, &n)| (a, n)).collect::<Vec<_>>());
        }
    }

    /// The buffers the walk was slow on: tens of thousands of short runs.
    /// A search that finds no room must not walk them (the walk did, run by
    /// run, under the pieces' lock).
    #[test]
    fn a_full_buffer_answers_without_walking_its_runs() {
        let mut index = FreeRuns::new(UNITS);
        // Take everything in pieces of 2 units, then free every other one:
        // half a million runs of 2 units.
        let mut firsts = Vec::new();
        while let Some(first) = index.take(2) {
            firsts.push(first);
        }
        for first in firsts.iter().step_by(2) {
            index.give(*first, 2);
        }
        let runs = index.runs().len();
        assert!(runs > 200_000, "{runs}");
        // Every group's longest run is now known and fresh.
        assert_eq!(index.take(3), None);
        assert!(index.stale.iter().all(|s| !s));
        // A failed search reads only the groups' lengths: no group goes
        // stale, no run is removed.
        let before = index.runs().len();
        assert_eq!(index.take(4), None);
        assert_eq!(index.runs().len(), before);
        // The first fit is the lowest run.
        assert_eq!(index.take(2), Some(0));
    }

    /// Release-mode timing of the old walk against the index on a buffer of
    /// 100,000 short runs: `cargo test --release -p larp-gpu --lib
    /// freeruns::tests::time_against_the_walk -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn time_against_the_walk() {
        let mut walk = BTreeMap::from([(0u32, UNITS)]);
        let mut index = FreeRuns::new(UNITS);
        let mut firsts = Vec::new();
        for _ in 0..200_000 {
            let a = take_by_walk(&mut walk, 2).unwrap();
            index.take(2).unwrap();
            firsts.push(a);
        }
        for first in firsts.iter().step_by(2) {
            give_by_walk(&mut walk, *first, 2);
            index.give(*first, 2);
        }
        let rounds = 2_000;
        let t = std::time::Instant::now();
        for _ in 0..rounds {
            let a = take_by_walk(&mut walk, 8).unwrap();
            give_by_walk(&mut walk, a, 8);
        }
        let walk_ns = t.elapsed().as_nanos() as f64 / rounds as f64;
        let t = std::time::Instant::now();
        for _ in 0..rounds {
            let a = index.take(8).unwrap();
            index.give(a, 8);
        }
        let index_ns = t.elapsed().as_nanos() as f64 / rounds as f64;
        let t = std::time::Instant::now();
        for _ in 0..rounds {
            std::hint::black_box(take_by_walk(&mut walk, 1 << 20));
        }
        let walk_fail_ns = t.elapsed().as_nanos() as f64 / rounds as f64;
        let t = std::time::Instant::now();
        for _ in 0..rounds {
            std::hint::black_box(index.take(1 << 20));
        }
        let index_fail_ns = t.elapsed().as_nanos() as f64 / rounds as f64;
        println!(
            "take+give past 100k runs: walk {walk_ns:.0} ns, index {index_ns:.0} ns; no room: walk {walk_fail_ns:.0} ns, \
             index {index_fail_ns:.0} ns"
        );
    }
}
