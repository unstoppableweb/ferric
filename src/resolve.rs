//! Finding the real cargo: `FERRIC_REAL_CARGO`, else the first `cargo` on
//! `PATH` that is not in a shim dir, is a regular executable, and is not the
//! same file (dev, inode) as ferric or Kache. The path is returned as found,
//! never canonicalized, so the rustup proxy keeps its argv0.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use crate::home::Home;

/// Why no real cargo was accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolveError {
    /// No candidate on `PATH`.
    NotFound,
    /// `FERRIC_REAL_CARGO` (or the only candidate) is a shim, ferric or Kache.
    IsShim(PathBuf),
}

/// Whether `dir` is a shim directory: `home`'s `bin/` or `kache/shims/`
/// (compared canonically when they exist), or any `*/build-guard/bin`.
#[must_use]
pub fn is_shim_dir(dir: &Path, home: &Home) -> bool {
    if dir.ends_with(Path::new("build-guard/bin")) {
        return true;
    }
    let shim_dirs = [home.bin_dir(), home.kache_shim_dir()];
    if shim_dirs.iter().any(|shim| dir == shim) {
        return true;
    }

    let canonical_dir = dir.canonicalize().ok();
    shim_dirs.iter().any(|shim| {
        canonical_dir
            .as_ref()
            .zip(shim.canonicalize().ok().as_ref())
            .is_some_and(|(dir, shim)| dir == shim)
    })
}

/// Resolves the real cargo. `override_var` is `FERRIC_REAL_CARGO`;
/// `exclude` are executables a candidate must not be (ferric's own exe, the
/// Kache binary), compared by dev and inode after following symlinks.
///
/// # Errors
///
/// See [`ResolveError`].
pub fn real_cargo(
    path_var: Option<&OsStr>,
    override_var: Option<&OsStr>,
    home: &Home,
    exclude: &[&Path],
) -> Result<PathBuf, ResolveError> {
    if let Some(value) = override_var.filter(|value| !value.is_empty()) {
        let path = PathBuf::from(value);
        return match validate(&path, home, exclude) {
            Validation::Accepted => Ok(path),
            Validation::Missing => Err(ResolveError::NotFound),
            Validation::Rejected => Err(ResolveError::IsShim(path)),
        };
    }

    for dir in path_var.into_iter().flat_map(std::env::split_paths) {
        let candidate = dir.join("cargo");
        if is_shim_dir(&dir, home) {
            continue;
        }
        if validate(&candidate, home, exclude) == Validation::Accepted {
            return Ok(candidate);
        }
    }
    Err(ResolveError::NotFound)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Validation {
    Accepted,
    Rejected,
    Missing,
}

fn validate(path: &Path, home: &Home, exclude: &[&Path]) -> Validation {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Validation::Missing;
        }
        Err(_) => return Validation::Missing,
    };
    if !metadata.is_file() || !executable(&metadata) {
        return Validation::Rejected;
    }
    if path
        .parent()
        .is_some_and(|parent| is_shim_dir(parent, home))
    {
        return Validation::Rejected;
    }
    if exclude
        .iter()
        .any(|excluded| same_file(&metadata, excluded))
    {
        return Validation::Rejected;
    }
    Validation::Accepted
}

#[cfg(unix)]
fn executable(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    metadata.permissions().mode() & 0o111 != 0
}

#[cfg(not(unix))]
fn executable(_metadata: &std::fs::Metadata) -> bool {
    true
}

pub(crate) fn clippy_proxy(cargo: &Path) -> Option<bool> {
    let metadata = cargo.metadata().ok()?;
    let home = std::env::var_os("CARGO_HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".cargo")))?;
    if !same_file(&metadata, &home.join("bin/cargo-clippy")) {
        return None;
    }
    for dir in std::env::split_paths(&std::env::var_os("PATH")?) {
        let path = dir.join("cargo-clippy");
        if path.try_exists().ok()? {
            return Some(same_file(&metadata, &path));
        }
    }
    None
}

#[cfg(unix)]
fn same_file(metadata: &std::fs::Metadata, path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    std::fs::metadata(path)
        .is_ok_and(|other| metadata.dev() == other.dev() && metadata.ino() == other.ino())
}

#[cfg(not(unix))]
fn same_file(_metadata: &std::fs::Metadata, _path: &Path) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::{ResolveError, is_shim_dir, real_cargo};
    use crate::home::Home;
    use std::ffi::OsStr;
    use std::os::unix::fs::{PermissionsExt as _, symlink};
    use std::path::Path;

    fn executable(path: &Path) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn path_scan_skips_shim_dirs_excluded_inodes_and_non_executables() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::at(temp.path().join("home"));
        let excluded = temp.path().join("ferric");
        executable(&excluded);

        let ferric_dir = home.bin_dir();
        let kache_dir = home.kache_shim_dir();
        let build_guard_dir = temp.path().join("x/build-guard/bin");
        let symlink_dir = temp.path().join("same-inode");
        let nonexec_dir = temp.path().join("nonexec");
        let good_dir = temp.path().join("good");
        executable(&ferric_dir.join("cargo"));
        executable(&kache_dir.join("cargo"));
        executable(&build_guard_dir.join("cargo"));
        std::fs::create_dir_all(&symlink_dir).unwrap();
        symlink(&excluded, symlink_dir.join("cargo")).unwrap();
        std::fs::create_dir_all(&nonexec_dir).unwrap();
        std::fs::write(nonexec_dir.join("cargo"), "no execute bit").unwrap();
        executable(&good_dir.join("cargo"));

        assert!(is_shim_dir(&ferric_dir, &home));
        assert!(is_shim_dir(&kache_dir, &home));
        assert!(is_shim_dir(&build_guard_dir, &home));
        let path = std::env::join_paths([
            ferric_dir.as_path(),
            kache_dir.as_path(),
            build_guard_dir.as_path(),
            symlink_dir.as_path(),
            nonexec_dir.as_path(),
            good_dir.as_path(),
        ])
        .unwrap();
        assert_eq!(
            real_cargo(Some(&path), None, &home, &[&excluded]),
            Ok(good_dir.join("cargo"))
        );
    }

    #[test]
    fn path_scan_returns_a_valid_symlink_without_canonicalizing_it() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::at(temp.path().join("home"));
        let target = temp.path().join("toolchain/bin/cargo-real");
        executable(&target);
        let proxy_dir = temp.path().join("proxy");
        std::fs::create_dir_all(&proxy_dir).unwrap();
        let proxy = proxy_dir.join("cargo");
        symlink(&target, &proxy).unwrap();
        let path = std::env::join_paths([proxy_dir.as_path()]).unwrap();
        assert_eq!(real_cargo(Some(&path), None, &home, &[]), Ok(proxy));
    }

    #[test]
    fn override_is_validated_as_a_single_candidate() {
        let temp = tempfile::tempdir().unwrap();
        let home = Home::at(temp.path().join("home"));
        let valid = temp.path().join("cargo");
        executable(&valid);
        assert_eq!(
            real_cargo(None, Some(valid.as_os_str()), &home, &[]),
            Ok(valid.clone())
        );

        let excluded = [valid.as_path()];
        assert_eq!(
            real_cargo(None, Some(valid.as_os_str()), &home, &excluded),
            Err(ResolveError::IsShim(valid.clone()))
        );
        assert_eq!(
            real_cargo(None, Some(OsStr::new("")), &home, &[]),
            Err(ResolveError::NotFound)
        );
        assert_eq!(
            real_cargo(
                None,
                Some(temp.path().join("missing").as_os_str()),
                &home,
                &[]
            ),
            Err(ResolveError::NotFound)
        );
    }
}
