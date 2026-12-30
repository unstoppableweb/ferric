//! Signal handling for the shim. `SA_SIGINFO` handlers for SIGINT, SIGTERM
//! and SIGHUP record signals in a self-pipe; a thread forwards each to the
//! current build child and then to the rest of the build's process tree
//! ([`crate::tree`]): identity-bound (no pid it didn't verify can be hit),
//! with extra rounds for late descendants, a backstop lineage sweep until
//! the tree is stable, and, once the child has exited, a last sweep that
//! reports any build process still running. Kache's verified daemon is never
//! signalled. The shim never exits before its child does.
//!
//! Whole-tree cancellation is guaranteed on Linux (subreaper) and is best
//! effort with a backstop on macOS; see [`crate::tree`] for the residual.

use std::collections::BTreeSet;
use std::io::{self, Write};
use std::os::fd::RawFd;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::procinfo::{self, Ident};
use crate::tree::{DaemonSpec, Tree};

/// The signals the shim handles: the terminal's ^C, ^\ and hangup, and
/// TERM.
pub const HANDLED: [i32; 4] = [libc::SIGINT, libc::SIGQUIT, libc::SIGTERM, libc::SIGHUP];

static INSTALLED: AtomicBool = AtomicBool::new(false);
static WRITE_FD: AtomicI32 = AtomicI32::new(-1);
/// The build processes still running when the last root retired (see
/// [`take_survivors`]).
static SURVIVORS: Mutex<Vec<(i32, u64)>> = Mutex::new(Vec::new());
/// Debug builds only: a file the handler appends one byte to for each
/// signal record it queues (`FERRIC_TEST_SIGNAL_ACK`), so a test can send
/// the next signal only once the last one is queued (standard signals sent
/// faster coalesce). -1 otherwise.
static ACK_FD: AtomicI32 = AtomicI32::new(-1);
/// macOS: the forwarder's kqueue (the self-pipe plus members' forks).
static KQ: AtomicI32 = AtomicI32::new(-1);
/// The controlling terminal, opened once at install (-1: none).
static TTY_FD: AtomicI32 = AtomicI32::new(-1);
/// Whether ferric was its terminal's foreground group at the forwarder's
/// last wake: the answer when the terminal can no longer say (its session
/// leader just died from the same ^C or ^\, which detaches it).
static FOREGROUND: AtomicBool = AtomicBool::new(false);

/// The installed handlers and their forwarding thread.
#[derive(Debug)]
pub struct Forwarder {
    _installed: (),
}

/// Where forwarding problems are recorded as events.
static EVENTS_HOME: std::sync::OnceLock<crate::home::Home> = std::sync::OnceLock::new();

/// Kache's daemon, if Kache is on.
static DAEMON: std::sync::OnceLock<Option<DaemonSpec>> = std::sync::OnceLock::new();

/// Where the shim's build child is in its life. Only the main thread
/// moves it, and only the main thread reaps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// No child.
    Idle,
    /// Forked (blocked or running): signals reach it.
    Running(i32),
    /// Exited but not reaped: its pid is still reserved, and signals still
    /// reach its tree.
    Exited(i32),
    /// Reaped: nothing is signalled any more.
    Reaped,
}

/// Everything the shim's threads share about its build child, behind one
/// mutex ([`LIFE`]). It's held only for short, non-blocking steps: never
/// across the drain, holder IPC, ledger I/O, a sleep or a blocking wait.
/// Helpers take `&mut Lifecycle` and never lock it themselves.
#[derive(Debug)]
struct Lifecycle {
    phase: Phase,
    tree: Option<Tree>,
    /// The last retired child's tree, kept while its survivors may run: a
    /// cancel between attempts is swept through it (so it reaches
    /// processes they started since), and the next attempt adopts its
    /// members.
    retired: Option<Tree>,
    /// The latest cancel: the signal, plus 256 if it was PID-directed (0:
    /// none).
    cancel: i32,
    /// Who got which signal during the current child's life, as (pid,
    /// start, signal): no round sends the same signal to the same process
    /// twice.
    signalled: BTreeSet<(i32, u64, i32)>,
}

impl Lifecycle {
    /// The root, while signals may still reach its tree.
    fn active_root(&self) -> Option<i32> {
        match self.phase {
            Phase::Running(root) | Phase::Exited(root) => Some(root),
            Phase::Idle | Phase::Reaped => None,
        }
    }
}

static LIFE: Mutex<Lifecycle> = Mutex::new(Lifecycle {
    phase: Phase::Idle,
    tree: None,
    retired: None,
    cancel: 0,
    signalled: BTreeSet::new(),
});

/// Drain markers requested by `retire_child`, and how many the forwarder
/// has reached (signal number 0 in the self-pipe is a drain marker).
static DRAIN_REQUESTED: AtomicU64 = AtomicU64::new(0);
static DRAINED: (Mutex<u64>, std::sync::Condvar) = (Mutex::new(0), std::sync::Condvar::new());

/// A self-pipe record that only wakes the forwarder to sweep the tree (not
/// a signal number the shim handles).
const WAKE: u8 = 254;

/// When the current child was published (`None`: no child).
static CHILD_SINCE: Mutex<Option<Instant>> = Mutex::new(None);

/// How often the forwarder sweeps the process table while a build runs:
/// more often at first, then rarely. On macOS fork and exec events do the
/// main work and this is the backstop; on Linux it is how members are
/// found (the main thread reaps adopted orphans, never the forwarder).
fn refresh_interval() -> Duration {
    let since = *lock(&CHILD_SINCE);
    match since.map(|t| t.elapsed()) {
        Some(age) if age < Duration::from_secs(5) => Duration::from_millis(250),
        _ => Duration::from_millis(1000),
    }
}

/// Delays of the extra rounds after a signal, for descendants started late.
const ROUNDS_MS: [u64; 5] = [10, 40, 100, 200, 400];

/// How long the backstop sweep after a signal may run before it stops even
/// if the tree is still changing.
const BACKSTOP: Duration = Duration::from_millis(500);

/// How long, after the child exits following a cancel, build processes get
/// to exit before they are reported as survivors.
const SURVIVOR_GRACE: Duration = Duration::from_secs(1);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn emit(event: &str, data: serde_json::Value) {
    if let Some(home) = EVENTS_HOME.get() {
        crate::events::emit(home, event, data);
    }
}

/// Installs the handlers and starts the forwarding thread. Forwarding
/// problems are recorded as events in `events_home`; `daemon` names Kache's
/// shared daemon (when Kache is on), which is never signalled. On Linux the
/// shim becomes a child subreaper, so the build's orphans stay its
/// descendants.
///
/// # Errors
///
/// Signal actions, the self-pipe, the kqueue, the subreaper flag or the
/// forwarding thread could not be set up.
pub fn install(
    events_home: &crate::home::Home,
    daemon: Option<DaemonSpec>,
) -> io::Result<Forwarder> {
    let _ = EVENTS_HOME.set(events_home.clone());
    let _ = DAEMON.set(daemon);
    if INSTALLED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "signal forwarding is already installed",
        ));
    }
    if crate::fault::active("signals-install") {
        INSTALLED.store(false, Ordering::Release);
        return Err(io::Error::other("injected signal-setup failure"));
    }

    #[cfg(target_os = "linux")]
    {
        // SAFETY: prctl with PR_SET_CHILD_SUBREAPER takes a flag argument.
        if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } != 0 {
            INSTALLED.store(false, Ordering::Release);
            return Err(io::Error::last_os_error());
        }
    }

    let (read_fd, write_fd) = match make_pipe() {
        Ok(pipe) => pipe,
        Err(error) => {
            INSTALLED.store(false, Ordering::Release);
            return Err(error);
        }
    };
    WRITE_FD.store(write_fd, Ordering::Release);
    #[cfg(debug_assertions)]
    if let Some(path) = std::env::var_os("FERRIC_TEST_SIGNAL_ACK").and_then(|p| {
        std::ffi::CString::new(std::os::unix::ffi::OsStrExt::as_bytes(p.as_os_str())).ok()
    }) {
        // SAFETY: open with a valid C string; the fd is kept for the shim's
        // life, like the self-pipe.
        let fd = unsafe {
            libc::open(
                path.as_ptr(),
                libc::O_WRONLY | libc::O_APPEND | libc::O_CREAT | libc::O_CLOEXEC,
                0o600,
            )
        };
        ACK_FD.store(fd, Ordering::Release);
    }
    // SAFETY: open with a constant path; the fd is kept for the shim's life.
    let tty = unsafe {
        libc::open(
            c"/dev/tty".as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        )
    };
    TTY_FD.store(tty, Ordering::Release);
    FOREGROUND.store(foreground_now().unwrap_or(false), Ordering::Release);
    #[cfg(target_os = "macos")]
    {
        if let Err(error) = make_kqueue(read_fd) {
            WRITE_FD.store(-1, Ordering::Release);
            close_fd(read_fd);
            close_fd(write_fd);
            INSTALLED.store(false, Ordering::Release);
            return Err(error);
        }
    }

    let mut previous: [libc::sigaction; HANDLED.len()] =
        // SAFETY: sigaction is a C struct; zero is a valid initial value
        // before sigaction fills it with the previous action.
        unsafe { std::mem::zeroed() };
    let mut installed = 0usize;
    for &sig in &HANDLED {
        // Keep an inherited SIG_IGN (`nohup`, background jobs of a
        // non-interactive shell): no handler, so the child inherits it too.
        let mut current: libc::sigaction =
            // SAFETY: filled by sigaction below before it is read.
            unsafe { std::mem::zeroed() };
        // SAFETY: a null new action only queries the current one.
        if unsafe { libc::sigaction(sig, std::ptr::null(), &mut current) } != 0 {
            let error = io::Error::last_os_error();
            rollback_handlers(&previous, installed, read_fd, write_fd);
            return Err(error);
        }
        if current.sa_sigaction == libc::SIG_IGN {
            previous[installed] = current;
            installed += 1;
            continue;
        }
        let mut action: libc::sigaction =
            // SAFETY: the struct is initialized immediately below before use.
            unsafe { std::mem::zeroed() };
        action.sa_sigaction = handler as *const () as usize;
        action.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
        // SAFETY: action.sa_mask is a valid sigset_t initialized above.
        if unsafe { libc::sigemptyset(&mut action.sa_mask) } != 0 {
            let error = io::Error::last_os_error();
            rollback_handlers(&previous, installed, read_fd, write_fd);
            return Err(error);
        }
        // SAFETY: sigaction receives a valid action and output struct.
        if unsafe { libc::sigaction(sig, &action, &mut previous[installed]) } != 0 {
            let error = io::Error::last_os_error();
            rollback_handlers(&previous, installed, read_fd, write_fd);
            return Err(error);
        }
        installed += 1;
    }

    // The forwarder must never take a job-control stop (it would stall a
    // pool's ledger section on the main thread's behalf): a new thread
    // inherits the spawning thread's mask, so block the stops here around
    // the spawn, not only once the thread runs.
    let job_control = block_signals(&[libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU]);
    let thread_result = thread::Builder::new()
        .name("ferric-signal-forwarder".to_owned())
        .spawn(move || forward_signals(read_fd));
    if let Ok(old) = job_control {
        // SAFETY: `old` came from pthread_sigmask; restores this thread's mask.
        unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
        }
    }
    if let Err(error) = thread_result {
        rollback_handlers(&previous, installed, read_fd, write_fd);
        return Err(error);
    }
    Ok(Forwarder { _installed: () })
}

/// Spawns a helper thread that never takes a job-control stop (`SIGTSTP`,
/// `SIGTTIN`, `SIGTTOU`): a stop delivered to it would halt the whole
/// process, perhaps while the main thread holds a pool's ledger. A new
/// thread inherits its creator's mask, so the stops are blocked here around
/// the spawn (no window before the thread could block them itself), then
/// this thread's mask is restored.
pub(crate) fn spawn_without_job_control(f: impl FnOnce() + Send + 'static) {
    let old = block_signals(&[libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU]);
    let _ = thread::Builder::new().spawn(f);
    if let Ok(old) = old {
        // SAFETY: `old` came from pthread_sigmask; restores this thread's mask.
        unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, &old, std::ptr::null_mut());
        }
    }
}

/// Blocks `sigs` in the calling thread; the previous mask.
fn block_signals(sigs: &[i32]) -> io::Result<libc::sigset_t> {
    // SAFETY: both sets are initialized before use; changes this thread's
    // mask only.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        let mut old: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for &sig in sigs {
            libc::sigaddset(&mut set, sig);
        }
        let rc = libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut old);
        if rc == 0 {
            Ok(old)
        } else {
            Err(io::Error::from_raw_os_error(rc))
        }
    }
}

#[cfg(target_os = "macos")]
fn make_kqueue(read_fd: RawFd) -> io::Result<()> {
    // SAFETY: kqueue has no arguments.
    let kq = unsafe { libc::kqueue() };
    if kq < 0 {
        return Err(io::Error::last_os_error());
    }
    let change = libc::kevent {
        ident: usize::try_from(read_fd).unwrap_or(0),
        filter: libc::EVFILT_READ,
        flags: libc::EV_ADD,
        fflags: 0,
        data: 0,
        udata: std::ptr::null_mut(),
    };
    // SAFETY: one valid change record and no event output.
    if unsafe { libc::kevent(kq, &change, 1, std::ptr::null_mut(), 0, std::ptr::null()) } != 0 {
        let error = io::Error::last_os_error();
        close_fd(kq);
        return Err(error);
    }
    KQ.store(kq, Ordering::Release);
    Ok(())
}

impl Forwarder {
    /// Forks the build child with `fork` (it stays blocked until go) and
    /// publishes it, all under the lifecycle lock, so no other thread ever
    /// sees a forked child that isn't published. `holder` is never part of
    /// its tree; `token` is the build token in its environment
    /// ([`crate::tree::TOKEN_ENV`]). Also returns the first signal that
    /// arrived before the child was published: the caller must then not let
    /// it run, and should end with that signal instead.
    ///
    /// # Errors
    ///
    /// `fork` failed (nothing was forked), or the child's identity could
    /// not be read (the child exists: the caller must abandon it).
    pub fn launch<T>(
        &self,
        holder: Option<i32>,
        token: Option<&str>,
        fork: impl FnOnce() -> io::Result<T>,
        pid_of: impl Fn(&T) -> i32,
    ) -> Result<(T, Option<i32>), LaunchError<T>> {
        // Read before taking the lock (no inspection inside it): the tree
        // excludes the holder by identity, never by a pid the kernel can
        // reuse once an early-dead holder is reaped. Unreadable: not
        // excluded (the holder ignores the signals the tree is sent).
        let holder = holder.and_then(|pid| crate::procinfo::ident(pid).ok().flatten());
        let mut life = lock(&LIFE);
        let child = fork().map_err(LaunchError::Fork)?;
        crate::fault::pause("launch.after-fork");
        let pid = pid_of(&child);
        // A child that already failed its setup is a zombie, whose identity
        // record may be unreadable: fall back to the process-table record.
        let root = match procinfo::ident(pid) {
            Ok(Some(id)) => id,
            found => match procinfo::start_time(pid) {
                Some(start) => Ident {
                    pid,
                    ppid: i32::try_from(std::process::id()).unwrap_or(0),
                    pgid: procinfo::pgid(pid).unwrap_or(0),
                    uid: 0,
                    start,
                    uniq: 0,
                    puniq: 0,
                    version: 0,
                    orig_pversion: 0,
                },
                None => {
                    let error = match found {
                        Err(error) => error,
                        _ => io::Error::new(
                            io::ErrorKind::NotFound,
                            "the build process vanished before it ran",
                        ),
                    };
                    // Published anyway, so the abandon path retires it.
                    life.phase = Phase::Running(pid);
                    return Err(LaunchError::Identity(child, error));
                }
            },
        };
        let shim = i32::try_from(std::process::id()).unwrap_or(0);
        life.tree = Some(Tree::new(
            root,
            shim,
            holder,
            KQ.load(Ordering::Acquire),
            token,
        ));
        life.signalled.clear();
        life.cancel = 0;
        life.phase = Phase::Running(pid);
        *lock(&CHILD_SINCE) = Some(Instant::now());
        let pending = first_signal(PENDING.swap(0, Ordering::AcqRel));
        drop(life);
        // Wake the forwarder so it sweeps now.
        let fd = WRITE_FD.load(Ordering::Acquire);
        if fd >= 0 {
            let wake = [WAKE, 0u8];
            // SAFETY: fd is the self-pipe's write end; wake is two bytes.
            let _ = unsafe { libc::write(fd, wake.as_ptr().cast(), wake.len()) };
        }
        Ok((child, pending))
    }

    /// Retires the child `root`, which [`crate::launch::wait_root`] saw
    /// exit, and reaps it:
    /// 1. publish `Exited` (signals still reach its tree; its pid stays
    ///    reserved);
    /// 2. drain the signals already queued, without the lock, so they are
    ///    forwarded normally;
    /// 3. if a cancel was forwarded, sweep and deliver the latest one to new
    ///    and surviving processes, a step at a time, through a short grace,
    ///    then report any still running;
    /// 4. reap it without blocking, and publish `Reaped`.
    ///
    /// # Errors
    ///
    /// The root could not be reaped.
    pub fn retire_and_reap(&self, root: i32) -> io::Result<crate::launch::Exit> {
        lock(&LIFE).phase = Phase::Exited(root);
        crate::fault::pause("retire.before-drain");
        drain();
        let daemon = verified_daemon();
        let until = Instant::now() + SURVIVOR_GRACE;
        let mut survivors = Vec::new();
        loop {
            let finished = {
                let mut life = lock(&LIFE);
                let cancel = life.cancel;
                if cancel == 0 {
                    break;
                }
                // The latest cancel (an escalation included), to processes
                // started since and to survivors that haven't had it.
                sweep(&mut life);
                deliver(&mut life, cancel & 0xff, cancel & 256 != 0, daemon.as_ref());
                survivors = still_running(&life, daemon.as_ref());
                survivors.is_empty() || Instant::now() >= until
            };
            if finished {
                break;
            }
            crate::fault::pause("retire.grace-iter");
            thread::sleep(Duration::from_millis(50));
        }
        let cancel = lock(&LIFE).cancel;
        LAST_CANCEL.store(cancel & 0xff, Ordering::Release);
        report_survivors(&survivors, cancel & 0xff);
        // Without a cancel there was no grace loop: still take the members
        // that outlived the root (a cargo that died, leaving a `rustc`), so
        // the target's lease can stay with them.
        if cancel == 0 {
            let mut life = lock(&LIFE);
            sweep(&mut life);
            // Debug builds only: the window between the snapshot and its
            // checks, which the group check after it covers.
            crate::fault::pause("retire.after-sweep");
            survivors = still_running(&life, daemon.as_ref());
        }
        *lock(&SURVIVORS) = survivors.iter().map(|id| (id.pid, id.start)).collect();
        crate::fault::pause("retire.before-reap");
        let mut life = lock(&LIFE);
        // A cancel that came after the read above (while the root was
        // being retired) is cleared below: keep it, so a build cancelled
        // now is never run again.
        if life.cancel != 0 {
            LAST_CANCEL.store(life.cancel & 0xff, Ordering::Release);
        }
        let status = crate::launch::reap_exited(root);
        crate::fault::trace("retire.reaped");
        life.phase = Phase::Reaped;
        life.retired = life.tree.take();
        life.signalled.clear();
        life.cancel = 0;
        *lock(&CHILD_SINCE) = None;
        PENDING.store(0, Ordering::Release);
        status
    }
}

/// The cancel signal forwarded to the last root before it retired (0:
/// none), taken once: a build cancelled after a watchdog kill is never run
/// again.
#[must_use]
pub fn take_last_cancel() -> i32 {
    LAST_CANCEL.swap(0, Ordering::AcqRel)
}

static LAST_CANCEL: AtomicI32 = AtomicI32::new(0);

/// Whether a cancel came since the last root was reaped (it waits for the
/// next child): a rerun is never started after it.
#[must_use]
pub fn cancel_pending() -> bool {
    PENDING.load(Ordering::Acquire) != 0
}

/// Whether `member` is the verified Kache daemon or one of its processes
/// (by the running child's recorded edges): never signalled by the build's
/// cancel, nor killed by the dyld watchdog.
#[must_use]
pub fn exempt(member: &Ident) -> bool {
    let daemon = verified_daemon();
    if daemon
        .as_ref()
        .is_some_and(|d| d.pid == member.pid && d.start == member.start)
    {
        return true;
    }
    let life = lock(&LIFE);
    life.tree
        .as_ref()
        .is_some_and(|tree| tree.exempt(member, daemon.as_ref()))
}

/// Adds the earlier attempts' processes to the running child's tree: the
/// last retired tree's members (swept again, so processes they started
/// since are in it), and `members` (pid, start time: the survivors the
/// lease hand-off carries). They still hold the build's lease, so a cancel
/// of this attempt reaches them too. A pid whose start time changed
/// (reused) is skipped. A cancel this attempt already got is sent to them
/// now, recorded as delivered (the retire's pass doesn't send it again),
/// and, for a terminal signal, not to those in the shim's own process
/// group (the terminal already reached them), as `deliver` does.
pub fn adopt(members: &[(i32, u64)]) {
    let daemon = verified_daemon();
    let mut life = lock(&LIFE);
    let mut wanted: Vec<(i32, u64)> = members.to_vec();
    // The verified Kache daemon and its processes, by the retired tree's
    // recorded edges (an adopted member has none in the new tree): never
    // adopted, so never a cancel target.
    let mut exempt: Vec<(i32, u64)> = Vec::new();
    if let Some(d) = &daemon {
        exempt.push((d.pid, d.start));
    }
    if let Some(retired) = life.retired.take() {
        let current = life.tree.take();
        life.tree = Some(retired);
        sweep(&mut life);
        if let Some(old) = life.tree.as_ref() {
            let root = old.root();
            for member in old.members() {
                if old.exempt(&member, daemon.as_ref()) {
                    exempt.push((member.pid, member.start));
                } else if member.pid != root.pid && !wanted.contains(&(member.pid, member.start)) {
                    wanted.push((member.pid, member.start));
                }
            }
        }
        life.tree = current;
    }
    wanted.retain(|key| !exempt.contains(key));
    let cancel = life.cancel & 0xff;
    let pid_directed = life.cancel & 256 != 0;
    // SAFETY: getpgrp has no arguments.
    let shim_pgid = unsafe { libc::getpgrp() };
    let Lifecycle {
        tree, signalled, ..
    } = &mut *life;
    let Some(tree) = tree.as_mut() else {
        return;
    };
    for (pid, start) in wanted {
        let Ok(Some(id)) = crate::procinfo::ident(pid) else {
            continue;
        };
        if id.start != start || tree.exempt(&id, daemon.as_ref()) {
            continue;
        }
        tree.adopt(id);
        let reached_by_terminal = !pid_directed && id.pgid == shim_pgid;
        if cancel != 0
            && !reached_by_terminal
            && !signalled.contains(&(id.pid, id.start, cancel))
            && matches!(
                crate::procinfo::signal(&id, cancel),
                Ok(procinfo::Sent::Delivered)
            )
        {
            signalled.insert((id.pid, id.start, cancel));
        }
    }
}

/// The build processes (pid, start time) that were still running when the
/// last root retired, taken once.
#[must_use]
pub fn take_survivors() -> Vec<(i32, u64)> {
    std::mem::take(&mut *lock(&SURVIVORS))
}

/// Why [`Forwarder::launch`] failed.
#[derive(Debug)]
pub enum LaunchError<T> {
    /// `fork` failed: there is no child.
    Fork(io::Error),
    /// The child's identity couldn't be read: the child exists, and the
    /// caller must abandon it through the usual wait-and-retire path.
    Identity(T, io::Error),
}

/// Sends a drain marker through the self-pipe and waits (bounded) until the
/// forwarder reaches it, so every signal queued before now was forwarded.
/// Never called with the lifecycle lock held: the forwarder needs it.
fn drain() {
    let target = DRAIN_REQUESTED.fetch_add(1, Ordering::AcqRel) + 1;
    let fd = WRITE_FD.load(Ordering::Acquire);
    if fd < 0 {
        return;
    }
    let marker = [0u8, 0u8];
    // SAFETY: fd is the self-pipe's write end; marker is two bytes.
    let written = unsafe { libc::write(fd, marker.as_ptr().cast(), marker.len()) };
    if written == 2 {
        let (lock_, cvar) = &DRAINED;
        let guard = lock(lock_);
        let _ = cvar
            .wait_timeout_while(guard, Duration::from_secs(2), |done| *done < target)
            .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
}

/// Signals that arrived while no child was published, as a bitmask.
static PENDING: AtomicU64 = AtomicU64::new(0);

fn first_signal(mask: u64) -> Option<i32> {
    (mask != 0).then(|| i32::try_from(mask.trailing_zeros()).unwrap_or(0))
}

/// Resets `sig` to its default action and raises it on this process, so the
/// caller sees the same death as the child. Falls back to exiting 128+sig.
pub fn reraise(sig: i32) -> ! {
    // No dyld-watchdog helper stays held (stopped) after this exit: the
    // signal ends the process before `main` returns.
    crate::launch::quiesce_helpers(std::time::Duration::from_secs(5));
    // SAFETY: action is zero-initialized, then its mask/flags/handler are set
    // before it is installed as this signal's default disposition.
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = libc::SIG_DFL;
        action.sa_flags = 0;
        libc::sigemptyset(&mut action.sa_mask);
        libc::sigaction(sig, &action, std::ptr::null_mut());

        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, sig);
        libc::sigprocmask(libc::SIG_UNBLOCK, &set, std::ptr::null_mut());
    }
    crate::sig::raise_self(sig);
    std::process::exit(128 + sig);
}

extern "C" fn handler(sig: libc::c_int, info: *mut libc::siginfo_t, _context: *mut libc::c_void) {
    // SAFETY: this returns the calling thread's errno storage used by libc.
    let errno = unsafe { *errno_location() };
    let fd = WRITE_FD.load(Ordering::Relaxed);
    if fd >= 0 && !info.is_null() {
        let record = [sig as u8, u8::from(sender_pid(info) != 0)];
        // SAFETY: signal handlers may call write; the descriptor is the
        // installed non-blocking pipe and record points to two initialized
        // bytes (a write this small is atomic on a pipe).
        unsafe {
            libc::write(fd, record.as_ptr().cast(), record.len());
        }
        let ack = ACK_FD.load(Ordering::Relaxed);
        if ack >= 0 {
            // SAFETY: write is async-signal-safe; the byte is initialized.
            unsafe {
                libc::write(ack, record.as_ptr().cast(), 1);
            }
        }
    }
    // SAFETY: errno_location returns this thread's errno storage.
    unsafe {
        *errno_location() = errno;
    }
}

#[cfg(target_os = "linux")]
fn errno_location() -> *mut libc::c_int {
    // SAFETY: libc returns this thread's errno storage pointer.
    unsafe { libc::__errno_location() }
}

#[cfg(target_os = "macos")]
fn errno_location() -> *mut libc::c_int {
    // SAFETY: libc returns this thread's errno storage pointer.
    unsafe { libc::__error() }
}

#[cfg(target_os = "linux")]
fn sender_pid(info: *mut libc::siginfo_t) -> libc::pid_t {
    // SAFETY: info is checked for null by the handler and provided by sigaction.
    unsafe { (*info).si_pid() }
}

#[cfg(target_os = "macos")]
fn sender_pid(info: *mut libc::siginfo_t) -> libc::pid_t {
    // SAFETY: info is checked for null by the handler and provided by sigaction.
    unsafe { (*info).si_pid }
}

/// The forwarding thread. If it can't go on (its wait or the self-pipe
/// failed), forwarding is over: it says so and restores the default
/// actions, so a later signal ends the shim the default way instead of
/// vanishing into a pipe nobody reads. It never reaps anything.
fn forward_signals(read_fd: RawFd) {
    let error = run_forwarder(read_fd);
    for sig in HANDLED {
        // SAFETY: SIG_DFL is a valid disposition for these signals.
        unsafe {
            libc::signal(sig, libc::SIG_DFL);
        }
    }
    let _ = writeln!(
        io::stderr().lock(),
        "ferric: signal forwarding stopped ({error}); a cancel now ends ferric without reaching the build"
    );
    emit(
        "signal.forwarder_failed",
        serde_json::json!({ "error": error.to_string() }),
    );
}

/// One wake of the forwarder: whether the self-pipe has records, and which
/// members forked or exec'd (macOS).
struct Wake {
    pipe: bool,
    forks: Vec<i32>,
}

#[cfg(target_os = "macos")]
fn wait_for_events(read_fd: RawFd, timeout: Duration) -> io::Result<Wake> {
    let _ = read_fd;
    let kq = KQ.load(Ordering::Acquire);
    // SAFETY: an all-zero kevent array is a valid output buffer.
    let mut events: [libc::kevent; 64] = unsafe { std::mem::zeroed() };
    let spec = libc::timespec {
        tv_sec: libc::time_t::try_from(timeout.as_secs()).unwrap_or(1),
        tv_nsec: libc::c_long::from(timeout.subsec_nanos()),
    };
    // SAFETY: valid output buffer of the stated length, no changes.
    let n = unsafe {
        libc::kevent(
            kq,
            std::ptr::null(),
            0,
            events.as_mut_ptr(),
            libc::c_int::try_from(events.len()).unwrap_or(64),
            &spec,
        )
    };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut wake = Wake {
        pipe: false,
        forks: Vec::new(),
    };
    for event in &events[..usize::try_from(n).unwrap_or(0)] {
        if event.filter == libc::EVFILT_READ {
            wake.pipe = true;
        } else if event.filter == libc::EVFILT_PROC
            && event.fflags & (libc::NOTE_FORK | libc::NOTE_EXEC) != 0
        {
            wake.forks.push(i32::try_from(event.ident).unwrap_or(0));
        }
    }
    Ok(wake)
}

#[cfg(not(target_os = "macos"))]
fn wait_for_events(read_fd: RawFd, timeout: Duration) -> io::Result<Wake> {
    let mut pollfd = libc::pollfd {
        fd: read_fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let millis = i32::try_from(timeout.as_millis()).unwrap_or(1000);
    // SAFETY: one valid pollfd for the self-pipe's read end.
    let ready = unsafe { libc::poll(&mut pollfd, 1, millis) };
    if ready < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(Wake {
        pipe: ready > 0,
        forks: Vec::new(),
    })
}

fn run_forwarder(read_fd: RawFd) -> io::Error {
    // Job-control stops go to the main thread, which blocks them inside
    // ledger sections: a stop delivered here would stall a pool's ledger
    // for the whole machine.
    // SAFETY: a set initialized below; blocks signals in this thread only.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for sig in [libc::SIGTSTP, libc::SIGTTIN, libc::SIGTTOU] {
            libc::sigaddset(&mut set, sig);
        }
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }
    // Seeing a fork quickly is what keeps the macOS residual small: run at
    // the highest QoS an unprivileged thread may use.
    #[cfg(target_os = "macos")]
    // SAFETY: sets this thread's own QoS class; no pointers.
    unsafe {
        libc::pthread_set_qos_class_self_np(libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE, 0);
    }
    let mut bytes = [0u8; 64];
    let mut pending = None;
    // The latest cancel's later delivery rounds. They run from this loop, so
    // the pipe keeps being read between them: a signal queued behind a
    // cancel (an escalation, or retirement's drain marker) is handled at
    // once, never after every earlier signal's rounds.
    let mut rounds: Option<Rounds> = None;
    loop {
        if crate::fault::active("forwarder-error") {
            return io::Error::other("injected forwarder failure");
        }
        if let Some(foreground) = foreground_now() {
            FOREGROUND.store(foreground, Ordering::Release);
        }
        let timeout = rounds.as_ref().map_or_else(refresh_interval, |r| {
            r.due
                .saturating_duration_since(Instant::now())
                .min(refresh_interval())
        });
        let wake = match wait_for_events(read_fd, timeout) {
            Ok(wake) => wake,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return error,
        };
        if !wake.forks.is_empty() {
            let mut life = lock(&LIFE);
            if life.active_root().is_some()
                && let Some(tree) = life.tree.as_mut()
            {
                tree.discover_from(&wake.forks);
            }
        }
        if let Some(due) = rounds.as_ref().map(|r| r.due)
            && Instant::now() >= due
        {
            rounds = rounds.take().and_then(Rounds::run);
        }
        if !wake.pipe {
            if wake.forks.is_empty() && rounds.is_none() {
                periodic_sweep();
            }
            continue;
        }
        crate::fault::pause("forwarder.before-read");
        // SAFETY: read_fd is the read end of the self-pipe and bytes is a
        // writable buffer of the stated length.
        let result = unsafe { libc::read(read_fd, bytes.as_mut_ptr().cast(), bytes.len()) };
        if result == 0 {
            return io::Error::new(io::ErrorKind::UnexpectedEof, "signal self-pipe closed");
        }
        if result < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return error;
        }
        let read = &bytes[..usize::try_from(result).unwrap_or(0)];
        // The signal records this read carried, for the contract tests.
        #[cfg(debug_assertions)]
        if std::env::var_os(crate::fault::TRACE_ENV).is_some() {
            let sigs: Vec<String> = read.iter().step_by(2).map(u8::to_string).collect();
            crate::fault::trace(&format!("forwarder.read {}", sigs.join(",")));
        }
        for &byte in read {
            if let Some(sig) = pending.take() {
                if sig == WAKE {
                    periodic_sweep();
                } else if sig == 0 {
                    let (lock_, cvar) = &DRAINED;
                    *lock(lock_) += 1;
                    cvar.notify_all();
                } else {
                    // A newer cancel replaces the earlier one's rounds (the
                    // latest cancel is what late processes get).
                    rounds = forward_one(i32::from(sig), byte != 0).or(rounds);
                }
            } else {
                pending = Some(byte);
            }
        }
    }
}

/// The periodic backstop sweep, while a child is active.
fn periodic_sweep() {
    let mut life = lock(&LIFE);
    crate::fault::trace("forwarder.sweep");
    if life.active_root().is_some() {
        sweep(&mut life);
    }
}

/// Sweeps the current tree; how many joined (0 without a tree or on error).
fn sweep(life: &mut Lifecycle) -> usize {
    let Some(tree) = life.tree.as_mut() else {
        return 0;
    };
    match tree.sweep() {
        Ok(added) => added,
        Err(error) => {
            emit(
                "signal.enumeration_failed",
                serde_json::json!({ "child": tree.root().pid, "error": error.to_string() }),
            );
            0
        }
    }
}

/// Delivers `sig` to every member that hasn't had it (identity-bound), but
/// never to the verified daemon's processes, nor, for a terminal signal, to
/// members in the shim's own process group (the terminal already reached
/// them).
fn deliver(life: &mut Lifecycle, sig: i32, pid_directed: bool, daemon: Option<&Ident>) {
    // SAFETY: getpgrp has no arguments.
    let shim_pgid = unsafe { libc::getpgrp() };
    let Lifecycle {
        tree, signalled, ..
    } = life;
    let Some(tree) = tree.as_mut() else {
        return;
    };
    let root = tree.root();
    for member in tree.members() {
        if member.pid == root.pid
            || signalled.contains(&(member.pid, member.start, sig))
            || tree.exempt(&member, daemon)
        {
            continue;
        }
        if !pid_directed
            && procinfo::ident(member.pid)
                .ok()
                .flatten()
                .is_some_and(|now| now.pgid == shim_pgid)
        {
            continue;
        }
        match procinfo::signal(&member, sig) {
            Ok(procinfo::Sent::Delivered) => {
                signalled.insert((member.pid, member.start, sig));
            }
            Ok(procinfo::Sent::Gone) => tree.forget(member.pid),
            Err(error) => {
                let status = procinfo::status(member.pid, member.start);
                let (event, payload) =
                    delivery_error_event(sig, member.pid, member.start, &error.to_string(), status);
                emit(event, payload);
            }
        }
    }
}

fn delivery_error_event(
    sig: i32,
    target_pid: i32,
    target_start: u64,
    error: &str,
    status: procinfo::Status,
) -> (&'static str, serde_json::Value) {
    use crate::procinfo::Status;

    let (event, status_name) = match status {
        Status::Gone => ("signal.delivery_transient", "gone"),
        Status::Mismatch => ("signal.delivery_transient", "mismatch"),
        Status::Zombie => ("signal.delivery_transient", "zombie"),
        Status::Running => ("signal.delivery_failed", "running"),
        Status::Error(_) => ("signal.delivery_failed", "error"),
    };
    let mut payload = serde_json::json!({
        "signal": sig,
        "target_pid": target_pid,
        "target_start": target_start,
        "error": error,
        "status": status_name,
    });
    if let Status::Error(reason) = status {
        let mut detail = reason.to_string();
        let mut end = detail.len().min(256);
        while !detail.is_char_boundary(end) {
            end -= 1;
        }
        detail.truncate(end);
        payload["status_error"] = serde_json::Value::String(detail);
    }
    (event, payload)
}

fn verified_daemon() -> Option<Ident> {
    DAEMON
        .get()
        .and_then(Option::as_ref)
        .and_then(DaemonSpec::verified)
}

/// Whether ferric is the foreground process group of its controlling
/// terminal now (`None`: no terminal, or it can't say).
fn foreground_now() -> Option<bool> {
    let fd = TTY_FD.load(Ordering::Acquire);
    if fd < 0 {
        return None;
    }
    // SAFETY: fd is the terminal opened at install; no pointers.
    let group = unsafe { libc::tcgetpgrp(fd) };
    // SAFETY: getpgrp has no arguments.
    (group > 0).then(|| group == unsafe { libc::getpgrp() })
}

/// Whether `sig` reached the shim's whole process group already (from its
/// terminal) rather than the shim's pid alone.
///
/// - A **hangup** (terminal closed) reaches only the session leader, on
///   macOS and Linux alike: if ferric leads its session, it is pid-directed.
///   (When a session leader *exits*, the foreground group gets HUP: that
///   one is group-directed.)
/// - **Linux** marks terminal signals in `siginfo` (no sender pid).
/// - **macOS** can't tell: a terminal's ^C, `kill` and `killpg` all carry a
///   sender pid. INT, QUIT and HUP count as the terminal's while ferric is
///   its terminal's foreground group, judged from the last wake when the
///   terminal was just detached (its session leader died from the same
///   signal). TERM never comes from a terminal.
fn from_terminal(sig: i32, has_sender: bool) -> bool {
    // SAFETY: getsid(0) and getpid have no pointers.
    let leader = unsafe { libc::getsid(0) == libc::getpid() };
    if sig == libc::SIGHUP && leader {
        return false;
    }
    if !has_sender {
        return true;
    }
    cfg!(target_os = "macos")
        && sig != libc::SIGTERM
        && foreground_now().unwrap_or_else(|| FOREGROUND.load(Ordering::Acquire))
}

/// Delivers `sig` now and returns its later rounds, which the forwarder's
/// loop runs when due (`None`: no active child).
fn forward_one(sig: i32, has_sender: bool) -> Option<Rounds> {
    let pid_directed = !from_terminal(sig, has_sender);
    let daemon = verified_daemon();
    // SAFETY: getpgrp has no arguments.
    let shim_pgid = unsafe { libc::getpgrp() };
    {
        let mut life = lock(&LIFE);
        crate::fault::trace("forward.locked");
        let Some(root) = life.active_root() else {
            if matches!(life.phase, Phase::Idle | Phase::Reaped)
                && let Ok(bit) = u32::try_from(sig)
            {
                // No child yet (or between a build and its rerun after a
                // watchdog kill): remember any cancel, terminal ones
                // included, so the build is never started after the user
                // cancelled.
                PENDING.fetch_or(1u64.checked_shl(bit).unwrap_or(0), Ordering::AcqRel);
                // Between attempts: the last attempt's tree, swept again
                // (its survivors' new processes join it), gets the cancel
                // now, by identity, as a running tree would.
                if matches!(life.phase, Phase::Reaped) && life.retired.is_some() {
                    let current = life.tree.take();
                    life.tree = life.retired.take();
                    sweep(&mut life);
                    deliver(&mut life, sig, pid_directed, daemon.as_ref());
                    life.retired = life.tree.take();
                    life.tree = current;
                }
            }
            return None;
        };
        life.cancel = sig | if pid_directed { 256 } else { 0 };
        // 1. Catch up on the tree first: once the child handles the signal
        //    and exits, its children are reparented.
        sweep(&mut life);
        // 2. The child before its descendants, so the build sees the signal
        //    itself rather than only the exit of a child it was waiting for.
        //    It can't be a reused pid: only the main thread reaps it, after
        //    the phase leaves Exited.
        if pid_directed || procinfo::pgid(root) != Some(shim_pgid) {
            send_signal(root, sig);
        }
        // 3. The tree.
        deliver(&mut life, sig, pid_directed, daemon.as_ref());
    }
    // 4. More rounds for descendants started late, then the backstop: the
    //    forwarder's loop runs them, one locked step each.
    let started = Instant::now();
    Some(Rounds {
        sig,
        pid_directed,
        daemon,
        started,
        next: 0,
        backstop_until: None,
        due: started + Duration::from_millis(ROUNDS_MS[0]),
    })
}

/// A cancel's later delivery rounds: at [`ROUNDS_MS`] after it, then the
/// backstop every 20 ms until a sweep finds nothing new or [`BACKSTOP`]
/// passes.
struct Rounds {
    sig: i32,
    pid_directed: bool,
    daemon: Option<Ident>,
    started: Instant,
    /// The next index into [`ROUNDS_MS`].
    next: usize,
    /// Set once the timed rounds are done.
    backstop_until: Option<Instant>,
    /// When the next step is due.
    due: Instant,
}

impl Rounds {
    /// Runs the step that is due, under the lock for that step only; the
    /// rounds that remain, if any.
    fn run(mut self) -> Option<Rounds> {
        let added = {
            let mut life = lock(&LIFE);
            if life.active_root().is_none() {
                crate::fault::trace("forward.rounds-done");
                return None;
            }
            let added = sweep(&mut life);
            deliver(&mut life, self.sig, self.pid_directed, self.daemon.as_ref());
            added
        };
        let now = Instant::now();
        match self.backstop_until {
            None => {
                self.next += 1;
                if let Some(at) = ROUNDS_MS.get(self.next) {
                    self.due = self.started + Duration::from_millis(*at);
                } else {
                    self.backstop_until = Some(now + BACKSTOP);
                    self.due = now;
                }
                Some(self)
            }
            Some(until) if added > 0 && now < until => {
                self.due = now + Duration::from_millis(20);
                Some(self)
            }
            Some(_) => {
                crate::fault::trace("forward.rounds-done");
                None
            }
        }
    }
}

/// Members still running (same identity, not a zombie) or that can't be
/// inspected, except the child and the verified daemon's processes.
fn still_running(life: &Lifecycle, daemon: Option<&Ident>) -> Vec<Ident> {
    let Some(tree) = life.tree.as_ref() else {
        return Vec::new();
    };
    let root = tree.root();
    tree.members()
        .into_iter()
        .filter(|member| member.pid != root.pid && !tree.exempt(member, daemon))
        // A member that can't be inspected counts: it may still run.
        .filter(|member| {
            matches!(
                procinfo::status(member.pid, member.start),
                procinfo::Status::Running | procinfo::Status::Error(_)
            )
        })
        .collect()
}

/// Reports build processes still running after a cancel (stderr and an
/// event): survivors are reported, never silently missed.
fn report_survivors(survivors: &[Ident], sig: i32) {
    if survivors.is_empty() {
        return;
    }
    let listed: Vec<String> = survivors
        .iter()
        .map(|id| {
            let name = procinfo::exe(id.pid)
                .and_then(|path| path.file_name().map(|n| n.to_string_lossy().into_owned()))
                .unwrap_or_else(|| "?".to_owned());
            format!("{} ({name})", id.pid)
        })
        .collect();
    let _ = writeln!(
        io::stderr().lock(),
        "ferric: after the cancel, {} build process(es) still run: {}",
        survivors.len(),
        listed.join(", ")
    );
    emit(
        "signal.survivors",
        serde_json::json!({
            "signal": sig,
            "pids": survivors.iter().map(|id| id.pid).collect::<Vec<_>>(),
        }),
    );
}

fn send_signal(pid: i32, sig: i32) {
    // A signal number from our own HANDLED set via the self-pipe, to the
    // root, this process's unreaped child (`sig` checks both).
    let _ = crate::sig::kill_own_child(pid, sig);
}

fn make_pipe() -> io::Result<(RawFd, RawFd)> {
    let mut fds = [-1; 2];
    // SAFETY: fds points to two writable integers for pipe to fill.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
        return Err(io::Error::last_os_error());
    }
    for &fd in &fds {
        // SAFETY: fd is an open pipe descriptor returned by pipe.
        let descriptor_flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        if descriptor_flags < 0
            // SAFETY: fd is open and descriptor_flags came from F_GETFD above.
            || unsafe { libc::fcntl(fd, libc::F_SETFD, descriptor_flags | libc::FD_CLOEXEC) } < 0
        {
            let error = io::Error::last_os_error();
            close_fd(fds[0]);
            close_fd(fds[1]);
            return Err(error);
        }
    }
    // Keep reads blocking so the forwarding thread waits in the kernel until
    // there is a signal record. Only the handler's write end is nonblocking.
    // SAFETY: fds[1] is an open pipe descriptor returned by pipe.
    let status_flags = unsafe { libc::fcntl(fds[1], libc::F_GETFL) };
    if status_flags < 0
        // SAFETY: fds[1] is open and status_flags came from F_GETFL above.
        || unsafe { libc::fcntl(fds[1], libc::F_SETFL, status_flags | libc::O_NONBLOCK) } < 0
    {
        let error = io::Error::last_os_error();
        close_fd(fds[0]);
        close_fd(fds[1]);
        return Err(error);
    }
    Ok((fds[0], fds[1]))
}

fn close_fd(fd: RawFd) {
    // SAFETY: fd is a pipe descriptor owned by this module.
    unsafe {
        libc::close(fd);
    }
}

fn rollback_handlers(
    previous: &[libc::sigaction; HANDLED.len()],
    installed: usize,
    read_fd: RawFd,
    write_fd: RawFd,
) {
    for (index, sig) in HANDLED[..installed].iter().enumerate() {
        // SAFETY: previous[index] was filled by the successful sigaction call
        // at this index.
        unsafe {
            libc::sigaction(*sig, &previous[index], std::ptr::null_mut());
        }
    }
    WRITE_FD.store(-1, Ordering::Release);
    close_fd(read_fd);
    close_fd(write_fd);
    let kq = KQ.swap(-1, Ordering::AcqRel);
    if kq >= 0 {
        close_fd(kq);
    }
    INSTALLED.store(false, Ordering::Release);
}

/// Blocks [`HANDLED`] in the calling thread and returns the previous mask, so
/// a fork can't run the shim's handlers in the child before it resets them.
///
/// # Errors
///
/// `pthread_sigmask` failed.
pub fn block_handled() -> io::Result<libc::sigset_t> {
    // SAFETY: both sets are initialized by sigemptyset/pthread_sigmask before use.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for sig in HANDLED {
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

/// Restores a mask returned by [`block_handled`].
///
/// # Errors
///
/// `pthread_sigmask` failed.
pub fn restore_mask(old: &libc::sigset_t) -> io::Result<()> {
    if crate::fault::active("mask-restore") {
        return Err(io::Error::other("injected mask-restore failure"));
    }
    // SAFETY: `old` came from pthread_sigmask.
    let rc = unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, old, std::ptr::null_mut()) };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::from_raw_os_error(rc))
    }
}

#[cfg(test)]
mod tests {
    use super::delivery_error_event;
    use crate::procinfo::Status;
    use std::io;

    #[test]
    fn delivery_events_classify_each_target_status() {
        let transient = "signal.delivery_transient";
        let failed = "signal.delivery_failed";
        for (status, expected, name) in [
            (Status::Gone, transient, "gone"),
            (Status::Mismatch, transient, "mismatch"),
            (Status::Zombie, transient, "zombie"),
            (Status::Running, failed, "running"),
            (Status::Error(io::Error::other("inspect")), failed, "error"),
        ] {
            let (event, payload) = delivery_error_event(libc::SIGTERM, 42, 123, "send", status);
            assert_eq!(event, expected, "{name}");
            assert_eq!(payload["status"], name);
            assert_eq!(payload["signal"], libc::SIGTERM);
            assert_eq!(payload["target_pid"], 42);
            assert_eq!(payload["target_start"], 123);
            assert_eq!(payload["error"], "send");
            if name == "error" {
                assert_eq!(payload["status_error"], "inspect");
            } else {
                assert!(payload.get("status_error").is_none(), "{name}");
            }
        }
    }

    #[test]
    fn delivery_status_error_keeps_at_most_256_bytes() {
        for (size, kept) in [(0, 0), (255, 255), (256, 256), (257, 256), (4096, 256)] {
            let text = "a".repeat(kept) + &"b".repeat(size - kept);
            let status = Status::Error(io::Error::other(text));
            let (_, payload) = delivery_error_event(libc::SIGTERM, 42, 123, "send", status);
            assert_eq!(payload["status_error"], "a".repeat(kept), "{size}");
        }
    }

    #[test]
    fn delivery_status_error_never_splits_a_character() {
        for (size, character) in [(255, 'é'), (254, '€'), (253, '🦀')] {
            let prefix = "é".to_owned() + &"a".repeat(size - 2);
            let status = Status::Error(io::Error::other(format!("{prefix}{character}tail")));
            let (_, payload) = delivery_error_event(libc::SIGTERM, 42, 123, "send", status);
            assert_eq!(payload["status_error"], prefix, "{character}");
        }
    }

    #[test]
    fn delivery_errors_round_trip_through_json() {
        let detail = "inspect\0\n\r\t\u{1b}\"\\";
        let status = Status::Error(io::Error::other(detail));
        let (_, payload) = delivery_error_event(libc::SIGTERM, 42, 123, "send\nfailed", status);
        let encoded = serde_json::to_string(&payload).unwrap();
        let decoded: serde_json::Value = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded["error"], "send\nfailed");
        assert_eq!(decoded["status_error"], detail);
    }
}
