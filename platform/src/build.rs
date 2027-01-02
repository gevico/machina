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
use crate::model::{Board, BoardFile};
use crate::root::{HwRoot, ResolvedTarget};
use crate::validate::validate_memory;

/// An overlay file split by how it joins the board tree.
#[derive(Default)]
struct Overlays {
    /// DTS fragment sources compiled together with the board source.
    sources: Vec<PathBuf>,
    /// Plugin DTS sources (`/plugin/;`) and compiled `.dtbo` blobs applied
    /// in order after base compilation.
    post_overlays: Vec<PostOverlay>,
}

enum PostOverlay {
    /// DTS overlay containing `/plugin/;`, compiled standalone to a `.dtbo`.
    PluginSource(PathBuf),
    /// Prebuilt `.dtbo` blob.
    Blob(PathBuf),
}

impl Overlays {
    fn add(&mut self, path: PathBuf) -> Result<(), PlatformError> {
        if !path.is_file() {
            return Err(PlatformError::OverlayMissing { path });
        }
        match path.extension().and_then(|e| e.to_str()) {
            Some("dts" | "dtsi" | "overlay") => {
                if is_plugin_dts(&path)? {
                    self.post_overlays.push(PostOverlay::PluginSource(path));
                } else {
                    self.sources.push(path);
                }
            }
            Some("dtbo") => self.post_overlays.push(PostOverlay::Blob(path)),
            _ => return Err(PlatformError::OverlayKind { path }),
        }
        Ok(())
    }

    fn first_source(&self) -> Option<&PathBuf> {
        if let Some(src) = self.sources.first() {
            return Some(src);
        }
        self.post_overlays.iter().find_map(|item| match item {
            PostOverlay::PluginSource(p) => Some(p),
            PostOverlay::Blob(_) => None,
        })
    }

    fn apply_post(
        &self,
        mut dtb: Vec<u8>,
        include_dirs: &[&Path],
    ) -> Result<Vec<u8>, PlatformError> {
        for item in &self.post_overlays {
            match item {
                PostOverlay::PluginSource(path) => {
                    let input = DtsInput {
                        file: path,
                        fragments: &[],
                        include_dirs,
                        defines: &[],
                    };
                    let blob = machina_dt::compile(&input)
                        .map_err(|e| dt_compile_err(path, e))?;
                    dtb = machina_dt::apply_overlays(&dtb, &[blob.as_slice()])
                        .map_err(|e| dt_compile_err(path, e))?;
                }
                PostOverlay::Blob(path) => {
                    let blob =
                        fs::read(path).map_err(|source| PlatformError::Io {
                            path: path.clone(),
                            source,
                        })?;
                    dtb = machina_dt::apply_overlays(&dtb, &[blob.as_slice()])
                        .map_err(|e| dt_compile_err(path, e))?;
                }
            }
        }
        Ok(dtb)
    }
}

/// Returns whether a DTS source declares `/plugin/;` outside comments.
fn is_plugin_dts(path: &Path) -> Result<bool, PlatformError> {
    let text =
        fs::read_to_string(path).map_err(|source| PlatformError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    let bytes = text.as_bytes();
    let mut i = 0usize;
    let mut cleaned = String::with_capacity(text.len());
    while i < bytes.len() {
        if i + 1 < bytes.len() && bytes[i] == b'/' && bytes[i + 1] == b'/' {
            i += 2;
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
        } else if i + 1 < bytes.len()
            && bytes[i] == b'/'
            && bytes[i + 1] == b'*'
        {
            i += 2;
            while i + 1 < bytes.len()
                && !(bytes[i] == b'*' && bytes[i + 1] == b'/')
            {
                i += 1;
            }
            i = (i + 2).min(bytes.len());
        } else {
            cleaned.push(bytes[i] as char);
            i += 1;
        }
    }
    Ok(cleaned.contains("/plugin/;"))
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

    // Board directory + board-local `socs/`/`include/`/`dts/` (if present),
    // followed by every catalog root's `socs/`, `include/`, `dts/`, and
    // `dts/include/` in search order.
    let mut include_dirs: Vec<PathBuf> = Vec::new();
    include_dirs.push(target.board.dir.clone());
    for sub in ["socs", "include", "dts"] {
        let dir = target.board.dir.join(sub);
        if dir.is_dir() {
            include_dirs.push(dir.clone());
            if sub == "dts" {
                let inc = dir.join("include");
                if inc.is_dir() {
                    include_dirs.push(inc);
                }
            }
        }
    }
    for dir in root.dirs()? {
        for candidate in [
            dir.join("socs"),
            dir.join("include"),
            dir.join("dts"),
            dir.join("dts").join("include"),
        ] {
            if candidate.is_dir() {
                include_dirs.push(candidate);
            }
        }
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
    let dtb =
        machina_dt::compile(&input).map_err(|e| dt_compile_err(&board, e))?;
    let dtb = overlays.apply_post(dtb, &include_dirs)?;

    let mut tree =
        DeviceTree::from_dtb(&dtb).map_err(|e| dt_compile_err(&board, e))?;
    apply(&mut tree, &target.board.file, fixups)?;
    validate_memory(&tree)?;
    Ok(tree)
}

/// Synthetic board metadata used when building directly from a standalone
/// `.dts` or `.dtb` file outside the board catalog.
fn standalone_board_file(path: &Path) -> BoardFile {
    let name = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("custom")
        .to_string();
    BoardFile {
        board: Board {
            name,
            full_name: String::new(),
            vendor: String::new(),
            socs: Vec::new(),
        },
        machina: None,
    }
}

/// Discovers project overlays inside `project_dir`:
/// 1. `project.overlay` (applied first when present).
/// 2. Target-specific overlay under `overlays/` (or `boards/`) from most
///    specific to least specific (`<board>_<soc>_<variant>.overlay`,
///    `<board>_<soc>.overlay`, `<board>.overlay`).
///
/// Explicit `--overlay` / `-dt-overlay` arguments supplied on the command
/// line are always appended after these auto-discovered overlays.
#[must_use]
pub fn discover_project_overlays(
    project_dir: &Path,
    board: &str,
    soc: Option<&str>,
    variant: Option<&str>,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let project = project_dir.join("project.overlay");
    if project.is_file() {
        out.push(project);
    }
    for subdir in ["overlays", "boards"] {
        let dir = project_dir.join(subdir);
        let candidates: Vec<PathBuf> = [
            soc.zip(variant)
                .map(|(s, v)| dir.join(format!("{board}_{s}_{v}.overlay"))),
            soc.map(|s| dir.join(format!("{board}_{s}.overlay"))),
            Some(dir.join(format!("{board}.overlay"))),
        ]
        .into_iter()
        .flatten()
        .collect();
        if let Some(found) = candidates.into_iter().find(|p| p.is_file()) {
            out.push(found);
            return out;
        }
    }
    if out.is_empty() {
        let legacy = project_dir.join("app.overlay");
        if legacy.is_file() {
            out.push(legacy);
        }
    }
    out
}

/// Builds a devicetree directly from an arbitrary `.dts` file.
///
/// The file's parent directory plus every root's `dts/` and `dts/include/`
/// directories (when `root` is supplied) are added to the preprocessor
/// include path, so standalone boards can `#include` built-in SoC `.dtsi`
/// headers or stay completely self-contained.
///
/// # Errors
///
/// Returns an error when the DTS file, a snippet or an overlay is missing
/// or fails to compile/apply, or when CLI fixups or memory validation fail.
pub fn build_devicetree_from_dts(
    dts_path: &Path,
    root: Option<&HwRoot>,
    snippets: &[&str],
    extra_overlays: &[PathBuf],
    fixups: &CliFixups,
) -> Result<DeviceTree, PlatformError> {
    if !dts_path.is_file() {
        return Err(PlatformError::BoardSourceMissing {
            board: dts_path.display().to_string(),
            path: dts_path.to_path_buf(),
        });
    }
    let mut overlays = Overlays::default();
    if let Some(root) = root {
        for name in snippets {
            let snippet = root.snippet(name)?;
            let files = snippet.file.append.iter().flat_map(|a| &a.overlays);
            for file in files {
                overlays.add(snippet.dir.join(file))?;
            }
        }
    } else if let Some(name) = snippets.first() {
        return Err(PlatformError::SnippetUnsupported {
            name: (*name).to_string(),
            reason: "no board catalog root was supplied to resolve snippets",
        });
    }
    for path in extra_overlays {
        overlays.add(path.clone())?;
    }

    let mut include_dirs: Vec<PathBuf> = Vec::new();
    let base_dir = match dts_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    include_dirs.push(base_dir.clone());
    for sub in ["socs", "include", "dts"] {
        let dir = base_dir.join(sub);
        if dir.is_dir() {
            include_dirs.push(dir.clone());
            if sub == "dts" {
                let inc = dir.join("include");
                if inc.is_dir() {
                    include_dirs.push(inc);
                }
            }
        }
    }
    if let Some(root) = root {
        for dir in root.dirs()? {
            for candidate in [
                dir.join("socs"),
                dir.join("include"),
                dir.join("dts"),
                dir.join("dts").join("include"),
            ] {
                if candidate.is_dir() {
                    include_dirs.push(candidate);
                }
            }
        }
    }
    let include_dirs: Vec<&Path> =
        include_dirs.iter().map(PathBuf::as_path).collect();
    let fragments: Vec<&Path> =
        overlays.sources.iter().map(PathBuf::as_path).collect();
    let input = DtsInput {
        file: dts_path,
        fragments: &fragments,
        include_dirs: &include_dirs,
        defines: &[],
    };
    let dtb =
        machina_dt::compile(&input).map_err(|e| dt_compile_err(dts_path, e))?;
    let dtb = overlays.apply_post(dtb, &include_dirs)?;

    let mut tree =
        DeviceTree::from_dtb(&dtb).map_err(|e| dt_compile_err(dts_path, e))?;
    let board_file = standalone_board_file(dts_path);
    apply(&mut tree, &board_file, fixups)?;
    validate_memory(&tree)?;
    Ok(tree)
}

/// Builds a devicetree directly from a prebuilt `.dtb` file.
///
/// Only `.dtbo` overlays may be applied to a `.dtb` input; `-snippet`
/// selections are rejected because snippets may carry DTS source fragments.
///
/// # Errors
///
/// Returns [`PlatformError::SnippetUnsupported`] if any snippet is supplied,
/// [`PlatformError::DtbSourceOverlay`] if a DTS source overlay is supplied,
/// or any I/O, DTB parsing, fixup or memory validation error.
pub fn build_devicetree_from_dtb(
    dtb_path: &Path,
    snippets: &[&str],
    extra_overlays: &[PathBuf],
    fixups: &CliFixups,
) -> Result<DeviceTree, PlatformError> {
    if let Some(name) = snippets.first() {
        return Err(PlatformError::SnippetUnsupported {
            name: (*name).to_string(),
            reason: "snippets cannot be applied to a prebuilt .dtb input",
        });
    }
    let dtb = fs::read(dtb_path).map_err(|source| PlatformError::Io {
        path: dtb_path.to_path_buf(),
        source,
    })?;
    let mut overlays = Overlays::default();
    for path in extra_overlays {
        overlays.add(path.clone())?;
    }
    if let Some(src) = overlays.first_source() {
        return Err(PlatformError::DtbSourceOverlay { path: src.clone() });
    }
    let dtb = overlays.apply_post(dtb, &[])?;

    let mut tree =
        DeviceTree::from_dtb(&dtb).map_err(|e| dt_compile_err(dtb_path, e))?;
    let board_file = standalone_board_file(dtb_path);
    apply(&mut tree, &board_file, fixups)?;
    validate_memory(&tree)?;
    Ok(tree)
}
