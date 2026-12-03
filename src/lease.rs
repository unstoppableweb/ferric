//! The per-target lease (phase 05): `$FERRIC_HOME/leases/<target-id>.lock`.
//!
//! It lives outside every target and is never deleted, so its identity
//! never changes while builds and pruners use it.
//! - A build takes it **shared** as the last lock of its admission order
//!   (`cold` → `seed` → `build` → lease), and its holder keeps it like the
//!   slots, until the build is gone.
//! - A pruner takes it **exclusive and non-blocking** (busy: skip the
//!   target this pass). It holds it only through renames, cheap top-level
//!   checks and the registry write that records the decision, never through
//!   a deep walk or a delete. So a build waits on it for milliseconds to a
//!   few seconds at most.

use std::fs::{File, TryLockError};
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use crate::home::Home;

/// The lease file of the target with registry id `id`.
#[must_use]
pub fn path(home: &Home, id: &str) -> PathBuf {
    home.leases_dir().join(format!("{id}.lock"))
}

fn open(home: &Home, id: &str, suffix: &str) -> io::Result<File> {
    // `ferric setup` makes `leases/`. A home set up before phase 05 doesn't
    // have it yet: make it here (never its parent). The directory is shared
    // state: never through a symlink, and the lease file a
    // regular file of this user.
    let leases = crate::fsat::Dir::open(&home.root().canonicalize()?)?
        .make_child(std::ffi::OsStr::new("leases"))?;
    leases.open_file(
        std::ffi::OsStr::new(&format!("{id}.{suffix}")),
        libc::O_RDWR | libc::O_CREAT,
    )
}

/// How long a build waits for the lease before it gives up this attempt.
/// A pruner holds it for milliseconds to seconds. A pruner that is stopped
/// (Ctrl-Z) or stuck could hold it for good, and the build would keep its
/// slots meanwhile.
fn wait_limit() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var_os("FERRIC_TEST_LEASE_WAIT_MS")
        .and_then(|v| v.to_str().and_then(|v| v.parse::<u64>().ok()))
    {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(60)
}

/// Takes the lease shared, waiting while a pruner holds it exclusive.
/// `on_wait` runs once, when the first try finds it busy. The wait polls
/// (a pruner holds it for milliseconds to seconds), so a signal still ends
/// the shim the usual way while it waits. The wait has a limit (60 s):
/// then `TimedOut`, and an admitting build gives its slots back and starts
/// admission again.
///
/// # Errors
///
/// The lease file can't be opened or locked, or the wait reached its limit
/// (`TimedOut`).
pub fn shared(home: &Home, id: &str, mut on_wait: impl FnMut()) -> io::Result<File> {
    let file = open(home, id, "lock")?;
    let mut waited = false;
    let deadline = std::time::Instant::now() + wait_limit();
    loop {
        match file.try_lock_shared() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) => {
                if !waited {
                    waited = true;
                    crate::fault::trace("lease.waiting");
                    on_wait();
                }
                if std::time::Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!(
                            "a prune held the lease for over {} s",
                            wait_limit().as_secs_f32()
                        ),
                    ));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
}

fn registry_wait_limit() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var_os("FERRIC_TEST_REGISTRY_WAIT_MS")
        .and_then(|value| value.to_str().and_then(|text| text.parse::<u64>().ok()))
    {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(10)
}

/// Locks a target's registry writes after the caller takes the shared target lease.
/// A ferric binary without this lock does not take it. Create-only publication
/// and registration ID checks remain the defence.
///
/// # Errors
///
/// The lock cannot be opened or acquired, or the wait reaches its 10 s limit
/// (`TimedOut`).
pub(crate) fn registry_write(home: &Home, id: &str) -> io::Result<File> {
    let file = open(home, id, "reg")?;
    let deadline = std::time::Instant::now() + registry_wait_limit();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(TryLockError::WouldBlock) => {
                crate::fault::pause("target.registry-write-waiting");
                if std::time::Instant::now() >= deadline {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "timed out waiting for the registry write lock",
                    ));
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
}

/// Holds a registry lock for a test driver.
#[cfg(debug_assertions)]
#[doc(hidden)]
pub fn registry_write_for_tests(home: &Home, id: &str) -> io::Result<File> {
    registry_write(home, id)
}

/// Takes the lease exclusive, without waiting. `Ok(None)`: a build (or
/// another pruner) holds it.
///
/// # Errors
///
/// The lease file can't be opened or locked.
pub fn try_exclusive(home: &Home, id: &str) -> io::Result<Option<File>> {
    let file = open(home, id, "lock")?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

/// [`try_exclusive`] with a brief, bounded retry (10 tries, 20 ms apart):
/// a hold of a few milliseconds (a child that a fork gave a copy of the
/// lease, until it execs) doesn't count as busy. A build that holds it
/// longer does: `Ok(None)`.
///
/// # Errors
///
/// The lease file can't be opened or locked.
pub fn try_exclusive_briefly(home: &Home, id: &str) -> io::Result<Option<File>> {
    for _ in 0..9 {
        if let Some(lease) = try_exclusive(home, id)? {
            return Ok(Some(lease));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    try_exclusive(home, id)
}
