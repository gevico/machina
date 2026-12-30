//! Cross-engine consistency tests for shared `AtomicTbLock` and
//! `CodePageRegistry`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Barrier};
use std::thread;

use machina_accel::exec::exec_loop::{cpu_exec_loop, ExitReason};
use machina_accel::exec::{
    AtomicTbLock, ChainOutcome, ExecEnv, PerCpuState, PlatformConsistency,
    CODE_REFCOUNT_PAGES,
};
use machina_accel::softmmu::SoftMmuConfig;
use machina_accel::{new_host_backend, GuestCpu};
use machina_core::address::GPA;
use machina_core::wfi::WfiWaker;
use machina_guest_loongarch::loongarch::cpu::{
    LoongArchCpu, GUEST_BASE_CPU_OFFSET, NEG_ALIGN_CPU_OFFSET,
};
use machina_guest_loongarch::loongarch::csr::{CRMD_DA, CSR_CRMD};
use machina_guest_riscv::riscv::cpu::RiscvCpu;
use machina_memory::address_space::AddressSpace;
use machina_memory::ram::RamBlock;
use machina_memory::region::MemoryRegion;
use machina_system::cpus::{
    fault_cause_offset, fault_pc_offset, machina_mem_read, machina_mem_write,
    neg_align_offset, new_shared_mip, tlb_offsets, tlb_ptr_offset,
    FullSystemCpu, TLB_SIZE,
};
use machina_system::loongarch_cpu::{
    loongarch_soft_mmu_config, LoongArchFullSystemCpu,
};

const RAM_SIZE: u64 = 64 * 1024;
const RV_OP_IMM: u32 = 0b001_0011;
const RV_OP_STORE: u32 = 0b010_0011;
const RV_OP_BRANCH: u32 = 0b110_0011;
const RV_OP_AMO: u32 = 0b010_1111;

const LA_OP_ADDI_D: u32 = 0b00_0000_1011;
const LA_OP_ST_W: u32 = 0b00_1010_0110;
const LA_OP_AMADD_D: u32 = 0b0_0111_0000_1100_0011;
const LA_OP_BNE: u32 = 0b01_0111;
const LA_OP_IDLE: u32 = 0b0_0000_1100_1001_0001;

fn rv_addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    let imm = (imm as u32) & 0xFFF;
    (imm << 20) | (rs1 << 15) | (rd << 7) | RV_OP_IMM
}

fn rv_sw(rs2: u32, rs1: u32, imm: i32) -> u32 {
    let imm = (imm as u32) & 0xFFF;
    let hi = (imm >> 5) & 0x7F;
    let lo = imm & 0x1F;
    (hi << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (0b010 << 12)
        | (lo << 7)
        | RV_OP_STORE
}

fn rv_bne(rs1: u32, rs2: u32, imm: i32) -> u32 {
    let i = imm as u32;
    let b12 = (i >> 12) & 1;
    let b11 = (i >> 11) & 1;
    let b10_5 = (i >> 5) & 0x3F;
    let b4_1 = (i >> 1) & 0xF;
    (b12 << 31)
        | (b10_5 << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (0b001 << 12)
        | (b4_1 << 8)
        | (b11 << 7)
        | RV_OP_BRANCH
}

fn rv_amoadd_d(rd: u32, rs2: u32, rs1: u32) -> u32 {
    (rs2 << 20) | (rs1 << 15) | (0b011 << 12) | (rd << 7) | RV_OP_AMO
}

fn rv_ecall() -> u32 {
    0x0000_0073
}

fn la_r3(op: u32, rk: u32, rj: u32, rd: u32) -> u32 {
    (op << 15) | (rk << 10) | (rj << 5) | rd
}

fn la_r2_si12(op: u32, si12: i16, rj: u32, rd: u32) -> u32 {
    (op << 22) | ((si12 as u16 as u32 & 0x0FFF) << 10) | (rj << 5) | rd
}

fn la_bne(rj: u32, rd: u32, offs16: i32) -> u32 {
    let imm = (offs16 as u32) & 0xFFFF;
    (LA_OP_BNE << 26) | (imm << 10) | (rj << 5) | rd
}

fn la_idle() -> u32 {
    LA_OP_IDLE << 15
}

fn make_riscv_env(
    consistency: PlatformConsistency,
) -> ExecEnv<machina_accel::HostBackend> {
    let mut backend = new_host_backend();
    backend.mmio = Some(SoftMmuConfig {
        tlb_ptr_offset: tlb_ptr_offset(),
        entry_size: tlb_offsets::ENTRY_SIZE,
        addr_read_off: tlb_offsets::ADDR_READ,
        addr_write_off: tlb_offsets::ADDR_WRITE,
        addend_off: tlb_offsets::ADDEND,
        index_mask: (TLB_SIZE - 1) as u64,
        load_helper: machina_mem_read as *const () as u64,
        store_helper: machina_mem_write as *const () as u64,
        fault_cause_offset: fault_cause_offset(),
        fault_pc_offset: fault_pc_offset(),
        dirty_offset: tlb_offsets::DIRTY,
        tb_ret_addr: 0,
        fast_tag_mode: true,
    });
    backend.neg_align_off = neg_align_offset();
    ExecEnv::with_consistency(backend, 1024 * 1024, consistency)
}

fn make_loongarch_env(
    consistency: PlatformConsistency,
) -> ExecEnv<machina_accel::HostBackend> {
    let mut backend = new_host_backend();
    backend.set_guest_base_offset(GUEST_BASE_CPU_OFFSET);
    backend.mmio = Some(loongarch_soft_mmu_config());
    backend.neg_align_off = i32::try_from(NEG_ALIGN_CPU_OFFSET).unwrap();
    ExecEnv::with_consistency(backend, 1024 * 1024, consistency)
}

fn make_shared_ram(size: u64) -> (AddressSpace, Arc<RamBlock>) {
    let mut root = MemoryRegion::container("system", u64::MAX);
    let (region, ram) = MemoryRegion::ram("ram", size);
    root.add_subregion(region, GPA::new(0));
    (AddressSpace::new(root), ram)
}

fn write_insns(ram: &RamBlock, offset: u64, insns: &[u32]) {
    let bytes: Vec<u8> = insns.iter().flat_map(|w| w.to_le_bytes()).collect();
    assert!(offset + bytes.len() as u64 <= ram.size());
    // SAFETY: `offset + bytes.len()` is bounds-checked against `ram.size()`.
    unsafe {
        std::ptr::copy_nonoverlapping(
            bytes.as_ptr(),
            ram.as_ptr().add(offset as usize),
            bytes.len(),
        );
    }
}

fn read_ram_u64(ram: &RamBlock, offset: u64) -> u64 {
    assert!(offset + 8 <= ram.size());
    // SAFETY: `offset + 8` is bounds-checked against `ram.size()`.
    unsafe {
        (ram.as_ptr().add(offset as usize) as *const u64).read_unaligned()
    }
}

fn write_ram_u64(ram: &RamBlock, offset: u64, val: u64) {
    assert!(offset + 8 <= ram.size());
    // SAFETY: `offset + 8` is bounds-checked against `ram.size()`.
    unsafe {
        (ram.as_ptr().add(offset as usize) as *mut u64).write_unaligned(val);
    }
}

#[test]
fn test_shared_atomic_lock_ownership_and_reentry_guard() {
    let lock = Arc::new(AtomicTbLock::new());
    assert!(!lock.is_held_by_current_thread());

    let guard = lock.lock();
    assert!(lock.is_held_by_current_thread());
    assert!(lock.try_lock().is_err());
    assert!(lock.lock_if_not_held().is_none());

    let lock_other = Arc::clone(&lock);
    let other_saw_contended = thread::spawn(move || {
        assert!(!lock_other.is_held_by_current_thread());
        lock_other.try_lock().is_err()
    })
    .join()
    .unwrap();
    assert!(other_saw_contended);

    drop(guard);
    assert!(!lock.is_held_by_current_thread());
    let opt_guard = lock
        .lock_if_not_held()
        .expect("unlocked AtomicTbLock should be acquired by lock_if_not_held");
    assert!(lock.is_held_by_current_thread());
    drop(opt_guard);
    assert!(lock.try_lock().is_ok());
}

#[test]
fn test_atomic_tb_skips_chaining() {
    let env = ExecEnv::with_code_buffer_size(new_host_backend(), 64 * 1024);
    let shared = &env.shared;

    let (tb_normal_a, tb_normal_b, tb_atomic) = unsafe {
        let a = shared.tb_store.alloc(0x1000, 0, 0).unwrap();
        let b = shared.tb_store.alloc(0x1010, 0, 0).unwrap();
        let c = shared.tb_store.alloc(0x1020, 0, 0).unwrap();

        let code_start = shared.code_gen_start;
        let gen = shared.tb_store.global_gen();
        for (idx, off, atomic) in [
            (a, code_start, false),
            (b, code_start + 32, false),
            (c, code_start + 64, true),
        ] {
            let tb = shared.tb_store.get_mut(idx);
            tb.host_offset = off;
            tb.contains_atomic = atomic;
            tb.gen.store(gen, Ordering::Release);
            tb.set_jmp_insn_offset(0, (off + 8) as u32);
            tb.set_jmp_reset_offset(0, (off + 16) as u32);
        }
        (a, b, c)
    };

    assert_eq!(
        shared.tb_store.chain(
            tb_normal_a,
            0,
            tb_atomic,
            shared.code_buf(),
            &shared.backend,
        ),
        ChainOutcome::Skipped
    );
    assert_eq!(
        shared.tb_store.chain(
            tb_atomic,
            0,
            tb_normal_b,
            shared.code_buf(),
            &shared.backend,
        ),
        ChainOutcome::Skipped
    );
    assert_eq!(
        shared.tb_store.chain(
            tb_normal_a,
            0,
            tb_normal_b,
            shared.code_buf(),
            &shared.backend,
        ),
        ChainOutcome::Patched
    );
}

#[test]
fn test_code_page_registry_tracks_multiple_tb_stores_and_drop_cleanup() {
    let consistency = PlatformConsistency::new();
    let registry = Arc::clone(&consistency.code_pages);
    let env_a = ExecEnv::with_consistency(
        new_host_backend(),
        64 * 1024,
        consistency.clone(),
    );
    let env_b =
        ExecEnv::with_consistency(new_host_backend(), 64 * 1024, consistency);

    assert_eq!(registry.registered_count(), 2);

    let low_page = 0x10u64;
    let high_page = CODE_REFCOUNT_PAGES as u64 + 7;

    unsafe {
        let tb_a = env_a.shared.tb_store.alloc(low_page << 12, 0, 0).unwrap();
        env_a.shared.tb_store.get_mut(tb_a).phys_pc = low_page << 12;
        env_a
            .shared
            .tb_store
            .get_mut(tb_a)
            .gen
            .store(env_a.shared.tb_store.global_gen(), Ordering::Release);
        env_a.shared.tb_store.mark_code_page(low_page, tb_a);

        let tb_b = env_b.shared.tb_store.alloc(low_page << 12, 0, 0).unwrap();
        env_b.shared.tb_store.get_mut(tb_b).phys_pc = low_page << 12;
        env_b
            .shared
            .tb_store
            .get_mut(tb_b)
            .gen
            .store(env_b.shared.tb_store.global_gen(), Ordering::Release);
        env_b.shared.tb_store.mark_code_page(low_page, tb_b);

        let tb_hi = env_b.shared.tb_store.alloc(high_page << 12, 0, 0).unwrap();
        env_b.shared.tb_store.get_mut(tb_hi).phys_pc = high_page << 12;
        env_b
            .shared
            .tb_store
            .get_mut(tb_hi)
            .gen
            .store(env_b.shared.tb_store.global_gen(), Ordering::Release);
        env_b.shared.tb_store.mark_code_page(high_page, tb_hi);
    }

    assert!(registry.is_code_page(low_page));
    assert!(registry.is_code_page(high_page));
    let count_before = unsafe {
        (*registry.bitmap_ptr().add(low_page as usize)).load(Ordering::Acquire)
    };
    assert_eq!(count_before, 2);

    // Invalidating engine A must not clear engine B's page mark.
    env_a
        .shared
        .tb_store
        .invalidate_all(env_a.shared.code_buf(), &env_a.shared.backend);
    assert!(!env_a.shared.tb_store.is_code_page(low_page));
    assert!(env_b.shared.tb_store.is_code_page(low_page));
    assert!(registry.is_code_page(low_page));
    let count_after_a = unsafe {
        (*registry.bitmap_ptr().add(low_page as usize)).load(Ordering::Acquire)
    };
    assert_eq!(count_after_a, 1);

    // Dropping engine B unmarks all of its active pages and removes
    // its dead weak reference from the registry.
    drop(env_b);
    assert!(!registry.is_code_page(low_page));
    assert!(!registry.is_code_page(high_page));
    assert_eq!(registry.registered_count(), 1);
    drop(env_a);
    assert_eq!(registry.registered_count(), 0);
}

#[test]
fn test_shared_atomic_lock_cross_engine_amo_serialization() {
    const ITERS: u64 = 2000;
    const CODE_OFF: u64 = 0x1000;
    const COUNTER_OFF: u64 = 0x4000;

    let (as_, ram) = make_shared_ram(RAM_SIZE);
    let as_ptr = &as_ as *const AddressSpace as usize;
    let ram_ptr = ram.as_ptr() as usize;
    write_ram_u64(&ram, COUNTER_OFF, 0);

    // Loop:
    //   amoadd.d x0, x1, (x2)
    //   addi x3, x3, -1
    //   bne x3, x0, -8
    //   ecall
    let insns = [
        rv_amoadd_d(0, 1, 2),
        rv_addi(3, 3, -1),
        rv_bne(3, 0, -8),
        rv_ecall(),
    ];
    write_insns(&ram, CODE_OFF, &insns);

    let consistency = PlatformConsistency::new();
    let env_a = make_riscv_env(consistency.clone());
    let env_b = make_riscv_env(consistency.clone());
    assert!(Arc::ptr_eq(
        &env_a.shared.atomic_lock,
        &env_b.shared.atomic_lock
    ));

    let barrier = Arc::new(Barrier::new(2));
    let shared_a = Arc::clone(&env_a.shared);
    let shared_b = Arc::clone(&env_b.shared);

    let spawn_worker = |shared: Arc<machina_accel::exec::SharedState<_>>,
                        barrier: Arc<Barrier>| {
        thread::spawn(move || {
            let mut rv = RiscvCpu::new();
            rv.pc = CODE_OFF;
            rv.gpr[1] = 1;
            rv.gpr[2] = COUNTER_OFF;
            rv.gpr[3] = ITERS;
            let stop = Arc::new(AtomicBool::new(true));
            let mut cpu = unsafe {
                FullSystemCpu::new(
                    rv,
                    ram_ptr as *const u8,
                    0,
                    RAM_SIZE,
                    new_shared_mip(),
                    Arc::new(WfiWaker::new()),
                    as_ptr as *const AddressSpace,
                    stop,
                )
            };
            cpu.set_code_pages(
                shared.code_pages_ptr(),
                shared.code_pages_len(),
            );
            cpu.set_atomic_lock(Arc::clone(&shared.atomic_lock));

            let mut per_cpu = PerCpuState::new();
            barrier.wait();
            let reason =
                unsafe { cpu_exec_loop(&shared, &mut per_cpu, &mut cpu) };
            assert_eq!(reason, ExitReason::Ecall { priv_level: 3 });
        })
    };

    let h1 = spawn_worker(shared_a, Arc::clone(&barrier));
    let h2 = spawn_worker(shared_b, barrier);
    h1.join().unwrap();
    h2.join().unwrap();

    assert_eq!(read_ram_u64(&ram, COUNTER_OFF), 2 * ITERS);
    assert!(consistency.atomic_lock.try_lock().is_ok());
}

#[test]
fn test_shared_atomic_lock_heterogeneous_riscv_and_loongarch() {
    const ITERS: u64 = 2000;
    const RV_CODE_OFF: u64 = 0x1000;
    const LA_CODE_OFF: u64 = 0x2000;
    const COUNTER_OFF: u64 = 0x4000;

    let (as_, ram) = make_shared_ram(RAM_SIZE);
    let as_ptr = &as_ as *const AddressSpace as usize;
    let ram_ptr = ram.as_ptr() as usize;
    write_ram_u64(&ram, COUNTER_OFF, 0);

    // RISC-V loop: amoadd.d x0, x1, (x2); addi x3, x3, -1;
    // bne x3, x0, -8; ecall
    write_insns(
        &ram,
        RV_CODE_OFF,
        &[
            rv_amoadd_d(0, 1, 2),
            rv_addi(3, 3, -1),
            rv_bne(3, 0, -8),
            rv_ecall(),
        ],
    );

    // LoongArch loop:
    //   amadd.d r0, r5, r4      (r4 = &counter, r5 = 1)
    //   addi.d  r6, r6, -1
    //   bne     r6, r0, -2      (branch back 2 instructions = -8 bytes)
    //   idle    0
    write_insns(
        &ram,
        LA_CODE_OFF,
        &[
            la_r3(LA_OP_AMADD_D, 5, 4, 0),
            la_r2_si12(LA_OP_ADDI_D, -1, 6, 6),
            la_bne(6, 0, -2),
            la_idle(),
        ],
    );

    let consistency = PlatformConsistency::new();
    let rv_env = make_riscv_env(consistency.clone());
    let la_env = make_loongarch_env(consistency.clone());
    assert!(Arc::ptr_eq(
        &rv_env.shared.atomic_lock,
        &la_env.shared.atomic_lock
    ));

    let barrier = Arc::new(Barrier::new(2));
    let rv_shared = Arc::clone(&rv_env.shared);
    let la_shared = Arc::clone(&la_env.shared);

    let rv_barrier = Arc::clone(&barrier);
    let h_rv = thread::spawn(move || {
        let mut rv = RiscvCpu::new();
        rv.pc = RV_CODE_OFF;
        rv.gpr[1] = 1;
        rv.gpr[2] = COUNTER_OFF;
        rv.gpr[3] = ITERS;
        let stop = Arc::new(AtomicBool::new(true));
        let mut cpu = unsafe {
            FullSystemCpu::new(
                rv,
                ram_ptr as *const u8,
                0,
                RAM_SIZE,
                new_shared_mip(),
                Arc::new(WfiWaker::new()),
                as_ptr as *const AddressSpace,
                stop,
            )
        };
        cpu.set_code_pages(
            rv_shared.code_pages_ptr(),
            rv_shared.code_pages_len(),
        );
        cpu.set_atomic_lock(Arc::clone(&rv_shared.atomic_lock));

        let mut per_cpu = PerCpuState::new();
        rv_barrier.wait();
        let reason =
            unsafe { cpu_exec_loop(&rv_shared, &mut per_cpu, &mut cpu) };
        assert_eq!(reason, ExitReason::Ecall { priv_level: 3 });
    });

    let h_la = thread::spawn(move || {
        let mut la = LoongArchCpu::new();
        la.csr_write(CSR_CRMD, CRMD_DA);
        la.set_pc(LA_CODE_OFF);
        la.write_gpr(4, COUNTER_OFF);
        la.write_gpr(5, 1);
        la.write_gpr(6, ITERS);
        let stop = Arc::new(AtomicBool::new(true));
        let mut cpu = unsafe {
            LoongArchFullSystemCpu::new(
                la,
                ram_ptr as *const u8,
                0,
                RAM_SIZE,
                as_ptr as u64,
                stop,
            )
        };
        cpu.set_code_pages(
            la_shared.code_pages_ptr(),
            la_shared.code_pages_len(),
        );

        let mut per_cpu = PerCpuState::new();
        barrier.wait();
        let reason =
            unsafe { cpu_exec_loop(&la_shared, &mut per_cpu, &mut cpu) };
        assert_eq!(reason, ExitReason::Halted);
    });

    h_rv.join().unwrap();
    h_la.join().unwrap();

    assert_eq!(read_ram_u64(&ram, COUNTER_OFF), 2 * ITERS);
    assert!(consistency.atomic_lock.try_lock().is_ok());
}

#[test]
fn test_code_page_registry_cross_engine_invalidation_two_exec_envs() {
    const TARGET_PC: u64 = 0x1000;
    const TARGET_PAGE: u64 = TARGET_PC >> 12;
    const WRITER_PC: u64 = 0x3000;

    let (as_, ram) = make_shared_ram(RAM_SIZE);
    let as_ptr = &as_ as *const AddressSpace;

    // Engine A executes: addi a0, x0, 42; ecall
    write_insns(&ram, TARGET_PC, &[rv_addi(10, 0, 42), rv_ecall()]);
    // Engine B executes: sw a1, 0(a2); ecall
    write_insns(&ram, WRITER_PC, &[rv_sw(11, 12, 0), rv_ecall()]);

    let consistency = PlatformConsistency::new();
    let mut env_a = make_riscv_env(consistency.clone());
    let mut env_b = make_riscv_env(consistency.clone());
    assert!(Arc::ptr_eq(
        &env_a.shared.code_pages,
        &env_b.shared.code_pages
    ));

    let mut rv_a = RiscvCpu::new();
    rv_a.pc = TARGET_PC;
    let mut cpu_a = unsafe {
        FullSystemCpu::new(
            rv_a,
            ram.as_ptr(),
            0,
            RAM_SIZE,
            new_shared_mip(),
            Arc::new(WfiWaker::new()),
            as_ptr,
            Arc::new(AtomicBool::new(true)),
        )
    };
    cpu_a.set_code_pages(
        env_a.shared.code_pages_ptr(),
        env_a.shared.code_pages_len(),
    );
    cpu_a.set_atomic_lock(Arc::clone(&env_a.shared.atomic_lock));

    let flags_a = cpu_a.get_flags();
    let r1 =
        unsafe { cpu_exec_loop(&env_a.shared, &mut env_a.per_cpu, &mut cpu_a) };
    assert_eq!(r1, ExitReason::Ecall { priv_level: 3 });
    assert_eq!(cpu_a.cpu.gpr[10], 42);
    assert!(env_a.shared.tb_store.lookup(TARGET_PC, flags_a).is_some());
    assert!(consistency.code_pages.is_code_page(TARGET_PAGE));
    assert!(!env_b.shared.tb_store.is_code_page(TARGET_PAGE));

    // Engine B patches TARGET_PC with `addi a0, x0, 99` via a guest store.
    let patched_insn = rv_addi(10, 0, 99);
    let mut rv_b = RiscvCpu::new();
    rv_b.pc = WRITER_PC;
    rv_b.gpr[11] = u64::from(patched_insn);
    rv_b.gpr[12] = TARGET_PC;
    let mut cpu_b = unsafe {
        FullSystemCpu::new(
            rv_b,
            ram.as_ptr(),
            0,
            RAM_SIZE,
            new_shared_mip(),
            Arc::new(WfiWaker::new()),
            as_ptr,
            Arc::new(AtomicBool::new(true)),
        )
    };
    cpu_b.set_code_pages(
        env_b.shared.code_pages_ptr(),
        env_b.shared.code_pages_len(),
    );
    cpu_b.set_atomic_lock(Arc::clone(&env_b.shared.atomic_lock));

    let r_write =
        unsafe { cpu_exec_loop(&env_b.shared, &mut env_b.per_cpu, &mut cpu_b) };
    assert_eq!(r_write, ExitReason::Ecall { priv_level: 3 });

    // Engine A's cached TB on TARGET_PAGE must now be invalidated.
    assert!(env_a.shared.tb_store.lookup(TARGET_PC, flags_a).is_none());
    assert!(!env_a.shared.tb_store.is_code_page(TARGET_PAGE));
    assert!(!consistency.code_pages.is_code_page(TARGET_PAGE));

    // Re-executing engine A with its warm JumpCache must see the new code.
    cpu_a.cpu.pc = TARGET_PC;
    cpu_a.cpu.gpr[10] = 0;
    let r2 =
        unsafe { cpu_exec_loop(&env_a.shared, &mut env_a.per_cpu, &mut cpu_a) };
    assert_eq!(r2, ExitReason::Ecall { priv_level: 3 });
    assert_eq!(cpu_a.cpu.gpr[10], 99);
}

#[test]
fn test_code_page_registry_loongarch_write_invalidates_riscv_engine() {
    const TARGET_PC: u64 = 0x1000;
    const TARGET_PAGE: u64 = TARGET_PC >> 12;
    const LA_WRITER_PC: u64 = 0x3000;

    let (as_, ram) = make_shared_ram(RAM_SIZE);
    let as_ptr = &as_ as *const AddressSpace;

    // RISC-V engine executes: addi a0, x0, 11; ecall
    write_insns(&ram, TARGET_PC, &[rv_addi(10, 0, 11), rv_ecall()]);
    // LoongArch engine executes: st.w r5, r4, 0; idle 0
    write_insns(
        &ram,
        LA_WRITER_PC,
        &[la_r2_si12(LA_OP_ST_W, 0, 4, 5), la_idle()],
    );

    let consistency = PlatformConsistency::new();
    let mut rv_env = make_riscv_env(consistency.clone());
    let mut la_env = make_loongarch_env(consistency.clone());

    let mut rv = RiscvCpu::new();
    rv.pc = TARGET_PC;
    let mut rv_cpu = unsafe {
        FullSystemCpu::new(
            rv,
            ram.as_ptr(),
            0,
            RAM_SIZE,
            new_shared_mip(),
            Arc::new(WfiWaker::new()),
            as_ptr,
            Arc::new(AtomicBool::new(true)),
        )
    };
    rv_cpu.set_code_pages(
        rv_env.shared.code_pages_ptr(),
        rv_env.shared.code_pages_len(),
    );
    rv_cpu.set_atomic_lock(Arc::clone(&rv_env.shared.atomic_lock));

    let flags = rv_cpu.get_flags();
    let r1 = unsafe {
        cpu_exec_loop(&rv_env.shared, &mut rv_env.per_cpu, &mut rv_cpu)
    };
    assert_eq!(r1, ExitReason::Ecall { priv_level: 3 });
    assert_eq!(rv_cpu.cpu.gpr[10], 11);
    assert!(rv_env.shared.tb_store.lookup(TARGET_PC, flags).is_some());
    assert!(consistency.code_pages.is_code_page(TARGET_PAGE));

    // LoongArch patches TARGET_PC with RISC-V `addi a0, x0, 77`.
    let mut la = LoongArchCpu::new();
    la.csr_write(CSR_CRMD, CRMD_DA);
    la.set_pc(LA_WRITER_PC);
    la.write_gpr(4, TARGET_PC);
    la.write_gpr(5, u64::from(rv_addi(10, 0, 77)));
    let mut la_cpu = unsafe {
        LoongArchFullSystemCpu::new(
            la,
            ram.as_ptr(),
            0,
            RAM_SIZE,
            as_ptr as u64,
            Arc::new(AtomicBool::new(true)),
        )
    };
    la_cpu.set_code_pages(
        la_env.shared.code_pages_ptr(),
        la_env.shared.code_pages_len(),
    );

    let r_la = unsafe {
        cpu_exec_loop(&la_env.shared, &mut la_env.per_cpu, &mut la_cpu)
    };
    assert_eq!(r_la, ExitReason::Halted);

    assert!(rv_env.shared.tb_store.lookup(TARGET_PC, flags).is_none());
    assert!(!rv_env.shared.tb_store.is_code_page(TARGET_PAGE));

    rv_cpu.cpu.pc = TARGET_PC;
    rv_cpu.cpu.gpr[10] = 0;
    let r2 = unsafe {
        cpu_exec_loop(&rv_env.shared, &mut rv_env.per_cpu, &mut rv_cpu)
    };
    assert_eq!(r2, ExitReason::Ecall { priv_level: 3 });
    assert_eq!(rv_cpu.cpu.gpr[10], 77);
}
