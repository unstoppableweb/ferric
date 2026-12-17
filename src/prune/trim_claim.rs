use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::io;
use std::path::{Component, Path};

use super::{
    CLAIM_ENTRY, CLAIM_PREFIX, Entry, Pending, RemovalClaim, TRIM_CLAIM_PREFIX, Work,
    cargo_lock_dir_on, ids_below,
};
use crate::fsat::Dir;
use crate::target::target_id;

#[derive(Debug, PartialEq, Eq)]
enum Location {
    Gone,
    Copy,
    Aside,
    Private,
}

#[derive(Debug, PartialEq, Eq)]
enum Hold {
    BadRecord,
    BadPath,
    Overlap,
    Identity,
    UnexpectedEntry,
    ReadError,
    WorkLimit,
    Aside,
    Private,
    Unversioned,
    Mixed,
}

impl Hold {
    fn reason(&self) -> &'static str {
        match self {
            Self::BadRecord => "invalid trim record",
            Self::BadPath => "invalid trim claim path",
            Self::Overlap => "claim paths or identities overlap",
            Self::Identity => "a recorded identity does not match",
            Self::UnexpectedEntry => "the claim directory has an unexpected entry",
            Self::ReadError => "cannot verify claim paths",
            Self::WorkLimit => "claim inspection reaches the work limit",
            Self::Aside => "an aside remains",
            Self::Private => "a private removal name remains",
            Self::Unversioned => "an unversioned copy remains",
            Self::Mixed => "claim versions differ",
        }
    }
}

impl From<io::Error> for Hold {
    fn from(_: io::Error) -> Self {
        Self::ReadError
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrimClaimVersion {
    V2,
    Unversioned,
}

fn trim_claim_version(claims: &[RemovalClaim]) -> Result<TrimClaimVersion, Hold> {
    let mut version = None;
    let mut names = HashSet::new();
    for claim in claims {
        let dir = claim.claimed.parent().ok_or(Hold::BadPath)?;
        if dir.components().any(|part| part == Component::ParentDir)
            || dir.join(CLAIM_ENTRY).as_os_str() != claim.claimed.as_os_str()
        {
            return Err(Hold::BadPath);
        }
        let name = dir
            .file_name()
            .and_then(OsStr::to_str)
            .ok_or(Hold::BadPath)?;
        if !names.insert(name) {
            return Err(Hold::Overlap);
        }
        let current = if reserved_name(Some(name), TRIM_CLAIM_PREFIX).is_ok() {
            TrimClaimVersion::V2
        } else if !name.starts_with(CLAIM_PREFIX) || reserved_name(Some(name), CLAIM_PREFIX).is_ok()
        {
            TrimClaimVersion::Unversioned
        } else {
            return Err(Hold::BadPath);
        };
        if version.is_some_and(|previous| previous != current) {
            return Err(Hold::Mixed);
        }
        version = Some(current);
    }
    version.ok_or(Hold::BadRecord)
}

struct BoundClaim<'a> {
    claim: &'a RemovalClaim,
    parent: &'a Path,
    aside: &'a OsStr,
    dir: &'a OsStr,
    copy_rm: &'a OsStr,
    dir_rm: &'a OsStr,
}

fn reserved_name<'a>(name: Option<&'a str>, prefix: &str) -> Result<&'a OsStr, Hold> {
    let name = name.ok_or(Hold::BadRecord)?;
    let suffix = name.strip_prefix(prefix).ok_or(Hold::BadPath)?;
    if suffix.len() != 16 || !suffix.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(Hold::BadPath);
    }
    Ok(OsStr::new(name))
}

fn bind_claims<'a>(
    entry: &Entry,
    pending: &'a Pending,
    work: &mut Work,
) -> Result<(TrimClaimVersion, Vec<BoundClaim<'a>>), Hold> {
    let Pending::Claiming { previous, claims } = pending else {
        return Err(Hold::BadRecord);
    };
    let Pending::Trimming { items, ids } = previous.as_ref() else {
        return Err(Hold::BadRecord);
    };
    if claims.is_empty()
        || ids.len() != items.len()
        || entry.id != target_id(&entry.target)
        || entry.pending.as_ref() != Some(pending)
    {
        return Err(Hold::BadRecord);
    }
    if work.max == 0 {
        return Err(Hold::WorkLimit);
    }
    work.charge(claims.len() as u64)
        .map_err(|_| Hold::WorkLimit)?;
    let version = trim_claim_version(claims)?;
    let target = entry.target.as_path();
    let mut names = HashSet::new();
    let mut recorded = HashMap::new();
    for ((original, aside), ids) in items.iter().zip(ids) {
        work.charge(1).map_err(|_| Hold::WorkLimit)?;
        let parent = original.parent().ok_or(Hold::BadPath)?;
        let relative = parent.strip_prefix(target).map_err(|_| Hold::BadPath)?;
        let name = original.file_name().ok_or(Hold::BadPath)?;
        let prefix = format!(".{}.ferric-trim-", name.to_string_lossy());
        let aside_name = aside.file_name().ok_or(Hold::BadPath)?;
        if relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
            || target.join(relative).join(name).as_os_str() != original.as_os_str()
            || parent.join(aside_name).as_os_str() != aside.as_os_str()
            || aside_name
                .to_str()
                .and_then(|text| text.strip_prefix(&prefix))
                .is_none_or(str::is_empty)
        {
            return Err(Hold::BadPath);
        }
        if !names.insert(original.clone()) || !names.insert(aside.clone()) {
            return Err(Hold::Overlap);
        }
        recorded.insert(aside, (relative, ids.ok_or(Hold::BadRecord)?));
    }
    let mut bound = Vec::new();
    let mut identities = HashSet::new();
    for claim in claims {
        let (parent, ids) = *recorded.get(&claim.aside).ok_or(Hold::BadRecord)?;
        if claim.ids != ids
            || ids.0 != entry.dev
            || claim.claim_ids.0 != entry.dev
            || claim.parent_ids.0 != entry.dev
        {
            return Err(Hold::Identity);
        }
        let dir_path = claim.claimed.parent().ok_or(Hold::BadPath)?;
        let dir = dir_path.file_name().ok_or(Hold::BadPath)?;
        let copy_rm = reserved_name(claim.copy_rm.as_deref(), ".ferric-rm-")?;
        let dir_rm = reserved_name(claim.dir_rm.as_deref(), ".ferric-rm-")?;
        let base = target.join(parent);
        let aside = claim.aside.file_name().ok_or(Hold::BadPath)?;
        if base.join(aside).as_os_str() != claim.aside.as_os_str()
            || base.join(dir).join(CLAIM_ENTRY).as_os_str() != claim.claimed.as_os_str()
        {
            return Err(Hold::BadPath);
        }
        if !identities.insert(ids)
            || !identities.insert(claim.claim_ids)
            || !names.insert(dir_path.to_owned())
            || !names.insert(base.join(dir_rm))
        {
            return Err(Hold::Overlap);
        }
        bound.push(BoundClaim {
            claim,
            parent,
            aside,
            dir,
            copy_rm,
            dir_rm,
        });
    }
    if names.iter().any(|path| {
        path.ancestors()
            .skip(1)
            .any(|ancestor| names.contains(ancestor))
    }) {
        return Err(Hold::Overlap);
    }
    Ok((version, bound))
}

fn inspect_claim(root: &Dir, bound: &BoundClaim<'_>, work: &mut Work) -> Result<Location, Hold> {
    let claim = bound.claim;
    let opened = (!bound.parent.as_os_str().is_empty())
        .then(|| cargo_lock_dir_on(root, bound.parent, claim.parent_ids.0))
        .transpose()?;
    let parent = opened.as_ref().unwrap_or(root);
    let before = parent.self_stat()?;
    if before.ids != claim.parent_ids {
        return Err(Hold::Identity);
    }
    let aside = parent.stat(bound.aside)?;
    let public = parent.stat(bound.dir)?;
    let private = parent.stat(bound.dir_rm)?;
    if public.is_some() && private.is_some() {
        return Err(Hold::UnexpectedEntry);
    }
    let mut location = Location::Gone;
    if let Some(stat) = public.or(private) {
        let name = if private.is_some() {
            bound.dir_rm
        } else {
            bound.dir
        };
        if !stat.is_dir || stat.ids != claim.claim_ids {
            return Err(Hold::Identity);
        }
        let (dir, opened_stat) = parent.child_owned_stat(name)?;
        if opened_stat != stat {
            return Err(Hold::Identity);
        }
        let mut entry = None;
        let listed = dir.visit_limited(1, &mut |child, _| {
            work.charge(1)?;
            entry = Some(child.to_owned());
            Ok(())
        });
        if work.exhausted {
            return Err(Hold::WorkLimit);
        }
        let (_, extra) = listed?;
        if extra || private.is_some() && entry.is_some() {
            return Err(Hold::UnexpectedEntry);
        }
        if let Some(child) = entry.as_deref() {
            if child != CLAIM_ENTRY && child != bound.copy_rm {
                return Err(Hold::UnexpectedEntry);
            }
            let copy = dir.stat(child)?.ok_or(Hold::Identity)?;
            if copy.ids != claim.ids || !(copy.is_file || copy.is_dir) {
                return Err(Hold::Identity);
            }
            location = if child == CLAIM_ENTRY {
                Location::Copy
            } else {
                Location::Private
            };
        } else if private.is_some() {
            location = Location::Private;
        } else if aside.is_none() {
            if dir.stat(OsStr::new(CLAIM_ENTRY))?.is_some() || dir.stat(bound.copy_rm)?.is_some() {
                return Err(Hold::UnexpectedEntry);
            }
            dir.sync()?;
        }
        if dir.self_stat()? != stat || parent.stat(name)? != Some(stat) {
            return Err(Hold::Identity);
        }
    }
    if let Some(stat) = aside {
        if location != Location::Gone {
            return Err(Hold::UnexpectedEntry);
        }
        if stat.ids != claim.ids || !(stat.is_file || stat.is_dir) {
            return Err(Hold::Identity);
        }
        location = Location::Aside;
    }
    if location == Location::Gone {
        parent.sync()?;
    }
    if parent.self_stat()? != before || ids_below(root, bound.parent)? != before.ids {
        return Err(Hold::Identity);
    }
    Ok(location)
}

fn classify_trim_claim(
    entry: &Entry,
    pending: &Pending,
    work: &mut Work,
) -> Result<Vec<Location>, Hold> {
    let (version, claims) = bind_claims(entry, pending, work)?;
    let root = Dir::open(&entry.target)?;
    let expected = (entry.dev, entry.ino);
    if root.self_stat()?.ids != expected {
        return Err(Hold::Identity);
    }
    let mut locations = Vec::new();
    for bound in claims {
        match inspect_claim(&root, &bound, work)? {
            Location::Aside => return Err(Hold::Aside),
            Location::Private => return Err(Hold::Private),
            location => locations.push(location),
        }
    }
    if Dir::open(&entry.target)?.self_stat()?.ids != expected {
        return Err(Hold::Identity);
    }
    if version == TrimClaimVersion::Unversioned && locations.contains(&Location::Copy) {
        return Err(Hold::Unversioned);
    }
    Ok(locations)
}

pub(super) fn recovery_hold(entry: &Entry, pending: &Pending, work: &mut Work) -> Option<String> {
    let Pending::Claiming { claims, .. } = pending else {
        return Some(Hold::BadRecord.reason().to_owned());
    };
    if claims.is_empty() {
        return Some("The trim claim has no recorded paths.".to_owned());
    }
    let mut paths = Vec::new();
    let reason = match classify_trim_claim(entry, pending, work) {
        Ok(locations) => {
            for (claim, location) in claims.iter().zip(locations) {
                if location == Location::Copy {
                    paths.push(claim.claimed.display().to_string());
                }
            }
            if paths.is_empty() {
                return None;
            }
            if paths.len() < claims.len() {
                "some paths remain"
            } else {
                "recovery does not delete claimed copies"
            }
        }
        Err(hold) => {
            if !matches!(
                hold,
                Hold::BadRecord | Hold::BadPath | Hold::Overlap | Hold::Mixed | Hold::WorkLimit
            ) {
                for claim in claims {
                    paths.push(claim.claimed.display().to_string());
                    if hold == Hold::Aside {
                        paths.push(claim.aside.display().to_string());
                    }
                    if hold == Hold::Private {
                        if let Some(name) = &claim.copy_rm {
                            paths.push(claim.claimed.with_file_name(name).display().to_string());
                        }
                        if let Some(name) = &claim.dir_rm {
                            paths.push(claim.aside.with_file_name(name).display().to_string());
                        }
                    }
                }
            }
            hold.reason()
        }
    };
    let details = if paths.is_empty() {
        String::new()
    } else {
        format!(" {}.", paths.join(", "))
    };
    Some(format!(
        "removal claim held: {reason}.{details} Do not delete or move these paths by hand."
    ))
}

#[cfg(test)]
mod tests;
