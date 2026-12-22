//! Targets ferric serves: the source guard, the marker that detects a moved
//! or copied target, the registry, and the refusals (exit 87). See
//! `README.md`, "Targets and worktree paths".

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};

use crate::home::Home;
use crate::layout::TargetLayout;

/// The marker file inside a target.
pub const MARKER: &str = ".ferric-target.json";

/// `T/.ferric-target.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Marker {
    /// Always 1.
    pub schema: u32,
    /// Canonical `T` when the marker was written.
    pub target: PathBuf,
    /// [`target_id`] of `target`.
    pub id: String,
    /// When it was written.
    pub created_ms: u64,
}

/// `$FERRIC_HOME/targets/<id>.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Entry {
    /// Always 1.
    pub schema: u32,
    /// [`target_id`].
    pub id: String,
    /// Canonical `T`.
    pub target: PathBuf,
    /// Canonical `W`.
    pub worktree: PathBuf,
    /// Canonical workspace root.
    pub workspace: PathBuf,
    /// Canonical git common dir, when found.
    pub repo: Option<PathBuf>,
    /// `W/.git` is a directory (someone's own checkout).
    pub main_worktree: bool,
    /// `W` is a linked worktree by git's metadata (see the phase file).
    pub linked_worktree: bool,
    /// `T` is `<workspace>/target`, and the raw path is not a symlink.
    pub standard: bool,
    /// First time ferric served it.
    pub first_seen_ms: u64,
    /// ID of this registration. Older records have no ID.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reg_id: Option<String>,
    /// Last heavy command.
    pub last_used_ms: u64,
    /// That command (`build`, `test`, ...).
    pub last_command: String,
    /// Built with Kache on (last time).
    pub kache: bool,
    /// The `release:` line of `rustc -vV`, when known (filled with Kache on).
    pub rustc: Option<String>,
    /// `T`'s device.
    pub dev: u64,
    /// `T`'s inode.
    pub ino: u64,
    /// `active`, or a pruner's state: `deleting`, `deleted`, `trimming` or
    /// `conflict` (phase 05).
    pub state: String,
    /// Prune generation: a pruner increments it whenever it sets
    /// `deleting`. A build records it as admission begins, and admits again
    /// if it changed.
    #[serde(default)]
    pub generation: u64,
    /// A pruner's durable record of work in progress, or of a conflict
    /// left for a person. Only this record lets a later prune finish a
    /// leftover aside copy. A build's record keeps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending: Option<Pending>,
}

/// A pruner's durable record (see [`Entry::pending`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Pending {
    /// `T` was (or is being) renamed to `aside` for a whole delete.
    Deleting {
        /// The exact aside path, `<W>/.target.ferric-removing-<pid>-<ts>`.
        aside: PathBuf,
        /// `T`'s device when the delete was decided.
        dev: u64,
        /// `T`'s inode when the delete was decided.
        ino: u64,
        /// The generation the delete set.
        generation: u64,
        /// `W`'s device and inode when the delete was decided.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        parent_ids: Option<(u64, u64)>,
    },
    /// Items were (or are being) renamed aside for a trim: (original,
    /// aside) pairs.
    Trimming {
        /// The renames.
        items: Vec<(PathBuf, PathBuf)>,
        /// Each item's dev and inode, in the same order: recovery deletes
        /// an aside only if it is still that entry.
        #[serde(default)]
        ids: Vec<Option<(u64, u64)>>,
    },
    /// An incremental sweep or an ordinary trim with `held` set. The sweep
    /// removes its own verified copies in paced batches (`crate::pace`).
    /// Recovery leaves this record and its asides in place in both modes.
    Sweeping {
        /// The renames: (original, aside) pairs.
        items: Vec<(PathBuf, PathBuf)>,
        /// Each item's dev and inode, in the same order.
        ids: Vec<Option<(u64, u64)>>,
        /// Why this record is one that recovery never removes. It has two
        /// uses. (1) An ordinary trim writes it BEFORE any rename, with a
        /// reason that says the copies are not verified yet, and replaces it
        /// by the finishable `trimming` record only after the verify passed:
        /// after a crash it stands for work that was never verified. (2) A
        /// verify of the renamed copies failed and some copy could not be put
        /// back: why; the copies stay aside, for a person. An optional field,
        /// not a new kind: an older ferric that knows `sweeping` decodes the
        /// record as `sweeping` (unknown fields are ignored) and keeps it
        /// through builds, whereas it would drop a record of a kind that it
        /// does not know. Not every older revision leaves a `sweeping`
        /// record's asides alone: the revisions `e33c454` and `08b3e29` can
        /// delete the matching asides when incremental deletion is on, so an
        /// older binary must run with `incremental_delete = false` while ANY
        /// `sweeping` record exists (an older build that rewrites the record drops
        /// the `held` field, so the rule cannot rely on it).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        held: Option<String>,
        /// The structured cause of each held copy, one code per item, in the
        /// order of `items` (`changed`, `name_taken`, `name_unchecked`,
        /// `rename_back_failed`, `parent_not_synced`). Counts of causes come
        /// only from here, never from the text of `held`. A record without it
        /// (an older one, or a sweep's own) has no counts. An optional field
        /// like `held`: an older ferric ignores it.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        causes: Vec<String>,
    },
    /// A removal pass holds these claims. Recovery leaves them for a person.
    Claiming {
        /// The prior record also names copies outside the claims.
        previous: Box<Pending>,
        /// Both locations and the identities checked by the pass.
        claims: Vec<RemovalClaim>,
        /// Covers only `claims`, not every item in `previous`. Without proof,
        /// recovery holds surviving copies, including those with invalid proof.
        #[serde(
            default,
            deserialize_with = "read_trim_verification",
            skip_serializing_if = "Option::is_none"
        )]
        trim_verified: Option<TrimVerification>,
    },
    /// An in-use aside copy couldn't be renamed back, because `T` exists
    /// again. It is never deleted automatically.
    Conflict {
        /// Where the aside copy is.
        aside: PathBuf,
    },
}

/// Identities at verification of the claimed trim copies. The proof can
/// be visible before the registry directory sync makes it durable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrimVerification {
    pub target_id: String,
    pub root_ids: (u64, u64),
    pub reg_id: Option<String>,
}

fn read_trim_verification<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<TrimVerification>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    if value.get("reg_id").is_none() {
        return Ok(None);
    }
    Ok(serde_json::from_value(value).ok())
}

/// The recorded locations and identities of one removal claim.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemovalClaim {
    /// The path before the claim.
    pub aside: PathBuf,
    /// The path in the private claim directory.
    pub claimed: PathBuf,
    /// The copy's device and inode.
    pub ids: (u64, u64),
    /// The aside parent's device and inode.
    pub parent_ids: (u64, u64),
    /// The claim directory's device and inode.
    pub claim_ids: (u64, u64),
    /// Private removal name reserved for the claimed copy before the move.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub copy_rm: Option<String>,
    /// Private removal name reserved for the claim directory before the move.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dir_rm: Option<String>,
}

/// Why a target is refused (exit 87).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal {
    /// The marker names another path: moved or copied.
    Moved {
        /// Where the marker says it was created.
        was: PathBuf,
    },
    /// The marker can't be read or parsed.
    Marker(String),
    /// Another worktree's registry entry owns this target.
    Shared {
        /// That worktree.
        other: PathBuf,
    },
    /// `T` lies outside `W` (e.g. a shared `CARGO_TARGET_DIR`).
    OutsideWorktree,
    /// `T` is `W`, contains `W`, or holds `Cargo.toml`/`.git` at its top.
    Source,
    /// The path cargo will use as `T` is, or ends in, a symlink.
    Symlink,
    /// `T` is, or is inside, a cargo profile's `incremental/` dir (one that
    /// has cargo's `.fingerprint/` next to it), which the incremental sweep
    /// cleans.
    InIncremental {
        /// That `incremental/` dir.
        dir: PathBuf,
    },
    /// Admission found too many distinct targets with no registration.
    AdmissionLimit,
    Inspection(String),
    BuildDir {
        path: PathBuf,
        why: String,
    },
}

impl Refusal {
    /// The event reason: `moved`, `marker`, `shared`, `outside-worktree`,
    /// `source`, `symlink`.
    #[must_use]
    pub fn reason(&self) -> &'static str {
        match self {
            Refusal::Moved { .. } => "moved",
            Refusal::Marker(_) => "marker",
            Refusal::Shared { .. } => "shared",
            Refusal::OutsideWorktree => "outside-worktree",
            Refusal::Source => "source",
            Refusal::Symlink => "symlink",
            Refusal::InIncremental { .. } => "in-incremental",
            Refusal::AdmissionLimit => "admission-limit",
            Refusal::Inspection(_) => "inspection",
            Refusal::BuildDir { .. } => "build-dir",
        }
    }
}

/// What [`check`] found for an acceptable target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checked {
    /// [`target_id`] of the canonical target.
    pub id: String,
    /// The registry lookup confirmed that no registration exists.
    pub(crate) registration_absent: bool,
    pub(crate) build_ids: Option<(u64, u64)>,
    /// `T` is `<workspace>/target`, and the raw path is not a symlink.
    pub standard: bool,
    /// `W/.git` is a directory.
    pub main_worktree: bool,
    /// `W` is a linked worktree by git's metadata.
    pub linked_worktree: bool,
    /// The git common dir, canonical, when found.
    pub repo: Option<PathBuf>,
    /// The stale registration this build takes over (its worktree is gone
    /// or no longer the target's nearest checkout), if any.
    pub taken_over: Option<PathBuf>,
}

/// First 16 hex characters of the SHA-256 of the path's bytes.
#[must_use]
pub fn target_id(canonical: &Path) -> String {
    #[cfg(unix)]
    let bytes = {
        use std::os::unix::ffi::OsStrExt as _;
        canonical.as_os_str().as_bytes()
    };
    #[cfg(not(unix))]
    let path_bytes = canonical.as_os_str().to_string_lossy();
    #[cfg(not(unix))]
    let bytes = path_bytes.as_bytes();
    let digest = Sha256::digest(bytes);
    digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn inspect(error: io::Error) -> Refusal {
    Refusal::Inspection(error.to_string())
}

fn metadata(path: &Path) -> Result<Option<fs::Metadata>, Refusal> {
    match fs::symlink_metadata(path) {
        Ok(info) => Ok(Some(info)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(inspect(error)),
    }
}

fn check_path(raw: &Path, path: &Path, worktree: &Path) -> Result<(), Refusal> {
    if raw_has_symlink(raw, path, worktree)? {
        return Err(Refusal::Symlink);
    }
    if worktree.starts_with(path)
        || metadata(&path.join("Cargo.toml"))?.is_some()
        || metadata(&path.join(".git"))?.is_some()
    {
        return Err(Refusal::Source);
    }
    if !path.starts_with(worktree) {
        return Err(Refusal::OutsideWorktree);
    }
    if crate::layout::in_whole_aside(worktree, path) {
        return Err(Refusal::Inspection("reserved target removal path".into()));
    }
    if let Some(dir) = in_incremental(worktree, path)? {
        return Err(Refusal::InIncremental { dir });
    }
    match read_marker(path) {
        Ok(Some(marker)) if marker.target != path => Err(Refusal::Moved { was: marker.target }),
        Ok(_) => Ok(()),
        Err(error) => Err(Refusal::Marker(error.to_string())),
    }
}

fn existing_ids(path: &Path) -> io::Result<(u64, u64)> {
    let mut dir = crate::fsat::Dir::open(Path::new("/"))?;
    for part in path.iter().skip(1) {
        match dir.child(part) {
            Ok(child) => dir = child,
            Err(error) if error.kind() == io::ErrorKind::NotFound => break,
            Err(error) => return Err(error),
        }
    }
    Ok(dir.self_stat()?.ids)
}

pub(crate) fn check_build_dir(
    home: &Home,
    layout: &TargetLayout,
    id: &str,
) -> Result<Option<(u64, u64)>, Refusal> {
    let Some(build) = &layout.build_dir else {
        return Ok(None);
    };
    let refuse = |why| Refusal::BuildDir {
        path: build.raw.clone(),
        why,
    };
    let path = &build.path;
    check_path(&build.raw, path, &layout.worktree).map_err(|problem| {
        refuse(match problem {
            Refusal::Moved { was } => format!("moved or copied from {}", was.display()),
            Refusal::Marker(why) => format!("unreadable marker: {why}"),
            Refusal::Inspection(why) => why,
            _ => problem.reason().into(),
        })
    })?;
    let ids = existing_ids(path).map_err(|error| refuse(error.to_string()))?;
    if layout.verified && *path == layout.target {
        return Ok(Some(ids));
    }
    if crate::layout::output_starts_with(&layout.workspace, path) {
        return Err(refuse("contains workspace source".into()));
    }
    if crate::layout::output_starts_with(&layout.target, path) && *path != layout.target {
        return Err(refuse("contains the target".into()));
    }
    if let Some(other) = path
        .ancestors()
        .skip(1)
        .take_while(|dir| *dir != layout.worktree)
        .find(|dir| match fs::symlink_metadata(dir.join(".git")) {
            Ok(_) => true,
            Err(error) => error.kind() != io::ErrorKind::NotFound,
        })
    {
        return Err(refuse(format!("belongs to worktree {}", other.display())));
    }
    let (overlaps, _, error) = crate::lease::scan_registered_overlaps(home, path, id);
    if let Some(why) = error {
        return Err(refuse(why));
    }
    if let Some((other, _)) = overlaps.first() {
        return Err(refuse(format!(
            "overlaps registered target {}",
            other.display()
        )));
    }
    Ok(Some(ids))
}

/// The read-only checks, in this order: symlink, source, outside-worktree,
/// marker (moved/unreadable), shared (registry entry for this id with a
/// different worktree). Writes nothing.
///
/// # Errors
///
/// The refusal.
pub fn check(home: &Home, layout: &TargetLayout) -> Result<Checked, Refusal> {
    check_path(&layout.raw, &layout.target, &layout.worktree)?;
    let id = target_id(&layout.target);
    let build_ids = check_build_dir(home, layout, &id)?;
    let (registration_absent, shared) = match stored(home, &id) {
        Ok(Stored::Absent) => (true, None),
        Ok(Stored::Entry(entry, _)) if entry.worktree != layout.worktree => {
            (false, Some(entry.worktree))
        }
        _ => (false, None),
    };
    let mut taken_over = None;
    if let Some(other) = shared {
        // A registration is genuine only while its worktree is still a
        // checkout and is the target's nearest one. Otherwise it is stale
        // (the checkout was removed, or vendored and lost its `.git`): take
        // it over, with a warning.
        let nearest = crate::layout::nearest_git(&layout.target).map_err(inspect)?;
        if nearest == Some(other.as_path()) {
            return Err(Refusal::Shared { other });
        }
        taken_over = Some(other);
    }

    let (main_worktree, linked_worktree, repo) = worktree_metadata(&layout.worktree);
    Ok(Checked {
        id,
        registration_absent,
        build_ids,
        standard: layout.verified
            && layout.target == layout.workspace.join("target")
            && !raw_is_symlink(&layout.raw)?,
        main_worktree,
        linked_worktree,
        repo,
        taken_over,
    })
}

/// The `incremental/` dir of a cargo profile (a dir named `incremental`
/// whose parent holds cargo's `.fingerprint/`) that `target` is, or is
/// inside, below `worktree`.
fn in_incremental(worktree: &Path, target: &Path) -> Result<Option<PathBuf>, Refusal> {
    for dir in target
        .ancestors()
        .take_while(|a| a.starts_with(worktree) && *a != worktree)
    {
        if let Some(parent) = dir.parent()
            && crate::layout::output_starts_with(dir, &parent.join("incremental"))
            && metadata(&parent.join(".fingerprint"))?
                .is_some_and(|entry| entry.is_dir() || entry.is_symlink())
        {
            return Ok(Some(dir.to_owned()));
        }
    }
    Ok(None)
}

/// What a record does with the target's `rustc` (shown in `ferric
/// targets`; donors are matched on cargo's rustc cache, not on this).
#[derive(Debug, Clone, Copy)]
pub enum Rustc<'a> {
    /// Keeps the recorded one.
    Keep,
    /// Records this one: the compiler of a Kache-on build that succeeded.
    Known(&'a crate::seed::Compiler),
}

/// Whether the caller permits an update to an existing registration.
#[derive(Debug, Clone)]
pub enum RecordMode {
    AllowUpdate,
    CreateOnly,
    UpdateRegId(String),
    /// Write the target marker but do not write the registration.
    MarkerOnly,
}

/// What [`record`] did with the registration.
#[derive(Debug)]
pub enum Record {
    Written(RecordMode),
    Kept,
    Deferred(RecordMode),
}

/// Return the generation for prune checks and whether the record is absent.
pub(crate) fn admission_record(home: &Home, id: &str) -> (u64, bool) {
    match stored(home, id) {
        Ok(Stored::Absent) => (0, true),
        Ok(Stored::Entry(entry, _)) => (entry.generation, false),
        Ok(Stored::Unreadable(_)) | Err(_) => (0, false),
    }
}

/// Return the target's use counter. An absent counter is `Some(0)`.
/// `None` means the counter could not be read or decoded.
#[must_use]
pub fn use_stamp(home: &Home, id: &str) -> Option<u64> {
    use_stamp_with_mtime(home, id).map(|(count, _)| count)
}

/// Return the use counter and its modification time in Unix milliseconds.
/// An absent counter gives `(0, 0)`. `None` means the read failed.
pub(crate) fn use_stamp_with_mtime(home: &Home, id: &str) -> Option<(u64, u64)> {
    let dir = match registry(home) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Some((0, 0)),
        Err(_) => return None,
    };
    let name = format!("{id}.use");
    let name = std::ffi::OsStr::new(&name);
    let Some(count) = read_use_stamp(&dir, name).ok()? else {
        return Some((0, 0));
    };
    let stat = dir.stat(name).ok()??;
    if stat.is_link || stat.is_dir {
        return None;
    }
    let mtime = stat
        .mtime
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX)
        });
    Some((count, mtime))
}

fn read_use_stamp(dir: &crate::fsat::Dir, name: &std::ffi::OsStr) -> io::Result<Option<u64>> {
    dir.read_text(name)?
        .map(|text| {
            text.trim()
                .parse()
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
        })
        .transpose()
}

/// Advance the use counter while the caller holds the registry write lock.
/// Leave an unreadable counter in place and report it without refusing the build.
fn bump_use_stamp(home: &Home, id: &str) -> io::Result<()> {
    let name = format!("{id}.use");
    let name = std::ffi::OsStr::new(&name);
    let read = registry(home).and_then(|dir| Ok((read_use_stamp(&dir, name)?, dir)));
    let Ok((count, dir)) = read else {
        crate::events::emit(
            home,
            "registry.use_unreadable",
            serde_json::json!({ "why": "the use counter can't be read" }),
        );
        return Ok(());
    };
    let next = count
        .unwrap_or_default()
        .checked_add(1)
        .ok_or_else(|| io::Error::other("the registry use counter reached its limit"))?;
    dir.write_atomic(name, next.to_string().as_bytes(), true)
}

/// Write the marker if absent and publish the registry entry atomically.
/// For a guessed target, only count a possible use of an existing registration.
/// If the first lookup finds no entry, use create-only mode for every retry.
/// If cargo must create and tag the target first, defer the write and keep
/// the mode for the call after the build.
/// The caller must hold the target lease.
///
/// # Errors
///
/// The registry lock cannot be taken, or the marker or registry cannot be written.
pub fn record(
    home: &Home,
    layout: &TargetLayout,
    checked: &Checked,
    command: &str,
    kache: bool,
    rustc: Rustc<'_>,
    mode: RecordMode,
) -> io::Result<Record> {
    let _writer = crate::lease::registry_write(home, &checked.id)?;
    let is_dir = layout.target.is_dir();
    let existing_marker = if is_dir {
        read_marker(&layout.target)?
    } else {
        None
    };
    if let Some(marker) = &existing_marker
        && marker.target != layout.target
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("marker names {}: moved or copied", marker.target.display()),
        ));
    }
    if !layout.verified {
        match stored(home, &checked.id)? {
            Stored::Absent => {}
            Stored::Entry(..) => bump_use_stamp(home, &checked.id)?,
            Stored::Unreadable(why) => return keep_unreadable(home, &checked.id, why),
        }
        return Ok(Record::Kept);
    }
    let mut mode = if checked.registration_absent && matches!(mode, RecordMode::AllowUpdate) {
        RecordMode::CreateOnly
    } else {
        mode
    };
    let targets = home.targets_dir();
    let registry = targets.join(format!("{}.json", checked.id));
    if !is_dir {
        return match stored(home, &checked.id)? {
            Stored::Absent if matches!(mode, RecordMode::CreateOnly) => Ok(Record::Deferred(mode)),
            Stored::Absent => Ok(Record::Kept),
            Stored::Entry(entry, _) => {
                bump_use_stamp(home, &checked.id)?;
                let deferred = if keeps_registration(&mode, &entry) {
                    RecordMode::MarkerOnly
                } else {
                    entry
                        .reg_id
                        .map_or(RecordMode::MarkerOnly, RecordMode::UpdateRegId)
                };
                Ok(Record::Deferred(deferred))
            }
            Stored::Unreadable(why) => {
                keep_unreadable(home, &checked.id, why)?;
                Ok(Record::Deferred(RecordMode::MarkerOnly))
            }
        };
    }

    if existing_marker.is_none() {
        let marker = Marker {
            schema: 1,
            target: layout.target.clone(),
            id: checked.id.clone(),
            created_ms: crate::events::now_ms(),
        };
        write_atomic_json(&layout.target.join(MARKER), &marker)?;
    }

    let target_metadata = fs::metadata(&layout.target)?;
    let (dev, ino) = metadata_ids(&target_metadata);
    if !targets.exists() {
        if !home.root().is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("FERRIC_HOME {} does not exist", home.root().display()),
            ));
        }
        match fs::create_dir(&targets) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists && targets.is_dir() => {}
            Err(error) => return Err(error),
        }
    }

    let mut tries = 0;
    loop {
        tries += 1;
        let previous = match stored(home, &checked.id)? {
            Stored::Absent
                if matches!(&mode, RecordMode::UpdateRegId(_) | RecordMode::MarkerOnly) =>
            {
                return Ok(Record::Kept);
            }
            Stored::Absent => {
                mode = RecordMode::CreateOnly;
                None
            }
            Stored::Entry(entry, _) if keeps_registration(&mode, &entry) => {
                bump_use_stamp(home, &checked.id)?;
                return Ok(Record::Kept);
            }
            Stored::Entry(entry, _) => Some(*entry),
            Stored::Unreadable(why) => return keep_unreadable(home, &checked.id, why),
        };
        let first_seen_ms = previous
            .as_ref()
            .map_or_else(crate::events::now_ms, |old| old.first_seen_ms);
        let rustc = match rustc {
            Rustc::Keep => previous.as_ref().and_then(|old| old.rustc.clone()),
            Rustc::Known(compiler) => Some(compiler.release.clone()),
        };
        let generation = previous.as_ref().map_or(0, |old| old.generation);
        // A pruner's record survives a build: a conflict stays a conflict, and
        // a leftover aside copy can still be finished from its record.
        let was_conflict = previous.as_ref().is_some_and(|old| old.state == "conflict");
        let (reg_id, pending) = previous.map_or((None, None), |old| (old.reg_id, old.pending));
        let reg_id = match reg_id {
            Some(reg_id) => reg_id,
            None => crate::fsat::random_hex()?,
        };
        let state = match &pending {
            Some(Pending::Conflict { .. }) => "conflict",
            Some(Pending::Claiming { .. }) if was_conflict => "conflict",
            _ => "active",
        };
        let entry = Entry {
            schema: 1,
            id: checked.id.clone(),
            target: layout.target.clone(),
            worktree: layout.worktree.clone(),
            workspace: layout.workspace.clone(),
            repo: checked.repo.clone(),
            main_worktree: checked.main_worktree,
            linked_worktree: checked.linked_worktree,
            standard: checked.standard,
            first_seen_ms,
            reg_id: Some(reg_id.clone()),
            last_used_ms: crate::events::now_ms(),
            last_command: command.to_owned(),
            kache,
            rustc,
            dev,
            ino,
            state: state.to_owned(),
            generation,
            pending,
        };
        crate::fault::pause("target.record-before-publish");
        let written = Record::Written(RecordMode::UpdateRegId(reg_id));
        if !matches!(mode, RecordMode::CreateOnly) {
            write_atomic_json(&registry, &entry)?;
            bump_use_stamp(home, &checked.id)?;
            return Ok(written);
        }
        match write_atomic_json_new(&registry, &entry) {
            Ok(()) => {
                bump_use_stamp(home, &checked.id)?;
                return Ok(written);
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                crate::fault::pause("target.record-before-conflict-read");
                match stored(home, &checked.id)? {
                    Stored::Entry(_, _) => {
                        bump_use_stamp(home, &checked.id)?;
                        return Ok(Record::Kept);
                    }
                    Stored::Unreadable(why) => return keep_unreadable(home, &checked.id, why),
                    Stored::Absent if tries < 4 => {
                        crate::fault::pause("target.record-before-retry");
                    }
                    Stored::Absent => return Err(error),
                }
            }
            Err(error) => return Err(error),
        }
    }
}

fn keeps_registration(mode: &RecordMode, entry: &Entry) -> bool {
    match mode {
        RecordMode::AllowUpdate => false,
        RecordMode::CreateOnly | RecordMode::MarkerOnly => true,
        RecordMode::UpdateRegId(reg_id) => entry.reg_id.as_ref() != Some(reg_id),
    }
}

fn keep_unreadable(home: &Home, id: &str, why: &str) -> io::Result<Record> {
    crate::events::emit(
        home,
        "registry.unreadable",
        serde_json::json!({ "why": why }),
    );
    bump_use_stamp(home, id)?;
    Ok(Record::Kept)
}

/// Forgets the registration of `target` (`ferric targets forget`): the way
/// out of a `shared` refusal whose recorded worktree ferric can't prove
/// stale, and the way a person clears a held `sweeping` record. Returns
/// whether there was one.
///
/// The removal is bound to the registration that was checked: the file's own
/// identity is read first, a registration that records another target is
/// refused, and the file is removed only if it is still that file. A
/// registration that was replaced in between is left in place.
///
/// # Errors
///
/// The registry entry exists but can't be removed, records another target, or
/// was replaced while this ran (nothing is removed then).
pub fn forget(home: &Home, target: &Path) -> io::Result<bool> {
    use std::io::Read as _;
    let canonical = target
        .canonicalize()
        .unwrap_or_else(|_| target.to_path_buf());
    let id = target_id(&canonical);
    let name = format!("{id}.json");
    let name = std::ffi::OsStr::new(&name);
    let dir = match registry(home) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    // ONE open file gives both the identity and the text that are checked.
    let Some(mut file) = dir.open_existing(name, false)? else {
        return Ok(false);
    };
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err(io::Error::other(
            "the registration is not a regular file: nothing was removed",
        ));
    }
    let ids = metadata_ids(&metadata);
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    // The recorded target is checked even when the whole record can't be
    // decoded (a record of a newer kind, say). A file that is not JSON at all
    // names no target: it is damaged, which is what a person wants to drop.
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(&text)
        && let Some(recorded) = value.get("target").and_then(serde_json::Value::as_str)
        && Path::new(recorded) != canonical
    {
        return Err(io::Error::other(format!(
            "the registration for {} records another target ({recorded}): nothing was removed",
            canonical.display()
        )));
    }
    if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
        && v.pointer("/pending/kind").and_then(|k| k.as_str()) == Some("claiming")
    {
        return Err(io::Error::other(
            "the registration holds a removal claim; recovery skips it and no supported tool \
             resolves it yet; do not delete or move its paths by hand: nothing was removed",
        ));
    }
    // The target's lease: a build or a pruner that holds it also writes this
    // file, so nothing is removed while one runs.
    let Some(_lease) = crate::lease::try_exclusive_briefly(home, &id)? else {
        return Err(io::Error::other(
            "a build or a prune holds the lease of this target: nothing was removed; try again \
             when it has ended",
        ));
    };
    crate::fault::pause("targets.forget-checked");
    // Still the file that was checked, or nothing is removed.
    match dir.remove_expected(name, ids) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error),
    }
}

/// The registry entry with id `id`, if it exists and parses.
#[must_use]
pub fn entry(home: &Home, id: &str) -> Option<Entry> {
    read_registry(home, id).and_then(|contents| serde_json::from_slice(&contents).ok())
}

/// `path`'s device and inode, without following a final symlink. `None`
/// when it doesn't exist (or can't be read).
#[must_use]
pub fn ids(path: &Path) -> Option<(u64, u64)> {
    fs::symlink_metadata(path).ok().map(|m| metadata_ids(&m))
}

/// Every registry entry (unreadable ones skipped), sorted by target.
#[must_use]
pub fn list(home: &Home) -> Vec<Entry> {
    let Ok(directory) = registry(home) else {
        return Vec::new();
    };
    let mut entries: Vec<Entry> = directory
        .names()
        .unwrap_or_default()
        .into_iter()
        .filter(|name| {
            Path::new(name)
                .extension()
                .is_some_and(|extension| extension == "json")
        })
        .filter_map(|name| directory.read_text(&name).ok().flatten())
        .filter_map(|contents| serde_json::from_str(&contents).ok())
        .collect();
    entries.sort_by(|left, right| left.target.cmp(&right.target));
    entries
}

/// The marker in `target`, if any. `Ok(None)` when absent.
///
/// # Errors
///
/// It exists but can't be read or parsed.
pub fn read_marker(target: &Path) -> io::Result<Option<Marker>> {
    let path = target.join(MARKER);
    match fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    }
    // Never through a symlink, and never blocking on a FIFO: a pruner reads
    // it while it holds the locks.
    let Some(file) = crate::prune::open_regular(&path)? else {
        return Ok(None);
    };
    serde_json::from_reader(file)
        .map(Some)
        .map_err(invalid_data)
}

fn invalid_data(error: serde_json::Error) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, error)
}

fn raw_is_symlink(raw: &Path) -> Result<bool, Refusal> {
    Ok(metadata(raw)?.is_some_and(|info| info.file_type().is_symlink()))
}

/// Whether the path cargo will use reaches the target through a symlink
/// below the worktree. The worktree is found by canonicalizing `raw`'s
/// ancestors, so a different spelling above it (macOS `/tmp` →
/// `/private/tmp`) doesn't hide a link. If no ancestor of `raw` resolves to
/// the worktree, `raw` can only reach into it through a symlink: refused.
fn raw_has_symlink(raw: &Path, path: &Path, worktree: &Path) -> Result<bool, Refusal> {
    let prefixes: Vec<_> = raw.ancestors().collect();
    let mut inside = false;
    for prefix in prefixes.into_iter().rev() {
        if inside {
            if raw_is_symlink(prefix)? {
                return Ok(true);
            }
        } else {
            match prefix.canonicalize() {
                Ok(canonical) => inside = canonical == worktree,
                Err(error) if error.kind() == io::ErrorKind::NotFound => break,
                Err(error) => return Err(inspect(error)),
            }
        }
    }
    // No ancestor is the worktree: fine when the target is outside it (that
    // is refused separately), a symlink into it otherwise.
    Ok(!inside && path.starts_with(worktree))
}

/// The canonical git common dir of the checkout holding `dir` (the nearest
/// ancestor with a `.git`), as the registry's `repo` records it. `None`:
/// not in a checkout ferric recognizes.
#[must_use]
pub fn repo_of(dir: &Path) -> Option<PathBuf> {
    let worktree = dir
        .ancestors()
        .find(|ancestor| fs::symlink_metadata(ancestor.join(".git")).is_ok())?;
    worktree_metadata(worktree).2
}

/// `(main_worktree, linked_worktree, repo)` for `worktree`, by git's own
/// metadata (see `README.md`, "Pruning", condition 2).
pub(crate) fn worktree_metadata(worktree: &Path) -> (bool, bool, Option<PathBuf>) {
    let git = worktree.join(".git");
    let Ok(metadata) = fs::symlink_metadata(&git) else {
        return (false, false, None);
    };
    if metadata.is_dir() {
        return (true, false, git.canonicalize().ok());
    }
    if !metadata.is_file() {
        return (false, false, None);
    }
    let Ok(contents) = fs::read_to_string(&git) else {
        return (false, false, None);
    };
    let Some(gitdir_text) = contents
        .lines()
        .next()
        .and_then(|line| line.strip_prefix("gitdir:"))
    else {
        return (false, false, None);
    };
    let gitdir_path = PathBuf::from(gitdir_text.trim());
    let gitdir_path = if gitdir_path.is_absolute() {
        gitdir_path
    } else {
        worktree.join(gitdir_path)
    };
    let Ok(gitdir) = gitdir_path.canonicalize() else {
        return (false, false, None);
    };
    let is_worktrees_dir = gitdir
        .parent()
        .and_then(Path::file_name)
        .is_some_and(|name| name == "worktrees");
    if !is_worktrees_dir || !gitdir.join("commondir").is_file() {
        return (false, false, None);
    }
    if worktree.ancestors().skip(1).any(|ancestor| {
        fs::symlink_metadata(ancestor.join(".git"))
            .is_ok_and(|metadata| metadata.file_type().is_file() || metadata.file_type().is_dir())
    }) {
        return (false, false, None);
    }
    let Ok(commondir) = fs::read_to_string(gitdir.join("commondir")) else {
        return (false, false, None);
    };
    let common_path = PathBuf::from(commondir.trim());
    let common_path = if common_path.is_absolute() {
        common_path
    } else {
        gitdir.join(common_path)
    };
    (false, true, common_path.canonicalize().ok())
}

pub(crate) fn metadata_ids(metadata: &fs::Metadata) -> (u64, u64) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        (metadata.dev(), metadata.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        (0, 0)
    }
}

pub(crate) fn write_atomic_json(path: &Path, value: &impl Serialize) -> io::Result<()> {
    publish_json(path, value, true)
}

/// [`write_atomic_json`] for a FIRST write: the entry is published without
/// replacement. A file that is already at `path` is `AlreadyExists` and is not
/// touched.
fn write_atomic_json_new(path: &Path, value: &impl Serialize) -> io::Result<()> {
    publish_json(path, value, false)
}

fn publish_json(path: &Path, value: &impl Serialize, replace: bool) -> io::Result<()> {
    use std::io::Write as _;
    let bytes = serde_json::to_vec(value).map_err(invalid_data)?;
    let name = path.file_name().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "JSON destination has no filename",
        )
    })?;
    // The directory is shared state: reached never through a
    // symlink, and the temporary file made exclusively in it.
    let dir = crate::fsat::Dir::open_last(path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "JSON destination has no parent",
        )
    })?)?;
    let (mut file, temporary) = dir.create_temp()?;
    // Durable across a system crash, not only a process crash: the bytes
    // reach the disk before the rename, and the rename (the directory
    // entry) after it. A pruner's record must survive a power loss that its
    // aside rename survives.
    if let Err(error) = file.write_all(&bytes).and_then(|()| file.sync_all()) {
        let _ = dir.unlink(&temporary);
        return Err(error);
    }
    crate::fault::trace("registry.file-synced");
    drop(file);
    let renamed = if replace {
        dir.rename(&temporary, name)
    } else {
        dir.rename_new(&temporary, name)
    };
    if let Err(error) = renamed {
        let _ = dir.unlink(&temporary);
        return Err(error);
    }
    dir.sync_record()?;
    crate::fault::trace("registry.dir-synced");
    Ok(())
}

/// What the registry holds for an entry after a write that failed (read back,
/// never assumed from the error).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Observed {
    /// There is no entry file.
    Absent,
    /// The entry can't be read, or can't be decoded, or holds neither the old
    /// nor the new entry: why.
    Unreadable(String),
    /// The old entry (the write did not land).
    Old,
    /// The new entry (the write landed; only its directory sync failed).
    New,
}

/// A record write that failed: what the registry shows now, and the error.
#[derive(Debug)]
pub struct WriteFailed {
    /// The registry's state, read back.
    pub observed: Observed,
    /// Why the write failed.
    pub error: io::Error,
}

/// Writes `new` as the entry at `path` (the entry `old` is what the registry
/// holds now), and on ANY error reads the registry back and says what it
/// holds: absent, unreadable, old or new. `label` names the write (`W1`
/// to `W4`, `claim` or `trim-verified`). The contract tests fail it by
/// name, before the registry rename (`record-<label>-before`) or after it,
/// at the directory sync (`record-<label>-after`), in debug builds only.
pub(crate) fn write_observed(
    path: &Path,
    label: &str,
    old: &Entry,
    new: &Entry,
) -> Result<(), WriteFailed> {
    #[cfg(debug_assertions)]
    {
        let key = label.to_ascii_lowercase();
        if crate::fault::active(&format!("record-{key}-before")) {
            return Err(WriteFailed {
                observed: observe(path, old, new),
                error: io::Error::other("injected write error before the rename"),
            });
        }
        if crate::fault::active(&format!("record-{key}-unreadable")) {
            // The write fails and the read-back cannot tell what the registry
            // holds. Simulated: nothing is written, and no path is touched.
            return Err(WriteFailed {
                observed: Observed::Unreadable(
                    "the read-back was injected as unreadable".to_owned(),
                ),
                error: io::Error::other("injected write error with an unreadable read-back"),
            });
        }
        if crate::fault::active(&format!("record-{key}-after")) {
            crate::fsat::FAIL_NEXT_DIR_SYNC.store(true, std::sync::atomic::Ordering::SeqCst);
        }
    }
    #[cfg(not(debug_assertions))]
    let _ = label;
    write_atomic_json(path, new).map_err(|error| WriteFailed {
        observed: observe(path, old, new),
        error,
    })
}

/// The state of the entry file at `path`, read back: [`Observed`].
fn observe(path: &Path, old: &Entry, new: &Entry) -> Observed {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Observed::Unreadable("the registry path has no parent or name".to_owned());
    };
    let dir = match crate::fsat::Dir::open_last(parent) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Observed::Absent,
        Err(error) => {
            return Observed::Unreadable(format!("the registry can't be opened: {error}"));
        }
    };
    match dir.read_text(name) {
        Ok(None) => Observed::Absent,
        Ok(Some(text)) => match serde_json::from_str::<Entry>(&text) {
            Ok(entry) if entry == *new => Observed::New,
            Ok(entry) if entry == *old => Observed::Old,
            Ok(_) => Observed::Unreadable("it holds neither the old nor the new entry".to_owned()),
            Err(error) => Observed::Unreadable(format!("the entry can't be decoded: {error}")),
        },
        Err(error) => Observed::Unreadable(format!("the entry can't be read: {error}")),
    }
}

/// [`observe`], for the contract tests.
#[cfg(debug_assertions)]
#[doc(hidden)]
#[must_use]
pub fn observe_for_tests(path: &Path, old: &Entry, new: &Entry) -> Observed {
    observe(path, old, new)
}

/// The registry directory (`targets/`), opened as shared state.
pub(crate) fn registry(home: &Home) -> io::Result<crate::fsat::Dir> {
    crate::fsat::Dir::open_last(&home.targets_dir())
}

/// What the registry holds for one id.
pub(crate) enum Stored {
    /// No entry (the registry or the file does not exist).
    Absent,
    /// The decoded entry and its original bytes.
    Entry(Box<Entry>, Vec<u8>),
    /// A file is there, but it can't be read or decoded: a fixed reason (no
    /// system error text, no value from the record).
    Unreadable(&'static str),
}

/// The registry's state for `id`: absent, readable, or present but not
/// decodable, which is NOT the same as absent.
///
/// # Errors
///
/// The registry directory can't be opened, and it is not just missing (a
/// symlink, another owner): the caller refuses, as it always did, rather than
/// run without a registration.
pub(crate) fn stored(home: &Home, id: &str) -> io::Result<Stored> {
    let dir = match registry(home) {
        Ok(dir) => dir,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Stored::Absent),
        Err(error) => return Err(error),
    };
    let name = format!("{id}.json");
    let name = std::ffi::OsStr::new(&name);
    // Whether the name exists is established first. A lookup that fails (no
    // search permission, say) can't tell, and is an error: only an entry that
    // is confirmed to exist is skipped when it can't be read.
    if dir.ids(name)?.is_none() {
        return Ok(Stored::Absent);
    }
    Ok(match dir.read_text(name) {
        Ok(None) => Stored::Absent,
        Ok(Some(text)) => match serde_json::from_str::<Entry>(&text) {
            Ok(entry) => Stored::Entry(Box::new(entry), text.into_bytes()),
            Err(_) => Stored::Unreadable("the record can't be decoded"),
        },
        Err(_) => Stored::Unreadable("the record can't be read"),
    })
}

/// The registry file `<id>.json`'s bytes, never through a symlink.
pub(crate) fn read_registry(home: &Home, id: &str) -> Option<Vec<u8>> {
    registry(home)
        .ok()?
        .read_text(std::ffi::OsStr::new(&format!("{id}.json")))
        .ok()
        .flatten()
        .map(String::into_bytes)
}
