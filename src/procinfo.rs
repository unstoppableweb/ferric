//! Process facts: liveness, start time, the process table and descendants.
//! macOS uses `sysctl(KERN_PROC_*)`; Linux uses `/proc`.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;

/// One process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Proc {
    /// Its pid.
    pub pid: i32,
    /// Its parent's pid.
    pub ppid: i32,
    /// Its start time, from the same process-table record as `pid` and
    /// `ppid` (0 if the record had none), so the three describe one process.
    pub start: u64,
}

/// Whether `pid` exists (`kill(pid, 0)` succeeds or fails with `EPERM`).
#[must_use]
pub fn alive(pid: i32) -> bool {
    crate::sig::exists(pid)
}

/// A value identifying when `pid` started (macOS `p_starttime` in µs; Linux
/// `/proc/<pid>/stat` field 22 in clock ticks), so a reused pid can be told
/// from the original. `None` if it is gone.
#[must_use]
pub fn start_time(pid: i32) -> Option<u64> {
    if pid <= 0 {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        let bytes = macos::process(pid).ok()?;
        macos::start_time(&bytes)
    }
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        linux::parse_stat(&text).map(|(_, start)| start)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

/// The parent process of `pid`.
#[must_use]
pub fn parent(pid: i32) -> Option<i32> {
    if pid <= 0 {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        let bytes = macos::process(pid).ok()?;
        macos::parent(&bytes)
    }
    #[cfg(target_os = "linux")]
    {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        linux::parent(&text)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

/// The ppid chain above `pid`, excluding `pid` and including pid 1 when
/// reached. A parent of 0 terminates the chain without including 0.
///
/// # Errors
///
/// A parent lookup fails before the chain reaches 1 or 0, or the chain is
/// longer than 512 entries.
pub fn ancestors(pid: i32) -> std::io::Result<Vec<i32>> {
    if pid < 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "pid must not be negative",
        ));
    }
    let mut result = Vec::new();
    let mut current = pid;
    for _ in 0..512 {
        if current <= 1 {
            return Ok(result);
        }
        let ppid = parent(current).ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("could not read parent of process {current}"),
            )
        })?;
        if ppid < 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("invalid parent pid {ppid} for process {current}"),
            ));
        }
        if ppid == 0 {
            return Ok(result);
        }
        result.push(ppid);
        if ppid == 1 {
            return Ok(result);
        }
        current = ppid;
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "process ancestor chain exceeds 512 entries",
    ))
}

/// The `(device, inode)` identity of `pid`'s executable.
#[must_use]
pub fn exe_id(pid: i32) -> Option<(u64, u64)> {
    use std::os::unix::fs::MetadataExt as _;

    // Linux: stat through the magic link, which names the running image
    // even after its file was replaced or deleted.
    #[cfg(target_os = "linux")]
    let metadata = std::fs::metadata(format!("/proc/{pid}/exe")).ok()?;
    #[cfg(not(target_os = "linux"))]
    let metadata = std::fs::metadata(exe(pid)?).ok()?;
    Some((metadata.dev(), metadata.ino()))
}

/// Whether `pid` is a zombie process.
#[must_use]
pub fn is_zombie(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        let Some(bytes) = macos::process(pid).ok() else {
            return false;
        };
        macos::is_zombie(&bytes)
    }
    #[cfg(target_os = "linux")]
    {
        let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        linux::is_zombie(&text)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        false
    }
}

/// Whether `pid` is stopped (job-control stop, such as after SIGSTOP). A
/// stopped process can't fork, exec or call `setsid` until it continues.
#[must_use]
pub fn is_stopped(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    #[cfg(target_os = "macos")]
    {
        let Some(bytes) = macos::process(pid).ok() else {
            return false;
        };
        macos::is_stopped(&bytes)
    }
    #[cfg(target_os = "linux")]
    {
        let Ok(text) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        linux::is_stopped(&text)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        false
    }
}

/// Whether `pid` is still the same non-zombie process that started at
/// `start`. An inspection error reads as `false`: callers that must not
/// act on a failed read use [`status`].
#[must_use]
pub fn running(pid: i32, start: u64) -> bool {
    matches!(status(pid, start), Status::Running)
}

/// What one inspection of a registered process (pid and start time) found.
#[derive(Debug)]
pub enum Status {
    /// The same process, alive.
    Running,
    /// The same process, exited but not yet reaped.
    Zombie,
    /// No process has that pid: positive evidence it is gone.
    Gone,
    /// The pid now belongs to a process with another start time: the
    /// registered one is gone and its pid was reused.
    Mismatch,
    /// The process table could not be read: nothing is known.
    Error(std::io::Error),
}

/// Inspects the process registered as `pid` started at `start`, telling a
/// failed read ([`Status::Error`]) from positive evidence that it is gone.
#[must_use]
pub fn status(pid: i32, start: u64) -> Status {
    if pid <= 0 || start == 0 {
        return Status::Error(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "no identity to inspect",
        ));
    }
    if crate::fault::active("inspect-error") {
        return Status::Error(std::io::Error::other("injected inspection error"));
    }
    #[cfg(target_os = "macos")]
    {
        match macos::process_opt(pid) {
            Ok(None) => Status::Gone,
            Ok(Some(bytes)) => match macos::start_time(&bytes) {
                Some(found) if found != start => Status::Mismatch,
                Some(_) if macos::is_zombie(&bytes) => Status::Zombie,
                Some(_) => Status::Running,
                None => Status::Error(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "process record without a start time",
                )),
            },
            Err(error) => Status::Error(error),
        }
    }
    #[cfg(target_os = "linux")]
    {
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(text) => match linux::parse_stat(&text) {
                Some((_, found)) if found != start => Status::Mismatch,
                Some(_) if linux::is_zombie(&text) => Status::Zombie,
                Some(_) => Status::Running,
                None => Status::Error(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!("unparsable /proc/{pid}/stat"),
                )),
            },
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(libc::ESRCH) =>
            {
                Status::Gone
            }
            Err(error) => Status::Error(error),
        }
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Status::Error(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "process inspection is supported on macOS and Linux",
        ))
    }
}

/// One process instance, read from a single kernel record so the fields
/// describe the same process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ident {
    /// Its pid.
    pub pid: i32,
    /// Its current parent.
    pub ppid: i32,
    /// Its process group.
    pub pgid: i32,
    /// Its real user id.
    pub uid: u32,
    /// Its start time, in [`start_time`]'s units.
    pub start: u64,
    /// macOS: the kernel's 64-bit unique process id, never reused (0 on
    /// Linux).
    pub uniq: u64,
    /// macOS: the unique id of the parent that forked it, which the kernel
    /// keeps when the process is reparented (0 on Linux).
    pub puniq: u64,
    /// macOS: the pid version, which changes at every exec and which audit
    /// tokens carry (0 on Linux).
    pub version: i32,
    /// macOS: the pid version its parent had when it forked this process.
    /// It survives reparenting *and* exec, unlike `puniq`, which an exec
    /// after reparenting resets to launchd's (0 on Linux).
    pub orig_pversion: i32,
}

/// The current [`Ident`] of `pid`: `Ok(None)` when no process has that pid.
///
/// # Errors
///
/// The record could not be read.
pub fn ident(pid: i32) -> std::io::Result<Option<Ident>> {
    if pid <= 0 {
        return Ok(None);
    }
    #[cfg(target_os = "macos")]
    {
        macos::ident(pid)
    }
    #[cfg(target_os = "linux")]
    {
        let text = match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(text) => text,
            Err(error)
                if error.kind() == std::io::ErrorKind::NotFound
                    || error.raw_os_error() == Some(libc::ESRCH) =>
            {
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let Some((ppid, pgid, start)) = linux::ident_fields(&text) else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("unparsable /proc/{pid}/stat"),
            ));
        };
        let uid = uid(pid).unwrap_or(u32::MAX);
        Ok(Some(Ident {
            pid,
            ppid,
            pgid,
            uid,
            start,
            uniq: 0,
            puniq: 0,
            version: 0,
            orig_pversion: 0,
        }))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "process inspection is supported on macOS and Linux",
        ))
    }
}

/// What [`signal`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sent {
    /// The signal reached that very process.
    Delivered,
    /// That process is gone; nothing was signalled.
    Gone,
}

/// Sends `sig` to the process instance `who`, and never to another process
/// that reused its pid. There is no check-to-kill window: macOS delivers
/// through an audit token (pid plus pid version), which the kernel refuses
/// once the version changed; Linux opens a pidfd, checks the start time of
/// the process it names, then signals through it.
///
/// # Errors
///
/// The process could not be inspected or signalled (for example: no pidfd
/// support on an old Linux kernel).
pub fn signal(who: &Ident, sig: i32) -> std::io::Result<Sent> {
    #[cfg(target_os = "macos")]
    {
        macos::signal(who, sig)
    }
    #[cfg(target_os = "linux")]
    {
        linux::signal(who, sig)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = (who, sig);
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "identity-bound signals are supported on macOS and Linux",
        ))
    }
}

/// [`signal`], bound to `who`'s exact exec image: on macOS the audit token
/// carries `who.version` as read, and an exec since (a new version) makes
/// the kernel refuse it ([`Sent::Gone`]), never a retry on the new image.
/// The dyld watchdog kills with it, on the evidence of one image only. On
/// Linux, as [`signal`] (a pidfd has no exec version).
///
/// # Errors
///
/// As [`signal`].
pub fn signal_exact(who: &Ident, sig: i32) -> std::io::Result<Sent> {
    #[cfg(target_os = "macos")]
    {
        macos::signal_exact(who, sig)
    }
    #[cfg(not(target_os = "macos"))]
    {
        signal(who, sig)
    }
}

/// The pids whose current parent is `pid`.
///
/// # Errors
///
/// The process table could not be read.
pub fn child_pids(pid: i32) -> std::io::Result<Vec<i32>> {
    #[cfg(target_os = "macos")]
    {
        macos::child_pids(pid)
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(all()?
            .into_iter()
            .filter(|p| p.ppid == pid && p.pid != pid)
            .map(|p| p.pid)
            .collect())
    }
}

/// The argument vector of `pid` (macOS `KERN_PROCARGS2`, Linux
/// `/proc/<pid>/cmdline`).
#[must_use]
pub fn argv(pid: i32) -> Option<Vec<std::ffi::OsString>> {
    if pid <= 0 {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        macos::argv(pid)
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt as _;
        let bytes = std::fs::read(format!("/proc/{pid}/cmdline")).ok()?;
        Some(
            bytes
                .split(|&b| b == 0)
                .filter(|part| !part.is_empty())
                .map(|part| std::ffi::OsStr::from_bytes(part).to_os_string())
                .collect(),
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// The environment `pid` was started with (macOS `KERN_PROCARGS2`, Linux
/// `/proc/<pid>/environ`), as `KEY=value` entries.
#[must_use]
pub fn environ(pid: i32) -> Option<Vec<std::ffi::OsString>> {
    if pid <= 0 {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        macos::environ(pid)
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::ffi::OsStrExt as _;
        let bytes = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
        Some(
            bytes
                .split(|&b| b == 0)
                .filter(|part| !part.is_empty())
                .map(|part| std::ffi::OsStr::from_bytes(part).to_os_string())
                .collect(),
        )
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// The session of `pid` (Linux, from `/proc/<pid>/stat`).
#[cfg(target_os = "linux")]
#[must_use]
pub fn session(pid: i32) -> Option<i32> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let close = text.rfind(')')?;
    text[close + 1..].split_whitespace().nth(3)?.parse().ok()
}

/// The real user id of `pid`.
#[must_use]
pub fn uid(pid: i32) -> Option<u32> {
    if pid <= 0 {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        // The sysctl record works for any user's process, unlike
        // proc_pidinfo.
        macos::process_opt(pid)
            .ok()
            .flatten()
            .and_then(|bytes| macos::ruid(&bytes))
    }
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::metadata(format!("/proc/{pid}"))
            .ok()
            .map(|m| m.uid())
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// The process group of `pid`.
#[must_use]
pub fn pgid(pid: i32) -> Option<i32> {
    // macOS's getpgid refuses a process in another session; the sysctl
    // record has no such limit.
    #[cfg(target_os = "macos")]
    if let Some(group) = macos::process(pid)
        .ok()
        .and_then(|bytes| macos::pgid(&bytes))
    {
        return Some(group);
    }
    #[cfg(unix)]
    {
        // SAFETY: getpgid only reads process metadata for the supplied pid.
        let group = unsafe { libc::getpgid(pid) };
        (group != -1).then_some(group)
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        None
    }
}

/// The pids of the processes in process group `pgid`.
///
/// macOS asks the kernel once (`proc_listpids`, `PROC_PGRP_ONLY`), which
/// lists the group under the process-list lock: a member that forks and
/// then exits can't hide its child from that one list. Linux reads `/proc`
/// one process at a time, so it has no such guarantee.
///
/// # Errors
///
/// The process table cannot be read.
pub fn group_members(pgid: i32) -> std::io::Result<Vec<i32>> {
    #[cfg(target_os = "macos")]
    {
        macos::group_members(pgid)
    }
    #[cfg(target_os = "linux")]
    {
        linux::group_members(pgid)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pgid;
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "process enumeration is supported on macOS and Linux",
        ))
    }
}

/// Whether this process's group holds a process, other than this one and
/// `exclude`, that started at or after `since` (the build root's start, in
/// [`start_time`]'s units): a build process the build's last snapshot
/// missed. Every build process started then or later, and its children
/// stay in the group, even reparented, so a fork-and-exit chain can't slip
/// out between snapshots. Fails closed: an unreadable list or record, a
/// list without this process, or an unknown start, counts as such a
/// process. A member that is gone when
/// its record is read may have forked first: the group is listed again (3
/// lists at most, then it counts).
#[must_use]
pub fn group_has_younger(since: u64, exclude: &[i32]) -> bool {
    // SAFETY: getpgrp has no arguments and cannot fail.
    let group = unsafe { libc::getpgrp() };
    let me = i32::try_from(std::process::id()).unwrap_or(0);
    for _ in 0..3 {
        // This process is in its own group: a list without it is a failed
        // read, never an empty group.
        let members = match group_members(group) {
            Ok(members) if members.contains(&me) => members,
            _ => return true,
        };
        let mut vanished = false;
        for pid in members {
            if pid == me || exclude.contains(&pid) {
                continue;
            }
            match ident(pid) {
                Ok(Some(found)) if found.start != 0 && found.start < since => {}
                Ok(None) => vanished = true,
                Ok(Some(_)) | Err(_) => return true,
            }
        }
        if !vanished {
            return false;
        }
    }
    true
}

/// Every process (pid, ppid).
///
/// # Errors
///
/// The process table cannot be read.
pub fn all() -> std::io::Result<Vec<Proc>> {
    #[cfg(target_os = "macos")]
    {
        macos::all()
    }
    #[cfg(target_os = "linux")]
    {
        linux::all()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Err(std::io::Error::new(
            std::io::ErrorKind::Unsupported,
            "process enumeration is supported on macOS and Linux",
        ))
    }
}

/// The live descendants of `pid` (not `pid` itself), parents before children.
#[must_use]
pub fn descendants(pid: i32) -> Vec<i32> {
    let Ok(processes) = all() else {
        return Vec::new();
    };
    let mut children: HashMap<i32, Vec<i32>> = HashMap::new();
    for process in processes {
        if process.pid != pid {
            children.entry(process.ppid).or_default().push(process.pid);
        }
    }

    let mut result = Vec::new();
    let mut seen = HashSet::new();
    let mut queue = VecDeque::from([pid]);
    seen.insert(pid);
    while let Some(parent) = queue.pop_front() {
        if let Some(descendants) = children.get(&parent) {
            for &child in descendants {
                if seen.insert(child) {
                    result.push(child);
                    queue.push_back(child);
                }
            }
        }
    }
    result
}

/// The live descendants of `pid` (not `pid` itself), with their start times,
/// parents before children.
///
/// # Errors
///
/// The process table cannot be read.
pub fn descendants_checked(pid: i32) -> std::io::Result<Vec<(i32, u64)>> {
    let processes = all()?;
    // Each start time comes from the same record as its pid and ppid, so a
    // pid reused after the snapshot can't take the original's identity.
    let mut children: HashMap<i32, Vec<(i32, u64)>> = HashMap::new();
    for process in processes {
        if process.pid != pid {
            children
                .entry(process.ppid)
                .or_default()
                .push((process.pid, process.start));
        }
    }

    let mut result = Vec::new();
    let mut seen = HashSet::new();
    let mut queue = VecDeque::from([pid]);
    seen.insert(pid);
    while let Some(parent) = queue.pop_front() {
        if let Some(descendants) = children.get(&parent) {
            for &(child, start) in descendants {
                if seen.insert(child) {
                    if start != 0 {
                        result.push((child, start));
                    }
                    queue.push_back(child);
                }
            }
        }
    }
    Ok(result)
}

/// The session id of `pid` (`getsid`), `None` if it is gone.
#[must_use]
pub fn sid(pid: i32) -> Option<i32> {
    if pid <= 0 {
        return None;
    }
    // SAFETY: getsid takes a pid and returns -1 on error; no pointers.
    let sid = unsafe { libc::getsid(pid) };
    (sid >= 0).then_some(sid)
}

/// The executable of `pid` (macOS `proc_pidpath`, Linux `/proc/<pid>/exe`).
#[must_use]
pub fn exe(pid: i32) -> Option<PathBuf> {
    if pid <= 0 {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        let mut buffer = vec![0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        // SAFETY: `buffer` is writable for its full length and `proc_pidpath`
        // writes at most the supplied size for the positive pid.
        let length = unsafe {
            libc::proc_pidpath(
                pid,
                buffer.as_mut_ptr().cast(),
                buffer.len().try_into().ok()?,
            )
        };
        if length <= 0 {
            return None;
        }
        buffer.truncate(length as usize);
        let end = buffer
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(buffer.len());
        buffer.truncate(end);
        Some(PathBuf::from(std::ffi::OsString::from_vec(buffer)))
    }
    #[cfg(target_os = "linux")]
    {
        std::fs::read_link(format!("/proc/{pid}/exe")).ok()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = pid;
        None
    }
}

/// How many of this process's ancestors may be ferric.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AncestorCount {
    /// Ancestors proven to run this very executable (device and inode).
    pub ferric: u32,
    /// Ancestors whose executable could not be identified. They count as
    /// ferric: an unknown identity is never taken as proof of not-ferric.
    pub unknown: u32,
}

impl AncestorCount {
    /// The depth these ancestors prove (an over-count when some are unknown,
    /// which only makes the guard refuse sooner).
    #[must_use]
    pub fn depth(self) -> u32 {
        self.ferric.saturating_add(self.unknown)
    }
}

/// Counts the ancestors of this process that run the same executable as
/// this ferric process. Fails closed: the walk must reach pid 1 (or 0), and
/// an ancestor whose executable can't be identified counts as ferric unless
/// trustworthy kernel metadata rules it out (pid 1, or another real user
/// id: a same-user loop can't change uid, since ferric isn't setuid).
///
/// # Errors
///
/// The current executable or the ancestor chain cannot be read, or the
/// chain is longer than the walk's limit.
pub fn ferric_ancestors() -> std::io::Result<AncestorCount> {
    use std::os::unix::fs::MetadataExt as _;

    if crate::fault::active("ancestors-error") {
        return Err(std::io::Error::other("injected ancestor-walk error"));
    }
    let current_exe = std::env::current_exe()?;
    let metadata = std::fs::metadata(current_exe)?;
    let identity = (metadata.dev(), metadata.ino());
    let pid = i32::try_from(std::process::id()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "current pid is out of range",
        )
    })?;
    // SAFETY: getuid has no arguments and cannot fail.
    let me = unsafe { libc::getuid() };
    let mut count = AncestorCount {
        ferric: 0,
        unknown: 0,
    };
    for ancestor in ancestors(pid)? {
        if ancestor == 1 {
            continue;
        }
        let unidentified = crate::fault::active("ancestors-unknown");
        match exe_id(ancestor).filter(|_| !unidentified) {
            Some(id) if id == identity => count.ferric += 1,
            Some(_) => {}
            None if uid(ancestor).is_some_and(|uid| uid != me) => {}
            None => count.unknown += 1,
        }
    }
    Ok(count)
}

#[cfg(target_os = "macos")]
mod macos {
    use super::Proc;
    use std::io;

    // libc does not expose Apple's kinfo_proc. The kernel ABI on supported
    // 64-bit macOS uses these record offsets from sys/sysctl.h and sys/proc.h.
    const KINFO_PROC_SIZE: usize = 648;
    const PID_OFFSET: usize = 40;
    const START_TIME_OFFSET: usize = 0;
    const P_STAT_OFFSET: usize = PID_OFFSET - std::mem::size_of::<i32>();
    const PPID_OFFSET: usize = 560;

    fn process_name(kind: libc::c_int, pid: libc::c_int) -> [libc::c_int; 4] {
        [libc::CTL_KERN, libc::KERN_PROC, kind, pid]
    }

    fn query(name: &mut [libc::c_int], output: &mut [u8]) -> io::Result<usize> {
        let mut length = output.len();
        // SAFETY: `name` is a valid sysctl MIB, and `output` is writable for
        // `length` bytes; the final null arguments request no new value.
        let result = unsafe {
            libc::sysctl(
                name.as_mut_ptr(),
                name.len() as libc::c_uint,
                output.as_mut_ptr().cast(),
                &mut length,
                std::ptr::null_mut(),
                0,
            )
        };
        if result == -1 {
            Err(io::Error::last_os_error())
        } else {
            Ok(length)
        }
    }

    pub(super) fn process(pid: i32) -> io::Result<Vec<u8>> {
        process_opt(pid)?
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("no process {pid}")))
    }

    /// The `kinfo_proc` record of `pid`; `Ok(None)` when the kernel reports
    /// no such process (an empty answer, which is positive evidence).
    pub(super) fn process_opt(pid: i32) -> io::Result<Option<Vec<u8>>> {
        let mut name = process_name(libc::KERN_PROC_PID, pid);
        let mut bytes = vec![0; KINFO_PROC_SIZE];
        let length = query(&mut name, &mut bytes)?;
        if length == 0 {
            return Ok(None);
        }
        if length < KINFO_PROC_SIZE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "short kinfo_proc response",
            ));
        }
        bytes.truncate(KINFO_PROC_SIZE);
        Ok(Some(bytes))
    }

    /// `struct proc_uniqidentifierinfo` (`<sys/proc_info.h>`, private in the
    /// public SDK; layout checked by a probe on macOS 26).
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct UniqInfo {
        uuid: [u8; 16],
        uniqueid: u64,
        puniqueid: u64,
        idversion: i32,
        orig_ppidversion: i32,
        reserve3: u64,
        reserve4: u64,
    }

    /// `struct proc_bsdinfowithuniqid`.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct BsdInfoWithUniq {
        bsd: libc::proc_bsdinfo,
        uniq: UniqInfo,
    }

    /// `PROC_PIDT_BSDINFOWITHUNIQID`.
    const PROC_PIDT_BSDINFOWITHUNIQID: libc::c_int = 18;
    /// `PROC_PPID_ONLY` for `proc_listpids`.
    const PROC_PPID_ONLY: u32 = 6;
    /// `PROC_PGRP_ONLY` for `proc_listpids`.
    const PROC_PGRP_ONLY: u32 = 2;

    unsafe extern "C" {
        fn proc_listpids(
            kind: u32,
            typeinfo: u32,
            buffer: *mut libc::c_void,
            buffersize: libc::c_int,
        ) -> libc::c_int;
    }

    pub(super) fn ident(pid: i32) -> io::Result<Option<super::Ident>> {
        // SAFETY: an all-zero C struct is a valid output buffer.
        let mut info: BsdInfoWithUniq = unsafe { std::mem::zeroed() };
        let size = libc::c_int::try_from(std::mem::size_of::<BsdInfoWithUniq>())
            .map_err(|_| io::Error::other("record size out of range"))?;
        // SAFETY: `info` is writable for `size` bytes.
        let got = unsafe {
            libc::proc_pidinfo(
                pid,
                PROC_PIDT_BSDINFOWITHUNIQID,
                0,
                (&raw mut info).cast(),
                size,
            )
        };
        if got == size {
            let start = info
                .bsd
                .pbi_start_tvsec
                .checked_mul(1_000_000)
                .and_then(|us| us.checked_add(info.bsd.pbi_start_tvusec))
                .unwrap_or(0);
            return Ok(Some(super::Ident {
                pid,
                ppid: i32::try_from(info.bsd.pbi_ppid).unwrap_or(0),
                pgid: i32::try_from(info.bsd.pbi_pgid).unwrap_or(0),
                uid: info.bsd.pbi_ruid,
                start,
                uniq: info.uniq.uniqueid,
                puniq: info.uniq.puniqueid,
                version: info.uniq.idversion,
                orig_pversion: info.uniq.orig_ppidversion,
            }));
        }
        let error = io::Error::last_os_error();
        // ESRCH (or an empty answer): no such process. Anything else is a
        // failed read, never evidence.
        if got == 0 && matches!(error.raw_os_error(), Some(libc::ESRCH) | None | Some(0)) {
            return match process_opt(pid)? {
                None => Ok(None),
                Some(_) => Err(io::Error::other(format!(
                    "process {pid} exists but its identity can't be read"
                ))),
            };
        }
        Err(error)
    }

    pub(super) fn signal(who: &super::Ident, sig: i32) -> io::Result<super::Sent> {
        // A changed pid version with the same unique id means the process
        // exec'd between the read and the signal: read again and retry.
        for _ in 0..4 {
            let Some(current) = ident(who.pid)? else {
                return Ok(super::Sent::Gone);
            };
            if current.uniq != who.uniq || current.start != who.start {
                return Ok(super::Sent::Gone);
            }
            let rc = crate::sig::send_by_audit_token(who.pid, current.version, sig)?;
            match rc {
                0 => return Ok(super::Sent::Delivered),
                libc::ESRCH => {}
                code => return Err(io::Error::from_raw_os_error(code)),
            }
        }
        Ok(super::Sent::Gone)
    }

    pub(super) fn signal_exact(who: &super::Ident, sig: i32) -> io::Result<super::Sent> {
        // That exact image: the version as read, never refreshed.
        match crate::sig::send_by_audit_token(who.pid, who.version, sig)? {
            0 => Ok(super::Sent::Delivered),
            libc::ESRCH => Ok(super::Sent::Gone),
            code => Err(io::Error::from_raw_os_error(code)),
        }
    }

    pub(super) fn child_pids(pid: i32) -> io::Result<Vec<i32>> {
        let mut pids = list_pids(PROC_PPID_ONLY, pid)?;
        pids.retain(|&child| child != pid);
        Ok(pids)
    }

    pub(super) fn group_members(pgid: i32) -> io::Result<Vec<i32>> {
        list_pids(PROC_PGRP_ONLY, pgid)
    }

    /// `proc_listpids(kind, id)`: one kernel call, retried with a larger
    /// buffer until the whole list fits.
    fn list_pids(kind: u32, id: i32) -> io::Result<Vec<i32>> {
        let typeinfo = u32::try_from(id)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "negative id"))?;
        let mut capacity = 64usize;
        loop {
            let mut pids = vec![0i32; capacity];
            let bytes = libc::c_int::try_from(capacity * std::mem::size_of::<i32>())
                .map_err(|_| io::Error::other("child list too large"))?;
            // libproc's wrapper returns 0, not -1, when the call fails, so
            // errno (cleared first) tells a failure from an empty list.
            // SAFETY: this thread's errno storage.
            unsafe { *libc::__error() = 0 };
            // SAFETY: `pids` is writable for `bytes` bytes.
            let mut got = unsafe { proc_listpids(kind, typeinfo, pids.as_mut_ptr().cast(), bytes) };
            // Debug builds only: the call fails as the wrapper reports it.
            if crate::fault::active("proc-listpids-error") {
                got = 0;
                // SAFETY: this thread's errno storage.
                unsafe { *libc::__error() = libc::EPERM };
            }
            // SAFETY: this thread's errno storage.
            let code = unsafe { *libc::__error() };
            if got < 0 || (got == 0 && code != 0) {
                return Err(io::Error::from_raw_os_error(code));
            }
            let count = usize::try_from(got).unwrap_or(0) / std::mem::size_of::<i32>();
            if count < capacity {
                pids.truncate(count);
                pids.retain(|&listed| listed > 0);
                return Ok(pids);
            }
            capacity *= 4;
        }
    }

    pub(super) fn argv(pid: i32) -> Option<Vec<std::ffi::OsString>> {
        procargs(pid).map(|(argv, _)| argv)
    }

    pub(super) fn environ(pid: i32) -> Option<Vec<std::ffi::OsString>> {
        procargs(pid).map(|(_, env)| env)
    }

    /// (argv, environment) from `KERN_PROCARGS2`.
    fn procargs(pid: i32) -> Option<(Vec<std::ffi::OsString>, Vec<std::ffi::OsString>)> {
        use std::os::unix::ffi::OsStrExt as _;
        let mut name = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
        let mut size = 0usize;
        // SAFETY: a null output asks only for the size.
        let rc = unsafe {
            libc::sysctl(
                name.as_mut_ptr(),
                3,
                std::ptr::null_mut(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || size < 4 {
            return None;
        }
        let mut buffer = vec![0u8; size];
        // SAFETY: `buffer` is writable for `size` bytes.
        let rc = unsafe {
            libc::sysctl(
                name.as_mut_ptr(),
                3,
                buffer.as_mut_ptr().cast(),
                &mut size,
                std::ptr::null_mut(),
                0,
            )
        };
        if rc != 0 || size < 4 {
            return None;
        }
        buffer.truncate(size);
        let argc = usize::try_from(i32::from_ne_bytes(buffer[..4].try_into().ok()?)).ok()?;
        // After argc: the exec path, NUL padding, then argc strings.
        let rest = &buffer[4..];
        let path_end = rest.iter().position(|&b| b == 0)?;
        let mut at = path_end;
        while rest.get(at) == Some(&0) {
            at += 1;
        }
        let mut parts = rest[at..].split(|&b| b == 0);
        let args: Vec<_> = parts
            .by_ref()
            .take(argc)
            .map(|part| std::ffi::OsStr::from_bytes(part).to_os_string())
            .collect();
        if args.len() != argc {
            return None;
        }
        let env = parts
            .take_while(|part| !part.is_empty())
            .map(|part| std::ffi::OsStr::from_bytes(part).to_os_string())
            .collect();
        Some((args, env))
    }

    pub(super) fn start_time(bytes: &[u8]) -> Option<u64> {
        if bytes.len() < START_TIME_OFFSET + std::mem::size_of::<libc::timeval>() {
            return None;
        }
        // SAFETY: the size check above covers the timeval and an unaligned
        // read is used because the input is a byte buffer.
        let timeval = unsafe {
            std::ptr::read_unaligned(
                bytes
                    .as_ptr()
                    .add(START_TIME_OFFSET)
                    .cast::<libc::timeval>(),
            )
        };
        let seconds: u64 = timeval.tv_sec.try_into().ok()?;
        let micros: u64 = timeval.tv_usec.try_into().ok()?;
        seconds.checked_mul(1_000_000)?.checked_add(micros)
    }

    fn fields(bytes: &[u8]) -> Option<(i32, i32)> {
        if bytes.len() < KINFO_PROC_SIZE {
            return None;
        }
        // SAFETY: both offsets are within a complete kinfo_proc record. Use
        // unaligned reads because this view is a byte slice.
        let pid = unsafe { std::ptr::read_unaligned(bytes.as_ptr().add(PID_OFFSET).cast::<i32>()) };
        // SAFETY: PPID_OFFSET is within a complete kinfo_proc record.
        let ppid =
            unsafe { std::ptr::read_unaligned(bytes.as_ptr().add(PPID_OFFSET).cast::<i32>()) };
        Some((pid, ppid))
    }

    /// `kp_eproc.e_pgid`: the `pid_t` right after `e_ppid` in `struct eproc`
    /// (`<sys/sysctl.h>`). libc doesn't export `kinfo_proc` for macOS.
    const PGID_OFFSET: usize = PPID_OFFSET + 4;

    /// The process group from a `kinfo_proc` record. Unlike `getpgid`, this
    /// also works for a process in another session (a detached daemon).
    pub(super) fn pgid(bytes: &[u8]) -> Option<i32> {
        if bytes.len() < PGID_OFFSET + std::mem::size_of::<i32>() {
            return None;
        }
        // SAFETY: the size check covers the field; unaligned read from bytes.
        Some(unsafe { std::ptr::read_unaligned(bytes.as_ptr().add(PGID_OFFSET).cast::<i32>()) })
    }

    /// `kp_eproc.e_pcred.p_ruid`: `struct eproc` starts at `PPID_OFFSET -
    /// 264` (sizeof `struct extern_proc`); `e_pcred` sits 16 bytes in, and
    /// `p_ruid` follows its 72-byte lock and its ucred pointer.
    const RUID_OFFSET: usize = PPID_OFFSET - 264 + 16 + 72 + 8;

    pub(super) fn ruid(bytes: &[u8]) -> Option<u32> {
        if bytes.len() < RUID_OFFSET + std::mem::size_of::<u32>() {
            return None;
        }
        // SAFETY: the size check covers the field; unaligned read from bytes.
        Some(unsafe { std::ptr::read_unaligned(bytes.as_ptr().add(RUID_OFFSET).cast::<u32>()) })
    }

    pub(super) fn parent(bytes: &[u8]) -> Option<i32> {
        fields(bytes).map(|(_, ppid)| ppid)
    }

    pub(super) fn is_zombie(bytes: &[u8]) -> bool {
        bytes.get(P_STAT_OFFSET) == Some(&5) // SZOMB
    }

    pub(super) fn is_stopped(bytes: &[u8]) -> bool {
        bytes.get(P_STAT_OFFSET) == Some(&4) // SSTOP
    }

    pub(super) fn all() -> io::Result<Vec<Proc>> {
        let mut name = process_name(libc::KERN_PROC_ALL, 0);
        // sysctl with a null output is the standard size query for this MIB.
        // SAFETY: `name` is a valid MIB; null output asks only for its size.
        let mut needed = 0_usize;
        let result = unsafe {
            libc::sysctl(
                name.as_mut_ptr(),
                name.len() as libc::c_uint,
                std::ptr::null_mut(),
                &mut needed,
                std::ptr::null_mut(),
                0,
            )
        };
        if result == -1 {
            return Err(io::Error::last_os_error());
        }

        loop {
            let capacity = needed.max(KINFO_PROC_SIZE);
            let mut bytes = vec![0_u8; capacity];
            match query(&mut name, &mut bytes) {
                Ok(length) if length <= capacity => {
                    bytes.truncate(length);
                    let (records, remainder) = bytes.as_chunks::<KINFO_PROC_SIZE>();
                    if !remainder.is_empty() {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "unaligned kinfo_proc table",
                        ));
                    }
                    return Ok(records
                        .iter()
                        .filter_map(|record| {
                            fields(&record[..]).map(|(pid, ppid)| Proc {
                                pid,
                                ppid,
                                start: start_time(&record[..]).unwrap_or(0),
                            })
                        })
                        .collect());
                }
                Ok(length) => needed = length,
                Err(error) if error.raw_os_error() == Some(libc::ENOMEM) => {
                    // The process table grew after the size query. Ask again.
                    let mut refreshed = 0_usize;
                    // SAFETY: same size-query contract as above.
                    let result = unsafe {
                        libc::sysctl(
                            name.as_mut_ptr(),
                            name.len() as libc::c_uint,
                            std::ptr::null_mut(),
                            &mut refreshed,
                            std::ptr::null_mut(),
                            0,
                        )
                    };
                    if result == -1 {
                        return Err(io::Error::last_os_error());
                    }
                    needed = refreshed.max(capacity.saturating_add(KINFO_PROC_SIZE));
                }
                Err(error) => return Err(error),
            }
        }
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::Proc;
    use std::io;

    fn stat_fields(text: &str) -> Option<(char, i32, u64)> {
        let close = text.rfind(')')?;
        let fields: Vec<_> = text[close + 1..].split_whitespace().collect();
        let state = fields.first()?.chars().next()?;
        let ppid = fields.get(1)?.parse().ok()?;
        let start = fields.get(19)?.parse().ok()?;
        Some((state, ppid, start))
    }

    /// (ppid, pgrp, start) from one `/proc/<pid>/stat` read.
    pub(super) fn ident_fields(text: &str) -> Option<(i32, i32, u64)> {
        let close = text.rfind(')')?;
        let fields: Vec<_> = text[close + 1..].split_whitespace().collect();
        let ppid = fields.get(1)?.parse().ok()?;
        let pgrp = fields.get(2)?.parse().ok()?;
        let start = fields.get(19)?.parse().ok()?;
        Some((ppid, pgrp, start))
    }

    pub(super) fn signal(who: &super::Ident, sig: i32) -> io::Result<super::Sent> {
        // `sig` opens the pidfd for the checked pid and keeps the two bound
        // (closed on drop, refusals included).
        let Some(pidfd) = crate::sig::Pidfd::open(who.pid)? else {
            return Ok(super::Sent::Gone);
        };
        // The fd names whatever process had the pid when it was opened: check
        // that it is still ours, then signal through the fd (no pid reuse).
        let ours = std::fs::read_to_string(format!("/proc/{}/stat", who.pid))
            .ok()
            .and_then(|text| parse_stat(&text))
            .is_some_and(|(_, start)| start == who.start);
        if ours && pidfd.send(sig)? {
            Ok(super::Sent::Delivered)
        } else {
            Ok(super::Sent::Gone)
        }
    }

    pub(super) fn parse_stat(text: &str) -> Option<(i32, u64)> {
        let (_, ppid, start) = stat_fields(text)?;
        Some((ppid, start))
    }

    pub(super) fn parent(text: &str) -> Option<i32> {
        stat_fields(text).map(|(_, ppid, _)| ppid)
    }

    pub(super) fn is_zombie(text: &str) -> bool {
        stat_fields(text).is_some_and(|(state, _, _)| state == 'Z')
    }

    pub(super) fn is_stopped(text: &str) -> bool {
        stat_fields(text).is_some_and(|(state, _, _)| state == 'T')
    }

    pub(super) fn group_members(pgid: i32) -> io::Result<Vec<i32>> {
        // Debug builds only: the list can't be read.
        if crate::fault::active("proc-listpids-error") {
            return Err(io::Error::from_raw_os_error(libc::EPERM));
        }
        let mut members = Vec::new();
        for entry in std::fs::read_dir("/proc")? {
            let entry = entry?;
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<i32>().ok())
            else {
                continue;
            };
            let Ok(text) = std::fs::read_to_string(entry.path().join("stat")) else {
                // Processes can disappear while /proc is being enumerated.
                continue;
            };
            if ident_fields(&text).is_some_and(|(_, group, _)| group == pgid) {
                members.push(pid);
            }
        }
        Ok(members)
    }

    pub(super) fn all() -> io::Result<Vec<Proc>> {
        let mut processes = Vec::new();
        for entry in std::fs::read_dir("/proc")? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            let Ok(pid) = name.parse::<i32>() else {
                continue;
            };
            let Ok(text) = std::fs::read_to_string(entry.path().join("stat")) else {
                // Processes can disappear while /proc is being enumerated.
                continue;
            };
            if let Some((ppid, start)) = parse_stat(&text) {
                processes.push(Proc { pid, ppid, start });
            }
        }
        Ok(processes)
    }
}

#[cfg(target_os = "macos")]
use std::os::unix::ffi::OsStringExt;
