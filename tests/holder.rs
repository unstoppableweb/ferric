use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

const MODE_ENV: &str = "FERRIC_HOLDER_TEST_MODE";
const READY_ENV: &str = "FERRIC_HOLDER_TEST_READY";
const LOCK_ENV: &str = "FERRIC_HOLDER_TEST_LOCK";
const MARKER_ENV: &str = "FERRIC_HOLDER_TEST_MARKER";

#[test]
fn shim_child_entrypoint() {
    let Ok(mode) = std::env::var(MODE_ENV) else {
        return;
    };
    let lock_path = PathBuf::from(std::env::var_os(LOCK_ENV).unwrap());
    let ready_path = PathBuf::from(std::env::var_os(READY_ENV).unwrap());
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(lock_path)
        .unwrap();
    lock_file.try_lock().unwrap();
    let mut holder = HolderGuard::new(
        ferric::holder::spawn(Path::new(env!("CARGO_BIN_EXE_ferric")), &[&lock_file]).unwrap(),
    );

    let (program, args): (&Path, Vec<OsString>) = match mode.as_str() {
        "registered" => (Path::new("/bin/sleep"), vec![OsString::from("30")]),
        "blocked" => {
            let marker = std::env::var_os(MARKER_ENV).unwrap();
            (
                Path::new("/bin/sh"),
                vec![
                    OsString::from("-c"),
                    OsString::from(format!("printf ran > '{}'", marker.to_string_lossy())),
                ],
            )
        }
        _ => panic!("unknown child mode {mode}"),
    };
    let env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    let prepared = ferric::launch::prepare(
        program,
        OsStr::new("test-child"),
        &args,
        &env,
        &[lock_file.as_raw_fd()],
        None,
    )
    .unwrap();
    let blocked = ferric::launch::fork_blocked(&prepared).unwrap();
    let build_pid = blocked.pid;
    let _build = PidChild::new(build_pid);
    if mode == "registered" {
        let start = ferric::procinfo::start_time(build_pid).expect("build child start time");
        holder.register(build_pid, start).unwrap();
        blocked.go().unwrap();
    }

    let ready_temp = ready_path.with_extension("tmp");
    let mut ready = File::create(&ready_temp).unwrap();
    writeln!(ready, "{} {build_pid}", std::process::id()).unwrap();
    ready.flush().unwrap();
    drop(ready);
    fs::rename(ready_temp, ready_path).unwrap();
    thread::sleep(Duration::from_secs(30));
}

const PROTO_ENV: &str = "FERRIC_HOLDER_TEST_PROTO";

/// Runs in a child test process (see `protocol_child`), so the bounds it
/// sets through the environment never reach other tests. Writes `ok`, or
/// what went wrong, to the file named by `READY_ENV`.
#[test]
fn protocol_child_entrypoint() {
    let Ok(mode) = std::env::var(PROTO_ENV) else {
        return;
    };
    let report = PathBuf::from(std::env::var_os(READY_ENV).unwrap());
    let temp = tempfile::tempdir().unwrap();
    let lock = temp.path().join("slot");
    let lock_file = open_locked(&lock);
    if mode == "setup-error" {
        // Setting up the holder's pipe fails (injected) and its kill is
        // skipped (injected): the holder lives on, reading its open stdin.
        // The reap must still give up in time, and spawn must fail.
        let started = Instant::now();
        let result = ferric::holder::spawn(Path::new(env!("CARGO_BIN_EXE_ferric")), &[&lock_file]);
        let took = started.elapsed();
        let outcome = match result {
            Err(_) if took < Duration::from_secs(6) => "ok".to_owned(),
            other => format!("{:?} after {took:?}", other.map(|h| h.process_id())),
        };
        fs::write(report, outcome).unwrap();
        return;
    }
    let mut holder =
        ferric::holder::spawn(Path::new(env!("CARGO_BIN_EXE_ferric")), &[&lock_file]).unwrap();
    // From here only the holder keeps the lock: `is_locked` shows its hold.
    drop(lock_file);
    let holder_pid = i32::try_from(holder.process_id()).unwrap();
    // By identity: the release below can reap it, so its pid alone could
    // name another process afterwards.
    let holder_id = ferric::procinfo::ident(holder_pid).unwrap().unwrap();
    // The parent kills it if this process hangs (the failure under test).
    fs::write(report.with_extension("holder"), holder_pid.to_string()).unwrap();
    let me = i32::try_from(std::process::id()).unwrap();
    holder
        .register(me, ferric::procinfo::start_time(me).unwrap())
        .unwrap();
    let _ = ferric::procinfo::signal(&holder_id, libc::SIGSTOP);
    let outcome = match mode.as_str() {
        "stopped-writes" => {
            // Each request is under the size limit, but together they are
            // more than any pipe buffer: a blocking write would stall on the
            // stopped holder. Every request must end in time instead.
            let long = temp.path().join("t".repeat(30_000));
            let window = ferric::holder::SeedWindow {
                index: 0,
                log: temp.path().join("kache.log"),
                offset: 0,
                target: long.clone(),
                raw: long,
                cap_ms: 60_000,
            };
            let mut outcome = String::from("ok");
            for round in 0..4 {
                let started = Instant::now();
                let result = holder.seedwatch(&window);
                let took = started.elapsed();
                if !matches!(&result, Err(e) if e.kind() == io::ErrorKind::TimedOut)
                    || took > Duration::from_secs(3)
                {
                    outcome = format!("round {round}: {result:?} after {took:?}");
                    break;
                }
            }
            drop(holder.disconnect());
            outcome
        }
        "unkillable-release" => {
            // The kill is skipped (injected): the holder stays stopped, and
            // the release must still return, bounded, with the lock kept.
            let started = Instant::now();
            let result = holder.release();
            let took = started.elapsed();
            if result.is_ok() || took > Duration::from_secs(6) {
                format!("{result:?} after {took:?}")
            } else if !is_locked(&lock) {
                "the lock was freed while the holder lived".to_owned()
            } else {
                "ok".to_owned()
            }
        }
        _ => panic!("unknown protocol mode {mode}"),
    };
    let _ = ferric::procinfo::signal(&holder_id, libc::SIGKILL);
    fs::write(report, outcome).unwrap();
}

/// Runs `protocol_child_entrypoint` in `mode` with `envs`, and returns its
/// report. It must finish within 15 s: a hang is the failure under test.
fn protocol_child(mode: &str, envs: &[(&str, &str)]) -> String {
    let temp = tempfile::tempdir().unwrap();
    let report = temp.path().join("report");
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", "protocol_child_entrypoint", "--nocapture"])
        .env(PROTO_ENV, mode)
        .env(READY_ENV, &report);
    for (k, v) in envs {
        command.env(k, v);
    }
    let mut child = ChildGuard::new(command.spawn().unwrap());
    let deadline = Instant::now() + Duration::from_secs(15);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() >= deadline {
            // Its holder outlives it, stopped: kill that too, by identity,
            // and only while it is still the child's (the child still runs).
            let child_pid = i32::try_from(child.child.id()).unwrap_or(0);
            if let Ok(pid) = fs::read_to_string(report.with_extension("holder"))
                && let Ok(pid) = pid.trim().parse::<i32>()
                && let Ok(Some(holder)) = ferric::procinfo::ident(pid)
                && holder.ppid == child_pid
            {
                let _ = ferric::procinfo::signal(&holder, libc::SIGKILL);
            }
            panic!("the holder protocol blocked past its bounds ({mode})");
        }
        thread::sleep(Duration::from_millis(20));
    }
    fs::read_to_string(report).unwrap_or_else(|_| format!("{mode}: no report"))
}

#[test]
fn a_stopped_holder_never_blocks_a_request_write() {
    assert_eq!(
        protocol_child("stopped-writes", &[("FERRIC_TEST_HOLDER_REPLY_MS", "1500")]),
        "ok"
    );
}

#[test]
fn a_holder_that_cannot_exit_after_its_kill_never_hangs_release() {
    assert_eq!(
        protocol_child(
            "unkillable-release",
            &[
                ("FERRIC_TEST_HOLDER_REPLY_MS", "1500"),
                ("FERRIC_TEST_FAULT", "holder-unkillable"),
            ]
        ),
        "ok"
    );
}

#[test]
fn a_holder_setup_error_never_hangs_its_reap() {
    assert_eq!(
        protocol_child(
            "setup-error",
            &[(
                "FERRIC_TEST_FAULT",
                "holder-nonblock-error,holder-unkillable"
            )],
        ),
        "ok"
    );
}

#[test]
fn a_request_over_the_size_limit_is_refused_before_it_is_sent() {
    let temp = tempfile::tempdir().unwrap();
    let lock = temp.path().join("slot");
    let lock_file = open_locked(&lock);
    let mut holder = HolderGuard::new(
        ferric::holder::spawn(Path::new(env!("CARGO_BIN_EXE_ferric")), &[&lock_file]).unwrap(),
    );
    let pid = i32::try_from(std::process::id()).unwrap();
    holder
        .register(pid, ferric::procinfo::start_time(pid).unwrap())
        .unwrap();
    let long = temp.path().join("t".repeat(ferric::holder::MAX_MESSAGE));
    let window = ferric::holder::SeedWindow {
        index: 0,
        log: temp.path().join("kache.log"),
        offset: 0,
        target: long.clone(),
        raw: long,
        cap_ms: 60_000,
    };
    let refused = holder.holder.as_mut().unwrap().seedwatch(&window);
    assert!(
        matches!(&refused, Err(e) if e.kind() == io::ErrorKind::InvalidInput),
        "{refused:?}"
    );
    // Nothing was sent: the holder still answers and releases normally.
    release_with_deadline(holder.take(), Duration::from_secs(2)).unwrap();
    drop(lock_file);
    wait_unlocked(&lock, Duration::from_secs(5));
}

#[test]
fn holder_keeps_lock_past_shim() {
    let temp = tempfile::tempdir().unwrap();
    let lock = temp.path().join("slot");
    let ready = temp.path().join("ready");
    let mut shim = start_shim("registered", &lock, &ready, None);
    let (shim_pid, build_pid) = wait_ready(&mut shim, &ready);
    let build = PidGuard::new(build_pid);

    // The shim fixture is this test's own child.
    assert_eq!(u32::try_from(shim_pid).ok(), Some(shim.child.id()));
    assert!(ferric::sig::kill_child(&mut shim.child).is_ok());
    shim.wait_timeout(Duration::from_secs(2)).unwrap();
    assert!(
        is_locked(&lock),
        "holder should retain the slot while child runs"
    );

    build.stop();
    wait_unlocked(&lock, Duration::from_secs(5));
}

#[test]
fn shim_killed_before_go_closes_child_and_releases_lock() {
    let temp = tempfile::tempdir().unwrap();
    let lock = temp.path().join("slot");
    let ready = temp.path().join("ready");
    let marker = temp.path().join("exec-marker");
    let mut shim = start_shim("blocked", &lock, &ready, Some(&marker));
    let (shim_pid, build_pid) = wait_ready(&mut shim, &ready);
    let build = PidGuard::new(build_pid);

    // The shim fixture is this test's own child.
    assert_eq!(u32::try_from(shim_pid).ok(), Some(shim.child.id()));
    assert!(ferric::sig::kill_child(&mut shim.child).is_ok());
    shim.wait_timeout(Duration::from_secs(2)).unwrap();
    wait_unlocked(&lock, Duration::from_secs(5));
    wait_dead(build_pid, Duration::from_secs(5));
    assert!(!marker.exists(), "blocked child must not exec its program");
    drop(build);
}

#[test]
fn repeated_launches_and_failed_exec() {
    const REPORT: &str = "FERRIC_HOLDER_LAUNCH_REPORT";
    let Some(report) = std::env::var_os(REPORT) else {
        let temp = tempfile::tempdir().unwrap();
        let report = temp.path().join("completed");
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "repeated_launches_and_failed_exec",
                "--test-threads=1",
            ])
            .env(REPORT, &report);
        let mut child = ChildGuard::new(command.spawn().unwrap());
        let status = child.wait_timeout(Duration::from_secs(30)).unwrap();
        assert!(status.success(), "launch test exited with {status}");
        assert!(report.is_file(), "launch test did not finish");
        return;
    };
    let started = Instant::now();
    let deadline = started + Duration::from_secs(20);
    let mut holder = HolderGuard::new(
        ferric::holder::spawn(Path::new(env!("CARGO_BIN_EXE_ferric")), &[]).unwrap(),
    );
    for _ in 0..50 {
        assert!(Instant::now() < deadline, "50 launches exceeded 20 seconds");
        let prepared = prepare_command(Path::new("/bin/sh"), "sh", &["-c", "exit 3"]);
        let blocked = ferric::launch::fork_blocked(&prepared).unwrap();
        let mut child = PidChild::new(blocked.pid);
        holder.register(child.pid, child.start).unwrap();
        blocked.go().unwrap();
        let remaining = deadline.saturating_duration_since(Instant::now());
        assert_eq!(
            child.wait_timeout(remaining).unwrap(),
            ferric::launch::Exit::Code(3)
        );
    }

    let missing = Path::new("/ferric-test-path-that-does-not-exist");
    let prepared = prepare_command(missing, "missing", &[]);
    let blocked = ferric::launch::fork_blocked(&prepared).unwrap();
    let mut child = PidChild::new(blocked.pid);
    holder.register(child.pid, child.start).unwrap();
    let ferric::launch::GoError::Exec(error) = blocked.go().unwrap_err() else {
        panic!("a missing program must fail at exec");
    };
    assert_eq!(error.raw_os_error(), Some(libc::ENOENT));
    assert_eq!(
        child
            .wait_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap(),
        ferric::launch::Exit::Code(126)
    );
    let mut holder_child = holder.disconnect();
    holder_child
        .wait_timeout(deadline.saturating_duration_since(Instant::now()))
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(20));
    File::create_new(report).unwrap();
}

#[test]
fn holder_ignores_live_unrelated_shim_pid() {
    let temp = tempfile::tempdir().unwrap();
    let lock = temp.path().join("slot");
    let lock_file = open_locked(&lock);
    let mut holder = HolderGuard::new(
        ferric::holder::spawn(Path::new(env!("CARGO_BIN_EXE_ferric")), &[&lock_file]).unwrap(),
    );
    let prepared = prepare_command_with_fds(
        Path::new("/bin/sleep"),
        "sleep",
        &["1"],
        &[lock_file.as_raw_fd()],
    );
    let blocked = ferric::launch::fork_blocked(&prepared).unwrap();
    let mut build = PidChild::new(blocked.pid);
    holder.register(build.pid, build.start).unwrap();
    blocked.go().unwrap();
    drop(lock_file);
    let mut holder_child = holder.disconnect();

    assert_eq!(
        build.wait_timeout(Duration::from_secs(4)).unwrap(),
        ferric::launch::Exit::Code(0)
    );
    wait_unlocked(&lock, Duration::from_secs(5));
    holder_child.wait_timeout(Duration::from_secs(5)).unwrap();
}

#[test]
fn holder_treats_zombie_child_as_gone() {
    let temp = tempfile::tempdir().unwrap();
    let lock = temp.path().join("slot");
    let lock_file = open_locked(&lock);
    let mut holder = HolderGuard::new(
        ferric::holder::spawn(Path::new(env!("CARGO_BIN_EXE_ferric")), &[&lock_file]).unwrap(),
    );
    let prepared = prepare_command_with_fds(
        Path::new("/bin/sh"),
        "sh",
        &["-c", "exit 0"],
        &[lock_file.as_raw_fd()],
    );
    let blocked = ferric::launch::fork_blocked(&prepared).unwrap();
    let mut build = PidChild::new(blocked.pid);
    holder.register(build.pid, build.start).unwrap();
    blocked.go().unwrap();
    wait_zombie(build.pid, Duration::from_secs(5));
    drop(lock_file);
    let mut holder_child = holder.disconnect();

    wait_unlocked(&lock, Duration::from_secs(5));
    assert!(ferric::procinfo::is_zombie(build.pid));
    holder_child.wait_timeout(Duration::from_secs(5)).unwrap();
    assert!(ferric::procinfo::is_zombie(build.pid));
    assert_eq!(build.reap().unwrap(), ferric::launch::Exit::Code(0));
}

#[test]
fn holder_rejects_zero_start() {
    let mut holder = HolderGuard::new(
        ferric::holder::spawn(Path::new(env!("CARGO_BIN_EXE_ferric")), &[]).unwrap(),
    );
    let pid = i32::try_from(std::process::id()).unwrap();
    let response = holder.register(pid, 0);
    assert!(response.is_err());
    let mut holder_child = holder.disconnect();
    holder_child.wait_timeout(Duration::from_secs(5)).unwrap();
}

#[test]
fn a_seed_window_path_cannot_inject_a_holder_command() {
    // Paths travel to the holder as JSON: a target path containing a newline
    // and `release` must not make the holder give up its locks.
    let temp = tempfile::tempdir().unwrap();
    let lock = temp.path().join("slot");
    let seed = temp.path().join("seed");
    let lock_file = open_locked(&lock);
    let seed_file = open_locked(&seed);
    let mut holder = HolderGuard::new(
        ferric::holder::spawn(
            Path::new(env!("CARGO_BIN_EXE_ferric")),
            &[&lock_file, &seed_file],
        )
        .unwrap(),
    );
    let pid = i32::try_from(std::process::id()).unwrap();
    holder
        .register(pid, ferric::procinfo::start_time(pid).unwrap())
        .unwrap();
    let evil = temp.path().join("t\nrelease\nx");
    let window = ferric::holder::SeedWindow {
        index: 1,
        log: temp.path().join("kache.log"),
        offset: 0,
        target: evil.clone(),
        raw: evil,
        cap_ms: 60_000,
    };
    holder.holder.as_mut().unwrap().seedwatch(&window).unwrap();
    drop(lock_file);
    drop(seed_file);
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        is_locked(&lock),
        "an injected `release` freed the holder's locks"
    );
    assert!(is_locked(&seed), "the seed window closed early");
    release_with_deadline(holder.take(), Duration::from_secs(2)).unwrap();
    wait_unlocked(&lock, Duration::from_secs(5));
}

#[test]
fn release_frees_lock_immediately() {
    let temp = tempfile::tempdir().unwrap();
    let lock_path = temp.path().join("slot");
    let lock_file = open_locked(&lock_path);
    let mut holder = HolderGuard::new(
        ferric::holder::spawn(Path::new(env!("CARGO_BIN_EXE_ferric")), &[&lock_file]).unwrap(),
    );
    release_with_deadline(holder.take(), Duration::from_secs(2)).unwrap();
    drop(lock_file);
    wait_unlocked(&lock_path, Duration::from_secs(5));
}

fn start_shim(mode: &str, lock: &Path, ready: &Path, marker: Option<&Path>) -> ChildGuard {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .arg("--exact")
        .arg("shim_child_entrypoint")
        .arg("--nocapture")
        .env(MODE_ENV, mode)
        .env(LOCK_ENV, lock)
        .env(READY_ENV, ready);
    if let Some(marker) = marker {
        command.env(MARKER_ENV, marker);
    }
    ChildGuard::new(command.spawn().unwrap())
}

fn wait_ready(shim: &mut ChildGuard, ready: &Path) -> (i32, i32) {
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if ready.exists() {
            let contents = fs::read_to_string(ready).unwrap();
            let mut fields = contents.split_ascii_whitespace();
            return (
                fields.next().unwrap().parse().unwrap(),
                fields.next().unwrap().parse().unwrap(),
            );
        }
        if let Some(status) = shim.try_wait().unwrap() {
            panic!("shim fixture exited before ready: {status}");
        }
        thread::sleep(Duration::from_millis(10));
    }
    panic!("shim fixture did not become ready");
}

fn prepare_command(program: &Path, argv0: &str, args: &[&str]) -> ferric::launch::Prepared {
    prepare_command_with_fds(program, argv0, args, &[])
}

fn prepare_command_with_fds(
    program: &Path,
    argv0: &str,
    args: &[&str],
    close_fds: &[i32],
) -> ferric::launch::Prepared {
    let args: Vec<_> = args.iter().map(OsString::from).collect();
    let env: Vec<(OsString, OsString)> = std::env::vars_os().collect();
    ferric::launch::prepare(program, OsStr::new(argv0), &args, &env, close_fds, None).unwrap()
}

fn open_locked(path: &Path) -> File {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .unwrap();
    file.try_lock().unwrap();
    file
}

fn is_locked(path: &Path) -> bool {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .unwrap();
    match file.try_lock() {
        Ok(()) => {
            file.unlock().unwrap();
            false
        }
        Err(std::fs::TryLockError::WouldBlock) => true,
        Err(std::fs::TryLockError::Error(error)) => panic!("lock probe failed: {error}"),
    }
}

fn wait_unlocked(path: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !is_locked(path) {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(!is_locked(path), "lock remained held beyond {timeout:?}");
}

fn wait_dead(pid: i32, timeout: Duration) {
    let Some(start) = ferric::procinfo::start_time(pid) else {
        return;
    };
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !ferric::procinfo::running(pid, start) {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !ferric::procinfo::running(pid, start),
        "blocked child {pid} remained alive"
    );
}

fn wait_zombie(pid: i32, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if ferric::procinfo::is_zombie(pid) {
            return;
        }
        thread::sleep(Duration::from_millis(10));
    }
    assert!(
        ferric::procinfo::is_zombie(pid),
        "child {pid} did not become a zombie"
    );
}

fn release_with_deadline(holder: ferric::holder::Holder, timeout: Duration) -> io::Result<()> {
    let holder_pid = match i32::try_from(holder.process_id()) {
        Ok(pid) => pid,
        Err(_) => {
            let mut process = ChildGuard::new(holder.disconnect());
            process.kill_and_reap();
            return Err(io::Error::other("holder pid does not fit in i32"));
        }
    };
    // Recorded by identity before the release thread (which can reap the
    // holder) starts: the timeout's kill can never reach a reused pid.
    let holder_id = ferric::procinfo::ident(holder_pid).ok().flatten();
    let (sender, receiver) = mpsc::channel();
    let waiter = thread::spawn(move || {
        let _ = sender.send(holder.release());
    });
    match receiver.recv_timeout(timeout) {
        Ok(result) => {
            waiter.join().expect("holder release waiter panicked");
            result
        }
        Err(mpsc::RecvTimeoutError::Timeout) => {
            if let Some(holder_id) = &holder_id {
                let _ = ferric::procinfo::signal(holder_id, libc::SIGKILL);
            }
            let _ = receiver.recv_timeout(timeout);
            waiter
                .join()
                .expect("holder release waiter did not clean up");
            Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "holder release exceeded its deadline",
            ))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            waiter.join().expect("holder release waiter panicked");
            Err(io::Error::other("holder release waiter disconnected"))
        }
    }
}

struct HolderGuard {
    holder: Option<ferric::holder::Holder>,
}

impl HolderGuard {
    fn new(holder: ferric::holder::Holder) -> Self {
        Self {
            holder: Some(holder),
        }
    }

    fn register(&mut self, pid: i32, start: u64) -> io::Result<()> {
        self.holder
            .as_mut()
            .expect("holder already disconnected")
            .register(pid, start)
    }

    fn disconnect(&mut self) -> ChildGuard {
        ChildGuard::new(
            self.holder
                .take()
                .expect("holder already disconnected")
                .disconnect(),
        )
    }

    fn take(&mut self) -> ferric::holder::Holder {
        self.holder.take().expect("holder already disconnected")
    }
}

impl Drop for HolderGuard {
    fn drop(&mut self) {
        if let Some(holder) = self.holder.take() {
            let mut process = ChildGuard::new(holder.disconnect());
            process.kill_and_reap();
        }
    }
}

struct ChildGuard {
    child: Child,
}

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self { child }
    }

    fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    fn wait_timeout(&mut self, timeout: Duration) -> io::Result<ExitStatus> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.child.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                self.kill_and_reap();
                return Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "child process exceeded its deadline",
                ));
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn kill_and_reap(&mut self) {
        if !matches!(self.child.try_wait(), Ok(Some(_))) {
            let _ = ferric::sig::kill_child(&mut self.child);
            let _ = self.child.wait();
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

struct PidChild {
    pid: i32,
    start: u64,
    reaped: bool,
}

impl PidChild {
    fn new(pid: i32) -> Self {
        let start = ferric::procinfo::start_time(pid).expect("child start time");
        Self {
            pid,
            start,
            reaped: false,
        }
    }

    fn wait_timeout(&mut self, timeout: Duration) -> io::Result<ferric::launch::Exit> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if ferric::procinfo::is_zombie(self.pid) {
                return self.reap();
            }
            thread::sleep(Duration::from_millis(5));
        }
        self.kill_and_reap();
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "forked child exceeded its deadline",
        ))
    }

    fn reap(&mut self) -> io::Result<ferric::launch::Exit> {
        let result = ferric::launch::wait(self.pid);
        if result.is_ok() {
            self.reaped = true;
        }
        result
    }

    fn kill_and_reap(&mut self) {
        if self.reaped {
            return;
        }
        // pid is the child created by launch::fork_blocked, unreaped.
        let _ = ferric::sig::kill_own_child(self.pid, libc::SIGKILL);
        if ferric::launch::wait(self.pid).is_ok() {
            self.reaped = true;
        }
    }
}

impl Drop for PidChild {
    fn drop(&mut self) {
        self.kill_and_reap();
    }
}

/// The shim fixture's build process (not this test's child), by the
/// identity read when the fixture reported it.
struct PidGuard {
    who: Option<ferric::procinfo::Ident>,
}

impl PidGuard {
    fn new(pid: i32) -> Self {
        Self {
            who: ferric::procinfo::ident(pid).ok().flatten(),
        }
    }

    /// SIGKILL to that very process (never to one that reused its pid).
    fn stop(&self) {
        if let Some(who) = &self.who {
            let _ = ferric::procinfo::signal(who, libc::SIGKILL);
        }
    }
}

impl Drop for PidGuard {
    fn drop(&mut self) {
        self.stop();
    }
}
