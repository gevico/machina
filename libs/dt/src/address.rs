//! Address parsing and translation.
//!
//! `reg` values are read in bus-local addresses using the parent bus's
//! `#address-cells` and `#size-cells`. Translation walks the `ranges`
//! property of every ancestor bus up to the root.

use crate::error::DtError;
use crate::tree::cells_to_u64;
use crate::tree::DeviceTree;
use crate::tree::NodeId;

/// One `reg` window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RegEntry {
    /// Bus-local start address.
    pub addr: u64,
    /// Window size in bytes.
    pub size: u64,
}

/// Converts a cell count to bytes; `u32` always fits `usize` here.
const fn cell_bytes(cells: u32) -> usize {
    cells as usize * 4
}

impl DeviceTree {
    /// Returns the `reg` windows of a node in bus-local addresses.
    ///
    /// The cell widths come from the parent bus's `#address-cells` (defaulting
    /// to two) and `#size-cells` (defaulting to one) when absent. A parent with
    /// `#size-cells = <0>` gives its children windows of implicit size 0.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::PropertyNotFound`] if the node has no `reg`
    /// property, [`DtError::NodeNotFound`] if the node is the root, and
    /// [`DtError::InvalidValue`] for malformed or too-wide cells.
    pub fn reg(&self, node: NodeId) -> Result<Vec<RegEntry>, DtError> {
        let Some(parent) = self.parent(node)? else {
            let path = self.path(node)?.to_string();
            return Err(DtError::NodeNotFound(path));
        };
        let acells = cell_bytes(self.address_cells(parent));
        let scells = cell_bytes(self.size_cells(parent));
        let raw = self.property(node, "reg")?;
        let entry = acells + scells;
        if acells == 0 || !raw.len().is_multiple_of(entry) {
            return Err(DtError::InvalidValue {
                node: self.path(node)?.to_string(),
                name: String::from("reg"),
                reason: format!(
                    "{} bytes do not form entries of #address-cells={} \
                     #size-cells={}",
                    raw.len(),
                    acells / 4,
                    scells / 4,
                ),
            });
        }
        let node_path = self.path(node)?.to_string();
        raw.chunks(entry)
            .map(|chunk| {
                let addr = cells_to_u64(&chunk[..acells]).ok_or_else(|| {
                    DtError::InvalidValue {
                        node: node_path.clone(),
                        name: String::from("reg"),
                        reason: "address cells exceed two u32".to_string(),
                    }
                })?;
                // A zero-size parent bus encodes no size cells; the
                // window size is implicitly zero.
                let size = if scells == 0 {
                    0
                } else {
                    cells_to_u64(&chunk[acells..]).ok_or_else(|| {
                        DtError::InvalidValue {
                            node: node_path.clone(),
                            name: String::from("reg"),
                            reason: "size cells exceed two u32".to_string(),
                        }
                    })?
                };
                Ok(RegEntry { addr, size })
            })
            .collect()
    }

    /// Translates a bus-local address to the root address space.
    ///
    /// `addr` is an address in the bus the node sits on (the space its `reg`
    /// uses). The `ranges` property of every ancestor bus is applied in turn.
    /// An empty `ranges` property means the child address space is identical
    /// to the parent's; a missing `ranges` on an ancestor makes the address
    /// untranslatable.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::Untranslatable`] when an ancestor bus has no
    /// `ranges` property or the address falls outside all of its windows,
    /// and [`DtError::InvalidValue`] for malformed `ranges` entries.
    pub fn translate_to_root(
        &self,
        node: NodeId,
        addr: u64,
    ) -> Result<u64, DtError> {
        let node_path = self.path(node)?.to_string();
        let mut current = addr;
        let mut level = self.parent(node)?;
        while let Some(id) = level {
            if id == self.root() {
                return Ok(current);
            }
            let level_path = self.path(id)?;
            let Ok(raw) = self.property(id, "ranges") else {
                return Err(DtError::Untranslatable {
                    node: node_path,
                    reason: format!("bus {level_path} has no ranges property"),
                });
            };
            // Empty ranges mean an identity mapping to the parent bus.
            if !raw.is_empty() {
                current =
                    self.translate_through_ranges(id, current, &node_path)?;
            }
            level = self.parent(id)?;
        }
        Ok(current)
    }

    /// Returns the `reg` windows of a node translated to root addresses.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::reg`] and
    /// [`Self::translate_to_root`]; an untranslatable node is reported with
    /// its full path.
    pub fn mmio_ranges(&self, node: NodeId) -> Result<Vec<RegEntry>, DtError> {
        let windows = self.reg(node)?;
        windows
            .iter()
            .map(|window| {
                Ok(RegEntry {
                    addr: self.translate_to_root(node, window.addr)?,
                    size: window.size,
                })
            })
            .collect()
    }

    /// Applies one bus's `ranges` property to an address in its child space.
    fn translate_through_ranges(
        &self,
        bus: NodeId,
        addr: u64,
        origin: &str,
    ) -> Result<u64, DtError> {
        let bus_path = self.path(bus)?.to_string();
        let parent = self
            .parent(bus)?
            .ok_or_else(|| DtError::NodeNotFound(bus_path.clone()))?;
        let child_cells = cell_bytes(self.address_cells(bus));
        let parent_cells = cell_bytes(self.address_cells(parent));
        let size_cells = cell_bytes(self.size_cells(bus));
        let entry = child_cells + parent_cells + size_cells;
        let raw = self.property(bus, "ranges")?;
        if entry == 0 || !raw.len().is_multiple_of(entry) {
            return Err(DtError::InvalidValue {
                node: bus_path,
                name: String::from("ranges"),
                reason: format!(
                    "{} bytes do not form entries of {} cells",
                    raw.len(),
                    entry / 4
                ),
            });
        }
        for chunk in raw.chunks(entry) {
            let child_base =
                cells_to_u64(&chunk[..child_cells]).ok_or_else(|| {
                    DtError::InvalidValue {
                        node: bus_path.clone(),
                        name: String::from("ranges"),
                        reason: "child address exceeds two u32".to_string(),
                    }
                })?;
            let parent_base =
                cells_to_u64(&chunk[child_cells..child_cells + parent_cells])
                    .ok_or_else(|| DtError::InvalidValue {
                    node: bus_path.clone(),
                    name: String::from("ranges"),
                    reason: "parent address exceeds two u32".to_string(),
                })?;
            let size = cells_to_u64(&chunk[child_cells + parent_cells..])
                .ok_or_else(|| DtError::InvalidValue {
                    node: bus_path.clone(),
                    name: String::from("ranges"),
                    reason: "size exceeds two u32".to_string(),
                })?;
            if addr >= child_base && addr - child_base < size {
                return Ok(parent_base + (addr - child_base));
            }
        }
        Err(DtError::Untranslatable {
            node: origin.to_string(),
            reason: format!(
                "address {addr:#x} is outside all ranges of bus {bus_path}"
            ),
        })
    }
}
