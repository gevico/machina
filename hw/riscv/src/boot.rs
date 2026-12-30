//! RISC-V firmware constants, OpenSBI `DynamicInfo`, and firmware lookup.

use std::path::PathBuf;

/// Kernel is loaded 2 MiB above RAM base when firmware is present.
pub const KERNEL_OFFSET: u64 = 0x20_0000;

/// Default embedded firmware (`fw_dynamic.bin`).
#[cfg(feature = "embed-firmware")]
const EMBEDDED_FW: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/rustsbi-riscv64-machina-fw_dynamic.bin"
));

#[cfg(not(feature = "embed-firmware"))]
const EMBEDDED_FW: &[u8] = &[];

/// K230 firmware linked for the K230 DDR base at `0x0`.
#[cfg(feature = "embed-firmware")]
const K230_EMBEDDED_FW: &[u8] = include_bytes!(concat!(
    env!("OUT_DIR"),
    "/rustsbi-riscv64-machina-k230-fw_dynamic.bin"
));

#[cfg(not(feature = "embed-firmware"))]
const K230_EMBEDDED_FW: &[u8] = &[];

/// OpenSBI-compatible `fw_dynamic_info` structure (RV64).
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
    #[must_use]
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

    #[must_use]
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
#[must_use]
pub fn embedded_firmware(name: &str) -> Option<&'static [u8]> {
    let bytes = match name {
        FW_FILENAME => EMBEDDED_FW,
        K230_FW_FILENAME => K230_EMBEDDED_FW,
        _ => return None,
    };
    (!bytes.is_empty()).then_some(bytes)
}

/// Search for firmware in standard data directories.
#[must_use]
pub fn find_firmware(name: &str) -> Option<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();

    if let Ok(d) = std::env::var("MACHINA_DATADIR") {
        dirs.push(PathBuf::from(&d).join("firmware"));
        dirs.push(PathBuf::from(d));
    }

    if let Ok(exe) = std::env::current_exe() {
        let canon = std::fs::canonicalize(&exe).unwrap_or(exe);
        if let Some(bin) = canon.parent() {
            let base = bin.join("..");
            dirs.push(base.join("share/machina/firmware"));
            dirs.push(base.join("share/machina"));
        }
    }

    dirs.push(
        PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../catalog/firmware"),
    );
    dirs.push(PathBuf::from("/usr/share/machina/firmware"));
    dirs.push(PathBuf::from("/usr/local/share/machina/firmware"));

    for dir in &dirs {
        let p = dir.join(name);
        if p.is_file() {
            return Some(p);
        }
    }
    None
}
