//! Pruning and trimming of the targets ferric manages (phase 05). See
//! `README.md`, "Pruning".
//!
//! - [`plan`] decides, for each registered target, whether it is managed
//!   (the predicate), what may be done to it (by its hint state) and which
//!   items that covers, with their allocated bytes. It writes nothing.
//! - [`apply`] carries a plan out for one target, under the target's lease
//!   and Kache's `target-use.lock`, both taken exclusive with bounded retries.
//!   A whole delete renames `T` aside, checks the aside copy, and only then
//!   deletes it, after it has recorded the decision in the registry and
//!   released the locks.
//! - [`finish_leftovers`] finishes what a pruner that died left, **only
//!   from the registry's durable record**: never a directory that merely
//!   has a matching name.

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::os::fd::AsFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use serde::Serialize;

use crate::config::Config;
use crate::hints::{Hints, State};
use crate::home::Home;
use crate::pace::{Limits, Pacer};
use crate::target::{self, Entry, Pending, RemovalClaim};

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

/// The typed error when incremental deletion is off: `[prune]
/// incremental_delete` is not set (the default; nothing in ferric turns it
/// on). The sweep then only plans and reports. Returned by [`run`] for
/// `prune --incremental --apply`, before any lock or delete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DeleteOff;

impl std::fmt::Display for DeleteOff {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "incremental deletion is off: [prune] incremental_delete is not set (a later, \
             separately gated change turns it on). Nothing is locked or deleted; \
             `ferric prune --incremental` (no --apply) reports the plan.",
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
    /// Its dev and inode when planned: apply trims only that same entry.
    /// It is the identity of the entry that was measured (`bytes`).
    #[serde(skip)]
    ids: Option<(u64, u64)>,
    /// Whether measurement succeeded without skipping entries, so a retained
    /// copy's measured zero can be distinguished from an unknown size.
    #[serde(skip)]
    measurement_complete: bool,
    /// The allocated bytes of the largest file under it (a sweep candidate,
    /// from the descriptor walk): the planner checks it against a batch.
    #[serde(skip)]
    largest: u64,
    /// The age rule that selected it, in days (`None`: no age rule, a whole
    /// incremental dir of a recyclable worktree). Apply checks it again.
    #[serde(skip)]
    older_than_days: Option<u64>,
    /// For a dSYM selected because its binary is gone: that binary. Apply
    /// keeps the item only while it is still gone.
    #[serde(skip)]
    gone_binary: Option<PathBuf>,
}

impl Item {
    fn new(path: PathBuf, kind: ItemKind, older_than_days: Option<u64>) -> Item {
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
            measurement_complete: measured.is_some_and(|m| !m.skipped),
            largest: 0,
            path,
            kind,
            older_than_days,
            gone_binary: None,
        }
    }

    /// A sweep candidate that was measured through descriptors: its
    /// identity is the identity of the dir that was measured.
    fn measured(path: PathBuf, measure: Measure) -> Item {
        Item {
            bytes: measure.bytes,
            files: Some(measure.files),
            ids: Some(measure.ids),
            measurement_complete: !measure.skipped,
            largest: measure.largest,
            path,
            kind: ItemKind::SweepEntry,
            older_than_days: None,
            gone_binary: None,
        }
    }

    /// Whether the item is still what the plan selected: the same entry,
    /// inside `t` through real directories only, and (for an aged item)
    /// still aged. `deep`: its newest modification time anywhere under it
    /// (outside the locks), else only its own (under them: a new session
    /// in an incremental entry changes the entry's own mtime).
    fn still_selected(&self, t: &Path, deep: bool) -> bool {
        if !contained(t, &self.path) || target::ids(&self.path) != self.ids {
            return false;
        }
        if self.gone_binary.as_deref().is_some_and(exists_no_follow) {
            return false;
        }
        let Some(days) = self.older_than_days else {
            return true;
        };
        // A time that can't be read is never "aged": the item is not selected.
        let when = if deep {
            // The walk must see the planned entry: its identity is compared.
            newest_ids(&self.path, "newest-ids-swap-apply")
                .filter(|(_, ids)| Some(*ids) == self.ids)
                .map(|(when, _)| when)
        } else {
            fs::symlink_metadata(&self.path)
                .and_then(|m| m.modified())
                .ok()
        };
        when.is_some_and(|when| when < days_ago(days))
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
    /// The registry state and generation seen, and `T`'s dev and inode:
    /// apply revalidates them.
    #[serde(skip)]
    seen: Seen,
    /// A keyed digest of every field above, set by the planner: apply runs
    /// only a plan that still has it, so a caller can't change
    /// the action or the items that the planner (and its vetoes) chose.
    /// It is an in-process tamper check (SipHash-1-3 over a key from the
    /// operating system's random source, made once per process), not a
    /// cryptographic signature. A plan never leaves the
    /// process that made it: `Plan` is not `Deserialize`, there is no plan
    /// file, and recovery after a restart reads the registry's records, not
    /// a plan.
    #[serde(skip)]
    seal: u64,
}

/// The key of every plan's seal: 32 bytes from the operating system's random
/// source, made once per process and never exposed. It does not come from
/// `RandomState` (whose keys a caller's own `RandomState` shares a seed
/// with). `None` when the random source failed: no plan is then ever
/// accepted (fail closed).
fn seal_key() -> Option<&'static [u8; 32]> {
    static KEY: std::sync::OnceLock<Option<[u8; 32]>> = std::sync::OnceLock::new();
    KEY.get_or_init(|| crate::fsat::random_key().ok()).as_ref()
}

impl Plan {
    /// The keyed digest of what the planner decided.
    fn digest(&self) -> Option<u64> {
        use std::hash::Hasher as _;
        let key = seal_key()?;
        let text = format!(
            "{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}|{:?}",
            self.id,
            self.target,
            self.worktree,
            self.managed,
            self.action,
            self.items,
            self.why,
            self.refused,
            self.bytes,
            self.seen
        );
        // SipHash-1-3 over the secret key, then the text.
        let mut hasher = std::hash::DefaultHasher::new();
        hasher.write(key);
        hasher.write(text.as_bytes());
        Some(hasher.finish())
    }

    /// This plan, sealed: the planner's last step.
    fn sealed(mut self) -> Plan {
        self.seal = self.digest().unwrap_or(0);
        self
    }

    /// Whether the planner made this plan and nobody changed it since.
    fn is_planner_made(&self) -> bool {
        self.digest() == Some(self.seal)
    }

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
    generation: u64,
    state: String,
    ids: Option<(u64, u64)>,
    managed_ids: Option<(u64, u64)>,
    /// The last build's time: the incremental sweep skips a target that a
    /// build used since the plan.
    last_used_ms: u64,
    use_seq: Option<u64>,
    /// An incremental sweep's plan.
    incremental: bool,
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
    /// Incremental deletion is off (`[prune] incremental_delete` unset, the
    /// default): nothing was locked, renamed or deleted ([`DeleteOff`]).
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

/// The directory that shows nothing is at `path` below the target `t`, with
/// its path and the name that it showed missing (the worktree directory and
/// the name of the target, when the target itself is gone). The proof is by
/// the descriptors of real directories only: each parent is opened without a
/// symlink, and the first name that is not there ends the walk. A symlink, a
/// file, or an error on the way is not proof (`None`).
fn absent_under(t: &Path, path: &Path) -> Option<(crate::fsat::Dir, PathBuf, std::ffi::OsString)> {
    let rel = path.strip_prefix(t).ok()?;
    let mut dir = match crate::fsat::Dir::open(t) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            // The target is gone: its worktree shows that.
            let worktree = crate::fsat::Dir::open(t.parent()?).ok()?;
            let name = t.file_name()?;
            return matches!(worktree.ids(name), Ok(None)).then(|| {
                (
                    worktree,
                    t.parent().map(Path::to_path_buf).unwrap_or_default(),
                    name.to_owned(),
                )
            });
        }
        Err(_) => return None,
    };
    let mut at = t.to_path_buf();
    let mut parts = rel.components().peekable();
    while let Some(part) = parts.next() {
        let std::path::Component::Normal(name) = part else {
            return None;
        };
        match dir.ids(name) {
            Ok(None) => return Some((dir, at, name.to_owned())),
            Ok(Some((seen, true))) if parts.peek().is_some() => {
                // A test pause point.
                crate::fault::pause("prune.recovery-absence-walk");
                let next = dir.child(name).ok()?;
                // The directory that was opened is the entry that was seen.
                if next.self_stat().ok()?.ids != seen {
                    return None;
                }
                dir = next;
                at.push(name);
            }
            _ => return None,
        }
    }
    None
}

/// Whether nothing is at `path` (lstat says `NotFound`). Any other error
/// (a permission, an I/O error) is not proof of absence.
fn provably_absent(path: &Path) -> bool {
    matches!(fs::symlink_metadata(path), Err(e) if e.kind() == io::ErrorKind::NotFound)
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

/// The most entries the walks of one target read under the locks. (Debug
/// builds, the contract tests: `FERRIC_TEST_WORK_LIMIT` makes it small.)
fn locked_work_limit() -> u64 {
    #[cfg(debug_assertions)]
    if let Some(limit) = std::env::var("FERRIC_TEST_WORK_LIMIT")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
    {
        return limit;
    }
    WALK_LIMIT as u64
}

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
    marker_depth: usize,
    whole_target: bool,
    lock_entries: u64,
    lock_dirs: usize,
    nested_lock: bool,
}

impl Work {
    fn new(max: u64) -> Work {
        Work {
            used: 0,
            max,
            exhausted: false,
            reserved: 0,
            marker_depth: 0,
            whole_target: false,
            lock_entries: 0,
            lock_dirs: 0,
            nested_lock: false,
        }
    }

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

    /// Each claim can add one directory and one entry to both final inventories.
    fn reserve_claims(&mut self, held: &HeldLocks, count: usize, marker_entries: u64) -> bool {
        self.reserved = held.looks(self.lock_entries);
        self.lock_dirs.saturating_add(count) <= LOCK_DIR_LIMIT
            && self.reserve((count as u64).saturating_mul(2))
            && self.room_for(self.reserved.saturating_add(marker_entries))
    }

    /// Gives the kept back entries to the later check that they were for.
    fn release(&mut self) {
        self.reserved = 0;
    }

    fn over(&self) -> bool {
        self.max != 0 && self.used.saturating_add(self.reserved) > self.max
    }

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

    /// Whether `extra` more entries still fit inside the limit.
    fn room_for(&self, extra: u64) -> bool {
        self.max == 0 || self.used.saturating_add(extra) <= self.max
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
    cargo_lock_held_charged(&crate::fsat::Dir::open(root)?, &mut Work::new(limit))
        .map(|locks| locks.is_none())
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
        if !matches!(cargo_lock_name(name), Ok(false)) {
            work.nested_lock = true;
            return true;
        }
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
        work.marker_depth = work.marker_depth.max(depth + 1);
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
                items.push(Item::new(dir, ItemKind::IncrementalDir, None));
                continue;
            }
            for entry in fs::read_dir(&dir).into_iter().flatten().flatten() {
                let path = entry.path();
                if let Some((when, ids)) = newest_ids(&path, "newest-ids-swap")
                    && when < incremental_cut
                {
                    let item = Item::new(
                        path,
                        ItemKind::Incremental,
                        Some(cfg.prune.incremental_days),
                    );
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
                    // A dSYM whose binary is gone has no age rule.
                    let rule = aged.then_some(cfg.prune.dsym_days);
                    let mut item = Item::new(path, ItemKind::Dsym, rule);
                    if !aged {
                        item.gone_binary = Some(dir.join(binary));
                    }
                    items.push(item);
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

/// The listings that the allowlist's name checks made, each by the identity
/// and modification time of the dir it was read from (never by path): the
/// checks of many candidates in one `incremental/` dir read that dir once.
/// A listing is streamed and keeps only the names that the checks look for IN
/// THAT DIR (`wanted`, by the dir's path), so a wide dir is never held in
/// memory, and a name that only a check in another dir looks for is not kept.
struct NameCache {
    /// Why the last name check could not finish (a read error or the
    /// budget), for the reason of the skip.
    error: Option<String>,
    /// For each dir, the names the checks look for in it.
    wanted: std::collections::HashMap<PathBuf, std::collections::HashSet<std::ffi::OsString>>,
    listed: Vec<((u64, u64), SystemTime, Vec<std::ffi::OsString>)>,
}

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
            error: None,
            wanted,
            listed: Vec::new(),
        }
    }

    /// The names kept, all listings (for the contract tests).
    #[cfg(debug_assertions)]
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
        match names.holds(&dir, &base.join(&rel), name, work) {
            Ok(true) => {}
            Ok(false) => return false,
            Err(error) => {
                names.error = Some(format!("{}: {error}", base.join(&rel).display()));
                return false;
            }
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
                items.push(Item::new(path, ItemKind::SweepEntry, None));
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
            let reason = "a ferric target marker or Cargo lock is inside it, or it changed \
                          or could not be checked"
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
    let use_seq = stamp.map(|(count, _)| count);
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
                generation: entry.generation,
                state: entry.state.clone(),
                ids: target::ids(&entry.target),
                managed_ids,
                last_used_ms: entry.last_used_ms,
                use_seq,
                incremental: true,
            },
            seal: 0,
        }
        .sealed();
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
            generation: entry.generation,
            state: entry.state.clone(),
            ids: target::ids(&entry.target),
            managed_ids,
            last_used_ms: entry.last_used_ms,
            use_seq,
            incremental: false,
        },
        seal: 0,
    }
    .sealed()
}

/// Kache's `target-use.lock` in its store, taken exclusive with the same
/// brief, bounded retry as the lease (10 tries, 20 ms apart): a child that
/// a fork gave a copy of the lock, until it execs, doesn't count as a Kache
/// build. `Ok(None)`: a Kache build holds it.
fn kache_lock(home: &Home) -> io::Result<Option<File>> {
    let path = home.kache_store().join("target-use.lock");
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)?;
    for attempt in 0..10 {
        match file.try_lock() {
            Ok(()) => return Ok(Some(file)),
            Err(TryLockError::WouldBlock) if attempt < 9 => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
    Ok(None)
}

type LockName = (PathBuf, OsString);
type CargoLock = (LockName, File);
type CargoLockPath = (LockName, (u64, u64));

/// Cargo profile locks held by one pass.
#[derive(Default)]
struct HeldLocks {
    locks: Vec<CargoLock>,
}

impl HeldLocks {
    fn before_delete(
        self,
        path: &Path,
        ids: Option<(u64, u64)>,
        work: &mut Work,
    ) -> impl FnMut() -> io::Result<()> {
        let mut passed = None;
        move || {
            // One check covers the pass: removal changes the inventory. The
            // open locks protect those inodes, not names added after the check.
            match passed {
                Some(true) => return Ok(()),
                Some(false) => return Err(cargo_lock_changed()),
                None => passed = Some(false),
            }
            crate::fault::pause("prune.before-first-delete");
            work.release();
            let root = cargo_lock_root(path, ids)?;
            verify_cargo_locks(&root, work, &self.locks)?;
            cargo_lock_root(path, ids)?;
            passed = Some(true);
            Ok(())
        }
    }

    /// The check just before the record. It scans the target again:
    /// `Ok(false)` when there is a `.cargo-lock` where there was none, in a
    /// directory that had none or in one that is new. Each held lock name
    /// must still lead to the file that is held (an error if not). The scan
    /// and each look are charged to `work`.
    fn recheck(&self, root: &crate::fsat::Dir, work: &mut Work) -> io::Result<bool> {
        let seen = cargo_lock_paths(root, work, Some(CARGO_LOCK_CAP))?;
        if seen
            .iter()
            .any(|(rel, _)| !self.locks.iter().any(|(held, _)| held == rel))
        {
            return Ok(false);
        }
        held_names_unchanged(root, &self.locks, work)?;
        Ok(true)
    }

    /// Two inventories and a final lookup of each held name.
    fn looks(&self, scan: u64) -> u64 {
        scan.saturating_mul(2)
            .saturating_add(self.locks.len() as u64)
    }
}

fn cargo_lock_name(name: &OsStr) -> io::Result<bool> {
    let bytes = name.as_encoded_bytes();
    if !bytes
        .get(..6)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b".cargo"))
        || !bytes
            .windows(4)
            .any(|part| part.eq_ignore_ascii_case(b"lock"))
    {
        return Ok(false);
    }
    match bytes {
        b".cargo-lock" | b".cargo-build-lock" | b".cargo-artifact-lock" => Ok(true),
        _ => Err(io::Error::other("unknown Cargo lock name")),
    }
}

fn cargo_lock_root(root: &Path, ids: Option<(u64, u64)>) -> io::Result<crate::fsat::Dir> {
    let dir = crate::fsat::Dir::open(root)?;
    if Some(dir.self_stat()?.ids) != ids {
        return Err(io::Error::other("the target directory changed"));
    }
    Ok(dir)
}

/// Takes the profile locks without waiting. `Ok(None)` means Cargo holds a lock.
fn cargo_lock_held_charged(
    root: &crate::fsat::Dir,
    work: &mut Work,
) -> io::Result<Option<HeldLocks>> {
    let paths = cargo_lock_paths(root, work, Some(CARGO_LOCK_CAP))?;
    let mut locks = Vec::new();
    for ((rel, name), ids) in paths {
        let child;
        let dir = if rel.as_os_str().is_empty() {
            root
        } else {
            child = cargo_lock_dir(root, &rel)?;
            &child
        };
        let file = dir
            .open_existing(&name, false)?
            .ok_or_else(cargo_lock_changed)?;
        if cargo_lock_ids(&file)? != ids {
            return Err(cargo_lock_changed());
        }
        match file.try_lock() {
            Ok(()) => locks.push(((rel, name), file)),
            Err(TryLockError::WouldBlock) => return Ok(None),
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
    Ok(Some(HeldLocks { locks }))
}

/// Whether Cargo holds a `.cargo-lock` of the target: each lock is probed
/// and let go at once.
#[cfg(any(debug_assertions, test))]
fn cargo_lock_probe(root: &crate::fsat::Dir, work: &mut Work) -> io::Result<bool> {
    cargo_lock_probe_hooked(root, work, &mut || {})
}

/// [`cargo_lock_probe`], with `hook` called between the scan and the probes
/// (the contract tests change the files there). Each probe is charged to
/// `work`. A lock file that is gone, or is another file than the scanned
/// one, is an error: the target is never taken as unlocked on a guess.
#[cfg(any(debug_assertions, test))]
fn cargo_lock_probe_hooked(
    root: &crate::fsat::Dir,
    work: &mut Work,
    hook: &mut dyn FnMut(),
) -> io::Result<bool> {
    let paths = cargo_lock_paths(root, work, None)?;
    hook();
    for ((rel, name), ids) in &paths {
        work.charge(1)?;
        let child;
        let dir = if rel.as_os_str().is_empty() {
            root
        } else {
            child = cargo_lock_dir(root, rel)?;
            &child
        };
        let file = dir
            .open_existing(name, false)?
            .ok_or_else(cargo_lock_changed)?;
        if cargo_lock_ids(&file)? != *ids {
            return Err(cargo_lock_changed());
        }
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(true),
            Err(TryLockError::Error(error)) => return Err(error),
        }
    }
    // A lock that was created in a directory after the scan looked there.
    if cargo_lock_paths(root, work, None)? != paths {
        return Err(cargo_lock_changed());
    }
    Ok(false)
}

/// The most `.cargo-lock` files that a trim or a delete holds.
const CARGO_LOCK_CAP: usize = 256;
const LOCK_DIR_LIMIT: usize = 50_000;

fn cargo_lock_changed() -> io::Error {
    io::Error::other("the .cargo-lock files changed after the scan")
}

fn cargo_lock_ids(file: &File) -> io::Result<(u64, u64)> {
    let meta = file.metadata()?;
    Ok((meta.dev(), meta.ino()))
}

fn verify_cargo_locks(
    aside: &crate::fsat::Dir,
    work: &mut Work,
    held: &[CargoLock],
) -> io::Result<()> {
    verify_cargo_locks_hooked(aside, work, held, &mut || {})
}

/// [`verify_cargo_locks`], with `hook` called between the scan and the
/// comparison. The second inventory includes new names beside held locks.
fn verify_cargo_locks_hooked(
    aside: &crate::fsat::Dir,
    work: &mut Work,
    held: &[CargoLock],
    hook: &mut dyn FnMut(),
) -> io::Result<()> {
    let seen = cargo_lock_paths(aside, work, Some(CARGO_LOCK_CAP))?;
    hook();
    if seen.len() != held.len() {
        return Err(cargo_lock_changed());
    }
    for ((rel, ids), (held_rel, file)) in seen.iter().zip(held) {
        if rel != held_rel || *ids != cargo_lock_ids(file)? {
            return Err(cargo_lock_changed());
        }
    }
    if cargo_lock_paths(aside, work, Some(CARGO_LOCK_CAP))? != seen {
        return Err(cargo_lock_changed());
    }
    // Each held lock is looked up by its name once more, after the scan:
    // the name still leads to the file that is held.
    held_names_unchanged(aside, held, work)
}

/// Each held lock name, looked up in `root`, still leads to the file that is
/// held. A name that is gone, or leads to another file, is an error. Each
/// lookup is charged to `work`.
fn held_names_unchanged(
    root: &crate::fsat::Dir,
    held: &[CargoLock],
    work: &mut Work,
) -> io::Result<()> {
    for ((rel, name), file) in held {
        work.charge(1)?;
        let child;
        let dir = if rel.as_os_str().is_empty() {
            root
        } else {
            child = cargo_lock_dir(root, rel)?;
            &child
        };
        let stat = dir.stat(name)?.ok_or_else(cargo_lock_changed)?;
        if stat.ids != cargo_lock_ids(file)? {
            return Err(cargo_lock_changed());
        }
    }
    Ok(())
}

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
fn cargo_lock_dir(root: &crate::fsat::Dir, rel: &Path) -> io::Result<crate::fsat::Dir> {
    cargo_lock_dir_on(root, rel, root.self_stat()?.ids.0)
}

/// [`cargo_lock_dir`], with the device of `root` that the caller has read.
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

/// Scan the trim profiles and their parents, or the entire deletion tree.
fn cargo_lock_paths(
    root: &crate::fsat::Dir,
    work: &mut Work,
    cap: Option<usize>,
) -> io::Result<Vec<CargoLockPath>> {
    let mut locks = Vec::new();
    let mut dirs = 0;
    let start = work.used;
    // The scan stays on the device of the root.
    let root_device = root.self_stat()?.ids.0;
    let mut level: Vec<PathBuf> = vec![PathBuf::new()];
    let whole = work.whole_target;
    for depth in 0..=MEASURE_DEPTH {
        let mut next = Vec::new();
        for rel in level {
            let child;
            let dir = if depth == 0 {
                root
            } else {
                child = cargo_lock_dir_on(root, &rel, root_device)?;
                &child
            };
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
                let st = dir.stat(name)?.ok_or_else(cargo_lock_changed)?;
                if cargo_lock_name(name)? {
                    if !st.is_file
                        || seen_device(st.ids.0, "lock-file-other-device") != root_device
                        || seen_device(st.ids.0, "lock-listed-file-other-device") != root_device
                    {
                        return Err(io::Error::other(
                            "invalid lock file or a mount point is in the target",
                        ));
                    }
                    if cap.is_some_and(|cap| locks.len() == cap) {
                        return Err(io::Error::other("too many locks to hold"));
                    }
                    locks.push(((rel.clone(), name.to_owned()), st.ids));
                } else if st.is_dir && !st.is_link && (whole || depth < 3) {
                    if seen_device(st.ids.0, "lock-scan-other-device") != root_device {
                        return Err(io::Error::other("a mount point is in the target"));
                    }
                    if depth == MEASURE_DEPTH || dirs + next.len() >= LOCK_DIR_LIMIT {
                        return Err(io::Error::other("too many directories to check"));
                    }
                    next.push(rel.join(name));
                }
                Ok(())
            })?;
        }
        dirs += next.len();
        if next.is_empty() {
            break;
        }
        level = next;
    }
    work.lock_entries = work.used - start;
    work.lock_dirs = dirs;
    locks.sort_unstable();
    Ok(locks)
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

/// The paths a process scan looks under: symlink items are left out. A
/// symlink is never a process's executable or cwd, and a dangling one (a
/// `.dSYM` link whose target a pass already trimmed) can't be resolved,
/// which would stop every trim of the target.
fn scan_roots<'a>(paths: impl Iterator<Item = &'a Path>) -> Vec<&'a Path> {
    paths
        .filter(|path| !fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()))
        .collect()
}

fn emit_action(home: &Home, plan: &Plan, action: &str, path: &Path, bytes: u64, result: &Outcome) {
    crate::events::emit(
        home,
        "prune.action",
        serde_json::json!({
            "target": plan.target.display().to_string(),
            "action": action,
            "path": path.display().to_string(),
            "bytes": bytes,
            "result": result.for_event(),
        }),
    );
}

/// The longest file name that the file systems ferric runs on take (bytes).
const ASIDE_NAME_MAX: usize = 255;

/// The most distinct parent dirs the pass keeps open at once (one descriptor
/// each, plus at most two while it opens a chain). A target with more than
/// this many dirs that hold candidates fails closed: it waits for the next
/// pass. (Debug builds, the contract tests: `FERRIC_TEST_PARENT_CAP`.)
const MAX_PARENT_DIRS: usize = 64;

fn parent_cap() -> usize {
    #[cfg(debug_assertions)]
    if let Some(cap) = std::env::var("FERRIC_TEST_PARENT_CAP")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
    {
        return cap;
    }
    MAX_PARENT_DIRS
}

/// One dir that holds candidates, kept open.
struct HeldParent {
    rel: PathBuf,
    ids: (u64, u64),
    /// The identity of EVERY dir on the way down from the root to the parent
    /// (one per component of `rel`, the parent last), as the pass saw them.
    chain: Vec<(u64, u64)>,
    dir: std::rc::Rc<crate::fsat::Dir>,
}

/// The pass under the locks: ONE descriptor-bound walk per target,
/// with one budget (`work`). It opens the chain of each candidate's parent
/// once from the target (no link, each ancestor identity-checked), lists each
/// ancestor of a sweep for a marker (once per identity and mtime, and checks it
/// is still at its name after the read), shares the parent dirs (so a target
/// keeps one descriptor per parent, not one per candidate), and the caller
/// renames through those verified parents. [`Pass::finish`] checks that every
/// parent is still at its path before anything is recorded.
struct Pass<'w> {
    target: PathBuf,
    root: crate::fsat::Dir,
    work: &'w mut Work,
    /// Ancestor dirs that were listed with no marker: by identity and mtime,
    /// never by path.
    clean: Vec<((u64, u64), SystemTime)>,
    parents: Vec<HeldParent>,
    cap: usize,
    sweep: bool,
    /// The cap was reached: the whole target waits (in both trim modes).
    capped: bool,
}

impl<'w> Pass<'w> {
    fn new(
        target: &Path,
        work: &'w mut Work,
        sweep: bool,
        sealed: Option<(u64, u64)>,
    ) -> Result<Pass<'w>, String> {
        let root = crate::fsat::Dir::open(target)
            .map_err(|e| format!("the target can't be opened: {e}"))?;
        // The root that the pass binds to is the one that the plan sealed (the
        // seal check ran before the lock-tree and process scans).
        let root_ids = root
            .self_stat()
            .map_err(|e| format!("the target can't be read: {e}"))?
            .ids;
        if sealed != Some(root_ids) {
            return Err("the target is not the dir that the plan sealed".to_owned());
        }
        Ok(Pass {
            target: target.to_path_buf(),
            root,
            work,
            clean: Vec::new(),
            parents: Vec::new(),
            cap: parent_cap(),
            sweep,
            capped: false,
        })
    }

    /// The parent dir of the candidate `path`, opened through its chain.
    fn parent_of(&mut self, path: &Path) -> Result<std::rc::Rc<crate::fsat::Dir>, String> {
        let parent = path.parent().ok_or("no parent directory")?;
        let rel = parent
            .strip_prefix(&self.target)
            .map_err(|_| "outside the target".to_owned())?;
        let mut names: Vec<&std::ffi::OsStr> = Vec::new();
        for part in rel.components() {
            match part {
                std::path::Component::Normal(name) => names.push(name),
                _ => return Err("not below the target".to_owned()),
            }
        }
        let mut owned: Option<crate::fsat::Dir> = None;
        let mut at = self.target.clone();
        let mut chain: Vec<(u64, u64)> = Vec::new();
        for name in names {
            at.push(name);
            let base = owned.as_ref().unwrap_or(&self.root);
            let child = Pass::step(
                base,
                name,
                &at,
                self.sweep,
                None,
                &mut self.clean,
                &mut *self.work,
            )?;
            chain.push(
                child
                    .self_stat()
                    .map_err(|e| format!("{} can't be read: {e}", at.display()))?
                    .ids,
            );
            owned = Some(child);
        }
        let dir = match owned {
            Some(dir) => dir,
            None => crate::fsat::Dir::open(&self.target)
                .map_err(|e| format!("the target can't be opened: {e}"))?,
        };
        let ids = dir
            .self_stat()
            .map_err(|e| format!("{} can't be read: {e}", parent.display()))?
            .ids;
        if let Some(held) = self.parents.iter().find(|h| h.ids == ids) {
            return Ok(held.dir.clone());
        }
        if self.parents.len() >= self.cap {
            self.capped = true;
            return Err(format!(
                "more than {} dirs hold candidates (one descriptor each): left for the next pass",
                self.cap
            ));
        }
        let dir = std::rc::Rc::new(dir);
        self.parents.push(HeldParent {
            rel: rel.to_path_buf(),
            ids,
            chain,
            dir: dir.clone(),
        });
        Ok(dir)
    }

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

    /// The last step before the record.
    ///
    /// INVARIANT: every read in `finish` goes through descriptors that are
    /// chained by identity from ONE verified root (`self.root`, the target as
    /// the pass opened it), and the root and each kept parent are compared
    /// again LAST (`check_parents`: the target is opened again by its path and
    /// must be that same root, and each kept parent below it the same dir).
    ///
    /// The reads, in this order: (1) each walked candidate is looked up again
    /// (through its kept parent); (2) a dir candidate's marker walk follows
    /// (both modes); (3) in a sweep only, the ancestors of every kept parent
    /// are read from the root, and the chain must end at the kept parent's
    /// identity; (4) the root and the kept parents are compared. A marker, or
    /// a read that cannot finish, leaves the whole target.
    fn finish(&mut self, walked: &[Walked<'_>]) -> Result<(), String> {
        self.check_parents()?;
        // 1 and 2: each candidate is looked up, then its marker walk reads the
        // entry that the lookup verified. These are the long reads: first.
        for walk in walked {
            self.read_candidate(walk)?;
        }
        crate::fault::pause("prune.finish-candidates");
        // 3: in a sweep, the ancestors, after the long reads (a marker that
        // came during them is found here). Mostly stats: a dir is listed again
        // only when its time changed.
        if self.sweep {
            for held in &self.parents {
                let mut owned: Option<crate::fsat::Dir> = None;
                let mut at = self.target.clone();
                for (index, part) in held.rel.components().enumerate() {
                    let std::path::Component::Normal(name) = part else {
                        return Err("not below the target".to_owned());
                    };
                    at.push(name);
                    let base = owned.as_ref().unwrap_or(&self.root);
                    let expected = held.chain.get(index).ok_or("no saved ancestor identity")?;
                    let child = Pass::step(
                        base,
                        name,
                        &at,
                        true,
                        Some(*expected),
                        &mut self.clean,
                        &mut *self.work,
                    )?;
                    owned = Some(child);
                }
                // The chain that was read ends at the kept parent.
                if let Some(end) = &owned
                    && end.self_stat().map(|s| s.ids).ok() != Some(held.ids)
                {
                    return Err(format!(
                        "{} is not the dir that was checked",
                        held.rel.display()
                    ));
                }
            }
        }
        crate::fault::pause("prune.finish-reads");
        // 4, the last step: nothing that ran above can have moved a kept
        // parent without this finding it.
        self.check_parents()
    }

    /// The final read of one walked candidate. A missing entry, a failed
    /// lookup, a link or another identity is a veto, and the dir that the
    /// marker walk reads is the entry that this lookup verified. An entry that
    /// is not a dir (an aged `.dsym.tar`, say) has no marker walk.
    fn read_candidate(&mut self, walk: &Walked<'_>) -> Result<(), String> {
        let planned = format!("{} is not the planned entry", walk.path.display());
        // (Debug builds, the contract tests: the lookup fails.)
        #[cfg(debug_assertions)]
        let looked = if crate::fault::active("finish-lookup-error") {
            Err(io::Error::other("injected lookup error"))
        } else {
            walk.dir.stat(walk.name)
        };
        #[cfg(not(debug_assertions))]
        let looked = walk.dir.stat(walk.name);
        let st = match looked {
            Ok(Some(st)) => st,
            Ok(None) => return Err(format!("{} is gone", walk.path.display())),
            Err(error) => {
                return Err(format!(
                    "{} can't be read again: {error}",
                    walk.path.display()
                ));
            }
        };
        if st.is_link || Some(st.ids) != walk.ids {
            return Err(planned);
        }
        if !st.is_dir {
            return Ok(());
        }
        if marker_through(walk.dir, walk.name, walk.ids, self.work, &mut |_| {}, false) {
            return Err(format!(
                "a ferric target marker or Cargo lock is inside {}, or it can't be checked again",
                walk.path.display()
            ));
        }
        Ok(())
    }

    /// The root and every kept parent are what their paths name now: the
    /// target is opened again and must be the root that the pass opened, and
    /// each kept parent is opened below that root again.
    fn check_parents(&self) -> Result<(), String> {
        let root_ids = self
            .root
            .self_stat()
            .map_err(|e| format!("the target can't be read: {e}"))?
            .ids;
        let again_root = crate::fsat::Dir::open(&self.target)
            .map_err(|e| format!("the target can't be opened again: {e}"))?;
        let again_ids = again_root
            .self_stat()
            .map_err(|e| format!("the target can't be read again: {e}"))?
            .ids;
        if again_ids != root_ids {
            return Err("the target is not the dir that the pass opened".to_owned());
        }
        for held in &self.parents {
            let mut dir = crate::fsat::Dir::open(&self.target)
                .map_err(|e| format!("{} can't be opened again: {e}", held.rel.display()))?;
            if dir.self_stat().map(|s| s.ids).ok() != Some(root_ids) {
                return Err("the target is not the dir that the pass opened".to_owned());
            }
            // Every dir on the way is compared with the identity that was saved
            // for it, not only the last one: an ancestor that was replaced
            // while the parent stays reachable at the same path is found.
            let mut at = PathBuf::new();
            for (index, part) in held.rel.components().enumerate() {
                let std::path::Component::Normal(name) = part else {
                    return Err("not below the target".to_owned());
                };
                at.push(name);
                dir = dir
                    .child(name)
                    .map_err(|e| format!("{} can't be opened again: {e}", held.rel.display()))?;
                let here = dir
                    .self_stat()
                    .map_err(|e| format!("{} can't be read again: {e}", at.display()))?
                    .ids;
                if held.chain.get(index) != Some(&here) {
                    return Err(format!("{} is not the dir that was checked", at.display()));
                }
            }
            let again = dir
                .self_stat()
                .map_err(|e| format!("{} can't be opened again: {e}", held.rel.display()))?;
            if again.ids != held.ids {
                return Err(format!(
                    "{} is not the dir that was checked",
                    held.rel.display()
                ));
            }
        }
        Ok(())
    }

    /// The descriptors the pass keeps open (the distinct parents).
    #[cfg(debug_assertions)]
    fn open_parents(&self) -> usize {
        self.parents.len()
    }
}

/// A candidate that the pass walked: read again by [`Pass::finish`].
struct Walked<'a> {
    dir: &'a crate::fsat::Dir,
    name: &'a std::ffi::OsStr,
    ids: Option<(u64, u64)>,
    path: &'a Path,
}

/// The deep check of a trim item under the locks, through `dir` (the open
/// parent that the rename will go through): the entry is the planned one,
/// nothing under it changed during this walk, an aged item is still aged, and
/// a sweep candidate has no file larger than the pacer's batch or day.
fn locked_deep_check(
    dir: &crate::fsat::Dir,
    name: &std::ffi::OsStr,
    item: &Item,
    pacer: &Pacer<'_>,
    work: &mut Work,
) -> Result<(), String> {
    let st = match dir.stat(name) {
        Ok(Some(st)) => st,
        Ok(None) => return Err("it is gone".to_owned()),
        Err(error) => return Err(format!("it can't be read: {error}")),
    };
    let describe =
        |failure: MeasureFailure| format!("{}: {}", failure.path.display(), failure.reason);
    let measure = measure_stat(dir, name, st, &item.path, 0, TREE_STRICT, work, &mut |_| {})
        .map_err(describe)?;
    // A root that is not a dir is read again, as the strict walks do.
    recheck_root(dir, name, st, &item.path, "prune.locked-root-recheck").map_err(describe)?;
    if Some(measure.ids) != item.ids {
        return Err("the walk saw another entry than the planned one".to_owned());
    }
    // A ferric target marker that this walk saw inside it (one that came
    // after the earlier check): the item is left.
    if measure.marker {
        return Err("a ferric target marker is inside it".to_owned());
    }
    if let Some(days) = item.older_than_days
        && measure.newest >= days_ago(days)
    {
        return Err("something in it was used since the plan".to_owned());
    }
    if plan_is_sweep(item)
        && let Some(limits) = pacer.limits()
    {
        let most = limits.batch_bytes.min(limits.day_bytes);
        if measure.largest > most {
            return Err(format!(
                "a file of {} bytes is larger than a batch or a day's cap ({most} bytes)",
                measure.largest
            ));
        }
    }
    Ok(())
}

/// Whether `item` is a sweep candidate.
fn plan_is_sweep(item: &Item) -> bool {
    item.kind == ItemKind::SweepEntry
}

/// Why a sweep is left alone: the first of `all` that is not in `kept`.
fn dropped_candidate(all: &[Item], kept: &[Item]) -> String {
    all.iter()
        .find(|item| !kept.iter().any(|k| k.path == item.path))
        .map_or_else(
            || "left alone: a candidate is no longer selected".to_owned(),
            |item| {
                format!(
                    "left alone: {}: it is no longer the planned, aged or unchanged entry",
                    item.path.display()
                )
            },
        )
}

/// The outcome of a plan that was changed after the planner made it.
fn changed_plan() -> Outcome {
    Outcome::Skipped {
        reason: "the plan was changed after the planner made it".to_owned(),
    }
}

/// Carries out `plan` (from [`plan`], dry run unless this is called). The
/// caller runs `kache gc` once after a pass in which anything was deleted.
#[must_use]
pub fn apply(
    home: &Home,
    cfg: &Config,
    hints: Option<&Hints>,
    plan: &Plan,
    in_use: InUse<'_>,
) -> Outcome {
    // First of all: only the planner's own plan runs, whatever
    // the opt-in says.
    if !plan.is_planner_made() {
        return changed_plan();
    }
    if plan.seen.incremental {
        // Incremental deletes are always paced: only `apply_paced` runs
        // them, and only with the opt-in.
        if !cfg.prune.incremental_delete {
            return Outcome::DeleteOff;
        }
        return Outcome::Skipped {
            reason: "an incremental plan runs only through the paced apply".to_owned(),
        };
    }
    apply_paced(home, cfg, hints, plan, in_use, &mut Pacer::unlimited())
}

fn trim_removal_lock(home: &Home, id: &str) -> Result<File, Outcome> {
    match crate::lease::try_trim_removal(home, id) {
        Ok(Some(lock)) => Ok(lock),
        Ok(None) => Err(Outcome::Skipped {
            reason: "another pruner holds the trim removal lock".to_owned(),
        }),
        Err(error) => Err(Outcome::Failed {
            error: format!("trim removal lock: {error}"),
        }),
    }
}

/// [`apply`], with a trim's deletes paced by `pacer` (the incremental
/// sweep's batches and day's cap). At the cap, nothing new is renamed
/// aside, and a delete that reaches it stops between two files.
pub fn apply_paced(
    home: &Home,
    cfg: &Config,
    hints: Option<&Hints>,
    plan: &Plan,
    in_use: InUse<'_>,
    pacer: &mut Pacer<'_>,
) -> Outcome {
    // Only the planner's own decision runs, before anything
    // else: a plan whose action or items were changed after the planner made
    // it (a veto turned into a trim, items copied from another plan) is
    // never applied.
    if !plan.is_planner_made() {
        return changed_plan();
    }
    // The opt-in, next (no lock, no rename, no delete).
    if plan.seen.incremental && !cfg.prune.incremental_delete {
        return Outcome::DeleteOff;
    }
    if plan.seen.incremental && !pacer.limited() {
        return Outcome::Skipped {
            reason: "an incremental plan runs only with a paced apply".to_owned(),
        };
    }
    if matches!(plan.action, Action::Nothing { .. }) {
        return Outcome::Skipped {
            reason: "nothing to do".to_owned(),
        };
    }
    if pacer.exhausted() {
        return Outcome::Skipped {
            reason: pacer.stop_reason(),
        };
    }
    // A trim's items, checked deeply again before any lock (a build may
    // have used one since the plan): only those still selected stay.
    let items: Vec<Item> = plan
        .items
        .iter()
        .filter(|item| item.still_selected(&plan.target, true))
        .cloned()
        .collect();
    // A sweep is all or nothing: one candidate that is no longer selected
    // leaves the whole target.
    if plan.seen.incremental && items.len() != plan.items.len() {
        return Outcome::Skipped {
            reason: dropped_candidate(&plan.items, &items),
        };
    }
    if matches!(plan.action, Action::Trim) && items.is_empty() {
        return Outcome::Skipped {
            reason: "no planned item is still selected".to_owned(),
        };
    }
    let trim_removal = if matches!(plan.action, Action::Trim) {
        match trim_removal_lock(home, &plan.id) {
            Ok(lock) => Some(lock),
            Err(outcome) => return outcome,
        }
    } else {
        None
    };
    // The removal lock stays held during the bounded target lease and
    // Kache lock waits below (about 360 ms at most). Nothing waits for
    // the removal lock: it is only tried, so no lock cycle exists. A
    // pruner that starts in that window skips the target.
    let lease = match crate::lease::try_exclusive_briefly(home, &plan.id) {
        Ok(Some(lease)) => lease,
        Ok(None) => {
            return Outcome::Skipped {
                reason: "a build holds the target's lease".to_owned(),
            };
        }
        Err(error) => {
            return Outcome::Failed {
                error: format!("lease: {error}"),
            };
        }
    };
    let _output_claim = match crate::lease::claim_outputs(home, &plan.id, &plan.target, None) {
        Ok(claim) => claim,
        Err(error) => {
            return Outcome::Skipped {
                reason: format!("output claims: {error}"),
            };
        }
    };
    let kache = match kache_lock(home) {
        Ok(Some(kache)) => kache,
        Ok(None) => {
            return Outcome::Skipped {
                reason: "a Kache build holds target-use.lock".to_owned(),
            };
        }
        Err(error) => {
            return Outcome::Failed {
                error: format!("Kache's target-use.lock: {error}"),
            };
        }
    };
    crate::fault::pause("prune.locked");
    // Everything that walks under the locks counts against one limit for the
    // target, and an ancestor dir is listed once.
    let mut work = Work::new(locked_work_limit());
    // 3. Revalidate: the same directory at T, the same registry state and
    //    generation, and the predicate (its cheap parts) still holds.
    let Some(mut entry) = target::entry(home, &plan.id) else {
        return Outcome::Skipped {
            reason: "its registration is gone".to_owned(),
        };
    };
    if entry.generation != plan.seen.generation
        || entry.state != plan.seen.state
        || entry.pending.is_some()
        || target::ids(&plan.target) != plan.seen.ids
        || plan.seen.ids.is_none()
    {
        return Outcome::Skipped {
            reason: "it changed since the plan".to_owned(),
        };
    }
    // The evidence must be the plan's: a hint that went stale or changed
    // since the plan never turns into another action (a surplus delete
    // must not run on `managed_roots` evidence alone).
    match managed(&entry, cfg, hints, false) {
        Err(why) => {
            return Outcome::Skipped {
                reason: format!("unmanaged ({why})"),
            };
        }
        Ok((now, _)) if Some(&now) != plan.managed.as_ref().ok() => {
            return Outcome::Skipped {
                reason: "its ownership evidence changed since the plan".to_owned(),
            };
        }
        Ok(_) => {}
    }
    let (Some(planned_use_seq), Some((use_seq, stamp_mtime))) = (
        plan.seen.use_seq,
        target::use_stamp_with_mtime(home, &plan.id),
    ) else {
        return Outcome::Skipped {
            reason: "its use counter can't be read".to_owned(),
        };
    };
    // The leases of the targets that overlap a dir to delete (below).
    let mut overlap: Vec<File> = Vec::new();
    // The incremental sweep: a target that a
    // build used since the plan keeps its incremental data, and only the
    // allowlisted dirs go.
    if plan.seen.incremental {
        if entry.last_used_ms != plan.seen.last_used_ms || use_seq != planned_use_seq {
            return Outcome::Skipped {
                reason: "a build used it since the plan".to_owned(),
            };
        }
        let mut names =
            NameCache::for_paths(&plan.target, plan.items.iter().map(|i| i.path.as_path()));
        if !matches!(plan.action, Action::Trim)
            || plan.items.iter().any(|i| {
                i.kind != ItemKind::SweepEntry
                    || !sweep_allowed_charged(&plan.target, &i.path, &mut work, &mut names)
            })
        {
            // A check that could not finish (a read error, the budget) is not
            // a plan of the wrong shape.
            let reason = match names.error {
                Some(cause) => format!("the allowlist can't be checked: {cause}"),
                None => "not an incremental plan".to_owned(),
            };
            return Outcome::Skipped { reason };
        }
        // Every other registered target that overlaps a dir to delete (its
        // root is inside the dir, or the dir is inside its root) has its own
        // lease and `.cargo-lock`: take each lease too (exclusive, never
        // waited for) and hold it through the renames, or leave the target.
        let mut overlapping: Vec<(PathBuf, String)> = Vec::new();
        let scan = target::registry(home)
            .and_then(|dir| {
                work.visit(&dir, &mut |name| {
                    if Path::new(name).extension().is_none_or(|ext| ext != "json") {
                        return Ok(());
                    }
                    let other: Entry = dir
                        .read_text(name)
                        .and_then(|text| {
                            let text =
                                text.ok_or_else(|| io::Error::other("the record is gone"))?;
                            serde_json::from_str(&text).map_err(io::Error::other)
                        })
                        .map_err(|error| {
                            io::Error::other(format!("{}: {error}", name.to_string_lossy()))
                        })?;
                    let overlaps = plan.items.iter().any(|item| {
                        other.target.starts_with(&item.path) || item.path.starts_with(&other.target)
                    });
                    if other.id != plan.id && overlaps {
                        overlapping.push((other.target, other.id));
                    }
                    Ok(())
                })
            })
            .and_then(|()| {
                // The scan is complete: the leases are taken in target path
                // order, and none is held while the registry is read.
                overlapping.sort();
                for (path, id) in &overlapping {
                    match crate::lease::try_exclusive_briefly(home, id) {
                        Ok(Some(held)) => overlap.push(held),
                        Ok(None) => {
                            return Err(io::Error::other(format!(
                                "a build holds the lease of an overlapping target: {}",
                                path.display()
                            )));
                        }
                        Err(error) => {
                            return Err(io::Error::other(format!(
                                "the lease of an overlapping target {}: {error}",
                                path.display()
                            )));
                        }
                    }
                }
                Ok(())
            });
        if let Err(error) = scan {
            return Outcome::Skipped {
                reason: format!("the overlap registry can't be checked: {error}"),
            };
        }
        // (A ferric marker inside a candidate or in an ancestor dir, one not
        // registered yet, is checked by the pass in `trim`: one walk.)
    }
    // With `managed_roots` evidence only, an explicit delete needs the
    // target idle long enough: a build since the plan resets that.
    if matches!(plan.action, Action::Delete)
        && matches!(plan.managed, Ok(Evidence::ManagedRoots))
        && now_ms().saturating_sub(effective_last_use_ms(&entry, Some(stamp_mtime)))
            < cfg.prune.delete_idle_days.saturating_mul(86_400_000)
    {
        return Outcome::Skipped {
            reason: "it was used within [prune] delete_idle_days".to_owned(),
        };
    }
    match plan.action {
        Action::Delete => delete(home, plan, &mut entry, lease, kache, in_use),
        Action::Trim => {
            // Under the locks, the cheap check of each item again.
            let before = items.clone();
            let items: Vec<Item> = items
                .into_iter()
                .filter(|item| item.still_selected(&plan.target, false))
                .collect();
            if plan.seen.incremental && items.len() != before.len() {
                return Outcome::Skipped {
                    reason: dropped_candidate(&before, &items),
                };
            }
            if items.is_empty() {
                return Outcome::Skipped {
                    reason: "no planned item is still selected".to_owned(),
                };
            }
            trim(
                home,
                plan,
                &items,
                &mut entry,
                (trim_removal, lease, kache, overlap),
                in_use,
                pacer,
                &mut work,
            )
        }
        Action::Nothing { .. } => unreachable!("handled above"),
    }
}

/// Why an aside copy must not be deleted.
enum AsideVeto {
    /// It is the renamed directory: it may go back to its name.
    Ours(String),
    /// It is not proven to be the renamed directory: it never goes back to
    /// the name of the target.
    NotOurs(String),
}

impl AsideVeto {
    fn reason(&self) -> &str {
        match self {
            AsideVeto::Ours(why) | AsideVeto::NotOurs(why) => why,
        }
    }
}

/// Step 4.3's checks of an aside copy: `Some(veto)` when it must not be
/// deleted.
fn aside_in_use(
    aside: &Path,
    ids: (u64, u64),
    in_use: InUse<'_>,
    work: &mut Work,
    held: &[CargoLock],
) -> Option<AsideVeto> {
    // The identity first: what is found at the name is the directory that was
    // renamed, or nothing else in it is looked at.
    let dir = match cargo_lock_root(aside, Some(ids)) {
        Ok(dir) => dir,
        Err(error) => {
            return Some(AsideVeto::NotOurs(format!(
                "it isn't the renamed directory: {error}"
            )));
        }
    };
    check_aside_use(&dir, aside, in_use, work, held)
}

fn check_aside_use(
    dir: &crate::fsat::Dir,
    aside: &Path,
    in_use: InUse<'_>,
    work: &mut Work,
    held: &[CargoLock],
) -> Option<AsideVeto> {
    let ours = AsideVeto::Ours;
    // A test pause point.
    crate::fault::pause("prune.aside-identity-checked");
    // The sources are looked for in the directory that was checked.
    for name in ["Cargo.toml", ".git"] {
        match dir.stat(OsStr::new(name)) {
            Ok(None) => {}
            Ok(Some(_)) => return Some(ours("source appeared in it".to_owned())),
            Err(error) => return Some(ours(format!("source can't be checked: {error}"))),
        }
    }
    if let Err(error) = verify_cargo_locks(dir, work, held) {
        return Some(ours(format!("its .cargo-lock can't be checked: {error}")));
    }
    match in_use(&[aside], true) {
        Ok(None) => None,
        Ok(Some(why)) => Some(ours(why)),
        Err(error) => Some(ours(format!("processes can't be scanned: {error}"))),
    }
}

fn delete(
    home: &Home,
    plan: &Plan,
    entry: &mut Entry,
    lease: File,
    kache: File,
    in_use: InUse<'_>,
) -> Outcome {
    let Some(ids) = plan.seen.ids else {
        return Outcome::Skipped {
            reason: "T is gone".to_owned(),
        };
    };
    let registry = home.targets_dir().join(format!("{}.json", plan.id));
    // Every rename and the delete are relative to W, opened once and never
    // through a symlink (the predicate made T exactly `W/target`).
    let w = match crate::fsat::Dir::open(&plan.worktree) {
        Ok(w) => w,
        Err(error) => {
            return Outcome::Skipped {
                reason: format!("its worktree can't be opened: {error}"),
            };
        }
    };
    let t_name = std::ffi::OsStr::new("target");
    if let Some(why) = mount_reason(&plan.target) {
        return Outcome::Skipped { reason: why };
    }
    if !matches!(w.ids(t_name), Ok(Some((now, true))) if now == ids) {
        return Outcome::Skipped {
            reason: "W/target isn't the planned directory".to_owned(),
        };
    }
    let mut work = Work::new(locked_work_limit());
    work.whole_target = true;
    let lock_root = match cargo_lock_root(&plan.target, Some(ids)) {
        Ok(root) => root,
        Err(error) => {
            return Outcome::Skipped {
                reason: format!("a .cargo-lock can't be checked: {error}"),
            };
        }
    };
    let cargo_locks = match cargo_lock_held_charged(&lock_root, &mut work) {
        Ok(Some(locks)) => locks,
        Ok(None) => {
            return Outcome::Skipped {
                reason: "Cargo holds a lock".to_owned(),
            };
        }
        Err(error) => {
            return Outcome::Skipped {
                reason: format!("a .cargo-lock can't be checked: {error}"),
            };
        }
    };
    let scan = work.used;
    let before_record = scan.saturating_add(cargo_locks.locks.len() as u64);
    let required = before_record.saturating_add(2 * cargo_locks.looks(scan));
    if !work.reserve(cargo_locks.looks(scan)) || !work.room_for(required) {
        return Outcome::Skipped {
            reason: format!(
                "a .cargo-lock can't be checked: need {} entries for all the checks (limit {})",
                scan.saturating_add(required),
                work.max
            ),
        };
    }
    // The target is scanned again just before the record: a `.cargo-lock`
    // where there was none (in a directory that had none, or in a new one)
    // leaves it alone, and each held lock name still leads to the held file.
    match cargo_locks.recheck(&lock_root, &mut work) {
        Ok(true) => {}
        Ok(false) => {
            return Outcome::Skipped {
                reason: "a .cargo-lock appeared after the scan".to_owned(),
            };
        }
        Err(error) => {
            return Outcome::Skipped {
                reason: format!("a .cargo-lock can't be checked: {error}"),
            };
        }
    }
    // 4.1: bump the generation, set `deleting` and record the exact aside
    // path and T's dev and inode, in one atomic write.
    let suffix = match aside_suffix() {
        Ok(suffix) => suffix,
        Err(error) => {
            return Outcome::Failed {
                error: format!("name the aside copy: {error}"),
            };
        }
    };
    let aside_name =
        std::ffi::OsString::from(format!("{}{suffix}", crate::layout::WHOLE_ASIDE_PREFIX));
    let aside = plan.worktree.join(&aside_name);
    entry.generation += 1;
    entry.state = "deleting".to_owned();
    entry.pending = Some(Pending::Deleting {
        aside: aside.clone(),
        dev: ids.0,
        ino: ids.1,
        generation: entry.generation,
        parent_ids: w.self_stat().ok().map(|st| st.ids),
    });
    if let Err(error) = target::write_atomic_json(&registry, entry) {
        return Outcome::Failed {
            error: format!("record the delete: {error}"),
        };
    }
    crate::fault::pause("prune.delete-recorded");
    // 4.2: rename T aside, if W/target still is the planned directory (a swap
    // after the record is never moved; the record is undone).
    if !matches!(w.ids(t_name), Ok(Some((now, true))) if now == ids) {
        // An undo that cannot be made durable is a failure with its cause,
        // never a clean skip. The record on disk is then either the deleting
        // one (the write failed before the replacement) or the active one
        // (the replacement happened and its directory sync failed): both fit a
        // target that was never moved. A full fix, a deleting record that
        // stays authoritative until the undo is durable, is a separate change.
        if let Err(error) = undo_delete(&registry, entry) {
            return Outcome::Failed {
                error: format!(
                    "W/target isn't the planned directory at the rename, and the undo of the \
                     delete record is not durable: {error}; the record on disk may be the \
                     deleting one or the active one; the target was not moved"
                ),
            };
        }
        return Outcome::Skipped {
            reason: "W/target isn't the planned directory at the rename".to_owned(),
        };
    }
    if let Err(error) = w.rename_new(t_name, &aside_name) {
        if let Err(undo) = undo_delete(&registry, entry) {
            return Outcome::Failed {
                error: format!(
                    "rename aside: {error}; the delete record could not be undone: {undo}"
                ),
            };
        }
        return Outcome::Failed {
            error: format!("rename aside: {error}"),
        };
    }
    crate::fault::trace("prune.aside-renamed");
    // The rename reaches the disk before anything is deleted.
    // (Debug builds, the contract tests: this sync fails once.)
    #[cfg(debug_assertions)]
    let synced = if crate::fault::active("delete-rename-sync-error") {
        Err(io::Error::other("injected sync error"))
    } else {
        w.sync()
    };
    #[cfg(not(debug_assertions))]
    let synced = w.sync();
    // A rename that is not durable is a veto like the others: the copy goes
    // back, or stays as a conflict, while the locks are still held.
    let veto = match synced {
        Err(error) => Some(AsideVeto::Ours(format!(
            "the rename can't be made durable: {error}"
        ))),
        Ok(()) => {
            crate::fault::trace("prune.aside-synced");
            crate::fault::pause("prune.renamed");
            aside_in_use(&aside, ids, in_use, &mut work, &cargo_locks.locks)
        }
    };
    // 4.3 and 4.4: the aside copy is in use: rename it back (still holding
    // the lease, so a waiting builder never sees a half-state), or, if T
    // exists again, leave it for a person as a durable conflict.
    if let Some(veto) = veto {
        let why = veto.reason().to_owned();
        // A test pause point.
        crate::fault::pause("prune.aside-vetoed");
        // It goes back only if it is still the renamed directory at its name.
        let may_go_back = matches!(veto, AsideVeto::Ours(_))
            && matches!(w.ids(&aside_name), Ok(Some((now, true))) if now == ids);
        if may_go_back
            && matches!(w.ids(t_name), Ok(None))
            && w.rename_new(&aside_name, t_name).is_ok()
        {
            // The rename back reaches the disk before the record goes: a
            // crash can't leave the record cleared and T still aside.
            if let Err(error) = w.sync() {
                return Outcome::Failed {
                    error: format!("sync the rename back: {error}"),
                };
            }
            if let Err(error) = undo_delete(&registry, entry) {
                return Outcome::Failed {
                    error: format!(
                        "the target was renamed back, but the delete record could not be \
                         undone: {error}"
                    ),
                };
            }
            let outcome = Outcome::RenamedBack { reason: why };
            emit_action(home, plan, "delete", &plan.target, 0, &outcome);
            return outcome;
        }
        entry.state = "conflict".to_owned();
        entry.pending = Some(Pending::Conflict {
            aside: aside.clone(),
        });
        if let Err(error) = write_conflict(&registry, entry) {
            return Outcome::Failed {
                error: format!("record the conflict: {error}"),
            };
        }
        let outcome = Outcome::Conflict { aside };
        crate::events::emit(
            home,
            "prune.conflict",
            serde_json::json!({ "target": plan.target.display().to_string(), "reason": why, "result": outcome }),
        );
        return outcome;
    }
    // 4.5: unused: record `deleted` (the aside record stays until the copy
    // is gone), and only then release the locks and delete the copy.
    let previous = entry.pending.clone().expect("delete record");
    let spec = [ClaimSpec(&w, &aside, ids, true)];
    let (claiming, copies) =
        match claim_copies(home, entry, Some("deleted"), &previous, &spec, |_| {}) {
            Ok(claimed) => claimed,
            Err(error) => return Outcome::Failed { error },
        };
    let copy = &copies[0];
    let ent = OsStr::new(CLAIM_ENTRY);
    let bound = || {
        open_verified_claim_dir(&plan.worktree, copy)
            .is_ok_and(|(_, dir)| matches!(dir.ids(ent), Ok(Some((now, true))) if now == ids))
    };
    drop((kache, lease));
    // A checkout that appeared in T since the plan's deep walk (a `git
    // worktree add` or a clone into it) went aside with it: keep the copy
    // for a person. No build can reach the copy by name, so this walk
    // costs builds nothing.
    crate::fault::pause("prune.unlocked");
    if !bound() {
        return Outcome::Skipped {
            reason: "the aside copy changed".to_owned(),
        };
    }
    let git = walk_dir_for_git(copy.dir_copy.as_ref().expect("dir copy"), &copy.path);
    crate::fault::pause("prune.after-git");
    if !bound() {
        return Outcome::Skipped {
            reason: "the aside copy changed".to_owned(),
        };
    }
    if let Err(why) = git {
        return conflict_after_unlock(home, plan, &copy.path, &why);
    }
    let Ok((_, claim_dir)) = open_verified_claim_dir(&plan.worktree, copy) else {
        return Outcome::Skipped {
            reason: "the aside copy changed".to_owned(),
        };
    };
    let mut freed = 0u64;
    let removed = match claim_dir.ids(ent) {
        Ok(Some((now, true))) if now == ids => claim_dir.remove_expected_outcome_guarded(
            ent,
            ids,
            None,
            Some(&mut || open_verified_parent(&plan.worktree, copy.parent_ids).map(|_| ())),
            (
                Some(&copy.copy_rm),
                &mut cargo_locks.before_delete(&copy.path, Some(ids), &mut work),
            ),
            Some(&mut |b: u64| freed += b),
        ),
        Ok(_) => {
            return Outcome::Skipped {
                reason: "the aside copy isn't the renamed directory".to_owned(),
            };
        }
        Err(error) => {
            return Outcome::Skipped {
                reason: format!("the aside copy can't be checked: {error}"),
            };
        }
    };
    drop(claim_dir);
    let outcome = match removed {
        Ok(crate::fsat::Removal::AlreadyAbsent) => {
            return Outcome::Skipped {
                reason: "the aside copy changed".to_owned(),
            };
        }
        Ok(crate::fsat::Removal::Removed) => match remove_claim_dir(&plan.worktree, copy) {
            // The removal reaches the disk before the record goes. If the
            // sync or clear fails, the record stays for a person to reconcile.
            Ok(()) => clear_pending(
                home,
                &plan.id,
                &plan.worktree,
                copy,
                &aside_name,
                &claiming,
                freed,
            ),
            Err(error) => whole_cleanup_failure(&plan.worktree, copy, freed, error),
        },
        Err(error) if crate::fsat::is_refusal(&error) => Outcome::Skipped {
            reason: error.to_string(),
        },
        Err(error) => Outcome::Partial {
            bytes: freed,
            error: format!("delete {}: {error}", copy.path.display()),
        },
    };
    emit_action(
        home,
        plan,
        "delete",
        &plan.target,
        outcome.freed(),
        &outcome,
    );
    outcome
}

fn undo_delete(registry: &Path, entry: &mut Entry) -> io::Result<()> {
    entry.state = "active".to_owned();
    entry.pending = None;
    #[cfg(debug_assertions)]
    {
        if crate::fault::active("delete-undo-write-error") {
            return Err(io::Error::other("injected write error"));
        }
        if crate::fault::active("delete-undo-sync-error") {
            crate::fsat::FAIL_NEXT_DIR_SYNC.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    target::write_atomic_json(registry, entry)
}

/// The suffix of an aside name: the pid, the time and 16 random hex digits,
/// so no other process can name it in advance. The aside rename is
/// exclusive too ([`crate::fsat::Dir::rename_new`]).
fn aside_suffix() -> io::Result<String> {
    // Debug builds only: a fixed suffix, so a test can take the name first.
    if crate::fault::active("aside-fixed-name") {
        return Ok("fixed".to_owned());
    }
    Ok(format!(
        "{}-{}-{}",
        std::process::id(),
        now_ms(),
        crate::fsat::random_hex()?
    ))
}

/// Writes a conflict record, with a few retries (50 ms apart): a failed
/// write would leave a delete record, and a later pass could then delete
/// the copy that the contract leaves for a person.
fn write_conflict(registry: &Path, entry: &Entry) -> io::Result<()> {
    let mut tries = 0;
    loop {
        tries += 1;
        // Debug builds only: the write fails (counted, `#n`).
        let written = if crate::fault::active("conflict-write-fails") {
            Err(io::Error::other("injected conflict write failure"))
        } else {
            target::write_atomic_json(registry, entry)
        };
        match written {
            Ok(()) => return Ok(()),
            Err(error) if tries >= 3 => return Err(error),
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}

/// Turns the delete record of `id` for `aside` into a durable conflict,
/// under the lease (with its brief bounded retry). `false`: not recorded.
/// The delete record then stays, and every later pass walks the copy
/// again before it deletes anything.
fn record_conflict(home: &Home, id: &str, aside: &Path) -> bool {
    let Ok(Some(_lease)) = crate::lease::try_exclusive_briefly(home, id) else {
        return false;
    };
    let Some(mut entry) = target::entry(home, id) else {
        return false;
    };
    if matches!(&entry.pending, Some(Pending::Claiming { claims, .. }) if claims.iter().any(|c| c.claimed == aside || c.aside == aside))
    {
        entry.state = "conflict".to_owned();
        return write_conflict(&home.targets_dir().join(format!("{id}.json")), &entry).is_ok();
    }
    if !matches!(&entry.pending, Some(Pending::Deleting { aside: a, .. }) if a == aside) {
        return false;
    }
    entry.state = "conflict".to_owned();
    entry.pending = Some(Pending::Conflict {
        aside: aside.to_path_buf(),
    });
    write_conflict(&home.targets_dir().join(format!("{id}.json")), &entry).is_ok()
}

/// A delete whose copy holds a checkout, found after the locks were
/// released: the copy stays, recorded as a conflict if possible.
fn conflict_after_unlock(home: &Home, plan: &Plan, aside: &Path, why: &str) -> Outcome {
    let recorded = record_conflict(home, &plan.id, aside);
    let outcome = Outcome::Conflict {
        aside: aside.to_path_buf(),
    };
    crate::events::emit(
        home,
        "prune.conflict",
        serde_json::json!({ "target": plan.target.display().to_string(), "reason": why, "recorded": recorded, "result": outcome }),
    );
    outcome
}

fn parent_without_claim(at: &Path, copy: &ClaimedCopy) -> Result<crate::fsat::Dir, String> {
    let held = |path: &Path| {
        format!(
            "removal claim held: cannot confirm absence at {}. Do not delete or move this path by hand.",
            path.display()
        )
    };
    let parent = open_verified_parent(at, copy.parent_ids).map_err(|_| held(at))?;
    for name in [&copy.dir_name, &copy.dir_rm] {
        if !matches!(parent.ids(name), Ok(None)) {
            return Err(held(&at.join(name)));
        }
    }
    Ok(parent)
}

/// Re-verifies the recorded worktree identity and absence of both claim and
/// aside names, syncs the worktree, and clears `pending` through
/// [`clear_record`]; any check, sync, or clear failure keeps the record.
#[allow(clippy::too_many_arguments)]
fn clear_pending(
    home: &Home,
    id: &str,
    worktree: &Path,
    copy: &ClaimedCopy,
    aside_name: &OsStr,
    pending: &Pending,
    bytes: u64,
) -> Outcome {
    crate::fault::pause("prune.before-clear-pending");
    let absent_in_recorded = || {
        parent_without_claim(worktree, copy)
            .ok()
            .filter(|dir| matches!(dir.ids(aside_name), Ok(None)))
    };
    let note = match absent_in_recorded() {
        Some(parent) => {
            if parent.sync().is_err() {
                Some(ClearFailure::ParentSyncFailed.note(pending))
            } else {
                crate::fault::pause("prune.before-clear-record");
                match clear_record(home, id, |record| {
                    record == pending && absent_in_recorded().is_some()
                }) {
                    Ok(note) => note,
                    Err(e) => Some(e.note(pending)),
                }
            }
        }
        None => Some(format!(
            "the worktree or claim absence could not be confirmed. {}",
            claim_note(pending)
        )),
    };
    note.map_or(Outcome::Done { bytes }, |error| Outcome::Partial {
        bytes,
        error,
    })
}

const CLAIM_HOLD_NOTE: &str = "recovery skips the removal claim and no supported tool resolves it \
    yet; do not delete or move its paths by hand";

fn whole_cleanup_failure(
    worktree: &Path,
    copy: &ClaimedCopy,
    bytes: u64,
    error: io::Error,
) -> Outcome {
    Outcome::Partial {
        bytes,
        error: format!(
            "copy removed; claim directory cleanup failed: {}: {error}; \
             the claiming record stays; {CLAIM_HOLD_NOTE}",
            worktree.join(&copy.dir_name).display()
        ),
    }
}

const TRIM_CLAIM_NOTE: &str = "Unpaced recovery checks the trim claim and leaves surviving \
    copies in place; do not delete or move its paths by hand";

fn claim_note(pending: &Pending) -> &'static str {
    match pending {
        Pending::Claiming { previous, .. } if matches!(**previous, Pending::Trimming { .. }) => {
            TRIM_CLAIM_NOTE
        }
        _ => CLAIM_HOLD_NOTE,
    }
}

enum ClearFailure {
    Unconfirmed,
    LeaseUnavailable,
    LeaseBusy,
    RegistrationUnreadable,
    ParentSyncFailed,
}

impl ClearFailure {
    fn note(self, pending: &Pending) -> String {
        let sweeping = matches!(pending, Pending::Sweeping { .. });
        let whole = matches!(pending, Pending::Claiming { previous, .. } if matches!(**previous, Pending::Deleting { .. }));
        let recovery = if sweeping || whole {
            "leaves it"
        } else {
            "checks it again"
        };
        let note = match self {
            Self::Unconfirmed => format!("the record update could not be confirmed. {CLEAR_DOC}"),
            Self::LeaseUnavailable => format!(
                "the lease could not be taken, so a record may remain; recovery {recovery}. \
                 {CLEAR_DOC}"
            ),
            Self::LeaseBusy => format!(
                "the lease is busy, so a record may remain; recovery {recovery}. {CLEAR_DOC}"
            ),
            Self::RegistrationUnreadable => format!(
                "the registration could not be read, so a record may remain; recovery does not \
                 read it. {CLEAR_DOC}"
            ),
            Self::ParentSyncFailed if sweeping => format!(
                "a parent directory could not be synced after deletion; the sweeping record may \
                 remain, and recovery leaves it. {CLEAR_DOC}"
            ),
            Self::ParentSyncFailed if whole => format!(
                "a parent directory could not be synced after deletion; the removal claim may \
                 remain, and recovery leaves it. {CLEAR_DOC}"
            ),
            Self::ParentSyncFailed if matches!(pending, Pending::Claiming { .. }) => format!(
                "a parent directory could not be synced after deletion; the removal claim may \
                 remain. {CLEAR_DOC}"
            ),
            Self::ParentSyncFailed => format!(
                "a parent directory could not be synced after deletion; the trimming record may \
                 remain, and recovery checks it again. The deletes may not be durable. {CLEAR_DOC}"
            ),
        };
        if matches!(pending, Pending::Claiming { .. }) {
            note.replace(CLEAR_DOC, claim_note(pending))
        } else {
            note
        }
    }
}

/// [`clear_pending`] through the record write that reads the registry back
/// (W4). A clear that failed returns what a person needs to know: the
/// registry's state, what remains, and how to clear it by hand.
fn clear_record(
    home: &Home,
    id: &str,
    matches: impl Fn(&Pending) -> bool,
) -> Result<Option<String>, ClearFailure> {
    update_record(home, id, matches, None)
}

fn update_record(
    home: &Home,
    id: &str,
    matches: impl Fn(&Pending) -> bool,
    replacement: Option<Pending>,
) -> Result<Option<String>, ClearFailure> {
    update_bound_record(home, id, |_, pending| matches(pending), replacement)
}

fn update_bound_record(
    home: &Home,
    id: &str,
    mut matches: impl FnMut(&Entry, &Pending) -> bool,
    replacement: Option<Pending>,
) -> Result<Option<String>, ClearFailure> {
    // A brief, bounded retry: a hold of a few milliseconds (a child that a
    // fork gave a copy of the lease, until it execs) shouldn't leave the
    // record behind. A build that holds the lease longer wins: the record
    // stays.
    let _lease = crate::lease::try_exclusive_briefly(home, id)
        .map_err(|_| ClearFailure::LeaseUnavailable)?
        .ok_or(ClearFailure::LeaseBusy)?;
    let (before, before_raw) = match target::stored(home, id) {
        Ok(target::Stored::Entry(entry, raw)) => (*entry, raw),
        Ok(target::Stored::Absent) => return Err(ClearFailure::Unconfirmed),
        Ok(target::Stored::Unreadable(_)) => return Err(ClearFailure::RegistrationUnreadable),
        Err(_) => {
            return Ok(Some(format!(
                "the registration could not be checked, so a record may remain. {CLEAR_DOC}"
            )));
        }
    };
    let mut entry = before.clone();
    let mut matches = |pending: &Pending| matches(&before, pending);
    if entry.pending.as_ref().is_some_and(&mut matches) {
        let is_update = replacement.is_some();
        if let Some(next_pending) = replacement {
            entry.pending = Some(next_pending);
        } else {
            match (entry.state.as_str(), entry.pending.take()) {
                ("trimming", _) => entry.state = "active".to_owned(),
                // A delete whose copy is gone: `active` if the rename never
                // happened (T is still the recorded directory), else `deleted`.
                ("deleting", Some(Pending::Deleting { dev, ino, .. })) => {
                    entry.state = if target::ids(&entry.target) == Some((dev, ino)) {
                        "active"
                    } else {
                        "deleted"
                    }
                    .to_owned();
                }
                ("deleting", Some(Pending::Claiming { previous, .. })) => {
                    let same = matches!(*previous, Pending::Deleting { dev, ino, .. } if target::ids(&entry.target) == Some((dev, ino)));
                    entry.state = if same { "active" } else { "deleted" }.to_owned();
                }
                _ => {}
            }
        }
        let registry = home.targets_dir().join(format!("{id}.json"));
        let hint = clear_hint(&before.target);
        // What may remain depends on what the read-back saw, not on the
        // record that was read before the write.
        let of_record = |record: &Entry| match &record.pending {
            Some(Pending::Trimming { .. }) => {
                "a later pass finishes it (its asides are gone)".to_owned()
            }
            Some(Pending::Sweeping { .. }) => sweeping_clear_note(&before.target),
            Some(claim @ Pending::Claiming { .. }) => claim_note(claim).to_owned(),
            _ => format!("to clear it, {hint}"),
        };
        let verb = if is_update { "updated" } else { "cleared" };
        let mut last: Option<target::WriteFailed> = None;
        let mut saw_new = None;
        let mut landed = None;
        for attempt in 0..RECORD_TRIES {
            if attempt > 0 {
                let raw = target::read_registry(home, id);
                if raw.as_deref() != Some(before_raw.as_slice())
                    || !before.pending.as_ref().is_some_and(&mut matches)
                {
                    landed = Some(if let Some(err) = saw_new.take() {
                        let same = raw
                            .as_deref()
                            .and_then(|b| serde_json::from_slice::<Entry>(b).ok())
                            .is_some_and(|c| c == entry);
                        Landed::NotDurable(if same {
                            err
                        } else {
                            io::Error::other(format!("{err}; the registry now holds another entry"))
                        })
                    } else {
                        let failed = last.take().expect("attempt > 0");
                        Landed::Missed(failed.observed, failed.error)
                    });
                    break;
                }
            }
            match target::write_observed(&registry, "W4", &before, &entry) {
                Ok(()) => {
                    landed = Some(Landed::Durable);
                    break;
                }
                Err(failed) => {
                    if failed.observed == target::Observed::New && saw_new.is_none() {
                        saw_new = Some(io::Error::other(failed.error.to_string()));
                    }
                    last = Some(failed);
                    crate::fault::pause("prune.w4-after-try");
                }
            }
        }
        let landed = landed.unwrap_or_else(|| failed_attempts(saw_new, last));
        return Ok(match landed {
            Landed::Durable => None,
            Landed::NotDurable(error) => Some(format!(
                "the record was {verb}, but its directory sync failed ({error}): after a crash \
                 it may come back; {}",
                of_record(&before)
            )),
            Landed::Missed(observed, error) => {
                let after = match &observed {
                    // The read-back is the old record: its kind decides.
                    target::Observed::Old => of_record(&before),
                    target::Observed::Absent => {
                        "the next build registers the target again".to_owned()
                    }
                    // Not read back: nothing is promised.
                    _ if matches!(before.pending, Some(Pending::Claiming { .. })) => format!(
                        "the registry could not be read back, so a removal claim may remain; \
                         {}",
                        of_record(&before)
                    ),
                    _ => format!(
                        "the registry could not be read back, so a record may remain; a person \
                         must clear it: {hint}"
                    ),
                };
                Some(format!(
                    "the record could not be {verb} ({error}; {}); {after}",
                    describe_observed(&observed, &before)
                ))
            }
        });
    }
    Err(ClearFailure::Unconfirmed)
}

const CLAIM_ENTRY: &str = "copy";
const CLAIM_PREFIX: &str = ".ferric-claim-";
const TRIM_CLAIM_PREFIX: &str = ".ferric-claim-v2-";

struct ClaimSpec<'a>(&'a crate::fsat::Dir, &'a Path, (u64, u64), bool);

struct ClaimedCopy {
    dir_name: OsString,
    parent_ids: (u64, u64),
    claim_ids: (u64, u64),
    copy_rm: OsString,
    dir_rm: OsString,
    path: PathBuf,
    dir_copy: Option<crate::fsat::Dir>,
}

fn open_verified_parent(path: &Path, expected: (u64, u64)) -> io::Result<crate::fsat::Dir> {
    let dir = crate::fsat::Dir::open(path)?;
    if dir.self_stat()?.ids != expected {
        return Err(io::Error::other("the worktree directory changed"));
    }
    Ok(dir)
}

fn open_verified_claim_dir(
    worktree: &Path,
    copy: &ClaimedCopy,
) -> io::Result<(crate::fsat::Dir, crate::fsat::Dir)> {
    let w = open_verified_parent(worktree, copy.parent_ids)?;
    match w.ids(&copy.dir_name)? {
        Some((now, true)) if now == copy.claim_ids => {}
        _ => return Err(io::Error::other("the claim directory changed")),
    }
    let dir = w.child_owned(&copy.dir_name)?;
    if dir.self_stat()?.ids != copy.claim_ids {
        return Err(io::Error::other("the claim directory changed"));
    }
    Ok((w, dir))
}

fn remove_claim_dir_in(
    parent: &crate::fsat::Dir,
    name: &OsStr,
    expected: (u64, u64),
    priv_name: Option<&OsStr>,
) -> io::Result<()> {
    crate::fault::pause("prune.before-claim-dir-remove");
    let removed = parent.remove_verified_empty_dir(name, expected, priv_name);
    match (removed, sync_cleanup_parent(parent)) {
        (Ok(()), Ok(())) => Ok(()),
        (Ok(()), Err(sync)) => Err(io::Error::other(format!(
            "removed, but the parent sync failed: {sync}"
        ))),
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(sync)) => Err(io::Error::other(format!(
            "{error}; parent sync failed: {sync}"
        ))),
    }
}

fn sync_cleanup_parent(p: &crate::fsat::Dir) -> io::Result<()> {
    crate::fault::trace("prune.claim-cleanup-sync");
    if crate::fault::active("claim-cleanup-sync-error") {
        Err(io::Error::other("injected cleanup parent sync error"))
    } else {
        p.sync()
    }
}

fn remove_claim_dir(worktree: &Path, copy: &ClaimedCopy) -> io::Result<()> {
    let w = open_verified_parent(worktree, copy.parent_ids)?;
    remove_claim_dir_in(&w, &copy.dir_name, copy.claim_ids, Some(&copy.dir_rm))
}

const MARKER_VETO: &str =
    "a claimed copy holds a ferric target marker or Cargo lock or can't be checked";
const WORK_LIMIT_HOLD: &str = "work limit reached during post-claim verification; \
    claim held until inspection resolves it";

enum ClaimVerifyErr {
    MarkerOrRead,
    BudgetExhausted,
    Record(String),
}

impl ClaimVerifyErr {
    fn reason(&self) -> &str {
        match self {
            Self::MarkerOrRead => MARKER_VETO,
            Self::BudgetExhausted => WORK_LIMIT_HOLD,
            Self::Record(error) => error,
        }
    }

    fn outcome(self, message: String) -> Outcome {
        match self {
            Self::Record(_) => Outcome::Failed { error: message },
            _ => Outcome::Skipped { reason: message },
        }
    }
}

/// With the locks and parents open, the final walk needs one descriptor
/// per directory on the deepest path, one for the claim directory and one
/// for the current listing. The probe releases them before staging a claim.
fn probe_claim_descriptors(root: &crate::fsat::Dir, depth: usize) -> io::Result<()> {
    let mut probes = Vec::with_capacity(depth + 2);
    for _ in 0..depth + 2 {
        probes.push(root.as_fd().try_clone_to_owned()?);
    }
    Ok(())
}

fn verify_claimed_markers(
    items: &[(&crate::fsat::Dir, &ClaimedCopy, (u64, u64))],
    work: &mut Work,
) -> Result<(), ClaimVerifyErr> {
    let entry_name = OsStr::new(CLAIM_ENTRY);
    for &(parent_dir, copy, expected) in items {
        let Ok(Some(claim_dir)) = open_claimed_dir(parent_dir, copy) else {
            return Err(ClaimVerifyErr::MarkerOrRead);
        };
        match claim_dir.ids(entry_name) {
            Ok(Some((now, is_dir)))
                if now == expected
                    && (!is_dir
                        || !marker_through(
                            &claim_dir,
                            entry_name,
                            Some(expected),
                            work,
                            &mut |_| {},
                            false,
                        )) => {}
            _ if work.exhausted => return Err(ClaimVerifyErr::BudgetExhausted),
            _ => return Err(ClaimVerifyErr::MarkerOrRead),
        }
    }
    #[cfg(debug_assertions)]
    crate::fault::pause("prune.claim-verified");
    Ok(())
}

fn finish_trim_claim(
    home: &Home,
    before: &Entry,
    root_ids: Option<(u64, u64)>,
    record: &mut Pending,
    items: &[(&crate::fsat::Dir, &ClaimedCopy, (u64, u64))],
    work: &mut Work,
) -> Result<(), ClaimVerifyErr> {
    verify_claimed_markers(items, work)?;
    let changed = || ClaimVerifyErr::Record("the trim registration or claim changed".to_owned());
    let mut intent = before.clone();
    intent.pending = Some(record.clone());
    let expected = serde_json::to_vec(&intent).map_err(|_| changed())?;
    if target::read_registry(home, &before.id).as_deref() != Some(expected.as_slice()) {
        return Err(changed());
    }
    if cargo_lock_root(&before.target, root_ids).is_err() {
        return Err(ClaimVerifyErr::Record("the trim target changed".to_owned()));
    }
    let ids = (before.dev, before.ino);
    if before.id != target::target_id(&before.target) || root_ids != Some(ids) {
        return Ok(());
    }
    let mut verified = intent.clone();
    let Some(Pending::Claiming {
        previous,
        claims,
        trim_verified,
    }) = &mut verified.pending
    else {
        return Err(changed());
    };
    if !matches!(**previous, Pending::Trimming { .. })
        || claims.is_empty()
        || claims.len() != items.len()
        || trim_verified.is_some()
    {
        return Err(changed());
    }
    *trim_verified = Some(target::TrimVerification {
        target_id: before.id.clone(),
        root_ids: ids,
        reg_id: before.reg_id.clone(),
    });
    let registry = home.targets_dir().join(format!("{}.json", before.id));
    target::write_observed(&registry, "trim-verified", &intent, &verified).map_err(|failed| {
        ClaimVerifyErr::Record(format!(
            "cannot confirm a durable trim verification: {}; {}",
            failed.error,
            describe_observed(&failed.observed, &intent)
        ))
    })?;
    *record = verified.pending.expect("verified trim claim");
    crate::fault::pause("prune.trim-proof-synced");
    Ok(())
}

fn held_claim_message(reason: &str, copies: &[ClaimedCopy]) -> String {
    let paths: Vec<_> = copies
        .iter()
        .map(|c| c.path.display().to_string())
        .collect();
    format!(
        "removal claim held: {reason}; {} claimed copies stay aside ({}); {TRIM_CLAIM_NOTE}",
        copies.len(),
        paths.join(", ")
    )
}

#[derive(Default)]
struct ClaimProgress {
    bytes: u64,
    removed: bool,
}

const REPLACED_RECORD: &str = "a different record is pending for this target";

enum ClaimResolution {
    Cleared,
    Replaced,
}

#[derive(Default)]
struct ClaimCleanup<'pass> {
    retried: bool,
    matched: Option<(File, crate::fsat::Stat, &'pass Pending)>,
}

impl<'pass> ClaimCleanup<'pass> {
    fn lease(&mut self, home: &Home, id: &str) -> io::Result<File> {
        crate::fault::pause("prune.before-trim-cleanup-lease");
        if self.matched.is_some() {
            crate::fault::pause("prune.before-next-cleanup-lease");
        }
        crate::fault::trace("prune.cleanup-attempt");
        if let Some(lease) = crate::lease::try_exclusive(home, id)? {
            return Ok(lease);
        }
        if !self.retried {
            self.retried = true;
            crate::fault::trace("prune.cleanup-retry");
            if let Some(lease) = crate::lease::try_exclusive_briefly(home, id)? {
                return Ok(lease);
            }
        }
        Err(io::Error::other("the lease is busy during trim cleanup"))
    }

    fn check(
        &mut self,
        home: &Home,
        id: &str,
        pending: &'pass Pending,
    ) -> io::Result<Option<ClaimResolution>> {
        use std::io::Read as _;
        let previous = self.matched.take();
        let unreadable = |_: io::Error| io::Error::other("the record can't be read");
        let registry = match target::registry(home) {
            Ok(dir) => dir,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Ok(Some(ClaimResolution::Cleared));
            }
            Err(error) => return Err(unreadable(error)),
        };
        let name = format!("{id}.json");
        let Some(mut file) = registry
            .open_existing(OsStr::new(&name), false)
            .map_err(unreadable)?
        else {
            return Ok(Some(ClaimResolution::Cleared));
        };
        let stat = if previous.is_some() && crate::fault::active("cleanup-stat-error") {
            Err(io::Error::other("registration stat error"))
        } else {
            crate::fsat::file_stat(&file)
        }
        .map_err(unreadable)?;
        if let Some((_, saved, checked)) = &previous
            && *saved == stat
            && std::ptr::eq(*checked, pending)
        {
            self.matched = previous;
            return Ok(None);
        }
        crate::fault::trace("prune.cleanup-decode");
        let mut text = String::new();
        file.read_to_string(&mut text).map_err(unreadable)?;
        let entry: Entry = serde_json::from_str(&text)
            .map_err(|_| io::Error::other("the record can't be decoded"))?;
        match entry.pending.as_ref() {
            Some(record) if record == pending => {
                self.matched = Some((file, stat, pending));
                Ok(None)
            }
            Some(_) => Ok(Some(ClaimResolution::Replaced)),
            None => Ok(Some(ClaimResolution::Cleared)),
        }
    }
}

fn remove_claimed_copy<'pass>(
    (home, id, pending, cleanup): (&Home, &str, &'pass Pending, &mut ClaimCleanup<'pass>),
    parent_dir: &crate::fsat::Dir,
    parent_path: &Path,
    copy: &ClaimedCopy,
    expected: (u64, u64),
    (progress, before): (&mut ClaimProgress, &mut crate::fsat::Before<'_>),
    on_resolved: impl FnOnce(ClaimResolution),
) -> Result<io::Result<crate::fsat::Removal>, (bool, &'static str)> {
    let entry_name = OsStr::new(CLAIM_ENTRY);
    let claim_dir = match open_claimed_dir(parent_dir, copy) {
        Ok(Some(d)) => d,
        Ok(None) => return Err((false, "the claim directory changed")),
        Err(_) => return Err((true, "the claim directory can't be checked")),
    };
    match claim_dir.ids(entry_name) {
        Ok(Some((now, _))) if now == expected => {}
        Ok(_) => return Err((false, "the aside isn't the renamed entry")),
        Err(_) => return Err((true, "the aside can't be checked")),
    }
    let res = claim_dir.remove_expected_outcome_guarded(
        entry_name,
        expected,
        None,
        None,
        (Some(&copy.copy_rm), before),
        Some(&mut |bytes| progress.bytes += bytes),
    );
    drop(claim_dir);
    Ok(res.and_then(|r| {
        if matches!(r, crate::fsat::Removal::Removed) {
            progress.removed = true;
            let lease = cleanup.lease(home, id);
            #[cfg(debug_assertions)]
            if crate::fault::active("trace-cleanup-sleeps") {
                crate::fault::trace("prune.cleanup-attempt-end");
            }
            let _lease = lease?;
            match cleanup.check(home, id, pending)? {
                Some(state) => on_resolved(state),
                None => remove_claim_dir(parent_path, copy)?,
            }
        }
        Ok(r)
    }))
}

fn open_claimed_dir(
    parent: &crate::fsat::Dir,
    copy: &ClaimedCopy,
) -> io::Result<Option<crate::fsat::Dir>> {
    match parent.ids(&copy.dir_name)? {
        Some((now, true)) if now == copy.claim_ids => {
            let dir = parent.child_owned(&copy.dir_name)?;
            if dir.self_stat()?.ids == copy.claim_ids {
                Ok(Some(dir))
            } else {
                Ok(None)
            }
        }
        _ => Ok(None),
    }
}

fn claim_copies(
    home: &Home,
    before: &Entry,
    state: Option<&str>,
    previous: &Pending,
    specs: &[ClaimSpec<'_>],
    mut on_move: impl FnMut(&RemovalClaim),
) -> Result<(Pending, Vec<ClaimedCopy>), String> {
    let ok = |d: &crate::fsat::Dir, n: &OsStr, ids, dir: bool| matches!(d.ids(n), Ok(Some((now, is_dir))) if now == ids && (!dir || is_dir));
    let prefix = if matches!(previous, Pending::Trimming { .. }) {
        TRIM_CLAIM_PREFIX
    } else {
        CLAIM_PREFIX
    };
    let stage = |s: &ClaimSpec<'_>| -> Result<_, String> {
        let (Some(pp), Some(an)) = (s.1.parent(), s.1.file_name()) else {
            return Err("the aside has no parent or name".to_owned());
        };
        let p_ids = s.0.self_stat().map_err(|e| format!("parent: {e}"))?.ids;
        let name = OsString::from(format!(
            "{prefix}{}",
            crate::fsat::random_hex().map_err(|e| format!("claim name: {e}"))?
        ));
        let copy_rm = format!(
            ".ferric-rm-{}",
            crate::fsat::random_hex().map_err(|e| format!("claim name: {e}"))?
        );
        let dir_rm = format!(
            ".ferric-rm-{}",
            crate::fsat::random_hex().map_err(|e| format!("claim name: {e}"))?
        );
        s.0.mkdir_new(&name, 0o700)
            .map_err(|e| format!("claim dir {}: {e}", pp.join(&name).display()))?;
        crate::fault::pause("prune.claim-dir-created");
        let (dir, st) = s.0.child_owned_stat(&name).map_err(|error| {
            format!(
                "cannot verify claim directory {}: {error}; \
                 the new directory may remain",
                pp.join(&name).display()
            )
        })?;
        let cleanup_one = |primary: String| -> String {
            match remove_claim_dir_in(s.0, &name, st.ids, Some(OsStr::new(&dir_rm))) {
                Ok(()) => primary,
                Err(rb) => format!(
                    "{primary}; cleanup {} (private {dir_rm}): {rb}",
                    pp.join(&name).display()
                ),
            }
        };
        if st.ids.0 != p_ids.0 || !ok(s.0, an, s.2, s.3) {
            return Err(cleanup_one(
                "the aside copy or claim directory changed".to_owned(),
            ));
        }
        let synced = if crate::fault::active("claim-stage-sync-error") {
            Err(io::Error::other("injected staging sync error"))
        } else {
            dir.sync().and_then(|()| s.0.sync())
        };
        if let Err(e) = synced {
            return Err(cleanup_one(format!("sync claim dir: {e}")));
        }
        let claim_ids = st.ids;
        let claim = RemovalClaim {
            aside: s.1.to_path_buf(),
            claimed: pp.join(&name).join(CLAIM_ENTRY),
            ids: s.2,
            parent_ids: p_ids,
            claim_ids,
            copy_rm: Some(copy_rm),
            dir_rm: Some(dir_rm),
        };
        Ok((name, claim, an.to_os_string()))
    };
    let cleanup_staged = |mut primary: String, staged: &[(OsString, RemovalClaim, OsString)]| {
        for (s, (name, c, _)) in specs.iter().zip(staged) {
            let priv_rm = c.dir_rm.as_deref().map(OsStr::new);
            if let Err(rb) = remove_claim_dir_in(s.0, name, c.claim_ids, priv_rm) {
                primary.push_str(&format!(
                    "; cleanup {} (private {}): {rb}",
                    Path::new(name).display(),
                    c.dir_rm.as_deref().unwrap_or("")
                ));
            }
        }
        primary
    };
    let mut staged = Vec::with_capacity(specs.len());
    for s in specs {
        match stage(s) {
            Ok(item) => staged.push(item),
            Err(e) => return Err(cleanup_staged(e, &staged)),
        }
    }
    let record = Pending::Claiming {
        previous: Box::new(previous.clone()),
        claims: staged.iter().map(|(_, c, _)| c.clone()).collect(),
        trim_verified: None,
    };
    let mut next = before.clone();
    next.state = state.map_or_else(|| before.state.clone(), str::to_owned);
    next.pending = Some(record.clone());
    let registry = home.targets_dir().join(format!("{}.json", before.id));
    if let Err(failed) = target::write_observed(&registry, "claim", before, &next) {
        let mut msg = format!("record the removal claim: {}", failed.error);
        if matches!(failed.observed, target::Observed::Old) {
            msg = cleanup_staged(msg, &staged);
        }
        return Err(msg);
    }
    crate::fault::pause("prune.claim-recorded");
    let ent = OsStr::new(CLAIM_ENTRY);
    for (index, (s, (dir_name, c, an))) in specs.iter().zip(&staged).enumerate() {
        let dir =
            s.0.child_owned(dir_name)
                .map_err(|e| format!("open claim dir: {e}"))?;
        if !dir.self_stat().is_ok_and(|x| x.ids == c.claim_ids) || !ok(s.0, an, c.ids, s.3) {
            return Err(
                "the aside copy or claim directory changed before the claim rename".to_owned(),
            );
        }
        s.0.rename_new_into(an, &dir, ent)
            .map_err(|e| format!("claim {}: {e}", c.aside.display()))?;
        on_move(c);
        if index == 0 && specs.len() > 1 {
            crate::fault::pause("prune.claim-first-move");
        }
    }
    crate::fault::pause("prune.claim-renamed");
    let mut copies = Vec::with_capacity(staged.len());
    for (s, (dir_name, c, _)) in specs.iter().zip(staged) {
        let dir =
            s.0.child_owned(&dir_name)
                .map_err(|e| format!("open claim dir: {e}"))?;
        if !dir.self_stat().is_ok_and(|x| x.ids == c.claim_ids)
            || !s.0.self_stat().is_ok_and(|x| x.ids == c.parent_ids)
        {
            return Err("the claim directory changed".to_owned());
        }
        let is_dir = match dir.ids(ent) {
            Ok(Some((now, is_dir))) if now == c.ids && (!s.3 || is_dir) => is_dir,
            _ => return Err("the claimed copy changed".to_owned()),
        };
        let copy = if is_dir {
            let d = dir
                .child(ent)
                .map_err(|e| format!("open claimed copy: {e}"))?;
            if !d.self_stat().is_ok_and(|x| x.ids == c.ids) {
                return Err("the claimed copy changed".to_owned());
            }
            s.3.then_some(d)
        } else {
            None
        };
        if crate::fault::active("claim-sync-error") {
            return Err("a directory could not be synced: injected claim sync error".to_owned());
        }
        dir.sync()
            .and_then(|()| s.0.sync())
            .map_err(|e| format!("a directory could not be synced: {e}"))?;
        copies.push(ClaimedCopy {
            dir_name,
            parent_ids: c.parent_ids,
            claim_ids: c.claim_ids,
            copy_rm: OsString::from(c.copy_rm.expect("copy_rm")),
            dir_rm: OsString::from(c.dir_rm.expect("dir_rm")),
            path: c.claimed,
            dir_copy: copy,
        });
    }
    Ok((record, copies))
}

/// Deletes the aside `name` in `dir` (the entry `ids`), each file counted
/// by `pacer` first (see [`crate::fsat::Dir::remove_expected_paced`]).
fn paced_remove(
    dir: &crate::fsat::Dir,
    name: &std::ffi::OsStr,
    ids: (u64, u64),
    pacer: &mut Pacer<'_>,
    progress: &mut ClaimProgress,
    before: &mut crate::fsat::Before<'_>,
) -> io::Result<crate::fsat::Removal> {
    #[cfg(debug_assertions)]
    let mut charged = false;
    dir.remove_expected_outcome_guarded(
        name,
        ids,
        Some(&mut |bytes| {
            pacer.step(bytes)?;
            #[cfg(debug_assertions)]
            if crate::fault::active("paced-fail-after-second-charge")
                && std::mem::replace(&mut charged, true)
            {
                return Err(io::Error::other("injected failure after the second charge"));
            }
            Ok(())
        }),
        None,
        (None, before),
        Some(&mut |bytes| progress.bytes += bytes),
    )
}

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

    /// The fixed text that a message or an event shows.
    fn phrase(self) -> &'static str {
        match self {
            Cause::Changed => "it is no longer the entry that was seen right after its rename",
            Cause::NameTaken => "its old name is taken",
            Cause::NameUnchecked => "its old name can't be checked",
            Cause::RenameBackFailed => "the rename back failed",
            Cause::ParentNotSynced => "it went back, but its parent directory could not be synced",
        }
    }
}

/// How many copies have each cause, keyed by the fixed text of the cause.
fn cause_counts(causes: impl Iterator<Item = Cause>) -> std::collections::BTreeMap<String, u64> {
    let mut counts = std::collections::BTreeMap::new();
    for cause in causes {
        *counts.entry(cause.phrase().to_owned()).or_insert(0) += 1;
    }
    counts
}

/// A copy that stays aside: its original path, its aside path, its seen
/// identity, and why it is listed.
type HeldCopy = (PathBuf, PathBuf, Option<(u64, u64)>, Cause, String);

/// An item that a trim renames aside: its open parent, the aside name, and
/// the identity and kind of the copy right after the rename.
struct TrimMove<'a> {
    item: &'a Item,
    dir: std::rc::Rc<crate::fsat::Dir>,
    aside: std::ffi::OsString,
    seen: Option<((u64, u64), bool)>,
}

/// How many times a record write that holds or restores is tried.
const RECORD_TRIES: usize = 3;

/// What a record write that was tried up to [`RECORD_TRIES`] times left.
enum Landed {
    /// The new record is on disk, and durable.
    Durable,
    /// The new record is on disk (read back), but its directory sync failed.
    NotDurable(io::Error),
    /// The new record is not on disk: what the registry holds, and why.
    Missed(target::Observed, io::Error),
}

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

/// Writes `to` over `from` (the record write named `label` in the trim's
/// record model), trying again up to [`RECORD_TRIES`] times, and says what the
/// registry holds after the last failure. It never assumes what an error means.
fn write_tries(registry: &Path, label: &str, from: &Entry, to: &Entry) -> Landed {
    let mut last = None;
    for _ in 0..RECORD_TRIES {
        match target::write_observed(registry, label, from, to) {
            Ok(()) => return Landed::Durable,
            Err(failed) => last = Some(failed),
        }
    }
    failed_attempts(None, last)
}

/// The record that `entry` holds, for a message.
fn describe_record(entry: &Entry) -> String {
    match &entry.pending {
        Some(Pending::Trimming { .. }) => "the finishable trimming record".to_owned(),
        Some(Pending::Sweeping {
            held: Some(why), ..
        }) => {
            let why: String = why.chars().take(80).collect();
            format!("a sweeping record with a held reason ({why})")
        }
        Some(Pending::Sweeping { held: None, .. }) => "the sweeping record".to_owned(),
        Some(Pending::Claiming { .. }) => "the removal claim record".to_owned(),
        Some(_) => "a pending record".to_owned(),
        None => "an active entry with no record".to_owned(),
    }
}

/// What a trim knows about the registry while it rolls back. The last DURABLE
/// record (W1) and what the read-back said about the finishable one (W2) are
/// kept apart: a W2 that could not be read back is neither the one nor the
/// other, and the outcome never promises what was not seen.
struct Known {
    /// The record that is durable: the W1 entry.
    durable: Entry,
    /// W2 was tried: the entry it wrote, and what was read back after it.
    w2: Option<(Entry, target::Observed)>,
}

impl Known {
    fn first(w1: &Entry) -> Self {
        Known {
            durable: w1.clone(),
            w2: None,
        }
    }

    /// The entry that the next write's read-back compares with the old state:
    /// the finishable record only if it was read back as the new one.
    fn expected(&self) -> &Entry {
        match &self.w2 {
            Some((entry, target::Observed::New)) => entry,
            _ => &self.durable,
        }
    }

    /// The finishable record may be on disk (it was read back, or the
    /// read-back could not tell).
    fn finishable_may_be_on_disk(&self) -> bool {
        matches!(
            &self.w2,
            Some((_, target::Observed::New | target::Observed::Unreadable(_)))
        )
    }

    /// What may come back after a crash, for a message.
    fn may_return(&self) -> String {
        if self.finishable_may_be_on_disk() {
            "the held record or the finishable trimming record".to_owned()
        } else {
            describe_record(&self.durable)
        }
    }
}

/// `text` cut to `max` characters, for a message (the record keeps it all).
fn bounded(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        let head: String = text.chars().take(max).collect();
        format!("{head}... (the record has the rest)")
    }
}

/// What the registry holds after a record write that did not land.
fn describe_observed(observed: &target::Observed, disk: &Entry) -> String {
    match observed {
        target::Observed::Old => format!("the record on disk is {}", describe_record(disk)),
        target::Observed::Absent => "the registration file is gone".to_owned(),
        target::Observed::Unreadable(why) => {
            format!("the registry entry can't be read back ({why})")
        }
        target::Observed::New => "the new record is on disk".to_owned(),
    }
}

/// What a person does about a sweeping record that no copy needs.
fn clear_hint(target: &Path) -> String {
    format!(
        "run `ferric targets forget {}` (it drops the registration; the next build registers \
         the target again; first make sure that no renamed copy is left aside for it)",
        target.display()
    )
}

fn sweeping_clear_note(target: &Path) -> String {
    format!(
        "the sweeping record may remain, and recovery leaves it; to clear it, {}",
        clear_hint(target)
    )
}

/// The first record write (W1) of a trim failed, before any copy was moved:
/// what the registry holds decides what happens. The old record is intact
/// (nothing to undo); a record that landed is cleared again (W4, tried up to
/// [`RECORD_TRIES`] times); if that can't be done, the outcome says that the
/// `sweeping` record may remain, and how a person clears it.
fn first_record_failed(
    plan: &Plan,
    registry: &Path,
    before: &Entry,
    w1: &Entry,
    failed: target::WriteFailed,
) -> Outcome {
    let error = failed.error;
    match failed.observed {
        target::Observed::Old => Outcome::Failed {
            error: format!(
                "record the trim: {error}; nothing was moved, and the old record is intact"
            ),
        },
        target::Observed::Absent => Outcome::Failed {
            error: format!(
                "record the trim: {error}; nothing was moved, but the registration file is \
                 gone: the next build registers the target again"
            ),
        },
        target::Observed::Unreadable(why) => Outcome::Failed {
            error: format!(
                "record the trim: {error}; nothing was moved, but the registry entry can't be \
                 read back ({why}): a sweeping record may remain, and recovery leaves it: to \
                 clear it, {}",
                clear_hint(&plan.target)
            ),
        },
        target::Observed::New => {
            // The first record landed and only its directory sync failed.
            match write_tries(registry, "W4", w1, before) {
                Landed::Durable => Outcome::Failed {
                    error: format!(
                        "record the trim: {error}; the first record had landed, and it was \
                         cleared again; nothing was moved"
                    ),
                },
                Landed::NotDurable(clear_error) => Outcome::Failed {
                    error: format!(
                        "record the trim: {error}; the first record had landed and was cleared \
                         again, but that clear is not durable ({clear_error}): after a crash a \
                         sweeping record may be back, and recovery leaves it; nothing was \
                         moved; to clear it, {}",
                        clear_hint(&plan.target)
                    ),
                },
                Landed::Missed(observed, clear_error) => Outcome::Failed {
                    error: format!(
                        "record the trim: {error}; the first record had landed and could not be \
                         cleared again ({clear_error}; {}): the sweeping record may remain, and \
                         recovery leaves it, so the target can't be pruned until a person clears \
                         it; nothing was moved; to clear it, {}",
                        describe_observed(&observed, w1),
                        clear_hint(&plan.target)
                    ),
                },
            }
        }
    }
}

/// Puts every copy that a pass renamed aside back at its name, after a verify
/// of the copies failed (the locks are still held). A copy goes back only if
/// it is still the entry that was seen right after the rename and its old name
/// is free; any other copy stays aside, under a `sweeping` record with `held`
/// set (a per-copy cause), for a person, and recovery never removes it. The
/// parents are synced before the record changes. `disk` is the entry that the
/// registry holds now (the record model's W1 or W2 record). The record writes
/// are W3 (held) and W4 (cleared); each is read back on failure.
fn roll_back(
    plan: &Plan,
    entry: &mut Entry,
    registry: &Path,
    renamed: &[TrimMove<'_>],
    unsynced: &[TrimMove<'_>],
    reason: &str,
    known: &Known,
) -> Outcome {
    let disk = known.expected();
    // Copies that stay aside (not put back) and why, and copies that went back
    // but whose parent could not be synced (the record lists them too: they
    // may be at either name after a crash).
    let mut stay: Vec<(&TrimMove<'_>, (Cause, String))> = Vec::new();
    let mut unsure: Vec<&TrimMove<'_>> = Vec::new();
    let mut put_back: Vec<&TrimMove<'_>> = Vec::new();
    for m in renamed.iter().chain(unsynced.iter()).rev() {
        let name = m.item.path.file_name().unwrap_or_default();
        let seen_ok = m.seen.is_some() && matches!(m.dir.ids(&m.aside), Ok(seen) if seen == m.seen);
        // (Debug builds, the contract tests: the old-name lookup fails.)
        #[cfg(debug_assertions)]
        let lookup = if crate::fault::active("old-name-lookup-error") {
            Err(io::Error::other("injected lookup error"))
        } else {
            m.dir.ids(name)
        };
        #[cfg(not(debug_assertions))]
        let lookup = m.dir.ids(name);
        if !seen_ok {
            stay.push((m, (Cause::Changed, Cause::Changed.phrase().to_owned())));
        } else {
            match lookup {
                // Only a lookup that says "nothing there" frees the name; an
                // error is not "taken": it is not known.
                Ok(None) => match m.dir.rename_new(&m.aside, name) {
                    Ok(()) => put_back.push(m),
                    Err(error) => stay.push((
                        m,
                        (
                            Cause::RenameBackFailed,
                            format!("the rename back failed: {error}"),
                        ),
                    )),
                },
                Ok(Some(_)) => {
                    stay.push((m, (Cause::NameTaken, Cause::NameTaken.phrase().to_owned())))
                }
                Err(error) => stay.push((
                    m,
                    (
                        Cause::NameUnchecked,
                        format!("its old name can't be checked: {error}"),
                    ),
                )),
            }
        }
    }
    // Each restored parent is synced on its own, before the record changes:
    // a copy whose parent can't be synced is listed, the others are not.
    let mut synced_parents: Vec<(u64, u64)> = Vec::new();
    for m in &put_back {
        crate::fault::trace(&format!(
            "prune.rollback-sync:{}",
            m.item.path.parent().unwrap_or(&plan.target).display()
        ));
        // (Debug builds, the contract tests: the first sync fails.)
        #[cfg(debug_assertions)]
        let synced = if crate::fault::active("rollback-sync-error") {
            Err(io::Error::other("injected sync error"))
        } else {
            m.dir.sync()
        };
        #[cfg(not(debug_assertions))]
        let synced = m.dir.sync();
        if synced.is_ok()
            && let Ok(st) = m.dir.self_stat()
        {
            synced_parents.push(st.ids);
        }
    }
    // A copy is unsure only if its parent was never synced: a later sync of the
    // same parent covers the earlier restores in it.
    for m in &put_back {
        let synced = m
            .dir
            .self_stat()
            .is_ok_and(|st| synced_parents.contains(&st.ids));
        if !synced {
            unsure.push(m);
        }
    }
    let hint = clear_hint(&plan.target);
    if stay.is_empty() && unsure.is_empty() {
        // W4: every copy is back at its name: clear the record.
        let mut cleared = entry.clone();
        cleared.state = "active".to_owned();
        cleared.pending = None;
        let count = put_back.len();
        return match write_tries(registry, "W4", disk, &cleared) {
            Landed::Durable => {
                *entry = cleared;
                Outcome::Skipped {
                    reason: format!("left alone: {reason}; {count} renamed copies were put back"),
                }
            }
            Landed::NotDurable(error) => {
                *entry = cleared;
                Outcome::Skipped {
                    reason: format!(
                        "left alone: {reason}; {count} renamed copies were put back; the record \
                         was cleared, but its directory sync failed ({error}), so after a crash \
                         {} may come back (it names asides that are gone); if the target is \
                         skipped as held, to clear it, {hint}",
                        known.may_return()
                    ),
                }
            }
            Landed::Missed(observed, error) => {
                // A later pass is promised only for a finishable record that
                // was seen: read back as the record on disk. Any other record
                // (the held one, or one that could not be read back) is for
                // a person.
                let after = match (&observed, &disk.pending) {
                    (target::Observed::Old, Some(Pending::Trimming { .. })) => {
                        "a later pass finishes it (its asides are gone)".to_owned()
                    }
                    (target::Observed::Absent, _) => {
                        "the next build registers the target again".to_owned()
                    }
                    _ => format!("a person must clear it: {hint}"),
                };
                Outcome::Failed {
                    error: format!(
                        "{reason}; the copies went back, but the record could not be cleared: \
                         {error}; {}; it names asides that are gone; {after}",
                        describe_observed(&observed, disk)
                    ),
                }
            }
        };
    }
    let listed = |m: &TrimMove<'_>, cause: Cause, detail: String| -> HeldCopy {
        let parent = m.item.path.parent().unwrap_or(&plan.target);
        // The identity that was SEEN at the copy; none if none was seen.
        let ids = m.seen.map(|(ids, _)| ids);
        (
            m.item.path.clone(),
            parent.join(&m.aside),
            ids,
            cause,
            detail,
        )
    };
    let mut held: Vec<HeldCopy> = Vec::new();
    for (m, (cause, detail)) in &stay {
        held.push(listed(m, *cause, detail.clone()));
    }
    for m in &unsure {
        held.push(listed(
            m,
            Cause::ParentNotSynced,
            Cause::ParentNotSynced.phrase().to_owned(),
        ));
    }
    // The held reason: what started the rollback, and why EVERY listed copy is
    // listed. The record keeps all of them; only a message bounds what it
    // shows.
    let held_reason = format!(
        "{reason}; per copy: {}",
        held.iter()
            .map(|(path, _, _, _, detail)| format!("{}: {detail}", path.display()))
            .collect::<Vec<_>>()
            .join("; ")
    );
    // What a message shows is path-free: the fixed causes and how many copies
    // each one has. The record (a private file) keeps the paths and the detail.
    let causes = cause_counts(held.iter().map(|h| h.3));
    let shown = format!(
        "causes: {}",
        causes
            .iter()
            .map(|(phrase, n)| format!("{phrase} ({n})"))
            .collect::<Vec<_>>()
            .join("; ")
    );
    // W3: the held record, which recovery never removes.
    let count = held.len();
    let mut held_entry = entry.clone();
    held_entry.pending = Some(Pending::Sweeping {
        items: held
            .iter()
            .map(|(o, a, _, _, _)| (o.clone(), a.clone()))
            .collect(),
        ids: held.iter().map(|(_, _, i, _, _)| *i).collect(),
        held: Some(held_reason),
        causes: held.iter().map(|h| h.3.code().to_owned()).collect(),
    });
    let finishable = known.finishable_may_be_on_disk();
    match write_tries(registry, "W3", disk, &held_entry) {
        Landed::Durable => {
            *entry = held_entry;
            Outcome::Held {
                error: format!(
                    "{reason}; {count} renamed copies are listed in a held record, for a \
                     person (they stay aside, or went back without a durable sync); {shown}; \
                     to clear it, {hint}"
                ),
                causes,
            }
        }
        Landed::NotDurable(error) => Outcome::Held {
            causes,
            error: format!(
                "{reason}; {count} renamed copies are listed in a held record that is on disk, \
                 but its directory sync failed ({error}), so after a crash {} may come back{}; \
                 {shown}",
                known.may_return(),
                if finishable {
                    " (a later recovery could then delete these verified copies)"
                } else {
                    ""
                }
            ),
        },
        Landed::Missed(observed, error) => {
            let what = describe_observed(&observed, disk);
            let tail = if matches!(disk.pending, Some(Pending::Trimming { .. }))
                && observed == target::Observed::Old
            {
                // The finishable record was read back as the one on disk.
                "a later recovery may delete these verified copies: there is NO durable hold"
                    .to_owned()
            } else if finishable {
                "NO durable hold is known: a later recovery may delete these verified copies"
                    .to_owned()
            } else {
                format!("recovery never removes a sweeping record; to clear it, {hint}")
            };
            Outcome::Held {
                causes,
                error: format!(
                    "{reason}; {count} renamed copies could not be put back, and no held record \
                     could be written: {error}; {what}; {tail}"
                ),
            }
        }
    }
}

/// A trim aside that stays aside with its record is reported as an event
/// (`prune.action`, result `skipped`, with its bytes in `aside_bytes`).
fn report_kept_aside(
    home: &Home,
    target: &Path,
    action: &str,
    path: &Path,
    bytes: Option<u64>,
    reason: &str,
) {
    crate::events::emit(
        home,
        "prune.action",
        serde_json::json!({
            "target": target.display().to_string(),
            "action": action,
            "path": path.display().to_string(),
            "bytes": 0,
            "aside_bytes": bytes,
            "result": Outcome::Skipped { reason: reason.to_owned() },
        }),
    );
}

/// A path, and the identity and the bytes of the entry that was measured
/// (read together, from one walk). `None`: it was not measured.
type MeasuredPath = (PathBuf, Option<((u64, u64), u64)>);

/// The trim asides that stay aside with their record in one pass: how
/// many, their bytes, and what to report. The events are written only after
/// the locks are let go.
#[derive(Default)]
struct KeptAsides {
    count: usize,
    /// The bytes of the copies that were measured.
    bytes: u64,
    /// The copies whose bytes are not known (not measured, or another entry
    /// than the measured one).
    unknown: usize,
    events: Vec<(PathBuf, Option<u64>, String)>,
}

impl KeptAsides {
    fn add(&mut self, path: &Path, bytes: Option<u64>, reason: &str) {
        self.count += 1;
        match bytes {
            Some(bytes) => self.bytes += bytes,
            None => self.unknown += 1,
        }
        self.events
            .push((path.to_owned(), bytes, reason.to_owned()));
    }

    fn claim_failed(
        &mut self,
        specs: &[ClaimSpec<'_>],
        moved: &[(PathBuf, (u64, u64))],
        size_of: impl Fn(usize) -> Option<u64>,
    ) {
        for (position, ClaimSpec(dir, aside, recorded, _)) in specs.iter().enumerate() {
            let (path, now) = match moved.get(position) {
                Some((path, ids)) => {
                    let now = path
                        .parent()
                        .and_then(|parent| open_verified_parent(parent, *ids).ok())
                        .and_then(|claim| claim.ids(OsStr::new(CLAIM_ENTRY)).ok().flatten());
                    (path.as_path(), now)
                }
                None => (
                    *aside,
                    aside
                        .file_name()
                        .and_then(|name| dir.ids(name).ok().flatten()),
                ),
            };
            let bytes = if let Some((ids, _)) = now
                && ids == *recorded
                && aside
                    .parent()
                    .is_some_and(|parent| parent_still(parent, dir))
            {
                size_of(position)
            } else {
                None
            };
            self.add(path, bytes, "the removal claim could not be completed");
        }
    }

    fn emit(&self, home: &Home, target: &Path, action: &str) {
        for (path, bytes, reason) in &self.events {
            report_kept_aside(home, target, action, path, *bytes, reason);
        }
    }
}

/// What a recovery of a trim record reports besides its deletes: the
/// failures so far, the asides that don't match, and the asides that stay.
fn recovery_notes(errors: &[String], unmatched: usize, kept: &KeptAsides) -> Vec<String> {
    let mut notes = errors.to_vec();
    if unmatched > 0 {
        notes.push(format!(
            "{unmatched} recorded asides don't match their record: left alone"
        ));
    }
    if kept.count > 0 {
        let unknown = match kept.unknown {
            0 => String::new(),
            n => format!(", {n} not measured"),
        };
        notes.push(format!(
            "{} trim asides stay aside with their record ({} bytes{unknown})",
            kept.count, kept.bytes
        ));
    }
    notes
}

enum TrimAsideError {
    Changed,
    MarkerCheck,
    Read(io::Error),
}

/// The check of a renamed trim copy: it is still the planned entry, and no
/// ferric target marker is in it. `stream`: a recovery walks the copy as it
/// reads each directory. The live trim lists each directory first and then
/// looks at its entries (`stream` false): an entry that changed while its
/// parent was listed is seen.
fn verify_trim_aside(
    dir: &crate::fsat::Dir,
    name: &OsStr,
    expected: (u64, u64),
    work: &mut Work,
    stream: bool,
) -> Result<(), TrimAsideError> {
    verify_trim_aside_hooked(dir, name, expected, work, stream, &mut |_| {})
}

/// The check of the live trim: each directory is listed first.
fn verify_live_trim_aside(
    dir: &crate::fsat::Dir,
    name: &OsStr,
    expected: (u64, u64),
    work: &mut Work,
) -> Result<(), TrimAsideError> {
    verify_live_trim_aside_hooked(dir, name, expected, work, &mut |_| {})
}

/// [`verify_live_trim_aside`], with `hook` called at the points of the walk
/// (the contract tests change the copy there).
fn verify_live_trim_aside_hooked(
    dir: &crate::fsat::Dir,
    name: &OsStr,
    expected: (u64, u64),
    work: &mut Work,
    hook: &mut dyn FnMut(&str),
) -> Result<(), TrimAsideError> {
    verify_trim_aside_hooked(dir, name, expected, work, false, hook)
}

/// [`verify_trim_aside`], with `hook` called at the points of the walk (the
/// contract tests change the copy there).
fn verify_trim_aside_hooked(
    dir: &crate::fsat::Dir,
    name: &OsStr,
    expected: (u64, u64),
    work: &mut Work,
    stream: bool,
    hook: &mut dyn FnMut(&str),
) -> Result<(), TrimAsideError> {
    let Some(st) = dir.stat(name).map_err(TrimAsideError::Read)? else {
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

#[allow(clippy::too_many_arguments, reason = "one call site, in apply")]
fn trim(
    home: &Home,
    plan: &Plan,
    items: &[Item],
    entry: &mut Entry,
    locks: (Option<File>, File, File, Vec<File>),
    in_use: InUse<'_>,
    pacer: &mut Pacer<'_>,
    work: &mut Work,
) -> Outcome {
    let (trim_removal, lease, kache, overlap) = locks;
    // 4.T1: no cargo builds there, and no process runs from a trimmed path.
    let lock_root = match cargo_lock_root(&plan.target, plan.seen.ids) {
        Ok(root) => root,
        Err(error) => {
            return Outcome::Skipped {
                reason: format!("a .cargo-lock can't be checked: {error}"),
            };
        }
    };
    let used_before_scan = work.used;
    let cargo_locks = match cargo_lock_held_charged(&lock_root, work) {
        Ok(Some(locks)) => locks,
        Ok(None) => {
            return Outcome::Skipped {
                reason: "Cargo holds a lock".to_owned(),
            };
        }
        Err(error) => {
            return Outcome::Skipped {
                reason: format!("a .cargo-lock can't be checked: {error}"),
            };
        }
    };
    let scan = work.used - used_before_scan;
    let paths = scan_roots(items.iter().map(|i| i.path.as_path()));
    match in_use(&paths, false) {
        Ok(None) => {}
        Ok(Some(why)) => return Outcome::Skipped { reason: why },
        Err(error) => {
            return Outcome::Skipped {
                reason: format!("processes can't be scanned: {error}"),
            };
        }
    }
    crate::fault::pause("prune.deep-check");
    // 4.T2: open each item's directory inside T (never through a
    // symlink), check that the item is still the planned entry, and record
    // the trim set with its aside names and identities.
    // The one pass under the locks.
    let mut pass = match Pass::new(&plan.target, work, plan.seen.incremental, plan.seen.ids) {
        Ok(pass) => pass,
        Err(why) => {
            return Outcome::Skipped {
                reason: format!("left alone: {why}"),
            };
        }
    };
    let mut moves: Vec<TrimMove<'_>> = Vec::new();
    let mut failures: Vec<(&Item, String, Option<u64>)> = Vec::new();
    // One rule: in a SWEEP, a candidate that drops out after the selection and
    // before the record leaves the WHOLE target (nothing is recorded or
    // renamed). An ordinary aged trim skips only that item: its eligibility is
    // its own.
    macro_rules! drop_item {
        ($item:expr, $why:expr) => {{
            let why: String = $why;
            if plan.seen.incremental {
                return Outcome::Skipped {
                    reason: format!("left alone: {}: {why}", $item.path.display()),
                };
            }
            failures.push(($item, why, None));
            continue;
        }};
    }
    for item in items {
        let (Some(parent), Some(name)) = (item.path.parent(), item.path.file_name()) else {
            drop_item!(item, "no parent directory".to_owned());
        };
        if let Some(why) = mount_reason(&item.path) {
            drop_item!(item, why);
        }
        let dir = match pass.parent_of(&item.path) {
            Ok(dir) => dir,
            Err(why) => {
                // Past the cap the whole target waits for the next pass, in
                // both modes: an item that dropped out of the middle would
                // leave the moves of earlier parents to be recorded.
                if pass.capped {
                    return Outcome::Skipped {
                        reason: format!("left alone: {why}"),
                    };
                }
                drop_item!(item, why);
            }
        };
        let _ = parent;
        if !matches!(dir.ids(name), Ok(Some((now, _))) if Some(now) == item.ids) {
            drop_item!(item, "it isn't the planned entry".to_owned());
        }
        // Under the locks, through the descriptor that the rename will use: a
        // strict deep walk of the entry. Its identity is the planned one; an
        // aged item is still aged by everything under it; a sweep candidate
        // holds no file larger than a batch or a day's cap (the pacer would
        // refuse it, but only after the rename).
        if (item.older_than_days.is_some() || plan.seen.incremental)
            && let Err(why) = locked_deep_check(&dir, name, item, pacer, pass.work)
        {
            drop_item!(item, why);
        }
        let suffix = match aside_suffix() {
            Ok(suffix) => suffix,
            Err(error) => {
                drop_item!(item, format!("name its aside: {error}"));
            }
        };
        let aside =
            std::ffi::OsString::from(format!(".{}.ferric-trim-{suffix}", name.to_string_lossy()));
        // An aside name that the file system can't take is refused here,
        // before the record (not by a failed rename after it).
        if aside.len() > ASIDE_NAME_MAX {
            drop_item!(
                item,
                format!("its aside name is longer than {ASIDE_NAME_MAX} bytes")
            );
        }
        moves.push(TrimMove {
            item,
            dir,
            aside,
            seen: None,
        });
        crate::fault::pause("prune.pass-item");
    }
    crate::fault::pause("prune.pass-done");
    // Every kept parent is still what its path names, before the record.
    let walked: Vec<Walked<'_>> = moves
        .iter()
        .filter(|m| m.item.older_than_days.is_some() || plan.seen.incremental)
        .filter_map(|m| {
            Some(Walked {
                dir: &m.dir,
                name: m.item.path.file_name()?,
                ids: m.item.ids,
                path: &m.item.path,
            })
        })
        .collect();
    if let Err(why) = pass.finish(&walked) {
        return Outcome::Skipped {
            reason: format!("left alone: {why}"),
        };
    }
    // The target is scanned again before the record and the renames: a
    // `.cargo-lock` where there was none (in a directory that had none, or in
    // a new one) leaves it alone, and each held lock name still leads to the
    // held file. The root and the kept parents are compared once more after
    // it, just before the record.
    match cargo_locks.recheck(&lock_root, &mut *pass.work) {
        Ok(true) => {}
        Ok(false) => {
            return Outcome::Skipped {
                reason: "a .cargo-lock appeared after the scan".to_owned(),
            };
        }
        Err(error) => {
            return Outcome::Skipped {
                reason: format!("a .cargo-lock can't be checked: {error}"),
            };
        }
    }
    crate::fault::pause("prune.locks-rechecked");
    if let Err(why) = pass.check_parents() {
        return Outcome::Skipped {
            reason: format!("left alone: {why}"),
        };
    }
    if !pass.work.reserve(2 * cargo_locks.looks(scan)) {
        return Outcome::Skipped {
            reason: format!(
                "a .cargo-lock can't be checked: more than {} entries for all the checks",
                pass.work.max
            ),
        };
    }
    let renames: Vec<(PathBuf, PathBuf)> = moves
        .iter()
        .map(|m| {
            let parent = m.item.path.parent().unwrap_or(&plan.target);
            (m.item.path.clone(), parent.join(&m.aside))
        })
        .collect();
    let ids: Vec<_> = moves.iter().map(|m| m.item.ids).collect();
    // The incremental sweep's trim gets its own record kind: by the plan
    // (the planner's sealed `incremental` flag), never by the pacer, so an
    // ordinary trim with a limited pacer never writes a sweep record.
    let record = if plan.seen.incremental {
        Pending::Sweeping {
            items: renames.clone(),
            ids,
            held: None,
            causes: Vec::new(),
        }
    } else {
        Pending::Trimming {
            items: renames.clone(),
            ids,
        }
    };
    let registry = home.targets_dir().join(format!("{}.json", plan.id));
    // The record model of a trim (docs/pruning.md): W1 writes a record that recovery
    // never removes, before any rename; W2 promotes it after the verify; W3
    // holds the copies that can't go back; W4 clears the record. Each write is
    // read back when it fails, and acts on what the registry holds.
    let before = entry.clone();
    entry.state = "trimming".to_owned();
    // Until the renamed copies are verified, the record that is on disk is one
    // that recovery never removes (a `sweeping` record with `held` set): a
    // crash, or a failed write, at any point before the verify passes can
    // then never lead a later pass to delete a copy that was not verified. An
    // ordinary trim's `trimming` record (which recovery finishes) is written
    // only after the verify. A sweep's record is a `sweeping` one already.
    entry.pending = Some(match &record {
        Pending::Trimming { items, ids } => Pending::Sweeping {
            items: items.clone(),
            ids: ids.clone(),
            held: Some("the renamed copies are not verified yet".to_owned()),
            causes: Vec::new(),
        },
        other => other.clone(),
    });
    let w1 = entry.clone();
    if let Err(failed) = target::write_observed(&registry, "W1", &before, &w1) {
        return first_record_failed(plan, &registry, &before, &w1, failed);
    }
    crate::fault::pause("prune.trim-renaming");
    // 4.T3: rename each item aside, within its own (open) directory.
    let mut renamed: Vec<TrimMove<'_>> = Vec::new();
    // An aside whose rename isn't durable: never deleted this pass, and
    // the record stays, so a later pass (or a person) finds it.
    let mut keep_record = false;
    // Copies that were renamed but whose rename isn't durable: never deleted,
    // but moved all the same, so a verify failure puts them back too.
    let mut unsynced: Vec<TrimMove<'_>> = Vec::new();
    for mut m in moves {
        let name = m.item.path.file_name().unwrap_or_default();
        // Right before the rename: the entry at the name still has the
        // identity that was checked. A swap that came after the last verdict
        // is never moved. (The rename itself can't be bound to an inode; this
        // narrows the window to the instant between this check and the call.)
        if !matches!(m.dir.ids(name), Ok(Some((now, _))) if Some(now) == m.item.ids) {
            keep_record = true;
            failures.push((
                m.item,
                "it isn't the planned entry at the rename".to_owned(),
                None,
            ));
            continue;
        }
        crate::fault::pause("prune.trim-renaming-item");
        match m.dir.rename_new(name, &m.aside) {
            Err(error) => failures.push((m.item, format!("rename aside: {error}"), None)),
            // The rename reaches the disk before anything is deleted.
            Ok(()) => {
                // None when the read fails or the entry is gone: the verify
                // then fails (it can't prove what was moved).
                m.seen = m.dir.ids(&m.aside).ok().flatten();
                // (Debug builds, the contract tests: that read fails.)
                #[cfg(debug_assertions)]
                if crate::fault::active("seen-identity-read-error") {
                    m.seen = None;
                }
                // (Debug builds, the contract tests: the first observation
                // names another entry than the later one.)
                #[cfg(debug_assertions)]
                if crate::fault::active("seen-identity-mismatch") {
                    m.seen = m.seen.map(|((dev, ino), dir)| ((dev, ino ^ 1), dir));
                }
                // (Debug builds, the contract tests: this sync fails once.)
                #[cfg(debug_assertions)]
                let synced = if crate::fault::active("trim-rename-sync-error") {
                    Err(io::Error::other("injected sync error"))
                } else {
                    m.dir.sync()
                };
                #[cfg(not(debug_assertions))]
                let synced = m.dir.sync();
                match synced {
                    Ok(()) => renamed.push(m),
                    Err(error) => {
                        keep_record = true;
                        failures.push((m.item, format!("sync the rename aside: {error}"), None));
                        unsynced.push(m);
                    }
                }
            }
        }
    }
    crate::fault::trace("prune.trim-renamed");
    crate::fault::pause("prune.trim-renamed");
    // Verify EVERY renamed copy under the locks, before anything is deleted:
    // the rename is atomic, so what is in the copy is what would be deleted.
    // A marker, another entry, a failed read, the budget, or a root or parent
    // that moved: all of the copies go back (or are held, if one cannot go).
    let mut bad: Option<String> = None;
    let before_walk = pass.work.used;
    for m in renamed.iter().chain(unsynced.iter()) {
        let here = m.item.path.display();
        let Some((seen, _)) = m.seen else {
            bad = Some(format!(
                "the identity of the renamed copy of {here} could not be read right after the \
                 rename"
            ));
            break;
        };
        // W2 needs three identities to agree: the plan, the first observation
        // right after the rename, and the later one (below).
        if Some(seen) != m.item.ids {
            bad = Some(format!(
                "the renamed copy of {here} was another entry than the planned one when it was \
                 first seen after its rename"
            ));
            break;
        }
        if let Err(error) = verify_live_trim_aside(&m.dir, &m.aside, seen, pass.work) {
            bad = Some(match error {
                TrimAsideError::Changed => {
                    format!("the renamed copy of {here} isn't the planned entry")
                }
                TrimAsideError::MarkerCheck => format!(
                    "a ferric target marker or Cargo lock is inside the renamed copy of {here}, or it \
                     can't be checked"
                ),
                TrimAsideError::Read(error) => {
                    format!("the renamed copy of {here} can't be read: {error}")
                }
            });
            break;
        }
    }
    let marker_entries = pass.work.used - before_walk;
    if bad.is_none() {
        crate::fault::trace("prune.verify-walked");
    }
    if bad.is_none() && !unsynced.is_empty() {
        bad = Some("a rename could not be made durable".to_owned());
    }
    if bad.is_none()
        && !(renamed.is_empty() && unsynced.is_empty())
        && let Err(why) = pass.finish(&[])
    {
        bad = Some(why);
    }
    // The held locks once more, after the renames: the scan of the target
    // finds the same locks, each name leads to the held file, and no
    // directory that had no lock has one now. Any change puts the copies back.
    pass.work.reserved = cargo_locks.looks(scan);
    if bad.is_none()
        && let Err(error) = verify_cargo_locks(&lock_root, &mut *pass.work, &cargo_locks.locks)
    {
        bad = Some(format!(
            "a .cargo-lock can't be checked after the renames: {error}"
        ));
    }
    let ordinary_trim = matches!(record, Pending::Trimming { .. }) && !pacer.limited();
    if bad.is_none()
        && ordinary_trim
        && !pass
            .work
            .reserve_claims(&cargo_locks, renamed.len(), marker_entries)
    {
        bad = Some("work limit reached before trim claim verification".to_owned());
    }
    if let Some(reason) = bad {
        return roll_back(
            plan,
            entry,
            &registry,
            &renamed,
            &unsynced,
            &reason,
            &Known::first(&w1),
        );
    }
    crate::fault::trace("prune.trim-verified");
    // Verified: now the record may be the one that recovery finishes.
    let mut cleared = record.clone();
    if matches!(record, Pending::Trimming { .. }) {
        // The finishable record names only the copies that were really moved
        // and verified, not an item whose rename was skipped or failed.
        cleared = Pending::Trimming {
            items: renamed
                .iter()
                .map(|m| {
                    let parent = m.item.path.parent().unwrap_or(&plan.target);
                    (m.item.path.clone(), parent.join(&m.aside))
                })
                .collect(),
            ids: renamed.iter().map(|m| m.item.ids).collect(),
        };
        entry.pending = Some(cleared.clone());
        let w2 = entry.clone();
        // W2: the finishable record, after the verify.
        if let Err(failed) = target::write_observed(&registry, "W2", &w1, &w2) {
            // The last durable record (W1) and what the read-back said about
            // W2 are carried apart: nothing is guessed from one of them.
            let known = Known {
                durable: w1.clone(),
                w2: Some((w2.clone(), failed.observed)),
            };
            return roll_back(
                plan,
                entry,
                &registry,
                &renamed,
                &unsynced,
                &format!(
                    "the record of the verified trim can't be written: {}",
                    failed.error
                ),
                &known,
            );
        }
    }
    crate::fault::pause("prune.trim-promoted");
    let mut active_record = cleared.clone();
    let mut claimed_copies: Vec<Option<ClaimedCopy>> = (0..renamed.len()).map(|_| None).collect();
    // Items that the lookup refused before any delete started: nothing is gone.
    let mut refused: Vec<(&Item, String)> = Vec::new();
    if ordinary_trim && !renamed.is_empty() {
        let mut asides = Vec::new();
        for (idx, m) in renamed.iter().enumerate() {
            match m.dir.ids(&m.aside) {
                Ok(Some((now, _))) if Some(now) == m.item.ids => asides.push((
                    idx,
                    m.item.path.parent().unwrap_or(&plan.target).join(&m.aside),
                    now,
                )),
                Ok(_) => refused.push((m.item, "the aside isn't the renamed entry".to_owned())),
                Err(error) => {
                    refused.push((m.item, format!("the aside can't be checked: {error}")))
                }
            }
        }
        if !asides.is_empty() {
            let specs: Vec<_> = asides
                .iter()
                .map(|(i, p, ids)| ClaimSpec(&renamed[*i].dir, p, *ids, false))
                .collect();
            let report_prior = |mut message: String| {
                for (item, reason) in &refused {
                    let result = Outcome::Skipped {
                        reason: reason.clone(),
                    };
                    emit_action(home, plan, "trim", &item.path, 0, &result);
                }
                for (item, error, bytes) in &failures {
                    emit_trim_failure(home, plan, item, error, *bytes);
                    message.push_str(&format!("; {}: {error}", item.path.display()));
                }
                message
            };
            let mut moved = Vec::new();
            match claim_copies(home, entry, None, &cleared, &specs, |claim| {
                moved.push((claim.claimed.clone(), claim.claim_ids));
            }) {
                Ok((mut claimed_rec, copies)) => {
                    let check: Vec<_> = asides
                        .iter()
                        .zip(&copies)
                        .map(|(a, copy)| (&*renamed[a.0].dir, copy, a.2))
                        .collect();
                    if let Err(err) = finish_trim_claim(
                        home,
                        entry,
                        plan.seen.ids,
                        &mut claimed_rec,
                        &check,
                        pass.work,
                    ) {
                        drop((cargo_locks, overlap, kache, lease, trim_removal));
                        crate::fault::pause("prune.before-held-actions");
                        let reason = err.reason();
                        let skipped = |path: &Path, reason: String| {
                            emit_action(home, plan, "trim", path, 0, &Outcome::Skipped { reason });
                        };
                        for ((idx, _, _), copy) in asides.iter().zip(&copies) {
                            skipped(
                                &renamed[*idx].item.path,
                                format!("{reason}; claimed copy: {}", copy.path.display()),
                            );
                        }
                        let message = report_prior(held_claim_message(reason, &copies));
                        return err.outcome(message);
                    }
                    active_record = claimed_rec;
                    for ((idx, _, _), copy) in asides.into_iter().zip(copies) {
                        claimed_copies[idx] = Some(copy);
                    }
                }
                Err(error) => {
                    let mut kept = KeptAsides::default();
                    kept.claim_failed(&specs, &moved, |position| {
                        let item = renamed[asides[position].0].item;
                        item.measurement_complete.then_some(item.bytes)
                    });
                    drop((cargo_locks, overlap, kache, lease, trim_removal));
                    crate::fault::pause("prune.before-held-actions");
                    kept.emit(home, &plan.target, "trim");
                    let error = report_prior(recovery_notes(&[error], 0, &kept).join("; "));
                    return Outcome::Failed { error };
                }
            }
        }
    }
    // 4.T4: release the build locks, delete the asides (each still the planned
    // entry, through its directory's descriptor), clear `trimming` or `claiming`.
    drop((overlap, kache, lease));
    let mut check = cargo_locks.before_delete(&plan.target, plan.seen.ids, pass.work);
    let mut done: Vec<&Item> = Vec::new();
    let mut cleanup_errors = Vec::new();
    let mut cleanup = ClaimCleanup::default();
    let mut replaced = false;
    // Items whose delete started but failed: part of each may be gone.
    let mut maybe_freed = 0u64;
    let mut partial_removal = false;
    // Items the day's cap stopped (or never started): they stay aside under
    // the record, for a pass on a later day; the bytes freed before it.
    let mut deferred: Vec<(&Item, u64)> = Vec::new();
    let mut deferred_freed = 0u64;
    for (m, claimed) in renamed.iter().zip(&claimed_copies) {
        if ordinary_trim && claimed.is_none() {
            continue;
        }
        if pacer.exhausted() {
            deferred.push((m.item, 0));
            continue;
        }
        let before = pacer.counted();
        let mut progress = ClaimProgress::default();
        let removed = if let Some(c) = claimed {
            match m.item.ids {
                Some(expected) => match remove_claimed_copy(
                    (home, &plan.id, &active_record, &mut cleanup),
                    &m.dir,
                    m.item.path.parent().unwrap_or(&plan.target),
                    c,
                    expected,
                    (&mut progress, &mut check),
                    |state| replaced |= matches!(state, ClaimResolution::Replaced),
                ) {
                    Ok(res) => Some(res),
                    Err((_, why)) => {
                        refused.push((m.item, why.to_owned()));
                        None
                    }
                },
                None => {
                    refused.push((m.item, "the aside isn't the renamed entry".to_owned()));
                    None
                }
            }
        } else {
            match m.dir.ids(&m.aside) {
                Ok(Some((now, _))) if Some(now) == m.item.ids => Some(paced_remove(
                    &m.dir,
                    &m.aside,
                    now,
                    pacer,
                    &mut progress,
                    &mut check,
                )),
                Ok(_) => {
                    refused.push((m.item, "the aside isn't the renamed entry".to_owned()));
                    None
                }
                Err(error) => {
                    refused.push((m.item, format!("the aside can't be checked: {error}")));
                    None
                }
            }
        };
        match removed {
            None => {}
            Some(Ok(crate::fsat::Removal::Removed)) => done.push(m.item),
            Some(Ok(crate::fsat::Removal::AlreadyAbsent)) => {
                refused.push((m.item, "the aside is already absent".to_owned()));
            }
            Some(Err(error)) if progress.removed => {
                let note = format!("copy removed; claim directory cleanup failed: {error}");
                maybe_freed += progress.bytes;
                cleanup_errors.push((m.item, note, progress.bytes));
            }
            Some(Err(error)) if crate::fsat::is_refusal(&error) => {
                refused.push((m.item, error.to_string()));
            }
            Some(Err(error)) if crate::pace::is_stop(&error) => {
                let part = pacer.counted() - before;
                deferred_freed += part;
                deferred.push((m.item, part));
            }
            Some(Err(error)) => {
                let bytes = progress.bytes;
                partial_removal = true;
                maybe_freed += bytes;
                failures.push((m.item, format!("delete the aside: {error}"), Some(bytes)));
            }
        }
    }
    drop(check);
    // Items that were never renamed leave nothing behind: the record can
    // go once every renamed one is deleted, and the deletes are durable.
    let synced = renamed
        .iter()
        .all(|m| !crate::fault::active("trim-delete-sync-error") && m.dir.sync().is_ok());
    // The clear goes through the record write that reads the registry back
    // (W4): a failure is part of the outcome, with what remains and how a
    // person clears it.
    let claimed_total = claimed_copies.iter().filter(|c| c.is_some()).count();
    let all_done = done.len() == renamed.len()
        && (!keep_record || matches!(active_record, Pending::Claiming { .. }));
    let restore = !all_done
        && matches!(active_record, Pending::Claiming { .. })
        && claimed_total > 0
        && done.len() == claimed_total;
    let next = restore.then(|| {
        let (items, ids) = renamed
            .iter()
            .zip(&claimed_copies)
            .filter(|(_, c)| c.is_none())
            .map(|(m, _)| {
                let aside = m.item.path.parent().unwrap_or(&plan.target).join(&m.aside);
                ((m.item.path.clone(), aside), m.item.ids)
            })
            .unzip();
        Pending::Trimming { items, ids }
    });
    let clear_note = if replaced || !cleanup_errors.is_empty() {
        let mut notes = cleanup_errors
            .iter()
            .map(|(item, error, _)| format!("{}: {error}", item.path.display()))
            .collect::<Vec<_>>();
        if replaced {
            notes.push(REPLACED_RECORD.to_owned());
        }
        if !synced {
            notes.push("a parent directory could not be synced after deletion".to_owned());
        }
        Some(notes.join("; "))
    } else if all_done
        || matches!(&next, Some(Pending::Trimming { items, .. }) if !items.is_empty())
    {
        if !synced {
            Some(ClearFailure::ParentSyncFailed.note(&active_record))
        } else {
            if all_done {
                crate::fault::trace("prune.trim-record-cleared");
                crate::fault::pause("prune.before-trim-record-update");
            }
            let held = std::cell::Cell::new(None);
            let matches = |pending: &Pending| {
                if *pending != active_record {
                    if ordinary_trim {
                        held.set(Some(REPLACED_RECORD.to_owned()));
                    }
                    return false;
                }
                renamed.iter().zip(&claimed_copies).all(|(moved, claim)| {
                    let Some(copy) = claim else { return true };
                    let parent = moved.item.path.parent().unwrap_or(&plan.target);
                    parent_without_claim(parent, copy)
                        .map_err(|note| held.set(Some(note)))
                        .is_ok()
                })
            };
            let note = update_record(home, &plan.id, matches, next)
                .unwrap_or_else(|f| Some(f.note(&active_record)));
            held.take().or(note)
        }
    } else {
        None
    };
    drop(trim_removal);
    #[cfg(debug_assertions)]
    if crate::fault::active("report-open-parents") {
        crate::events::emit(
            home,
            "prune.pass",
            serde_json::json!({ "open_parents": pass.open_parents() }),
        );
    }
    let bytes: u64 = done.iter().map(|i| i.bytes).sum::<u64>() + maybe_freed + deferred_freed;
    for item in &done {
        emit_action(
            home,
            plan,
            "trim",
            &item.path,
            item.bytes,
            &Outcome::Done { bytes: item.bytes },
        );
    }
    for (item, error, bytes) in &cleanup_errors {
        emit_action(
            home,
            plan,
            "trim",
            &item.path,
            *bytes,
            &Outcome::Partial {
                bytes: *bytes,
                error: error.clone(),
            },
        );
    }
    for (item, error, bytes) in &failures {
        emit_trim_failure(home, plan, item, error, *bytes);
    }
    for (item, why) in &refused {
        emit_action(
            home,
            plan,
            "trim",
            &item.path,
            0,
            &Outcome::Skipped {
                reason: why.clone(),
            },
        );
    }
    for (item, part) in &deferred {
        emit_action(
            home,
            plan,
            "trim",
            &item.path,
            *part,
            &Outcome::Deferred {
                bytes: *part,
                reason: pacer.stop_reason(),
            },
        );
    }
    let outcome = trim_outcome(
        items.len(),
        bytes,
        partial_removal || !done.is_empty() || !cleanup_errors.is_empty(),
        (!deferred.is_empty()).then(|| (deferred.len(), pacer.stop_reason())),
        &failures
            .iter()
            .map(|(i, e, _)| (i.path.as_path(), e.as_str()))
            .collect::<Vec<_>>(),
        &refused
            .iter()
            .map(|(i, e)| (i.path.as_path(), e.as_str()))
            .collect::<Vec<_>>(),
    );
    match (outcome, clear_note) {
        (Outcome::Done { bytes }, Some(note)) => Outcome::Partial {
            bytes,
            error: format!("the copies were deleted, but {note}"),
        },
        (Outcome::Partial { bytes, error }, Some(note)) => Outcome::Partial {
            bytes,
            error: format!("{error}; {note}"),
        },
        (Outcome::Failed { error }, Some(note)) => Outcome::Failed {
            error: format!("{error}; {note}"),
        },
        (outcome, _) => outcome,
    }
}

fn emit_trim_failure(home: &Home, plan: &Plan, item: &Item, error: &str, bytes: Option<u64>) {
    let error = error.to_owned();
    let result = match bytes {
        Some(bytes) => Outcome::Partial { bytes, error },
        None => Outcome::Failed { error },
    };
    emit_action(home, plan, "trim", &item.path, result.freed(), &result);
}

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

/// Finishes what a pruner that died left, only from each entry's durable
/// record: a `deleting`/`deleted` record whose exact aside path exists with
/// the recorded dev and inode at the recorded generation, or a trim's
/// recorded asides. A conflict is never finished. Returns (target, outcome)
/// for each entry that had a record to finish.
#[must_use]
pub fn finish_leftovers(
    home: &Home,
    cfg: &Config,
    options: &Options,
    in_use: InUse<'_>,
) -> Vec<(PathBuf, Outcome)> {
    finish_leftovers_paced(home, cfg, options, in_use, &mut Pacer::unlimited())
}

/// [`finish_leftovers`] with a `pacer`. A limited pass skips ordinary
/// leftovers. Both modes leave `sweeping` records and their asides in place.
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
    let mut done = Vec::new();
    for entry in target::list(home) {
        if only.as_ref().is_some_and(|t| &entry.target != t) {
            continue;
        }
        let Some(pending) = entry.pending.clone() else {
            continue;
        };
        if matches!(pending, Pending::Conflict { .. }) {
            continue;
        }
        let paced = matches!(pending, Pending::Sweeping { .. });
        // (Debug builds, the contract tests: lets a `sweeping` record reach
        // `finish_one`, to test its own refusal.)
        let reach = paced && crate::fault::active("sweep-recovery-reach-finish-one");
        let outcome = if let Pending::Claiming {
            previous, claims, ..
        } = &pending
            && !matches!(**previous, Pending::Trimming { .. })
        {
            let locations = claims
                .iter()
                .map(|claim| format!("{} -> {}", claim.aside.display(), claim.claimed.display()))
                .collect::<Vec<_>>()
                .join(", ");
            Outcome::Skipped {
                reason: format!(
                    "removal claim may still be active; recovery skips it and no supported tool \
                     resolves it yet. Do not delete or move its paths by hand; check that no \
                     prune is running and read the claim record again. Recorded paths: {locations}"
                ),
            }
        } else if let Pending::Sweeping {
            held: Some(why), ..
        } = &pending
            && !reach
        {
            // A held record: recovery never removes it, in any mode. The
            // target is skipped, and the outcome says why it is held and how
            // a person clears it.
            Outcome::Skipped {
                reason: format!(
                    "a held `sweeping` record is left as it is, with all its asides, for a \
                     person: recovery never removes them; held because: {}; to clear it, \
                     check the asides in the record (put back by hand any that you need), then \
                     {}",
                    bounded(why, 600),
                    clear_hint(&entry.target)
                ),
            }
        } else if paced && pacer.limited() && !cfg.prune.incremental_delete {
            Outcome::DeleteOff
        } else if paced && !pacer.limited() {
            // An unlimited pass leaves the incremental sweep's records alone.
            Outcome::Skipped {
                reason: "a `sweeping` record: an unlimited pass leaves it as it is, with all \
                         its asides, for a person; recovery never removes them"
                    .to_owned(),
            }
        } else if paced && !reach {
            // Recovery never removes a `sweeping` record's asides:
            // every one stays where it is, with its record, for a person. A
            // proven removal belongs to the sweep's own delete.
            Outcome::Skipped {
                reason: "a `sweeping` record is left as it is, with all its asides, for a \
                         person: recovery never removes them"
                    .to_owned(),
            }
        } else if pacer.limited() && !reach {
            // A paced pass finishes no ordinary prune's record (a whole
            // target, an aged entry, a dSYM copy).
            Outcome::Skipped {
                reason: "an ordinary prune's leftover: only `ferric prune --apply` finishes it"
                    .to_owned(),
            }
        } else if pacer.exhausted() {
            Outcome::Skipped {
                reason: pacer.stop_reason(),
            }
        } else {
            finish_one(home, cfg, &entry, &pending, in_use, pacer)
        };
        // A `sweeping` record that a paced pass leaves is reported (the
        // detached worker's output goes nowhere): the record's dirs and
        // asides inside the target, so a person can find the data. A path
        // that is not canonical inside the target (a `..`, a link out, a
        // parent that is gone) is never written to the log, only counted.
        if pacer.limited() && cfg.prune.incremental_delete && paced {
            let (dirs, asides) = (leftover_originals(&pending), leftover_paths(&pending));
            let all = dirs.len() + asides.len();
            let dirs: Vec<String> = dirs
                .iter()
                .filter_map(|p| inside_target(&entry.target, p))
                .collect();
            let asides: Vec<String> = asides
                .iter()
                .filter_map(|p| inside_target(&entry.target, p))
                .collect();
            let outside = all - dirs.len() - asides.len();
            // A held record's reason is free text (paths, system errors): the
            // event keeps only the fixed causes and their counts, from the
            // structured causes in the record (an older record has none: no
            // counts). The full reason stays in the outcome that the caller
            // reports.
            let (event_outcome, causes) = match &pending {
                Pending::Sweeping {
                    held: Some(_),
                    causes: codes,
                    ..
                } => (
                    Outcome::Skipped {
                        reason: "a held `sweeping` record is left as it is, with all its asides, \
                                 for a person: recovery never removes them"
                            .to_owned(),
                    },
                    (!codes.is_empty())
                        .then(|| cause_counts(codes.iter().filter_map(|c| Cause::from_code(c)))),
                ),
                _ => (outcome.clone(), None),
            };
            crate::events::emit(
                home,
                "prune.incremental_leftover_skipped",
                serde_json::json!({
                    "target": entry.target.to_string_lossy(),
                    "planned_dirs": dirs,
                    "asides": asides,
                    "paths_outside_the_target": outside,
                    "outcome": event_outcome,
                    "held_causes": causes,
                }),
            );
        }
        done.push((entry.target.clone(), outcome));
    }
    done
}

/// `path` as text when it is canonical inside the target `t`: spelled as `t`
/// and plain names (no `.`, no `..`, no doubled or trailing slash), its parent
/// a real directory that is its own canonical path (no link on the way), and
/// the leaf, when it exists, not a link. A leaf that is missing under such a
/// parent is accepted (an aside that is gone). `None` otherwise: such a path
/// is never written to the log.
fn inside_target(t: &Path, path: &Path) -> Option<String> {
    let rest = path.strip_prefix(t).ok()?;
    let mut rebuilt = t.to_path_buf();
    for part in rest.components() {
        match part {
            std::path::Component::Normal(name) => rebuilt.push(name),
            _ => return None,
        }
    }
    // `Path` skips a `.` and a doubled or trailing slash when it splits a
    // path: the path must be spelled exactly as it was rebuilt.
    if rest.as_os_str().is_empty() || rebuilt.as_os_str() != path.as_os_str() {
        return None;
    }
    let parent = path.parent()?;
    if !fs::symlink_metadata(parent).ok()?.is_dir()
        || fs::canonicalize(parent).ok()?.as_path() != parent
    {
        return None;
    }
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => None,
        Ok(_) => Some(path.to_string_lossy().into_owned()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            Some(path.to_string_lossy().into_owned())
        }
        Err(_) => None,
    }
}

/// The original paths of a trim leftover's items (the dirs it deletes).
fn leftover_originals(pending: &Pending) -> Vec<PathBuf> {
    match pending {
        Pending::Trimming { items, .. } | Pending::Sweeping { items, .. } => {
            items.iter().map(|(original, _)| original.clone()).collect()
        }
        _ => leftover_paths(pending),
    }
}

/// The paths a leftover would delete.
fn leftover_paths(pending: &Pending) -> Vec<PathBuf> {
    match pending {
        Pending::Deleting { aside, .. } | Pending::Conflict { aside } => vec![aside.clone()],
        Pending::Trimming { items, .. } | Pending::Sweeping { items, .. } => {
            items.iter().map(|(_, aside)| aside.clone()).collect()
        }
        Pending::Claiming { claims, .. } => claims
            .iter()
            .flat_map(|claim| [claim.aside.clone(), claim.claimed.clone()])
            .collect(),
    }
}

fn finish_one(
    home: &Home,
    cfg: &Config,
    entry: &Entry,
    pending: &Pending,
    in_use: InUse<'_>,
    pacer: &mut Pacer<'_>,
) -> Outcome {
    // The current protection rules win over an old record: never delete a
    // copy in, or holding, a protected root.
    let paths = leftover_paths(pending);
    for root in &cfg.protected_roots {
        let root = root.canonicalize().unwrap_or_else(|_| root.clone());
        let hit = |p: &Path| p.starts_with(&root) || root.starts_with(p);
        if hit(&entry.worktree) || hit(&entry.target) || paths.iter().any(|p| hit(p)) {
            return Outcome::Skipped {
                reason: "protected".to_owned(),
            };
        }
    }
    // Measured before the locks: a deep walk never runs while builds wait.
    let requires_complete_measurement = matches!(pending, Pending::Trimming { .. });
    let sizes: Vec<MeasuredPath> = paths
        .iter()
        .filter(|_| !matches!(pending, Pending::Claiming { .. }))
        .filter(|p| exists_no_follow(p))
        .map(|p| {
            // (Debug builds, the contract tests: no copy can be measured.)
            let measured = if crate::fault::active("recovery-measure-error") {
                None
            } else {
                measure_any(p, TREE_ESTIMATE, &mut |_| {})
                    .ok()
                    .filter(|m| !requires_complete_measurement || !m.skipped)
                    .map(|m| (m.ids, m.bytes))
            };
            (p.clone(), measured)
        })
        .collect();
    let bytes: u64 = sizes.iter().filter_map(|(_, m)| m.map(|(_, n)| n)).sum();
    // The bytes of the entry that was measured: `None` when the path was not
    // measured, or is another entry now (unknown, not zero).
    let size_of = |p: &Path, now: (u64, u64)| -> Option<u64> {
        sizes
            .iter()
            .find(|(q, _)| q == p)
            .and_then(|(_, m)| m.filter(|(ids, _)| *ids == now))
            .map(|(_, n)| n)
    };
    let needs_trim_removal = match pending {
        Pending::Trimming { .. } => true,
        Pending::Claiming { previous, .. } => {
            matches!(previous.as_ref(), Pending::Trimming { .. })
        }
        _ => false,
    };
    let trim_removal = if needs_trim_removal {
        match trim_removal_lock(home, &entry.id) {
            Ok(lock) => Some(lock),
            Err(outcome) => return outcome,
        }
    } else {
        None
    };
    // The removal lock stays held during the bounded target lease and
    // Kache lock waits below (about 360 ms at most). Nothing waits for
    // the removal lock: it is only tried, so no lock cycle exists. A
    // pruner that starts in that window skips the target.
    let lease = match crate::lease::try_exclusive_briefly(home, &entry.id) {
        Ok(Some(lease)) => lease,
        Ok(None) => {
            return Outcome::Skipped {
                reason: "a build holds the target's lease".to_owned(),
            };
        }
        Err(error) => {
            return Outcome::Failed {
                error: format!("lease: {error}"),
            };
        }
    };
    let _output_claim = match crate::lease::claim_outputs(home, &entry.id, &entry.target, None) {
        Ok(claim) => claim,
        Err(error) => {
            return Outcome::Skipped {
                reason: format!("output claims: {error}"),
            };
        }
    };
    let kache = match kache_lock(home) {
        Ok(Some(kache)) => kache,
        Ok(None) => {
            return Outcome::Skipped {
                reason: "a Kache build holds target-use.lock".to_owned(),
            };
        }
        Err(error) => {
            return Outcome::Failed {
                error: format!("Kache's target-use.lock: {error}"),
            };
        }
    };
    // Re-read under the lease: the record must still be this one.
    let Some(fresh) = target::entry(home, &entry.id) else {
        return Outcome::Skipped {
            reason: "its registration is gone".to_owned(),
        };
    };
    if fresh.pending.as_ref() != Some(pending) {
        return Outcome::Skipped {
            reason: "its record changed".to_owned(),
        };
    }
    match pending {
        Pending::Deleting {
            aside,
            dev,
            ino,
            generation,
            parent_ids,
        } => {
            let absent = provably_absent(aside);
            // The copy must sit directly in its worktree, and be the
            // recorded directory there (by the worktree's descriptor).
            let (Some(name), true) = (
                aside.file_name(),
                aside.parent() == Some(entry.worktree.as_path()),
            ) else {
                return Outcome::Skipped {
                    reason: format!("{} isn't in its worktree: unmanaged", aside.display()),
                };
            };
            let w = match crate::fsat::Dir::open(&entry.worktree) {
                Ok(w) => w,
                Err(error) => {
                    return Outcome::Skipped {
                        reason: format!("its worktree can't be opened: {error}"),
                    };
                }
            };
            let recorded = (*dev, *ino);
            let seen = w.ids(name);
            let sync_worktree = || {
                if crate::fault::active("recovery-worktree-sync-error") {
                    Err(io::Error::other("injected sync error"))
                } else {
                    w.sync()
                }
            };
            if fresh.generation != *generation {
                return Outcome::Skipped {
                    reason: format!("{} doesn't match its record: unmanaged", aside.display()),
                };
            }
            let Some(expected_parent) = *parent_ids else {
                return Outcome::Skipped {
                    reason: "the delete record has no worktree identity".to_owned(),
                };
            };
            if !w.self_stat().is_ok_and(|st| st.ids == expected_parent)
                || !parent_still(&entry.worktree, &w)
            {
                return Outcome::Skipped {
                    reason: "the worktree directory changed".to_owned(),
                };
            }
            if absent {
                if !matches!(seen, Ok(None)) {
                    return Outcome::Skipped {
                        reason: "the aside's absence could not be confirmed".to_owned(),
                    };
                }
                if let Err(error) = sync_worktree() {
                    return Outcome::Skipped {
                        reason: format!("the worktree directory can't be synced: {error}"),
                    };
                }
                drop((kache, lease));
                crate::fault::pause("prune.whole-recovery-before-clear");
                let refused = std::cell::Cell::new(None);
                let result = clear_record(home, &entry.id, |p| {
                    if p != pending {
                        refused.set(Some("its record changed"));
                    } else if !provably_absent(aside)
                        || !open_verified_parent(&entry.worktree, expected_parent)
                            .is_ok_and(|w_now| matches!(w_now.ids(name), Ok(None)))
                    {
                        refused.set(Some("the aside's absence could not be confirmed"));
                    }
                    refused.get().is_none()
                });
                return match result {
                    Err(ClearFailure::Unconfirmed) => Outcome::Skipped {
                        reason: refused
                            .get()
                            .map_or_else(|| ClearFailure::Unconfirmed.note(pending), str::to_owned),
                    },
                    Ok(None) => Outcome::Done { bytes: 0 },
                    Ok(Some(error)) => Outcome::Failed { error },
                    Err(failure) => Outcome::Failed {
                        error: failure.note(pending),
                    },
                };
            }
            if !matches!(seen, Ok(Some((now, true))) if now == recorded) {
                return Outcome::Skipped {
                    reason: format!("{} doesn't match its record: unmanaged", aside.display()),
                };
            }
            let copy = match w.child(name) {
                Ok(copy) if copy.self_stat().is_ok_and(|st| st.ids == recorded) => copy,
                _ => {
                    return Outcome::Skipped {
                        reason: "the aside copy changed".to_owned(),
                    };
                }
            };
            let bound = || {
                matches!(w.ids(name), Ok(Some((now, true))) if now == recorded)
                    && parent_still(&entry.worktree, &w)
            };
            let changed = || Outcome::Skipped {
                reason: "the aside copy changed".to_owned(),
            };
            if !bound() {
                return changed();
            }
            let mut work = Work::new(locked_work_limit());
            work.whole_target = true;
            let cargo_locks = match cargo_lock_held_charged(&copy, &mut work) {
                Ok(Some(locks)) => locks,
                Ok(None) => {
                    return Outcome::Skipped {
                        reason: "Cargo holds a lock".to_owned(),
                    };
                }
                Err(error) => {
                    return Outcome::Skipped {
                        reason: format!("its .cargo-lock can't be checked: {error}"),
                    };
                }
            };
            let required = 2 * cargo_locks.looks(work.used);
            if !work.room_for(required) {
                return Outcome::Skipped {
                    reason: format!(
                        "Cargo lock checks need {} entries (limit {})",
                        work.used.saturating_add(required),
                        work.max
                    ),
                };
            }
            if let Some(veto) = check_aside_use(&copy, aside, in_use, &mut work, &cargo_locks.locks)
            {
                return Outcome::Skipped {
                    reason: veto.reason().to_owned(),
                };
            }
            if !bound() {
                return changed();
            }
            let mounted = mount_reason(aside);
            if !bound() {
                return changed();
            }
            if let Some(why) = mounted {
                return Outcome::Skipped { reason: why };
            }
            // The rename of the copy is on disk before anything of it is
            // removed; if that can't be made sure, the copy and the record
            // stay for a later pass.
            if let Err(error) = sync_worktree() {
                return Outcome::Skipped {
                    reason: format!("the worktree directory can't be synced: {error}"),
                };
            }
            let spec = [ClaimSpec(&w, aside, recorded, true)];
            let (claiming, copies) = match claim_copies(home, &fresh, None, pending, &spec, |_| {})
            {
                Ok(claimed) => claimed,
                Err(error) => return Outcome::Failed { error },
            };
            let claim_copy = &copies[0];
            let copy = claim_copy.dir_copy.as_ref().expect("dir copy");
            let ent = OsStr::new(CLAIM_ENTRY);
            let bound = || {
                open_verified_claim_dir(&entry.worktree, claim_copy).is_ok_and(
                    |(_, dir)| matches!(dir.ids(ent), Ok(Some((now, true))) if now == recorded),
                )
            };
            drop((kache, lease));
            crate::fault::pause("prune.whole-recovery-before-git");
            if !bound() {
                return changed();
            }
            // As in a delete: a checkout in the copy keeps it for a person.
            let git = walk_dir_for_git(copy, &claim_copy.path);
            if !bound() {
                return changed();
            }
            if let Err(why) = git {
                let recorded = record_conflict(home, &entry.id, &claim_copy.path);
                crate::events::emit(
                    home,
                    "prune.conflict",
                    serde_json::json!({ "target": entry.target.display().to_string(), "reason": why, "recorded": recorded }),
                );
                return Outcome::Conflict {
                    aside: claim_copy.path.clone(),
                };
            }
            let Ok((_, claim_dir)) = open_verified_claim_dir(&entry.worktree, claim_copy) else {
                return changed();
            };
            let mut freed = 0u64;
            let removed = match claim_dir.ids(ent) {
                Ok(Some((now, true))) if now == recorded => claim_dir
                    .remove_expected_outcome_guarded(
                        ent,
                        recorded,
                        Some(&mut |b: u64| {
                            if pacer.limited() {
                                pacer.step(b)?;
                            }
                            Ok(())
                        }),
                        Some(&mut || {
                            open_verified_parent(&entry.worktree, claim_copy.parent_ids).map(|_| ())
                        }),
                        (
                            Some(&claim_copy.copy_rm),
                            &mut cargo_locks.before_delete(
                                &claim_copy.path,
                                Some(recorded),
                                &mut work,
                            ),
                        ),
                        Some(&mut |b: u64| freed += b),
                    ),
                Ok(_) => return changed(),
                Err(error) => {
                    return Outcome::Skipped {
                        reason: format!("the aside copy can't be checked: {error}"),
                    };
                }
            };
            drop(claim_dir);
            match removed {
                Ok(crate::fsat::Removal::AlreadyAbsent) => changed(),
                Ok(crate::fsat::Removal::Removed) => {
                    match remove_claim_dir(&entry.worktree, claim_copy) {
                        Ok(()) => clear_pending(
                            home,
                            &entry.id,
                            &entry.worktree,
                            claim_copy,
                            name,
                            &claiming,
                            freed,
                        ),
                        Err(error) => {
                            whole_cleanup_failure(&entry.worktree, claim_copy, freed, error)
                        }
                    }
                }
                Err(error) if crate::fsat::is_refusal(&error) => Outcome::Skipped {
                    reason: error.to_string(),
                },
                Err(error) if crate::pace::is_stop(&error) => Outcome::Deferred {
                    bytes: freed,
                    reason: error.to_string(),
                },
                Err(error) => Outcome::Partial {
                    bytes: freed,
                    error: format!("delete {}: {error}", claim_copy.path.display()),
                },
            }
        }
        Pending::Trimming { items, ids } | Pending::Sweeping { items, ids, .. } => {
            // A `sweeping` record is never removed by recovery:
            // the callers leave it, and so does this, whatever reaches it.
            if matches!(pending, Pending::Sweeping { .. }) {
                return Outcome::Skipped {
                    reason: "a `sweeping` record reached the removal step: it is left as it is, \
                             with all its asides, for a person; recovery never removes them"
                        .to_owned(),
                };
            }
            // Each aside: inside the target through real directories only,
            // and still the recorded entry. One that is gone needs nothing.
            // One that is there but doesn't match (or can't be reached) is
            // left alone, and so is the record, for a later pass.
            const ASIDE_CHANGED: &str = "the trim aside does not match its record";
            const CANT_CHECK: &str = "the trim aside can't be checked";
            const FAILED: &str = "the trim aside failed verification and was not deleted";
            const PARENT_CHANGED: &str = "the trim aside parent changed";
            // The lock checks use the target root that was opened first.
            let lock_root = crate::fsat::Dir::open(&entry.target);
            let root_ids = lock_root
                .as_ref()
                .ok()
                .and_then(|root| root.self_stat().ok())
                .map(|stat| stat.ids);
            // A test pause point.
            crate::fault::pause("prune.recovery-root-opened");
            let mut found = Vec::new();
            // The open parent of every copy is part of the final check.
            let mut rejected = Vec::new();
            let mut unmatched = 0usize;
            // An open or a lookup that failed for another reason than a copy that
            // is not there: it leaves every copy and the record.
            let mut open_failed = false;
            let mut errors = Vec::new();
            // The asides that stay aside with their record (not deleted): how
            // many, and their bytes.
            let mut kept = KeptAsides::default();
            // Directories of asides already gone: synced before the record
            // goes, so a power loss can't bring one back without a record.
            // A directory that was reached through the target root keeps its path.
            let mut gone_in = Vec::new();
            let mut absent_asides: std::collections::HashSet<&Path> =
                std::collections::HashSet::new();
            let cap = parent_cap();
            let mut parents = std::collections::HashMap::new();
            let mut share_parent = |dir: crate::fsat::Dir| {
                let ids = dir.self_stat().ok()?.ids;
                if parents.len() >= cap && !parents.contains_key(&ids) {
                    return None;
                }
                let held = parents.entry(ids).or_insert_with(|| std::rc::Rc::new(dir));
                Some(std::rc::Rc::clone(held))
            };
            for (index, (_, aside)) in items.iter().enumerate() {
                let recorded = ids.get(index).copied().flatten();
                let reached = aside
                    .parent()
                    .zip(aside.file_name())
                    .ok_or_else(|| io::Error::other("no parent"))
                    .and_then(|(parent, name)| {
                        let rel = parent
                            .strip_prefix(&entry.target)
                            .map_err(|_| io::Error::other("outside the target"))?;
                        // (Debug builds, the contract tests: the open of the last
                        // parent fails.)
                        #[cfg(debug_assertions)]
                        if crate::fault::active("recovery-parent-open-error")
                            && index + 1 == items.len()
                        {
                            return Err(io::Error::other("injected open error"));
                        }
                        Ok((crate::fsat::Dir::open_under(&entry.target, rel)?, name))
                    });
                match reached.map(|(dir, name)| (share_parent(dir), name)) {
                    Ok((Some(dir), name)) => match (dir.ids(name), recorded) {
                        (Ok(None), _) => {
                            absent_asides.insert(aside.as_path());
                            gone_in.push((
                                dir,
                                aside.parent().map(Path::to_path_buf).unwrap_or_default(),
                                name.to_owned(),
                            ));
                        }
                        (Ok(Some((now, _))), Some(recorded)) if now == recorded => {
                            found.push((dir, name, recorded, aside.as_path()));
                        }
                        (Ok(Some((now, _))), Some(_)) => {
                            errors.push(ASIDE_CHANGED.to_owned());
                            kept.add(aside, size_of(aside, now), ASIDE_CHANGED);
                            rejected.push((dir, name, now, aside.as_path()));
                        }
                        // No recorded identity: the entry that was just read.
                        (Ok(Some((now, _))), None) => {
                            unmatched += 1;
                            kept.add(aside, size_of(aside, now), CANT_CHECK);
                            rejected.push((dir, name, now, aside.as_path()));
                        }
                        // A lookup that failed: not a mismatch of the record.
                        (Err(_), _) => {
                            open_failed = true;
                            errors.push(FAILED.to_owned());
                            kept.add(aside, None, FAILED);
                        }
                    },
                    Ok((None, _)) => {
                        open_failed = true;
                        unmatched += 1;
                        kept.add(aside, None, CANT_CHECK);
                    }
                    // Its directory is gone (or a symlink): if nothing is at the
                    // path, and the directories show it too, there is nothing
                    // left of it. A lookup that fails for another reason keeps
                    // every copy and the record.
                    // The directory that showed it recorded that removal: it
                    // is synced too, before the record goes.
                    Err(_) => match provably_absent(aside)
                        .then(|| absent_under(&entry.target, aside))
                        .flatten()
                        .and_then(|(dir, at, name)| Some((share_parent(dir)?, at, name)))
                    {
                        Some(proof) => {
                            absent_asides.insert(aside.as_path());
                            gone_in.push(proof);
                        }
                        None => {
                            open_failed = true;
                            unmatched += 1;
                            kept.add(aside, None, CANT_CHECK);
                        }
                    },
                }
            }
            // A test pause point.
            crate::fault::pause("prune.recovery-parents-opened");
            // A copy that can't be opened leaves every copy and the record.
            if open_failed {
                let why = "a trim aside can't be opened".to_owned();
                for (_, _, recorded, path) in &found {
                    kept.add(path, size_of(path, *recorded), &why);
                }
                drop((trim_removal, kache, lease));
                kept.emit(home, &entry.target, "finish");
                return Outcome::Skipped {
                    reason: [vec![why], recovery_notes(&errors, unmatched, &kept)]
                        .concat()
                        .join("; "),
                };
            }
            // The parent of each copy is checked at the end.
            for item in std::mem::take(&mut found) {
                if mount_reason(item.3).is_none() {
                    found.push(item);
                    continue;
                }
                unmatched += 1;
                kept.add(item.3, size_of(item.3, item.2), CANT_CHECK);
                rejected.push(item);
            }
            let paths = scan_roots(found.iter().map(|(_, _, _, p)| *p));
            match in_use(&paths, false) {
                Ok(None) => {}
                // A process veto keeps what was kept so far in the outcome.
                Ok(Some(why)) => {
                    // Every copy that was found stays, as well.
                    for (_, _, recorded, path) in &found {
                        kept.add(path, size_of(path, *recorded), &why);
                    }
                    drop((trim_removal, kache, lease));
                    kept.emit(home, &entry.target, "finish");
                    return Outcome::Skipped {
                        reason: [vec![why], recovery_notes(&errors, unmatched, &kept)]
                            .concat()
                            .join("; "),
                    };
                }
                Err(error) => {
                    for (_, _, recorded, path) in &found {
                        kept.add(
                            path,
                            size_of(path, *recorded),
                            "the processes can't be scanned",
                        );
                    }
                    drop((trim_removal, kache, lease));
                    kept.emit(home, &entry.target, "finish");
                    return Outcome::Skipped {
                        reason: [
                            vec![format!("processes can't be scanned: {error}")],
                            recovery_notes(&errors, unmatched, &kept),
                        ]
                        .concat()
                        .join("; "),
                    };
                }
            }
            let mut work = Work::new(locked_work_limit());
            let mut verified = Vec::new();
            // A copy that fails its check stays aside with its record. It is
            // never deleted, and it is never put back.
            for item in std::mem::take(&mut found) {
                let (dir, name, recorded, path) = &item;
                let before = work.used;
                work.marker_depth = 0;
                let Err(error) = verify_trim_aside(dir, name, *recorded, &mut work, true) else {
                    verified.push((item, (work.used - before, work.marker_depth)));
                    continue;
                };
                if work.nested_lock {
                    return Outcome::Skipped {
                        reason: "a trim copy contains a Cargo lock name".to_owned(),
                    };
                }
                let reason = match error {
                    TrimAsideError::Changed => ASIDE_CHANGED,
                    TrimAsideError::MarkerCheck | TrimAsideError::Read(_) => FAILED,
                };
                errors.push(reason.to_owned());
                // The bytes only of a copy that was still the recorded entry
                // when the check read it: a replacement is not measured.
                let bytes = match error {
                    TrimAsideError::MarkerCheck => size_of(path, *recorded),
                    TrimAsideError::Changed | TrimAsideError::Read(_) => None,
                };
                kept.add(path, bytes, reason);
                rejected.push(item);
            }
            // The parent of every copy that was found.
            let mut parent_changed = false;
            for (dir, _, _, aside) in verified.iter().map(|(item, _)| item).chain(&rejected) {
                if !aside
                    .parent()
                    .is_some_and(|parent| parent_still(parent, dir))
                {
                    parent_changed = true;
                    errors.push(PARENT_CHANGED.to_owned());
                }
            }
            // A parent that changed leaves every copy and the record.
            if parent_changed {
                for ((dir, _, recorded, path), _) in &verified {
                    // A parent that is another directory now: not measured.
                    let same = path
                        .parent()
                        .is_some_and(|parent| parent_still(parent, dir));
                    let bytes = if same { size_of(path, *recorded) } else { None };
                    kept.add(path, bytes, PARENT_CHANGED);
                }
                drop((trim_removal, kache, lease));
                kept.emit(home, &entry.target, "finish");
                return Outcome::Skipped {
                    reason: [
                        vec![PARENT_CHANGED.to_owned()],
                        recovery_notes(&errors, unmatched, &kept),
                    ]
                    .concat()
                    .join("; "),
                };
            }
            // A copy whose size is not known is not deleted: it stays with the
            // record, and its open parent stays in the final check.
            let mut walks = Vec::new();
            for (item, walk) in verified {
                if size_of(item.3, item.2).is_some() {
                    walks.push(walk);
                    found.push(item);
                    continue;
                }
                kept.add(item.3, None, "the trim aside can't be measured");
                rejected.push(item);
            }
            // The target root and the directories reached through it are checked
            // before a copy is deleted and before the record is cleared.
            // Every observation is checked together: the open parent of each
            // copy, each directory that showed a name
            // missing (and that name), and the worktree directory. Each
            // directory is the one that its path names and that the target
            // root leads to, by its device and inode; a check that can't be
            // made fails.
            let all_bound = |removed: &[usize]| {
                let bound = |dir: &crate::fsat::Dir, at: &Path, missing: Option<&OsStr>| {
                    let Ok(own) = dir.self_stat() else {
                        return false;
                    };
                    let placed = match at.strip_prefix(&entry.target) {
                        // The path of the parent is read first, then the target
                        // root that was opened.
                        Ok(rel) => lock_root.as_ref().is_ok_and(|root| {
                            root_ids.is_some()
                                && target::ids(&entry.target) == root_ids
                                && parent_still(at, dir)
                                && ids_below(root, rel).is_ok_and(|ids| ids == own.ids)
                        }),
                        // The worktree directory: only when the target root did not
                        // open, or the target root is still the one that was opened.
                        Err(_) => {
                            at == entry.worktree
                                && parent_still(at, dir)
                                && match &lock_root {
                                    Ok(_) => {
                                        root_ids.is_some() && target::ids(&entry.target) == root_ids
                                    }
                                    Err(error) => error.kind() == io::ErrorKind::NotFound,
                                }
                        }
                    };
                    placed && missing.is_none_or(|name| matches!(dir.ids(name), Ok(None)))
                };
                found.iter().chain(&rejected).all(|(dir, _, _, aside)| {
                    aside
                        .parent()
                        .is_some_and(|parent| bound(dir, parent, None))
                }) && gone_in
                    .iter()
                    .all(|(dir, at, name)| bound(dir, at, Some(name)))
                    // A name that this pass removed is still missing.
                    && removed.iter().all(|&index| {
                        let (dir, name, _, aside) = &found[index];
                        aside
                            .parent()
                            .is_some_and(|parent| bound(dir, parent, Some(name)))
                    })
            };
            let use_claims = !pacer.limited();
            let mut claim_indices = Vec::new();
            let mut refused = Vec::new();
            let lock_error = |error: io::Error| format!("a .cargo-lock can't be checked: {error}");
            let mut check_locks = |root: &crate::fsat::Dir| {
                let before = work.used;
                let Some(held) = cargo_lock_held_charged(root, &mut work).map_err(lock_error)?
                else {
                    return Ok(None);
                };
                let scan = work.used - before;
                let mut marker_entries = 0u64;
                let mut deepest = 0;
                if use_claims {
                    for (index, (dir, name, recorded, path)) in found.iter().enumerate() {
                        match dir.ids(name) {
                            Ok(Some((now, _))) if now == *recorded => {
                                claim_indices.push(index);
                                let (entries, depth) = walks[index];
                                marker_entries = marker_entries.saturating_add(entries);
                                deepest = deepest.max(depth);
                            }
                            Err(_) => refused.push((*path, CANT_CHECK)),
                            Ok(_) => refused.push((*path, ASIDE_CHANGED)),
                        }
                    }
                }
                let last_scan = held.looks(scan);
                if !work.room_for((2 * last_scan).saturating_add(marker_entries))
                    || !work.reserve(last_scan)
                {
                    return Err("work limit reached before trim claim verification".to_owned());
                }
                verify_cargo_locks(root, &mut work, &held.locks).map_err(lock_error)?;
                if !claim_indices.is_empty() {
                    if !work.reserve_claims(&held, claim_indices.len(), marker_entries) {
                        return Err("work limit reached before trim claim verification".to_owned());
                    }
                    probe_claim_descriptors(root, deepest)
                        .map_err(|error| format!("trim claim descriptor check failed: {error}"))?;
                }
                Ok(Some(held))
            };
            let locks = if found.is_empty() && gone_in.is_empty() {
                Ok(Some(HeldLocks::default()))
            } else {
                // A test pause point.
                crate::fault::pause("prune.recovery-lock-probe");
                match &lock_root {
                    Ok(root) => check_locks(root),
                    // The target is not there: no lock to take.
                    Err(error) if error.kind() == io::ErrorKind::NotFound && found.is_empty() => {
                        Ok(Some(HeldLocks::default()))
                    }
                    Err(error) => Err(format!("a .cargo-lock can't be checked: {error}")),
                }
                .and_then(|held| {
                    if all_bound(&[]) {
                        Ok(held)
                    } else {
                        Err("a .cargo-lock can't be checked: the target did not pass the last check"
                            .to_owned())
                    }
                })
            };
            let Ok(Some(cargo_locks)) = locks else {
                let why = match locks {
                    Ok(_) => "Cargo holds a lock".to_owned(),
                    Err(error) => error,
                };
                for (_, _, recorded, path) in &found {
                    kept.add(path, size_of(path, *recorded), &why);
                }
                drop((trim_removal, kache, lease));
                kept.emit(home, &entry.target, "finish");
                return Outcome::Skipped {
                    reason: [vec![why], recovery_notes(&errors, unmatched, &kept)]
                        .concat()
                        .join("; "),
                };
            };
            // Measured before the locks were taken (see `size_of`).
            let sizes: Vec<u64> = found
                .iter()
                .map(|(_, _, recorded, p)| size_of(p, *recorded).unwrap_or(0))
                .collect();
            for (path, why) in refused {
                kept.add(path, None, why);
            }
            let mut claimed_copies: Vec<Option<ClaimedCopy>> =
                (0..found.len()).map(|_| None).collect();
            let active_record = if claim_indices.is_empty() {
                pending.clone()
            } else {
                let specs: Vec<_> = claim_indices
                    .iter()
                    .map(|&i| ClaimSpec(&found[i].0, found[i].3, found[i].2, false))
                    .collect();
                let mut moved = Vec::new();
                match claim_copies(home, &fresh, None, pending, &specs, |claim| {
                    moved.push((claim.claimed.clone(), claim.claim_ids));
                }) {
                    Ok((mut rec, copies)) => {
                        let check: Vec<_> = claim_indices
                            .iter()
                            .zip(&copies)
                            .map(|(&i, copy)| (&*found[i].0, copy, found[i].2))
                            .collect();
                        if let Err(err) =
                            finish_trim_claim(home, &fresh, root_ids, &mut rec, &check, &mut work)
                        {
                            let reason = err.reason();
                            for (&index, copy) in claim_indices.iter().zip(&copies) {
                                kept.add(
                                    &copy.path,
                                    size_of(found[index].3, found[index].2),
                                    reason,
                                );
                            }
                            let head = held_claim_message(reason, &copies);
                            drop((cargo_locks, trim_removal, kache, lease));
                            kept.emit(home, &entry.target, "finish");
                            let mut notes = vec![head];
                            notes.extend(recovery_notes(&errors, unmatched, &kept));
                            return err.outcome(notes.join("; "));
                        }
                        for (i, copy) in claim_indices.iter().copied().zip(copies) {
                            claimed_copies[i] = Some(copy);
                        }
                        rec
                    }
                    Err(error) => {
                        kept.claim_failed(&specs, &moved, |position| {
                            let (_, _, recorded, aside) = &found[claim_indices[position]];
                            size_of(aside, *recorded)
                        });
                        drop((cargo_locks, trim_removal, kache, lease));
                        kept.emit(home, &entry.target, "finish");
                        let mut notes = vec![error];
                        notes.extend(recovery_notes(&errors, unmatched, &kept));
                        return Outcome::Failed {
                            error: notes.join("; "),
                        };
                    }
                }
            };
            drop((kache, lease));
            let mut check = cargo_locks.before_delete(&entry.target, root_ids, &mut work);
            let kept_events = std::mem::take(&mut kept.events);
            let mut actions = Vec::new();
            let mut freed = 0u64;
            // Asides the day's cap stopped (or never started): the record
            // stays, for a pass on a later day.
            let mut deferred = 0usize;
            // The asides that this pass removed: their names are checked at
            // the clear too.
            let mut removed_names: Vec<usize> = Vec::new();
            let mut resolution = None;
            let mut partial_removal = false;
            let mut cleanup = ClaimCleanup::default();
            let alternate =
                crate::fault::active("trim-equal-record").then(|| active_record.clone());
            for (index, (((dir, name, recorded, path), claim_copy), size)) in
                found.iter().zip(&claimed_copies).zip(sizes).enumerate()
            {
                if use_claims && claim_copy.is_none() {
                    continue;
                }
                if pacer.exhausted() {
                    deferred += 1;
                    continue;
                }
                let before = pacer.counted();
                // A refusal before the delete starts is not a failed delete: no
                // bytes are freed, and the copy stays aside with its record.
                let mut progress = ClaimProgress::default();
                let (looked_err, removed) = if let Some(claim_copy) = claim_copy {
                    let current = alternate
                        .as_ref()
                        .filter(|_| index > 0)
                        .unwrap_or(&active_record);
                    match remove_claimed_copy(
                        (home, &entry.id, current, &mut cleanup),
                        dir,
                        path.parent().unwrap_or(&entry.target),
                        claim_copy,
                        *recorded,
                        (&mut progress, &mut check),
                        |state| resolution = Some(state),
                    ) {
                        Ok(res) => (false, Some(res)),
                        Err((is_err, _)) => (is_err, None),
                    }
                } else {
                    match dir.ids(name) {
                        Ok(Some((now, _))) if now == *recorded => {
                            let result = paced_remove(
                                dir,
                                name,
                                *recorded,
                                pacer,
                                &mut progress,
                                &mut check,
                            );
                            (false, Some(result))
                        }
                        Ok(_) => (false, None),
                        Err(_) => (true, None),
                    }
                };
                let result = match removed {
                    None => {
                        // The entry at the name is not the one that was measured:
                        // its size is not known.
                        let why = if looked_err {
                            CANT_CHECK
                        } else {
                            ASIDE_CHANGED
                        };
                        kept.add(path, None, why);
                        Outcome::Skipped {
                            reason: why.to_owned(),
                        }
                    }
                    Some(Err(error)) if progress.removed => {
                        freed += progress.bytes;
                        let error =
                            format!("copy removed; claim directory cleanup failed: {error}");
                        errors.push(format!("{}: {error}", path.display()));
                        Outcome::Partial {
                            bytes: progress.bytes,
                            error,
                        }
                    }
                    Some(Err(error)) if crate::fsat::is_refusal(&error) => {
                        kept.add(path, None, CANT_CHECK);
                        Outcome::Skipped {
                            reason: error.to_string(),
                        }
                    }
                    Some(Ok(crate::fsat::Removal::Removed)) => {
                        freed += size;
                        removed_names.push(index);
                        Outcome::Done { bytes: size }
                    }
                    Some(Ok(crate::fsat::Removal::AlreadyAbsent)) => {
                        let why = "the aside is already absent";
                        kept.add(path, None, why);
                        Outcome::Skipped {
                            reason: why.to_owned(),
                        }
                    }
                    Some(Err(error)) if crate::pace::is_stop(&error) => {
                        let part = pacer.counted() - before;
                        freed += part;
                        deferred += 1;
                        Outcome::Deferred {
                            bytes: part,
                            reason: error.to_string(),
                        }
                    }
                    Some(Err(error)) => {
                        let bytes = progress.bytes;
                        freed += bytes;
                        let shown = claim_copy.as_ref().map_or(*path, |c| c.path.as_path());
                        errors.push(format!("delete {}: {error}", shown.display()));
                        Outcome::Partial {
                            bytes,
                            error: error.to_string(),
                        }
                    }
                };
                partial_removal |= matches!(result, Outcome::Partial { .. });
                actions.push((*path, result));
            }
            drop(check);
            let held = std::cell::Cell::new(None);
            let last_check = || {
                held.take()
                    .unwrap_or_else(|| "the target did not pass the last check".to_owned())
            };
            let claims_gone = || {
                removed_names.iter().all(|&index| {
                    let Some(copy) = &claimed_copies[index] else {
                        return false;
                    };
                    let parent = found[index].3.parent().unwrap_or(&entry.target);
                    parent_without_claim(parent, copy)
                        .map_err(|note| held.set(Some(note)))
                        .is_ok()
                })
            };
            // The same check runs again right before the record is cleared.
            let final_ok = all_bound(&removed_names) && (resolution.is_some() || claims_gone());
            if !final_ok {
                errors.push(last_check());
            }
            // No failure of its own: only copies that stay aside.
            let only_kept = errors.is_empty() && unmatched == 0;
            let removed_any = partial_removal || freed > 0 || !removed_names.is_empty();
            let mut errors = recovery_notes(&errors, unmatched, &kept);
            let sync_parents = || {
                found
                    .iter()
                    .map(|(dir, _, _, _)| dir)
                    .chain(gone_in.iter().map(|(dir, _, _)| dir))
                    .find_map(|dir| dir.sync().err())
            };
            let sync_failure = (errors.is_empty() && deferred == 0)
                .then(sync_parents)
                .flatten();
            match resolution {
                Some(ClaimResolution::Replaced) => errors.push(REPLACED_RECORD.to_owned()),
                Some(ClaimResolution::Cleared) => {
                    errors.push(ClearFailure::Unconfirmed.note(&active_record));
                }
                None => {}
            }
            let outcome = if errors.is_empty() && deferred > 0 {
                Outcome::Deferred {
                    bytes: freed,
                    reason: format!(
                        "{deferred} of {} asides wait: {}",
                        found.len(),
                        pacer.stop_reason()
                    ),
                }
            } else if let Some(failed) = sync_failure {
                errors.push(format!("a directory could not be synced: {failed}"));
                let note = errors.join("; ");
                if removed_any {
                    Outcome::Partial {
                        bytes: freed,
                        error: note,
                    }
                } else {
                    Outcome::Failed { error: note }
                }
            } else if errors.is_empty() {
                // A test pause point.
                crate::fault::pause("prune.recovery-record-clear");
                // The clear runs the same check inside its own lease.
                let refused = std::cell::Cell::new(false);
                let changed = std::cell::Cell::new(false);
                let cleared = clear_record(home, &entry.id, |p| {
                    if *p != active_record {
                        changed.set(true);
                        return false;
                    }
                    let passed = all_bound(&removed_names) && claims_gone();
                    refused.set(!passed);
                    passed
                });
                let _ = bytes;
                // What stopped the clear is the outcome; a clear that did not
                // happen is never `Done`.
                let unconfirmed = matches!(cleared, Err(ClearFailure::Unconfirmed));
                let stopped = if refused.get() {
                    Some(last_check())
                } else if changed.get() {
                    Some("its record changed".to_owned())
                } else {
                    match cleared {
                        Ok(None) => None,
                        Ok(Some(note)) => Some(note),
                        Err(failure) => Some(failure.note(&active_record)),
                    }
                };
                match stopped {
                    None => Outcome::Done { bytes: freed },
                    Some(note) if removed_any => Outcome::Partial {
                        bytes: freed,
                        error: note,
                    },
                    Some(note) if unconfirmed || refused.get() || changed.get() => {
                        Outcome::Skipped { reason: note }
                    }
                    Some(note) => Outcome::Failed { error: note },
                }
            } else {
                if final_ok
                    && resolution.is_none()
                    && deferred == 0
                    && !claim_indices.is_empty()
                    && removed_names.len() == claim_indices.len()
                {
                    let skip_asides: std::collections::HashSet<&Path> = claim_indices
                        .iter()
                        .map(|&i| found[i].3)
                        .chain(absent_asides.iter().copied())
                        .collect();
                    if let Some(retained) = retained_trimming(items, ids, &skip_asides) {
                        let sync_error = if crate::fault::active("retained-parent-sync-error") {
                            Some(io::Error::other("injected parent sync error"))
                        } else {
                            sync_parents()
                        };
                        let note = if let Some(failed) = sync_error {
                            Some(format!("a directory could not be synced: {failed}"))
                        } else {
                            crate::fault::pause("prune.before-retained-update");
                            let (refused, changed) =
                                (std::cell::Cell::new(false), std::cell::Cell::new(false));
                            let res = update_record(
                                home,
                                &entry.id,
                                |p| {
                                    if *p != active_record {
                                        changed.set(true);
                                        return false;
                                    }
                                    let ok = all_bound(&removed_names) && claims_gone();
                                    refused.set(!ok);
                                    ok
                                },
                                Some(retained),
                            );
                            if refused.get() {
                                Some(last_check())
                            } else if changed.get() {
                                Some("its record changed".to_owned())
                            } else {
                                res.unwrap_or_else(|f| Some(f.note(&active_record)))
                            }
                        };
                        if let Some(note) = note {
                            errors.push(note);
                        }
                    }
                }
                if removed_any {
                    Outcome::Partial {
                        bytes: freed,
                        error: errors.join("; "),
                    }
                } else if only_kept {
                    Outcome::Skipped {
                        reason: errors.join("; "),
                    }
                } else {
                    Outcome::Failed {
                        error: errors.join("; "),
                    }
                }
            };
            drop(trim_removal);
            for (path, bytes, reason) in kept_events {
                report_kept_aside(home, &entry.target, "finish", &path, bytes, &reason);
            }
            for (path, result) in actions {
                crate::events::emit(
                    home,
                    "prune.action",
                    serde_json::json!({
                        "target": entry.target.display().to_string(),
                        "action": "finish",
                        "path": path.display().to_string(),
                        "bytes": result.freed(),
                        "result": result,
                    }),
                );
            }
            outcome
        }
        Pending::Conflict { .. } => Outcome::Skipped {
            reason: "a conflict is left for a person".to_owned(),
        },
        Pending::Claiming {
            previous, claims, ..
        } => {
            let Pending::Trimming {
                items: prev_items,
                ids: prev_ids,
            } = previous.as_ref()
            else {
                return Outcome::Skipped {
                    reason: CLAIM_HOLD_NOTE.to_owned(),
                };
            };
            let mut work = Work::new(locked_work_limit());
            let mut check = |current: &Entry, record: &Pending| {
                if current.id != entry.id
                    || current.target != entry.target
                    || (current.dev, current.ino) != (entry.dev, entry.ino)
                    || current.reg_id != entry.reg_id
                    || record != pending
                {
                    return Some("The trim claim changed.".to_owned());
                }
                trim_claim::recovery_hold(current, record, &mut work)
            };
            if let Some(reason) = check(&fresh, pending) {
                return Outcome::Skipped { reason };
            }
            let claimed = claims.iter().map(|claim| claim.aside.as_path()).collect();
            let next = retained_trimming(prev_items, prev_ids, &claimed);
            let message = if next.is_some() {
                "Unclaimed asides remain for a later trim. No data deleted."
            } else {
                "Trim claim cleared. No data deleted."
            };
            drop((kache, lease));
            crate::fault::pause("prune.recovery-record-clear");
            let mut refused = Some("The trim claim changed.".to_owned());
            let matches = |current: &Entry, record: &Pending| {
                refused = check(current, record);
                refused.is_none()
            };
            match update_bound_record(home, &entry.id, matches, next) {
                Ok(None) => Outcome::Skipped {
                    reason: message.to_owned(),
                },
                Err(ClearFailure::Unconfirmed) => Outcome::Skipped {
                    reason: refused.unwrap_or_else(|| ClearFailure::Unconfirmed.note(pending)),
                },
                Ok(Some(error)) => Outcome::Failed { error },
                Err(failure) => Outcome::Failed {
                    error: failure.note(pending),
                },
            }
        }
    }
}

fn retained_trimming(
    items: &[(PathBuf, PathBuf)],
    ids: &[Option<(u64, u64)>],
    exclude: &std::collections::HashSet<&Path>,
) -> Option<Pending> {
    let (items, ids): (Vec<_>, Vec<_>) = items
        .iter()
        .enumerate()
        .filter(|(_, item)| !exclude.contains(item.1.as_path()))
        .map(|(i, p)| (p.clone(), ids.get(i).copied().flatten()))
        .unzip();
    (!items.is_empty()).then_some(Pending::Trimming { items, ids })
}

/// Whether this OS may delete: macOS only, for now. Linux hides the paths
/// of non-dumpable processes, so its process scan fails closed on most
/// hosts, and its group listing isn't one kernel call (see
/// `procinfo::group_members`). A hard gate, not only that scan: a release
/// build on any other OS never deletes and never finishes a leftover.
/// Whether the incremental sweep may run here: where `--apply` may.
#[must_use]
pub fn sweep_supported() -> bool {
    apply_supported()
}

fn apply_supported() -> bool {
    // Debug builds only: act as another OS (the gate's own test).
    if crate::fault::active("prune-os-unsupported") {
        return false;
    }
    // Debug builds only: the contract tests of the prune steps run on
    // Linux CI too. Release builds never read the fault.
    cfg!(target_os = "macos") || crate::fault::active("prune-any-os")
}

/// `ferric prune [--json] [--apply] [--target T [--delete]]`: prints the
/// plan, and with `apply` carries it out. A pass first finishes leftovers
/// (from their durable records only), then applies each plan. After a pass
/// that deleted anything, `gc` runs once (`kache gc --json`), and its
/// figures go into a `prune.gc` event.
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
    // The opt-in for incremental deletion, before anything else.
    if options.incremental && apply_it && !cfg.prune.incremental_delete {
        return Err(anyhow::Error::new(DeleteOff));
    }
    if apply_it && !apply_supported() {
        anyhow::bail!(
            "`ferric prune --apply` runs on macOS only: on this OS the process scan \
             can't prove a target unused, so nothing is deleted, and no leftover \
             is finished. A dry run (`ferric prune`) still reports the plan."
        );
    }
    // The incremental sweep (the background worker, and `prune
    // --incremental`) never runs the live hints provider: it plans on
    // `managed_roots` evidence only (the leases still guard every target),
    // so the detached worker never waits on, or stops, a provider child.
    let hints = if options.incremental {
        None
    } else {
        crate::hints::load_for_prune(cfg)
    };
    // The incremental sweep deletes in bounded batches, with a pause after
    // each and a cap per UTC day (`crate::pace`). Every other prune is
    // unlimited (and leaves the sweep's paced leftovers alone).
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
    // The sweep's start: a target that a build used after it (during the
    // leftovers, say) keeps its incremental data in this pass.
    let started_ms = now_ms();
    let use_at_start: std::collections::HashMap<_, _> = if options.incremental && apply_it {
        target::list(home)
            .into_iter()
            .map(|entry| {
                let stamp = target::use_stamp(home, &entry.id);
                (entry.id, stamp)
            })
            .collect()
    } else {
        std::collections::HashMap::new()
    };
    crate::fault::pause("prune.sweep-use-snapshot");
    let mut pacer = if options.incremental && apply_it {
        Pacer::new(home, limits)
    } else {
        Pacer::unlimited()
    };
    let leftovers = if apply_it {
        finish_leftovers_paced(home, cfg, options, in_use, &mut pacer)
    } else {
        Vec::new()
    };
    let plans = plan(home, cfg, hints.as_ref(), options);
    // A plan-only incremental pass (the default: deletion is off) reports
    // each target's plan: every candidate dir with its bytes, and every
    // refused path with its reason.
    if options.incremental && !apply_it {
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
                    "delete": cfg.prune.incremental_delete,
                }),
            );
        }
    }
    let mut results = Vec::new();
    if apply_it {
        crate::fault::pause("prune.planned");
        for plan in &plans {
            if let Action::Nothing { reason } = &plan.action {
                // The detached worker's output goes nowhere: a target that
                // was left alone says why in the event log.
                if options.incremental && reason.starts_with("left alone:") {
                    crate::events::emit(
                        home,
                        "prune.incremental_left_alone",
                        serde_json::json!({
                            "target": plan.target.to_string_lossy(),
                            "reason": reason,
                            "refused": plan.refused,
                        }),
                    );
                }
                continue;
            }
            if plan.seen.incremental
                && (plan.seen.last_used_ms >= started_ms
                    || plan.seen.use_seq.is_none()
                    || use_at_start.get(&plan.id) != Some(&plan.seen.use_seq))
            {
                results.push((
                    plan.target.clone(),
                    Outcome::Skipped {
                        reason: "a build used it after the sweep started".to_owned(),
                    },
                ));
                continue;
            }
            // A new hints answer for each destructive apply, read outside
            // the locks: a worktree that turned busy since the plan must
            // stop it. Apply compares it with the plan under the locks.
            let now = if options.incremental {
                None
            } else {
                crate::hints::load_for_prune(cfg)
            };
            results.push((
                plan.target.clone(),
                apply_paced(home, cfg, now.as_ref(), plan, in_use, &mut pacer),
            ));
        }
    }
    pacer.finish();
    // The limits, and what today used (a dry run reads the record only).
    let limits_json = options.incremental.then(|| {
        let today = pacer.today().unwrap_or_else(|| {
            let now = crate::events::now_ms();
            let (ledger, _) = crate::pace::Ledger::load(home, now);
            if ledger.day == now / 86_400_000 {
                ledger.bytes
            } else {
                0
            }
        });
        serde_json::json!({
            "batch_bytes": limits.batch_bytes,
            "pause_secs": limits.pause.as_secs(),
            "day_bytes": limits.day_bytes,
            "today_bytes": today,
            "allowance": cfg.prune.incremental_limits_allowance,
        })
    });
    let deleted_any = leftovers.iter().chain(&results).any(|(_, o)| o.freed() > 0);
    // The incremental sweep: one event per target it acted on,
    // with the dirs and the bytes freed. Incremental dirs aren't Kache's
    // store, so it never runs `kache gc`.
    if options.incremental {
        for (target, outcome) in &results {
            let plan = plans.iter().find(|p| &p.target == target);
            crate::events::emit(
                home,
                "prune.incremental",
                serde_json::json!({
                    "target": target.to_string_lossy(),
                    "why": plan.and_then(|p| p.why.clone()),
                    // The plan's dirs; each item's own result is its
                    // `prune.action` event.
                    "planned_dirs": plan.map(|p| p.items.iter().map(|i| i.path.to_string_lossy().into_owned()).collect::<Vec<_>>()),
                    "bytes_upper_bound": outcome.freed(),
                    "outcome": outcome.for_event(),
                }),
            );
        }
    }
    let gc_figures = if deleted_any && !options.incremental {
        gc()
    } else {
        None
    };
    if deleted_any {
        crate::events::emit(home, "prune.gc", serde_json::json!({ "gc": gc_figures }));
    }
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
        let outcomes = |list: &[(PathBuf, Outcome)]| -> Vec<serde_json::Value> {
            list.iter()
                .map(|(t, o)| serde_json::json!({ "target": t, "outcome": o }))
                .collect()
        };
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "applied": apply_it,
                "plans": plans_json,
                "leftovers": outcomes(&leftovers),
                "results": outcomes(&results),
                "gc": gc_figures,
                "limits": limits_json,
            }))?
        );
        return Ok(std::process::ExitCode::SUCCESS);
    }
    if !apply_it {
        println!("dry run: nothing is changed (use --apply)");
    }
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
    for (t, o) in leftovers.iter().chain(&results) {
        println!("{}: {}", t.display(), serde_json::to_string(o)?);
    }
    if let Some(figures) = gc_figures {
        println!("kache gc: {figures}");
    }
    Ok(std::process::ExitCode::SUCCESS)
}

mod trim_claim;

#[cfg(test)]
mod tests {
    use super::{ClearFailure, Outcome, Pass, Pending, Work, trim_outcome};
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
        let ids = base.self_stat().unwrap().ids;
        let mut pass = Pass::new(&root, &mut work, true, Some(ids)).unwrap();
        let error = pass
            .parent_of(&path.join("candidate"))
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
        assert!(super::verify_cargo_locks(&dir, &mut Work::new(4), &held.locks).is_err());
        super::verify_cargo_locks(&dir, &mut Work::new(5), &held.locks).unwrap();
    }

    #[test]
    fn each_lock_probe_is_charged_to_the_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("p0")).unwrap();
        fs::write(root.join("p0/.cargo-lock"), b"").unwrap();
        let dir = Dir::open(&root).unwrap();
        assert!(super::cargo_lock_probe(&dir, &mut Work::new(2)).is_err());
        assert!(super::cargo_lock_probe(&dir, &mut Work::new(3)).is_err());
        assert!(super::cargo_lock_probe(&dir, &mut Work::new(4)).is_err());
        assert!(!super::cargo_lock_probe(&dir, &mut Work::new(5)).unwrap());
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
        use super::{Config, Entry, Home, Pacer, finish_one, target};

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
            pending: Some(pending.clone()),
        };
        let registry = home.targets_dir().join(format!("{}.json", entry.id));
        target::write_atomic_json(&registry, &entry).unwrap();
        let records = target::registry(&home).unwrap();
        let filename = registry.file_name().unwrap();
        let registration = records.open_existing(filename, false).unwrap().unwrap();
        let before = target::read_registry(&home, &entry.id).unwrap();
        let outcome = finish_one(
            &home,
            &Config::default(),
            &entry,
            &pending,
            &|_, _| Ok(None),
            &mut Pacer::unlimited(),
        );
        let Outcome::Skipped { reason } = outcome else {
            panic!("{outcome:?}");
        };
        assert_eq!(reason, super::CLAIM_HOLD_NOTE);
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
