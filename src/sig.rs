//! The one gate every signal ferric sends goes through.
//!
//! On 2026-11-16 a test of ferric's dyld watchdog reserved a made-up pid
//! (-1) as a helper, and a mutated `quiesce_helpers` sent `kill(-1,
//! SIGKILL)`: every process of that user died. So no
//! code sends a signal except through this module, and it refuses, before
//! any system call:
//! - a pid that isn't greater than 1 (0 and -1 are the group and broadcast
//!   forms, 1 is launchd), ferric's own pid, and its parent's;
//! - for a group, a group id that isn't greater than 1, ferric's own group,
//!   and its parent's.
//!
//! A pid alone is never enough. Each public send names its target by
//! something that proves it:
//! - [`kill_own_child`], [`kill_child`]: a child of this
//!   process that isn't reaped yet (`waitid` with `WNOWAIT` says so, and
//!   reaps nothing). A made-up pid is no child of this process: refused.
//! - [`ChildGroup`]: the process group of a child that this module itself
//!   spawned into a new group (or session), signalled with `killpg` and a
//!   positive id only while that leader is unreaped. While it is unreaped,
//!   its pid, so the group id, can't name another group. After the reap,
//!   nothing is sent to the group.
//! - an identity read from the kernel ([`crate::procinfo::signal`] with an
//!   [`crate::procinfo::Ident`]): the audit token on macOS
//!   (`send_by_audit_token`) and a `Pidfd` (bound to its pid) on Linux, so
//!   a reused pid is never hit.
//!
//! A refusal is an error (`PermissionDenied`), never a send. The one
//! exception is [`raise_self`], which can only reach this process (the
//! shim's re-raise of its build's signal). A committed test checks the
//! refusals and that no other module calls a signal system call.
//!
//! **Probes** ([`exists`], [`group_exists`]) send nothing (signal 0): they
//! refuse only the group and broadcast forms (a pid or group id that isn't
//! positive), so ferric's own pid, its parent, launchd and its own group
//! still read as what they are (a liveness check must never call a live
//! process gone).

use std::io;
use std::process::{Child, Command, ExitStatus};

fn refused(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("ferric never signals {what}"),
    )
}

/// Whether `pid` may be signalled: greater than 1, not this process, not
/// its parent.
///
/// # Errors
///
/// `PermissionDenied` with the reason.
pub fn check_pid(pid: i32) -> io::Result<()> {
    if pid <= 1 {
        return Err(refused(&format!("pid {pid}")));
    }
    if u32::try_from(pid).ok() == Some(std::process::id()) {
        return Err(refused("its own process"));
    }
    // SAFETY: getppid has no arguments and can't fail.
    if pid == unsafe { libc::getppid() } {
        return Err(refused("its parent"));
    }
    Ok(())
}

/// Whether the process group `pgid` may be signalled: greater than 1, not
/// this process's group, not its parent's (nor this process or its parent).
///
/// # Errors
///
/// `PermissionDenied` with the reason.
pub fn check_group(pgid: i32) -> io::Result<()> {
    check_pid(pgid).map_err(|_| refused(&format!("process group {pgid}")))?;
    // SAFETY: getpgrp has no arguments and can't fail.
    if pgid == unsafe { libc::getpgrp() } {
        return Err(refused("its own process group"));
    }
    // SAFETY: getppid has no arguments; getpgid of it returns -1 or a group.
    let parent_group = unsafe { libc::getpgid(libc::getppid()) };
    if pgid == parent_group {
        return Err(refused("its parent's process group"));
    }
    Ok(())
}

/// `waitid(P_PID, pid, WEXITED | WNOHANG | WNOWAIT)`: what this process's
/// child `pid` is now, and nothing is reaped. `Ok(None)`: it runs;
/// `Ok(Some(info))`: it exited and is still unreaped (a zombie). A pid
/// that isn't this process's unreaped child (never was, or was reaped) is
/// refused.
fn unreaped_child(pid: i32) -> io::Result<Option<libc::siginfo_t>> {
    check_pid(pid)?;
    let id = libc::id_t::try_from(pid).map_err(|_| refused(&format!("pid {pid}")))?;
    loop {
        // SAFETY: an all-zero siginfo_t is a valid output buffer.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: P_PID with a checked positive pid; WNOWAIT reaps nothing.
        let rc = unsafe {
            libc::waitid(
                libc::P_PID,
                id,
                &raw mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if rc == 0 {
            // A zeroed siginfo (pid 0): no change, it runs. Only an exit
            // counts (macOS can report a stopped child here too).
            let exited = info_pid(&info) == pid
                && matches!(
                    info.si_code,
                    libc::CLD_EXITED | libc::CLD_KILLED | libc::CLD_DUMPED
                );
            return Ok(exited.then_some(info));
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(libc::EINTR) => {}
            Some(libc::ECHILD) => {
                return Err(refused(&format!(
                    "pid {pid}: it isn't an unreaped child of this process"
                )));
            }
            _ => return Err(error),
        }
    }
}

#[cfg(target_os = "linux")]
fn info_pid(info: &libc::siginfo_t) -> i32 {
    // SAFETY: waitid filled the siginfo, or left it zeroed.
    unsafe { info.si_pid() }
}

#[cfg(not(target_os = "linux"))]
fn info_pid(info: &libc::siginfo_t) -> i32 {
    info.si_pid
}

#[cfg(target_os = "linux")]
fn info_status(info: &libc::siginfo_t) -> i32 {
    // SAFETY: waitid filled the siginfo for an exited child.
    unsafe { info.si_status() }
}

#[cfg(not(target_os = "linux"))]
fn info_status(info: &libc::siginfo_t) -> i32 {
    info.si_status
}

/// `kill(pid, sig)`, after [`check_pid`]. Private: every public send names
/// its target by proof (see the module doc), never by a bare pid.
fn send(pid: i32, sig: i32) -> io::Result<()> {
    check_pid(pid)?;
    // SAFETY: a checked positive pid (> 1) and a signal number.
    if unsafe { libc::kill(pid, sig) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Whether `pid` is a child of this process that isn't reaped yet (as
/// [`kill_own_child`] checks), sending nothing.
///
/// # Errors
///
/// `PermissionDenied`: it isn't (or the pid is refused).
pub fn check_own_child(pid: i32) -> io::Result<()> {
    unreaped_child(pid).map(|_| ())
}

/// `sig` to `pid`, which must be a child of this process that isn't reaped
/// yet (a zombie is still one: it holds its pid). Anything else (a made-up
/// pid, a grandchild, a child already reaped) is refused.
///
/// # Errors
///
/// The pid is refused, or `kill` failed.
pub fn kill_own_child(pid: i32, sig: i32) -> io::Result<()> {
    unreaped_child(pid)?;
    send(pid, sig)
}

/// `child.kill()` (SIGKILL), only while `child` is this process's unreaped
/// child (as [`kill_own_child`] checks).
///
/// # Errors
///
/// The pid is refused, or the kill failed.
pub fn kill_child(child: &mut Child) -> io::Result<()> {
    unreaped_child(i32::try_from(child.id()).unwrap_or(0))?;
    child.kill()
}

/// Whether `pid` exists: `kill(pid, 0)` (no signal is sent) succeeds or
/// fails with `EPERM`. A pid that isn't positive (the group and broadcast
/// forms) is never probed: false.
#[must_use]
pub fn exists(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    // SAFETY: a positive pid; signal 0 sends nothing.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Whether the group `pgid` has a process: `killpg(pgid, 0)` (no signal
/// is sent; the group may be this process's own, as for a holder that
/// watches its build's group). `Err` with the errno (`ESRCH`: none), or
/// `EINVAL` for a group id that isn't positive (never probed).
///
/// # Errors
///
/// The errno, as above.
pub fn group_exists(pgid: i32) -> Result<(), i32> {
    if pgid <= 0 {
        return Err(libc::EINVAL);
    }
    // SAFETY: a positive group id; signal 0 sends nothing.
    if unsafe { libc::killpg(pgid, 0) } == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error().raw_os_error().unwrap_or(0))
    }
}

/// A child that this module spawned as the leader of a new process group
/// (or session), and the only way to signal a group. The group id is the
/// leader's pid. While the leader is unreaped, no other process can have
/// that pid, so no other group can have that id.
///
/// The handle owns the `std` [`Child`] and every way to reap it
/// ([`ChildGroup::wait`], [`ChildGroup::try_wait`]), and it records the
/// reap. After the reap it sends nothing, to the group or to the leader:
/// each send is refused (and so is [`ChildGroup::exited`]). Before the reap
/// each send also checks that the leader is still this process's unreaped
/// child (`waitid` with `WNOWAIT`). To signal the group after the leader
/// exits, see the exit with [`ChildGroup::exited`] (which reaps nothing),
/// signal, then reap. The fields are private, the only constructors spawn
/// the child, and there is no mutable access to the `Child`.
#[derive(Debug)]
pub struct ChildGroup {
    child: Child,
    reaped: bool,
}

impl ChildGroup {
    fn new(child: Child) -> Self {
        Self {
            child,
            reaped: false,
        }
    }

    /// Spawns `command` as the leader of a new process group (it calls
    /// `process_group(0)` on it).
    ///
    /// # Errors
    ///
    /// The spawn failed.
    pub fn spawn(command: &mut Command) -> io::Result<Self> {
        use std::os::unix::process::CommandExt as _;
        command.process_group(0);
        Ok(Self::new(command.spawn()?))
    }

    /// Spawns `command` as the leader of a new session (`setsid` in the
    /// child before the exec), so of a new process group too, detached
    /// from any terminal. `command` must not also ask for a process group
    /// (`setsid` then fails, and so does the spawn).
    ///
    /// # Errors
    ///
    /// The spawn failed.
    pub fn spawn_session(command: &mut Command) -> io::Result<Self> {
        use std::os::unix::process::CommandExt as _;
        // SAFETY: setsid is async-signal-safe; nothing else runs before exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(Self::new(command.spawn()?))
    }

    /// As [`ChildGroup::spawn_session`], and the child then takes its
    /// standard input (a terminal) as its controlling terminal
    /// (`TIOCSCTTY`).
    ///
    /// # Errors
    ///
    /// The spawn failed.
    pub fn spawn_session_tty(command: &mut Command) -> io::Result<Self> {
        use std::os::unix::process::CommandExt as _;
        // SAFETY: setsid and ioctl are async-signal-safe; nothing else runs
        // before exec.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        Ok(Self::new(command.spawn()?))
    }

    /// The group's id: its leader's pid.
    #[must_use]
    pub fn pgid(&self) -> i32 {
        i32::try_from(self.child.id()).unwrap_or(0)
    }

    /// Whether this handle reaped its leader (every send is refused then).
    #[must_use]
    pub fn is_reaped(&self) -> bool {
        self.reaped
    }

    /// The leader's pid, only while it is this handle's unreaped child.
    fn leader(&self) -> io::Result<i32> {
        if self.reaped {
            return Err(refused("a group whose leader it reaped"));
        }
        let pgid = self.pgid();
        unreaped_child(pgid)?;
        Ok(pgid)
    }

    /// `killpg(pgid, sig)`, only while the leader is unreaped (it may have
    /// exited), after [`check_group`].
    ///
    /// # Errors
    ///
    /// The group is refused (the leader was reaped, or the id is
    /// protected), or `killpg` failed (`ESRCH`: the group is empty).
    pub fn signal(&self, sig: i32) -> io::Result<()> {
        check_group(self.pgid())?;
        let pgid = self.leader()?;
        // SAFETY: a checked positive group id (> 1), led by this handle's
        // unreaped child, and a signal number.
        if unsafe { libc::killpg(pgid, sig) } == 0 {
            Ok(())
        } else {
            Err(io::Error::last_os_error())
        }
    }

    /// `sig` to the leader alone, only while it is unreaped.
    ///
    /// # Errors
    ///
    /// The leader was reaped (or the pid is refused), or `kill` failed.
    pub fn signal_leader(&self, sig: i32) -> io::Result<()> {
        send(self.leader()?, sig)
    }

    /// SIGKILL to the leader alone, only while it is unreaped.
    ///
    /// # Errors
    ///
    /// As [`ChildGroup::signal_leader`].
    pub fn kill_leader(&mut self) -> io::Result<()> {
        self.leader()?;
        self.child.kill()
    }

    /// The leader's exit status once it has exited, without reaping it
    /// (`Ok(None)`: it still runs, or is stopped). Its pid, so the group
    /// id, stays reserved until [`ChildGroup::wait`] or
    /// [`ChildGroup::try_wait`] reaps it.
    ///
    /// # Errors
    ///
    /// The leader was already reaped, or `waitid` failed.
    pub fn exited(&self) -> io::Result<Option<ExitStatus>> {
        use std::os::unix::process::ExitStatusExt as _;
        if self.reaped {
            return Err(refused("a group whose leader it reaped"));
        }
        let Some(info) = unreaped_child(self.pgid())? else {
            return Ok(None);
        };
        let status = info_status(&info);
        let raw = match info.si_code {
            libc::CLD_EXITED => (status & 0xff) << 8,
            libc::CLD_DUMPED => (status & 0x7f) | 0x80,
            _ => status & 0x7f,
        };
        Ok(Some(ExitStatus::from_raw(raw)))
    }

    /// Reaps the leader (blocking) and records the reap.
    ///
    /// # Errors
    ///
    /// The wait failed.
    pub fn wait(&mut self) -> io::Result<ExitStatus> {
        let status = self.child.wait();
        // `std` keeps the status; even a failed wait counts, so nothing is
        // sent after it.
        self.reaped = true;
        status
    }

    /// Reaps the leader if it has exited, and records the reap.
    ///
    /// # Errors
    ///
    /// The wait failed.
    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        let status = self.child.try_wait();
        if !matches!(status, Ok(None)) {
            self.reaped = true;
        }
        status
    }

    /// The leader's pid.
    #[must_use]
    pub fn id(&self) -> u32 {
        self.child.id()
    }

    /// Takes the leader's piped standard input.
    pub fn take_stdin(&mut self) -> Option<std::process::ChildStdin> {
        self.child.stdin.take()
    }

    /// Takes the leader's piped standard output.
    pub fn take_stdout(&mut self) -> Option<std::process::ChildStdout> {
        self.child.stdout.take()
    }

    /// Takes the leader's piped standard error.
    pub fn take_stderr(&mut self) -> Option<std::process::ChildStderr> {
        self.child.stderr.take()
    }

    /// The `std` child, no longer tied to the group (a monitor that
    /// outlives this process). The handle is gone, so it sends nothing
    /// more.
    #[must_use]
    pub fn into_child(self) -> Child {
        self.child
    }
}

/// Raises `sig` on this process only (the shim's re-raise of its build's
/// signal): it can reach no other process.
pub fn raise_self(sig: i32) {
    // SAFETY: raise only signals the calling thread's own process.
    unsafe {
        libc::raise(sig);
    }
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    fn proc_signal_with_audittoken(token: *mut [u32; 8], sig: libc::c_int) -> libc::c_int;
}

/// macOS: `sig` to `pid` at exactly the exec image `version` (an audit
/// token), after [`check_pid`]. The kernel refuses it (`ESRCH`) once the
/// pid's version changed (an exec, or another process). Returns the
/// call's result code (0: delivered). Only for an identity read from the
/// kernel ([`crate::procinfo::signal`]).
///
/// # Errors
///
/// The pid is refused.
#[cfg(target_os = "macos")]
pub(crate) fn send_by_audit_token(pid: i32, version: i32, sig: i32) -> io::Result<libc::c_int> {
    check_pid(pid)?;
    let mut token = [0u32; 8];
    token[5] = u32::try_from(pid).unwrap_or(0);
    token[7] = u32::from_ne_bytes(version.to_ne_bytes());
    // SAFETY: `token` is a valid audit_token_t-sized buffer.
    Ok(unsafe { proc_signal_with_audittoken(&raw mut token, sig) })
}

/// Linux: a pidfd and the pid it was opened for, bound together: the only
/// way to make one is [`Pidfd::open`], which checks the pid first, so a
/// send can't check one pid and signal another process. Closed on drop.
#[cfg(target_os = "linux")]
#[derive(Debug)]
pub(crate) struct Pidfd {
    fd: std::os::fd::OwnedFd,
    pid: i32,
}

#[cfg(target_os = "linux")]
impl Pidfd {
    /// `pidfd_open(pid)` after [`check_pid`]. `Ok(None)`: no process has
    /// that pid. The fd names whatever process has the pid now: the caller
    /// checks it is the one it means before [`Pidfd::send`].
    ///
    /// # Errors
    ///
    /// The pid is refused, or `pidfd_open` failed.
    pub(crate) fn open(pid: i32) -> io::Result<Option<Self>> {
        use std::os::fd::FromRawFd as _;
        check_pid(pid)?;
        // SAFETY: pidfd_open takes a checked pid and flags, and returns a
        // new fd or -1.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) };
        if fd < 0 {
            let error = io::Error::last_os_error();
            return if error.raw_os_error() == Some(libc::ESRCH) {
                Ok(None)
            } else {
                Err(error)
            };
        }
        let fd = libc::c_int::try_from(fd).map_err(|_| io::Error::other("pidfd out of range"))?;
        // SAFETY: a new fd that nothing else owns.
        let fd = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
        Ok(Some(Self { fd, pid }))
    }

    /// `sig` through the fd, after [`check_pid`] of its pid again (the
    /// parent may have changed since the open). `Ok(false)`: the process
    /// is gone (`ESRCH`).
    ///
    /// # Errors
    ///
    /// The pid is refused, or the send failed.
    pub(crate) fn send(&self, sig: i32) -> io::Result<bool> {
        use std::os::fd::AsRawFd as _;
        check_pid(self.pid)?;
        // SAFETY: the fd is this pidfd's own; a null siginfo is allowed.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_pidfd_send_signal,
                self.fd.as_raw_fd(),
                sig,
                std::ptr::null::<libc::siginfo_t>(),
                0,
            )
        };
        if rc == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            Ok(false)
        } else {
            Err(error)
        }
    }
}
