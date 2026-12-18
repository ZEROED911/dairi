//! `larp`: the command-line front end.
//!
//! Every command reads the user's own files and writes only to stdout or to
//! the user's cache directory (outside the repository).

mod agility;
mod census;
mod copyback;
mod heap_events;
mod hooks;
mod inspect;
mod mips;
mod mods;
mod pieces;
mod run;
mod shader;
mod subrender;
mod translate;
mod weather;

use std::path::PathBuf;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};

/// The process's allocator: mimalloc v3 (3.3.2), whose per-thread heaps
/// keep the translation workers and the recording threads from queueing on
/// the system heap's locks. Only Rust's global allocator goes through
/// mimalloc; the title's CRT `malloc`, `XMemVirtualAlloc`, D3D12 and the
/// driver keep the system's heaps and `VirtualAlloc`.
#[cfg(not(feature = "diagnostics"))]
#[global_allocator]
static HEAP: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[cfg(feature = "diagnostics")]
#[global_allocator]
static HEAP: larp_gpu::Counting<mimalloc::MiMalloc> = larp_gpu::Counting(mimalloc::MiMalloc);

/// mimalloc commit tuning, from DarlingLucia `03ad2d8` (on the MiniXS
/// v2.1 base): purge freed pages after 200 ms instead of v3's 1000 ms and
/// commit page memory on demand, part of the lower commit charge of
/// DarlingLucia's v2.1.1 low-spec preset. Enum ids of `mi_option_e` in the mimalloc v3 the
/// `mimalloc` 0.1.52 / `libmimalloc-sys` 0.1.49 crates build (their default;
/// no `v2` feature here), checked against `c_src/mimalloc/v3/include/mimalloc.h`:
/// `mi_option_purge_delay` = 15, `mi_option_page_commit_on_demand` = 40.
/// Recheck both when bumping `libmimalloc-sys` (v2 has no
/// `page_commit_on_demand`; its option list ends at 38).
#[cfg(windows)]
const MI_OPTION_PURGE_DELAY: i32 = 15;
#[cfg(windows)]
const MI_OPTION_PAGE_COMMIT_ON_DEMAND: i32 = 40;

#[cfg(windows)]
unsafe extern "C" {
    // Exported by the mimalloc library the `mimalloc` crate links (without
    // its `extended` feature the binding is not re-exported).
    fn mi_option_set_default(option: i32, value: std::ffi::c_long);
    fn mi_is_in_heap_region(p: *const std::ffi::c_void) -> bool;
    fn mi_collect(force: bool);
}

/// mimalloc's purge delay on a PC with `ram` bytes of RAM: 200 ms (the
/// low-spec tuning above) under 24 GB, and v3's own 1000 ms from 24 GB.
/// A freed page purged and touched again is committed and zeroed again, a
/// soft fault each time; the v2.3.0 playtest on 32 GB faulted 40,000 to
/// 100,000 pages a second. On a PC with RAM to spare the pages wait a
/// second instead, and when free commit runs short the pressure governor
/// (`on_pressure` below) purges them all at once anyway.
fn purge_delay_ms(ram: u64) -> std::ffi::c_long {
    if ram >= 24 << 30 { 1000 } else { 200 }
}

/// Sets mimalloc's defaults (DarlingLucia / MiniXS tuning above). Defaults
/// only: a `MIMALLOC_PURGE_DELAY` / `MIMALLOC_PAGE_COMMIT_ON_DEMAND`
/// environment variable marks its option initialised and still wins.
#[cfg(windows)]
fn tune_allocator() {
    // SAFETY: writes mimalloc's option table for valid v3 option ids only.
    unsafe {
        mi_option_set_default(MI_OPTION_PURGE_DELAY, purge_delay_ms(larp_gpu::physical_ram()));
        mi_option_set_default(MI_OPTION_PAGE_COMMIT_ON_DEMAND, 1);
    }
    // The memory line names the allocator's memory (`heap_mb`), and under
    // memory pressure the allocator gives its freed pages back at once
    // rather than after its purge delay.
    larp_gpu::on_heap_test(|at| {
        // SAFETY: a query about an address; nothing is read there.
        unsafe { mi_is_in_heap_region(at as *const std::ffi::c_void) }
    });
    larp_gpu::on_pressure(|pressed| {
        if !pressed {
            return 0;
        }
        let before = larp_gpu::private_commit();
        // SAFETY: collects this thread's heap and purges the freed pages
        // of every arena; no pointer is given.
        unsafe { mi_collect(true) };
        before.saturating_sub(larp_gpu::private_commit())
    });
}

/// The build's identity (`build.rs` `build_id`), kept in the executable as
/// `DAIRI-BUILD-ID:<id>;` for the release script to check and logged at start.
#[used]
static BUILD_ID: &str = concat!("DAIRI-BUILD-ID:", env!("DAIRI_BUILD_ID"), ";");

#[derive(Parser)]
#[command(
    name = "dairi",
    version,
    about = "DAIRI — Standalone Windows x64 D3D12 Compatibility Layer"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Summarise one PE image: headers, sections, imports, TLS, build id.
    Inspect {
        file: PathBuf,
        /// List every imported function.
        #[arg(long)]
        imports: bool,
        /// List every exported function.
        #[arg(long)]
        exports: bool,
    },
    /// Aggregate the imports of every PE image under the given paths and
    /// show which ones our runtime covers. Defaults to the game directory
    /// (`DAIRI_GAME_DIR`).
    Census {
        paths: Vec<PathBuf>,
        /// Do not count host pass-through as covered.
        #[arg(long)]
        strict: bool,
        /// List every missing `dll!function`, most used first.
        #[arg(long)]
        missing: bool,
    },
    /// List the `dll!export` pairs an import library describes.
    LibExports {
        lib: PathBuf,
        /// List every export, not just per-DLL counts.
        #[arg(long)]
        list: bool,
    },
    /// Find shader containers in files or directories (also inside engine
    /// archives, if uncompressed) and report their layout.
    ShaderInfo {
        paths: Vec<PathBuf>,
        /// Print one line per container found.
        #[arg(long)]
        verbose: bool,
        /// Also list the decoded native instructions (implies --verbose).
        #[arg(long)]
        disasm: bool,
    },
    /// Run every shader found (containers, SGD5 files) through the
    /// translator and report what it cannot handle yet.
    Translate {
        paths: Vec<PathBuf>,
        /// Check emitted DXIL with dxil.dll's validator (`DAIRI_DXIL`,
        /// else the newest Windows SDK's).
        #[arg(long)]
        validate: bool,
        /// Also create a host D3D12 pipeline for each emitted shader.
        #[arg(long)]
        pipelines: bool,
        /// Print one line per program and outcome.
        #[arg(long)]
        list: bool,
        /// Worker threads (default: every logical core; with --pipelines
        /// 3/4 of them, 2 to 24, fewer on low commit headroom).
        #[arg(long)]
        jobs: Option<usize>,
    },
    /// Pre-warm the gameplay disk shader cache (`DAIRI_CACHE_DIR/shaders`)
    /// using the exact same host device limits and cache key as `dairi run`.
    PrepareShaders {
        paths: Vec<PathBuf>,
        /// Also warm host D3D12 pipelines for each translated shader.
        #[arg(long)]
        pipelines: bool,
        /// Worker threads (default: every logical core; with --pipelines
        /// 3/4 of them, 2 to 24, fewer on low commit headroom).
        #[arg(long)]
        jobs: Option<usize>,
    },
    /// Prepare, map and bind a title executable; with --execute, run it.
    Run {
        exe: PathBuf,
        /// What unimplemented imports do when called.
        #[arg(long, value_enum, default_value_t = Unimplemented::Trap)]
        unimplemented: Unimplemented,
        /// Disable host pass-through (everything must be implemented by us).
        #[arg(long)]
        strict: bool,
        /// Actually start the title. Without it, stop after binding.
        #[arg(long)]
        execute: bool,
        /// The console model the title sees (device type, memory).
        #[arg(long, value_enum, default_value_t = Console::SeriesX)]
        console: Console,
        /// Target in MB for lowering texture and geometry category budgets,
        /// relative to the console's streaming pool. The native total pool
        /// stays available for required loads. The title drops levels to fit
        /// the category targets.
        #[arg(long, value_name = "MB")]
        stream_budget: Option<u64>,
        /// The budget of the card's memory the layer goes by, in MB, in
        /// place of the system's where it is lower: for a card other
        /// programs share, or to run as a smaller card.
        #[arg(long, value_name = "MB")]
        card_budget: Option<u64>,
        /// Arguments for the title, after `--` (it reads the whole command
        /// line; a title that relaunches itself passes some).
        #[arg(last = true)]
        title_args: Vec<String>,
    },
    /// Show the paths the environment gives (`DAIRI_GAME_DIR`,
    /// `DAIRI_CACHE_DIR`, `DAIRI_DATA_DIR`) and check them.
    Config,
    /// Put NVIDIA's shader heap setting into this program's driver profile
    /// (`larp-gpu` `nvprofile.rs`). Exit code 0 set, 1 failed, 2 needs
    /// administrator rights, 3 nothing to do here.
    Nvprofile {
        /// Also set this program's power management mode: `max` (prefer
        /// maximum performance) or the value to put back (said before as
        /// `power_before=`).
        #[arg(long, value_name = "MODE")]
        power: Option<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Unimplemented {
    Trap,
    Zero,
}

#[derive(Clone, Copy, ValueEnum)]
enum Console {
    SeriesX,
    SeriesS,
}

fn main() -> Result<()> {
    if std::env::args_os().nth(1).is_some_and(|arg| arg == "--driver-cache-worker") {
        return larp_gpu::pipeline::driver_cache_worker().map_err(Into::into);
    }
    larp_gpu::framehistory::launch();
    #[cfg(windows)]
    tune_allocator();
    larp_core::logging::init();
    larp_gpu::framehistory::set_log_stats(larp_core::logging::stats);
    // Logs the whole marker so link-time optimisation cannot drop its text.
    tracing::info!(build = std::hint::black_box(BUILD_ID), "dairi build");
    larp_tracy::thread_name("larp-main");
    larp_tracy::wait_for_profiler();
    let cli = Cli::parse();
    match cli.command {
        Command::Inspect {
            file,
            imports,
            exports,
        } => inspect::run(&file, imports, exports),
        Command::Census {
            paths,
            strict,
            missing,
        } => census::run(paths, strict, missing),
        Command::LibExports { lib, list } => inspect::lib_exports(&lib, list),
        Command::ShaderInfo {
            paths,
            verbose,
            disasm,
        } => shader::run(paths, verbose || disasm, disasm),
        Command::Translate {
            paths,
            validate,
            pipelines,
            list,
            jobs,
        } => {
            // `DAIRI_VIEW_LIMIT`/`LARP_VIEW_LIMIT=<null slot>`: translate as on a host whose view heap is capped
            // there, with the end of the title's slots that follows from it.
            if let Some(n) = std::env::var("DAIRI_VIEW_LIMIT")
                .or_else(|_| std::env::var("LARP_VIEW_LIMIT"))
                .ok()
                .and_then(|v| v.parse().ok())
            {
                larp_hle::translate_as_host(n);
            }
            translate::run(paths, validate, pipelines, list, jobs)
        }
        Command::PrepareShaders {
            paths,
            pipelines,
            jobs,
        } => translate::prepare_shaders(paths, pipelines, jobs),
        Command::Run {
            exe,
            unimplemented,
            strict,
            execute,
            console,
            stream_budget,
            card_budget,
            title_args,
        } => {
            // Mods load before the title is mapped and started, as LarpCity's do.
            if execute {
                mods::start_ultrawide(exe.parent());
                mods::load_mods();
            }
            run::run(&exe, unimplemented, strict, execute, console, stream_budget, card_budget, &title_args)
        }
        Command::Config => show_config(),
        Command::Nvprofile { power: None } => std::process::exit(larp_hle::nvprofile::command()),
        Command::Nvprofile { power: Some(power) } => std::process::exit(larp_hle::nvprofile::power_command(&power)),
    }
}

fn show_config() -> Result<()> {
    let cfg = larp_core::Config::load()?;
    let game = match &cfg.game_dir {
        Some(p) if p.exists() => format!("{}", p.display()),
        Some(p) => format!("{}  (does not exist)", p.display()),
        None => "(not set)".to_owned(),
    };
    println!("game_dir    : {game}");
    println!("cache_dir   : {}", cfg.cache_dir.display());
    println!("data_dir    : {}", cfg.data_dir.display());
    for p in cfg.game_dir.iter().chain([&cfg.cache_dir, &cfg.data_dir]) {
        if let Err(e) = larp_core::ensure_outside_repo(p) {
            println!("POLICY VIOLATION: {e}");
        }
    }
    Ok(())
}

/// Paths given on the command line, or the game directory (`DAIRI_GAME_DIR` / `LARP_GAME_DIR`).
pub(crate) fn default_paths(paths: Vec<PathBuf>) -> Result<Vec<PathBuf>> {
    if !paths.is_empty() {
        return Ok(paths);
    }
    let game = larp_core::Config::load()?.game_dir;
    anyhow::ensure!(
        game.is_some(),
        "no paths given and DAIRI_GAME_DIR / LARP_GAME_DIR is not set"
    );
    Ok(game.into_iter().collect())
}

#[cfg(test)]
mod tests {
    #[test]
    fn freed_pages_wait_a_second_only_with_ram_to_spare() {
        assert_eq!(super::purge_delay_ms(16 << 30), 200);
        assert_eq!(super::purge_delay_ms(0), 200);
        assert_eq!(super::purge_delay_ms(24 << 30), 1000);
        assert_eq!(super::purge_delay_ms(32 << 30), 1000);
    }
}
