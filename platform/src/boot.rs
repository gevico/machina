//! Boot-protocol layer.
//!
//! A board names its boot protocol in `/chosen/machina,boot-protocol`
//! (default `elf`). The protocol runs after the guest images are loaded and
//! returns the state each CPU starts in: powered on or off, the entry
//! address, the privilege level and the general registers the guest reads
//! its arguments from.
//!
//! The state is architecture-neutral so that every protocol fits it:
//!
//! - `elf` powers the boot CPU on at the ELF entry and leaves the rest off.
//! - `riscv-fw-dynamic` and `k230-sdk` start the boot CPU in machine mode at
//!   a reset vector or firmware entry, with the hart id and the devicetree
//!   address in `a0`/`a1` (GPR 10 and 11).
//! - `loongarch-linux` starts the boot CPU at the kernel entry with the EFI
//!   hand-over values in `a0`..`a2` (GPR 4 to 6) and starts the other CPUs
//!   powered on at the secondary boot code.

use std::path::PathBuf;

use machina_dt::DeviceTree;
use machina_dt::DtError;
use machina_dt::NodeId;
use machina_memory::AddressSpace;

use crate::error::PlatformError;

mod aarch64_uefi;
mod elf;
mod k230_sdk;
mod loongarch_linux;
mod riscv_common;
mod riscv_fw_dynamic;

pub use aarch64_uefi::Aarch64UefiBoot;
pub use elf::ElfBoot;
pub use k230_sdk::K230SdkBoot;
pub use loongarch_linux::LoongarchLinuxBoot;
pub use riscv_fw_dynamic::RiscvFwDynamicBoot;

const CHOSEN: &str = "/chosen";
const CPUS: &str = "/cpus";
const PROTOCOL_PROPERTY: &str = "machina,boot-protocol";
const BOOT_CPU_PROPERTY: &str = "machina,boot-cpu";

/// A boot protocol machina knows by name.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BootProtocolId {
    /// Load the `-kernel` ELF and start the boot CPU at its entry.
    Elf,
    /// RISC-V firmware hand-over through `fw_dynamic_info`.
    RiscvFwDynamic,
    /// Canaan K230 SDK boot ROM flow.
    K230Sdk,
    /// LoongArch direct Linux kernel boot with EFI hand-over data.
    LoongarchLinux,
    /// ARM64 UEFI flash firmware or ELF kernel boot.
    Aarch64Uefi,
}

impl BootProtocolId {
    /// Every protocol, in the order they are listed in messages.
    pub const ALL: [Self; 5] = [
        Self::Elf,
        Self::RiscvFwDynamic,
        Self::K230Sdk,
        Self::LoongarchLinux,
        Self::Aarch64Uefi,
    ];

    /// The protocol used when the devicetree names none.
    pub const DEFAULT: Self = Self::Elf;

    /// The name used in `/chosen/machina,boot-protocol`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Elf => "elf",
            Self::RiscvFwDynamic => "riscv-fw-dynamic",
            Self::K230Sdk => "k230-sdk",
            Self::LoongarchLinux => "loongarch-linux",
            Self::Aarch64Uefi => "aarch64-uefi",
        }
    }

    /// The protocol names joined for an error message.
    pub(crate) fn known() -> String {
        let names: Vec<&str> = Self::ALL.iter().map(|id| id.name()).collect();
        names.join(", ")
    }

    /// Parses a protocol name.
    ///
    /// # Errors
    ///
    /// Returns [`PlatformError::UnknownBootProtocol`] naming the value when
    /// it is not a protocol machina knows.
    pub fn parse(value: &str) -> Result<Self, PlatformError> {
        Self::ALL
            .into_iter()
            .find(|id| id.name() == value)
            .ok_or_else(|| PlatformError::UnknownBootProtocol {
                value: value.to_string(),
            })
    }

    /// Reads the protocol from `/chosen/machina,boot-protocol`, defaulting
    /// to `elf` when the node or the property is absent.
    ///
    /// # Errors
    ///
    /// Returns [`PlatformError::UnknownBootProtocol`] for an unknown value
    /// and a devicetree error when the property is not a string.
    pub fn from_tree(tree: &DeviceTree) -> Result<Self, PlatformError> {
        let Some(chosen) = tree.node_by_path(CHOSEN) else {
            return Ok(Self::DEFAULT);
        };
        match tree.get_str(chosen, PROTOCOL_PROPERTY) {
            Ok(value) => Self::parse(value),
            Err(DtError::PropertyNotFound { .. }) => Ok(Self::DEFAULT),
            Err(source) => Err(PlatformError::Devicetree {
                node: CHOSEN.to_string(),
                source,
            }),
        }
    }
}

/// An enabled CPU of the devicetree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuRef {
    /// Position among the enabled CPUs in devicetree order; the index into
    /// [`BootState::cpus`].
    pub index: usize,
    /// The CPU node.
    pub node: NodeId,
    /// Path of the CPU node.
    pub path: String,
}

fn dt_err(node: &str, source: DtError) -> PlatformError {
    PlatformError::Devicetree {
        node: node.to_string(),
        source,
    }
}

/// Returns the `device_type = "cpu"` children of `/cpus` in devicetree
/// order, disabled ones included.
fn cpu_nodes(tree: &DeviceTree) -> Result<Vec<NodeId>, PlatformError> {
    let cpus = tree.node_by_path(CPUS).ok_or(PlatformError::NoCpus)?;
    let children = tree.children(cpus).map_err(|e| dt_err(CPUS, e))?;
    Ok(children
        .iter()
        .copied()
        .filter(|&node| {
            tree.get_str(node, "device_type").is_ok_and(|t| t == "cpu")
        })
        .collect())
}

fn node_path(tree: &DeviceTree, node: NodeId) -> Result<String, PlatformError> {
    tree.path(node)
        .map(str::to_string)
        .map_err(|e| dt_err("?", e))
}

/// Returns the enabled CPUs in devicetree order.
///
/// # Errors
///
/// Returns [`PlatformError::NoCpus`] when the tree has no `/cpus` node.
pub fn enabled_cpus(tree: &DeviceTree) -> Result<Vec<CpuRef>, PlatformError> {
    let mut cpus = Vec::new();
    for node in cpu_nodes(tree)? {
        if tree.is_enabled(node) {
            cpus.push(CpuRef {
                index: cpus.len(),
                node,
                path: node_path(tree, node)?,
            });
        }
    }
    Ok(cpus)
}

/// Selects the boot CPU: the CPU `/chosen/machina,boot-cpu` references by
/// phandle, or the first enabled CPU when the property is absent.
///
/// # Errors
///
/// Returns [`PlatformError::UnknownBootCpu`] when the reference is not a
/// CPU of `/cpus`, [`PlatformError::DisabledBootCpu`] when the CPU is
/// disabled and [`PlatformError::NoBootCpu`] when no CPU is enabled.
pub fn select_boot_cpu(tree: &DeviceTree) -> Result<CpuRef, PlatformError> {
    let enabled = enabled_cpus(tree)?;
    let reference = tree.node_by_path(CHOSEN).and_then(|chosen| {
        match tree.get_u32(chosen, BOOT_CPU_PROPERTY) {
            Err(DtError::PropertyNotFound { .. }) => None,
            other => Some(other),
        }
    });
    let Some(reference) = reference else {
        return enabled.into_iter().next().ok_or(PlatformError::NoBootCpu);
    };
    let phandle = reference.map_err(|e| dt_err(CHOSEN, e))?;
    let unknown =
        |what: String| PlatformError::UnknownBootCpu { reference: what };
    let node = tree
        .node_by_phandle(phandle)
        .ok_or_else(|| unknown(format!("phandle {phandle:#x}")))?;
    if let Some(cpu) = enabled.into_iter().find(|cpu| cpu.node == node) {
        return Ok(cpu);
    }
    let path = node_path(tree, node)?;
    if cpu_nodes(tree)?.contains(&node) {
        Err(PlatformError::DisabledBootCpu { node: path })
    } else {
        Err(unknown(path))
    }
}

/// Whether a CPU runs from reset or waits to be powered on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CpuPower {
    /// The CPU starts executing at its entry.
    On,
    /// The CPU stays off until the guest powers it on.
    Off,
}

/// The privilege level a CPU starts in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum BootPrivilege {
    /// The reset privilege level of the ISA.
    #[default]
    Reset,
    /// RISC-V machine mode.
    Machine,
    /// RISC-V supervisor mode.
    Supervisor,
}

/// How `-bios` selects firmware for protocols that use one.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum BiosMode {
    /// Load the board's default firmware (embedded or from the data dirs).
    #[default]
    Default,
    /// Skip external firmware and start the kernel in supervisor mode under
    /// the host's built-in SBI handler (`-bios builtin`).
    Builtin,
    /// Load no firmware (`-bios none`).
    None,
    /// Load firmware from a host file (`-bios <path>`).
    File(PathBuf),
}

impl BiosMode {
    /// Parses a `-bios` argument string.
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value {
            "none" => Self::None,
            "builtin" => Self::Builtin,
            other => Self::File(PathBuf::from(other)),
        }
    }
}

/// The state one CPU starts in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuBootState {
    /// Whether the CPU runs from reset.
    pub power: CpuPower,
    /// Address the CPU starts executing at.
    pub entry: u64,
    /// Privilege level at entry.
    pub privilege: BootPrivilege,
    /// General registers the guest starts with as `(index, value)`; the
    /// index is the ISA register number, `a0` being 10 on RISC-V and 4 on
    /// LoongArch.
    pub gprs: Vec<(u32, u64)>,
    /// Initial control/status registers as `(address, value)`, e.g. RISC-V
    /// `medeleg`/`mideleg`/`mie`/PMP registers in builtin SBI mode.
    pub csrs: Vec<(u32, u64)>,
}

impl CpuBootState {
    /// A powered-off CPU with no entry and no register values.
    #[must_use]
    pub const fn off() -> Self {
        Self {
            power: CpuPower::Off,
            entry: 0,
            privilege: BootPrivilege::Reset,
            gprs: Vec::new(),
            csrs: Vec::new(),
        }
    }

    /// A powered-on CPU starting at `entry` with no register values.
    #[must_use]
    pub const fn on(entry: u64) -> Self {
        Self {
            power: CpuPower::On,
            entry,
            privilege: BootPrivilege::Reset,
            gprs: Vec::new(),
            csrs: Vec::new(),
        }
    }
}

/// The state every CPU starts in after a boot protocol ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootState {
    /// One entry per enabled CPU in devicetree order, indexed by
    /// [`CpuRef::index`].
    pub cpus: Vec<CpuBootState>,
    /// Finalized guest DTB blob placed into guest memory, if the protocol
    /// built or fixed up one.
    pub guest_dtb: Option<Vec<u8>>,
    /// Guest physical address where [`Self::guest_dtb`] was placed, if any.
    pub dtb_addr: Option<u64>,
}

impl BootState {
    /// A state with `count` CPUs powered off.
    #[must_use]
    pub fn all_off(count: usize) -> Self {
        Self {
            cpus: vec![CpuBootState::off(); count],
            guest_dtb: None,
            dtb_addr: None,
        }
    }
}

/// What a boot needs besides the devicetree and the address space.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootOptions {
    /// The `-bios` firmware selection.
    pub bios: BiosMode,
    /// The `-kernel` image.
    pub kernel: Option<PathBuf>,
    /// The `-initrd` image.
    pub initrd: Option<PathBuf>,
    /// The `-append` command line.
    pub cmdline: Option<String>,
    /// The `-dtb` external devicetree blob to fix up instead of the board
    /// tree.
    pub dtb: Option<PathBuf>,
    /// The CPU that runs the boot flow.
    pub boot_cpu: CpuRef,
}

impl BootOptions {
    /// Options with only the boot CPU set.
    #[must_use]
    pub const fn new(boot_cpu: CpuRef) -> Self {
        Self {
            bios: BiosMode::Default,
            kernel: None,
            initrd: None,
            cmdline: None,
            dtb: None,
            boot_cpu,
        }
    }
}

/// A boot protocol: runs after the guest images are loaded and produces the
/// state the guest starts in.
pub trait BootProtocol {
    /// The protocol identifier.
    fn id(&self) -> BootProtocolId;

    /// Loads what the protocol owns into `address_space` and returns the
    /// start state of every enabled CPU of `tree`.
    ///
    /// # Errors
    ///
    /// Returns an error when an image cannot be loaded or the devicetree
    /// lacks what the protocol needs.
    fn boot(
        &self,
        tree: &DeviceTree,
        address_space: &AddressSpace,
        options: &BootOptions,
    ) -> Result<BootState, PlatformError>;
}

/// Returns the implementation of a protocol.
///
/// # Errors
///
/// Returns [`PlatformError::BootProtocolUnavailable`] for a protocol that
/// has no implementation yet.
pub fn boot_protocol(
    id: BootProtocolId,
) -> Result<Box<dyn BootProtocol>, PlatformError> {
    match id {
        BootProtocolId::Elf => Ok(Box::new(ElfBoot)),
        BootProtocolId::RiscvFwDynamic => Ok(Box::new(RiscvFwDynamicBoot)),
        BootProtocolId::K230Sdk => Ok(Box::new(K230SdkBoot)),
        BootProtocolId::LoongarchLinux => Ok(Box::new(LoongarchLinuxBoot)),
        BootProtocolId::Aarch64Uefi => Ok(Box::new(Aarch64UefiBoot)),
    }
}

/// Runs the boot protocol the devicetree selects.
///
/// # Errors
///
/// Returns the error of reading the protocol or of the protocol itself.
pub fn run_boot(
    tree: &DeviceTree,
    address_space: &AddressSpace,
    options: &BootOptions,
) -> Result<BootState, PlatformError> {
    let id = BootProtocolId::from_tree(tree)?;
    boot_protocol(id)?.boot(tree, address_space, options)
}
