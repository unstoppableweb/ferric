//! The append-only event log, `$FERRIC_HOME/events.jsonl`: one JSON object per
//! line, `{schema: 1, ts_ms, pid, kind, ...fields}`. Writing it never fails a
//! build: every error is ignored.

use std::io::Write as _;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::home::Home;

/// Milliseconds since the Unix epoch (0 before it).
#[must_use]
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// Appends one event. `fields` should be a JSON object; its keys are merged
/// after the standard ones. Errors are ignored.
pub fn emit(home: &Home, kind: &str, fields: serde_json::Value) {
    let mut line = serde_json::json!({
        "schema": 1,
        "ts_ms": now_ms(),
        "pid": std::process::id(),
        "kind": kind,
    });
    if let (Some(map), serde_json::Value::Object(extra)) = (line.as_object_mut(), fields) {
        for (k, v) in extra {
            map.entry(k).or_insert(v);
        }
    }
    let Ok(mut text) = serde_json::to_vec(&line) else {
        return;
    };
    text.push(b'\n');
    // No directory creation: the log lives in an existing, set-up home only.
    // The open never blocks and never follows a symlink; the log must be a
    // regular file.
    use std::os::unix::fs::OpenOptionsExt as _;
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW)
        .open(home.events_path())
        && file.metadata().is_ok_and(|meta| meta.is_file())
        && fits_the_file_size_limit(&file, text.len())
    {
        // One write, so concurrent appenders don't interleave within a line.
        let _ = file.write_all(&text);
    }
}

/// Whether `extra` more bytes keep `file` within the soft file size limit
/// (`RLIMIT_FSIZE`). A write past it is never made. Without a readable
/// limit, nothing is written.
fn fits_the_file_size_limit(file: &std::fs::File, extra: usize) -> bool {
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is a valid, writable `rlimit`.
    if unsafe { libc::getrlimit(libc::RLIMIT_FSIZE, &raw mut limit) } != 0 {
        return false;
    }
    limit.rlim_cur == libc::RLIM_INFINITY
        || file
            .metadata()
            .is_ok_and(|meta| meta.len().saturating_add(extra as u64) <= limit.rlim_cur)
}
