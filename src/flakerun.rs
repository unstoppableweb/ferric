//! Phase 08 in the shim: the build child's output capture for one launch,
//! and the decision to rerun known flaky tests.
//!
//! - **Capture** ([`Capture`]): stderr is teed for every heavy command when
//!   Kache is on (to see a daemon death), and stdout and stderr for `cargo
//!   test` when a flaky list applies. Every byte goes on unchanged; each
//!   line also goes to the libtest parser, each stream in its own order
//!   ([`crate::flaky::Parser`]).
//! - **Decision** ([`decide`]): a rerun only when the output was read to
//!   its end and is complete, cargo exited 101, and every failure is a
//!   listed test of a known package and target. Anything else keeps the
//!   failure.

use std::ffi::OsString;
use std::io;
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use crate::flaky::{self, Parsed, Parser};
use crate::launch::Exit;
use crate::tee::{self, Tee};

/// What a shim run captures, and what it may rerun.
#[derive(Debug, Default)]
pub struct Plan {
    /// Tee the child's stdout.
    pub tee_out: bool,
    /// Tee the child's stderr.
    pub tee_err: bool,
    /// The flaky list, for `cargo test` when one applies.
    pub list: Option<flaky::List>,
    /// Kache is on: a daemon death mid-build reruns the command once.
    pub daemon_retry: bool,
}

impl Plan {
    /// The plan for `args`: `heavy` (a heavy command), `kache_on`, and
    /// `list` (the merged flaky lists that apply, if any entry does).
    #[must_use]
    pub fn new(args: &[OsString], heavy: bool, kache_on: bool, list: Option<flaky::List>) -> Plan {
        let list = list.filter(|list| {
            !list.is_empty()
                && crate::shim::subcommand(args).is_some_and(|s| s == "test" || s == "t")
        });
        Plan {
            tee_out: list.is_some(),
            tee_err: list.is_some() || (kache_on && heavy),
            daemon_retry: kache_on && heavy,
            list,
        }
    }

    /// Whether anything is captured.
    #[must_use]
    pub fn captures(&self) -> bool {
        self.tee_out || self.tee_err
    }
}

/// One launch's capture: the tees, and the child's pipe ends until the fork.
pub struct Capture {
    out: Option<Tee>,
    err: Option<Tee>,
    child_ends: [Option<OwnedFd>; 2],
    parser: Arc<Mutex<Parser>>,
    daemon_died: Arc<AtomicBool>,
}

/// What one launch's capture read.
#[derive(Debug)]
pub struct Captured {
    /// The parse, each stream in its own order.
    pub parsed: Parsed,
    /// Every teed stream was read to its end (no survivor held a pipe past
    /// the drain).
    pub complete: bool,
    /// stderr showed the Kache daemon die mid-build.
    pub daemon_died: bool,
}

impl Capture {
    /// Starts the tees `plan` asks for (`None` when it asks for none). The
    /// pipes are made under the fork lock, so no concurrent fork inherits an
    /// end before it is close-on-exec.
    ///
    /// # Errors
    ///
    /// A pipe or a tee thread couldn't be made.
    pub fn start(plan: &Plan) -> io::Result<Option<Capture>> {
        if !plan.captures() {
            return Ok(None);
        }
        let parser = Arc::new(Mutex::new(Parser::default()));
        let daemon_died = Arc::new(AtomicBool::new(false));
        let (out_pipe, err_pipe) = {
            let _fork = crate::launch::fork_lock();
            let out = plan.tee_out.then(tee::pipe).transpose()?;
            let err = plan.tee_err.then(tee::pipe).transpose()?;
            (out, err)
        };
        let mut child_ends = [None, None];
        let out = match out_pipe {
            Some((read, write)) => {
                child_ends[0] = Some(write);
                let parser = parser.clone();
                Some(Tee::start(
                    read,
                    1,
                    Box::new(move |line| {
                        parser
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .feed_out(line);
                    }),
                )?)
            }
            None => None,
        };
        let parse_err = plan.tee_out;
        let err = match err_pipe {
            Some((read, write)) => {
                child_ends[1] = Some(write);
                let parser = parser.clone();
                let died = daemon_died.clone();
                Some(Tee::start(
                    read,
                    2,
                    Box::new(move |line| {
                        if flaky::daemon_died(line) {
                            died.store(true, Ordering::SeqCst);
                        }
                        if parse_err {
                            parser
                                .lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .feed_err(line);
                        }
                    }),
                )?)
            }
            None => None,
        };
        Ok(Some(Capture {
            out,
            err,
            child_ends,
            parser,
            daemon_died,
        }))
    }

    /// The pipe ends the child takes as its stdout and stderr.
    #[must_use]
    pub fn child_fds(&self) -> (Option<RawFd>, Option<RawFd>) {
        let fd = |end: &Option<OwnedFd>| end.as_ref().map(AsRawFd::as_raw_fd);
        (fd(&self.child_ends[0]), fd(&self.child_ends[1]))
    }

    /// Closes this process's copies of the child's ends (after the fork):
    /// the pipes then close when the build's processes are done with them.
    pub fn close_child_ends(&mut self) {
        self.child_ends = [None, None];
    }

    /// Waits for the pipes to close, after the build child exited: each is
    /// let go once quiet for [`tee::DRAIN`], or at [`tee::DRAIN_CAP`].
    #[must_use]
    pub fn finish(mut self) -> Captured {
        self.close_child_ends();
        let out = self
            .out
            .take()
            .is_none_or(|tee| tee.finish(tee::DRAIN, tee::DRAIN_CAP));
        let err = self
            .err
            .take()
            .is_none_or(|tee| tee.finish(tee::DRAIN, tee::DRAIN_CAP));
        let parser =
            std::mem::take(&mut *self.parser.lock().unwrap_or_else(PoisonError::into_inner));
        Captured {
            parsed: parser.finish(),
            complete: out && err,
            daemon_died: self.daemon_died.load(Ordering::SeqCst),
        }
    }
}

/// One listed test to rerun.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rerun {
    pub package: String,
    pub name: String,
    /// Reruns allowed (the entry's bound, 1 to 3).
    pub reruns: u8,
    pub reason: String,
    /// The original invocation, narrowed to this test.
    pub args: Vec<OsString>,
}

/// What to do after a `cargo test` that a list applies to.
#[derive(Debug, PartialEq, Eq)]
pub enum Decision {
    /// Nothing to rerun (it passed, or none of its failures is listed).
    Keep,
    /// A listed test failed, but no rerun is allowed: why.
    Refused(String),
    /// Rerun these, each up to its bound, in order.
    Rerun(Vec<Rerun>),
}

/// The decision for one run of `args` that ended with `exit`, from its
/// capture. `list` (the lists that may apply, from before the launch) only
/// says whether a failure is worth a closer look. `metadata` gives `cargo
/// metadata --no-deps` (called only then), and `list_for` loads the lists
/// for its `workspace_root`: only that list can allow a rerun (cargo's own
/// workspace, `exclude` and `package.workspace` applied; never a parent
/// directory's).
pub fn decide(
    captured: &Captured,
    exit: &Exit,
    list: &flaky::List,
    args: &[OsString],
    metadata: impl FnOnce() -> Result<serde_json::Value, String>,
    list_for: impl FnOnce(&std::path::Path) -> anyhow::Result<flaky::List>,
) -> Decision {
    if matches!(exit, Exit::Code(0)) {
        return Decision::Keep;
    }
    let failures = match captured.parsed.failures() {
        Ok(failures) => failures,
        Err(why) => {
            return if list.names_any(&captured.parsed) {
                Decision::Refused(format!("the test output is incomplete ({why})"))
            } else {
                Decision::Keep
            };
        }
    };
    if !failures.iter().any(|f| list.has_name(&f.name)) {
        return Decision::Keep;
    }
    if !captured.complete {
        return Decision::Refused("the test output wasn't read to its end".to_owned());
    }
    match exit {
        Exit::Code(101) => {}
        Exit::Code(code) => return Decision::Refused(format!("cargo exited {code}, not 101")),
        Exit::Signal(sig) => {
            return Decision::Refused(format!("the build was killed by signal {sig}"));
        }
    }
    let metadata = match metadata() {
        Ok(metadata) => metadata,
        Err(why) => return Decision::Refused(format!("cargo metadata failed: {why}")),
    };
    let Some(workspace) = metadata["workspace_root"]
        .as_str()
        .map(std::path::Path::new)
    else {
        return Decision::Refused("cargo metadata gave no workspace root".to_owned());
    };
    let list = match list_for(workspace) {
        Ok(list) => list,
        Err(error) => return Decision::Refused(format!("the flaky-test list: {error:#}")),
    };
    let targets = flaky::targets(&metadata);
    let mut reruns = Vec::new();
    for failure in &failures {
        let Some(target) = flaky::target_of(failure, &targets) else {
            return Decision::Refused(format!(
                "{} ({}): its package and target can't be told",
                failure.name, failure.src
            ));
        };
        let Some(entry) = list.get(&target.package, &failure.name) else {
            return Decision::Refused(format!(
                "{}::{} failed and isn't a known flaky test",
                target.package, failure.name
            ));
        };
        let Some(narrowed) = flaky::narrow(args, target, &failure.name) else {
            return Decision::Refused(format!(
                "{}::{}: the command can't be narrowed to it",
                target.package, failure.name
            ));
        };
        reruns.push(Rerun {
            package: target.package.clone(),
            name: failure.name.clone(),
            reruns: entry.reruns.clamp(1, flaky::MAX_RERUNS),
            reason: entry.reason.clone(),
            args: narrowed,
        });
    }
    Decision::Rerun(reruns)
}

/// Whether one rerun of `name` passed: it exited 0, its output was read to
/// its end, and the output is a complete, passing run of exactly `name`.
#[must_use]
pub fn passed(captured: Option<&Captured>, exit: &Exit, name: &str) -> bool {
    matches!(exit, Exit::Code(0))
        && captured.is_some_and(|c| c.complete && c.parsed.passed_only(name))
}

/// Whether a failed rerun of `name` may run again: it exited 101, its
/// output was read to its end and is complete, and its one failure is
/// `name`. Anything else (a compile error, a crash, a signal, output that
/// can't be read, another failure) ends the reruns: that failure stands.
#[must_use]
pub fn retryable(captured: Option<&Captured>, exit: &Exit, name: &str) -> bool {
    matches!(exit, Exit::Code(101))
        && captured.is_some_and(|c| {
            c.complete
                && c.parsed
                    .failures()
                    .is_ok_and(|failures| failures.len() == 1 && failures[0].name == name)
        })
}

/// `CARGO_TERM_COLOR=always` (unless set), and progress at the terminal's
/// width (unless set), for a captured run whose caller's stderr is a
/// terminal: cargo then still colors its output and shows its progress.
#[must_use]
pub fn tty_env(plan: &Plan, has: &dyn Fn(&str) -> bool) -> Vec<(&'static str, String)> {
    // SAFETY: isatty and ioctl(TIOCGWINSZ) only read the descriptors.
    let tty = |fd: RawFd| unsafe { libc::isatty(fd) } == 1;
    // cargo's color and progress go to stderr: only when that is a
    // terminal (never into a file or pipe the caller redirected it to).
    if !(plan.tee_err && tty(2)) {
        return Vec::new();
    }
    let mut out = Vec::new();
    if !has("CARGO_TERM_COLOR") {
        out.push(("CARGO_TERM_COLOR", "always".to_owned()));
    }
    let width = [2].into_iter().find_map(|fd| {
        // SAFETY: an all-zero winsize is a valid output buffer.
        let mut size: libc::winsize = unsafe { std::mem::zeroed() };
        // SAFETY: TIOCGWINSZ fills `size` for a terminal descriptor.
        let ok = unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &raw mut size) } == 0;
        (ok && size.ws_col > 0).then_some(size.ws_col)
    });
    // cargo requires a width when progress is always shown.
    if let Some(width) = width
        && !has("CARGO_TERM_PROGRESS_WHEN")
        && !has("CARGO_TERM_PROGRESS_WIDTH")
    {
        out.push(("CARGO_TERM_PROGRESS_WHEN", "always".to_owned()));
        out.push(("CARGO_TERM_PROGRESS_WIDTH", width.to_string()));
    }
    out
}
