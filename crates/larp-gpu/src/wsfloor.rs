//! The working-set floor: the process asks Windows to keep most of the
//! pages it uses in RAM, judged every memory line (`crate::memline`).
//!
//! **Why.** In the v2.3.0 playtest the process faulted 40,000 to 100,000
//! pages a second with no page read from disk (`hard_faults_per_s=0`), and
//! its long frames were held by paging (the watcher's `Paging` cause, up to
//! 17 threads of ours in a page fault at once; the 6.8 s freeze faulted
//! 483,743 pages). Soft faults with no disk read are pages Windows took
//! out of the working set (trimmed to the standby list or compressed by
//! the memory manager) and gave back on the next touch, each under the
//! process's working-set lock. Windows trims a process above its minimum
//! working set before one at it, and the default minimum is a few
//! megabytes, so the game's 15 GB were trimmed as readily as an idle
//! program's.
//!
//! **What it does.** Each line sets a soft minimum ([`floor`]): seven
//! eighths of the working set now, at most half the RAM and never more
//! than leaves 10 GB to the rest of the PC. "Soft" (`QUOTA_LIMITS_HARDWS_*`
//! disabled): it is a preference, Windows still trims below it when the PC
//! itself runs short, and the floor then steps down by a quarter a line
//! while less than [`LOW_AVAIL`] of RAM is free. It costs no commit: only
//! which pages Windows takes first. `DAIRI_WS_FLOOR=0` turns it off.
//!
//! **Early step-down (2.5).** The 2.4 playtest held about 4 GB free for
//! most of the session with a 14 GB floor, and the upscaler's feature
//! creation then paged (the 10 s hitch): the floor kept the game's pages
//! while the driver's new ones had nowhere cheap to go. Under
//! [`EARLY_AVAIL`] free the floor now no longer rises and steps down an
//! eighth a line, before the PC is short rather than after. A floor never
//! touches a page itself: raising the minimum faults nothing in, lowering
//! it trims nothing at once; it only orders what Windows takes first.
//!
//! The session summary says `ws_floor_mb_most`.

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};

const MB: u64 = 1 << 20;
const GB: u64 = 1 << 30;
/// Under this much free RAM the floor steps down a quarter a line, so the
/// PC can breathe.
pub(crate) const LOW_AVAIL: u64 = GB;
/// Under this much free RAM the floor no longer rises and steps down an
/// eighth a line: room for a burst of new pages (a driver's, a load's).
pub(crate) const EARLY_AVAIL: u64 = 4 * GB;
/// RAM always left to the rest of the PC.
const LEFT_TO_PC: u64 = 10 * GB;
/// No floor under this: the default minimum is as good.
const LEAST: u64 = GB;
/// A floor is set again only when it moves this much.
const STEP: u64 = 256 * MB;

/// The floor for a working set of `ws` bytes on a PC of `total` bytes of
/// RAM with `avail` free, the floor being `was` (0: none).
pub(crate) fn floor(ws: u64, total: u64, avail: u64, was: u64) -> u64 {
    let cap = (total / 2).min(total.saturating_sub(LEFT_TO_PC));
    let want = (ws / 8 * 7).min(cap);
    let next = if avail > 0 && avail < LOW_AVAIL {
        (was / 4 * 3).min(want)
    } else if avail > 0 && avail < EARLY_AVAIL && was > 0 {
        (was / 8 * 7).min(want)
    } else {
        want
    };
    let next = next / STEP * STEP;
    if next < LEAST { 0 } else { next }
}

/// Whether a floor `next` is worth asking Windows for over `was`.
pub(crate) fn moved(was: u64, next: u64) -> bool {
    was.abs_diff(next) >= STEP || (next == 0) != (was == 0)
}

/// The minimum and maximum to ask Windows for: the floor `next` (with no
/// floor, Windows' own minimum `default_min` read at the start) and always
/// the RAM `total` as the (soft) maximum; `None` where the default could
/// not be read. The maximum never goes back down: on the build machine
/// lowering it to Windows' default trimmed a 155 MB working set to 18 MB
/// at once, while lowering only the minimum trimmed nothing. And never
/// `usize::MAX` for both, which Windows reads as "empty the working set".
pub(crate) fn sizes(next: u64, total: u64, default_min: usize) -> Option<(usize, usize)> {
    let min = if next > 0 { next as usize } else { default_min };
    (min > 0 && (min as u64) < total).then_some((min, total as usize))
}

/// Off with `DAIRI_WS_FLOOR=0` (or `off`, `no`, `false`).
pub(crate) fn wanted(raw: Option<&str>) -> bool {
    !matches!(raw.map(|s| s.trim().to_ascii_lowercase()).as_deref(), Some("0" | "off" | "no" | "false"))
}

static FLOOR: AtomicU64 = AtomicU64::new(0);
static FLOOR_MOST: AtomicU64 = AtomicU64::new(0);

/// The session summary's `ws_floor_mb_most`, in bytes.
pub(crate) fn most() -> u64 {
    FLOOR_MOST.load(Relaxed)
}

/// `QUOTA_LIMITS_HARDWS_MIN_DISABLE | QUOTA_LIMITS_HARDWS_MAX_DISABLE`:
/// both limits are preferences, not walls.
const SOFT: u32 = 0x2 | 0x8;

/// The PC's RAM, in bytes (0 where the system answers nothing).
pub fn total_ram() -> u64 {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut m = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    // SAFETY: `dwLength` is set to the structure's size; the system fills the rest.
    if unsafe { GlobalMemoryStatusEx(&mut m) } != 0 { m.ullTotalPhys } else { 0 }
}

/// A memory line: the working set `ws` and the free RAM `avail` now.
pub(crate) fn line(ws: u64, avail: u64) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ON.get_or_init(|| wanted(std::env::var("DAIRI_WS_FLOOR").ok().as_deref())) {
        return;
    }
    static TOTAL: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let total = *TOTAL.get_or_init(total_ram);
    if total == 0 {
        return;
    }
    let was = FLOOR.load(Relaxed);
    let next = floor(ws, total, avail, was);
    if !moved(was, next) {
        return;
    }
    use windows_sys::Win32::System::{
        Memory::{GetProcessWorkingSetSizeEx, SetProcessWorkingSetSizeEx},
        Threading::GetCurrentProcess,
    };
    // Windows' own minimum, read before the first floor, to go back to.
    static DEFAULT_MIN: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let default_min = *DEFAULT_MIN.get_or_init(|| {
        let (mut min, mut max, mut flags) = (0usize, 0usize, 0u32);
        // SAFETY: our own process's pseudo handle; three plain out values.
        let ok = unsafe { GetProcessWorkingSetSizeEx(GetCurrentProcess(), &mut min, &mut max, &mut flags) } != 0;
        if ok { min } else { 0 }
    });
    let Some((min, max)) = sizes(next, total, default_min) else { return };
    // SAFETY: our own process's pseudo handle; sizes in bytes, never both
    // `usize::MAX` (which would empty the working set).
    let ok = unsafe { SetProcessWorkingSetSizeEx(GetCurrentProcess(), min, max, SOFT) } != 0;
    if !ok {
        static SAID: std::sync::Once = std::sync::Once::new();
        let error = std::io::Error::last_os_error();
        SAID.call_once(|| tracing::info!(%error, floor_mb = next / MB, "working-set floor: Windows refused it; left as it was"));
        return;
    }
    FLOOR.store(next, Relaxed);
    FLOOR_MOST.fetch_max(next, Relaxed);
    if was == 0 || (avail > 0 && avail < EARLY_AVAIL) {
        tracing::info!(
            floor_mb = next / MB,
            was_mb = was / MB,
            working_set_mb = ws / MB,
            avail_phys_mb = avail / MB,
            "working-set floor: Windows keeps this much of the game in RAM before others' pages (DAIRI_WS_FLOOR=0 turns it off)"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn seven_eighths_of_the_working_set_in_steps() {
        // The v2.3.0 session: 15 GB working set on 32 GB, 5 GB free.
        let f = floor(15 * GB, 32 * GB, 5 * GB, 0);
        assert_eq!(f, (15 * GB / 8 * 7) / STEP * STEP);
        assert_eq!(f % STEP, 0);
    }

    #[test]
    fn never_past_half_the_ram_nor_the_last_ten_gigabytes() {
        assert_eq!(floor(30 * GB, 32 * GB, 5 * GB, 0), 16 * GB);
        // 16 GB: the 10 GB left to the PC bind first.
        assert_eq!(floor(14 * GB, 16 * GB, 3 * GB, 0), 6 * GB);
        // 8 GB: nothing left to give.
        assert_eq!(floor(6 * GB, 8 * GB, 2 * GB, 0), 0);
    }

    #[test]
    fn short_of_ram_the_floor_steps_down_by_a_quarter() {
        let was = 12 * GB;
        let f = floor(15 * GB, 32 * GB, 512 * MB, was);
        assert_eq!(f, 9 * GB);
        // And keeps stepping while the PC stays short.
        assert_eq!(floor(15 * GB, 32 * GB, 512 * MB, f), (9 * GB / 4 * 3) / STEP * STEP);
        // Free RAM not known: judged as not short.
        assert_eq!(floor(15 * GB, 32 * GB, 0, was), (15 * GB / 8 * 7) / STEP * STEP);
    }

    #[test]
    fn under_four_gigabytes_free_the_floor_steps_down_an_eighth_and_never_rises() {
        // The 2.4 playtest: 14 GB floor, about 4 GB free, the set growing.
        let was = 14 * GB;
        let f = floor(18 * GB, 32 * GB, 3900 * MB, was);
        assert_eq!(f, (was / 8 * 7) / STEP * STEP);
        assert!(f < was);
        // A smaller working set still pulls it lower.
        assert_eq!(floor(8 * GB, 32 * GB, 3900 * MB, was), (8 * GB / 8 * 7) / STEP * STEP);
        // With no floor yet, the first one is set as before.
        assert_eq!(floor(15 * GB, 32 * GB, 3900 * MB, 0), (15 * GB / 8 * 7) / STEP * STEP);
        // At 4 GB free and over, as before.
        assert_eq!(floor(18 * GB, 32 * GB, 4 * GB, was), 15 * GB + 768 * MB);
        // Each step is worth setting.
        assert!(moved(was, f));
    }

    #[test]
    fn a_small_working_set_asks_for_nothing() {
        assert_eq!(floor(512 * MB, 32 * GB, 5 * GB, 0), 0);
    }

    #[test]
    fn set_again_only_when_it_moves_a_step() {
        assert!(!moved(4 * GB, 4 * GB + STEP - 1));
        assert!(moved(4 * GB, 4 * GB + STEP));
        assert!(moved(0, 2 * GB));
        assert!(moved(2 * GB, 0));
        assert!(!moved(0, 0));
    }

    #[test]
    fn no_floor_goes_back_to_windows_own_minimum_and_the_maximum_stays() {
        assert_eq!(sizes(4 * GB, 32 * GB, 200 << 10), Some((4 << 30, 32 << 30)));
        // The maximum is never lowered (that trims at once).
        assert_eq!(sizes(0, 32 * GB, 200 << 10), Some((200 << 10, 32 << 30)));
        assert_eq!(sizes(0, 32 * GB, 0), None);
        assert_eq!(sizes(0, 32 * GB, usize::MAX), None);
    }

    #[test]
    fn off_only_when_said() {
        assert!(wanted(None));
        assert!(wanted(Some("1")));
        assert!(!wanted(Some(" 0 ")));
        assert!(!wanted(Some("OFF")));
    }
}
