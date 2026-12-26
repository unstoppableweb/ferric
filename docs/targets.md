# Build targets and worktree hints

## Targets and worktree paths

ferric marks a target as standard only if the path is verified, its
canonical path is `<workspace root>/target` and its raw path is not a
symlink.
Prune requires `<worktree>/target`.
It does not move a target to a new build path. A moved target passes Cargo's freshness check. Its test binaries still run the `CARGO_BIN_EXE_*` programs at the old path.

For heavy commands, ferric uses `--target-dir` or the target reported by
`cargo metadata`. If metadata fails or omits the target and there are no
config-bearing arguments, ferric still accepts `--target-dir`, then
`CARGO_TARGET_DIR`, then `CARGO_BUILD_TARGET_DIR`. For a verified path,
ferric writes `.ferric-target.json` in the target and registers it under
`$FERRIC_HOME/targets/`. If the target is missing, Cargo creates it first.

If the only fallback is `<workspace root>/target`, ferric warns
(`target.unverified`) and checks and leases that guess. Cargo may write
elsewhere, so the lease and free-space check may not cover the actual
output. ferric does not create, mark or register the guess, even if the
directory exists after the build. For ordinary builds, ferric skips its
own seed admission and reporting for the guess. This does not disable
seeding in Kache: the shared config sets `seed_new_targets = true`.

For an existing registration, ferric counts a possible use without
rewriting the registration. The incremental plan and the whole-target
plan based only on `managed_roots` use the counter file's modification
time to check how long the target has been idle.

ferric refuses the build with exit 87 in these cases:
- The marker names a different path. The target moved or came from a copy.
- The target belongs to a different worktree or lies outside its worktree, such as a shared `CARGO_TARGET_DIR`.
- The target is source, contains source, or is a symlink.
- The command has config-bearing arguments such as `--config` and
  `cargo metadata` fails or omits the target needed for resolution.
- When metadata fails or omits the target, the effective fallback
  variable (`CARGO_TARGET_DIR` or `CARGO_BUILD_TARGET_DIR`) is empty.

For a separate Cargo build directory, ferric checks the path for
symlinks, source, worktree boundaries, profile `incremental/` paths
and moved or unreadable markers. ferric refuses an empty build-directory
path value (exit 87). When `cargo metadata` succeeds, a reported
`build_directory` outside the worktree also causes exit 87, including
a template expanded to a cache path.

If metadata fails, config-bearing arguments prevent fallback. Without
them, ferric checks `CARGO_BUILD_BUILD_DIR` even with `--target-dir`,
but skips an unexpanded `{...}` template. If metadata succeeds but
omits `build_directory`, ferric checks the variable and refuses an
unexpanded template. With `--config`, it omits that fallback instead.

Only the target gets a lease, marker and registration. A build
directory can be inside the target, such as `target/check`, or
elsewhere in the same worktree. It must not contain the target or
overlap another registered target. If ferric cannot check the
registry, it refuses the separate directory.

Under the target lease, ferric records active output claims in
`$FERRIC_HOME/leases/`. Across different targets, a separate build
directory must not overlap an active target or build directory.
A conflict or unreadable claims file refuses admission (exit 87).
Each invocation holds its own claim lock. A holder keeps it with
the target lease while build processes
linger. A later check reuses unlocked claims, even after a crash.
Neither output may use the worktree's `.target.ferric-removing-`
namespace reserved for renamed targets.

On macOS, ferric compares existing directory identities and checks
the volume's case rules for missing ASCII names. Missing non-ASCII
names can count as overlaps even on case-sensitive volumes. On Linux,
output paths require bytewise name matching. Do not use outputs on
case-folded directories or case-insensitive mounts such as VFAT or
exFAT: ferric cannot detect all aliases there.

ferric never discards a damaged, oversized or incompatible claims
file. To repair it, stop all ferric builds and prunes, and confirm
that no `leases/*.lock` or `leases/output-*.claim` lock is held.
`ferric leases` probes only `leases/*.lock` files and cannot show
`leases/output-*.claim` locks, and ferric has no command that inspects
output claim locks. Only after all holders have exited, remove
`leases/outputs.json` under `$FERRIC_HOME`. The next build that
claims an output recreates it. Keep the lock files.

`cargo install <crate>`, commands with an empty `--target-dir` (`--target-dir ""`
or `--target-dir=`), and commands for crates with no workspace or no
git checkout pass through. They take a slot. ferric does not
register a target for them, and takes no target lease and no output
claim for them. In a git checkout, `cargo install --path` with an
inline `--config KEY=VALUE` is still refused. During the checkout search, ferric
refuses the build if a `.git` lookup fails for a reason other than
a missing entry or if `.git` is a symlink or special file.

## Target lease status

Run `ferric leases --json <target>` (or `ferric targets lease --json <target>`) to check leases for a path. ferric checks the lease for the requested path and every registered target whose path is an ancestor or descendant of the request. ferric briefly tries an exclusive lock on each existing lease file. Either a shared or an exclusive holder makes the result `busy`. The command creates no files.

A build that requests the lease during this short check waits for the probe to release it. The shim reports the target path while it waits.

Read `state` for the summary, `exact_state` for the requested path alone, and `overlapping` for each overlapping registered target. `free` and `no_record` mean that ferric found no live holder. Damaged or missing ferric metadata can hide a holder. Never delete on this report alone. `free` describes the instant of the probe. `no_record` means ferric found no lease file. `unknown` means ferric could not check a lease or could not determine a holder's output path. JSON output sets `advisory_only` to `true` and includes the `advisory` text. This report is advisory only. A build can take a lease after the probe, so neither `free` nor `no_record` authorizes deletion. A build with a separate Cargo build directory is not identified by the target registration. This command checks only `leases/*.lock` target leases and does not inspect `leases/output-*.claim` locks. Omit `--json` for terminal output.

The lease report returns `unknown` if a registered target in the report has no lease file or a lease file name is not valid UTF-8. The slot report returns `unknown` if a pool lacks `high_water` or a slot index is too large. Both reports return `unknown` if ferric cannot read `FERRIC_HOME` or resolve a symlink to it.

If an ancestor of `FERRIC_HOME` allows search but not reading, the slot
report checks the resolved home itself, while the lease report opens each
ancestor for reading. With a readable pool elsewhere, the slot report can
return `free` while the lease report returns `unknown`.

A build can still hold the original lock if someone replaces the lease file.
If both the lease file and its target registration disappear, the report
cannot distinguish that loss from a target that was never registered.

## Worktree hints

ferric works without worktree lifecycle hints. It reads hints from [fleet](https://github.com/unstoppableweb/fleet-rs) (`fleet wt hints --json`) or from a file that any harness can write.
Set an absolute file path with `FERRIC_HINTS_FILE` or `[hints] file` in
`$FERRIC_HOME/config.toml`. A nonempty environment value wins.
Use a regular file owned by the current user. No path component may be a
symlink, `.` or `..`. The path must end in the file name, not a slash.
If ferric rejects the file, it does not ask fleet.
On macOS, `/tmp` and `/var` are symlinks, so use the canonical paths
`/private/tmp` and `/private/var` instead.

The file must contain UTF-8 JSON of at most 4 MiB. For fleet, the same
limit applies to each output stream. ferric drains stdout and stderr
but rejects an oversized answer rather than using a prefix.
Use this fleet format:

```json
{
  "root": "/path/where/worktrees/live",
  "complete": true,
  "observed_at": 1794588212689,
  "worktrees": [
    { "id": "wt_1", "project": "myrepo", "path": "/path/where/worktrees/live/myrepo/a", "state": "live" },
    { "id": "wt_2", "project": "myrepo", "path": "/path/where/worktrees/live/myrepo/b", "state": "recyclable", "recyclable_since": 1794588000000 }
  ]
}
```

- `observed_at` and `recyclable_since` are milliseconds since the epoch.
- `state` is `live`, `recyclable`, `surplus`, `busy`, or `failed`. ferric reads other values as `unknown`. It treats `unknown` as `live`.
- With `complete: true`, the harness lists each worktree it owns.
- ferric checks `root` and each worktree itself rather than assuming
  fleet or another harness guarantees the layout: each must be an
  existing directory with an absolute path and no symlinks, `.` or `..`,
  and each worktree must be strictly below `root`. ferric matches
  directories by device and inode. One invalid path or duplicate
  worktree identity rejects the whole answer.
- Hints older than 10 minutes are stale. ferric rejects an `observed_at`
  more than 30 seconds ahead of its clock.

Rejected answers cannot establish ownership. ferric drops a row whose
worktree is already outside `root` when it reads the file. That row
has no veto. In a fresh, complete answer, a `busy`, `failed`, `live`
or `unknown` row checked under `root` can still veto ordinary pruning
under `managed_roots` if the worktree's device and inode still match.
This applies when a path or duplicate rejects the answer (even if the
protective row is the duplicate) or the root check fails later.

`ferric hints` reports the rejection reason and exits 1. `ferric doctor`
reports a warning. See [Managed targets](pruning.md#managed-targets) for
how the planner checks ownership.
