//! The `aarch64-uefi` boot protocol for ARM64 virtual desktop/server boards.
//!
//! Supports:
//! - `-bios <edk2-aarch64-code.fd>`: loads raw UEFI flash firmware at GPA 0,
//!   writes the compiled guest DTB at the base of RAM (`0x4000_0000`), and
//!   starts CPU 0 at `PC = 0x0`, `X0 = dtb_addr`.
//! - `-kernel <elf>` (without `-bios` file): delegates to [`ElfBoot`].

use machina_core::address::GPA;
use machina_dt::DeviceTree;
use machina_memory::AddressSpace;

use super::elf::ElfBoot;
use super::{
    enabled_cpus, BiosMode, BootOptions, BootProtocol, BootProtocolId,
    BootState, CpuBootState,
};
use crate::error::PlatformError;

/// ARM64 UEFI flash + ELF boot protocol.
#[derive(Debug, Clone, Copy, Default)]
pub struct Aarch64UefiBoot;

fn first_ram_base(tree: &DeviceTree) -> Result<u64, PlatformError> {
    let root = tree.root();
    let dt_err = |node: &str, source| PlatformError::Devicetree {
        node: node.to_string(),
        source,
    };
    for &node in tree.children(root).map_err(|e| dt_err("/", e))? {
        let is_memory = tree
            .get_str(node, "device_type")
            .is_ok_and(|t| t == "memory");
        if !is_memory || !tree.is_enabled(node) {
            continue;
        }
        let path = tree.path(node).map_err(|e| dt_err("?", e))?;
        if let Some(reg) = tree
            .mmio_ranges(node)
            .map_err(|e| dt_err(path, e))?
            .into_iter()
            .find(|r| r.size > 0)
        {
            return Ok(reg.addr);
        }
    }
    Err(PlatformError::BootNoMemory)
}

impl BootProtocol for Aarch64UefiBoot {
    fn id(&self) -> BootProtocolId {
        BootProtocolId::Aarch64Uefi
    }

    fn boot(
        &self,
        tree: &DeviceTree,
        address_space: &AddressSpace,
        options: &BootOptions,
    ) -> Result<BootState, PlatformError> {
        let BiosMode::File(ref fw_path) = options.bios else {
            return ElfBoot.boot(tree, address_space, options);
        };
        let cpus = enabled_cpus(tree)?;
        if options.boot_cpu.index >= cpus.len() {
            return Err(PlatformError::UnknownBootCpu {
                reference: options.boot_cpu.path.clone(),
            });
        }
        let fw_data =
            std::fs::read(fw_path).map_err(|source| PlatformError::Io {
                path: fw_path.clone(),
                source,
            })?;
        if !address_space.write_bytes(GPA::new(0), &fw_data) {
            return Err(PlatformError::Runtime {
                reason: format!(
                    "failed to load UEFI firmware {} ({} bytes) at GPA 0x0",
                    fw_path.display(),
                    fw_data.len()
                ),
            });
        }

        let ram_base = first_ram_base(tree)?;
        let dtb = tree.to_dtb();
        let _ = address_space.write_bytes(GPA::new(ram_base), &dtb);

        let mut state = BootState::all_off(cpus.len());
        let mut boot_cpu = CpuBootState::on(0);
        boot_cpu.gprs.push((0, ram_base));
        state.cpus[options.boot_cpu.index] = boot_cpu;
        state.guest_dtb = Some(dtb);
        Ok(state)
    }
}
