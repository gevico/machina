use std::fmt;
use std::path::PathBuf;

/// Failure while loading the catalog or resolving a board target.
#[derive(Debug)]
pub enum PlatformError {
    /// A catalog file or directory could not be read.
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    /// A catalog yml file failed to parse.
    Parse {
        path: PathBuf,
        source: serde_yaml_ng::Error,
    },
    /// The target string is syntactically invalid.
    InvalidTarget {
        target: String,
        reason: &'static str,
    },
    /// No board with the requested name exists.
    UnknownBoard { target: String, board: String },
    /// The board does not list the requested SoC.
    UnknownSoc {
        target: String,
        board: String,
        soc: String,
    },
    /// The SoC of the board does not list the requested variant.
    UnknownVariant {
        target: String,
        board: String,
        soc: String,
        variant: String,
    },
    /// The board declares no SoC to select by default.
    NoSoc { target: String, path: PathBuf },
}

impl fmt::Display for PlatformError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io { path, source } => {
                write!(f, "cannot read {}: {source}", path.display())
            }
            Self::Parse { path, source } => {
                write!(f, "cannot parse {}: {source}", path.display())
            }
            Self::InvalidTarget { target, reason } => {
                write!(f, "invalid board target '{target}': {reason}")
            }
            Self::UnknownBoard { target, board } => {
                write!(f, "unknown board '{board}' in target '{target}'")
            }
            Self::UnknownSoc { target, board, soc } => write!(
                f,
                "unknown soc '{soc}' for board '{board}' in target \
                 '{target}'"
            ),
            Self::UnknownVariant {
                target,
                board,
                soc,
                variant,
            } => write!(
                f,
                "unknown variant '{variant}' for soc '{soc}' of board \
                 '{board}' in target '{target}'"
            ),
            Self::NoSoc { target, path } => write!(
                f,
                "board in {} lists no soc, cannot resolve target '{target}'",
                path.display()
            ),
        }
    }
}

impl std::error::Error for PlatformError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Parse { source, .. } => Some(source),
            _ => None,
        }
    }
}
