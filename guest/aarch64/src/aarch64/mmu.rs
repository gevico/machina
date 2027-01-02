//! VMSAv8-64 4-level page table walker and SoftMMU fast TLB cache for AArch64.
//!
//! Supports 4 KiB, 16 KiB, and 64 KiB translation granules, `TTBR0_EL1` /
//! `TTBR1_EL1` split via `TCR_EL1.T0SZ` and `T1SZ`, L1/L2 block descriptors,
//! L3 page descriptors, and EL0/EL1 read/write/execute permission checks.

use std::mem::offset_of;

use super::exception::{
    FSC_ACCESS_FLAG_L1, FSC_ACCESS_FLAG_L2, FSC_ACCESS_FLAG_L3,
    FSC_PERMISSION_L1, FSC_PERMISSION_L2, FSC_PERMISSION_L3,
    FSC_TRANSLATION_L0, FSC_TRANSLATION_L1, FSC_TRANSLATION_L2,
    FSC_TRANSLATION_L3,
};

pub const FAST_TLB_SIZE: usize = 256;
pub const FAST_TLB_PAGE_MASK: u64 = !0xFFF;
pub const FAST_TLB_INVALID: u64 = u64::MAX;
pub const FAST_TLB_MMIO_ADDEND: u64 = 0;

/// SoftMMU fast TLB slot indexed by `(vaddr >> 12) & (FAST_TLB_SIZE - 1)`.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct FastTlbEntry {
    pub addr_read: u64,
    pub addr_write: u64,
    pub addend: u64,
    pub dirty: u64,
}

impl FastTlbEntry {
    pub const INVALID: Self = Self {
        addr_read: FAST_TLB_INVALID,
        addr_write: FAST_TLB_INVALID,
        addend: 0,
        dirty: 0,
    };
}

pub mod fast_tlb_offsets {
    use super::*;

    pub const ENTRY_SIZE: usize = std::mem::size_of::<FastTlbEntry>();
    pub const ADDR_READ: usize = offset_of!(FastTlbEntry, addr_read);
    pub const ADDR_WRITE: usize = offset_of!(FastTlbEntry, addr_write);
    pub const ADDEND: usize = offset_of!(FastTlbEntry, addend);
    pub const DIRTY: usize = offset_of!(FastTlbEntry, dirty);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessType {
    Read,
    Write,
    Execute,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TranslationResult {
    pub paddr: u64,
    pub page_size: u64,
    pub readable: bool,
    pub writable: bool,
    pub executable: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TranslationFault {
    pub fsc: u32,
    pub is_write: bool,
}

#[derive(Debug, Clone, Copy)]
struct Granule {
    page_shift: u32,
    stride: u32,
}

impl Granule {
    const G4K: Self = Self {
        page_shift: 12,
        stride: 9,
    };
    const G16K: Self = Self {
        page_shift: 14,
        stride: 11,
    };
    const G64K: Self = Self {
        page_shift: 16,
        stride: 13,
    };
}

/// Stage-1 MMU control registers sampled for one address translation.
#[derive(Clone, Copy, Debug)]
pub struct MmuRegs {
    pub sctlr_el1: u64,
    pub tcr_el1: u64,
    pub ttbr0_el1: u64,
    pub ttbr1_el1: u64,
}

/// Walk VMSAv8-64 stage 1 translation tables for `vaddr` at privilege `el`.
///
/// When `regs.sctlr_el1 & 1 == 0` (MMU disabled), performs an identity map.
pub fn translate_vaddr<F>(
    vaddr: u64,
    access: AccessType,
    el: u8,
    regs: MmuRegs,
    mut read_phys_u64: F,
) -> Result<TranslationResult, TranslationFault>
where
    F: FnMut(u64) -> Option<u64>,
{
    let sctlr_el1 = regs.sctlr_el1;
    let tcr_el1 = regs.tcr_el1;
    let ttbr0_el1 = regs.ttbr0_el1;
    let ttbr1_el1 = regs.ttbr1_el1;
    let is_write = access == AccessType::Write;
    if (sctlr_el1 & 1) == 0 {
        return Ok(TranslationResult {
            paddr: vaddr,
            page_size: 0x1000,
            readable: true,
            writable: true,
            executable: true,
        });
    }

    // Select TTBR0 (lower VA space) vs TTBR1 (upper VA space).
    let upper = (vaddr >> 55) & 1 != 0;
    let (tsz, epd, granule, ttbr) = if upper {
        let t1sz = ((tcr_el1 >> 16) & 0x3F) as u32;
        let epd1 = ((tcr_el1 >> 23) & 1) != 0;
        let tg1 = ((tcr_el1 >> 30) & 0x3) as u32;
        let gran = match tg1 {
            1 => Granule::G16K,
            3 => Granule::G64K,
            _ => Granule::G4K,
        };
        (t1sz, epd1, gran, ttbr1_el1)
    } else {
        let t0sz = (tcr_el1 & 0x3F) as u32;
        let epd0 = ((tcr_el1 >> 7) & 1) != 0;
        let tg0 = ((tcr_el1 >> 14) & 0x3) as u32;
        let gran = match tg0 {
            2 => Granule::G16K,
            1 => Granule::G64K,
            _ => Granule::G4K,
        };
        (t0sz, epd0, gran, ttbr0_el1)
    };

    if epd || !(16..=39).contains(&tsz) {
        return Err(TranslationFault {
            fsc: FSC_TRANSLATION_L0,
            is_write,
        });
    }

    let ia_bits = 64 - tsz;
    // Verify canonical address bits above ia_bits match sign bit `upper`.
    if ia_bits < 56 {
        let top_mask = ((1u64 << (56 - ia_bits)) - 1) << ia_bits;
        let expected = if upper { top_mask } else { 0 };
        if (vaddr & top_mask) != expected {
            return Err(TranslationFault {
                fsc: FSC_TRANSLATION_L0,
                is_write,
            });
        }
    }

    // Compute starting lookup level per ARMv8 VMSAv8-64 rules.
    let mut level: u32 = if ia_bits > granule.page_shift + granule.stride * 3 {
        0
    } else if ia_bits > granule.page_shift + granule.stride * 2 {
        1
    } else if ia_bits > granule.page_shift + granule.stride {
        2
    } else {
        3
    };

    let mut table_addr = ttbr & 0x0000_FFFF_FFFF_F000;
    let index_mask = (1u64 << granule.stride) - 1;
    let mut ap_table_ro = false;
    let mut ap_table_no_el0 = false;
    let mut pxn_table = false;
    let mut uxn_table = false;

    loop {
        let shift = granule.page_shift + (3 - level) * granule.stride;
        let idx = (vaddr >> shift) & index_mask;
        let desc_addr = table_addr + idx * 8;
        let Some(desc) = read_phys_u64(desc_addr) else {
            return Err(TranslationFault {
                fsc: translation_fsc(level),
                is_write,
            });
        };

        // Bit 0 == 0 => invalid descriptor.
        if (desc & 1) == 0 {
            return Err(TranslationFault {
                fsc: translation_fsc(level),
                is_write,
            });
        }

        let is_table_or_page = (desc & 2) != 0;
        if level < 3 && is_table_or_page {
            // Table descriptor pointing to next level.
            if (desc & (1 << 59)) != 0 {
                pxn_table = true;
            }
            if (desc & (1 << 60)) != 0 {
                uxn_table = true;
            }
            if (desc & (1 << 61)) != 0 {
                ap_table_no_el0 = true;
            }
            if (desc & (1 << 62)) != 0 {
                ap_table_ro = true;
            }
            let addr_mask =
                0x0000_FFFF_FFFF_FFFF & !((1u64 << granule.page_shift) - 1);
            table_addr = desc & addr_mask;
            level += 1;
            continue;
        }

        // Level 3 requires bit 1 == 1 for a valid page descriptor.
        if level == 3 && !is_table_or_page {
            return Err(TranslationFault {
                fsc: FSC_TRANSLATION_L3,
                is_write,
            });
        }

        // Check Access Flag (bit 10).
        if (desc & (1 << 10)) == 0 {
            return Err(TranslationFault {
                fsc: access_flag_fsc(level),
                is_write,
            });
        }

        // Evaluate AP[2:1] (bits [7:6]), PXN (bit 53), UXN (bit 54).
        let ap = ((desc >> 6) & 0x3) as u8;
        let el0_access = (ap & 1) != 0 && !ap_table_no_el0;
        let ro = (ap & 2) != 0 || ap_table_ro;
        let readable = if el == 0 { el0_access } else { true };
        let writable = readable && !ro;
        let pxn = ((desc >> 53) & 1) != 0 || pxn_table;
        let uxn = ((desc >> 54) & 1) != 0 || uxn_table;
        let executable = if el == 0 {
            el0_access && !uxn
        } else {
            !pxn && !(el0_access && !ro)
        };

        let allowed = match access {
            AccessType::Read => readable,
            AccessType::Write => writable,
            AccessType::Execute => executable,
        };
        if !allowed {
            return Err(TranslationFault {
                fsc: permission_fsc(level),
                is_write,
            });
        }

        let page_size = 1u64 << shift;
        let out_mask = 0x0000_FFFF_FFFF_FFFF & !(page_size - 1);
        let paddr = (desc & out_mask) | (vaddr & (page_size - 1));
        return Ok(TranslationResult {
            paddr,
            page_size,
            readable,
            writable,
            executable,
        });
    }
}

const fn translation_fsc(level: u32) -> u32 {
    match level {
        0 => FSC_TRANSLATION_L0,
        1 => FSC_TRANSLATION_L1,
        2 => FSC_TRANSLATION_L2,
        _ => FSC_TRANSLATION_L3,
    }
}

const fn access_flag_fsc(level: u32) -> u32 {
    match level {
        1 => FSC_ACCESS_FLAG_L1,
        2 => FSC_ACCESS_FLAG_L2,
        _ => FSC_ACCESS_FLAG_L3,
    }
}

const fn permission_fsc(level: u32) -> u32 {
    match level {
        1 => FSC_PERMISSION_L1,
        2 => FSC_PERMISSION_L2,
        _ => FSC_PERMISSION_L3,
    }
}
