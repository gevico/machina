//! C-callable helper functions for RISC-V instruction
//! translation.  These are invoked from JIT-generated
//! code to implement operations with special-case
//! semantics that cannot be expressed in pure IR.

use machina_accel::jit_abi;

// ── C-callable signed division helpers ──────────────
// Called from JIT code to implement RISC-V signed
// div/rem with the correct special-case semantics.

/// RV64 signed division: div-by-zero -> -1,
/// MIN/-1 -> MIN.
#[jit_abi]
pub fn helper_divs64(a: i64, b: i64) -> i64 {
    if b == 0 {
        -1
    } else if a == i64::MIN && b == -1 {
        i64::MIN
    } else {
        a.wrapping_div(b)
    }
}

/// RV64 signed remainder: div-by-zero -> a,
/// MIN/-1 -> 0.
#[jit_abi]
pub fn helper_rems64(a: i64, b: i64) -> i64 {
    if b == 0 {
        a
    } else if a == i64::MIN && b == -1 {
        0
    } else {
        a.wrapping_rem(b)
    }
}

/// RV64 DIVW: 32-bit signed div, sign-extended to 64.
#[jit_abi]
pub fn helper_divw64(a: i64, b: i64) -> i64 {
    let a32 = a as i32;
    let b32 = b as i32;
    let r = if b32 == 0 {
        -1i32
    } else if a32 == i32::MIN && b32 == -1 {
        i32::MIN
    } else {
        a32.wrapping_div(b32)
    };
    r as i64 // sign-extend
}

/// RV64 REMW: 32-bit signed rem, sign-extended to 64.
#[jit_abi]
pub fn helper_remw64(a: i64, b: i64) -> i64 {
    let a32 = a as i32;
    let b32 = b as i32;
    let r = if b32 == 0 {
        a32
    } else if a32 == i32::MIN && b32 == -1 {
        0i32
    } else {
        a32.wrapping_rem(b32)
    };
    r as i64 // sign-extend
}

// ── Zbb: orc.b helper ─────────────────────────────
// OR-combine bytes: for each byte of the input, the
// result byte is 0xFF if any bit was set, else 0x00.

/// Zbb orc.b helper.
#[jit_abi]
pub fn helper_orc_b(val: u64) -> u64 {
    let mut r = 0u64;
    for i in 0..8 {
        let byte = (val >> (i * 8)) & 0xFF;
        if byte != 0 {
            r |= 0xFF << (i * 8);
        }
    }
    r
}

// ── Zbkb: brev8 helper ────────────────────────────

/// Reverse bits within each byte.
#[jit_abi]
pub fn helper_brev8(val: u64) -> u64 {
    let mut r = 0u64;
    for i in 0..8 {
        let byte = ((val >> (i * 8)) & 0xFF) as u8;
        let rev = byte.reverse_bits();
        r |= (rev as u64) << (i * 8);
    }
    r
}

// ── Zbkx: xperm helpers ──────────────────────────

/// 4-bit nibble permutation.
#[jit_abi]
pub fn helper_xperm4(rs1: u64, rs2: u64) -> u64 {
    let mut r = 0u64;
    for i in 0..16 {
        let idx = ((rs2 >> (i * 4)) & 0xF) as u32;
        let nibble = (rs1 >> (idx * 4)) & 0xF;
        r |= nibble << (i * 4);
    }
    r
}

/// 8-bit byte permutation.
#[jit_abi]
pub fn helper_xperm8(rs1: u64, rs2: u64) -> u64 {
    let mut r = 0u64;
    for i in 0..8 {
        let idx = ((rs2 >> (i * 8)) & 0xFF) as u32;
        if idx < 8 {
            let byte = (rs1 >> (idx * 8)) & 0xFF;
            r |= byte << (i * 8);
        }
    }
    r
}

// ── Zbc: carry-less multiplication helpers ────────

/// Carry-less multiply (low half).
#[jit_abi]
pub fn helper_clmul(rs1: u64, rs2: u64) -> u64 {
    let mut result = 0u64;
    for i in 0..64 {
        if (rs2 >> i) & 1 != 0 {
            result ^= rs1 << i;
        }
    }
    result
}

/// Carry-less multiply (high half).
#[jit_abi]
pub fn helper_clmulh(rs1: u64, rs2: u64) -> u64 {
    let mut result = 0u64;
    for i in 1..64 {
        if (rs2 >> i) & 1 != 0 {
            result ^= rs1 >> (64 - i);
        }
    }
    result
}

/// Carry-less multiply (reversed).
#[jit_abi]
pub fn helper_clmulr(rs1: u64, rs2: u64) -> u64 {
    let mut result = 0u64;
    for i in 0..64 {
        if (rs2 >> i) & 1 != 0 {
            result ^= rs1 >> (63 - i);
        }
    }
    result
}

/// SC helper: check reservation, conditionally store.
/// Returns 0 on success, 1 on failure.
pub fn helper_sc(
    cpu: &mut super::super::cpu::RiscvCpu,
    addr: u64,
    val: u64,
    size: u64,
) -> u64 {
    if cpu.load_res != addr {
        cpu.load_res = u64::MAX;
        return 1;
    }
    let Some((ref block, ram_base)) = cpu.ram_window else {
        cpu.load_res = u64::MAX;
        return 1;
    };
    let Some(off) = addr.checked_sub(ram_base) else {
        cpu.load_res = u64::MAX;
        return 1;
    };
    let current = match block.read_atomic(off, size as u32) {
        Some(v) if size == 4 => (v as i32) as i64 as u64,
        Some(v) => v,
        None => {
            cpu.load_res = u64::MAX;
            return 1;
        }
    };
    if current != cpu.load_val {
        cpu.load_res = u64::MAX;
        return 1;
    }
    if !block.write_atomic(off, size as u32, val) {
        cpu.load_res = u64::MAX;
        return 1;
    }
    cpu.load_res = u64::MAX;
    0
}

/// User-mode fallback helper for `cbo.zero` (64-byte cache block zeroing).
///
/// Validates `[ram_base, ram_end)` bounds and raises `StoreAccessFault` with
/// `tval = addr` on out-of-range access. Returns `0` on success, `1` on fault.
pub fn helper_cbo_zero(
    cpu: &mut super::super::cpu::RiscvCpu,
    addr: u64,
) -> u64 {
    let block_va = addr & !63u64;
    let ok = cpu
        .ram_window
        .as_ref()
        .and_then(|(block, ram_base)| {
            let off = block_va.checked_sub(*ram_base)?;
            Some(block.zero_range(off, 64))
        })
        .unwrap_or(false);
    if !ok {
        cpu.raise_exception(
            super::super::exception::Exception::StoreAccessFault,
            addr,
        );
        return 1;
    }
    0
}

/// User-mode fallback helper for Zacas `amocas.{b,h,w,d,q}`.
///
/// Enforces natural alignment and backing RAM bounds, raising
/// `StoreMisaligned` or `StoreAccessFault` and returning `1` on failure.
pub fn helper_amocas(
    cpu: &mut super::super::cpu::RiscvCpu,
    addr: u64,
    rd: u64,
    rs2: u64,
    size: u64,
) -> u64 {
    use super::super::exception::Exception;
    if !matches!(size, 1 | 2 | 4 | 8 | 16) {
        cpu.raise_exception(Exception::StoreAccessFault, addr);
        return 1;
    }
    if (addr & (size - 1)) != 0 {
        cpu.raise_exception(Exception::StoreMisaligned, addr);
        return 1;
    }
    let Some((block, ram_base)) = cpu.ram_window.clone() else {
        cpu.raise_exception(Exception::StoreAccessFault, addr);
        return 1;
    };
    let Some(off) = addr.checked_sub(ram_base) else {
        cpu.raise_exception(Exception::StoreAccessFault, addr);
        return 1;
    };
    if off.checked_add(size).is_none_or(|end| end > block.size()) {
        cpu.raise_exception(Exception::StoreAccessFault, addr);
        return 1;
    }
    let rd = rd as usize;
    let rs2 = rs2 as usize;
    let exp_lo = if rd == 0 { 0 } else { cpu.gpr[rd] };
    let des_lo = if rs2 == 0 { 0 } else { cpu.gpr[rs2] };
    match size {
        1 => {
            let old = block.read_atomic(off, 1).unwrap() as u8;
            if old == exp_lo as u8 {
                let _ = block.write_atomic(off, 1, des_lo);
            }
            cpu.helper_result = (old as i8) as i64 as u64;
        }
        2 => {
            let old = block.read_atomic(off, 2).unwrap() as u16;
            if old == exp_lo as u16 {
                let _ = block.write_atomic(off, 2, des_lo);
            }
            cpu.helper_result = (old as i16) as i64 as u64;
        }
        4 => {
            let old = block.read_atomic(off, 4).unwrap() as u32;
            if old == exp_lo as u32 {
                let _ = block.write_atomic(off, 4, des_lo);
            }
            cpu.helper_result = (old as i32) as i64 as u64;
        }
        8 => {
            let old = block.read_atomic(off, 8).unwrap();
            if old == exp_lo {
                let _ = block.write_atomic(off, 8, des_lo);
            }
            cpu.helper_result = old;
        }
        16 => {
            let exp_hi = if rd == 0 { 0 } else { cpu.gpr[rd + 1] };
            let des_hi = if rs2 == 0 { 0 } else { cpu.gpr[rs2 + 1] };
            let old_lo = block.read_atomic(off, 8).unwrap();
            let old_hi = block.read_atomic(off + 8, 8).unwrap();
            if old_lo == exp_lo && old_hi == exp_hi {
                let _ = block.write_atomic(off, 8, des_lo);
                let _ = block.write_atomic(off + 8, 8, des_hi);
            }
            cpu.helper_result = old_lo;
            cpu.helper_result_hi = old_hi;
        }
        _ => unreachable!(),
    }
    0
}
