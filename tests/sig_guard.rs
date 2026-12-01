//! The signal guard (a critical contract, after the 2026-11-16 `kill(-1)`
//! incident). These tests never send a signal: they call only
//! the guard's pure checks, probe real children with signal 0 (which sends
//! nothing), and scan the source.

use std::path::{Path, PathBuf};

use ferric::sig::{ChildGroup, check_group, check_pid, kill_own_child};

#[test]
fn the_guard_refuses_every_unsafe_target() {
    for pid in [i32::MIN, -12_345, -1, 0, 1] {
        assert!(check_pid(pid).is_err(), "pid {pid} passed");
        assert!(check_group(pid).is_err(), "group {pid} passed");
    }
    let me = i32::try_from(std::process::id()).unwrap();
    // SAFETY: getppid, getpgrp and getpgid have no pointer arguments.
    let (parent, group, parent_group) = unsafe {
        (
            libc::getppid(),
            libc::getpgrp(),
            libc::getpgid(libc::getppid()),
        )
    };
    assert!(check_pid(me).is_err(), "its own pid passed");
    assert!(check_pid(parent).is_err(), "its parent passed");
    assert!(check_group(me).is_err(), "its own pid as a group passed");
    assert!(check_group(group).is_err(), "its own group passed");
    assert!(
        check_group(parent_group).is_err(),
        "its parent's group passed"
    );
    assert!(check_group(parent).is_err(), "its parent as a group passed");
}

#[test]
fn a_real_child_and_the_group_made_for_it_pass() {
    // A real child, in a group made for it: signal 0 sends nothing.
    let mut child = ChildGroup::spawn(
        std::process::Command::new("/bin/cat").stdin(std::process::Stdio::piped()),
    )
    .unwrap();
    let pid = child.pgid();
    assert_eq!(Some(pid), ferric::procinfo::pgid(pid), "not its own group");
    assert!(check_pid(pid).is_ok() && check_group(pid).is_ok());
    assert!(kill_own_child(pid, 0).is_ok());
    assert!(child.signal_leader(0).is_ok());
    assert!(child.signal(0).is_ok());
    assert!(child.exited().unwrap().is_none(), "it runs");
    drop(child.take_stdin());
    child.wait().unwrap();
}

#[test]
fn only_an_unreaped_child_of_this_process_passes() {
    // Every probe here is signal 0 (nothing is sent), to real processes:
    // ferric's parent, a grandchild, and a child before and after its reap.
    // SAFETY: getppid has no arguments.
    let parent = unsafe { libc::getppid() };
    assert!(kill_own_child(parent, 0).is_err(), "its parent passed");
    assert!(
        ferric::sig::check_own_child(parent).is_err(),
        "its parent passed"
    );

    // A grandchild: a real process of this user that isn't its child. It
    // reads the shell's stdin (fd 3: a background job's own stdin is
    // /dev/null), so it ends on its own when the test closes that pipe.
    let mut shell = std::process::Command::new("/bin/sh")
        .args(["-c", "exec 3<&0; /bin/cat <&3 & exec 3<&-; echo $!; wait"])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    std::io::BufRead::read_line(
        &mut std::io::BufReader::new(shell.stdout.take().unwrap()),
        &mut line,
    )
    .unwrap();
    let grandchild: i32 = line.trim().parse().unwrap();
    let shell_pid = i32::try_from(shell.id()).unwrap();
    assert_eq!(
        ferric::procinfo::parent(grandchild),
        Some(shell_pid),
        "not the shell's live child"
    );
    assert!(ferric::sig::check_own_child(grandchild).is_err());
    let refused = kill_own_child(grandchild, 0).unwrap_err();
    assert_eq!(refused.kind(), std::io::ErrorKind::PermissionDenied);
    drop(shell.stdin.take());

    // A child that exited: still unreaped (a zombie), it passes; reaped, it
    // is refused, and so is its group.
    let mut group =
        ChildGroup::spawn(std::process::Command::new("/bin/sh").args(["-c", "exit 3"])).unwrap();
    let pid = group.pgid();
    let status = loop {
        if let Some(status) = group.exited().unwrap() {
            break status;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    };
    assert_eq!(status.code(), Some(3), "{status:?}");
    assert!(
        kill_own_child(pid, 0).is_ok(),
        "an unreaped zombie was refused"
    );
    assert!(ferric::sig::check_own_child(pid).is_ok());
    assert_eq!(group.wait().unwrap().code(), Some(3));
    // The handle recorded its own reap: it refuses every send after it,
    // whatever process may hold the pid by then.
    assert!(group.is_reaped());
    for refused in [
        kill_own_child(pid, 0),
        group.signal(0),
        group.signal_leader(0),
    ] {
        assert_eq!(
            refused.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied,
            "a reaped child passed"
        );
    }
    assert!(group.exited().is_err(), "a reaped leader read as unreaped");
    shell.wait().unwrap();
}

#[test]
fn a_session_child_leads_its_own_session_and_group() {
    let mut child = ChildGroup::spawn_session(
        std::process::Command::new("/bin/cat").stdin(std::process::Stdio::piped()),
    )
    .unwrap();
    let pid = child.pgid();
    assert_eq!(ferric::procinfo::pgid(pid), Some(pid));
    assert_eq!(ferric::procinfo::sid(pid), Some(pid));
    drop(child.take_stdin());
    child.wait().unwrap();
}

#[test]
fn probes_still_see_live_processes_the_guard_never_signals() {
    // A liveness probe sends nothing (signal 0): ferric's own process and
    // its parent are refused as signal targets, but they are alive, and a
    // probe must say so (a prune's in-use scan relies on it). Only these two
    // real, live pids are probed.
    let me = i32::try_from(std::process::id()).unwrap();
    // SAFETY: getppid has no arguments.
    let parent = unsafe { libc::getppid() };
    assert!(check_pid(me).is_err() && ferric::sig::exists(me));
    assert!(check_pid(parent).is_err() && ferric::sig::exists(parent));
    assert!(ferric::procinfo::alive(me) && ferric::procinfo::alive(parent));
}

// The source scan: no code but `src/sig.rs` may send a signal.

/// Identifiers that only `src/sig.rs` may name: the signal system calls and
/// their wrappers in any crate, other kernel ways to send a signal, the raw
/// `syscall`, and `kill` itself (a `libc::kill`, a `Child::kill` or any
/// method or import of that name).
// sig-guard: exempt begin (matcher data: the names the scan looks for)
const FORBIDDEN_IDENTS: &[&str] = &[
    "kill",
    "killpg",
    "raise",
    "pthread_kill",
    "sigqueue",
    "tkill",
    "tgkill",
    "syscall",
    "SYS_kill",
    "SYS_tkill",
    "SYS_tgkill",
    "SYS_rt_sigqueueinfo",
    "SYS_rt_tgsigqueueinfo",
    "SYS_pidfd_send_signal",
    "pidfd_send_signal",
    "proc_signal_with_audittoken",
    "proc_terminate",
    "TIOCSIG",
    "F_SETOWN",
    "F_SETOWN_EX",
    "F_SETSIG",
    "kill_process",
    "kill_process_group",
    "kill_current_process_group",
    "rustix",
    "nix",
];
// sig-guard: exempt end

/// The code with comments removed and each string literal's content
/// blanked (newlines kept, so line numbers stay), and each string's line
/// and content. The code in a doc comment's fenced block (any block but
/// `text`) stays code: a doc example is code too.
fn lex(text: &str) -> (String, Vec<(usize, String)>) {
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let ident = |c: char| c.is_alphanumeric() || c == '_';
    let mut code = String::with_capacity(text.len());
    let mut strings = Vec::new();
    let mut line = 1;
    // In a doc comment's fenced block: `Some(true)` for code, `Some(false)`
    // for a `text` block.
    let mut fence: Option<bool> = None;
    let mut i = 0;
    while i < n {
        let c = chars[i];
        let next = chars.get(i + 1).copied();
        if c == '/' && next == Some('/') {
            let start = i;
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            let comment: String = chars[start..i].iter().collect();
            let doc = comment
                .strip_prefix("///")
                .filter(|rest| !rest.starts_with('/'))
                .or_else(|| comment.strip_prefix("//!"));
            if let Some(doc) = doc {
                let body = doc.trim();
                if let Some(lang) = body.strip_prefix("```") {
                    fence = match fence {
                        Some(_) => None,
                        None => Some(lang.trim() != "text"),
                    };
                } else if fence == Some(true) {
                    code.push_str(doc);
                }
            }
            continue;
        }
        if c == '/' && next == Some('*') {
            // A doc block (`/** … */`, `/*! … */`): the code in its fenced
            // blocks stays code, as in a line doc comment.
            let start = i;
            let doc_block = (chars.get(i + 2) == Some(&'*')
                && !matches!(chars.get(i + 3), Some('*' | '/')))
                || chars.get(i + 2) == Some(&'!');
            let mut depth = 0;
            while i < n {
                if chars[i] == '/' && chars.get(i + 1) == Some(&'*') {
                    depth += 1;
                    i += 2;
                } else if chars[i] == '*' && chars.get(i + 1) == Some(&'/') {
                    depth -= 1;
                    i += 2;
                    if depth == 0 {
                        break;
                    }
                } else {
                    if chars[i] == '\n' {
                        line += 1;
                        code.push('\n');
                    }
                    i += 1;
                }
            }
            if doc_block {
                let body: String = chars[start + 3..i.saturating_sub(2).max(start + 3)]
                    .iter()
                    .collect();
                let mut block_fence: Option<bool> = None;
                for doc_line in body.lines() {
                    let rest = doc_line.trim_start();
                    let rest = rest.strip_prefix('*').unwrap_or(rest);
                    if let Some(lang) = rest.trim().strip_prefix("```") {
                        block_fence = match block_fence {
                            Some(_) => None,
                            None => Some(lang.trim() != "text"),
                        };
                    } else if block_fence == Some(true) {
                        code.push(' ');
                        code.push_str(rest);
                    }
                }
            }
            code.push(' ');
            continue;
        }
        // A raw string (`r"…"`, `r#"…"#`, `br#"…"#`, `cr"…"`), where `r`
        // starts a token; `r#name` (a raw identifier) falls through.
        let starts = i == 0
            || !ident(chars[i - 1])
            || (matches!(chars[i - 1], 'b' | 'c') && (i < 2 || !ident(chars[i - 2])));
        if c == 'r' && starts {
            let mut j = i + 1;
            let mut hashes = 0;
            while j < n && chars[j] == '#' {
                hashes += 1;
                j += 1;
            }
            if j < n && chars[j] == '"' {
                let at = line;
                let mut content = String::new();
                j += 1;
                while j < n {
                    if chars[j] == '"' && (0..hashes).all(|k| chars.get(j + 1 + k) == Some(&'#')) {
                        j += 1 + hashes;
                        break;
                    }
                    if chars[j] == '\n' {
                        line += 1;
                        code.push('\n');
                    }
                    content.push(chars[j]);
                    j += 1;
                }
                strings.push((at, content));
                code.push_str(" \"\" ");
                i = j;
                continue;
            }
        }
        if c == '"' {
            let at = line;
            let mut content = String::new();
            let mut j = i + 1;
            while j < n && chars[j] != '"' {
                if chars[j] == '\\' && j + 1 < n {
                    content.push(chars[j]);
                    j += 1;
                }
                if chars[j] == '\n' {
                    line += 1;
                    code.push('\n');
                }
                content.push(chars[j]);
                j += 1;
            }
            strings.push((at, content));
            code.push_str(" \"\" ");
            i = j + 1;
            continue;
        }
        if c == '\'' {
            // A char literal ('x', '\n', '\'', '\u{…}'), not a lifetime.
            if next == Some('\\') {
                let mut j = i + 3;
                while j < n && chars[j] != '\'' {
                    j += 1;
                }
                code.push_str(" ' ");
                i = j + 1;
                continue;
            }
            if chars.get(i + 2) == Some(&'\'') {
                code.push_str(" ' ");
                i += 3;
                continue;
            }
        }
        if c == '\n' {
            line += 1;
        }
        code.push(c);
        i += 1;
    }
    (code, strings)
}

/// The tokens of lexed code: identifiers, and single punctuation marks,
/// each with its line.
fn tokens(code: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    for (n, line) in code.lines().enumerate() {
        let mut word = String::new();
        for c in line.chars().chain([' ']) {
            if c.is_alphanumeric() || c == '_' {
                word.push(c);
                continue;
            }
            if !word.is_empty() {
                out.push((n + 1, std::mem::take(&mut word)));
            }
            if !c.is_whitespace() {
                out.push((n + 1, c.to_string()));
            }
        }
    }
    out
}

/// Whether a string literal runs a kill command, in a shell, Perl or
/// Python script, or by a program path: `kill`, `pkill`, `killall`, `xargs
/// kill`, `os.kill`, `kill(…)`, or `kill` followed by an option, a pid, a
/// variable, a command substitution or a signal name. English such as
/// "kill holder" or "a kill error" is not a command.
// sig-guard: exempt begin (matcher data: the command forms it looks for)
fn kill_command(text: &str) -> bool {
    let lower = text.to_lowercase();
    if [
        "kill(",
        "kill `",
        "kill $(",
        "xargs kill",
        "os.kill",
        "process.kill",
    ]
    .iter()
    .any(|form| lower.contains(form))
    {
        return true;
    }
    let words: Vec<&str> = text
        .split(|c: char| c.is_whitespace() || ";&|()`'\"{}<>,=".contains(c))
        .filter(|w| !w.is_empty())
        .collect();
    let base = |w: &str| w.rsplit('/').next().unwrap_or(w).to_owned();
    if words.len() == 1 && base(words[0]) == "kill" {
        return true;
    }
    let signal_name = |w: &str| {
        w.starts_with(['-', '$', '%'])
            || w.starts_with(|c: char| c.is_ascii_digit())
            || w.starts_with("SIG")
            || (w.len() > 1
                && w.chars()
                    .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()))
    };
    words
        .iter()
        .enumerate()
        .any(|(i, w)| match base(w).as_str() {
            "pkill" | "killall" => true,
            "kill" => words.get(i + 1).is_some_and(|next| signal_name(next)),
            _ => false,
        })
}
// sig-guard: exempt end

/// The line ranges (inclusive) between `// sig-guard: exempt begin` and
/// `// sig-guard: exempt end` markers: only this file has them, around its
/// matcher data and its fixtures. A begin without an end fails.
fn exempt_ranges(text: &str) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut open = None;
    for (n, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.starts_with("// sig-guard: exempt begin") {
            assert!(open.is_none(), "nested exempt region at line {}", n + 1);
            open = Some(n + 1);
        } else if line == "// sig-guard: exempt end" {
            ranges.push((open.take().expect("an exempt end without a begin"), n + 1));
        }
    }
    assert!(open.is_none(), "an exempt region is never ended");
    ranges
}

/// Each place in `text` that could send a signal outside `src/sig.rs`.
/// String literals on the lines of `exempt` (this file's matcher data and
/// fixtures only) are not checked; its code always is.
fn violations(text: &str, exempt: &[(usize, usize)]) -> Vec<String> {
    let (code, literals) = lex(text);
    let tokens = tokens(&code);
    let mut found = Vec::new();
    for (line, word) in &tokens {
        if FORBIDDEN_IDENTS.contains(&word.as_str()) {
            found.push(format!("{line}: `{word}`"));
        }
    }
    // A `use` or `extern crate` statement that globs `libc` or renames it
    // (or anything in it): a later bare name could then reach libc.
    for (k, (line, word)) in tokens.iter().enumerate() {
        let start = word == "use" || (word == "crate" && k > 0 && tokens[k - 1].1 == "extern");
        if !start {
            continue;
        }
        let statement: Vec<&str> = tokens[k + 1..]
            .iter()
            .map(|(_, t)| t.as_str())
            .take_while(|t| *t != ";")
            .collect();
        if statement.contains(&"libc") && (statement.contains(&"*") || statement.contains(&"as")) {
            found.push(format!(
                "{line}: `libc` by glob or alias: {}",
                statement.join(" ")
            ));
        }
    }
    for (at, text) in literals {
        if exempt.iter().any(|&(a, b)| (a..=b).contains(&at)) {
            continue;
        }
        let name = text.trim().trim_end_matches("\\0");
        if FORBIDDEN_IDENTS.contains(&name) {
            found.push(format!("{at}: a signal call's name: {text:?}"));
        } else if kill_command(&text) {
            found.push(format!("{at}: a kill command: {text:?}"));
        }
    }
    found
}

/// Every `.rs` file under `dir`, nested modules included.
fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn the_scan_finds_every_form_of_a_signal_call() {
    // Pure text: nothing here runs.
    // sig-guard: exempt begin (fixtures: text that is never run)
    let caught = [
        "fn f() { unsafe { libc::kill(pid, 9); } }",
        "fn f() { unsafe { libc :: kill\n (pid, 9); } }",
        "use libc::kill as k; fn f() { unsafe { k(pid, 9) }; }",
        "use libc::{getpid, killpg}; fn f() {}",
        "use libc::*; fn f() { unsafe { other(1, 9) }; }",
        "use libc::{c_int, *}; fn f() {}",
        "use libc::{c_int, self as c}; fn f() {}",
        "use {libc as c}; fn f() {}",
        "use libc as c; fn f() {}",
        "pub use libc::{c_int as int, getpid}; fn f() {}",
        "extern crate libc as c; fn f() {}",
        "fn f(child: &mut std::process::Child) { let _ = child.kill(); }",
        "fn f(c: &mut Child) { let _ = std::process::Child::kill(c); }",
        "fn f() { unsafe { libc::syscall(libc::SYS_kill, 2, 9) }; }",
        "fn f() { unsafe { libc::syscall(129, 2, 9) }; }",
        "fn f() { unsafe { libc::syscall(libc::SYS_pidfd_send_signal, fd, 9, 0, 0) }; }",
        "fn f() { let _ = rustix::process::kill_process(p, s); }",
        "fn f() { let _ = nix::sys::signal::kill(p, s); }",
        "mod inner { mod deeper { fn f() { unsafe { libc::raise(9); } } } }",
        "unsafe extern \"C\" { fn proc_signal_with_audittoken(t: *mut u8, s: i32) -> i32; }",
        "unsafe extern \"C\" { #[link_name = \"killpg\"] fn tidy(g: i32, s: i32) -> i32; }",
        "fn f() { let p = unsafe { libc::dlsym(h, c\"kill\".as_ptr()) }; }",
        "fn f() { unsafe { libc::ioctl(fd, libc::TIOCSIG, 9) }; }",
        "fn f() { unsafe { libc::fcntl(fd, libc::F_SETOWN, 2) }; }",
        "fn f() { unsafe { proc_terminate(2, &mut s) }; }",
        "fn f() { unsafe { libc::pthread_kill(t, 9); libc::sigqueue(p, 9, v) }; }",
        "fn f() { unsafe { r#kill(2, 9) }; }",
        "fn f() { Command::new(\"/bin/kill\").arg(\"-9\"); }",
        "fn f() { Command::new(\"pkill\").arg(\"cargo\"); }",
        "fn f() { Command::new(\"sh\").args([\"-c\", \"sleep 1; kill -9 $PID\"]); }",
        "fn f() { Command::new(\"sh\").args([\"-c\", r#\"killall cargo\"#]); }",
        "fn f() { Command::new(\"sh\").args([\"-c\", \"kill `cat pidfile`\"]); }",
        "fn f() { Command::new(\"sh\").args([\"-c\", \"pgrep x | xargs kill\"]); }",
        "fn f() { Command::new(\"perl\").args([\"-e\", \"kill 'TERM', $pid\"]); }",
        "fn f() { Command::new(\"perl\").args([\"-e\", \"kill TERM => 42\"]); }",
        "fn f() { Command::new(\"python3\").args([\"-c\", \"import os; os.kill(42, 9)\"]); }",
        "fn f() { let s = \"a // b\"; unsafe { libc::kill(2, 9) }; }",
        "fn f() { let c = '\"'; unsafe { libc::kill(2, 9) }; }",
        "fn f() { /* a */ unsafe { libc::kill(2, 9) }; }",
        "/// ```\n/// unsafe { libc::kill(2, 9) };\n/// ```\nfn f() {}",
        "//! ```rust\n//! child.kill().unwrap();\n//! ```\nfn f() {}",
        "/**\n * ```\n * unsafe { libc::kill(2, 9) };\n * ```\n */\nfn f() {}",
        "/*!\n```\nlet _ = child.kill();\n```\n*/\nfn f() {}",
    ];
    // sig-guard: exempt end
    for sample in caught {
        assert!(!violations(sample, &[]).is_empty(), "missed: {sample}");
    }
    // sig-guard: exempt begin (fixtures: text that is never run)
    let clean = [
        "// libc::kill(2, 9) in a comment\nfn f() {}",
        "/* libc::kill(2, 9) /* nested */ still a comment */ fn f() {}",
        "/// ```text\n/// kill(2, 9) is never run\n/// ```\nfn f() {}",
        "/**\n * ```text\n * kill(2, 9) is never run\n * ```\n */\nfn f() {}",
        "/** A doc block with no code. */\nfn f() {}",
        "fn f() { let _ = ferric::sig::kill_child(&mut c); }",
        "fn f() { let _ = ferric::sig::kill_own_child(p, 15); }",
        "fn f() { let _ = group.signal(9); let _ = ferric::procinfo::signal(&id, 9); }",
        "fn f() { trace(\"holder-kill-error\"); expect(\"kill holder\"); }",
        "fn f() { log(\"a kill error let the lease go\"); log(\"watchdog.kill\"); }",
        "fn f<'a>(x: &'a str) -> &'a str { x }",
        "use libc::c_int; use std::io::Write as _; fn f() { let _ = libc::getppid(); }",
    ];
    // sig-guard: exempt end
    for sample in clean {
        let found = violations(sample, &[]);
        assert!(found.is_empty(), "flagged: {sample}: {found:?}");
    }
}

#[test]
fn no_code_but_src_sig_names_a_signal_call() {
    // Every `.rs` file of the crate: its library and binary, nested
    // modules, the tests and their shared code, local scratch tests (Cargo
    // builds them too), and this file's own code. Only `src/sig.rs` is
    // exempt, and the string literals in this file's marked regions (its
    // matcher data and the self-test's fixtures).
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    for dir in ["src", "tests", "examples", "benches"] {
        rust_files(&root.join(dir), &mut files);
    }
    files.push(root.join("build.rs"));
    let this = root.join("tests/sig_guard.rs");
    let mut found = Vec::new();
    let mut scanned = 0;
    for path in files {
        if path == root.join("src/sig.rs") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        scanned += 1;
        // Only this file has exempt regions: exactly its five (the names,
        // the command forms, the two fixture lists, the manifest names).
        let exempt = if path == this {
            let ranges = exempt_ranges(&text);
            assert_eq!(ranges.len(), 5, "this file's exempt regions: {ranges:?}");
            ranges
        } else {
            Vec::new()
        };
        for v in violations(&text, &exempt) {
            found.push(format!("{}:{v}", path.display()));
        }
    }
    assert!(scanned > 20, "only {scanned} files scanned");
    assert!(
        found.is_empty(),
        "signal calls outside src/sig.rs:\n{}",
        found.join("\n")
    );
}

#[test]
fn no_dependency_brings_another_signal_api_and_no_doc_example_runs() {
    // `rustix` (with `process`) and `nix` have safe `kill` functions:
    // neither may appear in `Cargo.toml` in any form (a dependency, a
    // table, a renamed `package`). Doc examples never run (`doctest =
    // false`), and the scan above reads their code too.
    let manifest =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml")).unwrap();
    for word in manifest.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '-')) {
        assert!(
            // sig-guard: exempt begin (matcher data)
            !["rustix", "nix"].contains(&word),
            // sig-guard: exempt end
            "Cargo.toml names {word}"
        );
    }
    let lib = manifest
        .split("\n[")
        .find(|section| section.starts_with("lib]"))
        .expect("a [lib] section");
    assert!(
        lib.lines().any(|l| l.replace(' ', "") == "doctest=false"),
        "doc examples could run: {lib}"
    );
}
