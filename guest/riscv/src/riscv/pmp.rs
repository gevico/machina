//! RISC-V Physical Memory Protection (PMP).
//!
//! Implements the 16-entry PMP unit per the RISC-V Privileged
//! Specification v1.12.  Supports OFF, TOR, NA4, and NAPOT
//! address-matching modes with R/W/X permission checks and
//! the L (locked) bit.

use super::csr::PrivLevel;
use super::exception::Exception;
use super::mmu::AccessType;

// ── PMP configuration bit masks ────────────────────────────────

const PMP_R: u8 = 1 << 0;
const PMP_W: u8 = 1 << 1;
const PMP_X: u8 = 1 << 2;
const PMP_A_SHIFT: u32 = 3;
const PMP_A_MASK: u8 = 0x3 << PMP_A_SHIFT;
const PMP_L: u8 = 1 << 7;

/// Number of PMP entries.
const PMP_COUNT: usize = 16;

// ── Address-matching mode ──────────────────────────────────────

/// PMP address-matching mode (A field, bits [4:3] of pmpcfg).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum PmpAddrMatch {
    Off = 0,
    Tor = 1,
    Na4 = 2,
    Napot = 3,
}

impl PmpAddrMatch {
    pub fn from_cfg(cfg: u8) -> Self {
        match (cfg & PMP_A_MASK) >> PMP_A_SHIFT {
            0 => Self::Off,
            1 => Self::Tor,
            2 => Self::Na4,
            3 => Self::Napot,
            _ => unreachable!(),
        }
    }
}

// ── PMP entry ──────────────────────────────────────────────────

/// A single PMP entry (pmpcfg + pmpaddr pair).
#[derive(Debug, Clone, Copy, Default)]
pub struct PmpEntry {
    /// Configuration byte: R(0) | W(1) | X(2) | A(4:3) | L(7).
    pub cfg: u8,
    /// Address register value (physical address >> 2).
    pub addr: u64,
}

// ── PMP unit ───────────────────────────────────────────────────

/// 16-entry PMP unit with optional Smepmp (`mseccfg`) enforcement.
// COUPLED: scripts/gdb/helper/constants.py, scripts/gdb/helper/runtime.py
pub struct Pmp {
    entries: [PmpEntry; PMP_COUNT],
    mseccfg: u64,
    enforced: bool,
    /// When non-zero, entry 0 is an unlocked full-RWX region covering
    /// `[0, all_rwx_end)` with `MML=0, MMWP=0`, allowing an O(1) check.
    all_rwx_end: u128,
}

const MSECCFG_MML: u64 = 1 << 0;
const MSECCFG_MMWP: u64 = 1 << 1;

impl Pmp {
    /// Create a PMP unit with all entries disabled.
    pub fn new() -> Self {
        Self {
            entries: [PmpEntry::default(); PMP_COUNT],
            mseccfg: 0,
            enforced: false,
            all_rwx_end: 0,
        }
    }

    fn refresh_enforced(&mut self) {
        let mml = (self.mseccfg & MSECCFG_MML) != 0;
        let mmwp = (self.mseccfg & MSECCFG_MMWP) != 0;
        self.enforced =
            mml || mmwp
                || self.entries.iter().any(|e| {
                    PmpAddrMatch::from_cfg(e.cfg) != PmpAddrMatch::Off
                });
        self.all_rwx_end = 0;
        if !mml && !mmwp {
            let e0 = self.entries[0];
            if (e0.cfg & PMP_L) == 0
                && (e0.cfg & (PMP_R | PMP_W | PMP_X)) == (PMP_R | PMP_W | PMP_X)
            {
                if let Some((base, end)) = self.entry_range_u128(0) {
                    if base == 0 && end > 0 {
                        self.all_rwx_end = end;
                    }
                }
            }
        }
    }

    /// Return true if any PMP rule or Smepmp lockdown bit is active.
    #[inline]
    pub fn is_enforced(&self) -> bool {
        self.enforced
    }

    /// Sync Smepmp `mseccfg` state.
    pub fn set_mseccfg(&mut self, mseccfg: u64) {
        self.mseccfg = mseccfg;
        self.refresh_enforced();
    }

    /// Set the pmpcfg byte for entry `idx`.
    pub fn set_cfg(&mut self, idx: usize, cfg: u8) {
        assert!(idx < PMP_COUNT);
        self.entries[idx].cfg = cfg;
        self.refresh_enforced();
    }

    /// Set the pmpaddr value for entry `idx`.
    pub fn set_addr(&mut self, idx: usize, addr: u64) {
        assert!(idx < PMP_COUNT);
        self.entries[idx].addr = addr;
        self.refresh_enforced();
    }

    /// Read the pmpcfg byte for entry `idx`.
    pub fn get_cfg(&self, idx: usize) -> u8 {
        assert!(idx < PMP_COUNT);
        self.entries[idx].cfg
    }

    /// Read the pmpaddr value for entry `idx`.
    pub fn get_addr(&self, idx: usize) -> u64 {
        assert!(idx < PMP_COUNT);
        self.entries[idx].addr
    }

    /// Sync PMP entries from the CSR file's pmpcfg/pmpaddr
    /// arrays. Called after any PMP CSR write.
    pub fn sync_from_csr(
        &mut self,
        pmpcfg: &[u64; 4],
        pmpaddr: &[u64; super::csr::PMP_COUNT],
    ) {
        for (i, (entry, &addr)) in
            self.entries.iter_mut().zip(pmpaddr.iter()).enumerate()
        {
            let cfg_idx = i / 8;
            let cfg_shift = (i % 8) * 8;
            let raw = if cfg_idx < 2 { pmpcfg[cfg_idx] } else { 0 };
            entry.cfg = ((raw >> cfg_shift) & 0xFF) as u8;
            entry.addr = addr;
        }
        self.refresh_enforced();
    }

    /// Check whether a memory access is permitted.
    ///
    /// `addr` and `size` describe the byte range being accessed.
    /// Returns `Ok(())` on success or the appropriate access-
    /// fault `Exception` on denial.
    #[inline]
    pub fn check_access(
        &self,
        addr: u64,
        size: u64,
        access: AccessType,
        priv_level: PrivLevel,
    ) -> Result<(), Exception> {
        if size == 0 {
            return Ok(());
        }
        let access_start = u128::from(addr);
        let access_end = access_start + u128::from(size);
        if self.all_rwx_end != 0 && access_end <= self.all_rwx_end {
            return Ok(());
        }

        let mml = (self.mseccfg & MSECCFG_MML) != 0;
        let mmwp = (self.mseccfg & MSECCFG_MMWP) != 0;

        // Fast bypass when no PMP entries are configured and
        // Smepmp lockdown/whitelist is inactive.
        if !self.enforced {
            return if priv_level == PrivLevel::Machine {
                Ok(())
            } else {
                Err(access_fault(access))
            };
        }

        // Standard M-mode bypass when Smepmp MML/MMWP are off
        // and no entry is locked.
        if priv_level == PrivLevel::Machine && !mml && !mmwp {
            let has_locked = self.entries.iter().any(|e| e.cfg & PMP_L != 0);
            if !has_locked {
                return Ok(());
            }
        }

        for i in 0..PMP_COUNT {
            let entry = &self.entries[i];
            let Some((base, end)) = self.entry_range_u128(i) else {
                continue;
            };

            // RISC-V Priv Spec 3.7.1: the lowest-numbered PMP entry that
            // matches ANY byte of the access controls the ENTIRE access.
            // Partial containment must fail immediately rather than falling
            // through to a lower-priority entry.
            if access_end > base && access_start < end {
                if access_start < base || access_end > end {
                    return Err(access_fault(access));
                }
                return self.check_permission(entry, access, priv_level);
            }
        }

        // No entry matched.
        // - MMWP=1: deny all modes.
        // - MML=1, MMWP=0: M-mode allows R/W only (no execute); S/U denied.
        // - MML=0, MMWP=0: M-mode allowed; S/U denied.
        if priv_level == PrivLevel::Machine && !mmwp {
            if mml && access == AccessType::Execute {
                Err(access_fault(access))
            } else {
                Ok(())
            }
        } else {
            Err(access_fault(access))
        }
    }

    /// Return `(base, end)` in `u128` byte space for an active entry `i`,
    /// or `None` if OFF or empty (`base >= end`).
    fn entry_range_u128(&self, i: usize) -> Option<(u128, u128)> {
        let entry = &self.entries[i];
        let a_mode = PmpAddrMatch::from_cfg(entry.cfg);
        let (base, end) = match a_mode {
            PmpAddrMatch::Off => return None,
            PmpAddrMatch::Napot => napot_range_u128(entry.addr),
            PmpAddrMatch::Na4 => {
                let b = u128::from(entry.addr) << 2;
                (b, b + 4)
            }
            PmpAddrMatch::Tor => {
                let prev = if i == 0 {
                    0u128
                } else {
                    u128::from(self.entries[i - 1].addr) << 2
                };
                (prev, u128::from(entry.addr) << 2)
            }
        };
        if base < end {
            Some((base, end))
        } else {
            None
        }
    }

    /// Compute uniform `(allow_read, allow_write, allow_exec)` permissions
    /// for an entire 4 KiB physical page `[page_pa, page_pa + 4096)`.
    ///
    /// Returns `None` if any active PMP entry partially overlaps the page
    /// (sub-page granularity), signalling that the TLB must not install a
    /// direct fast-path tag for this page.
    #[inline]
    pub fn check_page_perms(
        &self,
        page_pa: u64,
        priv_level: PrivLevel,
    ) -> Option<(bool, bool, bool)> {
        let page_start = u128::from(page_pa & !0xfffu64);
        let page_end = page_start + 4096u128;
        if self.all_rwx_end != 0 && page_end <= self.all_rwx_end {
            return Some((true, true, true));
        }
        let mml = (self.mseccfg & MSECCFG_MML) != 0;
        let mmwp = (self.mseccfg & MSECCFG_MMWP) != 0;
        if !self.enforced {
            return if priv_level == PrivLevel::Machine {
                Some((true, true, true))
            } else {
                Some((false, false, false))
            };
        }
        if priv_level == PrivLevel::Machine && !mml && !mmwp {
            let has_locked = self.entries.iter().any(|e| e.cfg & PMP_L != 0);
            if !has_locked {
                return Some((true, true, true));
            }
        }

        for i in 0..PMP_COUNT {
            let Some((base, end)) = self.entry_range_u128(i) else {
                continue;
            };
            if page_end > base && page_start < end {
                if page_start < base || page_end > end {
                    // Sub-page PMP boundary: disable direct TLB caching.
                    return None;
                }
                let entry = &self.entries[i];
                let r = self
                    .check_permission(entry, AccessType::Read, priv_level)
                    .is_ok();
                let w = self
                    .check_permission(entry, AccessType::Write, priv_level)
                    .is_ok();
                let x = self
                    .check_permission(entry, AccessType::Execute, priv_level)
                    .is_ok();
                return Some((r, w, x));
            }
        }

        if priv_level == PrivLevel::Machine && !mmwp {
            Some((true, true, !mml))
        } else {
            Some((false, false, false))
        }
    }

    /// Verify R/W/X permission bits against the access type.
    fn check_permission(
        &self,
        entry: &PmpEntry,
        access: AccessType,
        priv_level: PrivLevel,
    ) -> Result<(), Exception> {
        let locked = entry.cfg & PMP_L != 0;
        let mml = (self.mseccfg & MSECCFG_MML) != 0;

        if mml {
            let l = u8::from(locked);
            let r = u8::from(entry.cfg & PMP_R != 0);
            let w = u8::from(entry.cfg & PMP_W != 0);
            let x = u8::from(entry.cfg & PMP_X != 0);
            let key = (l << 3) | (r << 2) | (w << 1) | x;
            // Smepmp Table 2: (M perms, S/U perms) as (R|W|X) bitmasks.
            let (m_perm, su_perm) = match key {
                0b0000 => (0, 0),
                0b0001 => (0, PMP_X),
                0b0010 => (PMP_R | PMP_W, PMP_R),
                0b0011 => (PMP_R | PMP_W, PMP_R | PMP_W),
                0b0100 => (0, PMP_R),
                0b0101 => (0, PMP_R | PMP_X),
                0b0110 => (0, PMP_R | PMP_W),
                0b0111 => (0, PMP_R | PMP_W | PMP_X),
                0b1000 => (0, 0),
                0b1001 => (PMP_X, 0),
                0b1010 => (PMP_X, PMP_X),
                0b1011 => (PMP_R | PMP_X, PMP_X),
                0b1100 => (PMP_R, 0),
                0b1101 => (PMP_R | PMP_X, 0),
                0b1110 => (PMP_R | PMP_W, 0),
                0b1111 => (PMP_R, PMP_R),
                _ => unreachable!(),
            };
            let mask = if priv_level == PrivLevel::Machine {
                m_perm
            } else {
                su_perm
            };
            let need = match access {
                AccessType::Read => PMP_R,
                AccessType::Write => PMP_W,
                AccessType::Execute => PMP_X,
            };
            return if mask & need != 0 {
                Ok(())
            } else {
                Err(access_fault(access))
            };
        }

        // M-mode is only restricted by locked entries.
        if priv_level == PrivLevel::Machine && !locked {
            return Ok(());
        }

        let allowed = match access {
            AccessType::Read => entry.cfg & PMP_R != 0,
            AccessType::Write => entry.cfg & PMP_W != 0,
            AccessType::Execute => entry.cfg & PMP_X != 0,
        };

        if allowed {
            Ok(())
        } else {
            Err(access_fault(access))
        }
    }
}

impl Default for Pmp {
    fn default() -> Self {
        Self::new()
    }
}

// ── Helpers ────────────────────────────────────────────────────

/// Decode a NAPOT pmpaddr into (base, end) in byte space.
///
/// The trailing-ones pattern determines the region size:
///   G = number of trailing ones in pmpaddr
///   size = 2^(G + 3) bytes
///   base = (pmpaddr & ~((1 << (G+1)) - 1)) << 2
pub fn napot_range(pmpaddr: u64) -> (u64, u64) {
    let g = (!pmpaddr).trailing_zeros() as u64;
    if g >= 61 {
        return (0, u64::MAX);
    }
    let size: u64 = 1u64 << (g + 3);
    let mask = size - 1;
    let base = (pmpaddr << 2) & !mask;
    (base, base.wrapping_add(size))
}

fn napot_range_u128(pmpaddr: u64) -> (u128, u128) {
    let g = (!pmpaddr).trailing_zeros();
    if g >= 61 {
        return (0, 1u128 << 64);
    }
    let size: u128 = 1u128 << (g + 3);
    let mask = size - 1;
    let base = (u128::from(pmpaddr) << 2) & !mask;
    (base, base + size)
}

/// Map an access type to its corresponding access-fault
/// exception.
fn access_fault(access: AccessType) -> Exception {
    match access {
        AccessType::Read => Exception::LoadAccessFault,
        AccessType::Write => Exception::StoreAccessFault,
        AccessType::Execute => Exception::InstructionAccessFault,
    }
}
