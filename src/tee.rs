//! Phase 08: tees a build child's stdout or stderr. Every byte goes on,
//! unchanged and as it arrives, to the shim's own stream, and each line goes
//! to a callback (the libtest parser, the Kache daemon-death check).
//!
//! Bounded: the callback gets at most [`LINE_MAX`] bytes of a line (the
//! bytes themselves still go through unchanged), and nothing is kept.
//! Never blocks the shim's exit for long: a pipe that a build survivor
//! holds open is let go once it has been idle for a while, or at a cap
//! ([`Tee::finish`]). Output that is still coming is never cut short by the
//! idle limit.

use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

/// The most bytes of one line the callback gets.
pub const LINE_MAX: usize = 64 << 10;

/// A pipe for the child's stream: the read end (the tee's), and the write
/// end (the child's, closed by the caller after the fork). Both are
/// close-on-exec; the child's `dup2` onto 1 or 2 clears that on its copy.
///
/// # Errors
///
/// `pipe` or `fcntl` failed.
pub fn pipe() -> io::Result<(File, OwnedFd)> {
    let mut fds = [0; 2];
    // SAFETY: a valid two-element buffer.
    if unsafe { libc::pipe(fds.as_mut_ptr()) } < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the pipe's own new descriptors.
    let (read, write) = unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) };
    for fd in [read.as_raw_fd(), write.as_raw_fd()] {
        // SAFETY: a valid descriptor; F_SETFD takes an int.
        if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok((File::from(read), write))
}

/// A stream being teed on a helper thread.
pub struct Tee {
    stop: Arc<AtomicBool>,
    done: mpsc::Receiver<()>,
    /// When the thread last read anything (ms since it started).
    active: Arc<AtomicU64>,
    /// The thread is writing to the shim's own stream (a slow reader there
    /// isn't an idle pipe).
    writing: Arc<AtomicBool>,
}

impl Tee {
    /// Starts teeing `pipe` to the descriptor `out` (the shim's own stdout
    /// or stderr), giving each line, without its newline, to `on_line`.
    ///
    /// # Errors
    ///
    /// The helper thread couldn't start.
    pub fn start(
        pipe: File,
        out: RawFd,
        mut on_line: Box<dyn FnMut(&str) + Send>,
    ) -> io::Result<Tee> {
        let stop = Arc::new(AtomicBool::new(false));
        let (done_tx, done) = mpsc::channel();
        let thread_stop = stop.clone();
        let epoch = Instant::now();
        let active = Arc::new(AtomicU64::new(0));
        let thread_active = active.clone();
        let writing = Arc::new(AtomicBool::new(false));
        let thread_writing = writing.clone();
        std::thread::Builder::new()
            .name("ferric-tee".to_owned())
            .spawn(move || {
                run(
                    &pipe,
                    out,
                    &mut *on_line,
                    &thread_stop,
                    &|| {
                        let ms = u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX);
                        thread_active.store(ms, Ordering::SeqCst);
                    },
                    &thread_writing,
                );
                let _ = done_tx.send(());
            })?;
        Ok(Tee {
            stop,
            done,
            active,
            writing,
        })
    }

    /// Waits until the pipe closed (every writer gone). It gives up only
    /// once nothing has been read for `idle` (a survivor holding the pipe
    /// open, quiet), or at `cap` from now (one that keeps writing): output
    /// still arriving, or still being written to a slow reader of the
    /// shim's own stream, is never cut short by `idle`. True when all of it
    /// was read; otherwise the thread is told to stop and let go (never
    /// joined), and the rest of the stream is lost.
    pub fn finish(self, idle: Duration, cap: Duration) -> bool {
        let cap_at = Instant::now() + cap;
        let mut last_seen = self.active.load(Ordering::SeqCst);
        let mut quiet_since = Instant::now();
        loop {
            if self.done.recv_timeout(Duration::from_millis(50)).is_ok() {
                return true;
            }
            let now = Instant::now();
            let seen = self.active.load(Ordering::SeqCst);
            if seen != last_seen || self.writing.load(Ordering::SeqCst) {
                last_seen = seen;
                quiet_since = now;
            }
            if now >= cap_at || now.duration_since(quiet_since) >= idle {
                break;
            }
        }
        self.stop.store(true, Ordering::SeqCst);
        false
    }
}

fn run(
    pipe: &File,
    out: RawFd,
    on_line: &mut dyn FnMut(&str),
    stop: &AtomicBool,
    read_some: &dyn Fn(),
    writing: &AtomicBool,
) {
    let fd = pipe.as_raw_fd();
    let mut buf = vec![0u8; 64 << 10];
    let mut line: Vec<u8> = Vec::new();
    let mut forwarding = true;
    while !stop.load(Ordering::SeqCst) {
        let mut poll = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd.
        let ready = unsafe { libc::poll(&mut poll, 1, 100) };
        if ready < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        if ready == 0 {
            continue;
        }
        // SAFETY: a valid descriptor and buffer.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast(), buf.len()) };
        if n < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        let n = usize::try_from(n).unwrap_or(0);
        if n == 0 {
            break;
        }
        read_some();
        let chunk = &buf[..n];
        // On, unchanged. If the shim's own stream fails (a closed pipe),
        // keep reading so the build never blocks on its output.
        if forwarding {
            writing.store(true, Ordering::SeqCst);
            if write_all(out, chunk).is_err() {
                forwarding = false;
            }
            writing.store(false, Ordering::SeqCst);
        }
        for &byte in chunk {
            if byte == b'\n' {
                on_line(&String::from_utf8_lossy(&line));
                line.clear();
            } else if line.len() < LINE_MAX {
                line.push(byte);
            }
        }
    }
    if !line.is_empty() {
        on_line(&String::from_utf8_lossy(&line));
    }
}

fn write_all(fd: RawFd, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        // SAFETY: a valid descriptor and buffer.
        let n = unsafe { libc::write(fd, bytes.as_ptr().cast(), bytes.len()) };
        if n < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        bytes = &bytes[usize::try_from(n).unwrap_or(0)..];
    }
    Ok(())
}

/// How long a tee's pipe may stay quiet after the build child exits
/// before the tee lets go (a survivor can hold the pipe open).
pub const DRAIN: Duration = Duration::from_secs(2);

/// The longest a tee waits after the build child exits, however much is
/// still coming (a survivor that keeps writing).
pub const DRAIN_CAP: Duration = Duration::from_secs(30);
