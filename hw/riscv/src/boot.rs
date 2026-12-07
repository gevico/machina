// Boot setup for the riscv64-ref machine.
//
// RISC-V virt boot convention:
//   CPU starts at PC = 0x1000 (MROM base).
//   MROM contains a reset vector that sets:
//     a0 = mhartid
//     a1 = fdt_addr
//     a2 = &fw_dynamic_info
//   then jumps to start_addr (firmware or kernel entry).

use machina_core::address::GPA;
use machina_core::machine::Machine;
use machina_guest_riscv::riscv::csr::PrivLevel;
use machina_hw_core::loader;
use machina_memory::AddressSpace;

use crate::ref_machine::{RefMachine, MROM_BASE, RAM_BASE};

/// Kernel is loaded 2 MiB above RAM_BASE.
pub const KERNEL_OFFSET: u64 = 0x20_0000;

/// Default embedded firmware (fw_dynamic.bin).
#[cfg(feature = "embed-firmware")]
pub(crate) const EMBEDDED_FW: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/rustsbi-riscv64-machina-fw_dynamic.bin"
));

#[cfg(not(feature = "embed-firmware"))]
pub(crate) const EMBEDDED_FW: &[u8] = &[];

/// OpenSBI-compatible DynamicInfo structure (RV64).
#[repr(C)]
pub struct DynamicInfo {
    pub magic: u64,
    pub version: u64,
    pub next_addr: u64,
    pub next_mode: u64,
    pub options: u64,
    pub boot_hart: u64,
}

const DYNAMIC_INFO_MAGIC: u64 = 0x4942534f; // "OSBI"
const DYNAMIC_INFO_VERSION: u64 = 2;

impl DynamicInfo {
    pub fn new(next_addr: u64, next_mode: u64) -> Self {
        Self {
            magic: DYNAMIC_INFO_MAGIC,
            version: DYNAMIC_INFO_VERSION,
            next_addr,
            next_mode,
            options: 0,
            boot_hart: 0,
        }
    }

    pub fn to_bytes(&self) -> [u8; 48] {
        let mut buf = [0u8; 48];
        buf[0..8].copy_from_slice(&self.magic.to_le_bytes());
        buf[8..16].copy_from_slice(&self.version.to_le_bytes());
        buf[16..24].copy_from_slice(&self.next_addr.to_le_bytes());
        buf[24..32].copy_from_slice(&self.next_mode.to_le_bytes());
        buf[32..40].copy_from_slice(&self.options.to_le_bytes());
        buf[40..48].copy_from_slice(&self.boot_hart.to_le_bytes());
        buf
    }
}

pub const FW_FILENAME: &str = "rustsbi-riscv64-machina-fw_dynamic.bin";
pub const K230_FW_FILENAME: &str =
    "rustsbi-riscv64-machina-k230-fw_dynamic.bin";

/// Return embedded firmware bytes for `name` when compiled with
/// `embed-firmware` and the blob is non-empty.
pub fn embedded_firmware(name: &str) -> Option<&'static [u8]> {
    let bytes = match name {
        FW_FILENAME => EMBEDDED_FW,
        K230_FW_FILENAME => K230_EMBEDDED_FW,
        _ => return None,
    };
    (!bytes.is_empty()).then_some(bytes)
}

/// K230 firmware is linked for the K230 DDR base at 0x0.
#[cfg(feature = "embed-firmware")]
pub(crate) const K230_EMBEDDED_FW: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/rustsbi-riscv64-machina-k230-fw_dynamic.bin"
));

#[cfg(not(feature = "embed-firmware"))]
pub(crate) const K230_EMBEDDED_FW: &[u8] = &[];

/// Resolve the bios source: embedded, file, or none.
pub(crate) enum BiosSource {
    None,
    File(std::path::PathBuf),
    Embedded,
}

pub(crate) fn is_elf(data: &[u8]) -> bool {
    data.len() >= 4 && data[0..4] == [0x7f, b'E', b'L', b'F']
}

/// Load an image (ELF or raw binary) into the address
/// space.  Returns `Some(entry)` for ELF, `None` for raw.
fn load_image(
    data: &[u8],
    base: u64,
    as_: &AddressSpace,
) -> Result<Option<u64>, Box<dyn std::error::Error>> {
    if is_elf(data) {
        let info = loader::load_elf(data, base, as_)?;
        Ok(Some(info.entry.0))
    } else {
        loader::load_binary(data, GPA::new(base), as_)?;
        Ok(None)
    }
}

/// Place FDT near the top of RAM, aligned to 8 bytes,
/// with a 64 KB margin for OpenSBI scratch/workspace.
fn place_fdt(
    fdt: &[u8],
    ram_size: u64,
    as_: &AddressSpace,
) -> Result<u64, Box<dyn std::error::Error>> {
    let fdt_len = fdt.len() as u64;
    if fdt_len > ram_size {
        return Err("FDT blob larger than available RAM".into());
    }
    let margin = 0x10000u64;
    let offset = (ram_size - margin - fdt_len) & !0x7;
    let addr = RAM_BASE + offset;
    loader::load_binary(fdt, GPA::new(addr), as_)?;
    Ok(addr)
}

/// Search for firmware in standard data directories,
/// following the standard firmware search convention.
///
/// Search order:
///   1. $MACHINA_DATADIR/<name>
///   2. <exe_dir>/../pc-bios/<name>   (workspace dev)
///   3. <exe_dir>/../share/machina/<name> (FHS install)
///   4. /usr/share/machina/<name>
///   5. /usr/local/share/machina/<name>
pub fn find_firmware(name: &str) -> Option<std::path::PathBuf> {
    use std::path::PathBuf;

    let mut dirs: Vec<PathBuf> = Vec::new();

    if let Ok(d) = std::env::var("MACHINA_DATADIR") {
        dirs.push(PathBuf::from(d));
    }

    if let Ok(exe) = std::env::current_exe() {
        if let Some(bin) = exe.parent() {
            let base = bin.join("..");
            dirs.push(base.join("pc-bios"));
            dirs.push(base.join("share/machina"));
        }
    }

    dirs.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../pc-bios"));
    dirs.push(PathBuf::from("/usr/share/machina"));
    dirs.push(PathBuf::from("/usr/local/share/machina"));

    for dir in &dirs {
        let p = dir.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}

pub(crate) fn resolve_bios(
    bios_path: &Option<std::path::PathBuf>,
) -> BiosSource {
    match bios_path {
        Some(p) => {
            let s = p.to_str().unwrap_or("");
            if s == "none" {
                BiosSource::None
            } else {
                BiosSource::File(p.clone())
            }
        }
        None => BiosSource::Embedded,
    }
}

/// Write reset vector into MROM.
///
/// Layout at MROM_BASE (0x1000):
///   0x00: auipc  t0, %pcrel_hi(fw_dyn)   // 0x00000297
///   0x04: addi   a2, t0, %pcrel_lo(1b)    // 0x02828613
///   0x08: csrr   a0, mhartid              // 0xf1402573
///   0x0c: ld     a1, 32(t0)               // 0x0202b583
///   0x10: ld     t0, 24(t0)               // 0x0182b283
///   0x14: jr     t0                       // 0x00028067
///   0x18: .dword start_addr
///   0x20: .dword fdt_load_addr
///   0x28: fw_dynamic_info (48 bytes)
fn write_mrom(
    machine: &RefMachine,
    start_addr: u64,
    fdt_addr: u64,
    kernel_entry: u64,
    has_firmware: bool,
) {
    // RV64 reset vector.
    let reset_vec: [u32; 10] = [
        0x0000_0297, // auipc  t0, %pcrel_hi(fw_dyn)
        0x0282_8613, // addi   a2, t0, %pcrel_lo(1b)
        0xf140_2573, // csrr   a0, mhartid
        0x0202_b583, // ld     a1, 32(t0)
        0x0182_b283, // ld     t0, 24(t0)
        0x0002_8067, // jr     t0
        start_addr as u32,
        (start_addr >> 32) as u32,
        fdt_addr as u32,
        (fdt_addr >> 32) as u32,
    ];

    let mrom = machine.mrom_block();
    let ptr = mrom.as_ptr();

    // Write reset vector instructions + data.
    for (i, &word) in reset_vec.iter().enumerate() {
        let bytes = word.to_le_bytes();
        unsafe {
            let dst = ptr.add(i * 4);
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, 4);
        }
    }

    // Write fw_dynamic_info right after the reset vector
    // (offset 0x28 = 40 bytes).
    let next_mode = if has_firmware { 1u64 } else { 3u64 };
    let dinfo = DynamicInfo::new(kernel_entry, next_mode);
    let dinfo_bytes = dinfo.to_bytes();
    unsafe {
        let dst = ptr.add(40);
        std::ptr::copy_nonoverlapping(
            dinfo_bytes.as_ptr(),
            dst,
            dinfo_bytes.len(),
        );
    }
}

/// Boot the riscv64-ref machine.
///
/// Loads firmware/kernel, places FDT and reset vector,
/// sets CPU0 to start at MROM (PC = 0x1000).
pub fn boot_ref_machine(
    machine: &mut RefMachine,
) -> Result<(), Box<dyn std::error::Error>> {
    let bios_source = resolve_bios(&machine.bios_path);
    let has_firmware = !matches!(bios_source, BiosSource::None);

    // Load firmware.
    let fw_entry = match bios_source {
        BiosSource::File(path) => {
            let data = std::fs::read(path)?;
            let as_ = machine.address_space();
            load_image(&data, RAM_BASE, as_)?
        }
        BiosSource::Embedded => {
            if !EMBEDDED_FW.is_empty() {
                let as_ = machine.address_space();
                loader::load_binary(EMBEDDED_FW, GPA::new(RAM_BASE), as_)?;
                None
            } else if let Some(path) = find_firmware(FW_FILENAME) {
                let data = std::fs::read(&path)?;
                let as_ = machine.address_space();
                load_image(&data, RAM_BASE, as_)?
            } else {
                return Err("no firmware found; use \
                     -bios <path>, set \
                     $MACHINA_DATADIR, or build \
                     with embed-firmware feature"
                    .into());
            }
        }
        BiosSource::None => None,
    };

    // Load kernel.
    let mut kernel_high = RAM_BASE;
    let kernel_entry = if let Some(ref kp) = machine.kernel_path {
        let data = std::fs::read(kp)?;
        let as_ = machine.address_space();
        let load_addr = if has_firmware {
            RAM_BASE + KERNEL_OFFSET
        } else {
            RAM_BASE
        };
        if is_elf(&data) {
            let info = loader::load_elf(&data, load_addr, as_)?;
            kernel_high = info.high_addr;
            Some(info.entry.0)
        } else {
            let info = loader::load_binary(&data, GPA::new(load_addr), as_)?;
            kernel_high = info.high_addr;
            Some(load_addr)
        }
    } else {
        None
    };

    // Load initrd (if provided) after the kernel.
    let initrd_range = if let Some(ref ip) = machine.initrd_path {
        let data = std::fs::read(ip)?;
        let min_start = RAM_BASE + KERNEL_OFFSET + 0x200_0000;
        let after_kernel = (kernel_high + 0xFFF) & !0xFFF;
        let start = min_start.max(after_kernel);
        let end = start + data.len() as u64;
        let fdt_reserve = 128 * 1024;
        let ram_end = RAM_BASE + machine.ram_size();
        let usable_end = ram_end.saturating_sub(fdt_reserve);
        if end > usable_end {
            return Err(format!(
                "initrd ({} bytes) exceeds usable \
                 RAM (end {:#x} > {:#x})",
                data.len(),
                end,
                usable_end
            )
            .into());
        }
        let as_ = machine.address_space();
        loader::load_binary(&data, GPA::new(start), as_)?;
        Some((start, end))
    } else {
        None
    };

    // Regenerate FDT with initrd/bootargs info.
    let fdt = machine
        .generate_fdt_with(initrd_range, machine.kernel_cmdline.as_deref());

    // Place FDT near top of RAM.
    let ram_size = machine.ram_size();
    let as_ = machine.address_space();
    let fdt_addr = place_fdt(&fdt, ram_size, as_)?;

    // Compute start_addr for reset vector jump target.
    let start_addr = if let Some(entry) = fw_entry {
        entry
    } else if has_firmware {
        RAM_BASE
    } else if let Some(entry) = kernel_entry {
        entry
    } else {
        RAM_BASE
    };

    // Write MROM: reset vector + fw_dynamic_info.
    let dinfo_final = kernel_entry.unwrap_or(RAM_BASE + KERNEL_OFFSET);
    write_mrom(machine, start_addr, fdt_addr, dinfo_final, has_firmware);

    // CPU0 starts at MROM base in M-mode.
    {
        let mut cpus = machine.cpus_lock();
        if let Some(Some(cpu)) = cpus.get_mut(0) {
            cpu.pc = MROM_BASE;
            cpu.set_priv(PrivLevel::Machine);
        }
    }

    Ok(())
}

/// Boot in builtin mode: skip M-mode firmware and start the
/// kernel directly in S-mode.
///
/// The host provides SBI services; on entry the CPU sees:
///   priv_level = Supervisor
///   pc         = kernel ELF entry point
///   a0         = hartid (0)
///   a1         = FDT physical address
///   mideleg    = 0x0222  (SSI / STI / SEI delegated)
///   medeleg    = 0xB1FF  (common exceptions delegated)
///   mie        = 0x0080  (MTIE so timer IRQs flow)
///
/// This mirrors what M-mode firmware (OpenSBI / RustSBI) does
/// before handing off to the S-mode kernel.
pub fn boot_builtin(
    machine: &mut RefMachine,
) -> Result<(), Box<dyn std::error::Error>> {
    // Load kernel at RAM_BASE (no firmware offset).
    let mut kernel_entry: Option<u64> = None;
    let mut kernel_end = RAM_BASE;
    if let Some(ref kpath) = machine.kernel_path.clone() {
        let data = std::fs::read(kpath)?;
        let as_ = machine.address_space();
        if is_elf(&data) {
            let info = loader::load_elf(&data, RAM_BASE, as_)
                .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
            kernel_end = info.high_addr;
            let raw_entry = info.entry.0 - info.bias.unwrap_or(0);
            let bias = info.bias.unwrap_or(0);
            let entry = if raw_entry != 0 {
                info.entry.0
            } else {
                let sym = loader::elf_find_symbol(&data, "_start")
                    .or_else(|| loader::elf_find_symbol(&data, "__start"));
                match sym {
                    Some(addr) => addr + bias,
                    None => RAM_BASE,
                }
            };
            kernel_entry = Some(entry);
        } else {
            let info = loader::load_binary(&data, GPA::new(RAM_BASE), as_)
                .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
            kernel_end = info.high_addr;
            kernel_entry = Some(RAM_BASE);
        }
    }

    let entry = kernel_entry.ok_or("builtin mode requires -kernel")?;

    let mut initrd_range: Option<(u64, u64)> = None;
    if let Some(ref ipath) = machine.initrd_path.clone() {
        let data = std::fs::read(ipath)?;
        // Place initrd after kernel, page-aligned, with
        // a minimum of 32 MiB above RAM_BASE.
        let min_start = RAM_BASE + 0x200_0000;
        let after_kernel = (kernel_end + 0xFFF) & !0xFFF;
        let initrd_start = min_start.max(after_kernel);
        let initrd_end = initrd_start + data.len() as u64;
        // Reserve 128 KiB at top of RAM for FDT + margin.
        let fdt_reserve = 128 * 1024;
        let ram_end = RAM_BASE + machine.ram_size();
        let usable_end = ram_end.saturating_sub(fdt_reserve);
        if initrd_end > usable_end {
            return Err(format!(
                "initrd ({} bytes) exceeds usable \
                 RAM (end {:#x} > {:#x}, FDT reserved)",
                data.len(),
                initrd_end,
                usable_end
            )
            .into());
        }
        let as_ = machine.address_space();
        loader::load_binary(&data, GPA::new(initrd_start), as_)
            .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;
        initrd_range = Some((initrd_start, initrd_end));
    }

    // Generate FDT (with initrd / cmdline if present).
    let fdt = machine
        .generate_fdt_with(initrd_range, machine.kernel_cmdline.as_deref());

    // Place FDT near the top of RAM (64 KiB margin).
    let fdt_len = fdt.len() as u64;
    let ram_size = machine.ram_size();
    if fdt_len > ram_size {
        return Err("FDT blob larger than available RAM".into());
    }
    let margin = 0x10000u64;
    let fdt_offset = (ram_size - margin - fdt_len) & !0x7;
    let fdt_addr = RAM_BASE + fdt_offset;
    let as_ = machine.address_space();
    loader::load_binary(&fdt, GPA::new(fdt_addr), as_)
        .map_err(|e| -> Box<dyn std::error::Error> { e.into() })?;

    // Write an infinite-loop halt to MROM as a safety net
    // (should never be reached in builtin mode).
    {
        let mrom = machine.mrom_block();
        let halt: u32 = 0x0000_006F; // jal x0, 0
        unsafe {
            // SAFETY: mrom is backed by mmap'd memory with
            // the same lifetime as RefMachine.
            std::ptr::copy_nonoverlapping(
                halt.to_le_bytes().as_ptr(),
                mrom.as_ptr(),
                4,
            );
        }
    }

    // Initialise CPU0 in Supervisor mode at kernel entry.
    {
        let mut cpus = machine.cpus_lock();
        if let Some(Some(cpu)) = cpus.get_mut(0) {
            cpu.pc = entry;
            cpu.set_priv(PrivLevel::Supervisor);

            // SBI boot convention: a0 = hartid, a1 = DTB.
            cpu.gpr[10] = 0;
            cpu.gpr[11] = fdt_addr;

            // Delegate SSI (1), STI (5), SEI (9) to S-mode.
            cpu.csr.mideleg = 0x0222;

            // Delegate common exceptions to S-mode.
            // Bit 9 (EcallFromS) is NOT delegated — those
            // are SBI calls handled by the host.
            cpu.csr.medeleg = 0xB1FF;

            // Enable MTIE so the ACLINT timer thread can
            // set MTIP; handle_interrupt converts MTI to
            // STIP for S-mode.
            cpu.csr.mie = 1 << 7; // MTIE

            // PMP: grant S/U-mode full R+W+X access.
            // pmpcfg0[0] = A=NAPOT(3<<3) | R | W | X = 0x1F
            // pmpaddr0   = u64::MAX → NAPOT all memory.
            cpu.csr.pmpaddr[0] = u64::MAX;
            cpu.csr.pmpcfg[0] = 0x1F;
            cpu.pmp.sync_from_csr(&cpu.csr.pmpcfg, &cpu.csr.pmpaddr);
        }
    }

    Ok(())
}
