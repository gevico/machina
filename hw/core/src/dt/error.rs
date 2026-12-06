//! Errors produced by the devicetree driver framework.

use std::fmt;

/// Errors raised while driving devices from a flattened device tree.
///
/// Every variant that refers to a node carries the node's full device
/// tree path so failures can be traced back to the source.
#[derive(Debug)]
pub enum DtError {
    /// The underlying devicetree operation failed.
    ///
    /// The wrapped error names the node when the tree reports one; the
    /// framework itself only wraps errors that already do.
    Tree(machina_dt::DtError),
    /// A required property is missing from the node.
    MissingProperty {
        /// Path of the node missing the property.
        node: String,
        /// Name of the missing property.
        prop: &'static str,
    },
    /// A property is present but its value is invalid.
    InvalidProperty {
        /// Path of the node owning the property.
        node: String,
        /// Name of the invalid property.
        prop: String,
        /// Why the value was rejected.
        reason: String,
    },
    /// A compatible string is already claimed by another driver.
    DuplicateCompatible {
        /// The compatible string that could not be claimed again.
        compatible: String,
    },
    /// A `device_type` value is already claimed by another driver.
    DuplicateDeviceType {
        /// The `device_type` value that could not be claimed again.
        device_type: String,
    },
    /// No driver matches any of the node's compatible strings.
    NoDriver {
        /// Path of the unmatched node.
        node: String,
        /// Compatible strings offered by the node.
        compatible: Vec<String>,
    },
    /// A node's interrupts could not be resolved to a domain.
    NoIrqDomain {
        /// Path of the node requesting the interrupt.
        node: String,
        /// Path of the interrupt controller node.
        controller: String,
    },
    /// Phandle dependencies form a cycle.
    DependencyCycle {
        /// Paths of the nodes participating in the cycle.
        nodes: Vec<String>,
    },
    /// Attaching the device to its bus failed.
    Bus {
        /// Path of the node being attached.
        node: String,
        /// Why the bus attachment failed.
        reason: String,
    },
    /// The embedder cannot supply a host resource the node asks for.
    MissingBackend {
        /// Path of the node asking for the resource.
        node: String,
        /// The resource that is missing, e.g. `drive 0`.
        resource: String,
    },
    /// Building the device failed.
    Device {
        /// Path of the node being built.
        node: String,
        /// Why the device build failed.
        reason: String,
    },
}

impl fmt::Display for DtError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Tree(e) => write!(f, "{e}"),
            Self::MissingProperty { node, prop } => {
                write!(f, "{node}: missing required property '{prop}'")
            }
            Self::InvalidProperty { node, prop, reason } => {
                write!(f, "{node}: invalid property '{prop}': {reason}")
            }
            Self::DuplicateCompatible { compatible } => {
                write!(f, "compatible '{compatible}' is already claimed")
            }
            Self::DuplicateDeviceType { device_type } => {
                write!(f, "device_type '{device_type}' is already claimed")
            }
            Self::NoDriver { node, compatible } => {
                write!(f, "{node}: no driver for compatible {compatible:?}")
            }
            Self::NoIrqDomain { node, controller } => {
                write!(
                    f,
                    "{node}: no interrupt domain for controller '{controller}'"
                )
            }
            Self::DependencyCycle { nodes } => {
                let head =
                    nodes.first().map(String::as_str).unwrap_or("(none)");
                write!(f, "{head}: dependency cycle involving {nodes:?}")
            }
            Self::Bus { node, reason } => {
                write!(f, "{node}: bus error: {reason}")
            }
            Self::MissingBackend { node, resource } => {
                write!(f, "{node}: no host backend for {resource}")
            }
            Self::Device { node, reason } => {
                write!(f, "{node}: device error: {reason}")
            }
        }
    }
}

impl DtError {
    /// Maps a tree error raised while reading `prop` of the node at
    /// `node` onto a framework error that names the node.
    ///
    /// Absent properties become [`DtError::MissingProperty`] and
    /// malformed values [`DtError::InvalidProperty`]. Tree errors that
    /// carry no node path, such as dangling phandles, are reported as
    /// [`DtError::InvalidProperty`] on `prop`.
    pub(crate) fn from_tree(
        node: &str,
        prop: &'static str,
        err: machina_dt::DtError,
    ) -> Self {
        match err {
            machina_dt::DtError::PropertyNotFound { .. } => {
                Self::MissingProperty {
                    node: node.to_string(),
                    prop,
                }
            }
            machina_dt::DtError::InvalidValue { node, name, reason } => {
                Self::InvalidProperty {
                    node,
                    prop: name,
                    reason,
                }
            }
            machina_dt::DtError::Untranslatable { .. } => Self::Tree(err),
            other => Self::InvalidProperty {
                node: node.to_string(),
                prop: prop.to_string(),
                reason: other.to_string(),
            },
        }
    }
}

impl std::error::Error for DtError {}

impl From<machina_dt::DtError> for DtError {
    fn from(e: machina_dt::DtError) -> Self {
        Self::Tree(e)
    }
}
