//! The scan monitor's committed tests (design decisions):
//! - its stream is `/usr/bin/log` with fixed arguments, which keeps the
//!   rule that ferric makes no system change (it only reads
//!   syspolicyd's log);
//! - when its state may decide a kill (the evidence and trust rules): the
//!   dyld watchdog's kill decision is a critical contract, and it reads
//!   them. Any doubt means wait, never kill.
//!
//! Its other tests are scratch, as the phase plan says.

use std::time::{Duration, Instant};

use ferric::scanmon::{
    Doubt, Holder, Monitor, OPEN_MAX, SCHEMA, STATE_FRESH_MS, State, TAINT_WINDOW_MS,
    UNMATCHED_MAX, check_trust,
};

/// A monitor generation started long enough before `t0` that its own
/// start window is over.
fn started_before(generation: &str, t0: Instant) -> Monitor {
    Monitor::with_generation_at(
        generation,
        t0.checked_sub(Duration::from_millis(TAINT_WINDOW_MS + 1))
            .unwrap(),
    )
}

/// A whole scan (its queue and its finish line) seen at `at`.
fn whole_scan(m: &mut Monitor, hash: &str, at: Instant) {
    m.feed_at(&line("queueing up scan", hash), BASE_MS, at);
    m.feed_at(&line("scan finished", hash), BASE_MS, at);
}

#[test]
fn the_stream_is_log_stream_with_fixed_arguments() {
    assert!(
        std::env::var_os("FERRIC_TEST_SCANMON_STREAM").is_none(),
        "the debug stream override is set in the test environment"
    );
    let command = ferric::scanmon::stream_command();
    assert_eq!(command.get_program(), "/usr/bin/log");
    let args: Vec<&std::ffi::OsStr> = command.get_args().collect();
    assert_eq!(
        args,
        [
            "stream",
            "--style",
            "ndjson",
            "--info",
            "--predicate",
            "process == \"syspolicyd\" AND subsystem == \"com.apple.syspolicy.exec\"",
        ]
    );
    assert_eq!(
        command.get_envs().count(),
        0,
        "the stream gets no extra environment"
    );
}

const BASE_MS: u64 = 1_800_000_000_000;

fn line(message: &str, hash: &str) -> String {
    serde_json::json!({
        "eventType": "logEvent",
        "timestamp": "2027-01-15 08:00:00.000+0000",
        "eventMessage": format!("{message} (path: {hash})"),
        "processID": 505,
    })
    .to_string()
}

/// A monitor whose stream is up, with one tracked line seen (the parser
/// matches) and no open scan.
fn warm(t0: Instant) -> Monitor {
    let mut m = started_before("g1", t0);
    m.set_stream_up(true, BASE_MS);
    m.feed_at(&line("scan returning quickly", "aa"), BASE_MS, t0);
    m
}

fn reasons(state: &State) -> Vec<String> {
    state.evidence.reasons.clone()
}

#[test]
fn a_warm_monitor_with_a_queue_has_usable_evidence() {
    let t0 = Instant::now();
    let mut m = warm(t0);
    m.feed_at(&line("queueing up scan", "bb"), BASE_MS, t0);
    let state = m.state_at(BASE_MS + 11_000, t0 + Duration::from_secs(11));
    assert!(state.evidence.usable, "{:?}", reasons(&state));
    assert_eq!(state.queue_depth, 1);
    assert_eq!(state.oldest_queued_age_ms, 11_000);
    assert_eq!(state.generation, "g1");
    assert_eq!(state.schema, 3);
}

#[test]
fn a_loss_notice_makes_open_scans_uncertain_and_the_evidence_unusable() {
    let t0 = Instant::now();
    let mut m = warm(t0);
    m.feed_at(&line("queueing up scan", "bb"), BASE_MS, t0);
    let loss = serde_json::json!({"eventType": "lossEvent", "count": 3}).to_string();
    m.feed_at(&loss, BASE_MS + 1_000, t0 + Duration::from_secs(1));
    let state = m.state_at(BASE_MS + 2_000, t0 + Duration::from_secs(2));
    assert!(!state.evidence.usable);
    assert_eq!(state.evidence.uncertain_scans, 1);
    assert!(state.pending[0].uncertain);
    assert!(
        reasons(&state).contains(&"loss".to_owned()),
        "{:?}",
        reasons(&state)
    );
    // The window passes, but the uncertain scan is still open, and no
    // whole scan was seen since the loss: still no.
    let later = t0 + Duration::from_millis(1_000 + TAINT_WINDOW_MS + 1);
    let state = m.state_at(BASE_MS + 1_000 + TAINT_WINDOW_MS + 1, later);
    assert!(!state.evidence.usable);
    assert_eq!(reasons(&state), vec!["uncertain-scans", "unconfirmed-loss"]);
    // It finishes: its queue line came before the loss, so it confirms
    // nothing.
    m.feed_at(&line("scan finished", "bb"), BASE_MS, later);
    let state = m.state_at(BASE_MS + 1_000 + TAINT_WINDOW_MS + 3, later);
    assert_eq!(reasons(&state), vec!["unconfirmed-loss"]);
    // A whole scan after the loss: usable again.
    whole_scan(&mut m, "cc", later);
    let state = m.state_at(BASE_MS + 1_000 + TAINT_WINDOW_MS + 4, later);
    assert!(state.evidence.usable, "{:?}", reasons(&state));
}

#[test]
fn a_loss_with_nothing_open_ends_only_with_a_whole_scan_after_the_window() {
    // The lost lines may have been a queue line: "nothing pending" isn't
    // known by a timeout alone. It takes the window and a whole scan seen
    // after the loss.
    let t0 = Instant::now();
    let mut m = warm(t0);
    let loss = serde_json::json!({"eventType": "lossEvent"}).to_string();
    m.feed_at(&loss, BASE_MS, t0);
    let state = m.state_at(BASE_MS + 1_000, t0 + Duration::from_secs(1));
    assert!(!state.evidence.usable);
    assert_eq!(state.queue_depth, 0);
    // A whole scan inside the window: confirmed, but the window lasts.
    whole_scan(&mut m, "cc", t0 + Duration::from_secs(2));
    let state = m.state_at(BASE_MS + 3_000, t0 + Duration::from_secs(3));
    assert_eq!(reasons(&state), vec!["loss"]);
    let after = t0 + Duration::from_millis(TAINT_WINDOW_MS + 1);
    let state = m.state_at(BASE_MS + TAINT_WINDOW_MS + 1, after);
    assert!(state.evidence.usable, "{:?}", reasons(&state));
}

#[test]
fn loss_uncertainty_does_not_end_by_timeout_or_expiry_alone() {
    // A scan open at the loss expires after 10 minutes, the window passed
    // long ago: still no evidence until a whole scan is seen.
    let t0 = Instant::now();
    let mut m = warm(t0);
    m.feed_at(&line("queueing up scan", "bb"), BASE_MS, t0);
    let loss = serde_json::json!({"eventType": "lossEvent"}).to_string();
    m.feed_at(&loss, BASE_MS, t0);
    let late = t0 + Duration::from_secs(700);
    let state = m.state_at(BASE_MS + 700_000, late);
    assert_eq!(state.queue_depth, 0, "the scan didn't expire");
    assert_eq!(reasons(&state), vec!["unconfirmed-loss"]);
    whole_scan(&mut m, "cc", late);
    assert!(m.state_at(BASE_MS + 700_001, late).evidence.usable);
}

#[test]
fn a_new_generation_is_no_evidence_for_the_window() {
    let t0 = Instant::now();
    let mut m = Monitor::with_generation_at("g2", t0);
    m.set_stream_up(true, BASE_MS);
    m.feed_at(&line("scan returning quickly", "aa"), BASE_MS, t0);
    let state = m.state_at(BASE_MS + 1_000, t0 + Duration::from_secs(1));
    assert_eq!(reasons(&state), vec!["monitor-start"]);
    let after = t0 + Duration::from_millis(TAINT_WINDOW_MS + 1);
    assert!(
        m.state_at(BASE_MS + TAINT_WINDOW_MS + 1, after)
            .evidence
            .usable
    );
}

#[test]
fn a_state_of_another_schema_is_never_trusted() {
    // The pid of a real child (never a made-up one), reaped at once:
    // `check_trust` only reads the record, and nothing here signals it.
    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .spawn()
        .unwrap();
    let holder = Holder {
        pid: i32::try_from(child.id()).unwrap(),
        start: 1,
        generation: "g1".to_owned(),
    };
    child.wait().unwrap();
    let mut state = trusted_state("g1", BASE_MS, true);
    assert_eq!(
        check_trust(Some(&state), Some(&holder), BASE_MS + 1_000),
        Ok(())
    );
    state.schema = SCHEMA - 1;
    assert_eq!(
        check_trust(Some(&state), Some(&holder), BASE_MS + 1_000),
        Err(Doubt::Schema(SCHEMA - 1))
    );
    state.schema = SCHEMA + 1;
    assert_eq!(
        check_trust(Some(&state), Some(&holder), BASE_MS + 1_000),
        Err(Doubt::Schema(SCHEMA + 1))
    );
}

#[test]
fn lines_that_cant_be_read_make_the_evidence_unusable() {
    let t0 = Instant::now();
    for (what, feed) in [
        (
            "not json",
            Box::new(|m: &mut Monitor| {
                m.feed_at("{not json", BASE_MS, t0);
            }) as Box<dyn Fn(&mut Monitor)>,
        ),
        (
            "no message",
            Box::new(|m: &mut Monitor| {
                m.feed_at(
                    &serde_json::json!({"eventType": "logEvent"}).to_string(),
                    BASE_MS,
                    t0,
                );
            }),
        ),
        (
            "a finish with no path hash",
            Box::new(|m: &mut Monitor| {
                m.feed_at(&serde_json::json!({"eventType": "logEvent", "eventMessage": "scan finished (path: zz)", "processID": 505}).to_string(), BASE_MS, t0);
            }),
        ),
        (
            "a line over 64 KiB",
            Box::new(|m: &mut Monitor| m.long_line(t0)),
        ),
    ] {
        let mut m = warm(t0);
        m.feed_at(&line("queueing up scan", "bb"), BASE_MS, t0);
        feed(&mut m);
        let state = m.state_at(BASE_MS + 11_000, t0 + Duration::from_secs(11));
        assert!(!state.evidence.usable, "{what}");
        assert_eq!(state.evidence.uncertain_scans, 1, "{what}");
    }
}

#[test]
fn too_many_open_scans_degrade_the_state() {
    let t0 = Instant::now();
    let mut m = warm(t0);
    for i in 0..=OPEN_MAX {
        m.feed_at(&line("queueing up scan", &format!("{i:x}0")), BASE_MS, t0);
    }
    let state = m.state_at(BASE_MS + 1_000, t0 + Duration::from_secs(1));
    assert_eq!(
        state.queue_depth, OPEN_MAX,
        "the open set grew past its cap"
    );
    assert_eq!(state.counters.overflow, 1);
    assert!(!state.evidence.usable);
    assert!(reasons(&state).contains(&"overflow".to_owned()));
}

#[test]
fn ages_and_expiry_follow_the_monotonic_clock() {
    // The wall clock jumps an hour ahead: a scan queued 3 s ago (monotonic)
    // is 3 s old, not an hour, and isn't expired; the jump makes the
    // evidence unusable.
    let t0 = Instant::now();
    let mut m = warm(t0);
    m.feed_at(&line("queueing up scan", "bb"), BASE_MS, t0);
    let _ = m.state_at(BASE_MS + 1_000, t0 + Duration::from_secs(1));
    let state = m.state_at(BASE_MS + 3_600_000, t0 + Duration::from_secs(3));
    assert_eq!(state.queue_depth, 1);
    assert_eq!(state.oldest_queued_age_ms, 3_000);
    assert_eq!(state.counters.clock_jumps, 1);
    assert!(reasons(&state).contains(&"clock-jump".to_owned()));
    // Ten minutes later by the monotonic clock it expires, whatever the
    // wall clock says.
    let state = m.state_at(BASE_MS + 3_600_000 + 1_000, t0 + Duration::from_secs(601));
    assert_eq!(state.queue_depth, 0);
}

#[test]
fn a_parser_that_matches_nothing_is_no_evidence() {
    let t0 = Instant::now();
    let mut m = started_before("g1", t0);
    m.set_stream_up(true, BASE_MS);
    let state = m.state_at(BASE_MS, t0);
    assert_eq!(reasons(&state), vec!["no-match-yet"]);
    let mut m = warm(t0);
    let other = serde_json::json!({"eventType": "logEvent", "eventMessage": "something else", "processID": 505}).to_string();
    for _ in 0..UNMATCHED_MAX {
        m.feed_at(&other, BASE_MS, t0);
    }
    let state = m.state_at(BASE_MS, t0);
    assert_eq!(
        reasons(&state),
        vec!["unmatched-streak", "unconfirmed-loss"]
    );
}

#[test]
fn a_restart_of_the_stream_or_of_syspolicyd_is_no_evidence_for_the_window() {
    let t0 = Instant::now();
    let mut m = warm(t0);
    m.forget_open();
    assert!(
        reasons(&m.state_at(BASE_MS, t0 + Duration::from_secs(1)))
            .contains(&"stream-restart".to_owned())
    );
    let mut m = warm(t0);
    let other_pid = serde_json::json!({"eventType": "logEvent", "timestamp": "2027-01-15 08:00:00.000+0000", "eventMessage": "queueing up scan (path: cc)", "processID": 606}).to_string();
    m.feed_at(&other_pid, BASE_MS, t0);
    let state = m.state_at(BASE_MS, t0 + Duration::from_secs(1));
    assert!(
        reasons(&state).contains(&"syspolicyd-restart".to_owned()),
        "{:?}",
        reasons(&state)
    );
}

fn trusted_state(generation: &str, updated_ms: u64, up: bool) -> State {
    let t0 = Instant::now();
    let mut m = started_before(generation, t0);
    m.set_stream_up(up, BASE_MS);
    m.feed_at(&line("scan returning quickly", "aa"), BASE_MS, t0);
    m.state_at(updated_ms, t0)
}

#[test]
fn only_a_fresh_state_of_the_running_monitor_with_its_stream_up_is_trusted() {
    // The pid of a real child (never a made-up one), reaped at once:
    // `check_trust` only reads the record, and nothing here signals it.
    let mut child = std::process::Command::new("/bin/sh")
        .args(["-c", "exit 0"])
        .spawn()
        .unwrap();
    let holder = Holder {
        pid: i32::try_from(child.id()).unwrap(),
        start: 1,
        generation: "g1".to_owned(),
    };
    child.wait().unwrap();
    let now = BASE_MS + 1_000;
    let good = trusted_state("g1", BASE_MS, true);
    assert_eq!(check_trust(Some(&good), Some(&holder), now), Ok(()));
    assert_eq!(check_trust(Some(&good), None, now), Err(Doubt::NotRunning));
    assert_eq!(check_trust(None, Some(&holder), now), Err(Doubt::NoState));
    // An earlier monitor's state, a pidfile from before generations.
    let other = trusted_state("g0", BASE_MS, true);
    assert_eq!(
        check_trust(Some(&other), Some(&holder), now),
        Err(Doubt::OtherGeneration)
    );
    let old_holder = Holder {
        generation: String::new(),
        ..holder.clone()
    };
    assert_eq!(
        check_trust(Some(&good), Some(&old_holder), now),
        Err(Doubt::OtherGeneration)
    );
    // Stale, and from the future.
    let late = BASE_MS + STATE_FRESH_MS + 1;
    assert_eq!(
        check_trust(Some(&good), Some(&holder), late),
        Err(Doubt::Stale(STATE_FRESH_MS + 1))
    );
    assert_eq!(
        check_trust(Some(&good), Some(&holder), BASE_MS - 1),
        Err(Doubt::Future)
    );
    // Its stream down; its evidence unusable.
    let down = trusted_state("g1", BASE_MS, false);
    assert_eq!(
        check_trust(Some(&down), Some(&holder), now),
        Err(Doubt::StreamDown)
    );
    let mut tainted = good.clone();
    tainted.evidence.usable = false;
    tainted.evidence.reasons = vec!["loss".to_owned()];
    assert_eq!(
        check_trust(Some(&tainted), Some(&holder), now),
        Err(Doubt::Evidence(vec!["loss".to_owned()]))
    );
}

#[test]
fn a_late_queue_line_is_as_old_as_its_timestamp() {
    // A queue line logged at T arrives 30 s later (a slow drain): its age
    // starts at 30 s, never 0, so a backlog isn't hidden.
    let t0 = Instant::now();
    let mut m = warm(t0);
    let at = ferric::scanmon::parse_timestamp("2027-01-15 08:00:00.000+0000").unwrap();
    m.feed_at(&line("queueing up scan", "bb"), at + 30_000, t0);
    let state = m.state_at(at + 31_000, t0 + Duration::from_secs(1));
    assert_eq!(state.oldest_queued_age_ms, 31_000);
}

#[test]
fn an_unmatched_streak_makes_open_scans_uncertain() {
    // The streak ends with a tracked line, but the scans open during it
    // stay uncertain: they may have finished in lines the parser can't read.
    let t0 = Instant::now();
    let mut m = warm(t0);
    m.feed_at(&line("queueing up scan", "bb"), BASE_MS, t0);
    let other = serde_json::json!({"eventType": "logEvent", "eventMessage": "something else", "processID": 505}).to_string();
    for _ in 0..UNMATCHED_MAX {
        m.feed_at(&other, BASE_MS, t0);
    }
    m.feed_at(&line("queueing up scan", "cc"), BASE_MS, t0);
    let later = t0 + Duration::from_millis(TAINT_WINDOW_MS + 1);
    let state = m.state_at(BASE_MS + TAINT_WINDOW_MS + 1, later);
    assert!(!state.evidence.usable);
    assert_eq!(reasons(&state), vec!["uncertain-scans", "unconfirmed-loss"]);
    assert_eq!(state.evidence.uncertain_scans, 1);
}

#[test]
fn a_pidfile_line_a_crashed_monitor_left_is_never_trusted() {
    // The lock is held (a new monitor took it), but the line still names
    // the crashed monitor: its process is gone. Its fresh state of the same
    // generation must not pass.
    let dir = tempfile::tempdir().unwrap();
    let home = ferric::home::Home::at(dir.path().join("home"));
    let scanmon = ferric::scanmon::dir(&home);
    std::fs::create_dir_all(&scanmon).unwrap();
    let mut gone = std::process::Command::new("/usr/bin/true").spawn().unwrap();
    let gone_pid = i32::try_from(gone.id()).unwrap();
    let gone_start = ferric::procinfo::start_time(gone_pid).unwrap_or(1);
    gone.wait().unwrap();
    let pidfile = std::fs::File::create(scanmon.join("monitor.pid")).unwrap();
    pidfile.lock().unwrap();
    let write_state = || {
        let state = trusted_state("g1", ferric::events::now_ms(), true);
        std::fs::write(
            scanmon.join("state.json"),
            serde_json::to_vec(&state).unwrap(),
        )
        .unwrap();
    };
    std::fs::write(
        scanmon.join("monitor.pid"),
        format!("{gone_pid} {gone_start} g1"),
    )
    .unwrap();
    write_state();
    assert_eq!(
        ferric::scanmon::trusted_state(&home).err(),
        Some(Doubt::NotRunning)
    );
    // The same line naming a live process (this test) passes.
    let me = i32::try_from(std::process::id()).unwrap();
    let start = ferric::procinfo::start_time(me).unwrap();
    std::fs::write(scanmon.join("monitor.pid"), format!("{me} {start} g1")).unwrap();
    write_state();
    assert!(ferric::scanmon::trusted_state(&home).is_ok());
}

#[cfg(target_os = "macos")]
#[test]
fn monitor_log_rotates_during_the_respawn_backoff() {
    // The first stream runs 3 s, then every respawn exits at once: the
    // monitor stays in its backoff. monitor.log, past 1 MiB, rotates then.
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let mark = dir.path().join("first-done");
    let script = format!(
        "if [ -e '{m}' ]; then exit 1; fi; : > '{m}'; sleep 3; exit 1",
        m = mark.display()
    );
    let ferric = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_ferric"))
            .args(args)
            .env("FERRIC_HOME", &home)
            .env("FERRIC_TEST_SCANMON_STREAM", &script)
            .output()
            .unwrap()
    };
    let out = ferric(&["scanmon", "start"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let log = home.join("scanmon/monitor.log");
    let backoff = Instant::now() + Duration::from_secs(10);
    while Instant::now() < backoff {
        let down = ferric::scanmon::read_state(&ferric::home::Home::at(home.clone()))
            .is_some_and(|s| !s.stream.up && s.stream.restarts > 0);
        if down {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new().append(true).open(&log).unwrap();
        f.write_all(&vec![b'x'; 1 << 20]).unwrap();
    }
    let until = Instant::now() + Duration::from_secs(8);
    while !home.join("scanmon/monitor.log.1").exists() && Instant::now() < until {
        std::thread::sleep(Duration::from_millis(100));
    }
    let rotated = home.join("scanmon/monitor.log.1").exists();
    let _ = ferric(&["scanmon", "stop", "--wait", "3"]);
    assert!(rotated, "monitor.log wasn't rotated during the backoff");
}
