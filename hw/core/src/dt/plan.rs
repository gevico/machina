//! Build planning for devicetree-driven devices.
//!
//! [`plan_build`] walks the tree in tree order, binds every enabled node
//! offering a `compatible` string or a claimed `device_type` to a
//! registered driver, and orders the
//! bound nodes so each device is built after everything it depends on: its
//! nearest bound ancestor, the phandles named by its binding's
//! `phandle_deps`, and the interrupt controllers serving its `interrupts`
//! specifiers.

use std::collections::HashMap;
use std::collections::HashSet;

use machina_dt::DeviceTree;
use machina_dt::NodeId;

use super::DriverRegistry;
use super::DtDriver;
use super::DtError;

/// The devices to build and the nodes left without a driver.
pub struct BuildPlan {
    /// Bound nodes with their drivers, in dependency order.
    pub order: Vec<(NodeId, &'static dyn DtDriver)>,
    /// Enabled nodes offering a `compatible` string but no registered
    /// driver, in tree order.
    pub unbound: Vec<NodeId>,
}

impl std::fmt::Debug for BuildPlan {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BuildPlan")
            .field("order", &self.order.len())
            .field("unbound", &self.unbound)
            .finish()
    }
}

/// Plans the build order of every bound device in the tree.
///
/// Nodes are visited in tree order; a disabled node and its whole subtree
/// are skipped. A node matching a registered driver, by `compatible`
/// string or else by `device_type`, is bound; a node with a `compatible`
/// string but no driver lands in [`BuildPlan::unbound`] while its children
/// stay visible, so bus nodes such as `simple-bus` remain transparent. A
/// node without `compatible` and without a `device_type` driver, such as
/// `/cpus`, is neither bound nor unbound.
///
/// The dependencies of a bound node are its nearest bound ancestor, every
/// phandle named by a `phandle_deps` property of its binding, and the
/// interrupt controllers of its `interrupts` specifiers, where a controller
/// without a driver is served by its nearest bound ancestor.
///
/// # Errors
///
/// Returns [`DtError::Bus`] when a node's binding declares `on_bus`
/// and its parent does not provide that bus,
/// [`DtError::InvalidProperty`] when a `phandle_deps` property
/// holds a phandle that does not resolve, and
/// [`DtError::DependencyCycle`] when nodes remain after the stable
/// topological sort.
pub fn plan_build(
    tree: &DeviceTree,
    registry: &DriverRegistry,
) -> Result<BuildPlan, DtError> {
    let mut bound = Vec::new();
    let mut unbound = Vec::new();
    collect(tree, registry, tree.root(), &mut bound, &mut unbound)?;

    let bound_set: HashSet<NodeId> =
        bound.iter().map(|(node, _)| *node).collect();
    let bound_drivers: HashMap<NodeId, &'static dyn DtDriver> =
        bound.iter().copied().collect();
    for &(node, driver) in &bound {
        check_on_bus(tree, node, driver, &bound_drivers)?;
    }
    let mut deps: HashMap<NodeId, HashSet<NodeId>> = HashMap::new();
    for &(node, driver) in &bound {
        let node_deps = node_dependencies(tree, node, driver, &bound_set)?;
        deps.insert(node, node_deps);
    }

    let mut order: Vec<(NodeId, &'static dyn DtDriver)> = Vec::new();
    let mut emitted: HashSet<NodeId> = HashSet::new();
    while order.len() < bound.len() {
        // Stable Kahn step: ready fixed clock providers probe before other
        // ready nodes; within each group preserve tree order.
        let pick = bound
            .iter()
            .position(|(node, driver)| {
                !emitted.contains(node)
                    && driver.binding().compatible.contains(&"fixed-clock")
                    && deps[node].iter().all(|dep| emitted.contains(dep))
            })
            .or_else(|| {
                bound.iter().position(|(node, _)| {
                    !emitted.contains(node)
                        && deps[node].iter().all(|dep| emitted.contains(dep))
                })
            });
        let Some(index) = pick else {
            let mut nodes = Vec::new();
            for (node, _) in &bound {
                if !emitted.contains(node) {
                    nodes.push(tree.path(*node)?.to_string());
                }
            }
            nodes.sort();
            return Err(DtError::DependencyCycle { nodes });
        };
        let (node, driver) = bound[index];
        order.push((node, driver));
        emitted.insert(node);
    }

    Ok(BuildPlan { order, unbound })
}

fn collect(
    tree: &DeviceTree,
    registry: &DriverRegistry,
    node: NodeId,
    bound: &mut Vec<(NodeId, &'static dyn DtDriver)>,
    unbound: &mut Vec<NodeId>,
) -> Result<(), DtError> {
    if !tree.is_enabled(node) {
        return Ok(());
    }
    match registry.find(tree, node) {
        Some(driver) => bound.push((node, driver)),
        None if !tree.compatible(node).is_empty() => unbound.push(node),
        None => {}
    }
    for &child in tree.children(node)? {
        collect(tree, registry, child, bound, unbound)?;
    }
    Ok(())
}

fn node_dependencies(
    tree: &DeviceTree,
    node: NodeId,
    driver: &'static dyn DtDriver,
    bound: &HashSet<NodeId>,
) -> Result<HashSet<NodeId>, DtError> {
    let path = tree.path(node)?.to_string();
    let mut deps = HashSet::new();

    if let Some(ancestor) = nearest_bound_ancestor(tree, bound, node)? {
        deps.insert(ancestor);
    }

    for prop in driver.binding().phandle_deps {
        // An absent property is no dependency; whether it is required is
        // up to the binding check.
        if tree.property(node, prop).is_err() {
            continue;
        }
        let cells = tree.get_u32_list(node, prop).map_err(|err| {
            DtError::InvalidProperty {
                node: path.clone(),
                prop: (*prop).to_string(),
                reason: err.to_string(),
            }
        })?;
        for phandle in cells {
            match tree.node_by_phandle(phandle) {
                Some(target) => {
                    if bound.contains(&target) && target != node {
                        deps.insert(target);
                    }
                }
                None => {
                    return Err(DtError::InvalidProperty {
                        node: path.clone(),
                        prop: (*prop).to_string(),
                        reason: format!(
                            "phandle {phandle:#x} does not resolve"
                        ),
                    });
                }
            }
        }
    }

    let specs = tree
        .interrupts(node)
        .map_err(|err| DtError::from_tree(&path, "interrupts", err))?;
    for spec in specs {
        let controller = if bound.contains(&spec.controller) {
            Some(spec.controller)
        } else {
            nearest_bound_ancestor(tree, bound, spec.controller)?
        };
        if let Some(controller) = controller {
            if controller != node {
                deps.insert(controller);
            }
        }
    }

    if tree.property(node, "clocks").is_ok() {
        let cells = tree.get_u32_list(node, "clocks").map_err(|err| {
            DtError::InvalidProperty {
                node: path.clone(),
                prop: String::from("clocks"),
                reason: err.to_string(),
            }
        })?;
        let mut cursor = 0;
        while cursor < cells.len() {
            let phandle = cells[cursor];
            cursor += 1;
            let Some(target) = tree.node_by_phandle(phandle) else {
                break;
            };
            let clock_cells =
                tree.get_u32(target, "#clock-cells").unwrap_or(0) as usize;
            cursor = cursor.saturating_add(clock_cells);
            let provider = if bound.contains(&target) {
                Some(target)
            } else {
                nearest_bound_ancestor(tree, bound, target)?
            };
            if let Some(provider) = provider {
                if provider != node {
                    deps.insert(provider);
                }
            }
        }
    }

    Ok(deps)
}

fn check_on_bus(
    tree: &DeviceTree,
    node: NodeId,
    driver: &'static dyn DtDriver,
    bound: &HashMap<NodeId, &'static dyn DtDriver>,
) -> Result<(), DtError> {
    let Some(expected) = driver.binding().on_bus else {
        return Ok(());
    };
    let path = tree.path(node)?.to_string();
    let Some(parent) = tree.parent(node)? else {
        return Err(DtError::Bus {
            node: path,
            reason: format!(
                "requires parent bus '{expected}', but node has no parent"
            ),
        });
    };
    let parent_path = tree.path(parent)?;
    match bound.get(&parent) {
        Some(parent_driver)
            if parent_driver.binding().provides_bus == Some(expected) =>
        {
            Ok(())
        }
        Some(parent_driver) => match parent_driver.binding().provides_bus {
            Some(actual) => Err(DtError::Bus {
                node: path,
                reason: format!(
                    "requires parent bus '{expected}', but parent \
                     {parent_path} provides '{actual}'"
                ),
            }),
            None => Err(DtError::Bus {
                node: path,
                reason: format!(
                    "requires parent bus '{expected}', but parent \
                     {parent_path} provides no bus"
                ),
            }),
        },
        None => Err(DtError::Bus {
            node: path,
            reason: format!(
                "requires parent bus '{expected}', but parent {parent_path} \
                 has no bus driver"
            ),
        }),
    }
}

fn nearest_bound_ancestor(
    tree: &DeviceTree,
    bound: &HashSet<NodeId>,
    node: NodeId,
) -> Result<Option<NodeId>, DtError> {
    let mut level = tree.parent(node)?;
    while let Some(id) = level {
        if bound.contains(&id) {
            return Ok(Some(id));
        }
        level = tree.parent(id)?;
    }
    Ok(None)
}
