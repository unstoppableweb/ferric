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
