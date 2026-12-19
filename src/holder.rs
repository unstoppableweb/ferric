//! The lock holder: a small `ferric` process (argv0 [`HOLDER_ARGV0`]) that
//! keeps the shim's lock fds open until its last registered build child is
//! gone after the shim disconnects. Cargo and anything it starts never get
//! those fds, so a process a build leaves running cannot keep a slot, and a
//! shim killed while its build runs does not free the build's slots.
//!
//! Protocol on the holder's stdin (lines), answers on its stdout:
//! - `child <pid> <start>` → `ok`: the build child to wait for (replaces the
//!   previous one);
//! - `seedwatch <json>` → `ok`: the seed window (phase 03), a [`SeedWindow`]
//!   as one JSON line (so no path can inject a protocol line). The lock at
//!   its `index` (the `seed` slot) is closed when Kache's log, read from
//!   `offset`, says it seeded `target` (or `raw`), 6 s after
//!   `target/.rustc_info.json` appears, or after `cap_ms`, whichever comes
//!   first;
//! - `release` → `bye`, then exit at once (the shim gives the locks back);
//! - `linger <locks> <lease index>` → `ok`, then `survivors <pid> <start>…`
//!   lines (each → `ok`) and `end` → `bye`: build processes outlived the
//!   build root. The holder gives the slots back and keeps only the target's
//!   lease until no build process remains (see `linger_watch`). The first
//!   line is short and fixed, so it is never refused and the pipe takes it
//!   whole. Once the holder has read it, it lingers whatever comes next: a
//!   lost reply, a later line that fails, or EOF only ends the list;
//! - EOF (the shim is gone): wait until the last child is positively gone
//!   (an inspection error keeps the locks), then exit.

use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::process::CommandExt;
use std::process::{Child, ChildStdin, ChildStdout, Command, ExitCode, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// How long the shim waits for each holder reply, and for the holder to
/// exit once released: a stopped or stalled holder never hangs the shim.
fn reply_wait() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var_os("FERRIC_TEST_HOLDER_REPLY_MS")
        .and_then(|v| v.to_str().and_then(|v| v.parse::<u64>().ok()))
    {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(10)
}

/// The longest protocol message, its `\n` included. A seed window's paths
/// travel as JSON, so this bounds them too. The shim refuses a longer
/// request, and the holder reads no further than this.
pub const MAX_MESSAGE: usize = 64 * 1024;

/// Survivors per `survivors` line: 256 pairs of at most 33 bytes each stay
/// far below [`MAX_MESSAGE`], so no survivor list makes a request too long.
const SURVIVORS_PER_LINE: usize = 256;

/// How long the shim waits for a SIGKILLed holder to be reaped. SIGKILL
/// normally ends it at once. A holder that still hasn't exited (kernel I/O
/// it can't leave) keeps its locks, and the shim reports it (on stderr
/// and as a `holder.release_failed` event).
const REAP_WAIT: Duration = Duration::from_secs(2);

/// argv0 of the holder process.
pub const HOLDER_ARGV0: &str = "ferric-holder";

/// The shim's handle on its holder.
#[derive(Debug)]
pub struct Holder {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
    /// Bytes read from `output` past the last complete reply.
    pending: Vec<u8>,
}

/// Starts `ferric_exe` as a holder (argv0 [`HOLDER_ARGV0`], argument: this
/// process's pid) that keeps `locks` (passed as fds 3.., CLOEXEC cleared
/// only in that child). Its stdin and stdout are pipes to the shim; its
/// stderr is null. The shim passes its own exe; tests pass
/// `CARGO_BIN_EXE_ferric`.
///
/// # Errors
///
/// The holder cannot be started.
pub fn spawn(ferric_exe: &std::path::Path, locks: &[&File]) -> io::Result<Holder> {
    let source_fds: Vec<_> = locks.iter().map(|file| file.as_raw_fd()).collect();
    let mut command = Command::new(ferric_exe);
    command
        .arg(std::process::id().to_string())
        .arg0(HOLDER_ARGV0)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut temps = Vec::with_capacity(source_fds.len());

    // SAFETY: This pre-exec hook uses only descriptor operations. It first
    // duplicates every source above the destination range, so source and
    // destination descriptor numbers may safely overlap.
    unsafe {
        command.pre_exec(move || {
            let count = source_fds.len();
            let first_temp = 3 + count as libc::c_int;
            temps.clear();
            for &source in &source_fds {
                // SAFETY: fcntl is called with a valid source descriptor and
                // asks the kernel to allocate a new descriptor at/above the
                // temporary range.
                let temp = libc::fcntl(source, libc::F_DUPFD, first_temp);
                if temp < 0 {
                    let error = io::Error::last_os_error();
                    for &fd in &temps {
                        // SAFETY: each fd in `temps` was just allocated here.
                        libc::close(fd);
                    }
                    return Err(error);
                }
                temps.push(temp);
            }

            for (index, &temp) in temps.iter().enumerate() {
                let destination = 3 + index as libc::c_int;
                // SAFETY: both descriptors are open and destination is a
                // nonnegative descriptor reserved for this holder.
                if libc::dup2(temp, destination) < 0 {
                    let error = io::Error::last_os_error();
                    for &fd in &temps {
                        // SAFETY: each fd in `temps` was allocated above.
                        libc::close(fd);
                    }
                    return Err(error);
                }
                // dup2 clears FD_CLOEXEC on the new descriptor by POSIX, but
                // set it explicitly to make the holder contract clear.
                // SAFETY: destination is open after successful dup2.
                if libc::fcntl(destination, libc::F_SETFD, 0) < 0 {
                    let error = io::Error::last_os_error();
                    for &fd in &temps {
                        // SAFETY: each fd in `temps` was allocated above.
                        libc::close(fd);
                    }
                    return Err(error);
                }
            }
            for &fd in &temps {
                // SAFETY: each fd in `temps` was allocated above.
                libc::close(fd);
            }
            Ok(())
        });
    }

    let mut child = command.spawn()?;
    let input = child
        .stdin
        .take()
        .ok_or_else(|| io::Error::other("holder stdin was not piped"))?;
    // Requests are written without blocking, against their deadline: a
    // stopped holder that doesn't read never blocks the shim on a full pipe.
    // SAFETY: fcntl on the open stdin pipe this process owns.
    unsafe {
        let fd = input.as_raw_fd();
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if crate::fault::active("holder-nonblock-error")
            || flags < 0
            || libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) < 0
        {
            let error = io::Error::last_os_error();
            // Bounded like every other reap of the holder (it holds the
            // locks, and its stdin is still open here).
            if let Err(stuck) = kill_and_reap(&mut child) {
                return Err(io::Error::new(
                    stuck.kind(),
                    format!("{error}; then {stuck}"),
                ));
            }
            return Err(error);
        }
    }
    let output = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("holder stdout was not piped"))?;
    Ok(Holder {
        child,
        input,
        output,
        pending: Vec::new(),
    })
}

impl Holder {
    /// Returns the holder process id.
    #[must_use]
    pub fn process_id(&self) -> u32 {
        self.child.id()
    }

    /// The holder's next reply line (with its `\n`), read by `deadline`;
    /// an empty string at EOF.
    ///
    /// # Errors
    ///
    /// `TimedOut` when no line came by `deadline`, or the pipe failed.
    fn reply_by(&mut self, deadline: Instant) -> io::Result<String> {
        loop {
            if let Some(end) = self.pending.iter().position(|&b| b == b'\n') {
                let line: Vec<u8> = self.pending.drain(..=end).collect();
                return Ok(String::from_utf8_lossy(&line).into_owned());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the slot holder didn't answer in time",
                ));
            }
            let mut poll = libc::pollfd {
                fd: self.output.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            let ms = libc::c_int::try_from(left.as_millis().max(1)).unwrap_or(libc::c_int::MAX);
            // SAFETY: one valid pollfd for the duration of the call.
            let ready = unsafe { libc::poll(&mut poll, 1, ms) };
            if ready < 0 {
                let error = io::Error::last_os_error();
                if error.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(error);
            }
            if ready == 0 {
                continue;
            }
            let mut chunk = [0u8; 256];
            let n = self.output.read(&mut chunk)?;
            if n == 0 {
                return Ok(String::new());
            }
            self.pending.extend_from_slice(&chunk[..n]);
        }
    }

    /// Writes `line` and its `\n` by `deadline`, polling the nonblocking
    /// pipe.
    ///
    /// # Errors
    ///
    /// `InvalidInput` for a message over [`MAX_MESSAGE`] (nothing is sent),
    /// `TimedOut` when the holder didn't take it in time, or the pipe
    /// failed. A partly written message is followed only by the holder's
    /// kill.
    fn send_by(&mut self, line: &str, deadline: Instant) -> io::Result<()> {
        let mut message = Vec::with_capacity(line.len() + 1);
        message.extend_from_slice(line.as_bytes());
        message.push(b'\n');
        if message.len() > MAX_MESSAGE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "a holder request of {} bytes is over the {MAX_MESSAGE}-byte limit",
                    message.len()
                ),
            ));
        }
        let mut sent = 0;
        while sent < message.len() {
            match self.input.write(&message[sent..]) {
                Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
                Ok(n) => sent += n,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(io::Error::new(
                            io::ErrorKind::TimedOut,
                            "the slot holder didn't take a request in time",
                        ));
                    }
                    let mut poll = libc::pollfd {
                        fd: self.input.as_raw_fd(),
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    let ms =
                        libc::c_int::try_from(left.as_millis().max(1)).unwrap_or(libc::c_int::MAX);
                    // SAFETY: one valid pollfd for the duration of the call.
                    let ready = unsafe { libc::poll(&mut poll, 1, ms) };
                    if ready < 0 {
                        let error = io::Error::last_os_error();
                        if error.kind() != io::ErrorKind::Interrupted {
                            return Err(error);
                        }
                    }
                }
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Sends `line` and expects `ok`, all within one [`reply_wait`] that
    /// starts before the send.
    fn command(&mut self, line: &str) -> io::Result<()> {
        self.exchange(line, "ok")
    }

    /// Sends `line` and expects the reply `expected`, all within one
    /// [`reply_wait`] that starts before the send.
    fn exchange(&mut self, line: &str, expected: &str) -> io::Result<()> {
        let deadline = Instant::now() + reply_wait();
        self.send_by(line, deadline)?;
        let response = self.reply_by(deadline)?;
        if response.strip_suffix('\n') != Some(expected) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("holder replied {response:?}, expected `{expected}`"),
            ));
        }
        Ok(())
    }

    /// Registers the build child and waits for the holder's `ok`.
    ///
    /// # Errors
    ///
    /// The holder is gone, answered something else, or didn't answer within
    /// the bound (a stopped or stalled holder): the caller abandons the
    /// build, which hasn't started.
    pub fn register(&mut self, pid: i32, start: u64) -> io::Result<()> {
        crate::fault::pause("holder.before-register");
        self.command(&format!("child {pid} {start}"))
    }

    /// Starts the seed window for the lock at `index` (see the module docs).
    ///
    /// # Errors
    ///
    /// As [`Holder::register`].
    pub fn seedwatch(&mut self, window: &SeedWindow) -> io::Result<()> {
        let json = serde_json::to_string(window).map_err(io::Error::other)?;
        self.command(&format!("seedwatch {json}"))
    }

    /// Closes the protocol pipes so the holder sees EOF, and returns its
    /// process handle for the caller to wait for or terminate.
    pub fn disconnect(self) -> Child {
        let Self {
            child,
            input,
            output,
            ..
        } = self;
        drop(input);
        drop(output);
        child
    }

    /// The build root is gone, but build processes may still run
    /// (`survivors`, pid and start time, are the ones the shim knows): tells
    /// the holder to give the slots back (it holds `count` locks) and keep
    /// only the lease (`lease` is its index) until no build process remains
    /// (see `linger_watch`). The list goes in short lines after the first
    /// request, so its length never makes a request too long. On success the
    /// caller disconnects it without waiting: it outlives this shim on
    /// purpose.
    ///
    /// # Errors
    ///
    /// The holder didn't take or answer a request in time. Once it has read
    /// the first line it lingers all the same.
    pub fn linger(
        &mut self,
        count: usize,
        lease: usize,
        survivors: &[(i32, u64)],
    ) -> io::Result<()> {
        // Debug builds only: the list is padded with copies of its first
        // entry (`FERRIC_TEST_LINGER_PAD` entries in all), as a build with
        // thousands of survivors would send.
        #[cfg(debug_assertions)]
        let padded: Vec<(i32, u64)>;
        #[cfg(debug_assertions)]
        let survivors = match (
            std::env::var("FERRIC_TEST_LINGER_PAD")
                .ok()
                .and_then(|v| v.parse::<usize>().ok()),
            survivors.first(),
        ) {
            (Some(pad), Some(first)) if pad > survivors.len() => {
                padded = survivors
                    .iter()
                    .copied()
                    .chain(std::iter::repeat_n(*first, pad - survivors.len()))
                    .collect();
                padded.as_slice()
            }
            _ => survivors,
        };
        self.exchange(&format!("linger {count} {lease}"), "ok")?;
        for chunk in survivors.chunks(SURVIVORS_PER_LINE) {
            let mut line = String::from("survivors");
            for (pid, start) in chunk {
                use std::fmt::Write as _;
                let _ = write!(line, " {pid} {start}");
            }
            self.exchange(&line, "ok")?;
        }
        self.exchange("end", "bye")
    }

    /// Ends a holder that failed a request: SIGKILLed and reaped, bounded
    /// (see [`REAP_WAIT`]).
    ///
    /// # Errors
    ///
    /// It didn't exit in time.
    pub fn abandon(self) -> io::Result<()> {
        let mut child = self.disconnect();
        kill_and_reap(&mut child)
    }

    /// Tells the holder to give the locks back now, and waits for it to
    /// exit. Called once the build is gone. Every step is bounded: if the
    /// holder doesn't answer or exit in time (stopped, or stalled), it is
    /// SIGKILLed and reaped. It is this process's unreaped child, so its pid
    /// can't have been reused, and its death gives the locks back.
    ///
    /// # Errors
    ///
    /// The holder could not be told, answered something else, or had to be
    /// killed.
    pub fn release(mut self) -> io::Result<()> {
        let deadline = Instant::now() + reply_wait();
        let mut protocol_error = None;
        match self.send_by("release", deadline) {
            Ok(()) => match self.reply_by(deadline) {
                Ok(response) if response.is_empty() || response == "bye\n" => {}
                Ok(response) => {
                    protocol_error = Some(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("holder replied {response:?}, expected `bye`"),
                    ));
                }
                Err(error) => protocol_error = Some(error),
            },
            Err(error) => protocol_error = Some(error),
        }
        drop(self.input);
        let exit_by = deadline.max(Instant::now() + Duration::from_millis(500));
        let exited = loop {
            match self.child.try_wait() {
                Ok(Some(_)) => break true,
                Ok(None) if Instant::now() < exit_by => thread::sleep(Duration::from_millis(20)),
                _ => break false,
            }
        };
        if !exited {
            kill_and_reap(&mut self.child)?;
            return Err(protocol_error.unwrap_or_else(|| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "the slot holder didn't exit in time and was killed",
                )
            }));
        }
        protocol_error.map_or(Ok(()), Err)
    }
}

/// SIGKILLs the holder (this process's unreaped child, so its pid can't
/// be reused) and reaps it, bounded by [`REAP_WAIT`].
///
/// # Errors
///
/// `TimedOut` when it didn't exit in time: it keeps its locks (they are
/// never released early) until it does, and the caller reports it.
fn kill_and_reap(child: &mut Child) -> io::Result<()> {
    if !crate::fault::active("holder-unkillable") {
        let _ = crate::sig::kill_child(child);
    }
    let reap_by = Instant::now() + REAP_WAIT;
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return Ok(()),
            Ok(None) if Instant::now() < reap_by => thread::sleep(Duration::from_millis(20)),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    format!(
                        "the slot holder {} didn't exit after SIGKILL; it keeps its locks until it does",
                        child.id()
                    ),
                ));
            }
        }
    }
}

/// A seed window for the holder to run.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SeedWindow {
    /// The index of the `seed` slot's lock among the holder's locks.
    pub index: usize,
    /// Kache's log, and its size when the build started.
    pub log: std::path::PathBuf,
    /// That size.
    pub offset: u64,
    /// The canonical target.
    pub target: std::path::PathBuf,
    /// The target as cargo names it.
    pub raw: std::path::PathBuf,
    /// The window's cap.
    pub cap_ms: u64,
}

/// The seed window's lock descriptor while it is open. Closing it is
/// shared between the window's thread and a `linger` request, under this
/// lock, so it is closed exactly once (a second close could hit a
/// descriptor the holder opened since).
/// The number stays recorded after the close (`open` false), so a
/// `linger` request never closes that number again.
static WINDOW_FD: std::sync::Mutex<Option<(libc::c_int, bool)>> = std::sync::Mutex::new(None);

/// Closes the seed window's descriptor if it is still open.
fn close_window_fd() {
    if let Ok(mut held) = WINDOW_FD.lock()
        && let Some((fd, open)) = held.as_mut()
        && *open
    {
        *open = false;
        // SAFETY: a lock descriptor this holder inherited, marked closed
        // under the lock, so closed once.
        unsafe {
            libc::close(*fd);
        }
    }
}

/// Runs a seed window in the holder: closes `fd` when it closes.
fn run_seed_window(fd: libc::c_int, window: SeedWindow) {
    let started = std::time::Instant::now();
    let cap = Duration::from_millis(window.cap_ms);
    let mut tagged_at = None;
    loop {
        let seeded = crate::seed::seeded_in_log(
            &window.log,
            window.offset,
            &[window.target.as_path(), window.raw.as_path()],
        )
        .is_some();
        if tagged_at.is_none() && window.target.join(".rustc_info.json").exists() {
            tagged_at = Some(std::time::Instant::now());
        }
        let after_tag = tagged_at.is_some_and(|at| at.elapsed() >= Duration::from_secs(6));
        if seeded || after_tag || started.elapsed() >= cap {
            let _ = fd;
            close_window_fd();
            return;
        }
        thread::sleep(Duration::from_millis(100));
    }
}

/// The holder's main.
pub fn run_holder() -> ExitCode {
    // A terminal's ^C, ^\ or hangup reaches the holder too (it shares the
    // shim's process group): it must never end it and free the slots.
    for sig in crate::signals::HANDLED {
        // SAFETY: SIG_IGN is a valid signal disposition and sig is one of the
        // three signals handled by the shim.
        if unsafe { libc::signal(sig, libc::SIG_IGN) } == libc::SIG_ERR {
            return ExitCode::FAILURE;
        }
    }

    let Some(pid_text) = std::env::args_os().nth(1) else {
        return ExitCode::FAILURE;
    };
    let Ok(pid_text) = pid_text.into_string() else {
        return ExitCode::FAILURE;
    };
    let Ok(_shim_pid) = pid_text.parse::<i32>() else {
        return ExitCode::FAILURE;
    };

    let stdin = io::stdin();
    let mut input = BufReader::new(stdin.lock());
    let stdout = io::stdout();
    let mut output = BufWriter::new(stdout.lock());
    let mut last_child: Option<(i32, u64)> = None;
    let mut line = String::new();
    let mut reached_eof = false;

    loop {
        line.clear();
        // Bounded: the shim never sends more than `MAX_MESSAGE` per line.
        let read = (&mut input)
            .take(u64::try_from(MAX_MESSAGE).unwrap_or(u64::MAX))
            .read_line(&mut line);
        if matches!(read, Ok(n) if n > 0) && !line.ends_with('\n') && line.len() >= MAX_MESSAGE {
            return ExitCode::FAILURE;
        }
        match read {
            Ok(0) => {
                reached_eof = true;
            }
            Ok(_) if line.starts_with("seedwatch ") => {
                let Ok(window) = serde_json::from_str::<SeedWindow>(
                    line.trim_end_matches('\n').trim_start_matches("seedwatch "),
                ) else {
                    return ExitCode::FAILURE;
                };
                let Ok(fd) = libc::c_int::try_from(3 + window.index) else {
                    return ExitCode::FAILURE;
                };
                if let Ok(mut held) = WINDOW_FD.lock() {
                    *held = Some((fd, true));
                }
                thread::spawn(move || run_seed_window(fd, window));
                if writeln!(output, "ok")
                    .and_then(|()| output.flush())
                    .is_err()
                {
                    return ExitCode::FAILURE;
                }
            }
            Ok(_) if line.starts_with("linger ") => {
                // linger <locks> <lease index>: the build root is gone, but
                // build processes may survive. Give the slots back now; keep
                // the target's lease until they are gone too (a pruner must
                // not delete under them).
                let mut words = line.split_ascii_whitespace().skip(1);
                let count = words.next().and_then(|w| w.parse::<usize>().ok());
                let lease = words.next().and_then(|w| w.parse::<usize>().ok());
                let (Some(count), Some(lease), None) = (count, lease, words.next()) else {
                    return ExitCode::FAILURE;
                };
                if lease >= count {
                    return ExitCode::FAILURE;
                }
                crate::fault::trace("holder.linger-committed");
                // The seed window's descriptor (if still open) closes once,
                // under its lock; the other slots close here.
                let window = WINDOW_FD
                    .lock()
                    .ok()
                    .and_then(|held| held.map(|(fd, _)| fd));
                close_window_fd();
                for index in (0..count).filter(|&i| i != lease) {
                    let Ok(fd) = libc::c_int::try_from(3 + index) else {
                        continue;
                    };
                    if Some(fd) == window {
                        continue;
                    }
                    // SAFETY: an inherited lock descriptor that nothing else
                    // closes: not the lease, not the seed window's.
                    unsafe {
                        libc::close(fd);
                    }
                }
                let listed = linger_list(&mut input, &mut output);
                crate::fault::trace("holder.lingering");
                linger_watch(&listed);
                return ExitCode::SUCCESS;
            }
            Ok(_) if line == "release\n" => {
                if writeln!(output, "bye")
                    .and_then(|()| output.flush())
                    .is_err()
                {
                    return ExitCode::FAILURE;
                }
                return ExitCode::SUCCESS;
            }
            Ok(_) => {
                let mut words = line.split_ascii_whitespace();
                let parsed = match (words.next(), words.next(), words.next(), words.next()) {
                    (Some("child"), Some(pid), Some(start), None) => {
                        pid.parse::<i32>().ok().zip(start.parse::<u64>().ok())
                    }
                    _ => None,
                };
                let Some((pid, start)) = parsed else {
                    return ExitCode::FAILURE;
                };
                if start == 0 {
                    if writeln!(output, "err start")
                        .and_then(|()| output.flush())
                        .is_err()
                    {
                        return ExitCode::FAILURE;
                    }
                    continue;
                }
                last_child = Some((pid, start));
                if writeln!(output, "ok")
                    .and_then(|()| output.flush())
                    .is_err()
                {
                    return ExitCode::FAILURE;
                }
            }
            Err(_) => return ExitCode::FAILURE,
        }

        if reached_eof {
            let Some((pid, start)) = last_child else {
                return ExitCode::SUCCESS;
            };
            wait_until_gone(pid, start);
            return ExitCode::SUCCESS;
        }
    }
}

/// Reads the rest of a `linger` exchange: replies `ok` to the request
/// that started it, then takes `survivors <pid> <start>…` lines (each
/// `ok`) until `end` (`bye`). The holder lingers whatever happens here: a
/// reply that can't be written (a holder that was stopped answers after
/// the shim gave up and left), EOF, or a line it can't read ends the list
/// with the survivors it has so far. The group check still covers the rest.
fn linger_list(input: &mut impl BufRead, output: &mut impl Write) -> Vec<(i32, u64)> {
    fn reply(output: &mut dyn Write, word: &str) -> bool {
        let sent = writeln!(output, "{word}").and_then(|()| output.flush());
        crate::fault::trace("holder.linger-replied");
        sent.is_ok()
    }
    let mut listed = Vec::new();
    if !reply(output, "ok") {
        return listed;
    }
    let mut line = String::new();
    loop {
        line.clear();
        let read = (&mut *input)
            .take(u64::try_from(MAX_MESSAGE).unwrap_or(u64::MAX))
            .read_line(&mut line);
        if !matches!(read, Ok(n) if n > 0) || !line.ends_with('\n') {
            return listed;
        }
        if line == "end\n" {
            let _ = reply(output, "bye");
            return listed;
        }
        let Some(pairs) = line.strip_prefix("survivors ") else {
            return listed;
        };
        // A malformed line ends the list (never a shifted pair).
        let Ok(numbers) = pairs
            .split_ascii_whitespace()
            .map(str::parse::<u64>)
            .collect::<Result<Vec<_>, _>>()
        else {
            return listed;
        };
        let (pairs, odd) = numbers.as_chunks::<2>();
        let Ok(pairs) = pairs
            .iter()
            .map(|&[pid, start]| i32::try_from(pid).map(|pid| (pid, start)))
            .collect::<Result<Vec<_>, _>>()
        else {
            return listed;
        };
        if !odd.is_empty() {
            return listed;
        }
        listed.extend(pairs);
        if !reply(output, "ok") {
            return listed;
        }
    }
}

/// Who led the build's process group when the holder began to linger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Leader {
    /// A process with the group's number as its pid, started at this time.
    Started(u64),
    /// No process had that pid: the leader had already exited.
    Absent,
    /// Its record couldn't be read: no reuse can be proven.
    Unknown,
}

/// Whether the group number now belongs to a new group, from the process
/// that has that number as its pid now (`now`: its start time). The kernel
/// gives out no pid that is still a process group's number, so a new
/// process with the group's number, a different start from the recorded
/// leader's, or one when no leader was there, proves the original group
/// emptied. A gone leader proves nothing (its group can outlive it), and an
/// error proves nothing.
fn group_reused(leader: Leader, now: &io::Result<Option<u64>>) -> bool {
    match (leader, now) {
        (Leader::Started(start), Ok(Some(now))) => *now != start,
        (Leader::Absent, Ok(Some(_))) => true,
        _ => false,
    }
}

/// The start time of the process with pid `pid` (`Ok(None)`: none).
fn start_of(pid: i32) -> io::Result<Option<u64>> {
    crate::procinfo::ident(pid).map(|found| found.map(|ident| ident.start))
}

/// The lingering holder's watch: returns once no build process remains.
///
/// A build process is a listed survivor (by identity), or any process in
/// the build's process group, which its processes' children inherit, even
/// after they are reparented. The holder first leaves that group
/// (`setpgid(0, 0)`). Then `kill(-group, 0)` asks the kernel, atomically,
/// whether any process is still in it: no snapshot, so no fork-and-exit
/// chain can slip between a scan and its checks. Any member counts, even one
/// older than the build: that only keeps the lease longer. An inspection
/// error, or a kill error other than `ESRCH`, counts as still running.
///
/// The group is bound to its leader's identity, read before the holder
/// leaves it: once the group's number belongs to a new group (see
/// [`group_reused`]), the original group is gone and the new one never
/// counts. If the holder can't leave the group, it stays in it: the group
/// never empties and its number is never reused, so the lease stays (the
/// safe direction). A process that leaves the group (`setsid`, `setpgid`)
/// is not followed: the same-user trust boundary covers it.
fn linger_watch(listed: &[(i32, u64)]) {
    use crate::procinfo::Status;
    // SAFETY: getpgrp has no arguments and cannot fail.
    let group = unsafe { libc::getpgrp() };
    let mut leader = match start_of(group) {
        Ok(Some(start)) => Leader::Started(start),
        Ok(None) => Leader::Absent,
        Err(_) => Leader::Unknown,
    };
    // Debug builds only: the recorded leader start is off by one, as if
    // the group's number now belonged to a new group's leader.
    if crate::fault::active("holder-leader-skew")
        && let Leader::Started(start) = leader
    {
        leader = Leader::Started(start.wrapping_add(1));
    }
    // Debug builds only: the holder can't leave the group.
    let left = !crate::fault::active("holder-setpgid-fails")
        // SAFETY: setpgid(0, 0) moves this process into a new group of its
        // own.
        && unsafe { libc::setpgid(0, 0) } == 0;
    if !left {
        crate::fault::trace("holder.linger-in-group");
    }
    let alive = |pid: i32, start: u64| {
        // Debug builds only: every inspection fails.
        let status = if crate::fault::active("holder-inspect-error") {
            Status::Error(io::Error::other("injected inspection error"))
        } else {
            crate::procinfo::status(pid, start)
        };
        matches!(status, Status::Running | Status::Error(_))
    };
    let mut reused = false;
    let mut kill_error_seen = false;
    loop {
        let listed_alive = listed.iter().any(|(pid, start)| alive(*pid, *start));
        let group_alive = !reused && {
            // Debug builds only: the check fails with EPERM.
            let errno = if crate::fault::active("holder-kill-error") {
                Some(libc::EPERM)
            } else {
                // Signal 0 only checks for processes in the group.
                crate::sig::group_exists(group).err()
            };
            if errno.is_some_and(|e| e != libc::ESRCH) && !kill_error_seen {
                kill_error_seen = true;
                crate::fault::trace("holder.linger-kill-error");
            }
            errno != Some(libc::ESRCH)
        };
        // A member answered: is it still the build's group?
        if group_alive && left && group_reused(leader, &start_of(group)) {
            reused = true;
            crate::fault::trace("holder.linger-group-reused");
            continue;
        }
        if !listed_alive && !group_alive {
            crate::fault::trace("holder.linger-done");
            return;
        }
        #[cfg(debug_assertions)]
        if reused && listed_alive {
            crate::fault::trace("holder.linger-listed-after-reuse");
        }
        #[cfg(debug_assertions)]
        if listed_alive
            && !group_alive
            && std::env::var(crate::fault::FAULT_ENV).as_deref() == Ok("holder-inspect-error")
        {
            crate::fault::trace("holder.linger-inspect-error");
        }
        thread::sleep(Duration::from_millis(200));
    }
}

/// Keeps the locks until there is positive evidence that the registered
/// build child is gone: no process with its pid, a different start time
/// (its pid was reused), or a zombie. A failed inspection proves nothing:
/// the locks stay held and the holder retries, backing off to 1 s, so a
/// transient or permission error never frees a live build's slot.
fn wait_until_gone(pid: i32, start: u64) {
    let mut pause = Duration::from_millis(100);
    loop {
        match crate::procinfo::status(pid, start) {
            crate::procinfo::Status::Gone
            | crate::procinfo::Status::Mismatch
            | crate::procinfo::Status::Zombie => return,
            crate::procinfo::Status::Running => pause = Duration::from_millis(100),
            crate::procinfo::Status::Error(_) => {
                pause = (pause * 2).min(Duration::from_secs(1));
            }
        }
        thread::sleep(pause);
    }
}

#[cfg(test)]
mod tests {
    use super::{Leader, group_reused, linger_list};
    use std::io;

    #[test]
    fn only_a_new_process_with_the_group_number_proves_reuse() {
        let none: io::Result<Option<u64>> = Ok(None);
        let error: io::Result<Option<u64>> = Err(io::Error::other("unreadable"));
        // The recorded leader still has the number: the same group.
        assert!(!group_reused(Leader::Started(7), &Ok(Some(7))));
        // Another process has it: the original group emptied.
        assert!(group_reused(Leader::Started(7), &Ok(Some(8))));
        // No leader then, one now: the number was given out again.
        assert!(group_reused(Leader::Absent, &Ok(Some(8))));
        // A gone leader, an error, or an unknown leader prove nothing.
        assert!(!group_reused(Leader::Started(7), &none));
        assert!(!group_reused(Leader::Absent, &none));
        assert!(!group_reused(Leader::Started(7), &error));
        assert!(!group_reused(Leader::Unknown, &Ok(Some(8))));
    }

    #[test]
    fn a_linger_list_in_lines_ends_at_end_eof_or_a_bad_line() {
        let mut out = Vec::new();
        let listed = linger_list(
            &mut io::Cursor::new("survivors 1 10 2 20\nsurvivors 3 30\nend\n"),
            &mut out,
        );
        assert_eq!(listed, vec![(1, 10), (2, 20), (3, 30)]);
        assert_eq!(String::from_utf8(out).unwrap(), "ok\nok\nok\nbye\n");
        // EOF, or a partly sent line: the list so far.
        let mut out = Vec::new();
        let listed = linger_list(
            &mut io::Cursor::new("survivors 1 10\nsurvivors 2"),
            &mut out,
        );
        assert_eq!(listed, vec![(1, 10)]);
        // A line it doesn't know, or a malformed one, ends the list too.
        for bad in ["release\n", "survivors 1 x 2 20\n", "survivors 1 10 2\n"] {
            let mut out = Vec::new();
            let text = format!("survivors 5 50\n{bad}survivors 3 30\n");
            let listed = linger_list(&mut io::Cursor::new(text), &mut out);
            assert_eq!(listed, vec![(5, 50)], "{bad:?}");
        }
    }
}
