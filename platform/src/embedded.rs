//! The board catalog shipped inside the binary.
//!
//! The devicetree compiler and the C preprocessor need real paths for
//! `#include`, so the embedded tree is written to a per-user cache
//! directory named after a hash of its contents.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use include_dir::{include_dir, Dir, DirEntry};
use sha2::{Digest, Sha256};

use crate::error::PlatformError;

static BOARDS: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/boards");
static SOC: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/soc");
static DTS: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/dts");
static SNIPPETS: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/snippets");

/// Top-level catalog directories paired with their embedded trees.
fn trees() -> [(&'static str, &'static Dir<'static>); 4] {
    [
        ("boards", &BOARDS),
        ("soc", &SOC),
        ("dts", &DTS),
        ("snippets", &SNIPPETS),
    ]
}

/// Every embedded file as `(path relative to the root, contents)`,
/// sorted by path.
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

/// Hex digest naming the cache directory of the embedded tree.
fn content_hash(files: &[(PathBuf, &[u8])]) -> String {
    let mut hasher = Sha256::new();
    for (path, data) in files {
        let name = path.to_string_lossy();
        hasher.update((name.len() as u64).to_le_bytes());
        hasher.update(name.as_bytes());
        hasher.update((data.len() as u64).to_le_bytes());
        hasher.update(data);
    }
    let digest = hasher.finalize();
    digest[..8].iter().map(|b| format!("{b:02x}")).collect()
}

/// True when every embedded file exists under `dir` with its size.
fn is_complete(dir: &Path, files: &[(PathBuf, &[u8])]) -> bool {
    files.iter().all(|(path, data)| {
        fs::metadata(dir.join(path))
            .is_ok_and(|m| m.is_file() && m.len() == data.len() as u64)
    })
}

fn io_err(path: &Path) -> impl FnOnce(io::Error) -> PlatformError + '_ {
    move |source| PlatformError::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn write_tree(
    dir: &Path,
    files: &[(PathBuf, &[u8])],
) -> Result<(), PlatformError> {
    for (path, data) in files {
        let dest = dir.join(path);
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent).map_err(io_err(parent))?;
        }
        fs::write(&dest, data).map_err(io_err(&dest))?;
    }
    Ok(())
}

/// Writes the embedded catalog to `<cache>/machina/hw-<hash>/` and
/// returns that directory.
///
/// An existing complete directory is reused untouched. Otherwise the
/// tree is written to a temporary directory beside the target and
/// renamed into place, so concurrent processes never see a partial
/// tree. A process whose rename loses the race to another one drops its
/// own copy and uses the directory that won.
///
/// # Errors
///
/// Returns an error when there is no user cache directory or writing
/// the tree fails.
pub fn materialise_embedded() -> Result<PathBuf, PlatformError> {
    let cache = dirs::cache_dir().ok_or(PlatformError::NoCacheDir)?;
    materialise_in(&cache.join("machina"))
}

/// [`materialise_embedded`] below an explicit `base` directory.
fn materialise_in(base: &Path) -> Result<PathBuf, PlatformError> {
    let files = files();
    let target = base.join(format!("hw-{}", content_hash(&files)));
    if is_complete(&target, &files) {
        return Ok(target);
    }
    fs::create_dir_all(base).map_err(io_err(base))?;
    let tmp = tempfile::Builder::new()
        .prefix(".hw-tmp-")
        .tempdir_in(base)
        .map_err(io_err(base))?;
    write_tree(tmp.path(), &files)?;
    if is_complete(&target, &files) {
        return Ok(target);
    }
    if target.exists() {
        // A directory that is not complete would block the rename.
        let _ = fs::remove_dir_all(&target);
    }
    match fs::rename(tmp.path(), &target) {
        Ok(()) => {
            // The temporary path is gone; do not remove it on drop.
            let _ = tmp.keep();
            Ok(target)
        }
        // Another process renamed its tree first; use that one.
        Err(_) if is_complete(&target, &files) => Ok(target),
        Err(source) => Err(PlatformError::Io {
            path: target,
            source,
        }),
    }
}
