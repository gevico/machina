//! AArch64 host register sets and per-opcode register
//! constraints.
//!
//! Register roles follow `.plan/PLAN.md`'s AArch64 register
//! table. This mirrors the shape of `x86_64::constraints`, but
//! most binary/unary ops drop the x86 destructive-operand alias:
//! AArch64's ADD/SUB/AND/ORR/EOR/BIC/NEG/MVN/REV*/EXTR/CSET/CSEL
//! forms are three-address, or are non-destructive two-operand
//! forms where the destination is independent of the source, so
//! the output needs no alias to an input register the way x86's
//! two-operand encodings require.

use crate::aarch64::regs;
use crate::constraint::*;
use crate::ir::{Opcode, RegSet};

// X0-X15, as a bitmask (16 contiguous registers from bit 0).
const GPR_LOW: u64 = 0xffff;
// X20-X27, as a bitmask (8 contiguous registers from bit 20).
const GPR_HIGH: u64 = 0xffu64 << 20;

/// All GPRs available for register allocation: X0-X15 and
/// X20-X27. Excludes every register in [`RESERVED_REGS`].
pub const ALLOCATABLE_REGS: RegSet = RegSet::from_raw(GPR_LOW | GPR_HIGH);

/// Registers reserved by the backend — not available for
/// register allocation: the backend temporaries TMP0/TMP1
/// (X16/X17), the platform-reserved X18, ENV (X19), GUEST_BASE
/// (X28), FP (X29), LR (X30), and SP.
pub const RESERVED_REGS: RegSet = RegSet::EMPTY
    .set(regs::TMP0)
    .set(regs::TMP1)
    .set(regs::X18)
    .set(regs::ENV)
    .set(regs::GUEST_BASE)
    .set(regs::FP)
    .set(regs::LR)
    .set(regs::SP);

/// AAPCS64 caller-saved registers: clobbered by any call made
/// from generated code. X0-X15 are the full caller-saved GPR
/// range (X0-X7 argument/result, X8 indirect-result, X9-X15
/// temporaries).
pub const CALLER_SAVED: &[u8] = &[
    regs::X0,
    regs::X1,
    regs::X2,
    regs::X3,
    regs::X4,
    regs::X5,
    regs::X6,
    regs::X7,
    regs::X8,
    regs::X9,
    regs::X10,
    regs::X11,
    regs::X12,
    regs::X13,
    regs::X14,
    regs::X15,
];

/// Host registers used to pass helper-call arguments, in
/// AAPCS64 order.
pub const CALL_ARG_REGS_NUM: &[u8] = &[
    regs::X0,
    regs::X1,
    regs::X2,
    regs::X3,
    regs::X4,
    regs::X5,
    regs::X6,
    regs::X7,
];

/// Scratch register for breaking register-move cycles when
/// shuffling `regalloc_call` arguments. Reuses the backend's
/// first temporary (TMP0): it is already reserved from general
/// allocation and holds no live allocator value across a call
/// shuffle.
pub const SCRATCH_REG: u8 = regs::TMP0;

const R: RegSet = ALLOCATABLE_REGS;

/// Return the static register constraint for an opcode on
/// AArch64.
///
/// Mirrors the opcode coverage of
/// `x86_64::constraints::op_constraint`; opcodes not yet handled
/// here return [`OpConstraint::EMPTY`] and are filled in together
/// with their `tcg_out_op` case. See `.plan/PLAN.md`'s
/// IR-to-instruction table for the mapping each opcode follows.
pub fn op_constraint(opc: Opcode) -> &'static OpConstraint {
    match opc {
        // -- Three-address binary: ADD/SUB/MADD/AND/ORR/EOR/BIC --
        Opcode::Add
        | Opcode::Sub
        | Opcode::Mul
        | Opcode::And
        | Opcode::Or
        | Opcode::Xor
        | Opcode::AndC => {
            static C: OpConstraint = o1_i2(R, R, R);
            &C
        }
        // -- Non-destructive unary: NEG/MVN --
        Opcode::Neg | Opcode::Not => {
            static C: OpConstraint = o1_i1(R, R);
            &C
        }
        // -- Shifts/rotates: LSLV/LSRV/ASRV/RORV take the shift
        // count in a free register, unlike x86's fixed RCX --
        Opcode::Shl
        | Opcode::Shr
        | Opcode::Sar
        | Opcode::RotL
        | Opcode::RotR => {
            static C: OpConstraint = o1_i2(R, R, R);
            &C
        }
        // -- SetCond/NegSetCond: CMP/TST (TstEq/TstNe use TST)
        // read the inputs into flags, then CSET/CSETM write the
        // full destination register with no read of its own, so
        // the output needs no newreg restriction like x86's
        // partial-byte SETcc does --
        Opcode::SetCond | Opcode::NegSetCond => {
            static C: OpConstraint = o1_i2(R, R, R);
            &C
        }
        // -- MovCond: CMP i0,i1 -> CSEL d,i2,i3,cond. CSEL is
        // three-address, but the alias to i2 (the "then" value)
        // is kept to mirror the x86 shape --
        Opcode::MovCond => {
            static C: OpConstraint = o1_i4_alias2(R, R, R, R, R);
            &C
        }
        // -- BrCond: no outputs --
        Opcode::BrCond => {
            static C: OpConstraint = o0_i2(R, R);
            &C
        }
        // -- Double-width multiply: MUL + SMULH/UMULH write any
        // free register pair, unlike x86's fixed RAX:RDX --
        Opcode::MulS2 | Opcode::MulU2 => {
            static C: OpConstraint = OpConstraint {
                args: [
                    r(R),
                    r(R),
                    r(R),
                    r(R),
                    ArgConstraint::UNUSED,
                    ArgConstraint::UNUSED,
                    ArgConstraint::UNUSED,
                    ArgConstraint::UNUSED,
                    ArgConstraint::UNUSED,
                    ArgConstraint::UNUSED,
                ],
            };
            &C
        }
        // -- Double-width divide: free (hi, lo, divisor) inputs
        // and free (quotient, remainder) outputs, unlike x86's
        // fixed RDX:RAX pair --
        Opcode::DivS2 | Opcode::DivU2 => {
            static C: OpConstraint = OpConstraint {
                args: [
                    r(R),
                    r(R),
                    r(R),
                    r(R),
                    r(R),
                    ArgConstraint::UNUSED,
                    ArgConstraint::UNUSED,
                    ArgConstraint::UNUSED,
                    ArgConstraint::UNUSED,
                    ArgConstraint::UNUSED,
                ],
            };
            &C
        }
        // -- Carry/borrow arithmetic: ADDS/ADC/ADCS/SBC/SBCS are
        // three-address, unlike x86's destructive ADC/SBB --
        Opcode::AddCO
        | Opcode::AddCI
        | Opcode::AddCIO
        | Opcode::AddC1O
        | Opcode::SubBO
        | Opcode::SubBI
        | Opcode::SubBIO
        | Opcode::SubB1O => {
            static C: OpConstraint = o1_i2(R, R, R);
            &C
        }
        // -- Bit-field extract (UBFM/SBFM) --
        Opcode::Extract | Opcode::SExtract => {
            static C: OpConstraint = o1_i1(R, R);
            &C
        }
        // -- Deposit: dst is first loaded with base's value,
        // then BFM merges val in, so alias the output to the
        // base input --
        Opcode::Deposit => {
            static C: OpConstraint = o1_i2_alias(R, R, R);
            &C
        }
        // -- Extract2 (EXTR dst, hi, lo, #shift): three-address,
        // unlike x86's destructive SHRD --
        Opcode::Extract2 => {
            static C: OpConstraint = o1_i2(R, R, R);
            &C
        }
        // -- Byte swap (REV16/REV32/REV): non-destructive,
        // unlike x86's in-place BSWAP --
        Opcode::Bswap16 | Opcode::Bswap32 | Opcode::Bswap64 => {
            static C: OpConstraint = o1_i1(R, R);
            &C
        }
        // -- Bit counting: CLZ (Ctz: RBIT then CLZ) writes TMP0,
        // then CSEL combines the fallback input with TMP0 into
        // dst, so dst needs no newreg restriction --
        Opcode::Clz | Opcode::Ctz => {
            static C: OpConstraint = o1_i2(R, R, R);
            &C
        }
        // -- CtPop: unary --
        Opcode::CtPop => {
            static C: OpConstraint = o1_i1(R, R);
            &C
        }
        // -- ExtrhI64I32 (LSR dst, src, #32): non-destructive,
        // unlike x86's mov+shr pair --
        Opcode::ExtrhI64I32 => {
            static C: OpConstraint = o1_i1(R, R);
            &C
        }
        // -- GotoPtr: single input, no output --
        Opcode::GotoPtr => {
            static C: OpConstraint = o0_i1(R);
            &C
        }
        // -- Load: output, base input --
        Opcode::Ld
        | Opcode::Ld8U
        | Opcode::Ld8S
        | Opcode::Ld16U
        | Opcode::Ld16S
        | Opcode::Ld32U
        | Opcode::Ld32S => {
            static C: OpConstraint = o1_i1(R, R);
            &C
        }
        // -- Store: value input, base input --
        Opcode::St | Opcode::St8 | Opcode::St16 | Opcode::St32 => {
            static C: OpConstraint = o0_i2(R, R);
            &C
        }
        // -- Type conversions: output, input --
        Opcode::ExtI32I64 | Opcode::ExtUI32I64 | Opcode::ExtrlI64I32 => {
            static C: OpConstraint = o1_i1(R, R);
            &C
        }
        // -- Guest load: output, addr input --
        Opcode::QemuLd => {
            static C: OpConstraint = o1_i1(R, R);
            &C
        }
        // -- Guest store: val input, addr input --
        Opcode::QemuSt => {
            static C: OpConstraint = o0_i2(R, R);
            &C
        }
        // -- 128-bit vector guest load/store: addr input --
        Opcode::QemuLd128 | Opcode::QemuSt128 => {
            static C: OpConstraint = o0_i1(R);
            &C
        }
        // -- Scalar IEEE-754 FP fast-path ops --
        Opcode::FpBinOp => {
            static C: OpConstraint = o1_i2(R, R, R);
            &C
        }
        Opcode::FpFma => {
            const C: OpConstraint = OpConstraint {
                args: [
                    r(R),
                    r(R),
                    r(R),
                    r(R),
                    ArgConstraint::UNUSED,
                    ArgConstraint::UNUSED,
                    ArgConstraint::UNUSED,
                    ArgConstraint::UNUSED,
                    ArgConstraint::UNUSED,
                    ArgConstraint::UNUSED,
                ],
            };
            &C
        }
        // -- Call: output + 6 inputs, AAPCS64 X0 result and
        // X0-X5 arguments (the Call op always has 6 iargs) --
        Opcode::Call => {
            const CALL_C: OpConstraint = OpConstraint {
                args: [
                    fixed(regs::X0),
                    fixed(regs::X0),
                    fixed(regs::X1),
                    fixed(regs::X2),
                    fixed(regs::X3),
                    fixed(regs::X4),
                    fixed(regs::X5),
                    ArgConstraint::UNUSED,
                    ArgConstraint::UNUSED,
                    ArgConstraint::UNUSED,
                ],
            };
            &CALL_C
        }
        _ => &OpConstraint::EMPTY,
    }
}
