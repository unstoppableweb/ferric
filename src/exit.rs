//! Exit codes of the shim and the CLI. A build child that dies of a signal is
//! reported by re-raising that signal (see `signals::reraise`), not by a code.

/// Ferric itself failed (not cargo).
pub const INTERNAL: u8 = 70;
/// The recursion guard refused: a shim loop, or a real cargo that is a shim.
pub const REFUSED_LOOP: u8 = 86;
/// The target was moved, copied, shared, unresolvable or holds source (phase 02).
pub const REFUSED_TARGET: u8 = 87;
/// Free space is below the refuse floor (phase 06).
pub const REFUSED_SPACE: u8 = 88;
/// A read-only slot or lease report includes a busy or unknown state.
pub const PROBE_BUSY_OR_UNKNOWN: u8 = 89;
/// The next hop could not be executed.
pub const EXEC_FAILED: u8 = 126;
/// No real cargo was found.
pub const NO_CARGO: u8 = 127;
/// A CLI usage error, or a refused `ferric kache` subcommand.
pub const USAGE: u8 = 2;
