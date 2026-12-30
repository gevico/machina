//! RISC-V Vector 1.0, Zvfhmin, and Zvbb instruction decoder.

use super::super::ext::RiscvCfg;

pub const OPCODE_LOAD_FP: u32 = 0x07;
pub const OPCODE_STORE_FP: u32 = 0x27;
pub const OPCODE_OP_V: u32 = 0x57;

/// Decoded vector operand source form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VecSrc {
    Vv,
    Vx,
    Vi,
    Vf,
}

/// Decoded vector memory addressing mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VecMemMode {
    UnitStride,
    FaultOnlyFirst,
    Mask,
    WholeReg { nreg: usize },
    Strided,
    IndexedUnordered,
    IndexedOrdered,
}

/// Decoded vector memory instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VecMemInsn {
    pub is_store: bool,
    pub mode: VecMemMode,
    /// Encoded element width in bytes (1, 2, 4, or 8).
    pub eew_bytes: usize,
    /// Number of segment fields (1..=8).
    pub nf: usize,
    pub vm: bool,
    pub vd_or_vs3: usize,
    pub rs1: usize,
    pub rs2: usize,
}

/// Decoded vector configuration instruction (`vsetvl*`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VecCfgInsn {
    Vsetvli { rd: usize, rs1: usize, zimm: u64 },
    Vsetivli { rd: usize, uimm: u64, zimm: u64 },
    Vsetvl { rd: usize, rs1: usize, rs2: usize },
}

/// Decoded high-level category for `OP-V` (`0x57`, `funct3 != 7`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VecOpKind {
    Int,
    Float,
    MaskPerm,
}

/// Decoded non-config `OP-V` instruction fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VecOpInsn {
    pub kind: VecOpKind,
    pub funct6: u32,
    pub funct3: u32,
    pub vm: bool,
    pub vs2: usize,
    pub rs1: usize,
    pub vd: usize,
    /// Whether this instruction writes a scalar GPR `rd`.
    pub writes_gpr: bool,
    /// Whether this instruction writes a scalar FPR `fd`.
    pub writes_fpr: bool,
    /// Whether this instruction requires `ext_zvbb`.
    pub requires_zvbb: bool,
}

/// Top-level decoded RVV instruction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RvvInsn {
    Cfg(VecCfgInsn),
    Mem(VecMemInsn),
    Op(VecOpInsn),
}

/// Decode width field (`insn[14:12]`) for vector loads/stores.
pub fn decode_mem_eew_bytes(width: u32) -> Option<usize> {
    match width {
        0 => Some(1),
        5 => Some(2),
        6 => Some(4),
        7 => Some(8),
        _ => None,
    }
}

/// Decode a 32-bit instruction if it belongs to RVV 1.0 / Zvfhmin / Zvbb.
pub fn decode_rvv_insn(insn: u32, cfg: &RiscvCfg) -> Option<RvvInsn> {
    if !cfg.has_vector() {
        return None;
    }
    let opcode = insn & 0x7f;
    match opcode {
        OPCODE_LOAD_FP => decode_mem(insn, false),
        OPCODE_STORE_FP => decode_mem(insn, true),
        OPCODE_OP_V => decode_op_v(insn, cfg),
        _ => None,
    }
}

fn decode_mem(insn: u32, is_store: bool) -> Option<RvvInsn> {
    let width = (insn >> 12) & 0x7;
    let eew_bytes = decode_mem_eew_bytes(width)?;
    let mew = (insn >> 28) & 1;
    if mew != 0 {
        return None;
    }
    let mop = (insn >> 26) & 0x3;
    let vm = ((insn >> 25) & 1) != 0;
    let nf = (((insn >> 29) & 0x7) as usize) + 1;
    let vd_or_vs3 = ((insn >> 7) & 0x1f) as usize;
    let rs1 = ((insn >> 15) & 0x1f) as usize;
    let rs2 = ((insn >> 20) & 0x1f) as usize;

    let mode = match mop {
        0b00 => match rs2 {
            0x00 => VecMemMode::UnitStride,
            0x08 => {
                if !vm || !matches!(nf, 1 | 2 | 4 | 8) {
                    return None;
                }
                // Whole-register stores require width == 0 (vs{1,2,4,8}r.v).
                if is_store && eew_bytes != 1 {
                    return None;
                }
                VecMemMode::WholeReg { nreg: nf }
            }
            0x0b => {
                if !vm || nf != 1 || eew_bytes != 1 {
                    return None;
                }
                VecMemMode::Mask
            }
            0x10 if !is_store => VecMemMode::FaultOnlyFirst,
            _ => return None,
        },
        0b01 => VecMemMode::IndexedUnordered,
        0b10 => VecMemMode::Strided,
        0b11 => VecMemMode::IndexedOrdered,
        _ => unreachable!(),
    };

    Some(RvvInsn::Mem(VecMemInsn {
        is_store,
        mode,
        eew_bytes,
        nf,
        vm,
        vd_or_vs3,
        rs1,
        rs2,
    }))
}

fn decode_op_v(insn: u32, cfg: &RiscvCfg) -> Option<RvvInsn> {
    let funct3 = (insn >> 12) & 0x7;
    let rd = ((insn >> 7) & 0x1f) as usize;
    let rs1 = ((insn >> 15) & 0x1f) as usize;
    let rs2 = ((insn >> 20) & 0x1f) as usize;

    if funct3 == 0b111 {
        let top2 = (insn >> 30) & 0x3;
        if (insn >> 31) == 0 {
            let zimm = ((insn >> 20) & 0x7ff) as u64;
            return Some(RvvInsn::Cfg(VecCfgInsn::Vsetvli { rd, rs1, zimm }));
        }
        if top2 == 0b11 {
            let zimm = ((insn >> 20) & 0x3ff) as u64;
            return Some(RvvInsn::Cfg(VecCfgInsn::Vsetivli {
                rd,
                uimm: rs1 as u64,
                zimm,
            }));
        }
        if (insn >> 25) == 0b100_0000 {
            return Some(RvvInsn::Cfg(VecCfgInsn::Vsetvl { rd, rs1, rs2 }));
        }
        return None;
    }

    let funct6 = (insn >> 26) & 0x3f;
    let vm = ((insn >> 25) & 1) != 0;
    let (kind, writes_gpr, writes_fpr, requires_zvbb) =
        classify_op(funct3, funct6, vm, rs2, rs1)?;

    if requires_zvbb && !cfg.ext_zvbb {
        return None;
    }

    Some(RvvInsn::Op(VecOpInsn {
        kind,
        funct6,
        funct3,
        vm,
        vs2: rs2,
        rs1,
        vd: rd,
        writes_gpr,
        writes_fpr,
        requires_zvbb,
    }))
}

fn classify_op(
    funct3: u32,
    funct6: u32,
    vm: bool,
    vs2: usize,
    rs1: usize,
) -> Option<(VecOpKind, bool, bool, bool)> {
    match funct3 {
        // OPIVV
        0b000 => match funct6 {
            0x00
            | 0x02
            | 0x04..=0x07
            | 0x09..=0x0b
            | 0x11
            | 0x13
            | 0x18..=0x1d
            | 0x20..=0x23
            | 0x25
            | 0x27..=0x2f => Some((VecOpKind::Int, false, false, false)),
            0x10 | 0x12 if !vm => Some((VecOpKind::Int, false, false, false)),
            0x17 if !vm || vs2 == 0 => {
                Some((VecOpKind::Int, false, false, false))
            }
            0x01 | 0x14 | 0x15 | 0x35 => {
                Some((VecOpKind::Int, false, false, true))
            }
            0x0c | 0x0e | 0x30 | 0x31 => {
                Some((VecOpKind::MaskPerm, false, false, false))
            }
            _ => None,
        },
        // OPIVI
        0b011 => match funct6 {
            0x00
            | 0x03
            | 0x09..=0x0b
            | 0x11
            | 0x18..=0x19
            | 0x1c..=0x1f
            | 0x20..=0x21
            | 0x25
            | 0x28..=0x2f => Some((VecOpKind::Int, false, false, false)),
            0x10 if !vm => Some((VecOpKind::Int, false, false, false)),
            0x17 if !vm || vs2 == 0 => {
                Some((VecOpKind::Int, false, false, false))
            }
            0x27 if vm && matches!(rs1, 0 | 1 | 3 | 7) => {
                Some((VecOpKind::MaskPerm, false, false, false))
            }
            0x0c | 0x0e | 0x0f => {
                Some((VecOpKind::MaskPerm, false, false, false))
            }
            0x14 | 0x15 | 0x35 => Some((VecOpKind::Int, false, false, true)),
            _ => None,
        },
        // OPIVX
        0b100 => match funct6 {
            0x00
            | 0x02..=0x07
            | 0x09..=0x0b
            | 0x11
            | 0x13
            | 0x18..=0x23
            | 0x25
            | 0x27..=0x2f => Some((VecOpKind::Int, false, false, false)),
            0x10 | 0x12 if !vm => Some((VecOpKind::Int, false, false, false)),
            0x17 if !vm || vs2 == 0 => {
                Some((VecOpKind::Int, false, false, false))
            }
            0x01 | 0x14 | 0x15 | 0x35 => {
                Some((VecOpKind::Int, false, false, true))
            }
            0x0c | 0x0e | 0x0f => {
                Some((VecOpKind::MaskPerm, false, false, false))
            }
            _ => None,
        },
        // OPMVV
        0b010 => match funct6 {
            0x00..=0x07 => Some((VecOpKind::MaskPerm, false, false, false)),
            0x08..=0x0b
            | 0x20..=0x27
            | 0x29
            | 0x2b
            | 0x2d
            | 0x2f
            | 0x30..=0x38
            | 0x3a..=0x3d
            | 0x3f => Some((VecOpKind::Int, false, false, false)),
            0x10 => match rs1 {
                0x00 if vm => Some((VecOpKind::MaskPerm, true, false, false)),
                0x10 | 0x11 => Some((VecOpKind::MaskPerm, true, false, false)),
                _ => None,
            },
            0x12 => match rs1 {
                0x02..=0x07 => Some((VecOpKind::Int, false, false, false)),
                0x08..=0x0a | 0x0c..=0x0e => {
                    Some((VecOpKind::Int, false, false, true))
                }
                _ => None,
            },
            0x14 => match rs1 {
                0x01..=0x03 | 0x10 => {
                    Some((VecOpKind::MaskPerm, false, false, false))
                }
                0x11 if vs2 == 0 => {
                    Some((VecOpKind::MaskPerm, false, false, false))
                }
                _ => None,
            },
            0x17 if vm => Some((VecOpKind::MaskPerm, false, false, false)),
            0x18..=0x1f if vm => {
                Some((VecOpKind::MaskPerm, false, false, false))
            }
            _ => None,
        },
        // OPMVX
        0b110 => match funct6 {
            0x08..=0x0b
            | 0x20..=0x27
            | 0x29
            | 0x2b
            | 0x2d
            | 0x2f
            | 0x30..=0x38
            | 0x3a..=0x3f => Some((VecOpKind::Int, false, false, false)),
            0x0e | 0x0f => Some((VecOpKind::MaskPerm, false, false, false)),
            0x10 if vm && vs2 == 0 => {
                Some((VecOpKind::MaskPerm, false, false, false))
            }
            _ => None,
        },
        // OPFVV
        0b001 => match funct6 {
            0x00..=0x0a
            | 0x18..=0x19
            | 0x1b..=0x1c
            | 0x20
            | 0x24
            | 0x28..=0x34
            | 0x36
            | 0x38
            | 0x3c..=0x3f => Some((VecOpKind::Float, false, false, false)),
            0x10 if vm && rs1 == 0 => {
                Some((VecOpKind::MaskPerm, false, true, false))
            }
            0x12 if matches!(
                rs1,
                0..=3 | 6..=12 | 14..=23
            ) =>
            {
                Some((VecOpKind::Float, false, false, false))
            }
            0x13 if matches!(rs1, 0 | 4 | 5 | 16) => {
                Some((VecOpKind::Float, false, false, false))
            }
            _ => None,
        },
        // OPFVF
        0b101 => match funct6 {
            0x00
            | 0x02
            | 0x04
            | 0x06
            | 0x08..=0x0a
            | 0x18..=0x19
            | 0x1b..=0x1d
            | 0x1f..=0x21
            | 0x24
            | 0x27..=0x30
            | 0x32
            | 0x34
            | 0x36
            | 0x38
            | 0x3c..=0x3f => Some((VecOpKind::Float, false, false, false)),
            0x0e | 0x0f => Some((VecOpKind::MaskPerm, false, false, false)),
            0x10 if vm && vs2 == 0 => {
                Some((VecOpKind::MaskPerm, false, false, false))
            }
            0x17 if !vm || vs2 == 0 => {
                Some((VecOpKind::Float, false, false, false))
            }
            _ => None,
        },
        _ => None,
    }
}
