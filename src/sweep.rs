//! The incremental sweep in the background: after a
//! heavy build (not one that a signal or a cancel stopped, even on a retry),
//! the shim starts
//! `ferric prune-sweep` detached, over every target ferric knows. By default
//! it only plans and reports (`[prune] incremental_delete` is off): one
//! `prune.incremental_plan` event per target, with each candidate's bytes
//! and files and each refused path.
//! With `incremental_delete` set, the shim does not start the worker.
//!
//! - **When:** `[prune] incremental_sweep` (default on, off with
//!   `FERRIC_PRUNE_SWEEP=0`), on macOS only (where `prune --apply` runs),
//!   and at most once an hour: the shim records each attempt in
//!   `$FERRIC_HOME/prune-sweep.last`.
//! - **One at a time machine-wide:** the worker takes
//!   `$FERRIC_HOME/prune-sweep.lock` without waiting; another sweep holds it,
//!   so it exits at once.
//! - **Detached and low priority:** its own session (`setsid`), at nice 10,
//!   with throttled disk I/O on macOS, and no stdin, stdout or stderr. It
//!   is never waited on. It sends no signal, and nothing is installed (no
//!   LaunchAgent).
//! - **Safe per target (with the opt-in):** each target goes through `prune::apply`, which
//!   takes the target's lease and Kache's `target-use.lock` (both
//!   exclusive, never waited for: a target a build holds is skipped, and a
//!   build that starts meanwhile can't), checks every `.cargo-lock` and the
//!   processes that run from the items, and deletes only the allowlisted
//!   `<profile>/incremental/<crate>-<hash>` dirs (`prune::sweep_allowed`).
//!   Each target is logged (event `prune.incremental`).
//! - **Bounded:** the deletes run in batches of at most 20 GiB, with a
//!   pause of at least 120 s after each, and at most 100 GiB per UTC day
//!   (`crate::pace`; each batch is logged, event `prune.batch`). The pauses
//!   run after the target's locks are released.

use std::ffi::OsStr;
use std::io;
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::Context as _;

use crate::config::Config;
use crate::fsat::Dir;
use crate::home::Home;

/// The hidden subcommand the shim starts.
pub const SUBCOMMAND: &str = "prune-sweep";

/// The mark the shim gives the worker it starts: the worker refuses to run
/// without it, so the delete without `--apply` runs only as the background
/// sweep (a manual delete is `ferric prune --incremental --apply`).
pub const WORKER_ENV: &str = "FERRIC_PRUNE_SWEEP_WORKER";

/// The stamp that the shim wrote for the worker it starts: the worker runs
/// only for that stamp.
pub const STAMP_ENV: &str = "FERRIC_PRUNE_SWEEP_STAMP";

/// The least time between two sweeps' starts.
pub const EVERY: Duration = Duration::from_secs(3600);

const STAMP: &str = "prune-sweep.last";
const LOCK: &str = "prune-sweep.lock";
/// Held while a shim reserves a start and spawns the worker. A different file
/// from [`LOCK`]: a second shim that looks at the stamp can't make the worker
/// find its own lock taken.
const STAMP_LOCK: &str = "prune-sweep.stamp.lock";
/// The stamp that the last worker ran for.
const CLAIMED: &str = "prune-sweep.claimed";

/// Whether the sweep is on: `[prune] incremental_sweep`, unless
/// `FERRIC_PRUNE_SWEEP=0` turns it off.
#[must_use]
pub fn enabled(cfg: &Config) -> bool {
    cfg.prune.incremental_sweep
        && std::env::var_os("FERRIC_PRUNE_SWEEP").is_none_or(|v| v != "0")
        && crate::prune::sweep_supported()
}

/// Whether the worker throttles its disk I/O: only a plan-only pass does.
/// With the opt-in (`apply`), the deletes keep their normal priority, as on
/// main.
#[must_use]
pub fn throttles_io(apply: bool) -> bool {
    !apply
}

/// Lowers this process's disk I/O priority (macOS: `IOPOL_THROTTLE` for the
/// whole process), best effort: the background worker's walk must not
/// slow builds. Elsewhere it does nothing.
pub fn throttle_disk_io() {
    crate::fault::trace("sweep.throttled");
    #[cfg(target_os = "macos")]
    {
        // From <sys/resource.h>.
        const IOPOL_TYPE_DISK: libc::c_int = 0;
        const IOPOL_SCOPE_PROCESS: libc::c_int = 0;
        const IOPOL_THROTTLE: libc::c_int = 3;
        unsafe extern "C" {
            fn setiopolicy_np(
                iotype: libc::c_int,
                scope: libc::c_int,
                policy: libc::c_int,
            ) -> libc::c_int;
        }
        // SAFETY: plain integer arguments; a failure only leaves the
        // normal priority.
        let _ = unsafe { setiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS, IOPOL_THROTTLE) };
    }
}

fn recent(root: &Dir) -> io::Result<bool> {
    match root.open_file(OsStr::new(STAMP), libc::O_RDONLY) {
        Ok(stamp) => {
            let age = stamp.metadata()?.modified()?.elapsed();
            Ok(!age.is_ok_and(|age| age >= EVERY))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// Starts the sweep worker detached, unless the sweep is off or one started
/// less than an hour ago. Errors are reported, never fatal to the build.
pub fn maybe_start(home: &Home, cfg: &Config, exe: &Path) {
    if cfg.prune.incremental_delete || !enabled(cfg) {
        return;
    }
    // Everything that holds the stamp lock is in `start`: the lock is free
    // before anything is logged.
    match start(home, exe) {
        Ok(true) => crate::events::emit(home, "prune.sweep_started", serde_json::json!({})),
        Ok(false) => {}
        Err(stage) => failed(home, stage),
    }
}

/// Reserves a start and spawns the worker, with the stamp lock held from the
/// reservation to the spawn. `Ok(false)`: no start is due. `Err`: the stage
/// that failed.
fn start(home: &Home, exe: &Path) -> Result<bool, &'static str> {
    let (_reservation, stamp) = match reserve(home) {
        Ok(Some(reserved)) => reserved,
        Ok(None) => return Ok(false),
        Err(_) => return Err("reserve"),
    };
    let mut command = Command::new(exe);
    command
        .arg0("ferric")
        .arg("--home")
        .arg(home.root())
        .arg(SUBCOMMAND)
        .env(WORKER_ENV, "1")
        .env(STAMP_ENV, &stamp)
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
            // Best effort: a sweep at normal priority is still correct.
            let _ = libc::nice(10);
            Ok(())
        });
    }
    // A reservation that ran out while this shim was held up starts nothing.
    // The last check before the spawn.
    let root = Dir::open(home.root()).map_err(|_| "reserve")?;
    if !recent(&root).map_err(|_| "reserve")? {
        return Ok(false);
    }
    // The hour counts from the spawn: the stamp is written to disk, and then
    // its time is set, just before the spawn. A stamp that can't be renewed
    // starts nothing.
    renew(&root).map_err(|_| "reserve")?;
    // Not waited on: it outlives this process and is reparented.
    command.spawn().map(|_| true).map_err(|_| "spawn")
}

fn renew(root: &Dir) -> io::Result<()> {
    let stamp = root.open_file(OsStr::new(STAMP), libc::O_WRONLY)?;
    stamp.sync_all()?;
    // Debug builds only: after the sync, the sync is slow or fails.
    if crate::fault::active("stamp-sync-delay") {
        std::thread::sleep(Duration::from_millis(1500));
    }
    if crate::fault::active("stamp-sync-error") {
        return Err(io::Error::other("injected sync error"));
    }
    // The time is set last, and the spawn follows at once.
    stamp.set_modified(std::time::SystemTime::now())
}

pub(crate) fn failed(home: &Home, stage: &'static str) {
    crate::events::emit(
        home,
        "prune.sweep_failed",
        serde_json::json!({ "stage": stage }),
    );
}

/// The machine-wide sweep lock, taken without waiting: `None` when another
/// sweep (the background one, or `prune --incremental --apply`) holds it.
/// Every paced pass holds it, so the day's record (`crate::pace`) has one
/// writer at a time.
///
/// # Errors
///
/// The lock can't be opened or taken.
pub fn lock(home: &Home) -> anyhow::Result<Option<std::fs::File>> {
    let root = Dir::open(home.root()).with_context(|| format!("open {}", home.root().display()))?;
    lock_in(&root)
}

fn lock_in(root: &Dir) -> anyhow::Result<Option<std::fs::File>> {
    lock_file(root, LOCK)
}

fn lock_file(root: &Dir, name: &str) -> anyhow::Result<Option<std::fs::File>> {
    let lock = root
        .open_file(OsStr::new(name), libc::O_RDWR | libc::O_CREAT)
        .with_context(|| format!("open {name}"))?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("lock {name}"))
        }
    }
}

/// Records a start, if none began in the last hour. The stamp is on disk
/// before this returns, and the returned lock stays held until the caller
/// has spawned the worker. `None`: a start is not due, or another shim holds
/// the reservation.
fn reserve(home: &Home) -> anyhow::Result<Option<(std::fs::File, String)>> {
    let root = Dir::open(home.root())?;
    if recent(&root)? {
        return Ok(None);
    }
    let Some(held) = lock_file(&root, STAMP_LOCK)? else {
        return Ok(None);
    };
    if recent(&root)? {
        return Ok(None);
    }
    let stamp = crate::events::now_ms().to_string();
    root.write_atomic(OsStr::new(STAMP), stamp.as_bytes(), true)
        .with_context(|| format!("write {STAMP}"))?;
    Ok(Some((held, stamp)))
}

fn read_small(root: &Dir, name: &str) -> anyhow::Result<Option<Vec<u8>>> {
    use std::io::Read as _;
    match root.open_file(OsStr::new(name), libc::O_RDONLY) {
        Ok(file) => {
            let mut bytes = Vec::new();
            file.take(64)
                .read_to_end(&mut bytes)
                .with_context(|| format!("read {name}"))?;
            Ok(Some(bytes))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error).with_context(|| format!("open {name}")),
    }
}

enum Verdict {
    /// Not this worker's start: it does not sweep.
    No,
    /// A worker started by hand, without a stamp (debug builds).
    Free,
    /// The current, unclaimed stamp.
    Stamp(Vec<u8>),
}

fn verdict(root: &Dir, reserved: Option<&OsStr>) -> anyhow::Result<Verdict> {
    // A start whose hour has run out is over.
    if reserved.is_some() && !recent(root)? {
        return Ok(Verdict::No);
    }
    let stamp = read_small(root, STAMP)?;
    match (reserved, &stamp) {
        (Some(reserved), Some(stamp)) if reserved.as_encoded_bytes() == stamp.as_slice() => {}
        (Some(_), _) => return Ok(Verdict::No),
        (None, _) if !cfg!(debug_assertions) => return Ok(Verdict::No),
        (None, _) => {}
    }
    let Some(stamp) = stamp else {
        return Ok(Verdict::Free);
    };
    if read_small(root, CLAIMED)?.is_some_and(|claimed| claimed == stamp) {
        return Ok(Verdict::No);
    }
    Ok(Verdict::Stamp(stamp))
}

/// The worker's decision, in one step: whether it sweeps, and the sweep lock
/// if it does. Within `wait` (one monotonic deadline), it takes the stamp
/// lock, and holding only that, checks that its start is current (not older
/// than an hour, not claimed) and tries the sweep lock without waiting. If
/// the sweep lock is busy, it lets go of both, waits a little and tries
/// again. With both, it writes its claim to disk, lets go of the stamp lock
/// and returns the sweep lock. A worker for an old start never touches the
/// sweep lock, and nothing waits while a lock is held. A lock that is
/// granted after the deadline is not used.
///
/// # Errors
///
/// A lock or the stamp can't be opened or read, or the claim can't be
/// written.
pub fn decide(
    home: &Home,
    reserved: Option<&OsStr>,
    wait: Duration,
) -> anyhow::Result<Option<std::fs::File>> {
    let root = Dir::open(home.root())?;
    let deadline = std::time::Instant::now() + wait;
    loop {
        if std::time::Instant::now() >= deadline {
            return Ok(None);
        }
        let mut sweep_busy = false;
        if let Some(stamp_lock) = lock_file(&root, STAMP_LOCK)? {
            // Debug builds only: the stamp lock is granted after the deadline.
            if crate::fault::active("sweep-late-lock") {
                std::thread::sleep(
                    deadline.saturating_duration_since(std::time::Instant::now())
                        + Duration::from_millis(30),
                );
            }
            if std::time::Instant::now() >= deadline {
                return Ok(None);
            }
            let verdict = verdict(&root, reserved)?;
            if matches!(verdict, Verdict::No) {
                return Ok(None);
            }
            if let Some(sweep_lock) = lock_in(&root)? {
                // Debug builds only: the sweep lock is granted after the
                // deadline, or the stamp is an hour old by now.
                if crate::fault::active("sweep-late-sweep-lock") {
                    std::thread::sleep(
                        deadline.saturating_duration_since(std::time::Instant::now())
                            + Duration::from_millis(30),
                    );
                }
                if crate::fault::active("sweep-stamp-ages") {
                    age_stamp(&root)?;
                }
                if std::time::Instant::now() >= deadline {
                    return Ok(None);
                }
                // With both locks held, the start must still be current.
                if reserved.is_some() && !recent(&root)? {
                    return Ok(None);
                }
                if let Verdict::Stamp(stamp) = verdict {
                    write_claim(&root, &stamp)?;
                }
                drop(stamp_lock);
                // Debug builds only: the sweep lock is held.
                crate::fault::trace("sweep.sweep-lock-taken");
                return Ok(Some(sweep_lock));
            }
            sweep_busy = true;
        } else {
            // Debug builds only: the stamp lock is busy.
            crate::fault::trace("sweep.stamp-lock-wait");
        }
        if sweep_busy {
            // Debug builds only: the sweep lock is busy (the stamp lock was
            // let go first).
            crate::fault::trace("sweep.sweep-lock-busy");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Debug builds only: the stamp becomes two hours old.
fn age_stamp(root: &Dir) -> anyhow::Result<()> {
    let stamp = root.open_file(OsStr::new(STAMP), libc::O_WRONLY)?;
    stamp.set_modified(std::time::SystemTime::now() - Duration::from_secs(2 * 3600))?;
    Ok(())
}

fn write_claim(root: &Dir, stamp: &[u8]) -> anyhow::Result<()> {
    root.write_atomic(OsStr::new(CLAIMED), stamp, true)
        .with_context(|| format!("write {CLAIMED}"))?;
    // Debug builds only: the sync fails after it was made.
    if crate::fault::active("claim-sync-error") {
        anyhow::bail!("injected sync error");
    }
    Ok(())
}
