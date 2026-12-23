//! File operations relative to directory descriptors that never follow a
//! symlink (phase 05). A pruner checks a path, then renames or deletes it.
//! By path, a process that swaps a parent directory for a symlink in
//! between could redirect that rename or delete outside the target. Here,
//! each directory is opened once, component by component with
//! `O_NOFOLLOW`, and every later operation is relative to that open
//! descriptor: it acts on the directory that was checked, whatever its
//! path names now.

use std::ffi::{CStr, CString, OsStr, OsString};
use std::io;
use std::os::fd::{AsFd, AsRawFd as _, BorrowedFd, FromRawFd as _, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Component, Path};

/// Armed by a contract test: the next [`Dir::sync_record`] fails (debug builds
/// only).
#[cfg(debug_assertions)]
pub(crate) static FAIL_NEXT_DIR_SYNC: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// An open directory, reached without following a symlink.
#[derive(Debug)]
pub struct Dir(OwnedFd);

impl AsFd for Dir {
    fn as_fd(&self) -> BorrowedFd<'_> {
        self.0.as_fd()
    }
}

fn cstr(name: &OsStr) -> io::Result<CString> {
    CString::new(name.as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a NUL byte in a name"))
}

/// A paced delete's callback: a file's allocated bytes, right before it
/// is unlinked (see [`Dir::remove_expected_paced`]).
pub type Step<'s> = dyn FnMut(u64) -> io::Result<()> + 's;
pub(crate) type Before<'s> = dyn FnMut() -> io::Result<()> + 's;

/// A single name (one component, not `.` or `..`).
fn single(name: &OsStr) -> io::Result<CString> {
    let mut parts = Path::new(name).components();
    match (parts.next(), parts.next()) {
        (Some(Component::Normal(_)), None) => cstr(name),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("{} is not a single name", Path::new(name).display()),
        )),
    }
}

const DIR_FLAGS: libc::c_int =
    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

/// What `fstatat` says about one entry (no symlink followed).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Stat {
    /// Device and inode.
    pub ids: (u64, u64),
    /// A directory (a symlink to one is not).
    pub is_dir: bool,
    /// A regular file (a symlink to one is not).
    pub is_file: bool,
    /// A symlink.
    pub is_link: bool,
    /// Allocated bytes (`st_blocks × 512`).
    pub bytes: u64,
    /// The last modification time.
    pub mtime: std::time::SystemTime,
    /// The logical size (`st_size`).
    pub size: u64,
}

impl Stat {
    fn from_raw(st: &libc::stat) -> Stat {
        #[allow(
            clippy::useless_conversion,
            reason = "the field types differ by platform"
        )]
        let ids = (u64::try_from(st.st_dev).unwrap_or(0), u64::from(st.st_ino));
        let kind = st.st_mode & libc::S_IFMT;
        Stat {
            ids,
            is_dir: kind == libc::S_IFDIR,
            is_file: kind == libc::S_IFREG,
            is_link: kind == libc::S_IFLNK,
            bytes: u64::try_from(st.st_blocks).unwrap_or(0).saturating_mul(512),
            size: u64::try_from(st.st_size).unwrap_or(0),
            mtime: {
                #[allow(
                    clippy::unnecessary_cast,
                    reason = "the field types differ by platform"
                )]
                let (secs, nanos) = (st.st_mtime as i64, st.st_mtime_nsec as i64);
                let nanos = u32::try_from(nanos.clamp(0, 999_999_999)).unwrap_or(0);
                if secs >= 0 {
                    std::time::UNIX_EPOCH + std::time::Duration::new(secs.unsigned_abs(), nanos)
                } else {
                    std::time::UNIX_EPOCH - std::time::Duration::from_secs(secs.unsigned_abs())
                }
            },
        }
    }
}

/// A removal that failed without removing any entries.
#[derive(Debug)]
struct RefusedBeforeRemoval(io::Error);

impl std::fmt::Display for RefusedBeforeRemoval {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.fmt(f)
    }
}

impl std::error::Error for RefusedBeforeRemoval {}

fn refused(error: io::Error) -> io::Error {
    io::Error::new(error.kind(), RefusedBeforeRemoval(error))
}

/// Returns true for a removal failure with no entries removed.
#[must_use]
pub fn is_refusal(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.is::<RefusedBeforeRemoval>())
}

pub(crate) enum Removal {
    Removed,
    AlreadyAbsent,
}

struct RemoveOps<'a, 's, 'b> {
    step: Option<&'a mut Step<'s>>,
    before: &'a mut Before<'b>,
    guard: Option<&'a mut (dyn FnMut() -> io::Result<()> + 's)>,
    on_unlinked: Option<&'a mut (dyn FnMut(u64) + 's)>,
}

impl Dir {
    /// Opens the absolute, canonical `path` as a directory: from `/`, one
    /// component at a time, never through a symlink at any level.
    ///
    /// # Errors
    ///
    /// `path` isn't absolute, or a component is missing, a symlink or not
    /// a directory.
    pub fn open(path: &Path) -> io::Result<Dir> {
        let mut parts = path.components();
        if parts.next() != Some(Component::RootDir) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} is not absolute", path.display()),
            ));
        }
        // SAFETY: a constant C string and flags.
        let fd = unsafe { libc::open(c"/".as_ptr(), DIR_FLAGS) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a new descriptor this function owns.
        let mut dir = Dir(unsafe { OwnedFd::from_raw_fd(fd) });
        for part in parts {
            match part {
                Component::Normal(name) => dir = dir.child(name)?,
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("{} is not canonical", path.display()),
                    ));
                }
            }
        }
        Ok(dir)
    }

    /// Opens `root`, then each component of `rel` below it, never through
    /// a symlink: the result is inside `root` by construction.
    ///
    /// # Errors
    ///
    /// A component is missing, a symlink or not a directory, or `rel`
    /// isn't a plain relative path.
    pub fn open_under(root: &Path, rel: &Path) -> io::Result<Dir> {
        let mut dir = Dir::open(root)?;
        for part in rel.components() {
            match part {
                Component::Normal(name) => dir = dir.child(name)?,
                Component::CurDir => {}
                _ => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!("{} is not a plain relative path", rel.display()),
                    ));
                }
            }
        }
        Ok(dir)
    }

    fn fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }

    /// The directory `name` in this one, never through a symlink.
    ///
    /// # Errors
    ///
    /// It can't be opened, or it is a symlink or not a directory.
    pub fn child(&self, name: &OsStr) -> io::Result<Dir> {
        let name = single(name)?;
        // SAFETY: a valid descriptor, C string and flags.
        let fd = unsafe { libc::openat(self.fd(), name.as_ptr(), DIR_FLAGS) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a new descriptor this function owns.
        Ok(Dir(unsafe { OwnedFd::from_raw_fd(fd) }))
    }

    /// `name`'s dev and inode, and whether it is a directory, without
    /// following a symlink. `Ok(None)` when it doesn't exist.
    ///
    /// # Errors
    ///
    /// It can't be read.
    pub fn ids(&self, name: &OsStr) -> io::Result<Option<((u64, u64), bool)>> {
        let name = single(name)?;
        // SAFETY: zeroed is a valid `stat` to fill.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: a valid descriptor, C string and output buffer.
        let rc =
            unsafe { libc::fstatat(self.fd(), name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
        if rc < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(error);
        }
        #[allow(
            clippy::useless_conversion,
            reason = "the field types differ by platform"
        )]
        let ids = (u64::try_from(st.st_dev).unwrap_or(0), u64::from(st.st_ino));
        Ok(Some((ids, (st.st_mode & libc::S_IFMT) == libc::S_IFDIR)))
    }

    /// `name`'s identity, kind and allocated blocks, without following a
    /// symlink (`fstatat`). `Ok(None)` when it doesn't exist.
    ///
    /// # Errors
    ///
    /// It can't be read.
    pub fn stat(&self, name: &OsStr) -> io::Result<Option<Stat>> {
        let name = single(name)?;
        // SAFETY: zeroed is a valid `stat` to fill.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: a valid descriptor, C string and output buffer.
        let rc =
            unsafe { libc::fstatat(self.fd(), name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) };
        if rc < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::NotFound {
                return Ok(None);
            }
            return Err(error);
        }
        Ok(Some(Stat::from_raw(&st)))
    }

    /// This directory's own identity, kind and allocated blocks (`fstat`
    /// on its descriptor).
    ///
    /// # Errors
    ///
    /// It can't be read.
    pub fn self_stat(&self) -> io::Result<Stat> {
        // SAFETY: zeroed is a valid `stat` to fill.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: a valid descriptor and output buffer.
        if unsafe { libc::fstat(self.fd(), &mut st) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Stat::from_raw(&st))
    }

    /// Whether this open directory is on an APFS volume.
    ///
    /// # Errors
    ///
    /// The file system type can't be read.
    pub fn is_apfs(&self) -> io::Result<bool> {
        #[cfg(target_os = "macos")]
        {
            // SAFETY: zeroed is a valid `statfs` to fill.
            let mut st: libc::statfs = unsafe { std::mem::zeroed() };
            // SAFETY: a valid descriptor and output buffer.
            if unsafe { libc::fstatfs(self.fd(), &mut st) } < 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: `f_fstypename` is a NUL-terminated C string.
            let name = unsafe { CStr::from_ptr(st.f_fstypename.as_ptr()) };
            Ok(name.to_bytes() == b"apfs")
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(false)
        }
    }

    /// Flushes this directory's entries to disk (`fsync` on its
    /// descriptor): a rename in it survives a system crash.
    ///
    /// # Errors
    ///
    /// The sync failed.
    pub fn sync(&self) -> io::Result<()> {
        // Debug builds only: a sync that fails (the durability tests).
        if crate::fault::active("fsat-sync-error") {
            return Err(io::Error::other("injected sync error"));
        }
        // SAFETY: a valid descriptor.
        if unsafe { libc::fsync(self.fd()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// [`Dir::sync`] for a registry record's directory: the same `fsync`,
    /// without the debug fault that tests the aside renames' syncs.
    ///
    /// # Errors
    ///
    /// The sync failed.
    pub fn sync_record(&self) -> io::Result<()> {
        // (Debug builds, the contract tests: this sync fails once, when a test
        // armed it, so the caller's handling of a real sync error runs.)
        #[cfg(debug_assertions)]
        if FAIL_NEXT_DIR_SYNC.swap(false, std::sync::atomic::Ordering::SeqCst) {
            return Err(io::Error::other("injected directory sync error"));
        }
        // SAFETY: a valid descriptor.
        if unsafe { libc::fsync(self.fd()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Renames `from` to `to`, both in this directory.
    ///
    /// # Errors
    ///
    /// The rename failed.
    pub fn rename(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        let (from, to) = (single(from)?, single(to)?);
        // SAFETY: valid descriptors and C strings.
        let rc = unsafe { libc::renameat(self.fd(), from.as_ptr(), self.fd(), to.as_ptr()) };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Renames `from` to `to` in this directory, never replacing an entry
    /// that is already at `to`: macOS `renameatx_np(RENAME_EXCL)`, Linux
    /// `renameat2(RENAME_NOREPLACE)`. An existing `to` is `AlreadyExists`.
    ///
    /// # Errors
    ///
    /// The rename failed, `to` exists, or this OS has no exclusive rename.
    pub fn rename_new(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        self.rename_new_into(from, self, to)
    }

    #[cfg(any(target_os = "macos", target_os = "linux"))]
    pub(crate) fn rename_new_into(&self, from: &OsStr, dir: &Dir, to: &OsStr) -> io::Result<()> {
        let (from, to) = (single(from)?, single(to)?);
        #[cfg(target_os = "macos")]
        // SAFETY: valid descriptors and C strings.
        let rc = unsafe {
            libc::renameatx_np(
                self.fd(),
                from.as_ptr(),
                dir.fd(),
                to.as_ptr(),
                libc::RENAME_EXCL,
            )
        };
        #[cfg(target_os = "linux")]
        // SAFETY: valid descriptors and C strings.
        let rc = unsafe {
            libc::renameat2(
                self.fd(),
                from.as_ptr(),
                dir.fd(),
                to.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    pub(crate) fn rename_new_into(&self, from: &OsStr, dir: &Dir, to: &OsStr) -> io::Result<()> {
        let _ = (from, dir, to);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no exclusive rename on this OS",
        ))
    }

    /// This directory's own dev and inode (by its descriptor).
    fn own_ids(&self) -> io::Result<(u64, u64)> {
        // SAFETY: zeroed is a valid `stat` to fill.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: a valid descriptor and output buffer.
        if unsafe { libc::fstat(self.fd(), &mut st) } < 0 {
            return Err(io::Error::last_os_error());
        }
        #[allow(
            clippy::useless_conversion,
            reason = "the field types differ by platform"
        )]
        Ok((u64::try_from(st.st_dev).unwrap_or(0), u64::from(st.st_ino)))
    }

    /// Deletes `name` in this directory, which must be the entry with dev
    /// and inode `expected`, and everything below it. For a directory, it
    /// is opened first and its identity is checked **on the open
    /// descriptor**, so a directory swapped in under that name is never
    /// emptied. Never follows a symlink.
    ///
    /// # Errors
    ///
    /// It isn't the expected entry, or something couldn't be read or
    /// deleted (what was deleted before stays deleted).
    pub fn remove_expected(&self, name: &OsStr, expected: (u64, u64)) -> io::Result<()> {
        self.remove_expected_paced(name, expected, None)
    }

    /// [`Dir::remove_expected`], and `step` is called with each file's
    /// allocated bytes right before that file is unlinked (the incremental
    /// sweep's batches, `crate::pace`). An error from `step` stops the
    /// delete before that file: what was deleted before stays deleted.
    ///
    /// # Errors
    ///
    /// As [`Dir::remove_expected`], or the error of `step`.
    pub fn remove_expected_paced<'s>(
        &self,
        name: &OsStr,
        expected: (u64, u64),
        step: Option<&mut Step<'s>>,
    ) -> io::Result<()> {
        self.remove_expected_outcome(name, expected, step)
            .map(|_| ())
    }

    pub(crate) fn remove_expected_outcome<'s>(
        &self,
        name: &OsStr,
        expected: (u64, u64),
        step: Option<&mut Step<'s>>,
    ) -> io::Result<Removal> {
        self.remove_expected_outcome_guarded(
            name,
            expected,
            step,
            None,
            (None, &mut || Ok(())),
            None,
        )
    }

    pub(crate) fn remove_expected_outcome_guarded<'s>(
        &self,
        name: &OsStr,
        expected: (u64, u64),
        step: Option<&mut Step<'s>>,
        guard: Option<&mut (dyn FnMut() -> io::Result<()> + 's)>,
        (priv_name, before): (Option<&OsStr>, &mut Before<'_>),
        on_unlinked: Option<&mut (dyn FnMut(u64) + 's)>,
    ) -> io::Result<Removal> {
        let mut unlinked = false;
        let mut ops = RemoveOps {
            step,
            before,
            guard,
            on_unlinked,
        };
        self.remove_expected_inner(name, expected, priv_name, &mut ops, &mut unlinked)
            .map_err(|error| {
                if unlinked || crate::pace::is_stop(&error) {
                    error
                } else {
                    refused(error)
                }
            })
    }

    fn remove_expected_inner(
        &self,
        name: &OsStr,
        expected: (u64, u64),
        priv_name: Option<&OsStr>,
        ops: &mut RemoveOps<'_, '_, '_>,
        unlinked: &mut bool,
    ) -> io::Result<Removal> {
        crate::fault::pause("fsat.before-lookup");
        let Some((ids, is_dir)) = self.ids(name)? else {
            return Ok(Removal::AlreadyAbsent);
        };
        if is_dir {
            crate::fault::pause("fsat.before-open");
            let child = self.child(name)?;
            if child.own_ids()? != expected {
                return Err(io::Error::other(format!(
                    "{} isn't the expected directory",
                    Path::new(name).display()
                )));
            }
            child.empty(ops, unlinked)?;
            crate::fault::pause("fsat.before-final-rmdir");
            if let Some(check) = ops.guard.as_deref_mut() {
                check()?;
            }
            (ops.before)()?;
            self.remove_verified_empty_dir(name, expected, priv_name)?;
        } else {
            if ids != expected {
                return Err(io::Error::other(format!(
                    "{} isn't the expected entry",
                    Path::new(name).display()
                )));
            }
            // A file: unlinked, never recursed into. If `name` changed into
            // a directory meanwhile, unlinkat refuses it.
            crate::fault::pause("fsat.before-unlink");
            let c = single(name)?;
            let bytes = if ops.step.is_some() || ops.on_unlinked.is_some() {
                self.allocated_at(&c)?
            } else {
                0
            };
            if let Some(step) = ops.step.as_deref_mut() {
                step(bytes)?;
            }
            (ops.before)()?;
            // SAFETY: a valid descriptor and C string.
            if unsafe { libc::unlinkat(self.fd(), c.as_ptr(), 0) } < 0 {
                return Err(io::Error::last_os_error());
            }
            *unlinked = true;
            if let Some(cb) = ops.on_unlinked.as_deref_mut() {
                cb(bytes);
            }
        }
        Ok(Removal::Removed)
    }

    /// Removes an empty child directory by verified identity: renames `name`
    /// to a pre-recorded (or fresh) private name in `self` (`RENAME_EXCL`),
    /// verifies that the renamed entry still has `expected`, and removes that
    /// private name. Restores `name` on mismatch, lookup error, or failed
    /// removal, surfacing any rollback error alongside the primary error.
    pub(crate) fn remove_verified_empty_dir(
        &self,
        name: &OsStr,
        expected: (u64, u64),
        recorded_priv: Option<&OsStr>,
    ) -> io::Result<()> {
        match self.ids(name)? {
            Some((now, true)) if now == expected => {}
            _ => {
                return Err(io::Error::other(format!(
                    "{} isn't the expected directory",
                    Path::new(name).display()
                )));
            }
        }
        let owned;
        let priv_name = match recorded_priv {
            Some(p) => p,
            None => {
                owned = std::ffi::OsString::from(format!(".ferric-rm-{}", random_hex()?));
                owned.as_os_str()
            }
        };
        self.rename_new(name, priv_name)?;
        crate::fault::pause("fsat.after-private-rename");
        let restore = |primary: io::Error| match self.rename_new(priv_name, name) {
            Ok(()) => primary,
            Err(rb) => io::Error::other(format!("{primary}; rollback failed: {rb}")),
        };
        match self.ids(priv_name) {
            Ok(Some((now, true))) if now == expected => self.remove_dir(priv_name).map_err(restore),
            Ok(_) => Err(restore(io::Error::other(format!(
                "{} changed before removal",
                Path::new(name).display()
            )))),
            Err(error) => Err(restore(error)),
        }
    }

    /// Deletes everything in this directory, through its descriptor. Never
    /// crosses into another file system: an entry on another device (a
    /// mount point) stops the delete.
    fn empty(&self, ops: &mut RemoveOps<'_, '_, '_>, unlinked: &mut bool) -> io::Result<()> {
        // The guard re-verifies the worktree identity once per directory level
        // before listing or unlinking entries (not once per unlink).
        if let Some(check) = ops.guard.as_deref_mut() {
            check()?;
        }
        let dev = self.own_ids()?.0;
        if crate::fault::active("fsat-remove-list-error") {
            return Err(io::Error::other("injected removal listing error"));
        }
        for entry in self.names()? {
            self.remove_tree(&entry, dev, ops, unlinked)?;
        }
        Ok(())
    }

    /// The allocated bytes of the entry `name` here (never through a
    /// symlink): what unlinking it frees, at most.
    fn allocated_at(&self, name: &std::ffi::CStr) -> io::Result<u64> {
        // SAFETY: zeroed is a valid `stat` to fill.
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: a valid descriptor, C string and output buffer.
        if unsafe { libc::fstatat(self.fd(), name.as_ptr(), &mut st, libc::AT_SYMLINK_NOFOLLOW) }
            < 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(u64::try_from(st.st_blocks).unwrap_or(0).saturating_mul(512))
    }

    /// Deletes `name` in this directory and, for a directory, everything
    /// below it, never following a symlink (a symlink is deleted itself).
    /// Used inside an aside copy that [`Dir::remove_expected`] opened.
    ///
    /// # Errors
    ///
    /// Something couldn't be read or deleted (what was deleted before it
    /// stays deleted).
    fn remove_tree(
        &self,
        name: &OsStr,
        dev: u64,
        ops: &mut RemoveOps<'_, '_, '_>,
        unlinked: &mut bool,
    ) -> io::Result<()> {
        let Some((ids, is_dir)) = self.ids(name)? else {
            return Ok(());
        };
        if ids.0 != dev {
            return Err(io::Error::other(format!(
                "{} is on another file system (a mount point): not deleted",
                Path::new(name).display()
            )));
        }
        let c = single(name)?;
        if is_dir {
            // Checked on the open descriptor: a directory swapped in under
            // this name between the stat and the open is never emptied.
            crate::fault::pause("fsat.nested-before-open");
            let child = self.child(name)?;
            if child.own_ids()? != ids {
                return Err(io::Error::other(format!(
                    "{} changed while it was being deleted",
                    Path::new(name).display()
                )));
            }
            child.empty(ops, unlinked)?;
            (ops.before)()?;
            // SAFETY: a valid descriptor and C string.
            if unsafe { libc::unlinkat(self.fd(), c.as_ptr(), libc::AT_REMOVEDIR) } < 0 {
                return Err(io::Error::last_os_error());
            }
            *unlinked = true;
        } else {
            let bytes = if ops.step.is_some() || ops.on_unlinked.is_some() {
                self.allocated_at(&c)?
            } else {
                0
            };
            if let Some(step) = ops.step.as_deref_mut() {
                step(bytes)?;
            }
            (ops.before)()?;
            // SAFETY: a valid descriptor and C string.
            if unsafe { libc::unlinkat(self.fd(), c.as_ptr(), 0) } < 0 {
                return Err(io::Error::last_os_error());
            }
            *unlinked = true;
            if let Some(cb) = ops.on_unlinked.as_deref_mut() {
                cb(bytes);
            }
            // Debug builds only: a failure right after a confirmed unlink,
            // so tests of a partial delete don't depend on readdir order.
            if crate::fault::active("fsat-fail-after-unlink") {
                return Err(io::Error::other("injected failure after an unlink"));
            }
        }
        Ok(())
    }

    /// The names in this directory (not `.` or `..`).
    ///
    /// # Errors
    ///
    /// The directory can't be read.
    pub fn names(&self) -> io::Result<Vec<OsString>> {
        Ok(self.entries()?.into_iter().map(|(name, _)| name).collect())
    }

    /// The names in this directory (not `.` or `..`), each with the inode
    /// number the listing gave it.
    ///
    /// # Errors
    ///
    /// The directory can't be read.
    pub fn entries(&self) -> io::Result<Vec<(OsString, u64)>> {
        self.entries_limited(u64::MAX).map(|(names, _)| names)
    }

    /// [`Dir::entries`], reading at most `max + 1` entries: the listing
    /// stops as soon as there are more than `max`, and the flag is `true`
    /// (the names are the `max + 1` that were read, never the whole dir).
    ///
    /// # Errors
    ///
    /// The directory can't be read.
    pub fn entries_limited(&self, max: u64) -> io::Result<(Vec<(OsString, u64)>, bool)> {
        let mut names = Vec::new();
        let (_, over) = self.visit_limited(max, &mut |name, ino| {
            names.push((name.to_owned(), ino));
            Ok(())
        })?;
        Ok((names, over))
    }

    /// [`Dir::entries_limited`], without keeping the names: `visit` gets each
    /// entry (the name and its inode) as it is read, so a wide dir is never
    /// held in memory. It stops as soon as there are more than `max` entries
    /// (the one past `max` is visited too). Returns how many entries were
    /// read and whether the limit was passed. An error from `visit` or from
    /// the read ends the listing.
    ///
    /// # Errors
    ///
    /// The directory can't be read, or `visit` fails.
    pub fn visit_limited(
        &self,
        max: u64,
        visit: &mut dyn FnMut(&std::ffi::OsStr, u64) -> io::Result<()>,
    ) -> io::Result<(u64, bool)> {
        self.visit_with(max, false, visit)
    }

    /// [`Dir::visit_limited`]. `fail_read`, for the contract tests (debug
    /// builds only; callers pass `false` otherwise): after the first entry,
    /// the read takes the branch of a real read error (`EIO`).
    ///
    /// # Errors
    ///
    /// The directory can't be read, or `visit` fails.
    pub fn visit_with(
        &self,
        max: u64,
        fail_read: bool,
        visit: &mut dyn FnMut(&std::ffi::OsStr, u64) -> io::Result<()>,
    ) -> io::Result<(u64, bool)> {
        // SAFETY: dup of a valid descriptor; fdopendir takes ownership of
        // the copy, and closedir closes it.
        let copy = unsafe { libc::fcntl(self.fd(), libc::F_DUPFD_CLOEXEC, 0) };
        if copy < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `copy` is a directory descriptor this function owns.
        let stream = unsafe { libc::fdopendir(copy) };
        if stream.is_null() {
            let error = io::Error::last_os_error();
            // SAFETY: fdopendir failed, so the copy is still ours to close.
            unsafe { libc::close(copy) };
            return Err(error);
        }
        // fdopendir starts where the descriptor's offset is: rewind.
        // SAFETY: a valid stream.
        unsafe { libc::rewinddir(stream) };
        let mut count = 0u64;
        loop {
            // SAFETY: a valid stream. errno is cleared first so the end of
            // the stream (null, errno 0) differs from an error.
            unsafe { *errno() = 0 };
            let entry = if fail_read && count >= 1 {
                // SAFETY: errno is thread-local and always writable.
                unsafe { *errno() = libc::EIO };
                std::ptr::null_mut()
            } else {
                unsafe { libc::readdir(stream) }
            };
            if entry.is_null() {
                let code = unsafe { *errno() };
                // SAFETY: a valid stream, closed once.
                unsafe { libc::closedir(stream) };
                if code != 0 {
                    return Err(io::Error::from_raw_os_error(code));
                }
                return Ok((count, false));
            }
            // SAFETY: readdir returned a valid entry with a NUL-terminated
            // name.
            let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
            let bytes = name.to_bytes();
            if bytes != b"." && bytes != b".." {
                // SAFETY: a valid entry (above).
                #[allow(
                    clippy::useless_conversion,
                    reason = "the field type differs by platform"
                )]
                let ino = u64::from(unsafe { (*entry).d_ino });
                count += 1;
                if let Err(error) = visit(std::ffi::OsStr::from_bytes(bytes), ino) {
                    // SAFETY: a valid stream, closed once.
                    unsafe { libc::closedir(stream) };
                    return Err(error);
                }
                if count > max {
                    // SAFETY: a valid stream, closed once.
                    unsafe { libc::closedir(stream) };
                    return Ok((count, true));
                }
            }
        }
    }
}

/// Shared state that another process may be able to write:
/// every entry is reached through its directory's descriptor, never
/// through a symlink, and must be a regular file or a directory owned by
/// this user. A sandboxed process with write access to such a directory
/// can then change only its contents, never redirect ferric's writes
/// elsewhere (a symlink to `config.toml`, say).
impl Dir {
    /// Opens the last component of `path` as a directory of this user,
    /// never through a symlink. Its parent is trusted (never granted): it
    /// is resolved once, then the last component is opened from it.
    ///
    /// # Errors
    ///
    /// `path` has no parent or name, or the directory can't be opened, is
    /// a symlink, isn't a directory, or isn't this user's.
    pub fn open_last(path: &Path) -> io::Result<Dir> {
        let (parent, name) = Dir::open_parent(path)?;
        parent.child_owned(name)
    }

    pub(crate) fn open_parent(path: &Path) -> io::Result<(Dir, &OsStr)> {
        let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{} has no parent directory", path.display()),
            ));
        };
        let parent = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        Ok((Dir::open(&parent.canonicalize()?)?, name))
    }

    /// The directory `name` in this one: never through a symlink, and it
    /// must be this user's.
    ///
    /// # Errors
    ///
    /// As [`Dir::child`], or it isn't this user's.
    pub fn child_owned(&self, name: &OsStr) -> io::Result<Dir> {
        self.child_owned_stat(name).map(|(dir, _)| dir)
    }

    pub(crate) fn child_owned_stat(&self, name: &OsStr) -> io::Result<(Dir, Stat)> {
        let dir = self.child(name)?;
        let st = owned(dir.fd(), true, Path::new(name))?;
        Ok((dir, Stat::from_raw(&st)))
    }

    pub(crate) fn pool_child(&self, name: &OsStr) -> io::Result<Dir> {
        let dir = self.child(name)?;
        let st = owned(dir.fd(), true, Path::new(name))?;
        if st.st_mode & 0o022 != 0 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{} is writable by the group or others",
                    Path::new(name).display()
                ),
            ));
        }
        Ok(dir)
    }

    pub(crate) fn make_pool_child(&self, name: &OsStr) -> io::Result<Dir> {
        if let Err(error) = self.mkdir_new(name, 0o700)
            && error.kind() != io::ErrorKind::AlreadyExists
        {
            return Err(error);
        }
        self.pool_child(name)
    }

    /// Makes the directory `name` here (mode 0o755 before the umask) if it
    /// isn't there, then opens it as [`Dir::child_owned`] does.
    ///
    /// # Errors
    ///
    /// It can't be made or opened, or it isn't a directory of this user.
    pub fn make_child(&self, name: &OsStr) -> io::Result<Dir> {
        let cname = single(name)?;
        // SAFETY: a valid descriptor and C string.
        if unsafe { libc::mkdirat(self.fd(), cname.as_ptr(), 0o755) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error);
            }
        }
        self.child_owned(name)
    }

    /// How many times an `O_CREAT` open is tried when it fails with ENOENT
    /// (see [`Dir::open_file`]).
    const CREATE_TRIES: u32 = 8;

    /// Opens the file `name` here with `flags` (`O_RDONLY`, `O_RDWR`,
    /// `O_CREAT`, `O_EXCL`…), never through a symlink and never blocking
    /// on a FIFO, and requires a regular file of this user. A file opened
    /// for writing must also have exactly one link: a hard link planted in
    /// a granted directory could name a file outside it (`config.toml`),
    /// and writing in place would change that file. `O_TRUNC` is refused:
    /// it would truncate before any check; write a new file and rename it
    /// over the old one ([`Dir::write_atomic`]).
    ///
    /// # Errors
    ///
    /// `O_TRUNC`, it can't be opened, it isn't a regular file of this user,
    /// or it is opened for writing and has other links.
    pub fn open_file(&self, name: &OsStr, flags: libc::c_int) -> io::Result<std::fs::File> {
        if flags & libc::O_TRUNC != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "shared state is never truncated in place",
            ));
        }
        let writes = flags & (libc::O_WRONLY | libc::O_RDWR) != 0;
        let cname = single(name)?;
        let create = flags & libc::O_CREAT != 0;
        let flags = open_file_flags(flags);
        // macOS (APFS) can fail an `O_CREAT` open with ENOENT when another
        // process creates the same new name at the same moment (about 2 in
        // 100 racing opens, measured 2026-11-17). With `O_CREAT`
        // and one name in an open directory, ENOENT means only that race, or
        // a directory that is gone (every try then fails the same way): try
        // again a few times.
        let mut tries = 0;
        let fd = loop {
            // SAFETY: a valid descriptor, C string, flags and mode.
            let fd =
                unsafe { libc::openat(self.fd(), cname.as_ptr(), flags, 0o644 as libc::c_uint) };
            if fd >= 0 {
                break fd;
            }
            let error = io::Error::last_os_error();
            tries += 1;
            if !(create && error.raw_os_error() == Some(libc::ENOENT) && tries < Self::CREATE_TRIES)
            {
                return Err(error);
            }
        };
        // SAFETY: a new descriptor this function owns.
        let file = std::fs::File::from(unsafe { OwnedFd::from_raw_fd(fd) });
        owned(file.as_raw_fd(), false, Path::new(name))?;
        if writes {
            single_link(file.as_raw_fd(), Path::new(name))?;
        }
        // A regular file now: back to blocking I/O, so that every later
        // reader and writer (holders inherit slot descriptors) sees a plain
        // descriptor.
        // SAFETY: a valid descriptor; F_GETFL and F_SETFL take no pointers.
        unsafe {
            let flags = libc::fcntl(file.as_raw_fd(), libc::F_GETFL);
            if flags >= 0 {
                libc::fcntl(file.as_raw_fd(), libc::F_SETFL, flags & !libc::O_NONBLOCK);
            }
        }
        Ok(file)
    }

    /// Links the file `from` here as `to` here too, never replacing an
    /// existing `to` (`AlreadyExists`) and never following a symlink.
    ///
    /// # Errors
    ///
    /// The link failed.
    pub fn link(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
        let (from, to) = (single(from)?, single(to)?);
        // SAFETY: valid descriptors and C strings; flags 0 never follows.
        if unsafe { libc::linkat(self.fd(), from.as_ptr(), self.fd(), to.as_ptr(), 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// [`Dir::open_file`] for an entry that may be missing: `Ok(None)`.
    ///
    /// # Errors
    ///
    /// As [`Dir::open_file`], except a missing entry.
    pub fn open_existing(&self, name: &OsStr, write: bool) -> io::Result<Option<std::fs::File>> {
        let flags = if write { libc::O_RDWR } else { libc::O_RDONLY };
        match self.open_file(name, flags) {
            Ok(file) => Ok(Some(file)),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// The text of the file `name` here (`Ok(None)`: missing).
    ///
    /// # Errors
    ///
    /// As [`Dir::open_existing`], or the read failed.
    pub fn read_text(&self, name: &OsStr) -> io::Result<Option<String>> {
        use std::io::Read as _;
        let Some(mut file) = self.open_existing(name, false)? else {
            return Ok(None);
        };
        #[cfg(debug_assertions)]
        if std::env::var_os(crate::fault::TRACE_READ_ENV).as_deref() == Some(name) {
            crate::fault::trace("fsat.read-text");
        }
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        Ok(Some(text))
    }

    /// A new temporary file here, `.tmp.<pid>.<random>`, made exclusively
    /// (`O_EXCL`): it can't be an entry someone placed in advance.
    ///
    /// # Errors
    ///
    /// It can't be made.
    pub fn create_temp(&self) -> io::Result<(std::fs::File, OsString)> {
        let name = OsString::from(format!(".tmp.{}.{}", std::process::id(), random_hex()?));
        let file = self.open_file(&name, libc::O_RDWR | libc::O_CREAT | libc::O_EXCL)?;
        Ok((file, name))
    }

    /// Writes `bytes` to `name` here atomically: a new temporary file, then
    /// a rename over `name`. With `durable`, the file and this directory
    /// are synced too.
    ///
    /// # Errors
    ///
    /// The write, sync or rename failed (the temporary file is removed).
    pub fn write_atomic(&self, name: &OsStr, bytes: &[u8], durable: bool) -> io::Result<()> {
        use std::io::Write as _;
        let (mut file, temporary) = self.create_temp()?;
        let result = file
            .write_all(bytes)
            .and_then(|()| if durable { file.sync_all() } else { Ok(()) })
            .and_then(|()| self.rename(&temporary, name))
            .and_then(|()| if durable { self.sync_record() } else { Ok(()) });
        if result.is_err() {
            let _ = self.unlink(&temporary);
        }
        result
    }

    /// Removes the file `name` here (never a directory, never through a
    /// symlink: `unlinkat` removes the entry itself).
    ///
    /// # Errors
    ///
    /// It can't be removed.
    pub fn unlink(&self, name: &OsStr) -> io::Result<()> {
        let cname = single(name)?;
        // SAFETY: a valid descriptor and C string.
        if unsafe { libc::unlinkat(self.fd(), cname.as_ptr(), 0) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Removes the empty directory `name` here, never through a symlink.
    ///
    /// # Errors
    ///
    /// It can't be removed (not empty, not a directory, …).
    pub fn remove_dir(&self, name: &OsStr) -> io::Result<()> {
        let cname = single(name)?;
        // SAFETY: a valid descriptor and C string.
        if unsafe { libc::unlinkat(self.fd(), cname.as_ptr(), libc::AT_REMOVEDIR) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Makes the directory `name` here with `mode` if it isn't there, opens
    /// it as [`Dir::child_owned`] does, and sets its mode to `mode` (an
    /// existing one included).
    ///
    /// # Errors
    ///
    /// It can't be made, opened or changed, or it isn't a directory of
    /// this user.
    pub fn make_child_mode(&self, name: &OsStr, mode: libc::mode_t) -> io::Result<Dir> {
        let cname = single(name)?;
        // SAFETY: a valid descriptor and C string.
        if unsafe { libc::mkdirat(self.fd(), cname.as_ptr(), mode) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() != io::ErrorKind::AlreadyExists {
                return Err(error);
            }
        }
        let dir = self.child_owned(name)?;
        // SAFETY: a valid descriptor.
        if unsafe { libc::fchmod(dir.fd(), mode) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(dir)
    }

    /// Makes the new directory `name` here with `mode` (an existing entry
    /// of that name is an error, `AlreadyExists`) and opens it.
    ///
    /// # Errors
    ///
    /// It exists already, or it can't be made or opened.
    pub fn make_new_child(&self, name: &OsStr, mode: libc::mode_t) -> io::Result<Dir> {
        self.mkdir_new(name, mode)?;
        self.child_owned(name)
    }

    pub(crate) fn mkdir_new(&self, name: &OsStr, mode: libc::mode_t) -> io::Result<()> {
        let cname = single(name)?;
        // SAFETY: a valid descriptor and C string.
        if unsafe { libc::mkdirat(self.fd(), cname.as_ptr(), mode) } < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

fn open_file_flags(flags: libc::c_int) -> libc::c_int {
    flags | libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOCTTY
}

/// Requires that the open file `fd` has exactly one link.
fn single_link(fd: RawFd, name: &Path) -> io::Result<()> {
    // SAFETY: zeroed is a valid `stat` to fill.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: a valid descriptor and output buffer.
    if unsafe { libc::fstat(fd, &mut st) } < 0 {
        return Err(io::Error::last_os_error());
    }
    if st.st_nlink != 1 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} has {} links: it may be another file's name",
                name.display(),
                st.st_nlink
            ),
        ));
    }
    Ok(())
}

/// Requires that the open descriptor `fd` is a directory (`dir`) or a
/// regular file, owned by this user.
fn owned(fd: RawFd, dir: bool, name: &Path) -> io::Result<libc::stat> {
    // SAFETY: zeroed is a valid `stat` to fill.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: a valid descriptor and output buffer.
    if unsafe { libc::fstat(fd, &mut st) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let kind = st.st_mode & libc::S_IFMT;
    let want = if dir { libc::S_IFDIR } else { libc::S_IFREG };
    if kind != want {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "{} isn't a {}",
                name.display(),
                if dir { "directory" } else { "regular file" }
            ),
        ));
    }
    // SAFETY: geteuid has no arguments and cannot fail.
    let euid = unsafe { libc::geteuid() };
    #[cfg(debug_assertions)]
    if !dir && name == Path::new(".tmp.uid-check") && crate::fault::active("temp-other-uid") {
        st.st_uid = euid ^ 1;
    }
    if st.st_uid != euid {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("{} belongs to another user", name.display()),
        ));
    }
    Ok(st)
}

#[cfg(target_os = "macos")]
fn errno() -> *mut libc::c_int {
    // SAFETY: libc returns this thread's errno storage.
    unsafe { libc::__error() }
}

#[cfg(target_os = "linux")]
fn errno() -> *mut libc::c_int {
    // SAFETY: libc returns this thread's errno storage.
    unsafe { libc::__errno_location() }
}

/// Every mount point on this machine, as the kernel lists them (macOS
/// `getmntinfo`, Linux `/proc/self/mountinfo`). A delete or trim refuses a
/// path with a mount at or below it: a mount can bring another file system
/// (a disk image, a share, a bind mount of the same device) into a target.
///
/// # Errors
///
/// The list can't be read (the caller then fails closed).
pub fn mount_points() -> io::Result<Vec<std::path::PathBuf>> {
    // Debug builds only: a mount list that can't be read (prune fails
    // closed).
    if crate::fault::active("mount-list-error") && !crate::fault::active("mount-list-ok") {
        return Err(io::Error::other("injected mount-list error"));
    }
    #[cfg(target_os = "macos")]
    {
        // getmntinfo returns one buffer for the whole process, which the
        // next call overwrites: the call and the copy run under one lock.
        static MOUNTS: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _serial = MOUNTS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut list: *mut libc::statfs = std::ptr::null_mut();
        // SAFETY: getmntinfo fills `list` with a process-wide buffer, valid
        // until the next call: every call is under `MOUNTS`, and the copy
        // below finishes before the lock is released. MNT_NOWAIT doesn't
        // block on mounts.
        let count = unsafe { libc::getmntinfo(&mut list, libc::MNT_NOWAIT) };
        if count <= 0 || list.is_null() {
            return Err(io::Error::last_os_error());
        }
        let count = usize::try_from(count).unwrap_or(0);
        // SAFETY: getmntinfo returned `count` valid entries at `list`.
        let entries = unsafe { std::slice::from_raw_parts(list, count) };
        Ok(entries
            .iter()
            .map(|entry| {
                // SAFETY: f_mntonname is a NUL-terminated C string.
                let name = unsafe { CStr::from_ptr(entry.f_mntonname.as_ptr()) };
                std::path::PathBuf::from(OsStr::from_bytes(name.to_bytes()))
            })
            .collect())
    }
    #[cfg(target_os = "linux")]
    {
        parse_mountinfo(&std::fs::read_to_string("/proc/self/mountinfo")?)
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "no mount list on this platform",
        ))
    }
}

/// The mount points in a `/proc/<pid>/mountinfo` text (its fifth field,
/// unescaped).
///
/// # Errors
///
/// A line without that field.
#[cfg(target_os = "linux")]
pub fn parse_mountinfo(text: &str) -> io::Result<Vec<std::path::PathBuf>> {
    let mut points = Vec::new();
    for line in text.lines().filter(|l| !l.is_empty()) {
        let field = line.split(' ').nth(4).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "unparsable /proc/self/mountinfo",
            )
        })?;
        points.push(std::path::PathBuf::from(
            <OsString as std::os::unix::ffi::OsStringExt>::from_vec(unescape(field)),
        ));
    }
    Ok(points)
}

/// Undoes mountinfo's octal escapes (`\040` for a space, and so on).
#[cfg(target_os = "linux")]
fn unescape(field: &str) -> Vec<u8> {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1..i + 4]
                .iter()
                .all(|b| (b'0'..=b'7').contains(b))
        {
            let value =
                (bytes[i + 1] - b'0') * 64 + (bytes[i + 2] - b'0') * 8 + (bytes[i + 3] - b'0');
            out.push(value);
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

/// Whether a mount point is at or below `path` (`path` canonical). Fails
/// closed: `Err` when the list can't be read.
///
/// # Errors
///
/// The mount list can't be read.
pub fn mount_at_or_below(path: &Path) -> io::Result<Option<std::path::PathBuf>> {
    Ok(mount_points()?.into_iter().find(|m| m.starts_with(path)))
}

/// This open file's identity, kind, allocated blocks, size and mtime (`fstat`).
///
/// # Errors
///
/// It can't be read.
pub fn file_stat(file: &std::fs::File) -> io::Result<Stat> {
    // SAFETY: zeroed is a valid `stat` to fill.
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: a valid descriptor and output buffer.
    if unsafe { libc::fstat(file.as_raw_fd(), &mut st) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Stat::from_raw(&st))
}

/// Returns the APFS `ATTR_CMNEXT_PRIVATESIZE` of an open regular file.
///
/// Checks the returned `ATTR_CMNEXT_PRIVATESIZE` bit before accepting `0`.
/// Returns `Ok(None)` when the attribute is unavailable (including on
/// non-macOS platforms).
///
/// # Errors
///
/// `fgetattrlist` failed.
pub fn apfs_private_size(file: &std::fs::File) -> io::Result<Option<u64>> {
    #[cfg(target_os = "macos")]
    {
        const ATTR_BIT_MAP_COUNT: u16 = 5;
        const ATTR_CMN_RETURNED_ATTRS: u32 = 0x8000_0000;
        const ATTR_CMNEXT_PRIVATESIZE: u32 = 0x0000_0008;
        const FSOPT_ATTR_CMN_EXTENDED: libc::c_uint = 0x0000_0020;

        #[repr(C)]
        struct AttributeSet {
            commonattr: u32,
            volattr: u32,
            dirattr: u32,
            fileattr: u32,
            forkattr: u32,
        }

        #[repr(C)]
        struct PrivateSizeBuf {
            length: u32,
            returned: AttributeSet,
            private_size: libc::off_t,
        }

        let mut list = libc::attrlist {
            bitmapcount: ATTR_BIT_MAP_COUNT,
            reserved: 0,
            commonattr: ATTR_CMN_RETURNED_ATTRS,
            volattr: 0,
            dirattr: 0,
            fileattr: 0,
            forkattr: ATTR_CMNEXT_PRIVATESIZE,
        };
        // SAFETY: zeroed is a valid output buffer for `fgetattrlist`.
        let mut buf: PrivateSizeBuf = unsafe { std::mem::zeroed() };
        // SAFETY: `file` is an open descriptor; `list` and `buf` are valid
        // pointers with `buf`'s exact byte size.
        let rc = unsafe {
            libc::fgetattrlist(
                file.as_raw_fd(),
                std::ptr::from_mut(&mut list).cast(),
                std::ptr::from_mut(&mut buf).cast(),
                std::mem::size_of::<PrivateSizeBuf>(),
                FSOPT_ATTR_CMN_EXTENDED,
            )
        };
        if rc < 0 {
            return Err(io::Error::last_os_error());
        }
        if usize::try_from(buf.length).unwrap_or(0) < std::mem::size_of::<PrivateSizeBuf>()
            || (buf.returned.commonattr & ATTR_CMN_RETURNED_ATTRS) == 0
            || (buf.returned.forkattr & ATTR_CMNEXT_PRIVATESIZE) == 0
        {
            return Ok(None);
        }
        Ok(u64::try_from(buf.private_size).ok())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = file;
        Ok(None)
    }
}

/// 32 random bytes from `getentropy`: a secret key for this process.
///
/// # Errors
///
/// The kernel's random source failed.
pub fn random_key() -> io::Result<[u8; 32]> {
    let mut bytes = [0u8; 32];
    // SAFETY: `bytes` is writable for its length, which is under 256.
    if unsafe { libc::getentropy(bytes.as_mut_ptr().cast(), bytes.len()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(bytes)
}

/// A random hex string (16 hex digits, from `getentropy`), for names that
/// another process can't predict.
///
/// # Errors
///
/// The kernel's random source failed.
pub fn random_hex() -> io::Result<String> {
    let mut bytes = [0u8; 8];
    // SAFETY: `bytes` is writable for its length, which is under 256.
    if unsafe { libc::getentropy(bytes.as_mut_ptr().cast(), bytes.len()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    #[test]
    fn shared_file_flags_keep_requested_access_without_a_terminal() {
        let requested = libc::O_RDWR | libc::O_CREAT | libc::O_EXCL;
        let required = libc::O_NOFOLLOW | libc::O_CLOEXEC | libc::O_NONBLOCK | libc::O_NOCTTY;
        assert_eq!(super::open_file_flags(requested), requested | required);
    }
}
