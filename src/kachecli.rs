//! Typed calls to the pinned Kache CLI: `kache stats --json`, `kache gc
//! --json` and `kache clean --dry-run --json`, run with ferric's Kache
//! environment ([`crate::kacheenv::kache_command`]) and a deadline
//! ([`crate::seed::run_until`]: on a timeout the probe and what it started
//! are killed).
//!
//! The argument lists are fixed constants. No function here takes
//! arguments for Kache, so these calls can only ever ask for a preview of
//! `clean`, never a real one. (`ferric kache` refuses `clean` outright; these
//! calls don't go through it.)
//!
//! The documents are parsed leniently: every field has a default, so a
//! field Kache omits doesn't fail the parse, and unknown fields are ignored.
//! `success: false` in an answer is an error.
//!
//! Callers must keep `SIGCHLD` waitable
//! ([`crate::launch::make_children_waitable`]): an ignored `SIGCHLD` reaps
//! the probe before it can be waited on, and reads as no answer.
//!
//! Output caps: `stats` and `gc` answers are a few KiB and keep
//! `run_until`'s 1 MiB. `clean --dry-run --json` has one row per tracked
//! target, about 700 bytes each in a qualification run's data
//! (19 rows in 13 KiB). 1 MiB would hold
//! about 1,400 targets, and Kache keeps every target it has tracked on the
//! machine, so it gets [`CLEAN_CAP`] instead.

use std::ffi::OsString;
use std::path::PathBuf;
use std::time::Instant;

use anyhow::Context as _;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::home::Home;

/// The stdout cap for `clean --dry-run --json`: 16 MiB, about 20,000
/// targets.
pub const CLEAN_CAP: usize = 16 << 20;

const STATS_ARGS: &[&str] = &["stats", "--json"];
const GC_ARGS: &[&str] = &["gc", "--json"];
const CLEAN_DRY_RUN_ARGS: &[&str] = &["clean", "--dry-run", "--json"];

/// `disk` in `stats` and `gc` answers: Kache's own accounting.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Disk {
    /// Bytes of blobs in the store.
    pub store_bytes: u64,
    /// The store's configured limit.
    pub store_limit_bytes: u64,
    /// Store bytes not shared with any target (what the store alone costs).
    pub disk_private_bytes: u64,
    /// Store bytes cloned into targets (freed only when the targets go).
    pub cloned_into_targets_bytes: u64,
    /// Bytes held by snapshots.
    pub snapshot_retained_bytes: u64,
    /// How complete the clone accounting is (`full`, ...).
    pub cloned_coverage: String,
}

/// `volume` in a `stats` answer: the store's volume.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Volume {
    /// The volume's size.
    pub total_bytes: u64,
    /// Free bytes on it.
    pub free_bytes: u64,
    /// Kache's own recovery floor (ferric sets it to 0: it owns the floor).
    pub recovery_floor_bytes: u64,
    /// Free space is below that floor.
    pub below_floor: bool,
    /// Kache would remove targets to recover.
    pub recovers_targets: bool,
}

/// One store in a `stats` answer.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Store {
    /// The store directory.
    pub path: PathBuf,
    /// Logical bytes of its entries.
    pub bytes: u64,
    /// Its size limit.
    pub max_size: u64,
    /// Its entry count.
    pub entries: u64,
    /// Why it couldn't be read, if it couldn't.
    pub error: Option<String>,
}

/// A command Kache suggests next.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Next {
    /// Its argv.
    pub argv: Vec<String>,
    /// Why.
    pub why: String,
}

/// `kache stats --json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Stats {
    /// `stats`.
    pub command: String,
    /// Kache answered.
    pub success: bool,
    /// The store's disk accounting.
    pub disk: Disk,
    /// The store's volume.
    pub volume: Volume,
    /// Each store.
    pub stores: Vec<Store>,
    /// Entries in the store.
    pub entries: u64,
    /// Kache's daemon answered.
    pub daemon_connected: bool,
    /// The daemon's version, when it answered.
    pub daemon_version: Option<String>,
}

/// `kache gc --json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Gc {
    /// `gc`.
    pub command: String,
    /// Kache answered.
    pub success: bool,
    /// GC didn't run (another one held the store).
    pub skipped: bool,
    /// The store's disk accounting after the pass.
    pub disk: Disk,
    /// Entries left.
    pub entries: u64,
    /// Entries evicted.
    pub entries_dropped: u64,
    /// Store bytes removed.
    pub store_bytes_removed: u64,
    /// Disk bytes given back.
    pub disk_bytes_reclaimed: u64,
    /// Entries pinned by a live build.
    pub entries_pinned: u64,
    /// Entries GC can't reclaim (held by targets).
    pub entries_unreclaimable: u64,
    /// Entries whose eviction failed.
    pub entries_failed: u64,
    /// What Kache suggests next.
    pub next: Vec<Next>,
}

/// What Kache's next quiet pass would do to a target (`next_pass`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct NextPass {
    /// Why the whole target would go (`orphaned`, `idle`, `pressure`), if
    /// it would. Ferric's Kache config turns these cleaners off.
    pub remove: Option<String>,
    /// Unused build units that would go while the target stays.
    pub units: Units,
}

/// A count of build units and their bytes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Units {
    /// Units.
    pub units: u64,
    /// Their bytes.
    pub bytes: u64,
}

/// Kache's unused-unit cleanup plan for a target (`unit_cleanup`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UnitCleanup {
    /// `off`, or what it would do.
    pub status: String,
    /// Units it would remove.
    pub units: u64,
    /// Their bytes.
    pub bytes: u64,
    /// Units it keeps because they are protected.
    pub protected: u64,
    /// Units it can't classify.
    pub unknown: u64,
    /// The command that would run it.
    pub command: Vec<String>,
}

/// One target in a `clean` answer. Kache writes two shapes:
/// - `kept` rows (tracked targets the clean leaves): `path`, `workspace`,
///   `state`, `idle_seconds`, `discovered`, `next_pass`, `unit_cleanup`,
///   `profiles`, `apparent_bytes`, `reclaimable_bytes`, `cached_bytes`;
/// - `targets` rows (what the clean would remove): `path`,
///   `apparent_bytes`, `cached_bytes`, `estimated_reclaimable_bytes`,
///   `orphaned`.
///
/// One struct reads both; a field the shape lacks takes its default.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CleanTarget {
    /// The target directory, as Kache recorded it.
    pub path: PathBuf,
    /// The workspace it was built from.
    pub workspace: Option<PathBuf>,
    /// `live` or `worktree_deleted`.
    pub state: Option<String>,
    /// Seconds since a build last used it (unknown for Git discoveries).
    pub idle_seconds: Option<u64>,
    /// Git found it; Kache never saw a build use it.
    pub discovered: bool,
    /// What Kache's next quiet pass would do to it.
    pub next_pass: NextPass,
    /// Kache's unused-unit cleanup plan for it.
    pub unit_cleanup: UnitCleanup,
    /// Its profile directories.
    pub profiles: Vec<String>,
    /// Its files' bytes, shared blocks counted in full.
    pub apparent_bytes: u64,
    /// Bytes restored from the store.
    pub cached_bytes: u64,
    /// `kept` rows: bytes deleting it would give back (private extents).
    pub reclaimable_bytes: Option<u64>,
    /// `targets` rows: the same estimate under its other name.
    pub estimated_reclaimable_bytes: Option<u64>,
    /// `targets` rows: its workspace no longer exists.
    pub orphaned: bool,
}

impl CleanTarget {
    /// Bytes deleting it would give back, by Kache's estimate, from
    /// whichever field this row's shape has.
    #[must_use]
    pub fn reclaimable(&self) -> Option<u64> {
        self.reclaimable_bytes.or(self.estimated_reclaimable_bytes)
    }
}

/// A target a `clean` answer skips.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Skipped {
    /// The target.
    pub path: PathBuf,
    /// Why.
    pub reason: String,
    /// It no longer exists.
    pub missing: bool,
}

/// `kache clean --dry-run --json`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Clean {
    /// `clean`.
    pub command: String,
    /// Kache answered.
    pub success: bool,
    /// What the clean would remove.
    pub targets: Vec<CleanTarget>,
    /// Tracked targets it would leave.
    pub kept: Vec<CleanTarget>,
    /// Targets it skips.
    pub skipped: Vec<Skipped>,
    /// Removals that failed (never in a dry run).
    pub failed: Vec<serde_json::Value>,
    /// Paths removed (never in a dry run).
    pub removed_paths: Vec<PathBuf>,
    /// Something changed (never in a dry run).
    pub changed: bool,
    /// Bytes the clean would give back.
    pub estimated_reclaimed_bytes: u64,
    /// What Kache suggests next.
    pub next: Vec<Next>,
}

impl Clean {
    /// Every target row, `targets` (would be removed) first, then `kept`.
    pub fn rows(&self) -> impl Iterator<Item = &CleanTarget> {
        self.targets.iter().chain(&self.kept)
    }
}

/// An answer that says whether Kache succeeded.
trait Answer: DeserializeOwned {
    fn success(&self) -> bool;
}

impl Answer for Stats {
    fn success(&self) -> bool {
        self.success
    }
}

impl Answer for Gc {
    fn success(&self) -> bool {
        self.success
    }
}

impl Answer for Clean {
    fn success(&self) -> bool {
        self.success
    }
}

/// `kache stats --json`, answered by `deadline`.
///
/// # Errors
///
/// The Kache config isn't ferric's, Kache gave no complete answer in time,
/// failed, or its answer doesn't parse.
pub fn stats(home: &Home, cfg: &Config, deadline: Instant) -> anyhow::Result<Stats> {
    parse(STATS_ARGS, &run(home, cfg, STATS_ARGS, deadline, 1 << 20)?)
}

/// `kache gc --json`, answered by `deadline`. This runs a real GC: Kache
/// evicts what its budget allows.
///
/// # Errors
///
/// As [`stats`].
pub fn gc(home: &Home, cfg: &Config, deadline: Instant) -> anyhow::Result<Gc> {
    parse(GC_ARGS, &run(home, cfg, GC_ARGS, deadline, 1 << 20)?)
}

/// `kache clean --dry-run --json`, answered by `deadline`, as Kache's raw
/// document, checked to parse as [`Clean`] with `success: true`. A preview
/// only: it removes nothing.
///
/// # Errors
///
/// As [`stats`].
pub fn clean_dry_run_json(
    home: &Home,
    cfg: &Config,
    deadline: Instant,
) -> anyhow::Result<serde_json::Value> {
    let stdout = run(home, cfg, CLEAN_DRY_RUN_ARGS, deadline, CLEAN_CAP)?;
    let raw: serde_json::Value = serde_json::from_slice(&stdout).with_context(|| {
        format!(
            "`kache {}` answered with bad JSON",
            show(CLEAN_DRY_RUN_ARGS)
        )
    })?;
    from_value::<Clean>(CLEAN_DRY_RUN_ARGS, raw.clone())?;
    Ok(raw)
}

/// `kache clean --dry-run --json`, answered by `deadline`, typed.
///
/// # Errors
///
/// As [`stats`].
pub fn clean_dry_run(home: &Home, cfg: &Config, deadline: Instant) -> anyhow::Result<Clean> {
    parse(
        CLEAN_DRY_RUN_ARGS,
        &run(home, cfg, CLEAN_DRY_RUN_ARGS, deadline, CLEAN_CAP)?,
    )
}

/// Parses a `clean` document (a cached one, for example).
///
/// # Errors
///
/// It doesn't parse, or says `success: false`.
pub fn parse_clean(value: serde_json::Value) -> anyhow::Result<Clean> {
    from_value(CLEAN_DRY_RUN_ARGS, value)
}

/// Runs `kache <args>` (one of this module's constants) and returns its
/// stdout, if it exited 0 with complete output by `deadline`.
fn run(
    home: &Home,
    cfg: &Config,
    args: &'static [&'static str],
    deadline: Instant,
    cap: usize,
) -> anyhow::Result<Vec<u8>> {
    crate::kacheenv::check_config(home)?;
    let argv: Vec<OsString> = args.iter().map(OsString::from).collect();
    let command = crate::kacheenv::kache_command(home, cfg, None, &argv);
    let output = crate::seed::run_until_capped(command, deadline, cap).with_context(|| {
        format!(
            "`kache {}` gave no complete answer in time (it couldn't start, timed out, or wrote more than {} MiB)",
            show(args),
            cap >> 20
        )
    })?;
    anyhow::ensure!(
        output.status.success(),
        "`kache {}` failed ({})",
        show(args),
        output.status
    );
    Ok(output.stdout)
}

fn parse<T: Answer>(args: &[&str], stdout: &[u8]) -> anyhow::Result<T> {
    let answer: T = serde_json::from_slice(stdout)
        .with_context(|| format!("`kache {}` answered with bad JSON", show(args)))?;
    anyhow::ensure!(answer.success(), "`kache {}` reported failure", show(args));
    Ok(answer)
}

fn from_value<T: Answer>(args: &[&str], value: serde_json::Value) -> anyhow::Result<T> {
    let answer: T = serde_json::from_value(value)
        .with_context(|| format!("`kache {}` answered with bad JSON", show(args)))?;
    anyhow::ensure!(answer.success(), "`kache {}` reported failure", show(args));
    Ok(answer)
}

fn show(args: &[&str]) -> String {
    args.join(" ")
}
