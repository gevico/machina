//! Validation of the memory layout of a board devicetree.
//!
//! `-m` can grow a memory range and a board source can declare windows by
//! mistake, so the finished tree is checked: no memory range may overlap
//! another memory range or the `reg` window of a device.

use machina_dt::DeviceTree;
use machina_dt::NodeId;

use crate::error::PlatformError;

/// Compatible strings of non-`memory` nodes that hold guest memory.
const MEMORY_COMPATIBLES: [&str; 2] = ["mmio-sram", "machina,rom"];
/// Reserved regions sit inside RAM by design and are not windows.
const RESERVED_MEMORY: &str = "/reserved-memory";

/// A node that the validation did not take into account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedNode {
    /// Path of the node.
    pub node: String,
    /// Why the node was left out.
    pub reason: String,
}

/// What a successful validation looked at.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ValidationReport {
    /// Number of memory ranges checked.
    pub memory_ranges: usize,
    /// Number of device windows checked.
    pub windows: usize,
    /// Nodes left out: disabled nodes (with their subtrees) and nodes
    /// whose `reg` cannot be translated to root addresses.
    pub skipped: Vec<SkippedNode>,
}

/// One `reg` entry in root addresses, `end` exclusive.
struct Window {
    node: String,
    start: u128,
    end: u128,
}

#[derive(Default)]
struct Layout {
    memory: Vec<Window>,
    devices: Vec<Window>,
    skipped: Vec<SkippedNode>,
}

fn node_err(path: &str, source: machina_dt::DtError) -> PlatformError {
    PlatformError::Devicetree {
        node: path.to_string(),
        source,
    }
}

fn is_memory(tree: &DeviceTree, node: NodeId) -> bool {
    tree.get_str(node, "device_type")
        .is_ok_and(|t| t == "memory")
        || tree
            .compatible(node)
            .iter()
            .any(|c| MEMORY_COMPATIBLES.contains(&c.as_str()))
}

fn skip(layout: &mut Layout, node: &str, reason: String) {
    layout.skipped.push(SkippedNode {
        node: node.to_string(),
        reason,
    });
}

fn collect(
    tree: &DeviceTree,
    node: NodeId,
    layout: &mut Layout,
) -> Result<(), PlatformError> {
    let path = tree.path(node).map_err(|e| node_err("?", e))?.to_string();
    if !tree.is_enabled(node) {
        skip(layout, &path, String::from("disabled"));
        return Ok(());
    }
    if path == RESERVED_MEMORY {
        skip(layout, &path, String::from("reserved memory"));
        return Ok(());
    }
    if node != tree.root() && tree.property(node, "reg").is_ok() {
        let memory = is_memory(tree, node);
        match tree.mmio_ranges(node) {
            Ok(ranges) => {
                for r in ranges.iter().filter(|r| r.size > 0) {
                    let window = Window {
                        node: path.clone(),
                        start: u128::from(r.addr),
                        end: u128::from(r.addr) + u128::from(r.size),
                    };
                    if memory {
                        layout.memory.push(window);
                    } else {
                        layout.devices.push(window);
                    }
                }
            }
            // A memory node that cannot be read would hide a hazard.
            Err(e) if memory => return Err(node_err(&path, e)),
            Err(e) => skip(layout, &path, e.to_string()),
        }
    }
    for child in tree.children(node).map_err(|e| node_err(&path, e))? {
        collect(tree, *child, layout)?;
    }
    Ok(())
}

fn overlap(a: &Window, b: &Window) -> Option<(u128, u128)> {
    let start = a.start.max(b.start);
    let end = a.end.min(b.end);
    (start < end).then_some((start, end))
}

/// Checks that no memory range overlaps another memory range or a device
/// window.
///
/// Memory ranges are the `reg` entries of `device_type = "memory"`,
/// `mmio-sram` and `machina,rom` nodes. Device windows are the `reg`
/// entries of every other enabled node, translated to root addresses.
/// Disabled nodes (and their subtrees), `/reserved-memory` and nodes whose
/// `reg` cannot be translated are skipped and listed in the report; entries
/// of size zero cannot overlap and are ignored.
///
/// # Errors
///
/// Returns [`PlatformError::MemoryOverlap`] naming both nodes and the
/// overlapping address range, and a devicetree error when the `reg` of a
/// memory node cannot be read.
pub fn validate_memory(
    tree: &DeviceTree,
) -> Result<ValidationReport, PlatformError> {
    let mut layout = Layout::default();
    collect(tree, tree.root(), &mut layout)?;
    for (i, mem) in layout.memory.iter().enumerate() {
        let others = layout.memory[i + 1..].iter().chain(&layout.devices);
        for other in others {
            if let Some((start, end)) = overlap(mem, other) {
                return Err(PlatformError::MemoryOverlap {
                    memory: mem.node.clone(),
                    other: other.node.clone(),
                    start: u64::try_from(start).unwrap_or(u64::MAX),
                    end: u64::try_from(end).unwrap_or(u64::MAX),
                });
            }
        }
    }
    Ok(ValidationReport {
        memory_ranges: layout.memory.len(),
        windows: layout.devices.len(),
        skipped: layout.skipped,
    })
}
