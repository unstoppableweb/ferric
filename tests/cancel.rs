//! Cancellation, end to end: a cancel sent to the shim reaches the build's
//! whole process tree, identity-bound, never Kache's verified daemon, and
//! survivors are reported. Linux guarantees the tree (subreaper); macOS is
//! best effort with a backstop (see `src/tree.rs`). Critical contract:
//! signal forwarding is part of the shim's supervision of the build.

mod common;

use std::fs;
use std::path::Path;
use std::time::Duration;

use common::{KillByExe, KillPids, Sandbox, Supervised, read_pid, wait_until};

/// Sends SIGTERM to the shim (its pid is its process group id).
fn cancel(run: &Supervised) {
    run.signal(libc::SIGTERM);
}

/// A perl one-liner that writes its pid to `$PIDFILE`, optionally leaves the
/// process group, writes `$MARK` on SIGTERM and exits, then sleeps.
const MARKED: &str = r#"perl -e 'setpgrp(0, 0) if $ENV{OWN_GROUP}; $SIG{TERM} = sub { open my $f, ">", $ENV{MARK}; print $f "got"; close $f; exit 0 }; open my $p, ">", $ENV{PIDFILE}; print $p $$; close $p; sleep 30'"#;

#[test]
fn sigterm_reaches_a_grandchild_in_another_process_group() {
    let sb = Sandbox::new(
        1,
        &format!("OWN_GROUP=1 {MARKED} &\ntrap 'exit 143' TERM\nwait"),
    );
    let mark = sb.root.join("mark");
    let pidfile = sb.root.join("pid");
    let mut run = sb.cargo(
        &["build"],
        &[
            ("MARK", mark.to_str().unwrap()),
            ("PIDFILE", pidfile.to_str().unwrap()),
        ],
    );
    assert!(wait_until(Duration::from_secs(15), || read_pid(&pidfile).is_some()));
    let grandchild = read_pid(&pidfile).unwrap();
    let _cleanup = KillPids::new(vec![grandchild]);
    assert!(wait_until(Duration::from_secs(5), || {
        ferric::procinfo::pgid(grandchild).is_some_and(|g| g != run.pgid)
    }));
    cancel(&run);
    assert_eq!(
        run.wait(),
        Some(143),
        "the shim did not report the build's SIGTERM death"
    );
    assert!(
        wait_until(Duration::from_secs(3), || mark.exists()),
        "the grandchild never got SIGTERM"
    );
}

#[test]
fn setsid_build_subprocess_still_gets_the_cancel() {
    // A build subprocess that leads its own session is still part of the
    // build: it must not outlive the build's slot.
    let sb = Sandbox::new(
        1,
        r#"perl -e 'use POSIX; POSIX::setsid(); $SIG{TERM} = sub { open my $f, ">", $ENV{MARK}; print $f "got"; close $f; exit 0 }; open my $p, ">", $ENV{PIDFILE}; print $p $$; close $p; sleep 30' &
trap 'exit 143' TERM
wait"#,
    );
    let mark = sb.root.join("mark");
    let pidfile = sb.root.join("pid");
    let mut run = sb.cargo(
        &["build"],
        &[
            ("MARK", mark.to_str().unwrap()),
            ("PIDFILE", pidfile.to_str().unwrap()),
        ],
    );
    assert!(wait_until(Duration::from_secs(15), || read_pid(&pidfile).is_some()));
    let _cleanup = KillPids::new(vec![read_pid(&pidfile).unwrap()]);
    std::thread::sleep(Duration::from_millis(100));
    cancel(&run);
    assert_eq!(run.wait(), Some(143));
    assert!(
        wait_until(Duration::from_secs(3), || mark.exists()),
        "the setsid subprocess missed the cancel"
    );
}

#[test]
fn signals_never_reach_a_reused_pid() {
    // Identity-bound delivery: an identity whose pid now names another
    // process (another start time, or on macOS another unique id: what a
    // reused pid looks like) must not signal that process.
    let tmp = tempfile::TempDir::new().unwrap();
    let mark = tmp.path().join("mark");
    let pidfile = tmp.path().join("pid");
    let mut sentinel = std::process::Command::new("/bin/sh")
        .args(["-c", MARKED])
        .env("MARK", &mark)
        .env("PIDFILE", &pidfile)
        .spawn()
        .unwrap();
    assert!(wait_until(Duration::from_secs(15), || read_pid(&pidfile).is_some()));
    let pid = read_pid(&pidfile).unwrap();
    let _cleanup = KillPids::new(vec![pid]);
    let real = ferric::procinfo::ident(pid).unwrap().unwrap();
    let mut stale = vec![ferric::procinfo::Ident {
        start: real.start - 1,
        ..real
    }];
    if cfg!(target_os = "macos") {
        stale.push(ferric::procinfo::Ident {
            uniq: real.uniq - 1,
            ..real
        });
    }
    for who in stale {
        assert_eq!(
            ferric::procinfo::signal(&who, libc::SIGTERM).unwrap(),
            ferric::procinfo::Sent::Gone
        );
    }
    std::thread::sleep(Duration::from_millis(200));
    assert!(
        !mark.exists(),
        "a stale identity signalled the process now at its pid"
    );
    assert_eq!(
        ferric::procinfo::signal(&real, libc::SIGTERM).unwrap(),
        ferric::procinfo::Sent::Delivered
    );
    assert!(wait_until(Duration::from_secs(3), || mark.exists()));
    let _ = sentinel.wait();
}

#[test]
fn reparented_grandchild_is_reached() {
    // The grandchild's parent exits first, so the grandchild is reparented
    // (to launchd on macOS, to the subreaper shim on Linux) before the
    // cancel: it must still be reached.
    let sb = Sandbox::new(
        1,
        &format!(
            "sh -c 'echo $$ > \"$PARENTFILE\"; OWN_GROUP=1 {} & sleep 0.3' \ntrap 'exit 143' TERM\nwhile :; do sleep 0.1; done",
            MARKED.replace('\'', "'\\''")
        ),
    );
    let mark = sb.root.join("mark");
    let pidfile = sb.root.join("pid");
    let parentfile = sb.root.join("parent");
    let mut run = sb.cargo(
        &["build"],
        &[
            ("MARK", mark.to_str().unwrap()),
            ("PIDFILE", pidfile.to_str().unwrap()),
            ("PARENTFILE", parentfile.to_str().unwrap()),
        ],
    );
    assert!(wait_until(Duration::from_secs(15), || read_pid(&pidfile).is_some()));
    let grandchild = read_pid(&pidfile).unwrap();
    let _cleanup = KillPids::new(vec![grandchild]);
    // Wait until its original parent (the intermediate shell) is gone.
    assert!(wait_until(Duration::from_secs(5), || read_pid(&parentfile).is_some()));
    let intermediate = read_pid(&parentfile).unwrap();
    assert!(
        wait_until(Duration::from_secs(5), || {
            ferric::procinfo::parent(grandchild).is_some_and(|ppid| ppid != intermediate)
        }),
        "the grandchild was never reparented"
    );
    cancel(&run);
    assert_eq!(run.wait(), Some(143));
    assert!(
        wait_until(Duration::from_secs(3), || mark.exists()),
        "the reparented grandchild missed the cancel"
    );
}

/// CPU hogs in their own process group, killed when dropped.
struct Load(Vec<std::process::Child>);

impl Load {
    fn start(n: usize) -> Load {
        use std::os::unix::process::CommandExt as _;
        Load(
            (0..n)
                .map(|_| {
                    std::process::Command::new("/usr/bin/perl")
                        .args(["-e", "1 while 1"])
                        .process_group(0)
                        .spawn()
                        .unwrap()
                })
                .collect(),
        )
    }
}

impl Drop for Load {
    fn drop(&mut self) {
        for child in &mut self.0 {
            let _ = ferric::sig::kill_child(child);
            let _ = child.wait();
        }
    }
}

#[test]
fn double_fork_under_load_is_reached() {
    // `( ( …; exec cmd ) & …)`: the outer subshell forks the inner one and
    // exits after a moment, so the grandchild is reparented, then execs
    // (which resets its original-parent unique id on macOS). Under CPU load,
    // three times. (An intermediate that exits before ferric can observe it
    // at all is the documented macOS residual, measured separately.)
    let _load = Load::start(4);
    for round in 0..3 {
        let sb = Sandbox::new(
            1,
            &format!(
                "( ( sleep 0.2; OWN_GROUP=1 exec {MARKED} ) & sleep 0.05 )\ntrap 'exit 143' TERM\nwhile :; do sleep 0.1; done"
            ),
        );
        let mark = sb.root.join("mark");
        let pidfile = sb.root.join("pid");
        let mut run = sb.cargo(
            &["build"],
            &[
                ("MARK", mark.to_str().unwrap()),
                ("PIDFILE", pidfile.to_str().unwrap()),
            ],
        );
        assert!(wait_until(Duration::from_secs(10), || read_pid(&pidfile).is_some()));
        let grandchild = read_pid(&pidfile).unwrap();
        let _cleanup = KillPids::new(vec![grandchild]);
        std::thread::sleep(Duration::from_millis(200));
        cancel(&run);
        assert_eq!(run.wait(), Some(143));
        assert!(
            wait_until(Duration::from_secs(3), || mark.exists()),
            "round {round}: the double-forked grandchild missed the cancel"
        );
    }
}

#[cfg(target_os = "macos")]
#[test]
fn lineage_survives_reparent_and_exec() {
    // Deterministic, at the tree level: ferric observes the intermediate
    // once, then the intermediate forks the grandchild and exits unobserved,
    // and the reparented grandchild execs. Its original-parent unique id now
    // reads as launchd's, but its original parent's pid version still links
    // it to the build.
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path();
    // Every wait is bounded, so nothing outlives a failed run.
    fs::write(
        dir.join("s2.sh"),
        r#"n=0; while [ ! -f "$DIR/go2" ] && [ $n -lt 250 ]; do sleep 0.02; n=$((n+1)); done
exec /usr/bin/perl -e 'open my $p, ">", "$ENV{DIR}/g"; print $p $$; close $p; sleep 10'
"#,
    )
    .unwrap();
    fs::write(
        dir.join("s1.sh"),
        r#"echo $$ > "$DIR/s1"
n=0; while [ ! -f "$DIR/go1" ] && [ $n -lt 250 ]; do sleep 0.02; n=$((n+1)); done
/bin/sh "$DIR/s2.sh" &
echo $! > "$DIR/s2"
"#,
    )
    .unwrap();
    let mut root = std::process::Command::new("/bin/sh")
        .args(["-c", r#"/bin/sh "$DIR/s1.sh"; sleep 10"#])
        .env("DIR", dir)
        .spawn()
        .unwrap();
    let root_pid = i32::try_from(root.id()).unwrap();
    let _cleanup = KillPids::new(vec![root_pid]);
    let me = i32::try_from(std::process::id()).unwrap();
    let mut tree = ferric::tree::Tree::new(
        ferric::procinfo::ident(root_pid).unwrap().unwrap(),
        me,
        None,
        -1,
        None,
    );
    assert!(wait_until(Duration::from_secs(5), || read_pid(
        &dir.join("s1")
    )
    .is_some()));
    let intermediate = read_pid(&dir.join("s1")).unwrap();
    let _intermediate = KillPids::new(vec![intermediate]);
    tree.discover_from(&[root_pid]);
    assert!(
        tree.members().iter().any(|m| m.pid == intermediate),
        "the intermediate wasn't observed"
    );
    fs::write(dir.join("go1"), "").unwrap();
    assert!(wait_until(Duration::from_secs(5), || read_pid(
        &dir.join("s2")
    )
    .is_some()));
    let grandchild = read_pid(&dir.join("s2")).unwrap();
    let _grandchild = KillPids::new(vec![grandchild]);
    assert!(
        wait_until(Duration::from_secs(5), || ferric::procinfo::parent(
            grandchild
        ) == Some(1)),
        "the grandchild was never reparented to launchd"
    );
    fs::write(dir.join("go2"), "").unwrap();
    assert!(wait_until(Duration::from_secs(5), || read_pid(
        &dir.join("g")
    ) == Some(grandchild)));
    tree.sweep().unwrap();
    assert!(
        tree.members().iter().any(|m| m.pid == grandchild),
        "the reparented, exec'd grandchild lost its lineage"
    );
    let _ = ferric::sig::kill_child(&mut root);
    let _ = root.wait();
}

/// The build for the terminal tests: three processes (the child, a
/// grandchild in its group, one in its own group) that log each INT, QUIT or
/// HUP they get, record their pids, then wait for `release` (at most 15 s).
const ROLES: &str = r#"exec perl -e '
sub logsig { open my $f, ">>", "$ENV{DIR}/signals"; print $f "$ENV{ROLE} $_[0]\n"; close $f }
$ENV{ROLE} = "root";
for my $role ("ingroup", "outgroup") { my $p = fork(); if (!$p) { $ENV{ROLE} = $role; setpgrp(0, 0) if $role eq "outgroup"; last } }
for my $s ("INT", "QUIT", "HUP") { $SIG{$s} = sub { logsig($s) } }
open my $p, ">", "$ENV{DIR}/$ENV{ROLE}"; print $p $$; close $p;
my $n = 0; while (! -f "$ENV{DIR}/release" && $n++ < 300) { select undef, undef, undef, 0.05 } exit 0'"#;

/// What a terminal does to the build in [`on_terminal`].
enum Terminal {
    /// Types this key (^C, ^\).
    Key(&'static [u8]),
    /// Closes (a hangup).
    Close,
}

/// A new pty (master, slave), both close-on-exec.
fn open_pty() -> (i32, i32) {
    static PTSNAME: std::sync::Mutex<()> = std::sync::Mutex::new(());
    // SAFETY: open/grantpt/unlockpt/ptsname on the master just opened;
    // ptsname's static buffer is guarded by PTSNAME and copied at once.
    unsafe {
        let master = libc::open(
            c"/dev/ptmx".as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        );
        assert!(master >= 0, "open /dev/ptmx failed");
        assert_eq!(libc::grantpt(master), 0, "grantpt failed");
        assert_eq!(libc::unlockpt(master), 0, "unlockpt failed");
        let name = {
            let _guard = PTSNAME.lock().unwrap();
            let name = libc::ptsname(master);
            assert!(!name.is_null(), "ptsname failed");
            std::ffi::CStr::from_ptr(name).to_owned()
        };
        let slave = libc::open(
            name.as_ptr(),
            libc::O_RDWR | libc::O_NOCTTY | libc::O_CLOEXEC,
        );
        assert!(slave >= 0, "open the pty slave failed");
        (master, slave)
    }
}

/// Runs `cargo build` on a fresh pty whose session it leads (or, with
/// `pipeline`, as `sh -c 'cargo build | cat'`, the shell leading), does
/// `act` once the build's three processes are up, and returns how many
/// times each (root, in-group, out-of-group) got `name`, and whether the
/// build's slot was free afterwards.
fn on_terminal(pipeline: bool, act: &Terminal, name: &str) -> ((usize, usize, usize), bool) {
    use std::os::fd::FromRawFd as _;
    let sb = Sandbox::new(1, ROLES);
    // Every pty fd is close-on-exec from the moment it exists: tests run in
    // parallel, and a process another test spawns must not inherit the
    // master (the terminal would never hang up when this test closes it).
    let (master, slave) = open_pty();
    let tty = |fd: i32| {
        // SAFETY: a close-on-exec dup of an open fd, owned by the Stdio.
        std::process::Stdio::from(unsafe {
            std::fs::File::from_raw_fd(libc::fcntl(fd, libc::F_DUPFD_CLOEXEC, 0))
        })
    };
    let shim = sb.root.join("home/bin/cargo");
    let mut cmd = if pipeline {
        let mut cmd = sb.command("/bin/sh");
        cmd.args(["-c", r#""$SHIM" build | cat"#])
            .env("SHIM", &shim);
        cmd
    } else {
        let mut cmd = sb.command(&shim);
        cmd.arg("build");
        cmd
    };
    cmd.env("DIR", &sb.root)
        .stdin(tty(slave))
        .stdout(tty(slave))
        .stderr(tty(slave));
    // The leader gets its own session with this pty (its stdin) as its
    // controlling terminal; the session's group is signalled only through
    // this handle, while the leader is unreaped.
    let mut leader = ferric::sig::ChildGroup::spawn_session_tty(&mut cmd).unwrap();
    // The command still owns its copies of the slave end: drop them, or the
    // terminal never hangs up when the master closes.
    drop(cmd);
    // SAFETY: the parent's copy of the slave end is no longer needed.
    unsafe {
        libc::close(slave);
    }
    let roles = ["root", "ingroup", "outgroup"];
    let ready = wait_until(Duration::from_secs(15), || {
        roles
            .iter()
            .all(|role| read_pid(&sb.root.join(role)).is_some())
    });
    let _cleanup = KillPids::new(
        roles
            .iter()
            .filter_map(|role| read_pid(&sb.root.join(role)))
            .collect(),
    );
    let mut master_open = true;
    if ready {
        std::thread::sleep(Duration::from_millis(200));
        match act {
            Terminal::Key(key) => {
                // SAFETY: master is the pty's open master end.
                assert_eq!(unsafe { libc::write(master, key.as_ptr().cast(), 1) }, 1);
            }
            Terminal::Close => {
                // SAFETY: the master end is owned here and closed once.
                unsafe {
                    libc::close(master);
                }
                master_open = false;
            }
        }
        std::thread::sleep(Duration::from_millis(1000));
    }
    let lines = fs::read_to_string(sb.root.join("signals")).unwrap_or_default();
    let count = |role: &str| {
        lines
            .lines()
            .filter(|l| *l == format!("{role} {name}"))
            .count()
    };
    let slot_free = ferric::slots::try_acquire(
        &sb.pool(ferric::home::Pool::Build),
        &ferric::slots::Entry::current("build", "probe"),
    )
    .unwrap()
    .is_some();
    fs::write(sb.root.join("release"), "").unwrap();
    // A session leader's exit waits for its terminal's output to drain,
    // which nobody would read: close the master first.
    if master_open {
        // SAFETY: the master end is owned here and closed once.
        unsafe {
            libc::close(master);
        }
    }
    // Its exit is seen without a reap, so the group is killed while its id
    // is still the session's; only then is the leader reaped.
    let _ = wait_until(Duration::from_secs(10), || {
        leader.exited().ok().flatten().is_some()
    });
    let _ = leader.signal(libc::SIGKILL);
    let _ = leader.wait();
    assert!(ready, "the build's processes didn't start");
    (
        (count("root"), count("ingroup"), count("outgroup")),
        slot_free,
    )
}

#[test]
fn terminal_signals_reach_each_build_process_once() {
    // ^C and ^\ from the shim's controlling terminal reach its process
    // group directly: ferric must forward them only to build processes
    // outside that group, so each process gets the signal exactly once,
    // and the holder (in the group) must keep the slot.
    for (key, name) in [(&b"\x03"[..], "INT"), (&b"\x1c"[..], "QUIT")] {
        let (counts, slot_free) = on_terminal(false, &Terminal::Key(key), name);
        assert_eq!(
            counts,
            (1, 1, 1),
            "terminal {name}: each build process exactly once"
        );
        assert!(
            !slot_free,
            "terminal {name} freed the build's slot (the holder died)"
        );
    }
}

#[test]
fn terminal_hangup_reaches_each_build_process_once() {
    // A closed terminal sends HUP to its session leader only: when ferric
    // leads the session, it must forward HUP to every build process.
    let (counts, _) = on_terminal(false, &Terminal::Close, "HUP");
    assert_eq!(counts, (1, 1, 1), "hangup: each build process exactly once");
}

#[test]
fn terminal_quit_in_a_pipeline_reaches_each_build_process_once() {
    // `sh -c 'cargo build | cat'`: the shell leads the session and dies of
    // the same ^\, which detaches the terminal before ferric looks. Each
    // build process must still get QUIT exactly once (five rounds: this was
    // a race).
    for round in 0..5 {
        let (counts, _) = on_terminal(true, &Terminal::Key(b"\x1c"), "QUIT");
        assert_eq!(
            counts,
            (1, 1, 1),
            "round {round}: each build process exactly once"
        );
    }
}

/// A synthetic identity for the pure tree tests.
fn fake_ident(pid: i32, ppid: i32, start: u64, uniq: u64, puniq: u64) -> ferric::procinfo::Ident {
    ferric::procinfo::Ident {
        pid,
        ppid,
        pgid: pid,
        uid: 501,
        start,
        uniq,
        puniq,
        version: i32::try_from(uniq).unwrap() + 1000,
        orig_pversion: 0,
    }
}

fn proc_record(pid: i32, ppid: i32, start: u64) -> ferric::procinfo::Proc {
    ferric::procinfo::Proc { pid, ppid, start }
}

/// A sweep over `processes`, answering identities from `idents`.
fn sweep_fake(
    tree: &mut ferric::tree::Tree,
    processes: &[ferric::procinfo::Proc],
    idents: &[ferric::procinfo::Ident],
) -> usize {
    let lookup = |pid: i32| Ok(idents.iter().find(|id| id.pid == pid).copied());
    let environ = |_pid: i32| None;
    let probe = ferric::tree::Probe {
        ident: &lookup,
        environ: &environ,
    };
    tree.sweep_with(processes, &probe)
}

#[test]
fn discovery_never_adopts_a_process_that_reused_a_pid() {
    // The snapshot says pid 200 (started at 2000) is the build's child; by
    // the time ferric reads its identity, pid 200 is another process
    // (started at 2999). It must not join, so it can never be signalled.
    let root = fake_ident(100, 50, 1000, 10, 9);
    let snapshot = [
        proc_record(50, 1, 900),
        proc_record(100, 50, 1000),
        proc_record(200, 100, 2000),
    ];
    let replaced = fake_ident(200, 100, 2999, 20, 10);
    let mut tree = ferric::tree::Tree::new(root, 50, None, -1, None);
    sweep_fake(&mut tree, &snapshot, &[root, replaced]);
    assert!(
        !tree.members().iter().any(|m| m.pid == 200),
        "a process that reused a snapshotted pid was adopted"
    );
    // Control: the snapshotted process itself joins.
    let genuine = fake_ident(200, 100, 2000, 20, 10);
    sweep_fake(&mut tree, &snapshot, &[root, genuine]);
    assert!(
        tree.members()
            .iter()
            .any(|m| m.pid == 200 && m.start == 2000)
    );

    // A member's pid reused by another process: that process's children
    // are not linked through the member.
    let mut tree = ferric::tree::Tree::new(root, 50, None, -1, None);
    let snapshot = [
        proc_record(50, 1, 900),
        proc_record(100, 50, 1500),
        proc_record(300, 100, 3000),
    ];
    let stranger_child = fake_ident(300, 100, 3000, 30, 15);
    sweep_fake(&mut tree, &snapshot, &[root, stranger_child]);
    assert!(
        !tree.members().iter().any(|m| m.pid == 300),
        "a child of a process that reused a member's pid was adopted"
    );
}

#[test]
fn a_process_that_reuses_the_reaped_holders_pid_still_joins() {
    // The holder (pid 150, started at 1500) died early and was reaped; the
    // build then forks a process that reuses pid 150 (started at 1600). The
    // tree excludes the holder by identity, so the new process joins and
    // gets the build's cancels; the holder itself never joins.
    let root = fake_ident(100, 50, 1000, 10, 9);
    let holder = fake_ident(150, 50, 1500, 15, 9);
    let mut tree = ferric::tree::Tree::new(root, 50, Some(holder), -1, None);
    let with_holder = [
        proc_record(50, 1, 900),
        proc_record(100, 50, 1000),
        proc_record(150, 50, 1500),
    ];
    sweep_fake(&mut tree, &with_holder, &[root, holder]);
    assert!(
        !tree.members().iter().any(|m| m.pid == 150),
        "the holder joined the build's tree"
    );
    let reused = fake_ident(150, 100, 1600, 16, 10);
    let snapshot = [
        proc_record(50, 1, 900),
        proc_record(100, 50, 1000),
        proc_record(150, 100, 1600),
    ];
    sweep_fake(&mut tree, &snapshot, &[root, reused]);
    assert!(
        tree.members()
            .iter()
            .any(|m| m.pid == 150 && m.start == 1600),
        "a build process that reused the reaped holder's pid escaped the tree"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn discovery_needs_the_childs_fresh_parent_to_match() {
    // The snapshot reads 400 (ppid 300) before member 300's slot is reused
    // mid-snapshot by a process that is again the member (same start): the
    // parent's re-read passes. But 400's fresh read shows another parent
    // (pid 77): the snapshot's ppid is stale, so 400 must not join.
    let root = fake_ident(100, 50, 1000, 10, 9);
    let member = fake_ident(300, 100, 3000, 30, 10);
    let mut tree = ferric::tree::Tree::new(root, 50, None, -1, None);
    let first = [
        proc_record(50, 1, 900),
        proc_record(100, 50, 1000),
        proc_record(300, 100, 3000),
    ];
    sweep_fake(&mut tree, &first, &[root, member]);
    let snapshot = [
        proc_record(50, 1, 900),
        proc_record(100, 50, 1000),
        proc_record(400, 300, 4000),
        proc_record(300, 100, 3000),
    ];
    let child = fake_ident(400, 77, 4000, 40, 7);
    sweep_fake(&mut tree, &snapshot, &[root, member, child]);
    assert!(
        !tree.members().iter().any(|m| m.pid == 400),
        "a child whose fresh parent isn't the member was adopted"
    );
    // Adopted by the shim (50, a subreaper) since the snapshot: only a
    // descendant of the shim can be, so it joins now, not on a later sweep
    // that retirement may never run.
    let adopted = fake_ident(400, 50, 4000, 40, 30);
    sweep_fake(&mut tree, &snapshot, &[root, member, adopted]);
    assert!(
        tree.members().iter().any(|m| m.pid == 400),
        "a child the shim adopted mid-sweep was skipped"
    );
    // Control: with its fresh parent the member, it joins.
    let mut tree = ferric::tree::Tree::new(root, 50, None, -1, None);
    sweep_fake(&mut tree, &first, &[root, member]);
    let child = fake_ident(400, 300, 4000, 40, 30);
    sweep_fake(&mut tree, &snapshot, &[root, member, child]);
    assert!(tree.members().iter().any(|m| m.pid == 400));

    // Its parent exited (and was reaped) after the snapshot, and another
    // member that is itself a subreaper (350) adopted it: it joins.
    let reaper = fake_ident(350, 100, 3500, 35, 10);
    let with_reaper = [
        proc_record(50, 1, 900),
        proc_record(100, 50, 1000),
        proc_record(300, 100, 3000),
        proc_record(350, 100, 3500),
    ];
    let mut tree = ferric::tree::Tree::new(root, 50, None, -1, None);
    sweep_fake(&mut tree, &with_reaper, &[root, member, reaper]);
    let snapshot = [
        proc_record(50, 1, 900),
        proc_record(100, 50, 1000),
        proc_record(300, 100, 3000),
        proc_record(350, 100, 3500),
        proc_record(400, 300, 4000),
    ];
    let adopted = fake_ident(400, 350, 4000, 40, 30);
    sweep_fake(&mut tree, &snapshot, &[root, reaper, adopted]);
    assert!(
        tree.members().iter().any(|m| m.pid == 400),
        "a child a member subreaper adopted was skipped"
    );

    // Its parent was already reaped and the shim adopted it: it joins.
    let mut tree = ferric::tree::Tree::new(root, 50, None, -1, None);
    sweep_fake(&mut tree, &first, &[root, member]);
    let snapshot = [
        proc_record(50, 1, 900),
        proc_record(100, 50, 1000),
        proc_record(300, 100, 3000),
        proc_record(400, 300, 4000),
    ];
    let orphan = fake_ident(400, 50, 4000, 40, 30);
    sweep_fake(&mut tree, &snapshot, &[root, orphan]);
    assert!(
        tree.members().iter().any(|m| m.pid == 400),
        "a child whose parent was already reaped was skipped"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn discovery_rechecks_the_parent_after_the_child() {
    // The snapshot reads member 300 (started at 3000), then 300 exits and a
    // stranger reuses its pid and forks 400, which the snapshot reads next
    // with ppid 300. 400's fresh read matches its record, but a fresh read
    // of 300 shows the stranger (started at 3500): 400 must not join.
    let root = fake_ident(100, 50, 1000, 10, 9);
    let member = fake_ident(300, 100, 3000, 30, 10);
    let mut tree = ferric::tree::Tree::new(root, 50, None, -1, None);
    let first = [
        proc_record(50, 1, 900),
        proc_record(100, 50, 1000),
        proc_record(300, 100, 3000),
    ];
    sweep_fake(&mut tree, &first, &[root, member]);
    assert!(tree.members().iter().any(|m| m.pid == 300));
    let snapshot = [
        proc_record(50, 1, 900),
        proc_record(100, 50, 1000),
        proc_record(300, 100, 3000),
        proc_record(400, 300, 4000),
    ];
    let stranger = fake_ident(300, 1, 3500, 35, 1);
    let child = fake_ident(400, 300, 4000, 40, 35);
    sweep_fake(&mut tree, &snapshot, &[root, stranger, child]);
    assert!(
        !tree.members().iter().any(|m| m.pid == 400),
        "a child vouched for by a reused member pid was adopted"
    );
}

#[test]
fn daemon_exemption_survives_reparenting() {
    // The verified daemon (pid 300) started helper 400; the daemon exits
    // and the helper is reparented (to launchd on macOS, to the subreaper
    // shim on Linux). The recorded admission edge still leads from the
    // helper to the daemon, so it stays exempt.
    let root = fake_ident(100, 50, 1000, 10, 9);
    let daemon = fake_ident(300, 100, 3000, 30, 10);
    let helper = fake_ident(400, 300, 4000, 40, 30);
    let mut tree = ferric::tree::Tree::new(root, 50, None, -1, None);
    let attached = [
        proc_record(50, 1, 900),
        proc_record(100, 50, 1000),
        proc_record(300, 100, 3000),
        proc_record(400, 300, 4000),
    ];
    sweep_fake(&mut tree, &attached, &[root, daemon, helper]);
    assert!(tree.members().iter().any(|m| m.pid == 400));
    let adopter = if cfg!(target_os = "linux") { 50 } else { 1 };
    let reparented = [
        proc_record(50, 1, 900),
        proc_record(100, 50, 1000),
        proc_record(400, adopter, 4000),
    ];
    let helper_now = ferric::procinfo::Ident {
        ppid: adopter,
        ..helper
    };
    sweep_fake(&mut tree, &reparented, &[root, helper_now]);
    assert!(
        tree.exempt(&helper_now, Some(&daemon)),
        "the daemon's helper lost its exemption when reparented"
    );
    assert!(
        !tree.exempt(&root, Some(&daemon)),
        "the build itself was exempted"
    );
}

#[cfg(target_os = "macos")]
#[test]
fn daemon_exemption_follows_a_version_only_join() {
    // An orphan first seen after it exec'd: its original-parent unique id
    // reads as launchd's, and only its original parent's pid version links
    // it, to the daemon. It must be admitted through the daemon, and stay
    // exempt.
    let root = fake_ident(100, 50, 1000, 10, 9);
    let daemon = fake_ident(300, 100, 3000, 30, 10);
    let orphan = ferric::procinfo::Ident {
        orig_pversion: daemon.version,
        ..fake_ident(500, 1, 5000, 50, 1)
    };
    let mut tree = ferric::tree::Tree::new(root, 50, None, -1, None);
    sweep_fake(
        &mut tree,
        &[proc_record(100, 50, 1000), proc_record(300, 100, 3000)],
        &[root, daemon],
    );
    sweep_fake(
        &mut tree,
        &[proc_record(100, 50, 1000), proc_record(500, 1, 5000)],
        &[root, orphan],
    );
    assert!(
        tree.members().iter().any(|m| m.pid == 500),
        "the orphan wasn't linked"
    );
    assert!(
        tree.exempt(&orphan, Some(&daemon)),
        "a version-linked descendant of the daemon was not exempt"
    );
}

#[test]
fn a_process_started_during_the_grace_gets_the_cancel() {
    // A survivor ignores the cancel. ferric is paused between two steps of
    // the grace it gives survivors after the build child exits; meanwhile
    // the survivor forks a child. The next grace step must find that child
    // and send it the cancel, not only report it.
    let sb = Sandbox::new(
        1,
        r#"perl -e '
sub out { open my $f, ">>", $ENV{LOG}; print $f "@_\n"; close $f }
setpgrp(0, 0);
$SIG{TERM} = "IGNORE";
open my $p, ">", $ENV{PIDFILE}; print $p $$; close $p;
select(undef, undef, undef, 0.05) until -e $ENV{FORK};
my $child = fork();
if ($child == 0) { $SIG{TERM} = sub { out("got $$"); exit 0 }; open my $c, ">", $ENV{CHILDFILE}; print $c $$; close $c; sleep 30; exit 0 }
sleep 30' &
trap 'exit 143' TERM
while :; do sleep 0.1; done"#,
    );
    let pidfile = sb.root.join("pid");
    let fork = sb.root.join("fork");
    let childfile = sb.root.join("child");
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("retire.grace-iter:{}", pauses.display());
    let trace = sb.root.join("trace");
    let mut run = sb.cargo(
        &["build"],
        &[
            ("PIDFILE", pidfile.to_str().unwrap()),
            ("FORK", fork.to_str().unwrap()),
            ("CHILDFILE", childfile.to_str().unwrap()),
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_TRACE", trace.to_str().unwrap()),
        ],
    );
    assert!(wait_until(Duration::from_secs(15), || read_pid(&pidfile).is_some()));
    let survivor = read_pid(&pidfile).unwrap();
    let _cleanup = KillPids::new(vec![survivor]);
    std::thread::sleep(Duration::from_millis(200));
    cancel(&run);
    let mut child = None;
    let mut child_cleanup = None;
    at_pause(&pauses, "retire.grace-iter", || {
        // Only once the cancel's own delivery rounds are over: then only the
        // grace step can reach the new child.
        assert!(
            wait_until(Duration::from_secs(5), || fs::read_to_string(&trace)
                .unwrap_or_default()
                .contains(" forward.rounds-done")),
            "the cancel's delivery rounds never ended"
        );
        fs::write(&fork, "").unwrap();
        assert!(
            wait_until(Duration::from_secs(5), || read_pid(&childfile).is_some()),
            "the survivor never forked during the grace"
        );
        // Recorded by identity here, before the pause releases the shim
        // (its grace can then end the child, and its pid could name another
        // process after that).
        let pid = read_pid(&childfile).expect("the child's pid");
        child_cleanup = Some(KillPids::new(vec![pid]));
        child = Some(pid);
    });
    let child = child.unwrap();
    let _child = child_cleanup;
    assert_eq!(run.wait(), Some(143));
    assert!(
        wait_until(Duration::from_secs(3), || sb
            .log_lines()
            .contains(&format!("got {child}"))),
        "a process started during the grace never got the cancel: {:?}",
        sb.log_lines()
    );
}

#[cfg(target_os = "macos")]
#[test]
fn lineage_follows_a_parent_that_exec_d_after_it_was_observed() {
    // The intermediate is observed, then execs (a new pid version, which
    // ferric records on the exec event), then forks the grandchild and
    // exits. The reparented grandchild execs too, so only the
    // intermediate's post-exec pid version links it.
    let tmp = tempfile::TempDir::new().unwrap();
    let dir = tmp.path();
    let wait = |file: &str| {
        format!(
            r#"n=0; while [ ! -f "$DIR/{file}" ] && [ $n -lt 250 ]; do sleep 0.02; n=$((n+1)); done"#
        )
    };
    fs::write(
        dir.join("s2.sh"),
        format!(
            "{}\nexec /usr/bin/perl -e 'open my $p, \">\", \"$ENV{{DIR}}/g\"; print $p $$; close $p; sleep 10'\n",
            wait("go2")
        ),
    )
    .unwrap();
    fs::write(
        dir.join("s1b.sh"),
        format!(
            "touch \"$DIR/s1-exec\"\n{}\n/bin/sh \"$DIR/s2.sh\" &\necho $! > \"$DIR/s2\"\n",
            wait("go1")
        ),
    )
    .unwrap();
    fs::write(
        dir.join("s1.sh"),
        format!(
            "echo $$ > \"$DIR/s1\"\n{}\nexec /bin/sh \"$DIR/s1b.sh\"\n",
            wait("go0")
        ),
    )
    .unwrap();
    let mut root = std::process::Command::new("/bin/sh")
        .args(["-c", r#"/bin/sh "$DIR/s1.sh"; sleep 10"#])
        .env("DIR", dir)
        .spawn()
        .unwrap();
    let root_pid = i32::try_from(root.id()).unwrap();
    let _cleanup = KillPids::new(vec![root_pid]);
    let me = i32::try_from(std::process::id()).unwrap();
    let mut tree = ferric::tree::Tree::new(
        ferric::procinfo::ident(root_pid).unwrap().unwrap(),
        me,
        None,
        -1,
        None,
    );
    assert!(wait_until(Duration::from_secs(5), || read_pid(
        &dir.join("s1")
    )
    .is_some()));
    let intermediate = read_pid(&dir.join("s1")).unwrap();
    let _intermediate = KillPids::new(vec![intermediate]);
    tree.discover_from(&[root_pid]);
    assert!(tree.members().iter().any(|m| m.pid == intermediate));
    fs::write(dir.join("go0"), "").unwrap();
    assert!(wait_until(Duration::from_secs(5), || dir
        .join("s1-exec")
        .exists()));
    // The exec event: ferric reads the member's new pid version.
    tree.discover_from(&[intermediate]);
    fs::write(dir.join("go1"), "").unwrap();
    assert!(wait_until(Duration::from_secs(5), || read_pid(
        &dir.join("s2")
    )
    .is_some()));
    let grandchild = read_pid(&dir.join("s2")).unwrap();
    let _grandchild = KillPids::new(vec![grandchild]);
    assert!(
        wait_until(Duration::from_secs(5), || ferric::procinfo::parent(
            grandchild
        ) == Some(1)),
        "the grandchild was never reparented to launchd"
    );
    fs::write(dir.join("go2"), "").unwrap();
    assert!(wait_until(Duration::from_secs(5), || read_pid(
        &dir.join("g")
    ) == Some(grandchild)));
    tree.sweep().unwrap();
    assert!(
        tree.members().iter().any(|m| m.pid == grandchild),
        "the grandchild of a member that exec'd lost its lineage"
    );
    let _ = ferric::sig::kill_child(&mut root);
    let _ = root.wait();
}

#[test]
fn a_survivor_is_reported() {
    // A build process that ignores the cancel keeps running: ferric must
    // say so (stderr and an event), not let it go silently.
    let sb = Sandbox::new(
        1,
        r#"perl -e 'setpgrp(0, 0); $SIG{TERM} = "IGNORE"; open my $p, ">", $ENV{PIDFILE}; print $p $$; close $p; sleep 30' &
trap 'exit 143' TERM
while :; do sleep 0.1; done"#,
    );
    let pidfile = sb.root.join("pid");
    let mut run = sb.cargo(&["build"], &[("PIDFILE", pidfile.to_str().unwrap())]);
    if !wait_until(Duration::from_secs(15), || read_pid(&pidfile).is_some()) {
        cancel(&run);
        let code = run.wait();
        panic!(
            "the build never started its process: shim {code:?}, {}",
            run.stderr()
        );
    }
    let survivor = read_pid(&pidfile).unwrap();
    let _cleanup = KillPids::new(vec![survivor]);
    std::thread::sleep(Duration::from_millis(100));
    cancel(&run);
    assert_eq!(run.wait(), Some(143));
    let stderr = run.stderr();
    assert!(
        stderr.contains("still run") && stderr.contains(&survivor.to_string()),
        "the survivor {survivor} was not reported: {stderr}"
    );
    let events = fs::read_to_string(sb.home().root().join("events.jsonl")).unwrap_or_default();
    assert!(events.contains("signal.survivors"), "{events}");
}

/// The fake Kache for the daemon tests: a copy of this test binary (a
/// copied system binary is killed by macOS) at `<root>/tools/kache`.
fn fake_kache(sb: &Sandbox) -> std::path::PathBuf {
    let kache = sb.root.join("tools/kache");
    fs::create_dir_all(kache.parent().unwrap()).unwrap();
    fs::copy(std::env::current_exe().unwrap(), &kache).unwrap();
    kache
}

/// The build for the daemon tests: it starts the fake Kache detached
/// (`setsid`), as `kache daemon run` (MODE=daemon or stale) or in proxy mode as a
/// group leader (MODE=proxy), then waits for the cancel.
const STARTS_KACHE: &str = r#"perl -e 'use POSIX; POSIX::setsid(); my @mode = $ENV{MODE} ne "proxy" ? ("daemon", "run") : ("cargo-proxy"); exec $ENV{K}, @mode, "--exact", "daemon_entry", "--nocapture", "--test-threads=1"' &
trap 'exit 143' TERM
while :; do sleep 0.1; done"#;

fn daemon_run(sb: &Sandbox, kache: &Path, mode: &str) -> (Supervised, i32, i32) {
    let dir = sb.root.join(mode);
    fs::create_dir_all(&dir).unwrap();
    let state = sb.home().kache_runtime().join("daemon.state.json");
    let run = sb.cargo(
        &["build"],
        &[
            ("FERRIC_KACHE", "1"),
            ("K", kache.to_str().unwrap()),
            ("MODE", mode),
            ("FERRIC_TEST_DAEMON", mode),
            ("DIR", dir.to_str().unwrap()),
            ("STATE", state.to_str().unwrap()),
        ],
    );
    assert!(
        wait_until(Duration::from_secs(20), || read_pid(&dir.join("helper"))
            .is_some()),
        "the fake Kache ({mode}) didn't start"
    );
    (
        run,
        read_pid(&dir.join("main")).unwrap(),
        read_pid(&dir.join("helper")).unwrap(),
    )
}

#[test]
fn verified_kache_daemon_is_spared_but_a_proxy_group_leader_is_not() {
    let sb = Sandbox::new(1, STARTS_KACHE);
    let kache = fake_kache(&sb);
    let _cleanup = KillByExe(kache.clone());
    sb.kache_on(&kache);

    // 1. A verified daemon (state file, `daemon run`, group leader, started
    //    before its record) and the helper it started in another group.
    let (mut run, daemon, helper) = daemon_run(&sb, &kache, "daemon");
    let _helpers = KillPids::new(vec![helper]);
    std::thread::sleep(Duration::from_millis(200));
    cancel(&run);
    assert_eq!(run.wait(), Some(143));
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        ferric::procinfo::alive(daemon) && ferric::procinfo::alive(helper),
        "the build's cancel reached the verified Kache daemon or its helper"
    );

    // 2. The same Kache executable in proxy mode, leading its own group,
    //    while the verified daemon still runs: it is part of the build.
    let (mut run, proxy, proxy_child) = daemon_run(&sb, &kache, "proxy");
    let _proxies = KillPids::new(vec![proxy_child]);
    std::thread::sleep(Duration::from_millis(200));
    cancel(&run);
    assert_eq!(run.wait(), Some(143));
    assert!(
        wait_until(Duration::from_secs(3), || !ferric::procinfo::alive(proxy)
            || ferric::procinfo::is_zombie(proxy)),
        "a Kache proxy leading its own group escaped the cancel"
    );
    assert!(
        wait_until(Duration::from_secs(3), || !ferric::procinfo::alive(
            proxy_child
        ) || ferric::procinfo::is_zombie(
            proxy_child
        )),
        "the proxy's child escaped the cancel"
    );
    assert!(
        ferric::procinfo::alive(daemon),
        "the daemon died with the proxy"
    );
}

#[test]
fn a_kache_led_root_still_gets_the_cancel() {
    // The build's root process itself becomes a verified Kache daemon: it
    // leads its own group, runs the configured Kache as `daemon run`, and
    // the state file names it. The root is always sent the cancel; the
    // daemon exemption only ever spares its descendants.
    let sb = Sandbox::new(
        1,
        r#"exec perl -e 'setpgrp(0, 0); exec $ENV{K}, "daemon", "run", "--exact", "daemon_entry", "--nocapture", "--test-threads=1"'"#,
    );
    let kache = fake_kache(&sb);
    let _cleanup = KillByExe(kache.clone());
    sb.kache_on(&kache);
    let dir = sb.root.join("root");
    fs::create_dir_all(&dir).unwrap();
    let state = sb.home().kache_runtime().join("daemon.state.json");
    let mut run = sb.cargo(
        &["build"],
        &[
            ("FERRIC_KACHE", "1"),
            ("K", kache.to_str().unwrap()),
            ("FERRIC_TEST_DAEMON", "daemon"),
            ("DIR", dir.to_str().unwrap()),
            ("STATE", state.to_str().unwrap()),
        ],
    );
    assert!(
        wait_until(Duration::from_secs(20), || read_pid(&dir.join("helper"))
            .is_some()),
        "the Kache-led root didn't start"
    );
    let root = read_pid(&dir.join("main")).unwrap();
    let _helper = KillPids::new(vec![read_pid(&dir.join("helper")).unwrap()]);
    std::thread::sleep(Duration::from_millis(200));
    cancel(&run);
    // Within 3 s of the cancel (the fake daemon would exit by itself after
    // 30 s), before waiting for the shim, which waits for the root.
    assert!(
        wait_until(Duration::from_secs(3), || !ferric::procinfo::alive(root)
            || ferric::procinfo::is_zombie(root)),
        "a root that looks like the Kache daemon was spared the cancel"
    );
    let _ = run.wait();
}

#[test]
fn disabling_kache_withdraws_a_valid_daemon_exemption() {
    // The same verified daemon and helper as in the exemption test, but the
    // build runs with Kache off: no daemon is exempt, so both get the
    // build's cancel.
    let sb = Sandbox::new(1, STARTS_KACHE);
    let kache = fake_kache(&sb);
    let _cleanup = KillByExe(kache.clone());
    sb.kache_on(&kache);
    let dir = sb.root.join("off");
    fs::create_dir_all(&dir).unwrap();
    let state = sb.home().kache_runtime().join("daemon.state.json");
    let mut run = sb.cargo(
        &["build"],
        &[
            ("FERRIC_KACHE", "0"),
            ("K", kache.to_str().unwrap()),
            ("MODE", "daemon"),
            ("FERRIC_TEST_DAEMON", "daemon"),
            ("DIR", dir.to_str().unwrap()),
            ("STATE", state.to_str().unwrap()),
        ],
    );
    assert!(
        wait_until(Duration::from_secs(20), || read_pid(&dir.join("helper"))
            .is_some()),
        "the fake Kache didn't start"
    );
    let daemon = read_pid(&dir.join("main")).unwrap();
    let helper = read_pid(&dir.join("helper")).unwrap();
    let _helpers = KillPids::new(vec![helper]);
    std::thread::sleep(Duration::from_millis(200));
    cancel(&run);
    assert_eq!(run.wait(), Some(143));
    for (pid, what) in [(daemon, "daemon"), (helper, "helper")] {
        assert!(
            wait_until(Duration::from_secs(3), || !ferric::procinfo::alive(pid)
                || ferric::procinfo::is_zombie(pid)),
            "with Kache off, the {what} was still spared the cancel"
        );
    }
}

#[test]
fn a_kache_record_older_than_its_process_is_not_trusted() {
    // A state file written before the process it names started can't be
    // that daemon's (a reused pid): the process isn't spared.
    let sb = Sandbox::new(1, STARTS_KACHE);
    let kache = fake_kache(&sb);
    let _cleanup = KillByExe(kache.clone());
    sb.kache_on(&kache);
    let (mut run, daemon, helper) = daemon_run(&sb, &kache, "stale");
    let _helpers = KillPids::new(vec![helper]);
    std::thread::sleep(Duration::from_millis(200));
    cancel(&run);
    assert_eq!(run.wait(), Some(143));
    assert!(
        wait_until(Duration::from_secs(3), || !ferric::procinfo::alive(daemon)
            || ferric::procinfo::is_zombie(daemon)),
        "a daemon named by a record older than itself was spared"
    );
}

/// Entry point of the fake Kache (`FERRIC_TEST_DAEMON` set): `daemon`
/// writes Kache's state file naming itself, `stale` writes one dated before
/// it started (500 ms on macOS, whose start times are exact; 1.5 s on
/// Linux), `proxy` writes none; each starts a
/// helper in another process group, record both pids, then sleep. A no-op
/// in a normal test run.
#[test]
fn daemon_entry() {
    use std::os::unix::process::CommandExt as _;
    let Some(mode) = std::env::var_os("FERRIC_TEST_DAEMON") else {
        return;
    };
    let dir = std::path::PathBuf::from(std::env::var_os("DIR").unwrap());
    if mode == "daemon" || mode == "stale" {
        let state = std::env::var_os("STATE").unwrap();
        let updated = if mode == "daemon" {
            common::now_ms()
        } else if cfg!(target_os = "macos") {
            let me = i32::try_from(std::process::id()).unwrap();
            u128::from(ferric::procinfo::start_time(me).unwrap() / 1000) - 500
        } else {
            common::now_ms() - 1500
        };
        let record = format!(
            r#"{{"pid":{},"build_epoch":1,"phase":"ready","updated_at_ms":{updated}}}"#,
            std::process::id(),
        );
        fs::write(state, record).unwrap();
    }
    #[allow(
        clippy::zombie_processes,
        reason = "the fake daemon outlives its helper's test and is killed with it"
    )]
    let helper = std::process::Command::new("/bin/sleep")
        .arg("30")
        .process_group(0)
        .spawn()
        .unwrap();
    fs::write(dir.join("main"), std::process::id().to_string()).unwrap();
    fs::write(dir.join("helper"), helper.id().to_string()).unwrap();
    std::thread::sleep(Duration::from_secs(30));
}

/// Waits for pause point `point` under `dir` to be reached, then runs
/// `meanwhile` and releases it.
fn at_pause(dir: &Path, point: &str, meanwhile: impl FnOnce()) {
    assert!(
        wait_until(Duration::from_secs(20), || dir
            .join(format!("{point}.reached"))
            .exists()),
        "pause point {point} was never reached"
    );
    meanwhile();
    fs::write(dir.join(format!("{point}.go")), "").unwrap();
}

#[test]
fn the_root_is_never_reaped_behind_the_main_thread() {
    // The main thread is held just before it reaps the exited build for
    // over a second (several forwarder wakes): nothing else may reap it, or
    // the shim would lose its exit status.
    let sb = Sandbox::new(1, "exit 3");
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("retire.before-reap:{}", pauses.display());
    let trace = sb.root.join("trace");
    let mut run = sb.cargo(
        &["build"],
        &[
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_TRACE", trace.to_str().unwrap()),
        ],
    );
    let sweeps = |trace: &std::path::Path| {
        fs::read_to_string(trace)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.ends_with(" forwarder.sweep"))
            .count()
    };
    at_pause(&pauses, "retire.before-reap", || {
        // The forwarder keeps working while the exited build waits to be
        // reaped: two of its sweeps run during the pause.
        let before = sweeps(&trace);
        assert!(
            wait_until(Duration::from_secs(5), || sweeps(&trace) >= before + 2),
            "the forwarder never swept while the exited build waited to be reaped"
        );
    });
    assert_eq!(run.wait(), Some(3), "{}", run.stderr());
}

#[test]
fn a_cancel_queued_while_retiring_still_reaches_the_tree() {
    // The build child exits on its own, leaving a grandchild in another
    // group. A cancel that arrives just as the shim retires the child (queued
    // before the drain) must still reach that grandchild.
    let sb = Sandbox::new(
        1,
        &format!(
            "OWN_GROUP=1 {MARKED} &\nwhile [ ! -s \"$PIDFILE\" ]; do sleep 0.02; done\nexit 0"
        ),
    );
    let mark = sb.root.join("mark");
    let pidfile = sb.root.join("pid");
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("retire.before-drain:{}", pauses.display());
    let mut run = sb.cargo(
        &["build"],
        &[
            ("MARK", mark.to_str().unwrap()),
            ("PIDFILE", pidfile.to_str().unwrap()),
            ("FERRIC_TEST_PAUSE", &spec),
        ],
    );
    // The grandchild is recorded by identity before the cancel and the
    // release can end it (its pid could name another process after that).
    // Its pid file is written before the build child exits, so before the
    // retire pause.
    let mut cleanup = None;
    at_pause(&pauses, "retire.before-drain", || {
        let pid = read_pid(&pidfile).expect("the grandchild's pid");
        cleanup = Some(KillPids::new(vec![pid]));
        cancel(&run);
    });
    let _cleanup = cleanup;
    let _ = run.wait();
    assert!(
        wait_until(Duration::from_secs(3), || mark.exists()),
        "a cancel queued while retiring never reached the build's grandchild"
    );
}

#[test]
fn an_escalation_reaches_survivors_during_the_grace() {
    // The survivor ignores TERM but stops on INT. TERM is the cancel; INT,
    // sent while the shim is in its survivor grace, must reach it too.
    let sb = Sandbox::new(
        1,
        r#"perl -e 'setpgrp(0, 0); $SIG{TERM} = "IGNORE"; $SIG{INT} = sub { open my $f, ">", $ENV{MARK}; print $f "got"; close $f; exit 0 }; open my $p, ">", $ENV{PIDFILE}; print $p $$; close $p; sleep 30' &
trap 'exit 143' TERM
while :; do sleep 0.1; done"#,
    );
    let mark = sb.root.join("mark");
    let pidfile = sb.root.join("pid");
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("retire.grace-iter:{}", pauses.display());
    let mut run = sb.cargo(
        &["build"],
        &[
            ("MARK", mark.to_str().unwrap()),
            ("PIDFILE", pidfile.to_str().unwrap()),
            ("FERRIC_TEST_PAUSE", &spec),
        ],
    );
    assert!(wait_until(Duration::from_secs(15), || read_pid(&pidfile).is_some()));
    let _cleanup = KillPids::new(vec![read_pid(&pidfile).unwrap()]);
    std::thread::sleep(Duration::from_millis(200));
    cancel(&run);
    at_pause(&pauses, "retire.grace-iter", || {
        run.signal(libc::SIGINT);
        std::thread::sleep(Duration::from_millis(300));
    });
    let _ = run.wait();
    assert!(
        wait_until(Duration::from_secs(3), || mark.exists()),
        "an escalation during the grace never reached the survivor"
    );
}

#[test]
fn an_escalation_behind_a_backlog_of_cancels_still_reaches_survivors() {
    // The survivor ignores TERM but stops on INT. The forwarder is held at
    // a pause point before it reads the self-pipe while fifteen TERMs and
    // then an INT queue behind it, so the backlog exists by construction.
    // Once it reads them, the INT must reach the survivor while the TERMs'
    // later rounds still run, not after every TERM's rounds, by which time
    // the build has retired and the INT would be dropped.
    let sb = Sandbox::new(
        1,
        r#"perl -e 'setpgrp(0, 0); $SIG{TERM} = "IGNORE"; $SIG{INT} = sub { open my $f, ">", $ENV{MARK}; print $f "got"; close $f; exit 0 }; open my $p, ">", $ENV{PIDFILE}; print $p $$; close $p; sleep 30' &
trap 'exit 143' TERM
while :; do sleep 0.1; done"#,
    );
    let mark = sb.root.join("mark");
    let pidfile = sb.root.join("pid");
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let trace = sb.root.join("trace");
    let acks = sb.root.join("acks");
    let spec = format!("forwarder.before-read:{}", pauses.display());
    let mut run = sb.cargo(
        &["build"],
        &[
            ("MARK", mark.to_str().unwrap()),
            ("PIDFILE", pidfile.to_str().unwrap()),
            ("FERRIC_TEST_PAUSE", &spec),
            ("FERRIC_TEST_TRACE", trace.to_str().unwrap()),
            ("FERRIC_TEST_SIGNAL_ACK", acks.to_str().unwrap()),
        ],
    );
    let queued = || fs::metadata(&acks).map_or(0, |m| m.len());
    assert!(wait_until(Duration::from_secs(15), || read_pid(&pidfile).is_some()));
    let _cleanup = KillPids::new(vec![read_pid(&pidfile).unwrap()]);
    // The launch's wake record reaches the pipe first: the forwarder pauses
    // before reading it, and every signal below queues behind it.
    // Each signal is sent only once the handler queued the previous one
    // (its acknowledgement), so none coalesce: the backlog is exact.
    at_pause(&pauses, "forwarder.before-read", || {
        for sig in std::iter::repeat_n(libc::SIGTERM, 15).chain([libc::SIGINT]) {
            let before = queued();
            run.signal(sig);
            assert!(
                wait_until(Duration::from_secs(5), || queued() > before),
                "the shim never queued signal {sig}"
            );
        }
    });
    let _ = run.wait();
    // The backlog was real: one read carried the INT behind many TERMs.
    let text = fs::read_to_string(&trace).unwrap_or_default();
    let (term, int) = (libc::SIGTERM.to_string(), libc::SIGINT.to_string());
    let deepest = text
        .lines()
        .filter_map(|line| line.split_once(" forwarder.read ").map(|(_, sigs)| sigs))
        .filter_map(|sigs| {
            let sigs: Vec<&str> = sigs.split(',').collect();
            let at = sigs.iter().position(|s| *s == int)?;
            Some(sigs[..at].iter().filter(|s| **s == term).count())
        })
        .max();
    assert_eq!(
        deepest,
        Some(15),
        "the INT didn't queue behind all fifteen TERMs: {text}"
    );
    assert!(
        wait_until(Duration::from_secs(3), || mark.exists()),
        "an escalation queued behind a backlog of cancels never reached the survivor"
    );
}

#[test]
fn a_failed_launch_under_the_launch_lock_ends_cleanly() {
    // The child fails its setup while the shim holds the launch lock across
    // the fork, and a cancel arrives meanwhile: the shim ends with 70 and its
    // message, never hangs, and the build never runs.
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!("launch.after-fork:{}", pauses.display());
    let mut run = sb.cargo(
        &["build"],
        &[
            ("FERRIC_TEST_FAULT", "child-setup"),
            ("FERRIC_TEST_PAUSE", &spec),
        ],
    );
    at_pause(&pauses, "launch.after-fork", || {
        cancel(&run);
        std::thread::sleep(Duration::from_millis(400));
    });
    let code = run.wait();
    assert!(matches!(code, Some(70 | 143)), "{code:?}: {}", run.stderr());
    assert!(
        sb.log_lines().is_empty(),
        "a build ran after a failed launch"
    );
}

#[test]
fn a_launch_cancelled_before_it_starts_is_abandoned_and_reaped() {
    // A cancel that arrives before the child is published: the child is
    // abandoned (it exits without exec) through the same wait, retire and
    // reap as any build, and the shim ends with the cancel's signal.
    let sb = Sandbox::new(1, r#"echo ran >> "$LOG""#);
    let pauses = sb.root.join("pauses");
    fs::create_dir_all(&pauses).unwrap();
    let spec = format!(
        "launch.before-fork:{0},abandon.before-wait:{0}",
        pauses.display()
    );
    let mut run = sb.cargo(&["build"], &[("FERRIC_TEST_PAUSE", &spec)]);
    at_pause(&pauses, "launch.before-fork", || {
        cancel(&run);
        std::thread::sleep(Duration::from_millis(200));
    });
    at_pause(&pauses, "abandon.before-wait", || {
        std::thread::sleep(Duration::from_millis(400));
    });
    assert_eq!(run.wait(), Some(143), "{}", run.stderr());
    assert!(sb.log_lines().is_empty(), "a cancelled build ran");
}
