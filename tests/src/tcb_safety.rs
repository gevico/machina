use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use machina_accel::exec::{
    cpu_exec_loop, cpu_exec_loop_env, exec_single_insn, ExecEnv, ExitReason,
    PerCpuState, PlatformConsistency,
};
use machina_accel::new_host_backend;
use machina_core::address::GPA;
use machina_core::wfi::WfiWaker;
use machina_guest_loongarch::loongarch::cpu::{
    LoongArchCpu, EXIT_FLAG_PTR_CPU_OFFSET, GUEST_BASE_CPU_OFFSET,
};
use machina_guest_riscv::riscv::cpu::{RiscvCpu, FFLAGS_OFFSET};
use machina_guest_riscv::riscv::csr::PrivLevel;
use machina_memory::address_space::AddressSpace;
use machina_memory::ram::RamBlock;
use machina_memory::region::MemoryRegion;
use machina_system::cpus::{
    exit_flag_ptr_offset, riscv_soft_mmu_config, FullSystemCpu,
};
use machina_system::gdb::GdbState;
use machina_system::loongarch_cpu::{
    loongarch_soft_mmu_config, LoongArchFullSystemCpu,
};
use machina_system::CpuManager;

const RAM_BASE: u64 = 0x8000_0000;
const RAM_SIZE: u64 = 0x4_0000; // 256 KiB

fn rv_addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    (((imm as u32) & 0xFFF) << 20) | (rs1 << 15) | (rd << 7) | 0x13
}

fn rv_c_addi(rd: u32, imm: i32) -> u16 {
    let imm = imm as u32;
    let b5 = (imm >> 5) & 1;
    let lo = imm & 0x1F;
    ((b5 << 12) | (rd << 7) | (lo << 2) | 0b01) as u16
}

fn rv_beq(rs1: u32, rs2: u32, imm: i32) -> u32 {
    let u = imm as u32;
    let b12 = (u >> 12) & 1;
    let b11 = (u >> 11) & 1;
    let b10_5 = (u >> 5) & 0x3F;
    let b4_1 = (u >> 1) & 0xF;
    (b12 << 31)
        | (b10_5 << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (b4_1 << 8)
        | (b11 << 7)
        | 0x63
}

fn rv_csrrw(rd: u32, csr: u16, rs1: u32) -> u32 {
    (u32::from(csr) << 20) | (rs1 << 15) | (1 << 12) | (rd << 7) | 0x73
}

const RV_ECALL: u32 = 0x0000_0073;
const RV_JAL_SELF: u32 = 0x0000_006F;

fn make_rv_machine(
    consistency: PlatformConsistency,
) -> (
    ExecEnv<machina_accel::HostBackend>,
    FullSystemCpu,
    Arc<RamBlock>,
    Arc<AddressSpace>,
    Arc<AtomicBool>,
) {
    let mut root = MemoryRegion::container("root", 1u64 << 40);
    let (ram_region, ram) = MemoryRegion::ram("ram", RAM_SIZE);
    root.add_subregion(ram_region, GPA::new(RAM_BASE));
    let space = Arc::new(AddressSpace::new(root));

    let mut backend = new_host_backend();
    backend.set_fflags_offset(FFLAGS_OFFSET as usize);
    backend.mmio = Some(riscv_soft_mmu_config());
    backend.exit_flag_ptr_off = exit_flag_ptr_offset();
    let env = ExecEnv::new_with_consistency(backend, consistency);

    let mut rv = RiscvCpu::new();
    rv.pc = RAM_BASE;
    let stop = Arc::new(AtomicBool::new(true));
    let mut cpu = FullSystemCpu::new(
        rv,
        Arc::clone(&ram),
        RAM_BASE,
        Arc::new(AtomicU64::new(0)),
        Arc::new(WfiWaker::new()),
        Some(Arc::clone(&space)),
        Arc::clone(&stop),
    );
    cpu.set_code_pages_registry(Arc::clone(&env.shared.code_pages));
    cpu.set_atomic_lock(Arc::clone(&env.shared.atomic_lock));
    (env, cpu, ram, space, stop)
}

#[test]
fn exit_flag_slot_interrupts_running_cpu_exec_loop_without_aliasing() {
    let (mut env, mut cpu, ram, _space, stop) =
        make_rv_machine(PlatformConsistency::new());
    // Tight self-looping `jal x0, 0` that stays inside chained goto_tb until
    // the heap-pinned ExitFlagSlot is signaled from another thread.
    assert!(ram.write_bytes(0, &RV_JAL_SELF.to_le_bytes()));

    let exit_cb = cpu.exit_request_handle();
    let stop_clone = Arc::clone(&stop);
    let kicker = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(20));
        stop_clone.store(false, Ordering::SeqCst);
        exit_cb();
    });

    let start = Instant::now();
    let reason = cpu_exec_loop_env(&mut env, &mut cpu);
    kicker.join().unwrap();

    assert_eq!(reason, ExitReason::Halted);
    assert!(
        start.elapsed() < Duration::from_secs(2),
        "ExitFlagSlot must break chained goto_tb promptly"
    );
}

#[test]
fn reset_code_cache_invalidates_per_cpu_jump_cache_without_oob() {
    let (env, mut cpu, ram, _space, _stop) =
        make_rv_machine(PlatformConsistency::new());
    let prog = [rv_addi(1, 1, 5), rv_addi(2, 1, 3), RV_ECALL];
    for (i, w) in prog.iter().enumerate() {
        assert!(ram.write_bytes((i * 4) as u64, &w.to_le_bytes()));
    }

    let mut per_cpu = PerCpuState::new();
    let r1 = cpu_exec_loop(&env.shared, &mut per_cpu, &mut cpu);
    assert_eq!(r1, ExitReason::Ecall { priv_level: 3 });
    assert_eq!(cpu.cpu.gpr[1], 5);
    assert_eq!(cpu.cpu.gpr[2], 8);

    // Flush the entire TB store and rewind the code buffer while reusing the
    // exact same `PerCpuState` whose jump cache still holds old TB indices.
    env.shared.reset_code_cache();

    cpu.cpu.pc = RAM_BASE;
    let r2 = cpu_exec_loop(&env.shared, &mut per_cpu, &mut cpu);
    assert_eq!(r2, ExitReason::Ecall { priv_level: 3 });
    assert_eq!(cpu.cpu.gpr[1], 10);
    assert_eq!(cpu.cpu.gpr[2], 13);
}

#[test]
fn exec_single_insn_interleaved_with_multi_insn_tb_retires_one_insn() {
    let (env, mut cpu, ram, _space, _stop) =
        make_rv_machine(PlatformConsistency::new());
    let prog = [
        rv_addi(1, 0, 1),
        rv_addi(2, 0, 2),
        rv_addi(3, 0, 3),
        RV_ECALL,
    ];
    for (i, w) in prog.iter().enumerate() {
        assert!(ram.write_bytes((i * 4) as u64, &w.to_le_bytes()));
    }

    let mut per_cpu = PerCpuState::new();
    // First populate the cache with a normal multi-instruction TB at RAM_BASE.
    let reason = cpu_exec_loop(&env.shared, &mut per_cpu, &mut cpu);
    assert_eq!(reason, ExitReason::Ecall { priv_level: 3 });
    assert_eq!((cpu.cpu.gpr[1], cpu.cpu.gpr[2], cpu.cpu.gpr[3]), (1, 2, 3));

    // Reset state and step once via `exec_single_insn`: it must NOT reuse the
    // cached 4-instruction TB and must retire strictly one instruction.
    cpu.cpu.gpr[1] = 0;
    cpu.cpu.gpr[2] = 0;
    cpu.cpu.gpr[3] = 0;
    cpu.cpu.pc = RAM_BASE;

    assert!(exec_single_insn(&env.shared, &mut per_cpu, &mut cpu).is_some());
    assert_eq!(cpu.cpu.pc, RAM_BASE + 4);
    assert_eq!((cpu.cpu.gpr[1], cpu.cpu.gpr[2], cpu.cpu.gpr[3]), (1, 0, 0));

    assert!(exec_single_insn(&env.shared, &mut per_cpu, &mut cpu).is_some());
    assert_eq!(cpu.cpu.pc, RAM_BASE + 8);
    assert_eq!((cpu.cpu.gpr[1], cpu.cpu.gpr[2], cpu.cpu.gpr[3]), (1, 2, 0));
}

#[test]
fn riscv_cross_page_0xffc_compressed_then_0xffe_32bit_insn() {
    let (mut env, mut cpu, ram, _space, _stop) =
        make_rv_machine(PlatformConsistency::new());

    // 0xffc: 16-bit compressed `c.addi x1, 5`
    // 0xffe..0x1002: 32-bit `addi x2, x1, 7` straddling page 0 and page 1
    // 0x1002: `ecall`
    let c_insn = rv_c_addi(1, 5);
    let cross_insn = rv_addi(2, 1, 7);
    assert!(ram.write_bytes(0xFFC, &c_insn.to_le_bytes()));
    assert!(ram.write_bytes(0xFFE, &cross_insn.to_le_bytes()));
    assert!(ram.write_bytes(0x1002, &RV_ECALL.to_le_bytes()));

    cpu.cpu.pc = RAM_BASE + 0xFFC;
    let reason = cpu_exec_loop_env(&mut env, &mut cpu);
    assert_eq!(reason, ExitReason::Ecall { priv_level: 3 });
    assert_eq!(cpu.cpu.gpr[1], 5);
    assert_eq!(cpu.cpu.gpr[2], 12);
    assert_eq!(cpu.cpu.pc, RAM_BASE + 0x1002);
}

#[test]
fn riscv_0xffa_branch_does_not_speculatively_fault_on_unmapped_page_b() {
    let (mut env, mut cpu, ram, _space, _stop) =
        make_rv_machine(PlatformConsistency::new());

    // Build a minimal Sv39 page table mapping ONLY VA 0x1000 -> PA RAM_BASE
    // (leaf R/W/X/A/D), leaving VA 0x2000 completely unmapped.
    let l2_pa = RAM_BASE + 0x2000;
    let l1_pa = RAM_BASE + 0x3000;
    let l0_pa = RAM_BASE + 0x4000;
    let code_pa = RAM_BASE;

    let pte_ptr = |pa: u64| ((pa >> 12) << 10) | 0x1; // V=1
    let pte_leaf_rwx = |pa: u64| ((pa >> 12) << 10) | 0xCF; // V|R|W|X|A|D

    // VA 0x1000 has VPN2=0, VPN1=0, VPN0=1.
    assert!(ram.write_bytes(0x2000, &pte_ptr(l1_pa).to_le_bytes()));
    assert!(ram.write_bytes(0x3000, &pte_ptr(l0_pa).to_le_bytes()));
    assert!(ram.write_bytes(0x4000 + 8, &pte_leaf_rwx(code_pa).to_le_bytes()));

    // At 0x1ff2: `ecall`
    // At 0x1ffa: `beq x0, x0, -8` (jumps backwards to 0x1ff2, never reaches 0x1ffe)
    // At 0x1ffe: low 16 bits of a 32-bit instruction (bits [1:0] = 0b11)
    assert!(ram.write_bytes(0xFF2, &RV_ECALL.to_le_bytes()));
    assert!(ram.write_bytes(0xFFA, &rv_beq(0, 0, -8).to_le_bytes()));
    assert!(ram.write_bytes(0xFFE, &0x0013u16.to_le_bytes()));

    // Open PMP for S-mode and enable Sv39.
    cpu.cpu.try_csr_write(0x3A0, 0x1F).unwrap();
    cpu.cpu.try_csr_write(0x3B0, u64::MAX).unwrap();
    let satp = (8u64 << 60) | (l2_pa >> 12);
    cpu.cpu.try_csr_write(0x180, satp).unwrap();
    cpu.cpu.set_priv(PrivLevel::Supervisor);
    cpu.cpu.pc = 0x1FFA;

    let reason = cpu_exec_loop_env(&mut env, &mut cpu);
    assert_eq!(
        reason,
        ExitReason::Ecall { priv_level: 1 },
        "branch at 0xffa must not speculatively fault on unmapped page B"
    );
    assert_eq!(cpu.cpu.pc, 0x1FF2);
    assert_eq!(cpu.cpu.csr.mcause, 0);
}

#[test]
fn riscv_cross_page_0xffe_page_b_write_invalidates_tb() {
    let consistency = PlatformConsistency::new();
    let (mut env, mut cpu, ram, _space, _stop) =
        make_rv_machine(consistency.clone());

    let insn1 = rv_addi(1, 0, 11);
    assert!(ram.write_bytes(0xFFE, &insn1.to_le_bytes()));
    assert!(ram.write_bytes(0x1002, &RV_ECALL.to_le_bytes()));

    cpu.cpu.pc = RAM_BASE + 0xFFE;
    assert_eq!(
        cpu_exec_loop_env(&mut env, &mut cpu),
        ExitReason::Ecall { priv_level: 3 }
    );
    assert_eq!(cpu.cpu.gpr[1], 11);

    // Overwrite ONLY the upper 16 bits on page B (0x1000..0x1002) to change
    // the immediate from 11 to 29, then notify code-page write on page B.
    let insn2 = rv_addi(1, 0, 29);
    let hi2 = ((insn2 >> 16) as u16).to_le_bytes();
    assert!(ram.write_bytes(0x1000, &hi2));
    let page_b = (RAM_BASE + 0x1000) >> 12;
    assert!(
        consistency.code_pages.is_code_page(page_b),
        "cross-page TB must register page B in CodePageRegistry"
    );
    consistency.code_pages.notify_write(page_b);

    cpu.cpu.gpr[1] = 0;
    cpu.cpu.pc = RAM_BASE + 0xFFE;
    assert_eq!(
        cpu_exec_loop_env(&mut env, &mut cpu),
        ExitReason::Ecall { priv_level: 3 }
    );
    assert_eq!(
        cpu.cpu.gpr[1], 29,
        "writing page B must invalidate the cross-page TB starting at 0xffe"
    );
}

#[test]
fn riscv_cross_page_0xffe_privileged_csr_executes_correctly() {
    let (mut env, mut cpu, ram, _space, _stop) =
        make_rv_machine(PlatformConsistency::new());

    // Place `csrrw x2, mscratch, x1` straddling 0xffe..0x1002.
    let csr_insn = rv_csrrw(2, 0x340, 1);
    assert!(ram.write_bytes(0xFFE, &csr_insn.to_le_bytes()));
    assert!(ram.write_bytes(0x1002, &RV_ECALL.to_le_bytes()));

    cpu.cpu.gpr[1] = 0x1234_5678;
    cpu.cpu.csr.mscratch = 0x9ABC_DEF0;
    cpu.cpu.pc = RAM_BASE + 0xFFE;

    let reason = cpu_exec_loop_env(&mut env, &mut cpu);
    assert_eq!(reason, ExitReason::Ecall { priv_level: 3 });
    assert_eq!(cpu.cpu.gpr[2], 0x9ABC_DEF0);
    assert_eq!(cpu.cpu.csr.mscratch, 0x1234_5678);
    assert_eq!(cpu.cpu.pc, RAM_BASE + 0x1002);
}

#[test]
fn dma_and_gdb_writes_invalidate_cached_code_pages_and_reservations() {
    let consistency = PlatformConsistency::new();
    let (mut env, mut cpu, ram, space, _stop) =
        make_rv_machine(consistency.clone());

    let obs_c = consistency.clone();
    space.set_write_observer(Arc::new(move |pa, len| {
        if len == 0 {
            return;
        }
        obs_c.atomic_lock.invalidate_range(pa, len);
        let first = pa >> 12;
        let last = pa.saturating_add((len - 1) as u64) >> 12;
        for page in first..=last {
            if obs_c.code_pages.is_code_page(page) {
                obs_c.code_pages.notify_write(page);
            }
        }
    }));

    let gdb = GdbState::new();
    gdb.set_mem_access_with_consistency(
        Some((Arc::clone(&ram), RAM_BASE)),
        Some(Arc::clone(&space)),
        Some(consistency.clone()),
    );

    assert!(ram.write_bytes(0, &rv_addi(1, 0, 10).to_le_bytes()));
    assert!(ram.write_bytes(4, &RV_ECALL.to_le_bytes()));

    // Translate and run initial code.
    assert_eq!(
        cpu_exec_loop_env(&mut env, &mut cpu),
        ExitReason::Ecall { priv_level: 3 }
    );
    assert_eq!(cpu.cpu.gpr[1], 10);

    // Part A: DMA write through `AddressSpace::write_bytes` (and its DMA view).
    let dma = space.dma_memory_space();
    let res_pa = RAM_BASE + 0x200;
    consistency.atomic_lock.reserve(1, res_pa);
    assert!(
        dma.write_bytes(GPA::new(RAM_BASE), &rv_addi(1, 0, 20).to_le_bytes())
    );
    assert!(dma.write_bytes(GPA::new(res_pa), &42u64.to_le_bytes()));
    assert!(
        !consistency.atomic_lock.consume_reservation(1, res_pa),
        "DMA write must invalidate overlapping LR/SC reservation"
    );

    cpu.cpu.gpr[1] = 0;
    cpu.cpu.pc = RAM_BASE;
    assert_eq!(
        cpu_exec_loop_env(&mut env, &mut cpu),
        ExitReason::Ecall { priv_level: 3 }
    );
    assert_eq!(
        cpu.cpu.gpr[1], 20,
        "DMA write to code page must invalidate cached TB"
    );

    // Part B: GDB write through `GdbState::write_memory`.
    consistency.atomic_lock.reserve(1, res_pa);
    assert!(gdb.write_memory(RAM_BASE, &rv_addi(1, 0, 30).to_le_bytes()));
    assert!(gdb.write_memory(res_pa, &99u64.to_le_bytes()));
    assert!(
        !consistency.atomic_lock.consume_reservation(1, res_pa),
        "GDB write must invalidate overlapping LR/SC reservation"
    );

    cpu.cpu.gpr[1] = 0;
    cpu.cpu.pc = RAM_BASE;
    assert_eq!(
        cpu_exec_loop_env(&mut env, &mut cpu),
        ExitReason::Ecall { priv_level: 3 }
    );
    assert_eq!(
        cpu.cpu.gpr[1], 30,
        "GDB write to code page must invalidate cached TB"
    );
}

#[test]
fn ram_block_and_address_space_concurrent_mixed_width_and_atomic_zero_bytes() {
    let mut root = MemoryRegion::container("root", 1u64 << 32);
    let (ram_region, ram) = MemoryRegion::ram("ram", 0x4000);
    let (rom_region, rom) = MemoryRegion::rom("rom", 0x1000);
    assert!(ram.write_bytes(0, &[0xAAu8; 0x4000]));
    assert!(rom.write_bytes(0, &[0x55u8; 0x1000]));
    root.add_subregion(ram_region, GPA::new(0x0000));
    root.add_subregion(rom_region, GPA::new(0x4000));
    let space = Arc::new(AddressSpace::new(root));

    // Zeroing across multiple 4 KiB RAM pages into a ROM region must fail
    // atomically without modifying ANY byte in the earlier RAM pages.
    assert!(!space.zero_bytes(GPA::new(0x1000), 0x3800));
    let mut check = vec![0u8; 0x3000];
    assert!(ram.read_bytes(0x1000, &mut check));
    assert!(
        check.iter().all(|&b| b == 0xAA),
        "failed multi-page zero_bytes across RAM/ROM must leave all RAM intact"
    );

    // Aligned 64-bit accesses on `RamBlock` must be single-copy atomic:
    // alternating 0 and u64::MAX writes must never tear into hybrid words.
    assert!(ram.write_atomic(0, 8, 0));
    let done = Arc::new(AtomicBool::new(false));
    std::thread::scope(|s| {
        let w_ram = Arc::clone(&ram);
        let w_done = Arc::clone(&done);
        s.spawn(move || {
            for iter in 0..20_000u64 {
                let val = if iter % 2 == 0 { 0 } else { u64::MAX };
                assert!(w_ram.write_atomic(0, 8, val));
            }
            w_done.store(true, Ordering::Release);
        });
        for _ in 0..2 {
            let r_ram = Arc::clone(&ram);
            let r_done = Arc::clone(&done);
            s.spawn(move || {
                while !r_done.load(Ordering::Acquire) {
                    let got = r_ram.read_atomic(0, 8).unwrap();
                    assert!(
                        got == 0 || got == u64::MAX,
                        "torn 64-bit read observed: {got:#018x}"
                    );
                }
            });
        }
    });

    // Concurrent mixed-width accesses on distinct sub-words of one 8-byte
    // word must never corrupt sibling bytes.
    assert!(ram.write_atomic(8, 8, 0));
    std::thread::scope(|s| {
        let ram_lo = Arc::clone(&ram);
        let ram_hi = Arc::clone(&ram);
        s.spawn(move || {
            for v in 1..=2000u64 {
                assert!(ram_lo.write_atomic(8, 4, v));
            }
        });
        s.spawn(move || {
            for v in 1..=2000u64 {
                assert!(ram_hi.write_atomic(12, 4, v << 1));
            }
        });
    });
    assert_eq!(ram.read_atomic(8, 4), Some(2000));
    assert_eq!(ram.read_atomic(12, 4), Some(4000));
}

#[test]
#[should_panic(expected = "CpuManager cannot mix RISC-V and LoongArch CPUs")]
fn cpu_manager_rejects_mixed_isa_cluster() {
    let (_, rv_cpu, ram, space, stop) =
        make_rv_machine(PlatformConsistency::new());
    let la_cpu = LoongArchFullSystemCpu::new(
        LoongArchCpu::new(),
        ram,
        0,
        Some(space),
        stop,
    );
    let mut mgr = CpuManager::new();
    mgr.add_cpu(rv_cpu);
    mgr.add_loongarch_cpu(la_cpu);
}

#[test]
#[should_panic(
    expected = "SharedState cannot execute mismatched GuestCpu::Env types"
)]
fn shared_state_rejects_mismatched_cpu_env_type() {
    let (mut env, mut rv_cpu, ram, space, stop) =
        make_rv_machine(PlatformConsistency::new());
    assert!(ram.write_bytes(0, &RV_ECALL.to_le_bytes()));
    assert_eq!(
        cpu_exec_loop_env(&mut env, &mut rv_cpu),
        ExitReason::Ecall { priv_level: 3 }
    );

    let mut la_cpu = LoongArchFullSystemCpu::new(
        LoongArchCpu::new(),
        ram,
        0,
        Some(space),
        stop,
    );
    let _ = cpu_exec_loop_env(&mut env, &mut la_cpu);
}

#[test]
fn set_ram_flushes_stale_tlb_and_reservations() {
    let ram1 = Arc::new(RamBlock::new(0x2000));
    let ram2 = Arc::new(RamBlock::new(0x2000));

    let mut rv = RiscvCpu::new();
    rv.set_ram(Arc::clone(&ram1), 0x8000_0000);
    rv.load_res = 0x8000_0100;
    rv.mmu.fill_identity_with_perms(
        0x8000_0000,
        rv.guest_base as usize,
        true,
        true,
        true,
    );
    rv.set_ram(Arc::clone(&ram2), 0x9000_0000);
    assert_eq!(rv.load_res, u64::MAX);
    assert!(rv.mmu.tlb_lookup_code_phys(0x8000_0000).is_none());

    // LoongArch: execute LL.W on ram1, swap backing RAM via set_ram, then
    // verify SC.W fails because set_ram cleared LL/SC reservation & fast TLB.
    const OP_LL_W: u32 = 0b00100000;
    const OP_SC_W: u32 = 0b00100001;
    let ll_w = (OP_LL_W << 24) | (2 << 5) | 5;
    let sc_w = (OP_SC_W << 24) | (2 << 5) | 5;
    assert!(ram1.write_bytes(0, &ll_w.to_le_bytes()));
    assert!(ram1.write_bytes(4, &sc_w.to_le_bytes()));
    assert!(ram2.write_bytes(0, &ll_w.to_le_bytes()));
    assert!(ram2.write_bytes(4, &sc_w.to_le_bytes()));

    let mut la = LoongArchCpu::new();
    la.set_pc(0);
    la.write_gpr(2, 0x100);
    let mut sys = LoongArchFullSystemCpu::new(
        la,
        Arc::clone(&ram1),
        0,
        None,
        Arc::new(AtomicBool::new(true)),
    );
    let mut backend = new_host_backend();
    backend.set_guest_base_offset(GUEST_BASE_CPU_OFFSET);
    backend.mmio = Some(loongarch_soft_mmu_config());
    backend.exit_flag_ptr_off =
        i32::try_from(EXIT_FLAG_PTR_CPU_OFFSET).unwrap();
    let mut env = ExecEnv::new(backend);

    // Step LL.W on ram1.
    assert!(exec_single_insn(&env.shared, &mut env.per_cpu, &mut sys).is_some());
    // Swap RAM via set_ram: must clear reservation and flush fast TLB.
    sys.cpu.set_ram(ram2, 0);
    // Step SC.W: must fail (r5 == 0) because set_ram cleared the reservation.
    assert!(exec_single_insn(&env.shared, &mut env.per_cpu, &mut sys).is_some());
    assert_eq!(
        sys.cpu.read_gpr(5),
        0,
        "set_ram must clear LoongArch LL/SC reservation"
    );
}

#[test]
fn loongarch_sc_records_dirty_code_page() {
    const OP_LL_W: u32 = 0b00100000;
    const OP_SC_W: u32 = 0b00100001;
    const OP_IDLE: u32 = 0b00000110010010001;

    let ram = Arc::new(RamBlock::new(0x4000));
    let target_pa = 0x100u64;
    assert!(ram.write_bytes(target_pa, &0x1122_3344u32.to_le_bytes()));

    let ll_w = (OP_LL_W << 24) | (2 << 5) | 5;
    let sc_w = (OP_SC_W << 24) | (2 << 5) | 5;
    let idle = OP_IDLE << 15;
    let prog = [ll_w, sc_w, idle];
    for (i, w) in prog.iter().enumerate() {
        assert!(ram.write_bytes((i * 4) as u64, &w.to_le_bytes()));
    }

    let mut la = LoongArchCpu::new();
    la.set_pc(0);
    la.write_gpr(2, target_pa);
    let mut sys = LoongArchFullSystemCpu::new(
        la,
        Arc::clone(&ram),
        0,
        None,
        Arc::new(AtomicBool::new(true)),
    );

    let mut backend = new_host_backend();
    backend.set_guest_base_offset(GUEST_BASE_CPU_OFFSET);
    backend.mmio = Some(loongarch_soft_mmu_config());
    backend.exit_flag_ptr_off =
        i32::try_from(EXIT_FLAG_PTR_CPU_OFFSET).unwrap();
    let mut env = ExecEnv::new(backend);
    sys.set_code_pages_registry(Arc::clone(&env.shared.code_pages));

    // Step through LL.W and SC.W with `exec_single_insn` so `dirty_pages` is
    // not drained by `cpu_exec_loop` before we inspect it.
    assert!(exec_single_insn(&env.shared, &mut env.per_cpu, &mut sys).is_some());
    assert!(exec_single_insn(&env.shared, &mut env.per_cpu, &mut sys).is_some());

    assert_eq!(sys.cpu.read_gpr(5), 1, "sc.w must succeed");
    let dirty = sys.cpu.take_dirty_pages();
    assert!(
        dirty.contains(&(target_pa >> 12)),
        "successful LoongArch sc.w must record dirty page for SMC invalidation"
    );
}

#[test]
fn riscv_sv39_cross_page_0xffe_remapped_page_b_misses_stale_tb() {
    let (mut env, mut cpu, ram, _space, _stop) =
        make_rv_machine(PlatformConsistency::new());

    // Sv39 tables: VA 0x1000 -> PA RAM_BASE+0x0000, VA 0x2000 -> PA RAM_BASE+0x1000
    // Later remap VA 0x2000 -> PA RAM_BASE+0x5000 without touching page A.
    let l2_pa = RAM_BASE + 0x2000;
    let l1_pa = RAM_BASE + 0x3000;
    let l0_pa = RAM_BASE + 0x4000;
    let pte_ptr = |pa: u64| ((pa >> 12) << 10) | 0x1;
    let pte_leaf = |pa: u64| ((pa >> 12) << 10) | 0xCF;

    assert!(ram.write_bytes(0x2000, &pte_ptr(l1_pa).to_le_bytes()));
    assert!(ram.write_bytes(0x3000, &pte_ptr(l0_pa).to_le_bytes()));
    assert!(ram.write_bytes(0x4000 + 8, &pte_leaf(RAM_BASE).to_le_bytes()));
    assert!(ram
        .write_bytes(0x4000 + 16, &pte_leaf(RAM_BASE + 0x1000).to_le_bytes()));

    let insn_a = rv_addi(1, 0, 11);
    let insn_b = rv_addi(1, 0, 29);
    assert_eq!(insn_a & 0xFFFF, insn_b & 0xFFFF);
    assert!(ram.write_bytes(0xFFE, &(insn_a as u16).to_le_bytes()));
    assert!(ram.write_bytes(0x1000, &((insn_a >> 16) as u16).to_le_bytes()));
    assert!(ram.write_bytes(0x1002, &RV_ECALL.to_le_bytes()));
    assert!(ram.write_bytes(0x5000, &((insn_b >> 16) as u16).to_le_bytes()));
    assert!(ram.write_bytes(0x5002, &RV_ECALL.to_le_bytes()));

    cpu.cpu.try_csr_write(0x3A0, 0x1F).unwrap();
    cpu.cpu.try_csr_write(0x3B0, u64::MAX).unwrap();
    let satp = (8u64 << 60) | (l2_pa >> 12);
    cpu.cpu.try_csr_write(0x180, satp).unwrap();
    cpu.cpu.set_priv(PrivLevel::Supervisor);
    cpu.cpu.pc = 0x1FFE;

    assert_eq!(
        cpu_exec_loop_env(&mut env, &mut cpu),
        ExitReason::Ecall { priv_level: 1 }
    );
    assert_eq!(cpu.cpu.gpr[1], 11);

    // Remap VA 0x2000 -> PA RAM_BASE+0x5000 and flush ONLY page B's TLB entry
    // so page A stays mapped and `tb.phys_pc == cur_phys` matches — proving
    // `phys_pc2` validation rejects the stale cross-page TB.
    assert!(ram
        .write_bytes(0x4000 + 16, &pte_leaf(RAM_BASE + 0x5000).to_le_bytes()));
    cpu.cpu.mmu.flush_page(0x2000 >> 12);
    cpu.cpu.gpr[1] = 0;
    cpu.cpu.pc = 0x1FFE;

    assert_eq!(
        cpu_exec_loop_env(&mut env, &mut cpu),
        ExitReason::Ecall { priv_level: 1 }
    );
    assert_eq!(
        cpu.cpu.gpr[1], 29,
        "remapping page B must invalidate cross-page TB reuse via phys_pc2"
    );

    // Repeat the same page-B-only remap on the single-step `exec_single_insn`
    // path (flipping VA 0x2000 back to PA RAM_BASE+0x1000).
    let mut per_cpu = PerCpuState::new();
    cpu.cpu.gpr[1] = 0;
    cpu.cpu.pc = 0x1FFE;
    assert!(exec_single_insn(&env.shared, &mut per_cpu, &mut cpu).is_some());
    assert_eq!(cpu.cpu.gpr[1], 29);

    assert!(ram
        .write_bytes(0x4000 + 16, &pte_leaf(RAM_BASE + 0x1000).to_le_bytes()));
    cpu.cpu.mmu.flush_page(0x2000 >> 12);
    cpu.cpu.gpr[1] = 0;
    cpu.cpu.pc = 0x1FFE;
    assert!(exec_single_insn(&env.shared, &mut per_cpu, &mut cpu).is_some());
    assert_eq!(
        cpu.cpu.gpr[1], 11,
        "single-step lookup must also reject stale cross-page TB via phys_pc2"
    );
}

#[test]
fn same_cpu_reused_across_two_engines_invalidates_inline_jmp_cache() {
    // jalr x0, x5, 0 (opcode 0x67, rs1=5, rd=0)
    let rv_jalr_x5 = (5u32 << 15) | 0x67;
    let ram = Arc::new(RamBlock::new(RAM_SIZE));
    assert!(ram.write_bytes(0, &rv_jalr_x5.to_le_bytes()));
    assert!(ram.write_bytes(0x100, &rv_addi(1, 0, 11).to_le_bytes()));
    assert!(ram.write_bytes(0x104, &RV_ECALL.to_le_bytes()));

    let make_plain_env = || {
        let mut backend = new_host_backend();
        backend.set_fflags_offset(FFLAGS_OFFSET as usize);
        backend.mmio = Some(riscv_soft_mmu_config());
        backend.exit_flag_ptr_off = exit_flag_ptr_offset();
        ExecEnv::with_code_buffer_size(backend, 4 * 1024 * 1024)
    };
    let mut env1 = make_plain_env();
    let mut env2 = make_plain_env();

    let mut rv = RiscvCpu::new();
    rv.pc = RAM_BASE;
    let mut cpu = FullSystemCpu::new(
        rv,
        Arc::clone(&ram),
        RAM_BASE,
        Arc::new(AtomicU64::new(0)),
        Arc::new(WfiWaker::new()),
        None,
        Arc::new(AtomicBool::new(true)),
    );

    // Run on env1 (translates `addi x1, x0, 11` into env1's code buffer).
    cpu.cpu.gpr[5] = RAM_BASE + 0x100;
    cpu.cpu.pc = RAM_BASE;
    assert_eq!(
        cpu_exec_loop_env(&mut env1, &mut cpu),
        ExitReason::Ecall { priv_level: 3 }
    );
    assert_eq!(cpu.cpu.gpr[1], 11);

    // Overwrite RAM in place without touching `set_ram` or `env1`'s gen/epoch,
    // then run the same CPU on env2 (populating `cpu.cpu.jmp_cache` with env2's
    // JIT address for `addi x1, x0, 42`).
    assert!(ram.write_bytes(0x100, &rv_addi(1, 0, 42).to_le_bytes()));
    cpu.cpu.gpr[1] = 0;
    cpu.cpu.gpr[5] = RAM_BASE + 0x100;
    cpu.cpu.pc = RAM_BASE;
    assert_eq!(
        cpu_exec_loop_env(&mut env2, &mut cpu),
        ExitReason::Ecall { priv_level: 3 }
    );
    assert_eq!(cpu.cpu.gpr[1], 42);

    // Return to env1 with the SAME RAM and SAME `env1` gen/epoch/flags:
    // `sync_inline_jmp_cache` must invalidate env2's inline entry so `jalr`
    // executes env1's cached TB (`11`), never jumping into env2's JIT buffer.
    cpu.cpu.gpr[1] = 0;
    cpu.cpu.gpr[5] = RAM_BASE + 0x100;
    cpu.cpu.pc = RAM_BASE;
    assert_eq!(
        cpu_exec_loop_env(&mut env1, &mut cpu),
        ExitReason::Ecall { priv_level: 3 }
    );
    assert_eq!(cpu.cpu.gpr[1], 11);
}

#[test]
fn two_cpus_alternating_on_one_env_across_reset_invalidate_inline_jmp_cache() {
    let rv_jalr_x5 = (5u32 << 15) | 0x67;
    let ram = Arc::new(RamBlock::new(RAM_SIZE));
    assert!(ram.write_bytes(0, &rv_jalr_x5.to_le_bytes()));
    assert!(ram.write_bytes(0x100, &rv_addi(1, 0, 17).to_le_bytes()));
    assert!(ram.write_bytes(0x104, &RV_ECALL.to_le_bytes()));

    let mut backend = new_host_backend();
    backend.set_fflags_offset(FFLAGS_OFFSET as usize);
    backend.mmio = Some(riscv_soft_mmu_config());
    backend.exit_flag_ptr_off = exit_flag_ptr_offset();
    let mut env = ExecEnv::with_code_buffer_size(backend, 4 * 1024 * 1024);

    let make_cpu = || {
        let mut rv = RiscvCpu::new();
        rv.pc = RAM_BASE;
        FullSystemCpu::new(
            rv,
            Arc::clone(&ram),
            RAM_BASE,
            Arc::new(AtomicU64::new(0)),
            Arc::new(WfiWaker::new()),
            None,
            Arc::new(AtomicBool::new(true)),
        )
    };
    let mut cpu_a = make_cpu();
    let mut cpu_b = make_cpu();

    // CPU A populates its inline jmp_cache with pre-reset JIT code (`17`).
    cpu_a.cpu.gpr[5] = RAM_BASE + 0x100;
    assert_eq!(
        cpu_exec_loop_env(&mut env, &mut cpu_a),
        ExitReason::Ecall { priv_level: 3 }
    );
    assert_eq!(cpu_a.cpu.gpr[1], 17);
    let slot = (((RAM_BASE + 0x100) >> 1)
        & machina_guest_riscv::riscv::cpu::JMP_CACHE_MASK)
        as usize;
    let cpu_a_old_ptr = cpu_a.cpu.jmp_cache[slot].host_ptr;
    assert_ne!(cpu_a_old_ptr, 0);

    // Reset code cache, install a padding block at RAM_BASE+0x200 that sets
    // x1=99 so post-reset JIT offsets differ from pre-reset offsets, and
    // overwrite RAM_BASE+0x100 -> `53`.
    env.shared.reset_code_cache();
    for i in 0..8u64 {
        assert!(
            ram.write_bytes(0x200 + i * 4, &rv_addi(1, 0, 99).to_le_bytes())
        );
    }
    assert!(ram.write_bytes(0x220, &RV_ECALL.to_le_bytes()));
    assert!(ram.write_bytes(0x100, &rv_addi(1, 0, 53).to_le_bytes()));

    // CPU B first executes the padding block at 0x200 (shifting code_buf past
    // the pre-reset offset), then runs RAM_BASE -> jalr -> 0x100 (`53`),
    // advancing `env.per_cpu`'s cached gen and epoch to the post-reset values.
    cpu_b.cpu.pc = RAM_BASE + 0x200;
    assert_eq!(
        cpu_exec_loop_env(&mut env, &mut cpu_b),
        ExitReason::Ecall { priv_level: 3 }
    );
    assert_eq!(cpu_b.cpu.gpr[1], 99);

    cpu_b.cpu.gpr[1] = 0;
    cpu_b.cpu.gpr[5] = RAM_BASE + 0x100;
    cpu_b.cpu.pc = RAM_BASE;
    assert_eq!(
        cpu_exec_loop_env(&mut env, &mut cpu_b),
        ExitReason::Ecall { priv_level: 3 }
    );
    assert_eq!(cpu_b.cpu.gpr[1], 53);
    let cpu_b_new_ptr = cpu_b.cpu.jmp_cache[slot].host_ptr;
    assert_ne!(cpu_b_new_ptr, 0);
    assert_ne!(
        cpu_a_old_ptr, cpu_b_new_ptr,
        "post-reset target TB must reside at a different JIT offset"
    );

    // CPU A returns to the same `ExecEnv`: even though `env.per_cpu` already
    // matches `env.shared`'s gen/epoch, CPU A's own inline cache key is stale
    // and must be invalidated so it executes `53` instead of jumping to the
    // reclaimed offset now occupied by the `99` padding block.
    cpu_a.cpu.gpr[1] = 0;
    cpu_a.cpu.gpr[5] = RAM_BASE + 0x100;
    cpu_a.cpu.pc = RAM_BASE;
    assert_eq!(
        cpu_exec_loop_env(&mut env, &mut cpu_a),
        ExitReason::Ecall { priv_level: 3 }
    );
    assert_eq!(cpu_a.cpu.gpr[1], 53);
    assert_eq!(cpu_a.cpu.jmp_cache[slot].host_ptr, cpu_b_new_ptr);
}

#[test]
fn concurrent_cpus_with_distinct_ram_blocks_on_one_engine_isolate_tbs() {
    let ram_a = Arc::new(RamBlock::new(RAM_SIZE));
    let ram_b = Arc::new(RamBlock::new(RAM_SIZE));
    assert!(ram_a.write_bytes(0, &rv_addi(1, 0, 11).to_le_bytes()));
    assert!(ram_a.write_bytes(4, &RV_ECALL.to_le_bytes()));
    assert!(ram_b.write_bytes(0, &rv_addi(1, 0, 22).to_le_bytes()));
    assert!(ram_b.write_bytes(4, &RV_ECALL.to_le_bytes()));

    let mut backend = new_host_backend();
    backend.set_fflags_offset(FFLAGS_OFFSET as usize);
    backend.mmio = Some(riscv_soft_mmu_config());
    backend.exit_flag_ptr_off = exit_flag_ptr_offset();
    let env = ExecEnv::with_code_buffer_size(backend, 4 * 1024 * 1024);
    let shared = Arc::clone(&env.shared);

    let barrier = Arc::new(std::sync::Barrier::new(2));
    let run_cpu = |shared: Arc<_>,
                   ram: Arc<RamBlock>,
                   barrier: Arc<std::sync::Barrier>| {
        std::thread::spawn(move || {
            let mut rv = RiscvCpu::new();
            rv.pc = RAM_BASE;
            let mut cpu = FullSystemCpu::new(
                rv,
                ram,
                RAM_BASE,
                Arc::new(AtomicU64::new(0)),
                Arc::new(WfiWaker::new()),
                None,
                Arc::new(AtomicBool::new(true)),
            );
            let mut per_cpu = PerCpuState::new();
            let mut results = Vec::with_capacity(32);
            for _ in 0..32 {
                barrier.wait();
                cpu.cpu.gpr[1] = 0;
                cpu.cpu.pc = RAM_BASE;
                let reason = cpu_exec_loop(&shared, &mut per_cpu, &mut cpu);
                results.push((reason, cpu.cpu.gpr[1]));
            }
            results
        })
    };

    let ta = run_cpu(Arc::clone(&shared), ram_a, Arc::clone(&barrier));
    let tb = run_cpu(Arc::clone(&shared), ram_b, barrier);
    let results_a = ta.join().unwrap();
    let results_b = tb.join().unwrap();
    for (reason, val) in results_a {
        assert_eq!(reason, ExitReason::Ecall { priv_level: 3 });
        assert_eq!(val, 11);
    }
    for (reason, val) in results_b {
        assert_eq!(reason, ExitReason::Ecall { priv_level: 3 });
        assert_eq!(val, 22);
    }
    assert_eq!(
        shared.tb_store.len(),
        2,
        "both RAM blocks must coexist as valid TBs without invalidating each other"
    );

    // Verify RAM X -> RAM Y -> edit X offline -> rebind RAM X via direct
    // `RiscvCpu::set_ram` (without `CodePageRegistry`): run a second engine
    // first so it consumes the one-shot `tb_flush_pending` flag, then return
    // to `shared` to prove `RamBlock::bump_version()` rejects stale X TBs.
    let ram_x = Arc::new(RamBlock::new(RAM_SIZE));
    let ram_y = Arc::new(RamBlock::new(RAM_SIZE));
    assert!(ram_x.write_bytes(0, &rv_addi(1, 0, 31).to_le_bytes()));
    assert!(ram_x.write_bytes(4, &RV_ECALL.to_le_bytes()));
    assert!(ram_y.write_bytes(0, &rv_addi(1, 0, 41).to_le_bytes()));
    assert!(ram_y.write_bytes(4, &RV_ECALL.to_le_bytes()));

    let mut other_backend = new_host_backend();
    other_backend.set_fflags_offset(FFLAGS_OFFSET as usize);
    other_backend.mmio = Some(riscv_soft_mmu_config());
    other_backend.exit_flag_ptr_off = exit_flag_ptr_offset();
    let mut other_env =
        ExecEnv::with_code_buffer_size(other_backend, 4 * 1024 * 1024);

    let mut rv = RiscvCpu::new();
    rv.pc = RAM_BASE;
    let mut cpu = FullSystemCpu::new(
        rv,
        Arc::clone(&ram_x),
        RAM_BASE,
        Arc::new(AtomicU64::new(0)),
        Arc::new(WfiWaker::new()),
        None,
        Arc::new(AtomicBool::new(true)),
    );
    let mut per_cpu = PerCpuState::new();
    assert_eq!(
        cpu_exec_loop(&shared, &mut per_cpu, &mut cpu),
        ExitReason::Ecall { priv_level: 3 }
    );
    assert_eq!(cpu.cpu.gpr[1], 31);

    cpu.cpu.set_ram(Arc::clone(&ram_y), RAM_BASE);
    cpu.cpu.gpr[1] = 0;
    cpu.cpu.pc = RAM_BASE;
    assert_eq!(
        cpu_exec_loop_env(&mut other_env, &mut cpu),
        ExitReason::Ecall { priv_level: 3 }
    );
    assert_eq!(cpu.cpu.gpr[1], 41);

    // Edit `ram_x` while detached, rebind `ram_x` directly on `RiscvCpu`,
    // consume `tb_flush_pending` on `other_env`, then return to `shared`
    // where `ram_x`'s old TB (`31`) still sits at the same `global_gen`.
    assert!(ram_x.write_bytes(0, &rv_addi(1, 0, 95).to_le_bytes()));
    cpu.cpu.set_ram(Arc::clone(&ram_x), RAM_BASE);
    cpu.cpu.gpr[1] = 0;
    cpu.cpu.pc = RAM_BASE;
    assert_eq!(
        cpu_exec_loop_env(&mut other_env, &mut cpu),
        ExitReason::Ecall { priv_level: 3 }
    );
    assert_eq!(cpu.cpu.gpr[1], 95);

    cpu.cpu.gpr[1] = 0;
    cpu.cpu.pc = RAM_BASE;
    assert_eq!(
        cpu_exec_loop(&shared, &mut per_cpu, &mut cpu),
        ExitReason::Ecall { priv_level: 3 }
    );
    assert_eq!(cpu.cpu.gpr[1], 95);
}

#[test]
fn per_cpu_state_reused_across_two_engines_invalidates_jump_cache() {
    let (env1, mut cpu1, ram1, _s1, _st1) =
        make_rv_machine(PlatformConsistency::new());
    let (env2, mut cpu2, ram2, _s2, _st2) =
        make_rv_machine(PlatformConsistency::new());

    assert!(ram1.write_bytes(0, &rv_addi(1, 0, 7).to_le_bytes()));
    assert!(ram1.write_bytes(4, &RV_ECALL.to_le_bytes()));
    assert!(ram2.write_bytes(0, &rv_addi(1, 0, 19).to_le_bytes()));
    assert!(ram2.write_bytes(4, &RV_ECALL.to_le_bytes()));

    let mut per_cpu = PerCpuState::new();
    assert_eq!(
        cpu_exec_loop(&env1.shared, &mut per_cpu, &mut cpu1),
        ExitReason::Ecall { priv_level: 3 }
    );
    assert_eq!(cpu1.cpu.gpr[1], 7);

    // Reusing the exact same `PerCpuState` on a brand-new `SharedState` whose
    // `global_gen` also starts at 0 must NOT look up TB index 0 out of bounds.
    assert_eq!(
        cpu_exec_loop(&env2.shared, &mut per_cpu, &mut cpu2),
        ExitReason::Ecall { priv_level: 3 }
    );
    assert_eq!(cpu2.cpu.gpr[1], 19);
}

#[test]
fn full_system_set_ram_updates_fetch_and_clears_shared_reservation() {
    let consistency = PlatformConsistency::new();
    let (mut env, mut cpu, ram1, _space, _stop) =
        make_rv_machine(consistency.clone());
    assert!(ram1.write_bytes(0, &rv_addi(1, 0, 5).to_le_bytes()));
    assert!(ram1.write_bytes(4, &RV_ECALL.to_le_bytes()));

    assert_eq!(
        cpu_exec_loop_env(&mut env, &mut cpu),
        ExitReason::Ecall { priv_level: 3 }
    );
    assert_eq!(cpu.cpu.gpr[1], 5);

    // Swap RAM to a brand-new block containing `addi x1, x0, 99` and verify
    // both instruction fetch and shared reservation state update cleanly.
    let ram2 = Arc::new(RamBlock::new(RAM_SIZE));
    assert!(ram2.write_bytes(0, &rv_addi(1, 0, 99).to_le_bytes()));
    assert!(ram2.write_bytes(4, &RV_ECALL.to_le_bytes()));

    consistency.atomic_lock.reserve(999, RAM_BASE + 0x100);
    cpu.set_ram(ram2, RAM_BASE);
    // Do NOT manually reset the code cache: `set_ram` must invalidate existing
    // TBs overlapping the replaced RAM range automatically.
    cpu.cpu.gpr[1] = 0;
    cpu.cpu.pc = RAM_BASE;
    assert_eq!(
        cpu_exec_loop_env(&mut env, &mut cpu),
        ExitReason::Ecall { priv_level: 3 }
    );
    assert_eq!(cpu.cpu.gpr[1], 99);

    // Also verify `set_ram` invalidates cached TBs even when no
    // `CodePageRegistry` is bound to `FullSystemCpu`.
    let ram3 = Arc::new(RamBlock::new(RAM_SIZE));
    assert!(ram3.write_bytes(0, &rv_addi(1, 0, 13).to_le_bytes()));
    assert!(ram3.write_bytes(4, &RV_ECALL.to_le_bytes()));
    let ram4 = Arc::new(RamBlock::new(RAM_SIZE));
    assert!(ram4.write_bytes(0, &rv_addi(1, 0, 77).to_le_bytes()));
    assert!(ram4.write_bytes(4, &RV_ECALL.to_le_bytes()));

    let mut plain_rv = RiscvCpu::new();
    plain_rv.pc = RAM_BASE;
    let mut plain_cpu = FullSystemCpu::new(
        plain_rv,
        Arc::clone(&ram3),
        RAM_BASE,
        Arc::new(AtomicU64::new(0)),
        Arc::new(WfiWaker::new()),
        None,
        Arc::new(AtomicBool::new(true)),
    );
    let mut plain_backend = new_host_backend();
    plain_backend.set_fflags_offset(FFLAGS_OFFSET as usize);
    plain_backend.mmio = Some(riscv_soft_mmu_config());
    plain_backend.exit_flag_ptr_off = exit_flag_ptr_offset();
    let mut plain_env =
        ExecEnv::with_code_buffer_size(plain_backend, 4 * 1024 * 1024);
    assert_eq!(
        cpu_exec_loop_env(&mut plain_env, &mut plain_cpu),
        ExitReason::Ecall { priv_level: 3 }
    );
    assert_eq!(plain_cpu.cpu.gpr[1], 13);

    plain_cpu.set_ram(ram4, RAM_BASE);
    plain_cpu.cpu.gpr[1] = 0;
    plain_cpu.cpu.pc = RAM_BASE;
    assert_eq!(
        cpu_exec_loop_env(&mut plain_env, &mut plain_cpu),
        ExitReason::Ecall { priv_level: 3 }
    );
    assert_eq!(plain_cpu.cpu.gpr[1], 77);

    // Direct `RiscvCpu::set_ram` followed by running on a second engine B and
    // returning to A (no `CodePageRegistry` bound) must still invalidate A's
    // stale TBs via `ram_identity`.
    let ram5 = Arc::new(RamBlock::new(RAM_SIZE));
    assert!(ram5.write_bytes(0, &rv_addi(1, 0, 88).to_le_bytes()));
    assert!(ram5.write_bytes(4, &RV_ECALL.to_le_bytes()));
    plain_cpu.cpu.set_ram(ram5, RAM_BASE);

    let mut other_backend = new_host_backend();
    other_backend.set_fflags_offset(FFLAGS_OFFSET as usize);
    other_backend.mmio = Some(riscv_soft_mmu_config());
    other_backend.exit_flag_ptr_off = exit_flag_ptr_offset();
    let mut other_env =
        ExecEnv::with_code_buffer_size(other_backend, 4 * 1024 * 1024);
    plain_cpu.cpu.gpr[1] = 0;
    plain_cpu.cpu.pc = RAM_BASE;
    assert_eq!(
        cpu_exec_loop_env(&mut other_env, &mut plain_cpu),
        ExitReason::Ecall { priv_level: 3 }
    );
    assert_eq!(plain_cpu.cpu.gpr[1], 88);

    plain_cpu.cpu.gpr[1] = 0;
    plain_cpu.cpu.pc = RAM_BASE;
    assert_eq!(
        cpu_exec_loop_env(&mut plain_env, &mut plain_cpu),
        ExitReason::Ecall { priv_level: 3 }
    );
    assert_eq!(plain_cpu.cpu.gpr[1], 88);
}

#[test]
fn loongarch_ll_sc_fails_after_gdb_write_and_restore_same_value() {
    const OP_LL_W: u32 = 0b00100000;
    const OP_SC_W: u32 = 0b00100001;

    let consistency = PlatformConsistency::new();
    let ram = Arc::new(RamBlock::new(0x4000));
    let target_pa = 0x100u64;
    let orig_val = 0x1122_3344u32;
    assert!(ram.write_bytes(target_pa, &orig_val.to_le_bytes()));

    let ll_w = (OP_LL_W << 24) | (2 << 5) | 5;
    let sc_w = (OP_SC_W << 24) | (2 << 5) | 5;
    assert!(ram.write_bytes(0, &ll_w.to_le_bytes()));
    assert!(ram.write_bytes(4, &sc_w.to_le_bytes()));

    let mut la = LoongArchCpu::new();
    la.set_pc(0);
    la.write_gpr(2, target_pa);
    let mut sys = LoongArchFullSystemCpu::new(
        la,
        Arc::clone(&ram),
        0,
        None,
        Arc::new(AtomicBool::new(true)),
    );
    sys.set_atomic_lock(Arc::clone(&consistency.atomic_lock));

    let gdb = GdbState::new();
    gdb.set_mem_access_with_consistency(
        Some((Arc::clone(&ram), 0)),
        None,
        Some(consistency.clone()),
    );

    let mut backend = new_host_backend();
    backend.set_guest_base_offset(GUEST_BASE_CPU_OFFSET);
    backend.mmio = Some(loongarch_soft_mmu_config());
    backend.exit_flag_ptr_off =
        i32::try_from(EXIT_FLAG_PTR_CPU_OFFSET).unwrap();
    let mut env = ExecEnv::new_with_consistency(backend, consistency);

    // Step LL.W.
    assert!(exec_single_insn(&env.shared, &mut env.per_cpu, &mut sys).is_some());
    // External GDB write modifies then restores the exact same value (ABA).
    assert!(gdb.write_memory(target_pa, &0xDEAD_BEEFu32.to_le_bytes()));
    assert!(gdb.write_memory(target_pa, &orig_val.to_le_bytes()));
    // Step SC.W: shared reservation was invalidated, so SC.W must fail (r5 == 0).
    assert!(exec_single_insn(&env.shared, &mut env.per_cpu, &mut sys).is_some());
    assert_eq!(
        sys.cpu.read_gpr(5),
        0,
        "LoongArch SC.W must fail after external write/restore invalidated reservation"
    );
}
