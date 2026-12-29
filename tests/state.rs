//! Shared state that a sandboxed process could write. For each
//! path a build writes in a pool directory, `targets/` or `leases/`, a
//! symlink (or a directory symlink) is planted to a canary. A heavy build
//! must leave the canary unchanged, and either refuse or carry on.

mod common;

use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use common::Sandbox;
use ferric::home::Pool;
use ferric::lease::ProbeState;
use ferric::slots;

const CANARY: &str = "canary: do not touch\n";

fn canary(sb: &Sandbox) -> std::path::PathBuf {
    let path = sb.root.join("canary");
    fs::write(&path, CANARY).unwrap();
    path
}

fn unchanged(path: &Path) -> bool {
    fs::read_to_string(path).is_ok_and(|text| text == CANARY)
}

/// Makes the sandbox's workspace a git checkout, so its target is
/// registered (a registry record and a lease).
fn checkout(sb: &Sandbox) {
    let cargo = sb.root.join("real/cargo");
    let build = fs::read_to_string(&cargo).unwrap();
    let metadata = r#"#!/bin/sh
case " $* " in *" metadata "*)
    if [ -n "$COUNT_PROBES" ]; then echo probe >> "$LOG"; fi
    case "$FAKE_METADATA" in
        fail) exit 1 ;;
        omit) echo '{}' ;;
        split) echo "{\"workspace_root\":\"$PWD\",\"target_directory\":\"$PWD/target\",\"build_directory\":\"$BUILD_PATH\"}" ;;
        *) echo "{\"workspace_root\":\"$PWD\",\"target_directory\":\"$PWD/target\"}" ;;
    esac
    exit 0 ;;
esac
"#;
    common::write_script(&cargo, &[metadata, &build].concat());
    let ws = sb.root.join("ws");
    for args in [
        &["init", "-q"][..],
        &["add", "-A"][..],
        &[
            "-c",
            "user.email=t@t",
            "-c",
            "user.name=t",
            "commit",
            "-qm",
            "init",
        ][..],
    ] {
        let status = std::process::Command::new("git")
            .args(args)
            .current_dir(&ws)
            .stdout(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }
}

fn plant(link: &Path, to: &Path) {
    let _ = fs::remove_file(link);
    std::os::unix::fs::symlink(to, link).unwrap();
}

#[test]
fn a_symlinked_ledger_owner_is_never_written_through() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let canary = canary(&sb);
    plant(&sb.pool(Pool::Build).join("ledger.owner"), &canary);
    let mut run = sb.cargo(&["build"], &[]);
    let code = run.wait();
    assert!(unchanged(&canary), "the build wrote through ledger.owner");
    assert_eq!(code, Some(0), "{}", run.stderr());
}

#[test]
fn a_symlinked_slot_file_is_never_written_through() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let canary = canary(&sb);
    plant(&sb.pool(Pool::Build).join("slot-0"), &canary);
    let mut run = sb.cargo(&["build"], &[]);
    let code = run.wait();
    assert!(
        unchanged(&canary),
        "the build wrote a slot record through slot-0"
    );
    // It refuses: the pool's only slot isn't a regular file of this user.
    assert_ne!(code, Some(0), "{}", run.stderr());
    assert!(sb.log_lines().is_empty(), "the build ran without a slot");
}

#[test]
fn a_symlinked_waiting_directory_is_never_written_into() {
    // The build waits for the only slot, so it records itself as waiting.
    // `waiting/` is a symlink to another directory: nothing may land there,
    // and the build still runs once the slot is free (waiter records are
    // for display only).
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let elsewhere = sb.root.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    let waiting = sb.pool(Pool::Build).join("waiting");
    fs::remove_dir_all(&waiting).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &waiting).unwrap();
    let slot = sb.hold_build_slot();
    let mut run = sb.cargo(&["build"], &[]);
    std::thread::sleep(std::time::Duration::from_millis(800));
    assert_eq!(
        fs::read_dir(&elsewhere).unwrap().count(),
        0,
        "a waiter record landed outside the pool"
    );
    drop(slot);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(sb.log_lines(), vec!["ran"]);
}

#[test]
fn a_symlinked_pool_directory_is_refused() {
    // The pool directory itself is a symlink to a directory that looks
    // like a pool. Never granted (its parent `slots/` isn't), but if it is
    // ever replaced, the build must not use what it points to.
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let pool = sb.pool(Pool::Build);
    let copy = sb.root.join("pool-copy");
    fs::rename(&pool, &copy).unwrap();
    std::os::unix::fs::symlink(&copy, &pool).unwrap();
    let owner = copy.join("ledger.owner");
    let _ = fs::remove_file(&owner);
    let mut run = sb.cargo(&["build"], &[]);
    let code = run.wait();
    assert_ne!(code, Some(0), "{}", run.stderr());
    assert!(
        !owner.exists(),
        "the build took the ledger behind a symlink"
    );
    assert!(sb.log_lines().is_empty());
}

#[test]
fn a_symlinked_lease_file_is_never_opened_through() {
    // A managed target's lease file is a symlink to a path that doesn't
    // exist. Opening it with `O_CREAT` through the link would make that
    // file, anywhere. The build must not, and refuses its lease instead.
    let sb = Sandbox::new(1, r#"mkdir -p "$PWD/target/debug"; echo ran >> "$LOG""#);
    checkout(&sb);
    let mut first = sb.cargo(&["build"], &[]);
    assert_eq!(first.wait(), Some(0), "{}", first.stderr());
    let leases = sb.home().leases_dir();
    let Some(lease) = fs::read_dir(&leases)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x == "lock"))
    else {
        panic!("the first build took no lease");
    };
    let made = sb.root.join("made-through-the-lease");
    plant(&lease, &made);
    let mut run = sb.cargo(&["build"], &[]);
    let _ = run.wait();
    assert!(!made.exists(), "the lease was opened through a symlink");
}

#[test]
fn a_symlinked_ledger_lock_is_never_opened_through() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let made = sb.root.join("made-through-the-ledger");
    plant(&sb.pool(Pool::Build).join("ledger.lock"), &made);
    let mut run = sb.cargo(&["build"], &[]);
    let code = run.wait();
    assert!(!made.exists(), "the ledger was opened through a symlink");
    assert_ne!(code, Some(0), "{}", run.stderr());
}

#[test]
fn a_symlinked_registry_file_is_never_read_or_written_through() {
    let sb = Sandbox::new(1, r#"mkdir -p "$PWD/target/debug"; echo ran >> "$LOG""#);
    checkout(&sb);
    let mut first = sb.cargo(&["build"], &[]);
    assert_eq!(first.wait(), Some(0), "{}", first.stderr());
    let targets = sb.home().targets_dir();
    let Some(record) = fs::read_dir(&targets)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x == "json"))
    else {
        panic!("the first build registered no target");
    };
    let canary = canary(&sb);
    plant(&record, &canary);
    let mut run = sb.cargo(&["build"], &[]);
    let _ = run.wait();
    assert!(
        unchanged(&canary),
        "the registry was written through a symlink"
    );
}

#[test]
fn a_record_of_an_unknown_kind_survives_a_build_and_an_absent_one_is_registered() {
    // Only the build call creates the target: the probes before it must not.
    let sb = Sandbox::new(
        1,
        r#"if [ "$1" = build ]; then mkdir -p "$PWD/target/debug"; fi; echo ran >> "$LOG""#,
    );
    checkout(&sb);
    let targets = sb.home().targets_dir();
    let find = || {
        fs::read_dir(&targets)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .find(|p| p.extension().is_some_and(|x| x == "json"))
    };
    // A genuinely absent entry is registered by a build.
    assert!(find().is_none());
    let mut first = sb.cargo(&["build"], &[]);
    assert_eq!(first.wait(), Some(0), "{}", first.stderr());
    let record = find().expect("the first build registered the target");
    let before = use_stamp(&sb, &record);
    // The entry now carries a record kind that this ferric does not know.
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    value["pending"] = serde_json::json!({ "kind": "a_future_kind", "items": [] });
    let future = serde_json::to_vec(&value).unwrap();
    put_record(&record, &future);
    let mut run = sb.cargo(&["build"], &[]);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    // The build ran, and the entry is byte for byte what it was.
    assert_eq!(
        fs::read(&record).unwrap(),
        future,
        "the build rewrote a record that it could not decode"
    );
    // The event says why in fixed words: no text from the record, no system
    // error text.
    let events = fs::read_to_string(sb.home().events_path()).unwrap_or_default();
    assert!(events.contains("registry.unreadable"), "{events}");
    assert!(!events.contains("a_future_kind"), "{events}");
    assert_eq!(use_stamp(&sb, &record), before + 1);
    // A damaged file is kept too.
    put_record(&record, b"{ not json");
    let mut again = sb.cargo(&["build"], &[]);
    assert_eq!(again.wait(), Some(0), "{}", again.stderr());
    assert_eq!(
        fs::read(&record).unwrap(),
        b"{ not json",
        "a damaged record was rewritten"
    );
    assert_eq!(use_stamp(&sb, &record), before + 2);
    let target = sb.root.join("ws/target");
    fs::remove_dir_all(&target).unwrap();
    let mut rebuild = sb.cargo(&["build"], &[]);
    assert_eq!(rebuild.wait(), Some(0), "{}", rebuild.stderr());
    assert!(target.join(ferric::target::MARKER).is_file());
    assert_kept_registration(&record, b"{ not json");
    assert_eq!(use_stamp(&sb, &record), before + 4);
}

#[test]
fn an_unreadable_use_counter_is_not_replaced_and_does_not_refuse_the_build() {
    for directory in [false, true] {
        let sb = Sandbox::new(1, r#"echo "$1" >> "$LOG""#);
        let (record, winner) = registration_winner(&sb, false);
        put_record(&record, winner);
        let stamp = record.with_extension("use");
        let registry = ferric::fsat::Dir::open(stamp.parent().unwrap()).unwrap();
        let name = stamp.file_name().unwrap();
        let bad_text = b"not a count\n";
        if directory {
            registry.unlink(name).unwrap();
            registry.make_child(name).unwrap();
        } else {
            put_record(&stamp, bad_text);
        }
        let mut run = sb.cargo(&["build"], &[]);
        assert_eq!(run.wait(), Some(0), "{}", run.stderr());
        assert_eq!(
            sb.log_lines()
                .iter()
                .filter(|line| *line == "build")
                .count(),
            2,
            "{:?}",
            sb.log_lines()
        );
        if directory {
            assert!(registry.stat(name).unwrap().unwrap().is_dir);
        } else {
            assert_eq!(
                registry.read_text(name).unwrap().unwrap().as_bytes(),
                bad_text
            );
        }
        let events = fs::read_to_string(sb.home().events_path()).unwrap();
        let uses: Vec<serde_json::Value> = events
            .lines()
            .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
            .filter(|event| event["kind"] == "registry.use_unreadable")
            .collect();
        assert_eq!(uses.len(), 1, "{events}");
        let mut event = uses.into_iter().next().unwrap();
        for key in ["schema", "ts_ms", "pid", "kind"] {
            event.as_object_mut().unwrap().remove(key);
        }
        assert_eq!(
            event,
            serde_json::json!({ "why": "the use counter can't be read" })
        );
    }
}

#[test]
fn full_registry_reports_the_file_and_its_free_space() {
    let sb = Sandbox::new(1, r#"echo "$1" >> "$LOG""#);
    checkout(&sb);
    let targets = sb.home().targets_dir();
    let id = ferric::target::target_id(&sb.root.join("ws/target"));
    let free = sb.root.join("free");
    let readings = format!("/ 10995116277760\n{} 536870912\n", targets.display());
    fs::write(&free, readings).unwrap();
    let mut run = sb.cargo(
        &["build"],
        &[
            ("FERRIC_TEST_FAULT", "registry-disk-full"),
            ("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap()),
        ],
    );
    assert_eq!(run.wait(), Some(87), "{}", run.stderr());
    let path = targets.join(format!("{id}.json"));
    let error = std::io::Error::from_raw_os_error(libc::ENOSPC);
    let expected = format!("{}: {error} (0.5 GiB free)", path.display());
    let stderr = run.stderr();
    assert!(stderr.contains(&expected), "{stderr}");
    assert!(!sb.log_lines().iter().any(|line| line == "build"));
}

#[test]
fn a_registry_directory_that_cannot_be_opened_refuses_the_build() {
    // The registry directory becomes a symlink: it can't be opened (no link is
    // followed), and that is not an undecodable record. The next build is
    // refused before it runs, as before, and nothing is written behind the link.
    let sb = Sandbox::new(1, r#"mkdir -p "$PWD/target/debug"; echo ran >> "$LOG""#);
    checkout(&sb);
    let mut first = sb.cargo(&["build"], &[]);
    assert_eq!(first.wait(), Some(0), "{}", first.stderr());
    let registry = sb.home().targets_dir();
    let behind = sb.root.join("behind-the-registry-link");
    fs::create_dir_all(&behind).unwrap();
    fs::rename(&registry, sb.root.join("registry-moved")).unwrap();
    std::os::unix::fs::symlink(&behind, &registry).unwrap();
    let mut run = sb.cargo(&["build"], &[]);
    let code = run.wait();
    assert_ne!(code, Some(0), "{}", run.stderr());
    let stderr = run.stderr();
    assert!(stderr.contains(registry.to_str().unwrap()), "{stderr}");
    assert!(
        stderr.contains("refusing to build"),
        "the build was not refused: {stderr}"
    );
    let written: Vec<_> = fs::read_dir(&behind).unwrap().flatten().collect();
    assert!(
        written.is_empty(),
        "something was written behind the registry link"
    );
}

/// Writes the registry entry `record` through the registry directory's open
/// descriptor (shared state is never written by path).
fn put_record(record: &Path, bytes: impl AsRef<[u8]>) {
    ferric::fsat::Dir::open(record.parent().unwrap())
        .unwrap()
        .write_atomic(record.file_name().unwrap(), bytes.as_ref(), false)
        .unwrap();
}

fn remove_record(record: &Path) {
    ferric::fsat::Dir::open(record.parent().unwrap())
        .unwrap()
        .unlink(record.file_name().unwrap())
        .unwrap();
}

fn assert_kept_registration(record: &Path, winner: impl AsRef<[u8]>) {
    assert_eq!(
        fs::read(record).unwrap(),
        winner.as_ref(),
        "the build changed the other registration"
    );
}

fn use_stamp(sb: &Sandbox, record: &Path) -> u64 {
    let stamp = record.with_extension("use");
    ferric::fsat::Dir::open(&sb.home().targets_dir())
        .unwrap()
        .read_text(stamp.file_name().unwrap())
        .unwrap()
        .map_or(0, |text| text.trim().parse().unwrap())
}

/// The registry's one entry file, after a first build registered the target.
fn registered(sb: &Sandbox) -> std::path::PathBuf {
    fs::read_dir(sb.home().targets_dir())
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().is_some_and(|x| x == "json"))
        .expect("the first build registered the target")
}

#[test]
fn the_unreadable_event_has_exactly_one_fixed_field() {
    let sb = Sandbox::new(1, r#"mkdir -p "$PWD/target/debug"; echo ran >> "$LOG""#);
    checkout(&sb);
    let mut first = sb.cargo(&["build"], &[]);
    assert_eq!(first.wait(), Some(0), "{}", first.stderr());
    put_record(&registered(&sb), b"{ not json");
    let mut run = sb.cargo(&["build"], &[]);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    let events = fs::read_to_string(sb.home().events_path()).unwrap_or_default();
    let line = events
        .lines()
        .find(|l| l.contains("\"registry.unreadable\""))
        .unwrap_or_else(|| panic!("no event: {events}"));
    let mut value: serde_json::Value = serde_json::from_str(line).unwrap();
    // The standard envelope is not part of the payload.
    let map = value.as_object_mut().unwrap();
    for key in ["schema", "ts_ms", "pid", "kind"] {
        map.remove(key);
    }
    assert_eq!(
        value,
        serde_json::json!({ "why": "the record can't be decoded" }),
        "the event carries more than the fixed reason"
    );
}

#[test]
fn a_record_that_appears_between_the_lookup_and_the_publish_is_kept() {
    let sb = Sandbox::new(1, r#"mkdir -p "$PWD/target/debug"; echo ran >> "$LOG""#);
    checkout(&sb);
    let mut first = sb.cargo(&["build"], &[]);
    assert_eq!(first.wait(), Some(0), "{}", first.stderr());
    // The entry is gone: the next build finds "absent" and publishes a first
    // registration. Another writer's record appears in between.
    let record = registered(&sb);
    remove_record(&record);
    let pauses = sb.root.join("pauses-publish");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("target.record-before-publish:{}", pauses.display());
    let mut run = sb.cargo(&["build"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(
        common::wait_until(std::time::Duration::from_secs(20), || pauses
            .join("target.record-before-publish.reached")
            .exists()),
        "the build never got to the publish"
    );
    let future = br#"{"schema":1,"pending":{"kind":"a_future_kind","items":[]}}"#.to_vec();
    put_record(&record, &future);
    fs::write(pauses.join("target.record-before-publish.go"), "").unwrap();
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(
        fs::read(&record).unwrap(),
        future,
        "a first registration replaced a record that appeared before it was published"
    );
}

#[test]
fn a_decodable_registration_that_appears_before_the_publish_keeps_its_fields() {
    let sb = Sandbox::new(1, r#"mkdir -p "$PWD/target/debug"; echo ran >> "$LOG""#);
    checkout(&sb);
    let mut first = sb.cargo(&["build"], &[]);
    assert_eq!(first.wait(), Some(0), "{}", first.stderr());
    let record = registered(&sb);
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    remove_record(&record);
    let pauses = sb.root.join("pauses-publish-decodable");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("target.record-before-publish:{}", pauses.display());
    let mut run = sb.cargo(&["build"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(
        common::wait_until(std::time::Duration::from_secs(20), || pauses
            .join("target.record-before-publish.reached")
            .exists()),
        "the build never got to the publish"
    );
    // Another writer publishes a registration that this ferric can decode:
    // it differs from the one this build would write.
    value["last_command"] = serde_json::json!("a registration that won the race");
    value["generation"] = serde_json::json!(7);
    let winner = serde_json::to_vec(&value).unwrap();
    put_record(&record, &winner);
    fs::write(pauses.join("target.record-before-publish.go"), "").unwrap();
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_kept_registration(&record, winner);
}

#[test]
fn registration_publish_conflict_bumps_only_the_use_stamp() {
    let sb = Sandbox::new(1, r#"echo "$1" >> "$LOG""#);
    let (record, winner) = registration_winner(&sb, false);
    let mut winner: serde_json::Value = serde_json::from_str(&winner).unwrap();
    winner["last_used_ms"] = serde_json::json!(1);
    winner["pending"] = serde_json::json!({"kind": "trimming", "items": [], "ids": []});
    winner["extra"] = serde_json::json!({"note": "keep unknown fields"});
    check_publish_conflict(&sb, &record, &serde_json::to_vec(&winner).unwrap());
}

#[test]
fn registration_unknown_large_integer_stays_exact() {
    let sb = Sandbox::new(1, r#"echo "$1" >> "$LOG""#);
    let (record, winner) = registration_winner(&sb, false);
    let mut winner: serde_json::Value = serde_json::from_str(&winner).unwrap();
    winner["last_used_ms"] = serde_json::json!(1);
    let winner = winner.to_string();
    let winner = format!(
        r#"{},"extra":18446744073709551617}}"#,
        winner.strip_suffix('}').unwrap()
    );
    check_publish_conflict(&sb, &record, winner.as_bytes());
}

fn check_publish_conflict(sb: &Sandbox, record: &Path, winner: &[u8]) {
    let pauses = sb.root.join("pauses");
    fs::create_dir(&pauses).unwrap();
    let point = "target.record-before-publish";
    let spec = format!("{point}:{}", pauses.display());
    let mut run = sb.cargo(&["build"], &[("FERRIC_TEST_PAUSE", &spec)]);
    wait_for_record_pause(&pauses, point);
    put_record(record, winner);
    let before = use_stamp(sb, record);
    fs::write(pauses.join(format!("{point}.go")), "").unwrap();
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_kept_registration(record, winner);
    assert_eq!(use_stamp(sb, record), before + 1);
}

#[test]
fn a_build_directory_matching_a_guess_still_checks_registered_descendants() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    checkout(&sb);
    let env = [
        ("FAKE_METADATA", "fail"),
        ("CARGO_BUILD_BUILD_DIR", "target"),
    ];
    let mut clear = sb.cargo(&["build"], &env);
    assert_eq!(clear.wait(), Some(0), "a guess does not contain itself");
    fs::create_dir(sb.root.join("ws/target/child")).unwrap();
    let mut child = sb.cargo(&["build", "--target-dir", "target/child"], &[]);
    assert_eq!(child.wait(), Some(0), "{}", child.stderr());
    let mut run = sb.cargo(&["build"], &env);
    assert_eq!(run.wait(), Some(87), "a guess hid a registered descendant");
    assert!(run.stderr().contains("overlaps registered target"));
    assert_eq!(sb.log_lines(), ["ran", "ran"]);
}

#[test]
fn a_parent_component_cannot_hide_a_build_directory_symlink() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    checkout(&sb);
    let workspace = sb.root.join("ws");
    plant(&workspace.join("alias"), &workspace.join("target"));
    let mut run = sb.cargo(
        &["build"],
        &[
            ("FAKE_METADATA", "fail"),
            ("CARGO_BUILD_BUILD_DIR", "alias/../out"),
        ],
    );
    assert_eq!(run.wait(), Some(87), "parent component hid a symlink");
    assert!(run.stderr().contains("symlink"));
    assert!(sb.log_lines().is_empty());
    plant(&sb.root.join("above"), &workspace);
    let alias = sb.root.join("above/target/../out");
    let mut allowed = sb.cargo(
        &["build"],
        &[
            ("FAKE_METADATA", "fail"),
            ("CARGO_BUILD_BUILD_DIR", alias.to_str().unwrap()),
        ],
    );
    assert_eq!(allowed.wait(), Some(0), "{}", allowed.stderr());
}

#[test]
fn a_symlinked_git_entry_blocks_a_nested_build_directory() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    checkout(&sb);
    let nested = sb.root.join("ws/nested");
    fs::create_dir(&nested).unwrap();
    plant(&nested.join(".git"), &sb.root.join("missing"));
    let mut run = sb.cargo(
        &["build"],
        &[("FAKE_METADATA", "split"), ("BUILD_PATH", "nested/out")],
    );
    assert_eq!(run.wait(), Some(87), "ignored symlinked git entry");
    assert!(run.stderr().contains("belongs to worktree"));
    assert!(sb.log_lines().is_empty());
}

#[test]
fn metadata_selects_the_effective_build_directory_before_validation() {
    use ferric::layout::{Resolved, resolve_target};

    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    checkout(&sb);
    let workspace = sb.root.join("ws");
    let resolve = |reported: Option<&str>, fallback: &str, config: bool| {
        let mut args = vec!["build".into()];
        if config {
            args.push("--config=build.build-dir='configured'".into());
        }
        let mut probe = vec![("CARGO_BUILD_BUILD_DIR".into(), fallback.into())];
        if let Some(dir) = reported {
            probe.push(("FAKE_METADATA".into(), "split".into()));
            probe.push(("BUILD_PATH".into(), dir.into()));
        }
        resolve_target(
            &workspace,
            &args,
            &|key| (key == "CARGO_BUILD_BUILD_DIR").then(|| fallback.into()),
            &sb.root.join("real/cargo"),
            &probe,
        )
    };
    let selected = |answer| {
        let Resolved::Target(layout) = answer else {
            panic!("expected a resolved layout")
        };
        layout.build_dir.map(|dir| dir.path)
    };
    let populated = resolve(Some("out"), "", false);
    assert!(
        matches!(populated, Resolved::Target(_)),
        "unused empty fallback vetoed metadata"
    );
    assert_eq!(selected(populated), Some(workspace.join("out")));
    assert!(matches!(resolve(None, "", false), Resolved::Unresolved(_)));
    assert_eq!(
        selected(resolve(None, "env", false)),
        Some(workspace.join("env"))
    );
    let target = workspace.join("target");
    assert_eq!(selected(resolve(target.to_str(), "env", false)), None);
    assert_eq!(
        selected(resolve(Some("configured"), "env", true)),
        Some(workspace.join("configured"))
    );
    assert_eq!(selected(resolve(None, "env", true)), None);
    assert!(matches!(
        resolve(None, "{workspace-root}/out", false),
        Resolved::Unresolved(_)
    ));
}

#[test]
fn build_dir_fallback_checks_the_environment_even_with_an_explicit_target() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    checkout(&sb);
    let mut omitted = sb.cargo(&["build"], &[("CARGO_BUILD_BUILD_DIR", "../outside")]);
    assert_eq!(
        omitted.wait(),
        Some(87),
        "lost build directory omitted by metadata"
    );
    let mut outside = sb.cargo(
        &["build", "--target-dir", "out"],
        &[
            ("FAKE_METADATA", "fail"),
            ("CARGO_BUILD_BUILD_DIR", "../outside"),
        ],
    );
    assert_eq!(
        outside.wait(),
        Some(87),
        "explicit target lost the build directory"
    );
    assert!(outside.stderr().contains("outside-worktree"));
    for args in [&["build"][..], &["build", "--target-dir", "out"]] {
        let mut empty = sb.cargo(
            args,
            &[("FAKE_METADATA", "fail"), ("CARGO_BUILD_BUILD_DIR", "")],
        );
        assert_eq!(empty.wait(), Some(87));
        assert!(
            empty.stderr().contains("build directory is empty"),
            "empty build directory became cwd"
        );
    }
    assert!(sb.log_lines().is_empty());
}

fn refuse_build_dir(sb: &Sandbox, dir: &str, why: &str) {
    let mut run = sb.cargo(
        &["build"],
        &[("FAKE_METADATA", "split"), ("BUILD_PATH", dir)],
    );
    assert_eq!(run.wait(), Some(87), "accepted build directory: {why}");
    let stderr = run.stderr();
    assert!(
        stderr.contains("build directory") && stderr.contains(why),
        "{stderr}"
    );
    let path: std::path::PathBuf = sb.root.join("ws").join(dir).components().collect();
    assert!(stderr.contains(path.to_str().unwrap()), "{stderr}");
}

#[test]
fn separate_build_directories_obey_target_path_and_marker_checks() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    checkout(&sb);
    let workspace = sb.root.join("ws");
    let build = workspace.join("build-out");
    fs::create_dir(&build).unwrap();
    plant(&workspace.join("alias"), &workspace.join("target"));
    fs::create_dir_all(workspace.join("nested/.git")).unwrap();
    for (dir, why) in [
        ("../outside", "outside-worktree"),
        ("alias/", "symlink"),
        ("alias/subdir", "symlink"),
        (".", "source"),
        ("..", "source"),
        ("nested", "source"),
        ("nested/out", "belongs to worktree"),
        ("target/debug/incremental/cache", "in-incremental"),
    ] {
        refuse_build_dir(&sb, dir, why);
    }
    let marker = build.join(ferric::target::MARKER);
    let moved = serde_json::json!({"schema":1,"target":workspace,"id":"old","created_ms":0});
    fs::write(&marker, moved.to_string()).unwrap();
    refuse_build_dir(&sb, "build-out", "moved or copied");
    fs::write(&marker, "{").unwrap();
    refuse_build_dir(&sb, "build-out", "unreadable marker");
    assert!(sb.log_lines().is_empty());
    assert!(
        !workspace
            .join("target")
            .join(ferric::target::MARKER)
            .exists()
    );
}

#[test]
fn separate_build_directories_cannot_overlap_another_registration() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    checkout(&sb);
    let workspace = sb.root.join("ws");
    fs::create_dir_all(workspace.join("other/output")).unwrap();
    let mut first = sb.cargo(&["build", "--target-dir", "other/output"], &[]);
    assert_eq!(first.wait(), Some(0), "{}", first.stderr());
    for dir in ["other/output", "other/output/subdir", "other"] {
        refuse_build_dir(&sb, dir, "overlaps registered target");
    }
    let mut parent = sb.cargo(
        &["build", "--target-dir", "out/artifacts"],
        &[("FAKE_METADATA", "split"), ("BUILD_PATH", "out")],
    );
    assert_eq!(
        parent.wait(),
        Some(87),
        "build directory contains the target"
    );
    assert!(parent.stderr().contains("contains the target"));
    put_record(&sb.home().targets_dir().join("broken.json"), "{");
    refuse_build_dir(&sb, "separate", "targets registry");
    assert_eq!(sb.log_lines(), ["ran"]);
}

#[test]
fn separate_build_directories_are_not_marked_or_registered() {
    let sb = Sandbox::new(1, r#"mkdir -p "$BUILD_PATH""#);
    checkout(&sb);
    let workspace = sb.root.join("ws");
    for dir in ["build-out", "target/check", "target"] {
        let mut run = sb.cargo(
            &["build"],
            &[("FAKE_METADATA", "split"), ("BUILD_PATH", dir)],
        );
        assert_eq!(run.wait(), Some(0), "{}", run.stderr());
        let entries = ferric::target::list(&sb.home());
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].target, workspace.join("target"));
        let marker = workspace.join(dir).join(ferric::target::MARKER);
        assert_eq!(marker.exists(), dir == "target");
    }
}

#[test]
fn build_directory_substitution_while_waiting_for_the_lease_is_refused() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    checkout(&sb);
    let pauses = sb.root.join("pauses");
    fs::create_dir(&pauses).unwrap();
    let point = "lease.acquired";
    let spec = format!("{point}:{}", pauses.display());
    let mut run = sb.cargo(
        &["build"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FAKE_METADATA", "split"),
            ("BUILD_PATH", "build-out"),
        ],
    );
    wait_for_record_pause(&pauses, point);
    plant(&sb.root.join("ws/build-out"), &sb.root.join("ws/target"));
    fs::write(pauses.join(format!("{point}.go")), "").unwrap();
    assert_eq!(
        run.wait(),
        Some(87),
        "missed late build directory substitution"
    );
    assert!(run.stderr().contains("symlink"));
    assert!(sb.log_lines().is_empty());
}

#[test]
fn output_claims_block_overlapping_build_directories_until_release() {
    let sb = Sandbox::new(2, r#"echo ran >> "$LOG""#);
    checkout(&sb);
    fs::create_dir_all(sb.root.join("ws/shared/cache/debug/.fingerprint")).unwrap();
    let point = "launch.before-fork";
    let spec = format!("{point}:{}", sb.root.display());
    let mut first = sb.cargo(
        &["build", "--target-dir", "one"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("CARGO_BUILD_BUILD_DIR", "shared/cache"),
        ],
    );
    wait_for_record_pause(&sb.root, point);
    let mut same = sb.cargo(
        &["build", "--target-dir", "one"],
        &[("CARGO_BUILD_BUILD_DIR", "different")],
    );
    assert_eq!(same.wait(), Some(0), "{}", same.stderr());
    for dir in ["shared/cache", "shared", "shared/cache/sub"] {
        let mut other = sb.cargo(
            &["build", "--target-dir", "two"],
            &[("CARGO_BUILD_BUILD_DIR", dir)],
        );
        assert_eq!(other.wait(), Some(87), "concurrent build overlap: {dir}");
        assert!(other.stderr().contains("overlaps active output"));
    }
    let mut reuse = sb.cargo(
        &["build", "--target-dir", "two"],
        &[("CARGO_BUILD_BUILD_DIR", "different")],
    );
    assert_eq!(reuse.wait(), Some(0), "a finished sibling blocked reuse");
    fs::write(sb.root.join(format!("{point}.go")), "").unwrap();
    assert_eq!(first.wait(), Some(0), "{}", first.stderr());
    let mut next = sb.cargo(
        &["build", "--target-dir", "two"],
        &[("CARGO_BUILD_BUILD_DIR", "shared")],
    );
    assert_eq!(next.wait(), Some(0), "stale claim blocked reuse");
}

#[test]
fn an_active_build_directory_blocks_a_later_target() {
    let sb = Sandbox::new(2, r#"echo ran >> "$LOG""#);
    checkout(&sb);
    fs::create_dir_all(sb.root.join("ws/target/bd/debug/.fingerprint")).unwrap();
    let point = "launch.before-fork";
    let spec = format!("{point}:{}", sb.root.display());
    let mut first = sb.cargo(
        &["build", "--target-dir", "custom"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("CARGO_BUILD_BUILD_DIR", "target/bd"),
        ],
    );
    wait_for_record_pause(&sb.root, point);
    let mut later = sb.cargo(&["build"], &[]);
    assert_eq!(
        later.wait(),
        Some(87),
        "target ignored an active build directory"
    );
    assert!(later.stderr().contains("overlaps active output"));
    assert!(
        !sb.root
            .join("ws/target")
            .join(ferric::target::MARKER)
            .exists()
    );
    let mut below = sb.cargo(&["build", "--target-dir", "target/bd/sub"], &[]);
    assert_eq!(
        below.wait(),
        Some(87),
        "nested target ignored an active build directory"
    );
    fs::write(sb.root.join(format!("{point}.go")), "").unwrap();
    assert_eq!(first.wait(), Some(0), "{}", first.stderr());
}

#[test]
fn an_unregistered_active_target_blocks_a_later_build_directory() {
    let sb = Sandbox::new(2, r#"echo ran >> "$LOG""#);
    checkout(&sb);
    let point = "launch.before-fork";
    let spec = format!("{point}:{}", sb.root.display());
    let mut first = sb.cargo(
        &["build", "--target-dir", "missing/sub"],
        &[("FERRIC_TEST_PAUSE", &spec)],
    );
    wait_for_record_pause(&sb.root, point);
    assert!(ferric::target::list(&sb.home()).is_empty());
    for dir in ["missing", "missing/sub/out", "MISSING"] {
        fs::create_dir_all(sb.root.join("ws").join(dir).join("debug/.fingerprint")).unwrap();
        let mut later = sb.cargo(&["build"], &[("CARGO_BUILD_BUILD_DIR", dir)]);
        if dir == "MISSING" && !sb.root.join("ws/MISSING/sub").is_dir() {
            assert_eq!(later.wait(), Some(0), "{}", later.stderr());
        } else {
            assert_eq!(
                later.wait(),
                Some(87),
                "build directory ignored an active target"
            );
            assert!(later.stderr().contains("overlaps active output"));
        }
    }
    fs::write(sb.root.join(format!("{point}.go")), "").unwrap();
    assert_eq!(first.wait(), Some(0), "{}", first.stderr());
}

#[test]
fn output_claims_fail_closed_on_invalid_shared_state() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    checkout(&sb);
    let leases = ferric::fsat::Dir::open(&sb.home().leases_dir()).unwrap();
    let name = std::ffi::OsStr::new("outputs.json");
    let mut oversized = b"[]".to_vec();
    oversized.resize(1024 * 1024 + 1, b' ');
    let id = ferric::target::target_id(&sb.root.join("ws/target"));
    let legacy = serde_json::json!({"id":id,"target":sb.root.join("ws/target"),"build":null});
    let mut claim = legacy.clone();
    claim["slot"] = 0.into();
    let too_many = serde_json::to_vec(&vec![claim.clone(); 1025]).unwrap();
    let legacy = serde_json::to_vec(&[legacy]).unwrap();
    let missing = serde_json::to_vec(std::slice::from_ref(&claim)).unwrap();
    claim["slot"] = 1024.into();
    let invalid = serde_json::to_vec(&[claim]).unwrap();
    for bytes in [
        b"{".as_slice(),
        b"[{}]",
        &oversized,
        &too_many,
        &legacy,
        &missing,
        &invalid,
    ] {
        leases.write_atomic(name, bytes, false).unwrap();
        let mut run = sb.cargo(&["build"], &[]);
        assert_eq!(run.wait(), Some(87), "invalid claims were discarded");
        let stderr = run.stderr();
        assert!(stderr.contains("output claims"));
        assert!(
            !stderr.contains("build directory"),
            "misnamed target-only claim"
        );
        assert_eq!(leases.read_text(name).unwrap().unwrap().as_bytes(), bytes);
    }
    leases.unlink(name).unwrap();
    let untouched = canary(&sb);
    std::os::unix::fs::symlink(&untouched, sb.home().leases_dir().join(name)).unwrap();
    let mut run = sb.cargo(&["build"], &[]);
    assert_eq!(run.wait(), Some(87));
    assert!(unchanged(&untouched));
    assert!(sb.log_lines().is_empty());
}

#[test]
fn output_claims_require_durable_publication() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    checkout(&sb);
    let mut run = sb.cargo(
        &["build"],
        &[("FERRIC_TEST_FAULT", "output-claim-sync-error")],
    );
    let code = run.wait();
    assert!(
        run.stderr()
            .contains("output claims: injected directory sync error"),
        "ignored output ledger sync failure"
    );
    assert_eq!(code, Some(87));
    assert!(sb.log_lines().is_empty());
    let mut retry = sb.cargo(&["build"], &[]);
    assert_eq!(retry.wait(), Some(0), "{}", retry.stderr());
}

#[test]
fn replacing_a_build_directory_or_its_existing_parent_restarts_admission() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    checkout(&sb);
    for name in ["existing", "parent/missing"] {
        let existing = sb.root.join("ws").join(name.split('/').next().unwrap());
        fs::create_dir(&existing).unwrap();
        let pause = existing.with_extension("pause");
        fs::create_dir(&pause).unwrap();
        let spec = format!("lease.acquired:{}", pause.display());
        let start = sb.log_lines().len();
        let mut run = sb.cargo(
            &["build"],
            &[
                ("FERRIC_TEST_PAUSE", &spec),
                ("COUNT_PROBES", "1"),
                ("CARGO_BUILD_BUILD_DIR", name),
            ],
        );
        wait_for_record_pause(&pause, "lease.acquired");
        fs::rename(&existing, existing.with_extension("old")).unwrap();
        fs::create_dir(&existing).unwrap();
        fs::write(pause.join("lease.acquired.go"), "").unwrap();
        assert_eq!(run.wait(), Some(0), "{}", run.stderr());
        assert_eq!(
            &sb.log_lines()[start..],
            ["probe", "probe", "probe", "probe", "ran"],
            "directory replacement did not restart admission"
        );
    }
}

#[test]
fn build_directory_lookup_errors_are_not_missing_components() {
    use std::os::unix::fs::PermissionsExt as _;
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    checkout(&sb);
    let closed = sb.root.join("ws/closed");
    fs::create_dir(&closed).unwrap();
    fs::write(sb.root.join("ws/file"), "").unwrap();
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
    for path in ["file/out", "closed/out"] {
        if path == "closed/out" && fs::read_dir(&closed).is_ok() {
            continue;
        }
        let mut run = sb.cargo(&["build"], &[("CARGO_BUILD_BUILD_DIR", path)]);
        assert_eq!(run.wait(), Some(87));
        assert!(
            run.stderr()
                .contains("cannot resolve the target dir reliably"),
            "inspection error treated as absence"
        );
    }
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(sb.log_lines().is_empty());
}

fn folds_case(sb: &Sandbox) -> bool {
    fs::create_dir(sb.root.join("ws/case-probe")).unwrap();
    sb.root.join("ws/CASE-PROBE").is_dir()
}

#[test]
fn missing_output_components_respect_platform_case_rules() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    checkout(&sb);
    let expected = if folds_case(&sb) { 87 } else { 0 };
    let mut run = sb.cargo(
        &["build", "--target-dir", "out/sub"],
        &[("CARGO_BUILD_BUILD_DIR", "OUT")],
    );
    assert_eq!(
        run.wait(),
        Some(expected),
        "missing output prefix case mismatch"
    );
    let mut unicode = sb.cargo(
        &["build", "--target-dir", "caf\u{e9}/sub"],
        &[("CARGO_BUILD_BUILD_DIR", "cafe\u{301}")],
    );
    assert_eq!(
        unicode.wait(),
        Some(if cfg!(target_os = "macos") { 87 } else { 0 }),
        "Unicode output alias mismatch"
    );
}

#[test]
fn whole_target_asides_are_reserved_for_both_outputs() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    checkout(&sb);
    let mut paths = vec![
        ".target.ferric-removing-123-4",
        ".target.ferric-removing-123-4/sub",
    ];
    if folds_case(&sb) {
        paths.push(".TARGET.FERRIC-REMOVING-123-4/sub");
    }
    for path in paths {
        let mut run = sb.cargo(&["build", "--target-dir", path], &[]);
        assert_eq!(run.wait(), Some(87), "target entered a recovery aside");
        assert!(run.stderr().contains("reserved target removal path"));
        refuse_build_dir(&sb, path, "reserved target removal path");
    }
    assert!(sb.log_lines().is_empty());
}

#[test]
fn empty_fallback_target_refuses_without_using_the_invocation_directory() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    checkout(&sb);
    let cwd = sb.root.join("ws/src");
    for (case, env) in [
        ("target", &[("CARGO_TARGET_DIR", "")][..]),
        ("build", &[("CARGO_BUILD_TARGET_DIR", "")][..]),
        (
            "shadow",
            &[
                ("CARGO_TARGET_DIR", ""),
                ("CARGO_BUILD_TARGET_DIR", "custom"),
            ][..],
        ),
    ] {
        let mut cmd = sb.command(sb.root.join("home/bin/cargo"));
        cmd.current_dir(&cwd)
            .arg("build")
            .env("FAKE_METADATA", "fail")
            .envs(env.iter().copied());
        let mut run = common::Supervised::spawn(cmd);
        assert_eq!(
            run.wait(),
            Some(87),
            "empty effective target must refuse: {case}"
        );
        assert!(
            run.stderr()
                .contains("the target directory variable is empty")
        );
        assert!(!cwd.join(ferric::target::MARKER).exists());
    }
    assert!(sb.log_lines().is_empty());
    let mut explicit = sb.cargo(
        &["build", "--target-dir", "target"],
        &[
            ("FAKE_METADATA", "fail"),
            ("CARGO_TARGET_DIR", ""),
            ("CARGO_BUILD_TARGET_DIR", ""),
        ],
    );
    assert_eq!(explicit.wait(), Some(0), "explicit target must win");
    let marker = sb.root.join("ws/target").join(ferric::target::MARKER);
    assert!(marker.is_file());
}

#[test]
fn empty_explicit_target_dir_passes_through() {
    let sb = Sandbox::new(1, r#"printf '%s\n' "$@" >> "$LOG"; exit 42"#);
    checkout(&sb);
    let cwd = sb.root.join("ws/src");
    for (case, args) in [
        ("separate", &["build", "--target-dir", ""][..]),
        ("assigned", &["my-tool", "--target-dir="][..]),
    ] {
        let mut cmd = sb.command(sb.root.join("home/bin/cargo"));
        cmd.current_dir(&cwd)
            .args(args)
            .env("COUNT_PROBES", "1")
            .env("CARGO_TARGET_DIR", "custom");
        let mut run = common::Supervised::spawn(cmd);
        assert_eq!(run.wait(), Some(42), "{case}: {}", run.stderr());
        assert_eq!(sb.log_lines(), args, "cargo arguments: {case}");
        fs::remove_file(sb.log()).unwrap();
        assert!(!cwd.join(ferric::target::MARKER).exists());
        assert!(ferric::target::list(&sb.home()).is_empty());
    }
}

#[test]
fn target_dir_protects_the_output_but_registers_only_an_explicit_path() {
    for (args, metadata, inherited, explicit) in [
        (&["build", "--target-dir"][..], "ok", None, None),
        (&["build", "--target-dir", "--"], "ok", None, None),
        (
            &["my-tool", "--target-dir", "--", "arg"],
            "fail",
            Some("custom"),
            None,
        ),
        (
            &["my-tool", "--target-dir", "--target-dir"],
            "ok",
            None,
            Some("--target-dir"),
        ),
    ] {
        let sb = Sandbox::new(
            2,
            r#"printf '%s\n' "${CARGO_TARGET_DIR-unset}" "$@" >> "$LOG"; exit 42"#,
        );
        checkout(&sb);
        let ws = sb.root.join("ws");
        fs::create_dir(ws.join("--")).unwrap();
        fs::create_dir_all(ws.join("custom/debug/.fingerprint")).unwrap();
        let target = ws.join(explicit.or(inherited).unwrap_or("target"));
        let point = "launch.before-fork";
        let spec = format!("{point}:{}", sb.root.display());
        let mut env = vec![
            ("FERRIC_TEST_PAUSE", spec.as_str()),
            ("FAKE_METADATA", metadata),
        ];
        if let Some(path) = inherited {
            env.push(("CARGO_TARGET_DIR", path));
        }
        let mut run = sb.cargo(args, &env);
        wait_for_record_pause(&sb.root, point);
        let id = ferric::target::target_id(&target);
        assert_eq!(ferric::lease::probe_id(&sb.home(), &id).0, ProbeState::Busy);
        fs::create_dir_all(target.join("debug/.fingerprint")).unwrap();
        let mut other = sb.cargo(
            &["build", "--target-dir", "other"],
            &[("CARGO_BUILD_BUILD_DIR", target.to_str().unwrap())],
        );
        assert_eq!(other.wait(), Some(87), "{}", other.stderr());
        assert!(other.stderr().contains("overlaps active output"));
        fs::write(sb.root.join(format!("{point}.go")), "").unwrap();
        assert_eq!(run.wait(), Some(42), "{}", run.stderr());
        assert_eq!(
            sb.log_lines(),
            [&[inherited.unwrap_or("unset")][..], args].concat()
        );
        let entries = ferric::target::list(&sb.home());
        assert_eq!(entries.len(), usize::from(explicit.is_some()));
        if explicit.is_some() {
            assert_eq!(entries[0].target, target);
        }
        for dir in ["target", "custom", "--"] {
            assert!(!ws.join(dir).join(ferric::target::MARKER).exists());
        }
    }
}

#[test]
fn assigned_separator_is_a_target_path() {
    let sb = Sandbox::new(1, "exit 0");
    checkout(&sb);
    let target = sb.root.join("ws/--");
    fs::create_dir(&target).unwrap();
    let mut run = sb.cargo(&["build", "--target-dir=./--", "--", "--target-dir"], &[]);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert!(target.join(ferric::target::MARKER).is_file());
    assert_eq!(ferric::target::list(&sb.home())[0].target, target);
}

#[test]
fn a_nonempty_environment_target_is_registered_after_metadata_failure() {
    let sb = Sandbox::new(1, r#"mkdir -p "$CARGO_TARGET_DIR""#);
    checkout(&sb);
    let target = sb.root.join("ws/custom");
    let mut run = sb.cargo(
        &["build"],
        &[("FAKE_METADATA", "fail"), ("CARGO_TARGET_DIR", "custom")],
    );
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    let marker = ferric::target::read_marker(&target)
        .unwrap()
        .expect("the environment target needs a marker");
    assert_eq!(marker.target, target);
    let entries = ferric::target::list(&sb.home());
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].target, target);
    assert!(!entries[0].standard);
}

#[test]
fn unverified_fallback_checks_but_never_claims_the_guess() {
    let sb = Sandbox::new(1, r#"mkdir -p "$PWD/elsewhere"; echo ran >> "$LOG""#);
    checkout(&sb);
    let workspace = sb.root.join("ws");
    let target = workspace.join("target");
    let marker = target.join(ferric::target::MARKER);
    let id = ferric::target::target_id(&target);
    let record = sb.home().targets_dir().join(format!("{id}.json"));
    ferric::fsat::Dir::open(sb.home().root())
        .unwrap()
        .remove_dir(std::ffi::OsStr::new("targets"))
        .unwrap();
    fs::create_dir(workspace.join(".cargo")).unwrap();
    fs::write(
        workspace.join(".cargo/config.toml"),
        "[build]\ntarget-dir = 'elsewhere'\n",
    )
    .unwrap();
    fs::remove_dir_all(&target).unwrap();
    for mode in ["fail", "omit"] {
        if mode == "omit" {
            fs::create_dir(&target).unwrap();
        }
        let mut run = sb.cargo(&["build"], &[("FAKE_METADATA", mode)]);
        assert_eq!(run.wait(), Some(0), "{}", run.stderr());
        assert!(run.stderr().contains("cannot verify the target directory"));
        assert_eq!(target.exists(), mode == "omit");
        assert!(!marker.exists(), "the guess acquired a marker");
        assert!(
            !sb.home().targets_dir().try_exists().unwrap(),
            "a guess created the registry"
        );
        assert!(!record.exists() && !record.with_extension("use").exists());
    }
    assert!(workspace.join("elsewhere").is_dir());
    let moved = serde_json::json!({"schema":1,"target":workspace,"id":id,"created_ms":0});
    fs::write(marker, moved.to_string()).unwrap();
    let mut moved = sb.cargo(&["build"], &[("FAKE_METADATA", "fail")]);
    assert_eq!(moved.wait(), Some(87), "{}", moved.stderr());
    assert!(moved.stderr().contains("moved or copied"));
    let mut config = sb.cargo(
        &["build", "--config", "net.offline=true"],
        &[
            ("FAKE_METADATA", "fail"),
            ("CARGO_BUILD_TARGET_DIR", "elsewhere"),
        ],
    );
    assert_eq!(config.wait(), Some(87), "config must block env fallback");
    assert!(
        config
            .stderr()
            .contains("cannot resolve the target dir reliably")
    );
    assert_eq!(sb.log_lines(), ["ran", "ran"]);
}

#[test]
fn unverified_fallback_is_not_standard_or_deferred() {
    use ferric::{layout, target};

    let sb = Sandbox::new(1, "exit 1");
    checkout(&sb);
    let workspace = sb.root.join("ws");
    let cargo = sb.root.join("real/cargo");
    let resolve = |args: &[&str], env: &[(&str, &str)]| {
        let args: Vec<_> = args.iter().map(std::ffi::OsString::from).collect();
        let get = |key: &str| {
            env.iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| (*value).into())
        };
        let probe = [("FAKE_METADATA".into(), "fail".into())];
        let layout::Resolved::Target(found) =
            layout::resolve_target(&workspace, &args, &get, &cargo, &probe)
        else {
            panic!("expected a target");
        };
        found
    };
    let home = sb.home();
    fs::remove_dir_all(workspace.join("target")).unwrap();
    let guess = resolve(&["build"], &[]);
    assert!(!guess.verified, "a guessed default must be unverified");
    let checked = target::check(&home, &guess).unwrap();
    assert!(!checked.standard, "a guess cannot be standard");
    let lease = ferric::lease::shared(&home, &checked.id, || {}).unwrap();
    let result = target::record(
        &home,
        &guess,
        &checked,
        "build",
        false,
        target::Rustc::Keep,
        target::RecordMode::CreateOnly,
    )
    .unwrap();
    assert!(
        matches!(result, target::Record::Kept),
        "a guess must not defer publication"
    );
    drop(lease);
    let env = [
        ("CARGO_TARGET_DIR", "target"),
        ("CARGO_BUILD_TARGET_DIR", "other"),
    ];
    let explicit = resolve(&["build", "--target-dir", "cli"], &env);
    assert!(explicit.verified && explicit.target == workspace.join("cli"));
    let first = resolve(&["build"], &env);
    assert!(first.verified && target::check(&home, &first).unwrap().standard);
    let second = resolve(&["build"], &env[1..]);
    assert!(second.verified && second.target == workspace.join("other"));
}

#[test]
fn unverified_fallback_preserves_records_and_counts_use() {
    let sb = Sandbox::new(1, "exit 0");
    let (record, winner) = registration_winner(&sb, false);
    let target = sb.root.join("ws/target");
    let marker = target.join(ferric::target::MARKER);
    fs::remove_file(&marker).unwrap();
    for exists in [true, false] {
        if !exists {
            fs::remove_dir_all(&target).unwrap();
        }
        for bytes in [winner.as_bytes(), b"not json"] {
            put_record(&record, bytes);
            let before = use_stamp(&sb, &record);
            let mut run = sb.cargo(&["build"], &[("FAKE_METADATA", "fail")]);
            assert_eq!(run.wait(), Some(0), "{}", run.stderr());
            assert_kept_registration(&record, bytes);
            assert_eq!(
                use_stamp(&sb, &record),
                before + 1,
                "count each possible use"
            );
            assert_eq!(target.exists(), exists);
            assert!(!marker.exists());
        }
    }
    let events = fs::read_to_string(sb.home().events_path()).unwrap();
    let unreadable = events.matches("\"registry.unreadable\"").count();
    assert_eq!(unreadable, 2, "report each unreadable registration");
    assert_eq!(events.matches("\"target.unverified\"").count(), 4);
    assert!(!events.contains("target.nonstandard"));
}

fn workspace_layout(sb: &Sandbox, verified: bool) -> ferric::layout::TargetLayout {
    let worktree = sb.root.join("ws");
    let target = worktree.join("target");
    ferric::layout::TargetLayout {
        verified,
        raw: target.clone(),
        target,
        workspace: worktree.clone(),
        worktree,
        build_dir: None,
    }
}

#[test]
fn unverified_fallback_rechecks_a_late_marker() {
    use ferric::target;

    let sb = Sandbox::new(1, "exit 0");
    checkout(&sb);
    let home = sb.home();
    let layout = workspace_layout(&sb, false);
    let checked = target::check(&home, &layout).unwrap();
    let _lease = ferric::lease::shared(&home, &checked.id, || {}).unwrap();
    let marker = serde_json::json!({"schema":1,"target":sb.root,"id":checked.id,"created_ms":0});
    fs::write(layout.target.join(target::MARKER), marker.to_string()).unwrap();
    let result = target::record(
        &home,
        &layout,
        &checked,
        "build",
        false,
        target::Rustc::Keep,
        target::RecordMode::CreateOnly,
    );
    let error = result.expect_err("a late moved marker must refuse");
    assert!(error.to_string().contains("moved or copied"));
}

#[test]
fn unverified_fallback_never_announces_a_stale_takeover() {
    let sb = Sandbox::new(1, "exit 0");
    let (record, winner) = registration_winner(&sb, false);
    let mut entry: ferric::target::Entry = serde_json::from_str(&winner).unwrap();
    entry.worktree = sb.root.join("missing");
    let bytes = serde_json::to_vec(&entry).unwrap();
    put_record(&record, &bytes);
    let checked = ferric::target::check(&sb.home(), &workspace_layout(&sb, false)).unwrap();
    assert_eq!(checked.taken_over, Some(entry.worktree));
    let before = use_stamp(&sb, &record);
    let mut run = sb.cargo(&["build"], &[("FAKE_METADATA", "fail")]);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_kept_registration(&record, bytes);
    assert_eq!(use_stamp(&sb, &record), before + 1);
    assert!(
        !run.stderr().contains("taking over target"),
        "a guess announced a takeover"
    );
    let events = fs::read_to_string(sb.home().events_path()).unwrap();
    assert!(!events.contains("target.takeover"));
}

#[test]
fn registration_api_keeps_the_winner_after_check_confirms_absence() {
    use ferric::target;

    let sb = Sandbox::new(1, r#"echo "$1" >> "$LOG""#);
    let (record, winner) = registration_winner(&sb, false);
    let layout = workspace_layout(&sb, true);
    let home = sb.home();
    let checked = target::check(&home, &layout).unwrap();
    put_record(&record, &winner);
    let _lease = ferric::lease::shared(&home, &checked.id, || {}).unwrap();
    let result = target::record(
        &home,
        &layout,
        &checked,
        "build",
        false,
        target::Rustc::Keep,
        target::RecordMode::AllowUpdate,
    )
    .unwrap();
    assert_kept_registration(&record, winner);
    assert!(matches!(result, target::Record::Kept));
}

fn registration_winner(sb: &Sandbox, kache: bool) -> (std::path::PathBuf, String) {
    checkout(sb);
    let mut first = sb.cargo(
        &["build"],
        &[("FERRIC_KACHE", if kache { "1" } else { "0" })],
    );
    assert_eq!(first.wait(), Some(0), "{}", first.stderr());
    let record = registered(sb);
    let mut entry: serde_json::Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    if kache {
        assert_eq!(
            entry["rustc"], "1.99.0",
            "the Kache build did not record rustc"
        );
    }
    entry["last_command"] = serde_json::json!("the other registration");
    entry["generation"] = serde_json::json!(7);
    entry["rustc"] = serde_json::json!("1.98.0");
    remove_record(&record);
    (record, entry.to_string())
}

fn wait_for_record_pause(pauses: &Path, point: &str) {
    assert!(
        common::wait_until(std::time::Duration::from_secs(10), || pauses
            .join(format!("{point}.reached"))
            .exists()),
        "the build did not reach {point}"
    );
}

#[test]
fn registration_update_and_kept_use_do_not_restore_stale_fields() {
    let sb = Sandbox::new(2, r#"echo "$1" >> "$LOG""#);
    let (record, winner) = registration_winner(&sb, false);
    let mut winner: serde_json::Value = serde_json::from_str(&winner).unwrap();
    winner["last_used_ms"] = serde_json::json!(1);
    let before = use_stamp(&sb, &record);
    let pauses = sb.root.join("pauses");
    fs::create_dir(&pauses).unwrap();
    let admitted = "lease.acquired";
    let waiting = "target.registry-write-waiting";
    let spec = format!("{admitted}:{dir},{waiting}:{dir}", dir = pauses.display());
    let mut loser = sb.cargo(&["build"], &[("FERRIC_TEST_PAUSE", &spec)]);
    wait_for_record_pause(&pauses, admitted);
    put_record(&record, winner.to_string());
    let writer = ferric::lease::registry_write_for_tests(
        &sb.home(),
        record.file_stem().unwrap().to_str().unwrap(),
    )
    .unwrap();
    fs::write(pauses.join(format!("{admitted}.go")), "").unwrap();
    wait_for_record_pause(&pauses, waiting);
    drop(writer);
    let mut updater = sb.cargo(&["check"], &[]);
    assert_eq!(updater.wait(), Some(0), "{}", updater.stderr());
    let updated = fs::read(&record).unwrap();
    let entry: serde_json::Value = serde_json::from_slice(&updated).unwrap();
    assert_eq!(entry["last_command"], "check");
    assert_eq!(entry["generation"], winner["generation"]);
    fs::write(pauses.join(format!("{waiting}.go")), "").unwrap();
    assert_eq!(loser.wait(), Some(0), "{}", loser.stderr());
    assert_kept_registration(&record, updated);
    assert_eq!(use_stamp(&sb, &record), before + 2);
}

#[test]
fn registration_two_admissions_give_a_legacy_entry_one_id() {
    let sb = Sandbox::new(2, r#"echo "$1" >> "$LOG""#);
    enable_fake_kache(&sb);
    let (record, legacy) = registration_winner(&sb, false);
    let mut legacy: serde_json::Value = serde_json::from_str(&legacy).unwrap();
    assert!(legacy.as_object_mut().unwrap().remove("reg_id").is_some());
    legacy.as_object_mut().unwrap().remove("rustc");
    put_record(&record, legacy.to_string());
    let before = use_stamp(&sb, &record);
    let pauses = sb.root.join("pauses");
    fs::create_dir(&pauses).unwrap();
    let waiting = "target.registry-write-waiting";
    let post = "target.record-before-post-build";
    let spec = format!("{waiting}:{dir},{post}:{dir}", dir = pauses.display());
    let writer = ferric::lease::registry_write_for_tests(
        &sb.home(),
        record.file_stem().unwrap().to_str().unwrap(),
    )
    .unwrap();
    let mut first = sb.cargo(
        &["build"],
        &[("FERRIC_KACHE", "1"), ("FERRIC_TEST_PAUSE", &spec)],
    );
    wait_for_record_pause(&pauses, waiting);
    drop(writer);
    common::write_script(
        &sb.root.join("real/rustc"),
        "#!/bin/sh\necho 'release: 1.98.0'\n",
    );
    let mut second = sb.cargo(&["check"], &[("FERRIC_KACHE", "1")]);
    assert_eq!(second.wait(), Some(0), "{}", second.stderr());
    let updated: serde_json::Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    let reg_id = updated["reg_id"].as_str().unwrap();
    assert_eq!(updated["last_command"], "check");
    assert_eq!(updated["rustc"], "1.98.0");
    fs::write(pauses.join(format!("{waiting}.go")), "").unwrap();
    wait_for_record_pause(&pauses, post);
    let admitted: serde_json::Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    fs::write(pauses.join(format!("{post}.go")), "").unwrap();
    assert_eq!(first.wait(), Some(0), "{}", first.stderr());
    assert_eq!(admitted["last_command"], "build");
    assert_eq!(admitted["reg_id"].as_str().unwrap(), reg_id);
    assert_eq!(admitted["rustc"], "1.98.0");
    let final_entry: serde_json::Value =
        serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    assert_eq!(final_entry["reg_id"].as_str().unwrap(), reg_id);
    assert_eq!(final_entry["rustc"], "1.99.0");
    assert_eq!(use_stamp(&sb, &record), before + 4);
}

#[test]
fn registration_write_lock_timeout_refuses_the_build() {
    let sb = Sandbox::new(1, r#"echo "$1" >> "$LOG""#);
    let (record, winner) = registration_winner(&sb, false);
    put_record(&record, &winner);
    let before = use_stamp(&sb, &record);
    let logged = sb.log_lines().len();
    let _writer = ferric::lease::registry_write_for_tests(
        &sb.home(),
        record.file_stem().unwrap().to_str().unwrap(),
    )
    .unwrap();
    let started = std::time::Instant::now();
    let mut run = sb.cargo(&["check"], &[("FERRIC_TEST_REGISTRY_WAIT_MS", "60")]);
    assert_eq!(run.wait(), Some(87), "{}", run.stderr());
    let id = record.file_stem().unwrap().to_str().unwrap();
    let lock = sb.home().leases_dir().join(format!("{id}.reg"));
    let stderr = run.stderr();
    assert!(stderr.contains(lock.to_str().unwrap()), "{stderr}");
    assert!(stderr.contains("timed out waiting for the registry write lock"));
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    // The refused command never reached cargo itself (only probes may run).
    assert!(
        !sb.log_lines()[logged..].iter().any(|line| line == "check"),
        "cargo ran the refused command: {:?}",
        sb.log_lines()
    );
    assert_kept_registration(&record, winner);
    assert_eq!(use_stamp(&sb, &record), before);
}

#[test]
fn registration_retry_keeps_the_other_record() {
    let sb = Sandbox::new(1, r#"echo "$1" >> "$LOG""#);
    let (record, winner) = registration_winner(&sb, false);
    let before = use_stamp(&sb, &record);
    let pauses = sb.root.join("pauses");
    fs::create_dir(&pauses).unwrap();
    let points = [
        "target.record-before-publish",
        "target.record-before-conflict-read",
        "target.record-before-retry",
    ];
    let spec = points.map(|point| format!("{point}:{}", pauses.display()));
    let mut run = sb.cargo(&["build"], &[("FERRIC_TEST_PAUSE", &spec.join(","))]);
    wait_for_record_pause(&pauses, points[0]);
    put_record(&record, &winner);
    fs::write(pauses.join(format!("{}.go", points[0])), "").unwrap();
    wait_for_record_pause(&pauses, points[1]);
    remove_record(&record);
    fs::write(pauses.join(format!("{}.go", points[1])), "").unwrap();
    wait_for_record_pause(&pauses, points[2]);
    put_record(&record, &winner);
    fs::write(pauses.join(format!("{}.go", points[2])), "").unwrap();
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_kept_registration(&record, winner);
    assert_eq!(use_stamp(&sb, &record), before + 1);
}

fn enable_fake_kache(sb: &Sandbox) {
    let kache = sb.root.join("real/kache");
    common::write_script(&kache, "#!/bin/sh\nexit 0\n");
    sb.kache_on(&kache);
    common::write_script(
        &sb.root.join("real/rustc"),
        "#!/bin/sh\necho 'release: 1.99.0'\n",
    );
}

#[test]
fn registration_compiler_update_keeps_the_other_record() {
    let sb = Sandbox::new(1, r#"echo "$1" >> "$LOG""#);
    enable_fake_kache(&sb);
    let (record, winner) = registration_winner(&sb, true);
    let pauses = sb.root.join("pauses");
    fs::create_dir(&pauses).unwrap();
    let point = "target.record-before-publish";
    let spec = format!("{point}:{}", pauses.display());
    let mut run = sb.cargo(
        &["build"],
        &[("FERRIC_KACHE", "1"), ("FERRIC_TEST_PAUSE", &spec)],
    );
    wait_for_record_pause(&pauses, point);
    put_record(&record, &winner);
    fs::write(pauses.join(format!("{point}.go")), "").unwrap();
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_kept_registration(&record, winner);
}

#[test]
fn registration_admission_keeps_the_other_builds_first_record() {
    let sb = Sandbox::new(2, r#"echo "$1" >> "$LOG""#);
    checkout(&sb);
    let pauses = sb.root.join("pauses");
    fs::create_dir(&pauses).unwrap();
    let point = "lease.acquired";
    let spec = format!("{point}:{}", pauses.display());
    let mut run = sb.cargo(&["build"], &[("FERRIC_TEST_PAUSE", &spec)]);
    wait_for_record_pause(&pauses, point);
    let mut other = sb.cargo(&["check"], &[]);
    assert_eq!(other.wait(), Some(0), "{}", other.stderr());
    let record = registered(&sb);
    let winner = fs::read(&record).unwrap();
    let other_entry: serde_json::Value = serde_json::from_slice(&winner).unwrap();
    assert_eq!(other_entry["last_command"], "check");
    fs::write(pauses.join(format!("{point}.go")), "").unwrap();
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_kept_registration(&record, winner);
}

#[test]
fn registration_admission_restart_keeps_the_other_builds_first_record() {
    let sb = Sandbox::new(2, r#"echo "$1" >> "$LOG""#);
    checkout(&sb);
    let pauses = sb.root.join("pauses");
    fs::create_dir(&pauses).unwrap();
    let point = "lease.acquired";
    let spec = format!("{point}:{}", pauses.display());
    let mut run = sb.cargo(&["build"], &[("FERRIC_TEST_PAUSE", &spec)]);
    wait_for_record_pause(&pauses, point);
    let target = sb.root.join("ws/target");
    fs::rename(&target, sb.root.join("first-target")).unwrap();
    fs::create_dir_all(target.join("debug/.fingerprint")).unwrap();
    let mut other = sb.cargo(&["check"], &[]);
    assert_eq!(other.wait(), Some(0), "{}", other.stderr());
    let record = registered(&sb);
    let winner = fs::read(&record).unwrap();
    let other_entry: serde_json::Value = serde_json::from_slice(&winner).unwrap();
    assert_eq!(other_entry["last_command"], "check");
    fs::write(pauses.join(format!("{point}.go")), "").unwrap();
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    let events = fs::read_to_string(sb.home().events_path()).unwrap();
    assert!(
        events.contains("\"lease.restart\""),
        "admission did not restart"
    );
    assert_kept_registration(&record, winner);
}

#[test]
fn registration_mismatched_update_keeps_the_replacement_byte_for_byte() {
    let sb = Sandbox::new(1, r#"echo "$1" >> "$LOG""#);
    checkout(&sb);
    enable_fake_kache(&sb);
    let pauses = sb.root.join("pauses");
    fs::create_dir(&pauses).unwrap();
    let point = "target.record-before-post-build";
    let spec = format!("{point}:{}", pauses.display());
    let reached = pauses.join(format!("{point}.reached"));
    let mut last_absent = Instant::now();
    let mut run = sb.cargo(
        &["build"],
        &[("FERRIC_KACHE", "1"), ("FERRIC_TEST_PAUSE", &spec)],
    );
    let paused = common::wait_until(common::DEADLINE, || {
        let checked = Instant::now();
        if reached.try_exists().unwrap() {
            return true;
        }
        last_absent = checked;
        if let Some(status) = run.exited() {
            run.reap();
            panic!("exited ({status}) before {point}");
        }
        false
    });
    assert!(
        paused,
        "did not reach {point} within {:?}",
        common::DEADLINE
    );
    let record = registered(&sb);
    let first: serde_json::Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    assert!(ferric::target::forget(&sb.home(), &sb.root.join("ws/target")).unwrap());
    let mut other = sb.cargo(&["check"], &[]);
    assert_eq!(other.wait(), Some(0), "{}", other.stderr());
    let mut second: serde_json::Value =
        serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    assert_ne!(
        first["reg_id"].as_str().unwrap(),
        second["reg_id"].as_str().unwrap()
    );
    second["last_used_ms"] = serde_json::json!(1);
    let winner = serde_json::to_vec(&second).unwrap();
    put_record(&record, &winner);
    assert!(
        last_absent.elapsed() < Duration::from_secs(15),
        "replacement not confirmed within the 15 s pause at {point}"
    );
    let before = use_stamp(&sb, &record);
    fs::write(pauses.join(format!("{point}.go")), "").unwrap();
    run.deadline = run.started.elapsed() + common::DEADLINE;
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_kept_registration(&record, winner);
    assert_eq!(
        use_stamp(&sb, &record),
        before + 1,
        "expected the paused build to record use after the replacement"
    );
}

fn check_compiler_update_after_existing_registration(deferred: bool, legacy: bool) {
    let sb = Sandbox::new(
        1,
        r#"if [ "$1" = build ]; then mkdir -p "$PWD/target/debug"; fi"#,
    );
    checkout(&sb);
    enable_fake_kache(&sb);
    let mut first = sb.cargo(&["check"], &[]);
    assert_eq!(first.wait(), Some(0), "{}", first.stderr());
    let record = registered(&sb);
    let original: serde_json::Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    let target = sb.root.join("ws/target");
    if legacy {
        let mut entry = original.clone();
        entry.as_object_mut().unwrap().remove("reg_id");
        put_record(&record, serde_json::to_vec(&entry).unwrap());
    }
    if deferred {
        fs::remove_dir_all(&target).unwrap();
    }
    let pauses = sb.root.join("pauses");
    fs::create_dir(&pauses).unwrap();
    let point = "target.record-before-post-build";
    let spec = format!("{point}:{}", pauses.display());
    let mut run = sb.cargo(
        &["build"],
        &[("FERRIC_KACHE", "1"), ("FERRIC_TEST_PAUSE", &spec)],
    );
    wait_for_record_pause(&pauses, point);
    let before_forget: serde_json::Value =
        serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    assert_eq!(
        before_forget["last_command"],
        if deferred { "check" } else { "build" }
    );
    assert!(ferric::target::forget(&sb.home(), &target).unwrap());
    let mut other = sb.cargo(&["check"], &[]);
    assert_eq!(other.wait(), Some(0), "{}", other.stderr());
    let winner = fs::read(&record).unwrap();
    let other_entry: serde_json::Value = serde_json::from_slice(&winner).unwrap();
    assert_eq!(other_entry["last_command"], "check");
    fs::write(pauses.join(format!("{point}.go")), "").unwrap();
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_kept_registration(&record, winner);
    let admitted_id = before_forget["reg_id"].as_str().unwrap();
    assert_ne!(admitted_id, other_entry["reg_id"].as_str().unwrap());
    if !legacy {
        assert_eq!(admitted_id, original["reg_id"].as_str().unwrap());
    }
}

#[test]
fn registration_compiler_update_after_admission_update_keeps_a_replacement() {
    check_compiler_update_after_existing_registration(false, false);
    check_compiler_update_after_existing_registration(false, true);
}

#[test]
fn registration_deferred_update_keeps_a_replacement() {
    check_compiler_update_after_existing_registration(true, false);
}

#[test]
fn registration_compiler_update_keeps_a_new_registration_with_the_same_timestamp() {
    let sb = Sandbox::new(1, r#"echo "$1" >> "$LOG""#);
    checkout(&sb);
    enable_fake_kache(&sb);
    let pauses = sb.root.join("pauses");
    fs::create_dir(&pauses).unwrap();
    let point = "target.record-before-post-build";
    let spec = format!("{point}:{}", pauses.display());
    let mut run = sb.cargo(
        &["build"],
        &[("FERRIC_KACHE", "1"), ("FERRIC_TEST_PAUSE", &spec)],
    );
    wait_for_record_pause(&pauses, point);
    let record = registered(&sb);
    let first: serde_json::Value = serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    assert!(ferric::target::forget(&sb.home(), &sb.root.join("ws/target")).unwrap());
    let mut other = sb.cargo(&["check"], &[]);
    assert_eq!(other.wait(), Some(0), "{}", other.stderr());
    let mut second: serde_json::Value =
        serde_json::from_slice(&fs::read(&record).unwrap()).unwrap();
    second["first_seen_ms"] = first["first_seen_ms"].clone();
    assert_ne!(
        first["reg_id"].as_str().unwrap(),
        second["reg_id"].as_str().unwrap()
    );
    let winner = serde_json::to_vec(&second).unwrap();
    put_record(&record, &winner);
    fs::write(pauses.join(format!("{point}.go")), "").unwrap();
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_kept_registration(&record, winner);
}

#[test]
fn registration_deferred_until_cargo_creates_the_target_keeps_the_other_record() {
    let sb = Sandbox::new(
        1,
        r#"if [ "$1" = build ] && [ -n "$GATE" ]; then
    test ! -e "$PWD/target" || exit 1
    mkdir -p "$PWD/target/debug" || exit 1
    : > "${GATE}.reached"
    tries=0
    until [ -e "${GATE}.go" ]; do
        [ "$tries" -lt 300 ] || exit 1
        tries=$((tries + 1))
        sleep 0.05
    done
fi"#,
    );
    let (record, winner) = registration_winner(&sb, false);
    fs::remove_dir_all(sb.root.join("ws/target")).unwrap();
    let gate = sb.root.join("build");
    let mut run = sb.cargo(&["build"], &[("GATE", gate.to_str().unwrap())]);
    wait_for_record_pause(&sb.root, "build");
    put_record(&record, &winner);
    fs::write(sb.root.join("build.go"), "").unwrap();
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_kept_registration(&record, winner);
}

#[test]
fn registration_deferred_legacy_entry_still_gets_the_marker() {
    // Only the build call creates the target: the probes before it must not.
    let sb = Sandbox::new(
        1,
        r#"if [ "$1" = build ]; then mkdir -p "$PWD/target/debug"; fi"#,
    );
    let (record, legacy) = registration_winner(&sb, false);
    let mut legacy: serde_json::Value = serde_json::from_str(&legacy).unwrap();
    assert!(legacy.as_object_mut().unwrap().remove("reg_id").is_some());
    let legacy = serde_json::to_vec(&legacy).unwrap();
    put_record(&record, &legacy);
    let target = sb.root.join("ws/target");
    fs::remove_dir_all(&target).unwrap();
    let before = use_stamp(&sb, &record);
    let mut run = sb.cargo(&["build"], &[]);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert!(target.join(ferric::target::MARKER).is_file());
    assert_kept_registration(&record, legacy);
    assert_eq!(use_stamp(&sb, &record), before + 2);
}

#[test]
fn a_first_build_with_a_readable_but_not_searchable_registry_never_runs_cargo() {
    use std::os::unix::fs::PermissionsExt as _;
    let sb = Sandbox::new(
        1,
        r#"if [ "$1" = build ]; then mkdir -p "$PWD/target/debug"; fi; echo "$1" >> "$LOG""#,
    );
    checkout(&sb);
    fs::remove_dir_all(sb.root.join("ws/target")).unwrap();
    // Readable, but with no search permission: the entry name can't be looked
    // up, so it can't be told whether a registration exists.
    let registry = sb.home().targets_dir();
    let _restore = RestoreMode(registry.clone(), 0o700);
    fs::set_permissions(&registry, fs::Permissions::from_mode(0o400)).unwrap();
    let mut run = sb.cargo(&["build"], &[]);
    let code = run.wait();
    assert_ne!(code, Some(0), "{}", run.stderr());
    assert!(
        run.stderr().contains("refusing to build"),
        "the first build was not refused: {}",
        run.stderr()
    );
    assert!(
        !sb.log_lines().iter().any(|l| l == "build"),
        "Cargo ran the build: {:?}",
        sb.log_lines()
    );
}

#[test]
fn a_first_build_with_an_unopenable_registry_directory_is_refused() {
    use std::os::unix::fs::PermissionsExt as _;
    // The target does not exist yet (the build creates it), and the registry
    // directory can't be opened: the build is refused before it runs.
    // The fake cargo makes the target only for the build itself, not for the
    // probes before it: before the build, the target does not exist.
    let sb = Sandbox::new(
        1,
        r#"if [ "$1" = build ]; then mkdir -p "$PWD/target/debug"; fi; echo ran >> "$LOG""#,
    );
    checkout(&sb);
    // The sandbox made a target; a first build has none (the exact path, in
    // the sandbox's own workspace).
    fs::remove_dir_all(sb.root.join("ws/target")).unwrap();
    let registry = sb.home().targets_dir();
    let _restore = RestoreMode(registry.clone(), 0o700);
    fs::set_permissions(&registry, fs::Permissions::from_mode(0o000)).unwrap();
    let mut run = sb.cargo(&["build"], &[]);
    let code = run.wait();
    assert_ne!(code, Some(0), "{}", run.stderr());
    let stderr = run.stderr();
    assert!(
        stderr.contains("refusing to build"),
        "the first build was not refused: {stderr}"
    );
    assert!(
        !sb.root.join("ws/target").exists(),
        "the build ran: {:?}",
        sb.log_lines()
    );
}

/// Puts a directory's mode back when it drops, so a failed row can be cleaned up.
struct RestoreMode(std::path::PathBuf, u32);

impl Drop for RestoreMode {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt as _;
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(self.1));
    }
}

#[test]
fn a_lookup_that_cannot_tell_whether_the_entry_exists_refuses_the_build() {
    use std::os::unix::fs::PermissionsExt as _;
    let sb = Sandbox::new(1, r#"mkdir -p "$PWD/target/debug"; echo ran >> "$LOG""#);
    checkout(&sb);
    let mut first = sb.cargo(&["build"], &[]);
    assert_eq!(first.wait(), Some(0), "{}", first.stderr());
    // Readable, but with no search permission: a lookup of any name fails, so
    // it can't be told whether the entry exists.
    let registry = sb.home().targets_dir();
    let _restore = RestoreMode(registry.clone(), 0o700);
    fs::set_permissions(&registry, fs::Permissions::from_mode(0o400)).unwrap();
    let mut run = sb.cargo(&["build"], &[]);
    let code = run.wait();
    assert_ne!(code, Some(0), "{}", run.stderr());
    assert!(
        run.stderr().contains("refusing to build"),
        "the build was not refused: {}",
        run.stderr()
    );
}

#[test]
fn a_hard_linked_slot_file_is_never_written_through() {
    // A hard link is a regular file of this user, so it passes the type
    // and owner checks. Opened for writing, it must still be refused: it
    // can be another file's name.
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let canary = canary(&sb);
    let slot = sb.pool(Pool::Build).join("slot-0");
    fs::remove_file(&slot).unwrap();
    fs::hard_link(&canary, &slot).unwrap();
    let mut run = sb.cargo(&["build"], &[]);
    let code = run.wait();
    assert!(
        unchanged(&canary),
        "the build wrote a slot record through a hard link"
    );
    assert_ne!(code, Some(0), "{}", run.stderr());
}

#[test]
fn a_hard_linked_ledger_owner_is_never_written_through() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let canary = canary(&sb);
    let owner = sb.pool(Pool::Build).join("ledger.owner");
    let _ = fs::remove_file(&owner);
    fs::hard_link(&canary, &owner).unwrap();
    let mut run = sb.cargo(&["build"], &[]);
    let code = run.wait();
    assert!(
        unchanged(&canary),
        "the build truncated a file through a hard link"
    );
    assert_eq!(code, Some(0), "{}", run.stderr());
}

fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt as _;
    path.metadata().unwrap().permissions().mode() & 0o7777
}

fn set_mode(path: &Path, bits: u32) {
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(path, fs::Permissions::from_mode(bits)).unwrap();
}

fn pool_dirs(pool: &Path) -> [std::path::PathBuf; 3] {
    [pool.to_owned(), pool.join("nest"), pool.join("waiting")]
}

fn setup_succeeds(sb: &Sandbox) -> bool {
    sb.command(common::FERRIC)
        .arg("setup")
        .output()
        .unwrap()
        .status
        .success()
}

#[test]
fn setup_resize_and_lazy_publication_create_private_directories() {
    let sb = Sandbox::new(
        1,
        r#"echo ran >> "$LOG"
if [ -z "$NESTED" ]; then NESTED=1 cargo build; fi"#,
    );
    let space = sb.home().slots_dir().join("space");
    let fresh = sb.root.join("fresh");
    slots::ensure_pool(&fresh, 1).unwrap();
    for dir in Pool::ALL
        .into_iter()
        .flat_map(|pool| pool_dirs(&sb.pool(pool)))
        .chain(pool_dirs(&fresh))
        .chain([space.clone(), space.join("waiting")])
    {
        assert_eq!(mode(&dir), 0o700, "new directory {dir:?}");
    }

    let build = sb.pool(Pool::Build);
    let waiting = build.join("waiting");
    fs::rename(&waiting, sb.root.join("waiting")).unwrap();
    drop(slots::wait_record(&build, &slots::Entry::current("build", "build")).unwrap());
    assert_eq!(mode(&waiting), 0o700, "lazy waiting");
    fs::rename(build.join("nest"), sb.root.join("nest")).unwrap();
    fs::rename(&space, sb.root.join("space")).unwrap();
    let free = sb.root.join("free");
    fs::write(&free, (100_u64 << 30).to_string()).unwrap();
    let mut run = sb.cargo(
        &["build"],
        &[
            (
                "CARGO_TARGET_DIR",
                sb.root.join("ws/target").to_str().unwrap(),
            ),
            ("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap()),
            ("FERRIC_TEST_SPACE_POLL_MS", "100"),
            (
                "FERRIC_TEST_PAUSE",
                &format!("waiter.created:{}", sb.root.display()),
            ),
        ],
    );
    wait_for_record_pause(&sb.root, "waiter.created");
    assert_eq!(mode(&space), 0o700, "lazy space");
    assert_eq!(mode(&space.join("waiting")), 0o700);
    fs::write(&free, (500_u64 << 30).to_string()).unwrap();
    fs::write(sb.root.join("waiter.created.go"), "").unwrap();
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(sb.log_lines(), ["ran", "ran"]);
    assert_eq!(mode(&build.join("nest")), 0o700, "lazy nest");
}

#[test]
fn existing_pool_directories_keep_nonwritable_group_and_other_modes() {
    for bits in [0o755, 0o750] {
        let sb = Sandbox::new(1, "exit 0");
        let build = sb.pool(Pool::Build);
        let space = sb.home().slots_dir().join("space");
        let dirs = pool_dirs(&build)
            .into_iter()
            .chain([space.clone(), space.join("waiting")]);
        for dir in dirs.clone() {
            set_mode(&dir, bits);
        }
        assert!(setup_succeeds(&sb), "legacy setup");
        slots::ensure_pool(&build, 2).unwrap();
        assert_eq!(sb.cargo(&["build"], &[]).wait(), Some(0));
        assert_eq!(slots::read_only(&build).state, ProbeState::Free);
        assert_eq!(slots::read_only_wait_queue(&space).state, ProbeState::Free);
        assert!(sb.enable_check_slot());
        for dir in dirs {
            assert_eq!(mode(&dir), bits, "mode changed at {dir:?}");
        }
    }
}

#[test]
fn writable_pool_directories_refuse_use_and_report_unknown() {
    let sb = Sandbox::new(1, "exit 0");
    let build = sb.pool(Pool::Build);
    let space = sb.home().slots_dir().join("space");
    let entry = slots::Entry::current("build", "build");
    for bits in [0o770, 0o702, 0o1777] {
        for dir in pool_dirs(&build)
            .into_iter()
            .chain([space.clone(), space.join("waiting")])
        {
            set_mode(&dir, bits);
            let census = if dir.starts_with(&space) {
                slots::read_only_wait_queue(&space)
            } else {
                slots::read_only(&build)
            };
            assert_eq!(census.state, ProbeState::Unknown, "census {bits:o} {dir:?}");
            assert!(!sb.enable_check_slot(), "enable accepted {dir:?}");
            let temp = dir.join(".tmp.1.deadbeef");
            fs::write(&temp, CANARY).unwrap();
            let result = if dir.starts_with(&space) {
                slots::wait_record(&space, &entry).map(drop)
            } else if dir.ends_with("waiting") {
                slots::wait_record(&build, &entry).map(drop)
            } else {
                slots::try_acquire(&build, &entry).map(drop)
            };
            assert_eq!(
                result.unwrap_err().kind(),
                std::io::ErrorKind::PermissionDenied
            );
            assert!(!setup_succeeds(&sb), "setup accepted {dir:?}");
            assert_eq!(mode(&dir), bits);
            assert!(unchanged(&temp));
            fs::remove_file(temp).unwrap();
            set_mode(&dir, 0o700);
        }
    }
    assert!(sb.enable_check_slot());
}

#[test]
fn setup_does_not_create_waiting_through_a_pool_link() {
    let sb = Sandbox::new(1, "exit 0");
    for pool in [sb.pool(Pool::Build), sb.home().slots_dir().join("space")] {
        let original = sb.root.join("original");
        let outside = sb.root.join(pool.file_name().unwrap());
        fs::create_dir(&outside).unwrap();
        fs::rename(&pool, &original).unwrap();
        plant(&pool, &outside);
        let accepted = setup_succeeds(&sb);
        let created = outside.join("waiting").try_exists().unwrap();
        assert!(!created, "followed pool link");
        assert!(!accepted);
        fs::remove_file(&pool).unwrap();
        fs::rename(&original, &pool).unwrap();
    }
}

#[test]
fn a_stale_temporary_file_in_the_pool_is_removed() {
    use std::os::unix::fs::FileTypeExt as _;

    // Temporary files in the pool root are made only inside an exclusive
    // ledger section: one left by a crash is removed by the next.
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let canary = canary(&sb);
    let build = sb.pool(Pool::Build);
    let dirs = [build.clone(), build.join("nest")];
    let mut protected = Vec::new();
    for dir in &dirs {
        fs::write(dir.join(".tmp.1.deadbeef"), "stale").unwrap();
        for name in [".tmp.uid-check", ".tmp.readonly"] {
            let path = dir.join(name);
            fs::write(&path, CANARY).unwrap();
            if name == ".tmp.readonly" {
                set_mode(&path, 0o444);
                if fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&path)
                    .is_ok()
                {
                    continue;
                }
            }
            protected.push((ferric::target::ids(&path).unwrap(), path));
        }
        plant(&dir.join(".tmp.link"), &canary);
        fs::hard_link(&canary, dir.join(".tmp.hard")).unwrap();
        fs::create_dir(dir.join(".tmp.dir")).unwrap();
        assert!(
            std::process::Command::new("mkfifo")
                .arg(dir.join(".tmp.pipe"))
                .status()
                .unwrap()
                .success()
        );
    }
    let mut run = sb.cargo(&["build"], &[("FERRIC_TEST_FAULT", "temp-other-uid")]);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    for (ids, path) in protected {
        assert_eq!(ferric::target::ids(&path), Some(ids), "protected {path:?}");
        assert!(unchanged(&path));
    }
    for dir in &dirs {
        let stale = dir.join(".tmp.1.deadbeef");
        assert!(!stale.try_exists().unwrap(), "stale temp");
        assert_eq!(fs::read_link(dir.join(".tmp.link")).unwrap(), canary);
        assert!(unchanged(&dir.join(".tmp.hard")), "hard link missing");
        assert!(dir.join(".tmp.dir").is_dir());
        let pipe = dir.join(".tmp.pipe").symlink_metadata().unwrap();
        assert!(pipe.file_type().is_fifo());
    }
    assert!(unchanged(&canary));
}

#[test]
fn pool_cleanup_keeps_a_replacement_at_the_temporary_name() {
    for point in [
        "slots.temp-listed",
        "slots.temp-checked",
        "slots.temp-opened",
    ] {
        for nested in [false, true] {
            check_temp_swap(point, nested);
        }
    }
}

fn check_temp_swap(point: &str, nested: bool) {
    let sb = Sandbox::new(1, "exit 0");
    let build = sb.pool(Pool::Build);
    let dir = if nested {
        build.join("nest")
    } else {
        build.clone()
    };
    let temp = dir.join(".tmp.1.deadbeef");
    let replacement = sb.root.join("replacement");
    let trace = sb.root.join("trace");
    fs::write(&temp, "original").unwrap();
    fs::write(&replacement, CANARY).unwrap();
    let ids = ferric::target::ids(&replacement).unwrap();
    assert_ne!(ferric::target::ids(&temp), Some(ids));
    let held = (point != "slots.temp-opened").then(|| fs::File::open(&temp).unwrap());
    let mut cmd = sb.command(common::FERRIC);
    cmd.args(["slots", "--resize", "build", "1"])
        .env(
            "FERRIC_TEST_PAUSE",
            format!("{point}:{}", sb.root.display()),
        )
        .env("FERRIC_TEST_FAULT", "temp-check-open")
        .env("FERRIC_TEST_TRACE", &trace);
    let mut resize = common::Supervised::spawn(cmd);
    wait_for_record_pause(&sb.root, point);
    let ledger = fs::File::open(build.join("ledger.lock")).unwrap();
    assert!(matches!(
        ledger.try_lock_shared(),
        Err(fs::TryLockError::WouldBlock)
    ));
    fs::rename(&replacement, &temp).unwrap();
    fs::write(sb.root.join(format!("{point}.go")), "").unwrap();
    assert_eq!(resize.wait(), Some(0), "{}", resize.stderr());
    assert_eq!(ferric::target::ids(&temp), Some(ids), "swap at {point}");
    assert!(unchanged(&temp));
    if let Some(original) = held {
        assert_eq!(std::io::read_to_string(original).unwrap(), "original");
    } else {
        let events = fs::read_to_string(trace).unwrap();
        assert!(events.contains(" slots.temp-held\n"), "original fd missing");
    }
}
