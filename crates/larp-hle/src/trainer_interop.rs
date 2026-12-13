//! Native shared-page trainer interop (NightHAWK v15 OMEGA and compatible
//! in-process trainers).
//!
//! Trainers such as `mods\NightHAWK.dll` publish a 4-byte `u32` input-lock flag
//! at the fixed virtual address [`SHARED_PAGE_ADDR`] (`0x5A52_4F58_0000`). When
//! non-zero, the trainer's own menu is open and owns keyboard/pad/mouse input:
//! DAIRI suppresses title pad/keyboard readings and releases 1:1 mouse capture
//! so trainer navigation never leaks into the game or fights cursor lock.
//!
//! Probing is enabled when `DAIRI_TRAINER=1` / `LARP_TRAINER=1` is set OR
//! automatically once any `.dll`/`.asi` mod is loaded (`notify_mod_loaded`),
//! unless explicitly disabled with `DAIRI_TRAINER=0` / `LARP_TRAINER=0`.
//! Every probe validates committed readable memory via `VirtualQuery` before
//! reading, so an unmapped or protected page never faults.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// Fixed shared-page virtual address written by NightHAWK v15 OMEGA.
pub const SHARED_PAGE_ADDR: usize = 0x5A52_4F58_0000;

/// Set when `apps/larp/src/mods.rs` loads any `.dll`/`.asi` mod.
static MOD_LOADED: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrainerPolicy {
    Disabled,
    Auto,
    Forced,
}

fn parse_policy(dairi: Option<&str>, larp: Option<&str>) -> TrainerPolicy {
    let raw = dairi.or(larp).map(str::trim);
    match raw {
        Some(v)
            if v == "0"
                || v.eq_ignore_ascii_case("off")
                || v.eq_ignore_ascii_case("false")
                || v.eq_ignore_ascii_case("no") =>
        {
            TrainerPolicy::Disabled
        }
        Some(v)
            if v == "1"
                || v.eq_ignore_ascii_case("on")
                || v.eq_ignore_ascii_case("true")
                || v.eq_ignore_ascii_case("yes") =>
        {
            TrainerPolicy::Forced
        }
        _ => TrainerPolicy::Auto,
    }
}

fn policy() -> TrainerPolicy {
    static POLICY: OnceLock<TrainerPolicy> = OnceLock::new();
    *POLICY.get_or_init(|| {
        parse_policy(
            std::env::var("DAIRI_TRAINER").ok().as_deref(),
            std::env::var("LARP_TRAINER").ok().as_deref(),
        )
    })
}

/// Records that a native `.dll`/`.asi` mod was loaded so `TrainerPolicy::Auto`
/// activates shared-page probing automatically with zero user configuration.
pub fn notify_mod_loaded() {
    if !MOD_LOADED.swap(true, Ordering::AcqRel) {
        tracing::info!(
            addr = format_args!("{SHARED_PAGE_ADDR:#x}"),
            "trainer interop: native mod loaded, shared-page input-lock bridge active"
        );
    }
}

fn should_probe(policy: TrainerPolicy, mod_loaded: bool) -> bool {
    match policy {
        TrainerPolicy::Disabled => false,
        TrainerPolicy::Forced => true,
        TrainerPolicy::Auto => mod_loaded,
    }
}

/// Safely reads a `u32` input-lock flag from `addr` after verifying via
/// `VirtualQuery` that the page is committed, readable, and non-guard.
#[cfg(windows)]
fn read_lock_flag_at(addr: usize) -> bool {
    use std::ffi::c_void;
    use windows_sys::Win32::System::Memory::{
        MEM_COMMIT, MEMORY_BASIC_INFORMATION, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE,
        PAGE_GUARD, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE, VirtualQuery,
    };

    if addr == 0 || (addr & (std::mem::align_of::<u32>() - 1)) != 0 {
        return false;
    }
    let mut mbi = MEMORY_BASIC_INFORMATION::default();
    // SAFETY: `mbi` is a valid out-buffer of exact size `size_of::<MEMORY_BASIC_INFORMATION>()`.
    let queried = unsafe {
        VirtualQuery(
            addr as *const c_void,
            &mut mbi,
            std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
        )
    };
    if queried == 0 || mbi.State != MEM_COMMIT {
        return false;
    }
    let base = mbi.BaseAddress as usize;
    let end = base.saturating_add(mbi.RegionSize);
    if addr < base || addr.saturating_add(std::mem::size_of::<u32>()) > end {
        return false;
    }
    if (mbi.Protect & (PAGE_GUARD | PAGE_NOACCESS)) != 0 {
        return false;
    }
    let readable = matches!(
        mbi.Protect & 0xFF,
        PAGE_READONLY | PAGE_READWRITE | PAGE_EXECUTE_READ | PAGE_EXECUTE_READWRITE
    );
    if !readable {
        return false;
    }
    // SAFETY: `VirtualQuery` just proved `[addr, addr + 4)` is committed, aligned,
    // readable, and not guarded in our address space.
    unsafe { std::ptr::read_volatile(addr as *const u32) != 0 }
}

#[cfg(not(windows))]
fn read_lock_flag_at(_addr: usize) -> bool {
    false
}

/// Returns `true` while an attached trainer (such as `NightHAWK v15 OMEGA`)
/// holds the shared-page input lock and owns user input.
pub fn input_locked() -> bool {
    if !should_probe(policy(), MOD_LOADED.load(Ordering::Acquire)) {
        return false;
    }
    read_lock_flag_at(SHARED_PAGE_ADDR)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trainer_policy_prefers_dairi_and_gates_auto_on_loaded_mods() {
        assert_eq!(parse_policy(None, None), TrainerPolicy::Auto);
        assert_eq!(parse_policy(Some("1"), Some("0")), TrainerPolicy::Forced);
        assert_eq!(parse_policy(Some("0"), Some("1")), TrainerPolicy::Disabled);
        assert_eq!(parse_policy(None, Some("true")), TrainerPolicy::Forced);
        assert_eq!(parse_policy(None, Some("off")), TrainerPolicy::Disabled);

        assert!(!should_probe(TrainerPolicy::Disabled, true));
        assert!(!should_probe(TrainerPolicy::Auto, false));
        assert!(should_probe(TrainerPolicy::Auto, true));
        assert!(should_probe(TrainerPolicy::Forced, false));
    }

    #[cfg(windows)]
    #[test]
    fn shared_page_probe_reads_live_flag_and_rejects_unmapped_addresses() {
        use windows_sys::Win32::System::Memory::{
            MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc, VirtualFree,
        };

        // Null, unaligned, and unmapped addresses never fault and always return false.
        assert!(!read_lock_flag_at(0));
        assert!(!read_lock_flag_at(1));
        assert!(!read_lock_flag_at(0x0000_0000_0000_1000));

        // SAFETY: allocates a private 4 KiB RW page and releases it before returning.
        let page = unsafe {
            VirtualAlloc(
                std::ptr::null(),
                4096,
                MEM_COMMIT | MEM_RESERVE,
                PAGE_READWRITE,
            )
        };
        assert!(!page.is_null(), "VirtualAlloc failed");
        let addr = page as usize;

        // Freshly committed zeroed page -> unlocked.
        assert!(!read_lock_flag_at(addr));

        // SAFETY: `page` is our committed RW allocation of 4096 bytes.
        unsafe {
            std::ptr::write_volatile(page.cast::<u32>(), 1);
        }
        assert!(read_lock_flag_at(addr));

        // SAFETY: `page` is still committed RW.
        unsafe {
            std::ptr::write_volatile(page.cast::<u32>(), 0);
        }
        assert!(!read_lock_flag_at(addr));

        // SAFETY: releases our `VirtualAlloc` region once.
        let freed = unsafe { VirtualFree(page, 0, MEM_RELEASE) };
        assert_ne!(freed, 0);
        // After release, probing the freed address returns false safely.
        assert!(!read_lock_flag_at(addr));
    }
}
