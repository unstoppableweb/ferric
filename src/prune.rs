//! Pruning and trimming of the targets ferric manages (phase 05). See
//! `README.md`, "Pruning".
//!
//! - [`plan`] decides, for each registered target, whether it is managed
//!   (the predicate), what may be done to it (by its hint state) and which
//!   items that covers, with their allocated bytes. It writes nothing.

use std::ffi::OsStr;
#[cfg(any(test, debug_assertions))]
use std::fs::TryLockError;
use std::fs::{self, File, OpenOptions};
use std::io;
#[cfg(any(test, debug_assertions))]
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::Serialize;

use crate::config::Config;
use crate::hints::{Hints, State};
use crate::home::Home;
use crate::pace::{Limits, Pacer};
#[cfg(test)]
use crate::target::RemovalClaim;
use crate::target::{self, Entry, Pending};

/// Answers whether a process uses a path under `roots`: its executable, or
/// (with the flag) its cwd. `Some(why)`: in use, or can't tell.
pub type InUse<'a> = &'a dyn Fn(&[&Path], bool) -> io::Result<Option<String>>;

/// How many directory entries the deep `.git` walk reads before it gives
/// up (and the target counts as unmanaged).
const WALK_LIMIT: usize = 2_000_000;

/// Why a target is managed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Evidence {
    /// A complete, fresh hints answer lists its worktree in this state.
    Hints(State),
    /// Its worktree is under a configured `managed_roots` entry, and no
    /// complete fresh hints answer lists it.
    ManagedRoots,
}

/// What a plan does to a target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum Action {
    /// Delete the whole target.
    Delete,
    /// Trim the listed items.
    Trim,
    /// Nothing, and why.
    Nothing {
        /// The reason.
        reason: String,
    },
}

/// What an item is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemKind {
    /// A whole `incremental/` or `incremental.kache-auto/` directory.
    IncrementalDir,
    /// One aged entry of an incremental directory.
    Incremental,
    /// A `.dSYM` directory or `.dsym.tar` file.
    Dsym,
    /// One `<crate>-<hash>` dir of a cargo profile's `incremental/`: the
    /// only thing the incremental sweep deletes (see [`sweep_allowed`]).
    SweepEntry,
}

fn lossy_path<S: serde::Serializer>(path: &Path, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_str(&path.to_string_lossy())
}

/// The typed error for a removal request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeleteOff;

impl std::fmt::Display for DeleteOff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "Removal is turned off in this version. Remove a finished worktree or run `cargo clean` yourself.",
        )
    }
}

impl std::error::Error for DeleteOff {}

/// A path the incremental sweep saw and refused, and why (the dry run
/// prints them).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Refused {
    /// The path (written lossy: a name that isn't UTF-8 never fails the
    /// report).
    #[serde(serialize_with = "lossy_path")]
    pub path: PathBuf,
    /// Why it is not swept.
    pub reason: String,
}

/// One planned item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Item {
    /// Its path.
    pub path: PathBuf,
    /// What it is.
    pub kind: ItemKind,
    /// Its allocated bytes (`st_blocks × 512`, summed): an upper bound
    /// under APFS clones.
    pub bytes: u64,
    /// An incremental sweep candidate's file count (every entry under it
    /// that is not a dir, no link followed), for the reports.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files: Option<u64>,
    /// It is the identity of the entry that was measured (`bytes`).
    #[serde(skip)]
    ids: Option<(u64, u64)>,
    /// The allocated bytes of the largest file under it (a sweep candidate,
    /// from the descriptor walk): the planner checks it against a batch.
    #[serde(skip)]
    largest: u64,
}

impl Item {
    fn new(path: PathBuf, kind: ItemKind) -> Item {
        // One walk gives the bytes and the identity of the entry it
        // measured: the size is bound to that entry. A walk that fails
        // gives no identity (the item is never selected again).
        let measured = measure_any(&path, TREE_ESTIMATE, &mut |_| {}).ok();
        #[allow(unused_mut)]
        let mut bytes = measured.map_or(0, |m| m.bytes);
        // (Debug builds, the contract tests: a size that the planner's own
        // measure got wrong, as a swap during that measure would.)
        #[cfg(debug_assertions)]
        if kind == ItemKind::SweepEntry && crate::fault::active("main-bytes-inflate") {
            bytes = bytes.saturating_add(2 << 30);
        }
        Item {
            bytes,
            files: None,
            ids: measured.map(|m| m.ids),
            largest: 0,
            path,
            kind,
        }
    }

    /// A sweep candidate that was measured through descriptors: its
    /// identity is the identity of the dir that was measured.
    fn measured(path: PathBuf, measure: Measure) -> Item {
        Item {
            bytes: measure.bytes,
            files: Some(measure.files),
            ids: Some(measure.ids),
            largest: measure.largest,
            path,
            kind: ItemKind::SweepEntry,
        }
    }
}

/// Whether `path` is inside `t` through real directories only: every
/// directory from `t` down to `path`'s parent is a directory, not a
/// symlink, so a rename or delete of `path` can't reach outside `t`.
fn contained(t: &Path, path: &Path) -> bool {
    let Ok(rest) = path.strip_prefix(t) else {
        return false;
    };
    if rest.as_os_str().is_empty() {
        return false;
    }
    let mut dir = t.to_path_buf();
    if !is_real_dir(&dir) {
        return false;
    }
    let parts: Vec<_> = rest.components().collect();
    for part in &parts[..parts.len() - 1] {
        dir.push(part);
        if !is_real_dir(&dir) {
            return false;
        }
    }
    true
}

/// The plan for one registered target.
#[derive(Debug, Clone, Serialize)]
pub struct Plan {
    /// The registry id.
    pub id: String,
    /// `T`.
    pub target: PathBuf,
    /// `W`.
    pub worktree: PathBuf,
    /// Why it is managed, or why not (`unmanaged (<reason>)`).
    pub managed: Result<Evidence, String>,
    /// The action.
    pub action: Action,
    /// The items a trim covers (empty for a delete or nothing).
    pub items: Vec<Item>,
    /// Why the incremental sweep selected it (`idle` or `cap`, with the
    /// figures), when it did.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
    /// The incremental sweep: the paths it saw and refused.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub refused: Vec<Refused>,
    /// The bytes the action frees: an upper bound under APFS clones.
    pub bytes: u64,
    #[serde(skip)]
    seen: Seen,
}

impl Plan {
    /// The registry state the plan saw (`active`, `deleted`, ...).
    #[must_use]
    pub fn state(&self) -> &str {
        &self.seen.state
    }

    /// `T`'s descriptor-verified device and inode from the planner's managed check.
    #[must_use]
    pub fn managed_ids(&self) -> Option<(u64, u64)> {
        self.seen.managed_ids
    }
}

#[derive(Debug, Clone, Default)]
struct Seen {
    state: String,
    managed_ids: Option<(u64, u64)>,
}

/// What `ferric prune` was asked.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Only this target (an explicit `--target` never overrides a failed
    /// predicate).
    pub target: Option<PathBuf>,
    /// `--delete`: with `managed_roots` evidence only, a whole delete of
    /// the `--target`, if it is idle long enough.
    pub delete: bool,
    /// `--incremental` (the incremental sweep): plan only the
    /// allowlisted `incremental/<crate>-<hash>` dirs ([`sweep_allowed`]), of
    /// a target with no build for
    /// `[prune] incremental_idle_hours` or whose incremental dirs pass
    /// `incremental_cap_gib`. Never a whole delete, never another item.
    pub incremental: bool,
}

/// What [`apply`] or [`finish_leftovers`] did to one target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case", tag = "result")]
pub enum Outcome {
    /// Deleted (or trimmed) the planned bytes.
    Done {
        /// The bytes freed (an upper bound).
        bytes: u64,
    },
    /// Not touched this pass, and why (a busy lock, a failed revalidation).
    Skipped {
        /// The reason.
        reason: String,
    },
    /// The aside copy was in use: renamed back, nothing deleted.
    RenamedBack {
        /// Why it was in use.
        reason: String,
    },
    /// The aside copy was in use and `T` exists again: left for a person.
    Conflict {
        /// Where the aside copy is.
        aside: PathBuf,
    },
    /// Something failed. Nothing was deleted after the failure.
    Failed {
        /// What.
        error: String,
    },
    /// A trim was undone, and some copies stay aside (a held record, or no
    /// record that could be written), for a person. It reads as `failed`; an
    /// event carries only the fixed causes ([`Outcome::for_event`]).
    #[serde(rename = "failed")]
    Held {
        /// What, for the operator (stdout, the private report).
        error: String,
        /// How many copies have each fixed cause.
        causes: std::collections::BTreeMap<String, u64>,
    },
    /// Some items were deleted, and some failed (a trim, or its recovery).
    Partial {
        /// The bytes freed (an upper bound).
        bytes: u64,
        /// What failed.
        error: String,
    },
    /// Removal is turned off in this version (see [`DeleteOff`]).
    DeleteOff,
    /// The incremental sweep reached the day's cap (`crate::pace`): what
    /// is left stays aside under its record, and a pass on a later UTC
    /// day finishes it.
    Deferred {
        /// The bytes freed before the cap (an upper bound).
        bytes: u64,
        /// Why it stopped.
        reason: String,
    },
}

impl Outcome {
    /// The outcome as an event records it. An operator's detail (paths, system
    /// errors, clear steps) goes to stdout and the private report only: a held
    /// outcome keeps its fixed causes and a fixed text.
    #[must_use]
    pub fn for_event(&self) -> Outcome {
        match self {
            Outcome::Held { causes, .. } => Outcome::Held {
                error: "a trim was undone and some copies stay aside under a held record, for a \
                        person; recovery never removes them"
                    .to_owned(),
                causes: causes.clone(),
            },
            other => other.clone(),
        }
    }

    /// The bytes this outcome freed (an upper bound).
    #[must_use]
    pub fn freed(&self) -> u64 {
        match self {
            Outcome::Done { bytes }
            | Outcome::Partial { bytes, .. }
            | Outcome::Deferred { bytes, .. } => *bytes,
            _ => 0,
        }
    }
}

fn now_ms() -> u64 {
    crate::events::now_ms()
}

fn days_ago(days: u64) -> SystemTime {
    SystemTime::now()
        .checked_sub(Duration::from_secs(days.saturating_mul(86_400)))
        .unwrap_or(SystemTime::UNIX_EPOCH)
}

fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_dir())
}

/// `Some(why)` when a mount point is at or below `path`, or the mount
/// list can't be read (fail closed).
fn mount_reason(path: &Path) -> Option<String> {
    match crate::fsat::mount_at_or_below(path) {
        Ok(None) => None,
        Ok(Some(point)) => Some(format!("mount-point ({})", point.display())),
        Err(error) => Some(format!("the mount list can't be read: {error}")),
    }
}

fn exists_no_follow(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// The most bytes of a marker that are read.
const MARKER_LIMIT: u64 = 64 * 1024;

/// The text of the marker in the open target `dir` (`Ok(None)`: none), never
/// through a symlink, and at most [`MARKER_LIMIT`] bytes: more is an error.
fn read_marker_bounded(dir: &crate::fsat::Dir) -> io::Result<Option<String>> {
    use std::io::Read as _;
    let Some(file) = dir.open_existing(std::ffi::OsStr::new(target::MARKER), false)? else {
        return Ok(None);
    };
    let mut text = String::new();
    file.take(MARKER_LIMIT + 1).read_to_string(&mut text)?;
    if text.len() as u64 > MARKER_LIMIT {
        return Err(io::Error::other("the marker is too large"));
    }
    Ok(Some(text))
}

/// The managed predicate (see the phase file). `deep`: also walk `T` for a
/// `.git` anywhere (bounded, fails closed). Plans walk, outside any lock.
/// Apply only re-checks the cheap parts.
fn managed(
    entry: &Entry,
    cfg: &Config,
    hints: Option<&Hints>,
    deep: bool,
) -> Result<(Evidence, (u64, u64)), String> {
    let t = &entry.target;
    // 1. Registered (this entry). (The marker is read once, below, through
    //    the directory that was found owned.)
    if t.canonicalize().ok().as_ref() != Some(t) {
        return Err("not-canonical".to_owned());
    }
    // 2. W is a linked worktree by git's own metadata (not a main working
    //    tree, a submodule or a separate-git-dir clone, and not nested).
    let w = match entry.worktree.canonicalize() {
        Ok(w) if w == entry.worktree => w,
        _ => return Err("worktree-moved".to_owned()),
    };
    let (main, linked, _) = target::worktree_metadata(&w);
    if main {
        return Err("main-worktree".to_owned());
    }
    if !linked {
        return Err("not-a-linked-worktree".to_owned());
    }
    // 3. T is exactly canonical(W)/target, a directory this user owns. The
    //    incremental sweep too: a custom root (`CARGO_TARGET_DIR`) is never
    //    swept, so the sweep never reaches outside a real target root.
    if *t != w.join("target") {
        return Err("nonstandard-target".to_owned());
    }
    if !is_real_dir(t) {
        return Err("target-not-a-real-directory".to_owned());
    }
    let owned_target = || -> io::Result<_> {
        let worktree = crate::fsat::Dir::open(&w)?;
        let target = worktree.child_owned(std::ffi::OsStr::new("target"))?;
        let identities = (worktree.self_stat()?.ids, target.self_stat()?.ids);
        Ok((target, identities))
    };
    let (owned_dir, (worktree_ids, owned_ids)) =
        owned_target().map_err(|_| "target-not-an-owned-directory".to_owned())?;
    crate::fault::pause("prune.managed-owned");
    // 3a. The marker, and no source at its top: read through the directory
    //     that was found owned, the one the walk below goes through.
    match read_marker_bounded(&owned_dir) {
        Ok(Some(text)) => match serde_json::from_str::<target::Marker>(&text) {
            Ok(marker) if &marker.target == t => {}
            Ok(_) => return Err("marker-mismatch".to_owned()),
            Err(error) => return Err(format!("marker: {error}")),
        },
        Ok(None) => return Err("no-marker".to_owned()),
        Err(error) => return Err(format!("marker: {error}")),
    }
    for name in ["Cargo.toml", ".git"] {
        if !matches!(owned_dir.stat(std::ffi::OsStr::new(name)), Ok(None)) {
            return Err("source".to_owned());
        }
    }
    // 4. Protected roots win: neither W nor T under one, and none inside T.
    for root in &cfg.protected_roots {
        let root = root.canonicalize().unwrap_or_else(|_| root.clone());
        if w.starts_with(&root) || t.starts_with(&root) || root.starts_with(t) {
            return Err("protected".to_owned());
        }
    }
    // 5. Ownership evidence.
    let current = hints.filter(|h| h.complete && h.fresh(now_ms()));
    let evidence = if let Some(listed) = current.and_then(|answer| answer.find(&w))
        && listed.identity == worktree_ids
    {
        Evidence::Hints(listed.state)
    } else if cfg.managed_roots.iter().any(|root| {
        let root = root.canonicalize().unwrap_or_else(|_| root.clone());
        w.starts_with(&root)
    }) {
        if let Some(reason) = current.and_then(|answer| answer.fallback_veto(worktree_ids)) {
            return Err(reason.to_owned());
        }
        Evidence::ManagedRoots
    } else {
        return Err("no-ownership-evidence".to_owned());
    };
    if deep
        && entry.pending.is_none()
        && entry.state == "active"
        && !matches!(evidence, Evidence::Hints(State::Busy | State::Failed))
    {
        crate::fault::pause("prune.managed-walk");
        walk_dir_for_git(&owned_dir, t)?;
        // The mount list also finds bind mounts on the same device. It is
        // read last, so a mount that appeared during the walk is seen.
        if let Some(why) = mount_reason(t) {
            return Err(why);
        }
        // The walk went through the checked directory: the target is still
        // that directory.
        if owned_target().ok().map(|(_, ids)| ids) != Some((worktree_ids, owned_ids)) {
            return Err("target-changed-during-the-check".to_owned());
        }
    }
    Ok((evidence, owned_ids))
}

/// The most directories that the deep walk keeps open at once (its depth).
const WALK_DEPTH: usize = 160;

/// The walk's entry budget. (Debug builds, the contract tests:
/// `FERRIC_TEST_WALK_LIMIT` makes it small.)
fn walk_limit() -> usize {
    #[cfg(debug_assertions)]
    if let Some(limit) = std::env::var("FERRIC_TEST_WALK_LIMIT")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
    {
        return limit.min(WALK_LIMIT);
    }
    WALK_LIMIT
}

/// Fails if a `.git` exists anywhere under the open directory `root` (`shown`
/// is its path for messages): every directory below it is opened through its
/// parent's descriptor, never by path. Only the directories on the current path
/// stay open, and no more than [`WALK_DEPTH`] of them.
fn walk_dir_for_git(root: &crate::fsat::Dir, shown: &Path) -> Result<(), String> {
    struct Frame {
        dir: Option<crate::fsat::Dir>,
        names: std::vec::IntoIter<std::ffi::OsString>,
        path: PathBuf,
    }
    // `.git` looked up through the file system, in every directory: on a
    // case-insensitive volume this also finds `.GIT`. Only a clear "not
    // found" passes. Any other error fails closed. Then the entries: they
    // are charged to the shared budget when they are listed, all at once.
    fn enter(
        dir: &crate::fsat::Dir,
        path: &Path,
        listed: &mut usize,
        limit: usize,
    ) -> Result<Vec<std::ffi::OsString>, String> {
        let lookup = if crate::fault::active("git-lookup-error") {
            Err(io::Error::other("injected lookup error"))
        } else {
            dir.stat(std::ffi::OsStr::new(".git"))
        };
        match lookup {
            Ok(Some(_)) => return Err("source".to_owned()),
            Ok(None) => {}
            Err(e) => return Err(format!("walk {}: {e}", path.display())),
        }
        let mut names = Vec::new();
        let (_, over) = dir
            .visit_limited(limit.saturating_sub(*listed) as u64, &mut |name, _| {
                names.push(name.to_owned());
                Ok(())
            })
            .map_err(|e| format!("walk {}: {e}", path.display()))?;
        *listed += names.len();
        if over || *listed > limit || crate::fault::active("walk-too-large") {
            return Err("walk-too-large".to_owned());
        }
        Ok(names)
    }
    let dev = root
        .self_stat()
        .map_err(|e| format!("walk {}: {e}", shown.display()))?
        .ids
        .0;
    let limit = walk_limit();
    let mut listed = 0usize;
    let mut stack = vec![Frame {
        dir: None,
        names: enter(root, shown, &mut listed, limit)?.into_iter(),
        path: shown.to_path_buf(),
    }];
    let mut depth = 1usize;
    while let Some(frame) = stack.last_mut() {
        let Some(name) = frame.names.next() else {
            stack.pop();
            depth -= 1;
            continue;
        };
        let dir = frame.dir.as_ref().unwrap_or(root);
        let child_path = frame.path.join(&name);
        let st = dir
            .stat(&name)
            .map_err(|e| format!("walk {}: {e}", child_path.display()))?
            .ok_or_else(|| format!("walk {}: it vanished", child_path.display()))?;
        // Another file system (a disk image, a share) inside T.
        if st.ids.0 != dev {
            return Err("mount-point".to_owned());
        }
        if st.is_dir && !st.is_link {
            // Fails closed before the next descriptor is opened.
            if depth >= WALK_DEPTH {
                return Err("walk-too-deep".to_owned());
            }
            let child = dir
                .child(&name)
                .map_err(|e| format!("walk {}: {e}", child_path.display()))?;
            if child.self_stat().map(|s| s.ids).ok() != Some(st.ids) {
                return Err(format!("walk {}: it changed", child_path.display()));
            }
            let names = enter(&child, &child_path, &mut listed, limit)?.into_iter();
            depth += 1;
            stack.push(Frame {
                dir: Some(child),
                names,
                path: child_path,
            });
        }
    }
    Ok(())
}

/// Whether a ferric target marker is in a dir strictly between `t` and
/// `path` (another target root on the way down). The dirs are opened from `t`
/// one component at a time through descriptors (no link), each is listed (the
/// listing counts against `work`), and each is checked to be still at its name
/// after the read. It fails closed: a path that is not below `t` (`t` itself,
/// a `..`, a `.`), a dir that can't be opened or listed, one that changed
/// during the read, and a listing past the limit, all count as a marker. A dir
/// that was listed clean earlier in the pass (`clean`) is not listed again.
fn marker_between(t: &Path, path: &Path, work: &mut Work, clean: &mut Vec<PathBuf>) -> bool {
    let Ok(rest) = path.strip_prefix(t) else {
        return true;
    };
    let mut names: Vec<&std::ffi::OsStr> = Vec::new();
    for part in rest.components() {
        match part {
            std::path::Component::Normal(name) => names.push(name),
            _ => return true,
        }
    }
    // `Path` skips a `.` and a doubled or trailing slash when it splits a
    // path: the path must be spelled exactly as `t` and its names.
    let mut rebuilt = t.to_path_buf();
    rebuilt.extend(&names);
    if rebuilt.as_os_str() != path.as_os_str() {
        return true;
    }
    // The leaf is the candidate: at least one name, and the dirs above it.
    let Some((_, ancestors)) = names.split_last() else {
        return true;
    };
    let Ok(mut parent) = crate::fsat::Dir::open(t) else {
        return true;
    };
    let mut dir_path = t.to_path_buf();
    for name in ancestors {
        dir_path.push(name);
        let Ok(Some(st)) = parent.stat(name) else {
            return true;
        };
        if !st.is_dir || st.is_link {
            return true;
        }
        let Ok(dir) = parent.child(name) else {
            return true;
        };
        if dir.self_stat().map(|s| s.ids).ok() != Some(st.ids) {
            return true;
        }
        if !clean.contains(&dir_path) {
            let Ok(entries) = work.list(&dir) else {
                return true;
            };
            if entries.iter().any(|(entry, _)| is_marker_name(entry)) {
                return true;
            }
            // Still the same dir at its name after the read.
            if !matches!(parent.stat(name), Ok(Some(now)) if now.ids == st.ids && now.mtime == st.mtime)
            {
                return true;
            }
            clean.push(dir_path.clone());
        }
        parent = dir;
    }
    false
}

/// [`marker_between`], for the contract tests.
#[cfg(debug_assertions)]
#[doc(hidden)]
#[must_use]
pub fn walk_marker_between(t: &Path, path: &Path) -> bool {
    marker_between(t, path, &mut Work::new(0), &mut Vec::new())
}

/// The deepest dir level a candidate's measure descends to (one descriptor
/// per level).
const MEASURE_DEPTH: usize = 32;

/// The entries one target's walks have read so far, against a limit: the
/// listing itself stops at the limit (a dir is never read whole first). One
/// `Work` is shared by every walk of a target under the locks.
#[derive(Debug)]
struct Work {
    used: u64,
    /// The most entries (0: no limit).
    max: u64,
    /// Once a listing went over the limit, every later listing fails.
    exhausted: bool,
    /// Entries kept back for a later check: the walks and listings in between
    /// stop that many short of the limit (see [`Work::reserve`]).
    reserved: u64,
}

impl Work {
    fn new(max: u64) -> Work {
        Work {
            used: 0,
            max,
            exhausted: false,
            reserved: 0,
        }
    }

    #[cfg(test)]
    /// Keeps `n` entries back for a later check. `false` when they don't fit
    /// inside the limit now. Until [`Work::release`], every other count stops
    /// `n` short of the limit. A lock check sized from the first scan fits
    /// if the scanned tree is unchanged. A larger tree can cost more.
    fn reserve(&mut self, n: u64) -> bool {
        if self.max != 0 && self.used.saturating_add(self.reserved).saturating_add(n) > self.max {
            return false;
        }
        self.reserved = self.reserved.saturating_add(n);
        true
    }

    #[cfg(test)]
    /// Gives the kept back entries to the later check that they were for.
    fn release(&mut self) {
        self.reserved = 0;
    }

    fn over(&self) -> bool {
        self.max != 0 && self.used.saturating_add(self.reserved) > self.max
    }

    #[cfg(any(test, debug_assertions))]
    /// `n` more entries of work, counted (a lock that is probed counts as
    /// one). An error past the limit, and from then on.
    fn charge(&mut self, n: u64) -> io::Result<()> {
        if self.exhausted {
            return Err(io::Error::other(format!("more than {} entries", self.max)));
        }
        self.used += n;
        if self.over() {
            self.exhausted = true;
            return Err(io::Error::other(format!("more than {} entries", self.max)));
        }
        Ok(())
    }

    /// The entries of `dir`, counted. An error past the limit.
    fn list(&mut self, dir: &crate::fsat::Dir) -> io::Result<Vec<(std::ffi::OsString, u64)>> {
        let mut names = Vec::new();
        self.visit_entries(dir, false, &mut |name, ino| {
            names.push((name.to_owned(), ino));
            Ok(())
        })?;
        Ok(names)
    }

    #[cfg(any(test, debug_assertions))]
    /// [`Work::list`], without keeping the names: `visit` gets each entry as
    /// it is read (a wide dir is never held in memory). The same limit, and
    /// the same sticky error past it.
    fn visit(
        &mut self,
        dir: &crate::fsat::Dir,
        visit: &mut dyn FnMut(&std::ffi::OsStr) -> io::Result<()>,
    ) -> io::Result<()> {
        self.visit_checked(dir, false, visit)
    }

    #[cfg(any(test, debug_assertions))]
    /// [`Work::visit`]. `fail_read`: debug builds only (the contract tests),
    /// the read fails after the first entry, as a real read error would.
    fn visit_checked(
        &mut self,
        dir: &crate::fsat::Dir,
        fail_read: bool,
        visit: &mut dyn FnMut(&std::ffi::OsStr) -> io::Result<()>,
    ) -> io::Result<()> {
        self.visit_entries(dir, fail_read, &mut |name, _| visit(name))
    }

    fn visit_entries(
        &mut self,
        dir: &crate::fsat::Dir,
        fail_read: bool,
        visit: &mut dyn FnMut(&std::ffi::OsStr, u64) -> io::Result<()>,
    ) -> io::Result<()> {
        if self.exhausted {
            return Err(io::Error::other(format!("more than {} entries", self.max)));
        }
        dir.visit_with(u64::MAX, fail_read, &mut |name, ino| {
            self.used += 1;
            if self.over() {
                self.exhausted = true;
                return Err(io::Error::other(format!("more than {} entries", self.max)));
            }
            visit(name, ino)
        })?;
        Ok(())
    }

    fn visit_nested(
        &mut self,
        dir: &crate::fsat::Dir,
        visit: &mut dyn FnMut(&mut Work, &OsStr, u64) -> io::Result<()>,
    ) -> io::Result<()> {
        let max = self.max;
        if self.exhausted {
            return Err(io::Error::other(format!("more than {max} entries")));
        }
        dir.visit_limited(u64::MAX, &mut |name, ino| {
            if max != 0 && self.used.saturating_add(self.reserved) >= max {
                self.exhausted = true;
                return Err(io::Error::other(format!("more than {max} entries")));
            }
            self.used += 1;
            visit(self, name, ino)
        })?;
        Ok(())
    }
}

/// What one candidate holds, measured through directory descriptors
///.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Measure {
    /// Device and inode of the dir that was measured.
    pub ids: (u64, u64),
    /// Allocated bytes (`st_blocks × 512`, summed; an upper bound under APFS
    /// clones).
    pub bytes: u64,
    /// The entries that are not dirs (a link counts as one).
    pub files: u64,
    /// The allocated bytes of the largest file.
    pub largest: u64,
    /// The newest modification time of the dir and everything under it.
    pub newest: SystemTime,
    /// A ferric target marker is somewhere under it (a name, without case).
    pub marker: bool,
    /// A lenient walk skipped an entry or a subtree: the figures are a lower
    /// bound.
    pub skipped: bool,
}

/// Why a measure failed, and where: the exact path (nested ones included)
/// and the cause.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MeasureFailure {
    /// Where.
    pub(crate) path: PathBuf,
    /// Why.
    pub(crate) reason: String,
}

fn failed<T>(path: &Path, reason: impl Into<String>) -> Result<T, MeasureFailure> {
    Err(MeasureFailure {
        path: path.to_path_buf(),
        reason: reason.into(),
    })
}

/// How a walk behaves.
#[derive(Debug, Clone, Copy)]
struct Opts {
    /// The deepest dir level it descends to (one descriptor per level).
    max_depth: usize,
    /// An estimate: an entry that vanished, was replaced, or can't be read
    /// (or a subtree that is too deep) is skipped, never followed. Else any
    /// of those fails the walk.
    lenient: bool,
    /// The contract tests' fault points of the sweep walk are on.
    faults: bool,
    /// The most entries one walk reads (0: no limit): a walk under the locks
    /// fails closed past it, so it can't hold them for long.
    max_entries: u64,
}

/// The sweep walk's candidates: strict, 32 levels, with the fault points.
const SWEEP_WALK: Opts = Opts {
    max_depth: MEASURE_DEPTH,
    lenient: false,
    faults: true,
    max_entries: WALK_LIMIT as u64,
};

/// The estimate of [`allocated`] and of an item's size: lenient, 128 levels.
const TREE_ESTIMATE: Opts = Opts {
    max_depth: TREE_DEPTH,
    lenient: true,
    faults: false,
    max_entries: 0,
};

/// The strict walk of [`newest_ids`], [`largest_file`] and the locked checks.
const TREE_STRICT: Opts = Opts {
    max_depth: TREE_DEPTH,
    lenient: false,
    faults: false,
    max_entries: WALK_LIMIT as u64,
};

/// The deepest level of the other walks ([`allocated`], [`newest_ids`],
/// [`largest_file`], [`holds_marker`]).
const TREE_DEPTH: usize = 128;

/// Measures the dir `name` of `parent` (at `path`), whose stat `st` the caller
/// already read (and, for an entry below the top, checked against its
/// listing), without following a link: each dir is opened through its
/// parent's descriptor, and the descriptor's identity is checked against
/// `st`; the recursion passes down the stat it checked, never a second one
/// by name. It fails, with the exact path and cause, when a part is not a
/// dir, is replaced or vanishes, can't be opened, listed or read, or the tree
/// is deeper than `opts.max_depth` (a lenient walk skips such an entry). `hook`
/// runs after each dir's listing (`"listed"`), after the read of each file
/// (`"file:<name>"`), after the check of each dir entry (`"checked:<name>"`),
/// and after a dir's entries were all walked (`"scanned"`): a test hook.
#[allow(
    clippy::too_many_arguments,
    reason = "one recursive walk: the parent, the entry, its stat and path, the depth, the policy, the entry count and the test hook"
)]
fn measure_stat(
    parent: &crate::fsat::Dir,
    name: &std::ffi::OsStr,
    st: crate::fsat::Stat,
    path: &Path,
    depth: usize,
    opts: Opts,
    work: &mut Work,
    hook: &mut dyn FnMut(&str),
) -> Result<Measure, MeasureFailure> {
    if !st.is_dir {
        return Ok(Measure {
            ids: st.ids,
            bytes: st.bytes,
            files: 1,
            largest: st.bytes,
            newest: st.mtime,
            marker: false,
            skipped: false,
        });
    }
    if depth >= opts.max_depth {
        return failed(path, format!("deeper than {} levels", opts.max_depth));
    }
    if opts.faults
        && let Err(e) = walk_fault(if depth == 0 {
            "sweep-candidate-open"
        } else {
            "sweep-measure-open"
        })
    {
        return failed(path, format!("could not be opened: {e}"));
    }
    let dir = match parent.child(name) {
        Ok(dir) => dir,
        Err(e) => return failed(path, format!("could not be opened: {e}")),
    };
    match dir.self_stat() {
        Ok(own) if own.ids == st.ids => {}
        Ok(_) => {
            return failed(
                path,
                "changed while it was measured (the opened dir is not the checked one)",
            );
        }
        Err(e) => return failed(path, format!("could not be read: {e}")),
    }
    if opts.faults
        && depth >= 1
        && let Err(e) = walk_fault("sweep-measure-list")
    {
        return failed(path, format!("could not be listed: {e}"));
    }
    let entries = match work.list(&dir) {
        Ok(entries) => entries,
        Err(e) => return failed(path, format!("could not be listed: {e}")),
    };
    hook("listed");
    let mut total = Measure {
        ids: st.ids,
        bytes: st.bytes,
        files: 0,
        largest: 0,
        newest: st.mtime,
        marker: false,
        skipped: false,
    };
    // The entries that are not dirs, as they were read: a strict walk reads
    // them again at the end (a write after the read is a change seen).
    let mut files: Vec<(std::ffi::OsString, crate::fsat::Stat)> = Vec::new();
    for (child, ino) in &entries {
        let child_path = path.join(child);
        if is_marker_name(child) {
            total.marker = true;
        }
        // A failure at this entry: skipped by an estimate, else it fails the
        // walk with its path and cause.
        macro_rules! bad {
            ($reason:expr) => {{
                if opts.lenient {
                    total.skipped = true;
                    continue;
                }
                return failed(&child_path, $reason);
            }};
        }
        if opts.faults
            && depth >= 1
            && let Err(e) = walk_fault("sweep-measure-stat")
        {
            bad!(format!("could not be read: {e}"));
        }
        // Simulate an incomplete measurement in debug tests.
        if opts.lenient && depth >= 1 && crate::fault::active("measure-skip-child") {
            bad!("could not be read: injected measure-skip-child failure");
        }
        let seen = match dir.stat(child) {
            Ok(Some(seen)) => seen,
            Ok(None) => bad!("vanished while it was measured"),
            Err(e) => bad!(format!("could not be read: {e}")),
        };
        if *ino != 0 && *ino != seen.ids.1 {
            bad!("replaced while it was measured (its inode is not the listed one)");
        }
        if seen.is_dir {
            hook(&format!("checked:{}", child.to_string_lossy()));
        }
        if !seen.is_dir && !opts.lenient {
            files.push((child.clone(), seen));
            hook(&format!("file:{}", child.to_string_lossy()));
        }
        let sub = match measure_stat(&dir, child, seen, &child_path, depth + 1, opts, work, hook) {
            Ok(sub) => sub,
            Err(_) if opts.lenient => {
                total.skipped = true;
                continue;
            }
            Err(failure) => return Err(failure),
        };
        total.skipped |= sub.skipped;
        total.bytes = total.bytes.saturating_add(sub.bytes);
        total.files = total.files.saturating_add(sub.files);
        total.largest = total.largest.max(sub.largest);
        total.newest = total.newest.max(sub.newest);
        total.marker |= sub.marker;
    }
    hook("scanned");
    // A strict walk reads each file again: one that changed (its time, size
    // or identity) while the walk was under way fails the walk.
    for (child, before) in &files {
        match dir.stat(child) {
            Ok(Some(now)) if now == *before => {}
            Ok(_) => return failed(&path.join(child), "changed while it was measured"),
            Err(e) => return failed(&path.join(child), format!("could not be read: {e}")),
        }
    }
    // The dir is still the one that was opened, and (in a strict walk) its
    // own time has not changed: an entry was not added or removed under the
    // walk. If not, what was counted is the bytes of a dir that is gone or
    // changed: a failure (an estimate drops this subtree, and its parent
    // skips it).
    match parent.stat(name) {
        Ok(Some(now))
            if now.ids == st.ids
                && (opts.lenient || (now.mtime == st.mtime && now.bytes == st.bytes)) =>
        {
            Ok(total)
        }
        Ok(_) => failed(path, "changed or vanished while it was measured"),
        Err(e) => failed(path, format!("could not be read: {e}")),
    }
}

/// The measure of the dir `path` (see [`measure_stat`]): its parent is
/// opened from `/` one component at a time, never through a link, and `path`
/// is stat'd once there.
#[cfg_attr(not(debug_assertions), allow(dead_code))]
fn measure_path(path: &Path, hook: &mut dyn FnMut(&str)) -> Result<Measure, MeasureFailure> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return failed(path, "has no parent");
    };
    let parent = match crate::fsat::Dir::open(parent) {
        Ok(dir) => dir,
        Err(e) => return failed(parent, format!("could not be opened: {e}")),
    };
    match parent.stat(name) {
        Ok(Some(st)) if st.is_dir && !st.is_link => measure_stat(
            &parent,
            name,
            st,
            path,
            0,
            SWEEP_WALK,
            &mut Work::new(SWEEP_WALK.max_entries),
            hook,
        ),
        Ok(Some(_)) => failed(path, "is not a real dir"),
        Ok(None) => failed(path, "does not exist"),
        Err(e) => failed(path, format!("could not be read: {e}")),
    }
}

/// A strict walk's root that is not a dir was read once: read it again, and
/// fail if it changed (its time, size, blocks or identity). A dir root is
/// checked by the walk itself. `point` is a debug pause point (a test changes
/// the file there).
fn recheck_root(
    parent: &crate::fsat::Dir,
    name: &std::ffi::OsStr,
    st: crate::fsat::Stat,
    path: &Path,
    point: &str,
) -> Result<(), MeasureFailure> {
    if st.is_dir {
        return Ok(());
    }
    crate::fault::pause(point);
    match parent.stat(name) {
        Ok(Some(now)) if now == st => Ok(()),
        Ok(_) => failed(path, "changed while it was measured"),
        Err(e) => failed(path, format!("could not be read: {e}")),
    }
}

/// Whether `parent` (opened earlier) is still what the path `at` names now:
/// `at` is opened again from `/`, one component at a time, never through a
/// link, and its identity is compared with the descriptor's. `false` when it
/// changed or the comparison failed: whatever was learned through the old
/// descriptor may be about a tree that was moved away.
fn parent_still(at: &Path, parent: &crate::fsat::Dir) -> bool {
    let (Ok(again), Ok(own)) = (crate::fsat::Dir::open(at), parent.self_stat()) else {
        return false;
    };
    again.self_stat().map(|s| s.ids).ok() == Some(own.ids)
}

/// The measure of whatever `path` is, through directory descriptors from `/`
/// down (no link followed, none on the way): a file or a link is itself
/// (its own blocks and time), a dir is its whole tree. `Err` when `path` is
/// missing, or (in a strict walk) when anything changes or can't be read.
fn measure_any(
    path: &Path,
    opts: Opts,
    hook: &mut dyn FnMut(&str),
) -> Result<Measure, MeasureFailure> {
    let (Some(parent_path), Some(name)) = (path.parent(), path.file_name()) else {
        return failed(path, "has no parent");
    };
    let parent = match crate::fsat::Dir::open(parent_path) {
        Ok(dir) => dir,
        Err(e) => return failed(parent_path, format!("could not be opened: {e}")),
    };
    let (st, measure) = match parent.stat(name) {
        Ok(Some(st)) => (
            st,
            measure_stat(
                &parent,
                name,
                st,
                path,
                0,
                opts,
                &mut Work::new(opts.max_entries),
                hook,
            )?,
        ),
        Ok(None) => return failed(path, "does not exist"),
        Err(e) => return failed(path, format!("could not be read: {e}")),
    };
    if !opts.lenient {
        hook("root-file");
        recheck_root(&parent, name, st, path, "walk.root-recheck")?;
    }
    hook("after-scan");
    // The parent is still the one that was opened: else what was measured
    // may be a tree that was moved away.
    if !parent_still(parent_path, &parent) {
        return failed(parent_path, "changed while its entry was measured");
    }
    Ok(measure)
}

/// The allocated bytes at or under `path` (an upper bound under APFS
/// clones), by an estimate that never follows a link and skips what vanished
/// or changed: 0 when `path` is missing or can't be opened.
fn allocated(path: &Path) -> u64 {
    measure_any(path, TREE_ESTIMATE, &mut |_| {}).map_or(0, |m| m.bytes)
}

/// The newest modification time at or under `path`, and the identity of the
/// entry that was walked, through directory descriptors (no link followed).
/// `None` when anything changes, can't be read or is too deep: such an item
/// is never "aged" (no time stands in for it, whatever the cutoff is).
fn newest_ids(path: &Path, fault: &str) -> Option<(SystemTime, (u64, u64))> {
    let m = measure_any(path, TREE_STRICT, &mut |_| {}).ok()?;
    #[allow(unused_mut)]
    let mut ids = m.ids;
    // (Debug builds, the contract tests: the walk saw another entry.)
    #[cfg(debug_assertions)]
    if crate::fault::active(fault) {
        ids.1 ^= 1;
    }
    #[cfg(not(debug_assertions))]
    let _ = fault;
    Some((m.newest, ids))
}

/// The allocated bytes of the largest file at or under `path` and the
/// identity of the entry that was walked, through
/// directory descriptors (no link followed). `Err`, with the failing path and
/// cause, when anything changes, can't be read or is too deep: the caller
/// leaves the target alone, as it does for an oversized file.
fn largest_file(path: &Path) -> Result<(u64, (u64, u64)), MeasureFailure> {
    let m = measure_any(path, TREE_STRICT, &mut |_| {})?;
    #[allow(unused_mut)]
    let mut ids = m.ids;
    // (Debug builds, the contract tests: the walk saw another entry.)
    #[cfg(debug_assertions)]
    if crate::fault::active("largest-ids-swap") {
        ids.1 ^= 1;
    }
    Ok((m.largest, ids))
}

/// The entries under the dir `path` that are not dirs; 0 when `path` is not a
/// real dir or [`measure_path`] fails.
#[cfg(debug_assertions)]
#[must_use]
pub fn file_count(path: &Path) -> u64 {
    measure_path(path, &mut |_| {}).map_or(0, |m| m.files)
}

/// [`file_count`], with `hook` run at each stage (see [`measure_stat`]): a
/// test makes a change there.
#[cfg(debug_assertions)]
#[doc(hidden)]
#[must_use]
pub fn file_count_with(path: &Path, hook: &mut dyn FnMut(&str)) -> u64 {
    measure_path(path, hook).map_or(0, |m| m.files)
}

/// [`allocated`], for the contract tests.
#[cfg(debug_assertions)]
#[doc(hidden)]
#[must_use]
pub fn walk_allocated(path: &Path) -> u64 {
    allocated(path)
}

/// [`newest_ids`] (the time only), for the contract tests.
#[cfg(debug_assertions)]
#[doc(hidden)]
#[must_use]
pub fn walk_newest(path: &Path) -> Option<SystemTime> {
    newest_ids(path, "none").map(|(when, _)| when)
}

/// [`largest_file`], for the contract tests: the failing path and cause.
///
/// # Errors
///
/// The walk changed, couldn't read a part, or was too deep.
#[cfg(debug_assertions)]
#[doc(hidden)]
pub fn walk_largest(path: &Path) -> Result<u64, (PathBuf, String)> {
    largest_file(path)
        .map(|(bytes, _)| bytes)
        .map_err(|failure| (failure.path, failure.reason))
}

/// [`holds_marker`] with no expectation, for the contract tests.
#[cfg(debug_assertions)]
#[doc(hidden)]
#[must_use]
pub fn walk_holds_marker(path: &Path) -> bool {
    holds_marker(path, None, &mut Work::new(0))
}

/// [`holds_marker`], for the contract tests, with `expected` and `hook` run at
/// each stage: `"listed"` after a dir's listing, `"after-child:<name>"` after
/// a child dir's walk, `"after-root"` after the whole scan, and
/// `"before-lookup"` and `"after-lookup"` around the root's own lookup: a test
/// makes a change there.
#[cfg(debug_assertions)]
#[doc(hidden)]
#[must_use]
pub fn walk_holds_marker_with(
    path: &Path,
    expected: Option<(u64, u64)>,
    hook: &mut dyn FnMut(&str),
) -> bool {
    holds_marker_hooked(path, expected, &mut Work::new(0), hook)
}

/// Whether [`holds_marker`] says "held" for `path` only because of a work
/// limit of `limit` entries, for the contract tests (the tree has no marker).
#[cfg(debug_assertions)]
#[doc(hidden)]
#[must_use]
pub fn walk_marker_walk_over_limit(path: &Path, limit: u64) -> bool {
    holds_marker(path, None, &mut Work::new(limit))
}

/// How many dirs [`marker_between`] lists for `path` when it runs twice for
/// the same ancestors with one `clean` list (the second run lists none), for
/// the contract tests.
#[cfg(debug_assertions)]
#[doc(hidden)]
#[must_use]
pub fn walk_marker_between_listings(t: &Path, path: &Path) -> u64 {
    let mut work = Work::new(0);
    let mut clean = Vec::new();
    let _ = marker_between(t, path, &mut work, &mut clean);
    let first = work.used;
    let _ = marker_between(t, path, &mut work, &mut clean);
    // The second run added nothing: the ancestors were listed once.
    assert_eq!(work.used, first, "an ancestor was listed again");
    first
}

/// A work counter of `limit` entries over `big` (more entries than the limit)
/// and then over `empty` (no entry): whether each listing was refused, for the
/// contract tests. Exhaustion is sticky: the empty dir is refused too.
#[cfg(debug_assertions)]
#[doc(hidden)]
#[must_use]
pub fn walk_work_sticky(big: &Path, empty: &Path, limit: u64) -> (bool, bool) {
    let mut work = Work::new(limit);
    let list = |work: &mut Work, p: &Path| {
        crate::fsat::Dir::open(p)
            .and_then(|d| work.list(&d))
            .is_err()
    };
    let first = list(&mut work, big);
    let second = list(&mut work, empty);
    (first, second)
}

/// [`sweep_allowed_charged`] with a `limit` of entries, for the contract
/// tests (the names are read through descriptors and charged).
#[cfg(debug_assertions)]
#[doc(hidden)]
#[must_use]
pub fn walk_sweep_allowed_charged(t: &Path, path: &Path, limit: u64) -> bool {
    sweep_allowed_charged(
        t,
        path,
        &mut Work::new(limit),
        &mut NameCache::for_paths(t, std::iter::once(path)),
    )
}

/// [`walk_sweep_allowed_charged`], and how many names the cache kept: for the
/// contract tests (a wide dir keeps only the names the checks look for).
#[cfg(debug_assertions)]
#[doc(hidden)]
#[must_use]
pub fn walk_sweep_allowed_kept(t: &Path, paths: &[PathBuf], limit: u64) -> (bool, usize) {
    let mut names = NameCache::for_paths(t, paths.iter().map(PathBuf::as_path));
    let mut work = Work::new(limit);
    let allowed = paths
        .iter()
        .all(|path| sweep_allowed_charged(t, path, &mut work, &mut names));
    (allowed, names.kept())
}

/// [`cargo_lock_held_charged`] with a `limit` of entries, for the contract
/// tests: `Err` is the reason.
///
/// # Errors
///
/// A dir can't be read, or the limit is passed.
#[cfg(debug_assertions)]
#[doc(hidden)]
pub fn walk_cargo_lock_held(root: &Path, limit: u64) -> io::Result<bool> {
    let Some(held) =
        cargo_lock_held_charged(&crate::fsat::Dir::open(root)?, &mut Work::new(limit))?
    else {
        return Ok(true);
    };
    drop(held.locks);
    Ok(false)
}

/// Whether Cargo holds a `.cargo-lock` under `root`, probed one by one with
/// no cap on how many there are, for the contract tests of the recovery
/// probe.
///
/// # Errors
///
/// The scan can't finish.
#[cfg(debug_assertions)]
#[doc(hidden)]
pub fn probe_cargo_locks(root: &Path, limit: u64) -> io::Result<bool> {
    cargo_lock_probe(&crate::fsat::Dir::open(root)?, &mut Work::new(limit))
}

/// A strict walk of `path` that fails closed past `limit` entries, for the
/// contract tests.
#[cfg(debug_assertions)]
#[doc(hidden)]
#[must_use]
pub fn walk_with_entry_limit(path: &Path, limit: u64) -> Option<(u64, u64, SystemTime)> {
    let opts = Opts {
        max_entries: limit,
        ..TREE_STRICT
    };
    measure_any(path, opts, &mut |_| {})
        .ok()
        .map(|m| (m.bytes, m.largest, m.newest))
}

/// The bytes, the largest file and the newest time of `path` from one walk
/// (strict, or `lenient` as an estimate), with `hook` run at each stage (see
/// [`measure_stat`]): a test makes a change there. `None` when the walk fails.
#[cfg(debug_assertions)]
#[doc(hidden)]
#[must_use]
pub fn walk_with_hook(
    path: &Path,
    lenient: bool,
    hook: &mut dyn FnMut(&str),
) -> Option<(u64, u64, SystemTime)> {
    let opts = if lenient { TREE_ESTIMATE } else { TREE_STRICT };
    measure_any(path, opts, hook)
        .ok()
        .map(|m| (m.bytes, m.largest, m.newest))
}

/// Whether `name` is the ferric target marker's name, as the marker reader
/// treats it on a case-insensitive volume: compared without case, so
/// `.FERRIC-TARGET.JSON` is one too.
fn is_marker_name(name: &std::ffi::OsStr) -> bool {
    use std::os::unix::ffi::OsStrExt as _;
    name.as_bytes()
        .eq_ignore_ascii_case(target::MARKER.as_bytes())
}

/// Whether a ferric target marker is under the dir `path` (never through a
/// symlink), through directory descriptors. `expected`: the identity of the
/// candidate the caller planned: a candidate that is missing, or is not that
/// entry, counts as holding a marker. It fails closed: a dir that can't be
/// read, is too deep, or that changes (its time), a listed entry that
/// vanished or is not the listed inode, a child that is not at its name after
/// its walk, a root that is not at its name after the scan, and a parent that
/// is not the same dir when it is opened again, all count as holding a
/// marker. With no expectation, a path that is missing or not a dir holds
/// none, if its parent is still the one that was opened.
fn holds_marker(path: &Path, expected: Option<(u64, u64)>, work: &mut Work) -> bool {
    holds_marker_hooked(path, expected, work, &mut |_| {})
}

fn holds_marker_hooked(
    path: &Path,
    expected: Option<(u64, u64)>,
    work: &mut Work,
    hook: &mut dyn FnMut(&str),
) -> bool {
    let (Some(parent_path), Some(name)) = (path.parent(), path.file_name()) else {
        return true;
    };
    let Ok(parent) = crate::fsat::Dir::open(parent_path) else {
        return true;
    };
    let held = marker_through(&parent, name, expected, work, hook, false);
    // "None" counts only if the parent is still the one that was opened: a
    // candidate moved into a replacement parent is not missing.
    held || !parent_still(parent_path, &parent)
}

fn holds_marker_under(
    dir: &crate::fsat::Dir,
    depth: usize,
    work: &mut Work,
    hook: &mut dyn FnMut(&str),
    stream: bool,
) -> bool {
    if depth >= TREE_DEPTH {
        return true;
    }
    let marked = |work: &mut Work, name: &OsStr, ino, hook: &mut dyn FnMut(&str)| {
        if is_marker_name(name) {
            return true;
        }
        // Gone, unreadable or another entry than the listed one: held.
        let Ok(Some(st)) = dir.stat(name) else {
            return true;
        };
        if ino != 0 && ino != st.ids.1 {
            return true;
        }
        if st.is_dir && !st.is_link {
            let Ok(child) = dir.child(name) else {
                return true;
            };
            if child.self_stat().map(|s| s.ids).ok() != Some(st.ids)
                || holds_marker_under(&child, depth + 1, work, hook, stream)
            {
                return true;
            }
            hook(&format!("after-child:{}", name.to_string_lossy()));
            // The child is still at its name, and nothing was added or
            // removed in it while it was scanned (its time is the same).
            if !matches!(dir.stat(name), Ok(Some(now)) if now.ids == st.ids && now.mtime == st.mtime)
            {
                return true;
            }
        }
        false
    };
    if stream {
        return work
            .visit_nested(dir, &mut |work, name, ino| {
                if marked(work, name, ino, hook) {
                    Err(io::Error::other("the marker check failed"))
                } else {
                    Ok(())
                }
            })
            .is_err();
    }
    // Past the work limit the listing stops and the aside is kept.
    let Ok(entries) = work.list(dir) else {
        return true;
    };
    hook("listed");
    entries
        .into_iter()
        .any(|(name, ino)| marked(work, &name, ino, hook))
}

/// [`holds_marker`] for the entry `name` of the open dir `parent` (the dir
/// that a rename will go through): `true` for a marker, and for anything that
/// can't be checked (it fails closed).
fn marker_through(
    parent: &crate::fsat::Dir,
    name: &std::ffi::OsStr,
    expected: Option<(u64, u64)>,
    work: &mut Work,
    hook: &mut dyn FnMut(&str),
    stream: bool,
) -> bool {
    hook("before-lookup");
    let looked = parent.stat(name);
    hook("after-lookup");
    match looked {
        Ok(Some(st)) if st.is_dir && !st.is_link => match parent.child(name) {
            Ok(dir) => {
                if dir.self_stat().map(|s| s.ids).ok() != Some(st.ids)
                    || expected.is_some_and(|ids| ids != st.ids)
                    || holds_marker_under(&dir, 0, work, hook, stream)
                {
                    return true;
                }
                hook("after-root");
                !matches!(parent.stat(name), Ok(Some(now)) if now.ids == st.ids && now.mtime == st.mtime)
            }
            Err(_) => true,
        },
        // An expected candidate that is missing or not a dir is not "none".
        Ok(_) => expected.is_some(),
        Err(_) => true,
    }
}

/// The profile directories of `t`: `T/<p>` and `T/<x>/<p>` (a target
/// triple, or Kache's `check` lane) that hold `incremental/` or `deps/`.
fn profiles(t: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    let holds = |d: &Path| is_real_dir(&d.join("incremental")) || is_real_dir(&d.join("deps"));
    for first in fs::read_dir(t).into_iter().flatten().flatten() {
        let first = first.path();
        if !is_real_dir(&first) {
            continue;
        }
        if holds(&first) {
            found.push(first.clone());
        }
        for second in fs::read_dir(&first).into_iter().flatten().flatten() {
            let second = second.path();
            if is_real_dir(&second) && holds(&second) {
                found.push(second);
            }
        }
    }
    found.sort();
    found
}

/// The trim items of `t`: with `whole_incremental`, every profile's
/// `incremental/` and `incremental.kache-auto/` whole, else their aged
/// entries; plus the aged `.dSYM` dirs and `.dsym.tar` files.
fn trim_items(t: &Path, cfg: &Config, whole_incremental: bool) -> Vec<Item> {
    let incremental_cut = days_ago(cfg.prune.incremental_days);
    let dsym_cut = days_ago(cfg.prune.dsym_days);
    let mut items: Vec<Item> = Vec::new();
    for profile in profiles(t) {
        for name in ["incremental", "incremental.kache-auto"] {
            let dir = profile.join(name);
            if !is_real_dir(&dir) {
                continue;
            }
            if whole_incremental {
                items.push(Item::new(dir, ItemKind::IncrementalDir));
                continue;
            }
            for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if let Some((when, ids)) = newest_ids(&path, "newest-ids-swap")
                    && when < incremental_cut
                {
                    let item = Item::new(path, ItemKind::Incremental);
                    // The size and the age come from the same entry.
                    if item.ids == Some(ids) {
                        items.push(item);
                    }
                }
            }
        }
        for dir in [profile.clone(), profile.join("deps")] {
            // Never through a symlink: `deps` could point outside T.
            if !is_real_dir(&dir) {
                continue;
            }
            for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = entry.path();
                let name = entry.file_name().to_string_lossy().into_owned();
                let binary = name
                    .strip_suffix(".dSYM")
                    .or_else(|| name.strip_suffix(".dsym.tar"));
                let Some(binary) = binary else {
                    continue;
                };
                let aged = fs::symlink_metadata(&path)
                    .and_then(|m| m.modified())
                    .is_ok_and(|m| m < dsym_cut);
                if aged || !exists_no_follow(&dir.join(binary)) {
                    items.push(Item::new(path, ItemKind::Dsym));
                }
            }
        }
    }
    items.retain(|item| contained(t, &item.path));
    items
}

/// The plan for each registered target (or only `options.target`). Writes
/// nothing. `hints`: the current answer, if any.
#[must_use]
pub fn plan(home: &Home, cfg: &Config, hints: Option<&Hints>, options: &Options) -> Vec<Plan> {
    let only = options
        .target
        .as_ref()
        .map(|t| t.canonicalize().unwrap_or_else(|_| t.clone()));
    target::list(home)
        .into_iter()
        .filter(|entry| only.as_ref().is_none_or(|t| &entry.target == t))
        .map(|entry| plan_one(home, &entry, cfg, hints, options))
        .collect()
}

/// The plan for one already-resolved target key, compared directly against
/// registry entries without re-canonicalizing `target`. Writes nothing.
#[must_use]
pub fn plan_exact_target(
    home: &Home,
    cfg: &Config,
    hints: Option<&Hints>,
    target: &Path,
) -> Vec<Plan> {
    let options = Options {
        target: Some(target.to_path_buf()),
        ..Options::default()
    };
    target::list(home)
        .into_iter()
        .filter(|entry| entry.target == target)
        .map(|entry| plan_one(home, &entry, cfg, hints, &options))
        .collect()
}

fn effective_last_use_ms(entry: &Entry, stamp_file_mtime: Option<u64>) -> u64 {
    stamp_file_mtime.map_or_else(now_ms, |mtime| entry.last_used_ms.max(mtime))
}

/// Why the incremental sweep selects a target: no build for
/// `incremental_idle_hours`, or incremental dirs over `incremental_cap_gib`.
fn sweep_reason(last_use_ms: u64, cfg: &Config, bytes: u64) -> Option<String> {
    let idle_ms = now_ms().saturating_sub(last_use_ms);
    if idle_ms >= cfg.prune.incremental_idle_hours.saturating_mul(3_600_000) {
        return Some(format!(
            "idle: no build for {:.1} h (the limit is {} h)",
            idle_ms as f64 / 3_600_000.0,
            cfg.prune.incremental_idle_hours
        ));
    }
    let cap = cfg.prune.incremental_cap_gib.saturating_mul(1 << 30);
    (bytes > cap).then(|| {
        format!(
            "cap: {:.1} GiB of incremental data (the cap is {} GiB)",
            bytes as f64 / f64::from(1u32 << 30),
            cfg.prune.incremental_cap_gib
        )
    })
}

/// Whether `name` is a cargo incremental crate dir's name: `<crate>-<hash>`,
/// the crate in letters, digits and `_`, the hash in lowercase letters and
/// digits.
fn is_crate_entry_name(name: &std::ffi::OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    let Some((krate, hash)) = name.rsplit_once('-') else {
        return false;
    };
    !krate.is_empty()
        && !hash.is_empty()
        && krate
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && hash
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
}

/// The built-in target names of rustc (`rustc --print target-list`, rustc
/// 1.99): positive evidence of a target triple dir. The
/// descriptor-anchored walk takes a `<triple>` dir only when its name is on
/// this list, so a custom target or one that this list lacks is never swept.
const TRIPLES: &[&str] = &[
    "aarch64_be-unknown-hermit",
    "aarch64_be-unknown-linux-gnu",
    "aarch64_be-unknown-linux-gnu_ilp32",
    "aarch64_be-unknown-linux-musl",
    "aarch64_be-unknown-netbsd",
    "aarch64_be-unknown-none-softfloat",
    "aarch64-apple-darwin",
    "aarch64-apple-ios",
    "aarch64-apple-ios-macabi",
    "aarch64-apple-ios-sim",
    "aarch64-apple-tvos",
    "aarch64-apple-tvos-sim",
    "aarch64-apple-visionos",
    "aarch64-apple-visionos-sim",
    "aarch64-apple-watchos",
    "aarch64-apple-watchos-sim",
    "aarch64-kmc-solid_asp3",
    "aarch64-linux-android",
    "aarch64-nintendo-switch-freestanding",
    "aarch64-oe-linux-gnu",
    "aarch64-pc-windows-gnullvm",
    "aarch64-pc-windows-msvc",
    "aarch64-unknown-freebsd",
    "aarch64-unknown-fuchsia",
    "aarch64-unknown-helenos",
    "aarch64-unknown-hermit",
    "aarch64-unknown-illumos",
    "aarch64-unknown-l4re-uclibc",
    "aarch64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu_ilp32",
    "aarch64-unknown-linux-musl",
    "aarch64-unknown-linux-ohos",
    "aarch64-unknown-linux-pauthtest",
    "aarch64-unknown-managarm-mlibc",
    "aarch64-unknown-netbsd",
    "aarch64-unknown-none",
    "aarch64-unknown-none-softfloat",
    "aarch64-unknown-nto-qnx700",
    "aarch64-unknown-nto-qnx710",
    "aarch64-unknown-nto-qnx710_iosock",
    "aarch64-unknown-nuttx",
    "aarch64-unknown-openbsd",
    "aarch64-unknown-qnx",
    "aarch64-unknown-redox",
    "aarch64-unknown-teeos",
    "aarch64-unknown-trusty",
    "aarch64-unknown-uefi",
    "aarch64-uwp-windows-msvc",
    "aarch64-wrs-vxworks",
    "aarch64v8r-unknown-none",
    "aarch64v8r-unknown-none-softfloat",
    "amdgcn-amd-amdhsa",
    "arm-linux-androideabi",
    "arm-unknown-linux-gnueabi",
    "arm-unknown-linux-gnueabihf",
    "arm-unknown-linux-musleabi",
    "arm-unknown-linux-musleabihf",
    "arm64_32-apple-watchos",
    "arm64e-apple-darwin",
    "arm64e-apple-ios",
    "arm64e-apple-tvos",
    "arm64ec-pc-windows-msvc",
    "armeb-unknown-linux-gnueabi",
    "armebv7r-none-eabi",
    "armebv7r-none-eabihf",
    "armv4t-none-eabi",
    "armv4t-unknown-linux-gnueabi",
    "armv5te-none-eabi",
    "armv5te-unknown-linux-gnueabi",
    "armv5te-unknown-linux-musleabi",
    "armv5te-unknown-linux-uclibceabi",
    "armv6-none-eabi",
    "armv6-none-eabihf",
    "armv6-unknown-freebsd",
    "armv6-unknown-netbsd-eabihf",
    "armv6k-nintendo-3ds",
    "armv7-linux-androideabi",
    "armv7-oe-linux-gnueabihf",
    "armv7-rtems-eabihf",
    "armv7-sony-vita-newlibeabihf",
    "armv7-unknown-freebsd",
    "armv7-unknown-linux-gnueabi",
    "armv7-unknown-linux-gnueabihf",
    "armv7-unknown-linux-musleabi",
    "armv7-unknown-linux-musleabihf",
    "armv7-unknown-linux-ohos",
    "armv7-unknown-linux-uclibceabi",
    "armv7-unknown-linux-uclibceabihf",
    "armv7-unknown-netbsd-eabihf",
    "armv7-unknown-trusty",
    "armv7-wrs-vxworks-eabihf",
    "armv7a-kmc-solid_asp3-eabi",
    "armv7a-kmc-solid_asp3-eabihf",
    "armv7a-none-eabi",
    "armv7a-none-eabihf",
    "armv7a-nuttx-eabi",
    "armv7a-nuttx-eabihf",
    "armv7k-apple-watchos",
    "armv7r-none-eabi",
    "armv7r-none-eabihf",
    "armv7s-apple-ios",
    "armv8r-none-eabihf",
    "avr-none",
    "bpfeb-unknown-none",
    "bpfel-unknown-none",
    "csky-unknown-linux-gnuabiv2",
    "csky-unknown-linux-gnuabiv2hf",
    "hexagon-unknown-linux-musl",
    "hexagon-unknown-none-elf",
    "hexagon-unknown-qurt",
    "i386-apple-ios",
    "i586-unknown-linux-gnu",
    "i586-unknown-linux-musl",
    "i586-unknown-netbsd",
    "i586-unknown-redox",
    "i686-apple-darwin",
    "i686-linux-android",
    "i686-oe-linux-gnu",
    "i686-pc-nto-qnx700",
    "i686-pc-windows-gnu",
    "i686-pc-windows-gnullvm",
    "i686-pc-windows-msvc",
    "i686-unknown-freebsd",
    "i686-unknown-haiku",
    "i686-unknown-helenos",
    "i686-unknown-hurd-gnu",
    "i686-unknown-linux-gnu",
    "i686-unknown-linux-musl",
    "i686-unknown-netbsd",
    "i686-unknown-openbsd",
    "i686-unknown-uefi",
    "i686-uwp-windows-gnu",
    "i686-uwp-windows-msvc",
    "i686-win7-windows-gnu",
    "i686-win7-windows-msvc",
    "i686-wrs-vxworks",
    "loongarch32-unknown-none",
    "loongarch32-unknown-none-softfloat",
    "loongarch64-unknown-linux-gnu",
    "loongarch64-unknown-linux-musl",
    "loongarch64-unknown-linux-ohos",
    "loongarch64-unknown-none",
    "loongarch64-unknown-none-softfloat",
    "m68k-unknown-linux-gnu",
    "m68k-unknown-none-elf",
    "mips-mti-none-elf",
    "mips-unknown-linux-gnu",
    "mips-unknown-linux-musl",
    "mips-unknown-linux-uclibc",
    "mips64-openwrt-linux-musl",
    "mips64-unknown-linux-gnuabi64",
    "mips64-unknown-linux-muslabi64",
    "mips64el-unknown-linux-gnuabi64",
    "mips64el-unknown-linux-muslabi64",
    "mipsel-mti-none-elf",
    "mipsel-sony-psp",
    "mipsel-sony-psx",
    "mipsel-unknown-linux-gnu",
    "mipsel-unknown-linux-musl",
    "mipsel-unknown-linux-uclibc",
    "mipsel-unknown-netbsd",
    "mipsel-unknown-none",
    "mipsisa32r6-unknown-linux-gnu",
    "mipsisa32r6el-unknown-linux-gnu",
    "mipsisa64r6-unknown-linux-gnuabi64",
    "mipsisa64r6el-unknown-linux-gnuabi64",
    "msp430-none-elf",
    "nvptx64-nvidia-cuda",
    "powerpc-unknown-freebsd",
    "powerpc-unknown-helenos",
    "powerpc-unknown-linux-gnu",
    "powerpc-unknown-linux-gnuspe",
    "powerpc-unknown-linux-musl",
    "powerpc-unknown-linux-muslspe",
    "powerpc-unknown-netbsd",
    "powerpc-unknown-openbsd",
    "powerpc-wrs-vxworks",
    "powerpc-wrs-vxworks-spe",
    "powerpc64-ibm-aix",
    "powerpc64-unknown-freebsd",
    "powerpc64-unknown-linux-gnu",
    "powerpc64-unknown-linux-gnuelfv2",
    "powerpc64-unknown-linux-musl",
    "powerpc64-unknown-openbsd",
    "powerpc64-wrs-vxworks",
    "powerpc64le-unknown-freebsd",
    "powerpc64le-unknown-linux-gnu",
    "powerpc64le-unknown-linux-musl",
    "riscv32-wrs-vxworks",
    "riscv32e-unknown-none-elf",
    "riscv32em-unknown-none-elf",
    "riscv32emc-unknown-none-elf",
    "riscv32gc-unknown-linux-gnu",
    "riscv32gc-unknown-linux-musl",
    "riscv32i-unknown-none-elf",
    "riscv32im-risc0-zkvm-elf",
    "riscv32im-unknown-none-elf",
    "riscv32ima-unknown-none-elf",
    "riscv32imac-esp-espidf",
    "riscv32imac-unknown-none-elf",
    "riscv32imac-unknown-nuttx-elf",
    "riscv32imac-unknown-xous-elf",
    "riscv32imafc-esp-espidf",
    "riscv32imafc-unknown-none-elf",
    "riscv32imafc-unknown-nuttx-elf",
    "riscv32imc-esp-espidf",
    "riscv32imc-unknown-none-elf",
    "riscv32imc-unknown-nuttx-elf",
    "riscv32imfc-unknown-none-elf",
    "riscv64-linux-android",
    "riscv64-oe-linux-gnu",
    "riscv64-wrs-vxworks",
    "riscv64a23-unknown-linux-gnu",
    "riscv64gc-unknown-freebsd",
    "riscv64gc-unknown-fuchsia",
    "riscv64gc-unknown-hermit",
    "riscv64gc-unknown-linux-gnu",
    "riscv64gc-unknown-linux-musl",
    "riscv64gc-unknown-managarm-mlibc",
    "riscv64gc-unknown-netbsd",
    "riscv64gc-unknown-none-elf",
    "riscv64gc-unknown-nuttx-elf",
    "riscv64gc-unknown-openbsd",
    "riscv64gc-unknown-redox",
    "riscv64im-unknown-none-elf",
    "riscv64imac-unknown-none-elf",
    "riscv64imac-unknown-nuttx-elf",
    "s390x-unknown-linux-gnu",
    "s390x-unknown-linux-musl",
    "s390x-unknown-none-softfloat",
    "sparc-unknown-linux-gnu",
    "sparc-unknown-none-elf",
    "sparc64-unknown-helenos",
    "sparc64-unknown-linux-gnu",
    "sparc64-unknown-netbsd",
    "sparc64-unknown-openbsd",
    "sparcv9-sun-solaris",
    "thumbv4t-none-eabi",
    "thumbv5te-none-eabi",
    "thumbv6-none-eabi",
    "thumbv6m-none-eabi",
    "thumbv6m-nuttx-eabi",
    "thumbv7a-none-eabi",
    "thumbv7a-none-eabihf",
    "thumbv7a-nuttx-eabi",
    "thumbv7a-nuttx-eabihf",
    "thumbv7a-pc-windows-msvc",
    "thumbv7a-uwp-windows-msvc",
    "thumbv7a-vex-v5",
    "thumbv7em-none-eabi",
    "thumbv7em-none-eabihf",
    "thumbv7em-nuttx-eabi",
    "thumbv7em-nuttx-eabihf",
    "thumbv7m-none-eabi",
    "thumbv7m-nuttx-eabi",
    "thumbv7neon-linux-androideabi",
    "thumbv7neon-unknown-linux-gnueabihf",
    "thumbv7neon-unknown-linux-musleabihf",
    "thumbv7r-none-eabi",
    "thumbv7r-none-eabihf",
    "thumbv8m.base-none-eabi",
    "thumbv8m.base-nuttx-eabi",
    "thumbv8m.main-none-eabi",
    "thumbv8m.main-none-eabihf",
    "thumbv8m.main-nuttx-eabi",
    "thumbv8m.main-nuttx-eabihf",
    "thumbv8r-none-eabihf",
    "wasm32-unknown-emscripten",
    "wasm32-unknown-unknown",
    "wasm32-wali-linux-musl",
    "wasm32-wasip1",
    "wasm32-wasip1-threads",
    "wasm32-wasip2",
    "wasm32-wasip3",
    "wasm32v1-none",
    "wasm64-unknown-unknown",
    "x86_64-apple-darwin",
    "x86_64-apple-ios",
    "x86_64-apple-ios-macabi",
    "x86_64-apple-tvos",
    "x86_64-apple-watchos-sim",
    "x86_64-fortanix-unknown-sgx",
    "x86_64-linux-android",
    "x86_64-lynx-lynxos178",
    "x86_64-oe-linux-gnu",
    "x86_64-pc-cygwin",
    "x86_64-pc-nto-qnx710",
    "x86_64-pc-nto-qnx710_iosock",
    "x86_64-pc-qnx",
    "x86_64-pc-solaris",
    "x86_64-pc-windows-gnu",
    "x86_64-pc-windows-gnullvm",
    "x86_64-pc-windows-msvc",
    "x86_64-unikraft-linux-musl",
    "x86_64-unknown-dragonfly",
    "x86_64-unknown-freebsd",
    "x86_64-unknown-fuchsia",
    "x86_64-unknown-haiku",
    "x86_64-unknown-helenos",
    "x86_64-unknown-hermit",
    "x86_64-unknown-hurd-gnu",
    "x86_64-unknown-illumos",
    "x86_64-unknown-l4re-uclibc",
    "x86_64-unknown-linux-gnu",
    "x86_64-unknown-linux-gnuasan",
    "x86_64-unknown-linux-gnumsan",
    "x86_64-unknown-linux-gnutsan",
    "x86_64-unknown-linux-gnux32",
    "x86_64-unknown-linux-musl",
    "x86_64-unknown-linux-none",
    "x86_64-unknown-linux-ohos",
    "x86_64-unknown-managarm-mlibc",
    "x86_64-unknown-motor",
    "x86_64-unknown-netbsd",
    "x86_64-unknown-none",
    "x86_64-unknown-openbsd",
    "x86_64-unknown-redox",
    "x86_64-unknown-trusty",
    "x86_64-unknown-uefi",
    "x86_64-uwp-windows-gnu",
    "x86_64-uwp-windows-msvc",
    "x86_64-win7-windows-gnu",
    "x86_64-win7-windows-msvc",
    "x86_64-wrs-vxworks",
    "x86_64h-apple-darwin",
    "xtensa-esp32-espidf",
    "xtensa-esp32-none-elf",
    "xtensa-esp32s2-espidf",
    "xtensa-esp32s2-none-elf",
    "xtensa-esp32s3-espidf",
    "xtensa-esp32s3-none-elf",
];

/// Whether `dir` (a child of `T`) is a target-triple dir: its name has a
/// dash, it is not a Kache lane (`check`, `rust-analyzer`), and it is not a
/// cargo target root of its own (`CACHEDIR.TAG` or `.rustc_info.json`).
fn is_triple_dir(dir: &Path) -> bool {
    dir.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.contains('-') && n != "rust-analyzer" && n != "check")
        && !exists_no_follow(&dir.join("CACHEDIR.TAG"))
        && !exists_no_follow(&dir.join(".rustc_info.json"))
}

/// Whether every component of `path` below `base` is spelled on disk
/// exactly as in `path`, byte for byte (each dir's own listing): on a
/// case-insensitive volume, `Incremental` is not `incremental`.
fn exact_names(base: &Path, path: &Path) -> bool {
    let Ok(rest) = path.strip_prefix(base) else {
        return false;
    };
    let mut dir = base.to_path_buf();
    for part in rest.components() {
        let std::path::Component::Normal(name) = part else {
            return false;
        };
        let listed = fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .any(|entry| entry.file_name() == name);
        if !listed {
            return false;
        }
        dir.push(name);
    }
    true
}

#[cfg(debug_assertions)]
/// The listings that the allowlist's name checks made, each by the identity
/// and modification time of the dir it was read from (never by path): the
/// checks of many candidates in one `incremental/` dir read that dir once.
/// A listing is streamed and keeps only the names that the checks look for IN
/// THAT DIR (`wanted`, by the dir's path), so a wide dir is never held in
/// memory, and a name that only a check in another dir looks for is not kept.
struct NameCache {
    /// For each dir, the names the checks look for in it.
    wanted: std::collections::HashMap<PathBuf, std::collections::HashSet<std::ffi::OsString>>,
    listed: Vec<((u64, u64), SystemTime, Vec<std::ffi::OsString>)>,
}

#[cfg(debug_assertions)]
impl NameCache {
    /// A cache for the checks of `paths` below `t`: in each dir on the way
    /// down, the next path part; and in each profile, the two names that it
    /// must hold.
    fn for_paths<'a>(t: &Path, paths: impl Iterator<Item = &'a Path>) -> NameCache {
        let mut wanted: std::collections::HashMap<PathBuf, std::collections::HashSet<_>> =
            std::collections::HashMap::new();
        for path in paths {
            let Ok(rest) = path.strip_prefix(t) else {
                continue;
            };
            let mut dir = t.to_path_buf();
            for part in rest.components() {
                if let std::path::Component::Normal(name) = part {
                    wanted
                        .entry(dir.clone())
                        .or_default()
                        .insert(name.to_owned());
                    dir.push(name);
                }
            }
            // `<profile>/incremental/<entry>`: the profile is two up.
            if let Some(profile) = path.parent().and_then(Path::parent) {
                for name in [".fingerprint", "build"] {
                    wanted
                        .entry(profile.to_path_buf())
                        .or_default()
                        .insert(std::ffi::OsString::from(name));
                }
            }
        }
        NameCache {
            wanted,
            listed: Vec::new(),
        }
    }

    /// The names kept, all listings (for the contract tests).
    fn kept(&self) -> usize {
        self.listed.iter().map(|(_, _, names)| names.len()).sum()
    }

    /// Whether `dir` (at `at`) holds `name`: from the listing kept for this
    /// dir (same identity and time), else one listing charged to `work`,
    /// which counts only when the dir is still the same after the read. A
    /// name that no check was built for is "not held" (it fails closed). Any
    /// error, or the limit, is `Err`.
    fn holds(
        &mut self,
        dir: &crate::fsat::Dir,
        at: &Path,
        name: &std::ffi::OsStr,
        work: &mut Work,
    ) -> io::Result<bool> {
        let before = dir.self_stat()?;
        if let Some((_, _, names)) = self
            .listed
            .iter()
            .find(|(ids, mtime, _)| *ids == before.ids && *mtime == before.mtime)
        {
            return Ok(names.iter().any(|entry| entry == name));
        }
        let mut names: Vec<std::ffi::OsString> = Vec::new();
        let wanted = self.wanted.get(at);
        work.visit(dir, &mut |entry| {
            if wanted.is_some_and(|set| set.contains(entry)) {
                names.push(entry.to_owned());
            }
            Ok(())
        })?;
        let after = dir.self_stat()?;
        if after.ids != before.ids || after.mtime != before.mtime {
            return Err(io::Error::other("a dir changed while it was listed"));
        }
        let found = names.iter().any(|entry| entry == name);
        self.listed.push((before.ids, before.mtime, names));
        Ok(found)
    }
}

#[cfg(debug_assertions)]
/// [`exact_names`] through descriptors from `base` down (no link), each dir
/// listed once (`names`) and charged to `work`: any error, or the limit, is
/// `false`.
fn exact_names_charged(base: &Path, path: &Path, work: &mut Work, names: &mut NameCache) -> bool {
    let Ok(rest) = path.strip_prefix(base) else {
        return false;
    };
    let mut rel = PathBuf::new();
    for part in rest.components() {
        let std::path::Component::Normal(name) = part else {
            return false;
        };
        let Ok(dir) = crate::fsat::Dir::open_under(base, &rel) else {
            return false;
        };
        if !matches!(names.holds(&dir, &base.join(&rel), name, work), Ok(true)) {
            return false;
        }
        rel.push(name);
    }
    true
}

/// Whether `profile` is a cargo profile dir: it holds cargo's own
/// `.fingerprint/` and `build/` (real directories).
fn is_cargo_profile(profile: &Path) -> bool {
    is_real_dir(&profile.join(".fingerprint")) && is_real_dir(&profile.join("build"))
}

/// The incremental sweep's allowlist (a design rule):
/// `path` is `T/<profile>/incremental/<crate>-<hash>` or
/// `T/<triple>/<profile>/incremental/<crate>-<hash>`, a real directory,
/// reached from `T` through real directories only (lstat, no links), and
/// `<profile>` is a cargo profile dir ([`is_cargo_profile`]). Nothing else
/// is ever swept.
fn sweep_allowed(t: &Path, path: &Path) -> bool {
    sweep_allowed_with(t, path, &mut exact_names)
}

#[cfg(debug_assertions)]
/// [`sweep_allowed`] under the locks: the names are read through descriptors,
/// each dir once (`names`), and charged to `work`; an error or the limit is
/// "not allowed".
fn sweep_allowed_charged(t: &Path, path: &Path, work: &mut Work, names: &mut NameCache) -> bool {
    sweep_allowed_with(t, path, &mut |base, p| {
        exact_names_charged(base, p, work, names)
    })
}

fn sweep_allowed_with(t: &Path, path: &Path, exact: &mut dyn FnMut(&Path, &Path) -> bool) -> bool {
    let Ok(rest) = path.strip_prefix(t) else {
        return false;
    };
    let parts: Vec<_> = rest.components().collect();
    if !(parts.len() == 3 || parts.len() == 4)
        || !parts
            .iter()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
    {
        return false;
    }
    let (Some(name), Some(incremental)) = (path.file_name(), path.parent()) else {
        return false;
    };
    let Some(profile) = incremental.parent() else {
        return false;
    };
    // `T/<triple>/<profile>/...`: the triple is a triple (it has a dash),
    // not a lane (`check`, `rust-analyzer`) or a target root of its own.
    let triple_ok = parts.len() == 3 || is_triple_dir(&t.join(parts[0]));
    triple_ok
        && incremental.file_name() == Some(std::ffi::OsStr::new("incremental"))
        && is_crate_entry_name(name)
        && exact(t, path)
        && exact(profile, &profile.join(".fingerprint"))
        && exact(profile, &profile.join("build"))
        && contained(t, path)
        && is_real_dir(path)
        && is_real_dir(incremental)
        && is_cargo_profile(profile)
}

/// What the incremental sweep may delete in `t` ([`sweep_allowed`]), and
/// what it saw there and refused.
fn sweep_candidates(t: &Path) -> (Vec<Item>, Vec<Refused>) {
    let mut items = Vec::new();
    let mut refused = Vec::new();
    let mut refuse = |path: PathBuf, reason: &str| {
        refused.push(Refused {
            path,
            reason: reason.to_owned(),
        });
    };
    let sorted = |dir: &Path| -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.path())
            .collect();
        paths.sort();
        paths
    };
    let mut profiles = Vec::new();
    for first in sorted(t) {
        if !is_real_dir(&first) {
            continue;
        }
        for second in sorted(&first) {
            if !is_real_dir(&second) {
                continue;
            }
            // A lane and a triple (`check/<triple>/<profile>`): never on the
            // allowlist, listed as refused.
            for third in sorted(&second) {
                if !is_real_dir(&third) {
                    continue;
                }
                for name in ["incremental", "incremental.kache-auto"] {
                    let dir = third.join(name);
                    if exists_no_follow(&dir) {
                        refuse(dir, "a lane layout: not on the allowlist");
                    }
                }
            }
            if !is_triple_dir(&first) {
                let mut lane = false;
                for name in ["incremental", "incremental.kache-auto"] {
                    let dir = second.join(name);
                    if exists_no_follow(&dir) {
                        lane = true;
                        refuse(
                            dir,
                            "not under a target triple (a lane or a target root): not on the \
                             allowlist",
                        );
                    }
                }
                if lane {
                    continue;
                }
            }
            profiles.push(second);
        }
        profiles.push(first);
    }
    profiles.sort();
    for profile in profiles {
        let other = profile.join("incremental.kache-auto");
        if exists_no_follow(&other) {
            refuse(other, "only `incremental/` dirs are swept");
        }
        let incremental = profile.join("incremental");
        if !exists_no_follow(&incremental) {
            continue;
        }
        if !is_real_dir(&incremental) {
            refuse(incremental, "not a real directory (a link?)");
            continue;
        }
        if !is_cargo_profile(&profile) {
            refuse(
                incremental,
                "no cargo `.fingerprint/` and `build/` next to it",
            );
            continue;
        }
        for path in sorted(&incremental) {
            if sweep_allowed(t, &path) {
                items.push(Item::new(path, ItemKind::SweepEntry));
            } else if path.file_name().is_some_and(is_crate_entry_name) {
                refuse(
                    path,
                    "not a real directory reached through real directories",
                );
            } else {
                refuse(path, "not a `<crate>-<hash>` dir");
            }
        }
    }
    (items, refused)
}

/// What the descriptor-anchored walk found in one target.
///
/// The walk runs beside main's planner ([`sweep_candidates`]) and can only
/// remove candidates from it: apply selects nothing when either walk vetoes
/// the target, and otherwise only the candidates both walks found (same path,
/// same identity). A gap in this walk can therefore never add a candidate.
struct Walk {
    /// Candidates that passed, measured through descriptors.
    items: Vec<Item>,
    /// Paths it refused (links, non-targets, failures), with the reason.
    refused: Vec<Refused>,
    /// Why the whole target is left alone, when any part of the walk failed
    /// or changed: a read or open error, a vanished or replaced entry, a
    /// candidate that can't be measured. Never treated as an absence or as
    /// a normal exclusion.
    veto: Option<String>,
}

impl Walk {
    fn refuse(&mut self, path: PathBuf, reason: String) {
        self.refused.push(Refused { path, reason });
    }

    /// A failure or a change at `path`: refused with its real reason, and
    /// the target is left alone.
    fn fail(&mut self, path: PathBuf, reason: String) {
        if self.veto.is_none() {
            self.veto = Some(format!("{}: {reason}", path.display()));
        }
        self.refuse(path, reason);
    }
}

/// An injected failure of the walk at `site` (debug builds, the contract
/// tests).
fn walk_fault(site: &str) -> io::Result<()> {
    if crate::fault::active(site) {
        return Err(io::Error::other(format!("injected {site} failure")));
    }
    Ok(())
}

/// The names in `dir` (at `path`) in order, each with the inode that the
/// listing gave it; a failed listing fails the walk.
fn walk_names(
    walk: &mut Walk,
    dir: &crate::fsat::Dir,
    path: &Path,
) -> Option<Vec<(std::ffi::OsString, u64)>> {
    match walk_fault("sweep-walk-list").and_then(|()| dir.entries()) {
        Ok(mut names) => {
            names.sort();
            Some(names)
        }
        Err(e) => {
            walk.fail(path.to_path_buf(), format!("could not be listed: {e}"));
            None
        }
    }
}

/// The stat of `name`, which was just listed in `dir` with the inode `ino`:
/// gone, unreadable, or not the listed inode is a failure (the entry changed
/// or can't be read), not an absence.
fn walk_stat(
    walk: &mut Walk,
    dir: &crate::fsat::Dir,
    name: &std::ffi::OsStr,
    ino: u64,
    path: &Path,
) -> Option<crate::fsat::Stat> {
    // Debug builds, the contract tests: a listed inode that is not the stat's.
    let ino = if crate::fault::active("sweep-walk-ino") {
        ino ^ 1
    } else {
        ino
    };
    let stat = walk_fault("sweep-walk-stat").and_then(|()| {
        if crate::fault::active("sweep-walk-gone") {
            return Ok(None);
        }
        dir.stat(name)
    });
    match stat {
        Ok(Some(st)) if ino == 0 || ino == st.ids.1 => Some(st),
        Ok(Some(_)) => {
            walk.fail(
                path.to_path_buf(),
                "replaced while it was planned (its inode is not the listed one)".to_owned(),
            );
            None
        }
        Ok(None) => {
            walk.fail(
                path.to_path_buf(),
                "vanished while it was planned".to_owned(),
            );
            None
        }
        Err(e) => {
            walk.fail(path.to_path_buf(), format!("could not be read: {e}"));
            None
        }
    }
}

/// Whether the optional entry `name` is in `dir`: `ENOENT` is a true
/// absence, any other error fails the walk.
fn walk_present(
    walk: &mut Walk,
    dir: &crate::fsat::Dir,
    name: &str,
    path: &Path,
) -> Option<crate::fsat::Stat> {
    match walk_fault("sweep-walk-probe").and_then(|()| dir.stat(std::ffi::OsStr::new(name))) {
        Ok(st) => st,
        Err(e) => {
            walk.fail(path.join(name), format!("could not be read: {e}"));
            None
        }
    }
}

/// Opens the real dir `name` of `dir` (no link), and checks the descriptor
/// against `st`. A failure to open or read, or a changed identity, fails the
/// walk.
fn walk_open(
    walk: &mut Walk,
    dir: &crate::fsat::Dir,
    name: &std::ffi::OsStr,
    st: crate::fsat::Stat,
    path: &Path,
) -> Option<crate::fsat::Dir> {
    match walk_fault("sweep-walk-open").and_then(|()| dir.child(name)) {
        Ok(child) => match child.self_stat() {
            Ok(own) if own.ids == st.ids => Some(child),
            Ok(_) => {
                walk.fail(path.to_path_buf(), "changed while it was opened".to_owned());
                None
            }
            Err(e) => {
                walk.fail(path.to_path_buf(), format!("could not be read: {e}"));
                None
            }
        },
        Err(e) => {
            walk.fail(path.to_path_buf(), format!("could not be opened: {e}"));
            None
        }
    }
}

/// The one reason that is a plain exclusion, not a disagreement: the dir
/// above a profile is not named like a built-in target.
const NOT_BUILTIN: &str = "not under a built-in target name: not on the allowlist";

/// What the dir above a profile is, for the walk.
enum Layout {
    /// `T` itself, or a dir named like a built-in target.
    Builtin,
    /// A dir whose name is not a built-in target name (a plain exclusion).
    NotBuiltin,
    /// A built-in name that holds this target-root marker: not a target dir.
    TargetRoot(&'static str),
}

/// Whether `name` is a built-in rustc target name ([`TRIPLES`]).
fn is_builtin_target_name(name: &std::ffi::OsStr) -> bool {
    name.to_str().is_some_and(|n| TRIPLES.contains(&n))
}

/// The candidates of one profile dir `pdir` (at `profile`): the crate dirs of
/// its `incremental/`, measured. `layout`: what the dir above it is.
fn walk_profile(walk: &mut Walk, profile: &Path, pdir: &crate::fsat::Dir, layout: &Layout) {
    let Some(inc) = walk_present(walk, pdir, "incremental", profile) else {
        return;
    };
    let incremental = profile.join("incremental");
    if !inc.is_dir || inc.is_link {
        walk.refuse(incremental, "not a real directory (a link?)".to_owned());
        return;
    }
    let mut is_profile = true;
    for name in [".fingerprint", "build"] {
        match walk_present(walk, pdir, name, profile) {
            Some(st) if st.is_dir && !st.is_link => {}
            _ => is_profile = false,
        }
    }
    if walk.veto.is_some() {
        return;
    }
    if !is_profile {
        walk.refuse(
            incremental,
            "no cargo `.fingerprint/` and `build/` next to it".to_owned(),
        );
        return;
    }
    let Some(incdir) = walk_open(
        walk,
        pdir,
        std::ffi::OsStr::new("incremental"),
        inc,
        &incremental,
    ) else {
        return;
    };
    let Some(names) = walk_names(walk, &incdir, &incremental) else {
        return;
    };
    for (name, ino) in names {
        let path = incremental.join(&name);
        if name.to_str().is_none() || !is_crate_entry_name(&name) {
            continue;
        }
        let Some(st) = walk_stat(walk, &incdir, &name, ino, &path) else {
            return;
        };
        if !st.is_dir || st.is_link {
            continue;
        }
        match layout {
            Layout::Builtin => {}
            Layout::NotBuiltin => {
                walk.refuse(path, NOT_BUILTIN.to_owned());
                continue;
            }
            Layout::TargetRoot(marker) => {
                walk.refuse(
                    path,
                    format!("a target root of its own: {marker} is in the dir above"),
                );
                continue;
            }
        }
        // The stat that was checked against the listing goes down into the
        // measure: no second stat by name.
        match measure_stat(
            &incdir,
            &name,
            st,
            &path,
            0,
            SWEEP_WALK,
            &mut Work::new(SWEEP_WALK.max_entries),
            &mut |_| {},
        ) {
            Ok(_) if crate::fault::active("sweep-walk-skip") => {
                // Debug builds, the contract tests: a candidate that the
                // walk does not report, though main's planner has it.
            }
            Ok(mut measure) => {
                // Debug builds, the contract tests: an identity that is not
                // the one main's planner saw.
                if crate::fault::active("sweep-walk-ids") {
                    measure.ids.1 ^= 1;
                }
                if crate::fault::active("sweep-walk-largest") {
                    measure.largest = 1 << 50;
                }
                walk.items.push(Item::measured(path, measure));
            }
            Err(failure) => {
                walk.fail(failure.path, failure.reason);
                return;
            }
        }
    }
}

/// The descriptor-anchored walk of `t`: from `t` down through checked dir
/// descriptors, no link followed, at most five descriptors open at once.
fn sweep_walk(t: &Path) -> Walk {
    let mut walk = Walk {
        items: Vec::new(),
        refused: Vec::new(),
        veto: None,
    };
    let tdir = match walk_fault("sweep-walk-target").and_then(|()| crate::fsat::Dir::open(t)) {
        Ok(dir) => dir,
        Err(e) => {
            walk.fail(t.to_path_buf(), format!("could not be opened: {e}"));
            return walk;
        }
    };
    let Some(firsts) = walk_names(&mut walk, &tdir, t) else {
        return walk;
    };
    for (first, first_ino) in firsts {
        let first_path = t.join(&first);
        let Some(st) = walk_stat(&mut walk, &tdir, &first, first_ino, &first_path) else {
            return walk;
        };
        if st.is_link {
            walk.refuse(first_path, "a link: not on the allowlist".to_owned());
            continue;
        }
        if !st.is_dir {
            continue;
        }
        let Some(fdir) = walk_open(&mut walk, &tdir, &first, st, &first_path) else {
            return walk;
        };
        // `T/<profile>/incremental/<crate>-<hash>`.
        walk_profile(&mut walk, &first_path, &fdir, &Layout::Builtin);
        if walk.veto.is_some() {
            return walk;
        }
        // `T/<triple>/<profile>/incremental/<crate>-<hash>`: the first dir
        // is named like a built-in target, and is not a target root.
        let mut layout = if is_builtin_target_name(&first) {
            Layout::Builtin
        } else {
            Layout::NotBuiltin
        };
        for marker in ["CACHEDIR.TAG", ".rustc_info.json"] {
            // (Debug builds, the contract tests: a marker that only this
            // walk sees.)
            let seen = walk_present(&mut walk, &fdir, marker, &first_path).is_some()
                || crate::fault::active("sweep-walk-marker");
            if seen && is_builtin_target_name(&first) {
                layout = Layout::TargetRoot(marker);
            }
        }
        if walk.veto.is_some() {
            return walk;
        }
        let Some(seconds) = walk_names(&mut walk, &fdir, &first_path) else {
            return walk;
        };
        for (second, second_ino) in seconds {
            let second_path = first_path.join(&second);
            let Some(sst) = walk_stat(&mut walk, &fdir, &second, second_ino, &second_path) else {
                return walk;
            };
            if sst.is_link {
                walk.refuse(second_path, "a link: not on the allowlist".to_owned());
                continue;
            }
            if !sst.is_dir {
                continue;
            }
            let Some(sdir) = walk_open(&mut walk, &fdir, &second, sst, &second_path) else {
                return walk;
            };
            walk_profile(&mut walk, &second_path, &sdir, &layout);
            if walk.veto.is_some() {
                return walk;
            }
        }
        if walk.veto.is_some() {
            return walk;
        }
    }
    walk
}

/// Adds `more` to `refused`, but not a path with the same reason twice.
fn merge_refused(refused: &mut Vec<Refused>, more: Vec<Refused>) {
    for r in more {
        if !refused
            .iter()
            .any(|x| x.path == r.path && x.reason == r.reason)
        {
            refused.push(r);
        }
    }
}

/// What main's planner and the descriptor-anchored walk both found: a
/// candidate of main's planner stays only when the walk found the same path
/// with the same identity. A candidate that the walk left out only because
/// the dir above it is not named like a built-in target ([`NOT_BUILTIN`]) is
/// refused with that reason. Any other difference between the two walks (the
/// same path with another identity, a path that the walk refused for another
/// reason, such as a marker that only it saw, or a path that it did not see)
/// is a detected change: the whole target is left alone, with the path and
/// the real cause. (A walk that vetoed is handled before this.)
fn intersect(
    items: Vec<Item>,
    refused: &mut Vec<Refused>,
    walk: Walk,
) -> Result<Vec<Item>, String> {
    let mut kept = Vec::new();
    let mut change = None;
    for item in items {
        let (path, reason) = match walk.items.iter().find(|f| f.path == item.path) {
            Some(found) if found.ids == item.ids => {
                kept.push(found.clone());
                continue;
            }
            Some(_) => (
                item.path,
                "changed between the two walks (another identity)".to_owned(),
            ),
            None => match walk.refused.iter().find(|r| r.path == item.path) {
                Some(r) if r.reason == NOT_BUILTIN => {
                    refused.push(Refused {
                        path: item.path,
                        reason: r.reason.clone(),
                    });
                    continue;
                }
                Some(r) => (item.path, r.reason.clone()),
                None => (
                    item.path,
                    "not found by the descriptor-anchored walk".to_owned(),
                ),
            },
        };
        change.get_or_insert_with(|| format!("{}: {reason}", path.display()));
        refused.push(Refused { path, reason });
    }
    merge_refused(refused, walk.refused);
    change.map_or(Ok(kept), Err)
}

const CLEAR_DOC: &str = "See \"The record of a trim (W1 to W4)\" in docs/pruning.md.";

/// Why a planner leaves `entry`: its state and, for a held sweeping record,
/// the fixed cause codes and where to read about recovery.
fn pending_plan_reason(entry: &Entry) -> String {
    let mut reason = format!("state {}", entry.state);
    if let Some(Pending::Sweeping {
        held: Some(_),
        causes,
        ..
    }) = &entry.pending
    {
        let mut counts = std::collections::BTreeMap::new();
        for cause in causes.iter().filter_map(|code| Cause::from_code(code)) {
            *counts.entry(cause.code()).or_insert(0_usize) += 1;
        }
        let codes = counts
            .into_iter()
            .map(|(code, count)| format!("{code} ({count})"))
            .collect::<Vec<_>>()
            .join(", ");
        reason.push_str("; held");
        if !codes.is_empty() {
            reason.push_str(": ");
            reason.push_str(&codes);
        }
        reason.push_str("; recovery leaves it. ");
        reason.push_str(CLEAR_DOC);
    }
    reason
}

/// The incremental sweep's plan for `entry` (see [`Options::incremental`]):
/// a trim of its allowlisted crate dirs, or nothing. A busy or failed
/// worktree, an unmanaged target, or a target in another state is left.
fn plan_incremental(
    entry: &Entry,
    cfg: &Config,
    managed: &Result<Evidence, String>,
    last_use_ms: u64,
) -> (Action, Vec<Item>, Option<String>, Vec<Refused>) {
    let nothing = |reason: &str| Action::Nothing {
        reason: reason.to_owned(),
    };
    if entry.pending.is_some() || entry.state != "active" {
        let reason = pending_plan_reason(entry);
        return (nothing(&reason), Vec::new(), None, Vec::new());
    }
    match managed {
        Err(why) => {
            // A failed walk of the target (an unreadable dir, too many
            // entries) leaves the whole target alone, and says why, with
            // the real reason, in the plan and in the refused paths.
            if why.starts_with("walk") {
                // `walk <dir>: <error>`, or `walk-too-large` (the target).
                let reason = match why.strip_prefix("walk ") {
                    Some(rest) => format!("left alone: {rest}"),
                    None => format!("left alone: {}: {why}", entry.target.display()),
                };
                let refused = vec![Refused {
                    path: entry.target.clone(),
                    reason: why.clone(),
                }];
                return (nothing(&reason), Vec::new(), None, refused);
            }
            let reason = format!("unmanaged ({why})");
            return (nothing(&reason), Vec::new(), None, Vec::new());
        }
        Ok(Evidence::Hints(state @ (State::Busy | State::Failed))) => {
            let reason = format!("hint {state:?}").to_lowercase();
            return (nothing(&reason), Vec::new(), None, Vec::new());
        }
        Ok(_) => {}
    }
    let (items, mut refused) = sweep_candidates(&entry.target);
    let bytes = items.iter().map(|i| i.bytes).sum();
    // (Main's first look, on its own measure: the reason is decided again
    // below, on the candidates that passed both walks.)
    if sweep_reason(last_use_ms, cfg, bytes).is_none() {
        return (
            nothing("recently built, and under the incremental cap"),
            Vec::new(),
            None,
            refused,
        );
    }
    if items.is_empty() {
        return (nothing("no incremental data"), Vec::new(), None, refused);
    }
    // A file larger than a batch or a day's cap is never deleted
    // (`crate::pace`): leave the target, so nothing waits aside for good.
    let limits = Limits::from_config(&cfg.prune).0;
    let most = limits.batch_bytes.min(limits.day_bytes);
    // A file that can't be measured (a change, an error, too deep) leaves the
    // target alone, as an oversized one does.
    let mut largest = 0u64;
    for item in &items {
        match largest_file(&item.path) {
            // The walk must have seen the candidate that was measured.
            Ok((bytes, ids)) if Some(ids) == item.ids => largest = largest.max(bytes),
            Ok(_) => {
                let reason = "the walk saw another entry than the candidate".to_owned();
                refused.push(Refused {
                    path: item.path.clone(),
                    reason: reason.clone(),
                });
                let why = format!("left alone: {}: {reason}", item.path.display());
                return (nothing(&why), Vec::new(), None, refused);
            }
            Err(failure) => {
                let reason = format!("left alone: {}: {}", failure.path.display(), failure.reason);
                refused.push(Refused {
                    path: failure.path,
                    reason: failure.reason,
                });
                return (nothing(&reason), Vec::new(), None, refused);
            }
        }
    }
    if largest > most {
        let reason = format!(
            "a file of {largest} bytes is larger than a batch or a day's cap ({most} bytes, \
             [prune] incremental_batch_gib and incremental_day_gib)"
        );
        return (nothing(&reason), Vec::new(), None, refused);
    }
    // The descriptor-anchored walk beside main's planner: it can
    // only remove candidates. A veto of either walk leaves the target alone;
    // else only what both walks found is selected.
    let walk = sweep_walk(&entry.target);
    // A walk that failed vetoes first: its real refusals (the failing path
    // and cause) go into the plan and the worker event as they are, not as
    // a generic "not found" for each candidate that it never reached.
    if let Some(why) = walk.veto.clone() {
        merge_refused(&mut refused, walk.refused);
        let reason = format!("left alone: {why}");
        return (nothing(&reason), Vec::new(), None, refused);
    }
    let items = match intersect(items, &mut refused, walk) {
        Ok(items) => items,
        Err(why) => {
            let reason = format!("left alone: {why}");
            return (nothing(&reason), Vec::new(), None, refused);
        }
    };
    if items.is_empty() {
        return (
            nothing("no candidate passed both walks"),
            Vec::new(),
            None,
            refused,
        );
    }
    // A ferric target marker inside a candidate (another target root, or one
    // not registered yet) leaves the target alone, before anything is
    // selected (a dry run too). The lookup is descriptor-relative, fails
    // closed, and expects the candidate that was measured.
    let mut clean: Vec<PathBuf> = Vec::new();
    let mut work = Work::new(0);
    for item in &items {
        if holds_marker(&item.path, item.ids, &mut work)
            || marker_between(&entry.target, &item.path, &mut work, &mut clean)
        {
            let reason = "a ferric target marker is inside it, or it changed or could not be \
                          checked"
                .to_owned();
            refused.push(Refused {
                path: item.path.clone(),
                reason: reason.clone(),
            });
            let why = format!("left alone: {}: {reason}", item.path.display());
            return (nothing(&why), Vec::new(), None, refused);
        }
    }
    // The cap and the oversize veto again, with the bytes and the largest
    // file of only the candidates that passed BOTH walks (each bound to the
    // entry it measured): what the first measure saw of a candidate that was
    // swapped out does not decide.
    let bytes = items.iter().map(|i| i.bytes).sum();
    let Some(why) = sweep_reason(last_use_ms, cfg, bytes) else {
        return (
            nothing("recently built, and under the incremental cap"),
            Vec::new(),
            None,
            refused,
        );
    };
    let largest = items.iter().map(|i| i.largest).max().unwrap_or(0);
    if largest > most {
        let reason = format!(
            "a file of {largest} bytes is larger than a batch or a day's cap ({most} bytes, \
             [prune] incremental_batch_gib and incremental_day_gib)"
        );
        return (nothing(&reason), Vec::new(), None, refused);
    }
    (Action::Trim, items, Some(why), refused)
}

fn plan_one(
    home: &Home,
    entry: &Entry,
    cfg: &Config,
    hints: Option<&Hints>,
    options: &Options,
) -> Plan {
    let stamp = target::use_stamp_with_mtime(home, &entry.id);
    let last_use_ms = effective_last_use_ms(entry, stamp.map(|(_, mtime)| mtime));
    let (managed, managed_ids) = match managed(entry, cfg, hints, true) {
        Ok((evidence, ids)) => (Ok(evidence), Some(ids)),
        Err(why) => (Err(why), None),
    };
    if options.incremental {
        let (action, items, why, refused) = plan_incremental(entry, cfg, &managed, last_use_ms);
        let bytes = items.iter().map(|i| i.bytes).sum();
        return Plan {
            id: entry.id.clone(),
            target: entry.target.clone(),
            worktree: entry.worktree.clone(),
            managed,
            action,
            items,
            why,
            refused,
            bytes,
            seen: Seen {
                state: entry.state.clone(),
                managed_ids,
            },
        };
    }
    let explicit = options.target.is_some();
    let nothing = |reason: &str| Action::Nothing {
        reason: reason.to_owned(),
    };
    let (action, items) = if entry.pending.is_some() || entry.state != "active" {
        (nothing(&pending_plan_reason(entry)), Vec::new())
    } else {
        match &managed {
            Err(why) => (nothing(&format!("unmanaged ({why})")), Vec::new()),
            Ok(Evidence::Hints(State::Surplus)) => (Action::Delete, Vec::new()),
            Ok(Evidence::Hints(State::Recyclable)) => {
                (Action::Trim, trim_items(&entry.target, cfg, true))
            }
            Ok(Evidence::Hints(State::Live | State::Unknown)) => {
                (Action::Trim, trim_items(&entry.target, cfg, false))
            }
            Ok(Evidence::Hints(state @ (State::Busy | State::Failed))) => (
                nothing(&format!("hint {state:?}").to_lowercase()),
                Vec::new(),
            ),
            Ok(Evidence::ManagedRoots) => {
                let idle_ms = now_ms().saturating_sub(last_use_ms);
                let idle_enough = idle_ms >= cfg.prune.delete_idle_days.saturating_mul(86_400_000);
                if explicit && options.delete && idle_enough {
                    (Action::Delete, Vec::new())
                } else {
                    (Action::Trim, trim_items(&entry.target, cfg, false))
                }
            }
        }
    };
    let action = match action {
        Action::Trim if items.is_empty() => nothing("nothing to trim"),
        other => other,
    };
    let bytes = match action {
        Action::Delete => allocated(&entry.target),
        Action::Trim => items.iter().map(|i| i.bytes).sum(),
        Action::Nothing { .. } => 0,
    };
    Plan {
        id: entry.id.clone(),
        target: entry.target.clone(),
        worktree: entry.worktree.clone(),
        managed,
        action,
        items,
        why: None,
        refused: Vec::new(),
        bytes,
        seen: Seen {
            state: entry.state.clone(),
            managed_ids,
        },
    }
}

#[cfg(any(test, debug_assertions))]
type CargoLock = (PathBuf, File);
#[cfg(any(test, debug_assertions))]
type CargoLockPath = (PathBuf, (u64, u64));

#[cfg(any(test, debug_assertions))]
struct HeldLocks {
    locks: Vec<CargoLock>,
}

#[cfg(test)]
impl HeldLocks {
    /// The check just before the record. It scans the target again:
    /// `Ok(false)` when there is a `.cargo-lock` where there was none, in a
    /// directory that had none or in one that is new. Each held lock name
    /// must still lead to the file that is held (an error if not). The scan
    /// and each look are charged to `work`.
    fn recheck(&self, root: &crate::fsat::Dir, work: &mut Work) -> io::Result<bool> {
        let (seen, _) = cargo_lock_paths(root, work, Some(CARGO_LOCK_CAP))?;
        if seen
            .iter()
            .any(|(rel, _)| !self.locks.iter().any(|(held, _)| held == rel))
        {
            return Ok(false);
        }
        held_names_unchanged(root, &self.locks, work)?;
        Ok(true)
    }
}

#[cfg(any(test, debug_assertions))]
/// No `.cargo-lock` is in any of the directories `absent` (relative to
/// `root`). With `work`, each directory that is checked is charged to it.
fn none_appeared_in(
    root: &crate::fsat::Dir,
    absent: &[PathBuf],
    mut work: Option<&mut Work>,
) -> io::Result<bool> {
    for rel in absent {
        if let Some(work) = work.as_deref_mut() {
            work.charge(1)?;
        }
        let child;
        let dir = if rel.as_os_str().is_empty() {
            root
        } else {
            child = cargo_lock_dir(root, rel)?;
            &child
        };
        if dir.stat(OsStr::new(".cargo-lock"))?.is_some() {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(any(test, debug_assertions))]
/// Takes the profile locks without waiting. `Ok(None)` means Cargo holds a lock.
fn cargo_lock_held_charged(
    root: &crate::fsat::Dir,
    work: &mut Work,
) -> io::Result<Option<HeldLocks>> {
    let (paths, _) = cargo_lock_paths(root, work, Some(CARGO_LOCK_CAP))?;
    let mut locks = Vec::new();
    for (rel, ids) in paths {
        let child;
        let dir = if rel.as_os_str().is_empty() {
            root
        } else {
            child = cargo_lock_dir(root, &rel)?;
            &child
        };
        let file = dir
            .open_existing(OsStr::new(".cargo-lock"), false)?
            .ok_or_else(cargo_lock_changed)?;
        if cargo_lock_ids(&file)? != ids {
            return Err(cargo_lock_changed());
        }
        match file.try_lock() {
            Ok(()) => locks.push((rel, file)),
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
    Ok(Some(HeldLocks { locks }))
}

#[cfg(any(test, debug_assertions))]
/// Whether Cargo holds a `.cargo-lock` of the target: each lock is probed
/// and let go at once.
fn cargo_lock_probe(root: &crate::fsat::Dir, work: &mut Work) -> io::Result<bool> {
    cargo_lock_probe_hooked(root, work, &mut || {})
}

#[cfg(any(test, debug_assertions))]
/// [`cargo_lock_probe`], with `hook` called between the scan and the probes
/// (the contract tests change the files there). Each probe is charged to
/// `work`. A lock file that is gone, or is another file than the scanned
/// one, is an error: the target is never taken as unlocked on a guess.
fn cargo_lock_probe_hooked(
    root: &crate::fsat::Dir,
    work: &mut Work,
    hook: &mut dyn FnMut(),
) -> io::Result<bool> {
    let (paths, absent) = cargo_lock_paths(root, work, None)?;
    hook();
    for (rel, ids) in paths {
        work.charge(1)?;
        let child;
        let dir = if rel.as_os_str().is_empty() {
            root
        } else {
            child = cargo_lock_dir(root, &rel)?;
            &child
        };
        let file = dir
            .open_existing(OsStr::new(".cargo-lock"), false)?
            .ok_or_else(cargo_lock_changed)?;
        if cargo_lock_ids(&file)? != ids {
            return Err(cargo_lock_changed());
        }
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(true),
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
    // A lock that was created in a directory after the scan looked there.
    if !none_appeared_in(root, &absent, Some(work))? {
        return Err(cargo_lock_changed());
    }
    Ok(false)
}

#[cfg(any(test, debug_assertions))]
/// The most `.cargo-lock` files that a trim or a delete holds.
const CARGO_LOCK_CAP: usize = 256;

#[cfg(any(test, debug_assertions))]
fn cargo_lock_changed() -> io::Error {
    io::Error::other("the .cargo-lock files changed after the scan")
}

#[cfg(any(test, debug_assertions))]
fn cargo_lock_ids(file: &File) -> io::Result<(u64, u64)> {
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

#[cfg(test)]
fn verify_cargo_locks(
    aside: &crate::fsat::Dir,
    work: &mut Work,
    held: &[CargoLock],
) -> io::Result<()> {
    verify_cargo_locks_hooked(aside, work, held, &mut || {})
}

#[cfg(test)]
/// [`verify_cargo_locks`], with `hook` called between the scan and the
/// comparison (the contract tests change the files there). The directories
/// that had no lock in the scan are checked again after it, each charged to
/// `work`: a lock that was created during the scan fails the check.
fn verify_cargo_locks_hooked(
    aside: &crate::fsat::Dir,
    work: &mut Work,
    held: &[CargoLock],
    hook: &mut dyn FnMut(),
) -> io::Result<()> {
    let (seen, absent) = cargo_lock_paths(aside, work, Some(CARGO_LOCK_CAP))?;
    hook();
    if seen.len() != held.len() {
        return Err(cargo_lock_changed());
    }
    for ((rel, ids), (held_rel, file)) in seen.iter().zip(held) {
        if rel != held_rel || *ids != cargo_lock_ids(file)? {
            return Err(cargo_lock_changed());
        }
    }
    if !none_appeared_in(aside, &absent, Some(work))? {
        return Err(cargo_lock_changed());
    }
    // Each held lock is looked up by its name once more, after the scan:
    // the name still leads to the file that is held.
    held_names_unchanged(aside, held, work)
}

#[cfg(test)]
/// Each held lock name, looked up in `root`, still leads to the file that is
/// held. A name that is gone, or leads to another file, is an error. Each
/// lookup is charged to `work`.
fn held_names_unchanged(
    root: &crate::fsat::Dir,
    held: &[CargoLock],
    work: &mut Work,
) -> io::Result<()> {
    for (rel, file) in held {
        work.charge(1)?;
        let child;
        let dir = if rel.as_os_str().is_empty() {
            root
        } else {
            child = cargo_lock_dir(root, rel)?;
            &child
        };
        let stat = dir
            .stat(OsStr::new(".cargo-lock"))?
            .ok_or_else(cargo_lock_changed)?;
        if stat.ids != cargo_lock_ids(file)? {
            return Err(cargo_lock_changed());
        }
    }
    Ok(())
}

#[cfg(test)]
/// The identity of the directory `rel` below the open dir `root`, opened one
/// plain name at a time. An empty `rel` is `root` itself.
fn ids_below(root: &crate::fsat::Dir, rel: &Path) -> io::Result<(u64, u64)> {
    let mut names = Vec::new();
    for part in rel.components() {
        match part {
            std::path::Component::Normal(name) => names.push(name),
            std::path::Component::CurDir => {}
            _ => return Err(io::Error::other("not a plain path below the target")),
        }
    }
    let Some((first, rest)) = names.split_first() else {
        return root.self_stat().map(|stat| stat.ids);
    };
    let dir = rest
        .iter()
        .try_fold(root.child(first)?, |dir, name| dir.child(name))?;
    dir.self_stat().map(|stat| stat.ids)
}

#[cfg(any(test, debug_assertions))]
/// The device that a check saw. (Debug builds, the contract tests: the fault
/// `fault` makes it another one.)
fn seen_device(device: u64, fault: &str) -> u64 {
    #[cfg(debug_assertions)]
    if crate::fault::active(fault) {
        return device ^ 1;
    }
    let _ = fault;
    device
}

/// The directory `rel` below `root`, opened one name at a time. Each directory
/// that is opened must be on the device of `root`.
#[cfg(any(test, debug_assertions))]
fn cargo_lock_dir(root: &crate::fsat::Dir, rel: &Path) -> io::Result<crate::fsat::Dir> {
    cargo_lock_dir_on(root, rel, root.self_stat()?.ids.0)
}

/// [`cargo_lock_dir`], with the device of `root` that the caller has read.
#[cfg(any(test, debug_assertions))]
fn cargo_lock_dir_on(
    root: &crate::fsat::Dir,
    rel: &Path,
    root_device: u64,
) -> io::Result<crate::fsat::Dir> {
    let mut dir_at = 0usize;
    let mut on_device = |dir: crate::fsat::Dir| -> io::Result<crate::fsat::Dir> {
        let mut seen = seen_device(dir.self_stat()?.ids.0, "lock-open-other-device");
        if dir_at > 0 {
            seen = seen_device(seen, "lock-open-other-device-late");
        }
        dir_at += 1;
        if seen != root_device {
            return Err(io::Error::other("a mount point is in the target"));
        }
        Ok(dir)
    };
    let mut parts = rel.iter();
    let first = parts
        .next()
        .ok_or_else(|| io::Error::other("expected a directory below the target"))?;
    let mut dir = on_device(root.child(first)?)?;
    for name in parts {
        dir = on_device(dir.child(name)?)?;
    }
    Ok(dir)
}

/// Finds the lock names and identities in the target root and at depths 1 to
/// 3, and the directories that have none. Check the cap (when there is
/// one) before opening the lock files. Charge directory listings to `work`.
#[cfg(any(test, debug_assertions))]
fn cargo_lock_paths(
    root: &crate::fsat::Dir,
    work: &mut Work,
    cap: Option<usize>,
) -> io::Result<(Vec<CargoLockPath>, Vec<PathBuf>)> {
    let mut locks = Vec::new();
    let mut absent = Vec::new();
    let mut dirs = 0;
    // The scan stays on the device of the root.
    let root_device = root.self_stat()?.ids.0;
    let mut level: Vec<PathBuf> = vec![PathBuf::new()];
    for depth in 0..=3 {
        let mut next = Vec::new();
        for rel in level {
            let child;
            let dir = if depth == 0 {
                root
            } else {
                child = cargo_lock_dir_on(root, &rel, root_device)?;
                &child
            };
            if let Some(stat) = dir.stat(OsStr::new(".cargo-lock"))? {
                // The lock file is on the device of the root, too.
                if seen_device(stat.ids.0, "lock-file-other-device") != root_device {
                    return Err(io::Error::other("a mount point is in the target"));
                }
                if cap.is_some_and(|cap| locks.len() == cap) {
                    return Err(io::Error::other("too many locks to hold"));
                }
                locks.push((rel.clone(), stat.ids));
            } else {
                absent.push(rel.clone());
            }
            if depth == 3 {
                continue;
            }
            // Streamed: each entry is checked as it is read, and only the
            // dirs are kept.
            #[cfg(debug_assertions)]
            let fail_read = crate::fault::active("lock-scan-readdir-error");
            #[cfg(not(debug_assertions))]
            let fail_read = false;
            work.visit_checked(dir, fail_read, &mut |name| {
                // (Debug builds, the contract tests: an error from the
                // visitor after a good open.)
                #[cfg(debug_assertions)]
                if crate::fault::active("lock-scan-list-error") {
                    return Err(io::Error::other("injected listing error"));
                }
                match dir.stat(name)? {
                    Some(st) if st.is_dir && !st.is_link => {
                        if seen_device(st.ids.0, "lock-scan-other-device") != root_device {
                            return Err(io::Error::other("a mount point is in the target"));
                        }
                        next.push(rel.join(name));
                    }
                    // A lock file that the listing sees is on the device of the
                    // root, too.
                    Some(st)
                        if name == OsStr::new(".cargo-lock")
                            && seen_device(st.ids.0, "lock-listed-file-other-device")
                                != root_device =>
                    {
                        return Err(io::Error::other("a mount point is in the target"));
                    }
                    _ => {}
                }
                Ok(())
            })?;
        }
        dirs += next.len();
        if dirs > 50_000 {
            return Err(io::Error::other("too many directories to check"));
        }
        level = next;
    }
    locks.sort_unstable();
    Ok((locks, absent))
}

/// Opens `path` for reading without blocking (`O_NONBLOCK`: a FIFO with no
/// writer can't hang a pruner that holds the locks) and never through a
/// symlink (`O_NOFOLLOW`), and requires a regular file. `Ok(None)`: no
/// such entry.
///
/// # Errors
///
/// It can't be opened, or it isn't a regular file.
pub(crate) fn open_regular(path: &Path) -> io::Result<Option<File>> {
    use std::os::unix::fs::OpenOptionsExt as _;
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !file.metadata()?.is_file() {
        return Err(io::Error::other(format!(
            "{} isn't a regular file",
            path.display()
        )));
    }
    Ok(Some(file))
}

#[cfg(test)]
impl Work {
    /// One step down a candidate's chain: `name` of `base` is a real dir that
    /// stays the same dir while it is opened, and (in a sweep) holds no ferric
    /// target marker: listed once per identity and mtime, and still at its
    /// name after the read. A dir whose time changed since it was listed is
    /// listed again.
    fn step(
        base: &crate::fsat::Dir,
        name: &std::ffi::OsStr,
        at: &Path,
        sweep: bool,
        expected: Option<(u64, u64)>,
        clean: &mut Vec<((u64, u64), SystemTime)>,
        work: &mut Work,
    ) -> Result<crate::fsat::Dir, String> {
        let st = match base.stat(name) {
            Ok(Some(st)) if st.is_dir && !st.is_link => st,
            Ok(_) => return Err(format!("{} is not a real dir", at.display())),
            Err(e) => return Err(format!("{} can't be read: {e}", at.display())),
        };
        let child = base
            .child(name)
            .map_err(|e| format!("{} can't be opened: {e}", at.display()))?;
        let own = child
            .self_stat()
            .map_err(|e| format!("{} can't be read: {e}", at.display()))?;
        if own.ids != st.ids {
            return Err(format!("{} changed while it was opened", at.display()));
        }
        if expected.is_some_and(|ids| own.ids != ids) {
            return Err(format!("{} is not the dir that was checked", at.display()));
        }
        if sweep && !clean.contains(&(own.ids, own.mtime)) {
            let mut marker = false;
            let listed = work.visit(&child, &mut |entry| {
                if is_marker_name(entry) {
                    marker = true;
                    return Err(io::Error::other("a ferric target marker"));
                }
                Ok(())
            });
            if marker {
                return Err(format!("a ferric target marker is in {}", at.display()));
            }
            listed.map_err(|error| format!("{} can't be listed: {error}", at.display()))?;
            // Still the same dir at its name after the read.
            match base.stat(name) {
                Ok(Some(now)) if now.ids == st.ids && now.mtime == own.mtime => {}
                _ => return Err(format!("{} changed while it was listed", at.display())),
            }
            clean.push((own.ids, own.mtime));
        }
        Ok(child)
    }
}

/// Reports [`Outcome::DeleteOff`] without applying the plan.
#[must_use]
pub fn apply(
    home: &Home,
    cfg: &Config,
    hints: Option<&Hints>,
    plan: &Plan,
    in_use: InUse<'_>,
) -> Outcome {
    let _ = (home, cfg, hints, plan, in_use);
    Outcome::DeleteOff
}

/// Like [`apply`], reports [`Outcome::DeleteOff`] without using the pacer.
pub fn apply_paced(
    home: &Home,
    cfg: &Config,
    hints: Option<&Hints>,
    plan: &Plan,
    in_use: InUse<'_>,
    pacer: &mut Pacer<'_>,
) -> Outcome {
    let _ = (home, cfg, hints, plan, in_use, pacer);
    Outcome::DeleteOff
}

#[cfg(test)]
enum ClearFailure {
    LeaseUnavailable,
    LeaseBusy,
}

#[cfg(test)]
impl ClearFailure {
    fn note(self, pending: &Pending) -> String {
        let sweeping = matches!(pending, Pending::Sweeping { .. });
        let whole = matches!(pending, Pending::Claiming { previous, .. } if matches!(**previous, Pending::Deleting { .. }));
        let recovery = if sweeping || whole {
            "leaves it"
        } else {
            "checks it again"
        };
        match self {
            Self::LeaseUnavailable => format!(
                "the lease could not be taken, so a record may remain; recovery {recovery}. \
                 {CLEAR_DOC}"
            ),
            Self::LeaseBusy => format!(
                "the lease is busy, so a record may remain; recovery {recovery}. {CLEAR_DOC}"
            ),
        }
    }
}

#[cfg(test)]
const CLAIM_ENTRY: &str = "copy";
#[cfg(test)]
const CLAIM_PREFIX: &str = ".ferric-claim-";
#[cfg(test)]
const TRIM_CLAIM_PREFIX: &str = ".ferric-claim-v2-";

/// The cause of a held copy: a fixed vocabulary, with no path and no system
/// error text. The record stores one code per held copy; counts come only
/// from those codes, never from the text of the held reason.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cause {
    Changed,
    NameTaken,
    NameUnchecked,
    RenameBackFailed,
    ParentNotSynced,
}

impl Cause {
    fn code(self) -> &'static str {
        match self {
            Cause::Changed => "changed",
            Cause::NameTaken => "name_taken",
            Cause::NameUnchecked => "name_unchecked",
            Cause::RenameBackFailed => "rename_back_failed",
            Cause::ParentNotSynced => "parent_not_synced",
        }
    }

    fn from_code(code: &str) -> Option<Cause> {
        [
            Cause::Changed,
            Cause::NameTaken,
            Cause::NameUnchecked,
            Cause::RenameBackFailed,
            Cause::ParentNotSynced,
        ]
        .into_iter()
        .find(|cause| cause.code() == code)
    }
}

#[cfg(test)]
enum Landed {
    /// The new record is on disk (read back), but its directory sync failed.
    NotDurable(io::Error),
    /// The new record is not on disk: what the registry holds, and why.
    Missed(target::Observed, io::Error),
}

#[cfg(test)]
fn failed_attempts(saw_new: Option<io::Error>, last: Option<target::WriteFailed>) -> Landed {
    if let Some(error) = saw_new {
        return Landed::NotDurable(error);
    }
    match last {
        Some(failed) if failed.observed == target::Observed::New => {
            Landed::NotDurable(failed.error)
        }
        Some(failed) => Landed::Missed(failed.observed, failed.error),
        None => Landed::Missed(
            target::Observed::Unreadable("the record write did not run".to_owned()),
            io::Error::other("no record write was attempted"),
        ),
    }
}

#[cfg(test)]
enum TrimAsideError {
    Changed,
    MarkerCheck,
    Read,
}

#[cfg(test)]
fn verify_live_trim_aside_hooked(
    dir: &crate::fsat::Dir,
    name: &OsStr,
    expected: (u64, u64),
    work: &mut Work,
    hook: &mut dyn FnMut(&str),
) -> Result<(), TrimAsideError> {
    verify_trim_aside_hooked(dir, name, expected, work, false, hook)
}

#[cfg(test)]
fn verify_trim_aside_hooked(
    dir: &crate::fsat::Dir,
    name: &OsStr,
    expected: (u64, u64),
    work: &mut Work,
    stream: bool,
    hook: &mut dyn FnMut(&str),
) -> Result<(), TrimAsideError> {
    let Some(st) = dir.stat(name).map_err(|_| TrimAsideError::Read)? else {
        return Err(TrimAsideError::Changed);
    };
    if st.ids != expected {
        return Err(TrimAsideError::Changed);
    }
    if st.is_dir && !st.is_link && marker_through(dir, name, Some(expected), work, hook, stream) {
        return Err(TrimAsideError::MarkerCheck);
    }
    Ok(())
}

#[cfg(test)]
/// The outcome of a trim: whether any item was deleted in whole or in part
/// (`removed`), how many wait for the day's cap and why (`deferred`), the
/// failures and the items refused before deletion. A refused item frees no
/// bytes; it stays aside with the record.
fn trim_outcome(
    items: usize,
    bytes: u64,
    removed: bool,
    deferred: Option<(usize, String)>,
    failures: &[(&Path, &str)],
    refused: &[(&Path, &str)],
) -> Outcome {
    let list = |entries: &[(&Path, &str)]| {
        entries
            .iter()
            .map(|(path, why)| format!("{}: {why}", path.display()))
            .collect::<Vec<_>>()
            .join("; ")
    };
    let waiting = deferred
        .as_ref()
        .map(|(count, why)| format!("{count} of {items} items wait aside: {why}"));
    if failures.is_empty() && refused.is_empty() {
        return match waiting {
            Some(reason) => Outcome::Deferred { bytes, reason },
            None => Outcome::Done { bytes },
        };
    }
    if failures.is_empty() {
        let stay = format!(
            "{} of {items} items stay aside: {}",
            refused.len(),
            list(refused)
        );
        // Nothing was deleted and nothing failed after it started: the copies
        // stay aside with the record.
        if waiting.is_none() && !removed {
            return Outcome::Skipped { reason: stay };
        }
        // The day's cap stop stays in the outcome, with the refused items.
        if let Some(waiting) = waiting {
            return Outcome::Deferred {
                bytes,
                reason: format!("{waiting}; {stay}"),
            };
        }
    }
    let not_trimmed: Vec<(&Path, &str)> = failures.iter().chain(refused).copied().collect();
    let count = not_trimmed.len();
    let also = waiting
        .as_ref()
        .map_or_else(String::new, |waiting| format!("; {waiting}"));
    if removed || bytes > 0 {
        Outcome::Partial {
            bytes,
            error: format!(
                "{count} of {items} items not trimmed: {}{also}",
                list(&not_trimmed)
            ),
        }
    } else {
        Outcome::Failed {
            error: format!(
                "{count} of {items} items not trimmed ({bytes} bytes freed): {}{also}",
                list(&not_trimmed)
            ),
        }
    }
}

/// Reports [`Outcome::DeleteOff`] for each selected pending record.
#[must_use]
pub fn finish_leftovers(
    home: &Home,
    cfg: &Config,
    options: &Options,
    in_use: InUse<'_>,
) -> Vec<(PathBuf, Outcome)> {
    finish_leftovers_paced(home, cfg, options, in_use, &mut Pacer::unlimited())
}

/// Like [`finish_leftovers`], leaves each pending record unchanged.
#[must_use]
pub fn finish_leftovers_paced(
    home: &Home,
    cfg: &Config,
    options: &Options,
    in_use: InUse<'_>,
    pacer: &mut Pacer<'_>,
) -> Vec<(PathBuf, Outcome)> {
    let only = options
        .target
        .as_ref()
        .map(|t| t.canonicalize().unwrap_or_else(|_| t.clone()));
    let _ = (cfg, in_use, pacer);
    let mut done = Vec::new();
    for entry in target::list(home) {
        if only.as_ref().is_some_and(|t| &entry.target != t) {
            continue;
        }
        if entry.pending.is_some() {
            done.push((entry.target, Outcome::DeleteOff));
        }
    }
    done
}

#[must_use]
pub fn sweep_supported() -> bool {
    // Debug builds only: act as another OS (the gate's own test).
    if crate::fault::active("prune-os-unsupported") {
        return false;
    }
    // Debug builds only: the contract tests of the prune steps run on
    // Linux CI too. Release builds never read the fault.
    cfg!(target_os = "macos") || crate::fault::active("prune-any-os")
}

/// Print a plan. A removal request returns [`DeleteOff`].
///
/// # Errors
///
/// Output can't be written.
pub fn run(
    home: &Home,
    cfg: &Config,
    options: &Options,
    apply_it: bool,
    json: bool,
    in_use: InUse<'_>,
    gc: &dyn Fn() -> Option<serde_json::Value>,
) -> anyhow::Result<std::process::ExitCode> {
    if apply_it {
        return Err(anyhow::Error::new(DeleteOff));
    }
    let _ = (in_use, gc);
    // The incremental sweep (the background worker, and `prune
    // --incremental`) never runs the live hints provider: it plans on
    // `managed_roots` evidence only (the leases still guard every target),
    // so the detached worker never waits on, or stops, a provider child.
    let hints = if options.incremental {
        None
    } else {
        crate::hints::load_for_prune(cfg)
    };
    let (limits, warnings) = Limits::from_config(&cfg.prune);
    if options.incremental && !warnings.is_empty() {
        for warning in &warnings {
            eprintln!("ferric: {warning}");
        }
        crate::events::emit(
            home,
            "prune.limits_held",
            serde_json::json!({ "warnings": warnings }),
        );
    }
    let plans = plan(home, cfg, hints.as_ref(), options);
    // A plan-only incremental pass (the default: deletion is off) reports
    // each target's plan: every candidate dir with its bytes, and every
    // refused path with its reason.
    if options.incremental {
        for p in &plans {
            crate::events::emit(
                home,
                "prune.incremental_plan",
                serde_json::json!({
                    "target": p.target.to_string_lossy(),
                    "action": p.action,
                    "why": p.why,
                    "candidates": p.items.iter().map(|i| serde_json::json!({ "path": i.path.to_string_lossy(), "bytes": i.bytes, "files": i.files })).collect::<Vec<_>>(),
                    "refused": p.refused,
                    "delete": false,
                }),
            );
        }
    }
    // The limits, and what today used (a dry run reads the record only).
    let limits_json = options.incremental.then(|| {
        let today = {
            let now = crate::events::now_ms();
            let (ledger, _) = crate::pace::Ledger::load(home, now);
            if ledger.day == now / 86_400_000 {
                ledger.bytes
            } else {
                0
            }
        };
        serde_json::json!({
            "batch_bytes": limits.batch_bytes,
            "pause_secs": limits.pause.as_secs(),
            "day_bytes": limits.day_bytes,
            "today_bytes": today,
            "allowance": cfg.prune.incremental_limits_allowance,
        })
    });
    if json {
        let plans_json: Vec<serde_json::Value> = plans
            .iter()
            .map(|p| {
                serde_json::json!({
                    "target": p.target,
                    "worktree": p.worktree,
                    "managed": match &p.managed { Ok(e) => serde_json::json!({"evidence": e}), Err(why) => serde_json::json!({"unmanaged": why}) },
                    "action": p.action,
                    "why": p.why,
                    "refused": p.refused,
                    "items": p.items,
                    "bytes": p.bytes,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "applied": apply_it,
                "notice": DeleteOff.to_string(),
                "plans": plans_json,
                "leftovers": [],
                "results": [],
                "gc": null,
                "limits": limits_json,
            }))?
        );
        return Ok(std::process::ExitCode::SUCCESS);
    }
    println!("Plan only. Nothing will be deleted. {DeleteOff}");
    if let Some(l) = &limits_json {
        let gib = |key: &str| l[key].as_u64().unwrap_or(0) as f64 / f64::from(1u32 << 30);
        println!(
            "limits: batches of at most {:.1} GiB, a pause of {} s after each, at most {:.1} GiB \
             a UTC day ({:.1} GiB used today)",
            gib("batch_bytes"),
            l["pause_secs"],
            gib("day_bytes"),
            gib("today_bytes"),
        );
    }
    for p in &plans {
        let action = match &p.action {
            Action::Delete => "delete".to_owned(),
            Action::Trim => format!("trim {} items", p.items.len()),
            Action::Nothing { reason } => format!("nothing: {reason}"),
        };
        let why = p
            .why
            .as_deref()
            .map_or_else(String::new, |why| format!(" ({why})"));
        println!(
            "{}: {action}, {} bytes (upper bound){why}",
            p.target.display(),
            p.bytes
        );
        for i in p.items.iter().filter(|i| i.files.is_some()) {
            println!(
                "  candidate {}: {} bytes, {} files",
                i.path.to_string_lossy().escape_debug(),
                i.bytes,
                i.files.unwrap_or(0)
            );
        }
        for r in &p.refused {
            println!(
                "  refused {}: {}",
                r.path.to_string_lossy().escape_debug(),
                r.reason
            );
        }
    }
    Ok(std::process::ExitCode::SUCCESS)
}

#[cfg(test)]
mod trim_claim;

#[cfg(test)]
mod tests {
    use super::{ClearFailure, Outcome, Pending, Work, trim_outcome};
    use std::path::Path;

    #[test]
    fn a_trim_reports_the_day_cap_stop_with_a_refused_item() {
        let refused = [(Path::new("/t/a"), "the aside isn't the renamed entry")];
        let outcome = trim_outcome(
            2,
            0,
            false,
            Some((1, "the day cap".to_owned())),
            &[],
            &refused,
        );
        assert!(
            matches!(&outcome, Outcome::Deferred { reason, .. }
                if reason.contains("the day cap") && reason.contains("/t/a")),
            "{outcome:?}"
        );
    }

    #[test]
    fn a_trim_reports_partial_for_a_removed_empty_item_and_a_kept_item() {
        let refused = [(Path::new("/t/a"), "the aside isn't the renamed entry")];
        let outcome = trim_outcome(2, 0, true, None, &[], &refused);
        assert!(
            matches!(&outcome, Outcome::Partial { bytes: 0, .. }),
            "{outcome:?}"
        );
    }

    #[test]
    fn a_trim_keeps_the_day_cap_reason_when_a_removal_fails() {
        let failed = [(Path::new("/t/a"), "delete the aside: an error")];
        let outcome = trim_outcome(
            2,
            5,
            false,
            Some((1, "the day cap".to_owned())),
            &failed,
            &[],
        );
        assert!(
            matches!(&outcome, Outcome::Partial { error, .. } if error.contains("the day cap")),
            "{outcome:?}"
        );
    }

    #[test]
    fn a_trim_reports_only_refused_items_as_a_skip() {
        let refused = [(Path::new("/t/a"), "the aside isn't the renamed entry")];
        let outcome = trim_outcome(1, 0, false, None, &[], &refused);
        assert!(
            matches!(&outcome, Outcome::Skipped { reason } if reason.contains("1 of 1 items stay aside")),
            "{outcome:?}"
        );
    }

    #[test]
    fn a_trim_reports_a_refused_item_next_to_a_deleted_one_as_partial() {
        let refused = [(Path::new("/t/a"), "the aside isn't the renamed entry")];
        let outcome = trim_outcome(2, 10, true, None, &[], &refused);
        assert!(
            matches!(&outcome, Outcome::Partial { bytes: 10, error } if error.contains("1 of 2 items not trimmed")),
            "{outcome:?}"
        );
    }
    use crate::fsat::Dir;
    use std::ffi::OsStr;
    use std::fs;

    #[test]
    fn completed_reads_count_even_when_a_listing_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        for name in ["first", "second"] {
            fs::write(root.join(name), b"").unwrap();
        }
        let dir = Dir::open(&root).unwrap();
        let mut work = Work::new(2);
        let error = work.visit_checked(&dir, true, &mut |_| Ok(())).unwrap_err();
        assert_eq!(error.raw_os_error(), Some(libc::EIO));
        work.list(&dir).expect_err("the first read used one entry");
        let used = work.used;
        work.visit(&dir, &mut |_| panic!("the budget is exhausted"))
            .unwrap_err();
        // No further entry is read or charged once the budget is spent.
        work.list(&dir).unwrap_err();
        assert_eq!(work.used, used);
    }

    #[test]
    fn an_ancestor_listing_stops_at_the_first_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let base = Dir::open(&root).unwrap();
        let marker = crate::target::MARKER;
        let path = root.join("profile");
        fs::create_dir(&path).unwrap();
        fs::write(path.join(marker), b"").unwrap();
        let dir = base.child(OsStr::new("profile")).unwrap();
        // The listing order depends on the file system: add entries until
        // at least one is listed after the marker.
        let reads = (0..512)
            .find_map(|index| {
                fs::write(path.join(format!("tail-{index}")), b"").unwrap();
                let entries = dir.entries().unwrap();
                let reads = entries
                    .iter()
                    .position(|(name, _)| name.as_os_str() == OsStr::new(marker))
                    .unwrap()
                    + 1;
                (reads < entries.len()).then_some(reads)
            })
            .expect("an entry is listed after the marker");
        let mut work = Work::new(reads as u64);
        let error = Work::step(
            &base,
            OsStr::new("profile"),
            &path,
            true,
            None,
            &mut Vec::new(),
            &mut work,
        )
        .expect_err("a marker vetoes the ancestor");
        assert!(error.contains("a ferric target marker"), "{error}");
        assert_eq!(work.used, reads as u64);
    }

    #[test]
    fn a_lock_probe_fails_closed_on_a_lock_that_changed_or_is_gone() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let lock = root.join("p0/.cargo-lock");
        fs::create_dir_all(root.join("p0")).unwrap();
        fs::write(&lock, b"").unwrap();
        let dir = Dir::open(&root).unwrap();
        // Nothing changes: unlocked.
        assert!(!super::cargo_lock_probe(&dir, &mut Work::new(0)).unwrap());
        // Another file under the name: an error, never "unlocked". (The
        // first file stays open, so the new file cannot reuse its inode.)
        let first = fs::File::open(&lock).unwrap();
        let error = super::cargo_lock_probe_hooked(&dir, &mut Work::new(0), &mut || {
            fs::remove_file(&lock).unwrap();
            fs::write(&lock, b"").unwrap();
        });
        drop(first);
        assert!(error.is_err());
        // The file is gone: the same.
        fs::write(&lock, b"").unwrap();
        let error = super::cargo_lock_probe_hooked(&dir, &mut Work::new(0), &mut || {
            fs::remove_file(&lock).unwrap();
        });
        assert!(error.is_err());
    }

    #[test]
    fn a_lock_created_in_a_scanned_directory_fails_the_probe_and_the_verify() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("p0")).unwrap();
        fs::create_dir_all(root.join("p1")).unwrap();
        fs::write(root.join("p0/.cargo-lock"), b"").unwrap();
        let dir = Dir::open(&root).unwrap();
        let appears = || fs::write(root.join("p1/.cargo-lock"), b"").unwrap();
        // The probe: p1 had no lock when it was scanned.
        let error = super::cargo_lock_probe_hooked(&dir, &mut Work::new(0), &mut || appears());
        assert!(error.is_err());
        fs::remove_file(root.join("p1/.cargo-lock")).unwrap();
        // The verify of the renamed copy: the same.
        let held = super::cargo_lock_held_charged(&dir, &mut Work::new(0))
            .unwrap()
            .unwrap();
        let error =
            super::verify_cargo_locks_hooked(&dir, &mut Work::new(0), &held.locks, &mut || {
                appears()
            });
        assert!(error.is_err());
        fs::remove_file(root.join("p1/.cargo-lock")).unwrap();
        // Nothing appears: it passes.
        super::verify_cargo_locks(&dir, &mut Work::new(0), &held.locks).unwrap();
    }

    /// A directory with one `.cargo-lock` that is held, and the held lock.
    fn held_lock_fixture() -> (tempfile::TempDir, std::path::PathBuf, Dir, super::HeldLocks) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("p0")).unwrap();
        fs::write(root.join("p0/.cargo-lock"), b"").unwrap();
        let dir = Dir::open(&root).unwrap();
        let held = super::cargo_lock_held_charged(&dir, &mut Work::new(0))
            .unwrap()
            .unwrap();
        (tmp, root, dir, held)
    }

    #[test]
    fn a_held_lock_that_is_replaced_after_the_scan_fails_the_verify() {
        let (_tmp, root, dir, held) = held_lock_fixture();
        let lock = root.join("p0/.cargo-lock");
        // The held file matches: it passes.
        super::verify_cargo_locks(&dir, &mut Work::new(0), &held.locks).unwrap();
        // Another file takes the name after the scan. (The held file stays
        // open, so the new file cannot reuse its inode.)
        let error =
            super::verify_cargo_locks_hooked(&dir, &mut Work::new(0), &held.locks, &mut || {
                fs::remove_file(&lock).unwrap();
                fs::write(&lock, b"").unwrap();
            });
        assert!(error.is_err());
    }

    #[test]
    fn a_held_lock_that_is_removed_after_the_scan_fails_the_verify() {
        let (_tmp, root, dir, held) = held_lock_fixture();
        let lock = root.join("p0/.cargo-lock");
        // Before the removal the same call passes (the held file matches).
        super::verify_cargo_locks_hooked(&dir, &mut Work::new(0), &held.locks, &mut || {}).unwrap();
        let error =
            super::verify_cargo_locks_hooked(&dir, &mut Work::new(0), &held.locks, &mut || {
                fs::remove_file(&lock).unwrap();
            });
        assert!(error.is_err());
    }

    #[test]
    fn the_live_trim_check_lists_a_directory_before_it_looks_at_its_entries() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        for name in ["a", "b"] {
            fs::create_dir_all(root.join("copy").join(name)).unwrap();
            fs::write(root.join("copy").join(name).join("data"), b"x").unwrap();
        }
        let dir = Dir::open(&root).unwrap();
        let ids = crate::target::ids(&root.join("copy")).unwrap();
        let marker = root.join("copy/a").join(crate::target::MARKER);
        // The live check (not streamed): the directory is listed, and then
        // each entry is looked at. A marker that appears in an entry while
        // the directory was being listed is found.
        let mut seen = Vec::new();
        let error = super::verify_live_trim_aside_hooked(
            &dir,
            OsStr::new("copy"),
            ids,
            &mut Work::new(0),
            &mut |point| {
                seen.push(point.to_owned());
                if point == "listed" {
                    fs::write(&marker, b"marker").unwrap();
                }
            },
        );
        assert!(matches!(error, Err(super::TrimAsideError::MarkerCheck)));
        let listed = seen.iter().position(|point| point == "listed");
        let first_child = seen
            .iter()
            .position(|point| point.starts_with("after-child:"));
        assert!(
            listed.is_some() && (first_child.is_none() || listed < first_child),
            "{seen:?}"
        );
        // The streamed check (a recovery) never lists a directory first.
        fs::remove_file(&marker).unwrap();
        let mut seen = Vec::new();
        super::verify_trim_aside_hooked(
            &dir,
            OsStr::new("copy"),
            ids,
            &mut Work::new(0),
            true,
            &mut |point| seen.push(point.to_owned()),
        )
        .unwrap_or_else(|_| panic!("a copy with no marker passes"));
        assert!(!seen.iter().any(|point| point == "listed"), "{seen:?}");
    }

    #[test]
    fn a_lock_in_a_directory_that_is_new_before_the_verify_fails_the_verify() {
        let (_tmp, root, dir, held) = held_lock_fixture();
        super::verify_cargo_locks(&dir, &mut Work::new(0), &held.locks).unwrap();
        // A profile that the first scan never saw, with a lock in it, exists
        // before the verify scans.
        fs::create_dir_all(root.join("release")).unwrap();
        fs::write(root.join("release/.cargo-lock"), b"").unwrap();
        assert!(super::verify_cargo_locks(&dir, &mut Work::new(0), &held.locks).is_err());
        // A lock in a directory that the scan listed also fails it.
        fs::remove_file(root.join("release/.cargo-lock")).unwrap();
        let error =
            super::verify_cargo_locks_hooked(&dir, &mut Work::new(0), &held.locks, &mut || {
                fs::write(root.join("release/.cargo-lock"), b"").unwrap();
            });
        assert!(error.is_err());
    }

    #[test]
    fn the_work_that_is_kept_back_is_not_spent_by_other_counts() {
        let mut work = Work::new(10);
        work.charge(4).unwrap();
        // Six are left: 4 can be kept back, 3 more cannot.
        assert!(work.reserve(4));
        assert!(!work.reserve(3));
        // The others stop at 6: two more fit, then it is over.
        work.charge(2).unwrap();
        assert!(work.charge(1).is_err());
        // Released, the kept back entries are for the check they were for.
        let mut work = Work::new(10);
        work.charge(4).unwrap();
        assert!(work.reserve(6));
        work.release();
        work.charge(6).unwrap();
        assert!(work.charge(1).is_err());
    }

    #[test]
    fn the_recheck_before_the_record_scans_again_and_charges_each_look() {
        let (_tmp, _root, dir, held) = held_lock_fixture();
        // The scan reads 2 entries (p0, then its lock) and the held name is
        // one look more.
        assert!(held.recheck(&dir, &mut Work::new(2)).is_err());
        assert!(held.recheck(&dir, &mut Work::new(3)).unwrap());
    }

    #[test]
    fn the_recheck_before_the_record_finds_a_new_lock_and_a_changed_name() {
        let (_tmp, root, dir, held) = held_lock_fixture();
        assert!(held.recheck(&dir, &mut Work::new(0)).unwrap());
        // A lock appears in the root, which had none.
        fs::write(root.join(".cargo-lock"), b"").unwrap();
        assert!(!held.recheck(&dir, &mut Work::new(0)).unwrap());
        fs::remove_file(root.join(".cargo-lock")).unwrap();
        // A new directory appears, with a lock in it: the scan did not know
        // the directory.
        fs::create_dir_all(root.join("p1")).unwrap();
        fs::write(root.join("p1/.cargo-lock"), b"").unwrap();
        assert!(!held.recheck(&dir, &mut Work::new(0)).unwrap());
        fs::remove_file(root.join("p1/.cargo-lock")).unwrap();
        // A new directory with no lock does not matter.
        assert!(held.recheck(&dir, &mut Work::new(0)).unwrap());
        // Another file takes the name of the held lock: an error.
        fs::remove_file(root.join("p0/.cargo-lock")).unwrap();
        fs::write(root.join("p0/.cargo-lock"), b"").unwrap();
        assert!(held.recheck(&dir, &mut Work::new(0)).is_err());
    }

    #[test]
    fn each_held_lock_lookup_in_the_verify_is_charged_to_the_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("p0")).unwrap();
        fs::write(root.join("p0/.cargo-lock"), b"").unwrap();
        let dir = Dir::open(&root).unwrap();
        let held = super::cargo_lock_held_charged(&dir, &mut Work::new(0))
            .unwrap()
            .unwrap();
        // The listings use 2 entries; the look at the root (no lock) is a
        // third and the look at the held lock a fourth.
        assert!(super::verify_cargo_locks(&dir, &mut Work::new(3), &held.locks).is_err());
        super::verify_cargo_locks(&dir, &mut Work::new(4), &held.locks).unwrap();
    }

    #[test]
    fn each_lock_probe_is_charged_to_the_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("p0")).unwrap();
        fs::write(root.join("p0/.cargo-lock"), b"").unwrap();
        let dir = Dir::open(&root).unwrap();
        // The two listings use 2 entries; the probe is a third, and the
        // check of the target root (it had no lock) a fourth.
        assert!(super::cargo_lock_probe(&dir, &mut Work::new(2)).is_err());
        assert!(super::cargo_lock_probe(&dir, &mut Work::new(3)).is_err());
        assert!(!super::cargo_lock_probe(&dir, &mut Work::new(4)).unwrap());
    }

    #[test]
    fn failed_record_attempts_preserve_the_observed_state() {
        use super::{Landed, failed_attempts};
        use crate::target::{Observed, WriteFailed};
        use std::io::Error;

        let last = |observed| {
            Some(WriteFailed {
                observed,
                error: Error::other("last"),
            })
        };
        assert!(matches!(failed_attempts(None, None),
            Landed::Missed(Observed::Unreadable(why), error)
                if why == "the record write did not run" && error.to_string() == "no record write was attempted"));
        assert!(matches!(failed_attempts(None, last(Observed::Old)),
            Landed::Missed(Observed::Old, error) if error.to_string() == "last"));
        assert!(matches!(failed_attempts(None, last(Observed::New)),
            Landed::NotDurable(error) if error.to_string() == "last"));
        assert!(
            matches!(failed_attempts(Some(Error::other("first")), last(Observed::Old)),
            Landed::NotDurable(error) if error.to_string() == "first")
        );
    }

    #[test]
    fn recovery_leaves_a_whole_target_claim_for_inspection() {
        use super::{Config, Entry, Home, Options, finish_leftovers, target};

        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().canonicalize().unwrap();
        let home = Home::at(base.join("home"));
        fs::create_dir_all(home.kache_store()).unwrap();
        fs::create_dir(home.targets_dir()).unwrap();
        let root = base.join("worktree");
        let aside = root.join(".target.ferric-removing-1-1");
        fs::create_dir_all(&aside).unwrap();
        fs::write(aside.join("payload"), b"keep").unwrap();
        let parent_ids = target::ids(&root).unwrap();
        let ids = target::ids(&aside).unwrap();
        let parent = Dir::open(&root).unwrap();
        let name = ".ferric-claim-0123456789abcdef";
        let claim = parent.make_new_child(name.as_ref(), 0o700).unwrap();
        let claim_ids = claim.self_stat().unwrap().ids;
        let copy = root.join(name).join(super::CLAIM_ENTRY);
        parent
            .rename_new_into(
                aside.file_name().unwrap(),
                &claim,
                super::CLAIM_ENTRY.as_ref(),
            )
            .unwrap();
        let pending = Pending::Claiming {
            trim_verified: None,
            previous: Box::new(Pending::Deleting {
                aside: aside.clone(),
                dev: ids.0,
                ino: ids.1,
                generation: 1,
                parent_ids: Some(parent_ids),
            }),
            claims: vec![target::RemovalClaim {
                aside: aside.clone(),
                claimed: copy.clone(),
                ids,
                parent_ids,
                claim_ids,
                copy_rm: Some(".ferric-rm-1111111111111111".into()),
                dir_rm: Some(".ferric-rm-2222222222222222".into()),
            }],
        };
        let path = root.join("target");
        let entry = Entry {
            schema: 1,
            id: target::target_id(&path),
            target: path,
            worktree: root.clone(),
            workspace: root,
            repo: None,
            main_worktree: false,
            linked_worktree: true,
            standard: true,
            first_seen_ms: 1,
            reg_id: None,
            last_used_ms: 1,
            last_command: "build".to_owned(),
            kache: false,
            rustc: None,
            dev: ids.0,
            ino: ids.1,
            state: "deleting".to_owned(),
            generation: 1,
            pending: Some(pending),
        };
        let registry = home.targets_dir().join(format!("{}.json", entry.id));
        target::write_atomic_json(&registry, &entry).unwrap();
        let records = target::registry(&home).unwrap();
        let filename = registry.file_name().unwrap();
        let registration = records.open_existing(filename, false).unwrap().unwrap();
        let before = target::read_registry(&home, &entry.id).unwrap();
        let outcomes = finish_leftovers(&home, &Config::default(), &Options::default(), &|_, _| {
            Ok(None)
        });
        assert_eq!(outcomes, [(entry.target.clone(), Outcome::DeleteOff)]);
        let ids_before = crate::fsat::file_stat(&registration).unwrap().ids;
        assert_eq!(records.ids(filename).unwrap(), Some((ids_before, false)));
        assert_eq!(target::read_registry(&home, &entry.id), Some(before));
        assert_eq!(target::entry(&home, &entry.id).as_ref(), Some(&entry));
        assert_eq!(target::ids(&entry.worktree), Some(parent_ids));
        assert_eq!(target::ids(copy.parent().unwrap()), Some(claim_ids));
        assert_eq!(target::ids(&copy), Some(ids));
        assert!(
            fs::read(copy.join("payload")).is_ok_and(|data| data == b"keep"),
            "claim payload"
        );
        assert_eq!(parent.ids(aside.file_name().unwrap()).unwrap(), None);
    }

    #[test]
    fn lease_clear_notes_name_recovery_by_record_kind() {
        let sweeping = Pending::Sweeping {
            items: Vec::new(),
            ids: Vec::new(),
            held: None,
            causes: Vec::new(),
        };
        let trimming = Pending::Trimming {
            items: Vec::new(),
            ids: Vec::new(),
        };
        assert_eq!(
            ClearFailure::LeaseUnavailable.note(&sweeping),
            "the lease could not be taken, so a record may remain; recovery leaves it. \
             See \"The record of a trim (W1 to W4)\" in docs/pruning.md."
        );
        assert_eq!(
            ClearFailure::LeaseUnavailable.note(&trimming),
            "the lease could not be taken, so a record may remain; recovery checks it again. \
             See \"The record of a trim (W1 to W4)\" in docs/pruning.md."
        );
        assert_eq!(
            ClearFailure::LeaseBusy.note(&trimming),
            "the lease is busy, so a record may remain; recovery checks it again. \
             See \"The record of a trim (W1 to W4)\" in docs/pruning.md."
        );
    }
}
