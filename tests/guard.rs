//! The recursion guard: a critical contract (`AGENTS.md`). Legit nested cargo
//! must run; every loop shape must stop with exit 86 at `max_depth`, quickly
//! and with a bounded number of processes. Uses fake `cargo`/`kache` shell
//! scripts only, and a non-heavy subcommand, so no slots or builds are
//! involved.

mod common;

use std::fs;
use std::io::Read as _;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::RwLock;
use std::time::{Duration, Instant};

use tempfile::TempDir;

/// Prevents a sibling thread from forking while a script is open for writing (Linux ETXTBSY).
static SCRIPT_FORK_LOCK: RwLock<()> = RwLock::new(());

const FERRIC: &str = env!("CARGO_BIN_EXE_ferric");
/// The default `[shim] max_depth`.
const MAX_DEPTH: usize = 8;
const PROCESS_LIMIT: usize = 40;
const RUN_DEADLINE: Duration = Duration::from_secs(30);

#[derive(Debug)]
struct RunReport {
    code: Option<i32>,
    elapsed: Duration,
    max_processes: usize,
}

/// Owns the spawned process group and makes cleanup unconditional, including
/// when an assertion unwinds the test.
/// The shim leads the group and stays unreaped (a zombie once it exits)
/// until the cleanup, which kills the group and only then reaps it.
struct SupervisedChild {
    child: ferric::sig::ChildGroup,
    cleaned: bool,
}

impl SupervisedChild {
    fn cleanup(&mut self) {
        if self.cleaned {
            return;
        }
        let _ = self.child.signal(libc::SIGKILL);
        let _ = self.child.wait();
        self.cleaned = true;
    }
}

impl Drop for SupervisedChild {
    fn drop(&mut self) {
        self.cleanup();
    }
}

fn group_process_count(pgid: i32) -> std::io::Result<usize> {
    Ok(ferric::procinfo::all()?
        .into_iter()
        .filter(|process| {
            ferric::procinfo::pgid(process.pid) == Some(pgid)
                && !ferric::procinfo::is_zombie(process.pid)
        })
        .count())
}

/// A sandbox: a FERRIC_HOME whose `bin/cargo` is the ferric shim, a dir for
/// the fake real cargo, and a log every fake program appends to.
struct Sandbox {
    _tmp: TempDir,
    root: PathBuf,
}

impl Sandbox {
    fn new() -> Sandbox {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::create_dir_all(root.join("home/bin")).unwrap();
        fs::create_dir_all(root.join("home/kache/shims")).unwrap();
        fs::create_dir_all(root.join("real")).unwrap();
        fs::create_dir_all(root.join("tools")).unwrap();
        std::os::unix::fs::symlink(FERRIC, root.join("home/bin/cargo")).unwrap();
        // A safe Kache config, as `ferric setup` writes it: the shim refuses to
        // launch Kache without one.
        let home = ferric::home::Home::at(root.join("home"));
        fs::write(
            home.kache_config(),
            ferric::kacheenv::config_template(&home),
        )
        .unwrap();
        Sandbox { _tmp: tmp, root }
    }

    fn home(&self) -> PathBuf {
        self.root.join("home")
    }

    fn shim(&self) -> PathBuf {
        self.home().join("bin/cargo")
    }

    fn log(&self) -> PathBuf {
        self.root.join("log")
    }

    fn script(&self, path: &Path, body: &str) {
        let _guard = SCRIPT_FORK_LOCK.read().unwrap_or_else(|e| e.into_inner());
        fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// The fake real cargo. Like cargo, it sets `CARGO` for what it starts.
    /// With `NEST=n > 0` it runs `cargo metadata` again from `PATH` (spawned,
    /// or exec'd with `MODE=exec`), as a build script or a `cargo run`
    /// binary would.
    fn real_cargo(&self) {
        self.script(
            &self.root.join("real/cargo"),
            r#"echo "real depth=$FERRIC_SHIM_DEPTH pin=$KACHE_REAL_CARGO" >> "$LOG"
n=${NEST:-0}
if [ "$n" -gt 0 ]; then
  NEST=$((n - 1)); export NEST
  CARGO="$0"; export CARGO
  if [ "$MODE" = exec ]; then exec cargo metadata; fi
  cargo metadata
  exit $?
fi
exit 0"#,
        );
    }

    /// A Kache-like cargo shim at `tools/kache`, linked from
    /// `home/kache/shims/cargo`. `pinned`: it runs `KACHE_REAL_CARGO`, as the
    /// pinned Kache does; otherwise it ignores the pin and runs `cargo` from
    /// `PATH` (the pilot's loop).
    fn kache(&self, pinned: bool) {
        let body = if pinned {
            r#"echo "kache depth=$FERRIC_SHIM_DEPTH" >> "$LOG"
"$KACHE_REAL_CARGO" "$@"
exit $?"#
        } else {
            r#"echo "kache depth=$FERRIC_SHIM_DEPTH" >> "$LOG"
cargo "$@"
exit $?"#
        };
        let kache = self.root.join("tools/kache");
        self.script(&kache, body);
        std::os::unix::fs::symlink(&kache, self.home().join("kache/shims/cargo")).unwrap();
    }

    /// `cargo metadata` through the shim, with a clean environment.
    fn run(&self, kache: bool, envs: &[(&str, &str)]) -> RunReport {
        common::retry_busy(|| self.run_once(kache, envs))
    }

    fn run_once(&self, kache: bool, envs: &[(&str, &str)]) -> std::io::Result<RunReport> {
        let path = format!(
            "{}:{}:/usr/bin:/bin",
            self.home().join("bin").display(),
            self.root.join("real").display()
        );
        let mut cmd = Command::new(self.shim());
        cmd.arg("metadata")
            .env_clear()
            .env("PATH", path)
            .env("HOME", &self.root)
            .env("FERRIC_HOME", self.home())
            .env("LOG", self.log())
            .env("FERRIC_KACHE", if kache { "1" } else { "0" })
            .env("FERRIC_KACHE_BIN", self.root.join("tools/kache"))
            .stderr(Stdio::piped());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let child = {
            let _guard = SCRIPT_FORK_LOCK.write().unwrap_or_else(|e| e.into_inner());
            ferric::sig::ChildGroup::spawn(&mut cmd)?
        };
        let pgid = child.pgid();
        let mut supervised = SupervisedChild {
            child,
            cleaned: false,
        };
        let start = Instant::now();
        let mut status = None;
        let mut max_processes = 1;
        let mut failure = None;
        loop {
            let live = match group_process_count(pgid) {
                Ok(live) => {
                    max_processes = max_processes.max(live);
                    if live > PROCESS_LIMIT {
                        failure = Some(format!(
                            "process group {pgid} exceeded {PROCESS_LIMIT} live processes ({live})"
                        ));
                        break;
                    }
                    live
                }
                Err(error) => {
                    failure = Some(format!("could not inspect process group {pgid}: {error}"));
                    break;
                }
            };
            if start.elapsed() >= RUN_DEADLINE {
                failure = Some(format!("shim run exceeded {RUN_DEADLINE:?}"));
                break;
            }
            if status.is_some() {
                if live == 0 {
                    break;
                }
            } else {
                match supervised.child.exited() {
                    Ok(Some(exit)) => status = Some(exit),
                    Ok(None) => {}
                    Err(error) => {
                        failure = Some(format!("could not wait for shim process: {error}"));
                        break;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let elapsed = start.elapsed();
        supervised.cleanup();
        let mut stderr = String::new();
        if let Some(mut pipe) = supervised.child.take_stderr() {
            let _ = pipe.read_to_string(&mut stderr);
        }
        let code = status.and_then(|exit| exit.code());
        if code == Some(126) && stderr.contains("Text file busy") {
            let _ = fs::remove_file(self.log());
            return Err(std::io::ErrorKind::ExecutableFileBusy.into());
        }
        assert!(
            failure.is_none(),
            "supervisor failed: {failure:?} ({stderr})"
        );
        assert!(
            max_processes < PROCESS_LIMIT,
            "measured {max_processes} live processes in process group {pgid}"
        );
        assert!(elapsed < RUN_DEADLINE, "shim run took {elapsed:?}");
        Ok(RunReport {
            code,
            elapsed,
            max_processes,
        })
    }

    fn lines(&self, prefix: &str) -> Vec<String> {
        fs::read_to_string(self.log())
            .unwrap_or_default()
            .lines()
            .filter(|l| l.starts_with(prefix))
            .map(str::to_owned)
            .collect()
    }
}

fn legit_nesting(kache: bool, mode: &str) {
    let sb = Sandbox::new();
    sb.real_cargo();
    sb.kache(true);
    // NEST=2: real cargo runs at depths 1, 2 and 3.
    let report = sb.run(kache, &[("NEST", "2"), ("MODE", mode)]);
    assert_eq!(
        report.code,
        Some(0),
        "legit nesting refused: {:?}",
        fs::read_to_string(sb.log())
    );
    let real = sb.lines("real ");
    assert_eq!(real.len(), 3, "{real:?}");
    for (i, line) in real.iter().enumerate() {
        assert!(
            line.starts_with(&format!("real depth={} ", i + 1)),
            "{line}"
        );
        let real_cargo = sb.root.join("real/cargo");
        assert!(
            line.ends_with(&format!("pin={}", real_cargo.display())),
            "KACHE_REAL_CARGO not pinned: {line}"
        );
    }
    if kache {
        assert_eq!(sb.lines("kache ").len(), 3);
    }
}

#[test]
fn legit_nesting_spawned_kache_off() {
    legit_nesting(false, "spawn");
}

#[test]
fn legit_nesting_execd_kache_off() {
    legit_nesting(false, "exec");
}

#[test]
fn legit_nesting_spawned_kache_on() {
    legit_nesting(true, "spawn");
}

#[test]
fn legit_nesting_execd_kache_on() {
    legit_nesting(true, "exec");
}

/// A loop must stop with 86 at `max_depth`, within the deadline, and with a
/// bounded measured process count.
fn assert_loop_refused(report: &RunReport, passes: usize) {
    assert_eq!(report.code, Some(86), "loop not refused");
    assert!(report.elapsed < RUN_DEADLINE, "took {:?}", report.elapsed);
    assert!(
        passes <= MAX_DEPTH,
        "{passes} passes for max_depth {MAX_DEPTH}"
    );
    assert!(
        report.max_processes < PROCESS_LIMIT,
        "measured {} live processes",
        report.max_processes
    );
}

#[test]
fn unpinned_kache_loop_is_refused() {
    let sb = Sandbox::new();
    sb.real_cargo();
    sb.kache(false);
    let report = sb.run(true, &[]);
    let passes = sb.lines("kache ").len();
    assert!(
        sb.lines("real ").is_empty(),
        "the real cargo must never run in this loop"
    );
    assert_loop_refused(&report, passes);
}

#[test]
fn execing_shim_loop_is_refused() {
    let sb = Sandbox::new();
    // The "real cargo" is a wrapper outside any shim dir that execs ferric's
    // shim straight back: only the depth cap can catch it.
    sb.script(
        &sb.root.join("real/cargo"),
        &format!(
            "echo \"wrapper depth=$FERRIC_SHIM_DEPTH\" >> \"$LOG\"\nexec {} \"$@\"",
            sb.shim().display()
        ),
    );
    let report = sb.run(false, &[]);
    assert_loop_refused(&report, sb.lines("wrapper ").len());
}

#[test]
fn shell_wrapper_loop_is_refused() {
    let sb = Sandbox::new();
    // A wrapper that spawns `cargo` from PATH, which is ferric's shim again.
    sb.script(
        &sb.root.join("real/cargo"),
        "echo \"wrapper depth=$FERRIC_SHIM_DEPTH\" >> \"$LOG\"\ncargo \"$@\"\nexit $?",
    );
    let report = sb.run(false, &[]);
    assert_loop_refused(&report, sb.lines("wrapper ").len());
}

#[test]
fn env_stripping_loop_is_refused() {
    let sb = Sandbox::new();
    sb.script(
        &sb.root.join("real/cargo"),
        "env -i HOME=\"$HOME\" PATH=\"$PATH\" FERRIC_HOME=\"$FERRIC_HOME\" cargo \"$@\"\nexit $?",
    );
    let report = sb.run(false, &[]);
    assert_loop_refused(&report, 0);
}

#[test]
fn unset_depth_exec_loop_is_refused() {
    let sb = Sandbox::new();
    sb.script(
        &sb.root.join("real/cargo"),
        "unset FERRIC_SHIM_DEPTH FERRIC_SHIM_CHAIN\nexec \"$FERRIC_SHIM\" \"$@\"",
    );
    let shim = sb.shim().to_str().unwrap().to_owned();
    let report = sb.run(false, &[("FERRIC_SHIM", &shim)]);
    assert_loop_refused(&report, 0);
}

#[test]
fn real_cargo_that_is_ferric_is_refused() {
    let sb = Sandbox::new();
    sb.kache(true);
    let report = sb.run(false, &[("FERRIC_REAL_CARGO", FERRIC)]);
    assert_eq!(report.code, Some(86));
}

#[test]
fn malformed_depth_is_refused() {
    let sb = Sandbox::new();
    sb.real_cargo();
    let report = sb.run(false, &[("FERRIC_SHIM_DEPTH", "lots")]);
    assert_eq!(report.code, Some(86));
    assert!(sb.lines("real ").is_empty());
}
