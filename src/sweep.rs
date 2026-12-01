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
//!   and at most once an hour: the last sweep's start is recorded in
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

use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::Context as _;

use crate::config::Config;
use crate::home::Home;

/// The hidden subcommand the shim starts.
pub const SUBCOMMAND: &str = "prune-sweep";

/// The mark the shim gives the worker it starts: the worker refuses to run
/// without it, so the delete without `--apply` runs only as the background
/// sweep (a manual delete is `ferric prune --incremental --apply`).
pub const WORKER_ENV: &str = "FERRIC_PRUNE_SWEEP_WORKER";

/// The least time between two sweeps' starts.
pub const EVERY: Duration = Duration::from_secs(3600);

const STAMP: &str = "prune-sweep.last";
const LOCK: &str = "prune-sweep.lock";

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

/// Whether the last sweep started less than [`EVERY`] ago.
fn recent(home: &Home) -> bool {
    std::fs::symlink_metadata(home.root().join(STAMP))
        .and_then(|m| m.modified())
        // A stamp in the future (a clock set back) counts as recent.
        .is_ok_and(|at| match at.elapsed() {
            Ok(age) => age < EVERY,
            Err(_) => true,
        })
}

/// Starts the sweep worker detached, unless the sweep is off or one started
/// less than an hour ago. Errors are reported, never fatal to the build.
pub fn maybe_start(home: &Home, cfg: &Config, exe: &Path) {
    if !enabled(cfg) || recent(home) {
        return;
    }
    let mut command = Command::new(exe);
    command
        .arg0("ferric")
        .arg("--home")
        .arg(home.root())
        .arg(SUBCOMMAND)
        .env(WORKER_ENV, "1")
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
    match command.spawn() {
        // Not waited on: it outlives this process and is reparented.
        Ok(child) => crate::events::emit(
            home,
            "prune.sweep_started",
            serde_json::json!({ "pid": child.id() }),
        ),
        Err(error) => crate::events::emit(
            home,
            "prune.sweep_failed",
            serde_json::json!({ "error": error.to_string() }),
        ),
    }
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
    let root = crate::fsat::Dir::open(home.root())
        .with_context(|| format!("open {}", home.root().display()))?;
    let lock = root
        .open_file(std::ffi::OsStr::new(LOCK), libc::O_RDWR | libc::O_CREAT)
        .with_context(|| format!("open {LOCK}"))?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("lock {LOCK}"))
        }
    }
}

/// What the worker should do now: sweep, or exit (another sweep holds the
/// lock, or one started less than an hour ago). With the lock held, the
/// start is recorded before the sweep runs.
///
/// # Errors
///
/// The lock or the stamp can't be opened or written.
pub fn claim(home: &Home) -> anyhow::Result<Option<std::fs::File>> {
    let Some(lock) = lock(home)? else {
        return Ok(None);
    };
    // Checked again under the lock: two shims that both found it due start
    // two workers, and only the first sweeps.
    if recent(home) {
        return Ok(None);
    }
    let root = crate::fsat::Dir::open(home.root())
        .with_context(|| format!("open {}", home.root().display()))?;
    root.write_atomic(
        std::ffi::OsStr::new(STAMP),
        crate::events::now_ms().to_string().as_bytes(),
        false,
    )
    .with_context(|| format!("write {STAMP}"))?;
    Ok(Some(lock))
}
