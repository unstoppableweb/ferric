//! The scan-backlog monitor (phase 07): `ferric scanmon run|start|stop|status`.
//!
//! macOS checks each freshly built executable before it runs (syspolicyd's
//! "fresh code" scans). A process waits in `_dyld_start` until its scan
//! finishes, and many new binaries at once make a backlog. The monitor
//! streams syspolicyd's log (`log stream --style ndjson`, Info level, the
//! `com.apple.syspolicy.exec` subsystem) and follows each scan by its path
//! hash, as the qualification's extractor did: `queueing up scan` → `starting work
//! for scan` → `GK Xprotect results` (with the file path) → `scan
//! finished`.
//!
//! It keeps `scanmon/state.json` (a small heartbeat, rewritten atomically
//! every 2 s, the stream's health included, even while the stream is down)
//! and `scanmon/recent.json` (the last 200 finished scans, rewritten only
//! when they change) for the dyld watchdog, which calls a stall a backlog
//! only with this evidence. It appends one row per finished scan to
//! `scanmon/scans.jsonl` (rotated at 20 MiB). It only reads syspolicyd's
//! log: no system change. macOS only; elsewhere the commands say
//! "unsupported".

use std::collections::{HashMap, VecDeque};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::home::Home;

/// Finished scans kept in `recent.json`.
const RECENT: usize = 200;
/// A scan open longer than this lost its other events: it is forgotten, so
/// it can't fake a backlog forever. (A restart of the stream, or of
/// syspolicyd, forgets every open scan at once.)
const EXPIRE_MS: u64 = 10 * 60 * 1000;
/// `scans.jsonl` is rotated (to `scans.jsonl.1`) past this size.
const ROTATE_BYTES: u64 = 20 << 20;
/// `monitor.log` is rotated (to `monitor.log.1`) past this size.
const LOG_ROTATE_BYTES: u64 = 1 << 20;
/// A log line longer than this is skipped (and counted).
const LINE_MAX: usize = 64 << 10;
/// Unwritten scan rows kept for a retry.
const UNWRITTEN_MAX: usize = 10_000;
/// Open scans kept at most. A queue line past this opens none: the state
/// is degraded (its evidence unusable) until the window below passes.
pub const OPEN_MAX: usize = 4096;
/// After a loss notice, a line that can't be read, a stream restart, a
/// syspolicyd restart, an overflow or a clock jump, the evidence is
/// unusable for this long (a scan's other lines may have been lost: a
/// "clear" queue isn't known to be clear).
pub const TAINT_WINDOW_MS: u64 = 120_000;
/// Lines of other syspolicyd exec messages in a row, with no tracked one,
/// after which the parser no longer counts as matching (the messages may
/// have changed): the evidence is unusable.
pub const UNMATCHED_MAX: u64 = 500;
/// A wall-clock change this far from the monotonic clock between two
/// heartbeats is a clock jump.
const JUMP_MS: u64 = 2_000;
/// A state older than this (or from the future) is not fresh.
pub const STATE_FRESH_MS: u64 = 5_000;
/// The state's schema: [`check_trust`] accepts no other.
pub const SCHEMA: u32 = 3;

/// The stream's program: fixed, never from a path or the environment.
pub const STREAM_PROGRAM: &str = "/usr/bin/log";
/// The stream's arguments: fixed. Info level is enough (the four scan
/// messages are Info), and the subsystem narrows what logd sends.
pub const STREAM_ARGS: &[&str] = &[
    "stream",
    "--style",
    "ndjson",
    "--info",
    "--predicate",
    "process == \"syspolicyd\" AND subsystem == \"com.apple.syspolicy.exec\"",
];

/// A scan not finished yet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pending {
    /// The scanned file, once its results line named it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// When it was queued (Unix ms, from the log; for display: ages come
    /// from the monotonic clock).
    pub queued_ms: u64,
    /// Its other lines may have been lost (a loss notice or an unreadable
    /// line came while it was open): it is no evidence either way.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub uncertain: bool,
}

/// A finished scan.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finished {
    /// The scanned file.
    pub path: String,
    /// Queued → started: time in the backlog.
    pub wait_ms: u64,
    /// Queued → finished: how long the exec waited for its verdict.
    pub latency_ms: u64,
    /// When it finished (Unix ms).
    pub finished_ms: u64,
}

/// Running totals since the monitor started.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Counters {
    /// `queueing up scan` lines.
    pub queued: u64,
    /// `starting work for scan` lines.
    pub started: u64,
    /// Scans finished with a known path (the rows of `recent` and the log).
    pub finished: u64,
    /// Scans finished whose path no results line named.
    pub finished_without_path: u64,
    /// `scan returning quickly` lines (cached verdicts). They may be Debug
    /// level, which the stream doesn't ask for: no decision reads this.
    pub quick: u64,
    /// Open scans forgotten after 10 minutes.
    pub expired: u64,
    /// Open scans forgotten when the stream restarted.
    pub dropped_on_restart: u64,
    /// Open scans forgotten when syspolicyd's pid changed.
    pub dropped_on_pid_change: u64,
    /// Failed writes of the scan log or the state.
    pub write_errors: u64,
    /// Scan rows dropped because more than 10 000 waited for a write.
    pub dropped_rows: u64,
    /// Tracked syspolicyd messages read (the four scan messages, and
    /// `scan returning quickly`).
    pub matched: u64,
    /// Queue lines that opened no scan because [`OPEN_MAX`] were open.
    pub overflow: u64,
    /// Wall-clock jumps seen between heartbeats.
    pub clock_jumps: u64,
    /// Times the evidence was made unusable (each starts the window).
    pub taints: u64,
}

/// The stream's health, in the state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Stream {
    /// `log stream` runs now.
    pub up: bool,
    /// Since when it is up, or down (Unix ms).
    pub since_ms: u64,
    /// Times it ended on its own (or failed to start) and was started again.
    pub restarts: u64,
    /// How it last ended.
    pub last_exit: Option<String>,
    /// The end of what it last wrote to stderr (at most 1 KiB).
    pub last_error: Option<String>,
    /// Lines read.
    pub lines: u64,
    /// Lines that aren't JSON, lack a message, or name a tracked message
    /// without a path hash.
    pub bad_lines: u64,
    /// Lines whose timestamp didn't parse (their arrival time was used).
    pub bad_timestamps: u64,
    /// Lines over 64 KiB, skipped.
    pub long_lines: u64,
    /// When the last line arrived (Unix ms).
    pub last_line_ms: u64,
    /// Loss notices from `log` (events that aren't log events).
    pub losses: u64,
    /// When the last loss notice arrived (Unix ms, 0: none).
    pub last_loss_ms: u64,
    /// The stream process (pid and start time) while it runs.
    pub pid: i32,
    /// Its start time.
    pub start: u64,
}

/// Whether the pending scans can decide anything (a kill above all). The
/// stream being up is not enough: its lines must be complete and readable,
/// and the parser must be seen to match.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Evidence {
    /// No reason below.
    pub usable: bool,
    /// Why not: `stream-down`, `uncertain-scans`, `no-match-yet`,
    /// `unmatched-streak`, and while the window lasts after one, `loss`,
    /// `bad-line`, `long-line`, `overflow`, `stream-restart`,
    /// `syspolicyd-restart` or `clock-jump`.
    pub reasons: Vec<String>,
    /// Open scans marked uncertain.
    pub uncertain_scans: usize,
    /// How long ago the evidence was last made unusable (monotonic ms;
    /// absent: never).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tainted_ago_ms: Option<u64>,
}

/// `scanmon/state.json`: a small heartbeat.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    /// 3 (2: before the generation and the evidence; 1: before the stream
    /// health and `recent.json`).
    pub schema: u32,
    /// The monitor that wrote it: a random id, also in its pidfile, so a
    /// state an earlier monitor left is never read as the running one's.
    #[serde(default)]
    pub generation: String,
    /// When it was written (Unix ms).
    pub updated_ms: u64,
    /// Scans queued or in flight now.
    pub queue_depth: usize,
    /// The age of the oldest of them, by the monotonic clock (0 without
    /// any).
    pub oldest_queued_age_ms: u64,
    /// Those scans.
    pub pending: Vec<Pending>,
    /// Totals.
    #[serde(default)]
    pub counters: Counters,
    /// The stream's health.
    #[serde(default)]
    pub stream: Stream,
    /// Whether the pending scans can decide anything.
    #[serde(default)]
    pub evidence: Evidence,
}

#[derive(Debug, Clone)]
struct Open {
    queued_ms: u64,
    started_ms: Option<u64>,
    path: Option<String>,
    /// When its first line arrived (monotonic): its expiry, and with
    /// `lag_ms` its age.
    arrived: Instant,
    /// How late that line arrived: its arrival minus its log timestamp
    /// (both wall clock, read together). A late queue line is already that
    /// old: its age never starts at 0.
    lag_ms: u64,
    uncertain: bool,
}

/// The rolling state, fed one log line at a time.
#[derive(Debug, Default)]
pub struct Monitor {
    open: HashMap<String, Open>,
    recent: VecDeque<Finished>,
    counters: Counters,
    stream: Stream,
    /// syspolicyd's pid in the last event.
    syspolicyd: Option<i64>,
    /// `recent` changed since it was last written.
    recent_changed: bool,
    /// This monitor's generation (see [`State::generation`]).
    generation: String,
    /// When, and why, the evidence was last made unusable.
    tainted: Option<(Instant, &'static str)>,
    /// Since when lines may have been lost (a loss notice, an unreadable
    /// line, an overflow, an unmatched streak): this ends only when a scan
    /// whose first line came after it is seen to finish, never by a
    /// timeout or an expiry alone.
    unconfirmed: Option<Instant>,
    /// Untracked syspolicyd messages since the last tracked one.
    unmatched_streak: u64,
    /// The last heartbeat's clocks, to see a wall-clock jump.
    last_beat: Option<(Instant, u64)>,
}

impl Monitor {
    /// A monitor whose states carry `generation`.
    #[must_use]
    pub fn with_generation(generation: &str) -> Monitor {
        Monitor::with_generation_at(generation, Instant::now())
    }

    /// [`Monitor::with_generation`], started at `mono`: a new generation
    /// is no evidence for [`TAINT_WINDOW_MS`] (what came before it is
    /// unknown).
    #[must_use]
    pub fn with_generation_at(generation: &str, mono: Instant) -> Monitor {
        let mut monitor = Monitor {
            generation: generation.to_owned(),
            ..Monitor::default()
        };
        monitor.taint(mono, "monitor-start");
        monitor
    }

    /// Feeds one `log stream --style ndjson` line that arrived at `arrived`
    /// (Unix ms) and now. Returns the scan it finished, if any (with a
    /// known path).
    pub fn feed(&mut self, line: &str, arrived: u64) -> Option<Finished> {
        self.feed_at(line, arrived, Instant::now())
    }

    /// [`Monitor::feed`], with the monotonic arrival time given.
    pub fn feed_at(&mut self, line: &str, arrived: u64, mono: Instant) -> Option<Finished> {
        self.stream.lines += 1;
        self.stream.last_line_ms = arrived;
        let Ok(event) = serde_json::from_str::<serde_json::Value>(line) else {
            // It could have been any line, a scan's finish included.
            self.stream.bad_lines += 1;
            self.taint(mono, "bad-line");
            return None;
        };
        if event.get("eventType").and_then(|t| t.as_str()) != Some("logEvent") {
            // `log` says it lost lines for this client (or sent another
            // kind of event): any open scan's finish may be among them.
            self.stream.losses += 1;
            self.stream.last_loss_ms = arrived;
            self.taint(mono, "loss");
            return None;
        }
        let Some(message) = event.get("eventMessage").and_then(|m| m.as_str()) else {
            self.stream.bad_lines += 1;
            self.taint(mono, "bad-line");
            return None;
        };
        // syspolicyd restarted: its open scans won't finish.
        if let Some(pid) = event.get("processID").and_then(serde_json::Value::as_i64) {
            if self.syspolicyd.is_some_and(|last| last != pid) {
                let dropped = u64::try_from(self.open.len()).unwrap_or(0);
                self.counters.dropped_on_pid_change += dropped;
                self.open.clear();
                self.taint(mono, "syspolicyd-restart");
            }
            self.syspolicyd = Some(pid);
        }
        let at = match event
            .get("timestamp")
            .and_then(|t| t.as_str())
            .and_then(parse_timestamp)
        {
            Some(at) => at,
            None => {
                self.stream.bad_timestamps += 1;
                arrived
            }
        };
        self.feed_message_at(at, arrived.saturating_sub(at), mono, message)
    }

    /// The stream is up, or down, from `now` (Unix ms).
    pub fn set_stream_up(&mut self, up: bool, now: u64) {
        self.stream.up = up;
        self.stream.since_ms = now;
    }

    /// A line over 64 KiB was skipped: it could have been a scan's finish.
    pub fn long_line(&mut self, mono: Instant) {
        self.stream.long_lines += 1;
        self.taint(mono, "long-line");
    }

    /// [`Monitor::feed`] for an already parsed event's time and message.
    pub fn feed_message(&mut self, at: u64, message: &str) -> Option<Finished> {
        self.feed_message_at(at, 0, Instant::now(), message)
    }

    /// Makes the evidence unusable for [`TAINT_WINDOW_MS`], and every open
    /// scan uncertain (one of its lines may be what was lost).
    fn taint(&mut self, mono: Instant, why: &'static str) {
        for scan in self.open.values_mut() {
            scan.uncertain = true;
        }
        self.tainted = Some((mono, why));
        self.counters.taints += 1;
        if matches!(
            why,
            "loss" | "bad-line" | "long-line" | "overflow" | "unmatched-streak"
        ) {
            self.unconfirmed = Some(mono);
        }
    }

    fn feed_message_at(
        &mut self,
        at: u64,
        lag_ms: u64,
        mono: Instant,
        message: &str,
    ) -> Option<Finished> {
        if message.starts_with("scan returning quickly") {
            self.counters.quick += 1;
            self.counters.matched += 1;
            self.unmatched_streak = 0;
            return None;
        }
        let tracked = [
            "queueing up scan",
            "starting work for scan",
            "GK Xprotect results",
            "scan finished",
        ];
        if !tracked.iter().any(|prefix| message.starts_with(prefix)) {
            self.unmatched_streak += 1;
            // The messages may have changed: what is open may have finished
            // in lines the parser can't read.
            if self.unmatched_streak == UNMATCHED_MAX {
                self.taint(mono, "unmatched-streak");
            }
            return None;
        }
        self.counters.matched += 1;
        self.unmatched_streak = 0;
        let Some(hash) = path_hash(message) else {
            // A tracked line that can't be tied to its scan: a queue or a
            // finish may be missing from what is known.
            self.stream.bad_lines += 1;
            self.taint(mono, "bad-line");
            return None;
        };
        let new_scan = Open {
            queued_ms: at,
            started_ms: None,
            path: None,
            arrived: mono,
            lag_ms,
            uncertain: false,
        };
        if (message.starts_with("queueing up scan")
            || message.starts_with("starting work for scan"))
            && !self.open.contains_key(&hash)
            && self.open.len() >= OPEN_MAX
        {
            self.counters.overflow += 1;
            self.taint(mono, "overflow");
            return None;
        }
        if message.starts_with("queueing up scan") {
            self.counters.queued += 1;
            // A second queue line keeps the first time.
            self.open.entry(hash).or_insert(new_scan);
        } else if message.starts_with("starting work for scan") {
            self.counters.started += 1;
            self.open.entry(hash).or_insert(new_scan).started_ms = Some(at);
        } else if message.starts_with("GK Xprotect results") {
            // Only adds the path to an open scan: never opens one (it comes
            // within a millisecond of the finish, so alone it is no queue).
            if let (Some(scan), Some(path)) = (self.open.get_mut(&hash), file_url_path(message)) {
                scan.path = Some(path);
            }
        } else {
            let scan = self.open.remove(&hash)?;
            // A whole scan seen after the lines were lost: the stream is
            // complete again.
            if self.unconfirmed.is_some_and(|since| scan.arrived > since) {
                self.unconfirmed = None;
            }
            let Some(path) = scan.path else {
                self.counters.finished_without_path += 1;
                return None;
            };
            self.counters.finished += 1;
            let finished = Finished {
                path,
                wait_ms: scan
                    .started_ms
                    .unwrap_or(scan.queued_ms)
                    .saturating_sub(scan.queued_ms),
                latency_ms: at.saturating_sub(scan.queued_ms),
                finished_ms: at,
            };
            if self.recent.len() == RECENT {
                self.recent.pop_front();
            }
            self.recent.push_back(finished.clone());
            self.recent_changed = true;
            return Some(finished);
        }
        None
    }

    /// Forgets every open scan (the stream restarted: their other lines
    /// may never come).
    pub fn forget_open(&mut self) {
        let dropped = u64::try_from(self.open.len()).unwrap_or(0);
        self.counters.dropped_on_restart += dropped;
        self.open.clear();
        self.syspolicyd = None;
        // Lines between the two streams are lost.
        self.taint(Instant::now(), "stream-restart");
    }

    /// The state at `now` (Unix ms) and now. Scans open for over 10
    /// minutes are forgotten first.
    pub fn state(&mut self, now: u64) -> State {
        self.state_at(now, Instant::now())
    }

    /// [`Monitor::state`], with the monotonic time given. Ages and expiry
    /// use the monotonic clock; a wall-clock jump since the last state
    /// makes the evidence unusable.
    pub fn state_at(&mut self, now: u64, mono: Instant) -> State {
        if let Some((last_mono, last_wall)) = self.last_beat {
            let elapsed = u64::try_from(mono.saturating_duration_since(last_mono).as_millis())
                .unwrap_or(u64::MAX);
            let wall = i128::from(now) - i128::from(last_wall);
            if (wall - i128::from(elapsed)).unsigned_abs() > u128::from(JUMP_MS) {
                self.counters.clock_jumps += 1;
                self.taint(mono, "clock-jump");
            }
        }
        self.last_beat = Some((mono, now));
        let since_arrival = |scan: &Open| {
            u64::try_from(mono.saturating_duration_since(scan.arrived).as_millis())
                .unwrap_or(u64::MAX)
        };
        let before = self.open.len();
        self.open.retain(|_, scan| since_arrival(scan) < EXPIRE_MS);
        self.counters.expired += u64::try_from(before - self.open.len()).unwrap_or(0);
        let oldest = self
            .open
            .values()
            .map(|scan| scan.lag_ms.saturating_add(since_arrival(scan)))
            .max()
            .unwrap_or(0);
        let mut pending: Vec<Pending> = self
            .open
            .values()
            .map(|scan| Pending {
                path: scan.path.clone(),
                queued_ms: scan.queued_ms,
                uncertain: scan.uncertain,
            })
            .collect();
        pending.sort_by_key(|p| p.queued_ms);
        let uncertain_scans = pending.iter().filter(|p| p.uncertain).count();
        let tainted_ago_ms = self.tainted.map(|(at, _)| {
            u64::try_from(mono.saturating_duration_since(at).as_millis()).unwrap_or(u64::MAX)
        });
        let mut reasons = Vec::new();
        if !self.stream.up {
            reasons.push("stream-down".to_owned());
        }
        if uncertain_scans > 0 {
            reasons.push("uncertain-scans".to_owned());
        }
        if let (Some((_, why)), Some(ago)) = (self.tainted, tainted_ago_ms)
            && ago < TAINT_WINDOW_MS
        {
            reasons.push(why.to_owned());
        }
        if self.unconfirmed.is_some() {
            reasons.push("unconfirmed-loss".to_owned());
        }
        if self.counters.matched == 0 {
            reasons.push("no-match-yet".to_owned());
        }
        if self.unmatched_streak >= UNMATCHED_MAX
            && !reasons.iter().any(|r| r == "unmatched-streak")
        {
            reasons.push("unmatched-streak".to_owned());
        }
        State {
            schema: SCHEMA,
            generation: self.generation.clone(),
            updated_ms: now,
            queue_depth: pending.len(),
            oldest_queued_age_ms: oldest,
            pending,
            counters: self.counters.clone(),
            stream: self.stream.clone(),
            evidence: Evidence {
                usable: reasons.is_empty(),
                reasons,
                uncertain_scans,
                tainted_ago_ms,
            },
        }
    }

    /// The finished scans, oldest first.
    #[must_use]
    pub fn recent(&self) -> Vec<Finished> {
        self.recent.iter().cloned().collect()
    }
}

/// The path hash in `(path: <hex>)`.
fn path_hash(message: &str) -> Option<String> {
    let start = message.find("(path: ")? + "(path: ".len();
    let rest = message.get(start..)?;
    let end = rest.find(')')?;
    let hash = rest.get(..end)?;
    (!hash.is_empty() && hash.bytes().all(|b| b.is_ascii_hexdigit())).then(|| hash.to_owned())
}

/// The path of the trailing `file://` URL, percent-decoded.
fn file_url_path(message: &str) -> Option<String> {
    let start = message.rfind("file://")?;
    let url = message.get(start..)?.split_whitespace().next()?;
    let rest = url.strip_prefix("file://")?;
    // `file:///path` or `file://localhost/path`.
    let path = if rest.starts_with('/') {
        rest
    } else {
        rest.get(rest.find('/')?..)?
    };
    Some(percent_decode(path.as_bytes()))
}

/// Percent-decoding on bytes: only `%` and two hex digits make a byte (no
/// sign, no cut inside a multi-byte character).
fn percent_decode(bytes: &[u8]) -> String {
    let hex = |b: u8| match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    };
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && let (Some(&a), Some(&b)) = (bytes.get(i + 1), bytes.get(i + 2))
            && let (Some(a), Some(b)) = (hex(a), hex(b))
        {
            out.push(a * 16 + b);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Digits only, then their value.
fn digits(text: &str) -> Option<i64> {
    (!text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()))
        .then(|| text.parse().ok())
        .flatten()
}

/// `2026-11-15 13:56:23.812787-0500` → Unix ms. Checked on bytes: any
/// other shape is `None`, never a panic.
#[must_use]
pub fn parse_timestamp(text: &str) -> Option<u64> {
    if !text.is_ascii() {
        return None;
    }
    let (date, rest) = text.split_once(' ')?;
    let mut ymd = date.split('-');
    let year = digits(ymd.next()?)?;
    let month = digits(ymd.next()?)?;
    let day = digits(ymd.next()?)?;
    if ymd.next().is_some() {
        return None;
    }
    // The time, then a `+HHMM` or `-HHMM` offset.
    let sign_at = rest.rfind(['+', '-'])?;
    let (time, offset) = rest.split_at(sign_at);
    let mut hms = time.split(':');
    let hour = digits(hms.next()?)?;
    let minute = digits(hms.next()?)?;
    let seconds = hms.next()?;
    let (whole, fraction) = seconds.split_once('.').unwrap_or((seconds, "0"));
    let second = digits(whole)?;
    if !fraction.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let millis = digits(&format!("{fraction:0<3}")[..3])?;
    let sign = if offset.starts_with('-') { -1 } else { 1 };
    let offset = offset.get(1..)?;
    if offset.len() != 4 {
        return None;
    }
    let offset_minutes = digits(offset.get(..2)?)? * 60 + digits(offset.get(2..)?)?;
    if !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || second > 60
    {
        return None;
    }
    let days = days_from_civil(year, month, day);
    let local = ((days * 24 + hour) * 60 + minute) * 60 + second;
    let utc = local - sign * offset_minutes * 60;
    u64::try_from(utc * 1000 + millis).ok()
}

/// Days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let yoe = year - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The monitor's directory. One monitor per machine is enough (there is
/// one syspolicyd); a shim reads the state in its own `FERRIC_HOME`.
#[must_use]
pub fn dir(home: &Home) -> PathBuf {
    home.root().join("scanmon")
}

/// The last state the monitor wrote, if any. A reader checks that the
/// monitor runs and how old `updated_ms` is.
#[must_use]
pub fn read_state(home: &Home) -> Option<State> {
    let text = std::fs::read_to_string(dir(home).join("state.json")).ok()?;
    serde_json::from_str(&text).ok()
}

/// The last finished scans the monitor wrote (`recent.json`), oldest first.
#[must_use]
pub fn read_recent(home: &Home) -> Vec<Finished> {
    std::fs::read_to_string(dir(home).join("recent.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn write_atomic(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    let temporary = dir.join(format!(".{name}.{}.tmp", std::process::id()));
    std::fs::write(&temporary, bytes)?;
    std::fs::rename(&temporary, dir.join(name))
}

/// Says `line` on stderr, never panicking (a full disk can fail the write).
fn say(line: std::fmt::Arguments<'_>) {
    let _ = writeln!(io::stderr(), "ferric scanmon: {line}");
}

/// Says each kind of trouble once a minute at most.
#[derive(Debug, Default)]
struct Warner(HashMap<&'static str, Instant>);

impl Warner {
    fn say(&mut self, kind: &'static str, line: std::fmt::Arguments<'_>) {
        if self
            .0
            .get(kind)
            .is_none_or(|at| at.elapsed() >= Duration::from_secs(60))
        {
            say(line);
            self.0.insert(kind, Instant::now());
        }
    }
}

/// The monitor's output files and their write state.
struct Files<'a> {
    dir: &'a Path,
    unwritten: VecDeque<Finished>,
    warner: Warner,
}

impl Files<'_> {
    /// Appends the unwritten scans to the scan log; on a failure, keeps
    /// them (at most 10 000) for the next try.
    fn flush_scans(&mut self, monitor: &mut Monitor) {
        while let Some(scan) = self.unwritten.front() {
            if let Err(error) = append_scan(self.dir, scan) {
                monitor.counters.write_errors += 1;
                self.warner.say(
                    "scans",
                    format_args!("can't append to scans.jsonl: {error}"),
                );
                while self.unwritten.len() > UNWRITTEN_MAX {
                    self.unwritten.pop_front();
                    monitor.counters.dropped_rows += 1;
                }
                return;
            }
            self.unwritten.pop_front();
        }
    }

    /// The heartbeat state, and `recent.json` when it changed.
    fn write(&mut self, monitor: &mut Monitor) {
        if !self.unwritten.is_empty() {
            self.flush_scans(monitor);
        }
        if monitor.recent_changed {
            let written = serde_json::to_vec(&monitor.recent())
                .map_err(io::Error::other)
                .and_then(|bytes| write_atomic(self.dir, "recent.json", &bytes));
            match written {
                Ok(()) => monitor.recent_changed = false,
                Err(error) => {
                    monitor.counters.write_errors += 1;
                    self.warner
                        .say("recent", format_args!("can't write recent.json: {error}"));
                }
            }
        }
        let state = monitor.state(crate::events::now_ms());
        let written = serde_json::to_vec(&state)
            .map_err(io::Error::other)
            .and_then(|bytes| write_atomic(self.dir, "state.json", &bytes));
        if let Err(error) = written {
            monitor.counters.write_errors += 1;
            self.warner
                .say("state", format_args!("can't write state.json: {error}"));
        }
    }
}

/// Rotates `monitor.log` while the monitor runs (`start` points its stdout
/// and stderr there): past [`LOG_ROTATE_BYTES`], it is renamed to
/// `monitor.log.1` and a new one takes fds 1 and 2. Only when fd 2 is that
/// file (a monitor run by hand writes to a terminal).
fn rotate_own_log(dir: &Path) {
    use std::os::unix::fs::MetadataExt as _;
    use std::os::unix::io::AsRawFd as _;
    let path = dir.join("monitor.log");
    let Ok(on_disk) = std::fs::metadata(&path) else {
        return;
    };
    // SAFETY: zeroed is a valid `stat` to fill; fstat on fd 2.
    let mut own: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(2, &mut own) } != 0 {
        return;
    }
    #[allow(
        clippy::useless_conversion,
        reason = "the field types differ by platform"
    )]
    let same = u64::try_from(own.st_dev).ok() == Some(on_disk.dev())
        && u64::from(own.st_ino) == on_disk.ino();
    if !same || on_disk.len() < LOG_ROTATE_BYTES {
        return;
    }
    if std::fs::rename(&path, dir.join("monitor.log.1")).is_err() {
        return;
    }
    let Ok(fresh) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    else {
        return;
    };
    // SAFETY: dup2 onto this process's own stdout and stderr.
    unsafe {
        libc::dup2(fresh.as_raw_fd(), 1);
        libc::dup2(fresh.as_raw_fd(), 2);
    }
}

fn append_scan(dir: &Path, scan: &Finished) -> io::Result<()> {
    let path = dir.join("scans.jsonl");
    if std::fs::metadata(&path).is_ok_and(|m| m.len() >= ROTATE_BYTES) {
        std::fs::rename(&path, dir.join("scans.jsonl.1"))?;
    }
    let mut line = serde_json::to_vec(scan).map_err(io::Error::other)?;
    line.push(b'\n');
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    let before = file.metadata()?.len();
    // Debug builds only: the write stops partway (a full disk, say).
    let written = if crate::fault::active("scanmon-partial-append") {
        file.write_all(&line[..line.len() / 2])
            .and_then(|()| Err(io::Error::other("injected partial append")))
    } else {
        file.write_all(&line)
    };
    if let Err(error) = written {
        // No partial row stays: the retry writes the whole row again.
        let _ = file.set_len(before);
        return Err(error);
    }
    Ok(())
}

/// The pidfile (`scanmon/monitor.pid`): `<pid> <start> <generation>`,
/// flock'd by the running monitor, so only one runs, `stop` knows it's
/// alive, and a reader knows which monitor's state is the running one's.
fn pidfile(home: &Home) -> PathBuf {
    dir(home).join("monitor.pid")
}

/// The running monitor, from its locked pidfile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    pub pid: i32,
    /// Its start time.
    pub start: u64,
    /// Its generation (empty from a monitor before schema 3).
    pub generation: String,
}

/// The running monitor, if its pidfile is locked.
fn running(home: &Home) -> Option<Holder> {
    let file = std::fs::File::open(pidfile(home)).ok()?;
    match file.try_lock_shared() {
        Ok(()) => {
            let _ = file.unlock();
            None
        }
        Err(std::fs::TryLockError::WouldBlock) => {
            let text = std::fs::read_to_string(pidfile(home)).ok()?;
            let mut words = text.split_whitespace();
            Some(Holder {
                pid: words.next()?.parse().ok()?,
                start: words.next()?.parse().ok()?,
                generation: words.next().unwrap_or_default().to_owned(),
            })
        }
        Err(std::fs::TryLockError::Error(_)) => None,
    }
}

/// Why the monitor's state can't be trusted to decide anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Doubt {
    /// No monitor holds its pidfile, or the process it names is gone.
    NotRunning,
    /// No state, or one that can't be read.
    NoState,
    /// A state of another schema than [`SCHEMA`].
    Schema(u32),
    /// The state is another monitor's (an earlier one left it).
    OtherGeneration,
    /// The state is this old (ms).
    Stale(u64),
    /// The state is from the future (the clock went back).
    Future,
    /// Its stream is down.
    StreamDown,
    /// Its evidence is unusable, for these reasons.
    Evidence(Vec<String>),
}

impl std::fmt::Display for Doubt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Doubt::NotRunning => write!(f, "the scan monitor isn't running"),
            Doubt::NoState => write!(f, "the scan monitor has no readable state"),
            Doubt::Schema(schema) => write!(f, "the state has schema {schema}, not {SCHEMA}"),
            Doubt::OtherGeneration => write!(f, "the state is an earlier monitor's"),
            Doubt::Stale(age) => write!(f, "the state is {age} ms old"),
            Doubt::Future => write!(f, "the state is from the future (a clock change)"),
            Doubt::StreamDown => write!(f, "the scan monitor's stream is down"),
            Doubt::Evidence(reasons) => {
                write!(f, "the scan evidence is unusable ({})", reasons.join(", "))
            }
        }
    }
}

/// The running monitor, when its pidfile names a live process with that
/// start time: a new monitor takes the lock a moment before it writes its
/// own line, and the line a crashed monitor left (with its generation)
/// must never pass.
fn live_holder(home: &Home) -> Option<Holder> {
    running(home).filter(|holder| {
        holder.start != 0
            && crate::procinfo::ident(holder.pid)
                .ok()
                .flatten()
                .is_some_and(|ident| ident.start == holder.start)
    })
}

/// Checks a state read at `now` (Unix ms) against the running monitor:
/// its generation, fresh (at most [`STATE_FRESH_MS`] old, never from the
/// future), its stream up, and its evidence usable. Only such a state may
/// decide a kill; any doubt means wait.
///
/// # Errors
///
/// The first doubt found.
pub fn check_trust(state: Option<&State>, holder: Option<&Holder>, now: u64) -> Result<(), Doubt> {
    let holder = holder.ok_or(Doubt::NotRunning)?;
    let state = state.ok_or(Doubt::NoState)?;
    if state.schema != SCHEMA {
        return Err(Doubt::Schema(state.schema));
    }
    if holder.generation.is_empty() || state.generation != holder.generation {
        return Err(Doubt::OtherGeneration);
    }
    if state.updated_ms > now {
        return Err(Doubt::Future);
    }
    let age = now - state.updated_ms;
    if age > STATE_FRESH_MS {
        return Err(Doubt::Stale(age));
    }
    if !state.stream.up {
        return Err(Doubt::StreamDown);
    }
    if !state.evidence.usable {
        return Err(Doubt::Evidence(state.evidence.reasons.clone()));
    }
    Ok(())
}

/// The running monitor's state, if it can be trusted now (see
/// [`check_trust`]).
///
/// # Errors
///
/// Why it can't.
pub fn trusted_state(home: &Home) -> Result<State, Doubt> {
    let holder = live_holder(home);
    let state = read_state(home);
    check_trust(state.as_ref(), holder.as_ref(), crate::events::now_ms())?;
    state.ok_or(Doubt::NoState)
}

static STOP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

extern "C" fn on_term(_: libc::c_int) {
    // Debug builds only: the monitor ignores SIGTERM (set at start, below).
    if IGNORE_TERM.load(std::sync::atomic::Ordering::SeqCst) {
        return;
    }
    STOP.store(true, std::sync::atomic::Ordering::SeqCst);
}

static IGNORE_TERM: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn stopping() -> bool {
    STOP.load(std::sync::atomic::Ordering::SeqCst)
}

/// The stream command: [`STREAM_PROGRAM`] with [`STREAM_ARGS`]. Debug
/// builds only: `FERRIC_TEST_SCANMON_STREAM` replaces it with a `/bin/sh
/// -c` command.
#[doc(hidden)]
#[must_use]
pub fn stream_command() -> std::process::Command {
    #[cfg(debug_assertions)]
    if let Some(script) = std::env::var_os("FERRIC_TEST_SCANMON_STREAM") {
        let mut command = std::process::Command::new("/bin/sh");
        command.arg("-c").arg(script);
        return command;
    }
    let mut command = std::process::Command::new(STREAM_PROGRAM);
    command.args(STREAM_ARGS);
    command
}

/// How long `start` waits for the monitor to take its pidfile (5 s).
fn start_wait() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var_os("FERRIC_TEST_SCANMON_START_MS")
        .and_then(|v| v.to_str().and_then(|v| v.parse::<u64>().ok()))
    {
        return Duration::from_millis(ms);
    }
    Duration::from_secs(5)
}

/// Why a scanmon command failed, with its exit code.
#[derive(Debug)]
pub enum Failure {
    /// Not macOS (exit 2).
    Unsupported,
    /// A monitor already runs (exit 3).
    AlreadyRuns(Option<i32>),
    /// Anything else (exit 1).
    Other(anyhow::Error),
}

impl Failure {
    /// The process exit code.
    #[must_use]
    pub fn code(&self) -> u8 {
        match self {
            Failure::Unsupported => 2,
            Failure::AlreadyRuns(_) => 3,
            Failure::Other(_) => 1,
        }
    }
}

impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Failure::Unsupported => {
                write!(f, "ferric scanmon is unsupported on this OS (macOS only)")
            }
            Failure::AlreadyRuns(Some(pid)) => write!(f, "a scan monitor already runs (pid {pid})"),
            Failure::AlreadyRuns(None) => write!(f, "a scan monitor already runs"),
            Failure::Other(error) => write!(f, "{error:#}"),
        }
    }
}

impl<E: Into<anyhow::Error>> From<E> for Failure {
    fn from(error: E) -> Self {
        Failure::Other(error.into())
    }
}

/// The stream process: killed and reaped when dropped (a panic included).
struct StreamChild(std::process::Child);

impl Drop for StreamChild {
    fn drop(&mut self) {
        let _ = crate::sig::kill_child(&mut self.0);
        let _ = self.0.wait();
    }
}

/// The stream's pidfile (`scanmon/stream.pid`): `<pid> <start>`, so a
/// stream a killed monitor left can be ended later, by identity.
fn stream_pidfile(dir: &Path) -> PathBuf {
    dir.join("stream.pid")
}

/// Ends a stream a monitor that was killed left running (its parent is
/// launchd now), by identity.
fn end_leftover_stream(dir: &Path, sig: i32) {
    let Ok(text) = std::fs::read_to_string(stream_pidfile(dir)) else {
        return;
    };
    let mut words = text.split_whitespace();
    let (Some(pid), Some(start)) = (
        words.next().and_then(|w| w.parse::<i32>().ok()),
        words.next().and_then(|w| w.parse::<u64>().ok()),
    ) else {
        return;
    };
    if let Ok(Some(ident)) = crate::procinfo::ident(pid)
        && ident.start == start
        && ident.ppid == 1
    {
        let _ = crate::procinfo::signal(&ident, sig);
        say(format_args!(
            "ended a `log stream` (pid {pid}) a stopped monitor left"
        ));
    }
    let _ = std::fs::remove_file(stream_pidfile(dir));
}

/// What the reader thread sends.
enum Read {
    Line(String),
    Long,
}

/// How a stream ended, as its reader threads saw it.
struct StreamEnd {
    /// When the first of its pipes reached end of file: the stream's exit,
    /// not when the queued lines were drained (stderr, which nothing backs
    /// up, closes at once).
    closed: Arc<Mutex<Option<Instant>>>,
    /// The stderr thread, so its last write is in the tail before the tail
    /// is read.
    stderr: std::thread::JoinHandle<()>,
}

impl StreamEnd {
    /// Whether a reader thread saw one of the stream's pipes close.
    fn has_closed(&self) -> bool {
        self.closed
            .lock()
            .ok()
            .is_some_and(|closed| closed.is_some())
    }

    /// When the stream closed its pipes (now, if no thread saw it yet).
    fn closed_at(&self) -> Instant {
        self.closed
            .lock()
            .ok()
            .and_then(|closed| *closed)
            .unwrap_or_else(Instant::now)
    }

    /// Waits up to 1 s for the stderr thread (the stream is reaped, so its
    /// stderr is closed), then lets it go.
    fn finish_stderr(self) {
        let deadline = Instant::now() + Duration::from_secs(1);
        while !self.stderr.is_finished() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        if self.stderr.is_finished() {
            let _ = self.stderr.join();
        }
    }
}

/// Records the first time one of the stream's pipes closed.
fn mark_closed(closed: &Mutex<Option<Instant>>) {
    if let Ok(mut closed) = closed.lock() {
        closed.get_or_insert_with(Instant::now);
    }
}

/// Starts the stream and its reader threads. `Err`: it couldn't start.
fn spawn_stream(
    stderr_tail: &Arc<Mutex<String>>,
) -> io::Result<(StreamChild, std::sync::mpsc::Receiver<Read>, StreamEnd)> {
    let mut child = StreamChild(
        stream_command()
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()?,
    );
    let stdout = child
        .0
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("no stdout"))?;
    let stderr = child
        .0
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("no stderr"))?;
    // Bounded: a slow writer here backs up into the pipe, and logd then
    // drops lines for this client (a loss notice), instead of the heap
    // growing.
    let (lines, receive) = std::sync::mpsc::sync_channel::<Read>(4096);
    let closed = Arc::new(Mutex::new(None));
    let reader_closed = closed.clone();
    std::thread::Builder::new()
        .name("scanmon-reader".to_owned())
        .spawn(move || {
            read_lines(stdout, &lines);
            mark_closed(&reader_closed);
        })?;
    let tail = stderr_tail.clone();
    let stderr_closed = closed.clone();
    let stderr = std::thread::Builder::new()
        .name("scanmon-stderr".to_owned())
        .spawn(move || {
            keep_tail(stderr, &tail);
            mark_closed(&stderr_closed);
        })?;
    Ok((child, receive, StreamEnd { closed, stderr }))
}

/// Reads lines of at most 64 KiB (longer ones skipped), as text even when
/// they aren't UTF-8.
fn read_lines(stdout: std::process::ChildStdout, lines: &std::sync::mpsc::SyncSender<Read>) {
    use std::io::BufRead as _;
    let mut reader = io::BufReader::new(stdout);
    let mut buffer = Vec::new();
    loop {
        buffer.clear();
        let mut long = false;
        loop {
            let available = match reader.fill_buf() {
                Ok(available) => available,
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => return,
            };
            if available.is_empty() {
                return;
            }
            let (chunk, done) = match available.iter().position(|&b| b == b'\n') {
                Some(at) => (&available[..at], at + 1),
                None => (available, available.len()),
            };
            if buffer.len() + chunk.len() > LINE_MAX {
                long = true;
            } else {
                buffer.extend_from_slice(chunk);
            }
            let ended = done <= available.len() && available.get(done - 1) == Some(&b'\n');
            reader.consume(done);
            if ended {
                break;
            }
        }
        let message = if long {
            Read::Long
        } else {
            Read::Line(String::from_utf8_lossy(&buffer).into_owned())
        };
        if lines.send(message).is_err() {
            return;
        }
    }
}

/// Keeps the last 1 KiB of the stream's stderr.
fn keep_tail(mut stderr: std::process::ChildStderr, tail: &Mutex<String>) {
    use std::io::Read as _;
    let mut chunk = [0u8; 512];
    while let Ok(n) = stderr.read(&mut chunk) {
        if n == 0 {
            return;
        }
        // Debug builds only: the tail is written late.
        if crate::fault::active("scanmon-slow-stderr") {
            std::thread::sleep(Duration::from_millis(300));
        }
        if let Ok(mut tail) = tail.lock() {
            tail.push_str(&String::from_utf8_lossy(&chunk[..n]));
            if tail.len() > 1024 {
                let mut cut = tail.len() - 1024;
                while !tail.is_char_boundary(cut) {
                    cut += 1;
                }
                tail.drain(..cut);
            }
        }
    }
}

/// `ferric scanmon run`: streams syspolicyd's log until SIGTERM or SIGINT,
/// keeping the state and the scan log. A stream that ends (or can't start
/// again) is restarted, backing off up to 30 s, and the state says it is
/// down meanwhile.
///
/// # Errors
///
/// Not macOS, another monitor runs, the directory can't be set up, or the
/// first stream can't start or exits within 2 s (with its stderr).
pub fn run(home: &Home) -> Result<(), Failure> {
    use anyhow::Context as _;
    if !cfg!(target_os = "macos") {
        return Err(Failure::Unsupported);
    }
    let dir = dir(home);
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    crate::fault::pause("scanmon.before-lock");
    let mut lock = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(pidfile(home))?;
    // `status` and `stop` probe the lock for a moment: a few tries (10,
    // 20 ms apart) before another monitor counts as running.
    let mut tries = 0;
    loop {
        match lock.try_lock() {
            Ok(()) => break,
            Err(std::fs::TryLockError::WouldBlock) if tries < 9 => {
                tries += 1;
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(std::fs::TryLockError::WouldBlock) => return Err(Failure::AlreadyRuns(None)),
            Err(std::fs::TryLockError::Error(error)) => return Err(error.into()),
        }
    }
    let me = std::process::id();
    let start = i32::try_from(me)
        .ok()
        .and_then(crate::procinfo::start_time)
        .unwrap_or(0);
    let generation = crate::tree::new_token();
    lock.set_len(0)?;
    write!(lock, "{me} {start} {generation}")?;
    lock.flush()?;
    if crate::fault::active("scanmon-ignore-term") {
        IGNORE_TERM.store(true, std::sync::atomic::Ordering::SeqCst);
    }
    for sig in [libc::SIGTERM, libc::SIGINT] {
        // SAFETY: an async-signal-safe handler that only stores an atomic.
        unsafe {
            libc::signal(
                sig,
                on_term as extern "C" fn(libc::c_int) as libc::sighandler_t,
            );
        }
    }
    end_leftover_stream(&dir, libc::SIGTERM);
    let mut monitor = Monitor::with_generation(&generation);
    let mut files = Files {
        dir: &dir,
        unwritten: VecDeque::new(),
        warner: Warner::default(),
    };
    let mut backoff = Duration::from_secs(1);
    let mut first = true;
    while !stopping() {
        let tail = Arc::new(Mutex::new(String::new()));
        let started = Instant::now();
        // Debug builds only: a later start of the stream fails.
        let spawned = if !first && crate::fault::active("scanmon-respawn-error") {
            Err(io::Error::other("injected respawn failure"))
        } else {
            spawn_stream(&tail)
        };
        let (mut child, receive, end) = match spawned {
            Ok(spawned) => spawned,
            Err(error) if first => {
                return Err(anyhow::anyhow!("start `log stream`: {error}").into());
            }
            Err(error) => {
                // A failed respawn (EAGAIN in a build storm, say) is a
                // stream end: back off and try again, never stop.
                monitor.stream.restarts += 1;
                monitor.stream.last_exit = Some(format!("couldn't start: {error}"));
                files.warner.say(
                    "spawn",
                    format_args!("can't start `log stream` ({error}); trying again"),
                );
                backoff = wait_down(&mut monitor, &mut files, backoff, started);
                continue;
            }
        };
        let stream_pid = i32::try_from(child.0.id()).unwrap_or(0);
        monitor.stream.up = true;
        monitor.stream.since_ms = crate::events::now_ms();
        monitor.stream.pid = stream_pid;
        monitor.stream.start = crate::procinfo::start_time(stream_pid).unwrap_or(0);
        let _ = std::fs::write(
            stream_pidfile(&dir),
            format!("{stream_pid} {}", monitor.stream.start),
        );
        let mut written = Instant::now() - Duration::from_secs(10);
        let mut ended = false;
        while !stopping() {
            match receive.recv_timeout(Duration::from_millis(200)) {
                Ok(Read::Line(line)) => {
                    // Debug builds only: draining the queued lines is slow.
                    if crate::fault::active("scanmon-slow-drain") {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                    if let Some(finished) = monitor.feed(&line, crate::events::now_ms()) {
                        files.unwritten.push_back(finished);
                        files.flush_scans(&mut monitor);
                    }
                }
                Ok(Read::Long) => monitor.long_line(Instant::now()),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    // ^C reaches the stream too: a stop isn't a stream end.
                    ended = !stopping();
                    break;
                }
            }
            // A stream whose pipes closed is down, even while its queued
            // lines are still drained: `start` must never read it as up.
            if monitor.stream.up && end.has_closed() {
                monitor.stream.up = false;
                monitor.stream.since_ms = crate::events::now_ms();
            }
            if written.elapsed() >= Duration::from_secs(2) {
                files.write(&mut monitor);
                rotate_own_log(&dir);
                written = Instant::now();
            }
        }
        let _ = crate::sig::kill_child(&mut child.0);
        let status = child.0.wait();
        drop(child);
        let lasted = end.closed_at().saturating_duration_since(started);
        end.finish_stderr();
        let _ = std::fs::remove_file(stream_pidfile(&dir));
        let last_error = tail.lock().map(|t| t.trim().to_owned()).unwrap_or_default();
        monitor.stream.up = false;
        monitor.stream.since_ms = crate::events::now_ms();
        monitor.stream.pid = 0;
        monitor.stream.start = 0;
        monitor.stream.last_exit = Some(status.map_or_else(|e| e.to_string(), |s| s.to_string()));
        monitor.stream.last_error = (!last_error.is_empty()).then_some(last_error.clone());
        if !ended {
            break;
        }
        // How long the stream itself ran, not how long its queued lines
        // took to drain.
        if first && lasted < Duration::from_secs(2) {
            files.write(&mut monitor);
            return Err(anyhow::anyhow!(
                "`log stream` exited at once ({}){}",
                monitor.stream.last_exit.clone().unwrap_or_default(),
                if last_error.is_empty() {
                    String::new()
                } else {
                    format!(": {last_error}")
                }
            )
            .into());
        }
        first = false;
        // Its open scans may never finish now: forget them.
        monitor.forget_open();
        monitor.stream.restarts += 1;
        backoff = wait_down(&mut monitor, &mut files, backoff, started);
    }
    files.flush_scans(&mut monitor);
    files.write(&mut monitor);
    drop(lock);
    Ok(())
}

/// The backoff after a stream end: says why, writes the state (stream
/// down) every 2 s while it waits, and returns the next backoff.
fn wait_down(
    monitor: &mut Monitor,
    files: &mut Files<'_>,
    backoff: Duration,
    started: Instant,
) -> Duration {
    // A stream that ran for a minute starts the backoff over.
    let backoff = if started.elapsed() > Duration::from_secs(60) {
        Duration::from_secs(1)
    } else {
        backoff
    };
    files.warner.say(
        "ended",
        format_args!(
            "`log stream` ended ({}{}); starting it again in {} s",
            monitor.stream.last_exit.clone().unwrap_or_default(),
            monitor
                .stream
                .last_error
                .as_deref()
                .map(|e| format!(": {e}"))
                .unwrap_or_default(),
            backoff.as_secs()
        ),
    );
    let until = Instant::now() + backoff;
    while !stopping() && Instant::now() < until {
        files.write(monitor);
        rotate_own_log(files.dir);
        let left = until.saturating_duration_since(Instant::now());
        let mut slept = Duration::ZERO;
        while !stopping() && slept < left.min(Duration::from_secs(2)) {
            std::thread::sleep(Duration::from_millis(100));
            slept += Duration::from_millis(100);
        }
    }
    (backoff * 2).min(Duration::from_secs(30))
}

/// `ferric scanmon start`: runs the monitor detached (`setsid`), output to
/// `scanmon/monitor.log` (rotated at 1 MiB), and waits (up to 5 s) until it
/// holds its pidfile.
///
/// # Errors
///
/// Not macOS, it already runs, or it didn't start (a monitor that exits at
/// once is reported with its log).
pub fn start(home: &Home) -> Result<(), Failure> {
    use anyhow::Context as _;
    if !cfg!(target_os = "macos") {
        return Err(Failure::Unsupported);
    }
    if let Some(holder) = running(home) {
        return Err(Failure::AlreadyRuns(Some(holder.pid)));
    }
    let dir = dir(home);
    std::fs::create_dir_all(&dir)?;
    let log_path = dir.join("monitor.log");
    if std::fs::metadata(&log_path).is_ok_and(|m| m.len() >= LOG_ROTATE_BYTES) {
        let _ = std::fs::rename(&log_path, dir.join("monitor.log.1"));
    }
    let log = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)?;
    let me = std::env::current_exe().context("locate ferric's executable")?;
    let mut command = std::process::Command::new(me);
    command
        .args(["scanmon", "run"])
        .env("FERRIC_HOME", home.root())
        .stdin(std::process::Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log);
    let started_ms = crate::events::now_ms();
    // Its own session (`setsid`), so of its own process group too.
    let mut child =
        crate::sig::ChildGroup::spawn_session(&mut command).context("start the scan monitor")?;
    let until = Instant::now() + start_wait();
    while Instant::now() < until {
        // Debug builds only: the monitor never looks ready.
        let ready = if crate::fault::active("scanmon-start-never-ready") {
            None
        } else {
            running(home)
        };
        // Ready once it holds the pidfile and a state of its generation
        // (never an old one) shows its stream up for 2 s: a first stream
        // that exits sooner exits the monitor (below).
        if let Some(holder) = ready
            && read_state(home).is_some_and(|s| {
                !holder.generation.is_empty()
                    && s.generation == holder.generation
                    && s.updated_ms >= started_ms
                    && s.stream.up
                    && s.stream.since_ms >= started_ms
                    && s.updated_ms >= s.stream.since_ms + 2_000
            })
        {
            let pid = holder.pid;
            println!("scan monitor started (pid {pid})");
            // It outlives this process on purpose; reaped by launchd.
            std::mem::forget(child.into_child());
            return Ok(());
        }
        if let Ok(Some(status)) = child.try_wait() {
            let log = std::fs::read_to_string(&log_path).unwrap_or_default();
            let last = log.lines().last().unwrap_or_default().to_owned();
            return Err(anyhow::anyhow!(
                "the scan monitor exited at once ({status}): {last} (see {})",
                log_path.display()
            )
            .into());
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    // It didn't come up: end it and anything it started (its `log
    // stream`). It leads its own process group (`setsid`), whose number is
    // its pid, which can't be reused while it is this process's unreaped
    // child (a `try_wait` above that reaped it returned at once).
    let _ = child.signal(libc::SIGKILL);
    let _ = child.kill_leader();
    let _ = child.wait();
    Err(anyhow::anyhow!(
        "the scan monitor didn't come up within {:?}; it was stopped",
        start_wait()
    )
    .into())
}

/// `ferric scanmon stop [--wait S]`: SIGTERM to the running monitor,
/// checked by its pidfile lock and its identity (pid and start time). With
/// `wait`, it waits up to that long for the monitor to end, then kills the
/// monitor and its recorded stream, each by identity (an identity-bound
/// signal: the kernel refuses it once the process is gone, so a reused pid
/// or group is never hit).
///
/// # Errors
///
/// Not macOS, or a signal failed.
pub fn stop(home: &Home, wait: Option<u64>) -> Result<(), Failure> {
    if !cfg!(target_os = "macos") {
        return Err(Failure::Unsupported);
    }
    let Some(holder) = running(home) else {
        println!("not running");
        end_leftover_stream(&dir(home), libc::SIGTERM);
        return Ok(());
    };
    let pid = holder.pid;
    let ident = crate::procinfo::ident(pid)?
        .filter(|ident| holder.start == 0 || ident.start == holder.start)
        .ok_or_else(|| {
            anyhow::anyhow!("the scan monitor's pid {pid} isn't the recorded process")
        })?;
    crate::procinfo::signal(&ident, libc::SIGTERM)?;
    let Some(wait) = wait else {
        println!("scan monitor stopping (pid {pid})");
        return Ok(());
    };
    let until = Instant::now() + Duration::from_secs(wait);
    while Instant::now() < until {
        if running(home).is_none() {
            println!("scan monitor stopped (pid {pid})");
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    // Still there: SIGKILL to the monitor by its identity (refused if it
    // is gone), then to the stream it recorded, once the stream has no
    // parent but launchd.
    let _ = crate::procinfo::signal(&ident, libc::SIGKILL);
    let gone = Instant::now() + Duration::from_secs(2);
    while Instant::now() < gone
        && crate::procinfo::ident(pid)
            .ok()
            .flatten()
            .is_some_and(|now| now.start == ident.start)
    {
        std::thread::sleep(Duration::from_millis(20));
    }
    end_leftover_stream(&dir(home), libc::SIGKILL);
    println!("scan monitor killed after {wait} s (pid {pid})");
    Ok(())
}

/// `ferric scanmon status [--json]`. `healthy`: the running monitor's own
/// state (its generation), fresh, with its stream up. `evidence_usable`:
/// also its evidence usable (what a kill needs). Exits 1 when not healthy.
///
/// # Errors
///
/// Not macOS, or output can't be written.
pub fn status(home: &Home, json: bool) -> Result<bool, Failure> {
    if !cfg!(target_os = "macos") {
        return Err(Failure::Unsupported);
    }
    let holder = live_holder(home);
    let state = read_state(home);
    let now = crate::events::now_ms();
    let age = state
        .as_ref()
        .map(|s| i128::from(now) - i128::from(s.updated_ms));
    let trust = check_trust(state.as_ref(), holder.as_ref(), now);
    let healthy = matches!(trust, Ok(()) | Err(Doubt::Evidence(_)));
    let doubt = trust.as_ref().err().map(ToString::to_string);
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "running": holder.as_ref().map(|h| h.pid),
                "healthy": healthy,
                "evidence_usable": trust.is_ok(),
                "doubt": doubt,
                "state_age_ms": age,
                "state": state,
            }))?
        );
        return Ok(healthy);
    }
    let Some(pid) = holder.as_ref().map(|h| h.pid) else {
        println!("not running");
        return Ok(false);
    };
    match (&state, &trust) {
        (None, _) => println!("running (pid {pid}): no state yet"),
        (Some(state), Err(Doubt::StreamDown)) => println!(
            "running (pid {pid}), stream down: {}{} ({} restarts; state {} ms old)",
            state.stream.last_exit.clone().unwrap_or_default(),
            state
                .stream
                .last_error
                .as_deref()
                .map(|e| format!(": {e}"))
                .unwrap_or_default(),
            state.stream.restarts,
            age.unwrap_or(0)
        ),
        (
            Some(_),
            Err(
                doubt @ (Doubt::OtherGeneration
                | Doubt::Schema(_)
                | Doubt::Stale(_)
                | Doubt::Future
                | Doubt::NotRunning
                | Doubt::NoState),
            ),
        ) => {
            println!("running (pid {pid}), not healthy: {doubt}");
        }
        (Some(state), _) => println!(
            "running (pid {pid}): {} scans queued or in flight, the oldest {} ms; {} finished, {} lines ({} bad), {} restarts, {} loss notices; evidence {} (state {} ms old)",
            state.queue_depth,
            state.oldest_queued_age_ms,
            state.counters.finished,
            state.stream.lines,
            state.stream.bad_lines,
            state.stream.restarts,
            state.stream.losses,
            if state.evidence.usable {
                "usable".to_owned()
            } else {
                format!("unusable ({})", state.evidence.reasons.join(", "))
            },
            age.unwrap_or(0)
        ),
    }
    Ok(healthy)
}
