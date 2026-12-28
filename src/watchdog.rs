//! The dyld watchdog (phase 07, macOS): a build that hangs on a freshly
//! built binary stuck at `_dyld_start`.
//!
//! A thread in the shim watches the build child **itself** and its
//! descendants while the child runs (cargo execs on Unix, so the stuck
//! executable can be the child's own pid):
//! - **Detection**, every 5 s: a process whose user time hasn't changed for
//!   `stall_s` (50) and whose resident memory is under 1 MiB is a candidate.
//!   Its user time needn't be 0: an exec keeps what was used before it.
//! - **Evidence:** `/usr/bin/sample <pid> 1 -mayDie`. Only a main thread
//!   whose first frame is `_dyld_start` counts as stuck. No usable sample:
//!   event `watchdog.unconfirmed`, and the watch goes on. Never a kill
//!   without this evidence.
//! - **Classification** (the design rule: a kill always needs the
//!   `_dyld_start` sample and the pid and ancestry checks; the scan
//!   monitor's evidence only extends the wait, since a log monitor can't
//!   prove a clear queue): **doubt** when its state can't be trusted
//!   ([`crate::scanmon::check_trust`]) counts as a possible backlog; a
//!   **backlog** when a trusted state shows any scan queued or in flight.
//!   For both the watchdog waits up to `backlog_max_s` (180), events
//!   `watchdog.doubt` or `watchdog.backlog`, then kills on that evidence. A
//!   **hang** (a kill after `stall_s`) only when a trusted state shows no
//!   queue at all.
//! - **Before a kill:** capture into a new private `diag/<ms>-<pid>/` (the
//!   sample, `ps` of syspolicyd and amfid, the executable's path, dev, ino
//!   and mtime, and after the kill `log show --last 2m` of both; each
//!   capped, the 10 newest captures kept). Then read the process's
//!   identity, sample it again (still `_dyld_start`), require the same
//!   identity and exec image after it, classify again, check that the root
//!   is still the build's and the process still its own or a descendant
//!   (never the verified Kache daemon), and SIGKILL that exact image
//!   (`procinfo::signal_exact`). Event `watchdog.kill`, or
//!   `watchdog.kill_aborted` with its reason.
//!
//! It only reads system state (no system change), and only signals the
//! build child or its descendants. `[watchdog] enabled = false` turns it
//! off. Elsewhere than macOS it does nothing.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::config::WatchdogConfig;
use crate::home::Home;

/// Resident memory under this makes a stalled process a candidate.
const RESIDENT_MAX: u64 = 1 << 20;

/// What `sample` showed about a process's main thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sampled {
    /// Its first frame is `_dyld_start`: stuck before its first instruction.
    Dyld,
    /// Anything else: not stuck in dyld.
    Other,
    /// No usable sample (it failed, or its output has no main thread).
    Unusable,
}

/// Reads `sample`'s output: the main thread's first frame in the call
/// graph.
#[must_use]
pub fn parse_sample(text: &str) -> Sampled {
    let mut lines = text.lines().skip_while(|line| line.trim() != "Call graph:");
    if lines.next().is_none() {
        return Sampled::Unusable;
    }
    // A process held before its first instruction shows `Main Thread`; a
    // running one, `DispatchQueue_1: com.apple.main-thread`.
    let mut lines = lines.skip_while(|line| {
        !(line.contains("Main Thread") || line.contains("com.apple.main-thread"))
    });
    if lines.next().is_none() {
        return Sampled::Unusable;
    }
    let Some(frame) = lines.next() else {
        return Sampled::Unusable;
    };
    // `    801 _dyld_start  (in dyld) + 0  [0x…]`: a count, then the symbol.
    let symbol = frame.split_whitespace().nth(1);
    match symbol {
        Some("_dyld_start") => Sampled::Dyld,
        Some(_) => Sampled::Other,
        None => Sampled::Unusable,
    }
}

/// What a stall is, from the scan monitor's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Class {
    /// The state can't be trusted: a possible backlog (the wait, then a
    /// kill on the sample's evidence).
    Doubt,
    /// A trusted state shows a scan queued or in flight: the wait, then a
    /// kill.
    Backlog,
    /// A trusted state shows no queue: a kill after `stall_s`.
    Hang,
}

/// Classifies a stall from the scan monitor's state, as
/// [`crate::scanmon::trusted_state`] gave it: any doubt is
/// [`Class::Doubt`]; any scan queued or in flight in a trusted state is
/// [`Class::Backlog`] (whatever its age, and whatever finished before);
/// only a trusted state with no queue is [`Class::Hang`].
#[must_use]
pub fn classify(trusted: Result<&crate::scanmon::State, &crate::scanmon::Doubt>) -> Class {
    match trusted {
        Err(_) => Class::Doubt,
        Ok(state) if state.queue_depth > 0 => Class::Backlog,
        Ok(_) => Class::Hang,
    }
}

/// A process the watchdog killed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Killed {
    /// Its pid.
    pub pid: i32,
    /// Its executable, if it could be read.
    pub exe: Option<PathBuf>,
    /// That executable's dev, ino and mtime (ns) at the kill.
    pub ids: Option<(u64, u64, i128)>,
}

/// An executable's dev, ino and mtime (ns).
#[must_use]
pub fn file_ids(path: &Path) -> Option<(u64, u64, i128)> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::metadata(path).ok()?;
    Some((
        meta.dev(),
        meta.ino(),
        i128::from(meta.mtime()) * 1_000_000_000 + i128::from(meta.mtime_nsec()),
    ))
}

/// The running watchdog of one build child.
#[derive(Debug)]
pub struct Watchdog {
    stop: Arc<AtomicBool>,
    killed: Arc<Mutex<Vec<Killed>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Watchdog {
    /// Stops the watch (at its next tick) and returns what it killed.
    #[must_use]
    pub fn stop(mut self) -> Vec<Killed> {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        self.killed.lock().map(|k| k.clone()).unwrap_or_default()
    }
}

/// The resident-memory limit of a candidate (1 MiB; debug builds can raise
/// it, so a test can reach the sample of a healthy process).
fn resident_max() -> u64 {
    #[cfg(debug_assertions)]
    if let Some(bytes) = std::env::var_os("FERRIC_TEST_WATCHDOG_RESIDENT_MAX")
        .and_then(|v| v.to_str().and_then(|v| v.parse::<u64>().ok()))
    {
        return bytes;
    }
    RESIDENT_MAX
}

/// Debug builds only: with `FERRIC_TEST_WATCHDOG_ONLY=<exe>`, only
/// processes of that executable are candidates (under load, a test's fake
/// cargo shell can also wait at `_dyld_start` past a test's 1 s `stall_s`).
fn test_candidate(pid: i32) -> bool {
    #[cfg(debug_assertions)]
    if let Some(only) = std::env::var_os("FERRIC_TEST_WATCHDOG_ONLY") {
        return crate::procinfo::exe(pid).is_some_and(|exe| exe.as_os_str() == only);
    }
    let _ = pid;
    true
}

fn tick() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var_os("FERRIC_TEST_WATCHDOG_TICK_MS")
        .and_then(|v| v.to_str().and_then(|v| v.parse::<u64>().ok()))
    {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(5)
}

/// Starts the watchdog of the build child `root` (pid, start time).
/// `None` when it is off, or off this platform.
#[must_use]
pub fn start(home: &Home, cfg: &WatchdogConfig, root: (i32, u64)) -> Option<Watchdog> {
    if !cfg.enabled || !cfg!(target_os = "macos") {
        return None;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let killed = Arc::new(Mutex::new(Vec::new()));
    let thread = {
        let (home, cfg, stop, killed) = (home.clone(), cfg.clone(), stop.clone(), killed.clone());
        std::thread::Builder::new()
            .name("ferric-watchdog".to_owned())
            .spawn(move || watch(&home, &cfg, root, &stop, &killed))
            .ok()?
    };
    Some(Watchdog {
        stop,
        killed,
        thread: Some(thread),
    })
}

#[derive(Debug)]
struct Tracked {
    user: u64,
    since: Instant,
    backlog_since: Option<Instant>,
    /// `watchdog.doubt` was emitted for this stall.
    doubted: bool,
    /// `watchdog.backlog` was emitted for this stall.
    backlogged: bool,
}

/// Sleeps `total` in short steps, returning early once `stop` is set.
fn nap(total: Duration, stop: &AtomicBool) {
    let until = Instant::now() + total;
    while !stop.load(Ordering::SeqCst) && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(50).min(until - Instant::now()));
    }
}

fn watch(
    home: &Home,
    cfg: &WatchdogConfig,
    root: (i32, u64),
    stop: &AtomicBool,
    killed: &Mutex<Vec<Killed>>,
) {
    let stall = Duration::from_secs(cfg.stall_s);
    let backlog_max = Duration::from_secs(cfg.backlog_max_s);
    let mut tracked: HashMap<(i32, u64), Tracked> = HashMap::new();
    while !stop.load(Ordering::SeqCst) {
        // The root is still the build's (never a process that reused its
        // pid): the shim stops the watchdog before it reaps the root.
        if !root_is(root) {
            return;
        }
        let mut members = vec![root];
        members.extend(crate::procinfo::descendants_checked(root.0).unwrap_or_default());
        tracked.retain(|key, _| members.contains(key));
        for (pid, start) in members {
            if stop.load(Ordering::SeqCst) {
                return;
            }
            if !crate::procinfo::running(pid, start) || !test_candidate(pid) {
                continue;
            }
            let Some((user, resident)) = usage(pid) else {
                continue;
            };
            let now = Instant::now();
            let entry = tracked.entry((pid, start)).or_insert(Tracked {
                user,
                since: now,
                backlog_since: None,
                doubted: false,
                backlogged: false,
            });
            if entry.user != user {
                *entry = Tracked {
                    user,
                    since: now,
                    backlog_since: None,
                    doubted: false,
                    backlogged: false,
                };
                continue;
            }
            if now.duration_since(entry.since) < stall || resident >= resident_max() {
                continue;
            }
            let (sampled, output) = sample(home, pid);
            match sampled {
                Sampled::Unusable => {
                    crate::events::emit(
                        home,
                        "watchdog.unconfirmed",
                        serde_json::json!({ "process": pid }),
                    );
                    entry.since = now;
                    continue;
                }
                Sampled::Other => {
                    crate::fault::trace("watchdog.sampled-other");
                    entry.since = now;
                    continue;
                }
                Sampled::Dyld => {}
            }
            let exe = crate::procinfo::exe(pid);
            let trusted = crate::scanmon::trusted_state(home);
            let class = classify(trusted.as_ref());
            // A doubt counts as a possible backlog: both wait up to
            // `backlog_max_s` (from the first of them), then the kill goes
            // on that evidence. Only a trusted state with no queue kills
            // after `stall_s`.
            if class != Class::Hang {
                let since = *entry.backlog_since.get_or_insert(now);
                if class == Class::Doubt && !entry.doubted {
                    // The identity is checked by the kernel at the signal; the age of the scan state decides only now or later, never who.
                    entry.doubted = true;
                    crate::events::emit(
                        home,
                        "watchdog.doubt",
                        serde_json::json!({ "process": pid, "exe": exe, "doubt": trusted.as_ref().err().map(ToString::to_string) }),
                    );
                }
                if class == Class::Backlog && !entry.backlogged {
                    entry.backlogged = true;
                    crate::events::emit(
                        home,
                        "watchdog.backlog",
                        serde_json::json!({ "process": pid, "exe": exe }),
                    );
                }
                if now.duration_since(since) < backlog_max {
                    continue;
                }
            }
            if let Some(dead) = kill_stuck(home, root, (pid, start), exe, &output, class, stop)
                && let Ok(mut list) = killed.lock()
            {
                list.push(dead);
            }
            tracked.remove(&(pid, start));
        }
        nap(tick(), stop);
    }
}

/// Whether `root` (pid, start time) is still the build's root.
fn root_is(root: (i32, u64)) -> bool {
    crate::procinfo::ident(root.0)
        .ok()
        .flatten()
        .is_some_and(|ident| ident.start == root.1)
}

/// Emits `watchdog.kill_aborted` with `reason` (no kill).
fn aborted(home: &Home, pid: i32, exe: Option<&Path>, reason: &str, detail: serde_json::Value) {
    crate::events::emit(
        home,
        "watchdog.kill_aborted",
        serde_json::json!({ "process": pid, "exe": exe, "reason": reason, "detail": detail }),
    );
}

/// Captures the diagnostics, checks everything again and kills `who`: its
/// identity before a final sample, the sample (still `_dyld_start`), the
/// same identity and exec image after it, the class again, the root still
/// the build's, `who` still its own or a descendant (never the verified
/// Kache daemon), then SIGKILL to that exact image.
#[allow(clippy::too_many_arguments, reason = "the kill's inputs")]
fn kill_stuck(
    home: &Home,
    root: (i32, u64),
    who: (i32, u64),
    exe: Option<PathBuf>,
    report: &str,
    class: Class,
    stop: &AtomicBool,
) -> Option<Killed> {
    let (pid, start) = who;
    let exe_ref = exe.as_deref();
    let ids = exe_ref.and_then(file_ids);
    let capture = Capture::new(home, pid);
    if let Some(capture) = &capture {
        capture.write("sample.txt", report.as_bytes(), CAP_SAMPLE);
        capture.write("ps.txt", &ps_of_scanners(), CAP_PS);
        capture.write(
            "exe.json",
            serde_json::json!({ "process": pid, "exe": exe, "dev": ids.map(|i| i.0), "ino": ids.map(|i| i.1), "mtime_ns": ids.map(|i| i.2.to_string()) })
                .to_string()
                .as_bytes(),
            CAP_PS,
        );
    }
    crate::fault::pause("watchdog.before-kill");
    // The build ended meanwhile: the watch is over.
    if stop.load(Ordering::SeqCst) {
        aborted(home, pid, exe_ref, "stopped", serde_json::Value::Null);
        return None;
    }
    // The image the final sample sees.
    let Some(before) = crate::procinfo::ident(pid)
        .ok()
        .flatten()
        .filter(|ident| ident.start == start)
    else {
        aborted(home, pid, exe_ref, "identity", serde_json::Value::Null);
        return None;
    };
    let (again, _) = sample(home, pid);
    crate::fault::pause("watchdog.after-final-sample");
    if again != Sampled::Dyld {
        aborted(
            home,
            pid,
            exe_ref,
            "sampled",
            serde_json::json!(format!("{again:?}")),
        );
        return None;
    }
    // The same process and the same exec image as the sample saw.
    let same = crate::procinfo::ident(pid)
        .ok()
        .flatten()
        .is_some_and(|after| {
            after.uniq == before.uniq
                && after.start == before.start
                && after.version == before.version
        });
    if !same {
        aborted(home, pid, exe_ref, "exec", serde_json::Value::Null);
        return None;
    }
    // The state can change during the diagnostics and the sample (a state
    // is trusted for 5 s): a hang that is now a doubt or a backlog starts
    // the wait instead. A kill after `backlog_max_s` already waited out
    // its evidence.
    let trusted = crate::scanmon::trusted_state(home);
    let now = classify(trusted.as_ref());
    if class == Class::Hang && now != Class::Hang {
        aborted(
            home,
            pid,
            exe_ref,
            "class",
            serde_json::json!({ "class": now, "doubt": trusted.err().map(|d| d.to_string()) }),
        );
        return None;
    }
    // Still the build's: its root, and this process the root itself or one
    // of its descendants; never the verified Kache daemon or its processes.
    if !root_is(root) {
        aborted(home, pid, exe_ref, "root", serde_json::Value::Null);
        return None;
    }
    let inside = pid == root.0
        || crate::procinfo::descendants_checked(root.0)
            .is_ok_and(|members| members.contains(&(pid, start)));
    if !inside {
        aborted(home, pid, exe_ref, "ancestry", serde_json::Value::Null);
        return None;
    }
    if crate::signals::exempt(&before) {
        aborted(home, pid, exe_ref, "daemon", serde_json::Value::Null);
        return None;
    }
    crate::fault::pause("watchdog.before-signal");
    // Debug builds only: the test sees the kill without a real stall.
    crate::fault::trace("watchdog.kill");
    // That exact image: an exec since the check makes the kernel refuse.
    match crate::procinfo::signal_exact(&before, libc::SIGKILL) {
        Ok(crate::procinfo::Sent::Delivered) => {}
        _ => {
            aborted(home, pid, exe_ref, "refused", serde_json::Value::Null);
            return None;
        }
    }
    crate::events::emit(
        home,
        "watchdog.kill",
        serde_json::json!({ "process": pid, "exe": exe, "class": class, "diag": capture.as_ref().map(|c| c.path.clone()) }),
    );
    // `log show` after the kill, never waited for: a stop of the watch
    // doesn't wait for it.
    if let Some(capture) = capture {
        let _ = std::thread::Builder::new()
            .name("ferric-watchdog-log".to_owned())
            .spawn(move || capture.write("log.txt", &log_show(), CAP_LOG));
    }
    Some(Killed { pid, exe, ids })
}

/// The most bytes one capture keeps of the sample report.
pub const CAP_SAMPLE: usize = 1 << 20;
/// … of the `ps` lines (and `exe.json`).
pub const CAP_PS: usize = 256 << 10;
/// … of `log show`.
pub const CAP_LOG: usize = 4 << 20;
/// Captures kept in `diag/` (the newest).
pub const CAPTURES_KEPT: usize = 10;

/// `$FERRIC_HOME/diag`, mode 0700, opened through descriptors (never
/// through a symlink).
fn diag_dir(home: &Home) -> io::Result<crate::fsat::Dir> {
    crate::fsat::Dir::open(&home.root().canonicalize()?)?
        .make_child_mode(std::ffi::OsStr::new("diag"), 0o700)
}

/// One capture directory, `diag/<ms>-<pid>`: new, private, written only
/// through its descriptor.
struct Capture {
    dir: crate::fsat::Dir,
    path: PathBuf,
}

impl Capture {
    /// A new capture (older ones beyond [`CAPTURES_KEPT`] go first). `None`
    /// when `diag/` can't be used safely: nothing is captured.
    fn new(home: &Home, pid: i32) -> Option<Capture> {
        let diag = diag_dir(home).ok()?;
        let _ = prune_captures(&diag, CAPTURES_KEPT.saturating_sub(1));
        let name = format!("{}-{pid}", crate::events::now_ms());
        let dir = diag
            .make_new_child(std::ffi::OsStr::new(&name), 0o700)
            .ok()?;
        let path = home.root().canonicalize().ok()?.join("diag").join(&name);
        Some(Capture { dir, path })
    }

    fn write(&self, name: &str, bytes: &[u8], cap: usize) {
        let _ = write_capture(&self.dir, name, bytes, cap);
    }
}

/// Writes `bytes` (at most `cap` of them, with a note when cut) to the new
/// file `name` in `dir`: created exclusively, never through a symlink, a
/// regular file of this user (a FIFO or anything else there is refused,
/// without blocking), never truncating an existing file.
///
/// # Errors
///
/// The file exists already, or it can't be made or written.
#[doc(hidden)]
pub fn write_capture(
    dir: &crate::fsat::Dir,
    name: &str,
    bytes: &[u8],
    cap: usize,
) -> io::Result<()> {
    use std::io::Write as _;
    let mut file = dir.open_file(
        std::ffi::OsStr::new(name),
        libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
    )?;
    file.write_all(&bytes[..bytes.len().min(cap)])?;
    if bytes.len() > cap {
        writeln!(file, "\n[ferric: cut at {cap} bytes of {}]", bytes.len())?;
    }
    Ok(())
}

/// Keeps the `keep` newest captures in `diag` (by their `<ms>-` prefix),
/// removing the others through descriptors. Nothing else there is touched
/// (another build's entries included).
///
/// # Errors
///
/// `diag` can't be listed.
#[doc(hidden)]
pub fn prune_captures(diag: &crate::fsat::Dir, keep: usize) -> io::Result<()> {
    let mut captures: Vec<(u64, std::ffi::OsString)> = Vec::new();
    for name in diag.names()? {
        let text = name.to_string_lossy();
        if let Some(ms) = text
            .split_once('-')
            .and_then(|(ms, _)| ms.parse::<u64>().ok())
        {
            captures.push((ms, name.clone()));
        }
    }
    captures.sort();
    let excess = captures.len().saturating_sub(keep);
    for (_, name) in captures.into_iter().take(excess) {
        remove_capture(diag, &name);
    }
    Ok(())
}

/// Removes the capture directory `name` and its files (never through a
/// symlink; a directory that isn't this user's is left).
fn remove_capture(diag: &crate::fsat::Dir, name: &std::ffi::OsStr) {
    if let Ok(dir) = diag.child_owned(name) {
        for file in dir.names().unwrap_or_default() {
            let _ = dir.unlink(&file);
        }
    }
    let _ = diag.remove_dir(name);
}

/// The helper's stdout pipe: both ends close-on-exec, set while
/// `launch::fork_lock` is held (so no build fork inherits them; the helper
/// gets its copy by `dup2`).
///
/// # Errors
///
/// `pipe` or `fcntl` failed.
#[doc(hidden)]
pub fn helper_pipe() -> io::Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    // macOS has no `pipe2`: no build fork runs between the pipe and its
    // close-on-exec flags (`launch::fork_lock`).
    let _fork_guard = crate::launch::fork_lock();
    let mut fds = [0; 2];
    // SAFETY: a valid two-element buffer.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the pipe's own new descriptors.
    let ends = unsafe {
        (
            std::os::fd::OwnedFd::from_raw_fd(fds[0]),
            std::os::fd::OwnedFd::from_raw_fd(fds[1]),
        )
    };
    for fd in [ends.0.as_raw_fd(), ends.1.as_raw_fd()] {
        // SAFETY: a valid descriptor.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(ends)
}

/// Starts `program` with `args` held before its first instruction, with
/// stdin and stderr on `/dev/null`, stdout on a pipe, and no other
/// descriptor (macOS `posix_spawn`, `POSIX_SPAWN_START_SUSPENDED |
/// POSIX_SPAWN_CLOEXEC_DEFAULT`).
#[cfg(target_os = "macos")]
#[doc(hidden)]
pub fn spawn_held(program: &str, args: &[&str]) -> io::Result<(i32, std::fs::File)> {
    const START_SUSPENDED: libc::c_short = 0x0080;
    const CLOEXEC_DEFAULT: libc::c_short = 0x4000;
    let path = std::ffi::CString::new(program).map_err(io::Error::other)?;
    let mut argv = vec![path.clone()];
    for arg in args {
        argv.push(std::ffi::CString::new(*arg).map_err(io::Error::other)?);
    }
    let mut pointers: Vec<*mut libc::c_char> = argv.iter().map(|a| a.as_ptr().cast_mut()).collect();
    pointers.push(std::ptr::null_mut());
    let (read_end, write_end) = helper_pipe()?;
    unsafe extern "C" {
        static environ: *const *mut libc::c_char;
    }
    let null = c"/dev/null";
    let mut pid: libc::pid_t = 0;
    // SAFETY: zeroed values initialized by the _init calls; valid pointers,
    // NUL-terminated argv, and the process's environ.
    let rc = unsafe {
        use std::os::fd::AsRawFd as _;
        let mut actions: libc::posix_spawn_file_actions_t = std::mem::zeroed();
        let mut attr: libc::posix_spawnattr_t = std::mem::zeroed();
        libc::posix_spawn_file_actions_init(&mut actions);
        libc::posix_spawnattr_init(&mut attr);
        libc::posix_spawn_file_actions_addopen(&mut actions, 0, null.as_ptr(), libc::O_RDONLY, 0);
        libc::posix_spawn_file_actions_adddup2(&mut actions, write_end.as_raw_fd(), 1);
        libc::posix_spawn_file_actions_addopen(&mut actions, 2, null.as_ptr(), libc::O_WRONLY, 0);
        let mut empty: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut empty);
        libc::posix_spawnattr_setsigmask(&mut attr, &empty);
        let mut default: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut default);
        libc::sigaddset(&mut default, libc::SIGPIPE);
        // A held helper dies with the shim that holds it: it leads a new
        // process group of its own, so when the shim exits that group is
        // orphaned with a stopped member, and the kernel sends it SIGHUP
        // then SIGCONT (POSIX). SIGHUP's default action ends it.
        libc::sigaddset(&mut default, libc::SIGHUP);
        libc::posix_spawnattr_setsigdefault(&mut attr, &default);
        libc::posix_spawnattr_setpgroup(&mut attr, 0);
        let flags = START_SUSPENDED
            | CLOEXEC_DEFAULT
            | libc::POSIX_SPAWN_SETPGROUP as libc::c_short
            | libc::POSIX_SPAWN_SETSIGMASK as libc::c_short
            | libc::POSIX_SPAWN_SETSIGDEF as libc::c_short;
        libc::posix_spawnattr_setflags(&mut attr, flags);
        let rc = libc::posix_spawn(
            &mut pid,
            path.as_ptr(),
            &actions,
            &attr,
            pointers.as_ptr(),
            environ.cast(),
        );
        libc::posix_spawn_file_actions_destroy(&mut actions);
        libc::posix_spawnattr_destroy(&mut attr);
        rc
    };
    drop(write_end);
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc));
    }
    Ok((pid, std::fs::File::from(read_end)))
}

#[cfg(not(target_os = "macos"))]
#[doc(hidden)]
pub fn spawn_held(_program: &str, _args: &[&str]) -> io::Result<(i32, std::fs::File)> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "the watchdog's helpers run on macOS",
    ))
}

/// Runs `program` with `args` and returns its stdout (at most `cap`
/// bytes) once it closes, or an error after `limit` (or past `cap`), when
/// the program is killed by its identity.
///
/// The program is started held ([`spawn_held`]) and reserved with the
/// shim's reaper (`launch::spawn_reserved`): its pid stays its own until
/// its identity is read and it is let go by that identity (`SIGCONT`, then
/// any kill, through `procinfo::signal_exact`). A held process can't exit,
/// and a reserved one isn't reaped, so the only raw `kill` (when its
/// identity can't be read) reaches this program and nothing else. It is
/// never waited for here (the shim's main thread is the only reaper). At
/// the shim's exit no new helper starts.
///
/// # Errors
///
/// The program couldn't start (or the shim is exiting), its identity
/// couldn't be read, it took over `limit`, or it printed over `cap` bytes.
#[doc(hidden)]
pub fn run_bounded(
    program: &str,
    args: &[&str],
    limit: Duration,
    cap: usize,
) -> io::Result<Vec<u8>> {
    let (pid, stdout) = crate::launch::spawn_reserved(|| spawn_held(program, args))
        .ok_or_else(|| io::Error::other("the shim is exiting: no helper starts"))??;
    let Some(ident) = crate::procinfo::ident(pid).ok().flatten() else {
        // Held and reserved: its pid is still its own (see above); the
        // guard (`sig`) checks it too.
        let _ = crate::sig::kill_own_child(pid, libc::SIGKILL);
        crate::launch::release(pid);
        return Err(io::Error::other(format!(
            "can't read the identity of {program}"
        )));
    };
    let collector = crate::pipes::Collector::start(stdout, cap);
    let resumed = crate::procinfo::signal_exact(&ident, libc::SIGCONT);
    if !matches!(resumed, Ok(crate::procinfo::Sent::Delivered)) {
        // Still reserved, so its pid is still its own: killed by that
        // reservation, and only then let go.
        let _ = crate::sig::kill_own_child(pid, libc::SIGKILL);
        crate::launch::release(pid);
        return Err(io::Error::other(format!("can't let {program} go")));
    }
    crate::launch::release(pid);
    if let Some(bytes) = collector.finish(Instant::now() + limit) {
        return Ok(bytes);
    }
    let _ = crate::procinfo::signal_exact(&ident, libc::SIGKILL);
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        format!("{program} took over {limit:?} or printed over {cap} bytes"),
    ))
}

/// `sample <pid> 1 -mayDie -file /dev/stdout` (30 s, [`CAP_SAMPLE`] at
/// most): its verdict and report. The report goes to the helper's own
/// bounded pipe: no file on disk, so nothing to plant, resolve or clean up.
/// `sample` isn't waited for (see `run_bounded`), so its exit status is
/// unknown: a report counts only when it names this pid.
fn sample(_home: &Home, pid: i32) -> (Sampled, String) {
    let pid_text = pid.to_string();
    match run_bounded(
        "/usr/bin/sample",
        &[&pid_text, "1", "-mayDie", "-file", "/dev/stdout"],
        Duration::from_secs(30),
        CAP_SAMPLE,
    ) {
        Ok(bytes) => {
            let text = String::from_utf8_lossy(&bytes).into_owned();
            (read_report(&text, pid), text)
        }
        Err(_) => (Sampled::Unusable, String::new()),
    }
}

/// What a `sample` report of `pid` shows: unusable when it is empty or
/// names another process.
#[must_use]
pub fn read_report(text: &str, pid: i32) -> Sampled {
    if text.is_empty() || !text.contains(&format!("(pid {pid})")) {
        return Sampled::Unusable;
    }
    parse_sample(text)
}

/// `ps` lines of syspolicyd and amfid (10 s, [`CAP_PS`] at most).
fn ps_of_scanners() -> Vec<u8> {
    run_bounded(
        "/bin/ps",
        &["-axo", "pid,stat,time,rss,command"],
        Duration::from_secs(10),
        16 << 20,
    )
    .map(|bytes| {
        String::from_utf8_lossy(&bytes)
            .lines()
            .enumerate()
            .filter(|(i, line)| *i == 0 || line.contains("syspolicyd") || line.contains("amfid"))
            .map(|(_, line)| format!("{line}\n"))
            .collect::<String>()
            .into_bytes()
    })
    .unwrap_or_default()
}

/// `log show --last 2m` of syspolicyd and amfid (60 s, [`CAP_LOG`] at
/// most; longer output is not kept).
fn log_show() -> Vec<u8> {
    run_bounded(
        "/usr/bin/log",
        &[
            "show",
            "--last",
            "2m",
            "--predicate",
            "process == \"syspolicyd\" OR process == \"amfid\"",
        ],
        Duration::from_secs(60),
        CAP_LOG,
    )
    .unwrap_or_else(|error| format!("[ferric: no log: {error}]").into_bytes())
}

/// A process's user time (ns) and resident memory (bytes).
#[cfg(target_os = "macos")]
fn usage(pid: i32) -> Option<(u64, u64)> {
    // SAFETY: zeroed is a valid output buffer of this flavor.
    let mut info: libc::rusage_info_v0 = unsafe { std::mem::zeroed() };
    // SAFETY: `info` is a `rusage_info_v0`, which RUSAGE_INFO_V0 fills.
    let rc = unsafe { libc::proc_pid_rusage(pid, libc::RUSAGE_INFO_V0, (&raw mut info).cast()) };
    (rc == 0).then_some((info.ri_user_time, info.ri_resident_size))
}

#[cfg(not(target_os = "macos"))]
fn usage(_pid: i32) -> Option<(u64, u64)> {
    None
}

#[cfg(test)]
mod tests {
    use super::{Class, Sampled, classify, parse_sample, read_report};
    use crate::scanmon::{Counters, Doubt, Evidence, Pending, State, Stream};

    const DYLD: &str = "Analysis of sampling sleep (pid 74518) every 1 millisecond\n----\n\nCall graph:\n    801 Thread_128420181: Main Thread   DispatchQueue_<multiple>\n      801 _dyld_start  (in dyld) + 0  [0x1025d89c0]\n\nTotal number in stack\n";
    const MAIN: &str = "Call graph:\n    801 Thread_128659247   DispatchQueue_1: com.apple.main-thread  (serial)\n      801 start  (in dyld) + 6992  [0x18a3e7e00]\n        801 ???  (in sleep)  load address 0x102190000 + 0x740  [0x102190740]\n          801 nanosleep  (in libsystem_c.dylib) + 220  [0x18a641cc0]\n";

    #[test]
    fn only_a_main_thread_at_dyld_start_counts() {
        assert_eq!(parse_sample(DYLD), Sampled::Dyld);
        assert_eq!(parse_sample(MAIN), Sampled::Other);
        assert_eq!(parse_sample(""), Sampled::Unusable);
        assert_eq!(
            parse_sample("Call graph:\n    1 Thread_2: worker\n"),
            Sampled::Unusable
        );
    }

    fn state(depth: usize, oldest: u64) -> State {
        State {
            schema: 3,
            generation: "g".to_owned(),
            updated_ms: 1_000_000,
            queue_depth: depth,
            oldest_queued_age_ms: oldest,
            pending: (0..depth)
                .map(|_| Pending {
                    path: None,
                    queued_ms: 1_000_000 - oldest,
                    uncertain: false,
                })
                .collect(),
            counters: Counters::default(),
            stream: Stream {
                up: true,
                ..Stream::default()
            },
            evidence: Evidence {
                usable: true,
                ..Evidence::default()
            },
        }
    }

    #[test]
    fn a_report_of_another_process_is_unusable() {
        assert_eq!(read_report(DYLD, 74518), Sampled::Dyld);
        assert_eq!(read_report(DYLD, 74519), Sampled::Unusable);
        assert_eq!(read_report("", 74518), Sampled::Unusable);
    }

    #[test]
    fn the_class_of_a_stall() {
        // Any doubt is a doubt (the loop waits on it as on a backlog).
        for doubt in [
            Doubt::NotRunning,
            Doubt::NoState,
            Doubt::OtherGeneration,
            Doubt::Stale(10_001),
            Doubt::Future,
            Doubt::StreamDown,
            Doubt::Evidence(vec!["loss".to_owned()]),
        ] {
            assert_eq!(classify(Err(&doubt)), Class::Doubt, "{doubt:?}");
        }
        // A trusted state: any scan queued or in flight is a backlog,
        // however few and however young; only no queue is a hang.
        assert_eq!(classify(Ok(&state(10, 0))), Class::Backlog);
        assert_eq!(classify(Ok(&state(1, 0))), Class::Backlog);
        assert_eq!(classify(Ok(&state(4, 9_999))), Class::Backlog);
        assert_eq!(classify(Ok(&state(0, 0))), Class::Hang);
    }
}
