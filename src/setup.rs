//! `ferric setup`: creates `FERRIC_HOME`'s layout. Writes only under it.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, symlink};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

use crate::config::Config;
use crate::home::{Home, Pool};
use crate::{kacheenv, slots};
use anyhow::Context as _;

static TEMP_ID: AtomicU64 = AtomicU64::new(0);

/// Creates the layout: `bin/cargo` → ferric's own exe (atomic symlink
/// replace), every pool with its capacity (`build_slots` for `build` when
/// given, else the existing capacity, else the default), `kache/{store,
/// runtime,shims}`, `kache/shims/cargo` → the Kache binary when it exists,
/// and `kache/config.toml` from the template when absent.
///
/// # Errors
///
/// Anything under `home` cannot be created.
/// `rewrite_kache_config` replaces an existing Kache config with the template.
pub fn setup(
    home: &Home,
    cfg: &Config,
    build_slots: Option<usize>,
    kache_bin: Option<&Path>,
    rewrite_kache_config: bool,
) -> anyhow::Result<()> {
    create_private_root(home.root())
        .with_context(|| format!("create ferric home {}", home.root().display()))?;
    create_private_dir_all(&home.bin_dir())?;
    create_private_dir_all(&home.slots_dir())?;
    // Waiter records of builds that wait for disk space (phase 06): no
    // slots, records only.
    create_private_dir_all(&home.slots_dir().join("space").join("waiting"))?;

    for pool in Pool::ALL {
        let dir = home.pool_dir(pool);
        create_private_dir_all(&dir)?;
        create_private_dir_all(&dir.join("waiting"))?;
        let capacity = match pool {
            Pool::Build => build_slots
                .or_else(|| slots::capacity(&dir).ok())
                .unwrap_or_else(|| pool.default_capacity()),
            Pool::Cold | Pool::Seed => {
                slots::capacity(&dir).unwrap_or_else(|_| pool.default_capacity())
            }
        };
        slots::ensure_pool(&dir, capacity)
            .with_context(|| format!("create {} slot pool", pool.name()))?;
    }

    // Made here, with the rest of the layout, so the layout is complete
    // after setup. (No sandbox gets write access today. If a later grant
    // names only these directories, a sandboxed build couldn't create
    // them itself.)
    create_private_dir_all(&home.targets_dir())?;
    create_private_dir_all(&home.leases_dir())?;

    create_private_dir_all(&home.kache_dir())?;
    create_private_dir_all(&home.kache_store())?;
    create_private_dir_all(&home.kache_runtime())?;
    create_private_dir_all(&home.kache_shim_dir())?;

    let executable = std::env::current_exe()
        .context("find ferric executable")?
        .canonicalize()
        .context("canonicalize ferric executable")?;
    link_to(&executable, &home.shim_path())
        .with_context(|| format!("install shim at {}", home.shim_path().display()))?;
    // `ferric` itself next to the shim, so `ferric env` puts it on PATH too.
    let ferric_link = home.bin_dir().join("ferric");
    link_to(&executable, &ferric_link)
        .with_context(|| format!("link {}", ferric_link.display()))?;
    // An absolute, resolved path, so builds started anywhere find it.
    let kache_bin = match kache_bin {
        Some(bin) => {
            let bin = bin
                .canonicalize()
                .with_context(|| format!("--kache-bin {}", bin.display()))?;
            save_kache_bin(home, &bin)?;
            Some(bin)
        }
        None => None,
    };
    let kache_bin = kache_bin.as_deref();

    let kache_bin = kache_bin.unwrap_or(&cfg.kache.bin);
    if kache_bin.exists() {
        let target = kache_bin
            .canonicalize()
            .with_context(|| format!("canonicalize Kache binary {}", kache_bin.display()))?;
        atomic_symlink(&target, &home.kache_shim())
            .with_context(|| format!("install Kache shim at {}", home.kache_shim().display()))?;
    }

    let template = kacheenv::config_template(home);
    // Replaced by rename, never removed first: a shim checking it meanwhile
    // sees the old file or the new one, never none (Kache would then fall
    // back to its defaults).
    if rewrite_kache_config {
        replace_file(&home.kache_config(), &template)
    } else {
        write_config_if_absent(&home.kache_config(), &template)
    }
    .with_context(|| format!("write {}", home.kache_config().display()))?;
    if fs::read_to_string(home.kache_config()).ok().as_deref() != Some(template.as_str()) {
        eprintln!(
            "ferric: {} differs from ferric's template, so Kache builds will be refused; \
             run `ferric setup --rewrite-kache-config` to restore it",
            home.kache_config().display()
        );
    }
    Ok(())
}

fn create_private_dir_all(path: &Path) -> std::io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
}

fn create_private_root(path: &Path) -> std::io::Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    if path.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            "ferric home exists and is not a directory",
        ));
    }
    // Not recursive: setup writes only under FERRIC_HOME, so it never
    // creates the home's parent directories.
    match fs::DirBuilder::new().mode(0o700).create(path) {
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "its parent directory does not exist; create it first",
        )),
        result => result,
    }
}

fn atomic_symlink(target: &Path, destination: &Path) -> std::io::Result<()> {
    let parent = destination.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "symlink has no parent")
    })?;
    let temporary = loop {
        let id = TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let candidate = parent.join(format!(".link.{}.{}.tmp", std::process::id(), id));
        match symlink(target, &candidate) {
            Ok(()) => break candidate,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };
    if let Err(error) = fs::rename(&temporary, destination) {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(())
}

fn write_config_if_absent(path: &Path, contents: &str) -> std::io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(_) => return Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "config path has no parent",
        )
    })?;
    let (mut file, temporary) = create_config_temp(parent)?;
    let result = (|| {
        file.write_all(contents.as_bytes())?;
        file.flush()?;
        fs::rename(&temporary, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

fn create_config_temp(parent: &Path) -> std::io::Result<(std::fs::File, std::path::PathBuf)> {
    loop {
        let id = TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let path = parent.join(format!(".config.toml.{}.{}.tmp", std::process::id(), id));
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => return Ok((file, path)),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    }
}

/// Records `--kache-bin` as `[kache] bin` in ferric's own config (under
/// `FERRIC_HOME`), so the shim, `RUSTC_WRAPPER`, `ferric kache` and doctor all
/// use the same Kache. Other settings in the file are kept.
fn save_kache_bin(home: &Home, bin: &Path) -> anyhow::Result<()> {
    let path = home.config_path();
    let mut table = match fs::read_to_string(&path) {
        Ok(text) => text
            .parse::<toml::Table>()
            .with_context(|| format!("parse {}", path.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => toml::Table::new(),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    let bin = bin
        .to_str()
        .with_context(|| format!("{} is not UTF-8", bin.display()))?;
    let kache = table
        .entry("kache")
        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
    let toml::Value::Table(kache) = kache else {
        anyhow::bail!("{}: `kache` is not a table", path.display());
    };
    kache.insert("bin".to_owned(), toml::Value::String(bin.to_owned()));
    replace_file(&path, &toml::to_string(&table)?)
        .with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

/// Points `destination` at `executable`, unless it already resolves to it:
/// when ferric itself is installed at that path, replacing it with a link
/// would make a link to itself.
fn link_to(executable: &Path, destination: &Path) -> std::io::Result<()> {
    if fs::canonicalize(destination).is_ok_and(|resolved| resolved == executable) {
        return Ok(());
    }
    atomic_symlink(executable, destination)
}

/// Writes `contents` to a fresh temp file beside `path` (exclusive create,
/// mode 0600, unique per process and call), syncs it, then renames it over.
/// Concurrent rewrites each use their own file, so `path` is always some
/// complete version, never empty or partial.
fn replace_file(path: &Path, contents: &str) -> std::io::Result<()> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "path has no parent")
    })?;
    let (mut file, tmp) = create_config_temp(parent)?;
    let result = file
        .write_all(contents.as_bytes())
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&tmp, path));
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}
