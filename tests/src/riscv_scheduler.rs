//! Tests for `CpuPowerState`, `StopSignal`, and the unified per-vCPU
//! `CpuManager` scheduler for RISC-V (and LoongArch power-state parity).

use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use machina_accel::exec::{ExecEnv, ExitReason, PlatformConsistency};
use machina_accel::new_host_backend;
use machina_accel::softmmu::SoftMmuConfig;
use machina_core::address::GPA;
use machina_core::wfi::WfiWaker;
use machina_guest_loongarch::loongarch::cpu::{
    LoongArchCpu, LoongArchCpuInterruptState, GUEST_BASE_CPU_OFFSET,
    NEG_ALIGN_CPU_OFFSET,
};
use machina_guest_loongarch::loongarch::csr::{CRMD_DA, CSR_CRMD};
use machina_guest_riscv::riscv::cpu::{RiscvCpu, GUEST_BASE_OFFSET};
use machina_memory::address_space::AddressSpace;
use machina_memory::ram::RamBlock;
use machina_memory::region::{MemoryRegion, MmioOps};
use machina_system::cpus::{
    fault_cause_offset, fault_pc_offset, machina_mem_read, machina_mem_write,
    neg_align_offset, new_shared_mip, tlb_offsets, tlb_ptr_offset,
    FullSystemCpu, TLB_SIZE,
};
use machina_system::loongarch_cpu::{
    loongarch_soft_mmu_config, LoongArchFullSystemCpu,
};
use machina_system::{CpuManager, CpuPowerState, PowerWaitOutcome, StopSignal};

const RAM_BASE: u64 = 0x8000_0000;
const RAM_SIZE: u64 = 256 * 1024;
const STOP_MMIO_BASE: u64 = 0x1000_0000;

// ---- RISC-V instruction encoders ----

fn rv_i(imm: i32, rs1: u32, f3: u32, rd: u32, op: u32) -> u32 {
    let imm = (imm as u32) & 0xFFF;
    (imm << 20) | (rs1 << 15) | (f3 << 12) | (rd << 7) | op
}

fn rv_s(imm: i32, rs2: u32, rs1: u32, f3: u32, op: u32) -> u32 {
    let i = imm as u32;
    let hi = (i >> 5) & 0x7F;
    let lo = i & 0x1F;
    (hi << 25) | (rs2 << 20) | (rs1 << 15) | (f3 << 12) | (lo << 7) | op
}

fn rv_b(imm: i32, rs2: u32, rs1: u32, f3: u32) -> u32 {
    let i = imm as u32;
    let b12 = (i >> 12) & 1;
    let b11 = (i >> 11) & 1;
    let b10_5 = (i >> 5) & 0x3F;
    let b4_1 = (i >> 1) & 0xF;
    (b12 << 31)
        | (b10_5 << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (f3 << 12)
        | (b4_1 << 8)
        | (b11 << 7)
        | 0b110_0011
}

fn rv_j(imm: i32, rd: u32) -> u32 {
    let i = imm as u32;
    let b20 = (i >> 20) & 1;
    let b10_1 = (i >> 1) & 0x3FF;
    let b11 = (i >> 11) & 1;
    let b19_12 = (i >> 12) & 0xFF;
    (b20 << 31)
        | (b10_1 << 21)
        | (b11 << 20)
        | (b19_12 << 12)
        | (rd << 7)
        | 0b110_1111
}

fn rv_r(f7: u32, rs2: u32, rs1: u32, f3: u32, rd: u32, op: u32) -> u32 {
    (f7 << 25) | (rs2 << 20) | (rs1 << 15) | (f3 << 12) | (rd << 7) | op
}

fn rv_addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    rv_i(imm, rs1, 0b000, rd, 0b001_0011)
}

fn rv_slli(rd: u32, rs1: u32, shamt: u32) -> u32 {
    ((shamt & 0x3F) << 20)
        | (rs1 << 15)
        | (0b001 << 12)
        | (rd << 7)
        | 0b001_0011
}

fn rv_add(rd: u32, rs1: u32, rs2: u32) -> u32 {
    rv_r(0, rs2, rs1, 0b000, rd, 0b011_0011)
}

fn rv_ld(rd: u32, rs1: u32, imm: i32) -> u32 {
    rv_i(imm, rs1, 0b011, rd, 0b000_0011)
}

fn rv_sd(rs2: u32, rs1: u32, imm: i32) -> u32 {
    rv_s(imm, rs2, rs1, 0b011, 0b010_0011)
}

fn rv_beq(rs1: u32, rs2: u32, imm: i32) -> u32 {
    rv_b(imm, rs2, rs1, 0b000)
}

fn rv_bne(rs1: u32, rs2: u32, imm: i32) -> u32 {
    rv_b(imm, rs2, rs1, 0b001)
}

fn rv_jal(rd: u32, imm: i32) -> u32 {
    rv_j(imm, rd)
}

fn rv_csrr(rd: u32, csr: u16) -> u32 {
    ((u32::from(csr)) << 20) | (0b010 << 12) | (rd << 7) | 0b111_0011
}

fn rv_amoadd_d(rd: u32, rs2: u32, rs1: u32) -> u32 {
    // funct5 = 0b00000 (AMOADD), aq=1, rl=1 -> funct7 = 0b0000011.
    rv_r(0b000_0011, rs2, rs1, 0b011, rd, 0b010_1111)
}

fn rv_wfi() -> u32 {
    0x1050_0073
}

// ---- LoongArch instruction encoders ----

fn la_st_d(rd: u32, rj: u32, si12: i32) -> u32 {
    (0b00_1010_0111 << 22) | (((si12 as u32) & 0xFFF) << 10) | (rj << 5) | rd
}

fn la_b(offs16: i32) -> u32 {
    let imm = offs16 as u32;
    let lo16 = imm & 0xFFFF;
    let hi10 = (imm >> 16) & 0x3FF;
    (0b01_0100 << 26) | (lo16 << 10) | hi10
}

// ---- Test MMIO stop finisher ----

struct StopMmioDevice {
    signal: Arc<StopSignal>,
    writes: Arc<AtomicU64>,
}

impl MmioOps for StopMmioDevice {
    fn read(&self, _offset: u64, _size: u32) -> u64 {
        self.writes.load(Ordering::Acquire)
    }

    fn write(&self, _offset: u64, _size: u32, value: u64) {
        self.writes.store(value, Ordering::Release);
        self.signal.stop();
    }
}

// ---- Shared RAM & ExecEnv helpers ----

fn write_insns(ram: &RamBlock, offset: u64, insns: &[u32]) {
    let base = ram.as_ptr();
    for (i, insn) in insns.iter().enumerate() {
        unsafe {
            let p = base.add(offset as usize + i * 4) as *mut u32;
            p.write_unaligned(*insn);
        }
    }
}

fn read_ram_u64(ram: &RamBlock, offset: u64) -> u64 {
    unsafe {
        let p = ram.as_ptr().add(offset as usize) as *const AtomicU64;
        (*p).load(Ordering::Acquire)
    }
}

fn wait_for_ram_u64(
    ram: &RamBlock,
    offset: u64,
    pred: impl Fn(u64) -> bool,
    timeout: Duration,
) -> u64 {
    let start = Instant::now();
    loop {
        let v = read_ram_u64(ram, offset);
        if pred(v) {
            return v;
        }
        assert!(
            start.elapsed() < timeout,
            "timed out waiting for RAM[0x{offset:x}] (last=0x{v:x})"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn make_riscv_env(
    code_buf_size: usize,
    consistency: PlatformConsistency,
) -> ExecEnv<machina_accel::HostBackend> {
    let mut backend = new_host_backend();
    backend.set_guest_base_offset(GUEST_BASE_OFFSET as usize);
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
    ExecEnv::with_consistency(backend, code_buf_size, consistency)
}

fn make_loongarch_env(
    consistency: PlatformConsistency,
) -> ExecEnv<machina_accel::HostBackend> {
    let mut backend = new_host_backend();
    backend.set_guest_base_offset(GUEST_BASE_CPU_OFFSET);
    backend.mmio = Some(loongarch_soft_mmu_config());
    backend.neg_align_off = i32::try_from(NEG_ALIGN_CPU_OFFSET).unwrap();
    ExecEnv::new_with_consistency(backend, consistency)
}

fn build_riscv_address_space(
    stop_signal: Option<(Arc<StopSignal>, Arc<AtomicU64>)>,
) -> (Box<AddressSpace>, Arc<RamBlock>) {
    let mut root = MemoryRegion::container("root", 1u64 << 40);
    let (ram_region, ram) = MemoryRegion::ram("ram", RAM_SIZE);
    root.add_subregion(ram_region, GPA::new(RAM_BASE));
    if let Some((signal, writes)) = stop_signal {
        root.add_subregion(
            MemoryRegion::io(
                "stop-mmio",
                0x1000,
                Arc::new(StopMmioDevice { signal, writes }),
            ),
            GPA::new(STOP_MMIO_BASE),
        );
    }
    (Box::new(AddressSpace::new(root)), ram)
}

#[allow(clippy::too_many_arguments)]
unsafe fn make_riscv_cpu(
    hart_id: u64,
    pc: u64,
    ram: &RamBlock,
    as_ptr: *const AddressSpace,
    stop_flag: Arc<AtomicBool>,
    power: Arc<CpuPowerState>,
    shared: &machina_accel::exec::SharedState<machina_accel::HostBackend>,
) -> FullSystemCpu {
    let mut rv = RiscvCpu::new();
    rv.csr.hart_id = hart_id;
    rv.pc = pc;
    let mut cpu = FullSystemCpu::new(
        rv,
        ram.as_ptr(),
        RAM_BASE,
        RAM_SIZE,
        new_shared_mip(),
        Arc::new(WfiWaker::new()),
        as_ptr,
        stop_flag,
    );
    cpu.set_code_pages(shared.code_pages_ptr(), shared.code_pages_len());
    cpu.set_atomic_lock(Arc::clone(&shared.atomic_lock));
    cpu.set_power_state(power);
    cpu
}

// ---- CpuPowerState unit tests ----

#[test]
fn test_cpu_power_state_wait_and_power_on_sets_entry_pc() {
    let power = Arc::new(CpuPowerState::new_powered_off());
    let running = Arc::new(AtomicBool::new(true));
    assert!(!power.is_powered_on());
    assert!(!power.should_run());

    let p = Arc::clone(&power);
    let r = Arc::clone(&running);
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        let out = p.wait_until_powered_on(&r, None);
        tx.send(out).unwrap();
    });

    // Must remain blocked while powered off.
    assert!(rx.recv_timeout(Duration::from_millis(50)).is_err());

    power.power_on(0x8000_1234);
    let out = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(
        out,
        PowerWaitOutcome::Run {
            entry_pc: Some(0x8000_1234),
            opaque: None,
        }
    );
    assert!(power.is_powered_on());
    assert!(power.should_run());
    handle.join().unwrap();
}

#[test]
fn test_cpu_power_state_stop_unblocks_powered_off_waiter() {
    let power = Arc::new(CpuPowerState::new_powered_off());
    let running = Arc::new(AtomicBool::new(true));

    let p = Arc::clone(&power);
    let r = Arc::clone(&running);
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        let out = p.wait_until_powered_on(&r, None);
        tx.send(out).unwrap();
    });

    assert!(rx.recv_timeout(Duration::from_millis(40)).is_err());
    power.request_stop();
    let out = rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(out, PowerWaitOutcome::Stopped);
    assert!(power.is_stopped());
    handle.join().unwrap();
}

#[test]
fn test_cpu_power_state_run_gate_pause_does_not_permanently_stop() {
    let power = Arc::new(CpuPowerState::new_powered_off());
    let running = Arc::new(AtomicBool::new(true));
    let run_gate = Arc::new(AtomicBool::new(true));

    let p = Arc::clone(&power);
    let r = Arc::clone(&running);
    let g = Arc::clone(&run_gate);
    let handle =
        std::thread::spawn(move || p.wait_until_powered_on(&r, Some(&g)));

    std::thread::sleep(Duration::from_millis(30));
    run_gate.store(false, Ordering::SeqCst);
    power.wake_waiters();
    assert_eq!(handle.join().unwrap(), PowerWaitOutcome::Paused);
    assert!(!power.is_stopped());
    assert!(!power.is_powered_on());

    // After reopening run_gate, power_on still wakes with the entry PC.
    run_gate.store(true, Ordering::SeqCst);
    let p2 = Arc::clone(&power);
    let r2 = Arc::clone(&running);
    let g2 = Arc::clone(&run_gate);
    let handle2 =
        std::thread::spawn(move || p2.wait_until_powered_on(&r2, Some(&g2)));
    std::thread::sleep(Duration::from_millis(20));
    power.power_on(0x8000_4000);
    assert_eq!(
        handle2.join().unwrap(),
        PowerWaitOutcome::Run {
            entry_pc: Some(0x8000_4000),
            opaque: None,
        }
    );
}

// ---- Multi-hart RISC-V CpuManager tests ----

#[test]
fn test_riscv_cpu_manager_multi_hart_concurrent_execution_and_sync() {
    const NUM_HARTS: usize = 3;
    const CODE_OFF: u64 = 0x1000;
    const SLOT_OFF: u64 = 0x4000;
    const POST_OFF: u64 = 0x4100;
    const BARRIER_OFF: u64 = 0x4200;
    const POST_COUNT_OFF: u64 = 0x4208;

    let stop_signal = Arc::new(StopSignal::new());
    let stop_writes = Arc::new(AtomicU64::new(0));
    let (as_box, ram) = build_riscv_address_space(Some((
        Arc::clone(&stop_signal),
        Arc::clone(&stop_writes),
    )));
    let as_ptr = as_box.as_ref() as *const AddressSpace;

    // Guest program run by all 3 harts concurrently:
    //   x10 = RAM_BASE + SLOT_OFF
    //   x11 = RAM_BASE + POST_OFF
    //   x12 = RAM_BASE + BARRIER_OFF
    //   x13 = RAM_BASE + POST_COUNT_OFF
    //   x14 = STOP_MMIO_BASE
    //   x15 = NUM_HARTS
    //   x16 = 0xCAFE_0000
    //   x17 = 0x1111_0000
    //   0:  csrr  x5, mhartid (0xf14)
    //   4:  slli  x6, x5, 3          # offset = hart_id * 8
    //   8:  add   x7, x10, x6        # &SLOT[hart_id]
    //  12:  addi  x8, x5, 1
    //  16:  add   x8, x8, x16        # 0xCAFE_0000 + hart_id + 1
    //  20:  sd    x8, 0(x7)          # write distinct slot
    //  24:  addi  x9, x0, 1
    //  28:  amoadd.d x0, x9, (x12)   # barrier_count += 1
    //  32:  ld    x18, 0(x12)        # wait until all NUM_HARTS arrived
    //  36:  bne   x18, x15, -4       # spin until barrier_count == 3
    //  40:  add   x19, x11, x6       # &POST[hart_id]
    //  44:  add   x20, x17, x5       # 0x1111_0000 + hart_id
    //  48:  sd    x20, 0(x19)        # write post-barrier slot
    //  52:  amoadd.d x0, x9, (x13)   # post_count += 1
    //  56:  bne   x5, x0, +16        # non-zero harts spin at 72
    //  60:  ld    x18, 0(x13)        # hart 0 waits for post_count == 3
    //  64:  bne   x18, x15, -4
    //  68:  sd    x15, 0(x14)        # write STOP_MMIO to stop cluster
    //  72:  jal   x0, 0              # idle spin until stop breaks chain
    let insns = [
        rv_csrr(5, 0xF14),
        rv_slli(6, 5, 3),
        rv_add(7, 10, 6),
        rv_addi(8, 5, 1),
        rv_add(8, 8, 16),
        rv_sd(8, 7, 0),
        rv_addi(9, 0, 1),
        rv_amoadd_d(0, 9, 12),
        rv_ld(18, 12, 0),
        rv_bne(18, 15, -4),
        rv_add(19, 11, 6),
        rv_add(20, 17, 5),
        rv_sd(20, 19, 0),
        rv_amoadd_d(0, 9, 13),
        rv_bne(5, 0, 16),
        rv_ld(18, 13, 0),
        rv_bne(18, 15, -4),
        rv_sd(15, 14, 0),
        rv_jal(0, 0),
    ];
    write_insns(&ram, CODE_OFF, &insns);

    let consistency = PlatformConsistency::new();
    let env = make_riscv_env(1024 * 1024, consistency);
    let shared = Arc::clone(&env.shared);

    let mut manager = CpuManager::with_stop_signal(Arc::clone(&stop_signal));
    for hart in 0..NUM_HARTS {
        let mut cpu = unsafe {
            make_riscv_cpu(
                hart as u64,
                RAM_BASE + CODE_OFF,
                &ram,
                as_ptr,
                stop_signal.running_flag(),
                Arc::new(CpuPowerState::new_powered_on()),
                &shared,
            )
        };
        cpu.cpu.gpr[10] = RAM_BASE + SLOT_OFF;
        cpu.cpu.gpr[11] = RAM_BASE + POST_OFF;
        cpu.cpu.gpr[12] = RAM_BASE + BARRIER_OFF;
        cpu.cpu.gpr[13] = RAM_BASE + POST_COUNT_OFF;
        cpu.cpu.gpr[14] = STOP_MMIO_BASE;
        cpu.cpu.gpr[15] = NUM_HARTS as u64;
        cpu.cpu.gpr[16] = 0xCAFE_0000;
        cpu.cpu.gpr[17] = 0x1111_0000;
        manager.add_cpu(cpu);
    }

    let (tx, rx) = mpsc::channel();
    let shared_run = Arc::clone(&shared);
    let handle = std::thread::spawn(move || {
        let exit = unsafe { manager.run(&shared_run) };
        tx.send(exit).unwrap();
    });

    let exit = rx
        .recv_timeout(Duration::from_secs(5))
        .expect("multi-hart RISC-V barrier did not complete in time");
    assert_eq!(exit, ExitReason::Halted);
    handle.join().unwrap();

    assert_eq!(read_ram_u64(&ram, BARRIER_OFF), NUM_HARTS as u64);
    assert_eq!(read_ram_u64(&ram, POST_COUNT_OFF), NUM_HARTS as u64);
    assert_eq!(stop_writes.load(Ordering::Acquire), NUM_HARTS as u64);
    for hart in 0..NUM_HARTS {
        let off = (hart as u64) * 8;
        assert_eq!(
            read_ram_u64(&ram, SLOT_OFF + off),
            0xCAFE_0000 + (hart as u64) + 1
        );
        assert_eq!(
            read_ram_u64(&ram, POST_OFF + off),
            0x1111_0000 + (hart as u64)
        );
    }
    drop(as_box);
}

#[test]
fn test_riscv_cpu_manager_powered_off_hart_released_and_re_parked() {
    const HART0_CODE_OFF: u64 = 0x1000;
    const ENTRY1_OFF: u64 = 0x2000;
    const ENTRY2_OFF: u64 = 0x3000;
    const HEARTBEAT_OFF: u64 = 0x5000;
    const SLOT1_OFF: u64 = 0x5008;
    const SLOT2_OFF: u64 = 0x5010;

    let (as_box, ram) = build_riscv_address_space(None);
    let as_ptr = as_box.as_ref() as *const AddressSpace;

    // Hart 0: tight heartbeat loop: addi x1, x1, 1; sd x1, 0(x10); jal x0, -8
    write_insns(
        &ram,
        HART0_CODE_OFF,
        &[rv_addi(1, 1, 1), rv_sd(1, 10, 0), rv_jal(0, -8)],
    );
    // Hart 1 entry 1: sd x11, 0(x10); jal x0, 0 (tight chained spin)
    write_insns(&ram, ENTRY1_OFF, &[rv_sd(11, 10, 0), rv_jal(0, 0)]);
    // Hart 1 entry 2: sd x13, 0(x12); jal x0, 0
    write_insns(&ram, ENTRY2_OFF, &[rv_sd(13, 12, 0), rv_jal(0, 0)]);

    let consistency = PlatformConsistency::new();
    let env = make_riscv_env(1024 * 1024, consistency);
    let shared = Arc::clone(&env.shared);

    let mut manager = CpuManager::new();
    let stop_signal = manager.stop_signal();
    let hart1_power = Arc::new(CpuPowerState::new_powered_off());

    let mut cpu0 = unsafe {
        make_riscv_cpu(
            0,
            RAM_BASE + HART0_CODE_OFF,
            &ram,
            as_ptr,
            stop_signal.running_flag(),
            Arc::new(CpuPowerState::new_powered_on()),
            &shared,
        )
    };
    cpu0.cpu.gpr[10] = RAM_BASE + HEARTBEAT_OFF;

    let mut cpu1 = unsafe {
        make_riscv_cpu(
            1,
            0, // invalid PC; must not execute until power_on(entry_pc)
            &ram,
            as_ptr,
            stop_signal.running_flag(),
            Arc::clone(&hart1_power),
            &shared,
        )
    };
    cpu1.cpu.gpr[10] = RAM_BASE + SLOT1_OFF;
    cpu1.cpu.gpr[11] = 0xDEAD_BEEF_1111_0001;
    cpu1.cpu.gpr[12] = RAM_BASE + SLOT2_OFF;
    cpu1.cpu.gpr[13] = 0xDEAD_BEEF_2222_0002;

    manager.add_cpu(cpu0);
    manager.add_cpu(cpu1);

    let (tx, rx) = mpsc::channel();
    let shared_run = Arc::clone(&shared);
    let handle = std::thread::spawn(move || {
        let exit = unsafe { manager.run(&shared_run) };
        tx.send(exit).unwrap();
    });

    // Hart 0 makes progress while Hart 1 remains powered off.
    wait_for_ram_u64(&ram, HEARTBEAT_OFF, |v| v >= 100, Duration::from_secs(2));
    assert_eq!(read_ram_u64(&ram, SLOT1_OFF), 0);
    assert_eq!(read_ram_u64(&ram, SLOT2_OFF), 0);

    // Release Hart 1 at ENTRY1_OFF.
    hart1_power.power_on(RAM_BASE + ENTRY1_OFF);
    let v1 = wait_for_ram_u64(
        &ram,
        SLOT1_OFF,
        |v| v == 0xDEAD_BEEF_1111_0001,
        Duration::from_secs(2),
    );
    assert_eq!(v1, 0xDEAD_BEEF_1111_0001);
    assert_eq!(read_ram_u64(&ram, SLOT2_OFF), 0);

    // Power off Hart 1 while spinning, then re-power at ENTRY2_OFF.
    hart1_power.power_off();
    std::thread::sleep(Duration::from_millis(20));
    hart1_power.power_on(RAM_BASE + ENTRY2_OFF);
    let v2 = wait_for_ram_u64(
        &ram,
        SLOT2_OFF,
        |v| v == 0xDEAD_BEEF_2222_0002,
        Duration::from_secs(2),
    );
    assert_eq!(v2, 0xDEAD_BEEF_2222_0002);

    stop_signal.stop();
    let exit = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("cluster did not stop cleanly");
    assert_eq!(exit, ExitReason::Halted);
    handle.join().unwrap();
    drop(as_box);
}

#[test]
fn test_riscv_cpu_manager_stop_protocol_active_wfi_powered_off_and_hook_order()
{
    const ACTIVE_OFF: u64 = 0x1000;
    const WFI_OFF: u64 = 0x2000;
    const ACTIVE_CNT_OFF: u64 = 0x5000;
    const WFI_FLAG_OFF: u64 = 0x5008;
    const OFF_SLOT_OFF: u64 = 0x5010;

    let (as_box, ram) = build_riscv_address_space(None);
    let as_ptr = as_box.as_ref() as *const AddressSpace;

    // Hart 0: tight goto_tb-chained counter loop.
    write_insns(
        &ram,
        ACTIVE_OFF,
        &[rv_addi(1, 1, 1), rv_sd(1, 10, 0), rv_jal(0, -8)],
    );
    // Hart 1: mark WFI reached, then sleep in WFI loop.
    write_insns(
        &ram,
        WFI_OFF,
        &[rv_addi(1, 0, 1), rv_sd(1, 10, 0), rv_wfi(), rv_jal(0, -4)],
    );

    let consistency = PlatformConsistency::new();
    let env = make_riscv_env(1024 * 1024, consistency);
    let shared = Arc::clone(&env.shared);

    let mut manager = CpuManager::new();
    let stop_signal = manager.stop_signal();

    let mut cpu0 = unsafe {
        make_riscv_cpu(
            0,
            RAM_BASE + ACTIVE_OFF,
            &ram,
            as_ptr,
            stop_signal.running_flag(),
            Arc::new(CpuPowerState::new_powered_on()),
            &shared,
        )
    };
    cpu0.cpu.gpr[10] = RAM_BASE + ACTIVE_CNT_OFF;

    let mut cpu1 = unsafe {
        make_riscv_cpu(
            1,
            RAM_BASE + WFI_OFF,
            &ram,
            as_ptr,
            stop_signal.running_flag(),
            Arc::new(CpuPowerState::new_powered_on()),
            &shared,
        )
    };
    cpu1.cpu.gpr[10] = RAM_BASE + WFI_FLAG_OFF;

    let mut cpu2 = unsafe {
        make_riscv_cpu(
            2,
            RAM_BASE + ACTIVE_OFF,
            &ram,
            as_ptr,
            stop_signal.running_flag(),
            Arc::new(CpuPowerState::new_powered_off()),
            &shared,
        )
    };
    cpu2.cpu.gpr[10] = RAM_BASE + OFF_SLOT_OFF;

    manager.add_cpu(cpu0);
    manager.add_cpu(cpu1);
    manager.add_cpu(cpu2);

    // Step 5 hook must execute AFTER all vCPU threads have joined (step 4).
    let hook_calls = Arc::new(AtomicUsize::new(0));
    let active_still_running_in_hook = Arc::new(AtomicBool::new(false));
    {
        let calls = Arc::clone(&hook_calls);
        let still_running = Arc::clone(&active_still_running_in_hook);
        let ram_check = Arc::clone(&ram);
        manager.add_stop_hook(Box::new(move || {
            let before = read_ram_u64(&ram_check, ACTIVE_CNT_OFF);
            std::thread::sleep(Duration::from_millis(20));
            let after = read_ram_u64(&ram_check, ACTIVE_CNT_OFF);
            if before != after {
                still_running.store(true, Ordering::SeqCst);
            }
            calls.fetch_add(1, Ordering::SeqCst);
        }));
    }

    let (tx, rx) = mpsc::channel();
    let shared_run = Arc::clone(&shared);
    let handle = std::thread::spawn(move || {
        let exit = unsafe { manager.run(&shared_run) };
        tx.send(exit).unwrap();
    });

    wait_for_ram_u64(
        &ram,
        ACTIVE_CNT_OFF,
        |v| v >= 200,
        Duration::from_secs(2),
    );
    wait_for_ram_u64(&ram, WFI_FLAG_OFF, |v| v == 1, Duration::from_secs(2));
    // Give hart 1 time to enter WfiWaker::wait_until.
    std::thread::sleep(Duration::from_millis(25));

    stop_signal.stop();
    let exit = rx
        .recv_timeout(Duration::from_secs(3))
        .expect("stop protocol hung with active/WFI/powered-off harts");
    assert_eq!(exit, ExitReason::Halted);
    handle.join().unwrap();

    assert_eq!(hook_calls.load(Ordering::SeqCst), 1);
    assert!(
        !active_still_running_in_hook.load(Ordering::SeqCst),
        "step 5 stop hook ran before vCPU threads joined"
    );
    assert_eq!(read_ram_u64(&ram, OFF_SLOT_OFF), 0);
    drop(as_box);
}

#[test]
fn test_riscv_cpu_manager_buffer_full_barrier_with_wfi_and_powered_off_harts() {
    const SLED_OFF: u64 = 0x1000;
    const WFI_OFF: u64 = 0x8000;
    const HART2_OFF: u64 = 0x9000;
    const HART0_DONE_OFF: u64 = 0xA000;
    const WFI_FLAG_OFF: u64 = 0xA008;
    const HART2_DONE_OFF: u64 = 0xA010;
    const NUM_TBS: usize = 256;

    let (as_box, ram) = build_riscv_address_space(None);
    let as_ptr = as_box.as_ref() as *const AddressSpace;

    // Hart 0 executes NUM_TBS distinct TBs (each ends with `beq x0, x0, +4`)
    // in a tiny 12 KiB code buffer to force multiple BufferFull flush barriers.
    let mut sled = Vec::with_capacity(NUM_TBS * 2 + 2);
    for _ in 0..NUM_TBS {
        sled.push(rv_addi(1, 1, 1));
        sled.push(rv_beq(0, 0, 4));
    }
    sled.push(rv_sd(1, 10, 0));
    sled.push(rv_jal(0, 0));
    write_insns(&ram, SLED_OFF, &sled);

    // Hart 1 parks in WFI across every BufferFull flush.
    write_insns(
        &ram,
        WFI_OFF,
        &[rv_addi(1, 0, 1), rv_sd(1, 10, 0), rv_wfi(), rv_jal(0, -4)],
    );

    // Hart 2 starts powered off, then is released AFTER BufferFull flushes.
    write_insns(
        &ram,
        HART2_OFF,
        &[rv_addi(1, 0, 0x55), rv_sd(1, 10, 0), rv_jal(0, 0)],
    );

    let consistency = PlatformConsistency::new();
    // 12 KiB code buffer: enough to translate several TBs, small enough to
    // guarantee multiple BufferFull flush cycles across 96 distinct TBs.
    let env = make_riscv_env(12 * 1024, consistency);
    let shared = Arc::clone(&env.shared);

    let mut manager = CpuManager::new();
    let stop_signal = manager.stop_signal();
    let hart2_power = Arc::new(CpuPowerState::new_powered_off());

    let mut cpu0 = unsafe {
        make_riscv_cpu(
            0,
            RAM_BASE + SLED_OFF,
            &ram,
            as_ptr,
            stop_signal.running_flag(),
            Arc::new(CpuPowerState::new_powered_on()),
            &shared,
        )
    };
    cpu0.cpu.gpr[10] = RAM_BASE + HART0_DONE_OFF;

    let mut cpu1 = unsafe {
        make_riscv_cpu(
            1,
            RAM_BASE + WFI_OFF,
            &ram,
            as_ptr,
            stop_signal.running_flag(),
            Arc::new(CpuPowerState::new_powered_on()),
            &shared,
        )
    };
    cpu1.cpu.gpr[10] = RAM_BASE + WFI_FLAG_OFF;

    let mut cpu2 = unsafe {
        make_riscv_cpu(
            2,
            0,
            &ram,
            as_ptr,
            stop_signal.running_flag(),
            Arc::clone(&hart2_power),
            &shared,
        )
    };
    cpu2.cpu.gpr[10] = RAM_BASE + HART2_DONE_OFF;

    manager.add_cpu(cpu0);
    manager.add_cpu(cpu1);
    manager.add_cpu(cpu2);

    let (tx, rx) = mpsc::channel();
    let shared_run = Arc::clone(&shared);
    let handle = std::thread::spawn(move || {
        let exit = unsafe { manager.run(&shared_run) };
        tx.send(exit).unwrap();
    });

    // Hart 0 must complete all NUM_TBS despite repeated BufferFull flushes.
    let count = wait_for_ram_u64(
        &ram,
        HART0_DONE_OFF,
        |v| v == NUM_TBS as u64,
        Duration::from_secs(5),
    );
    assert_eq!(count, NUM_TBS as u64);
    assert!(
        shared.tb_store.len() < NUM_TBS,
        "expected at least one BufferFull flush across {NUM_TBS} TBs, \
         got tb_store.len() = {}",
        shared.tb_store.len()
    );
    assert_eq!(read_ram_u64(&ram, HART2_DONE_OFF), 0);

    // Hart 2's CpuPowerState must still be live (not stopped) after flushes.
    assert!(!hart2_power.is_stopped());
    hart2_power.power_on(RAM_BASE + HART2_OFF);
    let h2 = wait_for_ram_u64(
        &ram,
        HART2_DONE_OFF,
        |v| v == 0x55,
        Duration::from_secs(2),
    );
    assert_eq!(h2, 0x55);

    stop_signal.stop();
    let exit = rx
        .recv_timeout(Duration::from_secs(3))
        .expect("cluster did not stop after BufferFull flushes");
    assert_eq!(exit, ExitReason::Halted);
    handle.join().unwrap();
    drop(as_box);
}

#[test]
fn test_multi_cluster_shared_stop_signal_stops_sibling_cluster() {
    const CLUSTER_A_CODE_OFF: u64 = 0x1000;
    const CLUSTER_B_CODE_OFF: u64 = 0x2000;
    const CLUSTER_B_CNT_OFF: u64 = 0x6000;

    let stop_signal = Arc::new(StopSignal::new());
    let stop_writes = Arc::new(AtomicU64::new(0));
    let (as_box, ram) = build_riscv_address_space(Some((
        Arc::clone(&stop_signal),
        Arc::clone(&stop_writes),
    )));
    let as_ptr = as_box.as_ref() as *const AddressSpace;

    // Cluster A hart 0 waits until Cluster B's counter >= 50, then writes
    // STOP_MMIO_BASE to trigger the shared StopSignal.
    write_insns(
        &ram,
        CLUSTER_A_CODE_OFF,
        &[
            rv_ld(5, 10, 0),
            rv_bne(5, 11, -4), // wait until counter reaches target
            rv_sd(11, 12, 0),  // write STOP_MMIO_BASE -> stop_signal.stop()
            rv_jal(0, 0),
        ],
    );
    // Cluster B hart 0 increments counter up to 50 and then spins forever.
    write_insns(
        &ram,
        CLUSTER_B_CODE_OFF,
        &[
            rv_addi(1, 1, 1),
            rv_sd(1, 10, 0),
            rv_bne(1, 11, -8),
            rv_jal(0, 0),
        ],
    );

    let consistency = PlatformConsistency::new();
    let env_a = make_riscv_env(1024 * 1024, consistency.clone());
    let env_b = make_riscv_env(1024 * 1024, consistency);
    let shared_a = Arc::clone(&env_a.shared);
    let shared_b = Arc::clone(&env_b.shared);

    let hook_a = Arc::new(AtomicUsize::new(0));
    let hook_b = Arc::new(AtomicUsize::new(0));

    let mut mgr_a = CpuManager::with_stop_signal(Arc::clone(&stop_signal));
    let mut cpu_a0 = unsafe {
        make_riscv_cpu(
            0,
            RAM_BASE + CLUSTER_A_CODE_OFF,
            &ram,
            as_ptr,
            stop_signal.running_flag(),
            Arc::new(CpuPowerState::new_powered_on()),
            &shared_a,
        )
    };
    cpu_a0.cpu.gpr[10] = RAM_BASE + CLUSTER_B_CNT_OFF;
    cpu_a0.cpu.gpr[11] = 50;
    cpu_a0.cpu.gpr[12] = STOP_MMIO_BASE;
    mgr_a.add_cpu(cpu_a0);
    {
        let h = Arc::clone(&hook_a);
        mgr_a.add_stop_hook(Box::new(move || {
            h.fetch_add(1, Ordering::SeqCst);
        }));
    }

    let mut mgr_b = CpuManager::with_stop_signal(Arc::clone(&stop_signal));
    let mut cpu_b0 = unsafe {
        make_riscv_cpu(
            0,
            RAM_BASE + CLUSTER_B_CODE_OFF,
            &ram,
            as_ptr,
            stop_signal.running_flag(),
            Arc::new(CpuPowerState::new_powered_on()),
            &shared_b,
        )
    };
    cpu_b0.cpu.gpr[10] = RAM_BASE + CLUSTER_B_CNT_OFF;
    cpu_b0.cpu.gpr[11] = 50;
    let cpu_b1 = unsafe {
        make_riscv_cpu(
            1,
            0,
            &ram,
            as_ptr,
            stop_signal.running_flag(),
            Arc::new(CpuPowerState::new_powered_off()),
            &shared_b,
        )
    };
    mgr_b.add_cpu(cpu_b0);
    mgr_b.add_cpu(cpu_b1);
    {
        let h = Arc::clone(&hook_b);
        mgr_b.add_stop_hook(Box::new(move || {
            h.fetch_add(1, Ordering::SeqCst);
        }));
    }

    let (tx_a, rx_a) = mpsc::channel();
    let (tx_b, rx_b) = mpsc::channel();
    let sa = Arc::clone(&shared_a);
    let sb = Arc::clone(&shared_b);
    let ha = std::thread::spawn(move || {
        tx_a.send(unsafe { mgr_a.run(&sa) }).unwrap();
    });
    let hb = std::thread::spawn(move || {
        tx_b.send(unsafe { mgr_b.run(&sb) }).unwrap();
    });

    assert_eq!(
        rx_a.recv_timeout(Duration::from_secs(3))
            .expect("cluster A did not exit"),
        ExitReason::Halted
    );
    assert_eq!(
        rx_b.recv_timeout(Duration::from_secs(3))
            .expect("cluster B did not stop when cluster A stopped"),
        ExitReason::Halted
    );
    ha.join().unwrap();
    hb.join().unwrap();

    assert_eq!(stop_writes.load(Ordering::Acquire), 50);
    assert_eq!(hook_a.load(Ordering::SeqCst), 1);
    assert_eq!(hook_b.load(Ordering::SeqCst), 1);
    drop(as_box);
}

#[test]
fn test_loongarch_cpu_manager_powered_off_cpu_released_with_entry_pc() {
    const LA_ENTRY_OFF: u64 = 0x2000;
    const LA_SLOT_OFF: u64 = 0x5000;

    let mut root = MemoryRegion::container("root", 1u64 << 40);
    let (ram_region, ram) = MemoryRegion::ram("ram", RAM_SIZE);
    root.add_subregion(ram_region, GPA::new(0));
    let as_box = Box::new(AddressSpace::new(root));
    let as_ptr = as_box.as_ref() as *const AddressSpace as u64;

    // LoongArch entry code: st.d r5, r4, 0; b 0 (tight spin)
    write_insns(&ram, LA_ENTRY_OFF, &[la_st_d(5, 4, 0), la_b(0)]);

    let consistency = PlatformConsistency::new();
    let env = make_loongarch_env(consistency);
    let shared = Arc::clone(&env.shared);

    let mut manager = CpuManager::new();
    let stop_signal = manager.stop_signal();
    let power = Arc::new(CpuPowerState::new_powered_off());

    let mut la_cpu = LoongArchCpu::new();
    la_cpu.csr_write(CSR_CRMD, CRMD_DA);
    la_cpu.set_pc(0);
    la_cpu.write_gpr(4, LA_SLOT_OFF);
    la_cpu.write_gpr(5, 0x1A64_0000_CAFE_BABE);

    let mut cpu = unsafe {
        LoongArchFullSystemCpu::new_with_interrupts(
            la_cpu,
            ram.as_ptr(),
            0,
            RAM_SIZE,
            as_ptr,
            stop_signal.running_flag(),
            Arc::new(LoongArchCpuInterruptState::default()),
        )
    };
    cpu.set_code_pages(shared.code_pages_ptr(), shared.code_pages_len());
    cpu.set_power_state(Arc::clone(&power));
    manager.add_loongarch_cpu(cpu);

    let (tx, rx) = mpsc::channel();
    let shared_run = Arc::clone(&shared);
    let handle = std::thread::spawn(move || {
        tx.send(unsafe { manager.run(&shared_run) }).unwrap();
    });

    // Remains powered off until released.
    std::thread::sleep(Duration::from_millis(40));
    assert_eq!(read_ram_u64(&ram, LA_SLOT_OFF), 0);

    power.power_on(LA_ENTRY_OFF);
    let val = wait_for_ram_u64(
        &ram,
        LA_SLOT_OFF,
        |v| v == 0x1A64_0000_CAFE_BABE,
        Duration::from_secs(2),
    );
    assert_eq!(val, 0x1A64_0000_CAFE_BABE);

    stop_signal.stop();
    let exit = rx
        .recv_timeout(Duration::from_secs(2))
        .expect("LoongArch powered-on CPU did not stop cleanly");
    assert_eq!(exit, ExitReason::Halted);
    handle.join().unwrap();
    drop(as_box);
}
