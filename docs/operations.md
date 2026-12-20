# Installation and operations reference

## Status

- ferric is [experimental](../README.md). The project has no releases and does not publish the crate (`publish = false`).
- The main platform is macOS on Apple silicon. CI builds ferric and runs tests on Linux.
- `ferric prune --apply`, the [scan monitor](watchdogs.md#the-scan-monitor), and the [dyld watchdog](watchdogs.md#the-dyld-watchdog) run only on macOS.
- `ferric prune` runs in preview mode unless you specify `--apply`. The [incremental sweep](pruning.md#the-incremental-sweep) deletes nothing unless you set `[prune] incremental_delete = true`.

## Build and install

You need Rust 1.89 or later (`rust-version` in `Cargo.toml`) on macOS or Linux.

```sh
git clone https://github.com/unstoppableweb/ferric.git
cd ferric
export CARGO_BUILD_JOBS=8   # the project's build limit
cargo build --release
cargo test
```

## Opt-in only

Do not add ferric to a login `PATH`, a Cargo config file, or a shell startup file.
Enable ferric separately in each shell, CI job, or agent harness.

```sh
CARGO_BUILD_JOBS=8 cargo install --path . --root ~/.ferric-install
~/.ferric-install/bin/ferric setup
eval "$(~/.ferric-install/bin/ferric env)"
ferric doctor
```

You can use a different installation directory. `ferric setup` creates `~/.ferric` unless you set `$FERRIC_HOME`.
It links `bin/ferric` next to the Cargo shim. `eval` sets `PATH`, `FERRIC_HOME`, and `CARGO_BUILD_JOBS` for this shell only.

## Optional check slot

Stop new launches. Drain all shims, waiters, claims and holders.
Use the same home and binary in all shells. Start with a Build
capacity of 1 to 4. Confirm that all pools and queues are free.

```sh
ferric slots --read-only --json
ferric setup --check-slot
ferric slots --json
ferric doctor
```

Confirm `capacity=4` and `check_slot=3` before you resume launches.
Format 2 binaries refuse admission and resize in this Build pool.
Do not rewrite the format marker. Use a separate home to downgrade.

## Optional Kache setup

Kache is a cache that shares build output between worktrees. Without Kache, ferric still provides slots, free-space floors, target leases, and the recursion guard.
ferric does not install Kache. ferric uses environment variables to enable Kache. It never runs `kache init`.

1. Build Kache v2.0.0 from commit `e465eff`. Use the Rust version that Kache requires.
2. Install `kache` and `kache-engine` in the same directory.
3. Run `ferric setup --kache-bin /path/to/kache`. This writes the config that the qualification run for `e465eff` recommended.
4. Run `eval "$(ferric env --kache)"`.
5. Run `ferric doctor` again. It checks the Kache version only when you enable Kache. It checks the version string, not the commit.
6. If `ferric doctor` reports no failures, run `ferric kache daemon start` once.

## Upgrading and switching

### Upgrade ferric

A release can change the pool format or the holder protocol. Use an idle machine for the upgrade.

Outside cutover, unpaced recovery verifies that all claimed copies, their asides and their private names are absent. Only then can it clear the trim claim or restore a `trimming` record for the unclaimed items. Neither action deletes data. Whole-target claims stay on hold. During cutover, every pending record blocks the upgrade, including a claim that normal recovery can clear.

1. Stop all builds. Stop shells, harnesses, and agents that can start builds. Keep them stopped until step 6.
   Check that `ferric slots --json` shows no `held`, `claims`, or `waiting` entries in any pool.
   Wait for the background prune sweep to end. `pgrep -fl 'ferric prune-sweep'` must show nothing.
   The sweep starts in its own session after a heavy build. It uses the config it started with. Empty pools do not show whether the sweep ended.
2. **Check the prune records (the cutover gate).** Do this only when every registry writer is stopped: no build, no background sweep, and no foreground `ferric prune --apply` (wait until `pgrep -fl 'ferric prune'` shows nothing). Copy the new binary next to the installed file (for example `ferric.new`, as in step 3), but do not rename it yet. Read each registry file, `$FERRIC_HOME/targets/<id>.json`, by the kind of its pending record, `pending.kind`, never by the top-level `state` (a build sets `state` back to `active` and keeps `pending`). Run: `[ -d "$FERRIC_HOME/targets" ] || echo "BLOCKS: no registry directory"; n=0; for f in "$FERRIC_HOME"/targets/*.json; do [ -e "$f" ] || continue; n=$((n+1)); jq -e '.pending == null' "$f" >/dev/null || echo "BLOCKS: $f"; done; echo "files: $n"; echo "decoded: $(<path of ferric.new> targets --json | jq length)"`. It must print no `BLOCKS` line, and `files` and `decoded` must be equal (the new binary lists only a file that it can decode as a registration, so a file that is JSON but not a registration shows as a difference; a `files` of 0 on a machine that has built anything means a wrong `$FERRIC_HOME`). A file with a pending record (`trimming`, `sweeping`, `deleting`, `claiming`, or any other kind), a file that `jq` cannot read, and a file that is not decoded BLOCK the upgrade until each one is resolved. For a `claiming` record, do not put back, move, or delete any aside or copy named in the record by hand; keep the upgrade or downgrade blocked while any `claiming` record remains. The v2 trim claim name does not prevent an older writer from acting on the record. Stop all writers regardless of the claim name. For other pending records, reconcile only what you can identify: put back or delete an aside that the record names only when you can tell what it holds; a record that cannot establish what an aside is stays untouched, and the upgrade stays blocked. Never move an unreadable or undecodable file out of `targets/` by hand, because it may hold a `claiming` record and moving it would drop it from this inventory; keep the upgrade or downgrade blocked until the file is identified. After any manual reconciliation, run the whole check again from the start. Never hand such a record to automatic recovery: from this check until step 3 is done, run no `ferric prune --apply`. A `trimming` record from a build before the record model below can't be told from a verified one, and recovery would finish it.
3. Use `readlink "$FERRIC_HOME/bin/cargo"` to identify the installed binary. `ferric setup` links `bin/cargo` and `bin/ferric` to it.
   Copy the new binary to a new file, such as `ferric.new`, in the installed binary's directory.
   Rename the new file over the installed binary (`mv -f ferric.new ferric`).
   Do not rename over the links in `$FERRIC_HOME/bin`. If you replace a link, the `cargo` shim keeps using the old binary.
   Check that `readlink "$FERRIC_HOME/bin/cargo"` still names the installed file.
   Do the same with `readlink "$FERRIC_HOME/bin/ferric"`, unless `bin/ferric` is itself the installed binary.
   Do not copy over the installed binary. On arm64 macOS, an in-place change to a signed binary can kill processes that use it.
   Do not remove the installed binary before you copy the new one. A shim that starts during that gap exits 70.
4. Add new keys to `config.toml` only after you replace the binary.
   An older binary rejects unknown keys. That rejection causes each shim to exit 70.
5. Run `ferric doctor`. Check that it reports no failures.
6. Start builds again.

### Downgrade limits

ferric does not support downgrades. An older binary refuses a pool with a newer format and does not rewrite it.
It can reject new config keys. If you rebuild the pools, their sizes return to the defaults. Open an issue before you try a downgrade.

The first public release (`6d628cb`) reads `sweeping` records and leaves their asides alone during recovery.
When a build rewrites the registration, it keeps `sweeping` but drops fields it does not know, such as `held` and `causes`.
An unknown kind such as `claiming` prevents that release from decoding the entire registration. A build can then overwrite it and lose the pending record.
Run the same inventory first: no registration may hold a pending record or be unreadable. Disabling incremental deletion alone does not make a downgrade safe.

### Cutover contract for the record model

(1) On an upgrade to a build with this change, the check in step 2 of "Upgrade ferric" above must pass: read `pending.kind` in every registration file (not the top-level `state`, which a build resets to `active`). A `trimming` record from an older build can't be told from a verified W2 record, and recovery would finish it. The `.ferric-claim-v2-<16 hex>` name indicates that a writer held the trim removal lock at publication. It does not establish the history of the claim. Outside cutover, trim claim recovery checks for verified absence regardless of the name. Any pending record, and any registration that can't be read, blocks the cutover until it is resolved as step 2 above describes (never put back, move, or delete a `claiming` aside or copy by hand, and never move an unreadable or undecodable file out of `targets/`). It is never handed to automatic recovery. (2) The same inventory comes before an incompatible downgrade, and before a reader that can't keep `sweeping` records runs: no pending record and no unreadable registration may exist; an older binary also runs with `incremental_delete = false` while any `sweeping` record exists. (3) The change that keeps a registration that a build can't decode (it never overwrites one) merges before any cutover step, and before `incremental_delete` is turned on. `incremental_delete` stays `false`; an ordinary `ferric prune --apply` deletes aged data today, and this contract does not change that.

### Switch from another build-slot guard

ferric does not use another guard's slot pools. If both guards admit builds, both limits apply independently on the same machine.

1. Stop all builds. Stop everything that can start a build.
2. Change `PATH` in each shell and harness. Remove the other guard's directory. Do not move it after ferric's directory.
   ferric runs the first `cargo` on `PATH` outside its own shim directories. If that is another guard, the other guard then runs the build.
3. Remove any export of `CARGO` from each shell and harness. A direct `cargo-clippy` command runs `$CARGO` when it is set. That bypasses ferric.
4. Run `ferric doctor`. Check that the real Cargo path names Cargo itself, such as `~/.cargo/bin/cargo`.
5. In each shell and harness, check that `command -v cargo` shows `$FERRIC_HOME/bin/cargo`.
   Check that `echo "${CARGO-unset}"` shows `unset`.
6. Start builds again.

## Reporting issues

- Report bugs and feature requests in [GitHub issues](https://github.com/unstoppableweb/ferric/issues). Include your OS, `ferric --version`, the command you ran, and the output of `ferric doctor --json`.
- Read the command and output before you post them. Remove tokens, passwords, and other secrets. Check environment variables and command-line URLs for secrets. Remove any paths, names, and other values you want to keep private.
- Do not report security problems in public. See the [security policy](../SECURITY.md).
- To contribute, see [Contributing](../CONTRIBUTING.md).

## Commands

| Command | What it does |
|---|---|
| `ferric setup [--slots N] [--kache-bin P]` | Creates `$FERRIC_HOME` (default `~/.ferric`). It creates `bin/cargo`, the slot pools, and Kache's config, store, and shim there. `bin/cargo` is a symlink. It writes nothing outside `$FERRIC_HOME`. |
| `ferric env [--shell sh\|fish] [--kache]` | Prints the opt-in environment. |
| `ferric doctor [--json]` | Checks the layout, the real Cargo, Kache's version and config safety, traces of `kache init`, and login files. It does not write. |
| `ferric slots [--json] [--resize POOL N]` | Shows holders and waiters in `build`, `cold`, and `seed`. It shows the build and holder process for each slot holder, and whether both still run. |
| `ferric space [--json] [--path P]` | Shows free space on a volume. It lists the floors and the level for warm and cold builds. |
| `ferric slots --release POOL SLOT` | Frees an [orphaned slot](shim.md#orphaned-slots). The slot has a live holder but no shim or build. |
| `ferric scanmon run\|start\|stop [--wait S]\|status [--json]` | Controls the optional macOS [scan monitor](watchdogs.md#the-scan-monitor). |
| `ferric targets [--json]` | Lists targets that ferric served with their worktree, repo, last use, and hint state. It shows the flags missing, marker-mismatch, main-checkout, and nonstandard. |
| `ferric targets forget <T>` | Removes a target's registration to clear a `shared` refusal. |
| `ferric seeds [--json]` | Shows recent seeding outcomes, newest last. Examples are `seeded`, `lost`, and `no_eligible_donor`. |
| `ferric flakes [--json] [--since AGE]` | Lists [reruns](shim.md#flaky-tests) for each known flaky test (phase 08). |
| `ferric prewarm [--worktree DIR] [--force] [-- <cargo args>]` | [Warms Kache's store](shim.md#pre-warm) in one worktree before builds start in many worktrees. |
| `ferric prewarm --status [--json]` | Shows the pre-warm records. |
| `ferric prewarm --wait [--repo DIR] [--timeout S]` | Exits 0 when the repo is ready to build in many worktrees now. It exits 1 on timeout. |
| `ferric prune [--json] [--apply] [--target T [--delete]]` | Shows the [plan](pruning.md#pruning) for each registered target: delete, trim, or no action, with byte counts. Use `--apply` to execute the plan. |
| `ferric report [--json] [--refresh] [--target T]` | Shows Kache store and volume figures. For each target, it shows managed status, hint state, planned bytes, and Kache's reclaimable bytes. `--refresh` starts a new `kache clean --dry-run` in the background. `--target T` narrows the report to one target and runs a bounded foreground APFS private-bytes scan when `T` is managed. This estimate stays separate from `planned_bytes` and Kache `reclaimable_bytes`. The scan samples the target over time, so it cannot detect a change after an entry's final check. It cannot say how much space deletion will free, including when clones share data within the target. Non-APFS volumes, incomplete scans, and Linux return `unknown`. In `--json` output, a target path that is not valid UTF-8 shows each invalid byte as `\xHH` and each backslash as `\\`. A valid UTF-8 path is unchanged, so the two forms can look the same. |
| `ferric hints [--json]` | Shows worktree lifecycle hints and their source. If there are no hints, it shows why. |
| `ferric kache stats\|gc\|daemon start\|stop\|status\|explain\|--version` | Runs the configured Kache binary with ferric's environment. ferric refuses other commands, such as `init` and `clean`. |

The Cargo shim, the background sweep, `ferric prune`, `ferric prewarm`, and `ferric report --refresh` append to `events.jsonl`. The file only grows: a small event uses about 140 bytes. `ferric doctor` reports its size and warns above 256 MiB.

## Development

See [Contributing](../CONTRIBUTING.md) and [the repo rules](../AGENTS.md). The repo includes tests only for critical contracts: `tests/slots.rs`, `tests/holder.rs`, `tests/guard.rs`, `tests/shim.rs`, `tests/cancel.rs`, `tests/seed.rs`, and `tests/prune.rs`. These tests use the harness in `tests/common/`.
