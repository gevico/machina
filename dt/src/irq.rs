//! Interrupt specifier resolution.

use crate::error::DtError;
use crate::tree::DeviceTree;
use crate::tree::NodeId;

/// One interrupt specifier and the node providing its controller.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IrqSpec {
    /// The exact node referenced by the interrupt phandle.
    pub controller: NodeId,
    /// The specifier cells following the phandle.
    pub cells: Vec<u32>,
}

impl DeviceTree {
    /// Returns the interrupt specifiers of a node.
    ///
    /// Both `interrupts-extended` and `interrupts` properties are supported.
    /// Plain `interrupts` specifiers use the node's `interrupt-parent`,
    /// inherited from the nearest ancestor when absent. The controller is
    /// the exact node referenced by the phandle.
    ///
    /// Returns an empty vector when the node has neither property. Nodes
    /// whose interrupt specifier is routed through an `interrupt-map` are
    /// rejected, since map resolution is not supported.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::PhandleNotFound`] for dangling phandles,
    /// [`DtError::Unsupported`] for `interrupt-map` routed interrupts,
    /// [`DtError::InvalidValue`] for malformed properties and
    /// [`DtError::NodeNotFound`] when no `interrupt-parent` can be found.
    pub fn interrupts(&self, node: NodeId) -> Result<Vec<IrqSpec>, DtError> {
        let mut specs = Vec::new();
        let node_path = self.path(node)?.to_string();

        if self.property(node, "interrupts-extended").is_ok() {
            let cells = self.get_u32_list(node, "interrupts-extended")?;
            let mut offset = 0;
            while offset < cells.len() {
                let phandle = cells[offset];
                offset += 1;
                let controller = self
                    .node_by_phandle(phandle)
                    .ok_or(DtError::PhandleNotFound(phandle))?;
                self.reject_interrupt_map(node, controller)?;
                let width = usize::try_from(self.interrupt_cells(controller))
                    .unwrap_or(1)
                    .max(1);
                if offset + width > cells.len() {
                    return Err(DtError::InvalidValue {
                        node: node_path,
                        name: String::from("interrupts-extended"),
                        reason: format!(
                            "entry for phandle {phandle:#x} needs {width} \
                             cells"
                        ),
                    });
                }
                specs.push(IrqSpec {
                    controller,
                    cells: cells[offset..offset + width].to_vec(),
                });
                offset += width;
            }
        }

        if self.property(node, "interrupts").is_ok() {
            let controller = self.resolve_interrupt_parent(node)?;
            self.reject_interrupt_map(node, controller)?;
            let cells = self.get_u32_list(node, "interrupts")?;
            specs.push(IrqSpec { controller, cells });
        }

        Ok(specs)
    }

    /// Resolves the interrupt controller for plain `interrupts` specifiers.
    fn resolve_interrupt_parent(
        &self,
        node: NodeId,
    ) -> Result<NodeId, DtError> {
        let node_path = self.path(node)?.to_string();
        let mut level = Some(node);
        while let Some(id) = level {
            if let Ok(phandle) = self.get_u32(id, "interrupt-parent") {
                return self
                    .node_by_phandle(phandle)
                    .ok_or(DtError::PhandleNotFound(phandle));
            }
            level = self.parent(id)?;
        }
        Err(DtError::NodeNotFound(format!(
            "node {node_path} has interrupts but no interrupt-parent"
        )))
    }

    /// Rejects interrupt specifiers routed through an `interrupt-map`.
    fn reject_interrupt_map(
        &self,
        node: NodeId,
        controller: NodeId,
    ) -> Result<(), DtError> {
        let mut level = self.parent(node)?;
        while let Some(id) = level {
            if self.property(id, "interrupt-map").is_ok() {
                let path = self.path(id)?;
                return Err(DtError::Unsupported(format!(
                    "interrupt-map routing via bus {path} is not supported"
                )));
            }
            if id == controller || id == self.root() {
                return Ok(());
            }
            level = self.parent(id)?;
        }
        Ok(())
    }
}
