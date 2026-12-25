//! Phase 06: the free-space floor. The decision table, the floors'
//! validation, and the shim: refuse with 88, wait holding nothing then
//! admit, re-check before launch, the override, nested builds, the
//! commands that free space, unreadable free space, the wait's limit and
//! cancel, and the volumes read. Free bytes come from
//! `FERRIC_TEST_FREE_BYTES` (debug builds only): a file the test rewrites
//! to "free" space while a build waits.

mod common;

use std::fs;
use std::path::Path;
use std::time::Duration;

use common::{Sandbox, wait_until};
use ferric::config::Floors;
use ferric::home::Pool;
use ferric::space::{Level, bytes, decide, existing_ancestor, invalid};

const GIB: u64 = 1 << 30;

/// A fake real cargo that answers `metadata` from `$PWD` and logs only
/// other commands.
const CARGO: &str = r#"if case " $* " in *" metadata "*) true ;; *) false ;; esac; then
  echo "{\"workspace_root\":\"$PWD\",\"target_directory\":\"$PWD/target\",\"build_directory\":\"$PWD/target\"}"; exit 0
fi
mkdir -p "$PWD/target/debug"
echo ran >> "$LOG""#;

fn floors() -> Floors {
    Floors {
        soft_gib: 250,
        hard_gib: 150,
        refuse_gib: 50,
        cold_reserve_gib: 25,
        wait_max_s: 1800,
    }
}

#[test]
fn the_decision_table_at_every_boundary() {
    let f = floors();
    for (free, warm, cold) in [
        (250 * GIB, Level::Admit, Level::Warn),
        (250 * GIB - 1, Level::Warn, Level::Warn),
        (275 * GIB, Level::Admit, Level::Admit),
        (275 * GIB - 1, Level::Admit, Level::Warn),
        (150 * GIB, Level::Warn, Level::Wait),
        (150 * GIB - 1, Level::Wait, Level::Wait),
        (175 * GIB, Level::Warn, Level::Warn),
        (175 * GIB - 1, Level::Warn, Level::Wait),
        (50 * GIB, Level::Wait, Level::Refuse),
        (50 * GIB - 1, Level::Refuse, Level::Refuse),
        (75 * GIB, Level::Wait, Level::Wait),
        (75 * GIB - 1, Level::Wait, Level::Refuse),
    ] {
        assert_eq!(decide(free, &f, false), warm, "{free} bytes, warm");
        assert_eq!(decide(free, &f, true), cold, "{free} bytes, cold");
    }
}

#[test]
fn saturation_near_zero_and_the_top() {
    let f = floors();
    assert_eq!(decide(0, &f, false), Level::Refuse);
    assert_eq!(decide(0, &f, true), Level::Refuse);
    assert_eq!(decide(GIB, &f, true), Level::Refuse);
    assert_eq!(decide(u64::MAX, &f, false), Level::Admit);
    assert_eq!(decide(u64::MAX, &f, true), Level::Admit);
    let huge = Floors {
        soft_gib: u64::MAX,
        hard_gib: u64::MAX,
        refuse_gib: u64::MAX,
        cold_reserve_gib: u64::MAX,
        wait_max_s: u64::MAX,
    };
    assert_eq!(bytes(u64::MAX), u64::MAX);
    assert_eq!(decide(u64::MAX, &huge, true), Level::Refuse);
}

#[test]
fn invalid_floors_are_rejected() {
    assert!(invalid(&floors()).is_none());
    let mut f = floors();
    f.refuse_gib = 200;
    assert!(invalid(&f).is_some_and(|why| why.contains("refuse_gib")));
    let mut f = floors();
    f.hard_gib = 300;
    assert!(invalid(&f).is_some_and(|why| why.contains("hard_gib")));
    let mut f = floors();
    f.cold_reserve_gib = ferric::space::MAX_FLOOR_GIB + 1;
    assert!(invalid(&f).is_some());
    // Through the config file too.
    let sb = Sandbox::new(1, "true");
    sb.config("[floors]\nsoft_gib = 100\nhard_gib = 150\nrefuse_gib = 50\n");
    let error = ferric::config::Config::load(&sb.home()).unwrap_err();
    assert!(format!("{error:#}").contains("hard_gib"), "{error:#}");
}

#[test]
fn a_target_that_doesnt_exist_yet_maps_to_its_ancestor() {
    let sb = Sandbox::new(1, "true");
    let target = sb.root.join("ws/target/not/yet");
    assert_eq!(
        existing_ancestor(&target).unwrap(),
        sb.root.join("ws/target")
    );
    // The same volume: the two readings differ only by what other
    // processes wrote meanwhile.
    let free = ferric::space::free_bytes(&target).unwrap();
    let root = ferric::space::free_bytes(&sb.root).unwrap();
    assert!(free.abs_diff(root) < GIB, "{free} vs {root}");
}

/// `cargo <args>` through the shim, with `CARGO_TARGET_DIR` set to the
/// workspace's target unless `envs` sets it: a pass-through build (the
/// sandbox is no git checkout) whose output path can't be told isn't
/// checked by the floor at all.
fn cargo(sb: &Sandbox, args: &[&str], envs: &[(&str, &str)]) -> common::Supervised {
    let target = sb.root.join("ws/target");
    let mut all: Vec<(&str, &str)> = envs.to_vec();
    if !envs.iter().any(|(k, _)| *k == "CARGO_TARGET_DIR") {
        all.push(("CARGO_TARGET_DIR", target.to_str().unwrap()));
    }
    sb.cargo(args, &all)
}

/// Makes the sandbox's workspace a git checkout with no target yet, so its
/// target is new: a `cold` build.
fn new_checkout(sb: &Sandbox) {
    let ws = sb.root.join("ws");
    fs::remove_dir_all(ws.join("target")).unwrap();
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

/// A free-bytes file holding `gib` GiB.
fn free_file(sb: &Sandbox, gib: u64) -> std::path::PathBuf {
    let path = sb.root.join("free-bytes");
    set_free(&path, gib);
    path
}

fn set_free(path: &Path, gib: u64) {
    let temporary = path.with_extension("tmp");
    fs::write(&temporary, (gib * GIB).to_string()).unwrap();
    fs::rename(&temporary, path).unwrap();
}

fn events(sb: &Sandbox, kind: &str) -> usize {
    fs::read_to_string(sb.home().events_path())
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains(&format!("\"kind\":\"{kind}\"")))
        .count()
}

fn event_rows(sb: &Sandbox, kind: &str) -> Vec<serde_json::Value> {
    fs::read_to_string(sb.home().events_path())
        .unwrap_or_default()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|event| event["kind"].as_str() == Some(kind))
        .collect()
}

fn held(sb: &Sandbox, pool: Pool) -> usize {
    ferric::slots::usage(&sb.pool(pool)).map_or(0, |u| u.held.len())
}

fn space_waiting(sb: &Sandbox) -> usize {
    ferric::slots::usage(&sb.home().slots_dir().join("space")).map_or(0, |u| u.waiting.len())
}

#[test]
fn the_shim_refuses_below_the_refuse_floor() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let free = free_file(&sb, 10);
    let mut run = cargo(
        &sb,
        &["build"],
        &[("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap())],
    );
    assert_eq!(run.wait(), Some(88), "{}", run.stderr());
    assert!(run.stderr().contains("refuse floor"));
    assert!(sb.log_lines().is_empty(), "a refused build ran");
    assert_eq!(events(&sb, "space.refused"), 1);
}

#[test]
fn a_cold_build_below_the_hard_floor_waits_holding_nothing_then_runs() {
    // 160 GiB free: above the hard floor (150) for a warm build, below it
    // for a cold one (reserve 25). The new target is cold: it waits at
    // once, never taking `cold` or `build` meanwhile, and runs once space
    // is freed.
    let sb = Sandbox::new(1, CARGO);
    new_checkout(&sb);
    let free = free_file(&sb, 160);
    let mut run = cargo(
        &sb,
        &["build"],
        &[
            ("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap()),
            ("FERRIC_TEST_SPACE_POLL_MS", "100"),
        ],
    );
    assert!(
        wait_until(Duration::from_secs(15), || space_waiting(&sb) == 1),
        "the build never waited for space"
    );
    for _ in 0..8 {
        assert_eq!(
            held(&sb, Pool::Cold),
            0,
            "a build waiting for space held `cold`"
        );
        assert_eq!(
            held(&sb, Pool::Build),
            0,
            "a build waiting for space held `build`"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(sb.log_lines().is_empty());
    assert_eq!(events(&sb, "space.wait"), 1);
    set_free(&free, 500);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(sb.log_lines(), vec!["ran"]);
    assert_eq!(space_waiting(&sb), 0, "the waiter record stayed");
}

#[test]
fn a_wait_that_falls_below_the_refuse_floor_refuses() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let free = free_file(&sb, 120);
    let mut run = cargo(
        &sb,
        &["build"],
        &[
            ("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap()),
            ("FERRIC_TEST_SPACE_POLL_MS", "100"),
        ],
    );
    assert!(wait_until(Duration::from_secs(15), || space_waiting(&sb) == 1));
    set_free(&free, 20);
    assert_eq!(run.wait(), Some(88), "{}", run.stderr());
    assert!(sb.log_lines().is_empty());
}

#[test]
fn space_lost_before_launch_releases_every_lock_and_waits() {
    // Enough space at the first check. Holding every lock, just before the
    // re-check, space falls below the hard floor: the build releases its
    // locks and waits holding nothing, then runs once space is back.
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let free = free_file(&sb, 500);
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("space.before-recheck:{}", pauses.display());
    let mut run = cargo(
        &sb,
        &["build"],
        &[
            ("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap()),
            ("FERRIC_TEST_SPACE_POLL_MS", "100"),
            ("FERRIC_TEST_PAUSE", &spec),
        ],
    );
    assert!(
        wait_until(Duration::from_secs(15), || pauses
            .join("space.before-recheck.reached")
            .exists()),
        "the build never reached its re-check"
    );
    assert_eq!(held(&sb, Pool::Build), 1, "the build doesn't hold its slot");
    set_free(&free, 100);
    fs::write(pauses.join("space.before-recheck.go"), "").unwrap();
    assert!(
        wait_until(Duration::from_secs(15), || space_waiting(&sb) == 1),
        "the build didn't go back to wait for space"
    );
    assert_eq!(held(&sb, Pool::Build), 0, "it waits holding its slot");
    assert_eq!(events(&sb, "space.recheck"), 1);
    assert!(sb.log_lines().is_empty());
    set_free(&free, 500);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(sb.log_lines(), vec!["ran"]);
}

#[test]
fn the_override_turns_the_floor_off() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let free = free_file(&sb, 1);
    let mut run = cargo(
        &sb,
        &["build"],
        &[
            ("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap()),
            ("FERRIC_SPACE_FLOORS", "off"),
        ],
    );
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(sb.log_lines(), vec!["ran"]);
    assert_eq!(events(&sb, "space.override"), 1);
}

#[test]
fn a_nested_build_never_waits_for_space() {
    // The outer build passes the floor and holds the only `build` slot.
    // Space then falls below the hard floor, and its build script runs a
    // nested cargo. The nested build runs under its ancestor's slot: it
    // must not wait for space while that slot is held.
    let sb = Sandbox::new(
        1,
        r#"if [ -n "$NESTED" ]; then echo "nested ran" >> "$LOG"; exit 0; fi
echo $((100 * 1073741824)) > "$FERRIC_TEST_FREE_BYTES.tmp" && mv "$FERRIC_TEST_FREE_BYTES.tmp" "$FERRIC_TEST_FREE_BYTES"
NESTED=1 cargo build
echo "rc $?" >> "$LOG""#,
    );
    let free = free_file(&sb, 500);
    let mut run = cargo(
        &sb,
        &["build"],
        &[
            ("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap()),
            ("FERRIC_TEST_SPACE_POLL_MS", "100"),
        ],
    );
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(sb.log_lines(), vec!["nested ran", "rc 0"]);
}

#[test]
fn a_build_whose_nesting_is_unknown_never_waits_for_space() {
    // The outer build holds a `build` slot. Space falls below the hard
    // floor, and its nested cargo can't verify the outer holder (injected),
    // so it can't tell whether it nests. It may take the free slot, but it
    // must not wait for space while its possible ancestor holds a slot.
    let sb = Sandbox::new(
        2,
        r#"if [ -n "$NESTED" ]; then echo "nested ran" >> "$LOG"; exit 0; fi
echo $((100 * 1073741824)) > "$FERRIC_TEST_FREE_BYTES.tmp" && mv "$FERRIC_TEST_FREE_BYTES.tmp" "$FERRIC_TEST_FREE_BYTES"
FERRIC_TEST_FAULT="holder-verify" NESTED=1 cargo build
echo "rc $?" >> "$LOG""#,
    );
    let free = free_file(&sb, 500);
    let mut run = cargo(
        &sb,
        &["build"],
        &[
            ("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap()),
            ("FERRIC_TEST_SPACE_POLL_MS", "100"),
        ],
    );
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(sb.log_lines(), vec!["nested ran", "rc 0"]);
    assert_eq!(space_waiting(&sb), 0);
}

#[test]
fn the_floor_reads_the_targets_volume() {
    // cargo's build directory is configured apart from the target, on the
    // same volume. The floor reads both; with equal readings the first, the
    // target's, is named: checked through the path the event names.
    let sb = Sandbox::new(
        1,
        r#"if case " $* " in *" metadata "*) true ;; *) false ;; esac; then
  echo "{\"workspace_root\":\"$PWD\",\"target_directory\":\"$PWD/target\",\"build_directory\":\"$PWD/build-elsewhere\"}"; exit 0
fi
mkdir -p "$PWD/target/debug"
echo ran >> "$LOG""#,
    );
    new_checkout(&sb);
    let free = free_file(&sb, 200);
    let mut run = cargo(
        &sb,
        &["build"],
        &[("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap())],
    );
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    let low = fs::read_to_string(sb.home().events_path())
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains("\"kind\":\"space.low\""))
        .map(str::to_owned)
        .collect::<Vec<_>>();
    assert_eq!(low.len(), 1, "{low:?}");
    let target = sb.root.join("ws/target");
    assert!(
        low[0].contains(&format!("\"path\":\"{}\"", target.display())),
        "the floor read another path: {}",
        low[0]
    );
}

#[test]
fn a_relative_path_that_doesnt_exist_maps_to_the_current_directory() {
    let sb = Sandbox::new(1, "true");
    let out = sb
        .command(common::FERRIC)
        .args(["space", "--json", "--path", "not/yet/there"])
        .stdout(std::process::Stdio::piped())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        report["volume"].as_str(),
        Some(sb.root.join("ws").to_str().unwrap()),
        "{report}"
    );
}

#[test]
fn a_cold_waiter_whose_target_gets_built_is_warm_again() {
    // A new target's build waits at 160 GiB (cold: hard 150 + reserve 25).
    // Another cargo builds the target meanwhile: the waiter chooses its
    // class again, warm now, and 160 GiB is enough for a warm build.
    let sb = Sandbox::new(1, CARGO);
    new_checkout(&sb);
    let free = free_file(&sb, 160);
    let mut run = cargo(
        &sb,
        &["build"],
        &[
            ("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap()),
            ("FERRIC_TEST_SPACE_POLL_MS", "100"),
        ],
    );
    assert!(
        wait_until(Duration::from_secs(15), || space_waiting(&sb) == 1),
        "the cold build never waited for space"
    );
    let target = sb.root.join("ws/target");
    fs::create_dir_all(&target).unwrap();
    fs::write(target.join(".rustc_info.json"), "{}").unwrap();
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(sb.log_lines(), vec!["ran"]);
    assert_eq!(events(&sb, "space.reclassify"), 1);
}

#[test]
fn a_build_directory_change_during_the_lease_wait_restarts_admission() {
    let sb = Sandbox::new(
        1,
        r#"if [ "$1" = metadata ]; then
  echo "{\"workspace_root\":\"$PWD\",\"target_directory\":\"$PWD/target\",\"build_directory\":\"$PWD/$(cat ../build-dir)\"}"; exit 0
fi
echo ran >> "$LOG""#,
    );
    new_checkout(&sb);
    let setting = sb.root.join("build-dir");
    fs::write(&setting, "target").unwrap();
    let free = sb.root.join("free-by-path");
    let changed = sb.root.join("ws/changed");
    set_free_by_path(&free, &[(&sb.root, Some(500)), (&changed, Some(10))]);
    let point = "lease.acquired";
    let pause = format!("{point}:{}", sb.root.display());
    let mut run = sb.cargo(
        &["build"],
        &[
            ("FERRIC_TEST_PAUSE", &pause),
            ("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap()),
        ],
    );
    assert!(wait_until(Duration::from_secs(12), || sb
        .root
        .join(format!("{point}.reached"))
        .exists()));
    fs::write(&setting, "changed").unwrap();
    fs::write(sb.root.join(format!("{point}.go")), "").unwrap();
    assert_eq!(
        run.wait(),
        Some(88),
        "stale layout bypassed the new volume floor"
    );
    assert!(run.stderr().contains(changed.to_str().unwrap()));
    assert!(sb.log_lines().is_empty());
}

#[test]
fn a_build_directory_on_a_fuller_volume_counts() {
    // cargo's build directory is configured apart from the target, on a
    // volume with less space (injected per path): the floor uses the
    // lowest free space of the two, so the build waits until the build
    // directory's volume has space again.
    let sb = Sandbox::new(
        1,
        r#"if case " $* " in *" metadata "*) true ;; *) false ;; esac; then
  echo "{\"workspace_root\":\"$PWD\",\"target_directory\":\"$PWD/target\",\"build_directory\":\"$PWD/build-elsewhere\"}"; exit 0
fi
mkdir -p "$PWD/target/debug"
echo ran >> "$LOG""#,
    );
    new_checkout(&sb);
    let ws = sb.root.join("ws");
    let free = sb.root.join("free-by-path");
    let write = |target_gib: u64, build_gib: u64| {
        let text = format!(
            "{} {}\n{} {}\n",
            ws.join("target").display(),
            target_gib * GIB,
            ws.join("build-elsewhere").display(),
            build_gib * GIB
        );
        let temporary = free.with_extension("tmp");
        fs::write(&temporary, text).unwrap();
        fs::rename(&temporary, &free).unwrap();
    };
    write(500, 100);
    let mut run = cargo(
        &sb,
        &["build"],
        &[
            ("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap()),
            ("FERRIC_TEST_SPACE_POLL_MS", "100"),
        ],
    );
    assert!(
        wait_until(Duration::from_secs(15), || space_waiting(&sb) == 1),
        "the build didn't wait for the build directory's volume"
    );
    assert!(sb.log_lines().is_empty());
    write(500, 500);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(sb.log_lines(), vec!["ran"]);
}

#[test]
fn an_unreadable_volume_doesnt_hide_a_full_one() {
    // The target's volume is below the refuse floor; the build directory's
    // can't be read (injected). The readable one decides: refused.
    let sb = Sandbox::new(
        1,
        r#"if case " $* " in *" metadata "*) true ;; *) false ;; esac; then
  echo "{\"workspace_root\":\"$PWD\",\"target_directory\":\"$PWD/target\",\"build_directory\":\"$PWD/build-elsewhere\"}"; exit 0
fi
mkdir -p "$PWD/target/debug"
echo ran >> "$LOG""#,
    );
    new_checkout(&sb);
    let ws = sb.root.join("ws");
    let free = sb.root.join("free-by-path");
    fs::write(
        &free,
        format!(
            "{} {}\n{} unreadable\n",
            ws.join("target").display(),
            10 * GIB,
            ws.join("build-elsewhere").display()
        ),
    )
    .unwrap();
    let mut run = cargo(
        &sb,
        &["build"],
        &[("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap())],
    );
    assert_eq!(run.wait(), Some(88), "{}", run.stderr());
    assert!(sb.log_lines().is_empty());
}

/// Writes a free-bytes file of `PATH BYTES` lines (the longest prefix of a
/// path gives its value; `None`: unreadable).
fn set_free_by_path(file: &Path, values: &[(&Path, Option<u64>)]) {
    let text: String = values
        .iter()
        .map(|(path, gib)| {
            format!(
                "{} {}\n",
                path.display(),
                gib.map_or_else(|| "unreadable".to_owned(), |g| (g * GIB).to_string())
            )
        })
        .collect();
    let temporary = file.with_extension("tmp");
    fs::write(&temporary, text).unwrap();
    fs::rename(&temporary, file).unwrap();
}

/// The `path` of every event of `kind`.
fn event_paths(sb: &Sandbox, kind: &str) -> Vec<String> {
    fs::read_to_string(sb.home().events_path())
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|e| e["kind"] == kind)
        .map(|e| e["path"].as_str().unwrap_or_default().to_owned())
        .collect()
}

#[test]
fn cargo_clean_and_uninstall_are_never_stopped_by_the_floor() {
    // 10 GiB free, below the refuse floor: the commands that free space
    // still run (they keep their slot).
    let sb = Sandbox::new(1, r#"echo "ran $1" >> "$LOG""#);
    let free = free_file(&sb, 10);
    for args in [&["clean"][..], &["uninstall", "foo"][..]] {
        let mut run = cargo(
            &sb,
            args,
            &[("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap())],
        );
        assert_eq!(run.wait(), Some(0), "{args:?}: {}", run.stderr());
    }
    assert_eq!(sb.log_lines(), vec!["ran clean", "ran uninstall"]);
    assert_eq!(events(&sb, "space.refused"), 0);
    // Any other heavy command is refused at this level.
    let mut run = cargo(
        &sb,
        &["build"],
        &[("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap())],
    );
    assert_eq!(run.wait(), Some(88), "{}", run.stderr());
}

#[test]
fn a_nested_build_below_the_refuse_floor_is_refused() {
    // The outer build passes the floor and holds the only `build` slot.
    // Space then falls below the refuse floor, and its build script runs a
    // nested cargo: it is refused at once (exit 88), with no wait.
    let sb = Sandbox::new(
        1,
        r#"if [ -n "$NESTED" ]; then echo "nested ran" >> "$LOG"; exit 0; fi
echo $((10 * 1073741824)) > "$FERRIC_TEST_FREE_BYTES.tmp" && mv "$FERRIC_TEST_FREE_BYTES.tmp" "$FERRIC_TEST_FREE_BYTES"
NESTED=1 cargo build
echo "rc $?" >> "$LOG""#,
    );
    let free = free_file(&sb, 500);
    let mut run = cargo(
        &sb,
        &["build"],
        &[
            ("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap()),
            ("FERRIC_TEST_SPACE_POLL_MS", "100"),
        ],
    );
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(sb.log_lines(), vec!["rc 88"]);
    assert_eq!(events(&sb, "space.refused"), 1);
    assert_eq!(space_waiting(&sb), 0);
}

#[test]
fn an_unreadable_free_space_admits_the_build() {
    // The free space can't be read at all: the build goes on, and says so.
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let missing = sb.root.join("no-such-free-bytes");
    let mut run = cargo(
        &sb,
        &["build"],
        &[("FERRIC_TEST_FREE_BYTES", missing.to_str().unwrap())],
    );
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(sb.log_lines(), vec!["ran"]);
    // Read at admission and again before launch: an event each, one line.
    assert_eq!(events(&sb, "space.unknown"), 2);
    assert_eq!(
        run.stderr().matches("can't read the free space").count(),
        1,
        "{}",
        run.stderr()
    );
}

#[test]
fn an_unreadable_free_space_during_a_wait_admits_the_build() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let free = free_file(&sb, 120);
    let mut run = cargo(
        &sb,
        &["build"],
        &[
            ("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap()),
            ("FERRIC_TEST_SPACE_POLL_MS", "100"),
        ],
    );
    assert!(
        wait_until(Duration::from_secs(15), || space_waiting(&sb) == 1),
        "the build never waited for space"
    );
    fs::write(&free, "unreadable").unwrap();
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(sb.log_lines(), vec!["ran"]);
    // In the wait, and again before launch.
    assert_eq!(events(&sb, "space.unknown"), 2);
    assert_eq!(space_waiting(&sb), 0, "the waiter record stayed");
}

#[test]
fn an_unreadable_free_space_at_the_recheck_admits_the_build_and_says_so() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let free = free_file(&sb, 500);
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("space.before-recheck:{}", pauses.display());
    let mut run = cargo(
        &sb,
        &["build"],
        &[
            ("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap()),
            ("FERRIC_TEST_PAUSE", &spec),
        ],
    );
    assert!(
        wait_until(Duration::from_secs(15), || pauses
            .join("space.before-recheck.reached")
            .exists()),
        "the build never reached its re-check"
    );
    fs::write(&free, "unreadable").unwrap();
    fs::write(pauses.join("space.before-recheck.go"), "").unwrap();
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(sb.log_lines(), vec!["ran"]);
    assert_eq!(events(&sb, "space.unknown"), 1);
    assert_eq!(events(&sb, "space.recheck"), 0);
}

#[test]
fn a_build_canceled_while_it_waits_for_space_leaves_nothing_held() {
    // TERM to a build that waits for space: it ends, nothing ran, and it
    // held no slot; its waiter record goes with it.
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let free = free_file(&sb, 120);
    let mut run = cargo(
        &sb,
        &["build"],
        &[
            ("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap()),
            ("FERRIC_TEST_SPACE_POLL_MS", "100"),
        ],
    );
    assert!(
        wait_until(Duration::from_secs(15), || space_waiting(&sb) == 1),
        "the build never waited for space"
    );
    run.signal(libc::SIGTERM);
    assert_eq!(run.wait(), Some(128 + libc::SIGTERM));
    assert!(sb.log_lines().is_empty(), "a canceled build ran");
    assert_eq!(held(&sb, Pool::Build), 0);
    assert_eq!(space_waiting(&sb), 0, "a canceled waiter still counts");
    // Space is back: the next build runs at once.
    set_free(&free, 500);
    let mut next = cargo(
        &sb,
        &["build"],
        &[("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap())],
    );
    assert_eq!(next.wait(), Some(0), "{}", next.stderr());
    assert_eq!(sb.log_lines(), vec!["ran"]);
}

#[test]
fn the_recheck_releases_the_class_slots_and_the_lease() {
    recheck("build");
    recheck("check");
}

fn recheck(command: &str) {
    // A new target in a git checkout: a `cold` build, which takes `cold`
    // and `build`, then the target's lease. Space falls below the hard
    // floor just before its re-check: it releases all of them while it
    // waits.
    let sb = Sandbox::new(1, CARGO);
    new_checkout(&sb);
    if command == "check" {
        assert!(sb.enable_check_slot());
    }
    let free = free_file(&sb, 500);
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("space.before-recheck:{}", pauses.display());
    let mut run = cargo(
        &sb,
        &[command],
        &[
            ("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap()),
            ("FERRIC_TEST_SPACE_POLL_MS", "100"),
            ("FERRIC_TEST_PAUSE", &spec),
        ],
    );
    assert!(
        wait_until(Duration::from_secs(15), || pauses
            .join("space.before-recheck.reached")
            .exists()),
        "the build never reached its re-check"
    );
    let id = ferric::target::target_id(&sb.root.join("ws/target"));
    let lease_free =
        || ferric::lease::try_exclusive(&sb.home(), &id).is_ok_and(|lease| lease.is_some());
    assert_eq!(held(&sb, Pool::Cold), 1, "the build doesn't hold `cold`");
    assert_eq!(held(&sb, Pool::Build), 1, "the build doesn't hold `build`");
    assert!(!lease_free(), "the build doesn't hold its lease");
    if command == "check" {
        let usage = ferric::slots::usage(&sb.pool(Pool::Build)).unwrap();
        assert_eq!(usage.held[0].slot, 3);
    }
    set_free(&free, 100);
    fs::write(pauses.join("space.before-recheck.go"), "").unwrap();
    assert!(
        wait_until(Duration::from_secs(15), || space_waiting(&sb) == 1),
        "the build didn't go back to wait for space"
    );
    assert_eq!(held(&sb, Pool::Cold), 0, "it waits holding `cold`");
    assert_eq!(held(&sb, Pool::Build), 0, "it waits holding `build`");
    assert!(lease_free(), "it waits holding its lease");
    assert!(sb.log_lines().is_empty());
    set_free(&free, 500);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(sb.log_lines(), vec!["ran"]);
    if command == "check" {
        let home = sb.home();
        let lease = ferric::lease::try_exclusive(&home, &id).unwrap().unwrap();
        let trace = sb.root.join("trace");
        let env = [("FERRIC_TEST_TRACE", trace.to_str().unwrap())];
        let mut next = cargo(&sb, &[command], &env);
        assert!(wait_until(Duration::from_secs(10), || {
            fs::read_to_string(&trace).is_ok_and(|text| text.contains("lease.waiting"))
        }));
        let mut entry = ferric::target::entry(&home, &id).unwrap();
        entry.generation += 1;
        let dir = ferric::fsat::Dir::open_last(&home.targets_dir()).unwrap();
        let bytes = serde_json::to_vec(&entry).unwrap();
        dir.write_atomic(format!("{id}.json").as_ref(), &bytes, true)
            .unwrap();
        drop(lease);
        assert_eq!(next.wait(), Some(0));
        let target = sb.root.join("ws/target");
        let message = format!(
            "{} changed while ferric waited; checking it again",
            target.display()
        );
        let stderr = next.stderr();
        assert!(stderr.contains(&message), "{stderr}");
        assert_eq!(events(&sb, "lease.restart"), 1);
    }
}

#[test]
fn a_wait_gives_up_after_wait_max_s() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    sb.config("[floors]\nwait_max_s = 1\n");
    let free = free_file(&sb, 120);
    let mut run = cargo(
        &sb,
        &["build"],
        &[
            ("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap()),
            ("FERRIC_TEST_SPACE_POLL_MS", "100"),
        ],
    );
    assert_eq!(run.wait(), Some(88), "{}", run.stderr());
    let elapsed = run.started.elapsed();
    assert!(run.stderr().contains("wait_max_s"), "{}", run.stderr());
    assert!(sb.log_lines().is_empty());
    assert_eq!(events(&sb, "space.wait"), 1);
    assert_eq!(events(&sb, "space.wait_timeout"), 1);
    assert_eq!(space_waiting(&sb), 0);
    assert!(elapsed >= Duration::from_secs(1), "{elapsed:?}");
}

#[test]
fn a_space_relayout_announces_the_first_unverified_target_once() {
    for (initial, free_after, expected) in [
        ("verified", 500, 0),
        ("guess", 500, 0),
        ("verified", 10, 88),
    ] {
        let sb = Sandbox::new(
            1,
            r#"if [ "$1" = metadata ]; then
  if [ -f ../probed ]; then
    echo "$FREE_AFTER" > "$FERRIC_TEST_FREE_BYTES"
    exit 1
  fi
  : > ../probed
  [ "$INITIAL" = verified ] || exit 1
  echo "{\"workspace_root\":\"$PWD\",\"target_directory\":\"$PWD/target\"}"; exit 0
fi
echo ran >> "$LOG""#,
        );
        new_checkout(&sb);
        let free = free_file(&sb, 100);
        let mut run = sb.cargo(
            &["build"],
            &[
                ("INITIAL", initial),
                ("FREE_AFTER", &(free_after * GIB).to_string()),
                ("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap()),
                ("FERRIC_TEST_SPACE_POLL_MS", "10"),
            ],
        );
        assert_eq!(run.wait(), Some(expected), "{}", run.stderr());
        assert_eq!(events(&sb, "space.wait"), 1);
        let warnings = run
            .stderr()
            .matches("cannot verify the target directory")
            .count();
        assert_eq!(warnings, 1, "warn once across relayout: {initial}");
        let rows = event_rows(&sb, "target.unverified");
        assert_eq!(rows.len(), 1);
        assert_eq!(
            rows[0]["target"],
            sb.root.join("ws/target").to_str().unwrap()
        );
        assert_eq!(events(&sb, "target.nonstandard"), 0);
        assert_eq!(sb.log_lines().len(), usize::from(expected == 0));
    }
}

#[test]
fn a_waiting_build_resolves_its_layout_again() {
    // The target directory comes from a file metadata reads (as cargo's
    // config would give it). The build waits: its target's volume is low.
    // The file then names a target on a volume with space: the waiter
    // resolves its layout again, holding nothing, and runs.
    let sb = Sandbox::new(
        1,
        r#"if case " $* " in *" metadata "*) true ;; *) false ;; esac; then
  echo "{\"workspace_root\":\"$PWD\",\"target_directory\":\"$(cat "$PWD/../target-name")\"}"; exit 0
fi
echo ran >> "$LOG""#,
    );
    new_checkout(&sb);
    let ws = sb.root.join("ws");
    fs::write(
        sb.root.join("target-name"),
        ws.join("target").to_str().unwrap(),
    )
    .unwrap();
    let free = sb.root.join("free-by-path");
    set_free_by_path(
        &free,
        &[(&sb.root, Some(100)), (&ws.join("roomy"), Some(500))],
    );
    let mut run = cargo(
        &sb,
        &["build"],
        &[
            ("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap()),
            ("FERRIC_TEST_SPACE_POLL_MS", "50"),
        ],
    );
    assert!(
        wait_until(Duration::from_secs(15), || space_waiting(&sb) == 1),
        "the build never waited for space"
    );
    fs::write(
        sb.root.join("target-name"),
        ws.join("roomy").to_str().unwrap(),
    )
    .unwrap();
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(sb.log_lines(), vec!["ran"]);
    assert_eq!(events(&sb, "space.wait"), 1);
    assert_eq!(space_waiting(&sb), 0);
}

#[test]
fn a_pass_through_build_reads_the_output_paths_it_can_tell() {
    // Not a git checkout: pass-through. The workspace's volume is below
    // the refuse floor, another has space. Only paths the command line or
    // the environment give are read; a config file could move cargo's
    // defaults, so they are never guessed.
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let roomy = sb.root.join("roomy");
    let free = sb.root.join("free-by-path");
    set_free_by_path(&free, &[(&sb.root, Some(10)), (&roomy, Some(500))]);
    let free = free.to_str().unwrap();
    let roomy_text = roomy.to_str().unwrap();
    let output_unknown = || {
        fs::read_to_string(sb.home().events_path())
            .unwrap_or_default()
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|e| e["kind"] == "space.unknown" && e["reason"] == "output")
            .count()
    };
    // `CARGO_TARGET_DIR` on the volume with space: it runs.
    let mut run = sb.cargo(
        &["build"],
        &[
            ("FERRIC_TEST_FREE_BYTES", free),
            ("CARGO_TARGET_DIR", roomy_text),
        ],
    );
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    // A relative `--target-dir` (from `-C`'s directory) too.
    let mut run = sb.cargo(
        &[
            "-C",
            sb.root.to_str().unwrap(),
            "build",
            "--target-dir",
            "roomy/t",
        ],
        &[("FERRIC_TEST_FREE_BYTES", free)],
    );
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(output_unknown(), 0);
    // `CARGO_BUILD_TARGET_DIR` with a `--config` (which may set
    // `build.target-dir`, and beats it): unknown, not the variable's path.
    let mut run = sb.cargo(
        &["build", "--config", "build.target-dir=\"elsewhere\""],
        &[
            ("FERRIC_TEST_FREE_BYTES", free),
            ("CARGO_BUILD_TARGET_DIR", roomy_text),
        ],
    );
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(output_unknown(), 1);
    // Alone, it counts (on the volume with space).
    let mut run = sb.cargo(
        &["build"],
        &[
            ("FERRIC_TEST_FREE_BYTES", free),
            ("CARGO_BUILD_TARGET_DIR", roomy_text),
        ],
    );
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(output_unknown(), 1);
    // Nothing given: where it writes can't be told. Reported as unknown,
    // never guessed as the current directory or `<workspace>/target`, and
    // admitted.
    let mut run = sb.cargo(&["build"], &[("FERRIC_TEST_FREE_BYTES", free)]);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert!(
        run.stderr().contains("can't tell where"),
        "{}",
        run.stderr()
    );
    assert_eq!(output_unknown(), 2);
    // `cargo install` with its root on the volume with space: runs, its
    // build output (`TMPDIR`, unless a config file says otherwise) unknown.
    let mut run = sb.cargo(
        &["install", "foo"],
        &[
            ("FERRIC_TEST_FREE_BYTES", free),
            ("TMPDIR", roomy_text),
            ("CARGO_INSTALL_ROOT", roomy_text),
        ],
    );
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(output_unknown(), 3);
    assert_eq!(sb.log_lines().len(), 6);
    // No root given: `~/.cargo` (on the low volume) is never read in its
    // place, as a config file's `install.root` could move it.
    let mut run = sb.cargo(
        &["install", "foo"],
        &[("FERRIC_TEST_FREE_BYTES", free), ("TMPDIR", roomy_text)],
    );
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(output_unknown(), 4);
    assert_eq!(sb.log_lines().len(), 7);
    // Its `--root` on the low volume: refused, naming the root.
    let low_root = sb.root.join("low-root");
    let mut run = sb.cargo(
        &["install", "foo", "--root", low_root.to_str().unwrap()],
        &[("FERRIC_TEST_FREE_BYTES", free), ("TMPDIR", roomy_text)],
    );
    assert_eq!(run.wait(), Some(88), "{}", run.stderr());
    assert_eq!(
        event_paths(&sb, "space.refused"),
        vec![low_root.display().to_string()]
    );
    // A target directory on the low volume, the current one with space.
    set_free_by_path(
        Path::new(free),
        &[(&sb.root, Some(500)), (&roomy, Some(10))],
    );
    let mut run = sb.cargo(
        &["build"],
        &[
            ("FERRIC_TEST_FREE_BYTES", free),
            ("CARGO_TARGET_DIR", roomy_text),
        ],
    );
    assert_eq!(run.wait(), Some(88), "{}", run.stderr());
    assert_eq!(sb.log_lines().len(), 7);
}

#[test]
fn a_wait_after_admission_gets_its_own_limit() {
    // wait_max_s = 2. The build waits 1.5 s for space, is admitted, then
    // waits 3 s for the `build` slot (held by the test). Space falls below
    // the hard floor meanwhile: the re-check sends it back to wait. Only
    // time spent waiting for space counts, and a new wait starts again: it
    // waits, it isn't refused at once.
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    sb.config("[floors]\nwait_max_s = 2\n");
    let free = free_file(&sb, 120);
    let held = sb.hold_build_slot();
    let mut run = cargo(
        &sb,
        &["build"],
        &[
            ("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap()),
            ("FERRIC_TEST_SPACE_POLL_MS", "100"),
        ],
    );
    assert!(wait_until(Duration::from_secs(15), || space_waiting(&sb) == 1));
    std::thread::sleep(Duration::from_millis(1500));
    set_free(&free, 500);
    assert!(
        wait_until(Duration::from_secs(15), || sb.waiting() == 1),
        "the build never waited for its slot"
    );
    std::thread::sleep(Duration::from_secs(3));
    set_free(&free, 120);
    drop(held);
    assert!(
        wait_until(Duration::from_secs(15), || space_waiting(&sb) == 1),
        "the build didn't go back to wait for space: {:?}",
        run.exited()
    );
    // The new wait has its own 2 s (not the 0.5 s the first one left).
    std::thread::sleep(Duration::from_secs(1));
    assert!(run.exited().is_none(), "{}", run.stderr());
    assert_eq!(events(&sb, "space.wait_timeout"), 0);
    set_free(&free, 500);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(sb.log_lines(), vec!["ran"]);
}

#[test]
fn the_last_sleep_of_a_wait_never_passes_wait_max_s() {
    // A check every 10 s, a limit of 1 s: refused after about 1 s, not 10.
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    sb.config("[floors]\nwait_max_s = 1\n");
    let free = free_file(&sb, 120);
    let mut run = cargo(
        &sb,
        &["build"],
        &[
            ("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap()),
            ("FERRIC_TEST_SPACE_POLL_MS", "10000"),
        ],
    );
    assert_eq!(run.wait(), Some(88), "{}", run.stderr());
    let took = run.started.elapsed();
    assert!(took < Duration::from_secs(6), "{took:?}");
    assert!(took >= Duration::from_secs(1), "{took:?}");
}

#[test]
fn the_kache_stores_volume_counts() {
    // Kache on: its store is on a volume below the refuse floor, the
    // workspace's has space. The build is refused, naming the store.
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let kache = sb.root.join("tools/kache");
    fs::create_dir_all(kache.parent().unwrap()).unwrap();
    fs::write(&kache, "#!/bin/sh\nexit 0\n").unwrap();
    fs::set_permissions(&kache, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    sb.kache_on(&kache);
    let store = sb.home().kache_store();
    let free = sb.root.join("free-by-path");
    set_free_by_path(&free, &[(&sb.root, Some(500)), (&store, Some(10))]);
    let mut run = cargo(
        &sb,
        &["build"],
        &[
            ("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap()),
            ("FERRIC_KACHE", "1"),
        ],
    );
    assert_eq!(run.wait(), Some(88), "{}", run.stderr());
    assert!(sb.log_lines().is_empty());
    assert_eq!(
        event_paths(&sb, "space.refused"),
        vec![store.display().to_string()]
    );
}

#[test]
fn the_ancestor_lookup_climbs_only_past_a_missing_path() {
    let sb = Sandbox::new(1, "true");
    let locked = sb.root.join("locked");
    fs::create_dir_all(locked.join("inside")).unwrap();
    fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o000)).unwrap();
    let below = locked.join("inside/target");
    let result = existing_ancestor(&below);
    let read = ferric::space::free_bytes(&below);
    fs::set_permissions(&locked, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
    // No access to a component: an error, never the volume above it.
    let error = result.unwrap_err();
    assert_eq!(
        error.kind(),
        std::io::ErrorKind::PermissionDenied,
        "{error}"
    );
    // Missing components are climbed past.
    assert_eq!(
        existing_ancestor(&sb.root.join("ws/not/yet")).unwrap(),
        sb.root.join("ws")
    );
    // Nor does the reading fall back to that volume.
    if std::env::var_os(ferric::space::TEST_FREE_ENV).is_none() {
        assert!(read.is_err(), "{read:?}");
    }
}

#[test]
fn a_pass_through_build_reads_its_build_directory_when_it_is_given() {
    // Not a git checkout: pass-through. Its target directory has space; the
    // build directory `CARGO_BUILD_BUILD_DIR` gives is on a low volume.
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let roomy = sb.root.join("roomy");
    let low = sb.root.join("low-build");
    let free = sb.root.join("free-by-path");
    set_free_by_path(
        &free,
        &[(&sb.root, Some(500)), (&low, Some(10)), (&roomy, Some(500))],
    );
    let free = free.to_str().unwrap();
    let envs = |build_dir: &str| {
        vec![
            ("FERRIC_TEST_FREE_BYTES", free.to_owned()),
            ("CARGO_TARGET_DIR", roomy.to_str().unwrap().to_owned()),
            ("CARGO_BUILD_BUILD_DIR", build_dir.to_owned()),
        ]
    };
    let pairs = |v: &[(&'static str, String)]| -> Vec<(&'static str, String)> { v.to_vec() };
    let run = |args: &[&str], v: Vec<(&'static str, String)>| {
        let refs: Vec<(&str, &str)> = v.iter().map(|(k, val)| (*k, val.as_str())).collect();
        sb.cargo(args, &refs)
    };
    // Given: the lowest counts, and it names the build directory.
    let mut build = run(&["build"], pairs(&envs(low.to_str().unwrap())));
    assert_eq!(build.wait(), Some(88), "{}", build.stderr());
    assert_eq!(
        event_paths(&sb, "space.refused"),
        vec![low.display().to_string()]
    );
    // A `--config` can override the variable: not read.
    let mut build = run(
        &["build", "--config", "build.build-dir=\"elsewhere\""],
        pairs(&envs(low.to_str().unwrap())),
    );
    assert_eq!(build.wait(), Some(0), "{}", build.stderr());
    // A template, even one that starts with a real path on the low volume,
    // is cargo's to expand: not read.
    let template = format!("{}/{{workspace-path-hash}}", low.display());
    let mut build = run(&["build"], pairs(&envs(&template)));
    assert_eq!(build.wait(), Some(0), "{}", build.stderr());
    assert_eq!(sb.log_lines(), vec!["ran", "ran"]);
}

#[test]
fn slot_released_records_a_normal_build_hold_time() {
    let sb = Sandbox::new(
        1,
        r#"case " $* " in *" metadata "*) echo "{\"workspace_root\":\"$PWD\",\"target_directory\":\"$PWD/target\",\"build_directory\":\"$PWD/target\"}"; exit 0;; esac; sleep 0.4; echo ran >> "$LOG""#,
    );
    let mut run = cargo(&sb, &["build"], &[]);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    let acquired = event_rows(&sb, "slot.acquired");
    let released = event_rows(&sb, "slot.released");
    assert_eq!(acquired.len(), 1);
    assert_eq!(released.len(), 1);
    let acquired = &acquired[0];
    let released = &released[0];
    assert_eq!(released["schema"], 1);
    assert!(released["ts_ms"].as_u64().is_some());
    assert_eq!(released["kind"], "slot.released");
    assert!(released["pid"].as_u64().is_some());
    assert_eq!(released["pid"], acquired["pid"]);
    for field in ["pool", "slot", "command", "class"] {
        assert_eq!(released[field], acquired[field], "{field}");
    }
    assert!(released["pool"].as_str().is_some());
    assert!(released["slot"].as_u64().is_some());
    assert!(released["command"].as_str().is_some());
    assert!(released["class"].as_str().is_some());
    assert!(released["held_ms"].as_u64().is_some());
    assert!(released["held_ms"].as_u64().unwrap() >= 400);
}

#[test]
fn nested_builds_do_not_emit_their_own_slot_released_event() {
    let sb = Sandbox::new(
        1,
        r#"case " $* " in *" metadata "*) echo "{\"workspace_root\":\"$PWD\",\"target_directory\":\"$PWD/target\",\"build_directory\":\"$PWD/target\"}"; exit 0;; esac; if [ -z "$NESTED" ]; then NESTED=1 cargo build; fi; exit 0"#,
    );
    let mut run = cargo(&sb, &["build"], &[]);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    let acquired = event_rows(&sb, "slot.acquired");
    let nested = event_rows(&sb, "slot.nested");
    let released = event_rows(&sb, "slot.released");
    assert_eq!(acquired.len(), 1);
    assert_eq!(nested.len(), 1);
    assert_eq!(released.len(), 1);
    assert_eq!(released[0]["pid"], acquired[0]["pid"]);
    assert_ne!(released[0]["pid"], nested[0]["pid"]);
}

#[test]
fn slot_released_records_cold_and_build_pools() {
    let sb = Sandbox::new(1, CARGO);
    new_checkout(&sb);
    let mut run = cargo(&sb, &["build"], &[]);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    let acquired = event_rows(&sb, "slot.acquired");
    let released = event_rows(&sb, "slot.released");
    assert_eq!(acquired.len(), 2);
    assert_eq!(released.len(), 2);
    for pool in ["cold", "build"] {
        let acquired: Vec<_> = acquired
            .iter()
            .filter(|event| event["pool"] == pool)
            .collect();
        let released: Vec<_> = released
            .iter()
            .filter(|event| event["pool"] == pool)
            .collect();
        assert_eq!(acquired.len(), 1, "{pool}");
        assert_eq!(released.len(), 1, "{pool}");
        assert_eq!(released[0]["pid"], acquired[0]["pid"], "{pool}");
        assert_eq!(released[0]["slot"], acquired[0]["slot"], "{pool}");
    }
}

#[test]
fn an_event_log_that_is_a_fifo_never_holds_a_build() {
    // An event log that is a FIFO does not block the build, and nothing is
    // logged.
    let sb = Sandbox::new(1, CARGO);
    new_checkout(&sb);
    let path = sb.home().events_path();
    let _ = fs::remove_file(&path);
    let fifo = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    // SAFETY: a valid C string and mode.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let mut run = cargo(&sb, &["build"], &[]);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
}

#[test]
fn an_event_log_past_the_file_size_limit_is_not_written() {
    // With a soft file size limit, no event is written, whatever the size of
    // the log, and the build ends as usual.
    let sb = Sandbox::new(1, CARGO);
    new_checkout(&sb);
    let path = sb.home().events_path();
    let target = sb.root.join("ws/target");
    for (limit, size) in [("64", 200_000), ("4096", 0)] {
        fs::write(&path, vec![b'\n'; size]).unwrap();
        let out = sb
            .command("/bin/sh")
            .args(["-c", &format!("ulimit -f {limit} && exec \"$0\" build")])
            .arg(sb.home().shim_path())
            .env("CARGO_TARGET_DIR", &target)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0), "{out:?}");
        assert_eq!(fs::metadata(&path).unwrap().len(), size as u64);
    }
}

#[test]
fn a_holder_that_did_not_start_cleanly_is_not_reported_as_released() {
    let sb = Sandbox::new(1, CARGO);
    new_checkout(&sb);
    let mut run = cargo(
        &sb,
        &["build"],
        &[("FERRIC_TEST_FAULT", "holder-nonblock-error")],
    );
    assert_ne!(run.wait(), Some(0));
    assert_eq!(events(&sb, "slot.acquired"), 2);
    assert_eq!(events(&sb, "slot.released"), 0);
}

#[test]
fn an_event_log_that_is_a_symlink_is_not_written() {
    let sb = Sandbox::new(1, CARGO);
    new_checkout(&sb);
    let path = sb.home().events_path();
    let other = sb.root.join("other-events");
    fs::write(&other, "").unwrap();
    let _ = fs::remove_file(&path);
    std::os::unix::fs::symlink(&other, &path).unwrap();
    let mut run = cargo(&sb, &["build"], &[]);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(fs::read_to_string(&other).unwrap(), "");
}

#[test]
fn a_nested_refusal_leaves_the_ancestors_slot_held() {
    // `max_nested = 1`. A nested build refused below the refuse floor holds
    // nothing; its ancestor keeps its slot. The next nested build (once
    // there is space) still nests under it (`slot.nested`), and no build
    // but the outer one takes a slot (`slot.acquired`). (A guard: process
    // exit releases a refused build's claim, so an in-process leak can't
    // fail it.)
    let sb = Sandbox::new(
        1,
        r#"if [ -n "$NESTED" ]; then echo "nested ran" >> "$LOG"; exit 0; fi
echo $((10 * 1073741824)) > "$FERRIC_TEST_FREE_BYTES.tmp" && mv "$FERRIC_TEST_FREE_BYTES.tmp" "$FERRIC_TEST_FREE_BYTES"
NESTED=1 cargo build
echo "rc $?" >> "$LOG"
echo $((500 * 1073741824)) > "$FERRIC_TEST_FREE_BYTES.tmp" && mv "$FERRIC_TEST_FREE_BYTES.tmp" "$FERRIC_TEST_FREE_BYTES"
NESTED=1 cargo build
echo "rc $?" >> "$LOG""#,
    );
    sb.config("[shim]\nmax_nested = 1\n");
    let free = free_file(&sb, 500);
    let mut run = cargo(
        &sb,
        &["build"],
        &[("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap())],
    );
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(sb.log_lines(), vec!["rc 88", "nested ran", "rc 0"]);
    assert_eq!(
        events(&sb, "slot.acquired"),
        1,
        "a nested build took a slot of its own"
    );
    assert_eq!(
        events(&sb, "slot.nested"),
        1,
        "the second nested build didn't nest"
    );
    assert_eq!(events(&sb, "space.refused"), 1);
}

#[test]
fn wait_max_s_zero_waits_without_a_limit() {
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    sb.config("[floors]\nwait_max_s = 0\n");
    let free = free_file(&sb, 120);
    let mut run = cargo(
        &sb,
        &["build"],
        &[
            ("FERRIC_TEST_FREE_BYTES", free.to_str().unwrap()),
            ("FERRIC_TEST_SPACE_POLL_MS", "100"),
        ],
    );
    assert!(wait_until(Duration::from_secs(15), || space_waiting(&sb) == 1));
    std::thread::sleep(Duration::from_millis(2_500));
    assert!(run.exited().is_none(), "{}", run.stderr());
    assert_eq!(events(&sb, "space.wait_timeout"), 0);
    set_free(&free, 500);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(sb.log_lines(), vec!["ran"]);
}
