//! Machine-wide slot pools: at most `capacity` holders per pool.
//!
//! A pool is a directory with:
//! - `capacity` (decimal text, authoritative) and `high_water` (the largest
//!   capacity it ever had);
//! - `format` (`2`);
//! - the files `slot-0` … `slot-<high_water − 1>`;
//! - `nest/` (claims of nested builds), `waiting/` (waiter records);
//! - `ledger.lock`, the pool's ledger (below).
//!
//! A slot is held with an exclusive `flock` (`File::try_lock`) on its
//! file; the kernel drops it when the last descriptor closes, so a holder
//! that dies frees its slot at once. Slot files are **never deleted**:
//! shrinking leaves higher indices in place (their holders drain), so a
//! slot's inode never changes while anyone may hold it.
//!
//! **The ledger.** Every change of pool state happens in one exclusive
//! section on `ledger.lock` ([`Ledger`]): taking a slot and publishing its
//! owner, deciding nesting and publishing a claim, removing stale claims,
//! publishing a build's child and holder, and resizing. Readers that only
//! report (`ferric slots`) take it shared. Sections are short and never
//! block: only try-locks inside, no output, no IPC, no spawning, a fresh
//! close-on-exec fd each time, an explicit unlock, job-control stops
//! blocked, and a bounded wait that names the holder when it expires.
//!
//! **Records** ([`Entry`]) are fixed-size (4 KiB), checksummed and written
//! with a single `pwrite`, so a crash can't leave a silently empty or torn
//! record: a bad one reads as *unknown*.
//!
//! **Nested builds.** A heavy cargo started under a held slot (a build
//! script, a test running cargo) runs under that slot instead of taking
//! another: one of its ancestors is a record's owner shim or build child
//! (pid and start time), and that record's holder is alive and is who the
//! record says. It **claims** the slot first, crash-safely and before
//! exec: an exclusively locked record in `nest/`, kept by its holder until
//! its build child is gone, which carries the lender's ownership
//! generation. A slot with a live claim is not free, so a nested build that
//! outlives the build that lent it the slot keeps the slot occupied.
//! Claims per slot are capped (`[shim] max_nested`). A claim can itself
//! lend (depth 2): it is accepted while it is live.
//!
//! **Fail closed.** A held record ferric can't read, or one that names an
//! ancestor of this process but whose holder can't be verified, is
//! *unknown*: an unknown result may take a free slot (an extra slot is
//! safe) but never waits for one (it could be our own ancestor's).
//!
//! **Threat model:** accidental, stale and misnamed state (crashes, pid
//! reuse, upgrades, mixed versions, torn writes, races), not a malicious
//! process of the same user.
//!
//! Ported from fleet's build slots (`fleet-proc/src/build_slots.rs`), minus its slot
//! file removal on resize.

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fs::{File, TryLockError};
use std::io::{self, Read};
use std::os::unix::fs::FileExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::fsat::Dir;
use crate::home::Pool;
use crate::lease::ProbeState;

/// The default pool format.
pub const FORMAT: &str = "2";
const CHECK_SLOT: usize = 3;
const READ_ONLY_MAX_SLOTS: usize = 1024;
const READ_ONLY_MAX_DIR_ENTRIES: u64 = 2048;

/// The size of a record on disk.
const RECORD: usize = 4096;
/// A record's magic.
const MAGIC: &[u8; 8] = b"FERRICR2";
/// Magic (8) + payload length (4) + checksum (8).
const HEADER: usize = 20;

/// What a holder or a waiter is running.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Entry {
    /// The shim's pid.
    pub pid: u32,
    /// Unix seconds when it started holding (or waiting).
    pub since: u64,
    /// Its working directory (truncated to fit a record).
    pub cwd: String,
    /// The cargo subcommand (`build`, `test`, ...). Never the full argv.
    pub command: String,
    /// The pool name.
    pub pool: String,
    /// The shim's start time (see `procinfo::start_time`).
    #[serde(default)]
    pub start: u64,
    /// The build child the slot is held for (0 until published). It stays
    /// an ancestor of everything the build starts even if the shim dies,
    /// and exec keeps its pid and start time.
    #[serde(default)]
    pub child_pid: u32,
    /// That child's start time (0 until published).
    #[serde(default)]
    pub child_start: u64,
    /// The slot's ownership generation: fresh for each owner; a claim
    /// carries its lender's.
    #[serde(default)]
    pub generation: u64,
    /// The holder keeping the locks (0 until published).
    #[serde(default)]
    pub holder: HolderId,
}

/// Who a holder is, recorded when it is published, so verification never
/// depends on the ferric binary installed now (an upgrade replaces it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct HolderId {
    /// Its pid (0: not published).
    pub pid: u32,
    /// Its start time.
    pub start: u64,
    /// macOS: its unique process id.
    pub uniq: u64,
    /// The (device, inode) of the executable it runs, as read from the
    /// running process.
    pub exe: (u64, u64),
}

impl HolderId {
    /// The identity of the running process `pid`.
    ///
    /// # Errors
    ///
    /// The process can't be inspected, or (off macOS, where verification
    /// compares it) its executable can't be read: a record published then
    /// could never be verified, so every nested build under it would fail
    /// closed. Failing here, at publication, says why at once.
    pub fn of(pid: i32) -> io::Result<HolderId> {
        let id = crate::procinfo::ident(pid)?.ok_or_else(|| {
            io::Error::new(io::ErrorKind::NotFound, format!("holder {pid} is gone"))
        })?;
        let exe = crate::procinfo::exe_id(pid).filter(|_| !crate::fault::active("holder-exe"));
        let exe = if cfg!(target_os = "macos") {
            exe.unwrap_or((0, 0))
        } else {
            exe.ok_or_else(|| {
                io::Error::other(format!("the holder {pid}'s executable can't be read"))
            })?
        };
        Ok(HolderId {
            pid: u32::try_from(pid).unwrap_or(0),
            start: id.start,
            uniq: id.uniq,
            exe,
        })
    }

    /// Whether this holder is alive and still the process it was published
    /// as: same start time (and on macOS unique id, plus the holder's argv0),
    /// and on Linux the same executable inode (`/proc/<pid>/exe` names the
    /// running image even after an upgrade replaced the file).
    ///
    /// # Errors
    ///
    /// Why it isn't (gone, another process, can't be inspected).
    pub fn verify(&self) -> Result<(), String> {
        let Ok(pid) = i32::try_from(self.pid) else {
            return Err("its holder isn't recorded".to_owned());
        };
        if pid <= 0 {
            return Err("its holder isn't recorded yet".to_owned());
        }
        if crate::fault::active("holder-verify") {
            return Err(format!("its holder {pid} can't be inspected: injected"));
        }
        match crate::procinfo::status(pid, self.start) {
            crate::procinfo::Status::Running => {}
            crate::procinfo::Status::Error(error) => {
                return Err(format!("its holder {pid} can't be inspected: {error}"));
            }
            _ => return Err(format!("its holder {pid} is gone")),
        }
        #[cfg(target_os = "macos")]
        {
            let same = crate::procinfo::ident(pid)
                .ok()
                .flatten()
                .is_some_and(|now| now.uniq == self.uniq);
            let argv0 = crate::procinfo::argv(pid)
                .and_then(|argv| argv.into_iter().next())
                .is_some_and(|arg| arg == crate::holder::HOLDER_ARGV0);
            if !same || !argv0 {
                return Err(format!("process {pid} isn't the recorded holder"));
            }
        }
        #[cfg(not(target_os = "macos"))]
        {
            if crate::procinfo::exe_id(pid) != Some(self.exe) {
                return Err(format!("process {pid} doesn't run the recorded holder"));
            }
        }
        Ok(())
    }
}

impl Entry {
    /// An entry for this process.
    #[must_use]
    pub fn current(pool: &str, command: &str) -> Entry {
        Entry {
            pid: std::process::id(),
            since: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_or(0, |duration| duration.as_secs()),
            cwd: std::env::current_dir()
                .map(|path| path.display().to_string())
                .unwrap_or_default(),
            command: command.to_owned(),
            pool: pool.to_owned(),
            start: i32::try_from(std::process::id())
                .ok()
                .and_then(crate::procinfo::start_time)
                .unwrap_or(0),
            ..Entry::default()
        }
    }
}

/// One held slot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Held {
    /// Slot index.
    pub slot: usize,
    /// Who holds it, whenever its record decodes (also after the shim that
    /// wrote it died: its holder keeps the slot until the build ends).
    #[serde(flatten)]
    pub entry: Option<Entry>,
    /// The index is at or above the current capacity (it drains).
    pub draining: bool,
    /// Whether the recorded shim still runs.
    #[serde(default)]
    pub shim: Life,
    /// Whether the recorded build child still runs (`None`: no child
    /// recorded yet).
    #[serde(default)]
    pub build: Option<Life>,
    /// The recorded holder verifies as itself (`None`: none recorded).
    #[serde(default)]
    pub holder_verified: Option<bool>,
}

/// What [`usage`] found in one pool.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// The pool name (the directory's file name).
    pub pool: String,
    /// Its capacity.
    pub capacity: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_slot: Option<usize>,
    /// Held slots, by index.
    pub held: Vec<Held>,
    /// Live claims of nested builds, by slot.
    #[serde(default)]
    pub claims: Vec<(usize, Entry)>,
    /// Waiters, oldest first.
    pub waiting: Vec<Entry>,
}

// ---------------------------------------------------------------------------
// Records.

/// A record as read from disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decoded {
    /// Never written (a free slot that never had an owner).
    Empty,
    /// A record written before the ledger existed (an older ferric): the
    /// pids it names (`pid`, and `child_pid` if present), or `None` when it
    /// can't be parsed.
    Legacy(Option<Vec<u32>>),
    /// A bad magic, length or checksum, or unparseable content.
    Torn,
    /// A good record.
    Valid(Entry),
}

fn checksum(bytes: &[u8]) -> u64 {
    // FNV-1a, 64 bit.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}

/// `text` cut to at most `max` bytes (on a char boundary), marked with `…`
/// when cut.
fn clamp(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut cut = max.saturating_sub('…'.len_utf8());
    while !text.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…", &text[..cut])
}

fn encode(entry: &Entry) -> io::Result<Vec<u8>> {
    // The free-text fields are bounded up front, then harder if JSON
    // escaping still overflows, then it's an error. Never a loop: this runs
    // inside a ledger section.
    let mut entry = entry.clone();
    entry.cwd = clamp(&entry.cwd, 1024);
    entry.command = clamp(&entry.command, 256);
    entry.pool = clamp(&entry.pool, 64);
    let mut payload = serde_json::to_vec(&entry).map_err(io::Error::other)?;
    if HEADER + payload.len() > RECORD {
        entry.cwd = clamp(&entry.cwd, 64);
        entry.command = clamp(&entry.command, 64);
        payload = serde_json::to_vec(&entry).map_err(io::Error::other)?;
    }
    if HEADER + payload.len() > RECORD {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "record too large",
        ));
    }
    let mut record = vec![0u8; RECORD];
    record[..8].copy_from_slice(MAGIC);
    let length = u32::try_from(payload.len()).map_err(io::Error::other)?;
    record[8..12].copy_from_slice(&length.to_le_bytes());
    record[12..20].copy_from_slice(&checksum(&payload).to_le_bytes());
    record[HEADER..HEADER + payload.len()].copy_from_slice(&payload);
    Ok(record)
}

/// Decodes a record from its first bytes.
#[must_use]
pub fn decode(bytes: &[u8]) -> Decoded {
    if bytes.iter().all(|&b| b == 0) {
        return Decoded::Empty;
    }
    if bytes.first() == Some(&b'{') {
        return Decoded::Legacy(legacy_pids(bytes));
    }
    if bytes.len() < HEADER || &bytes[..8] != MAGIC {
        return Decoded::Torn;
    }
    let Ok(length) = <[u8; 4]>::try_from(&bytes[8..12]).map(u32::from_le_bytes) else {
        return Decoded::Torn;
    };
    let Ok(length) = usize::try_from(length) else {
        return Decoded::Torn;
    };
    let Some(payload) = bytes.get(HEADER..HEADER + length) else {
        return Decoded::Torn;
    };
    let Ok(stored) = <[u8; 8]>::try_from(&bytes[12..20]).map(u64::from_le_bytes) else {
        return Decoded::Torn;
    };
    if checksum(payload) != stored {
        return Decoded::Torn;
    }
    serde_json::from_slice(payload).map_or(Decoded::Torn, Decoded::Valid)
}

/// The pids an older ferric's JSON record names: `pid`, and `child_pid`
/// when present and non-zero. Trailing bytes after the JSON are ignored.
fn legacy_pids(bytes: &[u8]) -> Option<Vec<u32>> {
    let value = serde_json::Deserializer::from_slice(bytes)
        .into_iter::<serde_json::Value>()
        .next()?
        .ok()?;
    let pid = |name: &str| {
        value
            .get(name)
            .and_then(serde_json::Value::as_u64)
            .and_then(|p| u32::try_from(p).ok())
            .filter(|p| *p != 0)
    };
    let mut pids = vec![pid("pid")?];
    pids.extend(pid("child_pid"));
    Some(pids)
}

/// Writes `entry` into `file` with one `pwrite` at offset 0, never
/// truncating: a crash can't leave an empty record, and a torn one fails its
/// checksum.
///
/// # Errors
///
/// The record is too large, or the write failed or was short.
pub fn write_record(file: &File, entry: &Entry) -> io::Result<()> {
    if crate::fault::active("record-write") {
        // A torn write, as a crash mid-write could leave.
        file.write_at(b"FERRICR2\xff\xff", 0)?;
        return Err(io::Error::other("injected torn record write"));
    }
    let record = encode(entry)?;
    let written = file.write_at(&record, 0)?;
    if written == record.len() {
        Ok(())
    } else {
        Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "short record write",
        ))
    }
}

/// Reads the record in `file`.
#[must_use]
pub fn read_record(file: &File) -> Decoded {
    let mut bytes = vec![0u8; RECORD];
    let mut got = 0;
    while got < RECORD {
        match file.read_at(&mut bytes[got..], u64::try_from(got).unwrap_or(0)) {
            Ok(0) => break,
            Ok(n) => got += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return Decoded::Torn,
        }
    }
    bytes.truncate(got);
    decode(&bytes)
}

// ---------------------------------------------------------------------------
// The ledger.

/// How long a section waits for the ledger before it fails closed.
fn ledger_wait() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var_os("FERRIC_TEST_LEDGER_WAIT_MS")
        .and_then(|v| v.to_str().and_then(|v| v.parse::<u64>().ok()))
    {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(10)
}

/// A held section of a pool's ledger (`ledger.lock`). Unlocked explicitly
/// when dropped; job-control stops stay blocked while it is held.
#[derive(Debug)]
pub struct Ledger {
    file: File,
    mask: libc::sigset_t,
}

impl Ledger {
    /// Takes `dir`'s ledger exclusively (to change pool state).
    ///
    /// # Errors
    ///
    /// The ledger can't be opened, or another process held it for longer
    /// than the bounded wait (the error names it).
    pub fn exclusive(dir: &Path) -> io::Result<Ledger> {
        Self::take(dir, true)
    }

    /// Takes `dir`'s ledger shared (to report pool state).
    ///
    /// # Errors
    ///
    /// As [`Ledger::exclusive`].
    pub fn shared(dir: &Path) -> io::Result<Ledger> {
        Self::take(dir, false)
    }

    /// Takes `dir`'s ledger shared, waiting no longer than `wait` (nor the
    /// usual bound); at least one attempt is made.
    ///
    /// # Errors
    ///
    /// As [`Ledger::shared`]; `WouldBlock` when `wait` ran out.
    pub fn shared_within(dir: &Path, wait: Duration) -> io::Result<Ledger> {
        Self::take_within(dir, false, wait)
    }

    /// Takes `dir`'s ledger exclusively, waiting no longer than `wait` (nor
    /// the usual bound); at least one attempt is made.
    ///
    /// # Errors
    ///
    /// As [`Ledger::exclusive`]; `WouldBlock` when `wait` ran out.
    pub fn exclusive_within(dir: &Path, wait: Duration) -> io::Result<Ledger> {
        Self::take_within(dir, true, wait)
    }

    fn take(dir: &Path, exclusive: bool) -> io::Result<Ledger> {
        Self::take_within(dir, exclusive, ledger_wait())
    }

    fn take_within(dir: &Path, exclusive: bool, wait: Duration) -> io::Result<Ledger> {
        let wait = wait.min(ledger_wait());
        let pool = pool(dir)?;
        let file = pool.open_file(OsStr::new("ledger.lock"), libc::O_RDWR | libc::O_CREAT)?;
        let mask = block_job_control()?;
        crate::fault::trace(if exclusive {
            "ledger.waiting"
        } else {
            "ledger.waiting-shared"
        });
        let deadline = Instant::now() + wait;
        loop {
            let attempt = if exclusive {
                file.try_lock()
            } else {
                file.try_lock_shared()
            };
            match attempt {
                Ok(()) => break,
                Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(TryLockError::WouldBlock) => {
                    restore_mask(&mask);
                    let owner = pool
                        .read_text(OsStr::new("ledger.owner"))
                        .ok()
                        .flatten()
                        .unwrap_or_default()
                        .trim()
                        .to_owned();
                    return Err(io::Error::new(
                        io::ErrorKind::WouldBlock,
                        format!(
                            "the ledger of {} has been held for over {:?} by process {owner}",
                            dir.display(),
                            wait
                        ),
                    ));
                }
                Err(TryLockError::Error(error)) => {
                    restore_mask(&mask);
                    return Err(error);
                }
            }
        }
        if exclusive {
            // Temporary files in the pool root are only made inside an
            // exclusive section: any seen now was left by a crash.
            remove_stale_temps_in(&pool);
            let me = std::process::id();
            let start = i32::try_from(me)
                .ok()
                .and_then(crate::procinfo::start_time)
                .unwrap_or(0);
            // A new file renamed into place: never written in place, so a
            // hard link planted there can't carry the write elsewhere.
            let _ = pool.write_atomic(
                OsStr::new("ledger.owner"),
                format!("{me} (start {start})").as_bytes(),
                false,
            );
        }
        crate::fault::trace(if exclusive {
            "ledger.acquired"
        } else {
            "ledger.acquired-shared"
        });
        if exclusive {
            crate::fault::pause("ledger.acquired");
        }
        Ok(Ledger { file, mask })
    }
}

impl Drop for Ledger {
    fn drop(&mut self) {
        let _ = self.file.unlock();
        crate::fault::trace("ledger.released");
        restore_mask(&self.mask);
    }
}

/// Restores the thread's signal mask on drop after [`block_job_control_guard`].
pub(crate) struct JobControlMask(libc::sigset_t);

impl Drop for JobControlMask {
    fn drop(&mut self) {
        restore_mask(&self.0);
    }
}

/// Blocks SIGTSTP, SIGTTIN and SIGTTOU in this thread until the guard drops.
pub(crate) fn block_job_control_guard() -> io::Result<JobControlMask> {
    block_job_control().map(JobControlMask)
}

/// Blocks SIGTSTP, SIGTTIN and SIGTTOU in this thread: a process stopped
/// inside a ledger section would stall the pool for the whole machine.
fn block_job_control() -> io::Result<libc::sigset_t> {
    // SAFETY: both sets are initialized before use.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for sig in [libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU] {
            libc::sigaddset(&mut set, sig);
        }
        let mut old: libc::sigset_t = std::mem::zeroed();
        let rc = libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut old);
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
        Ok(old)
    }
}

fn restore_mask(old: &libc::sigset_t) {
    // SAFETY: `old` came from pthread_sigmask.
    unsafe {
        libc::pthread_sigmask(libc::SIG_SETMASK, old, std::ptr::null_mut());
    }
}

// ---------------------------------------------------------------------------
// Pool layout.

/// Refuses pool directories on filesystems where `flock` doesn't hold: NFS
/// (Linux emulates it as per-process POSIX locks, so a holder's inherited
/// fds carry no lock), SMB/CIFS, AFP, WebDAV, FUSE (virtiofs included), 9P,
/// AFS, Lustre and CephFS.
///
/// # Errors
///
/// The filesystem is one of those (`Unsupported`), or `statfs` failed.
pub fn check_filesystem(dir: &Path) -> io::Result<()> {
    use std::os::unix::ffi::OsStrExt as _;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes())
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
    // SAFETY: an all-zero statfs is a valid output buffer.
    let mut info: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: path is a valid C string and info a valid output.
    if unsafe { libc::statfs(path.as_ptr(), &mut info) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let refused = refused_filesystem(&info);
    match refused {
        Some(kind) => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "{} is on {kind}, where file locks don't hold across processes; put FERRIC_HOME on a local filesystem",
                dir.display()
            ),
        )),
        None => Ok(()),
    }
}

#[cfg(target_os = "macos")]
fn refused_filesystem(info: &libc::statfs) -> Option<String> {
    let name: Vec<u8> = info
        .f_fstypename
        .iter()
        .take_while(|&&c| c != 0)
        .map(|&c| c.to_ne_bytes()[0])
        .collect();
    let name = String::from_utf8_lossy(&name).into_owned();
    filesystem_refused_by_name(&name).then_some(name)
}

#[cfg(target_os = "linux")]
fn refused_filesystem(info: &libc::statfs) -> Option<String> {
    #[allow(clippy::cast_sign_loss, reason = "f_type is a magic number")]
    let magic = info.f_type as u64;
    filesystem_refused_by_magic(magic).map(str::to_owned)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn refused_filesystem(_info: &libc::statfs) -> Option<String> {
    None
}

/// Whether a macOS filesystem type name is one ferric refuses for pools.
#[must_use]
pub fn filesystem_refused_by_name(name: &str) -> bool {
    matches!(
        name,
        "nfs"
            | "smbfs"
            | "afpfs"
            | "webdav"
            | "cifs"
            | "ftp"
            | "macfuse"
            | "osxfuse"
            | "fusefs"
            | "afs"
    ) || name.starts_with("fuse")
}

/// Whether a Linux `statfs` magic is one ferric refuses for pools, by name.
#[must_use]
pub fn filesystem_refused_by_magic(magic: u64) -> Option<&'static str> {
    match magic {
        0x6969 => Some("NFS"),
        0x517b => Some("SMB"),
        0xff53_4d42 => Some("CIFS"),
        0xfe53_4d42 => Some("SMB2"),
        // virtiofs reports the FUSE magic.
        0x6573_5546 => Some("FUSE"),
        0x0102_1997 => Some("9P"),
        0x5346_414f | 0x6b41_4653 => Some("AFS"),
        0x0bd0_0bd0 => Some("Lustre"),
        0x00c3_6400 => Some("CephFS"),
        _ => None,
    }
}

fn slot_path(dir: &Path, slot: usize) -> PathBuf {
    dir.join(slot_name(slot))
}

fn slot_name(slot: usize) -> std::ffi::OsString {
    std::ffi::OsString::from(format!("slot-{slot}"))
}

/// The pool directory `dir`, opened as shared state: never
/// through a symlink, a directory of this user, and every entry in it
/// reached through this descriptor (see [`crate::fsat::Dir::pool_child`]).
/// Its parent is trusted: only a pool directory itself may ever be granted
/// to a sandbox, never `slots/` or `FERRIC_HOME`.
fn pool(dir: &Path) -> io::Result<Dir> {
    let (parent, name) = Dir::open_parent(dir)?;
    parent.pool_child(name)
}

/// The pool's subdirectory `name` (`nest`, `waiting`); `Ok(None)` when it
/// doesn't exist.
fn sub(pool: &Dir, name: &str) -> io::Result<Option<Dir>> {
    match pool.pool_child(OsStr::new(name)) {
        Ok(dir) => Ok(Some(dir)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// The index of a canonical slot file name (`slot-3`, never `slot-03` or
/// `slot-+3`).
fn canonical_slot(name: &str) -> Option<usize> {
    let number = name.strip_prefix("slot-")?;
    let slot = number.parse::<usize>().ok()?;
    (slot.to_string() == number).then_some(slot)
}

/// A canonical claim name: `<slot>-<pid>-<generation>`.
fn canonical_claim(name: &str) -> Option<(usize, u32, u64)> {
    let mut parts = name.split('-');
    let slot = parts.next()?;
    let pid = parts.next()?;
    let generation = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let parsed = (
        slot.parse::<usize>().ok()?,
        pid.parse::<u32>().ok()?,
        generation.parse::<u64>().ok()?,
    );
    (format!("{}-{}-{}", parsed.0, parsed.1, parsed.2) == name).then_some(parsed)
}

/// Creates `dir`, `waiting/`, `nest/` and any missing `slot-<i>` for
/// `i < capacity`, then, under the pool's ledger, writes `high_water` (never
/// below a draining, held index) and then `capacity`, and the format marker.
/// Never deletes a slot file.
///
/// # Errors
///
/// The directory or files cannot be created, or the ledger can't be taken.
pub fn ensure_pool(dir: &Path, capacity: usize) -> io::Result<()> {
    resize(dir, capacity)
}

pub(crate) fn enable_check_slot(home: &crate::home::Home) -> io::Result<()> {
    for kind in Pool::ALL {
        if kind == Pool::Build {
            crate::lease::open_census_parent(home.root())?;
            let slots = crate::lease::open_census_parent(&home.slots_dir())?;
            require_idle_waiters(&slots.pool_child(OsStr::new("space"))?)?;
        }
        let dir = home.pool_dir(kind);
        let pool = pool(&dir)?;
        check_filesystem(&dir)?;
        crate::fault::pause("enable.before-ledger");
        let _ledger = existing_ledger(&pool, true)?;
        crate::fault::pause("enable.before-validation");
        require_idle_pool(&pool, kind)?;
        if kind == Pool::Build {
            pool.write_atomic(OsStr::new("format"), b"3", true)?;
            for slot in 0..=CHECK_SLOT {
                pool.open_file(&slot_name(slot), libc::O_RDWR | libc::O_CREAT)?;
            }
            write_capacity(&pool, CHECK_SLOT + 1, CHECK_SLOT + 1)?;
        }
    }
    Ok(())
}

fn canonical_pid(text: &str) -> bool {
    text.parse::<u32>()
        .is_ok_and(|pid| pid > 0 && pid.to_string() == text)
}

fn canonical_temp(text: &str) -> bool {
    let Some((pid, suffix)) = text
        .strip_prefix(".tmp.")
        .and_then(|name| name.split_once('.'))
    else {
        return false;
    };
    canonical_pid(pid)
        && suffix.len() == 16
        && suffix
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn require_unlocked(dir: &Dir, name: &OsStr) -> io::Result<()> {
    let file = dir.open_file(name, libc::O_RDWR)?;
    if !try_probe(&file, true)? {
        return Err(io::Error::other("drain all pools and wait queues first"));
    }
    file.unlock()
}

fn require_idle_waiters(pool: &Dir) -> io::Result<()> {
    let waiting = pool.pool_child(OsStr::new("waiting"))?;
    let (entries, overflow) = waiting.entries_limited(READ_ONLY_MAX_DIR_ENTRIES)?;
    if overflow {
        return Err(io::Error::other("too many waiter files"));
    }
    for (name, _) in entries {
        if !name
            .to_str()
            .is_some_and(|text| canonical_pid(text) || canonical_temp(text))
        {
            return Err(io::Error::other("unknown waiter file"));
        }
        require_unlocked(&waiting, &name)?;
    }
    Ok(())
}

fn require_idle_pool(pool: &Dir, kind: Pool) -> io::Result<()> {
    let (max_format, max_capacity) = match kind {
        Pool::Build => (3, CHECK_SLOT + 1),
        Pool::Cold | Pool::Seed => (2, READ_ONLY_MAX_SLOTS),
    };
    let invalid = || {
        io::Error::other(format!(
            "need an idle {kind:?} pool of 1 to {max_capacity} slots"
        ))
    };
    let number = |name: &str| {
        let file = pool.open_file(OsStr::new(name), libc::O_RDONLY)?;
        let mut text = String::new();
        file.take(33).read_to_string(&mut text)?;
        if text.len() > 32 {
            return Err(invalid());
        }
        text.trim().parse::<usize>().map_err(|_| invalid())
    };
    let format = number("format")?;
    let capacity = number("capacity")?;
    let high = number("high_water")?;
    if !(2..=max_format).contains(&format)
        || !(1..=max_capacity).contains(&capacity)
        || !(capacity..=READ_ONLY_MAX_SLOTS).contains(&high)
    {
        return Err(invalid());
    }
    let mut present = 0;
    let nest = pool.pool_child(OsStr::new("nest"))?;
    for (area, dir) in [("pool", pool), ("nest", &nest)] {
        let (entries, overflow) = dir.entries_limited(READ_ONLY_MAX_DIR_ENTRIES)?;
        if overflow {
            return Err(invalid());
        }
        let count = entries.len();
        let mut missing = [true; CHECK_SLOT + 1];
        for (name, _) in entries {
            let text = name.to_str().ok_or_else(invalid)?;
            match (area, text) {
                ("pool", "format" | "capacity" | "high_water" | "nest" | "waiting")
                | ("pool", "ledger.lock" | "ledger.owner") => continue,
                ("pool", _) if canonical_temp(text) => {}
                ("pool", _) => {
                    let slot = canonical_slot(text)
                        .filter(|slot| *slot < READ_ONLY_MAX_SLOTS)
                        .ok_or_else(invalid)?;
                    present += usize::from(slot < high);
                    if slot <= CHECK_SLOT {
                        missing[slot] = false;
                    }
                }
                ("nest", _)
                    if canonical_claim(text)
                        .is_some_and(|(slot, _, _)| slot < READ_ONLY_MAX_SLOTS) => {}
                _ => return Err(invalid()),
            }
            require_unlocked(dir, &name)?;
        }
        if kind == Pool::Build && area == "pool" {
            let added = missing.into_iter().filter(|&absent| absent).count();
            if (count + added) as u64 > READ_ONLY_MAX_DIR_ENTRIES {
                return Err(invalid());
            }
        }
    }
    if present != high {
        return Err(invalid());
    }
    require_idle_waiters(pool)
}

fn resize(dir: &Path, capacity: usize) -> io::Result<()> {
    // Only the pool's own directories: its parent must already exist, so a
    // stray `FERRIC_HOME` never gets created along with its ancestors.
    let (parent, name) = Dir::open_parent(dir)?;
    let pool = parent.make_pool_child(name)?;
    // Setup and resize refuse the same filesystems admission does.
    check_filesystem(dir)?;
    let _ledger = Ledger::exclusive(dir)?;
    let reserved = check_format(dir)?.is_some();
    if reserved && capacity > CHECK_SLOT + 1 {
        return Err(io::Error::other(
            "the check pool supports at most four slots",
        ));
    }
    pool.make_pool_child(OsStr::new("waiting"))?;
    pool.make_pool_child(OsStr::new("nest"))?;
    // Opened for writing: a slot file with other links (a hard link to a
    // file elsewhere) is refused.
    for slot in 0..capacity {
        pool.open_file(&slot_name(slot), libc::O_RDWR | libc::O_CREAT)?;
    }
    let old = high_water(dir);
    // Lower the mark only when every index at or above the new capacity is
    // free and unclaimed; otherwise those holders still drain.
    let live = live_claims(dir)?;
    let mut high = if reserved { CHECK_SLOT + 1 } else { capacity };
    for slot in capacity..old.max(capacity) {
        let busy = match pool.open_existing(&slot_name(slot), false)? {
            Some(file) => !try_probe(&file, false)? || live.get(&slot).is_some_and(|n| *n > 0),
            None => false,
        };
        if busy {
            high = old;
            break;
        }
    }
    write_capacity(&pool, high.max(capacity), capacity)?;
    if !reserved {
        pool.write_atomic(OsStr::new("format"), FORMAT.as_bytes(), false)?;
    }
    Ok(())
}

fn supported(dir: &Path) -> u32 {
    if dir.ends_with("build") { 3 } else { 2 }
}

/// Refuses unsupported pool formats: a different version of
/// ferric's records and rules may differ, so this one must not admit into
/// it, nor rewrite it. No marker (a pool from before the ledger, whose
/// records are recognized by their content) is fine.
///
/// # Errors
///
/// The marker is newer or unreadable (`Unsupported`/`InvalidData`).
pub(crate) fn check_format(dir: &Path) -> io::Result<Option<usize>> {
    let Some(text) = pool(dir)?.read_text(OsStr::new("format"))? else {
        return Ok(None);
    };
    let found = text.trim().parse::<u32>().map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{}'s format marker can't be read", dir.display()),
        )
    })?;
    let ours = supported(dir);
    if found > ours {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "{} was set up by a newer ferric (pool format {found}; this ferric reads {ours}): upgrade ferric",
                dir.display()
            ),
        ));
    }
    Ok((found == 3).then_some(CHECK_SLOT))
}

fn write_capacity(pool: &Dir, high: usize, capacity: usize) -> io::Result<()> {
    pool.write_atomic(OsStr::new("high_water"), high.to_string().as_bytes(), false)?;
    crate::fault::pause("resize.between-highwater-and-capacity");
    pool.write_atomic(
        OsStr::new("capacity"),
        capacity.to_string().as_bytes(),
        false,
    )
}

/// The pool's capacity, read from `dir/capacity`.
///
/// # Errors
///
/// The file is missing or malformed.
pub fn capacity(dir: &Path) -> io::Result<usize> {
    let text = pool(dir)?
        .read_text(OsStr::new("capacity"))?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "the pool has no capacity file"))?;
    text.trim()
        .parse::<usize>()
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

/// The bound of the slot indices ferric reads: the recorded high-water
/// mark, or for a pool made before it existed, the larger of the capacity
/// and the highest canonical slot file's index + 1. Indices at or above it
/// were never made by ferric, so a locked `slot-99999` lends nothing.
#[must_use]
pub fn high_water(dir: &Path) -> usize {
    let capacity = capacity(dir).unwrap_or(0);
    let Ok(pool) = pool(dir) else {
        return capacity;
    };
    if let Some(recorded) = pool
        .read_text(OsStr::new("high_water"))
        .ok()
        .flatten()
        .and_then(|text| text.trim().parse::<usize>().ok())
    {
        return recorded.max(capacity);
    }
    let highest = pool
        .names()
        .unwrap_or_default()
        .iter()
        .filter_map(|name| canonical_slot(name.to_str()?))
        .map(|slot| slot + 1)
        .max()
        .unwrap_or(0);
    capacity.max(highest)
}

/// Live claims per slot, removing stale ones (and temporary files a crash
/// left: claims are only published inside an exclusive section, so none is
/// in progress now). Call it only with the ledger held exclusively.
fn live_claims(dir: &Path) -> io::Result<BTreeMap<usize, usize>> {
    let nest = sub(&pool(dir)?, "nest")?;
    if let Some(nest) = &nest {
        remove_stale_temps_in(nest);
    }
    let mut counts = BTreeMap::new();
    for (slot, _, name, live) in scan_claims(dir, true)? {
        if live {
            *counts.entry(slot).or_insert(0) += 1;
        } else if let Some(nest) = &nest {
            let _ = nest.unlink(&name);
        }
    }
    Ok(counts)
}

/// Removes `.tmp.*` files in `nest`. Only with the ledger held exclusively:
/// a claim is published inside such a section, so any temporary file seen in
/// another one was left by a crash.
#[cfg(test)]
fn remove_stale_temps(nest: &Path) {
    if let Ok(nest) = pool(nest) {
        remove_stale_temps_in(&nest);
    }
}

fn remove_stale_temps_in(dir: &Dir) {
    for (name, inode) in dir.entries().unwrap_or_default() {
        if !name.to_str().is_some_and(|text| text.starts_with(".tmp.")) {
            continue;
        }
        crate::fault::pause("slots.temp-listed");
        let Ok(Some(listed)) = dir.stat(&name) else {
            continue;
        };
        if !listed.is_file || listed.ids.1 != inode {
            continue;
        }
        crate::fault::pause("slots.temp-checked");
        let Ok(file) = dir.open_file(&name, libc::O_RDWR) else {
            continue;
        };
        let Ok(opened) = crate::fsat::file_stat(&file) else {
            continue;
        };
        if opened.ids != listed.ids {
            continue;
        }
        crate::fault::pause("slots.temp-opened");
        if let Ok(Some(current)) = dir.stat(&name)
            && current.is_file
            && current.ids == opened.ids
        {
            let _ = dir.unlink(&name);
            continue;
        }
        #[cfg(debug_assertions)]
        if crate::fault::active("temp-check-open") {
            use std::os::unix::fs::MetadataExt as _;
            if file
                .metadata()
                .is_ok_and(|meta| meta.nlink() == 0 && (meta.dev(), meta.ino()) == opened.ids)
            {
                crate::fault::trace("slots.temp-held");
            }
        }
    }
}

/// The canonical claims in `dir/nest`: (slot, record, path, live). With
/// `exclusive`, probes take the claim lock exclusively (the caller holds the
/// ledger exclusively); otherwise shared, and nothing is removed.
fn scan_claims(
    dir: &Path,
    exclusive: bool,
) -> io::Result<Vec<(usize, Decoded, std::ffi::OsString, bool)>> {
    let bound = high_water(dir);
    let Some(nest) = sub(&pool(dir)?, "nest")? else {
        return Ok(Vec::new());
    };
    let mut claims = Vec::new();
    for name in nest.names()? {
        let Some((slot, _, _)) = name
            .to_str()
            .and_then(canonical_claim)
            .filter(|&(slot, _, _)| slot < bound)
        else {
            continue;
        };
        let Some(file) = nest.open_existing(&name, false)? else {
            continue;
        };
        let free = try_probe(&file, exclusive)?;
        let record = read_record(&file);
        if free {
            let _ = file.unlock();
        }
        claims.push((slot, record, name, !free));
    }
    Ok(claims)
}

/// Tries to lock `file` (exclusively or shared) without waiting: `true` if
/// it was free (and is now locked by us).
fn try_probe(file: &File, exclusive: bool) -> io::Result<bool> {
    let attempt = if exclusive {
        file.try_lock()
    } else {
        file.try_lock_shared()
    };
    match attempt {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(error)) => Err(error),
    }
}

// ---------------------------------------------------------------------------
// Admission.

/// This process's ancestors, as (pid, start time): computed before taking
/// the ledger.
#[derive(Debug, Clone, Default)]
pub struct Ancestry {
    /// The ancestors that were alive when listed.
    pub procs: Vec<(i32, u64)>,
    /// Ancestors still alive whose start time couldn't be read: a record
    /// naming one of these pids may be this build's own ancestor's, so it is
    /// unknown, never a non-match (which could make the build wait on its
    /// own ancestor's slot).
    pub uncertain: Vec<i32>,
    pub(crate) check_only: bool,
}

impl Ancestry {
    /// The ancestry of this process.
    ///
    /// # Errors
    ///
    /// The ancestor chain can't be read.
    pub fn current() -> io::Result<Ancestry> {
        let me = i32::try_from(std::process::id())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "pid out of range"))?;
        let mut procs = Vec::new();
        let mut uncertain = Vec::new();
        for pid in crate::procinfo::ancestors(me)? {
            match ancestor_start(pid) {
                Some(start) => procs.push((pid, start)),
                // Gone: it is no longer anyone's ancestor.
                None if !crate::procinfo::alive(pid) => {}
                None => uncertain.push(pid),
            }
        }
        Ok(Ancestry {
            procs,
            uncertain,
            check_only: false,
        })
    }

    fn contains(&self, pid: u32, start: u64) -> bool {
        start != 0 && i32::try_from(pid).is_ok_and(|pid| self.procs.contains(&(pid, start)))
    }

    /// The first of `pids` that is an ancestor whose identity couldn't be
    /// read.
    fn uncertain_of(&self, pids: &[u32]) -> Option<i32> {
        pids.iter()
            .filter_map(|pid| i32::try_from(*pid).ok())
            .find(|pid| *pid > 0 && self.uncertain.contains(pid))
    }
}

/// Waits before each retry of an ancestor's start time: about 1 s in all.
const ANCESTOR_RETRY_MS: [u64; 6] = [20, 50, 100, 200, 300, 400];

/// An ancestor's start time, retried with backoff for about 1 s: a
/// transient inspection error (a busy process table, a short-lived fault)
/// shouldn't make a nested build fail closed. Stops early once the process
/// is gone.
fn ancestor_start(pid: i32) -> Option<u64> {
    let read = || {
        if crate::fault::active("ancestry-start-error") {
            return None;
        }
        crate::procinfo::start_time(pid)
    };
    if let Some(start) = read() {
        return Some(start);
    }
    for wait in ANCESTOR_RETRY_MS {
        if !crate::procinfo::alive(pid) {
            return None;
        }
        std::thread::sleep(Duration::from_millis(wait));
        if let Some(start) = read() {
            return Some(start);
        }
    }
    None
}

/// A slot taken as its owner.
#[derive(Debug)]
pub struct Owned {
    /// Its index.
    pub slot: usize,
    /// Its file, locked.
    pub file: File,
    /// Why the scan that granted the slot could not classify a record
    /// (nesting uncertain), if it could not.
    pub unknown: Option<String>,
}

/// A nested build's claim on a slot.
#[derive(Debug)]
pub struct Claim {
    /// The slot it runs under.
    pub slot: usize,
    /// Its record, locked.
    pub file: File,
}

/// What one admission section decided.
#[derive(Debug)]
pub enum Admit {
    /// A slot was taken.
    Owned(Owned),
    /// This build nests under an ancestor's slot, and claimed it.
    Nested(Claim),
    /// No slot was taken (the section didn't try, or none was free).
    /// `unknown` is set if some held record couldn't be classified: the
    /// caller must then not wait.
    None {
        /// Why a record couldn't be classified.
        unknown: Option<String>,
    },
    /// The slot this build nests under already has `cap` nested builds.
    Breadth(usize),
}

/// How a held record relates to this process.
enum Class {
    Match { slot: usize, generation: u64 },
    NonMatch,
    Unknown(String),
}

fn classify(slot: usize, record: &Decoded, nest: Option<&Ancestry>) -> Class {
    let entry = match record {
        Decoded::Valid(entry) => entry,
        Decoded::Empty => return Class::Unknown(format!("slot {slot} is held without a record")),
        Decoded::Legacy(None) => {
            return Class::Unknown(format!(
                "slot {slot} is held by an older ferric whose record can't be read"
            ));
        }
        // An older ferric's record carries pids but no verifiable holder: it
        // is a non-match unless it names one of this build's ancestors (by
        // pid alone, as it records no start time), which is unknown.
        Decoded::Legacy(Some(pids)) => {
            return match nest {
                Some(ancestry)
                    if pids.iter().any(|pid| {
                        i32::try_from(*pid).is_ok_and(|pid| {
                            ancestry.procs.iter().any(|(p, _)| *p == pid)
                                || ancestry.uncertain.contains(&pid)
                        })
                    }) =>
                {
                    Class::Unknown(format!(
                        "slot {slot} is held by an older ferric that names an ancestor of this build"
                    ))
                }
                _ => Class::NonMatch,
            };
        }
        Decoded::Torn => return Class::Unknown(format!("slot {slot}'s record can't be read")),
    };
    let Some(ancestry) = nest else {
        return Class::NonMatch;
    };
    if !ancestry.contains(entry.pid, entry.start)
        && !ancestry.contains(entry.child_pid, entry.child_start)
    {
        if let Some(pid) = ancestry.uncertain_of(&[entry.pid, entry.child_pid]) {
            return Class::Unknown(format!(
                "slot {slot} names process {pid}, an ancestor of this build whose identity can't be read"
            ));
        }
        return Class::NonMatch;
    }
    match entry.holder.verify() {
        Ok(()) => Class::Match {
            slot,
            generation: entry.generation,
        },
        Err(why) => Class::Unknown(format!(
            "slot {slot} names an ancestor of this build, but {why}"
        )),
    }
}

/// One admission section on `dir`, under its ledger (exclusive). With
/// `nest`, a held record or live claim that names one of this process's
/// ancestors (and whose holder verifies) makes this build nested: it claims
/// that slot (cap `cap`). With `take`, it otherwise takes a free slot (lock
/// free, no live claim) and publishes `entry` as its owner with a fresh
/// generation.
///
/// # Errors
///
/// The pool is missing, has capacity 0, is on a refused filesystem, or its
/// files or ledger failed.
pub fn admit(
    dir: &Path,
    entry: &Entry,
    nest: Option<(&Ancestry, usize)>,
    take: bool,
) -> io::Result<Admit> {
    admit_within(dir, entry, nest, take, ledger_wait())
}

/// [`admit`], waiting for the ledger no longer than `wait` (nor the usual
/// bound): a budgeted wait (a `seed` wait) bounds it by what's left.
///
/// # Errors
///
/// As [`admit`]; `WouldBlock` when the ledger wait ran out.
pub fn admit_within(
    dir: &Path,
    entry: &Entry,
    nest: Option<(&Ancestry, usize)>,
    take: bool,
    wait: Duration,
) -> io::Result<Admit> {
    check_filesystem(dir)?;
    let ledger = Ledger::exclusive_within(dir, wait)?;
    crate::fault::pause("admit.after-ledger");
    let reserved = check_format(dir)?;
    // Read under the ledger: a resize that finished while this section
    // waited must be seen (a stale capacity would hand out a draining slot).
    let capacity = capacity(dir)?;
    if take && capacity == 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "slot pool capacity is zero",
        ));
    }
    let bound = high_water(dir);
    let ancestry = nest.map(|(ancestry, _)| ancestry);
    let check = ancestry.is_some_and(|request| request.check_only);
    let mut unknown = None;
    let mut matched = None;
    let mut observe = |class| match class {
        Class::Match { slot, generation } if matched.is_none() || Some(slot) == reserved => {
            matched = Some((slot, generation));
        }
        Class::Unknown(why) if unknown.is_none() => unknown = Some(why),
        _ => {}
    };
    let mut free: Vec<(usize, File)> = Vec::new();
    let pool_dir = pool(dir)?;
    for slot in 0..bound {
        // Opened for writing only when a slot may be taken (a nesting
        // decision only probes and reads).
        let Some(file) = pool_dir.open_existing(&slot_name(slot), take)? else {
            continue;
        };
        if try_probe(&file, true)? {
            if slot < capacity {
                free.push((slot, file));
            } else {
                let _ = file.unlock();
            }
            continue;
        }
        observe(classify(slot, &read_record(&file), ancestry));
    }
    let mut live = BTreeMap::new();
    let nest_dir = sub(&pool_dir, "nest")?;
    if let Some(nest_dir) = &nest_dir {
        remove_stale_temps_in(nest_dir);
    }
    for (slot, record, name, is_live) in scan_claims(dir, true)? {
        if !is_live {
            if let Some(nest_dir) = &nest_dir {
                let _ = nest_dir.unlink(&name);
            }
            continue;
        }
        *live.entry(slot).or_insert(0usize) += 1;
        observe(classify(slot, &record, ancestry));
    }
    let release_free = |free: Vec<(usize, File)>| {
        for (_, file) in free {
            let _ = file.unlock();
        }
    };
    if let (Some((slot, generation)), Some((_, cap))) = (matched, nest) {
        release_free(free);
        if Some(slot) == reserved && !check {
            return Err(io::Error::other("a check slot cannot lend to this command"));
        }
        if live.get(&slot).copied().unwrap_or(0) >= cap {
            drop(ledger);
            return Ok(Admit::Breadth(cap));
        }
        let mut claim = entry.clone();
        claim.generation = generation;
        let file = publish_claim(dir, slot, &claim)?;
        drop(ledger);
        return Ok(Admit::Nested(Claim { slot, file }));
    }
    // Debug builds only: the scan that takes a slot can't classify a record.
    if take && crate::fault::active("admit-unknown-when-taking") {
        unknown = unknown.or(Some("injected".to_owned()));
    }
    if !take {
        release_free(free);
        drop(ledger);
        return Ok(Admit::None { unknown });
    }
    let start = usize::try_from(entry.pid).unwrap_or(0) % capacity;
    free.retain(|(slot, file)| {
        let eligible = reserved.is_none_or(|index| index >= capacity || (*slot == index) == check);
        if !eligible || live.contains_key(slot) {
            let _ = file.unlock();
            return false;
        }
        true
    });
    free.sort_by_key(|(slot, _)| (*slot + capacity - start) % capacity);
    let mut free = free.into_iter();
    let Some((slot, file)) = free.next() else {
        drop(ledger);
        return Ok(Admit::None { unknown });
    };
    release_free(free.collect());
    crate::fault::pause("admit.after-slot-lock");
    let mut owner = entry.clone();
    owner.generation = new_generation();
    if let Err(error) = write_record(&file, &owner) {
        let _ = file.unlock();
        return Err(io::Error::new(
            error.kind(),
            format!(
                "cannot record the slot owner in {}: {error}",
                slot_path(dir, slot).display()
            ),
        ));
    }
    drop(ledger);
    Ok(Admit::Owned(Owned {
        slot,
        file,
        unknown,
    }))
}

/// Publishes a claim record: written and locked under a temporary name,
/// then linked into place as `<slot>-<pid>-<nonce>`, so no reader ever sees
/// it unlocked or empty. The link never replaces an existing name (a claim
/// whose shim died, with a pid a new nested build reuses, stays counted).
fn publish_claim(dir: &Path, slot: usize, claim: &Entry) -> io::Result<File> {
    let nest = pool(dir)?.make_pool_child(OsStr::new("nest"))?;
    let (file, temporary) = nest.create_temp()?;
    let publish = || -> io::Result<()> {
        if !try_probe(&file, true)? {
            return Err(io::Error::other("a fresh claim file was already locked"));
        }
        crate::fault::pause("claim.before-rename");
        write_record(&file, claim)?;
        for _ in 0..8 {
            let name =
                std::ffi::OsString::from(format!("{slot}-{}-{}", claim.pid, new_generation()));
            match nest.link(&temporary, &name) {
                Ok(()) => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                Err(error) => return Err(error),
            }
        }
        Err(io::Error::other("no free claim name"))
    };
    let result = publish();
    let _ = nest.unlink(&temporary);
    result.map(|()| file)
}

fn new_generation() -> u64 {
    let mut bytes = [0u8; 8];
    if File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_err()
    {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        #[allow(clippy::cast_possible_truncation, reason = "mixing bits only")]
        let mixed = (now as u64) ^ (u64::from(std::process::id()) << 32);
        bytes = mixed.to_ne_bytes();
    }
    u64::from_ne_bytes(bytes).max(1)
}

/// Publishes the build's child and its holder in the record `file` (an
/// owner slot or a claim of the pool `dir`), under the pool's ledger, so a
/// nested cargo can be recognized through the child and verified through
/// the holder.
///
/// # Errors
///
/// The ledger, or the record, can't be read or written.
pub fn publish(dir: &Path, file: &File, child: (u32, u64), holder: HolderId) -> io::Result<()> {
    let _ledger = Ledger::exclusive(dir)?;
    let Decoded::Valid(mut entry) = read_record(file) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the slot record to publish into can't be read",
        ));
    };
    entry.child_pid = child.0;
    entry.child_start = child.1;
    entry.holder = holder;
    write_record(file, &entry)
}

/// Takes the first free slot below the capacity (without nesting), trying
/// from `entry.pid % capacity`, without waiting, and records `entry` in it.
/// The returned file (CLOEXEC) holds the lock until every descriptor on it
/// is closed.
///
/// # Errors
///
/// A capacity of 0, or the pool's files or ledger failed.
pub fn try_acquire(dir: &Path, entry: &Entry) -> io::Result<Option<(usize, File)>> {
    match admit(dir, entry, None, true)? {
        Admit::Owned(owned) => Ok(Some((owned.slot, owned.file))),
        Admit::None { .. } | Admit::Nested(_) | Admit::Breadth(_) => Ok(None),
    }
}

/// Waits for a slot, polling every 200 ms. On the first miss it calls
/// `on_wait(capacity)` once and records a waiter until it returns. Returns
/// `None` when `deadline` passes first.
///
/// # Errors
///
/// As [`try_acquire`].
pub fn acquire_blocking(
    dir: &Path,
    entry: &Entry,
    deadline: Option<Instant>,
    on_wait: &mut dyn FnMut(usize),
) -> io::Result<Option<(usize, File)>> {
    let mut waiter = None;
    let mut notified = false;
    loop {
        if deadline.is_some_and(|limit| Instant::now() >= limit) {
            drop(waiter);
            return Ok(None);
        }
        if let Some(slot) = try_acquire(dir, entry)? {
            drop(waiter);
            return Ok(Some(slot));
        }
        if !notified {
            on_wait(capacity(dir)?);
            notified = true;
        }
        if waiter.is_none() {
            waiter = wait_record(dir, entry).ok();
        }
        let pause = deadline.map_or(Duration::from_millis(200), |limit| {
            Duration::from_millis(200).min(limit.saturating_duration_since(Instant::now()))
        });
        if pause.is_zero() {
            drop(waiter);
            return Ok(None);
        }
        std::thread::sleep(pause);
    }
}

/// A waiter's record; removed when dropped.
#[derive(Debug)]
pub struct Waiter {
    dir: Dir,
    name: std::ffi::OsString,
    _file: File,
}

impl Drop for Waiter {
    fn drop(&mut self) {
        let _ = self.dir.unlink(&self.name);
    }
}

/// Records `entry` as waiting in `dir/waiting/<pid>` until the [`Waiter`]
/// is dropped. Slot waiters hold the ledger shared from temporary file
/// creation through publication. The space queue has no ledger.
///
/// # Errors
///
/// The record cannot be created.
pub fn wait_record(dir: &Path, entry: &Entry) -> io::Result<Waiter> {
    let pool = pool(dir)?;
    let _ledger = if dir.ends_with("space") {
        None
    } else {
        crate::fault::pause("waiter.before-ledger");
        Some(existing_ledger(&pool, false)?)
    };
    let waiting = pool.make_pool_child(OsStr::new("waiting"))?;
    // A new file (`O_EXCL`), never one already there: a planted entry
    // can't carry the record anywhere else.
    let (file, temporary) = waiting.create_temp()?;
    crate::fault::pause("waiter.created");
    let name = std::ffi::OsString::from(entry.pid.to_string());
    let result = try_probe(&file, true).and_then(|locked| {
        if !locked {
            return Err(io::Error::new(
                io::ErrorKind::WouldBlock,
                "waiter record is already locked",
            ));
        }
        write_record(&file, entry)?;
        crate::fault::pause("waiter.before-rename");
        waiting.rename(&temporary, &name)
    });
    if let Err(error) = result {
        if let Ok(created) = crate::fsat::file_stat(&file)
            && let Ok(Some(current)) = waiting.stat(&temporary)
            && current.ids == created.ids
        {
            let _ = waiting.unlink(&temporary);
        }
        return Err(error);
    }
    Ok(Waiter {
        dir: waiting,
        name,
        _file: file,
    })
}

/// Whether a recorded process still runs, as `ferric slots` shows it and
/// `ferric slots --release` decides on it (one rule for both).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Life {
    /// That very process is running.
    Running,
    /// Positive evidence that it ended: no such pid, the pid was reused, or
    /// it is a zombie (it runs nothing more; its parent hasn't reaped it).
    Ended,
    /// It can't be inspected: it may still run.
    #[default]
    Unknown,
}

impl Life {
    /// The process recorded as `pid`, started at `start`.
    #[must_use]
    pub fn of(pid: u32, start: u64) -> Life {
        use crate::procinfo::Status;
        let Ok(pid) = i32::try_from(pid) else {
            return Life::Ended;
        };
        if pid <= 0 {
            return Life::Ended;
        }
        match crate::procinfo::status(pid, start) {
            Status::Running => Life::Running,
            Status::Zombie | Status::Gone | Status::Mismatch => Life::Ended,
            Status::Error(_) => Life::Unknown,
        }
    }
}

/// Frees slot `slot` of the pool at `dir` when an orphaned holder keeps it:
/// the shim that took it is gone and so is its build, but the holder still
/// runs. The holder is SIGKILLed by identity (verified as the recorded
/// holder, so a reused pid is never hit), and its death gives the lock
/// back. Refuses whenever the slot may still be in use: the shim or the
/// build still runs (or can't be inspected), or the holder doesn't verify.
/// Never deletes or rewrites a slot file. Refuses a pool whose format is
/// newer than this ferric reads.
///
/// # Errors
///
/// Why the slot wasn't released, for the operator.
pub fn release_orphan(dir: &Path, slot: usize) -> Result<String, String> {
    // A pool from a newer ferric may give its records' fields another
    // meaning: never act on them. (No ledger is taken here: the release
    // decides from the slot's own lock and record, then kills by identity,
    // and holds nothing across the kill or the unlock wait.)
    check_format(dir).map_err(|e| e.to_string())?;
    let file = pool(dir)
        .and_then(|pool| pool.open_existing(&slot_name(slot), false))
        .map_err(|e| format!("slot {slot}: {e}"))?
        .ok_or_else(|| format!("slot {slot}: no such slot file"))?;
    if try_probe(&file, false).map_err(|e| e.to_string())? {
        let _ = file.unlock();
        return Err(format!("slot {slot} isn't held"));
    }
    let Decoded::Valid(entry) = read_record(&file) else {
        return Err(format!(
            "slot {slot}'s record can't be read; not touching it (end the processes holding it)"
        ));
    };
    if Life::of(entry.pid, entry.start) != Life::Ended {
        return Err(format!(
            "slot {slot} belongs to ferric pid {}, which may still run; cancel that build instead",
            entry.pid
        ));
    }
    if entry.child_pid > 0 && Life::of(entry.child_pid, entry.child_start) != Life::Ended {
        return Err(format!(
            "slot {slot}'s build (pid {}) may still run; end it, and its holder lets the slot go",
            entry.child_pid
        ));
    }
    let holder = i32::try_from(entry.holder.pid).unwrap_or(0);
    if holder <= 0 {
        return Err(format!("slot {slot} records no holder; not touching it"));
    }
    entry.holder.verify().map_err(|why| {
        format!("slot {slot}'s holder isn't the recorded one ({why}); not touching it")
    })?;
    let id = crate::procinfo::ident(holder)
        .ok()
        .flatten()
        .filter(|id| id.start == entry.holder.start)
        .ok_or_else(|| format!("slot {slot}'s holder {holder} can't be inspected"))?;
    crate::procinfo::signal(&id, libc::SIGKILL).map_err(|e| e.to_string())?;
    let until = Instant::now() + Duration::from_secs(5);
    while Instant::now() < until {
        if try_probe(&file, false).map_err(|e| e.to_string())? {
            let _ = file.unlock();
            return Ok(format!(
                "slot {slot} released (its orphaned holder {holder} was killed)"
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(format!(
        "slot {slot} is still held after its holder {holder} was killed"
    ))
}

/// The pool's capacity, held slots (with `draining` for indices at or above
/// the capacity), live claims and live waiters, read under the ledger
/// (shared), with shared probes: a snapshot taken, then released, before the
/// caller prints anything. Removes the records of dead waiters.
///
/// # Errors
///
/// `dir` cannot be read, or the ledger can't be taken.
pub fn usage(dir: &Path) -> io::Result<Usage> {
    usage_within(dir, ledger_wait())
}

/// [`usage`], waiting for the ledger no longer than `wait` (nor the usual
/// bound).
///
/// # Errors
///
/// As [`usage`]; `WouldBlock` when the ledger wait ran out.
pub fn usage_within(dir: &Path, wait: Duration) -> io::Result<Usage> {
    let mut result = Usage {
        pool: dir
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned()),
        ..Usage::default()
    };
    {
        let _ledger = Ledger::shared_within(dir, wait)?;
        // Read inside the snapshot: a resize that finished just before it
        // must not classify slots against the old capacity.
        let capacity = match capacity(dir) {
            Ok(capacity) => capacity,
            Err(error)
                if matches!(
                    error.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::InvalidData
                ) =>
            {
                0
            }
            Err(error) => return Err(error),
        };
        result.capacity = capacity;
        result.check_slot = check_format(dir)?;
        let pool_dir = pool(dir)?;
        for slot in 0..high_water(dir) {
            let Some(file) = pool_dir.open_existing(&slot_name(slot), false)? else {
                continue;
            };
            if try_probe(&file, false)? {
                let _ = file.unlock();
                continue;
            }
            let entry = match read_record(&file) {
                Decoded::Valid(entry) => Some(entry),
                _ => None,
            };
            let shim = entry
                .as_ref()
                .map_or(Life::Unknown, |e| Life::of(e.pid, e.start));
            let build = entry
                .as_ref()
                .filter(|e| e.child_pid > 0)
                .map(|e| Life::of(e.child_pid, e.child_start));
            let holder_verified = entry
                .as_ref()
                .filter(|e| e.holder.pid > 0)
                .map(|e| e.holder.verify().is_ok());
            result.held.push(Held {
                slot,
                entry,
                draining: slot >= capacity,
                shim,
                build,
                holder_verified,
            });
        }
        for (slot, record, _, live) in scan_claims(dir, false)? {
            if let (true, Decoded::Valid(entry)) = (live, record) {
                result.claims.push((slot, entry));
            }
        }
    }
    if let Ok(Some(waiting)) = pool(dir).and_then(|pool| sub(&pool, "waiting")) {
        for name in waiting.names().unwrap_or_default() {
            if name.to_str().is_none_or(|name| name.starts_with('.')) {
                continue;
            }
            let Ok(Some(file)) = waiting.open_existing(&name, false) else {
                continue;
            };
            if try_probe(&file, true)? {
                let _ = waiting.unlink(&name);
            } else if let Decoded::Valid(entry) = read_record(&file) {
                result.waiting.push(entry);
            }
        }
    }
    result.waiting.sort_by_key(|entry| entry.since);
    Ok(result)
}

/// Decoded state of a lock file's metadata record (never a kernel-proven holder).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordState {
    /// Checksummed format-2 record decoded cleanly.
    Valid,
    /// Record is empty (zero bytes).
    NoRecord,
    /// Record uses an older JSON format before format 2.
    Legacy,
    /// Record is damaged or unreadable.
    Unknown,
}

/// One slot reported by [`read_only`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadOnlySlot {
    /// Slot index.
    pub slot: usize,
    /// Lock probe state at this instant.
    pub state: ProbeState,
    /// The slot index is at or above the recorded capacity.
    pub draining: bool,
    /// Record decode state when `state` is `Busy`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record_state: Option<RecordState>,
    /// Recorded metadata when `record_state` is `Valid` (not kernel-proven).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record: Option<Entry>,
    /// Reason when `state` is `NoRecord` or `Unknown`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// One nested-build claim file in `nest/` reported by [`read_only`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadOnlyClaim {
    /// Slot index named by the claim file.
    pub slot: usize,
    /// Claim file name.
    pub name: String,
    /// Lock probe state at this instant (`Free` means a stale record kept on disk).
    pub state: ProbeState,
    /// Record decode state when `state` is `Busy`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record_state: Option<RecordState>,
    /// Recorded metadata when `record_state` is `Valid` (not kernel-proven).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record: Option<Entry>,
    /// Reason when `state` is `Unknown`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// One waiter file in `waiting/` reported by [`read_only`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadOnlyWaiter {
    /// Waiter file name.
    pub name: String,
    /// Lock probe state at this instant (`Free` means a stale record kept on disk).
    pub state: ProbeState,
    /// Record decode state when `state` is `Busy`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record_state: Option<RecordState>,
    /// Recorded metadata when `record_state` is `Valid` (not kernel-proven).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record: Option<Entry>,
    /// Reason when `state` is `Unknown`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Presence and readability of a file whose lock is not probed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FilePresence {
    /// File does not exist.
    Absent,
    /// File exists and opened read-only (lock not probed).
    Readable,
    /// File exists or path failed validation when opened read-only.
    Unreadable,
    /// Directory could not be opened to check the file.
    Unknown,
}

impl FilePresence {
    /// Text label for terminal output.
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            FilePresence::Absent => "absent",
            FilePresence::Readable => "readable",
            FilePresence::Unreadable => "unreadable",
            FilePresence::Unknown => "unknown",
        }
    }
}

/// Read-only census of one slot pool at one instant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadOnlyPool {
    /// Pool directory name.
    pub pool: String,
    /// Summary state of the pool at this instant.
    pub state: ProbeState,
    /// Probe state of `ledger.lock` (`NoRecord` when absent, never created).
    pub ledger: ProbeState,
    /// Presence and readability of `ledger.lock` when lock status is not probed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ledger_file: Option<FilePresence>,
    /// Recorded capacity when readable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub capacity: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub check_slot: Option<usize>,
    /// Per-slot probe results for indices `0..high_water`.
    pub slots: Vec<ReadOnlySlot>,
    /// Claim files in `nest/` (stale records are kept on disk).
    pub claims: Vec<ReadOnlyClaim>,
    /// Waiter files in `waiting/` (stale records are kept on disk).
    pub waiters: Vec<ReadOnlyWaiter>,
    /// Pool-level reason when `state` is `NoRecord` or `Unknown`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

fn classify_record(decoded: Decoded) -> (RecordState, Option<Entry>) {
    match decoded {
        Decoded::Valid(entry) => (RecordState::Valid, Some(entry)),
        Decoded::Empty => (RecordState::NoRecord, None),
        Decoded::Legacy(Some(_)) => (RecordState::Legacy, None),
        Decoded::Legacy(None) | Decoded::Torn => (RecordState::Unknown, None),
    }
}

struct FileProbe {
    state: ProbeState,
    record_state: Option<RecordState>,
    record: Option<Entry>,
    detail: Option<String>,
}

type CensusEntry = (std::ffi::OsString, u64);

fn census_entries(dir: &Dir) -> io::Result<(u64, Vec<CensusEntry>, bool)> {
    let device = dir.self_stat()?.ids.0;
    let (entries, overflow) = dir.entries_limited(READ_ONLY_MAX_DIR_ENTRIES)?;
    Ok((device, entries, overflow))
}

fn census_file_ids(file: &File) -> io::Result<(u64, u64)> {
    let ids = crate::fsat::file_stat(file)?.ids;
    #[cfg(debug_assertions)]
    {
        if crate::fault::active("census-other-device") {
            return Ok((ids.0 ^ 1, ids.1));
        }
        if crate::fault::active("census-stat-error") {
            return Err(io::Error::other("injected census stat error"));
        }
    }
    Ok(ids)
}

/// Probes one existing lock file read-only with a shared non-blocking `flock`.
/// Returns `None` if absent or the listed identity does not match. Masks
/// job-control stops so the file closes before the signal mask is restored.
fn probe_lock_file(dir: &Dir, name: &OsStr, listed: Option<(u64, u64)>) -> Option<FileProbe> {
    let unknown = |error: io::Error| FileProbe {
        state: ProbeState::Unknown,
        record_state: None,
        record: None,
        detail: Some(error.to_string()),
    };
    let _mask = match block_job_control_guard() {
        Ok(mask) => mask,
        Err(error) => return Some(unknown(error)),
    };
    let file = match dir.open_existing(name, false) {
        Ok(Some(file)) => file,
        Ok(None) => return None,
        Err(error) => return Some(unknown(error)),
    };
    if let Some(expected) = listed {
        match census_file_ids(&file) {
            Ok(opened) if opened != expected => return None,
            Ok(_) => {}
            Err(error) => return Some(unknown(error)),
        }
    }
    #[cfg(debug_assertions)]
    crate::fault::trace(&format!("census.probe {name:?}"));
    Some(match try_probe(&file, false) {
        Ok(true) => {
            let _ = file.unlock();
            FileProbe {
                state: ProbeState::Free,
                record_state: None,
                record: None,
                detail: None,
            }
        }
        Ok(false) => {
            let (record_state, record) = classify_record(read_record(&file));
            FileProbe {
                state: ProbeState::Busy,
                record_state: Some(record_state),
                record,
                detail: None,
            }
        }
        Err(error) => unknown(error),
    })
}

/// Ledger guard without housekeeping or publication: releases the
/// lock, closes the file, and then restores the signal mask.
struct ExistingLedger {
    file: File,
    _mask: JobControlMask,
}

impl Drop for ExistingLedger {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

fn existing_ledger(pool: &Dir, exclusive: bool) -> io::Result<ExistingLedger> {
    let mask = block_job_control_guard()?;
    let flags = if exclusive {
        libc::O_RDWR
    } else {
        libc::O_RDONLY
    };
    let file = pool.open_file(OsStr::new("ledger.lock"), flags)?;
    if !try_probe(&file, exclusive)? {
        return Err(io::Error::new(
            io::ErrorKind::WouldBlock,
            "pool ledger is busy",
        ));
    }
    Ok(ExistingLedger { file, _mask: mask })
}

fn shared_ledger_readonly(
    pool_dir: &Dir,
    wait: Duration,
) -> (ProbeState, Option<ExistingLedger>, Option<String>) {
    let mask = match block_job_control_guard() {
        Ok(mask) => mask,
        Err(error) => {
            return (
                ProbeState::Unknown,
                None,
                Some(format!("ledger.lock: {error}")),
            );
        }
    };
    let file = match pool_dir.open_existing(OsStr::new("ledger.lock"), false) {
        Ok(Some(file)) => file,
        Ok(None) => return (ProbeState::NoRecord, None, None),
        Err(error) => {
            return (
                ProbeState::Unknown,
                None,
                Some(format!("ledger.lock: {error}")),
            );
        }
    };
    let deadline = Instant::now() + wait.min(ledger_wait());
    loop {
        match file.try_lock_shared() {
            Ok(()) => {
                return (
                    ProbeState::Free,
                    Some(ExistingLedger { file, _mask: mask }),
                    None,
                );
            }
            Err(TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(TryLockError::WouldBlock) => {
                return (
                    ProbeState::Busy,
                    None,
                    Some("ledger.lock is held exclusively".to_owned()),
                );
            }
            Err(TryLockError::Error(error)) => {
                return (
                    ProbeState::Unknown,
                    None,
                    Some(format!("ledger.lock: {error}")),
                );
            }
        }
    }
}

fn census_pool(dir: &Path) -> io::Result<Dir> {
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
        return pool(dir);
    };
    if parent.ends_with("slots")
        && let Some(home) = parent.parent()
    {
        crate::lease::check_census_home(home)?;
    }
    crate::lease::open_census_parent(parent)?.pool_child(name)
}

/// Probes one pool read-only at one instant. Never creates files, rewrites
/// the ledger, or removes stale waiter or claim records.
#[must_use]
pub fn read_only(dir: &Path) -> ReadOnlyPool {
    read_only_within(dir, ledger_wait())
}

/// [`read_only`], waiting no longer than `wait` for a shared lock on
/// `ledger.lock` when it exists.
#[must_use]
pub fn read_only_within(dir: &Path, wait: Duration) -> ReadOnlyPool {
    let pool_name = dir
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let empty = |state: ProbeState, ledger: ProbeState, detail: String| ReadOnlyPool {
        pool: pool_name.clone(),
        state,
        ledger,
        ledger_file: None,
        capacity: None,
        check_slot: None,
        slots: Vec::new(),
        claims: Vec::new(),
        waiters: Vec::new(),
        detail: Some(detail),
    };

    let pool_dir = match census_pool(dir) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return empty(
                ProbeState::NoRecord,
                ProbeState::NoRecord,
                "pool directory does not exist".to_owned(),
            );
        }
        Err(error) => return empty(ProbeState::Unknown, ProbeState::Unknown, error.to_string()),
    };

    let (ledger_state, ledger_guard, ledger_err) = shared_ledger_readonly(&pool_dir, wait);
    if let Some(detail) = ledger_err {
        return empty(ProbeState::Unknown, ledger_state, detail);
    }
    if ledger_guard.is_none() {
        return match pool_dir.visit_limited(1, &mut |_, _| Ok(())) {
            Ok((0, false)) => empty(
                ProbeState::NoRecord,
                ProbeState::NoRecord,
                "no capacity or slot files exist".to_owned(),
            ),
            Ok(_) => empty(
                ProbeState::Unknown,
                ledger_state,
                "ledger.lock does not exist".to_owned(),
            ),
            Err(error) => empty(
                ProbeState::Unknown,
                ledger_state,
                format!("pool listing: {error}"),
            ),
        };
    }

    let mut check_slot = None;
    let limit = supported(dir);
    match pool_dir.read_text(OsStr::new("format")) {
        Ok(Some(text)) => match text.trim().parse::<u32>() {
            Ok(found) if found > limit => {
                return empty(
                    ProbeState::Unknown,
                    ledger_state,
                    format!("pool format {found} exceeds the supported format {limit}"),
                );
            }
            Ok(3) => check_slot = Some(CHECK_SLOT),
            Ok(_) => {}
            Err(_) => {
                return empty(
                    ProbeState::Unknown,
                    ledger_state,
                    "format marker cannot be parsed".to_owned(),
                );
            }
        },
        Ok(None) => {}
        Err(error) => {
            return empty(
                ProbeState::Unknown,
                ledger_state,
                format!("format: {error}"),
            );
        }
    }

    let mut unknown_detail: Option<String> = None;
    let capacity = match pool_dir.read_text(OsStr::new("capacity")) {
        Ok(Some(text)) => match text.trim().parse::<usize>() {
            Ok(value) => Some(value),
            Err(error) => {
                unknown_detail = Some(format!("capacity: {error}"));
                None
            }
        },
        Ok(None) => None,
        Err(error) => {
            unknown_detail = Some(format!("capacity: {error}"));
            None
        }
    };

    let recorded_high = match pool_dir.read_text(OsStr::new("high_water")) {
        Ok(Some(text)) => match text.trim().parse::<usize>() {
            Ok(value) => Some(value),
            Err(error) => {
                unknown_detail.get_or_insert_with(|| format!("high_water: {error}"));
                None
            }
        },
        Ok(None) => None,
        Err(error) => {
            unknown_detail.get_or_insert_with(|| format!("high_water: {error}"));
            None
        }
    };

    let mut max_bound = 0usize;
    let mut index_overflow = false;
    let highest_real = match pool_dir.visit_limited(READ_ONLY_MAX_DIR_ENTRIES, &mut |name, _| {
        let Some(name) = name.to_str() else {
            return Ok(());
        };
        let Some(slot) = canonical_slot(name) else {
            if name.strip_prefix("slot-").is_some_and(|digits| {
                !digits.is_empty()
                    && !digits.starts_with('0')
                    && digits.bytes().all(|byte| byte.is_ascii_digit())
            }) {
                index_overflow = true;
            }
            return Ok(());
        };
        if let Some(next) = slot.checked_add(1) {
            max_bound = max_bound.max(next);
        } else {
            index_overflow = true;
        }
        Ok(())
    }) {
        Ok((_, true)) => {
            let msg = format!("pool directory exceeds {READ_ONLY_MAX_DIR_ENTRIES} entries");
            return empty(ProbeState::Unknown, ledger_state, msg);
        }
        Ok((_, false)) if index_overflow => {
            return empty(
                ProbeState::Unknown,
                ledger_state,
                "slot index overflow".to_owned(),
            );
        }
        Ok((_, false)) => max_bound,
        Err(error) => {
            unknown_detail.get_or_insert_with(|| format!("pool listing: {error}"));
            0
        }
    };
    if let Some(high) = recorded_high
        && highest_real > high
    {
        unknown_detail.get_or_insert_with(|| {
            format!("high_water {high} is below existing slot files ({highest_real})")
        });
    }
    let bound = capacity
        .unwrap_or(0)
        .max(recorded_high.unwrap_or(0))
        .max(highest_real);

    if bound > READ_ONLY_MAX_SLOTS {
        return empty(
            ProbeState::Unknown,
            ledger_state,
            format!("slot bound {bound} exceeds limit {READ_ONLY_MAX_SLOTS}"),
        );
    }

    let mut slots = Vec::new();
    if slots.try_reserve_exact(bound).is_err() {
        return empty(
            ProbeState::Unknown,
            ledger_state,
            format!("cannot allocate space for {bound} slots"),
        );
    }
    for slot in 0..bound {
        let draining = capacity.is_some_and(|cap| slot >= cap);
        let probed =
            probe_lock_file(&pool_dir, &slot_name(slot), None).unwrap_or_else(|| FileProbe {
                state: ProbeState::NoRecord,
                record_state: None,
                record: None,
                detail: Some("slot file does not exist".to_owned()),
            });
        slots.push(ReadOnlySlot {
            slot,
            state: probed.state,
            draining,
            record_state: probed.record_state,
            record: probed.record,
            detail: probed.detail,
        });
    }

    let mut claims = Vec::new();
    match sub(&pool_dir, "nest") {
        Ok(Some(nest_dir)) => match census_entries(&nest_dir) {
            Ok((device, mut entries, false)) => {
                entries.sort();
                for (name, ino) in entries {
                    let Some((slot, _, _)) = name
                        .to_str()
                        .and_then(canonical_claim)
                        .filter(|&(slot, pid, _)| slot < bound && pid > 0)
                    else {
                        unknown_detail.get_or_insert_with(|| "unrecognized claim name".to_owned());
                        continue;
                    };
                    crate::fault::pause("census.nest-probe");
                    if let Some(probed) = probe_lock_file(&nest_dir, &name, Some((device, ino))) {
                        claims.push(ReadOnlyClaim {
                            slot,
                            name: name.to_string_lossy().into_owned(),
                            state: probed.state,
                            record_state: probed.record_state,
                            record: probed.record,
                            detail: probed.detail,
                        });
                    } else {
                        unknown_detail.get_or_insert_with(|| {
                            "claim changed or vanished during probe".to_owned()
                        });
                    }
                }
            }
            Ok((_, _, true)) => {
                unknown_detail.get_or_insert_with(|| {
                    format!("nest directory exceeds {READ_ONLY_MAX_DIR_ENTRIES} entries")
                });
            }
            Err(error) => {
                unknown_detail.get_or_insert_with(|| format!("nest: {error}"));
            }
        },
        Ok(None) => {}
        Err(error) => {
            unknown_detail.get_or_insert_with(|| format!("nest: {error}"));
        }
    }

    drop(ledger_guard);

    let (waiters, _, waiting_err) = probe_waiters(&pool_dir);
    if let Some(error) = waiting_err {
        unknown_detail.get_or_insert(error);
    }

    let has_unknown = unknown_detail.is_some()
        || slots.iter().any(|s| s.state == ProbeState::Unknown)
        || claims.iter().any(|c| c.state == ProbeState::Unknown)
        || waiters.iter().any(|w| w.state == ProbeState::Unknown);
    let has_busy = slots.iter().any(|s| s.state == ProbeState::Busy)
        || claims.iter().any(|c| c.state == ProbeState::Busy)
        || waiters.iter().any(|w| w.state == ProbeState::Busy);
    let is_empty = ledger_state == ProbeState::NoRecord
        && capacity.is_none()
        && slots.is_empty()
        && claims.is_empty()
        && waiters.is_empty();
    let missing_slot = slots.iter().any(|s| s.state == ProbeState::NoRecord);

    let (state, detail) = if has_unknown {
        (ProbeState::Unknown, unknown_detail)
    } else if is_empty {
        (
            ProbeState::NoRecord,
            Some("no capacity or slot files exist".to_owned()),
        )
    } else if ledger_state != ProbeState::Free {
        (
            ProbeState::Unknown,
            Some("ledger.lock does not exist".to_owned()),
        )
    } else if capacity.is_none() {
        (
            ProbeState::Unknown,
            Some("capacity file does not exist".to_owned()),
        )
    } else if missing_slot {
        (
            ProbeState::Unknown,
            Some("one or more slot files do not exist".to_owned()),
        )
    } else if recorded_high.is_none() {
        (
            ProbeState::Unknown,
            Some("high_water file does not exist".to_owned()),
        )
    } else if has_busy {
        (ProbeState::Busy, None)
    } else {
        (ProbeState::Free, None)
    };

    ReadOnlyPool {
        pool: pool_name,
        state,
        ledger: ledger_state,
        ledger_file: None,
        capacity,
        check_slot,
        slots,
        claims,
        waiters,
        detail,
    }
}

fn probe_waiters(pool_dir: &Dir) -> (Vec<ReadOnlyWaiter>, bool, Option<String>) {
    let mut waiters = Vec::new();
    match sub(pool_dir, "waiting") {
        Ok(Some(waiting_dir)) => match census_entries(&waiting_dir) {
            Ok((device, mut entries, false)) => {
                let mut detail = None;
                entries.sort();
                for (name, ino) in entries {
                    if !name.to_str().is_some_and(canonical_pid) {
                        let reason = if name.to_str().is_some_and(canonical_temp) {
                            "waiter publication temporary present"
                        } else {
                            "unrecognized waiter name"
                        };
                        detail.get_or_insert_with(|| reason.to_owned());
                        continue;
                    }
                    crate::fault::pause("census.waiter-probe");
                    if let Some(probed) = probe_lock_file(&waiting_dir, &name, Some((device, ino)))
                    {
                        waiters.push(ReadOnlyWaiter {
                            name: name.to_string_lossy().into_owned(),
                            state: probed.state,
                            record_state: probed.record_state,
                            record: probed.record,
                            detail: probed.detail,
                        });
                    } else {
                        detail.get_or_insert_with(|| {
                            "waiter changed or vanished during probe".to_owned()
                        });
                    }
                }
                (waiters, true, detail)
            }
            Ok((_, _, true)) => (
                waiters,
                true,
                Some(format!(
                    "waiting directory exceeds {READ_ONLY_MAX_DIR_ENTRIES} entries"
                )),
            ),
            Err(error) => (waiters, true, Some(format!("waiting: {error}"))),
        },
        Ok(None) => (waiters, false, None),
        Err(error) => (waiters, false, Some(format!("waiting: {error}"))),
    }
}

/// Probes a waiter-only queue (`slots/space`) read-only at one instant.
/// Never creates files, removes stale waiter records, or locks `ledger.lock`.
/// Checks `ledger.lock` presence and readability separately from lock status.
#[must_use]
pub fn read_only_wait_queue(dir: &Path) -> ReadOnlyPool {
    let pool_name = dir
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let empty =
        |state: ProbeState, ledger: ProbeState, ledger_file: FilePresence, detail: String| {
            ReadOnlyPool {
                pool: pool_name.clone(),
                state,
                ledger,
                ledger_file: Some(ledger_file),
                capacity: None,
                check_slot: None,
                slots: Vec::new(),
                claims: Vec::new(),
                waiters: Vec::new(),
                detail: Some(detail),
            }
        };

    let pool_dir = match census_pool(dir) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return empty(
                ProbeState::NoRecord,
                ProbeState::NoRecord,
                FilePresence::Absent,
                "pool directory does not exist".to_owned(),
            );
        }
        Err(error) => {
            return empty(
                ProbeState::Unknown,
                ProbeState::Unknown,
                FilePresence::Unknown,
                error.to_string(),
            );
        }
    };

    let (ledger, ledger_file) = match pool_dir.open_existing(OsStr::new("ledger.lock"), false) {
        Ok(None) => (ProbeState::NoRecord, FilePresence::Absent),
        Ok(Some(_file)) => (ProbeState::Unknown, FilePresence::Readable),
        Err(_) => (ProbeState::Unknown, FilePresence::Unreadable),
    };

    let (waiters, waiting_exists, unknown_detail) = probe_waiters(&pool_dir);
    let has_unknown =
        unknown_detail.is_some() || waiters.iter().any(|w| w.state == ProbeState::Unknown);
    let has_busy = waiters.iter().any(|w| w.state == ProbeState::Busy);
    let (state, detail) = if has_unknown {
        (ProbeState::Unknown, unknown_detail)
    } else if has_busy {
        (ProbeState::Busy, None)
    } else if !waiting_exists {
        (
            ProbeState::NoRecord,
            Some("waiting directory does not exist".to_owned()),
        )
    } else {
        (ProbeState::Free, None)
    };

    ReadOnlyPool {
        pool: pool_name,
        state,
        ledger,
        ledger_file: Some(ledger_file),
        capacity: None,
        check_slot: None,
        slots: Vec::new(),
        claims: Vec::new(),
        waiters,
        detail,
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Decoded, Entry, canonical_claim, canonical_slot, decode, encode, publish_claim,
        remove_stale_temps,
    };
    use std::fs;

    #[test]
    fn records_round_trip_and_reject_damage() {
        let entry = Entry {
            pid: 42,
            cwd: "x".repeat(10_000),
            generation: 7,
            ..Entry::default()
        };
        let record = encode(&entry).unwrap();
        assert_eq!(record.len(), super::RECORD);
        let Decoded::Valid(back) = decode(&record) else {
            panic!("a good record didn't decode");
        };
        assert_eq!((back.pid, back.generation), (42, 7));
        assert!(back.cwd.len() < 4096);
        let mut torn = record.clone();
        torn[super::HEADER + 3] ^= 0xff;
        assert_eq!(decode(&torn), Decoded::Torn);
        assert_eq!(decode(&[0u8; 64]), Decoded::Empty);
        assert_eq!(decode(b"{\"pid\":1}"), Decoded::Legacy(Some(vec![1])));
        assert_eq!(
            decode(b"{\"pid\":7,\"since\":0,\"cwd\":\"/\",\"command\":\"build\",\"pool\":\"build\"}\0\0"),
            Decoded::Legacy(Some(vec![7]))
        );
        assert_eq!(
            decode(b"{\"pid\":7,\"child_pid\":9}"),
            Decoded::Legacy(Some(vec![7, 9]))
        );
        assert_eq!(decode(b"{\"pid\""), Decoded::Legacy(None));
        assert_eq!(decode(b"FERRICR2\xff\xff"), Decoded::Torn);
    }

    #[test]
    fn oversized_fields_are_clamped_without_looping() {
        let entry = Entry {
            command: "x".repeat(5000),
            cwd: "\u{1}".repeat(5000),
            ..Entry::default()
        };
        let record = encode(&entry).unwrap();
        let Decoded::Valid(back) = decode(&record) else {
            panic!("an oversized entry didn't encode to a valid record");
        };
        assert!(back.command.len() <= 256);
    }

    #[test]
    fn a_claim_never_replaces_another_with_the_same_pid() {
        // A live claim from pid 42 under generation 7 (its shim died; its
        // holder still keeps it). A new nested build that reused pid 42
        // claims the same slot: both claims must stay.
        let dir = tempfile::tempdir().unwrap();
        let entry = Entry {
            pid: 42,
            generation: 7,
            ..Entry::default()
        };
        let first = publish_claim(dir.path(), 0, &entry).unwrap();
        let second = publish_claim(dir.path(), 0, &entry).unwrap();
        let names: Vec<_> = fs::read_dir(dir.path().join("nest"))
            .unwrap()
            .flatten()
            .map(|i| i.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 2, "{names:?}");
        assert!(
            names.iter().all(|n| canonical_claim(n).is_some()),
            "{names:?}"
        );
        drop((first, second));
        // A temporary file a crash left is cleared by the next exclusive scan.
        fs::write(dir.path().join("nest/.tmp.1.1"), "").unwrap();
        remove_stale_temps(&dir.path().join("nest"));
        assert!(!dir.path().join("nest/.tmp.1.1").exists());
    }

    #[test]
    fn only_canonical_names_count() {
        assert_eq!(canonical_slot("slot-3"), Some(3));
        assert_eq!(canonical_slot("slot-03"), None);
        assert_eq!(canonical_slot("slot-+3"), None);
        assert_eq!(canonical_slot("slot-3.nest"), None);
        assert_eq!(canonical_claim("0-123-456"), Some((0, 123, 456)));
        assert_eq!(canonical_claim("00-123-456"), None);
        assert_eq!(canonical_claim("0-123"), None);
    }

    #[test]
    fn refused_filesystems() {
        assert!(super::filesystem_refused_by_name("nfs"));
        assert!(super::filesystem_refused_by_name("smbfs"));
        assert!(super::filesystem_refused_by_name("macfuse"));
        assert!(!super::filesystem_refused_by_name("apfs"));
        assert!(super::filesystem_refused_by_name("afs"));
        assert_eq!(super::filesystem_refused_by_magic(0x6969), Some("NFS"));
        assert_eq!(super::filesystem_refused_by_magic(0x6b41_4653), Some("AFS"));
        assert_eq!(
            super::filesystem_refused_by_magic(0x0bd0_0bd0),
            Some("Lustre")
        );
        assert_eq!(
            super::filesystem_refused_by_magic(0x00c3_6400),
            Some("CephFS")
        );
        assert_eq!(super::filesystem_refused_by_magic(0xef53), None);
    }
}
