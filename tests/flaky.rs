//! Known flaky tests (phase 08): a critical contract, since it changes exit
//! codes. A failure that isn't on a list never exits 0, and a listed test
//! is rerun at most its bound. Fake `cargo` scripts only: they print
//! libtest's output as cargo does (`Running` lines on stderr, each test
//! binary's block on stdout) and answer `cargo metadata`.

mod common;

use std::fs;
use std::path::Path;

use common::Sandbox;

/// The workspace's packages, as `cargo metadata --no-deps` gives them: `w`
/// (a lib and an integration test `it`) and `v` (a lib).
fn metadata(ws: &Path) -> String {
    metadata_rooted(ws, ws)
}

/// As [`metadata`], with `root` as the workspace root cargo reports.
fn metadata_rooted(ws: &Path, root: &Path) -> String {
    let root = root.display();
    let ws = ws.display();
    format!(
        r#"{{"packages":[
{{"name":"w","targets":[
  {{"kind":["lib"],"name":"w","src_path":"{ws}/src/lib.rs"}},
  {{"kind":["test"],"name":"it","src_path":"{ws}/tests/it.rs"}}]}},
{{"name":"v","targets":[
  {{"kind":["lib"],"name":"v","src_path":"{ws}/v/src/lib.rs"}}]}}],
"workspace_root":"{root}","target_directory":"{ws}/target"}}"#
    )
}

/// Shell functions for the fake cargo: `run_bin SRC STEM` (cargo's
/// `Running` line, on stderr), `block TOTAL LINES…` (a binary's block on
/// stdout: `running N tests`, the lines, then its result), and `fail_hint`.
const LIBTEST: &str = r#"
run_bin() { echo "     Running $1 (target/debug/deps/$2)" >&2; }
block() {
  n=$1; shift
  printf '\nrunning %s tests\n' "$n"
  p=0; f=0
  for line in "$@"; do
    echo "$line"
    case "$line" in *"... ok") p=$((p+1));; *"... FAILED") f=$((f+1));; esac
  done
  if [ $f -gt 0 ]; then r=FAILED; else r=ok; fi
  printf '\ntest result: %s. %s passed; %s failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n\n' "$r" "$p" "$f"
}
fail_hint() { echo "error: test failed, to rerun pass \`$1\`" >&2; }
# cargo's closing summary under --no-fail-fast: `error: 1 target failed:`
# (or `N targets failed:`), then one indented line per target.
targets_failed() {
  case "$ARGS" in *" --no-fail-fast "*) ;; *) return;; esac
  if [ $# -gt 1 ]; then echo "error: $# targets failed:" >&2; else echo "error: 1 target failed:" >&2; fi
  for t in "$@"; do echo "    \`$t\`" >&2; done
}
"#;

/// A sandbox whose fake cargo answers `metadata`, logs every other call's
/// arguments (`args: …`), counts the narrowed reruns in `$LOG.reruns`, and
/// then runs `body` (with `$EXACT` set to the narrowed test's name, or
/// empty).
fn sandbox(body: &str) -> Sandbox {
    let script = format!(
        r#"{LIBTEST}
case " $* " in *" metadata "*) cat "$META"; exit 0;; esac
ARGS=" $* "
echo "args: $*" >> "$LOG"
EXACT=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--exact" ]; then EXACT="$a"; fi
  prev="$a"
done
if [ -n "$EXACT" ]; then echo x >> "$LOG.reruns"; fi
{body}
"#
    );
    let sb = Sandbox::new(1, &script);
    fs::create_dir_all(sb.root.join("ws/tests")).unwrap();
    fs::write(sb.root.join("meta.json"), metadata(&sb.root.join("ws"))).unwrap();
    sb
}

/// Writes ferric's own flaky list.
fn list(sb: &Sandbox, entries: &str) {
    fs::write(sb.home().flaky_list(), entries).unwrap();
}

/// `cargo <args>` through the shim, with the metadata file; its exit code
/// and stderr.
fn cargo(sb: &Sandbox, args: &[&str]) -> (Option<i32>, String) {
    let meta = sb.root.join("meta.json");
    let mut run = sb.cargo(args, &[("META", meta.to_str().unwrap())]);
    let code = run.wait();
    (code, run.stderr())
}

fn reruns(sb: &Sandbox) -> usize {
    fs::read_to_string(format!("{}.reruns", sb.log().display()))
        .map(|t| t.lines().count())
        .unwrap_or(0)
}

fn calls(sb: &Sandbox) -> Vec<String> {
    sb.log_lines()
        .into_iter()
        .filter(|l| l.starts_with("args: "))
        .collect()
}

fn events(sb: &Sandbox, kind: &str) -> Vec<serde_json::Value> {
    fs::read_to_string(sb.home().events_path())
        .unwrap_or_default()
        .lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter(|e| e["kind"].as_str() == Some(kind))
        .collect()
}

const ENTRY: &str =
    "[[test]]\npackage = \"w\"\nname = \"tests::flaky\"\nreruns = 2\nreason = \"a race\"\n";

/// A full run with `w`'s lib failing `tests::flaky` (and passing
/// `tests::steady`); a narrowed rerun of it passes from the `pass_from`-th
/// rerun on (0: never).
fn flaky_body(pass_from: usize) -> String {
    format!(
        r#"if [ -n "$EXACT" ]; then
  n=$(wc -l < "$LOG.reruns")
  run_bin "unittests src/lib.rs" w-0123456789abcdef
  if [ {pass_from} -gt 0 ] && [ "$n" -ge {pass_from} ]; then
    block 1 "test $EXACT ... ok"; exit 0
  fi
  block 1 "test $EXACT ... FAILED"; fail_hint --lib; targets_failed --lib; exit 101
fi
run_bin "unittests src/lib.rs" w-0123456789abcdef
block 2 "test tests::steady ... ok" "test tests::flaky ... FAILED"
fail_hint --lib
targets_failed --lib
exit 101"#
    )
}

#[test]
fn a_listed_failure_that_passes_on_a_rerun_exits_0_and_is_reported() {
    let sb = sandbox(&flaky_body(1));
    list(&sb, ENTRY);
    let (code, stderr) = cargo(&sb, &["test", "--no-fail-fast"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(reruns(&sb), 1);
    assert!(
        stderr.contains(
            "ferric: known flaky test w::tests::flaky failed, passed on rerun 1/2 (a race)"
        ),
        "{stderr}"
    );
    let rerun = &calls(&sb)[1];
    assert!(
        rerun.contains("-p w --lib -- --exact tests::flaky"),
        "{rerun}"
    );
    let reported = events(&sb, "flake.rerun");
    assert_eq!(reported.len(), 1);
    assert_eq!(reported[0]["passed"], true);
    assert_eq!(reported[0]["attempts"], 1);
}

#[test]
fn a_listed_failure_that_fails_every_rerun_exits_101_within_its_bound() {
    let sb = sandbox(&flaky_body(0));
    list(&sb, ENTRY);
    let (code, stderr) = cargo(&sb, &["test", "--no-fail-fast"]);
    assert_eq!(code, Some(101), "{stderr}");
    assert_eq!(reruns(&sb), 2, "the bound is 2 reruns");
    assert!(stderr.contains("failed all 2 reruns"), "{stderr}");
    assert_eq!(events(&sb, "flake.rerun")[0]["passed"], false);
}

#[test]
fn an_unlisted_failure_beside_a_listed_one_is_never_rerun() {
    let sb = sandbox(
        r#"run_bin "unittests src/lib.rs" w-0123456789abcdef
block 2 "test tests::flaky ... FAILED" "test tests::other ... FAILED"
fail_hint --lib
targets_failed --lib
exit 101"#,
    );
    list(&sb, ENTRY);
    let (code, stderr) = cargo(&sb, &["test", "--no-fail-fast"]);
    assert_eq!(code, Some(101), "{stderr}");
    assert_eq!(reruns(&sb), 0);
    assert!(stderr.contains("isn't a known flaky test"), "{stderr}");
}

#[test]
fn the_same_name_in_another_package_is_not_the_listed_test() {
    // `v`'s `tests::flaky` failed; only `w`'s is listed: no rerun.
    let sb = sandbox(
        r#"run_bin "unittests src/lib.rs" w-0123456789abcdef
block 1 "test tests::flaky ... ok"
run_bin "unittests v/src/lib.rs" v-0123456789abcdef
block 1 "test tests::flaky ... FAILED"
fail_hint "-p v --lib"
targets_failed "-p v --lib"
exit 101"#,
    );
    list(&sb, ENTRY);
    let (code, stderr) = cargo(&sb, &["test", "--no-fail-fast"]);
    assert_eq!(code, Some(101), "{stderr}");
    assert_eq!(reruns(&sb), 0);
}

#[test]
fn a_crashed_binary_beside_a_listed_failure_keeps_the_failure() {
    // `it` was killed by a signal: no block, no result line.
    let sb = sandbox(
        r#"run_bin "unittests src/lib.rs" w-0123456789abcdef
block 1 "test tests::flaky ... FAILED"
fail_hint --lib
run_bin "tests/it.rs" it-0123456789abcdef
echo "error: test failed, to rerun pass \`--test it\`" >&2
echo "Caused by:" >&2
echo "  process didn't exit successfully: \`target/debug/deps/it-0123456789abcdef\` (signal: 9)" >&2
targets_failed --lib "--test it"
exit 101"#,
    );
    list(&sb, ENTRY);
    let (code, stderr) = cargo(&sb, &["test", "--no-fail-fast"]);
    assert_eq!(code, Some(101), "{stderr}");
    assert_eq!(reruns(&sb), 0);
}

#[test]
fn a_compile_error_beside_a_listed_failure_keeps_the_failure() {
    let sb = sandbox(
        r#"run_bin "unittests src/lib.rs" w-0123456789abcdef
block 1 "test tests::flaky ... FAILED"
fail_hint --lib
echo "error[E0308]: mismatched types" >&2
echo "error: could not compile \`v\` (lib test) due to 1 previous error" >&2
exit 101"#,
    );
    list(&sb, ENTRY);
    let (code, stderr) = cargo(&sb, &["test", "--no-fail-fast"]);
    assert_eq!(code, Some(101), "{stderr}");
    assert_eq!(reruns(&sb), 0);
}

#[test]
fn quiet_output_is_never_complete() {
    // `-q`: no per-test lines, so the result can't be reconciled.
    let sb = sandbox(
        r#"run_bin "unittests src/lib.rs" w-0123456789abcdef
printf '\nrunning 1 test\nF\nfailures:\n    tests::flaky\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n'
fail_hint --lib
exit 101"#,
    );
    list(&sb, ENTRY);
    let (code, stderr) = cargo(&sb, &["test", "--no-fail-fast", "-q"]);
    assert_eq!(code, Some(101), "{stderr}");
    assert_eq!(reruns(&sb), 0);
}

#[test]
fn a_rerun_keeps_the_profile_and_features() {
    let sb = sandbox(&flaky_body(1));
    list(&sb, ENTRY);
    let (code, stderr) = cargo(
        &sb,
        &[
            "test",
            "--release",
            "--features",
            "x",
            "--no-fail-fast",
            "--",
            "--test-threads=1",
            "tests::",
        ],
    );
    assert_eq!(code, Some(0), "{stderr}");
    let rerun = &calls(&sb)[1];
    assert!(
        rerun.contains("test --release --features x --no-fail-fast -p w --lib -- --test-threads=1 --exact tests::flaky"),
        "{rerun}"
    );
}

#[test]
fn without_no_fail_fast_the_whole_command_runs_again_and_its_result_is_final() {
    // The original stops at its first failing binary; once the flaky test
    // passes, the original runs once more: here it passes.
    let sb = sandbox(
        r#"if [ -n "$EXACT" ]; then
  run_bin "unittests src/lib.rs" w-0123456789abcdef
  block 1 "test $EXACT ... ok"; exit 0
fi
if [ -e "$LOG.second" ]; then
  run_bin "unittests src/lib.rs" w-0123456789abcdef
  block 1 "test tests::flaky ... ok"
  run_bin "tests/it.rs" it-0123456789abcdef
  block 1 "test rest ... ok"
  exit 0
fi
: > "$LOG.second"
run_bin "unittests src/lib.rs" w-0123456789abcdef
block 1 "test tests::flaky ... FAILED"
fail_hint --lib
exit 101"#,
    );
    list(&sb, ENTRY);
    let (code, stderr) = cargo(&sb, &["test"]);
    assert_eq!(code, Some(0), "{stderr}");
    let calls = calls(&sb);
    assert_eq!(calls.len(), 3, "{calls:?}");
    assert_eq!(calls[0], calls[2], "the original command, once more");
    assert!(
        stderr.contains("running the command again for the rest"),
        "{stderr}"
    );
}

#[test]
fn without_a_list_nothing_is_rerun() {
    let sb = sandbox(&flaky_body(1));
    let (code, stderr) = cargo(&sb, &["test", "--no-fail-fast"]);
    assert_eq!(code, Some(101), "{stderr}");
    assert_eq!(reruns(&sb), 0);
}

#[test]
fn the_streams_pair_by_position_not_by_arrival() {
    // Two pipes have no common order: all of stdout may be read before any
    // of stderr. The k-th block still belongs to the k-th binary.
    let mut parser = ferric::flaky::Parser::default();
    for line in [
        "running 1 test",
        "test tests::flaky ... ok",
        "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out",
        "running 1 test",
        "test tests::flaky ... FAILED",
        "test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out",
    ] {
        parser.feed_out(line);
    }
    for line in [
        "     Running unittests src/lib.rs (target/debug/deps/w-0123456789abcdef)",
        "     Running unittests v/src/lib.rs (target/debug/deps/v-0123456789abcdef)",
        "error: test failed, to rerun pass `-p v --lib`",
    ] {
        parser.feed_err(line);
    }
    let failures = parser.finish().failures().unwrap();
    assert_eq!(failures.len(), 1);
    assert_eq!(failures[0].src, "v/src/lib.rs", "the failure is v's");

    // One binary more than blocks: never paired, never rerun.
    let mut parser = ferric::flaky::Parser::default();
    parser.feed_err("     Running unittests src/lib.rs (target/debug/deps/w-0123456789abcdef)");
    parser.feed_err("     Running unittests v/src/lib.rs (target/debug/deps/v-0123456789abcdef)");
    parser.feed_out("running 1 test");
    parser.feed_out("test tests::flaky ... FAILED");
    parser
        .feed_out("test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out");
    assert!(matches!(
        parser.finish().failures(),
        Err(ferric::flaky::Incomplete::Unpaired(_))
    ));
}

#[test]
fn a_rerun_that_fails_in_another_way_ends_the_reruns() {
    // The first rerun hits a compile error (not a plain failure of the
    // test): no further rerun, though a later one would pass.
    let sb = sandbox(
        r#"if [ -n "$EXACT" ]; then
  n=$(wc -l < "$LOG.reruns")
  if [ "$n" -ge 2 ]; then
    run_bin "unittests src/lib.rs" w-0123456789abcdef
    block 1 "test $EXACT ... ok"; exit 0
  fi
  echo "error[E0425]: cannot find value \`x\` in this scope" >&2
  echo "error: could not compile \`w\` (lib test) due to 1 previous error" >&2
  exit 101
fi
run_bin "unittests src/lib.rs" w-0123456789abcdef
block 1 "test tests::flaky ... FAILED"
fail_hint --lib
targets_failed --lib
exit 101"#,
    );
    list(&sb, ENTRY);
    let (code, stderr) = cargo(&sb, &["test", "--no-fail-fast"]);
    assert_eq!(code, Some(101), "{stderr}");
    assert_eq!(
        reruns(&sb),
        1,
        "no rerun after one that failed in another way"
    );
    assert!(stderr.contains("failed in another way"), "{stderr}");
    assert_eq!(events(&sb, "flake.rerun")[0]["passed"], false);
}

#[test]
fn listed_failures_in_two_binaries_are_each_rerun() {
    // cargo's `2 targets failed:` summary; both listed tests pass on rerun.
    let sb = sandbox(
        r#"if [ -n "$EXACT" ]; then
  case "$ARGS" in
    *" --test it "*) run_bin "tests/it.rs" it-0123456789abcdef;;
    *) run_bin "unittests src/lib.rs" w-0123456789abcdef;;
  esac
  block 1 "test $EXACT ... ok"; exit 0
fi
run_bin "unittests src/lib.rs" w-0123456789abcdef
block 1 "test tests::flaky ... FAILED"
fail_hint --lib
run_bin "tests/it.rs" it-0123456789abcdef
block 2 "test slow ... FAILED" "test fast ... ok"
fail_hint "--test it"
targets_failed --lib "--test it"
exit 101"#,
    );
    list(
        &sb,
        &format!("{ENTRY}[[test]]\npackage = \"w\"\nname = \"slow\"\nreruns = 1\n"),
    );
    let (code, stderr) = cargo(&sb, &["test", "--no-fail-fast"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(reruns(&sb), 2);
    let calls = calls(&sb);
    assert!(
        calls
            .iter()
            .any(|c| c.contains("-p w --lib -- --exact tests::flaky")),
        "{calls:?}"
    );
    assert!(
        calls
            .iter()
            .any(|c| c.contains("-p w --test it -- --exact slow")),
        "{calls:?}"
    );
}

#[test]
fn an_attached_package_option_is_removed_when_narrowing() {
    // `-pv` selects package v: the rerun selects only the failing test's
    // package and target.
    let target = ferric::flaky::Target {
        package: "w".to_owned(),
        kind: "lib".to_owned(),
        name: "w".to_owned(),
        src_path: "src/lib.rs".into(),
    };
    let args: Vec<std::ffi::OsString> = [
        "test",
        "-pv",
        "-Ffoo",
        "-j8",
        "-rpa",
        "-rp=c",
        "-vp",
        "b",
        "--no-fail-fast",
    ]
    .into_iter()
    .map(Into::into)
    .collect();
    let narrowed = ferric::flaky::narrow(&args, &target, "tests::flaky").unwrap();
    let text: Vec<String> = narrowed
        .iter()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert_eq!(
        text,
        [
            "test",
            "-Ffoo",
            "-j8",
            "-r",
            "-r",
            "-v",
            "--no-fail-fast",
            "-p",
            "w",
            "--lib",
            "--",
            "--exact",
            "tests::flaky"
        ]
    );
}

#[test]
fn a_workspace_list_applies_only_to_the_workspace_cargo_names() {
    // The workspace has no `.git` (so its build passes through), and its
    // own `.ferric/flaky.toml` lists the test: it applies.
    let sb = sandbox(&flaky_body(1));
    fs::create_dir_all(sb.root.join("ws/.ferric")).unwrap();
    fs::write(sb.root.join("ws/.ferric/flaky.toml"), ENTRY).unwrap();
    let (code, stderr) = cargo(&sb, &["test", "--no-fail-fast"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(reruns(&sb), 1);

    // cargo names a nested workspace (no list) for this build: the list of
    // the directory above it never allows a rerun.
    let sb = sandbox(&flaky_body(1));
    fs::create_dir_all(sb.root.join("ws/.ferric")).unwrap();
    fs::write(sb.root.join("ws/.ferric/flaky.toml"), ENTRY).unwrap();
    fs::create_dir_all(sb.root.join("ws/inner")).unwrap();
    fs::write(
        sb.root.join("meta.json"),
        metadata_rooted(&sb.root.join("ws"), &sb.root.join("ws/inner")),
    )
    .unwrap();
    let (code, stderr) = cargo(&sb, &["test", "--no-fail-fast"]);
    assert_eq!(code, Some(101), "{stderr}");
    assert_eq!(reruns(&sb), 0);
    assert!(stderr.contains("isn't a known flaky test"), "{stderr}");
}

#[test]
fn a_should_panic_test_is_named_without_its_marker() {
    // libtest prints `test tests::boom - should panic ... FAILED`; the list
    // names the test `tests::boom`.
    let mut parser = ferric::flaky::Parser::default();
    parser.feed_err("     Running unittests src/lib.rs (target/debug/deps/w-0123456789abcdef)");
    parser.feed_out("running 1 test");
    parser.feed_out("test tests::boom - should panic ... FAILED");
    parser
        .feed_out("test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out");
    parser.feed_err("error: test failed, to rerun pass `--lib`");
    let failures = parser.finish().failures().unwrap();
    assert_eq!(failures[0].name, "tests::boom");
}

#[test]
fn an_excluded_package_with_its_own_list_is_captured_and_rerun() {
    // A parent directory's `[workspace]` (no list) would be found first by
    // walking up; cargo names the package itself as its workspace (the
    // parent excludes it), and the package's own list applies.
    let sb = sandbox(&flaky_body(1));
    fs::write(
        sb.root.join("Cargo.toml"),
        "[workspace]\nmembers = []\nexclude = [\"ws\"]\n",
    )
    .unwrap();
    fs::create_dir_all(sb.root.join("ws/.ferric")).unwrap();
    fs::write(sb.root.join("ws/.ferric/flaky.toml"), ENTRY).unwrap();
    let (code, stderr) = cargo(&sb, &["test", "--no-fail-fast"]);
    assert_eq!(code, Some(0), "{stderr}");
    assert_eq!(reruns(&sb), 1);
}
