//! The `riscv-fw-dynamic` boot protocol.
//!
//! Mirrors `hw/riscv/src/boot.rs`:
//! - Default / `-bios <file>` / `-bios none`: loads firmware at RAM base (when
//!   present), kernel at `RAM_BASE + kernel_offset` (or `RAM_BASE` without
//!   firmware), initrd, and guest DTB near the top of RAM; writes the RV64
//!   reset vector and OpenSBI `fw_dynamic_info` into the boot ROM and starts
//!   the boot CPU in machine mode at the boot ROM base.
//! - `-bios builtin`: loads the kernel directly at RAM base, places initrd
//!   and guest DTB, writes a halt stub to boot ROM, and starts the boot CPU
//!   in supervisor mode at the kernel entry with `a0 = hartid`, `a1 = fdt`,
//!   delegation CSRs, and open PMP.

use std::collections::HashSet;

use machina_core::address::GPA;
use machina_dt::{DeviceTree, NodeId, PropValue};
use machina_hw_core::loader;
use machina_hw_riscv::boot::{FW_FILENAME, KERNEL_OFFSET};
use machina_memory::AddressSpace;

use super::riscv_common::{
    align_up_4k, apply_chosen_fixups, builtin_sbi_cpu_state, cpu_hart_id,
    dt_err, first_memory_range, is_elf, load_blob, load_default_firmware,
    mrom_cpu_state, read_file, read_optional_u64_prop, resolve_boot_rom,
    resolve_firmware_name, write_halt_stub, write_reset_vec, CHOSEN,
    FDT_MARGIN, FDT_RESERVE,
};
use super::{
    enabled_cpus, BiosMode, BootOptions, BootProtocol, BootProtocolId,
    BootState,
};
use crate::error::PlatformError;

/// Default MROM base address matching `ref-rv64`.
const DEFAULT_MROM_BASE: u64 = 0x0000_1000;
const KERNEL_OFFSET_PROP: &str = "machina,kernel-offset";
const INITRD_MIN_OFFSET: u64 = 0x200_0000;

/// RISC-V `fw_dynamic` boot protocol (`riscv-fw-dynamic`).
#[derive(Debug, Clone, Copy, Default)]
pub struct RiscvFwDynamicBoot;

impl BootProtocol for RiscvFwDynamicBoot {
    fn id(&self) -> BootProtocolId {
        BootProtocolId::RiscvFwDynamic
    }

    fn boot(
        &self,
        tree: &DeviceTree,
        address_space: &AddressSpace,
        options: &BootOptions,
    ) -> Result<BootState, PlatformError> {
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
        let (ram_base, ram_size) = first_memory_range(tree)?;
        let (mrom_base, rom_in_dt) = resolve_boot_rom(tree, DEFAULT_MROM_BASE)?;
        let hart_id = cpu_hart_id(tree, &options.boot_cpu)?;

        if options.bios == BiosMode::Builtin {
            return boot_builtin(
                tree,
                address_space,
                options,
                cpus.len(),
                hart_id,
                ram_base,
                ram_size,
                mrom_base,
                rom_in_dt,
            );
        }

        let kernel_offset = resolve_kernel_offset(tree)?;
        let fw_name = resolve_firmware_name(tree, FW_FILENAME)?;
        let has_firmware = !matches!(options.bios, BiosMode::None);

        // Load firmware at RAM base when enabled.
        let fw_entry = match &options.bios {
            BiosMode::None => None,
            BiosMode::File(path) => {
                let data = read_file(path)?;
                let loaded =
                    load_blob(&data, Some(path), ram_base, address_space)?;
                is_elf(&data).then_some(loaded.entry)
            }
            BiosMode::Default => {
                let loaded =
                    load_default_firmware(fw_name, ram_base, address_space)?;
                Some(loaded.entry)
            }
            BiosMode::Builtin => unreachable!(),
        };

        // Load kernel after firmware (or at RAM base with -bios none).
        let mut kernel_high = ram_base;
        let kernel_entry = if let Some(path) = &options.kernel {
            let data = read_file(path)?;
            let load_addr = if has_firmware {
                ram_base + kernel_offset
            } else {
                ram_base
            };
            let loaded =
                load_blob(&data, Some(path), load_addr, address_space)?;
            kernel_high = loaded.high_addr;
            Some(loaded.entry)
        } else {
            None
        };

        // Load initrd after the kernel if given.
        let initrd_range = load_initrd(
            options,
            ram_base,
            ram_size,
            ram_base + kernel_offset + INITRD_MIN_OFFSET,
            kernel_high,
            address_space,
        )?;

        // Build/fixup guest DTB and place near the top of RAM.
        let fdt = build_guest_dtb(
            tree,
            options.dtb.as_deref(),
            options.cmdline.as_deref(),
            initrd_range,
        )?;
        let fdt_addr = place_fdt(&fdt, ram_base, ram_size, address_space)?;

        let start_addr = if let Some(entry) = fw_entry {
            entry
        } else if has_firmware {
            ram_base
        } else if let Some(entry) = kernel_entry {
            entry
        } else {
            ram_base
        };
        let dinfo_next = kernel_entry.unwrap_or(ram_base + kernel_offset);

        write_reset_vec(
            address_space,
            mrom_base,
            start_addr,
            fdt_addr,
            dinfo_next,
            has_firmware,
            hart_id,
        )?;

        let mut state = BootState::all_off(cpus.len());
        state.cpus[options.boot_cpu.index] = mrom_cpu_state(mrom_base);
        state.guest_dtb = Some(fdt);
        state.dtb_addr = Some(fdt_addr);
        Ok(state)
    }
}

#[allow(clippy::too_many_arguments)]
fn boot_builtin(
    tree: &DeviceTree,
    address_space: &AddressSpace,
    options: &BootOptions,
    cpu_count: usize,
    hart_id: u64,
    ram_base: u64,
    ram_size: u64,
    mrom_base: u64,
    rom_in_dt: bool,
) -> Result<BootState, PlatformError> {
    let kernel_path =
        options
            .kernel
            .as_ref()
            .ok_or(PlatformError::BootKernelMissing {
                protocol: BootProtocolId::RiscvFwDynamic.name(),
            })?;
    let data = read_file(kernel_path)?;
    let (entry, kernel_end) = if is_elf(&data) {
        let info = loader::load_elf(&data, ram_base, address_space).map_err(
            |reason| PlatformError::BootImageLoad {
                file: Some(kernel_path.clone()),
                reason,
            },
        )?;
        let bias = info.bias.unwrap_or(0);
        let raw_entry = info.entry.0.wrapping_sub(bias);
        let entry = if raw_entry != 0 {
            info.entry.0
        } else {
            loader::elf_find_symbol(&data, "_start")
                .or_else(|| loader::elf_find_symbol(&data, "__start"))
                .map_or(ram_base, |addr| addr + bias)
        };
        (entry, info.high_addr)
    } else {
        let info =
            loader::load_binary(&data, GPA::new(ram_base), address_space)
                .map_err(|reason| PlatformError::BootImageLoad {
                    file: Some(kernel_path.clone()),
                    reason,
                })?;
        (ram_base, info.high_addr)
    };

    let initrd_range = load_initrd(
        options,
        ram_base,
        ram_size,
        ram_base + INITRD_MIN_OFFSET,
        kernel_end,
        address_space,
    )?;

    let fdt = build_guest_dtb(
        tree,
        options.dtb.as_deref(),
        options.cmdline.as_deref(),
        initrd_range,
    )?;
    let fdt_addr = place_fdt(&fdt, ram_base, ram_size, address_space)?;

    write_halt_stub(address_space, mrom_base, rom_in_dt)?;

    let mut state = BootState::all_off(cpu_count);
    state.cpus[options.boot_cpu.index] =
        builtin_sbi_cpu_state(entry, hart_id, fdt_addr);
    state.guest_dtb = Some(fdt);
    state.dtb_addr = Some(fdt_addr);
    Ok(state)
}

fn resolve_kernel_offset(tree: &DeviceTree) -> Result<u64, PlatformError> {
    let Some(chosen) = tree.node_by_path(CHOSEN) else {
        return Ok(KERNEL_OFFSET);
    };
    Ok(read_optional_u64_prop(tree, chosen, KERNEL_OFFSET_PROP)?
        .unwrap_or(KERNEL_OFFSET))
}

fn load_initrd(
    options: &BootOptions,
    ram_base: u64,
    ram_size: u64,
    min_start: u64,
    kernel_high: u64,
    address_space: &AddressSpace,
) -> Result<Option<(u64, u64)>, PlatformError> {
    let Some(path) = &options.initrd else {
        return Ok(None);
    };
    let data = read_file(path)?;
    let after_kernel = align_up_4k(kernel_high);
    let start = min_start.max(after_kernel);
    let end = start.checked_add(data.len() as u64).ok_or_else(|| {
        PlatformError::BootImageLoad {
            file: Some(path.clone()),
            reason: String::from("initrd end address overflows u64"),
        }
    })?;
    let ram_end = ram_base.saturating_add(ram_size);
    let usable_end = ram_end.saturating_sub(FDT_RESERVE);
    if end > usable_end {
        return Err(PlatformError::BootImageLoad {
            file: Some(path.clone()),
            reason: format!(
                "initrd ({} bytes) exceeds usable RAM \
                 (end {end:#x} > {usable_end:#x})",
                data.len()
            ),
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

fn place_fdt(
    fdt: &[u8],
    ram_base: u64,
    ram_size: u64,
    address_space: &AddressSpace,
) -> Result<u64, PlatformError> {
    let fdt_len = fdt.len() as u64;
    let offset = ram_size
        .checked_sub(FDT_MARGIN)
        .and_then(|avail| avail.checked_sub(fdt_len))
        .ok_or_else(|| PlatformError::BootImageLoad {
            file: None,
            reason: String::from("FDT blob larger than available RAM"),
        })?
        & !0x7;
    let addr = ram_base + offset;
    loader::load_binary(fdt, GPA::new(addr), address_space).map_err(
        |reason| PlatformError::BootImageLoad { file: None, reason },
    )?;
    Ok(addr)
}

/// Builds the finalized guest DTB: either fixes up the caller's external
/// `-dtb` or sanitizes a clone of the board devicetree.
fn build_guest_dtb(
    board_tree: &DeviceTree,
    external_dtb: Option<&std::path::Path>,
    cmdline: Option<&str>,
    initrd_range: Option<(u64, u64)>,
) -> Result<Vec<u8>, PlatformError> {
    if let Some(path) = external_dtb {
        let blob = read_file(path)?;
        let mut dt = DeviceTree::from_dtb(&blob).map_err(|source| {
            PlatformError::DtCompile {
                path: path.to_path_buf(),
                source,
            }
        })?;
        apply_chosen_fixups(&mut dt, cmdline, initrd_range)?;
        return Ok(dt.to_dtb());
    }

    let mut guest = board_tree.clone();
    sanitize_board_tree(&mut guest)?;
    let chosen = apply_chosen_fixups(&mut guest, cmdline, initrd_range)?;
    ensure_stdout_path(&mut guest, chosen)?;
    Ok(guest.to_dtb())
}

/// Strips host-only nodes and properties from a board devicetree before
/// handing it to the guest:
/// - disabled nodes (such as inactive CPUs and unattached virtio slots),
/// - `machina,rom` / boot-ROM nodes,
/// - `interrupts-extended` and `cpu-map` references to removed nodes,
/// - `/__symbols__`,
/// - `machina,*` host metadata properties.
fn sanitize_board_tree(guest: &mut DeviceTree) -> Result<(), PlatformError> {
    let mut doomed_paths = Vec::new();
    let mut removed_phandles = HashSet::new();

    let boot_rom_node = guest
        .node_by_path(CHOSEN)
        .and_then(|chosen| guest.get_u32(chosen, "machina,boot-rom").ok())
        .and_then(|phandle| guest.node_by_phandle(phandle));

    collect_doomed(
        guest,
        guest.root(),
        boot_rom_node,
        &mut doomed_paths,
        &mut removed_phandles,
    )?;

    if !removed_phandles.is_empty() {
        prune_interrupts_extended(guest, &doomed_paths, &removed_phandles)?;
        prune_cpu_map_phandles(guest, &removed_phandles, &mut doomed_paths)?;
    }

    if let Some(symbols) = guest.node_by_path("/__symbols__") {
        guest
            .remove_node(symbols)
            .map_err(|e| dt_err("/__symbols__", e))?;
    }

    for path in doomed_paths {
        if let Some(node) = guest.node_by_path(&path) {
            guest.remove_node(node).map_err(|e| dt_err(&path, e))?;
        }
    }

    strip_machina_props(guest)
}

fn collect_doomed(
    tree: &DeviceTree,
    node: NodeId,
    boot_rom_node: Option<NodeId>,
    doomed_paths: &mut Vec<String>,
    removed_phandles: &mut HashSet<u32>,
) -> Result<(), PlatformError> {
    let path = tree.path(node).map_err(|e| dt_err("?", e))?.to_string();
    let is_rom = Some(node) == boot_rom_node
        || tree.compatible(node).iter().any(|c| c == "machina,rom");
    if node != tree.root() && (!tree.is_enabled(node) || is_rom) {
        collect_subtree_phandles(tree, node, removed_phandles)?;
        doomed_paths.push(path);
        return Ok(());
    }
    for &child in tree.children(node).map_err(|e| dt_err(&path, e))? {
        collect_doomed(
            tree,
            child,
            boot_rom_node,
            doomed_paths,
            removed_phandles,
        )?;
    }
    Ok(())
}

fn collect_subtree_phandles(
    tree: &DeviceTree,
    node: NodeId,
    out: &mut HashSet<u32>,
) -> Result<(), PlatformError> {
    for prop in ["phandle", "linux,phandle"] {
        if let Ok(phandle) = tree.get_u32(node, prop) {
            out.insert(phandle);
        }
    }
    let path = tree.path(node).map_err(|e| dt_err("?", e))?.to_string();
    for &child in tree.children(node).map_err(|e| dt_err(&path, e))? {
        collect_subtree_phandles(tree, child, out)?;
    }
    Ok(())
}

fn prune_interrupts_extended(
    guest: &mut DeviceTree,
    doomed_paths: &[String],
    removed_phandles: &HashSet<u32>,
) -> Result<(), PlatformError> {
    let mut updates: Vec<(NodeId, Vec<u32>)> = Vec::new();
    collect_irq_ext_updates(
        guest,
        guest.root(),
        doomed_paths,
        removed_phandles,
        &mut updates,
    )?;
    for (node, kept) in updates {
        let path = guest.path(node).map_err(|e| dt_err("?", e))?.to_string();
        guest
            .set_prop(node, "interrupts-extended", PropValue::U32List(kept))
            .map_err(|e| dt_err(&path, e))?;
    }
    Ok(())
}

fn collect_irq_ext_updates(
    tree: &DeviceTree,
    node: NodeId,
    doomed_paths: &[String],
    removed_phandles: &HashSet<u32>,
    out: &mut Vec<(NodeId, Vec<u32>)>,
) -> Result<(), PlatformError> {
    let path = tree.path(node).map_err(|e| dt_err("?", e))?.to_string();
    if doomed_paths.iter().any(|d| d == &path) {
        return Ok(());
    }
    if let Ok(cells) = tree.get_u32_list(node, "interrupts-extended") {
        let mut kept = Vec::with_capacity(cells.len());
        let mut idx = 0;
        let mut valid = true;
        while idx < cells.len() {
            let phandle = cells[idx];
            let n_cells = tree
                .node_by_phandle(phandle)
                .map_or(1, |ctrl| tree.interrupt_cells(ctrl))
                as usize;
            let end = idx + 1 + n_cells;
            if end > cells.len() {
                valid = false;
                break;
            }
            if !removed_phandles.contains(&phandle) {
                kept.extend_from_slice(&cells[idx..end]);
            }
            idx = end;
        }
        if valid && kept.len() != cells.len() {
            out.push((node, kept));
        }
    }
    for &child in tree.children(node).map_err(|e| dt_err(&path, e))? {
        collect_irq_ext_updates(
            tree,
            child,
            doomed_paths,
            removed_phandles,
            out,
        )?;
    }
    Ok(())
}

fn prune_cpu_map_phandles(
    tree: &DeviceTree,
    removed_phandles: &HashSet<u32>,
    doomed_paths: &mut Vec<String>,
) -> Result<(), PlatformError> {
    let Some(map) = tree.node_by_path("/cpus/cpu-map") else {
        return Ok(());
    };
    if cpu_map_entry_dead(tree, map, removed_phandles, doomed_paths)? {
        doomed_paths.push(String::from("/cpus/cpu-map"));
    }
    Ok(())
}

fn cpu_map_entry_dead(
    tree: &DeviceTree,
    node: NodeId,
    removed_phandles: &HashSet<u32>,
    doomed_paths: &mut Vec<String>,
) -> Result<bool, PlatformError> {
    let path = tree.path(node).map_err(|e| dt_err("?", e))?.to_string();
    if let Ok(phandle) = tree.get_u32(node, "cpu") {
        return Ok(removed_phandles.contains(&phandle));
    }
    let children = tree.children(node).map_err(|e| dt_err(&path, e))?;
    let mut dead = Vec::with_capacity(children.len());
    for &child in children {
        dead.push(cpu_map_entry_dead(
            tree,
            child,
            removed_phandles,
            doomed_paths,
        )?);
    }
    if !dead.is_empty() && dead.iter().all(|d| *d) {
        return Ok(true);
    }
    for (&child, is_dead) in children.iter().zip(dead) {
        if is_dead {
            let child_path =
                tree.path(child).map_err(|e| dt_err("?", e))?.to_string();
            doomed_paths.push(child_path);
        }
    }
    Ok(false)
}

fn strip_machina_props(guest: &mut DeviceTree) -> Result<(), PlatformError> {
    let mut to_remove: Vec<(NodeId, String)> = Vec::new();
    collect_machina_props(guest, guest.root(), &mut to_remove)?;
    for (node, prop) in to_remove {
        let path = guest.path(node).map_err(|e| dt_err("?", e))?.to_string();
        guest
            .remove_prop(node, &prop)
            .map_err(|e| dt_err(&path, e))?;
    }
    Ok(())
}

fn collect_machina_props(
    tree: &DeviceTree,
    node: NodeId,
    out: &mut Vec<(NodeId, String)>,
) -> Result<(), PlatformError> {
    let path = tree.path(node).map_err(|e| dt_err("?", e))?.to_string();
    for name in tree.property_names(node).map_err(|e| dt_err(&path, e))? {
        if name.starts_with("machina,") {
            out.push((node, name.to_string()));
        }
    }
    for &child in tree.children(node).map_err(|e| dt_err(&path, e))? {
        collect_machina_props(tree, child, out)?;
    }
    Ok(())
}

fn ensure_stdout_path(
    guest: &mut DeviceTree,
    chosen: NodeId,
) -> Result<(), PlatformError> {
    if guest.property(chosen, "stdout-path").is_ok() {
        return Ok(());
    }
    let serial0 = guest
        .node_by_path("/aliases")
        .and_then(|aliases| guest.get_str(aliases, "serial0").ok())
        .map(str::to_string);
    if let Some(path) = serial0 {
        guest
            .set_prop(chosen, "stdout-path", PropValue::Str(path))
            .map_err(|e| dt_err(CHOSEN, e))?;
    }
    Ok(())
}
