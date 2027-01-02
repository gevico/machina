//! Devicetree coverage and missing device introspection.
//!
//! Compiles a board, `.dts`, or `.dtb` against the workspace driver registry
//! and produces a structured report of bound devices and unbound nodes so
//! developers and external modeling agents can discover missing peripheral
//! models dynamically at runtime.

use std::path::Path;

use machina_dt::{DeviceTree, NodeId};
use machina_hw_core::dt::plan_build;
use serde::Serialize;

use crate::build::{
    build_devicetree, build_devicetree_from_dtb, build_devicetree_from_dts,
};
use crate::error::PlatformError;
use crate::machine::MachineOptions;
use crate::registry::driver_registry;
use crate::root::{HwRoot, ResolvedTarget};

/// Known transparent container or architectural glue compatibles that are
/// intentionally left without a standalone device driver.
const TRANSPARENT_COMPATIBLES: &[&str] = &[
    "simple-bus",
    "simple-mfd",
    "fixed-partitions",
    "riscv,cpu-intc",
    "loongarch,cpu-interrupt-controller",
    "cpus",
    "cache",
    "operating-points-v2",
];

/// Classification of an unbound devicetree node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnboundKind {
    /// Root board node (`/`).
    Root,
    /// Transparent bus or architectural glue node (e.g. `simple-bus`).
    TransparentBus,
    /// Enabled hardware device node with no registered Machina driver.
    MissingDevice,
}

/// Resolved `reg` address window of a devicetree node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct RegWindowInfo {
    /// Physical address in the root address space (or bus local if no
    /// `ranges` translation exists).
    pub addr: u64,
    /// Window size in bytes.
    pub size: u64,
}

/// A devicetree node successfully matched to a registered [`DtDriver`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BoundNodeInfo {
    /// Full devicetree node path.
    pub path: String,
    /// `compatible` strings on the node.
    pub compatible: Vec<String>,
    /// Description from the matched driver's `DtBinding`.
    pub driver_description: String,
    /// Resolved `reg` windows of the node, if present.
    pub reg: Vec<RegWindowInfo>,
}

/// An enabled devicetree node carrying `compatible` with no matching driver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct UnboundNodeInfo {
    /// Full devicetree node path.
    pub path: String,
    /// `compatible` strings on the node.
    pub compatible: Vec<String>,
    /// Whether this node is the root, a transparent bus, or a missing device.
    pub kind: UnboundKind,
    /// Resolved `reg` windows of the node, if present.
    pub reg: Vec<RegWindowInfo>,
    /// Raw `interrupts` cells, if present.
    pub interrupts: Vec<u32>,
    /// Raw `interrupts-extended` cells, if present.
    pub interrupts_extended: Vec<u32>,
    /// Raw `clocks` cells, if present.
    pub clocks: Vec<u32>,
    /// `clock-frequency` property value in Hz, if present.
    pub clock_frequency: Option<u64>,
    /// All property names present on the node.
    pub properties: Vec<String>,
}

/// Structured devicetree driver coverage report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DtInspection {
    /// Bound nodes in dependency probe order.
    pub bound: Vec<BoundNodeInfo>,
    /// Unbound nodes in tree order.
    pub unbound: Vec<UnboundNodeInfo>,
}

impl DtInspection {
    /// Returns every unbound node classified as [`UnboundKind::MissingDevice`].
    pub fn missing_devices(&self) -> impl Iterator<Item = &UnboundNodeInfo> {
        self.unbound
            .iter()
            .filter(|node| node.kind == UnboundKind::MissingDevice)
    }
}

fn collect_reg_windows(tree: &DeviceTree, node: NodeId) -> Vec<RegWindowInfo> {
    let Ok(entries) = tree.reg(node) else {
        return Vec::new();
    };
    entries
        .into_iter()
        .map(|entry| {
            let addr = tree
                .translate_to_root(node, entry.addr)
                .unwrap_or(entry.addr);
            RegWindowInfo {
                addr,
                size: entry.size,
            }
        })
        .collect()
}

fn classify_unbound(
    tree: &DeviceTree,
    node: NodeId,
    compatible: &[String],
) -> UnboundKind {
    if node == tree.root() {
        return UnboundKind::Root;
    }
    if compatible
        .iter()
        .all(|c| TRANSPARENT_COMPATIBLES.contains(&c.as_str()))
    {
        return UnboundKind::TransparentBus;
    }
    UnboundKind::MissingDevice
}

/// Inspects `tree` against the full workspace [`driver_registry`].
///
/// # Errors
///
/// Returns [`PlatformError::Registry`] or [`PlatformError::Driver`] if
/// driver registration or build planning fails.
pub fn inspect_devicetree(
    tree: &DeviceTree,
) -> Result<DtInspection, PlatformError> {
    let registry = driver_registry()
        .map_err(|source| PlatformError::Registry { source })?;
    let plan = plan_build(tree, &registry).map_err(|source| {
        PlatformError::Driver {
            board: "<devicetree>".to_string(),
            phase: "plan",
            source,
        }
    })?;

    let mut bound = Vec::with_capacity(plan.order.len());
    for (node, driver) in plan.order {
        let path = tree.path(node).unwrap_or("").to_string();
        bound.push(BoundNodeInfo {
            path,
            compatible: tree.compatible(node),
            driver_description: driver.binding().description.to_string(),
            reg: collect_reg_windows(tree, node),
        });
    }

    let mut unbound = Vec::with_capacity(plan.unbound.len());
    for node in plan.unbound {
        let path = tree.path(node).unwrap_or("").to_string();
        let compatible = tree.compatible(node);
        let kind = classify_unbound(tree, node, &compatible);
        let clock_frequency = tree
            .get_u32(node, "clock-frequency")
            .map(u64::from)
            .or_else(|_| tree.get_u64(node, "clock-frequency"))
            .ok();
        let properties = tree
            .property_names(node)
            .map(|names| names.into_iter().map(str::to_string).collect())
            .unwrap_or_default();
        unbound.push(UnboundNodeInfo {
            path,
            compatible,
            kind,
            reg: collect_reg_windows(tree, node),
            interrupts: tree
                .get_u32_list(node, "interrupts")
                .unwrap_or_default(),
            interrupts_extended: tree
                .get_u32_list(node, "interrupts-extended")
                .unwrap_or_default(),
            clocks: tree.get_u32_list(node, "clocks").unwrap_or_default(),
            clock_frequency,
            properties,
        });
    }

    Ok(DtInspection { bound, unbound })
}

/// Compiles a catalog board target and inspects its driver coverage.
///
/// # Errors
///
/// Returns errors from devicetree compilation or [`inspect_devicetree`].
pub fn inspect_board(
    root: &HwRoot,
    target: &ResolvedTarget,
    options: &MachineOptions,
) -> Result<DtInspection, PlatformError> {
    let snippets: Vec<&str> =
        options.snippets.iter().map(String::as_str).collect();
    let tree = build_devicetree(
        root,
        target,
        &snippets,
        &options.overlays,
        &options.fixups,
    )?;
    inspect_devicetree(&tree)
}

/// Compiles a standalone `.dts` file and inspects its driver coverage.
///
/// # Errors
///
/// Returns errors from devicetree compilation or [`inspect_devicetree`].
pub fn inspect_dts(
    dts_path: &Path,
    root: Option<&HwRoot>,
    options: &MachineOptions,
) -> Result<DtInspection, PlatformError> {
    let snippets: Vec<&str> =
        options.snippets.iter().map(String::as_str).collect();
    let tree = build_devicetree_from_dts(
        dts_path,
        root,
        &snippets,
        &options.overlays,
        &options.fixups,
    )?;
    inspect_devicetree(&tree)
}

/// Loads a `.dtb` file and inspects its driver coverage.
///
/// # Errors
///
/// Returns errors from devicetree loading or [`inspect_devicetree`].
pub fn inspect_dtb(
    dtb_path: &Path,
    options: &MachineOptions,
) -> Result<DtInspection, PlatformError> {
    let snippets: Vec<&str> =
        options.snippets.iter().map(String::as_str).collect();
    let tree = build_devicetree_from_dtb(
        dtb_path,
        &snippets,
        &options.overlays,
        &options.fixups,
    )?;
    inspect_devicetree(&tree)
}
