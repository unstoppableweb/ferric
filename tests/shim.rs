//! The shim binary's admission and lock lifetime, end to end: critical
//! contracts (slot correctness, the holder, nesting). Every test runs the
//! real `ferric` shim in its own process group under a supervisor with a
//! hard deadline and a live process cap, and kills the whole group at the
//! end, so a regression can never run away on the machine. Fake `cargo`
//! scripts only; no real builds.

mod common;

use std::fs;
use std::os::unix::fs::PermissionsExt as _;
use std::time::Duration;

use common::{FERRIC, MAX_PROCS, Sandbox, wait_until};
use ferric::home::Pool;
use ferric::slots;

#[cfg(debug_assertions)]
#[test]
fn shim_names_the_lease_while_it_waits() {
    let sandbox = Sandbox::new(1, "exit 0");
    fs::create_dir(sandbox.root.join("ws/.git")).unwrap();
    let target = sandbox.root.join("ws/target");
    let id = ferric::target::target_id(&target);
    let lease = ferric::lease::try_exclusive(&sandbox.home(), &id)
        .unwrap()
        .unwrap();
    let trace = sandbox.root.join("trace");
    let mut build = sandbox.cargo(
        &["build", "--target-dir", "target"],
        &[(ferric::fault::TRACE_ENV, trace.to_str().unwrap())],
    );
    let waited = wait_until(Duration::from_secs(10), || {
        fs::read_to_string(&trace).is_ok_and(|text| text.contains("lease.waiting"))
    });
    drop(lease);
    let status = build.wait();
    let stderr = build.stderr();
    assert!(waited, "{stderr}");
    assert_eq!(status, Some(0), "{stderr}");
    let message = format!("ferric: waiting for the lease on {}", target.display());
    assert!(stderr.lines().any(|line| line == message), "{stderr}");
}

#[cfg(debug_assertions)]
#[test]
fn post_build_lease_wait_preserves_the_record_and_status_with_closed_stderr() {
    let sandbox = Sandbox::new(1, r#"if [ "$1" = build ]; then mkdir output; fi"#);
    fs::create_dir(sandbox.root.join("ws/.git")).unwrap();
    let target = sandbox.root.join("ws/output");
    let id = ferric::target::target_id(&target);
    let point = "target.record-before-post-build";
    let pause = format!("{point}:{}", sandbox.root.display());
    let trace = sandbox.root.join("trace");
    let mut build = sandbox.cargo(
        &["build", "--target-dir", "output"],
        &[
            (ferric::fault::PAUSE_ENV, &pause),
            (ferric::fault::TRACE_ENV, trace.to_str().unwrap()),
        ],
    );
    assert!(wait_until(Duration::from_secs(10), || {
        sandbox.root.join(format!("{point}.reached")).exists()
    }));
    drop(build.child.take_stderr().unwrap());
    let lease = ferric::lease::try_exclusive(&sandbox.home(), &id)
        .unwrap()
        .unwrap();
    fs::write(sandbox.root.join(format!("{point}.go")), "").unwrap();
    let waited = wait_until(Duration::from_secs(10), || {
        fs::read_to_string(&trace).is_ok_and(|text| text.contains("lease.waiting"))
    });
    drop(lease);
    assert_eq!(build.wait(), Some(0));
    assert!(waited);
    assert_eq!(
        ferric::target::entry(&sandbox.home(), &id).unwrap().target,
        target
    );
}

#[test]
fn capacity_one_serializes_heavy_builds() {
    let sb = Sandbox::new(
        1,
        r#"echo "start $$" >> "$LOG"; sleep 1; echo "end $$" >> "$LOG""#,
    );
    let mut a = sb.cargo(&["build"], &[]);
    assert!(wait_until(Duration::from_secs(15), || sb.log_lines().len() == 1));
    let mut b = sb.cargo(&["build"], &[]);
    assert!(
        wait_until(Duration::from_secs(15), || sb.waiting() == 1),
        "second build not waiting"
    );
    assert_eq!(a.wait(), Some(0));
    assert_eq!(b.wait(), Some(0));
    let lines = sb.log_lines();
    assert_eq!(lines.len(), 4, "{lines:?}");
    assert!(
        lines[0].starts_with("start") && lines[1].starts_with("end"),
        "overlap: {lines:?}"
    );
    assert!(a.max_live < MAX_PROCS && b.max_live < MAX_PROCS);
}

#[test]
fn nested_heavy_cargo_at_capacity_one_completes() {
    // The outer build runs `cargo build` again, as a build script or test
    // would: it must run under the outer slot, not deadlock waiting for it.
    let sb = Sandbox::new(
        1,
        r#"echo "pass $NESTED" >> "$LOG"
if [ -z "$NESTED" ]; then NESTED=1 cargo build; exit $?; fi
exit 0"#,
    );
    let mut run = sb.cargo(&["build"], &[]);
    assert_eq!(run.wait(), Some(0));
    assert_eq!(sb.log_lines(), vec!["pass ", "pass 1"]);
}

#[test]
fn only_a_top_level_build_can_start_a_sweep() {
    let sb = Sandbox::new(
        1,
        r#"if [ "$1" = build ]; then
    echo "pass $INNER" >> "$LOG"
    if [ -z "$INNER" ]; then INNER=1 FERRIC_PRUNE_SWEEP=1 cargo build; fi
fi"#,
    );
    let build = sb
        .command(sb.home().shim_path())
        .arg("build")
        .env("FERRIC_TEST_FAULT", "prune-any-os")
        .output()
        .unwrap();
    assert!(build.status.success(), "{build:?}");
    assert_eq!(sb.log_lines(), ["pass ", "pass 1"]);
    let log = fs::read_to_string(sb.home().events_path()).unwrap();
    assert!(log.contains("slot.nested"), "{log}");
    assert!(!log.contains("prune.sweep_started"), "{log}");
    assert!(!sb.home().root().join("prune-sweep.last").exists());
}

#[test]
fn a_cancelled_build_does_not_start_a_sweep() {
    // The build is cancelled the way a person cancels it: the shim gets
    // SIGTERM while the build runs.
    let sb = Sandbox::new(
        1,
        r#"if [ "$1" = build ]; then
  echo started >> "$LOG"
  trap 'exit 0' TERM
  sleep 30 &
  wait
fi"#,
    );
    let mut run = sb.cargo(
        &["build"],
        &[
            ("FERRIC_PRUNE_SWEEP", "1"),
            ("FERRIC_TEST_FAULT", "prune-any-os"),
        ],
    );
    assert!(wait_until(Duration::from_secs(15), || {
        sb.log_lines() == ["started"]
    }));
    run.signal(libc::SIGTERM);
    // The build exits 0 on SIGTERM: only the shim's own record of the cancel
    // keeps the sweep from starting.
    assert!(run.wait().is_some(), "{}", run.stderr());
    let log = fs::read_to_string(sb.home().events_path()).unwrap_or_default();
    assert!(!log.contains("prune.sweep_started"), "{log}");
    assert!(!sb.home().root().join("prune-sweep.last").exists());
}

#[test]
fn a_failed_worker_counts_toward_the_hourly_limit() {
    let sb = Sandbox::new(
        1,
        r#"if [ "$1" = build ] && [ "$INVALID_CONFIG" = 1 ]; then
printf '[' > "$FERRIC_HOME/config.toml"
fi"#,
    );
    let build = |invalid| {
        let out = sb
            .command(sb.home().shim_path())
            .arg("build")
            .env("FERRIC_PRUNE_SWEEP", "1")
            .env("FERRIC_TEST_FAULT", "prune-any-os")
            .env("INVALID_CONFIG", invalid)
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    build("1");
    let home = sb.home();
    assert!(home.root().join("prune-sweep.last").is_file());
    let log = || fs::read_to_string(home.events_path()).unwrap();
    assert!(wait_until(Duration::from_secs(10), || {
        log().contains("\"kind\":\"prune.sweep_failed\"")
    }));
    assert!(log().contains("\"stage\":\"worker\""));
    assert!(!log().contains("prune.sweep_claimed"));
    sb.config("");
    build("0");
    assert_eq!(log().matches("\"kind\":\"prune.sweep_started\"").count(), 1);
}

#[test]
fn only_the_lock_holder_reports_a_sweep_claim() {
    let sb = Sandbox::new(1, "exit 0");
    let home = sb.home();
    let run_worker = || {
        let out = sb
            .command(FERRIC)
            .arg("prune-sweep")
            .env("FERRIC_PRUNE_SWEEP", "1")
            .env(ferric::sweep::WORKER_ENV, "1")
            .env("FERRIC_TEST_FAULT", "prune-any-os")
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    let log = || fs::read_to_string(home.events_path()).unwrap_or_default();
    let lock = ferric::sweep::lock(&home).unwrap().unwrap();
    run_worker();
    assert!(!log().contains("prune.sweep_claimed"));
    drop(lock);
    run_worker();
    assert_eq!(log().matches("prune.sweep_claimed").count(), 1);
    assert!(!log().contains("prune.sweep_started"));
}

#[test]
fn a_second_worker_for_one_reservation_does_not_sweep() {
    let sb = Sandbox::new(1, "exit 0");
    let home = sb.home();
    fs::write(home.root().join("prune-sweep.last"), "1").unwrap();
    let trace = sb.root.join("trace");
    let run_worker = |reserved: Option<&str>| {
        let mut command = sb.command(FERRIC);
        command
            .arg("prune-sweep")
            .env("FERRIC_PRUNE_SWEEP", "1")
            .env(ferric::sweep::WORKER_ENV, "1")
            .env("FERRIC_TEST_FAULT", "prune-any-os")
            .env("FERRIC_TEST_TRACE", &trace);
        if let Some(reserved) = reserved {
            command.env(ferric::sweep::STAMP_ENV, reserved);
        }
        let out = command.output().unwrap();
        assert!(out.status.success(), "{out:?}");
    };
    let sweeps = || {
        fs::read_to_string(&trace)
            .unwrap_or_default()
            .matches("sweep.throttled")
            .count()
    };
    // A worker for an older stamp does not sweep.
    run_worker(Some("0"));
    assert_eq!(sweeps(), 0);
    // The first worker for the current stamp does, and a second does not.
    run_worker(Some("1"));
    assert_eq!(sweeps(), 1);
    run_worker(Some("1"));
    run_worker(None);
    assert_eq!(sweeps(), 1);
    let log = fs::read_to_string(home.events_path()).unwrap_or_default();
    assert_eq!(log.matches("prune.sweep_claimed").count(), 1, "{log}");
}

fn run_sweep_worker(sb: &Sandbox, reserved: &str, trace: &std::path::Path) {
    let out = sb
        .command(FERRIC)
        .arg("prune-sweep")
        .env("FERRIC_PRUNE_SWEEP", "1")
        .env(ferric::sweep::WORKER_ENV, "1")
        .env(ferric::sweep::STAMP_ENV, reserved)
        .env("FERRIC_TEST_FAULT", "prune-any-os")
        .env("FERRIC_TEST_TRACE", trace)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
}

#[test]
fn a_worker_for_a_start_that_ran_out_does_not_sweep() {
    let sb = Sandbox::new(1, "exit 0");
    let stamp = sb.home().root().join("prune-sweep.last");
    fs::write(&stamp, "7").unwrap();
    fs::File::options()
        .write(true)
        .open(&stamp)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(2 * 3600))
        .unwrap();
    let trace = sb.root.join("trace");
    run_sweep_worker(&sb, "7", &trace);
    assert!(!trace.exists());
    // Control: the same stamp, made now, sweeps.
    fs::write(&stamp, "7").unwrap();
    run_sweep_worker(&sb, "7", &trace);
    assert!(
        fs::read_to_string(&trace)
            .unwrap()
            .contains("sweep.throttled")
    );
}

#[test]
fn a_worker_does_not_claim_while_a_shim_holds_the_reservation() {
    let sb = Sandbox::new(1, "exit 0");
    let home = sb.home();
    fs::write(home.root().join("prune-sweep.last"), "7").unwrap();
    let reservation = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(home.root().join("prune-sweep.stamp.lock"))
        .unwrap();
    reservation.try_lock().unwrap();
    let trace = sb.root.join("trace");
    run_sweep_worker(&sb, "7", &trace);
    assert!(
        !fs::read_to_string(&trace)
            .unwrap_or_default()
            .contains("sweep.throttled")
    );
    drop(reservation);
    run_sweep_worker(&sb, "7", &trace);
    assert!(
        fs::read_to_string(&trace)
            .unwrap()
            .contains("sweep.throttled")
    );
}

#[test]
fn a_worker_for_an_old_start_never_holds_the_sweep_lock() {
    let sb = Sandbox::new(1, "exit 0");
    let home = sb.home();
    fs::write(home.root().join("prune-sweep.last"), "8").unwrap();
    let reservation = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(home.root().join("prune-sweep.stamp.lock"))
        .unwrap();
    reservation.try_lock().unwrap();
    let trace = sb.root.join("trace");
    // The worker is for another start, and it waits for the stamp lock.
    let mut worker = sb
        .command(FERRIC)
        .arg("prune-sweep")
        .env("FERRIC_PRUNE_SWEEP", "1")
        .env(ferric::sweep::WORKER_ENV, "1")
        .env(ferric::sweep::STAMP_ENV, "7")
        .env("FERRIC_TEST_FAULT", "prune-any-os")
        .env("FERRIC_TEST_TRACE", &trace)
        .spawn()
        .unwrap();
    assert!(
        wait_until(Duration::from_secs(15), || {
            fs::read_to_string(&trace).is_ok_and(|text| text.contains("sweep.stamp-lock-wait"))
        }),
        "the worker did not wait for the stamp lock"
    );
    // The sweep lock is free meanwhile: a worker for the current start can
    // take it.
    assert!(ferric::sweep::lock(&home).unwrap().is_some());
    drop(reservation);
    assert!(worker.wait().unwrap().success());
}

#[test]
fn a_worker_waits_a_short_time_for_the_sweep_lock() {
    let sb = Sandbox::new(1, "exit 0");
    let home = sb.home();
    fs::write(home.root().join("prune-sweep.last"), "7").unwrap();
    let held = ferric::sweep::lock(&home).unwrap().unwrap();
    let trace = sb.root.join("trace");
    let mut worker = sb
        .command(FERRIC)
        .arg("prune-sweep")
        .env("FERRIC_PRUNE_SWEEP", "1")
        .env(ferric::sweep::WORKER_ENV, "1")
        .env(ferric::sweep::STAMP_ENV, "7")
        .env("FERRIC_TEST_FAULT", "prune-any-os")
        .env("FERRIC_TEST_TRACE", &trace)
        .spawn()
        .unwrap();
    // The worker has tried the sweep lock and found it held.
    assert!(wait_until(Duration::from_secs(15), || {
        fs::read_to_string(&trace).is_ok_and(|text| text.contains("sweep.sweep-lock-busy"))
    }));
    drop(held);
    assert!(worker.wait().unwrap().success());
    // The lock came free within the wait: the worker took it and swept.
    let text = fs::read_to_string(&trace).unwrap();
    assert!(text.contains("sweep.sweep-lock-taken"), "{text}");
    assert!(text.contains("sweep.throttled"), "{text}");
}

fn worker_command(
    sb: &Sandbox,
    reserved: &str,
    trace: &std::path::Path,
    fault: &str,
) -> std::process::Command {
    let mut command = sb.command(FERRIC);
    command
        .arg("prune-sweep")
        .env("FERRIC_PRUNE_SWEEP", "1")
        .env(ferric::sweep::WORKER_ENV, "1")
        .env(ferric::sweep::STAMP_ENV, reserved)
        .env("FERRIC_TEST_FAULT", format!("prune-any-os{fault}"))
        .env("FERRIC_TEST_TRACE", trace);
    command
}

#[test]
fn a_start_that_became_old_while_the_sweep_lock_was_busy_never_sweeps() {
    let sb = Sandbox::new(1, "exit 0");
    let home = sb.home();
    let stamp = home.root().join("prune-sweep.last");
    fs::write(&stamp, "7").unwrap();
    let held = ferric::sweep::lock(&home).unwrap().unwrap();
    let trace = sb.root.join("trace");
    let mut worker = worker_command(&sb, "7", &trace, "").spawn().unwrap();
    assert!(wait_until(Duration::from_secs(15), || {
        fs::read_to_string(&trace).is_ok_and(|text| text.contains("sweep.sweep-lock-busy"))
    }));
    // Another shim reserves a new start meanwhile.
    let reservation = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(home.root().join("prune-sweep.stamp.lock"))
        .unwrap();
    let probe = || match reservation.try_lock() {
        Ok(()) => true,
        Err(fs::TryLockError::WouldBlock) => false,
        Err(fs::TryLockError::Error(error)) => panic!("stamp lock: {error}"),
    };
    assert!(wait_until(Duration::from_millis(200), probe), "stamp busy");
    fs::write(&stamp, "8").unwrap();
    drop(reservation);
    drop(held);
    assert!(worker.wait().unwrap().success());
    let text = fs::read_to_string(&trace).unwrap();
    assert!(!text.contains("sweep.throttled"), "{text}");
    // The worker for the old start never took the sweep lock.
    assert!(!text.contains("sweep.sweep-lock-taken"), "{text}");
    assert!(!home.root().join("prune-sweep.claimed").exists());
}

#[test]
fn a_stamp_that_ages_while_the_locks_are_taken_never_sweeps() {
    // The start is current when the worker looks, and an hour old when it
    // holds both locks: it does not claim, and it does not sweep.
    let sb = Sandbox::new(1, "exit 0");
    let home = sb.home();
    fs::write(home.root().join("prune-sweep.last"), "7").unwrap();
    let trace = sb.root.join("trace");
    let out = worker_command(&sb, "7", &trace, ",sweep-stamp-ages")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = fs::read_to_string(&trace).unwrap_or_default();
    assert!(!text.contains("sweep.throttled"), "{text}");
    assert!(!home.root().join("prune-sweep.claimed").exists());
}

#[test]
fn a_second_lock_granted_after_the_deadline_is_not_used() {
    let sb = Sandbox::new(1, "exit 0");
    let home = sb.home();
    fs::write(home.root().join("prune-sweep.last"), "7").unwrap();
    let trace = sb.root.join("trace");
    let out = worker_command(&sb, "7", &trace, ",sweep-late-sweep-lock")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = fs::read_to_string(&trace).unwrap_or_default();
    assert!(!text.contains("sweep.throttled"), "{text}");
    assert!(!home.root().join("prune-sweep.claimed").exists());
}

#[test]
fn the_hour_is_measured_from_the_spawn() {
    // The sync of the stamp takes a while (injected). The stamp's time is
    // set after it, so it is not older than the start of the worker.
    let sb = Sandbox::new(1, "exit 0");
    let home = sb.home();
    let out = sb
        .command(home.shim_path())
        .arg("build")
        .env("FERRIC_PRUNE_SWEEP", "1")
        .env("FERRIC_TEST_FAULT", "prune-any-os,stamp-sync-delay")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let log = fs::read_to_string(home.events_path()).unwrap();
    let started = log
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|event| event["kind"] == "prune.sweep_started")
        .expect("the worker was not started");
    let started_ms = started["ts_ms"].as_u64().unwrap();
    let stamp_ms = fs::metadata(home.root().join("prune-sweep.last"))
        .unwrap()
        .modified()
        .unwrap()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64;
    assert!(
        stamp_ms + 500 >= started_ms,
        "the stamp is {} ms older than the start",
        started_ms.saturating_sub(stamp_ms)
    );
}

#[test]
fn a_claim_that_cannot_be_synced_means_no_sweep() {
    // The worker fails (its start counts as a failed worker), and it does
    // not sweep.
    let sb = Sandbox::new(1, "exit 0");
    let home = sb.home();
    fs::write(home.root().join("prune-sweep.last"), "7").unwrap();
    let trace = sb.root.join("trace");
    let out = worker_command(&sb, "7", &trace, ",claim-sync-error")
        .output()
        .unwrap();
    assert!(!out.status.success(), "{out:?}");
    let text = fs::read_to_string(&trace).unwrap_or_default();
    assert!(!text.contains("sweep.throttled"), "{text}");
    // The write was made before the sync failed.
    assert!(home.root().join("prune-sweep.claimed").exists());
}

#[test]
fn a_lock_granted_after_the_deadline_is_not_used() {
    let sb = Sandbox::new(1, "exit 0");
    let home = sb.home();
    fs::write(home.root().join("prune-sweep.last"), "7").unwrap();
    let trace = sb.root.join("trace");
    let out = worker_command(&sb, "7", &trace, ",sweep-late-lock")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let text = fs::read_to_string(&trace).unwrap_or_default();
    assert!(!text.contains("sweep.throttled"), "{text}");
}

#[test]
fn a_stamp_that_cannot_be_synced_starts_no_worker() {
    let sb = Sandbox::new(1, "exit 0");
    let home = sb.home();
    let out = sb
        .command(home.shim_path())
        .arg("build")
        .env("FERRIC_PRUNE_SWEEP", "1")
        .env("FERRIC_TEST_FAULT", "prune-any-os,stamp-sync-error")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let log = fs::read_to_string(home.events_path()).unwrap_or_default();
    assert!(!log.contains("prune.sweep_started"), "{log}");
    assert!(log.contains("\"stage\":\"reserve\""), "{log}");
}

#[test]
fn a_build_whose_slot_scan_was_uncertain_never_starts_a_sweep() {
    // Admission found no uncertainty when it decided about nesting, but the
    // scan that granted the slot did: the build may be nested.
    let sb = Sandbox::new(1, "exit 0");
    let home = sb.home();
    let out = sb
        .command(home.shim_path())
        .arg("build")
        .env("FERRIC_PRUNE_SWEEP", "1")
        .env(
            "FERRIC_TEST_FAULT",
            "prune-any-os,admit-unknown-when-taking",
        )
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let log = fs::read_to_string(home.events_path()).unwrap_or_default();
    assert!(!log.contains("prune.sweep_"), "{log}");
    assert!(!home.root().join("prune-sweep.last").exists());
}

#[test]
fn a_build_with_unverified_nesting_never_starts_a_sweep() {
    // The outer build holds a slot. Its nested cargo can't verify the outer
    // holder (injected), so it may take the free slot, but it never starts a
    // sweep: only the nested cargo has the sweep on.
    let sb = Sandbox::new(
        2,
        r#"if [ -n "$NESTED" ]; then echo "nested ran" >> "$LOG"; exit 0; fi
FERRIC_PRUNE_SWEEP=1 FERRIC_TEST_FAULT="holder-verify,prune-any-os" NESTED=1 cargo build
echo "rc $?" >> "$LOG""#,
    );
    let home = sb.home();
    let mut run = sb.cargo(&["build"], &[("FERRIC_PRUNE_SWEEP", "0")]);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(sb.log_lines(), vec!["nested ran", "rc 0"]);
    let log = fs::read_to_string(home.events_path()).unwrap_or_default();
    assert!(!log.contains("prune.sweep_"), "{log}");
    assert!(!home.root().join("prune-sweep.last").exists());
}

#[test]
fn a_shim_does_not_start_a_worker_while_another_holds_the_reservation() {
    let sb = Sandbox::new(1, "exit 0");
    let home = sb.home();
    let reservation = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(home.root().join("prune-sweep.stamp.lock"))
        .unwrap();
    reservation.try_lock().unwrap();
    let out = sb
        .command(home.shim_path())
        .arg("build")
        .env("FERRIC_PRUNE_SWEEP", "1")
        .env("FERRIC_TEST_FAULT", "prune-any-os")
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let log = fs::read_to_string(home.events_path()).unwrap_or_default();
    assert!(!log.contains("prune.sweep_"), "{log}");
    assert!(!home.root().join("prune-sweep.last").exists());
}

#[test]
fn forged_or_stale_slot_held_takes_a_slot() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    for forged in ["1", "0", "999999:1", &format!("{}:1", std::process::id())] {
        let held = sb.hold_build_slot();
        let mut run = sb.cargo(&["build"], &[("FERRIC_SLOT_HELD", forged)]);
        assert!(
            wait_until(Duration::from_secs(15), || sb.waiting() == 1),
            "FERRIC_SLOT_HELD={forged} skipped admission"
        );
        assert!(
            sb.log_lines().is_empty(),
            "built without a slot with {forged}"
        );
        drop(held);
        assert_eq!(run.wait(), Some(0));
        fs::remove_file(sb.log()).unwrap();
    }
}

#[test]
fn aliases_and_external_subcommands_take_a_slot() {
    let sb = Sandbox::new(1, r#"echo "ran $1" >> "$LOG""#);
    for sub in ["xtask", "hack"] {
        let held = sb.hold_build_slot();
        let mut run = sb.cargo(&[sub, "ci"], &[]);
        assert!(
            wait_until(Duration::from_secs(15), || sb.waiting() == 1),
            "`cargo {sub}` took no slot"
        );
        drop(held);
        assert_eq!(run.wait(), Some(0));
    }
    // Light commands don't wait.
    let held = sb.hold_build_slot();
    let mut run = sb.cargo(&["metadata"], &[]);
    assert_eq!(run.wait(), Some(0));
    drop(held);
}

#[test]
fn missing_or_zero_capacity_fails_closed() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let capacity = sb.pool(Pool::Build).join("capacity");
    fs::remove_file(&capacity).unwrap();
    assert_eq!(sb.cargo(&["build"], &[]).wait(), Some(70));
    fs::write(&capacity, "0").unwrap();
    assert_eq!(sb.cargo(&["build"], &[]).wait(), Some(70));
    assert!(sb.log_lines().is_empty(), "a build ran without its slot");
}

#[test]
fn build_child_holds_no_lock_fd() {
    // The build and a grandchild outlive both the shim and the holder: the
    // slot must be free then, which proves cargo never got the lock fds.
    let sb = Sandbox::new(
        1,
        r#"sleep 30 & echo "grandchild $!" >> "$LOG"; echo "child $$" >> "$LOG"; wait"#,
    );
    let run = sb.cargo(&["build"], &[]);
    assert!(wait_until(Duration::from_secs(15), || sb.log_lines().len() == 2));
    let shim = run.pgid;
    let ferric_id = fs::metadata(FERRIC)
        .map(|m| {
            (
                std::os::unix::fs::MetadataExt::dev(&m),
                std::os::unix::fs::MetadataExt::ino(&m),
            )
        })
        .unwrap();
    // Each found by identity, read before and after its executable is
    // checked (the same process throughout).
    let holders: Vec<_> = ferric::procinfo::descendants(shim)
        .into_iter()
        .filter_map(|p| {
            let before = common::found(p)?;
            (ferric::procinfo::exe_id(p) == Some(ferric_id) && common::found(p) == Some(before))
                .then_some(before)
        })
        .collect();
    assert_eq!(holders.len(), 1, "expected one holder, got {holders:?}");
    common::send(&holders[0], libc::SIGKILL);
    run.signal(libc::SIGKILL);
    let pool = sb.pool(Pool::Build);
    assert!(
        wait_until(Duration::from_secs(3), || {
            slots::try_acquire(&pool, &slots::Entry::current("build", "probe"))
                .unwrap()
                .is_some()
        }),
        "the slot stayed held after the shim and holder died: the build inherited a lock fd"
    );
    drop(run);
}

#[test]
fn env_stripping_heavy_loop_is_refused_not_deadlocked() {
    // A hop that strips the environment loses any marker: nesting must come
    // from the slot records, so the loop recurses under the outer slot and
    // the ancestor count stops it, instead of deadlocking on that slot. The
    // injected free space is kept: nested builds meet the refuse floor, and
    // the host's own free space must not decide this test.
    let sb = Sandbox::new(
        1,
        r#"exec env -i HOME="$HOME" PATH="$PATH" FERRIC_HOME="$FERRIC_HOME" LOG="$LOG" FERRIC_TEST_FREE_BYTES="$FERRIC_TEST_FREE_BYTES" cargo "$@""#,
    );
    let mut run = sb.cargo(&["build"], &[]);
    assert_eq!(
        run.wait(),
        Some(86),
        "env-stripping heavy loop was not refused"
    );
    assert!(run.max_live < MAX_PROCS);
}

#[test]
fn light_ancestor_does_not_lend_a_slot() {
    // `cargo metadata` holds no slot, so a heavy cargo it starts must take
    // one: with the only slot held by the test, it waits.
    let sb = Sandbox::new(
        1,
        r#"if [ "$1" = metadata ]; then cargo build; exit $?; fi
echo built >> "$LOG""#,
    );
    let held = sb.hold_build_slot();
    let mut run = sb.cargo(&["metadata"], &[]);
    assert!(
        wait_until(Duration::from_secs(15), || sb.waiting() == 1),
        "a build under a light ancestor skipped admission"
    );
    assert!(sb.log_lines().is_empty());
    drop(held);
    assert_eq!(run.wait(), Some(0));
    assert_eq!(sb.log_lines(), vec!["built"]);
}

#[test]
fn unwritable_slot_record_fails_closed() {
    // A nested cargo is recognized by its parent's slot record, so a slot
    // whose record can't be written must not admit a build.
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let slot = sb.pool(Pool::Build).join("slot-0");
    fs::set_permissions(&slot, fs::Permissions::from_mode(0o444)).unwrap();
    assert_eq!(sb.cargo(&["build"], &[]).wait(), Some(70));
    assert!(
        sb.log_lines().is_empty(),
        "a build ran without a recorded slot"
    );
    fs::set_permissions(&slot, fs::Permissions::from_mode(0o644)).unwrap();
}

#[test]
fn nested_cargo_of_an_orphaned_build_does_not_deadlock() {
    // The shim dies mid-build; the holder keeps the slot for the build. A
    // nested heavy cargo the build then runs must be recognized through the
    // build child named in the slot record, not wait for its own slot.
    let sb = Sandbox::new(
        1,
        r#"echo "ready ${NESTED:-outer}" >> "$LOG"
while [ ! -f "$GO" ]; do sleep 0.05; done
if [ -z "$NESTED" ]; then NESTED=1 cargo build; echo "nested rc=$?" >> "$LOG"; fi
exit 0"#,
    );
    let go = sb.root.join("go");
    let run = sb.cargo(&["build"], &[("GO", go.to_str().unwrap())]);
    assert!(wait_until(Duration::from_secs(15), || sb.log_lines()
        == ["ready outer"]));
    run.signal(libc::SIGKILL);
    // Reap it, as its real parent would at once: the orphaned case, not a
    // lingering zombie.
    let mut run = run;
    assert!(wait_until(Duration::from_secs(5), || run
        .exited()
        .is_some()));
    run.reap();
    fs::write(&go, "").unwrap();
    assert!(
        wait_until(Duration::from_secs(10), || sb
            .log_lines()
            .iter()
            .any(|l| l == "nested rc=0")),
        "the orphaned build's nested cargo blocked: {:?}",
        sb.log_lines()
    );
    drop(run);
}

#[test]
fn nested_build_keeps_the_slot_after_its_lender_exits() {
    // The outer build starts a nested build in the background and exits as
    // soon as it runs. The nested build claimed the outer slot before it
    // ran, so an unrelated build must wait until the nested one ends.
    let sb = Sandbox::new(
        1,
        r#"if [ -n "$NESTED" ]; then echo "nested start" >> "$LOG"; sleep 1.5; echo "nested end" >> "$LOG"; exit 0; fi
if [ -n "$OTHER" ]; then echo "other ran" >> "$LOG"; exit 0; fi
NESTED=1 cargo build &
while ! grep -q "nested start" "$LOG" 2>/dev/null; do sleep 0.05; done
exit 0"#,
    );
    let mut outer = sb.cargo(&["build"], &[]);
    assert_eq!(outer.wait(), Some(0));
    assert!(sb.log_lines().contains(&"nested start".to_owned()));
    let mut other = sb.cargo(&["build"], &[("OTHER", "1")]);
    assert_eq!(other.wait(), Some(0));
    let lines = sb.log_lines();
    let end = lines.iter().position(|l| l == "nested end");
    let ran = lines.iter().position(|l| l == "other ran");
    assert!(
        end.is_some() && ran.is_some() && end < ran,
        "an unrelated build ran while the nested build still held the slot: {lines:?}"
    );
}

#[test]
fn nested_breadth_is_capped() {
    // `max_nested = 2`: a build starting three nested builds at once gets
    // two of them run under its slot and the third refused (exit 86). The
    // nested builds hold their claims until the test releases them, so the
    // third always arrives while two claims live.
    let sb = Sandbox::new(
        1,
        r#"if [ -n "$NESTED" ]; then touch "$LOG.n$NESTED"; n=0; while [ ! -f "$LOG.release" ] && [ $n -lt 300 ]; do sleep 0.05; n=$((n+1)); done; exit 0; fi
for i in 1 2 3; do (NESTED=$i cargo build; echo "rc $?" >> "$LOG") & done
wait
exit 0"#,
    );
    sb.config("[shim]\nmax_nested = 2\n");
    let mut run = sb.cargo(&["build"], &[]);
    let marker =
        |suffix: &str| std::path::PathBuf::from(format!("{}.{suffix}", sb.log().display()));
    let claimed = || {
        (1..=3)
            .filter(|i| marker(&format!("n{i}")).exists())
            .count()
    };
    assert!(
        wait_until(Duration::from_secs(15), || claimed() == 3
            || sb.log_lines().iter().any(|l| l == "rc 86")),
        "the nested builds never started"
    );
    fs::write(marker("release"), "").unwrap();
    assert_eq!(run.wait(), Some(0));
    let mut codes: Vec<String> = sb.log_lines();
    codes.sort();
    assert_eq!(
        codes,
        vec!["rc 0", "rc 0", "rc 86"],
        "breadth cap not enforced"
    );
    assert!(run.max_live < MAX_PROCS);
}

#[test]
fn incomplete_ancestor_count_is_refused() {
    // The ancestor count is the backstop a hop can't reset: without it the
    // shim refuses, even with a valid FERRIC_SHIM_DEPTH of 0.
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let mut run = sb.cargo(
        &["metadata"],
        &[
            ("FERRIC_TEST_FAULT", "ancestors-error"),
            ("FERRIC_SHIM_DEPTH", "0"),
        ],
    );
    assert_eq!(run.wait(), Some(86));
    assert!(run.stderr().contains("can't be counted"));
    // Ancestors whose executable can't be identified count as ferric: with
    // max_depth 2, the test's own ancestors (at least two) reach it.
    sb.config("[shim]\nmax_depth = 2\n");
    let mut run = sb.cargo(&["metadata"], &[("FERRIC_TEST_FAULT", "ancestors-unknown")]);
    assert_eq!(run.wait(), Some(86));
    assert!(run.stderr().contains("count as ferric"));
    assert!(sb.log_lines().is_empty(), "a refused cargo ran");
    // Control: identified ancestors (none of them ferric) proceed.
    assert_eq!(sb.cargo(&["metadata"], &[]).wait(), Some(0));
}

#[test]
fn holder_keeps_the_slot_through_inspection_errors() {
    // The shim dies mid-build; the holder must keep the slot until it has
    // positive evidence the build is gone. While every inspection fails, the
    // slot stays held even after the build exits; then it is released.
    let sb = Sandbox::new(1, r#"echo started >> "$LOG"; sleep 1; echo done >> "$LOG""#);
    let errors_until = common::now_ms() + 8000;
    let fault = format!("inspect-error:{errors_until}");
    let run = sb.cargo(&["build"], &[("FERRIC_TEST_FAULT", &fault)]);
    assert!(wait_until(Duration::from_secs(15), || sb.log_lines().len() == 1));
    run.signal(libc::SIGKILL);
    let pool = sb.pool(Pool::Build);
    let free = || {
        slots::try_acquire(&pool, &slots::Entry::current("build", "probe"))
            .unwrap()
            .is_some()
    };
    // The build is over, but the holder can't prove it.
    assert!(wait_until(Duration::from_secs(15), || sb.log_lines().len() == 2));
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        common::now_ms() < errors_until,
        "the test ran too slowly to check"
    );
    assert!(
        !free(),
        "the holder released the slot on an inspection error"
    );
    assert!(
        wait_until(Duration::from_secs(12), free),
        "the holder kept the slot after the build was provably gone"
    );
    drop(run);
}

#[test]
fn inherited_sigchld_ignore_keeps_the_build_waitable() {
    // With SIGCHLD ignored, the kernel would reap the build at exit: the
    // shim must still see its real exit status.
    let sb = Sandbox::new(1, "exit 3");
    let mut cmd = sb.command("/usr/bin/perl");
    cmd.args(["-e", "$SIG{CHLD} = 'IGNORE'; exec @ARGV or die"])
        .arg(sb.root.join("home/bin/cargo"))
        .arg("build");
    let mut run = common::Supervised::spawn(cmd);
    assert_eq!(run.wait(), Some(3), "{}", run.stderr());
}

#[test]
fn a_child_abandoned_after_a_mask_failure_never_blocks_forwarding() {
    // Restoring the signal mask after the fork fails (injected). The child
    // is abandoned through the usual path, outside the lifecycle lock:
    // paused there with the child still alive and blocked, a cancel sent to
    // the shim is taken by the forwarder at once.
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let trace = sb.root.join("trace");
    let spec = format!("abandon.before-wait:{}", pauses.display());
    let mut run = sb.cargo(
        &["build"],
        &[
            ("FERRIC_TEST_FAULT", "mask-restore"),
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_TRACE", trace.to_str().unwrap()),
        ],
    );
    let locked = |trace: &std::path::Path| {
        fs::read_to_string(trace)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.ends_with(" forward.locked"))
            .count()
    };
    at_pause(&pauses, "abandon.before-wait", || {
        let before = locked(&trace);
        run.signal(libc::SIGTERM);
        assert!(
            wait_until(Duration::from_secs(5), || locked(&trace) > before),
            "the forwarder couldn't take the lifecycle lock while a child was being abandoned"
        );
    });
    assert_eq!(run.wait(), Some(70));
    let stderr = run.stderr();
    assert!(stderr.contains("signal mask"), "{stderr}");
    assert!(sb.log_lines().is_empty(), "an abandoned build ran");
}

#[test]
fn launch_failures_are_reported() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    // A failed setup step in the forked child: 70 and the stage, not a bare
    // 127, and the build never runs.
    for (fault, needle) in [
        ("child-setup", "before exec"),
        ("mask-restore", "signal mask"),
        ("signals-install", "signal forwarding"),
    ] {
        let mut run = sb.cargo(&["build"], &[("FERRIC_TEST_FAULT", fault)]);
        assert_eq!(run.wait(), Some(70), "{fault}");
        let stderr = run.stderr();
        assert!(stderr.contains(needle), "{fault}: {stderr}");
    }
    assert!(
        sb.log_lines().is_empty(),
        "a build ran after a failed launch"
    );
    // The forwarder failing mid-build says so; the build still finishes.
    let mut run = sb.cargo(&["build"], &[("FERRIC_TEST_FAULT", "forwarder-error")]);
    assert_eq!(run.wait(), Some(0));
    assert!(run.stderr().contains("signal forwarding stopped"));
}

/// Holds `slot` of the build pool as the test, with a record that names
/// this test process as the build child the slot is held for.
fn hold_slot_for_this_test(sb: &Sandbox, slot: usize) -> fs::File {
    hold_slot_for_this_test_with_holder(sb, slot, slots::HolderId::default())
}

/// As [`hold_slot_for_this_test`], with `holder` recorded as its holder.
fn hold_slot_for_this_test_with_holder(
    sb: &Sandbox,
    slot: usize,
    holder: slots::HolderId,
) -> fs::File {
    let me = i32::try_from(std::process::id()).unwrap();
    let mut entry = slots::Entry::current("build", "test-holder");
    entry.holder = holder;
    entry.child_pid = std::process::id();
    entry.child_start = ferric::procinfo::start_time(me).unwrap();
    let path = sb.pool(Pool::Build).join(format!("slot-{slot}"));
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .unwrap();
    file.try_lock().unwrap();
    slots::write_record(&file, &entry).unwrap();
    file
}

#[test]
fn a_forged_slot_beyond_the_pool_lends_nothing() {
    // A locked `slot-99` (the pool never had 100 slots) whose record names
    // a real ancestor of the shim (this test) as the build child: nesting
    // must ignore it, so the build waits for the real slot.
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let real = sb.hold_build_slot();
    let forged = hold_slot_for_this_test(&sb, 99);
    // Non-canonical names of slot 0 are never read either.
    let mut aliases = Vec::new();
    for name in ["slot-00", "slot-+0"] {
        let me = i32::try_from(std::process::id()).unwrap();
        let mut entry = slots::Entry::current("build", "forger");
        entry.child_pid = std::process::id();
        entry.child_start = ferric::procinfo::start_time(me).unwrap();
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(sb.pool(Pool::Build).join(name))
            .unwrap();
        file.try_lock().unwrap();
        slots::write_record(&file, &entry).unwrap();
        aliases.push(file);
    }
    let mut run = sb.cargo(&["build"], &[]);
    assert!(
        wait_until(Duration::from_secs(15), || sb.waiting() == 1),
        "a forged out-of-range slot record lent its slot"
    );
    assert!(sb.log_lines().is_empty());
    drop(real);
    assert_eq!(run.wait(), Some(0));
    drop(forged);
}

#[test]
fn nesting_that_cannot_be_decided_fails_closed() {
    // A held slot names an ancestor whose identity can't be read: the shim
    // can't tell whether it nests, and waiting could deadlock on its own
    // ancestor's slot. It exits 70 instead.
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let held = hold_slot_for_this_test(&sb, 0);
    let mut run = sb.cargo(&["build"], &[("FERRIC_TEST_FAULT", "inspect-error")]);
    assert_eq!(run.wait(), Some(70));
    let stderr = run.stderr();
    assert!(stderr.contains("can't tell"), "{stderr}");
    assert!(
        sb.log_lines().is_empty(),
        "a build ran without a decided slot"
    );
    drop(held);

    // A live, recorded holder: the record names an ancestor, and its holder
    // is a real process that passes verification (argv0 `ferric-holder` for
    // macOS's check; on Linux its executable inode is recorded).
    use std::os::unix::process::CommandExt as _;
    let mut holder = std::process::Command::new("/bin/sleep")
        .arg0(ferric::holder::HOLDER_ARGV0)
        .arg("30")
        .spawn()
        .unwrap();
    let holder_pid = i32::try_from(holder.id()).unwrap();
    let recorded = slots::HolderId::of(holder_pid).unwrap();
    // Control: as recorded, the holder verifies, so the build nests under
    // the slot and runs.
    let held = hold_slot_for_this_test_with_holder(&sb, 0, recorded);
    let mut run = sb.cargo(&["build"], &[]);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(sb.log_lines(), vec!["ran"], "the control didn't nest");
    drop(held);
    fs::remove_file(sb.log()).unwrap();
    // Inspecting it fails: "can't be inspected". Another process identity
    // (same pid and start, another unique id or executable): it isn't the
    // recorded holder. Each case fails closed, for its own reason.
    let other = slots::HolderId {
        uniq: recorded.uniq ^ 1,
        exe: (recorded.exe.0, recorded.exe.1 ^ 1),
        ..recorded
    };
    let not_it = if cfg!(target_os = "macos") {
        "isn't the recorded holder"
    } else {
        "doesn't run the recorded holder"
    };
    for (fault, id, why) in [
        ("inspect-error", recorded, "can't be inspected"),
        ("", other, not_it),
    ] {
        let held = hold_slot_for_this_test_with_holder(&sb, 0, id);
        let mut run = sb.cargo(&["build"], &[("FERRIC_TEST_FAULT", fault)]);
        assert_eq!(run.wait(), Some(70), "{why}");
        let stderr = run.stderr();
        assert!(stderr.contains("can't tell"), "{why}: {stderr}");
        assert!(stderr.contains(why), "{why}: {stderr}");
        assert!(sb.log_lines().is_empty(), "{why}: a build ran");
        drop(held);
    }
    let _ = ferric::sig::kill_child(&mut holder);
    let _ = holder.wait();
}

#[test]
fn an_ancestor_whose_identity_cant_be_read_never_makes_a_nested_build_wait() {
    // The outer build holds the only slot and starts a nested build. The
    // nested shim walks its ancestor chain, but every ancestor's start time
    // fails to read (injected). The outer slot's record then names an
    // ancestor it can't confirm: unknown, not a non-match, so the nested
    // build exits 70 instead of waiting forever on its own ancestor's slot.
    let sb = Sandbox::new(
        1,
        r#"if [ -n "$NESTED" ]; then echo "nested ran" >> "$LOG"; exit 0; fi
FERRIC_TEST_FAULT=ancestry-start-error NESTED=1 cargo build
echo "rc $?" >> "$LOG"
exit 0"#,
    );
    let mut outer = sb.cargo(&["build"], &[]);
    assert_eq!(outer.wait(), Some(0), "{}", outer.stderr());
    assert_eq!(sb.log_lines(), vec!["rc 70"]);
    let stderr = outer.stderr();
    assert!(stderr.contains("identity can't be read"), "{stderr}");
}

#[test]
fn a_transient_ancestry_fault_still_lets_a_nested_build_nest() {
    // The outer build holds the only slot; its nested build's first three
    // reads of an ancestor's start time fail (injected at the read), then
    // work again. The retry outlasts them, so the nested build nests and
    // runs instead of exiting 70.
    let sb = Sandbox::new(
        1,
        r#"if [ -n "$NESTED" ]; then echo "nested ran" >> "$LOG"; exit 0; fi
FERRIC_TEST_FAULT="ancestry-start-error#3" NESTED=1 cargo build
echo "rc $?" >> "$LOG"
exit 0"#,
    );
    let mut outer = sb.cargo(&["build"], &[]);
    assert_eq!(outer.wait(), Some(0), "{}", outer.stderr());
    assert_eq!(
        sb.log_lines(),
        vec!["nested ran", "rc 0"],
        "a nested build failed on a transient ancestry fault"
    );
}

/// The trace markers of the process that wrote `marker`, in order.
fn trace_of(path: &std::path::Path, marker: &str) -> Vec<String> {
    let text = fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<(&str, &str)> = text
        .lines()
        .filter_map(|line| {
            let mut fields = line.splitn(3, ' ');
            let _when = fields.next()?;
            Some((fields.next()?, fields.next()?))
        })
        .collect();
    let Some(&(pid, _)) = lines.iter().find(|(_, m)| *m == marker) else {
        return Vec::new();
    };
    lines
        .iter()
        .filter(|(p, _)| *p == pid)
        .map(|(_, m)| (*m).to_owned())
        .collect()
}

#[test]
fn a_failing_holder_verification_is_retried_outside_the_ledger() {
    // The outer build holds the only slot; its nested build's first three
    // reads of the outer holder's identity fail (injected at the read).
    // The nesting decision is retried, each retry a fresh ledger section
    // that verifies the holder again, with the backoff taken outside the
    // ledger: the nested build nests and runs instead of exiting 70.
    let sb = Sandbox::new(
        1,
        r#"if [ -n "$NESTED" ]; then echo "nested ran" >> "$LOG"; exit 0; fi
FERRIC_TEST_FAULT="holder-verify#3" FERRIC_TEST_TRACE="$TRACE" NESTED=1 cargo build
echo "rc $?" >> "$LOG"
exit 0"#,
    );
    let trace = sb.root.join("trace");
    let mut outer = sb.cargo(&["build"], &[("TRACE", trace.to_str().unwrap())]);
    assert_eq!(outer.wait(), Some(0), "{}", outer.stderr());
    assert_eq!(
        sb.log_lines(),
        vec!["nested ran", "rc 0"],
        "a nested build failed on a transient holder verification"
    );
    let markers = trace_of(&trace, "admit.unknown-retry");
    let retries = markers
        .iter()
        .filter(|m| *m == "admit.unknown-retry")
        .count();
    assert_eq!(retries, 3, "{markers:?}");
    let mut held = false;
    for marker in &markers {
        match marker.as_str() {
            "ledger.acquired" => held = true,
            "ledger.released" => held = false,
            "admit.unknown-retry" => assert!(!held, "a retry waited under the ledger: {markers:?}"),
            _ => {}
        }
    }
}

#[test]
fn a_holder_that_never_verifies_still_fails_closed() {
    // Every read of the outer holder's identity fails: once the retries
    // are spent, the nested build refuses (exit 70) rather than wait on
    // what may be its own ancestor's slot.
    let sb = Sandbox::new(
        1,
        r#"if [ -n "$NESTED" ]; then echo "nested ran" >> "$LOG"; exit 0; fi
FERRIC_TEST_FAULT="holder-verify" NESTED=1 cargo build
echo "rc $?" >> "$LOG"
exit 0"#,
    );
    let mut outer = sb.cargo(&["build"], &[]);
    assert_eq!(outer.wait(), Some(0), "{}", outer.stderr());
    assert_eq!(sb.log_lines(), vec!["rc 70"]);
}

#[test]
fn a_stopped_holder_at_registration_never_hangs_the_shim() {
    // The holder is stopped (SIGSTOP) before the shim registers the build
    // with it. Registration times out: the build, not yet started, is
    // abandoned, the holder is killed (freeing the slot), and the shim
    // exits 70 instead of hanging with the slot held.
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("holder.before-register:{}", pauses.display());
    let mut run = sb.cargo(
        &["build"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_HOLDER_REPLY_MS", "1000"),
        ],
    );
    let shim = run.pgid;
    at_pause(&pauses, "holder.before-register", || {
        let holder = common::holder_of(shim).expect("the build's holder");
        common::send(&holder, libc::SIGSTOP);
    });
    let started = std::time::Instant::now();
    assert_eq!(run.wait(), Some(70), "{}", run.stderr());
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    assert!(
        sb.log_lines().is_empty(),
        "a build ran without a registered holder"
    );
    assert!(
        wait_until(Duration::from_secs(5), || slots::usage(
            &sb.pool(Pool::Build)
        )
        .is_ok_and(|u| u.held.is_empty())),
        "the stopped holder kept the slot"
    );
}

#[test]
fn a_stopped_holder_at_release_never_hangs_the_shim() {
    // The holder is stopped while the build runs. When the build ends, the
    // shim's release times out, kills the holder (freeing the slot) and ends
    // with the build's status instead of hanging.
    let sb = Sandbox::new(
        1,
        r#"echo started >> "$LOG"
while [ ! -f "$LOG.go" ]; do sleep 0.05; done
exit 3"#,
    );
    let mut run = sb.cargo(&["build"], &[("FERRIC_TEST_HOLDER_REPLY_MS", "1000")]);
    assert!(wait_until(Duration::from_secs(15), || sb
        .log_lines()
        .contains(&"started".to_owned())));
    let holder = common::holder_of(run.pgid).expect("the build's holder");
    common::send(&holder, libc::SIGSTOP);
    fs::write(format!("{}.go", sb.log().display()), "").unwrap();
    let started = std::time::Instant::now();
    let code = run.wait();
    let stderr = run.stderr();
    assert_eq!(code, Some(3), "{stderr}");
    assert!(
        started.elapsed() < Duration::from_secs(10),
        "{:?}",
        started.elapsed()
    );
    // Stopped is not dead: the shim must not take it for an early death.
    assert!(
        !stderr.contains("died"),
        "a stopped holder was reported dead: {stderr}"
    );
    // The holder had to be killed: the shim says so.
    assert!(
        stderr.contains("wasn't released cleanly"),
        "a holder that had to be killed went unreported: {stderr}"
    );
    assert!(
        wait_until(Duration::from_secs(5), || slots::usage(
            &sb.pool(Pool::Build)
        )
        .is_ok_and(|u| u.held.is_empty())),
        "the stopped holder kept the slot"
    );
}

#[test]
fn an_orphaned_slot_is_visible_and_released_only_once_its_build_is_gone() {
    // The shim is SIGKILLed mid-build and left unreaped (a zombie, as when
    // its parent doesn't wait for it): its holder keeps the slot for the
    // build, and `ferric slots` still shows the record, the build and the
    // holder. Releasing is refused while the build runs. Then the holder is
    // stopped and the build ends, leaving an orphaned holder: the listing
    // offers `--release`, which kills it (verified by identity), and the
    // slot frees, its file intact.
    let sb = Sandbox::new(
        1,
        r#"echo started >> "$LOG"
while [ ! -f "$LOG.go" ]; do sleep 0.05; done
exit 0"#,
    );
    let run = sb.cargo(&["build"], &[]);
    assert!(wait_until(Duration::from_secs(15), || sb
        .log_lines()
        .contains(&"started".to_owned())));
    let shim = run.pgid;
    let holder = common::holder_of(shim).expect("the build's holder");
    let shim_start = ferric::procinfo::start_time(shim).expect("the shim's start time");
    run.signal(libc::SIGKILL);
    // Never reaped until the test ends: the shim stays a zombie throughout.
    assert!(wait_until(Duration::from_secs(5), || matches!(
        ferric::procinfo::status(shim, shim_start),
        ferric::procinfo::Status::Zombie
    )));
    let listing = || {
        let out = sb
            .command(FERRIC)
            .arg("slots")
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    let report = || {
        let out = sb
            .command(FERRIC)
            .args(["slots", "--json"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .unwrap();
        let all: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_else(|e| {
            panic!(
                "{e}: {:?} {}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            )
        });
        all.as_array()
            .unwrap()
            .iter()
            .find(|u| u["pool"] == "build")
            .unwrap()["held"][0]
            .clone()
    };
    assert!(wait_until(Duration::from_secs(5), || report()["shim"] == "ended"));
    let held = report();
    assert_eq!(held["build"], "running", "{held}");
    assert_eq!(held["holder_verified"], true, "{held}");
    assert!(
        held["child_pid"].as_u64().unwrap_or(0) > 0,
        "the record was hidden: {held}"
    );
    let release = || {
        sb.command(FERRIC)
            .args(["slots", "--release", "build", "0"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .unwrap()
    };
    let refused = release();
    assert!(
        !refused.status.success(),
        "a running build's slot was released"
    );
    assert!(String::from_utf8_lossy(&refused.stderr).contains("may still run"));
    let text = listing();
    assert!(
        text.contains("end pid") && !text.contains("--release"),
        "{text}"
    );
    // Orphan the holder: stop it, then let the build end.
    common::send(&holder, libc::SIGSTOP);
    fs::write(format!("{}.go", sb.log().display()), "").unwrap();
    assert!(wait_until(Duration::from_secs(5), || report()["build"] == "ended"));
    let text = listing();
    assert!(text.contains("ferric slots --release build 0"), "{text}");
    // A pool from a newer ferric is refused before its record is read.
    let format = sb.pool(Pool::Build).join("format");
    let ours = fs::read_to_string(&format).ok();
    fs::write(&format, "999\n").unwrap();
    let refused = release();
    assert!(
        !refused.status.success(),
        "a newer pool's slot was released"
    );
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("newer ferric"),
        "{}",
        String::from_utf8_lossy(&refused.stderr)
    );
    match ours {
        Some(text) => fs::write(&format, text).unwrap(),
        None => fs::remove_file(&format).unwrap(),
    }
    // The release takes no ledger: it works while another process holds it.
    let ledger = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(sb.pool(Pool::Build).join("ledger.lock"))
        .unwrap();
    ledger.lock().unwrap();
    let released = release();
    assert!(
        released.status.success(),
        "{}",
        String::from_utf8_lossy(&released.stderr)
    );
    ledger.unlock().unwrap();
    assert!(
        slots::usage(&sb.pool(Pool::Build)).is_ok_and(|u| u.held.is_empty()),
        "the slot is still held"
    );
    assert!(
        sb.pool(Pool::Build).join("slot-0").exists(),
        "the slot file was deleted"
    );
}

/// Whether the process tracing to `trace` is blocked on a ledger: its latest
/// ledger event is an exclusive `ledger.waiting`.
fn ledger_blocked(trace: &std::path::Path) -> bool {
    fs::read_to_string(trace)
        .unwrap_or_default()
        .lines()
        .rfind(|l| l.contains(" ledger."))
        .is_some_and(|l| l.ends_with(" ledger.waiting"))
}

/// Pause points: waits until `point` under `dir` is reached, runs
/// `meanwhile`, then releases it.
fn at_pause(dir: &std::path::Path, point: &str, meanwhile: impl FnOnce()) {
    assert!(
        wait_until(Duration::from_secs(20), || dir
            .join(format!("{point}.reached"))
            .exists()),
        "pause point {point} was never reached"
    );
    meanwhile();
    fs::write(dir.join(format!("{point}.go")), "").unwrap();
}

fn pid_in(path: &std::path::Path) -> Option<i32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

#[test]
fn a_slot_handed_to_a_new_owner_lends_nothing_from_its_old_record() {
    // The lender's shim and holder die while its build child C lives on, so
    // the slot frees with C's record still in it. A new owner takes the slot
    // and is paused mid-section, before it rewrites the record. A nested
    // build under C decides meanwhile: it must wait for the ledger, then see
    // the new owner's record (no match), and wait for the slot, never run
    // alongside the new owner.
    let sb = Sandbox::new(
        1,
        r#"if [ -n "$OTHER" ]; then echo "other start" >> "$LOG"; sleep 1; echo "other end" >> "$LOG"; exit 0; fi
if [ -n "$NESTED" ]; then echo "nested start" >> "$LOG"; exit 0; fi
(NESTED=1 FERRIC_TEST_PAUSE="nest.before-decide:$PAUSES" FERRIC_TEST_TRACE="$NTRACE" cargo build; echo "nested rc $?" >> "$LOG") &
n=0; while ! grep -q "nested rc" "$LOG" 2>/dev/null && [ $n -lt 600 ]; do sleep 0.05; n=$((n+1)); done
exit 0"#,
    );
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    // Only the nested shim writes this trace.
    let ntrace = sb.root.join("nested-trace");
    let lender = sb.cargo(
        &["build"],
        &[
            ("PAUSES", pauses.to_str().unwrap()),
            ("NTRACE", ntrace.to_str().unwrap()),
        ],
    );
    at_pause(&pauses, "nest.before-decide", || {
        // Kill the lender's holder, then its shim: the slot frees while its
        // build child (the nested build's ancestor) lives on.
        let shim = lender.pgid;
        let holder = common::holder_of(shim).expect("the lender's holder");
        common::send(&holder, libc::SIGKILL);
        lender.signal(libc::SIGKILL);
        assert!(wait_until(Duration::from_secs(5), || {
            slots::usage(&sb.pool(Pool::Build)).is_ok_and(|u| u.held.is_empty())
        }));
        let owner_pauses = sb.root.join("owner-pauses");
        fs::create_dir_all(&owner_pauses).unwrap();
        let spec = format!("admit.after-slot-lock:{}", owner_pauses.display());
        let other = sb.cargo(&["build"], &[("OTHER", "1"), ("FERRIC_TEST_PAUSE", &spec)]);
        assert!(wait_until(Duration::from_secs(15), || owner_pauses
            .join("admit.after-slot-lock.reached")
            .exists()));
        // Release the nested build into the held ledger, then, once it is
        // seen blocked there (its latest ledger event a wait), the owner.
        std::mem::forget(other);
        fs::write(pauses.join("nest.before-decide.go"), "").unwrap();
        assert!(
            wait_until(Duration::from_secs(10), || ledger_blocked(&ntrace)),
            "the nested build never waited on the ledger the new owner holds"
        );
        fs::write(owner_pauses.join("admit.after-slot-lock.go"), "").unwrap();
    });
    assert!(
        wait_until(Duration::from_secs(20), || sb
            .log_lines()
            .iter()
            .any(|l| l.starts_with("nested rc"))),
        "the nested build never finished: {:?}",
        sb.log_lines()
    );
    let lines = sb.log_lines();
    let other_end = lines.iter().position(|l| l == "other end");
    let nested_start = lines.iter().position(|l| l == "nested start");
    assert!(
        other_end.is_some() && nested_start.is_some() && other_end < nested_start,
        "the nested build ran alongside the slot's new owner: {lines:?}"
    );
    drop(lender);
}

#[test]
fn after_the_holder_dies_early_the_build_is_still_cancelled_and_ends_cleanly() {
    // The holder is killed mid-build: the shim reaps it (its handle is never
    // waited on again) and says so. A cancel afterwards still reaches the
    // build, and the shim ends with the build's status, never hanging.
    let sb = Sandbox::new(
        1,
        r#"trap 'echo term >> "$LOG"; exit 143' TERM
echo started >> "$LOG"
while :; do sleep 0.05; done"#,
    );
    let mut run = sb.cargo(&["build"], &[]);
    assert!(wait_until(Duration::from_secs(15), || sb
        .log_lines()
        .contains(&"started".to_owned())));
    let holder = common::holder_of(run.pgid).expect("the build's holder");
    common::send(&holder, libc::SIGKILL);
    // The shim reaps it.
    assert!(
        wait_until(Duration::from_secs(5), || !ferric::procinfo::alive(
            holder.pid
        )),
        "the shim never reaped its dead holder"
    );
    run.signal(libc::SIGTERM);
    assert_eq!(run.wait(), Some(143));
    assert!(sb.log_lines().contains(&"term".to_owned()));
    assert!(run.stderr().contains("holder died"));
}

#[test]
fn a_claim_being_published_is_counted() {
    // `max_nested = 1`. Claimer N1 is paused while publishing its claim
    // (inside the ledger section); N2 decides meanwhile. N2 must wait for
    // the ledger, then count N1's claim and be refused (86); it can never
    // remove or miss N1's claim. N1's build runs until N2 has finished (a
    // barrier, not a fixed lifetime), so its claim is live whenever N2
    // decides.
    let sb = Sandbox::new(
        1,
        r#"case "$NESTED" in
1) echo "n1 ran" >> "$LOG"; n=0; while [ ! -f "$LOG.n2-done" ] && [ $n -lt 600 ]; do sleep 0.05; n=$((n+1)); done; exit 0 ;;
2) echo "n2 ran" >> "$LOG"; exit 0 ;;
esac
(NESTED=1 FERRIC_TEST_PAUSE="claim.before-rename:$PAUSES" cargo build; echo "n1 rc $?" >> "$LOG") &
n=0; while [ ! -f "$PAUSES/claim.before-rename.reached" ] && [ $n -lt 300 ]; do sleep 0.05; n=$((n+1)); done
(NESTED=2 FERRIC_TEST_TRACE="$N2TRACE" cargo build; echo "n2 rc $?" >> "$LOG"; : > "$LOG.n2-done") &
wait
exit 0"#,
    );
    sb.config("[shim]\nmax_nested = 1\n");
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    // Only N2's shim writes this trace.
    let n2trace = sb.root.join("n2-trace");
    let mut run = sb.cargo(
        &["build"],
        &[
            ("PAUSES", pauses.to_str().unwrap()),
            ("N2TRACE", n2trace.to_str().unwrap()),
        ],
    );
    at_pause(&pauses, "claim.before-rename", || {
        // N2 is blocked on the ledger N1 holds: its latest ledger event,
        // written after N1 paused, is a wait.
        assert!(
            wait_until(Duration::from_secs(10), || ledger_blocked(&n2trace)),
            "the second claimer never waited on the ledger the first holds"
        );
    });
    assert_eq!(run.wait(), Some(0));
    let mut lines = sb.log_lines();
    lines.sort();
    assert!(lines.contains(&"n1 rc 0".to_owned()), "{lines:?}");
    assert!(
        lines.contains(&"n2 rc 86".to_owned()),
        "a claim being published was missed: {lines:?}"
    );
}

#[test]
fn depth_two_nesting_works_after_the_lender_exits() {
    // Capacity 1. The outer build starts a nested build and exits; the
    // nested build then runs another heavy cargo (depth 2). It nests under
    // the nested build's live claim instead of waiting for the slot that
    // claim keeps busy.
    let sb = Sandbox::new(
        1,
        r#"case "$NESTED" in
1) n=0; while [ ! -f "$LOG.outer-done" ] && [ $n -lt 300 ]; do sleep 0.05; n=$((n+1)); done
   NESTED=2 cargo build; echo "depth2 rc $?" >> "$LOG"; exit 0 ;;
2) echo "depth2 ran" >> "$LOG"; exit 0 ;;
esac
NESTED=1 cargo build &
sleep 0.5
exit 0"#,
    );
    let mut outer = sb.cargo(&["build"], &[]);
    assert_eq!(outer.wait(), Some(0));
    fs::write(format!("{}.outer-done", sb.log().display()), "").unwrap();
    assert!(
        wait_until(Duration::from_secs(20), || sb
            .log_lines()
            .iter()
            .any(|l| l.starts_with("depth2 rc"))),
        "depth-2 nesting deadlocked: {:?}",
        sb.log_lines()
    );
    assert!(
        sb.log_lines().contains(&"depth2 rc 0".to_owned()),
        "{:?}",
        sb.log_lines()
    );
}

/// Holds `slot` of the build pool as the test with a torn record.
fn hold_slot_torn(sb: &Sandbox, slot: usize) -> fs::File {
    let path = sb.pool(Pool::Build).join(format!("slot-{slot}"));
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .unwrap();
    file.try_lock().unwrap();
    std::io::Write::write_all(&mut &file, b"FERRICR2\xff\xff garbage").unwrap();
    file
}

#[test]
fn a_torn_record_never_makes_a_build_wait() {
    // A held slot whose record can't be read could be this build's own
    // ancestor's: with another slot free the build takes it; with none
    // free it exits 70 rather than wait.
    let sb = Sandbox::new(2, r#"echo ran >> "$LOG""#);
    let torn = hold_slot_torn(&sb, 0);
    assert_eq!(sb.cargo(&["build"], &[]).wait(), Some(0));
    assert_eq!(sb.log_lines(), vec!["ran"]);
    let other = sb.hold_build_slot();
    let mut run = sb.cargo(&["build"], &[]);
    assert_eq!(run.wait(), Some(70));
    assert!(run.stderr().contains("can't tell"));
    assert_eq!(sb.log_lines(), vec!["ran"]);
    // A shim whose own record write tears exits 70 too.
    drop(other);
    let mut run = sb.cargo(&["build"], &[("FERRIC_TEST_FAULT", "record-write")]);
    assert_eq!(run.wait(), Some(70));
    drop(torn);
}

#[test]
fn a_stopped_ledger_holder_is_named_and_waited_out() {
    // A shim stopped inside a ledger section (SIGSTOP can't be blocked):
    // another build names it and keeps waiting through every bounded
    // ledger wait instead of exiting 70, then runs once it is resumed.
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("ledger.acquired:{}", pauses.display());
    let mut stuck = sb.cargo(&["build"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(wait_until(Duration::from_secs(15), || pauses
        .join("ledger.acquired.reached")
        .exists()));
    let holder = pid_in(&pauses.join("ledger.acquired.reached"))
        .and_then(common::found)
        .unwrap();
    common::send(&holder, libc::SIGSTOP);
    let mut run = sb.cargo(&["build"], &[("FERRIC_TEST_LEDGER_WAIT_MS", "300")]);
    // Many bounded waits run out while the holder stays stopped: the build
    // must still be waiting (the old behavior exited 70 after the first).
    std::thread::sleep(Duration::from_millis(1500));
    assert!(
        run.exited().is_none(),
        "a build exited on a ledger timeout instead of waiting"
    );
    common::send(&holder, libc::SIGCONT);
    fs::write(pauses.join("ledger.acquired.go"), "").unwrap();
    assert_eq!(stuck.wait(), Some(0), "{}", stuck.stderr());
    assert_eq!(run.wait(), Some(0));
    let stderr = run.stderr();
    assert!(
        stderr.contains(&holder.pid.to_string()),
        "the holder wasn't named: {stderr}"
    );
    assert_eq!(
        stderr.matches("still waiting").count(),
        1,
        "the held ledger wasn't named exactly once: {stderr}"
    );
    assert_eq!(sb.log_lines(), vec!["ran", "ran"]);
}

#[cfg(debug_assertions)]
#[test]
fn the_same_ledger_holder_is_named_once_across_nesting_and_acquisition() {
    check_ledger_notice(["nest.before-decide", "acquire.queued"]);
}

#[cfg(debug_assertions)]
#[test]
fn acquisition_names_the_ledger_holder_on_retry() {
    check_ledger_notice(["acquire.queued"]);
}

#[cfg(debug_assertions)]
fn check_ledger_notice<const N: usize>(points: [&str; N]) {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let slot = sb.hold_build_slot();
    let pool = sb.pool(Pool::Build);
    let trace = sb.root.join("waiter.trace");
    fs::write(&trace, "").unwrap();
    let pauses = points
        .map(|point| format!("{point}:{}", sb.root.display()))
        .join(",");
    let mut run = sb.cargo(
        &["build"],
        &[
            ("FERRIC_TEST_LEDGER_WAIT_MS", "300"),
            (ferric::fault::PAUSE_ENV, &pauses),
            (ferric::fault::TRACE_ENV, trace.to_str().unwrap()),
        ],
    );
    let attempts = || {
        fs::read_to_string(&trace)
            .unwrap()
            .matches(" ledger.waiting\n")
            .count()
    };
    for point in points {
        assert!(
            wait_until(Duration::from_secs(10), || sb
                .root
                .join(format!("{point}.reached"))
                .exists()),
            "the build did not reach {point}"
        );
        let ledger = slots::Ledger::exclusive(&pool).unwrap();
        let before = attempts();
        fs::write(sb.root.join(format!("{point}.go")), "").unwrap();
        assert!(
            wait_until(Duration::from_secs(10), || attempts() >= before + 2),
            "the build did not retry the ledger after {point}"
        );
        drop(ledger);
    }
    drop(slot);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(sb.log_lines(), vec!["ran"]);
    let stderr = run.stderr();
    let holder = format!("by process {} (start ", std::process::id());
    assert_eq!(
        stderr.matches("still waiting").count(),
        1,
        "expected one ledger notice for {points:?}:\n{stderr}"
    );
    let (before_slot, acquisition) = stderr
        .split_once("waiting for a build slot")
        .expect("the build did not report the slot wait");
    let notice = if points.contains(&"nest.before-decide") {
        before_slot
    } else {
        acquisition
    };
    assert_eq!(notice.matches(&holder).count(), 1, "{points:?}: {stderr}");
}

#[test]
fn a_held_ledger_while_queued_for_a_slot_is_waited_out() {
    // The build is queued for the only slot, inside its acquisition loop
    // past the nesting decision (the barrier is the pause point there).
    // The test holds the pool's ledger at that point, past several bounded
    // waits. The slot wait itself must keep waiting, not exit 70, and run
    // once both are free.
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let slot = sb.hold_build_slot();
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("acquire.queued:{}", pauses.display());
    let mut run = sb.cargo(
        &["build"],
        &[
            ("FERRIC_TEST_LEDGER_WAIT_MS", "300"),
            ("FERRIC_TEST_PAUSE", &spec),
        ],
    );
    let ledger = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(sb.pool(Pool::Build).join("ledger.lock"))
        .unwrap();
    at_pause(&pauses, "acquire.queued", || {
        assert_eq!(sb.waiting(), 1, "the build isn't queued for the slot");
        ledger.lock().unwrap();
    });
    std::thread::sleep(Duration::from_millis(1500));
    assert!(
        run.exited().is_none(),
        "a queued build exited on a ledger timeout instead of waiting"
    );
    ledger.unlock().unwrap();
    drop(slot);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(sb.log_lines(), vec!["ran"]);
}

#[test]
fn a_held_ledger_while_deciding_nesting_is_waited_out() {
    // The outer build holds the only slot; its nested build reaches the
    // nesting decision while the build pool's ledger is held (by this
    // test, past several bounded waits). The nested build keeps waiting,
    // then nests and runs, instead of exiting 70.
    let sb = Sandbox::new(
        1,
        r#"if [ -n "$NESTED" ]; then echo "nested ran" >> "$LOG"; exit 0; fi
FERRIC_TEST_PAUSE="nest.before-decide:$PAUSES" FERRIC_TEST_LEDGER_WAIT_MS=300 NESTED=1 cargo build
echo "rc $?" >> "$LOG"
exit 0"#,
    );
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let mut outer = sb.cargo(&["build"], &[("PAUSES", pauses.to_str().unwrap())]);
    let ledger = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(sb.pool(Pool::Build).join("ledger.lock"))
        .unwrap();
    at_pause(&pauses, "nest.before-decide", || {
        ledger.lock().unwrap();
    });
    std::thread::sleep(Duration::from_millis(1500));
    assert_eq!(
        sb.log_lines(),
        Vec::<String>::new(),
        "a nested build ended on a ledger timeout instead of waiting"
    );
    ledger.unlock().unwrap();
    assert_eq!(outer.wait(), Some(0), "{}", outer.stderr());
    assert_eq!(sb.log_lines(), vec!["nested ran", "rc 0"]);
}

#[test]
fn shrinking_keeps_a_held_index_recognized_until_it_drains() {
    // Resizing 2 → 1 while slot 1 is held: the high-water mark stays 2, so
    // slot 1's record still counts; once it drains, a resize lowers it.
    let sb = Sandbox::new(2, r#"echo ran >> "$LOG""#);
    let pool = sb.pool(Pool::Build);
    // Hold both slots, then free slot 0 only (which slot `try_acquire`
    // tries first depends on this process's pid).
    let a = slots::try_acquire(&pool, &slots::Entry::current("build", "t"))
        .unwrap()
        .unwrap();
    let b = slots::try_acquire(&pool, &slots::Entry::current("build", "t"))
        .unwrap()
        .unwrap();
    let (zero, second) = if a.0 == 0 { (a.1, b.1) } else { (b.1, a.1) };
    drop(zero);
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let mut resize = sb.command(FERRIC);
    resize.args(["slots", "--resize", "build", "1"]).env(
        "FERRIC_TEST_PAUSE",
        format!("resize.between-highwater-and-capacity:{}", pauses.display()),
    );
    let mut resize = resize.spawn().unwrap();
    let trace = sb.root.join("trace");
    let mut build = None;
    at_pause(&pauses, "resize.between-highwater-and-capacity", || {
        // The ledger is held: an admission waits rather than read a pool
        // whose files disagree.
        build = Some(sb.cargo(
            &["build"],
            &[("FERRIC_TEST_TRACE", trace.to_str().unwrap())],
        ));
        assert!(
            wait_until(Duration::from_secs(10), || ledger_blocked(&trace)),
            "an admission didn't wait for the resize's ledger"
        );
        assert!(sb.log_lines().is_empty(), "a build ran mid-resize");
    });
    assert!(resize.wait().unwrap().success());
    // Then it runs, in slot 0 (free, and below the new capacity).
    let mut build = build.unwrap();
    assert_eq!(build.wait(), Some(0), "{}", build.stderr());
    assert_eq!(sb.log_lines(), vec!["ran"]);
    assert_eq!(fs::read_to_string(pool.join("capacity")).unwrap(), "1");
    assert_eq!(fs::read_to_string(pool.join("high_water")).unwrap(), "2");
    let usage = slots::usage(&pool).unwrap();
    assert!(usage.held.iter().any(|h| h.slot == 1 && h.draining));
    drop(second);
    let status = sb
        .command(FERRIC)
        .args(["slots", "--resize", "build", "1"])
        .status()
        .unwrap();
    assert!(status.success());
    assert_eq!(fs::read_to_string(pool.join("high_water")).unwrap(), "1");
}

#[test]
fn a_nested_build_after_an_upgrade_nests_or_fails_but_never_hangs() {
    // The outer build runs one ferric binary; before its nested cargo runs,
    // the binary is replaced (a new inode at the same path). The nested
    // build verifies the outer's holder by the identity recorded when it
    // was published, so it nests.
    let sb = Sandbox::new(
        1,
        r#"if [ -n "$NESTED" ]; then echo "nested ran" >> "$LOG"; exit 0; fi
n=0; while [ ! -f "$LOG.upgraded" ] && [ $n -lt 300 ]; do sleep 0.05; n=$((n+1)); done
NESTED=1 cargo build; echo "nested rc $?" >> "$LOG"
exit 0"#,
    );
    let bin = sb.root.join("upgradable");
    fs::create_dir_all(&bin).unwrap();
    fs::copy(FERRIC, bin.join("ferric")).unwrap();
    std::os::unix::fs::symlink(bin.join("ferric"), bin.join("cargo")).unwrap();
    let mut cmd = sb.command(bin.join("cargo"));
    cmd.arg("build").env(
        "PATH",
        format!(
            "{}:{}:/usr/bin:/bin",
            bin.display(),
            sb.root.join("real").display()
        ),
    );
    let mut run = common::Supervised::spawn(cmd);
    // Ready once the outer build's child and holder are published in its
    // slot record (the identity the nested build verifies).
    assert!(
        wait_until(Duration::from_secs(15), || {
            slots::usage(&sb.pool(Pool::Build)).is_ok_and(|u| {
                u.held
                    .iter()
                    .any(|h| h.entry.as_ref().is_some_and(|e| e.child_pid != 0))
            })
        }),
        "the outer build was never published"
    );
    // The upgrade: a new file renamed over the old one.
    fs::copy(FERRIC, bin.join("ferric.new")).unwrap();
    fs::rename(bin.join("ferric.new"), bin.join("ferric")).unwrap();
    fs::write(format!("{}.upgraded", sb.log().display()), "").unwrap();
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    let lines = sb.log_lines();
    assert!(
        lines.contains(&"nested rc 0".to_owned()) && lines.contains(&"nested ran".to_owned()),
        "{lines:?}"
    );
}

#[test]
fn a_build_waiting_through_an_upgrade_still_starts_its_holder() {
    // A build waits for the only slot; meanwhile the ferric binary it runs
    // is replaced (a new file renamed over it). When the slot frees, the
    // build must still start its holder and run, not exit 70 because its
    // own executable's path now names a deleted file.
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let held = sb.hold_build_slot();
    let bin = sb.root.join("upgradable");
    fs::create_dir_all(&bin).unwrap();
    fs::copy(FERRIC, bin.join("ferric")).unwrap();
    std::os::unix::fs::symlink(bin.join("ferric"), bin.join("cargo")).unwrap();
    let mut cmd = sb.command(bin.join("cargo"));
    cmd.arg("build").env(
        "PATH",
        format!(
            "{}:{}:/usr/bin:/bin",
            bin.display(),
            sb.root.join("real").display()
        ),
    );
    let mut run = common::Supervised::spawn(cmd);
    assert!(wait_until(Duration::from_secs(15), || sb.waiting() == 1));
    fs::copy(FERRIC, bin.join("ferric.new")).unwrap();
    fs::rename(bin.join("ferric.new"), bin.join("ferric")).unwrap();
    drop(held);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(sb.log_lines(), vec!["ran"]);
}

/// Holds slot 0 of the build pool with an older ferric's JSON record (no
/// header, checksum or start time) naming `pid`.
fn hold_slot_with_legacy_record(sb: &Sandbox, pid: u32) -> fs::File {
    let path = sb.pool(Pool::Build).join("slot-0");
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)
        .unwrap();
    file.try_lock().unwrap();
    std::io::Write::write_all(
        &mut &file,
        format!(r#"{{"pid":{pid},"since":0,"cwd":"/","command":"build","pool":"build"}}"#)
            .as_bytes(),
    )
    .unwrap();
    file
}

#[test]
fn an_older_ferrics_slot_makes_builds_wait_unless_it_names_their_ancestor() {
    // During an upgrade from a ferric without the ledger, its build holds
    // the only slot. A new build whose ancestors it doesn't name waits for
    // it (it would exit 70 if the record read as unknown) and then runs.
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let held = hold_slot_with_legacy_record(&sb, 0x7fff_fff0);
    let mut run = sb.cargo(&["build"], &[]);
    assert!(
        wait_until(Duration::from_secs(15), || sb.waiting() == 1),
        "a build didn't wait for an older ferric's slot"
    );
    drop(held);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(sb.log_lines(), vec!["ran"]);
    // One that names an ancestor (the test process) can't be told from the
    // build's own ancestor's slot: the build fails closed.
    let held = hold_slot_with_legacy_record(&sb, std::process::id());
    let mut run = sb.cargo(&["build"], &[]);
    assert_eq!(run.wait(), Some(70));
    assert!(run.stderr().contains("older ferric"));
    drop(held);
}

#[cfg(target_os = "linux")]
#[test]
fn a_holder_whose_executable_cant_be_read_fails_at_publication() {
    // Linux verifies a holder by its executable inode. If that can't be read
    // when the build is published, no nested build could ever verify it:
    // fail then, saying why, instead of recording an identity that never
    // matches.
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let mut run = sb.cargo(&["build"], &[("FERRIC_TEST_FAULT", "holder-exe")]);
    assert_eq!(run.wait(), Some(70));
    assert!(run.stderr().contains("executable can't be read"));
    assert!(sb.log_lines().is_empty());
}

fn clippy_proxy(sb: &Sandbox) {
    let proxy = sb.root.join("real/cargo-clippy");
    fs::hard_link(sb.root.join("real/cargo"), &proxy).unwrap();
    fs::create_dir_all(sb.root.join(".cargo/bin")).unwrap();
    fs::hard_link(proxy, sb.root.join(".cargo/bin/cargo-clippy")).unwrap();
}

#[test]
fn check_slot_rechecks_the_clippy_alias_at_launch() {
    let sb = Sandbox::new(
        3,
        r#"[ "$1" = clippy ] || exit 1
touch "$HOME/start"
while [ ! -e "$HOME/go" ]; do sleep 0.02; done"#,
    );
    clippy_proxy(&sb);
    assert!(sb.enable_check_slot());
    let pool = sb.pool(Pool::Build);
    let point = "space.before-recheck";
    let pause = format!("{point}:{}", sb.root.display());
    let env = [
        ("FERRIC_TEST_PAUSE", pause.as_str()),
        ("CARGO_TARGET_DIR", "target"),
    ];
    let mut run = sb.cargo(&["clippy"], &env);
    let config = sb.root.join(".cargo/config.toml");
    at_pause(&sb.root, point, || {
        assert_eq!(slots::usage(&pool).unwrap().held[0].slot, 3);
        fs::write(config, "[alias]\nclippy='build'").unwrap();
    });
    let start = sb.root.join("start");
    assert!(wait_until(Duration::from_secs(10), || start.exists()));
    let report = slots::usage(&pool).unwrap();
    fs::write(sb.root.join("go"), "").unwrap();
    assert_eq!(run.wait(), Some(0));
    assert_eq!(report.held.len(), 1);
    assert!(report.held[0].slot < 3);
}

#[test]
fn check_slot_probes_waiter_temps_without_removing_them() {
    use std::os::unix::fs::MetadataExt as _;

    for kind in Pool::ALL {
        let sb = Sandbox::new(3, "exit 0");
        let path = sb.pool(kind).join("waiting");
        let waiting = ferric::fsat::Dir::open_last(&path).unwrap();
        let (file, name) = waiting.create_temp().unwrap();
        file.try_lock().unwrap();
        assert!(!sb.enable_check_slot(), "locked temp in {kind:?}");
        file.unlock().unwrap();
        let temp = path.join(&name);
        let inode = file.metadata().unwrap().ino();
        file.set_permissions(fs::Permissions::from_mode(0o000))
            .unwrap();
        assert!(!sb.enable_check_slot(), "unreadable temp");
        file.set_permissions(fs::Permissions::from_mode(0o444))
            .unwrap();
        assert!(!sb.enable_check_slot(), "read-only temp in {kind:?}");
        assert_eq!(temp.symlink_metadata().unwrap().ino(), inode);
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .unwrap();
        let other = sb.root.join("other");
        fs::hard_link(&temp, &other).unwrap();
        assert!(!sb.enable_check_slot(), "hard-linked temp");
        assert_eq!(temp.symlink_metadata().unwrap().ino(), inode);
        assert_eq!(other.symlink_metadata().unwrap().ino(), inode);
        fs::remove_file(other).unwrap();
        let bad = path.join(".tmp.03.0123456789abcdef");
        fs::write(&bad, "").unwrap();
        assert!(!sb.enable_check_slot(), "noncanonical temp");
        fs::remove_file(bad).unwrap();
        let link = path.join(".tmp.3.0123456789abcdef");
        std::os::unix::fs::symlink(&temp, &link).unwrap();
        assert!(!sb.enable_check_slot(), "linked temp");
        fs::remove_file(link).unwrap();
        assert!(sb.enable_check_slot(), "idle temp in {kind:?}");
        assert_eq!(temp.symlink_metadata().unwrap().ino(), inode);
    }
}

#[test]
fn check_slot_refuses_waiter_publication_in_progress() {
    use std::fs::TryLockError::WouldBlock;

    let sb = Sandbox::new(
        1,
        r#"[ "$1" = build ] || exit 1
touch "$HOME/ready"
while [ ! -f "$HOME/go" ]; do sleep 0.02; done"#,
    );
    let mut first = sb.cargo(&["build"], &[]);
    let ready = sb.root.join("ready");
    assert!(wait_until(Duration::from_secs(10), || ready.exists()));
    let pause = format!(
        "waiter.before-ledger:{0},acquire.queued:{0},waiter.created:{0},waiter.before-rename:{0}",
        sb.root.display()
    );
    let mut second = sb.cargo(&["build"], &[("FERRIC_TEST_PAUSE", &pause)]);
    let root = ferric::fsat::Dir::open_last(&sb.pool(Pool::Build)).unwrap();
    let ledger = root
        .open_file("ledger.lock".as_ref(), libc::O_RDWR)
        .unwrap();
    at_pause(&sb.root, "waiter.before-ledger", || {
        ledger.try_lock().unwrap()
    });
    at_pause(&sb.root, "acquire.queued", || ledger.unlock().unwrap());
    let assert_shared = |point: &str| {
        let probe = root
            .open_file("ledger.lock".as_ref(), libc::O_RDWR)
            .unwrap();
        let busy = matches!(probe.try_lock(), Err(WouldBlock));
        assert!(busy, "expected shared ledger at {point}");
        probe.try_lock_shared().unwrap();
        probe.unlock().unwrap();
    };
    let mut refused = [false; 2];
    at_pause(&sb.root, "waiter.created", || {
        fs::write(sb.root.join("go"), "").unwrap();
        assert_eq!(first.wait(), Some(0));
        assert_shared("waiter.created");
        refused[0] = !sb.enable_check_slot();
    });
    at_pause(&sb.root, "waiter.before-rename", || {
        assert_shared("waiter.before-rename");
        refused[1] = !sb.enable_check_slot();
    });
    assert_eq!(second.wait(), Some(0));
    assert_eq!(refused, [true, true], "waiter publication in progress");
    assert_eq!(
        second.stderr().matches("waiting for a build slot").count(),
        1
    );
    assert!(sb.enable_check_slot());
}

#[test]
fn check_slot_uses_the_existing_ledger_only() {
    let sb = Sandbox::new(3, "exit 0");
    let path = sb.pool(Pool::Cold).join("ledger.lock");
    let mut setup = sb
        .command(FERRIC)
        .args(["setup", "--check-slot"])
        .env(
            "FERRIC_TEST_PAUSE",
            format!("enable.before-validation:{}", sb.root.display()),
        )
        .spawn()
        .unwrap();
    at_pause(&sb.root, "enable.before-validation", || {
        let ledger = fs::File::open(&path).unwrap();
        assert!(matches!(
            ledger.try_lock_shared(),
            Err(fs::TryLockError::WouldBlock)
        ));
    });
    assert!(setup.wait().unwrap().success());
    let sb = Sandbox::new(3, "exit 0");
    let path = sb.pool(Pool::Cold).join("ledger.lock");
    let point = "enable.before-ledger";
    let mut setup = sb
        .command(FERRIC)
        .args(["setup", "--check-slot"])
        .env(
            "FERRIC_TEST_PAUSE",
            format!("{point}:{}", sb.root.display()),
        )
        .spawn()
        .unwrap();
    at_pause(&sb.root, point, || fs::remove_file(&path).unwrap());
    assert!(!setup.wait().unwrap().success(), "missing ledger");
    assert!(!path.try_exists().unwrap(), "ledger must remain absent");
    assert_eq!(slots::capacity(&sb.pool(Pool::Build)).unwrap(), 3);
}

#[test]
fn check_slot_bounds_preflight_without_root_cleanup() {
    let sb = Sandbox::new(3, "exit 0");
    let cold = sb.pool(Pool::Cold);
    let (_, name) = ferric::fsat::Dir::open_last(&cold)
        .unwrap()
        .create_temp()
        .unwrap();
    let earlier = cold.join(name);
    let build = sb.pool(Pool::Build);
    let root = ferric::fsat::Dir::open_last(&build).unwrap();
    let owner = fs::read(build.join("ledger.owner")).unwrap();
    let (_, sentinel) = root.create_temp().unwrap();
    let (_, spare) = root.create_temp().unwrap();
    for index in root.names().unwrap().len()..2048 {
        fs::write(build.join(format!(".tmp.1.{index:016x}")), "").unwrap();
    }
    let (_, extra) = root.create_temp().unwrap();
    assert!(!sb.enable_check_slot(), "root overflow");
    assert!(earlier.is_file(), "cold temp lost on build refusal");
    assert!(build.join(&sentinel).exists());
    assert_eq!(fs::read(build.join("ledger.owner")).unwrap(), owner);
    root.unlink(&extra).unwrap();
    assert!(!sb.enable_check_slot(), "no room for slot 3");
    assert!(!build.join("slot-3").try_exists().unwrap());
    assert_eq!(fs::read(build.join("format")).unwrap(), b"2");
    assert_eq!(fs::read(build.join("high_water")).unwrap(), b"3");
    assert_eq!(fs::read(build.join("capacity")).unwrap(), b"3");
    assert_eq!(fs::read(build.join("ledger.owner")).unwrap(), owner);
    assert!(build.join(&sentinel).is_file());
    root.unlink(&spare).unwrap();
    root.write_atomic("capacity".as_ref(), format!("{:64}", 3).as_bytes(), false)
        .unwrap();
    assert!(!sb.enable_check_slot(), "oversized capacity");
    root.write_atomic("capacity".as_ref(), b"3", false).unwrap();
    assert!(build.join(&sentinel).exists());
    assert!(sb.enable_check_slot(), "one free entry");
    assert_eq!(root.names().unwrap().len(), 2048);
    assert!(sb.enable_check_slot(), "repeat at the root limit");
    assert_eq!(root.names().unwrap().len(), 2048);
    let report = slots::read_only(&build);
    assert_eq!(report.state, ferric::lease::ProbeState::Free);
    assert_eq!((report.capacity, report.check_slot), (Some(4), Some(3)));
    assert!(earlier.is_file());
    assert!(build.join(sentinel).is_file());
}

#[test]
fn check_slot_counts_only_missing_build_slots() {
    let sb = Sandbox::new(1, "exit 0");
    let build = sb.pool(Pool::Build);
    let root = ferric::fsat::Dir::open_last(&build).unwrap();
    let (_, spare) = root.create_temp().unwrap();
    for index in root.names().unwrap().len()..2046 {
        fs::write(build.join(format!(".tmp.1.{index:016x}")), "").unwrap();
    }
    assert!(!sb.enable_check_slot(), "three slots need three entries");
    assert_eq!(root.names().unwrap().len(), 2046);
    root.write_atomic("slot-3".as_ref(), b"", false).unwrap();
    assert!(!sb.enable_check_slot(), "two slots need two entries");
    root.unlink(&spare).unwrap();
    assert!(sb.enable_check_slot(), "slot 3 already exists");
    assert_eq!(root.names().unwrap().len(), 2048);
    assert_eq!(
        slots::read_only(&build).state,
        ferric::lease::ProbeState::Free
    );
}

#[test]
fn check_slot_bounds_each_queue_and_the_claim_directory() {
    let sb = Sandbox::new(3, "exit 0");
    let space = sb.home().slots_dir().join("space");
    let waiter = slots::wait_record(&space, &slots::Entry::current("space", "check")).unwrap();
    assert!(!sb.enable_check_slot(), "published space waiter");
    drop(waiter);
    let build = sb.pool(Pool::Build);
    for path in [
        space.join("waiting"),
        build.join("waiting"),
        build.join("nest"),
    ] {
        let (_, sentinel) = ferric::fsat::Dir::open_last(&build)
            .unwrap()
            .create_temp()
            .unwrap();
        let dir = ferric::fsat::Dir::open_last(&path).unwrap();
        let name = |index| {
            if path.ends_with("nest") {
                format!("0-1-{index}")
            } else {
                format!("{index}")
            }
        };
        for index in 1..=2049 {
            fs::write(path.join(name(index)), "").unwrap();
        }
        assert!(!sb.enable_check_slot(), "queue overflow: {path:?}");
        assert!(build.join(&sentinel).exists());
        dir.unlink(name(2049).as_ref()).unwrap();
        assert!(sb.enable_check_slot(), "exact queue limit: {path:?}");
    }
    assert!(!space.join("ledger.lock").exists());
}

#[test]
fn check_slot_bounds_config_across_directories_and_follows_dotfiles() {
    let sb = Sandbox::new(3, "exit 0");
    let cwd = sb.root.join("ws");
    let local = cwd.join(".cargo");
    let home = sb.root.join("dotfiles");
    fs::create_dir(&local).unwrap();
    fs::create_dir(&home).unwrap();
    let env = [("CARGO_HOME".into(), home.clone().into_os_string())];
    let compiler = || ferric::seed::cargo_rustc(&cwd, &env);
    let config = "[build]\nrustc='proxy'\n";
    fs::write(sb.root.join("config"), config).unwrap();
    std::os::unix::fs::symlink("../config", home.join("config.toml")).unwrap();
    let remaining = (1 << 20) - config.len();
    fs::write(local.join("config.toml"), "invalid").unwrap();
    fs::write(local.join("config"), " ".repeat(remaining)).unwrap();
    assert_eq!(compiler(), Some("proxy".into()));
    fs::write(local.join("config"), " ".repeat(remaining + 1)).unwrap();
    assert_eq!(compiler(), None, "combined config limit");
    fs::rename(&local, cwd.join("saved")).unwrap();
    fs::write(&local, "").unwrap();
    assert_eq!(compiler(), None, "invalid config parent");
}

#[test]
fn check_slot_rejects_config_growth_and_includes() {
    for grow in [false, true] {
        let sb = Sandbox::new(3, "exit 0");
        assert!(sb.enable_check_slot());
        let dir = sb.root.join("ws/.cargo");
        fs::create_dir(&dir).unwrap();
        let config = dir.join("config.toml");
        let text = if grow { "" } else { "include = ['extra.toml']" };
        fs::write(&config, text).unwrap();
        fs::write(dir.join("extra.toml"), "").unwrap();
        let point = "space.before-recheck";
        let pause = format!("config.before-read:{0},{point}:{0}", sb.root.display());
        let mut check = sb.cargo(
            &["check"],
            &[
                ("FERRIC_TEST_PAUSE", &pause),
                ("CARGO_TARGET_DIR", "target"),
            ],
        );
        at_pause(&sb.root, "config.before-read", || {
            if grow {
                fs::write(config, " ".repeat((1 << 20) + 1)).unwrap();
            }
        });
        at_pause(&sb.root, point, || {
            let report = slots::usage(&sb.pool(Pool::Build)).unwrap();
            assert!(report.held[0].slot < 3, "config must use a general slot");
        });
        assert_eq!(check.wait(), Some(0));
    }
}

#[test]
fn check_slot_releases_the_lease_when_config_becomes_a_fifo() {
    use std::os::unix::fs::OpenOptionsExt as _;

    let sb = Sandbox::new(
        3,
        r#"case "$1" in
build) echo build >> "$LOG"
    while [ ! -e "$HOME/go" ]; do sleep 0.02; done ;;
check) echo check >> "$LOG" ;;
*) exit 1 ;;
esac"#,
    );
    assert!(sb.enable_check_slot());
    let mut builds = Vec::new();
    for _ in 0..3 {
        let mut cmd = sb.command(sb.home().shim_path());
        cmd.current_dir(&sb.root).arg("build");
        builds.push(common::Supervised::spawn(cmd));
    }
    assert!(wait_until(Duration::from_secs(10), || sb.log_lines().len() == 3));
    fs::create_dir(sb.root.join("ws/.git")).unwrap();
    let id = ferric::target::target_id(&sb.root.join("ws/target"));
    let point = "space.before-recheck";
    let pause = format!("{point}:{0},acquire.queued:{0}", sb.root.display());
    let env = [
        ("FERRIC_TEST_PAUSE", pause.as_str()),
        ("CARGO_TARGET_DIR", "target"),
    ];
    let mut check = sb.cargo(&["check"], &env);
    let config = sb.root.join(".cargo/config");
    fs::create_dir_all(config.parent().unwrap()).unwrap();
    at_pause(&sb.root, point, || {
        assert!(
            ferric::lease::try_exclusive(&sb.home(), &id)
                .unwrap()
                .is_none()
        );
        assert!(
            std::process::Command::new("mkfifo")
                .arg(&config)
                .status()
                .unwrap()
                .success()
        );
    });
    let reached = sb.root.join("acquire.queued.reached");
    let queued = wait_until(Duration::from_secs(8), || {
        reached.exists() || check.exited().is_some()
    }) && reached.exists();
    if !queued {
        let pipe = sb.root.join("blocked-config");
        fs::rename(&config, &pipe).unwrap();
        let mut rescue = fs::File::options();
        rescue.read(true).write(true).custom_flags(libc::O_NONBLOCK);
        drop(rescue.open(pipe).unwrap());
    }
    let free = ferric::lease::try_exclusive(&sb.home(), &id)
        .unwrap()
        .is_some();
    let report = slots::read_only(&sb.pool(Pool::Build));
    fs::write(sb.root.join("acquire.queued.go"), "").unwrap();
    fs::write(sb.root.join("go"), "").unwrap();
    for build in &mut builds {
        assert_eq!(build.wait(), Some(0));
    }
    assert_eq!(check.wait(), Some(0), "{}", check.stderr());
    assert!(queued, "FIFO must send the check to the general queue");
    assert!(free);
    assert_eq!(report.slots[3].state, ferric::lease::ProbeState::Free);
    assert_eq!(sb.log_lines(), ["build", "build", "build", "check"]);
}

#[test]
fn check_slot_probes_retained_files_on_enable() {
    let sb = Sandbox::new(4, "exit 0");
    let pool = sb.pool(Pool::Build);
    slots::ensure_pool(&pool, 3).unwrap();
    assert_eq!(
        slots::read_only(&pool).state,
        ferric::lease::ProbeState::Unknown
    );
    let dir = ferric::fsat::Dir::open_last(&pool).unwrap();
    let surplus = dir.open_file("slot-3".as_ref(), libc::O_RDWR).unwrap();
    surplus.try_lock().unwrap();
    assert!(!sb.enable_check_slot());
    assert_eq!(slots::usage(&pool).unwrap().check_slot, None);
    surplus.unlock().unwrap();
    assert!(sb.enable_check_slot(), "idle surplus slot");
    assert_eq!(slots::capacity(&pool).unwrap(), 4);
}

#[test]
fn check_slot_probes_active_and_surplus_cold_and_seed_slots() {
    for kind in [Pool::Cold, Pool::Seed] {
        let sb = Sandbox::new(3, "exit 0");
        let pool = sb.pool(kind);
        slots::ensure_pool(&pool, 2).unwrap();
        slots::ensure_pool(&pool, 1).unwrap();
        let dir = ferric::fsat::Dir::open_last(&pool).unwrap();
        let build = sb.pool(Pool::Build);
        for name in ["slot-0", "slot-1"] {
            let file = dir.open_file(name.as_ref(), libc::O_RDWR).unwrap();
            file.try_lock().unwrap();
            assert!(!sb.enable_check_slot(), "{kind:?} holds {name}");
            assert_eq!(slots::usage(&build).unwrap().check_slot, None);
            file.unlock().unwrap();
        }
        assert!(sb.enable_check_slot(), "idle {kind:?} surplus slot");
        assert_eq!(slots::usage(&build).unwrap().check_slot, Some(3));
        assert_eq!(slots::capacity(&pool).unwrap(), 1);
        assert_eq!(
            slots::read_only(&pool).state,
            ferric::lease::ProbeState::Unknown
        );
    }
}

#[test]
fn check_slot_resumes_with_the_marker_and_three_slots() {
    let sb = Sandbox::new(3, "exit 0");
    let pool = sb.pool(Pool::Build);
    let dir = ferric::fsat::Dir::open_last(&pool).unwrap();
    dir.write_atomic("format".as_ref(), b"3", true).unwrap();
    assert!(sb.enable_check_slot(), "idle pool with the check marker");
    let report = slots::read_only(&pool);
    assert_eq!((report.capacity, report.check_slot), (Some(4), Some(3)));
    assert_eq!(report.state, ferric::lease::ProbeState::Free);
}

#[test]
fn check_slot_separates_work_and_drains_on_shrink() {
    let sb = Sandbox::new(
        4,
        r#"case " $* " in *" metadata "*) exit 1 ;; esac
[ -n "$FAST" ] && exit 0
gate=${GATE:-$1}
echo "$gate" >> "$LOG"
if [ "$1" = clippy ]; then
    while [ ! -e "$HOME/shrunk" ]; do sleep 0.02; done
    FAST=1 cargo build; echo "child $?" >> "$LOG"
fi
while [ ! -e "$HOME/$gate.go" ]; do sleep 0.02; done"#,
    );
    let pool = sb.pool(Pool::Build);
    let general = (0..4).map(|_| sb.hold_build_slot()).collect::<Vec<_>>();
    assert!(!sb.enable_check_slot());
    assert_eq!(slots::usage(&pool).unwrap().check_slot, None);
    drop(general);
    assert!(sb.enable_check_slot());
    clippy_proxy(&sb);
    let mut builds = (0..2)
        .map(|_| sb.cargo(&["build"], &[]))
        .collect::<Vec<_>>();
    builds.push(sb.cargo(&["build"], &[("GATE", "first")]));
    assert!(wait_until(Duration::from_secs(10), || sb.log_lines().len() == 3));
    let pause = format!("acquire.queued:{}", sb.root.display());
    builds.push(sb.cargo(&["build"], &[("FERRIC_TEST_PAUSE", &pause), ("FAST", "1")]));
    let seen = |name: &str| sb.log_lines().iter().any(|line| line == name);
    at_pause(&sb.root, "acquire.queued", || {
        builds.push(sb.cargo(&["test", "--no-run"], &[("FAST", "1")]));
        builds.push(sb.cargo(&["check", "--tests"], &[("FAST", "1")]));
        builds.push(sb.cargo(
            &["clippy"],
            &[("CARGO_ALIAS_CLIPPY", "build"), ("FAST", "1")],
        ));
        assert!(wait_until(Duration::from_secs(10), || sb.waiting() == 4));
        for args in [&["check", "--lib"][..], &["clippy", "--", "-D", "warnings"]] {
            let mut run = sb.cargo(args, &[]);
            assert!(wait_until(Duration::from_secs(10), || seen(args[0])));
            let report = slots::read_only(&pool);
            assert_eq!(report.check_slot, Some(3));
            assert_eq!(report.slots[3].record.as_ref().unwrap().command, args[0]);
            if args[0] == "clippy" {
                let point = "resize.between-highwater-and-capacity";
                let mut resize = sb
                    .command(FERRIC)
                    .args(["slots", "--resize", "build", "3"])
                    .env(
                        "FERRIC_TEST_PAUSE",
                        format!("{point}:{}", sb.root.display()),
                    )
                    .spawn()
                    .unwrap();
                at_pause(&sb.root, point, || {
                    assert_eq!(slots::capacity(&pool).unwrap(), 4)
                });
                assert!(resize.wait().unwrap().success());
                assert!(slots::read_only(&pool).slots[3].draining);
                fs::write(sb.root.join("shrunk"), "").unwrap();
                assert!(wait_until(Duration::from_secs(10), || seen("child 70")));
                builds.push(sb.cargo(&["check"], &[("GATE", "fallback")]));
                assert!(wait_until(Duration::from_secs(10), || sb.waiting() == 5));
                fs::write(sb.root.join("first.go"), "").unwrap();
                assert!(wait_until(Duration::from_secs(10), || seen("fallback")));
                let usage = slots::usage(&pool).unwrap();
                assert!(usage.held[..3].iter().any(|held| {
                    held.slot < 3 && held.entry.as_ref().unwrap().command == "check"
                }));
                assert!(usage.held[3].draining);
            }
            fs::write(sb.root.join(format!("{}.go", args[0])), "").unwrap();
            assert_eq!(run.wait(), Some(0), "{}", run.stderr());
        }
    });
    for name in ["fallback.go", "build.go"] {
        fs::write(sb.root.join(name), "").unwrap();
    }
    for mut run in builds {
        assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    }
}

#[test]
fn check_slot_claim_outlives_its_lender() {
    let sb = Sandbox::new(
        3,
        r#"case " $* " in *" metadata "*) exit 1 ;; esac
case "$ROLE" in
outer) ROLE=heavy cargo build; echo "direct $?" >> "$LOG"
       ROLE=child cargo check &
       while [ ! -e "$HOME/start" ]; do sleep 0.02; done ;;
child) touch "$HOME/start"
       while [ ! -e "$HOME/go" ]; do sleep 0.02; done
       ROLE=heavy cargo build; echo "heavy $?" >> "$LOG" ;;
parent) ROLE=nested cargo check ;;
*) echo "$ROLE" >> "$LOG" ;;
esac"#,
    );
    let pool = sb.pool(Pool::Build);
    assert!(sb.enable_check_slot());
    let point = "claim.before-rename";
    let pause = format!("{point}:{}", sb.root.display());
    let mut outer = sb.cargo(
        &["check"],
        &[("ROLE", "outer"), ("FERRIC_TEST_PAUSE", &pause)],
    );
    at_pause(&sb.root, point, || assert!(!sb.root.join("start").exists()));
    assert_eq!(outer.wait(), Some(0));
    let report = slots::usage(&pool).unwrap();
    assert!(report.held.is_empty());
    assert_eq!(report.claims[0].0, 3);
    let mut other = sb.cargo(&["check"], &[("ROLE", "other")]);
    assert!(wait_until(Duration::from_secs(10), || sb.waiting() == 1));
    let mut parent = sb.cargo(&["build"], &[("ROLE", "parent")]);
    assert_eq!(parent.wait(), Some(0));
    assert_eq!(sb.log_lines(), ["direct 70", "nested"]);
    fs::write(sb.root.join("go"), "").unwrap();
    assert_eq!(other.wait(), Some(0));
    assert_eq!(sb.log_lines(), ["direct 70", "nested", "heavy 70", "other"]);
    let point = "nest.before-decide";
    let pause = format!("{point}:{}", sb.root.display());
    let mut check = sb.cargo(&["check"], &[("FERRIC_TEST_PAUSE", &pause)]);
    let mut torn = None;
    at_pause(&sb.root, point, || torn = Some(hold_slot_torn(&sb, 3)));
    assert_eq!(check.wait(), Some(70));
    assert!(check.stderr().contains("can't tell"));
    drop(torn);
}

#[test]
fn a_pool_from_a_newer_ferric_is_refused_not_misread() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let pool = sb.pool(Pool::Build);
    fs::write(pool.join("format"), "4\n").unwrap();
    let mut run = sb.cargo(&["build"], &[]);
    assert_eq!(run.wait(), Some(70));
    assert!(run.stderr().contains("newer ferric"));
    assert!(
        sb.log_lines().is_empty(),
        "a build ran in a newer ferric's pool"
    );
    let resize = sb
        .command(FERRIC)
        .args(["slots", "--resize", "build", "2"])
        .output()
        .unwrap();
    assert!(!resize.status.success());
    assert_eq!(fs::read_to_string(pool.join("format")).unwrap(), "4\n");
}

#[test]
fn a_waiter_never_takes_a_slot_a_shrink_just_drained() {
    // Both slots of a capacity-2 pool are held and a build waits. A resize
    // takes the ledger; the waiter's next attempt queues behind it; slot 1
    // is freed; the resize finishes. Then slot 1 only drains: the waiter
    // must see the new capacity, not the one from before it queued.
    for (target, expect_refusal) in [("1", false), ("0", true)] {
        let sb = Sandbox::new(2, r#"echo ran >> "$LOG""#);
        let pool = sb.pool(Pool::Build);
        let a = slots::try_acquire(&pool, &slots::Entry::default())
            .unwrap()
            .unwrap();
        let b = slots::try_acquire(&pool, &slots::Entry::default())
            .unwrap()
            .unwrap();
        let (zero, one) = if a.0 == 0 { (a.1, b.1) } else { (b.1, a.1) };
        let trace = sb.root.join("trace");
        let mut waiter = sb.cargo(
            &["build"],
            &[("FERRIC_TEST_TRACE", trace.to_str().unwrap())],
        );
        assert!(wait_until(Duration::from_secs(15), || sb.waiting() == 1));
        let pauses = sb.root.join("pauses");
        fs::create_dir_all(&pauses).unwrap();
        let mut resize = sb.command(FERRIC);
        resize.args(["slots", "--resize", "build", target]).env(
            "FERRIC_TEST_PAUSE",
            format!("resize.between-highwater-and-capacity:{}", pauses.display()),
        );
        let mut resize = resize.spawn().unwrap();
        // The waiter is queued behind the resize when its latest ledger
        // event is an exclusive `ledger.waiting` (the resize holds the
        // ledger, so it can't have been acquired since). Counting new
        // `waiting` lines from when the pause was seen would miss an attempt
        // that queued between the resize taking the ledger and that moment.
        let queued = |trace: &std::path::Path| {
            fs::read_to_string(trace)
                .unwrap_or_default()
                .lines()
                .rfind(|l| l.contains(" ledger."))
                .is_some_and(|l| l.ends_with(" ledger.waiting"))
        };
        at_pause(&pauses, "resize.between-highwater-and-capacity", || {
            // The waiter's next attempt queues behind the resize.
            assert!(wait_until(Duration::from_secs(5), || queued(&trace)));
            drop(one);
        });
        assert!(resize.wait().unwrap().success());
        if expect_refusal {
            assert_eq!(
                waiter.wait(),
                Some(70),
                "a waiter admitted into a pool resized to 0"
            );
        } else {
            std::thread::sleep(Duration::from_millis(800));
            assert!(
                sb.log_lines().is_empty(),
                "a waiter took a slot the shrink had just drained"
            );
            drop(zero);
            assert_eq!(waiter.wait(), Some(0));
            continue;
        }
        drop(zero);
    }
}

#[test]
fn pool_reports_read_capacity_inside_their_snapshot() {
    // Both slots of a capacity-2 pool are held. A shrink to 1 pauses holding
    // the ledger, between its high-water and capacity writes; a report
    // started meanwhile waits for the ledger, then must classify slot 1 as
    // draining against the new capacity, never against the one from before
    // it waited.
    let sb = Sandbox::new(2, r#"echo ran >> "$LOG""#);
    let pool = sb.pool(Pool::Build);
    let _a = slots::try_acquire(&pool, &slots::Entry::default())
        .unwrap()
        .unwrap();
    let _b = slots::try_acquire(&pool, &slots::Entry::default())
        .unwrap()
        .unwrap();
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let mut resize = sb.command(FERRIC);
    resize.args(["slots", "--resize", "build", "1"]).env(
        "FERRIC_TEST_PAUSE",
        format!("resize.between-highwater-and-capacity:{}", pauses.display()),
    );
    let resize = resize.spawn().unwrap();
    let trace = sb.root.join("report-trace");
    let mut report = None;
    at_pause(&pauses, "resize.between-highwater-and-capacity", || {
        let mut cmd = sb.command(FERRIC);
        cmd.args(["slots", "--json"])
            .env("FERRIC_TEST_TRACE", &trace)
            .stdout(std::process::Stdio::piped());
        report = Some(cmd.spawn().unwrap());
        // The report is blocked on the build pool's ledger, which the resize
        // holds. It reads the pools in order (cold, seed, build), and trace
        // lines don't name the pool: so both earlier pools' shared ledgers
        // were taken, and its latest ledger event is a shared wait.
        assert!(
            wait_until(Duration::from_secs(10), || {
                let text = fs::read_to_string(&trace).unwrap_or_default();
                let earlier = text
                    .lines()
                    .filter(|l| l.ends_with(" ledger.acquired-shared"))
                    .count();
                earlier >= 2
                    && text
                        .lines()
                        .rfind(|l| l.contains(" ledger."))
                        .is_some_and(|l| l.ends_with(" ledger.waiting-shared"))
            }),
            "the report never waited for the resize's ledger"
        );
    });
    let resized = resize.wait_with_output().unwrap();
    assert!(
        resized.status.success(),
        "the resize failed: {:?} {}",
        resized.status,
        String::from_utf8_lossy(&resized.stderr)
    );
    let output = report.unwrap().wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "the report failed: {:?} {}",
        output.status,
        String::from_utf8_lossy(&output.stderr)
    );
    let usages: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let build = usages
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["pool"] == "build")
        .unwrap();
    assert_eq!(
        build["capacity"], 1,
        "a report used the capacity from before the resize"
    );
    assert!(
        build["held"]
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["slot"] == 1 && h["draining"] == true),
        "{build}"
    );
}

#[test]
fn an_oversized_subcommand_neither_wedges_the_ledger_nor_blocks_others() {
    // A 5,000-character subcommand: its record is clamped to fit, the
    // ledger is released, and the next build runs.
    let sb = Sandbox::new(1, r#"echo "ran ${#1}" >> "$LOG""#);
    let long = "x".repeat(5000);
    let mut run = sb.cargo(&[long.as_str()], &[]);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    let mut next = sb.cargo(&["build"], &[("FERRIC_TEST_LEDGER_WAIT_MS", "2000")]);
    assert_eq!(next.wait(), Some(0), "{}", next.stderr());
    assert_eq!(sb.log_lines(), vec!["ran 5000", "ran 5"]);
}

#[test]
fn the_metadata_probe_is_a_counted_hop() {
    // In a git checkout, the shim probes `cargo metadata` before admission.
    // A real cargo that re-enters ferric must be refused at the first probe
    // (the probe runs at the maximum depth), not fan out into probe chains,
    // and the probe must get the build's scrubbed environment.
    let sb = Sandbox::new(
        1,
        r#"if [ "$1" = metadata ]; then echo "probe depth=$FERRIC_SHIM_DEPTH kache=${KACHE_FOO:-none}" >> "$LOG"; exec "$SHIM" "$@"; fi
echo built >> "$LOG""#,
    );
    fs::create_dir_all(sb.root.join("ws/.git")).unwrap();
    let shim = sb.root.join("home/bin/cargo");
    let mut run = sb.cargo(
        &["build"],
        &[("SHIM", shim.to_str().unwrap()), ("KACHE_FOO", "inherited")],
    );
    let code = run.wait();
    let lines = sb.log_lines();
    let probes: Vec<&String> = lines.iter().filter(|l| l.starts_with("probe")).collect();
    assert!(
        probes.len() <= 2,
        "the metadata probe fanned out: {lines:?} (exit {code:?})"
    );
    assert!(
        probes
            .iter()
            .all(|p| p.contains("depth=8") && p.contains("kache=none")),
        "the probe didn't run as a counted, scrubbed hop: {probes:?}"
    );
    assert!(run.max_live < MAX_PROCS);
}
