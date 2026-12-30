//! Assembly of a running machine from a board devicetree.
//!
//! [`build_machine`] turns a board target into a machine without any
//! board-specific code: the devicetree is built from the catalog, every
//! node is probed by its driver, the devices are connected to their
//! interrupt controllers and mapped into one address space, and the boot
//! protocol the tree names loads the guest and reports how each CPU starts.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use machina_core::mobject::MObjectInfo;
use machina_dt::{DeviceTree, NodeId};
use machina_hw_core::block::BlockBackend;
use machina_hw_core::bus::SysBus;
use machina_hw_core::chardev::ChardevResolver;
use machina_hw_core::chardev::{CharFrontend, ChardevResolveError};
use machina_hw_core::dt::{
    DtBackends, DtBuild, DtDevice, DtInstance, IrqDomainMap, PowerHandle,
};
use machina_memory::region::MemoryRegion;
use machina_memory::AddressSpace;

use machina_core::machine::NetdevOpts;

use crate::boot::{
    enabled_cpus, run_boot, select_boot_cpu, BootOptions, BootState, CpuRef,
};
use crate::build::build_devicetree;
use crate::error::PlatformError;
use crate::fixup::CliFixups;
use crate::registry::driver_registry;
use crate::root::{HwRoot, ResolvedTarget};
use crate::serial::{resolve_serials, SerialBackends, SerialSpec};

/// Name of the system bus every machine hangs its devices on.
const SYSBUS_NAME: &str = "sysbus0";

/// Everything besides the board that decides how a machine is built.
#[derive(Debug, Clone, Default)]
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
    /// The `-kernel` image.
    pub kernel: Option<PathBuf>,
    /// The `-initrd` image.
    pub initrd: Option<PathBuf>,
    /// The `-append` command line.
    pub cmdline: Option<String>,
}

/// A machine assembled from a board devicetree.
pub struct Machine {
    board: String,
    tree: DeviceTree,
    sysbus: SysBus,
    address_space: AddressSpace,
    instances: Vec<DtInstance>,
    irq_domains: IrqDomainMap,
    unbound: Vec<String>,
    cpus: Vec<CpuRef>,
    serials: SerialBackends,
    boot: BootState,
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

    /// The guest physical address space, for loading images.
    pub fn address_space_mut(&mut self) -> &mut AddressSpace {
        &mut self.address_space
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

    /// The machine description as DTS text.
    ///
    /// # Errors
    ///
    /// Returns an error when the tree cannot be rendered.
    pub fn dts(&self) -> Result<String, PlatformError> {
        tree_to_dts(&self.tree)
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

/// The embedder's backends, with the serial nodes the `-serial` options
/// resolved as the fallback for a character backend.
struct MachineBackends<'a> {
    inner: &'a dyn DtBackends,
    serials: &'a SerialBackends,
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
        self.inner.power()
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
    let registry = driver_registry()
        .map_err(|source| PlatformError::Registry { source })?;
    let tree = options_tree(root, target, options)?;
    let serials = resolve_serials(&tree, &options.serials, options.nographic)?;
    let machine_backends = MachineBackends {
        inner: backends,
        serials: &serials,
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

    let cpus = enabled_cpus(&tree)?;
    let mut boot_options = BootOptions::new(select_boot_cpu(&tree)?);
    boot_options.kernel.clone_from(&options.kernel);
    boot_options.initrd.clone_from(&options.initrd);
    boot_options.cmdline.clone_from(&options.cmdline);
    let boot = run_boot(&tree, &address_space, &boot_options)?;

    Ok(Machine {
        board,
        tree,
        sysbus,
        address_space,
        instances,
        irq_domains,
        unbound,
        cpus,
        serials,
        boot,
    })
}
