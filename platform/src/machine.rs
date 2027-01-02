//! Assembly of a running machine from a board devicetree.
//!
//! [`build_machine`] turns a board target into a machine without any
//! board-specific code: the devicetree is built from the catalog, every
//! node is probed by its driver, the devices are connected to their
//! interrupt controllers and mapped into one address space, and the boot
//! protocol the tree names loads the guest and reports how each CPU starts.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use machina_core::machine::NetdevOpts;
use machina_core::mobject::MObjectInfo;
use machina_core::stimulus::StimulusQueue;
use machina_core::time_domain::{TimeDomain, TimeDomainCoordinator};
use machina_core::vtime::{VirtualClock, VirtualTimeConfig};
use machina_dt::{DeviceTree, NodeId};
use machina_hw_char::dt::{HtifDt, Pl011Dt, SifiveUartDt, Uart16550Dt};
use machina_hw_char::pl011::Pl011;
use machina_hw_char::riscv_htif::Htif;
use machina_hw_char::sifive_uart::SiFiveUart;
use machina_hw_char::uart::Uart16550;
use machina_hw_core::block::BlockBackend;
use machina_hw_core::bus::SysBus;
use machina_hw_core::chardev::{
    ByteCb, CharFrontend, Chardev, ChardevResolveError, ChardevResolver,
};
use machina_hw_core::clock::ClockRegistry;
use machina_hw_core::dt::{
    DtBackends, DtBuild, DtDevice, DtInstance, IrqDomainMap, PowerHandle,
    PowerRequest,
};
use machina_hw_firmware::{dt::FwCfgDt, keys as fw_cfg_keys};
use machina_hw_gpio::dt::{Pl061Dt, SifiveGpioDt};
use machina_hw_gpio::pl061::Pl061;
use machina_hw_gpio::sifive_gpio::SiFiveGpio;
use machina_hw_intc::aclint::Aclint;
use machina_hw_intc::dt::ClintDt;
use machina_hw_misc::dt::MemoryDt;
use machina_memory::fault_inject::FaultInjector;
use machina_memory::region::MemoryRegion;
use machina_memory::AddressSpace;
use machina_system::StopSignal;
use machina_util::symbols::SymbolTable;

use crate::boot::{
    enabled_cpus, run_boot, select_boot_cpu, BiosMode, BootOptions,
    BootProtocolId, BootState, CpuPower, CpuRef,
};
use crate::build::{
    build_devicetree, build_devicetree_from_dtb, build_devicetree_from_dts,
};
use crate::error::PlatformError;
use crate::fixup::CliFixups;
use crate::loader::{apply_loaders, LoaderSpec};
use crate::registry::driver_registry;
use crate::root::{HwRoot, ResolvedTarget};
use crate::serial::{resolve_serials, SerialBackends, SerialSpec};

/// Name of the system bus every machine hangs its devices on.
const SYSBUS_NAME: &str = "sysbus0";

/// Thread safe deferred custom serial backend slot.
pub type CustomSerialSlot = Arc<Mutex<Option<Box<dyn Chardev>>>>;

/// Callback delivering bytes directly to a serial UART receive FIFO.
pub type UartInjectorFn =
    Arc<dyn Fn(usize, &[u8]) -> Result<(), String> + Send + Sync>;

/// Callback driving an external GPIO input pin on a named device.
pub type GpioInjectorFn =
    Arc<dyn Fn(&str, u32, bool) -> Result<(), String> + Send + Sync>;

/// Everything besides the board that decides how a machine is built.
#[derive(Clone, Default)]
pub struct MachineOptions {
    /// Catalog snippet names applied in the given order.
    pub snippets: Vec<String>,
    /// Caller overlay files applied after the snippets.
    pub overlays: Vec<PathBuf>,
    /// The `-smp`, `-m`, `-drive` and `-netdev` edits of the tree.
    pub fixups: CliFixups,
    /// The `-serial` backends, mapped onto `serial0`, `serial1`, ...
    pub serials: Vec<SerialSpec>,
    /// Whether `-nographic` gives the console stdio.
    pub nographic: bool,
    /// The `-bios` firmware selection.
    pub bios: BiosMode,
    /// The `-kernel` image.
    pub kernel: Option<PathBuf>,
    /// The `-initrd` image.
    pub initrd: Option<PathBuf>,
    /// The `-append` command line.
    pub cmdline: Option<String>,
    /// External `-dtb` blob for boot protocols that fix up a guest DTB.
    pub dtb: Option<PathBuf>,
    /// Additional `-device loader,...` images to load into guest memory.
    pub loaders: Vec<LoaderSpec>,
    /// Optional deterministic virtual time configuration.
    pub virtual_time: Option<VirtualTimeConfig>,
    /// Optional preloaded ELF symbol table for function entry tracing.
    pub symbol_table: Option<Arc<SymbolTable>>,
    /// Optional deterministic stimulus queue for timed injections.
    pub stimulus_queue: Option<Arc<StimulusQueue>>,
    /// Custom serial chardev backends indexed by `/aliases/serialN`.
    pub custom_serials: BTreeMap<usize, CustomSerialSlot>,
}

impl MachineOptions {
    /// Registers a custom [`Chardev`] backend for `/aliases/serial{index}`
    /// before machine realization.
    pub fn set_serial_chardev(
        &mut self,
        index: usize,
        chardev: Box<dyn Chardev>,
    ) {
        self.custom_serials
            .insert(index, Arc::new(Mutex::new(Some(chardev))));
    }
}

impl std::fmt::Debug for MachineOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MachineOptions")
            .field("snippets", &self.snippets)
            .field("overlays", &self.overlays)
            .field("fixups", &self.fixups)
            .field("serials", &self.serials)
            .field("nographic", &self.nographic)
            .field("bios", &self.bios)
            .field("kernel", &self.kernel)
            .field("initrd", &self.initrd)
            .field("cmdline", &self.cmdline)
            .field("dtb", &self.dtb)
            .field("loaders", &self.loaders)
            .field("virtual_time", &self.virtual_time)
            .field("symbol_table", &self.symbol_table.as_ref().map(|t| t.len()))
            .field("stimulus_queue", &self.stimulus_queue.is_some())
            .field("custom_serials", &self.custom_serials.len())
            .finish()
    }
}

/// Loads ELF function symbols from `path` into a [`SymbolTable`].
///
/// # Errors
///
/// Returns [`PlatformError::Runtime`] when reading or parsing the ELF fails.
pub fn load_elf_symbols(path: &Path) -> Result<SymbolTable, PlatformError> {
    SymbolTable::from_elf_path(path)
        .map_err(|reason| PlatformError::Runtime { reason })
}

/// Best effort ELF symbol loader scanning `options.kernel` and non raw
/// `options.loaders`, merging all discovered function symbols.
#[must_use]
pub fn load_elf_symbols_from_options(
    options: &MachineOptions,
) -> Option<Arc<SymbolTable>> {
    let mut merged = SymbolTable::default();
    if let Some(ref kernel) = options.kernel {
        if let Ok(table) = SymbolTable::from_elf_path(kernel) {
            merged.merge(table);
        }
    }
    for loader in &options.loaders {
        if loader.force_raw {
            continue;
        }
        if let Ok(table) = SymbolTable::from_elf_path(&loader.file) {
            merged.merge(table);
        }
    }
    (!merged.is_empty()).then(|| Arc::new(merged))
}

#[derive(Clone)]
enum UartTarget {
    Ns16550(Arc<Uart16550>),
    Pl011(Arc<Pl011>),
    SiFive(Arc<SiFiveUart>),
    Htif(Arc<Htif>),
}

impl UartTarget {
    fn receive(&self, byte: u8) {
        match self {
            Self::Ns16550(u) => u.receive(byte),
            Self::Pl011(u) => u.receive(byte),
            Self::SiFive(u) => u.receive(byte),
            Self::Htif(u) => u.receive(byte),
        }
    }
}

#[derive(Clone)]
enum GpioTarget {
    SiFive(Arc<SiFiveGpio>),
    Pl061(Arc<Pl061>),
}

impl GpioTarget {
    fn set_input(&self, pin: u32, level: bool) -> Result<(), String> {
        match self {
            Self::SiFive(g) => {
                if pin >= 32 {
                    return Err(format!("pin {pin} out of range (0..32)"));
                }
                g.set_input(pin as usize, level);
                Ok(())
            }
            Self::Pl061(g) => {
                if pin >= 8 {
                    return Err(format!("pin {pin} out of range (0..8)"));
                }
                g.set_gpio_input(pin as usize, level);
                Ok(())
            }
        }
    }
}

#[derive(Clone)]
pub(crate) struct ExternalTimeDomain {
    pub coordinator: Arc<TimeDomainCoordinator>,
    pub domain: Arc<TimeDomain>,
    pub base_vcpu_idx: usize,
}

/// A machine assembled from a board devicetree.
pub struct Machine {
    board: String,
    tree: DeviceTree,
    sysbus: SysBus,
    address_space: Arc<AddressSpace>,
    clocks: Arc<ClockRegistry>,
    instances: Vec<DtInstance>,
    irq_domains: IrqDomainMap,
    unbound: Vec<String>,
    cpus: Vec<CpuRef>,
    serials: SerialBackends,
    boot: BootState,
    bios: BiosMode,
    stop_signal: Arc<StopSignal>,
    power_request: Arc<Mutex<Option<PowerRequest>>>,
    virtual_time: Option<VirtualTimeConfig>,
    vclock: Option<Arc<VirtualClock>>,
    external_domain: Option<ExternalTimeDomain>,
    symbol_table: Option<Arc<SymbolTable>>,
    stimulus_queue: Option<Arc<StimulusQueue>>,
}

impl std::fmt::Debug for Machine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Machine")
            .field("board", &self.board)
            .field("instances", &self.instances.len())
            .field("cpus", &self.cpus)
            .field("unbound", &self.unbound)
            .field("boot", &self.boot)
            .finish_non_exhaustive()
    }
}

impl Machine {
    /// Name of the board the machine was built from.
    #[must_use]
    pub fn board(&self) -> &str {
        &self.board
    }

    /// The devicetree the machine was built from, after every fixup.
    #[must_use]
    pub fn tree(&self) -> &DeviceTree {
        &self.tree
    }

    /// The system bus holding every device window.
    #[must_use]
    pub fn sysbus(&self) -> &SysBus {
        &self.sysbus
    }

    /// The guest physical address space.
    #[must_use]
    pub fn address_space(&self) -> &AddressSpace {
        &self.address_space
    }

    /// Shareable handle to the guest physical address space.
    #[must_use]
    pub fn address_space_arc(&self) -> Arc<AddressSpace> {
        Arc::clone(&self.address_space)
    }

    /// Shareable handle to the guest address space MMIO fault injector.
    #[must_use]
    pub fn fault_injector(&self) -> Arc<FaultInjector> {
        self.address_space.fault_injector()
    }

    /// Registry of all devicetree clocks probed for this machine.
    #[must_use]
    pub fn clocks(&self) -> &Arc<ClockRegistry> {
        &self.clocks
    }

    /// Returns every probed CLINT / ACLINT device in this machine.
    #[must_use]
    pub fn aclint_devices(&self) -> Vec<Arc<Aclint>> {
        self.instances
            .iter()
            .filter_map(|inst| {
                let dev = Arc::clone(&inst.device);
                let any: Arc<dyn std::any::Any + Send + Sync> = dev;
                any.downcast::<ClintDt>()
                    .ok()
                    .map(|c| Arc::clone(c.device()))
            })
            .collect()
    }

    /// Replaces the [`Chardev`] backend attached to `/aliases/serial{index}`.
    ///
    /// # Errors
    ///
    /// Returns [`PlatformError::SerialBackend`] if `index` does not exist.
    pub fn attach_serial_chardev(
        &mut self,
        index: usize,
        chardev: Box<dyn Chardev>,
    ) -> Result<(), PlatformError> {
        self.serials.install_custom_chardev(index, chardev)
    }

    fn resolve_uart_targets(&self) -> Vec<Option<UartTarget>> {
        self.serials
            .assignments()
            .iter()
            .map(|(path, _)| {
                let node = self.tree.node_by_path(path)?;
                let inst = self.instances.iter().find(|i| i.node == node)?;
                let dev = Arc::clone(&inst.device);
                let any: Arc<dyn std::any::Any + Send + Sync> = dev;
                if let Ok(u) = Arc::clone(&any).downcast::<Uart16550Dt>() {
                    return Some(UartTarget::Ns16550(Arc::clone(u.device())));
                }
                if let Ok(u) = Arc::clone(&any).downcast::<Pl011Dt>() {
                    return Some(UartTarget::Pl011(Arc::clone(u.device())));
                }
                if let Ok(u) = Arc::clone(&any).downcast::<SifiveUartDt>() {
                    return Some(UartTarget::SiFive(Arc::clone(u.device())));
                }
                if let Ok(u) = any.downcast::<HtifDt>() {
                    return Some(UartTarget::Htif(Arc::clone(u.device())));
                }
                None
            })
            .collect()
    }

    fn resolve_gpio_targets(&self) -> Vec<(Vec<String>, GpioTarget)> {
        let labels = node_labels(&self.tree);
        let mut out = Vec::new();
        for inst in &self.instances {
            let dev = Arc::clone(&inst.device);
            let any: Arc<dyn std::any::Any + Send + Sync> = dev;
            let target =
                if let Ok(g) = Arc::clone(&any).downcast::<SifiveGpioDt>() {
                    GpioTarget::SiFive(Arc::clone(g.device()))
                } else if let Ok(g) = any.downcast::<Pl061Dt>() {
                    GpioTarget::Pl061(Arc::clone(g.device()))
                } else {
                    continue;
                };
            let mut names = Vec::new();
            if let Ok(path) = self.tree.path(inst.node) {
                names.push(path.to_string());
            }
            if let Ok(name) = self.tree.name(inst.node) {
                names.push(name.to_string());
                if let Some(stem) = name.split('@').next() {
                    if stem != name {
                        names.push(stem.to_string());
                    }
                }
            }
            if let Some(label) = labels.get(&inst.node) {
                names.push(label.clone());
            }
            out.push((names, target));
        }
        out
    }

    /// Returns a `'static` thread safe callback that delivers bytes directly
    /// into the receive FIFO of `/aliases/serial{index}`.
    #[must_use]
    pub fn uart_injector(&self) -> UartInjectorFn {
        let targets = self.resolve_uart_targets();
        Arc::new(move |index, bytes| {
            let Some(Some(target)) = targets.get(index) else {
                return Err(format!("serial{index} has no probed UART device"));
            };
            for &b in bytes {
                target.receive(b);
            }
            Ok(())
        })
    }

    /// Returns a `'static` thread safe callback that drives an external GPIO
    /// input pin on a named device.
    #[must_use]
    pub fn gpio_injector(&self) -> GpioInjectorFn {
        let targets = self.resolve_gpio_targets();
        Arc::new(move |device, pin, level| {
            let Some((_, target)) = targets
                .iter()
                .find(|(names, _)| names.iter().any(|n| n == device))
            else {
                return Err(format!("GPIO device '{device}' not found"));
            };
            target.set_input(pin, level)
        })
    }

    /// Injects `bytes` directly into the receive FIFO of serial port `index`.
    ///
    /// # Errors
    ///
    /// Returns an error if `index` does not refer to a probed UART device.
    pub fn inject_uart_bytes(
        &self,
        index: usize,
        bytes: &[u8],
    ) -> Result<(), String> {
        (self.uart_injector())(index, bytes)
    }

    /// Drives an external GPIO input `pin` on `device` to `level`.
    ///
    /// # Errors
    ///
    /// Returns an error if `device` is not found or `pin` is out of range.
    pub fn inject_gpio_pin(
        &self,
        device: &str,
        pin: u32,
        level: bool,
    ) -> Result<(), String> {
        (self.gpio_injector())(device, pin, level)
    }

    /// Configures or disables deterministic virtual time for this machine.
    pub fn set_virtual_time(&mut self, config: Option<VirtualTimeConfig>) {
        self.virtual_time = config;
        self.vclock = config.map(|cfg| Arc::new(VirtualClock::new(cfg)));
        if let (Some(ref vc), Some(ref sq)) =
            (&self.vclock, &self.stimulus_queue)
        {
            sq.attach_virtual_clock(Arc::clone(vc));
        }
    }

    /// Returns the local virtual time configuration, if enabled.
    #[must_use]
    pub const fn virtual_time_config(&self) -> Option<VirtualTimeConfig> {
        self.virtual_time
    }

    /// Returns the active [`VirtualClock`] (external time domain clock if
    /// attached, otherwise this machine's own virtual clock).
    #[must_use]
    pub fn virtual_clock(&self) -> Option<Arc<VirtualClock>> {
        if let Some(ref ext) = self.external_domain {
            return Some(Arc::clone(&ext.domain.clock));
        }
        self.vclock.as_ref().map(Arc::clone)
    }

    /// Returns the attached coordinated [`TimeDomain`], if any.
    #[must_use]
    pub fn time_domain(&self) -> Option<Arc<TimeDomain>> {
        self.external_domain
            .as_ref()
            .map(|ext| Arc::clone(&ext.domain))
    }

    /// Attaches a coordinated [`TimeDomain`] managed by `coordinator` for
    /// multi machine synchronized execution.
    pub fn set_time_domain(
        &mut self,
        coordinator: Arc<TimeDomainCoordinator>,
        domain: Arc<TimeDomain>,
        base_vcpu_idx: usize,
    ) {
        if let Some(ref sq) = self.stimulus_queue {
            sq.attach_virtual_clock(Arc::clone(&domain.clock));
        }
        self.external_domain = Some(ExternalTimeDomain {
            coordinator,
            domain,
            base_vcpu_idx,
        });
    }

    /// Detaches any coordinated [`TimeDomain`].
    pub fn clear_time_domain(&mut self) {
        self.external_domain = None;
        if let Some(ref sq) = self.stimulus_queue {
            if let Some(ref vc) = self.vclock {
                sq.attach_virtual_clock(Arc::clone(vc));
            } else {
                sq.detach_virtual_clock();
            }
        }
    }

    pub(crate) fn external_time_domain(&self) -> Option<ExternalTimeDomain> {
        self.external_domain.clone()
    }

    /// Attaches or clears an ELF symbol table for function entry tracing.
    pub fn set_symbol_table(&mut self, table: Option<Arc<SymbolTable>>) {
        self.symbol_table = table;
    }

    /// Returns the attached ELF symbol table, if any.
    #[must_use]
    pub fn symbol_table(&self) -> Option<Arc<SymbolTable>> {
        self.symbol_table.as_ref().map(Arc::clone)
    }

    /// Attaches or clears a deterministic [`StimulusQueue`] for timed device
    /// injections.
    pub fn set_stimulus_queue(&mut self, queue: Option<Arc<StimulusQueue>>) {
        if let (Some(ref vc), Some(ref sq)) = (self.virtual_clock(), &queue) {
            sq.attach_virtual_clock(Arc::clone(vc));
        }
        self.stimulus_queue = queue;
    }

    /// Returns the attached [`StimulusQueue`], if any.
    #[must_use]
    pub fn stimulus_queue(&self) -> Option<Arc<StimulusQueue>> {
        self.stimulus_queue.as_ref().map(Arc::clone)
    }

    /// The probed devices in build order.
    #[must_use]
    pub fn instances(&self) -> &[DtInstance] {
        &self.instances
    }

    /// Returns the probed device of `label_or_path` as its concrete
    /// type `T`.
    ///
    /// The argument resolves like a devicetree reference: a string
    /// starting with `/` names the node by its full tree path, any
    /// other string names a node by its DTS label from `__symbols__`.
    ///
    /// Returns `None` when no node matches, when the node has no
    /// probed instance, or when the instance is not a `T`.
    #[must_use]
    pub fn device<T: DtDevice + 'static>(
        &self,
        label_or_path: &str,
    ) -> Option<Arc<T>> {
        let node = if label_or_path.starts_with('/') {
            self.tree.node_by_path(label_or_path)?
        } else {
            self.tree.node_by_label(label_or_path)?
        };
        let device = self
            .instances
            .iter()
            .find(|instance| instance.node == node)?
            .device
            .clone();
        let any: Arc<dyn std::any::Any + Send + Sync> = device;
        any.downcast::<T>().ok()
    }

    /// The MOM metadata of every probed device that reports one, in
    /// build order.
    ///
    /// An object's local id prefers the DTS label of its node, then
    /// the node name; the id the device reports stands when neither
    /// is available.
    #[must_use]
    pub fn object_infos(&self) -> Vec<MObjectInfo> {
        let labels = node_labels(&self.tree);
        self.instances
            .iter()
            .filter_map(|instance| {
                let mut info = instance.device.object_info()?;
                let local_id =
                    labels.get(&instance.node).cloned().or_else(|| {
                        self.tree.name(instance.node).ok().map(str::to_string)
                    });
                if let Some(local_id) = local_id {
                    info.local_id = local_id;
                }
                Some(info)
            })
            .collect()
    }

    /// The interrupt domains the controllers registered, by node.
    #[must_use]
    pub fn irq_domains(&self) -> &IrqDomainMap {
        &self.irq_domains
    }

    /// Paths of the enabled nodes that have a `compatible` string but no
    /// driver.
    #[must_use]
    pub fn unbound(&self) -> &[String] {
        &self.unbound
    }

    /// The enabled CPUs in devicetree order.
    #[must_use]
    pub fn cpus(&self) -> &[CpuRef] {
        &self.cpus
    }

    /// The backend chosen for every serial alias.
    #[must_use]
    pub fn serials(&self) -> &SerialBackends {
        &self.serials
    }

    /// The state every enabled CPU starts in.
    #[must_use]
    pub fn boot(&self) -> &BootState {
        &self.boot
    }

    /// Firmware mode selected for this machine.
    #[must_use]
    pub fn bios(&self) -> &BiosMode {
        &self.bios
    }

    /// Shared stop signal wired to the machine's power handle and CPU clusters.
    #[must_use]
    pub fn stop_signal(&self) -> &Arc<StopSignal> {
        &self.stop_signal
    }

    /// Last guest power request reported by any power/finisher device.
    #[must_use]
    pub fn power_request(&self) -> Option<PowerRequest> {
        *self.power_request.lock().expect("power_request lock")
    }

    /// Shareable handle to the machine's recorded power request slot.
    pub(crate) fn power_request_slot(
        &self,
    ) -> Arc<Mutex<Option<PowerRequest>>> {
        Arc::clone(&self.power_request)
    }

    /// Clears the recorded power request (used before re-running after reset).
    pub(crate) fn clear_power_request(&self) {
        *self.power_request.lock().expect("power_request lock") = None;
    }

    /// Resets all probed devices, re-arms the stop signal, and reloads boot
    /// images and `-device loader` payloads in place so serial backends and
    /// reader threads remain attached across guest reboots.
    ///
    /// # Errors
    ///
    /// Returns boot protocol or loader errors if reloading fails.
    pub fn reset_and_reload(
        &mut self,
        options: &MachineOptions,
    ) -> Result<(), PlatformError> {
        for inst in &self.instances {
            inst.device.reset();
        }
        if self.external_domain.is_none() {
            if let Some(ref vc) = self.vclock {
                vc.reset();
            }
        }
        self.clear_power_request();
        self.stop_signal.reset();
        self.boot = prepare_boot_state(
            &self.tree,
            &self.address_space,
            &self.instances,
            &self.cpus,
            options,
        )?;
        Ok(())
    }

    /// The machine description as DTS text.
    ///
    /// # Errors
    ///
    /// Returns an error when the tree cannot be rendered.
    pub fn dts(&self) -> Result<String, PlatformError> {
        tree_to_dts(&self.tree)
    }

    /// Total writable RAM size (excluding ROM) in bytes across all probed
    /// `MemoryDt` regions.
    #[must_use]
    pub fn total_ram_size(&self) -> u64 {
        let mut total = 0u64;
        for inst in &self.instances {
            let dev = Arc::clone(&inst.device);
            let any: Arc<dyn std::any::Any + Send + Sync> = dev;
            if let Ok(mem) = any.downcast::<MemoryDt>() {
                if mem.is_writable() {
                    for (_, block) in mem.ranges() {
                        total = total.saturating_add(block.size());
                    }
                }
            }
        }
        total
    }

    /// Returns whether any enabled node in the devicetree carries `prop`.
    #[must_use]
    pub fn has_enabled_property(&self, prop: &str) -> bool {
        fn walk(tree: &DeviceTree, node: NodeId, prop: &str) -> bool {
            if tree.is_enabled(node) && tree.property(node, prop).is_ok() {
                return true;
            }
            let Ok(children) = tree.children(node) else {
                return false;
            };
            children.iter().any(|&c| walk(tree, c, prop))
        }
        walk(&self.tree, self.tree.root(), prop)
    }

    /// Returns the resolved boot protocol identifier declared by this
    /// machine's devicetree.
    ///
    /// # Errors
    ///
    /// Returns an error if `/chosen/machina,boot-protocol` names an unknown
    /// protocol.
    pub fn boot_protocol_id(&self) -> Result<BootProtocolId, PlatformError> {
        BootProtocolId::from_tree(&self.tree)
    }
}

/// Renders a tree as DTS text.
fn tree_to_dts(tree: &DeviceTree) -> Result<String, PlatformError> {
    tree.to_dts().map_err(|source| PlatformError::Devicetree {
        node: String::from("/"),
        source,
    })
}

/// Maps every labeled node to its DTS label, read from `__symbols__`.
fn node_labels(tree: &DeviceTree) -> HashMap<NodeId, String> {
    let mut labels = HashMap::new();
    let Some(symbols) = tree.node_by_path("/__symbols__") else {
        return labels;
    };
    let Ok(names) = tree.property_names(symbols) else {
        return labels;
    };
    for name in names {
        // Each __symbols__ value is the path of the labeled node.
        let Ok(path) = tree.get_str(symbols, name) else {
            continue;
        };
        if let Some(node) = tree.node_by_path(path) {
            labels.insert(node, name.to_string());
        }
    }
    labels
}

/// Builds the board devicetree for `options`.
fn options_tree(
    root: &HwRoot,
    target: &ResolvedTarget,
    options: &MachineOptions,
) -> Result<DeviceTree, PlatformError> {
    let snippets: Vec<&str> =
        options.snippets.iter().map(String::as_str).collect();
    build_devicetree(
        root,
        target,
        &snippets,
        &options.overlays,
        &options.fixups,
    )
}

/// Returns the machine description of a board as DTS text without
/// starting it, for `--dump-dts`.
///
/// # Errors
///
/// Returns the errors of [`build_devicetree`] and of rendering the tree.
pub fn dump_dts(
    root: &HwRoot,
    target: &ResolvedTarget,
    options: &MachineOptions,
) -> Result<String, PlatformError> {
    tree_to_dts(&options_tree(root, target, options)?)
}

/// Returns the fixed-up DTS text of an arbitrary `.dts` file without
/// starting it, for `--dump-dts`.
///
/// # Errors
///
/// Returns the errors of [`build_devicetree_from_dts`] and of rendering.
pub fn dump_dts_from_dts(
    dts_path: &Path,
    root: Option<&HwRoot>,
    options: &MachineOptions,
) -> Result<String, PlatformError> {
    let snippets: Vec<&str> =
        options.snippets.iter().map(String::as_str).collect();
    let tree = build_devicetree_from_dts(
        dts_path,
        root,
        &snippets,
        &options.overlays,
        &options.fixups,
    )?;
    tree_to_dts(&tree)
}

/// Returns the fixed-up DTS text of a prebuilt `.dtb` file without
/// starting it, for `--dump-dts`.
///
/// # Errors
///
/// Returns the errors of [`build_devicetree_from_dtb`] and of rendering.
pub fn dump_dts_from_dtb(
    dtb_path: &Path,
    options: &MachineOptions,
) -> Result<String, PlatformError> {
    let snippets: Vec<&str> =
        options.snippets.iter().map(String::as_str).collect();
    let tree = build_devicetree_from_dtb(
        dtb_path,
        &snippets,
        &options.overlays,
        &options.fixups,
    )?;
    tree_to_dts(&tree)
}

/// The embedder's backends, with the serial nodes the `-serial` options
/// resolved as the fallback for a character backend and a machine-owned
/// power wrapper that stops all CPU clusters on guest power requests.
struct MachineBackends<'a> {
    inner: &'a dyn DtBackends,
    serials: &'a SerialBackends,
    power_handle: Option<PowerHandle>,
    failure: Mutex<Option<PlatformError>>,
}

impl DtBackends for MachineBackends<'_> {
    fn drive(&self, index: u32) -> Option<Arc<dyn BlockBackend>> {
        self.inner.drive(index)
    }

    fn netdev(&self, index: u32) -> Option<NetdevOpts> {
        self.inner.netdev(index)
    }

    fn chardev(&self, path: &str) -> Option<CharFrontend> {
        if let Some(frontend) = self.inner.chardev(path) {
            return Some(frontend);
        }
        match self.serials.take_frontend(path) {
            Ok(frontend) => Some(frontend),
            // A node without a serial alias has no backend.
            Err(ChardevResolveError::UnknownPath(_)) => None,
            Err(err) => {
                let mut failure = self.failure.lock().expect("failure slot");
                failure.get_or_insert(PlatformError::SerialBackend {
                    node: path.to_string(),
                    reason: err.to_string(),
                });
                None
            }
        }
    }

    fn power(&self) -> Option<PowerHandle> {
        self.power_handle.clone()
    }
}

/// Default [`DtBackends`] for running a [`Machine`] with optional drives,
/// netdevs, stdio escape callbacks, and an enabled guest power/finisher handle.
#[derive(Default)]
pub struct RuntimeBackends {
    /// Block backends indexed by `machina,drive = <N>`.
    pub drives: Vec<Arc<dyn BlockBackend>>,
    /// Network options indexed by `machina,netdev = <N>`.
    pub netdevs: Vec<NetdevOpts>,
    /// Optional Ctrl+A X quit callback installed on stdio serial consoles.
    pub stdio_quit_cb: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Optional Ctrl+A C monitor byte callback installed on stdio consoles.
    pub stdio_monitor_cb: Option<ByteCb>,
}

impl RuntimeBackends {
    /// Creates an empty runtime backend set with power control enabled.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl DtBackends for RuntimeBackends {
    fn drive(&self, index: u32) -> Option<Arc<dyn BlockBackend>> {
        self.drives.get(index as usize).map(Arc::clone)
    }

    fn netdev(&self, index: u32) -> Option<NetdevOpts> {
        self.netdevs.get(index as usize).cloned()
    }

    fn chardev(&self, _path: &str) -> Option<CharFrontend> {
        None
    }

    fn power(&self) -> Option<PowerHandle> {
        Some(Arc::new(|_req| {}))
    }

    fn stdio_quit_cb(&self) -> Option<Arc<dyn Fn() + Send + Sync>> {
        self.stdio_quit_cb.as_ref().map(Arc::clone)
    }

    fn stdio_monitor_cb(&self) -> Option<ByteCb> {
        self.stdio_monitor_cb.as_ref().map(Arc::clone)
    }
}

fn driver_error<'a>(
    board: &'a str,
    phase: &'static str,
) -> impl FnOnce(machina_hw_core::dt::DtError) -> PlatformError + 'a {
    move |source| PlatformError::Driver {
        board: board.to_string(),
        phase,
        source,
    }
}

/// Builds a [`Machine`] from a compiled, fixed-up [`DeviceTree`].
fn build_machine_from_tree(
    board: String,
    tree: DeviceTree,
    options: &MachineOptions,
    backends: &dyn DtBackends,
) -> Result<Machine, PlatformError> {
    let registry = driver_registry()
        .map_err(|source| PlatformError::Registry { source })?;
    let serials = resolve_serials(&tree, &options.serials, options.nographic)?
        .with_stdio_hooks(
            backends.stdio_quit_cb(),
            backends.stdio_monitor_cb(),
        );
    for (&index, slot) in &options.custom_serials {
        if let Some(chardev) = slot.lock().expect("custom serial slot").take() {
            serials.install_custom_chardev(index, chardev)?;
        }
    }
    let stop_signal = Arc::new(StopSignal::new());
    let power_request: Arc<Mutex<Option<PowerRequest>>> =
        Arc::new(Mutex::new(None));
    let outer_power = backends.power();
    let power_handle: Option<PowerHandle> = outer_power.map(|outer| {
        let stop = Arc::clone(&stop_signal);
        let slot = Arc::clone(&power_request);
        let handle: PowerHandle = Arc::new(move |req: PowerRequest| {
            *slot.lock().expect("power_request lock") = Some(req);
            outer(req);
            stop.stop();
        });
        handle
    });
    let machine_backends = MachineBackends {
        inner: backends,
        serials: &serials,
        power_handle,
        failure: Mutex::new(None),
    };

    let mut sysbus = SysBus::new(SYSBUS_NAME);
    let build =
        DtBuild::probe_all(&tree, &registry, &mut sysbus, &machine_backends)
            .map_err(driver_error(&board, "probe"))?;
    if let Some(err) = machine_backends.failure.lock().expect("failure").take()
    {
        return Err(err);
    }
    build
        .connect_all(&mut sysbus)
        .map_err(driver_error(&board, "connect"))?;

    let mut address_space =
        AddressSpace::new(MemoryRegion::container("system", u64::MAX));
    build
        .post_build_all(&mut sysbus, &mut address_space)
        .map_err(driver_error(&board, "post-build"))?;

    let clocks = Arc::clone(build.clocks());
    let instances: Vec<DtInstance> = build
        .instances()
        .iter()
        .map(|instance| DtInstance {
            node: instance.node,
            device: Arc::clone(&instance.device),
        })
        .collect();
    let irq_domains = build.irq_domains().clone();
    let mut unbound = Vec::new();
    for node in &build.plan().unbound {
        let path =
            tree.path(*node)
                .map_err(|source| PlatformError::Devicetree {
                    node: String::from("?"),
                    source,
                })?;
        unbound.push(path.to_string());
    }

    let address_space = Arc::new(address_space);
    for inst in &instances {
        let dev = Arc::clone(&inst.device);
        let any: Arc<dyn std::any::Any + Send + Sync> = dev;
        if let Ok(fw_cfg_dt) = any.downcast::<FwCfgDt>() {
            fw_cfg_dt.attach_dma_space(&address_space);
        }
    }

    let cpus = enabled_cpus(&tree)?;
    let boot =
        prepare_boot_state(&tree, &address_space, &instances, &cpus, options)?;

    let vclock = options
        .virtual_time
        .map(|cfg| Arc::new(VirtualClock::new(cfg)));
    if let (Some(ref vc), Some(ref sq)) = (&vclock, &options.stimulus_queue) {
        sq.attach_virtual_clock(Arc::clone(vc));
    }
    let symbol_table = options.symbol_table.clone().or_else(|| {
        if machina_util::trace::func_trace_enabled() {
            load_elf_symbols_from_options(options)
        } else {
            None
        }
    });

    Ok(Machine {
        board,
        tree,
        sysbus,
        address_space,
        clocks,
        instances,
        irq_domains,
        unbound,
        cpus,
        serials,
        boot,
        bios: options.bios.clone(),
        stop_signal,
        power_request,
        virtual_time: options.virtual_time,
        vclock,
        external_domain: None,
        symbol_table,
        stimulus_queue: options.stimulus_queue.clone(),
    })
}

fn populate_fw_cfg(
    instances: &[DtInstance],
    cpus: &[CpuRef],
    options: &MachineOptions,
) -> Result<(), PlatformError> {
    let fw_cfg = instances.iter().find_map(|inst| {
        let dev = Arc::clone(&inst.device);
        let any: Arc<dyn std::any::Any + Send + Sync> = dev;
        any.downcast::<FwCfgDt>().ok()
    });
    let Some(fw_cfg_dt) = fw_cfg else {
        return Ok(());
    };
    let fw_cfg = fw_cfg_dt.device();
    let ram_total: u64 = instances
        .iter()
        .filter_map(|inst| {
            let dev = Arc::clone(&inst.device);
            let any: Arc<dyn std::any::Any + Send + Sync> = dev;
            any.downcast::<MemoryDt>().ok()
        })
        .filter(|m| m.is_writable())
        .map(|m| m.ranges().iter().map(|(_, b)| b.size()).sum::<u64>())
        .sum();
    let cpu_count = u16::try_from(cpus.len()).unwrap_or(u16::MAX);
    fw_cfg.add_i16(fw_cfg_keys::NB_CPUS, cpu_count);
    fw_cfg.add_i16(fw_cfg_keys::MAX_CPUS, cpu_count);
    fw_cfg.add_i16(fw_cfg_keys::NOGRAPHIC, 1);
    fw_cfg.add_i64(fw_cfg_keys::RAM_SIZE, ram_total);
    fw_cfg.add_file(0x0020, "etc/boot-fail-wait", 0u32.to_le_bytes().to_vec());

    // Populate ARM64 ACPI 6.3 tables + BIOS linker/loader script for EDK2
    // AcpiPlatformDxe when the machine uses ARM64 CPUs.
    let has_arm_cpu = instances.iter().any(|inst| {
        let dev = Arc::clone(&inst.device);
        let any: Arc<dyn std::any::Any + Send + Sync> = dev;
        any.downcast::<machina_hw_arm::dt::ArmCpuDt>().is_ok()
    });
    if has_arm_cpu {
        let acpi_cfg = crate::acpi::Arm64AcpiConfig {
            num_cpus: u32::try_from(cpus.len()).unwrap_or(1).max(1),
            gicd_base: 0x0800_0000,
            gicr_base: 0x080A_0000,
            gicr_size: 0x0008_0000,
            its_base: Some(0x0808_0000),
            uart_base: 0x0900_0000,
            uart_gsiv: 33,
            rtc_base: Some(0x0901_0000),
            rtc_gsiv: 34,
            pcie_ecam_base: 0x3000_0000,
            pcie_ecam_size: 0x0100_0000,
            pcie_mmio32_base: 0x1000_0000,
            pcie_mmio32_size: 0x2000_0000,
            pcie_mmio64_base: Some((0x80_0000_0000, 0x8000_0000)),
            pcie_irq_base: 35,
        };
        let blobs = crate::acpi::build_arm64_acpi(&acpi_cfg);
        fw_cfg.add_file(0x0021, "etc/acpi/tables", blobs.tables);
        fw_cfg.add_file(0x0022, "etc/acpi/rsdp", blobs.rsdp);
        fw_cfg.add_file(0x0023, "etc/table-loader", blobs.table_loader);
    }

    if let Some(ref kernel_path) = options.kernel {
        let data =
            std::fs::read(kernel_path).map_err(|source| PlatformError::Io {
                path: kernel_path.clone(),
                source,
            })?;
        if let Ok(len) = u32::try_from(data.len()) {
            fw_cfg.add_i32(fw_cfg_keys::KERNEL_SIZE, len);
            fw_cfg.add_bytes(fw_cfg_keys::KERNEL_DATA, data);
        }
    }
    if let Some(ref cmdline) = options.cmdline {
        if !cmdline.is_empty() {
            let mut bytes = cmdline.as_bytes().to_vec();
            bytes.push(0);
            if let Ok(len) = u32::try_from(bytes.len()) {
                fw_cfg.add_i32(fw_cfg_keys::CMDLINE_SIZE, len);
                fw_cfg.add_bytes(fw_cfg_keys::CMDLINE_DATA, bytes);
            }
        }
    }
    if let Some(ref initrd_path) = options.initrd {
        let data =
            std::fs::read(initrd_path).map_err(|source| PlatformError::Io {
                path: initrd_path.clone(),
                source,
            })?;
        if let Ok(len) = u32::try_from(data.len()) {
            fw_cfg.add_i32(fw_cfg_keys::INITRD_SIZE, len);
            fw_cfg.add_bytes(fw_cfg_keys::INITRD_DATA, data);
        }
    }
    Ok(())
}

fn prepare_boot_state(
    tree: &DeviceTree,
    address_space: &AddressSpace,
    instances: &[DtInstance],
    cpus: &[CpuRef],
    options: &MachineOptions,
) -> Result<BootState, PlatformError> {
    let protocol_id = BootProtocolId::from_tree(tree)?;
    let mut boot = if options.kernel.is_none()
        && !options.loaders.is_empty()
        && protocol_id == BootProtocolId::Elf
    {
        // Payloads are supplied solely through `-device loader`.
        BootState::all_off(cpus.len())
    } else {
        let mut boot_options = BootOptions::new(select_boot_cpu(tree)?);
        boot_options.bios.clone_from(&options.bios);
        boot_options.kernel.clone_from(&options.kernel);
        boot_options.initrd.clone_from(&options.initrd);
        boot_options.cmdline.clone_from(&options.cmdline);
        boot_options.dtb.clone_from(&options.dtb);
        run_boot(tree, address_space, &boot_options)?
    };
    populate_fw_cfg(instances, cpus, options)?;
    apply_loaders(&options.loaders, tree, address_space, &mut boot)
        .map_err(|source| PlatformError::Loader { source })?;
    // Honor `machina,start-powered-off` on any CPU not explicitly marked off.
    for (idx, cpu_ref) in cpus.iter().enumerate() {
        if tree.get_bool(cpu_ref.node, "machina,start-powered-off") {
            boot.cpus[idx].power = CpuPower::Off;
        }
    }
    Ok(boot)
}

/// Builds the machine of a board target.
///
/// The steps run in the order the devices expect: the devicetree is built,
/// every enabled node is probed by its driver, the devices are connected to
/// their interrupt controllers, the address space is created, the devices
/// are mapped into it in the post-build phase and the boot protocol the tree
/// names loads the guest. The serial backends are resolved right after the
/// tree is built, because a UART takes its backend while it is probed; a
/// backend the embedder supplies through `backends` wins over them.
///
/// # Errors
///
/// Returns the errors of building the tree, of resolving the serial
/// backends and of the boot protocol, and a [`PlatformError::Driver`]
/// naming the board and the node at fault when a driver fails.
pub fn build_machine(
    root: &HwRoot,
    target: &ResolvedTarget,
    options: &MachineOptions,
    backends: &dyn DtBackends,
) -> Result<Machine, PlatformError> {
    let board = target.board.file.board.name.clone();
    let tree = options_tree(root, target, options)?;
    build_machine_from_tree(board, tree, options, backends)
}

/// Builds a machine directly from an arbitrary `.dts` file.
///
/// Any enabled node whose `compatible` is registered in
/// [`driver_registry`](crate::driver_registry) is probed, wired, and mapped
/// without requiring board-specific Rust code.
///
/// # Errors
///
/// Returns compilation, overlay, fixup, driver, boot, or loader errors.
pub fn build_machine_from_dts(
    dts_path: &Path,
    root: Option<&HwRoot>,
    options: &MachineOptions,
    backends: &dyn DtBackends,
) -> Result<Machine, PlatformError> {
    let board = dts_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("custom")
        .to_string();
    let snippets: Vec<&str> =
        options.snippets.iter().map(String::as_str).collect();
    let tree = build_devicetree_from_dts(
        dts_path,
        root,
        &snippets,
        &options.overlays,
        &options.fixups,
    )?;
    build_machine_from_tree(board, tree, options, backends)
}

/// Builds a machine directly from a prebuilt `.dtb` file.
///
/// # Errors
///
/// Returns DTB parsing, overlay, fixup, driver, boot, or loader errors.
pub fn build_machine_from_dtb(
    dtb_path: &Path,
    options: &MachineOptions,
    backends: &dyn DtBackends,
) -> Result<Machine, PlatformError> {
    let board = dtb_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("custom")
        .to_string();
    let snippets: Vec<&str> =
        options.snippets.iter().map(String::as_str).collect();
    let tree = build_devicetree_from_dtb(
        dtb_path,
        &snippets,
        &options.overlays,
        &options.fixups,
    )?;
    build_machine_from_tree(board, tree, options, backends)
}
