//! Where a cargo invocation builds (phase 01's cheap resolution; phase 02
//! replaces it with `cargo metadata`), and Kache's `built()` test.

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

/// The invocation's layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Layout {
    /// The workspace root, when one was found.
    pub workspace: Option<PathBuf>,
    /// The target root `T`, when one was found (`None` = pass-through).
    pub target: Option<PathBuf>,
}

/// `--target-dir` in `args`, else `CARGO_TARGET_DIR`/`CARGO_BUILD_TARGET_DIR`
/// from `env`, else `<workspace>/target`. The workspace is the nearest
/// ancestor `Cargo.toml` with `[workspace]`, else the nearest `Cargo.toml`,
/// starting from `--manifest-path`'s directory or `cwd`. Relative paths are
/// joined to `cwd`.
#[must_use]
pub fn resolve(cwd: &Path, args: &[OsString], env: &dyn Fn(&str) -> Option<OsString>) -> Layout {
    let manifest_start = option_value(args, "--manifest-path")
        .map(PathBuf::from)
        .map(|manifest| join_to_cwd(cwd, manifest))
        .and_then(|manifest| manifest.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| cwd.to_path_buf());
    let workspace = find_workspace(&manifest_start);

    let explicit_target = option_value(args, "--target-dir")
        .map(PathBuf::from)
        .or_else(|| env("CARGO_TARGET_DIR").map(PathBuf::from))
        .or_else(|| env("CARGO_BUILD_TARGET_DIR").map(PathBuf::from));
    let target = if let Some(target) = explicit_target {
        Some(join_to_cwd(cwd, target))
    } else {
        workspace.as_ref().map(|workspace| workspace.join("target"))
    };
    Layout { workspace, target }
}

/// Kache's `built()`: any of `T/.rustc_info.json`, `T/debug/.fingerprint`,
/// `T/debug/build` exists.
#[must_use]
pub fn built(target: &Path) -> bool {
    [
        target.join(".rustc_info.json"),
        target.join("debug/.fingerprint"),
        target.join("debug/build"),
    ]
    .iter()
    .any(|path| path.exists())
}

/// The value of a cargo option in `args` (`--opt v` or `--opt=v`), before
/// any `--`.
#[must_use]
pub fn option_value<'a>(args: &'a [OsString], name: &str) -> Option<&'a OsStr> {
    let option = OsStr::new(name);
    let mut args = args.iter();
    while let Some(argument) = args.next() {
        if argument == OsStr::new("--") {
            break;
        }
        if argument == option {
            return args.next().map(OsString::as_os_str);
        }
        if let Some(value) = option_assignment(argument, name) {
            return Some(value);
        }
    }
    None
}

fn join_to_cwd(cwd: &Path, path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        cwd.join(path)
    }
}

/// Cargo's workspace root for the package nearest `start`: the nearest
/// ancestor (starting at the package itself) whose manifest has a
/// `[workspace]` table; a package with its own `[workspace]` is its own
/// root. Without any, the nearest `Cargo.toml`. (Cargo also checks the root
/// lists the package as a member; this heuristic is only the fallback when
/// `cargo metadata` can't answer.)
fn find_workspace(start: &Path) -> Option<PathBuf> {
    let mut nearest = None;
    let mut current = Some(start);
    while let Some(directory) = current {
        let manifest = directory.join("Cargo.toml");
        if manifest.is_file() {
            nearest.get_or_insert_with(|| directory.to_path_buf());
            if std::fs::read_to_string(&manifest)
                .ok()
                .and_then(|text| text.parse::<toml::Table>().ok())
                .and_then(|table| table.get("workspace").cloned())
                .is_some_and(|workspace| workspace.is_table())
            {
                return Some(directory.to_path_buf());
            }
        }
        current = directory.parent();
    }
    nearest
}

#[cfg(unix)]
fn option_assignment<'a>(argument: &'a OsStr, name: &str) -> Option<&'a OsStr> {
    use std::os::unix::ffi::OsStrExt as _;
    let bytes = argument.as_bytes();
    let prefix = name.as_bytes();
    if bytes.starts_with(prefix) && bytes.get(prefix.len()) == Some(&b'=') {
        Some(OsStr::from_bytes(&bytes[prefix.len() + 1..]))
    } else {
        None
    }
}

#[cfg(not(unix))]
fn option_assignment<'a>(argument: &'a OsStr, name: &str) -> Option<&'a OsStr> {
    argument
        .to_str()?
        .strip_prefix(name)
        .and_then(|rest| rest.strip_prefix('='))
        .map(OsStr::new)
}

/// What phase 02's authoritative resolution found for a heavy command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Resolved {
    /// A target ferric always checks but records only when verified.
    Target(TargetLayout),
    /// Not managed: run with a `build` slot only. The reason
    /// is for event `target.passthrough`: `"no-workspace"`, `"no-git"`,
    /// `"install"`, `"empty-target-dir"`.
    PassThrough(&'static str),
    /// Config-bearing arguments were given (`--config`, `-C`, `-Z`,
    /// `+toolchain`) but `cargo metadata` failed: refuse, never guess.
    Unresolved(String),
}

/// A resolved target and where it lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetLayout {
    /// Whether the target comes from the invocation, environment or metadata
    /// rather than a guess at the workspace default.
    pub verified: bool,
    /// The candidate path (absolute, not canonicalized), for the symlink check.
    pub raw: PathBuf,
    /// `raw` canonicalized; if it doesn't exist yet, its nearest existing
    /// ancestor canonicalized with the rest joined on.
    pub target: PathBuf,
    /// The workspace root (canonical).
    pub workspace: PathBuf,
    /// The nearest ancestor of the workspace that holds `.git` (canonical).
    pub worktree: PathBuf,
    /// Cargo's build directory, when configured apart from the target
    /// (`build.build-dir`, `CARGO_BUILD_BUILD_DIR`), as metadata reported it
    /// (canonicalized as `target` is). Cargo then keeps `.rustc_info.json`
    /// and the fingerprints there, not in the target: it is what says
    /// whether the build is new.
    pub build_dir: Option<BuildDir>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BuildDir {
    pub raw: PathBuf,
    pub path: PathBuf,
}

/// Phase 02's resolution (see `docs/targets.md`, "Targets and worktree paths"):
/// `--target-dir`, else `<real_cargo> [+toolchain] metadata --no-deps
/// --offline --format-version 1` (with `--manifest-path`, `--config`, `-C`,
/// `-Z` passed through, the inherited environment plus
/// `FERRIC_SLOT_HELD=1`, output captured), else (only without config-bearing
/// arguments) the env vars, then the walk-up of [`resolve`].
#[must_use]
pub fn resolve_target(
    cwd: &Path,
    args: &[OsString],
    env: &dyn Fn(&str) -> Option<OsString>,
    real_cargo: &Path,
    probe_env: &[(OsString, OsString)],
) -> Resolved {
    let options = args.split(|arg| arg == "--").next().unwrap_or_default();
    let mut words = options.iter();
    while let Some(word) = words.next() {
        if word != "--target-dir" || words.next().is_some() {
            continue;
        }
        let prefix = &options[..options.len() - 1];
        // Only the probe omits the incomplete option. Protect the likely
        // output, but never give ferric ownership of it on this evidence.
        let mut result = resolve_output(cwd, prefix, env, real_cargo, probe_env);
        if let Resolved::Target(layout) = &mut result {
            layout.verified = false;
        }
        return result;
    }
    resolve_output(cwd, args, env, real_cargo, probe_env)
}

fn resolve_output(
    cwd: &Path,
    args: &[OsString],
    env: &dyn Fn(&str) -> Option<OsString>,
    real_cargo: &Path,
    probe_env: &[(OsString, OsString)],
) -> Resolved {
    let install = crate::shim::subcommand(args) == Some("install");
    if install && option_value(args, "--path").is_none() {
        return Resolved::PassThrough("install");
    }
    // The invocation directory: cargo applies `-C <dir>` before anything
    // else. Ferric applies it here (and never forwards it to metadata, which
    // runs from this directory), so it is applied exactly once. Relative
    // `--target-dir`, `CARGO_TARGET_DIR` and `--config` files resolve from it.
    let invocation = match change_dir_value(args) {
        Some(dir) => join_to_cwd(cwd, PathBuf::from(dir)),
        None => cwd.to_path_buf(),
    };
    // `cargo install --path <dir>` selects that crate's workspace, but cargo
    // does not change its directory: only the workspace search starts there.
    let crate_manifest = option_value(args, "--path")
        .filter(|_| install)
        .map(|dir| join_to_cwd(&invocation, PathBuf::from(dir)).join("Cargo.toml"));
    let crate_dir = crate_manifest
        .as_deref()
        .and_then(Path::parent)
        .map_or_else(|| invocation.clone(), Path::to_path_buf);

    // The fallback walk-up honours `--manifest-path` (relative to the
    // invocation directory); `install --path` starts at the crate.
    let walkup = if crate_manifest.is_some() {
        resolve(&crate_dir, &[], &|_| None)
    } else {
        resolve(&invocation, args, &|_| None)
    };
    // Pass through before metadata for a missing workspace or checkout.
    // Refuse .git lookup errors, symlinks and special files.
    let Some(candidate) = walkup.workspace.as_deref() else {
        return Resolved::PassThrough("no-workspace");
    };
    match nearest_git(candidate) {
        Ok(Some(_)) => {}
        Ok(None) => return Resolved::PassThrough("no-git"),
        Err(error) => return Resolved::Unresolved(format!("git metadata: {error}")),
    }
    // `install --path` with an inline `--config KEY=VALUE`: cargo resolves
    // such values from its own directory, not the crate's, where metadata
    // must run; rather than translate TOML, refuse to guess.
    if crate_manifest.is_some() && inline_config(args) {
        return Resolved::Unresolved(
            "`install --path` with an inline `--config KEY=VALUE`; pass a config file instead"
                .to_owned(),
        );
    }
    let explicit_target = option_value(args, "--target-dir").map(PathBuf::from);
    if explicit_target
        .as_ref()
        .is_some_and(|target| target.as_os_str().is_empty())
    {
        return Resolved::PassThrough("empty-target-dir");
    }
    // For `install --path`, cargo discovers `.cargo/config.toml` from the
    // crate's directory, so metadata runs there, with every
    // invocation-relative input made absolute first.
    let metadata_dir = if crate_manifest.is_some() {
        &crate_dir
    } else {
        &invocation
    };
    let (raw, workspace, build_dir) = match cargo_metadata(
        metadata_dir,
        &invocation,
        args,
        env,
        real_cargo,
        crate_manifest.as_deref(),
        probe_env,
    ) {
        Ok(metadata) => {
            let metadata_workspace = metadata
                .get("workspace_root")
                .and_then(serde_json::Value::as_str)
                .map(|w| join_to_cwd(&invocation, PathBuf::from(w)))
                .filter(|w| w.is_dir());
            let Some(workspace) = metadata_workspace.or(walkup.workspace.clone()) else {
                return Resolved::PassThrough("no-workspace");
            };
            let text = |key: &str| metadata.get(key).and_then(serde_json::Value::as_str);
            let build_dir = match text("build_directory") {
                Some(dir) if !dir.is_empty() && Some(dir) == text("target_directory") => None,
                Some(dir) => Some(PathBuf::from(dir)),
                None if option_value(args, "--config").is_none() => {
                    let value = env("CARGO_BUILD_BUILD_DIR");
                    if value
                        .as_ref()
                        .is_some_and(|dir| dir.to_string_lossy().contains('{'))
                    {
                        return Resolved::Unresolved(
                            "metadata omitted the expanded build directory".into(),
                        );
                    }
                    value.map(PathBuf::from)
                }
                None => None,
            };
            let target = match explicit_target {
                Some(target) => target,
                None => match metadata
                    .get("target_directory")
                    .and_then(serde_json::Value::as_str)
                {
                    Some(target) => PathBuf::from(target),
                    None => {
                        return metadata_failure(
                            &invocation,
                            args,
                            env,
                            &walkup,
                            build_dir,
                            "metadata omitted target_directory",
                        );
                    }
                },
            };
            (join_to_cwd(&invocation, target), workspace, build_dir)
        }
        Err(reason) => {
            return metadata_failure(&invocation, args, env, &walkup, env_build_dir(env), &reason);
        }
    };
    finish(&invocation, raw, workspace, build_dir, true)
}

/// Where a pass-through build writes, as far as the command line and the
/// environment say it (phase 06's floor reads these volumes), and whether
/// its build output is among them. The build output, in cargo's order:
/// `--target-dir`, else `CARGO_TARGET_DIR` (both beat any config), else
/// `CARGO_BUILD_TARGET_DIR` only when no `--config` is given (a `--config`
/// value or file, which may set `build.target-dir`, beats it); each from
/// the invocation directory, `-C` applied. Cargo's build directory too,
/// when `CARGO_BUILD_BUILD_DIR` gives it and no `--config` can override it
/// (a template, with `{...}` anywhere in it, is cargo's to expand: not
/// known here). `cargo
/// install` also writes to its root: `--root`, else `CARGO_INSTALL_ROOT`.
/// Nothing else is guessed: a config file (`build.target-dir`,
/// `build.build-dir`, `install.root`) can move cargo's defaults (the
/// workspace's `target`, a temporary directory, `~/.cargo`), and reading it
/// needs metadata.
#[must_use]
pub fn passthrough_outputs(
    cwd: &Path,
    args: &[OsString],
    env: &dyn Fn(&str) -> Option<OsString>,
) -> (Vec<PathBuf>, bool) {
    let invocation = match change_dir_value(args) {
        Some(dir) => join_to_cwd(cwd, PathBuf::from(dir)),
        None => cwd.to_path_buf(),
    };
    let given = |value: Option<OsString>| value.filter(|v| !v.is_empty()).map(PathBuf::from);
    let no_config = option_value(args, "--config").is_none();
    let output = given(option_value(args, "--target-dir").map(OsStr::to_os_string))
        .or_else(|| given(env("CARGO_TARGET_DIR")))
        .or_else(|| {
            no_config
                .then(|| given(env("CARGO_BUILD_TARGET_DIR")))
                .flatten()
        });
    let known = output.is_some();
    let mut paths: Vec<PathBuf> = output
        .into_iter()
        .map(|dir| join_to_cwd(&invocation, dir))
        .collect();
    if no_config
        && let Some(dir) =
            given(env("CARGO_BUILD_BUILD_DIR")).filter(|dir| !dir.to_string_lossy().contains('{'))
    {
        paths.push(join_to_cwd(&invocation, dir));
    }
    if crate::shim::subcommand(args) == Some("install") {
        let root = given(option_value(args, "--root").map(OsStr::to_os_string))
            .or_else(|| given(env("CARGO_INSTALL_ROOT")));
        paths.extend(root.map(|root| join_to_cwd(&invocation, root)));
    }
    (paths, known)
}

/// Canonical workspace, worktree and target for a resolved `raw` target.
fn finish(
    invocation: &Path,
    raw: PathBuf,
    workspace: PathBuf,
    build_dir: Option<PathBuf>,
    verified: bool,
) -> Resolved {
    // Normalize trailing separators and `.` components, so `W/target/` is
    // checked as `W/target` (a trailing slash would make lstat follow a
    // symlinked target).
    let raw: PathBuf = raw.components().collect();
    let workspace = match workspace.canonicalize() {
        Ok(root) => root,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Resolved::PassThrough("no-workspace");
        }
        Err(error) => return Resolved::Unresolved(format!("workspace: {error}")),
    };
    let worktree = match nearest_git(&workspace) {
        Ok(Some(root)) => root.to_owned(),
        Ok(None) => return Resolved::PassThrough("no-git"),
        Err(error) => return Resolved::Unresolved(format!("git metadata: {error}")),
    };
    let target = match canonicalize_with_missing(&raw) {
        Ok(target) => target,
        Err(error) => {
            return Resolved::Unresolved(format!("target path {}: {error}", raw.display()));
        }
    };
    let build_dir = if let Some(dir) = build_dir {
        if dir.as_os_str().is_empty() {
            return Resolved::Unresolved("the build directory is empty".into());
        }
        let raw: PathBuf = join_to_cwd(invocation, dir).components().collect();
        let path = match canonicalize_with_missing(&raw) {
            Ok(path) => path,
            Err(error) => {
                return Resolved::Unresolved(format!("build directory {}: {error}", raw.display()));
            }
        };
        Some(BuildDir { raw, path })
    } else {
        None
    };
    Resolved::Target(TargetLayout {
        verified,
        raw,
        target,
        workspace,
        worktree,
        build_dir,
    })
}

fn env_build_dir(env: &dyn Fn(&str) -> Option<OsString>) -> Option<PathBuf> {
    env("CARGO_BUILD_BUILD_DIR")
        .filter(|dir| !dir.to_string_lossy().contains('{'))
        .map(PathBuf::from)
}

/// Metadata failed: without config-bearing arguments, use `--target-dir`,
/// then the environment (relative to the invocation directory), else
/// `<workspace>/target`; with them, refuse.
fn metadata_failure(
    invocation: &Path,
    args: &[OsString],
    env: &dyn Fn(&str) -> Option<OsString>,
    walkup: &Layout,
    build_dir: Option<PathBuf>,
    reason: &str,
) -> Resolved {
    if has_config_bearing_args(args) {
        return Resolved::Unresolved(reason.to_owned());
    }
    let Some(workspace) = walkup.workspace.clone() else {
        return Resolved::PassThrough("no-workspace");
    };
    let target = option_value(args, "--target-dir")
        .map(OsStr::to_os_string)
        .or_else(|| env("CARGO_TARGET_DIR"))
        .or_else(|| env("CARGO_BUILD_TARGET_DIR"));
    let (raw, verified) = match target {
        Some(dir) if dir.is_empty() => {
            return Resolved::Unresolved("the target directory variable is empty".into());
        }
        Some(dir) => (join_to_cwd(invocation, PathBuf::from(dir)), true),
        None => (workspace.join("target"), false),
    };
    finish(invocation, raw, workspace, build_dir, verified)
}

fn cargo_metadata(
    cwd: &Path,
    invocation: &Path,
    args: &[OsString],
    env: &dyn Fn(&str) -> Option<OsString>,
    real_cargo: &Path,
    manifest: Option<&Path>,
    probe_env: &[(OsString, OsString)],
) -> Result<serde_json::Value, String> {
    let mut metadata_args = metadata_args(args);
    if cwd != invocation {
        // Running elsewhere than cargo's own directory: anchor relative
        // `--config <file>` and `--manifest-path` values there.
        absolutize_paths(&mut metadata_args, invocation);
    }
    if let Some(manifest) = manifest {
        metadata_args.push(OsString::from("--manifest-path"));
        metadata_args.push(manifest.as_os_str().to_owned());
    }
    let start = Instant::now();
    let mut command = Command::new(real_cargo);
    // The probe is a hop like any other: it gets the build's scrubbed
    // environment (no inherited `KACHE_*` or wrapper), with the recursion
    // depth at its maximum, so a probe that re-enters ferric is refused at
    // once instead of fanning out.
    command
        .env_clear()
        .envs(probe_env.iter().map(|(k, v)| (k, v)));
    if cwd != invocation {
        // Cargo resolves these from its own directory (`CARGO_HOME` too: a
        // relative one would otherwise name another config here); a `{...}`
        // path template (`build.build-dir` style) is cargo's to expand.
        for name in [
            "CARGO_TARGET_DIR",
            "CARGO_BUILD_TARGET_DIR",
            "CARGO_BUILD_BUILD_DIR",
            "CARGO_HOME",
        ] {
            if let Some(value) =
                env(name).filter(|v| !v.is_empty() && !v.to_string_lossy().starts_with('{'))
            {
                command.env(name, join_to_cwd(invocation, PathBuf::from(value)));
            }
        }
    }
    // The build's `--target-dir` (never forwarded to metadata) goes in as
    // `CARGO_TARGET_DIR`, anchored to the invocation, so metadata's
    // `target_directory` is the target the build uses, and its
    // `build_directory` differs from it only when one is configured apart.
    // After the variables above: `--target-dir` beats `CARGO_TARGET_DIR`.
    if let Some(target) = option_value(args, "--target-dir") {
        command.env(
            "CARGO_TARGET_DIR",
            join_to_cwd(invocation, PathBuf::from(target)),
        );
    }
    // Its own process group, so a wrapper's leftover child holding the
    // output pipes can be killed too, and joining the readers never hangs.
    command
        .args(&metadata_args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = crate::sig::ChildGroup::spawn(&mut command)
        .map_err(|error| format!("could not run cargo metadata: {error}"))?;

    let stdout = child
        .take_stdout()
        .map(|pipe| crate::pipes::Collector::start(pipe, 64 << 20));
    let stderr = child
        .take_stderr()
        .map(|pipe| crate::pipes::Collector::start(pipe, 1 << 20));

    // The group is killed while its leader is still unreaped (its exit is
    // seen without a reap), so the group id can't belong to anyone else
    // yet; only then is the leader reaped.
    let group = child.pgid();
    let deadline = start + Duration::from_secs(30);
    let mut timed_out = false;
    loop {
        match child.exited() {
            Ok(Some(_)) => break,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
            Ok(None) => {
                timed_out = true;
                break;
            }
            Err(_) => break,
        }
    }
    crate::fault::trace(&format!("metadata.leader {group}"));
    crate::fault::pause("metadata.before-group-kill");
    // The process group this probe created (`sig` refuses it once the
    // leader is reaped).
    let _ = child.signal(libc::SIGKILL);
    let status = child.wait();
    let collect = |collector: Option<crate::pipes::Collector>| {
        collector.and_then(|c| c.finish(Instant::now() + crate::pipes::GRACE))
    };
    let (stdout, stderr) = (collect(stdout), collect(stderr));
    let stderr = stderr.unwrap_or_default();
    let stderr_text = String::from_utf8_lossy(&stderr);
    let stderr_line = stderr_text.lines().next().unwrap_or("").trim();
    if timed_out {
        return Err(with_stderr(
            "cargo metadata timed out after 30s",
            stderr_line,
        ));
    }
    let Some(stdout) = stdout else {
        return Err(with_stderr(
            "cargo metadata's output was held open by something it started, or too large",
            stderr_line,
        ));
    };
    let status = status.map_err(|error| {
        with_stderr(&format!("cargo metadata wait failed: {error}"), stderr_line)
    })?;
    if !status.success() {
        return Err(with_stderr(
            &format!("cargo metadata exited with {status}"),
            stderr_line,
        ));
    }
    serde_json::from_slice(&stdout).map_err(|error| {
        with_stderr(
            &format!("cargo metadata returned invalid JSON: {error}"),
            stderr_line,
        )
    })
}

fn with_stderr(reason: &str, stderr_line: &str) -> String {
    if stderr_line.is_empty() {
        reason.to_owned()
    } else {
        let short = stderr_line.chars().take(240).collect::<String>();
        format!("{reason}: {short}")
    }
}

/// `[+toolchain] [--config ..] [-Z ..] metadata --no-deps --offline
/// --format-version 1 [--manifest-path ..]`: cargo's global options go
/// before the subcommand. `-C` and `install --path` are not forwarded: the
/// caller runs metadata from the directory they name.
fn metadata_args(args: &[OsString]) -> Vec<OsString> {
    let mut globals = Vec::new();
    let mut after = Vec::new();
    let mut start = 0;
    if args
        .first()
        .and_then(|arg| arg.to_str())
        .is_some_and(|arg| arg.starts_with('+') && arg.len() > 1)
    {
        globals.push(args[0].clone());
        start = 1;
    }
    let install = crate::shim::subcommand(args) == Some("install");
    let mut i = start;
    while i < args.len() {
        let Some(arg) = args[i].to_str() else {
            i += 1;
            continue;
        };
        if arg == "--" {
            break;
        }
        let next = args.get(i + 1).cloned();
        match arg {
            // `-C` is applied by `resolve_target` (metadata runs there).
            "-C" => {
                i += 2;
                continue;
            }
            "--config" | "-Z" => {
                globals.push(args[i].clone());
                if let Some(next) = next {
                    globals.push(next);
                }
                i += 2;
                continue;
            }
            "--manifest-path" => {
                after.push(args[i].clone());
                if let Some(next) = next {
                    after.push(next);
                }
                i += 2;
                continue;
            }
            // Metadata already runs in the `install --path` crate's dir.
            "--path" if install => {
                i += 2;
                continue;
            }
            _ if arg.starts_with("-C") => {}
            _ if arg.starts_with("--config=") || (arg.starts_with("-Z") && arg.len() > 2) => {
                globals.push(args[i].clone());
            }
            _ if arg.starts_with("--manifest-path=") => after.push(args[i].clone()),
            _ => {}
        }
        i += 1;
    }
    globals.extend(
        [
            "metadata",
            "--no-deps",
            "--offline",
            "--format-version",
            "1",
        ]
        .map(OsString::from),
    );
    globals.extend(after);
    globals
}

fn has_config_bearing_args(args: &[OsString]) -> bool {
    args.first()
        .and_then(|arg| arg.to_str())
        .is_some_and(|arg| arg.starts_with('+') && arg.len() > 1)
        || args
            .iter()
            .take_while(|arg| *arg != OsStr::new("--"))
            .any(|arg| {
                arg == OsStr::new("--config")
                    || arg == OsStr::new("-C")
                    || arg == OsStr::new("-Z")
                    || arg.to_str().is_some_and(|arg| {
                        arg.starts_with("--config=")
                            || (arg.starts_with("-Z") && arg.len() > 2)
                            || (arg.starts_with("-C") && arg.len() > 2)
                    })
            })
}

/// cargo's own directory for `args`: `cwd`, with `-C <dir>` applied
/// first, as cargo does.
#[must_use]
pub fn invocation_dir(cwd: &Path, args: &[OsString]) -> PathBuf {
    match change_dir_value(args) {
        Some(dir) => join_to_cwd(cwd, PathBuf::from(dir)),
        None => cwd.to_path_buf(),
    }
}

/// `cargo metadata --no-deps` for the invocation in `args` (its `-C`
/// directory applied first, as cargo does): the workspace's packages and
/// their targets, for a flaky test's rerun (phase 08). Same probe as
/// [`resolve_target`]'s: its own process group, bounded, its output capped.
///
/// # Errors
///
/// The probe failed, timed out, or printed no valid JSON.
pub fn workspace_metadata(
    cwd: &Path,
    args: &[OsString],
    env: &dyn Fn(&str) -> Option<OsString>,
    real_cargo: &Path,
    probe_env: &[(OsString, OsString)],
) -> Result<serde_json::Value, String> {
    let invocation = invocation_dir(cwd, args);
    cargo_metadata(
        &invocation,
        &invocation,
        args,
        env,
        real_cargo,
        None,
        probe_env,
    )
}

pub(crate) fn nearest_git(directory: &Path) -> std::io::Result<Option<&Path>> {
    for ancestor in directory.ancestors() {
        match std::fs::symlink_metadata(ancestor.join(".git")) {
            Ok(metadata) if metadata.is_file() || metadata.is_dir() => return Ok(Some(ancestor)),
            Ok(_) => return Err(std::io::Error::other("unexpected git metadata type")),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(None)
}

#[cfg(target_os = "macos")]
fn case_sensitive(parent: &crate::fsat::Dir) -> bool {
    use std::os::fd::{AsFd, AsRawFd};
    unsafe { libc::fpathconf(parent.as_fd().as_raw_fd(), libc::_PC_CASE_SENSITIVE) == 1 }
}

#[cfg(any(target_os = "macos", test))]
fn missing_names_match(left: &OsStr, right: &OsStr, sensitive: bool) -> bool {
    let left = left.as_encoded_bytes();
    let right = right.as_encoded_bytes();
    left == right
        || !left.is_ascii()
        || !right.is_ascii()
        || (!sensitive && left.eq_ignore_ascii_case(right))
}

#[test]
fn missing_output_names_use_the_parent_volume_rules() {
    let matches = |left: &str, right: &str, sensitive| {
        missing_names_match(OsStr::new(left), OsStr::new(right), sensitive)
    };
    assert!(!matches("OUT", "out", true), "folded a case-sensitive name");
    assert!(matches("OUT", "out", false), "missed an ASCII alias");
    assert!(!matches("out", "other", false));
    assert!(
        matches("caf\u{e9}", "cafe\u{301}", false),
        "missed a Unicode alias"
    );
    assert!(
        matches("caf\u{e9}", "cafe\u{301}", true),
        "missed a Unicode alias on a case-sensitive volume"
    );
}

#[cfg(target_os = "macos")]
fn volume_prefix(path: &Path, prefix: &Path) -> std::io::Result<bool> {
    let mut parent = crate::fsat::Dir::open(Path::new("/"))?;
    let mut pairs = path.iter().zip(prefix).skip(1);
    while let Some((left, right)) = pairs.next() {
        let first = parent.ids(left)?;
        let second = if left == right {
            first
        } else {
            parent.ids(right)?
        };
        let (Some((first, true)), Some((second, true))) = (first, second) else {
            let sensitive = case_sensitive(&parent);
            return Ok(missing_names_match(left, right, sensitive)
                && pairs.all(|(part, name)| missing_names_match(part, name, sensitive)));
        };
        if first != second {
            return Ok(false);
        }
        parent = parent.child(left)?;
        if parent.self_stat()?.ids != first {
            return Ok(true);
        }
    }
    Ok(true)
}

pub(crate) fn output_starts_with(path: &Path, prefix: &Path) -> bool {
    #[cfg(target_os = "macos")]
    if !path.starts_with(prefix) && path.iter().count() >= prefix.iter().count() {
        return volume_prefix(path, prefix).unwrap_or(true);
    }
    path.starts_with(prefix)
}

pub(crate) const WHOLE_ASIDE_PREFIX: &str = ".target.ferric-removing-";

pub(crate) fn in_whole_aside(worktree: &Path, path: &Path) -> bool {
    let Some(name) = path
        .strip_prefix(worktree)
        .ok()
        .and_then(|rel| rel.iter().next())
    else {
        return false;
    };
    let bytes = name.as_encoded_bytes();
    let prefix = WHOLE_ASIDE_PREFIX.as_bytes();
    #[cfg(target_os = "macos")]
    if bytes
        .get(..prefix.len())
        .is_some_and(|head| head.eq_ignore_ascii_case(prefix))
        && !crate::fsat::Dir::open(worktree).is_ok_and(|dir| case_sensitive(&dir))
    {
        return true;
    }
    bytes.starts_with(prefix)
}

pub(crate) fn outputs_overlap(first: &Path, second: &Path) -> bool {
    output_starts_with(first, second) || output_starts_with(second, first)
}

/// `raw` canonicalized; if it doesn't exist yet, its nearest existing
/// ancestor canonicalized with the rest joined on. A `..` or `.` in the
/// missing part is refused: it could escape the worktree once created.
fn canonicalize_with_missing(raw: &Path) -> std::io::Result<PathBuf> {
    let mut ancestor = raw;
    loop {
        match ancestor.canonicalize() {
            Ok(mut canonical) => {
                let suffix = raw.strip_prefix(ancestor).map_err(std::io::Error::other)?;
                canonical.extend(missing_parts(suffix)?);
                return Ok(canonical);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
        ancestor = ancestor.parent().ok_or_else(|| {
            std::io::Error::new(std::io::ErrorKind::NotFound, "no existing target ancestor")
        })?;
    }
}

pub(crate) fn missing_parts(suffix: &Path) -> std::io::Result<Vec<&OsStr>> {
    suffix
        .components()
        .map(|component| match component {
            std::path::Component::Normal(name) => Ok(name),
            _ => Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "path has `.` or `..` in a missing component",
            )),
        })
        .collect()
}

#[test]
fn missing_paths_use_the_same_bytes_for_builds_and_probes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path().canonicalize().unwrap();
    std::fs::create_dir(root.join(".git")).unwrap();
    let raw = root.join("missing//build");
    let expected = root.join("missing/build");
    let resolved = canonicalize_with_missing(&raw).unwrap();
    assert_eq!(resolved.as_os_str(), expected.as_os_str());
    let Resolved::Target(layout) = finish(
        &root,
        root.join("target"),
        root.clone(),
        Some(raw.clone()),
        true,
    ) else {
        panic!("resolve separate build directory");
    };
    let build_dir = layout.build_dir.unwrap().path;
    let home = crate::home::Home::at(root.join("home"));
    let probe = crate::lease::probe_path(&home, &raw);
    assert_eq!(build_dir.as_os_str(), expected.as_os_str());
    assert_eq!(probe.target_id, Some(crate::target::target_id(&build_dir)));
}

/// Cargo's `-C <dir>` in any of its forms (`-C dir`, `-C=dir`, `-Cdir`),
/// before any `--`.
fn change_dir_value(args: &[OsString]) -> Option<&OsStr> {
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        let Some(text) = arg.to_str() else { continue };
        if text == "--" {
            return None;
        }
        if text == "-C" {
            return it.next().map(OsString::as_os_str);
        }
        if let Some(rest) = text.strip_prefix("-C") {
            let rest = rest.strip_prefix('=').unwrap_or(rest);
            if !rest.is_empty() {
                return Some(OsStr::new(&arg.to_str()?[text.len() - rest.len()..]));
            }
        }
    }
    None
}

/// Makes relative `--config <file>` (a value without `=`, i.e. a file, not
/// `KEY=VALUE`) and `--manifest-path` values absolute against `base`.
fn absolutize_paths(args: &mut [OsString], base: &Path) {
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].to_str().unwrap_or_default().to_owned();
        let (name, inline) = match flag.split_once('=') {
            Some((name @ ("--config" | "--manifest-path"), value)) => {
                (name.to_owned(), Some(value.to_owned()))
            }
            _ if flag == "--config" || flag == "--manifest-path" => (flag.clone(), None),
            _ => {
                i += 1;
                continue;
            }
        };
        let is_path = |v: &str| name == "--manifest-path" || !v.contains('=');
        match inline {
            Some(value) => {
                if is_path(&value) && Path::new(&value).is_relative() {
                    args[i] = OsString::from(format!("{name}={}", base.join(&value).display()));
                }
            }
            None => {
                if let Some(value) = args.get(i + 1).and_then(|v| v.to_str()).map(str::to_owned)
                    && is_path(&value)
                    && Path::new(&value).is_relative()
                {
                    args[i + 1] = base.join(value).into_os_string();
                }
                i += 1;
            }
        }
        i += 1;
    }
}

/// Whether `args` has a `--config KEY=VALUE` (inline, not a file).
fn inline_config(args: &[OsString]) -> bool {
    let mut it = args.iter().filter_map(|a| a.to_str());
    while let Some(arg) = it.next() {
        if arg == "--" {
            return false;
        }
        let value = match arg.strip_prefix("--config=") {
            Some(value) => Some(value),
            None if arg == "--config" => it.next(),
            None => None,
        };
        if value.is_some_and(|v| v.contains('=')) {
            return true;
        }
    }
    false
}
