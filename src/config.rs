//! Ferric's own settings: `$FERRIC_HOME/config.toml` (optional) plus a few
//! environment overrides. Pool capacities are not here: they live in
//! `slots/<pool>/capacity`, so every process agrees on them.

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};

use anyhow::Context as _;
use serde::Deserialize;

use crate::home::Home;

/// The whole configuration.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    /// `CARGO_BUILD_JOBS` given to builds when unset (`0` = leave unset).
    pub jobs: u32,
    /// The shim.
    pub shim: ShimConfig,
    /// Kache.
    pub kache: KacheConfig,
    /// Free-space floors (phase 06).
    pub floors: Floors,
    /// Roots under which linked worktrees count as ferric-managed without
    /// fleet hints (phase 05). Empty by default.
    pub managed_roots: Vec<PathBuf>,
    /// Roots ferric never manages, whatever else says (phase 05).
    pub protected_roots: Vec<PathBuf>,
    /// Worktree lifecycle hints (phase 02).
    pub hints: HintsConfig,
    /// Seeding admission (phase 03).
    pub seed: SeedConfig,
    /// Pruning (phase 05).
    pub prune: PruneConfig,
    /// The dyld watchdog (phase 07, macOS).
    pub watchdog: WatchdogConfig,
}

/// `[watchdog]` (phase 07): a build process stuck at `_dyld_start`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WatchdogConfig {
    /// On by default (macOS only).
    pub enabled: bool,
    /// Seconds a process's user time must stay unchanged to be a candidate.
    pub stall_s: u64,
    /// Seconds a stall with backlog evidence, or a doubt, waits before
    /// the kill.
    pub backlog_max_s: u64,
    /// Reruns of a build whose stuck process was killed, per invocation.
    pub retries: u32,
}

/// The least `[watchdog] stall_s` and `backlog_max_s` (release builds).
pub const WATCHDOG_FLOOR_S: u64 = 10;

impl Default for WatchdogConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            stall_s: 50,
            backlog_max_s: 180,
            retries: 2,
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            jobs: 8,
            shim: ShimConfig::default(),
            kache: KacheConfig::default(),
            floors: Floors::default(),
            managed_roots: Vec::new(),
            protected_roots: Vec::new(),
            hints: HintsConfig::default(),
            seed: SeedConfig::default(),
            prune: PruneConfig::default(),
            watchdog: WatchdogConfig::default(),
        }
    }
}

/// `[prune]`, in days (phase 05).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct PruneConfig {
    /// Incremental entries older than this are aged.
    pub incremental_days: u64,
    /// `.dSYM` dirs and `.dsym.tar` files older than this are aged.
    pub dsym_days: u64,
    /// With `managed_roots` evidence only, a whole delete needs the target
    /// idle at least this long.
    pub delete_idle_days: u64,
    /// The incremental sweep: a target with no build for this
    /// many hours has its allowlisted `incremental/<crate>-<hash>` dirs
    /// deleted.
    pub incremental_idle_hours: u64,
    /// The incremental sweep: a target whose incremental dirs hold more
    /// than this many GiB has them deleted, idle or not (never under a
    /// build: the lease is checked first).
    pub incremental_cap_gib: u64,
    /// The incremental sweep runs in the background after a build (at most
    /// once an hour, one at a time machine-wide, at nice 10).
    pub incremental_sweep: bool,
    /// The incremental sweep deletes in batches of at most this many GiB
    /// (see `pace`). More only with `incremental_limits_allowance`.
    pub incremental_batch_gib: u64,
    /// The least pause after every batch, in seconds. Less only with
    /// `incremental_limits_allowance`.
    pub incremental_pause_secs: u64,
    /// The most GiB the incremental sweep deletes per UTC day. More only
    /// with `incremental_limits_allowance`.
    pub incremental_day_gib: u64,
    /// The explicit allowance for larger batches, a larger day's cap or a
    /// shorter pause than the defaults (20 GiB, 100 GiB, 120 s).
    pub incremental_limits_allowance: bool,
    /// The opt-in for incremental deletion. Off by default, and
    /// nothing in ferric turns it on: without it the sweep (background and
    /// `prune --incremental`) only plans and reports, and `--apply` stops
    /// with an error. Turning it on is a later, separately gated change.
    pub incremental_delete: bool,
}

impl Default for PruneConfig {
    fn default() -> Self {
        Self {
            incremental_days: 2,
            dsym_days: 2,
            delete_idle_days: 7,
            incremental_idle_hours: 4,
            incremental_cap_gib: 20,
            incremental_sweep: true,
            incremental_batch_gib: crate::pace::BATCH_GIB,
            incremental_pause_secs: crate::pace::PAUSE_SECS,
            incremental_day_gib: crate::pace::DAY_GIB,
            incremental_limits_allowance: false,
            incremental_delete: false,
        }
    }
}

/// `[seed]`, in seconds (phase 03).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SeedConfig {
    /// The most one admission waits for the `seed` slot.
    pub seed_wait_s: u64,
    /// The most one admission waits for an idle donor.
    pub donor_wait_s: u64,
    /// The longest a seeded build holds `seed` after launch.
    pub window_cap_s: u64,
}

impl Default for SeedConfig {
    fn default() -> Self {
        Self {
            seed_wait_s: 1200,
            donor_wait_s: 120,
            window_cap_s: 60,
        }
    }
}

/// `[shim]`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ShimConfig {
    /// Passes through ferric's shim allowed in one process chain.
    pub max_depth: u32,
    /// Nested heavy builds allowed to run at once under one held slot.
    pub max_nested: u32,
}

impl Default for ShimConfig {
    fn default() -> Self {
        Self {
            max_depth: 8,
            max_nested: 8,
        }
    }
}

/// `[kache]`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct KacheConfig {
    /// Put Kache's cargo shim behind ferric's (`FERRIC_KACHE` overrides).
    pub enabled: bool,
    /// The pinned kache binary (`FERRIC_KACHE_BIN` overrides).
    pub bin: PathBuf,
    /// `bin` as the config file (or the default) gives it, before any
    /// environment override: the only path that identifies Kache's daemon.
    #[serde(skip)]
    pub file_bin: PathBuf,
    /// The version `kache --version` must report.
    pub expected_version: String,
}

impl Default for KacheConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            bin: PathBuf::from("~/.kache-pilot/bin/kache"),
            file_bin: PathBuf::new(),
            expected_version: "2.0.0".to_owned(),
        }
    }
}

/// `[floors]`, in GiB (phase 06).
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Floors {
    /// Below this: warn.
    pub soft_gib: u64,
    /// Below this: wait.
    pub hard_gib: u64,
    /// Below this: refuse.
    pub refuse_gib: u64,
    /// Extra headroom a cold build needs.
    pub cold_reserve_gib: u64,
    /// The longest one wait for space lasts, in seconds (its passes
    /// together; only time spent waiting for space); then the build is
    /// refused (exit 88). 0: no limit.
    pub wait_max_s: u64,
}

impl Default for Floors {
    fn default() -> Self {
        Self {
            soft_gib: 250,
            hard_gib: 150,
            refuse_gib: 50,
            cold_reserve_gib: 25,
            wait_max_s: 1800,
        }
    }
}

/// `[hints]` (phase 02).
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct HintsConfig {
    /// Ask `fleet wt hints --json` when `fleet` is on `PATH`.
    pub fleet: Option<bool>,
    /// A hints file in fleet's shape, written by any harness.
    pub file: Option<PathBuf>,
}

impl Config {
    /// Reads `home`'s config file (absent = defaults), then applies
    /// `FERRIC_JOBS`, `FERRIC_KACHE` and `FERRIC_KACHE_BIN`, and expands a
    /// leading `~/` in paths.
    ///
    /// # Errors
    ///
    /// The file exists but cannot be read or parsed, or an override is
    /// malformed.
    pub fn load(home: &Home) -> anyhow::Result<Config> {
        let path = home.config_path();
        let mut cfg = match std::fs::read_to_string(&path) {
            Ok(text) => toml::from_str::<Config>(&text)
                .with_context(|| format!("parse {}", path.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Config::default(),
            Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
        };
        anyhow::ensure!(
            (1..=16).contains(&cfg.shim.max_depth),
            "{}: [shim].max_depth must be between 1 and 16 (got {})",
            path.display(),
            cfg.shim.max_depth
        );
        if let Some(why) = crate::space::invalid(&cfg.floors) {
            anyhow::bail!("{}: {why}", path.display());
        }
        // Release builds: the watchdog never kills an exec that waited at
        // `_dyld_start` for a moment (debug builds lower these for tests).
        #[cfg(not(debug_assertions))]
        anyhow::ensure!(
            cfg.watchdog.stall_s >= WATCHDOG_FLOOR_S
                && cfg.watchdog.backlog_max_s >= WATCHDOG_FLOOR_S,
            "{}: [watchdog].stall_s and backlog_max_s must be at least {WATCHDOG_FLOOR_S} (got {} and {})",
            path.display(),
            cfg.watchdog.stall_s,
            cfg.watchdog.backlog_max_s
        );
        anyhow::ensure!(
            (1..=64).contains(&cfg.shim.max_nested),
            "{}: [shim].max_nested must be between 1 and 64 (got {})",
            path.display(),
            cfg.shim.max_nested
        );
        cfg.kache.file_bin = expand_tilde(&cfg.kache.bin);
        if let Some(v) = std::env::var_os("FERRIC_JOBS") {
            cfg.jobs = v
                .to_str()
                .and_then(|s| s.parse().ok())
                .context("FERRIC_JOBS must be a number")?;
        }
        if let Some(v) = std::env::var_os("FERRIC_KACHE") {
            cfg.kache.enabled = match v.to_str() {
                Some("1" | "true" | "on") => true,
                Some("0" | "false" | "off") => false,
                _ => anyhow::bail!("FERRIC_KACHE must be 0 or 1"),
            };
        }
        if let Some(v) = std::env::var_os("FERRIC_KACHE_BIN").filter(|v| !v.is_empty()) {
            cfg.kache.bin = PathBuf::from(v);
        }
        cfg.kache.bin = expand_tilde(&cfg.kache.bin);
        cfg.managed_roots = cfg.managed_roots.iter().map(|p| expand_tilde(p)).collect();
        cfg.protected_roots = cfg
            .protected_roots
            .iter()
            .map(|p| expand_tilde(p))
            .collect();
        if let Some(file) = &mut cfg.hints.file
            && let Some(suffix) = file.as_os_str().as_bytes().strip_prefix(b"~/")
            && let Some(mut home) = std::env::var_os("HOME").filter(|value| !value.is_empty())
        {
            home.push("/");
            home.push(OsStr::from_bytes(suffix));
            *file = home.into();
        }
        Ok(cfg)
    }
}

/// `~/x` → `$HOME/x`; anything else unchanged.
#[must_use]
pub fn expand_tilde(path: &Path) -> PathBuf {
    match (path.strip_prefix("~"), std::env::var_os("HOME")) {
        (Ok(rest), Some(home)) if !home.is_empty() => PathBuf::from(home).join(rest),
        _ => path.to_path_buf(),
    }
}
