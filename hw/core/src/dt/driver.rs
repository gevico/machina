//! Driver and device traits of the devicetree driver framework.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use machina_core::mobject::MObjectInfo;
use machina_dt::{DeviceTree, NodeId};
use machina_memory::address_space::AddressSpace;

use machina_core::machine::NetdevOpts;

use super::{CpuResetSlot, DtBackends, DtBinding, DtError, PowerHandle};
use crate::block::BlockBackend;
use crate::bus::SysBus;
use crate::chardev::CharFrontend;
use crate::clock::{ClockRegistry, ClockSource, DeviceClock};
use crate::irq::IrqLine;

/// Interrupt domains keyed by the controller node they serve.
pub type IrqDomainMap = HashMap<NodeId, Arc<dyn IrqDomain>>;

/// Child buses keyed by the controller node that provides them.
pub type BusMap = HashMap<NodeId, Arc<dyn std::any::Any + Send + Sync>>;

/// Context handed to a driver during the probe phase.
///
/// Wraps the probed node with the system bus and the interrupt domain
/// registry so a driver can read its properties, claim MMIO windows
/// and register interrupt domains while building the device.
pub struct DtProbeCtx<'a> {
    /// Device tree being instantiated from.
    pub tree: &'a DeviceTree,
    /// Node currently being probed.
    pub node: NodeId,
    /// System bus the probed device is realized onto.
    sysbus: &'a mut SysBus,
    /// Interrupt domains registered so far, keyed by controller node.
    irq_domains: &'a mut IrqDomainMap,
    /// Host-side resources the embedder supplies.
    backends: &'a dyn DtBackends,
    /// Instances probed before this node, in plan order.
    instances: &'a [DtInstance],
    /// Buses registered by parent controllers probed so far.
    buses: Option<&'a mut BusMap>,
    /// Shared clock registry for devicetree clock providers and consumers.
    pub clocks: Arc<ClockRegistry>,
}

impl<'a> DtProbeCtx<'a> {
    /// Creates a probe context for `node` that sees no probed
    /// instances.
    pub fn new(
        tree: &'a DeviceTree,
        node: NodeId,
        sysbus: &'a mut SysBus,
        irq_domains: &'a mut IrqDomainMap,
        backends: &'a dyn DtBackends,
    ) -> Self {
        let clocks = backends.clocks().unwrap_or_default();
        Self {
            tree,
            node,
            sysbus,
            irq_domains,
            backends,
            instances: &[],
            buses: None,
            clocks,
        }
    }

    /// Makes the instances probed so far visible to
    /// [`Self::device`] and [`Self::device_as`].
    #[must_use]
    pub fn with_instances(mut self, instances: &'a [DtInstance]) -> Self {
        self.instances = instances;
        self
    }

    /// Attaches the bus registry so the driver can call
    /// [`Self::provide_bus`] and [`Self::parent_bus`].
    #[must_use]
    pub fn with_buses(mut self, buses: &'a mut BusMap) -> Self {
        self.buses = Some(buses);
        self
    }

    /// Attaches a shared [`ClockRegistry`] to this probe context.
    #[must_use]
    pub fn with_clocks(mut self, clocks: Arc<ClockRegistry>) -> Self {
        self.clocks = clocks;
        self
    }

    /// Returns the shared [`ClockRegistry`] attached to this probe context.
    #[must_use]
    pub fn clocks(&self) -> &Arc<ClockRegistry> {
        &self.clocks
    }

    /// Returns the unified peripheral [`ClockSource`] for this machine.
    #[must_use]
    pub fn clock_source(&self) -> ClockSource {
        self.clocks.clock_source()
    }

    /// Resolves the input clock for the probed node.
    ///
    /// Looks up the first phandle in the `clocks` property inside
    /// [`ClockRegistry`], falling back to creating a [`DeviceClock`] from the
    /// node's `clock-frequency` property when present.
    #[must_use]
    pub fn resolve_clock(&self) -> Option<Arc<Mutex<DeviceClock>>> {
        if let Ok(cells) = self.tree.get_u32_list(self.node, "clocks") {
            if let Some(&phandle) = cells.first() {
                if let Some(clock) = self.clocks.get_by_phandle(phandle) {
                    return Some(clock);
                }
            }
        }
        let freq_hz = self
            .tree
            .get_u32(self.node, "clock-frequency")
            .map(u64::from)
            .or_else(|_| self.tree.get_u64(self.node, "clock-frequency"))
            .ok()?;
        let mut dev_clk = DeviceClock::new(freq_hz);
        dev_clk.set_clock_source(self.clock_source());
        Some(Arc::new(Mutex::new(dev_clk)))
    }

    /// Resolves the node's input clock or constructs a default [`DeviceClock`]
    /// at `default_freq_hz` bound to this machine's [`ClockSource`].
    #[must_use]
    pub fn resolve_clock_or_default(
        &self,
        default_freq_hz: u64,
    ) -> Arc<Mutex<DeviceClock>> {
        self.resolve_clock().unwrap_or_else(|| {
            let mut dev_clk = DeviceClock::new(default_freq_hz);
            dev_clk.set_clock_source(self.clock_source());
            Arc::new(Mutex::new(dev_clk))
        })
    }

    /// Registers `bus` as the child bus provided by the probed node.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::Bus`] when the context carries no bus
    /// registry or when a bus is already registered for this node.
    pub fn provide_bus<T: Send + Sync + std::any::Any>(
        &mut self,
        bus: Arc<T>,
    ) -> Result<(), DtError> {
        let path = self.path();
        let Some(buses) = self.buses.as_deref_mut() else {
            return Err(DtError::Bus {
                node: path,
                reason: String::from(
                    "bus registry is unavailable in this probe context",
                ),
            });
        };
        if buses.contains_key(&self.node) {
            return Err(DtError::Bus {
                node: path,
                reason: String::from(
                    "a bus is already registered for this node",
                ),
            });
        }
        buses.insert(self.node, bus);
        Ok(())
    }

    /// Returns the bus provided by the probed node's parent as `Arc<T>`.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::Bus`] when the node has no parent, the
    /// context carries no bus registry, the parent provided no bus, or
    /// the bus has another concrete type.
    pub fn parent_bus<T: Send + Sync + std::any::Any>(
        &self,
    ) -> Result<Arc<T>, DtError> {
        let path = self.path();
        let parent =
            self.tree.parent(self.node)?.ok_or_else(|| DtError::Bus {
                node: path.clone(),
                reason: String::from("node has no parent bus"),
            })?;
        let Some(buses) = self.buses.as_deref() else {
            return Err(DtError::Bus {
                node: path,
                reason: String::from(
                    "bus registry is unavailable in this probe context",
                ),
            });
        };
        let bus = buses.get(&parent).ok_or_else(|| DtError::Bus {
            node: path.clone(),
            reason: format!(
                "parent {} provides no bus",
                node_path(self.tree, parent)
            ),
        })?;
        Arc::clone(bus).downcast::<T>().map_err(|_| DtError::Bus {
            node: path,
            reason: format!(
                "bus provided by {} is not a {}",
                node_path(self.tree, parent),
                std::any::type_name::<T>()
            ),
        })
    }

    /// Returns the device already probed for `node`.
    ///
    /// A driver may only look up a node it depends on, since the
    /// planner probes anything else in no particular order.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::Device`] naming the probed node and `node`
    /// when `node` has no instance yet.
    pub fn device(&self, node: NodeId) -> Result<Arc<dyn DtDevice>, DtError> {
        self.instances
            .iter()
            .find(|instance| instance.node == node)
            .map(|instance| Arc::clone(&instance.device))
            .ok_or_else(|| DtError::Device {
                node: self.path(),
                reason: format!(
                    "{} has no probed device; a driver may only look up \
                     a node it depends on",
                    node_path(self.tree, node)
                ),
            })
    }

    /// Returns the device already probed for `node` as its concrete
    /// type `T`. The same dependency rule as [`Self::device`] applies.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::device`], and
    /// [`DtError::Device`] naming the probed node and `node` when the
    /// device is not a `T`.
    pub fn device_as<T: DtDevice>(
        &self,
        node: NodeId,
    ) -> Result<Arc<T>, DtError> {
        let device = self.device(node)?;
        let any: Arc<dyn std::any::Any + Send + Sync> = device;
        any.downcast::<T>().map_err(|_| DtError::Device {
            node: self.path(),
            reason: format!(
                "the device of {} is not a {}",
                node_path(self.tree, node),
                std::any::type_name::<T>()
            ),
        })
    }

    /// Returns the nodes named by a property of phandles.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::MissingProperty`] when the property is
    /// absent and [`DtError::InvalidProperty`] when it is malformed or
    /// holds a phandle that does not resolve.
    pub fn phandle_nodes(
        &self,
        prop: &'static str,
    ) -> Result<Vec<NodeId>, DtError> {
        self.u32_list(prop)?
            .into_iter()
            .map(|phandle| {
                self.tree.node_by_phandle(phandle).ok_or_else(|| {
                    DtError::InvalidProperty {
                        node: self.path(),
                        prop: String::from(prop),
                        reason: format!(
                            "phandle {phandle:#x} does not resolve"
                        ),
                    }
                })
            })
            .collect()
    }

    /// Returns the full device tree path of the probed node.
    #[must_use]
    pub fn path(&self) -> String {
        node_path(self.tree, self.node)
    }

    /// Returns a `u32` property of the probed node.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::MissingProperty`] when the property is
    /// absent and [`DtError::InvalidProperty`] when its value does not
    /// form exactly one cell.
    pub fn u32(&self, prop: &'static str) -> Result<u32, DtError> {
        self.tree
            .get_u32(self.node, prop)
            .map_err(|err| self.map_tree_error(err, prop))
    }

    /// Returns a `u32` property, falling back to `default` when
    /// absent.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::InvalidProperty`] when the property is
    /// present but malformed.
    pub fn u32_or(
        &self,
        prop: &'static str,
        default: u32,
    ) -> Result<u32, DtError> {
        match self.u32(prop) {
            Err(DtError::MissingProperty { .. }) => Ok(default),
            other => other,
        }
    }

    /// Returns a `u64` property, falling back to `default` when
    /// absent.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::InvalidProperty`] when the property is
    /// present but malformed.
    pub fn u64_or(
        &self,
        prop: &'static str,
        default: u64,
    ) -> Result<u64, DtError> {
        match self.tree.get_u64(self.node, prop) {
            Ok(value) => Ok(value),
            Err(machina_dt::DtError::PropertyNotFound { .. }) => Ok(default),
            Err(err) => Err(self.map_tree_error(err, prop)),
        }
    }

    /// Returns a string property of the probed node.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::MissingProperty`] when the property is
    /// absent and [`DtError::InvalidProperty`] when it is not valid
    /// UTF-8.
    pub fn str(&self, prop: &'static str) -> Result<&str, DtError> {
        self.tree
            .get_str(self.node, prop)
            .map_err(|err| self.map_tree_error(err, prop))
    }

    /// Returns `true` when a boolean property is present and non-zero.
    #[must_use]
    pub fn bool(&self, prop: &'static str) -> bool {
        self.tree.get_bool(self.node, prop)
    }

    /// Returns a property as a list of big-endian `u32` cells.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::MissingProperty`] when the property is
    /// absent and [`DtError::InvalidProperty`] when its length is not
    /// a multiple of four.
    pub fn u32_list(&self, prop: &'static str) -> Result<Vec<u32>, DtError> {
        self.tree
            .get_u32_list(self.node, prop)
            .map_err(|err| self.map_tree_error(err, prop))
    }

    /// Returns the `index`-th `reg` window as a root address and its
    /// size in bytes.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::MissingProperty`] when the node has no `reg`
    /// and [`DtError::InvalidProperty`] for `reg` when it is
    /// malformed, when `index` is out of range, or when the window
    /// wraps around the end of the address space.
    pub fn mmio(&self, index: usize) -> Result<(u64, u64), DtError> {
        let ranges = self.mmio_ranges()?;
        let entry =
            ranges.get(index).ok_or_else(|| DtError::InvalidProperty {
                node: self.path(),
                prop: String::from("reg"),
                reason: format!(
                    "index {index} is out of range for {} reg entries",
                    ranges.len()
                ),
            })?;
        if entry.addr.checked_add(entry.size).is_none() {
            return Err(DtError::InvalidProperty {
                node: self.path(),
                prop: String::from("reg"),
                reason: format!(
                    "window {:#x}+{:#x} wraps the address space",
                    entry.addr, entry.size
                ),
            });
        }
        Ok((entry.addr, entry.size))
    }

    /// Returns the `index`-th `reg` window like [`Self::mmio`], and
    /// rejects a window smaller than the `min` bytes of the device's
    /// register block.
    ///
    /// # Errors
    ///
    /// Returns the errors of [`Self::mmio`], and
    /// [`DtError::InvalidProperty`] for `reg` when the window is
    /// smaller than `min`.
    pub fn mmio_min(
        &self,
        index: usize,
        min: u64,
    ) -> Result<(u64, u64), DtError> {
        let (base, size) = self.mmio(index)?;
        if size < min {
            return Err(DtError::InvalidProperty {
                node: self.path(),
                prop: String::from("reg"),
                reason: format!(
                    "window of {size:#x} bytes is smaller than the \
                     {min:#x} bytes of the register block"
                ),
            });
        }
        Ok((base, size))
    }

    /// Returns the number of root-translated `reg` windows, or zero
    /// when the node has no `reg` property.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::InvalidProperty`] when `reg` is present but
    /// malformed or cannot be translated to a root address.
    pub fn mmio_count(&self) -> Result<usize, DtError> {
        match self.mmio_ranges() {
            Ok(ranges) => Ok(ranges.len()),
            Err(DtError::MissingProperty { .. }) => Ok(0),
            Err(err) => Err(err),
        }
    }

    fn mmio_ranges(&self) -> Result<Vec<machina_dt::RegEntry>, DtError> {
        self.tree
            .mmio_ranges(self.node)
            .map_err(|err| DtError::from_tree(&self.path(), "reg", err))
    }

    /// Returns the number of interrupt specifiers of the probed node,
    /// from `interrupts-extended` or `interrupts`, or zero when the
    /// node has neither.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::InvalidProperty`] naming the node when the
    /// interrupt properties are malformed or reference an unknown
    /// controller.
    pub fn irq_count(&self) -> Result<usize, DtError> {
        self.tree
            .interrupts(self.node)
            .map(|specs| specs.len())
            .map_err(|err| DtError::from_tree(&self.path(), "interrupts", err))
    }

    /// Returns the system bus the probed device is realized onto.
    pub fn sysbus(&mut self) -> &mut SysBus {
        self.sysbus
    }

    /// Returns the block backend named by `machina,drive`.
    ///
    /// Returns `None` when the node has no `machina,drive` property.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::InvalidProperty`] when the property is
    /// malformed and [`DtError::MissingBackend`] when the property
    /// names a drive the embedder does not supply.
    pub fn drive(&self) -> Result<Option<Arc<dyn BlockBackend>>, DtError> {
        let Some(index) = self.optional_index("machina,drive")? else {
            return Ok(None);
        };
        self.backends
            .drive(index)
            .map(Some)
            .ok_or_else(|| self.missing_backend(format!("drive {index}")))
    }

    /// Returns the network backend named by `machina,netdev`.
    ///
    /// Returns `None` when the node has no `machina,netdev` property.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::InvalidProperty`] when the property is
    /// malformed and [`DtError::MissingBackend`] when the property
    /// names a netdev the embedder does not supply.
    pub fn netdev(&self) -> Result<Option<NetdevOpts>, DtError> {
        let Some(index) = self.optional_index("machina,netdev")? else {
            return Ok(None);
        };
        self.backends
            .netdev(index)
            .map(Some)
            .ok_or_else(|| self.missing_backend(format!("netdev {index}")))
    }

    /// Takes the character backend of the probed serial node.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::MissingBackend`] when the embedder has no
    /// backend for the node, or has already handed it out.
    pub fn chardev(&self) -> Result<CharFrontend, DtError> {
        let path = self.path();
        self.backends
            .chardev(&path)
            .ok_or_else(|| self.missing_backend(String::from("chardev")))
    }

    /// Returns the handle for requesting a guest power state change.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::MissingBackend`] when the embedder cannot
    /// act on power requests.
    pub fn power(&self) -> Result<PowerHandle, DtError> {
        self.backends
            .power()
            .ok_or_else(|| self.missing_backend(String::from("power")))
    }

    /// Reads an optional `u32` index property of the probed node.
    fn optional_index(
        &self,
        prop: &'static str,
    ) -> Result<Option<u32>, DtError> {
        match self.u32(prop) {
            Ok(index) => Ok(Some(index)),
            Err(DtError::MissingProperty { .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Builds the error for a host resource the embedder lacks.
    fn missing_backend(&self, resource: String) -> DtError {
        DtError::MissingBackend {
            node: self.path(),
            resource,
        }
    }

    /// Registers `domain` as the interrupt domain of the probed node.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::Device`] when a domain is already registered
    /// for the node.
    pub fn register_irq_domain(
        &mut self,
        domain: Arc<dyn IrqDomain>,
    ) -> Result<(), DtError> {
        self.register_irq_domain_for(self.node, domain)
    }

    /// Registers `domain` as the interrupt domain of `node`, for
    /// drivers that serve child controller nodes such as per-CPU
    /// interrupt controllers. A driver may register one domain per
    /// child node by calling this once for each.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::Device`] when `node` is neither the probed
    /// node nor one of its descendants, or when a domain is already
    /// registered for the node.
    pub fn register_irq_domain_for(
        &mut self,
        node: NodeId,
        domain: Arc<dyn IrqDomain>,
    ) -> Result<(), DtError> {
        if !self.is_self_or_descendant(node)? {
            return Err(DtError::Device {
                node: self.path(),
                reason: format!(
                    "cannot register an interrupt domain for {}, which is \
                     outside the probed node",
                    node_path(self.tree, node)
                ),
            });
        }
        if self.irq_domains.contains_key(&node) {
            return Err(DtError::Device {
                node: node_path(self.tree, node),
                reason: String::from(
                    "interrupt domain already registered for this node",
                ),
            });
        }
        self.irq_domains.insert(node, domain);
        Ok(())
    }

    /// Returns whether `node` is the probed node or lies below it.
    fn is_self_or_descendant(&self, node: NodeId) -> Result<bool, DtError> {
        let mut level = Some(node);
        while let Some(id) = level {
            if id == self.node {
                return Ok(true);
            }
            level = self.tree.parent(id).map_err(|err| DtError::Device {
                node: self.path(),
                reason: err.to_string(),
            })?;
        }
        Ok(false)
    }

    /// Maps a [`machina_dt`] error onto the framework error type,
    /// reporting absent properties as [`DtError::MissingProperty`].
    fn map_tree_error(
        &self,
        err: machina_dt::DtError,
        prop: &'static str,
    ) -> DtError {
        DtError::from_tree(&self.path(), prop, err)
    }
}

/// Returns the device tree path of `node`, or a placeholder for an
/// out-of-range identifier.
fn node_path(tree: &DeviceTree, node: NodeId) -> String {
    tree.path(node)
        .map(str::to_string)
        .unwrap_or_else(|_| format!("<invalid NodeId({})>", node.index()))
}

/// Context handed to a device during the connect phase.
///
/// Wraps the device node with the system bus and the interrupt domain
/// registry so a driver can realize itself onto the bus and translate
/// its `interrupts` specifiers into IRQ lines.
pub struct DtConnectCtx<'a> {
    /// Device tree the device was instantiated from.
    pub tree: &'a DeviceTree,
    /// Node the device was instantiated from.
    pub node: NodeId,
    /// System bus the device is realized onto.
    sysbus: &'a mut SysBus,
    /// Interrupt domains registered during probe, keyed by
    /// controller node.
    irq_domains: &'a IrqDomainMap,
}

impl<'a> DtConnectCtx<'a> {
    /// Creates a connect context for `node`.
    pub fn new(
        tree: &'a DeviceTree,
        node: NodeId,
        sysbus: &'a mut SysBus,
        irq_domains: &'a IrqDomainMap,
    ) -> Self {
        Self {
            tree,
            node,
            sysbus,
            irq_domains,
        }
    }

    /// Returns the full device tree path of the connected node.
    #[must_use]
    pub fn path(&self) -> String {
        node_path(self.tree, self.node)
    }

    /// Returns the number of interrupt specifiers of the connected
    /// node, from `interrupts-extended` or `interrupts`, or zero when
    /// the node has neither.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::InvalidProperty`] naming the node when the
    /// interrupt properties are malformed or reference an unknown
    /// controller.
    pub fn irq_count(&self) -> Result<usize, DtError> {
        Ok(self.irq_specs()?.len())
    }

    fn irq_specs(&self) -> Result<Vec<machina_dt::IrqSpec>, DtError> {
        self.tree
            .interrupts(self.node)
            .map_err(|err| DtError::from_tree(&self.path(), "interrupts", err))
    }

    /// Returns the system bus the device is realized onto.
    pub fn sysbus(&mut self) -> &mut SysBus {
        self.sysbus
    }

    /// Returns the IRQ line of the `index`-th `interrupts` specifier
    /// of the connected node.
    ///
    /// # Errors
    ///
    /// Returns [`DtError::InvalidProperty`] for `interrupts` when the
    /// property is malformed or `index` is out of range,
    /// [`DtError::NoIrqDomain`] when no domain is registered for the
    /// specifier's controller, and the error of the domain when it
    /// rejects the specifier cells.
    pub fn irq(&self, index: usize) -> Result<IrqLine, DtError> {
        let specs = self.irq_specs()?;
        let spec =
            specs.get(index).ok_or_else(|| DtError::InvalidProperty {
                node: self.path(),
                prop: String::from("interrupts"),
                reason: format!(
                    "index {index} is out of range for {} interrupt entries",
                    specs.len()
                ),
            })?;
        let domain =
            self.irq_domains.get(&spec.controller).ok_or_else(|| {
                DtError::NoIrqDomain {
                    node: self.path(),
                    controller: node_path(self.tree, spec.controller),
                }
            })?;
        domain.map(&spec.cells)
    }
}

/// Context handed to a device during the post-build phase.
///
/// Wraps the device node with the system bus and the address space so
/// a driver can finalize wiring once the whole machine is built.
pub struct DtPostBuildCtx<'a> {
    /// Device tree the device was instantiated from.
    pub tree: &'a DeviceTree,
    /// Node the device was instantiated from.
    pub node: NodeId,
    /// System bus the device is realized onto.
    sysbus: &'a mut SysBus,
    /// Address space the device is mapped into.
    address_space: &'a mut AddressSpace,
}

impl<'a> DtPostBuildCtx<'a> {
    /// Creates a post-build context for `node`.
    pub fn new(
        tree: &'a DeviceTree,
        node: NodeId,
        sysbus: &'a mut SysBus,
        address_space: &'a mut AddressSpace,
    ) -> Self {
        Self {
            tree,
            node,
            sysbus,
            address_space,
        }
    }

    /// Returns the full device tree path of the post-build node.
    #[must_use]
    pub fn path(&self) -> String {
        node_path(self.tree, self.node)
    }

    /// Returns the system bus the device is realized onto.
    pub fn sysbus(&mut self) -> &mut SysBus {
        self.sysbus
    }

    /// Returns the address space the device is mapped into.
    pub fn address_space(&mut self) -> &mut AddressSpace {
        self.address_space
    }

    /// Returns the system bus and the address space together, for
    /// calls that need both mutably at once.
    pub fn bus_and_space(&mut self) -> (&mut SysBus, &mut AddressSpace) {
        (self.sysbus, self.address_space)
    }

    /// Returns the primary DMA-capable RAM window `(host_ptr, base_gpa, size)`
    /// from the finalized system address space, or `None` when no RAM is
    /// mapped.
    #[must_use]
    pub fn dma_view(&self) -> Option<(*mut u8, u64, u64)> {
        self.address_space
            .largest_ram()
            .map(|(ptr, base, size)| (ptr, base.0, size))
    }

    /// Returns a cycle-free DMA `Arc<AddressSpace>` containing every mapped
    /// RAM, SRAM, and ROM window of the machine.
    #[must_use]
    pub fn dma_address_space(&self) -> Arc<AddressSpace> {
        self.address_space.dma_memory_space()
    }
}

/// A device type that can be instantiated from a device tree node.
pub trait DtDriver: Send + Sync {
    /// Static binding describing the properties this driver accepts.
    fn binding(&self) -> &'static DtBinding;

    /// Validate the node's properties and build the device instance.
    fn probe(&self, ctx: &mut DtProbeCtx<'_>) -> Result<DtInstance, DtError>;
}

/// A device instantiated from a device tree node.
pub trait DtDevice: Send + Sync + std::any::Any {
    /// Wire the device into buses, clocks, and interrupt domains.
    fn connect(&self, _ctx: &mut DtConnectCtx<'_>) -> Result<(), DtError> {
        Ok(())
    }

    /// Finalize the device once the whole machine is built.
    fn post_build(&self, _ctx: &mut DtPostBuildCtx<'_>) -> Result<(), DtError> {
        Ok(())
    }

    /// Reset the device to its power-on state.
    fn reset(&self) {}

    /// MObject metadata for introspection, if the device has one.
    fn object_info(&self) -> Option<MObjectInfo> {
        None
    }

    /// Returns this device's CPU reset/power control slot when it represents
    /// a CPU that can be powered on or off by `machina,cpu-reset-ctrl`.
    fn cpu_reset_slot(&self) -> Option<Arc<CpuResetSlot>> {
        None
    }
}

/// A device instance produced by probing a device tree node.
pub struct DtInstance {
    /// Node the instance was instantiated from.
    pub node: NodeId,
    /// The instantiated device.
    pub device: Arc<dyn DtDevice>,
}

/// Maps interrupt controller cells to a concrete IRQ line.
pub trait IrqDomain: Send + Sync {
    /// Translate raw controller cells into an IRQ line.
    fn map(&self, cells: &[u32]) -> Result<IrqLine, DtError>;
}
