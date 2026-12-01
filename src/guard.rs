//! The recursion guard: a pure decision on inherited depth and ferric
//! ancestors.

use std::ffi::{OsStr, OsString};
use std::path::Path;

/// The depth variable.
pub const DEPTH_ENV: &str = "FERRIC_SHIM_DEPTH";
/// The hop chain variable (`:`-separated, capped at [`CHAIN_CAP`] entries).
pub const CHAIN_ENV: &str = "FERRIC_SHIM_CHAIN";
/// Most entries kept in the chain.
pub const CHAIN_CAP: usize = 8;

/// The guard's decision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// Go on; the child gets `depth + 1`.
    Proceed {
        /// This pass's depth (0 at the top).
        depth: u32,
    },
    /// Refuse with exit 86.
    Refuse {
        /// One line for stderr.
        reason: String,
    },
}

/// Decides from inherited depth (absent = 0; malformed = refuse), the number
/// of ferric ancestors (`None`: the count is incomplete, which refuses), and
/// `max_depth`.
#[must_use]
pub fn check(
    depth_var: Option<&OsStr>,
    chain_var: Option<&OsStr>,
    ancestors: Option<u32>,
    max_depth: u32,
) -> Decision {
    let env_depth = match depth_var {
        None => 0,
        Some(value) => match value.to_str().and_then(|s| s.parse::<u32>().ok()) {
            Some(depth) => depth,
            None => {
                let value = value.to_string_lossy().replace(['\n', '\r'], " ");
                return Decision::Refuse {
                    reason: format!(
                        "ferric: refusing to run: malformed {DEPTH_ENV} value '{value}'"
                    ),
                };
            }
        },
    };
    // The ancestor count is the backstop a hop can't reset; the environment
    // can be. Without a complete count there is no trustworthy evidence of
    // the depth: refuse, whatever the environment says.
    let Some(ancestor_depth) = ancestors else {
        return Decision::Refuse {
            reason: format!(
                "ferric: refusing to run: ferric ancestors can't be counted, so a loop can't be ruled out ({DEPTH_ENV} alone can be reset)"
            ),
        };
    };
    let depth = env_depth.max(ancestor_depth);

    if depth >= max_depth {
        let chain = chain_var
            .map(|value| value.to_string_lossy().replace(['\n', '\r'], " "))
            .unwrap_or_default();
        return Decision::Refuse {
            reason: format!(
                "ferric: refusing to run: cargo shim loop (depth {depth} (env {env_depth}, ferric ancestors {ancestor_depth}) ≥ max {max_depth}; chain: {chain})"
            ),
        };
    }
    Decision::Proceed { depth }
}

/// The chain for the child: `chain` plus `program`, keeping the last
/// [`CHAIN_CAP`] entries.
#[must_use]
pub fn chain_push(chain: Option<&OsStr>, program: &Path) -> OsString {
    let mut entries: Vec<String> = chain
        .map(OsStr::to_string_lossy)
        .map(|chain| {
            chain
                .split(':')
                .filter(|entry| !entry.is_empty())
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    entries.push(program.to_string_lossy().into_owned());
    if entries.len() > CHAIN_CAP {
        entries.drain(..entries.len() - CHAIN_CAP);
    }
    OsString::from(entries.join(":"))
}

#[cfg(test)]
mod tests {
    use super::{CHAIN_CAP, Decision, chain_push, check};
    use std::ffi::OsStr;
    use std::path::Path;

    #[test]
    fn check_accepts_absent_and_below_limit_depths() {
        assert_eq!(
            check(None, None, Some(0), 8),
            Decision::Proceed { depth: 0 }
        );
        // No complete ancestor count: refuse, even with a valid env depth.
        assert!(matches!(
            check(None, None, None, 8),
            Decision::Refuse { .. }
        ));
        assert!(matches!(
            check(Some(OsStr::new("0")), None, None, 8),
            Decision::Refuse { .. }
        ));
        assert_eq!(
            check(Some(OsStr::new("7")), None, Some(0), 8),
            Decision::Proceed { depth: 7 }
        );
        assert_eq!(
            check(Some(OsStr::new("0")), None, Some(3), 8),
            Decision::Proceed { depth: 3 }
        );
        assert_eq!(
            check(Some(OsStr::new("4")), None, Some(1), 8),
            Decision::Proceed { depth: 4 }
        );
    }

    #[test]
    fn check_refuses_at_limit_with_chain_and_refuses_huge_or_malformed_depth() {
        let Decision::Refuse { reason } =
            check(Some(OsStr::new("8")), Some(OsStr::new("a:b:c")), Some(0), 8)
        else {
            panic!("depth at limit must be refused");
        };
        assert!(reason.contains("depth 8"));
        assert!(reason.contains("env 8, ferric ancestors 0"));
        assert!(reason.contains("max 8"));
        assert!(reason.contains("chain: a:b:c"));

        let Decision::Refuse { reason } =
            check(Some(OsStr::new("0")), Some(OsStr::new("reset")), Some(8), 8)
        else {
            panic!("ancestor depth at limit must be refused");
        };
        assert!(reason.contains("depth 8 (env 0, ferric ancestors 8)"));

        assert!(matches!(
            check(Some(OsStr::new("4294967295")), None, None, 8),
            Decision::Refuse { .. }
        ));
        assert!(matches!(
            check(Some(OsStr::new("not-a-number")), None, None, 8),
            Decision::Refuse { reason } if reason.contains("malformed FERRIC_SHIM_DEPTH")
        ));
        assert!(matches!(
            check(Some(OsStr::new("4294967296")), None, None, 8),
            Decision::Refuse { reason } if reason.contains("malformed FERRIC_SHIM_DEPTH")
        ));
    }

    #[test]
    fn chain_push_keeps_the_last_cap_entries() {
        let chain = (0..CHAIN_CAP)
            .map(|index| format!("p{index}"))
            .collect::<Vec<_>>()
            .join(":");
        let result = chain_push(Some(OsStr::new(&chain)), Path::new("next"));
        let entries: Vec<_> = result.to_str().unwrap().split(':').collect();
        assert_eq!(entries.len(), CHAIN_CAP);
        assert_eq!(entries[0], "p1");
        assert_eq!(entries[CHAIN_CAP - 1], "next");
    }
}
