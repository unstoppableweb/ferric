<p align="center"><img alt="ferric logo" src="docs/assets/ferric.png" width="200"></p>

# ferric

ferric is a `cargo` shim and a small CLI for shared build machines. It limits
concurrent Rust builds, checks free disk space, and manages build output in git
worktrees. It works with or without the optional Kache build cache.

The free-space floor is a check at admission time, not a reservation:
concurrent builds can see the same free space and can still fill the disk.

> **Experimental early software.** This project is under active development and is not ready for production use. Interfaces, data formats and behavior can change without notice, and a release can contain bugs that lose data. Use it at your own risk.

## Install

Use Rust 1.89 or later on macOS or Linux. Install from source:

```sh
git clone https://github.com/unstoppableweb/ferric.git
cd ferric
CARGO_BUILD_JOBS=8 cargo install --path . --root ~/.ferric-install
```

## Quick start

```sh
~/.ferric-install/bin/ferric setup
eval "$(~/.ferric-install/bin/ferric env)"
ferric doctor
```

Run `cargo` as usual in this shell. Enable ferric separately in each shell, CI
job, or agent harness. Do not add ferric to a login `PATH`, a Cargo config file,
or a shell startup file.

## Main commands

| Command | Use |
|---|---|
| `ferric doctor` | Check the setup. |
| `ferric slots` | Show builds that hold or wait for slots. |
| `ferric space` | Show free space and the build thresholds. |
| `ferric targets` | List registered build targets. |
| `ferric prune` | Prints a plan and deletes nothing. Removal is turned off in this version. |
| `ferric report` | Show disk use for targets and the Kache store. |

## Learn more

- [Operations](docs/operations.md): Kache setup, upgrades, commands, and issue reports.
- [Build shim](docs/shim.md): slots, seeding, space checks, cancellation, and test reruns.
- [Targets and hints](docs/targets.md): target paths, registration, and worktree hints.
- [Pruning](docs/pruning.md): plan-only pruning, incremental sweep planning, target leases, and clearing held records from older versions.
- [macOS monitors](docs/watchdogs.md): scan monitoring and the dyld watchdog.

Before you upgrade across a change to the prune record, run the cutover check in [Upgrade ferric](docs/operations.md#upgrade-ferric).

See [Contributing](CONTRIBUTING.md) and the [security policy](SECURITY.md).
ferric uses the [MIT license](LICENSE).
