//! Fault injection for the committed contract tests and the scratch tests
//! (`tests/scratch/`), compiled into debug builds only: release builds
//! never read `FERRIC_TEST_FAULT`.
//!
//! `FERRIC_TEST_FAULT` is a comma-separated list. An entry is a fault name
//! (`child-setup`), `name:<unix ms>` for a fault that holds until then, or
//! `name#<n>` for a fault that fires on the first `n` checks in each
//! process (armed at the read it guards, so a test needn't race a clock).

/// The variable tests set.
pub const FAULT_ENV: &str = "FERRIC_TEST_FAULT";

/// Whether the fault `name` is injected now.
#[must_use]
pub fn active(name: &str) -> bool {
    #[cfg(debug_assertions)]
    {
        let Some(spec) = std::env::var_os(FAULT_ENV) else {
            return false;
        };
        let spec = spec.to_string_lossy();
        spec.split(',').any(|entry| match entry.split_once(':') {
            None if entry.contains('#') => counted(entry, name),
            None => entry == name,
            Some((fault, until)) => {
                fault == name
                    && until.parse::<u128>().is_ok_and(|until| {
                        std::time::SystemTime::now()
                            .duration_since(std::time::UNIX_EPOCH)
                            .is_ok_and(|now| now.as_millis() < until)
                    })
            }
        })
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = name;
        false
    }
}

/// A `name#<n>` entry: true for the first `n` checks of `name` in this
/// process.
#[cfg(debug_assertions)]
fn counted(entry: &str, name: &str) -> bool {
    static CHECKS: std::sync::Mutex<Vec<(String, u64)>> = std::sync::Mutex::new(Vec::new());
    let Some((fault, count)) = entry.split_once('#') else {
        return false;
    };
    let Ok(count) = count.parse::<u64>() else {
        return false;
    };
    if fault != name {
        return false;
    }
    let Ok(mut checks) = CHECKS.lock() else {
        return false;
    };
    let seen = if let Some((_, seen)) = checks.iter_mut().find(|(f, _)| f == fault) {
        seen
    } else {
        checks.push((fault.to_owned(), 0));
        &mut checks.last_mut().expect("just pushed").1
    };
    *seen += 1;
    *seen <= count
}

/// The variable naming pause points: `point:dir[,point:dir…]`.
pub const PAUSE_ENV: &str = "FERRIC_TEST_PAUSE";

/// The variable naming the trace file.
pub const TRACE_ENV: &str = "FERRIC_TEST_TRACE";

/// The variable naming the file whose text reads are traced.
pub const TRACE_READ_ENV: &str = "FERRIC_TEST_TRACE_READ";

/// A pause point for the contract tests (debug builds only): if
/// `FERRIC_TEST_PAUSE` names `point`, the first process to reach it
/// creates `<dir>/<point>.reached` (exclusively: it fires once, whichever
/// process inherited the variable) and waits up to 15 s for
/// `<dir>/<point>.go`. Never call it in a forked child before exec or in a
/// signal handler.
pub fn pause(point: &str) {
    #[cfg(debug_assertions)]
    {
        let Some(spec) = std::env::var_os(PAUSE_ENV) else {
            return;
        };
        let spec = spec.to_string_lossy().into_owned();
        for entry in spec.split(',') {
            let Some((name, dir)) = entry.split_once(':') else {
                continue;
            };
            if name != point {
                continue;
            }
            let dir = std::path::Path::new(dir);
            // Fire once: the first process to claim the point pauses. The
            // `.reached` marker appears atomically, with its pid inside.
            if std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(dir.join(format!("{point}.claimed")))
                .is_err()
            {
                return;
            }
            let temporary = dir.join(format!("{point}.reached.{}", std::process::id()));
            let _ = std::fs::write(&temporary, std::process::id().to_string());
            let _ = std::fs::rename(&temporary, dir.join(format!("{point}.reached")));
            let go = dir.join(format!("{point}.go"));
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
            while !go.exists() {
                if std::time::Instant::now() >= deadline {
                    assert_ne!(point, "targets.forget-before-lease", "pause expired");
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            return;
        }
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = point;
    }
}

/// A trace marker for the contract tests (debug builds only): appends
/// `<ns> <pid> <marker>` to the file `FERRIC_TEST_TRACE` names, so a test
/// can assert the order of events instead of timing them.
pub fn trace(marker: &str) {
    #[cfg(debug_assertions)]
    {
        use std::io::Write as _;
        let Some(path) = std::env::var_os(TRACE_ENV) else {
            return;
        };
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        if let Ok(mut file) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
        {
            // One write for the whole line: `writeln!` on a file can split
            // it into several, and another process's line can then land in
            // between.
            let line = format!("{now} {} {marker}\n", std::process::id());
            let _ = file.write_all(line.as_bytes());
        }
    }
    #[cfg(not(debug_assertions))]
    {
        let _ = marker;
    }
}
