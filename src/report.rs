//! `ferric report [--json] [--refresh]`: disk figures for Kache's store,
//! its volume and every target (phase 05, "Reports").
//!
//! - Store and volume figures come from `kache stats --json`, asked each
//!   time (a few seconds at most).
//! - Per-target `reclaimable_bytes` come from `kache clean --dry-run
//!   --json`, which walks every tracked target and took 3 to 4 minutes in
//!   the qualification. So the report reads it from a cache,
//!   `$FERRIC_HOME/reports/kache-clean.json` (`{generated_ms, started_ms,
//!   data}`, `data` being Kache's document as it answered), and shows the
//!   cache's age.
//! - Planned trim bytes, managed status and hint state come from ferric's
//!   prune planner, as [`TargetRow`]s the caller passes in. Rows are joined
//!   to Kache's by canonical target path. A target Kache tracks that has no
//!   row is listed as not registered with ferric.
//!
//! ## The background refresh
//!
//! `--refresh` starts the dry run in the background and returns at once
//! (the report itself is still printed from the cache there is). ferric
//! re-executes itself, `ferric --home <home> report-refresh`
//! ([`REFRESH_SUBCOMMAND`], a hidden subcommand that calls
//! [`refresh_worker`]), with:
//! - its own session (`setsid`), so a terminal's Ctrl-C or hangup, or a
//!   supervisor's kill of the report's process group, doesn't end it;
//! - nice 10 (`nice(10)` before exec, so Kache inherits it), so builds win
//!   the CPU;
//! - stdin, stdout and stderr on `/dev/null`, so it holds no terminal or
//!   pipe of the caller;
//! - its working directory at `/`, so it pins no worktree or target (prune's
//!   process scan treats a process whose cwd is in a target as a user).
//!
//! A separate process was chosen over a thread or a fork without exec: the
//! report returns at once and nothing else runs in the refresher, so it
//! can't inherit locks, slots or threads from the caller. Re-executing the
//! same binary (instead of a shell running `nice ... kache`) keeps Kache's
//! environment, the config check and the deadline in one place
//! ([`crate::kachecli`]).
//!
//! The refresher holds `reports/kache-clean.lock` exclusively for its whole
//! run, so at most one runs. `--refresh` doesn't start another while one
//! holds it, and the report shows it as running. The dry run gets 30
//! minutes; on a timeout `run_until` kills it and what it started. The
//! cache is written atomically (temp file, fsync, rename), so a report never
//! reads half of it. A failure is written to `reports/kache-clean.error.json`
//! (shown while it is newer than the cache) and to the event log as
//! `report.refresh`.

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::io::Write as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};

use crate::config::Config;
use crate::fsat;
use crate::home::Home;
use crate::kachecli::{self, Clean, CleanTarget, Disk, Store, Volume};

/// The hidden subcommand that runs [`refresh_worker`]: `ferric --home <home>
/// report-refresh`.
pub const REFRESH_SUBCOMMAND: &str = "report-refresh";

/// How long the background dry run may take.
const REFRESH_DEADLINE: Duration = Duration::from_secs(30 * 60);
/// How long `kache stats --json` may take.
const STATS_DEADLINE: Duration = Duration::from_secs(30);
/// How long a refresher waits for its lock: a report checking whether one
/// runs holds it shared for an instant.
const LOCK_WAIT: Duration = Duration::from_secs(2);

/// One target as ferric's prune planner sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetRow {
    /// The target directory.
    pub target: PathBuf,
    /// Its worktree.
    pub worktree: PathBuf,
    /// `Ok`: managed. `Err`: why not (shown as `unmanaged (<reason>)`).
    pub managed: Result<(), String>,
    /// Its worktree's hint state, if hints know it.
    pub hint: Option<String>,
    /// Bytes ferric's plan would free (allocated bytes, an upper bound
    /// under APFS clones).
    pub planned_bytes: u64,
    /// Its registry state.
    pub state: String,
}

/// `reports/`.
#[must_use]
pub fn reports_dir(home: &Home) -> PathBuf {
    home.root().join("reports")
}

/// `reports/kache-clean.json`: the cached dry run.
#[must_use]
pub fn cache_path(home: &Home) -> PathBuf {
    reports_dir(home).join("kache-clean.json")
}

fn lock_path(home: &Home) -> PathBuf {
    reports_dir(home).join("kache-clean.lock")
}

fn error_path(home: &Home) -> PathBuf {
    reports_dir(home).join("kache-clean.error.json")
}

/// The cache file.
#[derive(Debug, Serialize, Deserialize)]
struct CacheFile {
    /// When the dry run finished.
    generated_ms: u64,
    /// When it started.
    #[serde(default)]
    started_ms: u64,
    /// Kache's document.
    data: serde_json::Value,
}

/// The last failed refresh.
#[derive(Debug, Serialize, Deserialize)]
struct RefreshError {
    failed_ms: u64,
    error: String,
}

/// `cache` in the report.
#[derive(Debug, Serialize)]
struct CacheInfo {
    /// When the cached dry run finished (`None`: no usable cache).
    generated_ms: Option<u64>,
    /// Its age in seconds.
    age_s: Option<u64>,
    /// A refresh is running (or was just started).
    refreshing: bool,
    /// This report started it.
    refresh_started: bool,
    /// Why the cache is unusable, or why the last refresh failed.
    error: Option<String>,
}

/// `store` in the report.
#[derive(Debug, Serialize)]
struct StoreFigures {
    #[serde(flatten)]
    disk: Disk,
    entries: u64,
    stores: Vec<Store>,
}

/// Kache's figures for one target.
#[derive(Debug, Serialize)]
struct KacheFigures {
    /// `live` or `worktree_deleted`.
    state: Option<String>,
    idle_seconds: Option<u64>,
    apparent_bytes: u64,
    cached_bytes: u64,
    /// Kache's default clean would remove it (stale or orphaned).
    would_remove: bool,
    /// Git found it; Kache never saw a build use it.
    discovered: bool,
}

/// Foreground APFS private-bytes estimate for one managed target.
///
/// Kept separate from ferric's `planned_bytes` and Kache's `reclaimable_bytes`.
/// This estimate cannot say how much space deletion will free, including when
/// clones share data within the target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum ApfsPrivate {
    /// Sum of APFS `ATTR_CMNEXT_PRIVATESIZE` across accounted regular files.
    Known {
        /// Summed private bytes.
        bytes: u64,
    },
    /// The attribute is unavailable or the scan is incomplete.
    Unknown {
        /// Why no estimate is reported.
        reason: String,
    },
}

/// Bounds for the foreground APFS private-bytes scan of one target.
#[derive(Debug, Clone, Copy)]
pub struct ScanLimits {
    /// Maximum directory entries to visit.
    pub max_entries: u64,
    /// Maximum directory depth (including the target root).
    pub max_depth: usize,
    /// Maximum wall-clock time for the scan.
    pub max_duration: Duration,
    /// Maximum distinct hard-linked inodes tracked during the scan.
    pub max_hard_links: usize,
}

impl Default for ScanLimits {
    fn default() -> Self {
        Self {
            max_entries: 250_000,
            max_depth: 64,
            max_duration: Duration::from_secs(10),
            max_hard_links: 100_000,
        }
    }
}

/// One target in the report.
#[derive(Debug, Serialize)]
struct ReportTarget {
    target: PathBuf,
    worktree: Option<PathBuf>,
    /// Ferric has a row for it.
    registered: bool,
    managed: bool,
    unmanaged_reason: Option<String>,
    hint: Option<String>,
    state: Option<String>,
    planned_bytes: Option<u64>,
    /// Kache's estimate, from the cached dry run.
    reclaimable_bytes: Option<u64>,
    /// Explicit single-target APFS private-bytes estimate, kept separate from
    /// `planned_bytes` and `reclaimable_bytes`.
    #[serde(skip_serializing_if = "Option::is_none")]
    apfs_private: Option<ApfsPrivate>,
    kache: Option<KacheFigures>,
}

/// The whole report (`--json`).
#[derive(Debug, Serialize)]
struct Report {
    store: Option<StoreFigures>,
    volume: Option<Volume>,
    /// Why `store` and `volume` are missing.
    stats_error: Option<String>,
    cache: CacheInfo,
    targets: Vec<ReportTarget>,
}

/// `ferric report [--json] [--refresh] [--target T]` over `rows` (ferric's
/// prune plan). Exit 1 when `kache stats` gave no answer (the rest is still
/// printed).
///
/// # Errors
///
/// `--refresh` couldn't start the refresher, or output failed.
pub fn run(
    home: &Home,
    cfg: &Config,
    rows: &[TargetRow],
    json: bool,
    refresh: bool,
    target: Option<&Path>,
) -> anyhow::Result<ExitCode> {
    // Its probe must stay waitable, even when ferric starts with SIGCHLD
    // ignored.
    let _ = crate::launch::make_children_waitable();
    let mut refresh_started = false;
    let mut refresh_pid = None;
    if refresh {
        let exe = std::env::current_exe().context("find ferric's executable")?;
        refresh_pid = start_refresh(home, &exe)?;
        refresh_started = refresh_pid.is_some();
    }
    let stats = kachecli::stats(home, cfg, Instant::now() + STATS_DEADLINE);
    let now_ms = crate::events::now_ms();
    let (clean, mut cache) = load_cache(home, now_ms);
    cache.refresh_started = refresh_started;
    cache.refreshing = refresh_started || refresh_running(home);
    let mut targets = join(rows, clean.as_ref(), target);
    if target.is_some() {
        for row in &mut targets {
            row.apfs_private = Some(if row.managed {
                match row.worktree.as_deref() {
                    Some(worktree) => {
                        scan_apfs_private(worktree, &row.target, ScanLimits::default())
                    }
                    None => unknown("target worktree is unknown"),
                }
            } else if !row.registered {
                unknown("target is not registered with ferric")
            } else {
                let why = row.unmanaged_reason.as_deref().unwrap_or("unmanaged");
                unknown(format!("target is not managed ({why})"))
            });
        }
    }
    let (store, volume, stats_error) = match stats {
        Ok(stats) => (
            Some(StoreFigures {
                disk: stats.disk,
                entries: stats.entries,
                stores: stats.stores,
            }),
            Some(stats.volume),
            None,
        ),
        Err(error) => (None, None, Some(format!("{error:#}"))),
    };
    let report = Report {
        store,
        volume,
        stats_error,
        cache,
        targets,
    };
    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render(&report, refresh, refresh_pid));
    }
    Ok(if report.stats_error.is_some() {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    })
}

/// Starts the refresher (`exe --home <home> report-refresh`) detached, at
/// nice 10, unless one already runs. `Some(pid)`: started. `None`: one was
/// already running.
///
/// # Errors
///
/// `reports/` can't be created, or the refresher can't be started.
pub fn start_refresh(home: &Home, exe: &Path) -> anyhow::Result<Option<u32>> {
    let dir = reports_dir(home);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    if refresh_running(home) {
        return Ok(None);
    }
    let mut command = Command::new(exe);
    command
        .arg0("ferric")
        .arg("--home")
        .arg(home.root())
        .arg(REFRESH_SUBCOMMAND)
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: only async-signal-safe system calls (setsid, nice) between
    // fork and exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // Best effort: a refresh at normal priority is still correct.
            let _ = libc::nice(10);
            Ok(())
        });
    }
    let child = command
        .spawn()
        .with_context(|| format!("start {} {REFRESH_SUBCOMMAND}", exe.display()))?;
    // Not waited on: it outlives this process and is reparented when the
    // report exits.
    Ok(Some(child.id()))
}

/// The hidden `ferric report-refresh`: runs `kache clean --dry-run --json`
/// and writes the cache atomically. Exits at once (0) when another
/// refresher holds the lock. Exit 1 when the dry run or the write failed
/// (recorded in `reports/kache-clean.error.json` and the event log).
///
/// # Errors
///
/// `reports/` or its lock file can't be opened.
pub fn refresh_worker(home: &Home, cfg: &Config) -> anyhow::Result<ExitCode> {
    let _ = crate::launch::make_children_waitable();
    let _ = std::env::set_current_dir("/");
    let dir = reports_dir(home);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let lock = open_lock(home)?;
    if !lock_within(&lock, LOCK_WAIT)
        .with_context(|| format!("lock {}", lock_path(home).display()))?
    {
        return Ok(ExitCode::SUCCESS);
    }
    let started_ms = crate::events::now_ms();
    let result = kachecli::clean_dry_run_json(home, cfg, Instant::now() + REFRESH_DEADLINE)
        .and_then(|data| {
            write_atomic(
                &cache_path(home),
                &serde_json::to_vec(&CacheFile {
                    generated_ms: crate::events::now_ms(),
                    started_ms,
                    data,
                })?,
            )
        });
    let elapsed_ms = crate::events::now_ms().saturating_sub(started_ms);
    let code = match result {
        Ok(()) => {
            let _ = std::fs::remove_file(error_path(home));
            crate::events::emit(
                home,
                "report.refresh",
                serde_json::json!({ "result": "ok", "elapsed_ms": elapsed_ms }),
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            let error = format!("{error:#}");
            let record = RefreshError {
                failed_ms: crate::events::now_ms(),
                error: error.clone(),
            };
            if let Ok(bytes) = serde_json::to_vec(&record) {
                let _ = write_atomic(&error_path(home), &bytes);
            }
            crate::events::emit(
                home,
                "report.refresh",
                serde_json::json!({ "result": "failed", "elapsed_ms": elapsed_ms, "error": error }),
            );
            ExitCode::from(1)
        }
    };
    drop(lock);
    Ok(code)
}

fn open_lock(home: &Home) -> anyhow::Result<File> {
    let path = lock_path(home);
    File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .with_context(|| format!("open {}", path.display()))
}

/// Takes `lock` exclusively, retrying for up to `wait`. `false`: another
/// process held it all that time.
fn lock_within(lock: &File, wait: Duration) -> std::io::Result<bool> {
    let until = Instant::now() + wait;
    loop {
        match lock.try_lock() {
            Ok(()) => return Ok(true),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(std::fs::TryLockError::WouldBlock) => return Ok(false),
            Err(std::fs::TryLockError::Error(error)) => return Err(error),
        }
    }
}

/// Whether a refresher holds the lock now.
fn refresh_running(home: &Home) -> bool {
    let Ok(lock) = File::open(lock_path(home)) else {
        return false;
    };
    matches!(
        lock.try_lock_shared(),
        Err(std::fs::TryLockError::WouldBlock)
    )
}

/// Writes `bytes` to `path` atomically: a temp file beside it, synced,
/// then renamed over it.
fn write_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let dir = path.parent().context("a path with no parent")?;
    let name = path
        .file_name()
        .context("a path with no name")?
        .to_string_lossy();
    let temp = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    let written = File::create(&temp)
        .and_then(|mut file| file.write_all(bytes).and_then(|()| file.sync_all()))
        .and_then(|()| std::fs::rename(&temp, path));
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(error).with_context(|| format!("write {}", path.display()));
    }
    Ok(())
}

/// The cached dry run, if usable, and what the report says about it.
fn load_cache(home: &Home, now_ms: u64) -> (Option<Clean>, CacheInfo) {
    let mut info = CacheInfo {
        generated_ms: None,
        age_s: None,
        refreshing: false,
        refresh_started: false,
        error: None,
    };
    let clean = match std::fs::read(cache_path(home)) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            info.error = Some(format!("cache unreadable: {error}"));
            None
        }
        Ok(bytes) => match serde_json::from_slice::<CacheFile>(&bytes)
            .map_err(anyhow::Error::from)
            .and_then(|file| Ok((file.generated_ms, kachecli::parse_clean(file.data)?)))
        {
            Ok((generated_ms, clean)) => {
                info.generated_ms = Some(generated_ms);
                info.age_s = Some(now_ms.saturating_sub(generated_ms) / 1000);
                Some(clean)
            }
            Err(error) => {
                info.error = Some(format!("cache unreadable: {error:#}"));
                None
            }
        },
    };
    if let Some(failed) = std::fs::read(error_path(home))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<RefreshError>(&bytes).ok())
        .filter(|failed| info.generated_ms.is_none_or(|at| failed.failed_ms > at))
    {
        let age = now_ms.saturating_sub(failed.failed_ms) / 1000;
        let note = format!(
            "last refresh failed {} ago: {}",
            age_text(age),
            failed.error
        );
        info.error = Some(match info.error.take() {
            Some(first) => format!("{first}; {note}"),
            None => note,
        });
    }
    (clean, info)
}

fn canonical(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Ferric's rows joined to Kache's by canonical target path, then Kache's
/// targets with no row, sorted by target path. When `only` is `Some`, only
/// that target is included without canonicalizing unrelated Kache targets.
fn join(rows: &[TargetRow], clean: Option<&Clean>, only: Option<&Path>) -> Vec<ReportTarget> {
    let only_canon = only.map(canonical);
    let mut kache: BTreeMap<PathBuf, (&CleanTarget, bool)> = BTreeMap::new();
    if let Some(clean) = clean {
        for row in &clean.targets {
            if let (Some(raw), Some(canon)) = (only, only_canon.as_ref()) {
                if row.path == raw || &row.path == canon {
                    kache.insert(canon.clone(), (row, true));
                }
            } else {
                kache.insert(canonical(&row.path), (row, true));
            }
        }
        for row in &clean.kept {
            if let (Some(raw), Some(canon)) = (only, only_canon.as_ref()) {
                if row.path == raw || &row.path == canon {
                    kache.entry(canon.clone()).or_insert((row, false));
                }
            } else {
                kache.entry(canonical(&row.path)).or_insert((row, false));
            }
        }
    }
    let figures = |(row, would_remove): (&CleanTarget, bool)| KacheFigures {
        state: row.state.clone(),
        idle_seconds: row.idle_seconds,
        apparent_bytes: row.apparent_bytes,
        cached_bytes: row.cached_bytes,
        would_remove,
        discovered: row.discovered,
    };
    let mut out: Vec<ReportTarget> = rows
        .iter()
        .filter(|row| match (only, only_canon.as_ref()) {
            (Some(raw), Some(canon)) => {
                row.target == raw || &row.target == canon || &canonical(&row.target) == canon
            }
            _ => true,
        })
        .map(|row| {
            let found = kache.remove(&canonical(&row.target));
            ReportTarget {
                target: row.target.clone(),
                worktree: Some(row.worktree.clone()),
                registered: true,
                managed: row.managed.is_ok(),
                unmanaged_reason: row.managed.clone().err(),
                hint: row.hint.clone(),
                state: Some(row.state.clone()),
                planned_bytes: Some(row.planned_bytes),
                reclaimable_bytes: found.and_then(|(k, _)| k.reclaimable()),
                apfs_private: None,
                kache: found.map(figures),
            }
        })
        .collect();
    out.extend(kache.into_values().map(|found| ReportTarget {
        target: found.0.path.clone(),
        worktree: found.0.workspace.clone(),
        registered: false,
        managed: false,
        unmanaged_reason: Some("not registered with ferric".to_owned()),
        hint: None,
        state: None,
        planned_bytes: None,
        reclaimable_bytes: found.0.reclaimable(),
        apfs_private: None,
        kache: Some(figures(found)),
    }));
    if out.is_empty()
        && let Some(target) = only_canon
    {
        out.push(ReportTarget {
            target,
            worktree: None,
            registered: false,
            managed: false,
            unmanaged_reason: Some("not registered with ferric".to_owned()),
            hint: None,
            state: None,
            planned_bytes: None,
            reclaimable_bytes: None,
            apfs_private: None,
            kache: None,
        });
    }
    out.sort_by(|a, b| a.target.cmp(&b.target));
    out
}

fn unknown(reason: impl Into<String>) -> ApfsPrivate {
    ApfsPrivate::Unknown {
        reason: reason.into(),
    }
}

/// Bounded foreground APFS private-bytes scan of one managed target (`worktree/target`).
///
/// Opens the target through directory descriptors without following links,
/// checks each file around its attribute read and each directory when the walk
/// leaves it, stays on the target device, and checks the returned
/// `ATTR_CMNEXT_PRIVATESIZE` bit before accepting zero. The scan samples the
/// target over time, so it cannot detect a change after an entry's final check.
#[must_use]
pub fn scan_apfs_private(worktree: &Path, target: &Path, limits: ScanLimits) -> ApfsPrivate {
    if !cfg!(target_os = "macos") {
        return unknown("APFS private size is only supported on macOS");
    }
    if target != worktree.join("target") {
        return unknown("target is not a standard worktree target");
    }
    match fsat::mount_at_or_below(target) {
        Ok(None) => {}
        Ok(Some(mount)) => {
            return unknown(format!("target contains mount point {}", mount.display()));
        }
        Err(error) => return unknown(format!("mount list unavailable: {error}")),
    }
    let root = match fsat::Dir::open(worktree).and_then(|dir| dir.child_owned(OsStr::new("target")))
    {
        Ok(dir) => dir,
        Err(error) => return unknown(format!("target cannot be opened: {error}")),
    };
    let root_stat = match root.self_stat() {
        Ok(stat) => stat,
        Err(error) => return unknown(format!("target metadata unavailable: {error}")),
    };
    match root.is_apfs() {
        Ok(true) => {}
        Ok(false) => return unknown("target is not on APFS"),
        Err(error) => return unknown(format!("file system type unavailable: {error}")),
    }
    match root.read_text(OsStr::new(crate::target::MARKER)) {
        Ok(Some(text)) => match serde_json::from_str::<crate::target::Marker>(&text) {
            Ok(marker) if marker.target == target => {}
            Ok(_) => return unknown("target marker does not match"),
            Err(error) => return unknown(format!("target marker is unreadable: {error}")),
        },
        Ok(None) => return unknown("target marker is missing"),
        Err(error) => return unknown(format!("target marker cannot be read: {error}")),
    }
    let result = scan_dir_apfs_private(&root, root_stat.ids.0, limits);
    if matches!(result, ApfsPrivate::Unknown { .. }) {
        return result;
    }
    let after_stat = fsat::Dir::open(worktree)
        .and_then(|dir| dir.child_owned(OsStr::new("target")))
        .and_then(|dir| dir.self_stat());
    if after_stat.ok() != Some(root_stat) {
        return unknown("target changed during scan");
    }
    match fsat::mount_at_or_below(target) {
        Ok(None) => result,
        Ok(Some(mount)) => unknown(format!("target contains mount point {}", mount.display())),
        Err(error) => unknown(format!("mount list unavailable: {error}")),
    }
}

/// Bounded descriptor walk of an open APFS directory for `ATTR_CMNEXT_PRIVATESIZE`.
///
/// Checks each file around its attribute read and each directory when the walk
/// leaves it, returning `Unknown` if any observation changes. Hard-linked inodes
/// are counted once, and only when the scan accounts for every link
/// (`seen == st_nlink`). Because the scan samples the target over time, it
/// cannot detect a change after an entry's final check.
#[must_use]
pub fn scan_dir_apfs_private(root: &fsat::Dir, root_dev: u64, limits: ScanLimits) -> ApfsPrivate {
    scan_dir_apfs_private_with_hook(root, root_dev, limits, &mut |_| {})
}

fn scan_dir_apfs_private_with_hook(
    root: &fsat::Dir,
    root_dev: u64,
    limits: ScanLimits,
    hook: &mut dyn FnMut(&str),
) -> ApfsPrivate {
    struct Frame {
        dir: Option<fsat::Dir>,
        name: Option<OsString>,
        before: fsat::Stat,
        entries: std::vec::IntoIter<(OsString, u64)>,
    }
    struct HardLink {
        nlink: u64,
        seen: u64,
        private_size: u64,
    }
    fn list_dir(
        dir: &fsat::Dir,
        entries: &mut u64,
        limits: ScanLimits,
        started: Instant,
    ) -> Result<Vec<(OsString, u64)>, String> {
        if started.elapsed() > limits.max_duration {
            return Err("scan time limit exceeded".to_owned());
        }
        let remaining = limits.max_entries.saturating_sub(*entries);
        let mut listed = Vec::new();
        let (_, over) = dir
            .visit_limited(remaining, &mut |name, ino| {
                listed.push((name.to_owned(), ino));
                Ok(())
            })
            .map_err(|error| format!("directory listing failed: {error}"))?;
        *entries = entries.saturating_add(listed.len() as u64);
        if over || *entries > limits.max_entries {
            return Err("scan entry limit exceeded".to_owned());
        }
        Ok(listed)
    }

    if !cfg!(target_os = "macos") {
        return unknown("APFS private size is only supported on macOS");
    }
    match root.is_apfs() {
        Ok(true) => {}
        Ok(false) => return unknown("target is not on APFS"),
        Err(error) => return unknown(format!("file system type unavailable: {error}")),
    }

    let started = Instant::now();
    let mut entries = 0u64;
    let mut total_bytes = 0u64;
    let mut hard_links: HashMap<u64, HardLink> = HashMap::new();
    let root_before = match root.self_stat() {
        Ok(stat) => stat,
        Err(error) => return unknown(format!("target metadata unavailable: {error}")),
    };
    if root_before.ids.0 != root_dev {
        return unknown("target crosses a mount point");
    }
    let first = match list_dir(root, &mut entries, limits, started) {
        Ok(listed) => listed,
        Err(reason) => return unknown(reason),
    };
    let mut stack = vec![Frame {
        dir: None,
        name: None,
        before: root_before,
        entries: first.into_iter(),
    }];

    while !stack.is_empty() {
        if started.elapsed() > limits.max_duration {
            return unknown("scan time limit exceeded");
        }
        let depth = stack.len();
        let frame = stack.last_mut().expect("stack is non-empty");
        let Some((name, listed_ino)) = frame.entries.next() else {
            let done = stack.pop().expect("stack is non-empty");
            hook("dir_leave");
            let done_dir = done.dir.as_ref().unwrap_or(root);
            if done_dir.self_stat().ok() != Some(done.before) {
                return unknown("directory changed during scan");
            }
            if let Some(child_name) = done.name {
                let parent = stack
                    .last()
                    .and_then(|parent| parent.dir.as_ref())
                    .unwrap_or(root);
                if parent.stat(&child_name).ok() != Some(Some(done.before)) {
                    return unknown("directory changed during scan");
                }
            }
            continue;
        };
        let dir = frame.dir.as_ref().unwrap_or(root);
        let st = match dir.stat(&name) {
            Ok(Some(st)) => st,
            Ok(None) => return unknown("entry vanished during scan"),
            Err(error) => return unknown(format!("entry metadata unavailable: {error}")),
        };
        if listed_ino != 0 && listed_ino != st.ids.1 {
            return unknown("entry replaced during scan");
        }
        if st.ids.0 != root_dev {
            return unknown("target crosses a mount point");
        }
        if st.is_link {
            continue;
        }
        if st.is_dir {
            if depth >= limits.max_depth {
                return unknown("scan depth limit exceeded");
            }
            let child = match dir.child(&name) {
                Ok(child) => child,
                Err(error) => return unknown(format!("directory cannot be opened: {error}")),
            };
            let child_before = match child.self_stat() {
                Ok(stat) if stat == st => stat,
                Ok(_) => return unknown("directory changed during scan"),
                Err(error) => return unknown(format!("directory metadata unavailable: {error}")),
            };
            let listed = match list_dir(&child, &mut entries, limits, started) {
                Ok(listed) => listed,
                Err(reason) => return unknown(reason),
            };
            stack.push(Frame {
                dir: Some(child),
                name: Some(name),
                before: child_before,
                entries: listed.into_iter(),
            });
        } else if st.is_file {
            let file = match dir.open_file(&name, libc::O_RDONLY) {
                Ok(file) => file,
                Err(error) => return unknown(format!("file cannot be opened: {error}")),
            };
            let before_stat = match fsat::file_stat(&file) {
                Ok(stat) if stat == st => stat,
                Ok(_) => return unknown("file changed during scan"),
                Err(error) => return unknown(format!("file metadata unavailable: {error}")),
            };
            let before_meta = match file.metadata() {
                Ok(meta) => meta,
                Err(error) => return unknown(format!("file metadata unavailable: {error}")),
            };
            if before_stat.ids.0 != root_dev {
                return unknown("target crosses a mount point");
            }
            let nlink = before_meta.nlink();
            if nlink == 0 {
                return unknown("file unlinked during scan");
            }
            let before_ctime = (before_meta.ctime(), before_meta.ctime_nsec());
            let private_size = match fsat::apfs_private_size(&file) {
                Ok(Some(size)) => size,
                Ok(None) => return unknown("ATTR_CMNEXT_PRIVATESIZE unavailable"),
                Err(error) => {
                    return unknown(format!("ATTR_CMNEXT_PRIVATESIZE read failed: {error}"));
                }
            };
            hook("file_after_attr");
            let after_stat = match fsat::file_stat(&file) {
                Ok(stat) => stat,
                Err(error) => return unknown(format!("file metadata unavailable: {error}")),
            };
            let after_meta = match file.metadata() {
                Ok(meta) => meta,
                Err(error) => return unknown(format!("file metadata unavailable: {error}")),
            };
            if after_stat != before_stat
                || after_meta.nlink() != nlink
                || (after_meta.ctime(), after_meta.ctime_nsec()) != before_ctime
                || dir.stat(&name).ok() != Some(Some(before_stat))
            {
                return unknown("file changed during scan");
            }
            if nlink == 1 {
                total_bytes = total_bytes.saturating_add(private_size);
            } else {
                let tracked = hard_links.len();
                match hard_links.entry(before_stat.ids.1) {
                    std::collections::hash_map::Entry::Vacant(slot) => {
                        if tracked >= limits.max_hard_links {
                            return unknown("hard-link tracking limit exceeded");
                        }
                        slot.insert(HardLink {
                            nlink,
                            seen: 1,
                            private_size,
                        });
                    }
                    std::collections::hash_map::Entry::Occupied(mut slot) => {
                        let item = slot.get_mut();
                        if item.nlink != nlink
                            || item.private_size != private_size
                            || item.seen >= item.nlink
                        {
                            return unknown("hard-linked file changed during scan");
                        }
                        item.seen += 1;
                    }
                }
            }
        } else {
            return unknown("target contains a non-regular file");
        }
    }

    for item in hard_links.values() {
        if item.seen == item.nlink {
            total_bytes = total_bytes.saturating_add(item.private_size);
        }
    }
    ApfsPrivate::Known { bytes: total_bytes }
}

/// The text report.
fn render(report: &Report, refresh: bool, refresh_pid: Option<u32>) -> String {
    let mut out = String::new();
    match (&report.store, &report.volume) {
        (Some(store), Some(volume)) => {
            out.push_str(&format!(
                "store   {} in {} entries (limit {}): {} private, {} cloned into targets\n",
                bytes(store.disk.store_bytes),
                store.entries,
                bytes(store.disk.store_limit_bytes),
                bytes(store.disk.disk_private_bytes),
                bytes(store.disk.cloned_into_targets_bytes),
            ));
            out.push_str(&format!(
                "volume  {} free of {}\n",
                bytes(volume.free_bytes),
                bytes(volume.total_bytes)
            ));
        }
        _ => out.push_str(&format!(
            "store   unavailable: {}\n",
            report.stats_error.as_deref().unwrap_or("no answer")
        )),
    }
    let cache = &report.cache;
    let mut line = match cache.age_s {
        Some(age) => format!("cache   kache clean --dry-run from {} ago", age_text(age)),
        None => "cache   no kache clean --dry-run cached: RECLAIMABLE is unknown".to_owned(),
    };
    if refresh {
        match refresh_pid {
            Some(pid) => line.push_str(&format!("; refresh started in the background (pid {pid})")),
            None => line.push_str("; a refresh is already running"),
        }
    } else if cache.refreshing {
        line.push_str("; a refresh is running");
    } else if cache.age_s.is_none() {
        line.push_str(" (run `ferric report --refresh`)");
    }
    out.push_str(&line);
    out.push('\n');
    if let Some(error) = &cache.error {
        out.push_str(&format!("        {error}\n"));
    }
    if report.targets.is_empty() {
        out.push_str("no targets\n");
        return out;
    }
    let cells: Vec<[String; 7]> = report
        .targets
        .iter()
        .map(|t| {
            [
                t.planned_bytes.map_or_else(|| "-".to_owned(), bytes),
                t.reclaimable_bytes.map_or_else(|| "-".to_owned(), bytes),
                t.kache
                    .as_ref()
                    .and_then(|k| k.idle_seconds)
                    .map_or_else(|| "-".to_owned(), age_text),
                t.hint.clone().unwrap_or_else(|| "-".to_owned()),
                t.state.clone().unwrap_or_else(|| "-".to_owned()),
                t.target.display().to_string(),
                match (&t.unmanaged_reason, t.registered) {
                    (None, _) => "managed".to_owned(),
                    (Some(reason), true) => format!("unmanaged ({reason})"),
                    (Some(reason), false) => reason.clone(),
                },
            ]
        })
        .collect();
    let header = [
        "PLANNED",
        "RECLAIMABLE",
        "IDLE",
        "HINT",
        "STATE",
        "TARGET",
        "MANAGED",
    ];
    let mut width = header.map(str::len);
    for row in &cells {
        for (w, cell) in width.iter_mut().zip(row) {
            *w = (*w).max(cell.chars().count());
        }
    }
    let line = |row: [&str; 7]| {
        format!(
            "{:>w0$}  {:>w1$}  {:>w2$}  {:<w3$}  {:<w4$}  {:<w5$}  {}\n",
            row[0],
            row[1],
            row[2],
            row[3],
            row[4],
            row[5],
            row[6],
            w0 = width[0],
            w1 = width[1],
            w2 = width[2],
            w3 = width[3],
            w4 = width[4],
            w5 = width[5],
        )
    };
    out.push('\n');
    out.push_str(&line(header));
    for row in &cells {
        out.push_str(&line(row.each_ref().map(String::as_str)));
    }
    let planned: u64 = report.targets.iter().filter_map(|t| t.planned_bytes).sum();
    let known: Vec<u64> = report
        .targets
        .iter()
        .filter_map(|t| t.reclaimable_bytes)
        .collect();
    let reclaimable = if known.is_empty() {
        "unknown".to_owned()
    } else {
        bytes(known.iter().sum())
    };
    out.push_str(&format!(
        "\ntargets: {}; planned {} (ferric's prune plan: allocated bytes, an upper bound under APFS clones); reclaimable {reclaimable} (Kache's estimate of private extents)\n",
        report.targets.len(),
        bytes(planned),
    ));
    for target in &report.targets {
        if let Some(est) = &target.apfs_private {
            match est {
                ApfsPrivate::Known { bytes: n } => out.push_str(&format!(
                    "apfs private: {} (APFS ATTR_CMNEXT_PRIVATESIZE; sampled over the scan, cannot detect changes after an entry's final check or say how much space deletion will free)\n",
                    bytes(*n),
                )),
                ApfsPrivate::Unknown { reason } => {
                    out.push_str(&format!("apfs private: unknown ({reason})\n"));
                }
            }
        }
    }
    out
}

/// Bytes in binary units, one decimal.
fn bytes(n: u64) -> String {
    const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
    if n < 1024 {
        return format!("{n} B");
    }
    #[allow(clippy::cast_precision_loss, reason = "a display figure")]
    let mut value = n as f64 / 1024.0;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

/// A duration in seconds, two units at most.
fn age_text(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3_600 {
        format!("{}m{}s", secs / 60, secs % 60)
    } else if secs < 86_400 {
        format!("{}h{}m", secs / 3_600, (secs % 3_600) / 60)
    } else {
        format!("{}d{}h", secs / 86_400, (secs % 86_400) / 3_600)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    fn open_apfs_dir(path: &Path) -> Option<(fsat::Dir, u64)> {
        let canon = path.canonicalize().unwrap();
        let dir = fsat::Dir::open(&canon).unwrap();
        if !dir.is_apfs().unwrap() {
            return None;
        }
        let dev = dir.self_stat().unwrap().ids.0;
        Some((dir, dev))
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn apfs_private_regular_sparse_and_cloned_files() {
        let tmp = tempfile::tempdir().unwrap();
        let scan_root = tmp.path().join("scan");
        std::fs::create_dir(&scan_root).unwrap();
        let Some((dir, dev)) = open_apfs_dir(&scan_root) else {
            return;
        };

        // 1. Regular file.
        let reg = scan_root.join("regular.bin");
        std::fs::write(&reg, vec![0xABu8; 64 * 1024]).unwrap();
        let reg_file = File::open(&reg).unwrap();
        let reg_private = fsat::apfs_private_size(&reg_file).unwrap().unwrap();
        assert!(reg_private > 0, "regular file should have private bytes");
        assert_eq!(
            scan_dir_apfs_private(&dir, dev, ScanLimits::default()),
            ApfsPrivate::Known { bytes: reg_private }
        );

        // 2. Cloned file whose source lives outside the scanned directory:
        //    supported zero when ATTR_CMNEXT_PRIVATESIZE bit is set.
        std::fs::remove_file(&reg).unwrap();
        let outside = tmp.path().join("outside.bin");
        std::fs::write(&outside, vec![0xCDu8; 64 * 1024]).unwrap();
        let cloned = scan_root.join("cloned.bin");
        let src_c = std::ffi::CString::new(outside.as_os_str().as_encoded_bytes()).unwrap();
        let dst_c = std::ffi::CString::new(cloned.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: valid NUL-terminated C strings.
        assert_eq!(
            unsafe { libc::clonefile(src_c.as_ptr(), dst_c.as_ptr(), 0) },
            0
        );
        let clone_file = File::open(&cloned).unwrap();
        assert_eq!(fsat::apfs_private_size(&clone_file).unwrap(), Some(0));
        assert_eq!(
            scan_dir_apfs_private(&dir, dev, ScanLimits::default()),
            ApfsPrivate::Known { bytes: 0 }
        );

        // 3. Sparse file: private size reflects allocated blocks, not logical size.
        std::fs::remove_file(&cloned).unwrap();
        let sparse = scan_root.join("sparse.bin");
        let logical_size = 16 * 1024 * 1024;
        {
            let mut f = File::create(&sparse).unwrap();
            f.write_all(&[1u8; 4096]).unwrap();
            f.set_len(logical_size).unwrap();
            f.sync_all().unwrap();
        }
        match scan_dir_apfs_private(&dir, dev, ScanLimits::default()) {
            ApfsPrivate::Known { bytes } => {
                assert!(
                    bytes > 0 && bytes < logical_size,
                    "unexpected sparse size {bytes} (logical {logical_size})"
                );
            }
            other => panic!("expected Known for sparse file, got {other:?}"),
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn scan_apfs_private_checks_layout_and_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let wt = tmp.path().canonicalize().unwrap().join("wt");
        let target = wt.join("target");
        std::fs::create_dir_all(&target).unwrap();
        let Some((_, _)) = open_apfs_dir(&target) else {
            return;
        };

        // Missing marker -> Unknown.
        assert!(matches!(
            scan_apfs_private(&wt, &target, ScanLimits::default()),
            ApfsPrivate::Unknown { .. }
        ));

        // Nonstandard target path -> Unknown.
        assert!(matches!(
            scan_apfs_private(&wt, &wt.join("other"), ScanLimits::default()),
            ApfsPrivate::Unknown { .. }
        ));

        // Valid marker -> Known.
        let marker = crate::target::Marker {
            schema: 1,
            target: target.clone(),
            id: "test-id".to_owned(),
            created_ms: 1,
        };
        std::fs::write(
            target.join(crate::target::MARKER),
            serde_json::to_vec(&marker).unwrap(),
        )
        .unwrap();
        std::fs::write(target.join("artifact.o"), vec![0x22u8; 16 * 1024]).unwrap();
        match scan_apfs_private(&wt, &target, ScanLimits::default()) {
            ApfsPrivate::Known { bytes } => assert!(bytes > 0),
            other => panic!("expected Known with valid marker, got {other:?}"),
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn apfs_private_hard_links_counted_once_only_when_complete() {
        let tmp = tempfile::tempdir().unwrap();
        let scan_root = tmp.path().join("scan");
        std::fs::create_dir(&scan_root).unwrap();
        let Some((dir, dev)) = open_apfs_dir(&scan_root) else {
            return;
        };

        // Two links both inside the target -> counted once.
        let a = scan_root.join("a.bin");
        let b = scan_root.join("b.bin");
        std::fs::write(&a, vec![0x11u8; 32 * 1024]).unwrap();
        let single_size = fsat::apfs_private_size(&File::open(&a).unwrap())
            .unwrap()
            .unwrap();
        assert!(single_size > 0);
        std::fs::hard_link(&a, &b).unwrap();
        assert_eq!(
            scan_dir_apfs_private(&dir, dev, ScanLimits::default()),
            ApfsPrivate::Known { bytes: single_size }
        );

        // Add a third link outside the target -> scan cannot account for every
        // link, so this inode is not counted.
        let outside = tmp.path().join("outside-link.bin");
        std::fs::hard_link(&a, &outside).unwrap();
        assert_eq!(
            scan_dir_apfs_private(&dir, dev, ScanLimits::default()),
            ApfsPrivate::Known { bytes: 0 }
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn apfs_private_skips_symlinks_and_enforces_bounds() {
        let tmp = tempfile::tempdir().unwrap();
        let outside = tmp.path().join("outside.bin");
        std::fs::write(&outside, vec![0x55u8; 32 * 1024]).unwrap();
        let scan_root = tmp.path().join("scan");
        std::fs::create_dir(&scan_root).unwrap();
        std::os::unix::fs::symlink(&outside, scan_root.join("link.bin")).unwrap();
        let Some((dir, dev)) = open_apfs_dir(&scan_root) else {
            return;
        };

        // Symlink is not followed.
        assert_eq!(
            scan_dir_apfs_private(&dir, dev, ScanLimits::default()),
            ApfsPrivate::Known { bytes: 0 }
        );

        // Entry limit returns Unknown.
        std::fs::write(scan_root.join("f1"), b"a").unwrap();
        std::fs::write(scan_root.join("f2"), b"b").unwrap();
        assert!(matches!(
            scan_dir_apfs_private(
                &dir,
                dev,
                ScanLimits {
                    max_entries: 1,
                    ..ScanLimits::default()
                },
            ),
            ApfsPrivate::Unknown { .. }
        ));

        // Depth limit returns Unknown.
        std::fs::create_dir(scan_root.join("sub")).unwrap();
        assert!(matches!(
            scan_dir_apfs_private(
                &dir,
                dev,
                ScanLimits {
                    max_depth: 1,
                    ..ScanLimits::default()
                },
            ),
            ApfsPrivate::Unknown { .. }
        ));

        // Time limit returns Unknown.
        assert!(matches!(
            scan_dir_apfs_private(
                &dir,
                dev,
                ScanLimits {
                    max_duration: Duration::ZERO,
                    ..ScanLimits::default()
                },
            ),
            ApfsPrivate::Unknown { .. }
        ));
    }

    #[test]
    fn report_keeps_apfs_private_separate_and_default_unchanged() {
        let row = TargetRow {
            target: PathBuf::from("/tmp/fake-wt/target"),
            worktree: PathBuf::from("/tmp/fake-wt"),
            managed: Err("no-ownership-evidence".to_owned()),
            hint: None,
            planned_bytes: 123,
            state: "active".to_owned(),
        };

        // Default report omits apfs_private.
        let default_targets = join(std::slice::from_ref(&row), None, None);
        assert_eq!(default_targets.len(), 1);
        assert_eq!(default_targets[0].apfs_private, None);
        let default_json = serde_json::to_value(&default_targets[0]).unwrap();
        assert!(default_json.get("apfs_private").is_none());
        assert_eq!(default_json["planned_bytes"], 123);

        // Single-target mode for an unregistered target returns a single row
        // without scanning.
        let single = join(&[], None, Some(Path::new("/tmp/unregistered/target")));
        assert_eq!(single.len(), 1);
        assert!(!single[0].registered);
        assert!(!single[0].managed);
        assert_eq!(single[0].planned_bytes, None);
        assert_eq!(single[0].reclaimable_bytes, None);

        // Single-target mode narrows even when multiple rows are passed.
        let other = TargetRow {
            target: PathBuf::from("/tmp/other-wt/target"),
            worktree: PathBuf::from("/tmp/other-wt"),
            managed: Err("no-ownership-evidence".to_owned()),
            hint: None,
            planned_bytes: 999,
            state: "active".to_owned(),
        };
        let narrowed = join(
            &[row.clone(), other],
            None,
            Some(Path::new("/tmp/fake-wt/target")),
        );
        assert_eq!(narrowed.len(), 1);
        assert_eq!(narrowed[0].target, row.target);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn apfs_private_returns_unknown_on_live_file_or_dir_change() {
        let tmp = tempfile::tempdir().unwrap();
        let scan_root = tmp.path().join("scan");
        let sub = scan_root.join("sub");
        std::fs::create_dir_all(&sub).unwrap();
        let file_path = sub.join("data.bin");
        std::fs::write(&file_path, vec![0x33u8; 8192]).unwrap();
        let Some((dir, dev)) = open_apfs_dir(&scan_root) else {
            return;
        };

        // 1. File modified around the attribute read -> Unknown.
        let mut mutated_file = false;
        let res = scan_dir_apfs_private_with_hook(&dir, dev, ScanLimits::default(), &mut |point| {
            if point == "file_after_attr" && !mutated_file {
                mutated_file = true;
                std::fs::write(&file_path, vec![0x44u8; 16384]).unwrap();
            }
        });
        assert!(mutated_file);
        assert!(matches!(res, ApfsPrivate::Unknown { .. }), "{res:?}");

        // 2. Directory listing changed before the walk leaves it -> Unknown.
        let mut mutated_dir = false;
        let res = scan_dir_apfs_private_with_hook(&dir, dev, ScanLimits::default(), &mut |point| {
            if point == "dir_leave" && !mutated_dir {
                mutated_dir = true;
                std::fs::write(sub.join("added.bin"), b"x").unwrap();
            }
        });
        assert!(mutated_dir);
        assert!(matches!(res, ApfsPrivate::Unknown { .. }), "{res:?}");
    }

    #[cfg(not(target_os = "macos"))]
    #[test]
    fn apfs_private_non_macos_returns_unknown() {
        let tmp = tempfile::tempdir().unwrap();
        let canon = tmp.path().canonicalize().unwrap();
        let dir = fsat::Dir::open(&canon).unwrap();
        let dev = dir.self_stat().unwrap().ids.0;
        assert!(matches!(
            scan_dir_apfs_private(&dir, dev, ScanLimits::default()),
            ApfsPrivate::Unknown { .. }
        ));
    }
}
