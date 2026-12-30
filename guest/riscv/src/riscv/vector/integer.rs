//! RVV 1.0 integer, fixed-point, widening, narrowing, compare, and Zvbb ops.

use super::super::cpu::RiscvCpu;
use super::decode::VecOpInsn;
use super::{
    active_vtype, check_mask_vd_overlap, check_narrow_overlap, check_reg_align,
    check_widen_overlap, mark_vs_dirty, sext_elem, zext_elem, VectorState,
    VtypeCfg,
};

#[inline]
fn simm5(rs1: usize) -> i64 {
    let v = (rs1 & 0x1f) as i8;
    ((v << 3) >> 3) as i64
}

#[inline]
fn uimm5(rs1: usize) -> u64 {
    (rs1 & 0x1f) as u64
}

#[inline]
fn elem_mask(sew_bits: usize) -> u64 {
    if sew_bits >= 64 {
        u64::MAX
    } else {
        (1u64 << sew_bits) - 1
    }
}

#[inline]
fn signed_min(sew_bits: usize) -> i128 {
    -(1i128 << (sew_bits - 1))
}

#[inline]
fn signed_max(sew_bits: usize) -> i128 {
    (1i128 << (sew_bits - 1)) - 1
}

#[inline]
fn unsigned_max(sew_bits: usize) -> u128 {
    if sew_bits >= 64 {
        u128::from(u64::MAX)
    } else {
        (1u128 << sew_bits) - 1
    }
}

/// Fixed-point rounding increment per RVV 1.0 §12.1.
#[inline]
fn round_inc_u128(val: u128, shift: u32, vxrm: u64) -> u128 {
    if shift == 0 {
        return 0;
    }
    let v_dm1 = (val >> (shift - 1)) & 1;
    let v_d = (val >> shift) & 1;
    let sticky = if shift > 1 {
        u128::from((val & ((1u128 << (shift - 1)) - 1)) != 0)
    } else {
        0
    };
    match vxrm & 3 {
        0 => v_dm1,                        // rnu
        1 => v_dm1 & (sticky | v_d),       // rne
        2 => 0,                            // rdn
        _ => (1 - v_d) & (v_dm1 | sticky), // rod
    }
}

#[inline]
fn round_shift_right_u128(val: u128, shift: u32, vxrm: u64) -> u128 {
    if shift == 0 {
        val
    } else {
        (val >> shift).wrapping_add(round_inc_u128(val, shift, vxrm))
    }
}

#[inline]
fn round_shift_right_i128(val: i128, shift: u32, vxrm: u64) -> i128 {
    if shift == 0 {
        val
    } else {
        let inc = round_inc_u128(val as u128, shift, vxrm) as i128;
        (val >> shift).wrapping_add(inc)
    }
}

/// Read the second operand (scalar/immediate/vector) for OPIVV/OPIVI/OPIVX
/// or OPMVV/OPMVX.
fn read_op1(
    cpu: &RiscvCpu,
    op: VecOpInsn,
    idx: usize,
    sew_bytes: usize,
    vlenb: usize,
) -> u64 {
    match op.funct3 {
        0b000 | 0b010 => cpu.vec.get_elem_u64(op.rs1, idx, sew_bytes, vlenb),
        0b011 => simm5(op.rs1) as u64,
        0b100 | 0b110 => cpu.gpr[op.rs1],
        _ => 0,
    }
}

/// Execute an integer, fixed-point, widening, narrowing, compare, or Zvbb op.
pub fn exec_int(cpu: &mut RiscvCpu, op: VecOpInsn) -> Result<(), ()> {
    let vt = active_vtype(cpu)?;
    let is_opm = matches!(op.funct3, 0b010 | 0b110);

    // Special OPMVV VXUNARY0 (vzext/vsext and Zvbb unary ops).
    if op.funct3 == 0b010 && op.funct6 == 0x12 {
        return exec_vxunary0(cpu, op, vt);
    }

    // Widening ops: OPMVV/OPMVX 0x30..=0x3f and Zvbb vwsll (OPI* 0x35).
    if (is_opm && (0x30..=0x3f).contains(&op.funct6))
        || (!is_opm && op.funct6 == 0x35)
    {
        return exec_widening(cpu, op, vt);
    }

    // Narrowing ops: OPI* 0x2c..=0x2f (vnsrl, vnsra, vnclipu, vnclip).
    if !is_opm && (0x2c..=0x2f).contains(&op.funct6) {
        return exec_narrowing(cpu, op, vt);
    }

    // Mask-producing compares & carry/borrow-out: OPI* 0x11, 0x13, 0x18..=0x1f.
    if !is_opm
        && (matches!(op.funct6, 0x11 | 0x13)
            || (0x18..=0x1f).contains(&op.funct6))
    {
        return exec_compare_or_carry_mask(cpu, op, vt);
    }

    // Standard single-width integer / fixed-point / Zvbb ops.
    let regs = vt.lmul_regs();
    check_reg_align(op.vd, regs)?;
    if !(op.funct6 == 0x17 && op.vm) {
        check_reg_align(op.vs2, regs)?;
    }
    if matches!(op.funct3, 0b000 | 0b010) {
        check_reg_align(op.rs1, regs)?;
    }
    // vadc/vsbc/vmerge have vm == 0 and read v0 as carry/mask; vd cannot
    // overlap v0 (RVV 1.0 §5.3 & §11.4).
    check_mask_vd_overlap(op.vm, op.vd, regs)?;

    let vl = cpu.csr.vl as usize;
    let vstart = cpu.csr.vstart as usize;
    let mut out = cpu.vec.clone();
    let mut sat = false;
    let vxrm = cpu.csr.vxrm;
    let sb = vt.sew_bytes;
    let bits = vt.sew_bits;
    let sh_mask = (bits - 1) as u32;

    if vstart < vl {
        for i in vstart..vl {
            // vadc/vsbc/vmerge use v0 as carry/merge selector, not predication.
            let is_carry_or_merge =
                !is_opm && matches!(op.funct6, 0x10 | 0x12 | 0x17);
            if !is_carry_or_merge && !cpu.vec.is_active(op.vm, i) {
                continue;
            }
            let a_u = if op.funct6 == 0x17 && op.vm {
                0
            } else {
                cpu.vec.get_elem_u64(op.vs2, i, sb, vt.vlenb)
            };
            let b_raw = read_op1(cpu, op, i, sb, vt.vlenb);
            let b_u = zext_elem(b_raw, sb);
            let a_s = sext_elem(a_u, sb);
            let b_s = sext_elem(b_raw, sb);

            let res = if !is_opm {
                match op.funct6 {
                    0x00 => a_u.wrapping_add(b_u),
                    0x01 => a_u & !b_u, // vandn (Zvbb)
                    0x02 => a_u.wrapping_sub(b_u),
                    0x03 => b_u.wrapping_sub(a_u),
                    0x04 => a_u.min(b_u),
                    0x05 => (a_s.min(b_s)) as u64,
                    0x06 => a_u.max(b_u),
                    0x07 => (a_s.max(b_s)) as u64,
                    0x09 => a_u & b_u,
                    0x0a => a_u | b_u,
                    0x0b => a_u ^ b_u,
                    0x10 => {
                        let c = u64::from(cpu.vec.mask_bit(0, i));
                        a_u.wrapping_add(b_u).wrapping_add(c)
                    }
                    0x12 => {
                        let c = u64::from(cpu.vec.mask_bit(0, i));
                        a_u.wrapping_sub(b_u).wrapping_sub(c)
                    }
                    0x14 | 0x15 => {
                        // Zvbb: vror (0x14 vv/vx/vi; 0x15 vi bit26=1)
                        // and vrol (0x15 vv/vx).
                        let is_rol = op.funct6 == 0x15 && op.funct3 != 0b011;
                        let sh = if op.funct3 == 0b011 {
                            let hi = (op.funct6 & 1) << 5;
                            (hi | (op.rs1 as u32)) & sh_mask
                        } else {
                            (b_raw as u32) & sh_mask
                        };
                        rotate_elem(a_u, bits, sh, is_rol)
                    }
                    0x17 => {
                        if op.vm || cpu.vec.mask_bit(0, i) {
                            b_u
                        } else {
                            a_u
                        }
                    }
                    0x20 => {
                        let sum = u128::from(a_u) + u128::from(b_u);
                        let max = unsigned_max(bits);
                        if sum > max {
                            sat = true;
                            max as u64
                        } else {
                            sum as u64
                        }
                    }
                    0x21 => {
                        let sum = i128::from(a_s) + i128::from(b_s);
                        let min = signed_min(bits);
                        let max = signed_max(bits);
                        if sum < min {
                            sat = true;
                            min as u64
                        } else if sum > max {
                            sat = true;
                            max as u64
                        } else {
                            sum as u64
                        }
                    }
                    0x22 => {
                        if a_u < b_u {
                            sat = true;
                            0
                        } else {
                            a_u - b_u
                        }
                    }
                    0x23 => {
                        let diff = i128::from(a_s) - i128::from(b_s);
                        let min = signed_min(bits);
                        let max = signed_max(bits);
                        if diff < min {
                            sat = true;
                            min as u64
                        } else if diff > max {
                            sat = true;
                            max as u64
                        } else {
                            diff as u64
                        }
                    }
                    0x25 => {
                        let sh = if op.funct3 == 0b011 {
                            (uimm5(op.rs1) as u32) & sh_mask
                        } else {
                            (b_raw as u32) & sh_mask
                        };
                        a_u.wrapping_shl(sh)
                    }
                    0x27 => {
                        // vsmul.vv / vsmul.vx
                        let min_i = signed_min(bits);
                        if i128::from(a_s) == min_i && i128::from(b_s) == min_i
                        {
                            sat = true;
                            signed_max(bits) as u64
                        } else {
                            let prod = i128::from(a_s) * i128::from(b_s);
                            round_shift_right_i128(
                                prod,
                                (bits - 1) as u32,
                                vxrm,
                            ) as u64
                        }
                    }
                    0x28 => {
                        let sh = if op.funct3 == 0b011 {
                            (uimm5(op.rs1) as u32) & sh_mask
                        } else {
                            (b_raw as u32) & sh_mask
                        };
                        a_u >> sh
                    }
                    0x29 => {
                        let sh = if op.funct3 == 0b011 {
                            (uimm5(op.rs1) as u32) & sh_mask
                        } else {
                            (b_raw as u32) & sh_mask
                        };
                        (a_s >> sh) as u64
                    }
                    0x2a => {
                        let sh = if op.funct3 == 0b011 {
                            (uimm5(op.rs1) as u32) & sh_mask
                        } else {
                            (b_raw as u32) & sh_mask
                        };
                        round_shift_right_u128(u128::from(a_u), sh, vxrm) as u64
                    }
                    0x2b => {
                        let sh = if op.funct3 == 0b011 {
                            (uimm5(op.rs1) as u32) & sh_mask
                        } else {
                            (b_raw as u32) & sh_mask
                        };
                        round_shift_right_i128(i128::from(a_s), sh, vxrm) as u64
                    }
                    _ => return Err(()),
                }
            } else {
                // OPMVV / OPMVX single-width ops.
                let vd_u = cpu.vec.get_elem_u64(op.vd, i, sb, vt.vlenb);
                match op.funct6 {
                    0x08 => {
                        let sum = u128::from(a_u) + u128::from(b_u);
                        round_shift_right_u128(sum, 1, vxrm) as u64
                    }
                    0x09 => {
                        let sum = i128::from(a_s) + i128::from(b_s);
                        round_shift_right_i128(sum, 1, vxrm) as u64
                    }
                    0x0a => {
                        let diff = i128::from(a_u) - i128::from(b_u);
                        round_shift_right_i128(diff, 1, vxrm) as u64
                    }
                    0x0b => {
                        let diff = i128::from(a_s) - i128::from(b_s);
                        round_shift_right_i128(diff, 1, vxrm) as u64
                    }
                    0x20 => a_u.checked_div(b_u).unwrap_or(elem_mask(bits)),
                    0x21 => {
                        if b_s == 0 {
                            u64::MAX
                        } else if i128::from(a_s) == signed_min(bits)
                            && b_s == -1
                        {
                            a_s as u64
                        } else {
                            (a_s / b_s) as u64
                        }
                    }
                    0x22 => {
                        if b_u == 0 {
                            a_u
                        } else {
                            a_u % b_u
                        }
                    }
                    0x23 => {
                        if b_s == 0 {
                            a_s as u64
                        } else if i128::from(a_s) == signed_min(bits)
                            && b_s == -1
                        {
                            0
                        } else {
                            (a_s % b_s) as u64
                        }
                    }
                    0x24 => {
                        let prod = u128::from(a_u) * u128::from(b_u);
                        (prod >> bits) as u64
                    }
                    0x25 => a_u.wrapping_mul(b_u),
                    0x26 => {
                        let prod = i128::from(a_s) * i128::from(b_u);
                        (prod >> bits) as u64
                    }
                    0x27 => {
                        let prod = i128::from(a_s) * i128::from(b_s);
                        (prod >> bits) as u64
                    }
                    0x29 => b_u.wrapping_mul(vd_u).wrapping_add(a_u), // vmadd
                    0x2b => a_u.wrapping_sub(b_u.wrapping_mul(vd_u)), // vnmsub
                    0x2d => vd_u.wrapping_add(b_u.wrapping_mul(a_u)), // vmacc
                    0x2f => vd_u.wrapping_sub(b_u.wrapping_mul(a_u)), // vnmsac
                    _ => return Err(()),
                }
            };
            out.set_elem_u64(op.vd, i, sb, vt.vlenb, zext_elem(res, sb));
        }
    }

    cpu.vec = out;
    if sat {
        cpu.csr.vxsat = 1;
    }
    cpu.csr.vstart = 0;
    mark_vs_dirty(cpu);
    Ok(())
}

fn rotate_elem(val: u64, sew_bits: usize, sh: u32, is_rol: bool) -> u64 {
    match sew_bits {
        8 => {
            let v = val as u8;
            u64::from(if is_rol {
                v.rotate_left(sh)
            } else {
                v.rotate_right(sh)
            })
        }
        16 => {
            let v = val as u16;
            u64::from(if is_rol {
                v.rotate_left(sh)
            } else {
                v.rotate_right(sh)
            })
        }
        32 => {
            let v = val as u32;
            u64::from(if is_rol {
                v.rotate_left(sh)
            } else {
                v.rotate_right(sh)
            })
        }
        _ => {
            if is_rol {
                val.rotate_left(sh)
            } else {
                val.rotate_right(sh)
            }
        }
    }
}

fn exec_compare_or_carry_mask(
    cpu: &mut RiscvCpu,
    op: VecOpInsn,
    vt: VtypeCfg,
) -> Result<(), ()> {
    let regs = vt.lmul_regs();
    check_reg_align(op.vs2, regs)?;
    check_narrow_overlap(op.vd, 1, op.vs2, regs)?;
    if op.funct3 == 0b000 {
        check_reg_align(op.rs1, regs)?;
        check_narrow_overlap(op.vd, 1, op.rs1, regs)?;
    }

    let vl = cpu.csr.vl as usize;
    let vstart = cpu.csr.vstart as usize;
    let sb = vt.sew_bytes;
    let bits = vt.sew_bits;
    let mut out = cpu.vec.clone();

    if vstart < vl {
        for i in vstart..vl {
            let is_carry = matches!(op.funct6, 0x11 | 0x13);
            if !is_carry && !cpu.vec.is_active(op.vm, i) {
                continue;
            }
            let a_u = cpu.vec.get_elem_u64(op.vs2, i, sb, vt.vlenb);
            let b_raw = read_op1(cpu, op, i, sb, vt.vlenb);
            let b_u = zext_elem(b_raw, sb);
            let a_s = sext_elem(a_u, sb);
            let b_s = sext_elem(b_raw, sb);

            let bit = match op.funct6 {
                0x11 => {
                    let c = if !op.vm {
                        u128::from(cpu.vec.mask_bit(0, i))
                    } else {
                        0
                    };
                    let sum = u128::from(a_u) + u128::from(b_u) + c;
                    sum > unsigned_max(bits)
                }
                0x13 => {
                    let c = if !op.vm {
                        u128::from(cpu.vec.mask_bit(0, i))
                    } else {
                        0
                    };
                    u128::from(a_u) < u128::from(b_u) + c
                }
                0x18 => a_u == b_u,
                0x19 => a_u != b_u,
                0x1a => a_u < b_u,
                0x1b => a_s < b_s,
                0x1c => a_u <= b_u,
                0x1d => a_s <= b_s,
                0x1e => a_u > b_u,
                0x1f => a_s > b_s,
                _ => return Err(()),
            };
            out.set_mask_bit(op.vd, i, bit);
        }
    }

    cpu.vec = out;
    cpu.csr.vstart = 0;
    mark_vs_dirty(cpu);
    Ok(())
}

fn exec_vxunary0(
    cpu: &mut RiscvCpu,
    op: VecOpInsn,
    vt: VtypeCfg,
) -> Result<(), ()> {
    let regs = vt.lmul_regs();
    let vl = cpu.csr.vl as usize;
    let vstart = cpu.csr.vstart as usize;

    // Zvbb unary ops: vbrev8.v, vrev8.v, vbrev.v, vclz.v, vctz.v, vcpop.v.
    if matches!(op.rs1, 0x08..=0x0a | 0x0c..=0x0e) {
        check_reg_align(op.vd, regs)?;
        check_reg_align(op.vs2, regs)?;
        check_mask_vd_overlap(op.vm, op.vd, regs)?;
        let sb = vt.sew_bytes;
        let bits = vt.sew_bits;
        let mut out = cpu.vec.clone();
        if vstart < vl {
            for i in vstart..vl {
                if !cpu.vec.is_active(op.vm, i) {
                    continue;
                }
                let v = cpu.vec.get_elem_u64(op.vs2, i, sb, vt.vlenb);
                let res = match op.rs1 {
                    0x08 => {
                        // vbrev8.v: reverse bits within each byte.
                        let mut r = 0u64;
                        for b in 0..sb {
                            let byte = ((v >> (b * 8)) & 0xff) as u8;
                            r |= u64::from(byte.reverse_bits()) << (b * 8);
                        }
                        r
                    }
                    0x09 => match sb {
                        1 => v & 0xff,
                        2 => u64::from((v as u16).swap_bytes()),
                        4 => u64::from((v as u32).swap_bytes()),
                        _ => v.swap_bytes(),
                    },
                    0x0a => match sb {
                        1 => u64::from((v as u8).reverse_bits()),
                        2 => u64::from((v as u16).reverse_bits()),
                        4 => u64::from((v as u32).reverse_bits()),
                        _ => v.reverse_bits(),
                    },
                    0x0c => match bits {
                        8 => u64::from((v as u8).leading_zeros()),
                        16 => u64::from((v as u16).leading_zeros()),
                        32 => u64::from((v as u32).leading_zeros()),
                        _ => u64::from(v.leading_zeros()),
                    },
                    0x0d => match bits {
                        8 => u64::from((v as u8).trailing_zeros()),
                        16 => u64::from((v as u16).trailing_zeros()),
                        32 => u64::from((v as u32).trailing_zeros()),
                        _ => u64::from(v.trailing_zeros()),
                    },
                    0x0e => u64::from(zext_elem(v, sb).count_ones()),
                    _ => unreachable!(),
                };
                out.set_elem_u64(op.vd, i, sb, vt.vlenb, zext_elem(res, sb));
            }
        }
        cpu.vec = out;
        cpu.csr.vstart = 0;
        mark_vs_dirty(cpu);
        return Ok(());
    }

    // vzext.vf{2,4,8} / vsext.vf{2,4,8}
    let (factor, signed) = match op.rs1 {
        0x02 => (8usize, false),
        0x03 => (8usize, true),
        0x04 => (4usize, false),
        0x05 => (4usize, true),
        0x06 => (2usize, false),
        0x07 => (2usize, true),
        _ => return Err(()),
    };
    if vt.sew_bits < 8 * factor {
        return Err(());
    }
    let src_eew_bits = vt.sew_bits / factor;
    let src_sb = src_eew_bits / 8;
    let (src_regs, src_den) = vt.emul_for_eew(src_eew_bits).ok_or(())?;
    check_reg_align(op.vd, regs)?;
    check_reg_align(op.vs2, src_regs)?;
    check_mask_vd_overlap(op.vm, op.vd, regs)?;
    check_widen_overlap(op.vd, regs, op.vs2, src_regs, src_den == 1)?;

    let mut out = cpu.vec.clone();
    if vstart < vl {
        for i in vstart..vl {
            if !cpu.vec.is_active(op.vm, i) {
                continue;
            }
            let raw = cpu.vec.get_elem_u64(op.vs2, i, src_sb, vt.vlenb);
            let val = if signed {
                sext_elem(raw, src_sb) as u64
            } else {
                zext_elem(raw, src_sb)
            };
            out.set_elem_u64(
                op.vd,
                i,
                vt.sew_bytes,
                vt.vlenb,
                zext_elem(val, vt.sew_bytes),
            );
        }
    }
    cpu.vec = out;
    cpu.csr.vstart = 0;
    mark_vs_dirty(cpu);
    Ok(())
}

fn exec_widening(
    cpu: &mut RiscvCpu,
    op: VecOpInsn,
    vt: VtypeCfg,
) -> Result<(), ()> {
    let wide_bits = vt.sew_bits * 2;
    if wide_bits > cpu.profile.cfg.effective_elen() {
        return Err(());
    }
    let wide_sb = wide_bits / 8;
    let narrow_sb = vt.sew_bytes;
    let narrow_regs = vt.lmul_regs();
    let (wide_num, _wide_den) = vt.emul_for_eew(wide_bits).ok_or(())?;
    let wide_regs = wide_num;
    let emul_ge_one = vt.lmul_den == 1;

    let is_w_src2 = matches!(op.funct3, 0b010 | 0b110)
        && (0x34..=0x37).contains(&op.funct6);
    let is_vv = matches!(op.funct3, 0b000 | 0b010);

    check_reg_align(op.vd, wide_regs)?;
    if is_w_src2 {
        check_reg_align(op.vs2, wide_regs)?;
    } else {
        check_reg_align(op.vs2, narrow_regs)?;
        check_widen_overlap(
            op.vd,
            wide_regs,
            op.vs2,
            narrow_regs,
            emul_ge_one,
        )?;
    }
    if is_vv {
        check_reg_align(op.rs1, narrow_regs)?;
        check_widen_overlap(
            op.vd,
            wide_regs,
            op.rs1,
            narrow_regs,
            emul_ge_one,
        )?;
    }
    check_mask_vd_overlap(op.vm, op.vd, wide_regs)?;

    let vl = cpu.csr.vl as usize;
    let vstart = cpu.csr.vstart as usize;
    let mut out: VectorState = cpu.vec.clone();

    if vstart < vl {
        for i in vstart..vl {
            if !cpu.vec.is_active(op.vm, i) {
                continue;
            }
            let res: u64 = if !matches!(op.funct3, 0b010 | 0b110) {
                // Zvbb vwsll.vv / vwsll.vx / vwsll.vi
                let a = cpu.vec.get_elem_u64(op.vs2, i, narrow_sb, vt.vlenb);
                let sh_raw = match op.funct3 {
                    0b000 => {
                        cpu.vec.get_elem_u64(op.rs1, i, narrow_sb, vt.vlenb)
                    }
                    0b011 => uimm5(op.rs1),
                    _ => cpu.gpr[op.rs1],
                };
                let sh = (sh_raw as u32) & ((wide_bits - 1) as u32);
                zext_elem(a, narrow_sb).wrapping_shl(sh)
            } else {
                let b_raw = read_op1(cpu, op, i, narrow_sb, vt.vlenb);
                let b_u = zext_elem(b_raw, narrow_sb);
                let b_s = sext_elem(b_raw, narrow_sb);
                let vd_w = cpu.vec.get_elem_u64(op.vd, i, wide_sb, vt.vlenb);

                if is_w_src2 {
                    let a_w =
                        cpu.vec.get_elem_u64(op.vs2, i, wide_sb, vt.vlenb);
                    let a_ws = sext_elem(a_w, wide_sb);
                    match op.funct6 {
                        0x34 => a_w.wrapping_add(b_u),
                        0x35 => a_ws.wrapping_add(b_s) as u64,
                        0x36 => a_w.wrapping_sub(b_u),
                        0x37 => a_ws.wrapping_sub(b_s) as u64,
                        _ => return Err(()),
                    }
                } else {
                    let a_u =
                        cpu.vec.get_elem_u64(op.vs2, i, narrow_sb, vt.vlenb);
                    let a_s = sext_elem(a_u, narrow_sb);
                    match op.funct6 {
                        0x30 => a_u.wrapping_add(b_u),
                        0x31 => a_s.wrapping_add(b_s) as u64,
                        0x32 => a_u.wrapping_sub(b_u),
                        0x33 => a_s.wrapping_sub(b_s) as u64,
                        0x38 => a_u.wrapping_mul(b_u),
                        0x3a => (i128::from(a_s) * i128::from(b_u)) as u64,
                        0x3b => a_s.wrapping_mul(b_s) as u64,
                        0x3c => vd_w.wrapping_add(b_u.wrapping_mul(a_u)),
                        0x3d => vd_w.wrapping_add(b_s.wrapping_mul(a_s) as u64),
                        0x3e => {
                            // vwmaccus.vx: unsigned rs1 * signed vs2 + vd
                            let prod = i128::from(b_u) * i128::from(a_s);
                            vd_w.wrapping_add(prod as u64)
                        }
                        0x3f => {
                            // vwmaccsu.{vv,vx}: signed op1 * unsigned vs2 + vd
                            let prod = i128::from(b_s) * i128::from(a_u);
                            vd_w.wrapping_add(prod as u64)
                        }
                        _ => return Err(()),
                    }
                }
            };
            out.set_elem_u64(
                op.vd,
                i,
                wide_sb,
                vt.vlenb,
                zext_elem(res, wide_sb),
            );
        }
    }

    cpu.vec = out;
    cpu.csr.vstart = 0;
    mark_vs_dirty(cpu);
    Ok(())
}

fn exec_narrowing(
    cpu: &mut RiscvCpu,
    op: VecOpInsn,
    vt: VtypeCfg,
) -> Result<(), ()> {
    let wide_bits = vt.sew_bits * 2;
    if wide_bits > cpu.profile.cfg.effective_elen() {
        return Err(());
    }
    let wide_sb = wide_bits / 8;
    let narrow_sb = vt.sew_bytes;
    let narrow_regs = vt.lmul_regs();
    let wide_regs = vt.emul_regs(wide_bits).ok_or(())?;

    check_reg_align(op.vd, narrow_regs)?;
    check_reg_align(op.vs2, wide_regs)?;
    if op.funct3 == 0b000 {
        check_reg_align(op.rs1, narrow_regs)?;
    }
    check_narrow_overlap(op.vd, narrow_regs, op.vs2, wide_regs)?;
    check_mask_vd_overlap(op.vm, op.vd, narrow_regs)?;

    let vl = cpu.csr.vl as usize;
    let vstart = cpu.csr.vstart as usize;
    let vxrm = cpu.csr.vxrm;
    let sh_mask = (wide_bits - 1) as u32;
    let mut out = cpu.vec.clone();
    let mut sat = false;

    if vstart < vl {
        for i in vstart..vl {
            if !cpu.vec.is_active(op.vm, i) {
                continue;
            }
            let a_u = cpu.vec.get_elem_u64(op.vs2, i, wide_sb, vt.vlenb);
            let a_s = sext_elem(a_u, wide_sb);
            let sh_raw = match op.funct3 {
                0b000 => cpu.vec.get_elem_u64(op.rs1, i, narrow_sb, vt.vlenb),
                0b011 => uimm5(op.rs1),
                _ => cpu.gpr[op.rs1],
            };
            let sh = (sh_raw as u32) & sh_mask;

            let res = match op.funct6 {
                0x2c => a_u >> sh,
                0x2d => (a_s >> sh) as u64,
                0x2e => {
                    let rounded =
                        round_shift_right_u128(u128::from(a_u), sh, vxrm);
                    let max = unsigned_max(vt.sew_bits);
                    if rounded > max {
                        sat = true;
                        max as u64
                    } else {
                        rounded as u64
                    }
                }
                0x2f => {
                    let rounded =
                        round_shift_right_i128(i128::from(a_s), sh, vxrm);
                    let min = signed_min(vt.sew_bits);
                    let max = signed_max(vt.sew_bits);
                    if rounded < min {
                        sat = true;
                        min as u64
                    } else if rounded > max {
                        sat = true;
                        max as u64
                    } else {
                        rounded as u64
                    }
                }
                _ => return Err(()),
            };
            out.set_elem_u64(
                op.vd,
                i,
                narrow_sb,
                vt.vlenb,
                zext_elem(res, narrow_sb),
            );
        }
    }

    cpu.vec = out;
    if sat {
        cpu.csr.vxsat = 1;
    }
    cpu.csr.vstart = 0;
    mark_vs_dirty(cpu);
    Ok(())
}
