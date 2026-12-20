//! Worktree lifecycle hints: from a file in fleet's `WorktreeHints` shape
//! (`[hints] file` or `FERRIC_HINTS_FILE`, any harness can write it), else
//! from `fleet wt hints --json`. Advisory: ferric
//! revalidates before acting on them. See `docs/targets.md`, "Worktree hints".

use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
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

/// Normalized hints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Hints {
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

    /// The entry for the caller's already validated worktree path.
    #[must_use]
    pub fn find(&self, path: &Path) -> Option<&Worktree> {
        self.worktrees.iter().find(|worktree| worktree.path == path)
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

/// Parses fleet's `WorktreeHints` JSON (`{root, complete, observed_at,
/// worktrees: [{id, project, path, state, recyclable_since?}]}`); unknown
/// states decode as [`State::Unknown`]; unknown fields are ignored.
///
/// # Errors
///
/// Malformed data, a future observation beyond the allowed clock skew,
/// or a directory that cannot be verified without following links.
pub fn parse(json: &str, source: &str) -> Result<Hints, String> {
    let wire: WireHints =
        serde_json::from_str(json).map_err(|error| format!("malformed hints JSON: {error}"))?;
    let observed_at_ms = non_negative_timestamp(wire.observed_at, "observed_at")?;
    if observed_at_ms > crate::events::now_ms().saturating_add(FUTURE_SKEW_MS) {
        return Err("hints observed_at is more than 30 seconds in the future".to_owned());
    }
    let root = Dir::open(&wire.root).map_err(|error| format!("invalid hints root: {error}"))?;
    let mut worktrees = Vec::with_capacity(wire.worktrees.len());
    for worktree in wire.worktrees {
        let relative = worktree
            .path
            .strip_prefix(&wire.root)
            .map_err(|_| "hints worktree is outside its root")?;
        let mut names = relative.iter();
        let first = names.next().ok_or("hints worktree equals its root")?;
        root.child(first)
            .and_then(|dir| names.try_fold(dir, |parent, name| parent.child(name)))
            .map_err(|error| {
                format!(
                    "invalid hints worktree {}: {error}",
                    worktree.path.display()
                )
            })?;
        let recyclable_since_ms = worktree
            .recyclable_since
            .map(|timestamp| non_negative_timestamp(timestamp, "recyclable_since"))
            .transpose()?;
        worktrees.push(Worktree {
            path: worktree.path,
            state: parse_state(&worktree.state),
            project: worktree.project,
            id: worktree.id,
            recyclable_since_ms,
        });
    }

    Ok(Hints {
        source: source.to_owned(),
        observed_at_ms,
        complete: wire.complete,
        roots: vec![wire.root],
        worktrees,
    })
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
        return parse(&json, "file");
    }

    if cfg.hints.fleet != Some(false)
        && let Some(fleet) = find_executable("fleet", path)
    {
        return load_fleet(&fleet);
    }

    Err("no hints source: set FERRIC_HINTS_FILE or [hints] file, or install a fleet with `wt hints`".to_owned())
}

fn read_file(path: &Path) -> io::Result<String> {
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
    // foreground child and closes the captured pipes.
    let mut child = crate::sig::ChildGroup::spawn(&mut command)
        .map_err(|error| format!("couldn't start fleet wt hints: {error}"))?;

    // Drain both pipes while polling so a large hints response cannot fill a
    // pipe and prevent fleet from exiting.
    let stdout = child.take_stdout().expect("piped stdout");
    let stderr = child.take_stderr().expect("piped stderr");
    let stdout_reader = thread::spawn(move || read_pipe(stdout));
    let stderr_reader = thread::spawn(move || read_pipe(stderr));

    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() < FLEET_TIMEOUT => thread::sleep(POLL_INTERVAL),
            Ok(None) => {
                kill_and_wait(&mut child);
                let _ = join_pipe(stdout_reader);
                let _ = join_pipe(stderr_reader);
                return Err("fleet wt hints timed out".to_owned());
            }
            Err(error) => {
                kill_and_wait(&mut child);
                let _ = join_pipe(stdout_reader);
                let _ = join_pipe(stderr_reader);
                return Err(format!("couldn't wait for fleet wt hints: {error}"));
            }
        }
    };

    let stdout = join_pipe(stdout_reader)
        .map_err(|error| format!("couldn't read fleet wt hints output: {error}"))?;
    let stderr = join_pipe(stderr_reader)
        .map_err(|error| format!("couldn't read fleet wt hints error: {error}"))?;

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
    parse(&stdout, "fleet")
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
    io::copy(&mut pipe, &mut io::sink())?;
    output
}

fn join_pipe(reader: thread::JoinHandle<std::io::Result<Vec<u8>>>) -> std::io::Result<Vec<u8>> {
    reader
        .join()
        .unwrap_or_else(|_| Err(std::io::Error::other("fleet output reader panicked")))
}
