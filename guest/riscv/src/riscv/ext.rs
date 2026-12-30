//! RISC-V ISA extension configuration.
//!
//! Provides MISA-style letter-extension bitmask (`MisaExt`)
//! and a per-CPU configuration struct (`RiscvCfg`) that
//! mirrors QEMU's `RISCVCPUConfig`.
//!
//! Reference: ~/qemu/target/riscv/cpu_cfg.h,
//!            ~/qemu/target/riscv/cpu_cfg_fields.h.inc

// ── MISA letter-extension bitmask ──────────────────

/// Bitmask of single-letter RISC-V extensions (MISA
/// bits).  Bit N = extension whose letter is 'A' + N.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MisaExt(u32);

#[allow(non_upper_case_globals)]
impl MisaExt {
    pub const EMPTY: Self = Self(0);
    pub const A: Self = Self(1 << 0);
    pub const B: Self = Self(1 << (b'B' - b'A'));
    pub const C: Self = Self(1 << (b'C' - b'A'));
    pub const D: Self = Self(1 << (b'D' - b'A'));
    pub const F: Self = Self(1 << (b'F' - b'A'));
    pub const H: Self = Self(1 << (b'H' - b'A'));
    pub const I: Self = Self(1 << (b'I' - b'A'));
    pub const M: Self = Self(1 << (b'M' - b'A'));
    pub const S: Self = Self(1 << (b'S' - b'A'));
    pub const U: Self = Self(1 << (b'U' - b'A'));
    pub const V: Self = Self(1 << (b'V' - b'A'));

    /// G = IMAFD (general-purpose).
    pub const G: Self =
        Self(Self::I.0 | Self::M.0 | Self::A.0 | Self::F.0 | Self::D.0);

    #[inline]
    pub const fn bits(self) -> u32 {
        self.0
    }
    #[inline]
    pub const fn from_bits_truncate(bits: u32) -> Self {
        Self(bits & ((1 << 26) - 1))
    }
    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }
    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }
}

// ── Extension configuration ────────────────────────

/// Per-CPU RISC-V extension configuration.
///
/// `misa` covers single-letter extensions; boolean
/// fields cover Z/S/X-extensions.
#[derive(Clone, Copy, Debug)]
pub struct RiscvCfg {
    pub misa: MisaExt,

    // ── Zicsr / Zifencei ──────────────────────────
    pub ext_zicsr: bool,
    pub ext_zifencei: bool,

    // ── Zicntr (counters) ─────────────────────────
    pub ext_zicntr: bool,

    // ── Zicc* (cache coherence) ───────────────────
    /// Instruction-Cache Coherence for Instruction
    /// Data: stores to code pages automatically
    /// invalidate I-cache (no FENCE.I required).
    pub ext_ziccid: bool,
    /// I-cache Coherence for Instruction Fetches.
    pub ext_ziccif: bool,
    /// Load-Store-Modify coherence.
    pub ext_zicclsm: bool,
    /// AMO Alignment.
    pub ext_ziccamoa: bool,

    // ── Zicbo* (cache-block operations) ───────────
    pub ext_zicbom: bool,
    pub ext_zicbop: bool,
    pub ext_zicboz: bool,

    // ── Scalar / compressed / atomic extensions ───
    pub ext_zicond: bool,
    pub ext_zcb: bool,
    pub ext_zimop: bool,
    pub ext_zcmop: bool,
    pub ext_zawrs: bool,
    pub ext_zacas: bool,
    pub ext_zabha: bool,

    // ── Bit manipulation ──────────────────────────
    pub ext_zba: bool,
    pub ext_zbb: bool,
    pub ext_zbc: bool,
    pub ext_zbs: bool,
    pub ext_zbkb: bool,
    pub ext_zbkc: bool,
    pub ext_zbkx: bool,

    // ── Scalar cryptography ───────────────────────
    pub ext_zknd: bool,
    pub ext_zkne: bool,
    pub ext_zknh: bool,
    pub ext_zksed: bool,
    pub ext_zksh: bool,
    pub ext_zkr: bool,

    // ── FP extensions ─────────────────────────────
    pub ext_zfh: bool,
    pub ext_zfhmin: bool,
    pub ext_zfa: bool,
    pub ext_zfbfmin: bool,

    // ── Vector extensions ─────────────────────────
    pub ext_zve32x: bool,
    pub ext_zve64x: bool,
    pub ext_zve64f: bool,
    pub ext_zve64d: bool,
    pub ext_v: bool,
    pub ext_zvfhmin: bool,
    pub ext_zvbb: bool,
    pub ext_zvkt: bool,
    pub vlen: u16,
    pub elen: u16,

    // ── Supervisor & machine extensions ───────────
    pub ext_svpbmt: bool,
    pub ext_ssvnapot: bool,
    pub ext_svade: bool,
    pub ext_svadu: bool,
    pub ext_svinval: bool,
    pub ext_sv57: bool,
    pub ext_sstc: bool,
    pub ext_smepmp: bool,
    pub ext_smstateen: bool,
    pub ext_sscofpmf: bool,
    pub ext_smaia: bool,
    pub ext_ssaia: bool,

    // ── Vendor extensions ─────────────────────────
    pub ext_xtheadba: bool,
    pub ext_xtheadbb: bool,
    pub ext_xtheadbs: bool,
    pub ext_xtheadcmo: bool,
    pub ext_xtheadcondmov: bool,
    pub ext_xtheadfmv: bool,
    pub ext_xtheadfmemidx: bool,
    pub ext_xtheadmac: bool,
    pub ext_xtheadmaee: bool,
    pub ext_xtheadmemidx: bool,
    pub ext_xtheadmempair: bool,
    pub ext_xtheadsync: bool,
}

/// Declarative entry mapping a multi-letter extension name to its
/// enable predicate on [`RiscvCfg`].
pub struct IsaExtEntry {
    pub name: &'static str,
    pub enabled: fn(&RiscvCfg) -> bool,
}

/// Canonical ordered table of multi-letter RISC-V extensions.
pub const ISA_EXT_TABLE: &[IsaExtEntry] = &[
    IsaExtEntry {
        name: "zicsr",
        enabled: |c| c.ext_zicsr,
    },
    IsaExtEntry {
        name: "zifencei",
        enabled: |c| c.ext_zifencei,
    },
    IsaExtEntry {
        name: "zicntr",
        enabled: |c| c.ext_zicntr,
    },
    IsaExtEntry {
        name: "zicbom",
        enabled: |c| c.ext_zicbom,
    },
    IsaExtEntry {
        name: "zicbop",
        enabled: |c| c.ext_zicbop,
    },
    IsaExtEntry {
        name: "zicboz",
        enabled: |c| c.ext_zicboz,
    },
    IsaExtEntry {
        name: "ziccamoa",
        enabled: |c| c.ext_ziccamoa,
    },
    IsaExtEntry {
        name: "ziccif",
        enabled: |c| c.ext_ziccif,
    },
    IsaExtEntry {
        name: "zicclsm",
        enabled: |c| c.ext_zicclsm,
    },
    IsaExtEntry {
        name: "ziccid",
        enabled: |c| c.ext_ziccid,
    },
    IsaExtEntry {
        name: "zicond",
        enabled: |c| c.ext_zicond,
    },
    IsaExtEntry {
        name: "zimop",
        enabled: |c| c.ext_zimop,
    },
    IsaExtEntry {
        name: "zcmop",
        enabled: |c| c.ext_zcmop,
    },
    IsaExtEntry {
        name: "zcb",
        enabled: |c| c.ext_zcb,
    },
    IsaExtEntry {
        name: "zawrs",
        enabled: |c| c.ext_zawrs,
    },
    IsaExtEntry {
        name: "zacas",
        enabled: |c| c.ext_zacas,
    },
    IsaExtEntry {
        name: "zabha",
        enabled: |c| c.ext_zabha,
    },
    IsaExtEntry {
        name: "zfa",
        enabled: |c| c.ext_zfa,
    },
    IsaExtEntry {
        name: "zfh",
        enabled: |c| c.ext_zfh,
    },
    IsaExtEntry {
        name: "zfhmin",
        enabled: |c| c.ext_zfhmin && !c.ext_zfh,
    },
    IsaExtEntry {
        name: "zfbfmin",
        enabled: |c| c.ext_zfbfmin,
    },
    IsaExtEntry {
        name: "zba",
        enabled: |c| c.ext_zba,
    },
    IsaExtEntry {
        name: "zbb",
        enabled: |c| c.ext_zbb,
    },
    IsaExtEntry {
        name: "zbc",
        enabled: |c| c.ext_zbc,
    },
    IsaExtEntry {
        name: "zbs",
        enabled: |c| c.ext_zbs,
    },
    IsaExtEntry {
        name: "zbkb",
        enabled: |c| c.ext_zbkb,
    },
    IsaExtEntry {
        name: "zbkc",
        enabled: |c| c.ext_zbkc,
    },
    IsaExtEntry {
        name: "zbkx",
        enabled: |c| c.ext_zbkx,
    },
    IsaExtEntry {
        name: "zknd",
        enabled: |c| c.ext_zknd,
    },
    IsaExtEntry {
        name: "zkne",
        enabled: |c| c.ext_zkne,
    },
    IsaExtEntry {
        name: "zknh",
        enabled: |c| c.ext_zknh,
    },
    IsaExtEntry {
        name: "zksed",
        enabled: |c| c.ext_zksed,
    },
    IsaExtEntry {
        name: "zksh",
        enabled: |c| c.ext_zksh,
    },
    IsaExtEntry {
        name: "zkr",
        enabled: |c| c.ext_zkr,
    },
    IsaExtEntry {
        name: "zve32x",
        enabled: |c| c.ext_zve32x,
    },
    IsaExtEntry {
        name: "zve64x",
        enabled: |c| c.ext_zve64x,
    },
    IsaExtEntry {
        name: "zve64f",
        enabled: |c| c.ext_zve64f,
    },
    IsaExtEntry {
        name: "zve64d",
        enabled: |c| c.ext_zve64d,
    },
    IsaExtEntry {
        name: "zvfhmin",
        enabled: |c| c.ext_zvfhmin,
    },
    IsaExtEntry {
        name: "zvbb",
        enabled: |c| c.ext_zvbb,
    },
    IsaExtEntry {
        name: "zvkt",
        enabled: |c| c.ext_zvkt,
    },
    IsaExtEntry {
        name: "smepmp",
        enabled: |c| c.ext_smepmp,
    },
    IsaExtEntry {
        name: "smstateen",
        enabled: |c| c.ext_smstateen,
    },
    IsaExtEntry {
        name: "smaia",
        enabled: |c| c.ext_smaia,
    },
    IsaExtEntry {
        name: "ssaia",
        enabled: |c| c.ext_ssaia,
    },
    IsaExtEntry {
        name: "sscofpmf",
        enabled: |c| c.ext_sscofpmf,
    },
    IsaExtEntry {
        name: "sstc",
        enabled: |c| c.ext_sstc,
    },
    IsaExtEntry {
        name: "ssvnapot",
        enabled: |c| c.ext_ssvnapot,
    },
    IsaExtEntry {
        name: "svade",
        enabled: |c| c.ext_svade,
    },
    IsaExtEntry {
        name: "svadu",
        enabled: |c| c.ext_svadu,
    },
    IsaExtEntry {
        name: "svinval",
        enabled: |c| c.ext_svinval,
    },
    IsaExtEntry {
        name: "svpbmt",
        enabled: |c| c.ext_svpbmt,
    },
    IsaExtEntry {
        name: "xtheadba",
        enabled: |c| c.ext_xtheadba,
    },
    IsaExtEntry {
        name: "xtheadbb",
        enabled: |c| c.ext_xtheadbb,
    },
    IsaExtEntry {
        name: "xtheadbs",
        enabled: |c| c.ext_xtheadbs,
    },
    IsaExtEntry {
        name: "xtheadcmo",
        enabled: |c| c.ext_xtheadcmo,
    },
    IsaExtEntry {
        name: "xtheadcondmov",
        enabled: |c| c.ext_xtheadcondmov,
    },
    IsaExtEntry {
        name: "xtheadfmv",
        enabled: |c| c.ext_xtheadfmv,
    },
    IsaExtEntry {
        name: "xtheadfmemidx",
        enabled: |c| c.ext_xtheadfmemidx,
    },
    IsaExtEntry {
        name: "xtheadmac",
        enabled: |c| c.ext_xtheadmac,
    },
    IsaExtEntry {
        name: "xtheadmaee",
        enabled: |c| c.ext_xtheadmaee,
    },
    IsaExtEntry {
        name: "xtheadmemidx",
        enabled: |c| c.ext_xtheadmemidx,
    },
    IsaExtEntry {
        name: "xtheadmempair",
        enabled: |c| c.ext_xtheadmempair,
    },
    IsaExtEntry {
        name: "xtheadsync",
        enabled: |c| c.ext_xtheadsync,
    },
];

// ── Predefined profiles ────────────────────────────

impl RiscvCfg {
    /// Minimal RV64I-only profile with all optional extensions disabled.
    pub const RV64I_MIN: Self = Self {
        misa: MisaExt::I,
        ext_zicsr: false,
        ext_zifencei: false,
        ext_zicntr: false,
        ext_ziccid: false,
        ext_ziccif: false,
        ext_zicclsm: false,
        ext_ziccamoa: false,
        ext_zicbom: false,
        ext_zicbop: false,
        ext_zicboz: false,
        ext_zicond: false,
        ext_zcb: false,
        ext_zimop: false,
        ext_zcmop: false,
        ext_zawrs: false,
        ext_zacas: false,
        ext_zabha: false,
        ext_zba: false,
        ext_zbb: false,
        ext_zbc: false,
        ext_zbs: false,
        ext_zbkb: false,
        ext_zbkc: false,
        ext_zbkx: false,
        ext_zknd: false,
        ext_zkne: false,
        ext_zknh: false,
        ext_zksed: false,
        ext_zksh: false,
        ext_zkr: false,
        ext_zfh: false,
        ext_zfhmin: false,
        ext_zfa: false,
        ext_zfbfmin: false,
        ext_zve32x: false,
        ext_zve64x: false,
        ext_zve64f: false,
        ext_zve64d: false,
        ext_v: false,
        ext_zvfhmin: false,
        ext_zvbb: false,
        ext_zvkt: false,
        vlen: 128,
        elen: 64,
        ext_svpbmt: false,
        ext_ssvnapot: false,
        ext_svade: false,
        ext_svadu: false,
        ext_svinval: false,
        ext_sv57: false,
        ext_sstc: false,
        ext_smepmp: false,
        ext_smstateen: false,
        ext_sscofpmf: false,
        ext_smaia: false,
        ext_ssaia: false,
        ext_xtheadba: false,
        ext_xtheadbb: false,
        ext_xtheadbs: false,
        ext_xtheadcmo: false,
        ext_xtheadcondmov: false,
        ext_xtheadfmv: false,
        ext_xtheadfmemidx: false,
        ext_xtheadmac: false,
        ext_xtheadmaee: false,
        ext_xtheadmemidx: false,
        ext_xtheadmempair: false,
        ext_xtheadsync: false,
    };

    /// RV64GC base profile: RV64IMAFDC + mandatory
    /// Z-extensions implied by priv spec 1.11+.
    pub const RV64GC: Self = Self {
        misa: MisaExt::from_bits_truncate(
            MisaExt::I.0
                | MisaExt::M.0
                | MisaExt::A.0
                | MisaExt::F.0
                | MisaExt::D.0
                | MisaExt::C.0
                | MisaExt::S.0
                | MisaExt::U.0,
        ),
        ext_zicsr: true,
        ext_zifencei: true,
        ext_zicntr: true,
        // Zicc*: implied by priv 1.11.
        ext_ziccid: true,
        ext_ziccif: true,
        ext_zicclsm: true,
        ext_ziccamoa: true,
        // Zicbo*: off by default.
        ext_zicbom: false,
        ext_zicbop: false,
        ext_zicboz: false,
        // Scalar / compressed / atomic extensions.
        ext_zicond: false,
        ext_zcb: false,
        ext_zimop: false,
        ext_zcmop: false,
        ext_zawrs: false,
        ext_zacas: false,
        ext_zabha: false,
        // Bit manipulation: on by default.
        ext_zba: true,
        ext_zbb: true,
        ext_zbc: true,
        ext_zbs: true,
        ext_zbkb: true,
        ext_zbkc: false,
        ext_zbkx: true,
        // Scalar crypto: off by default.
        ext_zknd: false,
        ext_zkne: false,
        ext_zknh: false,
        ext_zksed: false,
        ext_zksh: false,
        ext_zkr: false,
        // FP extensions.
        ext_zfh: true,
        ext_zfhmin: false,
        ext_zfa: false,
        ext_zfbfmin: false,
        // Vector extensions.
        ext_zve32x: false,
        ext_zve64x: false,
        ext_zve64f: false,
        ext_zve64d: false,
        ext_v: false,
        ext_zvfhmin: false,
        ext_zvbb: false,
        ext_zvkt: false,
        vlen: 128,
        elen: 64,
        // Supervisor & machine extensions.
        ext_svpbmt: false,
        ext_ssvnapot: false,
        ext_svade: false,
        ext_svadu: true,
        ext_svinval: false,
        ext_sv57: false,
        ext_sstc: false,
        ext_smepmp: false,
        ext_smstateen: false,
        ext_sscofpmf: false,
        ext_smaia: false,
        ext_ssaia: false,
        // Vendor extensions.
        ext_xtheadba: false,
        ext_xtheadbb: false,
        ext_xtheadbs: false,
        ext_xtheadcmo: false,
        ext_xtheadcondmov: false,
        ext_xtheadfmv: false,
        ext_xtheadfmemidx: false,
        ext_xtheadmac: false,
        ext_xtheadmaee: false,
        ext_xtheadmemidx: false,
        ext_xtheadmempair: false,
        ext_xtheadsync: false,
    };

    /// RVA22U64/S64 application processor profile.
    pub const RVA22U64: Self = Self {
        ext_zicbom: true,
        ext_zicbop: true,
        ext_zicboz: true,
        ext_zba: true,
        ext_zbb: true,
        ext_zbs: true,
        ext_zfhmin: true,
        ext_zfh: false,
        ext_svpbmt: true,
        ext_ssvnapot: true,
        ext_svade: true,
        ext_svadu: true,
        ext_svinval: true,
        ext_sstc: true,
        ext_smstateen: true,
        ext_sscofpmf: true,
        ..Self::RV64GC
    };

    /// RVA23U64-style profile: RVA22 + full RVV 1.0 + Zvbb + Zvkt + Zvfhmin
    /// + Zicond + Zcb + Zfa + Zfhmin + Zimop/Zcmop + Zawrs.
    pub const RVA23U64: Self = Self {
        misa: MisaExt::from_bits_truncate(
            MisaExt::I.0
                | MisaExt::M.0
                | MisaExt::A.0
                | MisaExt::F.0
                | MisaExt::D.0
                | MisaExt::C.0
                | MisaExt::B.0
                | MisaExt::V.0
                | MisaExt::S.0
                | MisaExt::U.0,
        ),
        ext_zicond: true,
        ext_zcb: true,
        ext_zimop: true,
        ext_zcmop: true,
        ext_zawrs: true,
        ext_zfa: true,
        ext_zfhmin: true,
        ext_zve32x: true,
        ext_zve64x: true,
        ext_zve64f: true,
        ext_zve64d: true,
        ext_v: true,
        ext_zvfhmin: true,
        ext_zvbb: true,
        ext_zvkt: true,
        vlen: 128,
        elen: 64,
        ..Self::RVA22U64
    };

    /// Maximum RV64 profile with all implemented standard extensions.
    pub const MAX_RV64: Self = Self {
        misa: MisaExt::from_bits_truncate(
            MisaExt::I.0
                | MisaExt::M.0
                | MisaExt::A.0
                | MisaExt::F.0
                | MisaExt::D.0
                | MisaExt::C.0
                | MisaExt::B.0
                | MisaExt::V.0
                | MisaExt::S.0
                | MisaExt::U.0,
        ),
        ext_zicbom: true,
        ext_zicbop: true,
        ext_zicboz: true,
        ext_zicond: true,
        ext_zcb: true,
        ext_zimop: true,
        ext_zcmop: true,
        ext_zawrs: true,
        ext_zacas: true,
        ext_zabha: true,
        ext_zba: true,
        ext_zbb: true,
        ext_zbc: true,
        ext_zbs: true,
        ext_zbkb: true,
        ext_zbkc: true,
        ext_zbkx: true,
        ext_zknd: true,
        ext_zkne: true,
        ext_zknh: true,
        ext_zksed: true,
        ext_zksh: true,
        ext_zkr: true,
        ext_zfh: true,
        ext_zfhmin: true,
        ext_zfa: true,
        ext_zfbfmin: true,
        ext_zve32x: true,
        ext_zve64x: true,
        ext_zve64f: true,
        ext_zve64d: true,
        ext_v: true,
        ext_zvfhmin: true,
        ext_zvbb: true,
        ext_zvkt: true,
        vlen: 128,
        elen: 64,
        ext_svpbmt: true,
        ext_ssvnapot: true,
        ext_svade: true,
        ext_svadu: true,
        ext_svinval: true,
        ext_sv57: true,
        ext_sstc: true,
        ext_smepmp: true,
        ext_smstateen: true,
        ext_sscofpmf: true,
        ext_smaia: true,
        ext_ssaia: true,
        ..Self::RV64GC
    };

    /// T-HEAD C908 profile used by the Kendryte K230 SDK board.
    pub const THEAD_C908: Self = Self {
        ext_zicbom: true,
        ext_zicboz: true,
        ext_zba: true,
        ext_zbb: true,
        ext_zbc: true,
        ext_zbs: true,
        ext_svpbmt: true,
        ext_ssvnapot: true,
        ext_svinval: true,
        ext_sstc: true,
        ext_smepmp: true,
        ext_sscofpmf: true,
        ext_xtheadba: true,
        ext_xtheadbb: true,
        ext_xtheadbs: true,
        ext_xtheadcmo: true,
        ext_xtheadcondmov: true,
        ext_xtheadfmv: true,
        ext_xtheadfmemidx: true,
        ext_xtheadmac: true,
        ext_xtheadmaee: true,
        ext_xtheadmemidx: true,
        ext_xtheadmempair: true,
        ext_xtheadsync: true,
        ..Self::RV64GC
    };

    /// RV64GC + all bit-manipulation extensions.
    pub const RV64GC_ZB: Self = Self {
        ext_zba: true,
        ext_zbb: true,
        ext_zbc: true,
        ext_zbs: true,
        ..Self::RV64GC
    };

    /// Old alias for compatibility.
    pub const RV64IMAFDC: Self = Self::RV64GC;

    /// Whether any standard RISC-V vector extension is enabled.
    #[inline]
    pub const fn has_vector(&self) -> bool {
        self.ext_v || self.ext_zve32x || self.ext_zve64x
    }

    /// Whether 32-bit vector floating-point operations are supported.
    #[inline]
    pub const fn has_vec_fp32(&self) -> bool {
        self.ext_v || self.ext_zve64f
    }

    /// Whether 64-bit vector floating-point operations are supported.
    #[inline]
    pub const fn has_vec_fp64(&self) -> bool {
        self.ext_v || self.ext_zve64d
    }

    /// Effective vector register width in bits (clamped to supported range).
    #[inline]
    pub const fn effective_vlen(&self) -> usize {
        if self.vlen >= 256 {
            256
        } else {
            128
        }
    }

    /// Effective maximum vector element width in bits (32 or 64).
    #[inline]
    pub const fn effective_elen(&self) -> usize {
        if self.ext_v || self.ext_zve64x || self.elen >= 64 {
            64
        } else {
            32
        }
    }

    /// Build the canonical RISC-V ISA string from `misa` and
    /// [`ISA_EXT_TABLE`].
    pub fn isa_string(&self) -> String {
        let mut s = String::from("rv64");
        let letters = [
            (MisaExt::I, 'i'),
            (MisaExt::M, 'm'),
            (MisaExt::A, 'a'),
            (MisaExt::F, 'f'),
            (MisaExt::D, 'd'),
            (MisaExt::C, 'c'),
            (MisaExt::B, 'b'),
            (MisaExt::V, 'v'),
            (MisaExt::H, 'h'),
        ];
        for (bit, ch) in letters {
            if self.misa.contains(bit) {
                s.push(ch);
            }
        }
        for entry in ISA_EXT_TABLE {
            if (entry.enabled)(self) {
                s.push('_');
                s.push_str(entry.name);
            }
        }
        s
    }
}

impl Default for RiscvCfg {
    fn default() -> Self {
        Self::RV64GC
    }
}
