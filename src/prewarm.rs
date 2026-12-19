//! Serial store pre-warm (phase 04): `ferric prewarm`.
//!
//! An empty-store build scans more than plain cargo, and the first fan-out
//! of new worktrees has only one donor. So before a fan-out, one worktree
//! warms Kache's store alone: the shim's admission machine runs in-process
//! with the `prewarm` class forced (`cold`, `seed` kept for the whole run,
//! then `build`), so every new target on the machine waits behind it.
//! `ferric prewarm --wait` is the gate an orchestrator waits on before the
//! fan-out: it checks the repo is ready now, not that a pre-warm once ran.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::Context as _;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::config::Config;
use crate::home::{Home, Pool};
use crate::{escape_controls, escape_path};

/// The cargo arguments a pre-warm runs when none are given.
pub const DEFAULT_ARGS: [&str; 3] = ["test", "--workspace", "--no-run"];

/// One repo's pre-warm, at `$FERRIC_HOME/prewarm/<repo-id>.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Record {
    /// 1.
    pub schema: u32,
    /// The canonical git common dir.
    pub repo: PathBuf,
    /// The worktree it ran in.
    pub worktree: PathBuf,
    /// The target cargo used, when ferric resolved one.
    pub target: Option<PathBuf>,
    /// The cargo arguments.
    pub args: Vec<String>,
    /// When it started.
    pub started_ms: u64,
    /// When it ended.
    pub finished_ms: u64,
    /// Its exit code (`None`: refused before cargo ran).
    pub rc: Option<i32>,
    /// `kache stats --json` `entries` before (`None`: unreadable).
    pub store_entries_before: Option<u64>,
    /// And after.
    pub store_entries_after: Option<u64>,
}

/// The first 16 hex characters of the SHA-256 of `repo` (its canonical git
/// common dir).
#[must_use]
pub fn repo_id(repo: &Path) -> String {
    use std::os::unix::ffi::OsStrExt as _;
    let digest = Sha256::digest(repo.as_os_str().as_bytes());
    digest.iter().take(8).map(|b| format!("{b:02x}")).collect()
}

/// The directory holding the records.
fn records_dir(home: &Home) -> PathBuf {
    home.root().join("prewarm")
}

/// `kache stats --json` `entries`, asked by `deadline` and within 10 s
/// (`None`: no answer). Only with ferric's own Kache config in place
/// (`kacheenv::check_config`), as every Kache launch: otherwise Kache would
/// read another store.
fn store_entries(home: &Home, cfg: &Config, deadline: Instant) -> Option<u64> {
    crate::kacheenv::check_config(home).ok()?;
    let command =
        crate::kacheenv::kache_command(home, cfg, None, &["stats".into(), "--json".into()]);
    let deadline = deadline.min(Instant::now() + Duration::from_secs(10));
    let output = crate::seed::run_until(command, deadline)?;
    if !output.status.success() {
        return None;
    }
    serde_json::from_slice::<serde_json::Value>(&output.stdout)
        .ok()?
        .get("entries")?
        .as_u64()
}

/// The build's environment, scrubbed, with Kache off: what the compiler
/// probe runs with (as the shim's metadata probe does).
fn probe_env(home: &Home, cfg: &Config) -> Vec<(OsString, OsString)> {
    crate::kacheenv::build_env(
        std::env::vars_os().collect(),
        home,
        cfg,
        Path::new(""),
        false,
    )
}

/// The compiler cargo would run for `args` from `dir`, probed by
/// `deadline`: `rustc` is killed if it hasn't answered by then (`None`:
/// unknown, or no answer in time).
fn compiler_by(
    home: &Home,
    cfg: &Config,
    dir: &Path,
    args: &[OsString],
    deadline: Instant,
) -> Option<crate::seed::Compiler> {
    crate::seed::compiler_by(dir, args, &probe_env(home, cfg), deadline)
}

/// The registry's eligible donors for `repo` built by `compiler`: the
/// seeding rule ([`crate::seed::donors`]: Kache on, the build lane, built
/// with a `debug` layout, by that compiler), with the entry's state
/// `active`.
fn donors(home: &Home, repo: &Path, compiler: &crate::seed::Compiler) -> Vec<PathBuf> {
    let active: Vec<PathBuf> = crate::target::list(home)
        .into_iter()
        .filter(|entry| entry.state == "active")
        .map(|entry| entry.target)
        .collect();
    crate::seed::donors(home, repo, compiler, Path::new(""))
        .into_iter()
        .filter(|donor| active.contains(donor))
        .collect()
}

/// Whether a pre-warm may hold the `seed` slot now: a held slot's record
/// names a `prewarm` command, or names no live owner ferric can read, or the
/// pool can't be read by `deadline`. Fails closed: only a readable,
/// non-pre-warm holder counts as no pre-warm.
fn prewarm_may_hold_seed(home: &Home, deadline: Instant) -> bool {
    let wait = deadline.saturating_duration_since(Instant::now());
    crate::slots::usage_within(&home.pool_dir(Pool::Seed), wait).map_or(true, |usage| {
        usage.held.iter().any(|held| {
            held.entry
                .as_ref()
                .is_none_or(|entry| entry.command.starts_with("prewarm"))
        })
    })
}

/// `ferric prewarm [--worktree DIR] [--force] [-- <cargo args>]`.
///
/// # Errors
///
/// The worktree can't be entered, or the record can't be written.
pub fn run(
    home: &Home,
    cfg: &Config,
    worktree: Option<&Path>,
    force: bool,
    cargo_args: Vec<OsString>,
) -> anyhow::Result<ExitCode> {
    // Its probes must stay waitable, even when ferric starts with SIGCHLD
    // ignored (as the shim does before it forks anything).
    let _ = crate::launch::make_children_waitable();
    if !cfg.kache.enabled {
        eprintln!("ferric: prewarm warms Kache's store, and Kache is off (FERRIC_KACHE=1)");
        return Ok(ExitCode::from(crate::exit::USAGE));
    }
    let worktree = match worktree {
        Some(dir) => dir.to_path_buf(),
        None => std::env::current_dir().context("read the current directory")?,
    };
    let worktree = worktree
        .canonicalize()
        .with_context(|| format!("{}", worktree.display()))?;
    let Some(repo) = crate::target::repo_of(&worktree) else {
        eprintln!(
            "ferric: {} isn't in a git checkout ferric manages",
            escape_path(&worktree)
        );
        return Ok(ExitCode::from(crate::exit::USAGE));
    };
    let args: Vec<OsString> = if cargo_args.is_empty() {
        DEFAULT_ARGS.iter().map(OsString::from).collect()
    } else {
        cargo_args
    };
    if crate::shim::heavy(&args).is_none() {
        eprintln!(
            "ferric: prewarm needs a cargo command that builds (default: test --workspace --no-run)"
        );
        return Ok(ExitCode::from(crate::exit::USAGE));
    }
    if !force {
        let deadline = Instant::now() + Duration::from_secs(30);
        let ready = compiler_by(home, cfg, &worktree, &args, deadline)
            .map(|compiler| donors(home, &repo, &compiler))
            .unwrap_or_default();
        if let Some(donor) = ready.first() {
            eprintln!(
                "ferric: {} already has a donor ({}); nothing to warm (--force runs it anyway)",
                escape_path(&repo),
                escape_path(donor)
            );
            return Ok(ExitCode::SUCCESS);
        }
    }
    std::env::set_current_dir(&worktree)
        .with_context(|| format!("enter {}", worktree.display()))?;
    let store_entries_before = store_entries(home, cfg, Instant::now() + Duration::from_secs(10));
    let started_ms = crate::events::now_ms();
    let mut report = crate::shim::RunReport::default();
    let code = crate::shim::run_with(
        args.clone(),
        home,
        cfg,
        crate::shim::RunOptions {
            force_prewarm: true,
        },
        &mut report,
    );
    let record = Record {
        schema: 1,
        repo: repo.clone(),
        worktree,
        target: report.target,
        args: args
            .iter()
            .map(|a| a.to_string_lossy().into_owned())
            .collect(),
        started_ms,
        finished_ms: crate::events::now_ms(),
        rc: report.code,
        store_entries_before,
        store_entries_after: store_entries(home, cfg, Instant::now() + Duration::from_secs(10)),
    };
    write_record(home, &record)?;
    crate::events::emit(
        home,
        "prewarm.done",
        serde_json::to_value(&record).unwrap_or_default(),
    );
    Ok(code)
}

/// Writes `record` atomically (temp file and rename).
fn write_record(home: &Home, record: &Record) -> anyhow::Result<()> {
    let dir = records_dir(home);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let path = dir.join(format!("{}.json", repo_id(&record.repo)));
    let temp = dir.join(format!(
        ".{}.{}.tmp",
        repo_id(&record.repo),
        std::process::id()
    ));
    std::fs::write(&temp, serde_json::to_vec_pretty(record)?)
        .with_context(|| format!("write {}", temp.display()))?;
    std::fs::rename(&temp, &path).with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

/// Every record, by repo.
#[must_use]
pub fn records(home: &Home) -> Vec<Record> {
    let mut records: Vec<Record> = std::fs::read_dir(records_dir(home))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|item| item.path().extension().is_some_and(|e| e == "json"))
        .filter_map(|item| std::fs::read(item.path()).ok())
        .filter_map(|bytes| serde_json::from_slice(&bytes).ok())
        .collect();
    records.sort_by(|a, b| a.repo.cmp(&b.repo));
    records
}

/// `ferric prewarm --status [--json]`.
///
/// # Errors
///
/// JSON output failed.
pub fn status(home: &Home, json: bool) -> anyhow::Result<ExitCode> {
    let records = records(home);
    if json {
        println!("{}", serde_json::to_string_pretty(&records)?);
        return Ok(ExitCode::SUCCESS);
    }
    if records.is_empty() {
        println!("no pre-warms recorded");
    }
    for record in &records {
        let rc = record
            .rc
            .map_or_else(|| "refused".to_owned(), |rc| format!("rc {rc}"));
        let store = |n: Option<u64>| n.map_or_else(|| "?".to_owned(), |n| n.to_string());
        println!(
            "{}: {} in {} ({}), store entries {} -> {}, {} s",
            escape_path(&record.repo),
            rc,
            escape_path(&record.worktree),
            escape_controls(&record.args.join(" ")),
            store(record.store_entries_before),
            store(record.store_entries_after),
            record.finished_ms.saturating_sub(record.started_ms) / 1000
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// Why `repo` isn't ready for a fan-out now, or `None` when it is: no
/// pre-warm may hold `seed`, the registry has an eligible donor for it built
/// by `compiler`, and Kache's store has entries (asked by `deadline`).
///
/// The slot and the donors are checked again after the store probe, a
/// subprocess that can take seconds: a pre-warm that took `seed`, or a
/// donor that went away, meanwhile, must not read as ready. That second
/// check is the observation the answer describes.
#[must_use]
pub fn not_ready(
    home: &Home,
    cfg: &Config,
    repo: &Path,
    compiler: &crate::seed::Compiler,
    deadline: Instant,
) -> Option<&'static str> {
    if prewarm_may_hold_seed(home, deadline) {
        return Some("a pre-warm may hold the seed slot");
    }
    if donors(home, repo, compiler).is_empty() {
        return Some("no eligible donor");
    }
    if !store_entries(home, cfg, deadline).is_some_and(|n| n > 0) {
        return Some("Kache's store is empty, or its size couldn't be read");
    }
    crate::fault::pause("prewarm.after-stats");
    if prewarm_may_hold_seed(home, deadline) {
        return Some("a pre-warm may hold the seed slot");
    }
    if donors(home, repo, compiler).is_empty() {
        return Some("no eligible donor");
    }
    None
}

/// `ferric prewarm --wait [--repo DIR] [--timeout S]`: exits 0 once the
/// repo is ready now ([`not_ready`]), 1 on timeout.
///
/// # Errors
///
/// The directory can't be read.
pub fn wait(
    home: &Home,
    cfg: &Config,
    dir: Option<&Path>,
    timeout: Duration,
) -> anyhow::Result<ExitCode> {
    // Its probes must stay waitable, even when ferric starts with SIGCHLD
    // ignored.
    let _ = crate::launch::make_children_waitable();
    let dir = match dir {
        Some(dir) => dir.to_path_buf(),
        None => std::env::current_dir().context("read the current directory")?,
    };
    let dir = dir
        .canonicalize()
        .with_context(|| format!("{}", dir.display()))?;
    let Some(repo) = crate::target::repo_of(&dir) else {
        eprintln!(
            "ferric: {} isn't in a git checkout ferric manages",
            escape_path(&dir)
        );
        return Ok(ExitCode::from(crate::exit::USAGE));
    };
    // Everything, the probes included, fits in the timeout: a readiness
    // seen after it doesn't count.
    let deadline = Instant::now() + timeout;
    let Some(compiler) = compiler_by(home, cfg, &dir, &[], deadline) else {
        eprintln!(
            "ferric: {} isn't ready: the compiler couldn't be identified in time",
            escape_path(&repo)
        );
        return Ok(ExitCode::from(1));
    };
    loop {
        let why = not_ready(home, cfg, &repo, &compiler, deadline);
        let now = Instant::now();
        if why.is_none() && now <= deadline {
            return Ok(ExitCode::SUCCESS);
        }
        if now >= deadline {
            let why = why.unwrap_or("the timeout passed while checking");
            eprintln!("ferric: {} isn't ready: {why}", escape_path(&repo));
            return Ok(ExitCode::from(1));
        }
        std::thread::sleep(Duration::from_secs(1).min(deadline - now));
    }
}
