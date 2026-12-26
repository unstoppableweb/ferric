# Target pruning

> **Removal is turned off in this version.** `ferric prune` prints a plan
> and deletes nothing. Ferric refuses `--apply` even with
> `incremental_delete = true`. See [Upgrade ferric](operations.md#upgrade-ferric) before switching versions.

## Pruning

`ferric prune` shows which managed targets qualify for deletion or trimming. It does not run `kache gc`.

### Managed targets

A target qualifies only if it meets all these conditions. Otherwise, the plan says `unmanaged (<reason>)`. An explicit `--target` does not change the check.

1. ferric registered the target. Its marker names it.
2. Git metadata identifies its worktree `W` as a linked worktree. A main working tree, submodule, or `--separate-git-dir` clone does not qualify. A worktree nested in another worktree does not qualify.
3. The target is exactly `W/target`. It is a real directory, not a symlink.
4. The root has no `Cargo.toml`. No part of the target contains `.git` or a mount point. A bounded walk checks for `.git` in every directory and fails closed. This also finds `.GIT` on a case-insensitive volume. The walk refuses another device. The kernel mount list detects a bind mount on the same device (`mount-point`).
5. No `protected_roots` entry contains `W` or the target. No entry lies inside the target.
6. There is evidence of ownership. A complete [hints](targets.md#worktree-hints) answer at most 10 minutes old lists `W`, or `W` lies under a `managed_roots` entry. The list of managed roots is empty by default.

Rejected, stale or incomplete hints provide no ownership evidence.
Without a matching `managed_roots` entry, the plan reports
`unmanaged (no-ownership-evidence)` if the other checks pass. A matching
root still allows the actions below for root evidence alone, with one
exception. In a fresh, complete answer, a `busy`, `failed`, `live` or
`unknown` row checked under the original `root` keeps its veto over
ordinary prune if the worktree's device and inode still match. This
holds even when a path or duplicate rejects the answer (including a
duplicate that itself carries the veto) or the root check fails later.
ferric drops rows already outside `root` when it reads the file. Those
rows have no veto.

### Actions by hint state

| State | Planned action |
|---|---|
| `surplus` | Delete the whole target. |
| `recyclable` | Trim all of `incremental/` and `incremental.kache-auto/`, plus aged items. |
| `live`, `unknown`, or `managed_roots` evidence only | Trim aged items only. |
| `busy`, `failed` | Do nothing. |

Incremental entries qualify as aged after `[prune] incremental_days` (2). A `.dSYM` directory or `.dsym.tar` file qualifies when older than `dsym_days` (2) or when its binary is gone. With only `managed_roots` evidence, the plan lists a whole target for deletion only with `--target T --delete` and at least `delete_idle_days` (7) of idle time. Byte figures count allocated blocks. This is an upper bound when APFS clones share blocks.

### The incremental sweep

Cargo never deletes old incremental sessions. An agent's worktree can grow without a limit.
**Removal is off.** The sweep only plans and reports. Ferric refuses `--apply` with either setting of `[prune] incremental_delete`.

`ferric prune --incremental [--json]` lists only directories on the allowlist as candidates for a managed target. The target must meet at least one of these conditions:

- No build for `[prune] incremental_idle_hours` (4).
- Incremental data over `incremental_cap_gib` (20), even if the target is not idle.

Idle checks use the later of the registered last use and the use counter file's modification time. If the counter is missing, only the registered time counts. If the counter cannot be read, the planner treats the target as just used.

### The allowlist

The sweep permits only these directories:

- `W/target/<profile>/incremental/<crate>-<hash>`
- `W/target/<triple>/<profile>/incremental/<crate>-<hash>`

The `<profile>` must also contain Cargo's `.fingerprint/` and `build/` directories. ferric checks each directory from `W/target` down with lstat. It does not follow links.
The sweep refuses every other layout. Examples include other names, `incremental.kache-auto/`, `check/<profile>`, `check/<triple>/<profile>`, and linked directories. It also refuses profiles without `.fingerprint/` and `build/`. The plan lists each refusal with its path and reason.

A `<triple>` must be a built-in rustc target name from `rustc --print target-list`. `Rust-Analyzer`, `foo-bar`, and `x86_64-not-a-target` do not qualify. A custom target can match if its spec file stem is a built-in target name, such as `x86_64-unknown-linux-gnu.json`.

#### Plan checks

Both prune modes walk through directory descriptors from the root. The size, newest-time, largest-file, and marker walks do not follow links.

- **Size:** Skip entries that vanished or changed. Report 0 if a different directory replaced the parent during the walk. Bind the measured size to the entry it describes.
- **Newest time:** Return no timestamp on a read failure. Do the same if an entry disappears, changes identity, or moves. Also do this if a file or directory changes time or size. Without a timestamp, no cutoff makes the entry aged, not even zero days.
- **Largest file:** Leave the target alone if the walk cannot measure its largest file. Report the path and cause.
- **Markers:** Compare marker names without case. Treat an unreadable directory or a change as a marker veto. This includes an entry that disappeared, moved, or changed identity, and a directory whose time changed after its listing. A missing or different candidate also counts as a marker veto.

The planner compares two walks of the incremental directories. A candidate must match in both path and identity. A failed walk, a marker inside a candidate or between it and the target, or a candidate deeper than 32 levels during measurement leaves the target out of the selection.

The planner checks the cap and the largest file again for the matching candidates. A file larger than either `incremental_batch_gib` or `incremental_day_gib` excludes the whole target. The plan lists the reason.

Each age and largest-file walk has a 2,000,000-entry limit. The sweep uses that limit for each candidate it measures. The size estimates and the planner's marker walks have no entry limit.

### Background sweep

After a heavy build, the shim can start the hidden `ferric prune-sweep` command in the background. With `[prune] incremental_delete = true`, the shim does not start the worker. The worker also refuses to run if it reads `true` at startup.

The worker only plans and reports. It checks all registered targets, not only the target of the build. It logs one `prune.incremental_plan` event for each target. The event lists each candidate directory with its bytes and files. It lists each refused path with its reason.

The sweep does not run the live hints provider (`fleet wt hints`). It uses only `managed_roots` evidence. The detached worker runs under these limits:

- At most one attempt an hour, even if the attempt fails (`$FERRIC_HOME/prune-sweep.last`).
- One at a time across the machine. The worker waits at most 2 s for `prune-sweep.lock`.
- One worker for each hourly start. A second worker for the same start does not sweep.
- In its own session at nice 10, with no input or output. The plan-only sweep throttles disk I/O on macOS.
- Never from a nested build or after a signal stops a build or a cancel ends it.

The shim does not wait for the worker. The worker sends no signals. ferric does not install a LaunchAgent or another service to start it. The background sweep runs only on macOS. To disable the sweep, set `[prune] incremental_sweep = false` or `FERRIC_PRUNE_SWEEP=0`. `prune.sweep_started` records a spawn. `prune.sweep_claimed` records a worker that took the lock. `prune.sweep_failed` names the stage that failed.

### Clearing a held record

An older version can leave a pending record that blocks an upgrade.
`ferric targets forget` removes only the registration. It does not
restore, move or delete any folder.

Use these steps only when `pending.kind` is `sweeping`, `trimming`,
`deleting` or `conflict`. For `claiming`, or a file that cannot be read
or decoded, stop: leave the file and all copies, and do not run `forget`.

1. Stop all builds, sweeps and other registry writers. Use the same
   `FERRIC_HOME` as the version that left the record.
2. Copy the registration file to a place outside `FERRIC_HOME`. The copy
   names the paths in the record.
3. Check the recorded `target` path. If it exists, `realpath <T>` must
   print exactly that path. If it prints another path, stop.
4. Run `sync`, then `ferric targets forget <T>`. If the lease is busy,
   wait for its holder and try again.
5. Do not restore or delete a folder as part of these steps. Folders
   that ferric renamed stay where they are. Keep them until you have
   checked them.
6. Repeat the full inventory in step 2 of the upgrade.

### The lease

Each target has a lease, `$FERRIC_HOME/leases/<id>.lock`. ferric never deletes it. The build takes a shared lease after its slots. The holder keeps the lease.

If the observed registration generation or target directory identity changes during admission, the build releases its locks and starts admission again. The lease wait lasts at most 60 s. Then the build returns its slots (`lease.wait_timeout`) and enters admission again.

#### Surviving build processes

If Cargo dies while processes it started still run, the holder returns the slots at once. For example, a `rustc` process can survive. The holder keeps the lease while a survivor or a process in the build group still runs. This is a lingering lease.
The shim first takes the last tree snapshot. It then checks the build's process group. A group member that started with or after the build counts. An unreadable member also counts. A member that forks and exits between the snapshot and its check cannot by itself release the lease.
On macOS, one `proc_listpids` call reads the group. Linux reads `/proc` one process at a time and does not have that guarantee.

The lingering holder leaves the group. It queries the kernel with one atomic call (`kill(-group, 0)`). A sequence of forks and exits cannot escape that check by occurring between scans. Only `ESRCH` means empty. Any other error, including inspection failure, counts as running.
Before it leaves the group, the holder reads the leader's pid and start time to identify it. The kernel does not give a new process a pid that a group still uses. A new process with that number proves the old group is empty. The new group does not count. If the holder cannot leave the old group, it stays and keeps the lease.

Any group member extends the lease, even an older process such as the shell that ran Cargo. ferric does not follow a process that leaves the group with `setsid`. See the [trust boundary](#trust-boundary).
The transfer starts with a short request. The list of survivors follows in short lines, so no list is too long for the transfer. Once the holder reads the first request, it lingers regardless of what happens next.
If the holder cannot accept the transfer, for example if it is stopped, a replacement keeper takes the lease first. ferric then kills the old holder. The events `lease.lingering`, `lease.replaced`, and `lease.handoff_failed` show the result.

### Trust boundary

The plan describes what ferric observed during its walks. It is not an atomic snapshot. A build can change a directory after the planner checks it. A plan does not authorize removal. Ferric does not protect against a hostile process of the same user.
