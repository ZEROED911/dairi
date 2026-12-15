//! Memory pressure: what the layer gives back when the PC runs out of
//! commit, judged every memory line (five seconds, `crate::memline`).
//!
//! **Why.** A v2.1.0 session on a 32 GB PC ran with the system's free
//! commit at 0.6 to 2 GB for most of two hours, with private bytes at
//! 31-35 GB against a "ceiling" of 19.6 GB that nothing acted on, and its
//! long hitches came with 100,000 to 270,000 page faults each. Two things
//! were not known then and are now:
//! - The card's memory is in the private bytes. On NVIDIA's driver every
//!   buffer, heap and texture made on the card is committed private memory
//!   of the process (measured: a 512 MiB card buffer raises the private
//!   bytes by 513 MB, and the address space walk sees it). So the private
//!   bytes cannot be held to a share of the PC's RAM: on a 16 GB card a
//!   full card is 15 GB of them. What the RAM holds is the private bytes
//!   less the card's own memory in use ([`cpu_private`]).
//! - The layer holds memory it can give back at once: free pages of the
//!   streamed arena it keeps committed (`crate::pager`), the DirectStorage
//!   decoded working set (`larp-hle`, up to 1 GB on a 32 GB PC), and the
//!   freed pages its allocator keeps (`apps/larp`, mimalloc).
//!
//! **What it does.** Pressure begins when the system's free commit falls
//! under [`PRESS_COMMIT_FREE`] or the RAM's share ([`cpu_private`]) passes
//! the ceiling (`crate::pipeline` `compile_commit_ceiling`), and ends when
//! the free commit is back over [`RELEASE_COMMIT_FREE`] and the share is
//! back under nine tenths of the ceiling ([`step`]: no flapping between
//! lines). While it lasts the arena keeps no free page committed, and each
//! line asks every giver ([`on_pressure`]) to give back what it can. Nothing
//! the title or a draw needs is given back: only caches that are made again
//! on a miss.
//!
//! The session summary says it: `pressure_lines` (lines under pressure),
//! `pressure_given_mb` (what the givers said they gave back) and
//! `cpu_private_mb_most` (the RAM's share at its most).

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};

/// Free commit under which pressure begins, and over which it may end.
pub(crate) const PRESS_COMMIT_FREE: u64 = 3 << 30;
pub(crate) const RELEASE_COMMIT_FREE: u64 = 5 << 30;

/// Whether pressure holds after a line: from whether it held, the system's
/// free commit (0: not known), the RAM's share of the private bytes and
/// the ceiling (0: none).
pub(crate) fn step(pressed: bool, commit_free: u64, cpu_private: u64, ceiling: u64) -> bool {
    let commit_known = commit_free > 0;
    let hot = (commit_known && commit_free < PRESS_COMMIT_FREE) || (ceiling > 0 && cpu_private > ceiling);
    let cool = (!commit_known || commit_free >= RELEASE_COMMIT_FREE)
        && (ceiling == 0 || u128::from(cpu_private) * 10 <= u128::from(ceiling) * 9);
    if pressed { !cool } else { hot }
}

/// The private bytes the PC's RAM holds: `private` less the card's own
/// memory in use (`card_used`), which the driver commits in the process
/// too (module comment).
pub(crate) fn cpu_private(private: u64, card_used: u64) -> u64 {
    private.saturating_sub(card_used)
}

/// The card memory in use that the process's private bytes hold, on an
/// adapter of `vendor`: all of it on NVIDIA (a probe on its driver: every
/// buffer, heap and texture on the card raised the private bytes by its
/// size); none assumed elsewhere, where no probe has shown it, so the
/// private bytes are judged whole as in 2.2.0.
pub(crate) fn card_in_private(vendor: u32, card_used: u64) -> u64 {
    if vendor == crate::cardmem::VENDOR_NVIDIA { card_used } else { 0 }
}

/// A giver: called with `true` at each line under pressure and once with
/// `false` when it ends; returns the bytes it gave back.
pub type Giver = fn(bool) -> u64;

static GIVERS: Mutex<Vec<Giver>> = Mutex::new(Vec::new());

/// Adds a giver (`larp-hle`'s DirectStorage cache, `apps/larp`'s allocator).
pub fn on_pressure(giver: Giver) {
    GIVERS.lock().unwrap_or_else(|e| e.into_inner()).push(giver);
}

static PRESSED: AtomicBool = AtomicBool::new(false);
static LINES: AtomicU64 = AtomicU64::new(0);
static GIVEN: AtomicU64 = AtomicU64::new(0);
static CPU_PRIVATE_MOST: AtomicU64 = AtomicU64::new(0);

/// The session summary's `pressure_lines`, `pressure_given_mb` (bytes) and
/// `cpu_private_mb_most` (bytes).
pub(crate) fn summary() -> [u64; 3] {
    [LINES.load(Relaxed), GIVEN.load(Relaxed), CPU_PRIVATE_MOST.load(Relaxed)]
}

/// The givers a line runs, and what they gave: with the arena's own.
fn give(pressed: bool, givers: &[Giver], arena: impl FnOnce(bool) -> u64) -> u64 {
    let mut given = arena(pressed);
    for g in givers {
        given = given.saturating_add(g(pressed));
    }
    given
}

/// A memory line's figures: judges pressure and gives back under it.
pub(crate) fn line(private: u64, commit_free: u64) {
    let card_used = crate::cardmem::figures().map_or(0, |f| f.used);
    let cpu = cpu_private(private, card_in_private(crate::cardmem::vendor(), card_used));
    CPU_PRIVATE_MOST.fetch_max(cpu, Relaxed);
    let ceiling = crate::pipeline::commit_ceiling();
    let was = PRESSED.load(Relaxed);
    let now = step(was, commit_free, cpu, ceiling);
    if now != was {
        PRESSED.store(now, Relaxed);
        tracing::info!(
            commit_free_mb = commit_free >> 20,
            private_mb = private >> 20,
            card_mb = card_used >> 20,
            ram_share_mb = cpu >> 20,
            ceiling_mb = ceiling >> 20,
            "memory pressure {}: the layer {} its caches",
            if now { "began" } else { "ended" },
            if now { "gives back" } else { "refills" }
        );
    }
    if !now && !was {
        return;
    }
    if now {
        LINES.fetch_add(1, Relaxed);
    }
    let givers = GIVERS.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let given = give(now, &givers, crate::pager::pressure);
    GIVEN.fetch_add(given, Relaxed);
    if now && given > 0 {
        tracing::info!(given_mb = given >> 20, "memory pressure: given back");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GB: u64 = 1 << 30;

    #[test]
    fn only_nvidia_card_memory_is_taken_out_of_the_private_bytes() {
        let gib = 1u64 << 30;
        // The 32 GB session: 24 GB private of which 12 GB the card's.
        assert_eq!(cpu_private(24 * gib, card_in_private(0x10de, 12 * gib)), 12 * gib);
        // AMD, Intel, not known yet: judged whole, as in 2.2.0.
        for vendor in [0x1002, 0x8086, 0] {
            assert_eq!(cpu_private(24 * gib, card_in_private(vendor, 12 * gib)), 24 * gib);
        }
    }

    #[test]
    fn pressure_begins_low_on_commit_or_over_the_ceiling_and_ends_only_well_clear() {
        let ceiling = 19 * GB;
        // The v2.1.0 session's figures: 2 GB of commit free, 33 GB private
        // of which 13 GB the card's: under pressure for the commit alone.
        let cpu = cpu_private(33 * GB, 13 * GB);
        assert_eq!(cpu, 20 * GB);
        assert!(step(false, 2 * GB, 12 * GB, ceiling));
        // The RAM's share over the ceiling, commit plentiful: pressure.
        assert!(step(false, 40 * GB, cpu, ceiling));
        // Neither: none. The private bytes with the card in them would have
        // been "over" for the whole session; the share is not.
        assert!(!step(false, 8 * GB, cpu_private(33 * GB, 16 * GB), ceiling));
        // Hysteresis: 4 GB free holds pressure that began, starts none.
        assert!(step(true, 4 * GB, 10 * GB, ceiling));
        assert!(!step(false, 4 * GB, 10 * GB, ceiling));
        // Ends with 5 GB free and the share under 90% of the ceiling.
        assert!(!step(true, 5 * GB, 17 * GB, ceiling));
        assert!(step(true, 5 * GB, 18 * GB, ceiling));
        // Nothing known: no pressure, and pressure that held ends.
        assert!(!step(false, 0, 0, 0));
        assert!(!step(true, 0, 0, 0));
    }

    #[test]
    fn every_giver_is_asked_and_what_they_give_adds_up() {
        static ASKED: AtomicU64 = AtomicU64::new(0);
        fn a(pressed: bool) -> u64 {
            ASKED.fetch_add(1, Relaxed);
            if pressed { 100 } else { 0 }
        }
        fn b(pressed: bool) -> u64 {
            ASKED.fetch_add(1, Relaxed);
            if pressed { 20 } else { 0 }
        }
        let mut arena_asked = None;
        assert_eq!(give(true, &[a, b], |p| {
            arena_asked = Some(p);
            3
        }), 123);
        assert_eq!(arena_asked, Some(true));
        assert_eq!(ASKED.load(Relaxed), 2);
        assert_eq!(give(false, &[a, b], |_| 0), 0);
        assert_eq!(ASKED.load(Relaxed), 4);
    }
}
