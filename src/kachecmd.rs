//! `ferric kache`: the pinned Kache with ferric's environment, allowlisted.
//!
//! Only read-only or ferric-sanctioned commands, each with an exact list of
//! permitted options: anything that installs persistent integration
//! (`init`), deletes targets (`clean`), evicts by policy, or writes a file of
//! the caller's choosing (`stats --output`, `--record`) is refused before
//! Kache starts.

use std::ffi::OsString;

/// One permitted option: its name and whether it takes a value.
type Opt = (&'static str, bool);

const STATS: &[Opt] = &[
    ("--json", false),
    ("--since", true),
    ("--last-build", false),
    ("--root", true),
    ("--full", false),
    ("--format", true),
    ("--top", true),
    ("--redact", false),
];
const GC: &[Opt] = &[("--json", false), ("--dry-run", false)];
const EXPLAIN: &[Opt] = &[("--all", false), ("--json", false), ("--root", true)];
/// `stats --format` values that print to stdout.
const FORMATS: &[&str] = &["text", "json", "markdown", "github"];

/// Whether `args` is an allowed Kache command: `stats`, `gc`, `explain`
/// (each with its permitted options only), `daemon start|stop|status`, or
/// `--version`/`-V` alone. Everything else is refused.
#[must_use]
pub fn allowed(args: &[OsString]) -> bool {
    let Some(words) = args
        .iter()
        .map(|a| a.to_str())
        .collect::<Option<Vec<&str>>>()
    else {
        return false;
    };
    match words.as_slice() {
        ["--version" | "-V"] => true,
        ["daemon", "start" | "stop" | "status"] => true,
        ["stats", rest @ ..] => options_ok(rest, STATS, false),
        ["gc", rest @ ..] => options_ok(rest, GC, false),
        ["explain", rest @ ..] => options_ok(rest, EXPLAIN, true),
        _ => false,
    }
}

/// Every word is a permitted option (`--opt`, `--opt value`, `--opt=value`),
/// or, with `positional`, a non-option argument.
fn options_ok(words: &[&str], allowed: &[Opt], positional: bool) -> bool {
    let mut it = words.iter();
    while let Some(&word) = it.next() {
        if !word.starts_with('-') {
            if positional {
                continue;
            }
            return false;
        }
        let (name, inline) = match word.split_once('=') {
            Some((name, value)) => (name, Some(value)),
            None => (word, None),
        };
        let Some(&(_, takes_value)) = allowed.iter().find(|(n, _)| *n == name) else {
            return false;
        };
        let value = match (takes_value, inline) {
            (false, None) => continue,
            (false, Some(_)) => return false,
            (true, Some(value)) => value,
            (true, None) => match it.next() {
                Some(value) => value,
                None => return false,
            },
        };
        if name == "--format" && !FORMATS.contains(&value) {
            return false;
        }
    }
    true
}
