//! The free-space floor (phase 06): no build starts while its volume is
//! nearly full. Kache's budget can't bound the store while targets live,
//! and the disk filled on 2026-11-10.
//!
//! **Free bytes** are those of the volume holding a path, or its nearest
//! existing ancestor (a target that doesn't exist yet): macOS `statfs`
//! (`f_bavail × f_bsize`), Linux `statvfs` (`f_bavail × f_frsize`); the
//! product saturates instead of overflowing. A path that can't be
//! inspected, or a volume that reports no blocks, gives no reading.
//!
//! **A check at admission time.** The floor reads the free space when a
//! build is admitted, and again just before it starts. It reserves nothing:
//! builds admitted at the same time each see the same free space, and what
//! they write later isn't counted.
//!
//! **The decision** ([`decide`]) compares the effective free space, `free −
//! cold_reserve` for a build expected to be cold, with the floors:
//! `refuse` < `hard` < `soft` (`[floors]`, in GiB).

use std::io;
use std::path::{Path, PathBuf};

use crate::config::Floors;

/// One GiB.
const GIB: u64 = 1 << 30;

/// The largest floor `Config::load` accepts, in GiB (1 PiB).
pub const MAX_FLOOR_GIB: u64 = 1 << 20;

/// What the floor says about a build.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    /// Enough space.
    Admit,
    /// Below `soft`: go on, with a warning.
    Warn,
    /// Below `hard`: wait, holding nothing, until there is space again.
    Wait,
    /// Below `refuse`: refuse (exit 88).
    Refuse,
}

impl Level {
    /// Its name in output and events.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Level::Admit => "admit",
            Level::Warn => "warn",
            Level::Wait => "wait",
            Level::Refuse => "refuse",
        }
    }
}

/// `gib` GiB in bytes, saturating at `u64::MAX`.
#[must_use]
pub fn bytes(gib: u64) -> u64 {
    gib.saturating_mul(GIB)
}

/// The decision for `free` bytes under `floors`; `cold` takes the cold
/// reserve off first (saturating at 0).
#[must_use]
pub fn decide(free: u64, floors: &Floors, cold: bool) -> Level {
    let reserve = if cold {
        bytes(floors.cold_reserve_gib)
    } else {
        0
    };
    let effective = free.saturating_sub(reserve);
    if effective < bytes(floors.refuse_gib) {
        Level::Refuse
    } else if effective < bytes(floors.hard_gib) {
        Level::Wait
    } else if effective < bytes(floors.soft_gib) {
        Level::Warn
    } else {
        Level::Admit
    }
}

/// Why `floors` can't be used, if they can't: `refuse ≤ hard ≤ soft`, and
/// each at most [`MAX_FLOOR_GIB`].
#[must_use]
pub fn invalid(floors: &Floors) -> Option<String> {
    for (name, value) in [
        ("soft_gib", floors.soft_gib),
        ("hard_gib", floors.hard_gib),
        ("refuse_gib", floors.refuse_gib),
        ("cold_reserve_gib", floors.cold_reserve_gib),
    ] {
        if value > MAX_FLOOR_GIB {
            return Some(format!(
                "[floors].{name} must be at most {MAX_FLOOR_GIB} (got {value})"
            ));
        }
    }
    if floors.refuse_gib > floors.hard_gib {
        return Some(format!(
            "[floors].refuse_gib ({}) must not be above hard_gib ({})",
            floors.refuse_gib, floors.hard_gib
        ));
    }
    if floors.hard_gib > floors.soft_gib {
        return Some(format!(
            "[floors].hard_gib ({}) must not be above soft_gib ({})",
            floors.hard_gib, floors.soft_gib
        ));
    }
    None
}

/// `path`, or its nearest ancestor that exists. It climbs only past a
/// component that is missing (`NotFound`): any other failure to inspect one
/// (no access, an I/O error) is an error, never a reading of the volume
/// above it.
///
/// # Errors
///
/// A component of `path` can't be inspected for a reason other than that
/// it doesn't exist.
pub fn existing_ancestor(path: &Path) -> io::Result<PathBuf> {
    let mut at = path;
    loop {
        match std::fs::symlink_metadata(at) {
            Ok(_) => return Ok(at.to_path_buf()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("inspect {}: {error}", at.display()),
                ));
            }
        }
        match at.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => at = parent,
            _ => return Ok(PathBuf::from("/")),
        }
    }
}

/// The variable that injects free bytes in debug builds: a number, or the
/// path of a file that holds one (read at every check, so a test can
/// "free" space while a build waits).
pub const TEST_FREE_ENV: &str = "FERRIC_TEST_FREE_BYTES";

/// The free bytes of the volume holding `path` (or its nearest existing
/// ancestor).
///
/// # Errors
///
/// The volume can't be queried.
pub fn free_bytes(path: &Path) -> io::Result<u64> {
    #[cfg(debug_assertions)]
    if let Some(value) = std::env::var_os(TEST_FREE_ENV) {
        let text = value.to_string_lossy().into_owned();
        let text = match text.parse::<u64>() {
            Ok(_) => text,
            Err(_) => std::fs::read_to_string(&text)?,
        };
        // A file of `PATH BYTES` lines gives each path (by its longest
        // prefix) its own value; else one number for every path.
        let by_path: Vec<(&str, &str)> = text
            .lines()
            .filter_map(|line| line.rsplit_once(' '))
            .collect();
        let value = if by_path.is_empty() {
            text.trim()
        } else {
            by_path
                .iter()
                .filter(|(prefix, _)| path.starts_with(prefix))
                .max_by_key(|(prefix, _)| prefix.len())
                .map(|(_, bytes)| *bytes)
                .unwrap_or("0")
        };
        return value
            .trim()
            .parse::<u64>()
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error));
    }
    volume_free(&existing_ancestor(path)?)
}

#[cfg(target_os = "macos")]
fn volume_free(path: &Path) -> io::Result<u64> {
    use std::os::unix::ffi::OsStrExt as _;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a NUL byte in a path"))?;
    // SAFETY: zeroed is a valid `statfs` to fill.
    let mut info: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: a valid C string and output buffer.
    if unsafe { libc::statfs(c.as_ptr(), &mut info) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if info.f_blocks == 0 {
        return Err(no_blocks());
    }
    Ok(info.f_bavail.saturating_mul(u64::from(info.f_bsize)))
}

#[cfg(target_os = "linux")]
fn volume_free(path: &Path) -> io::Result<u64> {
    use std::os::unix::ffi::OsStrExt as _;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a NUL byte in a path"))?;
    // SAFETY: zeroed is a valid `statvfs` to fill.
    let mut info: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: a valid C string and output buffer.
    if unsafe { libc::statvfs(c.as_ptr(), &mut info) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if info.f_blocks == 0 {
        return Err(no_blocks());
    }
    #[allow(
        clippy::useless_conversion,
        reason = "the field types differ by platform"
    )]
    Ok(u64::from(info.f_bavail).saturating_mul(u64::from(info.f_frsize)))
}

/// A volume that reports no blocks at all (autofs, some FUSE mounts) gives
/// no reading: its free space is unknown, never 0.
#[cfg(any(target_os = "macos", target_os = "linux"))]
fn no_blocks() -> io::Error {
    io::Error::other("the volume reports no blocks")
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn volume_free(_path: &Path) -> io::Result<u64> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "free space is read on macOS and Linux",
    ))
}

/// The lowest free space over `paths` (their volumes), with the path that
/// has it. A volume that can't be read is left out.
///
/// # Errors
///
/// No volume can be queried, or `paths` is empty.
pub fn lowest_free(paths: &[PathBuf]) -> io::Result<(u64, PathBuf)> {
    // A volume that can't be read doesn't hide one that can: the lowest of
    // those read counts. Only when none can be read is the space unknown.
    let mut lowest: Option<(u64, PathBuf)> = None;
    let mut failure = None;
    for path in paths {
        match free_bytes(path) {
            Ok(free) => {
                if lowest.as_ref().is_none_or(|(least, _)| free < *least) {
                    lowest = Some((free, path.clone()));
                }
            }
            Err(error) => failure = Some(error),
        }
    }
    lowest.ok_or_else(|| failure.unwrap_or_else(|| io::Error::other("no path to measure")))
}

/// Whether `FERRIC_SPACE_FLOORS=off` turns the floor off (emergencies).
#[must_use]
pub fn overridden() -> bool {
    std::env::var_os("FERRIC_SPACE_FLOORS").is_some_and(|v| v == "off")
}
