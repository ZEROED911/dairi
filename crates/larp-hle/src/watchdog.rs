//! Live HLE Mission-Hang Watchdog: tracks active blocking waits across
//! `XAsync`, `XGameSave`, `DStorage`, `Audio/XMA`, `DSP`, and `GameInput`
//! so any stall exceeding [`STALL_THRESHOLD`] (5 seconds) emits an exact
//! actionable `[HLE-WATCHDOG]` diagnostic and surfaces in the F9 HUD.

use std::sync::Mutex;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

use larp_gpu::overlay::perf::{HleWatchdogStatus, set_hle_watchdog};

/// Any blocking HLE wait exceeding 5 seconds is logged as a potential mission hang.
pub const STALL_THRESHOLD: Duration = Duration::from_secs(5);

static ACTIVE_STALLS: AtomicU32 = AtomicU32::new(0);
static TOTAL_RESCUES: AtomicU32 = AtomicU32::new(0);
static LAST_LOG: Mutex<Option<(&'static str, Instant)>> = Mutex::new(None);

/// Marks the watchdog armed at startup so the F9 HUD shows `HLE Watchdog: OK`.
pub fn arm() {
    let stalls = ACTIVE_STALLS.load(Ordering::Relaxed);
    let rescues = TOTAL_RESCUES.load(Ordering::Relaxed);
    let status = if stalls > 0 {
        HleWatchdogStatus::Rescuing
    } else {
        HleWatchdogStatus::Armed
    };
    set_hle_watchdog(status, rescues);
}

/// RAII guard for a tracked blocking wait that may stall across [`STALL_THRESHOLD`].
pub struct StallScope {
    subsystem: &'static str,
    stalled: bool,
}

impl StallScope {
    pub fn new(subsystem: &'static str) -> Self {
        arm();
        Self {
            subsystem,
            stalled: false,
        }
    }

    pub fn note_stall(&mut self, detail: &str, elapsed: Duration) {
        if !self.stalled {
            self.stalled = true;
            ACTIVE_STALLS.fetch_add(1, Ordering::AcqRel);
        }
        let rescues = TOTAL_RESCUES.fetch_add(1, Ordering::Relaxed) + 1;
        set_hle_watchdog(HleWatchdogStatus::Rescuing, rescues);
        report_stall_rate_limited(self.subsystem, detail, elapsed);
    }
}

impl Drop for StallScope {
    fn drop(&mut self) {
        if self.stalled {
            let prev = ACTIVE_STALLS.fetch_sub(1, Ordering::AcqRel);
            if prev <= 1 {
                set_hle_watchdog(HleWatchdogStatus::Armed, TOTAL_RESCUES.load(Ordering::Relaxed));
            }
        }
    }
}

/// Emits a rate-limited `[HLE-WATCHDOG]` warning whenever a blocking wait
/// exceeds [`STALL_THRESHOLD`], pointing the user directly to the subsystem
/// and the live `Ctrl+Shift+F10` 30 FPS Mission Unstick rescue hotkey.
pub fn report_stall(subsystem: &'static str, detail: &str, elapsed: Duration) {
    let rescues = TOTAL_RESCUES.fetch_add(1, Ordering::Relaxed) + 1;
    set_hle_watchdog(HleWatchdogStatus::Armed, rescues);
    report_stall_rate_limited(subsystem, detail, elapsed);
}

fn report_stall_rate_limited(subsystem: &'static str, detail: &str, elapsed: Duration) {
    let now = Instant::now();
    let should_log = {
        let mut last = LAST_LOG.lock().unwrap_or_else(|e| e.into_inner());
        match *last {
            Some((prev_sub, at))
                if prev_sub == subsystem && now.saturating_duration_since(at) < STALL_THRESHOLD =>
            {
                false
            }
            _ => {
                *last = Some((subsystem, now));
                true
            }
        }
    };
    if should_log {
        tracing::warn!(
            subsystem,
            elapsed_s = format_args!("{:.1}", elapsed.as_secs_f64()),
            detail,
            "[HLE-WATCHDOG] blocking wait exceeded 5s; press Ctrl+Shift+F10 for 30 FPS Mission Unstick if script is stuck"
        );
    }
}

pub fn total_events() -> u32 {
    TOTAL_RESCUES.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stall_scope_transitions_watchdog_status_and_recovers_on_drop() {
        arm();
        let before = total_events();
        {
            let mut scope = StallScope::new("test-xasync");
            scope.note_stall("block=0x1234", Duration::from_secs(6));
            assert!(total_events() > before);
            assert_eq!(ACTIVE_STALLS.load(Ordering::Acquire), 1);
        }
        assert_eq!(ACTIVE_STALLS.load(Ordering::Acquire), 0);
    }
}
