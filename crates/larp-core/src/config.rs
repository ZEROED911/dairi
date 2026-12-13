//! Where the user's files live: each from its environment variable, else
//! the default.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use crate::policy::ensure_outside_repo;

#[derive(Debug, Default, Clone)]
pub struct Config {
    /// The user's dump of the title (`LARP_GAME_DIR`).
    pub game_dir: Option<PathBuf>,
    /// Root for all derived data (`LARP_CACHE_DIR`). Always outside the
    /// repository.
    pub cache_dir: PathBuf,
    /// What titles write and must keep, persistent local storage
    /// (`LARP_DATA_DIR`). Never inside the cache, which may be deleted at
    /// any time.
    pub data_dir: PathBuf,
}

impl Config {
    /// Loads configuration from the environment (`DAIRI_*`, falling back to `LARP_*`).
    pub fn load() -> Result<Self> {
        let env_path = |dairi: &str, larp: &str| {
            std::env::var_os(dairi)
                .filter(|v| !v.is_empty())
                .or_else(|| std::env::var_os(larp).filter(|v| !v.is_empty()))
                .map(PathBuf::from)
        };
        let cache_dir = env_path("DAIRI_CACHE_DIR", "LARP_CACHE_DIR")
            .map_or_else(|| default_dir("cache"), Ok)?;
        let data_dir = env_path("DAIRI_DATA_DIR", "LARP_DATA_DIR")
            .map_or_else(|| default_dir("data"), Ok)?;
        Ok(Config {
            game_dir: env_path("DAIRI_GAME_DIR", "LARP_GAME_DIR"),
            cache_dir,
            data_dir,
        })
    }

    /// Returns `<cache>/<sub>`, creating it, after checking that it is outside the source tree.
    pub fn cache_subdir(&self, sub: &str) -> Result<PathBuf> {
        subdir(&self.cache_dir, sub)
    }

    /// Returns `<data>/<sub>`, creating it, after checking that it is outside the source tree.
    pub fn data_subdir(&self, sub: &str) -> Result<PathBuf> {
        subdir(&self.data_dir, sub)
    }
}

fn subdir(root: &Path, sub: &str) -> Result<PathBuf> {
    let dir = root.join(sub);
    ensure_outside_repo(&dir)?;
    std::fs::create_dir_all(&dir).with_context(|| format!("creating {}", dir.display()))?;
    Ok(dir)
}

/// `%LOCALAPPDATA%/larp/<name>` (elsewhere the XDG or home cache).
fn default_dir(name: &str) -> Result<PathBuf> {
    let base = std::env::var_os("LOCALAPPDATA")
        .or_else(|| std::env::var_os("XDG_CACHE_HOME"))
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .context("cannot determine a user directory; set DAIRI_CACHE_DIR and DAIRI_DATA_DIR (or LARP_*)")?;
    Ok(base.join("larp").join(name))
}
