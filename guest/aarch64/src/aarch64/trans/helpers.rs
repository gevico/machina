//! Safe JIT helper functions invoked from translated AArch64 blocks.

use machina_softfloat::{Float32, Float64, FloatEnv, RoundMode};

use super::super::cpu::{
    Aarch64Cpu, PSTATE_C, PSTATE_DAIF_MASK, PSTATE_N, PSTATE_NZCV_MASK,
    PSTATE_V, PSTATE_Z,
};

/// Evaluate an ARMv8 4-bit condition code (`0..=15`) against `pstate`.
#[must_use]
pub fn eval_cond(pstate: u64, cond: u32) -> bool {
    let n = (pstate & PSTATE_N) != 0;
    let z = (pstate & PSTATE_Z) != 0;
    let c = (pstate & PSTATE_C) != 0;
    let v = (pstate & PSTATE_V) != 0;
    let base = match cond >> 1 {
        0 => z,              // EQ / NE
        1 => c,              // CS / CC
        2 => n,              // MI / PL
        3 => v,              // VS / VC
        4 => c && !z,        // HI / LS
        5 => n == v,         // GE / LT
        6 => !z && (n == v), // GT / LE
        _ => true,           // AL / NV
    };
    if (cond & 1) != 0 && (cond & 0xE) != 0xE {
        !base
    } else {
        base
    }
}

/// Update `pstate` NZCV flags for `ADD` (`is_sub == 0`) or `SUB` (`1`).
pub fn aarch64_helper_flags_addsub(
    cpu: &mut Aarch64Cpu,
    a: u64,
    b: u64,
    carry_in: u64,
    mode: u64,
) -> u64 {
    // mode bits: bit 0 = is_64, bit 1 = is_sub.
    let is_64 = (mode & 1) != 0;
    let is_sub = (mode & 2) != 0;
    let (res, n, z, c, v) = if is_64 {
        let op2 = if is_sub { !b } else { b };
        let cin = if is_sub {
            if carry_in != 0 {
                1u128
            } else {
                0u128
            }
        } else {
            u128::from(carry_in & 1)
        };
        let sum = u128::from(a) + u128::from(op2) + cin;
        let res = sum as u64;
        let c = (sum >> 64) != 0;
        let v = (((a ^ res) & (op2 ^ res)) >> 63) != 0;
        (res, (res >> 63) != 0, res == 0, c, v)
    } else {
        let a32 = a as u32;
        let b32 = b as u32;
        let op2 = if is_sub { !b32 } else { b32 };
        let cin = u64::from((carry_in & 1) as u32);
        let sum = u64::from(a32) + u64::from(op2) + cin;
        let res = sum as u32;
        let c = (sum >> 32) != 0;
        let v = (((a32 ^ res) & (op2 ^ res)) >> 31) != 0;
        (u64::from(res), (res >> 31) != 0, res == 0, c, v)
    };
    let mut nzcv = 0u64;
    if n {
        nzcv |= PSTATE_N;
    }
    if z {
        nzcv |= PSTATE_Z;
    }
    if c {
        nzcv |= PSTATE_C;
    }
    if v {
        nzcv |= PSTATE_V;
    }
    cpu.pstate = (cpu.pstate & !PSTATE_NZCV_MASK) | nzcv;
    res
}

/// Update `pstate` NZCV flags for logical operations (`ANDS`/`BICS`).
pub fn aarch64_helper_flags_logic(
    cpu: &mut Aarch64Cpu,
    res: u64,
    is_64: u64,
) -> u64 {
    let (masked, neg) = if is_64 != 0 {
        (res, (res >> 63) != 0)
    } else {
        let r = res as u32;
        (u64::from(r), (r >> 31) != 0)
    };
    let mut nzcv = 0u64;
    if neg {
        nzcv |= PSTATE_N;
    }
    if masked == 0 {
        nzcv |= PSTATE_Z;
    }
    cpu.pstate = (cpu.pstate & !PSTATE_NZCV_MASK) | nzcv;
    masked
}

/// Evaluate condition code `cond` against current `pstate` (returns 0 or 1).
pub fn aarch64_helper_eval_cond(cpu: &mut Aarch64Cpu, cond: u64) -> u64 {
    u64::from(eval_cond(cpu.pstate, cond as u32))
}

/// Conditional compare (`CCMP`/`CCMN`): if `cond` holds, compute flags from
/// `(a, b, is_sub)`; otherwise load immediate `nzcv << 28` directly into PSTATE.
pub fn aarch64_helper_ccmp(
    cpu: &mut Aarch64Cpu,
    a: u64,
    b: u64,
    packed: u64,
) -> u64 {
    // packed: [3:0]=cond, [7:4]=nzcv, [8]=is_64, [9]=is_sub.
    let cond = (packed & 0xF) as u32;
    let nzcv_imm = (packed >> 4) & 0xF;
    let is_64 = (packed >> 8) & 1;
    let is_sub = (packed >> 9) & 1;
    if eval_cond(cpu.pstate, cond) {
        let mode = is_64 | (is_sub << 1);
        let cin = is_sub;
        let _ = aarch64_helper_flags_addsub(cpu, a, b, cin, mode);
    } else {
        cpu.pstate = (cpu.pstate & !PSTATE_NZCV_MASK) | (nzcv_imm << 28);
    }
    0
}

/// Bitfield move (`SBFM` / `BFM` / `UBFM`).
pub fn aarch64_helper_bfm(
    _cpu: &mut Aarch64Cpu,
    src: u64,
    dst: u64,
    packed: u64,
) -> u64 {
    // packed: [1:0]=opc (0=SBFM, 1=BFM, 2=UBFM), [2]=sf, [15:8]=immr, [23:16]=imms
    let opc = packed & 3;
    let sf = ((packed >> 2) & 1) != 0;
    let immr = ((packed >> 8) & 0x3F) as u32;
    let imms = ((packed >> 16) & 0x3F) as u32;
    let width = if sf { 64u32 } else { 32u32 };
    let wmask = if sf { u64::MAX } else { 0xFFFF_FFFF };
    let s = src & wmask;
    let d = dst & wmask;

    let res = if imms >= immr {
        let len = imms - immr + 1;
        let field_mask = if len == 64 {
            u64::MAX
        } else {
            (1u64 << len) - 1
        };
        let extracted = (s >> immr) & field_mask;
        match opc {
            0 => {
                // SBFM: sign extend from bit len-1.
                let sign_bit = 1u64 << (len - 1);
                if (extracted & sign_bit) != 0 {
                    extracted | !field_mask
                } else {
                    extracted
                }
            }
            1 => (d & !field_mask) | extracted,
            _ => extracted,
        }
    } else {
        let lshift = width - immr;
        let len = imms + 1;
        let field_mask = if len == 64 {
            u64::MAX
        } else {
            (1u64 << len) - 1
        };
        let shifted = (s & field_mask).wrapping_shl(lshift);
        let dst_mask = field_mask.wrapping_shl(lshift);
        match opc {
            0 => {
                let sign_bit = 1u64 << (len - 1);
                let top_fill = if (s & sign_bit) != 0 {
                    !((1u64.wrapping_shl(lshift + len)).wrapping_sub(1))
                } else {
                    0
                };
                shifted | top_fill
            }
            1 => (d & !dst_mask) | shifted,
            _ => shifted,
        }
    };
    res & wmask
}

/// 1-source integer ops: `RBIT`, `REV16`, `REV32`, `REV`, `CLZ`, `CLS`.
pub fn aarch64_helper_data1(
    _cpu: &mut Aarch64Cpu,
    src: u64,
    packed: u64,
) -> u64 {
    // packed: [5:0]=opcode, [6]=sf
    let op = packed & 0x3F;
    let sf = ((packed >> 6) & 1) != 0;
    if sf {
        match op {
            0 => src.reverse_bits(),
            1 => {
                let mut out = 0u64;
                for i in 0..4 {
                    let h = ((src >> (i * 16)) & 0xFFFF) as u16;
                    out |= u64::from(h.swap_bytes()) << (i * 16);
                }
                out
            }
            2 => {
                let lo = (src as u32).swap_bytes();
                let hi = ((src >> 32) as u32).swap_bytes();
                u64::from(lo) | (u64::from(hi) << 32)
            }
            3 => src.swap_bytes(),
            4 => u64::from(src.leading_zeros()),
            5 => {
                let v = if (src as i64) < 0 { !src } else { src };
                u64::from(v.leading_zeros().saturating_sub(1))
            }
            _ => 0,
        }
    } else {
        let s = src as u32;
        let r: u32 = match op {
            0 => s.reverse_bits(),
            1 => {
                let lo = (s as u16).swap_bytes();
                let hi = ((s >> 16) as u16).swap_bytes();
                u32::from(lo) | (u32::from(hi) << 16)
            }
            2 => s.swap_bytes(),
            4 => s.leading_zeros(),
            5 => {
                let v = if (s as i32) < 0 { !s } else { s };
                v.leading_zeros().saturating_sub(1)
            }
            _ => 0,
        };
        u64::from(r)
    }
}

/// ARMv8 CRC32 / CRC32C helper (`CRC32{B,H,W,X}` and `CRC32C{B,H,W,X}`).
///
/// `packed`: `[1:0] = size (0=B, 1=H, 2=W, 3=X)`, `[2] = is_crc32c`.
pub fn aarch64_helper_crc32(
    _cpu: &mut Aarch64Cpu,
    acc: u64,
    data: u64,
    packed: u64,
) -> u64 {
    let sz = (packed & 3) as usize;
    let is_c = ((packed >> 2) & 1) != 0;
    let poly: u32 = if is_c { 0x82F6_3B78 } else { 0xEDB8_8320 };
    let nbytes = 1usize << sz;
    let mut crc = acc as u32;
    let bytes = data.to_le_bytes();
    for &b in &bytes[..nbytes] {
        crc ^= u32::from(b);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ poly;
            } else {
                crc >>= 1;
            }
        }
    }
    u64::from(crc)
}

/// Read system register `id`.
pub fn aarch64_helper_mrs(cpu: &mut Aarch64Cpu, id: u64) -> u64 {
    cpu.read_sysreg(id as u32)
}

/// Write system register `id = val`.
pub fn aarch64_helper_msr(cpu: &mut Aarch64Cpu, id: u64, val: u64) -> u64 {
    cpu.write_sysreg(id as u32, val);
    0
}

/// Immediate PSTATE update (`SPSel`, `DAIFSet`, `DAIFClr`).
pub fn aarch64_helper_msr_imm(
    cpu: &mut Aarch64Cpu,
    op_packed: u64,
    crm: u64,
) -> u64 {
    // op_packed = (op1 << 3) | op2.
    let op1 = (op_packed >> 3) & 7;
    let op2 = op_packed & 7;
    let imm = crm & 0xF;
    match (op1, op2) {
        (0, 5) => {
            let el = cpu.current_el();
            cpu.switch_sp_mode(el, (imm & 1) != 0);
        }
        (3, 6) => {
            // DAIFSet
            cpu.pstate |= (imm << 6) & PSTATE_DAIF_MASK;
        }
        (3, 7) => {
            // DAIFClr
            cpu.pstate &= !((imm << 6) & PSTATE_DAIF_MASK);
        }
        _ => {}
    }
    0
}

/// Flush TLB on `TLBI` system maintenance instructions.
pub fn aarch64_helper_tlbi(cpu: &mut Aarch64Cpu) -> u64 {
    cpu.flush_tlb();
    0
}

/// Raise synchronous exception `(ec, iss)` returning the target vector PC.
pub fn aarch64_helper_exception(
    cpu: &mut Aarch64Cpu,
    ec: u64,
    iss: u64,
    ret_pc: u64,
) -> u64 {
    machina_util::trace::trace_exception(ec | (iss << 32), ret_pc);
    let real_iss = if ec == 0 { 0 } else { iss as u32 };
    cpu.deliver_exception(ec as u32, real_iss, None, false, ret_pc)
}

/// Handle `HVC`/`SMC`: checks PSCI 0.2 first; returns `1` if PSCI handled,
/// `0` if exception should be delivered instead.
pub fn aarch64_helper_psci(
    cpu: &mut Aarch64Cpu,
    ec: u64,
    iss: u64,
    next_pc: u64,
) -> u64 {
    if cpu.handle_psci_call() {
        cpu.pc = next_pc;
        1
    } else {
        cpu.deliver_exception(ec as u32, iss as u32, None, false, next_pc);
        0
    }
}

/// Execute `ERET`, returning restored target PC.
pub fn aarch64_helper_eret(cpu: &mut Aarch64Cpu) -> u64 {
    cpu.eret()
}

/// ARMv8 integer division (`UDIV`/`SDIV`), returning 0 on divide-by-zero and
/// wrapping `INT_MIN / -1` to `INT_MIN` without host trap.
pub fn aarch64_helper_div(
    _cpu: &mut Aarch64Cpu,
    lhs: u64,
    rhs: u64,
    mode: u64,
) -> u64 {
    // mode: bit 0 = sf (64-bit), bit 1 = signed.
    let is_64 = (mode & 1) != 0;
    let is_signed = (mode & 2) != 0;
    if is_64 {
        if rhs == 0 {
            return 0;
        }
        if is_signed {
            (lhs as i64).wrapping_div(rhs as i64) as u64
        } else {
            lhs / rhs
        }
    } else {
        let a = lhs as u32;
        let b = rhs as u32;
        if b == 0 {
            return 0;
        }
        if is_signed {
            u64::from((a as i32).wrapping_div(b as i32) as u32)
        } else {
            u64::from(a / b)
        }
    }
}

/// Scalar floating-point binary/unary operations using `machina-softfloat`.
pub fn aarch64_helper_fp_op(
    cpu: &mut Aarch64Cpu,
    op_code: u64,
    rn: u64,
    rm: u64,
    rd: u64,
) -> u64 {
    // op_code:
    //  0 = FADD.S, 1 = FSUB.S, 2 = FMUL.S, 3 = FDIV.S, 4 = FSQRT.S
    //  5 = FADD.D, 6 = FSUB.D, 7 = FMUL.D, 8 = FDIV.D, 9 = FSQRT.D
    // 10 = FCMP.S, 11 = FCMP.D, 12 = FCVT S->D, 13 = FCVT D->S
    // 14 = SCVTF i64->D, 15 = UCVTF u64->D, 16 = FCVTZS D->i64, 17 = FCVTZU D->u64
    let a = cpu.vregs[(rn & 31) as usize][0];
    let b = cpu.vregs[(rm & 31) as usize][0];
    let mut fenv = FloatEnv::new(RoundMode::NearEven);
    match op_code {
        0..=4 => {
            let fa = Float32::from_bits(a as u32);
            let fb = Float32::from_bits(b as u32);
            let res = match op_code {
                0 => fa.add(fb, &mut fenv).to_bits(),
                1 => fa.sub(fb, &mut fenv).to_bits(),
                2 => fa.mul(fb, &mut fenv).to_bits(),
                3 => fa.div(fb, &mut fenv).to_bits(),
                _ => fa.sqrt(&mut fenv).to_bits(),
            };
            cpu.vregs[(rd & 31) as usize] = [u64::from(res), 0];
            0
        }
        5..=9 => {
            let fa = Float64::from_bits(a);
            let fb = Float64::from_bits(b);
            let res = match op_code {
                5 => fa.add(fb, &mut fenv).to_bits(),
                6 => fa.sub(fb, &mut fenv).to_bits(),
                7 => fa.mul(fb, &mut fenv).to_bits(),
                8 => fa.div(fb, &mut fenv).to_bits(),
                _ => fa.sqrt(&mut fenv).to_bits(),
            };
            cpu.vregs[(rd & 31) as usize] = [res, 0];
            0
        }
        10 => {
            let fa = f32::from_bits(a as u32);
            let fb = if (rd & 1) != 0 {
                0.0f32
            } else {
                f32::from_bits(b as u32)
            };
            set_fp_cmp_flags(cpu, fa.partial_cmp(&fb));
            0
        }
        11 => {
            let fa = f64::from_bits(a);
            let fb = if (rd & 1) != 0 {
                0.0f64
            } else {
                f64::from_bits(b)
            };
            set_fp_cmp_flags(cpu, fa.partial_cmp(&fb));
            0
        }
        12 => {
            let d = (f32::from_bits(a as u32) as f64).to_bits();
            cpu.vregs[(rd & 31) as usize] = [d, 0];
            0
        }
        13 => {
            let s = (f64::from_bits(a) as f32).to_bits();
            cpu.vregs[(rd & 31) as usize] = [u64::from(s), 0];
            0
        }
        14 => {
            let d = (rn as i64 as f64).to_bits();
            cpu.vregs[(rd & 31) as usize] = [d, 0];
            0
        }
        15 => {
            let d = (rn as f64).to_bits();
            cpu.vregs[(rd & 31) as usize] = [d, 0];
            0
        }
        16 => f64::from_bits(a) as i64 as u64,
        17 => f64::from_bits(a) as u64,
        _ => 0,
    }
}

fn set_fp_cmp_flags(cpu: &mut Aarch64Cpu, ord: Option<std::cmp::Ordering>) {
    let nzcv = match ord {
        Some(std::cmp::Ordering::Less) => PSTATE_N,
        Some(std::cmp::Ordering::Equal) => PSTATE_Z | PSTATE_C,
        Some(std::cmp::Ordering::Greater) => PSTATE_C,
        None => PSTATE_C | PSTATE_V, // Unordered (NaN)
    };
    cpu.pstate = (cpu.pstate & !PSTATE_NZCV_MASK) | nzcv;
}
