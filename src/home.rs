//! `FERRIC_HOME`: everything ferric writes outside the targets it serves.
//!
//! ```text
//! bin/cargo                 symlink to ferric: the shim (only on PATH via `ferric env`)
//! slots/<pool>/capacity     authoritative slot count; slot-<i>; waiting/<pid>
//! leases/ targets/          (phases 02 and 05)
//! kache/config.toml         the only KACHE_CONFIG; kache/store/ kache/runtime/ kache/kache.log
//! kache/shims/cargo         symlink to the pinned kache (Kache's cargo shim)
//! events.jsonl              append-only event and audit log
//! config.toml               ferric's own settings (optional)
//! ```

use std::path::{Path, PathBuf};

use anyhow::Context as _;

/// The environment variable naming ferric's directory.
pub const HOME_ENV: &str = "FERRIC_HOME";

/// A slot pool. Pools are taken in the fixed global order
/// `Cold` → `Seed` → `Build` (then the target lease, phase 05).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Pool {
    /// Heavy cargo commands machine-wide (default capacity 3).
    Build,
    /// Builds expected to be cold (default capacity 1).
    Cold,
    /// New targets being seeded by Kache (capacity 1, phase 03).
    Seed,
}

impl Pool {
    /// Every pool, in acquisition order.
    pub const ALL: [Pool; 3] = [Pool::Cold, Pool::Seed, Pool::Build];

    /// The pool's directory name.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Pool::Build => "build",
            Pool::Cold => "cold",
            Pool::Seed => "seed",
        }
    }

    /// The capacity `ferric setup` gives a new pool.
    #[must_use]
    pub fn default_capacity(self) -> usize {
        match self {
            Pool::Build => 3,
            Pool::Cold | Pool::Seed => 1,
        }
    }

    /// Parses a pool name.
    #[must_use]
    pub fn parse(name: &str) -> Option<Pool> {
        Pool::ALL.into_iter().find(|p| p.name() == name)
    }
}

/// Ferric's directory and the paths inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Home {
    root: PathBuf,
}

impl Home {
    /// `$FERRIC_HOME`, else `$HOME/.ferric`. The directory need not exist.
    ///
    /// # Errors
    ///
    /// Neither variable is set, or `FERRIC_HOME` is relative.
    pub fn from_env() -> anyhow::Result<Home> {
        if let Some(root) = std::env::var_os(HOME_ENV).filter(|v| !v.is_empty()) {
            return Home::checked(PathBuf::from(root));
        }
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .context("neither FERRIC_HOME nor HOME is set")?;
        Home::checked(PathBuf::from(home).join(".ferric"))
    }

    /// A home at `root`, which must be absolute and valid UTF-8: Kache reads
    /// `KACHE_CONFIG` as Unicode and silently ignores a path it can't
    /// decode, falling back to another config.
    ///
    /// # Errors
    ///
    /// `root` is relative or not UTF-8.
    pub fn checked(root: PathBuf) -> anyhow::Result<Home> {
        anyhow::ensure!(root.is_absolute(), "{HOME_ENV} must be an absolute path");
        anyhow::ensure!(
            root.to_str().is_some(),
            "{HOME_ENV} must be valid UTF-8: {}",
            root.display()
        );
        Ok(Home { root })
    }

    /// A home at `root` (tests, `--home`).
    #[must_use]
    pub fn at(root: impl Into<PathBuf>) -> Home {
        Home { root: root.into() }
    }

    /// The root directory.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// `bin/`: the shim directory `ferric env` puts first on `PATH`.
    #[must_use]
    pub fn bin_dir(&self) -> PathBuf {
        self.root.join("bin")
    }

    /// `bin/cargo`: the shim symlink.
    #[must_use]
    pub fn shim_path(&self) -> PathBuf {
        self.bin_dir().join("cargo")
    }

    /// `slots/`.
    #[must_use]
    pub fn slots_dir(&self) -> PathBuf {
        self.root.join("slots")
    }

    /// `slots/<pool>/`.
    #[must_use]
    pub fn pool_dir(&self, pool: Pool) -> PathBuf {
        self.slots_dir().join(pool.name())
    }

    /// `kache/`.
    #[must_use]
    pub fn kache_dir(&self) -> PathBuf {
        self.root.join("kache")
    }

    /// `kache/config.toml`: the only `KACHE_CONFIG`.
    #[must_use]
    pub fn kache_config(&self) -> PathBuf {
        self.kache_dir().join("config.toml")
    }

    /// `kache/store/`: `KACHE_CACHE_DIR` and `local_store`.
    #[must_use]
    pub fn kache_store(&self) -> PathBuf {
        self.kache_dir().join("store")
    }

    /// `kache/runtime/`: `KACHE_RUNTIME_DIR` and `runtime_dir`.
    #[must_use]
    pub fn kache_runtime(&self) -> PathBuf {
        self.kache_dir().join("runtime")
    }

    /// `kache/kache.log`: `KACHE_LOG_FILE_PATH`.
    #[must_use]
    pub fn kache_log(&self) -> PathBuf {
        self.kache_dir().join("kache.log")
    }

    /// `kache/shims/`: holds Kache's `cargo` shim symlink.
    #[must_use]
    pub fn kache_shim_dir(&self) -> PathBuf {
        self.kache_dir().join("shims")
    }

    /// `kache/shims/cargo`: symlink to the pinned kache binary.
    #[must_use]
    pub fn kache_shim(&self) -> PathBuf {
        self.kache_shim_dir().join("cargo")
    }

    /// `events.jsonl`.
    #[must_use]
    pub fn events_path(&self) -> PathBuf {
        self.root.join("events.jsonl")
    }

    /// `flaky.toml`: ferric's own list of known flaky tests (phase 08).
    #[must_use]
    pub fn flaky_list(&self) -> PathBuf {
        self.root.join("flaky.toml")
    }

    /// `config.toml`: ferric's own (optional) settings.
    #[must_use]
    pub fn config_path(&self) -> PathBuf {
        self.root.join("config.toml")
    }

    /// `targets/`: the target registry (phase 02).
    #[must_use]
    pub fn targets_dir(&self) -> PathBuf {
        self.root.join("targets")
    }

    /// `leases/`: per-target leases (phase 05).
    #[must_use]
    pub fn leases_dir(&self) -> PathBuf {
        self.root.join("leases")
    }
}
