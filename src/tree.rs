//! The build's process tree, as signal forwarding sees it.
//!
//! **Linux: full containment.** The shim is a child subreaper
//! (`PR_SET_CHILD_SUBREAPER`, set by [`crate::signals::install`]): a build
//! process whose parent dies is reparented to the shim, so every live
//! process the build started stays a descendant of the shim while it runs.
//! The tree is the shim's descendants, minus its holder.
//!
//! **macOS: best effort with a backstop.** There is no unprivileged
//! containment primitive, so the tree is tracked:
//! - membership is keyed by the kernel's 64-bit unique process id, which is
//!   never reused;
//! - a process joins when its current parent is a member, or when the
//!   parent that forked it was one, alive or dead: the kernel keeps that
//!   parent's unique id (`p_puniqueid`) across reparenting, and its pid
//!   version (`p_orig_ppidversion`) across reparenting and exec (an exec
//!   after reparenting resets `p_puniqueid` to launchd's), and ferric
//!   records every version each member had;
//! - an orphan whose original parent was never observed still joins if its
//!   environment carries this build's token ([`TOKEN_ENV`], a random value
//!   the shim gives the build child), which only the build's descendants
//!   inherit. macOS hides the environment of platform binaries (`/bin/sh`,
//!   `/usr/bin/perl`, …) from other processes, so this covers only the
//!   others (rustc, cargo, build scripts, test binaries);
//! - the forwarder watches every member's forks and execs with kqueue
//!   (`EVFILT_PROC`, `NOTE_FORK`/`NOTE_EXEC`) at user-interactive QoS and
//!   looks for the new child at once, with a periodic full sweep of the
//!   process table as a backstop.
//!
//! **The residual gap (macOS only).** Lineage needs ferric to have seen
//! the parent instance that forked a process: its unique id, or the pid
//! version it had *at that fork*. Two windows lose that, each between a
//! kqueue event and the lookup it triggers (typically well under a
//! millisecond, up to a scheduler quantum under load):
//! - a process created and gone before ferric observes it at all;
//! - a member that execs (a new pid version), then forks and exits before
//!   ferric reads the new version.
//!
//! The children such a parent leaves are reparented to launchd, and once
//! they exec, neither their original parent's unique id (reset to
//! launchd's) nor its pid version (never recorded) links them. They are
//! still found through the build token in their environment, unless macOS
//! hides it (a platform binary) or they cleared or replaced it (`env -i`, a
//! daemon that resets it): those **can escape** the cancel, as can
//! everything they start in turn. Processes started on the build's behalf
//! by a third party (launchd, ssh, a daemon over IPC) are outside the tree
//! on both platforms.
//!
//! A verified Kache daemon instance ([`DaemonSpec`]) and everything it
//! started are never signalled: membership records the member each process
//! was admitted through, and exemption follows those records, not current
//! parents (Linux also checks the daemon's session). A daemon descendant
//! linked only by the token (macOS, its parent never observed) can't be
//! told from the build and is not exempt.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use crate::procinfo::{self, Ident};

/// The variable carrying the build's token (see the module docs).
pub const TOKEN_ENV: &str = "FERRIC_BUILD_TOKEN";

/// A fresh random token for one build.
#[must_use]
pub fn new_token() -> String {
    let mut bytes = [0u8; 16];
    if std::fs::File::open("/dev/urandom")
        .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut bytes))
        .is_err()
    {
        // Unique enough without urandom: pid, time and a stack address.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let seed = now ^ (u128::from(std::process::id()) << 64);
        bytes = seed.to_ne_bytes();
    }
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// What identifies Kache's shared daemon: its state file (`daemon.state.json`
/// next to its socket, holding its pid) and the configured Kache
/// executables.
#[derive(Debug, Clone)]
pub struct DaemonSpec {
    /// `<runtime_dir>/daemon.state.json`.
    pub state_file: PathBuf,
    /// (device, inode) of the Kache binary from ferric's config file and of
    /// its `kache-engine` sibling, which the daemon actually runs (`kache`
    /// hands off to it: `kache-engine daemon run`).
    pub exes: Vec<(u64, u64)>,
}

impl DaemonSpec {
    /// The daemon instance running now, if one is verified: the pid in the
    /// state file runs one of the configured Kache executables in daemon mode
    /// (`kache-engine daemon run`), leads its own process group (it `setsid`s), and
    /// started no later than the state file's last update (so the record
    /// was written by this very process, not one whose pid was reused;
    /// 250 ms of slack on Linux, none on macOS).
    #[must_use]
    pub fn verified(&self) -> Option<Ident> {
        #[derive(serde::Deserialize)]
        struct State {
            pid: u32,
            updated_at_ms: u64,
        }
        let text = std::fs::read(&self.state_file).ok()?;
        let state: State = serde_json::from_slice(&text).ok()?;
        let pid = i32::try_from(state.pid).ok().filter(|&pid| pid > 1)?;
        let id = procinfo::ident(pid).ok().flatten()?;
        if id.pgid != pid || !procinfo::exe_id(pid).is_some_and(|exe| self.exes.contains(&exe)) {
            return None;
        }
        let argv = procinfo::argv(pid)?;
        if argv.get(1).is_none_or(|a| a != "daemon") || argv.get(2).is_none_or(|a| a != "run") {
            return None;
        }
        // The record must not predate the process. macOS start times are
        // exact (µs); Linux converts clock ticks since boot to Unix time
        // through the uptime, so it gets a small slack.
        let slack_ms = if cfg!(target_os = "macos") { 0 } else { 250 };
        let started_ms = started_unix_ms(&id)?;
        (started_ms <= state.updated_at_ms.saturating_add(slack_ms)).then_some(id)
    }
}

/// When `id` started, in Unix ms.
fn started_unix_ms(id: &Ident) -> Option<u64> {
    #[cfg(target_os = "macos")]
    {
        Some(id.start / 1_000)
    }
    #[cfg(target_os = "linux")]
    {
        // start is in clock ticks since boot.
        // SAFETY: sysconf has no pointer arguments.
        let ticks = u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok()?;
        let uptime = std::fs::read_to_string("/proc/uptime").ok()?;
        let uptime_ms = (uptime.split_whitespace().next()?.parse::<f64>().ok()? * 1000.0) as u64;
        let now_ms = u64::try_from(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_millis(),
        )
        .ok()?;
        let boot_ms = now_ms.checked_sub(uptime_ms)?;
        Some(boot_ms + id.start.checked_mul(1000)? / ticks.max(1))
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        let _ = id;
        None
    }
}

/// One member of the tree.
#[derive(Debug, Clone, Copy)]
pub struct Member {
    /// Its identity when it joined.
    pub id: Ident,
}

/// A process instance: (pid, start time) on Linux; (0, unique id) on
/// macOS, whose kernel lineage is keyed by unique id.
pub type Key = (i32, u64);

/// The [`Key`] of `id`.
#[must_use]
pub fn key(id: &Ident) -> Key {
    if cfg!(target_os = "macos") {
        (0, id.uniq)
    } else {
        (id.pid, id.start)
    }
}

/// The tracked tree of one build child.
#[derive(Debug)]
pub struct Tree {
    root: Ident,
    shim: i32,
    /// The shim's holder, by identity (pid and start on Linux, unique id on
    /// macOS): never a member. Not by bare pid, which the kernel reuses once
    /// an early-dead holder is reaped.
    holder: Option<(i32, Key)>,
    /// Members believed alive, by pid.
    live: HashMap<i32, Ident>,
    /// For every member ever admitted (alive or dead), by (pid, start): the
    /// member it was admitted through. Never the current parent, which a
    /// reparenting changes; the root has no edge.
    edges: HashMap<Key, Key>,
    /// macOS: unique id → member, for every member ever admitted.
    by_uniq: HashMap<u64, Key>,
    /// macOS: every pid version a member was seen with (they change at
    /// exec) → that member, matched against an orphan's `orig_pversion`.
    by_version: HashMap<i32, Key>,
    /// Orphans already checked and found not to be ours, by (pid, start).
    #[cfg_attr(
        not(target_os = "macos"),
        allow(
            dead_code,
            reason = "orphan linkage is macOS-only; Linux has the subreaper"
        )
    )]
    rejected: HashSet<(i32, u64)>,
    /// macOS: the kqueue watching members' forks (-1: none).
    kq: i32,
    /// `TOKEN_ENV=<token>`, the entry the build's processes inherit.
    #[cfg_attr(
        not(target_os = "macos"),
        allow(
            dead_code,
            reason = "orphan linkage is macOS-only; Linux has the subreaper"
        )
    )]
    token: Option<std::ffi::OsString>,
}

impl Tree {
    /// A tree rooted at the build child `root`, for the shim `shim` (whose
    /// holder, identified by `holder`, is never a member). `kq` is the
    /// forwarder's kqueue (macOS) or -1.
    #[must_use]
    pub fn new(
        root: Ident,
        shim: i32,
        holder: Option<Ident>,
        kq: i32,
        token: Option<&str>,
    ) -> Tree {
        let mut tree = Tree {
            root,
            shim,
            holder: holder.map(|id| (id.pid, key(&id))),
            live: HashMap::new(),
            edges: HashMap::new(),
            by_uniq: HashMap::new(),
            by_version: HashMap::new(),
            rejected: HashSet::new(),
            kq,
            token: token.map(|token| std::ffi::OsString::from(format!("{TOKEN_ENV}={token}"))),
        };
        tree.add(root, None);
        tree
    }

    /// Admits `id` as a member of its own (a process an earlier attempt of
    /// the same build left: it is reached by this tree's signals).
    pub fn adopt(&mut self, id: Ident) {
        self.add(id, None);
    }

    /// The build child.
    #[must_use]
    pub fn root(&self) -> Ident {
        self.root
    }

    /// The shim's holder's pid, which is never a member.
    #[must_use]
    pub fn holder(&self) -> Option<i32> {
        self.holder.map(|(pid, _)| pid)
    }

    /// Whether the process `pid` with key `key` is the holder itself (not a
    /// process that reused its pid).
    fn is_holder(&self, pid: i32, key: Key) -> bool {
        self.holder == Some((pid, key))
    }

    /// Admits `id` through the member `through` (`None`: the root).
    fn add(&mut self, id: Ident, through: Option<Key>) -> bool {
        if self.live.contains_key(&id.pid)
            || self.is_holder(id.pid, key(&id))
            || id.pid == self.shim
        {
            return false;
        }
        let key = key(&id);
        if let Some(parent) = through {
            self.edges.insert(key, parent);
        }
        if cfg!(target_os = "macos") {
            self.by_uniq.insert(id.uniq, key);
            self.by_version.insert(id.version, key);
            watch(self.kq, id.pid);
        }
        self.live.insert(id.pid, id);
        true
    }

    /// The member, alive or dead, that forked `id` (macOS): its original
    /// parent's unique id, or that parent's pid version (which survives an
    /// exec after reparenting), is one a member had.
    fn forked_by_member(&self, id: &Ident) -> Option<Key> {
        (id.puniq > 1)
            .then(|| self.by_uniq.get(&id.puniq).copied())
            .flatten()
            .or_else(|| {
                (id.orig_pversion != 0)
                    .then(|| self.by_version.get(&id.orig_pversion).copied())
                    .flatten()
            })
    }

    /// Records the current pid version of member `pid` (after it exec'd).
    fn refresh_version(&mut self, pid: i32) {
        let Some(member) = self.live.get(&pid).copied() else {
            return;
        };
        if let Ok(Some(now)) = procinfo::ident(pid)
            && now.uniq == member.uniq
        {
            self.by_version.insert(now.version, key(&member));
        }
    }

    /// Looks for new children of the members `parents` (after their fork
    /// or exec events), and their children in turn, recording the parents'
    /// current pid versions first. Returns how many joined.
    pub fn discover_from(&mut self, parents: &[i32]) -> usize {
        for &parent in parents {
            self.refresh_version(parent);
        }
        let mut added = 0;
        let mut queue: Vec<i32> = parents.to_vec();
        while let Some(parent) = queue.pop() {
            let Some(parent_id) = self.live.get(&parent).copied() else {
                continue;
            };
            let Ok(children) = procinfo::child_pids(parent) else {
                continue;
            };
            for child in children {
                if self.live.contains_key(&child) {
                    continue;
                }
                let Ok(Some(id)) = procinfo::ident(child) else {
                    continue;
                };
                // Forked by this very parent instance (not a reused pid).
                let through = if cfg!(target_os = "macos") {
                    (id.puniq == parent_id.uniq)
                        .then_some(key(&parent_id))
                        .or_else(|| self.forked_by_member(&id))
                } else {
                    (id.ppid == parent).then_some(key(&parent_id))
                };
                if let Some(through) = through
                    && self.add(id, Some(through))
                {
                    added += 1;
                    queue.push(child);
                }
            }
        }
        added
    }

    /// A full sweep of the process table. macOS: drops members that are
    /// gone, then adds every process whose current parent is a member or
    /// whose original parent was one (reparented orphans), until nothing
    /// changes. Linux: the shim's descendants, minus its holder. Returns how
    /// many joined.
    ///
    /// # Errors
    ///
    /// The process table could not be read.
    pub fn sweep(&mut self) -> std::io::Result<usize> {
        let processes = procinfo::all()?;
        Ok(self.sweep_with(&processes, &Probe::system()))
    }

    /// [`Tree::sweep`] over the snapshot `processes`, reading fresh
    /// identities and environments through `probe`. A process joins only if
    /// its fresh identity is the snapshot's (same pid and start time: not a
    /// process that reused the pid since), and only through a member whose
    /// identity matches the snapshot's record of its parent.
    pub fn sweep_with(&mut self, processes: &[procinfo::Proc], probe: &Probe<'_>) -> usize {
        let snapshot: HashMap<i32, &procinfo::Proc> =
            processes.iter().map(|p| (p.pid, p)).collect();
        self.live
            .retain(|pid, id| snapshot.get(pid).is_some_and(|p| p.start == id.start));
        // The fresh identity of snapshot record `p`, if it is still that
        // process.
        let fresh = |p: &procinfo::Proc| match (probe.ident)(p.pid) {
            Ok(Some(id)) if id.start == p.start => Some(id),
            _ => None,
        };
        #[cfg(target_os = "linux")]
        {
            let mut added = 0;
            let mut children: HashMap<i32, Vec<&procinfo::Proc>> = HashMap::new();
            for p in processes {
                children.entry(p.ppid).or_default().push(p);
            }
            // (pid, start) of each traversed process: the shim, then members.
            let shim_key = snapshot.get(&self.shim).map(|p| (p.pid, p.start));
            let mut queue: Vec<Key> = shim_key.into_iter().collect();
            let mut seen: HashSet<i32> = HashSet::from([self.shim]);
            while let Some(parent) = queue.pop() {
                for &child in children.get(&parent.0).map_or(&[][..], Vec::as_slice) {
                    if self.is_holder(child.pid, (child.pid, child.start))
                        || !seen.insert(child.pid)
                    {
                        continue;
                    }
                    let key = (child.pid, child.start);
                    if let Some(member) = self.live.get(&child.pid) {
                        if member.start == child.start {
                            queue.push(key);
                        }
                        continue;
                    }
                    let Some(id) = fresh(child) else {
                        continue;
                    };
                    // Who vouches for the child now, by its fresh read:
                    // - the snapshot's parent, re-read after the child, so
                    //   a member whose pid a stranger reused by then (the
                    //   stranger forked this child) never vouches for it;
                    // - the shim, a subreaper: the parent exited and the shim
                    //   adopted the child, which only its descendant can be;
                    // - another live member, re-read: a build process that
                    //   is itself a subreaper adopted it.
                    // Otherwise the snapshot's link is stale (its ppid named
                    // a pid reused mid-snapshot): skip it.
                    let rereads = |pid: i32, start: u64| matches!((probe.ident)(pid), Ok(Some(now)) if now.start == start);
                    let vouched = if id.ppid == parent.0 {
                        Some(parent) == shim_key || rereads(parent.0, parent.1)
                    } else if id.ppid == self.shim {
                        true
                    } else {
                        self.live
                            .get(&id.ppid)
                            .is_some_and(|member| rereads(member.pid, member.start))
                    };
                    if !vouched {
                        continue;
                    }
                    // Recorded with the parent the snapshot shows (the shim
                    // for an orphan it adopted).
                    if self.add(id, Some(parent)) {
                        added += 1;
                        queue.push(key);
                    }
                }
            }
            added
        }
        #[cfg(not(target_os = "linux"))]
        {
            let mut added = 0;
            loop {
                let mut round = 0;
                for p in processes {
                    if self.live.contains_key(&p.pid)
                        || p.start < self.root.start
                        || self.rejected.contains(&(p.pid, p.start))
                    {
                        continue;
                    }
                    // A live member parent counts only if it is the very
                    // process the snapshot names as the parent.
                    let parent_live = self.live.get(&p.ppid).copied().filter(|parent| {
                        snapshot
                            .get(&p.ppid)
                            .is_some_and(|record| record.start == parent.start)
                    });
                    if parent_live.is_none() && p.ppid != 1 {
                        continue;
                    }
                    let Some(id) = fresh(p) else {
                        continue;
                    };
                    let through = parent_live
                        .filter(|parent| id.puniq == parent.uniq)
                        .map(|parent| key(&parent))
                        .or_else(|| self.forked_by_member(&id));
                    let token = if through.is_some() || p.ppid != 1 {
                        Some(false)
                    } else {
                        self.token.as_ref().map_or(Some(false), |token| {
                            (probe.environ)(p.pid).map(|env| env.iter().any(|e| e == token))
                        })
                    };
                    if let Some(through) = through {
                        if self.add(id, Some(through)) {
                            round += 1;
                        }
                    } else if token == Some(true) {
                        // Linked by the token only: the parent is unknown.
                        if self.add(id, Some(key(&self.root))) {
                            round += 1;
                        }
                    } else if p.ppid == 1 && token == Some(false) {
                        // Its original parent is dead and was never seen, and
                        // its environment was read and lacks the token: it
                        // can't become linkable later. (An unreadable
                        // environment, e.g. mid-exec, is retried.)
                        self.rejected.insert((p.pid, p.start));
                    }
                }
                added += round;
                if round == 0 {
                    return added;
                }
            }
        }
    }

    /// The members believed alive.
    #[must_use]
    pub fn members(&self) -> Vec<Ident> {
        self.live.values().copied().collect()
    }

    /// Forgets a member found gone.
    pub fn forget(&mut self, pid: i32) {
        self.live.remove(&pid);
    }

    /// Whether `member` is the verified daemon `daemon` or was started by it,
    /// so it must never be signalled: the recorded admission edges lead from
    /// it to the daemon (they survive reparenting), or, on Linux, it is in
    /// the daemon's session (which only the daemon's descendants can be).
    #[must_use]
    pub fn exempt(&self, member: &Ident, daemon: Option<&Ident>) -> bool {
        let Some(daemon) = daemon else {
            return false;
        };
        let daemon_key = key(daemon);
        let mut current = key(member);
        for _ in 0..4096 {
            if current == daemon_key {
                return true;
            }
            let Some(&parent) = self.edges.get(&current) else {
                break;
            };
            current = parent;
        }
        #[cfg(target_os = "linux")]
        {
            procinfo::session(member.pid) == Some(daemon.pid)
                && procinfo::start_time(daemon.pid) == Some(daemon.start)
        }
        #[cfg(not(target_os = "linux"))]
        {
            false
        }
    }
}

/// How a sweep reads fresh process facts: the system, or a test's fakes.
pub struct Probe<'a> {
    /// The current identity of a pid.
    pub ident: &'a dyn Fn(i32) -> std::io::Result<Option<Ident>>,
    /// The environment a pid was started with.
    pub environ: &'a dyn Fn(i32) -> Option<Vec<std::ffi::OsString>>,
}

impl Probe<'static> {
    /// The real process table.
    #[must_use]
    pub fn system() -> Probe<'static> {
        Probe {
            ident: &procinfo::ident,
            environ: &procinfo::environ,
        }
    }
}

impl std::fmt::Debug for Probe<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Probe")
    }
}

/// Registers `pid`'s forks and exit with the kqueue `kq` (macOS).
fn watch(kq: i32, pid: i32) {
    #[cfg(target_os = "macos")]
    {
        if kq < 0 {
            return;
        }
        let Ok(ident) = usize::try_from(pid) else {
            return;
        };
        let change = libc::kevent {
            ident,
            filter: libc::EVFILT_PROC,
            flags: libc::EV_ADD | libc::EV_CLEAR,
            fflags: libc::NOTE_FORK | libc::NOTE_EXEC | libc::NOTE_EXIT,
            data: 0,
            udata: std::ptr::null_mut(),
        };
        // SAFETY: one valid change record; no event output.
        unsafe {
            libc::kevent(kq, &change, 1, std::ptr::null_mut(), 0, std::ptr::null());
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (kq, pid);
    }
}
