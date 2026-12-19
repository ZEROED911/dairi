//! D3D12.X on host D3D12.
//!
//! D3D12.X records commands from code inlined into the title, which writes
//! packets into the command list while its put pointer is below a limit and
//! calls the list's method otherwise. Our lists keep the limits at zero, so
//! every command arrives here as a call, to be run on host D3D12. The
//! title's GPU addresses are CPU addresses (console memory is unified).
//!
//! [`device`] is the device object titles create, [`dxgi`] its adapter side,
//! [`resource`] heaps and resources, [`fence`] fences, [`queue`] command
//! queues, [`list`] command allocators and lists, [`descriptor`]
//! descriptor heaps, [`root`] root signatures, [`query`] query heaps,
//! [`signature`] command signatures, [`pipeline`] pipeline states,
//! [`frame`] frame pacing, [`object`] what all console graphics objects
//! share, [`console`] which console model the title sees. Planned:
//! `present` (swap chain).

mod submitzones;
mod submitahead;
pub mod framewaits;
pub mod governor;
pub mod deadline;
#[cfg(feature = "aftermath")]
mod aftermath;
mod allocators;
mod askwhy;
mod texheap;
mod barriers;
mod byteviews;
mod cullfirst;
pub mod nvprofile;
mod pix;
mod made;
mod memline;
mod busy;
mod heaps;
mod sparse;
pub mod cardmem;
mod hostmem;
mod freeruns;
mod hitchwatch;
mod pressure;
mod wsfloor;
mod poolheap;
mod ownedslab;
pub mod heapfeed;
/// What ends the host's render passes, counted.
#[cfg(feature = "diagnostics")]
mod passes;
pub mod pager;
pub mod pieces;
/// Streamed mip levels on the card, under handles (in the title's memory's place).
pub mod mips;
mod detile_gpu;
mod bufobj;
/// The title's freed view slots, held back from its pool while lists in flight can name them.
pub mod slotfree;
/// Diagnostics: what each host descriptor shows, and those that show a destroyed object.
mod shows;
/// Diagnostics: the slots a material's texture-index table names, by what each names.
#[cfg(feature = "diagnostics")]
pub mod tableslots;
pub mod bvh;
pub mod dlss;
pub mod dlssfg;
pub mod framewarp;
pub mod rr;
pub(crate) mod mip_bias;
pub mod ffx;
pub mod fsr;
pub mod xess;
pub mod xefg;
mod fsrfg;
pub mod capture;
pub mod console;
pub mod copyback;
#[cfg(feature = "diagnostics")]
mod constcheck;
#[cfg(feature = "diagnostics")]
pub mod passrec;
#[cfg(feature = "diagnostics")]
mod copystat;
/// The diagnostics build's counting allocator, for the binary to wrap its
/// own in.
#[cfg(feature = "diagnostics")]
pub use copystat::Counting;
pub mod descriptor;
pub mod device;
mod draw;
mod drivercache;
pub mod dxgi;
pub mod fence;
pub mod frame;
pub mod framehistory;
pub mod inputtrace;
pub mod hdr;
mod finals;
pub mod cardzones;
mod cardline;
mod cardprofile;
pub mod fpsmatch;
mod fillclose;
mod formatviews;
mod halves;
mod host;
mod indirect;
pub mod list;
#[cfg(feature = "diagnostics")]
mod loopreport;
pub mod object;
pub mod overlay;
mod perf_flags;
pub mod pipeline;
mod primitive;
pub mod query;
pub mod queue;
mod queues;
pub use queues::observe_title_async;
pub mod reflex;
pub mod streamline;
pub mod regions;
mod residency;
pub mod resource;
pub mod root;
pub mod rootsize;
mod renderopt;
mod rt;
mod workpool;
mod sampler;
pub mod shader_cache;
pub mod shader_replace;
pub mod sharpen;
mod memory;
mod shadow;
mod safecopy;
mod staging;
#[cfg(feature = "diagnostics")]
mod nullviews;
#[cfg(feature = "diagnostics")]
mod skinstat;
pub mod signature;
pub mod texevents;
#[cfg(feature = "diagnostics")]
mod pickwatch;
#[cfg(feature = "diagnostics")]
mod texlevels;
mod texture;
mod titleviews;
mod planes;
mod stall;
pub mod streamed;
pub mod tablefill;
mod vmcalls;
mod watch;
pub mod wcheap;
pub mod wcdemand;
#[cfg(feature = "diagnostics")]
mod writers;

pub use host::{
    on_ui_pacing,
    FastHash, FastMap, FastSet, alt_enter, ask_display_mode, display_mode_status,
    on_background_thread, on_every_report, on_failure, on_frame_thread,
    on_latency_critical_thread, private_commit, set_frame_threads, set_offline_probe,
    trim_working_set, on_report, on_window_input, window_input, log_session_summary, note_dstorage_slot_wait, note_dstorage_read, note_dstorage_decode, note_dstorage_store, note_input_poll, note_input_poll_took,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CpuTopology {
    pub physical_cores: usize,
    pub logical_threads: usize,
    pub l3_domains: usize,
    pub ecores: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ThreadBudget {
    pub recording_threads: usize,
    pub translate_workers: usize,
    pub submit_ahead_auto: bool,
}

static CPU_TOPOLOGY: std::sync::OnceLock<CpuTopology> = std::sync::OnceLock::new();

/// Publishes the host CPU core/L3 topology discovered during HLE placement so
/// render recording threads, list translators, and `submitahead` coordinate cleanly.
pub fn set_cpu_topology(topo: CpuTopology) {
    let _ = CPU_TOPOLOGY.set(topo);
}

pub fn cpu_topology() -> CpuTopology {
    *CPU_TOPOLOGY.get_or_init(|| {
        let logical = std::thread::available_parallelism().map_or(8, |n| n.get());
        CpuTopology {
            physical_cores: (logical / 2).max(1),
            logical_threads: logical,
            l3_domains: 1,
            ecores: 0,
        }
    })
}

/// Computes a coordinated non-oversubscribing thread budget across any 4C–32T host.
pub fn thread_budget_for(topo: CpuTopology) -> ThreadBudget {
    let logical = topo.logical_threads.max(1);
    let recording_threads = match logical {
        0..=8 => 5,
        9..=12 => 6,
        13..=16 => 7,
        _ => 8,
    };
    let translate_workers = match logical {
        0..=4 => 2,
        5..=8 => 3,
        9..=12 => 4,
        13..=16 => 7,
        17..=20 => 8,
        21..=24 => 10,
        _ => 12,
    };
    let submit_ahead_auto = topo.physical_cores >= 12 || logical >= 20;
    ThreadBudget {
        recording_threads,
        translate_workers,
        submit_ahead_auto,
    }
}

/// Keep the title's eleven paired/render contexts in its twelve-entry pool.
/// Extra CPU capacity belongs to host translators with their own TLS shards.
pub fn preserve_async() -> bool {
    static KEEP: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *KEEP.get_or_init(|| enabled_by_default("DAIRI_PRESERVE_ASYNC") && queues::async_compute())
}

fn assign_host_slots(mut budget: ThreadBudget, preserve: bool) -> ThreadBudget {
    if preserve {
        let extra = budget.recording_threads.saturating_sub(5);
        budget.translate_workers += extra;
        budget.recording_threads -= extra;
    }
    budget
}

pub fn thread_budget() -> ThreadBudget {
    assign_host_slots(thread_budget_for(cpu_topology()), preserve_async())
}

#[test]
fn paired_contexts_fit_without_losing_any_worker_slots() {
    for logical in 1..=128 {
        let base = thread_budget_for(CpuTopology {
            logical_threads: logical, physical_cores: logical.div_ceil(2),
            l3_domains: 1, ecores: 0,
        });
        let paired = assign_host_slots(base, true);
        let old = assign_host_slots(base, false);
        assert_eq!(old.recording_threads, base.recording_threads);
        assert!(paired.recording_threads * 2 + 1 <= 12);
        assert!(paired.translate_workers <= 32);
        assert_eq!(paired.translate_workers + paired.recording_threads,
            base.translate_workers + base.recording_threads);
    }
}
pub use hostmem::title_wc_heap;
pub use memline::{on_dstorage_bytes, on_heap_test};
pub use pressure::{Giver, memory_critical, on_pressure};
pub use wsfloor::total_ram as physical_ram;
pub use titleviews::title_memory_view;
/// For the runtime's changes of mapping (`larp-hle` xmem): `f`, a call
/// that maps (`unmap` false) or takes away (true) a view of title memory,
/// timed with our own memory-map calls in diagnostics builds.
pub fn mapping_call<T>(unmap: bool, f: impl FnOnce() -> T) -> T {
    let _zone = if unmap {
        larp_tracy::zone!("title memory: unmap a view")
    } else {
        larp_tracy::zone!("title memory: map a view")
    };
    vmcalls::timed(f, |_| if unmap { vmcalls::Vm::Unmap } else { vmcalls::Vm::Map })
}
/// The runtime's memory-map calls other than mapping a view into a
/// placeholder and taking one away ([`mapping_call`]).
#[derive(Clone, Copy)]
pub enum MappingCall {
    /// Splitting a placeholder around a range before mapping a view there,
    /// or joining the placeholders a range lies over.
    Split,
}
/// For the runtime's other memory-map calls: `f`, a call of kind `kind`,
/// timed with our own memory-map calls in diagnostics builds; `ok` says
/// whether it did what it was asked (a split that failed is counted apart).
pub fn mapping_call_of<T>(kind: MappingCall, f: impl FnOnce() -> T, ok: impl FnOnce(&T) -> bool) -> T {
    let _zone = match kind {
        MappingCall::Split => larp_tracy::zone!("title memory: split a placeholder"),
    };
    vmcalls::timed(f, |r| match kind {
        MappingCall::Split if ok(r) => vmcalls::Vm::Split,
        MappingCall::Split => vmcalls::Vm::SplitFailed,
    })
}
/// Diagnostics, for the runtime's changes of mapping: counts `n` under
/// `what` (0 scattered mappings, 1 their pages, 2 their runs of addresses
/// that follow one another, 3 pages mapped where they are shown already,
/// 4 placeholder splits not made as the range was known to be one
/// placeholder, 5 of those mappings failing all the same).
pub fn mapping_note(what: usize, n: u64) {
    #[cfg(feature = "diagnostics")]
    vmcalls::mapping_note(what, n);
    #[cfg(not(feature = "diagnostics"))]
    let _ = (what, n);
}
/// Where a change of title memory's mapping comes from ([`mapping_change`]).
#[derive(Clone, Copy)]
pub enum MappingOrigin {
    /// `XMemMapPhysicalPages` called by `XMemMapPhysicalPagesScatter`, page
    /// by page.
    Scatter,
    /// `XMemMapPhysicalPages` called by the title, returning to `at`; the
    /// title's image is at `image` (0 unknown).
    Title { at: usize, image: usize },
}
/// Diagnostics: one change of title memory's mapping from `origin`, mapping
/// (`map`) or clearing `pages` pages.
pub fn mapping_change(origin: MappingOrigin, map: bool, pages: u64) {
    #[cfg(feature = "diagnostics")]
    vmcalls::mapping_change(origin, map, pages);
    #[cfg(not(feature = "diagnostics"))]
    let _ = (origin, map, pages);
}
pub use watch::{
    ViewShort, kernel_write_begins, kernel_wrote, title_memory_reading, title_memory_remapped,
    title_memory_remapping,
    title_memory_view_again, title_memory_view_call, title_memory_view_cut, title_memory_view_short,
};

/// Reads a `DAIRI_*` environment variable with silent fallback to the legacy `LARP_*` name.
/// Accepts either `"DAIRI_FOO"`, `"LARP_FOO"`, or bare suffix `"FOO"`.
pub fn env_var_os(name: &str) -> Option<std::ffi::OsString> {
    if let Some(suffix) = name.strip_prefix("LARP_") {
        let dairi = format!("DAIRI_{suffix}");
        std::env::var_os(&dairi).or_else(|| std::env::var_os(name))
    } else if let Some(suffix) = name.strip_prefix("DAIRI_") {
        let legacy = format!("LARP_{suffix}");
        std::env::var_os(name).or_else(|| std::env::var_os(&legacy))
    } else {
        let dairi = format!("DAIRI_{name}");
        let legacy = format!("LARP_{name}");
        std::env::var_os(&dairi)
            .or_else(|| std::env::var_os(&legacy))
            .or_else(|| std::env::var_os(name))
    }
}

/// Reads a UTF-8 `DAIRI_*` environment variable with silent fallback to the legacy `LARP_*` name.
/// Accepts either `"DAIRI_FOO"`, `"LARP_FOO"`, or bare suffix `"FOO"`.
pub fn env_var(name: &str) -> Result<String, std::env::VarError> {
    if let Some(suffix) = name.strip_prefix("LARP_") {
        let dairi = format!("DAIRI_{suffix}");
        std::env::var(&dairi).or_else(|_| std::env::var(name))
    } else if let Some(suffix) = name.strip_prefix("DAIRI_") {
        let legacy = format!("LARP_{suffix}");
        std::env::var(name).or_else(|_| std::env::var(&legacy))
    } else {
        let dairi = format!("DAIRI_{name}");
        let legacy = format!("LARP_{name}");
        std::env::var(&dairi)
            .or_else(|_| std::env::var(&legacy))
            .or_else(|_| std::env::var(name))
    }
}

/// A `DAIRI_*` value as meant: trimmed, and out of one pair of matching
/// surrounding quotes (`"1"` or `'1'`), so `KEY="1"` typed into a launcher's
/// Custom Env or a shell reads as `KEY=1`. Quoted values read as off
/// before, which turned three experiments off in a field A/B run.
pub fn env_value_unquoted(value: &str) -> &str {
    let value = value.trim();
    let quoted = value.len() >= 2
        && ((value.starts_with('"') && value.ends_with('"')) || (value.starts_with('\'') && value.ends_with('\'')));
    if quoted { value[1..value.len() - 1].trim() } else { value }
}

/// Whether a `DAIRI_EXP_*` value turns its experiment on.
fn exp_value_on(value: &str) -> bool {
    matches!(env_value_unquoted(value).to_ascii_lowercase().as_str(), "1" | "on" | "true" | "yes")
}

/// Whether a `DAIRI_EXP_*` value turns its experiment off.
fn exp_value_off(value: &str) -> bool {
    matches!(env_value_unquoted(value).to_ascii_lowercase().as_str(), "0" | "off" | "false" | "no")
}

/// Whether the default-off experiment `DAIRI_EXP_<name>` is on ("1", "on",
/// "true" or "yes"). Callers read it once.
pub fn exp_flag(name: &str) -> bool {
    std::env::var(format!("DAIRI_EXP_{name}")).is_ok_and(|v| exp_value_on(&v))
}

/// Whether the default-on experiment `DAIRI_EXP_<name>` is on: unless set
/// to "0", "off", "false" or "no" (quoted or not) for an A/B run. Callers
/// read it once.
pub fn exp_flag_default_on(name: &str) -> bool {
    exp_default_on(std::env::var(format!("DAIRI_EXP_{name}")).ok().as_deref())
}

fn exp_default_on(value: Option<&str>) -> bool {
    !value.is_some_and(exp_value_off)
}

/// The `DAIRI_EXP_*` variables set, sorted, for the session summary: by
/// name when on ("1", "on", "true", "yes"), else as `NAME=value` (a count
/// such as `DAIRI_EXP_DSTORAGE_SLOTS=8`, or `DAIRI_EXP_THIN_SHARDS8=0`
/// turning a default-on experiment off); not when empty.
pub fn exp_flags_on() -> Vec<String> {
    exp_flags_in(std::env::vars())
}

fn exp_flags_in(vars: impl Iterator<Item = (String, String)>) -> Vec<String> {
    let mut on: Vec<String> = vars
        .filter(|(k, _)| k.to_ascii_uppercase().starts_with("DAIRI_EXP_"))
        .filter_map(|(k, v)| {
            let value = env_value_unquoted(&v);
            if exp_value_on(value) {
                Some(k)
            } else if value.is_empty() {
                None
            } else {
                Some(format!("{k}={value}"))
            }
        })
        .collect();
    on.sort();
    on
}

/// An opt-in switch: on only when set to `1`, `on` or `true`.
/// 2.7.1: the new GPU paths that took the device down on the first
/// gameplay frame in the field are opt-in until each is proven there.
pub fn enabled_opt_in(name: &str) -> bool {
    env_var(name).is_ok_and(|value| {
        let value = env_value_unquoted(&value);
        value == "1"
            || value.eq_ignore_ascii_case("on")
            || value.eq_ignore_ascii_case("true")
            || value.eq_ignore_ascii_case("yes")
    })
}

pub fn enabled_by_default(name: &str) -> bool {
    !env_var(name).is_ok_and(|value| {
        let value = env_value_unquoted(&value);
        value == "0"
            || value.eq_ignore_ascii_case("off")
            || value.eq_ignore_ascii_case("false")
            || value.eq_ignore_ascii_case("no")
    })
}

#[cfg(test)]
mod env_var_tests {
    use super::*;

    #[test]
    fn quoted_and_unquoted_exp_values_read_the_same() {
        for (raw, plain) in [
            ("\"1\"", "1"),
            ("'1'", "1"),
            (" \" on \" ", "on"),
            ("\"8\"", "8"),
            ("1", "1"),
            ("\"", "\""),
            ("\"1'", "\"1'"),
            ("''", ""),
            ("\"a\"b\"", "a\"b"),
        ] {
            assert_eq!(env_value_unquoted(raw), plain, "{raw}");
        }
        for on in ["\"1\"", "'1'", "\"true\"", "'yes'", "\"On\""] {
            assert!(exp_value_on(on), "{on}");
        }
        for off in ["\"0\"", "'off'", "\"\"", "\"1'"] {
            assert!(!exp_value_on(off), "{off}");
        }
        // The field run's three flags, quoted: listed by name as on.
        let vars = [
            ("DAIRI_EXP_SENDPREP_CPU_BOUND", "\"1\""),
            ("DAIRI_EXP_THIN_FAST_PROMOTE", "\"1\""),
            ("DAIRI_EXP_THIN_SHARDS8", "'1'"),
            ("DAIRI_EXP_DSTORAGE_SLOTS", "\"8\""),
            ("DAIRI_EXP_OFF_QUOTED", "\"0\""),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()));
        assert_eq!(
            exp_flags_in(vars.into_iter()),
            [
                "DAIRI_EXP_DSTORAGE_SLOTS=8",
                "DAIRI_EXP_OFF_QUOTED=0",
                "DAIRI_EXP_SENDPREP_CPU_BOUND",
                "DAIRI_EXP_THIN_FAST_PROMOTE",
                "DAIRI_EXP_THIN_SHARDS8"
            ]
        );
    }

    #[test]
    fn default_on_experiments_stay_on_unless_explicitly_turned_off() {
        // Unset, empty, on or any other value: on.
        for value in [None, Some(""), Some("1"), Some("\"1\""), Some("yes"), Some("8")] {
            assert!(exp_default_on(value), "{value:?}");
        }
        // An explicit off, quoted or not: off, for A/B runs.
        for value in ["0", "off", "FALSE", "no", " 0 ", "\"0\"", "'off'"] {
            assert!(!exp_default_on(Some(value)), "{value}");
        }
        // The two default-on experiments read so (none set in this test run).
        for name in ["THIN_SHARDS8", "THIN_FAST_PROMOTE"] {
            if std::env::var_os(format!("DAIRI_EXP_{name}")).is_none() {
                assert!(exp_flag_default_on(name), "{name} is on by default");
                assert!(!exp_flag(name), "a default-off read of {name} stays off");
            }
        }
        // The CPU-bound send bypass is back to opt-in (read with `exp_flag`).
        if std::env::var_os("DAIRI_EXP_SENDPREP_CPU_BOUND").is_none() {
            assert!(!exp_flag("SENDPREP_CPU_BOUND"));
        }
        let key = "DAIRI_UNIT_TEST_GATE_NO_YES_01";
        // SAFETY: isolated unique env var name only used in this test.
        unsafe {
            for off in ["0", "off", "false", "no", "NO", "\"no\"", "'No'"] {
                std::env::set_var(key, off);
                assert!(!enabled_by_default(key), "{off}");
                assert!(!enabled_opt_in(key), "{off}");
            }
            for on in ["1", "on", "true", "yes", "YES", "\"yes\"", "'Yes'"] {
                std::env::set_var(key, on);
                assert!(enabled_by_default(key), "{on}");
                assert!(enabled_opt_in(key), "{on}");
            }
            std::env::remove_var(key);
        }
    }

    #[test]
    fn exp_flags_list_every_dairi_exp_variable_set() {
        let vars = [
            ("DAIRI_EXP_THIN_SHARDS8", "1"),
            ("DAIRI_EXP_SENDPREP_CPU_BOUND", "on"),
            ("DAIRI_EXP_THIN_FAST_PROMOTE", "0"),
            ("DAIRI_EXP_EMPTY", ""),
            ("DAIRI_EXP_DSTORAGE_SLOTS", " 8 "),
            ("DAIRI_EXP_OFF_WORD", "off"),
            ("DAIRI_HITCH_MS", "1"),
            ("LARP_EXP_OLD", "1"),
        ]
        .map(|(k, v)| (k.to_owned(), v.to_owned()));
        // An explicit off is listed too: it turns a default-on experiment off.
        assert_eq!(
            exp_flags_in(vars.into_iter()),
            [
                "DAIRI_EXP_DSTORAGE_SLOTS=8",
                "DAIRI_EXP_OFF_WORD=off",
                "DAIRI_EXP_SENDPREP_CPU_BOUND",
                "DAIRI_EXP_THIN_FAST_PROMOTE=0",
                "DAIRI_EXP_THIN_SHARDS8"
            ]
        );
        for on in ["1", " yes ", "TRUE", "On"] {
            assert!(exp_value_on(on), "{on}");
        }
        for off in ["0", "", "off", "false", "2"] {
            assert!(!exp_value_on(off), "{off}");
        }
    }

    #[test]
    fn env_var_resolves_prefixed_and_unprefixed_suffixes_with_dairi_precedence() {
        let suffix = "UNIT_TEST_DAIRI_ENV_KEY_01";
        let dairi_k = format!("DAIRI_{suffix}");
        let larp_k = format!("LARP_{suffix}");
        // SAFETY: isolated unique env var names only used in this test.
        unsafe {
            std::env::remove_var(&dairi_k);
            std::env::remove_var(&larp_k);
            std::env::remove_var(suffix);

            std::env::set_var(&larp_k, "from_larp");
            assert_eq!(env_var(suffix).as_deref(), Ok("from_larp"));
            assert_eq!(env_var(&larp_k).as_deref(), Ok("from_larp"));
            assert_eq!(env_var(&dairi_k).as_deref(), Ok("from_larp"));

            std::env::set_var(&dairi_k, "from_dairi");
            assert_eq!(env_var(suffix).as_deref(), Ok("from_dairi"));
            assert_eq!(env_var(&larp_k).as_deref(), Ok("from_dairi"));
            assert_eq!(env_var(&dairi_k).as_deref(), Ok("from_dairi"));
            assert_eq!(env_var_os(suffix).as_deref(), Some(std::ffi::OsStr::new("from_dairi")));

            std::env::remove_var(&dairi_k);
            std::env::remove_var(&larp_k);
        }
    }

    #[test]
    fn thread_budget_coordinates_threads_without_oversubscribing_4c_to_32t() {
        let low = thread_budget_for(CpuTopology { physical_cores: 4, logical_threads: 8, l3_domains: 1, ecores: 0 });
        assert_eq!((low.recording_threads, low.translate_workers, low.submit_ahead_auto), (5, 3, false));
        assert!(low.recording_threads + low.translate_workers <= 8);

        let mid = thread_budget_for(CpuTopology { physical_cores: 6, logical_threads: 12, l3_domains: 1, ecores: 0 });
        assert_eq!((mid.recording_threads, mid.translate_workers, mid.submit_ahead_auto), (6, 4, false));
        assert!(mid.recording_threads + mid.translate_workers <= 10);

        let zen2_8c = thread_budget_for(CpuTopology { physical_cores: 8, logical_threads: 16, l3_domains: 2, ecores: 0 });
        assert_eq!((zen2_8c.recording_threads, zen2_8c.translate_workers, zen2_8c.submit_ahead_auto), (7, 7, false));
        assert!(zen2_8c.recording_threads + zen2_8c.translate_workers <= 14);

        let high_12c = thread_budget_for(CpuTopology { physical_cores: 12, logical_threads: 24, l3_domains: 2, ecores: 0 });
        assert_eq!((high_12c.recording_threads, high_12c.translate_workers, high_12c.submit_ahead_auto), (8, 10, true));

        let desktop_16c = thread_budget_for(CpuTopology { physical_cores: 16, logical_threads: 32, l3_domains: 2, ecores: 0 });
        assert_eq!((desktop_16c.recording_threads, desktop_16c.translate_workers, desktop_16c.submit_ahead_auto), (8, 12, true));

        let hybrid = thread_budget_for(CpuTopology { physical_cores: 16, logical_threads: 24, l3_domains: 1, ecores: 16 });
        assert_eq!((hybrid.recording_threads, hybrid.translate_workers, hybrid.submit_ahead_auto), (8, 10, true));
    }
}
