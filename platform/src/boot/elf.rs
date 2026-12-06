//! The `elf` boot protocol.

use machina_dt::DeviceTree;
use machina_hw_core::loader;
use machina_memory::AddressSpace;

use super::enabled_cpus;
use super::BootOptions;
use super::BootProtocol;
use super::BootProtocolId;
use super::BootState;
use super::CpuBootState;
use crate::error::PlatformError;

/// Loads the `-kernel` ELF into guest memory and starts the boot CPU at its
/// entry point; every other CPU stays powered off.
///
/// An ET_DYN image is loaded at the start of the first memory range, an
/// ET_EXEC image at its program-header addresses. Every segment must lie in
/// a memory range of the devicetree.
#[derive(Debug, Clone, Copy, Default)]
pub struct ElfBoot;

/// Returns the `reg` ranges of the enabled memory nodes, in tree order.
fn memory_ranges(tree: &DeviceTree) -> Result<Vec<(u64, u64)>, PlatformError> {
    let root = tree.root();
    let dt_err = |node: &str, source| PlatformError::Devicetree {
        node: node.to_string(),
        source,
    };
    let mut ranges = Vec::new();
    for &node in tree.children(root).map_err(|e| dt_err("/", e))? {
        let is_memory = tree
            .get_str(node, "device_type")
            .is_ok_and(|t| t == "memory");
        if !is_memory || !tree.is_enabled(node) {
            continue;
        }
        let path = tree.path(node).map_err(|e| dt_err("?", e))?;
        for reg in tree.mmio_ranges(node).map_err(|e| dt_err(path, e))? {
            if reg.size > 0 {
                ranges.push((reg.addr, reg.addr.saturating_add(reg.size)));
            }
        }
    }
    Ok(ranges)
}

impl BootProtocol for ElfBoot {
    fn id(&self) -> BootProtocolId {
        BootProtocolId::Elf
    }

    fn boot(
        &self,
        tree: &DeviceTree,
        address_space: &AddressSpace,
        options: &BootOptions,
    ) -> Result<BootState, PlatformError> {
        let file = options.kernel.as_ref().ok_or(
            PlatformError::BootKernelMissing {
                protocol: self.id().name(),
            },
        )?;
        let cpus = enabled_cpus(tree)?;
        if options.boot_cpu.index >= cpus.len() {
            return Err(PlatformError::UnknownBootCpu {
                reference: options.boot_cpu.path.clone(),
            });
        }
        let data = std::fs::read(file).map_err(|source| PlatformError::Io {
            path: file.clone(),
            source,
        })?;
        let ranges = memory_ranges(tree)?;
        let base = ranges.first().ok_or(PlatformError::BootNoMemory)?.0;
        let not_elf = |reason: String| PlatformError::BootNotElf {
            file: file.clone(),
            reason,
        };
        let segments = loader::elf_load_ranges(&data, base).map_err(not_elf)?;
        for (start, end) in segments.into_iter().filter(|(s, e)| s < e) {
            if !ranges.iter().any(|&(lo, hi)| lo <= start && end <= hi) {
                return Err(PlatformError::BootSegmentOutsideMemory {
                    file: file.clone(),
                    address: start,
                    end,
                });
            }
        }
        let info =
            loader::load_elf(&data, base, address_space).map_err(not_elf)?;
        let mut state = BootState::all_off(cpus.len());
        state.cpus[options.boot_cpu.index] = CpuBootState::on(info.entry.0);
        Ok(state)
    }
}
