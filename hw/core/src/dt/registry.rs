//! Registry mapping devicetree nodes to drivers and binding checks.

use machina_dt::{DeviceTree, NodeId};

use super::{DtBinding, DtDriver, DtError, DtPropKind, DtPropSpec};

/// A set of drivers that each claim a disjoint set of compatible
/// strings.
pub struct DriverRegistry {
    drivers: Vec<&'static dyn DtDriver>,
}

impl DriverRegistry {
    /// Creates a registry with no drivers.
    #[must_use]
    pub fn new() -> Self {
        Self {
            drivers: Vec::new(),
        }
    }

    /// Adds drivers, claiming every compatible string exactly once.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::DuplicateCompatible`] when a compatible
    /// string is already claimed by a registered driver or appears
    /// again within `drivers`.
    pub fn add(
        &mut self,
        drivers: &[&'static dyn DtDriver],
    ) -> Result<(), DtError> {
        let mut fresh: Vec<&str> = Vec::new();
        for driver in drivers {
            for compatible in driver.binding().compatible {
                if self.is_claimed(compatible) || fresh.contains(compatible) {
                    return Err(DtError::DuplicateCompatible {
                        compatible: (*compatible).to_string(),
                    });
                }
                fresh.push(compatible);
            }
        }
        self.drivers.extend_from_slice(drivers);
        Ok(())
    }

    /// Returns the driver matching the node's first claimed compatible
    /// string, if any.
    #[must_use]
    pub fn find(
        &self,
        tree: &DeviceTree,
        node: NodeId,
    ) -> Option<&'static dyn DtDriver> {
        for compatible in tree.compatible(node) {
            for driver in &self.drivers {
                if driver.binding().compatible.contains(&compatible.as_str()) {
                    return Some(*driver);
                }
            }
        }
        None
    }

    /// Returns every registered binding sorted by first compatible.
    #[must_use]
    pub fn bindings(&self) -> Vec<&'static DtBinding> {
        let mut bindings: Vec<&'static DtBinding> =
            self.drivers.iter().map(|driver| driver.binding()).collect();
        bindings.sort_by_key(|binding| {
            binding.compatible.first().copied().unwrap_or("")
        });
        bindings
    }

    fn is_claimed(&self, compatible: &str) -> bool {
        self.drivers
            .iter()
            .any(|driver| driver.binding().compatible.contains(&compatible))
    }
}

impl Default for DriverRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Checks a node's properties against a binding.
///
/// # Errors
///
/// Returns [`DtError::MissingProperty`] for a missing required
/// property and [`DtError::InvalidProperty`] when a present property
/// does not match the kind declared by the binding.
pub fn validate(
    binding: &DtBinding,
    tree: &DeviceTree,
    node: NodeId,
) -> Result<(), DtError> {
    let path = tree.path(node)?.to_string();
    for spec in binding.properties {
        if spec.required && tree.property(node, spec.name).is_err() {
            return Err(DtError::MissingProperty {
                node: path.clone(),
                prop: spec.name,
            });
        }
    }
    for spec in binding.properties {
        let Some(value) = tree.property(node, spec.name).ok() else {
            continue;
        };
        check_prop(&path, spec, value, tree)?;
    }
    Ok(())
}

fn check_prop(
    path: &str,
    spec: &DtPropSpec,
    value: &[u8],
    tree: &DeviceTree,
) -> Result<(), DtError> {
    let invalid = |reason: String| DtError::InvalidProperty {
        node: path.to_string(),
        prop: spec.name.to_string(),
        reason,
    };
    match spec.kind {
        DtPropKind::U32 | DtPropKind::U64 | DtPropKind::Phandle => {
            let want = match spec.kind {
                DtPropKind::U32 => 4,
                DtPropKind::U64 => 8,
                _ => 4,
            };
            if value.len() != want {
                return Err(invalid(format!(
                    "expected {want} bytes, got {}",
                    value.len()
                )));
            }
            if spec.kind == DtPropKind::Phandle {
                // Length was checked above, so the conversion holds.
                let bytes: [u8; 4] = value.try_into().unwrap_or([0u8; 4]);
                let handle = u32::from_be_bytes(bytes);
                if tree.node_by_phandle(handle).is_none() {
                    return Err(invalid(format!(
                        "phandle {handle:#x} does not resolve"
                    )));
                }
            }
        }
        DtPropKind::Str | DtPropKind::Strs => {
            let text = std::str::from_utf8(value)
                .map_err(|err| invalid(format!("not valid UTF-8: {err}")))?;
            if spec.kind == DtPropKind::Str {
                if !value.ends_with(b"\0") {
                    return Err(invalid("string is not NUL-terminated".into()));
                }
                if text.trim_end_matches('\0').contains('\0') {
                    return Err(invalid(
                        "expected a single NUL-terminated string".into(),
                    ));
                }
            }
        }
        DtPropKind::Bool => {
            if !value.is_empty() {
                return Err(invalid(format!(
                    "boolean property must be empty, got {} bytes",
                    value.len()
                )));
            }
        }
        DtPropKind::Bytes => {}
        DtPropKind::U32List => {
            if !value.len().is_multiple_of(4) {
                return Err(invalid(format!(
                    "length {} is not a multiple of 4",
                    value.len()
                )));
            }
        }
    }
    Ok(())
}
