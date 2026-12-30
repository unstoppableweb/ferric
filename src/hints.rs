//! Worktree lifecycle hints: from a file in fleet's `WorktreeHints` shape
//! (`[hints] file` or `FERRIC_HINTS_FILE`, any harness can write it), else
//! from `fleet wt hints --json`. Advisory: ferric
//! revalidates before acting on them. See `docs/targets.md`, "Worktree hints".

use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::config::Config;
use crate::fsat::Dir;

/// The file override variable.
pub const FILE_ENV: &str = "FERRIC_HINTS_FILE";
/// Hints older than this are stale (ms).
pub const FRESH_MS: u64 = 10 * 60 * 1000;
const FUTURE_SKEW_MS: u64 = 30_000;
const MAX_BYTES: u64 = 4 * 1024 * 1024;

/// What a worktree is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// In use: keep its build output warm.
    Live,
    /// Finished, waits to be reused: incremental state may be trimmed.
    Recyclable,
    /// Beyond the warm pool: build output may be removed.
    Surplus,
    /// Being created, reset or removed: leave it alone.
    Busy,
    /// Needs a person.
    Failed,
    /// A state this build doesn't know: treat as live.
    Unknown,
}

/// One worktree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Worktree {
    #[serde(skip)]
    pub(crate) identity: (u64, u64),
    /// Its absolute checkout directory under the hints root.
    pub path: PathBuf,
    /// Its state.
    pub state: State,
    /// Fleet's project id, if given.
    pub project: Option<String>,
    /// Fleet's worktree id, if given.
    pub id: Option<String>,
    /// When it was recycled (ms), if given.
    pub recyclable_since_ms: Option<u64>,
}

impl Worktree {
    fn protective(&self) -> bool {
        !matches!(self.state, State::Surplus | State::Recyclable)
    }
}

/// Normalized hints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Hints {
    #[serde(skip)]
    root_ids: (u64, u64),
    #[serde(skip)]
    rejection: Option<String>,
    /// `fleet` or `file`.
    pub source: String,
    /// When the answer was taken (ms).
    pub observed_at_ms: u64,
    /// Every owned worktree is listed.
    pub complete: bool,
    /// The directories worktrees are created in.
    pub roots: Vec<PathBuf>,
    /// The worktrees.
    pub worktrees: Vec<Worktree>,
}

impl Hints {
    /// At most [`FRESH_MS`] old and no more than 30 seconds ahead.
    #[must_use]
    pub fn fresh(&self, now_ms: u64) -> bool {
        now_ms.saturating_sub(self.observed_at_ms) <= FRESH_MS
            && self.observed_at_ms <= now_ms.saturating_add(FUTURE_SKEW_MS)
    }

    /// The entry for the same directory still below the verified root.
    #[must_use]
    pub fn find(&self, path: &Path) -> Option<&Worktree> {
        if self.rejection.is_some() {
            return None;
        }
        let depth = self.roots.first()?.iter().count();
        let identity = worktree_identity(self.root_ids, depth, path).ok()?;
        self.worktrees.iter().find(|row| row.identity == identity)
    }

    pub(crate) fn fallback_veto(&self, identity: (u64, u64)) -> Option<&'static str> {
        self.worktrees
            .iter()
            .find(|row| row.identity == identity && row.protective())?;
        Some(if self.rejection.is_some() {
            "protective hint in rejected answer"
        } else {
            "protective hint outside verified root"
        })
    }

    fn accepted(self) -> Result<Self, String> {
        match self.rejection {
            Some(reason) => Err(reason),
            None => Ok(self),
        }
    }
}

#[derive(Debug, serde::Deserialize)]
struct WireHints {
    root: PathBuf,
    complete: bool,
    observed_at: i64,
    worktrees: Vec<WireWorktree>,
}

#[derive(Debug, serde::Deserialize)]
struct WireWorktree {
    id: Option<String>,
    project: Option<String>,
    path: PathBuf,
    state: String,
    recyclable_since: Option<i64>,
}

fn has_dot_component(path: &Path) -> bool {
    path.as_os_str()
        .as_bytes()
        .split(|byte| *byte == b'/')
        .any(|part| part == b"." || part == b"..")
}

/// Parses fleet's `WorktreeHints` JSON (`{root, complete, observed_at,
/// worktrees: [{id, project, path, state, recyclable_since?}]}`); unknown
/// states decode as [`State::Unknown`]; unknown fields are ignored.
///
/// # Errors
///
/// Malformed data, a future observation beyond the allowed clock skew,
/// or a directory that cannot be verified without following links.
pub fn parse(json: &str, source: &str) -> Result<Hints, String> {
    parse_at(json, source, crate::events::now_ms())?.accepted()
}

fn parse_at(json: &str, source: &str, now_ms: u64) -> Result<Hints, String> {
    let wire: WireHints =
        serde_json::from_str(json).map_err(|error| format!("malformed hints JSON: {error}"))?;
    let observed_at_ms = non_negative_timestamp(wire.observed_at, "observed_at")?;
    if observed_at_ms > now_ms.saturating_add(FUTURE_SKEW_MS) {
        return Err("hints observed_at is more than 30 seconds in the future".to_owned());
    }
    if has_dot_component(&wire.root) {
        return Err("invalid hints root: path contains . or ..".to_owned());
    }
    let root_ids = Dir::open(&wire.root)
        .and_then(|root| root.self_stat())
        .map_err(|error| format!("invalid hints root: {error}"))?
        .ids;
    let depth = wire.root.iter().count();
    let mut worktrees = Vec::with_capacity(wire.worktrees.len());
    let mut seen = HashSet::new();
    let mut rejection = None;
    for worktree in wire.worktrees {
        let recyclable_since_ms = worktree
            .recyclable_since
            .map(|timestamp| non_negative_timestamp(timestamp, "recyclable_since"))
            .transpose()?;
        let identity = match worktree_identity(root_ids, depth, &worktree.path) {
            Ok(identity) => identity,
            Err(reason) => {
                rejection.get_or_insert(reason);
                continue;
            }
        };
        if !seen.insert(identity) {
            rejection.get_or_insert_with(|| "duplicate worktree entry".to_owned());
        }
        worktrees.push(Worktree {
            identity,
            path: worktree.path,
            state: parse_state(&worktree.state),
            project: worktree.project,
            id: worktree.id,
            recyclable_since_ms,
        });
    }

    if rejection.is_some() {
        worktrees.retain(Worktree::protective);
    }
    Ok(Hints {
        root_ids,
        rejection,
        source: source.to_owned(),
        observed_at_ms,
        complete: wire.complete,
        roots: vec![wire.root],
        worktrees,
    })
}

fn worktree_identity(
    root_ids: (u64, u64),
    depth: usize,
    path: &Path,
) -> Result<(u64, u64), String> {
    if !path.is_absolute() {
        return Err("invalid hints worktree: path is not absolute".to_owned());
    }
    if has_dot_component(path) {
        return Err("invalid hints worktree: path contains . or ..".to_owned());
    }
    let mut names = path.iter();
    let prefix: PathBuf = names.by_ref().take(depth).collect();
    let first = names.next().ok_or("hints worktree is not below its root")?;
    let invalid = |error| format!("invalid hints worktree {}: {error}", path.display());
    let ancestor = Dir::open(&prefix).map_err(invalid)?;
    if ancestor.self_stat().map_err(invalid)?.ids != root_ids {
        return Err("hints worktree is outside its root".to_owned());
    }
    ancestor
        .child(first)
        .and_then(|dir| names.try_fold(dir, |parent, name| parent.child(name)))
        .and_then(|dir| dir.self_stat())
        .map(|stat| stat.ids)
        .map_err(invalid)
}

fn non_negative_timestamp(timestamp: i64, field: &str) -> Result<u64, String> {
    u64::try_from(timestamp)
        .map_err(|_| format!("malformed hints JSON: `{field}` must be non-negative"))
}

fn parse_state(state: &str) -> State {
    match state {
        "live" => State::Live,
        "recyclable" => State::Recyclable,
        "surplus" => State::Surplus,
        "busy" => State::Busy,
        "failed" => State::Failed,
        _ => State::Unknown,
    }
}

/// Loads the selected hints file, or asks fleet only if no file was selected.
///
/// # Errors
///
/// No hints, with the reason.
pub fn load(cfg: &Config) -> Result<Hints, String> {
    load_answer(cfg)?.accepted()
}

pub(crate) fn load_for_prune(cfg: &Config) -> Option<Hints> {
    load_answer(cfg).ok()
}

fn load_answer(cfg: &Config) -> Result<Hints, String> {
    let file_override = std::env::var_os(FILE_ENV);
    let path = std::env::var_os("PATH");
    load_with(cfg, file_override.as_deref(), path.as_deref())
}

fn load_with(
    cfg: &Config,
    file_override: Option<&OsStr>,
    path: Option<&OsStr>,
) -> Result<Hints, String> {
    let file = file_override
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| cfg.hints.file.clone());
    if let Some(file) = file {
        let json = read_file(&file)
            .map_err(|error| format!("can't read hints file {}: {error}", file.display()))?;
        return parse_at(&json, "file", crate::events::now_ms());
    }

    if cfg.hints.fleet != Some(false)
        && let Some(fleet) = find_executable("fleet", path)
    {
        return load_fleet(&fleet);
    }

    Err("no hints source: set FERRIC_HINTS_FILE or [hints] file, or install a fleet with `wt hints`".to_owned())
}

fn read_file(path: &Path) -> io::Result<String> {
    if path.as_os_str().as_bytes().ends_with(b"/") || has_dot_component(path) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "hints file path contains . or .. or ends in /",
        ));
    }
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing hints file name",
        ));
    };
    let file = Dir::open(parent)?.open_file(name, libc::O_RDONLY)?;
    String::from_utf8(read_bounded(file)?)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
}

fn read_bounded(reader: impl Read) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "hints exceed 4 MiB",
        ));
    }
    Ok(bytes)
}

fn find_executable(name: &str, path: Option<&OsStr>) -> Option<PathBuf> {
    for directory in std::env::split_paths(path?) {
        let candidate = directory.join(name);
        if executable_file(&candidate) {
            return Some(candidate);
        }
    }
    None
}

#[cfg(unix)]
fn executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;

    std::fs::metadata(path)
        .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn executable_file(path: &Path) -> bool {
    path.is_file()
}

const FLEET_TIMEOUT: Duration = Duration::from_secs(5);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

fn load_fleet(fleet: &Path) -> Result<Hints, String> {
    let mut command = Command::new(fleet);
    command
        .args(["wt", "hints", "--json"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Its own process group, so a timeout also stops a shell script's
    // foreground child. A descendant can still hold either pipe open.
    let mut child = crate::sig::ChildGroup::spawn(&mut command)
        .map_err(|error| format!("couldn't start fleet wt hints: {error}"))?;

    // Drain both pipes while polling so a large hints response cannot fill a
    // pipe and prevent fleet from exiting.
    let stdout = child.take_stdout().expect("piped stdout");
    let stderr = child.take_stderr().expect("piped stderr");
    let stdout_reader = drain_pipe(stdout);
    let stderr_reader = drain_pipe(stderr);

    let deadline = Instant::now() + FLEET_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                let left = deadline.saturating_duration_since(Instant::now());
                thread::sleep(POLL_INTERVAL.min(left));
            }
            Ok(None) => {
                kill_and_wait(&mut child);
                return Err("fleet wt hints timed out".to_owned());
            }
            Err(error) => {
                kill_and_wait(&mut child);
                return Err(format!("couldn't wait for fleet wt hints: {error}"));
            }
        }
    };

    let stdout = receive_pipe(stdout_reader, deadline, "output")?;
    let stderr = receive_pipe(stderr_reader, deadline, "error")?;

    if !status.success() {
        let stderr = String::from_utf8_lossy(&stderr);
        if stderr.contains("unrecognized subcommand") {
            return Err("fleet has no `wt hints` (it predates worktree hints)".to_owned());
        }
        let first_line = stderr.lines().next().unwrap_or("").trim();
        return Err(format!("fleet wt hints failed: {first_line}"));
    }

    let stdout = String::from_utf8(stdout)
        .map_err(|_| "fleet wt hints returned non-UTF-8 output".to_owned())?;
    parse_at(&stdout, "fleet", crate::events::now_ms())
}

fn kill_and_wait(child: &mut crate::sig::ChildGroup) {
    // The group this command leads, while it is unreaped (the handle
    // refuses after a reap).
    let _ = child.signal(libc::SIGKILL);
    let _ = child.kill_leader();
    let _ = child.wait();
}

fn read_pipe<R: Read>(mut pipe: R) -> std::io::Result<Vec<u8>> {
    let output = read_bounded(&mut pipe);
    let drained = io::copy(&mut pipe, &mut io::sink());
    let bytes = output?;
    drained?;
    Ok(bytes)
}

fn drain_pipe(pipe: impl Read + Send + 'static) -> mpsc::Receiver<io::Result<Vec<u8>>> {
    let (send, receive) = mpsc::channel();
    thread::spawn(move || {
        let _ = send.send(read_pipe(pipe));
    });
    receive
}

fn receive_pipe(
    reader: mpsc::Receiver<io::Result<Vec<u8>>>,
    deadline: Instant,
    stream: &str,
) -> Result<Vec<u8>, String> {
    let received = reader.recv_timeout(deadline.saturating_duration_since(Instant::now()));
    if Instant::now() >= deadline {
        return Err("fleet wt hints timed out".to_owned());
    }
    match received {
        Ok(result) => result,
        Err(mpsc::RecvTimeoutError::Timeout) => return Err("fleet wt hints timed out".to_owned()),
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err(io::Error::other("fleet output reader panicked"))
        }
    }
    .map_err(|error| format!("couldn't read fleet wt hints {stream}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inherited_stdout_cannot_hold_hints_open() {
        inherited_pipe("STDERR");
    }

    #[test]
    fn inherited_stderr_cannot_hold_hints_open() {
        inherited_pipe("STDOUT");
    }

    fn inherited_pipe(close: &str) {
        use std::fs;

        let dir = tempfile::tempdir().unwrap();
        let fleet = dir.path().join("fleet");
        let script = r#"#!/usr/bin/perl
use strict;
use Fcntl qw(:flock);
use POSIX ();
chdir substr($0, 0, rindex($0, '/')) or die;
defined(my $child = fork()) or die;
select undef, undef, undef, 3 if $child && 'UNUSED' eq 'STDERR';
exit 0 if $child;
open my $held, '>', 'held' or die;
flock($held, LOCK_EX) or die;
open my $ready, '>', 'ready' or die;
select undef, undef, undef, 3 if 'UNUSED' eq 'STDOUT';
close UNUSED;
for (1..1500) {
    if (-e 'release') {
        open my $done, '>', 'released' or die;
        POSIX::_exit(0);
    }
    select undef, undef, undef, 0.01;
}
POSIX::_exit(1);
"#;
        let status = Command::new("/bin/sh")
            .env_clear()
            .args([
                "-c",
                r#"printf '%s' "$2" > "$1" && /bin/chmod 700 "$1""#,
                "sh",
            ])
            .arg(&fleet)
            .arg(script.replace("UNUSED", close))
            .status()
            .unwrap();
        assert!(status.success(), "write fake provider: {status}");

        let start = Instant::now();
        let result = load_fleet(&fleet);
        let elapsed = start.elapsed();
        let ready = dir.path().join("ready").exists();
        fs::write(dir.path().join("release"), "").unwrap();
        let held = dir.path().join("held");
        assert!(held.exists(), "no pipe holder; load_fleet: {result:?}");
        let held = fs::File::open(held).unwrap();
        let deadline = Instant::now() + FLEET_TIMEOUT;
        loop {
            match held.try_lock() {
                Ok(()) => break,
                Err(fs::TryLockError::WouldBlock) => {}
                Err(error) => panic!("pipe holder lock: {error}"),
            }
            assert!(Instant::now() < deadline, "pipe holder did not exit");
            thread::sleep(POLL_INTERVAL);
        }
        assert!(ready && dir.path().join("released").exists());
        assert_eq!(result.unwrap_err(), "fleet wt hints timed out");
        assert!(elapsed >= FLEET_TIMEOUT, "premature timeout: {elapsed:?}");
        // A fresh timeout after leader exit or stdout EOF would take eight
        // seconds. Allow two seconds for scheduling and startup.
        let limit = FLEET_TIMEOUT + Duration::from_secs(2);
        assert!(elapsed < limit, "separate deadlines: {elapsed:?}");
    }

    #[test]
    fn bounded_read_stops_at_the_first_excess_byte() {
        let limit = 4 * 1024 * 1024;
        let mut reader = io::Cursor::new(vec![0; limit + 100]);
        let error = read_bounded(&mut reader).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            reader.position(),
            limit as u64 + 1,
            "read past the sentinel"
        );
    }

    #[test]
    fn pipe_drain_preserves_the_bounded_read_error() {
        struct BrokenTail {
            attempted: bool,
        }

        impl Read for BrokenTail {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                self.attempted = true;
                Err(io::Error::other("drain failed"))
            }
        }

        let mut tail = BrokenTail { attempted: false };
        let pipe = io::repeat(0).take(MAX_BYTES + 1).chain(&mut tail);
        let error = read_pipe(pipe).unwrap_err();
        assert!(tail.attempted, "pipe was not drained");
        assert_eq!(
            error.to_string(),
            "hints exceed 4 MiB",
            "lost the first error"
        );
    }

    #[test]
    fn parser_checks_clock_skew_and_wire_timestamps() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let worktree = root.join("checkout");
        std::fs::create_dir(&worktree).unwrap();
        let now = 1_000_000_u64;
        let mut wire = serde_json::json!({
            "root": root, "complete": true, "observed_at": now + 30_000,
            "worktrees": [{"path": worktree, "state": "surplus"}],
        });
        parse_at(&wire.to_string(), "file", now)
            .unwrap()
            .accepted()
            .unwrap();
        wire["observed_at"] = (now + 30_001).into();
        assert!(
            parse_at(&wire.to_string(), "file", now).is_err(),
            "accepted one excess millisecond"
        );
        for invalid in [serde_json::json!(-1), serde_json::json!(u64::MAX)] {
            wire["observed_at"] = invalid.clone();
            assert!(parse_at(&wire.to_string(), "file", u64::MAX).is_err());
            wire["observed_at"] = now.into();
            wire["worktrees"][0]["recyclable_since"] = invalid;
            assert!(parse_at(&wire.to_string(), "file", now).is_err());
            wire["worktrees"][0]["recyclable_since"] = serde_json::Value::Null;
        }
    }
}
