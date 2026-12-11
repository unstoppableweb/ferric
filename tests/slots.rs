use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use ferric::slots::{self, Entry};
use tempfile::TempDir;

const CHILD_MODE: &str = "FERRIC_SLOTS_TEST_CHILD";
const POOL_DIR: &str = "FERRIC_SLOTS_TEST_POOL";
const MARKER: &str = "FERRIC_SLOTS_TEST_MARKER";
const EVENTS: &str = "FERRIC_SLOTS_TEST_EVENTS";

fn spawn_child(mode: &str, dir: &Path, marker: Option<&Path>, events: Option<&Path>) -> Child {
    let mut command = Command::new(std::env::current_exe().expect("test executable"));
    command
        .arg("--exact")
        .arg("child_process")
        .arg("--nocapture")
        .env(CHILD_MODE, mode)
        .env(POOL_DIR, dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(marker) = marker {
        command.env(MARKER, marker);
    }
    if let Some(events) = events {
        command.env(EVENTS, events);
    }
    command.spawn().expect("spawn child test process")
}

fn wait_for(timeout: Duration, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if condition() {
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    assert!(condition(), "condition did not become true before timeout");
}

fn write_marker(path: &Path, text: &str) {
    fs::write(path, text).expect("write child marker");
}

fn append_event(path: &Path, event: &str) {
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .expect("open event file");
    file.write_all(event.as_bytes()).expect("append event");
}

#[test]
fn child_process() {
    let Ok(mode) = std::env::var(CHILD_MODE) else {
        return;
    };
    let dir = PathBuf::from(std::env::var_os(POOL_DIR).expect("pool directory"));
    let entry = Entry::current("child-test", "test");

    match mode.as_str() {
        "worker" => {
            let events = PathBuf::from(std::env::var_os(EVENTS).expect("events file"));
            let (_slot, file) = slots::acquire_blocking(&dir, &entry, None, &mut |_| {})
                .expect("acquire")
                .expect("no deadline");
            append_event(&events, "+\n");
            thread::sleep(Duration::from_millis(150));
            append_event(&events, "-\n");
            drop(file);
        }
        "hold" => {
            let marker = PathBuf::from(std::env::var_os(MARKER).expect("ready marker"));
            let (_slot, file) = slots::acquire_blocking(&dir, &entry, None, &mut |_| {})
                .expect("acquire")
                .expect("no deadline");
            write_marker(&marker, "ready");
            let _file = file;
            loop {
                thread::sleep(Duration::from_secs(1));
            }
        }
        "wait" => {
            let marker = PathBuf::from(std::env::var_os(MARKER).expect("acquired marker"));
            let (_slot, file) = slots::acquire_blocking(&dir, &entry, None, &mut |_| {})
                .expect("acquire")
                .expect("no deadline");
            write_marker(&marker, "acquired");
            thread::sleep(Duration::from_millis(150));
            drop(file);
        }
        other => panic!("unknown child mode {other}"),
    }
}

#[test]
fn concurrent_children_never_exceed_capacity() {
    let temp = TempDir::new().expect("temporary directory");
    let dir = temp.path().join("pool");
    slots::ensure_pool(&dir, 2).expect("create pool");
    let events = temp.path().join("events");
    let mut children = (0..12)
        .map(|_| spawn_child("worker", &dir, None, Some(&events)))
        .collect::<Vec<_>>();

    for child in &mut children {
        assert!(child.wait().expect("wait for worker").success());
    }

    let mut active = 0usize;
    let mut maximum = 0usize;
    let mut entries = 0;
    for event in fs::read_to_string(events).expect("read events").lines() {
        match event {
            "+" => {
                active += 1;
                entries += 1;
                maximum = maximum.max(active);
            }
            "-" => active = active.checked_sub(1).expect("balanced exit event"),
            other => panic!("unexpected event {other}"),
        }
    }
    assert_eq!(entries, 12);
    assert_eq!(active, 0);
    assert!(maximum <= 2, "observed {maximum} simultaneous holders");
}

#[test]
fn killing_holder_releases_slot_immediately() {
    let temp = TempDir::new().expect("temporary directory");
    let dir = temp.path().join("pool");
    slots::ensure_pool(&dir, 1).expect("create pool");
    let ready = temp.path().join("ready");
    let mut child = spawn_child("hold", &dir, Some(&ready), None);
    wait_for(Duration::from_secs(5), || ready.exists());

    ferric::sig::kill_child(&mut child).expect("kill holder");
    assert!(!child.wait().expect("wait for killed child").success());

    let entry = Entry::current("parent-test", "test");
    let deadline = Instant::now() + Duration::from_secs(1);
    let acquired = loop {
        match slots::try_acquire(&dir, &entry).expect("try acquire") {
            Some(slot) => break Some(slot),
            None if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            None => break None,
        }
    };
    assert!(acquired.is_some(), "slot remained locked after child death");
}

#[test]
fn waiter_is_visible_until_acquired_and_dead_waiters_are_removed() {
    let temp = TempDir::new().expect("temporary directory");
    let dir = temp.path().join("pool");
    slots::ensure_pool(&dir, 1).expect("create pool");
    let parent = Entry::current("parent-test", "test");
    let (_slot, held) = slots::try_acquire(&dir, &parent)
        .expect("try acquire")
        .expect("free pool");
    let acquired_marker = temp.path().join("acquired");
    let mut waiter = spawn_child("wait", &dir, Some(&acquired_marker), None);
    let waiter_pid = waiter.id();

    wait_for(Duration::from_secs(5), || {
        slots::usage(&dir)
            .is_ok_and(|usage| usage.waiting.iter().any(|entry| entry.pid == waiter_pid))
    });
    assert!(!acquired_marker.exists());
    drop(held);
    wait_for(Duration::from_secs(5), || acquired_marker.exists());
    assert!(
        slots::usage(&dir)
            .expect("usage after acquisition")
            .waiting
            .iter()
            .all(|entry| entry.pid != waiter_pid)
    );
    assert!(waiter.wait().expect("wait for acquired child").success());

    let (_slot, held) = slots::try_acquire(&dir, &parent)
        .expect("try acquire again")
        .expect("free pool");
    let dead_marker = temp.path().join("dead-waiter-marker");
    let mut dead_waiter = spawn_child("wait", &dir, Some(&dead_marker), None);
    let dead_pid = dead_waiter.id();
    wait_for(Duration::from_secs(5), || {
        slots::usage(&dir)
            .is_ok_and(|usage| usage.waiting.iter().any(|entry| entry.pid == dead_pid))
    });
    ferric::sig::kill_child(&mut dead_waiter).expect("kill waiting child");
    assert!(
        !dead_waiter
            .wait()
            .expect("wait for killed waiter")
            .success()
    );
    let usage = slots::usage(&dir).expect("usage removes dead waiter");
    assert!(usage.waiting.iter().all(|entry| entry.pid != dead_pid));
    assert!(!dir.join("waiting").join(dead_pid.to_string()).exists());
    drop(held);
}

#[test]
fn shrinking_drains_slots_and_growing_preserves_files() {
    let temp = TempDir::new().expect("temporary directory");
    let dir = temp.path().join("pool");
    slots::ensure_pool(&dir, 2).expect("create pool");
    let inode_before = fs::metadata(dir.join("slot-1"))
        .expect("slot 1 metadata")
        .ino();
    let entry = Entry::current("parent-test", "test");
    let first = slots::try_acquire(&dir, &entry)
        .expect("first try")
        .expect("first slot");
    let second = slots::try_acquire(&dir, &entry)
        .expect("second try")
        .expect("second slot");

    slots::ensure_pool(&dir, 1).expect("shrink pool");
    let usage = slots::usage(&dir).expect("usage after shrink");
    assert!(
        usage
            .held
            .iter()
            .any(|held| held.slot == 1 && held.draining)
    );
    assert!(
        slots::try_acquire(&dir, &entry)
            .expect("try while full")
            .is_none()
    );

    slots::ensure_pool(&dir, 3).expect("grow pool");
    assert_eq!(
        fs::metadata(dir.join("slot-1"))
            .expect("slot 1 metadata after resize")
            .ino(),
        inode_before
    );
    let third = slots::try_acquire(&dir, &entry)
        .expect("take newly grown slot")
        .expect("third slot available");
    assert_eq!(slots::usage(&dir).expect("usage at capacity").held.len(), 3);
    assert!(
        slots::try_acquire(&dir, &entry)
            .expect("pool is full")
            .is_none()
    );
    drop((first, second, third));
}

#[test]
fn zero_capacity_is_rejected() {
    let temp = TempDir::new().expect("temporary directory");
    let dir = temp.path().join("pool");
    slots::ensure_pool(&dir, 0).expect("create zero-capacity pool");
    let error = slots::try_acquire(&dir, &Entry::current("parent-test", "test"))
        .expect_err("zero capacity is invalid");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

#[test]
fn racing_creates_of_one_new_file_both_open_it() {
    // macOS can fail an `O_CREAT` open with ENOENT when another
    // process or thread creates the same new name at the same moment (about
    // 2 in 100). A pool's ledger file is made on first use, so two commands
    // reading a new pool raced on it. Every racing create must open the file.
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    for round in 0..500 {
        let dir = root.join(format!("d{round}"));
        std::fs::create_dir(&dir).unwrap();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let racers: Vec<_> = (0..2)
            .map(|_| {
                let dir = dir.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    let dir = ferric::fsat::Dir::open(&dir).unwrap();
                    barrier.wait();
                    dir.open_file(
                        std::ffi::OsStr::new("ledger.lock"),
                        libc::O_RDWR | libc::O_CREAT,
                    )
                    .map(|_| ())
                })
            })
            .collect();
        for racer in racers {
            let opened = racer.join().unwrap();
            assert!(opened.is_ok(), "round {round}: {opened:?}");
        }
    }
}

fn ferric_bin() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_ferric"))
}

#[test]
fn slots_read_only_does_not_create_rewrite_or_remove_state() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = TempDir::new().expect("temporary directory");
    let missing_home = temp.path().join("absent-home");

    // Missing home: reports no_record and creates nothing.
    let out = Command::new(ferric_bin())
        .args(["--home"])
        .arg(&missing_home)
        .args(["slots", "--read-only", "--json"])
        .output()
        .expect("run ferric slots --read-only on missing home");
    assert!(
        out.status.success(),
        "{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !missing_home.exists(),
        "read-only probe created FERRIC_HOME"
    );
    let pools: Vec<slots::ReadOnlyPool> =
        serde_json::from_slice(&out.stdout).expect("parse read-only pools");
    assert_eq!(pools.len(), 3);
    assert!(
        pools
            .iter()
            .all(|p| p.state == ferric::lease::ProbeState::NoRecord)
    );

    // Pool without ledger.lock and with a stale waiter file:
    // must not create ledger.lock or remove the stale waiter.
    let home = temp.path().join("home-no-ledger");
    let build_dir = home.join("slots/build");
    fs::create_dir_all(build_dir.join("waiting")).expect("create pool dirs");
    fs::write(build_dir.join("capacity"), "2\n").expect("write capacity");
    fs::write(build_dir.join("slot-0"), "").expect("create slot-0");
    // slot-1 is intentionally missing.
    let stale_waiter = build_dir.join("waiting/999999");
    fs::write(&stale_waiter, "stale").expect("create stale waiter");

    let out = Command::new(ferric_bin())
        .args(["--home"])
        .arg(&home)
        .args(["slots", "--read-only", "--json"])
        .output()
        .expect("run ferric slots --read-only");
    assert!(
        out.status.success(),
        "{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !build_dir.join("ledger.lock").exists(),
        "read-only created ledger.lock"
    );
    assert!(
        stale_waiter.exists(),
        "read-only removed stale waiter record"
    );
    let pools: Vec<slots::ReadOnlyPool> =
        serde_json::from_slice(&out.stdout).expect("parse read-only pools");
    let build = pools
        .iter()
        .find(|p| p.pool == "build")
        .expect("build pool");
    assert_eq!(build.ledger, ferric::lease::ProbeState::NoRecord);
    assert_eq!(build.slots.len(), 2);
    assert_eq!(build.slots[0].state, ferric::lease::ProbeState::Free);
    assert_eq!(build.slots[1].state, ferric::lease::ProbeState::NoRecord);
    // Missing slot-1 must not let the pool summarize as Free.
    assert_eq!(build.state, ferric::lease::ProbeState::Unknown);
    assert_eq!(build.waiters.len(), 1);
    assert_eq!(build.waiters[0].name, "999999");
    assert_eq!(build.waiters[0].state, ferric::lease::ProbeState::Free);

    // Existing pool with ledger.lock and ledger.owner:
    // ledger files stay untouched, held slot is busy, unreadable slot is unknown.
    let home2 = temp.path().join("home-with-ledger");
    let build2 = home2.join("slots/build");
    fs::create_dir_all(home2.join("slots")).expect("create slots dir");
    slots::ensure_pool(&build2, 2).expect("create pool");
    let entry = Entry::current("build", "test");
    let (held_slot, held_file) = slots::try_acquire(&build2, &entry)
        .expect("acquire slot")
        .expect("slot free");
    let other_slot = 1 - held_slot;
    let other_path = build2.join(format!("slot-{other_slot}"));
    // Replace other_slot with a symlink so fsat refuses it even under root.
    fs::remove_file(&other_path).expect("remove other slot");
    std::os::unix::fs::symlink(build2.join("capacity"), &other_path).expect("symlink slot");

    let owner_before = fs::read(build2.join("ledger.owner")).expect("read ledger.owner");
    let ledger_ino_before = fs::metadata(build2.join("ledger.lock"))
        .expect("ledger meta")
        .ino();
    let owner_ino_before = fs::metadata(build2.join("ledger.owner"))
        .expect("owner meta")
        .ino();

    let out = Command::new(ferric_bin())
        .args(["--home"])
        .arg(&home2)
        .args(["slots", "--read-only", "--json"])
        .output()
        .expect("run ferric slots --read-only on busy+unreadable pool");
    assert!(
        out.status.success(),
        "{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read(build2.join("ledger.owner")).expect("ledger.owner after"),
        owner_before
    );
    assert_eq!(
        fs::metadata(build2.join("ledger.lock"))
            .expect("ledger meta after")
            .ino(),
        ledger_ino_before
    );
    assert_eq!(
        fs::metadata(build2.join("ledger.owner"))
            .expect("owner meta after")
            .ino(),
        owner_ino_before
    );

    let pools: Vec<slots::ReadOnlyPool> =
        serde_json::from_slice(&out.stdout).expect("parse read-only pools");
    let build = pools
        .iter()
        .find(|p| p.pool == "build")
        .expect("build pool");
    assert_eq!(build.ledger, ferric::lease::ProbeState::Free);
    assert_eq!(build.state, ferric::lease::ProbeState::Unknown);
    assert_eq!(
        build.slots[held_slot].state,
        ferric::lease::ProbeState::Busy
    );
    assert_eq!(
        build.slots[other_slot].state,
        ferric::lease::ProbeState::Unknown
    );
    drop(held_file);

    // Unreadable ledger.lock via chmod 0o000 (non-root) reports Unknown, never Free.
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        let ledger_path = build2.join("ledger.lock");
        fs::set_permissions(&ledger_path, fs::Permissions::from_mode(0o000)).expect("chmod 000");
        let probed = slots::read_only(&build2);
        fs::set_permissions(&ledger_path, fs::Permissions::from_mode(0o644))
            .expect("restore chmod");
        assert_eq!(probed.ledger, ferric::lease::ProbeState::Unknown);
        assert_eq!(probed.state, ferric::lease::ProbeState::Unknown);
    }
}

#[test]
fn target_lease_read_only_distinguishes_states_without_creating_files() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = TempDir::new().expect("temporary directory");
    let home_root = temp.path().join("ferric-home");
    let target_dir = temp.path().join("worktree/target");
    fs::create_dir_all(&target_dir).expect("create target dir");

    // Before FERRIC_HOME or leases/ exists: no_record, creates nothing, reports requested path.
    let out = Command::new(ferric_bin())
        .args(["--home"])
        .arg(&home_root)
        .args(["targets", "lease", "--json"])
        .arg(&target_dir)
        .output()
        .expect("run ferric targets lease on missing home");
    assert!(
        out.status.success(),
        "{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !home_root.exists(),
        "read-only lease probe created FERRIC_HOME"
    );
    let probe: ferric::lease::LeaseProbe =
        serde_json::from_slice(&out.stdout).expect("parse lease probe");
    assert_eq!(probe.requested_path, target_dir);
    assert_eq!(probe.state, ferric::lease::ProbeState::NoRecord);

    // Create FERRIC_HOME and take a shared lease: exclusive probe must report Busy.
    fs::create_dir_all(&home_root).expect("create home");
    let home = ferric::home::Home::at(&home_root);
    let canonical_target = target_dir.canonicalize().expect("canonical target");
    let id = ferric::target::target_id(&canonical_target);

    let shared = ferric::lease::shared(&home, &id, || {}).expect("take shared lease");
    let out = Command::new(ferric_bin())
        .args(["--home"])
        .arg(&home_root)
        .args(["targets", "lease", "--json"])
        .arg(&target_dir)
        .output()
        .expect("run ferric targets lease while shared held");
    assert!(
        out.status.success(),
        "{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let probe: ferric::lease::LeaseProbe =
        serde_json::from_slice(&out.stdout).expect("parse lease probe");
    assert_eq!(probe.requested_path, target_dir);
    assert_eq!(probe.state, ferric::lease::ProbeState::Busy);
    drop(shared);

    // Released: probe reports Free.
    let probe = ferric::lease::probe_path(&home, &target_dir);
    assert_eq!(probe.state, ferric::lease::ProbeState::Free);

    // Exclusive holder: exclusive probe must report Busy.
    let exclusive = ferric::lease::try_exclusive(&home, &id)
        .expect("try exclusive")
        .expect("lease free");
    let probe = ferric::lease::probe_path(&home, &target_dir);
    assert_eq!(probe.state, ferric::lease::ProbeState::Busy);
    drop(exclusive);

    // Symlink lease file: fsat refuses it -> Unknown, never Free.
    let lease_file = ferric::lease::path(&home, &id);
    fs::remove_file(&lease_file).expect("remove lease file");
    std::os::unix::fs::symlink(&target_dir, &lease_file).expect("symlink lease file");
    let probe = ferric::lease::probe_path(&home, &target_dir);
    assert_eq!(probe.state, ferric::lease::ProbeState::Unknown);
    fs::remove_file(&lease_file).expect("remove symlink");

    // Missing lease file again: NoRecord, never Free.
    let probe = ferric::lease::probe_path(&home, &target_dir);
    assert_eq!(probe.state, ferric::lease::ProbeState::NoRecord);

    // Unreadable lease file via chmod 0o000 (non-root) -> Unknown, never Free.
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        fs::write(&lease_file, "").expect("create lease file");
        fs::set_permissions(&lease_file, fs::Permissions::from_mode(0o000)).expect("chmod 000");
        let probe = ferric::lease::probe_path(&home, &target_dir);
        fs::set_permissions(&lease_file, fs::Permissions::from_mode(0o644)).expect("restore chmod");
        assert_eq!(probe.state, ferric::lease::ProbeState::Unknown);
    }
}

#[test]
fn slots_read_only_absent_ledger_never_reports_free() {
    let temp = TempDir::new().expect("temporary directory");

    // Empty pool directory without ledger.lock reports no_record.
    let empty_pool = temp.path().join("empty-build");
    fs::create_dir(&empty_pool).expect("create empty pool dir");
    let probed = slots::read_only(&empty_pool);
    assert!(!empty_pool.join("ledger.lock").exists());
    assert_eq!(probed.ledger, ferric::lease::ProbeState::NoRecord);
    assert_eq!(probed.state, ferric::lease::ProbeState::NoRecord);

    // Pool directory with unlocked slot records but no ledger.lock reports unknown, never free.
    let unledgered_pool = temp.path().join("unledgered-build");
    fs::create_dir(&unledgered_pool).expect("create unledgered pool dir");
    fs::write(unledgered_pool.join("capacity"), "1\n").expect("write capacity");
    fs::write(unledgered_pool.join("slot-0"), "").expect("create slot-0");
    let probed = slots::read_only(&unledgered_pool);
    assert!(!unledgered_pool.join("ledger.lock").exists());
    assert_eq!(probed.ledger, ferric::lease::ProbeState::NoRecord);
    assert_eq!(probed.slots.len(), 1);
    assert_eq!(probed.slots[0].state, ferric::lease::ProbeState::Free);
    assert_eq!(probed.state, ferric::lease::ProbeState::Unknown);
}
