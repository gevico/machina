//! RISC-V Vector 1.0, Zvfhmin, and Zvbb runtime state and execution engine.

pub mod decode;
mod float;
mod integer;
mod mask_perm;
pub mod memory;

use machina_accel::jit_abi;

use super::cpu::{RiscvCpu, USTATUS_FS_DIRTY, USTATUS_FS_MASK};
use super::csr::{MSTATUS_FS, MSTATUS_VS, MSTATUS_VS_DIRTY};
use super::exception::Exception;
use decode::{decode_rvv_insn, RvvInsn, VecCfgInsn, VecOpInsn, VecOpKind};

/// Number of architectural vector registers (`v0`..`v31`).
pub const NUM_VREGS: usize = 32;
/// Maximum supported VLEN in bits (256-bit registers).
pub const MAX_VLEN: usize = 256;
/// Maximum vector register width in bytes.
pub const MAX_VLENB: usize = MAX_VLEN / 8;
/// Number of `u64` words per vector register.
pub const MAX_VREG_U64S: usize = MAX_VLEN / 64;

/// Vector register file stored on [`RiscvCpu`].
#[repr(C, align(16))]
#[derive(Clone, Debug)]
pub struct VectorState {
    pub vreg: [[u64; MAX_VREG_U64S]; NUM_VREGS],
}

impl VectorState {
    pub const fn new() -> Self {
        Self {
            vreg: [[0u64; MAX_VREG_U64S]; NUM_VREGS],
        }
    }

    #[inline]
    pub fn read_byte(&self, reg: usize, byte_idx: usize) -> u8 {
        let word = byte_idx >> 3;
        let shift = (byte_idx & 7) << 3;
        ((self.vreg[reg][word] >> shift) & 0xff) as u8
    }

    #[inline]
    pub fn write_byte(&mut self, reg: usize, byte_idx: usize, val: u8) {
        let word = byte_idx >> 3;
        let shift = (byte_idx & 7) << 3;
        let mask = !(0xffu64 << shift);
        self.vreg[reg][word] =
            (self.vreg[reg][word] & mask) | (u64::from(val) << shift);
    }

    /// Read element `idx` of size `sew_bytes` from register group `base`.
    pub fn get_elem_u64(
        &self,
        base: usize,
        idx: usize,
        sew_bytes: usize,
        vlenb: usize,
    ) -> u64 {
        let total_byte = idx * sew_bytes;
        let reg = base + total_byte / vlenb;
        let off = total_byte % vlenb;
        let mut out = 0u64;
        for b in 0..sew_bytes {
            out |= u64::from(self.read_byte(reg, off + b)) << (b * 8);
        }
        out
    }

    /// Write element `idx` of size `sew_bytes` into register group `base`.
    pub fn set_elem_u64(
        &mut self,
        base: usize,
        idx: usize,
        sew_bytes: usize,
        vlenb: usize,
        val: u64,
    ) {
        let total_byte = idx * sew_bytes;
        let reg = base + total_byte / vlenb;
        let off = total_byte % vlenb;
        for b in 0..sew_bytes {
            self.write_byte(reg, off + b, ((val >> (b * 8)) & 0xff) as u8);
        }
    }

    /// Read signed element `idx` sign-extended to `i64`.
    #[inline]
    pub fn get_elem_i64(
        &self,
        base: usize,
        idx: usize,
        sew_bytes: usize,
        vlenb: usize,
    ) -> i64 {
        sext_elem(self.get_elem_u64(base, idx, sew_bytes, vlenb), sew_bytes)
    }

    /// Read mask bit `idx` from vector register `reg`.
    #[inline]
    pub fn mask_bit(&self, reg: usize, idx: usize) -> bool {
        let byte = self.read_byte(reg, idx >> 3);
        ((byte >> (idx & 7)) & 1) != 0
    }

    /// Write mask bit `idx` into vector register `reg`.
    #[inline]
    pub fn set_mask_bit(&mut self, reg: usize, idx: usize, bit: bool) {
        let byte_idx = idx >> 3;
        let bit_mask = 1u8 << (idx & 7);
        let cur = self.read_byte(reg, byte_idx);
        let next = if bit { cur | bit_mask } else { cur & !bit_mask };
        self.write_byte(reg, byte_idx, next);
    }

    /// Check whether element `idx` is active under `vm`.
    #[inline]
    pub fn is_active(&self, vm: bool, idx: usize) -> bool {
        vm || self.mask_bit(0, idx)
    }
}

impl Default for VectorState {
    fn default() -> Self {
        Self::new()
    }
}

/// Sign-extend an element of `sew_bytes` bytes to `i64`.
#[inline]
pub fn sext_elem(val: u64, sew_bytes: usize) -> i64 {
    match sew_bytes {
        1 => (val as u8 as i8) as i64,
        2 => (val as u16 as i16) as i64,
        4 => (val as u32 as i32) as i64,
        _ => val as i64,
    }
}

/// Zero-mask an element to `sew_bytes` bytes.
#[inline]
pub fn zext_elem(val: u64, sew_bytes: usize) -> u64 {
    match sew_bytes {
        1 => val & 0xff,
        2 => val & 0xffff,
        4 => val & 0xffff_ffff,
        _ => val,
    }
}

/// Decoded active `vtype` configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VtypeCfg {
    pub sew_bytes: usize,
    pub sew_bits: usize,
    /// LMUL numerator (1, 2, 4, or 8).
    pub lmul_num: usize,
    /// LMUL denominator (1, 2, 4, or 8).
    pub lmul_den: usize,
    pub vta: bool,
    pub vma: bool,
    pub vlen: usize,
    pub vlenb: usize,
    pub vlmax: usize,
}

impl VtypeCfg {
    /// Decode `vtype` for `vlen`/`elen`. Returns `None` if `vill == 1` or
    /// the encoded SEW/LMUL combination is unsupported.
    pub fn decode(vtype: u64, vlen: usize, elen: usize) -> Option<Self> {
        if (vtype >> 63) != 0 || (vtype & !0xff) != 0 {
            return None;
        }
        let vsew = ((vtype >> 3) & 0x7) as usize;
        let sew_bits = match vsew {
            0 => 8,
            1 => 16,
            2 => 32,
            3 => 64,
            _ => return None,
        };
        if sew_bits > elen {
            return None;
        }
        let (lmul_num, lmul_den) = match vtype & 0x7 {
            0 => (1, 1),
            1 => (2, 1),
            2 => (4, 1),
            3 => (8, 1),
            5 => (1, 8),
            6 => (1, 4),
            7 => (1, 2),
            _ => return None,
        };
        // RVV 1.0 §3.4.2: LMUL >= SEW / ELEN.
        if sew_bits * lmul_den > elen * lmul_num {
            return None;
        }
        let vlmax = (vlen * lmul_num) / (sew_bits * lmul_den);
        if vlmax == 0 {
            return None;
        }
        Some(Self {
            sew_bytes: sew_bits / 8,
            sew_bits,
            lmul_num,
            lmul_den,
            vta: ((vtype >> 6) & 1) != 0,
            vma: ((vtype >> 7) & 1) != 0,
            vlen,
            vlenb: vlen / 8,
            vlmax,
        })
    }

    /// Number of vector registers occupied by a group at LMUL (`1..=8`).
    #[inline]
    pub const fn lmul_regs(&self) -> usize {
        self.lmul_num
    }

    /// Compute `(emul_num, emul_den)` for an effective element width.
    pub fn emul_for_eew(&self, eew_bits: usize) -> Option<(usize, usize)> {
        let num = self.lmul_num * eew_bits;
        let den = self.lmul_den * self.sew_bits;
        let g = gcd(num, den);
        let rn = num / g;
        let rd = den / g;
        if rn > 8 || rd > 8 {
            return None;
        }
        Some((rn, rd))
    }

    /// Number of registers occupied for an effective element width (`1..=8`).
    pub fn emul_regs(&self, eew_bits: usize) -> Option<usize> {
        let (rn, _rd) = self.emul_for_eew(eew_bits)?;
        Some(rn)
    }
}

const fn gcd(mut a: usize, mut b: usize) -> usize {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

/// Illegal vector instruction error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VecIllegal;

/// Check alignment of a register group of `nregs` registers.
#[inline]
pub(super) fn check_reg_align(reg: usize, nregs: usize) -> Result<(), ()> {
    if nregs == 0 || !reg.is_multiple_of(nregs) || reg + nregs > NUM_VREGS {
        Err(())
    } else {
        Ok(())
    }
}

/// Check whether register ranges `[a, a+na)` and `[b, b+nb)` overlap.
#[inline]
pub(super) fn regs_overlap(a: usize, na: usize, b: usize, nb: usize) -> bool {
    a < b + nb && b < a + na
}

/// Check masked destination overlap with `v0` for non-mask outputs.
#[inline]
pub(super) fn check_mask_vd_overlap(
    vm: bool,
    vd: usize,
    vd_regs: usize,
) -> Result<(), ()> {
    if !vm && vd == 0 && vd_regs >= 1 {
        return Err(());
    }
    Ok(())
}

/// Check widening destination overlap with a narrower source register group.
pub(super) fn check_widen_overlap(
    vd: usize,
    vd_regs: usize,
    src: usize,
    src_regs: usize,
    emul_ge_one: bool,
) -> Result<(), ()> {
    if !regs_overlap(vd, vd_regs, src, src_regs) {
        return Ok(());
    }
    // Legal only when source occupies the highest-numbered part of vd
    // and EMUL >= 1 (vd_regs >= 2).
    if emul_ge_one && vd_regs >= 2 && src + src_regs == vd + vd_regs {
        Ok(())
    } else {
        Err(())
    }
}

/// Check narrowing destination overlap with a wider source register group.
pub(super) fn check_narrow_overlap(
    vd: usize,
    vd_regs: usize,
    src: usize,
    src_regs: usize,
) -> Result<(), ()> {
    if !regs_overlap(vd, vd_regs, src, src_regs) {
        return Ok(());
    }
    // Legal only when vd occupies the lowest-numbered part of wide source.
    if vd == src {
        Ok(())
    } else {
        Err(())
    }
}

/// Verify `has_vector()` and `mstatus.VS != Off`.
#[inline]
pub(super) fn check_vs_enabled(cpu: &RiscvCpu) -> Result<(), ()> {
    if !cpu.profile.cfg.has_vector() {
        return Err(());
    }
    if (cpu.csr.mstatus & MSTATUS_VS) == 0 {
        return Err(());
    }
    Ok(())
}

/// Verify `mstatus.FS != Off` (for vector floating-point operations).
#[inline]
pub(super) fn check_fs_enabled(cpu: &RiscvCpu) -> Result<(), ()> {
    if (cpu.csr.mstatus & MSTATUS_FS) == 0 {
        return Err(());
    }
    Ok(())
}

/// Mark `mstatus.VS = Dirty`.
#[inline]
pub(super) fn mark_vs_dirty(cpu: &mut RiscvCpu) {
    cpu.csr.mstatus |= MSTATUS_VS_DIRTY;
}

/// Mark `mstatus.FS = Dirty` and `ustatus.FS = Dirty`.
#[inline]
pub(super) fn mark_fs_dirty(cpu: &mut RiscvCpu) {
    cpu.csr.mstatus |= MSTATUS_FS;
    cpu.ustatus = (cpu.ustatus & !USTATUS_FS_MASK) | USTATUS_FS_DIRTY;
}

/// Decode current `vtype` from `cpu.csr.vtype`.
pub(super) fn active_vtype(cpu: &RiscvCpu) -> Result<VtypeCfg, ()> {
    let vlen = cpu.profile.cfg.effective_vlen();
    let elen = cpu.profile.cfg.effective_elen();
    VtypeCfg::decode(cpu.csr.vtype, vlen, elen).ok_or(())
}

/// Execute `vsetvli` / `vsetivli` / `vsetvl`.
pub fn exec_vsetvl(
    cpu: &mut RiscvCpu,
    cfg_insn: VecCfgInsn,
    avl_arg: u64,
    vtype_arg: u64,
) -> Result<u64, VecIllegal> {
    check_vs_enabled(cpu).map_err(|()| VecIllegal)?;
    let vlen = cpu.profile.cfg.effective_vlen();
    let elen = cpu.profile.cfg.effective_elen();
    let (rd, keep_vl, set_max, avl) = match cfg_insn {
        VecCfgInsn::Vsetivli { rd, uimm, .. } => (rd, false, false, uimm),
        VecCfgInsn::Vsetvli { rd, rs1, .. }
        | VecCfgInsn::Vsetvl { rd, rs1, .. } => {
            if rs1 == 0 && rd == 0 {
                (rd, true, false, cpu.csr.vl)
            } else if rs1 == 0 {
                (rd, false, true, u64::MAX)
            } else {
                (rd, false, false, avl_arg)
            }
        }
    };

    let prev_cfg = VtypeCfg::decode(cpu.csr.vtype, vlen, elen);
    let next_cfg = VtypeCfg::decode(vtype_arg, vlen, elen);

    let (new_vtype, new_vl) = match next_cfg {
        Some(nc) => {
            if keep_vl {
                match prev_cfg {
                    Some(pc) if pc.vlmax == nc.vlmax => {
                        (vtype_arg, cpu.csr.vl.min(nc.vlmax as u64))
                    }
                    _ => (1u64 << 63, 0),
                }
            } else if set_max {
                (vtype_arg, nc.vlmax as u64)
            } else {
                (vtype_arg, avl.min(nc.vlmax as u64))
            }
        }
        None => (1u64 << 63, 0),
    };

    let _ = rd;
    cpu.csr.vtype = new_vtype;
    cpu.csr.vl = new_vl;
    cpu.csr.vstart = 0;
    mark_vs_dirty(cpu);
    Ok(new_vl)
}

/// Execute a non-config `OP-V` vector instruction.
pub fn exec_vec_op(
    cpu: &mut RiscvCpu,
    op: VecOpInsn,
) -> Result<(), VecIllegal> {
    check_vs_enabled(cpu).map_err(|()| VecIllegal)?;
    let res = match op.kind {
        VecOpKind::Int => integer::exec_int(cpu, op),
        VecOpKind::Float => float::exec_float(cpu, op),
        VecOpKind::MaskPerm => mask_perm::exec_mask_perm(cpu, op),
    };
    res.map_err(|()| VecIllegal)
}

/// JIT helper for `vsetvli` / `vsetivli` / `vsetvl`.
///
/// Returns `0` on success (new `vl` stored in `cpu.helper_result`), or `2`
/// on illegal instruction.
///
/// # Safety
/// `env` must point to a valid [`RiscvCpu`].
#[jit_abi]
#[no_mangle]
pub unsafe fn helper_rvv_vsetvl(
    env: *mut u8,
    insn: u64,
    avl_val: u64,
    vtype_val: u64,
) -> u64 {
    // SAFETY: Caller passes a valid `RiscvCpu` pointer.
    let cpu = &mut *(env as *mut RiscvCpu);
    let Some(RvvInsn::Cfg(cfg_insn)) =
        decode_rvv_insn(insn as u32, &cpu.profile.cfg)
    else {
        return 2;
    };
    match exec_vsetvl(cpu, cfg_insn, avl_val, vtype_val) {
        Ok(vl) => {
            cpu.helper_result = vl;
            0
        }
        Err(VecIllegal) => 2,
    }
}

/// JIT helper for non-config `OP-V` vector instructions.
///
/// Returns `0` on success, or `2` on illegal instruction.
///
/// # Safety
/// `env` must point to a valid [`RiscvCpu`].
#[jit_abi]
#[no_mangle]
pub unsafe fn helper_rvv_op(env: *mut u8, insn: u64) -> u64 {
    // SAFETY: Caller passes a valid `RiscvCpu` pointer.
    let cpu = &mut *(env as *mut RiscvCpu);
    let Some(RvvInsn::Op(op)) = decode_rvv_insn(insn as u32, &cpu.profile.cfg)
    else {
        return 2;
    };
    match exec_vec_op(cpu, op) {
        Ok(()) => 0,
        Err(VecIllegal) => 2,
    }
}

/// User-mode JIT helper for vector loads and stores.
///
/// Returns `0` on success, `1` if a memory fault was latched, or `2` on
/// illegal instruction.
///
/// # Safety
/// `env` must point to a valid [`RiscvCpu`] whose `guest_base` backs
/// `[ram_base, ram_end)`.
#[jit_abi]
#[no_mangle]
pub unsafe fn helper_rvv_mem_user(env: *mut u8, insn: u64) -> u64 {
    // SAFETY: Caller passes a valid `RiscvCpu` pointer.
    let cpu = &mut *(env as *mut RiscvCpu);
    let Some(RvvInsn::Mem(mem_insn)) =
        decode_rvv_insn(insn as u32, &cpu.profile.cfg)
    else {
        return 2;
    };
    let gb = cpu.guest_base as usize;
    let ram_base = cpu.ram_base;
    let ram_end = cpu.ram_end;
    let valid_backing = gb != 0 && ram_end > ram_base;

    let res = memory::exec_vector_mem(
        cpu,
        mem_insn,
        |_cpu, addr, size| {
            let end = addr
                .checked_add(u64::from(size))
                .ok_or((Exception::LoadAccessFault, addr))?;
            if !valid_backing || addr < ram_base || end > ram_end {
                return Err((Exception::LoadAccessFault, addr));
            }
            let ptr = gb.wrapping_add(addr as usize) as *const u8;
            // SAFETY: Validated non-null backing within `[ram_base, ram_end)`.
            let val = match size {
                1 => u64::from(ptr.read()),
                2 => u64::from((ptr as *const u16).read_unaligned()),
                4 => u64::from((ptr as *const u32).read_unaligned()),
                8 => (ptr as *const u64).read_unaligned(),
                _ => return Err((Exception::LoadAccessFault, addr)),
            };
            Ok(val)
        },
        |_cpu, addr, val, size| {
            let end = addr
                .checked_add(u64::from(size))
                .ok_or((Exception::StoreAccessFault, addr))?;
            if !valid_backing || addr < ram_base || end > ram_end {
                return Err((Exception::StoreAccessFault, addr));
            }
            let ptr = gb.wrapping_add(addr as usize) as *mut u8;
            // SAFETY: Validated non-null backing within `[ram_base, ram_end)`.
            match size {
                1 => ptr.write(val as u8),
                2 => (ptr as *mut u16).write_unaligned(val as u16),
                4 => (ptr as *mut u32).write_unaligned(val as u32),
                8 => (ptr as *mut u64).write_unaligned(val),
                _ => return Err((Exception::StoreAccessFault, addr)),
            }
            Ok(())
        },
    );

    match res {
        Ok(()) => 0,
        Err(memory::VecMemErr::IllegalInsn) => 2,
        Err(memory::VecMemErr::Fault(excp, tval)) => {
            cpu.mem_fault_cause = excp as u64;
            cpu.mem_fault_tval = tval;
            1
        }
    }
}
