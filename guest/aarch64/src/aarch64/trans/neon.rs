//! Safe Rust execution engine for AArch64 Scalar Floating-Point, 128-bit
//! Advanced SIMD (NEON), and LSE atomic ALU operations.

use machina_softfloat::{Float32, Float64, FloatEnv, RoundMode};

use super::super::cpu::{
    Aarch64Cpu, PSTATE_C, PSTATE_N, PSTATE_NZCV_MASK, PSTATE_V, PSTATE_Z,
};
use super::helpers::eval_cond;

/// Compute the new value for an ARMv8.1 LSE atomic RMW instruction.
///
/// `packed`: `[1:0] = size (0..=3)`, `[4:2] = opc`, `[5] = is_swp`.
pub fn aarch64_helper_lse_op(
    _cpu: &mut Aarch64Cpu,
    old: u64,
    operand: u64,
    packed: u64,
) -> u64 {
    let size = (packed & 3) as u32;
    let opc = ((packed >> 2) & 7) as u32;
    let is_swp = ((packed >> 5) & 1) != 0;
    let bits = 8u32 << size;
    let mask = if bits == 64 {
        u64::MAX
    } else {
        (1u64 << bits) - 1
    };
    let a = old & mask;
    let b = operand & mask;
    if is_swp {
        return b;
    }
    let sext = |v: u64| -> i64 {
        let shift = 64 - bits;
        ((v << shift) as i64) >> shift
    };
    let res = match opc {
        0 => a.wrapping_add(b), // LDADD
        1 => a & !b,            // LDCLR
        2 => a ^ b,             // LDEOR
        3 => a | b,             // LDSET
        4 => {
            if sext(a) >= sext(b) {
                a
            } else {
                b
            } // LDSMAX
        }
        5 => {
            if sext(a) <= sext(b) {
                a
            } else {
                b
            } // LDSMIN
        }
        6 => a.max(b), // LDUMAX
        _ => a.min(b), // LDUMIN
    };
    res & mask
}

#[inline]
fn get_v_u128(cpu: &Aarch64Cpu, reg: usize) -> u128 {
    let pair = cpu.vregs[reg & 31];
    u128::from(pair[0]) | (u128::from(pair[1]) << 64)
}

#[inline]
fn set_v_u128(cpu: &mut Aarch64Cpu, reg: usize, val: u128) {
    cpu.vregs[reg & 31] = [val as u64, (val >> 64) as u64];
}

#[inline]
fn get_v_bytes(cpu: &Aarch64Cpu, reg: usize) -> [u8; 16] {
    get_v_u128(cpu, reg).to_le_bytes()
}

#[inline]
fn set_v_bytes(cpu: &mut Aarch64Cpu, reg: usize, bytes: [u8; 16]) {
    set_v_u128(cpu, reg, u128::from_le_bytes(bytes));
}

#[inline]
fn get_x(cpu: &Aarch64Cpu, reg: usize) -> u64 {
    if reg == 31 {
        0
    } else {
        cpu.xregs[reg & 31]
    }
}

#[inline]
fn set_x(cpu: &mut Aarch64Cpu, reg: usize, val: u64, is_64: bool) {
    if reg == 31 {
        return;
    }
    cpu.xregs[reg & 31] = if is_64 { val } else { u64::from(val as u32) };
}

fn set_fp_cmp_flags(cpu: &mut Aarch64Cpu, ord: Option<std::cmp::Ordering>) {
    let nzcv = match ord {
        Some(std::cmp::Ordering::Less) => PSTATE_N,
        Some(std::cmp::Ordering::Equal) => PSTATE_Z | PSTATE_C,
        Some(std::cmp::Ordering::Greater) => PSTATE_C,
        None => PSTATE_C | PSTATE_V,
    };
    cpu.pstate = (cpu.pstate & !PSTATE_NZCV_MASK) | nzcv;
}

/// Expand an ARMv8 8-bit floating-point immediate (`a:b:c:d:e:f:g:h`) to `f64`.
fn expand_fp_imm8(imm8: u32) -> f64 {
    let sign = u64::from((imm8 >> 7) & 1) << 63;
    let b = (imm8 >> 6) & 1;
    let exp_hi = if b != 0 { 0x3FCu64 } else { 0x400u64 };
    let exp = (exp_hi | u64::from((imm8 >> 4) & 3)) << 52;
    let frac = u64::from(imm8 & 0xF) << 48;
    f64::from_bits(sign | exp | frac)
}

/// Expand an ARMv8 8-bit FP immediate directly to `f32`.
fn expand_fp_imm8_f32(imm8: u32) -> f32 {
    let sign = ((imm8 >> 7) & 1) << 31;
    let b = (imm8 >> 6) & 1;
    let exp_hi = if b != 0 { 0x7Cu32 } else { 0x80u32 };
    let exp = (exp_hi | ((imm8 >> 4) & 3)) << 23;
    let frac = (imm8 & 0xF) << 19;
    f32::from_bits(sign | exp | frac)
}

/// Expand an ARMv8 AdvSIMD modified immediate (`MOVI`/`MVNI`/`ORR`/`BIC`).
fn expand_simd_imm(cmode: u32, op: u32, imm8: u64) -> u64 {
    let imm8 = imm8 & 0xFF;
    match (cmode >> 1, op) {
        (0, _) => {
            let v = imm8;
            v | (v << 32)
        }
        (1, _) => {
            let v = imm8 << 8;
            v | (v << 32)
        }
        (2, _) => {
            let v = imm8 << 16;
            v | (v << 32)
        }
        (3, _) => {
            let v = imm8 << 24;
            v | (v << 32)
        }
        (4, _) => {
            let v = imm8;
            v | (v << 16) | (v << 32) | (v << 48)
        }
        (5, _) => {
            let v = imm8 << 8;
            v | (v << 16) | (v << 32) | (v << 48)
        }
        (6, _) => {
            let v = if (cmode & 1) == 0 {
                (imm8 << 8) | 0xFF
            } else {
                (imm8 << 16) | 0xFFFF
            };
            v | (v << 32)
        }
        (7, 0) => {
            if (cmode & 1) == 0 {
                // MOVI 8-bit repeated across 8 bytes.
                imm8 * 0x0101_0101_0101_0101
            } else {
                // FMOV 2S/4S immediate.
                let f = u64::from(expand_fp_imm8_f32(imm8 as u32).to_bits());
                f | (f << 32)
            }
        }
        (7, 1) => {
            if (cmode & 1) == 0 {
                // MOVI 64-bit bytemask (each bit of imm8 -> 0x00 or 0xFF byte).
                let mut out = 0u64;
                for i in 0..8u32 {
                    if ((imm8 >> i) & 1) != 0 {
                        out |= 0xFFu64 << (i * 8);
                    }
                }
                out
            } else {
                // FMOV 2D immediate.
                expand_fp_imm8(imm8 as u32).to_bits()
            }
        }
        _ => 0,
    }
}

/// Returns `true` if `insn` belongs to an implemented Scalar FP or AdvSIMD
/// instruction group handled by [`aarch64_helper_simd_insn`].
#[must_use]
pub fn is_supported_fp_simd(insn: u32) -> bool {
    // 1. Scalar FP data processing (1-src, 2-src, 3-src, compare, cond-select,
    //    cond-compare, immediate, int<->float conversions).
    if (insn & 0x5F00_0000) == 0x1E00_0000
        || (insn & 0x5F00_0000) == 0x1F00_0000
    {
        return true;
    }
    // 2. AdvSIMD copy (DUP/INS/UMOV/SMOV): 0x0E00_0400 mask 0x9FE0_8400
    if (insn & 0x9FE0_8400) == 0x0E00_0400 {
        return true;
    }
    // 3. AdvSIMD modified immediate (MOVI/MVNI/ORR/BIC/FMOV) & shift imm:
    //    0x0F00_0400 mask 0x9F00_0400
    if (insn & 0x9F00_0400) == 0x0F00_0400 {
        return true;
    }
    // 4. AdvSIMD 3-same (bitwise, integer, FP): 0x0E20_0400 mask 0x9F20_0400
    if (insn & 0x9F20_0400) == 0x0E20_0400 {
        return true;
    }
    // 5. AdvSIMD 2-reg misc (NOT/CNT/REV/ABS/NEG/CM#0/FCVT):
    if (insn & 0x9F3E_0C00) == 0x0E20_0800 {
        return true;
    }
    // 6. AdvSIMD across-lanes (ADDV/SMAXV/SMINV/UMAXV/UMINV):
    if (insn & 0x9F3E_0C00) == 0x0E30_0800 {
        return true;
    }
    // 7. AdvSIMD permute (UZP1/TRN1/ZIP1/UZP2/TRN2/ZIP2):
    if (insn & 0xBF20_8C00) == 0x0E00_0800 {
        return true;
    }
    // 8. AdvSIMD EXT:
    if (insn & 0xBFE0_8400) == 0x2E00_0000 {
        return true;
    }
    // 9. AdvSIMD TBL / TBX:
    if (insn & 0xBFE0_8C00) == 0x0E00_0000 {
        return true;
    }
    // 10. AdvSIMD Three-Different (SADDL/UADDL/SSUBL/USUBL/SADDW/UADDW/SSUBW/USUBW):
    if (insn & 0x9F20_0C00) == 0x0E20_0000 {
        return true;
    }
    false
}

/// Safe JIT helper executing Scalar FP and 128-bit AdvSIMD (NEON) instructions.
pub fn aarch64_helper_simd_insn(cpu: &mut Aarch64Cpu, insn_u64: u64) -> u64 {
    let insn = insn_u64 as u32;
    if exec_scalar_fp(cpu, insn) {
        return 1;
    }
    if exec_asimd(cpu, insn) {
        return 1;
    }
    0
}

fn exec_scalar_fp(cpu: &mut Aarch64Cpu, insn: u32) -> bool {
    let rd = (insn & 31) as usize;
    let rn = ((insn >> 5) & 31) as usize;
    let rm = ((insn >> 16) & 31) as usize;
    let ftype = (insn >> 22) & 3;
    let mut fenv = FloatEnv::new(RoundMode::NearEven);

    // 1. Scalar FP 3-source: FMADD / FMSUB / FNMADD / FNMSUB.
    if (insn & 0x5F00_0000) == 0x1F00_0000 {
        let ra = ((insn >> 10) & 31) as usize;
        let o1 = (insn >> 21) & 1;
        let o0 = (insn >> 15) & 1;
        match ftype {
            0 => {
                let mut a = f32::from_bits(cpu.vregs[ra][0] as u32);
                let mut n = f32::from_bits(cpu.vregs[rn][0] as u32);
                let m = f32::from_bits(cpu.vregs[rm][0] as u32);
                if o1 != 0 {
                    a = -a;
                }
                if (o0 ^ o1) != 0 {
                    n = -n;
                }
                let res = n.mul_add(m, a);
                cpu.vregs[rd] = [u64::from(res.to_bits()), 0];
                return true;
            }
            1 => {
                let mut a = f64::from_bits(cpu.vregs[ra][0]);
                let mut n = f64::from_bits(cpu.vregs[rn][0]);
                let m = f64::from_bits(cpu.vregs[rm][0]);
                if o1 != 0 {
                    a = -a;
                }
                if (o0 ^ o1) != 0 {
                    n = -n;
                }
                let res = n.mul_add(m, a);
                cpu.vregs[rd] = [res.to_bits(), 0];
                return true;
            }
            _ => return false,
        }
    }

    if (insn & 0x5F00_0000) != 0x1E00_0000 {
        return false;
    }

    let bit21 = (insn >> 21) & 1;
    // 2. Conversion between FP and integer (GPR <-> Vreg): bit21 == 1,
    //    bits[15:10] == 0.
    if bit21 == 1 && (insn & 0x0000_FC00) == 0 {
        let sf = ((insn >> 31) & 1) != 0;
        let rmode = (insn >> 19) & 3;
        let opcode = (insn >> 16) & 7;
        match (rmode, opcode) {
            // SCVTF (2) / UCVTF (3): GPR -> FP
            (0, 2) => {
                let v = get_x(cpu, rn);
                let signed = if sf {
                    v as i64 as f64
                } else {
                    f64::from(v as i32)
                };
                if ftype == 0 {
                    cpu.vregs[rd] = [u64::from((signed as f32).to_bits()), 0];
                } else {
                    cpu.vregs[rd] = [signed.to_bits(), 0];
                }
                return true;
            }
            (0, 3) => {
                let v = get_x(cpu, rn);
                let uval = if sf { v as f64 } else { f64::from(v as u32) };
                if ftype == 0 {
                    cpu.vregs[rd] = [u64::from((uval as f32).to_bits()), 0];
                } else {
                    cpu.vregs[rd] = [uval.to_bits(), 0];
                }
                return true;
            }
            // FMOV Vd <- Rn (opcode=7) / FMOV Rd <- Vn (opcode=6)
            (0, 6) => {
                let v = if ftype == 0 {
                    u64::from(cpu.vregs[rn][0] as u32)
                } else {
                    cpu.vregs[rn][0]
                };
                set_x(cpu, rd, v, sf);
                return true;
            }
            (0, 7) => {
                let v = get_x(cpu, rn);
                let masked = if ftype == 0 { u64::from(v as u32) } else { v };
                cpu.vregs[rd] = [masked, 0];
                return true;
            }
            // FMOV high half of 128-bit Vreg (rmode=1, ftype=2):
            (1, 6) if ftype == 2 => {
                set_x(cpu, rd, cpu.vregs[rn][1], true);
                return true;
            }
            (1, 7) if ftype == 2 => {
                cpu.vregs[rd][1] = get_x(cpu, rn);
                return true;
            }
            // FCVT{N,P,M,Z,A}{S,U}: FP -> GPR
            (_, 0) | (_, 1) | (0, 4) | (0, 5) => {
                let val = if ftype == 0 {
                    f64::from(f32::from_bits(cpu.vregs[rn][0] as u32))
                } else {
                    f64::from_bits(cpu.vregs[rn][0])
                };
                let rounded = match (rmode, opcode) {
                    (3, 0 | 1) => val.trunc(),           // FCVTZ*
                    (0, 0 | 1) => val.round_ties_even(), // FCVTN*
                    (0, 4 | 5) => val.round(),           // FCVTA*
                    (1, 0 | 1) => val.ceil(),            // FCVTP*
                    (2, 0 | 1) => val.floor(),           // FCVTM*
                    _ => val.trunc(),
                };
                let unsigned = (opcode & 1) != 0;
                let out = if unsigned {
                    if rounded.is_nan() || rounded <= 0.0 {
                        0u64
                    } else if sf {
                        if rounded >= (u64::MAX as f64) {
                            u64::MAX
                        } else {
                            rounded as u64
                        }
                    } else if rounded >= f64::from(u32::MAX) {
                        u64::from(u32::MAX)
                    } else {
                        u64::from(rounded as u32)
                    }
                } else if rounded.is_nan() {
                    0u64
                } else if sf {
                    (rounded as i64) as u64
                } else {
                    u64::from((rounded as i32) as u32)
                };
                set_x(cpu, rd, out, sf);
                return true;
            }
            _ => {}
        }
    }

    // 3. Scalar FP 2-source (`bits[11:10] == 10`, bit21 == 1):
    if bit21 == 1 && ((insn >> 10) & 3) == 2 {
        let opc = (insn >> 12) & 0xF;
        match ftype {
            0 => {
                let fa = Float32::from_bits(cpu.vregs[rn][0] as u32);
                let fb = Float32::from_bits(cpu.vregs[rm][0] as u32);
                let sa = f32::from_bits(cpu.vregs[rn][0] as u32);
                let sb = f32::from_bits(cpu.vregs[rm][0] as u32);
                let res = match opc {
                    0 => fa.mul(fb, &mut fenv).to_bits(),
                    1 => fa.div(fb, &mut fenv).to_bits(),
                    2 => fa.add(fb, &mut fenv).to_bits(),
                    3 => fa.sub(fb, &mut fenv).to_bits(),
                    4 => sa.max(sb).to_bits(),
                    5 => sa.min(sb).to_bits(),
                    6 => sa.max(sb).to_bits(),
                    7 => sa.min(sb).to_bits(),
                    8 => (-f32::from_bits(fa.mul(fb, &mut fenv).to_bits()))
                        .to_bits(),
                    _ => return false,
                };
                cpu.vregs[rd] = [u64::from(res), 0];
                return true;
            }
            1 => {
                let fa = Float64::from_bits(cpu.vregs[rn][0]);
                let fb = Float64::from_bits(cpu.vregs[rm][0]);
                let sa = f64::from_bits(cpu.vregs[rn][0]);
                let sb = f64::from_bits(cpu.vregs[rm][0]);
                let res = match opc {
                    0 => fa.mul(fb, &mut fenv).to_bits(),
                    1 => fa.div(fb, &mut fenv).to_bits(),
                    2 => fa.add(fb, &mut fenv).to_bits(),
                    3 => fa.sub(fb, &mut fenv).to_bits(),
                    4 => sa.max(sb).to_bits(),
                    5 => sa.min(sb).to_bits(),
                    6 => sa.max(sb).to_bits(),
                    7 => sa.min(sb).to_bits(),
                    8 => (-f64::from_bits(fa.mul(fb, &mut fenv).to_bits()))
                        .to_bits(),
                    _ => return false,
                };
                cpu.vregs[rd] = [res, 0];
                return true;
            }
            _ => return false,
        }
    }

    // 4. Scalar FP conditional select (`FCSEL`): `bits[11:10] == 11`, bit21 == 1.
    if bit21 == 1 && ((insn >> 10) & 3) == 3 {
        let cond = (insn >> 12) & 0xF;
        let src = if eval_cond(cpu.pstate, cond) { rn } else { rm };
        let val = if ftype == 0 {
            u64::from(cpu.vregs[src][0] as u32)
        } else {
            cpu.vregs[src][0]
        };
        cpu.vregs[rd] = [val, 0];
        return true;
    }

    // 5. Scalar FP conditional compare (`FCCMP`/`FCCMPE`): `bits[11:10] == 01`.
    if bit21 == 1 && ((insn >> 10) & 3) == 1 {
        let cond = (insn >> 12) & 0xF;
        let nzcv = u64::from(insn & 0xF);
        if eval_cond(cpu.pstate, cond) {
            let ord = if ftype == 0 {
                f32::from_bits(cpu.vregs[rn][0] as u32)
                    .partial_cmp(&f32::from_bits(cpu.vregs[rm][0] as u32))
            } else {
                f64::from_bits(cpu.vregs[rn][0])
                    .partial_cmp(&f64::from_bits(cpu.vregs[rm][0]))
            };
            set_fp_cmp_flags(cpu, ord);
        } else {
            cpu.pstate = (cpu.pstate & !PSTATE_NZCV_MASK) | (nzcv << 28);
        }
        return true;
    }

    // 6. Scalar FP compare (`FCMP`/`FCMPE`): `bits[13:10] == 1000`, bit21 == 1.
    if bit21 == 1 && ((insn >> 10) & 0xF) == 0b1000 {
        let cmp_zero = ((insn >> 3) & 1) != 0;
        let ord = if ftype == 0 {
            let a = f32::from_bits(cpu.vregs[rn][0] as u32);
            let b = if cmp_zero {
                0.0f32
            } else {
                f32::from_bits(cpu.vregs[rm][0] as u32)
            };
            a.partial_cmp(&b)
        } else {
            let a = f64::from_bits(cpu.vregs[rn][0]);
            let b = if cmp_zero {
                0.0f64
            } else {
                f64::from_bits(cpu.vregs[rm][0])
            };
            a.partial_cmp(&b)
        };
        set_fp_cmp_flags(cpu, ord);
        return true;
    }

    // 7. Scalar FP immediate (`FMOV Sd/Dd, #imm`): `bits[12:10] == 100`, bit21 == 1.
    if bit21 == 1 && ((insn >> 10) & 7) == 4 && (insn & 0x0000_03E0) == 0 {
        let imm8 = (insn >> 13) & 0xFF;
        let val = if ftype == 0 {
            u64::from(expand_fp_imm8_f32(imm8).to_bits())
        } else {
            expand_fp_imm8(imm8).to_bits()
        };
        cpu.vregs[rd] = [val, 0];
        return true;
    }

    // 8. Scalar FP 1-source (`FMOV`/`FABS`/`FNEG`/`FSQRT`/`FCVT`/`FRINT*`):
    //    `bits[14:10] == 10000`, bit21 == 1.
    if bit21 == 1 && ((insn >> 10) & 0x1F) == 0x10 {
        let opc = (insn >> 15) & 0x3F;
        match opc {
            // FMOV reg
            0 => {
                let v = if ftype == 0 {
                    u64::from(cpu.vregs[rn][0] as u32)
                } else {
                    cpu.vregs[rn][0]
                };
                cpu.vregs[rd] = [v, 0];
                return true;
            }
            // FABS
            1 => {
                let v = if ftype == 0 {
                    u64::from((cpu.vregs[rn][0] as u32) & 0x7FFF_FFFF)
                } else {
                    cpu.vregs[rn][0] & 0x7FFF_FFFF_FFFF_FFFF
                };
                cpu.vregs[rd] = [v, 0];
                return true;
            }
            // FNEG
            2 => {
                let v = if ftype == 0 {
                    u64::from((cpu.vregs[rn][0] as u32) ^ 0x8000_0000)
                } else {
                    cpu.vregs[rn][0] ^ 0x8000_0000_0000_0000
                };
                cpu.vregs[rd] = [v, 0];
                return true;
            }
            // FSQRT
            3 => {
                let v = if ftype == 0 {
                    u64::from(
                        Float32::from_bits(cpu.vregs[rn][0] as u32)
                            .sqrt(&mut fenv)
                            .to_bits(),
                    )
                } else {
                    Float64::from_bits(cpu.vregs[rn][0])
                        .sqrt(&mut fenv)
                        .to_bits()
                };
                cpu.vregs[rd] = [v, 0];
                return true;
            }
            // FCVT to single (4) / to double (5)
            4 => {
                let s = f64::from_bits(cpu.vregs[rn][0]) as f32;
                cpu.vregs[rd] = [u64::from(s.to_bits()), 0];
                return true;
            }
            5 => {
                let d = f64::from(f32::from_bits(cpu.vregs[rn][0] as u32));
                cpu.vregs[rd] = [d.to_bits(), 0];
                return true;
            }
            // FRINT{N,P,M,Z,A,X,I} (8..=15)
            8..=15 => {
                let round_f64 = |v: f64| match opc {
                    8 | 14 | 15 => v.round_ties_even(),
                    9 => v.ceil(),
                    10 => v.floor(),
                    11 => v.trunc(),
                    12 => v.round(),
                    _ => v.round_ties_even(),
                };
                if ftype == 0 {
                    let v = f64::from(f32::from_bits(cpu.vregs[rn][0] as u32));
                    cpu.vregs[rd] =
                        [u64::from((round_f64(v) as f32).to_bits()), 0];
                } else {
                    let v = f64::from_bits(cpu.vregs[rn][0]);
                    cpu.vregs[rd] = [round_f64(v).to_bits(), 0];
                }
                return true;
            }
            _ => {}
        }
    }

    false
}

fn exec_asimd(cpu: &mut Aarch64Cpu, insn: u32) -> bool {
    let q = ((insn >> 30) & 1) != 0;
    let u_bit = ((insn >> 29) & 1) != 0;
    let rd = (insn & 31) as usize;
    let rn = ((insn >> 5) & 31) as usize;
    let rm = ((insn >> 16) & 31) as usize;
    let total_bytes = if q { 16usize } else { 8usize };

    // 1. AdvSIMD Copy: DUP (elem/gen), UMOV, SMOV, INS (gen/elem).
    if (insn & 0x9FE0_8400) == 0x0E00_0400 {
        let imm5 = (insn >> 16) & 0x1F;
        if imm5 == 0 {
            return false;
        }
        let tz = imm5.trailing_zeros();
        if tz > 3 {
            return false;
        }
        let elem_bytes = 1usize << tz;
        let idx = (imm5 >> (tz + 1)) as usize;
        let op = (insn >> 29) & 1;
        let imm4 = (insn >> 11) & 0xF;
        let bit10 = (insn >> 10) & 1;
        if bit10 != 1 {
            return false;
        }

        if op == 1 {
            // INS (element): Vd[idx] = Vn[src_idx]
            let src_idx = (imm4 >> tz) as usize;
            let mut dst = get_v_bytes(cpu, rd);
            let src = get_v_bytes(cpu, rn);
            let d_off = idx * elem_bytes;
            let s_off = src_idx * elem_bytes;
            if d_off + elem_bytes <= 16 && s_off + elem_bytes <= 16 {
                dst[d_off..d_off + elem_bytes]
                    .copy_from_slice(&src[s_off..s_off + elem_bytes]);
                set_v_bytes(cpu, rd, dst);
                return true;
            }
            return false;
        }

        match imm4 {
            // DUP (element): broadcast Vn[idx] across Vd
            0 => {
                let src = get_v_bytes(cpu, rn);
                let s_off = idx * elem_bytes;
                if s_off + elem_bytes > 16 {
                    return false;
                }
                let mut dst = [0u8; 16];
                for off in (0..total_bytes).step_by(elem_bytes) {
                    dst[off..off + elem_bytes]
                        .copy_from_slice(&src[s_off..s_off + elem_bytes]);
                }
                set_v_bytes(cpu, rd, dst);
                return true;
            }
            // DUP (general): broadcast Xn/Wn across Vd
            1 => {
                let val = get_x(cpu, rn).to_le_bytes();
                let mut dst = [0u8; 16];
                for off in (0..total_bytes).step_by(elem_bytes) {
                    dst[off..off + elem_bytes]
                        .copy_from_slice(&val[..elem_bytes]);
                }
                set_v_bytes(cpu, rd, dst);
                return true;
            }
            // INS (general): Vd[idx] = Xn/Wn
            3 => {
                let val = get_x(cpu, rn).to_le_bytes();
                let mut dst = get_v_bytes(cpu, rd);
                let d_off = idx * elem_bytes;
                if d_off + elem_bytes <= 16 {
                    dst[d_off..d_off + elem_bytes]
                        .copy_from_slice(&val[..elem_bytes]);
                    set_v_bytes(cpu, rd, dst);
                    return true;
                }
                return false;
            }
            // SMOV (5) / UMOV (7): Rd = Vn[idx]
            5 | 7 => {
                let src = get_v_bytes(cpu, rn);
                let s_off = idx * elem_bytes;
                if s_off + elem_bytes > 16 {
                    return false;
                }
                let mut raw = [0u8; 8];
                raw[..elem_bytes]
                    .copy_from_slice(&src[s_off..s_off + elem_bytes]);
                let mut uval = u64::from_le_bytes(raw);
                if imm4 == 5 {
                    let bits = elem_bytes * 8;
                    let shift = 64 - bits;
                    uval = (((uval << shift) as i64) >> shift) as u64;
                }
                set_x(cpu, rd, uval, q);
                return true;
            }
            _ => return false,
        }
    }

    // 2. AdvSIMD Modified Immediate (MOVI/MVNI/ORR/BIC/FMOV) & Shift Immediate:
    if (insn & 0x9F00_0400) == 0x0F00_0400 {
        let immh = (insn >> 19) & 0xF;
        let immb = (insn >> 16) & 0x7;
        let cmode = (insn >> 12) & 0xF;
        let op = (insn >> 29) & 1;

        if immh == 0 {
            // Modified Immediate (`immh == 0`, `bits[18:16]` = a:b:c, `[9:5]` = d:e:f:g:h)
            let abc = u64::from((insn >> 16) & 7);
            let defgh = u64::from((insn >> 5) & 0x1F);
            let imm8 = (abc << 5) | defgh;
            let val64 = expand_simd_imm(cmode, op, imm8);
            let is_bic_orr = (cmode & 1) != 0 && cmode < 12;
            let cur = cpu.vregs[rd];
            let apply = |old: u64| -> u64 {
                if is_bic_orr {
                    if op == 0 {
                        old | val64
                    } else {
                        old & !val64
                    }
                } else if op == 1 && cmode < 14 {
                    !val64 // MVNI
                } else {
                    val64 // MOVI / FMOV
                }
            };
            cpu.vregs[rd] = if q {
                [apply(cur[0]), apply(cur[1])]
            } else {
                [apply(cur[0]), 0]
            };
            return true;
        }

        // Shift by immediate (`immh != 0`): SHL / USHR / SSHR / SRI / SLI / SHRN / SHLL.
        let esize_log = 3 - immh.leading_zeros().saturating_sub(28);
        let esize = 1usize << esize_log; // 1, 2, 4, or 8 bytes
        let ebits = (esize * 8) as u32;
        let immhb = (immh << 3) | immb;
        let opcode = (insn >> 11) & 0x1F;
        let src = get_v_bytes(cpu, rn);

        // SHRN / SHRN2 (`U=0, opcode=0b10000`, narrowing right shift by 2*esize - immhb).
        if !u_bit && opcode == 0x10 && esize <= 4 {
            let src_esize = esize * 2;
            let sh = (ebits * 2).saturating_sub(immhb).min(ebits);
            let mut dst = if q { get_v_bytes(cpu, rd) } else { [0u8; 16] };
            let dst_base = if q { 8 } else { 0 };
            let count = 8 / esize;
            for i in 0..count {
                let mut raw = [0u8; 8];
                raw[..src_esize]
                    .copy_from_slice(&src[i * src_esize..(i + 1) * src_esize]);
                let v = if sh >= 64 {
                    0
                } else {
                    u64::from_le_bytes(raw) >> sh
                };
                dst[dst_base + i * esize..dst_base + (i + 1) * esize]
                    .copy_from_slice(&v.to_le_bytes()[..esize]);
            }
            set_v_bytes(cpu, rd, dst);
            return true;
        }

        // SSHLL/SSHLL2 (U=0, op=0x14) and USHLL/USHLL2 (U=1, op=0x14)
        // (includes aliases SXTL/SXTL2/UXTL/UXTL2 when shift == 0).
        if opcode == 0x14 && esize <= 4 {
            let dst_esize = esize * 2;
            let sh = immhb.saturating_sub(ebits);
            let src_base = if q { 8 } else { 0 };
            let count = 8 / esize;
            let mut dst = [0u8; 16];
            for i in 0..count {
                let mut raw = [0u8; 8];
                raw[..esize].copy_from_slice(
                    &src[src_base + i * esize..src_base + (i + 1) * esize],
                );
                let v = u64::from_le_bytes(raw);
                let wide = if u_bit {
                    v
                } else {
                    let sshift = 64 - ebits;
                    (((v << sshift) as i64) >> sshift) as u64
                };
                let out = if sh >= 64 { 0 } else { wide << sh };
                dst[i * dst_esize..(i + 1) * dst_esize]
                    .copy_from_slice(&out.to_le_bytes()[..dst_esize]);
            }
            set_v_bytes(cpu, rd, dst);
            return true;
        }

        let mut dst = if opcode == 8 || opcode == 10 {
            get_v_bytes(cpu, rd)
        } else {
            [0u8; 16]
        };

        for off in (0..total_bytes).step_by(esize) {
            let mut raw = [0u8; 8];
            raw[..esize].copy_from_slice(&src[off..off + esize]);
            let v = u64::from_le_bytes(raw);
            let out = match opcode {
                // USHR (U=1) / SSHR (U=0): opcode == 0
                0 => {
                    let sh = (ebits * 2).saturating_sub(immhb).min(ebits);
                    if u_bit {
                        if sh >= 64 {
                            0
                        } else {
                            v >> sh
                        }
                    } else {
                        let sshift = 64 - ebits;
                        let sv = ((v << sshift) as i64) >> sshift;
                        if sh >= 64 {
                            (sv >> 63) as u64
                        } else {
                            (sv >> sh) as u64
                        }
                    }
                }
                // SHL (U=0): opcode == 10 (0b01010)
                10 if !u_bit => {
                    let sh = immhb.saturating_sub(ebits);
                    if sh >= 64 {
                        0
                    } else {
                        v << sh
                    }
                }
                // SRI (U=1, opcode=8) / SLI (U=1, opcode=10)
                8 if u_bit => {
                    let sh = (ebits * 2).saturating_sub(immhb).min(ebits);
                    let mut old_raw = [0u8; 8];
                    old_raw[..esize].copy_from_slice(&dst[off..off + esize]);
                    let old = u64::from_le_bytes(old_raw);
                    let keep_mask = if sh >= ebits {
                        0
                    } else {
                        !0u64 << (ebits - sh)
                    };
                    let shifted = if sh >= ebits { 0 } else { v >> sh };
                    (old & keep_mask) | shifted
                }
                10 if u_bit => {
                    let sh = immhb.saturating_sub(ebits);
                    let mut old_raw = [0u8; 8];
                    old_raw[..esize].copy_from_slice(&dst[off..off + esize]);
                    let old = u64::from_le_bytes(old_raw);
                    let keep_mask = if sh >= ebits {
                        u64::MAX
                    } else {
                        (1u64 << sh) - 1
                    };
                    let shifted = if sh >= ebits { 0 } else { v << sh };
                    (old & keep_mask) | shifted
                }
                _ => return false,
            };
            dst[off..off + esize].copy_from_slice(&out.to_le_bytes()[..esize]);
        }
        set_v_bytes(cpu, rd, dst);
        return true;
    }

    // 3. AdvSIMD EXT (`0x2E00_0000`): extract 8/16 bytes from `Vm:Vn >> imm4*8`.
    if (insn & 0xBFE0_8400) == 0x2E00_0000 {
        let imm4 = ((insn >> 11) & 0xF) as usize;
        let vn = get_v_bytes(cpu, rn);
        let vm = get_v_bytes(cpu, rm);
        let mut concat = [0u8; 32];
        concat[..total_bytes].copy_from_slice(&vn[..total_bytes]);
        concat[total_bytes..total_bytes * 2]
            .copy_from_slice(&vm[..total_bytes]);
        let mut dst = [0u8; 16];
        dst[..total_bytes].copy_from_slice(&concat[imm4..imm4 + total_bytes]);
        set_v_bytes(cpu, rd, dst);
        return true;
    }

    // 4. AdvSIMD TBL / TBX: byte table lookup across 1..=4 consecutive Vregs.
    if (insn & 0xBFE0_8C00) == 0x0E00_0000 {
        let len = (((insn >> 13) & 3) + 1) as usize;
        let is_tbx = ((insn >> 12) & 1) != 0;
        let mut table = [0u8; 64];
        for i in 0..len {
            let b = get_v_bytes(cpu, (rn + i) & 31);
            table[i * 16..(i + 1) * 16].copy_from_slice(&b);
        }
        let table_len = len * 16;
        let idx_bytes = get_v_bytes(cpu, rm);
        let mut dst = if is_tbx {
            get_v_bytes(cpu, rd)
        } else {
            [0u8; 16]
        };
        for i in 0..total_bytes {
            let idx = idx_bytes[i] as usize;
            if idx < table_len {
                dst[i] = table[idx];
            }
        }
        if !q {
            dst[8..16].fill(0);
        }
        set_v_bytes(cpu, rd, dst);
        return true;
    }

    // 5. AdvSIMD Permute: UZP1 (1), TRN1 (2), ZIP1 (3), UZP2 (5), TRN2 (6), ZIP2 (7).
    if (insn & 0xBF20_8C00) == 0x0E00_0800 {
        let size = (insn >> 22) & 3;
        let op = (insn >> 12) & 7;
        let esize = 1usize << size;
        let count = total_bytes / esize;
        let vn = get_v_bytes(cpu, rn);
        let vm = get_v_bytes(cpu, rm);
        let mut dst = [0u8; 16];
        fn get_elem(arr: &[u8; 16], idx: usize, esize: usize) -> &[u8] {
            &arr[idx * esize..(idx + 1) * esize]
        }
        match op {
            // UZP1 / UZP2
            1 | 5 => {
                let part = if op == 5 { 1 } else { 0 };
                let half = count / 2;
                for i in 0..half {
                    let s = i * 2 + part;
                    dst[i * esize..(i + 1) * esize]
                        .copy_from_slice(get_elem(&vn, s, esize));
                    dst[(half + i) * esize..(half + i + 1) * esize]
                        .copy_from_slice(get_elem(&vm, s, esize));
                }
            }
            // TRN1 / TRN2
            2 | 6 => {
                let part = if op == 6 { 1 } else { 0 };
                for i in (0..count).step_by(2) {
                    dst[i * esize..(i + 1) * esize].copy_from_slice(get_elem(
                        &vn,
                        i + part,
                        esize,
                    ));
                    dst[(i + 1) * esize..(i + 2) * esize]
                        .copy_from_slice(get_elem(&vm, i + part, esize));
                }
            }
            // ZIP1 / ZIP2
            3 | 7 => {
                let base = if op == 7 { count / 2 } else { 0 };
                for i in 0..(count / 2) {
                    dst[(2 * i) * esize..(2 * i + 1) * esize]
                        .copy_from_slice(get_elem(&vn, base + i, esize));
                    dst[(2 * i + 1) * esize..(2 * i + 2) * esize]
                        .copy_from_slice(get_elem(&vm, base + i, esize));
                }
            }
            _ => return false,
        }
        set_v_bytes(cpu, rd, dst);
        return true;
    }

    // 6. AdvSIMD Across-lanes: SMAXV(10), SMINV(26), UMAXV(10,U=1), UMINV(26,U=1), ADDV(27).
    if (insn & 0x9F3E_0C00) == 0x0E30_0800 {
        let size = (insn >> 22) & 3;
        let opcode = (insn >> 12) & 0x1F;
        let esize = 1usize << size;
        let count = total_bytes / esize;
        let vn = get_v_bytes(cpu, rn);
        let read_u = |i: usize| -> u64 {
            let mut r = [0u8; 8];
            r[..esize].copy_from_slice(&vn[i * esize..(i + 1) * esize]);
            u64::from_le_bytes(r)
        };
        let sext = |v: u64| -> i64 {
            let sh = 64 - esize * 8;
            ((v << sh) as i64) >> sh
        };
        let res = match (u_bit, opcode) {
            (_, 0x1B) => {
                (0..count).fold(0u64, |acc, i| acc.wrapping_add(read_u(i)))
            }
            (false, 0x0A) => (1..count)
                .fold(sext(read_u(0)), |acc, i| acc.max(sext(read_u(i))))
                as u64,
            (false, 0x1A) => (1..count)
                .fold(sext(read_u(0)), |acc, i| acc.min(sext(read_u(i))))
                as u64,
            (true, 0x0A) => {
                (1..count).fold(read_u(0), |acc, i| acc.max(read_u(i)))
            }
            (true, 0x1A) => {
                (1..count).fold(read_u(0), |acc, i| acc.min(read_u(i)))
            }
            _ => return false,
        };
        let mask = if esize == 8 {
            u64::MAX
        } else {
            (1u64 << (esize * 8)) - 1
        };
        cpu.vregs[rd] = [res & mask, 0];
        return true;
    }

    // 7. AdvSIMD 2-reg Misc (REV64/REV32/REV16/CNT/NOT/ABS/NEG/CM* #0/FABS/FNEG/FSQRT).
    if (insn & 0x9F3E_0C00) == 0x0E20_0800 {
        let size = (insn >> 22) & 3;
        let opcode = (insn >> 12) & 0x1F;
        let esize = 1usize << size;
        let vn = get_v_bytes(cpu, rn);
        let mut dst = [0u8; 16];
        match (u_bit, opcode) {
            // CLS (U=0, opcode=4) / CLZ (U=1, opcode=4) for B/H/S lanes.
            (_, 0x04) if size <= 2 => {
                let ebits = (esize * 8) as u32;
                for off in (0..total_bytes).step_by(esize) {
                    let mut raw = [0u8; 8];
                    raw[..esize].copy_from_slice(&vn[off..off + esize]);
                    let v = u64::from_le_bytes(raw);
                    let cnt = if u_bit {
                        if v == 0 {
                            ebits
                        } else {
                            v.leading_zeros() - (64 - ebits)
                        }
                    } else {
                        let mask = (1u64 << ebits) - 1;
                        let sign = (v >> (ebits - 1)) & 1;
                        let adj = if sign != 0 { (!v) & mask } else { v };
                        let lz = if adj == 0 {
                            ebits
                        } else {
                            adj.leading_zeros() - (64 - ebits)
                        };
                        lz.saturating_sub(1)
                    };
                    dst[off..off + esize].copy_from_slice(
                        &u64::from(cnt).to_le_bytes()[..esize],
                    );
                }
            }
            // NOT / MVN (U=1, opcode=5, size=0)
            (true, 0x05) if size == 0 => {
                for i in 0..total_bytes {
                    dst[i] = !vn[i];
                }
            }
            // CNT (U=0, opcode=5, size=0)
            (false, 0x05) if size == 0 => {
                for i in 0..total_bytes {
                    dst[i] = vn[i].count_ones() as u8;
                }
            }
            // REV64 (U=0, op=0), REV32 (U=1, op=0), REV16 (U=0, op=1)
            (false, 0x00) | (true, 0x00) | (false, 0x01) => {
                let container = match (u_bit, opcode) {
                    (false, 0x00) => 8usize,
                    (true, 0x00) => 4usize,
                    _ => 2usize,
                };
                for c in (0..total_bytes).step_by(container) {
                    let elems = container / esize;
                    for e in 0..elems {
                        let s = c + (elems - 1 - e) * esize;
                        let d = c + e * esize;
                        dst[d..d + esize].copy_from_slice(&vn[s..s + esize]);
                    }
                }
            }
            // ABS (U=0, op=0x0B) / NEG (U=1, op=0x0B) / CM* #0 (op=0x08..=0x0A)
            (_, 0x08..=0x0B) => {
                let sh = 64 - esize * 8;
                for off in (0..total_bytes).step_by(esize) {
                    let mut raw = [0u8; 8];
                    raw[..esize].copy_from_slice(&vn[off..off + esize]);
                    let sv = ((u64::from_le_bytes(raw) << sh) as i64) >> sh;
                    let res: u64 = match (u_bit, opcode) {
                        (false, 0x08) => {
                            if sv > 0 {
                                u64::MAX
                            } else {
                                0
                            }
                        } // CMGT #0
                        (true, 0x08) => {
                            if sv >= 0 {
                                u64::MAX
                            } else {
                                0
                            }
                        } // CMGE #0
                        (false, 0x09) => {
                            if sv == 0 {
                                u64::MAX
                            } else {
                                0
                            }
                        } // CMEQ #0
                        (true, 0x09) => {
                            if sv <= 0 {
                                u64::MAX
                            } else {
                                0
                            }
                        } // CMLE #0
                        (false, 0x0A) => {
                            if sv < 0 {
                                u64::MAX
                            } else {
                                0
                            }
                        } // CMLT #0
                        (false, 0x0B) => sv.wrapping_abs() as u64, // ABS
                        (true, 0x0B) => sv.wrapping_neg() as u64,  // NEG
                        _ => return false,
                    };
                    dst[off..off + esize]
                        .copy_from_slice(&res.to_le_bytes()[..esize]);
                }
            }
            // FABS (U=0, op=0x0F), FNEG (U=1, op=0x0F), FSQRT (U=1, op=0x1F)
            (false, 0x0F) | (true, 0x0F) | (true, 0x1F) => {
                let is_f64 = (size & 1) != 0;
                let stride = if is_f64 { 8 } else { 4 };
                for off in (0..total_bytes).step_by(stride) {
                    if is_f64 {
                        let v = f64::from_bits(u64::from_le_bytes(
                            vn[off..off + 8].try_into().unwrap(),
                        ));
                        let r = match (u_bit, opcode) {
                            (false, 0x0F) => v.abs(),
                            (true, 0x0F) => -v,
                            _ => v.sqrt(),
                        };
                        dst[off..off + 8].copy_from_slice(&r.to_le_bytes());
                    } else {
                        let v = f32::from_bits(u32::from_le_bytes(
                            vn[off..off + 4].try_into().unwrap(),
                        ));
                        let r = match (u_bit, opcode) {
                            (false, 0x0F) => v.abs(),
                            (true, 0x0F) => -v,
                            _ => v.sqrt(),
                        };
                        dst[off..off + 4].copy_from_slice(&r.to_le_bytes());
                    }
                }
            }
            // XTN / XTN2 (U=0, op=0x12): narrow 2*esize -> esize into low/high 64 bits.
            (false, 0x12) if size <= 2 => {
                let src_esize = esize * 2;
                let mut out_arr =
                    if q { get_v_bytes(cpu, rd) } else { [0u8; 16] };
                let base = if q { 8 } else { 0 };
                let count = 8 / esize;
                for i in 0..count {
                    out_arr[base + i * esize..base + (i + 1) * esize]
                        .copy_from_slice(
                            &vn[i * src_esize..i * src_esize + esize],
                        );
                }
                set_v_bytes(cpu, rd, out_arr);
                return true;
            }
            // SCVTF (U=0, op=0x1D) / UCVTF (U=1, op=0x1D): vector int -> float.
            (_, 0x1D) => {
                let is_f64 = (size & 1) != 0;
                let stride = if is_f64 { 8 } else { 4 };
                for off in (0..total_bytes).step_by(stride) {
                    if is_f64 {
                        let bits = u64::from_le_bytes(
                            vn[off..off + 8].try_into().unwrap(),
                        );
                        let f = if u_bit {
                            bits as f64
                        } else {
                            (bits as i64) as f64
                        };
                        dst[off..off + 8].copy_from_slice(&f.to_le_bytes());
                    } else {
                        let bits = u32::from_le_bytes(
                            vn[off..off + 4].try_into().unwrap(),
                        );
                        let f = if u_bit {
                            bits as f32
                        } else {
                            (bits as i32) as f32
                        };
                        dst[off..off + 4].copy_from_slice(&f.to_le_bytes());
                    }
                }
            }
            // FCVTZS (U=0, op=0x1B) / FCVTZU (U=1, op=0x1B): vector float -> int (trunc).
            (_, 0x1B) => {
                let is_f64 = (size & 1) != 0;
                let stride = if is_f64 { 8 } else { 4 };
                for off in (0..total_bytes).step_by(stride) {
                    if is_f64 {
                        let v = f64::from_bits(u64::from_le_bytes(
                            vn[off..off + 8].try_into().unwrap(),
                        ))
                        .trunc();
                        let res: u64 = if v.is_nan() {
                            0
                        } else if u_bit {
                            if v <= 0.0 {
                                0
                            } else if v >= u64::MAX as f64 {
                                u64::MAX
                            } else {
                                v as u64
                            }
                        } else {
                            (v as i64) as u64
                        };
                        dst[off..off + 8].copy_from_slice(&res.to_le_bytes());
                    } else {
                        let v = f32::from_bits(u32::from_le_bytes(
                            vn[off..off + 4].try_into().unwrap(),
                        ))
                        .trunc();
                        let res: u32 = if v.is_nan() {
                            0
                        } else if u_bit {
                            if v <= 0.0 {
                                0
                            } else if v >= u32::MAX as f32 {
                                u32::MAX
                            } else {
                                v as u32
                            }
                        } else {
                            (v as i32) as u32
                        };
                        dst[off..off + 4].copy_from_slice(&res.to_le_bytes());
                    }
                }
            }
            _ => return false,
        }
        set_v_bytes(cpu, rd, dst);
        return true;
    }

    // 8. AdvSIMD Three-Same (Bitwise, Integer, Compare, Multiply, Vector FP).
    if (insn & 0x9F20_0400) == 0x0E20_0400 {
        let size = (insn >> 22) & 3;
        let opcode = (insn >> 11) & 0x1F;
        let vn_u = get_v_u128(cpu, rn);
        let vm_u = get_v_u128(cpu, rm);
        let vd_u = get_v_u128(cpu, rd);
        let mask128 = if q { u128::MAX } else { u128::from(u64::MAX) };

        // Bitwise 3-same (`opcode == 0b00011`): AND/BIC/ORR/ORN/EOR/BSL/BIT/BIF.
        if opcode == 0x03 {
            let res = match (u_bit, size) {
                (false, 0) => vn_u & vm_u,                   // AND
                (false, 1) => vn_u & !vm_u,                  // BIC
                (false, 2) => vn_u | vm_u,                   // ORR / MOV
                (false, 3) => vn_u | !vm_u,                  // ORN
                (true, 0) => vn_u ^ vm_u,                    // EOR
                (true, 1) => (vn_u & vd_u) | (vm_u & !vd_u), // BSL
                (true, 2) => (vn_u & vm_u) | (vd_u & !vm_u), // BIT
                _ => (vn_u & !vm_u) | (vd_u & vm_u),         // BIF
            };
            set_v_u128(cpu, rd, res & mask128);
            return true;
        }

        // Vector FP 3-same: FADD/FSUB/FMUL/FDIV/FMLA/FMLS/FMAX/FMIN/FADDP.
        if matches!(opcode, 0x19 | 0x1A | 0x1B | 0x1E | 0x1F) {
            let is_f64 = (size & 1) != 0;
            let sz_hi = (size >> 1) & 1;
            let stride = if is_f64 { 8 } else { 4 };
            let vn = get_v_bytes(cpu, rn);
            let vm = get_v_bytes(cpu, rm);
            let vd = get_v_bytes(cpu, rd);
            let mut dst = [0u8; 16];
            // FADDP (U=1, sz_hi=0, opcode=0x1A): pairwise FP add across Vn||Vm.
            if u_bit && sz_hi == 0 && opcode == 0x1A {
                let lanes = total_bytes / stride;
                let half = lanes / 2;
                for i in 0..lanes {
                    let (src, idx) = if i < half {
                        (&vn, i * 2)
                    } else {
                        (&vm, (i - half) * 2)
                    };
                    let o0 = idx * stride;
                    let o1 = (idx + 1) * stride;
                    if is_f64 {
                        let a = f64::from_bits(u64::from_le_bytes(
                            src[o0..o0 + 8].try_into().unwrap(),
                        ));
                        let b = f64::from_bits(u64::from_le_bytes(
                            src[o1..o1 + 8].try_into().unwrap(),
                        ));
                        dst[i * 8..(i + 1) * 8]
                            .copy_from_slice(&(a + b).to_le_bytes());
                    } else {
                        let a = f32::from_bits(u32::from_le_bytes(
                            src[o0..o0 + 4].try_into().unwrap(),
                        ));
                        let b = f32::from_bits(u32::from_le_bytes(
                            src[o1..o1 + 4].try_into().unwrap(),
                        ));
                        dst[i * 4..(i + 1) * 4]
                            .copy_from_slice(&(a + b).to_le_bytes());
                    }
                }
                set_v_bytes(cpu, rd, dst);
                return true;
            }
            for off in (0..total_bytes).step_by(stride) {
                if is_f64 {
                    let a = f64::from_bits(u64::from_le_bytes(
                        vn[off..off + 8].try_into().unwrap(),
                    ));
                    let b = f64::from_bits(u64::from_le_bytes(
                        vm[off..off + 8].try_into().unwrap(),
                    ));
                    let d = f64::from_bits(u64::from_le_bytes(
                        vd[off..off + 8].try_into().unwrap(),
                    ));
                    let r = match (u_bit, sz_hi, opcode) {
                        (false, 0, 0x1A) => a + b,              // FADD
                        (false, 1, 0x1A) => a - b,              // FSUB
                        (true, 0, 0x1B) => a * b,               // FMUL
                        (true, 0, 0x1F) => a / b,               // FDIV
                        (false, 0, 0x19) => a.mul_add(b, d),    // FMLA
                        (false, 1, 0x19) => (-a).mul_add(b, d), // FMLS
                        (false, 0, 0x1E) => a.max(b),           // FMAX
                        (false, 1, 0x1E) => a.min(b),           // FMIN
                        _ => return false,
                    };
                    dst[off..off + 8].copy_from_slice(&r.to_le_bytes());
                } else {
                    let a = f32::from_bits(u32::from_le_bytes(
                        vn[off..off + 4].try_into().unwrap(),
                    ));
                    let b = f32::from_bits(u32::from_le_bytes(
                        vm[off..off + 4].try_into().unwrap(),
                    ));
                    let d = f32::from_bits(u32::from_le_bytes(
                        vd[off..off + 4].try_into().unwrap(),
                    ));
                    let r = match (u_bit, sz_hi, opcode) {
                        (false, 0, 0x1A) => a + b,
                        (false, 1, 0x1A) => a - b,
                        (true, 0, 0x1B) => a * b,
                        (true, 0, 0x1F) => a / b,
                        (false, 0, 0x19) => a.mul_add(b, d),
                        (false, 1, 0x19) => (-a).mul_add(b, d),
                        (false, 0, 0x1E) => a.max(b),
                        (false, 1, 0x1E) => a.min(b),
                        _ => return false,
                    };
                    dst[off..off + 4].copy_from_slice(&r.to_le_bytes());
                }
            }
            set_v_bytes(cpu, rd, dst);
            return true;
        }

        // Pairwise integer 3-same: ADDP (U=0,0x17), SMAXP/UMAXP (0x14), SMINP/UMINP (0x15).
        if matches!((u_bit, opcode), (false, 0x17) | (_, 0x14) | (_, 0x15)) {
            let esize = 1usize << size;
            let ebits = esize * 8;
            let lanes = total_bytes / esize;
            let half = lanes / 2;
            let vn = get_v_bytes(cpu, rn);
            let vm = get_v_bytes(cpu, rm);
            let mut dst = [0u8; 16];
            let read_lane = |arr: &[u8; 16], idx: usize| -> u64 {
                let mut r = [0u8; 8];
                r[..esize]
                    .copy_from_slice(&arr[idx * esize..(idx + 1) * esize]);
                u64::from_le_bytes(r)
            };
            let sext = |v: u64| -> i64 {
                let sh = 64 - ebits;
                ((v << sh) as i64) >> sh
            };
            for i in 0..lanes {
                let (src, idx) = if i < half {
                    (&vn, i * 2)
                } else {
                    (&vm, (i - half) * 2)
                };
                let a = read_lane(src, idx);
                let b = read_lane(src, idx + 1);
                let out = match (u_bit, opcode) {
                    (false, 0x17) => a.wrapping_add(b),
                    (false, 0x14) => {
                        if sext(a) >= sext(b) {
                            a
                        } else {
                            b
                        }
                    }
                    (false, 0x15) => {
                        if sext(a) <= sext(b) {
                            a
                        } else {
                            b
                        }
                    }
                    (true, 0x14) => a.max(b),
                    (true, 0x15) => a.min(b),
                    _ => unreachable!(),
                };
                dst[i * esize..(i + 1) * esize]
                    .copy_from_slice(&out.to_le_bytes()[..esize]);
            }
            set_v_bytes(cpu, rd, dst);
            return true;
        }

        // Integer 3-same lane operations.
        let esize = 1usize << size;
        let ebits = esize * 8;
        let vn = get_v_bytes(cpu, rn);
        let vm = get_v_bytes(cpu, rm);
        let vd = get_v_bytes(cpu, rd);
        let mut dst = [0u8; 16];
        let sext = |v: u64| -> i64 {
            let sh = 64 - ebits;
            ((v << sh) as i64) >> sh
        };
        for off in (0..total_bytes).step_by(esize) {
            let mut ra = [0u8; 8];
            let mut rb = [0u8; 8];
            let mut rc = [0u8; 8];
            ra[..esize].copy_from_slice(&vn[off..off + esize]);
            rb[..esize].copy_from_slice(&vm[off..off + esize]);
            rc[..esize].copy_from_slice(&vd[off..off + esize]);
            let a = u64::from_le_bytes(ra);
            let b = u64::from_le_bytes(rb);
            let c = u64::from_le_bytes(rc);
            let sa = sext(a);
            let sb = sext(b);
            let out: u64 = match (u_bit, opcode) {
                (false, 0x01) => {
                    // SQADD: signed saturating add
                    let smin = -(1i128 << (ebits - 1));
                    let smax = (1i128 << (ebits - 1)) - 1;
                    (i128::from(sa) + i128::from(sb)).clamp(smin, smax) as u64
                }
                (true, 0x01) => {
                    // UQADD: unsigned saturating add
                    let umax = if ebits == 64 {
                        u128::from(u64::MAX)
                    } else {
                        (1u128 << ebits) - 1
                    };
                    (u128::from(a) + u128::from(b)).min(umax) as u64
                }
                (false, 0x05) => {
                    // SQSUB: signed saturating sub
                    let smin = -(1i128 << (ebits - 1));
                    let smax = (1i128 << (ebits - 1)) - 1;
                    (i128::from(sa) - i128::from(sb)).clamp(smin, smax) as u64
                }
                (true, 0x05) => a.saturating_sub(b), // UQSUB
                (false, 0x10) => a.wrapping_add(b),  // ADD
                (true, 0x10) => a.wrapping_sub(b),   // SUB
                (false, 0x13) => a.wrapping_mul(b),  // MUL
                (false, 0x12) => c.wrapping_add(a.wrapping_mul(b)), // MLA
                (true, 0x12) => c.wrapping_sub(a.wrapping_mul(b)), // MLS
                (true, 0x11) => {
                    if a == b {
                        u64::MAX
                    } else {
                        0
                    }
                } // CMEQ
                (false, 0x06) => {
                    if sa > sb {
                        u64::MAX
                    } else {
                        0
                    }
                } // CMGT
                (false, 0x07) => {
                    if sa >= sb {
                        u64::MAX
                    } else {
                        0
                    }
                } // CMGE
                (true, 0x06) => {
                    if a > b {
                        u64::MAX
                    } else {
                        0
                    }
                } // CMHI
                (true, 0x07) => {
                    if a >= b {
                        u64::MAX
                    } else {
                        0
                    }
                } // CMHS
                (false, 0x11) => {
                    if (a & b) != 0 {
                        u64::MAX
                    } else {
                        0
                    }
                } // CMTST
                (false, 0x0C) => {
                    if sa >= sb {
                        a
                    } else {
                        b
                    }
                } // SMAX
                (false, 0x0D) => {
                    if sa <= sb {
                        a
                    } else {
                        b
                    }
                } // SMIN
                (true, 0x0C) => a.max(b),            // UMAX
                (true, 0x0D) => a.min(b),            // UMIN
                (false, 0x08) | (true, 0x08) => {
                    // SSHL / USHL: shift amount is signed byte b[7:0].
                    let sh = b as i8;
                    if sh >= 0 {
                        let s = sh as usize;
                        if s >= ebits {
                            0
                        } else {
                            a << s
                        }
                    } else {
                        let s = (-sh) as usize;
                        if u_bit {
                            if s >= ebits {
                                0
                            } else {
                                a >> s
                            }
                        } else if s >= ebits {
                            (sa >> 63) as u64
                        } else {
                            (sa >> s) as u64
                        }
                    }
                }
                _ => return false,
            };
            dst[off..off + esize].copy_from_slice(&out.to_le_bytes()[..esize]);
        }
        set_v_bytes(cpu, rd, dst);
        return true;
    }

    // 9. AdvSIMD Three-Different: SADDL/UADDL (0x00), SSUBL/USUBL (0x02),
    //    SADDW/UADDW (0x01), SSUBW/USUBW (0x03).
    if (insn & 0x9F20_0C00) == 0x0E20_0000 {
        let size = (insn >> 22) & 3;
        let opcode = (insn >> 12) & 0xF;
        if size > 2 || !matches!(opcode, 0x00..=0x03) {
            return false;
        }
        let esize = 1usize << size;
        let dst_esize = esize * 2;
        let ebits = esize * 8;
        let count = 8 / esize;
        let src_off = if q { 8 } else { 0 };
        let vn = get_v_bytes(cpu, rn);
        let vm = get_v_bytes(cpu, rm);
        let mut dst = [0u8; 16];
        let sext = |v: u64, bits: usize| -> i64 {
            let sh = 64 - bits;
            ((v << sh) as i64) >> sh
        };
        let is_wide = (opcode & 1) != 0;
        let is_sub = (opcode & 2) != 0;
        for i in 0..count {
            let a_u = if is_wide {
                let mut r = [0u8; 8];
                r[..dst_esize]
                    .copy_from_slice(&vn[i * dst_esize..(i + 1) * dst_esize]);
                u64::from_le_bytes(r)
            } else {
                let mut r = [0u8; 8];
                r[..esize].copy_from_slice(
                    &vn[src_off + i * esize..src_off + (i + 1) * esize],
                );
                let raw = u64::from_le_bytes(r);
                if u_bit {
                    raw
                } else {
                    sext(raw, ebits) as u64
                }
            };
            let b_u = {
                let mut r = [0u8; 8];
                r[..esize].copy_from_slice(
                    &vm[src_off + i * esize..src_off + (i + 1) * esize],
                );
                let raw = u64::from_le_bytes(r);
                if u_bit {
                    raw
                } else {
                    sext(raw, ebits) as u64
                }
            };
            let out = if is_sub {
                a_u.wrapping_sub(b_u)
            } else {
                a_u.wrapping_add(b_u)
            };
            dst[i * dst_esize..(i + 1) * dst_esize]
                .copy_from_slice(&out.to_le_bytes()[..dst_esize]);
        }
        set_v_bytes(cpu, rd, dst);
        return true;
    }

    false
}
