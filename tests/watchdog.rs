//! Phase 07: the dyld watchdog, on injected stalls (macOS only). A test
//! helper holds a program before its first instruction
//! (`POSIX_SPAWN_START_SUSPENDED`), where `sample` shows `_dyld_start`, as
//! a binary stuck in its scan does. The stall thresholds are lowered by
//! config: `stall_s = 1`, and the watchdog ticks every 200 ms. A stand-in
//! scan monitor holds the pidfile and writes the state: a doubt or any
//! trusted queue waits up to `backlog_max_s`; only a trusted state with no
//! queue kills after `stall_s`.
#![cfg(target_os = "macos")]

mod common;

use std::fs;
use std::time::Duration;

use common::{FERRIC, Sandbox, wait_until};

/// The first run of the fake cargo starts a stuck `/bin/sleep` (a child,
/// or with `EXEC` set, the build child itself after it used some CPU);
/// later runs succeed. Each run logs `run`.
const CARGO: &str = r#"echo run >> "$LOG"
if [ ! -e "$MARK" ]; then
  : > "$MARK"
  if [ -n "$EXEC" ]; then
    i=0; while [ $i -lt 20000 ]; do i=$((i+1)); done
    exec "$FERRIC" __test-spawn-suspended --exec /bin/sleep 60
  fi
  "$FERRIC" __test-spawn-suspended /bin/sleep 60
  exit $?
fi
exit 0"#;

/// As [`CARGO`], but the held program is `/bin/zsh` (never the fake
/// cargo's `/bin/sh`), which execs `/bin/sleep` once it is let go
/// (SIGCONT): a new exec image.
const CARGO_EXECS: &str = r#"echo run >> "$LOG"
if [ ! -e "$MARK" ]; then
  : > "$MARK"
  "$FERRIC" __test-spawn-suspended /bin/zsh -c 'exec /bin/sleep 60'
  exit $?
fi
exit 0"#;

fn sandbox(config: &str) -> Sandbox {
    let sb = Sandbox::new(1, CARGO);
    sb.config(config);
    sb
}

fn envs(sb: &Sandbox) -> Vec<(String, String)> {
    vec![
        ("FERRIC".to_owned(), FERRIC.to_owned()),
        (
            "MARK".to_owned(),
            sb.root.join("mark").to_string_lossy().into_owned(),
        ),
        ("FERRIC_TEST_WATCHDOG_TICK_MS".to_owned(), "200".to_owned()),
        // Only the stuck program is a candidate: under load, the fake
        // cargo's own shell can wait at `_dyld_start` past `stall_s` too.
        (
            "FERRIC_TEST_WATCHDOG_ONLY".to_owned(),
            "/bin/sleep".to_owned(),
        ),
    ]
}

fn events(sb: &Sandbox, kind: &str) -> Vec<serde_json::Value> {
    fs::read_to_string(sb.home().events_path())
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains(&format!("\"kind\":\"{kind}\"")))
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

fn stage(sb: &Sandbox, name: &str) -> String {
    let runs = sb.log_lines().len();
    let count = |kind: &str| events(sb, kind).len();
    let [unconfirmed, doubt] = ["watchdog.unconfirmed", "watchdog.doubt"].map(count);
    let [backlog, aborted] = ["watchdog.backlog", "watchdog.kill_aborted"].map(count);
    let [killed, retries] = ["watchdog.kill", "watchdog.retry"].map(count);
    format!(
        "stage={name} runs={runs} unconfirmed={unconfirmed} doubt={doubt} backlog={backlog} \
         aborted={aborted} killed={killed} retries={retries}"
    )
}

fn run(sb: &Sandbox, extra: &[(&str, &str)]) -> common::Supervised {
    let mut all = envs(sb);
    all.extend(
        extra
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned())),
    );
    let pairs: Vec<(&str, &str)> = all.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    sb.cargo(&["build"], &pairs)
}

#[test]
fn a_hang_is_sampled_killed_and_the_build_rerun() {
    // A trusted scan monitor state with no queue: a stall at `_dyld_start`
    // is a hang. It is captured and killed, and the build reruns once and
    // succeeds, with the same binary.
    let sb = sandbox("[watchdog]\nstall_s = 1\n");
    let _monitor = trusted_clear(&sb);
    let mut build = run(&sb, &[]);
    assert_eq!(build.wait(), Some(0), "{}", build.stderr());
    assert_eq!(sb.log_lines(), vec!["run", "run"]);
    let kills = events(&sb, "watchdog.kill");
    assert_eq!(kills.len(), 1, "{kills:?}");
    assert_eq!(kills[0]["class"], "hang");
    assert_eq!(kills[0]["exe"], "/bin/sleep");
    let diag = std::path::PathBuf::from(kills[0]["diag"].as_str().unwrap());
    let sample = fs::read_to_string(diag.join("sample.txt")).unwrap();
    assert!(sample.contains("_dyld_start"), "{sample}");
    // The sample's own report never touched the disk: only the capture.
    let entries: Vec<String> = fs::read_dir(diag.parent().unwrap())
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert!(entries.iter().all(|n| !n.starts_with('.')), "{entries:?}");
    assert!(diag.join("ps.txt").exists() && diag.join("exe.json").exists());
    let retries = events(&sb, "watchdog.retry");
    assert_eq!(retries.len(), 1, "{retries:?}");
    assert_eq!(retries[0]["same_binary"], true);
}

#[test]
fn a_stuck_build_child_after_an_exec_is_detected() {
    // The build child used CPU, then exec'd into a program stuck at
    // `_dyld_start` (as cargo exec'd by `cargo run`): its user time isn't
    // 0, but it no longer changes. It is the build child itself.
    let sb = sandbox("[watchdog]\nstall_s = 1\n");
    let _monitor = trusted_clear(&sb);
    let mut build = run(&sb, &[("EXEC", "1")]);
    assert_eq!(build.wait(), Some(0), "{}", build.stderr());
    let kills = events(&sb, "watchdog.kill");
    assert_eq!(kills.len(), 1, "{kills:?}");
    assert_eq!(sb.log_lines(), vec!["run", "run"]);
}

/// The generation of the test's stand-in monitor.
const GEN: &str = "watchdog-test-gen";

/// A scan monitor state of generation `generation`, serialized from
/// `scanmon::State` (so a change of the state's schema breaks these tests,
/// never silently). Its evidence is usable unless the stream is down or a
/// loss came less than 120 s ago, as the monitor computes it.
fn monitor_state_of(
    generation: &str,
    depth: usize,
    oldest_age_ms: u64,
    up: bool,
    loss_ago_ms: Option<u64>,
) -> Vec<u8> {
    let now = ferric::events::now_ms();
    let mut reasons = Vec::new();
    if !up {
        reasons.push("stream-down".to_owned());
    }
    if loss_ago_ms.is_some_and(|ago| ago < ferric::scanmon::TAINT_WINDOW_MS) {
        reasons.push("loss".to_owned());
        reasons.push("uncertain-scans".to_owned());
    }
    let state = ferric::scanmon::State {
        schema: 3,
        generation: generation.to_owned(),
        updated_ms: now,
        queue_depth: depth,
        oldest_queued_age_ms: oldest_age_ms,
        pending: (0..depth)
            .map(|_| ferric::scanmon::Pending {
                path: None,
                queued_ms: now - oldest_age_ms,
                uncertain: loss_ago_ms.is_some(),
            })
            .collect(),
        counters: ferric::scanmon::Counters::default(),
        stream: ferric::scanmon::Stream {
            up,
            since_ms: now - 600_000,
            last_loss_ms: loss_ago_ms.map_or(0, |ago| now - ago),
            ..ferric::scanmon::Stream::default()
        },
        evidence: ferric::scanmon::Evidence {
            usable: reasons.is_empty(),
            uncertain_scans: if loss_ago_ms.is_some() { depth } else { 0 },
            reasons,
            tainted_ago_ms: loss_ago_ms,
        },
    };
    serde_json::to_vec(&state).unwrap()
}

/// [`monitor_state_of`] the stand-in monitor's generation.
fn monitor_state(depth: usize, oldest_age_ms: u64, up: bool, loss_ago_ms: Option<u64>) -> Vec<u8> {
    monitor_state_of(GEN, depth, oldest_age_ms, up, loss_ago_ms)
}

/// A stand-in scan monitor until dropped: it holds `scanmon/monitor.pid`
/// (locked, with generation [`GEN`]) and keeps `state.json` fresh
/// (rewritten every 200 ms).
struct FreshState {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
    _pidfile: fs::File,
}

impl FreshState {
    fn new(sb: &Sandbox, make: impl Fn() -> Vec<u8> + Send + 'static) -> FreshState {
        let dir = sb.home().root().join("scanmon");
        fs::create_dir_all(&dir).unwrap();
        let pidfile = fs::File::create(dir.join("monitor.pid")).unwrap();
        let me = i32::try_from(std::process::id()).unwrap();
        let start = ferric::procinfo::start_time(me).unwrap();
        fs::write(dir.join("monitor.pid"), format!("{me} {start} {GEN}")).unwrap();
        pidfile.lock().unwrap();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread = {
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                    let temporary = dir.join("state.tmp");
                    fs::write(&temporary, make()).unwrap();
                    fs::rename(&temporary, dir.join("state.json")).unwrap();
                    std::thread::sleep(Duration::from_millis(200));
                }
            })
        };
        FreshState {
            stop,
            thread: Some(thread),
            _pidfile: pidfile,
        }
    }
}

impl Drop for FreshState {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// A trusted state with no queue: a stall at `_dyld_start` is a hang.
fn trusted_clear(sb: &Sandbox) -> FreshState {
    FreshState::new(sb, || monitor_state(0, 0, true, None))
}

/// A doubt counts as a possible backlog: one `watchdog.doubt`, then a kill
/// (class `doubt`) no sooner than `backlog_max_s` (2 s, a 200 ms tick of
/// slack) later; the build reruns and succeeds.
fn assert_doubt_waits_then_kills(sb: &Sandbox, mut build: common::Supervised) {
    assert_eq!(build.wait(), Some(0), "{}", build.stderr());
    // The stuck `/bin/sleep`'s (see `a_backlog_waits_up_to_its_limit_before_a_kill`).
    let doubts: Vec<_> = events(sb, "watchdog.doubt")
        .into_iter()
        .filter(|e| e["exe"] == "/bin/sleep")
        .collect();
    let kills = events(sb, "watchdog.kill");
    assert_eq!((doubts.len(), kills.len()), (1, 1), "{doubts:?} {kills:?}");
    assert_eq!(kills[0]["class"], "doubt");
    let waited = ts(&kills[0]) - ts(&doubts[0]);
    assert!(waited >= 1_800, "killed {waited} ms after the doubt");
    assert_eq!(sb.log_lines(), vec!["run", "run"]);
}

fn ts(event: &serde_json::Value) -> u64 {
    event["ts_ms"].as_u64().unwrap()
}

#[test]
fn a_backlog_waits_up_to_its_limit_before_a_kill() {
    // A fresh state from a live stream, with a queue of 10: the stall is a
    // backlog. The kill comes no sooner than `backlog_max_s` (3 s) after
    // the backlog was first seen (one 200 ms tick of slack).
    let sb = sandbox("[watchdog]\nstall_s = 1\nbacklog_max_s = 3\n");
    let fresh = FreshState::new(&sb, || monitor_state(10, 0, true, None));
    let mut build = run(&sb, &[]);
    assert_eq!(build.wait(), Some(0), "{}", build.stderr());
    drop(fresh);
    // The stuck `/bin/sleep`'s events: under load, the fake cargo's shell
    // can also sit at `_dyld_start` past `stall_s` (1 s) for a moment.
    let backlog: Vec<_> = events(&sb, "watchdog.backlog")
        .into_iter()
        .filter(|e| e["exe"] == "/bin/sleep")
        .collect();
    let kills = events(&sb, "watchdog.kill");
    assert_eq!(
        (backlog.len(), kills.len()),
        (1, 1),
        "{backlog:?} {kills:?}"
    );
    let waited = ts(&kills[0]) - ts(&backlog[0]);
    assert!(
        waited >= 2_800,
        "killed {waited} ms after the backlog was seen"
    );
}

#[test]
fn a_state_with_a_recent_loss_is_a_doubt_that_waits_then_kills() {
    // One scan pending for 10 minutes, and `log` reported a loss 1 s ago:
    // the evidence is unusable, a possible backlog.
    let sb = sandbox("[watchdog]\nstall_s = 1\nbacklog_max_s = 2\n");
    let _monitor = FreshState::new(&sb, || monitor_state(1, 590_000, true, Some(1_000)));
    let build = run(&sb, &[]);
    assert_doubt_waits_then_kills(&sb, build);
    assert!(events(&sb, "watchdog.backlog").is_empty());
}

#[test]
fn a_state_whose_stream_is_down_is_a_doubt_that_waits_then_kills() {
    let sb = sandbox("[watchdog]\nstall_s = 1\nbacklog_max_s = 2\n");
    let _monitor = FreshState::new(&sb, || monitor_state(10, 0, false, None));
    let build = run(&sb, &[]);
    assert_doubt_waits_then_kills(&sb, build);
}

#[test]
fn no_scan_monitor_is_a_doubt_that_waits_then_kills() {
    // No monitor at all: a real hang must not stay stuck forever.
    let sb = sandbox("[watchdog]\nstall_s = 1\nbacklog_max_s = 2\n");
    let build = run(&sb, &[]);
    assert_doubt_waits_then_kills(&sb, build);
}

#[test]
fn a_state_an_earlier_monitor_left_is_a_doubt_that_waits_then_kills() {
    let sb = sandbox("[watchdog]\nstall_s = 1\nbacklog_max_s = 2\n");
    let _monitor = FreshState::new(&sb, || monitor_state_of("earlier", 0, 0, true, None));
    let build = run(&sb, &[]);
    assert_doubt_waits_then_kills(&sb, build);
}

#[test]
fn a_trusted_clear_state_kills_after_stall_s_without_the_backlog_wait() {
    // backlog_max_s = 60: a trusted state with no queue doesn't wait it.
    let sb = sandbox("[watchdog]\nstall_s = 1\nbacklog_max_s = 60\n");
    let _monitor = trusted_clear(&sb);
    let mut build = run(&sb, &[]);
    assert_eq!(build.wait(), Some(0), "{}", build.stderr());
    assert!(build.started.elapsed() < Duration::from_secs(30));
    assert!(events(&sb, "watchdog.doubt").is_empty());
    let kills = events(&sb, "watchdog.kill");
    assert_eq!(kills.len(), 1);
    assert_eq!(kills[0]["class"], "hang");
}

#[test]
fn a_finished_scan_record_never_overrides_a_backlog() {
    // A deep queue, and `recent.json` has a finished scan of the stuck
    // executable (/bin/sleep): any trusted queue keeps the backlog wait.
    let sb = sandbox("[watchdog]\nstall_s = 1\nbacklog_max_s = 2\n");
    let _monitor = FreshState::new(&sb, || monitor_state(10, 0, true, None));
    let recent = vec![ferric::scanmon::Finished {
        path: "/bin/sleep".to_owned(),
        wait_ms: 0,
        latency_ms: 5,
        finished_ms: ferric::events::now_ms(),
    }];
    fs::write(
        sb.home().root().join("scanmon/recent.json"),
        serde_json::to_vec(&recent).unwrap(),
    )
    .unwrap();
    let mut build = run(&sb, &[]);
    assert_eq!(build.wait(), Some(0), "{}", build.stderr());
    assert_backlog_waited(&sb);
}

#[test]
fn a_small_young_queue_still_waits() {
    // One scan, queued just now, in a trusted state: a backlog, not a hang.
    let sb = sandbox("[watchdog]\nstall_s = 1\nbacklog_max_s = 2\n");
    let _monitor = FreshState::new(&sb, || monitor_state(1, 0, true, None));
    let mut build = run(&sb, &[]);
    assert_eq!(build.wait(), Some(0), "{}", build.stderr());
    assert_backlog_waited(&sb);
}

/// Require a backlog, but measure the shared wait from the first doubt or
/// backlog for the stuck process. The monitor can fall behind under load.
fn assert_backlog_waited(sb: &Sandbox) {
    let backlog: Vec<_> = events(sb, "watchdog.backlog")
        .into_iter()
        .filter(|e| e["exe"] == "/bin/sleep")
        .collect();
    let kills = events(sb, "watchdog.kill");
    assert_eq!(
        (backlog.len(), kills.len()),
        (1, 1),
        "{backlog:?} {kills:?}"
    );
    let killed = &kills[0];
    let process = killed["process"].as_i64().unwrap();
    assert_eq!(backlog[0]["process"], process);
    assert!(ts(&backlog[0]) <= ts(killed));
    let doubt = events(sb, "watchdog.doubt")
        .into_iter()
        .find(|event| event["process"] == process && event["exe"] == "/bin/sleep");
    if let Some(event) = &doubt {
        assert!(ts(event) <= ts(killed));
    }
    assert!(
        killed["class"] == "backlog" || (killed["class"] == "doubt" && doubt.is_some()),
        "{killed:?} {doubt:?}"
    );
    let since = doubt.iter().chain(&backlog).map(ts).min().unwrap();
    let waited = ts(killed) - since;
    assert!(waited >= 1_800, "killed {waited} ms after the first event");
}

fn cancel_forwarded(trace: &str, offset: usize) -> Result<(), &'static str> {
    let fresh = trace.get(offset..).unwrap_or_default();
    let mut lines = fresh.split_inclusive('\n');
    if !lines.any(|line| line.ends_with(" forward.locked\n")) {
        return Err("no fresh forward.locked");
    }
    if !lines.any(|line| line.ends_with(" forwarder.sweep\n")) {
        return Err("saw forward.locked but no later forwarder.sweep");
    }
    Ok(())
}

#[test]
fn a_cancel_after_a_kill_stops_the_rerun() {
    let sb = sandbox("[watchdog]\nstall_s = 1\n");
    let _monitor = trusted_clear(&sb);
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("rerun.before-decide:{}", pauses.display());
    let trace = sb.root.join("trace");
    let mut build = run(
        &sb,
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_TRACE", trace.to_str().unwrap()),
        ],
    );
    assert!(
        wait_until(Duration::from_secs(30), || pauses
            .join("rerun.before-decide.reached")
            .exists()),
        "the first attempt never ended: {}",
        stage(&sb, "rerun.before-decide")
    );
    let kills = events(&sb, "watchdog.kill").len();
    assert_eq!(kills, 1, "{}", stage(&sb, "watchdog.kill"));
    let mut observed = fs::read_to_string(&trace).unwrap();
    let offset = observed.len();
    build.signal(libc::SIGTERM);
    if !wait_until(Duration::from_secs(5), || {
        observed = fs::read_to_string(&trace).unwrap();
        cancel_forwarded(&observed, offset).is_ok()
    }) {
        let missing = cancel_forwarded(&observed, offset).unwrap_err();
        let tail: Vec<_> = observed.lines().rev().take(8).collect();
        panic!("cancel timed out: {missing}; trace tail (newest first): {tail:?}");
    }
    fs::write(pauses.join("rerun.before-decide.go"), "").unwrap();
    let code = build.wait();
    assert_ne!(code, Some(0), "{} {}", stage(&sb, "cancel"), build.stderr());
    assert!(
        events(&sb, "watchdog.retry").is_empty(),
        "{}",
        stage(&sb, "watchdog.retry")
    );
    assert_eq!(
        sb.log_lines(),
        vec!["run"],
        "the build ran again after a cancel"
    );
}

#[test]
fn a_healthy_sleeping_process_is_never_killed() {
    // A plain `sleep`: no user time, but past its first instruction. The
    // memory limit is raised (debug builds) so it is a candidate and gets
    // sampled: its stack isn't `_dyld_start`, so it is never killed.
    let sb = Sandbox::new(1, r#"echo run >> "$LOG"; sleep 8"#);
    sb.config("[watchdog]\nstall_s = 1\n");
    let trace = sb.root.join("trace");
    let mut build = sb.cargo(
        &["build"],
        &[
            ("FERRIC_TEST_WATCHDOG_TICK_MS", "200"),
            ("FERRIC_TEST_WATCHDOG_RESIDENT_MAX", "1000000000"),
            ("FERRIC_TEST_TRACE", trace.to_str().unwrap()),
        ],
    );
    assert_eq!(build.wait(), Some(0), "{}", build.stderr());
    assert!(events(&sb, "watchdog.kill").is_empty());
    assert!(
        fs::read_to_string(&trace).is_ok_and(|t| t.contains("watchdog.sampled-other")),
        "the healthy process was never sampled"
    );
    assert_eq!(sb.log_lines(), vec!["run"]);
}

#[test]
fn a_disabled_watchdog_never_acts() {
    // Off: the stuck process stays, even with a trusted state that would
    // allow a kill after `stall_s`. The test ends it after a while.
    let sb = sandbox("[watchdog]\nenabled = false\nstall_s = 1\n");
    let _monitor = trusted_clear(&sb);
    let mut build = run(&sb, &[]);
    // From the build's start (under load the shim can take a while to
    // launch it), long past `stall_s`.
    assert!(
        wait_until(Duration::from_secs(30), || sb.log_lines() == vec!["run"]),
        "the build never started"
    );
    // Long enough for a kill even under load, were the switch broken.
    std::thread::sleep(Duration::from_secs(10));
    assert!(events(&sb, "watchdog.kill").is_empty());
    build.kill_group();
    let _ = build.wait();
    assert_eq!(sb.log_lines(), vec!["run"]);
}

#[test]
fn a_survivor_of_the_first_attempt_keeps_the_lease_after_the_rerun() {
    // The first run leaves a process that still uses a target file, then
    // hangs at `_dyld_start` and is killed; the rerun succeeds. The target's
    // lease must stay while the first run's survivor runs. (A new target,
    // `target-new`: nothing in the sandbox is removed.)
    let sb = Sandbox::new(
        1,
        r#"if case " $* " in *" metadata "*) true ;; *) false ;; esac; then
  echo "{\"workspace_root\":\"$PWD\",\"target_directory\":\"$PWD/target-new\",\"build_directory\":\"$PWD/target-new\"}"; exit 0
fi
echo run >> "$LOG"
T="$PWD/target-new"; mkdir -p "$T/debug"; touch "$T/debug/held"
if [ ! -e "$MARK" ]; then
  : > "$MARK"
  (cd / && trap '' HUP && exec sleep 30 3<"$T/debug/held") &
  echo $! > "$SURVIVOR"
  "$FERRIC" __test-spawn-suspended /bin/sleep 60
  exit $?
fi
exit 0"#,
    );
    sb.config("[watchdog]\nstall_s = 1\n");
    let _monitor = trusted_clear(&sb);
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
        assert!(
            std::process::Command::new("git")
                .args(args)
                .current_dir(&ws)
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap()
                .success()
        );
    }
    let survivor_file = sb.root.join("survivor.pid");
    let mut build = run(&sb, &[("SURVIVOR", survivor_file.to_str().unwrap())]);
    // The survivor is recorded by identity as soon as its pid file
    // appears, before the shim's kill, retire or rerun can end it.
    assert!(
        wait_until(Duration::from_secs(30), || common::read_pid(&survivor_file)
            .is_some()),
        "no survivor"
    );
    let survivor = common::read_pid(&survivor_file).unwrap();
    let cleanup = common::KillPids::new(vec![survivor]);
    assert_eq!(build.wait(), Some(0));
    assert_eq!(sb.log_lines(), vec!["run", "run"]);
    let target = ws.join("target-new").canonicalize().unwrap();
    let id = ferric::target::target_id(&target);
    let free = || ferric::lease::try_exclusive(&sb.home(), &id).is_ok_and(|l| l.is_some());
    std::thread::sleep(Duration::from_millis(600));
    assert!(
        !free(),
        "the lease ended while the first attempt's survivor ran"
    );
    drop(cleanup);
    assert!(
        wait_until(Duration::from_secs(10), free),
        "the lease stayed after the survivor was gone"
    );
}

#[test]
fn a_state_that_falls_into_doubt_before_the_kill_aborts_it() {
    // A hang on a trusted state with no queue, but the monitor is gone by
    // the time the diagnostics are done: no kill now (the doubt starts the
    // backlog wait, 180 s here).
    let sb = sandbox("[watchdog]\nstall_s = 1\n");
    let monitor = trusted_clear(&sb);
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("watchdog.before-kill:{}", pauses.display());
    let build = run(&sb, &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(
        wait_until(Duration::from_secs(30), || pauses
            .join("watchdog.before-kill.reached")
            .exists()),
        "the watchdog never reached its kill"
    );
    drop(monitor);
    fs::write(pauses.join("watchdog.before-kill.go"), "").unwrap();
    assert!(
        wait_until(Duration::from_secs(10), || !events(
            &sb,
            "watchdog.kill_aborted"
        )
        .is_empty()),
        "the kill wasn't aborted"
    );
    std::thread::sleep(Duration::from_secs(2));
    assert!(
        events(&sb, "watchdog.kill").is_empty(),
        "killed on a state in doubt"
    );
    drop(build);
}

#[test]
fn a_cancel_while_the_killed_attempt_retires_stops_the_rerun() {
    // The cancel comes after the retiring attempt read its cancel, before
    // it is reaped: it must still stop the rerun.
    let sb = sandbox("[watchdog]\nstall_s = 1\n");
    let _monitor = trusted_clear(&sb);
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("retire.before-reap:{}", pauses.display());
    let mut build = run(&sb, &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(
        wait_until(Duration::from_secs(30), || pauses
            .join("retire.before-reap.reached")
            .exists()),
        "the first attempt never retired: {}",
        stage(&sb, "retire.before-reap")
    );
    assert_eq!(events(&sb, "watchdog.kill").len(), 1);
    build.signal(libc::SIGTERM);
    std::thread::sleep(Duration::from_millis(300));
    fs::write(pauses.join("retire.before-reap.go"), "").unwrap();
    let code = build.wait();
    assert_ne!(code, Some(0), "{}", build.stderr());
    assert_eq!(
        sb.log_lines(),
        vec!["run"],
        "the build ran again after a cancel"
    );
}

#[test]
fn a_cancel_of_the_rerun_reaches_the_first_attempts_survivor() {
    // The first attempt leaves a process (it ignores HUP), hangs and is
    // killed. The rerun runs for a while and is cancelled: the cancel
    // reaches the first attempt's survivor too.
    let sb = Sandbox::new(
        1,
        r#"echo run >> "$LOG"
if [ ! -e "$MARK" ]; then
  : > "$MARK"
  (cd / && trap '' HUP && exec sleep 30) &
  echo $! > "$SURVIVOR"
  "$FERRIC" __test-spawn-suspended /bin/sleep 60
  exit $?
fi
sleep 20"#,
    );
    sb.config("[watchdog]\nstall_s = 1\n");
    let _monitor = trusted_clear(&sb);
    let survivor_file = sb.root.join("survivor.pid");
    let mut build = run(&sb, &[("SURVIVOR", survivor_file.to_str().unwrap())]);
    // The survivor is recorded by identity as soon as its pid file
    // appears, before the shim's kill, retire or rerun can end it.
    assert!(
        wait_until(Duration::from_secs(30), || common::read_pid(&survivor_file)
            .is_some()),
        "no survivor"
    );
    let survivor = common::read_pid(&survivor_file).unwrap();
    let _cleanup = common::KillPids::new(vec![survivor]);
    assert!(
        wait_until(Duration::from_secs(30), || sb.log_lines().len() == 2),
        "no rerun: {}",
        stage(&sb, "second-run")
    );
    assert!(ferric::procinfo::alive(survivor));
    std::thread::sleep(Duration::from_millis(500));
    build.signal(libc::SIGTERM);
    let _ = build.wait();
    assert!(
        wait_until(Duration::from_secs(5), || !ferric::procinfo::alive(
            survivor
        )),
        "the first attempt's survivor didn't get the rerun's cancel"
    );
}

#[test]
fn a_cancel_after_the_killed_attempt_was_reaped_reaches_its_survivors() {
    // The first attempt leaves a process (it ignores HUP), hangs and is
    // killed; it is reaped. The cancel comes then, with no child to take
    // it: no rerun, and the attempt's survivor gets it.
    let sb = Sandbox::new(
        1,
        r#"echo run >> "$LOG"
if [ ! -e "$MARK" ]; then
  : > "$MARK"
  (cd / && trap '' HUP && exec sleep 30) &
  echo $! > "$SURVIVOR"
  "$FERRIC" __test-spawn-suspended /bin/sleep 60
  exit $?
fi
exit 0"#,
    );
    sb.config("[watchdog]\nstall_s = 1\n");
    let _monitor = trusted_clear(&sb);
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("rerun.before-decide:{}", pauses.display());
    let survivor_file = sb.root.join("survivor.pid");
    let mut build = run(
        &sb,
        &[
            ("SURVIVOR", survivor_file.to_str().unwrap()),
            ("FERRIC_TEST_PAUSE", &spec),
        ],
    );
    // The survivor is recorded by identity as soon as its pid file
    // appears, before the shim's kill, retire or rerun can end it.
    assert!(
        wait_until(Duration::from_secs(30), || common::read_pid(&survivor_file)
            .is_some()),
        "no survivor"
    );
    let survivor = common::read_pid(&survivor_file).unwrap();
    let _cleanup = common::KillPids::new(vec![survivor]);
    assert!(
        wait_until(Duration::from_secs(30), || pauses
            .join("rerun.before-decide.reached")
            .exists()),
        "the first attempt never ended: {}",
        stage(&sb, "rerun.before-decide")
    );
    assert!(ferric::procinfo::alive(survivor));
    build.signal(libc::SIGTERM);
    std::thread::sleep(Duration::from_millis(300));
    fs::write(pauses.join("rerun.before-decide.go"), "").unwrap();
    let _ = build.wait();
    assert_eq!(
        sb.log_lines(),
        vec!["run"],
        "the build ran again after a cancel"
    );
    assert!(
        wait_until(Duration::from_secs(5), || !ferric::procinfo::alive(
            survivor
        )),
        "the killed attempt's survivor didn't get the cancel"
    );
}

#[test]
fn a_process_that_left_dyld_start_during_the_diagnostics_is_not_killed() {
    // Stuck when sampled; while the diagnostics run, it goes on (SIGCONT
    // to the held process). The sample just before the kill shows it: no
    // kill.
    let sb = sandbox("[watchdog]\nstall_s = 1\n");
    let _monitor = trusted_clear(&sb);
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("watchdog.before-kill:{}", pauses.display());
    let build = run(&sb, &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(
        wait_until(Duration::from_secs(30), || pauses
            .join("watchdog.before-kill.reached")
            .exists()),
        "the watchdog never reached its kill"
    );
    let diag = fs::read_dir(sb.home().root().join("diag"))
        .unwrap()
        .filter_map(Result::ok)
        .find(|e| e.path().join("exe.json").exists())
        .unwrap()
        .path();
    let exe: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(diag.join("exe.json")).unwrap()).unwrap();
    let stuck = i32::try_from(exe["process"].as_i64().unwrap()).unwrap();
    let stuck = common::found(stuck).expect("the stuck process");
    common::send(&stuck, libc::SIGCONT);
    std::thread::sleep(Duration::from_millis(300));
    fs::write(pauses.join("watchdog.before-kill.go"), "").unwrap();
    assert!(
        wait_until(Duration::from_secs(40), || !events(
            &sb,
            "watchdog.kill_aborted"
        )
        .is_empty()),
        "the kill wasn't aborted"
    );
    assert!(
        events(&sb, "watchdog.kill").is_empty(),
        "a process that went on was killed"
    );
    drop(build);
}

#[test]
fn a_cancel_before_the_rerun_adopts_the_survivors_still_reaches_them() {
    // The rerun runs (ignoring TERM, so it stays); before it adopts the
    // first attempt's survivor, the user cancels. The adoption delivers
    // that cancel to the survivor at once, not when the rerun ends.
    let sb = Sandbox::new(
        1,
        r#"echo run >> "$LOG"
if [ ! -e "$MARK" ]; then
  : > "$MARK"
  (cd / && trap '' HUP && exec sleep 30) &
  echo $! > "$SURVIVOR"
  "$FERRIC" __test-spawn-suspended /bin/sleep 60
  exit $?
fi
trap '' TERM
sleep 20"#,
    );
    sb.config("[watchdog]\nstall_s = 1\n");
    let _monitor = trusted_clear(&sb);
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("rerun.before-adopt:{}", pauses.display());
    let survivor_file = sb.root.join("survivor.pid");
    let mut build = run(
        &sb,
        &[
            ("SURVIVOR", survivor_file.to_str().unwrap()),
            ("FERRIC_TEST_PAUSE", &spec),
        ],
    );
    // The survivor is recorded by identity as soon as its pid file
    // appears, before the shim's kill, retire or rerun can end it.
    assert!(
        wait_until(Duration::from_secs(30), || common::read_pid(&survivor_file)
            .is_some()),
        "no survivor"
    );
    let survivor = common::read_pid(&survivor_file).unwrap();
    let _cleanup = common::KillPids::new(vec![survivor]);
    assert!(
        wait_until(Duration::from_secs(30), || pauses
            .join("rerun.before-adopt.reached")
            .exists()),
        "no rerun: {}",
        stage(&sb, "rerun.before-adopt")
    );
    assert!(ferric::procinfo::alive(survivor));
    build.signal(libc::SIGTERM);
    std::thread::sleep(Duration::from_millis(500));
    fs::write(pauses.join("rerun.before-adopt.go"), "").unwrap();
    assert!(
        wait_until(Duration::from_secs(3), || !ferric::procinfo::alive(
            survivor
        )),
        "the survivor missed a cancel that came before its adoption"
    );
    assert!(
        build.exited().is_none(),
        "the rerun ended: the test proves nothing"
    );
    drop(build);
}

#[test]
fn a_cancel_before_the_rerun_launches_reaches_the_earlier_survivors() {
    // The rerun is decided; before it launches, the user cancels. The
    // rerun never starts, and the first attempt's survivor gets the cancel.
    let sb = Sandbox::new(
        1,
        r#"echo run >> "$LOG"
if [ ! -e "$MARK" ]; then
  : > "$MARK"
  (cd / && trap '' HUP && exec sleep 30) &
  echo $! > "$SURVIVOR"
  "$FERRIC" __test-spawn-suspended /bin/sleep 60
  exit $?
fi
exit 0"#,
    );
    sb.config("[watchdog]\nstall_s = 1\n");
    let _monitor = trusted_clear(&sb);
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("rerun.before-launch:{}", pauses.display());
    let survivor_file = sb.root.join("survivor.pid");
    let mut build = run(
        &sb,
        &[
            ("SURVIVOR", survivor_file.to_str().unwrap()),
            ("FERRIC_TEST_PAUSE", &spec),
        ],
    );
    // The survivor is recorded by identity as soon as its pid file
    // appears, before the shim's kill, retire or rerun can end it.
    assert!(
        wait_until(Duration::from_secs(30), || common::read_pid(&survivor_file)
            .is_some()),
        "no survivor"
    );
    let survivor = common::read_pid(&survivor_file).unwrap();
    let _cleanup = common::KillPids::new(vec![survivor]);
    assert!(
        wait_until(Duration::from_secs(30), || pauses
            .join("rerun.before-launch.reached")
            .exists()),
        "no rerun was decided: {}",
        stage(&sb, "rerun.before-launch")
    );
    build.signal(libc::SIGTERM);
    std::thread::sleep(Duration::from_millis(300));
    fs::write(pauses.join("rerun.before-launch.go"), "").unwrap();
    let _ = build.wait();
    assert_eq!(sb.log_lines(), vec!["run"], "the rerun ran after a cancel");
    assert!(
        wait_until(Duration::from_secs(5), || !ferric::procinfo::alive(
            survivor
        )),
        "the earlier survivor missed a cancel that came before the rerun launched"
    );
}

/// Runs a stuck build with the caller's monitor state, pausing the
/// watchdog at `point`; returns the build, the pauses dir and the stuck
/// pid (from the capture's `exe.json`).
fn paused_at(sb: &Sandbox, point: &str) -> (common::Supervised, std::path::PathBuf, i32) {
    paused_at_only(sb, "/bin/sleep", point)
}

/// [`paused_at`], with only `exe` a candidate.
fn paused_at_only(
    sb: &Sandbox,
    exe: &str,
    point: &str,
) -> (common::Supervised, std::path::PathBuf, i32) {
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("{point}:{}", pauses.display());
    let build = run(
        sb,
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_WATCHDOG_ONLY", exe),
        ],
    );
    assert!(
        wait_until(Duration::from_secs(30), || pauses
            .join(format!("{point}.reached"))
            .exists()),
        "the watchdog never reached {point}"
    );
    let diag = fs::read_dir(sb.home().root().join("diag"))
        .unwrap()
        .filter_map(Result::ok)
        .find(|e| e.path().join("exe.json").exists())
        .unwrap()
        .path();
    let exe: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(diag.join("exe.json")).unwrap()).unwrap();
    let stuck = i32::try_from(exe["process"].as_i64().unwrap()).unwrap();
    (build, pauses, stuck)
}

/// Releases the pause at `point`, then expects one `watchdog.kill_aborted`
/// with `reason` and no kill.
fn assert_aborted(sb: &Sandbox, pauses: &std::path::Path, point: &str, reason: &str) {
    fs::write(pauses.join(format!("{point}.go")), "").unwrap();
    assert!(
        wait_until(Duration::from_secs(40), || !events(
            sb,
            "watchdog.kill_aborted"
        )
        .is_empty()),
        "the kill wasn't aborted"
    );
    let aborts = events(sb, "watchdog.kill_aborted");
    assert_eq!(aborts[0]["reason"], reason, "{aborts:?}");
    std::thread::sleep(Duration::from_millis(500));
    assert!(events(sb, "watchdog.kill").is_empty(), "killed anyway");
}

#[test]
fn a_process_that_left_the_build_is_never_killed() {
    assert_adopted_process_survives(true);
}

#[test]
fn a_process_that_left_the_build_survives_after_doubt() {
    assert_adopted_process_survives(false);
}

fn assert_adopted_process_survives(clear: bool) {
    // While the watchdog is about to kill, the stuck process's parent dies:
    // launchd adopts it, and it is no longer the build's. The build itself
    // goes on (its root sleeps). No kill.
    let sb = Sandbox::new(
        1,
        r#"echo run >> "$LOG"
"$FERRIC" __test-spawn-suspended /bin/sleep 60
sleep 30"#,
    );
    let point = if clear {
        // The default doubt wait exceeds the pause deadline: only a hang
        // can reach this point. Finish the slow sample before the pause.
        sb.config("[watchdog]\nstall_s = 1\n");
        "watchdog.after-final-sample"
    } else {
        sb.config("[watchdog]\nstall_s = 1\nbacklog_max_s = 1\n");
        "watchdog.before-kill"
    };
    let _monitor = clear.then(|| trusted_clear(&sb));
    let (build, pauses, stuck) = paused_at(&sb, point);
    let _cleanup = common::KillPids::new(vec![stuck]);
    // Its parent, by identity, and only as the `__test-spawn-suspended`
    // helper: the identity is read before and after its argv is checked.
    let parent = ferric::procinfo::ident(stuck).unwrap().unwrap().ppid;
    let before = common::found(parent).expect("the stuck process's parent");
    let is_helper = ferric::procinfo::argv(parent)
        .is_some_and(|argv| argv.iter().any(|a| a == "__test-spawn-suspended"));
    assert!(
        is_helper && common::found(parent) == Some(before),
        "the stuck process's parent isn't the spawn helper"
    );
    common::send(&before, libc::SIGKILL);
    assert!(wait_until(Duration::from_secs(5), || {
        ferric::procinfo::ident(stuck)
            .ok()
            .flatten()
            .is_some_and(|i| i.ppid == 1)
    }));
    if clear {
        // Allow a slow publication after adoption, but leave at least half
        // the trust window for the watchdog to read the state again.
        let adopted = ferric::events::now_ms();
        assert!(
            wait_until(Duration::from_secs(8), || {
                ferric::scanmon::trusted_state(&sb.home()).is_ok_and(|state| {
                    let age = ferric::events::now_ms().checked_sub(state.updated_ms);
                    state.queue_depth == 0
                        && state.updated_ms > adopted
                        && age.is_some_and(|ms| ms <= ferric::scanmon::STATE_FRESH_MS / 2)
                })
            }),
            "no fresh monitor heartbeat after adoption"
        );
    }
    assert_aborted(&sb, &pauses, point, "ancestry");
    assert!(
        ferric::procinfo::alive(stuck),
        "the adopted process was killed"
    );
    drop(build);
}

#[test]
fn an_exec_during_the_final_sample_aborts_the_kill() {
    // The final sample saw `_dyld_start`; then the process went on and
    // exec'd another image: the kill is bound to the sampled image.
    let sb = Sandbox::new(1, CARGO_EXECS);
    sb.config("[watchdog]\nstall_s = 1\n");
    let _monitor = trusted_clear(&sb);
    let (build, pauses, stuck) = paused_at_only(&sb, "/bin/zsh", "watchdog.after-final-sample");
    let _cleanup = common::KillPids::new(vec![stuck]);
    let stuck_id = common::found(stuck).expect("the stuck process");
    let before = stuck_id.version;
    common::send(&stuck_id, libc::SIGCONT);
    assert!(
        wait_until(Duration::from_secs(5), || ferric::procinfo::ident(stuck)
            .ok()
            .flatten()
            .is_some_and(|i| i.version != before)),
        "no exec"
    );
    assert_aborted(&sb, &pauses, "watchdog.after-final-sample", "exec");
    drop(build);
}

#[test]
fn an_exec_between_the_checks_and_the_signal_aborts_the_kill() {
    // Every check passed; then the process exec'd: the signal, bound to
    // the checked image, is refused.
    let sb = Sandbox::new(1, CARGO_EXECS);
    sb.config("[watchdog]\nstall_s = 1\n");
    let _monitor = trusted_clear(&sb);
    let (build, pauses, stuck) = paused_at_only(&sb, "/bin/zsh", "watchdog.before-signal");
    let _cleanup = common::KillPids::new(vec![stuck]);
    let stuck_id = common::found(stuck).expect("the stuck process");
    let before = stuck_id.version;
    common::send(&stuck_id, libc::SIGCONT);
    assert!(
        wait_until(Duration::from_secs(5), || ferric::procinfo::ident(stuck)
            .ok()
            .flatten()
            .is_some_and(|i| i.version != before)),
        "no exec"
    );
    assert_aborted(&sb, &pauses, "watchdog.before-signal", "refused");
    assert!(ferric::procinfo::alive(stuck), "the new image was killed");
    drop(build);
}

#[test]
fn the_class_is_checked_again_after_the_final_sample() {
    // A hang on a trusted clear state; during the final sample the monitor
    // goes away (a doubt): no kill now, the wait starts.
    let sb = sandbox("[watchdog]\nstall_s = 1\n");
    let monitor = trusted_clear(&sb);
    let (build, pauses, stuck) = paused_at(&sb, "watchdog.after-final-sample");
    let _cleanup = common::KillPids::new(vec![stuck]);
    drop(monitor);
    assert_aborted(&sb, &pauses, "watchdog.after-final-sample", "class");
    drop(build);
}

#[test]
fn the_watchdog_is_stopped_before_the_root_is_reaped() {
    // While it runs, the root's pid is still the root's: the shim joins
    // the watchdog after the root exits, before it reaps it.
    let sb = Sandbox::new(1, r#"echo run >> "$LOG""#);
    sb.config("[watchdog]\nstall_s = 1\n");
    let trace = sb.root.join("trace");
    let mut build = sb.cargo(
        &["build"],
        &[
            ("FERRIC_TEST_WATCHDOG_TICK_MS", "200"),
            ("FERRIC_TEST_TRACE", trace.to_str().unwrap()),
        ],
    );
    assert_eq!(build.wait(), Some(0), "{}", build.stderr());
    let text = fs::read_to_string(&trace).unwrap();
    let stopped = text.find("watchdog.stopped").expect("no watchdog.stopped");
    let reaped = text.find("retire.reaped").expect("no retire.reaped");
    assert!(
        stopped < reaped,
        "the root was reaped before the watchdog stopped:\n{text}"
    );
}

#[test]
fn a_cancel_between_attempts_reaches_what_survivors_started_since() {
    // The first attempt leaves a survivor. After the attempt is reaped, the
    // survivor starts a new process; then the user cancels. The cancel
    // reaches that new process too, through the retired attempt's tree.
    let sb = Sandbox::new(
        1,
        r#"echo run >> "$LOG"
if [ ! -e "$MARK" ]; then
  : > "$MARK"
  (cd / && trap '' HUP && while [ ! -e "$GO2" ]; do sleep 0.1; done; sleep 30 & echo $! > "$NEWCHILD"; wait) &
  "$FERRIC" __test-spawn-suspended /bin/sleep 60
  exit $?
fi
exit 0"#,
    );
    sb.config("[watchdog]\nstall_s = 1\n");
    let _monitor = trusted_clear(&sb);
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("rerun.before-decide:{}", pauses.display());
    let go2 = sb.root.join("go2");
    let new_child = sb.root.join("newchild");
    let mut build = run(
        &sb,
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("GO2", go2.to_str().unwrap()),
            ("NEWCHILD", new_child.to_str().unwrap()),
        ],
    );
    assert!(
        wait_until(Duration::from_secs(30), || pauses
            .join("rerun.before-decide.reached")
            .exists()),
        "the first attempt never ended: {}",
        stage(&sb, "rerun.before-decide")
    );
    fs::write(&go2, "").unwrap();
    assert!(wait_until(Duration::from_secs(5), || new_child.exists()));
    std::thread::sleep(Duration::from_millis(200));
    let child: i32 = fs::read_to_string(&new_child)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let _cleanup = common::KillPids::new(vec![child]);
    assert!(ferric::procinfo::alive(child));
    build.signal(libc::SIGTERM);
    std::thread::sleep(Duration::from_millis(300));
    fs::write(pauses.join("rerun.before-decide.go"), "").unwrap();
    let _ = build.wait();
    assert_eq!(
        sb.log_lines(),
        vec!["run"],
        "the build ran again after a cancel"
    );
    assert!(
        wait_until(Duration::from_secs(5), || !ferric::procinfo::alive(child)),
        "a process a survivor started between attempts missed the cancel"
    );
}

#[test]
fn a_diag_symlink_is_never_written_through() {
    // `diag` points elsewhere: nothing is written there. The sample's
    // report never goes to disk (it comes through the helper's pipe), so
    // the evidence stands and the kill goes on, with no capture.
    let sb = sandbox("[watchdog]\nstall_s = 1\n");
    let _monitor = trusted_clear(&sb);
    let elsewhere = sb.root.join("elsewhere");
    fs::create_dir_all(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, sb.home().root().join("diag")).unwrap();
    let mut build = run(&sb, &[]);
    assert_eq!(build.wait(), Some(0), "{}", build.stderr());
    let kills = events(&sb, "watchdog.kill");
    assert_eq!(kills.len(), 1, "{kills:?}");
    assert!(kills[0]["diag"].is_null(), "{kills:?}");
    assert_eq!(
        fs::read_dir(&elsewhere).unwrap().count(),
        0,
        "written through the link"
    );
}

#[test]
fn capture_files_are_new_capped_and_never_through_a_link_or_a_fifo() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let d = ferric::fsat::Dir::open(&root).unwrap();
    // Capped, with a note.
    ferric::watchdog::write_capture(&d, "big.txt", &[b'x'; 100], 10).unwrap();
    let big = fs::read_to_string(root.join("big.txt")).unwrap();
    assert!(
        big.starts_with("xxxxxxxxxx\n[ferric: cut at 10 bytes of 100]"),
        "{big}"
    );
    // An existing file is never truncated or replaced.
    fs::write(root.join("old.txt"), "keep").unwrap();
    assert!(ferric::watchdog::write_capture(&d, "old.txt", b"new", 10).is_err());
    assert_eq!(fs::read_to_string(root.join("old.txt")).unwrap(), "keep");
    // A symlink is never followed.
    fs::write(root.join("target.txt"), "keep").unwrap();
    std::os::unix::fs::symlink(root.join("target.txt"), root.join("link.txt")).unwrap();
    assert!(ferric::watchdog::write_capture(&d, "link.txt", b"new", 10).is_err());
    assert_eq!(fs::read_to_string(root.join("target.txt")).unwrap(), "keep");
    // A FIFO is refused without blocking.
    let fifo = std::ffi::CString::new(root.join("fifo").to_str().unwrap()).unwrap();
    // SAFETY: a valid path.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let (done, wait) = std::sync::mpsc::channel();
    let d2 = ferric::fsat::Dir::open(&root).unwrap();
    std::thread::spawn(move || {
        let _ = done.send(ferric::watchdog::write_capture(&d2, "fifo", b"x", 10).is_err());
    });
    assert_eq!(
        wait.recv_timeout(Duration::from_secs(5)),
        Ok(true),
        "blocked on a FIFO"
    );
}

#[test]
fn only_the_newest_captures_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    for ms in 1..=15 {
        fs::create_dir_all(root.join(format!("{ms}-100"))).unwrap();
        fs::write(root.join(format!("{ms}-100/log.txt")), "x").unwrap();
    }
    fs::create_dir_all(root.join(".sample-1-2-abc")).unwrap();
    let d = ferric::fsat::Dir::open(&root).unwrap();
    ferric::watchdog::prune_captures(&d, ferric::watchdog::CAPTURES_KEPT).unwrap();
    let mut left: Vec<String> = fs::read_dir(&root)
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    left.sort_by_key(|n| n.split('-').next().unwrap().parse::<u64>().unwrap_or(0));
    // Another build's entry (a name that isn't a capture) is never touched.
    assert!(left.iter().any(|n| n == ".sample-1-2-abc"), "{left:?}");
    left.retain(|n| !n.starts_with('.'));
    assert_eq!(left.len(), ferric::watchdog::CAPTURES_KEPT, "{left:?}");
    assert_eq!(left[0], "6-100", "{left:?}");
}

#[test]
fn a_helpers_output_is_bounded_and_its_pipe_close_on_exec() {
    // The bound the sample report goes through: over the cap is an error
    // (and the helper is killed by its identity), under it the bytes.
    let big = ferric::watchdog::run_bounded(
        "/bin/sh",
        &["-c", "head -c 3000000 /dev/zero"],
        Duration::from_secs(10),
        1 << 20,
    );
    assert!(big.is_err(), "over the cap was kept");
    let small =
        ferric::watchdog::run_bounded("/bin/echo", &["hi"], Duration::from_secs(10), 1 << 20)
            .unwrap();
    assert_eq!(small, b"hi\n");
    let (read, write) = ferric::watchdog::helper_pipe().unwrap();
    for fd in [
        std::os::fd::AsRawFd::as_raw_fd(&read),
        std::os::fd::AsRawFd::as_raw_fd(&write),
    ] {
        // SAFETY: a valid descriptor.
        let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
        assert!(
            flags & libc::FD_CLOEXEC != 0,
            "a helper pipe end isn't close-on-exec"
        );
    }
}

#[test]
fn the_reaper_leaves_a_reserved_helper_until_it_is_released() {
    use std::os::unix::process::CommandExt as _;
    // A reserved child that exits stays unreaped (its pid its own) while
    // the reaper waits for the root; once released, it can be reaped. In
    // its own process: the reaper reaps any child, other tests' included.
    if std::env::var_os("FERRIC_TEST_REAPER_CHILD").is_none() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "the_reaper_leaves_a_reserved_helper_until_it_is_released",
                "--nocapture",
            ])
            .env("FERRIC_TEST_REAPER_CHILD", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        return;
    }
    let (helper, ()) = ferric::launch::spawn_reserved(|| {
        let child = std::process::Command::new("/usr/bin/true").spawn()?;
        let pid = i32::try_from(child.id()).unwrap();
        std::mem::forget(child);
        Ok((pid, ()))
    })
    .unwrap()
    .unwrap();
    let root = std::process::Command::new("/bin/sh")
        .args(["-c", "exec /bin/sleep 1"])
        .process_group(0)
        .spawn()
        .unwrap();
    let root_pid = i32::try_from(root.id()).unwrap();
    std::mem::forget(root);
    ferric::launch::wait_root(root_pid, None, &mut || {}).unwrap();
    // SAFETY: an all-zero siginfo_t is a valid buffer; our own child.
    let still_there = unsafe {
        let mut info: libc::siginfo_t = std::mem::zeroed();
        libc::waitid(
            libc::P_PID,
            libc::id_t::try_from(helper).unwrap(),
            &mut info,
            libc::WEXITED | libc::WNOWAIT | libc::WNOHANG,
        ) == 0
    };
    assert!(still_there, "the reaper reaped a reserved helper");
    ferric::launch::release(helper);
    // SAFETY: our own children.
    unsafe {
        let mut status = 0;
        libc::waitpid(helper, &mut status, 0);
        libc::waitpid(root_pid, &mut status, 0);
    }
}

#[test]
fn quiescing_waits_for_a_held_helper_and_stops_new_ones() {
    // Its own process: quiescing closes helpers for good.
    if std::env::var_os("FERRIC_TEST_QUIESCE_CHILD").is_none() {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "quiescing_waits_for_a_held_helper_and_stops_new_ones",
                "--nocapture",
            ])
            .env("FERRIC_TEST_QUIESCE_CHILD", "1")
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stdout)
        );
        return;
    }
    // A real child of the test, reserved (never a made-up pid).
    let (pid, mut child) = ferric::launch::spawn_reserved(|| {
        let child = std::process::Command::new("/bin/sleep").arg("30").spawn()?;
        Ok((i32::try_from(child.id()).unwrap(), child))
    })
    .unwrap()
    .unwrap();
    let released = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(300));
        ferric::launch::release(pid);
    });
    let started = std::time::Instant::now();
    assert!(ferric::launch::quiesce_helpers(Duration::from_secs(5)));
    assert!(
        started.elapsed() >= Duration::from_millis(250),
        "didn't wait for the held helper"
    );
    released.join().unwrap();
    // After quiescing no helper starts: the spawn never even runs.
    let ran = std::sync::atomic::AtomicBool::new(false);
    let after = ferric::launch::spawn_reserved(|| -> std::io::Result<(i32, ())> {
        ran.store(true, std::sync::atomic::Ordering::SeqCst);
        Err(std::io::Error::other("never started"))
    });
    assert!(after.is_none(), "a helper started after quiescing");
    assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
    // The real child, ended by its exact pid.
    let _ = ferric::sig::kill_child(&mut child);
    let _ = child.wait();
}

/// The fake Kache for [`a_cancel_never_reaches_the_verified_kache_daemon_through_adoption`]:
/// a copy of this test binary, run as `kache daemon run` (see `daemon_entry`).
fn fake_kache(sb: &Sandbox) -> std::path::PathBuf {
    let kache = sb.root.join("tools/kache");
    fs::create_dir_all(kache.parent().unwrap()).unwrap();
    fs::copy(std::env::current_exe().unwrap(), &kache).unwrap();
    kache
}

/// The fake Kache daemon (as in tests/cancel.rs): with `FERRIC_TEST_DAEMON`
/// set, record a fresh `daemon.state.json` naming this process, record the
/// pid, then sleep (120 s: longer than any wait of the test that starts
/// it, which records its identity and ends it). A no-op in a normal test
/// run.
#[test]
fn daemon_entry() {
    let Some(_mode) = std::env::var_os("FERRIC_TEST_DAEMON") else {
        return;
    };
    let dir = std::path::PathBuf::from(std::env::var_os("DIR").unwrap());
    let state = std::env::var_os("STATE").unwrap();
    let record = format!(
        r#"{{"pid":{},"build_epoch":1,"phase":"ready","updated_at_ms":{}}}"#,
        std::process::id(),
        common::now_ms()
    );
    fs::write(state, record).unwrap();
    fs::write(dir.join("main"), std::process::id().to_string()).unwrap();
    std::thread::sleep(Duration::from_secs(120));
}

#[test]
fn a_cancel_never_reaches_the_verified_kache_daemon_through_adoption() {
    // The first attempt starts the (verified) Kache daemon, then hangs and
    // is killed. The rerun runs; before it adopts the first attempt's
    // processes, the user cancels. The daemon is never adopted, so the
    // cancel never reaches it.
    let sb = Sandbox::new(
        1,
        r#"echo run >> "$LOG"
if [ ! -e "$MARK" ]; then
  : > "$MARK"
  perl -e 'use POSIX; POSIX::setsid(); exec $ENV{K}, "daemon", "run", "--exact", "daemon_entry", "--nocapture", "--test-threads=1"' &
  while [ ! -e "$DIR/main" ]; do sleep 0.1; done
  "$FERRIC" __test-spawn-suspended /bin/sleep 60
  exit $?
fi
trap '' TERM
sleep 20"#,
    );
    let kache = fake_kache(&sb);
    sb.kache_on(&kache);
    let mut text = fs::read_to_string(sb.home().config_path()).unwrap();
    text.push_str("[watchdog]\nstall_s = 1\n");
    sb.config(&text);
    let _monitor = trusted_clear(&sb);
    let dir = sb.root.join("daemon");
    fs::create_dir_all(&dir).unwrap();
    let state = sb.home().kache_runtime().join("daemon.state.json");
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("rerun.before-adopt:{}", pauses.display());
    let mut build = run(
        &sb,
        &[
            ("FERRIC_KACHE", "1"),
            ("K", kache.to_str().unwrap()),
            ("FERRIC_TEST_DAEMON", "daemon"),
            ("DIR", dir.to_str().unwrap()),
            ("STATE", state.to_str().unwrap()),
            ("FERRIC_TEST_PAUSE", &spec),
        ],
    );
    // The daemon is recorded by identity as soon as its pid file appears,
    // and only as the fake `kache` copy: its identity is read before and
    // after its executable is checked.
    let kache_id = {
        let meta = fs::metadata(&kache).unwrap();
        (
            std::os::unix::fs::MetadataExt::dev(&meta),
            std::os::unix::fs::MetadataExt::ino(&meta),
        )
    };
    let daemon_of = || {
        let pid = common::read_pid(&dir.join("main"))?;
        let before = common::found(pid)?;
        let is_kache = ferric::procinfo::exe_id(pid) == Some(kache_id);
        (is_kache && common::found(pid) == Some(before)).then_some(before)
    };
    let mut daemon_id = None;
    assert!(
        wait_until(Duration::from_secs(30), || {
            daemon_id = daemon_of();
            daemon_id.is_some()
        }),
        "the fake Kache daemon never started"
    );
    let daemon_id = daemon_id.unwrap();
    let daemon = daemon_id.pid;
    let _cleanup = common::KillPids::of(vec![daemon_id]);
    assert!(
        wait_until(Duration::from_secs(40), || pauses
            .join("rerun.before-adopt.reached")
            .exists()),
        "no rerun: {}",
        stage(&sb, "rerun.before-adopt")
    );
    assert!(ferric::procinfo::alive(daemon));
    build.signal(libc::SIGTERM);
    std::thread::sleep(Duration::from_millis(500));
    fs::write(pauses.join("rerun.before-adopt.go"), "").unwrap();
    std::thread::sleep(Duration::from_secs(2));
    assert!(
        ferric::procinfo::alive(daemon),
        "the verified Kache daemon got the cancel"
    );
    build.kill_group();
    let _ = build.wait();
}

#[test]
fn a_build_that_dies_by_a_signal_still_quiesces_the_helpers() {
    // The shim re-raises the build's signal and ends: no helper may stay
    // held, so it quiesces them first.
    // The build child writes its pid, then becomes `/bin/sleep`; the test
    // kills it by identity (no kill command in a script).
    let sb = Sandbox::new(
        1,
        r#"echo $$ > "$LOG.pid"; echo run >> "$LOG"; exec /bin/sleep 30"#,
    );
    sb.config("[watchdog]\nstall_s = 1\n");
    let trace = sb.root.join("trace");
    let mut build = sb.cargo(
        &["build"],
        &[("FERRIC_TEST_TRACE", trace.to_str().unwrap())],
    );
    let pidfile = std::path::PathBuf::from(format!("{}.pid", sb.log().display()));
    assert!(
        wait_until(Duration::from_secs(15), || sb
            .log_lines()
            .contains(&"run".to_owned())),
        "the build never ran"
    );
    // The shim's own child, running `/bin/sleep`: its identity is read
    // before and after those checks, so they are on that process.
    let shim = build.pgid;
    let build_child = || {
        let pid = common::read_pid(&pidfile)?;
        let before = common::found(pid)?;
        let sleeps = ferric::procinfo::exe(pid).is_some_and(|e| e.ends_with("sleep"));
        (sleeps && before.ppid == shim && common::found(pid) == Some(before)).then_some(before)
    };
    let mut root = None;
    assert!(
        wait_until(Duration::from_secs(5), || {
            root = build_child();
            root.is_some()
        }),
        "the build child never became /bin/sleep"
    );
    let root = root.unwrap();
    assert!(
        common::send(&root, libc::SIGKILL),
        "the build child got no SIGKILL"
    );
    assert_eq!(
        build.wait(),
        Some(128 + libc::SIGKILL),
        "{}",
        build.stderr()
    );
    let text = fs::read_to_string(&trace).unwrap_or_default();
    assert!(
        text.contains("helpers.quiesced"),
        "no quiesce before the re-raise:\n{text}"
    );
}

/// Runs the test `name` again in its own process (quiescing helpers is for
/// good), and checks that it passed there.
fn in_own_process(name: &str, flag: &str) -> bool {
    if std::env::var_os(flag).is_some() {
        return false;
    }
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", name, "--nocapture"])
        .env(flag, "1")
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    true
}

#[test]
fn at_the_deadline_a_held_helper_is_killed_by_its_reservation() {
    if in_own_process(
        "at_the_deadline_a_held_helper_is_killed_by_its_reservation",
        "FERRIC_TEST_QUIESCE_KILL",
    ) {
        return;
    }
    // A held (stopped) reserved child that is never let go.
    let (pid, ()) = ferric::launch::spawn_reserved(|| {
        let child = std::process::Command::new("/bin/sleep").arg("30").spawn()?;
        let pid = i32::try_from(child.id()).unwrap();
        std::mem::forget(child);
        // The test's own unreaped child.
        let _ = ferric::sig::kill_own_child(pid, libc::SIGSTOP);
        Ok((pid, ()))
    })
    .unwrap()
    .unwrap();
    // If an assert below fails first, the stopped child is still killed
    // (it is the test's own unreaped child) and reaped.
    let guard = OwnChild(pid);
    assert!(ferric::launch::quiesce_helpers(Duration::from_millis(300)));
    let status = guard.reap();
    assert!(
        libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGKILL,
        "{status}"
    );
}

#[test]
fn quiescing_never_blocks_on_a_spawn_in_progress() {
    if in_own_process(
        "quiescing_never_blocks_on_a_spawn_in_progress",
        "FERRIC_TEST_QUIESCE_BUSY",
    ) {
        return;
    }
    // A spawn of a real child holds the registry for 2 s; a 300 ms quiesce
    // still returns by its deadline (never a made-up pid: the child is
    // real). The spawn ends after the shim began to exit, so it kills its
    // own new helper and reserves nothing.
    let spawned = std::sync::Arc::new(std::sync::atomic::AtomicI32::new(0));
    let seen = std::sync::Arc::clone(&spawned);
    let spawning = std::thread::spawn(move || {
        ferric::launch::spawn_reserved(|| {
            let child = std::process::Command::new("/bin/sleep").arg("30").spawn()?;
            let pid = i32::try_from(child.id()).unwrap();
            seen.store(pid, std::sync::atomic::Ordering::SeqCst);
            std::mem::forget(child);
            std::thread::sleep(Duration::from_secs(2));
            Ok((pid, ()))
        })
        .is_none()
    });
    std::thread::sleep(Duration::from_millis(100));
    let started = std::time::Instant::now();
    let quiet = ferric::launch::quiesce_helpers(Duration::from_millis(300));
    assert!(
        started.elapsed() < Duration::from_millis(1_500),
        "{:?}",
        started.elapsed()
    );
    assert!(!quiet, "a busy registry read as quiet");
    let pid = spawned.load(std::sync::atomic::Ordering::SeqCst);
    assert!(pid > 1, "no real child was spawned");
    // If an assert below fails first, the child is still killed and reaped.
    let guard = OwnChild(pid);
    assert!(
        spawning.join().unwrap(),
        "a helper spawned during the exit was reserved"
    );
    let status = guard.reap();
    assert!(
        libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGKILL,
        "the helper spawned during the exit wasn't killed: {status}"
    );
}

/// A test's own child, known by its pid only while it is unreaped: the
/// drop kills it (through the guard, which refuses anything but this
/// process's unreaped child) and reaps it, unless [`OwnChild::reap`] did.
struct OwnChild(i32);

impl OwnChild {
    /// Reaps the child (blocking) and returns its wait status.
    fn reap(self) -> i32 {
        let mut status = 0;
        // SAFETY: the test's own child, reaped once (the drop is skipped).
        unsafe {
            libc::waitpid(self.0, &mut status, 0);
        }
        std::mem::forget(self);
        status
    }
}

impl Drop for OwnChild {
    fn drop(&mut self) {
        let _ = ferric::sig::kill_own_child(self.0, libc::SIGKILL);
        let mut status = 0;
        // SAFETY: the test's own child, reaped once.
        unsafe {
            libc::waitpid(self.0, &mut status, 0);
        }
    }
}

#[test]
fn a_held_helper_excludes_an_inheritable_lock_descriptor() {
    use std::os::fd::AsRawFd as _;

    if in_own_process(
        "a_held_helper_excludes_an_inheritable_lock_descriptor",
        "FERRIC_TEST_HELPER_LOCK",
    ) {
        return;
    }
    let file = tempfile::NamedTempFile::new().unwrap();
    let probe = file.reopen().unwrap();
    let owner = file.into_file();
    owner.try_lock().unwrap();
    let fd = owner.as_raw_fd();
    assert!(fd > 2);
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFD) };
    assert!(flags >= 0);
    let inheritable = flags & !libc::FD_CLOEXEC;
    assert_eq!(unsafe { libc::fcntl(fd, libc::F_SETFD, inheritable) }, 0);
    assert_eq!(unsafe { libc::fcntl(fd, libc::F_GETFD) }, inheritable);

    let (pid, _stdout) = ferric::watchdog::spawn_held("/bin/sleep", &["60"]).unwrap();
    let _child = OwnChild(pid);
    let ident = common::found(pid).unwrap();
    let duplicate = owner.try_clone().unwrap();
    drop(owner);
    assert!(matches!(
        probe.try_lock(),
        Err(fs::TryLockError::WouldBlock)
    ));
    drop(duplicate);
    probe.try_lock().unwrap();
    assert!(ferric::procinfo::running(pid, ident.start));
    probe.unlock().unwrap();
}

#[test]
fn a_helper_pipe_waits_for_a_build_fork() {
    // The build's fork and a helper pipe's creation (until both ends are
    // close-on-exec) exclude each other.
    use std::sync::mpsc::{RecvTimeoutError, sync_channel};

    let guard = ferric::launch::fork_lock();
    let (ready, start) = sync_channel(0);
    let (send, result) = sync_channel(1);
    let worker = std::thread::spawn(move || {
        ready.send(()).unwrap();
        send.send(ferric::watchdog::helper_pipe()).unwrap();
    });
    let limit = Duration::from_secs(10);
    start.recv_timeout(limit).unwrap();
    let blocked = result.recv_timeout(Duration::from_millis(200));
    drop(guard);
    assert!(matches!(blocked, Err(RecvTimeoutError::Timeout)));
    let _pipe = result.recv_timeout(limit).unwrap().unwrap();
    worker.join().unwrap();
}

#[test]
fn a_held_helper_dies_with_the_shim_that_held_it() {
    // A shim that exits while a helper is still held (a spawn in
    // progress at its exit) leaves no stopped helper behind. A stand-in
    // shim (this test binary, in its own process) spawns a held helper (a
    // real `/bin/sleep`), then exits without letting it go. The helper
    // leads its own process group, which the exit orphans with a stopped
    // member, so the kernel ends it (SIGHUP, POSIX). The test sends no
    // signal to it; its clean-up is by identity, recorded while the
    // stand-in still holds it.
    if let Some(dir) = std::env::var_os("FERRIC_TEST_HELD_ORPHAN") {
        let dir = std::path::PathBuf::from(dir);
        let (pid, _stdout) = ferric::watchdog::spawn_held("/bin/sleep", &["60"]).unwrap();
        fs::write(dir.join("pid"), pid.to_string()).unwrap();
        assert!(
            wait_until(Duration::from_secs(20), || dir.join("go").exists()),
            "no go"
        );
        // Exit at once, holding the helper (no reap, no clean-up).
        std::process::exit(0);
    }
    let dir = tempfile::tempdir().unwrap();
    let mut stand_in = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "a_held_helper_dies_with_the_shim_that_held_it",
            "--nocapture",
        ])
        .env("FERRIC_TEST_HELD_ORPHAN", dir.path())
        .stdout(std::process::Stdio::null())
        .spawn()
        .unwrap();
    let stand_in_pid = i32::try_from(stand_in.id()).unwrap();
    // The helper, by identity, checked to be the stand-in's own child
    // running `/bin/sleep` (identity read before and after the checks).
    let helper_of = || {
        let pid = common::read_pid(&dir.path().join("pid"))?;
        let before = common::found(pid)?;
        let sleeps = ferric::procinfo::exe(pid).is_some_and(|e| e.ends_with("sleep"));
        (sleeps && before.ppid == stand_in_pid && common::found(pid) == Some(before))
            .then_some(before)
    };
    let mut helper = None;
    let found = wait_until(Duration::from_secs(20), || {
        helper = helper_of();
        helper.is_some()
    });
    if !found {
        let _ = ferric::sig::kill_child(&mut stand_in);
        let _ = stand_in.wait();
        panic!("the stand-in never held a helper");
    }
    let helper = helper.unwrap();
    let _cleanup = common::KillPids::of(vec![helper]);
    assert_eq!(
        ferric::procinfo::pgid(helper.pid),
        Some(helper.pid),
        "the held helper doesn't lead its own process group"
    );
    fs::write(dir.path().join("go"), "").unwrap();
    assert!(stand_in.wait().unwrap().success());
    // Gone (launchd reaps it), or its pid now names another process.
    assert!(
        wait_until(Duration::from_secs(10), || matches!(
            ferric::procinfo::status(helper.pid, helper.start),
            ferric::procinfo::Status::Gone | ferric::procinfo::Status::Mismatch
        )),
        "the held helper outlived the shim that held it"
    );
}
