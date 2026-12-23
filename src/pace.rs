//! Bounded deletes for the incremental sweep: a large delete
//! all at once overloads macOS FSEvents (on 2026-11-17 a 423 GiB delete
//! left some watch streams broken until `fseventsd` was restarted). So
//! every delete of `prune --incremental --apply` (and of the background
//! sweep) goes through a [`Pacer`]:
//!
//! - **Batches:** at most `[prune] incremental_batch_gib` (20) per batch,
//!   counted in allocated bytes, file by file, as the files are unlinked.
//! - **A pause after every batch:** at least `incremental_pause_secs`
//!   (120). A batch that ends a run is followed by the pause at the start
//!   of the next run (its end is recorded).
//! - **A day's cap:** at most `incremental_day_gib` (100) per UTC day, over
//!   every run of that day (recorded in `$FERRIC_HOME/prune-sweep.day`).
//!   At the cap the delete stops between two files; the trim's record
//!   stays, and a pass on a later day finishes it.
//!
//! Larger batches, a larger day's cap or a shorter pause take effect only
//! with the explicit allowance `incremental_limits_allowance = true`; else
//! each is held to its default, with a warning. The pauses run after the
//! target lease is released. Cargo locks stay held during the pauses.

use std::io;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::config::PruneConfig;
use crate::home::Home;

/// The default (and, without the allowance, the most) GiB per batch.
pub const BATCH_GIB: u64 = 20;
/// The default (and, without the allowance, the least) pause in seconds.
pub const PAUSE_SECS: u64 = 120;
/// The default (and, without the allowance, the most) GiB per UTC day.
pub const DAY_GIB: u64 = 100;

const LEDGER: &str = "prune-sweep.day";
const DAY_MS: u64 = 86_400_000;
const GIB: u64 = 1 << 30;

/// The limits of one paced pass, in bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct Limits {
    /// The most bytes per batch (a single larger file is a batch alone).
    pub batch_bytes: u64,
    /// The least pause after every batch.
    #[serde(serialize_with = "secs")]
    pub pause: Duration,
    /// The most bytes per UTC day.
    pub day_bytes: u64,
}

fn secs<S: serde::Serializer>(pause: &Duration, s: S) -> Result<S::Ok, S::Error> {
    s.serialize_u64(pause.as_secs())
}

impl Limits {
    /// The limits that `[prune]` sets, and a warning for each value that
    /// was held to its default: one past a default without the allowance,
    /// or a batch size of 0.
    #[must_use]
    pub fn from_config(p: &PruneConfig) -> (Self, Vec<String>) {
        let mut warnings = Vec::new();
        let allowed = p.incremental_limits_allowance;
        let mut batch = p.incremental_batch_gib;
        if batch == 0 {
            warnings.push(format!(
                "[prune] incremental_batch_gib = 0 is not a batch size: {BATCH_GIB} is used"
            ));
            batch = BATCH_GIB;
        } else if batch > BATCH_GIB && !allowed {
            warnings.push(format!(
                "[prune] incremental_batch_gib = {batch} is over {BATCH_GIB}: {BATCH_GIB} is \
                 used (more needs incremental_limits_allowance = true)"
            ));
            batch = BATCH_GIB;
        }
        let mut day = p.incremental_day_gib;
        if day > DAY_GIB && !allowed {
            warnings.push(format!(
                "[prune] incremental_day_gib = {day} is over {DAY_GIB}: {DAY_GIB} is used \
                 (more needs incremental_limits_allowance = true)"
            ));
            day = DAY_GIB;
        }
        let mut pause = p.incremental_pause_secs;
        if pause < PAUSE_SECS && !allowed {
            warnings.push(format!(
                "[prune] incremental_pause_secs = {pause} is under {PAUSE_SECS}: {PAUSE_SECS} is \
                 used (less needs incremental_limits_allowance = true)"
            ));
            pause = PAUSE_SECS;
        }
        (
            Self {
                batch_bytes: batch.saturating_mul(GIB),
                pause: Duration::from_secs(pause),
                day_bytes: day.saturating_mul(GIB),
            },
            warnings,
        )
    }
}

/// The day's record: the UTC day, the bytes deleted on it, and when the
/// last batch ended. Before the first file of each batch, the batch's whole
/// allowance is saved as `reserved`: a pass that dies in a batch (no drop,
/// no save) leaves the reservation, which the next pass counts as deleted.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    /// Days since the epoch (UTC).
    pub day: u64,
    /// The bytes deleted on that day (by the batches that ended).
    pub bytes: u64,
    /// When the last batch ended (ms since the epoch), on any day.
    pub last_batch_end_ms: u64,
    /// The same moment on the monotonic clock (ms since boot), so a clock
    /// set forward never shortens the pause.
    #[serde(default)]
    pub last_batch_end_mono_ms: u64,
    /// The allowance of the open batch, saved before its first file.
    #[serde(default)]
    pub reserved: u64,
    /// The day's cap refused a file: no delete starts again that day.
    #[serde(default)]
    pub full: bool,
}

/// What [`Ledger::load`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Found {
    /// A record, or none.
    Clean,
    /// A record that can't be read: counted as a full day.
    Damaged,
    /// An open batch's reservation: an earlier pass died in it. The
    /// reservation is counted as deleted, and a full pause comes first.
    Interrupted,
}

impl Ledger {
    /// The record in `home`, or an empty one, and what was found. A record
    /// that can't be read counts as full for today, so a damaged file never
    /// lifts the cap (the pacer writes that full record back, so the next
    /// UTC day starts at 0 again).
    #[must_use]
    pub fn load(home: &Home, now_ms: u64) -> (Self, Found) {
        let full = Self {
            day: now_ms / DAY_MS,
            bytes: u64::MAX,
            last_batch_end_ms: now_ms,
            last_batch_end_mono_ms: 0,
            reserved: 0,
            full: true,
        };
        let mut ledger: Self = match std::fs::read(home.root().join(LEDGER)) {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(ledger) => ledger,
                Err(_) => return (full, Found::Damaged),
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return (Self::default(), Found::Clean);
            }
            Err(_) => return (full, Found::Damaged),
        };
        if ledger.reserved == 0 {
            return (ledger, Found::Clean);
        }
        ledger.bytes = ledger.bytes.saturating_add(ledger.reserved);
        ledger.reserved = 0;
        ledger.last_batch_end_ms = ledger.last_batch_end_ms.max(now_ms);
        (ledger, Found::Interrupted)
    }

    fn save(&self, home: &Home) -> io::Result<()> {
        let root = crate::fsat::Dir::open(home.root())?;
        let text = serde_json::to_vec(self).map_err(io::Error::other)?;
        // Durable (file and directory synced): a reservation must be on disk
        // before the first file of its batch goes.
        root.write_atomic(std::ffi::OsStr::new(LEDGER), &text, true)
    }
}

/// The message when the day's cap is reached.
#[derive(Debug)]
pub struct DayCapReached;

impl std::fmt::Display for DayCapReached {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "the day's cap of incremental deletes is reached ([prune] incremental_day_gib): \
             a pass on a later UTC day finishes it",
        )
    }
}

/// The error a [`Pacer`] gives when it stops the pass: the day's cap, or a
/// day's record it can't save. No file after it is unlinked in this pass,
/// and what is left waits for a later pass.
#[derive(Debug)]
pub struct Stop(pub String);

impl std::fmt::Display for Stop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Stop {}

/// Whether `error` is a [`Stop`].
#[must_use]
pub fn is_stop(error: &io::Error) -> bool {
    error
        .get_ref()
        .is_some_and(|inner| inner.downcast_ref::<Stop>().is_some())
}

/// Paces the deletes of one pass: see the module docs. An unlimited pacer
/// (every delete outside the incremental sweep) does nothing.
pub struct Pacer<'a> {
    inner: Option<Paced<'a>>,
}

struct Paced<'a> {
    home: &'a Home,
    limits: Limits,
    now: Box<dyn Fn() -> u64 + 'a>,
    /// The monotonic clock (ms since boot).
    mono: Box<dyn Fn() -> u64 + 'a>,
    /// An earlier pass died in a batch: a full pause comes first.
    full_pause_first: bool,
    sleep: Box<dyn FnMut(Duration) + 'a>,
    ledger: Ledger,
    /// Bytes in the open batch.
    batch: u64,
    /// Whether a batch is open (its reservation is saved).
    open: bool,
    /// The UTC day of the open batch's reservation.
    batch_day: u64,
    /// Batches ended in this pass.
    batches: u64,
    /// Bytes counted in this pass.
    counted: u64,
    /// Whether the first file was counted (the pause carried over from an
    /// earlier pass runs before it).
    started: bool,
    /// Why this pass stopped deleting, once it did.
    stopped: Option<String>,
}

impl<'a> Pacer<'a> {
    /// A pacer that never limits.
    #[must_use]
    pub fn unlimited() -> Self {
        Self { inner: None }
    }

    /// A pacer with `limits`, the real clock and real sleeps.
    #[must_use]
    pub fn new(home: &'a Home, limits: Limits) -> Self {
        Self::with_clocks(
            home,
            limits,
            crate::events::now_ms,
            monotonic_ms,
            std::thread::sleep,
        )
    }

    /// A pacer with `limits`, the clock `now` (ms since the epoch, also used
    /// as the monotonic clock) and the sleep `sleep` (tests).
    #[must_use]
    pub fn with_clock(
        home: &'a Home,
        limits: Limits,
        now: impl Fn() -> u64 + Clone + 'a,
        sleep: impl FnMut(Duration) + 'a,
    ) -> Self {
        Self::with_clocks(home, limits, now.clone(), now, sleep)
    }

    /// A pacer with `limits`, the wall clock `now` (ms since the epoch), the
    /// monotonic clock `mono` (ms since boot) and the sleep `sleep`. A
    /// damaged or interrupted record is written back corrected first; if
    /// that fails, the pass deletes nothing.
    #[must_use]
    pub fn with_clocks(
        home: &'a Home,
        limits: Limits,
        now: impl Fn() -> u64 + 'a,
        mono: impl Fn() -> u64 + 'a,
        sleep: impl FnMut(Duration) + 'a,
    ) -> Self {
        let (mut ledger, found) = Ledger::load(home, now());
        // A recovered record's end of batch is now, on both clocks, so the
        // saved record keeps the full pause even if this pass deletes
        // nothing.
        if found == Found::Interrupted {
            ledger.last_batch_end_ms = now();
            ledger.last_batch_end_mono_ms = mono();
        }
        let mut stopped = None;
        if found != Found::Clean {
            let saved = ledger.save(home);
            crate::events::emit(
                home,
                "prune.ledger_corrected",
                serde_json::json!({
                    "file": LEDGER,
                    "found": format!("{found:?}").to_lowercase(),
                    "ledger": ledger,
                    "saved": saved.as_ref().map_err(ToString::to_string).err(),
                }),
            );
            if let Err(error) = saved {
                stopped = Some(format!("the day's record {LEDGER} can't be saved: {error}"));
            }
        }
        Self {
            inner: Some(Paced {
                home,
                limits,
                now: Box::new(now),
                mono: Box::new(mono),
                full_pause_first: found == Found::Interrupted,
                sleep: Box::new(sleep),
                ledger,
                batch: 0,
                open: false,
                batch_day: 0,
                batches: 0,
                counted: 0,
                started: false,
                stopped,
            }),
        }
    }

    /// Whether this pacer limits.
    #[must_use]
    pub fn limited(&self) -> bool {
        self.inner.is_some()
    }

    /// The limits, if any.
    #[must_use]
    pub fn limits(&self) -> Option<Limits> {
        self.inner.as_ref().map(|p| p.limits)
    }

    /// The bytes deleted today (by every pass of the day), if limited.
    #[must_use]
    pub fn today(&mut self) -> Option<u64> {
        let p = self.inner.as_mut()?;
        p.roll();
        Some(p.ledger.bytes)
    }

    /// The bytes counted in this pass.
    #[must_use]
    pub fn counted(&self) -> u64 {
        self.inner.as_ref().map_or(0, |p| p.counted)
    }

    /// Whether no delete may start: this pass stopped, or the day's cap is
    /// reached (or refused a file today).
    #[must_use]
    pub fn exhausted(&mut self) -> bool {
        self.inner.as_mut().is_some_and(|p| {
            p.roll();
            p.stopped.is_some() || p.ledger.full || p.ledger.bytes >= p.limits.day_bytes
        })
    }

    /// Why no delete may start (see [`Pacer::exhausted`]).
    #[must_use]
    pub fn stop_reason(&self) -> String {
        self.inner
            .as_ref()
            .and_then(|p| p.stopped.clone())
            .unwrap_or_else(|| DayCapReached.to_string())
    }

    /// Counts a file of `bytes` that is about to be unlinked. It ends the
    /// open batch (and pauses) first when this file would take it past the
    /// batch size, and saves the next batch's reservation before its first
    /// file.
    ///
    /// # Errors
    ///
    /// The file must not be unlinked:
    /// - [`Stop`]: the day's cap, or a day's record that can't be saved.
    ///   The pass deletes nothing more.
    /// - another error: the file alone is larger than a batch or a day's
    ///   cap, so no pass can delete it. The pass goes on with other files.
    pub fn step(&mut self, bytes: u64) -> io::Result<()> {
        let Some(p) = self.inner.as_mut() else {
            return Ok(());
        };
        if let Some(why) = &p.stopped {
            return Err(io::Error::other(Stop(why.clone())));
        }
        // An empty file frees nothing: it is neither counted nor reserved.
        if bytes == 0 {
            return Ok(());
        }
        if !p.started {
            p.started = true;
            // The pause after the last batch of an earlier pass: the time
            // that passed is the smaller of the wall clock's and the
            // monotonic clock's (a clock set forward never shortens it), and
            // after a reboot, or a pass that died in a batch, the full pause.
            let pause_ms = u64::try_from(p.limits.pause.as_millis()).unwrap_or(u64::MAX);
            if p.full_pause_first {
                (p.sleep)(p.limits.pause);
            } else if p.ledger.last_batch_end_ms > 0 {
                let wall = (p.now)().saturating_sub(p.ledger.last_batch_end_ms);
                let then = p.ledger.last_batch_end_mono_ms;
                let mono_now = (p.mono)();
                // A monotonic clock behind the record: a reboot (0, the
                // full pause).
                let mono = if then == 0 {
                    wall
                } else {
                    mono_now.saturating_sub(then)
                };
                let since = wall.min(mono);
                if since < pause_ms {
                    (p.sleep)(Duration::from_millis(pause_ms - since));
                }
            }
        }
        let most = p.limits.batch_bytes.min(p.limits.day_bytes);
        if bytes > most {
            return Err(io::Error::other(format!(
                "a file of {bytes} bytes is larger than a batch or a day's cap ({most} bytes, \
                 [prune] incremental_batch_gib and incremental_day_gib): it is not deleted"
            )));
        }
        p.roll();
        // A batch open across UTC midnight ends: the next file is reserved
        // against the new day.
        if p.open && p.batch_day != p.ledger.day {
            p.end_batch()?;
            (p.sleep)(p.limits.pause);
            p.roll();
        }
        p.check_day(bytes)?;
        if p.open && p.batch.saturating_add(bytes) > p.limits.batch_bytes {
            p.end_batch()?;
            (p.sleep)(p.limits.pause);
            p.roll();
            p.check_day(bytes)?;
        }
        if !p.open {
            p.reserve()?;
            // The save can take long (it is synced): if UTC midnight passed
            // meanwhile, reserve again against the new day before the file
            // goes.
            p.roll();
            if p.batch_day != p.ledger.day {
                p.reserve()?;
                p.check_day(bytes)?;
            }
        }
        p.batch = p.batch.saturating_add(bytes);
        p.counted = p.counted.saturating_add(bytes);
        p.ledger.bytes = p.ledger.bytes.saturating_add(bytes);
        Ok(())
    }

    /// Ends the open batch, if any (its pause runs at the start of the next
    /// pass). Also runs on drop. If the save fails, the saved reservation
    /// still counts the whole batch.
    pub fn finish(&mut self) {
        if let Some(p) = self.inner.as_mut()
            && p.open
        {
            let _ = p.end_batch();
        }
    }
}

impl Drop for Pacer<'_> {
    fn drop(&mut self) {
        self.finish();
    }
}

impl Paced<'_> {
    /// A new UTC day starts at 0 bytes. The day only moves forward: a clock
    /// set back to an earlier day still counts against the recorded day, so
    /// a correction never grants a second budget.
    fn roll(&mut self) {
        let day = (self.now)() / DAY_MS;
        if day > self.ledger.day {
            self.ledger.day = day;
            self.ledger.bytes = 0;
            self.ledger.full = false;
        }
    }

    /// Stops the pass with `why`, as an error.
    fn stop(&mut self, why: String) -> io::Error {
        self.stopped = Some(why.clone());
        io::Error::other(Stop(why))
    }

    /// Refuses a file that would take the day past its cap, and records
    /// the refusal (`full`), so no later pass that day starts a delete.
    fn check_day(&mut self, bytes: u64) -> io::Result<()> {
        if !self.ledger.full && self.ledger.bytes.saturating_add(bytes) <= self.limits.day_bytes {
            return Ok(());
        }
        self.ledger.full = true;
        // The in-memory stop holds for this pass even if the save fails.
        let _ = self.save_now();
        Err(self.stop(DayCapReached.to_string()))
    }

    /// Saves the open batch's whole allowance before its first file.
    fn reserve(&mut self) -> io::Result<()> {
        self.ledger.reserved = self
            .limits
            .batch_bytes
            .min(self.limits.day_bytes.saturating_sub(self.ledger.bytes));
        if let Err(error) = self.save_now() {
            return Err(self.stop(format!(
                "the day's record {LEDGER} can't be saved before a batch: {error}"
            )));
        }
        self.open = true;
        self.batch_day = self.ledger.day;
        Ok(())
    }

    fn save_now(&self) -> io::Result<()> {
        self.ledger.save(self.home)
    }

    fn end_batch(&mut self) -> io::Result<()> {
        self.batches += 1;
        self.ledger.last_batch_end_ms = (self.now)();
        self.ledger.last_batch_end_mono_ms = (self.mono)();
        self.ledger.reserved = 0;
        let saved = self.save_now();
        crate::events::emit(
            self.home,
            "prune.batch",
            serde_json::json!({
                "batch": self.batches,
                "bytes": self.batch,
                "today_bytes": self.ledger.bytes,
                "limits": self.limits,
                "saved": saved.as_ref().map_err(ToString::to_string).err(),
            }),
        );
        self.batch = 0;
        self.open = false;
        if let Err(error) = saved {
            return Err(self.stop(format!(
                "the day's record {LEDGER} can't be saved after a batch: {error}"
            )));
        }
        Ok(())
    }
}

/// The monotonic clock in ms (since boot, as the OS counts it).
fn monotonic_ms() -> u64 {
    // SAFETY: zeroed is a valid `timespec` to fill.
    let mut ts: libc::timespec = unsafe { std::mem::zeroed() };
    // SAFETY: a valid clock id and output buffer.
    if unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) } != 0 {
        return 0;
    }
    #[allow(
        clippy::useless_conversion,
        reason = "the field types differ by platform"
    )]
    let (secs, nanos) = (
        u64::try_from(ts.tv_sec).unwrap_or(0),
        u64::try_from(ts.tv_nsec).unwrap_or(0),
    );
    secs.saturating_mul(1000).saturating_add(nanos / 1_000_000)
}
