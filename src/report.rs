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

use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};

use crate::config::Config;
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

/// `ferric report [--json] [--refresh]` over `rows` (ferric's prune plan).
/// Exit 1 when `kache stats` gave no answer (the rest is still printed).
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
    let targets = join(rows, clean.as_ref());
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
/// targets with no row, sorted by target path.
fn join(rows: &[TargetRow], clean: Option<&Clean>) -> Vec<ReportTarget> {
    let mut kache: BTreeMap<PathBuf, (&CleanTarget, bool)> = BTreeMap::new();
    if let Some(clean) = clean {
        for row in &clean.targets {
            kache.insert(canonical(&row.path), (row, true));
        }
        for row in &clean.kept {
            kache.entry(canonical(&row.path)).or_insert((row, false));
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
        kache: Some(figures(found)),
    }));
    out.sort_by(|a, b| a.target.cmp(&b.target));
    out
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
