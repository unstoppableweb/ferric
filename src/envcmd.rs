//! `ferric env`: the opt-in shell environment.

use anyhow::Context as _;

use crate::config::Config;
use crate::home::Home;

/// Output syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    /// POSIX `export` lines.
    Sh,
    /// fish `set -gx` lines.
    Fish,
}

/// The exports: `FERRIC_HOME`, `PATH` with `home`'s `bin/` first (and any
/// existing copy of it removed), `CARGO_BUILD_JOBS` (when `cfg.jobs > 0`),
/// and with `kache` `FERRIC_KACHE=1`. Values are shell-quoted.
///
/// # Errors
///
/// `PATH` is not valid UTF-8.
pub fn render(home: &Home, cfg: &Config, shell: Shell, kache: bool) -> anyhow::Result<String> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    path.to_str().context("PATH is not valid UTF-8")?;

    let bin_dir = home.bin_dir();
    let mut entries = vec![bin_dir.clone()];
    entries.extend(std::env::split_paths(&path).filter(|entry| entry != &bin_dir));
    let joined_path = std::env::join_paths(&entries).context("join PATH entries")?;

    let mut exports = vec![
        ("FERRIC_HOME", path_string(home.root())?),
        (
            "PATH",
            joined_path
                .to_str()
                .context("PATH is not valid UTF-8")?
                .to_owned(),
        ),
    ];
    if cfg.jobs > 0 {
        exports.push(("CARGO_BUILD_JOBS", cfg.jobs.to_string()));
    }
    if kache {
        exports.push(("FERRIC_KACHE", "1".to_owned()));
    }

    let mut output = String::new();
    for (name, value) in exports {
        match shell {
            Shell::Sh => {
                output.push_str("export ");
                output.push_str(name);
                output.push('=');
                output.push_str(&quote_sh(&value));
                output.push('\n');
            }
            Shell::Fish if name == "PATH" => {
                output.push_str("set -gx PATH");
                for entry in &entries {
                    output.push(' ');
                    output.push_str(&quote_fish(&path_string(entry)?));
                }
                output.push('\n');
            }
            Shell::Fish => {
                output.push_str("set -gx ");
                output.push_str(name);
                output.push(' ');
                output.push_str(&quote_fish(&value));
                output.push('\n');
            }
        }
    }
    output.push_str("# ferric: opt-in for this shell only; never add this to a login rc file.\n");
    Ok(output)
}

fn path_string(path: &std::path::Path) -> anyhow::Result<String> {
    path.to_str()
        .map(str::to_owned)
        .context("ferric paths must be valid UTF-8 for shell output")
}

fn quote_sh(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn quote_fish(value: &str) -> String {
    format!("'{}'", value.replace('\\', "\\\\").replace('\'', "\\'"))
}
