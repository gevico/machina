//! SoftMMU/TLB configuration shared by host backends.

/// SoftMMU/TLB configuration for full-system emulation.
///
/// When present, QemuLd/QemuSt codegen emits an inline
/// TLB tag check: TLB hits use the addend-based fast
/// path; misses call the slow-path helper which does
/// MMU translation and TLB fill.
pub struct SoftMmuConfig {
    /// Offset of the TLB base pointer from env.
    /// The TLB is stored as Box<[TlbEntry; N]>, so this
    /// offset points to the Box's inner pointer.
    pub tlb_ptr_offset: usize,
    /// Size of one TlbEntry in bytes.
    pub entry_size: usize,
    /// Offset of addr_read within TlbEntry.
    pub addr_read_off: usize,
    /// Offset of addr_write within TlbEntry.
    pub addr_write_off: usize,
    /// Offset of addend within TlbEntry.
    pub addend_off: usize,
    /// TLB index mask (TLB_SIZE - 1).
    pub index_mask: u64,
    /// Address of the load slow-path helper:
    /// `machina_mem_read(env, gva, size) -> u64`.
    pub load_helper: u64,
    /// Address of the store slow-path helper:
    /// `machina_mem_write(env, gva, val, size)`.
    pub store_helper: u64,
    /// Offset of `mem_fault_cause` within env (for
    /// checking after helper returns).
    pub fault_cause_offset: usize,
    /// Offset of `fault_pc` within env (for precise
    /// fault mepc).
    pub fault_pc_offset: usize,
    /// Offset of `dirty` flag within TlbEntry.
    pub dirty_offset: usize,
    /// Epilogue offset for exiting TB on helper fault.
    pub tb_ret_addr: u64,
    /// When true, MMIO and code-page not-dirty bits are encoded in the low
    /// bits of `addr_read`/`addr_write` tags so the JIT fast path folds
    /// alignment/cross-page, VPN, MMIO, and not-dirty checks into one compare
    /// and skips per-store `dirty` flag writes.
    pub fast_tag_mode: bool,
}
