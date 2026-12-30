//! The `k230-sdk` boot protocol.
//!
//! Mirrors `hw/riscv/src/k230_boot.rs`, using `machina-dt` for external DTB
//! parsing, memory-window discovery, `/chosen` fixups, and `/memreserve/`
//! preservation:
//! - Default / `-bios <file>` / `-bios none`: loads firmware at DDR base,
//!   kernel inside the external `-dtb` Linux memory window (or DDR base),
//!   optional initrd, and fixed-up user DTB; writes the RV64 reset vector and
//!   OpenSBI `fw_dynamic_info` into the K230 BootROM (`0x9120_0000` or
//!   `/chosen/machina,boot-rom`) and enters M-mode at BootROM base.
//! - `-bios builtin`: loads the kernel directly in the Linux memory window
//!   (or DDR base), places initrd and user DTB, writes a halt stub to
//!   BootROM, and enters S-mode at the kernel entry with `a0 = hartid`,
//!   `a1 = fdt_addr` (0 without `-dtb`), delegation CSRs, and open PMP.

use std::path::Path;

use machina_core::address::GPA;
use machina_dt::{DeviceTree, NodeId};
use machina_hw_core::loader;
use machina_hw_riscv::boot::K230_FW_FILENAME;
use machina_memory::AddressSpace;

use super::riscv_common::{
    align_down_8, align_up_2m, align_up_4k, apply_chosen_fixups,
    builtin_sbi_cpu_state, cpu_hart_id, dt_err, first_memory_range, is_elf,
    load_blob, load_default_firmware, mrom_cpu_state, ranges_overlap,
    read_file, resolve_boot_rom, resolve_firmware_name, write_halt_stub,
    write_reset_vec, LoadedImage, FDT_MARGIN,
};
use super::{
    enabled_cpus, BiosMode, BootOptions, BootProtocol, BootProtocolId,
    BootState,
};
use crate::error::PlatformError;

/// Default K230 BootROM base matching `platform/dts/riscv/canaan/k230.dtsi`.
const DEFAULT_K230_BOOTROM_BASE: u64 = 0x9120_0000;
/// Fallback initrd address when booted without `-kernel`.
const DEFAULT_K230_INITRD_ADDR: u64 = 0x0a10_0000;
/// Maximum offset from kernel base when auto-placing initrd.
const INITRD_MAX_OFFSET: u64 = 512 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
struct MemoryWindow {
    base: u64,
    size: u64,
}

struct LoadedFirmware {
    entry: u64,
    high_addr: u64,
    has_firmware: bool,
}

/// Canaan Kendryte K230 SDK boot protocol (`k230-sdk`).
#[derive(Debug, Clone, Copy, Default)]
pub struct K230SdkBoot;

impl BootProtocol for K230SdkBoot {
    fn id(&self) -> BootProtocolId {
        BootProtocolId::K230Sdk
    }

    fn boot(
        &self,
        tree: &DeviceTree,
        address_space: &AddressSpace,
        options: &BootOptions,
    ) -> Result<BootState, PlatformError> {
        if options.initrd.is_some() && options.dtb.is_none() {
            return Err(PlatformError::BootInvalidOptions {
                protocol: self.id().name(),
                reason: String::from("-initrd requires -dtb"),
            });
        }

        let cpus = enabled_cpus(tree)?;
        if options.boot_cpu.index >= cpus.len() {
            return Err(PlatformError::UnknownBootCpu {
                reference: options.boot_cpu.path.clone(),
            });
        }
        if tree.get_bool(options.boot_cpu.node, "machina,start-powered-off") {
            return Err(PlatformError::BootInvalidOptions {
                protocol: self.id().name(),
                reason: format!(
                    "boot CPU {} has machina,start-powered-off set",
                    options.boot_cpu.path
                ),
            });
        }
        let (ddr_base, ddr_size) = first_memory_range(tree)?;
        let (bootrom_base, rom_in_dt) =
            resolve_boot_rom(tree, DEFAULT_K230_BOOTROM_BASE)?;
        let hart_id = cpu_hart_id(tree, &options.boot_cpu)?;

        let mut user_dt = load_user_dtb(options.dtb.as_deref())?;
        let linux_mem = user_dt
            .as_ref()
            .map(first_dtb_memory_window)
            .transpose()?
            .flatten();

        if options.bios == BiosMode::Builtin {
            return boot_builtin(
                options,
                address_space,
                cpus.len(),
                hart_id,
                ddr_base,
                ddr_size,
                bootrom_base,
                rom_in_dt,
                user_dt,
                linux_mem,
            );
        }

        let fw_name = resolve_firmware_name(tree, K230_FW_FILENAME)?;
        let firmware =
            load_firmware(options, fw_name, ddr_base, address_space)?;
        let kernel = load_kernel(
            options,
            &firmware,
            ddr_base,
            linux_mem,
            address_space,
        )?;
        let initrd_range = load_initrd(
            options,
            kernel.as_ref(),
            ddr_base,
            ddr_size,
            linux_mem,
            address_space,
        )?;
        let (fdt_addr, guest_dtb) = fixup_and_place_dtb(
            user_dt.take(),
            options.cmdline.as_deref(),
            initrd_range,
            ddr_base,
            ddr_size,
            linux_mem,
            address_space,
        )?;

        write_reset_vec(
            address_space,
            bootrom_base,
            firmware.entry,
            fdt_addr,
            kernel.as_ref().map_or(0, |img| img.entry),
            firmware.has_firmware,
            hart_id,
        )?;

        let mut state = BootState::all_off(cpus.len());
        state.cpus[options.boot_cpu.index] = mrom_cpu_state(bootrom_base);
        state.dtb_addr = guest_dtb.as_ref().map(|_| fdt_addr);
        state.guest_dtb = guest_dtb;
        Ok(state)
    }
}

#[allow(clippy::too_many_arguments)]
fn boot_builtin(
    options: &BootOptions,
    address_space: &AddressSpace,
    cpu_count: usize,
    hart_id: u64,
    ddr_base: u64,
    ddr_size: u64,
    bootrom_base: u64,
    rom_in_dt: bool,
    user_dt: Option<DeviceTree>,
    linux_mem: Option<MemoryWindow>,
) -> Result<BootState, PlatformError> {
    let kernel_path =
        options
            .kernel
            .as_ref()
            .ok_or(PlatformError::BootKernelMissing {
                protocol: BootProtocolId::K230Sdk.name(),
            })?;
    let load_addr = linux_mem.map_or(ddr_base, |mem| mem.base);
    let kernel = load_kernel_image(kernel_path, load_addr, address_space)?;
    let initrd_range = load_initrd(
        options,
        Some(&kernel),
        ddr_base,
        ddr_size,
        linux_mem,
        address_space,
    )?;
    let (fdt_addr, guest_dtb) = fixup_and_place_dtb(
        user_dt,
        options.cmdline.as_deref(),
        initrd_range,
        ddr_base,
        ddr_size,
        linux_mem,
        address_space,
    )?;

    write_halt_stub(address_space, bootrom_base, rom_in_dt)?;

    let mut state = BootState::all_off(cpu_count);
    state.cpus[options.boot_cpu.index] =
        builtin_sbi_cpu_state(kernel.entry, hart_id, fdt_addr);
    state.dtb_addr = guest_dtb.as_ref().map(|_| fdt_addr);
    state.guest_dtb = guest_dtb;
    Ok(state)
}

fn load_user_dtb(
    path: Option<&Path>,
) -> Result<Option<DeviceTree>, PlatformError> {
    let Some(path) = path else {
        return Ok(None);
    };
    let blob = read_file(path)?;
    let dt = DeviceTree::from_dtb(&blob).map_err(|source| {
        PlatformError::DtCompile {
            path: path.to_path_buf(),
            source,
        }
    })?;
    Ok(Some(dt))
}

/// Finds the first `memory` (or `memory@...`) node with a non-zero `reg`
/// window in an external SDK DTB.
fn first_dtb_memory_window(
    dt: &DeviceTree,
) -> Result<Option<MemoryWindow>, PlatformError> {
    fn walk(
        dt: &DeviceTree,
        node: NodeId,
    ) -> Result<Option<MemoryWindow>, PlatformError> {
        let name = dt.name(node).map_err(|e| dt_err("?", e))?;
        if node != dt.root() && name.split('@').next() == Some("memory") {
            if let Ok(regs) = dt.reg(node) {
                if let Some(first) = regs.first().filter(|r| r.size != 0) {
                    return Ok(Some(MemoryWindow {
                        base: first.addr,
                        size: first.size,
                    }));
                }
            }
        }
        let path = dt.path(node).map_err(|e| dt_err("?", e))?.to_string();
        for &child in dt.children(node).map_err(|e| dt_err(&path, e))? {
            if let Some(found) = walk(dt, child)? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }

    walk(dt, dt.root())
}

fn load_firmware(
    options: &BootOptions,
    fw_name: &str,
    ddr_base: u64,
    address_space: &AddressSpace,
) -> Result<LoadedFirmware, PlatformError> {
    match &options.bios {
        BiosMode::None => Ok(LoadedFirmware {
            entry: ddr_base,
            high_addr: ddr_base,
            has_firmware: false,
        }),
        BiosMode::File(path) => {
            let data = read_file(path)?;
            let img = load_blob(&data, Some(path), ddr_base, address_space)?;
            Ok(LoadedFirmware {
                entry: img.entry,
                high_addr: img.high_addr,
                has_firmware: true,
            })
        }
        BiosMode::Default => {
            let img = load_default_firmware(fw_name, ddr_base, address_space)?;
            Ok(LoadedFirmware {
                entry: img.entry,
                high_addr: img.high_addr,
                has_firmware: true,
            })
        }
        BiosMode::Builtin => unreachable!(),
    }
}

fn load_kernel_image(
    path: &Path,
    load_addr: u64,
    address_space: &AddressSpace,
) -> Result<LoadedImage, PlatformError> {
    let data = read_file(path)?;
    let map_err = |reason: String| PlatformError::BootImageLoad {
        file: Some(path.to_path_buf()),
        reason,
    };
    if is_elf(&data) {
        let info = loader::load_elf(&data, load_addr, address_space)
            .map_err(map_err)?;
        let entry =
            loader::elf_phys_entry(&data, info.entry.0).unwrap_or(info.entry.0);
        Ok(LoadedImage {
            entry,
            low_addr: info.low_addr,
            high_addr: info.high_addr,
        })
    } else {
        let info =
            loader::load_binary(&data, GPA::new(load_addr), address_space)
                .map_err(map_err)?;
        Ok(LoadedImage {
            entry: info.entry.0,
            low_addr: load_addr,
            high_addr: info.high_addr,
        })
    }
}

fn load_kernel(
    options: &BootOptions,
    firmware: &LoadedFirmware,
    ddr_base: u64,
    linux_mem: Option<MemoryWindow>,
    address_space: &AddressSpace,
) -> Result<Option<LoadedImage>, PlatformError> {
    let Some(path) = &options.kernel else {
        return Ok(None);
    };
    let mem_base = linux_mem.map_or(ddr_base, |mem| mem.base);
    let load_addr = if firmware.has_firmware {
        align_up_2m(firmware.high_addr).max(mem_base)
    } else {
        mem_base
    };
    Ok(Some(load_kernel_image(path, load_addr, address_space)?))
}

fn load_initrd(
    options: &BootOptions,
    kernel: Option<&LoadedImage>,
    ddr_base: u64,
    ddr_size: u64,
    linux_mem: Option<MemoryWindow>,
    address_space: &AddressSpace,
) -> Result<Option<(u64, u64)>, PlatformError> {
    let Some(path) = &options.initrd else {
        return Ok(None);
    };
    let mem_base = linux_mem.map_or(ddr_base, |mem| mem.base);
    let mem_size = linux_mem.map_or(ddr_size, |mem| mem.size);
    let mem_end = mem_base.checked_add(mem_size).ok_or_else(|| {
        PlatformError::BootImageLoad {
            file: Some(path.clone()),
            reason: String::from("K230 Linux memory window end overflows u64"),
        }
    })?;
    let data = read_file(path)?;

    let start = if let Some(kernel) = kernel {
        let offset = (mem_size / 2).min(INITRD_MAX_OFFSET);
        let base = kernel.low_addr.checked_add(offset).ok_or_else(|| {
            PlatformError::BootImageLoad {
                file: Some(path.clone()),
                reason: String::from("K230 initrd start overflows u64"),
            }
        })?;
        align_up_4k(base.max(kernel.high_addr).max(mem_base))
    } else {
        DEFAULT_K230_INITRD_ADDR
    };
    let end = start.checked_add(data.len() as u64).ok_or_else(|| {
        PlatformError::BootImageLoad {
            file: Some(path.clone()),
            reason: String::from("K230 initrd range end overflows u64"),
        }
    })?;
    if start < mem_base || end > mem_end {
        return Err(PlatformError::BootImageLoad {
            file: Some(path.clone()),
            reason: String::from("K230 initrd exceeds Linux memory window"),
        });
    }
    loader::load_binary(&data, GPA::new(start), address_space).map_err(
        |reason| PlatformError::BootImageLoad {
            file: Some(path.clone()),
            reason,
        },
    )?;
    Ok(Some((start, end)))
}

fn fixup_and_place_dtb(
    user_dt: Option<DeviceTree>,
    cmdline: Option<&str>,
    initrd_range: Option<(u64, u64)>,
    ddr_base: u64,
    ddr_size: u64,
    linux_mem: Option<MemoryWindow>,
    address_space: &AddressSpace,
) -> Result<(u64, Option<Vec<u8>>), PlatformError> {
    let Some(mut dt) = user_dt else {
        return Ok((0, None));
    };
    apply_chosen_fixups(&mut dt, cmdline, initrd_range)?;
    let fixed = dt.to_dtb();
    let addr = place_dtb(
        &fixed,
        ddr_base,
        ddr_size,
        initrd_range,
        linux_mem,
        address_space,
    )?;
    Ok((addr, Some(fixed)))
}

fn place_dtb(
    blob: &[u8],
    ddr_base: u64,
    ddr_size: u64,
    initrd_range: Option<(u64, u64)>,
    linux_mem: Option<MemoryWindow>,
    address_space: &AddressSpace,
) -> Result<u64, PlatformError> {
    let len = blob.len() as u64;
    let load_err = |msg: &str| PlatformError::BootImageLoad {
        file: None,
        reason: msg.to_string(),
    };

    if let Some(mem) = linux_mem {
        if len > mem.size {
            return Err(load_err(
                "K230 DTB blob larger than Linux memory window",
            ));
        }
        let mem_end = mem.base.checked_add(mem.size).ok_or_else(|| {
            load_err("K230 Linux memory window end overflows u64")
        })?;
        let mut addr =
            align_down_8(mem_end.checked_sub(len).ok_or_else(|| {
                load_err("K230 DTB does not fit in Linux memory window")
            })?);
        if let Some((initrd_start, initrd_end)) = initrd_range {
            let dtb_end = addr
                .checked_add(len)
                .ok_or_else(|| load_err("K230 DTB range end overflows u64"))?;
            if ranges_overlap(addr, dtb_end, initrd_start, initrd_end) {
                addr = align_down_8(initrd_start.checked_sub(len).ok_or_else(
                    || load_err("K230 DTB does not fit below initrd"),
                )?);
            }
        }
        if addr < mem.base {
            return Err(load_err(
                "K230 DTB does not fit in Linux memory window",
            ));
        }
        let end = addr
            .checked_add(len)
            .ok_or_else(|| load_err("K230 DTB range end overflows u64"))?;
        if let Some((initrd_start, initrd_end)) = initrd_range {
            if ranges_overlap(addr, end, initrd_start, initrd_end) {
                return Err(load_err("K230 DTB overlaps initrd"));
            }
        }
        loader::load_binary(blob, GPA::new(addr), address_space).map_err(
            |reason| PlatformError::BootImageLoad { file: None, reason },
        )?;
        return Ok(addr);
    }

    if len > ddr_size {
        return Err(load_err("K230 DTB blob larger than DDR"));
    }
    let offset = ddr_size
        .checked_sub(FDT_MARGIN + len)
        .ok_or_else(|| load_err("K230 DTB does not fit in DDR"))?
        & !0x7;
    let addr = ddr_base + offset;
    loader::load_binary(blob, GPA::new(addr), address_space).map_err(
        |reason| PlatformError::BootImageLoad { file: None, reason },
    )?;
    Ok(addr)
}
