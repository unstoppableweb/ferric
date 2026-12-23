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
#[ignore = "requires removal"]
fn a_surplus_target_is_deleted_and_its_entry_says_so() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let hints = lab.hints(&[(&lab.worktrees[0], "surplus")]);
    let cfg = lab.cfg();
    let plan = lab.plan_for(&cfg, Some(&hints), &t);
    let outcome = prune::apply(&lab.sb.home(), &cfg, Some(&hints), &plan, &idle);
    assert!(matches!(outcome, Outcome::Done { .. }), "{outcome:?}");
    assert!(!t.exists(), "the target is still there");
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert_eq!(entry.state, "deleted");
    assert_eq!(entry.generation, 1);
    assert!(entry.pending.is_none(), "{:?}", entry.pending);
    // Nothing else in the worktree went.
    assert!(lab.worktrees[0].join("Cargo.toml").exists());
    let leftovers: Vec<_> = fs::read_dir(&lab.worktrees[0])
        .unwrap()
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().contains("ferric-removing"))
        .collect();
    assert!(leftovers.is_empty(), "an aside copy was left");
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
#[ignore = "requires removal"]
fn prune_checks_active_build_directories_and_reclaims_abandoned_claims() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let hints = lab.hints(&[(&lab.worktrees[0], "surplus")]);
    let cfg = lab.cfg();
    let home = lab.sb.home();
    let plan = lab.plan_for(&cfg, Some(&hints), &target);
    let other = lab.worktrees[0].join("custom");
    let id = lab.id(&other);
    let _other_lease = ferric::lease::shared(&home, &id, || {}).unwrap();
    let leases = ferric::fsat::Dir::open(&home.leases_dir()).unwrap();
    let held = leases
        .open_file(std::ffi::OsStr::new("output-0.claim"), libc::O_RDWR)
        .unwrap();
    held.try_lock().unwrap();
    let abandoned = leases
        .open_file(
            std::ffi::OsStr::new("output-1.claim"),
            libc::O_RDWR | libc::O_CREAT,
        )
        .unwrap();
    abandoned.try_lock().unwrap();
    drop(abandoned);
    let claims = serde_json::json!([
        {"slot":0,"id":id,"target":other,"build":target.join("bd")},
        {"slot":1,"id":lab.id(&target),"target":target,"build":lab.worktrees[0].join("old")}
    ]);
    let name = std::ffi::OsStr::new("outputs.json");
    leases
        .write_atomic(name, claims.to_string().as_bytes(), false)
        .unwrap();
    let before = ferric::target::list(&home);
    let outcome = prune::apply(&home, &cfg, Some(&hints), &plan, &idle);
    assert!(
        matches!(outcome, Outcome::Skipped { ref reason } if reason.contains("overlaps active output")),
        "prune missed an active build directory: {outcome:?}"
    );
    assert_eq!(ferric::target::list(&home), before);
    assert!(target.join("debug").is_dir());
    held.unlock().unwrap();
    drop(held);
    let outcome = prune::apply(&home, &cfg, Some(&hints), &plan, &idle);
    assert!(
        !target.exists(),
        "abandoned claim blocked prune: {outcome:?}"
    );
    let text = leases.read_text(name).unwrap().unwrap();
    assert!(!text.contains(&id));
    let rows: Vec<serde_json::Value> = serde_json::from_str(&text).unwrap();
    assert_eq!(rows.len(), 1, "prune retained abandoned same-target claims");
    assert_eq!(rows[0]["id"], lab.id(&target));
    assert!(rows[0]["build"].is_null());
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

#[test]
#[ignore = "requires removal"]
fn a_trim_removal_lock_is_checked_before_the_target_lease() {
    let lab = lab(1);
    let target = cleanup_copies(&lab, false, 1);
    let home = lab.sb.home();
    let id = lab.id(&target);
    let hints = lab.hints(&[(&lab.worktrees[0], "live")]);
    let cfg = lab.cfg();
    let plan = lab.plan_for(&cfg, Some(&hints), &target);
    assert_eq!(plan.action, Action::Trim);
    let lock = ferric::lease::try_trim_removal(&home, &id)
        .unwrap()
        .unwrap();
    let lease = ferric::lease::shared(&home, &id, || {}).unwrap();
    let outcome = prune::apply(&home, &cfg, Some(&hints), &plan, &idle);
    assert_eq!(outcome, trim_busy(), "removal precedes the target lease");
    lease.unlock().unwrap();
    lock.unlock().unwrap();
    drop((lease, lock));
    let outcome = prune::apply(&home, &cfg, Some(&hints), &plan, &idle);
    assert!(matches!(outcome, Outcome::Done { .. }), "{outcome:?}");
}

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
#[ignore = "requires removal"]
fn trim_removal_locks_are_independent_per_target() {
    let lab = lab(2);
    let first = cleanup_copies(&lab, false, 1);
    lab.build(1);
    let second = lab.target(1);
    fs::write(second.join("debug/deps/gone.dsym.tar"), b"copy").unwrap();
    let home = lab.sb.home();
    let _lock = ferric::lease::try_trim_removal(&home, &lab.id(&first))
        .unwrap()
        .unwrap();
    let hints = lab.hints(&[(&lab.worktrees[1], "live")]);
    let cfg = lab.cfg();
    let plan = lab.plan_for(&cfg, Some(&hints), &second);
    assert_eq!(plan.action, Action::Trim);
    let outcome = prune::apply(&home, &cfg, Some(&hints), &plan, &idle);
    assert!(matches!(outcome, Outcome::Done { .. }), "{outcome:?}");
    assert!(first.join("debug/deps/gone-0.dsym.tar").is_file());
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
#[ignore = "requires removal"]
fn a_trim_removal_lock_io_error_is_not_contention() {
    let lab = lab(1);
    let target = cleanup_copies(&lab, true, 1);
    let unchanged = unchanged_registration(&lab, &target);
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[("FERRIC_TEST_FAULT", "trim-lock-error")],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
    let outcome = &report["leftovers"][0]["outcome"];
    assert_eq!(outcome["result"], "failed", "lock I/O must fail the pass");
    assert_eq!(outcome["error"], "trim removal lock: trim lock I/O error");
    unchanged();
    assert!(
        target
            .join("debug/deps/.gone-0.dsym.tar.ferric-trim-1-0")
            .is_file()
    );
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
#[ignore = "requires removal"]
fn a_cargo_lock_that_appears_after_the_scan_stops_the_trim() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 1);
    // A profile directory with no lock when the trim scans it.
    fs::create_dir_all(t.join("release")).unwrap();
    write_sweep_config(&lab, 0);
    let report = sweep_with_pause(&lab, "prune.deep-check", &|| {
        fs::write(t.join("release/.cargo-lock"), []).unwrap();
    });
    assert!(report.contains("appeared after the scan"), "{report}");
    assert_sweep_left_whole(&lab, &t, &all, &report);
}

#[test]
#[ignore = "requires removal"]
fn a_held_cargo_lock_that_is_replaced_after_the_scan_stops_the_trim() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fs::write(t.join("debug/.cargo-lock"), []).unwrap();
    let all = pass_target(&t, &["debug"], 1);
    write_sweep_config(&lab, 0);
    // Another file takes the name of a lock that the trim holds.
    let report = sweep_with_pause(&lab, "prune.deep-check", &|| {
        fs::remove_file(t.join("debug/.cargo-lock")).unwrap();
        fs::write(t.join("debug/.cargo-lock"), []).unwrap();
    });
    assert!(report.contains("changed after the scan"), "{report}");
    assert_sweep_left_whole(&lab, &t, &all, &report);
}

#[test]
#[ignore = "requires removal"]
fn a_held_cargo_lock_that_is_replaced_after_the_renames_puts_the_trim_back() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fs::write(t.join("debug/.cargo-lock"), []).unwrap();
    let all = pass_target(&t, &["debug"], 2);
    write_sweep_config(&lab, 0);
    // The items are renamed aside. Then another file takes the name of a lock
    // that the trim holds: the copies go back, nothing is deleted.
    let report = sweep_with_pause(&lab, "prune.trim-renamed", &|| {
        fs::remove_file(t.join("debug/.cargo-lock")).unwrap();
        fs::write(t.join("debug/.cargo-lock"), []).unwrap();
    });
    assert_sweep_left_whole(&lab, &t, &all, &report);
    assert!(report.contains("put back"), "{report}");
    assert!(report.contains("after the renames"), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn a_lock_in_a_directory_that_appears_after_the_renames_puts_the_trim_back() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    write_sweep_config(&lab, 0);
    let report = sweep_with_pause(&lab, "prune.trim-renamed", &|| {
        fs::create_dir_all(t.join("release")).unwrap();
        fs::write(t.join("release/.cargo-lock"), []).unwrap();
    });
    assert_sweep_left_whole(&lab, &t, &all, &report);
    assert!(report.contains("put back"), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn a_profile_that_appears_after_the_scan_with_a_lock_stops_the_trim() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 1);
    write_sweep_config(&lab, 0);
    // The profile directory did not exist when the trim scanned the target.
    let report = sweep_with_pause(&lab, "prune.deep-check", &|| {
        fs::create_dir_all(t.join("release")).unwrap();
        fs::write(t.join("release/.cargo-lock"), []).unwrap();
    });
    assert!(report.contains("appeared after the scan"), "{report}");
    assert_sweep_left_whole(&lab, &t, &all, &report);
}

#[test]
#[ignore = "requires removal"]
fn a_cargo_lock_that_changes_after_the_rename_puts_the_target_back() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fs::write(t.join("debug/.cargo-lock"), []).unwrap();
    let pauses = lab.sb.root.join("pauses-lock-swap");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.renamed:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&pauses, "prune.renamed"));
    // Another file under the lock's name in the renamed copy.
    let aside = aside_copy(&lab);
    fs::remove_file(aside.join("debug/.cargo-lock")).unwrap();
    fs::write(aside.join("debug/.cargo-lock"), []).unwrap();
    go(&pauses, "prune.renamed");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(t.join("debug").is_dir(), "{}", prune_out(&lab));
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert_eq!(entry.state, "active", "{}", prune_out(&lab));
    assert!(entry.pending.is_none(), "{:?}", entry.pending);
}

#[test]
#[ignore = "requires removal"]
fn a_profile_created_before_the_verify_of_the_renamed_copy_puts_the_target_back() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fs::write(t.join("debug/.cargo-lock"), []).unwrap();
    let pauses = lab.sb.root.join("pauses-new-profile");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.renamed:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&pauses, "prune.renamed"));
    // A profile directory, with a lock, that the first scan never saw.
    let aside = aside_copy(&lab);
    fs::create_dir_all(aside.join("release")).unwrap();
    fs::write(aside.join("release/.cargo-lock"), []).unwrap();
    go(&pauses, "prune.renamed");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(t.join("debug").is_dir(), "{}", prune_out(&lab));
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert_eq!(entry.state, "active", "{}", prune_out(&lab));
    assert!(entry.pending.is_none(), "{:?}", entry.pending);
}

#[test]
#[ignore = "requires removal"]
fn another_directory_at_the_aside_name_is_never_put_back_as_the_target() {
    for source in [false, true] {
        let lab = lab(1);
        lab.build(0);
        let t = lab.target(0);
        let pauses = lab.sb.root.join("pauses-other-aside");
        fs::create_dir_all(&pauses).unwrap();
        let spec = format!("prune.renamed:{}", pauses.display());
        let mut pruner = prune_cli(
            &lab,
            "surplus",
            &["--apply"],
            &[
                ("FERRIC_TEST_PAUSE", &spec),
                ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
            ],
        );
        assert!(reached(&pauses, "prune.renamed"));
        // Another directory takes the name of the renamed copy.
        let aside = aside_copy(&lab);
        let saved = lab.sb.root.join("saved-copy");
        fs::rename(&aside, &saved).unwrap();
        fs::create_dir(&aside).unwrap();
        fs::write(aside.join("other"), b"other").unwrap();
        if source {
            fs::write(aside.join("Cargo.toml"), b"[package]").unwrap();
        }
        go(&pauses, "prune.renamed");
        assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
        let report = prune_out(&lab);
        // It is not put back as the target: it stays for a person.
        assert!(!t.exists(), "source={source}: {report}");
        assert!(aside.join("other").is_file(), "source={source}: {report}");
        assert!(saved.is_dir(), "source={source}: {report}");
        let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
        assert_eq!(entry.state, "conflict", "source={source}: {report}");
    }
}

#[test]
#[ignore = "requires removal"]
fn another_directory_at_the_aside_name_after_the_checks_is_never_put_back_as_the_target() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    // A source file in the copy makes the check veto it.
    let pauses = lab.sb.root.join("pauses-other-aside-late");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.renamed:{0},prune.aside-vetoed:{0}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&pauses, "prune.renamed"));
    let aside = aside_copy(&lab);
    fs::write(aside.join("Cargo.toml"), b"[package]").unwrap();
    go(&pauses, "prune.renamed");
    assert!(reached(&pauses, "prune.aside-vetoed"));
    // Another directory takes the name of the copy after the checks.
    let saved = lab.sb.root.join("saved-copy-late");
    fs::rename(&aside, &saved).unwrap();
    fs::create_dir(&aside).unwrap();
    fs::write(aside.join("other"), b"other").unwrap();
    go(&pauses, "prune.aside-vetoed");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    // It is not put back as the target: it stays for a person.
    assert!(!t.exists(), "{report}");
    assert!(aside.join("other").is_file(), "{report}");
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert_eq!(entry.state, "conflict", "{report}");
}

#[test]
#[ignore = "requires removal"]
fn the_source_check_looks_in_the_directory_that_was_checked() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let pauses = lab.sb.root.join("pauses-source-check");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!(
        "prune.aside-identity-checked:{0},prune.unlocked:{0}",
        pauses.display()
    );
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&pauses, "prune.aside-identity-checked"));
    // The copy has a source file. Another directory takes its name.
    let aside = aside_copy(&lab);
    fs::write(aside.join("Cargo.toml"), b"[package]").unwrap();
    let saved = lab.sb.root.join("saved-original");
    fs::rename(&aside, &saved).unwrap();
    fs::create_dir(&aside).unwrap();
    fs::write(aside.join("other"), b"other").unwrap();
    go(&pauses, "prune.aside-identity-checked");
    // The copy is at its name again.
    let unlocked = pauses.join("prune.unlocked.reached");
    common::wait_until(Duration::from_secs(20), || {
        unlocked.exists() || pruner.exited().is_some()
    });
    if unlocked.exists() {
        fs::rename(&aside, lab.sb.root.join("saved-other")).unwrap();
        fs::rename(&saved, &aside).unwrap();
        go(&pauses, "prune.unlocked");
    }
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    // The copy with the source file is not deleted.
    assert!(
        aside.join("Cargo.toml").exists() || saved.join("Cargo.toml").exists(),
        "{report}"
    );
    assert!(!t.exists(), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn a_rename_that_cannot_be_made_durable_goes_back_before_the_locks_are_let_go() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let old = ferric::target::ids(&t).unwrap();
    let id = lab.id(&t);
    let home = lab.sb.home();
    fs::write(t.join("debug/.cargo-lock"), []).unwrap();
    let pauses = lab.sb.root.join("pauses-not-durable");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.aside-vetoed:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            (
                "FERRIC_TEST_FAULT",
                "procscan-skip-uninspectable,delete-rename-sync-error#1",
            ),
        ],
    );
    assert!(
        reached(&pauses, "prune.aside-vetoed"),
        "{}",
        prune_out(&lab)
    );
    // The copy is aside and is about to go back: the lease, Kache's lock and
    // the lock of the profile are all still held.
    assert!(
        ferric::lease::try_exclusive(&home, &id).is_ok_and(|lease| lease.is_none()),
        "the lease was let go"
    );
    fs::create_dir_all(home.kache_store()).unwrap();
    let kache = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(home.kache_store().join("target-use.lock"))
        .unwrap();
    assert!(
        matches!(kache.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
        "Kache's lock was let go"
    );
    let held = fs::File::open(aside_copy(&lab).join("debug/.cargo-lock")).unwrap();
    assert!(
        matches!(held.try_lock(), Err(std::fs::TryLockError::WouldBlock)),
        "the .cargo-lock was let go"
    );
    go(&pauses, "prune.aside-vetoed");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    // The copy is not deleted: it is back at the name of the target, and the
    // record is undone.
    assert_eq!(ferric::target::ids(&t), Some(old), "{report}");
    let entry = ferric::target::entry(&home, &id).unwrap();
    assert_eq!(entry.state, "active", "{report}");
    assert!(entry.pending.is_none(), "{:?}", entry.pending);
    assert!(report.contains("renamed_back"), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn a_leftover_copy_is_not_removed_before_the_worktree_directory_is_synced() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let t = lab.target(0);
    let id = lab.id(&t);
    let (dev, ino) = ferric::target::ids(&t).unwrap();
    let aside = lab.worktrees[0].join(".target.ferric-removing-recovery-1");
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.generation += 1;
    entry.state = "deleting".to_owned();
    entry.pending = Some(ferric::target::Pending::Deleting {
        aside: aside.clone(),
        dev,
        ino,
        generation: entry.generation,
        parent_ids: ferric::target::ids(&entry.worktree),
    });
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    fs::rename(&t, &aside).unwrap();
    // The directory sync of the worktree fails, once.
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[(
            "FERRIC_TEST_FAULT",
            "procscan-skip-uninspectable,recovery-worktree-sync-error#1",
        )],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    // The copy is not removed, and the record stays for a later pass.
    assert!(aside.join("debug").is_dir(), "{report}");
    assert!(
        ferric::target::entry(&home, &id).is_some_and(|entry| entry.pending.is_some()),
        "{report}"
    );
    assert!(report.contains("can't be synced"), "{report}");
}

fn whole_target_recovery_record(lab: &Lab) -> (PathBuf, PathBuf, ferric::target::Pending) {
    let home = lab.sb.home();
    let target = lab.target(0);
    let id = lab.id(&target);
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    let (dev, ino) = ferric::target::ids(&target).unwrap();
    let worktree = &lab.worktrees[0];
    let aside = worktree.join(".target.ferric-removing-1-1");
    entry.generation += 1;
    entry.state = "deleting".to_owned();
    let pending = ferric::target::Pending::Deleting {
        aside: aside.clone(),
        dev,
        ino,
        generation: entry.generation,
        parent_ids: ferric::target::ids(&entry.worktree),
    };
    entry.pending = Some(pending.clone());
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    fs::rename(&target, &aside).unwrap();
    (target, aside, pending)
}

#[test]
#[ignore = "requires removal"]
fn whole_target_recovery_checks_the_worktree_when_an_aside_is_missing() {
    let lab = lab(1);
    lab.build(0);
    let (target, aside, pending) = whole_target_recovery_record(&lab);
    let command = prune_command(&lab, "prune-out.json", "live", &["--apply"], &[]);
    let worktree = &lab.worktrees[0];
    let saved = lab.sb.root.join("saved-worktree");
    fs::rename(worktree, &saved).unwrap();
    let replacement = lab.sb.root.join("replacement-worktree");
    fs::create_dir(&replacement).unwrap();
    std::os::unix::fs::symlink(&replacement, worktree).unwrap();
    let mut pruner = Supervised::spawn(command);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(saved.join(aside.file_name().unwrap()).is_dir(), "{report}");
    assert_eq!(pending_of(&lab, &target), Some(pending), "{report}");
    let json: serde_json::Value = serde_json::from_str(&report).unwrap();
    let leftover = json["leftovers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["target"] == target.to_str().unwrap())
        .expect("missing recovery outcome for target");
    let outcome = &leftover["outcome"];
    assert_eq!(outcome["result"], "skipped", "{report}");
    assert!(
        outcome["reason"]
            .as_str()
            .is_some_and(|reason| reason.starts_with("its worktree can't be opened:")),
        "wrong worktree recovery reason: {report}"
    );
}

#[test]
#[ignore = "requires removal"]
fn whole_target_recovery_keeps_the_record_when_the_absence_sync_fails() {
    let lab = lab(1);
    lab.build(0);
    let (target, aside, pending) = whole_target_recovery_record(&lab);
    fs::rename(&aside, lab.sb.root.join("saved-aside")).unwrap();
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[("FERRIC_TEST_FAULT", "recovery-worktree-sync-error#1")],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert_eq!(pending_of(&lab, &target), Some(pending), "{report}");
    assert!(report.contains("can't be synced"), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn whole_target_recovery_checks_the_absent_name_at_clear() {
    let lab = lab(1);
    lab.build(0);
    let (target, aside, pending) = whole_target_recovery_record(&lab);
    let saved = lab.sb.root.join("saved-aside");
    fs::rename(&aside, &saved).unwrap();
    let pauses = lab.sb.root.join("pauses-whole-target-clear");
    fs::create_dir(&pauses).unwrap();
    let point = "prune.whole-recovery-before-clear";
    let spec = format!("{point}:{}", pauses.display());
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(reached(&pauses, point), "{}", prune_out(&lab));
    fs::rename(&saved, &aside).unwrap();
    go(&pauses, point);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert_eq!(pending_of(&lab, &target), Some(pending), "{report}");
    assert!(aside.join("debug").is_dir(), "{report}");
    let report: serde_json::Value = serde_json::from_str(&report).unwrap();
    let outcome = &report["leftovers"][0]["outcome"];
    assert_eq!(outcome["result"], "skipped");
    assert_eq!(
        outcome["reason"],
        "the aside's absence could not be confirmed"
    );
}

const UNCONFIRMED_RECORD: &str = "the record update could not be confirmed. \
    See \"The record of a trim (W1 to W4)\" in docs/pruning.md.";

const UNCONFIRMED_TRIM_CLAIM: &str = "the record update could not be confirmed. \
    Unpaced recovery checks the trim claim and leaves surviving copies in place; \
    do not delete or move its paths by hand";

#[test]
#[ignore = "requires removal"]
fn whole_target_recovery_distinguishes_a_changed_record_from_a_present_copy() {
    let lab = lab(1);
    lab.build(0);
    let (target, aside, _) = whole_target_recovery_record(&lab);
    fs::rename(&aside, lab.sb.root.join("saved-aside")).unwrap();
    let point = "prune.whole-recovery-before-clear";
    let (mut pruner, pauses) =
        pause_record_update(&lab, "live", point, "procscan-skip-uninspectable");
    let home = lab.sb.home();
    let id = lab.id(&target);
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.pending = Some(ferric::target::Pending::Conflict { aside });
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    go(&pauses, point);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
    let outcome = &report["leftovers"][0]["outcome"];
    assert_eq!(outcome["result"], "skipped");
    assert_eq!(outcome["reason"], "its record changed");
    assert_eq!(ferric::target::entry(&home, &id), Some(entry));
}

#[test]
#[ignore = "requires removal"]
fn recovery_skips_the_clear_when_the_registration_is_absent() {
    for trim in [false, true] {
        let lab = lab(1);
        lab.build(0);
        let (target, copy) = if trim {
            trim_claim_record(&lab, ".ferric-claim-v2-1111111111111111")
        } else {
            let (target, aside, _) = whole_target_recovery_record(&lab);
            (target, aside)
        };
        let (point, reason) = if trim {
            ("prune.recovery-record-clear", "The trim claim changed.")
        } else {
            ("prune.whole-recovery-before-clear", UNCONFIRMED_RECORD)
        };
        let saved = lab.sb.root.join("saved-copy");
        fs::rename(copy, &saved).unwrap();
        let (mut pruner, pauses) =
            pause_record_update(&lab, "live", point, "procscan-skip-uninspectable");
        let registry = ferric::fsat::Dir::open(&lab.sb.home().targets_dir()).unwrap();
        let name = format!("{}.json", lab.id(&target));
        registry
            .rename_new(name.as_ref(), "saved".as_ref())
            .unwrap();
        go(&pauses, point);
        assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
        let report: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
        let outcome = &report["leftovers"][0]["outcome"];
        assert_eq!(outcome["result"], "skipped", "{report}");
        assert_eq!(outcome["reason"], reason);
        assert_eq!(registry.ids(name.as_ref()).unwrap(), None);
        assert!(saved.is_dir());
    }
}

#[test]
#[ignore = "requires removal"]
fn whole_target_recovery_checks_the_worktree_before_removal() {
    let lab = lab(1);
    lab.build(0);
    let (target, aside, pending) = whole_target_recovery_record(&lab);
    let pauses = lab.sb.root.join("pauses-whole-target-recovery");
    fs::create_dir(&pauses).unwrap();
    let point = "prune.whole-recovery-before-git";
    let spec = format!("{point}:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&pauses, point), "{}", prune_out(&lab));
    let claim = match pending_of(&lab, &target) {
        Some(ferric::target::Pending::Claiming { claims, .. }) => claims[0].clone(),
        other => panic!("{other:?}"),
    };
    assert_claim_prefix(&claim.claimed, ".ferric-claim-");
    let saved = lab.sb.root.join("saved-worktree");
    fs::rename(&lab.worktrees[0], &saved).unwrap();
    fs::create_dir_all(&aside).unwrap();
    go(&pauses, point);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    let rel = claim.claimed.strip_prefix(&lab.worktrees[0]).unwrap();
    assert!(saved.join(rel).is_dir(), "{report}");
    assert!(aside.is_dir(), "{report}");
    assert_claiming(&lab, &target, &pending, &report);
    assert_eq!(events(&lab, "prune.gc"), 0, "{report}");
}

#[test]
#[ignore = "requires removal"]
fn whole_target_recovery_keeps_the_copy_when_the_mount_list_fails() {
    let lab = lab(1);
    lab.build(0);
    let (target, aside, pending) = whole_target_recovery_record(&lab);
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[(
            "FERRIC_TEST_FAULT",
            "procscan-skip-uninspectable,mount-list-error",
        )],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(aside.join("debug").is_dir(), "{report}");
    assert_eq!(pending_of(&lab, &target), Some(pending), "{report}");
    assert_eq!(events(&lab, "prune.gc"), 0, "{report}");
    assert!(report.contains("the mount list can't be read"), "{report}");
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

#[test]
#[ignore = "requires removal"]
fn an_in_use_copy_is_renamed_back_and_a_recreated_target_is_a_conflict() {
    let lab = lab(2);
    lab.build(0);
    lab.build(1);
    let cfg = lab.cfg();
    let home = lab.sb.home();
    let hints = lab.hints(&[
        (&lab.worktrees[0], "surplus"),
        (&lab.worktrees[1], "surplus"),
    ]);
    // w0: in use: renamed back.
    let t0 = lab.target(0);
    let busy = |_: &[&Path], _: bool| Ok(Some("a test process".to_owned()));
    let plan = lab.plan_for(&cfg, Some(&hints), &t0);
    let outcome = prune::apply(&home, &cfg, Some(&hints), &plan, &busy);
    assert!(
        matches!(outcome, Outcome::RenamedBack { .. }),
        "{outcome:?}"
    );
    assert!(t0.join("debug").is_dir());
    // w1: in use, and a cargo outside ferric recreated T meanwhile: the
    // copy stays for a person, as a durable conflict, never finished.
    let t1 = lab.target(1);
    let recreate = |_: &[&Path], _: bool| {
        fs::create_dir_all(lab.target(1).join("debug")).unwrap();
        Ok(Some("a test process".to_owned()))
    };
    let plan = lab.plan_for(&cfg, Some(&hints), &t1);
    // The event log can't be written: the conflict stays durable anyway.
    let _ = fs::remove_file(home.events_path());
    fs::create_dir_all(home.events_path()).unwrap();
    let outcome = prune::apply(&home, &cfg, Some(&hints), &plan, &recreate);
    let Outcome::Conflict { aside } = outcome else {
        panic!("{outcome:?}");
    };
    assert!(aside.join("debug").is_dir(), "the in-use copy went");
    let entry = ferric::target::entry(&home, &lab.id(&t1)).unwrap();
    assert_eq!(entry.state, "conflict");
    let finished = prune::finish_leftovers(&home, &lab.cfg(), &Options::default(), &idle);
    assert!(finished.is_empty(), "a conflict was finished: {finished:?}");
    assert!(
        aside.join("debug").is_dir(),
        "a conflict's copy was deleted"
    );
    // A build keeps the conflict visible.
    lab.build(1);
    let entry = ferric::target::entry(&home, &lab.id(&t1)).unwrap();
    assert_eq!(entry.state, "conflict");
}

#[test]
#[ignore = "requires removal"]
fn two_pruners_delete_once() {
    // Two pruners at the same time: the first holds its locks (paused)
    // while the second runs its whole pass. Exactly one deletes.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let pauses = lab.sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.locked:{}", pauses.display());
    let mut first = prune_cli_to(
        &lab,
        "first.json",
        "surplus",
        &["--apply"],
        &[("FERRIC_TEST_PAUSE", &spec)],
    );
    assert!(
        reached(&pauses, "prune.locked"),
        "the first pruner never took its locks"
    );
    let mut second = prune_cli_to(&lab, "second.json", "surplus", &["--apply"], &[]);
    assert_eq!(second.wait(), Some(0), "{}", second.stderr());
    go(&pauses, "prune.locked");
    assert_eq!(first.wait(), Some(0), "{}", first.stderr());
    let out = |name: &str| fs::read_to_string(lab.sb.root.join(name)).unwrap_or_default();
    let dones = [out("first.json"), out("second.json")]
        .iter()
        .map(|o| o.matches("\"result\": \"done\"").count())
        .sum::<usize>();
    assert_eq!(
        dones,
        1,
        "first: {} second: {}",
        out("first.json"),
        out("second.json")
    );
    assert!(!t.exists());
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert_eq!(entry.generation, 1, "deleted twice");
}

#[test]
#[ignore = "requires removal"]
fn a_leftover_aside_is_finished_only_from_its_record() {
    let lab = lab(2);
    lab.build(0);
    lab.build(1);
    let home = lab.sb.home();
    // w0: a pruner died after renaming aside: the record names the copy.
    let t0 = lab.target(0);
    let id0 = lab.id(&t0);
    let mut entry = ferric::target::entry(&home, &id0).unwrap();
    let (dev, ino) = ferric::target::ids(&t0).unwrap();
    let aside = lab.worktrees[0].join(".target.ferric-removing-1-1");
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
        home.targets_dir().join(format!("{id0}.json")),
        serde_json::to_vec(&entry).unwrap(),
    )
    .unwrap();
    fs::rename(&t0, &aside).unwrap();
    // w1: a directory with a matching name but no record.
    let unrecorded = lab.worktrees[1].join(".target.ferric-removing-2-2");
    fs::create_dir_all(unrecorded.join("debug")).unwrap();
    // A copy whose dev and inode don't match its record is never deleted.
    let decoy = lab.worktrees[0].join(".decoy");
    fs::rename(&aside, &decoy).unwrap();
    fs::create_dir_all(aside.join("debug")).unwrap();
    let finished = prune::finish_leftovers(&home, &lab.cfg(), &Options::default(), &idle);
    assert!(
        aside.join("debug").is_dir(),
        "a copy that doesn't match its record was deleted: {finished:?}"
    );
    fs::remove_dir_all(&aside).unwrap();
    fs::rename(&decoy, &aside).unwrap();
    // Now it matches: finished, after the in-use checks.
    let busy = |_: &[&Path], _: bool| Ok(Some("a test process".to_owned()));
    let _ = prune::finish_leftovers(&home, &lab.cfg(), &Options::default(), &busy);
    assert!(aside.is_dir(), "an in-use leftover was deleted");
    let finished = prune::finish_leftovers(&home, &lab.cfg(), &Options::default(), &idle);
    assert!(
        !aside.exists(),
        "the recorded leftover wasn't finished: {finished:?}"
    );
    assert!(
        ferric::target::entry(&home, &id0)
            .unwrap()
            .pending
            .is_none()
    );
    assert!(
        unrecorded.join("debug").is_dir(),
        "a dir with no record was deleted"
    );
}

#[test]
#[ignore = "requires removal"]
fn a_trim_removes_only_aged_items() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let hints = lab.hints(&[(&lab.worktrees[0], "live")]);
    let cfg = lab.cfg();
    let old = t.join("debug/incremental/w-old");
    let new = t.join("debug/incremental/w-new");
    fs::create_dir_all(&old).unwrap();
    fs::create_dir_all(&new).unwrap();
    fs::write(old.join("x"), "x").unwrap();
    fs::write(new.join("x"), "x").unwrap();
    age(&old, 30);
    // A dSYM whose binary is gone.
    fs::create_dir_all(t.join("debug/deps/gone.dSYM")).unwrap();
    let plan = lab.plan_for(&cfg, Some(&hints), &t);
    assert_eq!(plan.action, Action::Trim);
    let outcome = prune::apply(&lab.sb.home(), &cfg, Some(&hints), &plan, &idle);
    assert!(matches!(outcome, Outcome::Done { .. }), "{outcome:?}");
    assert!(!old.exists(), "an aged incremental entry wasn't trimmed");
    assert!(
        new.join("x").exists(),
        "a fresh incremental entry was trimmed"
    );
    assert!(!t.join("debug/deps/gone.dSYM").exists());
    assert!(t.join("debug/deps").is_dir());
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

fn trim_item_event(lab: &Lab, item: &Path) -> serde_json::Value {
    fs::read_to_string(lab.sb.home().events_path())
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .find(|event| event["kind"] == "prune.action" && event["path"] == item.to_str().unwrap())
        .expect("the trim item action")
}

/// A process whose cwd is `dir`, killed on drop.
struct Squatter(std::process::Child);

impl Squatter {
    fn new(dir: &Path) -> Squatter {
        let child = std::process::Command::new("/bin/sleep")
            .arg("60")
            .current_dir(dir)
            .spawn()
            .unwrap();
        // It runs from `dir` once it has started.
        std::thread::sleep(Duration::from_millis(200));
        Squatter(child)
    }
}

impl Drop for Squatter {
    fn drop(&mut self) {
        let _ = ferric::sig::kill_child(&mut self.0);
        let _ = self.0.wait();
    }
}

#[test]
#[ignore = "requires removal"]
fn a_build_waiting_on_a_delete_is_admitted_again_into_a_fresh_target() {
    // The pruner holds the lease (paused after taking its locks). A build
    // of w0 begins admission and waits on the lease. The pruner deletes
    // the target. The build must notice (a new generation), release
    // everything and be admitted again, once, into a fresh target: the old
    // inode is never shared.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    // Marks the old directory: inode numbers can be reused at once (Linux).
    fs::write(t.join("old-target"), "").unwrap();
    let pauses = lab.sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let trace = lab.sb.root.join("trace");
    let spec = format!("prune.locked:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[("FERRIC_TEST_PAUSE", &spec)],
    );
    assert!(
        reached(&pauses, "prune.locked"),
        "the pruner never took its locks"
    );
    let mut build = lab.build_in(
        &lab.worktrees[0],
        &[("FERRIC_TEST_TRACE", trace.to_str().unwrap())],
    );
    assert!(
        common::wait_until(Duration::from_secs(20), || fs::read_to_string(&trace)
            .is_ok_and(|t| t.contains("lease.waiting"))),
        "the build never waited on the lease"
    );
    go(&pauses, "prune.locked");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert_eq!(build.wait(), Some(0), "{}", build.stderr());
    assert_eq!(
        events(&lab, "lease.restart"),
        1,
        "the build wasn't admitted again exactly once: {}",
        prune_out(&lab)
    );
    assert!(
        t.is_dir(),
        "the build made no fresh target: {}",
        prune_out(&lab)
    );
    assert!(
        !t.join("old-target").exists(),
        "the build used the deleted target: {}",
        prune_out(&lab)
    );
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert_eq!(
        entry.state, "active",
        "the build didn't set the entry back to active"
    );
    assert_eq!(entry.generation, 1);
}

#[test]
#[ignore = "requires removal"]
fn a_build_after_a_prune_is_admitted_at_once() {
    let lab = lab(1);
    lab.build(0);
    let mut pruner = prune_cli(&lab, "surplus", &["--apply"], &[]);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(!lab.target(0).exists(), "not deleted: {}", prune_out(&lab));
    lab.build(0);
    assert_eq!(events(&lab, "lease.restart"), 0);
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&lab.target(0))).unwrap();
    assert_eq!(entry.state, "active");
    assert_eq!(entry.generation, 1, "the generation wasn't kept");
}

#[test]
#[ignore = "requires removal"]
fn an_in_use_copy_is_renamed_back_before_a_waiting_build_sees_it() {
    // A process works inside the target. The pruner renames the target
    // aside, finds that process, and renames it back while it still holds
    // the lease: the build waiting on the lease never sees a half-state.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let old = ferric::target::ids(&t).unwrap();
    let _squatter = Squatter::new(&t.join("debug"));
    let pauses = lab.sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let trace = lab.sb.root.join("trace");
    let spec = format!("prune.locked:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[("FERRIC_TEST_PAUSE", &spec)],
    );
    assert!(reached(&pauses, "prune.locked"));
    let mut build = lab.build_in(
        &lab.worktrees[0],
        &[("FERRIC_TEST_TRACE", trace.to_str().unwrap())],
    );
    assert!(common::wait_until(Duration::from_secs(20), || {
        fs::read_to_string(&trace).is_ok_and(|t| t.contains("lease.waiting"))
    }));
    go(&pauses, "prune.locked");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert_eq!(build.wait(), Some(0), "{}", build.stderr());
    assert_eq!(
        ferric::target::ids(&t),
        Some(old),
        "the in-use target wasn't renamed back"
    );
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert_eq!(entry.state, "active");
    assert!(entry.pending.is_none());
}

#[test]
#[ignore = "requires removal"]
fn source_that_appears_in_the_aside_copy_stops_the_delete() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let pauses = lab.sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.renamed:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[("FERRIC_TEST_PAUSE", &spec)],
    );
    assert!(reached(&pauses, "prune.renamed"));
    let aside = fs::read_dir(&lab.worktrees[0])
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.to_string_lossy().contains("ferric-removing"))
        .expect("the aside copy");
    fs::create_dir_all(aside.join(".git")).unwrap();
    go(&pauses, "prune.renamed");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(
        t.join(".git").is_dir(),
        "a copy that held source wasn't renamed back"
    );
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

#[test]
#[ignore = "requires removal"]
fn leftover_recovery_honors_protection_and_sets_the_state() {
    let lab = lab(2);
    lab.build(0);
    lab.build(1);
    let home = lab.sb.home();
    // Each worktree: a pruner died after recording the delete. w0 renamed T
    // aside, w1 died before the rename.
    let mut asides = Vec::new();
    for i in 0..2 {
        let t = lab.target(i);
        let id = lab.id(&t);
        let mut entry = ferric::target::entry(&home, &id).unwrap();
        let (dev, ino) = ferric::target::ids(&t).unwrap();
        let aside = lab.worktrees[i].join(format!(".target.ferric-removing-{i}-1"));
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
        if i == 0 {
            fs::rename(&t, &aside).unwrap();
        }
        asides.push(aside);
    }
    // Protected now: recovery must not delete w0's copy.
    let mut cfg = lab.cfg();
    cfg.protected_roots = vec![lab.worktrees[0].clone()];
    let _ = prune::finish_leftovers(&home, &cfg, &Options::default(), &idle);
    assert!(asides[0].is_dir(), "recovery deleted a protected copy");
    // w1: no copy (the rename never happened): `active` again.
    let w1 = ferric::target::entry(&home, &lab.id(&lab.target(1))).unwrap();
    assert!(w1.pending.is_none());
    assert_eq!(
        w1.state, "active",
        "a delete that never renamed left `deleting`"
    );
    // Unprotected: w0's copy goes, and its state says `deleted`.
    let _ = prune::finish_leftovers(&home, &lab.cfg(), &Options::default(), &idle);
    assert!(!asides[0].exists());
    let w0 = ferric::target::entry(&home, &lab.id(&lab.target(0))).unwrap();
    assert!(w0.pending.is_none());
    assert_eq!(w0.state, "deleted", "recovery left `deleting`");
}

#[test]
#[ignore = "requires removal"]
fn a_parent_swapped_for_a_symlink_after_the_checks_never_redirects_a_trim() {
    // The trim has checked its items and recorded them. Then a process
    // replaces the item's parent directory with a symlink to an outside
    // directory holding an entry of the same name. The rename and delete
    // act on the directory that was checked, never on the outside one.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let inc = t.join("debug/incremental");
    fs::create_dir_all(inc.join("w-old")).unwrap();
    age(&inc, 30);
    let outside = lab.sb.root.join("outside");
    fs::create_dir_all(outside.join("w-old")).unwrap();
    fs::write(outside.join("w-old/keep"), "x").unwrap();
    let pauses = lab.sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.trim-renaming:{}", pauses.display());
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(
        reached(&pauses, "prune.trim-renaming"),
        "{}",
        prune_out(&lab)
    );
    fs::rename(&inc, t.join("debug/incremental-moved")).unwrap();
    std::os::unix::fs::symlink(&outside, &inc).unwrap();
    go(&pauses, "prune.trim-renaming");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(
        outside.join("w-old/keep").exists(),
        "a trim was redirected through a symlink: {}",
        prune_out(&lab)
    );
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_checks_each_aside_before_deletion() {
    for case in [
        "clean",
        "marker",
        "replacement",
        "old name taken",
        "over the limit",
        "no recorded identity",
    ] {
        let lab = lab(1);
        lab.build(0);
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
            items: vec![(original.clone(), aside.clone())],
            ids: vec![(case != "no recorded identity").then_some(recorded)],
        };
        let mut entry = ferric::target::entry(&home, &id).unwrap();
        entry.state = "trimming".to_owned();
        entry.pending = Some(pending.clone());
        write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());

        let marker = Path::new("nested").join(ferric::target::MARKER);
        if matches!(case, "marker" | "old name taken") {
            fs::write(aside.join(&marker), b"marker").unwrap();
        }
        if case == "replacement" {
            fs::rename(&aside, lab.sb.root.join("saved-copy")).unwrap();
            fs::create_dir(&aside).unwrap();
            fs::write(aside.join("foreign"), b"foreign").unwrap();
        }
        if case == "old name taken" {
            fs::create_dir(&original).unwrap();
            fs::write(original.join("new-data"), b"new").unwrap();
        }

        let limit: &[(&str, &str)] = if case == "over the limit" {
            &[("FERRIC_TEST_WORK_LIMIT", "1")]
        } else {
            &[]
        };
        let mut pruner = prune_cli(&lab, "live", &["--apply"], limit);
        assert_eq!(pruner.wait(), Some(0), "{case}: {}", pruner.stderr());
        let report: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
        let outcome = &report["leftovers"][0]["outcome"];
        let remaining = pending_of(&lab, &target);
        match case {
            "clean" => {
                assert_eq!(outcome["result"], "done", "{report}");
                assert!(!aside.exists());
                assert!(!original.exists());
                assert!(remaining.is_none());
            }
            "marker" => {
                // The copy holds a marker: it is not deleted, and it is not
                // put back; it stays aside with its record.
                assert_eq!(outcome["result"], "failed", "{report}");
                let error = outcome["error"].as_str().unwrap();
                assert!(
                    error.contains("the trim aside failed verification and was not deleted"),
                    "{report}"
                );
                // How many copies stay, and their bytes.
                assert!(
                    error.contains("1 trim asides stay aside with their record ("),
                    "{report}"
                );
                let bytes: u64 = error
                    .split("with their record (")
                    .nth(1)
                    .and_then(|rest| rest.split(" bytes").next())
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0);
                assert!(bytes > 0, "{report}");
                assert!(aside.join(&marker).is_file());
                assert!(aside.join("nested/data").is_file());
                assert!(!original.exists());
                assert_eq!(remaining, Some(pending));
            }
            "replacement" => {
                assert_eq!(outcome["result"], "failed", "{report}");
                let error = outcome["error"].as_str().unwrap();
                assert!(
                    error.contains("the trim aside does not match its record"),
                    "{report}"
                );
                assert!(
                    error.contains("1 trim asides stay aside with their record ("),
                    "{report}"
                );
                assert!(aside.join("foreign").is_file());
                assert!(!original.exists());
                assert_eq!(remaining, Some(pending));
            }
            "no recorded identity" => {
                // The copy can't be checked against its record: it stays
                // aside, and it is counted as one that stays.
                assert_eq!(outcome["result"], "failed", "{report}");
                let error = outcome["error"].as_str().unwrap();
                assert!(
                    error.contains("1 trim asides stay aside with their record ("),
                    "{report}"
                );
                // The copy was measured: its bytes are known and not zero.
                let bytes: u64 = error
                    .split("with their record (")
                    .nth(1)
                    .and_then(|rest| rest.split(" bytes").next())
                    .and_then(|n| n.parse().ok())
                    .unwrap_or(0);
                assert!(bytes > 0, "{report}");
                assert!(aside.join("nested/data").is_file());
                assert!(!original.exists());
                assert_eq!(remaining, Some(pending));
            }
            "over the limit" => {
                // The check could not finish: the copy is not deleted.
                assert_eq!(outcome["result"], "failed", "{report}");
                let error = outcome["error"].as_str().unwrap();
                assert!(
                    error.contains("the trim aside failed verification and was not deleted"),
                    "{report}"
                );
                assert!(aside.join("nested/data").is_file());
                assert!(!original.exists());
                assert_eq!(remaining, Some(pending));
            }
            "old name taken" => {
                assert_eq!(outcome["result"], "failed", "{report}");
                assert!(aside.join(&marker).is_file());
                assert!(aside.join("nested/data").is_file());
                assert_eq!(fs::read(original.join("new-data")).unwrap(), b"new");
                assert_eq!(remaining, Some(pending));
            }
            _ => unreachable!(),
        }
    }
}

fn busy(_: &[&Path], _: bool) -> std::io::Result<Option<String>> {
    Ok(Some("a process runs from it".to_owned()))
}

#[test]
#[ignore = "requires removal"]
fn a_process_veto_in_trim_recovery_keeps_the_count_of_the_asides_that_stay() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let target = lab.target(0);
    let id = lab.id(&target);
    let incremental = target.join("debug/incremental");
    let (mut items, mut ids, mut asides) = (Vec::new(), Vec::new(), Vec::new());
    for name in ["w-a", "w-b"] {
        let original = incremental.join(name);
        let aside = incremental.join(format!(".{name}.ferric-trim-1-1"));
        fs::create_dir_all(original.join("nested")).unwrap();
        fs::write(original.join("nested/data"), b"data").unwrap();
        ids.push(ferric::target::ids(&original));
        fs::rename(&original, &aside).unwrap();
        items.push((original, aside.clone()));
        asides.push(aside);
    }
    let pending = ferric::target::Pending::Trimming { items, ids };
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.state = "trimming".to_owned();
    entry.pending = Some(pending.clone());
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    // The first copy is another entry than the recorded one. The process scan
    // of the second one is vetoed.
    fs::rename(&asides[0], lab.sb.root.join("saved-copy")).unwrap();
    fs::create_dir(&asides[0]).unwrap();
    fs::write(asides[0].join("foreign"), b"foreign").unwrap();
    let done = prune::finish_leftovers(&home, &lab.cfg(), &Options::default(), &busy);
    let reason = match &done[0].1 {
        Outcome::Skipped { reason } => reason.clone(),
        other => panic!("{other:?}"),
    };
    assert!(reason.contains("a process runs from it"), "{reason}");
    assert!(
        reason.contains("the trim aside does not match its record"),
        "{reason}"
    );
    // Both copies stay: the one that was rejected and the one that the
    // process veto left untouched.
    assert!(
        reason.contains("2 trim asides stay aside with their record ("),
        "{reason}"
    );
    assert!(asides[1].join("nested/data").is_file());
    assert_eq!(pending_of(&lab, &target), Some(pending));
    // One event for each copy, with its bytes.
    let log = fs::read_to_string(home.events_path()).unwrap();
    let kept: Vec<&str> = log
        .lines()
        .filter(|l| l.contains("\"aside_bytes\""))
        .collect();
    assert_eq!(kept.len(), 2, "{log}");
    for aside in &asides {
        let path = aside.display().to_string();
        let line = kept.iter().find(|l| l.contains(&path)).expect("an event");
        assert!(!line.contains("\"aside_bytes\":null"), "{line}");
    }
}

#[test]
#[ignore = "requires removal"]
fn a_copy_replaced_after_the_lookup_is_reported_as_not_measured() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let target = lab.target(0);
    let id = lab.id(&target);
    let incremental = target.join("debug/incremental");
    let original = incremental.join("w-a");
    let aside = incremental.join(".w-a.ferric-trim-1-1");
    fs::create_dir_all(original.join("nested")).unwrap();
    fs::write(original.join("nested/data"), vec![7u8; 100_000]).unwrap();
    let recorded = ferric::target::ids(&original);
    fs::rename(&original, &aside).unwrap();
    let pending = ferric::target::Pending::Trimming {
        items: vec![(original, aside.clone())],
        ids: vec![recorded],
    };
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.state = "trimming".to_owned();
    entry.pending = Some(pending.clone());
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    // Another entry takes the name of the copy before it is checked: it is
    // not measured.
    let swapped = AtomicBool::new(false);
    let saved = lab.sb.root.join("saved-copy");
    let swap = |_: &[&Path], _: bool| -> std::io::Result<Option<String>> {
        if !swapped.swap(true, Ordering::SeqCst) {
            fs::rename(&aside, &saved)?;
            fs::create_dir(&aside)?;
            fs::write(aside.join("foreign"), b"foreign")?;
        }
        Ok(None)
    };
    let done = prune::finish_leftovers(&home, &lab.cfg(), &Options::default(), &swap);
    let error = match &done[0].1 {
        Outcome::Failed { error } => error.clone(),
        other => panic!("{other:?}"),
    };
    assert!(
        error.contains("the trim aside does not match its record"),
        "{error}"
    );
    // The replacement is not given the bytes of the copy that was measured.
    assert!(
        error.contains("1 trim asides stay aside with their record (0 bytes, 1 not measured)"),
        "{error}"
    );
    let log = fs::read_to_string(home.events_path()).unwrap();
    let line = log
        .lines()
        .find(|l| l.contains("\"aside_bytes\""))
        .expect("an event");
    assert!(line.contains("\"aside_bytes\":null"), "{line}");
    assert_eq!(pending_of(&lab, &target), Some(pending));
}

/// A recovery pass after a test let its lock go. A forked child of another
/// test thread can hold the lock for a moment: the pass is tried again while
/// its only reason is the held lock.
fn finish_leftovers_after_the_lock(lab: &Lab) -> Outcome {
    let home = lab.sb.home();
    let mut tries = 0;
    loop {
        let mut done = prune::finish_leftovers(&home, &lab.cfg(), &Options::default(), &idle);
        let (target, outcome) = done.remove(0);
        let held = matches!(&outcome, Outcome::Skipped { reason } if reason.contains("holds a .cargo-lock"));
        if !held || tries >= 100 {
            assert_trim_removal_released(&home, &lab.id(&target), &outcome, "finish_leftovers");
            return outcome;
        }
        tries += 1;
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_leaves_the_copies_while_a_cargo_holds_a_lock() {
    for case in ["profile", "root"] {
        let lab = lab(1);
        lab.build(0);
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
        // A cargo holds the lock of the profile, or of the target root.
        let lock_path = if case == "root" {
            target.join(".cargo-lock")
        } else {
            target.join("debug/.cargo-lock")
        };
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(lock_path)
            .unwrap();
        lock.lock().unwrap();
        let done = prune::finish_leftovers(&home, &lab.cfg(), &Options::default(), &idle);
        assert_trim_removal_released(&home, &id, &done[0].1, "finish_leftovers");
        let reason = match &done[0].1 {
            Outcome::Skipped { reason } => reason.clone(),
            other => panic!("{case}: {other:?}"),
        };
        assert!(reason.contains("holds a .cargo-lock"), "{case}: {reason}");
        // Nothing was deleted, and the record stays for a later pass.
        assert!(aside.join("nested/data").is_file(), "{case}");
        assert_eq!(pending_of(&lab, &target), Some(pending), "{case}");
        // With the lock let go, the next pass deletes the copy.
        lock.unlock().unwrap();
        drop(lock);
        let outcome = finish_leftovers_after_the_lock(&lab);
        assert!(
            matches!(&outcome, Outcome::Done { .. }),
            "{case}: {outcome:?}"
        );
        assert!(!aside.exists(), "{case}");
    }
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_holds_cargo_locks_through_claim_publication_and_verification() {
    let lab = lab(1);
    lab.build(0);
    let (target, aside, _) = one_copy_record(&lab);
    let locks = [target.join(".cargo-lock"), target.join("debug/.cargo-lock")];
    for lock in &locks {
        fs::write(lock, []).unwrap();
    }
    let pauses = lab.sb.root.join("pauses");
    fs::create_dir(&pauses).unwrap();
    let points = [
        "prune.claim-recorded",
        "prune.claim-renamed",
        "prune.claim-verified",
        "prune.trim-proof-synced",
        "fsat.before-lookup",
    ];
    let spec = points
        .iter()
        .map(|point| format!("{point}:{}", pauses.display()))
        .collect::<Vec<_>>()
        .join(",");
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    let mut available = Vec::new();
    for point in points {
        assert!(reached(&pauses, point), "{point}: {}", prune_out(&lab));
        for lock in &locks {
            match fs::File::open(lock).unwrap().try_lock() {
                Ok(()) => available.push(point),
                Err(fs::TryLockError::WouldBlock) => {}
                Err(error) => panic!("{point}: {error}"),
            }
        }
        go(&pauses, point);
    }
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert_eq!(pending_of(&lab, &target), None);
    assert!(!aside.try_exists().unwrap());
    assert_eq!(available, ["fsat.before-lookup"; 2], "Cargo lock lifetime");
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_keeps_its_copy_when_the_target_changes() {
    let lab = lab(1);
    lab.build(0);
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
    // A cargo holds a lock of this target.
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(target.join("debug/.cargo-lock"))
        .unwrap();
    lock.lock().unwrap();
    let pauses = lab.sb.root.join("pauses-recovery-probe");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.recovery-lock-probe:{}", pauses.display());
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(
        reached(&pauses, "prune.recovery-lock-probe"),
        "{}",
        prune_out(&lab)
    );
    // The path of the target names another directory.
    let saved = lab.sb.root.join("saved-target");
    fs::rename(&target, &saved).unwrap();
    fs::create_dir_all(target.join("debug")).unwrap();
    go(&pauses, "prune.recovery-lock-probe");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    // The copy is not deleted.
    let moved = saved.join("debug/incremental/.w-old.ferric-trim-1-1");
    assert!(moved.join("nested/data").is_file(), "{}", prune_out(&lab));
    let report = prune_out(&lab);
    assert!(report.contains("can't be checked"), "{report}");
    drop(lock);
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_keeps_its_copy_when_the_target_path_changes_early() {
    let lab = lab(1);
    lab.build(0);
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
    let pauses = lab.sb.root.join("pauses-recovery-root");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.recovery-root-opened:{}", pauses.display());
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(
        reached(&pauses, "prune.recovery-root-opened"),
        "{}",
        prune_out(&lab)
    );
    // The path of the target names another directory.
    let saved = lab.sb.root.join("saved-target-root");
    fs::rename(&target, &saved).unwrap();
    fs::create_dir_all(target.join("debug/incremental")).unwrap();
    go(&pauses, "prune.recovery-root-opened");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    // The copy is not deleted, and the record stays.
    let moved = saved.join("debug/incremental/.w-old.ferric-trim-1-1");
    assert!(moved.join("nested/data").is_file(), "{}", prune_out(&lab));
    assert!(
        ferric::target::entry(&home, &id).is_some_and(|entry| entry.pending.is_some()),
        "{}",
        prune_out(&lab)
    );
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_keeps_its_record_when_the_target_changes() {
    let lab = lab(1);
    lab.build(0);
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
    let pauses = lab.sb.root.join("pauses-recovery-none");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.recovery-root-opened:{}", pauses.display());
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(
        reached(&pauses, "prune.recovery-root-opened"),
        "{}",
        prune_out(&lab)
    );
    // The path of the target names another directory.
    let saved = lab.sb.root.join("saved-target-none");
    fs::rename(&target, &saved).unwrap();
    fs::remove_dir_all(saved.join("debug/incremental/.w-old.ferric-trim-1-1")).unwrap();
    fs::create_dir_all(&incremental).unwrap();
    fs::create_dir_all(&aside).unwrap();
    fs::write(aside.join("kept"), b"kept").unwrap();
    go(&pauses, "prune.recovery-root-opened");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    // The record stays.
    assert!(aside.join("kept").is_file(), "{}", prune_out(&lab));
    assert!(
        ferric::target::entry(&home, &id).is_some_and(|entry| entry.pending.is_some()),
        "{}",
        prune_out(&lab)
    );
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_keeps_its_copy_when_the_target_changes_twice() {
    let lab = lab(1);
    lab.build(0);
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
    let pauses = lab.sb.root.join("pauses-recovery-twice");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!(
        "prune.recovery-root-opened:{0},prune.recovery-parents-opened:{0}",
        pauses.display()
    );
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(
        reached(&pauses, "prune.recovery-root-opened"),
        "{}",
        prune_out(&lab)
    );
    // The path of the target names another directory.
    let saved = lab.sb.root.join("saved-target-a");
    fs::rename(&target, &saved).unwrap();
    fs::create_dir_all(&aside).unwrap();
    fs::write(aside.join("foreign"), b"foreign").unwrap();
    go(&pauses, "prune.recovery-root-opened");
    assert!(
        reached(&pauses, "prune.recovery-parents-opened"),
        "{}",
        prune_out(&lab)
    );
    // The path of the target names the first directory again.
    let other = lab.sb.root.join("saved-target-b");
    fs::rename(&target, &other).unwrap();
    fs::rename(&saved, &target).unwrap();
    go(&pauses, "prune.recovery-parents-opened");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    // The copy is not deleted, and the record stays.
    assert!(aside.join("nested/data").is_file(), "{}", prune_out(&lab));
    assert!(
        ferric::target::entry(&home, &id).is_some_and(|entry| entry.pending.is_some()),
        "{}",
        prune_out(&lab)
    );
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_keeps_every_copy_when_a_parent_changes() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let target = lab.target(0);
    let id = lab.id(&target);
    let mut items = Vec::new();
    let mut ids = Vec::new();
    let mut asides = Vec::new();
    for (parent, name) in [
        (target.clone(), "w-direct"),
        (target.join("debug/incremental"), "w-nested"),
    ] {
        let original = parent.join(name);
        let aside = parent.join(format!(".{name}.ferric-trim-1-1"));
        fs::create_dir_all(original.join("nested")).unwrap();
        fs::write(original.join("nested/data"), b"data").unwrap();
        ids.push(ferric::target::ids(&original));
        fs::rename(&original, &aside).unwrap();
        items.push((original, aside.clone()));
        asides.push(aside);
    }
    let pending = ferric::target::Pending::Trimming { items, ids };
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.state = "trimming".to_owned();
    entry.pending = Some(pending.clone());
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    let pauses = lab.sb.root.join("pauses-recovery-one-parent");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.recovery-parents-opened:{}", pauses.display());
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(
        reached(&pauses, "prune.recovery-parents-opened"),
        "{}",
        prune_out(&lab)
    );
    // The case: the parent of one copy changes.
    let incremental = target.join("debug/incremental");
    fs::rename(&incremental, lab.sb.root.join("saved-incremental")).unwrap();
    fs::create_dir_all(incremental.join(".w-nested.ferric-trim-1-1")).unwrap();
    go(&pauses, "prune.recovery-parents-opened");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    // Both copies and the record stay.
    assert!(
        asides[0].join("nested/data").is_file(),
        "{}",
        prune_out(&lab)
    );
    assert!(
        lab.sb
            .root
            .join("saved-incremental/.w-nested.ferric-trim-1-1/nested/data")
            .is_file(),
        "{}",
        prune_out(&lab)
    );
    assert_eq!(pending_of(&lab, &target), Some(pending));
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_counts_the_parent_of_every_found_copy() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let target = lab.target(0);
    let id = lab.id(&target);
    let mut items = Vec::new();
    let mut ids = Vec::new();
    let mut asides = Vec::new();
    for (parent, name) in [
        (target.clone(), "w-direct"),
        (target.join("debug/incremental"), "w-nested"),
    ] {
        let original = parent.join(name);
        let aside = parent.join(format!(".{name}.ferric-trim-1-1"));
        fs::create_dir_all(original.join("nested")).unwrap();
        fs::write(original.join("nested/data"), b"data").unwrap();
        ids.push(ferric::target::ids(&original));
        fs::rename(&original, &aside).unwrap();
        items.push((original, aside.clone()));
        asides.push(aside);
    }
    let pending = ferric::target::Pending::Trimming { items, ids };
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.state = "trimming".to_owned();
    entry.pending = Some(pending.clone());
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    let pauses = lab.sb.root.join("pauses-recovery-every-parent");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.recovery-parents-opened:{}", pauses.display());
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(
        reached(&pauses, "prune.recovery-parents-opened"),
        "{}",
        prune_out(&lab)
    );
    // The case: the parent of one copy changes.
    let incremental = target.join("debug/incremental");
    let saved = lab.sb.root.join("saved-incremental-every");
    fs::rename(&incremental, &saved).unwrap();
    let moved = saved.join(".w-nested.ferric-trim-1-1");
    fs::rename(&moved, lab.sb.root.join("kept-copy-every")).unwrap();
    fs::create_dir_all(&moved).unwrap();
    fs::create_dir_all(incremental.join(".w-nested.ferric-trim-1-1")).unwrap();
    go(&pauses, "prune.recovery-parents-opened");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    // Both copies and the record stay.
    assert!(
        asides[0].join("nested/data").is_file(),
        "{}",
        prune_out(&lab)
    );
    assert_eq!(pending_of(&lab, &target), Some(pending));
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_checks_the_proof_directory_by_the_final_check() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let target = lab.target(0);
    let id = lab.id(&target);
    let incremental = target.join("debug/incremental");
    fs::create_dir_all(&incremental).unwrap();
    let original = incremental.join("x/w-old");
    let aside = incremental.join("x/.w-old.ferric-trim-1-1");
    let pending = ferric::target::Pending::Trimming {
        items: vec![(original, aside.clone())],
        ids: vec![Some((1, 2))],
    };
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.state = "trimming".to_owned();
    entry.pending = Some(pending.clone());
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    let pauses = lab.sb.root.join("pauses-recovery-absence");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.recovery-parents-opened:{}", pauses.display());
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(
        reached(&pauses, "prune.recovery-parents-opened"),
        "{}",
        prune_out(&lab)
    );
    // The case: a directory above the name changes.
    fs::rename(&incremental, lab.sb.root.join("saved-incremental-absence")).unwrap();
    fs::create_dir_all(&aside).unwrap();
    fs::write(aside.join("kept"), b"kept").unwrap();
    go(&pauses, "prune.recovery-parents-opened");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(aside.join("kept").is_file(), "the copy stays");
    assert_eq!(pending_of(&lab, &target), Some(pending));
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_clears_its_record_when_the_worktree_shows_no_target() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let t = lab.target(0);
    let id = lab.id(&t);
    let incremental = t.join("debug/incremental");
    let pending = ferric::target::Pending::Trimming {
        items: vec![(
            incremental.join("w-old"),
            incremental.join(".w-old.ferric-trim-1-1"),
        )],
        ids: vec![Some((1, 2))],
    };
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.state = "trimming".to_owned();
    entry.pending = Some(pending);
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    fs::remove_dir_all(&t).unwrap();
    let done = prune::finish_leftovers(&home, &lab.cfg(), &Options::default(), &idle);
    assert!(
        matches!(&done[0].1, Outcome::Done { .. }),
        "{:?}",
        done[0].1
    );
    assert_eq!(pending_of(&lab, &t), None);
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_checks_every_parent_together_at_the_end() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let target = lab.target(0);
    let id = lab.id(&target);
    let mut items = Vec::new();
    let mut ids = Vec::new();
    let mut asides = Vec::new();
    for (parent, name) in [
        (target.clone(), "w-direct"),
        (target.join("debug/incremental"), "w-nested"),
    ] {
        let original = parent.join(name);
        let aside = parent.join(format!(".{name}.ferric-trim-1-1"));
        fs::create_dir_all(original.join("nested")).unwrap();
        fs::write(original.join("nested/data"), b"data").unwrap();
        ids.push(ferric::target::ids(&original));
        fs::rename(&original, &aside).unwrap();
        items.push((original, aside.clone()));
        asides.push(aside);
    }
    let pending = ferric::target::Pending::Trimming { items, ids };
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.state = "trimming".to_owned();
    entry.pending = Some(pending.clone());
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    let pauses = lab.sb.root.join("pauses-recovery-parents-end");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!(
        "prune.recovery-parents-opened:{0},prune.recovery-lock-probe:{0}",
        pauses.display()
    );
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(
        reached(&pauses, "prune.recovery-parents-opened"),
        "{}",
        prune_out(&lab)
    );
    let nested = asides[1].clone();
    fs::rename(&nested, lab.sb.root.join("kept-copy-end")).unwrap();
    fs::create_dir_all(&nested).unwrap();
    go(&pauses, "prune.recovery-parents-opened");
    assert!(
        reached(&pauses, "prune.recovery-lock-probe"),
        "{}",
        prune_out(&lab)
    );
    // The case: the parent of that copy changes.
    let incremental = target.join("debug/incremental");
    fs::rename(&incremental, lab.sb.root.join("saved-incremental-end")).unwrap();
    fs::create_dir_all(incremental.join(".w-nested.ferric-trim-1-1")).unwrap();
    go(&pauses, "prune.recovery-lock-probe");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    // Both copies and the record stay.
    assert!(
        asides[0].join("nested/data").is_file(),
        "{}",
        prune_out(&lab)
    );
    assert_eq!(pending_of(&lab, &target), Some(pending));
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_checks_a_proof_inside_the_target_against_the_root() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let target = lab.target(0);
    let id = lab.id(&target);
    let incremental = target.join("debug/incremental");
    let aside = incremental.join("x/.w-old.ferric-trim-1-1");
    let pending = ferric::target::Pending::Trimming {
        items: vec![(incremental.join("x/w-old"), aside)],
        ids: vec![Some((1, 2))],
    };
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.state = "trimming".to_owned();
    entry.pending = Some(pending.clone());
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    // The case: the target root does not open.
    let saved = lab.sb.root.join("saved-target-proof");
    fs::rename(&target, &saved).unwrap();
    let pauses = lab.sb.root.join("pauses-recovery-proof-end");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.recovery-root-opened:{}", pauses.display());
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(
        reached(&pauses, "prune.recovery-root-opened"),
        "{}",
        prune_out(&lab)
    );
    fs::create_dir_all(&incremental).unwrap();
    go(&pauses, "prune.recovery-root-opened");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert_eq!(pending_of(&lab, &target), Some(pending), "the record stays");
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_checks_every_missing_name_together_at_the_end() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let target = lab.target(0);
    let id = lab.id(&target);
    let incremental = target.join("debug/incremental");
    fs::create_dir_all(incremental.join("x")).unwrap();
    let aside = incremental.join("x/.w-old.ferric-trim-1-1");
    let pending = ferric::target::Pending::Trimming {
        items: vec![(incremental.join("x/w-old"), aside.clone())],
        ids: vec![Some((1, 2))],
    };
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.state = "trimming".to_owned();
    entry.pending = Some(pending.clone());
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    let pauses = lab.sb.root.join("pauses-recovery-name-end");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.recovery-parents-opened:{}", pauses.display());
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(
        reached(&pauses, "prune.recovery-parents-opened"),
        "{}",
        prune_out(&lab)
    );
    // The case: the missing name changes.
    fs::create_dir_all(&aside).unwrap();
    fs::write(aside.join("kept"), b"kept").unwrap();
    go(&pauses, "prune.recovery-parents-opened");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(aside.join("kept").is_file(), "the copy stays");
    assert_eq!(pending_of(&lab, &target), Some(pending));
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_checks_the_proofs_together_under_the_clear() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let target = lab.target(0);
    let id = lab.id(&target);
    let incremental = target.join("debug/incremental");
    fs::create_dir_all(incremental.join("x")).unwrap();
    let aside = incremental.join("x/.w-old.ferric-trim-1-1");
    let pending = ferric::target::Pending::Trimming {
        items: vec![(incremental.join("x/w-old"), aside.clone())],
        ids: vec![Some((1, 2))],
    };
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.state = "trimming".to_owned();
    entry.pending = Some(pending.clone());
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    let pauses = lab.sb.root.join("pauses-recovery-clear-trim");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.recovery-record-clear:{}", pauses.display());
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(
        reached(&pauses, "prune.recovery-record-clear"),
        "{}",
        prune_out(&lab)
    );
    // The case: the missing name changes.
    fs::create_dir_all(&aside).unwrap();
    fs::write(aside.join("kept"), b"kept").unwrap();
    go(&pauses, "prune.recovery-record-clear");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(aside.join("kept").is_file(), "the copy stays");
    assert_eq!(pending_of(&lab, &target), Some(pending));
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_checks_the_parent_of_every_aside() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let target = lab.target(0);
    let id = lab.id(&target);
    let mut items = Vec::new();
    let mut ids = Vec::new();
    let mut asides = Vec::new();
    for (parent, name) in [
        (target.clone(), "w-direct"),
        (target.join("debug/incremental"), "w-nested"),
    ] {
        let original = parent.join(name);
        let aside = parent.join(format!(".{name}.ferric-trim-1-1"));
        fs::create_dir_all(original.join("nested")).unwrap();
        fs::write(original.join("nested/data"), b"data").unwrap();
        ids.push(ferric::target::ids(&original));
        fs::rename(&original, &aside).unwrap();
        items.push((original, aside.clone()));
        asides.push(aside);
    }
    fs::rename(&asides[1], lab.sb.root.join("kept-copy-aside")).unwrap();
    fs::create_dir_all(&asides[1]).unwrap();
    let pending = ferric::target::Pending::Trimming { items, ids };
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.state = "trimming".to_owned();
    entry.pending = Some(pending.clone());
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    let pauses = lab.sb.root.join("pauses-recovery-every-aside");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.recovery-lock-probe:{}", pauses.display());
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(
        reached(&pauses, "prune.recovery-lock-probe"),
        "{}",
        prune_out(&lab)
    );
    // The case: the parent of that aside changes.
    let incremental = target.join("debug/incremental");
    fs::rename(
        &incremental,
        lab.sb.root.join("saved-incremental-every-aside"),
    )
    .unwrap();
    fs::create_dir_all(incremental.join(".w-nested.ferric-trim-1-1")).unwrap();
    go(&pauses, "prune.recovery-lock-probe");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    // Both asides and the record stay.
    assert!(
        asides[0].join("nested/data").is_file(),
        "{}",
        prune_out(&lab)
    );
    assert_eq!(pending_of(&lab, &target), Some(pending));
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_applies_the_root_identity_check_to_a_worktree_proof() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let target = lab.target(0);
    let id = lab.id(&target);
    let incremental = target.join("debug/incremental");
    let aside = incremental.join("x/.w-old.ferric-trim-1-1");
    fs::create_dir_all(&aside).unwrap();
    fs::write(aside.join("kept"), b"kept").unwrap();
    let pending = ferric::target::Pending::Trimming {
        items: vec![(incremental.join("x/w-old"), aside.clone())],
        ids: vec![Some((1, 2))],
    };
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.state = "trimming".to_owned();
    entry.pending = Some(pending.clone());
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    let pauses = lab.sb.root.join("pauses-recovery-root-identity");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.recovery-root-opened:{}", pauses.display());
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(
        reached(&pauses, "prune.recovery-root-opened"),
        "{}",
        prune_out(&lab)
    );
    // The case: the path of the target changes.
    let saved = lab.sb.root.join("saved-target-root-identity");
    fs::rename(&target, &saved).unwrap();
    go(&pauses, "prune.recovery-root-opened");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(
        saved
            .join("debug/incremental/x/.w-old.ferric-trim-1-1/kept")
            .is_file(),
        "the copy stays"
    );
    assert_eq!(pending_of(&lab, &target), Some(pending));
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

#[test]
#[ignore = "requires removal"]
fn trim_recovery_clears_v2_and_unversioned_claims_after_verified_absence() {
    for name in [
        ".ferric-claim-v2-1111111111111111",
        ".ferric-claim-2222222222222222",
        ".recorded-claim",
    ] {
        let lab = lab(1);
        lab.build(0);
        let (target, claimed) = trim_claim_record(&lab, name);
        let record = pending_of(&lab, &target).unwrap();
        let held = finish_leftovers_after_the_lock(&lab);
        assert!(
            matches!(held, Outcome::Skipped { reason } if reason.contains("removal claim held"))
        );
        assert_eq!(pending_of(&lab, &target), Some(record));
        assert_eq!(fs::read(claimed.join("nested/data")).unwrap(), b"data");
        fs::rename(&claimed, lab.sb.root.join("saved-copy")).unwrap();
        let result = finish_leftovers_after_the_lock(&lab);
        assert_eq!(
            pending_of(&lab, &target),
            None,
            "expected a clear for {name}: {result:?}"
        );
        assert!(
            matches!(result, Outcome::Skipped { reason } if reason == "Trim claim cleared. No data deleted.")
        );
        assert!(claimed.parent().unwrap().is_dir());
    }
}

#[test]
#[ignore = "requires removal"]
fn returning_copy_blocks_clear() {
    let lab = lab(1);
    lab.build(0);
    let (target, copy) = trim_claim_record(&lab, ".ferric-claim-v2-1111111111111111");
    let original = pending_of(&lab, &target).unwrap();
    assert!(
        serde_json::to_value(&original)
            .unwrap()
            .get("trim_verified")
            .is_none()
    );
    let saved = lab.sb.root.join("saved-copy");
    fs::rename(&copy, &saved).unwrap();
    let point = "prune.recovery-record-clear";
    let (mut pruner, pauses) =
        pause_record_update(&lab, "live", point, "procscan-skip-uninspectable");
    fs::rename(saved, &copy).unwrap();
    go(&pauses, point);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert_eq!(
        pending_of(&lab, &target),
        Some(original),
        "returning copy lost its record"
    );
    assert_eq!(fs::read(copy.join("nested/data")).unwrap(), b"data");
    assert!(prune_out(&lab).contains("removal claim held"));
}

fn two_absent_claims(lab: &Lab, mixed: bool) -> PathBuf {
    use ferric::target::Pending;
    use std::os::unix::fs::DirBuilderExt as _;

    lab.build(0);
    let (target, claimed) = trim_claim_record(lab, ".ferric-claim-v2-1111111111111111");
    let saved = lab.sb.root.join("saved-unbound-copy");
    fs::rename(&claimed, &saved).unwrap();
    let home = lab.sb.home();
    let id = lab.id(&target);
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    let Some(Pending::Claiming {
        previous, claims, ..
    }) = &mut entry.pending
    else {
        panic!("expected a claiming record");
    };
    let parent = claimed.parent().unwrap().parent().unwrap();
    let dir = parent.join(if mixed {
        ".ferric-claim-2222222222222222"
    } else {
        ".ferric-claim-v2-2222222222222222"
    });
    fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
    let other = lab.sb.root.join("other-copy");
    fs::write(&other, b"other").unwrap();
    claims.push(ferric::target::RemovalClaim {
        aside: parent.join(".other.ferric-trim-1-2"),
        claimed: dir.join("copy"),
        ids: ferric::target::ids(&other).unwrap(),
        parent_ids: ferric::target::ids(parent).unwrap(),
        claim_ids: ferric::target::ids(&dir).unwrap(),
        copy_rm: Some(".ferric-rm-3333333333333333".into()),
        dir_rm: Some(".ferric-rm-4444444444444444".into()),
    });
    if mixed {
        let Pending::Trimming { items, ids } = previous.as_mut() else {
            panic!("expected trim items");
        };
        items.push((parent.join("other"), claims[1].aside.clone()));
        ids.push(Some(claims[1].ids));
    }
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    target
}

fn check_claim_hold(lab: &Lab, target: &Path, expected: &str) {
    let before = snapshot(target);
    let record = pending_of(lab, target).unwrap();
    let unchanged = unchanged_registration(lab, target);
    let result = finish_leftovers_after_the_lock(lab);
    let Outcome::Skipped { reason } = result else {
        panic!("expected a held claim: {result:?}");
    };
    let prefix = format!("removal claim held: {expected}.");
    assert!(
        reason.starts_with(&prefix),
        "expected {prefix}\ngot {reason}"
    );
    assert_eq!(pending_of(lab, target), Some(record));
    unchanged();
    assert_eq!(snapshot(target), before);
}

#[test]
#[ignore = "requires removal"]
fn trim_claim_recovery_holds_an_unbound_claim() {
    let lab = lab(1);
    let target = two_absent_claims(&lab, false);
    check_claim_hold(&lab, &target, "invalid trim record");
}

#[test]
#[ignore = "requires removal"]
fn trim_claim_recovery_holds_mixed_versions() {
    let lab = lab(1);
    let target = two_absent_claims(&lab, true);
    check_claim_hold(&lab, &target, "claim versions differ");
}

#[test]
#[ignore = "requires removal"]
fn trim_claim_recovery_holds_an_unversioned_claim() {
    let lab = lab(1);
    lab.build(0);
    let (target, copy) = trim_claim_record(&lab, ".ferric-claim-1111111111111111");
    check_claim_hold(&lab, &target, "an unversioned copy remains");
    fs::rename(copy, lab.sb.root.join("saved")).unwrap();
    finish_leftovers_after_the_lock(&lab);
    assert_eq!(pending_of(&lab, &target), None);
}

#[test]
#[ignore = "requires removal"]
fn trim_claim_recovery_holds_malformed_reserved_names() {
    for name in [".ferric-claim-v2-short", ".ferric-claim-111111111111111z"] {
        let lab = lab(1);
        lab.build(0);
        let (target, copy) = trim_claim_record(&lab, name);
        fs::rename(copy, lab.sb.root.join("saved")).unwrap();
        check_claim_hold(&lab, &target, "invalid trim claim path");
    }
}

fn claim_fixture() -> (Lab, PathBuf, PathBuf) {
    let lab = lab(1);
    lab.build(0);
    let (target, copy) = trim_claim_record(&lab, ".ferric-claim-v2-1111111111111111");
    (lab, target, copy)
}

#[test]
#[ignore = "requires removal"]
fn trim_claim_recovery_does_not_clear_after_a_failed_lookup() {
    let (lab, target, _) = claim_fixture();
    let parent = target.join("debug/incremental");
    let saved = target.join("saved");
    fs::rename(&parent, &saved).unwrap();
    check_claim_hold(&lab, &target, "cannot verify claim paths");
    std::os::unix::fs::symlink(saved, parent).unwrap();
    check_claim_hold(&lab, &target, "cannot verify claim paths");
}

#[test]
#[ignore = "requires removal"]
fn trim_claim_recovery_holds_duplicate_claims() {
    let (lab, target, _) = claim_fixture();
    let home = lab.sb.home();
    let id = lab.id(&target);
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    let Some(ferric::target::Pending::Claiming { claims, .. }) = &mut entry.pending else {
        panic!("expected a claim");
    };
    claims.push(claims[0].clone());
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    check_claim_hold(&lab, &target, "claim paths or identities overlap");
}

#[test]
#[ignore = "requires removal"]
fn trim_claim_recovery_holds_a_replaced_copy() {
    let (lab, target, copy) = claim_fixture();
    fs::rename(&copy, target.join("saved")).unwrap();
    fs::create_dir(copy).unwrap();
    check_claim_hold(&lab, &target, "a recorded identity does not match");
}

#[test]
#[ignore = "requires removal"]
fn trim_claim_recovery_holds_an_extra_entry() {
    let (lab, target, copy) = claim_fixture();
    fs::write(copy.with_file_name("extra"), b"extra").unwrap();
    check_claim_hold(&lab, &target, "the claim directory has an unexpected entry");
}

#[test]
#[ignore = "requires removal"]
fn trim_claim_recovery_holds_at_the_work_limit() {
    let (lab, target, copy) = claim_fixture();
    fs::rename(copy, target.join("saved")).unwrap();
    let unchanged = unchanged_registration(&lab, &target);
    let mut run = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[("FERRIC_TEST_WORK_LIMIT", "2")],
    );
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert!(prune_out(&lab).contains("claim inspection reaches the work limit"));
    unchanged();
}

fn intact_claim(lab: &Lab, target: &Path) -> impl FnOnce() {
    let before = snapshot(target);
    let home = lab.sb.home();
    let id = lab.id(target);
    let entry = ferric::target::entry(&home, &id).unwrap();
    let unchanged = unchanged_registration(lab, target);
    move || {
        unchanged();
        let Some(ferric::target::Pending::Claiming { claims, .. }) = &entry.pending else {
            panic!("expected a claim");
        };
        assert!(!claims.is_empty());
        for claim in claims {
            assert_eq!(ferric::target::ids(&claim.claimed), Some(claim.ids));
            let dir = claim.claimed.parent().unwrap();
            assert_eq!(ferric::target::ids(dir), Some(claim.claim_ids));
        }
        assert_eq!(ferric::target::entry(&home, &id).unwrap(), entry);
        assert_eq!(snapshot(target), before);
        assert_eq!(events(lab, "prune.gc"), 0);
    }
}

fn claim_recovery_result(lab: &Lab, faults: &str) -> serde_json::Value {
    let mut run = prune_cli(lab, "live", &["--apply"], &[("FERRIC_TEST_FAULT", faults)]);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    let report: serde_json::Value = serde_json::from_str(&prune_out(lab)).unwrap();
    report["leftovers"][0]["outcome"].clone()
}

#[test]
#[ignore = "requires removal"]
fn trim_claim_recovery_removes_no_copy_from_a_mixed_batch() {
    let lab = lab(1);
    let target = two_absent_claims(&lab, true);
    let Some(ferric::target::Pending::Claiming { claims, .. }) = pending_of(&lab, &target) else {
        panic!("expected a claim");
    };
    assert_eq!(claims.len(), 2);
    fs::rename(lab.sb.root.join("saved-unbound-copy"), &claims[0].claimed).unwrap();
    fs::rename(lab.sb.root.join("other-copy"), &claims[1].claimed).unwrap();
    let cfg = lab.cfg();
    let check = intact_claim(&lab, &target);
    let done = prune::finish_leftovers(&lab.sb.home(), &cfg, &Options::default(), &idle);
    check();
    let Outcome::Skipped { reason } = &done[0].1 else {
        panic!("expected a mixed claim hold: {done:?}");
    };
    assert!(
        reason.starts_with("removal claim held: claim versions differ."),
        "expected a mixed version hold: {reason}"
    );
}

#[test]
#[ignore = "requires removal"]
fn trim_claim_recovery_holds_both_copies_on_a_marker_veto() {
    let (lab, target, _, second) = claim_with_marker_veto();
    let cfg = lab.cfg();
    let check = intact_claim(&lab, &target);
    let done = prune::finish_leftovers(&lab.sb.home(), &cfg, &Options::default(), &idle);
    check();
    assert!(second.join("s").join(ferric::target::MARKER).is_file());
    assert!(
        matches!(&done[0].1, Outcome::Skipped { reason } if reason.starts_with("removal claim held:"))
    );
}

#[test]
#[ignore = "requires removal"]
fn trim_claim_recovery_holds_a_working_directory_inside_the_copy() {
    let (lab, target, copy) = claim_fixture();
    let cfg = lab.cfg();
    let check = intact_claim(&lab, &target);
    let working_dir = copy.join("nested");
    assert!(working_dir.is_dir());
    let veto = |paths: &[&Path], cwd: bool| {
        assert!(cwd && paths == [copy.as_path()]);
        Ok(paths
            .iter()
            .any(|path| working_dir.starts_with(path))
            .then(|| "a process runs from it".to_owned()))
    };
    let done = prune::finish_leftovers(&lab.sb.home(), &cfg, &Options::default(), &veto);
    check();
    assert!(
        matches!(&done[0].1, Outcome::Skipped { reason } if reason.starts_with("removal claim held:"))
    );
}

#[test]
#[ignore = "requires removal"]
fn trim_claim_recovery_refuses_a_mount_veto() {
    let (lab, target, _) = claim_fixture();
    let check = intact_claim(&lab, &target);
    let result = claim_recovery_result(&lab, "procscan-skip-uninspectable,mount-list-error");
    check();
    assert_eq!(result["result"], "skipped");
    assert!(
        result["reason"]
            .as_str()
            .unwrap()
            .starts_with("removal claim held:")
    );
}

const SURVIVING_COPY_REASON: &str = "removal claim held: trim claim removal is not available. \
                                     Do not delete or move these paths by hand.";

#[test]
#[ignore = "requires removal"]
fn trim_claim_recovery_holds_a_surviving_v2_copy_with_a_fixed_reason() {
    let (lab, target, _) = claim_fixture();
    let check = intact_claim(&lab, &target);
    let result = claim_recovery_result(&lab, "procscan-skip-uninspectable");
    check();
    assert_eq!(result["result"], "skipped");
    assert_eq!(
        result["reason"].as_str().unwrap(),
        SURVIVING_COPY_REASON,
        "the surviving v2 copy uses the fixed hold reason"
    );
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_keeps_the_record_when_the_full_path_lookup_fails() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let target = lab.target(0);
    let id = lab.id(&target);
    // A path that no lookup of the whole path can follow.
    let mut aside = target.join("debug/incremental/x");
    for _ in 0..30 {
        aside.push("d".repeat(200));
    }
    let pending = ferric::target::Pending::Trimming {
        items: vec![(aside.with_file_name("w-old"), aside)],
        ids: vec![Some((1, 2))],
    };
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.state = "trimming".to_owned();
    entry.pending = Some(pending.clone());
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    let done = prune::finish_leftovers(&home, &lab.cfg(), &Options::default(), &idle);
    assert!(
        matches!(&done[0].1, Outcome::Skipped { .. }),
        "{:?}",
        done[0].1
    );
    assert_eq!(pending_of(&lab, &target), Some(pending), "the record stays");
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_checks_each_opened_directory_against_the_one_seen() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let target = lab.target(0);
    let id = lab.id(&target);
    let debug = target.join("debug");
    let aside = debug.join("x/.w-old.ferric-trim-1-1");
    let pending = ferric::target::Pending::Trimming {
        items: vec![(debug.join("x/w-old"), aside.clone())],
        ids: vec![Some((1, 2))],
    };
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.state = "trimming".to_owned();
    entry.pending = Some(pending.clone());
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    let pauses = lab.sb.root.join("pauses-recovery-walk");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.recovery-absence-walk:{}", pauses.display());
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(
        reached(&pauses, "prune.recovery-absence-walk"),
        "{}",
        prune_out(&lab)
    );
    // The case: the directory that was seen is another one when it opens.
    let saved = lab.sb.root.join("saved-debug-walk");
    fs::create_dir_all(debug.join("x/.w-old.ferric-trim-1-1")).unwrap();
    fs::write(aside.join("kept"), b"kept").unwrap();
    fs::rename(&debug, &saved).unwrap();
    fs::create_dir_all(&debug).unwrap();
    go(&pauses, "prune.recovery-absence-walk");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(
        saved.join("x/.w-old.ferric-trim-1-1/kept").is_file(),
        "the copy stays"
    );
    assert_eq!(pending_of(&lab, &target), Some(pending), "the record stays");
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_checks_a_removed_name_at_the_clear() {
    let lab = lab(1);
    lab.build(0);
    let (target, aside, pending) = one_copy_record(&lab);
    let pauses = lab.sb.root.join("pauses-recovery-removed-name");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.recovery-record-clear:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(
        reached(&pauses, "prune.recovery-record-clear"),
        "{}",
        prune_out(&lab)
    );
    // The case: a name that the pass removed is there.
    fs::create_dir_all(&aside).unwrap();
    fs::write(aside.join("kept"), b"kept").unwrap();
    go(&pauses, "prune.recovery-record-clear");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(aside.join("kept").is_file(), "the copy stays: {report}");
    assert_claiming(&lab, &target, &pending, &report);
    assert!(report.contains("did not pass the last check"), "{report}");
    assert!(!report.contains("\"result\": \"done\""), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_checks_a_name_that_the_pass_removed_at_the_clear() {
    let lab = lab(1);
    lab.build(0);
    let (target, aside, pending) = one_copy_record(&lab);
    let pauses = lab.sb.root.join("pauses-recovery-removed-by-pass");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.recovery-record-clear:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(
        reached(&pauses, "prune.recovery-record-clear"),
        "{}",
        prune_out(&lab)
    );
    // The case: the name of a removed copy is there.
    assert!(!aside.exists(), "{}", prune_out(&lab));
    fs::create_dir_all(&aside).unwrap();
    fs::write(aside.join("kept"), b"kept").unwrap();
    go(&pauses, "prune.recovery-record-clear");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(aside.join("kept").is_file(), "the copy stays: {report}");
    assert_claiming(&lab, &target, &pending, &report);
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_checks_the_parent_path_and_the_opened_root_together() {
    let lab = lab(1);
    lab.build(0);
    let (target, aside, pending) = one_copy_record(&lab);
    let pauses = lab.sb.root.join("pauses-recovery-root-and-parent");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.recovery-lock-probe:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(
        reached(&pauses, "prune.recovery-lock-probe"),
        "{}",
        prune_out(&lab)
    );
    // The case: the target root and the parent of the copy change.
    let saved = lab.sb.root.join("saved-target-root-and-parent");
    fs::rename(&target, &saved).unwrap();
    fs::create_dir_all(target.join("debug/incremental")).unwrap();
    go(&pauses, "prune.recovery-lock-probe");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let kept = saved
        .join("debug/incremental")
        .join(aside.file_name().unwrap());
    assert!(kept.join("nested/data").is_file(), "the copy stays");
    assert_eq!(pending_of(&lab, &target), Some(pending), "the record stays");
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_reports_a_record_that_is_another_one_at_the_clear() {
    let lab = lab(1);
    lab.build(0);
    let (target, _aside, pending) = one_copy_record(&lab);
    let id = lab.id(&target);
    let home = lab.sb.home();
    let pauses = lab.sb.root.join("pauses-recovery-record-changes");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.recovery-record-clear:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(
        reached(&pauses, "prune.recovery-record-clear"),
        "{}",
        prune_out(&lab)
    );
    // The case: the record is another one.
    let ferric::target::Pending::Trimming { items, .. } = pending else {
        panic!("a trimming record");
    };
    let other = ferric::target::Pending::Trimming {
        items,
        ids: vec![Some((7, 7))],
    };
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.pending = Some(other.clone());
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    go(&pauses, "prune.recovery-record-clear");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert_eq!(pending_of(&lab, &target), Some(other), "{report}");
    assert!(report.contains("its record changed"), "{report}");
    assert!(!report.contains("\"result\": \"done\""), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_reports_the_cause_of_a_directory_that_cannot_be_synced() {
    let lab = lab(1);
    lab.build(0);
    let (target, _aside, pending) = one_copy_record(&lab);
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[(
            "FERRIC_TEST_FAULT",
            "procscan-skip-uninspectable,fsat-sync-error",
        )],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert_eq!(pending_of(&lab, &target), Some(pending), "{report}");
    assert!(
        report.contains("sync claim dir: injected sync error"),
        "{report}"
    );
    assert!(!report.contains("\"result\": \"done\""), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_reports_a_refused_delete_as_kept() {
    let lab = lab(1);
    lab.build(0);
    let (target, aside, pending) = one_copy_record(&lab);
    let pauses = lab.sb.root.join("pauses-recovery-refused");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.recovery-lock-probe:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(
        reached(&pauses, "prune.recovery-lock-probe"),
        "{}",
        prune_out(&lab)
    );
    // The case: the entry at the name is another one.
    fs::rename(&aside, lab.sb.root.join("kept-copy-refused")).unwrap();
    fs::create_dir_all(aside.join("other")).unwrap();
    go(&pauses, "prune.recovery-lock-probe");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(aside.join("other").is_dir(), "the copy stays: {report}");
    assert_eq!(pending_of(&lab, &target), Some(pending), "{report}");
    assert_eq!(events(&lab, "prune.gc"), 0, "no bytes are freed: {report}");
    assert!(report.contains("\"result\": \"skipped\""), "{report}");
    assert!(report.contains("trim asides stay aside"), "{report}");
    let events_text = fs::read_to_string(lab.sb.home().events_path()).unwrap();
    assert!(
        events_text.lines().any(|line| line.contains("prune.action")
            && line.contains(".w-old.ferric-trim-1-1")
            && line.contains("\"bytes\":0")
            && line.contains("skipped")),
        "the refusal is reported as kept: {events_text}"
    );
}

#[test]
#[ignore = "requires removal"]
fn a_trim_reports_a_refused_delete_as_kept() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let (incremental, _old, report) = trim_with_faults(
        &lab,
        "none",
        Some("prune.trim-promoted"),
        &|incremental: &Path, _old: &Path| {
            // The case: the entry at the name is another one.
            for aside in trim_asides(incremental) {
                let name = aside.file_name().unwrap().to_owned();
                fs::rename(&aside, incremental.join("kept-copy-live")).unwrap();
                fs::create_dir_all(incremental.join(&name).join("other")).unwrap();
            }
        },
    );
    let asides = trim_asides(&incremental);
    assert_eq!(asides.len(), 1, "{report}");
    assert!(asides[0].join("other").is_dir(), "the copy stays: {report}");
    assert!(pending_of(&lab, &t).is_some(), "the record stays: {report}");
    assert_eq!(events(&lab, "prune.gc"), 0, "no bytes are freed: {report}");
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_keeps_a_copy_whose_size_is_not_known() {
    let lab = lab(1);
    lab.build(0);
    let (target, aside, pending) = one_copy_record(&lab);
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[(
            "FERRIC_TEST_FAULT",
            "procscan-skip-uninspectable,recovery-measure-error",
        )],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(
        aside.join("nested/data").is_file(),
        "the copy stays: {report}"
    );
    assert_eq!(pending_of(&lab, &target), Some(pending), "{report}");
    assert_eq!(events(&lab, "prune.gc"), 0, "nothing is freed: {report}");
    assert!(report.contains("1 not measured"), "{report}");
}

fn measured_trim_files(dir: &Path) -> [u64; 2] {
    use std::os::unix::fs::MetadataExt as _;
    let bytes = [("data", 16384), ("other", 65536)].map(|(name, size)| {
        let path = dir.join(name);
        fs::write(&path, vec![42; size]).unwrap();
        fs::metadata(path).unwrap().blocks() * 512
    });
    assert!(bytes[0] > 0 && bytes[1] > 0);
    assert_ne!(bytes[0], bytes[1]);
    bytes
}

fn removed_trim_bytes(dir: &Path, bytes: [u64; 2]) -> u64 {
    match (
        dir.join("data").try_exists(),
        dir.join("other").try_exists(),
    ) {
        (Ok(false), Ok(true)) => bytes[0],
        (Ok(true), Ok(false)) => bytes[1],
        _ => panic!("expected one remaining file"),
    }
}

fn trim_files(dir: &Path, empty: bool) -> [u64; 2] {
    if !empty {
        return measured_trim_files(dir);
    }
    for name in ["data", "other"] {
        let file = dir.join(name);
        fs::write(&file, []).unwrap();
        assert_eq!(prune::walk_allocated(&file), 0);
    }
    [0, 0]
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_counts_a_delete_that_failed_after_it_started() {
    check_failed_trim_recovery(false);
    check_failed_trim_recovery(true);
}

fn check_failed_trim_recovery(empty: bool) {
    let lab = lab(1);
    lab.build(0);
    let (target, aside, pending) = one_copy_record(&lab);
    let bytes = trim_files(&aside.join("nested"), empty);
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[(
            "FERRIC_TEST_FAULT",
            "procscan-skip-uninspectable,fsat-fail-after-unlink",
        )],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert_claiming(&lab, &target, &pending, &report);
    let removed = removed_trim_bytes(&claimed_path(&lab, &target).join("nested"), bytes);
    let json: serde_json::Value = serde_json::from_str(&report).unwrap();
    let outcome = &json["leftovers"][0]["outcome"];
    assert_eq!(outcome["result"], "partial", "unlink progress: {outcome}");
    assert_eq!(outcome["bytes"], removed, "recovery bytes");
    let cause = "injected failure after an unlink";
    assert!(outcome["error"].as_str().unwrap().contains(cause));
    assert_eq!(events(&lab, "prune.gc"), usize::from(removed > 0));
    assert_eq!(events(&lab, "prune.action"), 1);
    let action = trim_item_event(&lab, &aside);
    assert_eq!(action["action"], "finish");
    assert_eq!(action["result"]["result"], "partial");
    assert_eq!(action["result"]["error"], cause);
    assert_eq!(action["bytes"], removed);
    assert_eq!(action["result"]["bytes"], removed);
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_keeps_zero_byte_progress_before_a_skipped_copy() {
    use ferric::target::Pending;

    let lab = lab(1);
    lab.build(0);
    let (target, first, mut pending) = one_copy_record(&lab);
    let bytes = trim_files(&first.join("nested"), true);
    let parent = first.parent().unwrap();
    let second = parent.join(".kept.ferric-trim-1-2");
    fs::write(&second, b"original").unwrap();
    let Pending::Trimming { items, ids } = &mut pending else {
        unreachable!()
    };
    items.push((parent.join("kept"), second.clone()));
    ids.push(ferric::target::ids(&second));
    let home = lab.sb.home();
    let id = lab.id(&target);
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.pending = Some(pending.clone());
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());

    let point = "fsat.before-open";
    let faults = "procscan-skip-uninspectable,fsat-fail-after-unlink";
    let (mut pruner, pauses) = pause_record_update(&lab, "live", point, faults);
    let record = pending_of(&lab, &target).unwrap();
    let Pending::Claiming {
        previous, claims, ..
    } = &record
    else {
        panic!("expected claims")
    };
    assert_eq!(**previous, pending);
    assert_eq!(claims.len(), 2);
    assert_eq!(claims[0].aside, first);
    assert_eq!(claims[1].aside, second);
    let saved = lab.sb.root.join("saved-second");
    fs::rename(&claims[1].claimed, &saved).unwrap();
    fs::write(&claims[1].claimed, b"canary").unwrap();
    go(&pauses, point);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert_eq!(pending_of(&lab, &target).as_ref(), Some(&record));
    assert_eq!(
        removed_trim_bytes(&claims[0].claimed.join("nested"), bytes),
        0
    );
    assert_eq!(fs::read(saved).unwrap(), b"original");
    assert_eq!(fs::read(&claims[1].claimed).unwrap(), b"canary");
    assert_eq!(events(&lab, "prune.gc"), 0);
    assert_eq!(events(&lab, "prune.action"), 2);
    assert_eq!(trim_item_event(&lab, &first)["result"]["result"], "partial");
    assert_eq!(
        trim_item_event(&lab, &second)["result"]["result"],
        "skipped"
    );
    let report: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
    let outcome = &report["leftovers"][0]["outcome"];
    assert_eq!(
        outcome["result"], "partial",
        "sticky unlink progress: {outcome}"
    );
    assert_eq!(outcome["bytes"], 0);
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_keeps_a_refused_item_whose_entry_is_missing() {
    let lab = lab(1);
    lab.build(0);
    let (target, aside, pending) = one_copy_record(&lab);
    let pauses = lab.sb.root.join("pauses-recovery-missing-entry");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.recovery-lock-probe:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(
        reached(&pauses, "prune.recovery-lock-probe"),
        "{}",
        prune_out(&lab)
    );
    // The case: no entry is at the name.
    fs::rename(&aside, lab.sb.root.join("kept-copy-missing")).unwrap();
    go(&pauses, "prune.recovery-lock-probe");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert_eq!(
        pending_of(&lab, &target),
        Some(pending),
        "the record stays: {report}"
    );
    assert_eq!(events(&lab, "prune.gc"), 0, "{report}");
    assert!(report.contains("1 not measured"), "{report}");
    assert_eq!(events(&lab, "prune.action"), 1, "one retained aside");
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_keeps_a_copy_when_removal_is_refused() {
    let lab = lab(1);
    lab.build(0);
    let (target, _aside, pending) = one_copy_record(&lab);
    let pauses = lab.sb.root.join("pauses-recovery-helper-refusal");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("fsat.before-open:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&pauses, "fsat.before-open"), "{}", prune_out(&lab));
    let claimed = claimed_path(&lab, &target);
    fs::rename(&claimed, lab.sb.root.join("kept-copy-helper")).unwrap();
    fs::create_dir_all(claimed.join("other")).unwrap();
    go(&pauses, "fsat.before-open");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(claimed.join("other").is_dir(), "the copy stays: {report}");
    assert_claiming(&lab, &target, &pending, &report);
    assert_eq!(events(&lab, "prune.gc"), 0, "{report}");
    assert!(report.contains("\"result\": \"skipped\""), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn a_trim_keeps_a_copy_when_removal_is_refused() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let (_incremental, _old, report) = trim_with_faults(
        &lab,
        "none",
        Some("fsat.before-open"),
        &|incremental: &Path, _old: &Path| {
            let claimed = claimed_path(&lab, &t);
            fs::rename(&claimed, incremental.join("kept-copy-helper-live")).unwrap();
            fs::create_dir_all(claimed.join("other")).unwrap();
        },
    );
    let claimed = claimed_path(&lab, &t);
    assert!(claimed.join("other").is_dir(), "the copy stays: {report}");
    assert!(pending_of(&lab, &t).is_some(), "the record stays: {report}");
    assert_eq!(events(&lab, "prune.gc"), 0, "{report}");
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_keeps_a_copy_with_an_incomplete_measurement() {
    let lab = lab(1);
    lab.build(0);
    let (target, aside, pending) = one_copy_record(&lab);
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[(
            "FERRIC_TEST_FAULT",
            "procscan-skip-uninspectable,measure-skip-child",
        )],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(
        aside.join("nested/data").is_file(),
        "the copy stays: {report}"
    );
    assert_eq!(pending_of(&lab, &target), Some(pending), "{report}");
    assert_eq!(events(&lab, "prune.gc"), 0, "{report}");
    assert!(report.contains("1 not measured"), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_keeps_a_copy_when_its_entries_cannot_be_listed() {
    let lab = lab(1);
    lab.build(0);
    let (target, _aside, pending) = one_copy_record(&lab);
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[(
            "FERRIC_TEST_FAULT",
            "procscan-skip-uninspectable,fsat-remove-list-error",
        )],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(
        claimed_path(&lab, &target).join("nested/data").is_file(),
        "{report}"
    );
    assert_claiming(&lab, &target, &pending, &report);
    assert_eq!(events(&lab, "prune.gc"), 0, "{report}");
    assert!(report.contains("\"result\": \"skipped\""), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_keeps_a_copy_when_no_entry_was_removed() {
    let lab = lab(1);
    lab.build(0);
    let (target, _aside, pending) = one_copy_record(&lab);
    let pauses = lab.sb.root.join("pauses-recovery-nested-identity");
    fs::create_dir_all(&pauses).unwrap();
    let point = "fsat.nested-before-open";
    let spec = format!("{point}:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&pauses, point), "{}", prune_out(&lab));
    let claimed = claimed_path(&lab, &target);
    let saved = lab.sb.root.join("kept-nested");
    fs::rename(claimed.join("nested"), &saved).unwrap();
    fs::create_dir(claimed.join("nested")).unwrap();
    fs::write(claimed.join("nested/data"), b"replacement").unwrap();
    go(&pauses, point);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(saved.join("data").is_file(), "{report}");
    assert!(claimed.join("nested/data").is_file(), "{report}");
    assert_claiming(&lab, &target, &pending, &report);
    assert_eq!(events(&lab, "prune.gc"), 0, "{report}");
    assert!(report.contains("\"result\": \"skipped\""), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_reports_no_bytes_for_an_absent_copy() {
    let lab = lab(1);
    lab.build(0);
    let (target, aside, pending) = one_copy_record(&lab);
    let pauses = lab.sb.root.join("pauses-recovery-absent-copy");
    fs::create_dir_all(&pauses).unwrap();
    let point = "fsat.before-lookup";
    let spec = format!("{point}:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&pauses, point), "{}", prune_out(&lab));
    let claimed = claimed_path(&lab, &target);
    fs::rename(&claimed, lab.sb.root.join("moved-recovery-copy")).unwrap();
    go(&pauses, point);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert_eq!(events(&lab, "prune.gc"), 0, "{report}");
    assert_eq!(trim_item_event(&lab, &aside)["bytes"], 0);
    assert_claiming(&lab, &target, &pending, &report);
}

#[test]
#[ignore = "requires removal"]
fn a_trim_reports_no_bytes_for_an_absent_copy() {
    let lab = lab(1);
    lab.build(0);
    let (_incremental, item, report) =
        trim_with_faults(&lab, "none", Some("fsat.before-lookup"), &|_, _| {
            let claimed = claimed_path(&lab, &lab.target(0));
            fs::rename(&claimed, lab.sb.root.join("moved-trim-copy")).unwrap();
        });
    assert_eq!(events(&lab, "prune.gc"), 0, "{report}");
    assert_eq!(trim_item_event(&lab, &item)["bytes"], 0);
    assert!(pending_of(&lab, &lab.target(0)).is_some(), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn a_trim_reports_no_bytes_for_a_failed_rename() {
    let lab = lab(1);
    lab.build(0);
    let (_incremental, item, report) = trim_with_faults(
        &lab,
        "none",
        Some("prune.trim-renaming-item"),
        &|_, item| fs::rename(item, lab.sb.root.join("moved-trim-item")).unwrap(),
    );
    let action = trim_item_event(&lab, &item);
    assert_eq!(action["result"]["result"], "failed", "{action}");
    assert_eq!(action["bytes"], 0, "{action}");
    assert_eq!(events(&lab, "prune.gc"), 0, "{report}");
}

#[test]
#[ignore = "requires removal"]
fn whole_target_recovery_counts_bytes_from_an_incomplete_measurement() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let target = lab.target(0);
    fs::write(target.join("measured"), vec![42; 4096]).unwrap();
    let id = lab.id(&target);
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    let (dev, ino) = ferric::target::ids(&target).unwrap();
    let aside = lab.worktrees[0].join(".target.ferric-removing-1-1");
    fs::rename(&target, &aside).unwrap();
    entry.generation += 1;
    entry.state = "deleting".to_owned();
    entry.pending = Some(ferric::target::Pending::Deleting {
        aside: aside.clone(),
        dev,
        ino,
        generation: entry.generation,
        parent_ids: ferric::target::ids(&entry.worktree),
    });
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[(
            "FERRIC_TEST_FAULT",
            "procscan-skip-uninspectable,measure-skip-child",
        )],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(!aside.exists(), "{report}");
    assert_eq!(pending_of(&lab, &target), None, "{report}");
    assert!(report.contains("\"result\": \"done\""), "{report}");
    assert_eq!(events(&lab, "prune.gc"), 1, "{report}");
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_reports_a_busy_lease_at_the_clear() {
    let lab = lab(1);
    lab.build(0);
    let (target, _aside, pending) = one_copy_record(&lab);
    let id = lab.id(&target);
    let pauses = lab.sb.root.join("pauses-recovery-busy-lease");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.recovery-record-clear:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(
        reached(&pauses, "prune.recovery-record-clear"),
        "{}",
        prune_out(&lab)
    );
    // The case: the lease is held.
    let held = ferric::lease::try_exclusive(&lab.sb.home(), &id)
        .unwrap()
        .expect("the lease is free at the pause");
    go(&pauses, "prune.recovery-record-clear");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    drop(held);
    let report = prune_out(&lab);
    assert_claiming(&lab, &target, &pending, &report);
    assert!(report.contains("the lease is busy"), "{report}");
    assert!(!report.contains("\"result\": \"done\""), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_reports_a_clear_that_the_registry_refuses() {
    let lab = lab(1);
    lab.build(0);
    let (target, _aside, pending) = one_copy_record(&lab);
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[(
            "FERRIC_TEST_FAULT",
            "procscan-skip-uninspectable,record-w4-before",
        )],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert_claiming(&lab, &target, &pending, &report);
    assert!(report.contains("could not be cleared"), "{report}");
    assert!(!report.contains("\"result\": \"done\""), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_reports_a_clear_that_is_not_durable() {
    let lab = lab(1);
    lab.build(0);
    let (target, _aside, _pending) = one_copy_record(&lab);
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[(
            "FERRIC_TEST_FAULT",
            "procscan-skip-uninspectable,record-w4-after",
        )],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert_eq!(pending_of(&lab, &target), None, "{report}");
    assert!(
        report.contains("was cleared, but its directory sync failed"),
        "{report}"
    );
    assert!(!report.contains("\"result\": \"done\""), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_checks_a_copy_directly_under_the_target_too() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let target = lab.target(0);
    let id = lab.id(&target);
    let mut items = Vec::new();
    let mut ids = Vec::new();
    let mut asides = Vec::new();
    for (parent, name) in [
        (target.clone(), "w-direct"),
        (target.join("debug/incremental"), "w-nested"),
    ] {
        let original = parent.join(name);
        let aside = parent.join(format!(".{name}.ferric-trim-1-1"));
        fs::create_dir_all(original.join("nested")).unwrap();
        fs::write(original.join("nested/data"), b"data").unwrap();
        ids.push(ferric::target::ids(&original));
        fs::rename(&original, &aside).unwrap();
        items.push((original, aside.clone()));
        asides.push(aside);
    }
    let pending = ferric::target::Pending::Trimming { items, ids };
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.state = "trimming".to_owned();
    entry.pending = Some(pending.clone());
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    // A process runs from the copy directly under the target.
    let direct = asides[0].clone();
    let veto = move |paths: &[&Path], _: bool| -> std::io::Result<Option<String>> {
        Ok(paths
            .iter()
            .any(|p| *p == direct || direct.starts_with(p))
            .then(|| "a process runs from it".to_owned()))
    };
    let done = prune::finish_leftovers(&home, &lab.cfg(), &Options::default(), &veto);
    assert!(
        matches!(&done[0].1, Outcome::Skipped { reason } if reason.contains("a process runs from it")),
        "{:?}",
        done[0].1
    );
    // Neither copy is deleted, and the record stays.
    assert!(asides[0].join("nested/data").is_file());
    assert!(asides[1].join("nested/data").is_file());
    assert_eq!(pending_of(&lab, &target), Some(pending));
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_keeps_its_record_while_a_cargo_holds_a_lock_and_no_copy_is_left() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let target = lab.target(0);
    let id = lab.id(&target);
    let incremental = target.join("debug/incremental");
    fs::create_dir_all(&incremental).unwrap();
    // The copy is already gone.
    let original = incremental.join("w-old");
    let aside = incremental.join(".w-old.ferric-trim-1-1");
    let pending = ferric::target::Pending::Trimming {
        items: vec![(original, aside)],
        ids: vec![Some((1, 2))],
    };
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.state = "trimming".to_owned();
    entry.pending = Some(pending.clone());
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(target.join(".cargo-lock"))
        .unwrap();
    lock.lock().unwrap();
    let done = prune::finish_leftovers(&home, &lab.cfg(), &Options::default(), &idle);
    assert_trim_removal_released(&home, &id, &done[0].1, "finish_leftovers");
    assert!(
        matches!(&done[0].1, Outcome::Skipped { reason } if reason.contains("holds a .cargo-lock")),
        "{:?}",
        done[0].1
    );
    assert_eq!(pending_of(&lab, &target), Some(pending));
    // With the lock let go, the next pass clears the record.
    lock.unlock().unwrap();
    drop(lock);
    let outcome = finish_leftovers_after_the_lock(&lab);
    assert!(matches!(&outcome, Outcome::Done { .. }), "{outcome:?}");
    assert!(pending_of(&lab, &target).is_none());
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_reuses_parent_descriptors_for_siblings_under_fd_limit() {
    let lab = lab(1);
    let target = cleanup_copies(&lab, true, 160);
    let Some(ferric::target::Pending::Trimming { items, .. }) = pending_of(&lab, &target) else {
        panic!("expected a trim record");
    };
    for (_, aside) in items.iter().step_by(2) {
        fs::remove_file(aside).unwrap();
    }
    let mut cmd = prune_command(&lab, "prune-out.json", "live", &["--apply"], &[]);
    limit_open_files(&mut cmd);
    let mut pruner = Supervised::spawn(cmd);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
    let outcome = &report["leftovers"][0]["outcome"];
    assert_eq!(outcome["result"], "done", "sibling recovery: {outcome}");
    assert_eq!(pending_of(&lab, &target), None);
    for (_, aside) in items {
        assert!(!aside.try_exists().unwrap());
    }
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_keeps_every_copy_when_a_parent_cannot_be_opened() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let target = lab.target(0);
    let id = lab.id(&target);
    let incremental = target.join("debug/incremental");
    let mut items = Vec::new();
    let mut ids = Vec::new();
    let mut asides = Vec::new();
    for name in ["w-first", "w-last"] {
        let original = incremental.join(name);
        let aside = incremental.join(format!(".{name}.ferric-trim-1-1"));
        fs::create_dir_all(original.join("nested")).unwrap();
        fs::write(original.join("nested/data"), b"data").unwrap();
        ids.push(ferric::target::ids(&original));
        fs::rename(&original, &aside).unwrap();
        items.push((original, aside.clone()));
        asides.push(aside);
    }
    let pending = ferric::target::Pending::Trimming { items, ids };
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.state = "trimming".to_owned();
    entry.pending = Some(pending.clone());
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    // The open of the parent of the last copy fails.
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[(
            "FERRIC_TEST_FAULT",
            "procscan-skip-uninspectable,recovery-parent-open-error",
        )],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(report.contains("can't be opened"), "{report}");
    // Neither copy is deleted, and the record stays.
    assert!(asides[0].join("nested/data").is_file(), "{report}");
    assert!(asides[1].join("nested/data").is_file(), "{report}");
    assert_eq!(pending_of(&lab, &target), Some(pending));
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_keeps_its_record_while_a_cargo_holds_a_lock_and_the_parent_is_gone() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let target = lab.target(0);
    let id = lab.id(&target);
    // The parent of the copy is not there.
    let parent = target.join("debug/incremental/gone-parent");
    let pending = ferric::target::Pending::Trimming {
        items: vec![(parent.join("w-old"), parent.join(".w-old.ferric-trim-1-1"))],
        ids: vec![Some((1, 2))],
    };
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.state = "trimming".to_owned();
    entry.pending = Some(pending.clone());
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(target.join(".cargo-lock"))
        .unwrap();
    lock.lock().unwrap();
    let done = prune::finish_leftovers(&home, &lab.cfg(), &Options::default(), &idle);
    assert_trim_removal_released(&home, &id, &done[0].1, "finish_leftovers");
    assert!(
        matches!(&done[0].1, Outcome::Skipped { reason } if reason.contains("holds a .cargo-lock")),
        "{:?}",
        done[0].1
    );
    assert_eq!(pending_of(&lab, &target), Some(pending));
    // With the lock let go, the next pass clears the record.
    lock.unlock().unwrap();
    drop(lock);
    let outcome = finish_leftovers_after_the_lock(&lab);
    assert!(matches!(&outcome, Outcome::Done { .. }), "{outcome:?}");
    assert!(pending_of(&lab, &target).is_none());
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
#[ignore = "requires removal"]
fn a_trim_reports_the_items_it_could_not_move() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let inc = t.join("debug/incremental");
    fs::create_dir_all(inc.join("w-old")).unwrap();
    age(&inc, 30);
    let hints = lab.hints(&[(&lab.worktrees[0], "live")]);
    let cfg = lab.cfg();
    let plan = lab.plan_for(&cfg, Some(&hints), &t);
    // The item's directory can't be written: its rename aside fails.
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(&inc, fs::Permissions::from_mode(0o555)).unwrap();
    let outcome = prune::apply(&lab.sb.home(), &cfg, Some(&hints), &plan, &idle);
    fs::set_permissions(&inc, fs::Permissions::from_mode(0o755)).unwrap();
    assert!(matches!(outcome, Outcome::Failed { .. }), "{outcome:?}");
    assert!(inc.join("w-old").is_dir());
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
#[ignore = "requires removal"]
fn leftover_recovery_honors_target_and_a_returned_binary_keeps_its_dsym() {
    let lab = lab(2);
    lab.build(0);
    lab.build(1);
    let home = lab.sb.home();
    // Leftover delete records in both worktrees.
    let mut asides = Vec::new();
    for i in 0..2 {
        let t = lab.target(i);
        let id = lab.id(&t);
        let mut entry = ferric::target::entry(&home, &id).unwrap();
        let (dev, ino) = ferric::target::ids(&t).unwrap();
        let aside = lab.worktrees[i].join(format!(".target.ferric-removing-{i}-9"));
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
        asides.push(aside);
    }
    let only_w1 = Options {
        target: Some(lab.target(1)),
        delete: false,
        incremental: false,
    };
    let _ = prune::finish_leftovers(&home, &lab.cfg(), &only_w1, &idle);
    assert!(asides[0].is_dir(), "recovery went beyond --target");
    assert!(
        !asides[1].exists(),
        "the selected target's leftover wasn't finished"
    );

    // A dSYM selected because its binary was gone: the binary returns.
    let lab = self::lab(1);
    lab.build(0);
    let t = lab.target(0);
    fs::create_dir_all(t.join("debug/deps/x.dSYM")).unwrap();
    let hints = lab.hints(&[(&lab.worktrees[0], "live")]);
    let cfg = lab.cfg();
    let plan = lab.plan_for(&cfg, Some(&hints), &t);
    assert!(
        plan.items.iter().any(|i| i.path.ends_with("x.dSYM")),
        "{:?}",
        plan.items
    );
    fs::write(t.join("debug/deps/x"), "binary").unwrap();
    let _ = prune::apply(&lab.sb.home(), &cfg, Some(&hints), &plan, &idle);
    assert!(
        t.join("debug/deps/x.dSYM").is_dir(),
        "a dSYM whose binary returned was trimmed"
    );
}

#[test]
#[ignore = "requires removal"]
fn a_trim_that_freed_some_bytes_still_runs_kache_gc() {
    // Two aged items. One's directory can't be written, so its rename
    // fails. The other is trimmed. The pass freed bytes, so `kache gc`
    // must run (its `prune.gc` event), though the trim reports a failure.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fs::create_dir_all(t.join("debug/incremental/w-a")).unwrap();
    fs::write(t.join("debug/incremental/w-a/x"), "x").unwrap();
    fs::create_dir_all(t.join("debug/incremental.kache-auto/w-b")).unwrap();
    age(&t.join("debug"), 30);
    use std::os::unix::fs::PermissionsExt as _;
    let locked = t.join("debug/incremental.kache-auto");
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o555)).unwrap();
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[]);
    let code = pruner.wait();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(code, Some(0), "{}", pruner.stderr());
    assert!(
        !t.join("debug/incremental/w-a").exists(),
        "{}",
        prune_out(&lab)
    );
    assert!(locked.join("w-b").is_dir());
    assert!(prune_out(&lab).contains("partial"), "{}", prune_out(&lab));
    assert_eq!(
        events(&lab, "prune.gc"),
        1,
        "kache gc didn't run: {}",
        prune_out(&lab)
    );
}

#[test]
#[ignore = "requires removal"]
fn a_directory_swapped_in_under_the_aside_name_is_never_emptied() {
    // The delete checked its aside copy. Before it opens the copy to empty
    // it, a process moves the copy away and puts W/src under its name. The
    // delete must check the identity on what it opened, and stop.
    let lab = lab(1);
    lab.build(0);
    let w = lab.worktrees[0].clone();
    let pauses = lab.sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("fsat.before-open:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[("FERRIC_TEST_PAUSE", &spec)],
    );
    assert!(reached(&pauses, "fsat.before-open"), "{}", prune_out(&lab));
    let aside = claimed_path(&lab, &lab.target(0));
    fs::rename(&aside, lab.sb.root.join("moved-copy")).unwrap();
    fs::rename(w.join("src"), &aside).unwrap();
    go(&pauses, "fsat.before-open");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(
        aside.join("lib.rs").exists(),
        "a directory swapped in under the aside name was emptied: {}",
        prune_out(&lab)
    );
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

#[test]
#[ignore = "requires removal"]
fn a_directory_swapped_in_below_the_aside_is_never_emptied() {
    // The delete is emptying its aside copy. Just before it opens the
    // copy's `debug` directory, a process moves `debug` away and puts W/src
    // in its place. The delete must check `debug`'s identity on what it
    // opened, and stop.
    let lab = lab(1);
    lab.build(0);
    let w = lab.worktrees[0].clone();
    let pauses = lab.sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("fsat.nested-before-open:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[("FERRIC_TEST_PAUSE", &spec)],
    );
    assert!(
        reached(&pauses, "fsat.nested-before-open"),
        "{}",
        prune_out(&lab)
    );
    let aside = claimed_path(&lab, &lab.target(0));
    fs::rename(aside.join("debug"), lab.sb.root.join("moved-debug")).unwrap();
    fs::rename(w.join("src"), aside.join("debug")).unwrap();
    go(&pauses, "fsat.nested-before-open");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(
        aside.join("debug/lib.rs").exists(),
        "a directory swapped in below the aside was emptied: {}",
        prune_out(&lab)
    );
}

#[test]
#[ignore = "requires removal"]
fn a_file_aside_that_became_a_directory_is_never_emptied() {
    // A trim renamed an orphan `.dsym.tar` file aside. Before it unlinks
    // the file, a process puts W/src under that name. A file is only ever
    // unlinked, which fails on a directory: W/src stays whole.
    let lab = lab(1);
    lab.build(0);
    let w = lab.worktrees[0].clone();
    let deps = lab.target(0).join("debug/deps");
    fs::write(deps.join("gone.dsym.tar"), "tar").unwrap();
    let pauses = lab.sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("fsat.before-unlink:{}", pauses.display());
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(
        reached(&pauses, "fsat.before-unlink"),
        "{}",
        prune_out(&lab)
    );
    let aside = claimed_path(&lab, &lab.target(0));
    fs::remove_file(&aside).unwrap();
    fs::rename(w.join("src"), &aside).unwrap();
    go(&pauses, "fsat.before-unlink");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(
        aside.join("lib.rs").exists(),
        "a directory under a file aside's name was emptied: {}",
        prune_out(&lab)
    );
}

fn claimed_path(lab: &Lab, target: &Path) -> PathBuf {
    match pending_of(lab, target) {
        Some(ferric::target::Pending::Claiming { claims, .. }) => claims[0].claimed.clone(),
        other => panic!("expected Pending::Claiming, got {other:?}"),
    }
}

fn assert_claiming(lab: &Lab, target: &Path, expected: &ferric::target::Pending, report: &str) {
    match pending_of(lab, target) {
        Some(ferric::target::Pending::Claiming {
            previous, claims, ..
        }) => {
            assert_eq!(previous.as_ref(), expected, "{report}");
            assert!(!claims.is_empty(), "{report}");
        }
        other => panic!("expected Pending::Claiming, got {other:?}: {report}"),
    }
}

#[test]
#[ignore = "requires removal"]
fn a_second_pruner_leaves_the_active_removal_record() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let pauses = lab.sb.root.join("pauses-concurrent-removal");
    fs::create_dir(&pauses).unwrap();
    let point = "fsat.before-final-rmdir";
    let spec = format!("{point}:{}", pauses.display());
    let mut first = prune_cli_to(
        &lab,
        "first.json",
        "surplus",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&pauses, point), "the first prune reached removal");
    let held = pending_of(&lab, &target).expect("the active removal record");
    let mut second = prune_cli_to(
        &lab,
        "second.json",
        "surplus",
        &["--apply"],
        &[("FERRIC_TEST_FAULT", "procscan-skip-uninspectable")],
    );
    assert_eq!(second.wait(), Some(0), "{}", second.stderr());
    let after_second = pending_of(&lab, &target);
    let report = fs::read_to_string(lab.sb.root.join("second.json")).unwrap();
    go(&pauses, point);
    assert_eq!(first.wait(), Some(0), "{}", first.stderr());
    assert_eq!(after_second, Some(held), "{report}");
    assert!(report.contains("\"result\": \"skipped\""), "{report}");
    assert_eq!(pending_of(&lab, &target), None);
}

#[test]
#[ignore = "requires removal"]
fn a_second_pruner_keeps_the_trim_claim_until_cleanup_finishes() {
    let lab = lab(1);
    let target = cleanup_copies(&lab, false, 1);
    let point = "prune.before-trim-cleanup-lease";
    let (mut first, pauses, dir) = pause_trim_cleanup(&lab, point);
    let held = pending_of(&lab, &target).expect("the active trim claim");
    let ids = ferric::target::ids(&dir).unwrap();
    let mut second = prune_cli_to(&lab, "second.json", "live", &["--apply"], &[]);
    let status = second.wait();
    let after_second = pending_of(&lab, &target);
    let after_ids = ferric::target::ids(&dir);
    go(&pauses, point);
    assert_eq!(first.wait(), Some(0), "{}", first.stderr());
    assert_eq!(status, Some(0), "{}", second.stderr());
    assert_eq!(after_second, Some(held), "expected the active trim claim");
    assert_eq!(after_ids, Some(ids));
    let report = fs::read_to_string(lab.sb.root.join("second.json")).unwrap();
    let report: serde_json::Value = serde_json::from_str(&report).unwrap();
    let outcome = &report["leftovers"][0]["outcome"];
    assert_eq!(outcome["result"], "skipped");
    assert_eq!(
        outcome["reason"],
        "another pruner holds the trim removal lock"
    );
    assert_eq!(pending_of(&lab, &target), None);
}

#[test]
#[ignore = "requires removal"]
fn trim_removal_stays_locked_through_the_record_update() {
    let lab = lab(1);
    let target = cleanup_copies(&lab, false, 1);
    let home = lab.sb.home();
    let id = lab.id(&target);
    let point = "prune.before-trim-record-update";
    let (mut first, pauses, _) = pause_trim_cleanup(&lab, point);
    let busy = ferric::lease::try_trim_removal(&home, &id)
        .unwrap()
        .is_none();
    go(&pauses, point);
    assert_eq!(first.wait(), Some(0), "{}", first.stderr());
    assert!(busy, "trim removal lock at final update");
    assert_eq!(pending_of(&lab, &target), None);
    assert!(
        ferric::lease::try_trim_removal(&home, &id)
            .unwrap()
            .is_some()
    );
}

#[test]
#[ignore = "requires removal"]
fn a_second_pruner_keeps_trimming_recovery_exclusive() {
    let lab = lab(1);
    let target = cleanup_copies(&lab, true, 1);
    let aside = target.join("debug/deps/.gone-0.dsym.tar.ferric-trim-1-0");
    check_busy_recovery(&lab, &target, "trimming recovery must skip a busy lock");
    assert_eq!(fs::read(&aside).unwrap(), b"copy");
    check_recovery_clear(&lab, &target, true);
}

#[test]
#[ignore = "requires removal"]
fn a_second_pruner_keeps_claim_recovery_exclusive() {
    let lab = lab(1);
    let target = cleanup_copies(&lab, false, 1);
    let home = lab.sb.home();
    let id = lab.id(&target);
    let point = "prune.before-trim-record-update";
    let (mut publisher, pauses, _) = pause_trim_cleanup(&lab, point);
    let saved = ferric::target::entry(&home, &id).unwrap();
    go(&pauses, point);
    assert_eq!(publisher.wait(), Some(0), "{}", publisher.stderr());
    assert_eq!(pending_of(&lab, &target), None);
    write_entry(&home, &id, &serde_json::to_vec(&saved).unwrap());
    check_busy_recovery(&lab, &target, "claim recovery must skip a busy lock");
    check_recovery_clear(&lab, &target, false);
}

fn check_busy_recovery(lab: &Lab, target: &Path, message: &str) {
    let home = lab.sb.home();
    let id = lab.id(target);
    let unchanged = unchanged_registration(lab, target);
    let pending = pending_of(lab, target).unwrap();
    let lock = ferric::lease::try_trim_removal(&home, &id)
        .unwrap()
        .unwrap();
    let result = prune::finish_leftovers(&home, &lab.cfg(), &Options::default(), &idle);
    assert_eq!(result[0].1, trim_busy(), "{message}");
    assert_eq!(pending_of(lab, target), Some(pending));
    unchanged();
    lock.unlock().unwrap();
}

fn check_recovery_clear(lab: &Lab, target: &Path, trimming: bool) {
    let point = "prune.recovery-record-clear";
    let pauses = lab.sb.root.join("pauses-recovery-clear");
    fs::create_dir(&pauses).unwrap();
    let spec = format!("{point}:{}", pauses.display());
    let mut first = prune_cli(lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(reached(&pauses, point), "{}", prune_out(lab));
    let held = pending_of(lab, target).unwrap();
    let unchanged = unchanged_registration(lab, target);
    let before = events(lab, "prune.action");
    let mut second = prune_cli_to(lab, "second.json", "live", &["--apply"], &[]);
    let status = second.wait();
    let after = pending_of(lab, target);
    unchanged();
    go(&pauses, point);
    assert_eq!(first.wait(), Some(0), "{}", first.stderr());
    assert_eq!(status, Some(0), "{}", second.stderr());
    assert_eq!(after, Some(held), "recovery claim before clear");
    let report = fs::read_to_string(lab.sb.root.join("second.json")).unwrap();
    let report: serde_json::Value = serde_json::from_str(&report).unwrap();
    assert_eq!(
        report["leftovers"][0]["outcome"],
        serde_json::to_value(trim_busy()).unwrap()
    );
    assert_eq!(pending_of(lab, target), None);
    if trimming {
        assert_eq!(before, 0, "recovery actions before record clear");
        assert_eq!(events(lab, "prune.action"), 1);
    }
}

#[test]
#[ignore = "requires removal"]
fn whole_target_prune_keeps_a_directory_at_the_original_aside_name() {
    use ferric::target::Pending;

    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let pauses = lab.sb.root.join("pauses-directory-removal");
    fs::create_dir(&pauses).unwrap();
    let point = "fsat.before-final-rmdir";
    let spec = format!("{point}:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&pauses, point), "{}", prune_out(&lab));
    let pending = pending_of(&lab, &target).expect("the removal record");
    let Pending::Claiming { previous, .. } = &pending else {
        panic!("{pending:?}");
    };
    let Pending::Deleting { aside, .. } = previous.as_ref() else {
        panic!("{previous:?}");
    };
    fs::create_dir(aside).unwrap();
    let replacement = ferric::target::ids(aside).unwrap();
    go(&pauses, point);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert_eq!(
        ferric::target::ids(aside),
        Some(replacement),
        "{}",
        prune_out(&lab)
    );
}

fn check_interrupted_claim(point: &str, moved: bool) {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let pauses = lab.sb.root.join(format!("pauses-{point}"));
    fs::create_dir(&pauses).unwrap();
    let spec = format!("{point}:{}", pauses.display());
    let first = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&pauses, point));
    let held = pending_of(&lab, &target).expect("the claim record");
    let ferric::target::Pending::Claiming {
        claims,
        trim_verified: None,
        ..
    } = &held
    else {
        panic!("{held:?}");
    };
    assert_eq!(claims[0].aside.is_dir(), !moved);
    assert_eq!(claims[0].claimed.is_dir(), moved);
    drop(first);
    let mut second = prune_cli_to(
        &lab,
        "restart.json",
        "surplus",
        &["--apply"],
        &[("FERRIC_TEST_FAULT", "procscan-skip-uninspectable")],
    );
    assert_eq!(second.wait(), Some(0), "{}", second.stderr());
    let report = fs::read_to_string(lab.sb.root.join("restart.json")).unwrap();
    assert_eq!(claims[0].aside.is_dir(), !moved, "{report}");
    assert_eq!(claims[0].claimed.is_dir(), moved, "{report}");
    let (a, c) = (claims[0].aside.display(), claims[0].claimed.display());
    assert!(report.contains(&format!("{a} -> {c}")), "{report}");
    assert_eq!(pending_of(&lab, &target), Some(held), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn interrupted_claim_after_intent_stays_for_a_person() {
    check_interrupted_claim("prune.claim-recorded", false);
}

#[test]
#[ignore = "requires removal"]
fn interrupted_claim_after_rename_stays_for_a_person() {
    check_interrupted_claim("prune.claim-renamed", true);
}

#[test]
#[ignore = "requires removal"]
fn failed_claim_sync_preserves_the_record_and_both_locations() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let mut first = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[(
            "FERRIC_TEST_FAULT",
            "procscan-skip-uninspectable,claim-sync-error",
        )],
    );
    assert_eq!(first.wait(), Some(0), "{}", first.stderr());
    let held = pending_of(&lab, &target).expect("the claim record");
    let ferric::target::Pending::Claiming { claims, .. } = &held else {
        panic!("{held:?}");
    };
    assert!(claims[0].claimed.is_dir());
    let mut second = prune_cli_to(
        &lab,
        "restart.json",
        "surplus",
        &["--apply"],
        &[("FERRIC_TEST_FAULT", "procscan-skip-uninspectable")],
    );
    assert_eq!(second.wait(), Some(0), "{}", second.stderr());
    let report = fs::read_to_string(lab.sb.root.join("restart.json")).unwrap();
    assert!(claims[0].claimed.is_dir(), "{report}");
    assert!(report.contains("\"result\": \"skipped\""), "{report}");
    assert_eq!(pending_of(&lab, &target), Some(held), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn whole_target_delete_reports_partial_when_clear_fails() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[(
            "FERRIC_TEST_FAULT",
            "procscan-skip-uninspectable,record-w4-before",
        )],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(report.contains("\"result\": \"partial\""), "{report}");
    assert_eq!(events(&lab, "prune.gc"), 1, "{report}");
    assert!(matches!(
        pending_of(&lab, &target),
        Some(ferric::target::Pending::Claiming { .. })
    ));
}

#[test]
#[ignore = "requires removal"]
fn whole_target_delete_keeps_a_replaced_claim_directory() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let pauses = lab.sb.root.join("pauses-claim-dir");
    fs::create_dir(&pauses).unwrap();
    let point = "prune.before-claim-dir-remove";
    let spec = format!("{point}:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&pauses, point), "{}", prune_out(&lab));
    let claim_dir = claimed_path(&lab, &target).parent().unwrap().to_path_buf();
    fs::rename(&claim_dir, lab.sb.root.join("saved-claim-dir")).unwrap();
    fs::create_dir(&claim_dir).unwrap();
    let replacement = ferric::target::ids(&claim_dir).unwrap();
    go(&pauses, point);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert_eq!(
        ferric::target::ids(&claim_dir),
        Some(replacement),
        "{report}"
    );
    assert!(report.contains("\"result\": \"partial\""), "{report}");
    assert!(matches!(
        pending_of(&lab, &target),
        Some(ferric::target::Pending::Claiming { .. })
    ));
}

#[test]
#[ignore = "requires removal"]
fn whole_target_delete_stops_when_the_claim_directory_moves_aside() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let pauses = lab.sb.root.join("pauses-moved-claim-dir");
    fs::create_dir(&pauses).unwrap();
    let point = "prune.unlocked";
    let spec = format!("{point}:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&pauses, point), "{}", prune_out(&lab));
    let claim_dir = claimed_path(&lab, &target).parent().unwrap().to_path_buf();
    let saved = lab.sb.root.join("moved-claim-dir");
    fs::rename(&claim_dir, &saved).unwrap();
    go(&pauses, point);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(saved.join("copy/debug").is_dir(), "{report}");
    assert!(report.contains("\"result\": \"skipped\""), "{report}");
    assert_eq!(events(&lab, "prune.gc"), 0, "{report}");
    assert!(matches!(
        pending_of(&lab, &target),
        Some(ferric::target::Pending::Claiming { .. })
    ));
}

#[test]
#[ignore = "requires removal"]
fn whole_target_delete_skips_stale_conflict_when_claim_moves_during_git_scan() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let pauses = lab.sb.root.join("pauses-git-move");
    fs::create_dir(&pauses).unwrap();
    let spec = format!("prune.unlocked:{0},prune.after-git:{0}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&pauses, "prune.unlocked"), "{}", prune_out(&lab));
    let claimed = claimed_path(&lab, &target);
    fs::write(claimed.join("debug/.git"), "x").unwrap();
    go(&pauses, "prune.unlocked");
    assert!(reached(&pauses, "prune.after-git"), "{}", prune_out(&lab));
    let claim_dir = claimed.parent().unwrap().to_path_buf();
    let saved = lab.sb.root.join("moved-after-git");
    fs::rename(&claim_dir, &saved).unwrap();
    go(&pauses, "prune.after-git");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(saved.join("copy/debug").is_dir(), "{report}");
    assert!(report.contains("\"result\": \"skipped\""), "{report}");
    assert_eq!(events(&lab, "prune.conflict"), 0, "{report}");
    assert!(matches!(
        pending_of(&lab, &target),
        Some(ferric::target::Pending::Claiming { .. })
    ));
}

#[test]
#[ignore = "requires removal"]
fn whole_target_delete_keeps_claim_when_copy_vanishes_before_remove() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let pauses = lab.sb.root.join("pauses-vanished-copy");
    fs::create_dir(&pauses).unwrap();
    let point = "fsat.before-lookup";
    let spec = format!("{point}:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&pauses, point), "{}", prune_out(&lab));
    let claimed = claimed_path(&lab, &target);
    let claim_dir = claimed.parent().unwrap().to_path_buf();
    let saved = lab.sb.root.join("returned-copy");
    fs::rename(&claimed, &saved).unwrap();
    go(&pauses, point);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(saved.join("debug").is_dir(), "{report}");
    assert!(claim_dir.is_dir(), "{report}");
    assert!(report.contains("\"result\": \"skipped\""), "{report}");
    assert_eq!(events(&lab, "prune.gc"), 0, "{report}");
    assert!(matches!(
        pending_of(&lab, &target),
        Some(ferric::target::Pending::Claiming { .. })
    ));
}

#[test]
#[ignore = "requires removal"]
fn whole_target_delete_stops_when_worktree_moves_before_removal() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let pauses = lab.sb.root.join("pauses-moved-wt");
    fs::create_dir(&pauses).unwrap();
    let spec = format!("prune.after-git:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&pauses, "prune.after-git"), "{}", prune_out(&lab));
    let claim_name = claimed_path(&lab, &target)
        .parent()
        .unwrap()
        .file_name()
        .unwrap()
        .to_os_string();
    let moved_wt = lab.sb.root.join("moved-wt");
    fs::rename(&lab.worktrees[0], &moved_wt).unwrap();
    fs::create_dir(&lab.worktrees[0]).unwrap();
    go(&pauses, "prune.after-git");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(
        moved_wt.join(&claim_name).join("copy/debug").is_dir(),
        "{report}"
    );
    assert!(report.contains("\"result\": \"skipped\""), "{report}");
    assert_eq!(events(&lab, "prune.gc"), 0, "{report}");
    assert!(matches!(
        pending_of(&lab, &target),
        Some(ferric::target::Pending::Claiming { .. })
    ));
}

#[test]
#[ignore = "requires removal"]
fn whole_target_delete_keeps_unrelated_empty_dir_at_copy_name() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let pauses = lab.sb.root.join("pauses-final-rmdir");
    fs::create_dir(&pauses).unwrap();
    let spec = format!("fsat.before-final-rmdir:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(
        reached(&pauses, "fsat.before-final-rmdir"),
        "{}",
        prune_out(&lab)
    );
    let claimed = claimed_path(&lab, &target);
    fs::rename(&claimed, lab.sb.root.join("emptied-copy")).unwrap();
    fs::create_dir(&claimed).unwrap();
    let replacement = ferric::target::ids(&claimed).unwrap();
    go(&pauses, "fsat.before-final-rmdir");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert_eq!(ferric::target::ids(&claimed), Some(replacement), "{report}");
    assert!(matches!(
        pending_of(&lab, &target),
        Some(ferric::target::Pending::Claiming { .. })
    ));
}

#[test]
#[ignore = "requires removal"]
fn whole_target_recovery_refuses_absence_in_replacement_worktree_and_legacy_record() {
    let lab = lab(2);
    lab.build(0);
    lab.build(1);
    let home = lab.sb.home();
    // (a) Replacement worktree at same path: recorded parent_ids mismatches.
    let t0 = lab.target(0);
    let id0 = lab.id(&t0);
    let mut e0 = ferric::target::entry(&home, &id0).unwrap();
    let (d0, i0) = ferric::target::ids(&t0).unwrap();
    e0.generation += 1;
    e0.state = "deleting".to_owned();
    let p0 = ferric::target::Pending::Deleting {
        aside: lab.worktrees[0].join(".target.ferric-removing-a-1"),
        dev: d0,
        ino: i0,
        generation: e0.generation,
        parent_ids: ferric::target::ids(&lab.worktrees[0]),
    };
    e0.pending = Some(p0.clone());
    write_entry(&home, &id0, &serde_json::to_vec(&e0).unwrap());
    fs::rename(&lab.worktrees[0], lab.sb.root.join("orig-wt0")).unwrap();
    fs::create_dir(&lab.worktrees[0]).unwrap();
    // (b) Legacy record with parent_ids: None refuses absence clear.
    let t1 = lab.target(1);
    let id1 = lab.id(&t1);
    let mut e1 = ferric::target::entry(&home, &id1).unwrap();
    let (d1, i1) = ferric::target::ids(&t1).unwrap();
    e1.generation += 1;
    e1.state = "deleting".to_owned();
    let p1 = ferric::target::Pending::Deleting {
        aside: lab.worktrees[1].join(".target.ferric-removing-b-1"),
        dev: d1,
        ino: i1,
        generation: e1.generation,
        parent_ids: None,
    };
    e1.pending = Some(p1.clone());
    write_entry(&home, &id1, &serde_json::to_vec(&e1).unwrap());
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[]);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert_eq!(pending_of(&lab, &t0), Some(p0), "{report}");
    assert_eq!(pending_of(&lab, &t1), Some(p1), "{report}");
    assert!(report.contains("no worktree identity"), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn whole_target_delete_refusal_before_first_unlink_counts_zero_bytes() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[(
            "FERRIC_TEST_FAULT",
            "procscan-skip-uninspectable,fsat-remove-list-error",
        )],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(report.contains("\"result\": \"skipped\""), "{report}");
    assert_eq!(events(&lab, "prune.gc"), 0, "{report}");
    assert!(
        claimed_path(&lab, &target).join("debug").is_dir(),
        "{report}"
    );
    assert!(matches!(
        pending_of(&lab, &target),
        Some(ferric::target::Pending::Claiming { .. })
    ));
}

#[test]
#[ignore = "requires removal"]
fn whole_target_claim_fsync_failure_prevents_moving_aside() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[(
            "FERRIC_TEST_FAULT",
            "procscan-skip-uninspectable,record-claim-after",
        )],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    let Some(ferric::target::Pending::Claiming { claims, .. }) = pending_of(&lab, &target) else {
        panic!("expected Claiming record: {report}");
    };
    assert!(claims[0].aside.join("debug").is_dir(), "{report}");
    assert!(!claims[0].claimed.exists(), "{report}");
    assert_eq!(events(&lab, "prune.gc"), 0, "{report}");
}

#[test]
#[ignore = "requires removal"]
fn trim_keeps_a_file_at_the_original_aside_name() {
    use ferric::target::Pending;

    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let deps = target.join("debug/deps");
    fs::write(deps.join("gone.dsym.tar"), b"copy").unwrap();
    let pauses = lab.sb.root.join("pauses-file-removal");
    fs::create_dir(&pauses).unwrap();
    let point = "fsat.before-unlink";
    let spec = format!("{point}:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&pauses, point), "{}", prune_out(&lab));
    let pending = pending_of(&lab, &target).expect("the removal record");
    let Pending::Claiming { previous, .. } = &pending else {
        panic!("{pending:?}");
    };
    let Pending::Trimming { items, .. } = previous.as_ref() else {
        panic!("{previous:?}");
    };
    let aside = &items[0].1;
    fs::write(aside, b"replacement").unwrap();
    go(&pauses, point);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert_eq!(
        fs::read(aside).ok().as_deref(),
        Some(b"replacement".as_slice()),
        "{}",
        prune_out(&lab)
    );
    assert_eq!(pending_of(&lab, &target), None);
}

fn check_private_trim_name(recovery: bool) {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let (point, faults) = if recovery {
        one_copy_record(&lab);
        ("prune.recovery-record-clear", "procscan-skip-uninspectable")
    } else {
        fs::write(target.join("debug/deps/gone.dsym.tar"), b"copy").unwrap();
        (
            "prune.w4-after-try",
            "procscan-skip-uninspectable,record-w4-before#1",
        )
    };
    let pauses = lab.sb.root.join("pauses-trim-clear");
    fs::create_dir(&pauses).unwrap();
    let spec = format!("{point}:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[("FERRIC_TEST_PAUSE", &spec), ("FERRIC_TEST_FAULT", faults)],
    );
    assert!(reached(&pauses, point), "{}", prune_out(&lab));
    let record = pending_of(&lab, &target);
    let Some(ferric::target::Pending::Claiming { claims, .. }) = &record else {
        panic!("{record:?}");
    };
    let claim = &claims[0];
    let dir = claim.claimed.parent().unwrap();
    assert!(!dir.exists());
    let private = dir.with_file_name(claim.dir_rm.as_ref().unwrap());
    fs::create_dir(&private).unwrap();
    go(&pauses, point);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert_eq!(pending_of(&lab, &target), record, "{report}");
    assert!(private.is_dir(), "{report}");
    assert!(report.contains("removal claim held"), "{report}");
    assert!(report.contains(&private.display().to_string()), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn ordinary_trim_holds_a_private_directory_at_clear_retry() {
    check_private_trim_name(false);
}

#[test]
#[ignore = "requires removal"]
fn trimming_recovery_holds_a_private_directory_at_clear() {
    check_private_trim_name(true);
}

fn two_copy_retained_record(lab: &Lab) -> (PathBuf, PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt as _;

    let (target, aside_ok, mut pending) = one_copy_record(lab);
    let aside_kept = target.join("debug/incremental/.kept.ferric-trim-1-1");
    fs::create_dir_all(aside_kept.join("inner")).unwrap();
    fs::write(aside_kept.join("inner/data"), b"kept").unwrap();
    let kept_ids = ferric::target::ids(&aside_kept);
    let ferric::target::Pending::Trimming { items, ids } = &mut pending else {
        unreachable!();
    };
    items.push((target.join("debug/incremental/kept"), aside_kept.clone()));
    ids.push(kept_ids);
    let home = lab.sb.home();
    let id = lab.id(&target);
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.pending = Some(pending);
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    fs::set_permissions(aside_kept.join("inner"), fs::Permissions::from_mode(0o000)).unwrap();
    (target, aside_ok, aside_kept)
}

#[test]
#[ignore = "requires removal"]
fn trim_claim_errors_report_each_retained_copy_once() {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};

    for (point, fault, cause, swap) in [
        (
            "prune.before-claim-dir-remove",
            "claim-stage-sync-error",
            "sync claim dir: injected staging sync error",
            false,
        ),
        (
            "prune.claim-renamed",
            "claim-sync-error",
            "a directory could not be synced: injected claim sync error",
            false,
        ),
        (
            "prune.claim-renamed",
            "claim-sync-error",
            "the claimed copy changed",
            true,
        ),
    ] {
        let lab = lab(1);
        lab.build(0);
        let (target, aside, kept) = two_copy_retained_record(&lab);
        let original = pending_of(&lab, &target).unwrap();
        let bytes: u64 = ["", "nested", "nested/data"]
            .map(|name| fs::metadata(aside.join(name)).unwrap().blocks() * 512)
            .into_iter()
            .sum();
        let faults = format!("procscan-skip-uninspectable,{fault}");
        let (mut pruner, pauses) = pause_record_update(&lab, "live", point, &faults);
        let path = if point == "prune.claim-renamed" {
            assert_claiming(&lab, &target, &original, point);
            assert!(!aside.try_exists().unwrap());
            claimed_path(&lab, &target)
        } else {
            assert_eq!(pending_of(&lab, &target).as_ref(), Some(&original));
            aside
        };
        let record = pending_of(&lab, &target);
        let saved = lab.sb.root.join("saved-copy");
        if swap {
            fs::rename(&path, &saved).unwrap();
            fs::create_dir(&path).unwrap();
        }
        go(&pauses, point);
        assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
        fs::set_permissions(kept.join("inner"), fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(pending_of(&lab, &target), record);
        assert!(path.is_dir());
        let copy = if swap { &saved } else { &path };
        assert_eq!(fs::read(copy.join("nested/data")).unwrap(), b"data");
        assert_eq!(fs::read(kept.join("inner/data")).unwrap(), b"kept");
        let report: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
        let outcome = &report["leftovers"][0]["outcome"];
        assert_eq!(outcome["result"], "failed", "{outcome}");
        let error = outcome["error"].as_str().unwrap();
        assert!(error.starts_with(cause), "{error}");
        let (total, unknown) = if swap { (0, 2) } else { (bytes, 1) };
        let count = format!(
            "2 trim asides stay aside with their record \
             ({total} bytes, {unknown} not measured)"
        );
        assert_eq!(error.matches(&count).count(), 1, "{error}");
        assert_eq!(events(&lab, "prune.action"), 2);
        for (item, size) in [(&path, (!swap).then_some(bytes)), (&kept, None)] {
            let event = trim_item_event(&lab, item);
            assert_eq!(event["action"], "finish");
            assert_eq!(event["result"]["result"], "skipped");
            assert_eq!(event["bytes"], 0);
            assert_eq!(event.get("aside_bytes"), Some(&serde_json::json!(size)));
        }
    }
}

#[test]
#[ignore = "requires removal"]
fn trim_claim_failure_does_not_measure_a_copy_under_a_replaced_parent() {
    let lab = lab(1);
    lab.build(0);
    let (target, aside, pending) = one_copy_record(&lab);
    let ids = ferric::target::ids(&aside).unwrap();
    let point = "prune.before-claim-dir-remove";
    let faults = "procscan-skip-uninspectable,claim-stage-sync-error";
    let (mut pruner, pauses) = pause_record_update(&lab, "live", point, faults);
    let parent = aside.parent().unwrap();
    let saved = lab.sb.root.join("saved-parent");
    fs::rename(parent, &saved).unwrap();
    fs::create_dir(parent).unwrap();
    fs::write(&aside, b"replacement").unwrap();
    go(&pauses, point);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let original = saved.join(aside.file_name().unwrap());
    assert_eq!(ferric::target::ids(&original), Some(ids));
    assert_eq!(fs::read(original.join("nested/data")).unwrap(), b"data");
    assert_eq!(fs::read(&aside).unwrap(), b"replacement");
    assert_eq!(pending_of(&lab, &target), Some(pending));
    let event = trim_item_event(&lab, &aside);
    assert_eq!(event.get("aside_bytes"), Some(&serde_json::Value::Null));
    assert_eq!(event["bytes"], 0);
    let report: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
    let outcome = &report["leftovers"][0]["outcome"];
    assert_eq!(outcome["result"], "failed");
    assert_eq!(
        outcome["error"],
        "sync claim dir: injected staging sync error; \
        1 trim asides stay aside with their record (0 bytes, 1 not measured)"
    );
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_reports_two_claimed_copies_and_one_aside() {
    use std::os::unix::fs::MetadataExt as _;

    let lab = lab(1);
    let target = cleanup_copies(&lab, true, 3);
    let original = pending_of(&lab, &target).unwrap();
    let ferric::target::Pending::Trimming { items, .. } = &original else {
        panic!("expected trimming record");
    };
    for (index, (_, aside)) in items.iter().enumerate() {
        fs::write(aside, vec![42; (index + 1) * 16384]).unwrap();
    }
    let point = "prune.claim-recorded";
    let (mut pruner, pauses) =
        pause_record_update(&lab, "live", point, "procscan-skip-uninspectable");
    let record = pending_of(&lab, &target).unwrap();
    let ferric::target::Pending::Claiming {
        previous, claims, ..
    } = &record
    else {
        panic!("expected claiming record");
    };
    assert_eq!(previous.as_ref(), &original);
    assert_eq!(claims.len(), 3);
    let third = claims[2].claimed.parent().unwrap();
    fs::rename(third, lab.sb.root.join("third-claim")).unwrap();
    fs::create_dir(third).unwrap();
    go(&pauses, point);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert_eq!(pending_of(&lab, &target).as_ref(), Some(&record));
    let report: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
    let outcome = &report["leftovers"][0]["outcome"];
    assert_eq!(outcome["result"], "failed");
    let error = outcome["error"].as_str().unwrap();
    assert!(error.starts_with("the aside copy or claim directory changed"));
    let paths = [&claims[0].claimed, &claims[1].claimed, &claims[2].aside];
    let sizes = paths.map(|path| fs::metadata(path).unwrap().blocks() * 512);
    let total: u64 = sizes.iter().sum();
    let count = format!("3 trim asides stay aside with their record ({total} bytes)");
    assert_eq!(error.matches(&count).count(), 1, "partial claim: {error}");
    assert_eq!(events(&lab, "prune.action"), 3);
    for ((path, bytes), claim) in paths.into_iter().zip(sizes).zip(claims) {
        assert_eq!(ferric::target::ids(path), Some(claim.ids));
        let event = trim_item_event(&lab, path);
        assert_eq!(event["action"], "finish");
        assert_eq!(event["result"]["result"], "skipped");
        assert_eq!(event["bytes"], 0);
        assert_eq!(event["aside_bytes"], bytes);
    }
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_restores_trimming_record_for_retained_copy() {
    use std::os::unix::fs::PermissionsExt as _;

    let lab = lab(1);
    lab.build(0);
    let (target, aside_ok, aside_kept) = two_copy_retained_record(&lab);
    let mut first = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[("FERRIC_TEST_FAULT", "procscan-skip-uninspectable")],
    );
    assert_eq!(first.wait(), Some(0), "{}", first.stderr());
    let report = prune_out(&lab);
    assert!(!aside_ok.exists(), "{report}");
    assert!(aside_kept.is_dir(), "{report}");
    assert!(
        matches!(
            pending_of(&lab, &target),
            Some(ferric::target::Pending::Trimming { ref items, .. })
                if items.len() == 1 && items[0].1 == aside_kept
        ),
        "{report} {:?}",
        pending_of(&lab, &target)
    );
    fs::set_permissions(aside_kept.join("inner"), fs::Permissions::from_mode(0o755)).unwrap();
    let mut second = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[("FERRIC_TEST_FAULT", "procscan-skip-uninspectable")],
    );
    assert_eq!(second.wait(), Some(0), "{}", second.stderr());
    assert!(!aside_kept.exists(), "{}", prune_out(&lab));
    assert_eq!(pending_of(&lab, &target), None, "{}", prune_out(&lab));
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_keeps_the_claim_when_the_retained_parent_sync_fails() {
    use std::os::unix::fs::PermissionsExt as _;

    let lab = lab(1);
    lab.build(0);
    let (target, aside_ok, aside_kept) = two_copy_retained_record(&lab);
    let kept_ids = ferric::target::ids(&aside_kept).unwrap();
    let home = lab.sb.home();
    let id = lab.id(&target);
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.state = "active".to_owned();
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    let point = "prune.trim-proof-synced";
    let faults = "procscan-skip-uninspectable,retained-parent-sync-error";
    let (mut pruner, pauses) = pause_record_update(&lab, "live", point, faults);
    let claim = ferric::target::entry(&home, &id).unwrap();
    assert!(matches!(
        &claim.pending,
        Some(ferric::target::Pending::Claiming {
            trim_verified: Some(_),
            ..
        })
    ));
    assert_eq!(claim.state, "active");
    assert_claiming(&lab, &target, entry.pending.as_ref().unwrap(), "trim claim");
    let unchanged = unchanged_registration(&lab, &target);
    go(&pauses, point);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    fs::set_permissions(aside_kept.join("inner"), fs::Permissions::from_mode(0o755)).unwrap();
    let report: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
    let outcome = &report["leftovers"][0]["outcome"];
    assert_eq!(outcome["result"], "partial", "{report}");
    let error = outcome["error"].as_str().unwrap();
    let sync = "a directory could not be synced: injected parent sync error";
    assert_eq!(error.matches(sync).count(), 1, "{error}");
    assert_eq!(ferric::target::entry(&home, &id).unwrap(), claim);
    unchanged();
    assert!(!aside_ok.try_exists().unwrap());
    assert_eq!(ferric::target::ids(&aside_kept), Some(kept_ids));

    let result = finish_leftovers_after_the_lock(&lab);
    assert!(
        matches!(&result, Outcome::Skipped { reason } if reason.contains("Unclaimed asides remain")),
        "{result:?}"
    );
    let retained = ferric::target::entry(&home, &id).unwrap();
    assert_eq!(retained.state, "active");
    let Some(ferric::target::Pending::Trimming { items, ids }) = retained.pending else {
        panic!("expected a trim record");
    };
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].1, aside_kept);
    assert_eq!(ids, [Some(kept_ids)]);
    assert_eq!(fs::read(aside_kept.join("inner/data")).unwrap(), b"kept");
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_keeps_claiming_when_retained_restore_fails() {
    use std::os::unix::fs::PermissionsExt as _;

    let lab = lab(1);
    lab.build(0);
    let (target, aside_ok, aside_kept) = two_copy_retained_record(&lab);
    let mut first = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[(
            "FERRIC_TEST_FAULT",
            "procscan-skip-uninspectable,record-w4-before",
        )],
    );
    assert_eq!(first.wait(), Some(0), "{}", first.stderr());
    fs::set_permissions(aside_kept.join("inner"), fs::Permissions::from_mode(0o755)).unwrap();
    let report = prune_out(&lab);
    assert!(!aside_ok.exists(), "{report}");
    assert!(aside_kept.is_dir(), "{report}");
    assert!(
        report.contains("recovery checks the trim claim"),
        "{report}"
    );
    assert!(matches!(
        pending_of(&lab, &target),
        Some(ferric::target::Pending::Claiming { .. })
    ));
    let kept_ids = ferric::target::ids(&aside_kept);
    fs::rename(&aside_kept, lab.sb.root.join("kept")).unwrap();
    let outcome = finish_leftovers_after_the_lock(&lab);
    assert!(
        matches!(&outcome, Outcome::Skipped { reason } if reason.contains("Unclaimed asides remain")),
        "{outcome:?}"
    );
    let Some(ferric::target::Pending::Trimming { items, ids }) = pending_of(&lab, &target) else {
        panic!("{outcome:?}");
    };
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].1, aside_kept);
    assert_eq!(ids, [kept_ids]);
}

#[test]
#[ignore = "requires removal"]
fn ordinary_trim_refuses_claimed_directory_with_marker_added_after_claim() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let claimed = std::cell::RefCell::new(PathBuf::new());
    let (_inc, _old, report) = trim_with_faults(&lab, "", Some("prune.claim-renamed"), &|_, _| {
        let p = claimed_path(&lab, &target);
        fs::write(p.join("s").join(ferric::target::MARKER), b"{}").unwrap();
        *claimed.borrow_mut() = p;
    });
    assert!(claimed.borrow().is_dir(), "marked copy deleted: {report}");
    assert!(!report.contains("\"result\": \"done\""), "{report}");
    assert!(matches!(
        pending_of(&lab, &target),
        Some(ferric::target::Pending::Claiming { .. })
    ));
}

#[test]
#[ignore = "requires removal"]
fn paced_ordinary_trim_keeps_trimming_record_when_budget_defers_copy() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    for n in 0..3 {
        let dir = t.join(format!("debug/incremental/w-{n}"));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("f"), vec![b'x'; 64 << 10]).unwrap();
        age(&dir, 30);
    }
    let home = lab.sb.home();
    let cfg = lab.cfg();
    let hints = lab.hints(&[(&lab.worktrees[0], "live")]);
    let plan = lab.plan_for(&cfg, Some(&hints), &t);
    let limits = ferric::pace::Limits {
        batch_bytes: 1 << 30,
        pause: Duration::from_secs(120),
        day_bytes: two_files(),
    };
    let mut pacer = ferric::pace::Pacer::with_clock(&home, limits, || DAY_MS + 1, |_| {});
    let outcome = prune::apply_paced(&home, &cfg, Some(&hints), &plan, &idle, &mut pacer);
    assert!(matches!(outcome, Outcome::Deferred { .. }), "{outcome:?}");
    assert!(matches!(
        pending_of(&lab, &t),
        Some(ferric::target::Pending::Trimming { .. })
    ));
}

fn pause_trim_cleanup(lab: &Lab, point: &str) -> (Supervised, PathBuf, PathBuf) {
    pause_cleanup_with(lab, point, "procscan-skip-uninspectable")
}

fn pause_cleanup_with(lab: &Lab, point: &str, faults: &str) -> (Supervised, PathBuf, PathBuf) {
    let (pruner, pauses) = pause_record_update(lab, "live", point, faults);
    let copy = claimed_path(lab, &lab.target(0));
    let dir = copy.parent().unwrap().to_path_buf();
    if point == "prune.before-trim-record-update" {
        assert!(!dir.try_exists().unwrap());
    } else {
        assert!(fs::read_dir(&dir).unwrap().next().is_none());
    }
    (pruner, pauses, dir)
}

fn pause_record_update(lab: &Lab, state: &str, point: &str, faults: &str) -> (Supervised, PathBuf) {
    let pauses = lab.sb.root.join("pauses-record");
    fs::create_dir(&pauses).unwrap();
    let spec = format!("{point}:{}", pauses.display());
    let trace = pauses.join("trace");
    let env = [
        ("FERRIC_TEST_PAUSE", spec.as_str()),
        ("FERRIC_TEST_FAULT", faults),
        ("FERRIC_TEST_TRACE", trace.to_str().unwrap()),
    ];
    let pruner = prune_cli(lab, state, &["--apply"], &env);
    assert!(reached(&pauses, point), "{}", prune_out(lab));
    (pruner, pauses)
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

#[test]
#[ignore = "requires removal"]
fn trim_recovery_reports_progress_at_an_unconfirmed_record_update() {
    for case in ["absent", "cleared", "removed", "empty", "retained"] {
        let lab = lab(1);
        let retained = case == "retained";
        let target = cleanup_copies(&lab, true, if retained { 2 } else { 1 });
        let Some(ferric::target::Pending::Trimming { items, .. }) = pending_of(&lab, &target)
        else {
            panic!("expected a trimming record");
        };
        let aside = &items[0].1;
        let removed = !matches!(case, "absent" | "cleared");
        if !removed {
            fs::rename(aside, lab.sb.root.join("saved-copy")).unwrap();
        } else if case == "empty" {
            fs::write(aside, b"").unwrap();
        } else {
            fs::write(aside, vec![42; 16384]).unwrap();
        }
        let bytes = prune::walk_allocated(aside);
        if case == "empty" {
            assert_eq!(bytes, 0);
        }
        let point = if retained {
            fs::rename(&items[1].1, lab.sb.root.join("original")).unwrap();
            fs::write(&items[1].1, b"replacement").unwrap();
            "prune.before-retained-update"
        } else {
            "prune.recovery-record-clear"
        };
        let (mut pruner, pauses) =
            pause_record_update(&lab, "live", point, "procscan-skip-uninspectable");
        assert!(!aside.try_exists().unwrap());
        let home = lab.sb.home();
        let id = lab.id(&target);
        let registry = ferric::fsat::Dir::open(&home.targets_dir()).unwrap();
        let name = format!("{id}.json");
        if matches!(case, "cleared" | "empty") {
            let mut entry = ferric::target::entry(&home, &id).unwrap();
            entry.pending = None;
            entry.state = "active".to_owned();
            write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
        } else {
            registry
                .rename_new(name.as_ref(), "saved".as_ref())
                .unwrap();
        }
        let expected = registry.read_text(name.as_ref()).unwrap();
        go(&pauses, point);
        assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
        assert_eq!(registry.read_text(name.as_ref()).unwrap(), expected);
        let report: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
        let outcome = &report["leftovers"][0]["outcome"];
        if removed {
            assert_eq!(outcome["result"], "partial", "trim {case}: {outcome}");
            assert_eq!(outcome["bytes"], bytes);
            if retained {
                assert_eq!(fs::read(&items[1].1).unwrap(), b"replacement");
                let error = outcome["error"].as_str().unwrap();
                assert!(error.ends_with(UNCONFIRMED_TRIM_CLAIM), "retained: {error}");
            } else {
                assert_eq!(outcome["error"], UNCONFIRMED_TRIM_CLAIM);
            }
        } else {
            assert_eq!(outcome["result"], "skipped", "trim {case}: {outcome}");
            assert_eq!(outcome["reason"], UNCONFIRMED_RECORD);
        }
    }
}

enum CleanupClear {
    Apply,
    Recovery,
    MissingRegistration,
    MissingRegistry,
}

fn check_trim_cleanup_after_clear(case: CleanupClear) {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let recovery = !matches!(case, CleanupClear::Apply);
    let (outcomes, item) = if recovery {
        let aside = one_copy_record(&lab).1;
        fs::write(aside.join("nested/data"), vec![42; 16384]).unwrap();
        ("leftovers", aside)
    } else {
        let item = target.join("debug/deps/gone.dsym.tar");
        fs::write(&item, vec![42; 16384]).unwrap();
        ("results", item)
    };
    let bytes = prune::walk_allocated(&item);
    assert!(bytes > 0);
    let point = "prune.before-trim-cleanup-lease";
    let (mut first, pauses, dir) = pause_trim_cleanup(&lab, point);
    let ids = ferric::target::ids(&dir).unwrap();
    let home = lab.sb.home();
    let id = lab.id(&target);
    let (parent, name) = match case {
        CleanupClear::MissingRegistry => (home.root().to_owned(), "targets".to_owned()),
        _ => (home.targets_dir(), format!("{id}.json")),
    };
    let parent = ferric::fsat::Dir::open_last(&parent).unwrap();
    let cleared = match case {
        CleanupClear::MissingRegistration | CleanupClear::MissingRegistry => {
            parent.rename_new(name.as_ref(), "saved".as_ref()).unwrap();
            None
        }
        CleanupClear::Apply | CleanupClear::Recovery => {
            let mut entry = ferric::target::entry(&home, &id).unwrap();
            entry.pending = None;
            entry.state = "active".to_owned();
            write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
            Some((entry, unchanged_registration(&lab, &target)))
        }
    };
    go(&pauses, point);
    assert_eq!(first.wait(), Some(0), "{}", first.stderr());
    if let Some((entry, unchanged)) = cleared {
        assert_eq!(ferric::target::entry(&home, &id).unwrap(), entry);
        unchanged();
    } else {
        assert_eq!(parent.ids(name.as_ref()).unwrap(), None);
    }
    assert_eq!(ferric::target::ids(&dir), Some(ids));
    assert!(fs::read_dir(dir).unwrap().next().is_none());
    let report: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
    let outcome = &report[outcomes][0]["outcome"];
    let note = UNCONFIRMED_TRIM_CLAIM;
    let prefix = if recovery {
        ""
    } else {
        "the copies were deleted, but "
    };
    assert_eq!(outcome["result"], "partial", "claim cleanup: {outcome}");
    assert_eq!(outcome["bytes"], bytes);
    assert_eq!(trim_item_event(&lab, &item)["bytes"], bytes);
    assert_eq!(outcome["error"], format!("{prefix}{note}"));
}

#[test]
#[ignore = "requires removal"]
fn trim_cleanup_leaves_the_empty_directory_when_recovery_clears_the_claim() {
    check_trim_cleanup_after_clear(CleanupClear::Apply);
}

#[test]
#[ignore = "requires removal"]
fn trim_cleanup_reports_the_removed_copy_when_another_pruner_clears_the_claim() {
    check_trim_cleanup_after_clear(CleanupClear::Recovery);
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_reports_a_missing_registration_during_cleanup() {
    check_trim_cleanup_after_clear(CleanupClear::MissingRegistration);
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_reports_a_missing_registry_during_cleanup() {
    check_trim_cleanup_after_clear(CleanupClear::MissingRegistry);
}

#[test]
#[ignore = "requires removal"]
fn trim_cleanup_reports_the_record_of_another_trim() {
    let point = "prune.before-trim-cleanup-lease";
    check_other_trim(point, false);
    check_other_trim(point, true);
}

#[test]
#[ignore = "requires removal"]
fn trim_cleanup_reports_a_pending_record_at_the_final_check() {
    check_other_trim("prune.before-trim-record-update", false);
}

fn check_other_trim(point: &str, sync_error: bool) {
    use std::os::unix::fs::MetadataExt as _;
    let lab = lab(1);
    let target = cleanup_copies(&lab, false, 1);
    let item = target.join("debug/deps/gone-0.dsym.tar");
    let bytes = fs::metadata(&item).unwrap().blocks() * 512;
    let faults = if sync_error {
        "procscan-skip-uninspectable,trim-delete-sync-error"
    } else {
        "procscan-skip-uninspectable"
    };
    let (mut first, pauses, dir) = pause_cleanup_with(&lab, point, faults);
    let ids = ferric::target::ids(&dir);
    let next = target.join("debug/incremental/w-next");
    fs::create_dir_all(next.join("s")).unwrap();
    fs::write(next.join("s/data"), b"other").unwrap();
    age(&next, 30);
    let other = target.join("debug/incremental/.w-next.ferric-trim-1-1");
    fs::rename(&next, &other).unwrap();
    fs::write(other.join("s").join(ferric::target::MARKER), b"{}").unwrap();
    let home = lab.sb.home();
    let id = lab.id(&target);
    let mut replacement = ferric::target::entry(&home, &id).unwrap();
    replacement.state = "trimming".to_owned();
    replacement.pending = Some(ferric::target::Pending::Trimming {
        items: vec![(next, other.clone())],
        ids: vec![Some(ferric::target::ids(&other).unwrap())],
    });
    write_entry(&home, &id, &serde_json::to_vec(&replacement).unwrap());
    let entry = || ferric::target::entry(&lab.sb.home(), &lab.id(&target)).unwrap();
    let retained = entry();
    let unchanged = unchanged_registration(&lab, &target);
    go(&pauses, point);
    assert_eq!(first.wait(), Some(0), "{}", first.stderr());
    unchanged();
    assert_eq!(entry(), retained);
    assert_eq!(ferric::target::ids(&dir), ids);
    assert_eq!(fs::read(other.join("s/data")).unwrap(), b"other");
    let report: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
    let outcome = &report["results"][0]["outcome"];
    assert_eq!(outcome["result"], "partial", "other trim: {outcome}");
    let error = outcome["error"].as_str().unwrap();
    let replaced = "a different record is pending for this target";
    let sync = "a parent directory could not be synced after deletion";
    assert_eq!(error.matches(replaced).count(), 1, "{error}");
    assert_eq!(
        error.matches(sync).count(),
        usize::from(sync_error),
        "{error}"
    );
    assert_eq!(outcome["bytes"], bytes);
    assert_eq!(trim_item_event(&lab, &item)["bytes"], bytes);
}

#[test]
#[ignore = "requires removal"]
fn trim_cleanup_reports_a_pending_record_for_an_unclaimed_aside() {
    check_unclaimed_aside(false);
    check_unclaimed_aside(true);
}

fn check_unclaimed_aside(marked: bool) {
    let lab = lab(1);
    lab.build(0);
    let (target, aside, _) = one_copy_record(&lab);
    let home = lab.sb.home();
    let id = lab.id(&target);
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    let other = target.join("debug/incremental/.gone.ferric-trim-1-1");
    if marked {
        fs::create_dir(&other).unwrap();
        fs::write(other.join(ferric::target::MARKER), b"marker").unwrap();
    }
    if let Some(ferric::target::Pending::Trimming { items, ids }) = &mut entry.pending {
        items.push((target.join("debug/incremental/gone"), other.clone()));
        ids.push(Some(ferric::target::ids(&other).unwrap_or((1, 1))));
    }
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    let point = "prune.before-trim-cleanup-lease";
    let (mut first, pauses, dir) = pause_trim_cleanup(&lab, point);
    if let Some(ferric::target::Pending::Trimming { items, ids }) = &mut entry.pending {
        items.remove(0);
        ids.remove(0);
    }
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    let retained = ferric::target::entry(&home, &id).unwrap();
    let unchanged = unchanged_registration(&lab, &target);
    go(&pauses, point);
    assert_eq!(first.wait(), Some(0), "{}", first.stderr());
    assert_eq!(ferric::target::entry(&home, &id).unwrap(), retained);
    unchanged();
    assert!(
        matches!(retained.pending, Some(ferric::target::Pending::Trimming { items, .. })
        if items.len() == 1 && items[0].1 == other)
    );
    assert!(dir.is_dir(), "directory for replacement record");
    assert!(fs::read_dir(dir).unwrap().next().is_none());
    let report: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
    let outcome = &report["leftovers"][0]["outcome"];
    assert_eq!(outcome["result"], "partial", "pending record: {outcome}");
    let error = outcome["error"].as_str().unwrap();
    assert_eq!(error.contains("failed verification"), marked, "{error}");
    assert!(error.contains("record is pending"), "pending note: {error}");
    assert!(outcome["bytes"].as_u64().unwrap() > 0);
    assert_eq!(outcome["bytes"], trim_item_event(&lab, &aside)["bytes"]);
}

#[test]
#[ignore = "requires removal"]
fn trim_cleanup_holds_the_target_lease_during_directory_removal() {
    let lab = lab(1);
    lab.build(0);
    let (target, _, _) = one_copy_record(&lab);
    let point = "prune.before-claim-dir-remove";
    let (mut pruner, pauses, dir) = pause_trim_cleanup(&lab, point);
    let lease = ferric::lease::try_exclusive(&lab.sb.home(), &lab.id(&target)).unwrap();
    let busy = lease.is_none();
    drop(lease);
    go(&pauses, point);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(busy, "lease during directory removal");
    assert!(!dir.exists());
    assert_eq!(pending_of(&lab, &target), None);
}

fn check_busy_trim_cleanup(recovery: bool, contents: &[u8]) {
    use std::os::unix::fs::MetadataExt as _;
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let (outcomes, path, file) = if recovery {
        let (_, aside, _) = one_copy_record(&lab);
        ("leftovers", aside.clone(), aside.join("nested/data"))
    } else {
        let item = target.join("debug/deps/gone.dsym.tar");
        ("results", item.clone(), item)
    };
    fs::write(&file, contents).unwrap();
    let bytes = fs::metadata(file).unwrap().blocks() * 512;
    let point = "prune.before-trim-cleanup-lease";
    let (mut pruner, pauses, dir) = pause_trim_cleanup(&lab, point);
    let record = pending_of(&lab, &target);
    let unchanged = unchanged_registration(&lab, &target);
    let ids = ferric::target::ids(&dir).unwrap();
    let lease = ferric::lease::try_exclusive(&lab.sb.home(), &lab.id(&target))
        .unwrap()
        .unwrap();
    go(&pauses, point);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    drop(lease);
    assert_eq!(
        ferric::target::ids(&dir),
        Some(ids),
        "directory on busy lease"
    );
    assert_eq!(pending_of(&lab, &target), record);
    unchanged();
    let report = prune_out(&lab);
    assert!(report.contains("the lease is busy"), "{report}");
    let json: serde_json::Value = serde_json::from_str(&report).unwrap();
    let outcome = &json[outcomes][0]["outcome"];
    assert_eq!(outcome["result"], "partial", "cleanup result: {outcome}");
    assert!(outcome["error"].as_str().unwrap().contains("copy removed"));
    assert_eq!(outcome["bytes"], bytes);
    let event = trim_item_event(&lab, &path);
    assert_eq!(event["result"]["result"], "partial");
    assert_eq!(event["bytes"], bytes);
    assert_eq!(events(&lab, "prune.gc"), usize::from(bytes > 0));
}

#[test]
#[ignore = "requires removal"]
fn trim_cleanup_keeps_the_claim_when_the_target_lease_is_busy() {
    check_busy_trim_cleanup(true, b"data");
}

#[test]
#[ignore = "requires removal"]
fn trim_cleanup_reports_an_empty_file_removal_when_busy() {
    check_busy_trim_cleanup(false, b"");
}

#[test]
#[ignore = "requires removal"]
fn trim_cleanup_reports_an_empty_recovery_copy_when_busy() {
    check_busy_trim_cleanup(true, b"");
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

enum CleanupCheck {
    Busy,
    BusyAfterMatch,
    BusyAfterRetry,
    Stable,
    EqualRecord,
}

fn check_cleanup_pass(recovery: bool, check: CleanupCheck) {
    let lab = lab(1);
    let target = cleanup_copies(&lab, recovery, 3);
    let late = matches!(check, CleanupCheck::BusyAfterMatch);
    let retry = matches!(check, CleanupCheck::BusyAfterRetry);
    let busy = late || retry || matches!(check, CleanupCheck::Busy);
    let next = "prune.before-next-cleanup-lease";
    let slept = "lease.retry-sleep";
    let point = if late {
        next
    } else {
        "prune.before-trim-cleanup-lease"
    };
    let pauses = lab.sb.root.join("pauses");
    fs::create_dir(&pauses).unwrap();
    let dir = pauses.display();
    let mut spec = format!("{point}:{dir}");
    if retry {
        spec.push_str(&format!(",{slept}:{dir},{next}:{dir}"));
    }
    let trace = lab.sb.root.join("trace");
    let mut env = vec![("FERRIC_TEST_TRACE", trace.to_str().unwrap())];
    match check {
        CleanupCheck::Busy | CleanupCheck::BusyAfterMatch | CleanupCheck::BusyAfterRetry => {
            env.push(("FERRIC_TEST_PAUSE", &spec));
            env.push((
                "FERRIC_TEST_FAULT",
                "procscan-skip-uninspectable,trace-cleanup-sleeps",
            ));
        }
        CleanupCheck::EqualRecord => env.push((
            "FERRIC_TEST_FAULT",
            "procscan-skip-uninspectable,trim-equal-record",
        )),
        CleanupCheck::Stable => {}
    }
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &env);
    let hold = |point| {
        assert!(reached(&pauses, point), "{}", prune_out(&lab));
        let lease = ferric::lease::try_exclusive(&lab.sb.home(), &lab.id(&target))
            .unwrap()
            .unwrap();
        go(&pauses, point);
        lease
    };
    let lease = busy.then(|| {
        let first = hold(point);
        if !retry {
            return first;
        }
        assert!(reached(&pauses, slept));
        first.unlock().unwrap();
        drop(first);
        go(&pauses, slept);
        hold(next)
    });
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    drop(lease);
    let log = fs::read_to_string(trace).unwrap();
    let count = |marker: &str| log.lines().filter(|line| line.ends_with(marker)).count();
    assert_eq!(count("prune.cleanup-attempt"), 3, "{log}");
    if busy {
        assert!(prune_out(&lab).contains("the lease is busy"));
        assert_eq!(count("prune.cleanup-decode"), usize::from(late || retry));
        let (_, later) = log.split_once("prune.cleanup-retry").unwrap();
        let following = later.matches("prune.cleanup-attempt\n").count();
        assert_eq!(following, 2 - usize::from(late));
        let sleeps: Vec<_> = log
            .split("prune.cleanup-attempt\n")
            .skip(1)
            .map(|attempt| {
                let (calls, _) = attempt.split_once("prune.cleanup-attempt-end").unwrap();
                calls.matches("lease.retry-sleep").count()
            })
            .collect();
        let expected = match check {
            CleanupCheck::BusyAfterRetry => [1, 0, 0],
            CleanupCheck::BusyAfterMatch => [0, 9, 0],
            _ => [9, 0, 0],
        };
        assert_eq!(sleeps, expected, "cleanup sleeps: late={late}");
        assert_eq!(count("prune.cleanup-retry"), 1, "cleanup retry windows");
    } else {
        assert_eq!(pending_of(&lab, &target), None);
        let expected = 1 + usize::from(matches!(check, CleanupCheck::EqualRecord));
        assert_eq!(count("prune.cleanup-decode"), expected, "cleanup decodes");
    }
}

#[test]
#[ignore = "requires removal"]
fn trim_cleanup_shares_one_retry_window() {
    check_cleanup_pass(false, CleanupCheck::Busy);
}

#[test]
#[ignore = "requires removal"]
fn trim_cleanup_shares_one_recovery_retry_window() {
    check_cleanup_pass(true, CleanupCheck::Busy);
}

#[test]
#[ignore = "requires removal"]
fn trim_cleanup_retries_when_the_second_lease_is_busy() {
    check_cleanup_pass(false, CleanupCheck::BusyAfterMatch);
}

#[test]
#[ignore = "requires removal"]
fn trim_cleanup_retries_when_the_second_recovery_lease_is_busy() {
    check_cleanup_pass(true, CleanupCheck::BusyAfterMatch);
}

#[test]
#[ignore = "requires removal"]
fn trim_cleanup_skips_the_wait_after_a_successful_retry() {
    check_cleanup_pass(false, CleanupCheck::BusyAfterRetry);
}

#[test]
#[ignore = "requires removal"]
fn trim_cleanup_skips_the_wait_after_a_successful_recovery_retry() {
    check_cleanup_pass(true, CleanupCheck::BusyAfterRetry);
}

#[test]
#[ignore = "requires removal"]
fn trim_cleanup_reuses_an_unchanged_registration() {
    check_cleanup_pass(false, CleanupCheck::Stable);
}

#[test]
#[ignore = "requires removal"]
fn trim_cleanup_reuses_an_unchanged_recovery_registration() {
    check_cleanup_pass(true, CleanupCheck::Stable);
}

#[test]
#[ignore = "requires removal"]
fn trim_cleanup_decodes_for_a_distinct_equal_record() {
    check_cleanup_pass(true, CleanupCheck::EqualRecord);
}

#[test]
#[ignore = "requires removal"]
fn trim_cleanup_reports_parent_sync_errors_with_and_without_a_busy_lease() {
    for busy in [false, true] {
        let lab = lab(1);
        let target = cleanup_copies(&lab, false, 1);
        let point = "prune.before-trim-cleanup-lease";
        let pauses = lab.sb.root.join("pauses");
        fs::create_dir(&pauses).unwrap();
        let spec = format!("{point}:{}", pauses.display());
        let trace = lab.sb.root.join("trace");
        let faults = "procscan-skip-uninspectable,trim-delete-sync-error";
        let env = [
            ("FERRIC_TEST_PAUSE", spec.as_str()),
            ("FERRIC_TEST_TRACE", trace.to_str().unwrap()),
            ("FERRIC_TEST_FAULT", faults),
        ];
        let mut pruner = prune_cli(&lab, "live", &["--apply"], &env);
        assert!(reached(&pauses, point), "{}", prune_out(&lab));
        let unchanged = unchanged_registration(&lab, &target);
        let lease = busy.then(|| {
            ferric::lease::try_exclusive(&lab.sb.home(), &lab.id(&target))
                .unwrap()
                .unwrap()
        });
        go(&pauses, point);
        assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
        drop(lease);
        unchanged();
        let log = fs::read_to_string(trace).unwrap();
        assert!(log.contains("prune.cleanup-attempt"));
        assert!(!log.contains("prune.trim-record-cleared"));
        let json: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
        let outcome = &json["results"][0]["outcome"];
        assert_eq!(outcome["result"], "partial");
        let error = outcome["error"].as_str().unwrap();
        assert_eq!(error.contains("the lease is busy"), busy);
        let note = "a parent directory could not be synced after deletion";
        assert_eq!(error.matches(note).count(), 1, "sync note: busy={busy}");
    }
}

fn check_cleanup_open_error(directory: bool) {
    use std::os::unix::fs::MetadataExt as _;
    let lab = lab(1);
    let target = cleanup_copies(&lab, false, 1);
    let item = target.join("debug/deps/gone-0.dsym.tar");
    let bytes = fs::metadata(&item).unwrap().blocks() * 512;
    let point = "prune.before-trim-cleanup-lease";
    let (mut pruner, pauses, claim) = pause_trim_cleanup(&lab, point);
    let ids = ferric::target::ids(&claim).unwrap();
    let home = lab.sb.home();
    let (parent, name) = if directory {
        (home.root().to_owned(), "targets".to_owned())
    } else {
        (home.targets_dir(), format!("{}.json", lab.id(&target)))
    };
    let dir = ferric::fsat::Dir::open_last(&parent).unwrap();
    dir.rename_new(name.as_ref(), "saved".as_ref()).unwrap();
    if directory {
        dir.write_atomic(name.as_ref(), b"file", false).unwrap();
    } else {
        dir.make_child(name.as_ref()).unwrap();
    }
    let saved = dir.ids(name.as_ref()).unwrap().unwrap();
    go(&pauses, point);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert_eq!(dir.ids(name.as_ref()).unwrap(), Some(saved));
    assert_eq!(ferric::target::ids(&claim), Some(ids));
    let json: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
    let outcome = &json["results"][0]["outcome"];
    assert_eq!(outcome["result"], "partial");
    assert_eq!(outcome["bytes"], bytes);
    let event = trim_item_event(&lab, &item);
    assert_eq!(event["action"], "trim");
    assert_eq!(event["bytes"], bytes);
    assert_cleanup_read_error(outcome, &event);
}

fn assert_cleanup_read_error(outcome: &serde_json::Value, event: &serde_json::Value) {
    let note = "copy removed; claim directory cleanup failed: the record can't be read";
    assert_eq!(event["result"]["result"], "partial");
    assert_eq!(event["result"]["bytes"], event["bytes"]);
    assert_eq!(event["result"]["error"], note, "cleanup read event");
    let path = event["path"].as_str().unwrap();
    let expected = match event["action"].as_str().unwrap() {
        "trim" => format!("the copies were deleted, but {path}: {note}"),
        "finish" => format!("{path}: {note}"),
        action => panic!("unexpected cleanup action: {action}"),
    };
    assert_eq!(outcome["error"], expected, "cleanup read target");
}

#[test]
#[ignore = "requires removal"]
fn trim_cleanup_reports_a_registry_open_error() {
    check_cleanup_open_error(true);
}

#[test]
#[ignore = "requires removal"]
fn trim_cleanup_reports_a_registration_open_error() {
    check_cleanup_open_error(false);
}

#[test]
#[ignore = "requires removal"]
fn trim_cleanup_checks_the_registration_again_between_copies() {
    for case in ["changed", "missing", "malformed", "read", "stat", "mtime"] {
        let lab = lab(1);
        let target = cleanup_copies(&lab, true, 2);
        let home = lab.sb.home();
        let id = lab.id(&target);
        let point = "prune.before-next-cleanup-lease";
        let pauses = lab.sb.root.join("pauses");
        fs::create_dir(&pauses).unwrap();
        let spec = format!("{point}:{}", pauses.display());
        let trace = lab.sb.root.join("trace");
        let mut env = vec![
            ("FERRIC_TEST_PAUSE", spec.as_str()),
            ("FERRIC_TEST_TRACE", trace.to_str().unwrap()),
        ];
        if case == "stat" {
            env.push((
                "FERRIC_TEST_FAULT",
                "procscan-skip-uninspectable,cleanup-stat-error",
            ));
        }
        let mut pruner = prune_cli(&lab, "live", &["--apply"], &env);
        assert!(reached(&pauses, point), "{}", prune_out(&lab));
        let mut entry = ferric::target::entry(&home, &id).unwrap();
        let Some(ferric::target::Pending::Claiming { claims, .. }) = &mut entry.pending else {
            panic!("expected two claims");
        };
        assert!(!claims[0].claimed.parent().unwrap().exists());
        let dir = claims[1].claimed.parent().unwrap().to_owned();
        let ids = claims[1].claim_ids;
        let aside = claims[1].aside.clone();
        assert!(fs::read_dir(&dir).unwrap().next().is_none());
        claims.swap(0, 1);
        let registry = ferric::fsat::Dir::open_last(&home.targets_dir()).unwrap();
        let name = format!("{id}.json");
        match case {
            "changed" => write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap()),
            "missing" => registry
                .rename_new(name.as_ref(), "saved".as_ref())
                .unwrap(),
            "malformed" => write_entry(&home, &id, b"{"),
            "read" => write_entry(&home, &id, b"\xff"),
            "mtime" => {
                let file = registry
                    .open_existing(name.as_ref(), true)
                    .unwrap()
                    .unwrap();
                let mut before = ferric::fsat::file_stat(&file).unwrap();
                file.set_modified(before.mtime + Duration::from_secs(5))
                    .unwrap();
                let after = ferric::fsat::file_stat(&file).unwrap();
                assert_ne!(before.mtime, after.mtime);
                before.mtime = after.mtime;
                assert_eq!(after, before);
            }
            "stat" => {}
            _ => unreachable!(),
        }
        let saved = registry.ids(name.as_ref()).unwrap();
        let unchanged =
            matches!(case, "stat" | "read").then(|| unchanged_registration(&lab, &target));
        go(&pauses, point);
        assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
        let report = prune_out(&lab);
        let json: serde_json::Value = serde_json::from_str(&report).unwrap();
        let result = &json["leftovers"][0]["outcome"]["result"];
        if case == "mtime" {
            let log = fs::read_to_string(trace).unwrap();
            let decodes = log.matches("prune.cleanup-decode").count();
            assert_eq!(decodes, 2, "mtime decodes");
            assert!(!dir.exists());
            assert_eq!(result, "done");
            assert_eq!(pending_of(&lab, &target), None);
            continue;
        }
        assert_eq!(ferric::target::ids(&dir), Some(ids), "directory: {case}");
        assert_eq!(registry.ids(name.as_ref()).unwrap(), saved);
        if let Some(check) = unchanged {
            check();
            assert_eq!(result, "partial");
        }
        match case {
            "changed" => assert!(report.contains("record is pending"), "{report}"),
            "missing" => {
                let outcome = &json["leftovers"][0]["outcome"];
                assert_eq!(result, "partial", "two-copy cleanup: {outcome}");
                assert_eq!(
                    outcome["error"],
                    "the record update could not be confirmed. \
                     Unpaced recovery checks the trim claim and leaves surviving copies in place; \
                     do not delete or move its paths by hand"
                );
                let Some(ferric::target::Pending::Claiming { claims, .. }) = &entry.pending else {
                    unreachable!();
                };
                let mut bytes = 0;
                for claim in claims {
                    let event = trim_item_event(&lab, &claim.aside);
                    let freed = event["bytes"].as_u64().unwrap();
                    assert!(freed > 0);
                    bytes += freed;
                }
                assert_eq!(outcome["bytes"], bytes);
            }
            "stat" | "read" => {
                let event = trim_item_event(&lab, &aside);
                assert_eq!(event["action"], "finish");
                assert_cleanup_read_error(&json["leftovers"][0]["outcome"], &event);
            }
            _ => assert!(report.contains("can't be decoded"), "{report}"),
        }
    }
}

#[test]
#[ignore = "requires removal"]
fn ordinary_trim_directory_removal_uses_recorded_private_name() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let old = target.join("debug/incremental/w-old");
    fs::create_dir_all(old.join("s")).unwrap();
    fs::write(old.join("s/f"), b"data").unwrap();
    age(&old, 30);
    let p = lab.sb.root.join("pauses-trim-copy-rm");
    fs::create_dir(&p).unwrap();
    let spec = format!(
        "prune.claim-recorded:{0},fsat.after-private-rename:{0}",
        p.display()
    );
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&p, "prune.claim-recorded"));
    let Some(ferric::target::Pending::Claiming { claims, .. }) = pending_of(&lab, &target) else {
        panic!("expected claiming record");
    };
    let copy_rm = claims[0].copy_rm.clone().unwrap();
    let claim_dir = claimed_path(&lab, &target).parent().unwrap().to_path_buf();
    go(&p, "prune.claim-recorded");
    assert!(reached(&p, "fsat.after-private-rename"));
    let saw_recorded = claim_dir.join(&copy_rm).is_dir();
    go(&p, "fsat.after-private-rename");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(saw_recorded, "expected recorded private name {copy_rm}");
    assert_eq!(pending_of(&lab, &target), None);
}

fn assert_skipped_trim(lab: &Lab, path: &Path, reason: &str, claim: Option<&Path>) {
    let actions: Vec<_> = event_lines(lab, "prune.action")
        .iter()
        .map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap())
        .filter(|event| event["path"] == path.to_str().unwrap())
        .collect();
    assert_eq!(actions.len(), 1, "trim actions: {reason}");
    let event = &actions[0];
    assert_eq!(event["action"], "trim");
    assert_eq!(event["bytes"], 0);
    assert_eq!(event["result"]["result"], "skipped");
    let message = event["result"]["reason"].as_str().unwrap();
    assert!(message.contains(reason), "{message}");
    if let Some(claim) = claim {
        assert!(
            message.contains(claim.to_str().unwrap()),
            "claim: {message}"
        );
    }
}

#[test]
#[ignore = "requires removal"]
fn ordinary_trim_marker_in_second_claimed_copy_leaves_both_copies_intact() {
    check_trim_marker_actions(false, false);
}

#[test]
#[ignore = "requires removal"]
fn ordinary_trim_reports_a_refused_item_with_held_copies() {
    check_trim_marker_actions(true, false);
}

#[test]
#[ignore = "requires removal"]
fn ordinary_trim_reports_a_failed_item_with_held_copies() {
    check_trim_marker_actions(false, true);
}

fn assert_claim_prefix(claimed: &Path, prefix: &str) {
    let dir = claimed.parent().unwrap();
    let name = dir.file_name().unwrap().to_str().unwrap();
    assert!(
        name.strip_prefix(prefix).is_some_and(|suffix| {
            suffix.len() == 16 && suffix.bytes().all(|byte| byte.is_ascii_hexdigit())
        }),
        "expected {prefix} and 16 hex digits, got {name}"
    );
}

#[test]
#[ignore = "requires removal"]
fn ordinary_trim_and_recovery_publish_v2_before_rename() {
    for recovery in [false, true] {
        let lab = lab(1);
        let target = cleanup_copies(&lab, recovery, 1);
        let pauses = lab.sb.root.join("pauses-trim-claim");
        fs::create_dir(&pauses).unwrap();
        let point = "prune.claim-recorded";
        let spec = format!("{point}:{}", pauses.display());
        let mut pruner = prune_cli(
            &lab,
            "live",
            &["--apply"],
            &[
                ("FERRIC_TEST_PAUSE", &spec),
                ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
            ],
        );
        assert!(reached(&pauses, point), "{}", prune_out(&lab));
        let claimed = claimed_path(&lab, &target);
        let staged = claimed.parent().unwrap().is_dir() && !claimed.try_exists().unwrap();
        go(&pauses, point);
        assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
        assert!(staged, "expected a recorded directory before the move");
        assert_claim_prefix(&claimed, ".ferric-claim-v2-");
        assert_eq!(
            pending_of(&lab, &target),
            None,
            "verified batch did not clear"
        );
    }
}

#[test]
#[ignore = "requires removal"]
fn trim_verification_requires_the_complete_batch() {
    for recovery in [false, true] {
        for (point, moved) in [
            ("prune.claim-recorded", 0),
            ("prune.claim-first-move", 1),
            ("prune.claim-renamed", 2),
            ("prune.claim-verified", 2),
            ("prune.trim-proof-synced", 2),
        ] {
            let lab = lab(1);
            let target = cleanup_copies(&lab, recovery, 2);
            let (pruner, _) =
                pause_record_update(&lab, "live", point, "procscan-skip-uninspectable");
            let record = pending_of(&lab, &target).unwrap();
            let ferric::target::Pending::Claiming {
                claims,
                trim_verified,
                ..
            } = &record
            else {
                panic!("expected trim intent at {point}");
            };
            assert_eq!(claims.len(), 2);
            if point == "prune.trim-proof-synced" {
                let proof = trim_verified.as_ref().expect("missing durable batch proof");
                let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&target)).unwrap();
                assert_eq!(proof.target_id, lab.id(&target));
                assert_eq!(Some(proof.root_ids), ferric::target::ids(&target));
                assert_eq!(proof.reg_id, entry.reg_id);
                assert!(proof.reg_id.is_some());
            } else {
                assert!(trim_verified.is_none(), "early batch proof at {point}");
            }
            drop(pruner);
            if point == "prune.trim-proof-synced" {
                lab.build(0);
            }
            let result = finish_leftovers_after_the_lock(&lab);
            assert!(
                matches!(result, Outcome::Skipped { ref reason } if reason.contains("removal claim held")),
                "{point}: {result:?}"
            );
            assert_eq!(pending_of(&lab, &target).as_ref(), Some(&record), "{point}");
            for (index, claim) in claims.iter().enumerate() {
                assert_eq!(claim.claimed.is_file(), index < moved, "{point}");
                assert_eq!(claim.aside.is_file(), index >= moved, "{point}");
            }
        }
    }
}

#[test]
#[ignore = "requires removal"]
fn trim_verification_write_errors_keep_every_copy() {
    for recovery in [false, true] {
        for (fault, observed) in [
            ("claim-sync-error", "a directory could not be synced"),
            (
                "record-trim-verified-before",
                "the record on disk is the removal claim record",
            ),
            (
                "record-trim-verified-unreadable",
                "the registry entry can't be read back",
            ),
            ("record-trim-verified-after", "the new record is on disk"),
        ] {
            let lab = lab(1);
            let target = cleanup_copies(&lab, recovery, 2);
            let faults = format!("procscan-skip-uninspectable,{fault}");
            let mut pruner = prune_cli(
                &lab,
                "live",
                &["--apply"],
                &[("FERRIC_TEST_FAULT", &faults)],
            );
            assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
            let report = prune_out(&lab);
            assert!(report.contains(observed), "{fault}: {report}");
            let Some(ferric::target::Pending::Claiming {
                claims,
                trim_verified,
                ..
            }) = pending_of(&lab, &target)
            else {
                panic!("missing batch after write error: {fault}");
            };
            assert_eq!(
                trim_verified.is_some(),
                fault == "record-trim-verified-after",
                "{fault}"
            );
            assert_eq!(claims.len(), 2);
            for claim in claims {
                assert_eq!(fs::read(claim.claimed).unwrap(), b"copy", "{fault}");
            }
        }
    }
}

#[test]
#[ignore = "requires removal"]
fn trim_verification_rechecks_the_registration_and_root() {
    for recovery in [false, true] {
        for replace in ["registration", "intent", "root"] {
            let lab = lab(1);
            let target = cleanup_copies(&lab, recovery, 1);
            let home = lab.sb.home();
            let id = lab.id(&target);
            let point = "prune.claim-verified";
            let (mut pruner, pauses) =
                pause_record_update(&lab, "live", point, "procscan-skip-uninspectable");
            let mut entry = ferric::target::entry(&home, &id).unwrap();
            let copy = claimed_path(&lab, &target);
            let retained = if replace == "root" {
                let saved = lab.sb.root.join("saved-root");
                fs::rename(&target, &saved).unwrap();
                fs::create_dir(&target).unwrap();
                saved.join(copy.strip_prefix(&target).unwrap())
            } else {
                if replace == "registration" {
                    entry.reg_id = Some("other-registration".to_owned());
                } else {
                    let Some(ferric::target::Pending::Claiming { claims, .. }) = &mut entry.pending
                    else {
                        panic!("expected trim intent");
                    };
                    claims[0].copy_rm = Some(".ferric-rm-1111111111111111".into());
                }
                write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
                copy
            };
            go(&pauses, point);
            assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
            assert_eq!(
                ferric::target::entry(&home, &id),
                Some(entry),
                "changed binding received proof"
            );
            assert_eq!(fs::read(retained).unwrap(), b"copy");
        }
    }
}

fn assert_unverified_claim(lab: &Lab, target: &Path) {
    assert!(matches!(
        pending_of(lab, target),
        Some(ferric::target::Pending::Claiming {
            trim_verified: None,
            ..
        })
    ));
}

fn trim_with_stale_registration(recovery: bool) {
    for old_registration in [true, false] {
        let lab = lab(1);
        let target = cleanup_copies(&lab, recovery, 1);
        let home = lab.sb.home();
        let id = lab.id(&target);
        let mut entry = ferric::target::entry(&home, &id).unwrap();
        if old_registration {
            entry.reg_id = None;
            entry.ino ^= 1;
        } else {
            entry.dev ^= 1;
        }
        write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
        let pauses = lab.sb.root.join("pauses");
        fs::create_dir(&pauses).unwrap();
        let point = "prune.claim-verified";
        let proof = "prune.trim-proof-synced";
        go(&pauses, proof);
        let spec = format!("{point}:{0},{proof}:{0}", pauses.display());
        let mut pruner = prune_cli(
            &lab,
            "live",
            &["--apply"],
            &[
                ("FERRIC_TEST_PAUSE", &spec),
                ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
            ],
        );
        assert!(reached(&pauses, point), "{}", prune_out(&lab));
        assert_unverified_claim(&lab, &target);
        let copy = claimed_path(&lab, &target);
        assert_eq!(fs::read(&copy).unwrap(), b"copy");
        go(&pauses, point);
        assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
        let published = pauses.join(format!("{proof}.reached"));
        assert!(!published.try_exists().unwrap());
        assert_eq!(pending_of(&lab, &target), None, "stale registration held");
        assert!(!copy.parent().unwrap().try_exists().unwrap());
    }
}

#[test]
#[ignore = "requires removal"]
fn ordinary_trim_with_stale_registration() {
    trim_with_stale_registration(false);
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_with_stale_registration() {
    trim_with_stale_registration(true);
}

#[test]
#[ignore = "requires removal"]
fn invalid_trim_verification_keeps_the_claim_visible() {
    use serde_json::json;

    let (lab, target, _) = claim_fixture();
    let home = lab.sb.home();
    let id = lab.id(&target);
    let entry = ferric::target::entry(&home, &id).unwrap();
    let mut fixture = serde_json::to_value(&entry).unwrap();
    let ids = (entry.dev, entry.ino);
    for proof in [
        json!({"target_id": id, "root_ids": ids, "reg_id": entry.reg_id, "future": true}),
        json!(null),
        json!(false),
        json!([id, ids, entry.reg_id]),
        json!({"target_id": id, "root_ids": ids}),
        json!({"target_id": id, "root_ids": "bad", "reg_id": entry.reg_id}),
    ] {
        fixture["pending"]["trim_verified"] = proof;
        write_entry(&home, &id, &serde_json::to_vec(&fixture).unwrap());
        assert_eq!(
            ferric::target::entry(&home, &id).as_ref(),
            Some(&entry),
            "invalid proof changed claim visibility"
        );
        check_claim_hold(&lab, &target, "trim claim removal is not available");
    }
}

fn finish_held_trim(lab: &Lab, target: &Path, pauses: &Path, mut pruner: Supervised) {
    let actions = "prune.before-held-actions";
    assert!(reached(pauses, actions));
    let early = events(lab, "prune.action");
    let home = lab.sb.home();
    let id = lab.id(target);
    let free = |path| fs::File::open(path).unwrap().try_lock().is_ok();
    let kache_free = free(home.kache_store().join("target-use.lock"));
    let cargo_free = free(target.join("debug/.cargo-lock"));
    let trim_free = ferric::lease::try_trim_removal(&home, &id)
        .unwrap()
        .is_some();
    let available = ferric::lease::try_exclusive(&home, &id).unwrap().is_some();
    go(pauses, actions);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(available, "target lease before held actions");
    assert!(kache_free, "Kache lock before held actions");
    assert!(cargo_free, "cargo lock before held actions");
    assert!(trim_free, "trim removal lock before held actions");
    assert_eq!(early, 0, "early trim actions");
}

fn check_trim_marker_actions(refuse: bool, fail: bool) {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let cargo = target.join("debug/.cargo-lock");
    fs::write(&cargo, []).unwrap();
    let count = 2 + usize::from(refuse) + usize::from(fail);
    for n in 0..count {
        let dir = target.join(format!("debug/incremental/w-{n}"));
        fs::create_dir_all(dir.join("s")).unwrap();
        fs::write(dir.join("s/f"), b"data").unwrap();
        age(&dir, 30);
    }
    let p = lab.sb.root.join("pauses-second-marker");
    fs::create_dir(&p).unwrap();
    let actions = "prune.before-held-actions";
    let mut spec = format!("prune.claim-renamed:{0},{actions}:{0}", p.display());
    let promoted = "prune.trim-promoted";
    let deep = "prune.deep-check";
    if fail {
        spec.push_str(&format!(",{deep}:{}", p.display()));
    }
    if refuse {
        spec.push_str(&format!(",{promoted}:{}", p.display()));
    }
    let pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    let failed = fail.then(|| {
        assert!(reached(&p, deep));
        let path = target.join("debug/incremental/w-0");
        fs::rename(&path, lab.sb.root.join("planned-item")).unwrap();
        fs::create_dir(&path).unwrap();
        fs::write(path.join("data"), b"other").unwrap();
        go(&p, deep);
        path
    });
    let refused = refuse.then(|| {
        assert!(reached(&p, promoted));
        let Some(ferric::target::Pending::Trimming { items, .. }) = pending_of(&lab, &target)
        else {
            panic!("expected trimming record");
        };
        fs::rename(&items[0].1, lab.sb.root.join("other-aside")).unwrap();
        go(&p, promoted);
        items[0].0.clone()
    });
    assert!(reached(&p, "prune.claim-renamed"));
    let Some(ferric::target::Pending::Claiming {
        claims, previous, ..
    }) = pending_of(&lab, &target)
    else {
        panic!("expected claiming record");
    };
    let ferric::target::Pending::Trimming { items, .. } = *previous else {
        panic!("expected trimming record");
    };
    assert_eq!(claims.len(), 2);
    let (c0, c1) = (claims[0].claimed.clone(), claims[1].claimed.clone());
    fs::write(c1.join("s").join(ferric::target::MARKER), b"{}").unwrap();
    go(&p, "prune.claim-renamed");
    finish_held_trim(&lab, &target, &p, pruner);
    assert!(matches!(
        pending_of(&lab, &target),
        Some(ferric::target::Pending::Claiming {
            trim_verified: None,
            ..
        })
    ));
    let report = prune_out(&lab);
    assert!(c0.is_dir(), "first copy deleted: {report}");
    assert!(c1.is_dir(), "second copy deleted: {report}");
    assert!(report.contains("removal claim held"), "{report}");
    assert!(report.contains("ferric target marker"), "{report}");
    assert!(report.contains(&c0.display().to_string()), "{report}");
    assert!(report.contains(&c1.display().to_string()), "{report}");
    if let Some(path) = refused {
        assert_skipped_trim(&lab, &path, "the aside isn't the renamed entry", None);
    }
    assert_eq!(events(&lab, "prune.action"), count, "trim action count");
    if let Some(path) = failed {
        assert_eq!(fs::read(path.join("data")).unwrap(), b"other");
        let event = trim_item_event(&lab, &path);
        assert_eq!(event["action"], "trim");
        assert_eq!(event["bytes"], 0);
        assert_eq!(event["result"]["result"], "failed");
        let why = "it isn't the planned entry";
        assert_eq!(event["result"]["error"], why);
        let json: serde_json::Value = serde_json::from_str(&report).unwrap();
        let outcome = &json["results"][0]["outcome"];
        assert_eq!(outcome["result"], "skipped");
        let reason = outcome["reason"].as_str().unwrap();
        assert!(
            reason.contains(path.to_str().unwrap()),
            "failed path: {reason}"
        );
        assert!(reason.contains(why), "failed cause: {reason}");
    }
    for claim in &claims {
        let (path, _) = items
            .iter()
            .find(|(_, aside)| *aside == claim.aside)
            .unwrap();
        assert_skipped_trim(&lab, path, "ferric target marker", Some(&claim.claimed));
    }
    assert!(
        report.contains("do not delete or move its paths by hand"),
        "{report}"
    );
    assert!(matches!(
        pending_of(&lab, &target),
        Some(ferric::target::Pending::Claiming { .. })
    ));
}

fn check_live_claim_failure(
    lab: &Lab,
    cause: &str,
    kept: &[(&Path, Option<u64>)],
    prior: usize,
) -> String {
    let report: serde_json::Value = serde_json::from_str(&prune_out(lab)).unwrap();
    let outcome = &report["results"][0]["outcome"];
    assert_eq!(outcome["result"], "failed", "claim outcome: {outcome}");
    let error = outcome["error"].as_str().unwrap();
    assert!(
        error.starts_with(&format!("{cause}; ")),
        "primary cause: {error}"
    );
    assert_eq!(events(lab, "prune.gc"), 0);
    assert_eq!(
        events(lab, "prune.action"),
        kept.len() + prior,
        "claim row count"
    );
    for &(path, bytes) in kept {
        assert_skipped_trim(lab, path, "the removal claim could not be completed", None);
        let event = trim_item_event(lab, path);
        assert_eq!(
            event.get("aside_bytes"),
            Some(&serde_json::json!(bytes)),
            "kept bytes: {event}"
        );
    }
    let total: u64 = kept.iter().filter_map(|(_, bytes)| *bytes).sum();
    let unknown = kept.iter().filter(|(_, bytes)| bytes.is_none()).count();
    let tail = if unknown == 0 {
        String::new()
    } else {
        format!(", {unknown} not measured")
    };
    let summary = format!(
        "{} trim asides stay aside with their record ({total} bytes{tail})",
        kept.len()
    );
    assert!(error.contains(&summary), "kept total: {error}");
    assert_eq!(error.matches("trim asides stay aside").count(), 1);
    error.to_owned()
}

#[test]
#[ignore = "requires removal"]
fn ordinary_trim_distinguishes_empty_and_unmeasured_asides_on_stage_failure() {
    let lab = lab(1);
    let target = cleanup_copies(&lab, false, 1);
    let empty = target.join("debug/deps/gone-0.dsym.tar");
    fs::write(&empty, []).unwrap();
    assert_eq!(prune::walk_allocated(&empty), 0);
    let item = target.join("debug/incremental/w-old");
    fs::create_dir_all(item.join("nested")).unwrap();
    fs::write(item.join("nested/data"), vec![42; 16384]).unwrap();
    age(&item, 30);
    let point = "prune.before-claim-dir-remove";
    let faults = "procscan-skip-uninspectable,measure-skip-child,claim-stage-sync-error";
    let (mut pruner, pauses) = pause_record_update(&lab, "live", point, faults);
    let record = pending_of(&lab, &target).unwrap();
    let ferric::target::Pending::Trimming { items, ids } = &record else {
        panic!("expected trimming")
    };
    go(&pauses, point);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert_eq!(pending_of(&lab, &target).as_ref(), Some(&record));
    assert_eq!(items.len(), 2);
    let mut kept = Vec::new();
    for ((original, aside), ids) in items.iter().zip(ids) {
        assert_eq!(ferric::target::ids(aside), *ids);
        if original == &empty {
            assert!(fs::read(aside).unwrap().is_empty());
            kept.push((aside.as_path(), Some(0)));
        } else {
            assert_eq!(original, &item);
            assert_eq!(
                fs::read(aside.join("nested/data")).unwrap(),
                vec![42; 16384]
            );
            kept.push((aside.as_path(), None));
        }
    }
    check_live_claim_failure(
        &lab,
        "sync claim dir: injected staging sync error",
        &kept,
        0,
    );
}

#[test]
#[ignore = "requires removal"]
fn ordinary_trim_reports_the_moved_prefix_of_eligible_asides() {
    use ferric::target::Pending;

    let lab = lab(1);
    let target = cleanup_copies(&lab, false, 5);
    fs::write(target.join("debug/.cargo-lock"), []).unwrap();
    let deps = target.join("debug/deps");
    for index in 0..5 {
        fs::write(
            deps.join(format!("gone-{index}.dsym.tar")),
            vec![42; 16384 << index],
        )
        .unwrap();
    }
    let pauses = lab.sb.root.join("pauses-live-claim");
    fs::create_dir(&pauses).unwrap();
    let spec = format!(
        "prune.deep-check:{0},prune.trim-promoted:{0},prune.claim-recorded:{0},prune.before-held-actions:{0}",
        pauses.display()
    );
    let pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&pauses, "prune.deep-check"));
    let failed = deps.join("gone-0.dsym.tar");
    fs::rename(&failed, lab.sb.root.join("saved-item")).unwrap();
    fs::write(&failed, b"other").unwrap();
    go(&pauses, "prune.deep-check");
    assert!(reached(&pauses, "prune.trim-promoted"));
    let promoted = pending_of(&lab, &target).unwrap();
    let Pending::Trimming { items, .. } = &promoted else {
        panic!("expected trimming")
    };
    assert_eq!(items.len(), 4);
    let saved = lab.sb.root.join("refused");
    fs::rename(&items[0].1, &saved).unwrap();
    let sizes: Vec<_> = items[1..]
        .iter()
        .map(|(_, path)| prune::walk_allocated(path))
        .collect();
    go(&pauses, "prune.trim-promoted");
    assert!(reached(&pauses, "prune.claim-recorded"));
    let record = pending_of(&lab, &target).unwrap();
    let Pending::Claiming {
        previous, claims, ..
    } = &record
    else {
        panic!("expected claims")
    };
    assert_eq!(**previous, promoted);
    assert_eq!(claims.len(), 3);
    let third = claims[2].claimed.parent().unwrap();
    fs::rename(third, lab.sb.root.join("saved-third")).unwrap();
    fs::create_dir(third).unwrap();
    go(&pauses, "prune.claim-recorded");
    finish_held_trim(&lab, &target, &pauses, pruner);
    assert_eq!(pending_of(&lab, &target).as_ref(), Some(&record));
    let paths = [&claims[0].claimed, &claims[1].claimed, &claims[2].aside];
    let mut kept = Vec::new();
    for ((path, size), claim) in paths.into_iter().zip(sizes).zip(claims) {
        assert_eq!(ferric::target::ids(path), Some(claim.ids));
        assert_eq!(prune::walk_allocated(path), size);
        kept.push((path.as_path(), Some(size)));
    }
    let cause = "the aside copy or claim directory changed before the claim rename";
    let error = check_live_claim_failure(&lab, cause, &kept, 2);
    assert!(saved.is_file());
    assert_skipped_trim(&lab, &items[0].0, "the aside isn't the renamed entry", None);
    assert_eq!(fs::read(&failed).unwrap(), b"other");
    let event = trim_item_event(&lab, &failed);
    assert_eq!(event["action"], "trim");
    assert_eq!(event["bytes"], 0);
    assert_eq!(event["result"]["result"], "failed");
    assert_eq!(event["result"]["error"], "it isn't the planned entry");
    let detail = format!("{}: it isn't the planned entry", failed.display());
    assert_eq!(error.matches(&detail).count(), 1);
}

#[test]
#[ignore = "requires removal"]
fn ordinary_trim_withholds_bytes_for_a_replaced_unmoved_aside() {
    check_unmoved_aside_replacement(false);
}

#[test]
#[ignore = "requires removal"]
fn ordinary_trim_withholds_bytes_for_an_unmoved_aside_under_a_replaced_parent() {
    check_unmoved_aside_replacement(true);
}

fn check_unmoved_aside_replacement(replace_parent: bool) {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    for profile in ["debug", "release"] {
        let deps = target.join(profile).join("deps");
        fs::create_dir_all(&deps).unwrap();
        fs::write(deps.join("gone.dsym.tar"), vec![42; 16384]).unwrap();
    }
    let point = "prune.claim-recorded";
    let (mut pruner, pauses) =
        pause_record_update(&lab, "live", point, "procscan-skip-uninspectable");
    let record = pending_of(&lab, &target).unwrap();
    let ferric::target::Pending::Claiming { claims, .. } = &record else {
        panic!("expected claims")
    };
    let [first, second] = claims.as_slice() else {
        panic!("expected two claims")
    };
    let size = prune::walk_allocated(&first.aside);
    assert!(size > 0);
    let aside = &second.aside;
    let parent = aside.parent().unwrap();
    let saved = lab.sb.root.join("saved");
    let original = if replace_parent {
        let claim_dir = second.claimed.parent().unwrap();
        fs::rename(claim_dir, lab.sb.root.join("saved-claim")).unwrap();
        fs::create_dir(claim_dir).unwrap();
        fs::rename(parent, &saved).unwrap();
        fs::create_dir(parent).unwrap();
        assert_eq!(ferric::target::ids(&saved), Some(second.parent_ids));
        let original = saved.join(aside.file_name().unwrap());
        fs::hard_link(&original, aside).unwrap();
        original
    } else {
        fs::rename(aside, &saved).unwrap();
        fs::write(aside, b"replacement").unwrap();
        saved
    };
    go(&pauses, point);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert_eq!(pending_of(&lab, &target).as_ref(), Some(&record));
    assert_eq!(ferric::target::ids(&first.claimed), Some(first.ids));
    assert_eq!(prune::walk_allocated(&first.claimed), size);
    assert_eq!(ferric::target::ids(&original), Some(second.ids));
    assert_eq!(fs::read(original).unwrap(), vec![42; 16384]);
    if replace_parent {
        assert_ne!(ferric::target::ids(parent), Some(second.parent_ids));
        assert_eq!(ferric::target::ids(aside), Some(second.ids));
    } else {
        assert_eq!(ferric::target::ids(parent), Some(second.parent_ids));
        assert_eq!(fs::read(aside).unwrap(), b"replacement");
    }
    let error = check_live_claim_failure(
        &lab,
        "the aside copy or claim directory changed before the claim rename",
        &[(&first.claimed, Some(size)), (aside, None)],
        0,
    );
    assert_eq!(error.matches("not measured").count(), 1);
}

#[test]
#[ignore = "requires removal"]
fn ordinary_trim_rechecks_claim_and_entry_identities_before_reporting_bytes() {
    let lab = lab(1);
    let target = cleanup_copies(&lab, false, 3);
    let point = "prune.claim-renamed";
    let (mut pruner, pauses) =
        pause_record_update(&lab, "live", point, "procscan-skip-uninspectable");
    let record = pending_of(&lab, &target).unwrap();
    let ferric::target::Pending::Claiming { claims, .. } = &record else {
        panic!("expected claims")
    };
    assert_eq!(claims.len(), 3);
    let first = &claims[0].claimed;
    let second = &claims[1].claimed;
    let third = &claims[2].claimed;
    let size = prune::walk_allocated(third);
    let saved = lab.sb.root.join("saved-copy");
    fs::rename(first, &saved).unwrap();
    fs::write(first, b"replacement").unwrap();
    let dir = second.parent().unwrap();
    let old_dir = lab.sb.root.join("old-claim");
    fs::rename(dir, &old_dir).unwrap();
    fs::create_dir(dir).unwrap();
    fs::rename(old_dir.join("copy"), second).unwrap();
    go(&pauses, point);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert_eq!(pending_of(&lab, &target).as_ref(), Some(&record));
    assert_eq!(fs::read(first).unwrap(), b"replacement");
    for (path, claim) in [&saved, second, third].into_iter().zip(claims) {
        assert_eq!(ferric::target::ids(path), Some(claim.ids));
        assert_eq!(fs::read(path).unwrap(), b"copy");
    }
    check_live_claim_failure(
        &lab,
        "the claimed copy changed",
        &[(first, None), (second, None), (third, Some(size))],
        0,
    );
}

fn claim_with_marker_veto() -> (Lab, PathBuf, PathBuf, PathBuf) {
    let lab = lab(1);
    lab.build(0);
    let (target, _a0, mut pending) = one_copy_record(&lab);
    let a1 = target.join("debug/incremental/.second.ferric-trim-1-1");
    fs::create_dir_all(a1.join("s")).unwrap();
    fs::write(a1.join("s/f"), b"data").unwrap();
    let a1_ids = ferric::target::ids(&a1);
    if let ferric::target::Pending::Trimming { items, ids } = &mut pending {
        items.push((target.join("debug/incremental/second"), a1));
        ids.push(a1_ids);
    }
    let home = lab.sb.home();
    let id = lab.id(&target);
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.pending = Some(pending);
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    let p = lab.sb.root.join("pauses-rec-second-marker");
    fs::create_dir(&p).unwrap();
    let spec = format!("prune.claim-renamed:{}", p.display());
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&p, "prune.claim-renamed"));
    let Some(ferric::target::Pending::Claiming { claims, .. }) = pending_of(&lab, &target) else {
        panic!("expected claiming record");
    };
    assert_eq!(claims.len(), 2);
    let (c0, c1) = (claims[0].claimed.clone(), claims[1].claimed.clone());
    fs::write(c1.join("s").join(ferric::target::MARKER), b"{}").unwrap();
    go(&p, "prune.claim-renamed");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(c0.is_dir(), "first copy deleted: {report}");
    assert!(c1.is_dir(), "second copy deleted: {report}");
    assert!(report.contains("removal claim held"), "{report}");
    assert!(report.contains("ferric target marker"), "{report}");
    assert!(report.contains(&c0.display().to_string()), "{report}");
    assert!(report.contains(&c1.display().to_string()), "{report}");
    assert!(
        report.contains("do not delete or move its paths by hand"),
        "{report}"
    );
    assert!(!report.contains("isn't the recorded entry"), "{report}");
    assert!(
        report.contains("2 trim asides stay aside with their record"),
        "{report}"
    );
    assert_eq!(trim_item_event(&lab, &c0)["action"], "finish");
    assert_eq!(trim_item_event(&lab, &c1)["action"], "finish");
    assert_eq!(events(&lab, "prune.action"), 2);
    (lab, target, c0, c1)
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_marker_in_second_claimed_copy_reports_marker_veto_and_keeps_both() {
    let (lab, target, c0, c1) = claim_with_marker_veto();
    let record = pending_of(&lab, &target);
    assert!(matches!(
        &record,
        Some(ferric::target::Pending::Claiming {
            trim_verified: None,
            ..
        })
    ));
    fs::rename(c0.parent().unwrap(), lab.sb.root.join("gone")).unwrap();
    fs::remove_file(c1.join("s").join(ferric::target::MARKER)).unwrap();
    let outcome = finish_leftovers_after_the_lock(&lab);
    assert_eq!(fs::read(c1.join("s/f")).unwrap(), b"data");
    assert_eq!(pending_of(&lab, &target), record);
    assert!(matches!(outcome, Outcome::Skipped { reason } if reason == SURVIVING_COPY_REASON));
}

fn held_tree(root: &Path) -> Vec<(PathBuf, Option<Vec<u8>>)> {
    snapshot(root)
        .into_iter()
        .map(|(path, bytes)| (path.strip_prefix(root).unwrap().to_owned(), bytes))
        .collect()
}

fn assert_work_limit_hold(report: &str, claimed: &Path) {
    assert!(report.contains("removal claim held"), "work limit hold:");
    assert!(report.contains("held until inspection"), "{report}");
    assert!(report.contains(claimed.to_str().unwrap()), "{report}");
    assert!(report.contains("do not delete or move"), "{report}");
    assert!(!report.contains("a later pass"), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn ordinary_trim_post_claim_marker_check_shares_locked_work_budget() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let dir = target.join("debug/incremental/w-0");
    fs::create_dir_all(dir.join("s")).unwrap();
    for n in 0..40 {
        fs::write(dir.join(format!("s/e{n}")), b"x").unwrap();
    }
    age(&dir, 30);
    let before = held_tree(&dir);
    assert_eq!(before.len(), 41);
    let env = [
        ("FERRIC_TEST_WORK_LIMIT", "155"),
        ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
    ];
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &env);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    let claimed = claimed_path(&lab, &target);
    assert_work_limit_hold(&report, &claimed);
    assert_eq!(held_tree(&claimed), before, "ordinary held files");
    assert_skipped_trim(&lab, &dir, "work limit reached", Some(&claimed));
    assert_eq!(events(&lab, "prune.action"), 1);
    assert!(
        claimed.is_dir()
            && report.contains("work limit reached during post-claim verification")
            && !report.contains("ferric target marker"),
        "{report}"
    );
    assert_unverified_claim(&lab, &target);
    let mut retry = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[("FERRIC_TEST_FAULT", "procscan-skip-uninspectable")],
    );
    assert_eq!(retry.wait(), Some(0), "{}", retry.stderr());
    assert_unverified_claim(&lab, &target);
    assert_eq!(held_tree(&claimed), before, "ordinary retry files");
    assert!(prune_out(&lab).contains("removal claim held"));
    assert_eq!(events(&lab, "prune.gc"), 0);
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_post_claim_marker_check_shares_locked_work_budget() {
    let lab = lab(1);
    lab.build(0);
    let (target, aside, _) = one_copy_record(&lab);
    for index in 0..30 {
        fs::write(aside.join(format!("nested/e{index}")), b"x").unwrap();
    }
    let pauses = lab.sb.root.join("pauses");
    fs::create_dir(&pauses).unwrap();
    let spec = format!("prune.claim-renamed:{}", pauses.display());
    let env = [
        ("FERRIC_TEST_WORK_LIMIT", "100"),
        ("FERRIC_TEST_PAUSE", spec.as_str()),
        ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
    ];
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &env);
    assert!(reached(&pauses, "prune.claim-renamed"));
    let claimed = claimed_path(&lab, &target);
    for index in 30..60 {
        fs::write(claimed.join(format!("nested/e{index}")), b"x").unwrap();
    }
    let before = held_tree(&claimed);
    assert_eq!(before.len(), 62);
    go(&pauses, "prune.claim-renamed");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(
        claimed.is_dir(),
        "recovery removed the growing copy: {report}"
    );
    assert_work_limit_hold(&report, &claimed);
    assert_eq!(held_tree(&claimed), before, "recovery held files");
    let event = trim_item_event(&lab, &claimed);
    assert_eq!(event["action"], "finish");
    assert_eq!(event["bytes"], 0);
    assert_eq!(event["result"]["result"], "skipped");
    assert_eq!(events(&lab, "prune.gc"), 0);
    assert!(
        report.contains("work limit reached during post-claim verification")
            && !report.contains("ferric target marker"),
        "{report}"
    );
    assert_unverified_claim(&lab, &target);
    let mut retry = prune_cli(&lab, "live", &["--apply"], &[]);
    assert_eq!(retry.wait(), Some(0), "{}", retry.stderr());
    assert_unverified_claim(&lab, &target);
    assert!(prune_out(&lab).contains("removal claim held"));
    assert_eq!(held_tree(&claimed), before, "recovery retry files");
    assert_eq!(events(&lab, "prune.gc"), 0);
}

fn assert_retryable_trim(lab: &Lab, cmd: std::process::Command, reason: &str) {
    let target = lab.target(0);
    let pending = pending_of(lab, &target);
    let incremental = target.join("debug/incremental");
    let before = held_tree(&incremental);
    let mut pruner = Supervised::spawn(cmd);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report: serde_json::Value = serde_json::from_str(&prune_out(lab)).unwrap();
    let outcome = &report["leftovers"][0]["outcome"];
    assert_eq!(
        pending_of(lab, &target),
        pending,
        "retryable trim: {outcome}"
    );
    assert_eq!(held_tree(&incremental), before);
    assert_eq!(outcome["result"], "skipped", "{outcome}");
    assert!(
        outcome["reason"].as_str().unwrap().contains(reason),
        "{outcome}"
    );
    assert_eq!(events(lab, "prune.gc"), 0);
    let mut retry = prune_cli(lab, "live", &["--apply"], &[]);
    assert_eq!(retry.wait(), Some(0), "{}", retry.stderr());
    assert_eq!(pending_of(lab, &target), None, "{}", prune_out(lab));
    assert!(held_tree(&incremental).is_empty());
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_counts_absence_proofs_toward_the_parent_cap() {
    for missing_first in [false, true] {
        let lab = lab(1);
        lab.build(0);
        let (target, aside, mut pending) = one_copy_record(&lab);
        let ferric::target::Pending::Trimming { items, ids } = &mut pending else {
            unreachable!();
        };
        let second = aside.with_file_name(".second.ferric-trim-1-1");
        fs::write(&second, b"copy").unwrap();
        ids.push(ferric::target::ids(&second));
        items.push((aside.with_file_name("second"), second));
        let missing = target.join("debug/missing");
        items.push((missing.join("item"), missing.join(".item.ferric-trim-1-1")));
        ids.push(Some((1, 2)));
        if missing_first {
            items.reverse();
            ids.reverse();
        }
        let home = lab.sb.home();
        let id = lab.id(&target);
        let mut entry = ferric::target::entry(&home, &id).unwrap();
        entry.pending = Some(pending);
        write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
        let limits = [("FERRIC_TEST_PARENT_CAP", "1")];
        let cmd = prune_command(&lab, "prune-out.json", "live", &["--apply"], &limits);
        assert_retryable_trim(&lab, cmd, "a trim aside can't be opened");
    }
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_keeps_trimming_when_claim_verification_exceeds_work_limit() {
    let lab = lab(1);
    lab.build(0);
    let (target, aside, _) = one_copy_record(&lab);
    for index in 0..60 {
        fs::write(aside.join(format!("nested/e{index}")), b"x").unwrap();
    }
    for index in 0..40 {
        fs::write(target.join(format!("file{index}")), b"x").unwrap();
    }
    fs::write(target.join("debug/.cargo-lock"), []).unwrap();
    let limits = [("FERRIC_TEST_WORK_LIMIT", "195")];
    let cmd = prune_command(&lab, "prune-out.json", "live", &["--apply"], &limits);
    assert_retryable_trim(&lab, cmd, "work limit");
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_keeps_trimming_when_claim_verification_lacks_descriptors() {
    let lab = lab(1);
    lab.build(0);
    let (target, aside, _) = one_copy_record(&lab);
    let mut deep = aside;
    for index in 0..20 {
        deep.push(format!("d{index}"));
        fs::create_dir(&deep).unwrap();
    }
    fs::write(deep.join("data"), b"x").unwrap();
    for index in 0..44 {
        let dir = target.join(format!("profile-{index}"));
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join(".cargo-lock"), []).unwrap();
    }
    let mut cmd = prune_command(&lab, "prune-out.json", "live", &["--apply"], &[]);
    limit_open_files(&mut cmd);
    assert_retryable_trim(&lab, cmd, "descriptor");
}

#[test]
#[ignore = "requires removal"]
fn trim_claim_recovery_clears_absent_claim_and_refuses_replaced_parent() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let dir = target.join("debug/incremental/w-0");
    fs::create_dir_all(dir.join("s")).unwrap();
    fs::write(dir.join("s/f"), b"data").unwrap();
    age(&dir, 30);
    let p = lab.sb.root.join("pauses-absent-claim");
    fs::create_dir(&p).unwrap();
    let spec = format!("prune.claim-renamed:{}", p.display());
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&p, "prune.claim-renamed"));
    let home = lab.sb.home();
    let id = lab.id(&target);
    let saved = ferric::target::entry(&home, &id).unwrap();
    go(&p, "prune.claim-renamed");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert_eq!(pending_of(&lab, &target), None);
    // Re-install the claiming record after its claimed copy and dir are gone.
    write_entry(&home, &id, &serde_json::to_vec(&saved).unwrap());
    let inc = target.join("debug/incremental");
    let orig = target.join("debug/incremental.orig");
    fs::rename(&inc, &orig).unwrap();
    fs::create_dir(&inc).unwrap();
    let mut replaced = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[("FERRIC_TEST_FAULT", "procscan-skip-uninspectable")],
    );
    assert_eq!(replaced.wait(), Some(0), "{}", replaced.stderr());
    assert!(pending_of(&lab, &target).is_some(), "{}", prune_out(&lab));
    fs::remove_dir(&inc).unwrap();
    fs::rename(&orig, &inc).unwrap();
    let Some(ferric::target::Pending::Claiming { claims, .. }) = &saved.pending else {
        panic!("expected trim claim");
    };
    let aside = &claims[0].aside;
    let point = "prune.recovery-record-clear";
    let spec = format!("{point}:{}", p.display());
    let mut race = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(reached(&p, point));
    fs::write(aside, b"keep").unwrap();
    go(&p, point);
    assert_eq!(race.wait(), Some(0), "{}", race.stderr());
    assert_eq!(pending_of(&lab, &target), saved.pending);
    assert!(prune_out(&lab).contains("removal claim held"));
    assert_eq!(fs::read(aside).unwrap(), b"keep");
    fs::remove_file(aside).unwrap();
    let mut cleared = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[("FERRIC_TEST_FAULT", "procscan-skip-uninspectable")],
    );
    assert_eq!(cleared.wait(), Some(0), "{}", cleared.stderr());
    assert_eq!(pending_of(&lab, &target), None, "{}", prune_out(&lab));
}

#[test]
#[ignore = "requires removal"]
fn ordinary_trim_restores_trimming_when_an_earlier_aside_was_refused() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    for n in 0..2 {
        let dir = target.join(format!("debug/incremental/w-{n}"));
        fs::create_dir_all(dir.join("s")).unwrap();
        fs::write(dir.join("s/f"), b"data").unwrap();
        age(&dir, 30);
    }
    let p = lab.sb.root.join("pauses-trim-restore");
    fs::create_dir(&p).unwrap();
    let spec = format!("prune.trim-promoted:{}", p.display());
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&p, "prune.trim-promoted"));
    let Some(ferric::target::Pending::Trimming { items, .. }) = pending_of(&lab, &target) else {
        panic!("expected trimming record");
    };
    let aside0 = items[0].1.clone();
    fs::rename(&aside0, lab.sb.root.join("swapped-aside0")).unwrap();
    fs::create_dir(&aside0).unwrap();
    go(&p, "prune.trim-promoted");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(
        matches!(
            pending_of(&lab, &target),
            Some(ferric::target::Pending::Trimming { ref items, .. })
                if items.len() == 1 && items[0].1 == aside0
        ),
        "{} {:?}",
        prune_out(&lab),
        pending_of(&lab, &target)
    );
}

#[test]
#[ignore = "requires removal"]
fn trim_claim_recovery_holds_survivors_and_accepts_only_verified_empty_directories() {
    use std::os::unix::fs::PermissionsExt as _;
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let dir = target.join("debug/incremental/w-0");
    fs::create_dir_all(dir.join("s")).unwrap();
    fs::write(dir.join("s/f"), b"data").unwrap();
    age(&dir, 30);
    let p = lab.sb.root.join("pauses-surviving-claim");
    fs::create_dir(&p).unwrap();
    let spec = format!("prune.claim-renamed:{}", p.display());
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&p, "prune.claim-renamed"));
    let claimed = claimed_path(&lab, &target);
    let claim_dir = claimed.parent().unwrap().to_path_buf();
    let marker = claimed.join("s").join(ferric::target::MARKER);
    fs::write(&marker, b"{}").unwrap();
    go(&p, "prune.claim-renamed");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(claimed.is_dir());
    let result = claim_recovery_result(&lab, "procscan-skip-uninspectable");
    assert!(claimed.is_dir());
    assert_eq!(result["result"], "skipped");
    assert_eq!(result["reason"], SURVIVING_COPY_REASON);
    fs::remove_file(&marker).unwrap();
    // Paced recovery skips ordinary trim claims and changes nothing.
    let _ = sweep_cli(&lab, &[]);
    assert!(claimed.is_dir() && pending_of(&lab, &target).is_some());
    let record = pending_of(&lab, &target);
    let Some(ferric::target::Pending::Claiming { claims, .. }) = &record else {
        panic!("{result}");
    };
    let claim = &claims[0];
    let held = |path: &Path| {
        let outcome = finish_leftovers_after_the_lock(&lab);
        assert_eq!(pending_of(&lab, &target), record, "{outcome:?}");
        assert!(
            matches!(&outcome, Outcome::Skipped { reason } if reason.contains(&path.display().to_string())),
            "{outcome:?}"
        );
    };
    let outcome = finish_leftovers_after_the_lock(&lab);
    assert_eq!(pending_of(&lab, &target), record);
    assert!(matches!(outcome, Outcome::Skipped { reason } if reason == SURVIVING_COPY_REASON));
    let orig_cd = claim_dir.with_extension("orig");
    fs::rename(&claim_dir, &orig_cd).unwrap();
    fs::create_dir(&claim_dir).unwrap();
    held(&claim_dir);
    fs::remove_dir(&claim_dir).unwrap();
    fs::rename(&orig_cd, &claim_dir).unwrap();
    let private_copy = claim_dir.join(claim.copy_rm.as_ref().unwrap());
    fs::rename(&claimed, &private_copy).unwrap();
    held(&private_copy);
    fs::rename(&private_copy, &claim.aside).unwrap();
    held(&claim.aside);
    fs::rename(&claim.aside, lab.sb.root.join("removed")).unwrap();
    let private_dir = claim_dir.with_file_name(claim.dir_rm.as_ref().unwrap());
    fs::rename(&claim_dir, &private_dir).unwrap();
    held(&private_dir);
    fs::rename(&private_dir, &claim_dir).unwrap();
    fs::set_permissions(&claim_dir, fs::Permissions::from_mode(0o000)).unwrap();
    held(&claim_dir);
    fs::set_permissions(&claim_dir, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(claim_dir.join("extra"), b"data").unwrap();
    held(&claim_dir);
    fs::remove_file(claim_dir.join("extra")).unwrap();
    let cleared = finish_leftovers_after_the_lock(&lab);
    assert!(
        matches!(&cleared, Outcome::Skipped { reason } if reason.contains("Trim claim cleared")),
        "{cleared:?}"
    );
    assert!(claim_dir.is_dir());
    assert_eq!(pending_of(&lab, &target), None);
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_restore_preserves_active_state_from_concurrent_build() {
    use std::os::unix::fs::PermissionsExt as _;

    let lab = lab(1);
    lab.build(0);
    let (target, aside_ok, aside_kept) = two_copy_retained_record(&lab);
    let home = lab.sb.home();
    let id = lab.id(&target);
    let mut before = ferric::target::entry(&home, &id).unwrap();
    before.state = "active".to_owned();
    write_entry(&home, &id, &serde_json::to_vec(&before).unwrap());
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[("FERRIC_TEST_FAULT", "procscan-skip-uninspectable")],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(!aside_ok.exists(), "{report}");
    assert!(aside_kept.is_dir(), "{report}");
    let after = ferric::target::entry(&home, &id).unwrap();
    assert_eq!(after.state, "active", "{report}");
    assert!(
        matches!(
            after.pending,
            Some(ferric::target::Pending::Trimming { ref items, .. })
                if items.len() == 1 && items[0].1 == aside_kept
        ),
        "{report} {:?}",
        after.pending
    );
    fs::set_permissions(aside_kept.join("inner"), fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
#[ignore = "requires removal"]
fn ordinary_trim_clears_claiming_when_an_earlier_item_was_skipped() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let w0 = target.join("debug/incremental/w-0");
    fs::create_dir_all(w0.join("s")).unwrap();
    fs::write(w0.join("s/f"), b"data").unwrap();
    age(&w0, 30);
    let dsym = target.join("debug/deps/gone.dsym.tar");
    fs::write(&dsym, b"copy").unwrap();
    let p = lab.sb.root.join("pauses-skip-clear");
    fs::create_dir(&p).unwrap();
    let spec = format!("prune.trim-renaming:{}", p.display());
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(reached(&p, "prune.trim-renaming"));
    fs::rename(&w0, lab.sb.root.join("swapped-w0")).unwrap();
    fs::create_dir(&w0).unwrap();
    go(&p, "prune.trim-renaming");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(!dsym.exists(), "{}", prune_out(&lab));
    assert_eq!(pending_of(&lab, &target), None, "{}", prune_out(&lab));
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_restore_excludes_already_absent_aside() {
    use std::os::unix::fs::PermissionsExt as _;

    let lab = lab(1);
    lab.build(0);
    let (target, aside_ok, aside_kept) = two_copy_retained_record(&lab);
    let home = lab.sb.home();
    let id = lab.id(&target);
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    if let Some(ferric::target::Pending::Trimming { items, ids }) = &mut entry.pending {
        let absent = target.join("debug/incremental/.gone.ferric-trim-1-1");
        items.push((target.join("debug/incremental/gone"), absent));
        ids.push(Some((1, 1)));
    }
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[("FERRIC_TEST_FAULT", "procscan-skip-uninspectable")],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    fs::set_permissions(aside_kept.join("inner"), fs::Permissions::from_mode(0o755)).unwrap();
    assert!(!aside_ok.exists());
    assert!(matches!(
        pending_of(&lab, &target),
        Some(ferric::target::Pending::Trimming { ref items, .. })
            if items.len() == 1 && items[0].1 == aside_kept
    ));
}

#[test]
#[ignore = "requires removal"]
fn whole_target_claim_records_private_removal_names_and_restores_on_enotempty() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let pauses = lab.sb.root.join("pauses-enotempty");
    fs::create_dir(&pauses).unwrap();
    let spec = format!(
        "prune.claim-recorded:{0},fsat.before-final-rmdir:{0}",
        pauses.display()
    );
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(
        reached(&pauses, "prune.claim-recorded"),
        "{}",
        prune_out(&lab)
    );
    let raw: serde_json::Value = serde_json::from_slice(
        &fs::read(
            lab.sb
                .home()
                .targets_dir()
                .join(format!("{}.json", lab.id(&target))),
        )
        .unwrap(),
    )
    .unwrap();
    let claim0 = &raw["pending"]["claims"][0];
    assert_claim_prefix(
        Path::new(claim0["claimed"].as_str().unwrap()),
        ".ferric-claim-",
    );
    assert!(
        claim0["copy_rm"]
            .as_str()
            .is_some_and(|s| s.starts_with(".ferric-rm-")),
        "{raw}"
    );
    assert!(
        claim0["dir_rm"]
            .as_str()
            .is_some_and(|s| s.starts_with(".ferric-rm-")),
        "{raw}"
    );
    go(&pauses, "prune.claim-recorded");
    assert!(
        reached(&pauses, "fsat.before-final-rmdir"),
        "{}",
        prune_out(&lab)
    );
    let claimed = claimed_path(&lab, &target);
    fs::write(claimed.join("keep"), b"keep").unwrap();
    go(&pauses, "fsat.before-final-rmdir");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(claimed.join("keep").is_file(), "not restored: {report}");
    assert!(matches!(
        pending_of(&lab, &target),
        Some(ferric::target::Pending::Claiming { .. })
    ));
}

#[test]
#[ignore = "requires removal"]
fn whole_target_recovery_refuses_present_aside_in_replacement_worktree() {
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let target = lab.target(0);
    let id = lab.id(&target);
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    let (dev, ino) = ferric::target::ids(&target).unwrap();
    let aside = lab.worktrees[0].join(".target.ferric-removing-present-1");
    entry.generation += 1;
    entry.state = "deleting".to_owned();
    let pending = ferric::target::Pending::Deleting {
        aside: aside.clone(),
        dev,
        ino,
        generation: entry.generation,
        parent_ids: ferric::target::ids(&lab.worktrees[0]),
    };
    entry.pending = Some(pending.clone());
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    let moved_aside = lab.sb.root.join("aside-moved-for-swap");
    fs::rename(&target, &moved_aside).unwrap();
    fs::rename(&lab.worktrees[0], lab.sb.root.join("orig-wt-present")).unwrap();
    fs::create_dir(&lab.worktrees[0]).unwrap();
    fs::rename(&moved_aside, &aside).unwrap();
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[]);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(aside.join("debug").is_dir(), "{report}");
    assert_eq!(pending_of(&lab, &target), Some(pending), "{report}");
    assert_eq!(events(&lab, "prune.gc"), 0, "{report}");
}

#[test]
#[ignore = "requires removal"]
fn whole_target_delete_stops_between_directory_levels_when_worktree_moves() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    fs::create_dir_all(target.join("nested-keep/sub")).unwrap();
    fs::write(target.join("nested-keep/sub/file"), b"keep").unwrap();
    let pauses = lab.sb.root.join("pauses-levels");
    fs::create_dir(&pauses).unwrap();
    let spec = format!("fsat.nested-before-open:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_FAULT", "procscan-skip-uninspectable"),
        ],
    );
    assert!(
        reached(&pauses, "fsat.nested-before-open"),
        "{}",
        prune_out(&lab)
    );
    let claim_name = claimed_path(&lab, &target)
        .parent()
        .unwrap()
        .file_name()
        .unwrap()
        .to_os_string();
    let moved_wt = lab.sb.root.join("moved-wt-mid-level");
    fs::rename(&lab.worktrees[0], &moved_wt).unwrap();
    fs::create_dir(&lab.worktrees[0]).unwrap();
    go(&pauses, "fsat.nested-before-open");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    let moved_copy = moved_wt.join(&claim_name).join("copy");
    assert!(
        moved_copy.join("debug").is_dir() || moved_copy.join("nested-keep/sub/file").is_file(),
        "{report}"
    );
    assert!(!report.contains("\"result\": \"done\""), "{report}");
    assert!(matches!(
        pending_of(&lab, &target),
        Some(ferric::target::Pending::Claiming { .. })
    ));
}

#[test]
#[ignore = "requires removal"]
fn whole_target_delete_clear_retry_keeps_not_durable_observation() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let reg = lab
        .sb
        .home()
        .targets_dir()
        .join(format!("{}.json", lab.id(&target)));
    let pauses = lab.sb.root.join("pauses-w4-retry");
    fs::create_dir(&pauses).unwrap();
    let spec = format!(
        "prune.before-clear-record:{0},prune.w4-after-try:{0}",
        pauses.display()
    );
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            (
                "FERRIC_TEST_FAULT",
                "procscan-skip-uninspectable,record-w4-after",
            ),
        ],
    );
    assert!(
        reached(&pauses, "prune.before-clear-record"),
        "{}",
        prune_out(&lab)
    );
    let mut changed: serde_json::Value = serde_json::from_slice(&fs::read(&reg).unwrap()).unwrap();
    changed["extra_marker"] = serde_json::json!("v2");
    go(&pauses, "prune.before-clear-record");
    assert!(
        reached(&pauses, "prune.w4-after-try"),
        "{}",
        prune_out(&lab)
    );
    fs::write(&reg, serde_json::to_vec_pretty(&changed).unwrap()).unwrap();
    go(&pauses, "prune.w4-after-try");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(
        report.contains("the record was cleared, but its directory sync failed"),
        "{report}"
    );
    assert!(
        report.contains("the registry now holds another entry"),
        "{report}"
    );
    assert!(!report.contains("\"result\": \"done\""), "{report}");
    let after: serde_json::Value = serde_json::from_slice(&fs::read(&reg).unwrap()).unwrap();
    assert_eq!(after["extra_marker"].as_str(), Some("v2"), "{after}");
    assert!(matches!(
        pending_of(&lab, &target),
        Some(ferric::target::Pending::Claiming { .. })
    ));
}

#[test]
#[ignore = "requires removal"]
fn whole_target_clear_retry_reports_not_cleared_when_no_write_lands() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let reg = lab
        .sb
        .home()
        .targets_dir()
        .join(format!("{}.json", lab.id(&target)));
    let pauses = lab.sb.root.join("pauses-w4-before");
    fs::create_dir(&pauses).unwrap();
    let spec = format!(
        "prune.before-clear-record:{0},prune.w4-after-try:{0}",
        pauses.display()
    );
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            (
                "FERRIC_TEST_FAULT",
                "procscan-skip-uninspectable,record-w4-before",
            ),
        ],
    );
    assert!(reached(&pauses, "prune.before-clear-record"));
    let mut changed: serde_json::Value = serde_json::from_slice(&fs::read(&reg).unwrap()).unwrap();
    let next_gen = changed["generation"].as_u64().unwrap() + 1;
    changed["generation"] = serde_json::json!(next_gen);
    go(&pauses, "prune.before-clear-record");
    assert!(reached(&pauses, "prune.w4-after-try"));
    fs::write(&reg, serde_json::to_vec_pretty(&changed).unwrap()).unwrap();
    go(&pauses, "prune.w4-after-try");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(
        report.contains("the record could not be cleared"),
        "{report}"
    );
    assert!(!report.contains("the record was cleared"), "{report}");
    let after: serde_json::Value = serde_json::from_slice(&fs::read(&reg).unwrap()).unwrap();
    assert_eq!(after["generation"].as_u64(), Some(next_gen), "{after}");
}

#[test]
#[ignore = "requires removal"]
fn whole_target_clear_reads_the_registration_once_before_the_first_write() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let name = format!("{}.json", lab.id(&target));
    let pauses = lab.sb.root.join("record-read");
    fs::create_dir(&pauses).unwrap();
    let before = "prune.before-clear-record";
    let after = "prune.w4-after-try";
    let spec = format!("{before}:{0},{after}:{0}", pauses.display());
    let trace = pauses.join("trace");
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_TRACE", trace.to_str().unwrap()),
            (ferric::fault::TRACE_READ_ENV, &name),
            (
                "FERRIC_TEST_FAULT",
                "procscan-skip-uninspectable,record-w4-unreadable#1",
            ),
        ],
    );
    assert!(reached(&pauses, before), "{}", prune_out(&lab));
    let pid = fs::read_to_string(pauses.join(format!("{before}.reached"))).unwrap();
    let marker = format!(" {pid} fsat.read-text\n");
    let reads = || {
        fs::read_to_string(&trace)
            .unwrap()
            .matches(marker.as_str())
            .count()
    };
    let start = reads();
    go(&pauses, before);
    assert!(reached(&pauses, after), "{}", prune_out(&lab));
    let count = reads() - start;
    go(&pauses, after);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert_eq!(count, 1, "initial registration reads");
    assert_eq!(pending_of(&lab, &target), None);
}

#[test]
#[ignore = "requires removal"]
fn whole_target_clear_retry_requires_the_same_registration_bytes() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let home = lab.sb.home();
    let id = lab.id(&target);
    let point = "prune.w4-after-try";
    let faults = "procscan-skip-uninspectable,record-w4-before#1";
    let (mut pruner, pauses) = pause_record_update(&lab, "surplus", point, faults);
    let registry = ferric::fsat::Dir::open(&home.targets_dir()).unwrap();
    let name = format!("{id}.json");
    let read = || registry.read_text(name.as_ref()).unwrap().unwrap();
    let entry = ferric::target::entry(&home, &id).unwrap();
    let replacement = format!("{}\n", read());
    write_entry(&home, &id, replacement.as_bytes());
    assert_eq!(ferric::target::entry(&home, &id).unwrap(), entry);
    let unchanged = unchanged_registration(&lab, &target);
    go(&pauses, point);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
    let outcome = &report["results"][0]["outcome"];
    assert_eq!(outcome["result"], "partial", "W4 retry: {outcome}");
    assert!(
        outcome["error"]
            .as_str()
            .unwrap()
            .contains("the record could not be cleared")
    );
    assert_eq!(read(), replacement);
    unchanged();
}

#[test]
#[ignore = "requires removal"]
fn whole_target_clear_requires_the_pending_claim() {
    let point = "prune.before-clear-record";
    for case in ["different", "none", "absent", "recovery"] {
        let lab = lab(1);
        lab.build(0);
        let target = lab.target(0);
        let home = lab.sb.home();
        let id = lab.id(&target);
        let recovery = case == "recovery";
        let payload = target.join("payload");
        fs::write(&payload, vec![42; 16384]).unwrap();
        let bytes = prune::walk_allocated(&payload)
            + prune::walk_allocated(&target.join(ferric::target::MARKER));
        let (state, section) = if recovery {
            whole_target_recovery_record(&lab);
            ("live", "leftovers")
        } else {
            ("surplus", "results")
        };
        let (mut pruner, pauses) =
            pause_record_update(&lab, state, point, "procscan-skip-uninspectable");
        let registry = ferric::fsat::Dir::open(&home.targets_dir()).unwrap();
        let name = format!("{id}.json");
        let mut entry = ferric::target::entry(&home, &id).unwrap();
        let Some(ferric::target::Pending::Claiming { previous, .. }) = entry.pending else {
            panic!("expected a removal claim");
        };
        if case == "absent" || recovery {
            registry
                .rename_new(name.as_ref(), "saved".as_ref())
                .unwrap();
        } else {
            entry.pending = (case == "different").then_some(*previous);
            write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
        }
        let expected = registry.read_text(name.as_ref()).unwrap();
        go(&pauses, point);
        assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
        let report: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
        let outcome = &report[section][0]["outcome"];
        assert_eq!(outcome["result"], "partial", "{case}: {outcome}");
        assert_eq!(
            outcome["error"],
            "the record update could not be confirmed. recovery skips the removal claim and \
             no supported tool resolves it yet; do not delete or move its paths by hand"
        );
        assert_eq!(outcome["bytes"], bytes);
        if !recovery {
            assert_eq!(trim_item_event(&lab, &target)["bytes"], outcome["bytes"]);
        }
        assert_eq!(registry.read_text(name.as_ref()).unwrap(), expected);
    }
}

#[test]
#[ignore = "requires removal"]
fn whole_target_claim_prepub_cleanup_reports_error() {
    let lab = lab(1);
    lab.build(0);
    let pauses = lab.sb.root.join("pauses-prepub-cleanup");
    fs::create_dir(&pauses).unwrap();
    let spec = format!(
        "prune.before-claim-dir-remove:{0},fsat.after-private-rename:{0}",
        pauses.display()
    );
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            (
                "FERRIC_TEST_FAULT",
                "procscan-skip-uninspectable,record-claim-before,claim-cleanup-sync-error",
            ),
        ],
    );
    assert!(
        reached(&pauses, "prune.before-claim-dir-remove"),
        "{}",
        prune_out(&lab)
    );
    let claim_dir = fs::read_dir(&lab.worktrees[0])
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(".ferric-claim-"))
        })
        .expect("staged claim dir");
    go(&pauses, "prune.before-claim-dir-remove");
    assert!(
        reached(&pauses, "fsat.after-private-rename"),
        "{}",
        prune_out(&lab)
    );
    let priv_dir = fs::read_dir(&lab.worktrees[0])
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(".ferric-rm-"))
        })
        .expect("private rename dir");
    let priv_name = priv_dir.file_name().unwrap().to_string_lossy().into_owned();
    fs::write(priv_dir.join("keep"), "x").unwrap();
    fs::create_dir(&claim_dir).unwrap();
    go(&pauses, "fsat.after-private-rename");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(report.contains("cleanup "), "{report}");
    assert!(report.contains(&format!("private {priv_name}")), "{report}");
    assert!(report.contains("rollback failed"), "{report}");
    assert!(report.contains("parent sync failed"), "{report}");
    assert!(priv_dir.join("keep").is_file(), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn whole_target_clear_unreadable_uses_claim_wording_and_forget_refuses() {
    let lab = lab(2);
    lab.build(0);
    let (t0, t1) = (lab.target(0), lab.target(1));
    let f = "procscan-skip-uninspectable,record-w4-unreadable";
    let mut pruner = prune_cli(&lab, "surplus", &["--apply"], &[("FERRIC_TEST_FAULT", f)]);
    assert_eq!(pruner.wait(), Some(0));
    let out = prune_out(&lab);
    assert!(out.contains("no supported tool resolves it yet") && !out.contains("targets forget"));
    let e = ferric::target::forget(&lab.sb.home(), &t0).unwrap_err();
    assert!(e.to_string().contains("no supported tool resolves it yet"));
    assert!(pending_of(&lab, &t0).is_some());
    lab.build(1);
    assert!(ferric::target::forget(&lab.sb.home(), &t1).unwrap());
}

fn assert_one_cleanup_sync(pauses: &Path) {
    let trace = fs::read_to_string(pauses.join("trace")).unwrap();
    let attempts = trace.matches(" prune.claim-cleanup-sync\n").count();
    assert_eq!(attempts, 1, "cleanup sync count: {trace}");
}

#[test]
#[ignore = "requires removal"]
fn claim_staging_failure_syncs_the_cleanup_parent_once() {
    for (trim, recovery) in [(false, false), (false, true), (true, false), (true, true)] {
        let lab = lab(1);
        let target = cleanup_copies(&lab, trim && recovery, 1);
        if !trim && recovery {
            whole_target_recovery_record(&lab);
        }
        let point = "prune.before-claim-dir-remove";
        let faults = "procscan-skip-uninspectable,claim-stage-sync-error";
        let state = if recovery || trim { "live" } else { "surplus" };
        let (mut pruner, pauses) = pause_record_update(&lab, state, point, faults);
        let record = pending_of(&lab, &target);
        go(&pauses, point);
        assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
        assert!(prune_out(&lab).contains("injected staging sync error"));
        assert_eq!(pending_of(&lab, &target), record);
        assert_one_cleanup_sync(&pauses);
    }
}

#[test]
#[ignore = "requires removal"]
fn claim_cleanup_sync_failure_keeps_the_record_and_counts_the_copy() {
    use std::os::unix::fs::MetadataExt as _;

    for (trim, recovery) in [(false, false), (false, true), (true, false), (true, true)] {
        let lab = lab(1);
        lab.build(0);
        let target = lab.target(0);
        let file = if trim && recovery {
            one_copy_record(&lab).1.join("nested/data")
        } else if trim {
            target.join("debug/deps/gone.dsym.tar")
        } else {
            target.join("payload")
        };
        fs::write(&file, vec![42; 16384]).unwrap();
        let mut bytes = fs::metadata(file).unwrap().blocks() * 512;
        if !trim {
            bytes += fs::metadata(target.join(ferric::target::MARKER))
                .unwrap()
                .blocks()
                * 512;
            if recovery {
                whole_target_recovery_record(&lab);
            }
        }
        let point = "prune.before-claim-dir-remove";
        let faults = "procscan-skip-uninspectable,claim-cleanup-sync-error";
        let state = if recovery || trim { "live" } else { "surplus" };
        let (mut pruner, pauses) = pause_record_update(&lab, state, point, faults);
        let copy = claimed_path(&lab, &target);
        let dir = copy.parent().unwrap();
        assert!(fs::read_dir(dir).unwrap().next().is_none());
        let record = pending_of(&lab, &target);
        go(&pauses, point);
        assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
        let report: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
        let section = if recovery { "leftovers" } else { "results" };
        let outcome = &report[section][0]["outcome"];
        assert_eq!(outcome["result"], "partial", "sync result: {outcome}");
        assert_eq!(outcome["bytes"], bytes);
        assert_eq!(pending_of(&lab, &target), record);
        assert!(!dir.try_exists().unwrap());
        let error = outcome["error"].as_str().unwrap();
        let note = "copy removed; claim directory cleanup failed";
        assert_eq!(error.matches(note).count(), 1, "{error}");
        assert_eq!(error.matches("parent sync failed").count(), 1, "{error}");
        assert_one_cleanup_sync(&pauses);
        if !trim {
            let prefix = format!("{note}: {}:", dir.display());
            assert!(error.starts_with(&prefix), "{error}");
            let guidance = "the claiming record stays; recovery skips the removal claim and \
                no supported tool resolves it yet; do not delete or move its paths by hand";
            assert!(error.ends_with(guidance), "claim guidance: {error}");
        }
    }
}

#[test]
#[ignore = "requires removal"]
fn whole_target_post_publish_claim_dir_failure_syncs_parent() {
    let lab = lab(1);
    lab.build(0);
    let p = lab.sb.root.join("pauses-postpub-sync");
    fs::create_dir(&p).unwrap();
    let spec = format!("prune.before-claim-dir-remove:{}", p.display());
    let f = "procscan-skip-uninspectable,claim-cleanup-sync-error";
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[("FERRIC_TEST_PAUSE", &spec), ("FERRIC_TEST_FAULT", f)],
    );
    assert!(reached(&p, "prune.before-claim-dir-remove"));
    for e in fs::read_dir(&lab.worktrees[0]).unwrap().flatten() {
        if e.file_name()
            .to_string_lossy()
            .starts_with(".ferric-claim-")
        {
            fs::write(e.path().join("keep"), "x").unwrap();
        }
    }
    go(&p, "prune.before-claim-dir-remove");
    assert_eq!(pruner.wait(), Some(0));
    assert!(prune_out(&lab).contains("parent sync failed"));
}

#[test]
#[ignore = "requires removal"]
fn whole_target_delete_refuses_clear_when_private_dir_name_exists() {
    for point in ["prune.before-clear-pending", "prune.before-clear-record"] {
        for recovery in [false, true] {
            let lab = lab(1);
            lab.build(0);
            let target = lab.target(0);
            let payload = target.join("payload");
            fs::write(&payload, vec![42; 16384]).unwrap();
            let bytes = prune::walk_allocated(&payload)
                + prune::walk_allocated(&target.join(ferric::target::MARKER));
            let (state, section) = if recovery {
                whole_target_recovery_record(&lab);
                ("live", "leftovers")
            } else {
                ("surplus", "results")
            };
            let (mut pruner, pauses) =
                pause_record_update(&lab, state, point, "procscan-skip-uninspectable");
            let unchanged = unchanged_registration(&lab, &target);
            let record = pending_of(&lab, &target);
            let Some(ferric::target::Pending::Claiming { claims, .. }) = &record else {
                panic!("expected a removal claim");
            };
            let private = lab.worktrees[0].join(claims[0].dir_rm.as_ref().unwrap());
            fs::create_dir(&private).unwrap();
            let canary = private.join("canary");
            fs::write(&canary, b"keep").unwrap();
            go(&pauses, point);
            assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
            unchanged();
            assert_eq!(pending_of(&lab, &target), record);
            assert_eq!(fs::read(canary).unwrap(), b"keep");
            let report: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
            let outcome = &report[section][0]["outcome"];
            assert_eq!(outcome["result"], "partial");
            assert_eq!(outcome["bytes"], bytes);
            let cause = if point == "prune.before-clear-pending" {
                "the worktree or claim absence could not be confirmed"
            } else {
                "the record update could not be confirmed"
            };
            let expected = format!(
                "{cause}. recovery skips the removal claim and \
                no supported tool resolves it yet; do not delete or move its paths by hand"
            );
            assert_eq!(outcome["error"], expected, "claim guidance: {section}");
        }
    }
}

#[test]
#[ignore = "requires removal"]
fn claim_open_failure_reports_the_unverified_directory() {
    let lab = lab(1);
    lab.build(0);
    let (target, aside, pending) = whole_target_recovery_record(&lab);
    let ids = ferric::target::ids(&aside).unwrap();
    let point = "prune.claim-dir-created";
    let (mut pruner, pauses) =
        pause_record_update(&lab, "live", point, "procscan-skip-uninspectable");
    let dir = fs::read_dir(&lab.worktrees[0])
        .unwrap()
        .map(|entry| entry.unwrap())
        .find(|entry| {
            entry
                .file_name()
                .to_string_lossy()
                .starts_with(".ferric-claim-")
        })
        .unwrap()
        .path();
    let saved = lab.sb.root.join("saved-claim");
    fs::rename(&dir, &saved).unwrap();
    std::os::unix::fs::symlink(&saved, &dir).unwrap();
    let cause = ferric::fsat::Dir::open(&dir).unwrap_err();
    go(&pauses, point);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert_eq!(fs::read_link(&dir).unwrap(), saved);
    assert!(saved.is_dir());
    assert_eq!(ferric::target::ids(&aside), Some(ids));
    assert_eq!(pending_of(&lab, &target), Some(pending));
    let report: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
    let outcome = &report["leftovers"][0]["outcome"];
    assert_eq!(outcome["result"], "failed");
    let error = outcome["error"].as_str().unwrap();
    let detail = format!("cannot verify claim directory {}: {cause}", dir.display());
    assert!(error.starts_with(&detail), "{error}");
    assert!(error.contains("may remain"), "{error}");
}

#[test]
#[ignore = "requires removal"]
fn whole_target_claim_staging_sync_failure_leaves_no_orphan_claim_dir() {
    let lab = lab(1);
    lab.build(0);
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[(
            "FERRIC_TEST_FAULT",
            "procscan-skip-uninspectable,claim-stage-sync-error",
        )],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(report.contains("sync claim dir"), "{report}");
    let any = fs::read_dir(&lab.worktrees[0]).unwrap().flatten().any(|e| {
        e.file_name()
            .to_string_lossy()
            .starts_with(".ferric-claim-")
    });
    assert!(!any, "orphan claim dir: {report}");
}

#[test]
#[ignore = "requires removal"]
fn a_delete_that_fails_partway_still_runs_kache_gc() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fs::write(t.join("debug/deps/stuck"), "x").unwrap();
    use std::os::unix::fs::PermissionsExt as _;
    fs::set_permissions(t.join("debug/deps"), fs::Permissions::from_mode(0o555)).unwrap();
    let mut pruner = prune_cli(&lab, "surplus", &["--apply"], &[]);
    let code = pruner.wait();
    // Let the temp dir clean up.
    let aside = claimed_path(&lab, &t);
    fs::set_permissions(aside.join("debug/deps"), fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(code, Some(0), "{}", pruner.stderr());
    assert!(prune_out(&lab).contains("partial"), "{}", prune_out(&lab));
    assert_eq!(
        events(&lab, "prune.gc"),
        1,
        "kache gc didn't run: {}",
        prune_out(&lab)
    );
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

#[test]
#[ignore = "requires removal"]
fn ordinary_trim_reports_partial_progress_and_runs_gc_only_for_freed_bytes() {
    check_ordinary_trim_progress(false);
    check_ordinary_trim_progress(true);
}

fn check_ordinary_trim_progress(empty: bool) {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let item = t.join("debug/incremental/w-a");
    fs::create_dir_all(&item).unwrap();
    let bytes = trim_files(&item, empty);
    age(&t.join("debug"), 30);
    let faults = "procscan-skip-uninspectable,fsat-fail-after-unlink";
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_FAULT", faults)]);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let action = trim_item_event(&lab, &item);
    let record = pending_of(&lab, &t);
    let copy = claimed_path(&lab, &t);
    let removed = removed_trim_bytes(&copy, bytes);
    let json: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
    let outcome = &json["results"][0]["outcome"];
    assert_eq!(
        outcome["result"], "partial",
        "live unlink progress: {outcome}"
    );
    assert_eq!(outcome["bytes"], removed, "ordinary trim bytes");
    assert!(
        outcome["error"]
            .as_str()
            .unwrap()
            .contains("injected failure after an unlink")
    );
    assert_eq!(events(&lab, "prune.gc"), usize::from(removed > 0));
    assert_eq!(events(&lab, "prune.action"), 1);
    assert_eq!(action["action"], "trim");
    assert_eq!(
        action["result"]["result"], "partial",
        "live trim progress: {action}"
    );
    assert_eq!(
        action["result"]["error"],
        "delete the aside: injected failure after an unlink"
    );
    assert_eq!(action["result"]["bytes"], removed, "live trim result bytes");
    assert_eq!(action["bytes"], removed);
    let survivor = fs::read_dir(&copy).unwrap().next().unwrap().unwrap().path();
    let contents = fs::read(&survivor).unwrap();
    let mut again = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_FAULT", faults)]);
    assert_eq!(again.wait(), Some(0), "{}", again.stderr());
    assert_eq!(fs::read(survivor).unwrap(), contents);
    assert_eq!(pending_of(&lab, &t), record);
    assert!(prune_out(&lab).contains("removal claim held"));
    assert!(
        prune_out(&lab).contains("\"result\": \"skipped\""),
        "{}",
        prune_out(&lab)
    );
    assert_eq!(events(&lab, "prune.gc"), usize::from(removed > 0));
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
#[ignore = "requires removal"]
fn duplicate_hints_after_planning_stop_apply() {
    let lab = lab(1);
    lab.build(0);
    let root = lab.sb.root.join("wt");
    lab.sb
        .config(&format!("managed_roots = [\"{}\"]\n", root.display()));
    let pauses = lab.sb.root.join("pauses");
    fs::create_dir(&pauses).unwrap();
    let spec = format!("prune.planned:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[("FERRIC_TEST_PAUSE", &spec)],
    );
    assert!(reached(&pauses, "prune.planned"), "{}", prune_out(&lab));
    let worktree = &lab.worktrees[0];
    let wire = lab.hints_wire(&root, &[(worktree, "surplus"), (worktree, "busy")]);
    fs::write(lab.sb.root.join("hints.json"), wire.to_string()).unwrap();
    go(&pauses, "prune.planned");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
    assert_eq!(report["plans"][0]["action"]["kind"], "delete");
    let outcome = &report["results"][0]["outcome"];
    assert_eq!(outcome["result"], "skipped");
    assert_eq!(
        outcome["reason"],
        "unmanaged (protective hint in rejected answer)"
    );
    assert!(lab.target(0).join("debug").is_dir());
}

#[test]
#[ignore = "requires removal"]
fn hints_rejected_after_planning_cannot_authorize_a_delete() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let pauses = lab.sb.root.join("pauses");
    fs::create_dir(&pauses).unwrap();
    let spec = format!("prune.planned:{}", pauses.display());
    lab.sb.config(&format!(
        "managed_roots = [\"{}\"]\n",
        lab.sb.root.join("wt").display()
    ));
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[("FERRIC_TEST_PAUSE", &spec)],
    );
    assert!(reached(&pauses, "prune.planned"), "{}", prune_out(&lab));
    let file = lab.sb.root.join("hints.json");
    fs::write(&file, b"{").unwrap();
    go(&pauses, "prune.planned");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
    assert_eq!(report["plans"][0]["action"]["kind"], "delete");
    assert_eq!(
        report["results"][0]["outcome"]["reason"], "its ownership evidence changed since the plan",
        "ignored rejected hints at apply"
    );
    assert!(target.join("debug").is_dir());
    let (_, dry) = hints_json(&lab, "prune", Some(&file));
    assert_eq!(dry["plans"][0]["managed"]["evidence"], "managed_roots");
    lab.sb.config("");
    let (_, dry) = hints_json(&lab, "prune", Some(&file));
    assert_eq!(
        dry["plans"][0]["managed"]["unmanaged"],
        "no-ownership-evidence"
    );
}

#[test]
#[ignore = "requires removal"]
fn hints_that_change_before_the_apply_stop_it() {
    // The plan sees `surplus`. Before the apply, the harness marks the
    // worktree `busy`. The CLI reads the hints again and must not delete.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let pauses = lab.sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.planned:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[("FERRIC_TEST_PAUSE", &spec)],
    );
    assert!(reached(&pauses, "prune.planned"), "{}", prune_out(&lab));
    write_hints(&lab, &lab.hints(&[(&lab.worktrees[0], "busy")]));
    go(&pauses, "prune.planned");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(
        t.join("debug").is_dir(),
        "an apply ignored hints that changed: {}",
        prune_out(&lab)
    );
}

#[test]
#[ignore = "requires removal"]
fn the_delete_record_and_the_aside_rename_are_synced_in_order() {
    let lab = lab(1);
    lab.build(0);
    let trace = lab.sb.root.join("trace");
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[("FERRIC_TEST_TRACE", trace.to_str().unwrap())],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let markers: Vec<String> = fs::read_to_string(&trace)
        .unwrap_or_default()
        .lines()
        .filter_map(|l| l.splitn(3, ' ').nth(2).map(str::to_owned))
        .collect();
    let at = |m: &str| markers.iter().position(|x| x == m);
    let renamed = at("prune.aside-renamed").expect("no aside rename traced");
    // The `deleting` record: file synced, then its directory, before the
    // rename. The rename is synced before anything is deleted.
    let record = markers[..renamed]
        .iter()
        .rposition(|m| m == "registry.dir-synced")
        .expect("the record's directory wasn't synced before the rename");
    assert!(
        markers[..record]
            .iter()
            .any(|m| m == "registry.file-synced"),
        "{markers:?}"
    );
    assert_eq!(
        markers.get(renamed + 1).map(String::as_str),
        Some("prune.aside-synced"),
        "{markers:?}"
    );
}

#[test]
#[ignore = "requires removal"]
fn an_unreadable_mount_list_fails_closed() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let faults = "procscan-skip-uninspectable,mount-list-error";
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[("FERRIC_TEST_FAULT", faults)],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(
        t.join("debug").is_dir(),
        "a prune ran without its mount list: {}",
        prune_out(&lab)
    );
    assert!(
        prune_out(&lab).contains("mount list can't be read"),
        "{}",
        prune_out(&lab)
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
#[ignore = "requires removal"]
fn the_deep_walk_stops_at_a_depth_it_can_hold() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let mut deep = t.join("debug/deep");
    for _ in 0..170 {
        deep.push("d");
    }
    fs::create_dir_all(&deep).unwrap();
    let report = sweep_cli(&lab, &[]);
    assert!(report.contains("walk-too-deep"), "{report}");
    assert!(t.join("debug").is_dir(), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn the_deep_walk_budget_counts_the_entries_that_are_listed() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    // Ten levels of three entries: the pending names of every level on the
    // path count at once.
    let mut level = t.join("debug/wide");
    for _ in 0..10 {
        fs::create_dir_all(level.join("next")).unwrap();
        fs::write(level.join("a"), b"").unwrap();
        fs::write(level.join("b"), b"").unwrap();
        level.push("next");
    }
    let report = sweep_cli(&lab, &[("FERRIC_TEST_WALK_LIMIT", "25")]);
    assert!(report.contains("walk-too-large"), "{report}");
    assert!(t.join("debug").is_dir(), "{report}");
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

#[test]
#[ignore = "requires removal"]
fn the_mount_list_is_read_after_the_walk_for_a_checkout() {
    // A checkout inside the target stops the plan at the walk. The mount
    // list, which is read after the walk, is not asked.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fs::create_dir_all(t.join("debug/nested/.git")).unwrap();
    let faults = "procscan-skip-uninspectable,mount-list-error";
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[("FERRIC_TEST_FAULT", faults)],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let out = prune_out(&lab);
    assert!(out.contains("source"), "{out}");
    assert!(!out.contains("mount list can't be read"), "{out}");
    assert!(t.join("debug").is_dir(), "{out}");
}

#[test]
#[ignore = "requires removal"]
fn a_failed_git_lookup_fails_closed() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let faults = "procscan-skip-uninspectable,git-lookup-error";
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[("FERRIC_TEST_FAULT", faults)],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(
        t.join("debug").is_dir(),
        "a prune ran past a failed .git lookup: {}",
        prune_out(&lab)
    );
    assert!(
        prune_out(&lab).contains("injected lookup error"),
        "{}",
        prune_out(&lab)
    );
}

#[test]
#[ignore = "requires removal"]
fn a_trim_rename_that_isnt_durable_keeps_its_record() {
    // The rename aside succeeds, but its directory sync fails (injected):
    // the item is not deleted, and the trim record stays.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fs::create_dir_all(t.join("debug/incremental/w-a")).unwrap();
    age(&t.join("debug"), 30);
    let faults = "procscan-skip-uninspectable,fsat-sync-error";
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_FAULT", faults)]);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    // The copy is not deleted: a rename that is not durable fails the verify,
    // the copy is put back (its parent can't be synced either, here), and the
    // record stays, listing it, for a person.
    let back = t.join("debug/incremental/w-a");
    let aside = fs::read_dir(t.join("debug/incremental"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.to_string_lossy().contains("ferric-trim"));
    assert!(
        back.is_dir() || aside.is_some_and(|a| a.is_dir()),
        "an item whose rename wasn't durable was deleted: {}",
        prune_out(&lab)
    );
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert!(
        entry.pending.is_some(),
        "the record of an undurable rename was cleared: {}",
        prune_out(&lab)
    );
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

/// The pid in `path`, once it is there. On a timeout the failure says how
/// long it waited, whether the process that the test started had exited
/// (its status), whether the fake cargo started, and the sandbox's events:
/// a slow start and an early failure then look different. It
/// never reads the process's stderr: a survivor can hold that pipe open, so
/// a read to its end could hang the failed test.
fn pid_file(lab: &Lab, run: &mut Supervised, path: &Path) -> i32 {
    let start = std::time::Instant::now();
    let found = common::wait_until(Duration::from_secs(10), || {
        fs::read_to_string(path).is_ok_and(|t| t.trim().parse::<i32>().is_ok())
    });
    if !found {
        let waited = start.elapsed();
        let state = run
            .exited()
            .map_or_else(|| "still runs".to_owned(), |s| format!("exited ({s})"));
        let log = fs::read_to_string(lab.sb.log()).unwrap_or_default();
        let events = fs::read_to_string(lab.sb.home().events_path()).unwrap_or_default();
        panic!(
            "no pid in {} after {waited:?}; the process that the test started {state}\n\
             cargo log: {log}\nevents:\n{events}",
            path.display()
        );
    }
    fs::read_to_string(path).unwrap().trim().parse().unwrap()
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
    let child = pid_file(
        &lab,
        &mut run,
        &PathBuf::from(format!("{}.child", base.display())),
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
    let grandchild = pid_file(
        &lab,
        &mut run,
        &PathBuf::from(format!("{}.child", base.display())),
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

#[test]
#[ignore = "requires removal"]
fn recovery_keeps_the_record_when_it_cant_sync_a_gone_aside() {
    // A pruner died after recording a delete, before its rename. The aside
    // is gone (never made). Recovery may clear the record only once the
    // worktree directory is synced. With the sync failing (injected), the
    // record stays.
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let t = lab.target(0);
    let id = lab.id(&t);
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    let (dev, ino) = ferric::target::ids(&t).unwrap();
    entry.generation += 1;
    entry.state = "deleting".to_owned();
    entry.pending = Some(ferric::target::Pending::Deleting {
        aside: lab.worktrees[0].join(".target.ferric-removing-5-5"),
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
    let faults = "procscan-skip-uninspectable,fsat-sync-error";
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_FAULT", faults)]);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(
        ferric::target::entry(&home, &id).unwrap().pending.is_some(),
        "a record was cleared without a durable directory: {}",
        prune_out(&lab)
    );
}

#[test]
#[ignore = "requires removal"]
fn trim_recovery_keeps_the_record_when_it_cant_sync_a_gone_aside() {
    // A trim record whose aside is already gone: recovery may clear it only
    // after syncing that aside's directory. With the sync failing
    // (injected), the record stays.
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let t = lab.target(0);
    let id = lab.id(&t);
    let inc = t.join("debug/incremental");
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.state = "trimming".to_owned();
    entry.pending = Some(ferric::target::Pending::Trimming {
        items: vec![(inc.join("w-old"), inc.join(".w-old.ferric-trim-6-6"))],
        ids: vec![Some((1, 1))],
    });
    fs::write(
        home.targets_dir().join(format!("{id}.json")),
        serde_json::to_vec(&entry).unwrap(),
    )
    .unwrap();
    let faults = "procscan-skip-uninspectable,fsat-sync-error";
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_FAULT", faults)]);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(
        ferric::target::entry(&home, &id).unwrap().pending.is_some(),
        "a trim record was cleared without a durable directory: {}",
        prune_out(&lab)
    );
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
    let grandchild = pid_file(
        &lab,
        &mut run,
        &PathBuf::from(format!("{}.child", base.display())),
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
#[ignore = "requires removal"]
fn trim_recovery_syncs_the_nearest_directory_of_a_gone_parent() {
    // A trim record whose aside's whole directory is gone: recovery may
    // clear it only after syncing the nearest directory that still exists.
    // With the sync failing (injected), the record stays.
    let lab = lab(1);
    lab.build(0);
    let home = lab.sb.home();
    let t = lab.target(0);
    let id = lab.id(&t);
    let gone_dir = t.join("debug/incremental/gone-dir");
    assert!(!gone_dir.exists());
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.state = "trimming".to_owned();
    entry.pending = Some(ferric::target::Pending::Trimming {
        items: vec![(
            gone_dir.join("w-old"),
            gone_dir.join(".w-old.ferric-trim-7-7"),
        )],
        ids: vec![Some((1, 1))],
    });
    fs::write(
        home.targets_dir().join(format!("{id}.json")),
        serde_json::to_vec(&entry).unwrap(),
    )
    .unwrap();
    let faults = "procscan-skip-uninspectable,fsat-sync-error";
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_FAULT", faults)]);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(
        ferric::target::entry(&home, &id).unwrap().pending.is_some(),
        "a trim record was cleared without syncing a surviving directory: {}",
        prune_out(&lab)
    );
    // Without the fault, recovery syncs it and clears the record.
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[("FERRIC_TEST_FAULT", "procscan-skip-uninspectable")],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(
        ferric::target::entry(&home, &id).unwrap().pending.is_none(),
        "recovery kept a record it could finish: {}",
        prune_out(&lab)
    );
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
#[ignore = "requires removal"]
fn a_failed_process_list_counts_as_in_use() {
    // The process list fails the way libproc reports it: 0, with errno set
    // (injected; on Linux, an empty list). That proves nothing about who
    // uses the target, so the prune skips it.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let faults = "procscan-skip-uninspectable,proc-listallpids-error";
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[("FERRIC_TEST_FAULT", faults)],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(
        t.join("debug").is_dir(),
        "a prune deleted without a process list: {}",
        prune_out(&lab)
    );
    assert!(
        prune_out(&lab).contains("can't be scanned"),
        "{}",
        prune_out(&lab)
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

/// The aside copy of w0's target, while a prune holds it aside.
fn aside_copy(lab: &Lab) -> PathBuf {
    if let Some(ferric::target::Pending::Claiming { claims, .. }) = pending_of(lab, &lab.target(0))
    {
        return claims[0].claimed.clone();
    }
    fs::read_dir(&lab.worktrees[0])
        .unwrap()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .find(|p| p.to_string_lossy().contains("ferric-removing"))
        .expect("the aside copy")
}

#[test]
#[ignore = "requires removal"]
fn a_checkout_that_appears_in_the_copy_after_the_locks_is_kept() {
    // The plan's deep walk found no `.git`. After the locks are released,
    // before the delete, a nested checkout appears in the aside copy (a
    // `git worktree add` into T in the gap). The copy must stay, recorded
    // as a conflict, never deleted.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let pauses = lab.sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.unlocked:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[("FERRIC_TEST_PAUSE", &spec)],
    );
    assert!(reached(&pauses, "prune.unlocked"));
    let aside = aside_copy(&lab);
    fs::create_dir_all(aside.join("debug/nested/.git")).unwrap();
    go(&pauses, "prune.unlocked");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(
        aside.join("debug/nested/.git").is_dir(),
        "a copy that held a checkout was deleted: {}",
        prune_out(&lab)
    );
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert_eq!(entry.state, "conflict", "{}", prune_out(&lab));
    let Some(ferric::target::Pending::Claiming { claims, .. }) = &entry.pending else {
        panic!("expected Claiming: {:?}", entry.pending);
    };
    assert_eq!(claims[0].claimed, aside);
    assert_ne!(claims[0].aside, claims[0].claimed);
    let mut again = prune_cli_to(&lab, "conflict-again.json", "surplus", &["--apply"], &[]);
    assert_eq!(again.wait(), Some(0), "{}", again.stderr());
    let report = fs::read_to_string(lab.sb.root.join("conflict-again.json")).unwrap();
    let (a, c) = (claims[0].aside.display(), claims[0].claimed.display());
    assert!(report.contains(&format!("{a} -> {c}")), "{report}");
    assert_eq!(pending_of(&lab, &t), entry.pending, "{report}");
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

#[test]
#[ignore = "requires removal"]
fn a_failed_conflict_write_is_retried() {
    // The aside copy is in use (source appeared in it) and T exists again,
    // so the copy is a conflict. Its first two registry writes fail
    // (injected): the retries must still record it.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let pauses = lab.sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.renamed:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            (
                "FERRIC_TEST_FAULT",
                "procscan-skip-uninspectable,conflict-write-fails#2",
            ),
        ],
    );
    assert!(reached(&pauses, "prune.renamed"));
    let aside = aside_copy(&lab);
    fs::create_dir_all(aside.join(".git")).unwrap();
    fs::create_dir_all(&t).unwrap();
    go(&pauses, "prune.renamed");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert_eq!(entry.state, "conflict", "{}", prune_out(&lab));
    assert!(aside.join(".git").is_dir());
}

#[test]
#[ignore = "requires removal"]
fn a_dangling_dsym_link_doesnt_stop_the_trim() {
    // cargo's `T/debug/w.dSYM` is a symlink into `deps`. Its target is gone
    // (an earlier pass trimmed it), so the link dangles. The process scan
    // can't resolve it, but a symlink is never an executable or a cwd:
    // the trim must go on.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    std::os::unix::fs::symlink("deps/w-0000.dSYM", t.join("debug/w.dSYM")).unwrap();
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[]);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(
        fs::symlink_metadata(t.join("debug/w.dSYM")).is_err(),
        "the dangling link stopped the trim: {}",
        prune_out(&lab)
    );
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

#[test]
#[ignore = "requires removal"]
fn an_occupied_aside_name_stops_the_delete() {
    // The aside name is taken already (a fixed name, injected; the real
    // names are random). The aside rename never replaces it: the delete
    // fails, and T stays.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let taken = lab.worktrees[0].join(".target.ferric-removing-fixed");
    fs::create_dir_all(&taken).unwrap();
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[(
            "FERRIC_TEST_FAULT",
            "procscan-skip-uninspectable,aside-fixed-name",
        )],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(t.join("debug").is_dir(), "{}", prune_out(&lab));
    assert!(taken.is_dir(), "the taken name was replaced");
    assert!(
        prune_out(&lab).contains("rename aside"),
        "{}",
        prune_out(&lab)
    );
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert_eq!(entry.state, "active");
}

#[test]
#[ignore = "requires removal"]
fn a_delete_undo_write_failure_reports_the_error_and_keeps_the_record() {
    for rename_back in [false, true] {
        let lab = lab(1);
        lab.build(0);
        let target = lab.target(0);
        let aside = lab.worktrees[0].join(".target.ferric-removing-fixed");
        let pauses = lab.sb.root.join("pauses-undo");
        fs::create_dir(&pauses).unwrap();
        let spec = format!("prune.renamed:{}", pauses.display());
        if !rename_back {
            fs::create_dir(&aside).unwrap();
        }
        let mut pruner = prune_cli(
            &lab,
            "surplus",
            &["--apply"],
            &[
                ("FERRIC_TEST_PAUSE", &spec),
                (
                    "FERRIC_TEST_FAULT",
                    "procscan-skip-uninspectable,aside-fixed-name,delete-undo-write-error",
                ),
            ],
        );
        if rename_back {
            assert!(reached(&pauses, "prune.renamed"));
            fs::write(aside.join("Cargo.toml"), b"").unwrap();
            go(&pauses, "prune.renamed");
        }
        assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
        let report = prune_out(&lab);
        assert!(report.contains("\"failed\""), "{report}");
        assert!(report.contains("injected write error"), "{report}");
        assert!(target.join("debug").is_dir(), "{report}");
        let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&target)).unwrap();
        assert_eq!(entry.state, "deleting", "{report}");
        assert!(entry.pending.is_some(), "{report}");
    }
}

#[test]
#[ignore = "requires removal"]
fn a_brief_hold_of_kaches_lock_doesnt_skip_the_prune() {
    // Kache's `target-use.lock` is held for a few milliseconds (a child that
    // a fork gave a copy of it, until it execs). That is no Kache build: the
    // prune must still run.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let hints = lab.hints(&[(&lab.worktrees[0], "surplus")]);
    let cfg = lab.cfg();
    let home = lab.sb.home();
    fs::create_dir_all(home.kache_store()).unwrap();
    let held = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(home.kache_store().join("target-use.lock"))
        .unwrap();
    held.lock().unwrap();
    let release = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(60));
        held.unlock().unwrap();
        drop(held);
    });
    let plan = lab.plan_for(&cfg, Some(&hints), &t);
    let outcome = prune::apply(&home, &cfg, Some(&hints), &plan, &idle);
    release.join().unwrap();
    assert!(matches!(outcome, Outcome::Done { .. }), "{outcome:?}");
    assert!(!t.exists());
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
#[ignore = "requires removal"]
fn the_sweep_deletes_only_whole_incremental_dirs() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    let cfg = sweep_cfg(&lab, 0, 20);
    let plan = sweep_plan(&lab, &cfg, &t);
    let outcome = sweep_apply(&lab, &cfg, &plan);
    assert!(outcome.freed() > 0, "{outcome:?}");
    assert!(
        !t.join("debug/incremental/w-1abc").exists(),
        "the crate dir stayed"
    );
    assert!(
        t.join("debug/deps/libw-1abc.rlib").is_file(),
        "deps/ was touched"
    );
    assert!(
        t.join("debug/incremental-old/keep").is_file(),
        "another dir was touched"
    );
    assert!(lab.worktrees[0].join("Cargo.toml").is_file());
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
#[ignore = "requires removal"]
fn the_sweep_leaves_a_candidate_with_a_running_executable() {
    use std::process::Stdio;

    let lab = lab(1);
    lab.build(0);
    let candidate = pass_target(&lab.target(0), &["debug"], 1).remove(0);
    // A copy of this test binary: a copy of a system binary may not run.
    let executable = candidate.join("holder");
    fs::copy(std::env::current_exe().unwrap(), &executable).unwrap();
    let ready = lab.sb.root.join("executable-ready");
    let mut command = lab.sb.command(&executable);
    command
        .args(["--exact", "running_executable_holder"])
        .env("FERRIC_TEST_RUNNING_READY", &ready)
        .stdin(Stdio::piped())
        .stdout(Stdio::null());
    let mut process = common::spawn_retrying_busy(&mut command);
    assert!(
        common::wait_until(Duration::from_secs(30), || ready.exists()),
        "the copy did not start"
    );
    let report = sweep_cli(&lab, &[]);
    let reason = format!("process {} runs {}", process.id(), executable.display());
    drop(process.stdin.take());
    assert!(process.wait().unwrap().success());
    assert!(report.contains(&reason), "{report}");
    assert!(executable.is_file(), "{report}");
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
#[ignore = "requires removal"]
fn the_background_sweep_never_deletes_a_whole_target() {
    let lab = lab(2);
    lab.build(0);
    lab.build(1);
    let whole = lab.target(0);
    let ids = ferric::target::ids(&whole).unwrap();
    let hints = lab.hints(&[(&lab.worktrees[0], "surplus"), (&lab.worktrees[1], "live")]);
    assert_eq!(
        lab.plan_for(&lab.cfg(), Some(&hints), &whole).action,
        Action::Delete
    );
    let candidate = pass_target(&lab.target(1), &["debug"], 1).remove(0);
    write_sweep_config(&lab, 0);
    let trace = lab.sb.root.join("trace");
    let out = lab
        .sb
        .command(common::FERRIC)
        .arg("prune-sweep")
        .env("FERRIC_PRUNE_SWEEP", "1")
        .env(ferric::sweep::WORKER_ENV, "1")
        .env(ferric::hints::FILE_ENV, write_hints(&lab, &hints))
        .env(
            "FERRIC_TEST_FAULT",
            "prune-any-os,procscan-skip-uninspectable",
        )
        .env("FERRIC_TEST_TRACE", &trace)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !candidate.exists(),
        "the sweep did not delete its candidate"
    );
    let trace = fs::read_to_string(trace).unwrap();
    assert_eq!(ferric::target::ids(&whole), Some(ids), "{trace}");
    assert!(!trace.contains("prune.aside-renamed"), "{trace}");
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

#[test]
#[ignore = "requires removal"]
fn a_build_starts_the_background_sweep_at_most_once_an_hour() {
    // w1's target is idle (the limit is 0 h); a build in w0 starts the
    // sweep, which sweeps every target ferric knows, w1's included.
    let lab = lab(2);
    lab.build(1);
    let t1 = lab.target(1);
    fill(&t1);
    write_sweep_config(&lab, 0);
    let mut envs: Vec<(&str, &str)> = vec![("FERRIC_PRUNE_SWEEP", "1")];
    // The sweep runs where `--apply` may: macOS (debug builds: any OS in
    // this test, as the other prune tests do).
    if cfg!(not(target_os = "macos")) {
        envs.push(("FERRIC_TEST_FAULT", "prune-any-os"));
    }
    let mut run = lab.build_in(&lab.worktrees[0], &envs);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    assert!(
        common::wait_until(Duration::from_secs(30), || events(
            &lab,
            "prune.incremental"
        ) >= 1),
        "the background sweep never acted on the idle target"
    );
    // macOS: the idle target's incremental dir is gone. (Elsewhere the
    // process scan can't prove a target unused, so every trim is skipped,
    // as the README's "Linux limit" says: the sweep still runs and logs.)
    if cfg!(target_os = "macos") {
        assert!(
            common::wait_until(Duration::from_secs(30), || !t1
                .join("debug/incremental/w-1abc")
                .exists()),
            "the background sweep never swept the idle target"
        );
    }
    assert!(
        t1.join("debug/deps/libw-1abc.rlib").is_file(),
        "deps/ was touched"
    );
    assert_eq!(events(&lab, "prune.sweep_started"), 1);
    // The worker exits by itself: its machine-wide lock is free again.
    let lock = lab.sb.home().root().join("prune-sweep.lock");
    assert!(
        common::wait_until(Duration::from_secs(20), || fs::OpenOptions::new()
            .write(true)
            .open(&lock)
            .is_ok_and(|f| f.try_lock().is_ok())),
        "the sweep worker never let its lock go"
    );
    // A second build within the hour starts no second sweep.
    let mut run = lab.build_in(&lab.worktrees[0], &envs);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        events(&lab, "prune.sweep_started"),
        1,
        "a second sweep started within the hour"
    );
}

// Bounded deletes (required after a
// 423 GiB delete broke macOS FSEvents): batches, a pause after each, and a
// cap per UTC day. Synthetic dirs only; the clock and the sleeps are the
// test's own, so no test waits for a real pause.

const DAY_MS: u64 = 86_400_000;

/// `t`'s incremental dir with six 64 KiB files (see [`fill`]).
fn fill_six(t: &Path) {
    fill(t);
    for n in 0..5 {
        fs::write(
            t.join(format!("debug/incremental/w-1abc/s-x/q-{n}.bin")),
            vec![9u8; 64 << 10],
        )
        .unwrap();
    }
}

/// The files left under `t`'s incremental dirs and their asides.
fn files_left(t: &Path) -> usize {
    fn walk(dir: &Path, n: &mut usize) {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let kind = entry.file_type().unwrap();
            if kind.is_dir() {
                walk(&entry.path(), n);
            } else {
                *n += 1;
            }
        }
    }
    let mut n = 0;
    for entry in fs::read_dir(t.join("debug")).unwrap().flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == "incremental" || name.starts_with(".incremental.ferric-trim-") {
            walk(&entry.path(), &mut n);
        }
    }
    n
}

/// Limits of about two of [`fill_six`]'s files per batch (each file is at
/// least 64 KiB allocated, and well under 75 KiB).
fn two_files() -> u64 {
    150_000
}

#[test]
#[ignore = "requires removal"]
fn the_sweep_deletes_in_batches_with_a_pause_after_each() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill_six(&t);
    let home = lab.sb.home();
    let id = lab.id(&t);
    let cfg = sweep_cfg(&lab, 0, 20);
    let plan = sweep_plan(&lab, &cfg, &t);
    let limits = ferric::pace::Limits {
        batch_bytes: two_files(),
        pause: Duration::from_secs(120),
        day_bytes: 1 << 40,
    };
    let clock = std::cell::Cell::new(1_000 * DAY_MS);
    let mut pauses = Vec::new();
    let mut lease_free = Vec::new();
    let outcome = {
        let mut pacer = ferric::pace::Pacer::with_clock(
            &home,
            limits,
            || clock.get(),
            |pause: Duration| {
                // No build waits for a pause: the target's lease is free.
                lease_free.push(
                    ferric::lease::try_exclusive_briefly(&home, &id)
                        .unwrap()
                        .inspect(|lease| lease.unlock().unwrap())
                        .is_some(),
                );
                pauses.push(pause);
                clock.set(clock.get() + u64::try_from(pause.as_millis()).unwrap());
            },
        );
        let outcome = prune::apply_paced(&home, &cfg, None, &plan, &idle, &mut pacer);
        pacer.finish();
        outcome
    };
    assert!(matches!(outcome, Outcome::Done { .. }), "{outcome:?}");
    assert_eq!(files_left(&t), 0);
    // Six files, two per batch: three batches, a pause between each two
    // (the pause after the last one comes at the start of the next run).
    assert_eq!(pauses, [Duration::from_secs(120); 2]);
    assert!(lease_free.iter().all(|free| *free), "{lease_free:?}");
    assert_eq!(events(&lab, "prune.batch"), 3);
    assert!(
        t.join("debug/deps/libw-1abc.rlib").is_file(),
        "deps/ was touched"
    );
}

#[test]
#[ignore = "requires removal"]
fn the_day_cap_stops_the_delete_and_recovery_leaves_the_rest_for_a_person() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill_six(&t);
    let home = lab.sb.home();
    let id = lab.id(&t);
    let cfg = sweep_cfg(&lab, 0, 20);
    let plan = sweep_plan(&lab, &cfg, &t);
    let limits = ferric::pace::Limits {
        batch_bytes: 1 << 30,
        pause: Duration::from_secs(120),
        day_bytes: two_files(),
    };
    let day = std::cell::Cell::new(1_000u64);
    let (d, h) = (&day, &home);
    let pacer =
        move || ferric::pace::Pacer::with_clock(h, limits, move || d.get() * DAY_MS + 1, |_| {});
    // Day 1: two files go, then the cap stops the delete between files.
    let outcome = prune::apply_paced(&home, &cfg, None, &plan, &idle, &mut pacer());
    assert!(matches!(outcome, Outcome::Deferred { .. }), "{outcome:?}");
    assert_eq!(files_left(&t), 4);
    let pending = ferric::target::entry(&home, &id).unwrap().pending;
    assert!(
        matches!(pending, Some(ferric::target::Pending::Sweeping { .. })),
        "{pending:?}"
    );
    // The same day: no more files go.
    let again =
        prune::finish_leftovers_paced(&home, &cfg, &Options::default(), &idle, &mut pacer());
    assert!(again.iter().all(|(_, o)| o.freed() == 0), "{again:?}");
    assert_eq!(files_left(&t), 4);
    // An unlimited prune leaves the sweep's leftover alone.
    let plain = prune::finish_leftovers(&home, &cfg, &Options::default(), &idle);
    assert!(
        matches!(&plain[..], [(_, Outcome::Skipped { .. })]),
        "{plain:?}"
    );
    assert_eq!(files_left(&t), 4);
    // Later days: recovery never removes a `sweeping` record's asides. The
    // data and the record stay, for a person.
    for _ in 0..3 {
        day.set(day.get() + 1);
        let done =
            prune::finish_leftovers_paced(&home, &cfg, &Options::default(), &idle, &mut pacer());
        assert!(
            matches!(&done[..], [(_, Outcome::Skipped { reason })] if reason.contains("recovery never removes")),
            "{done:?}"
        );
        assert_eq!(files_left(&t), 4);
    }
    let entry = ferric::target::entry(&home, &id).unwrap();
    assert!(
        matches!(
            entry.pending,
            Some(ferric::target::Pending::Sweeping { .. })
        ),
        "{:?}",
        entry.pending
    );
}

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
#[ignore = "requires removal"]
fn an_item_whose_age_cannot_be_read_is_never_aged_even_at_a_zero_cutoff() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let hints = lab.hints(&[(&lab.worktrees[0], "live")]);
    let mut cfg = lab.cfg();
    cfg.prune.incremental_days = 0;
    let inc = t.join("debug/incremental");
    let (old, deep, late) = (inc.join("w-old"), inc.join("w-deep"), inc.join("w-late"));
    for dir in [&old, &deep, &late] {
        fs::create_dir_all(dir.join("s")).unwrap();
        fs::write(dir.join("s/x"), b"x").unwrap();
    }
    // The age walk of `w-deep` fails (a tree deeper than the walk goes).
    let too_deep = |dir: &Path| {
        let mut path = dir.join("s");
        for level in 0..130 {
            path = path.join(format!("d{level}"));
        }
        fs::create_dir_all(path).unwrap();
    };
    too_deep(&deep);
    for dir in [&old, &deep, &late] {
        age(dir, 30);
    }
    let plan = lab.plan_for(&cfg, Some(&hints), &t);
    let paths: Vec<_> = plan.items.iter().map(|i| i.path.clone()).collect();
    assert!(paths.contains(&old), "{:?} {paths:?}", plan.action);
    assert!(
        !paths.contains(&deep),
        "an item whose age could not be read was planned as aged: {paths:?}"
    );
    // At apply (the recheck): an item that was planned, and whose age can't
    // be read any more, is not applied.
    assert!(paths.contains(&late), "{paths:?}");
    too_deep(&late);
    let outcome = prune::apply(&lab.sb.home(), &cfg, Some(&hints), &plan, &idle);
    assert!(
        late.join("s/x").is_file(),
        "{outcome:?}: an item whose age could not be read was trimmed"
    );
    assert!(deep.join("s/x").is_file());
    assert!(!old.exists(), "{outcome:?}: the aged item was kept");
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
#[ignore = "requires removal"]
fn a_change_under_an_aged_item_after_the_locks_keeps_it() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let item = t.join("debug/incremental/w-old");
    fs::create_dir_all(item.join("s")).unwrap();
    fs::write(item.join("s/x"), b"x").unwrap();
    age(&item, 30);
    age(&t.join("debug/incremental"), 30);
    let pauses = lab.sb.root.join("pauses-aged");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.locked:{}", pauses.display());
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(
        reached(&pauses, "prune.locked"),
        "the pruner never took its locks"
    );
    // After the deep check before the locks, a file appears deep in the item:
    // the item's own time (the shallow check under the locks) is unchanged.
    let own_before = fs::symlink_metadata(&item).unwrap().modified().unwrap();
    fs::write(item.join("s/new-session"), b"y").unwrap();
    assert_eq!(
        fs::symlink_metadata(&item).unwrap().modified().unwrap(),
        own_before
    );
    go(&pauses, "prune.locked");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(
        item.join("s/new-session").is_file(),
        "an item that was used after the locks was trimmed: {}",
        prune_out(&lab)
    );
}

#[test]
#[ignore = "requires removal"]
fn an_item_whose_walk_saw_another_entry_is_not_selected() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let item = t.join("debug/incremental/w-old");
    fs::create_dir_all(item.join("s")).unwrap();
    fs::write(item.join("s/x"), b"x").unwrap();
    age(&item, 30);
    age(&t.join("debug/incremental"), 30);
    // The age walk reports another entry's identity than the item's own.
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[(
            "FERRIC_TEST_FAULT",
            "procscan-skip-uninspectable,newest-ids-swap",
        )],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(
        item.join("s/x").is_file(),
        "the item was trimmed on another entry's age: {}",
        prune_out(&lab)
    );
}

#[test]
#[ignore = "requires removal"]
fn an_item_whose_deep_walk_at_apply_saw_another_entry_is_kept() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let item = t.join("debug/incremental/w-old");
    fs::create_dir_all(item.join("s")).unwrap();
    fs::write(item.join("s/x"), b"x").unwrap();
    age(&item, 30);
    age(&t.join("debug/incremental"), 30);
    // The plan selects it; the apply's own deep walk reports another entry.
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[(
            "FERRIC_TEST_FAULT",
            "procscan-skip-uninspectable,newest-ids-swap-apply",
        )],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(
        item.join("s/x").is_file(),
        "the item was trimmed on a walk of another entry: {}",
        prune_out(&lab)
    );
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
#[ignore = "requires removal"]
fn a_marker_added_after_applys_first_scan_leaves_the_sweep() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    write_sweep_config(&lab, 0);
    let pauses = lab.sb.root.join("pauses-deep");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.deep-check:{}", pauses.display());
    let mut cmd = lab.sb.command(common::FERRIC);
    cmd.args(["prune", "--incremental", "--apply", "--json"])
        .env("FERRIC_TEST_PAUSE", &spec)
        .env(
            "FERRIC_TEST_FAULT",
            if cfg!(target_os = "macos") {
                "procscan-skip-uninspectable".to_owned()
            } else {
                "procscan-skip-uninspectable,prune-any-os".to_owned()
            },
        )
        .stdout(fs::File::create(lab.sb.root.join("deep-out.json")).unwrap());
    let mut pruner = Supervised::spawn(cmd);
    assert!(
        reached(&pauses, "prune.deep-check"),
        "the apply never got that far"
    );
    // After the early marker check and the process scan: a marker appears
    // inside the candidate.
    let nested = t.join("debug/incremental/w-1abc/s-x");
    fs::write(nested.join(ferric::target::MARKER), b"{}").unwrap();
    go(&pauses, "prune.deep-check");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(nested.join(ferric::target::MARKER).is_file());
    assert!(
        nested.join("dep-graph.bin").is_file(),
        "the candidate was trimmed"
    );
    let report = fs::read_to_string(lab.sb.root.join("deep-out.json")).unwrap_or_default();
    assert!(report.contains("marker"), "{report}");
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

#[test]
#[ignore = "requires removal"]
fn a_non_dir_item_that_changes_after_the_locked_walks_first_read_is_kept() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let item = t.join("debug/incremental/aged-file.bin");
    fs::write(&item, vec![1u8; 1000]).unwrap();
    age(&item, 30);
    age(&t.join("debug/incremental"), 30);
    let pauses = lab.sb.root.join("pauses-root");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.locked-root-recheck:{}", pauses.display());
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(
        reached(&pauses, "prune.locked-root-recheck"),
        "the apply never got that far"
    );
    // A rewrite with another length in the same allocation, the time put back.
    let before = fs::metadata(&item).unwrap().modified().unwrap();
    fs::write(&item, vec![7u8; 1001]).unwrap();
    fs::File::open(&item).unwrap().set_modified(before).unwrap();
    go(&pauses, "prune.locked-root-recheck");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert!(
        item.is_file(),
        "a file that changed was trimmed: {}",
        prune_out(&lab)
    );
}

/// Two sweep candidates; the second is swapped for another dir at the pause.
fn two_candidates(lab: &Lab, t: &Path) -> (PathBuf, PathBuf) {
    fill(t);
    fs::remove_dir_all(t.join("debug/incremental/w-1abc")).unwrap();
    let (a, b) = (
        t.join("debug/incremental/w-a"),
        t.join("debug/incremental/w-b"),
    );
    for dir in [&a, &b] {
        fs::create_dir_all(dir.join("s")).unwrap();
        fs::write(dir.join("s/f"), vec![1u8; 4096]).unwrap();
    }
    write_sweep_config(lab, 0);
    (a, b)
}

fn sweep_with_pause(lab: &Lab, point: &str, swap: &dyn Fn()) -> String {
    let pauses = lab.sb.root.join(format!("pauses-{point}"));
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("{point}:{}", pauses.display());
    let out = lab.sb.root.join(format!("{point}-out.json"));
    let mut cmd = lab.sb.command(common::FERRIC);
    cmd.args(["prune", "--incremental", "--apply", "--json"])
        .env("FERRIC_TEST_PAUSE", &spec)
        .env(
            "FERRIC_TEST_FAULT",
            if cfg!(target_os = "macos") {
                "procscan-skip-uninspectable".to_owned()
            } else {
                "procscan-skip-uninspectable,prune-any-os".to_owned()
            },
        )
        .stdout(fs::File::create(&out).unwrap());
    let mut pruner = Supervised::spawn(cmd);
    assert!(reached(&pauses, point), "the apply never got to {point}");
    swap();
    go(&pauses, point);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    fs::read_to_string(out).unwrap_or_default()
}

fn assert_whole_sweep_left(lab: &Lab, t: &Path, a: &Path, report: &str) {
    // The untouched candidate stays too: nothing was renamed or recorded.
    assert!(a.join("s/f").is_file(), "w-a was trimmed: {report}");
    let asides = fs::read_dir(t.join("debug/incremental"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains("ferric-trim"))
        .count();
    assert_eq!(asides, 0, "an aside was made: {report}");
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(t)).unwrap();
    assert!(entry.pending.is_none(), "{:?}", entry.pending);
}

#[test]
#[ignore = "requires removal"]
fn a_candidate_swapped_before_the_identity_check_leaves_the_whole_sweep() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let (a, b) = two_candidates(&lab, &t);
    let report = sweep_with_pause(&lab, "prune.deep-check", &|| {
        // After the cheap checks under the locks, before T2's identity check.
        fs::rename(&b, b.with_file_name("w-b-aside")).unwrap();
        fs::create_dir_all(b.join("s")).unwrap();
        fs::write(b.join("s/f"), b"new").unwrap();
    });
    assert_whole_sweep_left(&lab, &t, &a, &report);
    assert!(report.contains("left alone"), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn the_work_limit_under_the_locks_is_for_the_whole_target_not_per_item() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    fs::remove_dir_all(t.join("debug/incremental/w-1abc")).unwrap();
    let (a, b) = (
        t.join("debug/incremental/w-a"),
        t.join("debug/incremental/w-b"),
    );
    // Each candidate: 1 dir + 6 files = 7 entries to read, once.
    for dir in [&a, &b] {
        fs::create_dir_all(dir.join("s")).unwrap();
        for n in 0..6 {
            fs::write(dir.join(format!("s/f{n}")), b"x").unwrap();
        }
    }
    write_sweep_config(&lab, 0);
    let run = |limit: &str| {
        let out = lab.sb.root.join(format!("limit-{limit}.json"));
        let mut cmd = lab.sb.command(common::FERRIC);
        cmd.args(["prune", "--incremental", "--apply", "--json"])
            .env("FERRIC_TEST_WORK_LIMIT", limit)
            .env(
                "FERRIC_TEST_FAULT",
                if cfg!(target_os = "macos") {
                    "procscan-skip-uninspectable".to_owned()
                } else {
                    "procscan-skip-uninspectable,prune-any-os".to_owned()
                },
            )
            .stdout(fs::File::create(&out).unwrap());
        let mut run = Supervised::spawn(cmd);
        assert_eq!(run.wait(), Some(0), "{}", run.stderr());
        fs::read_to_string(out).unwrap_or_default()
    };
    // 10 entries: each candidate alone is under it, both together are over.
    let report = run("10");
    assert!(
        a.join("s/f0").is_file() && b.join("s/f0").is_file(),
        "{report}"
    );
    assert!(report.contains("skipped"), "{report}");
    // A limit that covers both: the sweep runs.
    let report = run("1000");
    assert!(
        !a.join("s/f0").exists() && !b.join("s/f0").exists(),
        "{report}"
    );
}

#[test]
#[ignore = "requires removal"]
fn a_candidate_swapped_before_the_locks_leaves_the_whole_sweep() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let (a, b) = two_candidates(&lab, &t);
    // Between the plan and the apply's first (pre-lock) selection check.
    let report = sweep_with_pause(&lab, "prune.planned", &|| {
        fs::rename(&b, b.with_file_name("w-b-aside")).unwrap();
        fs::create_dir_all(b.join("s")).unwrap();
        fs::write(b.join("s/f"), b"new").unwrap();
    });
    assert_whole_sweep_left(&lab, &t, &a, &report);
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

fn sweep_cli(lab: &Lab, envs: &[(&str, &str)]) -> String {
    sweep_cli_within(lab, envs, common::DEADLINE)
}

/// [`sweep_cli`], stopped by the supervisor only after `deadline`.
fn sweep_cli_within(lab: &Lab, envs: &[(&str, &str)], deadline: Duration) -> String {
    write_sweep_config(lab, 0);
    let out = lab.sb.root.join("pass-out.json");
    let mut cmd = lab.sb.command(common::FERRIC);
    cmd.args(["prune", "--incremental", "--apply", "--json"]);
    let mut faults = "procscan-skip-uninspectable".to_owned();
    for (k, v) in envs {
        if *k == "FERRIC_TEST_FAULT" {
            faults.push(',');
            faults.push_str(v);
        } else {
            cmd.env(k, v);
        }
    }
    if cfg!(not(target_os = "macos")) {
        faults.push_str(",prune-any-os");
    }
    cmd.env("FERRIC_TEST_FAULT", faults)
        .stdout(fs::File::create(&out).unwrap());
    let mut run = Supervised::spawn(cmd).with_deadline(deadline);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    fs::read_to_string(out).unwrap_or_default()
}

#[test]
#[ignore = "requires removal"]
fn the_pass_selects_what_the_planner_selected_over_several_parents() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug", "release"], 3);
    let report = sweep_cli(&lab, &[]);
    for dir in &all {
        assert!(!dir.exists(), "{} was not swept: {report}", dir.display());
    }
    assert!(t.join("debug/deps/libw-1abc.rlib").is_file());
}

#[test]
#[ignore = "requires removal"]
fn the_pass_keeps_one_descriptor_per_parent_not_one_per_candidate() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let _ = pass_target(&t, &["debug", "release"], 4);
    let _ = sweep_cli(&lab, &[("FERRIC_TEST_FAULT", "report-open-parents")]);
    let text = fs::read_to_string(lab.sb.home().events_path()).unwrap();
    let line = text
        .lines()
        .find(|l| l.contains("\"kind\":\"prune.pass\""))
        .unwrap_or_else(|| panic!("no pass event: {text}"));
    let event: serde_json::Value = serde_json::from_str(line).unwrap();
    // 8 candidates, 2 parent dirs: 2 descriptors kept open.
    assert_eq!(event["open_parents"], 2, "{line}");
}

#[test]
#[ignore = "requires removal"]
fn a_target_with_more_parent_dirs_than_the_cap_waits_for_the_next_pass() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug", "release"], 2);
    // A cap of 1 parent: two dirs hold candidates.
    let report = sweep_cli(&lab, &[("FERRIC_TEST_PARENT_CAP", "1")]);
    for dir in &all {
        assert!(dir.join("s/f").is_file(), "{}: {report}", dir.display());
    }
    assert!(report.contains("one descriptor each"), "{report}");
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert!(entry.pending.is_none(), "{:?}", entry.pending);
}

#[test]
#[ignore = "requires removal"]
fn an_ancestor_that_changes_between_two_items_is_listed_again() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    let pauses = lab.sb.root.join("pauses-item");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.pass-item:{}", pauses.display());
    write_sweep_config(&lab, 0);
    let out = lab.sb.root.join("item-out.json");
    let mut cmd = lab.sb.command(common::FERRIC);
    cmd.args(["prune", "--incremental", "--apply", "--json"])
        .env("FERRIC_TEST_PAUSE", &spec)
        .env(
            "FERRIC_TEST_FAULT",
            if cfg!(target_os = "macos") {
                "procscan-skip-uninspectable".to_owned()
            } else {
                "procscan-skip-uninspectable,prune-any-os".to_owned()
            },
        )
        .stdout(fs::File::create(&out).unwrap());
    let mut pruner = Supervised::spawn(cmd);
    assert!(
        reached(&pauses, "prune.pass-item"),
        "the pass never got that far"
    );
    // After the first item was verified (its ancestors listed clean): a marker
    // appears in an ancestor. The dir keeps its identity; its time changes.
    fs::write(t.join("debug").join(ferric::target::MARKER), b"{}").unwrap();
    go(&pauses, "prune.pass-item");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = fs::read_to_string(out).unwrap_or_default();
    for dir in &all {
        assert!(dir.join("s/f").is_file(), "{}: {report}", dir.display());
    }
    assert!(report.contains("marker"), "{report}");
}

/// The sweep was left whole: every candidate stays, no aside, no record.
fn assert_sweep_left_whole(lab: &Lab, t: &Path, all: &[PathBuf], report: &str) {
    for dir in all {
        assert!(dir.join("s/f").is_file(), "{}: {report}", dir.display());
    }
    let asides = fs::read_dir(t.join("debug/incremental"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains("ferric-trim"))
        .count();
    assert_eq!(asides, 0, "an aside was made: {report}");
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(t)).unwrap();
    assert!(entry.pending.is_none(), "{:?}", entry.pending);
}

#[test]
#[ignore = "requires removal"]
fn a_target_root_replaced_after_the_seal_check_leaves_the_whole_target() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    write_sweep_config(&lab, 0);
    let aside = t.with_file_name("target-root-aside-seal");
    // After the plan's sealed root identity was checked (and the lock-tree and
    // process scans ran), before the pass opens the root: the root is
    // replaced and the candidates' parent is moved into the new root (it keeps
    // its identity). The pass must not bind to the replacement.
    let report = sweep_with_pause(&lab, "prune.deep-check", &|| {
        fs::rename(&t, &aside).unwrap();
        fs::create_dir_all(t.join("debug")).unwrap();
        fs::rename(aside.join("debug/incremental"), t.join("debug/incremental")).unwrap();
    });
    assert_sweep_left_whole(&lab, &t, &all, &report);
    assert!(report.contains("sealed"), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn a_target_root_replaced_after_the_lock_recheck_leaves_the_whole_target() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    write_sweep_config(&lab, 0);
    let aside = t.with_file_name("target-root-aside-recheck");
    // After the check that no lock appeared, before the record: the root
    // changes.
    let report = sweep_with_pause(&lab, "prune.locks-rechecked", &|| {
        fs::rename(&t, &aside).unwrap();
        fs::create_dir_all(t.join("debug")).unwrap();
        fs::rename(aside.join("debug/incremental"), t.join("debug/incremental")).unwrap();
    });
    assert_sweep_left_whole(&lab, &t, &all, &report);
    assert!(report.contains("left alone"), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn an_entry_swapped_at_its_name_right_before_the_rename_is_never_moved() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    write_sweep_config(&lab, 0);
    // After the record, before the renames: the first candidate's name now
    // holds another dir (the planned one is put aside by the test).
    let first = all[0].clone();
    let report = sweep_with_pause(&lab, "prune.trim-renaming", &|| {
        fs::rename(&first, first.with_file_name("w-0abc-planned")).unwrap();
        fs::create_dir_all(first.join("s")).unwrap();
        fs::write(first.join("s/f"), b"foreign").unwrap();
    });
    // The foreign dir stays at its name, and nothing was put aside for it.
    assert_eq!(
        fs::read(first.join("s/f")).unwrap(),
        b"foreign",
        "the foreign entry was moved: {report}"
    );
    let asides: Vec<_> = fs::read_dir(t.join("debug/incremental"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains("ferric-trim"))
        .map(|e| e.file_name())
        .collect();
    assert!(
        !asides
            .iter()
            .any(|n| n.to_string_lossy().contains("w-0abc.")
                || n.to_string_lossy().starts_with(".w-0abc.ferric-trim")),
        "an aside was made for the swapped name: {asides:?} {report}"
    );
    // The failure is reported with the item and the identity mismatch, and the
    // record still lists the item, so a later pass or a person finds it.
    // On the apply outcome of the target (not on the plan part of the report).
    let json: serde_json::Value = serde_json::from_str(&report).expect("the JSON report");
    let outcome = json["results"][0]["outcome"].to_string();
    assert!(
        outcome.contains("isn't the planned entry at the rename"),
        "{outcome}"
    );
    assert!(outcome.contains("w-0abc"), "{outcome}");
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    match entry.pending {
        Some(ferric::target::Pending::Sweeping { items, .. }) => {
            assert!(
                items.iter().any(|(from, _)| from == &first),
                "the record lost the swapped item: {items:?}"
            );
        }
        other => panic!("no sweeping record kept: {other:?}"),
    }
}

#[test]
#[ignore = "requires removal"]
fn a_target_swapped_right_before_the_whole_target_rename_is_never_moved() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let pauses = lab.sb.root.join("pauses-delete-recorded");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.delete-recorded:{}", pauses.display());
    let trace = lab.sb.root.join("trace-delete-recorded");
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_TRACE", trace.to_str().unwrap()),
        ],
    );
    assert!(reached(&pauses, "prune.delete-recorded"));
    // After the delete record, before the rename: T is another dir.
    let planned = t.with_file_name("target-planned");
    fs::rename(&t, &planned).unwrap();
    fs::create_dir_all(t.join("debug")).unwrap();
    fs::write(t.join("debug/foreign"), b"foreign").unwrap();
    go(&pauses, "prune.delete-recorded");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert_eq!(
        fs::read(t.join("debug/foreign")).unwrap(),
        b"foreign",
        "the foreign target was moved: {report}"
    );
    // The rename never ran (a rename and a rename back would leave the same
    // final state): the trace has no aside-renamed marker.
    // The trace must exist and hold a marker that has to be there (the record
    // write), so a missing trace cannot pass for "no rename".
    let steps = fs::read_to_string(&trace).expect("the trace file");
    assert!(steps.contains("registry.file-synced"), "{steps}");
    assert!(!steps.contains("prune.aside-renamed"), "{steps}");
    // A good undo is a clean skip, with the identity-mismatch reason: on the
    // outcome of THIS target in the apply report (not anywhere in the report).
    let json: serde_json::Value = serde_json::from_str(&report).expect("the JSON report");
    let here = t.display().to_string();
    let result = json["results"]
        .as_array()
        .expect("results")
        .iter()
        .find(|r| r["target"].as_str() == Some(here.as_str()))
        .unwrap_or_else(|| panic!("no result for {here}: {report}"));
    assert_eq!(result["outcome"]["result"], "skipped", "{result}");
    assert!(
        result["outcome"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("isn't the planned directory at the rename")),
        "{result}"
    );
    let asides = fs::read_dir(&lab.worktrees[0])
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains("ferric-removing"))
        .count();
    assert_eq!(asides, 0, "an aside was made: {report}");
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert_eq!(entry.state, "active", "{report}");
    assert!(entry.pending.is_none(), "{:?}", entry.pending);
}

#[test]
#[ignore = "requires removal"]
fn an_undo_that_fails_before_the_replacement_is_reported_as_failed_and_keeps_the_record() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let pauses = lab.sb.root.join("pauses-delete-undo");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.delete-recorded:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            (
                "FERRIC_TEST_FAULT",
                "procscan-skip-uninspectable,delete-undo-write-error",
            ),
        ],
    );
    assert!(reached(&pauses, "prune.delete-recorded"));
    // After the delete record, before the rename: T is another dir, and the
    // write that would undo the record fails.
    let planned = t.with_file_name("target-planned-undo");
    fs::rename(&t, &planned).unwrap();
    fs::create_dir_all(t.join("debug")).unwrap();
    fs::write(t.join("debug/foreign"), b"foreign").unwrap();
    go(&pauses, "prune.delete-recorded");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    // The outcome is a failure with the cause, never a clean "skipped": the
    // deleting record is still on disk, and a person is told.
    assert!(report.contains("\"failed\""), "{report}");
    assert!(report.contains("not durable"), "{report}");
    assert!(report.contains("injected write error"), "{report}");
    assert!(!report.contains("\"skipped\""), "{report}");
    assert_eq!(fs::read(t.join("debug/foreign")).unwrap(), b"foreign");
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert_eq!(entry.state, "deleting", "{report}");
    assert!(entry.pending.is_some(), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn an_undo_that_is_replaced_but_not_durable_is_reported_as_not_durable() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let pauses = lab.sb.root.join("pauses-delete-undo-sync");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.delete-recorded:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            (
                "FERRIC_TEST_FAULT",
                "procscan-skip-uninspectable,delete-undo-sync-error",
            ),
        ],
    );
    assert!(reached(&pauses, "prune.delete-recorded"));
    // After the delete record, before the rename: T is another dir. The undo
    // replaces the registry record, and the directory sync after the
    // replacement fails.
    let planned = t.with_file_name("target-planned-undo-sync");
    fs::rename(&t, &planned).unwrap();
    fs::create_dir_all(t.join("debug")).unwrap();
    fs::write(t.join("debug/foreign"), b"foreign").unwrap();
    go(&pauses, "prune.delete-recorded");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    // A failure whose text says that the undo is not durable and that the
    // record on disk may be either one; the target was not moved.
    assert!(report.contains("\"failed\""), "{report}");
    assert!(report.contains("not durable"), "{report}");
    assert!(report.contains("injected directory sync error"), "{report}");
    assert!(!report.contains("\"skipped\""), "{report}");
    assert_eq!(fs::read(t.join("debug/foreign")).unwrap(), b"foreign");
    // The replacement did reach the registry: the visible record is active.
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert_eq!(entry.state, "active", "{report}");
    assert!(entry.pending.is_none(), "{:?}", entry.pending);
}

/// The names of the renamed copies in `dir` (a trim's asides).
fn trim_asides(dir: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = fs::read_dir(dir)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains(".ferric-trim-"))
        .map(|e| e.path())
        .collect();
    found.sort();
    found
}

#[test]
#[ignore = "requires removal"]
fn a_marker_written_between_the_record_and_the_rename_rolls_the_sweep_back() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    write_sweep_config(&lab, 0);
    // After the record, before the renames: a marker appears inside a
    // candidate. The rename carries it into the copy, where the verify finds it.
    let first = all[0].clone();
    let report = sweep_with_pause(&lab, "prune.trim-renaming", &|| {
        fs::write(first.join("s").join(ferric::target::MARKER), b"{}").unwrap();
    });
    assert_sweep_left_whole(&lab, &t, &all, &report);
    assert!(report.contains("put back"), "{report}");
    assert!(report.contains("marker"), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn a_marker_written_into_a_renamed_copy_is_found_and_the_sweep_goes_back() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    write_sweep_config(&lab, 0);
    let incremental = t.join("debug/incremental");
    let report = sweep_with_pause(&lab, "prune.trim-renamed", &|| {
        for aside in trim_asides(&incremental) {
            fs::write(aside.join("s").join(ferric::target::MARKER), b"{}").unwrap();
        }
    });
    assert_sweep_left_whole(&lab, &t, &all, &report);
    assert!(report.contains("put back"), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn a_foreign_entry_moved_by_a_swap_is_put_back_and_never_deleted() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    write_sweep_config(&lab, 0);
    // Between the identity check and the rename call: the planned entry is
    // put aside by the test and a foreign dir takes its name; the rename then
    // moves the foreign dir. The verify sees another entry in the copy.
    let first = all[0].clone();
    let planned = first.with_file_name("w-0abc-planned");
    let report = sweep_with_pause(&lab, "prune.trim-renaming-item", &|| {
        fs::rename(&first, &planned).unwrap();
        fs::create_dir_all(first.join("s")).unwrap();
        fs::write(first.join("s/f"), b"foreign").unwrap();
    });
    assert_eq!(fs::read(first.join("s/f")).unwrap(), b"foreign", "{report}");
    assert!(planned.join("s/f").is_file(), "{report}");
    assert!(all[1].join("s/f").is_file(), "{report}");
    assert!(
        trim_asides(&t.join("debug/incremental")).is_empty(),
        "{report}"
    );
    assert!(report.contains("put back"), "{report}");
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert!(entry.pending.is_none(), "{:?}", entry.pending);
}

#[test]
#[ignore = "requires removal"]
fn a_foreign_file_moved_by_a_swap_in_an_ordinary_trim_is_put_back_and_never_deleted() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    // An aged `.dsym.tar` file: it has no marker walk, so only the identity
    // check of the renamed copy can tell that a foreign file was moved.
    let tar = t.join("debug/deps/old.dsym.tar");
    fs::write(&tar, vec![1u8; 4096]).unwrap();
    age(&tar, 40);
    let planned = tar.with_file_name("planned.dsym.tar-aside");
    let pauses = lab.sb.root.join("pauses-foreign-file");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.trim-renaming-item:{}", pauses.display());
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(reached(&pauses, "prune.trim-renaming-item"));
    // Between the identity check and the rename call: the planned file is put
    // aside and a foreign file takes its name.
    fs::rename(&tar, &planned).unwrap();
    fs::write(&tar, b"foreign").unwrap();
    go(&pauses, "prune.trim-renaming-item");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert_eq!(
        fs::read(&tar).unwrap(),
        b"foreign",
        "the foreign file was deleted: {report}"
    );
    assert!(planned.is_file(), "{report}");
    assert!(report.contains("put back"), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn a_held_record_that_cannot_be_written_never_lets_recovery_delete_the_copy() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    // An ordinary trim (an aged entry): its record is `trimming`, which a
    // later recovery trusts. A marker in the renamed copy fails the verify,
    // the old name is taken so the copy can't go back, and the held record
    // can't be written.
    let old = t.join("debug/incremental/w-old");
    fs::create_dir_all(old.join("s")).unwrap();
    fs::write(old.join("s/f"), b"data").unwrap();
    age(&old, 30);
    let pauses = lab.sb.root.join("pauses-held-write");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.trim-renamed:{}", pauses.display());
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            (
                "FERRIC_TEST_FAULT",
                "procscan-skip-uninspectable,record-w3-before",
            ),
        ],
    );
    assert!(reached(&pauses, "prune.trim-renamed"));
    let incremental = t.join("debug/incremental");
    for aside in trim_asides(&incremental) {
        fs::write(aside.join("s").join(ferric::target::MARKER), b"{}").unwrap();
    }
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("new"), b"x").unwrap();
    go(&pauses, "prune.trim-renamed");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(
        report.contains("no held record could be written"),
        "{report}"
    );
    assert!(
        report.contains("recovery never removes a sweeping record"),
        "{report}"
    );
    // The record on disk is the one written before the renames (a `sweeping`
    // record that recovery never removes): a later pass (recovery runs first)
    // must leave the copy where it is.
    let mut again = prune_cli(&lab, "live", &["--apply"], &[]);
    assert_eq!(again.wait(), Some(0), "{}", again.stderr());
    let asides = trim_asides(&incremental);
    assert_eq!(asides.len(), 1, "{asides:?} {report}");
    assert!(
        asides[0].join("s/f").is_file(),
        "the copy was deleted: {report}"
    );
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert!(
        matches!(
            entry.pending,
            Some(ferric::target::Pending::Sweeping { .. })
        ),
        "{:?}",
        entry.pending
    );
}

/// An ordinary trim of one aged entry where the finishable record is promoted
/// after the verify: that write fails at its directory sync AFTER the record
/// rename (`record-w2-after`), and the old name of the copy is taken, so
/// the copy cannot go back. Returns the report.
fn promotion_sync_failure(lab: &Lab, held_fault: &str) -> (PathBuf, String) {
    let t = lab.target(0);
    let old = t.join("debug/incremental/w-old");
    fs::create_dir_all(old.join("s")).unwrap();
    fs::write(old.join("s/f"), b"data").unwrap();
    age(&old, 30);
    let pauses = lab.sb.root.join("pauses-promotion-sync");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.trim-renamed:{}", pauses.display());
    let faults = format!("procscan-skip-uninspectable,record-w2-after,{held_fault}");
    let mut pruner = prune_cli(
        lab,
        "live",
        &["--apply"],
        &[("FERRIC_TEST_PAUSE", &spec), ("FERRIC_TEST_FAULT", &faults)],
    );
    assert!(reached(&pauses, "prune.trim-renamed"));
    // The old name is taken: the copy can't go back.
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("new"), b"x").unwrap();
    go(&pauses, "prune.trim-renamed");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    (t.join("debug/incremental"), prune_out(lab))
}

#[test]
#[ignore = "requires removal"]
fn a_promotion_that_fails_after_its_rename_still_ends_with_a_durable_hold() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    // The first write of the held record fails, the second works: the hold is
    // durable before the copy is reported as held.
    let (incremental, report) = promotion_sync_failure(&lab, "record-w3-before#1");
    assert!(report.contains("listed in a held record"), "{report}");
    assert!(!report.contains("NO durable hold"), "{report}");
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert!(
        matches!(
            &entry.pending,
            Some(ferric::target::Pending::Sweeping { held: Some(_), .. })
        ),
        "{:?}",
        entry.pending
    );
    // A later pass (recovery runs first) leaves the copy where it is.
    let mut again = prune_cli(&lab, "live", &["--apply"], &[]);
    assert_eq!(again.wait(), Some(0), "{}", again.stderr());
    let asides = trim_asides(&incremental);
    assert_eq!(asides.len(), 1, "{asides:?} {report}");
    assert!(
        asides[0].join("s/f").is_file(),
        "the copy was deleted: {report}"
    );
}

#[test]
#[ignore = "requires removal"]
fn a_promotion_that_fails_after_its_rename_and_no_hold_can_be_written_says_so() {
    let lab = lab(1);
    lab.build(0);
    let (_incremental, report) = promotion_sync_failure(&lab, "record-w3-before");
    // The true state is reported: no durable hold is claimed.
    assert!(report.contains("NO durable hold"), "{report}");
    assert!(
        !report.contains("stay aside under a held record"),
        "{report}"
    );
}

#[test]
#[ignore = "requires removal"]
fn a_failed_identity_read_right_after_a_rename_rolls_the_sweep_back() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    let report = sweep_cli(&lab, &[("FERRIC_TEST_FAULT", "seen-identity-read-error")]);
    // The copies could not be proven to be what was planned: the pass fails
    // closed, and (not having a seen identity) the copies stay held.
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert!(
        report.contains("could not be read right after the rename"),
        "{report}"
    );
    assert!(entry.pending.is_some(), "{report}");
    for dir in &all {
        // Either back at its name or aside: never deleted.
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        let at_name = dir.join("s/f").is_file();
        let aside = trim_asides(&t.join("debug/incremental")).iter().any(|a| {
            a.file_name().unwrap().to_string_lossy().contains(&name) && a.join("s/f").is_file()
        });
        assert!(at_name || aside, "{} was deleted: {report}", dir.display());
    }
}

#[test]
#[ignore = "requires removal"]
fn the_finishable_record_names_only_the_copies_that_were_moved() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    // Two aged items. After the record and before the renames, the entry of
    // `w-a` is swapped, so the pass skips that item (it is never renamed).
    // The finishable record, written after the verify, must name only `w-b`.
    let (a, b) = (
        t.join("debug/incremental/w-a"),
        t.join("debug/incremental/w-b"),
    );
    for dir in [&a, &b] {
        fs::create_dir_all(dir.join("s")).unwrap();
        fs::write(dir.join("s/f"), b"data").unwrap();
        age(dir, 30);
    }
    let pauses = lab.sb.root.join("pauses-promoted-names");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!(
        "prune.trim-renaming:{p},prune.trim-promoted:{p}",
        p = pauses.display()
    );
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(reached(&pauses, "prune.trim-renaming"));
    fs::rename(&a, a.with_file_name("w-a-planned")).unwrap();
    fs::create_dir_all(a.join("s")).unwrap();
    fs::write(a.join("s/f"), b"foreign").unwrap();
    go(&pauses, "prune.trim-renaming");
    assert!(reached(&pauses, "prune.trim-promoted"));
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    match &entry.pending {
        Some(ferric::target::Pending::Trimming { items, .. }) => {
            assert_eq!(items.len(), 1, "{items:?}");
            assert_eq!(items[0].0, b, "the record names a copy that was not moved");
        }
        other => panic!("no finishable record after the verify: {other:?}"),
    }
    go(&pauses, "prune.trim-promoted");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert_eq!(fs::read(a.join("s/f")).unwrap(), b"foreign");
}

/// The pending record of the target's registry entry.
fn pending_of(lab: &Lab, t: &Path) -> Option<ferric::target::Pending> {
    ferric::target::entry(&lab.sb.home(), &lab.id(t))
        .unwrap()
        .pending
}

/// An ordinary trim of one aged entry (`w-old`) with `faults` (record write
/// faults of the model, `record-w<n>-before` and `-after`). With a `pause`
/// point, `hook(incremental, old)` runs there. Returns the incremental dir,
/// the item's path and the report.
fn trim_with_faults(
    lab: &Lab,
    faults: &str,
    pause: Option<&str>,
    hook: &dyn Fn(&Path, &Path),
) -> (PathBuf, PathBuf, String) {
    let t = lab.target(0);
    let old = t.join("debug/incremental/w-old");
    fs::create_dir_all(old.join("s")).unwrap();
    fs::write(old.join("s/f"), b"data").unwrap();
    age(&old, 30);
    let incremental = t.join("debug/incremental");
    let faults = format!("procscan-skip-uninspectable,{faults}");
    let mut envs: Vec<(&str, String)> = vec![("FERRIC_TEST_FAULT", faults)];
    let pauses = lab.sb.root.join("pauses-trim-faults");
    if let Some(point) = pause {
        fs::create_dir_all(&pauses).unwrap();
        envs.push(("FERRIC_TEST_PAUSE", format!("{point}:{}", pauses.display())));
    }
    let refs: Vec<(&str, &str)> = envs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let mut pruner = prune_cli(lab, "live", &["--apply"], &refs);
    if let Some(point) = pause {
        assert!(reached(&pauses, point));
        hook(&incremental, &old);
        go(&pauses, point);
    }
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    (incremental, old, prune_out(lab))
}

/// A marker in every renamed copy: the verify fails.
fn marker_in_copies(incremental: &Path, _old: &Path) {
    for aside in trim_asides(incremental) {
        fs::write(aside.join("s").join(ferric::target::MARKER), b"{}").unwrap();
    }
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
#[ignore = "requires removal"]
fn w1_fails_before_the_registry_rename_and_the_old_record_stays() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let (_inc, old, report) = trim_with_faults(&lab, "record-w1-before", None, &|_, _| {});
    assert!(report.contains("nothing was moved"), "{report}");
    assert!(report.contains("old record is intact"), "{report}");
    assert!(old.join("s/f").is_file(), "{report}");
    assert!(pending_of(&lab, &t).is_none());
}

#[test]
#[ignore = "requires removal"]
fn w1_fails_after_the_registry_rename_and_the_active_record_is_restored() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let (_inc, old, report) = trim_with_faults(&lab, "record-w1-after", None, &|_, _| {});
    assert!(report.contains("had landed"), "{report}");
    assert!(report.contains("cleared again"), "{report}");
    assert!(!report.contains("may remain"), "{report}");
    assert!(old.join("s/f").is_file(), "{report}");
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert!(entry.pending.is_none(), "{:?}", entry.pending);
    assert_eq!(entry.state, "active", "{report}");
}

#[test]
#[ignore = "requires removal"]
fn w1_fails_after_the_registry_rename_and_the_restore_fails_too_so_the_outcome_says_how_to_clear_it()
 {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let (_inc, old, report) =
        trim_with_faults(&lab, "record-w1-after,record-w4-before", None, &|_, _| {});
    assert!(report.contains("sweeping record may remain"), "{report}");
    assert!(report.contains("ferric targets forget"), "{report}");
    assert!(report.contains("nothing was moved"), "{report}");
    assert!(old.join("s/f").is_file(), "{report}");
    // The sweeping record is what the registry holds (read back).
    assert!(
        matches!(
            pending_of(&lab, &t),
            Some(ferric::target::Pending::Sweeping { held: Some(_), .. })
        ),
        "{report}"
    );
}

#[test]
#[ignore = "requires removal"]
fn w2_fails_before_the_registry_rename_and_every_copy_goes_back() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let (incremental, old, report) = trim_with_faults(&lab, "record-w2-before", None, &|_, _| {});
    assert!(report.contains("can't be written"), "{report}");
    assert!(report.contains("put back"), "{report}");
    assert!(old.join("s/f").is_file(), "{report}");
    assert!(trim_asides(&incremental).is_empty(), "{report}");
    assert!(pending_of(&lab, &t).is_none(), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn w3_fails_after_the_registry_rename_and_the_outcome_names_the_record_that_was_read_back() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    // A marker in the copy fails the verify; the old name is taken, so the copy
    // can't go back; the held record lands but its directory sync fails.
    let (incremental, old, report) = trim_with_faults(
        &lab,
        "record-w3-after",
        Some("prune.trim-renamed"),
        &|inc, old| {
            marker_in_copies(inc, old);
            fs::create_dir_all(old).unwrap();
            fs::write(old.join("new"), b"x").unwrap();
        },
    );
    assert!(
        report.contains("held record that is on disk, but its directory sync failed"),
        "{report}"
    );
    assert!(!report.contains("NO durable hold"), "{report}");
    // The registry holds the held record (read back), with the per-copy cause.
    match pending_of(&lab, &t) {
        Some(ferric::target::Pending::Sweeping {
            held: Some(why),
            items,
            ..
        }) => {
            assert_eq!(items.len(), 1);
            assert!(why.contains("per copy"), "{why}");
            assert!(why.contains("its old name is taken"), "{why}");
        }
        other => panic!("no held record: {other:?} {report}"),
    }
    assert_eq!(trim_asides(&incremental).len(), 1, "{report}");
    assert!(old.join("new").is_file());
}

#[test]
#[ignore = "requires removal"]
fn w4_fails_before_the_registry_rename_and_the_record_stays_with_a_way_to_clear_it() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    // The verify fails (a marker), every copy goes back, and clearing the
    // record fails before its rename.
    let (_inc, old, report) = trim_with_faults(
        &lab,
        "record-w4-before",
        Some("prune.trim-renamed"),
        &marker_in_copies,
    );
    assert!(report.contains("could not be cleared"), "{report}");
    assert!(report.contains("names asides that are gone"), "{report}");
    assert!(report.contains("ferric targets forget"), "{report}");
    assert!(old.join("s/f").is_file(), "{report}");
    assert!(
        matches!(
            pending_of(&lab, &t),
            Some(ferric::target::Pending::Sweeping { .. })
        ),
        "{report}"
    );
}

#[test]
#[ignore = "requires removal"]
fn w4_fails_after_the_registry_rename_and_the_clear_is_visible_but_not_durable() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let (_inc, old, report) = trim_with_faults(
        &lab,
        "record-w4-after",
        Some("prune.trim-renamed"),
        &marker_in_copies,
    );
    assert!(
        report.contains("was cleared, but its directory sync failed"),
        "{report}"
    );
    assert!(report.contains("may come back"), "{report}");
    assert!(old.join("s/f").is_file(), "{report}");
    assert!(pending_of(&lab, &t).is_none(), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn the_held_reason_names_the_cause_of_each_copy() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let (a, b) = (
        t.join("debug/incremental/w-a"),
        t.join("debug/incremental/w-b"),
    );
    for dir in [&a, &b] {
        fs::create_dir_all(dir.join("s")).unwrap();
        fs::write(dir.join("s/f"), b"data").unwrap();
        age(dir, 30);
    }
    let incremental = t.join("debug/incremental");
    let pauses = lab.sb.root.join("pauses-two-causes");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.trim-renamed:{}", pauses.display());
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(reached(&pauses, "prune.trim-renamed"));
    // One marker fails the verify. Copy A: its old name is taken. Copy B: its
    // aside is swapped for another entry.
    let asides = trim_asides(&incremental);
    assert_eq!(asides.len(), 2, "{asides:?}");
    for aside in &asides {
        let name = aside.file_name().unwrap().to_string_lossy().into_owned();
        if name.contains("w-a") {
            fs::write(aside.join("s").join(ferric::target::MARKER), b"{}").unwrap();
            fs::create_dir_all(&a).unwrap();
        } else {
            fs::rename(aside, incremental.join("w-b-planned-copy")).unwrap();
            fs::create_dir_all(aside.join("s")).unwrap();
            fs::write(aside.join("s/f"), b"foreign").unwrap();
        }
    }
    go(&pauses, "prune.trim-renamed");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    match pending_of(&lab, &t) {
        Some(ferric::target::Pending::Sweeping {
            held: Some(why),
            items,
            ..
        }) => {
            assert_eq!(items.len(), 2, "{items:?}");
            assert!(why.contains("its old name is taken"), "{why}");
            assert!(
                why.contains("no longer the entry that was seen right after its rename"),
                "{why}"
            );
        }
        other => panic!("no held record: {other:?} {}", prune_out(&lab)),
    }
}

#[test]
#[ignore = "requires removal"]
fn a_parent_sync_failure_lists_only_the_copy_whose_parent_failed() {
    // Two copies, two parents (debug and release): the first restored parent's
    // sync fails (one time), the second must still be synced and not listed.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug", "release"], 1);
    write_sweep_config(&lab, 0);
    let out = lab.sb.root.join("parent-sync.json");
    let pauses = lab.sb.root.join("pauses-parent-sync");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.trim-renamed:{}", pauses.display());
    let trace = lab.sb.root.join("trace-parent-sync");
    let mut cmd = lab.sb.command(common::FERRIC);
    cmd.args(["prune", "--incremental", "--apply", "--json"])
        .env("FERRIC_TEST_PAUSE", &spec)
        .env("FERRIC_TEST_TRACE", &trace)
        .env(
            "FERRIC_TEST_FAULT",
            if cfg!(target_os = "macos") {
                "procscan-skip-uninspectable,rollback-sync-error#1".to_owned()
            } else {
                "procscan-skip-uninspectable,prune-any-os,rollback-sync-error#1".to_owned()
            },
        )
        .stdout(fs::File::create(&out).unwrap());
    let mut pruner = Supervised::spawn(cmd);
    assert!(reached(&pauses, "prune.trim-renamed"));
    for dir in ["debug", "release"] {
        for aside in trim_asides(&t.join(dir).join("incremental")) {
            fs::write(aside.join("s").join(ferric::target::MARKER), b"{}").unwrap();
        }
    }
    go(&pauses, "prune.trim-renamed");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = fs::read_to_string(out).unwrap_or_default();
    // EVERY restored parent was tried, also after the first one failed.
    let steps = fs::read_to_string(&trace).expect("the trace file");
    assert_eq!(steps.matches("prune.rollback-sync:").count(), 2, "{steps}");
    let first_parent = steps
        .lines()
        .find_map(|l| l.split("prune.rollback-sync:").nth(1))
        .map(|p| p.trim().to_owned())
        .expect("a first sync attempt");
    // The text counts the listed copy, whether it stayed aside or went back
    // without a durable sync.
    assert!(
        report.contains("1 renamed copies are listed in a held record"),
        "{report}"
    );
    // Both copies are back at their names.
    for dir in &all {
        assert!(dir.join("s/f").is_file(), "{}: {report}", dir.display());
    }
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    match entry.pending {
        Some(ferric::target::Pending::Sweeping { items, held, .. }) => {
            assert_eq!(
                items.len(),
                1,
                "only the copy whose parent failed: {items:?}"
            );
            // It is the copy in the parent whose sync failed (the first one
            // that was tried).
            let parent = items[0].0.parent().unwrap().display().to_string();
            assert_eq!(parent, first_parent, "{items:?} {steps}");
            assert!(held.is_some());
        }
        other => panic!("no held record: {other:?}"),
    }
}

#[test]
#[ignore = "requires removal"]
fn an_ordinary_trims_record_cannot_be_finished_by_recovery_until_the_verify_passed() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let old = t.join("debug/incremental/w-old");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("x"), "x").unwrap();
    age(&old, 30);
    let pauses = lab.sb.root.join("pauses-record-kind");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.trim-renamed:{}", pauses.display());
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(reached(&pauses, "prune.trim-renamed"));
    // The copy is renamed and not verified yet (a crash here would leave this
    // record): it is one that recovery never removes.
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    match &entry.pending {
        Some(ferric::target::Pending::Sweeping { held, .. }) => {
            assert!(held.is_some(), "no held reason before the verify");
        }
        other => panic!("a record that recovery would finish: {other:?}"),
    }
    go(&pauses, "prune.trim-renamed");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    // Verified and deleted: the record is gone.
    assert!(!old.exists(), "{}", prune_out(&lab));
    let after = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert!(after.pending.is_none(), "{:?}", after.pending);
}

#[test]
#[ignore = "requires removal"]
fn a_copy_whose_old_name_is_taken_stays_held_and_the_others_go_back() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    write_sweep_config(&lab, 0);
    let incremental = t.join("debug/incremental");
    let (first, second) = (all[0].clone(), all[1].clone());
    let report = sweep_with_pause(&lab, "prune.trim-renamed", &|| {
        let asides = trim_asides(&incremental);
        // A marker in the copy of the first candidate fails the verify, and a
        // new dir takes the first candidate's old name: that copy can't go back.
        let held = asides
            .iter()
            .find(|a| a.file_name().unwrap().to_string_lossy().contains("w-0abc"))
            .unwrap();
        fs::write(held.join("s").join(ferric::target::MARKER), b"{}").unwrap();
        fs::create_dir_all(&first).unwrap();
        fs::write(first.join("new"), b"x").unwrap();
    });
    // The second copy went back; the first stays aside under a held record.
    assert!(second.join("s/f").is_file(), "{report}");
    assert!(first.join("new").is_file(), "{report}");
    let asides = trim_asides(&incremental);
    assert_eq!(asides.len(), 1, "{asides:?} {report}");
    assert!(asides[0].join("s/f").is_file(), "{report}");
    assert!(report.contains("held record"), "{report}");
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    match entry.pending {
        Some(ferric::target::Pending::Sweeping { items, held, .. }) => {
            assert_eq!(items.len(), 1, "{items:?}");
            assert!(held.is_some(), "no held reason");
        }
        other => panic!("no held sweeping record: {other:?}"),
    }
}

#[test]
#[ignore = "requires removal"]
fn a_rename_whose_sync_failed_is_put_back_with_the_others() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    write_sweep_config(&lab, 0);
    let incremental = t.join("debug/incremental");
    // The first rename's sync fails (the copy counts as moved), and a marker
    // in the copies fails the verify: both copies go back.
    let out = lab.sb.root.join("sync-fail.json");
    let pauses = lab.sb.root.join("pauses-sync-fail");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.trim-renamed:{}", pauses.display());
    let mut cmd = lab.sb.command(common::FERRIC);
    cmd.args(["prune", "--incremental", "--apply", "--json"])
        .env("FERRIC_TEST_PAUSE", &spec)
        .env(
            "FERRIC_TEST_FAULT",
            if cfg!(target_os = "macos") {
                "procscan-skip-uninspectable,trim-rename-sync-error#1".to_owned()
            } else {
                "procscan-skip-uninspectable,prune-any-os,trim-rename-sync-error#1".to_owned()
            },
        )
        .stdout(fs::File::create(&out).unwrap());
    let mut pruner = Supervised::spawn(cmd);
    assert!(reached(&pauses, "prune.trim-renamed"));
    let _ = &incremental;
    go(&pauses, "prune.trim-renamed");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = fs::read_to_string(out).unwrap_or_default();
    // A rename that is not durable: nothing is deleted, all copies go back.
    assert_sweep_left_whole(&lab, &t, &all, &report);
    assert!(report.contains("durable"), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn a_verify_that_runs_out_of_budget_rolls_the_sweep_back() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    // Many entries in each copy: the walk of a copy costs more than the room
    // that the lock checks leave.
    for dir in &all {
        for n in 0..30 {
            fs::write(dir.join(format!("s/pad{n}")), b"x").unwrap();
        }
    }
    // The smallest work limit at which the pass gets as far as the renames
    // is too small for the verify of the copies after them: it must roll back.
    let trace = lab.sb.root.join("trace-budget");
    let mut found = None;
    for limit in 4..=400u64 {
        let _ = fs::remove_file(&trace);
        let report = sweep_cli(
            &lab,
            &[
                ("FERRIC_TEST_WORK_LIMIT", &limit.to_string()),
                ("FERRIC_TEST_TRACE", trace.to_str().unwrap()),
            ],
        );
        let steps = fs::read_to_string(&trace).unwrap_or_default();
        if steps.contains("prune.trim-renamed") {
            found = Some((limit, report, steps));
            break;
        }
    }
    let (limit, report, steps) = found.expect("a limit at which the renames start");
    assert!(
        !steps.contains("prune.trim-verified"),
        "limit {limit}: {steps}"
    );
    // The marker walks of the renamed copies are what ran out (they run
    // before the ancestor re-list): they did not finish.
    assert!(
        !steps.contains("prune.verify-walked"),
        "the walk of the copies was not charged to the budget: limit {limit}: {steps}"
    );
    assert_sweep_left_whole(&lab, &t, &all, &report);
    assert!(report.contains("put back"), "limit {limit}: {report}");
}

#[test]
#[ignore = "requires removal"]
fn an_unchanged_tree_never_rolls_back_for_the_lock_checks() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    // A lock that the trim holds: the check after the renames looks it up.
    fs::write(t.join("debug/.cargo-lock"), []).unwrap();
    let _all = pass_target(&t, &["debug"], 2);
    let trace = lab.sb.root.join("trace-lock-budget");
    let mut renames = 0;
    // Every work limit at which the renames start: a roll back for the budget
    // may come from a walk, never from the lock checks (they were kept back).
    for limit in 4..=400u64 {
        let _ = fs::remove_file(&trace);
        let report = sweep_cli(
            &lab,
            &[
                ("FERRIC_TEST_WORK_LIMIT", &limit.to_string()),
                ("FERRIC_TEST_TRACE", trace.to_str().unwrap()),
            ],
        );
        let steps = fs::read_to_string(&trace).unwrap_or_default();
        if !steps.contains("prune.trim-renamed") {
            continue;
        }
        renames += 1;
        assert!(
            !report.contains("can't be checked after the renames"),
            "limit {limit}: {report}"
        );
        if steps.contains("prune.trim-verified") {
            break;
        }
    }
    assert!(renames > 1, "the limits at which the renames start");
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
#[ignore = "requires removal"]
fn a_marker_added_to_an_ancestor_after_its_listing_stops_the_sweep_at_the_end() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    write_sweep_config(&lab, 0);
    // After the last candidate walk, before the end of the pass: a ferric
    // target marker appears in an ancestor that was listed clean before.
    let report = sweep_with_pause(&lab, "prune.pass-done", &|| {
        fs::write(t.join("debug").join(ferric::target::MARKER), b"{}").unwrap();
    });
    assert_sweep_left_whole(&lab, &t, &all, &report);
    assert!(report.contains("marker"), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn a_marker_added_inside_a_candidate_after_its_walk_stops_the_sweep_at_the_end() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    write_sweep_config(&lab, 0);
    // After the last candidate walk: a marker appears inside the FIRST
    // candidate (its own walk was done earlier).
    let first = all[0].clone();
    let report = sweep_with_pause(&lab, "prune.pass-done", &|| {
        fs::write(first.join("s").join(ferric::target::MARKER), b"{}").unwrap();
    });
    assert_sweep_left_whole(&lab, &t, &all, &report);
    assert!(report.contains("marker"), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn a_marker_added_inside_an_aged_item_after_its_walk_stops_an_ordinary_trim() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let old = t.join("debug/incremental/w-old");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("x"), "x").unwrap();
    age(&old, 30);
    // A SECOND aged item, with no marker: an item-local veto would still trim
    // it. The late marker in the first item leaves the WHOLE target.
    let other = t.join("debug/incremental/w-other");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("y"), "y").unwrap();
    age(&other, 30);
    let pauses = lab.sb.root.join("pauses-ordinary-done");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.pass-done:{}", pauses.display());
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(reached(&pauses, "prune.pass-done"));
    // After the item's walk: a marker appears inside it.
    fs::write(old.join(ferric::target::MARKER), b"{}").unwrap();
    go(&pauses, "prune.pass-done");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(old.join("x").is_file(), "the item was trimmed: {report}");
    assert!(
        other.join("y").is_file(),
        "the other item was trimmed (an item-local veto): {report}"
    );
    let asides = fs::read_dir(t.join("debug/incremental"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains("ferric-trim"))
        .count();
    assert_eq!(asides, 0, "an aside was made: {report}");
    assert!(report.contains("marker"), "{report}");
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert!(entry.pending.is_none(), "{:?}", entry.pending);
}

#[test]
#[ignore = "requires removal"]
fn a_failed_final_lookup_of_a_candidate_leaves_the_whole_target() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    // The first lookup of a candidate at the end of the pass fails (and a
    // second lookup would find the planned dir): the failure must not be
    // lost. The whole target is left.
    let report = sweep_cli(&lab, &[("FERRIC_TEST_FAULT", "finish-lookup-error")]);
    assert_sweep_left_whole(&lab, &t, &all, &report);
}

#[test]
#[ignore = "requires removal"]
fn an_ancestor_marker_added_during_the_candidate_reads_stops_the_sweep() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    write_sweep_config(&lab, 0);
    // After the candidate re-reads, before the ancestors are read again: a
    // marker appears in an ancestor.
    let report = sweep_with_pause(&lab, "prune.finish-candidates", &|| {
        fs::write(t.join("debug").join(ferric::target::MARKER), b"{}").unwrap();
    });
    assert_sweep_left_whole(&lab, &t, &all, &report);
    assert!(report.contains("marker"), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn a_target_root_replaced_during_the_pass_leaves_the_whole_target() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    write_sweep_config(&lab, 0);
    let aside = t.with_file_name("target-root-aside");
    // After the candidate reads: the target root is replaced, the kept parent
    // is moved into the new root (same file system: it keeps its identity),
    // the old tree keeps a clean look-alike chain, and a marker is in the
    // live ancestor. The ancestor read must not read the old tree.
    let report = sweep_with_pause(&lab, "prune.finish-candidates", &|| {
        fs::rename(&t, &aside).unwrap();
        fs::create_dir_all(t.join("debug")).unwrap();
        fs::rename(aside.join("debug/incremental"), t.join("debug/incremental")).unwrap();
        fs::create_dir_all(aside.join("debug/incremental")).unwrap();
        fs::write(t.join("debug").join(ferric::target::MARKER), b"{}").unwrap();
    });
    for dir in &all {
        assert!(dir.join("s/f").is_file(), "{}: {report}", dir.display());
    }
    let asides = fs::read_dir(t.join("debug/incremental"))
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains("ferric-trim"))
        .count();
    assert_eq!(asides, 0, "an aside was made: {report}");
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert!(entry.pending.is_none(), "{:?}", entry.pending);
}

#[test]
#[ignore = "requires removal"]
fn a_parent_swapped_during_the_final_marker_reads_is_found_before_the_record() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    write_sweep_config(&lab, 0);
    // The pass is inside `finish`, after the final marker reads: the parent
    // dir is replaced by another one at the same path. The identity check of
    // the kept parents is the LAST step, so the whole target is left.
    let incremental = t.join("debug/incremental");
    let report = sweep_with_pause(&lab, "prune.finish-reads", &|| {
        fs::rename(&incremental, t.join("debug/incremental-aside")).unwrap();
        fs::create_dir_all(&incremental).unwrap();
    });
    let aside = t.join("debug/incremental-aside");
    for dir in &all {
        let name = dir.file_name().unwrap();
        assert!(aside.join(name).join("s/f").is_file(), "{name:?}: {report}");
    }
    let asides = fs::read_dir(&aside)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains("ferric-trim"))
        .count();
    assert_eq!(asides, 0, "{report}");
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert!(entry.pending.is_none(), "{:?}", entry.pending);
}

#[test]
#[ignore = "requires removal"]
fn an_ancestor_must_match_while_its_markers_are_read() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let all = pass_target(&target, &["debug"], 1);
    write_sweep_config(&lab, 0);
    let pauses = lab.sb.root.join("pauses-ancestor");
    fs::create_dir(&pauses).unwrap();
    let spec = format!(
        "prune.finish-candidates:{},prune.finish-reads:{}",
        pauses.display(),
        pauses.display()
    );
    let debug = target.join("debug");
    let original = target.join("debug-original");
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--incremental", "--apply"],
        &[("FERRIC_TEST_PAUSE", &spec)],
    );
    assert!(reached(&pauses, "prune.finish-candidates"));
    fs::rename(&debug, &original).unwrap();
    fs::create_dir(&debug).unwrap();
    fs::rename(original.join("incremental"), debug.join("incremental")).unwrap();
    go(&pauses, "prune.finish-candidates");
    assert!(common::wait_until(Duration::from_secs(10), || {
        pauses.join("prune.finish-reads.reached").exists() || pruner.exited().is_some()
    }));
    fs::rename(debug.join("incremental"), original.join("incremental")).unwrap();
    fs::rename(&debug, target.join("debug-replacement")).unwrap();
    fs::rename(&original, &debug).unwrap();
    go(&pauses, "prune.finish-reads");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert_sweep_left_whole(&lab, &target, &all, &report);
    assert!(
        report.contains("is not the dir that was checked"),
        "{report}"
    );
}

#[test]
#[ignore = "requires removal"]
fn an_aged_regular_file_is_still_trimmed_after_the_final_marker_read() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    // An aged `.dsym.tar` file (not a dir: it has no marker walk) and an aged
    // incremental entry: the ordinary trim takes both.
    let tar = t.join("debug/deps/old.dsym.tar");
    fs::write(&tar, vec![1u8; 4096]).unwrap();
    age(&tar, 40);
    let old = t.join("debug/incremental/w-old");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("x"), "x").unwrap();
    age(&old, 30);
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[]);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(!tar.exists(), "the aged file was not trimmed: {report}");
    assert!(!old.exists(), "the aged entry was not trimmed: {report}");
}

#[test]
#[ignore = "requires removal"]
fn a_parent_swapped_after_the_last_verdict_is_found_before_the_record() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    let pauses = lab.sb.root.join("pauses-done");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.pass-done:{}", pauses.display());
    write_sweep_config(&lab, 0);
    let out = lab.sb.root.join("done-out.json");
    let mut cmd = lab.sb.command(common::FERRIC);
    cmd.args(["prune", "--incremental", "--apply", "--json"])
        .env("FERRIC_TEST_PAUSE", &spec)
        .env(
            "FERRIC_TEST_FAULT",
            if cfg!(target_os = "macos") {
                "procscan-skip-uninspectable".to_owned()
            } else {
                "procscan-skip-uninspectable,prune-any-os".to_owned()
            },
        )
        .stdout(fs::File::create(&out).unwrap());
    let mut pruner = Supervised::spawn(cmd);
    assert!(
        reached(&pauses, "prune.pass-done"),
        "the pass never got that far"
    );
    // The parent dir is replaced by another one at the same path.
    let incremental = t.join("debug/incremental");
    fs::rename(&incremental, t.join("debug/incremental-aside")).unwrap();
    fs::create_dir_all(&incremental).unwrap();
    go(&pauses, "prune.pass-done");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = fs::read_to_string(out).unwrap_or_default();
    let aside = t.join("debug/incremental-aside");
    for dir in &all {
        let name = dir.file_name().unwrap();
        assert!(aside.join(name).join("s/f").is_file(), "{name:?}: {report}");
    }
    let asides = fs::read_dir(&aside)
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains("ferric-trim"))
        .count();
    assert_eq!(asides, 0, "{report}");
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert!(entry.pending.is_none(), "{:?}", entry.pending);
    assert!(
        report.contains("is not the dir that was checked"),
        "{report}"
    );
}

#[test]
#[ignore = "requires removal"]
fn an_aside_name_the_file_system_cannot_take_is_refused_before_the_record() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 1);
    let long = t.join(format!("debug/incremental/{}-abc123", "c".repeat(236)));
    fs::create_dir_all(long.join("s")).unwrap();
    fs::write(long.join("s/f"), vec![1u8; 4096]).unwrap();
    let report = sweep_cli(&lab, &[]);
    assert!(long.join("s/f").is_file(), "{report}");
    assert!(
        all[0].join("s/f").is_file(),
        "the whole sweep stays: {report}"
    );
    assert!(report.contains("aside name"), "{report}");
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert!(entry.pending.is_none(), "{:?}", entry.pending);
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
#[ignore = "requires removal"]
fn an_ordinary_trim_past_the_parent_cap_leaves_the_whole_target() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    // Two aged items in two parent dirs (an incremental entry and a dSYM
    // whose binary is gone), and a cap of one parent: the whole target waits.
    let old = t.join("debug/incremental/w-old");
    fs::create_dir_all(&old).unwrap();
    fs::write(old.join("x"), "x").unwrap();
    age(&old, 30);
    let dsym = t.join("debug/deps/gone.dSYM");
    fs::create_dir_all(&dsym).unwrap();
    fs::write(dsym.join("x"), "x").unwrap();
    age(&dsym, 30);
    let mut pruner = prune_cli(
        &lab,
        "live",
        &["--apply"],
        &[("FERRIC_TEST_PARENT_CAP", "1")],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert!(old.join("x").is_file(), "an item was trimmed: {report}");
    assert!(dsym.join("x").is_file(), "an item was trimmed: {report}");
    assert!(report.contains("one descriptor each"), "{report}");
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert!(entry.pending.is_none(), "{:?}", entry.pending);
}

#[test]
#[ignore = "requires removal"]
fn many_candidates_in_one_dir_fit_the_budget_when_each_dir_is_listed_once() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    // 700 candidates in one incremental dir. A name check that lists that dir
    // again for each candidate reads about 700 x 700 entries; one listing
    // per dir reads the dir once.
    let all = pass_target(&t, &["debug"], 700);
    // The supervisor's fixed wall-clock deadline (45 s) is too short for 700
    // candidates when the machine is heavily loaded (two timeouts on record:
    // the work itself is bounded by the work limit, not by the clock): this
    // one test gets a longer deadline. Its budget and its counts are as they
    // were.
    let report = sweep_cli_within(
        &lab,
        &[("FERRIC_TEST_WORK_LIMIT", "10000")],
        Duration::from_secs(180),
    );
    for dir in &all {
        assert!(!dir.exists(), "{} was not swept: {report}", dir.display());
    }
}

/// A whole-target delete (`surplus`) with a work limit: the trace of its steps.
fn delete_with_limit(lab: &Lab, limit: u64) -> (String, String) {
    let trace = lab.sb.root.join(format!("trace-{limit}"));
    let _ = fs::remove_file(&trace);
    let mut pruner = prune_cli(
        lab,
        "surplus",
        &["--apply"],
        &[
            ("FERRIC_TEST_WORK_LIMIT", &limit.to_string()),
            ("FERRIC_TEST_TRACE", trace.to_str().unwrap()),
        ],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    (
        prune_out(lab),
        fs::read_to_string(&trace).unwrap_or_default(),
    )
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
#[ignore = "requires removal"]
fn a_whole_target_delete_needs_room_for_all_the_lock_checks() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    // A lock that the delete holds: the checks after the scan look it up too.
    fs::write(t.join("debug/.cargo-lock"), []).unwrap();
    let old = ferric::target::ids(&t).unwrap();
    // The entries that one scan reads.
    let one = (1..1000u64)
        .find(|limit| prune::walk_cargo_lock_held(&t, *limit).is_ok())
        .expect("a limit that one scan fits in");
    // A limit for one scan, not for the checks after it (they share one
    // budget): the target is left before the rename.
    let (report, trace) = delete_with_limit(&lab, one);
    assert_eq!(ferric::target::ids(&t), Some(old), "T was moved: {report}");
    assert!(!trace.contains("prune.aside-renamed"), "{trace}");
    assert!(report.contains("for all the checks"), "{report}");
    // The first scan and every check after it, less one entry: the target is
    // left before the rename.
    let all = one + lock_checks_after_scan(&t, one);
    // With a held lock, the earlier formulas give other thresholds.
    assert_ne!(
        all,
        one * 2 + lock_scan_dirs(&t, 0).0,
        "one lock changes it"
    );
    assert_ne!(all, one * 3 + lock_scan_dirs(&t, 0).0 * 2);
    let (report, trace) = delete_with_limit(&lab, all - 1);
    assert_eq!(ferric::target::ids(&t), Some(old), "T was moved: {report}");
    assert!(!trace.contains("prune.aside-renamed"), "{trace}");
    assert!(report.contains("for all the checks"), "{report}");
    // Room for the scan and for every check after it: the delete goes on.
    let (report, _) = delete_with_limit(&lab, all);
    assert!(!t.exists(), "not deleted with room for both: {report}");
}

#[test]
#[ignore = "requires removal"]
fn the_sweep_checks_the_mount_table_for_each_candidate_before_renaming() {
    let lab = lab(1);
    lab.build(0);
    let candidates = pass_target(&lab.target(0), &["debug"], 2);
    let report = sweep_cli(
        &lab,
        &[("FERRIC_TEST_FAULT", "mount-list-error,mount-list-ok#2")],
    );
    assert!(candidates.iter().all(|path| path.is_dir()), "{report}");
    assert!(report.contains("mount list can't be read"), "{report}");
    assert!(report.contains("left alone:"), "{report}");
}

fn at_cargo_lock_pause(
    whole: bool,
    point: &str,
    check: impl FnOnce(&Lab, &Path, &Path, &mut Supervised),
) {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let candidate = pass_target(&target, &["debug"], 1).remove(0);
    write_sweep_config(&lab, 0);
    let lock = target.join("debug/.cargo-lock");
    fs::write(&lock, []).unwrap();
    let pauses = lab.sb.root.join("pauses");
    fs::create_dir(&pauses).unwrap();
    let spec = format!("{point}:{}", pauses.display());
    let trace = lab.sb.root.join("trace");
    let (state, args): (_, &[&str]) = if whole {
        ("surplus", &["--apply"])
    } else {
        ("live", &["--incremental", "--apply"])
    };
    let mut prune = prune_cli(
        &lab,
        state,
        args,
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_TRACE", trace.to_str().unwrap()),
        ],
    );
    assert!(reached(&pauses, point), "{point}: {}", prune_out(&lab));
    check(&lab, &lock, &pauses, &mut prune);
    let removed = if whole { &target } else { &candidate };
    assert!(!removed.exists(), "{}", prune_out(&lab));
}

fn assert_cargo_lock_is_held(whole: bool, point: &str) {
    at_cargo_lock_pause(whole, point, |lab, lock, pauses, prune| {
        let held = fs::File::open(lock).unwrap().try_lock();
        go(pauses, point);
        assert_eq!(prune.wait(), Some(0), "{}", prune.stderr());
        assert!(
            matches!(&held, Err(fs::TryLockError::WouldBlock)),
            "{held:?}"
        );
        if !whole {
            assert!(
                fs::File::open(lock).unwrap().try_lock().is_ok(),
                "{}",
                prune_out(lab)
            );
        }
    });
}

#[test]
#[ignore = "requires removal"]
fn the_trim_holds_cargo_locks_at_the_rename() {
    assert_cargo_lock_is_held(false, "prune.trim-renaming");
}

#[test]
#[ignore = "requires removal"]
fn the_whole_target_delete_holds_cargo_locks_at_the_rename() {
    assert_cargo_lock_is_held(true, "prune.delete-recorded");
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

fn assert_no_rename_under_late_cargo(whole: bool, point: &str, marker: &str) {
    use std::process::Stdio;

    at_cargo_lock_pause(whole, point, |lab, lock, pauses, prune| {
        let ready = lab.sb.root.join("cargo-ready");
        let mut cargo = lab
            .sb
            .command(std::env::current_exe().unwrap())
            .args(["--exact", "cargo_lock_holder"])
            .env("FERRIC_TEST_CARGO_LOCK_PATH", lock)
            .env("FERRIC_TEST_CARGO_LOCK_READY", &ready)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let ready_to_check = common::wait_until(Duration::from_secs(5), || {
            fs::metadata(&ready).is_ok_and(|meta| meta.len() > 0)
        });
        let state = fs::read_to_string(ready).unwrap_or_default();
        go(pauses, point);
        let status = prune.wait();
        drop(cargo.stdin.take());
        assert!(cargo.wait().unwrap().success());
        assert!(ready_to_check, "the cargo process did not try the lock");
        assert_eq!(status, Some(0), "{}", prune.stderr());
        let trace = fs::read_to_string(lab.sb.root.join("trace")).unwrap();
        assert!(state != "held" || !trace.contains(marker), "{trace}");
        assert_eq!(state, "busy");
    });
}

#[test]
#[ignore = "requires removal"]
fn the_trim_never_renames_under_a_late_cargo_holder() {
    assert_no_rename_under_late_cargo(false, "prune.pass-done", "prune.trim-renamed");
}

#[test]
#[ignore = "requires removal"]
fn the_whole_target_delete_never_renames_under_a_late_cargo_holder() {
    assert_no_rename_under_late_cargo(true, "prune.delete-recorded", "prune.aside-renamed");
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
#[ignore = "requires removal"]
fn a_listing_error_after_a_good_open_stops_the_lock_scan() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    // The dir opens, and its read fails: never "no lock here".
    let report = sweep_cli(&lab, &[("FERRIC_TEST_FAULT", "lock-scan-list-error")]);
    for dir in &all {
        assert!(dir.join("s/f").is_file(), "{}: {report}", dir.display());
    }
    assert!(report.contains(".cargo-lock can't be checked"), "{report}");
    assert!(report.contains("injected listing error"), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn a_read_error_in_a_dir_stops_the_lock_scan() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    // The dir opens, and its read fails after an entry (the branch of a real
    // `readdir` error, not an error from the scan's own callback): the scan
    // must not take it for the end of the dir.
    let report = sweep_cli(&lab, &[("FERRIC_TEST_FAULT", "lock-scan-readdir-error")]);
    for dir in &all {
        assert!(dir.join("s/f").is_file(), "{}: {report}", dir.display());
    }
    assert!(report.contains(".cargo-lock can't be checked"), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn a_directory_on_another_device_stops_the_lock_scan_of_a_trim() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    let report = sweep_cli(&lab, &[("FERRIC_TEST_FAULT", "lock-scan-other-device")]);
    for dir in &all {
        assert!(dir.join("s/f").is_file(), "{}: {report}", dir.display());
    }
    assert!(
        report.contains("a mount point is in the target"),
        "{report}"
    );
}

#[test]
#[ignore = "requires removal"]
fn a_directory_on_another_device_stops_the_lock_scan_of_a_delete() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let old = ferric::target::ids(&t).unwrap();
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[(
            "FERRIC_TEST_FAULT",
            "procscan-skip-uninspectable,lock-scan-other-device",
        )],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert_eq!(ferric::target::ids(&t), Some(old), "{report}");
    assert!(
        report.contains("a mount point is in the target"),
        "{report}"
    );
}

#[test]
#[ignore = "requires removal"]
fn a_directory_on_another_device_stops_the_lock_open_of_a_trim() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    let report = sweep_cli(&lab, &[("FERRIC_TEST_FAULT", "lock-open-other-device")]);
    for dir in &all {
        assert!(dir.join("s/f").is_file(), "{}: {report}", dir.display());
    }
    assert!(
        report.contains("a mount point is in the target"),
        "{report}"
    );
}

#[test]
#[ignore = "requires removal"]
fn a_directory_on_another_device_stops_the_lock_open_of_a_delete() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let old = ferric::target::ids(&t).unwrap();
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[(
            "FERRIC_TEST_FAULT",
            "procscan-skip-uninspectable,lock-open-other-device",
        )],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert_eq!(ferric::target::ids(&t), Some(old), "{report}");
    assert!(
        report.contains("a mount point is in the target"),
        "{report}"
    );
}

#[test]
#[ignore = "requires removal"]
fn a_directory_on_another_device_below_the_first_level_stops_the_lock_open_of_a_trim() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    let report = sweep_cli(
        &lab,
        &[("FERRIC_TEST_FAULT", "lock-open-other-device-late")],
    );
    for dir in &all {
        assert!(dir.join("s/f").is_file(), "{}: {report}", dir.display());
    }
    assert!(
        report.contains("a mount point is in the target"),
        "{report}"
    );
}

#[test]
#[ignore = "requires removal"]
fn a_directory_on_another_device_below_the_first_level_stops_the_lock_open_of_a_delete() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let old = ferric::target::ids(&t).unwrap();
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[(
            "FERRIC_TEST_FAULT",
            "procscan-skip-uninspectable,lock-open-other-device-late",
        )],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert_eq!(ferric::target::ids(&t), Some(old), "{report}");
    assert!(
        report.contains("a mount point is in the target"),
        "{report}"
    );
}

#[test]
#[ignore = "requires removal"]
fn a_lock_file_on_another_device_stops_the_lock_scan_of_a_trim() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fs::write(t.join("debug/.cargo-lock"), []).unwrap();
    let all = pass_target(&t, &["debug"], 2);
    let report = sweep_cli(&lab, &[("FERRIC_TEST_FAULT", "lock-file-other-device")]);
    for dir in &all {
        assert!(dir.join("s/f").is_file(), "{}: {report}", dir.display());
    }
    assert!(
        report.contains("a mount point is in the target"),
        "{report}"
    );
}

#[test]
#[ignore = "requires removal"]
fn a_lock_file_on_another_device_stops_the_lock_scan_of_a_delete() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fs::write(t.join("debug/.cargo-lock"), []).unwrap();
    let old = ferric::target::ids(&t).unwrap();
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[(
            "FERRIC_TEST_FAULT",
            "procscan-skip-uninspectable,lock-file-other-device",
        )],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert_eq!(ferric::target::ids(&t), Some(old), "{report}");
    assert!(
        report.contains("a mount point is in the target"),
        "{report}"
    );
}

#[test]
#[ignore = "requires removal"]
fn a_listed_lock_file_on_another_device_stops_the_lock_scan_of_a_trim() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fs::write(t.join("debug/.cargo-lock"), []).unwrap();
    let all = pass_target(&t, &["debug"], 2);
    let report = sweep_cli(
        &lab,
        &[("FERRIC_TEST_FAULT", "lock-listed-file-other-device")],
    );
    for dir in &all {
        assert!(dir.join("s/f").is_file(), "{}: {report}", dir.display());
    }
    assert!(
        report.contains("a mount point is in the target"),
        "{report}"
    );
}

#[test]
#[ignore = "requires removal"]
fn a_listed_lock_file_on_another_device_stops_the_lock_scan_of_a_delete() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fs::write(t.join("debug/.cargo-lock"), []).unwrap();
    let old = ferric::target::ids(&t).unwrap();
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[(
            "FERRIC_TEST_FAULT",
            "procscan-skip-uninspectable,lock-listed-file-other-device",
        )],
    );
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert_eq!(ferric::target::ids(&t), Some(old), "{report}");
    assert!(
        report.contains("a mount point is in the target"),
        "{report}"
    );
}

/// The directories that the lock scan looks at in `dir`, itself included
/// (the target root and three levels below it), and how many of them hold a
/// `.cargo-lock`.
fn lock_scan_dirs(dir: &Path, depth: u32) -> (u64, u64) {
    let mut count = (1, u64::from(dir.join(".cargo-lock").exists()));
    if depth < 3 {
        for entry in fs::read_dir(dir).unwrap().flatten() {
            if entry.file_type().unwrap().is_dir() {
                let (dirs, locks) = lock_scan_dirs(&entry.path(), depth + 1);
                count = (count.0 + dirs, count.1 + locks);
            }
        }
    }
    count
}

/// The entries that the checks after the first lock scan of a delete read:
/// the scan again and the held names before the record, then the scan of the
/// renamed copy, a look at each directory that had no lock, and the held
/// names.
fn lock_checks_after_scan(t: &Path, scan: u64) -> u64 {
    let (dirs, locks) = lock_scan_dirs(t, 0);
    scan + locks + scan + (dirs - locks) + locks
}

#[test]
#[ignore = "requires removal"]
fn the_second_lock_scan_of_a_delete_is_charged_to_the_same_budget() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let old = ferric::target::ids(&t).unwrap();
    let one = (1..1000u64)
        .find(|limit| prune::walk_cargo_lock_held(&t, *limit).is_ok())
        .expect("a limit that one scan fits in");
    // Exactly the first scan and every check after it fit: the pre-check
    // passes. Then ONE more entry appears in the renamed copy: the work
    // after the rename needs one more than the shared budget has left, so the
    // copy goes back. (A scan with a fresh budget would read it all and the
    // delete would go on.)
    let pauses = lab.sb.root.join("pauses-two-scans");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.renamed:{}", pauses.display());
    let limit = (one + lock_checks_after_scan(&t, one)).to_string();
    let mut pruner = prune_cli(
        &lab,
        "surplus",
        &["--apply"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_WORK_LIMIT", &limit),
        ],
    );
    assert!(reached(&pauses, "prune.renamed"));
    let aside = fs::read_dir(&lab.worktrees[0])
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with(".target.ferric-removing-"))
        })
        .expect("the renamed copy");
    fs::write(aside.join("one-more"), b"x").unwrap();
    go(&pauses, "prune.renamed");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let report = prune_out(&lab);
    assert_eq!(
        ferric::target::ids(&t),
        Some(old),
        "T was deleted: {report}"
    );
    assert!(t.join("one-more").is_file(), "{report}");
    let entry = ferric::target::entry(&lab.sb.home(), &lab.id(&t)).unwrap();
    assert_eq!(entry.state, "active", "{report}");
    assert!(entry.pending.is_none(), "{:?}", entry.pending);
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
#[ignore = "requires removal"]
fn an_allowlist_check_that_cannot_finish_says_so_and_not_that_the_plan_is_wrong() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 3);
    // A work limit below the entries that the name checks read: the plan is
    // right, the check can't finish. The reason says so.
    let report = sweep_cli(&lab, &[("FERRIC_TEST_WORK_LIMIT", "3")]);
    for dir in &all {
        assert!(dir.join("s/f").is_file(), "{}: {report}", dir.display());
    }
    assert!(report.contains("allowlist can't be checked"), "{report}");
    assert!(!report.contains("not an incremental plan"), "{report}");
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
#[ignore = "requires removal"]
fn a_full_day_stops_the_cli_apply() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    write_sweep_config(&lab, 0);
    let today = ferric::events::now_ms() / DAY_MS;
    fs::write(
        lab.sb.home().root().join("prune-sweep.day"),
        format!(
            "{{\"day\":{today},\"bytes\":{},\"last_batch_end_ms\":0}}",
            100u64 << 30
        ),
    )
    .unwrap();
    let mut run = prune_cli(&lab, "idle", &["--incremental", "--apply"], &[]);
    assert_eq!(run.wait(), Some(0), "{}", run.stderr());
    let report: serde_json::Value = serde_json::from_str(&prune_out(&lab)).unwrap();
    let result = report["results"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["target"] == t.to_str().unwrap())
        .unwrap();
    assert_eq!(result["outcome"]["result"], "skipped", "{result}");
    assert!(
        result["outcome"]["reason"]
            .as_str()
            .is_some_and(|r| r.contains("day's cap")),
        "{result}"
    );
    assert!(
        t.join("debug/incremental/w-1abc/s-x/dep-graph.bin")
            .is_file()
    );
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

// Incremental sweep, review round 1: the fixes' tests.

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
#[ignore = "requires removal"]
fn an_incremental_pass_never_finishes_an_ordinary_prunes_leftover() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let home = lab.sb.home();
    let id = lab.id(&t);
    // An ordinary trim's record of an aged entry, its aside still there.
    let inc = t.join("debug/incremental");
    let aside = inc.join(".w-old.ferric-trim-9-9");
    fs::create_dir_all(&aside).unwrap();
    fs::write(aside.join("keep"), b"keep").unwrap();
    let ids = ferric::target::ids(&aside);
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.pending = Some(ferric::target::Pending::Trimming {
        items: vec![(inc.join("w-old"), aside.clone())],
        ids: vec![ids],
    });
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    let limits = ferric::pace::Limits {
        batch_bytes: 1 << 30,
        pause: Duration::from_secs(120),
        day_bytes: 1 << 40,
    };
    let mut pacer = ferric::pace::Pacer::with_clock(&home, limits, ferric::events::now_ms, |_| {});
    let done = prune::finish_leftovers_paced(
        &home,
        &sweep_cfg(&lab, 4, 20),
        &Options::default(),
        &idle,
        &mut pacer,
    );
    assert!(
        matches!(&done[..], [(_, Outcome::Skipped { reason })] if reason.contains("ordinary")),
        "{done:?}"
    );
    assert!(
        aside.join("keep").is_file(),
        "the ordinary leftover was deleted"
    );
    // A paced record whose item isn't an incremental dir: left alone too.
    entry.pending = Some(ferric::target::Pending::Sweeping {
        items: vec![(t.join("debug/deps"), aside.clone())],
        ids: vec![ids],
        held: None,
        causes: Vec::new(),
    });
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    let done = prune::finish_leftovers_paced(
        &home,
        &sweep_cfg(&lab, 4, 20),
        &Options::default(),
        &idle,
        &mut pacer,
    );
    assert!(
        matches!(&done[..], [(_, Outcome::Skipped { .. })]),
        "{done:?}"
    );
    assert!(aside.join("keep").is_file());
}

#[test]
#[ignore = "requires removal"]
fn a_plan_changed_after_the_planner_made_it_is_never_applied() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    let home = lab.sb.home();
    let loose = sweep_cfg(&lab, 0, 20);
    let strict = sweep_cfg(&lab, 1000, 20);
    let good = sweep_plan(&lab, &loose, &t);
    assert_eq!(good.action, Action::Trim);
    let mut vetoed = sweep_plan(&lab, &strict, &t);
    assert!(matches!(vetoed.action, Action::Nothing { .. }));
    // The items of the loose plan, put into the strict (vetoed) plan.
    vetoed.items = good.items.clone();
    vetoed.action = Action::Trim;
    let limits = ferric::pace::Limits {
        batch_bytes: 1 << 40,
        pause: Duration::from_secs(120),
        day_bytes: 1 << 40,
    };
    let mut pacer = ferric::pace::Pacer::with_clock(&home, limits, || 1_000 * DAY_MS, |_| {});
    let outcome = prune::apply_paced(&home, &strict, None, &vetoed, &idle, &mut pacer);
    assert!(
        matches!(&outcome, Outcome::Skipped { reason } if reason.contains("changed after the planner")),
        "{outcome:?}"
    );
    // Fewer items than the planner chose: refused too.
    let mut fewer = good.clone();
    fewer.items.clear();
    let outcome = prune::apply_paced(&home, &loose, None, &fewer, &idle, &mut pacer);
    assert!(
        matches!(&outcome, Outcome::Skipped { reason } if reason.contains("changed after the planner")),
        "{outcome:?}"
    );
    assert!(
        t.join("debug/incremental/w-1abc/s-x/dep-graph.bin")
            .is_file(),
        "a changed plan deleted data"
    );
    // Control: the planner's own plan runs.
    let outcome = prune::apply_paced(&home, &loose, None, &good, &idle, &mut pacer);
    assert!(matches!(outcome, Outcome::Done { .. }), "{outcome:?}");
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
#[ignore = "requires removal"]
fn the_opt_in_worker_logs_a_sweeping_record_it_skips_for_provenance() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let home = lab.sb.home();
    let id = lab.id(&t);
    // A `sweeping` record of a lane layout: the last two path parts look
    // right, the allowlist of this target does not take it.
    let inc = t.join("check/debug/incremental");
    let aside = inc.join(".w-old.ferric-trim-9-9");
    fs::create_dir_all(&aside).unwrap();
    fs::write(aside.join("keep"), b"keep").unwrap();
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.pending = Some(ferric::target::Pending::Sweeping {
        items: vec![(inc.join("w-old"), aside.clone())],
        ids: vec![ferric::target::ids(&aside)],
        held: None,
        causes: Vec::new(),
    });
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    write_sweep_config(&lab, 0);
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
    let text = fs::read_to_string(home.events_path()).unwrap();
    let line = text
        .lines()
        .find(|l| l.contains("\"kind\":\"prune.incremental_leftover_skipped\""))
        .unwrap_or_else(|| panic!("no skipped-record event: {text}"));
    assert!(line.contains("check/debug/incremental/w-old"), "{line}");
    assert!(line.contains("recovery never removes"), "{line}");
    assert!(
        aside.join("keep").is_file(),
        "the record's data was deleted"
    );
}

fn trim_file_contents(dir: &Path) -> [(&'static str, Vec<u8>); 2] {
    ["data", "other"].map(|name| (name, fs::read(dir.join(name)).unwrap()))
}

fn check_trim_survivor(aside: &Path, originals: [(&str, Vec<u8>); 2]) -> (PathBuf, Vec<u8>) {
    let (name, contents) = originals
        .into_iter()
        .find(|(name, _)| aside.join(name).try_exists().unwrap())
        .expect("a surviving file");
    let survivor = aside.join(name);
    assert!(
        fs::read(&survivor).unwrap() == contents,
        "trim changed survivor contents"
    );
    (survivor, contents)
}

#[test]
#[ignore = "requires removal"]
fn a_partial_sweep_counts_only_unlinked_files() {
    for empty in [false, true] {
        check_partial_sweep(
            empty,
            "fsat-fail-after-unlink",
            "injected failure after an unlink",
        );
    }
}

#[test]
#[ignore = "requires removal"]
fn a_partial_sweep_excludes_the_charge_for_a_failed_unlink() {
    check_partial_sweep(
        false,
        "paced-fail-after-second-charge",
        "injected failure after the second charge",
    );
}

fn check_partial_sweep(empty: bool, fault: &str, error: &str) {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let item = target.join("debug/incremental/w-1abc");
    fs::create_dir_all(target.join("debug/.fingerprint")).unwrap();
    fs::create_dir_all(target.join("debug/build")).unwrap();
    fs::create_dir_all(&item).unwrap();
    let bytes = trim_files(&item, empty);
    let originals = trim_file_contents(&item);
    write_sweep_config(&lab, 0);
    let report = sweep_with_faults(&lab, fault);
    let json: serde_json::Value = serde_json::from_str(&report).unwrap();
    let record = pending_of(&lab, &target);
    let Some(ferric::target::Pending::Sweeping { items, .. }) = &record else {
        panic!("expected a sweep record: {report}");
    };
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].0, item);
    let aside = &items[0].1;
    let removed = removed_trim_bytes(aside, bytes);
    let (survivor, contents) = check_trim_survivor(aside, originals);
    let action = trim_item_event(&lab, &item);
    assert_eq!(events(&lab, "prune.action"), 1);
    assert_eq!(action["action"], "trim");
    assert_eq!(action["result"]["result"], "partial", "paced trim progress");
    assert_eq!(action["result"]["bytes"], removed, "paced unlink bytes");
    assert_eq!(action["bytes"], removed);
    let cause = format!("delete the aside: {error}");
    assert_eq!(action["result"]["error"], cause);
    let outcome = &json["results"][0]["outcome"];
    assert_eq!(outcome["result"], "partial");
    assert_eq!(outcome["bytes"], removed);
    assert!(outcome["error"].as_str().unwrap().contains(&cause));
    let lines = event_lines(&lab, "prune.incremental");
    assert_eq!(lines.len(), 1);
    let summary: serde_json::Value = serde_json::from_str(&lines[0]).unwrap();
    assert_eq!(&summary["outcome"], outcome);
    assert_eq!(summary["bytes_upper_bound"], removed);

    let charged: u64 = event_lines(&lab, "prune.batch")
        .iter()
        .map(|line| {
            let batch: serde_json::Value = serde_json::from_str(line).unwrap();
            batch["bytes"].as_u64().unwrap()
        })
        .sum();
    let expected = if fault == "paced-fail-after-second-charge" {
        bytes[0] + bytes[1]
    } else {
        removed
    };
    assert_eq!(charged, expected, "paced batch charges");
    let home = lab.sb.home();
    let cfg = sweep_cfg(&lab, 0, 20);
    let limits = ferric::pace::Limits::from_config(&cfg.prune).0;
    let mut pacer = ferric::pace::Pacer::with_clock(&home, limits, ferric::events::now_ms, |_| {});
    let again = prune::finish_leftovers_paced(&home, &cfg, &Options::default(), &idle, &mut pacer);
    assert!(matches!(&again[..], [(_, Outcome::Skipped { .. })]));
    assert_eq!(pending_of(&lab, &target), record);
    assert_eq!(fs::read(survivor).unwrap(), contents);
}

#[test]
#[ignore = "requires removal"]
fn a_partial_paced_ordinary_trim_counts_only_unlinked_files() {
    let fault = "fsat-fail-after-unlink";
    if std::env::var("FERRIC_TEST_FAULT").as_deref() != Ok(fault) {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "a_partial_paced_ordinary_trim_counts_only_unlinked_files",
            ])
            .env("FERRIC_TEST_FAULT", fault)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
        return;
    }
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let item = target.join("debug/incremental/w-old");
    fs::create_dir_all(&item).unwrap();
    let bytes = measured_trim_files(&item);
    let originals = trim_file_contents(&item);
    age(&item, 30);
    let home = lab.sb.home();
    let cfg = lab.cfg();
    let hints = lab.hints(&[(&lab.worktrees[0], "live")]);
    let plan = lab.plan_for(&cfg, Some(&hints), &target);
    let limits = ferric::pace::Limits::from_config(&cfg.prune).0;
    let mut pacer = ferric::pace::Pacer::with_clock(&home, limits, ferric::events::now_ms, |_| {});
    let outcome = prune::apply_paced(&home, &cfg, Some(&hints), &plan, &idle, &mut pacer);
    let Some(ferric::target::Pending::Trimming { items, .. }) = pending_of(&lab, &target) else {
        panic!("expected a trim record: {outcome:?}");
    };
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].0, item);
    let removed = removed_trim_bytes(&items[0].1, bytes);
    check_trim_survivor(&items[0].1, originals);
    assert!(matches!(outcome, Outcome::Partial { .. }));
    assert_eq!(outcome.freed(), removed);
    let action = trim_item_event(&lab, &item);
    assert_eq!(events(&lab, "prune.action"), 1);
    assert_eq!(action["result"]["result"], "partial");
    assert_eq!(action["result"]["bytes"], removed);
    assert_eq!(action["bytes"], removed);
}

#[test]
#[ignore = "requires removal"]
fn an_ordinary_trim_with_a_paced_delete_never_writes_a_sweep_record() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let hints = lab.hints(&[(&lab.worktrees[0], "live")]);
    let cfg = lab.cfg();
    let old = t.join("debug/incremental/w-old");
    fs::create_dir_all(old.join("s-x")).unwrap();
    for n in 0..6 {
        fs::write(old.join(format!("s-x/q-{n}.bin")), vec![9u8; 64 << 10]).unwrap();
    }
    age(&old, 30);
    let plan = lab.plan_for(&cfg, Some(&hints), &t);
    assert_eq!(plan.action, Action::Trim);
    let home = lab.sb.home();
    let limits = ferric::pace::Limits {
        batch_bytes: 1 << 30,
        pause: Duration::from_secs(120),
        day_bytes: two_files(),
    };
    let mut pacer = ferric::pace::Pacer::with_clock(&home, limits, || 1_000 * DAY_MS + 1, |_| {});
    let outcome = prune::apply_paced(&home, &cfg, Some(&hints), &plan, &idle, &mut pacer);
    let pending = ferric::target::entry(&home, &lab.id(&t)).unwrap().pending;
    assert!(
        matches!(&pending, Some(ferric::target::Pending::Trimming { .. })),
        "{outcome:?} {pending:?}"
    );
}

/// Writes a `sweeping` record of `items` (original, aside, recorded ids) for
/// the lab's target 0.
fn write_sweeping(lab: &Lab, items: Vec<(PathBuf, PathBuf)>, ids: Vec<Option<(u64, u64)>>) {
    let home = lab.sb.home();
    let id = lab.id(&lab.target(0));
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.pending = Some(ferric::target::Pending::Sweeping {
        items,
        ids,
        held: None,
        causes: Vec::new(),
    });
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
}

#[test]
#[ignore = "requires removal"]
fn recovery_never_removes_a_sweeping_records_asides() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    let home = lab.sb.home();
    let limits = ferric::pace::Limits {
        batch_bytes: 1 << 30,
        pause: Duration::from_secs(120),
        day_bytes: 1 << 40,
    };
    let mut pacer = ferric::pace::Pacer::with_clock(&home, limits, ferric::events::now_ms, |_| {});
    let make = |dir: &Path, name: &str| {
        let aside = dir.join(name);
        fs::create_dir_all(&aside).unwrap();
        fs::write(aside.join("keep"), b"keep").unwrap();
        aside
    };
    // A record that has every mark of the sweep's own: an allowlisted path
    // in a real cargo profile, its renamed sibling aside, the recorded
    // identity. And a record of a lane layout. Neither is removed.
    let inc = t.join("debug/incremental");
    let good = make(&inc, ".w-a.ferric-trim-1-1");
    let lane = make(&t.join("check/debug/incremental"), ".w-l.ferric-trim-1-1");
    for (original, aside) in [
        (inc.join("w-a"), good.clone()),
        (t.join("check/debug/incremental/w-l"), lane.clone()),
    ] {
        write_sweeping(
            &lab,
            vec![(original, aside.clone())],
            vec![ferric::target::ids(&aside)],
        );
        // The opt-in pass, the opt-in-off pass and the unlimited pass.
        let on = prune::finish_leftovers_paced(
            &home,
            &sweep_cfg(&lab, 4, 20),
            &Options::default(),
            &idle,
            &mut pacer,
        );
        assert!(
            matches!(&on[..], [(_, Outcome::Skipped { reason })] if reason.contains("is left as it is, with all its asides") && !reason.contains("unlimited")),
            "{on:?}"
        );
        let mut off_cfg = sweep_cfg(&lab, 4, 20);
        off_cfg.prune.incremental_delete = false;
        let off =
            prune::finish_leftovers_paced(&home, &off_cfg, &Options::default(), &idle, &mut pacer);
        assert!(matches!(&off[..], [(_, Outcome::DeleteOff)]), "{off:?}");
        let plain =
            prune::finish_leftovers(&home, &sweep_cfg(&lab, 4, 20), &Options::default(), &idle);
        // The unlimited pass has its own reason, not the paced pass's.
        assert!(
            matches!(&plain[..], [(_, Outcome::Skipped { reason })] if reason.contains("an unlimited pass leaves it as it is")),
            "{plain:?}"
        );
        assert!(aside.join("keep").is_file(), "{aside:?} was removed");
    }
    // The record is still there.
    let entry = ferric::target::entry(&home, &lab.id(&t)).unwrap();
    assert!(matches!(
        entry.pending,
        Some(ferric::target::Pending::Sweeping { .. })
    ));
}

#[test]
#[ignore = "requires removal"]
fn the_removal_step_refuses_a_sweeping_record_when_it_is_reached() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    let home = lab.sb.home();
    let inc = t.join("debug/incremental");
    let aside = inc.join(".w-a.ferric-trim-1-1");
    fs::create_dir_all(&aside).unwrap();
    fs::write(aside.join("keep"), b"keep").unwrap();
    write_sweeping(
        &lab,
        vec![(inc.join("w-a"), aside.clone())],
        vec![ferric::target::ids(&aside)],
    );
    let before = ferric::target::entry(&home, &lab.id(&t)).unwrap().pending;
    write_sweep_config(&lab, 0);
    let mut cmd = lab.sb.command(common::FERRIC);
    cmd.arg("prune-sweep")
        .env("FERRIC_PRUNE_SWEEP", "1")
        .env(ferric::sweep::WORKER_ENV, "1")
        .env(
            "FERRIC_TEST_FAULT",
            if cfg!(target_os = "macos") {
                "sweep-recovery-reach-finish-one".to_owned()
            } else {
                "sweep-recovery-reach-finish-one,prune-any-os".to_owned()
            },
        );
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    // The branch before it was skipped: the removal step itself refused.
    let text = fs::read_to_string(home.events_path()).unwrap();
    let line = text
        .lines()
        .find(|l| l.contains("\"kind\":\"prune.incremental_leftover_skipped\""))
        .unwrap_or_else(|| panic!("no skipped-record event: {text}"));
    assert!(line.contains("reached the removal step"), "{line}");
    // The aside and the record are unchanged.
    assert!(aside.join("keep").is_file(), "the aside was touched");
    let after = ferric::target::entry(&home, &lab.id(&t)).unwrap().pending;
    assert_eq!(before, after);
}

#[test]
#[ignore = "requires removal"]
fn the_skipped_record_event_names_the_asides_and_never_a_path_outside_the_target() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let home = lab.sb.home();
    // A record with an item inside the target (no cargo profile) and an item
    // outside it.
    let inc = t.join("release/incremental");
    let inside = inc.join(".w-b.ferric-trim-1-1");
    fs::create_dir_all(&inside).unwrap();
    let outside_dir = lab.sb.root.join("elsewhere-secret/incremental");
    let outside = outside_dir.join(".w-o.ferric-trim-1-1");
    fs::create_dir_all(&outside).unwrap();
    // A path that starts with the target but leaves it by `..`, and one that
    // leaves it through a link inside the target.
    let escape_dir = lab.sb.root.join("escape-secret");
    fs::create_dir_all(escape_dir.join("incremental/.w-e.ferric-trim-1-1")).unwrap();
    let dotdot = t
        .join("..")
        .join("..")
        .join("escape-secret/incremental/.w-e.ferric-trim-1-1");
    std::os::unix::fs::symlink(&escape_dir, t.join("linkout")).unwrap();
    let linked = t.join("linkout/incremental/.w-e.ferric-trim-1-1");
    // A final link that points outside the target (the aside), under a valid
    // parent: the leaf is a link.
    let link_leaf = inc.join(".w-s.ferric-trim-1-1");
    std::os::unix::fs::symlink(&escape_dir, &link_leaf).unwrap();
    // A regular file as the parent.
    fs::write(inc.join("afile"), b"x").unwrap();
    let file_parent = inc.join("afile").join(".w-f.ferric-trim-1-1");
    // A `.` component (`Path` skips it when it splits a path).
    let dotted = t
        .join(".")
        .join("release/incremental")
        .join(".w-d.ferric-trim-1-1");
    write_sweeping(
        &lab,
        vec![
            (inc.join("w-b"), inside.clone()),
            (outside_dir.join("w-o"), outside.clone()),
            (dotdot.with_file_name("w-e"), dotdot.clone()),
            (linked.with_file_name("w-e"), linked.clone()),
            (inc.join("w-s"), link_leaf.clone()),
            (inc.join("afile").join("w-f"), file_parent.clone()),
            (dotted.with_file_name("w-d"), dotted.clone()),
        ],
        vec![
            ferric::target::ids(&inside),
            ferric::target::ids(&outside),
            None,
            None,
            None,
            None,
            None,
        ],
    );
    write_sweep_config(&lab, 0);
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
    let text = fs::read_to_string(home.events_path()).unwrap();
    let line = text
        .lines()
        .find(|l| l.contains("\"kind\":\"prune.incremental_leftover_skipped\""))
        .unwrap_or_else(|| panic!("no skipped-record event: {text}"));
    let event: serde_json::Value = serde_json::from_str(line).unwrap();
    let list = |key: &str| -> Vec<String> {
        event[key]
            .as_array()
            .unwrap_or_else(|| panic!("{key}: {event}"))
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect()
    };
    // Inside: the aside that exists, and the originals that are missing
    // leaves under a valid parent (accepted).
    assert_eq!(list("asides"), [inside.to_string_lossy().into_owned()]);
    assert_eq!(
        list("planned_dirs"),
        [
            inc.join("w-b").to_string_lossy().into_owned(),
            inc.join("w-s").to_string_lossy().into_owned(),
        ]
    );
    // Outside, counted and never written: two by the outside dir, two by
    // `..`, two through a link, one final link, two under a plain file, two
    // with a `.` component.
    assert_eq!(event["paths_outside_the_target"], 11, "{event}");
    for text in [
        "elsewhere-secret",
        "escape-secret",
        "linkout",
        "afile",
        ".w-s.ferric",
        "w-f",
        "w-d",
        "/./",
        "..",
    ] {
        assert!(!line.contains(text), "{text}: {line}");
    }
    assert!(outside.is_dir() && inside.is_dir());
}

#[test]
#[ignore = "requires removal"]
fn a_refused_file_stops_every_later_target_that_day() {
    let lab = lab(2);
    lab.build(0);
    lab.build(1);
    let (t0, t1) = (lab.target(0), lab.target(1));
    fill_six(&t0);
    fill_six(&t1);
    let home = lab.sb.home();
    let cfg = sweep_cfg(&lab, 0, 20);
    let (p0, p1) = (sweep_plan(&lab, &cfg, &t0), sweep_plan(&lab, &cfg, &t1));
    // Room for two files and part of a third: the third is refused, and
    // the cap isn't filled exactly.
    let limits = ferric::pace::Limits {
        batch_bytes: 1 << 30,
        pause: Duration::from_secs(120),
        day_bytes: two_files() + 10_000,
    };
    let now = 1_000 * DAY_MS + 1;
    {
        let mut pacer = ferric::pace::Pacer::with_clock(&home, limits, || now, |_| {});
        let first = prune::apply_paced(&home, &cfg, None, &p0, &idle, &mut pacer);
        assert!(matches!(first, Outcome::Deferred { .. }), "{first:?}");
        let second = prune::apply_paced(&home, &cfg, None, &p1, &idle, &mut pacer);
        assert!(matches!(second, Outcome::Skipped { .. }), "{second:?}");
    }
    // The second target was never renamed aside.
    assert!(t1.join("debug/incremental/w-1abc").is_dir());
    assert_eq!(files_left(&t1), 6);
    // A later pass on the same day starts no delete either.
    let mut pacer = ferric::pace::Pacer::with_clock(&home, limits, || now + 60_000, |_| {});
    assert!(pacer.exhausted());
    let p1 = sweep_plan(&lab, &cfg, &t1);
    let again = prune::apply_paced(&home, &cfg, None, &p1, &idle, &mut pacer);
    assert!(matches!(again, Outcome::Skipped { .. }), "{again:?}");
    assert_eq!(files_left(&t1), 6);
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
#[ignore = "requires removal"]
fn a_non_owner_use_before_planning_makes_the_sweep_skip() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    fill(&target);
    let home = lab.sb.home();
    let id = lab.id(&target);
    let registry = ferric::fsat::Dir::open(&home.targets_dir()).unwrap();
    let record = format!("{id}.json");
    let record = std::ffi::OsStr::new(&record);
    let stamp = format!("{id}.use");
    let count = || {
        registry
            .read_text(std::ffi::OsStr::new(&stamp))
            .unwrap()
            .unwrap()
            .parse::<u64>()
            .unwrap()
    };
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    entry.last_used_ms = 1;
    let bytes = serde_json::to_vec(&entry).unwrap();
    registry.write_atomic(record, &bytes, false).unwrap();
    let before = count();
    lab.sb.config(&format!(
        "managed_roots = [\"{}\"]\n[prune]\nincremental_idle_hours = 24\nincremental_cap_gib = 0\nincremental_delete = true\n",
        lab.sb.root.join("wt").display()
    ));
    let report = sweep_with_pause(&lab, "prune.sweep-use-snapshot", &|| {
        let pauses = lab.sb.root.join("build-pauses");
        fs::create_dir(&pauses).unwrap();
        let point = "lease.acquired";
        let spec = format!("{point}:{}", pauses.display());
        registry.unlink(record).unwrap();
        let mut build = lab.build_in(&lab.worktrees[0], &[("FERRIC_TEST_PAUSE", &spec)]);
        assert!(reached(&pauses, point), "the build did not reach {point}");
        registry.write_atomic(record, &bytes, false).unwrap();
        go(&pauses, point);
        assert_eq!(build.wait(), Some(0), "{}", build.stderr());
        assert_eq!(
            registry.read_text(record).unwrap().unwrap().as_bytes(),
            bytes
        );
        assert_eq!(count(), before + 1);
    });
    assert!(
        report.contains("a build used it after the sweep started"),
        "{report}"
    );
    assert!(
        target
            .join("debug/incremental/w-1abc/s-x/dep-graph.bin")
            .is_file()
    );
    let under_cap = sweep_plan(&lab, &sweep_cfg(&lab, 24, 20), &target);
    assert!(matches!(under_cap.action, Action::Nothing { reason }
        if reason == "recently built, and under the incremental cap"));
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

// Incremental sweep, review round 2: the fixes' tests. The negative cases check the
// plan, or skip before any rename: no source dir is ever deleted.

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

// Incremental sweep, review round 3: the allowlist (a design rule) and the
// other fixes. The negative cases check the plan, or skip before any
// rename: nothing outside the allowlist is ever deleted.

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
    write_sweep_config(&lab, 0);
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

// Incremental sweep, review round 4: deletion is off by default (the
// scope for round 5), overlapping targets, and the pause's clock.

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
#[ignore = "requires removal"]
fn the_overlap_registry_walk_is_bounded_and_fails_closed() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let all = pass_target(&target, &["debug"], 1);
    let registry = ferric::fsat::Dir::open_last(&lab.sb.home().targets_dir()).unwrap();
    for index in 0..64 {
        let name = format!("extra-{index}.use");
        registry.write_atomic(name.as_ref(), b"", false).unwrap();
    }
    let report = sweep_cli(&lab, &[("FERRIC_TEST_WORK_LIMIT", "64")]);
    assert!(report.contains("overlap"), "{report}");
    assert!(report.contains("more than 64 entries"), "{report}");
    assert_sweep_left_whole(&lab, &target, &all, &report);

    registry
        .write_atomic("unreadable.json".as_ref(), b"\xff", false)
        .unwrap();
    let report = sweep_cli(&lab, &[]);
    assert!(report.contains("unreadable.json"), "{report}");
    assert_sweep_left_whole(&lab, &target, &all, &report);
    registry.unlink("unreadable.json".as_ref()).unwrap();

    // A record that is readable but is not a registration.
    registry
        .write_atomic("malformed.json".as_ref(), b"{}", false)
        .unwrap();
    let report = sweep_cli(&lab, &[]);
    assert!(report.contains("malformed.json"), "{report}");
    assert_sweep_left_whole(&lab, &target, &all, &report);
}

#[test]
#[ignore = "requires removal"]
fn a_registry_error_is_reported_before_any_overlap_lease_is_taken() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let all = pass_target(&target, &["debug"], 1);
    // A registered target at a candidate, whose lease a build holds, and a
    // record that cannot be decoded: the scan ends first, so its error is
    // the one that is reported.
    let home = lab.sb.home();
    let registry = ferric::fsat::Dir::open_last(&home.targets_dir()).unwrap();
    let mut held = Vec::new();
    for index in 0..8 {
        let mut other = ferric::target::entry(&home, &lab.id(&target)).unwrap();
        other.id = format!("overlapping-target-{index}");
        other.target = all[0].clone();
        registry
            .write_atomic(
                format!("{}.json", other.id).as_ref(),
                serde_json::to_string(&other).unwrap().as_bytes(),
                false,
            )
            .unwrap();
        held.push((
            other.id.clone(),
            ferric::lease::shared(&home, &other.id, || {}).unwrap(),
        ));
    }
    // The last record in the listing order becomes the malformed one, in
    // place: every overlapping target before it is read first.
    let order: Vec<String> = fs::read_dir(home.targets_dir())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("overlapping-target-") && name.ends_with(".json"))
        .collect();
    let last = order.last().unwrap().clone();
    fs::write(home.targets_dir().join(&last), b"{}").unwrap();
    let report = sweep_cli(&lab, &[]);
    assert!(report.contains(&last), "{report}");
    assert!(!report.contains("a build holds the lease"), "{report}");
    assert_sweep_left_whole(&lab, &target, &all, &report);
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

// Incremental sweep, review round 5 (the last round): the fixes' tests. Synthetic dirs
// in test temp dirs only; deletion stays off unless a test's own config
// turns it on.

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
#[ignore = "requires removal"]
fn the_opt_in_worker_logs_the_failing_candidate_and_its_cause() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    write_sweep_config(&lab, 0);
    let mut cmd = lab.sb.command(common::FERRIC);
    cmd.arg("prune-sweep")
        .env("FERRIC_PRUNE_SWEEP", "1")
        .env(ferric::sweep::WORKER_ENV, "1")
        .env(
            "FERRIC_TEST_FAULT",
            if cfg!(target_os = "macos") {
                "sweep-candidate-open".to_owned()
            } else {
                "sweep-candidate-open,prune-any-os".to_owned()
            },
        );
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = fs::read_to_string(lab.sb.home().events_path()).unwrap();
    let line = text
        .lines()
        .find(|l| l.contains("\"kind\":\"prune.incremental_left_alone\""))
        .unwrap_or_else(|| panic!("no left-alone event: {text}"));
    assert!(line.contains("debug/incremental/w-1abc"), "{line}");
    assert!(line.contains("could not be opened"), "{line}");
    assert!(
        !line.contains("not found by the descriptor-anchored walk"),
        "{line}"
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
#[ignore = "requires removal"]
fn a_left_alone_target_is_logged_by_the_opt_in_worker() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    write_sweep_config(&lab, 0);
    let mut cmd = lab.sb.command(common::FERRIC);
    cmd.arg("prune-sweep")
        .env("FERRIC_PRUNE_SWEEP", "1")
        .env(ferric::sweep::WORKER_ENV, "1")
        .env(
            "FERRIC_TEST_FAULT",
            if cfg!(target_os = "macos") {
                "sweep-walk-list".to_owned()
            } else {
                "sweep-walk-list,prune-any-os".to_owned()
            },
        );
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = fs::read_to_string(lab.sb.home().events_path()).unwrap();
    let line = text
        .lines()
        .find(|l| l.contains("\"kind\":\"prune.incremental_left_alone\""))
        .unwrap_or_else(|| panic!("no left-alone event: {text}"));
    assert!(line.contains("left alone: "), "{line}");
    assert!(line.contains("could not be listed"), "{line}");
}

/// Runs the plan-only or the opt-in worker once with a trace file, and
/// gives the trace's text (nothing is selected: the idle limit is huge).
fn worker_trace(lab: &Lab, delete: bool) -> String {
    let trace = lab.sb.root.join(format!("trace-{delete}.txt"));
    lab.sb.config(&format!(
        "managed_roots = [\"{}\"]\n[prune]\nincremental_idle_hours = 100000\nincremental_delete = {delete}\n",
        lab.sb.root.join("wt").display()
    ));
    let mut cmd = lab.sb.command(common::FERRIC);
    cmd.arg("prune-sweep")
        .env("FERRIC_PRUNE_SWEEP", "1")
        .env(ferric::sweep::WORKER_ENV, "1")
        .env("FERRIC_TEST_TRACE", &trace);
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
    fs::read_to_string(trace).unwrap_or_default()
}

#[test]
#[ignore = "requires removal"]
fn only_a_plan_only_worker_throttles_its_disk_io() {
    assert!(ferric::sweep::throttles_io(false));
    assert!(!ferric::sweep::throttles_io(true));
    // The call site: the worker itself.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    fill(&t);
    assert!(
        worker_trace(&lab, false).contains("sweep.throttled"),
        "the plan-only worker did not throttle"
    );
    assert!(
        !worker_trace(&lab, true).contains("sweep.throttled"),
        "the opt-in worker throttled"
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

// The orch's gate round on the trim record: each row below was red first.

/// A sweep (`prune --incremental --apply`) with extra record faults.
fn sweep_with_faults(lab: &Lab, faults: &str) -> String {
    let out = lab.sb.root.join("sweep-faults-out.json");
    let mut base = "procscan-skip-uninspectable".to_owned();
    if cfg!(not(target_os = "macos")) {
        base.push_str(",prune-any-os");
    }
    let mut cmd = lab.sb.command(common::FERRIC);
    cmd.args(["prune", "--incremental", "--apply", "--json"])
        .env("FERRIC_TEST_FAULT", format!("{base},{faults}"))
        .stdout(fs::File::create(&out).unwrap());
    let mut pruner = Supervised::spawn(cmd);
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    fs::read_to_string(out).unwrap_or_default()
}

#[test]
#[ignore = "requires removal"]
fn w2_promotes_only_when_the_plan_and_both_observations_agree() {
    // Disagreement: the first observation after the rename names another entry
    // than the plan and the later observation. Nothing is promoted or deleted.
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let (incremental, _old, report) =
        trim_with_faults(&lab, "seen-identity-mismatch", None, &|_, _| {});
    assert!(
        !matches!(
            pending_of(&lab, &t),
            Some(ferric::target::Pending::Trimming { .. })
        ),
        "the finishable record was written: {report}"
    );
    let asides = trim_asides(&incremental);
    assert_eq!(asides.len(), 1, "{asides:?} {report}");
    assert!(
        asides[0].join("s/f").is_file(),
        "the copy was deleted: {report}"
    );
    // Agreement: the same trim without the fault is promoted and finished.
    let lab = lab_again();
    lab.build(0);
    let t = lab.target(0);
    let (incremental, old, report) =
        trim_with_faults(&lab, "procscan-skip-uninspectable", None, &|_, _| {});
    assert!(!old.exists(), "{report}");
    assert!(trim_asides(&incremental).is_empty(), "{report}");
    assert!(pending_of(&lab, &t).is_none(), "{report}");
}

/// A second lab for a row that runs two labs one after the other.
fn lab_again() -> Lab {
    lab(1)
}

#[test]
#[ignore = "requires removal"]
fn a_w2_that_cannot_be_read_back_never_promises_that_a_later_pass_finishes_the_record() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    // W2 fails and its read-back is unreadable; all copies go back; then W4
    // fails with an unreadable read-back too. The outcome did not see the
    // finishable record: it never says that a later pass finishes it. (The
    // read-back is simulated: no registry path is written by the test hook.)
    let (_inc, old, report) = trim_with_faults(
        &lab,
        "record-w2-unreadable,record-w4-unreadable",
        None,
        &|_, _| {},
    );
    assert!(old.join("s/f").is_file(), "{report}");
    assert!(report.contains("can't be read back"), "{report}");
    assert!(!report.contains("a later pass finishes"), "{report}");
    assert!(report.contains("ferric targets forget"), "{report}");
    let _ = t;
}

#[test]
#[ignore = "requires removal"]
fn when_w1_comes_back_after_a_failed_w4_the_outcome_says_how_to_clear_it() {
    let lab = lab(1);
    lab.build(0);
    // W2 fails before the rename (the W1 record stands); the copies go back;
    // W4 fails before the rename too: W1 is what the registry holds.
    let (_inc, old, report) =
        trim_with_faults(&lab, "record-w2-before,record-w4-before", None, &|_, _| {});
    assert!(old.join("s/f").is_file(), "{report}");
    assert!(!report.contains("a later pass finishes"), "{report}");
    assert!(report.contains("ferric targets forget"), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn the_clear_after_a_finished_trim_is_read_back_and_a_failure_is_reported() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let (_inc, old, report) = trim_with_faults(&lab, "record-w4-before", None, &|_, _| {});
    assert!(!old.exists(), "the copy was not deleted: {report}");
    assert!(report.contains("could not be cleared"), "{report}");
    assert!(
        report.contains("recovery checks the trim claim"),
        "{report}"
    );
    assert!(
        matches!(
            pending_of(&lab, &t),
            Some(ferric::target::Pending::Claiming { .. })
        ),
        "{report}"
    );
}

#[test]
#[ignore = "requires removal"]
fn the_clear_after_a_finished_sweep_says_that_a_hold_may_remain_and_how_to_clear_it() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    write_sweep_config(&lab, 0);
    let report = sweep_with_faults(&lab, "record-w4-before");
    assert!(all.iter().all(|dir| !dir.exists()), "{report}");
    assert!(report.contains("could not be cleared"), "{report}");
    assert!(report.contains("may remain"), "{report}");
    assert!(report.contains("ferric targets forget"), "{report}");
    assert!(matches!(
        pending_of(&lab, &t),
        Some(ferric::target::Pending::Sweeping { .. })
    ));
}

fn pause_sweep_before_delete(lab: &Lab) -> (Supervised, PathBuf) {
    write_sweep_config(lab, 0);
    let pauses = lab.sb.root.join("pauses");
    fs::create_dir(&pauses).unwrap();
    let spec = format!("fsat.before-open:{}", pauses.display());
    let pruner = prune_cli(
        lab,
        "live",
        &["--incremental", "--apply"],
        &[("FERRIC_TEST_PAUSE", &spec)],
    );
    assert!(reached(&pauses, "fsat.before-open"));
    (pruner, pauses)
}

fn assert_sweep_clear_note(lab: &Lab, target: &Path, note: &str, report: &str) {
    let report: serde_json::Value = serde_json::from_str(report).unwrap();
    let outcome = &report["results"][0]["outcome"];
    assert_eq!(outcome["result"], "partial", "{report}");
    assert_eq!(
        outcome["error"],
        format!("the copies were deleted, but {note}"),
        "{report}"
    );
    let events = event_lines(lab, "prune.incremental");
    let event: serde_json::Value = serde_json::from_str(events.last().unwrap()).unwrap();
    assert_eq!(&event["outcome"], outcome);
    assert!(trim_asides(&target.join("debug/incremental")).is_empty());
}

#[test]
#[ignore = "requires removal"]
fn a_sweep_reports_the_clear_step_when_the_lease_is_busy() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let candidates = pass_target(&target, &["debug"], 1);
    let (mut pruner, pauses) = pause_sweep_before_delete(&lab);
    let lease = ferric::lease::try_exclusive(&lab.sb.home(), &lab.id(&target))
        .unwrap()
        .unwrap();
    go(&pauses, "fsat.before-open");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    drop(lease);
    let note = "the lease is busy, so a record may remain; recovery leaves it. \
                See \"The record of a trim (W1 to W4)\" in docs/pruning.md.";
    assert_sweep_clear_note(&lab, &target, note, &prune_out(&lab));
    assert!(!candidates[0].exists());
    assert!(matches!(
        pending_of(&lab, &target),
        Some(ferric::target::Pending::Sweeping { .. })
    ));
}

#[test]
#[ignore = "requires removal"]
fn a_sweep_reports_the_clear_step_when_the_registration_is_unreadable() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let candidates = pass_target(&target, &["debug"], 1);
    let (mut pruner, pauses) = pause_sweep_before_delete(&lab);
    let home = lab.sb.home();
    let id = lab.id(&target);
    write_entry(&home, &id, b"invalid registration");
    go(&pauses, "fsat.before-open");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    let note = "the registration could not be read, so a record may remain; recovery does not \
                read it. See \"The record of a trim (W1 to W4)\" in docs/pruning.md.";
    assert_sweep_clear_note(&lab, &target, note, &prune_out(&lab));
    assert!(!candidates[0].exists());
    assert!(ferric::target::entry(&home, &id).is_none());
}

#[test]
#[ignore = "requires removal"]
fn a_sweep_reports_an_absent_registration_at_clear() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let candidates = pass_target(&target, &["debug"], 1);
    let (mut pruner, pauses) = pause_sweep_before_delete(&lab);
    let home = lab.sb.home();
    assert!(ferric::target::forget(&home, &target).unwrap());
    go(&pauses, "fsat.before-open");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    assert_sweep_clear_note(&lab, &target, UNCONFIRMED_RECORD, &prune_out(&lab));
    assert!(!candidates[0].exists());
    assert!(ferric::target::entry(&home, &lab.id(&target)).is_none());
}

#[test]
#[ignore = "requires removal"]
fn a_sweep_reports_the_clear_step_when_a_parent_sync_fails() {
    let lab = lab(1);
    lab.build(0);
    let target = lab.target(0);
    let candidates = pass_target(&target, &["debug"], 1);
    write_sweep_config(&lab, 0);
    let report = sweep_with_faults(&lab, "trim-delete-sync-error");
    let note = "a parent directory could not be synced after deletion; the sweeping record may \
                remain, and recovery leaves it. See \"The record of a trim (W1 to W4)\" in \
                docs/pruning.md.";
    assert_sweep_clear_note(&lab, &target, note, &report);
    assert!(!candidates[0].exists());
    assert!(matches!(
        pending_of(&lab, &target),
        Some(ferric::target::Pending::Sweeping { .. })
    ));
}

#[test]
#[ignore = "requires removal"]
fn a_trim_reports_recovery_when_a_parent_sync_fails() {
    let lab = lab(1);
    lab.build(0);
    let (incremental, old, report) =
        trim_with_faults(&lab, "trim-delete-sync-error", None, &|_, _| {});
    let result: serde_json::Value = serde_json::from_str(&report).unwrap();
    let outcome = &result["results"][0]["outcome"];
    assert_eq!(outcome["result"], "partial", "{report}");
    assert_eq!(
        outcome["error"],
        "the copies were deleted, but a parent directory could not be synced after deletion; the \
         removal claim may remain. Unpaced recovery checks the trim claim and leaves surviving \
         copies in place; do not delete or move its paths by hand",
        "{report}"
    );
    assert!(!old.exists());
    assert!(trim_asides(&incremental).is_empty());
    assert!(matches!(
        pending_of(&lab, &lab.target(0)),
        Some(ferric::target::Pending::Claiming { .. })
    ));
}

/// The original name of a trim's aside (`.<name>.ferric-trim-<suffix>`).
fn original_of(aside: &Path) -> PathBuf {
    let name = aside.file_name().unwrap().to_string_lossy().into_owned();
    let name = name.strip_prefix('.').unwrap();
    let name = name.split(".ferric-trim-").next().unwrap();
    aside.with_file_name(name)
}

#[test]
#[ignore = "requires removal"]
fn the_held_record_keeps_a_cause_for_every_listed_copy() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let incremental = t.join("debug/incremental");
    for n in 0..10 {
        let dir = incremental.join(format!("w-{n:02}"));
        fs::create_dir_all(dir.join("s")).unwrap();
        fs::write(dir.join("s/f"), b"data").unwrap();
        age(&dir, 30);
    }
    let pauses = lab.sb.root.join("pauses-ten-causes");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.trim-renamed:{}", pauses.display());
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(reached(&pauses, "prune.trim-renamed"));
    // One marker fails the verify; every old name is taken.
    let asides = trim_asides(&incremental);
    assert_eq!(asides.len(), 10, "{asides:?}");
    fs::write(asides[0].join("s").join(ferric::target::MARKER), b"{}").unwrap();
    for aside in &asides {
        fs::create_dir_all(original_of(aside)).unwrap();
    }
    go(&pauses, "prune.trim-renamed");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    match pending_of(&lab, &t) {
        Some(ferric::target::Pending::Sweeping {
            held: Some(why),
            items,
            ..
        }) => {
            assert_eq!(items.len(), 10, "{items:?}");
            assert_eq!(why.matches("its old name is taken").count(), 10, "{why}");
        }
        other => panic!("no held record: {other:?} {}", prune_out(&lab)),
    }
    // The outcome bounds what it shows, not what the record keeps.
    assert!(
        prune_out(&lab).contains("its old name is taken (10)"),
        "{}",
        prune_out(&lab)
    );
}

#[test]
#[ignore = "requires removal"]
fn an_old_name_that_cannot_be_checked_is_not_called_taken() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let (_inc, _old, report) = trim_with_faults(
        &lab,
        "old-name-lookup-error",
        Some("prune.trim-renamed"),
        &marker_in_copies,
    );
    match pending_of(&lab, &t) {
        Some(ferric::target::Pending::Sweeping {
            held: Some(why), ..
        }) => {
            assert!(why.contains("its old name can't be checked"), "{why}");
            assert!(!why.contains("taken"), "{why}");
        }
        other => panic!("no held record: {other:?} {report}"),
    }
}

#[test]
#[ignore = "requires removal"]
fn a_skipped_target_names_the_held_reason_and_the_clear_steps() {
    let lab = lab(1);
    lab.build(0);
    // A held record: the verify fails (a marker) and the old name is taken.
    let (_inc, _old, _report) = trim_with_faults(
        &lab,
        "procscan-skip-uninspectable",
        Some("prune.trim-renamed"),
        &|incremental, old| {
            marker_in_copies(incremental, old);
            fs::create_dir_all(old.join("s")).unwrap();
        },
    );
    let mut again = prune_cli(&lab, "live", &["--apply"], &[]);
    assert_eq!(again.wait(), Some(0), "{}", again.stderr());
    let report = prune_out(&lab);
    assert!(report.contains("its old name is taken"), "{report}");
    assert!(report.contains("ferric targets forget"), "{report}");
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

    let expected = "state trimming; held: name_taken (2), parent_not_synced (1); recovery leaves \
                    it. See \"The record of a trim (W1 to W4)\" in docs/pruning.md.";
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
#[ignore = "requires removal"]
fn a_parent_changed_after_the_renames_puts_every_copy_back_and_deletes_nothing() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    write_sweep_config(&lab, 0);
    let moved = t.join("debug/incremental-moved");
    let report = sweep_with_pause(&lab, "prune.trim-renamed", &|| {
        fs::rename(t.join("debug/incremental"), &moved).unwrap();
        fs::create_dir_all(t.join("debug/incremental")).unwrap();
    });
    for dir in &all {
        let name = dir.file_name().unwrap();
        assert!(moved.join(name).join("s/f").is_file(), "{report}");
    }
    assert!(trim_asides(&moved).is_empty(), "{report}");
    assert!(report.contains("put back"), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn an_ancestor_changed_after_the_renames_puts_every_copy_back_and_deletes_nothing() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    write_sweep_config(&lab, 0);
    let moved = t.join("debug-moved");
    let report = sweep_with_pause(&lab, "prune.trim-renamed", &|| {
        fs::rename(t.join("debug"), &moved).unwrap();
        fs::create_dir_all(t.join("debug/incremental")).unwrap();
    });
    for dir in &all {
        let name = dir.file_name().unwrap();
        assert!(
            moved.join("incremental").join(name).join("s/f").is_file(),
            "{report}"
        );
    }
    assert!(
        trim_asides(&moved.join("incremental")).is_empty(),
        "{report}"
    );
    assert!(report.contains("put back"), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn an_intermediate_ancestor_replaced_while_the_parent_stays_reachable_puts_every_copy_back() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    write_sweep_config(&lab, 0);
    let aside = t.join("debug-aside");
    // After the renames: `debug` (between the target and the kept parent) is
    // replaced by a new dir, and the kept parent `incremental` (the same dir,
    // same identity) is moved into it: it is reachable at the same path.
    let report = sweep_with_pause(&lab, "prune.trim-renamed", &|| {
        fs::rename(t.join("debug"), &aside).unwrap();
        fs::create_dir_all(t.join("debug")).unwrap();
        fs::rename(aside.join("incremental"), t.join("debug/incremental")).unwrap();
    });
    for dir in &all {
        assert!(dir.join("s/f").is_file(), "{}: {report}", dir.display());
    }
    assert!(
        trim_asides(&t.join("debug/incremental")).is_empty(),
        "{report}"
    );
    assert!(report.contains("put back"), "{report}");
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
#[ignore = "requires removal"]
fn a_clear_after_a_finished_trim_that_cannot_be_read_back_promises_nothing() {
    let lab = lab(1);
    lab.build(0);
    let (_inc, old, report) = trim_with_faults(&lab, "record-w4-unreadable", None, &|_, _| {});
    assert!(!old.exists(), "the copy was not deleted: {report}");
    assert!(report.contains("could not be cleared"), "{report}");
    assert!(report.contains("can't be read back"), "{report}");
    assert!(!report.contains("a later pass finishes"), "{report}");
    assert!(
        report.contains(
            "Unpaced recovery checks the trim claim and leaves surviving copies in place; \
             do not delete or move its paths by hand"
        ),
        "{report}"
    );
    assert!(!report.contains("targets forget"), "{report}");
}

#[test]
#[ignore = "requires removal"]
fn the_event_of_a_skipped_held_record_keeps_only_fixed_causes() {
    let lab = lab(1);
    lab.build(0);
    // A held record: the verify fails (a marker) and the old name is taken.
    let (_inc, _old, _report) = trim_with_faults(
        &lab,
        "procscan-skip-uninspectable",
        Some("prune.trim-renamed"),
        &|incremental, old| {
            marker_in_copies(incremental, old);
            fs::create_dir_all(old.join("s")).unwrap();
        },
    );
    write_sweep_config(&lab, 0);
    let report = sweep_with_faults(&lab, "procscan-skip-uninspectable");
    let events = fs::read_to_string(lab.sb.home().events_path()).unwrap_or_default();
    let line = events
        .lines()
        .find(|l| l.contains("prune.incremental_leftover_skipped"))
        .unwrap_or_else(|| panic!("no leftover event: {events} {report}"));
    assert!(line.contains("held_causes"), "{line}");
    assert!(line.contains("its old name is taken"), "{line}");
    // The free text of the held reason (a path of a renamed copy) is not in it.
    assert!(!line.contains("renamed copy"), "{line}");
    assert!(!line.contains("per copy"), "{line}");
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

#[test]
#[ignore = "requires removal"]
fn the_event_that_creates_a_hold_carries_only_fixed_causes() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let all = pass_target(&t, &["debug"], 2);
    write_sweep_config(&lab, 0);
    let incremental = t.join("debug/incremental");
    // The verify fails (a marker), and every old name is taken: both copies
    // stay aside under a held record.
    let report = sweep_with_pause(&lab, "prune.trim-renamed", &|| {
        let asides = trim_asides(&incremental);
        fs::write(asides[0].join("s").join(ferric::target::MARKER), b"{}").unwrap();
        for aside in &asides {
            fs::create_dir_all(original_of(aside)).unwrap();
        }
    });
    // The operator's stdout keeps the detail.
    assert!(report.contains("renamed copy"), "{report}");
    assert!(all.len() == 2);
    let lines = event_lines(&lab, "prune.incremental");
    let line = lines
        .iter()
        .find(|l| l.contains("held record"))
        .unwrap_or_else(|| panic!("no hold event: {lines:?} {report}"));
    assert!(
        line.contains("\"causes\":{\"its old name is taken\":2}"),
        "{line}"
    );
    assert!(!line.contains("renamed copy"), "{line}");
    assert!(!line.contains("per copy"), "{line}");
    assert!(!line.contains("ferric targets forget"), "{line}");
}

#[test]
#[ignore = "requires removal"]
fn an_ordinary_held_trim_writes_no_free_text_of_the_hold_to_the_events() {
    let lab = lab(1);
    lab.build(0);
    let (_inc, _old, report) = trim_with_faults(
        &lab,
        "procscan-skip-uninspectable",
        Some("prune.trim-renamed"),
        &|incremental, old| {
            marker_in_copies(incremental, old);
            fs::create_dir_all(old.join("s")).unwrap();
        },
    );
    // The operator's stdout keeps the detail; the events do not.
    assert!(report.contains("renamed copy"), "{report}");
    let events = fs::read_to_string(lab.sb.home().events_path()).unwrap_or_default();
    assert!(!events.contains("renamed copy"), "{events}");
    assert!(!events.contains("per copy"), "{events}");
    assert!(!events.contains("ferric targets forget"), "{events}");
}

#[test]
#[ignore = "requires removal"]
fn held_cause_counts_come_from_the_structured_causes_not_from_the_text() {
    let lab = lab(1);
    lab.build(0);
    let t = lab.target(0);
    let incremental = t.join("debug/incremental");
    // The dir's own name holds the words of another cause.
    let dir = incremental.join("w-its old name is taken");
    fs::create_dir_all(dir.join("s")).unwrap();
    fs::write(dir.join("s/f"), b"data").unwrap();
    age(&dir, 30);
    let pauses = lab.sb.root.join("pauses-text-cause");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("prune.trim-renamed:{}", pauses.display());
    let mut pruner = prune_cli(&lab, "live", &["--apply"], &[("FERRIC_TEST_PAUSE", &spec)]);
    assert!(reached(&pauses, "prune.trim-renamed"));
    // The aside is swapped for another entry: the cause is "changed".
    let asides = trim_asides(&incremental);
    assert_eq!(asides.len(), 1, "{asides:?}");
    fs::rename(&asides[0], incremental.join("moved-planned-copy")).unwrap();
    fs::create_dir_all(asides[0].join("s")).unwrap();
    fs::write(asides[0].join("s/f"), b"foreign").unwrap();
    go(&pauses, "prune.trim-renamed");
    assert_eq!(pruner.wait(), Some(0), "{}", pruner.stderr());
    match pending_of(&lab, &t) {
        Some(ferric::target::Pending::Sweeping { causes, .. }) => {
            assert_eq!(causes, vec!["changed".to_owned()]);
        }
        other => panic!("no held record: {other:?} {}", prune_out(&lab)),
    }
    write_sweep_config(&lab, 0);
    let report = sweep_with_faults(&lab, "procscan-skip-uninspectable");
    let lines = event_lines(&lab, "prune.incremental_leftover_skipped");
    let line = lines
        .last()
        .unwrap_or_else(|| panic!("no leftover event: {report}"));
    assert!(
        line.contains(
            "\"held_causes\":{\"it is no longer the entry that was seen right after its rename\":1}"
        ),
        "{line}"
    );
    assert!(!line.contains("\"its old name is taken\":"), "{line}");
    // An older record has no structured causes: no counts.
    let home = lab.sb.home();
    let id = lab.id(&t);
    let mut entry = ferric::target::entry(&home, &id).unwrap();
    if let Some(ferric::target::Pending::Sweeping { causes, .. }) = entry.pending.as_mut() {
        causes.clear();
    }
    write_entry(&home, &id, &serde_json::to_vec(&entry).unwrap());
    let report = sweep_with_faults(&lab, "procscan-skip-uninspectable");
    let lines = event_lines(&lab, "prune.incremental_leftover_skipped");
    let line = lines
        .last()
        .unwrap_or_else(|| panic!("no leftover event: {report}"));
    assert!(line.contains("\"held_causes\":null"), "{line}");
}
