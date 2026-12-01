# macOS scan monitor and dyld watchdog

## The scan monitor

macOS uses syspolicyd to scan each newly built executable before it runs. The process waits at `_dyld_start` until its scan ends. Many new binaries can cause a backlog. The optional `ferric scanmon` command monitors it on macOS only. Its only source of scan data is the syspolicyd log. It makes no system changes.

### Log stream

`ferric scanmon run` streams the log with this command:

```sh
/usr/bin/log stream --style ndjson --info --predicate 'process == "syspolicyd" AND subsystem == "com.apple.syspolicy.exec"'
```

The command uses fixed arguments. A path or environment variable cannot change them. The four scan messages use the Info level. The monitor matches scan messages by path hash. It tracks when a scan enters the queue, starts, produces results, and finishes. A results line only adds its file path to an open scan. It does not open a scan.

The monitor forgets an open scan after 10 minutes on the monotonic clock (`counters.expired`). It also forgets all open scans if the stream restarts or the syspolicyd pid changes. If a line has an invalid timestamp, the monitor uses its arrival time.

If the stream ends or cannot restart, the monitor logs the cause at most once a minute in `monitor.log`. It tries again after a delay that increases from 1 s to 30 s. If the first stream exits within 2 s, `run` and `start` fail with the log command's stderr. The next `run` or `stop` ends a stream that a terminated monitor left. It uses the stream's identity.

### State and trust

Every 2 s the monitor atomically rewrites `$FERRIC_HOME/scanmon/state.json` with a schema 3 heartbeat. It continues to write while the stream is down (`up: false`). The state includes:

- `generation`: a random ID, also in the pidfile.
- `queue_depth`: scans in the queue or in flight.
- `oldest_queued_age_ms`: monotonic time since the queue line arrived, plus its arrival delay.
- `pending`: the scans that are not complete, along with counters in the state.
- Stream health: `stream.up`, `restarts`, `last_exit`, the end of `log`'s stderr, line counts, `losses`, and `last_loss_ms` from loss notices.
- `evidence`: `usable`, its `reasons`, and `uncertain_scans`.

The watchdog reads this state with `check_trust`. It trusts the state only if all these conditions hold:

- The monitor holds its pidfile. The pid it names is alive with the recorded start time.
- The state has schema 3 and belongs to the current generation, not a previous monitor.
- The state is at most 5 s old and is not from the future.
- The stream is up and the evidence is usable.

Evidence is unusable while an open scan can have missing lines. It is also unusable before the parser matches a tracked message. After 500 other messages in a row, the monitor marks open scans uncertain and the evidence unusable.

The monitor marks evidence unusable for 120 s after each of these conditions:

- A new monitor generation starts.
- The stream or syspolicyd restarts.
- The log reports a loss.
- The monitor cannot read a line. Examples include invalid JSON, no message, a tracked line with no path hash, or a line over 64 KiB.
- The number of open scans exceeds 4096.
- The wall clock jumps.

After a loss notice, an unreadable line, an overflow, or a streak of unmatched messages, the monitor also requires a complete scan. It must see the end of a scan whose first line came after the problem (`unconfirmed-loss`). A timeout or expiry alone does not make the evidence usable.

The log monitor cannot prove that the queue is clear. Trusted state can only shorten the [watchdog](#the-dyld-watchdog) wait. A state in doubt counts as a possible backlog. A kill always needs a `_dyld_start` sample. A clock rollback can revive an old snapshot. A stream can die between heartbeats. Some syspolicyd messages can change. Each of these accepted risks can only shorten a wait.

### Output and commands

`scanmon/recent.json` lists the last 200 finished scans with `path`, `wait_ms`, `latency_ms`, and `finished_ms`. The monitor rewrites it only when the list changes.
It writes one row per finished scan in `scanmon/scans.jsonl`. It rotates that file to `scans.jsonl.1` at 20 MiB. It rotates `monitor.log` at 1 MiB, also during operation and between restart attempts.

- `start` runs the monitor in its own session. The monitor locks `scanmon/monitor.pid`, which contains its pid, start time, and generation. Only one monitor runs per `FERRIC_HOME`. One per machine is sufficient because there is one syspolicyd.
- `stop` sends SIGTERM only when the monitor holds the lock and the pid matches the recorded process. `stop --wait S` then kills the monitor and its recorded stream after `S` seconds. It uses each process's identity. It does not use `killpg` because a group ID can be reused.
- `status [--json]` shows the state, stream health, and state age. `healthy` means the running monitor owns the fresh state and its stream is up. `evidence_usable` and `doubt` show whether the watchdog can use the evidence to decide when to kill a process.

Exit codes:

| Code | Meaning |
|---|---|
| 0 | Done. For `status`, the monitor is healthy. |
| 1 | Failed. For `status`, the monitor is not running, the state does not belong to it, the state is stale, or the stream is down. |
| 2 | Unsupported OS. |
| 3 | A monitor already runs. |

## The dyld watchdog

A build can hang on a newly built binary at `_dyld_start` on macOS. A shim thread checks the build child and its descendants every 5 s. It checks the child itself because Cargo can exec on Unix, for example for `cargo run` and external subcommands.

### Detection and evidence

A process is a candidate if its user time stays unchanged for `stall_s` (50 s) and its resident memory is under 1 MiB. Its user time need not be zero. An exec retains the previous user time.

The watchdog runs `/usr/bin/sample <pid> 1 -mayDie` with a limit of 30 s. A sample counts only if it names the sampled pid and shows `_dyld_start` as the main thread's first frame. If no sample qualifies, the watchdog logs `watchdog.unconfirmed` and keeps watching. It never kills without this evidence.

| Class | Condition | Wait before an eligible kill |
|---|---|---|
| Doubt | `check_trust` cannot trust the [monitor state](#state-and-trust). This includes no monitor, an earlier monitor's state, stale or future state, stream down, or unusable evidence. | Up to `backlog_max_s` (180 s). The watchdog logs one `watchdog.doubt` event. |
| Backlog | Trusted state has at least one scan in the queue or in flight, regardless of its age. No finished-scan record overrides it. | The same `backlog_max_s` wait. The watchdog logs `watchdog.backlog`. |
| Hang | Trusted state has no queue. | After `stall_s`, without the backlog wait. |

The scan monitor only extends the wait. The watchdog always needs the sample and the identity and ancestry checks. An incorrect trusted state can permit a kill after `stall_s` during a real backlog. The accepted causes are a clock rollback, stream loss between heartbeats, or a partial change in syspolicyd messages. The build then reruns. Doubt can also delay the kill of a real hang by up to `backlog_max_s`.

### Checks before a kill

The watchdog captures diagnostics in a new private `$FERRIC_HOME/diag/<ms>-<pid>/` directory with mode 0700. It saves the sample (up to 1 MiB) and `ps` output for syspolicyd and amfid (up to 256 KiB). It saves the executable's path, device, inode, and modification time. After the kill it starts `log show --last 2m` for both services (up to 4 MiB) without waiting.
It keeps the 10 newest captures. It creates each file exclusively. It does not follow symlinks, truncate files, or block on a FIFO.

After it starts the capture, the watchdog does these checks in order:

1. Read the process identity. Take another sample and require `_dyld_start` again.
2. Require the same process identity and exec image after the sample. Check the unique ID, start time, and pid version.
3. Classify the stall again. Wait if a hang now qualifies as doubt or backlog.
4. Check that the root is still the build's root. Check that the process is the root or its descendant. Do not signal a verified Kache daemon.
5. Send SIGKILL to that exact image with `procinfo::signal_exact`. The kernel refuses the signal if the process execs again first.

The watchdog logs `watchdog.kill` or `watchdog.kill_aborted`. The abort reason is `stopped`, `identity`, `sampled`, `exec`, `class`, `root`, `ancestry`, `daemon`, or `refused`.

After the root exits, the shim stops and joins the watchdog before it reaps the root. The root pid cannot identify another process while the watchdog runs.
Helpers start suspended (`POSIX_SPAWN_START_SUSPENDED`). Both pipe ends close on exec. The shim reserves each helper with the reaper so it cannot reap the helper yet. The shim reads its identity before the helper can exit or the reaper can reap it. It releases or kills the helper by that identity. At shim exit no new helper starts, and no helper stays suspended.

`sample` writes its report to its own pipe (`-file /dev/stdout`, at most 1 MiB). The sample command does not write to disk. The watchdog reads system state and does not change it. Its thread does not wait on `sample`, `ps`, or `log`. The shim's main thread reaps every child. ferric kills a timed-out helper by the identity the shim read at its start.

### Reruns and settings

If the build then fails, ferric retries it with the same arguments, working directory, environment, and locks. It retries at most `retries` (2) times per invocation. A cancel ends the invocation during an attempt, as it retires, after the shim reaps it, or before the next attempt starts.
The target lease covers all attempts' processes. Survivors of earlier attempts join the next attempt's process tree. A cancel reaches those survivors as they join, even if it came before they joined. Between attempts, ferric keeps scanning the retired attempt's tree. A cancel then reaches processes the survivors started in the interval.
The event `watchdog.retry` reports whether the stuck executable has the same device, inode, and modification time (`same_binary`).

Set `[watchdog] enabled = false` to disable it. Set `stall_s`, `backlog_max_s`, and `retries` to change its limits. Release builds require at least 10 s for `stall_s` and `backlog_max_s`. The watchdog does nothing outside macOS.
