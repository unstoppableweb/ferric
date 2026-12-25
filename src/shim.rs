//! The cargo shim (ferric run as `cargo`): recursion guard, real-cargo
//! resolution, the admission loop (phase 01: `warm`/`cold` classes, `cold`
//! and `build` pools), the holder, the launch handshake and signal
//! forwarding. See `docs/shim.md`, "The shim".

use std::collections::HashSet;
use std::ffi::{OsStr, OsString};
use std::fs::File;
use std::os::fd::AsRawFd as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::config::Config;
use crate::home::{Home, Pool};
use crate::launch::Exit;
use crate::{escape_controls, escape_path};
use crate::{
    events, exit, guard, holder, kacheenv, launch, layout, procinfo, resolve, seed, signals, slots,
    target,
};

const MAX_ABSENT_REGISTRATIONS: usize = 16;

fn remember_absent_registration(ids: &mut HashSet<String>, id: &str) -> bool {
    if ids.contains(id) {
        return true;
    }
    if ids.len() == MAX_ABSENT_REGISTRATIONS {
        return false;
    }
    ids.insert(id.to_owned());
    true
}

/// Subcommands that never compile, so they skip the slots. Everything else
/// is heavy, aliases (`xtask`, `lint`) and external subcommands (`hack`,
/// `insta`, `tarpaulin`) included: a denylist of heavy commands lets any
/// alias build without a slot.
pub const LIGHT: &[&str] = &[
    "help",
    "metadata",
    "locate-project",
    "pkgid",
    "read-manifest",
    "verify-project",
    "tree",
    "search",
    "version",
    "fetch",
    "update",
    "generate-lockfile",
    "new",
    "init",
    "add",
    "remove",
    "login",
    "logout",
    "owner",
    "yank",
    "config",
    "info",
    "report",
    "fmt",
];

/// Heavy subcommands the free-space floor (phase 06) never stops: they free
/// space. They keep their slots.
pub const FLOOR_EXEMPT: &[&str] = &["clean", "uninstall"];

/// Global cargo options that take a separate value.
pub const VALUED: &[&str] = &["--config", "-C", "-Z", "--color", "--explain"];

/// No longer set or trusted: nesting is decided from the slot records (see
/// `nested_slot`). Kept so older environments carrying it
/// are documented; any value is ignored.
pub const SLOT_HELD_ENV: &str = "FERRIC_SLOT_HELD";

/// Overrides real-cargo discovery.
pub const REAL_CARGO_ENV: &str = "FERRIC_REAL_CARGO";

/// The cargo subcommand in `args`, if any (skips `+toolchain` and global
/// options, and their values).
#[must_use]
pub fn subcommand(args: &[OsString]) -> Option<&str> {
    let mut it = args.iter().filter_map(|a| a.to_str());
    while let Some(arg) = it.next() {
        if VALUED.contains(&arg) {
            it.next();
        } else if !arg.starts_with('-') && !arg.starts_with('+') {
            return Some(arg);
        }
    }
    None
}

/// The heavy subcommand in `args`, if it is one: any subcommand not in
/// [`LIGHT`]. No subcommand (`cargo`, `cargo -V`, `cargo --list`) is light.
#[must_use]
pub fn heavy(args: &[OsString]) -> Option<&str> {
    subcommand(args).filter(|s| !LIGHT.contains(s))
}

fn check_request(args: &[OsString], cargo: &Path, env: &[(OsString, OsString)]) -> Option<()> {
    let mut words = args.iter().map(|arg| arg.to_str()).peekable();
    if let Some(Some(tool)) = words.peek().copied()
        && let Some(name) = tool.strip_prefix('+')
    {
        if name.is_empty()
            || !name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"._-".contains(&byte))
        {
            return None;
        }
        words.next();
    }
    let mut command = None;
    let mut lib = false;
    let mut verbosity = 0;
    while let Some(word) = words.next() {
        match word? {
            name @ ("check" | "clippy") if command.is_none() => command = Some(name),
            "--lib" if command.is_some() && !lib => lib = true,
            "--locked" | "--offline" | "--frozen" => {}
            "-q" | "--quiet" if verbosity == 0 => verbosity = -1,
            "-v" | "--verbose" if (0..2).contains(&verbosity) => verbosity += 1,
            "-vv" if verbosity == 0 => verbosity = 2,
            "--color" if matches!(words.next()??, "auto" | "always" | "never") => {}
            "--color=auto" | "--color=always" | "--color=never" => {}
            "--" if command == Some("clippy")
                && words.by_ref().eq([Some("-D"), Some("warnings")]) =>
            {
                break;
            }
            _ => return None,
        }
    }
    let command = command?;
    let cwd = std::env::current_dir().ok()?;
    let home = seed::cargo_home(&cwd, env)?;
    if command == "clippy" {
        let (_, path) = env.iter().find(|(key, _)| key == "PATH")?;
        if env.iter().any(|(key, _)| key == "CARGO_ALIAS_CLIPPY")
            || !resolve::clippy_proxy(cargo, &home, path)?
        {
            return None;
        }
    }
    for (_, table) in seed::cargo_configs(&cwd, &cwd, env, true)? {
        if table.contains_key("include")
            || table.get("alias").is_some_and(|aliases| {
                aliases
                    .as_table()
                    .is_none_or(|names| names.contains_key(command))
            })
        {
            return None;
        }
    }
    Some(())
}

/// The admission class of a build (phase 01 has two).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    /// The target is built: `build` only.
    Warm,
    /// The target is new and won't be seeded: `cold`, then `build`.
    Cold,
    /// Kache on, the target is new, and an eligible donor is idle: `seed`
    /// (released when the seed window closes), then `build`.
    Seeded,
    /// Kache on, the target is new, and no donor exists yet: `cold`, `seed`
    /// (kept for the whole run), then `build`.
    Prewarm,
    /// No target could be resolved (e.g. `cargo install <crate>`): `build`
    /// only, no cold detection.
    PassThrough,
}

impl Class {
    fn name(self) -> &'static str {
        match self {
            Class::Warm => "warm",
            Class::Cold => "cold",
            Class::Seeded => "seeded",
            Class::Prewarm => "prewarm",
            Class::PassThrough => "pass-through",
        }
    }

    /// The pools this class takes, in the global order (`cold` → `seed` →
    /// `build`).
    fn pools(self) -> &'static [Pool] {
        match self {
            Class::Cold => &[Pool::Cold, Pool::Build],
            Class::Seeded => &[Pool::Seed, Pool::Build],
            Class::Prewarm => &[Pool::Cold, Pool::Seed, Pool::Build],
            Class::Warm | Class::PassThrough => &[Pool::Build],
        }
    }
}

/// Classifies a heavy command from its layout.
#[must_use]
pub fn classify(target: Option<&Path>) -> Class {
    match target {
        None => Class::PassThrough,
        Some(t) if layout::built(t) => Class::Warm,
        Some(_) => Class::Cold,
    }
}

fn say(line: impl std::fmt::Display) {
    eprintln!("ferric: {}", escape_controls(&line.to_string()));
}

fn report_ledger_wait(notices: &mut HashSet<String>, error: &std::io::Error) {
    if notices.insert(error.to_string()) {
        say(format_args!("{error}; still waiting"));
    }
}

fn shared_lease(home: &Home, id: &str, target: &Path) -> std::io::Result<File> {
    use std::io::Write as _;
    crate::lease::shared(home, id, || {
        let _ = writeln!(
            std::io::stderr().lock(),
            "ferric: waiting for the lease on {}",
            escape_path(target)
        );
    })
}

/// Replaces or appends `key` in `env`, keeping order.
fn set_env(env: &mut Vec<(OsString, OsString)>, key: &str, value: impl Into<OsString>) {
    let value = value.into();
    if let Some(slot) = env.iter_mut().find(|(k, _)| k == key) {
        slot.1 = value;
    } else {
        env.push((OsString::from(key), value));
    }
}

fn has_env(env: &[(OsString, OsString)], key: &str) -> bool {
    env.iter().any(|(k, v)| k == key && !v.is_empty())
}

/// How [`run_with`] runs a cargo command.
#[derive(Debug, Clone, Copy, Default)]
pub struct RunOptions {
    /// Force the `prewarm` class (phase 04): `cold`, `seed` (kept for the
    /// whole run), then `build`, whatever the target's state, with no seed
    /// budget (the `seed` wait queues like any slot wait, holding `cold`).
    /// The slot records name the command `prewarm <subcommand>`.
    pub force_prewarm: bool,
}

/// What [`run_with`] found, for a caller that runs it in-process.
#[derive(Debug, Clone, Default)]
pub struct RunReport {
    /// The target cargo used, when ferric resolved one.
    pub target: Option<PathBuf>,
    /// The class the build was admitted as.
    pub class: Option<Class>,
    /// The build's exit code (128 + the signal that ended it), or ferric's
    /// own when it couldn't run it; `None` when it was refused before.
    pub code: Option<i32>,
}

/// The shim's main.
pub fn run() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let home = match Home::from_env() {
        Ok(home) => home,
        Err(error) => {
            say(format_args!("{error:#}"));
            return ExitCode::from(exit::INTERNAL);
        }
    };
    let cfg = match Config::load(&home) {
        Ok(cfg) => cfg,
        Err(error) => {
            say(format_args!("{error:#}"));
            return ExitCode::from(exit::INTERNAL);
        }
    };
    run_with(
        args,
        &home,
        &cfg,
        RunOptions::default(),
        &mut RunReport::default(),
    )
}

/// The shim's admission machine and launch, for `args` (cargo's arguments)
/// from this process's directory: the shim's main, and `ferric prewarm`'s
/// in-process run.
pub fn run_with(
    args: Vec<OsString>,
    home: &Home,
    cfg: &Config,
    options: RunOptions,
    report: &mut RunReport,
) -> ExitCode {
    let home = home.clone();
    let cfg = cfg.clone();

    // 1. The recursion guard: the inherited depth, and the number of ferric
    // ancestors, which a hop that strips the environment can't reset.
    let depth_var = std::env::var_os(guard::DEPTH_ENV);
    let chain_var = std::env::var_os(guard::CHAIN_ENV);
    let counted = procinfo::ferric_ancestors();
    let ancestors = match &counted {
        Ok(count) => {
            if count.unknown > 0 {
                say(format_args!(
                    "{} ancestor(s) with an unidentifiable executable count as ferric",
                    count.unknown
                ));
            }
            Some(count.depth())
        }
        Err(error) => {
            say(format_args!("could not count ferric ancestors: {error}"));
            None
        }
    };
    let depth = match guard::check(
        depth_var.as_deref(),
        chain_var.as_deref(),
        ancestors,
        cfg.shim.max_depth,
    ) {
        guard::Decision::Proceed { depth } => depth,
        guard::Decision::Refuse { reason } => {
            eprintln!("{}", escape_controls(&reason));
            events::emit(
                &home,
                "shim.loop",
                serde_json::json!({
                    "depth": depth_var.as_deref().map(OsStr::to_string_lossy),
                    "chain": chain_var.as_deref().map(OsStr::to_string_lossy),
                    "ferric_ancestors": ancestors,
                }),
            );
            return ExitCode::from(exit::REFUSED_LOOP);
        }
    };

    // 2. The real cargo: never ferric, Kache, or anything in a shim dir.
    let me = std::env::current_exe().ok();
    let mut exclude: Vec<&Path> = vec![cfg.kache.bin.as_path()];
    if let Some(me) = me.as_deref() {
        exclude.push(me);
    }
    let path_var = std::env::var_os("PATH");
    let override_var = std::env::var_os(REAL_CARGO_ENV);
    let real = match resolve::real_cargo(
        path_var.as_deref(),
        override_var.as_deref(),
        &home,
        &exclude,
    ) {
        Ok(real) => real,
        Err(resolve::ResolveError::NotFound) => {
            say("no cargo on PATH besides ferric's shim");
            return ExitCode::from(exit::NO_CARGO);
        }
        Err(resolve::ResolveError::IsShim(path)) => {
            say(format_args!(
                "refusing to run: the cargo found ({}) is a shim, ferric or Kache, which would loop",
                path.display()
            ));
            events::emit(
                &home,
                "shim.loop",
                serde_json::json!({ "real_cargo": path.display().to_string() }),
            );
            return ExitCode::from(exit::REFUSED_LOOP);
        }
    };

    // 3. The next hop and its environment.
    let kache_on = cfg.kache.enabled;
    let (program, argv0): (PathBuf, OsString) = if kache_on {
        let shim = home.kache_shim();
        if std::fs::metadata(&shim).is_err() {
            say(format_args!(
                "Kache is on but {} is missing; run `ferric setup`",
                shim.display()
            ));
            return ExitCode::from(exit::EXEC_FAILED);
        }
        if let Err(error) = kacheenv::check_config(&home) {
            say(format_args!("{error:#}"));
            return ExitCode::from(exit::INTERNAL);
        }
        (shim, OsString::from("cargo"))
    } else {
        (real.clone(), real.clone().into_os_string())
    };
    let mut env = kacheenv::build_env(std::env::vars_os().collect(), &home, &cfg, &real, kache_on);
    // The build (and any cargo nested in it) uses this run's home, whichever
    // way it was chosen (`ferric --home` for `ferric prewarm`).
    set_env(
        &mut env,
        crate::home::HOME_ENV,
        home.root().as_os_str().to_owned(),
    );
    set_env(&mut env, guard::DEPTH_ENV, (depth + 1).to_string());
    set_env(
        &mut env,
        guard::CHAIN_ENV,
        guard::chain_push(chain_var.as_deref(), &program),
    );
    if cfg.jobs > 0 && !has_env(&env, "CARGO_BUILD_JOBS") {
        set_env(&mut env, "CARGO_BUILD_JOBS", cfg.jobs.to_string());
    }
    // The metadata probe's environment: the build's, scrubbed, with Kache
    // off and the depth at its maximum (a probe that re-enters ferric is
    // refused at once).
    let mut probe_env =
        kacheenv::build_env(std::env::vars_os().collect(), &home, &cfg, &real, false);
    set_env(
        &mut probe_env,
        guard::DEPTH_ENV,
        cfg.shim.max_depth.to_string(),
    );
    // The build's processes inherit this token, which links an orphan to
    // the build when its original parent was never observed (macOS).
    let token = crate::tree::new_token();
    set_env(&mut env, crate::tree::TOKEN_ENV, token.clone());

    // Children must stay waitable (see `launch::make_children_waitable`)
    // before anything is forked, the holder included.
    let sigchld = match launch::make_children_waitable() {
        Ok(action) => action,
        Err(error) => {
            say(format_args!("cannot make the build waitable: {error}"));
            return ExitCode::from(exit::INTERNAL);
        }
    };

    // 4. The target (phase 02), then admission (phase 01: warm/cold classes;
    // cold → build). Admission fails closed: a heavy command never runs
    // without the locks its class needs. A nested heavy cargo claims its
    // ancestor's slot instead (see `slots`). Every heavy command's target is
    // checked and recorded, nested ones included.
    let mut locks = Locks::default();
    let mut record_after = None;
    let mut recorded = None;
    // Seeding admission (phase 03): with Kache on, the `rustc` donors are
    // matched on, and one seed budget for the whole admission.
    let rustc = (kache_on && heavy(&args).is_some())
        .then(|| {
            std::env::current_dir()
                .ok()
                .and_then(|cwd| seed::compiler(&cwd, &args, &probe_env))
        })
        .flatten();
    let mut seed_state = SeedState {
        check_only: !options.force_prewarm
            && matches!(heavy(&args), Some("check" | "clippy"))
            && matches!(
                slots::check_format(&home.pool_dir(Pool::Build)),
                Ok(Some(_))
            )
            && check_request(&args, &real, &probe_env).is_some(),
        eligible: None,
        budget: seed::Budget::new(&cfg),
        cold: false,
        outcome: None,
        idle: Vec::new(),
        class: None,
        force_prewarm: options.force_prewarm,
    };
    let mut seed_target: Option<(PathBuf, PathBuf)> = None;
    // The workspace that cargo metadata resolved for this build's target
    // (phase 08: only its own `.ferric/flaky.toml` applies).
    let mut resolved_workspace: Option<PathBuf> = None;
    let command = heavy(&args).map(|sub| {
        if options.force_prewarm {
            format!("prewarm {sub}")
        } else {
            sub.to_owned()
        }
    });
    if let Some(command) = command {
        // Phase 06: the free-space floor, unless the command frees space
        // or the floor is turned off.
        let exempt = heavy(&args).is_some_and(|sub| FLOOR_EXEMPT.contains(&sub));
        let overridden = crate::space::overridden();
        if overridden && !exempt {
            say("the free-space floor is off (FERRIC_SPACE_FLOORS=off)");
            events::emit(
                &home,
                "space.override",
                serde_json::json!({ "command": command }),
            );
        }
        let mut floor = (!overridden && !exempt).then(Floor::default);
        // A pass started again by a wait for space resolves the layout
        // afresh. Report the first unverified target even on a retry.
        let mut relayout = false;
        let mut unverified_announced = false;
        let mut check = |report| {
            check_target(
                &home,
                &args,
                &real,
                &probe_env,
                report,
                &mut unverified_announced,
            )
        };
        let mut absent_registrations = HashSet::new();
        let mut ledger_notices = HashSet::new();
        loop {
            let announce = !std::mem::take(&mut relayout);
            let checked_target = match check(announce) {
                Ok(found) => found,
                Err(code) => return code,
            };
            resolved_workspace = checked_target
                .as_ref()
                .map(|(layout, _)| layout.workspace.clone());
            // Phase 05: what a pruner would change, as admission begins. A
            // prune that happens while this build waits shows up as a new
            // generation, or as another directory at `T`.
            let before_prune = if let Some((layout, checked)) = &checked_target {
                let (generation, absent) = target::admission_record(&home, &checked.id);
                if (checked.registration_absent || absent)
                    && !remember_absent_registration(&mut absent_registrations, &checked.id)
                {
                    return refuse_target(&home, layout, &target::Refusal::AdmissionLimit);
                }
                Some((generation, target::ids(&layout.target)))
            } else {
                None
            };
            // The directory that says whether this build is new, and so its
            // class: cargo's build directory when one is configured apart
            // (`.rustc_info.json` and the fingerprints live there, Kache on
            // or off); else, with Kache on, `T/check` for a check Kache sends
            // to its own lane (Kache's rule; it has no lane with a build
            // directory); else the target.
            let cwd = std::env::current_dir().ok();
            let classification_dir = |layout: &layout::TargetLayout| {
                if let Some(build_dir) = &layout.build_dir {
                    build_dir.path.clone()
                } else if kache_on
                    && cwd.as_deref().is_some_and(|cwd| {
                        seed::check_lane(cwd, &args, &probe_env, &layout.workspace)
                    })
                {
                    layout.target.join("check")
                } else {
                    layout.target.clone()
                }
            };
            let class_dir = checked_target
                .as_ref()
                .map(|(layout, _)| classification_dir(layout));
            let target = class_dir.as_deref();
            // Seeding applies, with Kache on, to a new target in Kache's
            // build lane (ferric doesn't seed the check or rust-analyzer
            // lanes, nor a target whose build directory is elsewhere),
            // unless the invocation disables Kache's seeding or the seed
            // couldn't help it (another profile or target triple).
            seed_state.eligible = None;
            seed_target = None;
            if let (true, Some((layout, checked)), Some(dir)) =
                (kache_on, &checked_target, class_dir.as_deref())
                && layout.verified
                && dir == layout.target
                && seed::lane(&layout.target) == "build"
                && !layout::built(&layout.target)
            {
                seed_target = Some((layout.target.clone(), layout.raw.clone()));
                if seed::unsupported_invocation(&args) {
                    seed_state.outcome = Some(seed::Outcome::UnsupportedInvocation);
                } else if let Some(why) = cwd
                    .as_deref()
                    .and_then(|cwd| seed::unseedable(cwd, &args, &probe_env))
                {
                    seed_state.outcome = Some(why);
                } else if let Err(why) = seed::seedable(&layout.workspace) {
                    // Kache seeds the registry and git packages the
                    // workspace's lockfile lists: with no lockfile (a fresh
                    // worktree of a repo that doesn't commit it), or one
                    // listing none, there is nothing to seed.
                    seed_state.outcome = Some(why);
                } else if let (Some(repo), Some(rustc)) = (&checked.repo, &rustc) {
                    seed_state.eligible = Some(Eligible {
                        target: layout.target.clone(),
                        repo: repo.clone(),
                        rustc: rustc.clone(),
                    });
                }
            }
            // The floor reads each volume the build writes to that ferric
            // knows: the target's, and a cargo build directory's when it is
            // configured apart (for a pass-through build, the output paths
            // that can be told without metadata); with Kache on, its store's
            // too. The lowest free space counts.
            if let Some(floor) = &mut floor {
                (floor.paths, floor.output_unknown) = checked_target.as_ref().map_or_else(
                    || {
                        cwd.as_deref().map_or_else(
                            || (Vec::new(), true),
                            |cwd| {
                                let (paths, known) =
                                    layout::passthrough_outputs(cwd, &args, &|key| {
                                        std::env::var_os(key)
                                    });
                                (paths, !known)
                            },
                        )
                    },
                    |(layout, _)| {
                        let mut paths = vec![layout.target.clone()];
                        if let Some(build_dir) = &layout.build_dir
                            && build_dir.path != layout.target
                        {
                            paths.push(build_dir.path.clone());
                        }
                        (paths, false)
                    },
                );
                if floor.output_unknown && !std::mem::replace(&mut floor.output_said, true) {
                    say(
                        "can't tell where this pass-through build writes (no --target-dir or CARGO_TARGET_DIR); the free-space floor can't check its volume",
                    );
                    events::emit(
                        &home,
                        "space.unknown",
                        serde_json::json!({ "reason": "output", "command": command }),
                    );
                }
                if kache_on {
                    floor.paths.push(home.kache_store());
                }
            }
            match nest_or_admit(
                &home,
                &cfg,
                target,
                floor.as_mut(),
                &command,
                &mut seed_state,
                &mut ledger_notices,
            ) {
                Ok(held) => locks = held,
                // A wait for space resolves the layout again, holding
                // nothing (cargo's config may now name other paths).
                Err(Refusal::Relayout) => {
                    relayout = true;
                    continue;
                }
                Err(Refusal::Breadth(cap)) => {
                    say(format_args!(
                        "refusing to run: {cap} nested builds already run under this build's slot ([shim] max_nested)"
                    ));
                    events::emit(
                        &home,
                        "shim.nested_cap",
                        serde_json::json!({ "cap": cap, "command": command }),
                    );
                    return ExitCode::from(exit::REFUSED_LOOP);
                }
                Err(Refusal::Internal(error)) => {
                    say(format_args!("admission failed: {error:#}"));
                    return ExitCode::from(exit::INTERNAL);
                }
                Err(Refusal::SeedTimeout | Refusal::Reclassify) => {
                    say("admission failed: a seed wait ended outside seeding admission");
                    return ExitCode::from(exit::INTERNAL);
                }
                Err(Refusal::Space { free, path, cold }) => {
                    say(format_args!(
                        "refusing to build: {} GiB free at {} is below the refuse floor ({}); ask the machine's owner to free space",
                        gib_text(free),
                        path.display(),
                        floor_text(&cfg, cfg.floors.refuse_gib, cold)
                    ));
                    return ExitCode::from(exit::REFUSED_SPACE);
                }
                Err(Refusal::SpaceTimeout {
                    waited,
                    free,
                    path,
                    cold,
                }) => {
                    say(format_args!(
                        "refusing to build: waited {} for disk space ([floors] wait_max_s), and {} GiB free at {} is still below the hard floor ({}); ask the machine's owner to free space",
                        duration_text(waited),
                        gib_text(free),
                        path.display(),
                        floor_text(&cfg, cfg.floors.hard_gib, cold)
                    ));
                    return ExitCode::from(exit::REFUSED_SPACE);
                }
            }
            // Take the shared lease last. Then revalidate: a
            // target pruned since admission began is now new and cold, so
            // release everything and admit it again from the start.
            if let (Some((layout, checked)), Some((generation, ids))) =
                (&checked_target, before_prune)
            {
                let lease = match shared_lease(&home, &checked.id, &layout.target) {
                    Ok(lease) => lease,
                    Err(error) if error.kind() == std::io::ErrorKind::TimedOut => {
                        drop(std::mem::take(&mut locks));
                        say(format_args!(
                            "{} ({}); admitting it again",
                            error,
                            layout.target.display()
                        ));
                        events::emit(
                            &home,
                            "lease.wait_timeout",
                            serde_json::json!({ "target": layout.target.display().to_string() }),
                        );
                        continue;
                    }
                    Err(error) => {
                        drop(std::mem::take(&mut locks));
                        say(format_args!(
                            "admission failed: the lease of {}: {error}",
                            layout.target.display()
                        ));
                        return ExitCode::from(exit::INTERNAL);
                    }
                };
                crate::fault::pause("lease.acquired");
                let (now, absent) = target::admission_record(&home, &checked.id);
                if absent && !remember_absent_registration(&mut absent_registrations, &checked.id) {
                    return refuse_target(&home, layout, &target::Refusal::AdmissionLimit);
                }
                if now != generation || target::ids(&layout.target) != ids {
                    drop(lease);
                    drop(std::mem::take(&mut locks));
                    say(format_args!(
                        "{} changed while ferric waited; checking it again",
                        layout.target.display()
                    ));
                    events::emit(
                        &home,
                        "lease.restart",
                        serde_json::json!({ "target": layout.target.display().to_string() }),
                    );
                    continue;
                }
                locks.lease_files.push(lease);
            }
            // Admission can wait: resolve and check again, holding the
            // slots and any target lease. Restart on a changed layout.
            let again = match check(false) {
                Ok(found) => found,
                Err(code) => {
                    drop(std::mem::take(&mut locks));
                    return code;
                }
            };
            if let Some((layout, checked)) = &again
                && checked.registration_absent
                && !remember_absent_registration(&mut absent_registrations, &checked.id)
            {
                return refuse_target(&home, layout, &target::Refusal::AdmissionLimit);
            }
            let same = match (&checked_target, &again) {
                (Some((first, before)), Some((second, after))) => {
                    first == second
                        && before.build_ids == after.build_ids
                        && class_dir.as_ref() == Some(&classification_dir(second))
                }
                (None, None) => true,
                _ => false,
            };
            if !same {
                drop(std::mem::take(&mut locks));
                continue;
            }
            // Phase 06: again, holding every lock now (all of them taken,
            // any `seed` wait included). Below the hard floor, release
            // everything and admit again from the start, where the build
            // waits holding nothing. A nested build was checked just before
            // its claim, and isn't started again (it would nest again).
            if let Some(floor) = &mut floor
                && !locks.nested
                && !floor.paths.is_empty()
            {
                crate::fault::pause("space.before-recheck");
                match crate::space::lowest_free(&floor.paths) {
                    Ok((free, path)) => {
                        let level =
                            crate::space::decide(free, &cfg.floors, space_cold(seed_state.class));
                        // A build whose nesting is unknown restarts only to
                        // be refused, never to wait.
                        let restart = match level {
                            crate::space::Level::Refuse => true,
                            crate::space::Level::Wait => !locks.nesting_unknown,
                            _ => false,
                        };
                        if restart {
                            drop(std::mem::take(&mut locks));
                            events::emit(
                                &home,
                                "space.recheck",
                                serde_json::json!({ "free": free, "path": path.display().to_string(), "level": level }),
                            );
                            continue;
                        }
                    }
                    Err(error) => space_unknown(&home, floor, &error),
                }
            }
            if seed_state.check_only && check_request(&args, &real, &env).is_none() {
                drop(std::mem::take(&mut locks));
                seed_state.check_only = false;
                continue;
            }
            if let Some((layout, checked)) = &checked_target {
                let build = layout.build_dir.as_ref().map(|dir| dir.path.as_path());
                match crate::lease::claim_outputs(&home, &checked.id, &layout.target, build) {
                    Ok(claim) => locks.lease_files.push(claim),
                    Err(error) => {
                        let why = format!("output claims: {error}");
                        let refusal = match build {
                            Some(path) => target::Refusal::BuildDir {
                                path: path.to_owned(),
                                why,
                            },
                            None => target::Refusal::Inspection(why),
                        };
                        return refuse_target(&home, layout, &refusal);
                    }
                }
                match target::check_build_dir(&home, layout, &checked.id) {
                    Err(refusal) => return refuse_target(&home, layout, &refusal),
                    Ok(ids) if ids != checked.build_ids => {
                        drop(std::mem::take(&mut locks));
                        continue;
                    }
                    Ok(_) => {}
                }
                report.target = Some(layout.target.clone());
                if layout.verified
                    && let Some(old) = &checked.taken_over
                {
                    say(format_args!(
                        "taking over target {}: its registered worktree {} is gone or no longer owns it",
                        layout.target.display(),
                        old.display()
                    ));
                    events::emit(
                        &home,
                        "target.takeover",
                        serde_json::json!({ "target": layout.target.display().to_string(), "from": old.display().to_string() }),
                    );
                }
                // The compiler identity is recorded after the build: only a
                // build that ran may change it.
                let mode = if absent_registrations.contains(&checked.id) {
                    target::RecordMode::CreateOnly
                } else {
                    target::RecordMode::AllowUpdate
                };
                match target::record(
                    &home,
                    layout,
                    checked,
                    &command,
                    kache_on,
                    target::Rustc::Keep,
                    mode,
                ) {
                    Ok(target::Record::Written(mode)) => {
                        recorded = Some((layout.clone(), checked.clone(), command.clone(), mode));
                    }
                    Ok(target::Record::Deferred(mode)) => {
                        record_after =
                            Some((layout.clone(), checked.clone(), command.clone(), mode));
                    }
                    Ok(target::Record::Kept) => {}
                    Err(error) => {
                        drop(std::mem::take(&mut locks));
                        let space = target::full_disk_path(&error)
                            .map(|path| match crate::space::free_bytes(path) {
                                Ok(bytes) => format!(" ({} GiB free)", gib_text(bytes)),
                                Err(_) => " (free space unknown)".to_owned(),
                            })
                            .unwrap_or_default();
                        say(format_args!(
                            "refusing to build into {}: {error}{space}",
                            layout.target.display()
                        ));
                        events::emit(
                            &home,
                            "target.refused",
                            serde_json::json!({ "reason": "record", "target": layout.target.display().to_string() }),
                        );
                        return ExitCode::from(exit::REFUSED_TARGET);
                    }
                }
            }
            break;
        }
    }

    // Kache's shared daemon may be started by a build but serves every
    // build: a verified instance never gets this build's cancels. Only with
    // Kache on, and only the binary from the config file.
    let daemon = if kache_on {
        let exes: Vec<(u64, u64)> = [
            cfg.kache.file_bin.clone(),
            cfg.kache.file_bin.with_file_name("kache-engine"),
        ]
        .iter()
        .filter_map(|path| std::fs::metadata(path).ok())
        .map(|m| {
            (
                std::os::unix::fs::MetadataExt::dev(&m),
                std::os::unix::fs::MetadataExt::ino(&m),
            )
        })
        .collect();
        (!exes.is_empty()).then(|| crate::tree::DaemonSpec {
            state_file: home.kache_runtime().join("daemon.state.json"),
            exes,
        })
    } else {
        None
    };

    // 5. Launch through the holder, which keeps the locks.
    // The seed window: a seeded build's holder releases `seed` when Kache
    // logs the seed (or 6 s after cargo starts writing the target, or at the
    // cap); a pre-warm keeps it for its whole run.
    let log_offset = seed::log_offset(&home);
    let window = locks
        .seed_window
        .zip(seed_target.clone())
        .map(|(index, (target, raw))| holder::SeedWindow {
            index,
            log: home.kache_log(),
            offset: log_offset,
            target,
            raw,
            cap_ms: cfg.seed.window_cap_s.saturating_mul(1000),
        });
    report.class = seed_state.class;
    // Phase 08: what the launch captures, and the flaky list for `cargo
    // test` (ferric's own, then the workspace's). An invalid list is
    // ignored, with a warning: it never allows a rerun.
    let cwd_now = std::env::current_dir().ok();
    let flake_list = subcommand(&args)
        .is_some_and(|s| s == "test" || s == "t")
        .then(|| {
            // The lists that may apply, to decide what to capture: the
            // resolved workspace's, and every directory with a `Cargo.toml`
            // from cargo's own directory up (a package that a parent
            // workspace excludes is its own workspace). Capturing too much
            // is harmless: a rerun is allowed only by the list of the
            // workspace that cargo metadata names then.
            let mut candidates: Vec<PathBuf> = resolved_workspace.iter().cloned().collect();
            if let Some(cwd) = cwd_now.as_deref() {
                let invocation = layout::invocation_dir(cwd, &args);
                candidates.extend(
                    invocation
                        .ancestors()
                        .filter(|dir| dir.join("Cargo.toml").is_file())
                        .map(Path::to_path_buf),
                );
            }
            match crate::flaky::load_any(&home.flaky_list(), &candidates) {
                Ok(list) => Some(list),
                Err(error) => {
                    say(format_args!("the flaky-test list is ignored: {error:#}"));
                    None
                }
            }
        })
        .flatten();
    let phase8 = crate::flakerun::Plan::new(&args, heavy(&args).is_some(), kache_on, flake_list);
    for (key, value) in crate::flakerun::tty_env(&phase8, &|key| has_env(&env, key)) {
        set_env(&mut env, key, value);
    }
    let metadata = || {
        let cwd = cwd_now.as_deref().ok_or("no current directory")?;
        layout::workspace_metadata(cwd, &args, &|key| std::env::var_os(key), &real, &probe_env)
    };
    let nested = locks.nested;
    let nesting_unknown = locks.nesting_unknown;
    let code = launch_and_wait(
        &home,
        daemon,
        sigchld,
        &token,
        &program,
        &argv0,
        &args,
        &env,
        locks,
        window,
        &cfg.watchdog,
        &phase8,
        &metadata,
    );
    // A target cargo created during the build: mark and register it now.
    // Seeding's outcome: for a seeded build, read from Kache's log.
    if let Some((target, raw)) = &seed_target {
        let outcome = match seed_state.class {
            Some(Class::Seeded) => Some(
                seed::seeded_in_log(&home.kache_log(), log_offset, &[target, raw]).map_or_else(
                    || seed::Outcome::Lost {
                        donors: seed_state.idle.clone(),
                    },
                    |(units, donor)| seed::Outcome::Seeded { units, donor },
                ),
            ),
            // Built by another cargo during admission: it wasn't seeded,
            // nor could it be, so there's no seeding outcome.
            Some(Class::Warm) => None,
            _ => seed_state.outcome.clone(),
        };
        if let Some(outcome) = outcome {
            seed::report(&home, target, &outcome, seed_state.budget.spent_ms());
        }
    }
    // The compiler identity, now that the build ran: a target cargo created
    // during it is recorded whole; one recorded before it gets its identity
    // updated, unless that stays as it was.
    let identity = record_rustc(kache_on, &args, &code, rustc.as_ref());
    let after = record_after.or(recorded.filter(|_| !matches!(identity, target::Rustc::Keep)));
    if after.is_some() {
        crate::fault::pause("target.record-before-post-build");
    }
    // The holder has let the lease go with the slots: a pruner may hold it
    // now, between its registry writes. Take it shared again for this one.
    if let Some((layout, checked, command, mode)) = after
        && let Err(error) = shared_lease(&home, &checked.id, &layout.target).and_then(|_lease| {
            let _claim = crate::lease::claim_outputs(&home, &checked.id, &layout.target, None)?;
            target::record(&home, &layout, &checked, &command, kache_on, identity, mode)
        })
    {
        say(format_args!(
            "could not record target {}: {error}",
            layout.target.display()
        ));
        events::emit(
            &home,
            "target.record_failed",
            serde_json::json!({ "target": layout.target.display().to_string(), "error": error.to_string() }),
        );
    }
    // The incremental sweep, in the background (detached, nice
    // 10, at most once an hour, one at a time machine-wide), over every
    // target ferric knows, not only this one.
    // Not after a build that a signal stopped (Ctrl-C, a kill): the person
    // or tool that stopped it doesn't expect new work.
    let stopped = signals::cancel_pending()
        || BUILD_CANCELLED.load(std::sync::atomic::Ordering::Acquire)
        || matches!(code, Ok(Exit::Signal(_)))
        || matches!(code, Ok(Exit::Code(c)) if c > 128);
    if heavy(&args).is_some()
        && !nested
        && !nesting_unknown
        && !stopped
        && let Some(me) = own_exe()
    {
        crate::sweep::maybe_start(&home, &cfg, &me);
    }
    report.code = Some(match &code {
        Ok(Exit::Code(code)) => *code,
        Ok(Exit::Signal(sig)) => 128 + sig,
        Err((code, _)) => i32::from(*code),
    });
    match code {
        Ok(Exit::Code(code)) => ExitCode::from(u8::try_from(code & 0xff).unwrap_or(1)),
        Ok(Exit::Signal(sig)) => signals::reraise(sig),
        Err((code, error)) => {
            say(format_args!(
                "could not run {}: {error:#}",
                program.display()
            ));
            ExitCode::from(code)
        }
    }
}

/// The executable to start the holder from. Linux: `/proc/self/exe`, which
/// still runs this binary after an upgrade replaced or unlinked its file
/// (`current_exe` then reads `<path> (deleted)`, which can't be spawned).
/// Elsewhere: `current_exe`.
fn own_exe() -> Option<PathBuf> {
    if cfg!(target_os = "linux") {
        Some(PathBuf::from("/proc/self/exe"))
    } else {
        std::env::current_exe().ok()
    }
}

/// The locks a launch holds: files the holder keeps, each with the pool it
/// belongs to (its record gets the build's child and holder).
#[derive(Debug, Default)]
struct Locks {
    files: Vec<(File, PathBuf)>,
    /// The shared target lease followed by this invocation's output claim.
    lease_files: Vec<File>,
    /// The index of the `seed` slot among `files`, for a seeded build (its
    /// holder runs the seed window).
    seed_window: Option<usize>,
    /// Under an ancestor's slot (a nested build): the free-space floor
    /// refuses it below the refuse floor, but never makes it wait (a wait
    /// would hold that slot), and it isn't checked again before launch.
    nested: bool,
    /// Whether this build nests couldn't be told: it never waits for space
    /// (it may be under an ancestor that holds a slot), as it never waits
    /// for a slot.
    nesting_unknown: bool,
    /// Declared last, so that it drops last: a release event is written
    /// after the slots and the lease are given back.
    release_events: ReleaseEvents,
}

#[derive(Debug)]
struct SlotAcquisition {
    pool: Pool,
    slot: usize,
    command: String,
    class: &'static str,
    since: std::time::Instant,
}

#[derive(Debug, Default)]
struct ReleaseEvents {
    home: Option<Home>,
    items: Vec<Option<SlotAcquisition>>,
    /// Set when the slot holder did not end cleanly: no release is reported.
    unclean: std::rc::Rc<std::cell::Cell<bool>>,
}

impl Drop for ReleaseEvents {
    fn drop(&mut self) {
        if self.unclean.get() {
            return;
        }
        if let Some(home) = &self.home {
            // One time for every release of this launch: a write for one
            // slot doesn't add to the hold time of the next.
            let released = std::time::Instant::now();
            // One wait bound for all the events of the launch.
            let deadline = released + std::time::Duration::from_millis(250);
            for acquired in self.items.iter_mut().filter_map(Option::take) {
                emit_slot_released(home, acquired, released, deadline);
            }
        }
    }
}

fn emit_slot_released(
    home: &Home,
    acquired: SlotAcquisition,
    released: std::time::Instant,
    deadline: std::time::Instant,
) {
    events::emit_within(
        home,
        "slot.released",
        serde_json::json!({
            "pool": acquired.pool.name(),
            "slot": acquired.slot,
            "command": acquired.command,
            "class": acquired.class,
            "held_ms": u64::try_from(released.duration_since(acquired.since).as_millis())
                .unwrap_or(u64::MAX),
        }),
        deadline.saturating_duration_since(std::time::Instant::now()),
    );
}

/// Why a heavy command can't be admitted.
enum Refusal {
    /// The nested-build cap of the ancestor's slot is reached.
    Breadth(usize),
    /// Anything else (fails closed).
    Internal(anyhow::Error),
    /// A `seed` wait spent the admission's seed budget (internal: the
    /// admission falls back to `cold`).
    SeedTimeout,
    /// The target stopped being new during a `seed` wait (internal: the
    /// admission chooses its class again).
    Reclassify,
    /// Free space is below the refuse floor (phase 06): `free` bytes at
    /// `path`, for a build that takes the cold reserve (`cold`) or not.
    Space {
        free: u64,
        path: PathBuf,
        cold: bool,
    },
    /// The build waited `[floors] wait_max_s` for space, and there still
    /// is too little (phase 06): exit 88.
    SpaceTimeout {
        waited: std::time::Duration,
        free: u64,
        path: PathBuf,
        cold: bool,
    },
    /// A wait for space goes back to resolve the layout afresh, holding
    /// nothing (internal: the admission starts its pass again).
    Relayout,
}

impl From<std::io::Error> for Refusal {
    fn from(error: std::io::Error) -> Self {
        Refusal::Internal(error.into())
    }
}

/// Phase 06: the free-space floor of one admission, across its passes.
#[derive(Debug, Default)]
struct Floor {
    /// The paths whose volumes the build writes to, resolved on each pass:
    /// the lowest free space counts.
    paths: Vec<PathBuf>,
    /// How long the current wait for space has slept, over its passes
    /// (a re-layout, a reclassification). `[floors] wait_max_s` bounds it.
    /// Only time spent waiting for space counts (not slot, donor or lease
    /// waits), and it starts again once the build is admitted.
    waited: std::time::Duration,
    /// When the wait was last reported on stderr.
    said: Option<std::time::Instant>,
    /// The waiter record in the `space` pool while the build waits (kept
    /// across the passes of one wait).
    waiter: Option<Option<slots::Waiter>>,
    /// Whether an unreadable free space was reported on stderr (once; an
    /// event for each reading).
    unknown_said: bool,
    /// Whether this pass-through build's output path can't be told (no
    /// `--target-dir` or `CARGO_TARGET_DIR`; other known paths, a `cargo
    /// install --root` or the Kache store, are still read), and whether that
    /// was reported.
    output_unknown: bool,
    output_said: bool,
}

impl Floor {
    /// A wait for space ended: the build goes on, or is refused.
    fn end_wait(&mut self) {
        self.waiter = None;
        self.waited = std::time::Duration::ZERO;
    }
}

/// Whether a build may wait for space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpaceWaits {
    Yes,
    /// It can't tell whether it nests: it may be under an ancestor that
    /// holds a slot.
    NestingUnknown,
    /// It runs under its ancestor's slot.
    Nested,
}

/// How many checks a wait for space makes before it resolves the layout
/// again (about once a minute).
const RELAYOUT_POLLS: u32 = 6;

/// Reports a free space that can't be read (event `space.unknown`, and a
/// line on stderr once): the build goes on.
fn space_unknown(home: &Home, floor: &mut Floor, error: &std::io::Error) {
    let first = floor
        .paths
        .first()
        .map(|p| p.display().to_string())
        .unwrap_or_default();
    if !std::mem::replace(&mut floor.unknown_said, true) {
        say(format_args!(
            "can't read the free space at {first} ({error}); going on"
        ));
    }
    events::emit(
        home,
        "space.unknown",
        serde_json::json!({ "path": first, "error": error.to_string() }),
    );
}

/// `gib` GiB, plus the cold reserve for a cold build, as text.
fn floor_text(cfg: &Config, gib: u64, cold: bool) -> String {
    if cold {
        format!(
            "{gib} GiB, plus {} GiB for a cold build",
            cfg.floors.cold_reserve_gib
        )
    } else {
        format!("{gib} GiB")
    }
}

fn duration_text(duration: std::time::Duration) -> String {
    let seconds = duration.as_secs();
    if seconds < 120 {
        format!("{seconds} s")
    } else {
        format!("{} min", seconds / 60)
    }
}

/// Whether `class` takes the cold reserve off the free space.
fn space_cold(class: Option<Class>) -> bool {
    matches!(class, Some(Class::Cold | Class::Seeded | Class::Prewarm))
}

/// How often a build waiting for space checks again (10 s).
fn space_poll() -> std::time::Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var_os("FERRIC_TEST_SPACE_POLL_MS")
        .and_then(|v| v.to_str().and_then(|v| v.parse::<u64>().ok()))
    {
        return std::time::Duration::from_millis(ms);
    }
    std::time::Duration::from_secs(10)
}

fn gib_text(bytes: u64) -> String {
    format!("{:.1}", bytes as f64 / f64::from(1u32 << 30))
}

/// Phase 06: the free-space floor for a build of `class` writing at
/// `floor.paths`, with no lock held. `Refuse`: event `space.refused` and the
/// refusal (exit 88). `Wait`: a waiter record in the `space` pool (so
/// `ferric slots` shows it), a check every 10 s, and a line on stderr once a
/// minute; a fall to `Refuse` refuses; after `[floors] wait_max_s` in all,
/// event `space.wait_timeout` and a refusal (exit 88); about once a minute,
/// [`Refusal::Relayout`], so the layout is resolved again. A build that may
/// not wait goes on with a warning. `Warn`: one line and event `space.low`.
/// A free space that can't be read is reported and admitted: the floor
/// guards against a full disk, and must not stop every build on a read
/// error.
fn space_gate(
    home: &Home,
    cfg: &Config,
    floor: &mut Floor,
    class: Class,
    command: &str,
    waits: SpaceWaits,
    built_meanwhile: &dyn Fn() -> bool,
) -> Result<(), Refusal> {
    let cold = space_cold(Some(class));
    let mut polls = 0;
    loop {
        // Nothing ferric can measure (a pass-through build whose output
        // path can't be told, Kache off): reported once, admitted.
        if floor.paths.is_empty() {
            floor.end_wait();
            return Ok(());
        }
        let (free, path) = match crate::space::lowest_free(&floor.paths) {
            Ok(found) => found,
            Err(error) => {
                floor.end_wait();
                space_unknown(home, floor, &error);
                return Ok(());
            }
        };
        let path = path.as_path();
        let level = crate::space::decide(free, &cfg.floors, cold);
        crate::fault::trace(&format!("space.{}", level.name()));
        if level != crate::space::Level::Wait || waits != SpaceWaits::Yes {
            floor.end_wait();
        }
        match level {
            crate::space::Level::Admit => return Ok(()),
            crate::space::Level::Warn => {
                say(format_args!(
                    "low on disk space: {} GiB free at {} (soft floor {} GiB)",
                    gib_text(free),
                    path.display(),
                    cfg.floors.soft_gib
                ));
                events::emit(
                    home,
                    "space.low",
                    serde_json::json!({ "free": free, "path": path.display().to_string(), "cold": cold }),
                );
                return Ok(());
            }
            crate::space::Level::Refuse => {
                events::emit(
                    home,
                    "space.refused",
                    serde_json::json!({ "free": free, "path": path.display().to_string(), "cold": cold }),
                );
                return Err(Refusal::Space {
                    free,
                    path: path.to_path_buf(),
                    cold,
                });
            }
            // It may run, or runs, under an ancestor that holds a slot:
            // never wait.
            crate::space::Level::Wait if waits != SpaceWaits::Yes => {
                let why = if waits == SpaceWaits::Nested {
                    "this build runs under its ancestor's slot"
                } else {
                    "this build may nest under a held slot"
                };
                say(format_args!(
                    "low on disk space: {} GiB free at {} (hard floor {} GiB); not waiting, as {why}",
                    gib_text(free),
                    path.display(),
                    cfg.floors.hard_gib
                ));
                let mut event = serde_json::json!({ "free": free, "path": path.display().to_string(), "cold": cold });
                event[if waits == SpaceWaits::Nested {
                    "nested"
                } else {
                    "nesting_unknown"
                }] = serde_json::Value::Bool(true);
                events::emit(home, "space.low", event);
                return Ok(());
            }
            crate::space::Level::Wait => {
                let limit = (cfg.floors.wait_max_s > 0)
                    .then(|| std::time::Duration::from_secs(cfg.floors.wait_max_s));
                if let Some(limit) = limit
                    && floor.waited >= limit
                {
                    let waited = floor.waited;
                    floor.end_wait();
                    events::emit(
                        home,
                        "space.wait_timeout",
                        serde_json::json!({ "free": free, "path": path.display().to_string(), "cold": cold, "waited_s": waited.as_secs() }),
                    );
                    return Err(Refusal::SpaceTimeout {
                        waited,
                        free,
                        path: path.to_path_buf(),
                        cold,
                    });
                }
                if floor.waiter.is_none() {
                    let pool = home.slots_dir().join("space");
                    // A home set up before phase 06 has no `space` pool:
                    // make it here, through its parent's descriptor (shared
                    // state).
                    let _ = home
                        .slots_dir()
                        .canonicalize()
                        .and_then(|slots| crate::fsat::Dir::open(&slots))
                        .and_then(|slots| slots.make_pool_child(std::ffi::OsStr::new("space")));
                    floor.waiter = Some(
                        slots::wait_record(&pool, &slots::Entry::current("space", command)).ok(),
                    );
                    events::emit(
                        home,
                        "space.wait",
                        serde_json::json!({ "free": free, "path": path.display().to_string(), "cold": cold }),
                    );
                }
                if floor
                    .said
                    .is_none_or(|at| at.elapsed() >= std::time::Duration::from_secs(60))
                {
                    say(format_args!(
                        "waiting for disk space: {} GiB free at {} (hard floor {}); holding no slot",
                        gib_text(free),
                        path.display(),
                        floor_text(cfg, cfg.floors.hard_gib, cold)
                    ));
                    floor.said = Some(std::time::Instant::now());
                }
                // Never past the limit: the last sleep is what is left.
                let nap = limit.map_or_else(space_poll, |limit| {
                    space_poll().min(limit.saturating_sub(floor.waited))
                });
                let slept = std::time::Instant::now();
                std::thread::sleep(nap);
                floor.waited += slept.elapsed();
                if built_meanwhile() {
                    events::emit(
                        home,
                        "space.reclassify",
                        serde_json::json!({ "path": path.display().to_string() }),
                    );
                    return Err(Refusal::Reclassify);
                }
                polls += 1;
                if polls >= RELAYOUT_POLLS {
                    crate::fault::trace("space.relayout");
                    return Err(Refusal::Relayout);
                }
            }
        }
    }
}

/// Nested under an ancestor's slot: claim it. Otherwise: admission.
///
/// Nesting is decided in one ledger section on the `build` pool: a record
/// naming an ancestor (verified) means this build claims that slot. If no
/// record names one, admission takes the class's pools in the global order
/// (`cold`, then `build`), each attempt one ledger section that may still
/// nest. A record that can't be classified ("unknown") lets this build take
/// a free slot, but never wait: it could be waiting on its own ancestor's.
fn nest_or_admit(
    home: &Home,
    cfg: &Config,
    target: Option<&Path>,
    mut floor: Option<&mut Floor>,
    command: &str,
    seed: &mut SeedState,
    ledger_notices: &mut HashSet<String>,
) -> Result<Locks, Refusal> {
    let mut ancestry = slots::Ancestry::current().map_err(|e| {
        Refusal::Internal(anyhow::Error::from(e).context("list this build's ancestors"))
    })?;
    ancestry.check_only = seed.check_only;
    let cap = usize::try_from(cfg.shim.max_nested).unwrap_or(1);
    let build = home.pool_dir(Pool::Build);
    let entry = slots::Entry::current(Pool::Build.name(), command);
    crate::fault::pause("nest.before-decide");
    // A ledger held past its bound (a stopped or stalled section) is waited
    // out like a busy slot, never an exit: every build on the machine would
    // otherwise fail at once.
    let mut retry = UnknownRetry::default();
    let decided = loop {
        match slots::admit(&build, &entry, Some((&ancestry, cap)), false) {
            // A record that couldn't be classified (most often a holder
            // whose identity read failed): the section is over and its
            // ledger released, so back off and decide again, reading the
            // record and verifying its holder afresh.
            Ok(slots::Admit::None { unknown: Some(_) }) if retry.left() => retry.wait(),
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                report_ledger_wait(ledger_notices, &error);
                std::thread::sleep(std::time::Duration::from_millis(200));
            }
            decided => {
                break decided.map_err(|e| {
                    Refusal::Internal(anyhow::Error::from(e).context("decide nesting"))
                })?;
            }
        }
    };
    let unknown = match decided {
        slots::Admit::Nested(claim) => {
            // Phase 06: below the refuse floor a nested build is refused
            // (that holds nothing: the claim is dropped); it never waits,
            // as a wait would hold its ancestor's slot.
            if let Some(floor) = floor.as_deref_mut() {
                space_gate(
                    home,
                    cfg,
                    floor,
                    Class::Warm,
                    command,
                    SpaceWaits::Nested,
                    &|| false,
                )?;
            }
            events::emit(
                home,
                "slot.nested",
                serde_json::json!({ "slot": claim.slot, "command": command }),
            );
            // Under a parent's slot: never seeded by this admission.
            seed.eligible = None;
            return Ok(Locks {
                files: vec![(claim.file, build)],
                release_events: ReleaseEvents {
                    home: None,
                    items: vec![None],
                    unclean: std::rc::Rc::default(),
                },
                seed_window: None,
                lease_files: Vec::new(),
                nested: true,
                nesting_unknown: false,
            });
        }
        slots::Admit::Breadth(cap) => return Err(Refusal::Breadth(cap)),
        slots::Admit::None { unknown } => unknown,
        slots::Admit::Owned(_) => {
            return Err(Refusal::Internal(anyhow::anyhow!(
                "a nesting decision took a slot"
            )));
        }
    };
    admit_classes(
        home,
        cfg,
        target,
        floor,
        command,
        &ancestry,
        cap,
        unknown,
        seed,
        ledger_notices,
    )
}

/// Retries of an admission section that couldn't classify a held record:
/// an identity read can fail transiently (a busy process table), and
/// failing closed on the first would refuse a build that nests or could
/// wait. About 1 s in all, each wait taken outside the ledger.
#[derive(Debug, Default)]
struct UnknownRetry {
    tried: usize,
}

impl UnknownRetry {
    const WAITS_MS: [u64; 3] = [100, 300, 600];

    /// Whether another attempt is allowed.
    fn left(&self) -> bool {
        self.tried < Self::WAITS_MS.len()
    }

    /// Waits before the next attempt (call only while [`Self::left`]).
    fn wait(&mut self) {
        let wait = Self::WAITS_MS.get(self.tried).copied().unwrap_or(0);
        self.tried += 1;
        crate::fault::trace("admit.unknown-retry");
        std::thread::sleep(std::time::Duration::from_millis(wait));
    }
}

/// What seeding admission knows about one admission (phase 03): whether it
/// applies, its budget (which runs across every pass), and its outcome.
#[derive(Debug)]
struct SeedState {
    check_only: bool,
    /// The target, its repo and its `rustc`, when seeding applies.
    eligible: Option<Eligible>,
    budget: seed::Budget,
    /// Falling back to `cold` is sticky.
    cold: bool,
    outcome: Option<seed::Outcome>,
    /// The idle donors when the class was last chosen.
    idle: Vec<PathBuf>,
    class: Option<Class>,
    /// `ferric prewarm`: always the `prewarm` class (see [`RunOptions`]).
    force_prewarm: bool,
}

#[derive(Debug, Clone)]
struct Eligible {
    target: PathBuf,
    repo: PathBuf,
    rustc: seed::Compiler,
}

/// What the record after a build does with the target's `rustc` (shown
/// in `ferric targets`; donors are matched on cargo's rustc cache instead):
/// a Kache-on build that can build and succeeded with a known compiler
/// records it; anything else keeps it.
fn record_rustc<'a>(
    kache_on: bool,
    args: &[OsString],
    code: &Result<launch::Exit, (u8, anyhow::Error)>,
    rustc: Option<&'a seed::Compiler>,
) -> target::Rustc<'a> {
    match (kache_on && seed::builds(args), code, rustc) {
        (true, Ok(launch::Exit::Code(0)), Some(compiler)) => target::Rustc::Known(compiler),
        _ => target::Rustc::Keep,
    }
}

/// Chooses the class, holding no locks: a built target is `warm`; a new one
/// is `seeded` (an idle eligible donor), `prewarm` (no eligible donor), or
/// `cold` (seeding doesn't apply, the daemon is unavailable, or the budget
/// is spent). With donors but none idle, waits holding nothing, probing
/// every 2 s (the target's class and the donors afresh each time), charged to
/// the budget.
fn choose(home: &Home, cfg: &Config, target: Option<&Path>, seed: &mut SeedState) -> Class {
    if seed.force_prewarm {
        return Class::Prewarm;
    }
    let class = classify(target);
    if class != Class::Cold || seed.cold {
        return class;
    }
    let Some(eligible) = seed.eligible.clone() else {
        return class;
    };
    if !seed::ensure_daemon(home, cfg) {
        seed.cold = true;
        seed.outcome = Some(seed::Outcome::DaemonUnavailable);
        return Class::Cold;
    }
    let mut announced = false;
    loop {
        // The target is checked again on every probe: another cargo can
        // build it meanwhile (an invocation that disables seeding doesn't
        // wait), and a target that isn't new never waits on donors or `seed`.
        let now = classify(target);
        if now != Class::Cold {
            return now;
        }
        // The donors are recomputed on every probe: one can appear (a build
        // that finished) or vanish while this build waits.
        let donors = seed::donors(home, &eligible.repo, &eligible.rustc, &eligible.target);
        if donors.is_empty() {
            seed.outcome = Some(seed::Outcome::NoEligibleDonor);
            return Class::Prewarm;
        }
        let idle: Vec<PathBuf> = donors.into_iter().filter(|d| seed::idle(d)).collect();
        if !idle.is_empty() {
            seed.idle = idle;
            return Class::Seeded;
        }
        if seed.budget.spent() {
            seed.cold = true;
            seed.outcome = Some(seed::Outcome::NoIdleDonor);
            return Class::Cold;
        }
        if !announced {
            say("waiting for an idle donor to seed this new target");
            announced = true;
        }
        let since = std::time::Instant::now();
        std::thread::sleep(std::time::Duration::from_secs(2).min(seed.budget.left()));
        seed.budget.charge(since);
    }
}

/// Takes the pools the command's class needs, in the global order, waiting
/// visibly for each (unless a record was unknown). A missing pool or a
/// capacity of 0 is an error. Revalidates holding everything, without
/// blocking: the class again (a target can be deleted or built, a donor can
/// finish or go busy, a pre-warm's donor can appear), and the donor's
/// idleness for `seeded`. If anything changed, it releases everything and
/// starts again; the seed budget keeps running.
#[allow(clippy::too_many_arguments, reason = "the admission's inputs")]
fn admit_classes(
    home: &Home,
    cfg: &Config,
    target: Option<&Path>,
    mut floor: Option<&mut Floor>,
    command: &str,
    ancestry: &slots::Ancestry,
    cap: usize,
    unknown: Option<String>,
    seed: &mut SeedState,
    ledger_notices: &mut HashSet<String>,
) -> Result<Locks, Refusal> {
    loop {
        let class = choose(home, cfg, target, seed);
        // Phase 06: the free-space floor, after the class and before any of
        // its locks: refuse, or wait holding nothing.
        // A cold build that waits for space chooses its class again once
        // its target is built meanwhile (by another cargo): its cold
        // reserve no longer applies.
        let built_meanwhile =
            || space_cold(Some(class)) && !seed.force_prewarm && classify(target) != Class::Cold;
        let waits = if unknown.is_some() {
            SpaceWaits::NestingUnknown
        } else {
            SpaceWaits::Yes
        };
        if let Some(floor) = floor.as_deref_mut() {
            match space_gate(home, cfg, floor, class, command, waits, &built_meanwhile) {
                Ok(()) => {}
                Err(Refusal::Reclassify) => continue,
                Err(refusal) => return Err(refusal),
            }
        }
        let held = match acquire(
            home,
            class,
            target,
            command,
            ancestry,
            cap,
            unknown.as_deref(),
            seed,
            ledger_notices,
        ) {
            Ok(held) => held,
            Err(Refusal::SeedTimeout) => {
                // Everything was released: `cold` from now on.
                seed.cold = true;
                seed.outcome = Some(seed::Outcome::SeedWaitTimeout);
                continue;
            }
            // Everything was released; the target is no longer new.
            Err(Refusal::Reclassify) => continue,
            Err(refusal) => return Err(refusal),
        };
        // Revalidate, holding everything, without blocking.
        let still = match class {
            Class::Seeded => {
                // Fresh eligible donors, one of them idle: never the list
                // from before the waits (a donor may have been deleted).
                classify(target) == Class::Cold
                    && seed.eligible.as_ref().is_some_and(|e| {
                        let idle: Vec<PathBuf> = seed::donors(home, &e.repo, &e.rustc, &e.target)
                            .into_iter()
                            .filter(|d| seed::idle(d))
                            .collect();
                        let any = !idle.is_empty();
                        if any {
                            seed.idle = idle;
                        }
                        any
                    })
            }
            Class::Prewarm if seed.force_prewarm => true,
            Class::Prewarm => {
                classify(target) == Class::Cold
                    && seed
                        .eligible
                        .as_ref()
                        .is_none_or(|e| seed::donors(home, &e.repo, &e.rustc, &e.target).is_empty())
            }
            other => classify(target) == other || (other == Class::Cold && seed.cold),
        };
        if still {
            seed.class = Some(class);
            let mut held = held;
            held.nesting_unknown |= unknown.is_some();
            return Ok(held);
        }
        drop(held);
    }
}

/// Phase 02: resolves the target and checks it. `Ok(None)`: pass-through
/// (no workspace, no git, `cargo install <crate>`), never refused. `Err`:
/// the exit code of a refusal (87), already reported.
fn check_target(
    home: &Home,
    args: &[OsString],
    real: &Path,
    probe_env: &[(OsString, OsString)],
    report: bool,
    unverified_announced: &mut bool,
) -> Result<Option<(layout::TargetLayout, target::Checked)>, ExitCode> {
    let cwd = std::env::current_dir().map_err(|e| {
        say(format_args!("no current directory: {e}"));
        ExitCode::from(exit::INTERNAL)
    })?;
    match layout::resolve_target(&cwd, args, &|key| std::env::var_os(key), real, probe_env) {
        layout::Resolved::PassThrough(reason) => {
            if report {
                events::emit(
                    home,
                    "target.passthrough",
                    serde_json::json!({ "reason": reason }),
                );
            }
            Ok(None)
        }
        layout::Resolved::Unresolved(why) => {
            say(format_args!(
                "refusing to build: cannot resolve the target dir reliably ({why}); ferric never guesses one"
            ));
            events::emit(
                home,
                "target.refused",
                serde_json::json!({ "reason": "unresolved" }),
            );
            Err(ExitCode::from(exit::REFUSED_TARGET))
        }
        layout::Resolved::Target(found) => match target::check(home, &found) {
            Ok(checked) => {
                if !found.verified && !*unverified_announced {
                    *unverified_announced = true;
                    say(format_args!(
                        "cannot verify the target directory; checking {} without marking or registering it",
                        found.target.display()
                    ));
                    events::emit(
                        home,
                        "target.unverified",
                        serde_json::json!({ "target": found.target.display().to_string() }),
                    );
                } else if report && found.verified && !checked.standard {
                    say(format_args!(
                        "target {} is not the workspace target {}/target",
                        found.target.display(),
                        found.workspace.display()
                    ));
                    events::emit(
                        home,
                        "target.nonstandard",
                        serde_json::json!({ "target": found.target.display().to_string() }),
                    );
                }
                Ok(Some((found, checked)))
            }
            Err(refusal) => Err(refuse_target(home, &found, &refusal)),
        },
    }
}

/// Whether the supervisor saw a cancel during this build, or a signal that
/// killed one of its attempts (even when a watchdog or Kache retry or a
/// flaky-test rerun then replaced the status): the background sweep then
/// doesn't start.
static BUILD_CANCELLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Reports a target refusal (stderr and event) and returns exit 87.
fn refuse_target(home: &Home, found: &layout::TargetLayout, refusal: &target::Refusal) -> ExitCode {
    let t = found.target.display();
    let message = match refusal {
        target::Refusal::Inspection(why) => format!("cannot check target {t}: {why}"),
        target::Refusal::BuildDir { path, why } => {
            format!("refusing to use build directory {}: {why}", path.display())
        }
        target::Refusal::Moved { was } => format!(
            "refusing to build into {t}: it was moved or copied from {} (its marker says so). \
             Its test binaries still point at the old path; delete {t} to rebuild here, or move it back",
            was.display()
        ),
        target::Refusal::Marker(why) => format!(
            "refusing to build into {t}: its marker {} is unreadable ({why}); delete {t} to rebuild",
            target::MARKER
        ),
        target::Refusal::Shared { other } => format!(
            "refusing to build into {t}: it belongs to worktree {} (one target per worktree). \
             If that registration is wrong, drop it with `ferric targets forget {t}`",
            other.display()
        ),
        target::Refusal::OutsideWorktree => format!(
            "refusing to build into {t}: it is outside worktree {} (a shared CARGO_TARGET_DIR?); \
             one target per worktree",
            found.worktree.display()
        ),
        target::Refusal::Source => {
            format!("refusing to build into {t}: it is, contains or holds source")
        }
        target::Refusal::Symlink => format!(
            "refusing to build into {}: the target path is a symlink",
            found.raw.display()
        ),
        target::Refusal::InIncremental { dir } => format!(
            "refusing to build into {t}: it is inside {}, a Cargo profile's incremental dir; \
             use a target dir outside every incremental/ dir",
            dir.display()
        ),
        target::Refusal::AdmissionLimit => format!(
            "refusing to build into {t}: admission found more than {MAX_ABSENT_REGISTRATIONS} targets without registrations"
        ),
    };
    say(message);
    let refused_path = match refusal {
        target::Refusal::BuildDir { path, .. } => path,
        _ => &found.target,
    };
    events::emit(
        home,
        "target.refused",
        serde_json::json!({ "reason": refusal.reason(), "target": refused_path.display().to_string() }),
    );
    ExitCode::from(exit::REFUSED_TARGET)
}

/// Takes `class`'s pools in the global order, waiting visibly for each.
#[allow(clippy::too_many_arguments, reason = "the admission's inputs")]
fn acquire(
    home: &Home,
    class: Class,
    target: Option<&Path>,
    command: &str,
    ancestry: &slots::Ancestry,
    cap: usize,
    unknown: Option<&str>,
    seed: &mut SeedState,
    ledger_notices: &mut HashSet<String>,
) -> Result<Locks, Refusal> {
    let mut held = Locks::default();
    for &pool in class.pools() {
        let dir = home.pool_dir(pool);
        let capacity = match slots::capacity(&dir) {
            Ok(0) => {
                return Err(Refusal::Internal(anyhow::anyhow!(
                    "{} has capacity 0; set it with `ferric slots --resize`",
                    dir.display()
                )));
            }
            Ok(n) => n,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Err(Refusal::Internal(anyhow::anyhow!(
                    "{} has no pool; run `ferric setup`",
                    dir.display()
                )));
            }
            Err(error) => return Err(error.into()),
        };
        let entry = slots::Entry::current(pool.name(), command);
        let nest = (pool == Pool::Build).then_some((ancestry, cap));
        let mut waiter = None;
        let mut notified = false;
        // A seeded build waits for `seed` holding nothing, within the rest
        // of the admission's seed budget.
        // A pre-warm's `seed` wait counts too: it holds `cold` meanwhile.
        // All of it is charged, the wait for the pool's ledger included, and
        // that wait is bounded by what's left.
        let budgeted = pool == Pool::Seed
            && matches!(class, Class::Seeded | Class::Prewarm)
            && !seed.force_prewarm;
        let mut unknown_retry = UnknownRetry::default();
        let mut acquisition = None;
        let file = loop {
            let since = std::time::Instant::now();
            let admitted = if budgeted {
                slots::admit_within(&dir, &entry, nest, true, seed.budget.left())
            } else {
                slots::admit(&dir, &entry, nest, true)
            };
            if budgeted {
                seed.budget.charge(since);
            }
            let decided = match admitted {
                Err(error)
                    if budgeted
                        && error.kind() == std::io::ErrorKind::WouldBlock
                        && seed.budget.spent() =>
                {
                    drop(waiter);
                    return Err(Refusal::SeedTimeout);
                }
                // The ledger held past its bound: still waiting, as for a
                // busy slot (an exit would fail every waiting build at once).
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    report_ledger_wait(ledger_notices, &error);
                    let slept = std::time::Instant::now();
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    if budgeted {
                        seed.budget.charge(slept);
                    }
                    continue;
                }
                admitted => admitted.map_err(|e| {
                    Refusal::Internal(
                        anyhow::Error::from(e).context(format!("{} pool", pool.name())),
                    )
                })?,
            };
            match decided {
                slots::Admit::Owned(owned) => {
                    // The scan that granted this slot carries its own
                    // uncertainty about nesting.
                    held.nesting_unknown |= owned.unknown.is_some();
                    let slot = owned.slot;
                    // `since` was taken before the admission, which holds the
                    // slot's lock while it publishes its record, and before the
                    // write: the hold time doesn't depend on how long the event
                    // log takes.
                    events::emit(
                        home,
                        "slot.acquired",
                        serde_json::json!({ "pool": pool.name(), "slot": slot, "capacity": capacity, "command": command, "class": class.name() }),
                    );
                    held.release_events.home.get_or_insert_with(|| home.clone());
                    // The `seed` slot has no release event: the holder closes
                    // its copy when the seed window ends, and the shim
                    // can't see when.
                    acquisition = (pool != Pool::Seed).then(|| SlotAcquisition {
                        pool,
                        slot,
                        command: command.to_owned(),
                        class: class.name(),
                        since,
                    });
                    break owned.file;
                }
                slots::Admit::Nested(claim) => {
                    events::emit(
                        home,
                        "slot.nested",
                        serde_json::json!({ "slot": claim.slot, "command": command }),
                    );
                    // Its floor ran before any lock (it may wait there); it
                    // isn't checked again before launch, as a restart would
                    // nest again.
                    held.nested = true;
                    break claim.file;
                }
                slots::Admit::Breadth(cap) => return Err(Refusal::Breadth(cap)),
                // As when deciding nesting: a section that couldn't
                // classify a record is retried (outside the ledger) before
                // the build refuses to wait.
                slots::Admit::None { unknown: Some(_) }
                    if unknown_retry.left() && !(budgeted && seed.budget.spent()) =>
                {
                    let slept = std::time::Instant::now();
                    unknown_retry.wait();
                    if budgeted {
                        seed.budget.charge(slept);
                    }
                }
                slots::Admit::None { unknown: now } => {
                    if let Some(why) = unknown.map(str::to_owned).or(now) {
                        return Err(Refusal::Internal(anyhow::anyhow!(
                            "no {} slot is free, and this build can't tell whether it nests under one ({why}); refusing to wait on what may be its own ancestor's slot",
                            pool.name()
                        )));
                    }
                    if !notified {
                        say(format_args!(
                            "waiting for a {} slot ({capacity} in use)",
                            pool.name()
                        ));
                        events::emit(
                            home,
                            "slot.wait",
                            serde_json::json!({ "pool": pool.name(), "capacity": capacity, "command": command, "class": class.name() }),
                        );
                        notified = true;
                    }
                    if waiter.is_none() {
                        let started = std::time::Instant::now();
                        waiter = slots::wait_record(&dir, &entry).ok();
                        if budgeted {
                            seed.budget.charge(started);
                        }
                        // Debug builds only: the build is queued, past its
                        // nesting decision, inside this loop.
                        crate::fault::pause("acquire.queued");
                    }
                    if budgeted {
                        // Another cargo can build the target meanwhile: a
                        // target that isn't new never waits on `seed`.
                        if classify(target) != Class::Cold {
                            drop(waiter);
                            return Err(Refusal::Reclassify);
                        }
                        if seed.budget.spent() {
                            drop(waiter);
                            return Err(Refusal::SeedTimeout);
                        }
                        let slept = std::time::Instant::now();
                        std::thread::sleep(
                            std::time::Duration::from_millis(200).min(seed.budget.left()),
                        );
                        seed.budget.charge(slept);
                    } else {
                        std::thread::sleep(std::time::Duration::from_millis(200));
                    }
                }
            }
        };
        drop(waiter);
        if pool == Pool::Seed && class == Class::Seeded {
            held.seed_window = Some(held.files.len());
        }
        held.release_events.items.push(acquisition);
        held.files.push((file, dir));
    }
    Ok(held)
}

/// Hands the target's lease to a lingering holder (see
/// [`holder::Holder::linger`]). Supervised and bounded: if `keeper` doesn't
/// take it (stopped, refusing), a replacement keeper that holds only the
/// lease (this shim's copy of it) takes the hand-off first, and only then is
/// the old holder killed. The lease is never free while survivors run,
/// unless the replacement fails too, which is reported.
fn hand_off_lease(
    home: &Home,
    mut keeper: holder::Holder,
    lease_files: &[&File],
    lock_count: usize,
    index: usize,
    survivors: &[(i32, u64)],
) -> bool {
    let pid = keeper.process_id();
    events::emit(
        home,
        "lease.lingering",
        serde_json::json!({ "holder": pid, "survivors": survivors.iter().map(|(p, _)| p).collect::<Vec<_>>() }),
    );
    crate::fault::pause("linger.before-send");
    match keeper.linger(lock_count, index, survivors) {
        Ok(()) => {
            drop(keeper.disconnect());
            true
        }
        Err(error) => {
            say(format_args!(
                "the slot holder {pid} didn't take the lease hand-off ({error}); starting a replacement"
            ));
            let replaced = own_exe()
                .ok_or_else(|| std::io::Error::other("cannot locate ferric's own executable"))
                .and_then(|me| holder::spawn(&me, lease_files))
                .and_then(|replacement| {
                    // Debug builds only: the replacement fails (its cleanup
                    // and the old holder's fate are under test).
                    if crate::fault::active("lease-replacement-fails") {
                        let _ = replacement.abandon();
                        return Err(std::io::Error::other("injected replacement failure"));
                    }
                    Ok(replacement)
                })
                .and_then(|mut replacement| {
                    match replacement.linger(lease_files.len(), 0, survivors) {
                        Ok(()) => {
                            let new_pid = replacement.process_id();
                            drop(replacement.disconnect());
                            Ok(new_pid)
                        }
                        Err(error) => {
                            // A replacement that didn't take it is ended, with a
                            // bound: the old holder keeps the lease meanwhile.
                            let _ = replacement.abandon();
                            Err(error)
                        }
                    }
                });
            match replaced {
                Ok(new_pid) => {
                    events::emit(
                        home,
                        "lease.replaced",
                        serde_json::json!({ "old": pid, "new": new_pid }),
                    );
                    // Only now, with the lease held by the replacement.
                    if let Err(error) = keeper.abandon() {
                        say(format_args!("the slot holder {pid} wasn't ended: {error}"));
                        return false;
                    }
                    true
                }
                Err(error) => {
                    // The old holder stays: stopped or slow, it still holds
                    // the lease (it may still act on the request waiting in
                    // its input). Ending it now would free the lease while
                    // build processes run.
                    say(format_args!(
                        "the lease's replacement keeper failed ({error}): the slot holder {pid} keeps the lease"
                    ));
                    events::emit(
                        home,
                        "lease.handoff_failed",
                        serde_json::json!({ "holder": pid, "error": error.to_string() }),
                    );
                    drop(keeper.disconnect());
                    false
                }
            }
        }
    }
}

/// Releases `keeper` and reports a failure: on stderr, and as a
/// `holder.release_failed` event. The holder may then still keep its locks
/// (one that didn't exit after SIGKILL keeps them until it does), so an
/// operator must be able to see it.
fn release_holder(home: &Home, keeper: holder::Holder) -> bool {
    let pid = keeper.process_id();
    if let Err(error) = keeper.release() {
        say(format_args!(
            "the slot holder {pid} wasn't released cleanly: {error}"
        ));
        events::emit(
            home,
            "holder.release_failed",
            serde_json::json!({ "holder": pid, "error": error.to_string() }),
        );
        return false;
    }
    true
}

/// Starts the holder (when there are locks), forks the next hop blocked,
/// registers it, lets it exec, forwards signals and waits. The locks are
/// given back once the child is gone.
/// Where a run is in its flaky-test reruns (phase 08).
enum Flake {
    /// The original invocation.
    Original,
    /// Rerunning `reruns[index]`, its `tries`-th rerun.
    Rerunning {
        reruns: Vec<crate::flakerun::Rerun>,
        index: usize,
        tries: u8,
    },
    /// The original invocation again, after the flaky tests passed (without
    /// `--no-fail-fast`): its result is final.
    Final,
    /// Nothing more.
    Done,
}

/// The report of one known flaky test's reruns: a line on stderr and event
/// `flake.rerun`.
fn report_flake(home: &Home, rerun: &crate::flakerun::Rerun, tries: u8, passed: bool) {
    let reason = if rerun.reason.is_empty() {
        String::new()
    } else {
        format!(" ({})", rerun.reason)
    };
    if passed {
        say(format_args!(
            "known flaky test {}::{} failed, passed on rerun {tries}/{}{reason}",
            rerun.package, rerun.name, rerun.reruns
        ));
    } else if tries < rerun.reruns {
        say(format_args!(
            "known flaky test {}::{} failed; rerun {tries}/{} failed in another way (not a plain failure of that test), so no further rerun{reason}",
            rerun.package, rerun.name, rerun.reruns
        ));
    } else {
        say(format_args!(
            "known flaky test {}::{} failed, and failed all {} reruns{reason}",
            rerun.package, rerun.name, rerun.reruns
        ));
    }
    events::emit(
        home,
        "flake.rerun",
        serde_json::json!({
            "package": rerun.package,
            "name": rerun.name,
            "attempts": tries,
            "passed": passed,
        }),
    );
}

#[allow(
    clippy::too_many_arguments,
    reason = "one call site; the launch's inputs"
)]
fn launch_and_wait(
    home: &Home,
    daemon: Option<crate::tree::DaemonSpec>,
    sigchld: launch::SigAction,
    token: &str,
    program: &Path,
    argv0: &OsStr,
    args: &[OsString],
    env: &[(OsString, OsString)],
    locks: Locks,
    window: Option<holder::SeedWindow>,
    watchdog: &crate::config::WatchdogConfig,
    phase8: &crate::flakerun::Plan,
    metadata: &dyn Fn() -> Result<serde_json::Value, String>,
) -> Result<Exit, (u8, anyhow::Error)> {
    let internal = |e: std::io::Error| (exit::INTERNAL, anyhow::Error::from(e));
    let release_events = locks.release_events;
    let unclean = release_events.unclean.clone();
    let lease_files = locks.lease_files;
    let (mut locks, mut pools): (Vec<File>, Vec<PathBuf>) = locks.files.into_iter().unzip();
    let me = own_exe();
    let me = me.as_deref();
    let mut keeper = if locks.is_empty() {
        None
    } else {
        let me = me.ok_or_else(|| {
            (
                exit::INTERNAL,
                anyhow::anyhow!("cannot locate ferric's own executable"),
            )
        })?;
        // The lease and claim follow the slots: the seed window's index
        // counts slots only.
        let refs: Vec<&File> = locks.iter().chain(&lease_files).collect();
        // A holder that did not start cleanly is not reported as released.
        Some(holder::spawn(me, &refs).map_err(|error| {
            unclean.set(true);
            internal(error)
        })?)
    };
    let holder_pid = keeper
        .as_ref()
        .and_then(|keeper| i32::try_from(keeper.process_id()).ok());
    // Without signal protection a cancelled shim would orphan its build:
    // refuse to start rather than run unprotected.
    let forwarder = match signals::install(home, daemon) {
        Ok(forwarder) => forwarder,
        Err(error) => {
            if let Some(keeper) = keeper
                && !release_holder(home, keeper)
            {
                unclean.set(true);
            }
            return Err((
                exit::INTERNAL,
                anyhow::Error::from(error).context("install signal forwarding"),
            ));
        }
    };
    // The holder dying early is abnormal (its locks go with it): say so.
    // `wait_root` reaps it then, so its handle must never be waited on again
    // (its pid could by then belong to an orphan the subreaper adopted).
    let holder_gone = std::cell::Cell::new(false);
    // The build root's start time, once known: a lingering holder watches
    // the processes started since (see `hand_off_lease`).
    let root_start: std::cell::Cell<Option<u64>> = std::cell::Cell::new(None);
    let mut holder_died = || {
        holder_gone.set(true);
        say(
            "the slot holder died before the build ended; this ferric keeps its slots until the build ends, but they go if ferric itself is killed",
        );
        events::emit(
            home,
            "holder.died",
            serde_json::json!({ "holder": holder_pid }),
        );
    };
    // Every path ends the same way: the main thread, the only reaper, waits
    // for the root to exit, then retires and reaps it. An abandoned child
    // (go pipe closed) exits without exec.
    // `before_reap` runs once the root has exited, before it is reaped (its
    // pid is still its own): the dyld watchdog is stopped there.
    let mut finish = |blocked: Option<launch::Blocked>,
                      pid: i32,
                      before_reap: &mut dyn FnMut()|
     -> std::io::Result<Exit> {
        if blocked.is_some() {
            crate::fault::pause("abandon.before-wait");
        }
        drop(blocked);
        launch::wait_root(pid, holder_pid, &mut holder_died)?;
        before_reap();
        forwarder.retire_and_reap(pid)
    };
    // The lease begins the locks retained on hand-off.
    let lock_count = locks.len() + lease_files.len();
    let lease_index = (!lease_files.is_empty()).then_some(locks.len());
    // Build processes that outlived an earlier attempt (see the rerun below).
    let carried: std::cell::RefCell<Vec<(i32, u64)>> = std::cell::RefCell::new(Vec::new());
    let release = |keeper: Option<holder::Holder>| {
        if let Some(keeper) = keeper {
            if holder_gone.get() {
                // Already reaped by `wait_root`: dropping the handle doesn't
                // wait.
                drop(keeper);
                return;
            }
            // Build processes that outlived the root (a cargo that died
            // under a running `rustc`) keep the target's lease: the holder
            // gives the slots back and keeps the lease and claim until they are
            // gone, so a pruner can't delete under them. The last snapshot
            // of the build's tree can miss one (a member that forked and
            // exited between its scan and its check), so the build's group
            // is asked too, after the snapshot: any process in it that
            // started with or after the build counts.
            // Earlier attempts' survivors (a rerun after a watchdog kill)
            // count too, while they still run.
            let mut survivors = signals::take_survivors();
            for &(pid, start) in carried.borrow().iter() {
                if !survivors.contains(&(pid, start)) && crate::procinfo::running(pid, start) {
                    survivors.push((pid, start));
                }
            }
            let ended = match (lease_index, root_start.get()) {
                (Some(index), Some(since)) => {
                    let holder = i32::try_from(keeper.process_id()).unwrap_or(0);
                    if survivors.is_empty() && !crate::procinfo::group_has_younger(since, &[holder])
                    {
                        release_holder(home, keeper)
                    } else {
                        let retained: Vec<_> = lease_files.iter().collect();
                        hand_off_lease(home, keeper, &retained, lock_count, index, &survivors)
                    }
                }
                _ => release_holder(home, keeper),
            };
            if !ended {
                unclean.set(true);
            }
        }
    };
    // Carries the build processes that outlived this launch into the next
    // one (they hold the lease, and a cancel must reach them).
    let carry = || {
        let mut carried = carried.borrow_mut();
        for survivor in signals::take_survivors() {
            if !carried.contains(&survivor) {
                carried.push(survivor);
            }
        }
    };
    // Reruns after the watchdog killed a stuck process (phase 07).
    let mut attempt = 0u32;
    // Every launch of this run (the first is 0), and each launch's
    // arguments: the original, or one known flaky test (phase 08).
    let mut launches = 0u32;
    let mut run_args: Vec<OsString> = args.to_vec();
    let mut daemon_retried = false;
    let mut flake = Flake::Original;
    loop {
        // The descriptors the child closes, from the locks held now (a
        // rerun after the seed window closed holds one fewer: its number
        // may be reused by this launch's own pipes).
        let close_fds: Vec<_> = locks
            .iter()
            .chain(&lease_files)
            .map(File::as_raw_fd)
            .collect();
        // Phase 08: this launch's capture (its pipes become the child's
        // stdout and stderr).
        let mut capture = match crate::flakerun::Capture::start(phase8) {
            Ok(capture) => capture,
            Err(error) => {
                release(keeper);
                return Err(internal(error));
            }
        };
        let mut prepared =
            match launch::prepare(program, argv0, &run_args, env, &close_fds, Some(sigchld)) {
                Ok(prepared) => prepared,
                Err(error) => {
                    release(keeper);
                    return Err(internal(error));
                }
            };
        if let Some(capture) = &capture {
            let (stdout, stderr) = capture.child_fds();
            prepared.redirect(stdout, stderr);
        }
        crate::fault::pause("launch.before-fork");
        if launches > 0 {
            // Debug builds only: a rerun was decided, not launched yet.
            crate::fault::pause("rerun.before-launch");
        }
        let (blocked, pending) = match forwarder.launch(
            holder_pid,
            Some(token),
            || launch::fork_blocked(&prepared),
            |blocked: &launch::Blocked| blocked.pid,
        ) {
            Ok(launched) => launched,
            Err(signals::LaunchError::Fork(error)) => {
                release(keeper);
                return Err((
                    exit::INTERNAL,
                    anyhow::Error::from(error).context("start the build process"),
                ));
            }
            Err(signals::LaunchError::Identity(blocked, error)) => {
                let pid = blocked.pid;
                let _ = finish(Some(blocked), pid, &mut || {});
                release(keeper);
                return Err((
                    exit::INTERNAL,
                    anyhow::Error::from(error).context("track the build process"),
                ));
            }
        };
        // The child has its copies of the pipes now: only its processes
        // keep them open.
        if let Some(capture) = capture.as_mut() {
            capture.close_child_ends();
        }
        let mut blocked = blocked;
        let pid = blocked.pid;
        if let Some(error) = blocked.mask_error.take() {
            // Abandoned through the usual unlocked path: dropping it closes the
            // go pipe, so it exits without exec, and it's reaped and retired.
            let _ = finish(Some(blocked), pid, &mut || {});
            release(keeper);
            return Err((exit::INTERNAL, anyhow::Error::from(error)));
        }
        if let Some(sig) = pending {
            // Cancelled before the build could start: don't let it run. (A
            // rerun's earlier survivors got that cancel when it came,
            // through the retired tree.)
            let _ = finish(Some(blocked), pid, &mut || {});
            release(keeper);
            return Ok(Exit::Signal(sig));
        }
        // The holder must be able to tell this child from a reused pid.
        let start = procinfo::start_time(pid);
        // The first attempt's start: the group check before the lease goes
        // must count every attempt's processes.
        if root_start.get().is_none() {
            root_start.set(start);
        }
        let Some(start) = start else {
            let _ = finish(Some(blocked), pid, &mut || {});
            release(keeper);
            return Err((
                exit::INTERNAL,
                anyhow::anyhow!("cannot read the build process's start time"),
            ));
        };
        if let Some(keeper_ref) = keeper.as_mut()
            && let Err(error) = keeper_ref.register(pid, start)
        {
            let _ = finish(Some(blocked), pid, &mut || {});
            release(keeper);
            return Err((
                exit::INTERNAL,
                anyhow::Error::from(error).context("register the build with the holder"),
            ));
        }
        // Publish the build child and the holder in each slot record and claim,
        // under each pool's ledger, so a nested cargo is recognized through the
        // child and verified through the holder, even if this shim dies.
        let child_pid = u32::try_from(pid).unwrap_or(0);
        let published = holder_pid
            .map_or_else(|| Ok(slots::HolderId::default()), slots::HolderId::of)
            .and_then(|holder| {
                locks.iter().zip(&pools).try_for_each(|(lock, dir)| {
                    slots::publish(dir, lock, (child_pid, start), holder)
                })
            });
        if let Err(error) = published {
            let _ = finish(Some(blocked), pid, &mut || {});
            release(keeper);
            return Err((
                exit::INTERNAL,
                anyhow::Error::from(error).context("record the build in its slot"),
            ));
        }
        // A seeded build's holder runs the seed window and closes the `seed`
        // lock when it ends; the shim's own copy goes first, so that close frees
        // the slot.
        if let Some(window) = &window
            && launches == 0
            && let Some(keeper_ref) = keeper.as_mut()
        {
            if let Err(error) = keeper_ref.seedwatch(window) {
                let _ = finish(Some(blocked), pid, &mut || {});
                release(keeper);
                return Err((
                    exit::INTERNAL,
                    anyhow::Error::from(error).context("start the seed window"),
                ));
            }
            if window.index < locks.len() {
                drop(locks.remove(window.index));
                // Keep the pools in step with the locks (a rerun publishes
                // each record under its own pool's ledger).
                pools.remove(window.index);
            }
        }
        let launched = blocked.go();
        // A rerun: the earlier attempts' survivors (they hold the lease)
        // join this attempt's tree, so a cancel reaches them too.
        if launched.is_ok() && launches > 0 {
            // Debug builds only: the rerun runs, its survivors not adopted yet.
            crate::fault::pause("rerun.before-adopt");
            signals::adopt(&carried.borrow());
        }
        // Phase 07: the dyld watchdog watches the child and its descendants
        // while it runs.
        let mut dog = launched
            .is_ok()
            .then(|| crate::watchdog::start(home, watchdog, (pid, start)))
            .flatten();
        // The watchdog is stopped and joined once the root has exited and
        // before it is reaped: while it runs, the root's pid is still its
        // own, so no process that reuses it can be taken for the build.
        let mut killed = Vec::new();
        let mut status = finish(None, pid, &mut || {
            killed = dog
                .take()
                .map(crate::watchdog::Watchdog::stop)
                .unwrap_or_default();
            crate::fault::trace("watchdog.stopped");
        })
        .map_err(internal);
        if let Some(dog) = dog.take() {
            killed = dog.stop();
        }
        // Phase 08: what this launch printed (read to its end, or let go
        // after the drain).
        let captured = capture.take().map(crate::flakerun::Capture::finish);
        // A stuck process was killed and the build failed: run the same
        // command again (same argv, cwd and environment), keeping the locks.
        let failed = matches!(&status, Ok(Exit::Code(code)) if *code != 0)
            || matches!(&status, Ok(Exit::Signal(_)));
        // A cancel forwarded in this attempt ends the build: never a rerun.
        // Debug builds only: after the attempt was reaped, before the rerun
        // is decided.
        crate::fault::pause("rerun.before-decide");
        // (A cancel that came after the attempt was reaped reached what it
        // left through the retired tree, when it came.)
        let cancelled = signals::take_last_cancel() != 0 || signals::cancel_pending();
        // Kept for the end of the build: no background sweep after a build
        // that a cancel ended, even when its exit looks normal.
        // A signal that killed this attempt's root counts the same, before
        // a watchdog or Kache retry replaces the status: a later clean
        // attempt must not hide that a signal stopped the build.
        if cancelled
            || matches!(&status, Ok(Exit::Signal(_)))
            || matches!(&status, Ok(Exit::Code(code)) if *code > 128)
        {
            BUILD_CANCELLED.store(true, std::sync::atomic::Ordering::Release);
        }
        // Never during a known flaky test's reruns: each launch of a
        // narrowed command counts against that test's bound, and only the
        // flaky step below may run one again.
        let narrowed = matches!(flake, Flake::Rerunning { .. });
        if launched.is_ok()
            && failed
            && !cancelled
            && !narrowed
            && !killed.is_empty()
            && attempt < watchdog.retries
        {
            attempt += 1;
            launches += 1;
            carry();
            let same_binary = killed.iter().all(|dead| {
                dead.ids.is_some()
                    && dead.exe.as_deref().and_then(crate::watchdog::file_ids) == dead.ids
            });
            say(format_args!(
                "a build process stuck at _dyld_start was killed; running the build again ({attempt} of {})",
                watchdog.retries
            ));
            events::emit(
                home,
                "watchdog.retry",
                serde_json::json!({ "attempt": attempt, "same_binary": same_binary, "killed": killed.iter().map(|k| k.pid).collect::<Vec<_>>() }),
            );
            continue;
        }
        // Phase 08: a Kache daemon death mid-build reruns the command once.
        if launched.is_ok()
            && failed
            && !cancelled
            && !narrowed
            && phase8.daemon_retry
            && !daemon_retried
            && captured.as_ref().is_some_and(|c| c.daemon_died)
        {
            daemon_retried = true;
            launches += 1;
            carry();
            say("the Kache daemon died during the build; running it again (once)");
            events::emit(
                home,
                "kache.daemon_retry",
                serde_json::json!({ "launch": launches }),
            );
            continue;
        }
        // Phase 08: known flaky tests. Never after a cancel: then this
        // launch's result stands (and see below). A launch the watchdog
        // killed in is judged like any other: only a complete, passing
        // parse passes.
        if let (Ok(()), Ok(exit), Some(list)) = (&launched, &status, phase8.list.as_ref())
            && !cancelled
        {
            let next = match std::mem::replace(&mut flake, Flake::Done) {
                Flake::Original => {
                    match crate::flakerun::decide(
                        captured.as_ref().unwrap_or(&crate::flakerun::Captured {
                            parsed: crate::flaky::Parsed::default(),
                            complete: false,
                            daemon_died: false,
                        }),
                        exit,
                        list,
                        args,
                        metadata,
                        |workspace| crate::flaky::load(&home.flaky_list(), Some(workspace)),
                    ) {
                        crate::flakerun::Decision::Rerun(reruns) => Some(Flake::Rerunning {
                            reruns,
                            index: 0,
                            tries: 1,
                        }),
                        crate::flakerun::Decision::Refused(why) => {
                            say(format_args!(
                                "a known flaky test failed, but nothing is rerun: {why}"
                            ));
                            events::emit(
                                home,
                                "flake.refused",
                                serde_json::json!({ "reason": why }),
                            );
                            None
                        }
                        crate::flakerun::Decision::Keep => None,
                    }
                }
                Flake::Rerunning {
                    reruns,
                    index,
                    tries,
                } => {
                    let current = &reruns[index];
                    let passed = crate::flakerun::passed(captured.as_ref(), exit, &current.name);
                    // Only a plain failure of this one test may run again:
                    // a compile error, a crash, a signal or output that
                    // can't be read ends the reruns, and stands.
                    let retry = !passed
                        && tries < current.reruns
                        && crate::flakerun::retryable(captured.as_ref(), exit, &current.name);
                    if !retry {
                        report_flake(home, current, tries, passed);
                    }
                    if retry {
                        Some(Flake::Rerunning {
                            reruns,
                            index,
                            tries: tries + 1,
                        })
                    } else if !passed {
                        // It failed every rerun: the original failure stands.
                        // (A rerun that a signal stopped was noted above,
                        // for the background sweep: the 101 hides it from
                        // the check at the end.)
                        status = Ok(Exit::Code(101));
                        None
                    } else if index + 1 < reruns.len() {
                        Some(Flake::Rerunning {
                            reruns,
                            index: index + 1,
                            tries: 1,
                        })
                    } else if crate::flaky::no_fail_fast(args) {
                        // Every failure was a known flaky test, and each
                        // passed: the whole suite already ran.
                        status = Ok(Exit::Code(0));
                        None
                    } else {
                        // cargo stopped at the first failing binary: run the
                        // original command once more for the rest; its result
                        // is final.
                        say(
                            "the known flaky tests passed on rerun; running the command again for the rest of the suite",
                        );
                        Some(Flake::Final)
                    }
                }
                Flake::Final | Flake::Done => None,
            };
            if let Some(next) = next {
                run_args = match &next {
                    Flake::Rerunning { reruns, index, .. } => reruns[*index].args.clone(),
                    _ => args.to_vec(),
                };
                flake = next;
                launches += 1;
                carry();
                continue;
            }
        }
        // A cancel during the reruns: the listed failures weren't all shown
        // to pass, so the run never ends with 0.
        if matches!(flake, Flake::Rerunning { .. }) && matches!(status, Ok(Exit::Code(0))) {
            status = Ok(Exit::Code(101));
        }
        release(keeper);
        drop(locks);
        // After the slots and the lease: nothing stays held while the event
        // is written.
        drop(lease_files);
        drop(release_events);
        return match (launched, status) {
            // A forwarded signal can kill the child before it execs.
            (Err(launch::GoError::Exec(_) | launch::GoError::Pipe(_)), Ok(Exit::Signal(sig))) => {
                Ok(Exit::Signal(sig))
            }
            (Err(error @ launch::GoError::Exec(_)), _) => {
                Err((exit::EXEC_FAILED, anyhow::Error::from(error)))
            }
            (Err(error), _) => Err((exit::INTERNAL, anyhow::Error::from(error))),
            (Ok(()), status) => status,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_ABSENT_REGISTRATIONS, remember_absent_registration};
    use std::collections::HashSet;

    #[test]
    fn admission_refuses_another_absent_id_without_evicting_one() {
        let mut ids = HashSet::new();
        for index in 0..MAX_ABSENT_REGISTRATIONS {
            assert!(remember_absent_registration(&mut ids, &index.to_string()));
        }
        let kept = ids.clone();
        assert!(remember_absent_registration(&mut ids, "0"));
        assert!(!remember_absent_registration(&mut ids, "overflow"));
        assert_eq!(ids, kept);
    }
}
