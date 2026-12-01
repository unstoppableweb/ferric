//! Raw `fork`/`execve` with a "go" handshake, so a build child can be
//! registered with the holder before it runs. `Command::spawn` can't do
//! this: it waits for the exec-result pipe, so a child blocked before exec
//! would deadlock it.
//!
//! The child, between fork and exec, uses only async-signal-safe calls: it
//! closes the go pipe's write end and every fd in `close_fds` (fork copies
//! every fd; CLOEXEC acts only at exec), resets the shim's handled signals
//! to their defaults, gives SIGCHLD back the disposition the shim inherited,
//! resets the signal mask, blocks reading the go pipe, `_exit(127)`s on EOF
//! (the shim abandoned it), and on "go" `execve`s. Any failure is reported
//! on the error pipe as a (stage, errno) record before the child exits:
//! stage [`STAGE_EXEC`] means `execve` failed (exit 126), any other stage a
//! setup step failed (exit 127), so the shim can say which and why.

use std::ffi::{CString, OsStr, OsString};
use std::io;
use std::os::fd::RawFd;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Everything the child needs, prepared before the fork (no allocation in
/// the child).
#[derive(Debug)]
pub struct Prepared {
    program: CString,
    _argv: Vec<CString>,
    _envp: Vec<CString>,
    argv_ptrs: Vec<*const libc::c_char>,
    envp_ptrs: Vec<*const libc::c_char>,
    close_fds: Vec<RawFd>,
    /// The SIGCHLD action the shim inherited, restored in the child.
    sigchld: Option<SigAction>,
    /// Test fault: the child reports a setup failure.
    fault_child_setup: bool,
    /// Phase 08: pipe write ends the child takes as its stdout and stderr
    /// (`dup2` onto 1 and 2 before exec), when the shim tees them.
    stdio: [Option<RawFd>; 2],
}

impl Prepared {
    /// Gives the child `stdout` and `stderr` (pipe write ends the caller
    /// keeps open until the fork, then closes) in place of the shim's.
    pub fn redirect(&mut self, stdout: Option<RawFd>, stderr: Option<RawFd>) {
        self.stdio = [stdout, stderr];
    }
}

/// A `sigaction` value the child can restore (plain data).
#[derive(Clone, Copy)]
pub struct SigAction(libc::sigaction);

impl std::fmt::Debug for SigAction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SigAction")
    }
}

/// The error-pipe stage of a failed `execve`.
pub const STAGE_EXEC: i32 = 0;
const STAGE_SIGNALS: i32 = 1;
const STAGE_SIGPIPE: i32 = 2;
const STAGE_SIGCHLD: i32 = 3;
const STAGE_MASK: i32 = 4;
const STAGE_GO: i32 = 5;
const STAGE_STDIO: i32 = 6;

fn stage_name(stage: i32) -> &'static str {
    match stage {
        STAGE_EXEC => "exec",
        STAGE_SIGNALS => "resetting the handled signals",
        STAGE_SIGPIPE => "resetting SIGPIPE",
        STAGE_SIGCHLD => "restoring SIGCHLD",
        STAGE_MASK => "resetting the signal mask",
        STAGE_GO => "waiting for the go byte",
        STAGE_STDIO => "taking the tee's pipes as stdout and stderr",
        _ => "an unknown stage",
    }
}

/// Makes this process's children waitable: an inherited `SIGCHLD = SIG_IGN`
/// (or `SA_NOCLDWAIT`) would let the kernel reap the build child at exit,
/// so its pid could be reused while the forwarder may still signal it.
/// Returns the inherited action, which the build child gets back.
///
/// # Errors
///
/// `sigaction` failed.
pub fn make_children_waitable() -> io::Result<SigAction> {
    // SAFETY: zeroed sigaction structs are valid outputs and inputs here.
    unsafe {
        let mut current: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut current) != 0 {
            return Err(io::Error::last_os_error());
        }
        if current.sa_sigaction == libc::SIG_IGN || current.sa_flags & libc::SA_NOCLDWAIT != 0 {
            let mut waitable: libc::sigaction = std::mem::zeroed();
            waitable.sa_sigaction = libc::SIG_DFL;
            libc::sigemptyset(&mut waitable.sa_mask);
            if libc::sigaction(libc::SIGCHLD, &waitable, std::ptr::null_mut()) != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(SigAction(current))
    }
}

/// Builds the argv/envp `CString`s and the program path. `argv0` is the
/// child's `argv[0]` (e.g. `cargo` for a symlinked shim); `env` is the
/// child's whole environment; `close_fds` are closed in the child before it
/// waits (the shim's lock fds).
///
/// # Errors
///
/// A string contains a NUL byte.
pub fn prepare(
    program: &Path,
    argv0: &OsStr,
    args: &[OsString],
    env: &[(OsString, OsString)],
    close_fds: &[RawFd],
    sigchld: Option<SigAction>,
) -> io::Result<Prepared> {
    let program = cstring(program.as_os_str())?;
    let mut argv = Vec::with_capacity(args.len() + 1);
    argv.push(cstring(argv0)?);
    for arg in args {
        argv.push(cstring(arg)?);
    }

    let mut envp = Vec::with_capacity(env.len());
    for (key, value) in env {
        let mut pair = Vec::with_capacity(key.as_bytes().len() + value.as_bytes().len() + 1);
        pair.extend_from_slice(key.as_bytes());
        pair.push(b'=');
        pair.extend_from_slice(value.as_bytes());
        envp.push(
            CString::new(pair)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?,
        );
    }

    let mut argv_ptrs: Vec<_> = argv.iter().map(|value| value.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());
    let mut envp_ptrs: Vec<_> = envp.iter().map(|value| value.as_ptr()).collect();
    envp_ptrs.push(std::ptr::null());

    Ok(Prepared {
        program,
        _argv: argv,
        _envp: envp,
        argv_ptrs,
        envp_ptrs,
        close_fds: close_fds.to_vec(),
        sigchld,
        fault_child_setup: crate::fault::active("child-setup"),
        stdio: [None, None],
    })
}

fn cstring(value: &OsStr) -> io::Result<CString> {
    CString::new(value.as_bytes())
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
}

/// A forked child blocked before exec.
#[derive(Debug)]
pub struct Blocked {
    /// The child's pid.
    pub pid: i32,
    go_w: RawFd,
    err_r: RawFd,
    /// Restoring the shim's signal mask after the fork failed: the caller
    /// must not let this child run, and abandons it through its usual
    /// wait-and-retire path (never a blocking wait under the lifecycle lock,
    /// which is held across the fork).
    pub mask_error: Option<io::Error>,
}

/// Forks the child, which blocks until [`Blocked::go`].
///
/// # Errors
///
/// A pipe, signal-mask operation or `fork` failed. If restoring the shim's
/// mask fails after the fork, the child is returned with
/// [`Blocked::mask_error`] set: the caller abandons it (dropping it closes
/// the go pipe, so it exits without exec) and reaps it as usual.
pub fn fork_blocked(prepared: &Prepared) -> io::Result<Blocked> {
    let (go_r, go_w) = cloexec_pipe()?;
    let (err_r, err_w) = match cloexec_pipe() {
        Ok(pipe) => pipe,
        Err(error) => {
            // SAFETY: these descriptors were returned by the first pipe call.
            unsafe {
                libc::close(go_r);
                libc::close(go_w);
            }
            return Err(error);
        }
    };

    // Block the shim's handled signals across the fork (see the child).
    let mask = match crate::signals::block_handled() {
        Ok(mask) => mask,
        Err(error) => {
            close_fd(go_r);
            close_fd(go_w);
            close_fd(err_r);
            close_fd(err_w);
            return Err(error);
        }
    };
    // No watchdog helper pipe end is unflagged while this forks.
    let fork_guard = fork_lock();
    // SAFETY: fork is used to create a child that performs only async-signal-
    // safe operations until execve/_exit. All arguments and pointer arrays
    // were prepared before this call.
    let pid = unsafe { libc::fork() };
    if pid == 0 {
        // The child execs or exits: it never releases the parent's lock.
        std::mem::forget(fork_guard);
    } else {
        drop(fork_guard);
    }
    let restored = if pid != 0 {
        crate::signals::restore_mask(&mask)
    } else {
        Ok(())
    };
    if pid > 0
        && let Err(error) = restored
    {
        // The shim's handled signals would stay blocked: don't run a build
        // nobody can cancel. Hand the child back to be abandoned outside the
        // lifecycle lock.
        close_fd(go_r);
        close_fd(err_w);
        return Ok(Blocked {
            pid,
            go_w,
            err_r,
            mask_error: Some(io::Error::new(
                error.kind(),
                format!("restore the signal mask after fork: {error}"),
            )),
        });
    }
    if pid < 0 {
        let error = io::Error::last_os_error();
        close_fd(go_r);
        close_fd(go_w);
        close_fd(err_r);
        close_fd(err_w);
        return Err(error);
    }
    if pid == 0 {
        // SAFETY: all descriptors are pipe ends opened by this process or
        // inherited descriptors listed by the caller.
        unsafe {
            libc::close(go_w);
            libc::close(err_r);
            for &fd in &prepared.close_fds {
                libc::close(fd);
            }
            // The tee's pipes, onto stdout and stderr (dup2 clears
            // FD_CLOEXEC on the new descriptor; the pipe's own end stays
            // close-on-exec).
            for (target, fd) in [(1, prepared.stdio[0]), (2, prepared.stdio[1])] {
                if let Some(fd) = fd
                    && libc::dup2(fd, target) < 0
                {
                    report_and_exit(err_w, STAGE_STDIO, last_errno(), 127);
                }
            }

            // Reset the shim's handlers to the default, but keep an
            // inherited SIG_IGN (the shim installs no handler for those).
            // SIGPIPE goes back to the default, as std's Command does.
            if prepared.fault_child_setup {
                report_and_exit(err_w, STAGE_SIGNALS, libc::EINVAL, 127);
            }
            for sig in crate::signals::HANDLED {
                let mut current: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(sig, std::ptr::null(), &mut current) != 0 {
                    report_and_exit(err_w, STAGE_SIGNALS, last_errno(), 127);
                }
                if current.sa_sigaction != libc::SIG_IGN
                    && libc::signal(sig, libc::SIG_DFL) == libc::SIG_ERR
                {
                    report_and_exit(err_w, STAGE_SIGNALS, last_errno(), 127);
                }
            }
            if libc::signal(libc::SIGPIPE, libc::SIG_DFL) == libc::SIG_ERR {
                report_and_exit(err_w, STAGE_SIGPIPE, last_errno(), 127);
            }
            // The build gets the SIGCHLD disposition the shim inherited.
            if let Some(SigAction(action)) = &prepared.sigchld
                && libc::sigaction(libc::SIGCHLD, action, std::ptr::null_mut()) != 0
            {
                report_and_exit(err_w, STAGE_SIGCHLD, last_errno(), 127);
            }
            // Only now unblock: the parent blocked the handled signals
            // across the fork, so none ran the shim's handler here.
            let mut empty_mask: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut empty_mask);
            if libc::sigprocmask(libc::SIG_SETMASK, &empty_mask, std::ptr::null_mut()) != 0 {
                report_and_exit(err_w, STAGE_MASK, last_errno(), 127);
            }

            let mut byte = 0u8;
            loop {
                let result = libc::read(go_r, (&mut byte as *mut u8).cast(), 1);
                if result == 1 {
                    break;
                }
                if result == 0 {
                    // The shim abandoned the launch: not an error to report.
                    libc::_exit(127);
                }
                let errno = last_errno();
                if errno != libc::EINTR {
                    report_and_exit(err_w, STAGE_GO, errno, 127);
                }
            }

            libc::execve(
                prepared.program.as_ptr(),
                prepared.argv_ptrs.as_ptr(),
                prepared.envp_ptrs.as_ptr(),
            );
            report_and_exit(err_w, STAGE_EXEC, last_errno(), 126);
        }
    }

    close_fd(go_r);
    close_fd(err_w);
    Ok(Blocked {
        pid,
        go_w,
        err_r,
        mask_error: None,
    })
}

impl Blocked {
    /// Lets the child exec, then reads the error pipe: `Ok(())` once the
    /// exec succeeded. If the child reported a failure, the error says at
    /// which stage ([`GoError::Exec`] for `execve` itself, exit 126;
    /// [`GoError::Setup`] for an earlier step, exit 127). The child must
    /// still be reaped with [`wait`].
    ///
    /// # Errors
    ///
    /// The child reported a failure, or the pipes failed.
    pub fn go(mut self) -> Result<(), GoError> {
        let byte = [1u8];
        let mut write_error = None;
        loop {
            // SAFETY: go_w is the write end of the private handshake pipe and
            // points to one initialized byte.
            let result = unsafe { libc::write(self.go_w, byte.as_ptr().cast(), byte.len()) };
            if result == 1 {
                break;
            }
            let error = io::Error::last_os_error();
            if result < 0 && error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            // Typically EPIPE: the child already exited, maybe after
            // reporting a setup failure, which is read below.
            write_error = Some(if result < 0 {
                error
            } else {
                io::Error::new(io::ErrorKind::WriteZero, "could not write go byte")
            });
            break;
        }
        close_fd(self.go_w);
        self.go_w = -1;

        let mut record = [0u8; 8];
        let mut received = 0usize;
        let outcome = loop {
            // SAFETY: err_r is the read end of the private error pipe and the
            // buffer points to its remaining initialized storage.
            let result = unsafe {
                libc::read(
                    self.err_r,
                    record[received..].as_mut_ptr().cast(),
                    record.len() - received,
                )
            };
            if result < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                break Err(GoError::Pipe(error));
            }
            if result == 0 {
                break match (received, write_error.take()) {
                    (0, None) => Ok(()),
                    (0, Some(error)) => Err(GoError::Pipe(error)),
                    _ => Err(GoError::Pipe(io::Error::new(
                        io::ErrorKind::UnexpectedEof,
                        "short failure report from the build process",
                    ))),
                };
            }
            received += result as usize;
            if received == record.len() {
                let stage = i32::from_ne_bytes(record[..4].try_into().unwrap_or([0; 4]));
                let errno = i32::from_ne_bytes(record[4..].try_into().unwrap_or([0; 4]));
                let error = io::Error::from_raw_os_error(errno);
                break Err(if stage == STAGE_EXEC {
                    GoError::Exec(error)
                } else {
                    GoError::Setup {
                        stage: stage_name(stage),
                        error,
                    }
                });
            }
        };
        close_fd(self.err_r);
        self.err_r = -1;
        outcome
    }
}

/// Why [`Blocked::go`] failed.
#[derive(Debug)]
pub enum GoError {
    /// `execve` failed (the child exited 126).
    Exec(io::Error),
    /// A setup step before exec failed (the child exited 127).
    Setup {
        /// Which step.
        stage: &'static str,
        /// Its errno.
        error: io::Error,
    },
    /// The handshake pipes failed.
    Pipe(io::Error),
}

impl std::fmt::Display for GoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GoError::Exec(error) => write!(f, "exec failed: {error}"),
            GoError::Setup { stage, error } => {
                write!(f, "the build process failed {stage} before exec: {error}")
            }
            GoError::Pipe(error) => write!(f, "launch handshake failed: {error}"),
        }
    }
}

impl std::error::Error for GoError {}

/// In the forked child: writes a (stage, errno) failure record to the error
/// pipe and exits. Async-signal-safe (`write` and `_exit` only).
unsafe fn report_and_exit(err_w: RawFd, stage: i32, errno: i32, code: i32) -> ! {
    let mut record = [0u8; 8];
    record[..4].copy_from_slice(&stage.to_ne_bytes());
    record[4..].copy_from_slice(&errno.to_ne_bytes());
    let mut offset = 0usize;
    while offset < record.len() {
        // SAFETY: err_w is the child's error-pipe write end; the buffer is
        // initialized for the remaining length.
        let result = unsafe {
            libc::write(
                err_w,
                record[offset..].as_ptr().cast(),
                record.len() - offset,
            )
        };
        if result > 0 {
            offset += result as usize;
        } else if result < 0 && last_errno() == libc::EINTR {
            continue;
        } else {
            break;
        }
    }
    // SAFETY: _exit is async-signal-safe and ends the child.
    unsafe { libc::_exit(code) }
}

impl Drop for Blocked {
    fn drop(&mut self) {
        close_fd(self.go_w);
        close_fd(self.err_r);
        self.go_w = -1;
        self.err_r = -1;
    }
}

/// How a child ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    /// Exited with this code.
    Code(i32),
    /// Killed by this signal.
    Signal(i32),
}

/// Waits until the child has exited without reaping it.
///
/// The child remains a zombie, so its pid cannot be reused between signal
/// forwarding retirement and the caller's subsequent [`wait`].
///
/// # Errors
///
/// `waitid` failed.
pub fn wait_exited(pid: i32) -> io::Result<()> {
    if pid <= 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid child pid",
        ));
    }
    let id = libc::id_t::try_from(pid)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "invalid child pid"))?;
    loop {
        // SAFETY: siginfo_t is a C struct for which all-zero is a valid
        // initial value, and waitid will fill it for the requested child.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: P_PID selects the positive child id; WEXITED waits for exit
        // and WNOWAIT leaves the resulting status available for waitpid.
        let result =
            unsafe { libc::waitid(libc::P_PID, id, &mut info, libc::WEXITED | libc::WNOWAIT) };
        if result == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        return Err(error);
    }
}

/// Waits, as the shim's only reaper, until `root` has exited, without
/// reaping it (its pid stays reserved until the caller reaps it). Any other
/// child that exits meanwhile is reaped here: orphans the Linux subreaper
/// adopted, and the holder if it dies early (abnormal, reported by
/// `on_holder_death`). No other thread ever reaps, so nothing can reap the
/// root or the holder behind the shim's back.
///
/// # Errors
///
/// `waitid` failed for a reason other than `EINTR`.
/// Children whose pid must stay their own (unreaped) until released: the
/// dyld watchdog's helpers, from their spawn until their identity is read
/// and they are let go. [`wait_root`] leaves them.
static RESERVED: std::sync::Mutex<Vec<i32>> = std::sync::Mutex::new(Vec::new());
/// Set at the shim's exit: no new helper is reserved (or started).
static HELPERS_CLOSED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Runs `spawn` (which starts a child and returns its pid) with the
/// reservation registry locked, and reserves that pid before the reaper can
/// see its exit. `None` once the shim is exiting ([`quiesce_helpers`]),
/// whether before the spawn or during it: a child spawned after the exit
/// began is killed here at once (it is this process's own unreaped child),
/// so a spawn that outlasts the quiesce's deadline leaves no helper held.
///
/// # Errors
///
/// `spawn`'s error.
pub fn spawn_reserved<T>(
    spawn: impl FnOnce() -> io::Result<(i32, T)>,
) -> Option<io::Result<(i32, T)>> {
    let mut reserved = RESERVED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if HELPERS_CLOSED.load(std::sync::atomic::Ordering::SeqCst) {
        return None;
    }
    let spawned = spawn();
    if let Ok((pid, _)) = &spawned {
        // Only this process's own unreaped child is ever reserved (the
        // guard checks it, and refuses 0, -1, 1, a negative pid, this
        // process and its parent).
        if let Err(error) = crate::sig::check_own_child(*pid) {
            return Some(Err(error));
        }
        // The shim began to exit during the spawn: its quiesce may have
        // given up on this lock already, so the new helper is ended here.
        if HELPERS_CLOSED.load(std::sync::atomic::Ordering::SeqCst) {
            let _ = crate::sig::kill_own_child(*pid, libc::SIGKILL);
            crate::fault::trace("helpers.spawn-closed");
            return None;
        }
        reserved.push(*pid);
    }
    Some(spawned)
}

/// Releases `pid` (see [`spawn_reserved`]): the reaper may reap it now.
pub fn release(pid: i32) {
    let mut reserved = RESERVED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    reserved.retain(|&p| p != pid);
}

fn is_reserved(pid: i32) -> bool {
    RESERVED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(&pid)
}

/// At the shim's exit: no new helper starts, and this waits (at most
/// `limit`) until every reserved helper was let go. It never blocks on the
/// registry's lock (a spawn holds it): it only tries it. At the deadline,
/// each helper still reserved is killed by its reservation (a reserved
/// child is unreaped, so its pid is still its own), so none stays held
/// (stopped) under launchd. True when none was left to kill and every kill
/// was delivered.
pub fn quiesce_helpers(limit: std::time::Duration) -> bool {
    HELPERS_CLOSED.store(true, std::sync::atomic::Ordering::SeqCst);
    let until = std::time::Instant::now() + limit;
    loop {
        let now = std::time::Instant::now();
        match RESERVED.try_lock() {
            Ok(reserved) if reserved.is_empty() => {
                crate::fault::trace("helpers.quiesced");
                return true;
            }
            Ok(mut reserved) if now >= until => {
                let delivered = kill_reserved(&mut reserved);
                crate::fault::trace("helpers.killed");
                return delivered;
            }
            Err(std::sync::TryLockError::Poisoned(poisoned)) if now >= until => {
                return kill_reserved(&mut poisoned.into_inner());
            }
            // Busy (a spawn holds it) past the deadline: give up waiting.
            // That spawn sees the shim closed when it returns (the flag was
            // set first, above), and kills its own new helper
            // ([`spawn_reserved`]); every other helper is let go or killed
            // by whoever holds it.
            Err(std::sync::TryLockError::WouldBlock) if now >= until => {
                crate::fault::trace("helpers.busy");
                return false;
            }
            _ => std::thread::sleep(std::time::Duration::from_millis(5)),
        }
    }
}

/// SIGKILL to every reserved helper, each by its reservation (a reserved
/// pid is this process's unreaped child, and the guard, `sig`, refuses
/// anything else). Every pid is tried, whatever an earlier one gave; only
/// then is the registry cleared. True when every kill was delivered.
fn kill_reserved(reserved: &mut Vec<i32>) -> bool {
    let mut delivered = true;
    for &pid in reserved.iter() {
        if crate::sig::kill_own_child(pid, libc::SIGKILL).is_err() {
            delivered = false;
        }
    }
    reserved.clear();
    delivered
}

/// Held across every fork of a build child, and across the creation of a
/// watchdog helper's pipe until both its ends are close-on-exec (macOS has
/// no `pipe2`): a fork never inherits an unflagged helper pipe end.
static FORK_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Takes [`FORK_LOCK`].
#[doc(hidden)]
pub fn fork_lock() -> std::sync::MutexGuard<'static, ()> {
    FORK_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub fn wait_root(
    root: i32,
    holder: Option<i32>,
    on_holder_death: &mut dyn FnMut(),
) -> io::Result<()> {
    loop {
        // SAFETY: an all-zero siginfo_t is a valid output buffer.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: P_ALL with WEXITED|WNOWAIT reports one exited child
        // without reaping it.
        let result =
            unsafe { libc::waitid(libc::P_ALL, 0, &mut info, libc::WEXITED | libc::WNOWAIT) };
        if result != 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        let pid = exited_pid(&info);
        if pid <= 0 {
            continue;
        }
        // Only an exit counts. macOS also reports a stopped (or continued)
        // child here, and with WNOWAIT the report would repeat forever: a
        // stopped holder isn't dead. Consume that state change without
        // reaping, and keep waiting.
        if !matches!(
            info.si_code,
            libc::CLD_EXITED | libc::CLD_KILLED | libc::CLD_DUMPED
        ) {
            // SAFETY: an all-zero siginfo_t is a valid output buffer; pid is
            // our own child. Without WEXITED this collects only a stop or
            // continue report, and can never reap an exit (the root must
            // stay unreaped).
            unsafe {
                let mut consumed: libc::siginfo_t = std::mem::zeroed();
                let id = libc::id_t::try_from(pid).unwrap_or(0);
                libc::waitid(
                    libc::P_PID,
                    id,
                    &mut consumed,
                    libc::WSTOPPED | libc::WCONTINUED | libc::WNOHANG,
                );
            }
            crate::fault::trace("wait.state-change");
            continue;
        }
        if pid == root {
            return Ok(());
        }
        if Some(pid) == holder {
            on_holder_death();
        }
        // A reserved helper's pid stays its own until it is released (its
        // identity is read first): leave it, and look again shortly.
        if is_reserved(pid) {
            std::thread::sleep(std::time::Duration::from_millis(5));
            continue;
        }
        crate::fault::trace("wait.reaped-other");
        let mut status = 0;
        // SAFETY: pid is our own child that has exited.
        unsafe {
            libc::waitpid(pid, &mut status, libc::WNOHANG);
        }
    }
}

#[cfg(target_os = "linux")]
fn exited_pid(info: &libc::siginfo_t) -> i32 {
    // SAFETY: waitid filled the siginfo for an exited child.
    unsafe { info.si_pid() }
}

#[cfg(not(target_os = "linux"))]
fn exited_pid(info: &libc::siginfo_t) -> i32 {
    info.si_pid
}

/// Reaps `pid`, which [`wait_root`] reported exited, without blocking.
///
/// # Errors
///
/// `waitpid` failed, or `pid` hadn't exited after all.
pub fn reap_exited(pid: i32) -> io::Result<Exit> {
    let mut status = 0;
    loop {
        // SAFETY: status is a valid output and pid is our exited child.
        let result = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
        if result == pid {
            if libc::WIFEXITED(status) {
                return Ok(Exit::Code(libc::WEXITSTATUS(status)));
            }
            if libc::WIFSIGNALED(status) {
                return Ok(Exit::Signal(libc::WTERMSIG(status)));
            }
            return Err(io::Error::other("child ended in an unknown wait state"));
        }
        if result == 0 {
            return Err(io::Error::other("the build process had not exited"));
        }
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
}

/// `waitpid` for `pid`, retrying on `EINTR`.
///
/// # Errors
///
/// `waitpid` failed.
pub fn wait(pid: i32) -> io::Result<Exit> {
    let mut status = 0;
    loop {
        // SAFETY: status is a valid writable output pointer and pid is the
        // requested child process.
        let result = unsafe { libc::waitpid(pid, &mut status, 0) };
        if result == pid {
            if libc::WIFEXITED(status) {
                return Ok(Exit::Code(libc::WEXITSTATUS(status)));
            }
            if libc::WIFSIGNALED(status) {
                return Ok(Exit::Signal(libc::WTERMSIG(status)));
            }
            return Err(io::Error::other("child ended in an unknown wait state"));
        }
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
    }
}

fn close_fd(fd: RawFd) {
    if fd >= 0 {
        // SAFETY: callers pass an owned descriptor or -1; closing an already
        // closed descriptor only reports EBADF and is intentionally ignored.
        unsafe {
            libc::close(fd);
        }
    }
}

fn cloexec_pipe() -> io::Result<(RawFd, RawFd)> {
    let mut fds = [-1; 2];
    #[cfg(target_os = "linux")]
    {
        // SAFETY: fds points to two writable integers for pipe2 to fill.
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        // SAFETY: fds points to two writable integers for pipe to fill.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
            return Err(io::Error::last_os_error());
        }
        for &fd in &fds {
            // SAFETY: fd is an open pipe descriptor returned by pipe.
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
            if flags < 0
                // SAFETY: fd is open and flags contains its descriptor flags.
                || unsafe { libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0
            {
                let error = io::Error::last_os_error();
                close_fd(fds[0]);
                close_fd(fds[1]);
                return Err(error);
            }
        }
    }
    Ok((fds[0], fds[1]))
}

#[cfg(target_os = "linux")]
fn last_errno() -> libc::c_int {
    // SAFETY: libc returns this thread's errno storage pointer.
    unsafe { *libc::__errno_location() }
}

#[cfg(any(target_os = "macos", target_os = "ios", target_os = "freebsd"))]
fn last_errno() -> libc::c_int {
    // SAFETY: libc returns this thread's errno storage pointer.
    unsafe { *libc::__error() }
}
