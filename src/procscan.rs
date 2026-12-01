//! Whether any process uses a directory tree: its executable or its current
//! directory under it. Phase 05's pruner asks this before it deletes a
//! target it renamed aside (executables and cwds) and before it trims items
//! from a target (executables only).
//!
//! macOS uses `proc_listallpids`, `proc_pidpath` and
//! `proc_pidinfo(PROC_PIDVNODEPATHINFO)`; Linux uses `/proc`.

use std::io;
use std::path::{Path, PathBuf};

/// How a process uses a path under one of the scanned roots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Use {
    /// Its executable is under a root. On macOS, when the executable's file
    /// was deleted, this can also be any file mapped into the process.
    Executable {
        /// The process.
        pid: i32,
        /// The file, as the kernel reports it.
        path: PathBuf,
    },
    /// Its current directory is under a root.
    Cwd {
        /// The process.
        pid: i32,
        /// Its current directory, as the kernel reports it.
        path: PathBuf,
    },
    /// A live process of this user whose executable (or, when cwds are
    /// scanned, cwd) could not be read. It counts as in use.
    Uninspectable {
        /// The process.
        pid: i32,
        /// What failed.
        error: String,
    },
}

impl Use {
    /// The process this use belongs to.
    #[must_use]
    pub fn pid(&self) -> i32 {
        match self {
            Self::Executable { pid, .. }
            | Self::Cwd { pid, .. }
            | Self::Uninspectable { pid, .. } => *pid,
        }
    }
}

/// A process using a path under any of `roots`: its executable under one of
/// them, or (with `cwds`) its current directory under one of them. A root
/// itself counts as under it. `Ok(None)` means no process uses them.
///
/// The roots are canonicalized first (macOS `/tmp` is `/private/tmp`), and
/// each process path is matched against them by whole components. The
/// kernel reports a path by the current name of its directory, so a target
/// renamed aside is found under its new name. On Linux a path that ends in
/// ` (deleted)` (its file was unlinked) is also matched without that suffix.
///
/// Every process is checked, this one included, and pid 0 (the macOS
/// kernel) is not. A definite use ([`Use::Executable`], [`Use::Cwd`]) is
/// returned before an [`Use::Uninspectable`] one found earlier.
///
/// On macOS `proc_pidpath` can't name an executable whose file was deleted
/// (a running app after an update). The scan then reads the paths of the
/// process's file-backed memory regions (`PROC_PIDREGIONPATHINFO`), which
/// still name the deleted file, and matches every one of them.
///
/// When a path of a process can't be read:
/// - A process of another user (such as root) is **skipped**. Without
///   privilege the kernel hides those paths (macOS refuses another user's
///   cwd; Linux hides another user's `exe` and `cwd`), and the system always
///   runs such processes, so counting them would block every prune. This is
///   a limit, not a proof: a process of another user that can reach the
///   target's files (for example `sudo target/debug/x`) is not seen unless
///   the kernel shows its paths anyway. Paths of other users that *can* be
///   read (macOS shows every executable) are checked like any other.
/// - A process that is gone or a zombie is not in use: it exited during the
///   scan, and an exited process holds no executable or cwd. The errno alone
///   (`ESRCH`, `ENOENT`) is not taken as proof: macOS returns `ESRCH` for a
///   process that is exiting but not yet a zombie, so the scan checks. A
///   live process of this user gets up to about 150 ms to finish exiting,
///   and is read again after each wait.
/// - A live process of this user counts as in use ([`Use::Uninspectable`]),
///   and so does a live process whose user can't be read. "This user" means
///   that the process runs as this process's effective uid: on macOS its
///   real uid (from `kinfo_proc`); on Linux its real and effective uids
///   both (from `/proc/<pid>/status`), else the owner of `/proc/<pid>`. A
///   process that changed its effective uid (a `sudo` this user started)
///   is another user's, whose paths the kernel hides. A non-dumpable
///   process that runs fully as this user (such as `ssh-agent`) still
///   counts as in use.
/// - Linux kernel threads have no executable or cwd and are skipped.
///
/// # Errors
///
/// A root can't be canonicalized (for example it doesn't exist), or the
/// process list can't be read.
pub fn in_use(roots: &[&Path], cwds: bool) -> io::Result<Option<Use>> {
    let roots = roots
        .iter()
        .map(|root| {
            std::fs::canonicalize(root).map_err(|error| {
                io::Error::new(
                    error.kind(),
                    format!("cannot canonicalize {}: {error}", root.display()),
                )
            })
        })
        .collect::<io::Result<Vec<_>>>()?;
    if roots.is_empty() {
        return Ok(None);
    }
    // SAFETY: geteuid has no arguments and cannot fail.
    let me = unsafe { libc::geteuid() };
    let mut unreadable = None;
    let pids = sys::pids()?;
    // This process is running: a list without it is a failed read, never
    // proof that no process uses the roots.
    let own = i32::try_from(std::process::id()).unwrap_or(0);
    if !pids.contains(&own) {
        return Err(io::Error::other(
            "the process list is incomplete (it doesn't list this process)",
        ));
    }
    for pid in pids {
        match inspect(pid, &roots, cwds, me) {
            Some(found @ Use::Uninspectable { .. }) => {
                unreadable.get_or_insert(found);
            }
            Some(found) => return Ok(Some(found)),
            None => {}
        }
    }
    // Debug builds only: the contract tests of the lease and the prune
    // steps run on hosts whose own processes can't be read (a Linux
    // `systemd --user` isn't dumpable). They test those steps, not this
    // scan. Release builds never read the fault.
    if crate::fault::active("procscan-skip-uninspectable") {
        return Ok(None);
    }
    Ok(unreadable)
}

/// How `pid` uses the roots, if at all.
fn inspect(pid: i32, roots: &[PathBuf], cwds: bool, me: u32) -> Option<Use> {
    let mut delay = std::time::Duration::from_millis(5);
    let mut attempts = 0;
    loop {
        let error = match read(pid, roots, cwds) {
            Ok(found) => return found,
            Err(error) => error,
        };
        if gone(pid) {
            return None;
        }
        match sys::same_user(pid, me) {
            Some(false) => return None,
            Some(true) if attempts == 5 => {
                return Some(Use::Uninspectable {
                    pid,
                    error: format!("{error} ({})", sys::describe(pid)),
                });
            }
            None if attempts == 5 => {
                return Some(Use::Uninspectable {
                    pid,
                    error: format!("{error}; its user is unknown"),
                });
            }
            Some(true) | None => {}
        }
        // Maybe it is exiting: give it time to become a zombie.
        std::thread::sleep(delay);
        delay *= 2;
        attempts += 1;
    }
}

/// One read of `pid`'s paths: the use found, or what couldn't be read.
fn read(pid: i32, roots: &[PathBuf], cwds: bool) -> Result<Option<Use>, String> {
    let mut failed = None;
    match sys::images(pid) {
        Ok(paths) => {
            if let Some(path) = paths.into_iter().find(|path| under(path, roots)) {
                return Ok(Some(Use::Executable { pid, path }));
            }
        }
        Err(error) => failed = Some(format!("cannot read executable: {error}")),
    }
    if cwds {
        match sys::cwd(pid) {
            Ok(path) if under(&path, roots) => return Ok(Some(Use::Cwd { pid, path })),
            Ok(_) => {}
            Err(error) => {
                failed.get_or_insert(format!("cannot read cwd: {error}"));
            }
        }
    }
    failed.map_or(Ok(None), Err)
}

/// Whether `pid` has exited (gone, a zombie) or is a kernel thread.
fn gone(pid: i32) -> bool {
    !crate::procinfo::alive(pid) || crate::procinfo::is_zombie(pid) || sys::kernel_thread(pid)
}

/// Whether `path` is one of `roots` or under one, by whole components. Also
/// tries `path` without Linux's ` (deleted)` suffix (macOS never adds it,
/// and a real name with that suffix only adds a match).
fn under(path: &Path, roots: &[PathBuf]) -> bool {
    use std::os::unix::ffi::OsStrExt as _;

    let stripped = path
        .as_os_str()
        .as_bytes()
        .strip_suffix(b" (deleted)")
        .map(|bytes| Path::new(std::ffi::OsStr::from_bytes(bytes)));
    roots.iter().any(|root| {
        path.starts_with(root) || stripped.is_some_and(|stripped| stripped.starts_with(root))
    })
}

#[cfg(target_os = "macos")]
mod sys {
    use std::ffi::OsString;
    use std::io;
    use std::os::unix::ffi::OsStringExt as _;
    use std::path::PathBuf;

    /// The last OS error, or `what` when the call set no errno.
    fn last_error(what: &str) -> io::Error {
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            None | Some(0) => io::Error::other(what.to_owned()),
            Some(_) => error,
        }
    }

    /// `proc_listallpids(buffer, bytes)`. libproc's wrapper returns 0, not
    /// -1, when the call fails, so errno (cleared first) tells a failure
    /// from an empty answer.
    fn list_all(buffer: *mut libc::c_void, bytes: libc::c_int) -> io::Result<usize> {
        // SAFETY: this thread's errno storage.
        unsafe { *libc::__error() = 0 };
        // SAFETY: the caller's buffer is writable for `bytes` bytes (or null
        // with 0, which asks only for an estimate).
        let mut got = unsafe { libc::proc_listallpids(buffer, bytes) };
        // Debug builds only: the call fails as the wrapper reports it.
        if crate::fault::active("proc-listallpids-error") {
            got = 0;
            // SAFETY: this thread's errno storage.
            unsafe { *libc::__error() = libc::EPERM };
        }
        // SAFETY: this thread's errno storage.
        let code = unsafe { *libc::__error() };
        if got < 0 || (got == 0 && code != 0) {
            return Err(last_error("proc_listallpids failed"));
        }
        Ok(usize::try_from(got).unwrap_or(0))
    }

    /// Every positive pid (`proc_listallpids`). Pid 0 is the kernel.
    pub(super) fn pids() -> io::Result<Vec<i32>> {
        let estimate = list_all(std::ptr::null_mut(), 0)?;
        let mut capacity = estimate + 64;
        loop {
            let mut pids = vec![0_i32; capacity];
            let bytes = libc::c_int::try_from(capacity * std::mem::size_of::<i32>())
                .map_err(|_| io::Error::other("process list too large"))?;
            // `pids` is writable for `bytes` bytes. The call returns the
            // number of pids it wrote.
            let count = list_all(pids.as_mut_ptr().cast(), bytes)?;
            // A full buffer may have cut the list short: grow and ask again.
            if count < capacity {
                pids.truncate(count);
                pids.retain(|&pid| pid > 0);
                return Ok(pids);
            }
            capacity *= 2;
        }
    }

    /// The executable of `pid` (`proc_pidpath`). When that fails (its file
    /// was deleted), every file mapped into it ([`mapped`]).
    pub(super) fn images(pid: i32) -> io::Result<Vec<PathBuf>> {
        let error = match exe(pid) {
            Ok(path) => return Ok(vec![path]),
            Err(error) => error,
        };
        match mapped(pid) {
            Ok(paths) if !paths.is_empty() => Ok(paths),
            Ok(_) => Err(io::Error::new(
                error.kind(),
                format!("{error}; no file-backed regions"),
            )),
            Err(region) => Err(io::Error::new(
                error.kind(),
                format!("{error}; regions: {region}"),
            )),
        }
    }

    fn exe(pid: i32) -> io::Result<PathBuf> {
        let mut buffer = vec![0_u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        let size = u32::try_from(buffer.len()).map_err(|_| io::Error::other("buffer too large"))?;
        // SAFETY: `buffer` is writable for `size` bytes, and `proc_pidpath`
        // writes at most that many.
        let length = unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), size) };
        if length <= 0 {
            return Err(last_error("proc_pidpath returned no path"));
        }
        buffer.truncate(usize::try_from(length).unwrap_or(0));
        path(buffer).ok_or_else(|| io::Error::other("proc_pidpath returned an empty path"))
    }

    /// `struct proc_regioninfo` (`<sys/proc_info.h>`); libc doesn't export it.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct RegionInfo {
        pri_protection: u32,
        pri_max_protection: u32,
        pri_inheritance: u32,
        pri_flags: u32,
        pri_offset: u64,
        pri_behavior: u32,
        pri_user_wired_count: u32,
        pri_user_tag: u32,
        pri_pages_resident: u32,
        pri_pages_shared_now_private: u32,
        pri_pages_swapped_out: u32,
        pri_pages_dirtied: u32,
        pri_ref_count: u32,
        pri_shadow_depth: u32,
        pri_share_mode: u32,
        pri_private_pages_resident: u32,
        pri_shared_pages_resident: u32,
        pri_obj_id: u32,
        pri_depth: u32,
        pri_address: u64,
        pri_size: u64,
    }

    /// `struct proc_regionwithpathinfo`.
    #[repr(C)]
    #[derive(Clone, Copy)]
    struct RegionWithPath {
        prinfo: RegionInfo,
        vip: libc::vnode_info_path,
    }

    // The size the kernel returns for this flavor (checked on macOS 26).
    const _: () = assert!(std::mem::size_of::<RegionWithPath>() == 1272);

    /// `PROC_PIDREGIONPATHINFO`: the region at or above an address.
    const PROC_PIDREGIONPATHINFO: libc::c_int = 8;

    /// The paths of the files mapped into `pid`, in address order (the
    /// executable comes first, before dyld). Region paths still name a file
    /// that was deleted.
    fn mapped(pid: i32) -> io::Result<Vec<PathBuf>> {
        let size = libc::c_int::try_from(std::mem::size_of::<RegionWithPath>())
            .map_err(|_| io::Error::other("record size out of range"))?;
        let mut paths: Vec<PathBuf> = Vec::new();
        let mut address = 0_u64;
        let mut first = true;
        loop {
            // SAFETY: an all-zero C struct is a valid output buffer.
            let mut info: RegionWithPath = unsafe { std::mem::zeroed() };
            // SAFETY: `info` is writable for `size` bytes.
            let got = unsafe {
                libc::proc_pidinfo(
                    pid,
                    PROC_PIDREGIONPATHINFO,
                    address,
                    (&raw mut info).cast(),
                    size,
                )
            };
            if got != size {
                let error = last_error("proc_pidinfo returned no region");
                // EINVAL after a region: no region above `address`.
                if !first && error.raw_os_error() == Some(libc::EINVAL) {
                    return Ok(paths);
                }
                return Err(error);
            }
            first = false;
            if let Some(found) = path(row_bytes(&info.vip.vip_path))
                && paths.last() != Some(&found)
            {
                paths.push(found);
            }
            match info.prinfo.pri_address.checked_add(info.prinfo.pri_size) {
                Some(next) if next > address => address = next,
                _ => return Ok(paths),
            }
        }
    }

    /// The bytes of libc's `vip_path` (a MAXPATHLEN array split into 32 rows
    /// of 32).
    fn row_bytes(rows: &[[libc::c_char; 32]; 32]) -> Vec<u8> {
        rows.as_flattened().iter().map(|&c| c as u8).collect()
    }

    /// The path in `bytes` up to its first NUL, or `None` when empty.
    fn path(mut bytes: Vec<u8>) -> Option<PathBuf> {
        if let Some(end) = bytes.iter().position(|&byte| byte == 0) {
            bytes.truncate(end);
        }
        (!bytes.is_empty()).then(|| PathBuf::from(OsString::from_vec(bytes)))
    }

    /// The current directory of `pid` (`PROC_PIDVNODEPATHINFO`).
    pub(super) fn cwd(pid: i32) -> io::Result<PathBuf> {
        // SAFETY: an all-zero C struct is a valid output buffer.
        let mut info: libc::proc_vnodepathinfo = unsafe { std::mem::zeroed() };
        let size = libc::c_int::try_from(std::mem::size_of::<libc::proc_vnodepathinfo>())
            .map_err(|_| io::Error::other("record size out of range"))?;
        // SAFETY: `info` is writable for `size` bytes.
        let got = unsafe {
            libc::proc_pidinfo(
                pid,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                (&raw mut info).cast(),
                size,
            )
        };
        if got <= 0 {
            return Err(last_error("proc_pidinfo returned no vnode paths"));
        }
        if got != size {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("short proc_vnodepathinfo ({got} of {size} bytes)"),
            ));
        }
        let bytes = row_bytes(&info.pvi_cdir.vip_path);
        if !bytes.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "unterminated cwd path",
            ));
        }
        path(bytes).ok_or_else(|| io::Error::other("empty cwd path"))
    }

    /// Whether `pid`'s real uid is `me`; `None` if it can't be read.
    pub(super) fn same_user(pid: i32, me: u32) -> Option<bool> {
        crate::procinfo::uid(pid).map(|uid| uid == me)
    }

    /// `pid`'s real uid, for an error message.
    pub(super) fn describe(pid: i32) -> String {
        crate::procinfo::uid(pid)
            .map_or_else(|| "uid unknown".to_owned(), |uid| format!("uid {uid}"))
    }

    /// macOS lists no kernel threads as processes.
    pub(super) fn kernel_thread(_pid: i32) -> bool {
        false
    }
}

#[cfg(target_os = "linux")]
mod sys {
    use std::io;
    use std::path::PathBuf;

    /// Every pid in `/proc`.
    pub(super) fn pids() -> io::Result<Vec<i32>> {
        // Debug builds only: a list that came back empty.
        if crate::fault::active("proc-listallpids-error") {
            return Ok(Vec::new());
        }
        let mut pids = Vec::new();
        for entry in std::fs::read_dir("/proc")? {
            let entry = entry?;
            if let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<i32>().ok())
                .filter(|&pid| pid > 0)
            {
                pids.push(pid);
            }
        }
        Ok(pids)
    }

    /// The executable of `pid` (`/proc/<pid>/exe`).
    pub(super) fn images(pid: i32) -> io::Result<Vec<PathBuf>> {
        std::fs::read_link(format!("/proc/{pid}/exe")).map(|path| vec![path])
    }

    /// The current directory of `pid` (`/proc/<pid>/cwd`).
    pub(super) fn cwd(pid: i32) -> io::Result<PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/cwd"))
    }

    /// Whether `pid` runs fully as `me`: its real **and** effective uids
    /// are `me`; `None` if they can't be read. `/proc/<pid>/status` is
    /// readable even when the process is not dumpable, whose `/proc/<pid>`
    /// belongs to root. A process that changed its effective uid (a `sudo`
    /// this user started runs as root) is another user's, as the kernel
    /// treats it: this user can't read its paths.
    pub(super) fn same_user(pid: i32, me: u32) -> Option<bool> {
        let uids = std::fs::read_to_string(format!("/proc/{pid}/status"))
            .ok()
            .and_then(|text| {
                let line = text.lines().find_map(|line| line.strip_prefix("Uid:"))?;
                line.split_whitespace()
                    .map(|uid| uid.parse::<u32>().ok())
                    .collect::<Option<Vec<_>>>()
                    .filter(|uids| uids.len() >= 2)
            });
        match uids {
            Some(uids) => Some(uids[0] == me && uids[1] == me),
            None => crate::procinfo::uid(pid).map(|uid| uid == me),
        }
    }

    /// `Name` and `Uid` of `pid`, for an error message.
    pub(super) fn describe(pid: i32) -> String {
        let text = std::fs::read_to_string(format!("/proc/{pid}/status")).unwrap_or_default();
        let field = |key: &str| {
            text.lines()
                .find_map(|line| line.strip_prefix(key))
                .map_or_else(String::new, |v| {
                    v.split_whitespace().collect::<Vec<_>>().join(" ")
                })
        };
        format!("name {}, uids {}", field("Name:"), field("Uid:"))
    }

    /// `PF_KTHREAD` in the flags field of `/proc/<pid>/stat`.
    pub(super) fn kernel_thread(pid: i32) -> bool {
        const PF_KTHREAD: u64 = 0x0020_0000;
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|text| {
                let close = text.rfind(')')?;
                text[close + 1..]
                    .split_whitespace()
                    .nth(6)?
                    .parse::<u64>()
                    .ok()
            })
            .is_some_and(|flags| flags & PF_KTHREAD != 0)
    }
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
mod sys {
    use std::io;
    use std::path::PathBuf;

    fn unsupported() -> io::Error {
        io::Error::new(
            io::ErrorKind::Unsupported,
            "process scans are supported on macOS and Linux",
        )
    }

    pub(super) fn pids() -> io::Result<Vec<i32>> {
        Err(unsupported())
    }

    pub(super) fn images(_pid: i32) -> io::Result<Vec<PathBuf>> {
        Err(unsupported())
    }

    pub(super) fn cwd(_pid: i32) -> io::Result<PathBuf> {
        Err(unsupported())
    }

    pub(super) fn describe(_pid: i32) -> String {
        String::new()
    }

    pub(super) fn same_user(_pid: i32, _me: u32) -> Option<bool> {
        None
    }

    pub(super) fn kernel_thread(_pid: i32) -> bool {
        false
    }
}
