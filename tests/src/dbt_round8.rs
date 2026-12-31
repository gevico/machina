//! Round 8 DBT optimization regression tests:
//! - Expanded native AArch64 scalar FP fast path (`fsgnj*`, `fmin`/`fmax`,
//!   `feq`/`flt`/`fle`, `fcvt.*` in RNE/RTZ, NaN/underflow/unsigned-negative
//!   edge cases).
//! - Native AArch64 NEON 128-bit RVV floating-point fast path (`vfadd`,
//!   `vfsub`, `vfmul`, `vfdiv`, `vfsqrt`, all 8 FMA forms, canonical NaN,
//!   exact-zero fast path, IEEE-754-2008 after-rounding underflow boundary,
//!   and `mstatus.FS == Off` trap enforcement).

use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::Arc;

use machina_accel::exec::exec_loop::cpu_exec_loop;
use machina_accel::exec::{ExecEnv, ExitReason, PerCpuState};
use machina_accel::softmmu::SoftMmuConfig;
use machina_accel::{new_host_backend, HostBackend};
use machina_core::address::GPA;
use machina_core::wfi::WfiWaker;
use machina_guest_riscv::riscv::cpu::{
    RiscvCpu, FFLAGS_OFFSET, JIT_EXTRA_BYTES_OFFSET, JIT_EXTRA_INSNS_OFFSET,
};
use machina_guest_riscv::riscv::cpu_model::RiscvCpuModel;
use machina_guest_riscv::riscv::csr::{
    MSTATUS_FS, MSTATUS_VS, MSTATUS_VS_INIT,
};
use machina_guest_riscv::riscv::mmu::{tlb_offsets, TLB_SIZE};
use machina_memory::region::MemoryRegion;
use machina_memory::AddressSpace;
use machina_system::cpus::{
    fault_cause_offset, fault_pc_offset, machina_mem_read, machina_mem_write,
    neg_align_offset, tlb_ptr_offset, FullSystemCpu,
};

const RAM_BASE: u64 = 0x8000_0000;
const CAUSE_ILLEGAL_INSN: u64 = 2;
const FFLAGS_NX: u64 = 0x01;
const FFLAGS_UF: u64 = 0x02;
const FFLAGS_NV: u64 = 0x10;

fn rv_r(f7: u32, rs2: u32, rs1: u32, f3: u32, rd: u32, op: u32) -> u32 {
    (f7 << 25) | (rs2 << 20) | (rs1 << 15) | (f3 << 12) | (rd << 7) | op
}

fn rv_i(imm: i32, rs1: u32, f3: u32, rd: u32, op: u32) -> u32 {
    (((imm as u32) & 0xfff) << 20) | (rs1 << 15) | (f3 << 12) | (rd << 7) | op
}

fn csrrw(rd: u32, csr: u32, rs1: u32) -> u32 {
    rv_i(csr as i32, rs1, 1, rd, 0x73)
}

fn csrrs(rd: u32, csr: u32, rs1: u32) -> u32 {
    rv_i(csr as i32, rs1, 2, rd, 0x73)
}

fn ecall() -> u32 {
    0x0000_0073
}

fn vsetivli(rd: u32, uimm: u32, vtypei: u32) -> u32 {
    (0b11 << 30)
        | ((vtypei & 0x3ff) << 20)
        | ((uimm & 0x1f) << 15)
        | (0b111 << 12)
        | ((rd & 0x1f) << 7)
        | 0x57
}

fn opfvv(funct6: u32, vm: u32, vs2: u32, vs1: u32, vd: u32) -> u32 {
    ((funct6 & 0x3f) << 26)
        | ((vm & 1) << 25)
        | ((vs2 & 0x1f) << 20)
        | ((vs1 & 0x1f) << 15)
        | (0b001 << 12)
        | ((vd & 0x1f) << 7)
        | 0x57
}

fn setup_fullsys(
    model: RiscvCpuModel,
    code: &[u32],
) -> (ExecEnv<HostBackend>, FullSystemCpu, Box<AddressSpace>) {
    let ram_size = 2 * 1024 * 1024u64;
    let root = MemoryRegion::container("root", u64::MAX);
    let (ram_region, ram_block) = MemoryRegion::ram("ram", ram_size);
    let mut space = Box::new(AddressSpace::new(root));
    space
        .root_mut()
        .add_subregion(ram_region, GPA::new(RAM_BASE));
    space.update_flat_view();
    let ram_ptr = ram_block.as_ptr() as *const u8;
    for (i, &w) in code.iter().enumerate() {
        let bytes = w.to_le_bytes();
        // SAFETY: `ram_block` holds 2 MiB of zeroed RAM.
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                ram_block.as_ptr().add(i * 4),
                4,
            );
        }
    }

    let mut backend = new_host_backend();
    backend.set_fflags_offset(FFLAGS_OFFSET as usize);
    backend.set_instret_offsets(
        JIT_EXTRA_INSNS_OFFSET as usize,
        JIT_EXTRA_BYTES_OFFSET as usize,
    );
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
    let env = ExecEnv::new(backend);

    let mut rv = RiscvCpu::new_with_model(model);
    rv.pc = RAM_BASE;
    let shared_mip = Arc::new(AtomicU64::new(0));
    let wfi_waker = Arc::new(WfiWaker::new());
    let stop = Arc::new(AtomicBool::new(true));
    // SAFETY: `space` and `ram_ptr` outlive `cpu` within each test.
    let mut cpu = unsafe {
        FullSystemCpu::new(
            rv,
            ram_ptr,
            RAM_BASE,
            ram_size,
            shared_mip,
            wfi_waker,
            &*space as *const AddressSpace,
            stop,
        )
    };
    cpu.set_code_pages_registry(Arc::clone(&env.shared.code_pages));
    cpu.set_atomic_lock(Arc::clone(&env.shared.atomic_lock));
    (env, cpu, space)
}

#[test]
fn test_round8_scalar_fp_fsgnj_minmax_cmp_and_fcvt() {
    let fsgnj_d = |fd, fs1, fs2| rv_r(0x11, fs2, fs1, 0, fd, 0x53);
    let fsgnjn_d = |fd, fs1, fs2| rv_r(0x11, fs2, fs1, 1, fd, 0x53);
    let fsgnjx_d = |fd, fs1, fs2| rv_r(0x11, fs2, fs1, 2, fd, 0x53);
    let fsgnj_s = |fd, fs1, fs2| rv_r(0x10, fs2, fs1, 0, fd, 0x53);
    let fmin_d = |fd, fs1, fs2| rv_r(0x15, fs2, fs1, 0, fd, 0x53);
    let fmax_d = |fd, fs1, fs2| rv_r(0x15, fs2, fs1, 1, fd, 0x53);
    let feq_d = |rd, fs1, fs2| rv_r(0x51, fs2, fs1, 2, rd, 0x53);
    let flt_d = |rd, fs1, fs2| rv_r(0x51, fs2, fs1, 1, rd, 0x53);
    let fle_d = |rd, fs1, fs2| rv_r(0x51, fs2, fs1, 0, rd, 0x53);
    let fcvt_w_d = |rd, fs1, rm| rv_r(0x61, 0, fs1, rm, rd, 0x53);
    let fcvt_wu_d = |rd, fs1, rm| rv_r(0x61, 1, fs1, rm, rd, 0x53);
    let fcvt_l_d = |rd, fs1, rm| rv_r(0x61, 2, fs1, rm, rd, 0x53);
    let fcvt_lu_d = |rd, fs1, rm| rv_r(0x61, 3, fs1, rm, rd, 0x53);
    let fcvt_d_w = |fd, rs1| rv_r(0x69, 0, rs1, 0, fd, 0x53);
    let fcvt_d_wu = |fd, rs1| rv_r(0x69, 1, rs1, 0, fd, 0x53);
    let fcvt_s_d = |fd, fs1, rm| rv_r(0x20, 1, fs1, rm, fd, 0x53);
    let fcvt_d_s = |fd, fs1| rv_r(0x21, 0, fs1, 0, fd, 0x53);

    let code = [
        // f1=+0.0, f2=-0.0, f3=1.5, f4=qNaN, f5=sNaN, f6=-0.4, f7=-0.6,
        // f8=-0.9, f9=unboxed f32 (upper 32 bits != 0xffff_ffff),
        // f10=f64 just below f32 min_normal that rounds up to min_normal.
        fsgnj_d(11, 3, 2),   // -1.5
        fsgnjn_d(12, 3, 2),  // +1.5
        fsgnjx_d(13, 11, 2), // +1.5
        fsgnj_s(14, 9, 9),   // unboxed f32 -> canonical NaN-boxed
        fmin_d(15, 1, 2),    // min(+0.0, -0.0) = -0.0
        fmax_d(16, 2, 1),    // max(-0.0, +0.0) = +0.0
        fmin_d(17, 3, 4),    // min(1.5, qNaN) = 1.5 (no NV)
        feq_d(10, 1, 2),     // (+0.0 == -0.0) = 1
        feq_d(11, 3, 4),     // (1.5 == qNaN) = 0 (no NV)
        csrrs(12, 0x001, 0), // fflags before signaling ops == 0
        flt_d(13, 3, 4),     // (1.5 < qNaN) = 0 + NV
        fle_d(14, 4, 3),     // (qNaN <= 1.5) = 0 + NV
        csrrs(15, 0x001, 0), // fflags == NV
        csrrw(0, 0x001, 0),  // clear fflags
        // fcvt.wu.d(-0.4, RNE) -> 0, NX only (no NV!)
        fcvt_wu_d(16, 6, 0),
        csrrs(17, 0x001, 0),
        csrrw(0, 0x001, 0),
        // fcvt.wu.d(-0.6, RNE) -> 0, NV only (no NX!)
        fcvt_wu_d(18, 7, 0),
        csrrs(19, 0x001, 0),
        csrrw(0, 0x001, 0),
        // fcvt.wu.d(-0.9, RTZ) -> 0, NX only (no NV!)
        fcvt_wu_d(20, 8, 1),
        csrrs(21, 0x001, 0),
        csrrw(0, 0x001, 0),
        // NaN -> MAX for W/WU/L/LU (with 32-bit sign-extension for W/WU)
        fcvt_w_d(22, 4, 0),
        fcvt_wu_d(23, 4, 0),
        fcvt_l_d(24, 4, 0),
        fcvt_lu_d(25, 4, 0),
        // fcvt.d.w / fcvt.d.wu ignore upper 32 bits of GPR x26/x27
        fcvt_d_w(18, 26),
        fcvt_d_wu(19, 27),
        // fcvt.s.d after-rounding underflow boundary: rounds up to
        // f32::MIN_POSITIVE (0x0080_0000), raising NX only (no UF!).
        csrrw(0, 0x001, 0),
        fcvt_s_d(20, 10, 0),
        csrrs(28, 0x001, 0),
        // fcvt.d.s on unboxed f32 -> canonical f64 qNaN (no NV)
        csrrw(0, 0x001, 0),
        fcvt_d_s(21, 9),
        csrrs(29, 0x001, 0),
        // fmin(1.5, sNaN) -> 1.5 + NV
        fmin_d(22, 3, 5),
        csrrs(30, 0x001, 0),
        ecall(),
    ];

    let (env, mut cpu, _space) = setup_fullsys(RiscvCpuModel::Rva23, &code);
    cpu.cpu.csr.mstatus |= 1 << 13; // FS = Initial
    cpu.cpu.fpr[1] = 0.0f64.to_bits();
    cpu.cpu.fpr[2] = (-0.0f64).to_bits();
    cpu.cpu.fpr[3] = 1.5f64.to_bits();
    cpu.cpu.fpr[4] = 0x7ff8_0000_0000_0001; // non-canonical qNaN
    cpu.cpu.fpr[5] = 0x7ff0_0000_0000_0001; // sNaN
    cpu.cpu.fpr[6] = (-0.4f64).to_bits();
    cpu.cpu.fpr[7] = (-0.6f64).to_bits();
    cpu.cpu.fpr[8] = (-0.9f64).to_bits();
    cpu.cpu.fpr[9] = 0x0000_0000_3f80_0000; // unboxed f32 (invalid box)
    let f32_min_norm_f64 = f64::from(f32::from_bits(0x0080_0000));
    let tiny_below = f64::from_bits(f32_min_norm_f64.to_bits() - 1);
    cpu.cpu.fpr[10] = tiny_below.to_bits();
    cpu.cpu.gpr[26] = 0xdead_beef_ffff_fffe; // low 32 = -2i32
    cpu.cpu.gpr[27] = 0xdead_beef_ffff_ffff; // low 32 = u32::MAX

    let mut per_cpu = PerCpuState::new();
    // SAFETY: `cpu` owns valid RAM and address-space pointers for this test.
    let exit = unsafe { cpu_exec_loop(&env.shared, &mut per_cpu, &mut cpu) };
    assert!(matches!(exit, ExitReason::Ecall { .. }));

    assert_eq!(cpu.cpu.fpr[11], (-1.5f64).to_bits());
    assert_eq!(cpu.cpu.fpr[12], 1.5f64.to_bits());
    assert_eq!(cpu.cpu.fpr[13], 1.5f64.to_bits());
    assert_eq!(cpu.cpu.fpr[14], 0xffff_ffff_7fc0_0000);
    assert_eq!(cpu.cpu.fpr[15], (-0.0f64).to_bits());
    assert_eq!(cpu.cpu.fpr[16], 0.0f64.to_bits());
    assert_eq!(cpu.cpu.fpr[17], 1.5f64.to_bits());

    assert_eq!(cpu.cpu.gpr[10], 1);
    assert_eq!(cpu.cpu.gpr[11], 0);
    assert_eq!(cpu.cpu.gpr[12] & 0x1f, 0, "qNaN fmin/feq must not raise NV");
    assert_eq!(cpu.cpu.gpr[13], 0);
    assert_eq!(cpu.cpu.gpr[14], 0);
    assert_eq!(cpu.cpu.gpr[15] & 0x1f, FFLAGS_NV);

    assert_eq!(cpu.cpu.gpr[16], 0);
    assert_eq!(
        cpu.cpu.gpr[17] & 0x1f,
        FFLAGS_NX,
        "fcvt.wu.d(-0.4, RNE) -> NX only"
    );
    assert_eq!(cpu.cpu.gpr[18], 0);
    assert_eq!(
        cpu.cpu.gpr[19] & 0x1f,
        FFLAGS_NV,
        "fcvt.wu.d(-0.6, RNE) -> NV only"
    );
    assert_eq!(cpu.cpu.gpr[20], 0);
    assert_eq!(
        cpu.cpu.gpr[21] & 0x1f,
        FFLAGS_NX,
        "fcvt.wu.d(-0.9, RTZ) -> NX only"
    );

    assert_eq!(cpu.cpu.gpr[22], i32::MAX as u64);
    assert_eq!(
        cpu.cpu.gpr[23],
        u64::MAX,
        "fcvt.wu.d(NaN) sign-extends u32::MAX to 64 bits"
    );
    assert_eq!(cpu.cpu.gpr[24], i64::MAX as u64);
    assert_eq!(cpu.cpu.gpr[25], u64::MAX);

    assert_eq!(cpu.cpu.fpr[18], (-2.0f64).to_bits());
    assert_eq!(cpu.cpu.fpr[19], (u32::MAX as f64).to_bits());

    assert_eq!(cpu.cpu.fpr[20], 0xffff_ffff_0080_0000);
    assert_eq!(
        cpu.cpu.gpr[28] & 0x1f,
        FFLAGS_NX,
        "fcvt.s.d rounding up to f32 min_normal must not raise UF"
    );
    assert_eq!(cpu.cpu.fpr[21], 0x7ff8_0000_0000_0000);
    assert_eq!(cpu.cpu.gpr[29] & 0x1f, 0);
    assert_eq!(cpu.cpu.fpr[22], 1.5f64.to_bits());
    assert_eq!(cpu.cpu.gpr[30] & 0x1f, FFLAGS_NV);
}

#[test]
fn test_round8_rvv_neon_fp64_and_fp32_all_ops_and_underflow() {
    let vset_f64 = vsetivli(0, 2, 0x18);
    let vset_f32 = vsetivli(0, 4, 0x10);

    let code = [
        vset_f64,
        opfvv(0x00, 1, 1, 2, 4), // v4 = v1 + v2 = [5.0, 13.0]
        opfvv(0x02, 1, 1, 2, 5), // v5 = v1 - v2 = [-1.0, 5.0]
        opfvv(0x24, 1, 1, 2, 6), // v6 = v1 * v2 = [6.0, 36.0]
        opfvv(0x20, 1, 2, 1, 7), // v7 = v2 / v1 = [1.5, 4/9]
        opfvv(0x13, 1, 1, 0, 8), // v8 = sqrt(v1) = [sqrt(2), 3.0]
        opfvv(0x2c, 1, 1, 2, 9), // vfmacc:  +(v2 * v1) + v9  = [16, 56]
        opfvv(0x2d, 1, 1, 2, 10), // vfnmacc: -(v2 * v1) - v10 = [-16, -56]
        opfvv(0x2e, 1, 1, 2, 11), // vfmsac:  +(v2 * v1) - v11 = [-4, 16]
        opfvv(0x2f, 1, 1, 2, 12), // vfnmsac: -(v2 * v1) + v12 = [4, -16]
        opfvv(0x28, 1, 1, 2, 13), // vfmadd:  +(v2 * v13) + v1 = [32, 89]
        opfvv(0x29, 1, 1, 2, 14), // vfnmadd: -(v2 * v14) - v1 = [-32, -89]
        opfvv(0x2a, 1, 1, 2, 15), // vfmsub:  +(v2 * v15) - v1 = [28, 71]
        opfvv(0x2b, 1, 1, 2, 16), // vfnmsub: -(v2 * v16) + v1 = [-28, -71]
        opfvv(0x00, 1, 17, 17, 18),
        csrrw(0, 0x001, 0),
        opfvv(0x24, 1, 19, 20, 21),
        csrrs(10, 0x001, 0),
        csrrw(0, 0x001, 0),
        opfvv(0x20, 1, 17, 17, 22),
        csrrs(11, 0x001, 0),
        vset_f32,
        csrrw(0, 0x001, 0),
        opfvv(0x2c, 1, 23, 24, 25),
        opfvv(0x24, 1, 26, 27, 28),
        csrrs(12, 0x001, 0),
        ecall(),
    ];

    let (env, mut cpu, _space) = setup_fullsys(RiscvCpuModel::Rva23, &code);
    cpu.cpu.csr.mstatus =
        (cpu.cpu.csr.mstatus & !MSTATUS_VS) | MSTATUS_VS_INIT | (1 << 13);

    let set_f64_pair = |cpu: &mut FullSystemCpu, v: usize, a: f64, b: f64| {
        cpu.cpu.vec.vreg[v][0] = a.to_bits();
        cpu.cpu.vec.vreg[v][1] = b.to_bits();
    };
    let get_f64_pair = |cpu: &FullSystemCpu, v: usize| -> (u64, u64) {
        (cpu.cpu.vec.vreg[v][0], cpu.cpu.vec.vreg[v][1])
    };

    set_f64_pair(&mut cpu, 1, 2.0, 9.0);
    set_f64_pair(&mut cpu, 2, 3.0, 4.0);
    for v in 9..=16 {
        set_f64_pair(&mut cpu, v, 10.0, 20.0);
    }
    set_f64_pair(&mut cpu, 17, 0.0, 0.0);
    let min_norm_d = f64::from_bits(0x0010_0000_0000_0000);
    let just_below_one = f64::from_bits(0x3fef_ffff_ffff_ffff);
    set_f64_pair(&mut cpu, 19, min_norm_d, min_norm_d);
    set_f64_pair(&mut cpu, 20, just_below_one, 0.5);

    let pack_f32 = |xs: [f32; 4]| -> [u64; 2] {
        [
            u64::from(xs[0].to_bits()) | (u64::from(xs[1].to_bits()) << 32),
            u64::from(xs[2].to_bits()) | (u64::from(xs[3].to_bits()) << 32),
        ]
    };
    let v23 = pack_f32([1.0, 2.0, 3.0, 4.0]);
    let v24 = pack_f32([2.0, 3.0, 4.0, 5.0]);
    let v25 = pack_f32([10.0, 20.0, 30.0, 40.0]);
    let v26 = pack_f32([f32::from_bits(0x0080_0000), 1.0, 1.0, 1.0]);
    let v27 = pack_f32([0.3f32, 1.0, 1.0, 1.0]);
    cpu.cpu.vec.vreg[23][..2].copy_from_slice(&v23);
    cpu.cpu.vec.vreg[24][..2].copy_from_slice(&v24);
    cpu.cpu.vec.vreg[25][..2].copy_from_slice(&v25);
    cpu.cpu.vec.vreg[26][..2].copy_from_slice(&v26);
    cpu.cpu.vec.vreg[27][..2].copy_from_slice(&v27);

    let mut per_cpu = PerCpuState::new();
    // SAFETY: `cpu` owns valid RAM and address-space pointers for this test.
    let exit = unsafe { cpu_exec_loop(&env.shared, &mut per_cpu, &mut cpu) };
    assert!(matches!(exit, ExitReason::Ecall { .. }));

    assert_eq!(get_f64_pair(&cpu, 4), (5.0f64.to_bits(), 13.0f64.to_bits()));
    assert_eq!(
        get_f64_pair(&cpu, 5),
        ((-1.0f64).to_bits(), 5.0f64.to_bits())
    );
    assert_eq!(get_f64_pair(&cpu, 6), (6.0f64.to_bits(), 36.0f64.to_bits()));
    assert_eq!(
        get_f64_pair(&cpu, 7),
        (1.5f64.to_bits(), (4.0f64 / 9.0f64).to_bits())
    );
    assert_eq!(
        get_f64_pair(&cpu, 8),
        (2.0f64.sqrt().to_bits(), 3.0f64.to_bits())
    );
    assert_eq!(
        get_f64_pair(&cpu, 9),
        (16.0f64.to_bits(), 56.0f64.to_bits())
    );
    assert_eq!(
        get_f64_pair(&cpu, 10),
        ((-16.0f64).to_bits(), (-56.0f64).to_bits())
    );
    assert_eq!(
        get_f64_pair(&cpu, 11),
        ((-4.0f64).to_bits(), 16.0f64.to_bits())
    );
    assert_eq!(
        get_f64_pair(&cpu, 12),
        (4.0f64.to_bits(), (-16.0f64).to_bits())
    );
    assert_eq!(
        get_f64_pair(&cpu, 13),
        (32.0f64.to_bits(), 89.0f64.to_bits())
    );
    assert_eq!(
        get_f64_pair(&cpu, 14),
        ((-32.0f64).to_bits(), (-89.0f64).to_bits())
    );
    assert_eq!(
        get_f64_pair(&cpu, 15),
        (28.0f64.to_bits(), 71.0f64.to_bits())
    );
    assert_eq!(
        get_f64_pair(&cpu, 16),
        ((-28.0f64).to_bits(), (-71.0f64).to_bits())
    );
    assert_eq!(get_f64_pair(&cpu, 18), (0, 0));

    assert_eq!(
        get_f64_pair(&cpu, 21),
        (min_norm_d.to_bits(), (min_norm_d * 0.5).to_bits())
    );
    assert_eq!(
        cpu.cpu.gpr[10] & 0x1f,
        FFLAGS_NX,
        "VecFp128 min_normal after-rounding boundary must not raise UF"
    );

    assert_eq!(
        get_f64_pair(&cpu, 22),
        (0x7ff8_0000_0000_0000, 0x7ff8_0000_0000_0000)
    );
    assert_eq!(cpu.cpu.gpr[11] & 0x1f, FFLAGS_NV);

    let exp25 = pack_f32([12.0, 26.0, 42.0, 60.0]);
    assert_eq!(&cpu.cpu.vec.vreg[25][..2], &exp25);
    assert_eq!(cpu.cpu.gpr[12] & 0x1f, FFLAGS_UF | FFLAGS_NX);
}

#[test]
fn test_round8_rvv_fp_respects_mstatus_fs_off_trap() {
    // Trap handler at RAM_BASE + 16 simply stops via ecall.
    let code = [
        vsetivli(0, 2, 0x18),    // SEW=64, LMUL=1, vl=2
        opfvv(0x00, 1, 1, 2, 3), // vfadd.vv (must trap when FS=Off)
        ecall(),
        ecall(),
        ecall(), // RAM_BASE + 16: mtvec handler
    ];
    let (env, mut cpu, _space) = setup_fullsys(RiscvCpuModel::Rva23, &code);
    cpu.cpu.csr.mtvec = RAM_BASE + 16;
    cpu.cpu.csr.mstatus =
        (cpu.cpu.csr.mstatus & !(MSTATUS_VS | MSTATUS_FS)) | MSTATUS_VS_INIT;

    let mut per_cpu = PerCpuState::new();
    // SAFETY: `cpu` owns valid RAM and address-space pointers for this test.
    let exit = unsafe { cpu_exec_loop(&env.shared, &mut per_cpu, &mut cpu) };
    assert!(matches!(exit, ExitReason::Ecall { .. }));
    assert_eq!(cpu.cpu.csr.mcause, CAUSE_ILLEGAL_INSN);
    assert_eq!(cpu.cpu.csr.mepc, RAM_BASE + 4);
}
