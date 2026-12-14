//! The title's first-person view, which no control of its reaches
//! (`larp_game::hooks::FirstPerson`): the settings' `first_person`, its
//! row of the menu, or F7.
//!
//! The title's own test for that view is true when its view mode is 2; its
//! camera selector then picks the first-person camera. While the option is
//! on, the mode is kept at 2 from the selector's entry ([`selecting`]),
//! which runs on the title's camera thread; switched off, the value found
//! there is put back. A short black cut, as when the title changes view.
//! The hook: `apps/larp` `hooks.rs` `first_person`.

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

const FIRST_PERSON: u32 = 2;

static ON: AtomicBool = AtomicBool::new(false);
/// The mode is ours, and what the title's was.
static HELD: AtomicBool = AtomicBool::new(false);
static SAVED: AtomicU32 = AtomicU32::new(0);
/// Desired first-person horizontal FOV in degrees (`0` = game default).
static FOV_DEGREES: AtomicU32 = AtomicU32::new(0);
/// Base FOV scale from `larp-ultrawide` (`fov_scale` in `uw-options.ini`).
static UW_FOV_SCALE_BITS: AtomicU32 = AtomicU32::new(1.0f32.to_bits());
/// Live combined scale read atomically by the `FOV_HOOK` trampoline.
static LIVE_FOV_SCALE_BITS: AtomicU32 = AtomicU32::new(1.0f32.to_bits());

fn sync_live_fov_scale() {
    let uw = f32::from_bits(UW_FOV_SCALE_BITS.load(Ordering::Acquire));
    let combined = effective_fov_scale(uw);
    LIVE_FOV_SCALE_BITS.store(combined.to_bits(), Ordering::Release);
}

/// The option's value (`crate::settings`).
pub fn set(on: bool) {
    ON.store(on, Ordering::Release);
    sync_live_fov_scale();
    larp_gpu::framewarp::set_first_person(on);
}

/// Sets the desired first-person FOV in degrees (`0` = game default, else `60..=110`).
pub fn set_fov(degrees: u32) {
    let normalized = if degrees == 0 { 0 } else { degrees.clamp(60, 110) };
    FOV_DEGREES.store(normalized, Ordering::Release);
    sync_live_fov_scale();
}

pub fn fov() -> u32 {
    FOV_DEGREES.load(Ordering::Acquire)
}

/// Records the active ultrawide `fov_scale` base so first-person FOV composes with it.
pub fn set_ultrawide_fov(scale: f32) {
    let valid = if scale.is_finite() && scale > 0.0 {
        scale.clamp(0.5, 2.0)
    } else {
        1.0
    };
    UW_FOV_SCALE_BITS.store(valid.to_bits(), Ordering::Release);
    sync_live_fov_scale();
}

/// First-person FOV multiplier (`1.0` when in 3rd-person or set to Default).
pub fn fov_scale() -> f32 {
    let deg = FOV_DEGREES.load(Ordering::Acquire);
    if !on() || deg == 0 {
        1.0
    } else {
        (deg as f32 / 75.0).clamp(0.8, 1.5)
    }
}

/// Combined camera FOV scale (`uw_base * first_person_fov_scale`).
pub fn effective_fov_scale(uw_base: f32) -> f32 {
    let base = if uw_base.is_finite() && uw_base > 0.0 {
        uw_base
    } else {
        1.0
    };
    (base * fov_scale()).clamp(0.5, 2.5)
}

/// Address of the 4-byte-aligned live `f32` FOV multiplier read by title code.
pub fn live_fov_scale_ptr() -> *const AtomicU32 {
    &raw const LIVE_FOV_SCALE_BITS
}

pub fn on() -> bool {
    ON.load(Ordering::Acquire)
}

/// At the entry of the title's camera selector: the view mode at `mode`
/// is made first person while the option is on, and the title's own again
/// once it is off.
///
/// # Safety
/// `mode` is the title's view mode, readable and writable, on the thread
/// that selects the camera.
pub unsafe fn selecting(mode: *mut u32) {
    // SAFETY: the caller's view mode.
    let now = unsafe { mode.read_unaligned() };
    if on() {
        if now != FIRST_PERSON {
            if !HELD.swap(true, Ordering::Relaxed) {
                SAVED.store(now, Ordering::Relaxed);
            }
            // SAFETY: as above.
            unsafe { mode.write_unaligned(FIRST_PERSON) };
        }
    } else if HELD.swap(false, Ordering::Relaxed) {
        // SAFETY: as above.
        unsafe { mode.write_unaligned(SAVED.load(Ordering::Relaxed)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    static FP_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn holds_first_person_and_gives_the_titles_mode_back() {
        let _guard = FP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut mode = 1u32;
        // SAFETY: a u32 of the test's own.
        let mut select = || unsafe {
            selecting(&mut mode);
            mode
        };
        assert_eq!(select(), 1);
        set(true);
        assert_eq!(select(), FIRST_PERSON);
        // Held: a second look does not take 2 for the title's mode.
        assert_eq!(select(), FIRST_PERSON);
        set(false);
        assert_eq!(select(), 1);
        assert_eq!(select(), 1);
    }

    #[test]
    fn fov_scale_is_unity_when_third_person_or_default_and_composes_cleanly() {
        let _guard = FP_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        set(false);
        set_fov(90);
        set_ultrawide_fov(1.0);
        assert!((fov_scale() - 1.0).abs() < 1e-6);

        set(true);
        assert!((fov_scale() - 1.2).abs() < 1e-4);
        assert!((f32::from_bits(LIVE_FOV_SCALE_BITS.load(Ordering::Acquire)) - 1.2).abs() < 1e-4);

        set_ultrawide_fov(1.1);
        assert!((f32::from_bits(LIVE_FOV_SCALE_BITS.load(Ordering::Acquire)) - 1.32).abs() < 1e-4);

        set_fov(0);
        assert!((fov_scale() - 1.0).abs() < 1e-6);
        assert!((f32::from_bits(LIVE_FOV_SCALE_BITS.load(Ordering::Acquire)) - 1.1).abs() < 1e-4);

        set_ultrawide_fov(1.0);
        set(false);
    }
}
