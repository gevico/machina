use super::ext::{MisaExt, RiscvCfg};

pub const THEAD_VENDOR_ID: u64 = 0x5b7;
pub const THEAD_C908_MARCHID: u64 = 0x8d143000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RiscvVendor {
    Generic,
    Thead,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RiscvCpuModel {
    GenericRv64,
    TheadC908,
    Rva22,
    Rva23,
    MaxRv64,
}

#[derive(Clone, Copy, Debug)]
pub struct RiscvCpuProfile {
    pub name: &'static str,
    pub vendor: RiscvVendor,
    pub misa: MisaExt,
    pub cfg: RiscvCfg,
    pub mvendorid: u64,
    pub marchid: u64,
    pub max_satp_mode: u64,
}

impl RiscvCpuProfile {
    pub const fn generic_rv64() -> Self {
        Self {
            name: "rv64",
            vendor: RiscvVendor::Generic,
            misa: RiscvCfg::RV64GC.misa,
            cfg: RiscvCfg::RV64GC,
            mvendorid: 0,
            marchid: 0,
            max_satp_mode: 8,
        }
    }

    pub const fn thead_c908() -> Self {
        Self {
            name: "thead-c908",
            vendor: RiscvVendor::Thead,
            misa: MisaExt::from_bits_truncate(
                MisaExt::I.bits()
                    | MisaExt::M.bits()
                    | MisaExt::A.bits()
                    | MisaExt::F.bits()
                    | MisaExt::D.bits()
                    | MisaExt::C.bits()
                    | MisaExt::S.bits()
                    | MisaExt::U.bits(),
            ),
            cfg: RiscvCfg::THEAD_C908,
            mvendorid: THEAD_VENDOR_ID,
            marchid: THEAD_C908_MARCHID,
            max_satp_mode: 9,
        }
    }

    pub const fn rva22() -> Self {
        Self {
            name: "rva22s64",
            vendor: RiscvVendor::Generic,
            misa: RiscvCfg::RVA22U64.misa,
            cfg: RiscvCfg::RVA22U64,
            mvendorid: 0,
            marchid: 0,
            max_satp_mode: 9,
        }
    }

    pub const fn rva23() -> Self {
        Self {
            name: "rva23s64",
            vendor: RiscvVendor::Generic,
            misa: RiscvCfg::RVA23U64.misa,
            cfg: RiscvCfg::RVA23U64,
            mvendorid: 0,
            marchid: 0,
            max_satp_mode: 9,
        }
    }

    pub const fn max_rv64() -> Self {
        Self {
            name: "max-rv64",
            vendor: RiscvVendor::Generic,
            misa: RiscvCfg::MAX_RV64.misa,
            cfg: RiscvCfg::MAX_RV64,
            mvendorid: 0,
            marchid: 0,
            max_satp_mode: 10,
        }
    }
}

impl RiscvCpuModel {
    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "rv64" | "generic" | "generic-rv64" | "rv64gc" => {
                Some(Self::GenericRv64)
            }
            "c908" | "thead-c908" | "thead,c908" => Some(Self::TheadC908),
            "rva22" | "rva22s64" | "rva22u64" => Some(Self::Rva22),
            "rva23" | "rva23s64" | "rva23u64" => Some(Self::Rva23),
            "max" | "max-rv64" => Some(Self::MaxRv64),
            _ => None,
        }
    }

    pub const fn profile(self) -> RiscvCpuProfile {
        match self {
            Self::GenericRv64 => RiscvCpuProfile::generic_rv64(),
            Self::TheadC908 => RiscvCpuProfile::thead_c908(),
            Self::Rva22 => RiscvCpuProfile::rva22(),
            Self::Rva23 => RiscvCpuProfile::rva23(),
            Self::MaxRv64 => RiscvCpuProfile::max_rv64(),
        }
    }
}
