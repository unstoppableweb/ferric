use std::ffi::OsStr;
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

fn child_command(mode: &str, dir: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().expect("test executable"));
    command
        .arg("--exact")
        .arg("child_process")
        .arg("--nocapture")
        .env(CHILD_MODE, mode)
        .env(POOL_DIR, dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    command
}

fn spawn_child(mode: &str, dir: &Path, marker: Option<&Path>, events: Option<&Path>) -> Child {
    let mut command = child_command(mode, dir);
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
        #[cfg(debug_assertions)]
        "publish" => {
            let _waiter = slots::wait_record(&dir, &entry).unwrap();
            ferric::fault::pause("waiter.published");
        }
        #[cfg(debug_assertions)]
        "blocked-publish" => {
            let error = slots::wait_record(&dir, &entry).unwrap_err();
            assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
        }
        "census" => {
            use ferric::lease::ProbeState::Free;

            let probed = slots::read_only(&dir);
            let claims = &probed.claims;
            let detail = || {
                let count = claims.len();
                let info: Vec<_> = claims.iter().map(|row| (row.state, &row.detail)).collect();
                format!(
                    "pool={:?} ledger={:?} detail={:?} count={count} claims={info:?}",
                    probed.state, probed.ledger, probed.detail
                )
            };
            assert_eq!(probed.state, Free, "pool state: {}", detail());
            assert_eq!(claims.len(), 1, "claim count: {}", detail());
            assert_eq!(claims[0].state, Free, "claim state: {}", detail());
        }
        "admit" => {
            assert!(matches!(
                slots::admit(&dir, &entry, None, true).expect("admit"),
                slots::Admit::Owned(_)
            ));
        }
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

fn symlink_fixture(dir: &ferric::fsat::Dir, name: &str) {
    use std::ffi::CString;
    use std::os::fd::{AsFd as _, AsRawFd as _};

    let name = CString::new(name).expect("entry name has no NUL");
    // SAFETY: `dir` is an open checked directory descriptor and both names are valid C strings.
    let result =
        unsafe { libc::symlinkat(c"unused".as_ptr(), dir.as_fd().as_raw_fd(), name.as_ptr()) };
    assert_eq!(result, 0, "{}", std::io::Error::last_os_error());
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
    let temp_fd = ferric::fsat::Dir::open(&temp.path().canonicalize().expect("canonical temp"))
        .expect("open temp dir");
    let home = temp.path().join("home-no-ledger");
    let build_fd = temp_fd
        .make_child(std::ffi::OsStr::new("home-no-ledger"))
        .expect("create home")
        .make_child(std::ffi::OsStr::new("slots"))
        .expect("create slots")
        .make_child(std::ffi::OsStr::new("build"))
        .expect("create build");
    build_fd
        .write_atomic(std::ffi::OsStr::new("capacity"), b"2\n", false)
        .expect("write capacity");
    build_fd
        .write_atomic(std::ffi::OsStr::new("slot-0"), b"", false)
        .expect("create slot-0");
    // slot-1 is intentionally missing.
    let waiting_fd = build_fd
        .make_child(std::ffi::OsStr::new("waiting"))
        .expect("create waiting dir");
    waiting_fd
        .write_atomic(std::ffi::OsStr::new("999999"), b"stale", false)
        .expect("create stale waiter");

    let out = Command::new(ferric_bin())
        .args(["--home"])
        .arg(&home)
        .args(["slots", "--read-only", "--json"])
        .output()
        .expect("run ferric slots --read-only");
    assert_eq!(out.status.code(), Some(89));
    assert!(
        build_fd
            .stat(std::ffi::OsStr::new("ledger.lock"))
            .expect("stat ledger.lock")
            .is_none(),
        "read-only created ledger.lock"
    );
    assert!(
        waiting_fd
            .stat(std::ffi::OsStr::new("999999"))
            .expect("stat stale waiter")
            .is_some(),
        "read-only removed stale waiter record"
    );
    let pools: Vec<slots::ReadOnlyPool> =
        serde_json::from_slice(&out.stdout).expect("parse read-only pools");
    let build = pools
        .iter()
        .find(|p| p.pool == "build")
        .expect("build pool");
    assert_eq!(build.ledger, ferric::lease::ProbeState::NoRecord);
    assert!(build.slots.is_empty());
    assert!(build.claims.is_empty());
    assert!(build.waiters.is_empty());
    assert_eq!(build.state, ferric::lease::ProbeState::Unknown);

    // Existing pool with ledger.lock and ledger.owner:
    // ledger files stay untouched, held slot is busy, unreadable slot is unknown.
    let home2 = temp.path().join("home-with-ledger");
    let build2 = home2.join("slots/build");
    fs::create_dir_all(home2.join("slots")).expect("create slots dir");
    slots::ensure_pool(&build2, 2).expect("create pool");
    let build2_fd = ferric::fsat::Dir::open_last(&build2).expect("open build2 dir");
    let entry = Entry::current("build", "test");
    let (held_slot, held_file) = slots::try_acquire(&build2, &entry)
        .expect("acquire slot")
        .expect("slot free");
    let busy = Command::new(ferric_bin())
        .arg("--home")
        .arg(&home2)
        .args(["slots", "--read-only"])
        .output()
        .expect("probe busy slot");
    assert_eq!(busy.status.code(), Some(89));
    assert!(String::from_utf8_lossy(&busy.stdout).contains("build: state=busy"));
    let other_slot = 1 - held_slot;
    let other_name = format!("slot-{other_slot}");
    // Replace other_slot with a symlink so fsat refuses it even under root.
    build2_fd
        .unlink(std::ffi::OsStr::new(&other_name))
        .expect("remove other slot");
    symlink_fixture(&build2_fd, &other_name);

    let owner_before = build2_fd
        .read_text(std::ffi::OsStr::new("ledger.owner"))
        .expect("read ledger.owner");
    let ledger_ids_before = build2_fd
        .stat(std::ffi::OsStr::new("ledger.lock"))
        .expect("ledger stat")
        .expect("ledger exists")
        .ids;
    let owner_ids_before = build2_fd
        .stat(std::ffi::OsStr::new("ledger.owner"))
        .expect("owner stat")
        .expect("owner exists")
        .ids;

    let out = Command::new(ferric_bin())
        .args(["--home"])
        .arg(&home2)
        .args(["slots", "--read-only", "--json"])
        .output()
        .expect("run ferric slots --read-only on busy+unreadable pool");
    assert_eq!(out.status.code(), Some(89));
    assert_eq!(
        build2_fd
            .read_text(std::ffi::OsStr::new("ledger.owner"))
            .expect("ledger.owner after"),
        owner_before
    );
    assert_eq!(
        build2_fd
            .stat(std::ffi::OsStr::new("ledger.lock"))
            .expect("ledger stat after")
            .expect("ledger exists after")
            .ids,
        ledger_ids_before
    );
    assert_eq!(
        build2_fd
            .stat(std::ffi::OsStr::new("ledger.owner"))
            .expect("owner stat after")
            .expect("owner exists after")
            .ids,
        owner_ids_before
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
        let ledger_file = build2_fd
            .open_existing(std::ffi::OsStr::new("ledger.lock"), false)
            .expect("open ledger")
            .expect("ledger exists");
        let permissions = ledger_file
            .metadata()
            .expect("ledger metadata")
            .permissions();
        ledger_file
            .set_permissions(fs::Permissions::from_mode(0o000))
            .expect("chmod 000");
        let probed = slots::read_only(&build2);
        ledger_file
            .set_permissions(permissions)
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
    let check = |state: ferric::lease::ProbeState, code| {
        for args in [&["leases"][..], &["targets", "lease", "--json"]] {
            let out = Command::new(ferric_bin())
                .arg("--home")
                .arg(&home_root)
                .args(args)
                .arg(&target_dir)
                .output()
                .expect("probe target lease");
            assert_eq!(out.status.code(), Some(code), "{args:?}: {out:?}");
            if args.contains(&"--json") {
                let probe: ferric::lease::LeaseProbe = serde_json::from_slice(&out.stdout).unwrap();
                assert_eq!(probe.requested_path, target_dir);
                assert_eq!(probe.state, state);
            } else {
                let text = String::from_utf8(out.stdout).unwrap();
                let expected = format!("state: {}", state.label());
                assert!(text.lines().any(|line| line == expected));
            }
        }
    };
    check(ferric::lease::ProbeState::NoRecord, 0);
    assert!(
        !home_root.exists(),
        "read-only lease probe created FERRIC_HOME"
    );

    // Create FERRIC_HOME and take a shared lease: exclusive probe must report Busy.
    fs::create_dir_all(&home_root).expect("create home");
    let home = ferric::home::Home::at(&home_root);
    let canonical_target = target_dir.canonicalize().expect("canonical target");
    let id = ferric::target::target_id(&canonical_target);

    let shared = ferric::lease::shared(&home, &id, || {}).expect("take shared lease");
    check(ferric::lease::ProbeState::Busy, 89);
    // The copy models a descriptor that a child inherits at fork.
    let _shared_copy = shared.try_clone().expect("clone shared lease");
    shared.unlock().expect("unlock shared lease");
    drop(shared);

    // Released: probe reports Free.
    check(ferric::lease::ProbeState::Free, 0);

    // Exclusive holder: exclusive probe must report Busy.
    let exclusive = ferric::lease::try_exclusive(&home, &id)
        .expect("try exclusive")
        .expect("lease free");
    let probe = ferric::lease::probe_path(&home, &target_dir);
    assert_eq!(probe.state, ferric::lease::ProbeState::Busy);
    drop(exclusive);

    // Symlink lease file: fsat refuses it -> Unknown, never Free.
    let leases_fd = ferric::fsat::Dir::open_last(&home.leases_dir()).expect("open leases dir");
    let lease_name = format!("{id}.lock");
    leases_fd
        .unlink(std::ffi::OsStr::new(&lease_name))
        .expect("remove lease file");
    symlink_fixture(&leases_fd, &lease_name);
    check(ferric::lease::ProbeState::Unknown, 89);
    leases_fd
        .unlink(std::ffi::OsStr::new(&lease_name))
        .expect("remove symlink");

    // Missing lease file again: NoRecord, never Free.
    let probe = ferric::lease::probe_path(&home, &target_dir);
    assert_eq!(probe.state, ferric::lease::ProbeState::NoRecord);

    // Unreadable lease file via chmod 0o000 (non-root) -> Unknown, never Free.
    // SAFETY: geteuid has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        leases_fd
            .write_atomic(std::ffi::OsStr::new(&lease_name), b"", false)
            .expect("create lease file");
        let lease_file = leases_fd
            .open_existing(std::ffi::OsStr::new(&lease_name), false)
            .expect("open lease")
            .expect("lease exists");
        let permissions = lease_file.metadata().expect("lease metadata").permissions();
        lease_file
            .set_permissions(fs::Permissions::from_mode(0o000))
            .expect("chmod 000");
        let probe = ferric::lease::probe_path(&home, &target_dir);
        lease_file
            .set_permissions(permissions)
            .expect("restore chmod");
        assert_eq!(probe.state, ferric::lease::ProbeState::Unknown);
    }
}

#[test]
fn slots_read_only_absent_ledger_never_reports_free() {
    let temp = TempDir::new().expect("temporary directory");
    let temp_root = temp.path().canonicalize().expect("canonical temp");
    let temp_fd = ferric::fsat::Dir::open(&temp_root).expect("open temp dir");

    // Empty pool directory without ledger.lock reports no_record.
    let empty_pool = temp_root.join("empty-build");
    let empty_fd = temp_fd
        .make_child(std::ffi::OsStr::new("empty-build"))
        .expect("create empty pool dir");
    let probed = slots::read_only(&empty_pool);
    assert!(
        empty_fd
            .stat(std::ffi::OsStr::new("ledger.lock"))
            .expect("stat ledger.lock")
            .is_none()
    );
    assert_eq!(probed.ledger, ferric::lease::ProbeState::NoRecord);
    assert_eq!(probed.state, ferric::lease::ProbeState::NoRecord);

    // Pool directory with unlocked slot and claim records but no ledger.lock reports unknown
    // without probing slots or claims.
    let unledgered_pool = temp_root.join("unledgered-build");
    let pool_fd = temp_fd
        .make_child(std::ffi::OsStr::new("unledgered-build"))
        .expect("create unledgered pool dir");
    pool_fd
        .write_atomic(std::ffi::OsStr::new("capacity"), b"1\n", false)
        .expect("write capacity");
    pool_fd
        .write_atomic(std::ffi::OsStr::new("slot-0"), b"", false)
        .expect("create slot-0");
    pool_fd
        .make_child(std::ffi::OsStr::new("nest"))
        .expect("create nest dir")
        .write_atomic(std::ffi::OsStr::new("0-999999-1"), b"", false)
        .expect("create stale claim");
    let probed = slots::read_only(&unledgered_pool);
    assert!(
        pool_fd
            .stat(std::ffi::OsStr::new("ledger.lock"))
            .expect("stat ledger.lock")
            .is_none()
    );
    assert_eq!(probed.ledger, ferric::lease::ProbeState::NoRecord);
    assert!(probed.slots.is_empty());
    assert!(probed.claims.is_empty());
    assert_eq!(probed.state, ferric::lease::ProbeState::Unknown);
    assert_eq!(probed.detail.as_deref(), Some("ledger.lock does not exist"));
}

#[test]
fn slots_read_only_missing_capacity_and_missing_active_slot_report_unknown() {
    let temp = TempDir::new().expect("temporary directory");
    let temp_root = temp.path().canonicalize().expect("canonical temp");
    let temp_fd = ferric::fsat::Dir::open(&temp_root).expect("open temp dir");

    // Interrupted setup with ledger.lock and slot-0, but no capacity file.
    let no_cap_pool = temp_root.join("no-capacity");
    let no_cap_fd = temp_fd
        .make_child(std::ffi::OsStr::new("no-capacity"))
        .expect("create no-cap pool");
    no_cap_fd
        .write_atomic(std::ffi::OsStr::new("ledger.lock"), b"", false)
        .expect("create ledger.lock");
    no_cap_fd
        .write_atomic(std::ffi::OsStr::new("slot-0"), b"", false)
        .expect("create slot-0");
    let probed = slots::read_only(&no_cap_pool);
    assert_eq!(probed.ledger, ferric::lease::ProbeState::Free);
    assert_eq!(probed.capacity, None);
    assert_eq!(probed.slots.len(), 1);
    assert_eq!(probed.slots[0].state, ferric::lease::ProbeState::Free);
    assert_eq!(probed.state, ferric::lease::ProbeState::Unknown);
    assert_eq!(
        probed.detail.as_deref(),
        Some("capacity file does not exist")
    );

    // Unlocked ledger.lock, capacity 2, slot-0 present, slot-1 absent.
    let missing_slot_pool = temp_root.join("missing-active-slot");
    let missing_fd = temp_fd
        .make_child(std::ffi::OsStr::new("missing-active-slot"))
        .expect("create missing-slot pool");
    missing_fd
        .write_atomic(std::ffi::OsStr::new("ledger.lock"), b"", false)
        .expect("create ledger.lock");
    missing_fd
        .write_atomic(std::ffi::OsStr::new("capacity"), b"2\n", false)
        .expect("write capacity");
    missing_fd
        .write_atomic(std::ffi::OsStr::new("slot-0"), b"", false)
        .expect("create slot-0");
    let probed = slots::read_only(&missing_slot_pool);
    assert_eq!(probed.ledger, ferric::lease::ProbeState::Free);
    assert_eq!(probed.capacity, Some(2));
    assert_eq!(probed.slots.len(), 2);
    assert_eq!(probed.slots[0].state, ferric::lease::ProbeState::Free);
    assert_eq!(probed.slots[1].state, ferric::lease::ProbeState::NoRecord);
    assert_eq!(probed.state, ferric::lease::ProbeState::Unknown);
    assert_eq!(
        probed.detail.as_deref(),
        Some("one or more slot files do not exist")
    );
}

#[test]
fn slots_read_only_space_queue_preserves_waiter() {
    let temp = TempDir::new().expect("temporary directory");
    let temp_fd = ferric::fsat::Dir::open(&temp.path().canonicalize().expect("canonical temp"))
        .expect("open temp dir");
    let home_root = temp.path().join("home-space-queue");
    let home_fd = temp_fd
        .make_child(std::ffi::OsStr::new("home-space-queue"))
        .expect("create home");
    let space_fd = home_fd
        .make_child(std::ffi::OsStr::new("slots"))
        .expect("create slots")
        .make_child(std::ffi::OsStr::new("space"))
        .expect("create space");
    let waiting_fd = space_fd
        .make_child(std::ffi::OsStr::new("waiting"))
        .expect("create space waiting");
    waiting_fd
        .write_atomic(std::ffi::OsStr::new("424242"), b"stale", false)
        .expect("create stale space waiter");

    // `ferric slots --read-only --json` reports the space queue with an
    // unlocked retained waiter as Free without requiring ledger.lock or removing it.
    let out = Command::new(ferric_bin())
        .args(["--home"])
        .arg(&home_root)
        .args(["slots", "--read-only", "--json"])
        .output()
        .expect("run ferric slots --read-only on space queue");
    assert!(
        out.status.success(),
        "{:?}",
        String::from_utf8_lossy(&out.stderr)
    );
    let pools: Vec<slots::ReadOnlyPool> =
        serde_json::from_slice(&out.stdout).expect("parse read-only pools");
    let space = pools
        .iter()
        .find(|p| p.pool == "space")
        .expect("space queue present");
    assert_eq!(space.state, ferric::lease::ProbeState::Free);
    assert_eq!(space.ledger, ferric::lease::ProbeState::NoRecord);
    assert_eq!(space.waiters.len(), 1);
    assert_eq!(space.waiters[0].name, "424242");
    assert_eq!(space.waiters[0].state, ferric::lease::ProbeState::Free);
    assert!(
        waiting_fd
            .stat(std::ffi::OsStr::new("424242"))
            .expect("stat space waiter")
            .is_some(),
        "read-only removed stale space waiter"
    );

    // When space/ledger.lock exists, check presence and readability without locking it.
    // Hold an exclusive lock on space/ledger.lock to detect any lock attempt.
    let space_ledger = space_fd
        .open_file(
            std::ffi::OsStr::new("ledger.lock"),
            libc::O_RDWR | libc::O_CREAT,
        )
        .expect("create space ledger.lock");
    space_ledger.try_lock().expect("lock space ledger.lock");
    let space_with_ledger = slots::read_only_wait_queue(&home_root.join("slots/space"));
    assert_eq!(space_with_ledger.state, ferric::lease::ProbeState::Free);
    assert_eq!(space_with_ledger.ledger, ferric::lease::ProbeState::Unknown);
    assert_eq!(
        space_with_ledger.ledger_file,
        Some(slots::FilePresence::Readable)
    );

    // When space/ledger.lock exists without waiting/, CLI still reports the space row.
    waiting_fd
        .unlink(std::ffi::OsStr::new("424242"))
        .expect("remove waiter");
    space_fd
        .remove_dir(std::ffi::OsStr::new("waiting"))
        .expect("remove waiting dir");
    let out = Command::new(ferric_bin())
        .args(["--home"])
        .arg(&home_root)
        .args(["slots", "--read-only", "--json"])
        .output()
        .expect("run ferric slots --read-only with space ledger only");
    assert_eq!(out.status.code(), Some(89));
    let pools: Vec<slots::ReadOnlyPool> =
        serde_json::from_slice(&out.stdout).expect("parse read-only pools");
    let space = pools
        .iter()
        .find(|p| p.pool == "space")
        .expect("space row retained when ledger exists without waiting/");
    assert_eq!(space.state, ferric::lease::ProbeState::NoRecord);
    assert_eq!(space.ledger, ferric::lease::ProbeState::Unknown);
    assert_eq!(space.ledger_file, Some(slots::FilePresence::Readable));
    drop(space_ledger);

    // When space/ is a symlink (inaccessible), state, ledger, and ledger_file report Unknown.
    let bad_home_fd = temp_fd
        .make_child(std::ffi::OsStr::new("home-bad-space"))
        .expect("create bad space home");
    let bad_slots_fd = bad_home_fd
        .make_child(std::ffi::OsStr::new("slots"))
        .expect("create bad slots dir");
    symlink_fixture(&bad_slots_fd, "space");
    let bad_space = slots::read_only_wait_queue(&temp.path().join("home-bad-space/slots/space"));
    assert_eq!(bad_space.state, ferric::lease::ProbeState::Unknown);
    assert_eq!(bad_space.ledger, ferric::lease::ProbeState::Unknown);
    assert_eq!(bad_space.ledger_file, Some(slots::FilePresence::Unknown));
}

#[test]
fn slots_read_only_incomplete_and_legacy_records() {
    use std::io::Write as _;

    let temp = TempDir::new().expect("temporary directory");
    let temp_root = temp.path().canonicalize().expect("canonical temp");
    let temp_fd = ferric::fsat::Dir::open(&temp_root).expect("open temp dir");

    // Busy slot must not mask a missing active slot in pool summary.
    let incomplete_path = temp_root.join("busy-incomplete");
    let incomplete_fd = temp_fd
        .make_child(std::ffi::OsStr::new("busy-incomplete"))
        .expect("create busy-incomplete pool");
    incomplete_fd
        .write_atomic(std::ffi::OsStr::new("ledger.lock"), b"", false)
        .expect("create ledger.lock");
    incomplete_fd
        .write_atomic(std::ffi::OsStr::new("capacity"), b"2\n", false)
        .expect("write capacity");
    let mut slot0 = incomplete_fd
        .open_file(std::ffi::OsStr::new("slot-0"), libc::O_RDWR | libc::O_CREAT)
        .expect("create slot-0");
    slot0.try_lock().expect("lock slot-0");
    // Truncated legacy JSON (`Decoded::Legacy(None)`) must report RecordState::Unknown.
    slot0
        .write_all(b"{\"pid\"")
        .expect("write truncated legacy");
    // slot-1 is intentionally absent.

    let probed = slots::read_only(&incomplete_path);
    assert_eq!(probed.slots.len(), 2);
    assert_eq!(probed.slots[0].state, ferric::lease::ProbeState::Busy);
    assert_eq!(
        probed.slots[0].record_state,
        Some(slots::RecordState::Unknown)
    );
    assert_eq!(probed.slots[1].state, ferric::lease::ProbeState::NoRecord);
    assert_eq!(probed.state, ferric::lease::ProbeState::Unknown);
    assert_eq!(
        probed.detail.as_deref(),
        Some("one or more slot files do not exist")
    );
    drop(slot0);

    // All slots missing with a busy waiter must summarize as Unknown, not NoRecord.
    let all_missing_path = temp_root.join("all-slots-missing-busy-waiter");
    let all_missing_fd = temp_fd
        .make_child(std::ffi::OsStr::new("all-slots-missing-busy-waiter"))
        .expect("create all-missing pool");
    all_missing_fd
        .write_atomic(std::ffi::OsStr::new("ledger.lock"), b"", false)
        .expect("create ledger.lock");
    all_missing_fd
        .write_atomic(std::ffi::OsStr::new("capacity"), b"2\n", false)
        .expect("write capacity");
    let all_missing_waiting = all_missing_fd
        .make_child(std::ffi::OsStr::new("waiting"))
        .expect("create waiting dir");
    let waiter_file = all_missing_waiting
        .open_file(std::ffi::OsStr::new("12345"), libc::O_RDWR | libc::O_CREAT)
        .expect("create waiter file");
    waiter_file.try_lock().expect("lock waiter file");

    let probed = slots::read_only(&all_missing_path);
    assert_eq!(probed.slots.len(), 2);
    assert_eq!(probed.slots[0].state, ferric::lease::ProbeState::NoRecord);
    assert_eq!(probed.slots[1].state, ferric::lease::ProbeState::NoRecord);
    assert_eq!(probed.waiters.len(), 1);
    assert_eq!(probed.waiters[0].state, ferric::lease::ProbeState::Busy);
    assert_eq!(probed.state, ferric::lease::ProbeState::Unknown);
    assert_eq!(
        probed.detail.as_deref(),
        Some("one or more slot files do not exist")
    );
    drop(waiter_file);
}

#[test]
fn target_lease_read_only_aliases_and_non_utf8_paths() {
    use std::ffi::{CString, OsString};
    use std::os::fd::{AsFd as _, AsRawFd as _};
    use std::os::unix::ffi::{OsStrExt as _, OsStringExt as _};

    let temp = TempDir::new().expect("temporary directory");
    let temp_root = temp.path().canonicalize().expect("canonical temp");
    let temp_fd = ferric::fsat::Dir::open(&temp_root).expect("open temp dir");
    let home_root = temp_root.join("lease-home");
    let _home_fd = temp_fd
        .make_child(std::ffi::OsStr::new("lease-home"))
        .expect("create lease home");
    let home = ferric::home::Home::at(&home_root);

    // Dangling target symlink alias must report Unknown, not NoRecord.
    let wt_fd = temp_fd
        .make_child(std::ffi::OsStr::new("wt"))
        .expect("create wt dir");
    let alias_target = CString::new("missing-target").expect("no NUL");
    let alias_name = CString::new("alias").expect("no NUL");
    // SAFETY: `wt_fd` is an open checked directory descriptor and both strings are valid C strings.
    assert_eq!(
        unsafe {
            libc::symlinkat(
                alias_target.as_ptr(),
                wt_fd.as_fd().as_raw_fd(),
                alias_name.as_ptr(),
            )
        },
        0,
        "{}",
        std::io::Error::last_os_error()
    );
    let alias_path = temp_root.join("wt/alias");
    let probe = ferric::lease::probe_path(&home, &alias_path);
    assert_eq!(probe.state, ferric::lease::ProbeState::Unknown);

    // Non-UTF-8 Unix target path serializes to JSON with explicit representation
    // while hashing the original raw path bytes for target_id.
    let mut raw_bytes = temp_root.as_os_str().as_bytes().to_vec();
    raw_bytes.extend_from_slice(b"/wt/target-\xff");
    let non_utf8_path = PathBuf::from(OsString::from_vec(raw_bytes));
    let expected_id = ferric::target::target_id(&non_utf8_path);
    let held = ferric::lease::shared(&home, &expected_id, || {}).expect("hold shared lease");

    let out = Command::new(ferric_bin())
        .args(["--home"])
        .arg(&home_root)
        .args(["targets", "lease", "--json"])
        .arg(&non_utf8_path)
        .output()
        .expect("run ferric targets lease --json on non-UTF-8 path");
    assert_eq!(out.status.code(), Some(89));
    let raw_json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse lease json value");
    assert_eq!(raw_json["state"], "busy");
    assert_eq!(raw_json["target_id"], expected_id);
    assert_eq!(raw_json["requested_path"]["encoding"], "unix_bytes_hex");
    assert!(raw_json["requested_path"]["bytes_hex"].is_string());
    assert!(raw_json["requested_path"]["lossy"].is_string());
    let roundtrip: ferric::lease::LeaseProbe =
        serde_json::from_slice(&out.stdout).expect("deserialize non-UTF-8 LeaseProbe");
    assert_eq!(roundtrip.requested_path, non_utf8_path);
    assert_eq!(roundtrip.state, ferric::lease::ProbeState::Busy);
    // The copy models a descriptor that a child inherits at fork.
    let _alias_copy = held.try_clone().expect("clone target lease");
    held.unlock().expect("unlock target lease");
    drop(held);

    // Equivalent missing target paths with duplicate slashes must probe the same lease.
    let missing_canonical = temp_root.join("wt/missing/target");
    let missing_id = ferric::target::target_id(&missing_canonical);
    let _missing_held =
        ferric::lease::shared(&home, &missing_id, || {}).expect("hold missing target lease");
    let dup_slash = PathBuf::from(format!("{}/wt/missing//target", temp_root.display()));
    let probe = ferric::lease::probe_path(&home, &dup_slash);
    assert_eq!(probe.target_id.as_deref(), Some(missing_id.as_str()));
    assert_eq!(probe.state, ferric::lease::ProbeState::Busy);
}

#[test]
fn slots_read_only_missing_draining_slot_and_excessive_bounds_report_unknown() {
    let temp = TempDir::new().expect("temporary directory");
    let temp_root = temp.path().canonicalize().expect("canonical temp");
    let temp_fd = ferric::fsat::Dir::open(&temp_root).expect("open temp dir");

    // Shrink pool while slot-1 is held, then unlink the draining slot-1 pathname.
    let draining_path = temp_root.join("draining-missing");
    slots::ensure_pool(&draining_path, 2).expect("create pool");
    let entry = Entry::current("build", "test");
    let (first_slot, first_file) = slots::try_acquire(&draining_path, &entry)
        .expect("acquire first")
        .expect("slot free");
    let (second_slot, second_file) = slots::try_acquire(&draining_path, &entry)
        .expect("acquire second")
        .expect("slot free");
    let (active_file, draining_file) = if first_slot == 0 {
        assert_eq!(second_slot, 1);
        (first_file, second_file)
    } else {
        assert_eq!(first_slot, 1);
        assert_eq!(second_slot, 0);
        (second_file, first_file)
    };
    slots::ensure_pool(&draining_path, 1).expect("shrink pool to 1");
    let draining_fd = ferric::fsat::Dir::open_last(&draining_path).expect("open draining pool");
    draining_fd
        .unlink(std::ffi::OsStr::new("slot-1"))
        .expect("unlink draining slot-1");
    // The copy models a descriptor that a child inherits at fork.
    let _active_copy = active_file.try_clone().expect("clone active slot");
    active_file.unlock().expect("unlock active slot");
    drop(active_file);

    let probed = slots::read_only(&draining_path);
    assert_eq!(probed.slots.len(), 2);
    assert_eq!(probed.slots[0].state, ferric::lease::ProbeState::Free);
    assert_eq!(probed.slots[1].state, ferric::lease::ProbeState::NoRecord);
    assert!(probed.slots[1].draining);
    assert_eq!(probed.state, ferric::lease::ProbeState::Unknown);
    drop(draining_file);

    // Overflowing slot filename (usize::MAX) reports Unknown without panicking.
    let overflow_path = temp_root.join("overflow-bound");
    let overflow_fd = temp_fd
        .make_child(std::ffi::OsStr::new("overflow-bound"))
        .expect("create overflow pool");
    overflow_fd
        .write_atomic(std::ffi::OsStr::new("ledger.lock"), b"", false)
        .expect("create ledger.lock");
    overflow_fd
        .write_atomic(std::ffi::OsStr::new("capacity"), b"1\n", false)
        .expect("write capacity");
    let max_name = format!("slot-{}", usize::MAX);
    overflow_fd
        .write_atomic(std::ffi::OsStr::new(&max_name), b"", false)
        .expect("create max slot");
    let probed = slots::read_only(&overflow_path);
    assert_eq!(probed.state, ferric::lease::ProbeState::Unknown);

    // Large sparse pool beyond scan limit reports Unknown without allocating.
    let sparse_path = temp_root.join("large-sparse");
    let sparse_fd = temp_fd
        .make_child(std::ffi::OsStr::new("large-sparse"))
        .expect("create sparse pool");
    sparse_fd
        .write_atomic(std::ffi::OsStr::new("ledger.lock"), b"", false)
        .expect("create ledger.lock");
    sparse_fd
        .write_atomic(std::ffi::OsStr::new("capacity"), b"100000\n", false)
        .expect("write large capacity");
    sparse_fd
        .write_atomic(std::ffi::OsStr::new("slot-0"), b"", false)
        .expect("create slot-0");
    let probed = slots::read_only(&sparse_path);
    assert_eq!(probed.state, ferric::lease::ProbeState::Unknown);

    // Low high_water below an existing slot file scans that slot and reports Unknown.
    let low_high_path = temp_root.join("low-high-water");
    let low_high_fd = temp_fd
        .make_child(std::ffi::OsStr::new("low-high-water"))
        .expect("create low high_water pool");
    low_high_fd
        .write_atomic(std::ffi::OsStr::new("ledger.lock"), b"", false)
        .expect("create ledger.lock");
    low_high_fd
        .write_atomic(std::ffi::OsStr::new("capacity"), b"1\n", false)
        .expect("write capacity");
    low_high_fd
        .write_atomic(std::ffi::OsStr::new("high_water"), b"1\n", false)
        .expect("write low high_water");
    low_high_fd
        .write_atomic(std::ffi::OsStr::new("slot-0"), b"", false)
        .expect("create slot-0");
    low_high_fd
        .write_atomic(std::ffi::OsStr::new("slot-1"), b"", false)
        .expect("create slot-1");
    let probed = slots::read_only(&low_high_path);
    assert_eq!(probed.slots.len(), 2);
    assert_eq!(probed.state, ferric::lease::ProbeState::Unknown);

    // Exact 2048/2049 listing boundary on a complete pool and its nest/ directory.
    let wide_path = temp_root.join("wide-pool");
    slots::ensure_pool(&wide_path, 1).expect("create complete wide pool");
    let wide_fd = ferric::fsat::Dir::open_last(&wide_path).expect("open wide pool");
    let existing = wide_fd.names().expect("count base pool entries").len();
    for i in 0..(2048 - existing) {
        let name = format!("e-{i}");
        wide_fd
            .write_atomic(std::ffi::OsStr::new(&name), b"", false)
            .expect("create pool filler");
    }
    assert_eq!(
        slots::read_only(&wide_path).state,
        ferric::lease::ProbeState::Free
    );
    wide_fd
        .write_atomic(std::ffi::OsStr::new("e-over"), b"", false)
        .expect("create 2049th pool entry");
    let over_pool = slots::read_only(&wide_path);
    assert_eq!(over_pool.state, ferric::lease::ProbeState::Unknown);
    assert_eq!(
        over_pool.detail.as_deref(),
        Some("pool directory exceeds 2048 entries")
    );
    wide_fd
        .unlink(std::ffi::OsStr::new("e-over"))
        .expect("remove 2049th pool entry");

    let wide_nest_fd = wide_fd
        .child(std::ffi::OsStr::new("nest"))
        .expect("open wide nest dir");
    for i in 0..2048 {
        let name = format!("0-1-{i}");
        wide_nest_fd
            .write_atomic(std::ffi::OsStr::new(&name), b"", false)
            .expect("create nest filler");
    }
    assert_eq!(
        slots::read_only(&wide_path).state,
        ferric::lease::ProbeState::Free
    );
    wide_nest_fd
        .write_atomic(std::ffi::OsStr::new("0-1-2048"), b"", false)
        .expect("create 2049th nest entry");
    let over_nest = slots::read_only(&wide_path);
    assert_eq!(over_nest.state, ferric::lease::ProbeState::Unknown);
    assert_eq!(
        over_nest.detail.as_deref(),
        Some("nest directory exceeds 2048 entries")
    );
}

#[cfg(debug_assertions)]
#[test]
fn paused_census_releases_previous_pool_locks() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().canonicalize().unwrap();
    let pools = home.join("slots");
    fs::create_dir(&pools).unwrap();
    let cold = pools.join("cold");
    let build = pools.join("build");
    slots::ensure_pool(&cold, 1).unwrap();
    slots::ensure_pool(&build, 1).unwrap();
    let previous = ferric::fsat::Dir::open_last(&cold).unwrap();
    let build_dir = ferric::fsat::Dir::open_last(&build).unwrap();
    let nest = build_dir.child("nest".as_ref()).unwrap();
    let name = format!("0-{}-0", std::process::id());
    nest.write_atomic(name.as_ref(), b"", false).unwrap();
    let mut census = Command::new(ferric_bin())
        .arg("--home")
        .arg(&home)
        .args(["slots", "--read-only"])
        .env(
            ferric::fault::PAUSE_ENV,
            format!("census.nest-probe:{}", home.display()),
        )
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    wait_for(Duration::from_secs(5), || {
        home.join("census.nest-probe.reached").exists()
    });
    let locks = ["ledger.lock", "slot-0"].map(|name| {
        previous
            .open_file(name.as_ref(), libc::O_RDWR)
            .unwrap()
            .try_lock()
    });
    assert!(census.try_wait().unwrap().is_none());
    write_marker(&home.join("census.nest-probe.go"), "");
    assert!(census.wait().unwrap().success());
    assert!(locks.iter().all(Result::is_ok), "{locks:?}");
}

#[cfg(debug_assertions)]
#[test]
fn admission_scans_claims_after_the_census_releases_the_ledger() {
    let temp = TempDir::new().expect("temporary directory");
    let temp_root = temp.path().canonicalize().expect("canonical temp");
    let nest_path = temp_root.join("nest-stale");
    slots::ensure_pool(&nest_path, 1).expect("create nest pool");
    let nest_pool_fd = ferric::fsat::Dir::open_last(&nest_path).expect("open nest pool");
    let nest_fd = nest_pool_fd
        .child(std::ffi::OsStr::new("nest"))
        .expect("open nest dir");
    let name = std::ffi::OsStr::new("0-999999-0");
    let claim = nest_fd
        .open_file(name, libc::O_RDWR | libc::O_CREAT)
        .expect("create claim");
    claim.try_lock().expect("hold claim");

    let stderr = temp_root.join("census.stderr");
    let mut census = child_command("census", &nest_path)
        .stderr(fs::File::create_new(&stderr).expect("create census stderr"))
        .env(
            ferric::fault::PAUSE_ENV,
            format!("census.nest-probe:{}", temp_root.display()),
        )
        .spawn()
        .expect("start census");
    wait_for(Duration::from_secs(5), || {
        temp_root.join("census.nest-probe.reached").exists()
    });
    let ledger = nest_pool_fd
        .open_file(std::ffi::OsStr::new("ledger.lock"), libc::O_RDWR)
        .expect("open ledger.lock");
    let blocked = ledger.try_lock();
    drop(ledger);

    let trace = temp_root.join("admission.trace");
    let mut admission = child_command("admit", &nest_path)
        .env(ferric::fault::TRACE_ENV, &trace)
        .spawn()
        .expect("start admission");
    wait_for(Duration::from_secs(5), || {
        fs::read_to_string(&trace).is_ok_and(|text| text.contains(" ledger.waiting\n"))
    });
    // The copy models a descriptor that a child inherits at fork.
    let _claim_copy = claim.try_clone().expect("clone claim");
    claim.unlock().expect("unlock claim");
    drop(claim);
    write_marker(&temp_root.join("census.nest-probe.go"), "");
    let census_status = census.wait().expect("wait for census");
    let admission_status = admission.wait().expect("wait for admission");
    assert!(matches!(blocked, Err(std::fs::TryLockError::WouldBlock)));
    assert!(
        census_status.success(),
        "census child: {census_status}; stderr:\n{}",
        fs::read(&stderr)
            .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
            .unwrap_or_else(|error| format!("cannot read census stderr: {error}"))
    );
    assert!(admission_status.success());
    assert!(nest_fd.stat(name).expect("stat claim").is_none());
}

fn registered_output(temp: &TempDir) -> (ferric::home::Home, ferric::target::Entry) {
    let temp_root = temp.path().canonicalize().expect("canonical temp");
    let temp_fd = ferric::fsat::Dir::open(&temp_root).expect("open temp dir");

    let home_root = temp_root.join("home");
    let home_fd = temp_fd
        .make_child(std::ffi::OsStr::new("home"))
        .expect("create home");
    let targets_fd = home_fd
        .make_child(std::ffi::OsStr::new("targets"))
        .expect("create targets dir");
    let home = ferric::home::Home::at(&home_root);

    let wt_path = temp_root.join("wt");
    let wt_fd = temp_fd
        .make_child(std::ffi::OsStr::new("wt"))
        .expect("create wt");
    let target_fd = wt_fd
        .make_child(std::ffi::OsStr::new("target"))
        .expect("create target");
    let _other_fd = target_fd
        .make_child(std::ffi::OsStr::new("other-output"))
        .expect("create other-output");
    let other_target = wt_path.join("target/other-output");
    let other_id = ferric::target::target_id(&other_target);

    // Register W/target/other-output in targets/<id>.json.
    let reg = ferric::target::Entry {
        schema: 1,
        id: other_id.clone(),
        target: other_target.clone(),
        worktree: wt_path.clone(),
        workspace: wt_path.clone(),
        repo: None,
        main_worktree: false,
        linked_worktree: true,
        standard: false,
        first_seen_ms: 1,
        reg_id: Some("reg1".to_owned()),
        last_used_ms: 1,
        last_command: "build".to_owned(),
        kache: false,
        rustc: None,
        dev: 0,
        ino: 0,
        state: "active".to_owned(),
        generation: 0,
        pending: None,
    };
    let reg_json = serde_json::to_vec(&reg).expect("serialize target entry");
    let reg_name = format!("{other_id}.json");
    targets_fd
        .write_atomic(std::ffi::OsStr::new(&reg_name), &reg_json, false)
        .expect("write registry entry");
    (home, reg)
}

#[test]
fn target_lease_read_only_overlaps_advisory_race_and_cli_spelling() {
    let temp = TempDir::new().expect("temporary directory");
    let temp_root = temp.path().canonicalize().unwrap();
    let (home, reg) = registered_output(&temp);
    let home_root = home.root().to_path_buf();
    let targets_fd = ferric::fsat::Dir::open_last(&home.targets_dir()).unwrap();
    let wt_path = reg.worktree.clone();
    let other_target = reg.target.clone();
    let other_id = reg.id.clone();
    let reg_name = format!("{other_id}.json");

    // Hold lease on W/target/other-output.
    let held = ferric::lease::shared(&home, &other_id, || {}).expect("hold shared lease");

    // Documented top-level command `ferric leases --json W` sees live descendant as Busy.
    let out = Command::new(ferric_bin())
        .args(["--home"])
        .arg(&home_root)
        .args(["leases", "--json"])
        .arg(&wt_path)
        .output()
        .expect("run ferric leases --json on ancestor");
    assert_eq!(out.status.code(), Some(89));
    let raw_json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse lease json value");
    let full_warning = "free and no_record mean that ferric found no live holder. Damaged or missing ferric metadata can hide a holder. Never delete on this report alone.";
    assert_eq!(raw_json["advisory_only"], true);
    assert!(
        raw_json["advisory"]
            .as_str()
            .is_some_and(|s| s.contains(full_warning))
    );
    let probe: ferric::lease::LeaseProbe =
        serde_json::from_slice(&out.stdout).expect("parse lease probe");
    assert_eq!(probe.state, ferric::lease::ProbeState::Busy);
    assert_eq!(probe.exact_state, ferric::lease::ProbeState::NoRecord);
    assert!(probe.advisory_only);
    assert!(!probe.advisory.is_empty());
    assert_eq!(probe.overlapping.len(), 1);
    assert_eq!(probe.overlapping[0].target, other_target);
    assert_eq!(probe.overlapping[0].state, ferric::lease::ProbeState::Busy);

    // Probing a descendant W/target/other-output/debug sees live ancestor as Busy.
    let child_path = other_target.join("debug");
    let probe = ferric::lease::probe_path(&home, &child_path);
    assert_eq!(probe.state, ferric::lease::ProbeState::Busy);
    assert_eq!(probe.overlapping.len(), 1);
    assert_eq!(probe.overlapping[0].target, other_target);
    assert_eq!(probe.overlapping[0].state, ferric::lease::ProbeState::Busy);

    // A known busy lease must not skip the unmapped active lease check.
    let unmapped_id = ferric::target::target_id(&temp_root.join("unregistered/target"));
    let unmapped_held =
        ferric::lease::shared(&home, &unmapped_id, || {}).expect("hold unmapped lease");
    let unknown_probe = ferric::lease::probe_path(&home, &wt_path);
    assert_eq!(unknown_probe.state, ferric::lease::ProbeState::Unknown);
    assert_eq!(unknown_probe.overlapping.len(), 1);
    assert_eq!(
        unknown_probe.overlapping[0].state,
        ferric::lease::ProbeState::Busy
    );
    // The copy models a descriptor that a child inherits at fork.
    let _unmapped_copy = unmapped_held.try_clone().expect("clone unmapped lease");
    unmapped_held.unlock().expect("unlock unmapped lease");
    drop(unmapped_held);

    // Advisory-only check: after release, parent query summarizes as Free (not NoRecord)
    // while keeping exact_state as NoRecord, and a build can still take the lease.
    // The copy models a descriptor that a child inherits at fork.
    let _held_copy = held.try_clone().expect("clone held lease");
    held.unlock().expect("unlock held lease");
    drop(held);
    let parent_free = ferric::lease::probe_path(&home, &wt_path);
    assert_eq!(parent_free.exact_state, ferric::lease::ProbeState::NoRecord);
    assert_eq!(parent_free.state, ferric::lease::ProbeState::Free);
    let free_probe = ferric::lease::probe_path(&home, &other_target);
    assert_eq!(free_probe.state, ferric::lease::ProbeState::Free);
    let raced = ferric::lease::shared(&home, &other_id, || {}).expect("admit after free probe");
    let after_race = ferric::lease::probe_path(&home, &other_target);
    assert_eq!(after_race.state, ferric::lease::ProbeState::Busy);
    drop(raced);

    // A damaged registration (id does not match filename or target path) reports Unknown.
    let mut bad_reg = reg;
    bad_reg.id = "0000000000000000".to_owned();
    let bad_json = serde_json::to_vec(&bad_reg).expect("serialize bad target entry");
    targets_fd
        .write_atomic(std::ffi::OsStr::new(&reg_name), &bad_json, false)
        .expect("write damaged registry entry");
    let bad_probe = ferric::lease::probe_path(&home, &wt_path);
    assert_eq!(bad_probe.state, ferric::lease::ProbeState::Unknown);

    // On a FERRIC_HOME resolution error, `leases --json` still prints an advisory unknown JSON report.
    let out = Command::new(ferric_bin())
        .env("FERRIC_HOME", "relative/ferric-home")
        .args(["leases", "--json"])
        .arg(&wt_path)
        .output()
        .expect("run ferric leases --json with bad FERRIC_HOME");
    assert_eq!(out.status.code(), Some(89));
    let err_json: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("parse unknown lease json");
    assert_eq!(err_json["state"], "unknown");
    assert_eq!(err_json["advisory_only"], true);
    assert!(
        err_json["advisory"]
            .as_str()
            .is_some_and(|s| s.contains(full_warning))
    );
    assert!(err_json["detail"].is_string());

    // `ferric leases --help` states the metadata and no-delete warning plainly.
    let help = Command::new(ferric_bin())
        .args(["leases", "--help"])
        .output()
        .expect("run ferric leases --help");
    assert!(help.status.success());
    let help_text: String = String::from_utf8_lossy(&help.stdout)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(help_text.contains("Damaged or missing ferric metadata can hide a holder."));
    assert!(help_text.contains("Never delete on this report alone"));
}

fn census_json(command: &mut Command) -> serde_json::Value {
    let output = command.arg("--json").output().unwrap();
    let report = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(output.status.code(), Some(89), "{report}");
    report
}

fn assert_unknown(report: &serde_json::Value, reason: &str) {
    assert_eq!(report["state"], "unknown", "{report}");
    assert!(
        report["detail"].as_str().unwrap().contains(reason),
        "{report}"
    );
}

#[test]
fn census_reports_missing_registered_lease() {
    let temp = TempDir::new().unwrap();
    let (home, reg) = registered_output(&temp);
    let _held = ferric::lease::shared(&home, &reg.id, || {}).unwrap();
    let leases = ferric::fsat::Dir::open_last(&home.leases_dir()).unwrap();
    let name = format!("{}.lock", reg.id);
    leases.unlink(OsStr::new(&name)).unwrap();
    let parent_id = ferric::target::target_id(&reg.worktree);
    let parent_held = ferric::lease::shared(&home, &parent_id, || {}).unwrap();
    // The copy models a descriptor that a child inherits at fork.
    let _parent_copy = parent_held.try_clone().unwrap();
    parent_held.unlock().unwrap();
    drop(parent_held);

    for args in [&["leases"][..], &["targets", "lease"]] {
        let probe = |target: &Path| {
            census_json(
                Command::new(ferric_bin())
                    .env("FERRIC_HOME", home.root())
                    .args(args)
                    .arg(target),
            )
        };
        let exact = probe(&reg.target);
        assert_unknown(&exact, "registered target has no lease file");
        assert_eq!(exact["exact_state"], "unknown");
        let parent = probe(&reg.worktree);
        assert_unknown(&parent, "registered target has no lease file");
        assert_eq!(parent["exact_state"], "free");
        assert_unknown(
            &parent["overlapping"][0],
            "registered target has no lease file",
        );
    }
    assert!(leases.stat(OsStr::new(&name)).unwrap().is_none());
}

fn pool_report(home: &Path, pool: &str, trace: Option<&Path>) -> serde_json::Value {
    let mut command = Command::new(ferric_bin());
    command.env("FERRIC_HOME", home);
    if let Some(path) = trace {
        command.env(ferric::fault::TRACE_ENV, path);
    }
    let pools = census_json(command.args(["slots", "--read-only"]));
    pools
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["pool"] == pool)
        .unwrap()
        .clone()
}

fn check_build_pool(home: &Path, reason: &str) {
    assert_unknown(&pool_report(home, "build", None), reason);
}

#[test]
fn census_checks_claim_names_against_the_draining_bound() {
    use ferric::lease::ProbeState::{Busy, Free};

    let temp = TempDir::new().unwrap();
    let path = temp.path().join("slots/build");
    fs::create_dir(temp.path().join("slots")).unwrap();
    slots::ensure_pool(&path, 2).unwrap();
    let pool = ferric::fsat::Dir::open_last(&path).unwrap();
    let draining = pool
        .open_existing(OsStr::new("slot-1"), false)
        .unwrap()
        .unwrap();
    draining.try_lock().unwrap();
    slots::ensure_pool(&path, 1).unwrap();
    draining.unlock().unwrap();
    let nest = pool.child(OsStr::new("nest")).unwrap();
    let valid = OsStr::new("1-123-0");
    let held = nest.open_file(valid, libc::O_CREAT | libc::O_RDWR).unwrap();
    held.try_lock().unwrap();
    let report = slots::read_only(&path);
    assert!(report.slots[1].draining);
    assert_eq!(report.state, Busy, "draining claim with generation zero");
    assert_eq!(report.claims[0].slot, 1);
    for name in [
        "junk",
        ".hidden",
        "00-1-1",
        "0-0-1",
        "2-1-1",
        "0-4294967296-1",
        "0-1-18446744073709551616",
    ] {
        check_invalid_record(
            temp.path(),
            "build",
            &nest,
            OsStr::new(name),
            "claims",
            "unrecognized claim name",
        );
    }
    #[cfg(target_os = "linux")]
    check_invalid_record(
        temp.path(),
        "build",
        &nest,
        std::os::unix::ffi::OsStrExt::from_bytes(b"\xff"),
        "claims",
        "unrecognized claim name",
    );
    held.unlock().unwrap();
    assert_eq!(slots::read_only(&path).state, Free);
}

fn check_invalid_record(
    home: &Path,
    pool: &str,
    dir: &ferric::fsat::Dir,
    name: &OsStr,
    rows: &str,
    reason: &str,
) {
    dir.write_atomic(name, b"preserve", false).unwrap();
    let before = dir.stat(name).unwrap().unwrap();
    let report = pool_report(home, pool, None);
    assert_eq!(
        report["state"], "unknown",
        "incomplete census: {pool} {name:?}"
    );
    assert_eq!(report["detail"], reason, "census diagnostic: {name:?}");
    let valid = report[rows].as_array().unwrap();
    assert_eq!(valid.len(), 1, "only published records");
    assert_eq!(valid[0]["state"], "busy", "valid busy record retained");
    assert_eq!(dir.stat(name).unwrap(), Some(before));
    assert_eq!(dir.read_text(name).unwrap().as_deref(), Some("preserve"));
    dir.unlink(name).unwrap();
}

fn census_queue(home: &Path, pool: &str) -> (PathBuf, ferric::fsat::Dir) {
    let slots = home.join("slots");
    fs::create_dir(&slots).unwrap();
    let path = slots.join(pool);
    if pool == "build" {
        slots::ensure_pool(&path, 1).unwrap();
    }
    let waiting = ferric::fsat::Dir::open_last(&slots)
        .unwrap()
        .make_child(OsStr::new(pool))
        .unwrap()
        .make_child(OsStr::new("waiting"))
        .unwrap();
    (path, waiting)
}

#[test]
fn census_checks_waiter_names_and_publication_temps() {
    for pool in ["build", "space"] {
        let temp = TempDir::new().unwrap();
        let (path, waiting) = census_queue(temp.path(), pool);
        let _held = slots::wait_record(&path, &Entry::current(pool, "test")).unwrap();
        let check = |name, reason| {
            check_invalid_record(temp.path(), pool, &waiting, name, "waiters", reason)
        };
        for name in [
            "invalid",
            ".hidden",
            "0",
            "01",
            "+1",
            "4294967296",
            ".tmp.01.0123456789abcdef",
        ] {
            check(OsStr::new(name), "unrecognized waiter name");
        }
        #[cfg(target_os = "linux")]
        check(
            std::os::unix::ffi::OsStrExt::from_bytes(b"\xff"),
            "unrecognized waiter name",
        );
        check(
            OsStr::new(".tmp.1.0123456789abcdef"),
            "waiter publication temporary present",
        );
    }
}

#[cfg(debug_assertions)]
fn check_changed_record(pool: &str, kind: &str, replace: bool) {
    let temp = TempDir::new().unwrap();
    let home = temp.path();
    let (path, waiting) = census_queue(home, pool);
    let (dir, name, point, rows) = match kind {
        "claim" => (
            ferric::fsat::Dir::open_last(&path.join("nest")).unwrap(),
            OsStr::new("0-123-0"),
            "census.nest-probe",
            "claims",
        ),
        "waiter" => (waiting, OsStr::new("123"), "census.waiter-probe", "waiters"),
        _ => unreachable!(),
    };
    let held = dir.open_file(name, libc::O_CREAT | libc::O_RDWR).unwrap();
    held.try_lock().unwrap();
    let original = ferric::fsat::file_stat(&held).unwrap();
    let other = if kind == "claim" { "0-234-0" } else { "234" };
    dir.write_atomic(OsStr::new(other), b"", false).unwrap();
    let trace = home.join("census.trace");
    let census = Command::new(ferric_bin())
        .env("FERRIC_HOME", home)
        .env(
            ferric::fault::PAUSE_ENV,
            format!("{point}:{}", home.display()),
        )
        .env(ferric::fault::TRACE_ENV, &trace)
        .args(["slots", "--read-only", "--json"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for(Duration::from_secs(5), || {
        home.join(format!("{point}.reached")).exists()
    });
    let saved = OsStr::new("saved");
    dir.rename(name, saved).unwrap();
    if replace {
        dir.write_atomic(name, b"replacement", false).unwrap();
    }
    let after = dir.stat(name).unwrap();
    assert_eq!(after.is_some(), replace);
    if let Some(current) = &after {
        assert_ne!(current.ids.1, original.ids.1);
    }
    write_marker(&home.join(format!("{point}.go")), "");
    let output = census.wait_with_output().unwrap();
    let pools: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
    let report = pools.iter().find(|row| row["pool"] == pool).unwrap();
    assert_eq!(
        report["state"], "unknown",
        "listed {kind} race: {pool} replace={replace}"
    );
    assert_eq!(output.status.code(), Some(89));
    assert_eq!(
        report["detail"],
        format!("{kind} changed or vanished during probe")
    );
    assert_eq!(report[rows].as_array().unwrap().len(), 1);
    assert_eq!(report[rows][0]["name"], other);
    assert_eq!(report[rows][0]["state"], "free");
    assert_eq!(dir.stat(saved).unwrap().unwrap().ids, original.ids);
    assert_eq!(dir.stat(name).unwrap(), after);
    let trace = fs::read_to_string(trace).unwrap();
    assert!(trace.contains(&format!(" census.probe {other:?}\n")));
    assert!(!trace.contains(&format!(" census.probe {name:?}\n")));
}

#[cfg(debug_assertions)]
#[test]
fn census_rejects_a_vanished_claim() {
    check_changed_record("build", "claim", false);
}

#[cfg(debug_assertions)]
#[test]
fn census_rejects_a_replaced_claim() {
    check_changed_record("build", "claim", true);
}

#[cfg(debug_assertions)]
#[test]
fn census_rejects_a_vanished_waiter() {
    for pool in ["build", "space"] {
        check_changed_record(pool, "waiter", false);
    }
}

#[cfg(debug_assertions)]
#[test]
fn census_rejects_a_replaced_waiter() {
    for pool in ["build", "space"] {
        check_changed_record(pool, "waiter", true);
    }
}

#[cfg(debug_assertions)]
fn check_listed_probe(fault: &str, stat_error: Option<&str>) {
    for (pool, kind) in [("build", "claim"), ("build", "waiter"), ("space", "waiter")] {
        let temp = TempDir::new().unwrap();
        let home = temp.path();
        let (path, waiting) = census_queue(home, pool);
        let (dir, names, rows) = if kind == "claim" {
            (
                ferric::fsat::Dir::open_last(&path.join("nest")).unwrap(),
                ["0-123-0", "0-234-0"],
                "claims",
            )
        } else {
            (waiting, ["123", "234"], "waiters")
        };
        let before = names.map(|name| {
            let name = OsStr::new(name);
            dir.write_atomic(name, b"preserve", false).unwrap();
            dir.stat(name).unwrap().unwrap()
        });
        let trace = home.join("census.trace");
        let output = Command::new(ferric_bin())
            .env("FERRIC_HOME", home)
            .env(ferric::fault::FAULT_ENV, format!("{fault}#1"))
            .env(ferric::fault::TRACE_ENV, &trace)
            .args(["slots", "--read-only", "--json"])
            .output()
            .unwrap();
        let pools: Vec<serde_json::Value> = serde_json::from_slice(&output.stdout).unwrap();
        let report = pools.iter().find(|row| row["pool"] == pool).unwrap();
        assert_eq!(
            report["state"], "unknown",
            "listed probe: {pool} {kind} {fault}"
        );
        assert_eq!(output.status.code(), Some(89));
        let records = report[rows].as_array().unwrap();
        if let Some(error) = stat_error {
            assert_eq!(records.len(), 2, "stat failure must retain the unknown row");
            assert_eq!(records[0]["name"], names[0]);
            assert_eq!(records[0]["state"], "unknown");
            assert_eq!(records[0]["detail"], error);
        } else {
            assert_eq!(records.len(), 1);
            assert_eq!(
                report["detail"],
                format!("{kind} changed or vanished during probe")
            );
        }
        let other = records.last().unwrap();
        assert_eq!(other["name"], names[1]);
        assert_eq!(other["state"], "free");
        for (name, original) in names.into_iter().zip(before) {
            assert_eq!(dir.stat(OsStr::new(name)).unwrap(), Some(original));
        }
        let trace = fs::read_to_string(trace).unwrap();
        assert!(!trace.contains(&format!(" census.probe {:?}\n", names[0])));
        assert!(trace.contains(&format!(" census.probe {:?}\n", names[1])));
    }
}

#[cfg(debug_assertions)]
#[test]
fn census_rejects_another_device_with_the_same_inode() {
    check_listed_probe("census-other-device", None);
}

#[cfg(debug_assertions)]
#[test]
fn census_preserves_listed_stat_errors() {
    check_listed_probe("census-stat-error", Some("injected census stat error"));
}

#[cfg(debug_assertions)]
#[test]
fn a_blocked_waiter_removes_only_its_own_temporary() {
    for replace in [false, true] {
        let temp = TempDir::new().unwrap();
        let home = temp.path();
        let (path, waiting) = census_queue(home, "build");
        let mut writer = child_command("blocked-publish", &path)
            .env(
                ferric::fault::PAUSE_ENV,
                format!("waiter.created:{}", home.display()),
            )
            .spawn()
            .unwrap();
        wait_for(Duration::from_secs(5), || {
            home.join("waiter.created.reached").exists()
        });
        let temporary = waiting.names().unwrap().pop().unwrap();
        let lock = waiting.open_existing(&temporary, false).unwrap().unwrap();
        lock.try_lock_shared().unwrap();
        let expected = if replace {
            waiting
                .write_atomic(&temporary, b"replacement", false)
                .unwrap();
            Some(waiting.stat(&temporary).unwrap().unwrap())
        } else {
            None
        };
        write_marker(&home.join("waiter.created.go"), "");
        assert!(writer.wait().unwrap().success());
        assert_eq!(
            waiting.stat(&temporary).unwrap(),
            expected,
            "blocked waiter cleanup: replace={replace}"
        );
    }
}

#[cfg(debug_assertions)]
fn check_waiter_publication(pool: &str) {
    let temp = TempDir::new().unwrap();
    let home = temp.path();
    let (path, waiting) = census_queue(home, pool);
    let trace = home.join("census.trace");
    let mut writer = child_command("publish", &path)
        .env(
            ferric::fault::PAUSE_ENV,
            format!("waiter.created:{0},waiter.published:{0}", home.display()),
        )
        .spawn()
        .unwrap();
    let pid = writer.id().to_string();
    wait_for(Duration::from_secs(5), || {
        home.join("waiter.created.reached").exists()
    });
    let names = waiting.names().unwrap();
    assert_eq!(names.len(), 1);
    let temporary = &names[0];
    let before = waiting.stat(temporary).unwrap().unwrap();
    let pending = pool_report(home, pool, Some(&trace));
    let after = waiting.stat(temporary).unwrap();
    write_marker(&home.join("waiter.created.go"), "");
    wait_for(Duration::from_secs(5), || {
        home.join("waiter.published.reached").exists()
    });
    let published = waiting.stat(OsStr::new(&pid)).unwrap();
    let ready = pool_report(home, pool, Some(&trace));
    write_marker(&home.join("waiter.published.go"), "");
    assert!(writer.wait().unwrap().success());

    assert_eq!(pending["state"], "unknown");
    assert_eq!(pending["detail"], "waiter publication temporary present");
    assert!(pending["waiters"].as_array().unwrap().is_empty());
    assert_eq!(after, Some(before));
    let trace = fs::read_to_string(trace).unwrap();
    let probes = |name: &OsStr| {
        let marker = format!(" census.probe {name:?}");
        trace.lines().filter(|line| line.ends_with(&marker)).count()
    };
    assert_eq!(probes(temporary), 0, "temporary lock attempts: {pool}");
    assert_eq!(
        probes(OsStr::new(&pid)),
        1,
        "published lock attempt: {pool}"
    );
    assert_eq!(published.unwrap().ids, before.ids);
    assert_eq!(ready["state"], "busy");
    assert_eq!(ready["waiters"][0]["state"], "busy");
    assert_eq!(ready["waiters"][0]["name"], pid);
    assert_eq!(ready["waiters"][0]["record"]["pid"], writer.id());
}

#[cfg(debug_assertions)]
#[test]
fn census_does_not_lock_a_build_waiter_before_publication() {
    check_waiter_publication("build");
}

#[cfg(debug_assertions)]
#[test]
fn census_does_not_lock_a_space_waiter_before_publication() {
    check_waiter_publication("space");
}

#[test]
fn census_bounds_both_wait_queues() {
    use ferric::lease::ProbeState::{Free, Unknown};

    for pool in ["build", "space"] {
        let temp = TempDir::new().unwrap();
        let (path, waiting) = census_queue(temp.path(), pool);
        let probe = || {
            if pool == "build" {
                slots::read_only(&path)
            } else {
                slots::read_only_wait_queue(&path)
            }
        };
        for index in 1..=2048 {
            waiting
                .open_file(OsStr::new(&index.to_string()), libc::O_CREAT | libc::O_RDWR)
                .unwrap();
        }
        let report = probe();
        assert_eq!(report.state, Free, "exact waiter limit: {pool}");
        assert_eq!(report.waiters.len(), 2048);
        waiting
            .write_atomic(OsStr::new("2049"), b"", false)
            .unwrap();
        let report = probe();
        assert_eq!(report.state, Unknown, "waiter overflow: {pool}");
        assert_eq!(
            report.detail.as_deref(),
            Some("waiting directory exceeds 2048 entries")
        );
        assert_eq!(waiting.names().unwrap().len(), 2049);
    }
}

#[test]
fn census_reports_missing_high_water() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("slots/build");
    fs::create_dir(temp.path().join("slots")).unwrap();
    slots::ensure_pool(&path, 2).unwrap();
    let pool = ferric::fsat::Dir::open_last(&path).unwrap();
    let name = OsStr::new("slot-1");
    let draining = pool.open_existing(name, false).unwrap().unwrap();
    draining.try_lock().unwrap();
    slots::ensure_pool(&path, 1).unwrap();
    pool.unlink(name).unwrap();
    pool.unlink(OsStr::new("high_water")).unwrap();
    check_build_pool(temp.path(), "high_water");
    assert!(pool.stat(OsStr::new("high_water")).unwrap().is_none());
    assert!(pool.stat(name).unwrap().is_none());
}

#[test]
fn census_reports_slot_index_above_usize() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("slots/build");
    fs::create_dir(temp.path().join("slots")).unwrap();
    slots::ensure_pool(&path, 1).unwrap();
    let pool = ferric::fsat::Dir::open_last(&path).unwrap();
    let name = format!("slot-{}0", usize::MAX);
    pool.write_atomic(OsStr::new(&name), b"", false).unwrap();
    check_build_pool(temp.path(), "slot index overflow");
    assert!(pool.stat(OsStr::new(&name)).unwrap().is_some());
}

#[cfg(target_os = "linux")]
#[test]
fn census_reports_non_utf8_lock_name() {
    use std::os::unix::ffi::OsStrExt as _;

    let temp = TempDir::new().unwrap();
    let root = ferric::fsat::Dir::open(&temp.path().canonicalize().unwrap()).unwrap();
    let leases = root.make_child(OsStr::new("leases")).unwrap();
    let name = OsStr::from_bytes(b"\xff.lock");
    let held = leases
        .open_file(name, libc::O_CREAT | libc::O_RDWR)
        .unwrap();
    held.try_lock().unwrap();
    let report = census_json(
        Command::new(ferric_bin())
            .env("FERRIC_HOME", temp.path())
            .arg("leases")
            .arg(temp.path()),
    );
    assert_unknown(&report, "not valid UTF-8");
    assert_eq!(leases.names().unwrap(), [name.to_os_string()]);
}

fn check_slots_parent(command: &mut Command, reason: &str) {
    let pools = census_json(command.args(["slots", "--read-only"]));
    assert_eq!(pools.as_array().unwrap().len(), 4);
    for pool in pools.as_array().unwrap() {
        assert_unknown(pool, reason);
        assert_eq!(pool["ledger"], "unknown");
    }
}

fn check_home(command: impl Fn() -> Command, target: &Path, reason: &str) {
    for args in [&["leases"][..], &["targets", "lease"]] {
        let report = census_json(command().args(args).arg(target));
        assert_unknown(&report, reason);
        assert_eq!(report["exact_state"], "unknown");
    }
    check_slots_parent(&mut command(), reason);
}

#[test]
fn census_reports_dangling_home() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("home");
    std::os::unix::fs::symlink("missing", &home).unwrap();
    check_home(
        || {
            let mut command = Command::new(ferric_bin());
            command.env("FERRIC_HOME", &home);
            command
        },
        temp.path(),
        "unresolved symlink",
    );
    assert!(home.is_symlink());
    assert!(!home.exists());
}

#[test]
fn census_reports_dangling_slots_parent() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("slots");
    std::os::unix::fs::symlink("missing", &path).unwrap();
    check_slots_parent(
        Command::new(ferric_bin()).env("FERRIC_HOME", temp.path()),
        "unresolved symlink",
    );
    assert!(path.is_symlink());
    assert!(!path.exists());
}

fn search_only(parent: &Path, directory: &Path) -> (impl Drop, impl Fn() -> Command) {
    use std::os::unix::fs::PermissionsExt as _;
    use std::os::unix::process::CommandExt as _;

    struct Restore(PathBuf, fs::Permissions);
    impl Drop for Restore {
        fn drop(&mut self) {
            fs::set_permissions(&self.0, self.1.clone()).unwrap();
        }
    }

    let metadata = directory.metadata().unwrap();
    let restore = Restore(directory.to_path_buf(), metadata.permissions());
    fs::set_permissions(directory, fs::Permissions::from_mode(0o111)).unwrap();
    let root = metadata.uid() == 0;
    let mut binary = ferric_bin();
    if root {
        binary = parent.join("ferric");
        fs::copy(ferric_bin(), &binary).unwrap();
        fs::set_permissions(parent, fs::Permissions::from_mode(0o755)).unwrap();
    }
    (restore, move || {
        let mut command = Command::new(&binary);
        command.env("FERRIC_HOME", directory);
        if root {
            command.uid(65534);
        }
        command
    })
}

#[test]
fn census_reports_unreadable_home() {
    let temp = TempDir::new().unwrap();
    let home = temp.path().join("home");
    fs::create_dir(&home).unwrap();
    let linked = temp.path().join("linked");
    fs::create_dir(&linked).unwrap();
    slots::ensure_pool(&linked.join("build"), 1).unwrap();
    std::os::unix::fs::symlink(&linked, home.join("slots")).unwrap();
    let output = Command::new(ferric_bin())
        .env("FERRIC_HOME", &home)
        .args(["slots", "--read-only", "--json"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let pools: Vec<slots::ReadOnlyPool> = serde_json::from_slice(&output.stdout).unwrap();
    let build = pools.iter().find(|pool| pool.pool == "build").unwrap();
    assert_eq!(build.state, ferric::lease::ProbeState::Free);

    let (_restore, command) = search_only(temp.path(), &home);
    check_home(command, temp.path(), "Permission denied");
}

#[test]
fn census_reads_linked_slots_below_a_search_only_ancestor() {
    use std::os::unix::fs::PermissionsExt as _;

    let temp = TempDir::new().unwrap();
    let parent = temp.path().join("parent");
    let home = parent.join("home");
    let linked = temp.path().join("other");
    fs::create_dir_all(&home).unwrap();
    fs::set_permissions(&home, fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir(&linked).unwrap();
    fs::set_permissions(&linked, fs::Permissions::from_mode(0o700)).unwrap();
    if linked.metadata().unwrap().uid() == 0 {
        std::os::unix::fs::chown(&linked, Some(65534), None).unwrap();
    }
    std::os::unix::fs::symlink(linked.join("slots"), home.join("slots")).unwrap();
    let (_restore, command) = search_only(temp.path(), &parent);
    let run = |root: &Path, args: &[&str]| {
        command()
            .env("HOME", &linked)
            .env("FERRIC_HOME", root)
            .env("FERRIC_KACHE_BIN", linked.join("missing"))
            .args(args)
            .output()
            .unwrap()
    };
    let setup = run(&linked, &["setup", "--slots", "1"]);
    assert!(setup.status.success(), "{setup:?}");
    let enable = run(&home, &["setup", "--check-slot"]);
    assert!(!enable.status.success(), "enable still checks ancestors");
    assert!(
        String::from_utf8_lossy(&enable.stderr).contains("Permission denied"),
        "{enable:?}"
    );
    let output = run(&home, &["slots", "--read-only", "--json"]);
    assert_eq!(
        output.status.code(),
        Some(0),
        "readable linked slots: {output:?}"
    );
    let pools: Vec<slots::ReadOnlyPool> = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(pools.len(), 4);
    assert!(
        pools
            .iter()
            .all(|pool| pool.state == ferric::lease::ProbeState::Free)
    );
    assert!(pools.iter().all(|pool| pool.check_slot.is_none()));
}

#[test]
fn census_reports_absent_home_below_search_only_parent() {
    let temp = TempDir::new().unwrap();
    let parent = temp.path().join("parent");
    fs::create_dir(&parent).unwrap();
    let (_restore, command) = search_only(temp.path(), &parent);
    let home = parent.join("missing");
    let probe = |cmd: &mut Command| {
        let output = cmd
            .env("FERRIC_HOME", &home)
            .arg("--json")
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(0));
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    for args in [&["leases"][..], &["targets", "lease"]] {
        let report = probe(command().args(args).arg(temp.path()));
        assert_eq!(report["state"], "no_record");
        assert_eq!(report["exact_state"], "no_record");
    }
    let report = probe(command().args(["slots", "--read-only"]));
    let pools = report.as_array().unwrap();
    assert_eq!(pools.len(), 3);
    assert!(pools.iter().all(|pool| pool["state"] == "no_record"));
    assert!(!home.exists());
}
