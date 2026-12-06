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

    /// Adds drivers, claiming every compatible string and every
    /// `device_type` value exactly once.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::DuplicateCompatible`] when a compatible
    /// string is already claimed by a registered driver or appears
    /// again within `drivers`, and [`DtError::DuplicateDeviceType`]
    /// likewise for a `device_type` value.
    pub fn add(
        &mut self,
        drivers: &[&'static dyn DtDriver],
    ) -> Result<(), DtError> {
        let mut fresh: Vec<&str> = Vec::new();
        let mut fresh_types: Vec<&str> = Vec::new();
        for driver in drivers {
            let binding = driver.binding();
            for compatible in binding.compatible {
                if self.is_claimed(compatible) || fresh.contains(compatible) {
                    return Err(DtError::DuplicateCompatible {
                        compatible: (*compatible).to_string(),
                    });
                }
                fresh.push(compatible);
            }
            if let Some(device_type) = binding.device_type {
                if self.is_type_claimed(device_type)
                    || fresh_types.contains(&device_type)
                {
                    return Err(DtError::DuplicateDeviceType {
                        device_type: device_type.to_string(),
                    });
                }
                fresh_types.push(device_type);
            }
        }
        self.drivers.extend_from_slice(drivers);
        Ok(())
    }

    /// Returns the driver bound to a node, if any.
    ///
    /// The node's compatible strings are tried first, in the order the
    /// node lists them, so the most specific claimed string wins. Only
    /// when none is claimed is the node's `device_type` tried. A driver
    /// matching by compatible therefore always beats a driver matching
    /// by `device_type` for the same node, whatever the registration
    /// order.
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
        let device_type = tree.get_str(node, "device_type").ok()?;
        self.drivers
            .iter()
            .find(|driver| driver.binding().device_type == Some(device_type))
            .copied()
    }

    /// Returns every registered binding sorted by first compatible,
    /// or by `device_type` for a binding without compatible strings.
    #[must_use]
    pub fn bindings(&self) -> Vec<&'static DtBinding> {
        let mut bindings: Vec<&'static DtBinding> =
            self.drivers.iter().map(|driver| driver.binding()).collect();
        bindings.sort_by_key(|binding| {
            binding
                .compatible
                .first()
                .copied()
                .or(binding.device_type)
                .unwrap_or("")
        });
        bindings
    }

    fn is_claimed(&self, compatible: &str) -> bool {
        self.drivers
            .iter()
            .any(|driver| driver.binding().compatible.contains(&compatible))
    }

    fn is_type_claimed(&self, device_type: &str) -> bool {
        self.drivers
            .iter()
            .any(|driver| driver.binding().device_type == Some(device_type))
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
                let handle = u32::from_be_bytes([
                    value[0], value[1], value[2], value[3],
                ]);
                if tree.node_by_phandle(handle).is_none() {
                    return Err(invalid(format!(
                        "phandle {handle:#x} does not resolve"
                    )));
                }
            }
        }
        DtPropKind::Str | DtPropKind::Strs => {
            std::str::from_utf8(value)
                .map_err(|err| invalid(format!("not valid UTF-8: {err}")))?;
            if !value.ends_with(b"\0") {
                return Err(invalid("string is not NUL-terminated".into()));
            }
            if spec.kind == DtPropKind::Str
                && value[..value.len() - 1].contains(&0)
            {
                return Err(invalid(
                    "expected a single NUL-terminated string".into(),
                ));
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
