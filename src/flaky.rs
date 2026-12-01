//! Flake handling (phase 08): known flaky tests get a **bounded** rerun,
//! and are always reported. Never a blanket allowance: an unknown failure,
//! a compile error, a signal, or output ferric can't fully read keeps the
//! failure.
//!
//! - **Lists:** `$FERRIC_HOME/flaky.toml` and `<workspace>/.ferric/flaky.toml`
//!   (`[[test]] package, name, reruns (1..=3, default 2), reason`), merged;
//!   the repo's entries win on equal `(package, name)`.
//! - **Parse** ([`Parser`]) of libtest's text output, line by line (bounded:
//!   it keeps counts and names, never the output). The two streams are read
//!   apart, each in its own order: stderr has cargo's `Running <src>
//!   (<bin>)` and `Doc-tests <crate>` lines and its `error` lines; stdout
//!   has each binary's block (`running N tests`, `test <name> ...
//!   ok|FAILED|ignored`, `test result:`). cargo runs the binaries one after
//!   another, so the k-th block is the k-th binary's: they are paired by
//!   position, never by arrival time (two pipes have no common order), and
//!   a count that differs means no rerun.
//! - **Complete** ([`Parsed::failures`]): every test binary has its result
//!   line, the per-test lines add up to it (so `-q` output is never
//!   complete), and every `error` line is cargo's own report of a binary
//!   that failed with exit status 101. Anything else: no rerun.
//! - **Narrowing** ([`narrow`]): the original invocation, its package and
//!   target selection and its test-name filters removed, then `-p <pkg>
//!   --lib|--bin <n>|--test <n> ... -- --exact <name>`.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::path::{Path, PathBuf};

/// The most reruns an entry may ask for.
pub const MAX_RERUNS: u8 = 3;
/// Reruns when an entry gives none.
pub const DEFAULT_RERUNS: u8 = 2;

/// One known flaky test.
#[derive(Debug, Clone, PartialEq, Eq, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    /// The package that owns the test.
    pub package: String,
    /// The exact test path (`tests::name`).
    pub name: String,
    /// Reruns allowed (1 to 3; default 2).
    #[serde(default = "default_reruns")]
    pub reruns: u8,
    /// Why it is flaky (shown in the report).
    #[serde(default)]
    pub reason: String,
}

fn default_reruns() -> u8 {
    DEFAULT_RERUNS
}

#[derive(Debug, Default, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ListFile {
    #[serde(default)]
    test: Vec<Entry>,
}

/// The merged lists, by `(package, name)`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct List {
    entries: BTreeMap<(String, String), Entry>,
}

impl List {
    /// Whether no entry applies.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The entry for `package` and the exact test `name`.
    #[must_use]
    pub fn get(&self, package: &str, name: &str) -> Option<&Entry> {
        self.entries.get(&(package.to_owned(), name.to_owned()))
    }

    /// Whether any entry, of any package, names the test `name`.
    #[must_use]
    pub fn has_name(&self, name: &str) -> bool {
        self.entries.keys().any(|(_, n)| n == name)
    }

    /// Whether a failed test in `parsed` has a listed name (in any
    /// package): worth saying why it isn't rerun.
    #[must_use]
    pub fn names_any(&self, parsed: &Parsed) -> bool {
        parsed
            .runs
            .iter()
            .flat_map(|run| &run.tests)
            .any(|(name, status)| *status == Status::Failed && self.has_name(name))
    }

    /// Adds `entries`, replacing any with the same `(package, name)`.
    fn merge(&mut self, entries: Vec<Entry>) {
        for entry in entries {
            self.entries
                .insert((entry.package.clone(), entry.name.clone()), entry);
        }
    }
}

/// Reads one list file's entries. A missing file has none.
///
/// # Errors
///
/// The file can't be read or parsed, or an entry is out of bounds (empty
/// package or name, `reruns` outside 1..=3).
pub fn read_list(path: &Path) -> anyhow::Result<Vec<Entry>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(anyhow::anyhow!("read {}: {error}", path.display())),
    };
    let file: ListFile =
        toml::from_str(&text).map_err(|error| anyhow::anyhow!("{}: {error}", path.display()))?;
    for entry in &file.test {
        anyhow::ensure!(
            !entry.package.is_empty() && !entry.name.is_empty(),
            "{}: an entry needs a package and a name",
            path.display()
        );
        anyhow::ensure!(
            (1..=MAX_RERUNS).contains(&entry.reruns),
            "{}: {}::{} asks for {} reruns (1 to {MAX_RERUNS})",
            path.display(),
            entry.package,
            entry.name,
            entry.reruns
        );
    }
    Ok(file.test)
}

/// The lists that apply to `workspace`: ferric's own (`home_list`), then
/// the workspace's (`<workspace>/.ferric/flaky.toml`), whose entries win.
///
/// # Errors
///
/// A list can't be read or is invalid (see [`read_list`]).
pub fn load(home_list: &Path, workspace: Option<&Path>) -> anyhow::Result<List> {
    let mut list = List::default();
    list.merge(read_list(home_list)?);
    if let Some(workspace) = workspace {
        list.merge(read_list(&workspace.join(".ferric").join("flaky.toml"))?);
    }
    Ok(list)
}

/// The lists that may apply to any of `workspaces` (merged): ferric's own,
/// then each workspace's. For deciding what to capture only: a rerun is
/// allowed only by [`load`] for the workspace cargo names.
///
/// # Errors
///
/// A list can't be read or is invalid (see [`read_list`]).
pub fn load_any(home_list: &Path, workspaces: &[PathBuf]) -> anyhow::Result<List> {
    let mut list = List::default();
    list.merge(read_list(home_list)?);
    for workspace in workspaces {
        list.merge(read_list(&workspace.join(".ferric").join("flaky.toml"))?);
    }
    Ok(list)
}

/// A test's status line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ok,
    Failed,
    Ignored,
}

/// The `test result:` line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Totals {
    pub ok: bool,
    pub passed: u64,
    pub failed: u64,
    pub ignored: u64,
}

/// One binary's block on stdout: `running N tests` to `test result:`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Block {
    declared: u64,
    tests: Vec<(String, Status)>,
    totals: Option<Totals>,
}

/// One test binary's run (or a doc-test run).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Run {
    /// `src/lib.rs`, `tests/space.rs`, … (for doc tests: the crate name).
    pub src: String,
    /// The test binary's path (empty for doc tests).
    pub binary: String,
    /// Doc tests: their failures are never rerun.
    pub doc: bool,
    pub tests: Vec<(String, Status)>,
    pub totals: Option<Totals>,
    /// `running N tests`: the number its block announced.
    pub declared: Option<u64>,
}

/// What a whole `cargo test` output said.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Parsed {
    pub runs: Vec<Run>,
    /// `error…` lines that aren't cargo's report of a failed binary.
    pub other_errors: Vec<String>,
    /// Binaries cargo reported as failed with exit status 101 (`process
    /// didn't exit successfully: `<bin>` (exit status: 101)`).
    pub exited_101: BTreeSet<String>,
    /// Binaries cargo reported as failed in another way (a signal, another
    /// status).
    pub exited_otherwise: BTreeSet<String>,
    /// `error: test failed, to rerun pass …` lines.
    pub rerun_hints: usize,
    /// Why stderr's binaries and stdout's blocks don't pair one to one (a
    /// binary with no block, a block with no binary, a test line outside a
    /// block).
    pub unpaired: Option<String>,
}

/// A failure that can be rerun.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    /// The test binary (its path), to find its package and target.
    pub binary: String,
    /// The binary's source (`src/lib.rs`, `tests/x.rs`).
    pub src: String,
    pub name: String,
}

/// Why an output isn't complete enough for a rerun.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Incomplete {
    /// A test binary has no `test result:` line (it crashed, was killed or
    /// stopped printing).
    NoResult(String),
    /// The per-test lines don't add up to the result line (`-q`, JSON, or
    /// lost lines).
    Unreconciled(String),
    /// An `error` line ferric can't account for (a compile error, …).
    Error(String),
    /// cargo reported a binary that failed other than with status 101.
    Crashed(String),
    /// A failed doc test (never rerun).
    DocTest(String),
    /// The binaries on stderr and the blocks on stdout don't pair one to
    /// one.
    Unpaired(String),
    /// No test output at all.
    Nothing,
}

impl std::fmt::Display for Incomplete {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Incomplete::NoResult(src) => write!(f, "{src} has no `test result:` line"),
            Incomplete::Unreconciled(src) => {
                write!(f, "the test lines of {src} don't add up to its result")
            }
            Incomplete::Error(line) => write!(f, "an error line: {line}"),
            Incomplete::Crashed(binary) => write!(f, "{binary} didn't exit with status 101"),
            Incomplete::DocTest(name) => write!(f, "a doc test failed: {name}"),
            Incomplete::Unpaired(why) => write!(f, "{why}"),
            Incomplete::Nothing => write!(f, "no test output"),
        }
    }
}

/// Reads libtest's text output one line at a time: stderr's lines through
/// [`Parser::feed_err`], stdout's through [`Parser::feed_out`] (each
/// stream in its own order), or one combined, ordered text through
/// [`Parser::feed`].
#[derive(Debug, Default)]
pub struct Parser {
    parsed: Parsed,
    /// stdout's blocks, in order.
    blocks: Vec<Block>,
    /// A test or result line on stdout outside a block.
    stray: Option<String>,
    /// Inside cargo's `Caused by:` block after a failed binary.
    caused_by: bool,
    /// Inside the indented list after `error: N targets failed:`.
    targets_failed: bool,
}

/// Cuts ANSI color sequences (`ESC [ … letter`) out of `line`.
fn strip_ansi(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut chars = line.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            if chars.next() == Some('[') {
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

/// `N` of libtest's `running N tests` (or `running 1 test`).
fn running_count(trimmed: &str) -> Option<u64> {
    let rest = trimmed.strip_prefix("running ")?;
    let (count, word) = rest.split_once(' ')?;
    matches!(word, "test" | "tests")
        .then(|| count.parse().ok())
        .flatten()
}

/// `<p> passed; <f> failed; <i> ignored; …` after `test result: ok. `.
fn totals(rest: &str, ok: bool) -> Option<Totals> {
    let mut totals = Totals {
        ok,
        ..Totals::default()
    };
    let mut seen = 0;
    for part in rest.split(';') {
        let mut words = part.split_whitespace();
        let (Some(count), Some(kind)) = (words.next(), words.next()) else {
            continue;
        };
        let Ok(count) = count.parse::<u64>() else {
            continue;
        };
        match kind {
            "passed" => totals.passed = count,
            "failed" => totals.failed = count,
            "ignored" => totals.ignored = count,
            _ => continue,
        }
        seen += 1;
    }
    (seen == 3).then_some(totals)
}

impl Parser {
    /// Feeds one line of a combined, ordered text (both streams as one):
    /// each line goes where its stream would have sent it.
    pub fn feed(&mut self, line: &str) {
        let clean = strip_ansi(line);
        if Self::stdout_line(&clean) {
            self.feed_out(line);
        } else {
            self.feed_err(line);
        }
    }

    /// Whether `line` (color codes cut) is libtest's (stdout's) own.
    fn stdout_line(line: &str) -> bool {
        let trimmed = line.trim();
        running_count(trimmed).is_some()
            || trimmed.starts_with("test result: ")
            || (line.starts_with("test ") && line.contains(" ... "))
    }

    /// Feeds one line of the child's stderr (without its newline; color
    /// codes are ignored): cargo's `Running` and `Doc-tests` lines, and
    /// its `error` lines.
    pub fn feed_err(&mut self, line: &str) {
        let line = strip_ansi(line);
        let trimmed = line.trim();
        // `Running unittests src/lib.rs (target/debug/deps/ferric-1a2b)` or
        // `Running tests/space.rs (target/debug/deps/space-3c4d)`.
        if let Some(rest) = trimmed.strip_prefix("Running ") {
            let rest = rest.strip_prefix("unittests ").unwrap_or(rest);
            if let Some((src, binary)) = rest.rsplit_once(" (")
                && let Some(binary) = binary.strip_suffix(')')
            {
                self.parsed.runs.push(Run {
                    src: src.to_owned(),
                    binary: binary.to_owned(),
                    doc: false,
                    tests: Vec::new(),
                    totals: None,
                    declared: None,
                });
                self.caused_by = false;
                self.targets_failed = false;
                return;
            }
        }
        if let Some(name) = trimmed.strip_prefix("Doc-tests ") {
            self.parsed.runs.push(Run {
                src: name.to_owned(),
                binary: String::new(),
                doc: true,
                tests: Vec::new(),
                totals: None,
                declared: None,
            });
            return;
        }
        self.feed_cargo(&line);
    }

    /// Feeds one line of the child's stdout (without its newline; color
    /// codes are ignored): libtest's blocks. Any other line (a test's own
    /// output, the `failures:` lists) is skipped.
    pub fn feed_out(&mut self, line: &str) {
        let line = strip_ansi(line);
        let trimmed = line.trim();
        if let Some(declared) = running_count(trimmed) {
            self.blocks.push(Block {
                declared,
                ..Block::default()
            });
            return;
        }
        if let Some(rest) = trimmed.strip_prefix("test result: ") {
            let (ok, rest) = if let Some(rest) = rest.strip_prefix("ok. ") {
                (true, rest)
            } else if let Some(rest) = rest.strip_prefix("FAILED. ") {
                (false, rest)
            } else {
                return;
            };
            match (self.blocks.last_mut(), totals(rest, ok)) {
                (Some(block), Some(totals)) if block.totals.is_none() => {
                    block.totals = Some(totals);
                }
                _ => self.stray = Some(format!("a stray result line: {trimmed}")),
            }
            return;
        }
        // `test tests::name ... ok` (only at the line's start: test output
        // could print anything).
        if let Some(rest) = line.strip_prefix("test ")
            && let Some((name, status)) = rest.rsplit_once(" ... ")
        {
            let status = match status.trim() {
                "ok" => Some(Status::Ok),
                "FAILED" => Some(Status::Failed),
                "ignored" => Some(Status::Ignored),
                s if s.starts_with("ignored, ") => Some(Status::Ignored),
                _ => None,
            };
            if let Some(status) = status {
                // libtest marks a `#[should_panic]` test's line: `test
                // tests::x - should panic ... ok`. Its name is without it.
                let name = name.trim();
                let name = name.strip_suffix(" - should panic").unwrap_or(name);
                match self.blocks.last_mut() {
                    Some(block) if block.totals.is_none() => {
                        block.tests.push((name.to_owned(), status));
                    }
                    _ => self.stray = Some(format!("a test line outside a block: {}", line.trim())),
                }
            }
        }
    }

    /// cargo's own lines about a failed binary, and any other error.
    fn feed_cargo(&mut self, line: &str) {
        let trimmed = line.trim();
        if trimmed.starts_with("error: test failed, to rerun pass ") {
            self.parsed.rerun_hints += 1;
            self.targets_failed = false;
            return;
        }
        // `error: 2 targets failed:` (or `1 target failed:`), then
        // indented `` `--lib` `` lines.
        if let Some(rest) = trimmed.strip_prefix("error: ")
            && let Some(count) = rest
                .strip_suffix(" targets failed:")
                .or_else(|| rest.strip_suffix(" target failed:"))
            && count.parse::<u64>().is_ok()
        {
            self.targets_failed = true;
            return;
        }
        if self.targets_failed && trimmed.starts_with('`') && trimmed.ends_with('`') {
            return;
        }
        if trimmed == "Caused by:" {
            self.caused_by = true;
            return;
        }
        if let Some(rest) = trimmed.strip_prefix("process didn't exit successfully: `") {
            if let Some((command, status)) = rest.rsplit_once("` (") {
                let binary = command
                    .split_whitespace()
                    .next()
                    .unwrap_or(command)
                    .to_owned();
                if status.trim_end_matches(')') == "exit status: 101" {
                    self.parsed.exited_101.insert(binary);
                } else {
                    self.parsed.exited_otherwise.insert(binary);
                }
            } else {
                self.parsed.other_errors.push(trimmed.to_owned());
            }
            self.caused_by = false;
            return;
        }
        if trimmed.starts_with("error") || trimmed.starts_with("warning: build failed") {
            self.parsed.other_errors.push(trimmed.to_owned());
        }
        if !trimmed.is_empty() {
            self.caused_by = false;
            self.targets_failed = false;
        }
    }

    /// What the output said: the k-th binary on stderr gets the k-th block
    /// on stdout (cargo runs them one at a time). When they don't pair one
    /// to one, nothing is paired, and [`Parsed::failures`] says why.
    #[must_use]
    pub fn finish(mut self) -> Parsed {
        if let Some(stray) = self.stray {
            self.parsed.unpaired = Some(stray);
        } else if self.blocks.len() == self.parsed.runs.len() {
            for (run, block) in self.parsed.runs.iter_mut().zip(self.blocks) {
                run.tests = block.tests;
                run.totals = block.totals;
                run.declared = Some(block.declared);
            }
        } else if !self.parsed.runs.is_empty() || !self.blocks.is_empty() {
            self.parsed.unpaired = Some(format!(
                "{} test binaries on stderr, but {} test blocks on stdout",
                self.parsed.runs.len(),
                self.blocks.len()
            ));
        }
        self.parsed
    }
}

/// [`Parser`] over a whole text.
#[must_use]
pub fn parse(text: &str) -> Parsed {
    let mut parser = Parser::default();
    for line in text.lines() {
        parser.feed(line);
    }
    parser.finish()
}

impl Parsed {
    /// The failures, only when the output is complete: every binary has its
    /// result line, its test lines add up to it, every error line is cargo's
    /// report of a binary that exited with status 101 after named
    /// failures, and no doc test failed.
    ///
    /// # Errors
    ///
    /// Why it isn't complete.
    pub fn failures(&self) -> Result<Vec<Failure>, Incomplete> {
        if let Some(why) = &self.unpaired {
            return Err(Incomplete::Unpaired(why.clone()));
        }
        if self.runs.is_empty() {
            return Err(Incomplete::Nothing);
        }
        if let Some(line) = self.other_errors.first() {
            return Err(Incomplete::Error(line.clone()));
        }
        if let Some(binary) = self.exited_otherwise.iter().next() {
            return Err(Incomplete::Crashed(binary.clone()));
        }
        let mut failures = Vec::new();
        let mut failing = BTreeSet::new();
        for run in &self.runs {
            let Some(totals) = run.totals else {
                return Err(Incomplete::NoResult(run.src.clone()));
            };
            let count = |want: Status| {
                u64::try_from(run.tests.iter().filter(|(_, s)| *s == want).count()).unwrap_or(0)
            };
            if count(Status::Ok) != totals.passed
                || count(Status::Failed) != totals.failed
                || count(Status::Ignored) != totals.ignored
                || totals.ok != (totals.failed == 0)
                || run.declared != Some(totals.passed + totals.failed + totals.ignored)
            {
                return Err(Incomplete::Unreconciled(run.src.clone()));
            }
            for (name, status) in &run.tests {
                if *status != Status::Failed {
                    continue;
                }
                if run.doc {
                    return Err(Incomplete::DocTest(name.clone()));
                }
                failures.push(Failure {
                    binary: run.binary.clone(),
                    src: run.src.clone(),
                    name: name.clone(),
                });
            }
            if totals.failed > 0 {
                failing.insert(run.binary.clone());
            }
        }
        // cargo's reports: one rerun hint per failing binary, and each
        // binary it says failed is one with named failures. (Binaries are
        // named by path; cargo may print them absolute or relative.)
        if self.rerun_hints != failing.len() {
            return Err(Incomplete::Error(format!(
                "{} `test failed` lines for {} failing test binaries",
                self.rerun_hints,
                failing.len()
            )));
        }
        for binary in &self.exited_101 {
            let named = failing.iter().any(|f| {
                !f.is_empty() && (binary.ends_with(f.as_str()) || f.ends_with(binary.as_str()))
            });
            if !named {
                return Err(Incomplete::Crashed(binary.clone()));
            }
        }
        Ok(failures)
    }

    /// Whether this is a passing run of exactly `name`: complete, no
    /// failure, `test <name> ... ok`, and one test passed in all.
    #[must_use]
    pub fn passed_only(&self, name: &str) -> bool {
        let Ok(failures) = self.failures() else {
            return false;
        };
        let passed: u64 = self
            .runs
            .iter()
            .filter_map(|run| run.totals.map(|t| t.passed))
            .sum();
        failures.is_empty()
            && passed == 1
            && self
                .runs
                .iter()
                .any(|run| run.tests.iter().any(|(n, s)| n == name && *s == Status::Ok))
    }
}

/// A test target, from `cargo metadata`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub package: String,
    /// `lib`, `bin` or `test` (others are never rerun).
    pub kind: String,
    pub name: String,
    pub src_path: PathBuf,
}

/// The test targets in `metadata` (`cargo metadata --no-deps` output):
/// libs, bins and integration tests of the workspace's packages.
#[must_use]
pub fn targets(metadata: &serde_json::Value) -> Vec<Target> {
    let mut out = Vec::new();
    for package in metadata["packages"].as_array().into_iter().flatten() {
        let Some(name) = package["name"].as_str() else {
            continue;
        };
        for target in package["targets"].as_array().into_iter().flatten() {
            let kinds: Vec<&str> = target["kind"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
                .collect();
            let kind = if kinds
                .iter()
                .any(|k| k.ends_with("lib") || *k == "proc-macro")
            {
                "lib"
            } else if kinds.contains(&"bin") {
                "bin"
            } else if kinds.contains(&"test") {
                "test"
            } else {
                continue;
            };
            let (Some(target_name), Some(src)) =
                (target["name"].as_str(), target["src_path"].as_str())
            else {
                continue;
            };
            out.push(Target {
                package: name.to_owned(),
                kind: kind.to_owned(),
                name: target_name.to_owned(),
                src_path: PathBuf::from(src),
            });
        }
    }
    out
}

/// The target a failure's binary was built from: its file stem is the
/// target name (`-` as `_`) and a hash, and the target's source path ends
/// with the `Running` line's source. Exactly one match, or none.
#[must_use]
pub fn target_of<'a>(failure: &Failure, targets: &'a [Target]) -> Option<&'a Target> {
    let stem = Path::new(&failure.binary).file_name()?.to_str()?;
    let (crate_name, hash) = stem.rsplit_once('-')?;
    if hash.is_empty() || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let src = Path::new(&failure.src);
    let mut matches = targets
        .iter()
        .filter(|t| t.name.replace('-', "_") == crate_name && t.src_path.ends_with(src));
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

/// cargo options before or after the subcommand that take a value.
const VALUED: &[&str] = &[
    "-p",
    "--package",
    "--exclude",
    "--bin",
    "--test",
    "--example",
    "--bench",
    "--features",
    "-F",
    "--target",
    "--target-dir",
    "--profile",
    "--manifest-path",
    "-j",
    "--jobs",
    "--config",
    "-Z",
    "--color",
    "--message-format",
    "-C",
    "--lockfile-path",
];

/// Package and target selection: removed for a rerun (with their value,
/// for the valued ones).
const SELECTION: &[&str] = &[
    "-p",
    "--package",
    "--workspace",
    "--all",
    "--exclude",
    "--lib",
    "--bins",
    "--bin",
    "--tests",
    "--test",
    "--examples",
    "--example",
    "--benches",
    "--bench",
    "--all-targets",
    "--doc",
];

/// libtest options that take a value.
const HARNESS_VALUED: &[&str] = &[
    "--test-threads",
    "--skip",
    "--format",
    "--color",
    "--logfile",
    "-Z",
    "--report-time",
    "--shuffle-seed",
];

/// The original `cargo` arguments (`args`, from the subcommand's
/// `+toolchain` and global options on) narrowed to one test: package and
/// target selection and test-name filters removed, `-p <pkg> --lib|--bin
/// <n>|--test <n>` added, and `--exact <name>` after `--`. `None` when the
/// subcommand isn't `test`, or the target kind can't be selected.
#[must_use]
pub fn narrow(args: &[OsString], target: &Target, name: &str) -> Option<Vec<OsString>> {
    let selector: Vec<OsString> = match target.kind.as_str() {
        "lib" => vec!["--lib".into()],
        "bin" => vec!["--bin".into(), target.name.clone().into()],
        "test" => vec!["--test".into(), target.name.clone().into()],
        _ => return None,
    };
    let split = args.iter().position(|a| a == "--");
    let (cargo_args, harness) = match split {
        Some(at) => (&args[..at], &args[at + 1..]),
        None => (args, &[][..]),
    };
    let mut out = Vec::new();
    let mut seen_test = false;
    let mut it = cargo_args.iter();
    while let Some(arg) = it.next() {
        let text = arg.to_string_lossy();
        let (flag, has_inline) = match text.split_once('=') {
            Some((flag, _)) if flag.starts_with('-') => (flag.to_owned(), true),
            _ => (text.clone().into_owned(), false),
        };
        // A cluster of short options (`-rpa` is `-r -p a`; `-rp=a`, `-Ffoo`,
        // `-j8`): the first valued one takes the rest as its value (an `=`
        // included), or the next argument. A `-p` in it is a package
        // selection: dropped, with its value, and the options before it
        // kept.
        if text.len() > 2 && text.starts_with('-') && !text.starts_with("--") {
            let body = &text[1..];
            // Options are looked for only before an `=` (after it, a value).
            let head = body.split('=').next().unwrap_or(body);
            if let Some(at) = head.find(|c: char| VALUED.contains(&format!("-{c}").as_str())) {
                let valued = &body[at..=at];
                if valued == "p" {
                    if at > 0 {
                        out.push(OsString::from(format!("-{}", &body[..at])));
                    }
                    if body.len() == at + 1 {
                        it.next();
                    }
                    continue;
                }
                out.push(arg.clone());
                if body.len() == at + 1
                    && let Some(value) = it.next()
                {
                    out.push(value.clone());
                }
                continue;
            }
        }
        if SELECTION.contains(&flag.as_str()) {
            if VALUED.contains(&flag.as_str()) && !has_inline {
                it.next();
            }
            continue;
        }
        if VALUED.contains(&flag.as_str()) {
            out.push(arg.clone());
            if !has_inline && let Some(value) = it.next() {
                out.push(value.clone());
            }
            continue;
        }
        if text.starts_with('-') || text.starts_with('+') {
            out.push(arg.clone());
            continue;
        }
        if !seen_test {
            if text != "test" && text != "t" {
                return None;
            }
            seen_test = true;
            out.push(arg.clone());
            continue;
        }
        // A positional after the subcommand: a test-name filter.
    }
    if !seen_test {
        return None;
    }
    out.push("-p".into());
    out.push(target.package.clone().into());
    out.extend(selector);
    out.push("--".into());
    let mut it = harness.iter();
    while let Some(arg) = it.next() {
        let text = arg.to_string_lossy();
        if text == "--exact" {
            continue;
        }
        let (flag, has_inline) = match text.split_once('=') {
            Some((flag, _)) if flag.starts_with('-') => (flag.to_owned(), true),
            _ => (text.clone().into_owned(), false),
        };
        if HARNESS_VALUED.contains(&flag.as_str()) {
            out.push(arg.clone());
            if !has_inline && let Some(value) = it.next() {
                out.push(value.clone());
            }
            continue;
        }
        if text.starts_with('-') {
            out.push(arg.clone());
        }
        // A positional harness argument: a test-name filter, dropped.
    }
    out.push("--exact".into());
    out.push(name.into());
    Some(out)
}

/// Whether `args` ran with `--no-fail-fast` (before `--`).
#[must_use]
pub fn no_fail_fast(args: &[OsString]) -> bool {
    args.iter()
        .take_while(|a| *a != "--")
        .any(|a| a == "--no-fail-fast")
}

/// Whether `stderr` shows the Kache daemon died mid-build.
#[must_use]
pub fn daemon_died(stderr_line: &str) -> bool {
    stderr_line.contains("daemon compilation did not complete")
}

/// One known flaky test's reruns, from `flake.rerun` events
/// (`ferric flakes`).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct Summary {
    pub package: String,
    pub name: String,
    /// Failures that were rerun.
    pub failures: u64,
    /// Of those, how many passed on a rerun.
    pub passed: u64,
    /// And how many failed every rerun.
    pub failed: u64,
    /// Reruns run in all.
    pub reruns: u64,
    /// The last one (ms since the Unix epoch).
    pub last_ms: u64,
}

/// The `flake.rerun` events in `events` (`events.jsonl` text) from
/// `since_ms` on, summarized per test, most failures first.
#[must_use]
pub fn summarize(events: &str, since_ms: u64) -> Vec<Summary> {
    let mut by_test: BTreeMap<(String, String), Summary> = BTreeMap::new();
    for line in events.lines() {
        let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if event["kind"].as_str() != Some("flake.rerun") {
            continue;
        }
        let ts = event["ts_ms"].as_u64().unwrap_or(0);
        let (Some(package), Some(name)) = (event["package"].as_str(), event["name"].as_str())
        else {
            continue;
        };
        if ts < since_ms {
            continue;
        }
        let entry = by_test
            .entry((package.to_owned(), name.to_owned()))
            .or_insert_with(|| Summary {
                package: package.to_owned(),
                name: name.to_owned(),
                ..Summary::default()
            });
        entry.failures += 1;
        if event["passed"].as_bool() == Some(true) {
            entry.passed += 1;
        } else {
            entry.failed += 1;
        }
        entry.reruns += event["attempts"].as_u64().unwrap_or(0);
        entry.last_ms = entry.last_ms.max(ts);
    }
    let mut out: Vec<Summary> = by_test.into_values().collect();
    out.sort_by(|a, b| {
        b.failures
            .cmp(&a.failures)
            .then_with(|| (&a.package, &a.name).cmp(&(&b.package, &b.name)))
    });
    out
}

/// An age such as `7d`, `12h`, `30m` or `90s`, in milliseconds.
///
/// # Errors
///
/// It isn't a whole number followed by `d`, `h`, `m` or `s`.
pub fn parse_age(text: &str) -> anyhow::Result<u64> {
    let text = text.trim();
    let (number, unit) = text.split_at(text.len().saturating_sub(1));
    let count: u64 = number
        .parse()
        .map_err(|_| anyhow::anyhow!("`{text}` isn't an age such as 7d, 12h, 30m or 90s"))?;
    let unit_ms = match unit {
        "d" => 86_400_000,
        "h" => 3_600_000,
        "m" => 60_000,
        "s" => 1_000,
        _ => anyhow::bail!("`{text}` isn't an age such as 7d, 12h, 30m or 90s"),
    };
    Ok(count.saturating_mul(unit_ms))
}
