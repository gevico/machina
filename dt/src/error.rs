//! Error types for the devicetree crate.

use std::error::Error;
use std::fmt;

/// Errors produced by machina-dt operations.
///
/// Every variant that refers to a node carries the node's full device tree
/// path so failures can be traced back to the source.
#[derive(Debug)]
pub enum DtError {
    /// I/O failure while running an external tool.
    Io(std::io::Error),
    /// An external tool binary could not be started.
    ToolNotFound {
        /// Program name that was looked up.
        tool: String,
        /// Environment variable that overrides the program path.
        env_var: &'static str,
    },
    /// An external tool ran but exited with a failure.
    ToolFailed {
        /// Name of the failed tool.
        tool: String,
        /// Tool exit status description.
        status: String,
        /// Captured stderr of the tool.
        stderr: String,
    },
    /// The blob is not a valid flattened device tree.
    InvalidDtb(dtoolkit::error::FdtParseError),
    /// A property value could not be interpreted.
    InvalidProperty(dtoolkit::error::PropertyError),
    /// An overlay could not be applied.
    InvalidOverlay(dtoolkit::error::OverlayError),
    /// A tree model operation failed.
    Model(dtoolkit::error::ModelError),
    /// No node matches the given path, label or phandle.
    NodeNotFound(String),
    /// The node has no property with the given name.
    PropertyNotFound {
        /// Full path of the node.
        node: String,
        /// Missing property name.
        name: String,
    },
    /// A property value has an unexpected format.
    InvalidValue {
        /// Full path of the node.
        node: String,
        /// Property name.
        name: String,
        /// Description of the problem.
        reason: String,
    },
    /// A phandle references a node that is not in the tree.
    PhandleNotFound(u32),
    /// An address cannot be translated to the root address space.
    Untranslatable {
        /// Full path of the node whose address is translated.
        node: String,
        /// Description of why the translation failed.
        reason: String,
    },
    /// The requested operation is not supported.
    Unsupported(String),
}

impl fmt::Display for DtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "I/O error: {err}"),
            Self::ToolNotFound { tool, env_var } => write!(
                f,
                "external tool `{tool}` not found; set {env_var} to \
                 override the tool path"
            ),
            Self::ToolFailed {
                tool,
                status,
                stderr,
            } => {
                write!(f, "external tool `{tool}` failed ({status})")?;
                if !stderr.trim().is_empty() {
                    write!(f, ": {}", stderr.trim_end())?;
                }
                Ok(())
            }
            Self::InvalidDtb(err) => {
                write!(f, "invalid device tree blob: {err}")
            }
            Self::InvalidProperty(err) => {
                write!(f, "invalid property value: {err}")
            }
            Self::InvalidOverlay(err) => {
                write!(f, "overlay application failed: {err}")
            }
            Self::Model(err) => write!(f, "device tree model error: {err}"),
            Self::NodeNotFound(what) => write!(f, "node not found: {what}"),
            Self::PropertyNotFound { node, name } => {
                write!(f, "node {node} has no property `{name}`")
            }
            Self::InvalidValue { node, name, reason } => {
                write!(f, "node {node} property `{name}`: {reason}")
            }
            Self::PhandleNotFound(phandle) => {
                write!(f, "phandle {phandle:#x} does not reference a node")
            }
            Self::Untranslatable { node, reason } => {
                write!(f, "cannot translate address of node {node}: {reason}")
            }
            Self::Unsupported(what) => write!(f, "unsupported: {what}"),
        }
    }
}

impl Error for DtError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::InvalidDtb(err) => Some(err),
            Self::InvalidProperty(err) => Some(err),
            Self::InvalidOverlay(err) => Some(err),
            Self::Model(err) => Some(err),
            _ => None,
        }
    }
}

impl From<std::io::Error> for DtError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<dtoolkit::error::FdtParseError> for DtError {
    fn from(err: dtoolkit::error::FdtParseError) -> Self {
        Self::InvalidDtb(err)
    }
}

impl From<dtoolkit::error::PropertyError> for DtError {
    fn from(err: dtoolkit::error::PropertyError) -> Self {
        Self::InvalidProperty(err)
    }
}

impl From<dtoolkit::error::OverlayError> for DtError {
    fn from(err: dtoolkit::error::OverlayError) -> Self {
        Self::InvalidOverlay(err)
    }
}

impl From<dtoolkit::error::ModelError> for DtError {
    fn from(err: dtoolkit::error::ModelError) -> Self {
        Self::Model(err)
    }
}
