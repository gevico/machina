//! Command-line fixups applied to the devicetree before instantiation.
//!
//! The devicetree stays the single description of the machine: `-smp`,
//! `-m` and the drive/netdev backends edit it here, and devices are only
//! built from the edited tree.

use std::collections::BTreeSet;

use machina_dt::DeviceTree;
use machina_dt::DtError;
use machina_dt::NodeId;
use machina_dt::PropValue;

use crate::error::PlatformError;
use crate::model::BoardFile;

/// Memory nodes carrying this property may be resized with `-m`.
const RESIZABLE: &str = "machina,resizable";
/// Property naming the drive index a node needs a backend for.
const DRIVE: &str = "machina,drive";
/// Property naming the netdev index a node needs a backend for.
const NETDEV: &str = "machina,netdev";

/// CPUs kept enabled when `-smp` is absent. A board source describes its
/// whole CPU complement and a plain run starts a single CPU.
const DEFAULT_SMP: u32 = 1;

/// Command-line options that edit the devicetree.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CliFixups {
    /// `-smp N`: number of CPUs to keep enabled; one CPU when absent.
    pub smp: Option<u32>,
    /// `-m SIZE`: RAM size in bytes.
    pub memory_size: Option<u64>,
    /// `-cpu MODEL`: optional CPU model override (`machina,cpu-model`).
    pub cpu_model: Option<String>,
    /// Indices of `machina,drive` that have a backend.
    pub drives: BTreeSet<u32>,
    /// Indices of `machina,netdev` that have a backend.
    pub netdevs: BTreeSet<u32>,
}

fn dt_err(tree: &DeviceTree, node: NodeId, source: DtError) -> PlatformError {
    let node = tree
        .path(node)
        .map_or_else(|_| String::from("?"), str::to_string);
    PlatformError::Devicetree { node, source }
}

fn node_err(path: &str, source: DtError) -> PlatformError {
    PlatformError::Devicetree {
        node: path.to_string(),
        source,
    }
}

/// Applies the command-line options to the devicetree.
///
/// The steps run in a fixed order: `-smp`, then `-m`, then the backends of
/// `machina,drive` and `machina,netdev` nodes. An absent `-smp` keeps a
/// single CPU enabled in a tree that has `/cpus`. Applying the same fixups a second time leaves the
/// tree unchanged.
///
/// # Errors
///
/// Returns an error naming the option value or the node path when `-smp`
/// exceeds the CPUs the `machina.smp` rule of the board scales, when `-m`
/// conflicts with a fixed memory node, or when the tree cannot be edited.
pub fn apply(
    tree: &mut DeviceTree,
    board: &BoardFile,
    fixups: &CliFixups,
) -> Result<(), PlatformError> {
    // The default only trims a tree that has CPUs; an explicit `-smp`
    // against a tree without `/cpus` stays an error.
    let has_cpus = tree.node_by_path("/cpus").is_some();
    if let Some(smp) = fixups.smp.or(has_cpus.then_some(DEFAULT_SMP)) {
        apply_smp(tree, board, smp)?;
    }
    if let Some(size) = fixups.memory_size {
        apply_memory(tree, size)?;
    }
    if let Some(ref model) = fixups.cpu_model {
        apply_cpu_model(tree, model)?;
    }
    apply_backends(tree, fixups)
}

fn apply_cpu_model(
    tree: &mut DeviceTree,
    model: &str,
) -> Result<(), PlatformError> {
    let parsed_rv =
        machina_guest_riscv::riscv::cpu_model::RiscvCpuModel::from_name(model);
    let cpus = tree.node_by_path("/cpus").ok_or(PlatformError::NoCpus)?;
    let children = tree
        .children(cpus)
        .map_err(|e| dt_err(tree, cpus, e))?
        .to_vec();
    for child in children {
        let name = tree.name(child).map_err(|e| dt_err(tree, child, e))?;
        if !name.starts_with("cpu@") {
            continue;
        }
        let disabled =
            tree.get_str(child, "status").is_ok_and(|s| s == "disabled");
        if !disabled {
            tree.set_prop(
                child,
                "machina,cpu-model",
                PropValue::Str(model.to_string()),
            )
            .map_err(|e| dt_err(tree, child, e))?;
            if let Some(rv_model) = parsed_rv {
                if tree.get_str(child, "riscv,isa").is_ok() {
                    tree.set_prop(
                        child,
                        "riscv,isa",
                        PropValue::Str(rv_model.dt_isa_string().to_string()),
                    )
                    .map_err(|e| dt_err(tree, child, e))?;
                    tree.set_prop(
                        child,
                        "mmu-type",
                        PropValue::Str(rv_model.dt_mmu_type().to_string()),
                    )
                    .map_err(|e| dt_err(tree, child, e))?;
                }
            }
        }
    }
    Ok(())
}

fn apply_smp(
    tree: &mut DeviceTree,
    board: &BoardFile,
    smp: u32,
) -> Result<(), PlatformError> {
    let rule = board
        .machina
        .as_ref()
        .and_then(|m| m.smp.as_ref())
        .cloned()
        .unwrap_or_default();
    let invalid = |reason: String| PlatformError::InvalidSmpRule {
        board: board.board.name.clone(),
        reason,
    };
    if rule.max == Some(0) {
        return Err(invalid(String::from("max must be at least 1")));
    }
    if smp == 0 {
        return Err(PlatformError::SmpZero);
    }
    let cpus = tree.node_by_path("/cpus").ok_or(PlatformError::NoCpus)?;
    // The CPUs `-smp` scales, in devicetree order: the named cluster, or
    // every CPU of the tree when the board names none.
    let mut cpu_nodes = Vec::new();
    if let Some(cluster) = &rule.cluster {
        let path = format!("/cpus/cpu-map/{cluster}");
        let node = tree.node_by_path(&path).ok_or_else(|| {
            invalid(format!("cluster '{cluster}' is not in /cpus/cpu-map"))
        })?;
        cluster_cpus(tree, node, &mut cpu_nodes)?;
    } else {
        for child in tree.children(cpus).map_err(|e| dt_err(tree, cpus, e))? {
            let name =
                tree.name(*child).map_err(|e| dt_err(tree, *child, e))?;
            if name.starts_with("cpu@") {
                cpu_nodes.push(*child);
            }
        }
    }
    let limit = rule
        .max
        .map_or(usize::MAX, |m| usize::try_from(m).unwrap_or(usize::MAX));
    let available = cpu_nodes.len().min(limit);
    let keep = usize::try_from(smp).unwrap_or(usize::MAX);
    if keep > available {
        return Err(PlatformError::SmpTooLarge {
            requested: smp,
            available,
        });
    }
    let mut disabled = BTreeSet::new();
    for cpu in &cpu_nodes[keep..] {
        tree.set_status(*cpu, "disabled")
            .map_err(|e| dt_err(tree, *cpu, e))?;
        let path = tree.path(*cpu).map_err(|e| dt_err(tree, *cpu, e))?;
        disabled.insert(path.to_string());
    }
    if disabled.is_empty() {
        return Ok(());
    }
    prune_cpu_map(tree, &disabled)
}

/// Returns the CPU node a `cpu-map` core entry points at.
fn core_cpu(tree: &DeviceTree, core: NodeId) -> Result<NodeId, PlatformError> {
    let path = tree.path(core).map_err(|e| dt_err(tree, core, e))?;
    let phandle = tree.get_u32(core, "cpu").map_err(|e| node_err(path, e))?;
    tree.node_by_phandle(phandle)
        .ok_or_else(|| node_err(path, DtError::PhandleNotFound(phandle)))
}

/// Appends the CPUs of a `cpu-map` cluster in devicetree order.
fn cluster_cpus(
    tree: &DeviceTree,
    node: NodeId,
    out: &mut Vec<NodeId>,
) -> Result<(), PlatformError> {
    if tree.property(node, "cpu").is_ok() {
        out.push(core_cpu(tree, node)?);
        return Ok(());
    }
    for child in tree.children(node).map_err(|e| dt_err(tree, node, e))? {
        cluster_cpus(tree, *child, out)?;
    }
    Ok(())
}

/// Removes every `cpu-map` entry that names a disabled CPU, together with
/// the clusters and cores that end up empty.
fn prune_cpu_map(
    tree: &mut DeviceTree,
    disabled: &BTreeSet<String>,
) -> Result<(), PlatformError> {
    let Some(map) = tree.node_by_path("/cpus/cpu-map") else {
        return Ok(());
    };
    let mut doomed = Vec::new();
    let map_path = tree.path(map).map_err(|e| dt_err(tree, map, e))?;
    let map_path = map_path.to_string();
    let children = tree
        .children(map)
        .map_err(|e| node_err(&map_path, e))?
        .to_vec();
    for child in children {
        if map_entry_dead(tree, child, disabled, &mut doomed)? {
            let path = tree.path(child).map_err(|e| dt_err(tree, child, e))?;
            doomed.push(path.to_string());
        }
    }
    for path in doomed {
        let node = tree.node_by_path(&path).ok_or_else(|| {
            node_err(&path, DtError::NodeNotFound(path.clone()))
        })?;
        tree.remove_node(node).map_err(|e| node_err(&path, e))?;
    }
    Ok(())
}

/// Returns true when the whole entry can go. Children of an entry that
/// survives are queued in `doomed` on their own.
fn map_entry_dead(
    tree: &DeviceTree,
    node: NodeId,
    disabled: &BTreeSet<String>,
    doomed: &mut Vec<String>,
) -> Result<bool, PlatformError> {
    let path = tree.path(node).map_err(|e| dt_err(tree, node, e))?;
    if tree.property(node, "cpu").is_ok() {
        let target = core_cpu(tree, node)?;
        let target = tree.path(target).map_err(|e| node_err(path, e))?;
        return Ok(disabled.contains(target));
    }
    let children = tree.children(node).map_err(|e| node_err(path, e))?;
    let mut dead = Vec::new();
    for child in children {
        dead.push(map_entry_dead(tree, *child, disabled, doomed)?);
    }
    if !dead.is_empty() && dead.iter().all(|d| *d) {
        return Ok(true);
    }
    for (child, dead) in children.iter().zip(dead) {
        if dead {
            let path =
                tree.path(*child).map_err(|e| dt_err(tree, *child, e))?;
            doomed.push(path.to_string());
        }
    }
    Ok(false)
}

fn memory_nodes(tree: &DeviceTree) -> Result<Vec<NodeId>, PlatformError> {
    let root = tree.root();
    let mut nodes = Vec::new();
    for child in tree.children(root).map_err(|e| dt_err(tree, root, e))? {
        if tree
            .get_str(*child, "device_type")
            .is_ok_and(|t| t == "memory")
        {
            nodes.push(*child);
        }
    }
    Ok(nodes)
}

/// Builds the error for a memory node that `-m` may not resize.
fn not_resizable(tree: &DeviceTree, node: NodeId, size: u64) -> PlatformError {
    let path = tree
        .path(node)
        .map_or_else(|_| String::from("?"), str::to_string);
    match tree.reg(node) {
        Ok(regs) if !regs.is_empty() => PlatformError::MemoryNotResizable {
            node: path,
            tree_size: regs.iter().fold(0, |t, r| t.saturating_add(r.size)),
            requested: size,
        },
        Ok(_) => node_err(
            &path,
            DtError::PropertyNotFound {
                node: path.clone(),
                name: String::from("reg"),
            },
        ),
        Err(e) => node_err(&path, e),
    }
}

/// `-m` sets the total RAM across all `reg` ranges: the last range is
/// resized, the ranges before it keep their size, and a `-m` that leaves
/// the last range empty is an error.
fn apply_memory(tree: &mut DeviceTree, size: u64) -> Result<(), PlatformError> {
    let nodes = memory_nodes(tree)?;
    if nodes.is_empty() {
        return Err(PlatformError::NoMemory { requested: size });
    }
    // Only a node marked resizable takes the size. A tree without one has
    // fixed memory: `-m` may repeat its size but must not change it.
    let Some(target) =
        nodes.iter().copied().find(|n| tree.get_bool(*n, RESIZABLE))
    else {
        return match not_resizable(tree, nodes[0], size) {
            PlatformError::MemoryNotResizable { tree_size, .. }
                if tree_size == size =>
            {
                Ok(())
            }
            err => Err(err),
        };
    };
    let path = tree
        .path(target)
        .map_err(|e| dt_err(tree, target, e))?
        .to_string();
    let regs = tree.reg(target).map_err(|e| node_err(&path, e))?;
    let overflow = || PlatformError::MemorySizeOverflow {
        node: path.clone(),
        requested: size,
    };
    let (last, before) = regs.split_last().ok_or_else(|| {
        node_err(
            &path,
            DtError::PropertyNotFound {
                node: path.clone(),
                name: String::from("reg"),
            },
        )
    })?;
    // `-m` is the total RAM: the ranges before the last one are fixed
    // windows around devices, and the last range takes the remainder.
    let fixed = before
        .iter()
        .try_fold(0u64, |t, r| t.checked_add(r.size))
        .ok_or_else(overflow)?;
    if fixed.checked_add(last.size) == Some(size) {
        return Ok(());
    }
    let last_size = match size.checked_sub(fixed) {
        Some(rest) if rest > 0 => rest,
        _ => {
            return Err(PlatformError::MemoryTooSmall {
                node: path,
                requested: size,
                fixed,
            });
        }
    };
    let parent = tree
        .parent(target)
        .map_err(|e| node_err(&path, e))?
        .unwrap_or_else(|| tree.root());
    let acells = tree.address_cells(parent);
    let scells = tree.size_cells(parent);
    let mut cells = Vec::new();
    for entry in &regs {
        let entry_size = if std::ptr::eq(entry, last) {
            last_size
        } else {
            entry.size
        };
        push_cells(&mut cells, entry.addr, acells).ok_or_else(overflow)?;
        push_cells(&mut cells, entry_size, scells).ok_or_else(overflow)?;
    }
    tree.set_prop(target, "reg", PropValue::U32List(cells))
        .map_err(|e| node_err(&path, e))
}

/// Appends `value` as `width` big-endian cells; `None` if it does not fit.
fn push_cells(cells: &mut Vec<u32>, value: u64, width: u32) -> Option<()> {
    match width {
        0 => (value == 0).then_some(()),
        1 => {
            cells.push(u32::try_from(value).ok()?);
            Some(())
        }
        2 => {
            cells.push(u32::try_from(value >> 32).ok()?);
            cells.push(u32::try_from(value & 0xffff_ffff).ok()?);
            Some(())
        }
        _ => None,
    }
}

fn collect_backend_nodes(
    tree: &DeviceTree,
    node: NodeId,
    out: &mut Vec<NodeId>,
) -> Result<(), PlatformError> {
    if tree.property(node, DRIVE).is_ok() || tree.property(node, NETDEV).is_ok()
    {
        out.push(node);
    }
    for child in tree.children(node).map_err(|e| dt_err(tree, node, e))? {
        collect_backend_nodes(tree, *child, out)?;
    }
    Ok(())
}

/// Removable-media controllers remain enabled even when no `-drive` image is
/// inserted into their card slot.
fn has_removable_drive_slot(tree: &DeviceTree, node: NodeId) -> bool {
    tree.compatible(node).iter().any(|c| {
        matches!(
            c.as_str(),
            "snps,dwcmshc-sdhci" | "arm,pl181" | "mmc-spi-slot"
        )
    })
}

fn apply_backends(
    tree: &mut DeviceTree,
    fixups: &CliFixups,
) -> Result<(), PlatformError> {
    let mut nodes = Vec::new();
    collect_backend_nodes(tree, tree.root(), &mut nodes)?;
    for node in nodes {
        let mut missing = false;
        for (prop, present) in
            [(DRIVE, &fixups.drives), (NETDEV, &fixups.netdevs)]
        {
            if tree.property(node, prop).is_err() {
                continue;
            }
            if prop == DRIVE && has_removable_drive_slot(tree, node) {
                continue;
            }
            let index = tree
                .get_u32(node, prop)
                .map_err(|e| dt_err(tree, node, e))?;
            missing |= !present.contains(&index);
        }
        if missing {
            tree.set_status(node, "disabled")
                .map_err(|e| dt_err(tree, node, e))?;
        }
    }
    Ok(())
}
