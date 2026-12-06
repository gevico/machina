//! Errors produced by the devicetree driver framework.

use std::fmt;

/// Errors raised while driving devices from a flattened device tree.
///
/// Every variant that refers to a node carries the node's full device
/// tree path so failures can be traced back to the source.
#[derive(Debug)]
pub enum DtError {
    /// The underlying devicetree operation failed.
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
            Self::Device { node, reason } => {
                write!(f, "{node}: device error: {reason}")
            }
        }
    }
}

impl std::error::Error for DtError {}

impl From<machina_dt::DtError> for DtError {
    fn from(e: machina_dt::DtError) -> Self {
        Self::Tree(e)
    }
}
