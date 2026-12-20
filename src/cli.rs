//! The `ferric` CLI.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::Context as _;
use clap::{CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};

use crate::config::Config;
use crate::doctor;
use crate::envcmd::{self, Shell};
use crate::exit;
use crate::home::{Home, Pool};
use crate::{
    escape_controls, escape_path, hints, kachecmd, kacheenv, resolve, setup, slots, target,
};

#[derive(Debug, Parser)]
#[command(
    name = "ferric",
    version,
    about = "Safe Rust builds on a shared machine"
)]
struct Cli {
    /// Use this ferric home instead of FERRIC_HOME or ~/.ferric.
    #[arg(long, global = true, value_name = "PATH")]
    home: Option<PathBuf>,

    #[command(subcommand)]
    command: Command,
}

/// `ferric scanmon` actions.
#[derive(Debug, Subcommand)]
enum ScanmonAction {
    /// Run in the foreground.
    Run,
    /// Run detached.
    Start,
    /// Stop the running monitor.
    Stop {
        /// Wait up to this many seconds, then kill it.
        #[arg(long, value_name = "S")]
        wait: Option<u64>,
    },
    /// Show the state and the stream's health.
    Status {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Create ferric's home layout.
    Setup {
        /// Capacity of the build slot pool.
        #[arg(long, value_name = "N")]
        slots: Option<usize>,
        /// Reserve Build index 3 for checks in an idle installation.
        #[arg(long, conflicts_with_all = ["slots", "kache_bin", "rewrite_kache_config"])]
        check_slot: bool,
        /// Path to the pinned Kache binary (saved in ferric's config).
        #[arg(long, value_name = "PATH")]
        kache_bin: Option<PathBuf>,
        /// Replace an existing Kache config with ferric's template.
        #[arg(long)]
        rewrite_kache_config: bool,
    },
    /// Print shell commands that opt this shell into ferric.
    Env {
        /// Shell syntax to print.
        #[arg(long, value_enum, default_value = "sh")]
        shell: ShellArg,
        /// Enable the Kache wrapper in the environment.
        #[arg(long)]
        kache: bool,
    },
    /// Check ferric's setup and surrounding environment.
    Doctor {
        /// Print checks as a JSON array.
        #[arg(long)]
        json: bool,
    },
    /// Show slot usage or resize a pool.
    Slots {
        /// Print usage as a JSON array.
        #[arg(long)]
        json: bool,
        /// Probe slot pools without creating files, changing the ledger, or
        /// removing stale waiter records.
        #[arg(long, conflicts_with_all = ["resize", "release"])]
        read_only: bool,
        /// Set a pool's capacity.
        #[arg(long, value_names = ["POOL", "N"], num_args = 2)]
        resize: Option<Vec<String>>,
        /// Free a slot an orphaned holder keeps (its shim and build are
        /// gone): kills that holder, verified by identity. Refuses while the
        /// slot may still be in use.
        #[arg(long, value_names = ["POOL", "SLOT"], num_args = 2, conflicts_with = "resize")]
        release: Option<Vec<String>>,
    },
    /// List the targets ferric has served, with their worktree hint state.
    Targets {
        /// Print JSON.
        #[arg(long)]
        json: bool,
        /// What to do instead of listing.
        #[command(subcommand)]
        action: Option<TargetsAction>,
    },
    /// Probe target leases without creating or changing files. Advisory only:
    /// free and no_record mean that ferric found no live holder. Damaged or
    /// missing ferric metadata can hide a holder. Never delete on this report
    /// alone.
    Leases {
        /// Print JSON.
        #[arg(long)]
        json: bool,
        /// The target directory path to check.
        target: PathBuf,
    },
    /// Recent seeding outcomes (phase 03), newest last.
    Seeds {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Known flaky tests' reruns (phase 08), per test.
    Flakes {
        /// Print JSON.
        #[arg(long)]
        json: bool,
        /// Only reruns in this past age (for example 7d, 12h, 30m).
        #[arg(long, value_name = "AGE")]
        since: Option<String>,
    },
    /// Warm Kache's store serially from one worktree before a fan-out
    /// (phase 04), list pre-warms, or wait until a repo is ready.
    Prewarm {
        /// The worktree to warm (default: the current directory).
        #[arg(long, value_name = "DIR", conflicts_with_all = ["status", "wait"])]
        worktree: Option<PathBuf>,
        /// Run even when the repo already has an eligible donor.
        #[arg(long, conflicts_with_all = ["status", "wait"])]
        force: bool,
        /// List the recorded pre-warms.
        #[arg(long, conflicts_with = "wait")]
        status: bool,
        /// With --status: print JSON.
        #[arg(long, requires = "status")]
        json: bool,
        /// Exit 0 once the repo is ready for a fan-out now, 1 on timeout.
        #[arg(long)]
        wait: bool,
        /// With --wait: a directory in the repo (default: the current one).
        #[arg(long, value_name = "DIR", requires = "wait")]
        repo: Option<PathBuf>,
        /// With --wait: give up after this many seconds (default 3600).
        #[arg(long, value_name = "S", requires = "wait")]
        timeout: Option<u64>,
        /// The cargo arguments (default: test --workspace --no-run).
        #[arg(last = true, value_name = "CARGO ARGS")]
        cargo: Vec<OsString>,
    },
    /// Plan (dry run) or apply the pruning of the targets ferric manages
    /// (phase 05): whole deletes of surplus targets, trims of aged
    /// incremental state and dSYMs. Runs `kache gc` after a deletion.
    Prune {
        /// Carry the plan out (default: dry run, nothing changes).
        #[arg(long)]
        apply: bool,
        /// Only this target. It never overrides the managed predicate.
        #[arg(long, value_name = "T")]
        target: Option<PathBuf>,
        /// With --target and `managed_roots` evidence only: delete the
        /// whole target if it is idle long enough ([prune] delete_idle_days).
        #[arg(long, requires = "target")]
        delete: bool,
        /// The incremental sweep only: the allowlisted
        /// `<profile>/incremental/<crate>-<hash>` dirs of each target with no
        /// build for [prune] incremental_idle_hours, or whose incremental
        /// data is over [prune] incremental_cap_gib. Never a whole delete,
        /// never another item.
        #[arg(long, conflicts_with = "delete")]
        incremental: bool,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Debug builds only (the watchdog's tests): starts PROGRAM held before
    /// its first instruction (`POSIX_SPAWN_START_SUSPENDED`), as a stuck
    /// exec looks, and waits for it. With `--exec`, this process becomes it.
    #[command(name = "__test-spawn-suspended", hide = true)]
    TestSpawnSuspended {
        /// Become PROGRAM (`POSIX_SPAWN_SETEXEC`) instead of a child.
        #[arg(long)]
        exec: bool,
        /// The program.
        program: PathBuf,
        /// Its arguments.
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<std::ffi::OsString>,
    },
    /// The syspolicyd scan-backlog monitor (macOS, phase 07). Exit codes:
    /// 0 done (status: running and healthy), 1 failed (status: not running
    /// or stream down), 2 unsupported OS, 3 already runs.
    Scanmon {
        #[command(subcommand)]
        action: ScanmonAction,
    },
    /// Free space and the free-space floor (phase 06).
    Space {
        /// Print JSON.
        #[arg(long)]
        json: bool,
        /// The path whose volume to read (default: the current directory).
        #[arg(long, value_name = "P")]
        path: Option<PathBuf>,
    },
    /// Disk report: Kache's store and volume, and each target's figures.
    Report {
        /// Print JSON.
        #[arg(long)]
        json: bool,
        /// Start a fresh `kache clean --dry-run` in the background (nice 10).
        #[arg(long)]
        refresh: bool,
        /// Report one target and run a bounded foreground APFS private-bytes
        /// scan when it is managed. Separate from `planned_bytes` and Kache
        /// `reclaimable_bytes`.
        #[arg(long, value_name = "T", conflicts_with = "refresh")]
        target: Option<PathBuf>,
    },
    /// The background refresher `ferric report --refresh` starts.
    #[command(name = crate::report::REFRESH_SUBCOMMAND, hide = true)]
    ReportRefresh,
    /// The background incremental sweep the shim starts.
    #[command(name = crate::sweep::SUBCOMMAND, hide = true)]
    PruneSweep,
    /// Show worktree lifecycle hints and their source.
    Hints {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Run an allowed command using the pinned Kache binary.
    #[command(trailing_var_arg = true)]
    Kache {
        /// Kache command and its arguments.
        #[arg(num_args = 0.., allow_hyphen_values = true)]
        args: Vec<OsString>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum ShellArg {
    Sh,
    Fish,
}

impl From<ShellArg> for Shell {
    fn from(shell: ShellArg) -> Self {
        match shell {
            ShellArg::Sh => Shell::Sh,
            ShellArg::Fish => Shell::Fish,
        }
    }
}

fn escape_parse_error(error: &mut clap::Error) {
    use clap::error::{ContextKind as Kind, ContextValue as Value};

    for kind in [
        Kind::InvalidArg,
        Kind::InvalidValue,
        Kind::InvalidSubcommand,
        Kind::PriorArg,
    ] {
        let context = match error.get(kind) {
            Some(Value::String(raw)) => {
                let escaped = escape_controls(raw);
                if escaped == *raw {
                    continue;
                }
                if let Some(Value::StyledStrs(tips)) = error.get(Kind::Suggested) {
                    let tips = tips
                        .iter()
                        .map(|tip| tip.ansi().to_string().replace(raw, &escaped).into())
                        .collect();
                    error.insert(Kind::Suggested, Value::StyledStrs(tips));
                }
                Value::String(escaped)
            }
            Some(Value::Strings(values)) => {
                Value::Strings(values.iter().map(|value| escape_controls(value)).collect())
            }
            _ => continue,
        };
        error.insert(kind, context);
    }
}

/// The CLI's main.
pub fn run() -> ExitCode {
    let argv0 = std::env::args_os().next().unwrap_or_default();
    let name = Path::new(&argv0).file_name().map_or_else(
        || "ferric".to_owned(),
        |name| escape_controls(&name.to_string_lossy()),
    );
    let parsed = Cli::command()
        .bin_name(name)
        .try_get_matches()
        .and_then(|mut matches| {
            Cli::from_arg_matches_mut(&mut matches)
                .map_err(|error| error.format(&mut Cli::command()))
        });
    let cli = match parsed {
        Ok(cli) => cli,
        Err(mut error) => {
            let code = error.exit_code();
            if error.use_stderr() {
                escape_parse_error(&mut error);
            }
            let _ = error.print();
            return ExitCode::from(u8::try_from(code).unwrap_or(exit::USAGE));
        }
    };

    if let Command::Kache { args } = &cli.command
        && !kachecmd::allowed(args)
    {
        return refuse_kache(args);
    }

    let lease_json_target = match &cli.command {
        Command::Leases { json: true, target } => Some(target.as_path()),
        Command::Targets {
            json: parent_json,
            action: Some(TargetsAction::Lease { json, target }),
        } if *parent_json || *json => Some(target.as_path()),
        _ => None,
    };
    let home = match cli.home.map(Home::checked).transpose() {
        Ok(Some(home)) => home,
        Ok(None) => match Home::from_env() {
            Ok(home) => home,
            Err(error) => {
                if let Some(target) = lease_json_target {
                    return report_unknown_lease_json(target, format!("FERRIC_HOME: {error:#}"));
                }
                return report_error(error);
            }
        },
        Err(error) => {
            if let Some(target) = lease_json_target {
                return report_unknown_lease_json(target, format!("--home: {error:#}"));
            }
            eprintln!("ferric: --home: {}", escape_controls(&format!("{error:#}")));
            return ExitCode::from(exit::USAGE);
        }
    };
    let sweep_worker = matches!(cli.command, Command::PruneSweep)
        && std::env::var_os(crate::sweep::WORKER_ENV).is_some_and(|v| v == "1");
    let result = match cli.command {
        Command::Slots {
            json,
            read_only: true,
            ..
        } => slots_read_only(&home, json),
        Command::Leases { json, target } => target_lease_read_only(&home, &target, json),
        Command::Targets {
            json: parent_json,
            action: Some(TargetsAction::Lease { json, target }),
        } => target_lease_read_only(&home, &target, parent_json || json),
        command => Config::load(&home).and_then(|cfg| execute(&home, &cfg, command)),
    };
    match result {
        Ok(code) => code,
        Err(error) => {
            if sweep_worker {
                crate::sweep::failed(&home, "worker");
            }
            report_error(error)
        }
    }
}

fn execute(home: &Home, cfg: &Config, command: Command) -> anyhow::Result<ExitCode> {
    match command {
        Command::Setup {
            slots,
            check_slot,
            kache_bin,
            rewrite_kache_config,
        } => {
            if check_slot {
                slots::enable_check_slot(home)?;
                println!("build: capacity=4 check_slot=3");
                return Ok(ExitCode::SUCCESS);
            }
            setup::setup(home, cfg, slots, kache_bin.as_deref(), rewrite_kache_config)?;
            println!("created ferric layout under {}", escape_path(home.root()));
            println!("  shim: {}", escape_path(&home.shim_path()));
            for pool in Pool::ALL {
                println!(
                    "  slots/{}: {}",
                    pool.name(),
                    escape_path(&home.pool_dir(pool))
                );
            }
            println!("  Kache config: {}", escape_path(&home.kache_config()));
            Ok(ExitCode::SUCCESS)
        }
        Command::Env { shell, kache } => {
            print!("{}", envcmd::render(home, cfg, shell.into(), kache)?);
            Ok(ExitCode::SUCCESS)
        }
        Command::Doctor { json } => {
            let checks = doctor::checks(home, cfg);
            if json {
                println!("{}", serde_json::to_string_pretty(&checks)?);
            } else {
                let name_width = checks
                    .iter()
                    .map(|check| check.name.len())
                    .max()
                    .unwrap_or(4)
                    .max(4);
                println!("{:<5}  {:<name_width$}  DETAIL", "STATUS", "NAME");
                for check in &checks {
                    println!(
                        "{:<5}  {:<name_width$}  {}",
                        check.status,
                        check.name,
                        escape_controls(&check.detail)
                    );
                }
            }
            Ok(if checks.iter().any(|check| check.status == "fail") {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            })
        }
        Command::Slots {
            json,
            read_only,
            resize,
            release,
        } => {
            if read_only {
                return slots_read_only(home, json);
            }
            if let Some(values) = release {
                let pool_name = values.first().context("missing pool name for --release")?;
                let slot_text = values.get(1).context("missing slot for --release")?;
                let Ok(slot) = slot_text.parse::<usize>() else {
                    eprintln!("ferric: invalid slot {slot_text:?}");
                    return Ok(ExitCode::from(exit::USAGE));
                };
                let Some(pool) = Pool::parse(pool_name) else {
                    eprintln!("ferric: unknown pool {pool_name:?} (expected build, cold or seed)");
                    return Ok(ExitCode::from(exit::USAGE));
                };
                return Ok(match slots::release_orphan(&home.pool_dir(pool), slot) {
                    Ok(done) => {
                        println!("{}", escape_controls(&done));
                        ExitCode::SUCCESS
                    }
                    Err(why) => {
                        eprintln!("ferric: {}", escape_controls(&why));
                        ExitCode::from(1)
                    }
                });
            }
            if let Some(values) = resize {
                let pool_name = values.first().context("missing pool name for --resize")?;
                let capacity_text = values.get(1).context("missing capacity for --resize")?;
                let Ok(capacity) = capacity_text.parse::<usize>() else {
                    eprintln!("ferric: invalid slot capacity {capacity_text:?}");
                    return Ok(ExitCode::from(exit::USAGE));
                };
                let Some(pool) = Pool::parse(pool_name) else {
                    eprintln!("ferric: unknown pool {pool_name:?} (expected build, cold or seed)");
                    return Ok(ExitCode::from(exit::USAGE));
                };
                let dir = home.pool_dir(pool);
                anyhow::ensure!(
                    dir.is_dir(),
                    "{} does not exist; run `ferric setup` first",
                    dir.display()
                );
                slots::ensure_pool(&dir, capacity)
                    .with_context(|| format!("resize {} pool", pool.name()))?;
            }

            let mut usages = Vec::new();
            for pool in Pool::ALL {
                let dir = home.pool_dir(pool);
                if dir.is_dir() {
                    usages.push(
                        slots::usage(&dir)
                            .with_context(|| format!("read {} pool usage", pool.name()))?,
                    );
                }
            }
            // Builds waiting for disk space (phase 06): records only.
            let space = home.slots_dir().join("space");
            if space.is_dir() {
                usages.push(slots::usage(&space).context("read the space waiters")?);
            }
            if json {
                println!("{}", serde_json::to_string_pretty(&usages)?);
            } else {
                for usage in &usages {
                    println!(
                        "{}: {}/{} held, {} waiting",
                        escape_controls(&usage.pool),
                        usage.held.len(),
                        usage.capacity,
                        usage.waiting.len()
                    );
                    if let Some(index) = usage.check_slot {
                        println!("  check_slot={index}");
                    }
                    for held in &usage.held {
                        match &held.entry {
                            Some(entry) => {
                                let draining = if held.draining { " (draining)" } else { "" };
                                let shim = match held.shim {
                                    slots::Life::Running => "",
                                    slots::Life::Ended => " (ferric gone)",
                                    slots::Life::Unknown => " (ferric can't be inspected)",
                                };
                                println!(
                                    "  slot {}: pid {}{} {} in {} for {}{}",
                                    held.slot,
                                    entry.pid,
                                    shim,
                                    escape_controls(&entry.command),
                                    escape_controls(&entry.cwd),
                                    age(entry.since),
                                    draining
                                );
                                let state = |life: Option<slots::Life>| match life {
                                    Some(slots::Life::Running) => "running",
                                    Some(slots::Life::Ended) => "gone",
                                    Some(slots::Life::Unknown) => "unknown",
                                    None => "not started",
                                };
                                if entry.child_pid > 0 || entry.holder.pid > 0 {
                                    println!(
                                        "    build pid {} ({}), holder pid {} ({})",
                                        entry.child_pid,
                                        state(held.build),
                                        entry.holder.pid,
                                        match held.holder_verified {
                                            Some(true) => "verified",
                                            Some(false) => "not verified",
                                            None => "none",
                                        }
                                    );
                                }
                                // The hint matches what `--release` accepts.
                                if held.shim == slots::Life::Ended {
                                    match (held.build, held.holder_verified) {
                                        (None | Some(slots::Life::Ended), Some(true)) => println!(
                                            "    orphaned: free it with `ferric slots --release {} {}`",
                                            escape_controls(&usage.pool),
                                            held.slot
                                        ),
                                        (Some(slots::Life::Running), _) => println!(
                                            "    its holder keeps it until the build ends: end pid {} to free it",
                                            entry.child_pid
                                        ),
                                        (Some(slots::Life::Unknown), _) => println!(
                                            "    its build (pid {}) can't be inspected, so it may still run",
                                            entry.child_pid
                                        ),
                                        _ => println!(
                                            "    its holder can't be verified: end the processes holding it"
                                        ),
                                    }
                                }
                            }
                            None => println!("  slot {}: held (no record)", held.slot),
                        }
                    }
                    for (slot, claim) in &usage.claims {
                        println!(
                            "  slot {slot}: nested build pid {} {} in {} for {}",
                            claim.pid,
                            escape_controls(&claim.command),
                            escape_controls(&claim.cwd),
                            age(claim.since)
                        );
                    }
                    for waiter in &usage.waiting {
                        println!(
                            "  waiting: pid {} {} in {} for {}",
                            waiter.pid,
                            escape_controls(&waiter.command),
                            escape_controls(&waiter.cwd),
                            age(waiter.since)
                        );
                    }
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Targets {
            action: Some(TargetsAction::Forget { target }),
            ..
        } => {
            if target::forget(home, &target)? {
                println!("forgot the registration of {}", escape_path(&target));
            } else {
                println!("{} has no registration", escape_path(&target));
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Targets {
            json: parent_json,
            action: Some(TargetsAction::Lease { json, target }),
        } => target_lease_read_only(home, &target, parent_json || json),
        Command::Targets { json, action: None } => targets(home, cfg, json),
        Command::Leases { json, target } => target_lease_read_only(home, &target, json),
        Command::Seeds { json } => seeds(home, json),
        Command::Flakes { json, since } => flakes(home, json, since.as_deref()),
        Command::Prewarm {
            worktree,
            force,
            status,
            json,
            wait,
            repo,
            timeout,
            cargo,
        } => {
            if status {
                crate::prewarm::status(home, json)
            } else if wait {
                crate::prewarm::wait(
                    home,
                    cfg,
                    repo.as_deref(),
                    std::time::Duration::from_secs(timeout.unwrap_or(3600)),
                )
            } else {
                crate::prewarm::run(home, cfg, worktree.as_deref(), force, cargo)
            }
        }
        Command::Prune {
            apply,
            target,
            delete,
            incremental,
            json,
        } => {
            // Its probes (`kache gc`) must stay waitable.
            let _ = crate::launch::make_children_waitable();
            let options = crate::prune::Options {
                target,
                delete,
                incremental,
            };
            // A paced pass holds the machine-wide sweep lock, as the
            // background sweep does: one writer of the day's record.
            // The opt-in first: without it, nothing is locked (the typed
            // error, as `prune::run` gives it).
            if incremental && apply && !cfg.prune.incremental_delete {
                return Err(anyhow::Error::new(crate::prune::DeleteOff));
            }
            let _sweep_lock = if incremental && apply {
                let Some(lock) = crate::sweep::lock(home)? else {
                    anyhow::bail!(
                        "another incremental sweep runs (it holds prune-sweep.lock): \
                         try again when it ends"
                    );
                };
                Some(lock)
            } else {
                None
            };
            let gc = || {
                let deadline = std::time::Instant::now() + std::time::Duration::from_secs(300);
                match crate::kachecli::gc(home, cfg, deadline) {
                    Ok(figures) => serde_json::to_value(figures).ok(),
                    Err(error) => Some(serde_json::json!({ "error": error.to_string() })),
                }
            };
            crate::prune::run(home, cfg, &options, apply, json, &in_use, &gc)
        }
        Command::TestSpawnSuspended {
            exec,
            program,
            args,
        } => spawn_suspended(exec, &program, &args),
        Command::Scanmon { action } => {
            let done = match action {
                ScanmonAction::Run => crate::scanmon::run(home).map(|()| true),
                ScanmonAction::Start => crate::scanmon::start(home).map(|()| true),
                ScanmonAction::Stop { wait } => crate::scanmon::stop(home, wait).map(|()| true),
                ScanmonAction::Status { json } => crate::scanmon::status(home, json),
            };
            Ok(match done {
                Ok(true) => ExitCode::SUCCESS,
                Ok(false) => ExitCode::from(1),
                Err(failure) => {
                    eprintln!("ferric: {}", escape_controls(&failure.to_string()));
                    ExitCode::from(failure.code())
                }
            })
        }
        Command::Space { json, path } => {
            let cwd = std::env::current_dir().context("read the current directory")?;
            // A relative path is from the current directory (so a missing
            // one maps to its nearest existing ancestor there, never `/`).
            let path = path.map_or_else(|| cwd.clone(), |path| cwd.join(path));
            let free = crate::space::free_bytes(&path)
                .with_context(|| format!("read the free space at {}", path.display()))?;
            let floors = &cfg.floors;
            let level = crate::space::decide(free, floors, false);
            let cold = crate::space::decide(free, floors, true);
            let off = crate::space::overridden();
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "path": path,
                        "volume": crate::space::existing_ancestor(&path)?,
                        "free": free,
                        "level": level,
                        "cold_level": cold,
                        "floors": {
                            "soft_gib": floors.soft_gib,
                            "hard_gib": floors.hard_gib,
                            "refuse_gib": floors.refuse_gib,
                            "cold_reserve_gib": floors.cold_reserve_gib,
                            "wait_max_s": floors.wait_max_s,
                        },
                        "override": off,
                    }))?
                );
            } else {
                println!(
                    "{}: {:.1} GiB free: {} (a cold build: {}){}",
                    escape_path(&path),
                    free as f64 / f64::from(1u32 << 30),
                    level.name(),
                    cold.name(),
                    if off {
                        " (floors off: FERRIC_SPACE_FLOORS=off)"
                    } else {
                        ""
                    }
                );
                println!(
                    "floors: soft {} GiB, hard {} GiB, refuse {} GiB, cold reserve {} GiB, longest wait {} s",
                    floors.soft_gib,
                    floors.hard_gib,
                    floors.refuse_gib,
                    floors.cold_reserve_gib,
                    floors.wait_max_s
                );
            }
            Ok(ExitCode::SUCCESS)
        }
        Command::Report {
            json,
            refresh,
            target,
        } => {
            let hints = hints::load_for_prune(cfg);
            let resolved_target = target.as_deref().map(crate::report::resolve_target_key);
            let plans = match resolved_target.as_deref() {
                Some(exact) => crate::prune::plan_exact_target(home, cfg, hints.as_ref(), exact),
                None => {
                    crate::prune::plan(home, cfg, hints.as_ref(), &crate::prune::Options::default())
                }
            };
            let rows: Vec<crate::report::TargetRow> = plans
                .into_iter()
                .map(|plan| crate::report::TargetRow {
                    hint: hints
                        .as_ref()
                        .and_then(|h| h.find(&plan.worktree))
                        .map(|w| format!("{:?}", w.state).to_lowercase()),
                    managed: plan.managed.as_ref().map(|_| ()).map_err(Clone::clone),
                    planned_bytes: plan.bytes,
                    state: plan.state().to_owned(),
                    target_ids: plan.managed_ids(),
                    target: plan.target,
                    worktree: plan.worktree,
                })
                .collect();
            crate::report::run(home, cfg, &rows, json, refresh, resolved_target.as_deref())
        }
        Command::ReportRefresh => crate::report::refresh_worker(home, cfg),
        Command::PruneSweep => {
            // The off switches, read again with this worker's own config: a
            // switch turned off after the build started stops the sweep.
            if std::env::var_os(crate::sweep::WORKER_ENV).is_none_or(|v| v != "1") {
                anyhow::bail!(
                    "`ferric {}` is the background sweep, which the shim starts after a \
                     build; to delete by hand, run `ferric prune --incremental --apply`",
                    crate::sweep::SUBCOMMAND
                );
            }
            if !crate::sweep::enabled(cfg) {
                return Ok(ExitCode::SUCCESS);
            }
            let _ = crate::launch::make_children_waitable();
            // One step: the start is current, and the sweep lock is held.
            let reserved = std::env::var_os(crate::sweep::STAMP_ENV);
            let Some(_lock) =
                crate::sweep::decide(home, reserved.as_deref(), std::time::Duration::from_secs(2))?
            else {
                return Ok(ExitCode::SUCCESS);
            };
            crate::events::emit(home, "prune.sweep_claimed", serde_json::json!({}));
            // Deletion is opt-in ([prune] incremental_delete, off by
            // default): without it the worker only plans and reports.
            let apply = cfg.prune.incremental_delete;
            // Low disk priority too, not only CPU (nice 10): the hourly walk
            // must not slow builds. Only the plan-only pass:
            // the opt-in deletes keep their normal priority.
            if crate::sweep::throttles_io(apply) {
                crate::sweep::throttle_disk_io();
            }
            let options = crate::prune::Options {
                incremental: true,
                ..crate::prune::Options::default()
            };
            crate::prune::run(home, cfg, &options, apply, false, &in_use, &|| None)
        }
        Command::Hints { json } => match hints::load(cfg) {
            Ok(found) => {
                if json {
                    println!("{}", serde_json::to_string_pretty(&found)?);
                } else {
                    let fresh = if found.fresh(crate::events::now_ms()) {
                        "fresh"
                    } else {
                        "stale"
                    };
                    let complete = if found.complete {
                        "complete"
                    } else {
                        "incomplete"
                    };
                    println!(
                        "source: {} ({fresh}, {complete})",
                        escape_controls(&found.source)
                    );
                    for root in &found.roots {
                        println!("root: {}", escape_path(root));
                    }
                    for wt in &found.worktrees {
                        println!(
                            "  {:<10} {}",
                            format!("{:?}", wt.state).to_lowercase(),
                            escape_path(&wt.path)
                        );
                    }
                }
                Ok(ExitCode::SUCCESS)
            }
            Err(reason) => {
                if json {
                    println!("{}", serde_json::json!({ "error": reason }));
                } else {
                    println!("no hints: {}", escape_controls(&reason));
                }
                Ok(ExitCode::from(1))
            }
        },
        Command::Kache { args } => {
            kacheenv::check_config(home)?;
            let current_exe = std::env::current_exe().ok();
            let mut excluded = vec![cfg.kache.bin.as_path()];
            if let Some(current_exe) = current_exe.as_deref() {
                excluded.push(current_exe);
            }
            let real_cargo = resolve::real_cargo(
                std::env::var_os("PATH").as_deref(),
                std::env::var_os("FERRIC_REAL_CARGO").as_deref(),
                home,
                &excluded,
            )
            .ok();
            let status = kacheenv::kache_command(home, cfg, real_cargo.as_deref(), &args)
                .status()
                .context("start Kache")?;
            Ok(status
                .code()
                .and_then(|code| u8::try_from(code).ok())
                .map_or(ExitCode::from(exit::INTERNAL), ExitCode::from))
        }
    }
}

fn refuse_kache(args: &[OsString]) -> ExitCode {
    let shown = args
        .iter()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join(" ");
    eprintln!(
        "ferric: `kache {}` is not allowed. Allowed: stats, gc, explain (with read-only options only), daemon start|stop|status, --version",
        escape_controls(&shown)
    );
    ExitCode::from(exit::USAGE)
}

fn report_error(error: anyhow::Error) -> ExitCode {
    use std::io::Write as _;
    let _ = writeln!(
        std::io::stderr().lock(),
        "ferric: {}",
        escape_controls(&format!("{error:#}"))
    );
    ExitCode::from(exit::INTERNAL)
}

fn age(since: u64) -> String {
    let elapsed = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |now| now.as_secs().saturating_sub(since));
    if elapsed < 60 {
        format!("{elapsed}s")
    } else if elapsed < 3_600 {
        format!("{}m{}s", elapsed / 60, elapsed % 60)
    } else if elapsed < 86_400 {
        format!("{}h{}m", elapsed / 3_600, (elapsed % 3_600) / 60)
    } else {
        format!("{}d{}h", elapsed / 86_400, (elapsed % 86_400) / 3_600)
    }
}

/// The last 50 `seed.outcome` events.
/// The prune's in-use probe: [`crate::procscan::in_use`], described.
fn in_use(roots: &[&std::path::Path], cwds: bool) -> std::io::Result<Option<String>> {
    Ok(
        crate::procscan::in_use(roots, cwds)?.map(|found| match found {
            crate::procscan::Use::Executable { pid, path } => {
                format!("process {pid} runs {}", path.display())
            }
            crate::procscan::Use::Cwd { pid, path } => {
                format!("process {pid} works in {}", path.display())
            }
            crate::procscan::Use::Uninspectable { pid, error } => {
                format!("process {pid} can't be inspected: {error}")
            }
        }),
    )
}

fn seeds(home: &Home, json: bool) -> anyhow::Result<ExitCode> {
    let text = std::fs::read_to_string(home.events_path()).unwrap_or_default();
    let outcomes: Vec<serde_json::Value> = text
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|event| {
            event.get("kind").and_then(serde_json::Value::as_str) == Some("seed.outcome")
        })
        .collect();
    let recent = &outcomes[outcomes.len().saturating_sub(50)..];
    if json {
        println!("{}", serde_json::to_string_pretty(recent)?);
        return Ok(ExitCode::SUCCESS);
    }
    if recent.is_empty() {
        println!("no seeding outcomes recorded");
    }
    for event in recent {
        let field = |key: &str| {
            event.get(key).map_or_else(String::new, |v| {
                v.as_str().map_or_else(|| v.to_string(), str::to_owned)
            })
        };
        let mut line = format!("{} {}", field("outcome"), field("target"));
        if event.get("units").is_some() {
            line.push_str(&format!(
                " ({} units from {})",
                field("units"),
                field("donor")
            ));
        }
        line.push_str(&format!(" waited {} ms", field("waited_ms")));
        println!("{}", escape_controls(&line));
    }
    Ok(ExitCode::SUCCESS)
}

fn flakes(home: &Home, json: bool, since: Option<&str>) -> anyhow::Result<ExitCode> {
    let since_ms = match since {
        Some(age) => crate::events::now_ms().saturating_sub(crate::flaky::parse_age(age)?),
        None => 0,
    };
    let text = std::fs::read_to_string(home.events_path()).unwrap_or_default();
    let rows = crate::flaky::summarize(&text, since_ms);
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(ExitCode::SUCCESS);
    }
    if rows.is_empty() {
        println!("no flaky-test reruns recorded");
    }
    for row in &rows {
        println!(
            "{}::{}: {} failure(s), {} passed on rerun, {} failed every rerun ({} reruns; last {} ago)",
            escape_controls(&row.package),
            escape_controls(&row.name),
            row.failures,
            row.passed,
            row.failed,
            row.reruns,
            age(row.last_ms / 1000)
        );
    }
    Ok(ExitCode::SUCCESS)
}

/// `ferric targets` actions.
#[derive(Debug, clap::Subcommand)]
pub enum TargetsAction {
    /// Drop a target's registration: the way out of a `shared` refusal whose
    /// recorded worktree ferric can't prove stale. The next build records it
    /// again for its own worktree.
    Forget {
        /// The target directory.
        target: std::path::PathBuf,
    },
    /// Probe target leases without creating or changing files. Advisory only:
    /// free and no_record mean that ferric found no live holder. Damaged or
    /// missing ferric metadata can hide a holder. Never delete on this report
    /// alone.
    Lease {
        /// Print JSON.
        #[arg(long)]
        json: bool,
        /// The target directory path to check.
        target: std::path::PathBuf,
    },
}

/// One row of `ferric targets`.
#[derive(serde::Serialize)]
struct TargetRow {
    #[serde(flatten)]
    entry: target::Entry,
    /// The worktree's hint state, when hints are available.
    hint: Option<hints::State>,
    /// The target directory is gone.
    missing: bool,
    /// Its marker names another path (moved or copied).
    marker_mismatch: bool,
}

fn targets(home: &Home, cfg: &Config, json: bool) -> anyhow::Result<ExitCode> {
    let found = hints::load(cfg).ok();
    let rows: Vec<TargetRow> = target::list(home)
        .into_iter()
        .map(|entry| {
            let hint = found
                .as_ref()
                .and_then(|h| h.find(&entry.worktree))
                .map(|w| w.state);
            let missing = !entry.target.exists();
            let marker_mismatch = !missing
                && !matches!(target::read_marker(&entry.target), Ok(Some(m)) if m.target == entry.target);
            TargetRow { entry, hint, missing, marker_mismatch }
        })
        .collect();
    if json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(ExitCode::SUCCESS);
    }
    if rows.is_empty() {
        println!(
            "no targets recorded under {}",
            escape_path(&home.targets_dir())
        );
    }
    for row in &rows {
        let e = &row.entry;
        let mut flags = Vec::new();
        if row.missing {
            flags.push("missing");
        }
        if row.marker_mismatch {
            flags.push("marker-mismatch");
        }
        if e.main_worktree {
            flags.push("main-checkout");
        }
        if !e.standard {
            flags.push("nonstandard");
        }
        let hint = row
            .hint
            .map_or_else(|| "-".to_owned(), |s| format!("{s:?}").to_lowercase());
        println!(
            "{}  hint={hint}  last={} ({})  {}",
            escape_path(&e.target),
            age(e.last_used_ms / 1000),
            escape_controls(&e.last_command),
            flags.join(",")
        );
        println!(
            "    worktree {}  repo {}",
            escape_path(&e.worktree),
            e.repo
                .as_deref()
                .map_or_else(|| "-".to_owned(), escape_path)
        );
    }
    Ok(ExitCode::SUCCESS)
}

fn probe_exit(states: impl IntoIterator<Item = crate::lease::ProbeState>) -> ExitCode {
    use crate::lease::ProbeState;
    if states
        .into_iter()
        .any(|state| matches!(state, ProbeState::Busy | ProbeState::Unknown))
    {
        ExitCode::from(exit::PROBE_BUSY_OR_UNKNOWN)
    } else {
        ExitCode::SUCCESS
    }
}

fn slots_read_only(home: &Home, json: bool) -> anyhow::Result<ExitCode> {
    let mut pools = Vec::with_capacity(Pool::ALL.len() + 1);
    for pool in Pool::ALL {
        pools.push(slots::read_only(&home.pool_dir(pool)));
    }
    let space = slots::read_only_wait_queue(&home.slots_dir().join("space"));
    if space.state != crate::lease::ProbeState::NoRecord
        || space.ledger != crate::lease::ProbeState::NoRecord
        || space.ledger_file != Some(slots::FilePresence::Absent)
    {
        pools.push(space);
    }
    let code = probe_exit(pools.iter().flat_map(|pool| [pool.state, pool.ledger]));
    if json {
        println!("{}", serde_json::to_string_pretty(&pools)?);
        return Ok(code);
    }
    println!(
        "note: ferric samples each lock as it reads it. The combined report is not an atomic snapshot. File locks do not prove holder identities."
    );
    for pool in &pools {
        let cap = pool
            .capacity
            .map_or_else(|| "-".to_owned(), |value| value.to_string());
        let ledger_file = pool.ledger_file.map_or_else(String::new, |presence| {
            format!(" ledger_file={}", presence.label())
        });
        println!(
            "{}: state={} capacity={} ledger={}{}",
            escape_controls(&pool.pool),
            pool.state.label(),
            cap,
            pool.ledger.label(),
            ledger_file
        );
        if let Some(index) = pool.check_slot {
            println!("  check_slot={index}");
        }
        if let Some(detail) = &pool.detail {
            println!("  detail: {}", escape_controls(detail));
        }
        for slot in &pool.slots {
            let draining = if slot.draining { " draining" } else { "" };
            let extra = describe_record_or_detail(
                slot.state,
                slot.record_state,
                slot.record.as_ref(),
                slot.detail.as_deref(),
                false,
            );
            println!(
                "  slot {}: {}{}{}",
                slot.slot,
                slot.state.label(),
                draining,
                extra
            );
        }
        for claim in &pool.claims {
            let extra = describe_record_or_detail(
                claim.state,
                claim.record_state,
                claim.record.as_ref(),
                claim.detail.as_deref(),
                true,
            );
            println!(
                "  claim {} (slot {}): {}{}",
                escape_controls(&claim.name),
                claim.slot,
                claim.state.label(),
                extra
            );
        }
        for waiter in &pool.waiters {
            let extra = describe_record_or_detail(
                waiter.state,
                waiter.record_state,
                waiter.record.as_ref(),
                waiter.detail.as_deref(),
                true,
            );
            println!(
                "  waiter {}: {}{}",
                escape_controls(&waiter.name),
                waiter.state.label(),
                extra
            );
        }
    }
    Ok(code)
}

fn describe_record_or_detail(
    state: crate::lease::ProbeState,
    record_state: Option<slots::RecordState>,
    record: Option<&slots::Entry>,
    detail: Option<&str>,
    stale_note: bool,
) -> String {
    match state {
        crate::lease::ProbeState::Busy => match (record_state, record) {
            (Some(slots::RecordState::Valid), Some(entry)) => format!(
                " (recorded pid {} {} in {} for {})",
                entry.pid,
                escape_controls(&entry.command),
                escape_controls(&entry.cwd),
                age(entry.since)
            ),
            (Some(slots::RecordState::NoRecord), _) => " (no record)".to_owned(),
            (Some(slots::RecordState::Legacy), _) => " (legacy record)".to_owned(),
            (Some(slots::RecordState::Unknown), _) => " (unreadable record)".to_owned(),
            _ => String::new(),
        },
        crate::lease::ProbeState::Free if stale_note => " (stale record kept)".to_owned(),
        crate::lease::ProbeState::NoRecord | crate::lease::ProbeState::Unknown => {
            detail.map_or_else(String::new, |text| format!(" ({})", escape_controls(text)))
        }
        crate::lease::ProbeState::Free => String::new(),
    }
}

fn report_unknown_lease_json(target: &std::path::Path, detail: String) -> ExitCode {
    use std::io::Write as _;
    let probe = crate::lease::LeaseProbe::unknown(target, detail);
    let write_res = serde_json::to_string_pretty(&probe)
        .map_err(anyhow::Error::from)
        .and_then(|json| Ok(writeln!(std::io::stdout().lock(), "{json}")?));
    match write_res {
        Ok(()) => probe_exit([probe.state]),
        Err(error) => report_error(error),
    }
}

fn target_lease_read_only(
    home: &Home,
    target: &std::path::Path,
    json: bool,
) -> anyhow::Result<ExitCode> {
    let probe = crate::lease::probe_path(home, target);
    if json {
        println!("{}", serde_json::to_string_pretty(&probe)?);
    } else {
        println!("target: {}", escape_path(&probe.requested_path));
        if let Some(resolved) = &probe.resolved_path {
            println!("resolved: {}", escape_path(resolved));
        }
        if let Some(id) = &probe.target_id {
            println!("id: {}", escape_controls(id));
        }
        if let Some(lease_path) = &probe.lease_path {
            println!("lease: {}", escape_path(lease_path));
        }
        println!("state: {}", probe.state.label());
        println!("exact_state: {}", probe.exact_state.label());
        for overlap in &probe.overlapping {
            let extra = overlap
                .detail
                .as_deref()
                .map_or_else(String::new, |text| format!(" ({})", escape_controls(text)));
            println!(
                "overlap: {} id={} state={}{}",
                escape_path(&overlap.target),
                escape_controls(&overlap.target_id),
                overlap.state.label(),
                extra
            );
        }
        if let Some(detail) = &probe.detail {
            println!("detail: {}", escape_controls(detail));
        }
        println!("note: {}", escape_controls(&probe.advisory));
    }
    Ok(probe_exit([probe.state]))
}

/// `ferric __test-spawn-suspended` (debug builds, macOS only).
fn spawn_suspended(
    exec: bool,
    program: &std::path::Path,
    args: &[std::ffi::OsString],
) -> anyhow::Result<ExitCode> {
    #[cfg(all(debug_assertions, target_os = "macos"))]
    {
        use std::os::unix::ffi::OsStrExt as _;
        const START_SUSPENDED: libc::c_short = 0x0080;
        const SETEXEC: libc::c_short = 0x0040;
        let path = std::ffi::CString::new(program.as_os_str().as_bytes())?;
        let mut argv: Vec<std::ffi::CString> = vec![path.clone()];
        for arg in args {
            argv.push(std::ffi::CString::new(arg.as_bytes())?);
        }
        let mut pointers: Vec<*mut libc::c_char> =
            argv.iter().map(|a| a.as_ptr().cast_mut()).collect();
        pointers.push(std::ptr::null_mut());
        unsafe extern "C" {
            static environ: *const *mut libc::c_char;
        }
        // SAFETY: a zeroed attribute set is initialized by posix_spawnattr_init.
        let mut attr: libc::posix_spawnattr_t = unsafe { std::mem::zeroed() };
        let mut pid: libc::pid_t = 0;
        // SAFETY: valid pointers, NUL-terminated argv and the process's environ.
        let rc = unsafe {
            libc::posix_spawnattr_init(&mut attr);
            libc::posix_spawnattr_setflags(
                &mut attr,
                START_SUSPENDED | if exec { SETEXEC } else { 0 },
            );
            libc::posix_spawn(
                &mut pid,
                path.as_ptr(),
                std::ptr::null(),
                &attr,
                pointers.as_ptr(),
                environ.cast(),
            )
        };
        anyhow::ensure!(
            rc == 0,
            "posix_spawn failed: {}",
            std::io::Error::from_raw_os_error(rc)
        );
        let mut status = 0;
        // SAFETY: our own child.
        unsafe { libc::waitpid(pid, &mut status, 0) };
        let code = if libc::WIFSIGNALED(status) {
            128 + libc::WTERMSIG(status)
        } else {
            libc::WEXITSTATUS(status)
        };
        return Ok(ExitCode::from(u8::try_from(code).unwrap_or(1)));
    }
    #[allow(unreachable_code)]
    {
        let _ = (exec, program, args);
        anyhow::bail!("__test-spawn-suspended is a debug-build test helper on macOS")
    }
}
