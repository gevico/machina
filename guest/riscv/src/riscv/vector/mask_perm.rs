//! RVV 1.0 mask-register, reduction, scalar-move, slide, gather, compress,
//! and whole-register move operations.

use super::super::cpu::RiscvCpu;
use super::decode::VecOpInsn;
use super::{
    active_vtype, check_fs_enabled, check_mask_vd_overlap, check_reg_align,
    check_widen_overlap, mark_fs_dirty, mark_vs_dirty, regs_overlap, sext_elem,
    zext_elem, VtypeCfg,
};

#[inline]
fn uimm5(rs1: usize) -> usize {
    rs1 & 0x1f
}

/// Execute mask, integer reduction, permute, scalar-move, or whole-reg move.
pub fn exec_mask_perm(cpu: &mut RiscvCpu, op: VecOpInsn) -> Result<(), ()> {
    // Whole-register move: vmv{1,2,4,8}r.v (OPIVI funct6=0x27, vm=1)
    // Ignores vtype/vill and vl (RVV 1.0 §16.6).
    if op.funct3 == 0b011 && op.funct6 == 0x27 && op.vm {
        let nreg = op.rs1 + 1;
        if !matches!(nreg, 1 | 2 | 4 | 8) {
            return Err(());
        }
        check_reg_align(op.vd, nreg)?;
        check_reg_align(op.vs2, nreg)?;
        let vlenb = cpu.profile.cfg.effective_vlen() / 8;
        let total_bytes = nreg * vlenb;
        let vstart_bytes = cpu.csr.vstart as usize;
        if op.vd != op.vs2 && vstart_bytes < total_bytes {
            let mut out = cpu.vec.clone();
            for b in vstart_bytes..total_bytes {
                let r_off = b / vlenb;
                let in_off = b % vlenb;
                let val = cpu.vec.read_byte(op.vs2 + r_off, in_off);
                out.write_byte(op.vd + r_off, in_off, val);
            }
            cpu.vec = out;
        }
        cpu.csr.vstart = 0;
        mark_vs_dirty(cpu);
        return Ok(());
    }

    let vt = active_vtype(cpu)?;

    match (op.funct3, op.funct6) {
        // Mask-register logical ops: OPMVV 0x18..=0x1f
        (0b010, 0x18..=0x1f) => exec_mask_logical(cpu, op, vt),
        // VWXUNARY0: vmv.x.s, vcpop.m, vfirst.m
        (0b010, 0x10) => exec_vwxunary0(cpu, op, vt),
        // vmv.s.x
        (0b110, 0x10) => exec_vmv_s_x(cpu, op, vt),
        // vfmv.f.s
        (0b001, 0x10) => exec_vfmv_f_s(cpu, op, vt),
        // vfmv.s.f
        (0b101, 0x10) => exec_vfmv_s_f(cpu, op, vt),
        // VMUNARY0: vmsbf.m, vmsof.m, vmsif.m, viota.m, vid.v
        (0b010, 0x14) => exec_vmunary0(cpu, op, vt),
        // Integer single-width reductions: OPMVV 0x00..=0x07
        (0b010, 0x00..=0x07) => exec_int_reduction(cpu, op, vt),
        // Widening integer reductions: OPIVV 0x30 (vwredsumu), 0x31 (vwredsum)
        (0b000, 0x30 | 0x31) => exec_wide_int_reduction(cpu, op, vt),
        // Slides: vslideup / vslidedown (OPIVX/OPIVI 0x0e/0x0f)
        (0b100 | 0b011, 0x0e | 0x0f) => exec_slide(cpu, op, vt),
        // vslide1up / vslide1down (OPMVX 0x0e/0x0f) and vfslide1* (OPFVF)
        (0b110 | 0b101, 0x0e | 0x0f) => exec_slide1(cpu, op, vt),
        // vrgather (OPIVV/OPIVX/OPIVI 0x0c) & vrgatherei16 (OPIVV 0x0e)
        (0b000 | 0b100 | 0b011, 0x0c) | (0b000, 0x0e) => {
            exec_vrgather(cpu, op, vt)
        }
        // vcompress.vm (OPMVV 0x17)
        (0b010, 0x17) => exec_vcompress(cpu, op, vt),
        _ => Err(()),
    }
}

fn exec_mask_logical(
    cpu: &mut RiscvCpu,
    op: VecOpInsn,
    _vt: VtypeCfg,
) -> Result<(), ()> {
    let vl = cpu.csr.vl as usize;
    let vstart = cpu.csr.vstart as usize;
    let mut out = cpu.vec.clone();
    if vstart < vl {
        for i in vstart..vl {
            let a = cpu.vec.mask_bit(op.vs2, i);
            let b = cpu.vec.mask_bit(op.rs1, i);
            let r = match op.funct6 {
                0x18 => a && !b,   // vmandn.mm
                0x19 => a && b,    // vmand.mm
                0x1a => a || b,    // vmor.mm
                0x1b => a ^ b,     // vmxor.mm
                0x1c => a || !b,   // vmorn.mm
                0x1d => !(a && b), // vmnand.mm
                0x1e => !(a || b), // vmnor.mm
                0x1f => !(a ^ b),  // vmxnor.mm
                _ => return Err(()),
            };
            out.set_mask_bit(op.vd, i, r);
        }
    }
    cpu.vec = out;
    cpu.csr.vstart = 0;
    mark_vs_dirty(cpu);
    Ok(())
}

fn exec_vwxunary0(
    cpu: &mut RiscvCpu,
    op: VecOpInsn,
    vt: VtypeCfg,
) -> Result<(), ()> {
    match op.rs1 {
        0x00 => {
            // vmv.x.s: element 0 of vs2 sign-extended to XLEN -> rd.
            // Ignores vl and vstart; resets vstart = 0.
            let val =
                cpu.vec.get_elem_i64(op.vs2, 0, vt.sew_bytes, vt.vlenb) as u64;
            cpu.helper_result = val;
            if op.vd != 0 {
                cpu.gpr[op.vd] = val;
            }
            cpu.csr.vstart = 0;
            Ok(())
        }
        0x10 => {
            // vcpop.m: requires vstart == 0.
            if cpu.csr.vstart != 0 {
                return Err(());
            }
            let vl = cpu.csr.vl as usize;
            let mut count = 0u64;
            for i in 0..vl {
                if cpu.vec.is_active(op.vm, i) && cpu.vec.mask_bit(op.vs2, i) {
                    count += 1;
                }
            }
            cpu.helper_result = count;
            if op.vd != 0 {
                cpu.gpr[op.vd] = count;
            }
            cpu.csr.vstart = 0;
            Ok(())
        }
        0x11 => {
            // vfirst.m: requires vstart == 0.
            if cpu.csr.vstart != 0 {
                return Err(());
            }
            let vl = cpu.csr.vl as usize;
            let mut found = u64::MAX; // -1
            for i in 0..vl {
                if cpu.vec.is_active(op.vm, i) && cpu.vec.mask_bit(op.vs2, i) {
                    found = i as u64;
                    break;
                }
            }
            cpu.helper_result = found;
            if op.vd != 0 {
                cpu.gpr[op.vd] = found;
            }
            cpu.csr.vstart = 0;
            Ok(())
        }
        _ => Err(()),
    }
}

fn exec_vmv_s_x(
    cpu: &mut RiscvCpu,
    op: VecOpInsn,
    vt: VtypeCfg,
) -> Result<(), ()> {
    let vl = cpu.csr.vl as usize;
    let vstart = cpu.csr.vstart as usize;
    if vstart < vl && vl > 0 && vstart == 0 {
        let val = zext_elem(cpu.gpr[op.rs1], vt.sew_bytes);
        cpu.vec.set_elem_u64(op.vd, 0, vt.sew_bytes, vt.vlenb, val);
    }
    cpu.csr.vstart = 0;
    mark_vs_dirty(cpu);
    Ok(())
}

fn check_vec_fp_sew(cpu: &RiscvCpu, sew_bits: usize) -> Result<(), ()> {
    check_fs_enabled(cpu)?;
    let cfg = &cpu.profile.cfg;
    match sew_bits {
        16 if cfg.ext_zvfhmin => Ok(()),
        32 if cfg.has_vec_fp32() => Ok(()),
        64 if cfg.has_vec_fp64() => Ok(()),
        _ => Err(()),
    }
}

fn nan_box_fpr(val: u64, sew_bytes: usize) -> u64 {
    match sew_bytes {
        2 => 0xffff_ffff_ffff_0000u64 | (val & 0xffff),
        4 => 0xffff_ffff_0000_0000u64 | (val & 0xffff_ffff),
        _ => val,
    }
}

fn unbox_fpr(raw: u64, sew_bytes: usize) -> u64 {
    match sew_bytes {
        2 => {
            if (raw & 0xffff_ffff_ffff_0000) == 0xffff_ffff_ffff_0000 {
                raw & 0xffff
            } else {
                0x7e00 // canonical f16 qNaN
            }
        }
        4 => {
            if (raw >> 32) == 0xffff_ffff {
                raw & 0xffff_ffff
            } else {
                0x7fc0_0000 // canonical f32 qNaN
            }
        }
        _ => raw,
    }
}

fn exec_vfmv_f_s(
    cpu: &mut RiscvCpu,
    op: VecOpInsn,
    vt: VtypeCfg,
) -> Result<(), ()> {
    check_vec_fp_sew(cpu, vt.sew_bits)?;
    let val = cpu.vec.get_elem_u64(op.vs2, 0, vt.sew_bytes, vt.vlenb);
    cpu.fpr[op.vd] = nan_box_fpr(val, vt.sew_bytes);
    cpu.csr.vstart = 0;
    mark_fs_dirty(cpu);
    Ok(())
}

fn exec_vfmv_s_f(
    cpu: &mut RiscvCpu,
    op: VecOpInsn,
    vt: VtypeCfg,
) -> Result<(), ()> {
    check_vec_fp_sew(cpu, vt.sew_bits)?;
    let vl = cpu.csr.vl as usize;
    let vstart = cpu.csr.vstart as usize;
    if vstart < vl && vl > 0 && vstart == 0 {
        let val = unbox_fpr(cpu.fpr[op.rs1], vt.sew_bytes);
        cpu.vec.set_elem_u64(op.vd, 0, vt.sew_bytes, vt.vlenb, val);
    }
    cpu.csr.vstart = 0;
    mark_vs_dirty(cpu);
    Ok(())
}

fn exec_vmunary0(
    cpu: &mut RiscvCpu,
    op: VecOpInsn,
    vt: VtypeCfg,
) -> Result<(), ()> {
    let vl = cpu.csr.vl as usize;
    let vstart = cpu.csr.vstart as usize;

    match op.rs1 {
        // vmsbf.m (0x01), vmsof.m (0x02), vmsif.m (0x03)
        0x01..=0x03 => {
            if vstart != 0 {
                return Err(());
            }
            if op.vd == op.vs2 || (!op.vm && op.vd == 0) {
                return Err(());
            }
            let mut out = cpu.vec.clone();
            let mut seen_one = false;
            for i in 0..vl {
                if !cpu.vec.is_active(op.vm, i) {
                    continue;
                }
                let src = cpu.vec.mask_bit(op.vs2, i);
                let bit = match op.rs1 {
                    0x01 => {
                        if src {
                            seen_one = true;
                        }
                        !seen_one
                    }
                    0x02 => {
                        if !seen_one && src {
                            seen_one = true;
                            true
                        } else {
                            false
                        }
                    }
                    0x03 => {
                        let res = !seen_one;
                        if src {
                            seen_one = true;
                        }
                        res
                    }
                    _ => unreachable!(),
                };
                out.set_mask_bit(op.vd, i, bit);
            }
            cpu.vec = out;
            cpu.csr.vstart = 0;
            mark_vs_dirty(cpu);
            Ok(())
        }
        // viota.m (0x10)
        0x10 => {
            if vstart != 0 {
                return Err(());
            }
            let regs = vt.lmul_regs();
            check_reg_align(op.vd, regs)?;
            check_mask_vd_overlap(op.vm, op.vd, regs)?;
            if regs_overlap(op.vd, regs, op.vs2, 1) {
                return Err(());
            }
            let mut out = cpu.vec.clone();
            let mut acc = 0u64;
            for i in 0..vl {
                if !cpu.vec.is_active(op.vm, i) {
                    continue;
                }
                out.set_elem_u64(
                    op.vd,
                    i,
                    vt.sew_bytes,
                    vt.vlenb,
                    zext_elem(acc, vt.sew_bytes),
                );
                if cpu.vec.mask_bit(op.vs2, i) {
                    acc = acc.wrapping_add(1);
                }
            }
            cpu.vec = out;
            cpu.csr.vstart = 0;
            mark_vs_dirty(cpu);
            Ok(())
        }
        // vid.v (0x11)
        0x11 => {
            let regs = vt.lmul_regs();
            check_reg_align(op.vd, regs)?;
            check_mask_vd_overlap(op.vm, op.vd, regs)?;
            let mut out = cpu.vec.clone();
            if vstart < vl {
                for i in vstart..vl {
                    if !cpu.vec.is_active(op.vm, i) {
                        continue;
                    }
                    out.set_elem_u64(
                        op.vd,
                        i,
                        vt.sew_bytes,
                        vt.vlenb,
                        zext_elem(i as u64, vt.sew_bytes),
                    );
                }
            }
            cpu.vec = out;
            cpu.csr.vstart = 0;
            mark_vs_dirty(cpu);
            Ok(())
        }
        _ => Err(()),
    }
}

fn exec_int_reduction(
    cpu: &mut RiscvCpu,
    op: VecOpInsn,
    vt: VtypeCfg,
) -> Result<(), ()> {
    if cpu.csr.vstart != 0 {
        return Err(());
    }
    let regs = vt.lmul_regs();
    check_reg_align(op.vs2, regs)?;
    let vl = cpu.csr.vl as usize;
    if vl == 0 {
        cpu.csr.vstart = 0;
        return Ok(());
    }
    let sb = vt.sew_bytes;
    let mut acc = cpu.vec.get_elem_u64(op.rs1, 0, sb, vt.vlenb);
    for i in 0..vl {
        if !cpu.vec.is_active(op.vm, i) {
            continue;
        }
        let v = cpu.vec.get_elem_u64(op.vs2, i, sb, vt.vlenb);
        acc = match op.funct6 {
            0x00 => acc.wrapping_add(v),
            0x01 => acc & v,
            0x02 => acc | v,
            0x03 => acc ^ v,
            0x04 => acc.min(v),
            0x05 => (sext_elem(acc, sb).min(sext_elem(v, sb))) as u64,
            0x06 => acc.max(v),
            0x07 => (sext_elem(acc, sb).max(sext_elem(v, sb))) as u64,
            _ => return Err(()),
        };
        acc = zext_elem(acc, sb);
    }
    cpu.vec.set_elem_u64(op.vd, 0, sb, vt.vlenb, acc);
    cpu.csr.vstart = 0;
    mark_vs_dirty(cpu);
    Ok(())
}

fn exec_wide_int_reduction(
    cpu: &mut RiscvCpu,
    op: VecOpInsn,
    vt: VtypeCfg,
) -> Result<(), ()> {
    if cpu.csr.vstart != 0 {
        return Err(());
    }
    let wide_bits = vt.sew_bits * 2;
    if wide_bits > cpu.profile.cfg.effective_elen() {
        return Err(());
    }
    let regs = vt.lmul_regs();
    check_reg_align(op.vs2, regs)?;
    let vl = cpu.csr.vl as usize;
    if vl == 0 {
        cpu.csr.vstart = 0;
        return Ok(());
    }
    let wide_sb = wide_bits / 8;
    let sb = vt.sew_bytes;
    let signed = op.funct6 == 0x31;
    let mut acc = cpu.vec.get_elem_u64(op.rs1, 0, wide_sb, vt.vlenb);
    for i in 0..vl {
        if !cpu.vec.is_active(op.vm, i) {
            continue;
        }
        let v = cpu.vec.get_elem_u64(op.vs2, i, sb, vt.vlenb);
        if signed {
            let sum = sext_elem(acc, wide_sb).wrapping_add(sext_elem(v, sb));
            acc = zext_elem(sum as u64, wide_sb);
        } else {
            acc = zext_elem(acc.wrapping_add(v), wide_sb);
        }
    }
    cpu.vec.set_elem_u64(op.vd, 0, wide_sb, vt.vlenb, acc);
    cpu.csr.vstart = 0;
    mark_vs_dirty(cpu);
    Ok(())
}

fn exec_slide(
    cpu: &mut RiscvCpu,
    op: VecOpInsn,
    vt: VtypeCfg,
) -> Result<(), ()> {
    let regs = vt.lmul_regs();
    check_reg_align(op.vd, regs)?;
    check_reg_align(op.vs2, regs)?;
    check_mask_vd_overlap(op.vm, op.vd, regs)?;
    let is_up = op.funct6 == 0x0e;
    if is_up && regs_overlap(op.vd, regs, op.vs2, regs) {
        return Err(());
    }

    let offset = if op.funct3 == 0b011 {
        uimm5(op.rs1) as u64
    } else {
        cpu.gpr[op.rs1]
    };
    let vl = cpu.csr.vl as usize;
    let vstart = cpu.csr.vstart as usize;
    let sb = vt.sew_bytes;
    let mut out = cpu.vec.clone();

    if vstart < vl {
        for i in vstart..vl {
            if is_up {
                if (i as u64) < offset {
                    continue;
                }
                if !cpu.vec.is_active(op.vm, i) {
                    continue;
                }
                let src_idx = (i as u64 - offset) as usize;
                let v = cpu.vec.get_elem_u64(op.vs2, src_idx, sb, vt.vlenb);
                out.set_elem_u64(op.vd, i, sb, vt.vlenb, v);
            } else {
                if !cpu.vec.is_active(op.vm, i) {
                    continue;
                }
                let src_idx = (i as u64).saturating_add(offset);
                let v = if src_idx < vt.vlmax as u64 {
                    cpu.vec.get_elem_u64(op.vs2, src_idx as usize, sb, vt.vlenb)
                } else {
                    0
                };
                out.set_elem_u64(op.vd, i, sb, vt.vlenb, v);
            }
        }
    }

    cpu.vec = out;
    cpu.csr.vstart = 0;
    mark_vs_dirty(cpu);
    Ok(())
}

fn exec_slide1(
    cpu: &mut RiscvCpu,
    op: VecOpInsn,
    vt: VtypeCfg,
) -> Result<(), ()> {
    let is_fp = op.funct3 == 0b101;
    if is_fp {
        check_fs_enabled(cpu)?;
        match vt.sew_bits {
            32 if cpu.profile.cfg.has_vec_fp32() => {}
            64 if cpu.profile.cfg.has_vec_fp64() => {}
            _ => return Err(()),
        }
    }
    let regs = vt.lmul_regs();
    check_reg_align(op.vd, regs)?;
    check_reg_align(op.vs2, regs)?;
    check_mask_vd_overlap(op.vm, op.vd, regs)?;
    let is_up = op.funct6 == 0x0e;
    if is_up && regs_overlap(op.vd, regs, op.vs2, regs) {
        return Err(());
    }

    let sb = vt.sew_bytes;
    let scalar = if is_fp {
        unbox_fpr(cpu.fpr[op.rs1], sb)
    } else {
        zext_elem(cpu.gpr[op.rs1], sb)
    };
    let vl = cpu.csr.vl as usize;
    let vstart = cpu.csr.vstart as usize;
    let mut out = cpu.vec.clone();

    if vstart < vl {
        for i in vstart..vl {
            if !cpu.vec.is_active(op.vm, i) {
                continue;
            }
            let val = if is_up {
                if i == 0 {
                    scalar
                } else {
                    cpu.vec.get_elem_u64(op.vs2, i - 1, sb, vt.vlenb)
                }
            } else if i + 1 < vl {
                cpu.vec.get_elem_u64(op.vs2, i + 1, sb, vt.vlenb)
            } else {
                scalar
            };
            out.set_elem_u64(op.vd, i, sb, vt.vlenb, val);
        }
    }

    cpu.vec = out;
    cpu.csr.vstart = 0;
    mark_vs_dirty(cpu);
    Ok(())
}

fn exec_vrgather(
    cpu: &mut RiscvCpu,
    op: VecOpInsn,
    vt: VtypeCfg,
) -> Result<(), ()> {
    let regs = vt.lmul_regs();
    let is_ei16 = op.funct3 == 0b000 && op.funct6 == 0x0e;
    let idx_regs = if is_ei16 {
        vt.emul_regs(16).ok_or(())?
    } else {
        regs
    };

    check_reg_align(op.vd, regs)?;
    check_reg_align(op.vs2, regs)?;
    if op.funct3 == 0b000 {
        check_reg_align(op.rs1, idx_regs)?;
    }
    check_mask_vd_overlap(op.vm, op.vd, regs)?;
    // RVV 1.0 §16.4: vd cannot overlap vs2 or vs1 (if vector).
    if regs_overlap(op.vd, regs, op.vs2, regs) {
        return Err(());
    }
    if op.funct3 == 0b000 && regs_overlap(op.vd, regs, op.rs1, idx_regs) {
        return Err(());
    }

    let vl = cpu.csr.vl as usize;
    let vstart = cpu.csr.vstart as usize;
    let sb = vt.sew_bytes;
    let mut out = cpu.vec.clone();

    if vstart < vl {
        for i in vstart..vl {
            if !cpu.vec.is_active(op.vm, i) {
                continue;
            }
            let idx = match op.funct3 {
                0b000 => {
                    let isb = if is_ei16 { 2 } else { sb };
                    cpu.vec.get_elem_u64(op.rs1, i, isb, vt.vlenb)
                }
                0b011 => uimm5(op.rs1) as u64,
                0b100 => cpu.gpr[op.rs1],
                _ => return Err(()),
            };
            let v = if idx < vt.vlmax as u64 {
                cpu.vec.get_elem_u64(op.vs2, idx as usize, sb, vt.vlenb)
            } else {
                0
            };
            out.set_elem_u64(op.vd, i, sb, vt.vlenb, v);
        }
    }

    cpu.vec = out;
    cpu.csr.vstart = 0;
    mark_vs_dirty(cpu);
    Ok(())
}

fn exec_vcompress(
    cpu: &mut RiscvCpu,
    op: VecOpInsn,
    vt: VtypeCfg,
) -> Result<(), ()> {
    if cpu.csr.vstart != 0 {
        return Err(());
    }
    let regs = vt.lmul_regs();
    check_reg_align(op.vd, regs)?;
    check_reg_align(op.vs2, regs)?;
    if regs_overlap(op.vd, regs, op.vs2, regs)
        || regs_overlap(op.vd, regs, op.rs1, 1)
    {
        return Err(());
    }
    let _ = check_widen_overlap;
    let vl = cpu.csr.vl as usize;
    let sb = vt.sew_bytes;
    let mut out = cpu.vec.clone();
    let mut dst_idx = 0usize;
    for i in 0..vl {
        if cpu.vec.mask_bit(op.rs1, i) {
            let v = cpu.vec.get_elem_u64(op.vs2, i, sb, vt.vlenb);
            out.set_elem_u64(op.vd, dst_idx, sb, vt.vlenb, v);
            dst_idx += 1;
        }
    }
    cpu.vec = out;
    cpu.csr.vstart = 0;
    mark_vs_dirty(cpu);
    Ok(())
}
