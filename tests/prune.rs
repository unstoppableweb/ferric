//! Lease and prune safety (phase 05), a critical contract: ferric must
//! never delete what it doesn't manage, nor delete under a build.
//!
//! Each test sets up a real git repo with linked worktrees under a
//! `managed_roots` directory, registers targets by building through the
//! shim (a fake cargo), and plans or applies prunes through the library or
//! the `ferric prune` CLI.

mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use common::{Sandbox, Supervised};
use ferric::config::Config;
use ferric::hints::Hints;
use ferric::home::Pool;
use ferric::prune::{self, Action, Options, Outcome};
use ferric::slots;

/// The fake real cargo: `metadata` answers from `$PWD`, a build creates
/// `target/debug/deps` and logs `start` and `end` with the worktree's name,
/// and sleeps `SLEEP`. With `LINGER` (a pid file), it leaves a child that
/// outlives it with a target file open. It waits for EOF with `LINGER_GO`
/// and sleeps otherwise. Its working directory is `/`.
/// Its survivors ignore SIGHUP: a stopped holder makes the kernel send
/// SIGHUP to the whole build group once the shim's exit orphans it.
const CARGO: &str = r#"target=${CARGO_TARGET_DIR:-"$PWD/target"}
if case " $* " in *" metadata "*) true ;; *) false ;; esac; then
  echo "{\"workspace_root\":\"$PWD\",\"target_directory\":\"$target\",\"build_directory\":\"$target\"}"; exit 0
fi
name=$(basename "$PWD")
echo "start $name" >> "$LOG"
mkdir -p "$target/debug/deps" "$target/debug/incremental"
if [ -n "$LINGER" ]; then
  T="$PWD/target"; touch "$T/debug/held"
  if [ -n "$LINGER_GO" ]; then
    (cd / && trap '' HUP && exec cat <"$LINGER_GO.pipe" 3<"$T/debug/held") &
  else
    (cd / && trap '' HUP && exec sleep 30 3<"$T/debug/held") &
  fi
  echo $! > "$LINGER"
  if [ -n "$LINGER_GO" ]; then
    until [ -f "$LINGER_GO" ]; do sleep 0.05; done
  fi
fi
if [ -n "$FORK_AFTER" ]; then
  T="$PWD/target"; touch "$T/debug/held"
  ( cd /; trap '' HUP
    until [ -f "$FORK_AFTER.go" ]; do sleep 0.05; done
    # Two generations that fork and exit: only the grandchild stays.
    ( (exec sleep 30 3<"$T/debug/held") & echo $! > "$FORK_AFTER.child" ) &
  ) &
  echo $! > "$FORK_AFTER"
fi
sleep "${SLEEP:-0}"
echo "end $name" >> "$LOG""#;

struct Lab {
    sb: Sandbox,
    main: PathBuf,
    worktrees: Vec<PathBuf>,
}

fn git(dir: &Path, args: &[&str]) {
    let status = std::process::Command::new("git")
        .args(["-c", "user.email=t@t", "-c", "user.name=t"])
        .args(["-c", "protocol.file.allow=always"])
        .args(args)
        .current_dir(dir)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "git {args:?}");
}

fn crate_dir(dir: &Path) {
    fs::create_dir_all(dir.join("src")).unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"w\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::write(dir.join("src/lib.rs"), "").unwrap();
    fs::write(dir.join(".gitignore"), "target\n").unwrap();
}

/// A repo `repo/` and `n` linked worktrees `wt/w<i>` (the managed root).
fn lab(n: usize) -> Lab {
    let sb = Sandbox::new(2, CARGO);
    let main = sb.root.join("repo");
    crate_dir(&main);
    git(&main, &["init", "-q"]);
    git(&main, &["add", "-A"]);
    git(&main, &["commit", "-qm", "init"]);
    fs::create_dir_all(sb.root.join("wt")).unwrap();
    let mut worktrees = Vec::new();
    for i in 0..n {
        let path = sb.root.join(format!("wt/w{i}"));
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
    Lab {
        sb,
        main: main.canonicalize().unwrap(),
        worktrees,
    }
}

impl Lab {
    /// Builds in `dir` through the shim (registers its target).
    fn build_in(&self, dir: &Path, envs: &[(&str, &str)]) -> Supervised {
        let mut cmd = self.sb.command(self.sb.root.join("home/bin/cargo"));
        cmd.arg("build").current_dir(dir);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        Supervised::spawn(cmd)
    }

    fn build(&self, i: usize) {
        let mut run = self.build_in(&self.worktrees[i], &[]);
        assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    }

    fn target(&self, i: usize) -> PathBuf {
        self.worktrees[i].join("target")
    }

    fn id(&self, target: &Path) -> String {
        ferric::target::target_id(target)
    }

    fn cfg(&self) -> Config {
        Config {
            managed_roots: vec![self.sb.root.join("wt")],
            ..Config::default()
        }
    }

    /// A complete, fresh hints answer with these states.
    fn hints(&self, states: &[(&Path, &str)]) -> Hints {
        self.hints_under(&self.sb.root.join("wt"), states)
    }

    fn hints_under(&self, root: &Path, states: &[(&Path, &str)]) -> Hints {
        ferric::hints::parse(&self.hints_wire(root, states).to_string(), "file").unwrap()
    }

    fn hints_wire(&self, root: &Path, states: &[(&Path, &str)]) -> serde_json::Value {
        let worktrees: Vec<serde_json::Value> = states
            .iter()
            .map(|(path, state)| serde_json::json!({ "path": path, "state": state }))
            .collect();
        serde_json::json!({
            "root": root,
            "complete": true,
            "observed_at": ferric::events::now_ms(),
            "worktrees": worktrees,
        })
    }

    fn plan_for(&self, cfg: &Config, hints: Option<&Hints>, target: &Path) -> prune::Plan {
        prune::plan(&self.sb.home(), cfg, hints, &Options::default())
            .into_iter()
            .find(|p| p.target == target)
            .unwrap_or_else(|| panic!("no plan for {}", target.display()))
    }
}

/// Nothing uses anything.
fn idle(_: &[&Path], _: bool) -> std::io::Result<Option<String>> {
    Ok(None)
}

/// Sets the modification time of `path` and everything below it.
fn age(path: &Path, days: u64) {
    let when = SystemTime::now() - Duration::from_secs(days * 86_400);
    let meta = fs::symlink_metadata(path).unwrap();
    // A link is aged itself, never what it points to.
    if meta.file_type().is_symlink() {
        age_link(path, days);
        return;
    }
    if meta.is_dir() {
        for entry in fs::read_dir(path).unwrap() {
            age(&entry.unwrap().path(), days);
        }
    }
    fs::File::open(path).unwrap().set_modified(when).unwrap();
}

fn unmanaged(plan: &prune::Plan) -> String {
    match &plan.managed {
        Err(why) => why.clone(),
        Ok(evidence) => panic!("{} is managed ({evidence:?})", plan.target.display()),
    }
}

#[test]
fn a_dry_run_deletes_nothing() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let hints = lab.hints(&[(&lab.worktrees[0], "surplus")]);
    let plans = prune::plan(
        &lab.sb.home(),
        &lab.cfg(),
        Some(&hints),
        &Options::default(),
    );
    let plan = plans.iter().find(|p| p.target == t).unwrap();
    assert_eq!(plan.action, Action::Delete);
    // Planning (and the CLI without --apply) changes nothing.
    let out = lab
        .sb
        .command(common::FERRIC)
        .args(["prune", "--json"])
        .env(ferric::hints::FILE_ENV, write_hints(&lab, &hints))
        .stdout(std::process::Stdio::piped())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(t.join("debug").is_dir(), "a dry run deleted the target");
}

fn write_hints(lab: &Lab, hints: &Hints) -> PathBuf {
    let path = lab.sb.root.join("hints.json");
    let worktrees: Vec<serde_json::Value> = hints
        .worktrees
        .iter()
        .map(|w| serde_json::json!({ "path": w.path, "state": serde_json::to_value(w.state).unwrap() }))
        .collect();
    fs::write(
        &path,
        serde_json::json!({
            "root": hints.roots[0],
            "complete": true,
            "observed_at": ferric::events::now_ms(),
            "worktrees": worktrees,
        })
        .to_string(),
    )
    .unwrap();
    path
}

#[test]
fn hints_bound_future_observations_and_stale_ownership() {
    let lab = lab(1);
    lab.build(0);
    let now = ferric::events::now_ms();
    let mut hints = lab.hints(&[(&lab.worktrees[0], "surplus")]);
    hints.observed_at_ms = now + 30_000;
    assert!(hints.fresh(now));
    assert!(!hints.fresh(now - 1), "freshness accepted excess skew");
    hints.observed_at_ms = now + 31_000;
    assert!(!hints.fresh(now));
    hints.observed_at_ms = now - 600_000;
    assert!(hints.fresh(now));
    assert!(!hints.fresh(now + 1));
    for observed in [now - 600_001, u64::MAX] {
        hints.observed_at_ms = observed;
        let plan = lab.plan_for(&Config::default(), Some(&hints), &lab.target(0));
        assert_eq!(unmanaged(&plan), "no-ownership-evidence");
    }
    assert!(hints.fresh(u64::MAX));
}

#[test]
fn hints_reject_dot_components_before_matching_worktrees() {
    let sandbox = Sandbox::new(1, CARGO);
    let root = sandbox.root.join("ws");
    let parse = |base: &Path, checkout: &Path| {
        let wire = serde_json::json!({
            "root": base, "complete": true, "observed_at": ferric::events::now_ms(),
            "worktrees": [{"path": root.join("src"), "state": "live"},
                          {"path": checkout, "state": "surplus"}],
        });
        ferric::hints::parse(&wire.to_string(), "file")
    };
    let checkout = root.join("target/debug");
    assert!(parse(&root, &checkout).unwrap().find(&checkout).is_some());
    assert!(
        parse(&sandbox.root.join("./ws"), &checkout).is_err(),
        "accepted dot in hints root"
    );
    assert!(
        parse(&root, &root.join("target/./debug")).is_err(),
        "accepted dot in worktree"
    );
}

#[test]
fn hints_reject_the_entire_answer_for_an_invalid_path() {
    use std::os::unix::fs::symlink;

    let sandbox = Sandbox::new(1, CARGO);
    let root = sandbox.root.join("ws");
    let linked = sandbox.root.join("linked");
    symlink(&root, &linked).unwrap();
    symlink(root.join("target"), root.join("alias")).unwrap();
    let outside = sandbox.root.join("ws-other");
    fs::create_dir(&outside).unwrap();
    let parse = |base: &Path, path: &Path| {
        let json = serde_json::json!({
            "root": base, "complete": true, "observed_at": ferric::events::now_ms(),
            "worktrees": [{"path": base.join("src"), "state": "surplus"},
                          {"path": path, "state": "busy"}],
        });
        ferric::hints::parse(&json.to_string(), "file")
    };
    let hints = parse(&root, &root.join("target/debug")).unwrap();
    assert!(hints.find(&root.join("target/debug")).is_some());
    assert!(hints.find(&root.join("alias/debug")).is_none());
    assert!(parse(&root, &outside).is_err(), "outside worktree accepted");
    assert!(parse(&root, &root).is_err(), "root used as worktree");
    assert!(parse(&linked, &linked.join("target")).is_err());
    assert!(parse(Path::new("ws"), Path::new("ws/target")).is_err());
    let parent = root.join("src/..");
    assert!(parse(&parent, &parent.join("target")).is_err());
    for bad in [
        "alias/debug",
        "alias",
        "src/../target",
        "../real",
        "missing",
        "Cargo.toml",
    ] {
        assert!(
            parse(&root, &root.join(bad)).is_err(),
            "invalid worktree accepted: {bad}"
        );
    }
    assert!(parse(&root, Path::new("src")).is_err());
}

fn hints_json(lab: &Lab, command: &str, file: Option<&Path>) -> (i32, serde_json::Value) {
    hints_json_args(lab, command, file, &[])
}

fn hints_json_args(
    lab: &Lab,
    command: &str,
    file: Option<&Path>,
    args: &[&str],
) -> (i32, serde_json::Value) {
    let report = lab.sb.root.join("hints-out.json");
    let mut cmd = lab.sb.command(common::FERRIC);
    cmd.args([command, "--json"])
        .args(args)
        .stdout(fs::File::create(&report).unwrap());
    if let Some(path) = file {
        cmd.env(ferric::hints::FILE_ENV, path);
    }
    let mut run = Supervised::spawn(cmd).with_deadline(Duration::from_secs(15));
    let code = run.wait().unwrap();
    let json = serde_json::from_slice(&fs::read(report).unwrap()).expect("missing JSON report");
    (code, json)
}

#[test]
fn hints_match_worktrees_by_opened_identity() {
    let lab = lab(1);
    lab.build(0);
    let worktree = &lab.worktrees[0];
    let alias = worktree.with_file_name("W0");
    let case_sensitive = !alias.exists();
    if case_sensitive {
        fs::rename(worktree, &alias).unwrap();
    }
    let hints = lab.hints(&[(&alias, "busy")]);
    if case_sensitive {
        fs::rename(&alias, worktree).unwrap();
    }
    let row = hints.find(worktree).expect("missed worktree identity");
    assert_eq!(row.state, ferric::hints::State::Busy);
    let json = serde_json::to_value(&hints).unwrap();
    assert!(json.get("rejection").is_none());
    assert!(json.get("root_ids").is_none());
    assert!(json["worktrees"][0].get("identity").is_none());
    let target = lab.target(0);
    let item = target.join("debug/incremental/w-1");
    fs::create_dir(&item).unwrap();
    age(&target.join("debug/incremental"), 30);
    let cfg = lab.cfg();
    assert_eq!(lab.plan_for(&cfg, None, &target).action, Action::Trim);
    let plan = lab.plan_for(&cfg, Some(&hints), &target);
    assert!(
        matches!(plan.action, Action::Nothing { ref reason } if reason == "hint busy"),
        "missed busy alias under managed root"
    );
    fs::rename(worktree, lab.sb.root.join("saved")).unwrap();
    fs::create_dir(&alias).unwrap();
    assert!(
        hints.find(&alias).is_none(),
        "accepted replacement directory"
    );
}

#[test]
fn hints_match_case_variants_in_the_root_prefix() {
    let lab = lab(1);
    let root = lab.sb.root.join("wt");
    let alias = lab.sb.root.join("WT/w0");
    if !alias.try_exists().unwrap() {
        return;
    }
    lab.build(0);
    let worktree = &lab.worktrees[0];
    let wire = lab.hints_wire(&root, &[(&alias, "busy")]);
    let parsed = ferric::hints::parse(&wire.to_string(), "file");
    assert!(parsed.is_ok(), "rejected root case alias: {parsed:?}");
    let hints = parsed.unwrap();
    let target = lab.target(0);
    fs::create_dir(target.join("debug/incremental/w-1")).unwrap();
    age(&target.join("debug/incremental"), 30);
    let cfg = lab.cfg();
    assert_eq!(lab.plan_for(&cfg, None, &target).action, Action::Trim);
    let plan = lab.plan_for(&cfg, Some(&hints), &target);
    assert!(matches!(plan.action, Action::Nothing { reason } if reason == "hint busy"));
    let wire = lab.hints_wire(&root, &[(worktree, "surplus"), (&alias, "busy")]);
    assert_eq!(
        ferric::hints::parse(&wire.to_string(), "file").unwrap_err(),
        "duplicate worktree entry"
    );
}

#[test]
fn cached_hints_only_veto_after_a_worktree_moves_outside_the_root() {
    let mut lab = lab(1);
    let worktree = &lab.worktrees[0];
    let ids = ferric::target::ids(worktree).unwrap();
    let surplus = lab.hints(&[(worktree, "surplus")]);
    let busy = lab.hints(&[(worktree, "busy")]);
    let outside = lab.sb.root.join("elsewhere");
    fs::create_dir(&outside).unwrap();
    let moved = outside.join("w0");
    git(
        &lab.main,
        &[
            "worktree",
            "move",
            worktree.to_str().unwrap(),
            moved.to_str().unwrap(),
        ],
    );
    assert_eq!(ferric::target::ids(&moved), Some(ids));
    lab.worktrees[0] = moved;
    lab.build(0);
    let target = lab.target(0);
    fs::create_dir(target.join("debug/incremental/w-1")).unwrap();
    age(&target.join("debug/incremental"), 30);
    let mut cfg = Config::default();
    let plan = lab.plan_for(&cfg, Some(&surplus), &target);
    assert!(
        matches!(plan.action, Action::Nothing { .. }),
        "cached surplus followed worktree outside root"
    );
    assert_eq!(unmanaged(&plan), "no-ownership-evidence");
    assert!(surplus.find(&lab.worktrees[0]).is_none());
    cfg.managed_roots.push(outside);
    assert_eq!(lab.plan_for(&cfg, None, &target).action, Action::Trim);
    let plan = lab.plan_for(&cfg, Some(&busy), &target);
    assert!(
        matches!(plan.action, Action::Nothing { .. }),
        "lost busy veto after worktree move"
    );
    assert_eq!(unmanaged(&plan), "protective hint outside verified root");
}

#[test]
fn hints_reject_duplicate_worktree_identities() {
    let lab = lab(1);
    let root = lab.sb.root.join("wt");
    let worktree = &lab.worktrees[0];
    let mut spellings = vec![
        worktree.clone(),
        PathBuf::from(format!("{}//w0/", root.display())),
    ];
    let alias = root.join("W0");
    if alias.exists() {
        spellings.push(alias);
    }
    for spelling in spellings {
        for (first, second) in [
            ("busy", "surplus"),
            ("surplus", "busy"),
            ("surplus", "surplus"),
        ] {
            let wire = lab.hints_wire(&root, &[(worktree, first), (&spelling, second)]);
            let result = ferric::hints::parse(&wire.to_string(), "file");
            assert_eq!(
                result.err().as_deref(),
                Some("duplicate worktree entry"),
                "accepted duplicate worktree identity"
            );
        }
    }
}

#[test]
fn rejected_hints_preserve_protective_vetoes_under_managed_roots() {
    let lab = lab(1);
    lab.build(0);
    let root = lab.sb.root.join("wt");
    let worktree = &lab.worktrees[0];
    let missing = root.join("missing");
    let target = lab.target(0);
    fs::create_dir(target.join("debug/incremental/w-1")).unwrap();
    age(&target.join("debug/incremental"), 30);
    lab.sb.config(&format!(
        "managed_roots = [\"{}\"]\n[prune]\ndelete_idle_days = 0\n",
        root.display()
    ));
    let file = lab.sb.root.join("hints.json");
    let delete = ["--target", target.to_str().unwrap(), "--delete"];
    let plan = |args: &[&str]| {
        let (code, report) = hints_json_args(&lab, "prune", Some(&file), args);
        assert_eq!(code, 0, "{report}");
        report["plans"][0].clone()
    };
    let mut wire = lab.hints_wire(&root, &[(worktree, "surplus"), (&missing, "busy")]);
    fs::write(&file, wire.to_string()).unwrap();
    assert_eq!(plan(&[])["action"]["kind"], "trim");
    assert_eq!(plan(&delete)["action"]["kind"], "delete");
    let cases: &[[(&Path, &str); 2]] = &[
        [(worktree, "busy"), (&missing, "surplus")],
        [(&missing, "busy"), (worktree, "failed")],
        [(worktree, "surplus"), (worktree, "busy")],
        [(worktree, "busy"), (worktree, "surplus")],
        [(worktree, "live"), (worktree, "recyclable")],
        [(worktree, "unknown"), (&missing, "surplus")],
    ];
    for rows in cases {
        wire = lab.hints_wire(&root, rows);
        fs::write(&file, wire.to_string()).unwrap();
        let (code, report) = hints_json(&lab, "hints", Some(&file));
        assert_eq!(code, 1, "{report}");
        for args in [&[][..], &delete[..]] {
            let row = plan(args);
            assert_eq!(
                row["action"]["kind"], "nothing",
                "lost protective veto under managed root: {row}"
            );
            assert_eq!(
                row["managed"]["unmanaged"],
                "protective hint in rejected answer"
            );
        }
    }
    let (_, checks) = hints_json(&lab, "doctor", Some(&file));
    assert!(checks.as_array().unwrap().iter().any(|row| {
        row["name"] == "hints"
            && row["status"] == "warn"
            && row["detail"]
                .as_str()
                .unwrap()
                .contains("invalid hints worktree")
    }));
    wire["complete"] = false.into();
    fs::write(&file, wire.to_string()).unwrap();
    assert_eq!(plan(&[])["action"]["kind"], "trim");
    wire["complete"] = true.into();
    wire["observed_at"] = 0.into();
    fs::write(&file, wire.to_string()).unwrap();
    assert_eq!(plan(&delete)["action"]["kind"], "delete");
    lab.sb.config("");
    let wire = lab.hints_wire(&root, &[(worktree, "surplus"), (&missing, "busy")]);
    fs::write(&file, wire.to_string()).unwrap();
    assert_eq!(plan(&[])["managed"]["unmanaged"], "no-ownership-evidence");
}

#[test]
fn configured_hints_keep_raw_suffixes_after_tilde_expansion() {
    let lab = lab(1);
    let marker = fake_fleet(&lab);
    write_hints(&lab, &lab.hints(&[(&lab.worktrees[0], "busy")]));
    let load = |suffix: &str| {
        lab.sb
            .config(&format!("[hints]\nfile = \"~/hints.json{suffix}\"\n"));
        let (code, report) = hints_json(&lab, "hints", None);
        assert!(!marker.exists(), "configured file fell back to fleet");
        if code != 0 {
            assert!(
                report["error"]
                    .as_str()
                    .unwrap()
                    .contains("hints file path")
            );
        }
        code
    };
    assert_eq!(load(""), 0);
    assert_eq!(load("/"), 1, "accepted configured trailing slash");
    assert_eq!(load("/."), 1, "accepted configured trailing dot");
    assert_eq!(load("/.."), 1);
}

#[test]
fn hints_files_reject_links_and_special_files_without_fallback() {
    use std::os::unix::fs::symlink;

    let lab = lab(1);
    let marker = fake_fleet(&lab);
    let file = write_hints(&lab, &lab.hints(&[(&lab.worktrees[0], "surplus")]));
    let linked = lab.sb.root.join("linked");
    let parent = lab.sb.root.join("alias");
    symlink(&file, &linked).unwrap();
    symlink(&lab.sb.root, &parent).unwrap();
    let fifo = lab.sb.root.join("fifo");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    lab.sb
        .config(&format!("[hints]\nfile = \"{}\"\n", linked.display()));
    let (code, report) = hints_json(&lab, "hints", None);
    assert!(!marker.exists(), "rejected file fell back to fleet");
    assert_eq!(code, 1, "linked hints file accepted");
    assert!(
        report["error"]
            .as_str()
            .unwrap()
            .contains("can't read hints file")
    );
    assert_eq!(
        hints_json(&lab, "hints", Some(&parent.join("hints.json"))).0,
        1
    );
    let (code, report) = hints_json(&lab, "hints", Some(&fifo));
    assert_eq!(code, 1);
    assert!(
        report["error"].as_str().unwrap().contains("regular file"),
        "special file reached parser: {report}"
    );
    assert_eq!(hints_json(&lab, "hints", Some(&lab.sb.root)).0, 1);
    for suffix in ["/", "/.", "/.."] {
        let mut raw = file.as_os_str().to_owned();
        raw.push(suffix);
        let (code, _) = hints_json(&lab, "hints", Some(Path::new(&raw)));
        assert_eq!(code, 1, "accepted hints file suffix {suffix}");
        assert!(!marker.exists(), "fell back to fleet for {suffix}");
    }
    let dotted = lab.sb.root.join("./hints.json");
    assert_eq!(hints_json(&lab, "hints", Some(&dotted)).0, 1);
    let hard = lab.sb.root.join("hard");
    fs::hard_link(file, &hard).unwrap();
    assert_eq!(hints_json(&lab, "hints", Some(&hard)).0, 0);
    assert!(!marker.exists());
}

#[test]
fn hints_files_reject_oversize_and_truncation_with_diagnostics() {
    let lab = lab(1);
    let marker = fake_fleet(&lab);
    let file = write_hints(&lab, &lab.hints(&[(&lab.worktrees[0], "surplus")]));
    let mut bytes = fs::read(&file).unwrap();
    bytes.resize(4 * 1024 * 1024, b' ');
    fs::write(&file, &bytes).unwrap();
    assert_eq!(hints_json(&lab, "hints", Some(&file)).0, 0);
    bytes.push(b' ');
    fs::write(&file, bytes).unwrap();
    let (code, report) = hints_json(&lab, "hints", Some(&file));
    assert_eq!(code, 1, "accepted a valid prefix over the limit");
    assert!(report["error"].as_str().unwrap().contains("4 MiB"));
    let (_, checks) = hints_json(&lab, "doctor", Some(&file));
    let check = checks
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["name"] == "hints")
        .unwrap();
    assert_eq!(check["status"], "warn");
    assert_eq!(check["detail"], report["error"]);
    for invalid in [b"{\"root\":".as_slice(), b"not JSON", b"\xff"] {
        fs::write(&file, invalid).unwrap();
        let (code, report) = hints_json(&lab, "hints", Some(&file));
        assert_eq!(code, 1);
        assert!(report["error"].is_string());
    }
    assert!(!marker.exists(), "invalid file fell back to fleet");
}

#[test]
fn hints_provider_drains_both_streams_and_rejects_oversize() {
    let lab = lab(1);
    let marker = fake_fleet(&lab);
    let file = write_hints(&lab, &lab.hints(&[(&lab.worktrees[0], "surplus")]));
    let mut bytes = fs::read(file).unwrap();
    bytes.resize(6 * 1024 * 1024, b' ');
    fs::write(lab.sb.root.join("large"), bytes).unwrap();
    let fleet = lab.sb.root.join("real/fleet");
    fs::write(&fleet, "#!/bin/sh\ncat \"$HOME/hints.json\"\n").unwrap();
    let (code, report) = hints_json(&lab, "hints", None);
    assert_eq!(code, 0, "{report}");
    assert_eq!(report["source"], "fleet");
    for (stream, script) in [
        ("output", "cat large"),
        ("error", "cat large >&2; cat hints.json"),
    ] {
        fs::write(
            &fleet,
            format!("#!/bin/sh\nset -e\ncd \"$HOME\"\n{script}\necho done >> fleet-called\n"),
        )
        .unwrap();
        let (code, report) = hints_json(&lab, "hints", None);
        assert!(marker.exists(), "provider did not drain {stream}: {report}");
        fs::remove_file(&marker).unwrap();
        assert_eq!(code, 1, "oversize provider {stream} accepted");
        assert!(
            report["error"]
                .as_str()
                .unwrap()
                .contains(&format!("{stream}: hints exceed 4 MiB")),
            "{report}"
        );
    }
}

#[test]
fn targets_ferric_does_not_manage_are_never_touched() {
    let lab = lab(2);
    lab.build(0);
    lab.build(1);
    let home = lab.sb.home();
    // The main worktree, even inside managed_roots.
    let mut run = lab.build_in(&lab.main, &[]);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    let main_t = lab.main.join("target");
    // w1's marker names another path.
    let t1 = lab.target(1);
    let mut marker = ferric::target::read_marker(&t1).unwrap().unwrap();
    marker.target = lab.sb.root.join("elsewhere");
    fs::write(
        t1.join(ferric::target::MARKER),
        serde_json::to_vec(&marker).unwrap(),
    )
    .unwrap();
    // An unregistered target.
    let stray = lab.sb.root.join("wt/stray/target");
    fs::create_dir_all(stray.join("debug")).unwrap();

    let mut cfg = lab.cfg();
    cfg.managed_roots.push(lab.sb.root.clone());
    let everything_surplus = lab.hints_under(
        &lab.sb.root,
        &[
            (&lab.worktrees[0], "surplus"),
            (&lab.worktrees[1], "surplus"),
            (&lab.main, "surplus"),
        ],
    );
    let plans = prune::plan(&home, &cfg, Some(&everything_surplus), &Options::default());
    assert!(
        plans.iter().all(|p| p.target != stray),
        "an unregistered target was planned"
    );
    let main_plan = plans.iter().find(|p| p.target == main_t).unwrap();
    assert_eq!(unmanaged(main_plan), "main-worktree");
    let t1_plan = plans.iter().find(|p| p.target == t1).unwrap();
    assert_eq!(unmanaged(t1_plan), "marker-mismatch");
    for plan in &plans {
        let _ = prune::apply(&home, &cfg, Some(&everything_surplus), plan, &idle);
    }
    assert!(
        main_t.join("debug").is_dir(),
        "the main worktree's target was deleted"
    );
    assert!(
        t1.join("debug").is_dir(),
        "a marker-mismatch target was deleted"
    );
    assert!(
        stray.join("debug").is_dir(),
        "an unregistered target was deleted"
    );
    assert!(lab.target(0).exists(), "the managed surplus target changed");
}

#[test]
fn protected_roots_win() {
    let lab = lab(2);
    lab.build(0);
    lab.build(1);
    let hints = lab.hints(&[
        (&lab.worktrees[0], "surplus"),
        (&lab.worktrees[1], "surplus"),
    ]);
    let mut cfg = lab.cfg();
    // w0's target itself, and a subtree inside w1's target.
    cfg.protected_roots = vec![lab.target(0), lab.target(1).join("debug")];
    let home = lab.sb.home();
    for i in 0..2 {
        let plan = lab.plan_for(&cfg, Some(&hints), &lab.target(i));
        assert_eq!(unmanaged(&plan), "protected");
        let _ = prune::apply(&home, &cfg, Some(&hints), &plan, &idle);
        assert!(
            lab.target(i).join("debug").is_dir(),
            "a protected target was deleted"
        );
    }
}

#[test]
fn busy_and_failed_hints_allow_nothing() {
    let lab = lab(2);
    lab.build(0);
    lab.build(1);
    let hints = lab.hints(&[(&lab.worktrees[0], "busy"), (&lab.worktrees[1], "failed")]);
    let cfg = lab.cfg();
    for i in 0..2 {
        let t = lab.target(i);
        fs::create_dir_all(t.join("debug/incremental/w-1")).unwrap();
        age(&t.join("debug/incremental"), 30);
        let plan = lab.plan_for(&cfg, Some(&hints), &t);
        assert!(
            matches!(plan.action, Action::Nothing { .. }),
            "{:?}",
            plan.action
        );
        let _ = prune::apply(&lab.sb.home(), &cfg, Some(&hints), &plan, &idle);
        assert!(t.join("debug/incremental/w-1").is_dir());
    }
}

#[test]
fn a_symlinked_or_nonstandard_target_is_never_managed() {
    let lab = lab(2);
    lab.build(0);
    lab.build(1);
    let hints = lab.hints(&[
        (&lab.worktrees[0], "surplus"),
        (&lab.worktrees[1], "surplus"),
    ]);
    let cfg = lab.cfg();
    let home = lab.sb.home();
    // w0: `target` replaced by a symlink to the worktree's own `src`.
    let t0 = lab.target(0);
    fs::rename(&t0, lab.sb.root.join("t0-real")).unwrap();
    std::os::unix::fs::symlink(lab.worktrees[0].join("src"), &t0).unwrap();
    // w1: the registered target holds a Cargo.toml (a crate dir).
    let t1 = lab.target(1);
    fs::write(t1.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
    for (t, i) in [(&t0, 0), (&t1, 1)] {
        let plan = lab.plan_for(&cfg, Some(&hints), t);
        let why = unmanaged(&plan);
        assert!(
            [
                "not-canonical",
                "target-not-a-real-directory",
                "source",
                "marker-mismatch",
                "no-marker"
            ]
            .contains(&why.as_str()),
            "w{i}: {why}"
        );
        let _ = prune::apply(&home, &cfg, Some(&hints), &plan, &idle);
    }
    assert!(
        lab.worktrees[0].join("src/lib.rs").exists(),
        "a symlinked target's source was deleted"
    );
    assert!(
        t1.join("Cargo.toml").exists(),
        "a target holding Cargo.toml was deleted"
    );
}

#[test]
fn a_target_whose_lease_a_build_holds_is_skipped() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let hints = lab.hints(&[(&lab.worktrees[0], "surplus")]);
    let cfg = lab.cfg();
    let home = lab.sb.home();
    let plan = lab.plan_for(&cfg, Some(&hints), &t);
    let held = ferric::lease::shared(&home, &lab.id(&t), || {}).unwrap();
    let outcome = prune::apply(&home, &cfg, Some(&hints), &plan, &idle);
    assert_eq!(outcome, Outcome::DeleteOff);
    assert!(t.join("debug").is_dir());
    drop(held);
}

const TRIM_BUSY: &str = "another pruner holds the trim removal lock";

fn trim_busy() -> Outcome {
    Outcome::Skipped {
        reason: TRIM_BUSY.to_owned(),
    }
}

#[test]
fn a_busy_trim_removal_lock_prevents_publication() {
    let lab = lab(1);
    let target = cleanup_copies(&lab, false, 1);
    let home = lab.sb.home();
    let id = lab.id(&target);
    let unchanged = unchanged_registration(&lab, &target);
    let _lock = ferric::lease::try_trim_removal(&home, &id)
        .unwrap()
        .unwrap();
    let hints = lab.hints(&[(&lab.worktrees[0], "live")]);
    let cfg = lab.cfg();
    let plan = lab.plan_for(&cfg, Some(&hints), &target);
    let outcome = prune::apply(&home, &cfg, Some(&hints), &plan, &idle);
    assert_eq!(outcome, Outcome::DeleteOff);
    unchanged();
    assert_eq!(pending_of(&lab, &target), None);
    assert_eq!(fs::read(&plan.items[0].path).unwrap(), b"copy");
}

#[test]
fn a_trim_removal_lock_open_error_stops_the_pass() {
    let lab = lab(1);
    let target = cleanup_copies(&lab, false, 1);
    let home = lab.sb.home();
    let hints = lab.hints(&[(&lab.worktrees[0], "live")]);
    let cfg = lab.cfg();
    let plan = lab.plan_for(&cfg, Some(&hints), &target);
    let unchanged = unchanged_registration(&lab, &target);
    let leases = ferric::fsat::Dir::open(&home.leases_dir()).unwrap();
    let name = format!("{}.trim", lab.id(&target));
    leases.make_child(name.as_ref()).unwrap();
    let outcome = prune::apply(&home, &cfg, Some(&hints), &plan, &idle);
    assert_eq!(outcome, Outcome::DeleteOff);
    unchanged();
    assert_eq!(fs::read(&plan.items[0].path).unwrap(), b"copy");
}

#[test]
fn a_trim_removal_lock_does_not_follow_a_link() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let id = lab.id(&lab.target(0));
    let destination = lab.sb.root.join("other-lock");
    fs::write(&destination, b"lock").unwrap();
    let link = home.leases_dir().join(format!("{id}.trim"));
    std::os::unix::fs::symlink(&destination, link).unwrap();
    assert!(ferric::lease::try_trim_removal(&home, &id).is_err());
    assert_eq!(fs::read(destination).unwrap(), b"lock");
}

#[test]
fn a_held_cargo_lock_stops_the_whole_target_rename() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let hints = lab.hints(&[(&lab.worktrees[0], "surplus")]);
    let cfg = lab.cfg();
    let home = lab.sb.home();
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(t.join("debug/.cargo-lock"))
        .unwrap();
    lock.lock().unwrap();
    assert!(prune::walk_cargo_lock_held(&t, 0).unwrap());
    let plan = lab.plan_for(&cfg, Some(&hints), &t);
    let outcome = prune::apply(&home, &cfg, Some(&hints), &plan, &idle);
    assert_eq!(outcome, Outcome::DeleteOff);
    assert!(
        t.join("debug").is_dir(),
        "a target with a held .cargo-lock was deleted"
    );
    let entry = ferric::target::entry(&home, &lab.id(&t)).unwrap();
    assert_eq!(entry.state, "active");
    assert!(entry.pending.is_none());
}

#[test]
fn a_held_cargo_lock_in_the_target_root_stops_the_whole_target_rename() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let hints = lab.hints(&[(&lab.worktrees[0], "surplus")]);
    let cfg = lab.cfg();
    let home = lab.sb.home();
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(t.join(".cargo-lock"))
        .unwrap();
    lock.lock().unwrap();
    assert!(prune::walk_cargo_lock_held(&t, 0).unwrap());
    let plan = lab.plan_for(&cfg, Some(&hints), &t);
    let outcome = prune::apply(&home, &cfg, Some(&hints), &plan, &idle);
    assert_eq!(outcome, Outcome::DeleteOff);
    assert!(t.join("debug").is_dir(), "{outcome:?}");
}

#[test]
fn a_held_cargo_lock_in_the_target_root_stops_the_trim() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 1);
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(t.join(".cargo-lock"))
        .unwrap();
    lock.lock().unwrap();
    assert!(prune::walk_cargo_lock_held(&t, 0).unwrap());
    refused(&lab, &["prune", "--incremental", "--apply"]);
    assert!(all[0].join("s/f").is_file());
}

#[test]
fn a_leftover_copy_with_more_locks_than_the_cap_is_still_probed() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let wide = t.join("wide");
    for index in 0..300 {
        let profile = wide.join(format!("p{index}"));
        fs::create_dir_all(&profile).unwrap();
        fs::write(profile.join(".cargo-lock"), []).unwrap();
    }
    assert!(prune::walk_cargo_lock_held(&wide, 0).is_err());
    assert!(!prune::probe_cargo_locks(&wide, 0).unwrap());
    let lock = fs::OpenOptions::new()
        .write(true)
        .open(wide.join("p299/.cargo-lock"))
        .unwrap();
    lock.lock().unwrap();
    assert!(prune::probe_cargo_locks(&wide, 0).unwrap());
}

/// `ferric prune <args>` with a hints file saying `state` for w0.
fn prune_cli(lab: &Lab, state: &str, args: &[&str], envs: &[(&str, &str)]) -> Supervised {
    prune_cli_to(lab, "prune-out.json", state, args, envs)
}

/// As [`prune_cli`], with its JSON written to `out` (under the sandbox).
fn prune_cli_to(
    lab: &Lab,
    out: &str,
    state: &str,
    args: &[&str],
    envs: &[(&str, &str)],
) -> Supervised {
    Supervised::spawn(prune_command(lab, out, state, args, envs))
}

fn prune_command(
    lab: &Lab,
    out: &str,
    state: &str,
    args: &[&str],
    envs: &[(&str, &str)],
) -> std::process::Command {
    let hints = write_hints(lab, &lab.hints(&[(&lab.worktrees[0], state)]));
    let mut cmd = lab.sb.command(common::FERRIC);
    // JSON on a file, for the assertions' messages (see `prune_out`).
    let out = fs::File::create(lab.sb.root.join(out)).unwrap();
    // These tests check the lease and the prune's steps, not the process
    // scan: let a host's own unreadable processes (a Linux `systemd
    // --user` isn't dumpable) not count. A readable process, such as a
    // test's squatter, is still found.
    cmd.arg("prune")
        .arg("--json")
        .args(args)
        .env(ferric::hints::FILE_ENV, hints)
        .stdout(out);
    let mut faults = "procscan-skip-uninspectable".to_owned();
    for (k, v) in envs {
        if *k == "FERRIC_TEST_FAULT" {
            (*v).clone_into(&mut faults);
        } else {
            cmd.env(k, v);
        }
    }
    // `--apply` runs on macOS only. These tests check the prune's steps,
    // which Linux CI runs too, past that gate (debug builds only).
    if cfg!(not(target_os = "macos")) {
        faults.push_str(",prune-any-os");
    }
    cmd.env("FERRIC_TEST_FAULT", faults);
    cmd
}

/// What the last `prune_cli` printed.
fn prune_out(lab: &Lab) -> String {
    fs::read_to_string(lab.sb.root.join("prune-out.json")).unwrap_or_default()
}

fn reached(pauses: &Path, point: &str) -> bool {
    common::wait_until(Duration::from_secs(20), || {
        pauses.join(format!("{point}.reached")).exists()
    })
}

fn go(pauses: &Path, point: &str) {
    fs::write(pauses.join(format!("{point}.go")), "").unwrap();
}

fn events(lab: &Lab, kind: &str) -> usize {
    fs::read_to_string(lab.sb.home().events_path())
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains(&format!("\"kind\":\"{kind}\"")))
        .count()
}

/// Registers `t` (in worktree `w`) as the shim would: a marker in it and a
/// registry entry, copied from w0's entry with the paths changed.
fn register(lab: &Lab, w: &Path, t: &Path) {
    let home = lab.sb.home();
    let t = t.canonicalize().unwrap();
    let id = ferric::target::target_id(&t);
    let marker = ferric::target::Marker {
        schema: 1,
        target: t.clone(),
        id: id.clone(),
        created_ms: ferric::events::now_ms(),
    };
    fs::write(
        t.join(ferric::target::MARKER),
        serde_json::to_vec(&marker).unwrap(),
    )
    .unwrap();
    let mut entry = ferric::target::entry(&home, &lab.id(&lab.target(0))).unwrap();
    entry.id = id.clone();
    entry.target = t.clone();
    entry.worktree = w.canonicalize().unwrap();
    entry.workspace = entry.worktree.clone();
    entry.standard = false;
    let (dev, ino) = ferric::target::ids(&t).unwrap();
    entry.dev = dev;
    entry.ino = ino;
    fs::write(
        home.targets_dir().join(format!("{id}.json")),
        serde_json::to_vec(&entry).unwrap(),
    )
    .unwrap();
}

#[test]
fn workspace_target_status_does_not_set_prune_eligibility() {
    for (envs, path, standard) in [
        (&[][..], "crate/target", Some(true)),
        (
            &[("CARGO_TARGET_DIR", "../target")][..],
            "target",
            Some(false),
        ),
        (
            &[("CARGO_TARGET_DIR", "linked-target")][..],
            "crate/target",
            None,
        ),
    ] {
        let lab = lab(1);
        let worktree = &lab.worktrees[0];
        let workspace = worktree.join("crate");
        crate_dir(&workspace);
        let target = worktree.join(path);
        if standard.is_none() {
            fs::create_dir(&target).unwrap();
            std::os::unix::fs::symlink(&target, workspace.join("linked-target")).unwrap();
        }

        let mut run = lab.build_in(&workspace, envs);
        let exit = run.wait();
        let stderr = run.stderr();
        let Some(standard) = standard else {
            assert_eq!(exit, Some(87), "{stderr}");
            assert!(stderr.contains("the target path is a symlink"), "{stderr}");
            assert!(ferric::target::list(&lab.sb.home()).is_empty());
            continue;
        };
        assert_eq!(exit, Some(0), "{stderr}");
        assert_eq!(events(&lab, "target.nonstandard") != 0, !standard, "{path}");
        let out = lab
            .sb
            .command(common::FERRIC)
            .arg("targets")
            .stdout(std::process::Stdio::piped())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let listing = String::from_utf8(out.stdout).unwrap();
        let row = listing
            .lines()
            .find(|line| line.starts_with(target.to_str().unwrap()))
            .unwrap_or_else(|| panic!("target is missing from the list: {listing}"));
        assert_eq!(row.ends_with("nonstandard"), !standard, "{row}");

        if standard {
            let plan = lab.plan_for(&lab.cfg(), None, &target);
            assert_eq!(
                plan.action,
                Action::Nothing {
                    reason: "unmanaged (nonstandard-target)".to_owned(),
                }
            );
        }
    }
}

#[test]
fn nonstandard_targets_and_submodules_are_never_managed() {
    let lab = lab(1);
    lab.build(0);
    let w = lab.worktrees[0].clone();
    // A target at `--target-dir W/crates/widget` (a crate dir), and one at
    // `W/src`.
    let widget = w.join("crates/widget");
    fs::create_dir_all(widget.join("debug")).unwrap();
    fs::write(widget.join("Cargo.toml"), "[package]\nname = \"widget\"\n").unwrap();
    register(&lab, &w, &widget);
    register(&lab, &w, &w.join("src"));
    // A submodule of the main worktree, inside managed_roots.
    let sub_origin = lab.sb.root.join("sub-origin");
    crate_dir(&sub_origin);
    git(&sub_origin, &["init", "-q"]);
    git(&sub_origin, &["add", "-A"]);
    git(&sub_origin, &["commit", "-qm", "init"]);
    git(
        &lab.main,
        &[
            "submodule",
            "add",
            "-q",
            sub_origin.to_str().unwrap(),
            "sub",
        ],
    );
    let sub = lab.main.join("sub");
    let mut run = lab.build_in(&sub, &[]);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    let sub_t = sub.join("target");
    assert!(sub_t.is_dir(), "the submodule's build made no target");

    let mut cfg = lab.cfg();
    cfg.managed_roots.push(lab.sb.root.clone());
    let hints = lab.hints_under(
        &lab.sb.root,
        &[(&w, "surplus"), (&lab.main, "surplus"), (&sub, "surplus")],
    );
    let home = lab.sb.home();
    let plans = prune::plan(&home, &cfg, Some(&hints), &Options::default());
    for (t, expected) in [
        (widget.canonicalize().unwrap(), "source"),
        (w.join("src").canonicalize().unwrap(), "nonstandard-target"),
        (sub_t.canonicalize().unwrap(), "not-a-linked-worktree"),
    ] {
        let plan = plans
            .iter()
            .find(|p| p.target == t)
            .unwrap_or_else(|| panic!("no plan for {}", t.display()));
        let why = unmanaged(plan);
        assert!(
            why == expected || why == "nonstandard-target",
            "{}: {why}",
            t.display()
        );
        let _ = prune::apply(&home, &cfg, Some(&hints), plan, &idle);
    }
    assert!(
        widget.join("Cargo.toml").exists(),
        "a crate dir was deleted"
    );
    assert!(w.join("src/lib.rs").exists(), "W/src was deleted");
    assert!(sub_t.is_dir(), "a submodule's target was deleted");
}

#[test]
fn a_trim_never_follows_a_symlink_out_of_the_target() {
    // `T/debug/deps` is a symlink to a directory outside T that holds an
    // old dSYM. Neither the plan nor apply may reach through it.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let outside = lab.sb.root.join("outside");
    fs::create_dir_all(outside.join("victim.dSYM")).unwrap();
    fs::write(outside.join("victim.dSYM/keep"), "x").unwrap();
    age(&outside, 30);
    fs::remove_dir_all(t.join("debug/deps")).unwrap();
    std::os::unix::fs::symlink(&outside, t.join("debug/deps")).unwrap();
    // Something else to trim, so the plan is a trim.
    fs::create_dir_all(t.join("debug/incremental/w-old")).unwrap();
    age(&t.join("debug/incremental"), 30);
    let hints = lab.hints(&[(&lab.worktrees[0], "live")]);
    let cfg = lab.cfg();
    let plan = lab.plan_for(&cfg, Some(&hints), &t);
    assert!(
        plan.items
            .iter()
            .all(|i| i.path.starts_with(&t) && !i.path.starts_with(t.join("debug/deps"))),
        "the plan reached through a symlink: {:?}",
        plan.items
    );
    let _ = prune::apply(&lab.sb.home(), &cfg, Some(&hints), &plan, &idle);
    assert!(
        outside.join("victim.dSYM/keep").exists(),
        "a trim deleted outside the target"
    );
}

#[test]
fn a_hint_that_changes_after_the_plan_never_becomes_another_action() {
    // Planned as a surplus delete. By apply time the hints are gone (stale):
    // the evidence is `managed_roots` only, which never allows that delete.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let hints = lab.hints(&[(&lab.worktrees[0], "surplus")]);
    let cfg = lab.cfg();
    let plan = lab.plan_for(&cfg, Some(&hints), &t);
    assert_eq!(plan.action, Action::Delete);
    let outcome = sweep_apply(&lab, &cfg, &plan);
    assert_eq!(outcome, Outcome::DeleteOff);
    assert!(t.join("debug").is_dir(), "a delete ran on changed evidence");
}

#[test]
fn a_trim_item_used_after_the_plan_is_kept() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let entry = t.join("debug/incremental/w-old");
    fs::create_dir_all(entry.join("s-1")).unwrap();
    age(&t.join("debug/incremental"), 30);
    let hints = lab.hints(&[(&lab.worktrees[0], "live")]);
    let cfg = lab.cfg();
    let plan = lab.plan_for(&cfg, Some(&hints), &t);
    assert!(
        plan.items.iter().any(|i| i.path == entry),
        "{:?}",
        plan.items
    );
    // A build writes a new session into it after the plan.
    fs::create_dir_all(entry.join("s-2")).unwrap();
    let _ = prune::apply(&lab.sb.home(), &cfg, Some(&hints), &plan, &idle);
    assert!(
        entry.join("s-2").is_dir(),
        "an entry used after the plan was trimmed"
    );
}

/// A trim record with one copy that was renamed aside, in `debug/incremental`
/// of the first target: the target, the aside and the record.
fn one_copy_record(lab: &Lab) -> (PathBuf, PathBuf, ferric::target::Pending) {
    let home = lab.sb.home();
    let target = lab.target(0);
    let id = lab.id(&target);
    let incremental = target.join("debug/incremental");
    let original = incremental.join("w-old");
    let aside = incremental.join(".w-old.ferric-trim-1-1");
    fs::create_dir_all(original.join("nested")).unwrap();
    fs::write(original.join("nested/data"), b"data").unwrap();
    let recorded = ferric::target::ids(&original).unwrap();
    fs::rename(&original, &aside).unwrap();
    let pending = ferric::target::Pending::Trimming {
        items: vec![(original, aside.clone())],
        ids: vec![Some(recorded)],
    };
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.state = "trimming".to_owned();
    entry.pending = Some(pending.clone());
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    (target, aside, pending)
}

fn trim_claim_record(lab: &Lab, name: &str) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::DirBuilderExt as _;
    let (target, aside, previous) = one_copy_record(lab);
    let parent = aside.parent().unwrap();
    let dir = parent.join(name);
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let claimed = dir.join("copy");
    fs::rename(&aside, &claimed).unwrap();
    let claim = ferric::target::RemovalClaim {
        parent_ids: ferric::target::ids(parent).unwrap(),
        aside,
        claimed: claimed.clone(),
        ids: ferric::target::ids(&claimed).unwrap(),
        claim_ids: ferric::target::ids(&dir).unwrap(),
        copy_rm: Some(".ferric-rm-1111111111111111".into()),
        dir_rm: Some(".ferric-rm-2222222222222222".into()),
    };
    let home = lab.sb.home();
    let id = lab.id(&target);
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.pending = Some(ferric::target::Pending::Claiming {
        previous: Box::new(previous),
        claims: vec![claim],
        trim_verified: None,
    });
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    (target, claimed)
}

fn claim_fixture() -> (Lab, PathBuf, PathBuf) {
    let lab = lab(1);
    lab.build(0);
    let (target, copy) = trim_claim_record(&lab, ".ferric-claim-v2-1111111111111111");
    (lab, target, copy)
}

#[test]
fn trim_recovery_keeps_its_record_when_a_copy_is_not_proved_gone() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let t = lab.target(0);
    let id = lab.id(&t);
    let inc = t.join("debug/incremental");
    let aside = inc.join(".w-old.ferric-trim-1-1");
    fs::create_dir_all(&aside).unwrap();
    let ids = ferric::target::ids(&aside);
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.state = "trimming".to_owned();
    entry.pending = Some(ferric::target::Pending::Trimming {
        items: vec![(inc.join("w-old"), aside.clone())],
        ids: vec![ids],
    });
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    // The case: the name shows nothing, but not by directory opens.
    let outside = lab.sb.root.join("outside");
    fs::create_dir_all(&outside).unwrap();
    let moved = t.join("debug/incremental-moved");
    fs::rename(&inc, &moved).unwrap();
    std::os::unix::fs::symlink(&outside, &inc).unwrap();
    let _ = prune::finish_leftovers(&home, &lab.cfg(), &Options::default(), &idle);
    assert!(
        moved.join(".w-old.ferric-trim-1-1").exists(),
        "the copy stays"
    );
    assert!(
        ferric::target::entry(&home, &id).unwrap().pending.is_some(),
        "the record stays"
    );
}

#[test]
fn trim_recovery_never_follows_a_symlinked_parent() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let t = lab.target(0);
    let id = lab.id(&t);
    // A pruner died after renaming an item aside.
    let inc = t.join("debug/incremental");
    let aside = inc.join(".w-old.ferric-trim-1-1");
    fs::create_dir_all(&aside).unwrap();
    let ids = ferric::target::ids(&aside);
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.state = "trimming".to_owned();
    entry.pending = Some(ferric::target::Pending::Trimming {
        items: vec![(inc.join("w-old"), aside.clone())],
        ids: vec![ids],
    });
    fs::write(
        home.targets_dir().join(format!("{id}.json")),
        serde_json::to_vec(&entry).unwrap(),
    )
    .unwrap();
    // Its parent became a symlink to an outside dir with the same name in it.
    let outside = lab.sb.root.join("outside");
    fs::create_dir_all(outside.join(".w-old.ferric-trim-1-1")).unwrap();
    fs::write(outside.join(".w-old.ferric-trim-1-1/keep"), "x").unwrap();
    fs::rename(&inc, t.join("debug/incremental-moved")).unwrap();
    std::os::unix::fs::symlink(&outside, &inc).unwrap();
    let _ = prune::finish_leftovers(&home, &lab.cfg(), &Options::default(), &idle);
    assert!(
        outside.join(".w-old.ferric-trim-1-1/keep").exists(),
        "recovery followed a symlinked parent"
    );
    // The record stays: that aside wasn't finished.
    assert!(
        ferric::target::entry(&home, &id).unwrap().pending.is_some(),
        "recovery dropped the record of an aside it left alone"
    );
}

#[test]
fn an_explicit_delete_needs_the_target_idle_at_apply_time() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let t = lab.target(0);
    let id = lab.id(&t);
    let registry = ferric::fsat::Dir::open(&home.targets_dir()).unwrap();
    registry
        .unlink(std::ffi::OsStr::new(&format!("{id}.use")))
        .unwrap();
    let set_last_used = |ms: u64| {
        let mut entry = ferric::target::entry(&home, &id).unwrap();
        entry.last_used_ms = ms;
        registry
            .write_atomic(
                std::ffi::OsStr::new(&format!("{id}.json")),
                &serde_json::to_vec(&entry).unwrap(),
                false,
            )
            .unwrap();
    };
    set_last_used(ferric::events::now_ms() - 30 * 86_400_000);
    let cfg = lab.cfg();
    let options = Options {
        target: Some(t.clone()),
        delete: true,
        incremental: false,
    };
    let plan = prune::plan(&home, &cfg, None, &options).remove(0);
    assert_eq!(plan.action, Action::Delete);
    // A build ran after the plan.
    set_last_used(ferric::events::now_ms());
    let outcome = prune::apply(&home, &cfg, None, &plan, &idle);
    assert_eq!(outcome, Outcome::DeleteOff);
    assert!(t.join("debug").is_dir());
}

#[test]
fn managed_roots_delete_keeps_a_target_with_a_fresh_use_stamp() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let target = lab.target(0);
    let id = lab.id(&target);
    let registry = ferric::fsat::Dir::open(&home.targets_dir()).unwrap();
    let stamp = format!("{id}.use");
    let stamp = std::ffi::OsStr::new(&stamp);
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.last_used_ms = 1;
    registry
        .write_atomic(
            std::ffi::OsStr::new(&format!("{id}.json")),
            &serde_json::to_vec(&entry).unwrap(),
            false,
        )
        .unwrap();
    registry.unlink(stamp).unwrap();
    let cfg = lab.cfg();
    let options = Options {
        target: Some(target.clone()),
        delete: true,
        incremental: false,
    };
    let plan = prune::plan(&home, &cfg, None, &options).remove(0);
    assert_eq!(plan.action, Action::Delete);
    registry.write_atomic(stamp, b"1", false).unwrap();
    let fresh = prune::plan(&home, &cfg, None, &options).remove(0);
    assert_ne!(fresh.action, Action::Delete);
    let outcome = prune::apply(&home, &cfg, None, &plan, &idle);
    assert_eq!(outcome, Outcome::DeleteOff);
    assert!(target.join("debug").is_dir());
}

#[test]
fn directories_are_never_opened_through_a_symlinked_parent() {
    let lab = lab(1);
    let real = lab.sb.root.join("real-dir");
    fs::create_dir_all(real.join("child")).unwrap();
    let link = lab.sb.root.join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    assert!(ferric::fsat::Dir::open(&real.join("child")).is_ok());
    assert!(
        ferric::fsat::Dir::open(&link.join("child")).is_err(),
        "a directory was opened through a symlinked parent"
    );
}

fn unchanged_registration(lab: &Lab, target: &Path) -> impl FnOnce() {
    use std::os::unix::fs::MetadataExt as _;
    let dir = ferric::fsat::Dir::open(&lab.sb.home().targets_dir()).unwrap();
    let name = format!("{}.json", lab.id(target));
    let file = dir.open_existing(name.as_ref(), false).unwrap().unwrap();
    move || {
        let meta = file.metadata().unwrap();
        let ids = dir.ids(name.as_ref()).unwrap().unwrap().0;
        assert_eq!(ids, (meta.dev(), meta.ino()), "registration identity");
    }
}

fn cleanup_copies(lab: &Lab, recovery: bool, count: usize) -> PathBuf {
    lab.build(0);
    let target = lab.target(0);
    let deps = target.join("debug/deps");
    let mut items = Vec::new();
    let mut ids = Vec::new();
    for index in 0..count {
        let name = format!("gone-{index}.dsym.tar");
        let path = deps.join(&name);
        fs::write(&path, b"copy").unwrap();
        if recovery {
            let aside = deps.join(format!(".{name}.ferric-trim-1-{index}"));
            fs::rename(&path, &aside).unwrap();
            ids.push(ferric::target::ids(&aside));
            items.push((path, aside));
        }
    }
    if recovery {
        let home = lab.sb.home();
        let id = lab.id(&target);
        let mut entry = ferric::target::entry(&home, &id).unwrap();
        entry.state = "trimming".to_owned();
        entry.pending = Some(ferric::target::Pending::Trimming { items, ids });
        write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    }
    target
}

#[test]
fn a_permission_error_never_clears_a_leftover_record() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let t = lab.target(0);
    let id = lab.id(&t);
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    let (dev, ino) = ferric::target::ids(&t).unwrap();
    let aside = lab.worktrees[0].join(".target.ferric-removing-7-7");
    entry.generation += 1;
    entry.state = "deleting".to_owned();
    entry.pending = Some(ferric::target::Pending::Deleting {
        aside: aside.clone(),
        dev,
        ino,
        generation: entry.generation,
        parent_ids: ferric::target::ids(&entry.worktree),
    });
    fs::write(
        home.targets_dir().join(format!("{id}.json")),
        serde_json::to_vec(&entry).unwrap(),
    )
    .unwrap();
    fs::rename(&t, &aside).unwrap();
    // The worktree can't be searched: whether the copy exists is unknown.
    use std::os::unix::fs::PermissionsExt as _;
    let w = lab.worktrees[0].clone();
    fs::set_permissions(&w, fs::Permissions::from_mode(0o000)).unwrap();
    let _ = prune::finish_leftovers(&home, &lab.cfg(), &Options::default(), &idle);
    fs::set_permissions(&w, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(aside.is_dir());
    assert!(
        ferric::target::entry(&home, &id).unwrap().pending.is_some(),
        "a permission error cleared the only record of an aside"
    );
}

fn output_claim_busy(lab: &Lab) -> bool {
    let leases = ferric::fsat::Dir::open(&lab.sb.home().leases_dir()).unwrap();
    let claim = leases
        .open_file(std::ffi::OsStr::new("output-0.claim"), libc::O_RDWR)
        .unwrap();
    matches!(claim.try_lock(), Err(fs::TryLockError::WouldBlock))
}

#[test]
fn a_surviving_build_process_keeps_the_target_lease() {
    // Cargo exits, but a child it started still runs and holds a target
    // file open. Its executable and cwd are outside the target, so the
    // process scan can't see it: only the lease protects it. The holder
    // must keep the lease and the output claim until the child is gone.
    let lab = lab(1);
    let pidfile = lab.sb.root.join("survivor.pid");
    let mut run = lab.build_in(&lab.worktrees[0], &[("LINGER", pidfile.to_str().unwrap())]);
    // Recorded by identity as soon as its pid file appears, before the
    // build's end or a go can end it.
    let survivor = pid_file(&lab, &mut run, &pidfile);
    let cleanup = common::KillPids::new(vec![survivor]);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    let t = lab.target(0);
    assert!(
        output_claim_busy(&lab),
        "lingering holder dropped the claim"
    );
    // The slots are free again: a build can run.
    assert!(
        slots::usage(&lab.sb.pool(Pool::Build)).is_ok_and(|u| u.held.is_empty()),
        "the slots stayed with the survivor"
    );
    assert!(!lease_free(&lab, &t));
    refused(&lab, &["prune", "--apply"]);
    assert!(t.join("debug/held").exists());
    drop(cleanup);
    expect_release(&lab);
    refused(&lab, &["prune", "--apply"]);
}

/// A small disk image attached (no window: `-nobrowse`) at a directory,
/// detached on drop. macOS only.
#[cfg(target_os = "macos")]
struct Image {
    mountpoint: PathBuf,
    /// The whole disk (`/dev/diskN`): detached by device, since a prune may
    /// rename the mount point's parent.
    device: String,
}

#[cfg(target_os = "macos")]
impl Image {
    fn attach(scratch: &Path, mountpoint: &Path) -> Image {
        let image = scratch.join("disk.dmg");
        let status = std::process::Command::new("hdiutil")
            .args([
                "create",
                "-quiet",
                "-size",
                "2m",
                "-fs",
                "HFS+",
                "-volname",
                "ferrictest",
            ])
            .arg(&image)
            .status()
            .unwrap();
        assert!(status.success(), "hdiutil create failed");
        fs::create_dir_all(mountpoint).unwrap();
        let out = std::process::Command::new("hdiutil")
            .args(["attach", "-plist", "-nobrowse", "-mountpoint"])
            .arg(mountpoint)
            .arg(&image)
            .output()
            .unwrap();
        assert!(out.status.success(), "hdiutil attach failed");
        // The first dev-entry in hdiutil's answer is the whole disk.
        let plist = String::from_utf8_lossy(&out.stdout);
        let device = plist
            .split("<key>dev-entry</key>")
            .nth(1)
            .and_then(|rest| rest.split("<string>").nth(1))
            .and_then(|rest| rest.split("</string>").next())
            .map(|dev| dev.trim().to_owned())
            .expect("no dev-entry in hdiutil's answer");
        Image {
            mountpoint: mountpoint.to_path_buf(),
            device,
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for Image {
    fn drop(&mut self) {
        let _ = std::process::Command::new("hdiutil")
            .args(["detach", "-quiet", "-force", &self.device])
            .status();
    }
}

#[cfg(target_os = "macos")]
#[test]
fn a_mount_inside_a_target_is_never_deleted_through() {
    // A disk image is mounted inside the target, with a sentinel file.
    // The plan says `mount-point`, and an apply (planned before the mount
    // appeared) refuses it too: the image's data stays.
    let lab = lab(2);
    lab.build(0);
    lab.build(1);
    let scratch = lab.sb.root.join("img");
    fs::create_dir_all(&scratch).unwrap();
    // w1: planned first, then the image is mounted, then applied.
    let hints = lab.hints(&[
        (&lab.worktrees[0], "surplus"),
        (&lab.worktrees[1], "surplus"),
    ]);
    let cfg = lab.cfg();
    let late_plan = lab.plan_for(&cfg, Some(&hints), &lab.target(1));
    let late = Image::attach(&scratch, &lab.target(1).join("debug/mnt"));
    fs::write(late.mountpoint.join("sentinel"), "keep").unwrap();
    let outcome = prune::apply(&lab.sb.home(), &cfg, Some(&hints), &late_plan, &idle);
    assert_eq!(outcome, Outcome::DeleteOff);
    assert!(
        lab.target(1).join("debug").is_dir(),
        "the target moved: {outcome:?}"
    );
    assert!(
        late.mountpoint.join("sentinel").exists(),
        "an apply deleted through a mount: {outcome:?}"
    );
    drop(late);
    // w0: the image is there when the plan is made.
    let scratch0 = lab.sb.root.join("img0");
    fs::create_dir_all(&scratch0).unwrap();
    let image = Image::attach(&scratch0, &lab.target(0).join("debug/mnt"));
    fs::write(image.mountpoint.join("sentinel"), "keep").unwrap();
    let plan = lab.plan_for(&cfg, Some(&hints), &lab.target(0));
    let why = unmanaged(&plan);
    assert!(why.starts_with("mount-point"), "{why}");
    let _ = prune::apply(&lab.sb.home(), &cfg, Some(&hints), &plan, &idle);
    assert!(
        image.mountpoint.join("sentinel").exists(),
        "a delete crossed a mount point"
    );
}

// macOS only: its default volumes are case-insensitive, where `.GIT` is
// the same name as `.git`. On a case-sensitive file system (Linux ext4)
// `.GIT` is another name, and git doesn't treat it as metadata.
#[cfg(target_os = "macos")]
#[test]
fn a_nested_checkout_whose_metadata_differs_in_case_is_source() {
    // On a case-insensitive volume, `.GIT` is the same name as `.git`. A
    // nested checkout with it makes the target unmanaged.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fs::create_dir_all(t.join("debug/vendored/.GIT")).unwrap();
    let hints = lab.hints(&[(&lab.worktrees[0], "surplus")]);
    let plan = lab.plan_for(&lab.cfg(), Some(&hints), &t);
    assert_eq!(unmanaged(&plan), "source");
}

#[cfg(target_os = "macos")]
#[test]
fn the_tree_delete_stops_at_another_file_system() {
    // The last layer on its own: deleting a directory that holds a mount
    // point empties nothing on the mounted file system.
    let lab = lab(1);
    let parent = lab.sb.root.join("parent");
    let victim = parent.join("victim");
    fs::create_dir_all(&victim).unwrap();
    let scratch = lab.sb.root.join("img");
    fs::create_dir_all(&scratch).unwrap();
    let image = Image::attach(&scratch, &victim.join("mnt"));
    fs::write(image.mountpoint.join("sentinel"), "keep").unwrap();
    let ids = ferric::target::ids(&victim).unwrap();
    let dir = ferric::fsat::Dir::open(&parent).unwrap();
    let result = dir.remove_expected(std::ffi::OsStr::new("victim"), ids);
    assert!(result.is_err(), "a delete across a mount point succeeded");
    assert!(
        image.mountpoint.join("sentinel").exists(),
        "the delete emptied a mounted file system"
    );
}

#[test]
fn a_target_replaced_during_the_deep_check_is_left_alone() {
    // The plan leaves a target that changed during the check.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let pauses = lab.sb.root.join("pauses-walk");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.managed-walk:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &[],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&pauses, "prune.managed-walk"));
    fs::rename(&t, lab.sb.root.join("replaced-target")).unwrap();
    // The replacement holds a checkout. The plan still reports the change.
    fs::create_dir_all(t.join("debug/.git")).unwrap();
    go(&pauses, "prune.managed-walk");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let out = prune_out(&lab);
    assert!(out.contains("target-changed-during-the-check"), "{out}");
}

#[test]
fn the_checks_of_the_target_top_go_through_the_owned_directory() {
    // The target is swapped for a directory with a source file: the plan
    // reads the directory that it checked, and reports the change.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let pauses = lab.sb.root.join("pauses-owned");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.managed-owned:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &[],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&pauses, "prune.managed-owned"));
    fs::rename(&t, lab.sb.root.join("replaced-target")).unwrap();
    fs::create_dir(&t).unwrap();
    fs::write(t.join("Cargo.toml"), b"").unwrap();
    go(&pauses, "prune.managed-owned");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let out = prune_out(&lab);
    assert!(out.contains("target-changed-during-the-check"), "{out}");
    assert!(!out.contains("\"source\""), "{out}");
}

#[test]
fn the_marker_is_read_once_through_the_owned_directory() {
    // The marker changes after the target was opened, and before it is
    // read: the plan reads what is there then, and leaves the target.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let pauses = lab.sb.root.join("pauses-marker");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.managed-owned:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &[],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&pauses, "prune.managed-owned"));
    let marker = t.join(ferric::target::MARKER);
    let mut value: serde_json::Value = serde_json::from_slice(&fs::read(&marker).unwrap()).unwrap();
    value["target"] = serde_json::json!("/elsewhere");
    fs::write(&marker, serde_json::to_vec(&value).unwrap()).unwrap();
    go(&pauses, "prune.managed-owned");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let out = prune_out(&lab);
    assert!(out.contains("marker-mismatch"), "{out}");
}

#[test]
fn an_oversized_marker_is_refused() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let marker = t.join(ferric::target::MARKER);
    let mut text = fs::read_to_string(&marker).unwrap();
    // Still valid JSON, followed by a lot of white space.
    text.push_str(&" ".repeat(200_000));
    fs::write(&marker, text).unwrap();
    let mut pruner = prune_cli(&lab, "surplus", &[], &[]);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let out = prune_out(&lab);
    assert!(out.contains("too large"), "{out}");
}

#[cfg(target_os = "linux")]
#[test]
fn the_linux_mount_list_is_parsed_and_read() {
    // A bind mount on the same device shows up only in this list.
    let text = "36 35 98:0 /mnt1 /mnt\\040with\\040space rw - ext3 /dev/root rw\n\
                37 35 98:0 / /home/u/w/target/debug/cache rw - ext4 /dev/sda1 rw\n";
    let points = ferric::fsat::parse_mountinfo(text).unwrap();
    assert_eq!(
        points,
        vec![
            PathBuf::from("/mnt with space"),
            PathBuf::from("/home/u/w/target/debug/cache")
        ]
    );
    assert!(ferric::fsat::parse_mountinfo("garbage").is_err());
    let live = ferric::fsat::mount_points().unwrap();
    assert!(live.contains(&PathBuf::from("/")), "{live:?}");
}

/// The pid in `path`, once it is there. On failure the message says how
/// long it waited, whether the process that the test started had exited
/// (its status), whether the fake cargo started, and the sandbox's events:
/// a slow start and an early failure then look different. It
/// never reads the process's stderr: a survivor can hold that pipe open, so
/// a read to its end could hang the failed test.
fn pid_file(lab: &Lab, run: &mut Supervised, path: &Path) -> i32 {
    wait_for_pid(lab, run, path, true)
}

fn wait_for_pid(lab: &Lab, run: &mut Supervised, path: &Path, written_by_cargo: bool) -> i32 {
    let start = std::time::Instant::now();
    let mut pid = None;
    let mut exit = if run.child.is_reaped() {
        run.exited()
    } else {
        None
    };
    common::wait_until(Duration::from_secs(10), || {
        if exit.is_none() {
            exit = run.child.exited().ok().flatten();
        }
        pid = common::read_pid(path);
        pid.is_some() || (written_by_cargo && exit.is_some())
    });
    pid.unwrap_or_else(|| {
        let waited = start.elapsed();
        let state = exit
            .or_else(|| run.child.exited().ok().flatten())
            .map_or_else(|| "still runs".to_owned(), |s| format!("exited ({s})"));
        let log = fs::read_to_string(lab.sb.log()).unwrap_or_default();
        let events = fs::read_to_string(lab.sb.home().events_path()).unwrap_or_default();
        panic!(
            "no pid in {} after {waited:?}; the process that the test started {state}\n\
             cargo log: {log}\nevents:\n{events}",
            path.display()
        );
    })
}

fn lease_free(lab: &Lab, t: &Path) -> bool {
    ferric::lease::try_exclusive(&lab.sb.home(), &lab.id(t)).is_ok_and(|l| l.is_some())
}

#[test]
fn a_survivors_later_child_keeps_the_lease() {
    // The listed survivor forks a child after the hand-off, then exits. The
    // child (in the build's process group) still uses a target file: the
    // lease stays until the child is gone too.
    let lab = lab(1);
    let base = lab.sb.root.join("survivor");
    let mut run = lab.build_in(&lab.worktrees[0], &[("FORK_AFTER", base.to_str().unwrap())]);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    let survivor = pid_file(&lab, &mut run, &base);
    // Recorded by identity before the go lets it exit (its pid could be
    // reused after that).
    let _survivor = common::KillPids::new(vec![survivor]);
    fs::write(format!("{}.go", base.display()), "").unwrap();
    let child = wait_for_pid(
        &lab,
        &mut run,
        &PathBuf::from(format!("{}.child", base.display())),
        false,
    );
    let cleanup = common::KillPids::new(vec![child]);
    assert!(
        common::wait_until(Duration::from_secs(10), || !ferric::procinfo::alive(
            survivor
        ) || ferric::procinfo::is_zombie(
            survivor
        )),
        "the survivor didn't exit"
    );
    let t = lab.target(0);
    std::thread::sleep(Duration::from_millis(600));
    assert!(
        !lease_free(&lab, &t),
        "the lease ended while the survivor's child ran"
    );
    drop(cleanup);
    assert!(
        common::wait_until(Duration::from_secs(10), || lease_free(&lab, &t)),
        "the lease stayed after the last build process was gone"
    );
}

struct ListedLinger {
    run: Supervised,
    survivor: ferric::procinfo::Ident,
    holder: ferric::procinfo::Ident,
    release_survivor: fs::File,
    _stop_survivor: common::KillPids,
    _stop_holder: common::KillPids,
    trace: PathBuf,
}

fn listed_linger(lab: &Lab, fault: &str, keep_leader: bool) -> ListedLinger {
    use std::os::unix::fs::OpenOptionsExt as _;
    let root = &lab.sb.root;
    let trace = root.join("trace");
    let pidfile = root.join("survivor.pid");
    let pipe = root.join("cargo.go.pipe");
    assert!(
        std::process::Command::new("mkfifo")
            .arg(&pipe)
            .status()
            .unwrap()
            .success()
    );
    let release_survivor = fs::File::options()
        .read(true)
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(pipe)
        .unwrap();
    let cargo = root.join("home/bin/cargo");
    let mut cmd = if keep_leader {
        let mut shell = lab.sb.command("/bin/sh");
        let script = r#""$0" build || exit 1
            : > "$HOME/shim.done"
            until [ -f "$HOME/leader.go" ]; do sleep 0.05; done"#;
        shell.arg("-c").arg(script).arg(cargo);
        shell
    } else {
        let mut shim = lab.sb.command(cargo);
        shim.arg("build");
        shim
    };
    let pause = format!("linger.before-send:{}", root.display());
    cmd.current_dir(&lab.worktrees[0])
        .env("LINGER", &pidfile)
        .env("LINGER_GO", root.join("cargo.go"))
        .env("FERRIC_TEST_PAUSE", pause)
        .env("FERRIC_TEST_FAULT", fault)
        .env("FERRIC_TEST_TRACE", &trace);
    let mut run = Supervised::spawn(cmd);
    let pid = pid_file(lab, &mut run, &pidfile);
    let mut survivor = None;
    assert!(common::wait_until(Duration::from_secs(10), || {
        let Some(before) = common::found(pid) else {
            return false;
        };
        survivor = (before.pgid == run.pgid
            && ferric::procinfo::exe(pid).is_some_and(|path| path.ends_with("cat"))
            && common::found(pid) == Some(before))
        .then_some(before);
        survivor.is_some()
    }));
    let survivor = survivor.unwrap();
    let stop_survivor = common::KillPids::of(vec![survivor]);
    let build = common::found(survivor.ppid).unwrap();
    assert_eq!(build.pgid, run.pgid);
    let holder = common::holder_of(build.ppid).expect("the build's holder");
    assert_eq!(holder.pgid, run.pgid);
    let stop_holder = common::KillPids::of(vec![holder]);
    go(root, "cargo");
    assert!(reached(root, "linger.before-send"));
    let event = fs::read_to_string(lab.sb.home().events_path())
        .unwrap()
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|event| event["kind"] == "lease.lingering")
        .unwrap();
    let listed = event["survivors"].as_array().unwrap();
    assert!(listed.contains(&serde_json::Value::from(pid)), "{event}");
    assert_eq!(event["holder"], holder.pid);
    let shim = common::read_pid(&root.join("linger.before-send.reached"));
    assert_eq!(Some(holder.ppid), shim);
    let current = common::found(holder.pid).unwrap();
    assert_eq!(ferric::tree::key(&current), ferric::tree::key(&holder));
    go(root, "linger.before-send");
    if keep_leader {
        let done = root.join("shim.done");
        assert!(common::wait_until(Duration::from_secs(10), || done.exists()));
    } else {
        assert_eq!(run.wait(), Some(0));
    }
    assert_eq!(events(lab, "lease.replaced"), 0);
    assert_eq!(events(lab, "lease.handoff_failed"), 0);
    assert!(traced(&trace, holder.pid, "holder.lingering"));
    ListedLinger {
        run,
        survivor,
        holder,
        release_survivor,
        _stop_survivor: stop_survivor,
        _stop_holder: stop_holder,
        trace,
    }
}

fn expect_held(lab: &Lab) {
    let lease = ferric::lease::try_exclusive(&lab.sb.home(), &lab.id(&lab.target(0))).unwrap();
    assert!(lease.is_none(), "the lingering lease is free");
}

fn expect_release(lab: &Lab) {
    let id = lab.id(&lab.target(0));
    assert!(common::wait_until(Duration::from_secs(10), || {
        let Some(file) = ferric::lease::try_exclusive(&lab.sb.home(), &id).unwrap() else {
            return false;
        };
        file.unlock().unwrap();
        true
    }));
}

#[test]
fn an_inspection_error_keeps_the_lingering_lease() {
    use ferric::procinfo::{Status, status};
    let lab = lab(1);
    let linger = listed_linger(&lab, "holder-inspect-error", false);
    let holder = linger.holder;
    drop(linger.release_survivor);
    assert!(common::wait_until(Duration::from_secs(10), || matches!(
        status(linger.survivor.pid, linger.survivor.start),
        Status::Gone | Status::Mismatch | Status::Zombie
    )));
    let marker = format!(" {} holder.linger-inspect-error\n", holder.pid);
    let holds = || {
        fs::read_to_string(&linger.trace)
            .unwrap()
            .matches(&marker)
            .count()
    };
    let required = holds() + 2;
    assert!(common::wait_until(Duration::from_secs(10), || holds() >= required));
    let now = common::found(holder.pid).unwrap();
    assert_eq!(ferric::tree::key(&now), ferric::tree::key(&holder));
    assert!(matches!(status(holder.pid, holder.start), Status::Running));
    expect_held(&lab);
}

#[test]
fn a_stopped_holder_at_the_hand_off_is_replaced() {
    // The holder is stopped when the shim hands it the lease. The hand-off
    // times out: a replacement keeper takes the lease first, then the old
    // holder is killed. The lease never ends while the survivor runs.
    let lab = lab(1);
    let pidfile = lab.sb.root.join("survivor.pid");
    let pauses = lab.sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("linger.before-send:{}", pauses.display());
    let mut run = lab.build_in(
        &lab.worktrees[0],
        &[
            ("LINGER", pidfile.to_str().unwrap()),
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_HOLDER_REPLY_MS", "1500"),
        ],
    );
    assert!(reached(&pauses, "linger.before-send"));
    let shim = run.pgid;
    let old_id = common::holder_of(shim).expect("the build's holder");
    let old = old_id.pid;
    let cleanup_old = common::KillPids::of(vec![old_id]);
    common::send(&old_id, libc::SIGSTOP);
    // Recorded by identity before the go (the build's child started it
    // and wrote its pid file before the hand-off's pause).
    let survivor = pid_file(&lab, &mut run, &pidfile);
    let cleanup = common::KillPids::new(vec![survivor]);
    go(&pauses, "linger.before-send");
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert!(
        !ferric::procinfo::alive(old) || ferric::procinfo::is_zombie(old),
        "the stopped holder wasn't ended"
    );
    drop(cleanup_old);
    let t = lab.target(0);
    assert!(
        !lease_free(&lab, &t),
        "the lease ended with a failed hand-off"
    );
    assert_eq!(events(&lab, "lease.replaced"), 1, "no replacement keeper");
    assert!(output_claim_busy(&lab), "replacement dropped the claim");
    drop(cleanup);
    assert!(
        common::wait_until(Duration::from_secs(10), || lease_free(&lab, &t)),
        "the replacement kept the lease after the survivor was gone"
    );
    assert!(common::wait_until(Duration::from_secs(10), || {
        !output_claim_busy(&lab)
    }));
}

#[test]
fn a_chain_of_forks_and_exits_after_the_hand_off_keeps_the_lease() {
    // After the hand-off, the survivor forks a child, which forks a
    // grandchild, and both exit. Only the grandchild, in the build's
    // process group, still uses a target file: the lease must stay. The
    // holder asks the kernel about the whole group at once, so no chain can
    // slip between scans.
    let lab = lab(1);
    let base = lab.sb.root.join("survivor");
    let mut run = lab.build_in(&lab.worktrees[0], &[("FORK_AFTER", base.to_str().unwrap())]);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    let survivor = pid_file(&lab, &mut run, &base);
    // Recorded by identity before the go lets it exit (its pid could be
    // reused after that).
    let _survivor = common::KillPids::new(vec![survivor]);
    fs::write(format!("{}.go", base.display()), "").unwrap();
    let grandchild = wait_for_pid(
        &lab,
        &mut run,
        &PathBuf::from(format!("{}.child", base.display())),
        false,
    );
    let cleanup = common::KillPids::new(vec![grandchild]);
    assert!(common::wait_until(Duration::from_secs(10), || {
        !ferric::procinfo::alive(survivor) || ferric::procinfo::is_zombie(survivor)
    }));
    let t = lab.target(0);
    std::thread::sleep(Duration::from_millis(800));
    assert!(
        !lease_free(&lab, &t),
        "the lease ended while a grandchild ran"
    );
    drop(cleanup);
    assert!(common::wait_until(Duration::from_secs(10), || lease_free(
        &lab, &t
    )));
}

#[test]
fn a_failed_replacement_leaves_the_stopped_holder_with_the_lease() {
    // The holder is stopped at the hand-off, and the replacement keeper
    // fails (injected). Killing the old holder would free the lease while
    // the survivor runs: it must stay, holding the lease. (When the shim
    // exits, the orphaned group's stopped holder gets SIGCONT, and it can
    // still take the request waiting in its input.)
    let lab = lab(1);
    let pidfile = lab.sb.root.join("survivor.pid");
    let pauses = lab.sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let trace = lab.sb.root.join("trace");
    let spec = format!("linger.before-send:{}", pauses.display());
    let mut run = lab.build_in(
        &lab.worktrees[0],
        &[
            ("LINGER", pidfile.to_str().unwrap()),
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_HOLDER_REPLY_MS", "1500"),
            ("FERRIC_TEST_FAULT", "lease-replacement-fails"),
            ("FERRIC_TEST_TRACE", trace.to_str().unwrap()),
        ],
    );
    assert!(reached(&pauses, "linger.before-send"));
    let old_id = common::holder_of(run.pgid).expect("the build's holder");
    let old = old_id.pid;
    let cleanup_old = common::KillPids::of(vec![old_id]);
    common::send(&old_id, libc::SIGSTOP);
    // Recorded by identity before the go (the build's child started it
    // and wrote its pid file before the hand-off's pause).
    let survivor = pid_file(&lab, &mut run, &pidfile);
    let cleanup = common::KillPids::new(vec![survivor]);
    go(&pauses, "linger.before-send");
    // Not its stderr: the survivor keeps that pipe open (a read would wait
    // for the survivor to exit).
    assert_eq!(run.wait(), Some(0));
    assert_eq!(
        events(&lab, "lease.handoff_failed"),
        1,
        "the replacement didn't fail"
    );
    // No release is reported for a holder that did not end cleanly.
    assert_eq!(events(&lab, "slot.released"), 0);
    let lease_events: Vec<String> = fs::read_to_string(lab.sb.home().events_path())
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains("lease.") || l.contains("holder."))
        .map(str::to_owned)
        .collect();
    // Barrier: the old holder, continued once the shim's exit orphaned its
    // group, read the request waiting in its input, failed its late reply,
    // and lingers.
    assert!(
        traced(&trace, old, "holder.linger-replied") && traced(&trace, old, "holder.lingering"),
        "the old holder never took its late request: {lease_events:?}"
    );
    assert!(
        ferric::procinfo::alive(old) && !ferric::procinfo::is_zombie(old),
        "the old holder was ended though its replacement failed: {lease_events:?}"
    );
    assert!(
        !lease_free(&lab, &lab.target(0)),
        "the lease ended with a failed replacement"
    );
    drop(cleanup);
    drop(cleanup_old);
}

/// The lingering holder's pid, from the hand-off event.
fn lingering_holder(lab: &Lab) -> i32 {
    fs::read_to_string(lab.sb.home().events_path())
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains("\"kind\":\"lease.lingering\""))
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter_map(|v| v["holder"].as_i64())
        .next_back()
        .and_then(|p| i32::try_from(p).ok())
        .expect("no lease.lingering event")
}

/// The lingering holder ([`lingering_holder`]), by identity, checked to run
/// as a holder.
fn lingering_holder_id(lab: &Lab) -> ferric::procinfo::Ident {
    common::holder(lingering_holder(lab)).expect("the lingering holder")
}

/// Waits until the trace file `trace` has `marker` from process `pid`.
fn traced(trace: &Path, pid: i32, marker: &str) -> bool {
    let line = format!(" {pid} {marker}");
    common::wait_until(Duration::from_secs(10), || {
        fs::read_to_string(trace).is_ok_and(|t| t.lines().any(|l| l.ends_with(&line)))
    })
}

/// Waits until `pid` is gone (or a zombie).
fn gone(pid: i32) -> bool {
    common::wait_until(Duration::from_secs(10), || {
        !ferric::procinfo::alive(pid) || ferric::procinfo::is_zombie(pid)
    })
}

#[test]
fn a_fork_between_the_last_snapshot_and_its_check_keeps_the_lease() {
    // The build's last tree snapshot sees the survivor. Before its status
    // check, the survivor forks a child that forks a grandchild, and both
    // exit: the snapshot has no live survivor, and it never saw the
    // grandchild, which still uses a target file. The shim asks the build's
    // process group too, so the lease stays with the grandchild.
    let lab = lab(1);
    let base = lab.sb.root.join("survivor");
    let pauses = lab.sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("retire.after-sweep:{}", pauses.display());
    let mut run = lab.build_in(
        &lab.worktrees[0],
        &[
            ("FORK_AFTER", base.to_str().unwrap()),
            ("FERRIC_TEST_PAUSE", &spec),
        ],
    );
    assert!(reached(&pauses, "retire.after-sweep"));
    let survivor = pid_file(&lab, &mut run, &base);
    // Recorded by identity before the go lets it exit (its pid could be
    // reused after that).
    let _survivor = common::KillPids::new(vec![survivor]);
    fs::write(format!("{}.go", base.display()), "").unwrap();
    let grandchild = wait_for_pid(
        &lab,
        &mut run,
        &PathBuf::from(format!("{}.child", base.display())),
        false,
    );
    let cleanup = common::KillPids::new(vec![grandchild]);
    assert!(gone(survivor), "the survivor didn't exit");
    go(&pauses, "retire.after-sweep");
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    let t = lab.target(0);
    assert!(
        !lease_free(&lab, &t),
        "the lease ended while a grandchild the snapshot missed ran"
    );
    drop(cleanup);
    assert!(
        common::wait_until(Duration::from_secs(10), || lease_free(&lab, &t)),
        "the lease stayed after the grandchild was gone"
    );
}

#[test]
fn an_oversized_survivor_list_keeps_the_lease() {
    // 5000 survivors (the list padded, injected) are far more than one
    // 64 KiB request holds. The hand-off sends them in short lines, so the
    // holder takes it: no replacement, and the lease stays until the
    // survivor is gone.
    let lab = lab(1);
    let pidfile = lab.sb.root.join("survivor.pid");
    let mut run = lab.build_in(
        &lab.worktrees[0],
        &[
            ("LINGER", pidfile.to_str().unwrap()),
            ("FERRIC_TEST_LINGER_PAD", "5000"),
        ],
    );
    // Recorded by identity as soon as its pid file appears, before the
    // build's end or a go can end it.
    let survivor = pid_file(&lab, &mut run, &pidfile);
    let cleanup = common::KillPids::new(vec![survivor]);
    // Not its stderr: the survivor keeps that pipe open.
    assert_eq!(run.wait(), Some(0));
    assert_eq!(
        (
            events(&lab, "lease.replaced"),
            events(&lab, "lease.handoff_failed")
        ),
        (0, 0),
        "the hand-off failed"
    );
    let t = lab.target(0);
    std::thread::sleep(Duration::from_millis(600));
    assert!(
        !lease_free(&lab, &t),
        "the lease ended with an oversized survivor list"
    );
    drop(cleanup);
    assert!(
        common::wait_until(Duration::from_secs(10), || lease_free(&lab, &t)),
        "the lease stayed after the survivor was gone"
    );
}

#[test]
fn a_kill_error_keeps_the_lingering_lease() {
    // The group check fails with EPERM (injected), not ESRCH: that is no
    // proof the group is empty, so the lease stays after the survivor is
    // gone.
    let lab = lab(1);
    let pidfile = lab.sb.root.join("survivor.pid");
    let trace = lab.sb.root.join("trace");
    let mut run = lab.build_in(
        &lab.worktrees[0],
        &[
            ("LINGER", pidfile.to_str().unwrap()),
            ("FERRIC_TEST_FAULT", "holder-kill-error"),
            ("FERRIC_TEST_TRACE", trace.to_str().unwrap()),
        ],
    );
    // Recorded by identity as soon as its pid file appears, before the
    // build's end or a go can end it.
    let survivor = pid_file(&lab, &mut run, &pidfile);
    let survivor_kill = common::KillPids::new(vec![survivor]);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    let holder_id = lingering_holder_id(&lab);
    let holder = holder_id.pid;
    let _holder = common::KillPids::of(vec![holder_id]);
    drop(survivor_kill);
    assert!(gone(survivor));
    assert!(traced(&trace, holder, "holder.linger-kill-error"));
    std::thread::sleep(Duration::from_millis(600));
    assert!(
        ferric::procinfo::alive(holder) && !ferric::procinfo::is_zombie(holder),
        "the holder stopped lingering on a kill error"
    );
    assert!(
        !lease_free(&lab, &lab.target(0)),
        "a kill error let the lease go"
    );
}

#[test]
fn a_failed_setpgid_keeps_the_lingering_lease() {
    // The holder can't leave the build's group (injected). It stays in it,
    // so the group never looks empty and the lease stays: protection is
    // never lost for it.
    let lab = lab(1);
    let pidfile = lab.sb.root.join("survivor.pid");
    let trace = lab.sb.root.join("trace");
    let mut run = lab.build_in(
        &lab.worktrees[0],
        &[
            ("LINGER", pidfile.to_str().unwrap()),
            ("FERRIC_TEST_FAULT", "holder-setpgid-fails"),
            ("FERRIC_TEST_TRACE", trace.to_str().unwrap()),
        ],
    );
    // Recorded by identity as soon as its pid file appears, before the
    // build's end or a go can end it.
    let survivor = pid_file(&lab, &mut run, &pidfile);
    let survivor_kill = common::KillPids::new(vec![survivor]);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    let holder_id = lingering_holder_id(&lab);
    let holder = holder_id.pid;
    let _holder = common::KillPids::of(vec![holder_id]);
    assert!(traced(&trace, holder, "holder.linger-in-group"));
    drop(survivor_kill);
    assert!(gone(survivor));
    std::thread::sleep(Duration::from_millis(600));
    assert!(
        !lease_free(&lab, &lab.target(0)),
        "the lease ended though the holder couldn't leave the group"
    );
}

#[test]
fn a_new_leader_of_the_group_number_ends_the_group_watch() {
    // The build runs under a shell that leads its process group and stays
    // (an unrelated member that would keep the lease). The holder recorded
    // the leader's start off by one (injected): the process with the
    // group's number is not the recorded leader, as when the original
    // group emptied and its number went to a new group. That group never
    // counts: the lease ends with the last listed survivor, while the shell
    // still runs.
    let lab = lab(1);
    let mut linger = listed_linger(&lab, "holder-leader-skew", true);
    let holder = linger.holder.pid;
    assert!(traced(&linger.trace, holder, "holder.linger-group-reused"));
    assert!(traced(
        &linger.trace,
        holder,
        "holder.linger-listed-after-reuse"
    ));
    assert!(matches!(
        ferric::procinfo::status(linger.survivor.pid, linger.survivor.start),
        ferric::procinfo::Status::Running
    ));
    expect_held(&lab);
    drop(linger.release_survivor);
    assert!(traced(&linger.trace, holder, "holder.linger-done"));
    expect_release(&lab);
    assert!(linger.run.exited().is_none(), "the shell exited early");
    go(&lab.sb.root, "leader");
    assert_eq!(linger.run.wait(), Some(0));
}

#[test]
fn a_failed_group_list_keeps_the_lease() {
    // The group list fails the way libproc reports it: 0 bytes, with errno
    // set (injected). That is no proof the build left nothing running, so
    // the shim hands the lease to a lingering holder instead of releasing
    // it. The holder's own check then finds the group empty and ends it.
    let lab = lab(1);
    let mut run = lab.build_in(
        &lab.worktrees[0],
        &[("FERRIC_TEST_FAULT", "proc-listpids-error")],
    );
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert_eq!(
        events(&lab, "lease.lingering"),
        1,
        "a failed group list released the lease"
    );
    let t = lab.target(0);
    assert!(
        common::wait_until(Duration::from_secs(10), || lease_free(&lab, &t)),
        "the lease stayed after the build's group was empty"
    );
}

#[test]
fn prune_apply_refuses_on_another_os() {
    // On an OS other than macOS (injected), `--apply` refuses before it
    // touches anything: no delete, and no leftover finished, even one whose
    // record could be cleared. The dry run still reports.
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let t = lab.target(0);
    let id = lab.id(&t);
    let inc = t.join("debug/incremental");
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.state = "trimming".to_owned();
    entry.pending = Some(ferric::target::Pending::Trimming {
        items: vec![(inc.join("w-old"), inc.join(".w-old.ferric-trim-8-8"))],
        ids: vec![Some((1, 1))],
    });
    fs::write(
        home.targets_dir().join(format!("{id}.json")),
        serde_json::to_vec(&entry).unwrap(),
    )
    .unwrap();
    let faults = "procscan-skip-uninspectable,prune-os-unsupported";
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[("FERRIC_TEST_FAULT", faults)],
    );
    assert_ne!(pruner.wait(), Some(0), "--apply ran on another OS");
    assert!(pruner.stderr().contains(REMOVAL_OFF), "no clear error");
    assert!(t.join("debug").is_dir(), "deleted on another OS");
    assert!(
        ferric::target::entry(&home, &id).unwrap().pending.is_some(),
        "a leftover was finished on another OS"
    );
    let mut dry = prune_cli(&lab, "surplus", &[], &[("FERRIC_TEST_FAULT", faults)]);
    assert_eq!(dry.wait(), Some(0), "{}", dry.stderr());
    // It plans the target (no action yet: its record is still pending).
    let out: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
    assert!(
        out["plans"]
            .as_array()
            .is_some_and(|plans| plans.iter().any(|p| p["target"] == t.to_str().unwrap())),
        "{out}"
    );
}

#[test]
fn a_held_cargo_lock_at_depth_three_stops_the_whole_target_rename() {
    // A cargo outside ferric builds a lane with a target triple:
    // `T/<lane>/<triple>/<profile>/.cargo-lock`. The prune must see it.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let hints = lab.hints(&[(&lab.worktrees[0], "surplus")]);
    let cfg = lab.cfg();
    let profile = t.join("rust-analyzer/aarch64-apple-darwin/debug");
    fs::create_dir_all(&profile).unwrap();
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(profile.join(".cargo-lock"))
        .unwrap();
    lock.lock().unwrap();
    assert!(prune::walk_cargo_lock_held(&t, 0).unwrap());
    let plan = lab.plan_for(&cfg, Some(&hints), &t);
    let outcome = prune::apply(&lab.sb.home(), &cfg, Some(&hints), &plan, &idle);
    assert_eq!(outcome, Outcome::DeleteOff);
    assert!(t.join("debug").is_dir(), "deleted under a depth-3 cargo");
}

#[test]
fn a_fifo_cargo_lock_never_hangs_the_pruner() {
    // A `.cargo-lock` that is a FIFO with no writer: a plain open would
    // block forever while the pruner holds the locks. It must fail closed
    // at once.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let fifo = std::ffi::CString::new(t.join("debug/.cargo-lock").to_str().unwrap()).unwrap();
    // SAFETY: a valid C string and mode.
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    assert!(prune::walk_cargo_lock_held(&t, 0).is_err());
    let hints = lab.hints(&[(&lab.worktrees[0], "surplus")]);
    let cfg = lab.cfg();
    let home = lab.sb.home();
    let plan = lab.plan_for(&cfg, Some(&hints), &t);
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = sender.send(prune::apply(&home, &cfg, Some(&hints), &plan, &idle));
    });
    let outcome = receiver
        .recv_timeout(Duration::from_secs(10))
        .expect("the pruner hung on a FIFO");
    assert_eq!(outcome, Outcome::DeleteOff);
    assert!(t.join("debug").is_dir());
}

#[test]
fn a_lease_held_past_the_limit_restarts_admission() {
    // A pruner holds the lease and doesn't let go (stopped, say). The
    // build's wait has a limit: it gives its slots back and admits again,
    // then runs once the lease is free.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let held = ferric::lease::try_exclusive(&lab.sb.home(), &lab.id(&t))
        .unwrap()
        .expect("the lease");
    let mut run = lab.build_in(&lab.worktrees[0], &[("FERRIC_TEST_LEASE_WAIT_MS", "300")]);
    assert!(
        common::wait_until(Duration::from_secs(15), || events(
            &lab,
            "lease.wait_timeout"
        ) >= 2),
        "the build never gave up its lease wait"
    );
    held.unlock().unwrap();
    drop(held);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
}

/// Every file under `root` with its bytes (directories by name), sorted.
fn snapshot(root: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
    let mut found = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap().filter_map(Result::ok) {
            let path = entry.path();
            let meta = fs::symlink_metadata(&path).unwrap();
            if meta.is_dir() {
                found.push((path.clone(), None));
                stack.push(path);
            } else if meta.is_file() {
                found.push((path.clone(), Some(fs::read(&path).unwrap_or_default())));
            } else {
                found.push((path, None));
            }
        }
    }
    found.sort();
    found
}

const REMOVAL_OFF: &str = "Removal is turned off in this version";

fn removal_lab() -> Lab {
    let lab = lab(1);
    lab.build(0);
    fill(&lab.target(0));
    write_sweep_config(&lab, 0);
    lab
}

fn check_unchanged(lab: &Lab, request: impl FnOnce()) {
    let state = || (snapshot(lab.sb.home().root()), snapshot(&lab.worktrees[0]));
    let before = state();
    request();
    assert_eq!(events(lab, "prune.gc"), 0);
    assert!(state() == before, "request changed the tree or records");
}

fn refused(lab: &Lab, args: &[&str]) {
    let mut command = lab.sb.command(common::FERRIC);
    command
        .args(args)
        .env("FERRIC_PRUNE_SWEEP", "1")
        .env(ferric::sweep::WORKER_ENV, "1")
        .env("FERRIC_TEST_FAULT", "prune-any-os");
    check_unchanged(lab, || {
        let output = command.output().unwrap();
        let text = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "expected refusal");
        assert!(text.contains(REMOVAL_OFF), "expected refusal: {text}");
        assert!(text.contains("finished worktree") && text.contains("cargo clean"));
    });
}

#[test]
fn removal_off_cli_apply() {
    let lab = removal_lab();
    refused(&lab, &["prune", "--apply"]);
    lab.sb.config("[");
    refused(&lab, &["prune", "--apply"]);
}

#[test]
fn removal_off_cli_delete() {
    let lab = removal_lab();
    let target = lab.target(0);
    let path = target.to_str().unwrap();
    refused(&lab, &["prune", "--target", path, "--delete", "--apply"]);
    lab.sb.config("[");
    refused(&lab, &["prune", "--target", path, "--delete", "--apply"]);
}

#[test]
fn removal_off_cli_incremental() {
    let lab = removal_lab();
    refused(&lab, &["prune", "--incremental", "--apply", "--json"]);
}

#[test]
fn removal_off_worker() {
    refused(&removal_lab(), &["prune-sweep"]);
}

#[test]
fn removal_off_worker_start() {
    let lab = removal_lab();
    if std::env::var_os("FERRIC_TEST_SWEEP_START").is_none() {
        let output = lab
            .sb
            .command(std::env::current_exe().unwrap())
            .args(["--exact", "removal_off_worker_start"])
            .env("FERRIC_TEST_SWEEP_START", "1")
            .env("FERRIC_PRUNE_SWEEP", "1")
            .env("FERRIC_TEST_FAULT", "prune-any-os")
            .output()
            .unwrap();
        assert!(output.status.success(), "worker start: {output:?}");
        return;
    }
    check_unchanged(&lab, || {
        let absent = lab.sb.root.join("absent");
        ferric::sweep::maybe_start(&lab.sb.home(), &sweep_cfg(&lab, 0, 20), &absent);
    });
}

#[test]
fn removal_off_run() {
    let lab = removal_lab();
    let mut cfg = lab.cfg();
    cfg.hints.fleet = Some(false);
    check_unchanged(&lab, || {
        let gc = || -> Option<serde_json::Value> { panic!("unexpected gc") };
        let result = prune::run(
            &lab.sb.home(),
            &cfg,
            &Options::default(),
            true,
            true,
            &idle,
            &gc,
        );
        assert!(result.is_err_and(|error| error.is::<prune::DeleteOff>()));
    });
}

#[test]
fn removal_off_apply() {
    let lab = removal_lab();
    let cfg = sweep_cfg(&lab, 0, 20);
    let hints = lab.hints(&[(&lab.worktrees[0], "surplus")]);
    let whole = lab.plan_for(&cfg, Some(&hints), &lab.target(0));
    let sweep = sweep_plan(&lab, &cfg, &lab.target(0));
    for plan in [whole, sweep] {
        check_unchanged(&lab, || {
            let outcome = prune::apply(&lab.sb.home(), &cfg, Some(&hints), &plan, &idle);
            assert_eq!(outcome, Outcome::DeleteOff, "expected apply refusal");
        });
    }
}

#[test]
fn removal_off_apply_paced() {
    let lab = removal_lab();
    let home = lab.sb.home();
    let cfg = sweep_cfg(&lab, 0, 20);
    let plan = sweep_plan(&lab, &cfg, &lab.target(0));
    let mut pacer =
        ferric::pace::Pacer::new(&home, ferric::pace::Limits::from_config(&cfg.prune).0);
    check_unchanged(&lab, || {
        let result = prune::apply_paced(&home, &cfg, None, &plan, &idle, &mut pacer);
        assert_eq!(result, Outcome::DeleteOff, "expected paced refusal");
    });
}

#[test]
fn removal_off_finish() {
    let lab = removal_lab();
    let (target, _, _) = one_copy_record(&lab);
    check_unchanged(&lab, || {
        let result =
            prune::finish_leftovers(&lab.sb.home(), &lab.cfg(), &Options::default(), &idle);
        assert_eq!(result, [(target, Outcome::DeleteOff)]);
    });
}

#[test]
fn removal_off_finish_paced() {
    let (lab, target, _) = claim_fixture();
    let home = lab.sb.home();
    let cfg = sweep_cfg(&lab, 0, 20);
    let mut pacer =
        ferric::pace::Pacer::new(&home, ferric::pace::Limits::from_config(&cfg.prune).0);
    check_unchanged(&lab, || {
        let result =
            prune::finish_leftovers_paced(&home, &cfg, &Options::default(), &idle, &mut pacer);
        assert_eq!(result, [(target, Outcome::DeleteOff)]);
    });
}

#[test]
fn removal_off_restart() {
    let (lab, _, _) = claim_fixture();
    refused(&lab, &["prune", "--apply"]);
    lab.sb.config("[");
    refused(&lab, &["prune", "--apply"]);
}

#[test]
fn a_cli_dry_run_changes_nothing() {
    // Without `--apply`, the prune only reads: no lease or lock file, no
    // registry write, no event, and nothing in the worktree changes.
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.root.join("home");
    let before = (snapshot(&home), snapshot(&lab.worktrees[0]));
    let mut dry = prune_cli(&lab, "surplus", &[], &[]);
    assert_eq!(dry.wait(), Some(0), "{}", dry.stderr());
    assert!(prune_out(&lab).contains(REMOVAL_OFF));
    assert!(
        prune_out(&lab).contains("\"applied\": false"),
        "{}",
        prune_out(&lab)
    );
    let after = (snapshot(&home), snapshot(&lab.worktrees[0]));
    assert!(before.0 == after.0, "the dry run changed FERRIC_HOME");
    assert!(before.1 == after.1, "the dry run changed the worktree");
}

// The incremental sweep: only whole `incremental/` dirs, of a
// target that is idle or over the cap, never under a build. Synthetic
// targets only (the fake cargo makes `debug/incremental` and `debug/deps`).

/// The lab's config with the sweep's settings.
fn sweep_cfg(lab: &Lab, idle_hours: u64, cap_gib: u64) -> Config {
    let mut cfg = lab.cfg();
    cfg.prune.incremental_idle_hours = idle_hours;
    cfg.prune.incremental_cap_gib = cap_gib;
    // The opt-in, in this test's own config only (off by default).
    cfg.prune.incremental_delete = true;
    cfg
}

/// Applies a sweep plan the only way it runs: paced (large limits, no
/// real sleeps).
fn sweep_apply(lab: &Lab, cfg: &Config, plan: &prune::Plan) -> Outcome {
    let home = lab.sb.home();
    let limits = ferric::pace::Limits {
        batch_bytes: 1 << 40,
        pause: Duration::from_secs(120),
        day_bytes: 1 << 40,
    };
    let mut pacer = ferric::pace::Pacer::with_clock(&home, limits, ferric::events::now_ms, |_| {});
    let outcome = prune::apply_paced(&home, cfg, None, plan, &idle, &mut pacer);
    assert_trim_removal_released(&home, &plan.id, &outcome, "sweep_apply");
    outcome
}

fn assert_trim_removal_released(home: &ferric::home::Home, id: &str, outcome: &Outcome, op: &str) {
    // A child can hold a copy of the lock descriptor between fork and exec.
    const BOUND: Duration = Duration::from_secs(2);
    const STEP: Duration = Duration::from_millis(20);
    if outcome == &trim_busy() {
        return;
    }
    let deadline = std::time::Instant::now() + BOUND;
    loop {
        if let Some(lock) = ferric::lease::try_trim_removal(home, id).expect("probe trim lock") {
            lock.unlock().expect("unlock trim probe");
            return;
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "{op}: trim lock held at {BOUND:?}; target {id}; path {}; outcome {outcome:?}",
            home.leases_dir().join(format!("{id}.trim")).display()
        );
        std::thread::sleep(STEP.min(remaining));
    }
}

fn sweep_plan(lab: &Lab, cfg: &Config, target: &Path) -> prune::Plan {
    let options = Options {
        incremental: true,
        ..Options::default()
    };
    prune::plan(&lab.sb.home(), cfg, None, &options)
        .into_iter()
        .find(|p| p.target == target)
        .unwrap_or_else(|| panic!("no plan for {}", target.display()))
}

/// Puts some data in `t`'s incremental dir and next to it, in a cargo
/// profile dir (with cargo's `.fingerprint/` and `build/`).
fn fill(t: &Path) {
    fs::create_dir_all(t.join("debug/.fingerprint")).unwrap();
    fs::create_dir_all(t.join("debug/build")).unwrap();
    fs::create_dir_all(t.join("debug/incremental/w-1abc/s-x")).unwrap();
    fs::write(
        t.join("debug/incremental/w-1abc/s-x/dep-graph.bin"),
        vec![7u8; 64 << 10],
    )
    .unwrap();
    fs::write(t.join("debug/deps/libw-1abc.rlib"), b"rlib").unwrap();
    fs::create_dir_all(t.join("debug/incremental-old")).unwrap();
    fs::write(t.join("debug/incremental-old/keep"), b"keep").unwrap();
}

#[test]
fn the_sweep_selects_only_an_idle_or_over_cap_target() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    // Just built, and under the cap: nothing.
    let plan = sweep_plan(&lab, &sweep_cfg(&lab, 4, 20), &t);
    assert!(
        matches!(plan.action, Action::Nothing { .. }),
        "{:?}",
        plan.action
    );
    assert!(plan.why.is_none());
    // Idle (the limit is 0 h): its whole incremental dir, and nothing else.
    let plan = sweep_plan(&lab, &sweep_cfg(&lab, 0, 20), &t);
    assert_eq!(plan.action, Action::Trim);
    assert!(
        plan.why.as_deref().is_some_and(|w| w.starts_with("idle")),
        "{:?}",
        plan.why
    );
    let paths: Vec<_> = plan.items.iter().map(|i| i.path.clone()).collect();
    assert_eq!(paths, [t.join("debug/incremental/w-1abc")]);
    // Recently built but over the cap (0 GiB): selected for the cap.
    let plan = sweep_plan(&lab, &sweep_cfg(&lab, 1000, 0), &t);
    assert_eq!(plan.action, Action::Trim);
    assert!(
        plan.why.as_deref().is_some_and(|w| w.starts_with("cap")),
        "{:?}",
        plan.why
    );
}

#[test]
fn the_sweep_skips_a_target_a_build_holds() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    let cfg = sweep_cfg(&lab, 0, 20);
    let home = lab.sb.home();
    let plan = sweep_plan(&lab, &cfg, &t);
    // A build holds the target's lease: skipped, nothing deleted.
    let held = ferric::lease::shared(&home, &lab.id(&t), || {}).unwrap();
    let outcome = sweep_apply(&lab, &cfg, &plan);
    assert_eq!(outcome, Outcome::DeleteOff);
    assert!(
        t.join("debug/incremental/w-1abc/s-x/dep-graph.bin")
            .is_file()
    );
    held.unlock().unwrap();
    drop(held);
    fs::create_dir_all(home.kache_store()).unwrap();
    let kache = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(home.kache_store().join("target-use.lock"))
        .unwrap();
    kache.lock().unwrap();
    let outcome = sweep_apply(&lab, &cfg, &plan);
    assert_eq!(outcome, Outcome::DeleteOff);
    assert!(
        t.join("debug/incremental/w-1abc/s-x/dep-graph.bin")
            .is_file()
    );
    kache.unlock().unwrap();
    drop(kache);
    // A cargo holds a `.cargo-lock` in the target: skipped too.
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(t.join("debug/.cargo-lock"))
        .unwrap();
    lock.lock().unwrap();
    let plan = sweep_plan(&lab, &cfg, &t);
    let outcome = sweep_apply(&lab, &cfg, &plan);
    assert_eq!(outcome, Outcome::DeleteOff);
    assert!(
        t.join("debug/incremental/w-1abc/s-x/dep-graph.bin")
            .is_file()
    );
}

#[test]
fn a_busy_executable_is_tried_again_until_it_is_idle() {
    let mut calls = 0;
    let value = common::retry_busy(|| {
        calls += 1;
        if calls < 3 {
            Err(std::io::ErrorKind::ExecutableFileBusy.into())
        } else {
            Ok(7)
        }
    });
    assert_eq!((value, calls), (7, 3));
}

#[test]
fn running_executable_holder() {
    let Some(ready) = std::env::var_os("FERRIC_TEST_RUNNING_READY") else {
        return;
    };
    fs::write(ready, "ready").unwrap();
    std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink()).unwrap();
}

#[test]
fn the_sweep_never_follows_a_symlinked_incremental_dir() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let outside = lab.sb.root.join("outside");
    fs::create_dir_all(&outside).unwrap();
    fs::write(outside.join("precious"), b"keep").unwrap();
    fs::remove_dir_all(t.join("debug/incremental")).unwrap();
    std::os::unix::fs::symlink(&outside, t.join("debug/incremental")).unwrap();
    let plan = sweep_plan(&lab, &sweep_cfg(&lab, 0, 0), &t);
    assert!(
        plan.items.is_empty() && matches!(plan.action, Action::Nothing { .. }),
        "{:?} {:?}",
        plan.action,
        plan.items
    );
    assert!(outside.join("precious").is_file());
}

/// `config.toml` for the CLI and the shim: the lab's managed root and the
/// sweep's settings.
fn write_sweep_config(lab: &Lab, idle_hours: u64) {
    lab.sb.config(&format!(
        "managed_roots = [\"{}\"]\n[prune]\nincremental_idle_hours = {idle_hours}\nincremental_delete = true\n",
        lab.sb.root.join("wt").display()
    ));
}

#[test]
fn the_incremental_dry_run_deletes_nothing_and_says_why() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    write_sweep_config(&lab, 0);
    let out = lab
        .sb
        .command(common::FERRIC)
        .args(["prune", "--incremental", "--json"])
        .stdout(std::process::Stdio::piped())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let plan = report["plans"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["target"] == t.to_str().unwrap())
        .unwrap();
    assert!(
        plan["why"].as_str().is_some_and(|w| w.starts_with("idle")),
        "{plan}"
    );
    assert_eq!(report["applied"], false);
    assert!(
        t.join("debug/incremental/w-1abc/s-x/dep-graph.bin")
            .is_file()
    );
}

#[test]
fn the_worker_rejects_unmanaged_targets_before_walking_them() {
    let lab = lab(1);
    let build = lab
        .sb
        .command(lab.sb.home().shim_path())
        .arg("build")
        .current_dir(&lab.worktrees[0])
        .output()
        .unwrap();
    assert!(build.status.success(), "{build:?}");
    let worker = lab
        .sb
        .command(common::FERRIC)
        .arg("prune-sweep")
        .env("FERRIC_PRUNE_SWEEP", "1")
        .env(ferric::sweep::WORKER_ENV, "1")
        .env("FERRIC_TEST_FAULT", "prune-any-os,git-lookup-error")
        .output()
        .unwrap();
    assert!(worker.status.success(), "{worker:?}");
    let log = fs::read_to_string(lab.sb.home().events_path()).unwrap();
    assert!(log.contains("unmanaged (no-ownership-evidence)"), "{log}");
    assert!(!log.contains("injected lookup error"), "{log}");
}

// Bounded deletes (required after a
// 423 GiB delete broke macOS FSEvents): batches, a pause after each, and a
// cap per UTC day. Synthetic dirs only; the clock and the sleeps are the
// test's own, so no test waits for a real pause.

const DAY_MS: u64 = 86_400_000;

/// Sets the time of the link `path` itself (not its target).
fn age_link(path: &Path, days: u64) {
    use std::os::unix::ffi::OsStrExt as _;
    let when = (SystemTime::now() - Duration::from_secs(days * 86_400))
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap();
    let ts = libc::timespec {
        tv_sec: libc::time_t::try_from(when.as_secs()).unwrap(),
        tv_nsec: 0,
    };
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: a valid C string and two valid timespecs.
    let rc = unsafe {
        libc::utimensat(
            libc::AT_FDCWD,
            c.as_ptr(),
            [ts, ts].as_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    assert_eq!(rc, 0);
}

#[test]
fn the_tree_walks_never_follow_a_link() {
    use std::os::unix::fs::MetadataExt as _;
    let lab = lab(1);
    let base = lab.sb.root.join("walks");
    let real = base.join("real");
    fs::create_dir_all(real.join("sub")).unwrap();
    fs::write(real.join("a.bin"), vec![1u8; 8192]).unwrap();
    fs::write(real.join("sub/b.bin"), vec![2u8; 8192]).unwrap();
    // The tree is aged before any link exists. The outside tree is bigger
    // than any bound below, new, and holds a marker.
    age(&real, 30);
    let outside = base.join("outside");
    fs::create_dir_all(outside.join("deep")).unwrap();
    fs::write(outside.join("big.bin"), vec![3u8; 1 << 20]).unwrap();
    fs::write(outside.join("deep").join(ferric::target::MARKER), b"{}").unwrap();
    let steady = prune::walk_allocated(&real);
    let (_, steady_largest, _) = prune::walk_with_hook(&real, false, &mut |_| {}).unwrap();
    // A link to the outside tree and a link to a file, inside the tree,
    // aged themselves.
    let (dir_link, file_link) = (real.join("sub/link"), real.join("flink"));
    std::os::unix::fs::symlink(&outside, &dir_link).unwrap();
    std::os::unix::fs::symlink(outside.join("big.bin"), &file_link).unwrap();
    // Making a link changes its directory's time: age the whole tree again
    // (a link is aged itself, never what it points to; the outside tree
    // stays new).
    age(&real, 30);
    let own = |p: &Path| fs::symlink_metadata(p).unwrap().blocks() * 512;
    // The links count their own blocks and nothing of what they point at
    // (the outside tree is over 1 MiB; the allowed slack is 16 KiB).
    let linked = prune::walk_allocated(&real);
    assert!(
        linked <= steady + own(&dir_link) + own(&file_link) + (16 << 10),
        "{linked} vs {steady}"
    );
    assert_eq!(prune::walk_largest(&real).unwrap(), steady_largest);
    let newest = prune::walk_newest(&real).unwrap();
    assert!(
        newest < SystemTime::now() - Duration::from_secs(10 * 86_400),
        "a link's target was read"
    );
    assert!(!prune::walk_holds_marker(&real));
    // A path through a link, and a link as the path itself.
    std::os::unix::fs::symlink(&real, base.join("real-link")).unwrap();
    let through = base.join("real-link/sub");
    assert_eq!(prune::walk_allocated(&through), 0);
    assert!(prune::walk_largest(&through).is_err());
    assert!(prune::walk_newest(&through).is_none());
    assert!(prune::walk_holds_marker(&through));
    // A link as the path itself, to a tree bigger than the bound: its own
    // blocks, exactly.
    let out_link = base.join("outside-link");
    std::os::unix::fs::symlink(&outside, &out_link).unwrap();
    assert_eq!(prune::walk_allocated(&out_link), own(&out_link));
    assert!(!prune::walk_holds_marker(&out_link));
    // Control: the marker is found in a real tree.
    assert!(prune::walk_holds_marker(&outside));
    assert!(!prune::walk_holds_marker(&base.join("missing")));
    assert!(!prune::walk_holds_marker(&real.join("a.bin")));
}

#[test]
fn a_tree_walk_that_sees_a_change_is_strict_or_an_estimate() {
    let lab = lab(1);
    let base = lab.sb.root.join("tree-changes");
    let make = |name: &str| {
        let root = base.join(name);
        fs::create_dir_all(root.join("s-1")).unwrap();
        fs::create_dir_all(root.join("s-2")).unwrap();
        fs::write(root.join("s-1/a"), vec![1u8; 64 << 10]).unwrap();
        fs::write(root.join("s-2/b"), vec![2u8; 8 << 10]).unwrap();
        age(&root, 30);
        root
    };
    let swap = |root: &Path, done: &mut bool| {
        if !*done {
            *done = true;
            fs::create_dir(root.join("s-new")).unwrap();
            fs::write(root.join("s-new/n"), b"new").unwrap();
            fs::rename(
                root.join("s-1"),
                base.join(format!(
                    "aside-{}",
                    root.file_name().unwrap().to_string_lossy()
                )),
            )
            .unwrap();
            fs::rename(root.join("s-new"), root.join("s-1")).unwrap();
        }
    };
    let steady = make("steady");
    let (full, _, _) = prune::walk_with_hook(&steady, false, &mut |_| {}).unwrap();
    // Strict: a replaced dir fails the walk.
    let strict = make("strict");
    let mut done = false;
    let got = prune::walk_with_hook(&strict, false, &mut |stage| {
        if stage == "listed" {
            swap(&strict, &mut done);
        }
    });
    assert!(got.is_none(), "{got:?}");
    // An estimate: the replaced dir is skipped, never followed or counted:
    // exactly the retained entries' no-follow blocks.
    let lenient = make("lenient");
    let mut done = false;
    let (bytes, _, _) = prune::walk_with_hook(&lenient, true, &mut |stage| {
        if stage == "listed" {
            swap(&lenient, &mut done);
        }
    })
    .unwrap();
    let own =
        |p: &Path| std::os::unix::fs::MetadataExt::blocks(&fs::symlink_metadata(p).unwrap()) * 512;
    let retained = own(&lenient) + own(&lenient.join("s-2")) + own(&lenient.join("s-2/b"));
    assert_eq!(bytes, retained, "{bytes} vs {retained} (full {full})");
    // The age rule gets no timestamp when the walk fails (never aged):
    // a steady aged tree is aged, and one that is too deep is not.
    assert!(
        prune::walk_newest(&steady).unwrap() < SystemTime::now() - Duration::from_secs(10 * 86_400)
    );
    let mut deep = base.join("deep");
    for level in 0..130 {
        deep = deep.join(format!("d{level}"));
    }
    fs::create_dir_all(&deep).unwrap();
    fs::write(deep.join("leaf"), b"x").unwrap();
    fs::write(base.join("deep/keep.bin"), vec![5u8; 16 << 10]).unwrap();
    // A big file in the dir at level 127 (the first one the walk can't enter).
    let mut too_deep_dir = base.join("deep");
    for level in 0..128 {
        too_deep_dir = too_deep_dir.join(format!("d{level}"));
    }
    fs::write(too_deep_dir.join("big.bin"), vec![6u8; 256 << 10]).unwrap();
    age(&base.join("deep"), 30);
    let top = base.join("deep");
    // An estimate skips the subtree that is too deep, and still counts the
    // rest; a strict walk fails.
    assert!(prune::walk_with_hook(&top, false, &mut |_| {}).is_none());
    let (bytes, _, _) = prune::walk_with_hook(&top, true, &mut |_| {}).unwrap();
    // The file at the top still counts: only the deep subtree is skipped.
    let mut expected = own(&base.join("deep")) + own(&base.join("deep/keep.bin"));
    let mut level_dir = base.join("deep");
    for level in 0..127 {
        level_dir = level_dir.join(format!("d{level}"));
        expected += own(&level_dir);
    }
    assert_eq!(
        bytes, expected,
        "the too-deep subtree was counted or the rest was not"
    );
    let (failed_path, reason) = prune::walk_largest(&top).unwrap_err();
    assert!(reason.contains("deeper than 128"), "{reason}");
    assert!(
        failed_path.starts_with(&top) && failed_path != top,
        "{failed_path:?}"
    );
    assert!(prune::walk_newest(&top).is_none());
}

#[test]
fn a_failed_estimate_drops_the_subtree_that_changed() {
    let lab = lab(1);
    let base = lab.sb.root.join("estimate-drop");
    let make = |name: &str| {
        let root = base.join(name);
        fs::create_dir_all(root.join("only")).unwrap();
        fs::write(root.join("small"), vec![1u8; 4 << 10]).unwrap();
        fs::write(root.join("only/big"), vec![2u8; 256 << 10]).unwrap();
        root
    };
    let steady = make("steady");
    let (full, _, _) = prune::walk_with_hook(&steady, true, &mut |_| {}).unwrap();
    assert!(full >= 256 << 10);
    // The only child dir is replaced after its own listing: its final check
    // fails, and its bytes are not counted.
    let root = make("swapped");
    let mut listings = 0;
    let (bytes, _, _) = prune::walk_with_hook(&root, true, &mut |stage| {
        if stage == "listed" {
            listings += 1;
            if listings == 2 {
                fs::create_dir(root.join("only-new")).unwrap();
                fs::rename(root.join("only"), base.join("aside-only")).unwrap();
                fs::rename(root.join("only-new"), root.join("only")).unwrap();
            }
        }
    })
    .unwrap();
    assert!(bytes < 128 << 10, "{bytes} counted a dir that was replaced");
    // The root itself replaced after its listing: no estimate at all.
    let top = make("top");
    let mut done = false;
    let got = prune::walk_with_hook(&top, true, &mut |stage| {
        if stage == "listed" && !done {
            done = true;
            fs::create_dir(base.join("top-new")).unwrap();
            fs::rename(&top, base.join("aside-top")).unwrap();
            fs::rename(base.join("top-new"), &top).unwrap();
        }
    });
    assert!(got.is_none(), "{got:?}");
}

#[test]
fn a_marker_walk_holds_a_marker_for_every_change_during_the_scan() {
    let lab = lab(1);
    let base = lab.sb.root.join("marker-changes");
    let make = |name: &str| {
        let root = base.join(name);
        fs::create_dir_all(root.join("a/inner")).unwrap();
        fs::write(root.join("a/inner/f"), b"x").unwrap();
        fs::write(root.join("top"), b"x").unwrap();
        root
    };
    // Steady: no marker, and the walk says so.
    let steady = make("steady");
    assert!(!prune::walk_holds_marker(&steady));
    // A child dir is swapped for one that holds a marker after the walk of
    // the child returned (the old, marker-free descriptor was scanned).
    let swapped = make("swapped");
    let mut done = false;
    let held = prune::walk_holds_marker_with(&swapped, None, &mut |stage| {
        if stage == "after-child:a" && !done {
            done = true;
            fs::create_dir_all(swapped.join("a-new")).unwrap();
            fs::write(swapped.join("a-new").join(ferric::target::MARKER), b"{}").unwrap();
            fs::rename(swapped.join("a"), base.join("aside-a")).unwrap();
            fs::rename(swapped.join("a-new"), swapped.join("a")).unwrap();
        }
    });
    assert!(held, "a swap after the child's scan passed");
    // A listed entry vanishes before its stat.
    let vanished = make("vanished");
    let mut done = false;
    let held = prune::walk_holds_marker_with(&vanished, None, &mut |stage| {
        if stage == "listed" && !done {
            done = true;
            fs::remove_file(vanished.join("top")).unwrap();
        }
    });
    assert!(held, "a vanished entry passed as no marker");
    // A listed entry is replaced by another one (another inode).
    let replaced = make("replaced");
    let mut done = false;
    let held = prune::walk_holds_marker_with(&replaced, None, &mut |stage| {
        if stage == "listed" && !done {
            done = true;
            fs::write(replaced.join("top-new"), b"y").unwrap();
            fs::rename(replaced.join("top"), base.join("aside-top")).unwrap();
            fs::rename(replaced.join("top-new"), replaced.join("top")).unwrap();
        }
    });
    assert!(held, "a replaced entry passed");
    // The scan root is replaced after the scan.
    let root = make("root");
    let mut done = false;
    let held = prune::walk_holds_marker_with(&root, None, &mut |stage| {
        if stage == "after-root" && !done {
            done = true;
            fs::create_dir(base.join("root-new")).unwrap();
            fs::write(base.join("root-new").join(ferric::target::MARKER), b"{}").unwrap();
            fs::rename(&root, base.join("aside-root")).unwrap();
            fs::rename(base.join("root-new"), &root).unwrap();
        }
    });
    assert!(held, "a root swapped after the scan passed");
}

#[test]
fn a_candidate_moved_into_a_replacement_parent_is_not_missing_and_not_counted() {
    let lab = lab(1);
    let base = lab.sb.root.join("parent-swap");
    let make = |name: &str| {
        let parent = base.join(name);
        fs::create_dir_all(parent.join("cand")).unwrap();
        fs::write(parent.join("cand/f"), vec![1u8; 64 << 10]).unwrap();
        parent
    };
    // The marker walk: a marked candidate moves into a replacement parent
    // before the lookup. The old parent descriptor says "missing".
    let parent = make("marker");
    fs::write(parent.join("cand").join(ferric::target::MARKER), b"{}").unwrap();
    let cand = parent.join("cand");
    let mut done = false;
    let held = prune::walk_holds_marker_with(&cand, None, &mut |stage| {
        if stage == "before-lookup" && !done {
            done = true;
            fs::rename(&parent, base.join("aside-marker")).unwrap();
            fs::create_dir(&parent).unwrap();
            fs::rename(base.join("aside-marker/cand"), &cand).unwrap();
        }
    });
    assert!(
        held,
        "a candidate moved into a replacement parent passed as missing"
    );
    // Control: a candidate that is really missing, with a steady parent.
    assert!(!prune::walk_holds_marker(&base.join("marker/absent")));
    // The estimate: the parent is replaced after the scan; the bytes of the
    // detached tree are discarded.
    let parent = make("estimate");
    let cand = parent.join("cand");
    let mut done = false;
    let got = prune::walk_with_hook(&cand, true, &mut |stage| {
        if stage == "after-scan" && !done {
            done = true;
            fs::rename(&parent, base.join("aside-estimate")).unwrap();
            fs::create_dir_all(parent.join("cand")).unwrap();
        }
    });
    assert!(
        got.is_none(),
        "{got:?}: the bytes of a detached tree were kept"
    );
    // A strict walk too.
    let parent = make("strict");
    let cand = parent.join("cand");
    let mut done = false;
    let got = prune::walk_with_hook(&cand, false, &mut |stage| {
        if stage == "after-scan" && !done {
            done = true;
            fs::rename(&parent, base.join("aside-strict")).unwrap();
            fs::create_dir_all(parent.join("cand")).unwrap();
        }
    });
    assert!(got.is_none(), "{got:?}");
}

#[test]
fn the_cap_is_checked_again_on_the_candidates_that_passed_both_walks() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    // Recently built, a cap of 1 GiB: the real data is far under it.
    let section = "incremental_idle_hours = 100000\nincremental_cap_gib = 1";
    let plain = plan_with_config(&lab, &t, "none", section);
    assert!(
        plain["action"]
            .to_string()
            .contains("under the incremental cap"),
        "{plain}"
    );
    // The planner's own measure says 2 GiB more (as a swapped candidate would
    // make it): the walk that agreed with the candidate says what it is, and
    // the cap decides on that.
    let plan = plan_with_config(&lab, &t, "main-bytes-inflate", section);
    assert!(
        plan["items"].as_array().is_some_and(Vec::is_empty),
        "{plan}"
    );
    assert!(
        plan["action"]
            .to_string()
            .contains("under the incremental cap"),
        "{plan}"
    );
}

#[test]
fn the_oversize_veto_uses_the_walk_that_agreed_with_the_candidate() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    let section = "incremental_idle_hours = 0\nincremental_batch_gib = 1";
    let plain = plan_with_config(&lab, &t, "none", section);
    assert_eq!(plain["items"].as_array().map(Vec::len), Some(1), "{plain}");
    // The descriptor walk measured a file larger than a batch where the
    // planner's own measure saw none: the target is left, before a rename.
    let plan = plan_with_config(&lab, &t, "sweep-walk-largest", section);
    assert!(
        plan["items"].as_array().is_some_and(Vec::is_empty),
        "{plan}"
    );
    assert!(
        plan["action"].to_string().contains("larger than a batch"),
        "{plan}"
    );
}

#[test]
fn a_file_larger_than_the_pacers_batch_stops_the_item_before_the_rename() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    let home = lab.sb.home();
    let cfg = sweep_cfg(&lab, 0, 20);
    let plan = sweep_plan(&lab, &cfg, &t);
    assert_eq!(plan.action, Action::Trim);
    // A pacer whose batch is smaller than the candidate's 64 KiB file.
    let limits = ferric::pace::Limits {
        batch_bytes: 4096,
        pause: Duration::from_secs(120),
        day_bytes: 1 << 40,
    };
    let mut pacer = ferric::pace::Pacer::with_clock(&home, limits, || 1_000 * DAY_MS, |_| {});
    let outcome = prune::apply_paced(&home, &cfg, None, &plan, &idle, &mut pacer);
    let cand = t.join("debug/incremental/w-1abc");
    assert!(
        cand.join("s-x/dep-graph.bin").is_file(),
        "{outcome:?}: the candidate was renamed or deleted"
    );
    let asides: Vec<_> = fs::read_dir(t.join("debug/incremental"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains("ferric-trim"))
        .collect();
    assert!(asides.is_empty(), "{outcome:?}: an aside was made");
    assert_eq!(outcome, Outcome::DeleteOff);
}

#[test]
fn one_candidate_that_fails_the_locked_check_leaves_the_whole_sweep() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    // Two candidates: one small, one with a file over the pacer's batch below.
    fs::remove_dir_all(t.join("debug/incremental/w-1abc")).unwrap();
    let (small, big) = (
        t.join("debug/incremental/w-a"),
        t.join("debug/incremental/w-b"),
    );
    fs::create_dir_all(small.join("s")).unwrap();
    fs::write(small.join("s/f"), vec![1u8; 1024]).unwrap();
    fs::create_dir_all(big.join("s")).unwrap();
    fs::write(big.join("s/f"), vec![2u8; 64 << 10]).unwrap();
    let home = lab.sb.home();
    let cfg = sweep_cfg(&lab, 0, 20);
    let plan = sweep_plan(&lab, &cfg, &t);
    assert_eq!(plan.items.len(), 2, "{:?}", plan.items);
    let limits = ferric::pace::Limits {
        batch_bytes: 8192,
        pause: Duration::from_secs(120),
        day_bytes: 1 << 40,
    };
    let mut pacer = ferric::pace::Pacer::with_clock(&home, limits, || 1_000 * DAY_MS, |_| {});
    let outcome = prune::apply_paced(&home, &cfg, None, &plan, &idle, &mut pacer);
    assert_eq!(outcome, Outcome::DeleteOff);
    // Both stay where they were, with no aside, and no record was written.
    assert!(small.join("s/f").is_file() && big.join("s/f").is_file());
    let asides = fs::read_dir(t.join("debug/incremental"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains("ferric-trim"))
        .count();
    assert_eq!(asides, 0);
    let entry = ferric::target::entry(&home, &lab.id(&t)).unwrap();
    assert!(entry.pending.is_none(), "{:?}", entry.pending);
}

#[test]
fn the_first_largest_file_walk_must_have_seen_the_candidate() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    let plain = plan_with_fault(&lab, &t, "none");
    assert_eq!(plain["items"].as_array().map(Vec::len), Some(1), "{plain}");
    // The first largest-file walk reports another identity than the item's.
    let plan = plan_with_fault(&lab, &t, "largest-ids-swap");
    assert!(
        plan["items"].as_array().is_some_and(Vec::is_empty),
        "{plan}"
    );
    assert!(
        plan["action"]
            .to_string()
            .contains("the walk saw another entry than the candidate"),
        "{plan}"
    );
}

#[test]
fn a_size_only_change_and_a_non_dir_root_that_changes_fail_a_strict_walk() {
    let lab = lab(1);
    let base = lab.sb.root.join("size-only");
    fs::create_dir_all(&base).unwrap();
    // A file rewritten with another length in the same allocation, its time
    // put back: only the logical size tells.
    let rewrite = |path: &Path| {
        let before = fs::metadata(path).unwrap().modified().unwrap();
        fs::write(path, vec![7u8; 1001]).unwrap();
        fs::File::open(path).unwrap().set_modified(before).unwrap();
    };
    for lenient in [false, true] {
        let root = base.join(format!("dir-{lenient}"));
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a"), vec![1u8; 1000]).unwrap();
        age(&root, 30);
        let mut done = false;
        let got = prune::walk_with_hook(&root, lenient, &mut |stage| {
            if stage == "file:a" && !done {
                done = true;
                rewrite(&root.join("a"));
            }
        });
        assert_eq!(got.is_none(), !lenient, "dir, lenient {lenient}: {got:?}");
        // A root that is a file, read once and changed after.
        let file = base.join(format!("file-{lenient}"));
        fs::write(&file, vec![1u8; 1000]).unwrap();
        age(&file, 30);
        let mut done = false;
        let got = prune::walk_with_hook(&file, lenient, &mut |stage| {
            if stage == "root-file" && !done {
                done = true;
                rewrite(&file);
            }
        });
        assert_eq!(got.is_none(), !lenient, "file, lenient {lenient}: {got:?}");
    }
}

#[test]
fn a_strict_walk_that_reads_too_many_entries_fails_closed() {
    let lab = lab(1);
    let root = lab.sb.root.join("many");
    fs::create_dir_all(&root).unwrap();
    for n in 0..20 {
        fs::write(root.join(format!("f{n}")), b"x").unwrap();
    }
    assert!(prune::walk_with_entry_limit(&root, 100).is_some());
    assert!(prune::walk_with_entry_limit(&root, 10).is_none());
}

#[test]
fn a_marker_in_an_ancestor_dir_is_found_through_descriptors_and_fails_closed() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    // A marker in the profile dir, an ancestor of the candidate: the plan
    // (a dry run too) leaves the target alone.
    fs::write(t.join("debug").join(ferric::target::MARKER), b"{}").unwrap();
    let plan = plan_with_fault(&lab, &t, "none");
    assert!(
        plan["items"].as_array().is_some_and(Vec::is_empty),
        "{plan}"
    );
    assert!(
        plan["action"].to_string().contains("left alone: ")
            && plan["action"].to_string().contains("marker"),
        "{plan}"
    );
}

#[test]
fn a_listing_stops_at_the_limit_and_does_not_read_the_whole_dir() {
    let lab = lab(1);
    let dir = lab.sb.root.join("big-listing");
    fs::create_dir_all(&dir).unwrap();
    for n in 0..200 {
        fs::write(dir.join(format!("f{n}")), b"x").unwrap();
    }
    let open = ferric::fsat::Dir::open(&dir).unwrap();
    // Reading stops at limit + 1: it read 11 of the 200, never all of them.
    let (names, over) = open.entries_limited(10).unwrap();
    assert!(over);
    assert_eq!(names.len(), 11);
    let (names, over) = open.entries_limited(200).unwrap();
    assert!(!over);
    assert_eq!(names.len(), 200);
    // The strict walk and the marker walk stop the same way, and the count is
    // for the whole target (across dirs), not per dir.
    let tree = lab.sb.root.join("two-dirs");
    for sub in ["a", "b"] {
        fs::create_dir_all(tree.join(sub)).unwrap();
        for n in 0..8 {
            fs::write(tree.join(sub).join(format!("f{n}")), b"x").unwrap();
        }
    }
    assert!(prune::walk_with_entry_limit(&tree, 100).is_some());
    // 2 dirs + 16 files = 18 entries: past 12 in total, though no dir holds
    // more than 8.
    assert!(prune::walk_with_entry_limit(&tree, 12).is_none());
    assert!(prune::walk_marker_walk_over_limit(&tree, 12));
    assert!(!prune::walk_marker_walk_over_limit(&tree, 100));
}

#[test]
fn an_ancestor_is_listed_once_per_apply_and_fails_closed() {
    let lab = lab(1);
    let t = lab.sb.root.join("anc-target");
    let make = |rel: &str| {
        let p = t.join(rel);
        fs::create_dir_all(&p).unwrap();
        p
    };
    let cand = make("p/incremental/c1");
    // Steady: no marker between the target and the candidate.
    assert!(!prune::walk_marker_between(&t, &cand));
    // A path that is the target itself, not below it, with `..`, with `.`.
    assert!(prune::walk_marker_between(&t, &t));
    assert!(prune::walk_marker_between(
        &t,
        &lab.sb.root.join("elsewhere/x")
    ));
    assert!(prune::walk_marker_between(
        &t,
        &t.join("p/../p/incremental/c1")
    ));
    assert!(prune::walk_marker_between(
        &t,
        &t.join("./p/incremental/c1")
    ));
    // An ancestor that can't be listed.
    {
        use std::os::unix::fs::PermissionsExt as _;
        let closed = t.join("p/incremental");
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o300)).unwrap();
        let held = prune::walk_marker_between(&t, &cand);
        fs::set_permissions(&closed, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(held, "an unlistable ancestor passed as clean");
    }
    // A symlinked ancestor, whose target has NO marker (a path-based lookup
    // finds none there, and passes).
    let real = make("real/incremental");
    fs::create_dir_all(real.join("c2")).unwrap();
    std::os::unix::fs::symlink(t.join("real"), t.join("linked")).unwrap();
    assert!(prune::walk_marker_between(
        &t,
        &t.join("linked/incremental/c2")
    ));
    // A marker in an ancestor, also in another letter case.
    fs::write(t.join("p").join(ferric::target::MARKER), b"{}").unwrap();
    assert!(prune::walk_marker_between(&t, &cand));
    fs::remove_file(t.join("p").join(ferric::target::MARKER)).unwrap();
    fs::write(t.join("p/.FERRIC-TARGET.JSON"), b"{}").unwrap();
    assert!(prune::walk_marker_between(&t, &cand));
    // An ancestor swapped during its read.
    fs::remove_file(t.join("p/.FERRIC-TARGET.JSON")).unwrap();
    assert!(prune::walk_marker_between_listings(&t, &cand) <= 2);
}

/// A sweep target with `n` candidates in each of the given profile dirs.
fn pass_target(t: &Path, profiles: &[&str], n: usize) -> Vec<PathBuf> {
    fill(t);
    fs::remove_dir_all(t.join("debug/incremental/w-1abc")).unwrap();
    let mut all = Vec::new();
    for profile in profiles {
        let base = t.join(profile);
        fs::create_dir_all(base.join(".fingerprint")).unwrap();
        fs::create_dir_all(base.join("build")).unwrap();
        for i in 0..n {
            let dir = base.join(format!("incremental/w-{i}abc"));
            fs::create_dir_all(dir.join("s")).unwrap();
            fs::write(dir.join("s/f"), vec![1u8; 4096]).unwrap();
            all.push(dir);
        }
    }
    all
}

/// The pending record of the target's registry entry.
fn pending_of(lab: &Lab, t: &Path) -> Option<ferric::target::Pending> {
    ferric::target::entry(&lab.sb.home(), &lab.id(t))
        .unwrap()
        .pending
}

#[test]
fn a_failed_record_write_is_read_back_as_absent_unreadable_old_or_new() {
    use ferric::target::Observed;
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let id = lab.id(&t);
    let home = lab.sb.home();
    let old = ferric::target::entry(&home, &id).unwrap();
    let mut new = old.clone();
    new.state = "trimming".to_owned();
    let mut other = old.clone();
    other.state = "deleting".to_owned();
    let path = home.targets_dir().join(format!("{id}.json"));
    let bytes = |e: &ferric::target::Entry| serde_json::to_vec(e).unwrap();
    // Old: the registry still holds the old entry (the write did not land).
    assert_eq!(
        ferric::target::observe_for_tests(&path, &old, &new),
        Observed::Old
    );
    // New: the new entry is on disk (the write landed, only its sync failed).
    write_entry(&home, &id, &bytes(&new));
    assert_eq!(
        ferric::target::observe_for_tests(&path, &old, &new),
        Observed::New
    );
    // Neither: an entry that is not the old one and not the new one.
    write_entry(&home, &id, &bytes(&other));
    assert!(matches!(
        ferric::target::observe_for_tests(&path, &old, &new),
        Observed::Unreadable(why) if why.contains("neither")
    ));
    // Unreadable: a damaged file.
    write_entry(&home, &id, b"{ not json");
    assert!(matches!(
        ferric::target::observe_for_tests(&path, &old, &new),
        Observed::Unreadable(why) if why.contains("decoded")
    ));
    // Absent: no entry file.
    assert!(ferric::target::forget(&home, &t).unwrap());
    assert_eq!(
        ferric::target::observe_for_tests(&path, &old, &new),
        Observed::Absent
    );
}

#[test]
fn a_held_record_decodes_as_sweeping_in_an_older_ferric_and_stays_through_a_build() {
    #[derive(Debug, serde::Deserialize)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    #[allow(
        dead_code,
        reason = "a copy of the record kinds that an older ferric knows"
    )]
    enum OldPending {
        Deleting { aside: PathBuf },
        Trimming { items: Vec<(PathBuf, PathBuf)> },
        Sweeping { items: Vec<(PathBuf, PathBuf)> },
        Conflict { aside: PathBuf },
    }
    let held = ferric::target::Pending::Sweeping {
        items: vec![(PathBuf::from("/t/a"), PathBuf::from("/t/.a.ferric-trim-1"))],
        ids: vec![Some((1, 2))],
        held: Some("a marker is inside the renamed copy".to_owned()),
        causes: vec!["name_taken".to_owned()],
    };
    let json = serde_json::to_string(&held).unwrap();
    assert!(json.contains("\"held\""), "{json}");
    // The older ferric reads it as an ordinary `sweeping` record: the unknown
    // field is ignored, the items are the same.
    match serde_json::from_str::<OldPending>(&json).unwrap() {
        OldPending::Sweeping { items } => {
            assert_eq!(
                items,
                vec![(PathBuf::from("/t/a"), PathBuf::from("/t/.a.ferric-trim-1"))]
            );
        }
        other => panic!("an older ferric reads {other:?}"),
    }
    // A record without the field (written by an older ferric) still decodes.
    let plain = r#"{"kind":"sweeping","items":[["/t/a","/t/.a.ferric-trim-1"]],"ids":[null]}"#;
    assert!(matches!(
        serde_json::from_str::<ferric::target::Pending>(plain).unwrap(),
        ferric::target::Pending::Sweeping { held: None, .. }
    ));
    // `record()` after a build carries the pending record over.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let id = lab.id(&t);
    let mut entry = ferric::target::entry(&lab.sb.home(), &id).unwrap();
    entry.pending = Some(held.clone());
    // Through the registry directory's descriptor, as the shared-state rule says.
    write_entry(&lab.sb.home(), &id, &serde_json::to_vec(&entry).unwrap());
    lab.build(0);
    let after = ferric::target::entry(&lab.sb.home(), &id).unwrap();
    assert_eq!(
        after.pending,
        Some(held),
        "the build dropped the held record"
    );
}

#[test]
fn the_cargo_lock_scan_fails_closed_on_a_dir_it_cannot_list() {
    use std::os::unix::fs::PermissionsExt as _;
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    // Searchable but not listable (mode 311): a lock path under it still
    // resolves (nothing found), so only the listing's own error stops the
    // scan. A scan that took that error for an empty dir would say "no lock".
    let closed = t.join("closed-dir");
    fs::create_dir_all(closed.join("sub")).unwrap();
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o311)).unwrap();
    let direct = prune::walk_cargo_lock_held(&t, 0);
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(direct.is_err(), "{direct:?}");
    refused(&lab, &["prune", "--incremental", "--apply"]);
    for dir in &all {
        assert!(dir.join("s/f").is_file());
    }
    // The scan counts against the budget too.
    let steady = lab.sb.root.join("scan-budget");
    fs::create_dir_all(steady.join("a/b")).unwrap();
    for n in 0..10 {
        fs::write(steady.join(format!("f{n}")), b"x").unwrap();
    }
    assert!(prune::walk_cargo_lock_held(&steady, 0).is_ok());
    assert!(prune::walk_cargo_lock_held(&steady, 5).is_err());
}

#[test]
fn the_budget_stays_exhausted_and_charges_the_name_checks() {
    let lab = lab(1);
    let base = lab.sb.root.join("sticky");
    let big = base.join("big");
    let empty = base.join("empty");
    fs::create_dir_all(&big).unwrap();
    fs::create_dir_all(&empty).unwrap();
    for n in 0..6 {
        fs::write(big.join(format!("f{n}")), b"x").unwrap();
    }
    // A listing over the limit fails, and so does every later one (an empty
    // dir too).
    assert_eq!(prune::walk_work_sticky(&big, &empty, 3), (true, true));
    assert_eq!(prune::walk_work_sticky(&big, &empty, 100), (false, false));
    // The name checks of the allowlist are charged: a path whose dirs hold
    // more entries than the limit is not allowed.
    let t = lab.sb.root.join("names-target");
    let profile = t.join("debug");
    for sub in [".fingerprint", "build", "incremental/w-1abc"] {
        fs::create_dir_all(profile.join(sub)).unwrap();
    }
    let cand = profile.join("incremental/w-1abc");
    assert!(prune::walk_sweep_allowed_charged(&t, &cand, 0));
    assert!(!prune::walk_sweep_allowed_charged(&t, &cand, 2));
}

#[test]
fn a_whole_target_delete_leaves_a_target_whose_lock_scan_is_over_the_limit() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let old = ferric::target::ids(&t).unwrap();
    let id = lab.id(&t);
    let generation = ferric::target::entry(&lab.sb.home(), &id)
        .unwrap()
        .generation;
    // More entries under T than the limit: the scan stops at the limit and
    // the target is left before it is renamed aside.
    for n in 0..20 {
        fs::write(t.join(format!("debug/f{n}")), b"x").unwrap();
    }
    assert!(prune::walk_cargo_lock_held(&t, 5).is_err());
    refused(&lab, &["prune", "--apply"]);
    assert_eq!(ferric::target::ids(&t), Some(old));
    let entry = ferric::target::entry(&lab.sb.home(), &id).unwrap();
    assert_eq!(entry.generation, generation);
    assert!(entry.pending.is_none());
}

#[test]
fn cargo_lock_holder() {
    let Some(path) = std::env::var_os("FERRIC_TEST_CARGO_LOCK_PATH") else {
        return;
    };
    let ready = std::env::var_os("FERRIC_TEST_CARGO_LOCK_READY").unwrap();
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    match file.try_lock() {
        Ok(()) => {
            fs::write(ready, "held").unwrap();
            std::io::copy(&mut std::io::stdin().lock(), &mut std::io::sink()).unwrap();
        }
        Err(fs::TryLockError::WouldBlock) => fs::write(ready, "busy").unwrap(),
        Err(error) => panic!("cannot lock: {error}"),
    }
}

#[test]
fn a_target_with_too_many_cargo_locks_is_not_renamed() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let candidate = pass_target(&target, &["debug"], 1).remove(0);
    for index in 0..257 {
        let profile = target.join(format!("profile-{index}"));
        fs::create_dir(&profile).unwrap();
        fs::write(profile.join(".cargo-lock"), []).unwrap();
    }
    assert!(prune::walk_cargo_lock_held(&target, 0).is_err());
    refused(&lab, &["prune", "--apply"]);
    assert!(candidate.join("s/f").is_file());
}

#[test]
fn the_allowlist_cache_keeps_only_the_names_the_checks_look_for() {
    let lab = lab(1);
    let t = lab.sb.root.join("cache-target");
    let profile = t.join("debug");
    for sub in [".fingerprint", "build", "incremental/w-1abc"] {
        fs::create_dir_all(profile.join(sub)).unwrap();
    }
    // A wide incremental dir and a wide profile: 300 unrelated names each.
    for n in 0..300 {
        fs::write(profile.join(format!("incremental/other-{n}")), b"x").unwrap();
        fs::write(profile.join(format!("noise-{n}")), b"x").unwrap();
    }
    let cand = profile.join("incremental/w-1abc");
    let (allowed, kept) = prune::walk_sweep_allowed_kept(&t, std::slice::from_ref(&cand), 0);
    assert!(allowed);
    // debug, incremental, w-1abc, .fingerprint, build: at most those.
    assert!(kept <= 8, "the cache kept {kept} names");
    // The listings were still charged once each (about 600 entries).
    assert!(!prune::walk_sweep_allowed_charged(&t, &cand, 100));
}

#[test]
fn a_name_that_only_another_dir_looks_for_is_not_kept() {
    let lab = lab(1);
    let t = lab.sb.root.join("cache-two-profiles");
    let mut cands = Vec::new();
    for (profile, entry) in [("debug", "w-1abc"), ("release", "w-2abc")] {
        for sub in [".fingerprint", "build"] {
            fs::create_dir_all(t.join(profile).join(sub)).unwrap();
        }
        let dir = t.join(profile).join("incremental").join(entry);
        fs::create_dir_all(&dir).unwrap();
        cands.push(dir);
    }
    // Names that a check looks for, but only in OTHER dirs, sit in
    // debug/incremental and in debug.
    for name in [
        "w-2abc",
        "release",
        "debug",
        "build",
        ".fingerprint",
        "incremental",
    ] {
        fs::write(t.join("debug/incremental").join(name), b"x").unwrap();
    }
    for name in ["w-1abc", "release", "w-2abc"] {
        fs::write(t.join("debug").join(name), b"x").unwrap();
    }
    let (allowed, kept) = prune::walk_sweep_allowed_kept(&t, &cands, 0);
    assert!(allowed);
    // t: debug, release. Each profile: incremental, .fingerprint, build.
    // Each incremental dir: its own candidate. 2 + 3 + 3 + 1 + 1.
    assert_eq!(
        kept, 10,
        "the cache kept names that no check in that dir needs"
    );
}

#[test]
fn the_lock_scan_streams_a_wide_dir_within_the_limit() {
    let lab = lab(1);
    let wide = lab.sb.root.join("wide-scan");
    fs::create_dir_all(wide.join("a")).unwrap();
    for n in 0..300 {
        fs::write(wide.join(format!("f{n}")), b"x").unwrap();
    }
    // 301 entries at the top level, 0 below: the limit counts every entry as
    // it is read, and the scan stops at it (no whole-dir list first).
    assert!(prune::walk_cargo_lock_held(&wide, 301).is_ok());
    assert!(prune::walk_cargo_lock_held(&wide, 300).is_err());
}

#[test]
fn a_strict_walk_fails_on_a_change_it_sees_and_an_estimate_does_not() {
    let lab = lab(1);
    let base = lab.sb.root.join("strict-changes");
    let make = |name: &str| {
        let root = base.join(name);
        fs::create_dir_all(root.join("d")).unwrap();
        fs::write(root.join("a"), vec![1u8; 8 << 10]).unwrap();
        fs::write(root.join("d/b"), vec![2u8; 8 << 10]).unwrap();
        age(&root, 30);
        root
    };
    // A file written after its read: size and time change.
    for lenient in [false, true] {
        let root = make(&format!("file-{lenient}"));
        let mut done = false;
        let got = prune::walk_with_hook(&root, lenient, &mut |stage| {
            if stage == "file:a" && !done {
                done = true;
                fs::write(root.join("a"), vec![9u8; 16 << 10]).unwrap();
            }
        });
        assert_eq!(got.is_none(), !lenient, "file, lenient {lenient}: {got:?}");
    }
    // An entry added to a dir after its entries were walked.
    for lenient in [false, true] {
        let root = make(&format!("added-{lenient}"));
        let mut done = false;
        let got = prune::walk_with_hook(&root, lenient, &mut |stage| {
            if stage == "scanned" && !done {
                done = true;
                fs::write(root.join("late"), b"z").unwrap();
            }
        });
        assert_eq!(got.is_none(), !lenient, "added, lenient {lenient}: {got:?}");
    }
}

#[test]
fn a_marker_lookup_expects_the_planned_candidate_and_sees_a_late_marker() {
    let lab = lab(1);
    let base = lab.sb.root.join("marker-expect");
    let make = |name: &str| {
        let cand = base.join(name).join("cand");
        fs::create_dir_all(cand.join("sub")).unwrap();
        fs::write(cand.join("sub/f"), b"x").unwrap();
        cand
    };
    let ids = |p: &Path| ferric::target::ids(p);
    // Steady: no marker; the planned identity matches.
    let steady = make("steady");
    assert!(!prune::walk_holds_marker_with(
        &steady,
        ids(&steady),
        &mut |_| {}
    ));
    // An expected candidate that is missing at the lookup, and moves back
    // into the same parent after it, is not "none".
    let back = make("back");
    let planned = ids(&back);
    let mut moved = false;
    let held = prune::walk_holds_marker_with(&back, planned, &mut |stage| {
        if stage == "before-lookup" && !moved {
            moved = true;
            fs::rename(&back, back.with_file_name("away")).unwrap();
        } else if stage == "after-lookup" {
            fs::rename(back.with_file_name("away"), &back).unwrap();
        }
    });
    assert!(held, "a missing expected candidate passed");
    // Another entry at the candidate's name than the planned one.
    let other = make("other");
    assert!(prune::walk_holds_marker_with(
        &other,
        Some((1, 1)),
        &mut |_| {}
    ));
    // A marker added to a dir after the dir was listed (the dir's time
    // changes): the root, and a child.
    for (name, at) in [("late-root", 1), ("late-child", 2)] {
        let cand = make(name);
        let mut listings = 0;
        let held = prune::walk_holds_marker_with(&cand, ids(&cand), &mut |stage| {
            if stage == "listed" {
                listings += 1;
                if listings == at {
                    let dir = if at == 1 {
                        cand.clone()
                    } else {
                        cand.join("sub")
                    };
                    fs::write(dir.join(ferric::target::MARKER), b"{}").unwrap();
                }
            }
        });
        assert!(held, "{name}: a marker added after the listing passed");
    }
    // The marker's name, as the reader finds it on a case-insensitive volume.
    let upper = make("upper");
    fs::write(upper.join("sub/.FERRIC-TARGET.JSON"), b"{}").unwrap();
    assert!(prune::walk_holds_marker(&upper));
}

#[test]
fn a_marker_walk_fails_closed_on_an_unreadable_dir() {
    use std::os::unix::fs::PermissionsExt as _;
    let lab = lab(1);
    let base = lab.sb.root.join("marker-walk");
    let closed = base.join("a/closed");
    fs::create_dir_all(&closed).unwrap();
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
    let held = prune::walk_holds_marker(&base.join("a"));
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(held, "an unreadable dir was taken for one without a marker");
    assert!(!prune::walk_holds_marker(&base.join("a")));
}

#[test]
fn a_file_the_sweep_cannot_measure_leaves_the_whole_target_alone() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    // Deeper than the descriptor walks go (128 levels), below one candidate.
    let mut deep = t.join("debug/incremental/w-1abc");
    for level in 0..130 {
        deep = deep.join(format!("d{level}"));
    }
    fs::create_dir_all(&deep).unwrap();
    let plan = sweep_plan(&lab, &sweep_cfg(&lab, 0, 0), &t);
    assert!(plan.items.is_empty(), "{:?}", plan.items);
    assert!(
        matches!(&plan.action, Action::Nothing { reason } if reason.starts_with("left alone: ") && reason.contains("deeper than 128")),
        "{:?}",
        plan.action
    );
    let cand = t.join("debug/incremental/w-1abc");
    assert!(
        plan.refused.iter().any(|r| r.path.starts_with(&cand)
            && r.path != cand
            && r.reason.contains("deeper than 128")),
        "{:?}",
        plan.refused
    );
}

#[test]
fn the_pause_after_a_runs_last_batch_comes_before_the_next_run() {
    let lab = lab(1);
    let home = lab.sb.home();
    let limits = ferric::pace::Limits {
        batch_bytes: 1_000,
        pause: Duration::from_secs(120),
        day_bytes: 1_000,
    };
    let clock = std::cell::Cell::new(1_000 * DAY_MS);
    // A run that ends its last batch at the clock's time.
    {
        let mut pacer = ferric::pace::Pacer::with_clock(&home, limits, || clock.get(), |_| {});
        pacer.step(5).unwrap();
    }
    // 30 s later, the next run waits the 90 s left before its first file.
    clock.set(clock.get() + 30_000);
    let mut pauses = Vec::new();
    {
        let mut pacer = ferric::pace::Pacer::with_clock(
            &home,
            limits,
            || clock.get(),
            |pause: Duration| pauses.push(pause),
        );
        assert_eq!(pacer.today(), Some(5));
        pacer.step(5).unwrap();
        // The day's cap: 5 + 5 counted, so 991 more bytes are refused.
        let refused = pacer.step(991).unwrap_err();
        assert!(ferric::pace::is_stop(&refused), "{refused}");
    }
    assert_eq!(pauses, [Duration::from_secs(90)]);
    // A new UTC day starts at 0.
    clock.set(clock.get() + DAY_MS);
    let mut pacer = ferric::pace::Pacer::with_clock(&home, limits, || clock.get(), |_| {});
    assert_eq!(pacer.today(), Some(0));
    assert!(!pacer.exhausted());
}

#[test]
fn the_limits_hold_to_their_defaults_without_the_allowance() {
    let lab = lab(1);
    lab.build(0);
    let base = format!(
        "managed_roots = [\"{}\"]\n[prune]\nincremental_batch_gib = 50\n\
         incremental_pause_secs = 10\nincremental_day_gib = 500\n",
        lab.sb.root.join("wt").display()
    );
    let limits = |config: &str| {
        lab.sb.config(config);
        let out = lab
            .sb
            .command(common::FERRIC)
            .args(["prune", "--incremental", "--json"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        (
            report["limits"].clone(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        )
    };
    let (held, warnings) = limits(&base);
    assert_eq!(held["batch_bytes"], 20u64 << 30, "{held}");
    assert_eq!(held["pause_secs"], 120, "{held}");
    assert_eq!(held["day_bytes"], 100u64 << 30, "{held}");
    assert_eq!(
        warnings.matches("incremental_limits_allowance").count(),
        3,
        "{warnings}"
    );
    let (allowed, warnings) = limits(&format!("{base}incremental_limits_allowance = true\n"));
    assert_eq!(allowed["batch_bytes"], 50u64 << 30, "{allowed}");
    assert_eq!(allowed["pause_secs"], 10, "{allowed}");
    assert_eq!(allowed["day_bytes"], 500u64 << 30, "{allowed}");
    assert!(warnings.is_empty(), "{warnings}");
}

#[test]
fn a_manual_apply_stops_while_a_sweep_holds_the_lock() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    write_sweep_config(&lab, 0);
    let held = ferric::sweep::lock(&lab.sb.home()).unwrap().unwrap();
    let mut run = prune_cli(&lab, "idle", &["--incremental", "--apply"], &[]);
    assert_ne!(run.wait(), Some(0));
    let text = run.stderr();
    assert!(text.contains(REMOVAL_OFF), "{text}");
    assert!(
        t.join("debug/incremental/w-1abc/s-x/dep-graph.bin")
            .is_file()
    );
    drop(held);
}

/// Writes the registry entry `id` through the `targets/` directory's
/// descriptor (AGENTS.md: shared state goes through directory descriptors).
fn write_entry(home: &ferric::home::Home, id: &str, bytes: &[u8]) {
    ferric::fsat::Dir::open(&home.targets_dir())
        .unwrap()
        .write_atomic(std::ffi::OsStr::new(&format!("{id}.json")), bytes, false)
        .unwrap();
}

/// Registers `W<i>/<rel>` as a custom target root of worktree `i` (as a
/// build with `CARGO_TARGET_DIR` there would), with `fill`'s data, and
/// returns it.
fn register_custom(lab: &Lab, i: usize, root: &Path) -> PathBuf {
    use std::os::unix::fs::MetadataExt as _;
    fs::create_dir_all(root.join("debug/deps")).unwrap();
    let t = root.canonicalize().unwrap();
    let id = ferric::target::target_id(&t);
    let marker = ferric::target::Marker {
        schema: 1,
        target: t.clone(),
        id: id.clone(),
        created_ms: ferric::events::now_ms(),
    };
    fs::write(
        t.join(ferric::target::MARKER),
        serde_json::to_vec(&marker).unwrap(),
    )
    .unwrap();
    let home = lab.sb.home();
    let base = ferric::target::entry(&home, &lab.id(&lab.target(i))).unwrap();
    let mut entry = serde_json::to_value(&base).unwrap();
    let meta = fs::metadata(&t).unwrap();
    entry["target"] = serde_json::json!(t);
    entry["id"] = serde_json::json!(id);
    entry["dev"] = serde_json::json!(meta.dev());
    entry["ino"] = serde_json::json!(meta.ino());
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    fill(&t);
    t
}

#[test]
fn a_changed_plan_is_refused_with_either_setting() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    let home = lab.sb.home();
    let on = sweep_cfg(&lab, 0, 20);
    let mut off = on.clone();
    off.prune.incremental_delete = false;
    let mut changed = sweep_plan(&lab, &on, &t);
    assert_eq!(changed.action, Action::Trim);
    changed.items.clear();
    let limits = ferric::pace::Limits {
        batch_bytes: 1 << 40,
        pause: Duration::from_secs(120),
        day_bytes: 1 << 40,
    };
    let mut pacer = ferric::pace::Pacer::with_clock(&home, limits, || 1_000 * DAY_MS, |_| {});
    for (name, cfg) in [("on", &on), ("off", &off)] {
        let outcome = prune::apply(&home, cfg, None, &changed, &idle);
        assert_eq!(
            outcome,
            Outcome::DeleteOff,
            "apply, opt-in {name}: {outcome:?}"
        );
        let outcome = prune::apply_paced(&home, cfg, None, &changed, &idle, &mut pacer);
        assert_eq!(
            outcome,
            Outcome::DeleteOff,
            "apply_paced, opt-in {name}: {outcome:?}"
        );
    }
    assert!(
        t.join("debug/incremental/w-1abc/s-x/dep-graph.bin")
            .is_file()
    );
}

#[test]
fn a_batch_reserves_its_allowance_before_its_first_file() {
    let lab = lab(1);
    let home = lab.sb.home();
    let ledger_path = home.root().join("prune-sweep.day");
    let limits = ferric::pace::Limits {
        batch_bytes: 100,
        pause: Duration::from_secs(120),
        day_bytes: 1_000,
    };
    let now = 1_000 * DAY_MS + 1;
    let mut pacer = ferric::pace::Pacer::with_clock(&home, limits, || now, |_| {});
    pacer.step(30).unwrap();
    // On disk before the file goes: the batch's whole allowance.
    let saved: serde_json::Value =
        serde_json::from_slice(&fs::read(&ledger_path).unwrap()).unwrap();
    assert_eq!(saved["reserved"], 100, "{saved}");
    // The pass dies in the batch: no drop, no save.
    std::mem::forget(pacer);
    // The next pass counts the reservation as deleted, and pauses fully
    // before its first file.
    let mut pauses = Vec::new();
    {
        let mut pacer = ferric::pace::Pacer::with_clock(
            &home,
            limits,
            || now + 1_000,
            |pause: Duration| pauses.push(pause),
        );
        assert_eq!(pacer.today(), Some(100));
        pacer.step(10).unwrap();
    }
    assert_eq!(pauses, [Duration::from_secs(120)]);
    // A file larger than a batch is refused, and doesn't stop the pass.
    let mut pacer = ferric::pace::Pacer::with_clock(&home, limits, || now + 400_000, |_| {});
    let refused = pacer.step(101).unwrap_err();
    assert!(!ferric::pace::is_stop(&refused), "{refused}");
    pacer.step(5).unwrap();
}

#[test]
fn a_ledger_that_cant_be_saved_stops_the_deletes() {
    use std::os::unix::fs::PermissionsExt as _;
    let lab = lab(1);
    let home = lab.sb.home();
    let limits = ferric::pace::Limits {
        batch_bytes: 100,
        pause: Duration::from_secs(120),
        day_bytes: 1_000,
    };
    let root = home.root().to_path_buf();
    let mode = fs::metadata(&root).unwrap().permissions().mode();
    let mut pacer = ferric::pace::Pacer::with_clock(&home, limits, || 1_000 * DAY_MS, |_| {});
    // FERRIC_HOME can't take a new file: the reservation can't be saved.
    fs::set_permissions(&root, fs::Permissions::from_mode(0o555)).unwrap();
    let refused = pacer.step(10);
    let after = pacer.step(10);
    let exhausted = pacer.exhausted();
    fs::set_permissions(&root, fs::Permissions::from_mode(mode)).unwrap();
    let refused = refused.unwrap_err();
    assert!(ferric::pace::is_stop(&refused), "{refused}");
    assert!(after.is_err_and(|e| ferric::pace::is_stop(&e)));
    assert!(exhausted);
    assert_eq!(pacer.counted(), 0);
}

#[test]
fn a_build_since_the_plan_keeps_the_incremental_data() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    let cfg = sweep_cfg(&lab, 0, 20);
    let plan = sweep_plan(&lab, &cfg, &t);
    assert_eq!(plan.action, Action::Trim);
    // A build after the plan (it takes and frees the lease).
    std::thread::sleep(Duration::from_millis(5));
    lab.build(0);
    let outcome = sweep_apply(&lab, &cfg, &plan);
    assert_eq!(outcome, Outcome::DeleteOff);
    assert!(
        t.join("debug/incremental/w-1abc/s-x/dep-graph.bin")
            .is_file()
    );
}

#[test]
fn a_build_use_seen_only_by_the_use_stamp_makes_the_stale_plan_skip() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    fill(&target);
    let cfg = sweep_cfg(&lab, 0, 20);
    let plan = sweep_plan(&lab, &cfg, &target);
    assert_eq!(plan.action, Action::Trim);
    let home = lab.sb.home();
    let registry = ferric::fsat::Dir::open(&home.targets_dir()).unwrap();
    let name = format!("{}.json", plan.id);
    let name = std::ffi::OsStr::new(&name);
    let record = registry.read_text(name).unwrap().unwrap();
    let stamp = format!("{}.use", plan.id);
    let count = || {
        registry
            .read_text(std::ffi::OsStr::new(&stamp))
            .unwrap()
            .unwrap()
            .parse::<u64>()
            .unwrap()
    };
    let before = count();
    lab.build(0);
    registry
        .write_atomic(name, record.as_bytes(), false)
        .unwrap();
    let outcome = sweep_apply(&lab, &cfg, &plan);
    assert_eq!(outcome, Outcome::DeleteOff);
    assert!(
        target
            .join("debug/incremental/w-1abc/s-x/dep-graph.bin")
            .is_file()
    );
    assert_eq!(count(), before + 1);
}

#[test]
fn apply_skips_if_the_use_counter_is_unreadable_in_the_plan_or_at_apply() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    fill(&target);
    let cfg = sweep_cfg(&lab, 0, 20);
    let registry = ferric::fsat::Dir::open(&lab.sb.home().targets_dir()).unwrap();
    let stamp = format!("{}.use", lab.id(&target));
    let stamp = std::ffi::OsStr::new(&stamp);
    registry.unlink(stamp).unwrap();
    let absent = sweep_plan(&lab, &cfg, &target);
    assert_eq!(absent.action, Action::Trim);
    registry.write_atomic(stamp, b"not a count", false).unwrap();
    let unreadable = sweep_plan(&lab, &cfg, &target);
    assert_eq!(unreadable.action, Action::Trim);
    assert_eq!(sweep_apply(&lab, &cfg, &absent), Outcome::DeleteOff);
    registry.unlink(stamp).unwrap();
    assert_eq!(sweep_apply(&lab, &cfg, &unreadable), Outcome::DeleteOff);
    assert!(
        target
            .join("debug/incremental/w-1abc/s-x/dep-graph.bin")
            .is_file()
    );
}

#[test]
fn the_sweep_never_takes_a_custom_root_and_takes_triple_layouts() {
    let lab = lab(1);
    lab.build(0);
    let w = lab.worktrees[0].clone();
    let cfg = sweep_cfg(&lab, 0, 0);
    // A custom root at a source dir: `W/src`, with a module dir named
    // `incremental`. Never selected (the plan deletes nothing).
    let src = w.join("src");
    fs::create_dir_all(src.join("query/incremental")).unwrap();
    fs::write(src.join("query/incremental/mod.rs"), b"// source").unwrap();
    let custom = register_custom(&lab, 0, &src);
    let plan = sweep_plan(&lab, &cfg, &custom);
    assert!(
        matches!(&plan.action, Action::Nothing { reason } if reason.contains("nonstandard-target")),
        "{:?}",
        plan.action
    );
    assert!(plan.items.is_empty());
    assert!(src.join("query/incremental/mod.rs").is_file());
    // A custom root outside its worktree: never selected either.
    let outside = register_custom(&lab, 0, &lab.sb.root.join("outside-target"));
    let plan = sweep_plan(&lab, &cfg, &outside);
    assert!(
        matches!(plan.action, Action::Nothing { .. }),
        "{:?}",
        plan.action
    );
    assert!(
        outside
            .join("debug/incremental/w-1abc/s-x/dep-graph.bin")
            .is_file()
    );
    // A triple: `<triple>/debug/incremental/<crate>-<hash>` is swept; a
    // lane and a triple (`check/<triple>/debug`) is not on the allowlist.
    let t = lab.target(0);
    let triple = t.join("aarch64-apple-darwin/debug");
    let lane = t.join("check/aarch64-apple-darwin/debug");
    for profile in [&triple, &lane] {
        fs::create_dir_all(profile.join(".fingerprint")).unwrap();
        fs::create_dir_all(profile.join("build")).unwrap();
        fs::create_dir_all(profile.join("incremental/w-1abc/s-x")).unwrap();
        fs::write(
            profile.join("incremental/w-1abc/s-x/f.bin"),
            vec![1u8; 4096],
        )
        .unwrap();
    }
    let plan = sweep_plan(&lab, &cfg, &t);
    let paths: Vec<_> = plan.items.iter().map(|i| i.path.clone()).collect();
    assert!(
        paths.contains(&triple.join("incremental/w-1abc")),
        "{paths:?}"
    );
    assert!(!paths.iter().any(|p| p.starts_with(&lane)), "{paths:?}");
    assert!(
        plan.refused
            .iter()
            .any(|r| r.path == lane.join("incremental")),
        "{:?}",
        plan.refused
    );
    // A lane with a profile (`check/debug`) has the shape of a triple and a
    // profile, but `check` is not a triple: refused, and listed.
    let lane2 = t.join("check/debug");
    fs::create_dir_all(lane2.join(".fingerprint")).unwrap();
    fs::create_dir_all(lane2.join("build")).unwrap();
    fs::create_dir_all(lane2.join("incremental/w-1abc/s-x")).unwrap();
    let plan = sweep_plan(&lab, &cfg, &t);
    assert!(
        !plan.items.iter().any(|i| i.path.starts_with(&lane2)),
        "{:?}",
        plan.items
    );
    assert!(
        plan.refused
            .iter()
            .any(|r| r.path == lane2.join("incremental")),
        "{:?}",
        plan.refused
    );
}

#[test]
fn a_target_with_another_target_inside_its_incremental_dir_is_left() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    let cfg = sweep_cfg(&lab, 0, 20);
    let home = lab.sb.home();
    let plan = sweep_plan(&lab, &cfg, &t);
    assert_eq!(plan.action, Action::Trim);
    // A nested custom target, registered after the plan, inside
    // `debug/incremental`.
    let nested = register_custom(&lab, 0, &t.join("debug/incremental/w-1abc/s-nested"));
    // A build holds the nested target's lease: the whole target is left.
    let held = ferric::lease::shared(&home, &lab.id(&nested), || {}).unwrap();
    let outcome = sweep_apply(&lab, &cfg, &plan);
    assert_eq!(outcome, Outcome::DeleteOff);
    held.unlock().unwrap();
    drop(held);
    // Its lease is free, but its marker is inside a dir to delete: left too.
    let outcome = sweep_apply(&lab, &cfg, &plan);
    assert_eq!(outcome, Outcome::DeleteOff);
    assert!(nested.join(ferric::target::MARKER).is_file());
    assert!(
        t.join("debug/incremental/w-1abc/s-x/dep-graph.bin")
            .is_file()
    );
    // And a plan made now leaves the target alone before anything is selected.
    let again = sweep_plan(&lab, &cfg, &t);
    assert!(again.items.is_empty(), "{:?}", again.items);
    assert!(
        matches!(&again.action, Action::Nothing { reason } if reason.contains("marker")),
        "{:?}",
        again.action
    );
}

#[test]
fn the_sweep_worker_reads_the_off_switch_again() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    lab.sb.config(&format!(
        "managed_roots = [\"{}\"]\n[prune]\nincremental_idle_hours = 0\nincremental_sweep = false\n",
        lab.sb.root.join("wt").display()
    ));
    let mut cmd = lab.sb.command(common::FERRIC);
    cmd.arg("prune-sweep")
        .env("FERRIC_PRUNE_SWEEP", "1")
        .env(ferric::sweep::WORKER_ENV, "1");
    if cfg!(not(target_os = "macos")) {
        cmd.env("FERRIC_TEST_FAULT", "prune-any-os");
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(events(&lab, "prune.incremental"), 0);
    assert!(!lab.sb.home().root().join("prune-sweep.last").exists());
    assert!(
        t.join("debug/incremental/w-1abc/s-x/dep-graph.bin")
            .is_file()
    );
}

#[test]
fn the_pacer_handles_empty_files_midnight_and_files_that_never_fit() {
    let lab = lab(1);
    let home = lab.sb.home();
    let ledger_path = home.root().join("prune-sweep.day");
    let read = || -> serde_json::Value {
        serde_json::from_slice(&fs::read(&ledger_path).unwrap()).unwrap()
    };
    let limits = ferric::pace::Limits {
        batch_bytes: 100,
        pause: Duration::from_secs(120),
        day_bytes: 1_000,
    };
    let clock = std::cell::Cell::new(1_001 * DAY_MS - 1);
    let mut pauses = Vec::new();
    {
        let mut pacer = ferric::pace::Pacer::with_clock(
            &home,
            limits,
            || clock.get(),
            |pause: Duration| pauses.push(pause),
        );
        // An empty file: nothing reserved, nothing counted.
        pacer.step(0).unwrap();
        assert!(!ledger_path.exists());
        assert_eq!(pacer.counted(), 0);
        // A batch opens on day 1000, then UTC midnight passes: the next
        // file ends it and is reserved against day 1001.
        pacer.step(30).unwrap();
        assert_eq!(read()["day"], 1_000);
        clock.set(1_001 * DAY_MS + 5);
        pacer.step(10).unwrap();
        assert_eq!(read()["day"], 1_001, "{}", read());
        assert_eq!(read()["reserved"], 100, "{}", read());
        assert_eq!(pacer.today(), Some(10));
    }
    assert_eq!(pauses, [Duration::from_secs(120)]);
    // A file over a day's cap (but under a batch) never fits: refused, and
    // it doesn't stop the pass or mark the day full.
    let limits = ferric::pace::Limits {
        batch_bytes: 1_000,
        pause: Duration::from_secs(120),
        day_bytes: 100,
    };
    clock.set(1_002 * DAY_MS + 1);
    let mut pacer = ferric::pace::Pacer::with_clock(&home, limits, || clock.get(), |_| {});
    let refused = pacer.step(500).unwrap_err();
    assert!(!ferric::pace::is_stop(&refused), "{refused}");
    assert!(!pacer.exhausted());
    pacer.step(50).unwrap();
}

#[test]
fn the_sweep_takes_only_allowlisted_crate_dirs_and_lists_the_rest() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    let inc = t.join("debug/incremental");
    fs::write(inc.join("notes.txt"), b"keep").unwrap();
    fs::create_dir_all(inc.join("not_a_crate")).unwrap();
    fs::create_dir_all(inc.join("Upper-HASH")).unwrap();
    fs::create_dir_all(t.join("debug/incremental.kache-auto/w-2def")).unwrap();
    // A profile without cargo's `build/`: refused as a whole.
    fs::create_dir_all(t.join("release/.fingerprint")).unwrap();
    fs::create_dir_all(t.join("release/incremental/w-3ghi/s-y")).unwrap();
    let plan = sweep_plan(&lab, &sweep_cfg(&lab, 0, 20), &t);
    let paths: Vec<_> = plan.items.iter().map(|i| i.path.clone()).collect();
    assert_eq!(paths, [inc.join("w-1abc")]);
    let refused: Vec<_> = plan.refused.iter().map(|r| r.path.clone()).collect();
    for path in [
        inc.join("notes.txt"),
        inc.join("not_a_crate"),
        inc.join("Upper-HASH"),
        t.join("debug/incremental.kache-auto"),
        t.join("release/incremental"),
    ] {
        assert!(refused.contains(&path), "{path:?} not in {refused:?}");
    }
}

#[test]
fn a_ferric_marker_inside_a_crate_dir_leaves_the_target() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    let cfg = sweep_cfg(&lab, 0, 20);
    let plan = sweep_plan(&lab, &cfg, &t);
    assert_eq!(plan.action, Action::Trim);
    // A first build's marker, not registered yet, appears after the plan:
    // apply leaves the target.
    let first = t.join("debug/incremental/w-1abc/s-new");
    fs::create_dir_all(&first).unwrap();
    fs::write(first.join(ferric::target::MARKER), b"{}").unwrap();
    let outcome = sweep_apply(&lab, &cfg, &plan);
    assert_eq!(outcome, Outcome::DeleteOff);
    assert!(first.join(ferric::target::MARKER).is_file());
    // A plan made now (a dry run too) leaves the target alone, with the
    // reason: the marker is checked before anything is selected.
    let again = sweep_plan(&lab, &cfg, &t);
    assert!(again.items.is_empty(), "{:?}", again.items);
    assert!(
        matches!(&again.action, Action::Nothing { reason } if reason.starts_with("left alone: ") && reason.contains("marker")),
        "{:?}",
        again.action
    );
    assert!(
        again.refused.iter().any(|r| r.reason.contains("marker")),
        "{:?}",
        again.refused
    );
}

#[test]
fn the_sweep_worker_refuses_to_run_without_the_shims_mark() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    lab.sb.config(&format!(
        "managed_roots = [\"{}\"]\n[prune]\nincremental_idle_hours = 0\nincremental_delete = false\n",
        lab.sb.root.join("wt").display()
    ));
    let mut cmd = lab.sb.command(common::FERRIC);
    cmd.arg("prune-sweep").env("FERRIC_PRUNE_SWEEP", "1");
    if cfg!(not(target_os = "macos")) {
        cmd.env("FERRIC_TEST_FAULT", "prune-any-os");
    }
    let out = cmd.output().unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains(REMOVAL_OFF),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(events(&lab, "prune.incremental_plan"), 0);
    plan_only_worker(&lab);
    assert_eq!(events(&lab, "prune.incremental_plan"), 1);
    assert_eq!(events(&lab, "prune.incremental"), 0);
    assert!(
        t.join("debug/incremental/w-1abc/s-x/dep-graph.bin")
            .is_file()
    );
}

#[test]
fn a_clock_set_back_never_grants_a_second_budget() {
    let lab = lab(1);
    let home = lab.sb.home();
    let limits = ferric::pace::Limits {
        batch_bytes: 100,
        pause: Duration::from_secs(120),
        day_bytes: 100,
    };
    // Day 1001: the whole budget, then a refusal marks the day full.
    {
        let mut pacer =
            ferric::pace::Pacer::with_clock(&home, limits, || 1_001 * DAY_MS + 1, |_| {});
        pacer.step(100).unwrap();
        assert!(pacer.step(1).is_err());
    }
    // The clock goes back to day 1000: still day 1001's full budget.
    let mut pacer = ferric::pace::Pacer::with_clock(&home, limits, || 1_000 * DAY_MS + 1, |_| {});
    assert!(pacer.exhausted());
    assert!(pacer.step(1).is_err_and(|e| ferric::pace::is_stop(&e)));
}

#[test]
fn with_deletion_off_no_entry_point_locks_or_deletes() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    let home = lab.sb.home();
    let id = lab.id(&t);
    // The default config: incremental_delete is unset.
    let mut cfg = lab.cfg();
    cfg.prune.incremental_idle_hours = 0;
    assert!(!cfg.prune.incremental_delete);
    lab.sb.config(&format!(
        "managed_roots = [\"{}\"]\n[prune]\nincremental_idle_hours = 0\n",
        lab.sb.root.join("wt").display()
    ));
    let plan = sweep_plan(&lab, &cfg, &t);
    assert_eq!(plan.action, Action::Trim);
    // The test holds the target's lease: an entry point that tried to take
    // it would report a busy lease, not `DeleteOff`.
    let held = ferric::lease::try_exclusive(&home, &id).unwrap().unwrap();
    // 1. apply_paced, and 2. prune::apply: the typed `DeleteOff`.
    let limits = ferric::pace::Limits {
        batch_bytes: 1 << 40,
        pause: Duration::from_secs(120),
        day_bytes: 1 << 40,
    };
    let mut pacer = ferric::pace::Pacer::with_clock(&home, limits, ferric::events::now_ms, |_| {});
    let paced = prune::apply_paced(&home, &cfg, None, &plan, &idle, &mut pacer);
    assert_eq!(paced, Outcome::DeleteOff);
    drop(pacer);
    assert_eq!(
        prune::apply(&home, &cfg, None, &plan, &idle),
        Outcome::DeleteOff
    );
    // 3. `prune --incremental --apply`: the typed error, nothing deleted.
    let mut run = prune_cli(&lab, "idle", &["--incremental", "--apply"], &[]);
    assert_ne!(run.wait(), Some(0));
    let text = run.stderr();
    assert!(text.contains(REMOVAL_OFF), "{text}");
    // 4. The background worker: it only plans and reports.
    let mut cmd = lab.sb.command(common::FERRIC);
    cmd.arg("prune-sweep")
        .env("FERRIC_PRUNE_SWEEP", "1")
        .env(ferric::sweep::WORKER_ENV, "1");
    if cfg!(not(target_os = "macos")) {
        cmd.env("FERRIC_TEST_FAULT", "prune-any-os");
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(events(&lab, "prune.incremental_plan") >= 1);
    assert_eq!(events(&lab, "prune.incremental"), 0);
    assert_eq!(events(&lab, "prune.action"), 0);
    assert!(!home.root().join("prune-sweep.day").exists());
    drop(held);
    assert!(
        t.join("debug/incremental/w-1abc/s-x/dep-graph.bin")
            .is_file()
    );
}

#[test]
fn an_ancestor_target_with_a_held_lease_leaves_the_target() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let triple = t.join("aarch64-apple-darwin");
    fs::create_dir_all(triple.join("debug/.fingerprint")).unwrap();
    fs::create_dir_all(triple.join("debug/build")).unwrap();
    fs::create_dir_all(triple.join("debug/incremental/w-1abc/s-x")).unwrap();
    fs::write(
        triple.join("debug/incremental/w-1abc/s-x/f.bin"),
        vec![1u8; 4096],
    )
    .unwrap();
    let cfg = sweep_cfg(&lab, 0, 20);
    let home = lab.sb.home();
    let plan = sweep_plan(&lab, &cfg, &t);
    assert!(
        plan.items
            .iter()
            .any(|i| i.path == triple.join("debug/incremental/w-1abc")),
        "{:?}",
        plan.items
    );
    // A registered target whose root is an ancestor of the crate dir, made
    // after the plan.
    let ancestor = register_custom(&lab, 0, &triple);
    let held = ferric::lease::shared(&home, &lab.id(&ancestor), || {}).unwrap();
    let outcome = sweep_apply(&lab, &cfg, &plan);
    assert_eq!(outcome, Outcome::DeleteOff);
    held.unlock().unwrap();
    drop(held);
    // Its lease is free, but its marker is on the way down: left too.
    let outcome = sweep_apply(&lab, &cfg, &plan);
    assert_eq!(outcome, Outcome::DeleteOff);
    assert!(triple.join("debug/incremental/w-1abc/s-x/f.bin").is_file());
    // A plan made now (a dry run too) leaves the target alone: the marker of
    // an ancestor is checked before anything is selected.
    let again = sweep_plan(&lab, &cfg, &t);
    assert!(again.items.is_empty(), "{:?}", again.items);
    assert!(
        matches!(&again.action, Action::Nothing { reason } if reason.starts_with("left alone: ") && reason.contains("marker")),
        "{:?}",
        again.action
    );
}

#[test]
fn a_clock_set_forward_never_shortens_the_pause() {
    let lab = lab(1);
    let home = lab.sb.home();
    let limits = ferric::pace::Limits {
        batch_bytes: 100,
        pause: Duration::from_secs(120),
        day_bytes: 1_000,
    };
    let wall = std::cell::Cell::new(1_000 * DAY_MS);
    let mono = std::cell::Cell::new(50_000u64);
    {
        let mut pacer =
            ferric::pace::Pacer::with_clocks(&home, limits, || wall.get(), || mono.get(), |_| {});
        pacer.step(10).unwrap();
    }
    // 5 s pass, but the wall clock is set an hour forward.
    wall.set(wall.get() + 3_600_000);
    mono.set(mono.get() + 5_000);
    let mut pauses = Vec::new();
    {
        let mut pacer = ferric::pace::Pacer::with_clocks(
            &home,
            limits,
            || wall.get(),
            || mono.get(),
            |pause: Duration| pauses.push(pause),
        );
        pacer.step(10).unwrap();
    }
    assert_eq!(pauses, [Duration::from_secs(115)]);
    // A reboot (the monotonic clock is back near 0): the full pause.
    mono.set(1_000);
    let mut pauses = Vec::new();
    {
        let mut pacer = ferric::pace::Pacer::with_clocks(
            &home,
            limits,
            || wall.get(),
            || mono.get(),
            |pause: Duration| pauses.push(pause),
        );
        pacer.step(10).unwrap();
    }
    assert_eq!(pauses, [Duration::from_secs(120)]);
}

/// A fake `fleet` on the sandbox's PATH that records each call (it exits at
/// once, so ferric never has to stop it).
fn fake_fleet(lab: &Lab) -> PathBuf {
    use std::os::unix::fs::PermissionsExt as _;
    let marker = lab.sb.root.join("fleet-called");
    let fleet = lab.sb.root.join("real/fleet");
    fs::write(
        &fleet,
        format!(
            "#!/bin/sh\necho called >> \"{}\"\necho '{{}}'\n",
            marker.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&fleet, fs::Permissions::from_mode(0o755)).unwrap();
    marker
}

#[test]
fn the_incremental_sweep_never_calls_the_hints_provider() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    let marker = fake_fleet(&lab);
    // The default settings (deletion off), and no hints file.
    lab.sb.config(&format!(
        "managed_roots = [\"{}\"]\n[prune]\nincremental_idle_hours = 0\n",
        lab.sb.root.join("wt").display()
    ));
    let dry = lab
        .sb
        .command(common::FERRIC)
        .args(["prune", "--incremental", "--json"])
        .output()
        .unwrap();
    assert!(
        dry.status.success(),
        "{}",
        String::from_utf8_lossy(&dry.stderr)
    );
    let mut worker = lab.sb.command(common::FERRIC);
    worker
        .arg("prune-sweep")
        .env("FERRIC_PRUNE_SWEEP", "1")
        .env(ferric::sweep::WORKER_ENV, "1");
    if cfg!(not(target_os = "macos")) {
        worker.env("FERRIC_TEST_FAULT", "prune-any-os");
    }
    let out = worker.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(events(&lab, "prune.incremental_plan") >= 1);
    assert!(
        !marker.exists(),
        "the incremental sweep called the hints provider"
    );
    // The control: an ordinary prune's dry run does call it.
    let plain = lab
        .sb
        .command(common::FERRIC)
        .args(["prune", "--json"])
        .output()
        .unwrap();
    assert!(
        plain.status.success(),
        "{}",
        String::from_utf8_lossy(&plain.stderr)
    );
    assert!(marker.exists(), "the fake provider is not reachable");
}

#[test]
fn a_name_spelled_otherwise_on_disk_is_refused() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    // Only on a case-insensitive volume (macOS's default).
    fs::create_dir_all(t.join("case-probe")).unwrap();
    if !t.join("CASE-PROBE").exists() {
        return;
    }
    fs::remove_dir_all(t.join("debug/incremental")).unwrap();
    fs::create_dir_all(t.join("debug/.fingerprint")).unwrap();
    fs::create_dir_all(t.join("debug/build")).unwrap();
    fs::create_dir_all(t.join("debug/Incremental/w-1abc/s-x")).unwrap();
    let plan = sweep_plan(&lab, &sweep_cfg(&lab, 0, 0), &t);
    assert!(plan.items.is_empty(), "{:?}", plan.items);
}

#[test]
fn a_name_that_is_not_utf8_never_fails_the_report() {
    use std::os::unix::ffi::OsStrExt as _;
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    // Only where the file system takes such a name (APFS refuses it).
    let odd = t
        .join("debug/incremental")
        .join(std::ffi::OsStr::from_bytes(b"w-\xff"));
    if fs::create_dir(&odd).is_err() {
        return;
    }
    lab.sb.config(&format!(
        "managed_roots = [\"{}\"]\n[prune]\nincremental_idle_hours = 0\n",
        lab.sb.root.join("wt").display()
    ));
    for args in [
        &["prune", "--incremental", "--json"][..],
        &["prune", "--incremental"][..],
    ] {
        let out = lab.sb.command(common::FERRIC).args(args).output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    assert!(odd.is_dir());
}

#[test]
fn an_empty_recovery_pass_keeps_the_pause() {
    let lab = lab(1);
    let home = lab.sb.home();
    let limits = ferric::pace::Limits {
        batch_bytes: 100,
        pause: Duration::from_secs(120),
        day_bytes: 1_000,
    };
    let wall = std::cell::Cell::new(1_000 * DAY_MS);
    let mono = std::cell::Cell::new(1_000_000u64);
    let advance = |ms: u64| {
        wall.set(wall.get() + ms);
        mono.set(mono.get() + ms);
    };
    // A batch ends, and five minutes later a pass dies in a batch.
    {
        let mut pacer =
            ferric::pace::Pacer::with_clocks(&home, limits, || wall.get(), || mono.get(), |_| {});
        pacer.step(10).unwrap();
    }
    advance(300_000);
    let mut dying =
        ferric::pace::Pacer::with_clocks(&home, limits, || wall.get(), || mono.get(), |_| {});
    dying.step(10).unwrap();
    std::mem::forget(dying);
    // A recovery pass that deletes nothing.
    advance(1_000);
    drop(ferric::pace::Pacer::with_clocks(
        &home,
        limits,
        || wall.get(),
        || mono.get(),
        |_| {},
    ));
    // 10 s later, with the wall clock set an hour forward: the next pass
    // still waits the rest of the pause.
    advance(10_000);
    wall.set(wall.get() + 3_600_000);
    let mut pauses = Vec::new();
    {
        let mut pacer = ferric::pace::Pacer::with_clocks(
            &home,
            limits,
            || wall.get(),
            || mono.get(),
            |pause: Duration| pauses.push(pause),
        );
        pacer.step(10).unwrap();
    }
    assert_eq!(pauses, [Duration::from_secs(110)]);
}

#[test]
fn a_stamp_in_the_future_starts_no_sweep() {
    let lab = lab(2);
    lab.build(1);
    write_sweep_config(&lab, 0);
    // The clock was set back: the last sweep's stamp is an hour ahead.
    let stamp = lab.sb.home().root().join("prune-sweep.last");
    fs::write(&stamp, b"0").unwrap();
    fs::File::options()
        .write(true)
        .open(&stamp)
        .unwrap()
        .set_modified(SystemTime::now() + Duration::from_secs(3_600))
        .unwrap();
    let mut envs: Vec<(&str, &str)> = vec![("FERRIC_PRUNE_SWEEP", "1")];
    if cfg!(not(target_os = "macos")) {
        envs.push(("FERRIC_TEST_FAULT", "prune-any-os"));
    }
    let mut run = lab.build_in(&lab.worktrees[0], &envs);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(events(&lab, "prune.sweep_started"), 0);
}

#[test]
fn the_off_error_comes_before_the_sweep_lock() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    lab.sb.config(&format!(
        "managed_roots = [\"{}\"]\n[prune]\nincremental_idle_hours = 0\n",
        lab.sb.root.join("wt").display()
    ));
    let held = ferric::sweep::lock(&lab.sb.home()).unwrap().unwrap();
    let mut run = prune_cli(&lab, "idle", &["--incremental", "--apply"], &[]);
    assert_ne!(run.wait(), Some(0));
    let text = run.stderr();
    assert!(text.contains(REMOVAL_OFF), "{text}");
    drop(held);
}

#[test]
fn kache_auto_dirs_at_lane_depths_are_listed_as_refused() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let deep = t.join("check/aarch64-apple-darwin/debug/incremental.kache-auto");
    let shallow = t.join("check/debug/incremental.kache-auto");
    fs::create_dir_all(&deep).unwrap();
    fs::create_dir_all(&shallow).unwrap();
    let plan = sweep_plan(&lab, &sweep_cfg(&lab, 0, 0), &t);
    let refused: Vec<_> = plan.refused.iter().map(|r| r.path.clone()).collect();
    assert!(refused.contains(&deep), "{refused:?}");
    assert!(refused.contains(&shallow), "{refused:?}");
}

// The plan-only hardening of the sweep. Test-made temp
// roots only; deletion stays off.

#[test]
fn a_target_dir_inside_an_incremental_dir_is_refused_at_admission() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    // A build whose target dir (the fake cargo's `$PWD/target`) is inside
    // `debug/incremental/<crate>-<hash>`.
    let cwd = t.join("debug/incremental/w-1abc");
    let mut run = lab.build_in(&cwd, &[]);
    let code = run.wait();
    let stderr = run.stderr();
    assert_eq!(code, Some(87), "{stderr}");
    assert!(stderr.contains("incremental dir"), "{stderr}");
    assert!(!cwd.join("target").exists());
}

#[test]
fn only_a_real_target_triple_is_on_the_allowlist() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let make = |profile: &Path| {
        fs::create_dir_all(profile.join(".fingerprint")).unwrap();
        fs::create_dir_all(profile.join("build")).unwrap();
        fs::create_dir_all(profile.join("incremental/w-1abc/s-x")).unwrap();
        fs::write(
            profile.join("incremental/w-1abc/s-x/f.bin"),
            vec![1u8; 4096],
        )
        .unwrap();
    };
    let good = t.join("x86_64-unknown-linux-gnu/debug");
    make(&good);
    // Built-in triples whose first part is not a common arch.
    let more: Vec<PathBuf> = [
        "riscv64-linux-android",
        "i386-apple-ios",
        "xtensa-esp32-none-elf",
        "armv7k-apple-watchos",
        "m68k-unknown-linux-gnu",
    ]
    .iter()
    .map(|name| t.join(name).join("debug"))
    .collect();
    for profile in &more {
        make(profile);
    }
    // Not a built-in rustc target, even with a known arch first.
    for name in [
        "Rust-Analyzer",
        "foo-bar",
        "check-x",
        "x86_64-not-a-target",
        "aarch64-apple-custom",
    ] {
        make(&t.join(name).join("debug"));
    }
    // A linked PROFILE under a real triple: refused and listed.
    let linked_profile = lab.sb.root.join("elsewhere-profile");
    make(&linked_profile);
    std::os::unix::fs::symlink(&linked_profile, good.parent().unwrap().join("release")).unwrap();
    // A linked profile dir: listed as refused.
    let elsewhere = lab.sb.root.join("elsewhere/debug");
    make(&elsewhere);
    std::os::unix::fs::symlink(
        lab.sb.root.join("elsewhere"),
        t.join("aarch64-apple-darwin"),
    )
    .unwrap();
    let plan = sweep_plan(&lab, &sweep_cfg(&lab, 0, 0), &t);
    let paths: Vec<_> = plan.items.iter().map(|i| i.path.clone()).collect();
    assert!(
        paths.contains(&good.join("incremental/w-1abc")),
        "{paths:?}"
    );
    for profile in &more {
        assert!(
            paths.contains(&profile.join("incremental/w-1abc")),
            "{profile:?}: {paths:?}"
        );
    }
    for name in [
        "Rust-Analyzer",
        "foo-bar",
        "check-x",
        "x86_64-not-a-target",
        "aarch64-apple-custom",
        "aarch64-apple-darwin",
    ] {
        assert!(
            !paths.iter().any(|p| p.starts_with(t.join(name))),
            "{name}: {paths:?}"
        );
    }
    assert!(
        plan.refused
            .iter()
            .any(|r| r.path == t.join("aarch64-apple-darwin")),
        "{:?}",
        plan.refused
    );
    assert!(
        plan.refused
            .iter()
            .any(|r| r.path == t.join("x86_64-unknown-linux-gnu/release")),
        "{:?}",
        plan.refused
    );
    assert!(!paths.iter().any(|p| p.starts_with(&linked_profile)));
    assert!(elsewhere.join("incremental/w-1abc/s-x/f.bin").is_file());
    assert!(
        linked_profile
            .join("incremental/w-1abc/s-x/f.bin")
            .is_file()
    );
}

/// Runs the background worker once (plan-only: no opt-in in this config),
/// then removes this test's own hourly stamp, so the next pass runs.
fn plan_only_worker(lab: &Lab) {
    let mut cmd = lab.sb.command(common::FERRIC);
    cmd.arg("prune-sweep")
        .env("FERRIC_PRUNE_SWEEP", "1")
        .env(ferric::sweep::WORKER_ENV, "1");
    if cfg!(not(target_os = "macos")) {
        cmd.env("FERRIC_TEST_FAULT", "prune-any-os");
    }
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let _ = fs::remove_file(lab.sb.home().root().join("prune-sweep.last"));
}

/// The `prune.incremental_plan` events of target `w0`, in order.
fn w0_plans(lab: &Lab) -> Vec<String> {
    fs::read_to_string(lab.sb.home().events_path())
        .unwrap()
        .lines()
        .filter(|l| l.contains("\"kind\":\"prune.incremental_plan\"") && l.contains("w0"))
        .map(str::to_owned)
        .collect()
}

#[test]
fn the_plan_only_worker_walks_every_pass_and_writes_no_plan_cache() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    lab.sb.config(&format!(
        "managed_roots = [\"{}\"]\n[prune]\nincremental_idle_hours = 0\n",
        lab.sb.root.join("wt").display()
    ));
    plan_only_worker(&lab);
    // Inside an existing session dir: no profile dir's metadata changes.
    fs::write(
        t.join("debug/incremental/w-1abc/s-x/query-cache.bin"),
        vec![7u8; 64 << 10],
    )
    .unwrap();
    plan_only_worker(&lab);
    let plans = w0_plans(&lab);
    assert_eq!(plans.len(), 2, "{plans:?}");
    assert!(!plans[1].contains("unchanged"), "{}", plans[1]);
    assert!(plans[1].contains("\"files\":2"), "{}", plans[1]);
    // No plan cache: nothing is written for a skip.
    assert!(!lab.sb.home().root().join("prune-sweep.plans.json").exists());
}

#[test]
fn the_file_count_never_follows_a_link() {
    let lab = lab(1);
    let base = lab.sb.root.join("count");
    let outside = base.join("outside/dir");
    fs::create_dir_all(&outside).unwrap();
    for n in 0..5 {
        fs::write(outside.join(format!("f{n}")), b"x").unwrap();
    }
    let cand = base.join("real/cand");
    fs::create_dir_all(cand.join("s-x")).unwrap();
    fs::write(cand.join("s-x/a.bin"), b"x").unwrap();
    fs::write(cand.join("b.bin"), b"x").unwrap();
    // A link to a dir outside, and a link to a file: one entry each.
    std::os::unix::fs::symlink(base.join("outside"), cand.join("s-x/link")).unwrap();
    std::os::unix::fs::symlink(cand.join("b.bin"), cand.join("flink")).unwrap();
    assert_eq!(prune::file_count(&cand), 4);
    // The candidate itself a link: not counted; through a linked ancestor:
    // not counted.
    std::os::unix::fs::symlink(&outside, base.join("real/cand-link")).unwrap();
    assert_eq!(prune::file_count(&base.join("real/cand-link")), 0);
    std::os::unix::fs::symlink(base.join("real"), base.join("real-link")).unwrap();
    assert_eq!(prune::file_count(&base.join("real-link/cand")), 0);
    assert_eq!(prune::file_count(&base.join("missing")), 0);
    // The candidate must be a dir: a plain file is not measured.
    assert_eq!(prune::file_count(&cand.join("b.bin")), 0);
}

#[test]
fn the_file_count_is_zero_when_a_part_is_replaced_or_vanishes() {
    let lab = lab(1);
    let base = lab.sb.root.join("changing");
    let make = |name: &str| {
        let cand = base.join(name);
        fs::create_dir_all(cand.join("s-1/inner")).unwrap();
        fs::create_dir_all(cand.join("s-2")).unwrap();
        for f in ["s-1/a", "s-1/inner/b", "s-2/c", "d"] {
            fs::write(cand.join(f), b"x").unwrap();
        }
        cand
    };
    // No change: counted.
    let steady = make("steady");
    assert_eq!(prune::file_count(&steady), 4);
    // A listed dir is replaced by another real dir (the old one stays
    // alive, so the inode differs).
    let swapped = make("swapped");
    let mut done = false;
    let count = prune::file_count_with(&swapped, &mut |stage| {
        if stage == "listed" && !done {
            done = true;
            fs::create_dir(swapped.join("s-new")).unwrap();
            fs::rename(swapped.join("s-1"), base.join("aside")).unwrap();
            fs::rename(swapped.join("s-new"), swapped.join("s-1")).unwrap();
        }
    });
    assert_eq!(count, 0);
    // A listed dir is replaced by a link to a dir outside.
    let linked = make("linked");
    let mut done = false;
    let count = prune::file_count_with(&linked, &mut |stage| {
        if stage == "listed" && !done {
            done = true;
            fs::rename(linked.join("s-2"), base.join("aside2")).unwrap();
            std::os::unix::fs::symlink(&steady, linked.join("s-2")).unwrap();
        }
    });
    assert_eq!(count, 0);
    // A listed file vanishes.
    let gone = make("gone");
    let mut done = false;
    let count = prune::file_count_with(&gone, &mut |stage| {
        if stage == "listed" && !done {
            done = true;
            fs::remove_file(gone.join("d")).unwrap();
        }
    });
    assert_eq!(count, 0);
    // A listed dir vanishes.
    let vanished = make("vanished");
    let mut done = false;
    let count = prune::file_count_with(&vanished, &mut |stage| {
        if stage == "listed" && !done {
            done = true;
            fs::remove_dir_all(vanished.join("s-2")).unwrap();
        }
    });
    assert_eq!(count, 0);
    // A listed dir is replaced after its entry was checked, before it is
    // opened, and put back once the opened dir is listed: the final check
    // sees the checked dir again, but the opened dir was another one.
    let late = make("late");
    let mut phase = 0;
    let count = prune::file_count_with(&late, &mut |stage| {
        if stage == "checked:s-1" && phase == 0 {
            phase = 1;
            fs::create_dir(late.join("s-new")).unwrap();
            fs::write(late.join("s-new/x"), b"x").unwrap();
            fs::rename(late.join("s-1"), base.join("aside3")).unwrap();
            fs::rename(late.join("s-new"), late.join("s-1")).unwrap();
        } else if stage == "listed" && phase == 1 {
            phase = 2;
            fs::rename(late.join("s-1"), base.join("aside4")).unwrap();
            fs::rename(base.join("aside3"), late.join("s-1")).unwrap();
        }
    });
    assert_eq!(count, 0);
}

#[test]
fn the_file_count_stops_at_the_depth_limit() {
    let lab = lab(1);
    let base = lab.sb.root.join("depth");
    let nest = |levels: usize| {
        let mut path = base.join(format!("n{levels}"));
        let root = path.clone();
        for level in 0..levels {
            path = path.join(format!("d{level}"));
        }
        fs::create_dir_all(&path).unwrap();
        fs::write(path.join("leaf"), b"x").unwrap();
        root
    };
    // Within the limit, and past it.
    assert_eq!(prune::file_count(&nest(30)), 1);
    assert_eq!(prune::file_count(&nest(40)), 0);
}

#[test]
fn a_candidate_that_cannot_be_measured_leaves_the_whole_target_alone() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    // A second, normal candidate beside the unmeasurable one.
    fs::create_dir_all(t.join("debug/incremental/w-2def/s-y")).unwrap();
    fs::write(t.join("debug/incremental/w-2def/s-y/f.bin"), b"x").unwrap();
    let mut deep = t.join("debug/incremental/w-1abc");
    for level in 0..40 {
        deep = deep.join(format!("d{level}"));
    }
    fs::create_dir_all(&deep).unwrap();
    let plan = sweep_plan(&lab, &sweep_cfg(&lab, 0, 0), &t);
    let cand = t.join("debug/incremental/w-1abc");
    // Nothing is planned for the target, the normal candidate included
    // (as main does when it sees an oversized file).
    assert!(plan.items.is_empty(), "{:?}", plan.items);
    assert!(
        matches!(&plan.action, Action::Nothing { reason } if reason.contains("left alone")),
        "{:?}",
        plan.action
    );
    assert!(
        plan.refused.iter().any(|r| r.path.starts_with(&cand)
            && r.path != cand
            && r.reason.contains("deeper than 32 levels")),
        "the failing path and cause: {:?}",
        plan.refused
    );
}

#[test]
fn a_dir_that_cannot_be_read_is_refused_with_its_reason_and_leaves_the_target_alone() {
    use std::os::unix::fs::PermissionsExt as _;
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    let closed = t.join("doc");
    fs::create_dir_all(&closed).unwrap();
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o000)).unwrap();
    let plan = sweep_plan(&lab, &sweep_cfg(&lab, 0, 0), &t);
    fs::set_permissions(&closed, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(plan.items.is_empty(), "{:?}", plan.items);
    assert!(
        plan.refused
            .iter()
            .any(|r| r.reason.starts_with("walk ") && r.reason.contains("doc")),
        "{:?}",
        plan.refused
    );
    assert!(
        matches!(&plan.action, Action::Nothing { reason }
            if reason.starts_with("left alone: ") && reason.contains("doc")
                && !reason.contains("unmanaged")),
        "{:?}",
        plan.action
    );
}

fn limit_open_files(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt as _;
    // SAFETY: only `setrlimit` runs between fork and exec.
    unsafe {
        cmd.pre_exec(|| {
            let limit = libc::rlimit {
                rlim_cur: 64,
                rlim_max: 64,
            };
            if libc::setrlimit(libc::RLIMIT_NOFILE, &limit) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
}

#[test]
fn the_sweep_walk_holds_only_the_dirs_that_hold_incremental_data() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    // Many dirs at the first and the second level that hold no `incremental`
    // dir.
    for n in 0..120 {
        fs::create_dir_all(t.join(format!("doc/crate{n}"))).unwrap();
        fs::create_dir_all(t.join(format!("other{n}/sub"))).unwrap();
    }
    write_sweep_config(&lab, 0);
    let mut cmd = lab.sb.command(common::FERRIC);
    cmd.args(["prune", "--incremental", "--json"])
        .stdout(std::process::Stdio::piped());
    limit_open_files(&mut cmd);
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let plan = report["plans"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["target"] == t.to_str().unwrap())
        .unwrap();
    assert!(
        plan["items"].as_array().is_some_and(|i| !i.is_empty()),
        "{plan}"
    );
    assert!(
        !plan["refused"].to_string().contains("could not be"),
        "{plan}"
    );
}

/// The JSON plan of the lab's target `t` from `ferric prune --incremental`
/// with the fault `fault` injected (debug builds).
fn plan_with_fault(lab: &Lab, t: &Path, fault: &str) -> serde_json::Value {
    write_sweep_config(lab, 0);
    plan_json(lab, t, fault)
}

/// As [`plan_with_fault`], with the `[prune]` settings in `prune_section`
/// (the managed root is the lab's, deletion is on).
fn plan_with_config(lab: &Lab, t: &Path, fault: &str, prune_section: &str) -> serde_json::Value {
    lab.sb.config(&format!(
        "managed_roots = [\"{}\"]\n[prune]\n{prune_section}\nincremental_delete = true\n",
        lab.sb.root.join("wt").display()
    ));
    plan_json(lab, t, fault)
}

fn plan_json(lab: &Lab, t: &Path, fault: &str) -> serde_json::Value {
    let out = lab
        .sb
        .command(common::FERRIC)
        .args(["prune", "--incremental", "--json"])
        .env("FERRIC_TEST_FAULT", fault)
        .stdout(std::process::Stdio::piped())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    report["plans"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["target"] == t.to_str().unwrap())
        .unwrap_or_else(|| panic!("no plan: {report}"))
        .clone()
}

/// A failure of the descriptor-anchored walk at `site` leaves the whole
/// target alone (a sibling candidate too), and the refused path says why.
fn walk_failure_leaves_the_target_alone(site: &str, reason: &str) {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    fs::create_dir_all(t.join("debug/incremental/w-2def/s-y")).unwrap();
    fs::write(t.join("debug/incremental/w-2def/s-y/f.bin"), b"x").unwrap();
    let plan = plan_with_fault(&lab, &t, site);
    assert!(
        plan["items"].as_array().is_some_and(Vec::is_empty),
        "{plan}"
    );
    assert!(plan["action"].to_string().contains("left alone:"), "{plan}");
    let refused = plan["refused"].as_array().unwrap();
    assert!(
        refused.iter().any(|r| {
            let text = r["reason"].as_str().unwrap_or("");
            text.contains(reason) && text.contains(site)
        }),
        "{plan}"
    );
    // The real failure is the reason of the plan, and no candidate that the
    // walk never reached is reported as a generic "not found".
    assert!(plan["action"].to_string().contains(site), "{plan}");
    assert!(
        !plan["refused"]
            .to_string()
            .contains("not found by the descriptor-anchored walk"),
        "{plan}"
    );
    // Control: without the fault, both candidates are planned.
    let plain = plan_with_fault(&lab, &t, "none");
    assert_eq!(plain["items"].as_array().map(Vec::len), Some(2), "{plain}");
}

#[test]
fn a_failed_target_open_leaves_the_target_alone_and_says_why() {
    walk_failure_leaves_the_target_alone("sweep-walk-target", "could not be opened");
}

#[test]
fn a_failed_listing_leaves_the_target_alone_and_says_why() {
    walk_failure_leaves_the_target_alone("sweep-walk-list", "could not be listed");
}

#[test]
fn a_failed_stat_leaves_the_target_alone_and_says_why() {
    walk_failure_leaves_the_target_alone("sweep-walk-stat", "could not be read");
}

#[test]
fn a_failed_probe_leaves_the_target_alone_and_says_why() {
    walk_failure_leaves_the_target_alone("sweep-walk-probe", "could not be read");
}

#[test]
fn a_failed_open_leaves_the_target_alone_and_says_why() {
    walk_failure_leaves_the_target_alone("sweep-walk-open", "could not be opened");
}

#[test]
fn a_vanished_entry_leaves_the_target_alone() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    let plan = plan_with_fault(&lab, &t, "sweep-walk-gone");
    assert!(
        plan["items"].as_array().is_some_and(Vec::is_empty),
        "{plan}"
    );
    assert!(
        plan["refused"]
            .to_string()
            .contains("vanished while it was planned"),
        "{plan}"
    );
}

#[test]
fn a_walk_that_is_too_large_leaves_the_target_alone_with_the_real_reason() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    let plan = plan_with_fault(&lab, &t, "walk-too-large");
    let action = plan["action"].to_string();
    assert!(
        action.contains("left alone: ")
            && action.contains(t.to_str().unwrap())
            && action.contains(": walk-too-large"),
        "{plan}"
    );
    assert!(
        plan["refused"].to_string().contains("walk-too-large"),
        "{plan}"
    );
}

#[test]
fn a_target_that_main_vetoes_stays_vetoed() {
    use std::io::Write as _;
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    // Main takes any dashed name as a triple: a file over the batch cap under
    // it vetoes the whole target. The descriptor walk does not take the
    // layout, but the veto stays.
    let big = t.join("x86_64-not-a-target/debug");
    fs::create_dir_all(big.join(".fingerprint")).unwrap();
    fs::create_dir_all(big.join("build")).unwrap();
    fs::create_dir_all(big.join("incremental/big-abcd/s")).unwrap();
    let mut file = fs::File::create(big.join("incremental/big-abcd/s/f.bin")).unwrap();
    let chunk = vec![0xabu8; 4 << 20];
    for _ in 0..257 {
        file.write_all(&chunk).unwrap();
    }
    file.sync_all().unwrap();
    drop(file);
    let mut cfg = sweep_cfg(&lab, 0, 20);
    cfg.prune.incremental_batch_gib = 1;
    let plan = sweep_plan(&lab, &cfg, &t);
    assert!(plan.items.is_empty(), "{:?}", plan.items);
    assert!(
        matches!(&plan.action, Action::Nothing { reason } if reason.contains("larger than a batch")),
        "{:?}",
        plan.action
    );
    // Control: without the big file, the normal candidate is planned.
    fs::remove_dir_all(big.join("incremental/big-abcd")).unwrap();
    let plan = sweep_plan(&lab, &cfg, &t);
    assert_eq!(plan.action, Action::Trim, "{:?}", plan.action);
}

/// A failure at the nested level of a measure keeps its exact path and
/// cause, and leaves the whole target alone.
fn measure_failure_keeps_path_and_cause(site: &str, cause: &str, below: usize) {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    fs::create_dir_all(t.join("debug/incremental/w-2def/s-y")).unwrap();
    fs::write(t.join("debug/incremental/w-2def/s-y/f.bin"), b"x").unwrap();
    let plan = plan_with_fault(&lab, &t, site);
    assert!(
        plan["items"].as_array().is_some_and(Vec::is_empty),
        "{plan}"
    );
    let cand = t.join("debug/incremental/w-1abc");
    let cand2 = t.join("debug/incremental/w-2def");
    let refused = plan["refused"].as_array().unwrap();
    assert!(
        refused.iter().any(|r| {
            let path = r["path"].as_str().unwrap_or("");
            let text = r["reason"].as_str().unwrap_or("");
            let depth = |c: &Path| {
                Path::new(path)
                    .strip_prefix(c)
                    .ok()
                    .map(|rest| rest.components().count())
            };
            (depth(&cand).or_else(|| depth(&cand2))).is_some_and(|d| d >= below)
                && text.contains(cause)
                && text.contains(site)
        }),
        "{plan}"
    );
    assert!(
        plan["action"].to_string().contains("left alone: "),
        "{plan}"
    );
}

#[test]
fn a_nested_open_failure_keeps_its_path_and_cause() {
    measure_failure_keeps_path_and_cause("sweep-measure-open", "could not be opened", 1);
}

#[test]
fn a_nested_list_failure_keeps_its_path_and_cause() {
    measure_failure_keeps_path_and_cause("sweep-measure-list", "could not be listed", 1);
}

#[test]
fn a_nested_stat_failure_keeps_its_path_and_cause() {
    measure_failure_keeps_path_and_cause("sweep-measure-stat", "could not be read", 2);
}

#[test]
fn a_listed_inode_that_changed_leaves_the_whole_target_alone() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    fs::create_dir_all(t.join("debug/incremental/w-2def/s-y")).unwrap();
    fs::write(t.join("debug/incremental/w-2def/s-y/f.bin"), b"x").unwrap();
    let plan = plan_with_fault(&lab, &t, "sweep-walk-ino");
    assert!(
        plan["items"].as_array().is_some_and(Vec::is_empty),
        "{plan}"
    );
    assert!(
        plan["action"].to_string().contains("left alone: "),
        "{plan}"
    );
    assert!(
        plan["refused"]
            .to_string()
            .contains("replaced while it was planned"),
        "{plan}"
    );
    assert!(
        !plan["refused"]
            .to_string()
            .contains("not found by the descriptor-anchored walk"),
        "{plan}"
    );
}

#[test]
fn an_identity_that_differs_between_the_two_walks_leaves_the_whole_target_alone() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    fs::create_dir_all(t.join("debug/incremental/w-2def/s-y")).unwrap();
    fs::write(t.join("debug/incremental/w-2def/s-y/f.bin"), b"x").unwrap();
    // Only the first candidate that the walk measures gets another identity:
    // its sibling must not stay selected.
    let plan = plan_with_fault(&lab, &t, "sweep-walk-ids#1");
    assert!(
        plan["items"].as_array().is_some_and(Vec::is_empty),
        "{plan}"
    );
    assert!(
        plan["action"].to_string().contains("left alone: "),
        "{plan}"
    );
    assert!(
        plan["refused"]
            .to_string()
            .contains("changed between the two walks"),
        "{plan}"
    );
}

#[test]
fn a_marker_that_only_the_second_walk_sees_leaves_the_whole_target_alone() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    // A candidate under a built-in target name, and a normal sibling.
    let triple = t.join("x86_64-unknown-linux-gnu/debug");
    fs::create_dir_all(triple.join(".fingerprint")).unwrap();
    fs::create_dir_all(triple.join("build")).unwrap();
    fs::create_dir_all(triple.join("incremental/w-3ghi/s")).unwrap();
    fs::write(triple.join("incremental/w-3ghi/s/f.bin"), b"x").unwrap();
    // Control: both are planned.
    let plain = plan_with_fault(&lab, &t, "none");
    assert_eq!(plain["items"].as_array().map(Vec::len), Some(2), "{plain}");
    // A target-root marker that appears after main's walk (here: injected in
    // the second walk only) is a disagreement, not a plain exclusion.
    let plan = plan_with_fault(&lab, &t, "sweep-walk-marker");
    assert!(
        plan["items"].as_array().is_some_and(Vec::is_empty),
        "{plan}"
    );
    // The plan's reason names the candidate and the marker reason.
    let action = plan["action"].to_string();
    let cand = triple.join("incremental/w-3ghi");
    assert!(action.contains("left alone: "), "{plan}");
    assert!(action.contains(cand.to_str().unwrap()), "{plan}");
    assert!(action.contains("a target root of its own"), "{plan}");
    assert!(
        plan["refused"].as_array().unwrap().iter().any(|r| {
            r["path"] == cand.to_str().unwrap()
                && r["reason"]
                    .as_str()
                    .is_some_and(|text| text.contains("a target root of its own"))
        }),
        "{plan}"
    );
}

#[test]
fn a_failure_at_the_candidate_itself_keeps_its_path_and_cause() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    let cand = t.join("debug/incremental/w-1abc");
    let plan = plan_with_fault(&lab, &t, "sweep-candidate-open");
    assert!(
        plan["items"].as_array().is_some_and(Vec::is_empty),
        "{plan}"
    );
    let refused = plan["refused"].as_array().unwrap();
    assert!(
        refused.iter().any(|r| r["path"] == cand.to_str().unwrap()
            && r["reason"]
                .as_str()
                .is_some_and(|text| text.contains("could not be opened")
                    && text.contains("sweep-candidate-open"))),
        "{plan}"
    );
    assert!(
        !plan["refused"]
            .to_string()
            .contains("not found by the descriptor-anchored walk"),
        "{plan}"
    );
    assert!(
        plan["action"]
            .to_string()
            .contains(&format!("left alone: {}", cand.display())),
        "{plan}"
    );
}

#[test]
fn a_candidate_that_only_main_found_leaves_the_whole_target_alone() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    fs::create_dir_all(t.join("debug/incremental/w-2def/s-y")).unwrap();
    fs::write(t.join("debug/incremental/w-2def/s-y/f.bin"), b"x").unwrap();
    // The walk does not report its first candidate: the two walks disagree,
    // so the sibling must not stay selected.
    let plan = plan_with_fault(&lab, &t, "sweep-walk-skip#1");
    assert!(
        plan["items"].as_array().is_some_and(Vec::is_empty),
        "{plan}"
    );
    assert!(
        plan["action"].to_string().contains("left alone: "),
        "{plan}"
    );
    assert!(
        plan["refused"]
            .to_string()
            .contains("not found by the descriptor-anchored walk"),
        "{plan}"
    );
}

#[test]
fn the_text_report_escapes_control_characters_in_paths() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let profile = t.join("dbg\u{1b}[2Jx");
    fs::create_dir_all(profile.join(".fingerprint")).unwrap();
    fs::create_dir_all(profile.join("build")).unwrap();
    fs::create_dir_all(profile.join("incremental/w-1abc/s-x")).unwrap();
    fs::write(profile.join("incremental/w-1abc/s-x/f.bin"), b"x").unwrap();
    fs::create_dir_all(profile.join("incremental/bad\u{1b}[31mname")).unwrap();
    write_sweep_config(&lab, 0);
    let out = lab
        .sb
        .command(common::FERRIC)
        .args(["prune", "--incremental"])
        .stdout(std::process::Stdio::piped())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    assert!(text.contains("Nothing will be deleted"));
    assert!(!text.contains('\u{1b}'), "{text:?}");
    let lines: Vec<&str> = text.lines().filter(|l| l.contains("dbg")).collect();
    assert!(
        lines
            .iter()
            .any(|l| l.contains("candidate") && l.contains("\\u{1b}")),
        "{text}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.contains("refused") && l.contains("\\u{1b}")),
        "{text}"
    );
}

#[test]
fn the_plan_and_the_event_show_each_candidates_files() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    let plan = sweep_plan(&lab, &sweep_cfg(&lab, 0, 0), &t);
    let item = plan
        .items
        .iter()
        .find(|i| i.path == t.join("debug/incremental/w-1abc"))
        .unwrap_or_else(|| panic!("{:?}", plan.items));
    assert_eq!(item.files, Some(1));
    // The background event.
    lab.sb.config(&format!(
        "managed_roots = [\"{}\"]\n[prune]\nincremental_idle_hours = 0\n",
        lab.sb.root.join("wt").display()
    ));
    plan_only_worker(&lab);
    let plans = w0_plans(&lab);
    assert!(plans[0].contains("\"files\":1"), "{plans:?}");
}

#[test]
fn dry_run_plans_show_only_fixed_held_causes_and_the_clear_steps() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let id = lab.id(&lab.target(0));
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.state = "trimming".to_owned();
    entry.pending = Some(ferric::target::Pending::Sweeping {
        items: Vec::new(),
        ids: Vec::new(),
        held: Some("private path and system error".to_owned()),
        causes: vec![
            "parent_not_synced".to_owned(),
            "name_taken".to_owned(),
            "unknown cause".to_owned(),
            "name_taken".to_owned(),
        ],
    });
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());

    let expected = "state trimming; held: name_taken (2), parent_not_synced (1). \
                    See \"Clearing a held record\" in docs/pruning.md.";
    let path = entry.target.to_string_lossy();
    let check = |reason: &serde_json::Value| {
        let text = reason.as_str().unwrap();
        assert!(!text.contains(path.as_ref()), "{text}");
        assert_eq!(text, expected);
    };
    for args in [&[][..], &["--incremental"][..]] {
        let mut pruner = prune_cli(&lab, "live", args, &[]);
        assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
        let report: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
        check(&report["plans"][0]["action"]["reason"]);
    }
    let events = event_lines(&lab, "prune.incremental_plan");
    let event: serde_json::Value = serde_json::from_str(events.last().unwrap()).unwrap();
    check(&event["action"]["reason"]);
}

#[test]
fn forget_refuses_a_registration_that_records_another_target() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let home = lab.sb.home();
    let id = lab.id(&t);
    let mut other = ferric::target::entry(&home, &id).unwrap();
    other.target = PathBuf::from("/elsewhere/target");
    write_entry(&home, &id, &serde_json::to_vec(&other).unwrap());
    let result = ferric::target::forget(&home, &t);
    assert!(result.is_err(), "{result:?}");
    let kept = ferric::target::entry(&home, &id).expect("the registration was removed");
    assert_eq!(kept.target, PathBuf::from("/elsewhere/target"));
}

#[test]
fn forget_removes_nothing_when_the_registration_is_replaced_while_it_runs() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let home = lab.sb.home();
    let id = lab.id(&t);
    let pauses = lab.sb.root.join("pauses-forget");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("targets.forget-checked:{}", pauses.display());
    let mut cmd = lab.sb.command(common::FERRIC);
    cmd.args(["targets", "forget"])
        .arg(&t)
        .env("FERRIC_TEST_PAUSE", &spec);
    let mut forget = Supervised::spawn(cmd);
    assert!(reached(&pauses, "targets.forget-checked"));
    // Another writer replaces the registration (a new file) after the check.
    let mut newer = ferric::target::entry(&home, &id).unwrap();
    newer.last_command = "a newer registration".to_owned();
    write_entry(&home, &id, &serde_json::to_vec(&newer).unwrap());
    go(&pauses, "targets.forget-checked");
    assert_ne!(forget.wait(), Some(0), "{}", forget.stderr());
    let kept = ferric::target::entry(&home, &id).expect("the newer registration was removed");
    assert_eq!(kept.last_command, "a newer registration");
}

#[test]
fn forget_refuses_while_a_build_holds_the_lease_of_the_target() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let home = lab.sb.home();
    let id = lab.id(&t);
    let _lease = ferric::lease::try_exclusive(&home, &id).unwrap().unwrap();
    let mut cmd = lab.sb.command(common::FERRIC);
    cmd.args(["targets", "forget"]).arg(&t);
    let mut forget = Supervised::spawn(cmd);
    assert_ne!(forget.wait(), Some(0), "{}", forget.stderr());
    let error = forget.stderr();
    assert!(
        error.contains("the lease of this target is busy"),
        "{error}"
    );
    assert!(
        ferric::target::entry(&home, &id).is_some(),
        "the registration was removed while a lease was held"
    );
}

#[test]
fn forget_checks_the_recorded_target_even_when_the_record_cannot_be_decoded() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let home = lab.sb.home();
    let id = lab.id(&t);
    // A record of another shape (a newer ferric's): it has a target and no
    // other field that this build knows.
    write_entry(
        &home,
        &id,
        br#"{"target":"/elsewhere/target","kind":"from a newer ferric"}"#,
    );
    let result = ferric::target::forget(&home, &t);
    assert!(result.is_err(), "{result:?}");
    assert!(
        home.targets_dir().join(format!("{id}.json")).exists(),
        "the registration was removed"
    );
}

#[test]
fn concurrent_forget_reports_already_gone_for_second_caller() {
    check_concurrent_forget(false);
}

#[test]
fn concurrent_forget_reports_already_gone_while_the_lease_is_busy() {
    check_concurrent_forget(true);
}

fn check_concurrent_forget(hold_lease: bool) {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let home = lab.sb.home();
    let id = lab.id(&t);
    let pauses = lab.sb.root.join("pauses-double-forget");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("targets.forget-before-lease:{}", pauses.display());
    let mut second_cmd = lab.sb.command(common::FERRIC);
    second_cmd
        .args(["targets", "forget"])
        .arg(&t)
        .stdout(std::process::Stdio::piped())
        .env("FERRIC_TEST_PAUSE", &spec);
    let mut second = Supervised::spawn(second_cmd);
    assert!(reached(&pauses, "targets.forget-before-lease"));

    let mut first_cmd = lab.sb.command(common::FERRIC);
    first_cmd
        .args(["targets", "forget"])
        .arg(&t)
        .stdout(std::process::Stdio::piped());
    let mut first = Supervised::spawn(first_cmd);
    let status = first.wait();
    let _lease = hold_lease.then(|| ferric::lease::try_exclusive(&home, &id).unwrap().unwrap());
    go(&pauses, "targets.forget-before-lease");
    assert_eq!(second.wait(), Some(0), "{}", second.stderr());
    assert_eq!(status, Some(0), "{}", first.stderr());
    let first_out = first.stdout();
    assert!(
        first_out.contains("forgot the registration of"),
        "{first_out}"
    );

    let second_out = second.stdout();
    assert!(
        second_out.contains("has no registration"),
        "expected already-gone output, got: {second_out}"
    );
    assert!(
        !second_out.contains("forgot the registration of"),
        "second caller must not claim removal: {second_out}"
    );
    assert!(ferric::target::entry(&home, &id).is_none());
}

/// The events of `kind` that the run wrote.
fn event_lines(lab: &Lab, kind: &str) -> Vec<String> {
    fs::read_to_string(lab.sb.home().events_path())
        .unwrap_or_default()
        .lines()
        .filter(|l| l.contains(&format!("\"kind\":\"{kind}\"")))
        .map(str::to_owned)
        .collect()
}
