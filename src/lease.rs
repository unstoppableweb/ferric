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

use std::ffi::OsStr;
use std::fs::{File, TryLockError};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::home::Home;

/// Result of one non-blocking lock probe at one instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeState {
    /// A conflicting lock blocked the probe at this instant.
    Busy,
    /// The probe acquired and released the lock at this instant.
    Free,
    /// The directory or lock file does not exist.
    NoRecord,
    /// The directory or lock file could not be opened, checked, or probed.
    Unknown,
}

impl ProbeState {
    /// Text label for terminal output.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            ProbeState::Busy => "busy",
            ProbeState::Free => "free",
            ProbeState::NoRecord => "no record",
            ProbeState::Unknown => "unknown",
        }
    }
}

/// Result of a read-only target lease probe at one instant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseProbe {
    /// The target path requested by the caller.
    #[serde(with = "json_path")]
    pub requested_path: PathBuf,
    /// The resolved target path used to compute `target_id`.
    #[serde(
        default,
        with = "json_opt_path",
        skip_serializing_if = "Option::is_none"
    )]
    pub resolved_path: Option<PathBuf>,
    /// The target registry id for `resolved_path`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
    /// The expected lease lock file path.
    #[serde(
        default,
        with = "json_opt_path",
        skip_serializing_if = "Option::is_none"
    )]
    pub lease_path: Option<PathBuf>,
    /// Probe state at this instant.
    pub state: ProbeState,
    /// Reason when `state` is `no_record` or `unknown`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// JSON-safe serialization for `PathBuf`: valid UTF-8 paths serialize as plain
/// strings; non-UTF-8 Unix paths serialize as an object reporting the
/// `unix_bytes_hex` representation alongside lossy text.
mod json_path {
    use std::path::{Path, PathBuf};

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    #[derive(Serialize, Deserialize)]
    struct NonUtf8Path {
        encoding: String,
        lossy: String,
        bytes_hex: String,
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Repr {
        Utf8(String),
        Encoded(NonUtf8Path),
    }

    pub fn serialize<S>(path: &Path, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        if let Some(text) = path.to_str() {
            return serializer.serialize_str(text);
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt as _;
            let bytes = path.as_os_str().as_bytes();
            let mut bytes_hex = String::with_capacity(bytes.len() * 2);
            for byte in bytes {
                use std::fmt::Write as _;
                let _ = write!(&mut bytes_hex, "{byte:02x}");
            }
            NonUtf8Path {
                encoding: "unix_bytes_hex".to_owned(),
                lossy: path.to_string_lossy().into_owned(),
                bytes_hex,
            }
            .serialize(serializer)
        }
        #[cfg(not(unix))]
        {
            serializer.serialize_str(&path.to_string_lossy())
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<PathBuf, D::Error>
    where
        D: Deserializer<'de>,
    {
        match Repr::deserialize(deserializer)? {
            Repr::Utf8(text) => Ok(PathBuf::from(text)),
            Repr::Encoded(encoded) => {
                if encoded.encoding != "unix_bytes_hex" {
                    return Err(serde::de::Error::custom(format!(
                        "unsupported path encoding {:?}",
                        encoded.encoding
                    )));
                }
                #[cfg(unix)]
                {
                    use std::ffi::OsString;
                    use std::os::unix::ffi::OsStringExt as _;
                    let hex = encoded.bytes_hex.as_bytes();
                    let (pairs, remainder) = hex.as_chunks::<2>();
                    if !remainder.is_empty() {
                        return Err(serde::de::Error::custom("odd hex byte length"));
                    }
                    let mut bytes = Vec::with_capacity(pairs.len());
                    for pair in pairs {
                        let text = std::str::from_utf8(pair)
                            .map_err(|_| serde::de::Error::custom("invalid hex"))?;
                        let byte = u8::from_str_radix(text, 16)
                            .map_err(|_| serde::de::Error::custom("invalid hex"))?;
                        bytes.push(byte);
                    }
                    Ok(PathBuf::from(OsString::from_vec(bytes)))
                }
                #[cfg(not(unix))]
                {
                    Ok(PathBuf::from(encoded.lossy))
                }
            }
        }
    }
}

mod json_opt_path {
    use std::path::PathBuf;

    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S>(path: &Option<PathBuf>, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match path {
            Some(path) => super::json_path::serialize(path, serializer),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<Option<PathBuf>, D::Error>
    where
        D: Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Helper(#[serde(with = "super::json_path")] PathBuf);
        Option::<Helper>::deserialize(deserializer).map(|opt| opt.map(|h| h.0))
    }
}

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

/// Resolves `requested` without creating files. If the final path does not
/// exist, resolves the nearest existing ancestor and joins the plain suffix.
fn resolve_target_path(requested: &Path) -> io::Result<PathBuf> {
    let abs = if requested.is_absolute() {
        requested.to_path_buf()
    } else {
        std::env::current_dir()?.join(requested)
    };
    match abs.canonicalize() {
        Ok(canonical) => return Ok(canonical),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let mut ancestor = abs.as_path();
    loop {
        match ancestor.canonicalize() {
            Ok(canonical) => {
                let suffix = abs.strip_prefix(ancestor).unwrap_or_else(|_| Path::new(""));
                let mut normal_parts = Vec::new();
                for component in suffix.components() {
                    match component {
                        Component::Normal(name) => normal_parts.push(name),
                        _ => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidInput,
                                "path has `.` or `..` in a missing component",
                            ));
                        }
                    }
                }
                if let Some(&first) = normal_parts.first() {
                    let parent_dir = crate::fsat::Dir::open(&canonical)?;
                    match parent_dir.stat(first)? {
                        Some(stat) if stat.is_link => {
                            return Err(io::Error::new(
                                io::ErrorKind::InvalidData,
                                "path contains an unresolved symlink",
                            ));
                        }
                        Some(_) => {
                            return Err(io::Error::other("path changed during resolution"));
                        }
                        None => {}
                    }
                }
                let mut normalized = canonical;
                for name in normal_parts {
                    normalized.push(name);
                }
                return Ok(normalized);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                ancestor = ancestor.parent().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::NotFound, "no existing path ancestor")
                })?;
            }
            Err(error) => return Err(error),
        }
    }
}

/// Probes the lease file for `id` without creating directories or files.
/// Uses an exclusive non-blocking lock so both shared and exclusive holders
/// report `Busy`.
#[must_use]
pub fn probe_id(home: &Home, id: &str) -> (ProbeState, Option<String>) {
    let home_root = match home.root().canonicalize() {
        Ok(root) => root,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return (
                ProbeState::NoRecord,
                Some("FERRIC_HOME does not exist".to_owned()),
            );
        }
        Err(error) => return (ProbeState::Unknown, Some(error.to_string())),
    };
    let home_dir = match crate::fsat::Dir::open(&home_root) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return (
                ProbeState::NoRecord,
                Some("FERRIC_HOME does not exist".to_owned()),
            );
        }
        Err(error) => return (ProbeState::Unknown, Some(error.to_string())),
    };
    let leases = match home_dir.child_owned(OsStr::new("leases")) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return (
                ProbeState::NoRecord,
                Some("leases directory does not exist".to_owned()),
            );
        }
        Err(error) => return (ProbeState::Unknown, Some(error.to_string())),
    };
    let name = format!("{id}.lock");
    let file = match leases.open_existing(OsStr::new(&name), false) {
        Ok(Some(file)) => file,
        Ok(None) => {
            return (
                ProbeState::NoRecord,
                Some("lease file does not exist".to_owned()),
            );
        }
        Err(error) => return (ProbeState::Unknown, Some(error.to_string())),
    };
    let _mask = match crate::slots::block_job_control_guard() {
        Ok(mask) => mask,
        Err(error) => return (ProbeState::Unknown, Some(error.to_string())),
    };
    let result = match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            (ProbeState::Free, None)
        }
        Err(TryLockError::WouldBlock) => (ProbeState::Busy, None),
        Err(TryLockError::Error(error)) => (ProbeState::Unknown, Some(error.to_string())),
    };
    drop(file);
    result
}

/// Probes the target lease for `requested` without creating or changing files.
/// A successful probe describes one instant and does not identify holders.
#[must_use]
pub fn probe_path(home: &Home, requested: &Path) -> LeaseProbe {
    let resolved = match resolve_target_path(requested) {
        Ok(path) => path,
        Err(error) => {
            return LeaseProbe {
                requested_path: requested.to_path_buf(),
                resolved_path: None,
                target_id: None,
                lease_path: None,
                state: ProbeState::Unknown,
                detail: Some(error.to_string()),
            };
        }
    };
    let id = crate::target::target_id(&resolved);
    let lease_path = path(home, &id);
    let (state, detail) = probe_id(home, &id);
    LeaseProbe {
        requested_path: requested.to_path_buf(),
        resolved_path: Some(resolved),
        target_id: Some(id),
        lease_path: Some(lease_path),
        state,
        detail,
    }
}
