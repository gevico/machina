//! RVV 1.0 and Zvfhmin floating-point vector ops using `machina-softfloat`.

use core::cmp::Ordering;

use machina_softfloat::env::{ExcFlags, FloatEnv, RoundMode};
use machina_softfloat::ops::{
    add, compare, convert, div, fma, minmax, mul, sqrt,
};
use machina_softfloat::types::{Float16, Float32, Float64};

use super::super::cpu::RiscvCpu;
use super::super::fpu::{
    FFLAGS_DZ, FFLAGS_MASK, FFLAGS_NV, FFLAGS_NX, FFLAGS_OF, FFLAGS_UF,
};
use super::decode::VecOpInsn;
use super::{
    active_vtype, check_fs_enabled, check_mask_vd_overlap,
    check_narrow_overlap, check_reg_align, check_widen_overlap, mark_fs_dirty,
    mark_vs_dirty, sext_elem, zext_elem, VtypeCfg,
};

/// RVV 1.0 §13.9 7-bit reciprocal square-root estimate lookup table.
const RSQRT7_TABLE: [u8; 128] = [
    52, 51, 50, 48, 47, 46, 44, 43, 42, 41, 40, 39, 38, 36, 35, 34, 33, 32, 31,
    30, 30, 29, 28, 27, 26, 25, 24, 23, 23, 22, 21, 20, 19, 19, 18, 17, 16, 16,
    15, 14, 14, 13, 12, 12, 11, 10, 10, 9, 9, 8, 7, 7, 6, 6, 5, 4, 4, 3, 3, 2,
    2, 1, 1, 0, 127, 125, 123, 121, 119, 118, 116, 114, 113, 111, 109, 108,
    106, 105, 103, 102, 100, 99, 97, 96, 95, 93, 92, 91, 90, 88, 87, 86, 85,
    84, 83, 82, 80, 79, 78, 77, 76, 75, 74, 73, 72, 71, 70, 70, 69, 68, 67, 66,
    65, 64, 63, 63, 62, 61, 60, 59, 59, 58, 57, 56, 56, 55, 54, 53,
];

/// RVV 1.0 §13.10 7-bit reciprocal estimate lookup table.
const REC7_TABLE: [u8; 128] = [
    127, 125, 123, 121, 119, 117, 116, 114, 112, 110, 109, 107, 105, 104, 102,
    100, 99, 97, 96, 94, 93, 91, 90, 88, 87, 85, 84, 83, 81, 80, 79, 77, 76,
    75, 74, 72, 71, 70, 69, 68, 66, 65, 64, 63, 62, 61, 60, 59, 58, 57, 56, 55,
    54, 53, 52, 51, 50, 49, 48, 47, 46, 45, 44, 43, 42, 41, 40, 40, 39, 38, 37,
    36, 35, 35, 34, 33, 32, 31, 31, 30, 29, 28, 28, 27, 26, 25, 25, 24, 23, 23,
    22, 21, 21, 20, 19, 19, 18, 17, 17, 16, 15, 15, 14, 14, 13, 12, 12, 11, 11,
    10, 9, 9, 8, 8, 7, 7, 6, 5, 5, 4, 4, 3, 3, 2, 2, 1, 1, 0,
];

fn make_fp_env(
    cpu: &RiscvCpu,
    rm_override: Option<RoundMode>,
) -> Result<FloatEnv, ()> {
    let mode = match rm_override {
        Some(m) => m,
        None => match cpu.frm & 0x7 {
            0 => RoundMode::NearEven,
            1 => RoundMode::ToZero,
            2 => RoundMode::Down,
            3 => RoundMode::Up,
            4 => RoundMode::NearMaxMag,
            _ => return Err(()),
        },
    };
    let mut fe = FloatEnv::new(mode);
    fe.set_default_nan(true);
    Ok(fe)
}

fn commit_fp_flags(cpu: &mut RiscvCpu, fe: &FloatEnv) {
    let f = fe.flags();
    let mut rv = 0u64;
    if f.contains(ExcFlags::INVALID) {
        rv |= FFLAGS_NV;
    }
    if f.contains(ExcFlags::DIVBYZERO) {
        rv |= FFLAGS_DZ;
    }
    if f.contains(ExcFlags::OVERFLOW) {
        rv |= FFLAGS_OF;
    }
    if f.contains(ExcFlags::UNDERFLOW) {
        rv |= FFLAGS_UF;
    }
    if f.contains(ExcFlags::INEXACT) {
        rv |= FFLAGS_NX;
    }
    if rv != 0 {
        cpu.fflags = (cpu.fflags | rv) & FFLAGS_MASK;
        cpu.csr.fflags = cpu.fflags;
        mark_fs_dirty(cpu);
    }
}

fn check_fp_width_supported(cpu: &RiscvCpu, sew_bits: usize) -> Result<(), ()> {
    check_fs_enabled(cpu)?;
    match sew_bits {
        32 if cpu.profile.cfg.has_vec_fp32() => Ok(()),
        64 if cpu.profile.cfg.has_vec_fp64() => Ok(()),
        _ => Err(()),
    }
}

fn unbox_scalar_fp(raw: u64, sew_bits: usize) -> u64 {
    match sew_bits {
        16 => {
            if (raw & 0xffff_ffff_ffff_0000) == 0xffff_ffff_ffff_0000 {
                raw & 0xffff
            } else {
                0x7e00
            }
        }
        32 => {
            if (raw >> 32) == 0xffff_ffff {
                raw & 0xffff_ffff
            } else {
                0x7fc0_0000
            }
        }
        _ => raw,
    }
}

fn read_fp_op1(
    cpu: &RiscvCpu,
    op: VecOpInsn,
    idx: usize,
    sew_bits: usize,
    vlenb: usize,
) -> u64 {
    if op.funct3 == 0b001 {
        cpu.vec.get_elem_u64(op.rs1, idx, sew_bits / 8, vlenb)
    } else {
        unbox_scalar_fp(cpu.fpr[op.rs1], sew_bits)
    }
}

/// Execute any OPFVV / OPFVF vector floating-point instruction.
pub fn exec_float(cpu: &mut RiscvCpu, op: VecOpInsn) -> Result<(), ()> {
    let vt = active_vtype(cpu)?;

    // VFUNARY0 (conversions, including Zvfhmin f16<->f32).
    if op.funct3 == 0b001 && op.funct6 == 0x12 {
        return exec_fp_convert(cpu, op, vt);
    }

    // VFUNARY1 (vfsqrt, vfrsqrt7, vfrec7, vfclass).
    if op.funct3 == 0b001 && op.funct6 == 0x13 {
        return exec_fp_unary1(cpu, op, vt);
    }

    // Single-width FP reductions: 0x01, 0x03, 0x05, 0x07 (OPFVV).
    if op.funct3 == 0b001 && matches!(op.funct6, 0x01 | 0x03 | 0x05 | 0x07) {
        return exec_fp_reduction(cpu, op, vt);
    }

    // Widening FP reductions: 0x31 (vfwredusum), 0x33 (vfwredosum).
    if op.funct3 == 0b001 && matches!(op.funct6, 0x31 | 0x33) {
        return exec_fp_wide_reduction(cpu, op, vt);
    }

    // Widening FP arithmetic: 0x30, 0x32, 0x34, 0x36, 0x38, 0x3c..=0x3f.
    if matches!(op.funct6, 0x30 | 0x32 | 0x34 | 0x36 | 0x38 | 0x3c..=0x3f) {
        return exec_fp_widening(cpu, op, vt);
    }

    // FP comparisons producing mask: 0x18, 0x19, 0x1b, 0x1c, 0x1d, 0x1f.
    if matches!(op.funct6, 0x18 | 0x19 | 0x1b | 0x1c | 0x1d | 0x1f) {
        return exec_fp_compare(cpu, op, vt);
    }

    // Standard single-width FP arithmetic / FMA / min-max / sgnj / merge-mv.
    check_fp_width_supported(cpu, vt.sew_bits)?;
    let regs = vt.lmul_regs();
    check_reg_align(op.vd, regs)?;
    if !(op.funct6 == 0x17 && op.vm) {
        check_reg_align(op.vs2, regs)?;
    }
    if op.funct3 == 0b001 {
        check_reg_align(op.rs1, regs)?;
    }
    check_mask_vd_overlap(op.vm, op.vd, regs)?;

    let needs_rm = !matches!(op.funct6, 0x04 | 0x06 | 0x08..=0x0a | 0x17);
    let mut fe = if needs_rm {
        make_fp_env(cpu, None)?
    } else {
        make_fp_env(cpu, Some(RoundMode::NearEven))?
    };

    let vl = cpu.csr.vl as usize;
    let vstart = cpu.csr.vstart as usize;
    let sb = vt.sew_bytes;
    let mut out = cpu.vec.clone();

    if vstart < vl {
        for i in vstart..vl {
            if op.funct6 != 0x17 && !cpu.vec.is_active(op.vm, i) {
                continue;
            }
            let a = if op.funct6 == 0x17 && op.vm {
                0
            } else {
                cpu.vec.get_elem_u64(op.vs2, i, sb, vt.vlenb)
            };
            let b = read_fp_op1(cpu, op, i, vt.sew_bits, vt.vlenb);
            let d = cpu.vec.get_elem_u64(op.vd, i, sb, vt.vlenb);

            let res = if op.funct6 == 0x17 {
                if op.vm || cpu.vec.mask_bit(0, i) {
                    b
                } else {
                    a
                }
            } else if vt.sew_bits == 32 {
                exec_fp_op_f32(op.funct6, a as u32, b as u32, d as u32, &mut fe)
                    .ok_or(())? as u64
            } else {
                exec_fp_op_f64(op.funct6, a, b, d, &mut fe).ok_or(())?
            };
            out.set_elem_u64(op.vd, i, sb, vt.vlenb, zext_elem(res, sb));
        }
    }

    cpu.vec = out;
    commit_fp_flags(cpu, &fe);
    cpu.csr.vstart = 0;
    mark_vs_dirty(cpu);
    Ok(())
}

fn exec_fp_op_f32(
    funct6: u32,
    a: u32,
    b: u32,
    d: u32,
    fe: &mut FloatEnv,
) -> Option<u32> {
    let fa = Float32::from_bits(a);
    let fb = Float32::from_bits(b);
    let fd = Float32::from_bits(d);
    let neg = |x: u32| Float32::from_bits(x ^ 0x8000_0000);
    let r = match funct6 {
        0x00 => add::add(fa, fb, fe).to_bits(),
        0x02 => add::sub(fa, fb, fe).to_bits(),
        0x04 => minmax::min(fa, fb, fe).to_bits(),
        0x06 => minmax::max(fa, fb, fe).to_bits(),
        0x08 => (a & 0x7fff_ffff) | (b & 0x8000_0000),
        0x09 => (a & 0x7fff_ffff) | ((b ^ 0x8000_0000) & 0x8000_0000),
        0x0a => a ^ (b & 0x8000_0000),
        0x20 => div::div(fa, fb, fe).to_bits(),
        0x21 => div::div(fb, fa, fe).to_bits(),
        0x24 => mul::mul(fa, fb, fe).to_bits(),
        0x27 => add::sub(fb, fa, fe).to_bits(),
        0x28 => fma::fma(fb, fd, fa, fe).to_bits(), // vfmadd
        0x29 => fma::fma(neg(b), fd, neg(a), fe).to_bits(), // vfnmadd
        0x2a => fma::fma(fb, fd, neg(a), fe).to_bits(), // vfmsub
        0x2b => fma::fma(neg(b), fd, fa, fe).to_bits(), // vfnmsub
        0x2c => fma::fma(fb, fa, fd, fe).to_bits(), // vfmacc
        0x2d => fma::fma(neg(b), fa, neg(d), fe).to_bits(), // vfnmacc
        0x2e => fma::fma(fb, fa, neg(d), fe).to_bits(), // vfmsac
        0x2f => fma::fma(neg(b), fa, fd, fe).to_bits(), // vfnmsac
        _ => return None,
    };
    Some(r)
}

fn exec_fp_op_f64(
    funct6: u32,
    a: u64,
    b: u64,
    d: u64,
    fe: &mut FloatEnv,
) -> Option<u64> {
    let fa = Float64::from_bits(a);
    let fb = Float64::from_bits(b);
    let fd = Float64::from_bits(d);
    let sign = 1u64 << 63;
    let neg = |x: u64| Float64::from_bits(x ^ sign);
    let r = match funct6 {
        0x00 => add::add(fa, fb, fe).to_bits(),
        0x02 => add::sub(fa, fb, fe).to_bits(),
        0x04 => minmax::min(fa, fb, fe).to_bits(),
        0x06 => minmax::max(fa, fb, fe).to_bits(),
        0x08 => (a & !sign) | (b & sign),
        0x09 => (a & !sign) | ((b ^ sign) & sign),
        0x0a => a ^ (b & sign),
        0x20 => div::div(fa, fb, fe).to_bits(),
        0x21 => div::div(fb, fa, fe).to_bits(),
        0x24 => mul::mul(fa, fb, fe).to_bits(),
        0x27 => add::sub(fb, fa, fe).to_bits(),
        0x28 => fma::fma(fb, fd, fa, fe).to_bits(),
        0x29 => fma::fma(neg(b), fd, neg(a), fe).to_bits(),
        0x2a => fma::fma(fb, fd, neg(a), fe).to_bits(),
        0x2b => fma::fma(neg(b), fd, fa, fe).to_bits(),
        0x2c => fma::fma(fb, fa, fd, fe).to_bits(),
        0x2d => fma::fma(neg(b), fa, neg(d), fe).to_bits(),
        0x2e => fma::fma(fb, fa, neg(d), fe).to_bits(),
        0x2f => fma::fma(neg(b), fa, fd, fe).to_bits(),
        _ => return None,
    };
    Some(r)
}

fn exec_fp_compare(
    cpu: &mut RiscvCpu,
    op: VecOpInsn,
    vt: VtypeCfg,
) -> Result<(), ()> {
    check_fp_width_supported(cpu, vt.sew_bits)?;
    let regs = vt.lmul_regs();
    check_reg_align(op.vs2, regs)?;
    check_narrow_overlap(op.vd, 1, op.vs2, regs)?;
    if op.funct3 == 0b001 {
        check_reg_align(op.rs1, regs)?;
        check_narrow_overlap(op.vd, 1, op.rs1, regs)?;
    }

    let mut fe = make_fp_env(cpu, Some(RoundMode::NearEven))?;
    let vl = cpu.csr.vl as usize;
    let vstart = cpu.csr.vstart as usize;
    let sb = vt.sew_bytes;
    let mut out = cpu.vec.clone();

    if vstart < vl {
        for i in vstart..vl {
            if !cpu.vec.is_active(op.vm, i) {
                continue;
            }
            let a = cpu.vec.get_elem_u64(op.vs2, i, sb, vt.vlenb);
            let b = read_fp_op1(cpu, op, i, vt.sew_bits, vt.vlenb);
            let quiet = matches!(op.funct6, 0x18 | 0x1c);
            let ord = if vt.sew_bits == 32 {
                let fa = Float32::from_bits(a as u32);
                let fb = Float32::from_bits(b as u32);
                if quiet {
                    compare::compare_quiet(fa, fb, &mut fe)
                } else {
                    compare::compare(fa, fb, &mut fe)
                }
            } else {
                let fa = Float64::from_bits(a);
                let fb = Float64::from_bits(b);
                if quiet {
                    compare::compare_quiet(fa, fb, &mut fe)
                } else {
                    compare::compare(fa, fb, &mut fe)
                }
            };
            let bit = match op.funct6 {
                0x18 => ord == Some(Ordering::Equal),
                0x19 => matches!(ord, Some(Ordering::Less | Ordering::Equal)),
                0x1b => ord == Some(Ordering::Less),
                0x1c => ord != Some(Ordering::Equal),
                0x1d => ord == Some(Ordering::Greater),
                0x1f => {
                    matches!(ord, Some(Ordering::Greater | Ordering::Equal))
                }
                _ => return Err(()),
            };
            out.set_mask_bit(op.vd, i, bit);
        }
    }

    cpu.vec = out;
    commit_fp_flags(cpu, &fe);
    cpu.csr.vstart = 0;
    mark_vs_dirty(cpu);
    Ok(())
}

fn exec_fp_unary1(
    cpu: &mut RiscvCpu,
    op: VecOpInsn,
    vt: VtypeCfg,
) -> Result<(), ()> {
    check_fp_width_supported(cpu, vt.sew_bits)?;
    let regs = vt.lmul_regs();
    check_reg_align(op.vd, regs)?;
    check_reg_align(op.vs2, regs)?;
    check_mask_vd_overlap(op.vm, op.vd, regs)?;

    let mut fe = if op.rs1 == 16 {
        make_fp_env(cpu, Some(RoundMode::NearEven))?
    } else {
        make_fp_env(cpu, None)?
    };
    let vl = cpu.csr.vl as usize;
    let vstart = cpu.csr.vstart as usize;
    let sb = vt.sew_bytes;
    let mut out = cpu.vec.clone();

    if vstart < vl {
        for i in vstart..vl {
            if !cpu.vec.is_active(op.vm, i) {
                continue;
            }
            let a = cpu.vec.get_elem_u64(op.vs2, i, sb, vt.vlenb);
            let res = match op.rs1 {
                0 => {
                    if vt.sew_bits == 32 {
                        sqrt::sqrt(Float32::from_bits(a as u32), &mut fe)
                            .to_bits() as u64
                    } else {
                        sqrt::sqrt(Float64::from_bits(a), &mut fe).to_bits()
                    }
                }
                4 => rsqrt7(a, vt.sew_bits, &mut fe),
                5 => rec7(a, vt.sew_bits, &mut fe),
                16 => {
                    if vt.sew_bits == 32 {
                        fclass_f32(a as u32)
                    } else {
                        fclass_f64(a)
                    }
                }
                _ => return Err(()),
            };
            out.set_elem_u64(op.vd, i, sb, vt.vlenb, zext_elem(res, sb));
        }
    }

    cpu.vec = out;
    commit_fp_flags(cpu, &fe);
    cpu.csr.vstart = 0;
    mark_vs_dirty(cpu);
    Ok(())
}

fn fclass_f32(bits: u32) -> u64 {
    let sign = (bits >> 31) != 0;
    let exp = (bits >> 23) & 0xff;
    let frac = bits & 0x7f_ffff;
    if exp == 0xff {
        if frac == 0 {
            if sign {
                1 << 0
            } else {
                1 << 7
            }
        } else if (frac & 0x40_0000) != 0 {
            1 << 9
        } else {
            1 << 8
        }
    } else if exp == 0 {
        if frac == 0 {
            if sign {
                1 << 3
            } else {
                1 << 4
            }
        } else if sign {
            1 << 2
        } else {
            1 << 5
        }
    } else if sign {
        1 << 1
    } else {
        1 << 6
    }
}

fn fclass_f64(bits: u64) -> u64 {
    let sign = (bits >> 63) != 0;
    let exp = (bits >> 52) & 0x7ff;
    let frac = bits & 0xf_ffff_ffff_ffff;
    if exp == 0x7ff {
        if frac == 0 {
            if sign {
                1 << 0
            } else {
                1 << 7
            }
        } else if (frac & 0x8_0000_0000_0000) != 0 {
            1 << 9
        } else {
            1 << 8
        }
    } else if exp == 0 {
        if frac == 0 {
            if sign {
                1 << 3
            } else {
                1 << 4
            }
        } else if sign {
            1 << 2
        } else {
            1 << 5
        }
    } else if sign {
        1 << 1
    } else {
        1 << 6
    }
}

/// RVV 1.0 §13.9 `vfrsqrt7.v` (f32 / f64).
fn rsqrt7(bits: u64, sew_bits: usize, fe: &mut FloatEnv) -> u64 {
    let (ebits, fbits, qnan): (u32, u32, u64) = if sew_bits == 32 {
        (8, 23, 0x7fc0_0000)
    } else {
        (11, 52, 0x7ff8_0000_0000_0000)
    };
    let sign = (bits >> (ebits + fbits)) & 1;
    let exp_mask = (1u64 << ebits) - 1;
    let frac_mask = (1u64 << fbits) - 1;
    let mut exp = (bits >> fbits) & exp_mask;
    let mut sig = bits & frac_mask;

    // NaN / Inf / Zero / Negative handling per RVV 1.0 Table 54.
    if exp == exp_mask {
        if sig != 0 {
            if (sig & (1u64 << (fbits - 1))) == 0 {
                fe.raise(ExcFlags::INVALID);
            }
            return qnan;
        }
        if sign != 0 {
            fe.raise(ExcFlags::INVALID);
            return qnan;
        }
        return 0; // +inf -> +0
    }
    if exp == 0 && sig == 0 {
        fe.raise(ExcFlags::DIVBYZERO);
        return (sign << (ebits + fbits)) | (exp_mask << fbits);
    }
    if sign != 0 {
        fe.raise(ExcFlags::INVALID);
        return qnan;
    }

    let mut sub_exp = exp as i64;
    if exp == 0 {
        while (sig & (1u64 << fbits)) == 0 {
            sig <<= 1;
            sub_exp -= 1;
        }
        sub_exp += 1;
        sig &= frac_mask;
    }
    let bias = (1i64 << (ebits - 1)) - 1;
    let idx = (((sub_exp & 1) as usize) << 6)
        | ((sig >> (fbits - 6)) as usize & 0x3f);
    let out_sig = u64::from(RSQRT7_TABLE[idx]) << (fbits - 7);
    let out_exp = ((3 * bias - 1 - sub_exp) / 2) as u64;
    exp = out_exp & exp_mask;
    (exp << fbits) | out_sig
}

/// RVV 1.0 §13.10 `vfrec7.v` (f32 / f64).
fn rec7(bits: u64, sew_bits: usize, fe: &mut FloatEnv) -> u64 {
    let (ebits, fbits, qnan): (u32, u32, u64) = if sew_bits == 32 {
        (8, 23, 0x7fc0_0000)
    } else {
        (11, 52, 0x7ff8_0000_0000_0000)
    };
    let sign = (bits >> (ebits + fbits)) & 1;
    let exp_mask = (1u64 << ebits) - 1;
    let frac_mask = (1u64 << fbits) - 1;
    let exp = (bits >> fbits) & exp_mask;
    let mut sig = bits & frac_mask;
    let sbits = sign << (ebits + fbits);

    if exp == exp_mask {
        if sig != 0 {
            if (sig & (1u64 << (fbits - 1))) == 0 {
                fe.raise(ExcFlags::INVALID);
            }
            return qnan;
        }
        return sbits; // +-inf -> +-0
    }
    if exp == 0 && sig == 0 {
        fe.raise(ExcFlags::DIVBYZERO);
        return sbits | (exp_mask << fbits);
    }

    let mut sub_exp = exp as i64;
    if exp == 0 {
        while (sig & (1u64 << fbits)) == 0 {
            sig <<= 1;
            sub_exp -= 1;
        }
        sub_exp += 1;
        sig &= frac_mask;
    }

    let bias = (1i64 << (ebits - 1)) - 1;
    let out_exp = 2 * bias - 1 - sub_exp;
    if out_exp >= exp_mask as i64 {
        // Overflow -> +-inf or +-max_finite depending on rounding mode.
        fe.raise(ExcFlags::OVERFLOW);
        fe.raise(ExcFlags::INEXACT);
        let rm = fe.round_mode();
        let max_fin = sbits | ((exp_mask - 1) << fbits) | frac_mask;
        let inf = sbits | (exp_mask << fbits);
        return match rm {
            RoundMode::ToZero => max_fin,
            RoundMode::Down => {
                if sign != 0 {
                    inf
                } else {
                    max_fin
                }
            }
            RoundMode::Up => {
                if sign != 0 {
                    max_fin
                } else {
                    inf
                }
            }
            _ => inf,
        };
    }

    let idx = ((sig >> (fbits - 7)) & 0x7f) as usize;
    let mut out_sig = u64::from(REC7_TABLE[idx]) << (fbits - 7);
    if out_exp <= 0 {
        // Subnormal output (exp 0 or -1).
        let shift = (1 - out_exp) as u32;
        out_sig = ((1u64 << fbits) | out_sig) >> shift;
        return sbits | (out_sig & frac_mask);
    }
    sbits | ((out_exp as u64) << fbits) | out_sig
}

fn exec_fp_convert(
    cpu: &mut RiscvCpu,
    op: VecOpInsn,
    vt: VtypeCfg,
) -> Result<(), ()> {
    check_fs_enabled(cpu)?;
    let cfg = &cpu.profile.cfg;
    let regs = vt.lmul_regs();
    let vl = cpu.csr.vl as usize;
    let vstart = cpu.csr.vstart as usize;

    let rm_override = match op.rs1 {
        6 | 7 | 14 | 15 | 22 | 23 => Some(RoundMode::ToZero),
        21 => Some(RoundMode::Odd),
        _ => None,
    };
    let mut fe = make_fp_env(cpu, rm_override)?;

    match op.rs1 {
        // Single-width conversions (SEW -> SEW): 0..=3, 6, 7.
        0..=3 | 6 | 7 => {
            check_fp_width_supported(cpu, vt.sew_bits)?;
            check_reg_align(op.vd, regs)?;
            check_reg_align(op.vs2, regs)?;
            check_mask_vd_overlap(op.vm, op.vd, regs)?;
            let sb = vt.sew_bytes;
            let mut out = cpu.vec.clone();
            if vstart < vl {
                for i in vstart..vl {
                    if !cpu.vec.is_active(op.vm, i) {
                        continue;
                    }
                    let v = cpu.vec.get_elem_u64(op.vs2, i, sb, vt.vlenb);
                    let res = match (vt.sew_bits, op.rs1) {
                        (32, 0 | 6) => u64::from(convert::to_u32(
                            Float32::from_bits(v as u32),
                            &mut fe,
                        )),
                        (32, 1 | 7) => convert::to_i32(
                            Float32::from_bits(v as u32),
                            &mut fe,
                        ) as u32 as u64,
                        (32, 2) => u64::from(
                            convert::from_u32::<Float32>(v as u32, &mut fe)
                                .to_bits(),
                        ),
                        (32, 3) => u64::from(
                            convert::from_i32::<Float32>(v as i32, &mut fe)
                                .to_bits(),
                        ),
                        (64, 0 | 6) => {
                            convert::to_u64(Float64::from_bits(v), &mut fe)
                        }
                        (64, 1 | 7) => {
                            convert::to_i64(Float64::from_bits(v), &mut fe)
                                as u64
                        }
                        (64, 2) => {
                            convert::from_u64::<Float64>(v, &mut fe).to_bits()
                        }
                        (64, 3) => {
                            convert::from_i64::<Float64>(v as i64, &mut fe)
                                .to_bits()
                        }
                        _ => return Err(()),
                    };
                    out.set_elem_u64(
                        op.vd,
                        i,
                        sb,
                        vt.vlenb,
                        zext_elem(res, sb),
                    );
                }
            }
            cpu.vec = out;
        }
        // Widening conversions (SEW -> 2*SEW): 8..=12, 14, 15.
        8..=12 | 14 | 15 => {
            let wide_bits = vt.sew_bits * 2;
            if wide_bits > cfg.effective_elen() {
                return Err(());
            }
            // Validate extension support for source/dest FP formats.
            match (vt.sew_bits, op.rs1) {
                (16, 12) => {
                    if !cfg.ext_zvfhmin || !cfg.has_vec_fp32() {
                        return Err(());
                    }
                }
                (16, 10 | 11) => {
                    if !cfg.has_vec_fp32() {
                        return Err(());
                    }
                }
                (32, 8 | 9 | 14 | 15) => {
                    if !cfg.has_vec_fp32() {
                        return Err(());
                    }
                }
                (32, 10 | 11) => {
                    if !cfg.has_vec_fp64() {
                        return Err(());
                    }
                }
                (32, 12) => {
                    if !cfg.has_vec_fp32() || !cfg.has_vec_fp64() {
                        return Err(());
                    }
                }
                (8, 10 | 11) => return Err(()), // f16 arithmetic not enabled
                _ => return Err(()),
            }
            let (wide_num, _wide_den) = vt.emul_for_eew(wide_bits).ok_or(())?;
            let wide_regs = wide_num;
            check_reg_align(op.vd, wide_regs)?;
            check_reg_align(op.vs2, regs)?;
            check_mask_vd_overlap(op.vm, op.vd, wide_regs)?;
            check_widen_overlap(
                op.vd,
                wide_regs,
                op.vs2,
                regs,
                vt.lmul_den == 1,
            )?;

            let sb = vt.sew_bytes;
            let wsb = wide_bits / 8;
            let mut out = cpu.vec.clone();
            if vstart < vl {
                for i in vstart..vl {
                    if !cpu.vec.is_active(op.vm, i) {
                        continue;
                    }
                    let v = cpu.vec.get_elem_u64(op.vs2, i, sb, vt.vlenb);
                    let res = match (vt.sew_bits, op.rs1) {
                        (16, 10) => u64::from(
                            convert::from_u32::<Float32>(v as u32, &mut fe)
                                .to_bits(),
                        ),
                        (16, 11) => u64::from(
                            convert::from_i32::<Float32>(
                                sext_elem(v, 2) as i32,
                                &mut fe,
                            )
                            .to_bits(),
                        ),
                        (16, 12) => u64::from(
                            convert::convert::<Float16, Float32>(
                                Float16::from_bits(v as u16),
                                &mut fe,
                            )
                            .to_bits(),
                        ),
                        (32, 8 | 14) => convert::to_u64(
                            Float32::from_bits(v as u32),
                            &mut fe,
                        ),
                        (32, 9 | 15) => convert::to_i64(
                            Float32::from_bits(v as u32),
                            &mut fe,
                        ) as u64,
                        (32, 10) => {
                            convert::from_u32::<Float64>(v as u32, &mut fe)
                                .to_bits()
                        }
                        (32, 11) => {
                            convert::from_i32::<Float64>(v as i32, &mut fe)
                                .to_bits()
                        }
                        (32, 12) => convert::convert::<Float32, Float64>(
                            Float32::from_bits(v as u32),
                            &mut fe,
                        )
                        .to_bits(),
                        _ => return Err(()),
                    };
                    out.set_elem_u64(
                        op.vd,
                        i,
                        wsb,
                        vt.vlenb,
                        zext_elem(res, wsb),
                    );
                }
            }
            cpu.vec = out;
        }
        // Narrowing conversions (2*SEW -> SEW): 16..=23.
        16..=23 => {
            let wide_bits = vt.sew_bits * 2;
            if wide_bits > cfg.effective_elen() {
                return Err(());
            }
            match (vt.sew_bits, op.rs1) {
                (16, 20) => {
                    if !cfg.ext_zvfhmin || !cfg.has_vec_fp32() {
                        return Err(());
                    }
                }
                (16, 16 | 17 | 22 | 23) => {
                    if !cfg.has_vec_fp32() {
                        return Err(());
                    }
                }
                (32, 16 | 17 | 22 | 23) => {
                    if !cfg.has_vec_fp64() {
                        return Err(());
                    }
                }
                (32, 18 | 19) => {
                    if !cfg.has_vec_fp32() {
                        return Err(());
                    }
                }
                (32, 20 | 21) => {
                    if !cfg.has_vec_fp32() || !cfg.has_vec_fp64() {
                        return Err(());
                    }
                }
                _ => return Err(()),
            }
            let wide_regs = vt.emul_regs(wide_bits).ok_or(())?;
            check_reg_align(op.vd, regs)?;
            check_reg_align(op.vs2, wide_regs)?;
            check_mask_vd_overlap(op.vm, op.vd, regs)?;
            check_narrow_overlap(op.vd, regs, op.vs2, wide_regs)?;

            let sb = vt.sew_bytes;
            let wsb = wide_bits / 8;
            let mut out = cpu.vec.clone();
            if vstart < vl {
                for i in vstart..vl {
                    if !cpu.vec.is_active(op.vm, i) {
                        continue;
                    }
                    let v = cpu.vec.get_elem_u64(op.vs2, i, wsb, vt.vlenb);
                    let res = match (vt.sew_bits, op.rs1) {
                        (16, 16 | 22) => {
                            let mut elem_fe = FloatEnv::new(fe.round_mode());
                            elem_fe.set_default_nan(true);
                            let u = convert::to_u32(
                                Float32::from_bits(v as u32),
                                &mut elem_fe,
                            );
                            if elem_fe.flags().contains(ExcFlags::INVALID) {
                                fe.raise(ExcFlags::INVALID);
                                if u == 0 {
                                    0
                                } else {
                                    u64::from(u16::MAX)
                                }
                            } else if u > u32::from(u16::MAX) {
                                fe.raise(ExcFlags::INVALID);
                                u64::from(u16::MAX)
                            } else {
                                fe.raise(elem_fe.flags());
                                u64::from(u as u16)
                            }
                        }
                        (16, 17 | 23) => {
                            let mut elem_fe = FloatEnv::new(fe.round_mode());
                            elem_fe.set_default_nan(true);
                            let s = convert::to_i32(
                                Float32::from_bits(v as u32),
                                &mut elem_fe,
                            );
                            if elem_fe.flags().contains(ExcFlags::INVALID) {
                                fe.raise(ExcFlags::INVALID);
                                if s < 0 {
                                    i16::MIN as u16 as u64
                                } else {
                                    i16::MAX as u16 as u64
                                }
                            } else if s < i32::from(i16::MIN) {
                                fe.raise(ExcFlags::INVALID);
                                i16::MIN as u16 as u64
                            } else if s > i32::from(i16::MAX) {
                                fe.raise(ExcFlags::INVALID);
                                i16::MAX as u16 as u64
                            } else {
                                fe.raise(elem_fe.flags());
                                s as i16 as u16 as u64
                            }
                        }
                        (16, 20) => u64::from(
                            convert::convert::<Float32, Float16>(
                                Float32::from_bits(v as u32),
                                &mut fe,
                            )
                            .to_bits(),
                        ),
                        (32, 16 | 22) => u64::from(convert::to_u32(
                            Float64::from_bits(v),
                            &mut fe,
                        )),
                        (32, 17 | 23) => {
                            convert::to_i32(Float64::from_bits(v), &mut fe)
                                as u32 as u64
                        }
                        (32, 18) => u64::from(
                            convert::from_u64::<Float32>(v, &mut fe).to_bits(),
                        ),
                        (32, 19) => u64::from(
                            convert::from_i64::<Float32>(v as i64, &mut fe)
                                .to_bits(),
                        ),
                        (32, 20 | 21) => u64::from(
                            convert::convert::<Float64, Float32>(
                                Float64::from_bits(v),
                                &mut fe,
                            )
                            .to_bits(),
                        ),
                        _ => return Err(()),
                    };
                    out.set_elem_u64(
                        op.vd,
                        i,
                        sb,
                        vt.vlenb,
                        zext_elem(res, sb),
                    );
                }
            }
            cpu.vec = out;
        }
        _ => return Err(()),
    }

    commit_fp_flags(cpu, &fe);
    cpu.csr.vstart = 0;
    mark_vs_dirty(cpu);
    Ok(())
}

fn exec_fp_widening(
    cpu: &mut RiscvCpu,
    op: VecOpInsn,
    vt: VtypeCfg,
) -> Result<(), ()> {
    // Only SEW=32 -> 2*SEW=64 widening FP arithmetic is supported (requires
    // both FP32 and FP64 vector support).
    if vt.sew_bits != 32 {
        return Err(());
    }
    check_fp_width_supported(cpu, 32)?;
    check_fp_width_supported(cpu, 64)?;

    let narrow_regs = vt.lmul_regs();
    let (wide_num, _wide_den) = vt.emul_for_eew(64).ok_or(())?;
    let wide_regs = wide_num;
    let emul_ge_one = vt.lmul_den == 1;
    let is_w_src2 = matches!(op.funct6, 0x34 | 0x36);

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
    if op.funct3 == 0b001 {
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

    let mut fe = make_fp_env(cpu, None)?;
    let vl = cpu.csr.vl as usize;
    let vstart = cpu.csr.vstart as usize;
    let mut out = cpu.vec.clone();
    let sign = 1u64 << 63;

    if vstart < vl {
        for i in vstart..vl {
            if !cpu.vec.is_active(op.vm, i) {
                continue;
            }
            let b32 = read_fp_op1(cpu, op, i, 32, vt.vlenb) as u32;
            let fb = convert::convert::<Float32, Float64>(
                Float32::from_bits(b32),
                &mut fe,
            );
            let fa = if is_w_src2 {
                Float64::from_bits(cpu.vec.get_elem_u64(op.vs2, i, 8, vt.vlenb))
            } else {
                let a32 = cpu.vec.get_elem_u64(op.vs2, i, 4, vt.vlenb) as u32;
                convert::convert::<Float32, Float64>(
                    Float32::from_bits(a32),
                    &mut fe,
                )
            };
            let fd =
                Float64::from_bits(cpu.vec.get_elem_u64(op.vd, i, 8, vt.vlenb));
            let neg = |x: Float64| Float64::from_bits(x.to_bits() ^ sign);
            let res = match op.funct6 {
                0x30 | 0x34 => add::add(fa, fb, &mut fe).to_bits(),
                0x32 | 0x36 => add::sub(fa, fb, &mut fe).to_bits(),
                0x38 => mul::mul(fa, fb, &mut fe).to_bits(),
                0x3c => fma::fma(fb, fa, fd, &mut fe).to_bits(),
                0x3d => fma::fma(neg(fb), fa, neg(fd), &mut fe).to_bits(),
                0x3e => fma::fma(fb, fa, neg(fd), &mut fe).to_bits(),
                0x3f => fma::fma(neg(fb), fa, fd, &mut fe).to_bits(),
                _ => return Err(()),
            };
            out.set_elem_u64(op.vd, i, 8, vt.vlenb, res);
        }
    }

    cpu.vec = out;
    commit_fp_flags(cpu, &fe);
    cpu.csr.vstart = 0;
    mark_vs_dirty(cpu);
    Ok(())
}

fn exec_fp_reduction(
    cpu: &mut RiscvCpu,
    op: VecOpInsn,
    vt: VtypeCfg,
) -> Result<(), ()> {
    if cpu.csr.vstart != 0 {
        return Err(());
    }
    check_fp_width_supported(cpu, vt.sew_bits)?;
    let regs = vt.lmul_regs();
    check_reg_align(op.vs2, regs)?;
    let vl = cpu.csr.vl as usize;
    if vl == 0 {
        cpu.csr.vstart = 0;
        return Ok(());
    }

    let mut fe = make_fp_env(cpu, None)?;
    let sb = vt.sew_bytes;
    let mut acc = cpu.vec.get_elem_u64(op.rs1, 0, sb, vt.vlenb);

    for i in 0..vl {
        if !cpu.vec.is_active(op.vm, i) {
            continue;
        }
        let v = cpu.vec.get_elem_u64(op.vs2, i, sb, vt.vlenb);
        acc = if vt.sew_bits == 32 {
            let fa = Float32::from_bits(acc as u32);
            let fb = Float32::from_bits(v as u32);
            let r = match op.funct6 {
                0x01 | 0x03 => add::add(fa, fb, &mut fe),
                0x05 => minmax::min(fa, fb, &mut fe),
                0x07 => minmax::max(fa, fb, &mut fe),
                _ => return Err(()),
            };
            u64::from(r.to_bits())
        } else {
            let fa = Float64::from_bits(acc);
            let fb = Float64::from_bits(v);
            let r = match op.funct6 {
                0x01 | 0x03 => add::add(fa, fb, &mut fe),
                0x05 => minmax::min(fa, fb, &mut fe),
                0x07 => minmax::max(fa, fb, &mut fe),
                _ => return Err(()),
            };
            r.to_bits()
        };
    }

    cpu.vec
        .set_elem_u64(op.vd, 0, sb, vt.vlenb, zext_elem(acc, sb));
    commit_fp_flags(cpu, &fe);
    cpu.csr.vstart = 0;
    mark_vs_dirty(cpu);
    Ok(())
}

fn exec_fp_wide_reduction(
    cpu: &mut RiscvCpu,
    op: VecOpInsn,
    vt: VtypeCfg,
) -> Result<(), ()> {
    if cpu.csr.vstart != 0 || vt.sew_bits != 32 {
        return Err(());
    }
    check_fp_width_supported(cpu, 32)?;
    check_fp_width_supported(cpu, 64)?;
    let regs = vt.lmul_regs();
    check_reg_align(op.vs2, regs)?;
    let vl = cpu.csr.vl as usize;
    if vl == 0 {
        cpu.csr.vstart = 0;
        return Ok(());
    }

    let mut fe = make_fp_env(cpu, None)?;
    let mut acc =
        Float64::from_bits(cpu.vec.get_elem_u64(op.rs1, 0, 8, vt.vlenb));
    for i in 0..vl {
        if !cpu.vec.is_active(op.vm, i) {
            continue;
        }
        let v32 = cpu.vec.get_elem_u64(op.vs2, i, 4, vt.vlenb) as u32;
        let v64 = convert::convert::<Float32, Float64>(
            Float32::from_bits(v32),
            &mut fe,
        );
        acc = add::add(acc, v64, &mut fe);
    }
    cpu.vec.set_elem_u64(op.vd, 0, 8, vt.vlenb, acc.to_bits());
    commit_fp_flags(cpu, &fe);
    cpu.csr.vstart = 0;
    mark_vs_dirty(cpu);
    Ok(())
}
