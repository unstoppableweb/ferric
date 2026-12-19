//! `ferric doctor`: read-only checks of the layout, the stack and Kache.

use std::fs;
use std::path::Path;

use serde::Serialize;

use crate::config::Config;
use crate::home::{Home, Pool};
use crate::{kacheenv, resolve, slots};

/// One check's result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Check {
    /// Short name.
    pub name: String,
    /// `ok`, `warn` or `fail`.
    pub status: String,
    /// What was found.
    pub detail: String,
}

/// Runs every check. Never writes anything.
#[must_use]
pub fn checks(home: &Home, cfg: &Config) -> Vec<Check> {
    let mut checks = Vec::new();

    if home.root().is_dir() {
        push(&mut checks, "home", "ok", home.root().display().to_string());
    } else {
        push(&mut checks, "home", "fail", "run `ferric setup`");
    }

    let shim = home.shim_path();
    let shim_ok = fs::symlink_metadata(&shim)
        .is_ok_and(|metadata| metadata.file_type().is_symlink())
        && fs::metadata(&shim).is_ok_and(executable_file);
    if shim_ok {
        push(&mut checks, "shim", "ok", shim.display().to_string());
    } else {
        push(
            &mut checks,
            "shim",
            "fail",
            "missing or not an executable ferric symlink",
        );
    }

    let capacities = [
        (Pool::Build, slots::capacity(&home.pool_dir(Pool::Build))),
        (Pool::Cold, slots::capacity(&home.pool_dir(Pool::Cold))),
        (Pool::Seed, slots::capacity(&home.pool_dir(Pool::Seed))),
    ];
    let policy = slots::check_format(&home.pool_dir(Pool::Build));
    let pools_ok = policy.is_ok()
        && capacities
            .iter()
            .all(|(_, capacity)| capacity.as_ref().is_ok_and(|capacity| *capacity > 0));
    let mut pools_detail = capacities
        .iter()
        .map(|(pool, capacity)| {
            let value = match capacity {
                Ok(capacity) if *capacity > 0 => capacity.to_string(),
                Ok(_) => "0 (invalid)".to_owned(),
                Err(_) => "unreadable".to_owned(),
            };
            format!("{}={value}", pool.name())
        })
        .collect::<Vec<_>>()
        .join(" ");
    match policy {
        Ok(Some(index)) => pools_detail.push_str(&format!(" check_slot={index}")),
        Err(error) => pools_detail.push_str(&format!(" {error}")),
        Ok(None) => {}
    }
    push(
        &mut checks,
        "pools",
        if pools_ok { "ok" } else { "fail" },
        pools_detail,
    );

    let current_exe = std::env::current_exe().ok();
    let mut excluded = vec![cfg.kache.bin.as_path()];
    if let Some(current_exe) = current_exe.as_deref() {
        excluded.push(current_exe);
    }
    match resolve::real_cargo(
        std::env::var_os("PATH").as_deref(),
        std::env::var_os("FERRIC_REAL_CARGO").as_deref(),
        home,
        &excluded,
    ) {
        Ok(path) => push(&mut checks, "real-cargo", "ok", path.display().to_string()),
        Err(resolve::ResolveError::NotFound) => push(
            &mut checks,
            "real-cargo",
            "fail",
            "no executable real cargo found on PATH",
        ),
        Err(resolve::ResolveError::IsShim(path)) => push(
            &mut checks,
            "real-cargo",
            "fail",
            format!("{} resolves to a ferric or Kache shim", path.display()),
        ),
    }

    if cfg.kache.enabled {
        check_kache(&mut checks, home, cfg);
    } else {
        push(&mut checks, "kache", "ok", "off");
    }

    check_kache_init_traces(&mut checks);
    check_login_files(&mut checks, home);
    check_supervision(&mut checks);
    match open_events(&home.events_path()).and_then(|file| file.metadata()) {
        Ok(meta) if meta.is_file() => {
            let bytes = meta.len();
            let status = if bytes > 256 * 1024 * 1024 {
                "warn"
            } else {
                "ok"
            };
            push(
                &mut checks,
                "events.jsonl",
                status,
                format!("{bytes} bytes"),
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            push(&mut checks, "events.jsonl", "ok", "0 bytes");
        }
        _ => push(&mut checks, "events.jsonl", "warn", "size unavailable"),
    }
    if cfg!(debug_assertions) {
        push(
            &mut checks,
            "build",
            "warn",
            "a debug build of ferric: it honors the FERRIC_TEST_* fault and pause hooks; install a release build",
        );
    }
    // Every pool: each can be its own mount.
    for pool in Pool::ALL {
        let name = format!("{} pool filesystem", pool.name());
        match slots::check_filesystem(&home.pool_dir(pool)) {
            Ok(()) => push(&mut checks, &name, "ok", "local; file locks hold"),
            Err(error) if error.kind() == std::io::ErrorKind::Unsupported => {
                push(&mut checks, &name, "fail", error.to_string());
            }
            Err(error) => push(&mut checks, &name, "warn", error.to_string()),
        }
    }

    let path_entries: Vec<_> = std::env::var_os("PATH")
        .map(|path| std::env::split_paths(&path).collect())
        .unwrap_or_default();
    if path_entries
        .iter()
        .any(|entry| entry.ends_with(Path::new("build-guard/bin")))
    {
        push(
            &mut checks,
            "fleet-shim",
            "warn",
            "fleet's #77 shim is also on PATH; slots would be taken twice",
        );
    } else {
        push(&mut checks, "fleet-shim", "ok", "not on PATH");
    }

    let bin_dir = home.bin_dir();
    let bin_metadata = fs::metadata(&bin_dir).ok().filter(fs::Metadata::is_dir);
    let bin_index = path_entries.iter().position(|entry| {
        let dir = if entry.as_os_str().is_empty() {
            Path::new(".")
        } else {
            entry.as_path()
        };
        dir == bin_dir
            || bin_metadata.as_ref().is_some_and(|bin| {
                fs::metadata(dir).is_ok_and(|metadata| same_file(bin, &metadata))
            })
    });
    let shadowed = bin_index.is_some_and(|index| {
        path_entries[..index]
            .iter()
            .any(|dir| fs::metadata(dir.join("cargo")).is_ok_and(executable_file))
    });
    if shadowed {
        push(
            &mut checks,
            "path-order",
            "warn",
            "an executable cargo precedes ferric's bin directory on PATH",
        );
    } else {
        push(
            &mut checks,
            "path-order",
            "ok",
            "ferric bin is absent or no executable cargo precedes it",
        );
    }

    match crate::hints::load(cfg) {
        Ok(found) => push(
            &mut checks,
            "hints",
            if found.fresh(crate::events::now_ms()) {
                "ok"
            } else {
                "warn"
            },
            format!(
                "{}: {} worktrees{}",
                found.source,
                found.worktrees.len(),
                if found.complete { "" } else { " (incomplete)" }
            ),
        ),
        Err(reason) => push(&mut checks, "hints", "warn", reason),
    }

    checks
}

fn check_kache(checks: &mut Vec<Check>, home: &Home, cfg: &Config) {
    let bin = &cfg.kache.bin;
    if bin.exists() {
        push(checks, "kache-bin", "ok", bin.display().to_string());
        // Through ferric's Kache env, so even this writes its log only under
        // FERRIC_HOME.
        let version_args = [std::ffi::OsString::from("--version")];
        match kacheenv::kache_command(home, cfg, None, &version_args).output() {
            Ok(output) => {
                let stdout = String::from_utf8_lossy(&output.stdout);
                if output.status.success() && stdout.contains(&cfg.kache.expected_version) {
                    push(checks, "kache-version", "ok", stdout.trim().to_owned());
                } else {
                    push(
                        checks,
                        "kache-version",
                        "fail",
                        format!(
                            "expected {:?} in successful --version output, got {:?}",
                            cfg.kache.expected_version,
                            stdout.trim()
                        ),
                    );
                }
            }
            Err(error) => push(
                checks,
                "kache-version",
                "fail",
                format!("could not run {} --version: {error}", bin.display()),
            ),
        }
    } else {
        push(
            checks,
            "kache-bin",
            "fail",
            format!("{} does not exist", bin.display()),
        );
        push(checks, "kache-version", "fail", "Kache binary is missing");
    }

    match kacheenv::check_config(home) {
        Ok(()) => push(checks, "kache-config", "ok", "matches ferric's template"),
        Err(error) => push(checks, "kache-config", "fail", format!("{error:#}")),
    }

    let shim = home.kache_shim();
    let points_at_bin = fs::symlink_metadata(&shim)
        .is_ok_and(|metadata| metadata.file_type().is_symlink())
        && fs::metadata(&shim)
            .ok()
            .zip(fs::metadata(bin).ok())
            .is_some_and(|(left, right)| same_file(&left, &right));
    if points_at_bin {
        push(checks, "kache-shim", "ok", shim.display().to_string());
    } else {
        push(
            checks,
            "kache-shim",
            "warn",
            format!("{} does not resolve to {}", shim.display(), bin.display()),
        );
    }
}

fn check_kache_init_traces(checks: &mut Vec<Check>) {
    let mut traces = Vec::new();
    let cargo_config = std::env::var_os("CARGO_HOME")
        .filter(|path| !path.is_empty())
        .map(|path| Path::new(&path).join("config.toml"))
        .or_else(|| {
            std::env::var_os("HOME")
                .filter(|path| !path.is_empty())
                .map(|path| Path::new(&path).join(".cargo/config.toml"))
        });
    if let Some(path) = cargo_config {
        match fs::read_to_string(&path) {
            Ok(contents)
                if contents.lines().any(|line| {
                    line.contains("rustc-wrapper") && line.to_lowercase().contains("kache")
                }) =>
            {
                traces.push(format!("Kache rustc-wrapper in {}", path.display()));
            }
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => {
                traces.push(format!("could not read {}: {error}", path.display()));
            }
            _ => {}
        }
    }

    if let Some(home) = std::env::var_os("HOME").filter(|path| !path.is_empty()) {
        let launch_agents = Path::new(&home).join("Library/LaunchAgents");
        if let Ok(items) = fs::read_dir(&launch_agents) {
            for item in items.flatten() {
                let path = item.path();
                let contains_kache = item
                    .file_name()
                    .to_string_lossy()
                    .to_lowercase()
                    .contains("kache");
                if contains_kache && item.file_type().is_ok_and(|kind| kind.is_file()) {
                    traces.push(format!("Kache LaunchAgent {}", path.display()));
                }
            }
        }
    }

    if traces.is_empty() {
        push(
            checks,
            "kache-init-traces",
            "ok",
            "no Kache init traces found",
        );
    } else {
        push(checks, "kache-init-traces", "warn", traces.join("; "));
    }
}

/// Opens the event log for reading, without blocking and never through a
/// symlink.
fn open_events(path: &Path) -> std::io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt as _;
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(path)
}

fn check_login_files(checks: &mut Vec<Check>, home: &Home) {
    let bin_dir = home.bin_dir();
    let bin = bin_dir.to_string_lossy();
    let files = [
        ".zshrc",
        ".zprofile",
        ".bashrc",
        ".bash_profile",
        ".profile",
    ];
    let mut offenders = Vec::new();
    if let Some(user_home) = std::env::var_os("HOME").filter(|path| !path.is_empty()) {
        for name in files {
            let path = Path::new(&user_home).join(name);
            if fs::read_to_string(&path).is_ok_and(|contents| contents.contains(bin.as_ref())) {
                offenders.push(path.display().to_string());
            }
        }
    }
    if offenders.is_empty() {
        push(
            checks,
            "login-files",
            "ok",
            "ferric bin is absent from login files",
        );
    } else {
        push(
            checks,
            "login-files",
            "fail",
            format!(
                "ferric's shim is on a login PATH; remove it ({})",
                offenders.join(", ")
            ),
        );
    }
}

/// The guard's ancestor backstop must work here (the shim refuses without
/// it), and what whole-tree cancellation guarantees on this platform.
fn check_supervision(checks: &mut Vec<Check>) {
    match crate::procinfo::ferric_ancestors() {
        Ok(count) if count.unknown == 0 => {
            push(
                checks,
                "ancestry",
                "ok",
                "the recursion guard can count ferric ancestors",
            );
        }
        Ok(count) => push(
            checks,
            "ancestry",
            "warn",
            format!(
                "{} ancestor(s) have an executable that can't be identified; each counts toward [shim].max_depth",
                count.unknown
            ),
        ),
        Err(error) => push(
            checks,
            "ancestry",
            "fail",
            format!(
                "ferric ancestors can't be counted here ({error}); the shim refuses every cargo"
            ),
        ),
    }
    if cfg!(target_os = "linux") {
        push(
            checks,
            "cancellation",
            "ok",
            "whole-tree: the shim is a subreaper, so a cancel reaches every live process the build started (pidfd delivery)",
        );
    } else {
        push(
            checks,
            "cancellation",
            "warn",
            "best-effort with backstop: a process created and gone before ferric observes it, or a member that execs, forks and exits before ferric reads its new pid version (usually under 1 ms), can leave children that escape a cancel when their build token is unreadable (a platform binary such as /bin/sh) or cleared; ferric reports build processes still running after one",
        );
    }
}

fn push(checks: &mut Vec<Check>, name: &str, status: &str, detail: impl Into<String>) {
    checks.push(Check {
        name: name.to_owned(),
        status: status.to_owned(),
        detail: detail.into(),
    });
}

fn executable_file(metadata: fs::Metadata) -> bool {
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(unix)]
fn same_file(left: &fs::Metadata, right: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    left.dev() == right.dev() && left.ino() == right.ino()
}

#[cfg(not(unix))]
fn same_file(_left: &fs::Metadata, _right: &fs::Metadata) -> bool {
    false
}
