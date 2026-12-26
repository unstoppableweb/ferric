# Build shim

Coding agents can use ferric when they build in separate git worktrees on the same machine.

- **Build slots.** Like fleet's build slots, ferric uses machine-wide `flock` slots. The build pool defaults to 3 slots. `ferric slots` shows waiters. The `cold` pool limits builds of new targets and defaults to 1 slot. Use `ferric slots --resize cold N` to change it.
- ferric logs `slot.acquired`, `slot.wait`, and `slot.released`. `slot.released` has `held_ms` and covers the `build` and `cold` slots; the `seed` slot has no release event. ferric writes events only to a regular file: it never follows a symlink, never waits on a FIFO, and writes no event under a soft file size limit (`ulimit -f`).
- **Shim order.** ferric runs before Kache's Cargo shim or directly before Cargo. ferric always sets `KACHE_REAL_CARGO` to the real Cargo. The recursion guard refuses loops.
- **Targets.** ferric uses [stable worktree paths](targets.md#targets-and-worktree-paths), seeding admission, and a serial pre-warm. Builds hold [target leases](pruning.md#the-lease). ferric also reports disk use.
- **Free-space floor.** ferric pauses or refuses builds before the disk fills.
- **Recovery.** The [dyld watchdog](watchdogs.md#the-dyld-watchdog) handles builds that stall at `_dyld_start` on macOS. ferric also limits reruns of known flaky tests.

## The shim

When it runs as `cargo`, ferric uses this order:

1. Check depth. Use the larger of `FERRIC_SHIM_DEPTH` and the [count of ferric ancestors](#the-recursion-guard). At `[shim] max_depth` (8), refuse with exit 86. Also refuse if the only Cargo candidates are shims, ferric, or Kache.
2. Select the first `cargo` on `PATH` outside any shim directory. Keep the path without canonicalizing it so the rustup proxy works.
3. Remove every inherited `KACHE_*` and `BLAZE_*` variable from the child environment. Set `KACHE_REAL_CARGO`. If Kache is on, set the rest of its environment. Set `CARGO_BUILD_JOBS=8` if it is unset.
4. For a heavy subcommand, take the [slots for its class](#classes-and-seeding) in this order: `cold`, `seed`, `build`. Only a short list of subcommands, such as `metadata` and `fmt`, is light. Aliases and external subcommands are heavy.
5. Start a holder process. Then run Kache's shim or the real Cargo.

The holder keeps the locks until it can prove that the build ended, even if the shim exits. A failed process inspection does not release locks. Cargo and its survivors never hold a slot themselves.
The shim gives the holder 10 s to answer each request. If the holder does not answer at registration, the shim kills it before the build starts. That releases the locks. The shim exits 70. If the holder does not answer at release, the shim kills it after the build ends. The shim does not hang on the holder.

### Nested builds

A nested heavy Cargo command uses its parent build's slot. Examples include a build script or test that runs Cargo. ferric checks the slot records for an ancestor. The ancestor must match the recorded shim or build child by pid and start time. The holder must still be alive. It must match the process that ferric recorded when it published the record. This check works across an upgrade. ferric does not trust the environment for nesting.

Before launch, the nested build claims the slot so it can survive a crash of the lender. Its holder locks its own claim record exclusively. The claim carries the lender's ownership generation. A live claim prevents a new build from taking the slot even after the lender ends. A claim can lend in turn. This permits further nesting after the outer build exits. At most `[shim] max_nested` (8) nested builds use one slot. ferric refuses the next with exit 86.

### Classes and seeding

A heavy command's class sets its slots:

| Class | When | Slots |
|---|---|---|
| `warm` | the target is built (any of `.rustc_info.json`, `debug/.fingerprint`, `debug/build`) | `build` |
| `seeded` | Kache on, a new target, and an eligible donor is idle | `seed` (released when the seed window closes), `build` |
| `prewarm` | Kache on, a new target, and no eligible donor yet | `cold`, `seed` (kept for the whole run), `build` |
| `cold` | any other new target | `cold`, `build` |
| `pass-through` | no managed target (for example, no workspace or an empty `--target-dir`) | `build` |

#### Seeding admission

Seeding applies to a new target with Kache on, but not to a nested build. Kache seeds a new target from a tracked target when its build starts. If two new targets start together, Kache can skip one without reporting it. ferric admits one new target at a time for seeding and requires an idle donor. It first allows up to 10 s for `kache daemon start`. If the daemon is unavailable, the build is `cold`.

Kache can seed only the host `debug` profile in its build lane. The following cases cannot seed:

- A new target's release build becomes `cold` with `unseedable_profile`. This includes `--release`, `-r`, a `--profile` other than `dev` or `test`, `bench`, or `install` without `--debug`.
- A build for another triple becomes `cold` with `cross_target`. Inputs include `--target`, `CARGO_BUILD_TARGET`, and `build.target`.
- A target in the `check` or `rust-analyzer` lane cannot seed.
- Kache seeds the packages in `Cargo.lock`. If it is absent, the new target becomes `cold` with `no_lockfile`. A fresh worktree of a repo that does not commit the file is one example.
- If ferric cannot read or parse the lockfile, the new target becomes `cold` with `nothing_to_seed`. The same applies if there is no registry package with a `source` apart from the workspace's own path packages.

#### Donors and compiler selection

A donor must meet all these conditions:

- The target is registered for the same repo.
- The build used Kache in the build lane.
- The target still has a `debug` layout that Kache can seed from: `debug/.fingerprint` or per-unit fingerprints.
- The build used the same compiler.

For a donor that Kache has no record for, Kache compares the exact `rustc -vV` output with the donor's Cargo cache, `.rustc_info.json`. ferric uses this rule. It reads the compiler at admission, so a ferric record cannot make the result stale. It runs the compiler from the Cargo invocation directory. It selects the compiler in this order:

1. `RUSTC`
2. `CARGO_BUILD_RUSTC`
3. `build.rustc` in the nearest Cargo config after `-C`. For `cargo install`, it reads config from the `--path` directory, or only from `$CARGO_HOME` without `--path`.
4. `rustc`

A missing or unreadable cache matches nothing. A pre-warm takes `cold` in that case. Kache prefers its own record of the compiler that last built the target. ferric cannot read it. If the two disagree, ferric reports the seeded build as `lost`.
A donor is idle if no process holds its `debug/.cargo-lock`. The registry's `rustc` field stores the compiler release line for a Kache-on build. `ferric targets` shows it. Donor matching does not use it.

#### Check builds and separate build directories

`T/check` is a separate Kache seed lane. Kache sends `check`, `c`, and `clippy` there unless one of these conditions applies:

- The command sets a target or build directory. Sources are `--target-dir`, `--build-dir`, `CARGO_TARGET_DIR`, `CARGO_BUILD_TARGET_DIR`, and `CARGO_BUILD_BUILD_DIR`. Cargo config can also set `build.target-dir`, `build.build-dir`, or those `[env]` variables.
- A Cargo config uses `include`, is unreadable, or has a `build` or `env` value that is not a table.
- `target` or `target/check` exists but is not a real directory.
- The invocation has `--config`, `-C`, `-Z`, help, or version.

ferric follows the same rule. For builds that use the lane, ferric uses `T/check` to determine the class. A new target in that lane is `cold`. Seeding the check lane is future work.

A separate build directory holds `.rustc_info.json` and the fingerprints. `build.build-dir` or `CARGO_BUILD_BUILD_DIR` can set it, and `cargo metadata` reports it. ferric checks that directory, not the target, to decide whether the build is new. This applies with or without Kache. ferric does not seed such a target.

#### Waits and seed results

If donors exist but none are idle, ferric waits without locks and checks every 2 s. A seeded build waits for `seed` without locks. A pre-warm waits for it with `cold`. Each of these waits ends early if another Cargo builds the target. The build then runs `warm`.
All of these waits use one budget per admission: `[seed] donor_wait_s + seed_wait_s` (120 + 1200 s). This includes time waiting for the `seed` ledger. After the budget expires, the build stays `cold`.

Before launch, ferric checks the donor state with all locks held. If the donor became busy, or a donor for a pre-warm appeared, ferric releases all locks and starts admission again.
The seeded build holder releases `seed` at the first of these conditions:

- Kache logs `seeded <n> registry units into <T>`.
- 6 s pass after `T/.rustc_info.json` appears.
- `[seed] window_cap_s` (60 s) elapses.

The next new target can then start. After the build, ferric reads Kache's log. If Kache did not seed a build that ferric admitted as seeded, ferric reports a silent seeding loss. It writes a line to stderr and logs `seed.lost`.

`ferric seeds` lists each `seed.outcome` event: `seeded`, `lost`, `no_eligible_donor`, `no_idle_donor`, `seed_wait_timeout`, `daemon_unavailable`, `unseedable_profile`, `cross_target`, `no_lockfile`, `nothing_to_seed`, or `unsupported_invocation`.
`unsupported_invocation` covers `--manifest-path`, `--config`, `-C`, and `-Z`. Kache does not seed these builds. They do not wait for `seed`.

#### Probe limits

The `cargo metadata` probe runs in its own process group. After the probe exits, ferric kills the group before it reaps the probe. No process that the probe started keeps running. The probe can write up to 64 MiB to stdout and 1 MiB to stderr. If a process the probe started holds its output open, ferric fails the probe rather than stall the build.
The compiler probe (`rustc -vV`) has a limit of 120 s and 1 MiB. On timeout, ferric stops and kills the descendants before the probe itself.

### Pre-warm

A build with an empty store scans more than plain Cargo. The first group of new worktrees has only one donor. Before starting builds in many worktrees, run `ferric prewarm` alone in one worktree with Kache enabled. The default Cargo arguments are `test --workspace --no-run`.

Pre-warm runs shim admission in the same process. It forces the `prewarm` class regardless of the target state. It takes `cold`, then `seed`, then `build`. It keeps `seed` for the whole run. Every new target on the machine waits for it. The slot records name `prewarm <subcommand>`. The `seed` wait has no seed budget. It queues like other slot waits and holds `cold`. A nested Cargo uses its `build` slot.

If the registry already has an eligible donor for the repo, pre-warm does nothing and exits 0 unless you specify `--force`.
Pre-warm writes `$FERRIC_HOME/prewarm/<repo-id>.json`. The `repo-id` is the first 16 hex characters of the SHA-256 of the canonical git common directory. The record holds the repo, worktree, target, Cargo arguments, start and end times, and exit code. The exit code is `null` if ferric refuses before Cargo runs. The record also holds Kache's store entry count before and after the run (`kache stats --json` `entries`).

Run `ferric prewarm --wait` before starting builds in many worktrees. It exits 0 when the repo is ready now. All these conditions must hold:

- No pre-warm holds `seed`.
- The registry has an eligible `active` donor for that repo and the compiler Cargo would run there. It uses the seeding admission rules.
- Kache's store has entries.

A record alone is not sufficient. It can remain after the donor is removed or Kache collects the store. The command exits 1 on timeout. The default timeout is 3600 s.

### The slot ledger

Each pool stores its state in files. To change slot ownership or
capacity, ferric briefly takes the pool's `ledger.lock` in exclusive
mode. In that section, ferric can:

- Take a slot and publish its owner.
- Decide nesting and publish a claim.
- Remove stale claims.
- Publish the build child and holder.
- Resize the pool.

In the section, ferric tries locks without blocking. It prints nothing and starts nothing. Each ledger wait lasts at most 10 s. ferric reports a process that is stuck holding the ledger once. The waiting build keeps its place as it would for a busy slot. A seeded build still stops waiting when it uses its seed budget.

To publish a slot waiter, ferric holds the ledger in shared mode
from temporary file creation through rename. If the ledger is busy,
ferric retries publication the next time it has to wait for a slot.
The free-space queue has no ledger.

Records have a fixed size and a checksum. ferric writes each record in one write. After a crash, a damaged record reads as unknown, not empty.
ferric treats an unreadable held record as unknown. It also treats a record as unknown if it names a build ancestor but ferric cannot verify the holder. An identity read can fail temporarily. ferric retries an unknown result up to three times over about 1 s. Each retry starts a fresh section, reads the records, and verifies the holders again. The wait between retries is outside the ledger.
A build with an unknown result can take a free slot. It never waits for a slot because it could wait on its own ancestor.

#### Read-only slot report

Run `ferric slots --read-only --json` to inspect slots, claims, and waiters without changing their files or the ledger. The report keeps stale records on disk. Omit `--json` for terminal output.

Read the `state` fields for the result. `busy` means a lock blocked a probe. `free` means the required probes succeeded. `no_record` means the expected state is absent. `unknown` means the available evidence is incomplete. The report samples locks as it reads them. A lock does not identify its holder.

The report returns `unknown` for an unrecognized claim or waiter name, a
claim outside the pool's slot range, or a temporary waiter file. It also
returns `unknown` if a listed claim or waiter is replaced or vanishes before
the probe. On overlayfs whose layers span different filesystems without
`xino`, a listed claim or waiter (including space-queue waiters) can
report a different device ID than its directory; slot files are probed
without that comparison, and a mismatch makes the affected report
`unknown` and the command exit 89. A leftover temporary waiter file keeps
the report at `unknown` until it is removed (see [Shared state](#shared-state)).
Draining slots remain in range. A pool, claim directory, or wait queue with
more than 2,048 entries also gives `unknown`.
The report leaves all files in place.

The report can miss a holder if someone replaces or removes a lock file,
a claim or waiter file, `nest/`, `waiting/`, or a pool directory before
the report sees it. The holder can still have a lock on the original
file. Never use this report alone to decide whether to delete data.

#### Orphaned slots

A holder keeps its slot until it can prove the build ended. If the shim and build are both gone but the holder still runs, the slot is orphaned. For example, someone can stop the holder. `ferric slots` shows the orphaned slot and names the processes.

`ferric slots --release POOL SLOT` releases it only if all of these conditions hold:

- ferric can read the slot record.
- The shim and the build both ended. Each is gone, has a reused pid, or is a zombie that its parent did not reap.
- The holder matches the recorded identity.

A process that ferric cannot inspect can still be running. It blocks release. `ferric slots` applies the same rules. It offers `--release` only for a slot that the command can free. The command kills the holder by its identity, not by a bare pid. It waits up to 5 s for the slot to unlock.

ferric refuses pools on NFS, SMB/CIFS, or FUSE because file locks do not hold across processes there. `ferric doctor` checks for this too.

#### Pool formats

Build format 2 has only general slots, even at capacity 4.
With [offline setup](operations.md#optional-check-slot), format 3
reserves index 3 for checks. They use only that index while active.
At capacity 1 to 3, checks use general slots. Index 3 drains and
keeps its lending rule. Setup and resize keep the reservation.
Checks can nest under any lender. A check slot or its live claim
refuses other heavy commands. Cold, Seed and space limits still apply.

This is admission policy, not a sandbox. Only literal `check` and
`clippy` qualify. Clippy needs the same proxy as Cargo in both
Cargo home and PATH. Allowed options are `+toolchain`, quiet or
up to two verbose flags, color, locked, offline, frozen and `--lib`.
Only Clippy accepts `-- -D warnings`. Aliases, other flags and uncertain
resolution use general slots. So do includes, unreadable Cargo config,
nonregular files and config files that exceed 1 MiB in total.
Links to regular config files work.

If an older ferric still runs during an upgrade, ferric reads pids from its plain JSON records from before the ledger. A record with no build ancestor is not a match. The build waits for that slot as usual. A record with an ancestor pid is unknown because ferric cannot verify its holder. An unreadable record is also unknown.
ferric does not count claims from older nested builds. A pool can briefly admit one extra build under a lender. ferric refuses a pool with a newer `format` marker than it supports. It never rewrites it.

On Linux, a build that waits through an upgrade starts its holder from `/proc/self/exe`. This still runs the binary that the build started with. Only `ferric setup` or `ferric slots --resize` can lower the pool high-water mark. Every index above the new capacity must drain first.

### Shared state

ferric opens each `slots/<pool>`, `targets/`, and `leases/` directory once from its parent. It does not follow a symlink. It requires a directory that belongs to this user.
ferric opens, creates, renames, and removes files relative to that open directory. It uses `O_NOFOLLOW` and requires regular files that belong to this user. This applies to slot files, `ledger.lock`, `ledger.owner`, `capacity`, `nest/` and `waiting/` records, registry records, and lease files.

A file that ferric opens for writing must have exactly one link. A planted hard link could otherwise name a file elsewhere. ferric does not truncate files in place. It uses `O_EXCL` to make temporary files, waiter records, and claim records.

Under the exclusive ledger, normal cleanup removes stale temporary files
in the pool root and `nest/`. It leaves files it cannot verify or open
for reading and writing (for example, mode `0444` for a normal user).

Automatic cleanup leaves abandoned waiter temporary files in `waiting/`
in all three slot pools (`build`, `cold`, and `seed`) and the space
queue. A waiter can exit before it publishes its file. An unlocked file
alone does not prove abandonment: a live waiter creates the file before
it locks it.
Stop all writers and prevent new ones from starting. Verify that the
exact `waiting/.tmp.<pid>.<16 lowercase hex digits>` entry is an abandoned
regular file with one link, owned by you in a directory you control.
If in doubt, leave it in place. Otherwise remove only that verified file
and repeat `ferric slots --read-only` before restarting writers.

ferric creates pools, `space/`, `nest/` and `waiting/` with mode `0700`
(before the umask). If the umask removes owner permissions, ferric may
fail to open or use a new directory.

ferric accepts existing directories such as `0755` and `0750` without
changing their modes. It refuses group or other write access even with
the sticky bit. ferric checks the group and other write bits, not access
control lists (ACLs). Stop builds and check ownership and permissions
before correcting such a directory.

ferric refuses symlinks at `slots/<pool>`, `targets/`, or `leases/` (`O_NOFOLLOW`). A symlink at `FERRIC_HOME` or `slots/` still works. ferric resolves each once as a trusted parent.

**Do not grant a directory to a sandbox yet.** A process with write access to a pool directory can race the single-link check. It can remove a hard link's name in the pool just after ferric opens the file. A grant requires further design.
Never grant `targets/`, `leases/`, or their parents to a sandbox. Ferric trusts these directories for registrations and leases. A replacement lease file can make two processes use different locks.

### The free-space floor

The disk filled on 2026-11-10. Kache's budget cannot limit its store while targets remain live. ferric does not start a build when its volume is nearly full.

The floor checks free space at admission and again just before launch. It does not reserve space. Builds that enter together see the same free space. The floor does not count later writes from an admitted build. A combined reservation is future work. Build slots limit the number of concurrent builds.

ferric reads `f_bavail` after it selects the build class and before it takes a lock. For `cold`, `seeded`, or `prewarm`, it first subtracts `cold_reserve_gib` (25). It then checks the `[floors]` values in GiB:

| Effective free | Action |
|---|---|
| Below `refuse_gib` (50) | Refuse with exit 88 and `space.refused`. |
| Below `hard_gib` (150) | Wait without locks. |
| Below `soft_gib` (250) | Warn once (`space.low`) and continue. |
| At or above `soft_gib` | Continue. |

During a space wait, ferric writes a waiter record in `slots/space`. `ferric slots` shows it. ferric checks every 10 s and reports to stderr once a minute (`space.wait`). If free space falls below the refuse floor, ferric refuses the build. After one wait of `wait_max_s` (1800 s), ferric refuses with exit 88 and `space.wait_timeout`.
`wait_max_s` is provisional. Set it to 0 for no limit. It counts only waits for space, not slot, donor, or lease waits. If the check before launch starts a new wait, that wait has its own limit.
`Config::load` rejects `refuse > hard`, `hard > soft`, or a floor over 1 PiB.

#### Volumes

ferric checks every known volume the build writes to. The lowest amount of free space counts. This includes the target volume, any separate Cargo build directory volume, and, with Kache on, the volume for `$FERRIC_HOME/kache/store`.

A pass-through build, such as `cargo install <crate>` or a build with no git checkout, checks only paths from the command line or environment:

- The target directory uses `--target-dir`, then `CARGO_TARGET_DIR`, then `CARGO_BUILD_TARGET_DIR` if there is no `--config`. A `--config` can set `build.target-dir` and take priority over that variable.
- For `cargo install`, ferric checks `--root` or `CARGO_INSTALL_ROOT`.
- ferric checks `CARGO_BUILD_BUILD_DIR` if there is no `--config`. It does not read a template with `{...}` anywhere in it.

For a source archive extracted outside any Git checkout, ferric warns and skips the target volume check if none of these settings identifies the target directory. To check that volume, pass `--target-dir` or set `CARGO_TARGET_DIR` to the archive's target directory.

ferric does not guess Cargo defaults. Examples include the workspace `target`, the `cargo install` temporary directory, and `~/.cargo`. A config file can change them with `build.target-dir` or `install.root`. If the command gives no output path, ferric logs `space.unknown` with `"reason": "output"` and does not check the floor.
For a missing path, ferric reads the nearest existing ancestor. It climbs only past a missing path, not a path it cannot inspect. It does not measure Cargo caches (`CARGO_HOME`) or other temporary files.

#### Admission and exceptions

- Before launch, ferric checks again with all locks held. Below the hard floor, it releases the class slots and lease and waits again (`space.recheck`).
- About once a minute during a wait, ferric resolves the layout again with no locks. The Cargo config can name different paths. A waiting cold build selects a new class if another build builds its target (`space.reclassify`). A canceled waiter holds nothing. ferric removes its waiter record.
- A nested build uses its ancestor's slot. Below the refuse floor, ferric refuses it with exit 88. It never waits, because a wait would hold that slot. ferric does not check it again before launch. A build with an unknown nesting result does not wait for space or a slot.
- `cargo clean` and `cargo uninstall` skip the floor but keep their slot.
- If ferric cannot read free space, it logs `space.unknown` and continues. This applies at the first and second checks. An unreadable path or a volume that reports no blocks can cause this result.
- In an emergency, set `FERRIC_SPACE_FLOORS=off` to disable the floor (`space.override`).

The free-space floor never frees space automatically. A refusal asks the machine owner to free space. `ferric prune` prints a plan and deletes nothing. Removal is turned off in this version. Kache's own cleaners stay off.
On APFS, `df` shows `f_bavail`, which excludes purgeable space. Finder includes it, so a build can wait while Finder shows more free space. With local snapshots, deleted files do not free space until the snapshots expire or someone removes them. Use `tmutil listlocalsnapshots /` to list them.

`ferric space [--json] [--path P]` shows free space, the level for warm and cold builds, and the floors.

### The recursion guard

The guard counts ancestors that run the ferric executable. It compares the device and inode. A process that strips the environment cannot reset this count.
The guard refuses with exit 86 at `[shim] max_depth`. It also refuses if it cannot complete the count. If ferric cannot identify an ancestor's executable, it counts the ancestor as ferric unless kernel metadata rules it out. Examples are pid 1 and a process of another user.

### Cancellation

A cancel comes from a signal to the shim (`kill`), terminal Ctrl-C, terminal Ctrl-Backslash, or a hangup. ferric forwards it to the build child first, then the rest of its tree. It uses an audit token on macOS or a pidfd on Linux. It does not signal a different process that reused a pid.

After the signal pass, ferric scans the tree again until it is stable, for at most 500 ms. After the child exits, ferric allows 1 s for the remaining processes. A final scan reports survivors to stderr and as `signal.survivors`. The contract is signal delivery, not termination. A process can ignore a signal and keep running. ferric reports it.

#### Signal delivery events

During a tree delivery pass, ferric checks each descendant whose signal
delivery returned an error and logs the result in `events.jsonl`. The
`status` describes that later check, not necessarily the cause of the
delivery error:

- `signal.delivery_transient`: the target is `gone`, the PID now belongs
  to another process (`mismatch`), or the target is a `zombie`.
- `signal.delivery_failed`: the target is still `running` or the check
  failed (`error`). `error` events always include `status_error`
  (possibly empty), the check's diagnostic limited to 256 UTF-8 bytes.

Both events keep the signal number (`signal`) and original delivery
`error`. `pid` identifies the emitting shim, not the target. Use
`target_pid` with `target_start` to identify the target on that host
(within one boot on Linux). The start value is in microseconds since
the Unix epoch on macOS and clock ticks since boot on Linux. It is not
a portable timestamp.

Each failed attempt adds one synchronous status lookup under the shim's
lifecycle lock (`LIFE`). Results are not cached, so retries add latency.
Timed rounds, the backstop and the retirement grace period can retry
delivery, so these are best-effort records of tree delivery calls that
returned an error, not distinct processes or a complete count (for
example, a target that is already gone before the send emits no event,
and failed appends are ignored). Splitting out transient events can
lower `signal.delivery_failed` counts. Sum both kinds for comparison
with older logs.

#### Terminal signals

The terminal sends Ctrl-C and Ctrl-Backslash to the shim's whole process group. ferric forwards those signals only to build processes outside the group. Each process gets the signal once.
Linux marks terminal signals in `siginfo`. macOS does not distinguish a terminal signal from `kill` or `killpg`. On macOS, ferric treats INT, QUIT, and HUP as terminal signals when its group is in the foreground. This includes the previous foreground group if the same keystroke ended the session leader and detached the terminal. ferric never treats TERM as a terminal signal.
A hangup reaches only the session leader. If ferric leads the session, it forwards HUP to all build processes.

- On macOS, INT, QUIT, or HUP sent only to the shim pid in the foreground reaches only build processes outside the group. Use TERM to cancel by pid.
- On both platforms, `killpg` from outside the terminal reaches processes inside the shim group twice.

#### Process tracking

On Linux, the shim acts as a child subreaper. When a build process loses its parent, the shim becomes its parent. ferric still reaches it.

macOS has no unprivileged containment. ferric tracks forks with kqueue and links orphaned processes through kernel unique IDs that the kernel never reuses. A process stays in the tree if ferric observed the parent that forked it. The kernel retains the original parent's unique ID and pid version across reparenting. The pid version also survives an exec in the child.
An orphan whose original parent ferric did not observe can still join if its environment has `FERRIC_BUILD_TOKEN`. Only build descendants inherit this random token. macOS hides the environment of platform binaries, such as `/bin/sh` and `/usr/bin/perl`. The token check covers other binaries, including rustc, Cargo, build scripts, and tests.

The lineage check needs the parent instance that forked the process or its pid version at that fork. ferric can miss it in two cases:

- A process starts and exits before ferric observes it.
- A tree member execs, then forks and exits before ferric reads its new pid version.

Each window is usually under 1 ms and can reach a scheduler quantum under load. launchd becomes the parent of the children such a process leaves. After those children exec, the kernel does not link them to the old parent. They can escape the cancel if their token is hidden, absent, or different. Examples include a platform binary, `env -i`, and a daemon that resets the token. Their descendants can also escape. `ferric doctor` reports this limit.

#### Exclusions

ferric does not signal a verified Kache daemon or anything it started. To verify the daemon, ferric checks the pid in Kache's `daemon.state.json`. The process must run the configured Kache binary or its `kache-engine` sibling as `daemon run`. The real daemon is `kache-engine daemon run`. The process must lead its own group and must start before the record write.
Processes that a third party starts on the build's behalf are outside the tree. Examples are launchd, ssh, and a daemon over IPC.

### Exit codes

| Code | Meaning |
|---|---|
| 70 | Internal error. |
| 86 | The guard refused a loop or nesting limit. |
| 87 | ferric refused the target. |
| 88 | The build is below the free-space floor. |
| 89 | `slots --read-only` reports `busy` or `unknown` for any pool or ledger, or `leases` or `targets lease` reports `busy` or `unknown`. Otherwise these reports return 0 for `free` or `no_record`. |
| 126 | Exec failed. |
| 127 | No Cargo. |

If a signal terminates a build, the shim reports the same signal.

## Flaky tests

ferric limits reruns of known flaky tests and reports each rerun. An unknown failure, compile error, test binary that a signal kills, or output that ferric cannot fully read keeps the failure.

### Test lists

ferric reads `$FERRIC_HOME/flaky.toml`, then `<workspace>/.ferric/flaky.toml`. It merges the lists. For the same package and name, the workspace entry takes priority. ferric warns and ignores an invalid list. An invalid list never permits a rerun.

```toml
[[test]]
package = "fleet-proc"
name = "tests::ladder_escalates_to_sigkill_when_term_is_ignored"  # the exact test path
reruns = 2            # default 2, at most 3
reason = "300 ms trap race; ~1 in 5 under load"
```

### Output capture

When a list applies, the shim copies `cargo test` stdout and stderr while it forwards them. With Kache on, it copies stderr for every heavy command. It forwards each byte unchanged. For a caller stream that is a terminal, the shim defaults to `CARGO_TERM_COLOR=always` and progress at the terminal width. It keeps values the caller already set.

stderr has Cargo's `Running` and `Doc-tests` lines and its errors. stdout has each test binary's block, from `running N tests` to `test result:`. Cargo runs the binaries in order. ferric pairs each block with the binary at the same position, not by arrival time.
For the output to be complete, each binary must have one block. Each block must match its result line and `running N` count. Each error line must be a Cargo report for a binary that exited 101 after named failures. `-q` and JSON output never qualify as complete.

### Rerun rules

ferric retries only if it reads complete output to the end, Cargo exits 101, and every failure matches a listed package and exact test name. ferric retries each test up to its `reruns` limit under the same locks. It narrows the original command to the failing test:

```text
-p <package> --lib|--bin <n>|--test <n> ... -- --exact <name>
```

The profile, features, target, config, and other options stay the same. A rerun passes only if complete output shows that one test passed.
Without `--no-fail-fast`, Cargo stops at the first failing binary. After the flaky tests pass, ferric runs the original command once more. Its result is final. Exit 0 requires all failures to pass on rerun and no other failure.
ferric reports each result to stderr (`ferric: known flaky test <pkg>::<name> failed, passed on rerun k/n (reason)`) and as `flake.rerun`. `ferric flakes [--json] [--since 7d]` summarizes reruns by test.

If stderr contains `daemon compilation did not complete`, ferric retries the command once. It logs `kache.daemon_retry`.
