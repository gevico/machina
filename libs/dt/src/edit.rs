//! Tree editing and serialization.

use dtoolkit::fdt::Fdt;
use dtoolkit::model::DeviceTreeNode;
use dtoolkit::model::DeviceTreeProperty;

use crate::error::DtError;
use crate::tree::DeviceTree;
use crate::tree::NodeId;

/// A property value accepted by [`DeviceTree::set_prop`].
#[derive(Debug, Clone)]
pub enum PropValue {
    /// An empty property.
    Empty,
    /// A boolean: true creates an empty property, false removes it.
    Bool(bool),
    /// A single big-endian `u32`.
    U32(u32),
    /// A single big-endian `u64`.
    U64(u64),
    /// A NUL-terminated string.
    Str(String),
    /// A NUL-separated string list.
    Strs(Vec<String>),
    /// Raw bytes.
    Bytes(Vec<u8>),
    /// A big-endian `u32` list.
    U32List(Vec<u32>),
    /// A big-endian `u64` list, serialized as two `u32` cells per value.
    U64List(Vec<u64>),
}

impl DeviceTree {
    /// Sets a property on a node, replacing any existing value.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::NodeNotFound`] for an out-of-range identifier and
    /// [`DtError::Model`] when dtoolkit rejects the property name or value.
    pub fn set_prop(
        &mut self,
        node: NodeId,
        name: &str,
        value: PropValue,
    ) -> Result<(), DtError> {
        let path = self.path(node)?.to_string();
        let model = self.model_mut();
        let target = model
            .find_node_mut(&path)
            .ok_or_else(|| DtError::NodeNotFound(path.clone()))?;
        match value {
            PropValue::Empty | PropValue::Bool(true) => {
                let empty: &[u8] = &[];
                target.add_property(DeviceTreeProperty::new(name, empty)?);
            }
            PropValue::Bool(false) => {
                target.remove_property(name);
            }
            PropValue::U32(v) => {
                target.add_property(DeviceTreeProperty::new(name, v)?);
            }
            PropValue::U64(v) => {
                target.add_property(DeviceTreeProperty::new(name, v)?);
            }
            PropValue::Str(v) => {
                target.add_property(DeviceTreeProperty::new(name, v.as_str())?);
            }
            PropValue::Strs(v) => {
                let items: Vec<&str> = v.iter().map(String::as_str).collect();
                target.add_property(DeviceTreeProperty::new(
                    name,
                    items.as_slice(),
                )?);
            }
            PropValue::Bytes(v) => {
                target
                    .add_property(DeviceTreeProperty::new(name, v.as_slice())?);
            }
            PropValue::U32List(v) => {
                target
                    .add_property(DeviceTreeProperty::new(name, v.as_slice())?);
            }
            PropValue::U64List(v) => {
                let cells: Vec<u32> = v
                    .iter()
                    .flat_map(|value| {
                        let high =
                            u32::try_from(value >> 32).unwrap_or(u32::MAX);
                        let low = u32::try_from(value & 0xffff_ffff)
                            .unwrap_or(u32::MAX);
                        [high, low]
                    })
                    .collect();
                target.add_property(DeviceTreeProperty::new(
                    name,
                    cells.as_slice(),
                )?);
            }
        }
        Ok(())
    }

    /// Removes a property from a node, returning `true` if it existed.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::NodeNotFound`] for an out-of-range identifier.
    pub fn remove_prop(
        &mut self,
        node: NodeId,
        name: &str,
    ) -> Result<bool, DtError> {
        let path = self.path(node)?.to_string();
        let target = self
            .model_mut()
            .find_node_mut(&path)
            .ok_or(DtError::NodeNotFound(path))?;
        Ok(target.remove_property(name).is_some())
    }

    /// Ensures a direct child named `name` exists under `parent` and returns
    /// its identifier.
    ///
    /// Adding a new child rebuilds the arena, so identifiers obtained before
    /// the call must not be used afterwards.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::NodeNotFound`] for an out-of-range `parent` and
    /// [`DtError::Model`] when `name` is not a valid devicetree node name.
    pub fn ensure_child(
        &mut self,
        parent: NodeId,
        name: &str,
    ) -> Result<NodeId, DtError> {
        let parent_path = self.path(parent)?.to_string();
        let child_path = if parent_path == "/" {
            format!("/{name}")
        } else {
            format!("{parent_path}/{name}")
        };
        if let Some(existing) = self.node_by_path(&child_path) {
            return Ok(existing);
        }
        let child = DeviceTreeNode::new(name)?;
        let parent_node = self
            .model_mut()
            .find_node_mut(&parent_path)
            .ok_or_else(|| DtError::NodeNotFound(parent_path.clone()))?;
        parent_node.add_child(child);
        self.reindex();
        self.node_by_path(&child_path)
            .ok_or(DtError::NodeNotFound(child_path))
    }

    /// Sets the `status` property of a node.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::set_prop`].
    pub fn set_status(
        &mut self,
        node: NodeId,
        status: &str,
    ) -> Result<(), DtError> {
        self.set_prop(node, "status", PropValue::Str(status.to_string()))
    }

    /// Removes a node and all of its children.
    ///
    /// The root node cannot be removed. Node identifiers obtained before the
    /// removal are invalid afterwards; re-fetch nodes by path or label.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::NodeNotFound`] for an out-of-range identifier,
    /// [`DtError::InvalidValue`] when trying to remove the root, and
    /// [`DtError::Model`] when dtoolkit rejects the operation.
    pub fn remove_node(&mut self, node: NodeId) -> Result<(), DtError> {
        if node == self.root() {
            return Err(DtError::InvalidValue {
                node: String::from("/"),
                name: String::from("remove_node"),
                reason: String::from("the root node cannot be removed"),
            });
        }
        let path = self.path(node)?.to_string();
        let name = self.name(node)?.to_string();
        let parent = self
            .parent(node)?
            .ok_or_else(|| DtError::NodeNotFound(path.clone()))?;
        let parent_path = self.path(parent)?.to_string();
        let model = self.model_mut();
        let parent = model
            .find_node_mut(&parent_path)
            .ok_or_else(|| DtError::NodeNotFound(parent_path.clone()))?;
        parent.remove_child(&name).ok_or_else(|| {
            DtError::NodeNotFound(format!("child {name} of {parent_path}"))
        })?;
        self.reindex();
        Ok(())
    }

    /// Serializes the tree back to a DTB blob.
    #[must_use]
    pub fn to_dtb(&self) -> Vec<u8> {
        self.model().to_dtb()
    }

    /// Renders the tree as DTS source text.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::InvalidDtb`] if the serialized blob cannot be
    /// parsed back for rendering.
    pub fn to_dts(&self) -> Result<String, DtError> {
        let dtb = self.to_dtb();
        let fdt = Fdt::new(&dtb)?;
        Ok(fdt.to_string())
    }
}
