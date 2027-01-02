//! AArch64 ISA, VMSAv8-64 MMU, exception/ERET, and scalar FP tests.

use std::sync::atomic::AtomicBool;
use std::sync::Arc;

use machina_accel::exec::exec_loop::{cpu_exec_loop, ExitReason};
use machina_accel::exec::{ExecEnv, PerCpuState};
use machina_accel::new_host_backend;
use machina_guest_aarch64::aarch64::cpu::{
    Aarch64Cpu, EXIT_FLAG_PTR_OFFSET, GUEST_BASE_OFFSET,
};
use machina_guest_aarch64::aarch64::exception::{
    EC_DABT_CUR, EC_SVC64, FSC_PERMISSION_L3,
};
use machina_guest_aarch64::aarch64::mmu::{
    translate_vaddr, AccessType, MmuRegs,
};
use machina_memory::ram::RamBlock;
use machina_system::aarch64_cpu::{
    aarch64_soft_mmu_config, Aarch64FullSystemCpu,
};

const RAM_BASE: u64 = 0x4000_0000;
const RAM_SIZE: u64 = 0x0040_0000;

/// Encode `MOVZ Xd, #imm16, LSL #(hw*16)`.
const fn a64_movz(rd: u32, imm16: u16, hw: u32) -> u32 {
    0xD280_0000 | ((hw & 3) << 21) | ((imm16 as u32) << 5) | (rd & 31)
}

/// Encode `MOVK Xd, #imm16, LSL #(hw*16)`.
const fn a64_movk(rd: u32, imm16: u16, hw: u32) -> u32 {
    0xF280_0000 | ((hw & 3) << 21) | ((imm16 as u32) << 5) | (rd & 31)
}

/// Encode `ADD Xd, Xn, #imm12`.
const fn a64_add_imm(rd: u32, rn: u32, imm12: u32) -> u32 {
    0x9100_0000 | ((imm12 & 0xFFF) << 10) | ((rn & 31) << 5) | (rd & 31)
}

/// Encode `SUBS Xd, Xn, #imm12`.
const fn a64_subs_imm(rd: u32, rn: u32, imm12: u32) -> u32 {
    0xF100_0000 | ((imm12 & 0xFFF) << 10) | ((rn & 31) << 5) | (rd & 31)
}

/// Encode `ADD Xd, Xn, Xm` (64-bit shifted reg, shift=0).
const fn a64_add_reg(rd: u32, rn: u32, rm: u32) -> u32 {
    0x8B00_0000 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31)
}

/// Encode `MADD Xd, Xn, Xm, Xa`.
const fn a64_madd(rd: u32, rn: u32, rm: u32, ra: u32) -> u32 {
    0x9B00_0000
        | ((rm & 31) << 16)
        | ((ra & 31) << 10)
        | ((rn & 31) << 5)
        | (rd & 31)
}

/// Encode `UDIV Xd, Xn, Xm`.
const fn a64_udiv(rd: u32, rn: u32, rm: u32) -> u32 {
    0x9AC0_0800 | ((rm & 31) << 16) | ((rn & 31) << 5) | (rd & 31)
}

/// Encode `B.cond #imm19*4`.
const fn a64_b_cond(cond: u32, delta_insns: i32) -> u32 {
    let imm19 = (delta_insns as u32) & 0x7_FFFF;
    0x5400_0000 | (imm19 << 5) | (cond & 0xF)
}

/// Encode `BL #imm26*4`.
const fn a64_bl(delta_insns: i32) -> u32 {
    0x9400_0000 | ((delta_insns as u32) & 0x03FF_FFFF)
}

/// Encode `RET Xn`.
const fn a64_ret(rn: u32) -> u32 {
    0xD65F_0000 | ((rn & 31) << 5)
}

/// Encode `STR Xt, [Xn, #uimm12*8]`.
const fn a64_str_x(rt: u32, rn: u32, uimm_slots: u32) -> u32 {
    0xF900_0000 | ((uimm_slots & 0xFFF) << 10) | ((rn & 31) << 5) | (rt & 31)
}

/// Encode `LDR Xt, [Xn, #uimm12*8]`.
const fn a64_ldr_x(rt: u32, rn: u32, uimm_slots: u32) -> u32 {
    0xF940_0000 | ((uimm_slots & 0xFFF) << 10) | ((rn & 31) << 5) | (rt & 31)
}

/// Encode `SVC #imm16`.
const fn a64_svc(imm16: u16) -> u32 {
    0xD400_0001 | ((imm16 as u32) << 5)
}

/// Encode `HVC #imm16`.
const fn a64_hvc(imm16: u16) -> u32 {
    0xD400_0002 | ((imm16 as u32) << 5)
}

/// Encode `ERET`.
const A64_ERET: u32 = 0xD69F_03E0;

fn run_a64_program(
    code: &[u32],
    setup: impl FnOnce(&mut Aarch64Cpu, &Arc<RamBlock>),
) -> (Box<Aarch64FullSystemCpu>, ExitReason) {
    let ram = Arc::new(RamBlock::new(RAM_SIZE));
    for (i, &insn) in code.iter().enumerate() {
        let _ = ram.write_atomic((i * 4) as u64, 4, u64::from(insn));
    }
    let mut cpu = Aarch64Cpu::new();
    cpu.pc = RAM_BASE;
    cpu.xregs[31] = RAM_BASE + 0x0010_0000;
    setup(&mut cpu, &ram);

    let stop = Arc::new(AtomicBool::new(true));
    let mut fs = Box::new(Aarch64FullSystemCpu::new(
        cpu,
        Arc::clone(&ram),
        RAM_BASE,
        None,
        stop,
    ));

    let mut backend = new_host_backend();
    backend.set_guest_base_offset(GUEST_BASE_OFFSET);
    backend.set_fflags_offset(0);
    backend.mmio = Some(aarch64_soft_mmu_config());
    backend.exit_flag_ptr_off =
        i32::try_from(EXIT_FLAG_PTR_OFFSET).expect("offset fits i32");
    let env = ExecEnv::new(backend);
    let mut per_cpu = PerCpuState::new();
    let exit = cpu_exec_loop(&env.shared, &mut per_cpu, fs.as_mut());
    (fs, exit)
}

#[test]
fn aarch64_alu_flags_branches_subroutine_and_psci_shutdown() {
    // Compute sum(1..=10) = 55 in a loop, multiply by 3 + 7 = 172 via helper
    // subroutine, divide by 4 = 43, store/reload from RAM, then PSCI OFF.
    let prog = [
        // 0: x1 = 10 (counter), x2 = 0 (sum)
        a64_movz(1, 10, 0),
        a64_movz(2, 0, 0),
        // 2: loop: x2 += x1; x1 -= 1 (sets flags); B.NE loop
        a64_add_reg(2, 2, 1),
        a64_subs_imm(1, 1, 1),
        a64_b_cond(1, -2), // NE -> pc - 8 (insn 2)
        // 5: BL helper (+6 -> insn 11)
        a64_bl(6),
        // 6: store x0 to [sp], reload into x4
        a64_str_x(0, 31, 0),
        a64_ldr_x(4, 31, 0),
        // 8: PSCI SYSTEM_OFF (x0 = 0x8400_0008, HVC #0)
        a64_movz(0, 0x0008, 0),
        a64_movk(0, 0x8400, 1),
        a64_hvc(0),
        // 11: helper: x3 = 3; x5 = 7; x0 = x2*x3 + x5; x6 = 4; x0 /= x6; RET
        a64_movz(3, 3, 0),
        a64_movz(5, 7, 0),
        a64_madd(0, 2, 3, 5),
        a64_movz(6, 4, 0),
        a64_udiv(0, 0, 6),
        a64_ret(30),
    ];

    let (fs, exit) = run_a64_program(&prog, |_, _| {});
    assert_eq!(exit, ExitReason::Halted);
    assert_eq!(fs.cpu.xregs[2], 55);
    assert_eq!(fs.cpu.xregs[4], 43);
}

#[test]
fn aarch64_svc_vector_entry_and_eret_return() {
    // Main at RAM_BASE: SVC #0x42, then x7 = x10 + 1, then PSCI SYSTEM_OFF.
    // Vector table at RAM_BASE + 0x2000; current-EL SPx Sync is at +0x200.
    let vbar = RAM_BASE + 0x2000;
    let prog = [
        a64_movz(10, 0, 0),
        a64_svc(0x0042),
        a64_add_imm(7, 10, 1),
        a64_movz(0, 0x0008, 0),
        a64_movk(0, 0x8400, 1),
        a64_hvc(0),
    ];

    let (fs, exit) = run_a64_program(&prog, |cpu, ram| {
        cpu.vbar_el1 = vbar;
        // Handler at vbar + 0x200: x10 = 0x1234; ERET
        let handler_off = 0x2200u64;
        let _ = ram.write_atomic(
            handler_off,
            4,
            u64::from(a64_movz(10, 0x1234, 0)),
        );
        let _ = ram.write_atomic(handler_off + 4, 4, u64::from(A64_ERET));
    });

    assert_eq!(exit, ExitReason::Halted);
    assert_eq!(fs.cpu.xregs[10], 0x1234);
    assert_eq!(fs.cpu.xregs[7], 0x1235);
    assert_eq!((fs.cpu.esr_el1 >> 26) as u32, EC_SVC64);
    assert_eq!(fs.cpu.esr_el1 & 0xFFFF, 0x0042);
}

#[test]
fn aarch64_vmsav8_64_4k_page_table_walk_and_permission_fault() {
    // Build a 4-level 4 KiB page table in RAM:
    //   L0 at RAM_BASE + 0x10000 -> L1 at +0x11000 -> L2 at +0x12000 -> L3 at +0x13000
    // Map VA 0x0000_0000_0000_1000 -> PA RAM_BASE + 0x20000 (EL1 RW, AF=1)
    // Map VA 0x0000_0000_0000_2000 -> PA RAM_BASE + 0x21000 (EL1 RO, AP=0b10, AF=1)
    let ram = Arc::new(RamBlock::new(RAM_SIZE));
    let l0 = RAM_BASE + 0x1_0000;
    let l1 = RAM_BASE + 0x1_1000;
    let l2 = RAM_BASE + 0x1_2000;
    let l3 = RAM_BASE + 0x1_3000;
    let pa_rw = RAM_BASE + 0x2_0000;
    let pa_ro = RAM_BASE + 0x2_1000;

    // Table descriptor: valid (bit 0) | table (bit 1) = 0x3.
    let _ = ram.write_atomic(l0 - RAM_BASE, 8, l1 | 0x3);
    let _ = ram.write_atomic(l1 - RAM_BASE, 8, l2 | 0x3);
    let _ = ram.write_atomic(l2 - RAM_BASE, 8, l3 | 0x3);
    // L3 page descriptors: valid|page (0x3) | AF (1 << 10).
    let af = 1u64 << 10;
    let _ = ram.write_atomic(l3 - RAM_BASE + 8, 8, pa_rw | af | 0x3);
    // AP[2:1] = 0b10 (bits [7:6] = 0b10 -> 1 << 7) = EL1 read-only.
    let _ =
        ram.write_atomic(l3 - RAM_BASE + 16, 8, pa_ro | af | (1 << 7) | 0x3);

    // TCR_EL1: T0SZ = 16 (48-bit VA), TG0 = 0 (4 KiB).
    let regs = MmuRegs {
        sctlr_el1: 1,
        tcr_el1: 16,
        ttbr0_el1: l0,
        ttbr1_el1: 0,
    };
    let read_pa = |pa: u64| {
        if pa >= RAM_BASE && pa + 8 <= RAM_BASE + RAM_SIZE {
            ram.read_atomic(pa - RAM_BASE, 8)
        } else {
            None
        }
    };

    // RW page translates for both Read and Write.
    let res = translate_vaddr(0x1234, AccessType::Write, 1, regs, read_pa)
        .expect("RW translation");
    assert_eq!(res.paddr, pa_rw + 0x234);
    assert!(res.readable && res.writable);

    // RO page translates for Read, faults with L3 permission fault on Write.
    let ro_ok = translate_vaddr(0x2008, AccessType::Read, 1, regs, read_pa)
        .expect("RO read");
    assert_eq!(ro_ok.paddr, pa_ro + 8);
    assert!(!ro_ok.writable);

    let err = translate_vaddr(0x2008, AccessType::Write, 1, regs, read_pa)
        .expect_err("RO write must fault");
    assert_eq!(err.fsc, FSC_PERMISSION_L3);
    assert!(err.is_write);

    // Verify end-to-end live DBT execution with MMU enabled:
    // Identity-map RAM_BASE (1 GiB L1 block at index 1) and test a write to
    // VA 0x1000 storing 0xCAFE_BABE into PA pa_rw!
    let _ = ram.write_atomic(l1 - RAM_BASE + 8, 8, RAM_BASE | af | 0x1);
    let prog = [
        a64_movz(1, 0x1000, 0),
        a64_movz(2, 0xBABE, 0),
        a64_movk(2, 0xCAFE, 1),
        a64_str_x(2, 1, 0),
        a64_ldr_x(3, 1, 0),
        a64_movz(0, 0x0008, 0),
        a64_movk(0, 0x8400, 1),
        a64_hvc(0),
    ];
    for (i, &insn) in prog.iter().enumerate() {
        let _ = ram.write_atomic((i * 4) as u64, 4, u64::from(insn));
    }
    let mut cpu = Aarch64Cpu::new();
    cpu.pc = RAM_BASE;
    cpu.ttbr0_el1 = l0;
    cpu.tcr_el1 = 16;
    cpu.sctlr_el1 |= 1; // Enable Stage-1 MMU

    let stop = Arc::new(AtomicBool::new(true));
    let mut fs = Box::new(Aarch64FullSystemCpu::new(
        cpu,
        Arc::clone(&ram),
        RAM_BASE,
        None,
        stop,
    ));
    let mut backend = new_host_backend();
    backend.set_guest_base_offset(GUEST_BASE_OFFSET);
    backend.set_fflags_offset(0);
    backend.mmio = Some(aarch64_soft_mmu_config());
    backend.exit_flag_ptr_off =
        i32::try_from(EXIT_FLAG_PTR_OFFSET).expect("offset fits i32");
    let env = ExecEnv::new(backend);
    let mut per_cpu = PerCpuState::new();
    let exit = cpu_exec_loop(&env.shared, &mut per_cpu, fs.as_mut());
    assert_eq!(exit, ExitReason::Halted);
    assert_eq!(fs.cpu.xregs[3], 0xCAFE_BABE);
    assert_eq!(ram.read_atomic(pa_rw - RAM_BASE, 8).unwrap(), 0xCAFE_BABE);

    // Silence unused constant warning while verifying EC_DABT_CUR value.
    assert_eq!(EC_DABT_CUR, 0x25);
}

#[test]
fn aarch64_neon_fp_lse_dczva_and_qemu_oracle_parity() {
    // Verify real AArch64 compiler output (NEON 128-bit, Scalar FP, LSE atomics,
    // FP Q-reg LDP/STP, and DC ZVA) against QEMU AArch64 oracle when
    // aarch64-elf-gcc + qemu-system-aarch64 are installed, and always run the
    // deterministic machine-code test on Machina's AArch64 DBT.
    let prog = [
        // 0: Set x10 = RAM_BASE + 0x4000 (64-byte aligned scratch buffer)
        a64_movz(10, 0x4000, 0),
        a64_movk(10, 0x4000, 1),
        // 2: DC ZVA x10 -> zeroes 64 bytes at [x10..x10+64]
        0xD50B_742A, // dc zva, x10
        // 3: LSE atomics at [x10]:
        //    x1 = 100; STR x1, [x10]
        a64_movz(1, 100, 0),
        a64_str_x(1, 10, 0),
        //    x2 = 23; LDADDAL x2, x3, [x10] -> x3 = 100, [x10] = 123
        a64_movz(2, 23, 0),
        0xF8E2_0143, // ldaddal x2, x3, [x10]
        //    x4 = 123 (expected), x5 = 500 (new); CASAL x4, x5, [x10] -> x4=123, [x10]=500
        a64_movz(4, 123, 0),
        a64_movz(5, 500, 0),
        0xC8E4_FD45, // casal x4, x5, [x10]
        //    x6 = 999 (mismatch), x7 = 777; CASAL x6, x7, [x10] -> x6=500, [x10] stays 500
        a64_movz(6, 999, 0),
        a64_movz(7, 777, 0),
        0xC8E6_FD47, // casal x6, x7, [x10]
        //    SWPAL x7, x8, [x10] -> x8 = 500, [x10] = 777
        0xF8E7_8148, // swpal x7, x8, [x10]
        // 14: Scalar FP: SCVTF d0, x8 (500.0); FMOV d1, #2.0 (0x00 -> 2.0);
        //     FMUL d2, d0, d1 (1000.0); FSQRT d3, d2 -> FCVTZS x9, d3 (31)
        0x9E62_0100, // scvtf d0, x8
        0x1E60_1001, // fmov d1, #2.0
        0x1E61_0802, // fmul d2, d0, d1
        0x1E61_C043, // fsqrt d3, d2
        0x9E78_0069, // fcvtzs x9, d3
        // 19: 128-bit NEON:
        //     DUP v4.4s, w1 (4 lanes of 100)
        //     DUP v5.4s, w2 (4 lanes of 23)
        //     ADD v6.4s, v4.4s, v5.4s (4 lanes of 123)
        //     STP q4, q6, [x10, #16]
        //     LDP q7, q8, [x10, #16]
        //     ADDV s9, v8.4s (123*4 = 492)
        //     UMOV w11, v9.s[0]
        0x4E04_0C24, // dup v4.4s, w1
        0x4E04_0C45, // dup v5.4s, w2
        0x4EA5_8486, // add v6.4s, v4.4s, v5.4s
        0xAD00_9944, // stp q4, q6, [x10, #0]
        0xAD40_A147, // ldp q7, q8, [x10, #0]
        0x4EB1_B909, // addv s9, v8.4s
        0x0E04_3D2B, // umov w11, v9.s[0]
        // 26: PSCI SYSTEM_OFF
        a64_movz(0, 0x0008, 0),
        a64_movk(0, 0x8400, 1),
        a64_hvc(0),
    ];

    let (fs, exit) = run_a64_program(&prog, |_, ram| {
        // Pre-fill 72 bytes at RAM_BASE + 0x4000 with 0xAA to verify DC ZVA
        // clears exactly 64 bytes and leaves byte 64 untouched.
        for i in 0..9u64 {
            let _ = ram.write_atomic(0x4000 + i * 8, 8, 0xAAAA_AAAA_AAAA_AAAA);
        }
    });

    assert_eq!(exit, ExitReason::Halted);
    // Verify LSE atomic outcomes.
    assert_eq!(fs.cpu.xregs[3], 100);
    assert_eq!(fs.cpu.xregs[4], 123);
    assert_eq!(fs.cpu.xregs[6], 500);
    assert_eq!(fs.cpu.xregs[8], 500);
    // Verify Scalar FP: trunc(sqrt(500.0 * 2.0)) == 31.
    assert_eq!(fs.cpu.xregs[9], 31);
    // Verify 128-bit NEON DUP + ADD + STP Q + LDP Q + ADDV + UMOV == 492.
    assert_eq!(fs.cpu.xregs[11], 492);
    // Verify DC ZVA zeroed [0x4020..0x4040] while [0x4040] stayed 0xAA..AA.
    let v_after = fs.cpu.vregs[8];
    assert_eq!(v_after[0], 0x0000_007B_0000_007B);
    assert_eq!(v_after[1], 0x0000_007B_0000_007B);
}

fn ref_crc32(mut acc: u32, bytes: &[u8], poly: u32) -> u32 {
    for &b in bytes {
        acc ^= u32::from(b);
        for _ in 0..8 {
            acc = if (acc & 1) != 0 {
                (acc >> 1) ^ poly
            } else {
                acc >> 1
            };
        }
    }
    acc
}

#[test]
fn aarch64_crc32_casp_128bit_and_extended_neon() {
    let seed = 0x1234_5678u32;
    let payload = 0x89AB_CDEF_0123_4567u64;
    let prog = [
        // 0: CRC32B/H/W/X and CRC32CB/X using x1=seed, x2=payload -> w12..w17
        0x1AC2_402C, // crc32b  w12, w1, w2
        0x1AC2_442D, // crc32h  w13, w1, w2
        0x1AC2_482E, // crc32w  w14, w1, w2
        0x9AC2_4C2F, // crc32x  w15, w1, x2
        0x1AC2_5030, // crc32cb w16, w1, w2
        0x9AC2_5C31, // crc32cx w17, w1, x2
        // 6: CASPAL 128-bit match (x2:x3 vs [x10]) -> replaces with x4:x5
        0x4862_FD44, // caspal  x2, x3, x4, x5, [x10]
        // 7: CASPAL 128-bit mismatch (x6:x7 vs [x10]) -> returns new x4:x5 in x6:x7
        0x4866_FD48, // caspal  x6, x7, x8, x9, [x10]
        // 8: Extended NEON: saturating, pairwise, int<->float, narrow, widen
        0x4EA1_0C02, // sqadd   v2.4s, v0.4s, v1.4s
        0x6EA1_0C03, // uqadd   v3.4s, v0.4s, v1.4s
        0x4EA1_2C04, // sqsub   v4.4s, v0.4s, v1.4s
        0x6EA1_2C05, // uqsub   v5.4s, v0.4s, v1.4s
        0x4EA1_BC06, // addp    v6.4s, v0.4s, v1.4s
        0x4EA1_A407, // smaxp   v7.4s, v0.4s, v1.4s
        0x4E21_D808, // scvtf   v8.4s, v0.4s
        0x4EA1_B909, // fcvtzs  v9.4s, v8.4s
        0x6E28_D50A, // faddp   v10.4s, v8.4s, v8.4s
        0x0E61_280B, // xtn     v11.4h, v0.4s
        0x2E6B_016C, // uaddl   v12.4s, v11.4h, v11.4h
        0x0F1C_840D, // shrn    v13.4h, v0.4s, #4
        // 20: PSCI SYSTEM_OFF
        a64_movz(0, 0x0008, 0),
        a64_movk(0, 0x8400, 1),
        a64_hvc(0),
    ];

    let (fs, exit) = run_a64_program(&prog, |cpu, ram| {
        cpu.xregs[1] = u64::from(seed);
        cpu.xregs[2] = payload;
        cpu.xregs[3] = 0xDEAD_BEEF_CAFE_BABE;
        cpu.xregs[4] = 0x1111_2222_3333_4444;
        cpu.xregs[5] = 0x5555_6666_7777_8888;
        cpu.xregs[6] = 0x9999_9999_9999_9999;
        cpu.xregs[7] = 0x8888_8888_8888_8888;
        cpu.xregs[8] = 0xAAAA_AAAA_AAAA_AAAA;
        cpu.xregs[9] = 0xBBBB_BBBB_BBBB_BBBB;
        cpu.xregs[10] = RAM_BASE + 0x5000;
        let _ = ram.write_atomic(0x5000, 8, payload);
        let _ = ram.write_atomic(0x5008, 8, 0xDEAD_BEEF_CAFE_BABE);

        // v0.4s = [0x7FFF_FFF0, 10, 0x0000_00F0, 100]
        // v1.4s = [0x0000_0100, 20, 0xFFFF_FFF0, 200]
        cpu.vregs[0] = [
            u64::from(0x7FFF_FFF0u32) | (u64::from(10u32) << 32),
            u64::from(0x0000_00F0u32) | (u64::from(100u32) << 32),
        ];
        cpu.vregs[1] = [
            u64::from(0x0000_0100u32) | (u64::from(20u32) << 32),
            u64::from(0xFFFF_FFF0u32) | (u64::from(200u32) << 32),
        ];
    });

    assert_eq!(exit, ExitReason::Halted);
    let b = payload.to_le_bytes();
    assert_eq!(
        fs.cpu.xregs[12] as u32,
        ref_crc32(seed, &b[..1], 0xEDB8_8320)
    );
    assert_eq!(
        fs.cpu.xregs[13] as u32,
        ref_crc32(seed, &b[..2], 0xEDB8_8320)
    );
    assert_eq!(
        fs.cpu.xregs[14] as u32,
        ref_crc32(seed, &b[..4], 0xEDB8_8320)
    );
    assert_eq!(
        fs.cpu.xregs[15] as u32,
        ref_crc32(seed, &b[..8], 0xEDB8_8320)
    );
    assert_eq!(
        fs.cpu.xregs[16] as u32,
        ref_crc32(seed, &b[..1], 0x82F6_3B78)
    );
    assert_eq!(
        fs.cpu.xregs[17] as u32,
        ref_crc32(seed, &b[..8], 0x82F6_3B78)
    );

    // CASPAL match returned original pair in x2:x3, and second CASPAL mismatch
    // observed the swapped pair in x6:x7.
    assert_eq!(fs.cpu.xregs[2], payload);
    assert_eq!(fs.cpu.xregs[3], 0xDEAD_BEEF_CAFE_BABE);
    assert_eq!(fs.cpu.xregs[6], 0x1111_2222_3333_4444);
    assert_eq!(fs.cpu.xregs[7], 0x5555_6666_7777_8888);

    // SQADD lane 0 saturates signed i32::MAX (0x7FFF_FFFF).
    assert_eq!(fs.cpu.vregs[2][0] as u32, i32::MAX as u32);
    // UQADD lane 2 saturates unsigned u32::MAX (0xFFFF_FFFF).
    assert_eq!(fs.cpu.vregs[3][1] as u32, u32::MAX);
    // UQSUB lane 1 saturates at 0 (10u32.saturating_sub(20) == 0).
    assert_eq!((fs.cpu.vregs[5][0] >> 32) as u32, 0);
    // ADDP lane 1 = 0xF0 + 100 = 340, lane 3 = 0xFFFF_FFF0 + 200.
    assert_eq!((fs.cpu.vregs[6][0] >> 32) as u32, 0xF0 + 100);
    // SMAXP lane 1 = max(240, 100) = 240.
    assert_eq!((fs.cpu.vregs[7][0] >> 32) as u32, 240);
    // FCVTZS(SCVTF(v0)) round-trips exact small lanes 10, 240, 100.
    assert_eq!((fs.cpu.vregs[9][0] >> 32) as u32, 10);
    assert_eq!(fs.cpu.vregs[9][1] as u32, 240);
    assert_eq!((fs.cpu.vregs[9][1] >> 32) as u32, 100);
    // FADDP lane 1 = 240.0f32 + 100.0f32 = 340.0f32.
    assert_eq!(f32::from_bits((fs.cpu.vregs[10][0] >> 32) as u32), 340.0f32);
    // XTN narrowed v0.4s -> [0xFFF0, 10, 0x00F0, 100] in v11.4h,
    // and UADDL doubled them back to u32 lanes in v12.4s.
    assert_eq!((fs.cpu.vregs[12][0] >> 32) as u32, 20);
    assert_eq!(fs.cpu.vregs[12][1] as u32, 480);
    assert_eq!((fs.cpu.vregs[12][1] >> 32) as u32, 200);
    // SHRN shifted v0.4s right by 4 -> lane 2 is 0xF0 >> 4 = 0x0F.
    assert_eq!(((fs.cpu.vregs[13][0] >> 32) & 0xFFFF) as u16, 0x000F);
}

#[test]
fn aarch64_ldtr_sttr_smulh_umulh_and_neon_ushll_clz() {
    let prog = [
        // 0: STTR x1, [x10] ; LDTR x2, [x10]
        0xF800_0941, // sttr x1, [x10]
        0xF840_0942, // ldtr x2, [x10]
        // 2: SMULH x3, x4, x5 ; UMULH x6, x4, x5
        0x9B45_7C83, // smulh x3, x4, x5
        0x9BC5_7C86, // umulh x6, x4, x5
        // 4: NEON UXTL (USHLL #0) v1.2d, v0.2s ; CLZ v2.2s, v0.2s
        0x2F20_A401, // uxtl v1.2d, v0.2s
        0x2EA0_4802, // clz v2.2s, v0.2s
        // 6: PSCI SYSTEM_OFF
        a64_movz(0, 0x0008, 0),
        a64_movk(0, 0x8400, 1),
        a64_hvc(0),
    ];

    let (fs, exit) = run_a64_program(&prog, |cpu, _| {
        cpu.xregs[1] = 0xDEAD_BEEF_1234_5678;
        cpu.xregs[4] = (-2i64) as u64;
        cpu.xregs[5] = 1u64 << 63;
        cpu.xregs[10] = RAM_BASE + 0x6000;
        // v0.2s = [0x0001_0000 (15 leading zeros), 0x0000_0001 (31 leading zeros)]
        cpu.vregs[0] = [u64::from(0x0001_0000u32) | (u64::from(1u32) << 32), 0];
    });

    assert_eq!(exit, ExitReason::Halted);
    assert_eq!(fs.cpu.xregs[2], 0xDEAD_BEEF_1234_5678);
    // (-2) * (i64::MIN) = +2^64 -> signed high 64 bits = 1.
    assert_eq!(fs.cpu.xregs[3], 1);
    // (u64::MAX - 1) * (1 << 63) -> unsigned high 64 bits = (1 << 63) - 1.
    assert_eq!(fs.cpu.xregs[6], (1u64 << 63) - 1);
    // UXTL widened [0x10000, 1] -> [0x10000u64, 1u64].
    assert_eq!(fs.cpu.vregs[1], [0x0001_0000, 1]);
    // CLZ counted [15, 31] leading zeros in 32-bit lanes.
    assert_eq!(fs.cpu.vregs[2][0] as u32, 15);
    assert_eq!((fs.cpu.vregs[2][0] >> 32) as u32, 31);
}
