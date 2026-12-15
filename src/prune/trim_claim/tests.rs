use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{DirBuilderExt as _, symlink};
use std::path::{Path, PathBuf};

use super::{Entry, Hold, Location, Pending, Work, bind_claims, classify_trim_claim};
use crate::target::{RemovalClaim, ids, target_id};

fn claimed_entry(worktree: &Path) -> Entry {
    let target = worktree.join("target");
    let parent = target.join("debug/incremental");
    let original = parent.join("cache");
    let aside = parent.join(".cache.ferric-trim-fixed");
    let dir = parent.join(".ferric-claim-0123456789abcdef");
    let claimed = dir.join("copy");
    fs::create_dir_all(&parent).unwrap();
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    fs::create_dir(&claimed).unwrap();
    fs::write(claimed.join("data"), b"contents").unwrap();
    let (dev, ino) = ids(&target).unwrap();
    let copy_ids = ids(&claimed).unwrap();
    let previous = Pending::Trimming {
        items: vec![(original, aside.clone())],
        ids: vec![Some(copy_ids)],
    };
    let claim = RemovalClaim {
        aside,
        claimed,
        ids: copy_ids,
        parent_ids: ids(&parent).unwrap(),
        claim_ids: ids(&dir).unwrap(),
        copy_rm: Some(".ferric-rm-1111111111111111".into()),
        dir_rm: Some(".ferric-rm-2222222222222222".into()),
    };
    Entry {
        schema: 1,
        id: target_id(&target),
        target,
        worktree: worktree.into(),
        workspace: worktree.into(),
        repo: None,
        main_worktree: false,
        linked_worktree: true,
        standard: true,
        first_seen_ms: 1,
        reg_id: None,
        last_used_ms: 1,
        last_command: "build".into(),
        kache: false,
        rustc: None,
        dev,
        ino,
        state: "trimming".into(),
        generation: 0,
        pending: Some(Pending::Claiming {
            previous: Box::new(previous),
            claims: vec![claim],
        }),
    }
}

fn claims(entry: &mut Entry) -> &mut Vec<RemovalClaim> {
    let Some(Pending::Claiming { claims, .. }) = &mut entry.pending else {
        panic!("expected a claim")
    };
    claims
}

fn fixture() -> (tempfile::TempDir, Entry, RemovalClaim) {
    let temp = tempfile::tempdir().unwrap();
    let mut entry = claimed_entry(&temp.path().canonicalize().unwrap());
    let claim = claims(&mut entry)[0].clone();
    (temp, entry, claim)
}

type Snapshot = BTreeMap<PathBuf, ((u64, u64), Vec<u8>)>;

fn snapshot(path: &Path) -> Snapshot {
    let mut result = Snapshot::new();
    let kind = fs::symlink_metadata(path).unwrap().file_type();
    let data = if kind.is_dir() {
        for child in fs::read_dir(path).unwrap() {
            result.extend(snapshot(&child.unwrap().path()));
        }
        Vec::new()
    } else if kind.is_symlink() {
        fs::read_link(path)
            .unwrap()
            .as_os_str()
            .as_encoded_bytes()
            .to_vec()
    } else {
        fs::read(path).unwrap()
    };
    result.insert(path.into(), (ids(path).unwrap(), data));
    result
}

fn observe(entry: &Entry, limit: u64) -> Result<Vec<Location>, Hold> {
    let before = snapshot(&entry.worktree);
    let result = classify_trim_claim(
        entry,
        entry.pending.as_ref().unwrap(),
        &mut Work::new(limit),
    );
    assert_eq!(snapshot(&entry.worktree), before);
    result
}

#[test]
fn a_verified_copy_in_the_target_is_classified_as_copy() {
    let (_temp, entry, _) = fixture();
    let result = observe(&entry, 100);
    assert_eq!(
        result,
        Ok(vec![Location::Copy]),
        "expected one claimed copy"
    );
}

#[test]
fn a_verified_empty_directory_and_absent_names_are_gone() {
    let (_temp, entry, claim) = fixture();
    fs::rename(&claim.claimed, entry.worktree.join("saved")).unwrap();
    assert_eq!(observe(&entry, 100), Ok(vec![Location::Gone]));
    fs::rename(
        claim.claimed.parent().unwrap(),
        entry.worktree.join("empty"),
    )
    .unwrap();
    assert_eq!(observe(&entry, 100), Ok(vec![Location::Gone]));
}

#[test]
fn a_claim_requires_a_matching_trim_item() {
    let (_temp, mut entry, _) = fixture();
    claims(&mut entry)[0].aside.set_file_name("other");
    assert_eq!(observe(&entry, 100), Err(Hold::BadRecord));
    claims(&mut entry).clear();
    assert_eq!(observe(&entry, 100), Err(Hold::BadRecord));
}

#[test]
fn the_recorded_item_must_be_under_the_registered_target() {
    let (_temp, mut entry, _) = fixture();
    entry.target = entry.worktree.join("other");
    fs::create_dir(&entry.target).unwrap();
    entry.id = target_id(&entry.target);
    (entry.dev, entry.ino) = ids(&entry.target).unwrap();
    let before = snapshot(&entry.worktree);
    let bound = bind_claims(&entry, entry.pending.as_ref().unwrap(), &mut Work::new(100));
    assert_eq!(
        bound.map(|_| ()),
        Err(Hold::BadPath),
        "expected a target-relative item"
    );
    assert_eq!(snapshot(&entry.worktree), before);
    assert_eq!(observe(&entry, 100), Err(Hold::BadPath));
}

#[test]
fn claim_names_must_match_the_recorded_layout() {
    let (_temp, mut entry, claim) = fixture();
    claims(&mut entry)[0].claimed.set_file_name("other");
    assert_eq!(observe(&entry, 100), Err(Hold::BadPath));
    claims(&mut entry)[0].claimed = claim.claimed;
    claims(&mut entry)[0].dir_rm = Some("../other".into());
    assert_eq!(observe(&entry, 100), Err(Hold::BadPath));
}

#[test]
fn duplicate_claims_overlap() {
    let (_temp, mut entry, claim) = fixture();
    claims(&mut entry).push(claim);
    assert_eq!(observe(&entry, 100), Err(Hold::Overlap));
}

#[test]
fn the_target_parent_claim_and_copy_must_match() {
    let (_temp, entry, claim) = fixture();
    let dir = claim.claimed.parent().unwrap();
    for path in [
        entry.target.as_path(),
        dir.parent().unwrap(),
        dir,
        &claim.claimed,
    ] {
        let saved = entry.worktree.join("saved");
        fs::rename(path, &saved).unwrap();
        fs::create_dir(path).unwrap();
        assert_eq!(observe(&entry, 100), Err(Hold::Identity));
        fs::remove_dir(path).unwrap();
        fs::rename(saved, path).unwrap();
    }
}

#[test]
fn a_link_is_not_the_recorded_copy() {
    let (_temp, entry, claim) = fixture();
    let saved = entry.target.join("saved");
    fs::rename(&claim.claimed, &saved).unwrap();
    symlink(saved, &claim.claimed).unwrap();
    assert_eq!(
        observe(&entry, 100),
        Err(Hold::Identity),
        "expected the entry itself"
    );
}

#[test]
fn a_missing_parent_leaves_the_location_unknown() {
    let (_temp, entry, claim) = fixture();
    fs::rename(claim.aside.parent().unwrap(), entry.worktree.join("saved")).unwrap();
    assert_eq!(
        observe(&entry, 100),
        Err(Hold::ReadError),
        "expected a parent read error"
    );
}

#[test]
fn the_directory_listing_uses_the_shared_budget() {
    let (_temp, entry, _) = fixture();
    assert_eq!(observe(&entry, 0), Err(Hold::WorkLimit));
    assert_eq!(
        observe(&entry, 2),
        Err(Hold::WorkLimit),
        "expected a bounded listing"
    );
    assert_eq!(observe(&entry, 3), Ok(vec![Location::Copy]));
}

#[test]
fn an_aside_stays_held() {
    let (_temp, entry, claim) = fixture();
    fs::rename(&claim.claimed, &claim.aside).unwrap();
    assert_eq!(observe(&entry, 100), Err(Hold::Aside));
}

#[test]
fn both_private_names_stay_held() {
    let (_temp, entry, claim) = fixture();
    let dir = claim.claimed.parent().unwrap();
    let private = dir.join(claim.copy_rm.unwrap());
    fs::rename(&claim.claimed, &private).unwrap();
    assert_eq!(observe(&entry, 100), Err(Hold::Private));
    fs::rename(private, entry.worktree.join("saved")).unwrap();
    fs::rename(dir, dir.with_file_name(claim.dir_rm.unwrap())).unwrap();
    assert_eq!(observe(&entry, 100), Err(Hold::Private));
}

#[test]
fn one_unexpected_entry_holds_the_whole_batch() {
    let (_temp, mut entry, mut second) = fixture();
    let parent = second.aside.parent().unwrap().to_owned();
    let dir = parent.join(".ferric-claim-3333333333333333");
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    second.aside = parent.join(".other.ferric-trim-fixed");
    second.claimed = dir.join("copy");
    fs::write(&second.claimed, b"other").unwrap();
    second.ids = ids(&second.claimed).unwrap();
    second.claim_ids = ids(&dir).unwrap();
    second.dir_rm = Some(".ferric-rm-4444444444444444".into());
    let Some(Pending::Claiming { previous, .. }) = &mut entry.pending else {
        unreachable!()
    };
    let Pending::Trimming { items, ids } = previous.as_mut() else {
        unreachable!()
    };
    items.push((parent.join("other"), second.aside.clone()));
    ids.push(Some(second.ids));
    claims(&mut entry).push(second);
    assert_eq!(
        observe(&entry, 100),
        Ok(vec![Location::Copy, Location::Copy])
    );
    fs::write(dir.join("extra"), b"extra").unwrap();
    assert_eq!(
        observe(&entry, 100),
        Err(Hold::UnexpectedEntry),
        "expected the whole batch to stay held"
    );
    claims(&mut entry).reverse();
    assert_eq!(observe(&entry, 100), Err(Hold::UnexpectedEntry));
}
