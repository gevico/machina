//! Round 7 DBT optimization regression tests:
//! - Native AArch64 scalar FP32/FP64/FMA fast path, NaN canonicalization,
//!   signed-zero FMA signs, `fflags` accrual/clear, and `frm` switching.
//! - Native AArch64 NEON 128-bit RVV fast path, multi-page loop TLB cache,
//!   unaligned fallback, and SEW switching via `vsetivli`.
//! - Pinned self-loop register-cached SoftMMU across pages + SMC invalidation.
//! - Inline JIT `jalr` indirect-branch cache polymorphic dispatch.
//! - Shift-ALU fusion architectural fidelity.
//! - `-cpu <model>` devicetree fixup and model validation.

use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::Arc;

use machina_accel::exec::exec_loop::cpu_exec_loop;
use machina_accel::exec::{ExecEnv, ExitReason, PerCpuState};
use machina_accel::{new_host_backend, HostBackend, HostCodeGen};
use machina_core::address::GPA;
use machina_core::machine::NetdevOpts;
use machina_core::wfi::WfiWaker;
use machina_guest_riscv::riscv::cpu::{
    RiscvCpu, FFLAGS_OFFSET, JIT_EXTRA_BYTES_OFFSET, JIT_EXTRA_INSNS_OFFSET,
};
use machina_guest_riscv::riscv::cpu_model::RiscvCpuModel;
use machina_hw_core::block::BlockBackend;
use machina_hw_core::chardev::CharFrontend;
use machina_hw_core::dt::{DtBackends, PowerHandle};
use machina_hw_riscv::dt::RiscvHartDt;
use machina_memory::region::MemoryRegion;
use machina_memory::AddressSpace;
use machina_platform::{build_machine, CliFixups, HwRoot, MachineOptions};
use machina_system::cpus::{
    exit_flag_ptr_offset, riscv_soft_mmu_config, FullSystemCpu,
};

const RAM_BASE: u64 = 0x8000_0000;

fn rv_r(f7: u32, rs2: u32, rs1: u32, f3: u32, rd: u32, op: u32) -> u32 {
    (f7 << 25) | (rs2 << 20) | (rs1 << 15) | (f3 << 12) | (rd << 7) | op
}

fn rv_i(imm: i32, rs1: u32, f3: u32, rd: u32, op: u32) -> u32 {
    (((imm as u32) & 0xfff) << 20) | (rs1 << 15) | (f3 << 12) | (rd << 7) | op
}

fn rv_s(imm: i32, rs2: u32, rs1: u32, f3: u32, op: u32) -> u32 {
    let u = (imm as u32) & 0xfff;
    ((u >> 5) << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (f3 << 12)
        | ((u & 0x1f) << 7)
        | op
}

fn rv_b(imm: i32, rs2: u32, rs1: u32, f3: u32) -> u32 {
    let u = (imm as u32) & 0x1fff;
    (((u >> 12) & 1) << 31)
        | (((u >> 5) & 0x3f) << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (f3 << 12)
        | (((u >> 1) & 0xf) << 8)
        | (((u >> 11) & 1) << 7)
        | 0x63
}

fn rv_u(imm20: u32, rd: u32, op: u32) -> u32 {
    ((imm20 & 0xf_ffff) << 12) | (rd << 7) | op
}

fn rv_j(imm: i32, rd: u32) -> u32 {
    let u = (imm as u32) & 0x1f_ffff;
    (((u >> 20) & 1) << 31)
        | (((u >> 1) & 0x3ff) << 21)
        | (((u >> 11) & 1) << 20)
        | (((u >> 12) & 0xff) << 12)
        | (rd << 7)
        | 0x6f
}

fn rv_r4(
    rs3: u32,
    fmt: u32,
    rs2: u32,
    rs1: u32,
    rm: u32,
    rd: u32,
    op: u32,
) -> u32 {
    (rs3 << 27)
        | (fmt << 25)
        | (rs2 << 20)
        | (rs1 << 15)
        | (rm << 12)
        | (rd << 7)
        | op
}

fn addi(rd: u32, rs1: u32, imm: i32) -> u32 {
    rv_i(imm, rs1, 0, rd, 0x13)
}
fn add(rd: u32, rs1: u32, rs2: u32) -> u32 {
    rv_r(0, rs2, rs1, 0, rd, 0x33)
}
fn sub(rd: u32, rs1: u32, rs2: u32) -> u32 {
    rv_r(0x20, rs2, rs1, 0, rd, 0x33)
}
fn xor(rd: u32, rs1: u32, rs2: u32) -> u32 {
    rv_r(0, rs2, rs1, 4, rd, 0x33)
}
fn and_r(rd: u32, rs1: u32, rs2: u32) -> u32 {
    rv_r(0, rs2, rs1, 7, rd, 0x33)
}
fn or_r(rd: u32, rs1: u32, rs2: u32) -> u32 {
    rv_r(0, rs2, rs1, 6, rd, 0x33)
}
fn slli(rd: u32, rs1: u32, sh: u32) -> u32 {
    rv_i(sh as i32, rs1, 1, rd, 0x13)
}
fn srli(rd: u32, rs1: u32, sh: u32) -> u32 {
    rv_i(sh as i32, rs1, 5, rd, 0x13)
}
fn srai(rd: u32, rs1: u32, sh: u32) -> u32 {
    rv_i((0x400 | sh) as i32, rs1, 5, rd, 0x13)
}
fn ld(rd: u32, rs1: u32, imm: i32) -> u32 {
    rv_i(imm, rs1, 3, rd, 0x03)
}
fn sd(rs2: u32, rs1: u32, imm: i32) -> u32 {
    rv_s(imm, rs2, rs1, 3, 0x23)
}
fn sw(rs2: u32, rs1: u32, imm: i32) -> u32 {
    rv_s(imm, rs2, rs1, 2, 0x23)
}
fn bne(rs1: u32, rs2: u32, imm: i32) -> u32 {
    rv_b(imm, rs2, rs1, 1)
}
fn jalr(rd: u32, rs1: u32, imm: i32) -> u32 {
    rv_i(imm, rs1, 0, rd, 0x67)
}
fn auipc(rd: u32, imm20: u32) -> u32 {
    rv_u(imm20, rd, 0x17)
}
fn csrrw(rd: u32, csr: u32, rs1: u32) -> u32 {
    rv_i(csr as i32, rs1, 1, rd, 0x73)
}
fn csrrs(rd: u32, csr: u32, rs1: u32) -> u32 {
    rv_i(csr as i32, rs1, 2, rd, 0x73)
}
fn csrrc(rd: u32, csr: u32, rs1: u32) -> u32 {
    rv_i(csr as i32, rs1, 3, rd, 0x73)
}
fn ecall() -> u32 {
    0x0000_0073
}
fn fence_i() -> u32 {
    0x0000_100f
}

fn setup_fullsys(
    model: RiscvCpuModel,
    code: &[u32],
) -> (ExecEnv<HostBackend>, FullSystemCpu, Arc<AddressSpace>) {
    let ram_size = 2 * 1024 * 1024u64;
    let root = MemoryRegion::container("root", u64::MAX);
    let (ram_region, ram_block) = MemoryRegion::ram("ram", ram_size);
    let mut space = AddressSpace::new(root);
    space
        .root_mut()
        .add_subregion(ram_region, GPA::new(RAM_BASE));
    space.update_flat_view();
    let space = Arc::new(space);
    for (i, &w) in code.iter().enumerate() {
        assert!(ram_block.write_bytes((i * 4) as u64, &w.to_le_bytes()));
    }

    let mut backend = new_host_backend();
    backend.set_fflags_offset(FFLAGS_OFFSET as usize);
    backend.set_instret_offsets(
        JIT_EXTRA_INSNS_OFFSET as usize,
        JIT_EXTRA_BYTES_OFFSET as usize,
    );
    backend.mmio = Some(riscv_soft_mmu_config());
    backend.exit_flag_ptr_off = exit_flag_ptr_offset();
    let env = ExecEnv::new(backend);

    let mut rv = RiscvCpu::new_with_model(model);
    rv.pc = RAM_BASE;
    let shared_mip = Arc::new(AtomicU64::new(0));
    let wfi_waker = Arc::new(WfiWaker::new());
    let stop = Arc::new(AtomicBool::new(true));
    let mut cpu = FullSystemCpu::new(
        rv,
        ram_block,
        RAM_BASE,
        shared_mip,
        wfi_waker,
        Some(Arc::clone(&space)),
        stop,
    );
    cpu.set_code_pages_registry(Arc::clone(&env.shared.code_pages));
    cpu.set_atomic_lock(Arc::clone(&env.shared.atomic_lock));
    (env, cpu, space)
}

#[test]
fn test_round7_native_fp64_fp32_fma_edge_cases_and_fflags() {
    // fmv.d.x / fmv.x.d encodings:
    let fmv_d_x = |fd, rs1| rv_r(0x79, 0, rs1, 0, fd, 0x53);
    let fmv_x_d = |rd, fs1| rv_r(0x71, 0, fs1, 0, rd, 0x53);
    let fadd_d = |fd, fs1, fs2, rm| rv_r(0x01, fs2, fs1, rm, fd, 0x53);
    let fadd_s = |fd, fs1, fs2, rm| rv_r(0x00, fs2, fs1, rm, fd, 0x53);
    let fmadd_d = |fd, fs1, fs2, fs3, rm| rv_r4(fs3, 1, fs2, fs1, rm, fd, 0x43);
    let fmsub_d = |fd, fs1, fs2, fs3, rm| rv_r4(fs3, 1, fs2, fs1, rm, fd, 0x47);
    let fnmsub_d =
        |fd, fs1, fs2, fs3, rm| rv_r4(fs3, 1, fs2, fs1, rm, fd, 0x4b);
    let fnmadd_d =
        |fd, fs1, fs2, fs3, rm| rv_r4(fs3, 1, fs2, fs1, rm, fd, 0x4f);

    let code = [
        // f1 = +0.0 (a0), f2 = -0.0 (a1), f3 = +inf (a2), f4 = qNaN (a3)
        fmv_d_x(1, 10),
        fmv_d_x(2, 11),
        fmv_d_x(3, 12),
        fmv_d_x(4, 13),
        // Signed-zero FMA parity (all must yield +0.0 in RNE):
        // f5 = fmsub.d(+0, +0, +0) = +0.0
        fmsub_d(5, 1, 1, 1, 0),
        // f6 = fnmadd.d(+0, +0, -0) = +0.0
        fnmadd_d(6, 1, 1, 2, 0),
        // f7 = fnmsub.d(+0, +0, +0) = +0.0
        fnmsub_d(7, 1, 1, 1, 0),
        // 0.0 * inf + qNaN must return canonical qNaN and raise NV (0x10).
        fmadd_d(8, 1, 3, 4, 0),
        // Read fflags in the same TB right after native FP ops -> s0 (x8).
        csrrs(8, 0x001, 0),
        // Clear fflags -> must NOT be resurrected on TB exit.
        csrrw(0, 0x001, 0),
        // Unboxed f32 input in f9 (upper 32 bits == 0) -> canonical NaN-boxed.
        fmv_d_x(9, 14),
        fadd_s(10, 9, 9, 0),
        // Switch frm to RDN (2) and run dynamic fadd.d(1.0, -1e-20) -> < 1.0.
        addi(5, 0, 2),
        csrrw(0, 0x002, 5), // frm = RDN (ends TB)
        fmv_d_x(11, 15),    // 1.0
        fmv_d_x(12, 16),    // -1e-20
        fadd_d(13, 11, 12, 7),
        // Collect results into GPRs.
        fmv_x_d(20, 5),
        fmv_x_d(21, 6),
        fmv_x_d(22, 7),
        fmv_x_d(23, 8),
        fmv_x_d(24, 10),
        fmv_x_d(25, 13),
        csrrs(9, 0x001, 0), // s1 = fflags after RDN fadd.d (NX=1, NOT NV!)
        ecall(),
    ];

    let (env, mut cpu, _space) =
        setup_fullsys(RiscvCpuModel::GenericRv64, &code);
    cpu.cpu.csr.mstatus |= 1 << 13; // FS = Initial
    cpu.cpu.gpr[10] = 0.0f64.to_bits();
    cpu.cpu.gpr[11] = (-0.0f64).to_bits();
    cpu.cpu.gpr[12] = f64::INFINITY.to_bits();
    cpu.cpu.gpr[13] = 0x7ff8_0000_0000_1234; // payload qNaN
    cpu.cpu.gpr[14] = 0x0000_0000_3f80_0000; // unboxed 1.0f32
    cpu.cpu.gpr[15] = 1.0f64.to_bits();
    cpu.cpu.gpr[16] = (-1.0e-20f64).to_bits();

    let mut per_cpu = PerCpuState::new();
    let reason = cpu_exec_loop(&env.shared, &mut per_cpu, &mut cpu);
    assert!(matches!(reason, ExitReason::Ecall { .. }));

    assert_eq!(cpu.cpu.gpr[20], 0.0f64.to_bits(), "fmsub(+0,+0,+0) == +0");
    assert_eq!(cpu.cpu.gpr[21], 0.0f64.to_bits(), "fnmadd(+0,+0,-0) == +0");
    assert_eq!(cpu.cpu.gpr[22], 0.0f64.to_bits(), "fnmsub(+0,+0,+0) == +0");
    assert_eq!(
        cpu.cpu.gpr[23], 0x7ff8_0000_0000_0000,
        "0*inf+qNaN must canonicalize NaN"
    );
    assert_eq!(
        cpu.cpu.gpr[8] & 0x1f,
        0x10,
        "0*inf+qNaN must accrue NV into fflags before csrr"
    );
    assert_eq!(
        cpu.cpu.gpr[24], 0xffff_ffff_7fc0_0000,
        "unboxed f32 must yield NaN-boxed canonical f32 NaN"
    );
    assert_eq!(
        cpu.cpu.gpr[25],
        1.0f64.to_bits() - 1,
        "RDN fadd.d(1.0, -1e-20) must step down by 1 ULP"
    );
    assert_eq!(
        cpu.cpu.gpr[9] & 0x1f,
        0x01,
        "cleared NV must stay cleared; only NX raised by RDN fadd.d"
    );
}

#[test]
fn test_round7_rvv_neon_fastpath_and_slowpath_fallback() {
    let vsetivli = |rd: u32, uimm: u32, zimm: u32| -> u32 {
        (0b11 << 30)
            | ((zimm & 0x3ff) << 20)
            | ((uimm & 0x1f) << 15)
            | (0b111 << 12)
            | (rd << 7)
            | 0x57
    };
    let opv = |f6: u32, vm: u32, vs2: u32, rs1: u32, f3: u32, vd: u32| -> u32 {
        (f6 << 26)
            | (vm << 25)
            | (vs2 << 20)
            | (rs1 << 15)
            | (f3 << 12)
            | (vd << 7)
            | 0x57
    };
    let vle32 = |vd: u32, rs1: u32| -> u32 {
        (1 << 25) | (rs1 << 15) | (6 << 12) | (vd << 7) | 0x07
    };
    let vse32 = |vs3: u32, rs1: u32| -> u32 {
        (1 << 25) | (rs1 << 15) | (6 << 12) | (vs3 << 7) | 0x27
    };
    let vle64 = |vd: u32, rs1: u32| -> u32 {
        (1 << 25) | (rs1 << 15) | (7 << 12) | (vd << 7) | 0x07
    };
    let vse64 = |vs3: u32, rs1: u32| -> u32 {
        (1 << 25) | (rs1 << 15) | (7 << 12) | (vs3 << 7) | 0x27
    };

    // Loop over 2 pages (512 vectors = 8192 bytes) using fast NEON path:
    // dst[i] = (a[i] + b[i]) + a[i] * b[i]  (via vadd.vv + vmacc.vv),
    // then test unaligned slow-path fallback, then switch to SEW=64.
    let mut code = vec![
        vsetivli(0, 4, 0x10), // SEW=32, LMUL=1, vl=4
    ];
    let loop_idx = code.len();
    code.extend_from_slice(&[
        vle32(1, 10),
        vle32(2, 11),
        opv(0x00, 1, 1, 2, 0b000, 3), // vadd.vv v3, v1, v2
        opv(0x2d, 1, 1, 2, 0b010, 3), // vmacc.vv v3, v2, v1
        vse32(3, 12),
        addi(10, 10, 16),
        addi(11, 11, 16),
        addi(12, 12, 16),
        addi(13, 13, -1),
    ]);
    let br_off = ((loop_idx as i32) - (code.len() as i32)) * 4;
    code.push(bne(13, 0, br_off));
    // Unaligned vector load/store at a4 (offset +4) -> exercises slow path!
    code.extend_from_slice(&[
        vle32(4, 14),
        opv(0x02, 1, 4, 4, 0b000, 5), // vsub.vv v5, v4, v4 (= 0)
        opv(0x0b, 1, 4, 5, 0b000, 6), // vxor.vv v6, v4, v5 (= v4)
        vse32(6, 15),
        // Switch SEW=64 (zimm = 0x18) -> verify vsetivli re-dispatches flags.
        vsetivli(0, 2, 0x18),
        vle64(7, 16),
        opv(0x00, 1, 7, 7, 0b000, 8), // vadd.vv v8, v7, v7 (2 * x in 64-bit)
        vse64(8, 17),
        ecall(),
    ]);

    let (env, mut cpu, space) = setup_fullsys(RiscvCpuModel::Rva23, &code);
    let a_base = RAM_BASE + 0x10000;
    let b_base = RAM_BASE + 0x20000;
    let c_base = RAM_BASE + 0x30000;
    let count = 512usize; // 8192 bytes (2 pages)
    for i in 0..(count * 4) {
        let av = (i as u32).wrapping_mul(3).wrapping_add(1);
        let bv = (i as u32).wrapping_mul(5).wrapping_add(2);
        space.write(GPA::new(a_base + (i * 4) as u64), 4, u64::from(av));
        space.write(GPA::new(b_base + (i * 4) as u64), 4, u64::from(bv));
    }
    let u_in = RAM_BASE + 0x40004;
    let u_out = RAM_BASE + 0x41004;
    for lane in 0..4u64 {
        space.write(GPA::new(u_in + lane * 4), 4, 0x1111_0000 + lane);
    }
    let s64_in = RAM_BASE + 0x42000;
    let s64_out = RAM_BASE + 0x43000;
    space.write(GPA::new(s64_in), 8, 0x0000_0001_8000_0000);
    space.write(GPA::new(s64_in + 8), 8, 0x0000_0002_4000_0000);

    cpu.cpu.gpr[10] = a_base;
    cpu.cpu.gpr[11] = b_base;
    cpu.cpu.gpr[12] = c_base;
    cpu.cpu.gpr[13] = count as u64;
    cpu.cpu.gpr[14] = u_in;
    cpu.cpu.gpr[15] = u_out;
    cpu.cpu.gpr[16] = s64_in;
    cpu.cpu.gpr[17] = s64_out;

    let mut per_cpu = PerCpuState::new();
    let reason = cpu_exec_loop(&env.shared, &mut per_cpu, &mut cpu);
    assert!(matches!(reason, ExitReason::Ecall { .. }));

    for i in 0..(count * 4) {
        let av = (i as u32).wrapping_mul(3).wrapping_add(1);
        let bv = (i as u32).wrapping_mul(5).wrapping_add(2);
        let expected = av.wrapping_add(bv).wrapping_add(av.wrapping_mul(bv));
        let got = space.read(GPA::new(c_base + (i * 4) as u64), 4) as u32;
        assert_eq!(got, expected, "SEW=32 mismatch at lane {i}");
    }
    for lane in 0..4u64 {
        let got = space.read(GPA::new(u_out + lane * 4), 4);
        assert_eq!(got, 0x1111_0000 + lane, "unaligned lane {lane}");
    }
    assert_eq!(
        space.read(GPA::new(s64_out), 8),
        0x0000_0003_0000_0000,
        "SEW=64 lane 0 carry across 32-bit boundary"
    );
    assert_eq!(
        space.read(GPA::new(s64_out + 8), 8),
        0x0000_0004_8000_0000,
        "SEW=64 lane 1"
    );
}

#[test]
fn test_round7_self_loop_tlb_cache_and_smc_invalidation() {
    // 1. Multi-page pinned self-loop copy across 4 pages (16 KiB).
    // 2. Patch a translated instruction in RAM, execute fence.i, and verify
    //    the patched instruction executes (proving TLB_NOTDIRTY_BIT catches
    //    code-page writes even in fast_tag_mode).
    let mut code = vec![];
    let loop_idx = code.len();
    code.extend_from_slice(&[
        ld(14, 10, 0),
        addi(14, 14, 7),
        sd(14, 11, 0),
        addi(10, 10, 8),
        addi(11, 11, 8),
        addi(12, 12, -1),
    ]);
    let br_off = ((loop_idx as i32) - (code.len() as i32)) * 4;
    code.push(bne(12, 0, br_off));
    // Call helper at `target_idx` (returns a5=11), patch it to `addi a5, x0, 99`,
    // call it again -> must observe a6=11 and a7=99.
    let call1_idx = code.len();
    code.push(0); // jal ra, target
    code.push(add(16, 15, 0));
    code.push(sw(13, 18, 0)); // overwrite target insn
    code.push(fence_i());
    let call2_idx = code.len();
    code.push(0); // jal ra, target
    code.push(add(17, 15, 0));
    code.push(ecall());
    let target_idx = code.len();
    code.push(addi(15, 0, 11));
    code.push(jalr(0, 1, 0));

    code[call1_idx] = rv_j(((target_idx - call1_idx) * 4) as i32, 1);
    code[call2_idx] = rv_j(((target_idx - call2_idx) * 4) as i32, 1);

    let (env, mut cpu, space) =
        setup_fullsys(RiscvCpuModel::GenericRv64, &code);
    let src = RAM_BASE + 0x10000;
    let dst = RAM_BASE + 0x20000;
    let n = 2048usize; // 16 KiB = 4 pages
    for i in 0..n {
        space.write(GPA::new(src + (i * 8) as u64), 8, i as u64 * 13);
    }
    cpu.cpu.gpr[10] = src;
    cpu.cpu.gpr[11] = dst;
    cpu.cpu.gpr[12] = n as u64;
    cpu.cpu.gpr[13] = u64::from(addi(15, 0, 99));
    cpu.cpu.gpr[18] = RAM_BASE + (target_idx * 4) as u64;

    let mut per_cpu = PerCpuState::new();
    let reason = cpu_exec_loop(&env.shared, &mut per_cpu, &mut cpu);
    assert!(matches!(reason, ExitReason::Ecall { .. }));

    for i in 0..n {
        let got = space.read(GPA::new(dst + (i * 8) as u64), 8);
        assert_eq!(got, i as u64 * 13 + 7, "copy mismatch at {i}");
    }
    assert_eq!(cpu.cpu.gpr[16], 11, "first call before SMC");
    assert_eq!(cpu.cpu.gpr[17], 99, "second call after SMC patch");
}

#[test]
fn test_round7_inline_jalr_polymorphic_and_shift_alu_fusion() {
    // 4-target polymorphic jalr dispatch combined with shifted ALU ops.
    let mut code = vec![];
    let auipc_idx = code.len();
    code.push(auipc(14, 0));
    let patch_pos = code.len();
    code.extend_from_slice(&[0; 8]);
    let disp_idx = code.len();
    code.extend_from_slice(&[
        addi(10, 10, -1),
        bne(10, 0, 8),
        ecall(),
        rv_i(3, 13, 7, 15, 0x13), // andi t0, a3, 3
        slli(15, 15, 3),
        add(15, 11, 15),
        ld(16, 15, 0),
        addi(13, 13, 1),
        jalr(0, 16, 0),
    ]);
    let mut targets = Vec::new();
    for k in 0..4u32 {
        targets.push(code.len());
        code.extend_from_slice(&[
            slli(20, 12, 3),
            add(12, 12, 20), // shift-ALU fusion (LSL + ADD)
            srli(21, 12, 2),
            xor(12, 12, 21), // shift-ALU fusion (LSR + XOR)
            srai(22, 12, 4),
            sub(12, 12, 22), // shift-ALU fusion (ASR + SUB)
            and_r(23, 20, 21),
            or_r(24, 21, 22),
            addi(12, 12, (k + 1) as i32),
            rv_j(((disp_idx as i32) - (code.len() as i32 + 9)) * 4, 0),
        ]);
    }
    for (k, &tidx) in targets.iter().enumerate() {
        let off = ((tidx - auipc_idx) * 4) as i32;
        code[patch_pos + k * 2] = addi(15, 14, off);
        code[patch_pos + k * 2 + 1] = sd(15, 11, (k * 8) as i32);
    }

    let iters = 200u64;
    let (env, mut cpu, _space) =
        setup_fullsys(RiscvCpuModel::GenericRv64, &code);
    cpu.cpu.gpr[10] = iters + 1;
    cpu.cpu.gpr[11] = RAM_BASE + 0x10000;
    cpu.cpu.gpr[12] = 0x1234_5678;
    cpu.cpu.gpr[13] = 0;

    let mut per_cpu = PerCpuState::new();
    let reason = cpu_exec_loop(&env.shared, &mut per_cpu, &mut cpu);
    assert!(matches!(reason, ExitReason::Ecall { .. }));

    // Reference execution in Rust:
    let mut acc: u64 = 0x1234_5678;
    let mut last20 = 0u64;
    let mut last21 = 0u64;
    let mut last22 = 0u64;
    for i in 0..iters {
        let k = (i & 3) + 1;
        last20 = acc << 3;
        acc = acc.wrapping_add(last20);
        last21 = acc >> 2;
        acc ^= last21;
        last22 = ((acc as i64) >> 4) as u64;
        acc = acc.wrapping_sub(last22);
        acc = acc.wrapping_add(k);
    }
    assert_eq!(cpu.cpu.gpr[12], acc, "polymorphic jalr + shift-ALU acc");
    assert_eq!(cpu.cpu.gpr[20], last20, "shifted temp x20 must stay exact");
    assert_eq!(cpu.cpu.gpr[21], last21, "shifted temp x21 must stay exact");
    assert_eq!(cpu.cpu.gpr[22], last22, "shifted temp x22 must stay exact");
    assert_eq!(cpu.cpu.gpr[23], last20 & last21);
    assert_eq!(cpu.cpu.gpr[24], last21 | last22);
}

struct PowerBackends;

impl DtBackends for PowerBackends {
    fn drive(&self, _index: u32) -> Option<Arc<dyn BlockBackend>> {
        None
    }

    fn netdev(&self, _index: u32) -> Option<NetdevOpts> {
        None
    }

    fn chardev(&self, _path: &str) -> Option<CharFrontend> {
        None
    }

    fn power(&self) -> Option<PowerHandle> {
        Some(Arc::new(|_| {}))
    }
}

#[test]
fn test_round7_cpu_model_dt_fixup_and_validation() {
    let root = HwRoot::embedded();
    let target = root
        .resolve_target("riscv64-ref")
        .expect("resolve riscv64-ref");
    for (name, expected) in [
        ("rv64", RiscvCpuModel::GenericRv64),
        ("c908", RiscvCpuModel::TheadC908),
        ("rva22", RiscvCpuModel::Rva22),
        ("rva23", RiscvCpuModel::Rva23),
        ("max-rv64", RiscvCpuModel::MaxRv64),
    ] {
        let opts = MachineOptions {
            fixups: CliFixups {
                cpu_model: Some(name.to_string()),
                ..CliFixups::default()
            },
            ..MachineOptions::default()
        };
        let machine = build_machine(&root, &target, &opts, &PowerBackends)
            .expect("build machine");
        let hart = machine
            .device::<RiscvHartDt>("/cpus/cpu@0")
            .expect("cpu0 hart");
        assert_eq!(hart.model(), expected, "model mismatch for -cpu {name}");
    }

    let bad_opts = MachineOptions {
        fixups: CliFixups {
            cpu_model: Some("nonexistent-cpu".to_string()),
            ..CliFixups::default()
        },
        ..MachineOptions::default()
    };
    let err =
        build_machine(&root, &target, &bad_opts, &PowerBackends).unwrap_err();
    assert!(
        err.to_string().contains("nonexistent-cpu"),
        "expected unknown cpu error, got: {err}"
    );
}

#[test]
fn test_round7_fixed_env_preserved_across_jalr_const_slot_and_reset() {
    // Regression: when a constant jalr target maps to jmp_cache index 0,
    // `add entry_ptr, env, 0` folds to `mov entry_ptr, env`. Regalloc must
    // never move Fixed `env` out of its home register across `mov` or `reset`.
    let mut code = vec![0x0000_0013u32; 40]; // NOP pad to 0x8000_0080 (slot 0)
                                             // TB 0 at RAM_BASE (0x8000_0000): compute constant target 0x8000_0080
                                             // (index 0 in 64-entry jmp_cache) and jump via jalr.
    code[0] = auipc(5, 0); // t0 = 0x8000_0000
    code[1] = addi(5, 5, 0x80); // t0 = 0x8000_0080 (slot 0 -> idx == 0)
    code[2] = jalr(1, 5, 0); // jalr ra, t0, 0
                             // TB 1 at RAM_BASE + 0x80: reads/writes sp (x2, offset 16) and a0 (x10).
    code[32] = addi(2, 2, -48);
    code[33] = addi(10, 10, 7);
    code[34] = sd(10, 2, 0);
    code[35] = ld(11, 2, 0);
    code[36] = addi(2, 2, 48);
    code[37] = ecall();

    let (env, mut cpu, _space) =
        setup_fullsys(RiscvCpuModel::GenericRv64, &code);
    cpu.cpu.gpr[2] = RAM_BASE + 0x2000;
    cpu.cpu.gpr[10] = 35;

    let mut per_cpu = PerCpuState::new();
    let reason = cpu_exec_loop(&env.shared, &mut per_cpu, &mut cpu);
    assert!(matches!(reason, ExitReason::Ecall { .. }));
    assert_eq!(cpu.cpu.gpr[2], RAM_BASE + 0x2000, "sp round-trip");
    assert_eq!(cpu.cpu.gpr[10], 42, "a0 incremented");
    assert_eq!(cpu.cpu.gpr[11], 42, "reloaded value from stack");
}

#[test]
fn test_round7_optimizer_copy_invalidation_on_mov_overwrite() {
    // Regression: `mv a2, a0; ld a0, 0(a0); ld a4, 16(a2)` must invalidate
    // `a2`'s copy relationship to `a0` when `a0` is overwritten by `mov`/`ld`.
    let code = [
        addi(12, 10, 0), // mv a2, a0
        ld(10, 10, 0),   // ld a0, 0(a0) -> overwrites a0 with 0
        ld(14, 12, 16),  // ld a4, 16(a2) -> must still use old a0 + 16
        addi(13, 12, 0), // mv a3, a2
        addi(12, 0, 0),  // li a2, 0 -> overwrites a2 with const 0
        ld(15, 13, 24),  // ld a5, 24(a3) -> must still use old a2 + 24
        ecall(),
    ];

    let (env, mut cpu, space) =
        setup_fullsys(RiscvCpuModel::GenericRv64, &code);
    let base = RAM_BASE + 0x4000;
    cpu.cpu.gpr[10] = base;
    space.write(GPA::new(base), 8, 0);
    space.write(GPA::new(base + 16), 8, 0xdead_beef_cafe_1234);
    space.write(GPA::new(base + 24), 8, 0x1122_3344_5566_7788);

    let mut per_cpu = PerCpuState::new();
    let reason = cpu_exec_loop(&env.shared, &mut per_cpu, &mut cpu);
    assert!(matches!(reason, ExitReason::Ecall { .. }));
    assert_eq!(cpu.cpu.gpr[10], 0);
    assert_eq!(cpu.cpu.gpr[12], 0);
    assert_eq!(cpu.cpu.gpr[14], 0xdead_beef_cafe_1234);
    assert_eq!(cpu.cpu.gpr[15], 0x1122_3344_5566_7788);
}

#[test]
fn test_round7_frm_fcsr_csr_write_preserves_old_value_in_rd() {
    // Regression (P1 #1): csrrw/csrrs/csrrc/csrrwi on frm/fcsr must write the
    // old CSR value to rd before exiting the TB, and subsequent FP ops must
    // observe the updated rounding mode.
    let csrrwi = |rd: u32, csr: u32, zimm: u32| -> u32 {
        (csr << 20) | ((zimm & 0x1f) << 15) | (5 << 12) | (rd << 7) | 0x73
    };
    let csrrc = |rd: u32, csr: u32, rs1: u32| -> u32 {
        (csr << 20) | (rs1 << 15) | (3 << 12) | (rd << 7) | 0x73
    };
    let fadd_d = |rd: u32, rs1: u32, rs2: u32, rm: u32| -> u32 {
        rv_r(0x01, rs2, rs1, rm, rd, 0x53)
    };

    let code = [
        // Initial frm=2 (RDN), fflags=0x5 -> fcsr = (2 << 5) | 5 = 0x45.
        csrrw(10, 0x002, 11), // a0 = old frm (2); frm = a1 (3 = RUP)
        csrrs(12, 0x002, 13), // a2 = old frm (3); frm |= a3 (0)
        csrrwi(14, 0x002, 1), // a4 = old frm (3); frm = 1 (RTZ)
        csrrc(15, 0x003, 16), // a5 = old fcsr (0x25); clear bit 5 -> frm=0
        fadd_d(3, 1, 2, 7),
        ecall(),
    ];

    let (env, mut cpu, _space) =
        setup_fullsys(RiscvCpuModel::GenericRv64, &code);
    cpu.cpu.csr.mstatus |= 0x6000;
    cpu.cpu.frm = 2;
    cpu.cpu.fflags = 0x5;
    cpu.cpu.gpr[11] = 3;
    cpu.cpu.gpr[13] = 0;
    cpu.cpu.gpr[16] = 0x20;
    cpu.cpu.fpr[1] = 1.0f64.to_bits();
    cpu.cpu.fpr[2] = 2.0f64.to_bits();

    let mut per_cpu = PerCpuState::new();
    let reason = cpu_exec_loop(&env.shared, &mut per_cpu, &mut cpu);
    assert!(matches!(reason, ExitReason::Ecall { .. }));
    assert_eq!(cpu.cpu.gpr[10], 2, "csrrw frm old value");
    assert_eq!(cpu.cpu.gpr[12], 3, "csrrs frm old value");
    assert_eq!(cpu.cpu.gpr[14], 3, "csrrwi frm old value");
    assert_eq!(cpu.cpu.gpr[15], 0x25, "csrrc fcsr old value");
    assert_eq!(cpu.cpu.frm, 0, "final frm cleared to RNE");
    assert_eq!(f64::from_bits(cpu.cpu.fpr[3]), 3.0);
}

#[test]
fn test_round7_self_loop_pinned_reg_not_clobbered_by_oalias_and_instret_exact()
{
    // Regression (P1 #2 + P1 #12): self-loop using `remu` (which lowers
    // through `MovCond` oalias) must never clobber the loop-carried pinned
    // input register, and `minstret` must reflect every loop iteration.
    let remu = |rd: u32, rs1: u32, rs2: u32| -> u32 {
        rv_r(0x01, rs2, rs1, 7, rd, 0x33)
    };

    let code = [
        // 4 insns per iteration, runs 50 iterations = 200 insns:
        addi(10, 10, 1),
        remu(12, 10, 11),
        add(13, 13, 12),
        bne(10, 14, -12),
        csrrs(15, 0xB02, 0), // csrr a5, minstret
        ecall(),
    ];

    let (env, mut cpu, _space) =
        setup_fullsys(RiscvCpuModel::GenericRv64, &code);
    cpu.cpu.gpr[10] = 0;
    cpu.cpu.gpr[11] = 3;
    cpu.cpu.gpr[13] = 0;
    cpu.cpu.gpr[14] = 50;

    let mut per_cpu = PerCpuState::new();
    let reason = cpu_exec_loop(&env.shared, &mut per_cpu, &mut cpu);
    assert!(matches!(reason, ExitReason::Ecall { .. }));
    let expected_sum: u64 = (1..=50).map(|i| i % 3).sum();
    assert_eq!(cpu.cpu.gpr[10], 50, "pinned x10 preserved across remu");
    assert_eq!(cpu.cpu.gpr[13], expected_sum, "remu sum exact");
    if env.shared.backend.supports_self_loop() {
        assert_eq!(
            cpu.cpu.gpr[15], 200,
            "minstret must count all 50 * 4 = 200 pinned-loop instructions"
        );
    } else {
        assert!(
            cpu.cpu.gpr[15] >= 8,
            "minstret must count at least the unchained entry and exit TBs"
        );
    }
}

#[test]
fn test_round7_vle32ff_shortens_vl_before_subsequent_vse32() {
    // Regression (P1 #3): vle32ff.v faulting at element 2 shortens vl to 2;
    // immediately following vse32.v must write only 8 bytes, not 16.
    let vsetvli = |rd: u32, rs1: u32, zimm: u32| -> u32 {
        ((zimm & 0x7ff) << 20) | (rs1 << 15) | (7 << 12) | (rd << 7) | 0x57
    };
    let vle32ff = |vd: u32, rs1: u32| -> u32 {
        (1u32 << 25) | (0x10 << 20) | (rs1 << 15) | (6 << 12) | (vd << 7) | 0x07
    };
    let vse32 = |vs3: u32, rs1: u32| -> u32 {
        (1u32 << 25) | (rs1 << 15) | (6 << 12) | (vs3 << 7) | 0x27
    };
    let code = [
        vsetvli(5, 0, 0x010), // e32, m1 -> vl = 4
        vle32ff(1, 10),
        vse32(1, 11), // must store only 2 elements (8 bytes)
        ecall(),
    ];

    let (env, mut cpu, space) = setup_fullsys(RiscvCpuModel::Rva23, &code);
    cpu.cpu.csr.mstatus |= 0x0600; // VS = Dirty
    let src_addr = RAM_BASE + 0x2000 - 8;
    let dst_addr = RAM_BASE + 0x1000;
    space.write(GPA::new(src_addr), 4, 0x1111_2222);
    space.write(GPA::new(src_addr + 4), 4, 0x3333_4444);
    space.write(GPA::new(dst_addr), 8, 0xaaaa_aaaa_aaaa_aaaa);
    space.write(GPA::new(dst_addr + 8), 8, 0xbbbb_bbbb_bbbb_bbbb);
    let _ = cpu.cpu.try_csr_write(0x3B0, RAM_BASE >> 2);
    let _ = cpu.cpu.try_csr_write(0x3B1, (RAM_BASE + 0x2000) >> 2);
    let _ = cpu.cpu.try_csr_write(0x3A0, 0x0f << 8);
    cpu.cpu
        .pmp
        .sync_from_csr(&cpu.cpu.csr.pmpcfg, &cpu.cpu.csr.pmpaddr);
    cpu.cpu
        .set_priv(machina_guest_riscv::riscv::csr::PrivLevel::Supervisor);
    cpu.cpu.gpr[10] = src_addr;
    cpu.cpu.gpr[11] = dst_addr;

    let mut per_cpu = PerCpuState::new();
    let reason = cpu_exec_loop(&env.shared, &mut per_cpu, &mut cpu);
    assert!(matches!(reason, ExitReason::Ecall { .. }));
    assert_eq!(cpu.cpu.csr.vl, 2, "vle32ff must shorten vl to 2");
    assert_eq!(space.read(GPA::new(dst_addr), 4), 0x1111_2222);
    assert_eq!(space.read(GPA::new(dst_addr + 4), 4), 0x3333_4444);
    assert_eq!(
        space.read(GPA::new(dst_addr + 8), 8),
        0xbbbb_bbbb_bbbb_bbbb,
        "vse32 must not overwrite bytes past shortened vl"
    );
}

#[test]
fn test_round7_optimizer_invalidates_global_const_across_call() {
    // Regression (P1 #4): `fmv.d.x f1, x0; vfmv.f.s f1, v2; fmv.x.d a0, f1`
    // must not fold `f1` to constant 0 after the `vfmv.f.s` helper call.
    let vsetvli = |rd: u32, rs1: u32, zimm: u32| -> u32 {
        ((zimm & 0x7ff) << 20) | (rs1 << 15) | (7 << 12) | (rd << 7) | 0x57
    };
    let fmv_d_x_f1_x0 = (0x79u32 << 25) | (1 << 7) | 0x53;
    let vfmv_f_s_f1_v2 =
        (0x10u32 << 26) | (1 << 25) | (2 << 20) | (1 << 12) | (1 << 7) | 0x57;
    let fmv_x_d_a0_f1 = (0x71u32 << 25) | (1 << 15) | (10 << 7) | 0x53;

    let code = [
        vsetvli(5, 0, 0x018), // e64, m1
        fmv_d_x_f1_x0,
        vfmv_f_s_f1_v2,
        fmv_x_d_a0_f1,
        addi(10, 10, 1),
        ecall(),
    ];

    let (env, mut cpu, _space) = setup_fullsys(RiscvCpuModel::Rva23, &code);
    cpu.cpu.csr.mstatus |= 0x6600;
    cpu.cpu.vec.vreg[2][0] = 0x1234_5678_9abc_def0;

    let mut per_cpu = PerCpuState::new();
    let reason = cpu_exec_loop(&env.shared, &mut per_cpu, &mut cpu);
    assert!(matches!(reason, ExitReason::Ecall { .. }));
    assert_eq!(cpu.cpu.gpr[10], 0x1234_5678_9abc_def1);
}

#[test]
fn test_round7_self_loop_fflags_sync_and_after_rounding_underflow() {
    // Regression (P1 #5 + P2 #13):
    // 1. Self-loop reading `fflags` BEFORE `fdiv.d` sees `DZ` on iteration 2.
    // 2. `fmaf(-2^-149, 0.125, 2^-126)` yields `2^-126` with `fflags = NX`
    //    (0x01, NO `UF` per IEEE-754-2008 after-rounding tininess).
    // 3. Genuine subnormal underflow followed by `fmaf(-2^-149, 0.125, 2^-126)`
    //    in the same TB preserves `UF | NX` (0x03).
    let fdiv_d = |rd: u32, rs1: u32, rs2: u32, rm: u32| -> u32 {
        rv_r(0x0d, rs2, rs1, rm, rd, 0x53)
    };
    let fmul_s = |rd: u32, rs1: u32, rs2: u32, rm: u32| -> u32 {
        rv_r(0x08, rs2, rs1, rm, rd, 0x53)
    };
    let fmadd_s = |rd: u32, rs1: u32, rs2: u32, rs3: u32, rm: u32| -> u32 {
        rv_r4(rs3, 0, rs2, rs1, rm, rd, 0x43)
    };

    let code = [
        // Part A: self-loop reading fflags before fdiv.d by zero.
        csrrs(10, 0x001, 0),
        fdiv_d(3, 1, 2, 0),
        addi(11, 11, -1),
        bne(11, 0, -12),
        // Part B: clear fflags, then fmaf(-2^-149, 0.125, 2^-126).
        csrrw(0, 0x001, 0),
        fmadd_s(7, 4, 5, 6, 0),
        csrrs(12, 0x001, 0), // must be NX (0x01), NOT UF|NX (0x03)
        // Part C: genuine underflow followed in the same TB by boundary op.
        csrrw(0, 0x001, 0),
        fmul_s(10, 8, 9, 0),
        fmadd_s(11, 4, 5, 6, 0),
        csrrs(13, 0x001, 0), // must preserve UF|NX (0x03)
        ecall(),
    ];

    let nan_box =
        |f: f32| -> u64 { 0xffff_ffff_0000_0000u64 | u64::from(f.to_bits()) };
    let (env, mut cpu, _space) =
        setup_fullsys(RiscvCpuModel::GenericRv64, &code);
    cpu.cpu.csr.mstatus |= 0x6000;
    cpu.cpu.gpr[11] = 2;
    cpu.cpu.fpr[1] = 1.0f64.to_bits();
    cpu.cpu.fpr[2] = 0.0f64.to_bits();
    cpu.cpu.fpr[4] = nan_box(f32::from_bits(0x8000_0001)); // -2^-149
    cpu.cpu.fpr[5] = nan_box(0.125f32);
    cpu.cpu.fpr[6] = nan_box(f32::from_bits(0x0080_0000)); // 2^-126
    cpu.cpu.fpr[8] = nan_box(f32::from_bits(0x0080_0001));
    cpu.cpu.fpr[9] = nan_box(0.5f32);

    let mut per_cpu = PerCpuState::new();
    let reason = cpu_exec_loop(&env.shared, &mut per_cpu, &mut cpu);
    assert!(matches!(reason, ExitReason::Ecall { .. }));
    assert_eq!(cpu.cpu.gpr[10] & 0x08, 0x08, "loop iter 2 must see DZ");
    assert_eq!(cpu.cpu.fpr[7], nan_box(f32::from_bits(0x0080_0000)));
    assert_eq!(
        cpu.cpu.gpr[12], 0x01,
        "after-rounding underflow boundary must set only NX (0x01)"
    );
    assert_eq!(
        cpu.cpu.gpr[13], 0x03,
        "prior genuine UF must not be erased by subsequent boundary op"
    );
}

#[test]
fn test_round7_smc_without_fence_i_and_high_page_registry() {
    // Regression (P2 #16 + P1 #8): warm writable TLB tag on target page
    // BEFORE translating code on it, then overwrite the code page WITHOUT
    // `fence.i` and verify the patched instruction executes.
    let target_off = 0x4000usize;
    let target_addr = RAM_BASE + target_off as u64;
    let mut code = vec![0x0000_0013u32; target_off / 4 + 16];
    code[0] = sd(12, 10, 0x20); // warm write TLB on target_addr's page
    code[1] = jalr(1, 10, 0); // first call -> returns 11
    code[2] = add(15, 17, 0);
    code[3] = sw(11, 10, 0); // overwrite target_addr WITHOUT fence.i
    code[4] = jalr(1, 10, 0); // second call -> must return 77
    code[5] = ecall();

    let t = target_off / 4;
    code[t] = addi(17, 0, 11);
    code[t + 1] = jalr(0, 1, 0);

    let (env, mut cpu, _space) =
        setup_fullsys(RiscvCpuModel::GenericRv64, &code);
    cpu.cpu.gpr[10] = target_addr;
    cpu.cpu.gpr[11] = addi(17, 0, 77) as u64;
    cpu.cpu.gpr[12] = 0x55aa;

    let mut per_cpu = PerCpuState::new();
    let reason = cpu_exec_loop(&env.shared, &mut per_cpu, &mut cpu);
    assert!(matches!(reason, ExitReason::Ecall { .. }));
    assert_eq!(cpu.cpu.gpr[15], 11, "first call returned original code");
    assert_eq!(
        cpu.cpu.gpr[17], 77,
        "store without fence.i must trap via notdirty and invalidate TB"
    );

    let high_page = 0x1_0000_0000u64 >> 12;
    env.shared.code_pages.mark_code_page(high_page);
    assert!(env.shared.code_pages.is_code_page(high_page));
    env.shared.code_pages.unmark_code_page(high_page);
    assert!(!env.shared.code_pages.is_code_page(high_page));
}

#[test]
fn test_round7_cpu_model_updates_guest_dt_isa_and_mmu() {
    // Regression (P2 #14): `-cpu rva23` must update `riscv,isa` and `mmu-type`
    // in the board devicetree handed to the guest.
    let root = HwRoot::embedded();
    let target = root
        .resolve_target("riscv64-ref")
        .expect("resolve riscv64-ref");
    let opts = MachineOptions {
        fixups: CliFixups {
            cpu_model: Some("rva23".to_string()),
            ..CliFixups::default()
        },
        ..MachineOptions::default()
    };
    let machine = build_machine(&root, &target, &opts, &PowerBackends)
        .expect("build machine");
    let cpu0 = machine
        .tree()
        .node_by_path("/cpus/cpu@0")
        .expect("cpu@0 node");
    let isa = machine
        .tree()
        .get_str(cpu0, "riscv,isa")
        .expect("riscv,isa");
    let mmu = machine.tree().get_str(cpu0, "mmu-type").expect("mmu-type");
    assert!(
        isa.contains("rv64imafdcv"),
        "rva23 isa must advertise V: {isa}"
    );
    assert!(isa.contains("zvbb"), "rva23 isa must advertise zvbb: {isa}");
    assert_eq!(mmu, "riscv,sv48");
}

#[test]
fn test_round7_rvv_fast_path_invalidated_by_vstart_and_mstatus_vs_writes() {
    let vsetivli_e32_4 =
        (0b11 << 30) | (0x10 << 20) | (4 << 15) | (0b111 << 12) | 0x57;
    let vadd_v3_v1_v2 = (1 << 25) | (1 << 20) | (2 << 15) | (3 << 7) | 0x57;

    // Part 1: TB starts with vstart==0 and fast RVV enabled, writes vstart=2,
    // then executes vadd.vv in what would otherwise stay in the same TB.
    let code_vstart = [
        vsetivli_e32_4,
        // New TB starts here with tb_rvv_fast_sew != 0.
        addi(5, 0, 2),
        csrrw(0, 0x008, 5), // csrw vstart, t0
        vadd_v3_v1_v2,      // must preserve lanes 0..2 and clear vstart
        csrrs(6, 0x008, 0), // csrr t1, vstart
        ecall(),
    ];
    let (env, mut cpu, _space) =
        setup_fullsys(RiscvCpuModel::Rva23, &code_vstart);
    cpu.cpu.csr.mstatus |= (3 << 9) | (3 << 13); // VS=Dirty, FS=Dirty
    let write_vec_u32 =
        |cpu: &mut FullSystemCpu, vreg: usize, lanes: [u32; 4]| {
            cpu.cpu.vec.vreg[vreg][0] =
                u64::from(lanes[0]) | (u64::from(lanes[1]) << 32);
            cpu.cpu.vec.vreg[vreg][1] =
                u64::from(lanes[2]) | (u64::from(lanes[3]) << 32);
        };
    let read_vec_u32 = |cpu: &FullSystemCpu, vreg: usize| -> [u32; 4] {
        let lo = cpu.cpu.vec.vreg[vreg][0];
        let hi = cpu.cpu.vec.vreg[vreg][1];
        [lo as u32, (lo >> 32) as u32, hi as u32, (hi >> 32) as u32]
    };
    write_vec_u32(&mut cpu, 1, [10, 20, 30, 40]);
    write_vec_u32(&mut cpu, 2, [1, 2, 3, 4]);
    write_vec_u32(&mut cpu, 3, [99, 88, 77, 66]);

    let mut per_cpu = PerCpuState::new();
    let reason = cpu_exec_loop(&env.shared, &mut per_cpu, &mut cpu);
    assert!(matches!(reason, ExitReason::Ecall { .. }));
    assert_eq!(
        read_vec_u32(&cpu, 3),
        [99, 88, 33, 44],
        "vadd.vv after csrw vstart=2 must preserve elements before vstart"
    );
    assert_eq!(cpu.cpu.gpr[6], 0, "vadd.vv must clear vstart to 0");
    assert_eq!(cpu.cpu.csr.vstart, 0);

    // Part 2: TB starts with VS=Dirty and fast RVV enabled, disables
    // mstatus.VS via csrrc, then executes vadd.vv which must trap as illegal
    // instruction (mcause=2) instead of running native NEON.
    let trap_handler_off = 0x100usize;
    let mut code_vs_off = vec![0x0000_0013u32; trap_handler_off / 4 + 4];
    code_vs_off[0] = vsetivli_e32_4;
    // New TB starts here with tb_rvv_fast_sew != 0.
    code_vs_off[1] = addi(5, 0, 3 << 9); // MSTATUS_VS mask
    code_vs_off[2] = csrrc(0, 0x300, 5); // csrc mstatus, t0 (VS -> Off)
    code_vs_off[3] = vadd_v3_v1_v2; // must raise illegal instruction
    code_vs_off[4] = addi(7, 0, 1); // must not be reached
    code_vs_off[5] = ecall();
    // Trap handler: record mcause in x10, mepc in x11, then ecall.
    let h = trap_handler_off / 4;
    code_vs_off[h] = csrrs(10, 0x342, 0); // csrr a0, mcause
    code_vs_off[h + 1] = csrrs(11, 0x341, 0); // csrr a1, mepc
    code_vs_off[h + 2] = ecall();

    let (env2, mut cpu2, _space2) =
        setup_fullsys(RiscvCpuModel::Rva23, &code_vs_off);
    cpu2.cpu.csr.mstatus |= (3 << 9) | (3 << 13);
    cpu2.cpu.csr.mtvec = RAM_BASE + trap_handler_off as u64;
    write_vec_u32(&mut cpu2, 1, [10, 20, 30, 40]);
    write_vec_u32(&mut cpu2, 2, [1, 2, 3, 4]);
    write_vec_u32(&mut cpu2, 3, [99, 88, 77, 66]);

    let mut per_cpu2 = PerCpuState::new();
    let reason2 = cpu_exec_loop(&env2.shared, &mut per_cpu2, &mut cpu2);
    assert!(matches!(reason2, ExitReason::Ecall { .. }));
    assert_eq!(cpu2.cpu.gpr[7], 0, "instruction after trapping vadd ran");
    assert_eq!(
        cpu2.cpu.gpr[10], 2,
        "expected illegal instruction (mcause=2)"
    );
    assert_eq!(
        cpu2.cpu.gpr[11],
        RAM_BASE + 12,
        "mepc must point to the trapping vadd.vv"
    );
    assert_eq!(
        read_vec_u32(&cpu2, 3),
        [99, 88, 77, 66],
        "trapping vadd.vv must not modify destination register"
    );
}
