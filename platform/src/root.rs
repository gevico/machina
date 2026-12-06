use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

use serde::de::DeserializeOwned;

use crate::embedded::materialise_embedded;
use crate::error::PlatformError;
use crate::model::{BoardFile, SnippetFile, SocFile};

/// Where a catalog's files come from.
#[derive(Debug, Clone)]
enum Source {
    /// A directory on disk.
    Dir(PathBuf),
    /// The tree embedded in the binary, written to the cache directory
    /// the first time a path is needed.
    Embedded(Arc<OnceLock<PathBuf>>),
}

/// A catalog rooted at a directory with `boards/`, `soc/`, `snippets/`,
/// or at the tree embedded in the binary.
#[derive(Debug, Clone)]
pub struct HwRoot {
    source: Source,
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
        let root = root.into();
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
        Ok(Self {
            source: Source::Dir(root),
        })
    }

    /// The catalog embedded in the binary.
    ///
    /// Nothing is written to disk until a directory is first needed.
    pub fn embedded() -> Self {
        Self {
            source: Source::Embedded(Arc::new(OnceLock::new())),
        }
    }

    /// Directory the catalog is rooted at.
    ///
    /// For the embedded catalog this writes the tree to the cache
    /// directory on first use and returns that directory.
    ///
    /// # Errors
    ///
    /// Returns an error when the embedded tree cannot be written.
    pub fn dir(&self) -> Result<&Path, PlatformError> {
        match &self.source {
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

    /// List every `boards/<vendor>/<board>/board.yml`, sorted by path.
    pub fn list_boards(&self) -> Result<Vec<BoardEntry>, PlatformError> {
        self.load_all("boards", "board.yml", 2, |dir, file| BoardEntry {
            dir,
            file,
        })
    }

    /// List every `soc/<vendor>/<soc>/soc.yml`, sorted by path.
    pub fn list_socs(&self) -> Result<Vec<SocEntry>, PlatformError> {
        self.load_all("soc", "soc.yml", 2, |dir, file| SocEntry { dir, file })
    }

    /// List every `snippets/<name>/snippet.yml`, sorted by path.
    pub fn list_snippets(&self) -> Result<Vec<SnippetEntry>, PlatformError> {
        self.load_all("snippets", "snippet.yml", 1, |dir, file| SnippetEntry {
            dir,
            file,
        })
    }

    /// Look up a board by its `board.name`.
    pub fn board(&self, name: &str) -> Result<BoardEntry, PlatformError> {
        self.list_boards()?
            .into_iter()
            .find(|b| b.file.board.name == name)
            .ok_or_else(|| PlatformError::UnknownBoard {
                target: name.to_owned(),
                board: name.to_owned(),
            })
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

    /// Load `<root>/<sub>/<depth dirs>/<file_name>` for every match.
    fn load_all<T, E>(
        &self,
        sub: &str,
        file_name: &str,
        depth: usize,
        make: impl Fn(PathBuf, T) -> E,
    ) -> Result<Vec<E>, PlatformError>
    where
        T: DeserializeOwned,
    {
        let mut dirs = vec![self.dir()?.join(sub)];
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
            let text = fs::read_to_string(&path).map_err(|source| {
                PlatformError::Io {
                    path: path.clone(),
                    source,
                }
            })?;
            let value = serde_yaml_ng::from_str(&text).map_err(|source| {
                PlatformError::Parse {
                    path: path.clone(),
                    source,
                }
            })?;
            out.push(make(dir, value));
        }
        Ok(out)
    }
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
