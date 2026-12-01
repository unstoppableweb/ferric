//! `ferric`: run as `cargo` (a symlink in `$FERRIC_HOME/bin`) it is the cargo
//! shim; run as `ferric-holder` it is the lock holder the shim starts;
//! otherwise it is the CLI.

use std::path::Path;
use std::process::ExitCode;

fn main() -> ExitCode {
    let argv0 = std::env::args_os().next().unwrap_or_default();
    let name = Path::new(&argv0)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default()
        .to_owned();
    match name.as_str() {
        "cargo" => {
            let code = ferric::shim::run();
            // No watchdog helper stays held (stopped) after the shim exits.
            ferric::launch::quiesce_helpers(std::time::Duration::from_secs(5));
            code
        }
        ferric::holder::HOLDER_ARGV0 => ferric::holder::run_holder(),
        _ => ferric::cli::run(),
    }
}
