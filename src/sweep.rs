//! The incremental sweep in the background: after a
//! heavy build (not one that a signal or a cancel stopped, even on a retry),
//! the shim starts
//! `ferric prune-sweep` detached, over every target ferric knows. By default
//! it only plans and reports (`[prune] incremental_delete` is off): one
//! `prune.incremental_plan` event per target, with each candidate's bytes
//! and files and each refused path.
//! With the opt-in, it runs `ferric prune --incremental --apply`.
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
    if !enabled(cfg) {
        return;
    }
    // Held until the worker is spawned: no other shim reserves meanwhile.
    let (reservation, stamp) = match reserve(home) {
        Ok(Some(reserved)) => reserved,
        Ok(None) => return,
        Err(_) => return failed(home, "reserve"),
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
    let root = match Dir::open(home.root()) {
        Ok(root) if recent(&root).unwrap_or(false) => root,
        Ok(_) => return,
        Err(_) => return failed(home, "reserve"),
    };
    // The hour counts from the spawn: the time of the stamp is renewed
    // before it. A stamp that can't be renewed starts nothing.
    let renewed = root
        .open_file(OsStr::new(STAMP), libc::O_WRONLY)
        .and_then(|stamp_file| stamp_file.set_modified(std::time::SystemTime::now()));
    if renewed.is_err() {
        return failed(home, "reserve");
    }
    let spawned = command.spawn();
    // The worker waits for this lock: it is free before anything is logged.
    drop(reservation);
    match spawned {
        // Not waited on: it outlives this process and is reparented.
        Ok(_) => crate::events::emit(home, "prune.sweep_started", serde_json::json!({})),
        Err(_) => failed(home, "spawn"),
    }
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

/// [`lock`], waiting at most `wait` for the lock. The worker uses it so that
/// a worker for an old start, which holds the lock only until it sees that
/// its start is old, does not make the worker of the current start exit.
///
/// # Errors
///
/// The lock can't be opened or taken.
pub fn lock_within(home: &Home, wait: Duration) -> anyhow::Result<Option<std::fs::File>> {
    let root = Dir::open(home.root()).with_context(|| format!("open {}", home.root().display()))?;
    let deadline = std::time::Instant::now() + wait;
    loop {
        if let Some(held) = lock_in(&root)? {
            return Ok(Some(held));
        }
        if std::time::Instant::now() >= deadline {
            return Ok(None);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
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

/// Whether this worker's start is still the current one and is not claimed.
/// The worker asks before it takes the sweep lock, so a worker for an old
/// start never holds that lock. It waits at most 2 s for the stamp lock.
///
/// # Errors
///
/// The stamp or the claim can't be read.
pub fn current(home: &Home, reserved: Option<&OsStr>) -> anyhow::Result<bool> {
    let root = Dir::open(home.root())?;
    let mut held = None;
    for _ in 0..40 {
        held = lock_file(&root, STAMP_LOCK)?;
        if held.is_some() {
            break;
        }
        // Debug builds only: the worker waits for the stamp lock.
        crate::fault::trace("sweep.stamp-lock-wait");
        std::thread::sleep(Duration::from_millis(50));
    }
    let Some(_stamp_lock) = held else {
        return Ok(false);
    };
    Ok(!matches!(verdict(&root, reserved)?, Verdict::No))
}

/// Whether this worker is the first to run for the stamp it was started for
/// (`reserved`, from [`STAMP_ENV`]), and records its claim. A worker for an
/// older stamp, or a second worker for the same stamp, does not sweep. The
/// caller holds the sweep lock, so this does not wait for the stamp lock.
///
/// # Errors
///
/// The stamp or the claim can't be read, or the claim can't be written.
pub fn claim(home: &Home, reserved: Option<&OsStr>) -> anyhow::Result<bool> {
    let root = Dir::open(home.root())?;
    let Some(_stamp_lock) = lock_file(&root, STAMP_LOCK)? else {
        return Ok(false);
    };
    match verdict(&root, reserved)? {
        Verdict::No => Ok(false),
        Verdict::Free => Ok(true),
        Verdict::Stamp(stamp) => {
            root.write_atomic(OsStr::new(CLAIMED), &stamp, false)
                .with_context(|| format!("write {CLAIMED}"))?;
            Ok(true)
        }
    }
}
