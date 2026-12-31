//! Read-only access to a parsed device tree.
//!
//! [`DeviceTree`] owns a [`dtoolkit`] tree model and builds indexes over it:
//! nodes are addressed by a [`NodeId`] into an arena, with lookups by path,
//! label (from `__symbols__`) and phandle.

use std::collections::HashMap;

use dtoolkit::fdt::Fdt;
use dtoolkit::model::DeviceTree as DtModel;
use dtoolkit::model::DeviceTreeNode;
use dtoolkit::Node;
use dtoolkit::Property;

use crate::error::DtError;

/// Identifier of a node inside a [`DeviceTree`].
///
/// Identifiers are stable across property edits. [`DeviceTree::remove_node`]
/// rebuilds the arena, so identifiers obtained before a removal of the node
/// or one of its ancestors must not be used afterwards.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct NodeId(usize);

impl NodeId {
    /// Returns the raw index of this node identifier.
    #[must_use]
    pub const fn index(self) -> usize {
        self.0
    }
}

/// Static information about one node in the arena.
#[derive(Debug, Clone)]
struct NodeInfo {
    path: String,
    name: String,
    parent: Option<NodeId>,
    children: Vec<NodeId>,
}

/// A parsed device tree with lookup indexes.
#[derive(Debug, Clone)]
pub struct DeviceTree {
    model: DtModel,
    nodes: Vec<NodeInfo>,
    by_path: HashMap<String, NodeId>,
    by_label: HashMap<String, NodeId>,
    by_phandle: HashMap<u32, NodeId>,
}

impl DeviceTree {
    /// Parses a DTB blob into a [`DeviceTree`].
    ///
    /// # Errors
    ///
    /// Returns [`DtError::InvalidDtb`] if the blob is not a valid flattened
    /// device tree.
    pub fn from_dtb(dtb: &[u8]) -> Result<Self, DtError> {
        let fdt = Fdt::new(dtb)?;
        let model = DtModel::from_fdt(&fdt);
        let mut tree = Self {
            model,
            nodes: Vec::new(),
            by_path: HashMap::new(),
            by_label: HashMap::new(),
            by_phandle: HashMap::new(),
        };
        tree.reindex();
        Ok(tree)
    }

    /// Rebuilds the path, phandle and label indexes from the model.
    pub(crate) fn reindex(&mut self) {
        self.nodes.clear();
        self.by_path.clear();
        self.by_label.clear();
        self.by_phandle.clear();

        build_nodes(&self.model, &mut self.nodes, &mut self.by_path);
        build_phandles(&self.model, &self.by_path, &mut self.by_phandle);
        build_labels(&self.model, &self.by_path, &mut self.by_label);
    }

    /// Returns the root node.
    #[must_use]
    pub const fn root(&self) -> NodeId {
        NodeId(0)
    }

    /// Returns the full device tree path of a node, e.g. `/soc/serial@1000`.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::NodeNotFound`] for an out-of-range identifier.
    pub fn path(&self, node: NodeId) -> Result<&str, DtError> {
        self.nodes
            .get(node.index())
            .map(|info| info.path.as_str())
            .ok_or_else(|| {
                DtError::NodeNotFound(format!("NodeId({})", node.index()))
            })
    }

    /// Returns the node name including the unit address, e.g. `serial@1000`.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::NodeNotFound`] for an out-of-range identifier.
    pub fn name(&self, node: NodeId) -> Result<&str, DtError> {
        self.nodes
            .get(node.index())
            .map(|info| info.name.as_str())
            .ok_or_else(|| {
                DtError::NodeNotFound(format!("NodeId({})", node.index()))
            })
    }

    /// Returns the parent of a node, or `None` for the root.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::NodeNotFound`] for an out-of-range identifier.
    pub fn parent(&self, node: NodeId) -> Result<Option<NodeId>, DtError> {
        Ok(self
            .nodes
            .get(node.index())
            .ok_or_else(|| {
                DtError::NodeNotFound(format!("NodeId({})", node.index()))
            })?
            .parent)
    }

    /// Returns the child node identifiers of a node in tree order.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::NodeNotFound`] for an out-of-range identifier.
    pub fn children(&self, node: NodeId) -> Result<&[NodeId], DtError> {
        Ok(&self
            .nodes
            .get(node.index())
            .ok_or_else(|| {
                DtError::NodeNotFound(format!("NodeId({})", node.index()))
            })?
            .children)
    }

    /// Returns the names of all properties of a node in devicetree order.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::NodeNotFound`] for an out-of-range identifier.
    pub fn property_names(&self, node: NodeId) -> Result<Vec<&str>, DtError> {
        Ok(self
            .model_node(node)?
            .properties()
            .map(|prop| prop.name())
            .collect())
    }

    /// Returns the raw value bytes of a property.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::NodeNotFound`] for an out-of-range identifier and
    /// [`DtError::PropertyNotFound`] if the node has no such property.
    pub fn property(&self, node: NodeId, name: &str) -> Result<&[u8], DtError> {
        match self.model_node(node)?.property(name) {
            Some(prop) => Ok(prop.value()),
            None => Err(DtError::PropertyNotFound {
                node: self.path(node)?.to_string(),
                name: name.to_string(),
            }),
        }
    }

    /// Returns a property as a single big-endian `u32`.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::PropertyNotFound`] if the property is missing and
    /// [`DtError::InvalidValue`] if the value is not exactly four bytes.
    pub fn get_u32(&self, node: NodeId, name: &str) -> Result<u32, DtError> {
        let value = self.property(node, name)?;
        let bytes: [u8; 4] = match value.try_into() {
            Ok(bytes) => bytes,
            Err(_) => {
                return Err(DtError::InvalidValue {
                    node: self.path(node)?.to_string(),
                    name: name.to_string(),
                    reason: format!(
                        "expected a single u32, got {} bytes",
                        value.len()
                    ),
                });
            }
        };
        Ok(u32::from_be_bytes(bytes))
    }

    /// Returns a property as a single big-endian `u64`.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::PropertyNotFound`] if the property is missing and
    /// [`DtError::InvalidValue`] if the value is not exactly eight bytes.
    pub fn get_u64(&self, node: NodeId, name: &str) -> Result<u64, DtError> {
        let value = self.property(node, name)?;
        let bytes: [u8; 8] = match value.try_into() {
            Ok(bytes) => bytes,
            Err(_) => {
                return Err(DtError::InvalidValue {
                    node: self.path(node)?.to_string(),
                    name: name.to_string(),
                    reason: format!(
                        "expected a single u64, got {} bytes",
                        value.len()
                    ),
                });
            }
        };
        Ok(u64::from_be_bytes(bytes))
    }

    /// Returns a property as a NUL-terminated string.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::PropertyNotFound`] if the property is missing and
    /// [`DtError::InvalidValue`] if the value is not valid UTF-8.
    pub fn get_str(&self, node: NodeId, name: &str) -> Result<&str, DtError> {
        let value = self.property(node, name)?;
        let text = match std::str::from_utf8(value) {
            Ok(text) => text,
            Err(err) => {
                return Err(DtError::InvalidValue {
                    node: self.path(node)?.to_string(),
                    name: name.to_string(),
                    reason: format!("not valid UTF-8: {err}"),
                });
            }
        };
        Ok(text.trim_end_matches('\0'))
    }

    /// Returns a NUL-separated string list property.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::PropertyNotFound`] if the property is missing and
    /// [`DtError::InvalidValue`] if the value is not valid UTF-8.
    pub fn get_strs(
        &self,
        node: NodeId,
        name: &str,
    ) -> Result<Vec<String>, DtError> {
        let text = self.get_str(node, name)?.to_string();
        Ok(text
            .split('\0')
            .filter(|item| !item.is_empty())
            .map(str::to_string)
            .collect())
    }

    /// Returns `true` if a boolean property is present.
    ///
    /// A boolean property is true when it exists and is either empty or
    /// contains a non-zero value; a missing property is false.
    #[must_use]
    pub fn get_bool(&self, node: NodeId, name: &str) -> bool {
        self.property(node, name).is_ok_and(|value| {
            value.is_empty() || value.iter().any(|byte| *byte != 0)
        })
    }

    /// Returns the raw bytes of a property.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::PropertyNotFound`] if the property is missing.
    pub fn get_bytes(
        &self,
        node: NodeId,
        name: &str,
    ) -> Result<&[u8], DtError> {
        self.property(node, name)
    }

    /// Returns a property as a list of big-endian `u32` cells.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::PropertyNotFound`] if the property is missing and
    /// [`DtError::InvalidValue`] if the value length is not a multiple of
    /// four.
    pub fn get_u32_list(
        &self,
        node: NodeId,
        name: &str,
    ) -> Result<Vec<u32>, DtError> {
        let value = self.property(node, name)?;
        match cells_to_u32_list(value) {
            Some(cells) => Ok(cells),
            None => Err(DtError::InvalidValue {
                node: self.path(node)?.to_string(),
                name: name.to_string(),
                reason: format!(
                    "length {} is not a multiple of 4",
                    value.len()
                ),
            }),
        }
    }

    /// Returns the `compatible` strings of a node, empty if absent.
    #[must_use]
    pub fn compatible(&self, node: NodeId) -> Vec<String> {
        self.property(node, "compatible")
            .ok()
            .map(|value| {
                String::from_utf8_lossy(value)
                    .split('\0')
                    .filter(|item| !item.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Returns `true` if a node is usable.
    ///
    /// A node is enabled when its `status` property is absent, `"okay"` or
    /// `"ok"`.
    #[must_use]
    pub fn is_enabled(&self, node: NodeId) -> bool {
        self.get_str(node, "status")
            .map_or(true, |status| matches!(status, "okay" | "ok"))
    }

    /// Returns the `#address-cells` of a node, defaulting to two per the
    /// Devicetree specification.
    #[must_use]
    pub fn address_cells(&self, node: NodeId) -> u32 {
        self.get_u32(node, "#address-cells").unwrap_or(2)
    }

    /// Returns the `#size-cells` of a node, defaulting to one.
    #[must_use]
    pub fn size_cells(&self, node: NodeId) -> u32 {
        self.get_u32(node, "#size-cells").unwrap_or(1)
    }

    /// Returns the `#interrupt-cells` of a node, defaulting to one.
    #[must_use]
    pub fn interrupt_cells(&self, node: NodeId) -> u32 {
        self.get_u32(node, "#interrupt-cells").unwrap_or(1)
    }

    /// Finds a node by its full device tree path.
    #[must_use]
    pub fn node_by_path(&self, path: &str) -> Option<NodeId> {
        self.by_path.get(path).copied()
    }

    /// Finds a node by its label from the `__symbols__` node.
    #[must_use]
    pub fn node_by_label(&self, label: &str) -> Option<NodeId> {
        self.by_label.get(label).copied()
    }

    /// Finds the node referenced by a phandle.
    #[must_use]
    pub fn node_by_phandle(&self, phandle: u32) -> Option<NodeId> {
        self.by_phandle.get(&phandle).copied()
    }

    /// Returns all nodes whose `compatible` contains `compatible`, in tree
    /// order.
    #[must_use]
    pub fn find_compatible(&self, compatible: &str) -> Vec<NodeId> {
        (0..self.nodes.len())
            .filter_map(|index| {
                let id = NodeId(index);
                self.compatible(id)
                    .iter()
                    .any(|item| item == compatible)
                    .then_some(id)
            })
            .collect()
    }

    /// Returns the `/memreserve/` `(address, size)` entries of the tree.
    #[must_use]
    pub fn memory_reservations(&self) -> Vec<(u64, u64)> {
        self.model
            .memory_reservations
            .iter()
            .map(|r| (r.address(), r.size()))
            .collect()
    }

    /// Returns the underlying dtoolkit model node for a node identifier.
    pub(crate) fn model_node(
        &self,
        node: NodeId,
    ) -> Result<&DeviceTreeNode, DtError> {
        let path = self.path(node)?.to_string();
        self.model
            .find_node(&path)
            .ok_or(DtError::NodeNotFound(path))
    }

    /// Returns a reference to the underlying dtoolkit model.
    pub(crate) const fn model(&self) -> &DtModel {
        &self.model
    }

    /// Returns a mutable borrow of the underlying dtoolkit model.
    pub(crate) const fn model_mut(&mut self) -> &mut DtModel {
        &mut self.model
    }
}

/// Parses big-endian `u32` cells, rejecting values whose length is not a
/// multiple of four.
fn cells_to_u32_list(value: &[u8]) -> Option<Vec<u32>> {
    if !value.len().is_multiple_of(4) {
        return None;
    }
    Some(
        value
            .chunks(4)
            .map(|cell| {
                u32::from_be_bytes([cell[0], cell[1], cell[2], cell[3]])
            })
            .collect(),
    )
}

/// Reads up to two big-endian `u32` cells as a `u64`.
pub const fn cells_to_u64(value: &[u8]) -> Option<u64> {
    match value.len() {
        4 => {
            let cell =
                u32::from_be_bytes([value[0], value[1], value[2], value[3]]);
            Some(cell as u64)
        }
        8 => {
            let high =
                u32::from_be_bytes([value[0], value[1], value[2], value[3]]);
            let low =
                u32::from_be_bytes([value[4], value[5], value[6], value[7]]);
            Some((high as u64) << 32 | low as u64)
        }
        _ => None,
    }
}

/// Fills the node arena and the path index by walking the model.
fn build_nodes(
    model: &DtModel,
    nodes: &mut Vec<NodeInfo>,
    by_path: &mut HashMap<String, NodeId>,
) {
    fn walk(
        node: &DeviceTreeNode,
        parent: Option<NodeId>,
        path: &str,
        nodes: &mut Vec<NodeInfo>,
        by_path: &mut HashMap<String, NodeId>,
    ) {
        let id = NodeId(nodes.len());
        nodes.push(NodeInfo {
            path: path.to_string(),
            name: node.name().to_string(),
            parent,
            children: Vec::new(),
        });
        if let Some(parent) = parent {
            nodes[parent.index()].children.push(id);
        }
        by_path.insert(path.to_string(), id);
        for child in node.children() {
            let child_path = if path.ends_with('/') {
                format!("{path}{}", child.name())
            } else {
                format!("{path}/{}", child.name())
            };
            walk(child, Some(id), &child_path, nodes, by_path);
        }
    }

    walk(&model.root, None, "/", nodes, by_path);
}

/// Collects `phandle` and `linux,phandle` properties into the phandle index.
fn build_phandles(
    model: &DtModel,
    by_path: &HashMap<String, NodeId>,
    by_phandle: &mut HashMap<u32, NodeId>,
) {
    fn walk(
        node: &DeviceTreeNode,
        path: &str,
        by_path: &HashMap<String, NodeId>,
        by_phandle: &mut HashMap<u32, NodeId>,
    ) {
        if let Some(&id) = by_path.get(path) {
            for name in ["phandle", "linux,phandle"] {
                if let Some(prop) = node.property(name) {
                    if let Ok(phandle) = prop.value_as::<u32>() {
                        by_phandle.entry(phandle).or_insert(id);
                    }
                }
            }
        }
        for child in node.children() {
            let child_path = if path.ends_with('/') {
                format!("{path}{}", child.name())
            } else {
                format!("{path}/{}", child.name())
            };
            walk(child, &child_path, by_path, by_phandle);
        }
    }

    walk(&model.root, "/", by_path, by_phandle);
}

/// Collects label to node mappings from the `__symbols__` node.
///
/// `dtc -@` emits each `__symbols__` property value as a NUL-terminated
/// path string pointing at the labeled node, so values are resolved
/// through the path index.
fn build_labels(
    model: &DtModel,
    by_path: &HashMap<String, NodeId>,
    by_label: &mut HashMap<String, NodeId>,
) {
    let Some(symbols) = model.root.child("__symbols__") else {
        return;
    };
    for prop in symbols.properties() {
        if let Ok(path) = prop.value_as::<&str>() {
            if let Some(id) = by_path.get(path) {
                by_label.insert(prop.name().to_string(), *id);
            }
        }
    }
}
