//! The shared harness of the shim's end-to-end contract tests: the real
//! `ferric` shim runs in its own process group under a supervisor with a
//! hard deadline and a live process cap, and the whole group is killed at
//! the end, so a regression can never run away on the machine. Fake
//! `cargo` scripts only; no real builds.
#![allow(dead_code, reason = "each test crate uses part of the harness")]

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use ferric::home::{Home, Pool};
use ferric::slots;
use tempfile::TempDir;

pub const FERRIC: &str = env!("CARGO_BIN_EXE_ferric");
pub const DEADLINE: Duration = Duration::from_secs(45);
pub const MAX_PROCS: usize = 40;

pub fn write_script(path: &std::path::Path, text: &str) {
    let status = Command::new("/bin/sh")
        .env_clear()
        .args([
            "-c",
            r#"printf '%s' "$2" > "$1" && /bin/chmod 755 "$1""#,
            "sh",
        ])
        .arg(path)
        .arg(text)
        .status()
        .unwrap();
    assert!(status.success(), "write {}: {status}", path.display());
}

/// A shim run in its own process group, watched until it ends. The shim
/// leads the group ([`ferric::sig::ChildGroup`]). While it is unreaped, the
/// group is signalled as a group. When it exits, [`Supervised::wait`] first
/// records the group's members by identity (the group id is still the
/// shim's), then reaps it, as a real parent would (a zombie would keep the
/// group from ever reading as empty). After the reap nothing is sent to
/// the group: the drop stops the members by identity.
pub struct Supervised {
    pub child: ferric::sig::ChildGroup,
    pub pgid: i32,
    pub started: Instant,
    pub max_live: usize,
    /// The supervisor stops the shim after this long ([`DEADLINE`] unless a
    /// test sets another with [`Supervised::with_deadline`]).
    pub deadline: Duration,
    /// The group's members when the shim was reaped ([`Supervised::reap`]):
    /// the group can't be signalled after that, so the drop stops these by
    /// identity instead.
    members: Vec<ferric::procinfo::Ident>,
}

impl Supervised {
    pub fn spawn(mut cmd: Command) -> Supervised {
        let child = retry_busy(|| ferric::sig::ChildGroup::spawn(&mut cmd));
        let pgid = child.pgid();
        Supervised {
            child,
            pgid,
            started: Instant::now(),
            max_live: 1,
            deadline: DEADLINE,
            members: Vec::new(),
        }
    }

    /// The same run, stopped by the supervisor only after `deadline` (a
    /// test whose own bounds are longer than [`DEADLINE`]).
    #[must_use]
    pub fn with_deadline(mut self, deadline: Duration) -> Supervised {
        self.deadline = deadline;
        self
    }

    pub fn live(&self) -> usize {
        ferric::procinfo::all()
            .unwrap_or_default()
            .iter()
            .filter(|p| {
                ferric::procinfo::pgid(p.pid) == Some(self.pgid)
                    && !ferric::procinfo::is_zombie(p.pid)
            })
            .count()
    }

    /// The shim's exit status once it has exited, without reaping it (a
    /// reap the test did itself still reports the status it got).
    pub fn exited(&mut self) -> Option<std::process::ExitStatus> {
        match self.child.exited() {
            Ok(status) => status,
            Err(_) => self.child.try_wait().ok().flatten(),
        }
    }

    /// Polls until the shim exits, enforcing the deadline and the process
    /// cap (killing the group if either is broken). Returns its exit code.
    /// The shim is reaped (see [`Supervised`]).
    pub fn wait(&mut self) -> Option<i32> {
        loop {
            self.max_live = self.max_live.max(self.live());
            let status = match self.child.exited() {
                Ok(Some(status)) => {
                    self.reap();
                    Some(status)
                }
                Ok(None) => None,
                // Reaped already (by the test): the status `std` kept.
                Err(_) => self.child.try_wait().ok().flatten(),
            };
            if let Some(status) = status {
                return status.code().or_else(|| {
                    std::os::unix::process::ExitStatusExt::signal(&status).map(|s| 128 + s)
                });
            }
            if self.started.elapsed() > self.deadline || self.max_live > MAX_PROCS {
                self.kill_group();
                panic!(
                    "supervisor stopped the shim: {:?} elapsed, {} live processes",
                    self.started.elapsed(),
                    self.max_live
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// `sig` to the shim itself (the test's own unreaped child; refused
    /// after the reap).
    pub fn signal(&self, sig: i32) {
        let _ = self.child.signal_leader(sig);
    }

    /// SIGKILL to the shim's whole group, while the shim is unreaped (the
    /// guard refuses it after a reap).
    pub fn kill_group(&self) {
        let _ = self.child.signal(libc::SIGKILL);
    }

    /// Reaps the shim now (as its real parent would), after it was killed
    /// or exited. Its group's members are recorded by identity first, while
    /// the group id is still the shim's, and the drop stops them.
    pub fn reap(&mut self) {
        if let Ok(pids) = ferric::procinfo::group_members(self.pgid) {
            self.members = pids
                .into_iter()
                .filter(|&pid| pid != self.pgid)
                .filter_map(|pid| ferric::procinfo::ident(pid).ok().flatten())
                .filter(|id| id.pgid == self.pgid)
                .collect();
        }
        let _ = self.child.wait();
    }
}

impl Supervised {
    /// After the reap: the recorded members, and the group's members now
    /// (forks since the reap) but only while a recorded member is still in
    /// the group, before and after they are listed. A group with a member
    /// never emptied, so its id is still this group's: never another one's.
    fn members_by_identity(&self) -> Vec<ferric::procinfo::Ident> {
        let still_in = || {
            self.members.iter().any(|m| {
                found(m.pid).is_some_and(|now| {
                    now.start == m.start && now.uniq == m.uniq && now.pgid == self.pgid
                })
            })
        };
        let mut targets = self.members.clone();
        if still_in() {
            let now: Vec<_> = ferric::procinfo::group_members(self.pgid)
                .unwrap_or_default()
                .into_iter()
                .filter_map(found)
                .filter(|id| id.pgid == self.pgid)
                .collect();
            if still_in() {
                targets.extend(now);
            }
        }
        targets
    }
}

impl Drop for Supervised {
    fn drop(&mut self) {
        // After the reap, only by identity (never a group signal); before
        // it, the group, and then the reap.
        if self.child.is_reaped() {
            for id in self.members_by_identity() {
                send(&id, libc::SIGKILL);
            }
        } else {
            let _ = self.child.signal(libc::SIGKILL);
            let _ = self.child.wait();
        }
    }
}

/// The identity of the process `pid`, read when a test finds it (a process
/// that isn't the test's own child: a holder, a build's grandchild). Every
/// later signal to it goes through [`ferric::procinfo::signal`] with this
/// identity, so a reused pid is never hit. `None`: no such process.
pub fn found(pid: i32) -> Option<ferric::procinfo::Ident> {
    ferric::procinfo::ident(pid).ok().flatten()
}

/// `sig` to the process `who` (see [`found`]); `true` once delivered.
pub fn send(who: &ferric::procinfo::Ident, sig: i32) -> bool {
    matches!(
        ferric::procinfo::signal(who, sig),
        Ok(ferric::procinfo::Sent::Delivered)
    )
}

/// `pid` by identity if it runs as a ferric holder (its argv0), read
/// before and after the argv check, so the check is on that process.
pub fn holder(pid: i32) -> Option<ferric::procinfo::Ident> {
    let before = found(pid)?;
    let is_holder = ferric::procinfo::argv(pid)
        .and_then(|argv| argv.into_iter().next())
        .is_some_and(|arg| arg == ferric::holder::HOLDER_ARGV0);
    (is_holder && found(pid) == Some(before)).then_some(before)
}

/// The holder of the shim `shim`: its child that runs as a holder, by
/// identity ([`holder`]).
pub fn holder_of(shim: i32) -> Option<ferric::procinfo::Ident> {
    ferric::procinfo::child_pids(shim)
        .ok()?
        .into_iter()
        .find_map(|pid| holder(pid).filter(|h| h.ppid == shim))
}

/// A set-up FERRIC_HOME, a workspace and a fake real cargo.
pub struct Sandbox {
    _tmp: TempDir,
    pub root: PathBuf,
}

impl Sandbox {
    /// `fake` is the body of the fake real cargo (a `/bin/sh` script).
    pub fn new(build_slots: usize, fake: &str) -> Sandbox {
        let tmp = TempDir::new().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        for dir in ["real", "ws/src", "ws/target/debug/.fingerprint"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        fs::write(
            root.join("ws/Cargo.toml"),
            "[package]\nname = \"w\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let real = root.join("real/cargo");
        write_script(&real, &format!("#!/bin/sh\n{fake}\n"));
        let sb = Sandbox { _tmp: tmp, root };
        let status = sb
            .command(FERRIC)
            .args(["setup", "--slots", &build_slots.to_string()])
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "ferric setup failed");
        sb
    }

    pub fn home(&self) -> Home {
        Home::at(self.root.join("home"))
    }

    pub fn enable_check_slot(&self) -> bool {
        let mut setup = self.command(FERRIC);
        setup.args(["setup", "--check-slot"]);
        setup.output().unwrap().status.success()
    }

    pub fn log(&self) -> PathBuf {
        self.root.join("log")
    }

    pub fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut cmd = Command::new(program);
        cmd.env_clear()
            .current_dir(self.root.join("ws"))
            .env("HOME", &self.root)
            .env("FERRIC_HOME", self.root.join("home"))
            .env(
                "PATH",
                format!(
                    "{}:{}:/usr/bin:/bin",
                    self.root.join("home/bin").display(),
                    self.root.join("real").display()
                ),
            )
            .env("LOG", self.log())
            .env("FERRIC_KACHE", "0")
            // The background incremental sweep stays off in the tests (the
            // prune tests start it on purpose).
            .env("FERRIC_PRUNE_SWEEP", "0")
            // The free-space floor reads 10 TiB free (debug builds), so a
            // host with little free space doesn't make every test wait or
            // refuse. The space tests set their own value.
            .env("FERRIC_TEST_FREE_BYTES", "10995116277760")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        cmd
    }

    /// `cargo <args>` through the shim.
    pub fn cargo(&self, args: &[&str], envs: &[(&str, &str)]) -> Supervised {
        let mut cmd = self.command(self.root.join("home/bin/cargo"));
        cmd.args(args);
        for (k, v) in envs {
            cmd.env(k, v);
        }
        Supervised::spawn(cmd)
    }

    pub fn log_lines(&self) -> Vec<String> {
        fs::read_to_string(self.log())
            .unwrap_or_default()
            .lines()
            .map(str::to_owned)
            .collect()
    }

    pub fn pool(&self, pool: Pool) -> PathBuf {
        self.home().pool_dir(pool)
    }

    /// Takes the build slot as the test itself (so a shim must wait).
    pub fn hold_build_slot(&self) -> HeldSlot {
        hold_slot(&self.pool(Pool::Build), "build")
    }

    pub fn waiting(&self) -> usize {
        slots::usage(&self.pool(Pool::Build))
            .map(|u| u.waiting.len())
            .unwrap_or(0)
    }
}

/// A slot the test holds, its record naming a real child of the test (a
/// stand-in for an unrelated build: never a made-up pid). Dropping it frees
/// the slot and ends the stand-in by its exact pid.
pub struct HeldSlot {
    _file: fs::File,
    stand_in: std::process::Child,
}

impl Drop for HeldSlot {
    fn drop(&mut self) {
        let _ = ferric::sig::kill_child(&mut self.stand_in);
        let _ = self.stand_in.wait();
    }
}

/// Takes a free slot of the pool `dir` (named `pool`) as the test. The test
/// process is an ancestor of every shim it runs: a record naming it would
/// read as "unknown" to them. The record names a real child of the test
/// instead, which is no shim's ancestor, as an unrelated build's would be.
pub fn hold_slot(dir: &std::path::Path, pool: &str) -> HeldSlot {
    let stand_in = Command::new("/bin/sleep").arg("600").spawn().unwrap();
    let pid = stand_in.id();
    let entry = slots::Entry::current(pool, "test-holder");
    let file = slots::try_acquire(dir, &entry)
        .unwrap()
        .expect("free slot")
        .1;
    let unrelated = slots::Entry {
        pid,
        start: ferric::procinfo::start_time(i32::try_from(pid).unwrap()).unwrap_or(1),
        ..entry
    };
    slots::write_record(&file, &unrelated).unwrap();
    HeldSlot {
        _file: file,
        stand_in,
    }
}

/// Runs `attempt` until it stops failing as busy. A copy of an executable
/// that another thread still has open for writing (or that a forked child of
/// another test thread holds) is busy until that closes: the attempt is made
/// again for a few seconds.
pub fn retry_busy<T>(mut attempt: impl FnMut() -> std::io::Result<T>) -> T {
    let mut tries = 0;
    loop {
        match attempt() {
            Err(error) if error.kind() == std::io::ErrorKind::ExecutableFileBusy && tries < 100 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(50));
            }
            other => return other.expect("spawn"),
        }
    }
}

/// Spawns `command`, again while its executable is busy.
pub fn spawn_retrying_busy(command: &mut Command) -> std::process::Child {
    retry_busy(|| command.spawn())
}

pub fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if cond() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    cond()
}

/// Kills every process running `exe` when dropped (a test's own daemons,
/// which live outside the test's process group). Each one is read by
/// identity before and after its executable is checked, so the check and
/// the signal are on the same process.
pub struct KillByExe(pub PathBuf);

impl Drop for KillByExe {
    fn drop(&mut self) {
        let Ok(meta) = fs::metadata(&self.0) else {
            return;
        };
        let id = (
            std::os::unix::fs::MetadataExt::dev(&meta),
            std::os::unix::fs::MetadataExt::ino(&meta),
        );
        for p in ferric::procinfo::all().unwrap_or_default() {
            let Some(before) = found(p.pid) else {
                continue;
            };
            if ferric::procinfo::exe_id(p.pid) == Some(id) && found(p.pid) == Some(before) {
                send(&before, libc::SIGKILL);
            }
        }
    }
}

impl Supervised {
    /// Everything the shim wrote to stdout (call after [`Supervised::wait`]).
    pub fn stdout(&mut self) -> String {
        let mut text = String::new();
        if let Some(mut pipe) = self.child.take_stdout() {
            let _ = std::io::Read::read_to_string(&mut pipe, &mut text);
        }
        text
    }

    /// Everything the shim wrote to stderr (call after [`Supervised::wait`]).
    pub fn stderr(&mut self) -> String {
        let mut text = String::new();
        if let Some(mut pipe) = self.child.take_stderr() {
            let _ = std::io::Read::read_to_string(&mut pipe, &mut text);
        }
        text
    }
}

impl Sandbox {
    /// Writes ferric's `config.toml`.
    pub fn config(&self, text: &str) {
        fs::write(self.home().config_path(), text).unwrap();
    }

    /// Turns Kache on with `bin` as the configured Kache binary (from the
    /// config file) and a Kache cargo shim that runs the real cargo.
    pub fn kache_on(&self, bin: &std::path::Path) {
        let home = self.home();
        fs::create_dir_all(home.kache_shim_dir()).unwrap();
        fs::create_dir_all(home.kache_runtime()).unwrap();
        fs::write(
            home.kache_config(),
            ferric::kacheenv::config_template(&home),
        )
        .unwrap();
        let shim = self.root.join("tools/kache-shim");
        fs::create_dir_all(shim.parent().unwrap()).unwrap();
        write_script(&shim, "#!/bin/sh\nexec \"$KACHE_REAL_CARGO\" \"$@\"\n");
        let _ = fs::remove_file(home.kache_shim());
        std::os::unix::fs::symlink(&shim, home.kache_shim()).unwrap();
        self.config(&format!(
            "[kache]\nenabled = true\nbin = \"{}\"\n",
            bin.display()
        ));
    }
}

/// Kills the listed processes when dropped (a test's processes that left
/// its process group). Each is recorded by identity when it is listed, and
/// stopped by that identity ([`send`]), never by a bare pid.
pub struct KillPids(Vec<ferric::procinfo::Ident>);

impl KillPids {
    pub fn new(pids: Vec<i32>) -> KillPids {
        KillPids(pids.into_iter().filter_map(found).collect())
    }

    /// For processes already found by identity.
    pub fn of(ids: Vec<ferric::procinfo::Ident>) -> KillPids {
        KillPids(ids)
    }
}

impl Drop for KillPids {
    fn drop(&mut self) {
        for who in &self.0 {
            send(who, libc::SIGKILL);
        }
    }
}

/// The pid written in `path`.
pub fn read_pid(path: &std::path::Path) -> Option<i32> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

/// Unix time in ms.
pub fn now_ms() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis()
}
