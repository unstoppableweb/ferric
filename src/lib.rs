//! ferric: safe Rust builds on a shared machine where many agents build in
//! parallel git worktrees. See `README.md`, "ferric".

/// Escapes control characters so untrusted text cannot forge output lines
/// or emit terminal control sequences.
pub(crate) fn escape_controls(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}') {
            out.extend(ch.escape_default());
        } else {
            out.push(ch);
        }
    }
    out
}

pub(crate) fn escape_path(path: &std::path::Path) -> String {
    escape_controls(&path.to_string_lossy())
}

pub mod cli;
pub mod config;
pub mod doctor;
pub mod envcmd;
pub mod events;
pub mod exit;
pub mod fault;
pub mod flakerun;
pub mod flaky;
pub mod fsat;
pub mod guard;
pub mod hints;
pub mod holder;
pub mod home;
pub mod kachecli;
pub mod kachecmd;
pub mod kacheenv;
pub mod launch;
pub mod layout;
pub mod lease;
pub mod pace;
pub mod pipes;
pub mod prewarm;
pub mod procinfo;
pub mod procscan;
pub mod prune;
pub mod report;
pub mod resolve;
pub mod scanmon;
pub mod seed;
pub mod setup;
pub mod shim;
pub mod sig;
pub mod signals;
pub mod slots;
pub mod space;
pub mod sweep;
pub mod target;
pub mod tee;
pub mod tree;
pub mod watchdog;
