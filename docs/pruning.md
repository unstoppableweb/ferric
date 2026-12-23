# Target pruning

> **Removal is turned off in this version.** `ferric prune` prints a plan
> and deletes nothing. Ferric refuses `--apply` even with
> `incremental_delete = true`. The removal sections below are inactive.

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
exception: if a fresh, complete answer fails a worktree path or
duplicate check, ordinary prune leaves each valid `busy`, `failed`,
`live` or `unknown` worktree alone. Ordinary prune reads hints again
before each apply. If the evidence disappears or changes, it skips the
planned action rather than switching rules.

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
- The `.cargo-lock` scan streams each directory and keeps only the directories it finds. It stays on the device of the target root: a directory or a lock file on another device leaves the target alone. A scan does not see a directory that is created after the scan has listed its parent. Before it writes a record, ferric uses the first scan to budget for the later lock checks. It scans again and checks the held names just before the record. After the renames it scans again, checks each directory that had no lock, and checks the held names once more. The reservation guarantees enough work for these checks only if the scanned tree is unchanged. If the budget has no room, ferric leaves the target alone. If the tree grows and a check runs out of budget after the renames, ferric rolls back the renames.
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

The sweep uses the same locks as other trims. It takes the target lease and Kache's `target-use.lock` exclusively, with a brief bounded retry for each (about 180 ms). If either lock stays busy, ferric skips the target. No build can start while ferric holds the locks.
Under the locks, ferric checks that no build used the target since the plan. Apply skips an unreadable use counter, and the sweep also checks the counter from its start. Idle checks use the newer of the recorded last use time and the counter file's modification time. It scans the target root and the directories at depths 1 to 3 for `.cargo-lock` files, takes each one without waiting, and keeps them until the renamed copies are verified. Just before the record it scans the target again, and after the renames it checks the held locks once more. It also checks the processes that run from the items. It then renames the directories aside and deletes them.
Without `--apply`, the sweep previews its actions. Deletion also requires the opt-in. The plan explains each selection. For each target that the sweep acts on, `prune.incremental` lists the planned directories and an upper bound on the bytes freed. The sweep never runs `kache gc`.

### Background sweep

After a heavy build, the shim starts the hidden `ferric prune-sweep` command in the background. It sweeps every target ferric knows, not only the target of the build. Without the opt-in, it only plans. It logs one `prune.incremental_plan` event for each target. The event lists each candidate directory with its bytes and files. It lists each refused path with its reason.

The sweep does not run the live hints provider (`fleet wt hints`). It uses only `managed_roots` evidence. Leases still protect every target. The detached worker does not wait for or stop a child process of its own. It runs under these limits:

- At most one attempt an hour, even if the attempt fails (`$FERRIC_HOME/prune-sweep.last`).
- One at a time across the machine. The worker waits at most 2 s for `prune-sweep.lock`.
- One worker for each hourly start. A second worker for the same start does not sweep.
- In its own session at nice 10, with no input or output. The plan-only sweep throttles disk I/O on macOS.
- Never from a nested build or after a signal stops a build or a cancel ends it.

The shim does not wait for the worker. The worker sends no signals. ferric does not install a LaunchAgent or another service to start it. The background sweep and `--apply` run only on macOS. To disable the sweep, set `[prune] incremental_sweep = false` or `FERRIC_PRUNE_SWEEP=0`. `prune.sweep_started` records a spawn. `prune.sweep_claimed` records a worker that took the lock. `prune.sweep_failed` names the stage that failed.

### Delete limits

Only a person may run `ferric prune --apply`; agents must never run it.

A large delete can break macOS FSEvents. On 2026-11-17, a 423 GiB delete broke some watch streams until a restart of `fseventsd`. `prune --incremental --apply` and the background sweep use these limits:

- At most `[prune] incremental_batch_gib` (20) per batch. ferric counts each file as it deletes it.
- At least `incremental_pause_secs` (120) after each batch. This also applies if the next batch runs later in a different invocation.
- At most `incremental_day_gib` (100) per UTC day. All runs that day share the limit in `$FERRIC_HOME/prune-sweep.day`.

Before it deletes the first file, ferric reserves the full batch allowance. If the run dies during the batch, the allowance still counts. If ferric cannot save the day's record, it stops deleting. At the daily cap, it stops between files. It does not rename another target aside that day. The remaining data stays aside under the trim record with outcome `deferred`.

ferric leaves a target alone if one file exceeds the batch limit. Set `incremental_limits_allowance = true` to permit larger batches, a higher daily cap, or a shorter pause. Without that setting, ferric uses the default and prints a warning. ferric logs each batch as `prune.batch`.

ferric pauses only after it releases the target locks. Builds do not wait for these pauses. Both kinds of run take `prune-sweep.lock`. A manual `--apply` fails while the background sweep runs. The lock, hourly stamp, and daily record live in `FERRIC_HOME`. Like slots, these limits apply per home. Use one `FERRIC_HOME` per machine.
The worker checks the settings that disable it again at startup. It runs only with the shim mark. To delete by hand, run `ferric prune --incremental --apply`.

### Plan and recovery records

A sweep writes a `sweeping` record. An ordinary trim also writes `sweeping`, with `held` set, before its renames. After verification it writes `trimming`, even with a paced delete. An incomplete rollback can leave a held `sweeping` record. Recovery always leaves `sweeping` records and their asides for a person to clear. This applies to a later pass, `ferric prune --apply`, `ferric prune --incremental --apply`, and the background sweep.
The event `prune.incremental_leftover_skipped` reports the target and its canonical directories and asides inside the target. It counts other paths without writing them. A future sweep design will check each item before it deletes it. A sweep never finishes an ordinary prune's leftovers, such as a whole target, an aged entry, or a dSYM copy.

ferric applies only the plan that the planner made. If the action or items change, ferric skips the plan and reports why. It checks for tampering with a hash and a random per-process key, not a cryptographic signature.
ferric makes and applies a plan in the same process. A plan has no file form. Recovery after restart reads registry records, never a plan.
A trim renames its items aside before deletion. After a pruner dies, the next `--apply` finishes work only from the registry record, not a directory name alone. This does not apply to `sweeping` records. ferric clears a record only after it syncs each directory that changed. If a trim item's directory is gone, ferric syncs the nearest directory that still exists. An item counts as gone only when nothing is at its path and directories of the target, opened one by one with no symlink and each the entry that was seen for its name, show that its name is not there; any other result leaves the item and its record for a later pass. Before it deletes a copy, ferric checks these together: the open parent of each copy that it found, each directory that showed a name missing (and that name), and the target root. Each one is still the directory that its path names and that the target root leads to, and each missing name is still missing. A check that cannot be made leaves every copy and the record. The clear of the record takes the lease again and runs the same check inside it, with the names of the copies that the pass deleted included. A check that fails at the clear keeps the record; the outcome is a skip or a failure, never done, and it does not bring back a copy that was deleted. The checks read one directory after another. A change after a check and before the delete, or between the check and the write of the record, is not covered.
Recovery deletes a `trimming` aside only if the copy matches the record and a bounded marker check passes. It keeps one descriptor per distinct parent, including directories that prove a name is absent. More than 64 such directories leave every copy and the record for a later pass. Recovery takes and checks the same `.cargo-lock` files as a trim. Before it stages a claim, recovery reserves work and checks for enough free descriptors to repeat the marker checks on unchanged copies. If either check fails, the copies and the `trimming` record stay for a later pass. Recovery holds the locks while it records the claim, moves the copies and verifies them. It releases them before deletion. If a lock is busy, a lock check fails or the scan finds more than 256 locks, recovery leaves every copy and the record for a later pass.

An ordinary trim and recovery can each hold up to 64 parent descriptors and 256 Cargo locks. Claim verification needs one more descriptor per directory on the deepest marker walk, plus two for the claim directory and the current listing. These count with all other open descriptors against the process soft limit (`RLIMIT_NOFILE`, for example 256 on macOS). If the descriptor check cannot open enough descriptors, recovery skips the target and keeps the copies and the `trimming` record. If an ordinary trim runs out of descriptors during claim verification, it holds the claim and leaves the copies in place.

A copy that fails its own check stays aside with its record, and the outcome and a `prune.action` event report how many copies stay and their bytes. A copy that the delete refuses before it starts is counted as kept: it frees no bytes, the outcome is a skip, and `kache gc` does not run for it. A copy whose size is not known is not deleted. For a `trimming` record (before a `claiming` record is written), every later unpaced `ferric prune --apply` checks it again and deletes it once it passes, and a person can also remove it so the next pass clears the record. Once a `claiming` record is held, do not delete or move its paths by hand (see [Held removal claims](#held-removal-claims) below).

### Held removal claims

Recovery holds the batch if a claim does not match a trim item, paths overlap, versions differ, a reserved `.ferric-claim-` name is invalid, or a link, identity mismatch, read error or work limit prevents verification.

Every trim writer takes the nonblocking trim-removal lock before the target lease and Kache lock, and keeps it through claim publication, cleanup, and the final record update. Builds never take this lock. If another pruner holds the trim removal lock, ferric skips the target, reports `another pruner holds the trim removal lock` and exits with status 0.

Whole-target deletion, unpaced ordinary trim after W2, and unpaced recovery of `deleting` or `trimming` records use an owner-only claim directory on the same filesystem. Trim claims use `.ferric-claim-v2-<16 hex>`; whole-target claims keep `.ferric-claim-<16 hex>`. The v2 marker shows that the writer held the trim removal lock at publication. It does not exclude older writers. The [stopped-writer cutover](operations.md#cutover-contract-for-the-record-model) applies to both names. Paced ordinary trim keeps the verified `trimming` record so budget-deferred copies stay retryable and removes directly at the aside name; a paced recovery pass skips ordinary `trimming` records (including budget-deferred copies left by paced trim), which a later unpaced `ferric prune --apply` finishes. Creating a claim directory requires a free inode on that filesystem. While holding the lease, ferric records both paths and their expected identities in a `claiming` record before it renames each copy. It verifies each claimed copy by descriptor and syncs both parent directories before it releases the lease. A failed check, sync, or removal can leave the claim record; external commands that move or replace the worktree, target, or claim directory must not run while a prune is active. For a `claiming` record whose previous record is `trimming`, unpaced recovery checks the recorded parents by descriptor. It clears the claim only after it verifies that all claimed copies, original aside names and private removal names are absent; this verified-absence clear does not depend on the claim directory name. A verified empty claim directory counts as absent and stays on disk. Recovery preserves every unclaimed item in `trimming`. Recovery holds surviving trim copies and keeps the record. For a valid v2 batch with a surviving copy, the report says `removal claim held: trim claim removal is not available. Do not delete or move these paths by hand.` It does not list copy paths for this hold. Claim recovery deletes and moves no data. A work limit during post-claim verification produces a separate skip from a marker veto. During unpaced ordinary trim or `trimming` recovery, if some copies stay aside and every claimed copy is durably gone, ferric restores a retryable `trimming` record for the remaining copies; if that restore write fails before the registry rename, the `claiming` record stays, and if it fails after the rename (a directory sync error), `pending.kind` names the record that is current. Do not delete or move anything named in a held claim by hand. Recovery skips a whole-target `claiming` record (previous record `deleting`), and no supported ferric tool resolves one (`ferric targets forget` refuses any `claiming` record and leaves it on disk); after any active prune has stopped, read the record again, and leave any remaining whole-target claim and its files untouched (it keeps upgrades and downgrades blocked).

Do not downgrade while a `claiming` record is held. Public revisions before `a382509` cannot decode `claiming` and omit the registration from `ferric targets --json`.
Revision `4337261` was the first public revision to skip writing a registration that a build could not decode. That protection applies to build writes only; it does not make the revision a safe downgrade target.
Stop all builds and pruners, run the inventory in [Cutover contract for the record model](operations.md#cutover-contract-for-the-record-model), and verify that zero pending or unreadable records remain before downgrading.

For both ordinary trim and `trimming` recovery, the writer records the v2 directory name before the move into that directory. After each unpaced trim copy removal, ferric takes the exclusive target lease briefly. For each target, trim and recovery have separate retry windows, even in the same command. In each window, ferric requests up to nine 20 ms sleeps across all cleanup retries (180 ms in total). The actual wait can be longer. It opens the registration under each lease. It reuses a match only for the same open file, unchanged file metadata and the same pending record. It removes the empty claim directory only if the same claim is pending. A busy lease leaves the directory and claim in place. The result is partial even for a zero-byte copy. If another pruner clears the claim, ferric leaves the directory and registration unchanged. If unpaced trim or unpaced recovery finds a replacement record, ferric reports the removed bytes and notes that a different record is pending. Paced trim does not report a replacement at the final check. If a parent directory sync fails, trim skips the final check. For a partial removal in a paced or unpaced trim, ferric counts only the allocated bytes of files it unlinks, not the planned size or the bytes reserved before an unlink. If removal fails after an unlink, both trim and recovery report `partial` in the `prune.action` event for that item, even if the unlink freed zero bytes. If the work limit stops verification after the claim, ferric holds the claim and lists its paths for inspection. A marker veto or work limit at this step produces one skipped trim action per held copy and per refused item. Do not delete or move the held paths by hand.

If a trim cannot complete a removal claim, the outcome reports the failure first, then the totals for the retained copies. After releasing the locks, ferric emits one skipped `prune.action` per copy in the attempted batch (`action` is `trim` during apply and `finish` during recovery). The path is the last known name: the claim path for a copy already moved, otherwise the aside path. `bytes` is zero. `aside_bytes` is the earlier allocated size, including a measured zero, or `null` if the measurement was incomplete or ferric cannot confirm the identities of the copy and its parent directories.

### Verify after the renames

After ALL the renames of a pass, and before anything is deleted, every renamed copy is verified under the locks: it is still the planned entry (not a link), a directory copy holds no ferric target marker (walked through its open parent, within the one budget), and, in a sweep, the ancestors and the root and kept parents are checked again. The verify also scans the target for `.cargo-lock` files again: it finds the held locks and no other, each held name still leads to the file that is held, and no directory that had no lock has one now. Until that verify has passed, an ordinary trim's record on disk is a `sweeping` record with `held` set (recovery never removes it), so a crash or a failed write before the verify can never lead a later pass to delete an unverified copy; the `trimming` record that recovery finishes is written only after the verify, and a rename that could not be made durable counts as a failure. If anything fails, or cannot be read or finished, ALL the copies of the pass go back to their names (a copy goes back only if it is still the entry seen right after its rename and its old name is free); a copy that cannot go back stays aside under a `sweeping` record whose `held` field says why, for a person, and recovery never removes it.

`held` and `causes` are optional fields of `sweeping`, not new record kinds. An ordinary `prune --apply` can leave a held record after a rollback even when incremental deletion is off.
In pre-public revisions `e33c454` through `08b3e29` inclusive, paced recovery can delete eligible `sweeping` asides when incremental deletion is on. Revision `495a851` was the first to refuse that recovery.
Keep the binary and `config.toml` together. An older binary must run with `incremental_delete = false` while any `sweeping` record exists.
This setting does not replace the [cutover inventory](operations.md#cutover-contract-for-the-record-model).

### The record of a trim (W1 to W4)

A trim writes its record in four steps, and recovery never removes a `sweeping` record. The record that stands before the verify is one that recovery never finishes; the one that recovery finishes (`trimming`) is written only after the verify, and names only the copies that were moved and verified. Every record write is one helper (`write_observed`): when it fails for any reason, the registry is READ BACK and the outcome acts on what it holds (absent, unreadable, the old entry or the new one), never on what the error is assumed to mean. W2 writes only when three identities agree for every copy: the plan, the first observation right after the rename, and the later observation in the verify. The roll-back keeps two things apart: the last DURABLE record (W1) and what the read-back said about W2 (not written, old, new, absent or unreadable). A later pass is promised only for a finishable record that was read back; any other record is for a person.

| Write | When | What it writes | Fails BEFORE the registry rename (the old record is intact) | Fails AFTER the registry rename (the new record landed; only the directory sync failed) |
| --- | --- | --- | --- | --- |
| W1 | Before any rename | A `sweeping` record that lists every planned item and has `held` set ("not verified yet"). A sweep writes its `sweeping` record. | Nothing was moved. The outcome says so, and the old record is intact. | Nothing was moved. The active record is restored (W4, up to 3 tries). If that fails too, the outcome says that the `sweeping` record may remain, that recovery leaves it, and how to clear it: `ferric targets forget <T>`. |
| W2 | After the verify of the renamed copies | The finishable `trimming` record, which names ONLY the copies that were moved and verified. | All copies go back (W3 or W4); the W1 record is what the registry holds. | All copies go back; the finishable record may be on disk (read back as new, or unreadable), so W3 must replace it before any copy is called held, and if W3 cannot, the outcome says there is NO durable hold. |
| W3 | A copy cannot go back, or its parent could not be synced | A `sweeping` record that lists those copies, with the identity seen at each, the cause of EVERY copy in `held` (the record is a private file: it has the paths and the detail; read the copy paths there), and one structured cause code per copy in `causes`. A message and an event show only the fixed causes and how many copies have each one (counted from `causes`, never from the text; a record without `causes` has no counts). A lookup of an old name that fails is reported as "can't be checked", never as "taken". | The older record stays on disk. The outcome names it, as it was read back. | The held record is visible. The outcome says that its directory sync failed, and which older record may come back after a crash. |
| W4 | Every copy went back, or every copy was deleted (the clear after a finished trim) | The active entry, with no record. | If the registration is absent or its pending record is already clear when ferric checks it, ferric leaves it alone and reports an unconfirmed update. Recovery reports a partial result if it removed a copy, even one of zero bytes, and a skip if it removed none. On a write error the outcome says what the read-back saw. A later pass can finish a trimming record. A held or unreadable record needs a person. | The clear is visible, but not durable; the older record may come back after a crash. |

Where each write is tried again, it is tried up to 3 times. A failure that leaves a `sweeping` record that no copy needs is cleared by `ferric targets forget <T>` (it drops the registration; the next build registers the target again; make sure that no renamed copy is left aside for it first). Run `sync` before you clear a record. If a copy has the cause `parent_not_synced` or a parent directory could not be synced, keep the record until you sync those parents and reconcile every recorded copy. Recovery skips unreadable registrations; reconcile them as step 2 of [Upgrade ferric](operations.md#upgrade-ferric) describes. Use the home that the failed prune used for every recovery step, and stop all builds and sweeps before you change a registration by hand. If the lease could not be taken, leave the record and fix the lease access error first; if the lease is busy, wait for its holder. A target that is skipped because of a held record names the held reason and points to [The record of a trim (W1 to W4)](#the-record-of-a-trim-w1-to-w4). `ferric targets forget <T>` is bound to the registration that it checked: it reads the file's identity and its text from ONE open file, refuses a registration that records another target (also when the whole record can't be decoded), refuses while a build or a prune holds the target's lease, and removes the file only if it is still that file (a registration that was replaced meanwhile stays, and the command fails). An event about a held record (the one that creates the hold, and the later skip) carries only the fixed causes and how many copies have each one; the paths and the detail go to stdout and stay in the record. This model is the contract of the trim path; the whole-target delete record and recovery are separate changes.

The cutover contract for this record model is in [Upgrade ferric](operations.md#cutover-contract-for-the-record-model).

### The lease

Each target has a lease, `$FERRIC_HOME/leases/<id>.lock`. ferric never deletes it. The build takes a shared lease after its slots. The holder keeps the lease. The pruner takes an exclusive lease and Kache's `target-use.lock`. For each lock, it makes up to 10 attempts, 20 ms apart (about 180 ms of retries). If either lock stays busy, the pruner skips the target for this pass.

Before it takes the lease, a trim writer tries `$FERRIC_HOME/leases/<id>.trim` once. Contention skips the target. An error opening this file or an I/O error taking the lock fails the target.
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

Before step 1, ferric scans the target root and the directories at depths 1 to 3 for `.cargo-lock` files, through directory descriptors and never through a symlink. More than 256 locks leaves the target alone. Unlike the target lease and Kache's lock, each Cargo lock gets one attempt without a retry. If Cargo holds one, ferric leaves the target alone. Otherwise, ferric keeps the locks until it verifies the renamed copy. Just before step 1 it scans the target again. A `.cargo-lock` where there was none (in a directory that had none, or in a new one), or a held name that leads to another file, leaves the target alone.

ferric uses this order:

1. Record the aside path, target device, and inode in the registry with state `deleting`.
2. Rename the target to `W/.target.ferric-removing-<pid>-<ts>-<random>`. The name has 16 random hex digits. On macOS, `renameatx_np` with `RENAME_EXCL` prevents replacement of an existing entry.
3. Require no source at the root of the aside copy: no `Cargo.toml` or `.git`. Require the same device and inode as the recorded target. Scan the copy for `.cargo-lock` files: the held locks and no other must be there, each name must lead to the file that is held (no lock is taken again), and each directory that had no lock must still have none. Require that no process has its executable or cwd in the copy.

Recovery of a leftover whole-target copy holds the lease and Kache's lock, but keeps no set of Cargo locks. Before it removes the copy, it syncs the worktree directory; if that fails, the copy and the record stay for a later pass. It probes each `.cargo-lock` of the copy one by one and lets each go at once, with no limit on their number. A lock that is gone, or is another file than the scanned one, fails the probe, and the copy stays for a later pass. If the aside copy is absent, recovery clears the `deleting` record only when the worktree matches the worktree identity recorded in that `deleting` record; an older `deleting` record with no recorded worktree identity is not cleared on absence and stays for a person to reconcile.

If any check in steps 1 to 3 fails, ferric does not delete the copy. A rename that cannot be made durable counts as a failed check. It renames the copy back. If a target already exists at that name, ferric leaves the aside as a `conflict` for a person. A copy that is not the directory that ferric renamed, as checked just before the rename back, is not renamed back: it is left as a `conflict`, whatever else is wrong with it. It never deletes a conflict automatically.
When the checks pass, ferric creates an owner-only `.ferric-claim-<16 hex>` directory on the same filesystem for both whole-target deletion and `deleting` recovery, writes a `claiming` record, moves the copy into the claim directory, verifies it by descriptor, and syncs both parent directories. Creating the claim directory requires a free inode on the worktree filesystem (including during whole-target recovery). If staging fails or the claim write fails before `claiming` is published, ferric leaves the copy at the original aside under the `deleting` record so a later `ferric prune --apply` can retry it. After `claiming` is published, any failed check, rename, or sync leaves the `claiming` record and both recorded paths for a person to inspect. After a write error, inspect `pending.kind` in the registration because `claiming` may have landed despite a sync failure. When the claim step succeeds, ferric releases both locks. It checks the recorded identities of the worktree, claim directory, and copy before and after it scans the copy for `.git`. If ferric finds `.git` and the identities still match, it keeps the copy and records a `conflict` with both claim paths. Ferric retries a failed conflict write.

Whole-target prune and recovery assume that nothing moves or replaces the worktree, its claim directory, or the copy while a whole-target prune or recovery is active, including after it releases the target lease to scan and remove the claimed copy. Builds hold the target lease shared and prune holds it exclusive for registry updates and the claim step (not while scanning and removing the claimed copy); an external command that moves or removes the worktree does not wait on the lease and must not run while a prune is active. Identity checks before each step and at each directory level remain as defense in depth.

ferric leaves symlink items, such as a `.dSYM` link, out of the process scan. A symlink is never an executable or a cwd.

### Trust boundary

Prune protects against its own selection errors, symlink and mount redirection, and races with builds. It does not protect against a hostile process of the same user. Such a process can rename another file or directory into an aside or into a trim item's place between the check and unlink. ferric then deletes that entry. That process could also delete the data itself.
Each destructive step uses a directory descriptor and checks the identity of what it opens. It does not cross a symlink or mount point. This narrows the race. POSIX has no call to unlink only if the inode matches.

### Linux limit

An unreadable path for a process of this user counts as in use. Linux hides the paths of a non-dumpable process, such as `systemd --user` or `ssh-agent`. Thus the process check on most Linux hosts would force each delete or trim to restore the item or skip it. It fails closed and deletes nothing.
`ferric prune --apply` also refuses on any OS other than macOS before it deletes an item or finishes a leftover. The dry run still reports.

On macOS, ferric can see each process executable. If libproc returns 0 with errno set, ferric treats it as in use. A list that omits the scanning process also counts as in use.
