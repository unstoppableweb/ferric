//! Bounded collection of a child's output pipe.
//!
//! A child's stdout or stderr can stay open after the child exits, held by
//! something it started (a daemon, a wrapper's leftover child). Reading it
//! to EOF can then block forever, and a reader left running would hold the
//! pipe and buffer without limit. A [`Collector`] reads on a helper thread
//! (job-control stops blocked from its start, see
//! `signals::spawn_without_job_control`), polling, so it can be told to
//! stop. It stops, closing the pipe, at EOF, when told to, or once it holds
//! `cap` bytes. The caller asks for the output by a deadline, and gets it
//! only if collection finished in time and within the cap.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

/// How collection ended.
enum End {
    /// EOF: everything was read.
    Eof,
    /// More than the cap arrived.
    Overflow,
    /// Told to stop, or the read failed.
    Stopped,
}

/// A pipe being read on a helper thread.
pub struct Collector {
    bytes: Arc<Mutex<Vec<u8>>>,
    stop: Arc<AtomicBool>,
    done: mpsc::Receiver<End>,
}

impl Collector {
    /// Starts reading `pipe`, keeping at most `cap` bytes.
    pub fn start<R>(mut pipe: R, cap: usize) -> Collector
    where
        R: std::io::Read + std::os::fd::AsRawFd + Send + 'static,
    {
        let bytes = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (send, done) = mpsc::channel();
        let (shared, stopping) = (Arc::clone(&bytes), Arc::clone(&stop));
        crate::signals::spawn_without_job_control(move || {
            let end = read_until_stopped(&mut pipe, &shared, &stopping, cap);
            // Dropping `pipe` here closes the read end.
            drop(pipe);
            let _ = send.send(end);
        });
        Collector { bytes, stop, done }
    }

    /// The output, if collection ended at EOF by `deadline` within the cap;
    /// otherwise `None`, and the reader is told to stop (it closes the pipe
    /// within one poll interval).
    pub fn finish(self, deadline: Instant) -> Option<Vec<u8>> {
        let wait = deadline.saturating_duration_since(Instant::now());
        let end = self.done.recv_timeout(wait).ok();
        self.stop.store(true, Ordering::Release);
        match end {
            Some(End::Eof) => self.bytes.lock().ok().map(|bytes| bytes.clone()),
            _ => None,
        }
    }
}

fn read_until_stopped<R: std::io::Read + std::os::fd::AsRawFd>(
    pipe: &mut R,
    bytes: &Mutex<Vec<u8>>,
    stop: &AtomicBool,
    cap: usize,
) -> End {
    let mut chunk = [0u8; 8192];
    loop {
        if stop.load(Ordering::Acquire) {
            return End::Stopped;
        }
        let mut poll = libc::pollfd {
            fd: pipe.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: one valid pollfd for the duration of the call.
        let ready = unsafe { libc::poll(&mut poll, 1, 50) };
        if ready < 0 {
            if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            return End::Stopped;
        }
        if ready == 0 {
            continue;
        }
        match pipe.read(&mut chunk) {
            Ok(0) => return End::Eof,
            Ok(n) => {
                let Ok(mut held) = bytes.lock() else {
                    return End::Stopped;
                };
                if held.len() + n > cap {
                    return End::Overflow;
                }
                held.extend_from_slice(&chunk[..n]);
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => return End::Stopped,
        }
    }
}

/// How long a reader gets after its process exited (or was killed) to
/// reach EOF: what it wrote is already in the pipe.
pub const GRACE: Duration = Duration::from_millis(500);
