//! Compiles a board devicetree from the catalog.
//!
//! The board source, the snippets and the caller's overlays become one
//! devicetree: DTS sources are compiled together, prebuilt `.dtbo` blobs
//! are applied afterwards, and the command-line fixups run last.

use std::fs;
use std::path::{Path, PathBuf};

use machina_dt::DeviceTree;
use machina_dt::DtError;
use machina_dt::DtsInput;

use crate::error::PlatformError;
use crate::fixup::{apply, CliFixups};
use crate::root::{HwRoot, ResolvedTarget};
use crate::validate::validate_memory;

/// An overlay file split by how it joins the board tree.
#[derive(Default)]
struct Overlays {
    /// DTS sources compiled together with the board source.
    sources: Vec<PathBuf>,
    /// Compiled blobs applied after compilation.
    blobs: Vec<PathBuf>,
}

impl Overlays {
    fn add(&mut self, path: PathBuf) -> Result<(), PlatformError> {
        if !path.is_file() {
            return Err(PlatformError::OverlayMissing { path });
        }
        match path.extension().and_then(|e| e.to_str()) {
            Some("dts" | "dtsi" | "overlay") => self.sources.push(path),
            Some("dtbo") => self.blobs.push(path),
            _ => return Err(PlatformError::OverlayKind { path }),
        }
        Ok(())
    }
}

fn dt_compile_err(what: &Path, source: DtError) -> PlatformError {
    PlatformError::DtCompile {
        path: what.to_path_buf(),
        source,
    }
}

/// Path of the DTS source of a resolved board target.
fn board_source(target: &ResolvedTarget) -> Result<PathBuf, PlatformError> {
    let name = &target.board.file.board.name;
    let file = match &target.variant {
        Some(variant) => format!("{name}_{variant}.dts"),
        None => format!("{name}.dts"),
    };
    let path = target.board.dir.join(file);
    if path.is_file() {
        Ok(path)
    } else {
        Err(PlatformError::BoardSourceMissing {
            board: name.clone(),
            path,
        })
    }
}

/// Builds the devicetree of `target`.
///
/// `snippets` are catalog snippet names applied in the given order;
/// `extra_overlays` are caller files (the `-dt-overlay` option) applied
/// after them. A `.dts`, `.dtsi` or `.overlay` file is compiled together
/// with the board source and a `.dtbo` file is applied to the compiled
/// tree, both in list order. The command-line `fixups` run last, and the
/// finished tree is checked for memory that overlaps a device window.
///
/// # Errors
///
/// Returns an error naming the board source, snippet or overlay file at
/// fault when it is missing, has an unsupported extension or fails to
/// compile or apply, any error of the fixups, and the overlap error of
/// [`validate_memory`](crate::validate_memory).
pub fn build_devicetree(
    root: &HwRoot,
    target: &ResolvedTarget,
    snippets: &[&str],
    extra_overlays: &[PathBuf],
    fixups: &CliFixups,
) -> Result<DeviceTree, PlatformError> {
    let board = board_source(target)?;
    let mut overlays = Overlays::default();
    for name in snippets {
        let snippet = root.snippet(name)?;
        let files = snippet.file.append.iter().flat_map(|a| &a.overlays);
        for file in files {
            overlays.add(snippet.dir.join(file))?;
        }
    }
    for path in extra_overlays {
        overlays.add(path.clone())?;
    }

    // Every root contributes `dts/` and `dts/include/`, first root first.
    let mut include_dirs: Vec<PathBuf> = Vec::new();
    for dir in root.dirs()? {
        include_dirs.push(dir.join("dts"));
        include_dirs.push(dir.join("dts").join("include"));
    }
    let include_dirs: Vec<&Path> =
        include_dirs.iter().map(PathBuf::as_path).collect();
    let fragments: Vec<&Path> =
        overlays.sources.iter().map(PathBuf::as_path).collect();
    let input = DtsInput {
        file: &board,
        fragments: &fragments,
        include_dirs: &include_dirs,
        defines: &[],
    };
    let mut dtb =
        machina_dt::compile(&input).map_err(|e| dt_compile_err(&board, e))?;

    for path in &overlays.blobs {
        let blob = fs::read(path).map_err(|source| PlatformError::Io {
            path: path.clone(),
            source,
        })?;
        dtb = machina_dt::apply_overlays(&dtb, &[blob.as_slice()])
            .map_err(|e| dt_compile_err(path, e))?;
    }

    let mut tree =
        DeviceTree::from_dtb(&dtb).map_err(|e| dt_compile_err(&board, e))?;
    apply(&mut tree, &target.board.file, fixups)?;
    validate_memory(&tree)?;
    Ok(tree)
}
