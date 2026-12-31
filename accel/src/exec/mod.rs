//! Execution Engine — TB cache and vCPU execution loop.
//!
//! Provides the execution loop that drives the
//! lookup -> translate -> execute cycle, with TB caching via
//! a global hash table and per-vCPU jump cache.
//!
//! Reference: `~/qemu/accel/tcg/cpu-exec.c`,
//! `~/qemu/accel/tcg/translate-all.c`.

pub mod consistency;
pub mod exec_loop;
pub mod exit_flag;
pub mod tb_store;

mod arch_exit;

pub use arch_exit::handle_riscv_arch_exit;
pub use consistency::{
    AtomicTbLock, AtomicTbLockGuard, CodePageInvalidator, CodePageRegistry,
    PlatformConsistency, SharedAtomicLock, CODE_REFCOUNT_PAGES,
};
pub use exec_loop::{
    cpu_exec_loop, cpu_exec_loop_env, cpu_exec_loop_with_exit,
    exec_single_insn, ExitReason,
};
pub use exit_flag::ExitFlagSlot;
pub use tb_store::{ChainOutcome, TbStore};

use std::cell::UnsafeCell;
use std::fmt;
use std::sync::atomic::{AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};

use crate::code_buffer::CodeBuffer;
use crate::ir::tb::JumpCache;
use crate::ir::Context;
use crate::HostCodeGen;

/// Execution statistics for profiling the TB lookup/chain
/// pipeline.
#[derive(Default)]
pub struct ExecStats {
    pub loop_iters: u64,
    // TB lookup
    pub jc_hit: u64,
    pub ht_hit: u64,
    pub translate: u64,
    // Exit types
    pub chain_exit: [u64; 2],
    pub nochain_exit: u64,
    pub real_exit: u64,
    // Chaining
    pub chain_patched: u64,
    pub chain_already: u64,
    // Hint
    pub hint_used: u64,
}

impl fmt::Display for ExecStats {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let total_lookup = self.jc_hit + self.ht_hit + self.translate;
        writeln!(f, "=== Execution Stats ===")?;
        writeln!(f, "loop iters:    {}", self.loop_iters)?;
        writeln!(f, "--- TB lookup ---")?;
        writeln!(
            f,
            "  jc hit:      {} ({:.1}%)",
            self.jc_hit,
            pct(self.jc_hit, total_lookup)
        )?;
        writeln!(
            f,
            "  ht hit:      {} ({:.1}%)",
            self.ht_hit,
            pct(self.ht_hit, total_lookup)
        )?;
        writeln!(
            f,
            "  translate:   {} ({:.1}%)",
            self.translate,
            pct(self.translate, total_lookup)
        )?;
        writeln!(f, "--- Exit types ---")?;
        writeln!(f, "  chain[0]:    {}", self.chain_exit[0])?;
        writeln!(f, "  chain[1]:    {}", self.chain_exit[1])?;
        writeln!(f, "  nochain:     {}", self.nochain_exit)?;
        writeln!(f, "  real exit:   {}", self.real_exit)?;
        writeln!(f, "--- Chaining ---")?;
        writeln!(f, "  patched:     {}", self.chain_patched)?;
        writeln!(f, "  already:     {}", self.chain_already)?;
        writeln!(f, "--- Hint ---")?;
        writeln!(f, "  hint used:   {}", self.hint_used)?;
        Ok(())
    }
}

fn pct(n: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        n as f64 / total as f64 * 100.0
    }
}

/// State protected by translate_lock.
pub struct TranslateGuard {
    pub ir_ctx: Context,
}

/// Shared across all vCPU threads in an engine / cluster.
pub struct SharedState<B: HostCodeGen> {
    pub tb_store: TbStore,
    /// Code buffer wrapped in UnsafeCell: emit methods need
    /// &mut (under translate_lock), patch/read methods use
    /// &self.
    code_buf: UnsafeCell<CodeBuffer>,
    pub backend: B,
    pub code_gen_start: usize,
    /// Serializes code generation (IR + emit).
    pub translate_lock: Mutex<TranslateGuard>,
    /// Platform-wide atomic lock shared across engines/clusters.
    pub atomic_lock: SharedAtomicLock,
    /// Platform-wide code-page registry shared across engines/clusters.
    pub code_pages: Arc<CodePageRegistry>,
    /// Monotonically incremented whenever any TB is invalidated so vCPUs
    /// drop stale inline indirect-branch cache entries.
    pub invalidate_epoch: AtomicU64,
    /// Number of threads currently inside an execution loop for this engine.
    pub(crate) active_exec_threads: AtomicUsize,
}

// SAFETY: code_buf emit is serialized by translate_lock;
// patch methods are atomic for aligned writes; read methods
// are inherently safe.
unsafe impl<B: HostCodeGen + Send> Send for SharedState<B> {}
unsafe impl<B: HostCodeGen + Sync> Sync for SharedState<B> {}

impl<B: HostCodeGen> SharedState<B> {
    /// Get shared reference to code buffer (for patch/read).
    pub fn code_buf(&self) -> &CodeBuffer {
        // SAFETY: patch/read methods only need &self.
        unsafe { &*self.code_buf.get() }
    }

    /// Get mutable reference to code buffer.
    ///
    /// # Safety
    /// Caller must hold translate_lock.
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn code_buf_mut(&self) -> &mut CodeBuffer {
        &mut *self.code_buf.get()
    }

    /// Raw pointer to the platform-wide code-page bitmap for JIT store
    /// helpers.
    pub fn code_pages_ptr(&self) -> *const AtomicU8 {
        self.code_pages.bitmap_ptr()
    }

    /// Number of entries in the platform-wide code-page bitmap.
    pub fn code_pages_len(&self) -> usize {
        self.code_pages.bitmap_len()
    }

    /// Bump the TB invalidation epoch so all vCPUs flush inline jump caches.
    pub fn bump_invalidate_epoch(&self) {
        self.invalidate_epoch.fetch_add(1, Ordering::Release);
    }

    /// Broadcast a guest write to `phys_page` to all engines registered
    /// in the shared [`CodePageRegistry`].
    pub fn notify_code_page_write(&self, phys_page: u64) {
        self.code_pages.notify_write(phys_page);
    }

    /// Flush all cached TBs and rewind the JIT code buffer to `code_gen_start`.
    ///
    /// Panics if any vCPU thread is currently executing inside `cpu_exec_loop`
    /// or `exec_single_insn` on this `SharedState`.
    pub fn reset_code_cache(&self) {
        let _guard = self.translate_lock.lock().unwrap();
        assert_eq!(
            self.active_exec_threads.load(Ordering::Acquire),
            0,
            "reset_code_cache called while vCPU threads are still executing"
        );
        self.tb_store.invalidate_all(self.code_buf(), &self.backend);
        // SAFETY: `translate_lock` is held and `active_exec_threads == 0`,
        // so no thread is reading, patching, or executing code in `code_buf`.
        unsafe {
            self.tb_store.flush();
            self.code_buf_mut().set_offset(self.code_gen_start);
        }
        self.bump_invalidate_epoch();
    }
}

impl<B: HostCodeGen + Send + Sync> CodePageInvalidator for SharedState<B> {
    fn invalidate_code_page(&self, phys_page: u64) {
        if self.tb_store.is_code_page(phys_page) {
            self.tb_store.invalidate_phys_page(
                phys_page,
                self.code_buf(),
                &self.backend,
            );
            self.bump_invalidate_epoch();
            self.atomic_lock.notify_tlb_write_flush();
        }
    }
}

/// Per-vCPU state (not shared across threads).
pub struct PerCpuState {
    pub jump_cache: JumpCache,
    pub stats: ExecStats,
    pub last_inline_flags: u32,
    pub last_inline_epoch: u64,
    pub last_inline_gen: usize,
}

impl PerCpuState {
    pub fn new() -> Self {
        Self {
            jump_cache: JumpCache::new(),
            stats: ExecStats::default(),
            last_inline_flags: u32::MAX,
            last_inline_epoch: u64::MAX,
            last_inline_gen: usize::MAX,
        }
    }
}

impl Default for PerCpuState {
    fn default() -> Self {
        Self::new()
    }
}

/// Minimum remaining bytes in code buffer before refusing
/// to translate a new TB.
pub const MIN_CODE_BUF_REMAINING: usize = 4096;

/// Convenience wrapper for single-threaded use.
pub struct ExecEnv<B: HostCodeGen> {
    pub shared: Arc<SharedState<B>>,
    pub per_cpu: PerCpuState,
}

impl<B: HostCodeGen + Send + Sync + 'static> ExecEnv<B> {
    pub fn new(backend: B) -> Self {
        Self::with_code_buffer_size(backend, 1024 * 1024 * 1024)
    }

    pub fn with_code_buffer_size(backend: B, size: usize) -> Self {
        Self::with_consistency(backend, size, PlatformConsistency::new())
    }

    /// Create an `ExecEnv` attached to a shared [`PlatformConsistency`]
    /// bundle so atomic operations and code-page invalidations are
    /// coordinated with sibling engines/clusters.
    pub fn new_with_consistency(
        backend: B,
        consistency: PlatformConsistency,
    ) -> Self {
        Self::with_consistency(backend, 1024 * 1024 * 1024, consistency)
    }

    /// Create an `ExecEnv` with an explicit code buffer size and a
    /// shared [`PlatformConsistency`] bundle.
    pub fn with_consistency(
        mut backend: B,
        size: usize,
        consistency: PlatformConsistency,
    ) -> Self {
        let size = size.min(backend.max_code_buffer_size());
        let mut code_buf = CodeBuffer::new(size).expect("mmap failed");
        code_buf.write_scope(|buf| {
            backend.emit_prologue(buf);
            backend.emit_epilogue(buf);
        });
        let code_gen_start = code_buf.offset();

        let mut ir_ctx = Context::new();
        backend.init_context(&mut ir_ctx);

        let tb_store = TbStore::with_code_page_registry(Arc::clone(
            &consistency.code_pages,
        ));
        let shared = Arc::new(SharedState {
            tb_store,
            code_buf: UnsafeCell::new(code_buf),
            backend,
            code_gen_start,
            translate_lock: Mutex::new(TranslateGuard { ir_ctx }),
            atomic_lock: consistency.atomic_lock,
            code_pages: consistency.code_pages,
            invalidate_epoch: AtomicU64::new(0),
            active_exec_threads: AtomicUsize::new(0),
        });
        shared
            .code_pages
            .register(Arc::downgrade(&shared) as Weak<dyn CodePageInvalidator>);

        Self {
            shared,
            per_cpu: PerCpuState::new(),
        }
    }
}
