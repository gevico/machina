//! `loongarch-linux` boot protocol: direct Linux kernel boot with EFI
//! hand-over tables, guest devicetree fixups, and secondary-core boot stub.

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use flate2::read::GzDecoder;
use machina_core::address::GPA;
use machina_dt::{DeviceTree, DtError, NodeId, PropValue};
use machina_hw_core::loader;
use machina_memory::AddressSpace;

use super::{
    enabled_cpus, BootOptions, BootPrivilege, BootProtocol, BootProtocolId,
    BootState, CpuBootState, CpuPower,
};
use crate::error::PlatformError;

const PROTOCOL: &str = "loongarch-linux";

const VIRT_RAM_BASE: u64 = 0x9000_0000_0000_0000;
const LOW_PHYS_MASK: u64 = 0x0fff_ffff_ffff_ffff;
const KERNEL_ENTRY_DEFAULT: u64 = 0x9000_0000_0020_0000;
const SECONDARY_BOOT_ENTRY: u64 = VIRT_RAM_BASE + 0x1000;

const LINUX_IMAGE_HEADER_SIZE: usize = 64;
const LINUX_IMAGE_MZ_MAGIC: u16 = 0x5a4d;
const LINUX_IMAGE_PE_MAGIC: u32 = 0x8182_23cd;
const EFI_ZBOOT_HEADER_SIZE: usize = 64;
const EFI_ZBOOT_MAX_DECOMPRESSED_SIZE: u64 = 256 * 1024 * 1024;
const BOOT_PARAM_WINDOW_SIZE: u64 = 0x2_0000;
const BOOT_FDT_OFFSET: u64 = 0x2000;
const BOOT_SYSTEM_TABLE_OFFSET: u64 = 0x1_0000;
const BOOT_CONFIG_TABLE_OFFSET: u64 = 0x1_1000;
const BOOT_MEMMAP_OFFSET: u64 = 0x1_2000;
const BOOT_INITRD_TABLE_OFFSET: u64 = 0x1_3000;
const COMMAND_LINE_SIZE: usize = 4096;
const BOOT_DATA_ALIGN: u64 = 0x1000;
const EFI_BOOT_MODE: u64 = 1;
const EFI_SYSTEM_TABLE_SIGNATURE: u64 = 0x5453_5953_2049_4249;
const EFI_SPECIFICATION_VERSION: u32 = (2 << 16) | 100;
const EFI_SYSTEM_TABLE_SIZE: usize = 120;
const EFI_CONFIG_TABLE_SIZE: usize = 24;
const EFI_BOOT_MEMMAP_SIZE: usize = 40;
const EFI_MEMORY_DESC_SIZE: usize = 40;
const EFI_MEMORY_DESC_VERSION: u32 = 1;
const EFI_RESERVED_MEMORY: u32 = 0;
const EFI_CONVENTIONAL_MEMORY: u32 = 7;
const EFI_PAGE_SIZE: u64 = 4096;
const BOOT_RNG_SEED_SIZE: usize = 32;
const ELF64_EHDR_SIZE: usize = 64;
const ELF64_PHDR_SIZE: usize = 56;
const ELFDATA2LSB: u8 = 1;
const EM_LOONGARCH: u16 = 258;
const ET_EXEC: u16 = 2;
const ET_DYN: u16 = 3;
const PT_LOAD: u32 = 1;

const SECONDARY_BOOT_CODE: [u32; 30] = [
    0x0400_302c,
    0x0380_100c,
    0x0400_0180,
    0x1400_002d,
    0x0380_81ad,
    0x0648_1da0,
    0x1400_002c,
    0x0400_118c,
    0x02ff_fc0c,
    0x1400_002d,
    0x0380_11ad,
    0x0648_19ac,
    0x1400_002d,
    0x0380_81ad,
    0x0648_8000,
    0x0340_0000,
    0x0648_09ac,
    0x43ff_f59f,
    0x1400_002d,
    0x0648_09ac,
    0x1400_002d,
    0x0380_31ad,
    0x0648_19ac,
    0x1400_002c,
    0x0400_1180,
    0x1400_002d,
    0x0380_81ad,
    0x0648_0dac,
    0x0015_0181,
    0x4c00_0020,
];

const DEVICE_TREE_GUID: [u8; 16] = [
    0xd5, 0x21, 0xb6, 0xb1, 0x9c, 0xf1, 0xa5, 0x41, 0x83, 0x0b, 0xd9, 0x15,
    0x2c, 0x69, 0xaa, 0xe0,
];
const LINUX_EFI_BOOT_MEMMAP_GUID: [u8; 16] = [
    0x3f, 0x68, 0x0f, 0x80, 0x8b, 0xd0, 0x3a, 0x42, 0xa2, 0x93, 0x96, 0x5c,
    0x3c, 0x6f, 0xe2, 0xb4,
];
const LINUX_EFI_INITRD_MEDIA_GUID: [u8; 16] = [
    0x27, 0xe4, 0x68, 0x55, 0xfc, 0x68, 0x3d, 0x4f, 0xac, 0x74, 0xca, 0x55,
    0x52, 0x31, 0xcc, 0x68,
];

/// Direct LoongArch Linux kernel boot protocol with EFI tables and DTB.
pub struct LoongarchLinuxBoot;

#[derive(Debug, Clone, Copy)]
struct GuestRange {
    start: u64,
    end: u64,
    label: &'static str,
}

impl GuestRange {
    fn in_ram(
        start: u64,
        len: u64,
        ram_size: u64,
        label: &'static str,
    ) -> Result<Self, PlatformError> {
        let end = start.checked_add(len).ok_or_else(|| {
            invalid_err(format!(
                "LoongArch {label} range overflows address space"
            ))
        })?;
        ensure_ram_range(start, len, ram_size, label)?;
        Ok(Self { start, end, label })
    }

    fn overlaps(self, other: Self) -> bool {
        self.start < other.end && other.start < self.end
    }
}

#[derive(Debug, Clone, Copy)]
enum KernelLoadKind {
    Elf,
    LinuxImage { load_addr: u64 },
    Raw,
}

struct KernelLoadPlan {
    entry: u64,
    ranges: Vec<GuestRange>,
    kind: KernelLoadKind,
}

struct InitrdPlan {
    data: Vec<u8>,
    range: GuestRange,
    len: u64,
}

#[derive(Debug, Clone, Copy)]
struct LinuxImageHeader {
    kernel_entry: u64,
    kernel_size: u64,
    load_offset: u64,
}

fn invalid_err(reason: impl Into<String>) -> PlatformError {
    PlatformError::BootInvalidOptions {
        protocol: PROTOCOL,
        reason: reason.into(),
    }
}

fn load_err(file: Option<&Path>, reason: impl Into<String>) -> PlatformError {
    PlatformError::BootImageLoad {
        file: file.map(Path::to_path_buf),
        reason: reason.into(),
    }
}

fn dt_err(node: &str, source: DtError) -> PlatformError {
    PlatformError::Devicetree {
        node: node.to_string(),
        source,
    }
}

fn is_elf(data: &[u8]) -> bool {
    data.len() >= 4 && data[0..4] == [0x7f, b'E', b'L', b'F']
}

fn read_u16(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes(data[offset..offset + 2].try_into().unwrap())
}

fn read_u32(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

fn read_u64(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}

fn push_le_u32(data: &mut [u8], offset: usize, val: u32) {
    data[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
}

fn push_le_u64(data: &mut [u8], offset: usize, val: u64) {
    data[offset..offset + 8].copy_from_slice(&val.to_le_bytes());
}

fn align_up(value: u64, align: u64) -> Result<u64, PlatformError> {
    value
        .checked_add(align - 1)
        .map(|v| v & !(align - 1))
        .ok_or_else(|| invalid_err("LoongArch boot data alignment overflows"))
}

fn align_down(value: u64, align: u64) -> u64 {
    value & !(align - 1)
}

fn boot_phys_addr(guest_addr: u64) -> u64 {
    guest_addr & LOW_PHYS_MASK
}

fn ram_end(ram_size: u64) -> Result<u64, PlatformError> {
    VIRT_RAM_BASE
        .checked_add(ram_size)
        .ok_or_else(|| invalid_err("LoongArch RAM size overflows"))
}

fn ensure_ram_range(
    addr: u64,
    len: u64,
    ram_size: u64,
    label: &str,
) -> Result<(), PlatformError> {
    let end = addr.checked_add(len).ok_or_else(|| {
        invalid_err(format!("LoongArch {label} range overflows address space"))
    })?;
    let ram_end = ram_end(ram_size)?;
    if addr < VIRT_RAM_BASE || end > ram_end {
        return Err(invalid_err(format!(
            "LoongArch {label} range {addr:#x}..{end:#x} is outside \
             LoongArch RAM {VIRT_RAM_BASE:#x}..{ram_end:#x}"
        )));
    }
    Ok(())
}

/// Verifies that `[guest_addr, guest_addr + len)` lies entirely within one
/// usable (non-MMIO, non-reserved) low RAM window in `usable_ranges`.
fn ensure_in_usable_ram(
    guest_addr: u64,
    len: u64,
    usable_ranges: &[(u64, u64)],
    label: &str,
) -> Result<(), PlatformError> {
    if len == 0 {
        return Ok(());
    }
    let phys_start = boot_phys_addr(guest_addr);
    let phys_end = phys_start.checked_add(len).ok_or_else(|| {
        invalid_err(format!("LoongArch {label} range overflows address space"))
    })?;
    let covered = usable_ranges
        .iter()
        .any(|&(base, size)| phys_start >= base && phys_end <= base + size);
    if !covered {
        return Err(invalid_err(format!(
            "LoongArch {label} range {guest_addr:#x}..{:#x} (phys \
             {phys_start:#x}..{phys_end:#x}) overlaps reserved/MMIO or \
             unmapped space",
            guest_addr.saturating_add(len)
        )));
    }
    Ok(())
}

/// Resolves a canonical LoongArch RAM address (`0x9000_0000_XXXX_XXXX`) to
/// the address mapped in `address_space` (either direct high alias or low
/// physical GPA from `/memory@0`).
fn resolve_as_addr(address_space: &AddressSpace, guest_addr: u64) -> GPA {
    if address_space.is_mapped(GPA::new(guest_addr), 1) {
        GPA::new(guest_addr)
    } else {
        GPA::new(boot_phys_addr(guest_addr))
    }
}

fn write_ram_bytes(
    data: &[u8],
    guest_addr: u64,
    ram_size: u64,
    address_space: &AddressSpace,
    label: &str,
) -> Result<(), PlatformError> {
    ensure_ram_range(guest_addr, data.len() as u64, ram_size, label)?;
    let dst = resolve_as_addr(address_space, guest_addr);
    loader::load_binary(data, dst, address_space)
        .map_err(|reason| load_err(None, format!("{label}: {reason}")))?;
    Ok(())
}

fn normalize_ram_addr(
    value: u64,
    ram_size: u64,
    label: &str,
) -> Result<u64, PlatformError> {
    let end = ram_end(ram_size)?;
    if (VIRT_RAM_BASE..end).contains(&value) {
        return Ok(value);
    }
    let low = value & LOW_PHYS_MASK;
    let addr = VIRT_RAM_BASE.checked_add(low).ok_or_else(|| {
        invalid_err(format!("LoongArch {label} canonical address overflows"))
    })?;
    ensure_ram_range(addr, 1, ram_size, label)?;
    Ok(addr)
}

fn parse_linux_image_header(
    data: &[u8],
) -> Result<Option<LinuxImageHeader>, PlatformError> {
    if data.len() < 2 || read_u16(data, 0) != LINUX_IMAGE_MZ_MAGIC {
        return Ok(None);
    }
    if data.len() < LINUX_IMAGE_HEADER_SIZE {
        return Err(invalid_err(
            "LoongArch Linux Image header is smaller than 64 bytes",
        ));
    }
    let pe_magic = read_u32(data, 56);
    if pe_magic != LINUX_IMAGE_PE_MAGIC {
        return Err(invalid_err(format!(
            "LoongArch Linux Image PE magic {pe_magic:#x} does not match \
             {LINUX_IMAGE_PE_MAGIC:#x}"
        )));
    }
    Ok(Some(LinuxImageHeader {
        kernel_entry: read_u64(data, 8),
        kernel_size: read_u64(data, 16),
        load_offset: read_u64(data, 24),
    }))
}

fn unpack_efi_zboot_image(
    data: &[u8],
    path: &Path,
) -> Result<Option<Vec<u8>>, PlatformError> {
    if data.len() < EFI_ZBOOT_HEADER_SIZE {
        return Ok(None);
    }
    let is_zboot = &data[0..2] == b"MZ"
        && &data[4..8] == b"zimg"
        && read_u32(data, 56) == LINUX_IMAGE_PE_MAGIC;
    if !is_zboot {
        return Ok(None);
    }

    let payload_offset = read_u32(data, 8) as usize;
    let payload_size = read_u32(data, 12) as usize;
    let payload_end = payload_offset
        .checked_add(payload_size)
        .ok_or_else(|| load_err(Some(path), "EFI zboot payload overflows"))?;
    if payload_end > data.len() {
        return Err(load_err(Some(path), "EFI zboot payload is out of bounds"));
    }

    let compression =
        data[24..56].split(|byte| *byte == 0).next().unwrap_or(&[]);
    if compression != b"gzip" {
        return Err(load_err(
            Some(path),
            format!(
                "EFI zboot compression '{}' is unsupported",
                String::from_utf8_lossy(compression)
            ),
        ));
    }

    let payload = &data[payload_offset..payload_end];
    let mut decoder = GzDecoder::new(payload);
    let mut image = Vec::new();
    decoder
        .by_ref()
        .take(EFI_ZBOOT_MAX_DECOMPRESSED_SIZE + 1)
        .read_to_end(&mut image)
        .map_err(|e| load_err(Some(path), format!("EFI zboot gzip: {e}")))?;
    if image.len() as u64 > EFI_ZBOOT_MAX_DECOMPRESSED_SIZE {
        return Err(load_err(
            Some(path),
            format!(
                "EFI zboot decompressed image exceeds \
                 {EFI_ZBOOT_MAX_DECOMPRESSED_SIZE} bytes"
            ),
        ));
    }
    Ok(Some(image))
}

fn analyze_elf_kernel(
    data: &[u8],
    path: &Path,
    ram_size: u64,
) -> Result<KernelLoadPlan, PlatformError> {
    if data.len() < ELF64_EHDR_SIZE {
        return Err(load_err(Some(path), "ELF header is truncated"));
    }
    if data[4] != 2 {
        return Err(load_err(
            Some(path),
            "LoongArch direct boot only supports ELF-64 kernels",
        ));
    }
    if data[5] != ELFDATA2LSB {
        return Err(load_err(
            Some(path),
            "LoongArch direct boot requires little-endian ELF64",
        ));
    }
    let e_type = read_u16(data, 16);
    if e_type != ET_EXEC && e_type != ET_DYN {
        return Err(load_err(
            Some(path),
            format!("unsupported ELF type {e_type}"),
        ));
    }
    let e_machine = read_u16(data, 18);
    if e_machine != EM_LOONGARCH {
        return Err(load_err(
            Some(path),
            format!(
                "ELF e_machine {e_machine} does not match EM_LOONGARCH \
                 ({EM_LOONGARCH})"
            ),
        ));
    }
    let is_dyn = e_type == ET_DYN;
    let e_entry = read_u64(data, 24);
    let e_phoff = read_u64(data, 32) as usize;
    let e_phentsize = read_u16(data, 54) as usize;
    let e_phnum = read_u16(data, 56) as usize;
    if e_phentsize < ELF64_PHDR_SIZE {
        return Err(load_err(
            Some(path),
            format!("phentsize {e_phentsize} < {ELF64_PHDR_SIZE}"),
        ));
    }

    let entry = if is_dyn {
        VIRT_RAM_BASE
            .checked_add(e_entry)
            .ok_or_else(|| load_err(Some(path), "ELF entry overflows"))?
    } else {
        normalize_ram_addr(e_entry, ram_size, "ELF entry")?
    };
    ensure_ram_range(entry, 1, ram_size, "ELF entry")?;

    let mut ranges = Vec::new();
    for i in 0..e_phnum {
        let off = e_phoff
            .checked_add(
                i.checked_mul(e_phentsize)
                    .ok_or_else(|| load_err(Some(path), "ELF phdr overflow"))?,
            )
            .ok_or_else(|| load_err(Some(path), "ELF phdr overflow"))?;
        if off
            .checked_add(ELF64_PHDR_SIZE)
            .is_none_or(|end| end > data.len())
        {
            return Err(load_err(Some(path), "ELF phdr out of bounds"));
        }
        if read_u32(data, off) != PT_LOAD {
            continue;
        }
        let p_offset = read_u64(data, off + 8) as usize;
        let p_vaddr = read_u64(data, off + 16);
        let p_paddr = read_u64(data, off + 24);
        let p_filesz = read_u64(data, off + 32);
        let p_memsz = read_u64(data, off + 40);
        if p_filesz > p_memsz {
            return Err(load_err(
                Some(path),
                format!("ELF PT_LOAD segment {i} has filesz > memsz"),
            ));
        }
        if p_offset
            .checked_add(p_filesz as usize)
            .is_none_or(|end| end > data.len())
        {
            return Err(load_err(
                Some(path),
                format!("ELF PT_LOAD segment {i} file data out of bounds"),
            ));
        }
        if p_memsz == 0 {
            continue;
        }
        let load_addr = if is_dyn {
            VIRT_RAM_BASE.checked_add(p_vaddr).ok_or_else(|| {
                load_err(Some(path), "ELF PT_LOAD address overflows")
            })?
        } else {
            normalize_ram_addr(p_paddr, ram_size, "ELF PT_LOAD")?
        };
        ranges.push(GuestRange::in_ram(
            load_addr,
            p_memsz,
            ram_size,
            "ELF PT_LOAD",
        )?);
    }
    if ranges.is_empty() {
        return Err(load_err(
            Some(path),
            "ELF contains no non-empty PT_LOAD segments",
        ));
    }
    if !ranges.iter().any(|r| entry >= r.start && entry < r.end) {
        return Err(load_err(
            Some(path),
            format!("ELF entry {entry:#x} is outside all PT_LOAD segments"),
        ));
    }
    Ok(KernelLoadPlan {
        entry,
        ranges,
        kind: KernelLoadKind::Elf,
    })
}

fn load_elf_into_ram(
    data: &[u8],
    path: &Path,
    ram_size: u64,
    address_space: &AddressSpace,
) -> Result<(), PlatformError> {
    let e_type = read_u16(data, 16);
    let is_dyn = e_type == ET_DYN;
    let e_phoff = read_u64(data, 32) as usize;
    let e_phentsize = read_u16(data, 54) as usize;
    let e_phnum = read_u16(data, 56) as usize;

    for i in 0..e_phnum {
        let off = e_phoff + i * e_phentsize;
        if read_u32(data, off) != PT_LOAD {
            continue;
        }
        let p_offset = read_u64(data, off + 8) as usize;
        let p_vaddr = read_u64(data, off + 16);
        let p_paddr = read_u64(data, off + 24);
        let p_filesz = read_u64(data, off + 32) as usize;
        let p_memsz = read_u64(data, off + 40) as usize;
        if p_memsz == 0 {
            continue;
        }
        let load_addr = if is_dyn {
            VIRT_RAM_BASE + p_vaddr
        } else {
            normalize_ram_addr(p_paddr, ram_size, "ELF PT_LOAD")?
        };
        if p_filesz > 0 {
            write_ram_bytes(
                &data[p_offset..p_offset + p_filesz],
                load_addr,
                ram_size,
                address_space,
                "ELF PT_LOAD",
            )
            .map_err(|_| load_err(Some(path), "ELF segment write failed"))?;
        }
        if p_memsz > p_filesz {
            let bss = vec![0u8; p_memsz - p_filesz];
            write_ram_bytes(
                &bss,
                load_addr + p_filesz as u64,
                ram_size,
                address_space,
                "ELF BSS",
            )?;
        }
    }
    Ok(())
}

struct MemoryLayout {
    ram_size: u64,
    usable: Vec<(u64, u64)>,
    reserved: Vec<(u64, u64)>,
}

/// Discovers usable low RAM windows and total low RAM span from the
/// devicetree's enabled `device_type = "memory"` node.
fn discover_memory_layout(
    tree: &DeviceTree,
    cpu_count: u32,
) -> Result<MemoryLayout, PlatformError> {
    let root = tree.root();
    let children = tree.children(root).map_err(|e| dt_err("/", e))?;
    let mut raw_ranges: Vec<(u64, u64)> = Vec::new();
    for &child in children {
        if !tree.is_enabled(child) {
            continue;
        }
        if !tree
            .get_str(child, "device_type")
            .is_ok_and(|t| t == "memory")
        {
            continue;
        }
        let path = tree.path(child).unwrap_or("/memory");
        for r in tree.mmio_ranges(child).map_err(|e| dt_err(path, e))? {
            if r.size > 0 {
                raw_ranges.push((r.addr, r.size));
            }
        }
    }
    if raw_ranges.is_empty() {
        return Err(invalid_err("devicetree has no enabled memory node"));
    }
    raw_ranges.sort_by_key(|(base, _)| *base);

    let max_end = raw_ranges
        .iter()
        .map(|(b, s)| b.saturating_add(*s))
        .max()
        .unwrap_or(0);
    let ram_size = align_down(max_end, EFI_PAGE_SIZE);
    if ram_size < BOOT_PARAM_WINDOW_SIZE {
        return Err(invalid_err(
            "LoongArch RAM is too small for direct boot parameters",
        ));
    }

    // Clip to page-aligned low RAM and carve out the secondary boot page
    // when booting with multiple cores.
    let sec_start = boot_phys_addr(SECONDARY_BOOT_ENTRY);
    let sec_end = sec_start + EFI_PAGE_SIZE;
    let mut usable: Vec<(u64, u64)> = Vec::new();
    for (base, size) in raw_ranges {
        let start = align_up(base, EFI_PAGE_SIZE)?;
        let end =
            align_down(base.saturating_add(size).min(ram_size), EFI_PAGE_SIZE);
        if start >= end {
            continue;
        }
        if cpu_count > 1 && start < sec_end && sec_start < end {
            if start < sec_start {
                usable.push((start, sec_start - start));
            }
            if sec_end < end {
                usable.push((sec_end, end - sec_end));
            }
        } else {
            usable.push((start, end - start));
        }
    }
    usable.sort_by_key(|(base, _)| *base);

    // Reserved EFI ranges are the gaps between usable low RAM ranges.
    let mut reserved: Vec<(u64, u64)> = Vec::new();
    let mut cursor = 0u64;
    for &(base, size) in &usable {
        if cursor < base {
            reserved.push((cursor, base - cursor));
        }
        cursor = cursor.max(base + size);
    }
    if cursor < ram_size {
        reserved.push((cursor, ram_size - cursor));
    }

    Ok(MemoryLayout {
        ram_size,
        usable,
        reserved,
    })
}

fn plan_initrd(
    initrd_path: Option<&Path>,
    ram_size: u64,
    boot_base: u64,
    reserved: &[GuestRange],
) -> Result<Option<InitrdPlan>, PlatformError> {
    let Some(path) = initrd_path else {
        return Ok(None);
    };
    let data = std::fs::read(path).map_err(|source| PlatformError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    let len = data.len() as u64;
    let aligned_len = align_up(len.max(1), BOOT_DATA_ALIGN)?;

    let mut end = boot_base;
    loop {
        let Some(addr) = end.checked_sub(aligned_len) else {
            return Err(invalid_err(
                "LoongArch initrd placement underflows RAM",
            ));
        };
        if addr < VIRT_RAM_BASE {
            return Err(invalid_err(
                "LoongArch initrd placement cannot find a non-overlapping \
                 RAM range below boot data",
            ));
        }
        let range = GuestRange::in_ram(addr, aligned_len, ram_size, "initrd")?;
        if let Some(overlap) = reserved
            .iter()
            .copied()
            .find(|candidate| range.overlaps(*candidate))
        {
            let next_end = align_down(overlap.start, BOOT_DATA_ALIGN);
            if next_end >= end {
                return Err(invalid_err(format!(
                    "LoongArch initrd overlaps {} range {:#x}..{:#x}",
                    overlap.label, overlap.start, overlap.end
                )));
            }
            end = next_end;
            continue;
        }
        return Ok(Some(InitrdPlan { data, range, len }));
    }
}

fn boot_rng_seed() -> [u8; BOOT_RNG_SEED_SIZE] {
    let mut seed = [0u8; BOOT_RNG_SEED_SIZE];
    if File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut seed))
        .is_ok()
    {
        return seed;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    let pid = u64::from(std::process::id());
    for (idx, chunk) in seed.chunks_mut(8).enumerate() {
        let value = now.rotate_left((idx * 13) as u32)
            ^ pid.rotate_left((idx * 7) as u32)
            ^ (idx as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        chunk.copy_from_slice(&value.to_le_bytes());
    }
    seed
}

fn encode_reg_u64_pairs(ranges: &[(u64, u64)]) -> Vec<u8> {
    let mut out = Vec::with_capacity(ranges.len() * 16);
    for &(base, size) in ranges {
        out.extend_from_slice(&base.to_be_bytes());
        out.extend_from_slice(&size.to_be_bytes());
    }
    out
}

/// Resolves `/chosen/stdout-path` (whether a 4-byte phandle cell, an alias
/// with optional `:options` suffix, or an absolute path) into a canonical
/// absolute node path string before `/aliases` is stripped.
fn resolve_chosen_stdout_path(
    guest: &mut DeviceTree,
) -> Result<(), PlatformError> {
    let Some(chosen) = guest.node_by_path("/chosen") else {
        return Ok(());
    };
    let Ok(raw) = guest.property(chosen, "stdout-path").map(<[u8]>::to_vec)
    else {
        return Ok(());
    };
    let resolved = if raw.len() == 4
        && raw.iter().any(|&b| b != 0)
        && !raw.ends_with(&[0])
    {
        let phandle = u32::from_be_bytes(raw.try_into().unwrap());
        guest
            .node_by_phandle(phandle)
            .and_then(|n| guest.path(n).ok())
            .map(str::to_string)
    } else if let Ok(s) = guest.get_str(chosen, "stdout-path") {
        let (target, suffix) = match s.split_once(':') {
            Some((t, rest)) => (t, Some(rest)),
            None => (s, None),
        };
        if target.starts_with('/') {
            None
        } else {
            guest
                .node_by_path("/aliases")
                .and_then(|aliases| guest.get_str(aliases, target).ok())
                .map(|path| match suffix {
                    Some(rest) => format!("{path}:{rest}"),
                    None => path.to_string(),
                })
        }
    } else {
        None
    };
    if let Some(path) = resolved {
        guest
            .set_prop(chosen, "stdout-path", PropValue::Str(path))
            .map_err(|e| dt_err("/chosen", e))?;
    }
    Ok(())
}

fn strip_disabled_and_host_only(
    guest: &mut DeviceTree,
) -> Result<(), PlatformError> {
    resolve_chosen_stdout_path(guest)?;
    if let Some(syms) = guest.node_by_path("/__symbols__") {
        guest
            .remove_node(syms)
            .map_err(|e| dt_err("/__symbols__", e))?;
    }
    if let Some(aliases) = guest.node_by_path("/aliases") {
        guest
            .remove_node(aliases)
            .map_err(|e| dt_err("/aliases", e))?;
    }

    let mut stack = vec![guest.root()];
    let mut to_remove: Vec<NodeId> = Vec::new();
    let mut to_strip: Vec<(NodeId, Vec<String>)> = Vec::new();
    while let Some(node) = stack.pop() {
        if node != guest.root() && !guest.is_enabled(node) {
            to_remove.push(node);
            continue;
        }
        if let Ok(names) = guest.property_names(node) {
            let mut drop_props = Vec::new();
            let is_cpuic_or_ipi = guest.compatible(node).iter().any(|c| {
                c == "loongson,cpu-interrupt-controller" || c == "loongson,ipi"
            });
            for name in names {
                if name.starts_with("machina,")
                    || name == "status"
                    || (is_cpuic_or_ipi && name == "cpus")
                {
                    drop_props.push(name.to_string());
                }
            }
            if !drop_props.is_empty() {
                to_strip.push((node, drop_props));
            }
        }
        if let Ok(children) = guest.children(node) {
            stack.extend(children.iter().copied());
        }
    }

    for (node, props) in to_strip {
        for prop in props {
            let _ = guest.remove_prop(node, &prop);
        }
    }
    for node in to_remove {
        // Remove disabled nodes (e.g. inactive CPUs, unattached virtio).
        let _ = guest.remove_node(node);
    }
    // Strip machina-only test finisher node from the Linux guest DTB.
    let mut finishers = Vec::new();
    let mut walk = vec![guest.root()];
    while let Some(node) = walk.pop() {
        if guest
            .compatible(node)
            .iter()
            .any(|c| c == "machina,loongarch-test-finisher")
        {
            finishers.push(node);
            continue;
        }
        if let Ok(children) = guest.children(node) {
            walk.extend(children.iter().copied());
        }
    }
    for node in finishers {
        let _ = guest.remove_node(node);
    }
    Ok(())
}

fn build_guest_dtb(
    tree: &DeviceTree,
    external_dtb: Option<&Path>,
    cmdline: Option<&str>,
    usable_ranges: &[(u64, u64)],
    initrd: Option<(u64, u64)>,
) -> Result<Vec<u8>, PlatformError> {
    let mut guest = if let Some(path) = external_dtb {
        let bytes =
            std::fs::read(path).map_err(|source| PlatformError::Io {
                path: path.to_path_buf(),
                source,
            })?;
        DeviceTree::from_dtb(&bytes).map_err(|e| dt_err("/", e))?
    } else {
        let mut cloned = tree.clone();
        strip_disabled_and_host_only(&mut cloned)?;
        // Update `/memory@0` reg property to match the usable low RAM table.
        if let Ok(children) = cloned.children(cloned.root()) {
            let mem_node = children.iter().copied().find(|&n| {
                cloned
                    .get_str(n, "device_type")
                    .is_ok_and(|t| t == "memory")
            });
            if let Some(mem) = mem_node {
                cloned
                    .set_prop(
                        mem,
                        "reg",
                        PropValue::Bytes(encode_reg_u64_pairs(usable_ranges)),
                    )
                    .map_err(|e| dt_err("/memory@0", e))?;
            }
        }
        cloned
    };

    let chosen = guest
        .ensure_child(guest.root(), "chosen")
        .map_err(|e| dt_err("/chosen", e))?;
    // For an external `-dtb`, preserve any existing `bootargs` when `-append`
    // was not explicitly supplied; for synthesized board trees, ensure
    // `bootargs` exists (defaulting to `""`).
    if let Some(cmd) = cmdline {
        guest
            .set_prop(chosen, "bootargs", PropValue::Str(cmd.to_string()))
            .map_err(|e| dt_err("/chosen", e))?;
    } else if external_dtb.is_none()
        && guest.property(chosen, "bootargs").is_err()
    {
        guest
            .set_prop(chosen, "bootargs", PropValue::Str(String::new()))
            .map_err(|e| dt_err("/chosen", e))?;
    }
    if guest.property(chosen, "rng-seed").is_err() {
        guest
            .set_prop(
                chosen,
                "rng-seed",
                PropValue::Bytes(boot_rng_seed().to_vec()),
            )
            .map_err(|e| dt_err("/chosen", e))?;
    }
    if let Some((start, len)) = initrd {
        guest
            .set_prop(chosen, "linux,initrd-start", PropValue::U64(start))
            .map_err(|e| dt_err("/chosen", e))?;
        guest
            .set_prop(chosen, "linux,initrd-end", PropValue::U64(start + len))
            .map_err(|e| dt_err("/chosen", e))?;
    }

    Ok(guest.to_dtb())
}

fn build_efi_system_table(nr_tables: u64, config_table_addr: u64) -> Vec<u8> {
    let mut table = vec![0u8; EFI_SYSTEM_TABLE_SIZE];
    push_le_u64(&mut table, 0, EFI_SYSTEM_TABLE_SIGNATURE);
    push_le_u32(&mut table, 8, EFI_SPECIFICATION_VERSION);
    push_le_u32(&mut table, 12, EFI_SYSTEM_TABLE_SIZE as u32);
    push_le_u32(&mut table, 32, 0x0001_0000);
    push_le_u64(&mut table, 104, nr_tables);
    push_le_u64(&mut table, 112, config_table_addr);
    table
}

fn append_config_table(entries: &mut Vec<u8>, guid: [u8; 16], table: u64) {
    entries.extend_from_slice(&guid);
    entries.extend_from_slice(&table.to_le_bytes());
}

fn build_boot_memmap(
    usable_ranges: &[(u64, u64)],
    reserved_ranges: &[(u64, u64)],
) -> Vec<u8> {
    let mut descriptors: Vec<(u64, u64, u32)> =
        Vec::with_capacity(usable_ranges.len() + reserved_ranges.len());
    for &(base, size) in usable_ranges {
        descriptors.push((base, size, EFI_CONVENTIONAL_MEMORY));
    }
    for &(base, size) in reserved_ranges {
        descriptors.push((base, size, EFI_RESERVED_MEMORY));
    }
    descriptors.sort_unstable_by_key(|(base, _, _)| *base);

    let map_size = descriptors.len() * EFI_MEMORY_DESC_SIZE;
    let mut memmap = vec![0u8; EFI_BOOT_MEMMAP_SIZE + map_size];
    // Linux `struct efi_boot_memmap` (LP64): map_size at 0, desc_size at 8,
    // desc_ver at 16, map_key at 24, buff_size at 32.
    push_le_u64(&mut memmap, 0, map_size as u64);
    push_le_u64(&mut memmap, 8, EFI_MEMORY_DESC_SIZE as u64);
    push_le_u32(&mut memmap, 16, EFI_MEMORY_DESC_VERSION);
    push_le_u64(&mut memmap, 32, map_size as u64);

    for (index, (base, size, ty)) in descriptors.into_iter().enumerate() {
        let desc = EFI_BOOT_MEMMAP_SIZE + index * EFI_MEMORY_DESC_SIZE;
        push_le_u32(&mut memmap, desc, ty);
        push_le_u64(&mut memmap, desc + 8, base);
        push_le_u64(&mut memmap, desc + 24, size / EFI_PAGE_SIZE);
    }
    memmap
}

fn build_initrd_table(initrd: (u64, u64)) -> Vec<u8> {
    let mut table = vec![0u8; 16];
    push_le_u64(&mut table, 0, initrd.0);
    push_le_u64(&mut table, 8, initrd.1);
    table
}

fn install_secondary_boot_code(
    ram_size: u64,
    address_space: &AddressSpace,
) -> Result<(), PlatformError> {
    let mut bytes = Vec::with_capacity(SECONDARY_BOOT_CODE.len() * 4);
    for insn in SECONDARY_BOOT_CODE {
        bytes.extend_from_slice(&insn.to_le_bytes());
    }
    write_ram_bytes(
        &bytes,
        SECONDARY_BOOT_ENTRY,
        ram_size,
        address_space,
        "secondary boot",
    )
}

impl BootProtocol for LoongarchLinuxBoot {
    fn id(&self) -> BootProtocolId {
        BootProtocolId::LoongarchLinux
    }

    fn boot(
        &self,
        tree: &DeviceTree,
        address_space: &AddressSpace,
        options: &BootOptions,
    ) -> Result<BootState, PlatformError> {
        if tree.get_bool(options.boot_cpu.node, "machina,start-powered-off") {
            return Err(invalid_err(format!(
                "boot CPU {} has machina,start-powered-off set",
                options.boot_cpu.path
            )));
        }
        let kernel_path = options
            .kernel
            .as_ref()
            .ok_or(PlatformError::BootKernelMissing { protocol: PROTOCOL })?;
        let cpus = enabled_cpus(tree)?;
        let cpu_count = u32::try_from(cpus.len()).unwrap_or(u32::MAX);
        let MemoryLayout {
            ram_size,
            usable: usable_ranges,
            reserved: reserved_ranges,
        } = discover_memory_layout(tree, cpu_count)?;

        let kernel_file =
            std::fs::read(kernel_path).map_err(|source| PlatformError::Io {
                path: kernel_path.clone(),
                source,
            })?;
        let kernel = unpack_efi_zboot_image(&kernel_file, kernel_path)?
            .unwrap_or(kernel_file);

        let plan = if is_elf(&kernel) {
            analyze_elf_kernel(&kernel, kernel_path, ram_size)?
        } else if let Some(header) = parse_linux_image_header(&kernel)? {
            let load_addr = normalize_ram_addr(
                header.load_offset,
                ram_size,
                "Linux Image load offset",
            )?;
            let entry = normalize_ram_addr(
                header.kernel_entry,
                ram_size,
                "Linux Image entry",
            )?;
            let load_len = (kernel.len() as u64).max(header.kernel_size);
            let range = GuestRange::in_ram(
                load_addr,
                load_len,
                ram_size,
                "Linux Image",
            )?;
            KernelLoadPlan {
                entry,
                ranges: vec![range],
                kind: KernelLoadKind::LinuxImage { load_addr },
            }
        } else {
            let range = GuestRange::in_ram(
                KERNEL_ENTRY_DEFAULT,
                kernel.len() as u64,
                ram_size,
                "raw kernel image",
            )?;
            KernelLoadPlan {
                entry: KERNEL_ENTRY_DEFAULT,
                ranges: vec![range],
                kind: KernelLoadKind::Raw,
            }
        };

        let boot_base = ram_end(ram_size)? - BOOT_PARAM_WINDOW_SIZE;
        let boot_window = GuestRange::in_ram(
            boot_base,
            BOOT_PARAM_WINDOW_SIZE,
            ram_size,
            "boot data",
        )?;
        ensure_in_usable_ram(
            boot_base,
            BOOT_PARAM_WINDOW_SIZE,
            &usable_ranges,
            "boot data",
        )?;
        if cpu_count > 1 {
            let sec_range = GuestRange::in_ram(
                SECONDARY_BOOT_ENTRY,
                EFI_PAGE_SIZE,
                ram_size,
                "secondary boot",
            )?;
            for other in &plan.ranges {
                if sec_range.overlaps(*other) {
                    return Err(invalid_err(format!(
                        "LoongArch secondary boot range {:#x}..{:#x} overlaps \
                         {} range {:#x}..{:#x}",
                        sec_range.start,
                        sec_range.end,
                        other.label,
                        other.start,
                        other.end
                    )));
                }
            }
        }
        for other in &plan.ranges {
            ensure_in_usable_ram(
                other.start,
                other.end - other.start,
                &usable_ranges,
                other.label,
            )?;
            if boot_window.overlaps(*other) {
                return Err(invalid_err(format!(
                    "LoongArch boot data range {:#x}..{:#x} overlaps {} \
                     range {:#x}..{:#x}",
                    boot_window.start,
                    boot_window.end,
                    other.label,
                    other.start,
                    other.end
                )));
            }
        }

        let cmdline = options.cmdline.as_deref().unwrap_or("");
        if cmdline.len() + 1 > COMMAND_LINE_SIZE {
            return Err(invalid_err(format!(
                "LoongArch kernel command line is too long: {} bytes",
                cmdline.len()
            )));
        }

        let mut initrd_reserved = plan.ranges.clone();
        for &(res_base, res_size) in &reserved_ranges {
            initrd_reserved.push(GuestRange {
                start: VIRT_RAM_BASE + res_base,
                end: VIRT_RAM_BASE + res_base + res_size,
                label: "reserved/MMIO",
            });
        }
        let initrd_plan = plan_initrd(
            options.initrd.as_deref(),
            ram_size,
            boot_base,
            &initrd_reserved,
        )?;
        if let Some(ref plan) = initrd_plan {
            ensure_in_usable_ram(
                plan.range.start,
                plan.range.end - plan.range.start,
                &usable_ranges,
                "initrd",
            )?;
        }
        let initrd_pair = initrd_plan
            .as_ref()
            .map(|p| (boot_phys_addr(p.range.start), p.len));

        let fdt = build_guest_dtb(
            tree,
            options.dtb.as_deref(),
            options.cmdline.as_deref(),
            &usable_ranges,
            initrd_pair,
        )?;
        let fdt_limit = BOOT_SYSTEM_TABLE_OFFSET - BOOT_FDT_OFFSET;
        if fdt.len() as u64 > fdt_limit {
            return Err(invalid_err(format!(
                "LoongArch FDT is too large: {} bytes > {fdt_limit}",
                fdt.len()
            )));
        }

        let cmdline_guest_addr = boot_base;
        let fdt_guest_addr = boot_base + BOOT_FDT_OFFSET;
        let system_table_guest_addr = boot_base + BOOT_SYSTEM_TABLE_OFFSET;
        let config_table_guest_addr = boot_base + BOOT_CONFIG_TABLE_OFFSET;
        let memmap_guest_addr = boot_base + BOOT_MEMMAP_OFFSET;
        let initrd_table_guest_addr = boot_base + BOOT_INITRD_TABLE_OFFSET;

        let cmdline_addr = boot_phys_addr(cmdline_guest_addr);
        let fdt_addr = boot_phys_addr(fdt_guest_addr);
        let system_table_addr = boot_phys_addr(system_table_guest_addr);
        let config_table_addr = boot_phys_addr(config_table_guest_addr);
        let memmap_addr = boot_phys_addr(memmap_guest_addr);
        let initrd_table_addr = boot_phys_addr(initrd_table_guest_addr);

        let memmap = build_boot_memmap(&usable_ranges, &reserved_ranges);
        let mut entries = Vec::new();
        append_config_table(
            &mut entries,
            LINUX_EFI_BOOT_MEMMAP_GUID,
            memmap_addr,
        );
        if let Some(plan) = &initrd_plan {
            write_ram_bytes(
                &plan.data,
                plan.range.start,
                ram_size,
                address_space,
                "initrd",
            )?;
        }
        if let Some(initrd) = initrd_pair {
            append_config_table(
                &mut entries,
                LINUX_EFI_INITRD_MEDIA_GUID,
                initrd_table_addr,
            );
            let initrd_table = build_initrd_table(initrd);
            write_ram_bytes(
                &initrd_table,
                initrd_table_guest_addr,
                ram_size,
                address_space,
                "EFI initrd table",
            )?;
        }
        append_config_table(&mut entries, DEVICE_TREE_GUID, fdt_addr);

        let system_table = build_efi_system_table(
            (entries.len() / EFI_CONFIG_TABLE_SIZE) as u64,
            config_table_addr,
        );
        let mut cmdline_bytes = cmdline.as_bytes().to_vec();
        cmdline_bytes.push(0);

        write_ram_bytes(
            &cmdline_bytes,
            cmdline_guest_addr,
            ram_size,
            address_space,
            "kernel command line",
        )?;
        write_ram_bytes(&fdt, fdt_guest_addr, ram_size, address_space, "FDT")?;
        write_ram_bytes(
            &system_table,
            system_table_guest_addr,
            ram_size,
            address_space,
            "boot system table",
        )?;
        write_ram_bytes(
            &entries,
            config_table_guest_addr,
            ram_size,
            address_space,
            "EFI config table",
        )?;
        write_ram_bytes(
            &memmap,
            memmap_guest_addr,
            ram_size,
            address_space,
            "EFI boot memmap",
        )?;

        match plan.kind {
            KernelLoadKind::Elf => load_elf_into_ram(
                &kernel,
                kernel_path,
                ram_size,
                address_space,
            )?,
            KernelLoadKind::LinuxImage { load_addr } => write_ram_bytes(
                &kernel,
                load_addr,
                ram_size,
                address_space,
                "Linux Image",
            )?,
            KernelLoadKind::Raw => write_ram_bytes(
                &kernel,
                KERNEL_ENTRY_DEFAULT,
                ram_size,
                address_space,
                "raw kernel image",
            )?,
        }

        if cpu_count > 1 {
            install_secondary_boot_code(ram_size, address_space)?;
        }

        let mut state = BootState::all_off(cpus.len());
        state.cpus[options.boot_cpu.index] = CpuBootState {
            power: CpuPower::On,
            entry: plan.entry,
            privilege: BootPrivilege::Reset,
            gprs: vec![
                (4, EFI_BOOT_MODE),
                (5, cmdline_addr),
                (6, system_table_addr),
            ],
            csrs: Vec::new(),
        };
        if cpu_count > 1 {
            for (idx, cpu_ref) in cpus.iter().enumerate() {
                if idx == options.boot_cpu.index {
                    continue;
                }
                let start_off =
                    tree.get_bool(cpu_ref.node, "machina,start-powered-off");
                state.cpus[idx] = CpuBootState {
                    power: if start_off {
                        CpuPower::Off
                    } else {
                        CpuPower::On
                    },
                    entry: SECONDARY_BOOT_ENTRY,
                    privilege: BootPrivilege::Reset,
                    gprs: vec![(4, 0), (5, cmdline_addr), (6, 0)],
                    csrs: Vec::new(),
                };
            }
        }
        state.guest_dtb = Some(fdt);
        state.dtb_addr = Some(fdt_addr);
        Ok(state)
    }
}
