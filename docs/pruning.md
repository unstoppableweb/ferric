# Target pruning

## Pruning

Kache's budget cannot limit the store while targets remain live. At least one target holds nearly every store entry. `ferric prune` deletes or trims managed targets. It then runs `kache gc` to free those entries. The command previews its actions unless you specify `--apply`.

### Managed targets

A target qualifies only if it meets all these conditions. Otherwise, the plan says `unmanaged (<reason>)`. An explicit `--target` does not change the check.

1. ferric registered the target. Its marker names it.
2. Git metadata identifies its worktree `W` as a linked worktree. A main working tree, submodule, or `--separate-git-dir` clone does not qualify. A worktree nested in another worktree does not qualify.
3. The target is exactly `W/target`. It is a real directory, not a symlink.
4. The root has no `Cargo.toml`. No part of the target contains `.git` or a mount point. A bounded walk checks for `.git` in every directory and fails closed. This also finds `.GIT` on a case-insensitive volume. The walk refuses another device. The kernel mount list detects a bind mount on the same device (`mount-point`).
5. No `protected_roots` entry contains `W` or the target. No entry lies inside the target.
6. There is evidence of ownership. A complete [hints](targets.md#worktree-hints) answer at most 10 minutes old lists `W`, or `W` lies under a `managed_roots` entry. The list of managed roots is empty by default.

### Actions by hint state

| State | Allowed action |
|---|---|
| `surplus` | Delete the whole target. |
| `recyclable` | Trim all of `incremental/` and `incremental.kache-auto/`, plus aged items. |
| `live`, `unknown`, or `managed_roots` evidence only | Trim aged items only. |
| `busy`, `failed` | Do nothing. |

Incremental entries qualify as aged after `[prune] incremental_days` (2). A `.dSYM` directory or `.dsym.tar` file qualifies when older than `dsym_days` (2) or when its binary is gone. With only `managed_roots` evidence, a whole delete requires `--target T --delete`. The target must also be idle for `delete_idle_days` (7). Byte figures count allocated blocks. This is an upper bound when APFS clones share blocks.

### The incremental sweep

Cargo never deletes old incremental sessions. An agent's worktree can grow without a limit.
**Deletion is off by default.** The sweep only plans and reports unless you set `[prune] incremental_delete = true`. This setting controls every incremental delete, including the background sweep and `--apply`. `--apply` alone deletes nothing. Nothing in ferric enables the setting. Enabling it is a separate change with its own gate.

`ferric prune --incremental [--json] [--apply]` deletes only directories on the allowlist for a managed target. The target must meet at least one of these conditions:

- No build for `[prune] incremental_idle_hours` (4).
- Incremental data over `incremental_cap_gib` (20), even if the target is not idle.

### One pass under the locks

Planning runs outside the locks. The planner lists the candidates, reads their sizes, and checks for markers. A second walk uses directory descriptors. These walks only filter candidates. Only the pass under the locks can select a candidate for apply.

1. Open the target root once. Compare it with the identity the plan sealed. The seal check runs before the lock-tree and process scans.
2. Open the chain to each candidate's parent once from the root. Check the identity of each ancestor. Do not follow links.
3. For a sweep, list each ancestor to look for a ferric target marker. Use directory descriptors, not paths. List each identity and modification time once. Check that the directory is still at its name after the read.
4. Walk each candidate once. Check its identity, age, largest file, and markers. Reject an aside name longer than 255 bytes before writing the record.

The final check (`finish`) uses descriptors chained by identity from the verified target root. It checks these items in this order:

1. Look up each candidate again. A missing entry, read error, symlink, or different identity leaves the whole target alone. Walk each directory candidate that the pass walked earlier to check for markers again. Do not walk an aged regular file such as a `.dsym.tar` for markers. It must still be the planned entry and not a link.
2. For a sweep, check the markers in every ancestor again. List a directory again if its modification time changed. The ancestor chain must end at the same parent descriptor. An ordinary trim never checks ancestor markers, in planning or apply.
3. Open the target again by path. Check that it is the same root. Under that root, check each retained parent against the directory its path now names. Do this after all other reads.

A marker that ferric finds after the earlier walk stops the pass. A stale parent at the last check also stops it in both trim modes. In either case ferric leaves the whole target alone and writes no record. The next pass checks the target again.

An ordinary trim can reject one item before the record. Examples include an aside name over 255 bytes, a failed deep check, or a mount point. ferric does not check markers again in that item. It does not record, rename, or delete that item. If a sweep rejects any candidate, it stops for the whole target.

ferric renames entries through the verified parent descriptors. Just before each rename, it checks the identity of the entry at the name. This applies to each trim item and to `W/target` for a whole-target delete. ferric does not move a replacement that it finds. The rename cannot bind to an inode, so a race remains between the check and the call.

A whole-target delete can find a different directory at `W/target`. If ferric cannot make the undo of its record durable, it reports a failure and its cause. The disk can then hold the `deleting` record or the `active` record. Both describe a target that did not move. Keeping the `deleting` record authoritative until the undo is durable is separate work.

#### Remaining race windows

The marker reads do not form one atomic snapshot. A new marker in a candidate or ancestor can escape detection after its final check. This includes markers that appear while ferric reads other candidates. The later reads, record write, and rename all take time.
This window also exists on main. The pass only narrows it. It is not a gap caused by using only stat checks. The planned check after the rename addresses this race. A parent can also move between the last check and the rename.

#### Descriptor and entry limits

The pass keeps one open descriptor per distinct parent, not one per candidate. Examples are `debug/incremental` and `release/incremental`. It uses at most two more descriptors while it opens a chain. More than 64 such parents stops either trim mode for the whole target. ferric writes no record and renames nothing. The next pass can check the target again.

The pass charges every listing under the locks to one budget of 2,000,000 entries per target. This includes ancestor listings, deep walks, marker walks, re-reads, allowlist name checks, and the `.cargo-lock` scan. All listings use directory descriptors. No separate limit applies at half the budget.

- The allowlist check streams each directory once per identity and modification time, not once per candidate. It keeps only the names it needs.
- The `.cargo-lock` scan streams each directory and keeps only the directories it finds. Before a whole-target rename, ferric checks that both this scan and the scan after the rename fit the same budget.
- A listing stops at the entry limit. It does not read the entire directory first. When the budget runs out, all later listings fail. A read error never means the directory is empty.
- If a re-read cannot finish within the budget, ferric leaves the target alone for the next pass. A walk that exceeds the limit counts as a marker veto or a failed deep check, as applicable.

### The allowlist

The sweep permits only these directories:

- `W/target/<profile>/incremental/<crate>-<hash>`
- `W/target/<triple>/<profile>/incremental/<crate>-<hash>`

The `<profile>` must also contain Cargo's `.fingerprint/` and `build/` directories. ferric checks each directory from `W/target` down with lstat. It does not follow links.
The sweep refuses every other layout. Examples include other names, `incremental.kache-auto/`, `check/<profile>`, `check/<triple>/<profile>`, and linked directories. It also refuses profiles without `.fingerprint/` and `build/`. The plan lists each refusal with its path and reason.

A `<triple>` must be a built-in rustc target name from `rustc --print target-list`. `Rust-Analyzer`, `foo-bar`, and `x86_64-not-a-target` do not qualify. The sweep never selects a custom target unless its spec file stem is a built-in target name. For example, `x86_64-unknown-linux-gnu.json` has the stem `x86_64-unknown-linux-gnu`. The sweep can select that layout but removes only incremental cache data.

#### Plan checks

Both prune modes walk through directory descriptors from the root. The size, newest-time, largest-file, and marker walks do not follow links.

- **Size:** Skip entries that vanished or changed. Report 0 if a different directory replaced the parent during the walk. Bind the measured size to the entry it describes.
- **Newest time:** Return no timestamp on a read failure. Do the same if an entry disappears, changes identity, or moves. Also do this if a file or directory changes time or size. Without a timestamp, no cutoff makes the entry aged, not even zero days.
- **Largest file:** Leave the target alone if the walk cannot measure its largest file. Report the path and cause.
- **Markers:** Compare marker names without case. Treat an unreadable directory or a change as a marker veto. This includes an entry that disappeared, moved, or changed identity, and a directory whose time changed after its listing. A missing or different candidate also counts as a marker veto.

The original planner still decides the veto for an oversized file and the set of candidates. A second walk measures each candidate below `W/target` through directory descriptors without following links. If either walk vetoes the target, apply selects nothing. Otherwise, a candidate must match in both path and identity. The second walk can only remove candidates.

A changed or unreadable candidate, a candidate deeper than 32 levels during measurement, or a directory that cannot be listed vetoes the whole target. Oversized files also veto the whole target. The plan gives the exact path and cause even for a nested failure: `left alone: <path>: <reason>`. The detached worker reports it as `prune.incremental_plan` without the opt-in or `prune.incremental_left_alone` with it.

The planner checks candidate markers before selecting any in a dry run or an apply plan. It checks the cap and the oversize veto again using only candidates that pass both walks. Apply does not check the cap again under the locks. The opt-in delete uses the same planner, so it cannot expand the selection.
Outside the locks, each size, age, and largest-file walk has the same 2,000,000-entry limit. The sweep walk uses that limit for each candidate. The planner's marker walks have no entry limit.

#### Apply checks

Only the [pass under the locks](#one-pass-under-the-locks) selects candidates for apply. It opens ancestor directories one component at a time. It checks each directory at its name after listing it. It refuses the target root itself, paths outside the target, and paths with a `.` or `..` component.
Apply walks each aged or sweep item through the descriptor that the rename uses. An aged item must still qualify by the newest time of anything under it. A sweep candidate must have no file larger than the batch or daily limit.

Some file systems can report a different inode in a directory listing than in `stat`. One example is overlayfs without `xino`. Hard links on APFS are unverified. The strict walks fail and the trim stops when the inode differs.
A file system with one-second timestamps cannot show changes within one second by time alone. The lease, Kache's lock, the `.cargo-lock` check, and the process scan guard that window.

The sweep operates only on `W/target`. It never sweeps a custom root from `CARGO_TARGET_DIR` or `--target-dir`. At build admission, ferric refuses a target inside a Cargo profile's `incremental/` with exit 87. The sweep can clean that directory.
The sweep takes the lease of every registered target that overlaps a candidate, or leaves the target alone. An overlap means either path is inside the other. A ferric target marker in a candidate or on the way down from `W/target` also makes the sweep leave the whole target alone.
The sweep never deletes a whole target. It never touches `deps/` or other items outside the allowlist. It never follows a symlink.

The sweep uses the same locks as other trims. It takes the target lease and Kache's `target-use.lock` exclusively without waiting. If a build holds a lock, ferric skips the target. No build can start while ferric holds the locks.
Under the locks, ferric checks that no build used the target since the plan. It checks every `.cargo-lock` and the processes that run from the items. It then renames the directories aside and deletes them.
Without `--apply`, the sweep previews its actions. Deletion also requires the opt-in. The plan explains each selection. For each target that the sweep acts on, `prune.incremental` lists the planned directories and an upper bound on the bytes freed. The sweep never runs `kache gc`.

### Background sweep

After a heavy build, the shim starts the hidden `ferric prune-sweep` command in the background. It sweeps every target ferric knows, not only the target of the build. Without the opt-in, it only plans. It logs one `prune.incremental_plan` event for each target. The event lists each candidate directory with its bytes and files. It lists each refused path with its reason.

The sweep does not run the live hints provider (`fleet wt hints`). It uses only `managed_roots` evidence. Leases still protect every target. The detached worker does not wait for or stop a child process of its own. It runs under these limits:

- At most once an hour (`$FERRIC_HOME/prune-sweep.last`).
- One at a time across the machine. The worker does not wait for `prune-sweep.lock`.
- In its own session at nice 10, with no input or output. The plan-only sweep throttles disk I/O on macOS.
- Never after a signal stops a build or a cancel ends it.

The shim does not wait for the worker. The worker sends no signals. ferric does not install a LaunchAgent or another service to start it. The background sweep and `--apply` run only on macOS. To disable the sweep, set `[prune] incremental_sweep = false` or `FERRIC_PRUNE_SWEEP=0`. `prune.sweep_started` and `prune.sweep_failed` report the result of each start.

### Delete limits

A large delete can break macOS FSEvents. On 2026-11-17, a 423 GiB delete broke some watch streams until a restart of `fseventsd`. `prune --incremental --apply` and the background sweep use these limits:

- At most `[prune] incremental_batch_gib` (20) per batch. ferric counts each file as it deletes it.
- At least `incremental_pause_secs` (120) after each batch. This also applies if the next batch runs later in a different invocation.
- At most `incremental_day_gib` (100) per UTC day. All runs that day share the limit in `$FERRIC_HOME/prune-sweep.day`.

Before it deletes the first file, ferric reserves the full batch allowance. If the run dies during the batch, the allowance still counts. If ferric cannot save the day's record, it stops deleting. At the daily cap, it stops between files. It does not rename another target aside that day. The remaining data stays aside under the trim record with outcome `deferred`.

ferric leaves a target alone if one file exceeds the batch limit. Set `incremental_limits_allowance = true` to permit larger batches, a higher daily cap, or a shorter pause. Without that setting, ferric uses the default and prints a warning. ferric logs each batch as `prune.batch`.

ferric pauses only after it releases the target locks. Builds do not wait for these pauses. Both kinds of run take `prune-sweep.lock`. A manual `--apply` fails while the background sweep runs. The lock, hourly stamp, and daily record live in `FERRIC_HOME`. Like slots, these limits apply per home. Use one `FERRIC_HOME` per machine.
The worker checks the settings that disable it again at startup. It runs only with the shim mark. To delete by hand, run `ferric prune --incremental --apply`.

### Plan and recovery records

Only a sweep plan writes a `sweeping` record. An ordinary trim writes `trimming`, even with a paced delete. Recovery always leaves `sweeping` records and their asides for a person to clear. This applies to a later pass, `ferric prune --apply`, `ferric prune --incremental --apply`, and the background sweep.
The event `prune.incremental_leftover_skipped` reports the target and its canonical directories and asides inside the target. It counts other paths without writing them. A future sweep design will check each item before it deletes it. A sweep never finishes an ordinary prune's leftovers, such as a whole target, an aged entry, or a dSYM copy.

ferric applies only the plan that the planner made. If the action or items change, ferric skips the plan and reports why. It checks for tampering with a hash and a random per-process key, not a cryptographic signature.
ferric makes and applies a plan in the same process. A plan has no file form. Recovery after restart reads registry records, never a plan.
A trim renames its items aside before deletion. After a pruner dies, the next `--apply` finishes work only from the registry record, not a directory name alone. This does not apply to `sweeping` records. ferric clears a record only after it syncs each directory that changed. If a trim item's directory is gone, ferric syncs the nearest directory that still exists.

### The lease

Each target has a lease, `$FERRIC_HOME/leases/<id>.lock`. ferric never deletes it. The build takes a shared lease after its slots. The holder keeps the lease. The pruner takes an exclusive lease and Kache's `target-use.lock` without waiting. If either lock is busy, the pruner skips the target for this pass.
If prune removes the target during the lease wait, the build releases all locks. It enters admission again as a new target. The lease wait lasts at most 60 s. Then the build returns its slots (`lease.wait_timeout`) and enters admission again. A stopped or stuck pruner cannot keep the slots.

#### Surviving build processes

If Cargo dies while processes it started still run, the holder returns the slots at once. For example, a `rustc` process can survive. The holder keeps the lease while a survivor or a process in the build group still runs. This is a lingering lease.
The shim first takes the last tree snapshot. It then checks the build's process group. A group member that started with or after the build counts. An unreadable member also counts. A member that forks and exits between the snapshot and its check cannot by itself release the lease.
On macOS, one `proc_listpids` call reads the group. Linux reads `/proc` one process at a time and does not have that guarantee. [Prune apply currently runs only on macOS](#linux-limit).

The lingering holder leaves the group. It queries the kernel with one atomic call (`kill(-group, 0)`). A sequence of forks and exits cannot escape that check by occurring between scans. Only `ESRCH` means empty. Any other error, including inspection failure, counts as running.
Before it leaves the group, the holder reads the leader's pid and start time to identify it. The kernel does not give a new process a pid that a group still uses. A new process with that number proves the old group is empty. The new group does not count. If the holder cannot leave the old group, it stays and keeps the lease.

Any group member extends the lease, even an older process such as the shell that ran Cargo. ferric does not follow a process that leaves the group with `setsid`. See the [trust boundary](#trust-boundary).
The transfer starts with a short request. The list of survivors follows in short lines, so no list is too long for the transfer. Once the holder reads the first request, it lingers regardless of what happens next.
If the holder cannot accept the transfer, for example if it is stopped, a replacement keeper takes the lease first. ferric then kills the old holder. The events `lease.lingering`, `lease.replaced`, and `lease.handoff_failed` show the result.

### Whole-target deletion

ferric uses this order:

1. Record the aside path, target device, and inode in the registry with state `deleting`.
2. Rename the target to `W/.target.ferric-removing-<pid>-<ts>-<random>`. The name has 16 random hex digits. On macOS, `renameatx_np` with `RENAME_EXCL` prevents replacement of an existing entry.
3. Require no source at the root of the aside copy: no `Cargo.toml` or `.git`. Require the same device and inode as the recorded target. Require no held `.cargo-lock` in any directory at depths 1 to 3. Open locks without blocking or following a symlink. Require that no process has its executable or cwd in the copy.

If any check fails, ferric does not delete the copy. It renames the copy back. If a target already exists at that name, ferric leaves the aside as a `conflict` for a person. It never deletes a conflict automatically.
Only if all checks pass does ferric record `deleted` and release both locks. Before it deletes the copy, it checks the entire copy for `.git` again. Someone could have added a checkout after planning. If ferric finds `.git`, the copy stays as a `conflict`. ferric retries a failed conflict write.

ferric leaves symlink items, such as a `.dSYM` link, out of the process scan. A symlink is never an executable or a cwd.

### Trust boundary

Prune protects against its own selection errors, symlink and mount redirection, and races with builds. It does not protect against a hostile process of the same user. Such a process can rename another file or directory into an aside or into a trim item's place between the check and unlink. ferric then deletes that entry. That process could also delete the data itself.
Each destructive step uses a directory descriptor and checks the identity of what it opens. It does not cross a symlink or mount point. This narrows the race. POSIX has no call to unlink only if the inode matches.

### Linux limit

An unreadable path for a process of this user counts as in use. Linux hides the paths of a non-dumpable process, such as `systemd --user` or `ssh-agent`. Thus the process check on most Linux hosts would force each delete or trim to restore the item or skip it. It fails closed and deletes nothing.
`ferric prune --apply` also refuses on any OS other than macOS before it deletes an item or finishes a leftover. The dry run still reports.

On macOS, ferric can see each process executable. If libproc returns 0 with errno set, ferric treats it as in use. A list that omits the scanning process also counts as in use.
