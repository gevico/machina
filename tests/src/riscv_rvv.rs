//! Comprehensive regression tests for RVV 1.0, Zvfhmin, and Zvbb vector
//! extensions across JIT execution, CSRs, and full-system MMU/PMP paths.

use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::Arc;

use machina_accel::code_buffer::CodeBuffer;
use machina_accel::ir::tb::EXCP_UNDEF;
use machina_accel::ir::Context;
use machina_accel::new_host_backend;
use machina_accel::translate::translate_and_execute;
use machina_accel::HostCodeGen;
use machina_core::address::GPA;
use machina_core::wfi::WfiWaker;
use machina_guest_riscv::riscv::cpu::RiscvCpu;
use machina_guest_riscv::riscv::cpu_model::RiscvCpuModel;
use machina_guest_riscv::riscv::csr::{
    PrivLevel, CSR_MSTATUS, CSR_VCSR, CSR_VL, CSR_VLENB, CSR_VSTART, CSR_VTYPE,
    CSR_VXRM, CSR_VXSAT, MSTATUS_FS, MSTATUS_VS,
};
use machina_guest_riscv::riscv::ext::{MisaExt, RiscvCfg};
use machina_guest_riscv::riscv::vector::decode::{decode_rvv_insn, RvvInsn};
use machina_guest_riscv::riscv::vector::exec_vsetvl;
use machina_guest_riscv::riscv::{RiscvDisasContext, RiscvTranslator};
use machina_guest_riscv::translator_loop;
use machina_memory::address_space::AddressSpace;
use machina_memory::ram::RamBlock;
use machina_memory::region::MemoryRegion;
use machina_system::cpus::machina_rvv_mem;
use machina_system::FullSystemCpu;

const OPC_LOAD_FP: u32 = 0x07;
const OPC_STORE_FP: u32 = 0x27;
const OPC_OP_V: u32 = 0x57;

fn enc_vsetvli(rd: u32, rs1: u32, zimm: u32) -> u32 {
    ((zimm & 0x7ff) << 20) | (rs1 << 15) | (0b111 << 12) | (rd << 7) | OPC_OP_V
}

fn enc_vsetivli(rd: u32, uimm: u32, zimm: u32) -> u32 {
    (0b11 << 30)
        | ((zimm & 0x3ff) << 20)
        | ((uimm & 0x1f) << 15)
        | (0b111 << 12)
        | (rd << 7)
        | OPC_OP_V
}

fn enc_vsetvl(rd: u32, rs1: u32, rs2: u32) -> u32 {
    (0b100_0000 << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (0b111 << 12)
        | (rd << 7)
        | OPC_OP_V
}

fn enc_opv(
    funct6: u32,
    vm: u32,
    vs2: u32,
    rs1: u32,
    funct3: u32,
    vd: u32,
) -> u32 {
    ((funct6 & 0x3f) << 26)
        | ((vm & 1) << 25)
        | ((vs2 & 0x1f) << 20)
        | ((rs1 & 0x1f) << 15)
        | ((funct3 & 0x7) << 12)
        | ((vd & 0x1f) << 7)
        | OPC_OP_V
}

#[allow(clippy::too_many_arguments)]
fn enc_vmem(
    is_store: bool,
    nf: u32,
    mop: u32,
    vm: u32,
    rs2_or_umop: u32,
    rs1: u32,
    width: u32,
    vd_or_vs3: u32,
) -> u32 {
    let opc = if is_store { OPC_STORE_FP } else { OPC_LOAD_FP };
    (((nf - 1) & 0x7) << 29)
        | ((mop & 0x3) << 26)
        | ((vm & 1) << 25)
        | ((rs2_or_umop & 0x1f) << 20)
        | ((rs1 & 0x1f) << 15)
        | ((width & 0x7) << 12)
        | ((vd_or_vs3 & 0x1f) << 7)
        | opc
}

fn run_rvv_tb(cpu: &mut RiscvCpu, insns: &[u32], mem: &mut [u8]) -> u64 {
    use machina_memory::ram::{GuestCodeView, RamBlock};
    let mut code = Vec::with_capacity(insns.len() * 4);
    for &i in insns {
        code.extend_from_slice(&i.to_le_bytes());
    }
    let block = Arc::new(RamBlock::new(mem.len().max(1) as u64));
    assert!(block.write_bytes(0, mem));
    cpu.set_ram(Arc::clone(&block), 0);
    cpu.pc = 0;

    let mut backend = new_host_backend();
    let mut buf = CodeBuffer::new(65536).expect("code buffer");
    backend.emit_prologue(&mut buf);
    backend.emit_epilogue(&mut buf);

    let mut ir = Context::new();
    backend.init_context(&mut ir);
    let mut d = RiscvDisasContext::new(
        0,
        GuestCodeView::from_bytes(0, &code),
        cpu.profile.cfg,
    );
    d.base.max_insns = insns.len() as u32;
    translator_loop::<RiscvTranslator>(&mut d, &mut ir);

    let env_ptr = cpu as *mut RiscvCpu as *mut u8;
    let res = unsafe {
        translate_and_execute(&mut ir, &mut backend, &mut buf, env_ptr) as u64
    };
    assert!(block.read_bytes(0, mem));
    res
}

#[test]
fn test_rvv_profile_csrs_and_vs_gating() {
    let rva23 = RiscvCpu::new_with_model(RiscvCpuModel::Rva23);
    let isa = rva23.profile.cfg.isa_string();
    assert!(rva23.profile.misa.contains(MisaExt::V));
    assert!(isa.contains("rv64imafdcbv_"));
    assert!(isa.contains("_zve32x"));
    assert!(isa.contains("_zve64d"));
    assert!(isa.contains("_zvfhmin"));
    assert!(isa.contains("_zvbb"));
    assert!(isa.contains("_zvkt"));

    let mut cpu = RiscvCpu::new_with_model(RiscvCpuModel::MaxRv64);
    assert_eq!(cpu.try_csr_read(CSR_VLENB), Ok(16));
    assert_eq!(cpu.try_csr_read(CSR_VTYPE), Ok(1u64 << 63));
    assert_eq!(cpu.try_csr_read(CSR_VL), Ok(0));

    // Writable vector CSRs mark VS = Dirty and mstatus.SD = 1.
    cpu.try_csr_write(CSR_VSTART, 0x105).unwrap();
    assert_eq!(cpu.try_csr_read(CSR_VSTART), Ok(5));
    assert_eq!(cpu.csr.mstatus & MSTATUS_VS, MSTATUS_VS);
    assert_ne!(cpu.try_csr_read(CSR_MSTATUS).unwrap() & (1u64 << 63), 0);

    cpu.try_csr_write(CSR_VCSR, 0b101).unwrap();
    assert_eq!(cpu.try_csr_read(CSR_VXSAT), Ok(1));
    assert_eq!(cpu.try_csr_read(CSR_VXRM), Ok(2));
    assert_eq!(cpu.try_csr_read(CSR_VCSR), Ok(0b101));

    // Read-only CSRs reject writes.
    assert!(cpu.try_csr_write(CSR_VL, 1).is_err());
    assert!(cpu.try_csr_write(CSR_VTYPE, 0).is_err());
    assert!(cpu.try_csr_write(CSR_VLENB, 0).is_err());

    // Setting mstatus.VS = Off (0) traps both CSR accesses and vector insns.
    let mstatus = cpu.csr.mstatus & !MSTATUS_VS;
    cpu.try_csr_write(CSR_MSTATUS, mstatus).unwrap();
    assert!(cpu.try_csr_read(CSR_VLENB).is_err());
    assert!(cpu.try_csr_write(CSR_VSTART, 0).is_err());
    let mut mem = vec![0u8; 4096];
    let exit = run_rvv_tb(&mut cpu, &[enc_vsetivli(10, 4, 0x10)], &mut mem);
    assert_eq!(exit, EXCP_UNDEF);
}

#[test]
fn test_rvv_vsetvl_lmul_fractional_and_vill() {
    let mut cpu = RiscvCpu::new_with_model(RiscvCpuModel::MaxRv64);
    let mut mem = vec![0u8; 4096];

    // SEW=32 (vsew=2 -> 0x10), LMUL=1 -> VLMAX = 128/32 = 4.
    let exit = run_rvv_tb(&mut cpu, &[enc_vsetivli(10, 7, 0x10)], &mut mem);
    assert_eq!(exit, 0);
    assert_eq!(cpu.gpr[10], 4);
    assert_eq!(cpu.csr.vl, 4);
    assert_eq!(cpu.csr.vtype, 0x10);

    // Keep-vl with same VLMAX: SEW=64, LMUL=2 -> VLMAX = 4.
    // vsetvli x0, x0, e64, m2 -> zimm = (3 << 3) | 1 = 0x19.
    cpu.gpr[11] = 2;
    let exit = run_rvv_tb(
        &mut cpu,
        &[enc_vsetvli(10, 11, 0x10), enc_vsetvli(0, 0, 0x19)],
        &mut mem,
    );
    assert_eq!(exit, 0);
    assert_eq!(cpu.csr.vl, 2);
    assert_eq!(cpu.csr.vtype, 0x19);

    // Keep-vl with DIFFERENT VLMAX -> sets vill=1, vl=0!
    // SEW=32, LMUL=2 -> VLMAX = 8 != 4.
    let exit = run_rvv_tb(&mut cpu, &[enc_vsetvli(0, 0, 0x11)], &mut mem);
    assert_eq!(exit, 0);
    assert_eq!(cpu.csr.vl, 0);
    assert_eq!(cpu.csr.vtype, 1u64 << 63);

    // Fractional LMUL: SEW=8, LMUL=MF8 (lmul=5) -> VLMAX = (128/8)/8 = 2.
    let exit = run_rvv_tb(&mut cpu, &[enc_vsetvli(10, 0, 0x05)], &mut mem);
    assert_eq!(exit, 0);
    assert_eq!(cpu.gpr[10], 2);

    // Illegal fractional LMUL: SEW=64, LMUL=MF8 -> vill=1.
    let exit = run_rvv_tb(&mut cpu, &[enc_vsetvli(10, 0, 0x1d)], &mut mem);
    assert_eq!(exit, 0);
    assert_eq!(cpu.gpr[10], 0);
    assert_eq!(cpu.csr.vtype, 1u64 << 63);

    // vsetvl from rs2 (SEW=16, LMUL=4 -> VLMAX = 32).
    cpu.gpr[11] = 25;
    cpu.gpr[12] = 0x0a;
    let exit = run_rvv_tb(&mut cpu, &[enc_vsetvl(10, 11, 12)], &mut mem);
    assert_eq!(exit, 0);
    assert_eq!(cpu.gpr[10], 25);

    // Zve32x (ELEN=32) rejects SEW=64.
    let mut cpu32 = RiscvCpu::new_with_model(RiscvCpuModel::GenericRv64);
    cpu32.profile.cfg = RiscvCfg {
        ext_zve32x: true,
        vlen: 128,
        elen: 32,
        ..RiscvCfg::RV64GC
    };
    cpu32.csr.mstatus |= MSTATUS_VS;
    let Some(RvvInsn::Cfg(cfg_insn)) =
        decode_rvv_insn(enc_vsetivli(10, 2, 0x18), &cpu32.profile.cfg)
    else {
        panic!("expected vsetivli");
    };
    let vl = exec_vsetvl(&mut cpu32, cfg_insn, 2, 0x18).unwrap();
    assert_eq!(vl, 0);
    assert_eq!(cpu32.csr.vtype, 1u64 << 63);
}

#[test]
fn test_rvv_integer_alu_mul_div_macc_carry_fixedpoint() {
    let mut cpu = RiscvCpu::new_with_model(RiscvCpuModel::MaxRv64);
    let mut mem = vec![0u8; 4096];

    // Configure SEW=32, LMUL=1, vl=4.
    let vset = enc_vsetivli(0, 4, 0x10);
    // Load v1 = [10, -20, i32::MIN, 0x7fff_ffff], v2 = [3, -1, -1, 10]
    let v1_vals: [u32; 4] = [10, (-20i32) as u32, i32::MIN as u32, 0x7fff_ffff];
    let v2_vals: [u32; 4] = [3, (-1i32) as u32, (-1i32) as u32, 10];
    for (i, (&a, &b)) in v1_vals.iter().zip(v2_vals.iter()).enumerate() {
        cpu.vec.set_elem_u64(1, i, 4, 16, u64::from(a));
        cpu.vec.set_elem_u64(2, i, 4, 16, u64::from(b));
        cpu.vec.set_elem_u64(5, i, 4, 16, 100);
    }

    let insns = [
        vset,
        // v3 = v1 + v2 (vadd.vv)
        enc_opv(0x00, 1, 1, 2, 0b000, 3),
        // v4 = v1 / v2 signed (vdiv.vv): [3, 20, i32::MIN, 0x0ccc_cccc]
        enc_opv(0x21, 1, 1, 2, 0b010, 4),
        // v5 = v5 + v2 * v1 (vmacc.vv): [130, 120, 100 + i32::MIN, ...]
        enc_opv(0x2d, 1, 1, 2, 0b010, 5),
        // v6 = vsadd.vv v1, v2 (lane 3 saturates 0x7fffffff + 10 -> 0x7fffffff)
        enc_opv(0x21, 1, 1, 2, 0b000, 6),
        // v7 = vmslt.vv v1, v2 (signed <): [-20 < -1, MIN < -1] -> bits 1,2
        enc_opv(0x1b, 1, 1, 2, 0b000, 7),
        // v0 = 0b0101 mask, v8 = vmerge.vvm v1, v2, v0 -> [v2[0], v1[1], v2[2], v1[3]]
    ];
    let exit = run_rvv_tb(&mut cpu, &insns, &mut mem);
    assert_eq!(exit, 0);

    assert_eq!(cpu.vec.get_elem_u64(3, 0, 4, 16), 13);
    assert_eq!(cpu.vec.get_elem_i64(3, 1, 4, 16), -21);
    assert_eq!(cpu.vec.get_elem_i64(4, 0, 4, 16), 3);
    assert_eq!(cpu.vec.get_elem_i64(4, 1, 4, 16), 20);
    assert_eq!(cpu.vec.get_elem_i64(4, 2, 4, 16), i64::from(i32::MIN));
    assert_eq!(cpu.vec.get_elem_i64(5, 0, 4, 16), 130);
    assert_eq!(cpu.vec.get_elem_i64(5, 1, 4, 16), 120);
    assert_eq!(cpu.vec.get_elem_u64(6, 3, 4, 16), 0x7fff_ffff);
    assert_eq!(cpu.csr.vxsat, 1);
    assert_eq!(cpu.vec.read_byte(7, 0) & 0xf, 0b0110);

    // Carry-in/out & vmerge.
    cpu.vec.write_byte(0, 0, 0b0101);
    let insns2 = [
        // v8 = vmerge.vvm v1, v2, v0
        enc_opv(0x17, 0, 1, 2, 0b000, 8),
        // v9 = vadc.vvm v1, v2, v0
        enc_opv(0x10, 0, 1, 2, 0b000, 9),
        // v10 = vmadc.vvm v1, v2, v0 (carry out)
        enc_opv(0x11, 0, 1, 2, 0b000, 10),
    ];
    let exit = run_rvv_tb(&mut cpu, &insns2, &mut mem);
    assert_eq!(exit, 0);
    assert_eq!(cpu.vec.get_elem_u64(8, 0, 4, 16), 3);
    assert_eq!(cpu.vec.get_elem_i64(8, 1, 4, 16), -20);
    assert_eq!(cpu.vec.get_elem_i64(8, 2, 4, 16), -1);
    assert_eq!(cpu.vec.get_elem_u64(9, 0, 4, 16), 14); // 10 + 3 + 1
    assert!(cpu.vec.mask_bit(10, 1)); // (-20u) + (-1u) overflows u32
}

#[test]
fn test_rvv_widening_narrowing_and_overlap_checks() {
    let mut cpu = RiscvCpu::new_with_model(RiscvCpuModel::MaxRv64);
    let mut mem = vec![0u8; 4096];

    // SEW=16, LMUL=1, vl=4 -> widening target is SEW=32, EMUL=2 (2 regs).
    for i in 0..4usize {
        cpu.vec.set_elem_u64(2, i, 2, 16, (1000 + i as u64) * 10);
        cpu.vec.set_elem_u64(3, i, 2, 16, 2000 + i as u64);
    }

    let insns = [
        enc_vsetivli(0, 4, 0x08), // SEW=16, LMUL=1
        // v4..v5 = vwmulu.vv v2, v3 (funct6=0x38, OPMVV)
        enc_opv(0x38, 1, 2, 3, 0b010, 4),
        // v6 = vnclipu.wi v4, 10 (funct6=0x2e, OPIVI, uimm=10)
        enc_opv(0x2e, 1, 4, 10, 0b011, 6),
    ];
    let exit = run_rvv_tb(&mut cpu, &insns, &mut mem);
    assert_eq!(exit, 0);
    assert_eq!(cpu.vec.get_elem_u64(4, 0, 4, 16), 10_000 * 2_000);
    assert_eq!(cpu.vec.get_elem_u64(4, 3, 4, 16), 10_030 * 2_003);
    // 20_000_000 >> 10 = 19531 (fits in u16 without saturation).
    assert_eq!(cpu.vec.get_elem_u64(6, 0, 2, 16), 19531);

    // Unaligned widening destination (vd = 5 with EMUL=2) MUST trap.
    let exit =
        run_rvv_tb(&mut cpu, &[enc_opv(0x38, 1, 2, 3, 0b010, 5)], &mut mem);
    assert_eq!(exit, EXCP_UNDEF);

    // Masked destination vd == 0 MUST trap for non-mask output.
    let exit =
        run_rvv_tb(&mut cpu, &[enc_opv(0x00, 0, 2, 3, 0b000, 0)], &mut mem);
    assert_eq!(exit, EXCP_UNDEF);
}

#[test]
fn test_rvv_mask_ops_permute_and_reductions() {
    let mut cpu = RiscvCpu::new_with_model(RiscvCpuModel::MaxRv64);
    let mut mem = vec![0u8; 4096];

    cpu.vec.write_byte(1, 0, 0b1010_0100);
    cpu.vec.write_byte(2, 0, 0b1100_0110);

    let insns = [
        enc_vsetivli(0, 8, 0x08), // SEW=16, LMUL=1, vl=8
        // v3 = vmand.mm v1, v2 (0b1000_0100)
        enc_opv(0x19, 1, 1, 2, 0b010, 3),
        // x10 = vcpop.m v3 (2)
        enc_opv(0x10, 1, 3, 0x10, 0b010, 10),
        // x11 = vfirst.m v3 (2)
        enc_opv(0x10, 1, 3, 0x11, 0b010, 11),
        // v4 = vmsbf.m v3 (bits 0,1 set -> 0b0000_0011)
        enc_opv(0x14, 1, 3, 0x01, 0b010, 4),
        // v5 = viota.m v3 ([0, 0, 0, 1, 1, 1, 1, 1])
        enc_opv(0x14, 1, 3, 0x10, 0b010, 5),
        // v6 = vid.v ([0, 1, 2, 3, 4, 5, 6, 7])
        enc_opv(0x14, 1, 0, 0x11, 0b010, 6),
        // v7 = vcompress.vm v6, v3 -> [2, 7, ...]
        enc_opv(0x17, 1, 6, 3, 0b010, 7),
        // v8 = vredsum.vs v6, v5 (init=v5[0]=0, sum(0..8)=28)
        enc_opv(0x00, 1, 6, 5, 0b010, 8),
        // x12 = vmv.x.s v8 (28)
        enc_opv(0x10, 1, 8, 0x00, 0b010, 12),
        // v9 = vslidedown.vi v6, 3 -> [3, 4, 5, 6, 7, 0, 0, 0]
        enc_opv(0x0f, 1, 6, 3, 0b011, 9),
        // v10 = vrgather.vv v6, v9 -> [3, 4, 5, 6, 7, 0, 0, 0]
        enc_opv(0x0c, 1, 6, 9, 0b000, 10),
    ];
    let exit = run_rvv_tb(&mut cpu, &insns, &mut mem);
    assert_eq!(exit, 0);
    assert_eq!(cpu.gpr[10], 2);
    assert_eq!(cpu.gpr[11], 2);
    assert_eq!(cpu.vec.read_byte(4, 0), 0b0000_0011);
    assert_eq!(cpu.vec.get_elem_u64(5, 3, 2, 16), 1);
    assert_eq!(cpu.vec.get_elem_u64(7, 0, 2, 16), 2);
    assert_eq!(cpu.vec.get_elem_u64(7, 1, 2, 16), 7);
    assert_eq!(cpu.gpr[12], 28);
    assert_eq!(cpu.vec.get_elem_u64(10, 0, 2, 16), 3);
    assert_eq!(cpu.vec.get_elem_u64(10, 5, 2, 16), 0);

    // Whole-register move vmv1r.v respects vstart scaled by SEW and traps
    // when vill == 1 (RVV §3.4.4, §16.6).
    cpu.vec.vreg[12] = [0xaaaa_aaaa_aaaa_aaaa; 4];
    cpu.vec.vreg[14] = [0x5555_5555_5555_5555; 4];
    cpu.csr.vtype = 0x10; // SEW=32, LMUL=1
    cpu.csr.vstart = 1; // preserves first 4 bytes of vd
    let exit =
        run_rvv_tb(&mut cpu, &[enc_opv(0x27, 1, 14, 0, 0b011, 12)], &mut mem);
    assert_eq!(exit, 0);
    assert_eq!(cpu.vec.get_elem_u64(12, 0, 4, 16), 0xaaaa_aaaa);
    assert_eq!(cpu.vec.get_elem_u64(12, 1, 4, 16), 0x5555_5555);
    cpu.csr.vtype = 1u64 << 63; // vill = 1
    let exit =
        run_rvv_tb(&mut cpu, &[enc_opv(0x27, 1, 6, 1, 0b011, 12)], &mut mem);
    assert_eq!(exit, EXCP_UNDEF);
}

#[test]
fn test_rvv_float_zvfhmin_estimates_and_reductions() {
    let mut cpu = RiscvCpu::new_with_model(RiscvCpuModel::MaxRv64);
    let mut mem = vec![0u8; 4096];

    // Load v1 = [1.0f32, 4.0, 9.0, 16.0], v2 = [2.0f32, 0.5, 3.0, 4.0]
    let a = [1.0f32, 4.0, 9.0, 16.0];
    let b = [2.0f32, 0.5, 3.0, 4.0];
    for i in 0..4 {
        cpu.vec.set_elem_u64(1, i, 4, 16, u64::from(a[i].to_bits()));
        cpu.vec.set_elem_u64(2, i, 4, 16, u64::from(b[i].to_bits()));
        cpu.vec
            .set_elem_u64(3, i, 4, 16, u64::from(10.0f32.to_bits()));
    }
    cpu.vec
        .set_elem_u64(4, 0, 4, 16, u64::from(0.0f32.to_bits()));

    let insns = [
        enc_vsetivli(0, 4, 0x10), // SEW=32, LMUL=1, vl=4
        // v3 = vfmacc.vv v1, v2 -> v3 + v2 * v1 = [12, 12, 37, 74]
        enc_opv(0x2c, 1, 1, 2, 0b001, 3),
        // v5 = vfsqrt.v v1 -> [1, 2, 3, 4]
        enc_opv(0x13, 1, 1, 0, 0b001, 5),
        // v6 = vfrsqrt7.v v1 (lane 1: ~0.5)
        enc_opv(0x13, 1, 1, 4, 0b001, 6),
        // v7 = vfrec7.v v2 (lane 0: ~0.5)
        enc_opv(0x13, 1, 2, 5, 0b001, 7),
        // v8 = vfredosum.vs v3, v4 -> 12 + 12 + 37 + 74 = 135.0
        enc_opv(0x03, 1, 3, 4, 0b001, 8),
        // f1 = vfmv.f.s v8 (NaN-boxed f32)
        enc_opv(0x10, 1, 8, 0, 0b001, 1),
    ];
    let exit = run_rvv_tb(&mut cpu, &insns, &mut mem);
    assert_eq!(exit, 0);

    assert_eq!(
        f32::from_bits(cpu.vec.get_elem_u64(3, 3, 4, 16) as u32),
        74.0
    );
    assert_eq!(
        f32::from_bits(cpu.vec.get_elem_u64(5, 2, 4, 16) as u32),
        3.0
    );
    let rsqrt4 = f32::from_bits(cpu.vec.get_elem_u64(6, 1, 4, 16) as u32);
    assert!((rsqrt4 - 0.5).abs() < 0.01);
    let rec2 = f32::from_bits(cpu.vec.get_elem_u64(7, 0, 4, 16) as u32);
    assert!((rec2 - 0.5).abs() < 0.01);
    assert_eq!(cpu.fpr[1] >> 32, 0xffff_ffff);
    assert_eq!(f32::from_bits(cpu.fpr[1] as u32), 135.0);
    assert_eq!(cpu.csr.mstatus & MSTATUS_FS, MSTATUS_FS);

    // Zvfhmin: vfncvt.f.f.w (f32 -> f16) and vfwcvt.f.f.v (f16 -> f32).
    // SEW=16, LMUL=1, vl=4; wide source is v1..v2 (even-aligned? Use v2!).
    for i in 0..4 {
        cpu.vec.set_elem_u64(2, i, 4, 16, u64::from(a[i].to_bits()));
    }
    let insns_zvfhmin = [
        enc_vsetivli(0, 4, 0x08), // SEW=16, LMUL=1
        // v1 = vfncvt.f.f.w v2 (f32 -> f16)
        enc_opv(0x12, 1, 2, 20, 0b001, 1),
        // v4..v5 = vfwcvt.f.f.v v1 (f16 -> f32)
        enc_opv(0x12, 1, 1, 12, 0b001, 4),
    ];
    let exit = run_rvv_tb(&mut cpu, &insns_zvfhmin, &mut mem);
    assert_eq!(exit, 0);
    assert_eq!(cpu.vec.get_elem_u64(1, 0, 2, 16), 0x3c00); // 1.0f16
    assert_eq!(cpu.vec.get_elem_u64(1, 3, 2, 16), 0x4c00); // 16.0f16
    assert_eq!(
        f32::from_bits(cpu.vec.get_elem_u64(4, 3, 4, 16) as u32),
        16.0
    );

    // FS = Off MUST trap FP vector instructions.
    cpu.csr.mstatus &= !MSTATUS_FS;
    let exit = run_rvv_tb(
        &mut cpu,
        &[enc_vsetivli(0, 4, 0x10), enc_opv(0x00, 1, 1, 2, 0b001, 3)],
        &mut mem,
    );
    assert_eq!(exit, EXCP_UNDEF);
}

#[test]
fn test_rvv_zvbb_vector_bitmanip() {
    let mut cpu = RiscvCpu::new_with_model(RiscvCpuModel::MaxRv64);
    let mut mem = vec![0u8; 4096];

    cpu.vec.set_elem_u64(1, 0, 8, 16, 0x0123_4567_89ab_cdef);
    cpu.vec.set_elem_u64(1, 1, 8, 16, 0x0000_0000_0000_0080);
    cpu.vec.set_elem_u64(2, 0, 8, 16, 0x00ff_00ff_00ff_00ff);
    cpu.vec.set_elem_u64(2, 1, 8, 16, 0x0000_0000_0000_000f);

    let insns = [
        enc_vsetivli(0, 2, 0x18), // SEW=64, LMUL=1, vl=2
        // v3 = vandn.vv v1, v2
        enc_opv(0x01, 1, 1, 2, 0b000, 3),
        // v4 = vrev8.v v1
        enc_opv(0x12, 1, 1, 0x09, 0b010, 4),
        // v5 = vclz.v v1
        enc_opv(0x12, 1, 1, 0x0c, 0b010, 5),
        // v6 = vctz.v v1
        enc_opv(0x12, 1, 1, 0x0d, 0b010, 6),
        // v7 = vcpop.v v1
        enc_opv(0x12, 1, 1, 0x0e, 0b010, 7),
        // v8 = vror.vi v1, 40 (funct6 = 0x15 for bit5=1, uimm = 8)
        enc_opv(0x15, 1, 1, 8, 0b011, 8),
    ];
    let exit = run_rvv_tb(&mut cpu, &insns, &mut mem);
    assert_eq!(exit, 0);
    assert_eq!(
        cpu.vec.get_elem_u64(3, 0, 8, 16),
        0x0123_4567_89ab_cdef & !0x00ff_00ff_00ff_00ff
    );
    assert_eq!(
        cpu.vec.get_elem_u64(4, 0, 8, 16),
        0x0123_4567_89ab_cdefu64.swap_bytes()
    );
    assert_eq!(cpu.vec.get_elem_u64(5, 1, 8, 16), 56);
    assert_eq!(cpu.vec.get_elem_u64(6, 1, 8, 16), 7);
    assert_eq!(cpu.vec.get_elem_u64(7, 1, 8, 16), 1);
    assert_eq!(
        cpu.vec.get_elem_u64(8, 0, 8, 16),
        0x0123_4567_89ab_cdefu64.rotate_right(40)
    );

    // Zvbb disabled MUST reject vandn.vv with EXCP_UNDEF.
    cpu.profile.cfg.ext_zvbb = false;
    let exit =
        run_rvv_tb(&mut cpu, &[enc_opv(0x01, 1, 1, 2, 0b000, 3)], &mut mem);
    assert_eq!(exit, EXCP_UNDEF);
}

#[test]
fn test_rvv_memory_modes_segments_fof_and_fullsystem_vstart_restart() {
    let mut cpu = RiscvCpu::new_with_model(RiscvCpuModel::MaxRv64);
    let mut mem = vec![0u8; 4096];

    // Write interleaved (x, y) pairs at offset 0x100 for vlseg2e32.v.
    for i in 0..4u32 {
        let off = 0x100 + (i as usize) * 8;
        mem[off..off + 4].copy_from_slice(&(100 + i).to_le_bytes());
        mem[off + 4..off + 8].copy_from_slice(&(200 + i).to_le_bytes());
    }
    cpu.gpr[10] = 0x100;
    cpu.gpr[11] = 0x200;
    cpu.gpr[12] = 8; // stride = 8 bytes

    let insns = [
        enc_vsetivli(0, 4, 0x10), // SEW=32, LMUL=1, vl=4
        // vlseg2e32.v v2, (x10) -> v2=[100..103], v3=[200..203]
        enc_vmem(false, 2, 0b00, 1, 0x00, 10, 6, 2),
        // vsse32.v v3, (x11), x12 (strided store)
        enc_vmem(true, 1, 0b10, 1, 12, 11, 6, 3),
    ];
    let exit = run_rvv_tb(&mut cpu, &insns, &mut mem);
    assert_eq!(exit, 0);
    for i in 0..4u32 {
        assert_eq!(
            cpu.vec.get_elem_u64(2, i as usize, 4, 16),
            u64::from(100 + i)
        );
        assert_eq!(
            cpu.vec.get_elem_u64(3, i as usize, 4, 16),
            u64::from(200 + i)
        );
        let off = 0x200 + (i as usize) * 8;
        let stored = u32::from_le_bytes(mem[off..off + 4].try_into().unwrap());
        assert_eq!(stored, 200 + i);
    }

    // Indexed load vluxei32.v with byte offsets [24, 16, 8, 0] from 0x100.
    for i in 0..4usize {
        cpu.vec.set_elem_u64(4, i, 4, 16, ((3 - i) * 8) as u64);
    }
    let exit = run_rvv_tb(
        &mut cpu,
        &[enc_vmem(false, 1, 0b01, 1, 4, 10, 6, 5)],
        &mut mem,
    );
    assert_eq!(exit, 0);
    assert_eq!(cpu.vec.get_elem_u64(5, 0, 4, 16), 103);
    assert_eq!(cpu.vec.get_elem_u64(5, 3, 4, 16), 100);

    // Fault-only-first vle32ff.v straddling end of RAM (4096 - 8 = 0xff8):
    // 2 elements succeed, element 2 faults -> vl trimmed to 2 without trap!
    mem[0xff8..0xffc].copy_from_slice(&0x1111_2222u32.to_le_bytes());
    mem[0xffc..0x1000].copy_from_slice(&0x3333_4444u32.to_le_bytes());
    cpu.gpr[10] = 0xff8;
    let exit = run_rvv_tb(
        &mut cpu,
        &[
            enc_vsetivli(0, 4, 0x10),
            enc_vmem(false, 1, 0b00, 1, 0x10, 10, 6, 6),
        ],
        &mut mem,
    );
    assert_eq!(exit, 0);
    assert_eq!(cpu.csr.vl, 2);
    assert_eq!(cpu.csr.vstart, 0);
    assert_eq!(cpu.vec.get_elem_u64(6, 0, 4, 16), 0x1111_2222);
    assert_eq!(cpu.vec.get_elem_u64(6, 1, 4, 16), 0x3333_4444);

    // Full-system machina_rvv_mem with PMP denying element 2, verifying
    // exact vstart=2 fault and clean restart after opening PMP.
    let ram = Arc::new(RamBlock::new(8192));
    let mut root = MemoryRegion::container("root", u64::MAX);
    root.add_subregion(
        MemoryRegion::ram_from_block("ram", Arc::clone(&ram)),
        GPA::new(0x1000),
    );
    let aspace = Arc::new(AddressSpace::new(root));
    for i in 0..4u32 {
        aspace.write(GPA::new(0x1ff8 + u64::from(i) * 4), 4, u64::from(50 + i));
    }
    let mut fc = FullSystemCpu::new(
        RiscvCpu::new_with_model(RiscvCpuModel::MaxRv64),
        ram,
        0x1000,
        Arc::new(AtomicU64::new(0)),
        Arc::new(WfiWaker::new()),
        Some(Arc::clone(&aspace)),
        Arc::new(AtomicBool::new(true)),
    );
    // PMP entry 0: allow page 0x1000..0x2000 (NAPOT 4K, RWX) for S-mode.
    fc.cpu
        .try_csr_write(0x3b0, (0x1000u64 >> 2) | 0x1ff)
        .unwrap();
    fc.cpu.try_csr_write(0x3a0, 0x1f).unwrap();
    fc.cpu.set_priv(PrivLevel::Supervisor);
    fc.cpu.csr.vtype = 0x10; // SEW=32, LMUL=1
    fc.cpu.csr.vl = 4;
    fc.cpu.gpr[10] = 0x1ff8; // elems 0,1 in 0x1000 page; elems 2,3 in 0x2000

    let vle32 = enc_vmem(false, 1, 0b00, 1, 0x00, 10, 6, 7);
    let status = machina_rvv_mem(&mut fc, u64::from(vle32));
    assert_eq!(status, 1); // LoadAccessFault at elem 2
    assert_eq!(fc.cpu.csr.mcause, 5);
    assert_eq!(fc.cpu.csr.mtval, 0x2000);
    assert_eq!(fc.cpu.csr.vstart, 2);
    assert_eq!(fc.cpu.vec.get_elem_u64(7, 0, 4, 16), 50);
    assert_eq!(fc.cpu.vec.get_elem_u64(7, 1, 4, 16), 51);

    // Open PMP for 0x2000..0x3000 and re-execute from vstart=2!
    fc.cpu.set_priv(PrivLevel::Machine);
    fc.cpu
        .try_csr_write(0x3b1, (0x2000u64 >> 2) | 0x1ff)
        .unwrap();
    fc.cpu.try_csr_write(0x3a0, 0x1f1f).unwrap();
    fc.cpu.set_priv(PrivLevel::Supervisor);

    let status2 = machina_rvv_mem(&mut fc, u64::from(vle32));
    assert_eq!(status2, 0);
    assert_eq!(fc.cpu.csr.vstart, 0);
    assert_eq!(fc.cpu.vec.get_elem_u64(7, 2, 4, 16), 52);
    assert_eq!(fc.cpu.vec.get_elem_u64(7, 3, 4, 16), 53);
}

#[test]
fn test_rvv_round6b_review_regressions() {
    use machina_guest_riscv::riscv::csr::{
        CSR_MHPMEVENT3, CSR_MIDELEG, CSR_MSTATEEN0, CSR_SIP, CSR_SIREG,
        CSR_SISELECT, MSTATEEN_CSRIND, MSTATEEN_SE0,
    };

    let mut cpu = RiscvCpu::new_with_model(RiscvCpuModel::MaxRv64);
    let mut mem = vec![0u8; 4096];

    // 1. Exact vfrec7 bit pattern for all 128 table indices, including
    //    index 117 (0x3ff5_0000 -> 0x3f05_0000).
    cpu.csr.vtype = 0x10; // SEW=32, LMUL=1
    cpu.csr.vl = 1;
    for idx in 0..128u32 {
        let input = 0x3f80_0000u32 | (idx << 16);
        let expected_sig =
            ((32768.0f64 / (128.0 + f64::from(idx) + 0.5) + 0.5) as u32) - 128;
        let expected = 0x3f00_0000u32 | (expected_sig << 16);
        cpu.vec.set_elem_u64(1, 0, 4, 16, u64::from(input));
        let exit =
            run_rvv_tb(&mut cpu, &[enc_opv(0x13, 1, 1, 5, 0b001, 2)], &mut mem);
        assert_eq!(exit, 0);
        assert_eq!(
            cpu.vec.get_elem_u64(2, 0, 4, 16) as u32,
            expected,
            "vfrec7 mismatch at idx {idx}"
        );
    }

    // 2. All 8 FMA variants with vs1=2.0, vs2=3.0, vd=5.0 ->
    //    [13, -13, 7, -7, 11, -11, 1, -1].
    let expected_fma = [13.0f32, -13.0, 7.0, -7.0, 11.0, -11.0, 1.0, -1.0];
    for (k, &exp) in expected_fma.iter().enumerate() {
        cpu.vec
            .set_elem_u64(1, 0, 4, 16, u64::from(2.0f32.to_bits()));
        cpu.vec
            .set_elem_u64(2, 0, 4, 16, u64::from(3.0f32.to_bits()));
        cpu.vec
            .set_elem_u64(3, 0, 4, 16, u64::from(5.0f32.to_bits()));
        let f6 = 0x28 + k as u32;
        let exit =
            run_rvv_tb(&mut cpu, &[enc_opv(f6, 1, 2, 1, 0b001, 3)], &mut mem);
        assert_eq!(exit, 0);
        assert_eq!(
            f32::from_bits(cpu.vec.get_elem_u64(3, 0, 4, 16) as u32),
            exp
        );
    }

    // 3. Directed rounding of |x| < 0.5 in vfcvt.x.f.v:
    //    RUP(+0.25) -> 1, NX; RDN(-0.25) -> -1, NX.
    cpu.frm = 3; // RUP
    cpu.fflags = 0;
    cpu.vec
        .set_elem_u64(1, 0, 4, 16, u64::from(0.25f32.to_bits()));
    assert_eq!(
        run_rvv_tb(&mut cpu, &[enc_opv(0x12, 1, 1, 1, 0b001, 2)], &mut mem),
        0
    );
    assert_eq!(cpu.vec.get_elem_i64(2, 0, 4, 16), 1);
    assert_eq!(cpu.fflags, 1); // NX

    cpu.frm = 2; // RDN
    cpu.fflags = 0;
    cpu.vec
        .set_elem_u64(1, 0, 4, 16, u64::from((-0.25f32).to_bits()));
    assert_eq!(
        run_rvv_tb(&mut cpu, &[enc_opv(0x12, 1, 1, 1, 0b001, 2)], &mut mem),
        0
    );
    assert_eq!(cpu.vec.get_elem_i64(2, 0, 4, 16), -1);
    assert_eq!(cpu.fflags, 1); // NX

    // 4. Narrowing vfncvt.x.f.w(32767.5) at SEW=16 raises ONLY NV (no NX).
    cpu.frm = 0; // RNE
    cpu.fflags = 0;
    cpu.csr.vtype = 0x08; // SEW=16, LMUL=1
    cpu.csr.vl = 1;
    cpu.vec
        .set_elem_u64(2, 0, 4, 16, u64::from(32767.5f32.to_bits()));
    assert_eq!(
        run_rvv_tb(&mut cpu, &[enc_opv(0x12, 1, 2, 17, 0b001, 1)], &mut mem),
        0
    );
    assert_eq!(cpu.vec.get_elem_u64(1, 0, 2, 16), 0x7fff);
    assert_eq!(cpu.fflags, 1 << 4); // NV only!

    // 4b. Narrowing vfncvt.xu.f.w and vfncvt.rtz.xu.f.w at SEW=16 clip
    //     negative out-of-range inputs (-1.0, -inf) to 0 with NV, while
    //     positive overflow (+inf, 70000.0) and NaN clip to u16::MAX with NV.
    for rs1 in [16u32, 22u32] {
        for &(input, expected, expected_flags) in &[
            (-1.0f32, 0u64, 1u64 << 4),
            (f32::NEG_INFINITY, 0u64, 1u64 << 4),
            (f32::INFINITY, u64::from(u16::MAX), 1u64 << 4),
            (f32::NAN, u64::from(u16::MAX), 1u64 << 4),
            (70000.0f32, u64::from(u16::MAX), 1u64 << 4),
            (-0.25f32, 0u64, 1u64), // rounds to 0 -> NX only
        ] {
            cpu.frm = 0; // RNE
            cpu.fflags = 0;
            cpu.csr.vtype = 0x08; // SEW=16, LMUL=1
            cpu.csr.vl = 1;
            cpu.vec
                .set_elem_u64(2, 0, 4, 16, u64::from(input.to_bits()));
            assert_eq!(
                run_rvv_tb(
                    &mut cpu,
                    &[enc_opv(0x12, 1, 2, rs1, 0b001, 1)],
                    &mut mem
                ),
                0
            );
            assert_eq!(
                cpu.vec.get_elem_u64(1, 0, 2, 16),
                expected,
                "vfncvt rs1={rs1} input={input}"
            );
            assert_eq!(
                cpu.fflags, expected_flags,
                "vfncvt rs1={rs1} fflags for input={input}"
            );
        }
    }

    // 5. Zvfhmin must NOT allow vfmv.f.s at SEW=16.
    assert_eq!(
        run_rvv_tb(&mut cpu, &[enc_opv(0x10, 1, 1, 0, 0b001, 1)], &mut mem),
        EXCP_UNDEF
    );

    // 6. Legal narrowing indexed load overlap: e16,m1 vluxei32.v v4,(a0),v4.
    mem[0x100..0x102].copy_from_slice(&0x1234u16.to_le_bytes());
    mem[0x104..0x106].copy_from_slice(&0x5678u16.to_le_bytes());
    cpu.csr.vtype = 0x08; // SEW=16, LMUL=1
    cpu.csr.vl = 2;
    cpu.gpr[10] = 0x100;
    cpu.vec.set_elem_u64(4, 0, 4, 16, 0);
    cpu.vec.set_elem_u64(4, 1, 4, 16, 4);
    assert_eq!(
        run_rvv_tb(
            &mut cpu,
            &[enc_vmem(false, 1, 0b01, 1, 4, 10, 6, 4)],
            &mut mem
        ),
        0
    );
    assert_eq!(cpu.vec.get_elem_u64(4, 0, 2, 16), 0x1234);
    assert_eq!(cpu.vec.get_elem_u64(4, 1, 2, 16), 0x5678);

    // 7. Reserved overlap rejected: e32,m2 vzext.vf4 v4,v5 (src EMUL=1/2)
    //    and vmseq.vv v3,v2,v4.
    cpu.csr.vtype = 0x11; // SEW=32, LMUL=2
    cpu.csr.vl = 2;
    assert_eq!(
        run_rvv_tb(&mut cpu, &[enc_opv(0x12, 1, 5, 0x04, 0b010, 4)], &mut mem),
        EXCP_UNDEF
    );
    assert_eq!(
        run_rvv_tb(&mut cpu, &[enc_opv(0x18, 1, 2, 4, 0b000, 3)], &mut mem),
        EXCP_UNDEF
    );

    // 8. Sscofpmf SINH is bit 61, AIA sireg requires both CSRIND & AIA,
    //    and S-mode sip cannot write SEIP/STIP.
    let mut cpu_csr = RiscvCpu::new_with_model(RiscvCpuModel::MaxRv64);
    cpu_csr
        .try_csr_write(CSR_MHPMEVENT3, (1u64 << 61) | 2)
        .unwrap();
    cpu_csr
        .csr
        .advance_hpm_counters(3, 3, PrivLevel::Supervisor, true);
    assert_eq!(cpu_csr.csr.mhpmcounter[0], 0);
    cpu_csr
        .csr
        .advance_hpm_counters(3, 3, PrivLevel::Machine, true);
    assert_eq!(cpu_csr.csr.mhpmcounter[0], 3);

    cpu_csr
        .try_csr_write(CSR_MSTATEEN0, MSTATEEN_SE0 | MSTATEEN_CSRIND)
        .unwrap();
    cpu_csr.try_csr_write(CSR_MIDELEG, 0x222).unwrap();
    cpu_csr.set_priv(PrivLevel::Supervisor);
    cpu_csr.try_csr_write(CSR_SISELECT, 0x30).unwrap();
    assert!(cpu_csr.try_csr_read(CSR_SIREG).is_err());
    cpu_csr.try_csr_write(CSR_SIP, 0x222).unwrap();
    assert_eq!(cpu_csr.csr.mip & 0x222, 0x002); // only SSIP writable

    // 9. Cross-page Sv39 vector load + store fault VS=Dirty check.
    let ram = Arc::new(RamBlock::new(0x10000));
    let mut root = MemoryRegion::container("root", u64::MAX);
    root.add_subregion(
        MemoryRegion::ram_from_block("ram", Arc::clone(&ram)),
        GPA::new(0x0),
    );
    let aspace = Arc::new(AddressSpace::new(root));
    // Build Sv39 page tables at 0x4000 (L2), 0x5000 (L1), 0x6000 (L0):
    //   VA 0x1000 -> PA 0x8000 (R/W/A/D), VA 0x2000 -> PA 0xc000 (R/A).
    let pte_ptr = |pa: u64| ((pa >> 12) << 10) | 0x1;
    let pte_leaf = |pa: u64, perm: u64| ((pa >> 12) << 10) | perm;
    aspace.write(GPA::new(0x4000), 8, pte_ptr(0x5000));
    aspace.write(GPA::new(0x5000), 8, pte_ptr(0x6000));
    aspace.write(GPA::new(0x6008), 8, pte_leaf(0x8000, 0xc7)); // R|W|V|A|D
    aspace.write(GPA::new(0x6010), 8, pte_leaf(0xc000, 0x43)); // R|V|A (RO)
    aspace.write(GPA::new(0x8ffe), 2, 0xbeef);
    aspace.write(GPA::new(0xc000), 2, 0xdead);
    aspace.write(GPA::new(0x9000), 2, 0x1111); // poison contiguous page

    let mut fc = FullSystemCpu::new(
        RiscvCpu::new_with_model(RiscvCpuModel::MaxRv64),
        ram,
        0x0,
        Arc::new(AtomicU64::new(0)),
        Arc::new(WfiWaker::new()),
        Some(Arc::clone(&aspace)),
        Arc::new(AtomicBool::new(true)),
    );
    fc.cpu.try_csr_write(0x3b0, u64::MAX).unwrap();
    fc.cpu.try_csr_write(0x3a0, 0x1f).unwrap();
    fc.cpu
        .try_csr_write(0x180, (8u64 << 60) | (0x4000 >> 12))
        .unwrap();
    fc.cpu.set_priv(PrivLevel::Supervisor);
    fc.cpu.csr.vtype = 0x10;
    fc.cpu.csr.vl = 1;
    fc.cpu.gpr[10] = 0x1ffe;

    let vle32 = enc_vmem(false, 1, 0b00, 1, 0x00, 10, 6, 3);
    assert_eq!(machina_rvv_mem(&mut fc, u64::from(vle32)), 0);
    assert_eq!(fc.cpu.vec.get_elem_u64(3, 0, 4, 16), 0xdead_beef);

    // Cross-page store where page 1 is RO must fault without modifying page 0
    // and mark VS=Dirty when vstart changes.
    fc.cpu.csr.mstatus = (fc.cpu.csr.mstatus & !MSTATUS_VS) | (2 << 9); // Clean
    fc.cpu.csr.vl = 2;
    fc.cpu.gpr[10] = 0x1ffa; // elem 0 at 0x1ffa (OK), elem 1 at 0x1ffe (RO p1)
    let vse32 = enc_vmem(true, 1, 0b00, 1, 0x00, 10, 6, 3);
    assert_eq!(machina_rvv_mem(&mut fc, u64::from(vse32)), 1);
    assert_eq!(fc.cpu.csr.vstart, 1);
    assert_eq!(fc.cpu.csr.mstatus & MSTATUS_VS, MSTATUS_VS);
    assert_eq!(aspace.read(GPA::new(0x8ffe), 2), 0xbeef); // untouched!
}

#[test]
fn test_rvv_scalar_to_vector_move_honors_nonzero_vstart() {
    use machina_guest_riscv::riscv::vector::helper_rvv_op;

    let mut cpu = RiscvCpu::new_with_model(RiscvCpuModel::Rva23);
    cpu.csr.mstatus |= MSTATUS_VS | (3 << 13); // VS=Dirty, FS=Dirty
    cpu.csr.vtype = 0x10; // SEW=32, LMUL=1
    cpu.csr.vl = 4;

    // 1. vmv.s.x with 0 < vstart < vl must write element 0 and clear vstart.
    cpu.vec.set_elem_u64(4, 0, 4, 16, 0x1111_2222);
    cpu.vec.set_elem_u64(4, 1, 4, 16, 0x3333_4444);
    cpu.gpr[5] = 0xdead_beef;
    cpu.csr.vstart = 1;
    let vmv_s_x = enc_opv(0x10, 1, 0, 5, 0b110, 4);
    assert_eq!(helper_rvv_op(&mut cpu, u64::from(vmv_s_x)), 0);
    assert_eq!(cpu.vec.get_elem_u64(4, 0, 4, 16), 0xdead_beef);
    assert_eq!(cpu.vec.get_elem_u64(4, 1, 4, 16), 0x3333_4444);
    assert_eq!(cpu.csr.vstart, 0);

    // 2. vmv.s.x with vstart >= vl must leave element 0 unchanged and clear
    //    vstart.
    cpu.gpr[5] = 0xaaaa_bbbb;
    cpu.csr.vstart = 4;
    assert_eq!(helper_rvv_op(&mut cpu, u64::from(vmv_s_x)), 0);
    assert_eq!(cpu.vec.get_elem_u64(4, 0, 4, 16), 0xdead_beef);
    assert_eq!(cpu.csr.vstart, 0);

    // 3. vfmv.s.f with 0 < vstart < vl must write element 0 and clear vstart.
    let f32_val = 2.5f32.to_bits();
    cpu.vec.set_elem_u64(6, 0, 4, 16, 0x1234_5678);
    cpu.fpr[2] = 0xffff_ffff_0000_0000 | u64::from(f32_val);
    cpu.csr.vstart = 2;
    let vfmv_s_f = enc_opv(0x10, 1, 0, 2, 0b101, 6);
    assert_eq!(helper_rvv_op(&mut cpu, u64::from(vfmv_s_f)), 0);
    assert_eq!(cpu.vec.get_elem_u64(6, 0, 4, 16), u64::from(f32_val));
    assert_eq!(cpu.csr.vstart, 0);

    // 4. vfmv.s.f with vstart >= vl must leave element 0 unchanged and clear
    //    vstart.
    cpu.fpr[2] = 0xffff_ffff_0000_0000 | u64::from(9.0f32.to_bits());
    cpu.csr.vstart = 4;
    assert_eq!(helper_rvv_op(&mut cpu, u64::from(vfmv_s_f)), 0);
    assert_eq!(cpu.vec.get_elem_u64(6, 0, 4, 16), u64::from(f32_val));
    assert_eq!(cpu.csr.vstart, 0);
}
