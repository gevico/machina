//! Build orchestration for devicetree-driven devices.
//!
//! [`DtBuild::probe_all`] plans the build order with [`plan_build`],
//! validates every planned node against its driver's binding, and
//! probes it into a [`DtInstance`]. [`DtBuild::connect_all`] then runs
//! the connect phase over every instance, and
//! [`DtBuild::post_build_all`] runs the post-build phase once the
//! whole machine is linked.

use std::sync::Arc;

use machina_dt::{DeviceTree, NodeId};
use machina_memory::address_space::AddressSpace;

use super::{
    plan_build, validate, BuildPlan, BusMap, DriverRegistry, DtBackends,
    DtConnectCtx, DtError, DtInstance, DtPostBuildCtx, DtProbeCtx,
    IrqDomainMap,
};
use crate::bus::SysBus;
use crate::clock::ClockRegistry;

/// The planned and probed devices of one device tree.
///
/// Holds the tree the instances were instantiated from, the build plan
/// they were probed in, the probed instances themselves, and the
/// interrupt domains the controllers registered during probe.
pub struct DtBuild<'t> {
    /// Tree the instances were instantiated from.
    tree: &'t DeviceTree,
    /// The build plan the instances were probed in.
    plan: BuildPlan,
    /// Probed instances, in plan order.
    instances: Vec<DtInstance>,
    /// Interrupt domains registered during probe, keyed by controller
    /// node.
    irq_domains: IrqDomainMap,
    /// Child buses registered during probe, keyed by controller node.
    buses: BusMap,
    /// Shared clock registry populated during probe.
    clocks: Arc<ClockRegistry>,
}

impl<'t> DtBuild<'t> {
    /// Plans the tree, then validates and probes every bound node.
    ///
    /// Nodes are probed in [`plan_build`] order, so each device is
    /// probed after everything it depends on, and drivers may claim
    /// resources such as MMIO windows and interrupt domains while
    /// probing.
    ///
    /// # Errors
    ///
    /// Propagates [`plan_build`] errors, the [`validate`] errors of
    /// nodes that fail their binding, and the errors of each driver's
    /// probe.
    pub fn probe_all(
        tree: &'t DeviceTree,
        registry: &DriverRegistry,
        sysbus: &mut SysBus,
        backends: &dyn DtBackends,
    ) -> Result<Self, DtError> {
        let plan = plan_build(tree, registry)?;
        let mut irq_domains = IrqDomainMap::new();
        let mut buses = BusMap::new();
        let clocks = backends.clocks().unwrap_or_default();
        let mut instances = Vec::new();
        for (node, driver) in &plan.order {
            validate(driver.binding(), tree, *node)?;
            let mut ctx = DtProbeCtx::new(
                tree,
                *node,
                sysbus,
                &mut irq_domains,
                backends,
            )
            .with_instances(&instances)
            .with_buses(&mut buses)
            .with_clocks(Arc::clone(&clocks));
            instances.push(driver.probe(&mut ctx)?);
        }
        Ok(Self {
            tree,
            plan,
            instances,
            irq_domains,
            buses,
            clocks,
        })
    }

    /// Runs the connect phase of every instance, in plan order.
    ///
    /// # Errors
    ///
    /// Propagates the errors of each device's connect, stopping at the
    /// first failing device.
    pub fn connect_all(&self, sysbus: &mut SysBus) -> Result<(), DtError> {
        for instance in &self.instances {
            let mut ctx = DtConnectCtx::new(
                self.tree,
                instance.node,
                sysbus,
                &self.irq_domains,
            );
            instance.device.connect(&mut ctx)?;
        }
        Ok(())
    }

    /// Runs the post-build phase of every instance, in plan order.
    ///
    /// Call this once every device of the machine is built, so devices
    /// can finalize wiring against the full address space.
    ///
    /// # Errors
    ///
    /// Propagates the errors of each device's post-build, stopping at
    /// the first failing device.
    pub fn post_build_all(
        &self,
        sysbus: &mut SysBus,
        address_space: &mut AddressSpace,
    ) -> Result<(), DtError> {
        let is_memory_node = |node: NodeId| {
            self.tree
                .get_str(node, "device_type")
                .is_ok_and(|t| t == "memory")
                || self
                    .tree
                    .compatible(node)
                    .iter()
                    .any(|c| c == "mmio-sram" || c == "machina,rom")
        };
        // Map memory/SRAM/ROM windows first so DMA-capable devices (such as
        // virtio-mmio) always observe guest RAM via `ctx.dma_view()` even when
        // `/memory` appears after `/soc` in the devicetree.
        for pass in [true, false] {
            for instance in &self.instances {
                if is_memory_node(instance.node) != pass {
                    continue;
                }
                let mut ctx = DtPostBuildCtx::new(
                    self.tree,
                    instance.node,
                    sysbus,
                    address_space,
                );
                instance.device.post_build(&mut ctx)?;
            }
        }
        Ok(())
    }

    /// Returns the build plan the instances were probed in.
    #[must_use]
    pub fn plan(&self) -> &BuildPlan {
        &self.plan
    }

    /// Returns the probed instances, in plan order.
    #[must_use]
    pub fn instances(&self) -> &[DtInstance] {
        &self.instances
    }

    /// Returns the interrupt domains registered during probe, keyed by
    /// the controller node they serve.
    #[must_use]
    pub fn irq_domains(&self) -> &IrqDomainMap {
        &self.irq_domains
    }

    /// Returns the child bus registered by `node` as `Arc<T>`, if any.
    #[must_use]
    pub fn bus<T: Send + Sync + std::any::Any>(
        &self,
        node: NodeId,
    ) -> Option<Arc<T>> {
        self.buses
            .get(&node)
            .and_then(|bus| Arc::clone(bus).downcast::<T>().ok())
    }

    /// Returns the shared clock registry populated during probe.
    #[must_use]
    pub fn clocks(&self) -> &Arc<ClockRegistry> {
        &self.clocks
    }
}
