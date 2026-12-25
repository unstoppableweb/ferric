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
use std::path::{Path, PathBuf};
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

/// Advisory text included in both JSON and terminal lease reports.
pub const ADVISORY_NOTICE: &str = "This report is advisory only and describes one instant. free and no_record mean that ferric found no live holder. Damaged or missing ferric metadata can hide a holder. Never delete on this report alone. The lock check does not identify holders.";

impl LeaseProbe {
    /// Builds an advisory `unknown` report when lease probing cannot start.
    #[must_use]
    pub fn unknown(requested: &Path, detail: String) -> Self {
        Self {
            requested_path: requested.to_path_buf(),
            resolved_path: None,
            target_id: None,
            lease_path: None,
            state: ProbeState::Unknown,
            exact_state: ProbeState::Unknown,
            advisory_only: true,
            advisory: ADVISORY_NOTICE.to_owned(),
            overlapping: Vec::new(),
            detail: Some(detail),
        }
    }
}

/// One registered target whose path overlaps the requested path (ancestor or descendant).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OverlappingLease {
    /// The registered target path.
    #[serde(with = "json_path")]
    pub target: PathBuf,
    /// The target registry id.
    pub target_id: String,
    /// The expected lease lock file path.
    #[serde(with = "json_path")]
    pub lease_path: PathBuf,
    /// Probe state of this overlapping target's lease at this instant.
    pub state: ProbeState,
    /// Reason when `state` is `no_record` or `unknown`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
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
    /// Summary probe state across the requested path and overlapping registered targets.
    pub state: ProbeState,
    /// Probe state of the exact requested path's own lease.
    pub exact_state: ProbeState,
    /// Always true: this report is advisory only and does not authorize deletion.
    pub advisory_only: bool,
    /// Plain-language advisory notice carried in JSON and terminal output.
    pub advisory: String,
    /// Registered targets whose paths are ancestors or descendants of `resolved_path`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub overlapping: Vec<OverlappingLease>,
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

fn directory(home: &Home) -> io::Result<crate::fsat::Dir> {
    // `ferric setup` makes `leases/`. A home set up before phase 05 doesn't
    // have it yet: make it here (never its parent). The directory is shared
    // state: never through a symlink, and the lease file a
    // regular file of this user.
    crate::fsat::Dir::open(&home.root().canonicalize()?)?.make_child(OsStr::new("leases"))
}

fn open(home: &Home, id: &str, suffix: &str) -> io::Result<File> {
    open_in(&directory(home)?, id, suffix)
}

fn open_in(leases: &crate::fsat::Dir, id: &str, suffix: &str) -> io::Result<File> {
    leases.open_file(
        std::ffi::OsStr::new(&format!("{id}.{suffix}")),
        libc::O_RDWR | libc::O_CREAT,
    )
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct OutputClaim {
    slot: usize,
    id: String,
    #[serde(with = "json_path")]
    target: PathBuf,
    #[serde(with = "json_opt_path")]
    build: Option<PathBuf>,
}

impl OutputClaim {
    fn valid(&self) -> bool {
        self.id == crate::target::target_id(&self.target)
            && std::iter::once(&self.target)
                .chain(&self.build)
                .all(|path| {
                    path.is_absolute()
                        && !path.as_os_str().as_encoded_bytes().contains(&0)
                        && path.components().all(|part| {
                            matches!(
                                part,
                                std::path::Component::RootDir | std::path::Component::Normal(_)
                            )
                        })
                })
    }

    fn conflicts(&self, other: &Self) -> bool {
        use crate::layout::outputs_overlap;
        self.build.as_ref().is_some_and(|build| {
            outputs_overlap(build, &other.target)
                || other
                    .build
                    .as_ref()
                    .is_some_and(|dir| outputs_overlap(build, dir))
        }) || other
            .build
            .as_ref()
            .is_some_and(|dir| outputs_overlap(dir, &self.target))
    }
}

fn available_slot(
    leases: &crate::fsat::Dir,
    slot: usize,
    listed: bool,
) -> io::Result<Option<File>> {
    let name = format!("output-{slot}.claim");
    let flags = if listed { 0 } else { libc::O_CREAT };
    let file = leases.open_file(OsStr::new(&name), libc::O_RDWR | flags)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

pub(crate) fn claim_outputs(
    home: &Home,
    id: &str,
    target: &Path,
    build: Option<&Path>,
) -> io::Result<File> {
    use std::io::Read as _;
    const MAX_BYTES: usize = 1024 * 1024;
    const MAX_CLAIMS: usize = 1024;
    let mut current = OutputClaim {
        slot: 0,
        id: id.to_owned(),
        target: target.to_owned(),
        build: build.map(Path::to_owned),
    };
    let leases = directory(home)?;
    let gate = open_in(&leases, "outputs", "gate")?;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        match gate.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) if std::time::Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(error) => return Err(io::Error::other(error)),
        }
    }
    let name = OsStr::new("outputs.json");
    let claims: Vec<OutputClaim> = if let Some(file) = leases.open_existing(name, true)? {
        let mut bytes = Vec::new();
        file.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
        if bytes.len() > MAX_BYTES {
            return Err(io::Error::other("output claims exceed the size limit"));
        }
        serde_json::from_slice(&bytes).map_err(io::Error::other)?
    } else {
        Vec::new()
    };
    if claims.len() > MAX_CLAIMS || !current.valid() || claims.iter().any(|row| !row.valid()) {
        return Err(io::Error::other("invalid output claims"));
    }
    let mut listed = [false; MAX_CLAIMS];
    let mut active = Vec::new();
    let mut available = None;
    for row in claims {
        if row.slot >= MAX_CLAIMS || std::mem::replace(&mut listed[row.slot], true) {
            return Err(io::Error::other("invalid output claim slot"));
        }
        if let Some(file) = available_slot(&leases, row.slot, true)? {
            available.get_or_insert((row.slot, file));
            continue;
        }
        if row.id != id && current.conflicts(&row) {
            return Err(io::Error::other(format!(
                "overlaps active output of target {}",
                row.target.display()
            )));
        }
        active.push(row);
    }
    if available.is_none() {
        for (slot, used) in listed.into_iter().enumerate() {
            if !used && let Some(file) = available_slot(&leases, slot, false)? {
                available = Some((slot, file));
                break;
            }
        }
    }
    let (slot, guard) = available.ok_or_else(|| io::Error::other("output claims limit reached"))?;
    current.slot = slot;
    active.push(current);
    let bytes = serde_json::to_vec(&active).map_err(io::Error::other)?;
    if bytes.len() > MAX_BYTES {
        return Err(io::Error::other("output claims limit reached"));
    }
    #[cfg(debug_assertions)]
    if crate::fault::active("output-claim-sync-error") {
        crate::fsat::FAIL_NEXT_DIR_SYNC.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    leases.write_atomic(name, &bytes, true)?;
    Ok(guard)
}

#[test]
fn output_claims_reuse_only_unlocked_slots() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    let home = Home::at(&root);
    let target = root.join("target");
    let id = crate::target::target_id(&target);
    let _lease = shared(&home, &id, || {}).unwrap();
    let leases = directory(&home).unwrap();
    let orphan = open_in(&leases, "output-0", "claim").unwrap();
    orphan.try_lock().unwrap();
    let rows = || {
        let text = leases
            .read_text(OsStr::new("outputs.json"))
            .unwrap()
            .unwrap();
        serde_json::from_str::<Vec<OutputClaim>>(&text).unwrap()
    };
    let first = claim_outputs(&home, &id, &target, Some(&root.join("live"))).unwrap();
    assert_eq!(rows()[0].slot, 1, "used a locked orphan slot");
    for index in 0..8 {
        let build = root.join(format!("out-{index}"));
        let _next = claim_outputs(&home, &id, &target, Some(&build)).unwrap();
        let active = rows();
        assert_eq!(active.len(), 2, "same-target churn retained stale rows");
        assert_eq!(active[0].build, Some(root.join("live")));
        assert_eq!(active[1].build, Some(build));
        assert_ne!(active[0].slot, active[1].slot);
    }
    drop(first);
    let _last = claim_outputs(&home, &id, &target, None).unwrap();
    assert_eq!(rows().len(), 1, "completed invocations still claim outputs");
    let row = rows().pop().unwrap();
    let duplicate = serde_json::to_vec(&[&row, &row]).unwrap();
    leases
        .write_atomic(OsStr::new("outputs.json"), &duplicate, false)
        .unwrap();
    assert!(
        claim_outputs(&home, &id, &target, None).is_err(),
        "accepted duplicate slots"
    );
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

/// Takes the lease shared, waiting while another process holds it exclusive.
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
                        format!("the lease wait reached {} s", wait_limit().as_secs_f32()),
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
    let leases =
        directory(home).map_err(|error| crate::target::record_error(&home.leases_dir(), error))?;
    lock_registry(&leases, id).map_err(|error| {
        crate::target::record_error(&home.leases_dir().join(format!("{id}.reg")), error)
    })
}

fn lock_registry(leases: &crate::fsat::Dir, id: &str) -> io::Result<File> {
    let file = open_in(leases, id, "reg")?;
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

/// Try trim removal before the target lease and Kache lock; builds never take it.
///
/// `Ok(None)` means another pruner holds the lock. Dropping the file releases it.
///
/// # Errors
///
/// The file cannot be opened or locked.
pub fn try_trim_removal(home: &Home, id: &str) -> io::Result<Option<File>> {
    let file = open(home, id, "trim")?;
    let result = if crate::fault::active("trim-lock-error") {
        Err(TryLockError::Error(io::Error::other("trim lock I/O error")))
    } else {
        file.try_lock()
    };
    match result {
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
        #[cfg(debug_assertions)]
        if crate::fault::active("trace-cleanup-sleeps") {
            crate::fault::trace("lease.retry-sleep");
            crate::fault::pause("lease.retry-sleep");
        }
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
            Ok(mut canonical) => {
                let suffix = abs.strip_prefix(ancestor).unwrap_or_else(|_| Path::new(""));
                let parts = crate::layout::missing_parts(suffix)?;
                if let Some(&first) = parts.first() {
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
                canonical.extend(parts);
                return Ok(canonical);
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

pub(crate) fn open_census_parent(path: &Path) -> io::Result<crate::fsat::Dir> {
    crate::fsat::Dir::open(&resolve_census_parent(path)?)
}

pub(crate) fn check_census_home(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt as _;

    File::options()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(resolve_census_parent(path)?)?;
    Ok(())
}

fn resolve_census_parent(path: &Path) -> io::Result<PathBuf> {
    let path = if path.as_os_str().is_empty() {
        Path::new(".")
    } else {
        path
    };
    match path.canonicalize() {
        Ok(root) => Ok(root),
        Err(missing) if missing.kind() == io::ErrorKind::NotFound => {
            for ancestor in path.components().as_path().ancestors() {
                match ancestor.symlink_metadata() {
                    Ok(meta) if meta.is_symlink() && !ancestor.try_exists()? => {
                        return Err(io::Error::other("path contains an unresolved symlink"));
                    }
                    Ok(_) => break,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                }
            }
            Err(missing)
        }
        Err(error) => Err(error),
    }
}

/// Probes the lease file for `id` without creating directories or files.
/// Uses an exclusive non-blocking lock so both shared and exclusive holders
/// report `Busy`.
#[must_use]
pub fn probe_id(home: &Home, id: &str) -> (ProbeState, Option<String>) {
    let home_dir = match open_census_parent(home.root()) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return (
                ProbeState::NoRecord,
                Some("FERRIC_HOME does not exist".to_owned()),
            );
        }
        Err(error) => return (ProbeState::Unknown, Some(format!("FERRIC_HOME: {error}"))),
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
    let _mask = match crate::slots::block_job_control_guard() {
        Ok(mask) => mask,
        Err(error) => return (ProbeState::Unknown, Some(error.to_string())),
    };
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
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            (ProbeState::Free, None)
        }
        Err(TryLockError::WouldBlock) => (ProbeState::Busy, None),
        Err(TryLockError::Error(error)) => (ProbeState::Unknown, Some(error.to_string())),
    }
}

/// Scans `targets/` read-only for registered targets overlapping `resolved`
/// (ancestors or descendants), plus the set of known target IDs.
pub(crate) fn scan_registered_overlaps(
    home: &Home,
    resolved: &Path,
    excluded_id: &str,
) -> (
    Vec<(PathBuf, String)>,
    std::collections::HashSet<String>,
    Option<String>,
) {
    let mut overlapping = Vec::new();
    let mut known_ids = std::collections::HashSet::new();
    let dir = match crate::target::registry(home) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return (overlapping, known_ids, None);
        }
        Err(error) => {
            return (
                overlapping,
                known_ids,
                Some(format!("targets registry: {error}")),
            );
        }
    };
    let names = match dir.names() {
        Ok(names) => names,
        Err(error) => {
            return (
                overlapping,
                known_ids,
                Some(format!("targets registry: {error}")),
            );
        }
    };
    let mut registry_error = None;
    for name in names {
        if Path::new(&name).extension().is_none_or(|ext| ext != "json") {
            continue;
        }
        let parsed = dir
            .read_text(&name)
            .and_then(|text| {
                let text = text.ok_or_else(|| io::Error::other("the record is gone"))?;
                serde_json::from_str::<crate::target::Entry>(&text).map_err(io::Error::other)
            })
            .map_err(|error| format!("targets registry: {}: {error}", name.to_string_lossy()));
        match parsed {
            Ok(other) => {
                let expected_stem = Path::new(&name).file_stem().and_then(OsStr::to_str);
                let computed_id = crate::target::target_id(&other.target);
                if expected_stem != Some(other.id.as_str()) || other.id != computed_id {
                    registry_error.get_or_insert_with(|| {
                        format!(
                            "targets registry: {}: target id does not match filename or path",
                            name.to_string_lossy()
                        )
                    });
                    continue;
                }
                let overlaps = crate::layout::outputs_overlap(&other.target, resolved);
                known_ids.insert(other.id.clone());
                if other.id != excluded_id && overlaps {
                    overlapping.push((other.target, other.id));
                }
            }
            Err(error) => {
                registry_error.get_or_insert(error);
            }
        }
    }
    overlapping.sort();
    overlapping.dedup_by(|a, b| a.1 == b.1);
    (overlapping, known_ids, registry_error)
}

fn lease_stem(name: &OsStr) -> Result<Option<&str>, &'static str> {
    name.as_encoded_bytes()
        .strip_suffix(b".lock")
        .map(std::str::from_utf8)
        .transpose()
        .map_err(|_| "lease file name is not valid UTF-8")
}

#[test]
fn census_reports_non_utf8_lease_names() {
    use std::os::unix::ffi::OsStrExt as _;

    assert_eq!(
        lease_stem(OsStr::from_bytes(b"\xff.lock")),
        Err("lease file name is not valid UTF-8")
    );
    assert_eq!(lease_stem(OsStr::from_bytes(b"\xff.other")), Ok(None));
}

/// Checks for any active or unreadable lease in `leases/` whose target ID is
/// neither `exact_id` nor in `known_ids`, because its output path cannot be
/// determined.
fn check_unmapped_active_leases(
    home: &Home,
    exact_id: &str,
    known_ids: &std::collections::HashSet<String>,
) -> Option<String> {
    let home_dir = match open_census_parent(home.root()) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => return Some(format!("FERRIC_HOME: {error}")),
    };
    let leases = match home_dir.child_owned(OsStr::new("leases")) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return None,
        Err(error) => return Some(format!("leases directory: {error}")),
    };
    let names = match leases.names() {
        Ok(names) => names,
        Err(error) => return Some(format!("leases directory: {error}")),
    };
    for name in names {
        let stem = match lease_stem(&name) {
            Ok(Some(stem)) => stem,
            Ok(None) => continue,
            Err(detail) => return Some(detail.to_owned()),
        };
        if stem == exact_id || known_ids.contains(stem) {
            continue;
        }
        match probe_id(home, stem) {
            (ProbeState::Free | ProbeState::NoRecord, _) => {}
            (ProbeState::Busy, _) => {
                return Some(format!(
                    "active lease {stem} has no target record; its output path cannot be determined"
                ));
            }
            (ProbeState::Unknown, detail) => {
                return Some(match detail {
                    Some(why) => format!("lease {stem}: {why}"),
                    None => format!("lease {stem} cannot be probed"),
                });
            }
        }
    }
    None
}

/// Probes the target lease for `requested` and overlapping registered targets
/// without creating or changing files. Advisory only: describes one instant,
/// does not identify holders, and does not authorize deletion.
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
                exact_state: ProbeState::Unknown,
                advisory_only: true,
                advisory: ADVISORY_NOTICE.to_owned(),
                overlapping: Vec::new(),
                detail: Some(error.to_string()),
            };
        }
    };
    let id = crate::target::target_id(&resolved);
    let lease_path = path(home, &id);
    let (overlap_targets, known_ids, mut unknown_detail) =
        scan_registered_overlaps(home, &resolved, &id);
    let probe = |target_id: &str| match probe_id(home, target_id) {
        (ProbeState::NoRecord, _) if known_ids.contains(target_id) => (
            ProbeState::Unknown,
            Some("registered target has no lease file".to_owned()),
        ),
        result => result,
    };
    let (exact_state, exact_detail) = probe(&id);
    let mut overlapping = Vec::with_capacity(overlap_targets.len());
    for (target, other_id) in overlap_targets {
        let other_lease_path = path(home, &other_id);
        let (other_state, other_detail) = probe(&other_id);
        overlapping.push(OverlappingLease {
            target,
            target_id: other_id,
            lease_path: other_lease_path,
            state: other_state,
            detail: other_detail,
        });
    }
    if exact_state == ProbeState::Unknown {
        unknown_detail = exact_detail.clone().or(unknown_detail);
    }
    if unknown_detail.is_none()
        && let Some(ov) = overlapping.iter().find(|o| o.state == ProbeState::Unknown)
    {
        unknown_detail = ov.detail.clone().or_else(|| {
            Some(format!(
                "overlapping target {} lease cannot be probed",
                ov.target.display()
            ))
        });
    }
    let has_busy =
        exact_state == ProbeState::Busy || overlapping.iter().any(|o| o.state == ProbeState::Busy);
    let has_free =
        exact_state == ProbeState::Free || overlapping.iter().any(|o| o.state == ProbeState::Free);
    if unknown_detail.is_none()
        && let Some(unmapped) = check_unmapped_active_leases(home, &id, &known_ids)
    {
        unknown_detail = Some(unmapped);
    }

    let has_unknown = exact_state == ProbeState::Unknown
        || unknown_detail.is_some()
        || overlapping.iter().any(|o| o.state == ProbeState::Unknown);

    let (state, detail) = if has_unknown {
        (ProbeState::Unknown, unknown_detail)
    } else if has_busy {
        (ProbeState::Busy, None)
    } else if has_free {
        (ProbeState::Free, None)
    } else {
        (exact_state, exact_detail)
    };

    LeaseProbe {
        requested_path: requested.to_path_buf(),
        resolved_path: Some(resolved),
        target_id: Some(id),
        lease_path: Some(lease_path),
        state,
        exact_state,
        advisory_only: true,
        advisory: ADVISORY_NOTICE.to_owned(),
        overlapping,
        detail,
    }
}
