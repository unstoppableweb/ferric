//! Seeding admission and silent-loss detection (phase 03).
//!
//! With Kache on, a new target is admitted for seeding one at a time, and
//! only after an idle donor is available: Kache seeds a new target from a
//! tracked one at the start of its build, but two new targets started
//! together can leave one unseeded, and Kache says nothing about it (the
//! qualification measured 672 per-unit restores instead of 1). This module
//! holds the pieces the shim's admission loop uses:
//! - eligibility ([`unsupported_invocation`]);
//! - the daemon check ([`ensure_daemon`]);
//! - the compiler identity Kache matches donors on ([`compiler`]);
//! - eligible donors and their idleness ([`donors`], [`idle`]);
//! - the outcome, read from Kache's log after the build ([`seeded_in_log`]),
//!   and its events.
//!
//! The seed window itself (releasing the `seed` slot when Kache logs the
//! seed, 6 s after `T/.rustc_info.json` appears, or at the cap) runs in the
//! holder, which keeps the slot's lock: see `holder` (`seedwatch`).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::config::Config;
use crate::home::Home;
use crate::{escape_controls, escape_path};

/// The outcome of seeding admission for one build.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Kache logged the seed.
    Seeded {
        /// Units seeded.
        units: u64,
        /// The donor target.
        donor: String,
    },
    /// An idle eligible donor existed, but Kache didn't seed (a silent loss).
    Lost {
        /// The idle donors at admission.
        donors: Vec<PathBuf>,
    },
    /// No eligible donor: this build is the pre-warm.
    NoEligibleDonor,
    /// Donors stayed busy past the budget.
    NoIdleDonor,
    /// The `seed` slot wait spent the budget.
    SeedWaitTimeout,
    /// Kache's daemon couldn't be made to run.
    DaemonUnavailable,
    /// The invocation disables Kache's seeding.
    UnsupportedInvocation,
    /// The build's profile isn't the host `debug` one Kache seeds.
    UnseedableProfile,
    /// The build targets another triple: its units aren't the host ones
    /// Kache seeds.
    CrossTarget,
    /// The workspace has no `Cargo.lock`: Kache seeds the packages it lists,
    /// so it has nothing to seed.
    NoLockfile,
    /// The workspace's `Cargo.lock` can't be read or parsed, or lists no
    /// package Kache seeds (only path packages, or registry names a path
    /// package also uses).
    NothingToSeed,
}

impl Outcome {
    /// Its name in events and `ferric seeds`.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Outcome::Seeded { .. } => "seeded",
            Outcome::Lost { .. } => "lost",
            Outcome::NoEligibleDonor => "no_eligible_donor",
            Outcome::NoIdleDonor => "no_idle_donor",
            Outcome::SeedWaitTimeout => "seed_wait_timeout",
            Outcome::DaemonUnavailable => "daemon_unavailable",
            Outcome::UnsupportedInvocation => "unsupported_invocation",
            Outcome::UnseedableProfile => "unseedable_profile",
            Outcome::CrossTarget => "cross_target",
            Outcome::NoLockfile => "no_lockfile",
            Outcome::NothingToSeed => "nothing_to_seed",
        }
    }
}

/// Whether `args` disables Kache's seeding: `--manifest-path`, `--config`,
/// `-C` or `-Z` anywhere before `--` (in any spelling).
#[must_use]
pub fn unsupported_invocation(args: &[OsString]) -> bool {
    args.iter()
        .filter_map(|a| a.to_str())
        .take_while(|a| *a != "--")
        .any(|a| {
            a == "--manifest-path"
                || a.starts_with("--manifest-path=")
                || a == "--config"
                || a.starts_with("--config=")
                || a == "-C"
                || (a.starts_with("-C") && !a.starts_with("--"))
                || a == "-Z"
                || (a.starts_with("-Z") && !a.starts_with("--"))
        })
}

/// One admission's seed budget: the time actually spent in donor waits and
/// `seed` waits, added up across every pass (other waits don't count).
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    spent: Duration,
    limit: Duration,
}

impl Budget {
    /// `donor_wait_s + seed_wait_s` from `cfg`.
    #[must_use]
    pub fn new(cfg: &Config) -> Budget {
        Budget {
            spent: Duration::ZERO,
            limit: Duration::from_secs(cfg.seed.donor_wait_s.saturating_add(cfg.seed.seed_wait_s)),
        }
    }

    /// What's left.
    #[must_use]
    pub fn left(&self) -> Duration {
        self.limit.saturating_sub(self.spent)
    }

    /// Whether it is spent.
    #[must_use]
    pub fn spent(&self) -> bool {
        self.left().is_zero()
    }

    /// Adds the time since `since` to what's spent.
    pub fn charge(&mut self, since: Instant) {
        self.spent = self.spent.saturating_add(since.elapsed()).min(self.limit);
    }

    /// The milliseconds spent so far.
    #[must_use]
    pub fn spent_ms(&self) -> u64 {
        u64::try_from(self.spent.as_millis()).unwrap_or(u64::MAX)
    }
}

/// Runs `command` until `deadline`, killing it (and what it started) if
/// it's still running then. Its stdout is collected by a
/// [`crate::pipes::Collector`]: after it exits, collection must reach EOF
/// within [`crate::pipes::GRACE`] (never past `deadline`) and stay under
/// 1 MiB. Output still held open by something it started, or too large,
/// counts as no answer.
/// `None`: it couldn't start, ran out of time, or its output was incomplete.
pub(crate) fn run_until(
    command: std::process::Command,
    deadline: Instant,
) -> Option<std::process::Output> {
    run_until_capped(command, deadline, 1 << 20)
}

/// [`run_until`] with stdout capped at `cap` bytes instead of 1 MiB, for a
/// command whose answer grows with the machine (`kache clean --dry-run
/// --json` lists every tracked target).
pub(crate) fn run_until_capped(
    mut command: std::process::Command,
    deadline: Instant,
    cap: usize,
) -> Option<std::process::Output> {
    // In ferric's own process group, so a terminal's Ctrl-C or hangup (or
    // a supervisor's group kill) reaches it with ferric. On a timeout, what
    // it started is killed too (see `kill_descendants`).
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .ok()?;
    let collector = child
        .stdout
        .take()
        .map(|pipe| crate::pipes::Collector::start(pipe, cap));
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            _ => {
                if let Ok(pid) = i32::try_from(child.id()) {
                    kill_descendants(pid);
                }
                let _ = crate::sig::kill_child(&mut child);
                let _ = child.wait();
                if let Some(collector) = collector {
                    let _ = collector.finish(Instant::now());
                }
                return None;
            }
        }
    };
    let stdout = match collector {
        Some(collector) => collector.finish(deadline.min(Instant::now() + crate::pipes::GRACE))?,
        None => Vec::new(),
    };
    Some(std::process::Output {
        status,
        stdout,
        stderr: Vec::new(),
    })
}

/// Kills what `root` (a child of this process, still unreaped, so its pid
/// can't be reused) started, before the caller kills `root`:
/// - `root` is stopped first, so it starts nothing more;
/// - its descendants still in this process's session are stopped, in rounds
///   until a fresh snapshot finds no new one;
/// - then each is SIGKILLed.
///
/// Only a proven descendant is touched. A snapshot's parent links can be
/// stale (a pid reused while the table was read), so a child joins only
/// through a parent that is already a stopped member and is re-read as
/// that same process after the child ([`vouched_children`]). A member is
/// used as a parent only once its stop is confirmed: a stopped process
/// can't fork. Every signal is identity-bound (`procinfo::signal`), so a
/// pid reused since a read is never hit.
///
/// A descendant in another session (a daemon that detached with `setsid`,
/// such as the one `kache daemon start` launches) is left alone: it serves
/// other builds. The session is checked before the stop and again once the
/// stop is confirmed (a stopped process can't call `setsid`). One that
/// detached in between is continued and left alone.
fn kill_descendants(root: i32) {
    crate::fault::pause("probe.before-cleanup");
    // `root` is this process's unreaped child (`sig` checks it).
    let _ = crate::sig::kill_own_child(root, libc::SIGSTOP);
    let Ok(Some(root_id)) = crate::procinfo::ident(root) else {
        return;
    };
    // The root's stop is confirmed before its children count: until then
    // it could still fork.
    if !stop_confirmed(root) {
        return;
    }
    // SAFETY: getsid(0) reads this process's own session.
    let session = unsafe { libc::getsid(0) };
    // SAFETY: getsid only reads; it fails (-1) for a pid in another
    // session on macOS, which never equals this session.
    let in_session = |pid: i32| unsafe { libc::getsid(pid) } == session;
    let mut members: Vec<crate::procinfo::Ident> = vec![root_id];
    // Children left alone (detached, or not provably stopped), by identity,
    // so later passes don't try them again.
    let mut spared: Vec<(i32, u64)> = Vec::new();
    // Each fresh snapshot is walked to its end: a member added in it can
    // vouch for its own children in the same snapshot, so the depth of the
    // tree is never capped. Members are stopped and can't fork, so a fresh
    // snapshot that adds nobody ends the walk. The snapshot cap only guards
    // against a process table that never settles.
    for _ in 0..100 {
        let Ok(processes) = crate::procinfo::all() else {
            break;
        };
        let read = |pid: i32| crate::procinfo::ident(pid).ok().flatten();
        let mut added_in_snapshot = 0;
        loop {
            let mut new = 0;
            for id in vouched_children(&processes, &members, read) {
                if spared.contains(&(id.pid, id.start)) {
                    continue;
                }
                if !in_session(id.pid) {
                    spared.push((id.pid, id.start));
                    continue;
                }
                crate::fault::pause("probe.before-stop");
                if !matches!(
                    crate::procinfo::signal(&id, libc::SIGSTOP),
                    Ok(crate::procinfo::Sent::Delivered)
                ) {
                    spared.push((id.pid, id.start));
                    continue;
                }
                if crate::fault::active("probe-stop-unconfirmed") || !stop_confirmed(id.pid) {
                    // Not provably stopped (it exited, or the stop is still
                    // pending): it can't vouch for children, and a kill
                    // could reach it after it detached. Continue it, so a
                    // pending stop can't take effect later with nobody to
                    // resume it, and leave it alone.
                    let _ = crate::procinfo::signal(&id, libc::SIGCONT);
                    crate::fault::trace("probe.unconfirmed-continued");
                    spared.push((id.pid, id.start));
                    continue;
                }
                if !in_session(id.pid) {
                    // It detached between the check and the stop: a daemon now.
                    let _ = crate::procinfo::signal(&id, libc::SIGCONT);
                    crate::fault::trace("probe.detached-spared");
                    spared.push((id.pid, id.start));
                    continue;
                }
                members.push(id);
                new += 1;
            }
            if new == 0 {
                break;
            }
            added_in_snapshot += new;
        }
        if added_in_snapshot == 0 {
            break;
        }
    }
    for id in members.iter().skip(1) {
        let _ = crate::procinfo::signal(id, libc::SIGKILL);
    }
}

/// Waits briefly (up to 200 ms) for `pid`'s stop to show in the process
/// table: a SIGSTOP is delivered asynchronously.
fn stop_confirmed(pid: i32) -> bool {
    let until = Instant::now() + Duration::from_millis(200);
    loop {
        if crate::procinfo::is_stopped(pid) {
            return true;
        }
        if Instant::now() >= until {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The processes in `processes` (one snapshot) that are proven children of
/// a member, with their fresh identities. A snapshot record joins only if:
/// - its parent pid is a member's, and the snapshot shows that pid with the
///   member's start time (else the record's parent may be a stranger that
///   reused the pid);
/// - a fresh read of it shows the same start time and the same parent;
/// - a re-read of the member after that read still shows the member, so
///   the parent pid was the member's the whole time.
fn vouched_children(
    processes: &[crate::procinfo::Proc],
    members: &[crate::procinfo::Ident],
    read: impl Fn(i32) -> Option<crate::procinfo::Ident>,
) -> Vec<crate::procinfo::Ident> {
    let mut found = Vec::new();
    for p in processes {
        if members.iter().any(|m| m.pid == p.pid) {
            continue;
        }
        let Some(parent) = members.iter().find(|m| m.pid == p.ppid) else {
            continue;
        };
        if !processes
            .iter()
            .any(|q| q.pid == parent.pid && q.start == parent.start)
        {
            continue;
        }
        let Some(id) = read(p.pid) else {
            continue;
        };
        if id.start != p.start || id.ppid != parent.pid {
            continue;
        }
        if read(parent.pid).is_none_or(|now| now.start != parent.start) {
            continue;
        }
        found.push(id);
    }
    found
}

/// Whether Kache's daemon reports itself running (`kache daemon status`
/// exits 0 even without one, so its output decides), asking no later than
/// `deadline`.
fn daemon_running(home: &Home, cfg: &Config, deadline: Instant) -> bool {
    let command =
        crate::kacheenv::kache_command(home, cfg, None, &["daemon".into(), "status".into()]);
    run_until(command, deadline).is_some_and(|out| {
        let text = String::from_utf8_lossy(&out.stdout).to_lowercase();
        out.status.success() && text.contains("running") && !text.contains("not running")
    })
}

/// Makes sure Kache's daemon is running, holding no locks: starts it if it
/// isn't, and waits for it. Everything, the `status` and `start` commands
/// included, fits in 10 s. `false`: unavailable.
#[must_use]
pub fn ensure_daemon(home: &Home, cfg: &Config) -> bool {
    let deadline = Instant::now() + Duration::from_secs(10);
    if daemon_running(home, cfg, deadline) {
        return true;
    }
    let start = crate::kacheenv::kache_command(home, cfg, None, &["daemon".into(), "start".into()]);
    let _ = run_until(start, deadline);
    while Instant::now() < deadline {
        if daemon_running(home, cfg, deadline) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    false
}

/// A compiler's identity: what donors are matched on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Compiler {
    /// The `release:` line of `rustc -vV` (the registry's `rustc`, shown
    /// in `ferric targets`; donors aren't matched on it).
    pub release: String,
    /// All of `rustc -vV`'s output, as is: a donor matches when cargo's
    /// rustc cache in it holds exactly this ([`built_by`]).
    pub verbose: String,
}

/// Whether `args` can build at all: not with `-h`, `--help`, `-V` or
/// `--version` before `--`, nor `cargo help`. Only a build that ran may
/// change a target's recorded compiler.
#[must_use]
pub fn builds(args: &[OsString]) -> bool {
    let flags = args
        .iter()
        .filter_map(|a| a.to_str())
        .take_while(|a| *a != "--")
        .any(|a| matches!(a, "-h" | "--help" | "-V" | "--version"));
    !flags && crate::shim::subcommand(args) != Some("help")
}

/// The identity of the compiler cargo will run for `args` from `cwd`, with
/// the build's environment and its `+toolchain` ([`cargo_rustc`]). `-C
/// <dir>` moves where cargo's config is found; `cargo install` reads it
/// from `--path`'s directory, or with no `--path` only from `$CARGO_HOME`.
/// `rustc` runs from `cwd` either way: rustup picks the toolchain from
/// where cargo was invoked. `None`: unknown, so seeding
/// doesn't apply, and the target's recorded identity is cleared. A
/// command-line `--config` makes it unknown: it can name another compiler,
/// and ferric doesn't evaluate it.
#[must_use]
pub fn compiler(cwd: &Path, args: &[OsString], env: &[(OsString, OsString)]) -> Option<Compiler> {
    // Bounded, so a stalled compiler or wrapper can't hang the shim before
    // admission (no slots are held yet). Generous, as rustup may be
    // installing the toolchain: a timeout leaves the compiler unknown, so
    // the build isn't seeded (it runs cold).
    probe_compiler(cwd, args, env, Instant::now() + Duration::from_secs(120))
}

/// [`compiler`], with `rustc -vV` (and anything it started) killed if it
/// hasn't answered by `deadline`: then `None`, unknown. For a caller that
/// must answer in time (`ferric prewarm --wait`).
#[must_use]
pub fn compiler_by(
    cwd: &Path,
    args: &[OsString],
    env: &[(OsString, OsString)],
    deadline: Instant,
) -> Option<Compiler> {
    probe_compiler(cwd, args, env, deadline)
}

fn probe_compiler(
    cwd: &Path,
    args: &[OsString],
    env: &[(OsString, OsString)],
    deadline: Instant,
) -> Option<Compiler> {
    let (dir, local) = config_origin(cwd, args)?;
    let mut command = std::process::Command::new(cargo_rustc_from(&dir, cwd, env, local)?);
    command
        .arg("-vV")
        .current_dir(cwd)
        .env_clear()
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    if let Some(toolchain) = args
        .first()
        .and_then(|a| a.to_str())
        .and_then(|a| a.strip_prefix('+'))
    {
        command.env("RUSTUP_TOOLCHAIN", toolchain);
    }
    let output = run_until(command, deadline)?;
    if !output.status.success() {
        return None;
    }
    let verbose = String::from_utf8(output.stdout).ok()?;
    let release = verbose
        .lines()
        .find_map(|line| line.strip_prefix("release: ").map(str::to_owned))?;
    Some(Compiler { release, verbose })
}

/// Where cargo finds its config for `args` invoked from `cwd`: `-C <dir>`
/// moves it; `cargo install` reads it from `--path`'s directory, or with no
/// `--path` only from `$CARGO_HOME` (`false`: not the local ancestors).
/// `None`: a command-line `--config` (which ferric doesn't evaluate), or an
/// argument that isn't UTF-8.
fn config_origin(cwd: &Path, args: &[OsString]) -> Option<(PathBuf, bool)> {
    let mut dir = cwd.to_path_buf();
    let mut flags = args
        .iter()
        .map(|a| a.to_str())
        .take_while(|a| *a != Some("--"));
    while let Some(arg) = flags.next() {
        let arg = arg?;
        if arg == "--config" || arg.starts_with("--config=") {
            return None;
        }
        if arg == "-C" {
            dir = cwd.join(flags.next()??);
        } else if let Some(rest) = arg.strip_prefix("-C")
            && !rest.is_empty()
            && !arg.starts_with("--")
        {
            dir = cwd.join(rest);
        }
    }
    let mut local = true;
    if crate::shim::subcommand(args) == Some("install") {
        let mut rest = args
            .iter()
            .map(|a| a.to_str())
            .take_while(|a| *a != Some("--"))
            .skip_while(|a| *a != Some("install"))
            .skip(1);
        let mut path = None;
        while let Some(arg) = rest.next() {
            let arg = arg?;
            if arg == "--path" {
                path = Some(rest.next()??);
            } else if let Some(value) = arg.strip_prefix("--path=") {
                path = Some(value);
            }
        }
        match path {
            Some(path) => dir = dir.join(path),
            None => local = false,
        }
    }
    Some((dir, local))
}

/// Whether `arg` is a cluster of cargo short flags (`-qr`) that includes
/// `-r` (`--release`), read as clap does: up to the first letter that takes
/// a value (`-p`, `-j`, `-F`, `-Z`, `-C`), whose value is the rest.
fn short_release(arg: &str) -> bool {
    let Some(cluster) = arg.strip_prefix('-').filter(|c| !c.starts_with('-')) else {
        return false;
    };
    for c in cluster.chars() {
        match c {
            'r' => return true,
            'p' | 'j' | 'F' | 'Z' | 'C' => return false,
            _ => {}
        }
    }
    false
}

/// The compiler cargo runs from `cwd` with `env`, in cargo's precedence:
/// `RUSTC`, `CARGO_BUILD_RUSTC`, then `build.rustc` in the nearest cargo
/// config ([`cargo_configs`]), else `rustc`. A config value with a `/` is
/// relative to the directory holding `.cargo`. `None`: a config file
/// couldn't be read or parsed, so the compiler is unknown. (Command-line
/// `--config` disables seeding before this runs.)
#[must_use]
pub fn cargo_rustc(cwd: &Path, env: &[(OsString, OsString)]) -> Option<PathBuf> {
    cargo_rustc_from(cwd, cwd, env, true)
}

/// [`cargo_rustc`]; without `local`, only `$CARGO_HOME`'s config counts
/// (as for `cargo install` without `--path`).
fn cargo_rustc_from(
    origin: &Path,
    cwd: &Path,
    env: &[(OsString, OsString)],
    local: bool,
) -> Option<PathBuf> {
    if let Some(rustc) = var(env, "RUSTC").or_else(|| var(env, "CARGO_BUILD_RUSTC")) {
        return Some(PathBuf::from(rustc));
    }
    for (dir, table) in cargo_configs(origin, cwd, env, local)? {
        let Some(rustc) = table.get("build").and_then(|b| b.get("rustc")) else {
            continue;
        };
        let rustc = rustc.as_str()?;
        return Some(if rustc.contains('/') {
            dir.parent().unwrap_or(&dir).join(rustc)
        } else {
            PathBuf::from(rustc)
        });
    }
    Some(PathBuf::from("rustc"))
}

/// The non-empty value of `name` in `env`.
fn var(env: &[(OsString, OsString)], name: &str) -> Option<OsString> {
    env.iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.clone())
        .filter(|v| !v.is_empty())
}

pub(crate) fn cargo_home(cwd: &Path, env: &[(OsString, OsString)]) -> Option<PathBuf> {
    var(env, "CARGO_HOME")
        .map(|home| cwd.join(home))
        .or_else(|| var(env, "HOME").map(|home| PathBuf::from(home).join(".cargo")))
}

/// The cargo config files that apply from `origin` (where cargo's config
/// search starts) for a cargo invoked in `cwd`, nearest first, each with
/// its `.cargo` directory: one per ancestor's `.cargo`, then
/// `$CARGO_HOME` (`CARGO_HOME`, relative to `cwd`, else `~/.cargo`), each
/// once. In one directory cargo reads `config` when both it and
/// `config.toml` exist. Without `local`, only `$CARGO_HOME`'s. `None`: a file
/// couldn't be read (or isn't UTF-8) or isn't a TOML table.
pub(crate) fn cargo_configs(
    origin: &Path,
    cwd: &Path,
    env: &[(OsString, OsString)],
    local: bool,
) -> Option<Vec<(PathBuf, toml::Table)>> {
    use std::io::Read as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    // A relative `CARGO_HOME` is the process's: relative to where cargo was
    // invoked (`cwd`), never to where its config search starts (`origin`,
    // which `-C` or `install --path` moves).
    let cargo_home = cargo_home(cwd, env);
    let mut dirs: Vec<PathBuf> = if local {
        origin.ancestors().map(|d| d.join(".cargo")).collect()
    } else {
        Vec::new()
    };
    if let Some(home) = cargo_home
        && !dirs.contains(&home)
    {
        dirs.push(home);
    }
    let mut configs = Vec::new();
    let mut remaining = 1_usize << 20;
    for dir in dirs {
        for name in ["config", "config.toml"] {
            let file = match std::fs::File::options()
                .read(true)
                .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
                .open(dir.join(name))
            {
                Ok(file) => file,
                Err(error) if error.raw_os_error() == Some(libc::ENOENT) => continue,
                Err(_) => return None,
            };
            if !file.metadata().ok()?.is_file() {
                return None;
            }
            crate::fault::pause("config.before-read");
            let mut text = String::new();
            file.take(remaining as u64 + 1)
                .read_to_string(&mut text)
                .ok()?;
            remaining = remaining.checked_sub(text.len())?;
            configs.push((dir, toml::from_str(&text).ok()?));
            break;
        }
    }
    Some(configs)
}

/// Kache's seed lane of a target directory, by its name (`target_seed.rs`
/// `seed_lane`): `check` and `rust-analyzer` are lanes of their own;
/// anything else is `build`. Kache seeds a new target only from a donor in
/// its lane.
#[must_use]
pub fn lane(target: &Path) -> &'static str {
    match target.file_name().and_then(|n| n.to_str()) {
        Some("check") => "check",
        Some("rust-analyzer") => "rust-analyzer",
        _ => "build",
    }
}

/// Whether `target`'s host `debug` profile has a layout Kache can seed from
/// (`target_seed.rs` `layout`): `debug/.fingerprint` is a directory, or a
/// unit under `debug/build/<pkg>/` has a `fingerprint` directory.
#[must_use]
pub fn debug_layout(target: &Path) -> bool {
    let profile = target.join("debug");
    if profile.join(".fingerprint").is_dir() {
        return true;
    }
    let subdirectories = |dir: &Path| -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|item| item.path())
            .filter(|path| path.is_dir())
            .collect()
    };
    subdirectories(&profile.join("build"))
        .iter()
        .flat_map(|package| subdirectories(package))
        .any(|unit| unit.join("fingerprint").is_dir())
}

/// Why Kache's seed can't help this build, if it can't: Kache seeds only the
/// host `debug` profile (`target_seed.rs`). So `--release`/`-r` (also in a
/// short-flag cluster such as `-qr`), a
/// `--profile` other than `dev` or `test`, `bench`, and `install` without
/// `--debug` are [`Outcome::UnseedableProfile`]; `--target`,
/// `CARGO_BUILD_TARGET` or `build.target` in cargo config (whose units go to
/// `T/<triple>/`) are [`Outcome::CrossTarget`].
#[must_use]
pub fn unseedable(cwd: &Path, args: &[OsString], env: &[(OsString, OsString)]) -> Option<Outcome> {
    let flags: Vec<&str> = args
        .iter()
        .filter_map(|a| a.to_str())
        .take_while(|a| *a != "--")
        .collect();
    let value = |name: &str| {
        let eq = format!("{name}=");
        flags.iter().enumerate().find_map(|(i, a)| {
            if *a == name {
                flags.get(i + 1).copied()
            } else {
                a.strip_prefix(eq.as_str())
            }
        })
    };
    let sub = crate::shim::subcommand(args);
    let profile = value("--profile");
    let release = flags.iter().any(|a| *a == "--release" || short_release(a))
        || profile.is_some_and(|p| !matches!(p, "dev" | "test"))
        || sub == Some("bench")
        || (sub == Some("install") && !flags.contains(&"--debug"));
    if release {
        return Some(Outcome::UnseedableProfile);
    }
    // From where cargo finds its config (`install --path` reads the crate's).
    let configured = || {
        let Some((dir, local)) = config_origin(cwd, args) else {
            return false;
        };
        cargo_configs(&dir, cwd, env, local).is_some_and(|configs| {
            configs
                .iter()
                .any(|(_, t)| t.get("build").and_then(|b| b.get("target")).is_some())
        })
    };
    if value("--target").is_some() || var(env, "CARGO_BUILD_TARGET").is_some() || configured() {
        return Some(Outcome::CrossTarget);
    }
    None
}

/// Whether Kache would have anything to seed in `workspace`, by its own
/// selection (`target_seed.rs` `registry_packages`): the packages in
/// `Cargo.lock` with a `source` (registry or git), less any name a path
/// package also uses. `Err`: why not ([`Outcome::NoLockfile`] or
/// [`Outcome::NothingToSeed`]).
///
/// # Errors
///
/// As above.
pub fn seedable(workspace: &Path) -> Result<(), Outcome> {
    let text = match std::fs::read_to_string(workspace.join("Cargo.lock")) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(Outcome::NoLockfile);
        }
        Err(_) => return Err(Outcome::NothingToSeed),
    };
    let Ok(lock) = text.parse::<toml::Table>() else {
        return Err(Outcome::NothingToSeed);
    };
    let packages = lock
        .get("package")
        .and_then(toml::Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let mut registry = std::collections::BTreeSet::new();
    let mut path = std::collections::BTreeSet::new();
    for package in packages {
        let Some(name) = package.get("name").and_then(toml::Value::as_str) else {
            continue;
        };
        if package.get("source").is_some() {
            registry.insert(name);
        } else {
            path.insert(name);
        }
    }
    if registry.difference(&path).next().is_none() {
        return Err(Outcome::NothingToSeed);
    }
    Ok(())
}

/// Registered targets that can seed `target`: same repo, Kache on, a
/// different target in the `build` lane ([`lane`]), still present and
/// built, with a `debug` layout Kache can seed from ([`debug_layout`]), and
/// built by `rustc` ([`built_by`], read now: nothing recorded can go
/// stale).
#[must_use]
pub fn donors(home: &Home, repo: &Path, rustc: &Compiler, target: &Path) -> Vec<PathBuf> {
    crate::target::list(home)
        .into_iter()
        .filter(|entry| {
            entry.kache
                && entry.repo.as_deref() == Some(repo)
                && entry.target != target
                && lane(&entry.target) == "build"
                && crate::layout::built(&entry.target)
                && debug_layout(&entry.target)
                && built_by(&entry.target, &rustc.verbose)
        })
        .map(|entry| entry.target)
        .collect()
}

/// Whether cargo's rustc cache in `target` (`.rustc_info.json`) holds a
/// `rustc -vV` answer exactly `version`: Kache's own rule for a donor it has
/// no record for (`target_seed.rs`, `built_by`). Cargo writes it when it
/// runs that compiler for the target. Kache prefers its own record of the
/// compiler that last built into a target, which ferric can't read; where
/// the two disagree, the seeded build is reported as `lost`. A missing or
/// unreadable cache matches nothing, so the build is a pre-warm.
#[must_use]
pub fn built_by(target: &Path, version: &str) -> bool {
    let Ok(text) = std::fs::read_to_string(target.join(".rustc_info.json")) else {
        return false;
    };
    let Ok(info) = serde_json::from_str::<serde_json::Value>(&text) else {
        return false;
    };
    info.get("outputs")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|outputs| {
            outputs.values().any(|output| {
                output.get("stdout").and_then(serde_json::Value::as_str) == Some(version)
            })
        })
}

/// Whether Kache sends this invocation to its own check target (`T/check`,
/// a separate seed lane), by Kache's rule (`cargo_proxy/check_targets.rs`,
/// `cargo_proxy.rs`; `separate_check_targets` is on by default and ferric's
/// template leaves it):
/// - `check`, `c` or `clippy`, with only `--color`, `--offline`, `--locked`,
///   `--frozen`, `-q`/`--quiet`, `-v`/`-vv` before it;
/// - no `--config`, `-C`, `-Z`, help, version, `--target-dir` or
///   `--build-dir` before `--`;
/// - no `CARGO_TARGET_DIR`, `CARGO_BUILD_TARGET_DIR` or
///   `CARGO_BUILD_BUILD_DIR` in the environment;
/// - every cargo config readable, a table, without `include`, with `build`
///   and `env` tables, setting neither `build.target-dir`,
///   `build.build-dir`, nor `[env]` `CARGO_TARGET_DIR`,
///   `CARGO_BUILD_TARGET_DIR` or `CARGO_BUILD_BUILD_DIR`;
/// - `<workspace>/target` and `<workspace>/target/check`, where they exist,
///   real directories (not symlinks).
///
/// Anything else (Kache's own `cargo locate-project` aside): no check lane.
#[must_use]
pub fn check_lane(
    cwd: &Path,
    args: &[OsString],
    env: &[(OsString, OsString)],
    workspace: &Path,
) -> bool {
    let mut rest = args.iter();
    if args
        .first()
        .and_then(|a| a.to_str())
        .is_some_and(|a| a.starts_with('+'))
    {
        rest.next();
    }
    let mut command = false;
    while let Some(arg) = rest.next() {
        let Some(text) = arg.to_str() else {
            return false;
        };
        if text == "--" {
            break;
        }
        if text == "--config"
            || text.starts_with("--config=")
            || text.starts_with("-C")
            || text.starts_with("-Z")
            || matches!(text, "--help" | "-h" | "--version" | "-V")
            || text.starts_with("--target-dir")
            || text.starts_with("--build-dir")
        {
            return false;
        }
        if !command {
            match text {
                "check" | "c" | "clippy" => command = true,
                "--color" => {
                    if rest.next().is_none() {
                        return false;
                    }
                }
                "--offline" | "--locked" | "--frozen" | "--quiet" | "-q" | "-v" | "-vv" => {}
                _ if text.starts_with("--color=") => {}
                _ => return false,
            }
        }
    }
    if !command {
        return false;
    }
    if [
        "CARGO_TARGET_DIR",
        "CARGO_BUILD_TARGET_DIR",
        "CARGO_BUILD_BUILD_DIR",
    ]
    .iter()
    .any(|name| env.iter().any(|(k, _)| k == name))
    {
        return false;
    }
    let Some(configs) = cargo_configs(cwd, cwd, env, true) else {
        return false;
    };
    if configs.iter().any(|(_, table)| config_moves_output(table)) {
        return false;
    }
    let target = workspace.join("target");
    ![target.join("check"), target]
        .iter()
        .any(|path| std::fs::symlink_metadata(path).is_ok_and(|m| !m.is_dir()))
}

/// Whether one cargo config keeps Kache from using its check lane: it uses
/// `include`, its `build` or `env` isn't a table, or it sets a target or
/// build directory (`build.target-dir`, `build.build-dir`, or one of the
/// directory variables in `[env]`).
fn config_moves_output(table: &toml::Table) -> bool {
    if table.contains_key("include") {
        return true;
    }
    let build = match table.get("build") {
        None => false,
        Some(toml::Value::Table(build)) => {
            build.contains_key("target-dir") || build.contains_key("build-dir")
        }
        Some(_) => return true,
    };
    let in_env = match table.get("env") {
        None => false,
        Some(toml::Value::Table(env)) => env.keys().any(|k| {
            k.eq_ignore_ascii_case("CARGO_TARGET_DIR")
                || k.eq_ignore_ascii_case("CARGO_BUILD_TARGET_DIR")
                || k == "CARGO_BUILD_BUILD_DIR"
        }),
        Some(_) => return true,
    };
    build || in_env
}

/// Whether the donor `target` is idle: its `debug/.cargo-lock` isn't held
/// (probed with a momentary non-blocking exclusive lock, released at once,
/// never held across the seed request).
#[must_use]
pub fn idle(target: &Path) -> bool {
    let lock = target.join("debug/.cargo-lock");
    let Ok(file) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&lock)
    else {
        // No lock file: nothing is building there.
        return lock.metadata().is_err();
    };
    match file.try_lock() {
        Ok(()) => {
            let _ = file.unlock();
            true
        }
        Err(_) => false,
    }
}

/// The size of Kache's log now: the seed window's starting offset.
#[must_use]
pub fn log_offset(home: &Home) -> u64 {
    std::fs::metadata(home.kache_log()).map_or(0, |m| m.len())
}

/// Kache's seed line for `target` (canonical or as given) in its log after
/// `offset`: `seeded <units> registry units into <T> from <donor>`.
#[must_use]
pub fn seeded_in_log(log: &Path, offset: u64, targets: &[&Path]) -> Option<(u64, String)> {
    use std::io::{Read as _, Seek as _};
    let mut file = std::fs::File::open(log).ok()?;
    file.seek(std::io::SeekFrom::Start(offset)).ok()?;
    let mut text = String::new();
    let _ = file.take(64 << 20).read_to_string(&mut text);
    seed_line(&text, targets)
}

/// Finds Kache's seed line for one of `targets` in `text`.
#[must_use]
pub fn seed_line(text: &str, targets: &[&Path]) -> Option<(u64, String)> {
    for line in text.lines() {
        let Some(rest) = line.split("seeded ").nth(1) else {
            continue;
        };
        let Some((units, rest)) = rest.split_once(" registry units into ") else {
            continue;
        };
        let Some((into, donor)) = rest.rsplit_once(" from ") else {
            continue;
        };
        let into = into.trim();
        if targets.iter().any(|t| Path::new(into) == *t) {
            let units = units.trim().parse::<u64>().ok()?;
            return Some((units, donor.trim().to_owned()));
        }
    }
    None
}

/// Emits `seed.outcome` (and, for a loss, `seed.lost` with a stderr line).
pub fn report(home: &Home, target: &Path, outcome: &Outcome, waited_ms: u64) {
    let mut data = serde_json::json!({
        "target": target.display().to_string(),
        "outcome": outcome.name(),
        "waited_ms": waited_ms,
    });
    match outcome {
        Outcome::Seeded { units, donor } => {
            data["units"] = (*units).into();
            data["donor"] = donor.clone().into();
        }
        Outcome::Lost { donors } => {
            let listed: Vec<String> = donors.iter().map(|d| d.display().to_string()).collect();
            eprintln!(
                "ferric: Kache did not seed {} (silent seeding loss; idle donors: {})",
                escape_path(target),
                escape_controls(&listed.join(", "))
            );
            crate::events::emit(
                home,
                "seed.lost",
                serde_json::json!({ "target": target.display().to_string(), "donors": listed }),
            );
        }
        _ => {}
    }
    crate::events::emit(home, "seed.outcome", data);
}

#[cfg(test)]
mod tests {
    use super::vouched_children;
    use crate::procinfo::{Ident, Proc};

    fn ident(pid: i32, ppid: i32, start: u64) -> Ident {
        Ident {
            pid,
            ppid,
            pgid: 0,
            uid: 0,
            start,
            uniq: 0,
            puniq: 0,
            version: 0,
            orig_pversion: 0,
        }
    }

    #[test]
    fn a_child_joins_only_through_a_parent_proven_to_be_the_member() {
        // Member 10 (start 100). The snapshot lists child 20 under pid 10.
        let member = ident(10, 1, 100);
        let child = Proc {
            pid: 20,
            ppid: 10,
            start: 200,
        };
        let parent = Proc {
            pid: 10,
            ppid: 1,
            start: 100,
        };
        let honest = |pid: i32| match pid {
            10 => Some(ident(10, 1, 100)),
            20 => Some(ident(20, 10, 200)),
            _ => None,
        };
        let found = vouched_children(&[parent, child], &[member], honest);
        assert_eq!(found.iter().map(|id| id.pid).collect::<Vec<_>>(), [20]);
        // The member exited mid-snapshot and a stranger reused pid 10 (start
        // 150), then forked 20: the snapshot shows pid 10 with the
        // stranger's start, so its child is not the member's.
        let reused = Proc {
            pid: 10,
            ppid: 1,
            start: 150,
        };
        let stranger = |pid: i32| match pid {
            10 => Some(ident(10, 1, 150)),
            20 => Some(ident(20, 10, 200)),
            _ => None,
        };
        assert!(vouched_children(&[reused, child], &[member], stranger).is_empty());
        // The snapshot still shows the member, but by the re-read after the
        // child the pid belongs to a stranger: the link isn't proven.
        assert!(vouched_children(&[parent, child], &[member], stranger).is_empty());
        // The fresh read shows another parent or another start: stale.
        let moved = |pid: i32| match pid {
            10 => Some(ident(10, 1, 100)),
            20 => Some(ident(20, 1, 200)),
            _ => None,
        };
        assert!(vouched_children(&[parent, child], &[member], moved).is_empty());
        let restarted = |pid: i32| match pid {
            10 => Some(ident(10, 1, 100)),
            20 => Some(ident(20, 10, 201)),
            _ => None,
        };
        assert!(vouched_children(&[parent, child], &[member], restarted).is_empty());
    }
}
