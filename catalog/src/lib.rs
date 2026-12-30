//! Built-in board, SoC, devicetree binding, snippet, and firmware catalog
//! shipped inside the Machina binary.
//!
//! The on-disk layout of `catalog/` matches `$PREFIX/share/machina/` 1:1:
//! - `boards/<vendor>/<board>/` (`board.yml`, `<board>.dts`)
//! - `socs/<vendor>/<soc>/` (`soc.yml`, `<soc>.dtsi`)
//! - `include/dt-bindings/...`
//! - `snippets/<name>/` (`snippet.yml`, `<name>.overlay`)
//! - `firmware/<name>.bin`

#![forbid(unsafe_code)]

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use include_dir::{include_dir, Dir, DirEntry};
use sha2::{Digest, Sha256};

static BOARDS: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/boards");
static SOCS: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/socs");
static INCLUDE: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/include");
static SNIPPETS: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/snippets");
static FIRMWARE: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/firmware");

/// Crate version string paired with the catalog content hash in `VERSION`.
pub const PACKAGE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Top-level catalog directories paired with their embedded trees.
fn trees() -> [(&'static str, &'static Dir<'static>); 5] {
    [
        ("boards", &BOARDS),
        ("socs", &SOCS),
        ("include", &INCLUDE),
        ("snippets", &SNIPPETS),
        ("firmware", &FIRMWARE),
    ]
}

/// Every embedded file as `(path relative to the root, contents)`, sorted by
/// path.
fn files() -> Vec<(PathBuf, &'static [u8])> {
    fn walk(
        prefix: &Path,
        dir: &'static Dir<'static>,
        out: &mut Vec<(PathBuf, &'static [u8])>,
    ) {
        for entry in dir.entries() {
            match entry {
                DirEntry::Dir(sub) => walk(prefix, sub, out),
                DirEntry::File(file) => {
                    out.push((prefix.join(file.path()), file.contents()));
                }
            }
        }
    }
    let mut out = Vec::new();
    for (name, tree) in trees() {
        walk(Path::new(name), tree, &mut out);
    }
    out.sort();
    out
}

/// Hex digest naming the cache directory and VERSION stamp of the embedded
/// catalog tree.
#[must_use]
pub fn catalog_hash() -> &'static str {
    static HASH: OnceLock<String> = OnceLock::new();
    HASH.get_or_init(|| {
        let mut hasher = Sha256::new();
        for (path, data) in files() {
            let name = path.to_string_lossy();
            hasher.update((name.len() as u64).to_le_bytes());
            hasher.update(name.as_bytes());
            hasher.update((data.len() as u64).to_le_bytes());
            hasher.update(data);
        }
        let digest = hasher.finalize();
        digest[..8].iter().map(|b| format!("{b:02x}")).collect()
    })
}

/// Canonical `VERSION` file line written alongside installed catalogs:
/// `"<crate version> <catalog hash>"`.
#[must_use]
pub fn version_stamp() -> String {
    format!("{PACKAGE_VERSION} {}", catalog_hash())
}

/// Returns the embedded firmware blob named `name` (e.g.
/// `"rustsbi-riscv64-machina-fw_dynamic.bin"`), if bundled.
#[must_use]
pub fn embedded_firmware(name: &str) -> Option<&'static [u8]> {
    FIRMWARE.get_file(name).map(|f| f.contents())
}

/// True when `VERSION` and every embedded file exist under `dir` with exact
/// matching contents.
fn is_complete(dir: &Path, entries: &[(PathBuf, &[u8])]) -> bool {
    let expected_stamp = format!("{}\n", version_stamp());
    if fs::read_to_string(dir.join("VERSION")).ok().as_deref()
        != Some(expected_stamp.as_str())
    {
        return false;
    }
    entries.iter().all(|(path, data)| {
        fs::read(dir.join(path)).is_ok_and(|bytes| bytes.as_slice() == *data)
    })
}

fn write_tree(
    dir: &Path,
    entries: &[(PathBuf, &[u8])],
) -> Result<(), (PathBuf, io::Error)> {
    for (path, data) in entries {
        let dest = dir.join(path);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| (parent.to_path_buf(), e))?;
        }
        fs::write(&dest, data).map_err(|e| (dest, e))?;
    }
    let version_path = dir.join("VERSION");
    fs::write(&version_path, format!("{}\n", version_stamp()))
        .map_err(|e| (version_path, e))?;
    Ok(())
}

/// Error returned when materialising the embedded catalog to disk.
#[derive(Debug)]
pub enum MaterialiseError {
    /// User cache directory is unavailable on this host.
    NoCacheDir,
    /// Filesystem I/O failure at `path`.
    Io { path: PathBuf, source: io::Error },
}

/// Writes the embedded catalog to `<cache>/machina/catalog-<hash>/` and
/// returns that directory.
///
/// # Errors
///
/// Returns [`MaterialiseError::NoCacheDir`] if no user cache directory is
/// available, or [`MaterialiseError::Io`] if writing fails.
pub fn materialise_embedded() -> Result<PathBuf, MaterialiseError> {
    let cache = dirs::cache_dir().ok_or(MaterialiseError::NoCacheDir)?;
    materialise_in(&cache.join("machina"))
}

/// Writes the embedded catalog below an explicit `base` directory.
///
/// # Errors
///
/// Returns [`MaterialiseError::Io`] on filesystem failure.
pub fn materialise_in(base: &Path) -> Result<PathBuf, MaterialiseError> {
    let entries = files();
    let target = base.join(format!("catalog-{}", catalog_hash()));
    if is_complete(&target, &entries) {
        return Ok(target);
    }
    fs::create_dir_all(base).map_err(|source| MaterialiseError::Io {
        path: base.to_path_buf(),
        source,
    })?;
    let tmp = tempfile::Builder::new()
        .prefix(".catalog-tmp-")
        .tempdir_in(base)
        .map_err(|source| MaterialiseError::Io {
            path: base.to_path_buf(),
            source,
        })?;
    write_tree(tmp.path(), &entries)
        .map_err(|(path, source)| MaterialiseError::Io { path, source })?;
    if is_complete(&target, &entries) {
        return Ok(target);
    }
    match fs::rename(tmp.path(), &target) {
        Ok(()) => {
            let _ = tmp.keep();
            Ok(target)
        }
        Err(_) if is_complete(&target, &entries) => Ok(target),
        Err(_) => {
            // Move an incomplete/corrupt directory aside atomically rather
            // than deleting a live directory that another process might win.
            if let Ok(stale) = tempfile::Builder::new()
                .prefix(".catalog-stale-")
                .tempdir_in(base)
            {
                let stale_path = stale.keep();
                let _ = fs::remove_dir(&stale_path);
                let _ = fs::rename(&target, &stale_path);
                let _ = fs::remove_dir_all(&stale_path);
            }
            match fs::rename(tmp.path(), &target) {
                Ok(()) => {
                    let _ = tmp.keep();
                    Ok(target)
                }
                Err(_) if is_complete(&target, &entries) => Ok(target),
                Err(source) => Err(MaterialiseError::Io {
                    path: target,
                    source,
                }),
            }
        }
    }
}
