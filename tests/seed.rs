//! Seeding admission (phase 03), end to end through the real shim: the
//! slot contracts the phase may not break. A built target never waits on
//! `seed`; a build that waits for `seed` holds no `build`; a new target
//! that runs unseeded holds `cold`; the donor and seed waits of one
//! admission stay within `donor_wait_s + seed_wait_s`. Fake `cargo`,
//! `kache` and `rustc` scripts; a real git repo with linked worktrees.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use common::{Sandbox, Supervised, wait_until};
use ferric::home::Pool;
use ferric::slots;

/// The fake real cargo: `metadata` answers from `$PWD` (its build
/// directory is `$CARGO_BUILD_BUILD_DIR` when set, a relative one from
/// `$PWD`, else its target directory, as cargo's is); a build
/// logs its start and end, writes into `--target-dir` if given (else
/// `target`) its `debug/.fingerprint` and, in the build directory, the
/// `.rustc_info.json` cargo writes (caching `rustc -vV`'s answer), appends
/// Kache's seed line when `SEED_FROM` is set, runs `$NEST build` (a cargo
/// through ferric's shim, nested in this build) when `NEST` is set, sleeps
/// `SLEEP`, and, when `GO` is set, waits for that file before it ends (a
/// barrier: the test checks what the build holds while it surely runs).
const CARGO: &str = r#"if case " $* " in *" metadata "*) true ;; *) false ;; esac; then
  if [ -n "$FAIL_METADATA" ]; then exit 1; fi
  BD="${FAKE_BUILD_DIR:-${CARGO_BUILD_BUILD_DIR:-${CARGO_TARGET_DIR:-$PWD/target}}}"; case "$BD" in /*) ;; *) BD="$PWD/$BD" ;; esac
  echo "{\"workspace_root\":\"$PWD\",\"target_directory\":\"${CARGO_TARGET_DIR:-$PWD/target}\",\"build_directory\":\"$BD\"}"; exit 0
fi
T="$PWD/target"; prev=""
for a in "$@"; do
  [ "$prev" = "--target-dir" ] && T="$a"
  case "$a" in --target-dir=*) T="${a#--target-dir=}" ;; esac
  prev="$a"
done
B="${FAKE_BUILD_DIR:-${CARGO_BUILD_BUILD_DIR:-$T}}"
name=$(basename "$PWD")
echo "start $name" >> "$LOG"
mkdir -p "$T/debug" "$B/debug/.fingerprint"
if [ -n "$SEED_FROM" ]; then
  echo "2026-11-14T00:00:00Z INFO kache::daemon: seeded 7 registry units into $T from $SEED_FROM" >> "$SEEDLOG"
fi
vv=$(rustc -vV | awk '{printf "%s\\n", $0}')
printf '{"rustc_fingerprint":1,"outputs":{"1":{"success":true,"status":"","code":0,"stdout":"%s","stderr":""}}}' "$vv" > "$B/.rustc_info.json"
if [ -n "$NEST" ]; then
  n="$NEST"; NEST= "$n" build; echo "nested rc $?" >> "$LOG"
fi
sleep "${SLEEP:-0}"
if [ -n "$GO" ]; then
  while [ ! -e "$GO" ]; do sleep 0.02; done
fi
echo "end $name" >> "$LOG""#;

/// The supervisor's deadline for the seed tests' runs: longer than their
/// own bounds (a 60 s wait for a build to start, and the 45 s bound below
/// the 60 s lingerer), so those bounds decide, never the supervisor.
const SEED_DEADLINE: std::time::Duration = std::time::Duration::from_secs(120);

struct Repo {
    sb: Sandbox,
    worktrees: Vec<PathBuf>,
}

fn script(path: &Path, body: &str) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    common::write_script(path, &format!("#!/bin/sh\n{body}\n"));
}

fn git(dir: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(["-c", "user.email=t@t", "-c", "user.name=t"])
        .args(args)
        .current_dir(dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

/// A sandbox with Kache on, a fake daemon and `rustc`, two `build` slots,
/// and a repo with `n` linked worktrees, with `[seed]` set to `seed`.
fn repo(n: usize, seed: &str) -> Repo {
    let sb = Sandbox::new(2, CARGO);
    let kache = sb.root.join("tools/kache");
    script(
        &kache,
        r#"echo "$1 $2" >> "${KACHELOG:-/dev/null}"
case "$1 $2" in
"daemon status") echo "Daemon v2.0.0 running" ;;
"stats --json") echo "{\"entries\": ${KENTRIES:-3}}" ;;
"daemon start") ;;
*) ;;
esac"#,
    );
    sb.kache_on(&kache);
    let config = fs::read_to_string(sb.home().config_path()).unwrap();
    fs::write(sb.home().config_path(), format!("{config}[seed]\n{seed}\n")).unwrap();
    script(
        &sb.root.join("real/rustc"),
        r#"echo "rustc 1.99.0"; echo "release: 1.99.0""#,
    );
    let main = sb.root.join("repo");
    fs::create_dir_all(main.join("src")).unwrap();
    fs::write(
        main.join("Cargo.toml"),
        "[package]\nname = \"w\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(main.join("src/lib.rs"), "").unwrap();
    // Committed, as Kache seeds the packages it lists.
    fs::write(
        main.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"itoa\"\nversion = \"1.0.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
    )
    .unwrap();
    git(&main, &["init", "-q"]);
    git(&main, &["add", "-A"]);
    git(&main, &["commit", "-qm", "init"]);
    let mut worktrees = Vec::new();
    for i in 0..n {
        let path = sb.root.join(format!("w{i}"));
        git(
            &main,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                &format!("b{i}"),
                path.to_str().unwrap(),
            ],
        );
        worktrees.push(path.canonicalize().unwrap());
    }
    Repo { sb, worktrees }
}

impl Repo {
    fn build(&self, worktree: usize, envs: &[(&str, &str)]) -> Supervised {
        let mut cmd = self.sb.command(self.sb.root.join("home/bin/cargo"));
        cmd.arg("build")
            .current_dir(&self.worktrees[worktree])
            .env("FERRIC_KACHE", "1")
            .env("SEEDLOG", self.sb.home().kache_log())
            .env("KACHELOG", self.sb.root.join("kache-calls"));
        for (k, v) in envs {
            cmd.env(k, v);
        }
        Supervised::spawn(cmd).with_deadline(SEED_DEADLINE)
    }

    /// How many times a build has asked Kache's daemon for its status. The
    /// check runs just before the donor wait, and after the metadata probe
    /// has run the fake `cargo` and `rustc` once: timing a wait from here
    /// leaves out a first exec's latency (macOS scans new executables).
    fn daemon_checks(&self) -> usize {
        fs::read_to_string(self.sb.root.join("kache-calls"))
            .unwrap_or_default()
            .matches("daemon status")
            .count()
    }

    /// Starts a build in `worktree` and returns once it has checked Kache's
    /// daemon, with the time it did.
    fn build_past_daemon_check(
        &self,
        worktree: usize,
        envs: &[(&str, &str)],
    ) -> (Supervised, Instant) {
        let before = self.daemon_checks();
        let run = self.build(worktree, envs);
        assert!(
            wait_until(Duration::from_secs(30), || self.daemon_checks() > before),
            "the build never checked Kache's daemon"
        );
        (run, Instant::now())
    }

    fn target(&self, worktree: usize) -> PathBuf {
        self.worktrees[worktree].join("target")
    }

    fn held(&self, pool: Pool) -> usize {
        slots::usage(&self.sb.pool(pool)).map_or(0, |u| u.held.len())
    }

    fn waiting(&self, pool: Pool) -> usize {
        slots::usage(&self.sb.pool(pool)).map_or(0, |u| u.waiting.len())
    }

    fn outcomes(&self) -> Vec<String> {
        fs::read_to_string(self.sb.home().events_path())
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains("\"seed.outcome\""))
            .map(str::to_owned)
            .collect()
    }
}

fn events(repo: &Repo, kind: &str) -> Vec<serde_json::Value> {
    fs::read_to_string(repo.sb.home().events_path())
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|event| event["kind"].as_str() == Some(kind))
        .collect()
}

/// Takes `pool`'s only slot as the test (its record naming a real child
/// of the test, never a made-up pid).
fn hold(sb: &Sandbox, pool: Pool) -> common::HeldSlot {
    common::hold_slot(&sb.pool(pool), pool.name())
}

#[test]
fn a_first_build_is_the_prewarm_and_holds_cold_and_seed_throughout() {
    // No donor yet: the build takes `cold` and `seed` and keeps both for its
    // whole run (an unseeded new target always holds `cold`).
    let repo = repo(1, "");
    // The build waits at the `go` barrier, so what it holds is read while
    // it surely runs (never a fixed sleep that load can outlast). The start
    // wait is only a bound on progress.
    let go = repo.sb.root.join("go");
    let mut run = repo.build(0, &[("GO", go.to_str().unwrap())]);
    assert!(wait_until(Duration::from_secs(60), || repo
        .sb
        .log_lines()
        .len()
        == 1));
    assert_eq!(
        repo.held(Pool::Cold),
        1,
        "a new unseeded build ran without `cold`"
    );
    assert_eq!(repo.held(Pool::Seed), 1, "the pre-warm didn't keep `seed`");
    fs::write(&go, "").unwrap();
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert!(
        repo.outcomes()
            .iter()
            .any(|o| o.contains("no_eligible_donor"))
    );
}

#[test]
fn unverified_fallback_holds_cold_and_the_lease_without_seeding() {
    let repo = repo(1, "");
    let go = repo.sb.root.join("go");
    let mut run = repo.build(0, &[("FAIL_METADATA", "1"), ("GO", go.to_str().unwrap())]);
    assert!(wait_until(Duration::from_secs(60), || !repo
        .sb
        .log_lines()
        .is_empty()));
    let cold = repo.held(Pool::Cold);
    let seed = repo.held(Pool::Seed);
    let target = repo.target(0);
    let id = ferric::target::target_id(&target);
    let lease = ferric::lease::probe_id(&repo.sb.home(), &id).0;
    fs::write(go, "").unwrap();
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(cold, 1);
    assert_eq!(seed, 0, "a guess must not take a seed slot");
    assert_eq!(lease, ferric::lease::ProbeState::Busy);
    assert!(repo.outcomes().is_empty());
    assert!(target.is_dir());
    assert!(!target.join(ferric::target::MARKER).exists());
    let record = repo.sb.home().targets_dir().join(format!("{id}.json"));
    assert!(!record.exists());
}

#[test]
fn a_built_target_never_waits_on_seed() {
    let repo = repo(2, "");
    assert_eq!(repo.build(0, &[]).wait(), Some(0));
    // w1's target is built already.
    fs::create_dir_all(repo.target(1).join("debug")).unwrap();
    fs::write(repo.target(1).join(".rustc_info.json"), "{}").unwrap();
    let seed = hold(&repo.sb, Pool::Seed);
    let mut run = repo.build(1, &[]);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    drop(seed);
}

#[test]
fn a_seeded_build_waits_for_seed_holding_nothing_and_releases_it_early() {
    // w0 builds first (the donor). w1 and w2 then start new: they're seeded,
    // one at a time. While w2 waits for `seed`, it holds neither `build`
    // nor `cold`; w1's seed window closes when Kache logs its seed, so w2
    // starts before w1 ends.
    let repo = repo(3, "");
    assert_eq!(repo.build(0, &[]).wait(), Some(0));
    let donor = repo.target(0);
    let donor_s = donor.to_str().unwrap().to_owned();
    // Hold `seed` so w1 must wait for it: it holds nothing meanwhile.
    let seed = hold(&repo.sb, Pool::Seed);
    let mut first = repo.build(1, &[("SEED_FROM", &donor_s), ("SLEEP", "3")]);
    assert!(wait_until(Duration::from_secs(15), || {
        slots::usage(&repo.sb.pool(Pool::Seed)).is_ok_and(|u| u.waiting.len() == 1)
    }));
    assert_eq!(
        repo.held(Pool::Build),
        0,
        "a build waiting for `seed` holds `build`"
    );
    assert_eq!(repo.held(Pool::Cold), 0, "a seeded build took `cold`");
    drop(seed);
    assert!(wait_until(Duration::from_secs(15), || repo
        .sb
        .log_lines()
        .contains(&"start w1".to_owned())));
    let mut second = repo.build(2, &[("SEED_FROM", &donor_s)]);
    assert_eq!(second.wait(), Some(0), "{}", second.stderr());
    assert_eq!(first.wait(), Some(0));
    let lines = repo.sb.log_lines();
    let second_start = lines.iter().position(|l| l == "start w2").unwrap();
    let first_end = lines.iter().position(|l| l == "end w1").unwrap();
    assert!(
        second_start < first_end,
        "the seed slot wasn't released when Kache logged the seed: {lines:?}"
    );
    let outcomes = repo.outcomes();
    assert!(
        outcomes.iter().filter(|o| o.contains("\"seeded\"")).count() >= 2,
        "{outcomes:?}"
    );
}

#[test]
fn a_seeded_cold_build_reports_the_release_of_its_build_slot_only() {
    let repo = repo(2, "");
    assert_eq!(repo.build(0, &[]).wait(), Some(0));
    let donor = repo.target(0).to_str().unwrap().to_owned();
    let mut run = repo.build(1, &[("SEED_FROM", &donor), ("SLEEP", "2")]);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());

    let acquired: Vec<_> = events(&repo, "slot.acquired")
        .into_iter()
        .filter(|event| event["class"] == "seeded")
        .collect();
    let released: Vec<_> = events(&repo, "slot.released")
        .into_iter()
        .filter(|event| event["class"] == "seeded")
        .collect();
    // Both slots are acquired. Only the `build` slot has a release event:
    // the holder closes the `seed` slot when the seed window ends, and the
    // shim can't see when.
    assert_eq!(acquired.len(), 2);
    assert_eq!(released.len(), 1);
    assert_eq!(released[0]["pool"], "build");
    assert_eq!(released[0]["pid"], acquired[0]["pid"]);
}

#[test]
fn donor_and_seed_waits_stay_within_the_budget() {
    // The only donor stays busy (its cargo lock held): after `donor_wait_s`
    // of a 1 + 1 s budget, the build is `cold` and holds `cold`, and the
    // whole admission spent no more than the budget waiting on seeding.
    let repo = repo(2, "donor_wait_s = 1\nseed_wait_s = 1");
    assert_eq!(repo.build(0, &[]).wait(), Some(0));
    let lock = repo.target(0).join("debug/.cargo-lock");
    let busy = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock)
        .unwrap();
    busy.try_lock().unwrap();
    let (mut run, started) = repo.build_past_daemon_check(1, &[("SLEEP", "1")]);
    assert!(wait_until(Duration::from_secs(15), || repo
        .sb
        .log_lines()
        .contains(&"start w1".to_owned())));
    let waited = started.elapsed();
    assert_eq!(
        repo.held(Pool::Cold),
        1,
        "an unseeded new build ran without `cold`"
    );
    assert_eq!(run.wait(), Some(0));
    assert!(
        waited < Duration::from_secs(8),
        "seeding waited {waited:?} on a 2 s budget: {:?}",
        repo.outcomes()
    );
    assert!(repo.outcomes().iter().any(|o| o.contains("no_idle_donor")));
    drop(busy);
}

#[test]
fn a_prewarm_seed_wait_stays_within_the_budget() {
    // No donor (the pre-warm) and `seed` held elsewhere: the pre-warm waits
    // for `seed` holding `cold`, but only within the 1 + 1 s budget; then it
    // releases everything and runs `cold`, holding `cold`.
    let repo = repo(1, "donor_wait_s = 1\nseed_wait_s = 1");
    let seed = hold(&repo.sb, Pool::Seed);
    let (mut run, started) = repo.build_past_daemon_check(0, &[("SLEEP", "1")]);
    assert!(wait_until(Duration::from_secs(15), || repo
        .sb
        .log_lines()
        .contains(&"start w0".to_owned())));
    let waited = started.elapsed();
    assert_eq!(
        repo.held(Pool::Cold),
        1,
        "an unseeded new build ran without `cold`"
    );
    assert_eq!(run.wait(), Some(0));
    assert!(
        waited < Duration::from_secs(8),
        "a pre-warm waited {waited:?} on a 2 s budget: {:?}",
        repo.outcomes()
    );
    assert!(
        repo.outcomes()
            .iter()
            .any(|o| o.contains("seed_wait_timeout"))
    );
    drop(seed);
}

#[test]
fn a_target_built_during_the_donor_wait_never_waits_on_seed() {
    // w1 waits for an idle donor (w0's cargo lock is held). Meanwhile a
    // `--config` build, which doesn't wait, builds w1's target; then `seed`
    // is taken elsewhere and the donor goes idle. The waiter must see that
    // its target is no longer new and run warm, never waiting on `seed`.
    let repo = repo(2, "donor_wait_s = 60\nseed_wait_s = 60");
    assert_eq!(repo.build(0, &[]).wait(), Some(0));
    let lock = repo.target(0).join("debug/.cargo-lock");
    let busy = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock)
        .unwrap();
    busy.try_lock().unwrap();
    let (mut waiter, _) = repo.build_past_daemon_check(1, &[]);
    std::thread::sleep(Duration::from_millis(500));
    let mut cmd = repo.sb.command(repo.sb.root.join("home/bin/cargo"));
    cmd.args(["--config", "build.jobs=1", "build"])
        .current_dir(&repo.worktrees[1])
        .env("FERRIC_KACHE", "1")
        .env("SEEDLOG", repo.sb.home().kache_log());
    let mut other = Supervised::spawn(cmd).with_deadline(SEED_DEADLINE);
    assert_eq!(other.wait(), Some(0), "{}", other.stderr());
    let seed = hold(&repo.sb, Pool::Seed);
    drop(busy);
    let released = Instant::now();
    assert_eq!(waiter.wait(), Some(0), "{}", waiter.stderr());
    assert!(
        !waiter.stderr().contains("waiting for a seed slot"),
        "a built target waited on `seed`: {}",
        waiter.stderr()
    );
    assert!(
        released.elapsed() < Duration::from_secs(10),
        "the waiter took {:?} after its target was built",
        released.elapsed()
    );
    drop(seed);
}

#[test]
fn a_target_built_during_the_seed_wait_stops_waiting_on_seed() {
    // w1 is `seeded` (w0 is an idle donor) and queues for `seed`, which is
    // held elsewhere. Meanwhile a `--config` build, which doesn't wait,
    // builds w1's target. The waiter must stop waiting on `seed` and run
    // warm while `seed` is still held.
    let repo = repo(2, "donor_wait_s = 60\nseed_wait_s = 60");
    assert_eq!(repo.build(0, &[]).wait(), Some(0));
    let seed = hold(&repo.sb, Pool::Seed);
    let mut waiter = repo.build(1, &[]);
    assert!(
        wait_until(Duration::from_secs(30), || {
            fs::read_to_string(repo.sb.home().events_path())
                .unwrap_or_default()
                .lines()
                .any(|l| l.contains("\"slot.wait\"") && l.contains("\"pool\":\"seed\""))
        }),
        "the seeded build never queued for `seed`"
    );
    let mut cmd = repo.sb.command(repo.sb.root.join("home/bin/cargo"));
    cmd.args(["--config", "build.jobs=1", "build"])
        .current_dir(&repo.worktrees[1])
        .env("FERRIC_KACHE", "1")
        .env("SEEDLOG", repo.sb.home().kache_log());
    let mut other = Supervised::spawn(cmd).with_deadline(SEED_DEADLINE);
    assert_eq!(other.wait(), Some(0), "{}", other.stderr());
    let built = Instant::now();
    assert_eq!(waiter.wait(), Some(0), "{}", waiter.stderr());
    assert!(
        built.elapsed() < Duration::from_secs(10),
        "a built target kept waiting on `seed` for {:?}",
        built.elapsed()
    );
    assert!(
        !repo
            .outcomes()
            .iter()
            .any(|o| o.contains("seed_wait_timeout")),
        "{:?}",
        repo.outcomes()
    );
    drop(seed);
}

#[test]
fn a_held_seed_ledger_cannot_stretch_the_seed_wait_past_the_budget() {
    // The `seed` pool's ledger is held (as by a stuck admission) for longer
    // than the 1 + 1 s budget, though less than the ledger's own bound: the
    // pre-warm gives up on `seed` within the budget and runs `cold`.
    let repo = repo(1, "donor_wait_s = 1\nseed_wait_s = 1");
    let ledger = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(repo.sb.pool(Pool::Seed).join("ledger.lock"))
        .unwrap();
    ledger.try_lock().unwrap();
    let (mut run, started) = repo.build_past_daemon_check(0, &[("SLEEP", "1")]);
    assert!(wait_until(Duration::from_secs(15), || repo
        .sb
        .log_lines()
        .contains(&"start w0".to_owned())));
    let waited = started.elapsed();
    assert_eq!(
        repo.held(Pool::Cold),
        1,
        "an unseeded new build ran without `cold`"
    );
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert!(
        waited < Duration::from_secs(8),
        "the seed ledger wait took {waited:?} on a 2 s budget: {:?}",
        repo.outcomes()
    );
    assert!(
        repo.outcomes()
            .iter()
            .any(|o| o.contains("seed_wait_timeout"))
    );
    drop(ledger);
}

#[test]
fn check_slot_keeps_the_check_lanes_cold_limit() {
    let repo = repo(1, "");
    assert!(repo.sb.enable_check_slot());
    assert_eq!(repo.build(0, &[]).wait(), Some(0));
    let _seed = hold(&repo.sb, Pool::Seed);
    assert!(repo.cold_run(0, &["check"], &[]).0);
    fs::create_dir_all(repo.target(0).join("check/debug/.fingerprint")).unwrap();
    let _cold = hold(&repo.sb, Pool::Cold);
    assert_eq!(repo.cargo(0, &["check"], &[]).wait(), Some(0));
}

#[test]
fn a_new_check_lane_holds_cold_and_never_waits_on_seed() {
    // With Kache on, `cargo check` builds into `T/check` (Kache's own lane).
    // T is built, T/check is new: the check is classed by T/check, so it
    // holds `cold`, and it isn't seeded (it never waits on `seed`).
    let repo = repo(1, "");
    assert_eq!(repo.build(0, &[]).wait(), Some(0));
    let seed = hold(&repo.sb, Pool::Seed);
    let mut cmd = repo.sb.command(repo.sb.root.join("home/bin/cargo"));
    cmd.arg("check")
        .current_dir(&repo.worktrees[0])
        .env("FERRIC_KACHE", "1")
        .env("SEEDLOG", repo.sb.home().kache_log())
        .env("SLEEP", "1");
    let before = repo.sb.log_lines().len();
    let mut run = Supervised::spawn(cmd).with_deadline(SEED_DEADLINE);
    assert!(wait_until(Duration::from_secs(15), || repo
        .sb
        .log_lines()
        .len()
        > before));
    assert_eq!(
        repo.held(Pool::Cold),
        1,
        "a check into a new T/check ran without `cold`"
    );
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert!(!run.stderr().contains("waiting for a seed slot"));
    drop(seed);
}

impl Repo {
    /// `cargo <args>` in `worktree`, Kache on.
    fn cargo(&self, worktree: usize, args: &[&str], envs: &[(&str, &str)]) -> Supervised {
        let mut cmd = self.sb.command(self.sb.root.join("home/bin/cargo"));
        cmd.args(args)
            .current_dir(&self.worktrees[worktree])
            .env("FERRIC_KACHE", "1")
            .env("SEEDLOG", self.sb.home().kache_log())
            .env("KACHELOG", self.sb.root.join("kache-calls"));
        for (k, v) in envs {
            cmd.env(k, v);
        }
        Supervised::spawn(cmd).with_deadline(SEED_DEADLINE)
    }

    /// Runs `cargo <args>` in `worktree` (held at a `go` barrier while it
    /// is checked) and returns whether it held `cold` while it ran, and its
    /// stderr.
    fn cold_run(&self, worktree: usize, args: &[&str], envs: &[(&str, &str)]) -> (bool, String) {
        let name = self.worktrees[worktree]
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let before = self.sb.log_lines().len();
        // The build waits at its own `go` barrier until `cold` is read, so
        // the read is while it surely runs; the start wait only bounds
        // progress.
        let go = self.sb.root.join(format!("go-{name}-{before}"));
        let go_text = go.to_string_lossy().into_owned();
        let mut envs = envs.to_vec();
        envs.push(("GO", go_text.as_str()));
        let mut run = self.cargo(worktree, args, &envs);
        assert!(
            wait_until(Duration::from_secs(60), || self.sb.log_lines()
                [before.min(self.sb.log_lines().len())..]
                .contains(&format!("start {name}"))),
            "{args:?} never started"
        );
        let cold = self.held(Pool::Cold) == 1;
        fs::write(&go, "").unwrap();
        assert_eq!(run.wait(), Some(0), "{args:?}");
        (cold, run.stderr())
    }
}

#[test]
fn builds_the_seed_cant_help_hold_cold_and_never_wait_on_seed() {
    // Kache seeds only the host `debug` profile. w0 is an idle donor and
    // `seed` is held elsewhere: a new target's release, cross-target or
    // bench build can't use the seed, so it must hold `cold` and never wait
    // on `seed`, and say why.
    let repo = repo(6, "");
    assert_eq!(repo.build(0, &[]).wait(), Some(0));
    // w5's crate `tool` targets another triple in its own cargo config,
    // which `cargo install --path tool` reads (not w5's).
    let tool = repo.worktrees[5].join("tool");
    fs::create_dir_all(tool.join("src")).unwrap();
    fs::create_dir_all(tool.join(".cargo")).unwrap();
    fs::write(
        tool.join("Cargo.toml"),
        "[package]\nname = \"tool\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(tool.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::write(
        tool.join(".cargo/config.toml"),
        "[build]\ntarget = \"aarch64-apple-ios\"\n",
    )
    .unwrap();
    let seed = hold(&repo.sb, Pool::Seed);
    for (worktree, args, outcome) in [
        (1, &["build", "--release"][..], "unseedable_profile"),
        (
            2,
            &["build", "--target", "aarch64-apple-ios"][..],
            "cross_target",
        ),
        (3, &["bench"][..], "unseedable_profile"),
        (4, &["build", "-qr"][..], "unseedable_profile"),
        (
            5,
            &["install", "--path", "tool", "--debug"][..],
            "cross_target",
        ),
    ] {
        let (cold, stderr) = repo.cold_run(worktree, args, &[]);
        assert!(cold, "{args:?} ran without `cold`");
        assert!(
            !stderr.contains("waiting for a seed slot"),
            "{args:?} waited on `seed`: {stderr}"
        );
        assert!(
            repo.outcomes()
                .last()
                .is_some_and(|o| o.contains(&format!("\"{outcome}\""))),
            "{args:?}: {:?}",
            repo.outcomes()
        );
    }
    drop(seed);
}

#[test]
fn a_target_in_another_lane_is_never_a_donor() {
    // w0 is built only into `target/rust-analyzer` (rust-analyzer's own
    // directory, Kache's rust-analyzer lane): that build isn't seeded, and
    // the target never seeds a build-lane target, so w1 is the pre-warm.
    let repo = repo(2, "");
    let ra = repo.target(0).join("rust-analyzer");
    let ra = ra.to_str().unwrap();
    let (cold, _) = repo.cold_run(0, &["check", "--target-dir", ra], &[]);
    assert!(cold, "a new rust-analyzer target ran without `cold`");
    assert!(
        repo.outcomes().is_empty(),
        "a rust-analyzer target was seeded: {:?}",
        repo.outcomes()
    );
    assert_eq!(repo.build(1, &[]).wait(), Some(0));
    assert!(
        repo.outcomes()
            .last()
            .is_some_and(|o| o.contains("no_eligible_donor")),
        "{:?}",
        repo.outcomes()
    );
}

#[test]
fn a_separate_build_dir_decides_whether_a_build_is_new() {
    // With `CARGO_BUILD_BUILD_DIR`, cargo keeps `.rustc_info.json` and the
    // fingerprints there, not in the target. The first build is new (holds
    // `cold`); once the build directory is built, the next is warm, though
    // the target alone never looks built.
    let repo = repo(1, "");
    let bd = repo.worktrees[0].join("bd0");
    let bd = bd.to_str().unwrap();
    let (cold, _) = repo.cold_run(0, &["build"], &[("CARGO_BUILD_BUILD_DIR", bd)]);
    assert!(cold, "a new build directory's build ran without `cold`");
    assert!(!ferric::layout::built(&repo.target(0)));
    let (cold, _) = repo.cold_run(0, &["build"], &[("CARGO_BUILD_BUILD_DIR", bd)]);
    assert!(!cold, "a built build directory's build held `cold`");
    let (cold, _) = repo.cold_run(0, &["check"], &[("CARGO_BUILD_BUILD_DIR", bd)]);
    assert!(
        !cold,
        "a check ignored its warm environment build directory"
    );
    assert!(repo.outcomes().is_empty());
}

#[test]
fn a_check_lane_change_with_the_same_layout_restarts_admission() {
    let repo = repo(1, "");
    fs::create_dir_all(repo.target(0).join("check/debug/.fingerprint")).unwrap();
    let pause = format!("lease.acquired:{}", repo.sb.root.display());
    let go = repo.sb.root.join("finish");
    let mut run = repo.cargo(
        0,
        &["check"],
        &[("FERRIC_TEST_PAUSE", &pause), ("GO", go.to_str().unwrap())],
    );
    assert!(wait_until(Duration::from_secs(30), || repo
        .sb
        .root
        .join("lease.acquired.reached")
        .exists()));
    assert_eq!(repo.held(Pool::Cold), 0);
    let cargo = repo.worktrees[0].join(".cargo");
    fs::create_dir_all(&cargo).unwrap();
    fs::write(cargo.join("config.toml"), "[build]\nbuild-dir = 'target'\n").unwrap();
    fs::write(repo.sb.root.join("lease.acquired.go"), "").unwrap();
    assert!(wait_until(Duration::from_secs(30), || !repo
        .sb
        .log_lines()
        .is_empty()));
    let cold = repo.held(Pool::Cold);
    fs::write(go, "").unwrap();
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(cold, 1, "stale warm check lane bypassed cold admission");
}

#[test]
fn a_metadata_build_directory_takes_precedence_over_the_check_lane() {
    let repo = repo(1, "");
    let build = repo.worktrees[0].join("build-out");
    fs::create_dir_all(build.join("debug/.fingerprint")).unwrap();
    let (cold, _) = repo.cold_run(0, &["check"], &[("FAKE_BUILD_DIR", "build-out")]);
    assert!(!cold, "ignored the warm metadata build directory");
    fs::create_dir_all(repo.target(0).join("debug/.fingerprint")).unwrap();
    let (cold, _) = repo.cold_run(0, &["check"], &[]);
    assert!(cold, "a plain check should use the new check lane");
    assert!(repo.outcomes().is_empty());
}

#[test]
fn a_build_dir_configured_at_the_default_target_still_counts_with_target_dir() {
    // The build directory is configured as the worktree's default target
    // (as `{workspace-root}/target` would be) and the build passes
    // `--target-dir out`. Cargo keeps its rustc cache and fingerprints in
    // `w0/target` and only artifacts in `out`: the first build is new, the
    // next is warm, though `out` alone never looks built.
    let repo = repo(1, "");
    let bd = repo.target(0);
    let bd = bd.to_str().unwrap();
    let out = repo.worktrees[0].join("out");
    let out = out.to_str().unwrap();
    let args = ["build", "--target-dir", out];
    let (cold, _) = repo.cold_run(0, &args, &[("CARGO_BUILD_BUILD_DIR", bd)]);
    assert!(cold, "a new build directory's build ran without `cold`");
    let (cold, stderr) = repo.cold_run(0, &args, &[("CARGO_BUILD_BUILD_DIR", bd)]);
    assert!(
        !cold,
        "a built build directory's build held `cold`: {stderr}"
    );
}

#[test]
fn install_resolves_a_relative_build_dir_where_cargo_does() {
    // `cargo install --path tool` from w0 with `CARGO_BUILD_BUILD_DIR=bd`:
    // cargo builds into `w0/bd` (relative to where it was invoked), though
    // ferric's metadata probe runs in `w0/tool`. A built `w0/tool/bd` must
    // not make the build look warm: `w0/bd` is new, so it holds `cold`.
    let repo = repo(1, "");
    let w0 = &repo.worktrees[0];
    let tool = w0.join("tool");
    fs::create_dir_all(tool.join("src")).unwrap();
    fs::write(
        tool.join("Cargo.toml"),
        "[package]\nname = \"tool\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(tool.join("src/main.rs"), "fn main() {}\n").unwrap();
    fs::create_dir_all(tool.join("bd/debug/.fingerprint")).unwrap();
    fs::write(tool.join("bd/.rustc_info.json"), "{}").unwrap();
    let (cold, stderr) = repo.cold_run(
        0,
        &["install", "--path", "tool"],
        &[("CARGO_BUILD_BUILD_DIR", "bd")],
    );
    assert!(
        cold,
        "a build into a new build directory ran without `cold`: {stderr}"
    );
}

#[test]
fn a_workspace_without_a_lockfile_holds_cold_and_never_waits_on_seed() {
    // w0 is an idle donor and `seed` is held elsewhere. w1's workspace has
    // no Cargo.lock (a repo that doesn't commit it): Kache would have
    // nothing to seed, so the new target holds `cold`, never waits on
    // `seed`, and says why.
    let repo = repo(2, "");
    assert_eq!(repo.build(0, &[]).wait(), Some(0));
    fs::remove_file(repo.worktrees[1].join("Cargo.lock")).unwrap();
    let seed = hold(&repo.sb, Pool::Seed);
    let (cold, stderr) = repo.cold_run(1, &["build"], &[]);
    assert!(cold, "a build with no lockfile ran without `cold`");
    assert!(!stderr.contains("waiting for a seed slot"), "{stderr}");
    assert!(
        repo.outcomes()
            .last()
            .is_some_and(|o| o.contains("no_lockfile")),
        "{:?}",
        repo.outcomes()
    );
    drop(seed);
}

#[test]
fn the_metadata_probe_kills_its_group_before_reaping_its_leader() {
    // The probe kills its process group (a wrapper's leftover children)
    // while the group's leader is still unreaped, so the group id can't
    // have been reused by an unrelated process. Paused just before the
    // kill, the leader must still be a zombie, not reaped.
    let repo = repo(1, "");
    let pauses = repo.sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let trace = repo.sb.root.join("trace");
    let spec = format!("metadata.before-group-kill:{}", pauses.display());
    let mut run = repo.cargo(
        0,
        &["build"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_TRACE", trace.to_str().unwrap()),
        ],
    );
    let mut leader = 0;
    let mut zombie = false;
    let at = pauses.join("metadata.before-group-kill.reached");
    assert!(wait_until(Duration::from_secs(20), || at.exists()));
    if let Some(line) = fs::read_to_string(&trace)
        .unwrap_or_default()
        .lines()
        .rfind(|l| l.contains(" metadata.leader "))
    {
        leader = line.rsplit(' ').next().unwrap().parse().unwrap_or(0);
        zombie = ferric::procinfo::is_zombie(leader);
    }
    fs::write(pauses.join("metadata.before-group-kill.go"), "").unwrap();
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert!(leader > 0, "no probe leader traced");
    assert!(
        zombie,
        "the probe's leader {leader} was reaped before its group was killed"
    );
}

#[test]
fn a_metadata_probe_whose_output_is_held_open_never_stalls_the_build() {
    // `cargo metadata` answers, then leaves a child in another session
    // holding its stdout. Reading that pipe to EOF would wait out the child
    // (the second probe runs holding the slots); the probe gives up on the
    // held-open output and the build goes on, by cargo's fallback.
    // Barrier: each `metadata` run exits only once its own child has called
    // `setsid` (one readiness file per run, as the shim probes twice), so
    // the probe's group kill can never reach a child first.
    let repo = repo(1, "");
    let lingerer = repo.sb.root.join("metadata-lingerer");
    let pidfile = repo.sb.root.join("lingerer.pids");
    let ready = repo.sb.root.join("lingerer.ready");
    script(
        &lingerer,
        &format!("echo $$ >> '{}'\nexec sleep 60", pidfile.display()),
    );
    let cargo = fs::read_to_string(repo.sb.root.join("real/cargo")).unwrap();
    let held = format!(
        "if case \" $* \" in *\" metadata \"*) true ;; *) false ;; esac; then\n  perl -e 'use POSIX; my ($r, $l) = @ARGV; $r = \"$r.$$\"; if (fork() == 0) {{ POSIX::setsid() or die; open my $f, \">\", $r; close $f; exec $l }} until (-e $r) {{ select(undef, undef, undef, 0.01) }}' '{}' '{}'\nfi\n",
        ready.display(),
        lingerer.display()
    );
    fs::write(
        repo.sb.root.join("real/cargo"),
        cargo.replacen("#!/bin/sh\n", &format!("#!/bin/sh\n{held}"), 1),
    )
    .unwrap();
    let started = Instant::now();
    let mut run = repo.cargo(0, &["build"], &[]);
    let code = run.wait();
    let took = started.elapsed();
    let runs = fs::read_dir(&repo.sb.root)
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("lingerer.ready.")
        })
        .count();
    let read_pids = || -> Vec<i32> {
        fs::read_to_string(&pidfile)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect()
    };
    assert!(
        runs > 0 && wait_until(Duration::from_secs(5), || read_pids().len() == runs),
        "{runs} metadata runs, but lingering children {:?}",
        read_pids()
    );
    let lingering = read_pids();
    let _cleanup = common::KillPids::new(lingering.clone());
    // The case under test happened for every probe: each child outlived
    // its probe, holding its stdout, in its own session.
    assert!(
        lingering
            .iter()
            .all(|&pid| ferric::procinfo::alive(pid) && !ferric::procinfo::is_zombie(pid)),
        "a lingering child didn't outlive its probe: {lingering:?}"
    );
    assert_eq!(code, Some(0), "{}", run.stderr());
    // The lingerers hold the probe's output for 60 s: a build that waited
    // for them takes 60 s or more. 45 s tells the two apart under any load
    // the machine sees (a fixed 15 s didn't, with 27 tests in parallel).
    assert!(
        took < Duration::from_secs(45),
        "the build waited {took:?} on a held-open probe"
    );
}

#[test]
fn a_lockfile_with_nothing_to_seed_holds_cold() {
    // w0 is an idle donor and `seed` is held elsewhere. Each other worktree
    // has a lockfile Kache would seed nothing from: only path packages, a
    // registry name that a path package also uses, or one that doesn't
    // parse. Each new target holds `cold`, never waits on `seed`, and says
    // why.
    let repo = repo(4, "");
    assert_eq!(repo.build(0, &[]).wait(), Some(0));
    let lockfiles = [
        "version = 4\n\n[[package]]\nname = \"w\"\nversion = \"0.1.0\"\n",
        "version = 4\n\n[[package]]\nname = \"w\"\nversion = \"0.1.0\"\n\n[[package]]\nname = \"w\"\nversion = \"0.2.0\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n",
        "[[package\n",
    ];
    let seed = hold(&repo.sb, Pool::Seed);
    for (i, lock) in lockfiles.iter().enumerate() {
        fs::write(repo.worktrees[i + 1].join("Cargo.lock"), lock).unwrap();
        let (cold, stderr) = repo.cold_run(i + 1, &["build"], &[]);
        assert!(
            cold,
            "lockfile {i}: a build Kache can't seed ran without `cold`"
        );
        assert!(!stderr.contains("waiting for a seed slot"), "{stderr}");
        assert!(
            repo.outcomes()
                .last()
                .is_some_and(|o| o.contains("nothing_to_seed")),
            "lockfile {i}: {:?}",
            repo.outcomes()
        );
    }
    drop(seed);
}

#[test]
fn an_invocation_that_disables_seeding_never_waits_on_seed() {
    let repo = repo(2, "");
    assert_eq!(repo.build(0, &[]).wait(), Some(0));
    let seed = hold(&repo.sb, Pool::Seed);
    let mut cmd = repo.sb.command(repo.sb.root.join("home/bin/cargo"));
    cmd.args(["--config", "build.jobs=1", "build"])
        .current_dir(&repo.worktrees[1])
        .env("FERRIC_KACHE", "1")
        .env("SEEDLOG", repo.sb.home().kache_log());
    let mut run = Supervised::spawn(cmd).with_deadline(SEED_DEADLINE);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert!(
        repo.outcomes()
            .iter()
            .any(|o| o.contains("unsupported_invocation"))
    );
    drop(seed);
}

// ---------------------------------------------------------------------------
// Phase 04: `ferric prewarm`.

const FERRIC: &str = env!("CARGO_BIN_EXE_ferric");

impl Repo {
    /// `ferric <args>` from `worktree`, Kache on.
    fn ferric(&self, worktree: usize, args: &[&str], envs: &[(&str, &str)]) -> Supervised {
        let mut cmd = self.sb.command(FERRIC);
        cmd.args(args)
            .current_dir(&self.worktrees[worktree])
            .env("FERRIC_KACHE", "1")
            .env("SEEDLOG", self.sb.home().kache_log());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        Supervised::spawn(cmd).with_deadline(SEED_DEADLINE)
    }
}

fn wait_while_running(run: &mut Supervised, mut cond: impl FnMut() -> bool, what: &str) {
    let ready = wait_until(Duration::from_secs(60), || {
        if let Some(status) = run.exited() {
            run.reap();
            panic!("{what} (exited {status})");
        }
        cond()
    });
    assert!(ready, "{what} within 60s");
}

#[test]
fn a_prewarm_holds_cold_and_seed_throughout_and_new_targets_wait_behind_it() {
    // w0 pre-warms (held at a `go` barrier): it holds `cold` and `seed`
    // for the whole run. A new target in w1 started meanwhile queues
    // behind it, runs only after the pre-warm ends, and neither deadlocks.
    let repo = repo(2, "");
    let w0 = repo.target(0).to_str().unwrap().to_owned();
    let go = repo.sb.root.join("go");
    let mut prewarm = repo.ferric(
        0,
        &["prewarm", "--", "build"],
        &[("GO", go.to_str().unwrap())],
    );
    wait_while_running(
        &mut prewarm,
        || repo.sb.log_lines().contains(&"start w0".to_owned()),
        "the pre-warm never started",
    );
    let check_owner = || {
        for pool in [Pool::Cold, Pool::Seed] {
            let usage = slots::usage(&repo.sb.pool(pool)).unwrap();
            assert_eq!(usage.held.len(), 1, "expected one holder of {pool:?}");
            let owner = usage.held[0].entry.as_ref().unwrap().pid;
            assert_eq!(owner, prewarm.child.id(), "pre-warm lost {pool:?}");
        }
    };
    check_owner();
    let mut other = repo.build(1, &[("SEED_FROM", w0.as_str())]);
    wait_while_running(
        &mut other,
        || repo.waiting(Pool::Cold) > 0 || repo.waiting(Pool::Seed) > 0,
        "the second target never queued behind the pre-warm",
    );
    check_owner();
    std::thread::sleep(Duration::from_millis(700));
    check_owner();
    assert!(
        !repo.sb.log_lines().contains(&"start w1".to_owned()),
        "a new target started before the pre-warm ended: {:?}",
        repo.sb.log_lines()
    );
    fs::write(&go, "").unwrap();
    prewarm.deadline = prewarm.started.elapsed() + SEED_DEADLINE;
    other.deadline = other.started.elapsed() + SEED_DEADLINE;
    assert_eq!(prewarm.wait(), Some(0), "{}", prewarm.stderr());
    assert_eq!(other.wait(), Some(0), "{}", other.stderr());
    let lines = repo.sb.log_lines();
    let end0 = lines.iter().position(|l| l == "end w0");
    let start1 = lines.iter().position(|l| l == "start w1");
    assert!(
        end0.is_some() && start1.is_some() && end0 < start1,
        "a new target ran alongside the pre-warm: {lines:?}"
    );
}

#[test]
fn a_cargo_nested_in_a_prewarm_runs_under_its_slot() {
    // The pre-warm's build runs a nested cargo through the shim: it nests
    // under the pre-warm's `build` slot, never waiting on what the
    // pre-warm holds.
    let repo = repo(1, "");
    let shim = repo.sb.root.join("home/bin/cargo");
    let mut prewarm = repo.ferric(
        0,
        &["prewarm", "--", "build"],
        &[("NEST", shim.to_str().unwrap())],
    );
    assert_eq!(prewarm.wait(), Some(0), "{}", prewarm.stderr());
    assert!(
        repo.sb.log_lines().contains(&"nested rc 0".to_owned()),
        "{:?}",
        repo.sb.log_lines()
    );
}

#[test]
fn a_forced_prewarm_holds_cold_and_seed_on_a_built_target() {
    // `--force` on a target that is already built (a donor): it is still a
    // pre-warm, holding `cold` and `seed` for the whole run.
    let repo = repo(1, "");
    assert_eq!(repo.build(0, &[]).wait(), Some(0));
    let before = repo.sb.log_lines().len();
    let mut forced = repo.ferric(0, &["prewarm", "--force", "--", "build"], &[("SLEEP", "1")]);
    assert!(
        wait_until(Duration::from_secs(20), || repo.sb.log_lines().len()
            > before),
        "the forced pre-warm didn't run"
    );
    assert_eq!(
        repo.held(Pool::Cold),
        1,
        "a forced pre-warm ran without `cold`"
    );
    assert_eq!(
        repo.held(Pool::Seed),
        1,
        "a forced pre-warm ran without `seed`"
    );
    assert_eq!(forced.wait(), Some(0), "{}", forced.stderr());
}

#[test]
fn a_probe_child_that_detaches_before_its_stop_is_left_running() {
    // A `rustc` probe hangs past `prewarm --wait`'s timeout, so ferric
    // cleans up what it started. Its child is still in ferric's session when
    // ferric checks it, then calls `setsid` (a daemon detaching) before
    // ferric's stop reaches it. ferric must see the new session once the
    // stop is confirmed, continue it and leave it running, never kill it.
    let repo = repo(1, "");
    let pidfile = repo.sb.root.join("daemon.pid");
    let detach = repo.sb.root.join("detach");
    let detached = repo.sb.root.join("detached");
    script(
        &repo.sb.root.join("real/rustc"),
        &format!(
            r#"perl -e 'use POSIX; open my $p, ">", "{pid}"; print $p $$; close $p; until (-e "{detach}") {{ select(undef, undef, undef, 0.02) }} POSIX::setsid() or die; open my $d, ">", "{detached}"; close $d; sleep 30' &
wait"#,
            pid = pidfile.display(),
            detach = detach.display(),
            detached = detached.display(),
        ),
    );
    let pauses = repo.sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!(
        "probe.before-cleanup:{0},probe.before-stop:{0}",
        pauses.display()
    );
    let mut wait = repo.ferric(
        0,
        &["prewarm", "--wait", "--timeout", "2"],
        &[("FERRIC_TEST_PAUSE", &spec)],
    );
    // Barrier: the cleanup waits at its start until the child runs (the
    // timeout alone could end the probe before it forks under load).
    assert!(
        wait_until(Duration::from_secs(15), || pauses
            .join("probe.before-cleanup.reached")
            .exists()
            && fs::read_to_string(&pidfile)
                .is_ok_and(|t| t.trim().parse::<i32>().is_ok())),
        "the probe's child never started before the cleanup"
    );
    fs::write(pauses.join("probe.before-cleanup.go"), "").unwrap();
    assert!(
        wait_until(Duration::from_secs(15), || pauses
            .join("probe.before-stop.reached")
            .exists()),
        "ferric never reached the stop of the probe's child"
    );
    let daemon: i32 = fs::read_to_string(&pidfile)
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let _cleanup = common::KillPids::new(vec![daemon]);
    // The child detaches now, after ferric's session check.
    fs::write(&detach, "").unwrap();
    assert!(wait_until(Duration::from_secs(5), || detached.exists()));
    fs::write(pauses.join("probe.before-stop.go"), "").unwrap();
    assert_eq!(wait.wait(), Some(1), "{}", wait.stderr());
    assert!(
        ferric::procinfo::alive(daemon)
            && !ferric::procinfo::is_zombie(daemon)
            && !ferric::procinfo::is_stopped(daemon),
        "a daemon that detached before its stop was killed or left stopped"
    );
}

#[test]
fn readiness_is_checked_again_after_the_store_probe() {
    // w0 is built (a donor) and the store has entries, so w1's `--wait`
    // passes its first checks. While its `kache stats` probe runs (held at
    // a pause point after it), a forced pre-warm takes `seed`. The answer
    // must describe the state after the probe: not ready, never exit 0
    // while the pre-warm holds `seed`.
    let repo = repo(2, "");
    assert_eq!(repo.build(0, &[]).wait(), Some(0));
    let pauses = repo.sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prewarm.after-stats:{}", pauses.display());
    let mut wait = repo.ferric(
        1,
        &["prewarm", "--wait", "--timeout", "4"],
        &[("FERRIC_TEST_PAUSE", &spec)],
    );
    assert!(
        wait_until(Duration::from_secs(15), || pauses
            .join("prewarm.after-stats.reached")
            .exists()),
        "the readiness check never reached its store probe"
    );
    let mut forced = repo.ferric(0, &["prewarm", "--force", "--", "build"], &[("SLEEP", "8")]);
    assert!(
        wait_until(Duration::from_secs(15), || repo.held(Pool::Seed) == 1),
        "the forced pre-warm never took `seed`"
    );
    fs::write(pauses.join("prewarm.after-stats.go"), "").unwrap();
    let code = wait.wait();
    let stderr = wait.stderr();
    assert_eq!(
        code,
        Some(1),
        "ready while a pre-warm held `seed`: {stderr}"
    );
    assert!(stderr.contains("pre-warm may hold"), "{stderr}");
    assert_eq!(forced.wait(), Some(0), "{}", forced.stderr());
}

#[test]
fn a_donor_that_goes_away_during_the_store_probe_is_not_ready() {
    // w0 is built (the only donor) and the store has entries, so w1's
    // `--wait` passes its first checks. While its `kache stats` probe runs
    // (held at a pause point after it), the donor's target goes away. The
    // answer must describe the state after the probe: no eligible donor,
    // so not ready.
    let repo = repo(2, "");
    assert_eq!(repo.build(0, &[]).wait(), Some(0));
    let pauses = repo.sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prewarm.after-stats:{}", pauses.display());
    let mut wait = repo.ferric(
        1,
        &["prewarm", "--wait", "--timeout", "4"],
        &[("FERRIC_TEST_PAUSE", &spec)],
    );
    assert!(
        wait_until(Duration::from_secs(15), || pauses
            .join("prewarm.after-stats.reached")
            .exists()),
        "the readiness check never reached its store probe"
    );
    fs::remove_dir_all(repo.worktrees[0].join("target")).unwrap();
    fs::write(pauses.join("prewarm.after-stats.go"), "").unwrap();
    let code = wait.wait();
    let stderr = wait.stderr();
    assert_eq!(code, Some(1), "ready with no donor left: {stderr}");
    assert!(stderr.contains("no eligible donor"), "{stderr}");
}

#[test]
fn a_probe_child_whose_stop_is_not_confirmed_is_left_running() {
    // ferric can't confirm the stop of a timed-out probe's child (injected:
    // a process in uninterruptible sleep, or a failed read). It must send
    // SIGCONT and leave the child alone. A pending stop that nobody resumes
    // would leave the child (perhaps a daemon) stopped for good.
    let repo = repo(1, "");
    let pidfile = repo.sb.root.join("child.pid");
    script(
        &repo.sb.root.join("real/rustc"),
        &format!(
            r#"perl -e 'open my $p, ">", "{pid}"; print $p $$; close $p; sleep 30' &
wait"#,
            pid = pidfile.display(),
        ),
    );
    // Barrier: the cleanup waits at its start until the child runs (the
    // timeout alone could end the probe before it forks under load).
    let pauses = repo.sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("probe.before-cleanup:{}", pauses.display());
    let mut wait = repo.ferric(
        0,
        &["prewarm", "--wait", "--timeout", "2"],
        &[
            ("FERRIC_TEST_FAULT", "probe-stop-unconfirmed"),
            ("FERRIC_TEST_PAUSE", &spec),
        ],
    );
    let child_pid = || {
        fs::read_to_string(&pidfile)
            .ok()
            .and_then(|t| t.trim().parse::<i32>().ok())
    };
    assert!(
        wait_until(Duration::from_secs(15), || pauses
            .join("probe.before-cleanup.reached")
            .exists()
            && child_pid().is_some()),
        "the probe's child never started before the cleanup"
    );
    // Recorded by identity before the go lets the cleanup end it (its pid
    // could name another process after that).
    let child = child_pid().unwrap();
    let _cleanup = common::KillPids::new(vec![child]);
    fs::write(pauses.join("probe.before-cleanup.go"), "").unwrap();
    assert_eq!(wait.wait(), Some(1), "{}", wait.stderr());
    // A stop delivered late takes effect asynchronously: give it a moment.
    std::thread::sleep(Duration::from_millis(300));
    assert!(
        ferric::procinfo::alive(child) && !ferric::procinfo::is_stopped(child),
        "a child whose stop wasn't confirmed was left stopped (or killed)"
    );
}

#[test]
fn a_timed_out_probe_tree_deeper_than_ten_generations_is_killed() {
    // The timed-out `rustc` probe starts a chain of 12 nested shells, each
    // the parent of the next. Every one of them, the deepest included, must
    // be gone after the cleanup: the walk has no depth cap.
    let repo = repo(1, "");
    let pids = repo.sb.root.join("chain.pids");
    let chain = repo.sb.root.join("chain");
    script(
        &chain,
        &format!(
            r#"echo $$ >> '{pids}'
if [ "$1" -gt 0 ]; then "$0" $(($1 - 1)) & wait; else exec sleep 60; fi"#,
            pids = pids.display(),
        ),
    );
    script(
        &repo.sb.root.join("real/rustc"),
        &format!("'{}' 12 &\nwait", chain.display()),
    );
    // Barrier: the cleanup waits at its start until the whole chain runs
    // (the timeout alone could end the probe before it forks under load).
    let pauses = repo.sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("probe.before-cleanup:{}", pauses.display());
    let mut wait = repo.ferric(
        0,
        &["prewarm", "--wait", "--timeout", "2"],
        &[("FERRIC_TEST_PAUSE", &spec)],
    );
    let read_pids = || -> Vec<i32> {
        fs::read_to_string(&pids)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| l.trim().parse().ok())
            .collect()
    };
    let started = wait_until(Duration::from_secs(15), || {
        pauses.join("probe.before-cleanup.reached").exists() && read_pids().len() == 13
    });
    let _cleanup = common::KillPids::new(read_pids());
    assert!(started, "the chain didn't start in full: {:?}", read_pids());
    fs::write(pauses.join("probe.before-cleanup.go"), "").unwrap();
    assert_eq!(wait.wait(), Some(1), "{}", wait.stderr());
    let all = read_pids();
    assert!(
        wait_until(Duration::from_secs(3), || all.iter().all(
            |&pid| !ferric::procinfo::alive(pid) || ferric::procinfo::is_zombie(pid)
        )),
        "part of a deep probe tree survived the cleanup: {:?}",
        all.iter()
            .filter(|&&pid| ferric::procinfo::alive(pid) && !ferric::procinfo::is_zombie(pid))
            .collect::<Vec<_>>()
    );
}
