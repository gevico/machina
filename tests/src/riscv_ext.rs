//! Comprehensive regression tests for RISC-V Round 6A extensions:
//! Zicond, Zcb, Zimop/Zcmop, Zawrs, Svinval, Zicbom/Zicboz, Zabha, Zacas,
//! Zfa, Zfbfmin, Zfhmin, Zbkc, Zkne/Zknd, Zknh, Zksed, Zksh, Zkr, Sstc,
//! Smepmp, Smstateen, Sscofpmf, Sv57, Svade/Svadu, Smaia/Ssaia, and
//! shared LR/SC reservation invalidation.

use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::Arc;

use machina_accel::code_buffer::CodeBuffer;
use machina_accel::exec::consistency::AtomicTbLock;
use machina_accel::ir::tb::EXCP_UNDEF;
use machina_accel::ir::Context;
use machina_accel::new_host_backend;
use machina_accel::translate::translate_and_execute;
use machina_accel::HostCodeGen;
use machina_core::address::GPA;
use machina_core::cpu::GuestCpu;
use machina_core::wfi::WfiWaker;
use machina_guest_riscv::riscv::cpu::RiscvCpu;
use machina_guest_riscv::riscv::cpu_model::RiscvCpuModel;
use machina_guest_riscv::riscv::crypto;
use machina_guest_riscv::riscv::csr::{
    PrivLevel, CSR_MENVCFG, CSR_MHPMCOUNTER3, CSR_MHPMEVENT3, CSR_MIDELEG,
    CSR_MIE, CSR_MIREG, CSR_MISA, CSR_MISELECT, CSR_MSECCFG, CSR_MSTATEEN0,
    CSR_MTOPI, CSR_PMPADDR0, CSR_PMPCFG0, CSR_SATP, CSR_SCOUNTOVF, CSR_SEED,
    CSR_SENVCFG, CSR_SIREG, CSR_SISELECT, CSR_SSTATEEN0, CSR_STIMECMP,
    CSR_STOPI, MENVCFG_ADUE, MENVCFG_CBCFE, MENVCFG_CBIE_SHIFT, MENVCFG_CBZE,
    MENVCFG_STCE, MSECCFG_MML, MSECCFG_MMWP, MSECCFG_RLB, MSECCFG_SSEED,
    MSECCFG_USEED, MSTATEEN_ENVCFG, MSTATEEN_SE0,
};
use machina_guest_riscv::riscv::exception::Exception;
use machina_guest_riscv::riscv::ext::{MisaExt, RiscvCfg};
use machina_guest_riscv::riscv::mmu::{AccessType, Mmu};
use machina_guest_riscv::riscv::pmp::Pmp;
use machina_guest_riscv::riscv::{RiscvDisasContext, RiscvTranslator};
use machina_guest_riscv::translator_loop;
use machina_memory::address_space::AddressSpace;
use machina_memory::ram::RamBlock;
use machina_memory::region::MemoryRegion;
use machina_system::cpus::{
    machina_amo_op, machina_amocas_op, machina_cbo_op, machina_csr_op,
    machina_lr_op, machina_sc_op, FullSystemCpu,
};

// ── Encoding helpers ──────────────────────────────────────────

fn rv_r(f7: u32, rs2: u32, rs1: u32, f3: u32, rd: u32, op: u32) -> u32 {
    (f7 << 25) | (rs2 << 20) | (rs1 << 15) | (f3 << 12) | (rd << 7) | op
}

fn rv_i(imm: u32, rs1: u32, f3: u32, rd: u32, op: u32) -> u32 {
    ((imm & 0xfff) << 20) | (rs1 << 15) | (f3 << 12) | (rd << 7) | op
}

fn rv_atom(
    f5: u32,
    aq: u32,
    rl: u32,
    rs2: u32,
    rs1: u32,
    f3: u32,
    rd: u32,
) -> u32 {
    (f5 << 27)
        | ((aq & 1) << 26)
        | ((rl & 1) << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (f3 << 12)
        | (rd << 7)
        | 0b0101111
}

/// Execute raw instruction bytes on a user-mode `RiscvCpu` with `cfg`.
fn run_bytes(cpu: &mut RiscvCpu, cfg: RiscvCfg, code: &[u8]) -> usize {
    use machina_memory::ram::{GuestCodeView, RamBlock};
    let mut mem = vec![0u8; 8192];
    mem[..code.len()].copy_from_slice(code);
    // Pad trailing instructions with `ebreak` so TB stops cleanly.
    let end = code.len();
    mem[end..end + 4].copy_from_slice(&0x0010_0073u32.to_le_bytes());

    let block = Arc::new(RamBlock::new(mem.len() as u64));
    assert!(block.write_bytes(0, &mem));
    cpu.set_ram(Arc::clone(&block), 0);
    cpu.pc = 0;

    let mut backend = new_host_backend();
    let mut buf = CodeBuffer::new(4096).unwrap();
    backend.emit_prologue(&mut buf);
    backend.emit_epilogue(&mut buf);

    let mut ir = Context::new();
    backend.init_context(&mut ir);
    let mut disas =
        RiscvDisasContext::new(0, GuestCodeView::from_ram(block, 0), cfg);
    translator_loop::<RiscvTranslator>(&mut disas, &mut ir);

    let env_ptr = cpu as *mut RiscvCpu as *mut u8;
    unsafe { translate_and_execute(&mut ir, &mut backend, &mut buf, env_ptr) }
}

fn empty_aspace() -> Arc<AddressSpace> {
    Arc::new(AddressSpace::new(MemoryRegion::container("root", u64::MAX)))
}

fn make_fs_cpu(ram: Arc<RamBlock>, ram_base: u64) -> FullSystemCpu {
    FullSystemCpu::new(
        RiscvCpu::new_with_model(RiscvCpuModel::MaxRv64),
        ram,
        ram_base,
        Arc::new(AtomicU64::new(0)),
        Arc::new(WfiWaker::new()),
        Some(empty_aspace()),
        Arc::new(AtomicBool::new(true)),
    )
}

fn read_ram_u64(ram: &RamBlock, off: u64) -> u64 {
    let mut bytes = [0u8; 8];
    assert!(ram.read_bytes(off, &mut bytes));
    u64::from_le_bytes(bytes)
}

fn run_insns32(cpu: &mut RiscvCpu, cfg: RiscvCfg, insns: &[u32]) -> usize {
    let mut bytes = Vec::with_capacity(insns.len() * 4);
    for &i in insns {
        bytes.extend_from_slice(&i.to_le_bytes());
    }
    run_bytes(cpu, cfg, &bytes)
}

fn run_insns16(cpu: &mut RiscvCpu, cfg: RiscvCfg, insns: &[u16]) -> usize {
    let mut bytes = Vec::with_capacity(insns.len() * 2);
    for &i in insns {
        bytes.extend_from_slice(&i.to_le_bytes());
    }
    run_bytes(cpu, cfg, &bytes)
}

fn nanbox_f32(bits: u32) -> u64 {
    0xffff_ffff_0000_0000u64 | u64::from(bits)
}

fn nanbox_f16(bits: u16) -> u64 {
    0xffff_ffff_ffff_0000u64 | u64::from(bits)
}

// ── M0: Unified ISA Extension Table & Profiles ────────────────

#[test]
fn test_isa_table_profiles_and_misa() {
    let s_gc = RiscvCfg::RV64GC.isa_string();
    assert!(s_gc.starts_with("rv64imafdc_"));
    assert!(s_gc.contains("_zicsr_"));
    assert!(!s_gc.contains("_zicond"));

    let s_rva22 = RiscvCfg::RVA22U64.isa_string();
    assert!(s_rva22.contains("_zicbom_"));
    assert!(s_rva22.contains("_zicboz_"));
    assert!(s_rva22.contains("_zfhmin_"));
    assert!(s_rva22.contains("_sstc_"));
    assert!(s_rva22.contains("_svade_"));
    assert!(s_rva22.contains("_svadu_"));

    let s_max = RiscvCfg::MAX_RV64.isa_string();
    for ext in [
        "_zicond",
        "_zcb",
        "_zimop",
        "_zcmop",
        "_zawrs",
        "_zacas",
        "_zabha",
        "_zfa",
        "_zfbfmin",
        "_zknd",
        "_zkne",
        "_zknh",
        "_zksed",
        "_zksh",
        "_zkr",
        "_smepmp",
        "_smstateen",
        "_smaia",
        "_ssaia",
    ] {
        assert!(s_max.contains(ext), "MAX_RV64 missing {ext}: {s_max}");
    }

    let max_cpu = RiscvCpu::new_with_model(RiscvCpuModel::MaxRv64);
    let misa = max_cpu.csr_read(CSR_MISA);
    assert_eq!(misa >> 62, 2); // RV64
    assert_ne!(misa & u64::from(MisaExt::B.bits()), 0);
    assert_eq!(max_cpu.profile().max_satp_mode, 10);
}

// ── M2: Zicond ────────────────────────────────────────────────

#[test]
fn test_zicond_czero_eqz_and_nez() {
    let cfg = RiscvCfg {
        ext_zicond: true,
        ..RiscvCfg::RV64I_MIN
    };
    let czero_eqz = rv_r(0b0000111, 2, 1, 0b101, 3, 0b0110011);
    let czero_nez = rv_r(0b0000111, 2, 1, 0b111, 4, 0b0110011);

    let mut cpu = RiscvCpu::new();
    cpu.gpr[1] = 0x1234_5678_9abc_def0;
    cpu.gpr[2] = 0;
    run_insns32(&mut cpu, cfg, &[czero_eqz, czero_nez]);
    assert_eq!(cpu.gpr[3], 0);
    assert_eq!(cpu.gpr[4], 0x1234_5678_9abc_def0);

    cpu.gpr[2] = 42;
    run_insns32(&mut cpu, cfg, &[czero_eqz, czero_nez]);
    assert_eq!(cpu.gpr[3], 0x1234_5678_9abc_def0);
    assert_eq!(cpu.gpr[4], 0);

    // Rejected when disabled.
    let exit = run_insns32(&mut cpu, RiscvCfg::RV64I_MIN, &[czero_eqz]);
    assert_eq!(exit, EXCP_UNDEF as usize);
}

// ── M2: Zcb + Zcmop + Zimop + Zawrs + Svinval ─────────────────

#[test]
fn test_zcb_unary_mul_and_mem() {
    let cfg = RiscvCfg {
        misa: MisaExt::I.union(MisaExt::M).union(MisaExt::C),
        ext_zcb: true,
        ext_zba: true,
        ext_zbb: true,
        ..RiscvCfg::RV64I_MIN
    };
    // rd' = 0 => x8, rs2' = 1 => x9.
    let c_zext_b: u16 = 0b100_111_000_11_000_01;
    let c_sext_b: u16 = 0b100_111_000_11_001_01;
    let c_zext_h: u16 = 0b100_111_000_11_010_01;
    let c_sext_h: u16 = 0b100_111_000_11_011_01;
    let c_zext_w: u16 = 0b100_111_000_11_100_01;
    let c_not: u16 = 0b100_111_000_11_101_01;
    let c_mul: u16 = 0b100_111_000_10_001_01; // x8 = x8 * x9

    let mut cpu = RiscvCpu::new();
    cpu.gpr[8] = 0xffff_ffff_ffff_ff80;
    run_insns16(&mut cpu, cfg, &[c_zext_b]);
    assert_eq!(cpu.gpr[8], 0x80);

    cpu.gpr[8] = 0x0000_0000_0000_0080;
    run_insns16(&mut cpu, cfg, &[c_sext_b]);
    assert_eq!(cpu.gpr[8], 0xffff_ffff_ffff_ff80);

    cpu.gpr[8] = 0xffff_ffff_ffff_8001;
    run_insns16(&mut cpu, cfg, &[c_zext_h]);
    assert_eq!(cpu.gpr[8], 0x8001);

    cpu.gpr[8] = 0x8001;
    run_insns16(&mut cpu, cfg, &[c_sext_h]);
    assert_eq!(cpu.gpr[8], 0xffff_ffff_ffff_8001);

    cpu.gpr[8] = 0xffff_ffff_dead_beef;
    run_insns16(&mut cpu, cfg, &[c_zext_w]);
    assert_eq!(cpu.gpr[8], 0xdead_beef);

    cpu.gpr[8] = 0x0f0f_0f0f_0f0f_0f0f;
    run_insns16(&mut cpu, cfg, &[c_not]);
    assert_eq!(cpu.gpr[8], !0x0f0f_0f0f_0f0f_0f0fu64);

    cpu.gpr[8] = 7;
    cpu.gpr[9] = 9;
    run_insns16(&mut cpu, cfg, &[c_mul]);
    assert_eq!(cpu.gpr[8], 63);

    // Zcb memory ops: c.sb / c.lbu / c.sh / c.lh / c.lhu with uimm=2.
    // c.sb x9, 3(x8): bit6=1 (uimm[0]), bit5=1 (uimm[1]).
    let c_sb_3: u16 = 0b100_010_000_11_001_00;
    let c_lbu_3: u16 = 0b100_000_000_11_010_00; // -> x10
                                                // c.sh x9, 2(x8): bit6=0, bit5=1 (uimm[1]).
    let c_sh_2: u16 = 0b100_011_000_01_001_00;
    let c_lh_2: u16 = 0b100_001_000_11_011_00; // -> x11
    let c_lhu_2: u16 = 0b100_001_000_01_100_00; // -> x12

    cpu.gpr[8] = 0x1000;
    cpu.gpr[9] = 0x80a5;
    run_insns16(&mut cpu, cfg, &[c_sh_2, c_lh_2, c_lhu_2, c_sb_3, c_lbu_3]);
    assert_eq!(cpu.gpr[10], 0xa5);
    assert_eq!(cpu.gpr[11], 0xffff_ffff_ffff_80a5);
    assert_eq!(cpu.gpr[12], 0x80a5);

    // Rejected when Zcb is off.
    let no_zcb = RiscvCfg {
        ext_zcb: false,
        ..cfg
    };
    let exit = run_insns16(&mut cpu, no_zcb, &[c_zext_b]);
    assert_eq!(exit, EXCP_UNDEF as usize);
}

#[test]
fn test_zimop_zcmop_zawrs_svinval() {
    let cfg = RiscvCfg {
        misa: MisaExt::I.union(MisaExt::C),
        ext_zimop: true,
        ext_zcmop: true,
        ext_zawrs: true,
        ext_svinval: true,
        ..RiscvCfg::RV64I_MIN
    };
    // mop.r.0 x5, x1 (writes 0 to x5)
    let mop_r_0: u32 = 0b1_0_00_00_0111_00_00001_100_00101_1110011;
    // mop.rr.0 x6, x1, x2 (writes 0 to x6)
    let mop_rr_0: u32 = 0b1_0_00_00_1_00010_00001_100_00110_1110011;
    let wrs_nto: u32 = 0x00d0_0073;
    let wrs_sto: u32 = 0x01d0_0073;
    let sfence_w_inval: u32 = 0x1800_0073;
    let sfence_inval_ir: u32 = 0x1810_0073;

    let mut cpu = RiscvCpu::new();
    cpu.gpr[5] = 0xdead;
    cpu.gpr[6] = 0xbeef;
    run_insns32(
        &mut cpu,
        cfg,
        &[
            mop_r_0,
            mop_rr_0,
            wrs_nto,
            wrs_sto,
            sfence_w_inval,
            sfence_inval_ir,
        ],
    );
    assert_eq!(cpu.gpr[5], 0);
    assert_eq!(cpu.gpr[6], 0);

    // c.mop.1 (011 0 00001 00000 01 = 0x6081) succeeds; reserved 0x6881 fails.
    let c_mop_1: u16 = 0x6081;
    let c_mop_reserved: u16 = 0x6881;
    let exit = run_insns16(&mut cpu, cfg, &[c_mop_1]);
    assert_ne!(exit, EXCP_UNDEF as usize);
    let exit_bad = run_insns16(&mut cpu, cfg, &[c_mop_reserved]);
    assert_eq!(exit_bad, EXCP_UNDEF as usize);

    // Svinval sfence.w.inval / sfence.inval.ir trap in U-mode.
    cpu.set_priv(PrivLevel::User);
    assert_eq!(
        run_insns32(&mut cpu, cfg, &[sfence_w_inval]),
        EXCP_UNDEF as usize
    );
    assert_eq!(
        run_insns32(&mut cpu, cfg, &[sfence_inval_ir]),
        EXCP_UNDEF as usize
    );
    cpu.set_priv(PrivLevel::Machine);

    // Rejected when disabled.
    let exit = run_insns16(
        &mut cpu,
        RiscvCfg {
            ext_zcmop: false,
            ..cfg
        },
        &[c_mop_1],
    );
    assert_eq!(exit, EXCP_UNDEF as usize);
}

// ── M2: Zabha & Zacas ─────────────────────────────────────────

#[test]
fn test_zabha_byte_and_halfword_amos() {
    let cfg = RiscvCfg {
        misa: MisaExt::I.union(MisaExt::A),
        ext_zabha: true,
        ..RiscvCfg::RV64I_MIN
    };
    let ram = Arc::new(RamBlock::new(4096));
    let mut fs_cpu = make_fs_cpu(Arc::clone(&ram), 0x1000);

    // Seed byte at 0x1040 = 0xfe (-2i8), halfword at 0x1042 = 0x8001 (-32767i16).
    assert!(ram.write_bytes(0x40, &[0xfe]));
    assert!(ram.write_bytes(0x42, &0x8001u16.to_le_bytes()));

    // amoadd.b +5 on 0xfe -> 0x03, returns sign-extended -2.
    assert_eq!(machina_amo_op(&mut fs_cpu, 0x1040, 5, 1, 1), 0);
    assert_eq!(fs_cpu.cpu.helper_result as i64, -2);
    let mut b = [0u8; 1];
    assert!(ram.read_bytes(0x40, &mut b));
    assert_eq!(b[0], 0x03);

    // amomin.h with 0x7fff on -32767 -> stays -32767; returns -32767.
    assert_eq!(machina_amo_op(&mut fs_cpu, 0x1042, 0x7fff, 2, 5), 0);
    assert_eq!(fs_cpu.cpu.helper_result as i64, -32767);
    assert_eq!(ram.read_u16_le(0x42), Some(0x8001));

    // amomaxu.h with 0x9000 -> writes 0x9000.
    assert_eq!(machina_amo_op(&mut fs_cpu, 0x1042, 0x9000, 2, 8), 0);
    assert_eq!(ram.read_u16_le(0x42), Some(0x9000));

    // Misaligned halfword AMO raises StoreMisaligned (cause 6).
    assert_eq!(machina_amo_op(&mut fs_cpu, 0x1043, 1, 2, 1), 1);
    assert_eq!(fs_cpu.cpu.csr.mcause, Exception::StoreMisaligned as u64);

    // JIT path for amoadd.b.
    let amoadd_b = rv_atom(0b00000, 0, 0, 2, 1, 0b000, 3);
    let mut jcpu = RiscvCpu::new();
    jcpu.gpr[1] = 0x1000;
    jcpu.gpr[2] = 0x10;
    run_insns32(&mut jcpu, cfg, &[amoadd_b]);
    assert_eq!(jcpu.gpr[3], 0);
}

#[test]
fn test_zacas_amocas_w_d_q_and_odd_reg_rejection() {
    let cfg = RiscvCfg {
        misa: MisaExt::I.union(MisaExt::A),
        ext_zacas: true,
        ext_zabha: true,
        ..RiscvCfg::RV64I_MIN
    };
    let ram = Arc::new(RamBlock::new(4096));
    let mut fs_cpu = make_fs_cpu(Arc::clone(&ram), 0x1000);

    // 128-bit pair at 0x1080.
    assert!(ram.write_bytes(0x80, &0x1111_2222_3333_4444u64.to_le_bytes()));
    assert!(ram.write_bytes(0x88, &0x5555_6666_7777_8888u64.to_le_bytes()));

    // Mismatch on hi half: must not swap, returns old pair.
    fs_cpu.cpu.gpr[4] = 0x1111_2222_3333_4444;
    fs_cpu.cpu.gpr[5] = 0x9999_9999_9999_9999;
    fs_cpu.cpu.gpr[6] = 0xaaaa_bbbb_cccc_dddd;
    fs_cpu.cpu.gpr[7] = 0xeeee_ffff_0000_1111;
    assert_eq!(machina_amocas_op(&mut fs_cpu, 0x1080, 4, 6, 16), 0);
    assert_eq!(fs_cpu.cpu.helper_result, 0x1111_2222_3333_4444);
    assert_eq!(fs_cpu.cpu.helper_result_hi, 0x5555_6666_7777_8888);
    assert_eq!(read_ram_u64(&ram, 0x80), 0x1111_2222_3333_4444);

    // Match: swaps both halves!
    fs_cpu.cpu.gpr[5] = 0x5555_6666_7777_8888;
    assert_eq!(machina_amocas_op(&mut fs_cpu, 0x1080, 4, 6, 16), 0);
    assert_eq!(read_ram_u64(&ram, 0x80), 0xaaaa_bbbb_cccc_dddd);
    assert_eq!(read_ram_u64(&ram, 0x88), 0xeeee_ffff_0000_1111);

    // Odd rd for amocas.q must be rejected as illegal instruction.
    let amocas_q_odd = rv_atom(0b00101, 0, 0, 6, 1, 0b100, 3);
    let mut jcpu = RiscvCpu::new();
    let exit = run_insns32(&mut jcpu, cfg, &[amocas_q_odd]);
    assert_eq!(exit, EXCP_UNDEF as usize);

    // Even rd/rs2 JIT execution of amocas.q.
    let amocas_q = rv_atom(0b00101, 0, 0, 6, 1, 0b100, 4);
    jcpu.gpr[1] = 0x1000;
    jcpu.gpr[4] = 0;
    jcpu.gpr[5] = 0;
    jcpu.gpr[6] = 0x1234;
    jcpu.gpr[7] = 0x5678;
    run_insns32(&mut jcpu, cfg, &[amocas_q]);
    assert_eq!(jcpu.gpr[4], 0);
    assert_eq!(jcpu.gpr[5], 0);
}

// ── M1: Zicboz / Zicbom & Shared LR/SC Reservation Invalidation ─

#[test]
fn test_cbo_zero_and_envcfg_gating() {
    let ram = Arc::new(RamBlock::new(4096));
    assert!(ram.write_bytes(0, &vec![0xaa; 4096]));
    let mut fs_cpu = make_fs_cpu(Arc::clone(&ram), 0x1000);

    // M-mode cbo.zero at unaligned offset 0x1057 zeroes 0x1040..0x1080.
    assert_eq!(machina_cbo_op(&mut fs_cpu, 0x1057, 3), 0);
    let mut snap = vec![0u8; 4096];
    assert!(ram.read_bytes(0, &mut snap));
    assert_eq!(snap[0x3f], 0xaa);
    assert_eq!(&snap[0x40..0x80], &[0u8; 64]);
    assert_eq!(snap[0x80], 0xaa);

    // In S-mode with menvcfg.CBZE = 0 -> IllegalInstruction.
    fs_cpu.cpu.set_priv(PrivLevel::Supervisor);
    fs_cpu.cpu.csr.menvcfg = 0;
    assert_eq!(machina_cbo_op(&mut fs_cpu, 0x1057, 3), 1);
    assert_eq!(fs_cpu.cpu.csr.mcause, Exception::IllegalInstruction as u64);

    // Enable CBZE in menvcfg + open PMP -> S-mode cbo.zero succeeds.
    fs_cpu.cpu.set_priv(PrivLevel::Machine);
    fs_cpu.cpu.csr_write(
        CSR_MENVCFG,
        MENVCFG_CBZE | MENVCFG_CBCFE | (3 << MENVCFG_CBIE_SHIFT),
    );
    fs_cpu.cpu.pmp.set_addr(0, u64::MAX);
    fs_cpu.cpu.pmp.set_cfg(0, 0x1f); // NAPOT RWX
    fs_cpu.cpu.set_priv(PrivLevel::Supervisor);
    assert!(ram.write_bytes(0x80, &[0x55; 64]));
    assert_eq!(machina_cbo_op(&mut fs_cpu, 0x1085, 3), 0);
    let mut line = [0u8; 64];
    assert!(ram.read_bytes(0x80, &mut line));
    assert!(line.iter().all(|&b| b == 0));

    // Unmapped address raises StoreAccessFault with exact unaligned tval.
    fs_cpu.cpu.set_priv(PrivLevel::Machine);
    assert_eq!(machina_cbo_op(&mut fs_cpu, 0x9013, 3), 1);
    assert_eq!(fs_cpu.cpu.csr.mcause, Exception::StoreAccessFault as u64);
    assert_eq!(fs_cpu.cpu.csr.mtval, 0x9013);
}

#[test]
fn test_shared_lr_sc_reservation_invalidated_on_aba_write() {
    let lock = Arc::new(AtomicTbLock::new());
    let ram = Arc::new(RamBlock::new(4096));
    assert!(ram.write_bytes(0x100, &0x42u64.to_le_bytes()));

    let mut hart0 = make_fs_cpu(Arc::clone(&ram), 0x1000);
    hart0.set_atomic_lock(Arc::clone(&lock));

    let mut hart1 = make_fs_cpu(Arc::clone(&ram), 0x1000);
    hart1.set_atomic_lock(Arc::clone(&lock));

    // Hart 0 acquires reservation on 0x1100 (value = 0x42).
    assert_eq!(machina_lr_op(&mut hart0, 0x1100, 8), 0);
    assert_eq!(hart0.cpu.helper_result, 0x42);

    // Hart 1 performs ABA: writes 0x99 then restores 0x42 via AMO swap.
    assert_eq!(machina_amo_op(&mut hart1, 0x1100, 0x99, 8, 0), 0);
    assert_eq!(machina_amo_op(&mut hart1, 0x1100, 0x42, 8, 0), 0);

    // Hart 0's SC MUST fail (result = 1) despite memory still holding 0x42!
    assert_eq!(machina_sc_op(&mut hart0, 0x1100, 0x77, 8), 0);
    assert_eq!(hart0.cpu.helper_result, 1);
    assert_eq!(read_ram_u64(&ram, 0x100), 0x42);
}

// ── M3: Zfa, Zfbfmin, Zfhmin ──────────────────────────────────

#[test]
fn test_zfa_fli_minmaxm_round_fcvtmod_quiet_cmp() {
    let cfg = RiscvCfg::MAX_RV64;
    let mut cpu = RiscvCpu::new_with_model(RiscvCpuModel::MaxRv64);

    // fli.s f1, 0 (-1.0); fli.d f2, 29 (65536.0); fli.h f3, 29 (+Inf)
    let fli_s_0 = rv_r(0b1111000, 0b00001, 0, 0b000, 1, 0b1010011);
    let fli_d_29 = rv_r(0b1111001, 0b00001, 29, 0b000, 2, 0b1010011);
    let fli_h_29 = rv_r(0b1111010, 0b00001, 29, 0b000, 3, 0b1010011);
    run_insns32(&mut cpu, cfg, &[fli_s_0, fli_d_29, fli_h_29]);
    assert_eq!(cpu.fpr[1], nanbox_f32((-1.0f32).to_bits()));
    assert_eq!(cpu.fpr[2], (65536.0f64).to_bits());
    assert_eq!(cpu.fpr[3], nanbox_f16(0x7c00));

    // fminm.d / fmaxm.d propagate NaN (unlike fmin.d / fmax.d).
    let fminm_d = rv_r(0b0010101, 2, 1, 0b010, 4, 0b1010011);
    let fmaxm_d = rv_r(0b0010101, 2, 1, 0b011, 5, 0b1010011);
    cpu.fpr[1] = 1.0f64.to_bits();
    cpu.fpr[2] = 0x7ff8_0000_0000_0000; // qNaN
    run_insns32(&mut cpu, cfg, &[fminm_d, fmaxm_d]);
    assert_eq!(cpu.fpr[4], 0x7ff8_0000_0000_0000);
    assert_eq!(cpu.fpr[5], 0x7ff8_0000_0000_0000);

    // fround.d suppresses NX; froundnx.d sets NX.
    let fround_d = rv_r(0b0100001, 0b00100, 1, 0b000, 6, 0b1010011);
    let froundnx_d = rv_r(0b0100001, 0b00101, 1, 0b000, 7, 0b1010011);
    cpu.fpr[1] = 2.75f64.to_bits();
    cpu.fflags = 0;
    run_insns32(&mut cpu, cfg, &[fround_d]);
    assert_eq!(f64::from_bits(cpu.fpr[6]), 3.0);
    assert_eq!(cpu.fflags, 0);
    run_insns32(&mut cpu, cfg, &[froundnx_d]);
    assert_eq!(f64::from_bits(cpu.fpr[7]), 3.0);
    assert_eq!(cpu.fflags, 1); // NX

    // fcvtmod.w.d: -2147483648.0 (i32::MIN boundary, no panic!),
    // 2^32 + 1.5 -> 1 (with NV), 2^128 -> 0 (with NV), +Inf -> 0 (with NV).
    let fcvtmod = rv_r(0b1100001, 0b01000, 1, 0b001, 10, 0b1010011);
    cpu.fpr[1] = (-2_147_483_648.0f64).to_bits();
    cpu.fflags = 0;
    run_insns32(&mut cpu, cfg, &[fcvtmod]);
    assert_eq!(cpu.gpr[10] as i64, i64::from(i32::MIN));
    assert_eq!(cpu.fflags, 0);

    cpu.fpr[1] = (4_294_967_297.5f64).to_bits();
    cpu.fflags = 0;
    cpu.csr.mstatus = (cpu.csr.mstatus & !(3 << 13)) | (1 << 13); // FS=Initial
    run_insns32(&mut cpu, cfg, &[fcvtmod]);
    assert_eq!(cpu.gpr[10], 1);
    assert_ne!(cpu.fflags & (1 << 4), 0); // NV
    assert_eq!((cpu.csr.mstatus >> 13) & 3, 3); // FS=Dirty after fflags write

    cpu.fpr[1] = f64::from_bits(0x47f0_0000_0000_0000).to_bits(); // 2^128
    cpu.fflags = 0;
    run_insns32(&mut cpu, cfg, &[fcvtmod]);
    assert_eq!(cpu.gpr[10], 0);
    assert_ne!(cpu.fflags & (1 << 4), 0); // NV must be raised!

    cpu.fpr[1] = f64::INFINITY.to_bits();
    cpu.fflags = 0;
    run_insns32(&mut cpu, cfg, &[fcvtmod]);
    assert_eq!(cpu.gpr[10], 0);
    assert_ne!(cpu.fflags & (1 << 4), 0);

    // fli.h requires full Zfh (rejected under Zfhmin-only RVA22U64).
    let zfa_zfhmin = RiscvCfg {
        ext_zfa: true,
        ..RiscvCfg::RVA22U64
    };
    assert_eq!(
        run_insns32(&mut cpu, zfa_zfhmin, &[fli_h_29]),
        EXCP_UNDEF as usize
    );

    // fltq.d / fleq.d: QNaN returns 0 WITHOUT raising NV.
    let fltq_d = rv_r(0b1010001, 2, 1, 0b101, 11, 0b1010011);
    let fleq_d = rv_r(0b1010001, 2, 1, 0b100, 12, 0b1010011);
    cpu.fpr[1] = 1.0f64.to_bits();
    cpu.fpr[2] = 0x7ff8_0000_0000_0000;
    cpu.fflags = 0;
    run_insns32(&mut cpu, cfg, &[fltq_d, fleq_d]);
    assert_eq!(cpu.gpr[11], 0);
    assert_eq!(cpu.gpr[12], 0);
    assert_eq!(cpu.fflags, 0);
}

#[test]
fn test_zfbfmin_and_zfhmin_gating() {
    let cfg = RiscvCfg::MAX_RV64;
    let mut cpu = RiscvCpu::new_with_model(RiscvCpuModel::MaxRv64);
    let fcvt_bf16_s = rv_r(0b0100010, 0b01000, 1, 0b000, 2, 0b1010011);
    let fcvt_s_bf16 = rv_r(0b0100000, 0b00110, 2, 0b000, 3, 0b1010011);
    cpu.fpr[1] = nanbox_f32(1.5f32.to_bits());
    run_insns32(&mut cpu, cfg, &[fcvt_bf16_s, fcvt_s_bf16]);
    // 1.5 in BF16 is 0x3fc0, NaN-boxed in FPR.
    assert_eq!(cpu.fpr[2], nanbox_f16(0x3fc0));
    assert_eq!(cpu.fpr[3], nanbox_f32(1.5f32.to_bits()));

    // Bidirectional BF16 SNaN (0x7f81 -> F32, F32 SNaN 0x7f80_0001 -> BF16)
    // must raise NV (FFLAGS bit 4) and return canonical QNaN.
    cpu.fpr[1] = nanbox_f16(0x7f81);
    cpu.fflags = 0;
    run_insns32(
        &mut cpu,
        cfg,
        &[rv_r(0b0100000, 0b00110, 1, 0b000, 4, 0b1010011)],
    );
    assert_eq!(cpu.fpr[4], nanbox_f32(0x7fc0_0000));
    assert_ne!(cpu.fflags & (1 << 4), 0);

    cpu.fpr[1] = nanbox_f32(0x7f80_0001);
    cpu.fflags = 0;
    run_insns32(
        &mut cpu,
        cfg,
        &[rv_r(0b0100010, 0b01000, 1, 0b000, 5, 0b1010011)],
    );
    assert_eq!(cpu.fpr[5], nanbox_f16(0x7fc0));
    assert_ne!(cpu.fflags & (1 << 4), 0);

    // Standalone Zfbfmin (without Zfh/Zfhmin) permits fmv.h.x / fmv.x.h.
    let zfbfmin_only = RiscvCfg {
        misa: MisaExt::I.union(MisaExt::F),
        ext_zfbfmin: true,
        ..RiscvCfg::RV64I_MIN
    };
    let fmv_h_x = rv_r(0b1111010, 0, 1, 0b000, 6, 0b1010011);
    let fmv_x_h = rv_r(0b1110010, 0, 6, 0b000, 7, 0b1010011);
    cpu.gpr[1] = 0x3fc0;
    run_insns32(&mut cpu, zfbfmin_only, &[fmv_h_x, fmv_x_h]);
    assert_eq!(cpu.fpr[6], nanbox_f16(0x3fc0));
    assert_eq!(cpu.gpr[7], 0x3fc0);

    // Zfhmin allows fcvt.s.h but rejects fadd.h.
    let fcvt_s_h = rv_r(0b0100000, 0b00010, 1, 0b000, 2, 0b1010011);
    let fadd_h = rv_r(0b0000010, 2, 1, 0b000, 3, 0b1010011);
    cpu.fpr[1] = nanbox_f16(0x3c00); // 1.0f16
    run_insns32(&mut cpu, RiscvCfg::RVA22U64, &[fcvt_s_h]);
    assert_eq!(cpu.fpr[2], nanbox_f32(1.0f32.to_bits()));
    let exit = run_insns32(&mut cpu, RiscvCfg::RVA22U64, &[fadd_h]);
    assert_eq!(exit, EXCP_UNDEF as usize);
}

// ── M3: Scalar Cryptography (NIST FIPS-197 AES-128 & GB/T 32907 SM4) ──

#[test]
fn test_scalar_crypto_aes128_fips197_encrypt_decrypt() {
    // FIPS-197 Appendix C.1 AES-128 test vector:
    let pt = [
        0x00u8, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa,
        0xbb, 0xcc, 0xdd, 0xee, 0xff,
    ];
    let key = [
        0x00u8, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a,
        0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
    ];
    let expected_ct = [
        0x69u8, 0xc4, 0xe0, 0xd8, 0x6a, 0x7b, 0x04, 0x30, 0xd8, 0xcd, 0xb7,
        0x80, 0x70, 0xb4, 0xc5, 0x5a,
    ];

    // Expand AES-128 key schedule using aes64ks1i / aes64ks2.
    let mut rk = [(0u64, 0u64); 11];
    rk[0] = (
        u64::from_le_bytes(key[0..8].try_into().unwrap()),
        u64::from_le_bytes(key[8..16].try_into().unwrap()),
    );
    for r in 0..10 {
        let (k0, k1) = rk[r];
        let t = crypto::helper_aes64ks1i(k1, r as u64);
        let n0 = crypto::helper_aes64ks2(t, k0);
        let n1 = crypto::helper_aes64ks2(n0, k1);
        rk[r + 1] = (n0, n1);
    }

    // Encrypt 10 rounds using aes64esm (rounds 1..9) + aes64es (round 10).
    let mut s0 = u64::from_le_bytes(pt[0..8].try_into().unwrap()) ^ rk[0].0;
    let mut s1 = u64::from_le_bytes(pt[8..16].try_into().unwrap()) ^ rk[0].1;
    for r in 1..10 {
        let t0 = crypto::helper_aes64esm(s0, s1) ^ rk[r].0;
        let t1 = crypto::helper_aes64esm(s1, s0) ^ rk[r].1;
        s0 = t0;
        s1 = t1;
    }
    let c0 = crypto::helper_aes64es(s0, s1) ^ rk[10].0;
    let c1 = crypto::helper_aes64es(s1, s0) ^ rk[10].1;
    let mut ct = [0u8; 16];
    ct[0..8].copy_from_slice(&c0.to_le_bytes());
    ct[8..16].copy_from_slice(&c1.to_le_bytes());
    assert_eq!(ct, expected_ct);

    // Decrypt using equivalent inverse cipher (aes64im + aes64dsm + aes64ds).
    let mut d0 = c0 ^ rk[10].0;
    let mut d1 = c1 ^ rk[10].1;
    for r in (1..10).rev() {
        let t0 =
            crypto::helper_aes64dsm(d0, d1) ^ crypto::helper_aes64im(rk[r].0);
        let t1 =
            crypto::helper_aes64dsm(d1, d0) ^ crypto::helper_aes64im(rk[r].1);
        d0 = t0;
        d1 = t1;
    }
    let p0 = crypto::helper_aes64ds(d0, d1) ^ rk[0].0;
    let p1 = crypto::helper_aes64ds(d1, d0) ^ rk[0].1;
    let mut out = [0u8; 16];
    out[0..8].copy_from_slice(&p0.to_le_bytes());
    out[8..16].copy_from_slice(&p1.to_le_bytes());
    assert_eq!(out, pt);

    // Verify JIT encoding of aes64ks1i rejects invalid rnum = 0xb.
    let mut cpu = RiscvCpu::new();
    let bad_ks1i = (0b0011000 << 25)
        | (1 << 24)
        | (0xb << 20)
        | (1 << 15)
        | (0b001 << 12)
        | (2 << 7)
        | 0b0010011;
    assert_eq!(
        run_insns32(&mut cpu, RiscvCfg::MAX_RV64, &[bad_ks1i]),
        EXCP_UNDEF as usize
    );
}

#[test]
fn test_scalar_crypto_sm4_sm3_sha_and_zkr_seed() {
    // GB/T 32907 SM4 standard test vector:
    // pt = key = 01234567 89abcdef fedcba98 76543210
    // ct       = 681edf34 d206965e 86b3e94f 536e4246
    let fk: [u32; 4] = [0xa3b1_bac6, 0x56aa_3350, 0x677d_9197, 0xb270_22dc];
    let ck: [u32; 32] = [
        0x0007_0e15,
        0x1c23_2a31,
        0x383f_464d,
        0x545b_6269,
        0x7077_7e85,
        0x8c93_9aa1,
        0xa8af_b6bd,
        0xc4cb_d2d9,
        0xe0e7_eef5,
        0xfc03_0a11,
        0x181f_262d,
        0x343b_4249,
        0x5057_5e65,
        0x6c73_7a81,
        0x888f_969d,
        0xa4ab_b2b9,
        0xc0c7_ced5,
        0xdce3_eaf1,
        0xf8ff_060d,
        0x141b_2229,
        0x3037_3e45,
        0x4c53_5a61,
        0x686f_767d,
        0x848b_9299,
        0xa0a7_aeb5,
        0xbcc3_cad1,
        0xd8df_e6ed,
        0xf4fb_0209,
        0x1017_1e25,
        0x2c33_3a41,
        0x484f_565d,
        0x646b_7279,
    ];
    let mk: [u32; 4] = [0x0123_4567, 0x89ab_cdef, 0xfedc_ba98, 0x7654_3210];
    let mut k = [0u32; 36];
    for i in 0..4 {
        k[i] = (mk[i] ^ fk[i]).swap_bytes();
    }
    for i in 0..32 {
        let t = k[i + 1] ^ k[i + 2] ^ k[i + 3] ^ ck[i].swap_bytes();
        let mut acc = k[i] as u64;
        for bs in 0..4 {
            acc = crypto::helper_sm4ks(acc, t as u64, bs);
        }
        k[i + 4] = acc as u32;
    }

    let mut x = [0u32; 36];
    for i in 0..4 {
        x[i] = mk[i].swap_bytes();
    }
    for i in 0..32 {
        let t = x[i + 1] ^ x[i + 2] ^ x[i + 3] ^ k[i + 4];
        let mut acc = x[i] as u64;
        for bs in 0..4 {
            acc = crypto::helper_sm4ed(acc, t as u64, bs);
        }
        x[i + 4] = acc as u32;
    }
    let ct = [
        x[35].swap_bytes(),
        x[34].swap_bytes(),
        x[33].swap_bytes(),
        x[32].swap_bytes(),
    ];
    assert_eq!(ct, [0x681e_df34, 0xd206_965e, 0x86b3_e94f, 0x536e_4246]);

    // JIT SHA256/SHA512/SM3 verification against independent bit formulas.
    let x: u64 = 0x0123_4567_89ab_cdef;
    let lo = x as u32;
    let exp_sha256sum0 = ((lo.rotate_right(2)
        ^ lo.rotate_right(13)
        ^ lo.rotate_right(22)) as i32) as i64 as u64;
    let exp_sha512sig0 = x.rotate_right(1) ^ x.rotate_right(8) ^ (x >> 7);
    let exp_sm3p0 =
        ((lo ^ lo.rotate_left(9) ^ lo.rotate_left(17)) as i32) as i64 as u64;
    let mut cpu = RiscvCpu::new();
    cpu.gpr[1] = x;
    let sha256sum0 = rv_i(0x100, 1, 0b001, 2, 0b0010011);
    let sha512sig0 = rv_i(0x106, 1, 0b001, 3, 0b0010011);
    let sm3p0 = rv_i(0x108, 1, 0b001, 4, 0b0010011);
    run_insns32(
        &mut cpu,
        RiscvCfg::MAX_RV64,
        &[sha256sum0, sha512sig0, sm3p0],
    );
    assert_eq!(cpu.gpr[2], exp_sha256sum0);
    assert_eq!(cpu.gpr[3], exp_sha512sig0);
    assert_eq!(cpu.gpr[4], exp_sm3p0);

    // Zkr CSR_SEED: read-write succeeds (OPST=ES16), read-only traps, S/U gated.
    let mut sfs = make_fs_cpu(Arc::new(RamBlock::new(4096)), 0);
    // csrrwi rd, seed, 0 (funct3 = 5, do_write = true)
    assert_eq!(machina_csr_op(&mut sfs, CSR_SEED as u64, 0, 0, 5), 0);
    assert_eq!((sfs.cpu.helper_result >> 30) & 3, 0b10); // ES16
                                                         // csrrs rd, seed, x0 (funct3 = 2, rs1_idx = 0, do_write = false) -> illegal
    assert_eq!(machina_csr_op(&mut sfs, CSR_SEED as u64, 0, 0, 2), 1);
    assert_eq!(sfs.cpu.csr.mcause, Exception::IllegalInstruction as u64);
    // S-mode without SSEED -> illegal; with SSEED -> succeeds.
    sfs.cpu.set_priv(PrivLevel::Supervisor);
    assert_eq!(machina_csr_op(&mut sfs, CSR_SEED as u64, 0, 0, 5), 1);
    sfs.cpu.set_priv(PrivLevel::Machine);
    sfs.cpu
        .csr_write(CSR_MSECCFG, MSECCFG_SSEED | MSECCFG_USEED);
    sfs.cpu.set_priv(PrivLevel::Supervisor);
    assert_eq!(machina_csr_op(&mut sfs, CSR_SEED as u64, 0, 0, 5), 0);
    sfs.cpu.set_priv(PrivLevel::User);
    assert_eq!(machina_csr_op(&mut sfs, CSR_SEED as u64, 0, 0, 5), 0);
}

// ── M5: Sstc, Smepmp, Smstateen, Sscofpmf, Sv57, Svade/Svadu, AIA ──

#[test]
fn test_sstc_stimecmp_and_stip_delivery() {
    let ram = Arc::new(RamBlock::new(4096));
    let mut root = MemoryRegion::container("root", u64::MAX);
    let region = MemoryRegion::ram_from_block("ram", Arc::clone(&ram));
    root.add_subregion(region, GPA::new(0x8000_0000));
    let aspace = Arc::new(AddressSpace::new(root));
    // Place a synthetic mtime value at 0x8000_0100 = 1000.
    aspace.write(GPA::new(0x8000_0100), 8, 1000);

    let shared_mip = Arc::new(AtomicU64::new(0));
    let waker = Arc::new(WfiWaker::new());
    let stop = Arc::new(AtomicBool::new(true));
    let mut fcpu = FullSystemCpu::new(
        RiscvCpu::new_with_model(RiscvCpuModel::MaxRv64),
        ram,
        0x8000_0000,
        shared_mip,
        waker,
        Some(Arc::clone(&aspace)),
        stop,
    );
    fcpu.cpu.time_mmio_addr = 0x8000_0100;

    // S-mode stimecmp access fails while menvcfg.STCE = 0 or mcounteren.TM = 0.
    fcpu.cpu.set_priv(PrivLevel::Supervisor);
    assert!(fcpu.cpu.try_csr_read(CSR_STIMECMP).is_err());

    // Enable menvcfg.STCE WITHOUT mcounteren.TM -> S-mode still traps!
    fcpu.cpu.set_priv(PrivLevel::Machine);
    fcpu.cpu.csr_write(CSR_MENVCFG, MENVCFG_STCE);
    fcpu.cpu.set_priv(PrivLevel::Supervisor);
    assert!(fcpu.cpu.try_csr_read(CSR_STIMECMP).is_err());

    // Now enable mcounteren.TM (bit 1), delegate STIP, enable STIE & SIE.
    fcpu.cpu.set_priv(PrivLevel::Machine);
    fcpu.cpu.csr_write(0x306, 1 << 1); // mcounteren.TM
    fcpu.cpu.csr_write(CSR_MIDELEG, 1 << 5);
    fcpu.cpu.csr_write(CSR_MIE, 1 << 5);
    fcpu.cpu.csr.mstatus |= 1 << 1; // SIE

    // A previously latched software STIP must be suppressed while Sstc is
    // active with the default u64::MAX comparator.
    fcpu.cpu.csr.mip |= 1 << 5;
    fcpu.cpu.set_priv(PrivLevel::Supervisor);
    assert_eq!(fcpu.cpu.csr.stimecmp, u64::MAX);
    assert!(!fcpu.pending_interrupt());

    // stimecmp > time -> no pending interrupt.
    fcpu.cpu.csr_write(CSR_STIMECMP, 2000);
    assert!(!fcpu.pending_interrupt());

    // stimecmp <= time -> automatic STIP pending!
    fcpu.cpu.csr_write(CSR_STIMECMP, 500);
    assert!(fcpu.pending_interrupt());

    // Raising stimecmp above time clears STIP.
    fcpu.cpu.csr_write(CSR_STIMECMP, 5000);
    assert!(!fcpu.pending_interrupt());

    // Verify Sstc WFI deadline wakes wait_for_interrupt when stimecmp is soon.
    fcpu.set_timebase_hz(10_000_000);
    fcpu.cpu.csr_write(CSR_STIMECMP, 1000 + 10_000); // 1 ms ahead
    let start = std::time::Instant::now();
    assert!(fcpu.wait_for_interrupt());
    assert!(start.elapsed() < std::time::Duration::from_secs(1));
}

#[test]
fn test_smepmp_mml_and_mmwp_rules() {
    let mut cpu = RiscvCpu::new_with_model(RiscvCpuModel::MaxRv64);
    // Entry 0: NAPOT covering 0x1000..0x2000 (addr = 0x1000>>2 | 0x1ff).
    let napot_addr = (0x1000u64 >> 2) | 0x1ff;
    cpu.csr_write(CSR_PMPADDR0, napot_addr);
    // Enable MMWP + MML (sticky).
    cpu.csr_write(CSR_MSECCFG, MSECCFG_MML | MSECCFG_MMWP | MSECCFG_RLB);
    cpu.sync_csr_runtime();

    // Clearing sticky MML/MMWP must be ignored.
    cpu.csr_write(CSR_MSECCFG, 0);
    assert_eq!(cpu.csr_read(CSR_MSECCFG), MSECCFG_MML | MSECCFG_MMWP);

    // Unmatched address under MMWP denies M-mode too!
    assert!(cpu
        .pmp
        .check_access(0x8000, 4, AccessType::Read, PrivLevel::Machine)
        .is_err());

    // L=0, R=0, W=1, X=0 (NAPOT = 0x18 | 0x02 = 0x1a): shared data (M: RW, S: R).
    cpu.csr_write(CSR_PMPCFG0, 0x1a);
    cpu.pmp.sync_from_csr(&cpu.csr.pmpcfg, &cpu.csr.pmpaddr);
    assert!(cpu
        .pmp
        .check_access(0x1000, 4, AccessType::Write, PrivLevel::Machine)
        .is_ok());
    assert!(cpu
        .pmp
        .check_access(0x1000, 4, AccessType::Read, PrivLevel::Supervisor)
        .is_ok());
    assert!(cpu
        .pmp
        .check_access(0x1000, 4, AccessType::Write, PrivLevel::Supervisor)
        .is_err());
    assert!(cpu
        .pmp
        .check_access(0x1000, 4, AccessType::Execute, PrivLevel::Machine)
        .is_err());

    // With MML=1 and RLB=0, adding a new M-mode executable locked rule (L=1,R=1,W=0,X=1 -> 0x9d) is ignored.
    cpu.csr_write(CSR_PMPCFG0, 0x9d << 8);
    assert_eq!((cpu.csr_read(CSR_PMPCFG0) >> 8) & 0xff, 0);

    // Adding locked shared read-only rule (L=1,R=1,W=1,X=1 -> 0x9f) IS allowed.
    cpu.csr_write(CSR_PMPCFG0, 0x9f << 8);
    assert_eq!((cpu.csr_read(CSR_PMPCFG0) >> 8) & 0xff, 0x9f);
}

#[test]
fn test_sv57_and_svade_svadu_mmu() {
    let mut mem = vec![0u8; 64 * 4096];
    let write_pte = |mem: &mut [u8], addr: u64, pte: u64| {
        let off = addr as usize;
        mem[off..off + 8].copy_from_slice(&pte.to_le_bytes());
    };
    let read_pte = |mem: &[u8], addr: u64| -> u64 {
        let off = addr as usize;
        u64::from_le_bytes(mem[off..off + 8].try_into().unwrap())
    };

    // Build a 5-level Sv57 table mapping VA 0x0000_0000_0000_2000 -> PA 0x0000_0000_0000_a000.
    // Root L4 at page 1 (0x1000), L3 at page 2, L2 at page 3, L1 at page 4, L0 at page 5.
    write_pte(&mut mem, 0x1000, (2 << 10) | 1); // L4[0] -> page 2
    write_pte(&mut mem, 0x2000, (3 << 10) | 1); // L3[0] -> page 3
    write_pte(&mut mem, 0x3000, (4 << 10) | 1); // L2[0] -> page 4
    write_pte(&mut mem, 0x4000, (5 << 10) | 1); // L1[0] -> page 5
                                                // L0[2] -> PA page 0xa, R|W|V (A=0, D=0 initially).
    write_pte(&mut mem, 0x5000 + 2 * 8, (0xa << 10) | 0x07);

    let mut mmu = Mmu::new();
    mmu.configure_profile(10, true, true, false);
    mmu.set_satp((10u64 << 60) | 1); // Sv57, root PPN = 1

    // Svade (hw_ad_update = false): A=0 must raise LoadPageFault!
    mmu.set_hw_ad_update(false);
    let mut mem_copy = mem.clone();
    let res = mmu.translate(
        0x2000,
        AccessType::Read,
        PrivLevel::Supervisor,
        0,
        8,
        None,
        |pa| read_pte(&mem, pa),
        |pa, v| write_pte(&mut mem_copy, pa, v),
    );
    assert_eq!(res, Err(Exception::LoadPageFault));

    // Non-canonical Sv57 address (bit 56 = 0, bit 57 = 1) must fault.
    mmu.set_hw_ad_update(true);
    let res = mmu.translate(
        1u64 << 57,
        AccessType::Read,
        PrivLevel::Supervisor,
        0,
        8,
        None,
        |pa| read_pte(&mem, pa),
        |_, _| {},
    );
    assert_eq!(res, Err(Exception::LoadPageFault));

    // Svadu (hw_ad_update = true): succeeds and sets A+D bits in L0[2]!
    let mut mem_w = mem.clone();
    let pa = mmu
        .translate(
            0x2040,
            AccessType::Write,
            PrivLevel::Supervisor,
            0,
            8,
            None,
            |pa| read_pte(&mem, pa),
            |pa, v| write_pte(&mut mem_w, pa, v),
        )
        .unwrap();
    assert_eq!(pa, 0xa040);
    let updated = read_pte(&mem_w, 0x5000 + 2 * 8);
    assert_ne!(updated & (1 << 6), 0); // A set
    assert_ne!(updated & (1 << 7), 0); // D set

    // Verify CPU menvcfg.ADUE syncs Svade vs Svadu.
    let mut cpu = RiscvCpu::new_with_model(RiscvCpuModel::MaxRv64);
    assert!(!cpu.mmu.hw_ad_update()); // MaxRv64 has ext_svade=true, ADUE=0
    cpu.csr_write(CSR_MENVCFG, MENVCFG_ADUE);
    cpu.sync_csr_runtime();
    assert!(cpu.mmu.hw_ad_update());
    cpu.csr_write(CSR_SATP, (10u64 << 60) | 1);
    assert_eq!(cpu.csr_read(CSR_SATP) >> 60, 10);
}

#[test]
fn test_smstateen_sscofpmf_and_aia_csrs() {
    let mut cpu = RiscvCpu::new_with_model(RiscvCpuModel::MaxRv64);

    // Smstateen: S-mode access to sstateen0, senvcfg, siselect, stopi gated.
    cpu.set_priv(PrivLevel::Supervisor);
    assert!(cpu.try_csr_read(CSR_SSTATEEN0).is_err());
    assert!(cpu.try_csr_read(CSR_SENVCFG).is_err());
    assert!(cpu.try_csr_read(CSR_SISELECT).is_err());
    assert!(cpu.try_csr_read(CSR_STOPI).is_err());

    cpu.set_priv(PrivLevel::Machine);
    cpu.csr_write(
        CSR_MSTATEEN0,
        MSTATEEN_SE0
            | MSTATEEN_ENVCFG
            | (1 << 60) // CSRIND
            | (1 << 59) // AIA
            | (1 << 58), // IMSIC
    );
    cpu.set_priv(PrivLevel::Supervisor);
    cpu.csr_write(CSR_SSTATEEN0, 0x7);
    assert_eq!(cpu.csr_read(CSR_SSTATEEN0), 0); // unimplemented bits RO 0
    cpu.csr_write(CSR_SENVCFG, MENVCFG_CBZE);
    assert_eq!(cpu.csr_read(CSR_SENVCFG), MENVCFG_CBZE);

    // Sscofpmf: real counting + overflow sets OF bit (63) & mip.LCOFIP (13).
    cpu.set_priv(PrivLevel::Machine);
    cpu.csr_write(CSR_MHPMEVENT3, 2); // selector 2 = instret
    cpu.csr_write(CSR_MHPMCOUNTER3, u64::MAX - 1);
    cpu.csr.advance_hpm_counters(4, 3, PrivLevel::Machine, true);
    assert_eq!(cpu.csr_read(CSR_MHPMCOUNTER3), 1);
    assert_eq!(cpu.csr_read(CSR_SCOUNTOVF), 1u64 << 3);
    assert_ne!(cpu.csr.mip & (1u64 << 13), 0); // LCOFIP raised!
                                               // S-mode view of scountovf is filtered by mcounteren.
    cpu.set_priv(PrivLevel::Supervisor);
    assert_eq!(cpu.csr_read(CSR_SCOUNTOVF), 0);
    cpu.set_priv(PrivLevel::Machine);
    cpu.csr_write(0x306, 1u64 << 3); // mcounteren bit 3
    cpu.set_priv(PrivLevel::Supervisor);
    assert_eq!(cpu.csr_read(CSR_SCOUNTOVF), 1u64 << 3);

    // Smaia / Ssaia: explicit iprio (1..=255) outranks default iprio (0 -> 256),
    // MEI/SEI iprio bytes are RO zero, and handle_interrupt matches mtopi!
    cpu.set_priv(PrivLevel::Machine);
    cpu.csr_write(CSR_MISELECT, 0x30);
    cpu.csr_write(CSR_MIREG, 0x05 << 24); // iid 3 (MSI) iprio = 5
    assert_eq!(cpu.csr_read(CSR_MIREG), 0x05 << 24);
    cpu.csr_write(CSR_MISELECT, 0x32);
    cpu.csr_write(CSR_MIREG, 0x02 << 24); // attempt write to MEI (iid 11) RO 0
    assert_eq!(cpu.csr_read(CSR_MIREG), 0);
    cpu.csr.mip = (1 << 3) | (1 << 7);
    cpu.csr_write(CSR_MIE, (1 << 3) | (1 << 7));
    // iid 3 has explicit iprio=5, iid 7 has default (0 -> 256) => iid 3 wins!
    assert_eq!(cpu.csr_read(CSR_MTOPI), (3 << 16) | 5);
    // Raising iid 7 to explicit iprio=2 makes iid 7 outrank iid 3 (iprio=5).
    cpu.csr_write(CSR_MISELECT, 0x30);
    cpu.csr_write(CSR_MIREG, (0x05 << 24) | (0x02 << 56));
    assert_eq!(cpu.csr_read(CSR_MTOPI), (7 << 16) | 2);
    // Actual trap delivery uses the exact same AIA priority!
    cpu.csr.mstatus |= 1 << 3; // MIE
    cpu.csr.mtvec = 0x4000;
    assert!(cpu.handle_interrupt());
    assert_eq!(cpu.csr.mcause, (1u64 << 63) | 7);

    cpu.set_priv(PrivLevel::Machine);
    cpu.csr_write(CSR_MIDELEG, (1 << 9) | (1 << 1));
    cpu.csr.mip = (1 << 9) | (1 << 1);
    cpu.csr_write(CSR_MIE, (1 << 9) | (1 << 1));
    cpu.set_priv(PrivLevel::Supervisor);
    cpu.csr_write(CSR_SISELECT, 0x30);
    cpu.csr_write(CSR_SIREG, 0x04 << 8); // iid 1 (SSI) iprio = 4
                                         // SSI (iprio=4) outranks SEI (RO iprio=0 -> default 256).
    assert_eq!(cpu.csr_read(CSR_STOPI), (1 << 16) | 4);
}

#[test]
fn test_smepmp_mml_unmatched_exec_and_partial_overlap_and_page_tlb() {
    // MML=1, MMWP=0: unmatched M-mode allows R/W but denies Execute.
    let mut pmp = Pmp::new();
    pmp.set_mseccfg(MSECCFG_MML);
    assert!(pmp
        .check_access(0x8000, 4, AccessType::Read, PrivLevel::Machine)
        .is_ok());
    assert!(pmp
        .check_access(0x8000, 4, AccessType::Write, PrivLevel::Machine)
        .is_ok());
    assert!(pmp
        .check_access(0x8000, 4, AccessType::Execute, PrivLevel::Machine)
        .is_err());

    // Partial overlap with higher-priority entry 0 MUST fail immediately,
    // never falling through to permissive entry 1!
    let mut pmp2 = Pmp::new();
    // Entry 0: NA4 at 0x2000..0x2004 (RWX for S-mode)
    pmp2.set_addr(0, 0x2000 >> 2);
    pmp2.set_cfg(0, 0x17); // NA4 | RWX
                           // Entry 1: NAPOT covering all memory (RWX)
    pmp2.set_addr(1, u64::MAX);
    pmp2.set_cfg(1, 0x1f);
    assert!(pmp2
        .check_access(0x2000, 16, AccessType::Write, PrivLevel::Supervisor)
        .is_err());
    assert_eq!(pmp2.check_page_perms(0x2000, PrivLevel::Supervisor), None);
    let mut pmp_ro = Pmp::new();
    pmp_ro.set_addr(0, (0x4000u64 >> 2) | 0x1ff);
    pmp_ro.set_cfg(0, 0x19); // NAPOT | R only
    assert_eq!(
        pmp_ro.check_page_perms(0x4000, PrivLevel::Supervisor),
        Some((true, false, false))
    );
}

#[test]
fn test_cross_hart_plain_jit_store_invalidates_lr_sc_aba() {
    use machina_system::cpus::machina_mem_write;

    let lock = Arc::new(AtomicTbLock::new());
    let ram = Arc::new(RamBlock::new(4096));
    let mut root = MemoryRegion::container("root", u64::MAX);
    root.add_subregion(
        MemoryRegion::ram_from_block("ram", Arc::clone(&ram)),
        GPA::new(0x1000),
    );
    let aspace = Arc::new(AddressSpace::new(root));
    aspace.write(GPA::new(0x1100), 8, 0x42);

    let mk_cpu = || {
        let mut fc = FullSystemCpu::new(
            RiscvCpu::new_with_model(RiscvCpuModel::MaxRv64),
            Arc::clone(&ram),
            0x1000,
            Arc::new(AtomicU64::new(0)),
            Arc::new(WfiWaker::new()),
            Some(Arc::clone(&aspace)),
            Arc::new(AtomicBool::new(true)),
        );
        fc.set_atomic_lock(Arc::clone(&lock));
        fc
    };

    let mut h0 = mk_cpu();
    let mut h1 = mk_cpu();
    h0.register_atomic_peer_waker();
    h1.register_atomic_peer_waker();

    // Hart 1 warms its TLB on page 0x1000 via a plain store.
    machina_mem_write(&mut h1, 0x1108, 1, 8);
    assert!(h1.cpu.mmu.tlb_lookup_write(0x1100).is_some());

    // Hart 0 executes LR on 0x1100 -> bumps epoch & signals Hart 1 to exit.
    assert_eq!(machina_lr_op(&mut h0, 0x1100, 8), 0);
    assert_eq!(h0.cpu.helper_result, 0x42);
    assert!(h1.exit_slot().is_pending());

    // Hart 1 re-enters loop (reset_exit_request flushes writable TLB tags!).
    h1.reset_exit_request();
    assert!(h1.cpu.mmu.tlb_lookup_write(0x1100).is_none());

    // Hart 1 performs plain store ABA (writes 0x99 then restores 0x42).
    machina_mem_write(&mut h1, 0x1100, 0x99, 8);
    machina_mem_write(&mut h1, 0x1100, 0x42, 8);

    // Hart 0's SC MUST fail despite value returning to 0x42!
    assert_eq!(machina_sc_op(&mut h0, 0x1100, 0x77, 8), 0);
    assert_eq!(h0.cpu.helper_result, 1);
    assert_eq!(aspace.read(GPA::new(0x1100), 8), 0x42);
}

#[test]
fn test_pmp_fast_bypass_flag() {
    let mut pmp = Pmp::new();
    assert!(!pmp.is_enforced());
    pmp.set_cfg(0, 0x1f);
    assert!(pmp.is_enforced());
    pmp.set_cfg(0, 0);
    assert!(!pmp.is_enforced());
    pmp.set_mseccfg(MSECCFG_MMWP);
    assert!(pmp.is_enforced());
}

#[test]
fn test_fence_i_ignores_reserved_fields() {
    use machina_accel::ir::tb::EXCP_RISCV_FENCE_I;

    // `li a4, 0x77; .word 0xffff970f` (fence.i with non-zero imm, rs1, rd).
    let code = [0x0770_0713u32, 0xffff_970fu32];
    let mut raw = Vec::new();
    for insn in code {
        raw.extend_from_slice(&insn.to_le_bytes());
    }

    let mut cpu = RiscvCpu::new_with_model(RiscvCpuModel::MaxRv64);
    let cfg = cpu.profile().cfg;
    let ret = run_bytes(&mut cpu, cfg, &raw);
    assert_eq!(ret as u64, EXCP_RISCV_FENCE_I);
    assert_eq!(cpu.gpr[14], 0x77);
    assert_eq!(cpu.pc, 8);
}

#[test]
fn test_cbo_mgmt_cas_retries_without_clobbering_concurrent_dirty_bit() {
    use std::cell::Cell;

    const PTE_V: u64 = 1 << 0;
    const PTE_R: u64 = 1 << 1;
    const PTE_W: u64 = 1 << 2;
    const PTE_A: u64 = 1 << 6;
    const PTE_D: u64 = 1 << 7;

    let mut mmu = Mmu::new();
    mmu.set_hw_ad_update(true);
    // Sv39 root page table at physical address 0x1000.
    mmu.set_satp((8u64 << 60) | (0x1000u64 >> 12));
    // Leaf 1 GiB gigapage mapping VA 0x0 -> PA 0x0 with V|R|W (A=0, D=0).
    let leaf_pte = Cell::new(PTE_V | PTE_R | PTE_W);
    let cas_attempts = Cell::new(0u32);

    let pa = mmu
        .translate_cbo_mgmt_cas(
            0x80,
            PrivLevel::Supervisor,
            0,
            64,
            None,
            &|addr| {
                assert_eq!(addr, 0x1000);
                leaf_pte.get()
            },
            &mut |addr, old, new| {
                assert_eq!(addr, 0x1000);
                let n = cas_attempts.get() + 1;
                cas_attempts.set(n);
                if n == 1 {
                    // Simulate another hart setting PTE_D concurrently.
                    leaf_pte.set(leaf_pte.get() | PTE_D);
                    return false;
                }
                if leaf_pte.get() == old {
                    leaf_pte.set(new);
                    true
                } else {
                    false
                }
            },
        )
        .expect("translate_cbo_mgmt_cas succeeds after CAS retry");

    assert_eq!(pa, 0x80);
    assert_eq!(cas_attempts.get(), 2);
    assert_ne!(leaf_pte.get() & PTE_A, 0, "PTE_A must be set");
    assert_ne!(
        leaf_pte.get() & PTE_D,
        0,
        "concurrent PTE_D must be preserved"
    );
}
