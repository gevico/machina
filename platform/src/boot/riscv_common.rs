//! Shared helpers for RISC-V boot protocols (`riscv-fw-dynamic` and
//! `k230-sdk`).

use std::path::Path;

use machina_core::address::GPA;
use machina_dt::{DeviceTree, DtError, NodeId, PropValue};
use machina_hw_core::loader;
use machina_hw_riscv::boot::{embedded_firmware, find_firmware, DynamicInfo};
use machina_memory::AddressSpace;

use super::{BootPrivilege, CpuBootState, CpuPower, CpuRef};
use crate::error::PlatformError;

pub const CHOSEN: &str = "/chosen";
pub const BOOT_ROM_PROP: &str = "machina,boot-rom";
pub const FIRMWARE_PROP: &str = "machina,firmware";
pub const FDT_MARGIN: u64 = 0x1_0000;
pub const FDT_RESERVE: u64 = 128 * 1024;

// RISC-V architectural register and CSR numbers for builtin SBI hand-off.
pub const REG_A0: u32 = 10;
pub const REG_A1: u32 = 11;
pub const CSR_MEDELEG: u32 = 0x302;
pub const CSR_MIDELEG: u32 = 0x303;
pub const CSR_MIE: u32 = 0x304;
pub const CSR_PMPCFG0: u32 = 0x3A0;
pub const CSR_PMPADDR0: u32 = 0x3B0;

pub const BUILTIN_MEDELEG: u64 = 0xB1FF;
pub const BUILTIN_MIDELEG: u64 = 0x0222;
pub const BUILTIN_MIE: u64 = 1 << 7;
pub const BUILTIN_PMPCFG0: u64 = 0x1F;
pub const BUILTIN_PMPADDR0: u64 = u64::MAX;

/// `jal x0, 0` safety-net halt written to boot ROM in builtin SBI mode.
const HALT_INSN: u32 = 0x0000_006F;

/// Result of loading a firmware or kernel image into guest memory.
#[derive(Debug, Clone, Copy)]
pub struct LoadedImage {
    pub entry: u64,
    pub low_addr: u64,
    pub high_addr: u64,
}

pub fn dt_err(node: &str, source: DtError) -> PlatformError {
    PlatformError::Devicetree {
        node: node.to_string(),
        source,
    }
}

pub fn is_elf(data: &[u8]) -> bool {
    data.starts_with(b"\x7fELF")
}

pub const fn align_up_4k(value: u64) -> u64 {
    (value + 0xfff) & !0xfff
}

pub const fn align_up_2m(value: u64) -> u64 {
    (value + 0x1f_ffff) & !0x1f_ffff
}

pub const fn align_down_8(value: u64) -> u64 {
    value & !0x7
}

pub const fn ranges_overlap(
    a_start: u64,
    a_end: u64,
    b_start: u64,
    b_end: u64,
) -> bool {
    a_start < b_end && b_start < a_end
}

pub fn read_file(path: &Path) -> Result<Vec<u8>, PlatformError> {
    std::fs::read(path).map_err(|source| PlatformError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// Returns the first non-zero `(base, size)` window from enabled top-level
/// `device_type = "memory"` nodes in devicetree order.
pub fn first_memory_range(
    tree: &DeviceTree,
) -> Result<(u64, u64), PlatformError> {
    let root = tree.root();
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
                return Ok((reg.addr, reg.size));
            }
        }
    }
    Err(PlatformError::BootNoMemory)
}

/// Resolves the boot ROM base address.
///
/// Precedence:
/// 1. `/chosen/machina,boot-rom` phandle.
/// 2. First enabled `compatible = "machina,rom"` node.
/// 3. Protocol default `default_base`.
///
/// The returned bool is `true` when the ROM came from the devicetree.
pub fn resolve_boot_rom(
    tree: &DeviceTree,
    default_base: u64,
) -> Result<(u64, bool), PlatformError> {
    if let Some(chosen) = tree.node_by_path(CHOSEN) {
        match tree.get_u32(chosen, BOOT_ROM_PROP) {
            Ok(phandle) => {
                let node = tree.node_by_phandle(phandle).ok_or_else(|| {
                    PlatformError::BootRomInvalid {
                        reference: format!("phandle {phandle:#x}"),
                    }
                })?;
                let path = tree.path(node).map_err(|e| dt_err("?", e))?;
                let ranges =
                    tree.mmio_ranges(node).map_err(|e| dt_err(path, e))?;
                let first = ranges.first().ok_or_else(|| {
                    PlatformError::BootRomInvalid {
                        reference: path.to_string(),
                    }
                })?;
                return Ok((first.addr, true));
            }
            Err(DtError::PropertyNotFound { .. }) => {}
            Err(source) => return Err(dt_err(CHOSEN, source)),
        }
    }
    for node in tree.find_compatible("machina,rom") {
        if !tree.is_enabled(node) {
            continue;
        }
        let path = tree.path(node).map_err(|e| dt_err("?", e))?;
        let ranges = tree.mmio_ranges(node).map_err(|e| dt_err(path, e))?;
        if let Some(first) = ranges.first() {
            return Ok((first.addr, true));
        }
    }
    Ok((default_base, false))
}

/// Reads `/chosen/machina,firmware`, falling back to `default_name`.
pub fn resolve_firmware_name<'a>(
    tree: &'a DeviceTree,
    default_name: &'a str,
) -> Result<&'a str, PlatformError> {
    let Some(chosen) = tree.node_by_path(CHOSEN) else {
        return Ok(default_name);
    };
    match tree.get_str(chosen, FIRMWARE_PROP) {
        Ok(name) => Ok(name),
        Err(DtError::PropertyNotFound { .. }) => Ok(default_name),
        Err(source) => Err(dt_err(CHOSEN, source)),
    }
}

/// Reads a `u32` or `u64` scalar property from `node`.
pub fn read_optional_u64_prop(
    tree: &DeviceTree,
    node: NodeId,
    name: &str,
) -> Result<Option<u64>, PlatformError> {
    let path = tree.path(node).map_err(|e| dt_err("?", e))?;
    let bytes = match tree.property(node, name) {
        Ok(bytes) => bytes,
        Err(DtError::PropertyNotFound { .. }) => return Ok(None),
        Err(source) => return Err(dt_err(path, source)),
    };
    match bytes.len() {
        4 => Ok(Some(u64::from(u32::from_be_bytes(
            bytes.try_into().unwrap(),
        )))),
        8 => Ok(Some(u64::from_be_bytes(bytes.try_into().unwrap()))),
        len => Err(dt_err(
            path,
            DtError::InvalidValue {
                node: path.to_string(),
                name: name.to_string(),
                reason: format!("expected 4 or 8 bytes, got {len}"),
            },
        )),
    }
}

/// Returns the RISC-V hart ID from a CPU node's `reg` property, defaulting
/// to its enabled index.
pub fn cpu_hart_id(
    tree: &DeviceTree,
    cpu: &CpuRef,
) -> Result<u64, PlatformError> {
    Ok(read_optional_u64_prop(tree, cpu.node, "reg")?
        .unwrap_or(cpu.index as u64))
}

/// Loads an ELF or raw binary blob into `address_space` at `load_addr`.
pub fn load_blob(
    data: &[u8],
    file: Option<&Path>,
    load_addr: u64,
    address_space: &AddressSpace,
) -> Result<LoadedImage, PlatformError> {
    let map_err = |reason: String| PlatformError::BootImageLoad {
        file: file.map(Path::to_path_buf),
        reason,
    };
    if is_elf(data) {
        let info = loader::load_elf(data, load_addr, address_space)
            .map_err(map_err)?;
        Ok(LoadedImage {
            entry: info.entry.0,
            low_addr: info.low_addr,
            high_addr: info.high_addr,
        })
    } else {
        let info =
            loader::load_binary(data, GPA::new(load_addr), address_space)
                .map_err(map_err)?;
        Ok(LoadedImage {
            entry: load_addr,
            low_addr: load_addr,
            high_addr: info.high_addr,
        })
    }
}

/// Loads the default firmware named `fw_name` (embedded first, then standard
/// firmware search directories) into `address_space` at `load_addr`.
pub fn load_default_firmware(
    fw_name: &str,
    load_addr: u64,
    address_space: &AddressSpace,
) -> Result<LoadedImage, PlatformError> {
    if let Some(bytes) = embedded_firmware(fw_name) {
        return load_blob(bytes, None, load_addr, address_space);
    }
    if let Some(path) = find_firmware(fw_name) {
        let data = read_file(&path)?;
        return load_blob(&data, Some(&path), load_addr, address_space);
    }
    Err(PlatformError::BootFirmwareMissing {
        name: fw_name.to_string(),
    })
}

/// Applies `/chosen` `bootargs` and `linux,initrd-{start,end}` fixups on a
/// mutable devicetree.
pub fn apply_chosen_fixups(
    dt: &mut DeviceTree,
    cmdline: Option<&str>,
    initrd_range: Option<(u64, u64)>,
) -> Result<NodeId, PlatformError> {
    let root = dt.root();
    let chosen = dt
        .ensure_child(root, "chosen")
        .map_err(|e| dt_err(CHOSEN, e))?;
    if let Some(cmdline) = cmdline {
        dt.set_prop(chosen, "bootargs", PropValue::Str(cmdline.to_string()))
            .map_err(|e| dt_err(CHOSEN, e))?;
    }
    if let Some((start, end)) = initrd_range {
        dt.set_prop(chosen, "linux,initrd-start", PropValue::U64(start))
            .map_err(|e| dt_err(CHOSEN, e))?;
        dt.set_prop(chosen, "linux,initrd-end", PropValue::U64(end))
            .map_err(|e| dt_err(CHOSEN, e))?;
    }
    Ok(chosen)
}

/// Writes the RV64 reset vector and OpenSBI `fw_dynamic_info` (88 bytes) to
/// `rom_base`.
///
/// Layout at `rom_base`:
///   0x00: `auipc  t0, %pcrel_hi(fw_dyn)`  (0x00000297)
///   0x04: `addi   a2, t0, 40`             (0x02828613)
///   0x08: `csrr   a0, mhartid`            (0xf1402573)
///   0x0c: `ld     a1, 32(t0)`             (0x0202b583)
///   0x10: `ld     t0, 24(t0)`             (0x0182b283)
///   0x14: `jr     t0`                     (0x00028067)
///   0x18: `.dword start_addr`
///   0x20: `.dword fdt_addr`
///   0x28: `fw_dynamic_info` (48 bytes)
pub fn write_reset_vec(
    address_space: &AddressSpace,
    rom_base: u64,
    start_addr: u64,
    fdt_addr: u64,
    kernel_entry: u64,
    has_firmware: bool,
    boot_hart: u64,
) -> Result<(), PlatformError> {
    let reset_vec: [u32; 10] = [
        0x0000_0297,
        0x0282_8613,
        0xf140_2573,
        0x0202_b583,
        0x0182_b283,
        0x0002_8067,
        start_addr as u32,
        (start_addr >> 32) as u32,
        fdt_addr as u32,
        (fdt_addr >> 32) as u32,
    ];
    let next_mode = if has_firmware { 1u64 } else { 3u64 };
    let mut dinfo = DynamicInfo::new(kernel_entry, next_mode);
    dinfo.boot_hart = boot_hart;

    let mut payload = [0u8; 88];
    for (i, word) in reset_vec.iter().enumerate() {
        payload[i * 4..i * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    payload[40..88].copy_from_slice(&dinfo.to_bytes());

    if !address_space.write_rom(GPA::new(rom_base), &payload) {
        return Err(PlatformError::BootRomUnmapped {
            address: rom_base,
            size: payload.len() as u64,
        });
    }
    Ok(())
}

/// Writes a 4-byte `jal x0, 0` halt stub at `rom_base`.
///
/// When `required` is `false` and `rom_base` is not mapped, this is a no-op
/// (used when a minimal test tree declares no ROM node in builtin mode).
pub fn write_halt_stub(
    address_space: &AddressSpace,
    rom_base: u64,
    required: bool,
) -> Result<(), PlatformError> {
    let bytes = HALT_INSN.to_le_bytes();
    if !address_space.write_rom(GPA::new(rom_base), &bytes) && required {
        return Err(PlatformError::BootRomUnmapped {
            address: rom_base,
            size: bytes.len() as u64,
        });
    }
    Ok(())
}

/// Boot CPU state for M-mode reset-vector entry at `rom_base`.
pub const fn mrom_cpu_state(rom_base: u64) -> CpuBootState {
    CpuBootState {
        power: CpuPower::On,
        entry: rom_base,
        privilege: BootPrivilege::Machine,
        gprs: Vec::new(),
        csrs: Vec::new(),
    }
}

/// Boot CPU state for direct S-mode kernel entry under builtin SBI.
pub fn builtin_sbi_cpu_state(
    entry: u64,
    hart_id: u64,
    fdt_addr: u64,
) -> CpuBootState {
    CpuBootState {
        power: CpuPower::On,
        entry,
        privilege: BootPrivilege::Supervisor,
        gprs: vec![(REG_A0, hart_id), (REG_A1, fdt_addr)],
        csrs: vec![
            (CSR_MEDELEG, BUILTIN_MEDELEG),
            (CSR_MIDELEG, BUILTIN_MIDELEG),
            (CSR_MIE, BUILTIN_MIE),
            (CSR_PMPCFG0, BUILTIN_PMPCFG0),
            (CSR_PMPADDR0, BUILTIN_PMPADDR0),
        ],
    }
}
