//! Ultrawide and any-resolution support, built into VODKA.
//!
//! This is VI-Ultrawide v0.1.9 by outcome (<https://github.com/outcome/VI-Ultrawide>,
//! commit 2368fc4), vendored as a library instead of a drop-in `dxgi.dll`:
//! `options`, `patches`, `tiles` and `window` are its code, unchanged apart
//! from where `uw-options.ini` lives ([`sys::dll_dir`] now returns the folder
//! given to [`start`]) and the patcher skipping `vodka.exe`'s own image, and [`start_at`] taking VODKA's Resolution option. Its `dxgi.dll` proxy, Wine check and test pad are left
//! out. Thanks to outcome for the mod.
//!
//! [`start`] reads (or creates) `uw-options.ini` in the given folder and
//! starts the in-memory patcher, which waits for the title image to be mapped.
#![allow(unsafe_code, clippy::all)]
mod options;
mod patches;
mod sys;
mod tiles;
mod window;

use std::path::PathBuf;

use sys::{SetEnvironmentVariableW, wide};

fn set_env(k: &str, v: &str) {
    unsafe { SetEnvironmentVariableW(wide(k).as_ptr(), wide(v).as_ptr()) };
}

/// What [`start`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Started {
    /// The resolution the title is patched for, when one is set (res_x/res_y or auto_res).
    pub res: Option<(u32, u32)>,
    /// True when any memory patch was asked for (and the patcher thread started).
    pub patching: bool,
    /// The options file.
    pub ini: PathBuf,
}

/// Reads `uw-options.ini` in `dir` (created there on first start) and starts
/// the patcher and the borderless watcher it asks for. `game_dir` is the
/// title's folder, for the version check (its `MicrosoftGame.Config`).
/// Call once, before the title is mapped.
pub fn start(dir: PathBuf, game_dir: Option<PathBuf>) -> Started {
    start_at(dir, game_dir, None)
}

/// [`start`], or with `hosted` (VODKA's change to the vendored code): only
/// the resolution, aspect and UI patches at that size, for VODKA's own
/// Resolution option asking for a size the title does not list (16:10).
/// `uw-options.ini` is then neither read nor made, and the back-buffer
/// block, the render-target heaps and the page pool are left to VODKA
/// ([`options::Options::hosted`]).
pub fn start_at(dir: PathBuf, game_dir: Option<PathBuf>, hosted: Option<(u32, u32)>) -> Started {
    let _ = std::fs::create_dir_all(&dir);
    let _ = sys::DIR.set(dir.clone());
    if let Some(game) = game_dir
        && std::env::var_os("VICTORY_GAME_DIR").is_none()
    {
        set_env("VICTORY_GAME_DIR", &game.to_string_lossy());
    }
    patches::restore_exe();
    let o = match hosted {
        Some(res) => options::Options { res: Some(res), hosted: true, ..Default::default() },
        None => options::options(),
    };
    if o.disable_upscaling != options::DisableUpscaling::Off {
        set_env("VICTORY_RENDER_SCALE", "1");
    }
    let patching = patches::wanted(&o);
    if patching {
        let o2 = o.clone();
        std::thread::Builder::new()
            .name("ultrawide-patcher".into())
            .spawn(move || patches::memory_patcher(o2))
            .ok();
    }
    if o.borderless != options::Borderless::Off {
        let (mode, res) = (o.borderless, o.res);
        std::thread::Builder::new()
            .name("ultrawide-window".into())
            .spawn(move || window::borderless_watcher(mode, res))
            .ok();
    }
    Started { res: o.res, patching, ini: dir.join("uw-options.ini") }
}

/// VODKA: whether the patches [`start_at`] asked for are in the game, for
/// sizing memory from them: true once every patch of its list is written
/// (waiting while they are being written); otherwise false, and the
/// patcher then writes none for the rest of the run (no late patch to a
/// size the host has already gone without). Call once the game image is
/// loaded, before what depends on the answer.
pub fn settle() -> bool {
    patches::GATE.settle()
}

/// Serializes game-memory FOV hook patching against host hooks.
pub fn with_patch_lock<R>(f: impl FnOnce() -> R) -> R {
    patches::with_patch_lock(f)
}

/// Registers an optional callback invoked with `fov_scale` when ultrawide FOV is configured.
pub fn set_fov_callback(cb: fn(f32)) {
    patches::set_fov_callback(cb);
}

/// The size the UI is laid out at for a `res` output with the default
/// `hud_scale` (4K proportions: at least 3840x2160 in both directions, so
/// 3840x2400 at 16:10), which the Series S UI plane's target is sized to:
/// VODKA's back-buffer budget for a [`start_at`] `hosted` run makes room for it.
pub fn ui_size(res: (u32, u32)) -> (u32, u32) {
    let o = options::Options {
        res: Some(res),
        ..Default::default()
    };
    patches::ui_size(&o).unwrap_or(res)
}
