//! Generic `-device loader,...` image loader for devicetree machines.
//!
//! Supports loading ELF64 and raw binary payloads into any writable RAM
//! or `mmio-sram` window declared by the devicetree, optionally setting
//! a target CPU's entry address (validated against its ISA `e_machine`)
//! and powering it on unless the node declares `machina,start-powered-off`.

use std::fmt;
use std::path::PathBuf;

use machina_core::address::GPA;
use machina_dt::{DeviceTree, DtError};
use machina_hw_core::loader;
use machina_memory::AddressSpace;

use crate::boot::{enabled_cpus, BootState, CpuPower};

/// ELF `e_machine` constant for AArch64.
const EM_AARCH64: u16 = 183;
/// ELF `e_machine` constant for RISC-V.
const EM_RISCV: u16 = 243;
/// ELF `e_machine` constant for LoongArch.
const EM_LOONGARCH: u16 = 258;

/// A parsed `-device loader,file=..[,addr=..][,cpu-num=N][,force-raw=on]` spec.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoaderSpec {
    /// Host path to the ELF or raw binary image.
    pub file: PathBuf,
    /// Load address (required for raw binaries, optional for ELF).
    pub addr: Option<u64>,
    /// Optional target CPU index among enabled CPUs in devicetree order.
    pub cpu_num: Option<usize>,
    /// Force raw binary loading even if the file starts with `\x7fELF`.
    pub force_raw: bool,
}

/// Errors produced while parsing or applying `-device loader` arguments.
#[derive(Debug)]
pub enum LoaderError {
    /// Invalid `-device loader,...` syntax or property value.
    Parse(String),
    /// Could not read the image file.
    Io {
        path: PathBuf,
        source: std::io::Error,
    },
    /// Raw binary loader requires an explicit `addr=...`.
    MissingAddress { file: PathBuf },
    /// The ELF image is malformed or unsupported.
    InvalidElf { file: PathBuf, reason: String },
    /// `cpu-num` does not refer to an enabled CPU.
    CpuOutOfRange { cpu_num: usize, available: usize },
    /// Target CPU compatible string does not map to a known ISA.
    UnknownCpuIsa { node: String },
    /// ELF `e_machine` does not match the target CPU's ISA.
    IsaMismatch {
        file: PathBuf,
        cpu_num: usize,
        node: String,
        expected: u16,
        found: u16,
    },
    /// Loaded payload or segment falls outside every RAM/SRAM window.
    OutsideMemory { file: PathBuf, start: u64, end: u64 },
    /// Devicetree inspection error.
    Devicetree { node: String, source: DtError },
    /// No writable RAM or SRAM window exists in the devicetree.
    NoMemory,
}

impl fmt::Display for LoaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Parse(msg) => write!(f, "-device loader: {msg}"),
            Self::Io { path, source } => {
                write!(f, "cannot read {}: {source}", path.display())
            }
            Self::MissingAddress { file } => write!(
                f,
                "-device loader: {} is a raw binary and requires addr=<addr>",
                file.display()
            ),
            Self::InvalidElf { file, reason } => {
                write!(f, "{} is not a loadable ELF: {reason}", file.display())
            }
            Self::CpuOutOfRange { cpu_num, available } => write!(
                f,
                "-device loader: cpu-num={cpu_num} out of range \
                 ({available} enabled CPUs)"
            ),
            Self::UnknownCpuIsa { node } => write!(
                f,
                "-device loader: cannot determine ISA for CPU node {node}"
            ),
            Self::IsaMismatch {
                file,
                cpu_num,
                node,
                expected,
                found,
            } => write!(
                f,
                "{}: ELF e_machine {found} does not match cpu-num={cpu_num} \
                 ({node}, expected {expected})",
                file.display()
            ),
            Self::OutsideMemory { file, start, end } => write!(
                f,
                "{}: load range {start:#x}..{end:#x} lies outside every \
                 writable memory/SRAM window",
                file.display()
            ),
            Self::Devicetree { node, source } => {
                write!(f, "devicetree node {node}: {source}")
            }
            Self::NoMemory => write!(
                f,
                "-device loader: devicetree has no writable memory/SRAM window"
            ),
        }
    }
}

impl std::error::Error for LoaderError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Devicetree { source, .. } => Some(source),
            _ => None,
        }
    }
}

fn parse_u64_arg(val: &str) -> Result<u64, LoaderError> {
    if let Some(hex) = val.strip_prefix("0x").or_else(|| val.strip_prefix("0X"))
    {
        u64::from_str_radix(hex, 16).map_err(|e| {
            LoaderError::Parse(format!("invalid hex '{val}': {e}"))
        })
    } else {
        val.parse::<u64>().map_err(|e| {
            LoaderError::Parse(format!("invalid number '{val}': {e}"))
        })
    }
}

fn parse_bool_arg(val: &str) -> Result<bool, LoaderError> {
    match val {
        "on" | "true" | "1" => Ok(true),
        "off" | "false" | "0" => Ok(false),
        other => Err(LoaderError::Parse(format!(
            "invalid boolean '{other}' for force-raw"
        ))),
    }
}

impl LoaderSpec {
    /// Parses a QEMU-style `-device` argument.
    ///
    /// Returns `Ok(None)` when the device type is not `"loader"`.
    ///
    /// # Errors
    ///
    /// Returns [`LoaderError::Parse`] on missing `file`, duplicate keys,
    /// unknown keys, or invalid values.
    pub fn parse_device_arg(spec: &str) -> Result<Option<Self>, LoaderError> {
        let mut parts = spec.split(',');
        let Some(kind) = parts.next() else {
            return Ok(None);
        };
        if kind != "loader" {
            return Ok(None);
        }

        let mut file: Option<PathBuf> = None;
        let mut addr: Option<u64> = None;
        let mut cpu_num: Option<usize> = None;
        let mut force_raw: Option<bool> = None;

        for part in parts {
            let (key, val) = part.split_once('=').ok_or_else(|| {
                LoaderError::Parse(format!("expected key=value, got '{part}'"))
            })?;
            match key {
                "file" => {
                    if file.is_some() {
                        return Err(LoaderError::Parse(String::from(
                            "duplicate 'file'",
                        )));
                    }
                    if val.is_empty() {
                        return Err(LoaderError::Parse(String::from(
                            "'file' must not be empty",
                        )));
                    }
                    file = Some(PathBuf::from(val));
                }
                "addr" => {
                    if addr.is_some() {
                        return Err(LoaderError::Parse(String::from(
                            "duplicate 'addr'",
                        )));
                    }
                    addr = Some(parse_u64_arg(val)?);
                }
                "cpu-num" => {
                    if cpu_num.is_some() {
                        return Err(LoaderError::Parse(String::from(
                            "duplicate 'cpu-num'",
                        )));
                    }
                    let parsed = parse_u64_arg(val)?;
                    let idx = usize::try_from(parsed).map_err(|_| {
                        LoaderError::Parse(format!(
                            "cpu-num '{val}' exceeds usize"
                        ))
                    })?;
                    cpu_num = Some(idx);
                }
                "force-raw" => {
                    if force_raw.is_some() {
                        return Err(LoaderError::Parse(String::from(
                            "duplicate 'force-raw'",
                        )));
                    }
                    force_raw = Some(parse_bool_arg(val)?);
                }
                other => {
                    return Err(LoaderError::Parse(format!(
                        "unknown property '{other}'"
                    )));
                }
            }
        }

        let file = file.ok_or_else(|| {
            LoaderError::Parse(String::from("missing required 'file='"))
        })?;
        Ok(Some(Self {
            file,
            addr,
            cpu_num,
            force_raw: force_raw.unwrap_or(false),
        }))
    }
}

/// Collects all writable RAM and `mmio-sram` ranges from enabled nodes.
fn writable_ranges(tree: &DeviceTree) -> Result<Vec<(u64, u64)>, LoaderError> {
    let mut ranges = Vec::new();
    let mut stack = vec![tree.root()];
    while let Some(node) = stack.pop() {
        if !tree.is_enabled(node) {
            continue;
        }
        let is_mem = tree
            .get_str(node, "device_type")
            .is_ok_and(|t| t == "memory");
        let is_sram = tree.compatible(node).iter().any(|c| c == "mmio-sram");
        if is_mem || is_sram {
            let path =
                tree.path(node).map_err(|source| LoaderError::Devicetree {
                    node: String::from("?"),
                    source,
                })?;
            let regs = tree.mmio_ranges(node).map_err(|source| {
                LoaderError::Devicetree {
                    node: path.to_string(),
                    source,
                }
            })?;
            for reg in regs {
                if reg.size > 0 {
                    ranges.push((reg.addr, reg.addr.saturating_add(reg.size)));
                }
            }
        }
        if let Ok(children) = tree.children(node) {
            for &child in children.iter().rev() {
                stack.push(child);
            }
        }
    }
    Ok(ranges)
}

fn expected_e_machine(
    tree: &DeviceTree,
    node: machina_dt::NodeId,
) -> Option<u16> {
    for compat in tree.compatible(node) {
        if compat == "riscv"
            || compat.starts_with("riscv,")
            || compat.starts_with("thead,")
            || compat.starts_with("sifive,")
        {
            return Some(EM_RISCV);
        }
        if compat.starts_with("loongarch,") || compat.starts_with("loongson,") {
            return Some(EM_LOONGARCH);
        }
        if compat.starts_with("arm,") {
            return Some(EM_AARCH64);
        }
    }
    None
}

fn elf_e_machine(data: &[u8]) -> Result<u16, String> {
    if data.len() < 20 {
        return Err(String::from("data too small for ELF header"));
    }
    if &data[0..4] != b"\x7fELF" {
        return Err(String::from("bad ELF magic"));
    }
    Ok(u16::from_le_bytes([data[18], data[19]]))
}

/// Applies one or more `-device loader` specs onto guest memory and
/// updates target CPU boot states.
///
/// # Errors
///
/// Returns [`LoaderError`] on I/O, ELF validation, ISA mismatch, out-of-range
/// `cpu-num`, missing `addr` on raw payloads, or out-of-memory writes.
pub fn apply_loaders(
    specs: &[LoaderSpec],
    tree: &DeviceTree,
    address_space: &AddressSpace,
    boot: &mut BootState,
) -> Result<(), LoaderError> {
    if specs.is_empty() {
        return Ok(());
    }
    let ranges = writable_ranges(tree)?;
    let default_base = ranges.first().ok_or(LoaderError::NoMemory)?.0;
    let cpus = enabled_cpus(tree).map_err(|_| LoaderError::CpuOutOfRange {
        cpu_num: 0,
        available: 0,
    })?;

    for spec in specs {
        let data =
            std::fs::read(&spec.file).map_err(|source| LoaderError::Io {
                path: spec.file.clone(),
                source,
            })?;
        let is_elf = !spec.force_raw && data.starts_with(b"\x7fELF");

        let target_cpu = if let Some(idx) = spec.cpu_num {
            if idx >= boot.cpus.len() || idx >= cpus.len() {
                return Err(LoaderError::CpuOutOfRange {
                    cpu_num: idx,
                    available: boot.cpus.len().min(cpus.len()),
                });
            }
            Some((idx, &cpus[idx]))
        } else {
            None
        };

        if is_elf {
            if let Some((idx, cpu_ref)) = target_cpu {
                let expected = expected_e_machine(tree, cpu_ref.node)
                    .ok_or_else(|| LoaderError::UnknownCpuIsa {
                        node: cpu_ref.path.clone(),
                    })?;
                let found = elf_e_machine(&data).map_err(|reason| {
                    LoaderError::InvalidElf {
                        file: spec.file.clone(),
                        reason,
                    }
                })?;
                if found != expected {
                    return Err(LoaderError::IsaMismatch {
                        file: spec.file.clone(),
                        cpu_num: idx,
                        node: cpu_ref.path.clone(),
                        expected,
                        found,
                    });
                }
            }
        }

        let entry_pc = if is_elf {
            let load_base = spec.addr.unwrap_or(default_base);
            let not_elf = |reason: String| LoaderError::InvalidElf {
                file: spec.file.clone(),
                reason,
            };
            let segments =
                loader::elf_load_ranges(&data, load_base).map_err(not_elf)?;
            let non_empty: Vec<(u64, u64)> =
                segments.into_iter().filter(|(s, e)| s < e).collect();
            if non_empty.is_empty() {
                return Err(LoaderError::InvalidElf {
                    file: spec.file.clone(),
                    reason: String::from(
                        "ELF contains no loadable PT_LOAD segments",
                    ),
                });
            }
            for &(start, end) in &non_empty {
                if !ranges.iter().any(|&(lo, hi)| lo <= start && end <= hi) {
                    return Err(LoaderError::OutsideMemory {
                        file: spec.file.clone(),
                        start,
                        end,
                    });
                }
            }
            let info = loader::load_elf(&data, load_base, address_space)
                .map_err(not_elf)?;
            if target_cpu.is_some()
                && !ranges
                    .iter()
                    .any(|&(lo, hi)| lo <= info.entry.0 && info.entry.0 < hi)
            {
                return Err(LoaderError::OutsideMemory {
                    file: spec.file.clone(),
                    start: info.entry.0,
                    end: info.entry.0.saturating_add(1),
                });
            }
            info.entry.0
        } else {
            let addr =
                spec.addr.ok_or_else(|| LoaderError::MissingAddress {
                    file: spec.file.clone(),
                })?;
            if data.is_empty() {
                return Err(LoaderError::InvalidElf {
                    file: spec.file.clone(),
                    reason: String::from("raw payload file is empty"),
                });
            }
            let end = addr.checked_add(data.len() as u64).ok_or_else(|| {
                LoaderError::OutsideMemory {
                    file: spec.file.clone(),
                    start: addr,
                    end: u64::MAX,
                }
            })?;
            if !ranges.iter().any(|&(lo, hi)| lo <= addr && end <= hi) {
                return Err(LoaderError::OutsideMemory {
                    file: spec.file.clone(),
                    start: addr,
                    end,
                });
            }
            loader::load_binary(&data, GPA::new(addr), address_space).map_err(
                |reason| LoaderError::InvalidElf {
                    file: spec.file.clone(),
                    reason,
                },
            )?;
            addr
        };

        if let Some((idx, cpu_ref)) = target_cpu {
            boot.cpus[idx].entry = entry_pc;
            let start_off =
                tree.get_bool(cpu_ref.node, "machina,start-powered-off");
            boot.cpus[idx].power = if start_off {
                CpuPower::Off
            } else {
                CpuPower::On
            };
        }
    }

    Ok(())
}
