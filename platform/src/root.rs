use std::collections::HashMap;
use std::env;
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use serde::de::DeserializeOwned;

use crate::embedded::materialise_embedded;
use crate::error::PlatformError;
use crate::model::{Board, BoardFile, SnippetFile, SocFile, SocRef};

/// Where a catalog's files come from.
#[derive(Debug, Clone)]
enum Source {
    /// A directory on disk.
    Dir(PathBuf),
    /// The tree embedded in the binary, written to the cache directory
    /// the first time a path is needed.
    Embedded(Arc<OnceLock<PathBuf>>),
}

/// Environment variable holding extra catalog roots, separated like the
/// entries of `PATH`.
pub const BOARD_ROOT_ENV: &str = "MACHINA_BOARD_ROOT";

/// A catalog search list. Each root holds `boards/`, `soc/`, `snippets/`
/// and `dts/`, and is either a directory or the tree embedded in the
/// binary.
///
/// The root the catalog was created with comes first and extra roots
/// follow in the order they were added. Lookups take the first match;
/// listings merge every root and reject a name defined in two roots.
#[derive(Debug, Clone)]
pub struct HwRoot {
    sources: Vec<Source>,
}

/// A loaded `board.yml` together with its location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardEntry {
    /// Directory holding `board.yml`.
    pub dir: PathBuf,
    pub file: BoardFile,
}

/// A loaded `soc.yml` together with its location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SocEntry {
    /// Directory holding `soc.yml`.
    pub dir: PathBuf,
    pub file: SocFile,
}

/// A loaded `snippet.yml` together with its location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnippetEntry {
    /// Directory holding `snippet.yml`.
    pub dir: PathBuf,
    pub file: SnippetFile,
}

/// A board target string resolved against the catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTarget {
    pub board: BoardEntry,
    /// Selected SoC name (first listed SoC when the target omits it).
    pub soc: String,
    /// Selected variant name, if the target names one.
    pub variant: Option<String>,
}

impl HwRoot {
    /// Open a catalog rooted at `root`.
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, PlatformError> {
        Ok(Self {
            sources: vec![dir_source(root.into())?],
        })
    }

    /// The catalog embedded in the binary.
    ///
    /// Nothing is written to disk until a directory is first needed.
    pub fn embedded() -> Self {
        Self {
            sources: vec![Source::Embedded(Arc::new(OnceLock::new()))],
        }
    }

    /// Append the directory `root` to the search list.
    ///
    /// Duplicate canonical directory paths are ignored so passing the same
    /// directory twice (for example via `MACHINA_BOARD_ROOT` and
    /// `--board-root`, or `-M <dir> --board-root <dir>`) does not produce
    /// spurious duplicate-board errors.
    ///
    /// # Errors
    ///
    /// Returns an error when `root` is not a directory.
    pub fn add_root(
        &mut self,
        root: impl Into<PathBuf>,
    ) -> Result<(), PlatformError> {
        let src = dir_source(root.into())?;
        let new_canon = match &src {
            Source::Dir(p) => fs::canonicalize(p).unwrap_or_else(|_| p.clone()),
            Source::Embedded(_) => unreachable!(),
        };
        let already_present =
            self.sources.iter().any(|existing| match existing {
                Source::Dir(p) => {
                    fs::canonicalize(p).unwrap_or_else(|_| p.clone())
                        == new_canon
                }
                Source::Embedded(cell) => cell.get().is_some_and(|p| {
                    fs::canonicalize(p).unwrap_or_else(|_| p.clone())
                        == new_canon
                }),
            });
        if !already_present {
            self.sources.push(src);
        }
        Ok(())
    }

    /// Append every entry of `list`, a path list separated the way the
    /// host separates `PATH` entries. Empty entries are skipped.
    ///
    /// # Errors
    ///
    /// Returns an error naming the first entry that is not a directory.
    pub fn add_roots_from_list(
        &mut self,
        list: &OsStr,
    ) -> Result<(), PlatformError> {
        for root in env::split_paths(list) {
            if !root.as_os_str().is_empty() {
                self.add_root(root)?;
            }
        }
        Ok(())
    }

    /// Append the roots listed in `MACHINA_BOARD_ROOT`, if it is set.
    ///
    /// # Errors
    ///
    /// Returns an error naming the first entry that is not a directory.
    pub fn add_roots_from_env(&mut self) -> Result<(), PlatformError> {
        match env::var_os(BOARD_ROOT_ENV) {
            Some(list) => self.add_roots_from_list(&list),
            None => Ok(()),
        }
    }

    /// Directory of the first root, the one the catalog was created
    /// with.
    ///
    /// For the embedded catalog this writes the tree to the cache
    /// directory on first use and returns that directory.
    ///
    /// # Errors
    ///
    /// Returns an error when the embedded tree cannot be written.
    pub fn dir(&self) -> Result<&Path, PlatformError> {
        source_dir(&self.sources[0])
    }

    /// Directories of every root in search order.
    ///
    /// # Errors
    ///
    /// Returns an error when the embedded tree cannot be written.
    pub fn dirs(&self) -> Result<Vec<&Path>, PlatformError> {
        self.sources.iter().map(source_dir).collect()
    }

    /// List every `boards/<vendor>/<board>/board.yml` of every root,
    /// sorted by path within each root.
    ///
    /// # Errors
    ///
    /// Returns an error when a board name is defined in two roots.
    pub fn list_boards(&self) -> Result<Vec<BoardEntry>, PlatformError> {
        self.merged(
            "board",
            boards_in,
            |b| vec![b.file.board.name.clone()],
            |b| &b.dir,
        )
    }

    /// List every `soc/<vendor>/<soc>/soc.yml` of every root, sorted by
    /// path within each root.
    ///
    /// # Errors
    ///
    /// Returns an error when a SoC name is defined in two roots.
    pub fn list_socs(&self) -> Result<Vec<SocEntry>, PlatformError> {
        self.merged(
            "soc",
            socs_in,
            |s| {
                let families = s.file.family.iter();
                let socs = families.flat_map(|f| &f.series);
                socs.flat_map(|s| &s.socs).map(|s| s.name.clone()).collect()
            },
            |s| &s.dir,
        )
    }

    /// List every `snippets/<name>/snippet.yml` of every root, sorted by
    /// path within each root.
    ///
    /// # Errors
    ///
    /// Returns an error when a snippet name is defined in two roots.
    pub fn list_snippets(&self) -> Result<Vec<SnippetEntry>, PlatformError> {
        self.merged(
            "snippet",
            snippets_in,
            |s| vec![s.file.name.clone()],
            |s| &s.dir,
        )
    }

    /// Look up a board by its `board.name`; the first root defining it
    /// wins.
    pub fn board(&self, name: &str) -> Result<BoardEntry, PlatformError> {
        for dir in self.dirs()? {
            let found = boards_in(dir)?
                .into_iter()
                .find(|b| b.file.board.name == name);
            if let Some(board) = found {
                return Ok(board);
            }
        }
        Err(PlatformError::UnknownBoard {
            target: name.to_owned(),
            board: name.to_owned(),
        })
    }

    /// Look up a snippet by its `name`; the first root defining it wins.
    pub fn snippet(&self, name: &str) -> Result<SnippetEntry, PlatformError> {
        for dir in self.dirs()? {
            let found =
                snippets_in(dir)?.into_iter().find(|s| s.file.name == name);
            if let Some(snippet) = found {
                return Ok(snippet);
            }
        }
        Err(PlatformError::UnknownSnippet {
            name: name.to_owned(),
        })
    }

    /// Load the entries of every root and concatenate them in root
    /// order, failing when a name from `names` shows up in two roots.
    fn merged<E>(
        &self,
        kind: &'static str,
        load: impl Fn(&Path) -> Result<Vec<E>, PlatformError>,
        names: impl Fn(&E) -> Vec<String>,
        dir_of: impl Fn(&E) -> &Path,
    ) -> Result<Vec<E>, PlatformError> {
        let mut seen: HashMap<String, PathBuf> = HashMap::new();
        let mut out = Vec::new();
        for root in self.dirs()? {
            let entries = load(root)?;
            for entry in &entries {
                for name in names(entry) {
                    if let Some(first) = seen.get(&name) {
                        return Err(PlatformError::DuplicateName {
                            kind,
                            name,
                            first: first.clone(),
                            second: dir_of(entry).to_path_buf(),
                        });
                    }
                    seen.insert(name, dir_of(entry).to_path_buf());
                }
            }
            out.extend(entries);
        }
        Ok(out)
    }

    /// Resolve `<board>[/<soc>[/<variant>]]` against the catalog.
    pub fn resolve_target(
        &self,
        target: &str,
    ) -> Result<ResolvedTarget, PlatformError> {
        let parts: Vec<&str> = target.split('/').collect();
        if parts.len() > 3 {
            return Err(PlatformError::InvalidTarget {
                target: target.to_owned(),
                reason: "expected <board>[/<soc>[/<variant>]]",
            });
        }
        if parts.iter().any(|p| p.is_empty()) {
            return Err(PlatformError::InvalidTarget {
                target: target.to_owned(),
                reason: "empty component",
            });
        }
        let board_name = parts[0];
        let board = self.board(board_name).map_err(|e| match e {
            PlatformError::UnknownBoard { board, .. } => {
                PlatformError::UnknownBoard {
                    target: target.to_owned(),
                    board,
                }
            }
            other => other,
        })?;
        let socs = &board.file.board.socs;
        let soc_ref = match parts.get(1) {
            Some(soc) => {
                socs.iter().find(|s| s.name == *soc).ok_or_else(|| {
                    PlatformError::UnknownSoc {
                        target: target.to_owned(),
                        board: board_name.to_owned(),
                        soc: (*soc).to_owned(),
                    }
                })?
            }
            None => socs.first().ok_or_else(|| PlatformError::NoSoc {
                target: target.to_owned(),
                path: board.dir.join("board.yml"),
            })?,
        };
        let variant = match parts.get(2) {
            Some(variant) => {
                if !soc_ref.variants.iter().any(|v| v.name == *variant) {
                    return Err(PlatformError::UnknownVariant {
                        target: target.to_owned(),
                        board: board_name.to_owned(),
                        soc: soc_ref.name.clone(),
                        variant: (*variant).to_owned(),
                    });
                }
                Some((*variant).to_owned())
            }
            None => None,
        };
        let soc = soc_ref.name.clone();
        Ok(ResolvedTarget {
            board,
            soc,
            variant,
        })
    }
}

/// A directory source for `root`, which must be an existing directory.
fn dir_source(root: PathBuf) -> Result<Source, PlatformError> {
    let meta = fs::metadata(&root).map_err(|source| PlatformError::Io {
        path: root.clone(),
        source,
    })?;
    if !meta.is_dir() {
        return Err(PlatformError::Io {
            path: root,
            source: std::io::Error::new(
                std::io::ErrorKind::NotADirectory,
                "not a directory",
            ),
        });
    }
    Ok(Source::Dir(root))
}

/// Directory of `source`, writing the embedded tree to the cache
/// directory on first use.
fn source_dir(source: &Source) -> Result<&Path, PlatformError> {
    match source {
        Source::Dir(dir) => Ok(dir),
        Source::Embedded(cell) => {
            if let Some(dir) = cell.get() {
                return Ok(dir);
            }
            let dir = materialise_embedded()?;
            Ok(cell.get_or_init(|| dir))
        }
    }
}

/// Reserved catalog subdirectory names skipped when auto-discovering
/// standalone DTS project folders under a `--board-root` directory.
const CATALOG_DIRS: &[&str] = &["boards", "soc", "dts", "snippets"];

fn synthetic_dts_board(name: String, dir: PathBuf) -> BoardEntry {
    let soc = SocRef {
        name: name.clone(),
        variants: Vec::new(),
    };
    let full_name = format!(
        "DTS project ({})",
        dir.join(format!("{name}.dts")).display()
    );
    BoardEntry {
        dir,
        file: BoardFile {
            board: Board {
                name,
                full_name,
                vendor: String::from("local"),
                socs: vec![soc],
            },
            machina: None,
        },
    }
}

fn boards_in(root: &Path) -> Result<Vec<BoardEntry>, PlatformError> {
    let mut out = load_all(root, "boards", "board.yml", 2, |dir, file| {
        BoardEntry { dir, file }
    })?;

    // Track names already found within this root so intra-root collisions
    // (such as `foo.dts` and `foo/foo.dts`) fail immediately instead of
    // silently shadowing one entry.
    let mut seen: HashMap<String, PathBuf> = HashMap::new();
    for entry in &out {
        let name = entry.file.board.name.clone();
        if let Some(first) = seen.insert(name.clone(), entry.dir.clone()) {
            return Err(PlatformError::DuplicateName {
                kind: "board",
                name,
                first,
                second: entry.dir.clone(),
            });
        }
    }
    let mut push_unique = |entry: BoardEntry| -> Result<(), PlatformError> {
        let name = entry.file.board.name.clone();
        if let Some(first) = seen.insert(name.clone(), entry.dir.clone()) {
            return Err(PlatformError::DuplicateName {
                kind: "board",
                name,
                first,
                second: entry.dir,
            });
        }
        out.push(entry);
        Ok(())
    };

    // 1. `<root>/board.yml` (root itself is a single board project).
    let root_yml = root.join("board.yml");
    let mut root_board_name: Option<String> = None;
    if root_yml.is_file() {
        let file: BoardFile = load_yaml(&root_yml)?;
        root_board_name = Some(file.board.name.clone());
        push_unique(BoardEntry {
            dir: root.to_path_buf(),
            file,
        })?;
    }

    // 2. Flat project folders and top-level `.dts` files directly inside
    // `<root>` (like Zephyr samples/projects bound via `--board-root`).
    let mut entries: Vec<PathBuf> = fs::read_dir(root)
        .map_err(|source| PlatformError::Io {
            path: root.to_path_buf(),
            source,
        })?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|source| PlatformError::Io {
            path: root.to_path_buf(),
            source,
        })?
        .into_iter()
        .map(|e| e.path())
        .collect();
    entries.sort();

    for path in entries {
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if fname.starts_with('.') {
            continue;
        }
        if path.is_dir() {
            if CATALOG_DIRS.contains(&fname) {
                continue;
            }
            let yml = path.join("board.yml");
            if yml.is_file() {
                let file = load_yaml(&yml)?;
                push_unique(BoardEntry { dir: path, file })?;
                continue;
            }
            let dts = path.join(format!("{fname}.dts"));
            if dts.is_file() {
                push_unique(synthetic_dts_board(fname.to_string(), path))?;
            }
        } else if path.is_file()
            && path.extension().and_then(|e| e.to_str()) == Some("dts")
        {
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                // Skip if a `board.yml` at `<root>` already owns `<stem>.dts`.
                if root_board_name.as_deref() != Some(stem) {
                    push_unique(synthetic_dts_board(
                        stem.to_string(),
                        root.to_path_buf(),
                    ))?;
                }
            }
        }
    }

    Ok(out)
}

fn socs_in(root: &Path) -> Result<Vec<SocEntry>, PlatformError> {
    load_all(root, "soc", "soc.yml", 2, |dir, file| SocEntry {
        dir,
        file,
    })
}

fn snippets_in(root: &Path) -> Result<Vec<SnippetEntry>, PlatformError> {
    load_all(root, "snippets", "snippet.yml", 1, |dir, file| {
        SnippetEntry { dir, file }
    })
}

fn load_yaml<T: DeserializeOwned>(path: &Path) -> Result<T, PlatformError> {
    let text =
        fs::read_to_string(path).map_err(|source| PlatformError::Io {
            path: path.to_path_buf(),
            source,
        })?;
    serde_yaml_ng::from_str(&text).map_err(|source| PlatformError::Parse {
        path: path.to_path_buf(),
        source,
    })
}

/// Load `<root>/<sub>/<depth dirs>/<file_name>` for every match.
fn load_all<T, E>(
    root: &Path,
    sub: &str,
    file_name: &str,
    depth: usize,
    make: impl Fn(PathBuf, T) -> E,
) -> Result<Vec<E>, PlatformError>
where
    T: DeserializeOwned,
{
    let mut dirs = vec![root.join(sub)];
    for _ in 0..depth {
        let mut next = Vec::new();
        for dir in &dirs {
            next.extend(sub_dirs(dir)?);
        }
        dirs = next;
    }
    dirs.sort();
    let mut out = Vec::new();
    for dir in dirs {
        let path = dir.join(file_name);
        if !path.is_file() {
            continue;
        }
        let value = load_yaml(&path)?;
        out.push(make(dir, value));
    }
    Ok(out)
}

/// Immediate subdirectories of `dir`; a missing `dir` yields none.
fn sub_dirs(dir: &Path) -> Result<Vec<PathBuf>, PlatformError> {
    let io_err = |source| PlatformError::Io {
        path: dir.to_path_buf(),
        source,
    };
    let read = match fs::read_dir(dir) {
        Ok(read) => read,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Vec::new());
        }
        Err(e) => return Err(io_err(e)),
    };
    let mut out = Vec::new();
    for entry in read {
        let path = entry.map_err(io_err)?.path();
        if path.is_dir() {
            out.push(path);
        }
    }
    Ok(out)
}
