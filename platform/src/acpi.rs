//! ARM64 ACPI 6.3 firmware table and BIOS linker/loader generator.
//!
//! Produces `etc/acpi/rsdp`, `etc/acpi/tables`, and `etc/table-loader`
//! blobs consumed by EDK2 `AcpiPlatformDxe` over `fw_cfg`.

const OEM_ID: &[u8; 6] = b"MACHIN";
const OEM_TABLE_ID: &[u8; 8] = b"MACHVIRT";
const OEM_REVISION: u32 = 1;
const CREATOR_ID: &[u8; 4] = b"MACH";
const CREATOR_REVISION: u32 = 1;

const FILE_ACPI_TABLES: &str = "etc/acpi/tables";
const FILE_ACPI_RSDP: &str = "etc/acpi/rsdp";

const LOADER_ENTRY_LEN: usize = 128;
const LOADER_FNAME_LEN: usize = 56;
const LOADER_CMD_ALLOCATE: u32 = 1;
const LOADER_CMD_ADD_POINTER: u32 = 2;
const LOADER_CMD_ADD_CHECKSUM: u32 = 3;
const LOADER_ZONE_HIGH: u8 = 1;
const LOADER_ZONE_FSEG: u8 = 2;

const SDT_HEADER_LEN: usize = 36;
const SDT_CHECKSUM_OFFSET: usize = 9;

const FADT_LEN: usize = 276;
const FADT_X_DSDT_OFFSET: usize = 140;
const FADT_FLAG_HW_REDUCED_ACPI: u32 = 1 << 20;
const FADT_FLAG_LOW_POWER_S0_IDLE: u32 = 1 << 21;
const FADT_ARM_BOOT_PSCI_HVC: u16 = 0x0003;

const GICR_STRIDE: u64 = 0x0002_0000;
const GTDT_LEN: usize = 104;
const GTDT_TIMER_FLAG_LEVEL_LOW: u32 = 0x2;
const MCFG_LEN: usize = 60;
const SPCR_LEN: usize = 80;
const RSDP_LEN: usize = 36;

/// Hardware configuration for generating ARM64 ACPI 6.3 tables.
#[derive(Debug, Clone)]
pub struct Arm64AcpiConfig {
    pub num_cpus: u32,
    pub gicd_base: u64,
    pub gicr_base: u64,
    pub gicr_size: u64,
    pub its_base: Option<u64>,
    pub uart_base: u64,
    pub uart_gsiv: u32,
    pub rtc_base: Option<u64>,
    pub rtc_gsiv: u32,
    pub pcie_ecam_base: u64,
    pub pcie_ecam_size: u64,
    pub pcie_mmio32_base: u64,
    pub pcie_mmio32_size: u64,
    pub pcie_mmio64_base: Option<(u64, u64)>,
    pub pcie_irq_base: u32,
}

/// Generated firmware configuration blobs for EDK2 `AcpiPlatformDxe`.
#[derive(Debug, Clone)]
pub struct AcpiFwCfgBlobs {
    pub rsdp: Vec<u8>,
    pub tables: Vec<u8>,
    pub table_loader: Vec<u8>,
}

/// Build the complete ARM64 ACPI 6.3 tables, RSDP, and BIOS linker commands.
#[must_use]
pub fn build_arm64_acpi(cfg: &Arm64AcpiConfig) -> AcpiFwCfgBlobs {
    let end_bus = pcie_end_bus(cfg.pcie_ecam_size);
    let mut tables = Vec::new();

    // 1. DSDT (precomputed checksum; no pointer fixups inside DSDT).
    let dsdt_offset = append_aligned(&mut tables, &build_dsdt(cfg, end_bus));

    // 2. FADT (X_DSDT and checksum patched by linker commands).
    let fadt_bytes = build_fadt(dsdt_offset as u64);
    let fadt_len = fadt_bytes.len();
    let fadt_offset = append_aligned(&mut tables, &fadt_bytes);

    // 3. MADT (APIC).
    let madt_offset = append_aligned(&mut tables, &build_madt(cfg));

    // 4. GTDT.
    let gtdt_offset = append_aligned(&mut tables, &build_gtdt());

    // 5. MCFG.
    let mcfg_offset = append_aligned(&mut tables, &build_mcfg(cfg, end_bus));

    // 6. SPCR.
    let spcr_offset = append_aligned(&mut tables, &build_spcr(cfg));

    // 7. XSDT referencing [FADT, MADT, GTDT, MCFG, SPCR].
    let xsdt_targets = [
        fadt_offset as u64,
        madt_offset as u64,
        gtdt_offset as u64,
        mcfg_offset as u64,
        spcr_offset as u64,
    ];
    let xsdt_bytes = build_xsdt(&xsdt_targets);
    let xsdt_len = xsdt_bytes.len();
    let xsdt_offset = append_aligned(&mut tables, &xsdt_bytes);

    align_vec_8(&mut tables);

    // RSDP (XsdtAddress and both checksums patched by linker commands).
    let rsdp = build_rsdp(xsdt_offset as u64);

    // BIOS linker/loader command stream.
    let mut table_loader = Vec::with_capacity(13 * LOADER_ENTRY_LEN);
    push_cmd_allocate(
        &mut table_loader,
        FILE_ACPI_TABLES,
        64,
        LOADER_ZONE_HIGH,
    );
    push_cmd_allocate(&mut table_loader, FILE_ACPI_RSDP, 16, LOADER_ZONE_FSEG);

    // Patch FADT.X_DSDT -> DSDT and recompute FADT checksum.
    push_cmd_add_pointer(
        &mut table_loader,
        FILE_ACPI_TABLES,
        FILE_ACPI_TABLES,
        (fadt_offset + FADT_X_DSDT_OFFSET) as u32,
        8,
    );
    push_cmd_add_checksum(
        &mut table_loader,
        FILE_ACPI_TABLES,
        (fadt_offset + SDT_CHECKSUM_OFFSET) as u32,
        fadt_offset as u32,
        fadt_len as u32,
    );

    // Patch XSDT entries -> FADT, MADT, GTDT, MCFG, SPCR and XSDT checksum.
    for i in 0..xsdt_targets.len() {
        push_cmd_add_pointer(
            &mut table_loader,
            FILE_ACPI_TABLES,
            FILE_ACPI_TABLES,
            (xsdt_offset + SDT_HEADER_LEN + i * 8) as u32,
            8,
        );
    }
    push_cmd_add_checksum(
        &mut table_loader,
        FILE_ACPI_TABLES,
        (xsdt_offset + SDT_CHECKSUM_OFFSET) as u32,
        xsdt_offset as u32,
        xsdt_len as u32,
    );

    // Patch RSDP.XsdtAddress -> XSDT, v1 checksum (0..20), and v2 (0..36).
    push_cmd_add_pointer(
        &mut table_loader,
        FILE_ACPI_RSDP,
        FILE_ACPI_TABLES,
        24,
        8,
    );
    push_cmd_add_checksum(&mut table_loader, FILE_ACPI_RSDP, 8, 0, 20);
    push_cmd_add_checksum(&mut table_loader, FILE_ACPI_RSDP, 32, 0, 36);

    AcpiFwCfgBlobs {
        rsdp,
        tables,
        table_loader,
    }
}

fn pcie_end_bus(ecam_size: u64) -> u8 {
    let buses = (ecam_size / 0x0010_0000).clamp(1, 256);
    (buses - 1) as u8
}

fn align_vec_8(buf: &mut Vec<u8>) {
    while !buf.len().is_multiple_of(8) {
        buf.push(0);
    }
}

fn append_aligned(buf: &mut Vec<u8>, table: &[u8]) -> usize {
    align_vec_8(buf);
    let offset = buf.len();
    buf.extend_from_slice(table);
    offset
}

fn init_sdt_header(
    buf: &mut [u8],
    sig: &[u8; 4],
    rev: u8,
    compute_checksum: bool,
) {
    let len = buf.len() as u32;
    buf[0..4].copy_from_slice(sig);
    buf[4..8].copy_from_slice(&len.to_le_bytes());
    buf[8] = rev;
    buf[SDT_CHECKSUM_OFFSET] = 0;
    buf[10..16].copy_from_slice(OEM_ID);
    buf[16..24].copy_from_slice(OEM_TABLE_ID);
    buf[24..28].copy_from_slice(&OEM_REVISION.to_le_bytes());
    buf[28..32].copy_from_slice(CREATOR_ID);
    buf[32..36].copy_from_slice(&CREATOR_REVISION.to_le_bytes());
    if compute_checksum {
        let sum = buf.iter().fold(0u8, |acc, &b| acc.wrapping_add(b));
        buf[SDT_CHECKSUM_OFFSET] = 0u8.wrapping_sub(sum);
    }
}

fn build_fadt(dsdt_offset: u64) -> Vec<u8> {
    let mut t = vec![0u8; FADT_LEN];
    let flags = FADT_FLAG_HW_REDUCED_ACPI | FADT_FLAG_LOW_POWER_S0_IDLE;
    t[112..116].copy_from_slice(&flags.to_le_bytes());
    t[129..131].copy_from_slice(&FADT_ARM_BOOT_PSCI_HVC.to_le_bytes());
    // ACPI 6.3 minor revision.
    t[131] = 3;
    t[FADT_X_DSDT_OFFSET..FADT_X_DSDT_OFFSET + 8]
        .copy_from_slice(&dsdt_offset.to_le_bytes());
    // Leave checksum zero so ADD_CHECKSUM computes it after X_DSDT fixup.
    init_sdt_header(&mut t, b"FACP", 6, false);
    t
}

fn build_madt(cfg: &Arm64AcpiConfig) -> Vec<u8> {
    let mut t =
        Vec::with_capacity(44 + (cfg.num_cpus as usize) * 80 + 24 + 16 + 20);
    t.resize(SDT_HEADER_LEN, 0);
    // Local Interrupt Controller Address (unused for GICv3) and Flags.
    t.extend_from_slice(&0u32.to_le_bytes());
    t.extend_from_slice(&0u32.to_le_bytes());

    // GICC subtables (type 11, length 80 bytes).
    for i in 0..cfg.num_cpus {
        let mut gicc = [0u8; 80];
        gicc[0] = 11;
        gicc[1] = 80;
        gicc[4..8].copy_from_slice(&i.to_le_bytes());
        gicc[8..12].copy_from_slice(&i.to_le_bytes());
        // Flags: bit 0 = Enabled.
        gicc[12..16].copy_from_slice(&1u32.to_le_bytes());
        // Performance Interrupt GSIV = 23 (PPI 7).
        gicc[20..24].copy_from_slice(&23u32.to_le_bytes());
        // VGIC Maintenance Interrupt GSIV = 25 (PPI 9).
        gicc[56..60].copy_from_slice(&25u32.to_le_bytes());
        let gicr_cpu = cfg.gicr_base + u64::from(i) * GICR_STRIDE;
        gicc[60..68].copy_from_slice(&gicr_cpu.to_le_bytes());
        let mpidr = u64::from(i);
        gicc[68..76].copy_from_slice(&mpidr.to_le_bytes());
        t.extend_from_slice(&gicc);
    }

    // GICD subtable (type 12, length 24 bytes, GICv3).
    let mut gicd = [0u8; 24];
    gicd[0] = 12;
    gicd[1] = 24;
    gicd[8..16].copy_from_slice(&cfg.gicd_base.to_le_bytes());
    gicd[20] = 3;
    t.extend_from_slice(&gicd);

    // GICR subtable (type 14, length 16 bytes).
    let gicr_len = if cfg.gicr_size == 0 {
        u64::from(cfg.num_cpus.max(1)) * GICR_STRIDE
    } else {
        cfg.gicr_size
    };
    let mut gicr = [0u8; 16];
    gicr[0] = 14;
    gicr[1] = 16;
    gicr[4..12].copy_from_slice(&cfg.gicr_base.to_le_bytes());
    gicr[12..16].copy_from_slice(&(gicr_len as u32).to_le_bytes());
    t.extend_from_slice(&gicr);

    // Optional GIC ITS subtable (type 15, length 20 bytes).
    if let Some(its_base) = cfg.its_base {
        let mut its = [0u8; 20];
        its[0] = 15;
        its[1] = 20;
        its[8..16].copy_from_slice(&its_base.to_le_bytes());
        t.extend_from_slice(&its);
    }

    init_sdt_header(&mut t, b"APIC", 4, true);
    t
}

fn build_gtdt() -> Vec<u8> {
    let mut t = vec![0u8; GTDT_LEN];
    // CntControlBase (not provided).
    t[36..44].copy_from_slice(&u64::MAX.to_le_bytes());
    // Secure EL1 timer: GSIV 29, level triggered active low.
    t[48..52].copy_from_slice(&29u32.to_le_bytes());
    t[52..56].copy_from_slice(&GTDT_TIMER_FLAG_LEVEL_LOW.to_le_bytes());
    // Non-Secure EL1 timer: GSIV 30, level triggered active low.
    t[56..60].copy_from_slice(&30u32.to_le_bytes());
    t[60..64].copy_from_slice(&GTDT_TIMER_FLAG_LEVEL_LOW.to_le_bytes());
    // Virtual EL1 timer: GSIV 27, level triggered active low.
    t[64..68].copy_from_slice(&27u32.to_le_bytes());
    t[68..72].copy_from_slice(&GTDT_TIMER_FLAG_LEVEL_LOW.to_le_bytes());
    // EL2 timer: GSIV 26, level triggered active low.
    t[72..76].copy_from_slice(&26u32.to_le_bytes());
    t[76..80].copy_from_slice(&GTDT_TIMER_FLAG_LEVEL_LOW.to_le_bytes());
    // CntReadBase (not provided).
    t[80..88].copy_from_slice(&u64::MAX.to_le_bytes());
    init_sdt_header(&mut t, b"GTDT", 3, true);
    t
}

fn build_mcfg(cfg: &Arm64AcpiConfig, end_bus: u8) -> Vec<u8> {
    let mut t = vec![0u8; MCFG_LEN];
    t[44..52].copy_from_slice(&cfg.pcie_ecam_base.to_le_bytes());
    // PCI segment group 0, bus 0..=end_bus.
    t[52..54].copy_from_slice(&0u16.to_le_bytes());
    t[54] = 0;
    t[55] = end_bus;
    init_sdt_header(&mut t, b"MCFG", 1, true);
    t
}

fn build_spcr(cfg: &Arm64AcpiConfig) -> Vec<u8> {
    let mut t = vec![0u8; SPCR_LEN];
    // Interface Type: ARM PL011 UART.
    t[36] = 0x03;
    // Base Address GAS: System Memory (0), 32 bit width, DWord access (3).
    t[40] = 0;
    t[41] = 32;
    t[42] = 0;
    t[43] = 3;
    t[44..52].copy_from_slice(&cfg.uart_base.to_le_bytes());
    // Interrupt Type: ARM GIC (bit 3).
    t[52] = 0x08;
    // Global System Interrupt.
    t[54..58].copy_from_slice(&cfg.uart_gsiv.to_le_bytes());
    // Baud rate 0 (keep current), parity 0 (none), stop bits 1.
    t[58] = 0;
    t[59] = 0;
    t[60] = 1;
    t[61] = 0;
    // Terminal type: VT100+ (1).
    t[62] = 1;
    // Not a PCI device.
    t[64..66].copy_from_slice(&0xFFFFu16.to_le_bytes());
    t[66..68].copy_from_slice(&0xFFFFu16.to_le_bytes());
    init_sdt_header(&mut t, b"SPCR", 2, true);
    t
}

fn build_xsdt(entries: &[u64]) -> Vec<u8> {
    let mut t = vec![0u8; SDT_HEADER_LEN + entries.len() * 8];
    for (i, &off) in entries.iter().enumerate() {
        let pos = SDT_HEADER_LEN + i * 8;
        t[pos..pos + 8].copy_from_slice(&off.to_le_bytes());
    }
    // Leave checksum zero so ADD_CHECKSUM computes it after pointer fixups.
    init_sdt_header(&mut t, b"XSDT", 1, false);
    t
}

fn build_rsdp(xsdt_offset: u64) -> Vec<u8> {
    let mut r = vec![0u8; RSDP_LEN];
    r[0..8].copy_from_slice(b"RSD PTR ");
    r[8] = 0;
    r[9..15].copy_from_slice(OEM_ID);
    r[15] = 2;
    r[20..24].copy_from_slice(&(RSDP_LEN as u32).to_le_bytes());
    r[24..32].copy_from_slice(&xsdt_offset.to_le_bytes());
    r[32] = 0;
    r
}

// --- DSDT and AML generation ---

fn build_dsdt(cfg: &Arm64AcpiConfig, end_bus: u8) -> Vec<u8> {
    let mut sb_body = Vec::new();

    for i in 0..cfg.num_cpus {
        let dev_name = format!("C{i:03X}");
        let mut cpu_body = Vec::new();
        aml_name_string(&mut cpu_body, b"_HID", "ACPI0007");
        aml_name_int(&mut cpu_body, b"_UID", u64::from(i));
        aml_device(&mut sb_body, dev_name.as_bytes(), &cpu_body);
    }

    // COM0: PL011 UART.
    {
        let mut crs = Vec::new();
        res_memory32_fixed(&mut crs, cfg.uart_base as u32, 0x1000);
        res_extended_interrupt(&mut crs, cfg.uart_gsiv);
        res_end_tag(&mut crs);

        let mut com_body = Vec::new();
        aml_name_string(&mut com_body, b"_HID", "ARMH0011");
        aml_name_int(&mut com_body, b"_UID", 0);
        aml_name_buffer(&mut com_body, b"_CRS", &crs);
        aml_device(&mut sb_body, b"COM0", &com_body);
    }

    // Optional RTC0: PL031 RTC.
    if let Some(rtc_base) = cfg.rtc_base {
        let mut crs = Vec::new();
        res_memory32_fixed(&mut crs, rtc_base as u32, 0x1000);
        res_extended_interrupt(&mut crs, cfg.rtc_gsiv);
        res_end_tag(&mut crs);

        let mut rtc_body = Vec::new();
        aml_name_string(&mut rtc_body, b"_HID", "LNRO0013");
        aml_name_int(&mut rtc_body, b"_UID", 0);
        aml_name_buffer(&mut rtc_body, b"_CRS", &crs);
        aml_device(&mut sb_body, b"RTC0", &rtc_body);
    }

    // PCI0: PCIe Root Complex.
    {
        let mut crs = Vec::new();
        res_word_bus_number(&mut crs, 0, u16::from(end_bus));
        if cfg.pcie_mmio32_size > 0 {
            res_dword_memory(
                &mut crs,
                cfg.pcie_mmio32_base as u32,
                cfg.pcie_mmio32_size as u32,
            );
        }
        if let Some((base64, size64)) = cfg.pcie_mmio64_base {
            if size64 > 0 {
                res_qword_memory(&mut crs, base64, size64);
            }
        }
        res_end_tag(&mut crs);

        let mut pci_body = Vec::new();
        aml_name_string(&mut pci_body, b"_HID", "PNP0A08");
        aml_name_string(&mut pci_body, b"_CID", "PNP0A03");
        aml_name_int(&mut pci_body, b"_SEG", 0);
        aml_name_int(&mut pci_body, b"_BBN", 0);
        aml_name_int(&mut pci_body, b"_UID", 0);
        aml_name_int(&mut pci_body, b"_CCA", 1);
        aml_name_buffer(&mut pci_body, b"_CRS", &crs);
        aml_pci_prt(&mut pci_body, cfg.pcie_irq_base);
        aml_pci_osc(&mut pci_body);
        aml_device(&mut sb_body, b"PCI0", &pci_body);
    }

    let mut aml = Vec::new();
    aml_scope(&mut aml, b"\\_SB_", &sb_body);

    let mut dsdt = Vec::with_capacity(SDT_HEADER_LEN + aml.len());
    dsdt.resize(SDT_HEADER_LEN, 0);
    dsdt.extend_from_slice(&aml);
    init_sdt_header(&mut dsdt, b"DSDT", 2, true);
    dsdt
}

fn aml_pkg_length(out: &mut Vec<u8>, payload_len: usize) {
    if payload_len < 0x3F {
        out.push((payload_len + 1) as u8);
    } else if payload_len + 2 <= 0x0FFF {
        let len = payload_len + 2;
        out.push((1 << 6) | ((len & 0x0F) as u8));
        out.push(((len >> 4) & 0xFF) as u8);
    } else if payload_len + 3 <= 0x000F_FFFF {
        let len = payload_len + 3;
        out.push((2 << 6) | ((len & 0x0F) as u8));
        out.push(((len >> 4) & 0xFF) as u8);
        out.push(((len >> 12) & 0xFF) as u8);
    } else {
        let len = payload_len + 4;
        out.push((3 << 6) | ((len & 0x0F) as u8));
        out.push(((len >> 4) & 0xFF) as u8);
        out.push(((len >> 12) & 0xFF) as u8);
        out.push(((len >> 20) & 0xFF) as u8);
    }
}

fn aml_int(out: &mut Vec<u8>, val: u64) {
    match val {
        0 => out.push(0x00),
        1 => out.push(0x01),
        2..=0xFF => {
            out.push(0x0A);
            out.push(val as u8);
        }
        0x100..=0xFFFF => {
            out.push(0x0B);
            out.extend_from_slice(&(val as u16).to_le_bytes());
        }
        0x0001_0000..=0xFFFF_FFFF => {
            out.push(0x0C);
            out.extend_from_slice(&(val as u32).to_le_bytes());
        }
        _ => {
            out.push(0x0E);
            out.extend_from_slice(&val.to_le_bytes());
        }
    }
}

fn aml_string(out: &mut Vec<u8>, s: &str) {
    out.push(0x0D);
    out.extend_from_slice(s.as_bytes());
    out.push(0x00);
}

fn aml_buffer(out: &mut Vec<u8>, data: &[u8]) {
    let mut payload = Vec::with_capacity(data.len() + 5);
    aml_int(&mut payload, data.len() as u64);
    payload.extend_from_slice(data);
    out.push(0x11);
    aml_pkg_length(out, payload.len());
    out.extend_from_slice(&payload);
}

fn aml_package(out: &mut Vec<u8>, num_elements: u8, elements: &[u8]) {
    out.push(0x12);
    aml_pkg_length(out, 1 + elements.len());
    out.push(num_elements);
    out.extend_from_slice(elements);
}

fn aml_name_int(out: &mut Vec<u8>, name: &[u8; 4], val: u64) {
    out.push(0x08);
    out.extend_from_slice(name);
    aml_int(out, val);
}

fn aml_name_string(out: &mut Vec<u8>, name: &[u8; 4], s: &str) {
    out.push(0x08);
    out.extend_from_slice(name);
    aml_string(out, s);
}

fn aml_name_buffer(out: &mut Vec<u8>, name: &[u8; 4], data: &[u8]) {
    out.push(0x08);
    out.extend_from_slice(name);
    aml_buffer(out, data);
}

fn aml_scope(out: &mut Vec<u8>, name: &[u8], body: &[u8]) {
    out.push(0x10);
    aml_pkg_length(out, name.len() + body.len());
    out.extend_from_slice(name);
    out.extend_from_slice(body);
}

fn aml_device(out: &mut Vec<u8>, name: &[u8], body: &[u8]) {
    out.push(0x5B);
    out.push(0x82);
    aml_pkg_length(out, name.len() + body.len());
    out.extend_from_slice(name);
    out.extend_from_slice(body);
}

fn aml_method(out: &mut Vec<u8>, name: &[u8; 4], flags: u8, body: &[u8]) {
    out.push(0x14);
    aml_pkg_length(out, 4 + 1 + body.len());
    out.extend_from_slice(name);
    out.push(flags);
    out.extend_from_slice(body);
}

fn aml_if(out: &mut Vec<u8>, predicate: &[u8], body: &[u8]) {
    out.push(0xA0);
    aml_pkg_length(out, predicate.len() + body.len());
    out.extend_from_slice(predicate);
    out.extend_from_slice(body);
}

fn aml_else(out: &mut Vec<u8>, body: &[u8]) {
    out.push(0xA1);
    aml_pkg_length(out, body.len());
    out.extend_from_slice(body);
}

fn aml_pci_prt(out: &mut Vec<u8>, irq_base: u32) {
    let mut entries = Vec::new();
    for dev in 0u32..32 {
        let addr = (u64::from(dev) << 16) | 0xFFFF;
        for pin in 0u32..4 {
            let gsiv = u64::from(irq_base + (dev + pin) % 4);
            let mut item = Vec::new();
            aml_int(&mut item, addr);
            aml_int(&mut item, u64::from(pin));
            aml_int(&mut item, 0);
            aml_int(&mut item, gsiv);
            aml_package(&mut entries, 4, &item);
        }
    }
    out.push(0x08);
    out.extend_from_slice(b"_PRT");
    aml_package(out, 128, &entries);
}

/// Emit `Method (_OSC, 4, NotSerialized)` for PCI Host Bridge native control.
fn aml_pci_osc(out: &mut Vec<u8>) {
    // PCI Host Bridge _OSC UUID: 33db4d5b-1ff7-401c-9657-7441c03dd766.
    const PCI_OSC_UUID: [u8; 16] = [
        0x5B, 0x4D, 0xDB, 0x33, 0xF7, 0x1F, 0x1C, 0x40, 0x96, 0x57, 0x74, 0x41,
        0xC0, 0x3D, 0xD7, 0x66,
    ];
    const ARG0: u8 = 0x68;
    const ARG1: u8 = 0x69;
    const ARG3: u8 = 0x6B;
    const LOCAL0: u8 = 0x60;

    let mut body = Vec::new();

    // CreateDWordField (Arg3, 0, CDW1)
    body.extend_from_slice(&[0x8A, ARG3, 0x00]);
    body.extend_from_slice(b"CDW1");

    // Predicate: LEqual (Arg0, Buffer(16) { PCI_OSC_UUID })
    let mut uuid_pred = Vec::new();
    uuid_pred.push(0x93);
    uuid_pred.push(ARG0);
    aml_buffer(&mut uuid_pred, &PCI_OSC_UUID);

    // Then branch when UUID matches.
    let mut then_body = Vec::new();

    // If (LNotEqual (Arg1, One)) { Or (CDW1, 0x08, CDW1) }
    let rev_pred = [0x92, 0x93, ARG1, 0x01];
    let mut rev_err = Vec::new();
    rev_err.push(0x7D);
    rev_err.extend_from_slice(b"CDW1");
    aml_int(&mut rev_err, 0x08);
    rev_err.extend_from_slice(b"CDW1");
    aml_if(&mut then_body, &rev_pred, &rev_err);

    // CreateDWordField (Arg3, 8, CDW3)
    then_body.push(0x8A);
    then_body.push(ARG3);
    aml_int(&mut then_body, 8);
    then_body.extend_from_slice(b"CDW3");

    // Store (CDW3, Local0)
    then_body.push(0x70);
    then_body.extend_from_slice(b"CDW3");
    then_body.push(LOCAL0);

    // And (Local0, 0x1F, Local0)
    then_body.push(0x7B);
    then_body.push(LOCAL0);
    aml_int(&mut then_body, 0x1F);
    then_body.push(LOCAL0);

    // If (LNotEqual (Local0, CDW3)) { Or (CDW1, 0x10, CDW1) }
    let mut mask_pred = Vec::new();
    mask_pred.extend_from_slice(&[0x92, 0x93, LOCAL0]);
    mask_pred.extend_from_slice(b"CDW3");
    let mut mask_err = Vec::new();
    mask_err.push(0x7D);
    mask_err.extend_from_slice(b"CDW1");
    aml_int(&mut mask_err, 0x10);
    mask_err.extend_from_slice(b"CDW1");
    aml_if(&mut then_body, &mask_pred, &mask_err);

    // Store (Local0, CDW3)
    then_body.push(0x70);
    then_body.push(LOCAL0);
    then_body.extend_from_slice(b"CDW3");

    aml_if(&mut body, &uuid_pred, &then_body);

    // Else { Or (CDW1, 0x04, CDW1) }
    let mut else_body = Vec::new();
    else_body.push(0x7D);
    else_body.extend_from_slice(b"CDW1");
    aml_int(&mut else_body, 0x04);
    else_body.extend_from_slice(b"CDW1");
    aml_else(&mut body, &else_body);

    // Return (Arg3)
    body.extend_from_slice(&[0xA4, ARG3]);

    aml_method(out, b"_OSC", 0x04, &body);
}

// --- ACPI Resource Data descriptors ---

fn res_memory32_fixed(out: &mut Vec<u8>, base: u32, len: u32) {
    out.push(0x86);
    out.extend_from_slice(&9u16.to_le_bytes());
    // ReadWrite.
    out.push(0x01);
    out.extend_from_slice(&base.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
}

fn res_extended_interrupt(out: &mut Vec<u8>, gsiv: u32) {
    out.push(0x89);
    out.extend_from_slice(&6u16.to_le_bytes());
    // ResourceConsumer, Level triggered, ActiveHigh, Exclusive.
    out.push(0x01);
    out.push(1);
    out.extend_from_slice(&gsiv.to_le_bytes());
}

fn res_word_bus_number(out: &mut Vec<u8>, min: u16, max: u16) {
    let len = max - min + 1;
    out.push(0x88);
    out.extend_from_slice(&13u16.to_le_bytes());
    // ResourceType = Bus Number Range (2).
    out.push(0x02);
    // GeneralFlags = ResourceProducer | PosDecode | MinFixed | MaxFixed.
    out.push(0x0C);
    // TypeSpecificFlags = 0.
    out.push(0x00);
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&min.to_le_bytes());
    out.extend_from_slice(&max.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&len.to_le_bytes());
}

fn res_dword_memory(out: &mut Vec<u8>, base: u32, size: u32) {
    let max = base.wrapping_add(size - 1);
    out.push(0x87);
    out.extend_from_slice(&23u16.to_le_bytes());
    // ResourceType = Memory Range (0).
    out.push(0x00);
    // GeneralFlags = ResourceProducer | PosDecode | MinFixed | MaxFixed.
    out.push(0x0C);
    // TypeSpecificFlags = NonCacheable, ReadWrite.
    out.push(0x01);
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&base.to_le_bytes());
    out.extend_from_slice(&max.to_le_bytes());
    out.extend_from_slice(&0u32.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
}

fn res_qword_memory(out: &mut Vec<u8>, base: u64, size: u64) {
    let max = base.wrapping_add(size - 1);
    out.push(0x8A);
    out.extend_from_slice(&43u16.to_le_bytes());
    // ResourceType = Memory Range (0).
    out.push(0x00);
    // GeneralFlags = ResourceProducer | PosDecode | MinFixed | MaxFixed.
    out.push(0x0C);
    // TypeSpecificFlags = NonCacheable, ReadWrite.
    out.push(0x01);
    out.extend_from_slice(&0u64.to_le_bytes());
    out.extend_from_slice(&base.to_le_bytes());
    out.extend_from_slice(&max.to_le_bytes());
    out.extend_from_slice(&0u64.to_le_bytes());
    out.extend_from_slice(&size.to_le_bytes());
}

fn res_end_tag(out: &mut Vec<u8>) {
    out.push(0x79);
    out.push(0x00);
}

// --- BIOS linker/loader command encoders (128 bytes each) ---

fn write_fname(dst: &mut [u8], name: &str) {
    let bytes = name.as_bytes();
    let n = bytes.len().min(LOADER_FNAME_LEN - 1);
    dst[..n].copy_from_slice(&bytes[..n]);
}

fn push_cmd_allocate(out: &mut Vec<u8>, file: &str, align: u32, zone: u8) {
    let mut cmd = [0u8; LOADER_ENTRY_LEN];
    cmd[0..4].copy_from_slice(&LOADER_CMD_ALLOCATE.to_le_bytes());
    write_fname(&mut cmd[4..60], file);
    cmd[60..64].copy_from_slice(&align.to_le_bytes());
    cmd[64] = zone;
    out.extend_from_slice(&cmd);
}

fn push_cmd_add_pointer(
    out: &mut Vec<u8>,
    dest_file: &str,
    src_file: &str,
    offset: u32,
    size: u8,
) {
    let mut cmd = [0u8; LOADER_ENTRY_LEN];
    cmd[0..4].copy_from_slice(&LOADER_CMD_ADD_POINTER.to_le_bytes());
    write_fname(&mut cmd[4..60], dest_file);
    write_fname(&mut cmd[60..116], src_file);
    cmd[116..120].copy_from_slice(&offset.to_le_bytes());
    cmd[120] = size;
    out.extend_from_slice(&cmd);
}

fn push_cmd_add_checksum(
    out: &mut Vec<u8>,
    file: &str,
    result_offset: u32,
    start: u32,
    length: u32,
) {
    let mut cmd = [0u8; LOADER_ENTRY_LEN];
    cmd[0..4].copy_from_slice(&LOADER_CMD_ADD_CHECKSUM.to_le_bytes());
    write_fname(&mut cmd[4..60], file);
    cmd[60..64].copy_from_slice(&result_offset.to_le_bytes());
    cmd[64..68].copy_from_slice(&start.to_le_bytes());
    cmd[68..72].copy_from_slice(&length.to_le_bytes());
    out.extend_from_slice(&cmd);
}
