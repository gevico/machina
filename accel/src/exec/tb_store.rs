use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use super::consistency::{CodePageRegistry, CODE_REFCOUNT_PAGES};
use crate::code_buffer::CodeBuffer;
use crate::ir::tb::{TranslationBlock, TB_HASH_SIZE};
use crate::HostCodeGen;

const MAX_TBS: usize = 65536;

struct PageEntry {
    tbs: Vec<usize>,
}

/// Thread-safe storage and hash-table lookup for TBs.
///
/// Uses `UnsafeCell<Vec>` + `AtomicUsize` for lock-free reads
/// and a `Mutex` for hash table mutations.
///
/// Also maintains a per-page reference count: the count is
/// incremented when a TB is created on that page and
/// decremented when the TB is invalidated.  A count > 0 means
/// the page contains at least one valid TB.  The store helper
/// checks this lock-free to decide whether a write needs dirty
/// tracking -- replacing the old clear-and-rebuild bitmap
/// approach with O(1) incremental updates.
pub struct TbStore {
    tbs: UnsafeCell<Vec<TranslationBlock>>,
    len: AtomicUsize,
    hash: Mutex<Vec<Option<usize>>>,
    /// Per-page local indicator (0 = no code, 1 = has code TBs) for
    /// pages below 4 GiB. Stored as AtomicU8 for lock-free reads.
    code_pages: Vec<AtomicU8>,
    /// True when any active TB resides on a physical page >= 4 GiB.
    has_high_pages: AtomicBool,
    /// Per-page TB linked list head and exact active TB count.
    pages: Mutex<HashMap<u64, PageEntry>>,
    /// Optional platform-wide code-page registry notified on 0<->1
    /// active-page transitions.
    registry: Option<Arc<CodePageRegistry>>,
    /// Global generation counter. Incremented by invalidate_all
    /// to instantly invalidate all TBs in O(1). Each TB records
    /// the generation at which it was created; a mismatch
    /// means the TB is stale.
    global_gen: AtomicUsize,
    /// Serializes every change to chaining state: the generation
    /// check of a destination TB, the edge lists, and the patching
    /// of the branch instruction.  Held across all of them so that
    /// `chain` and `invalidate` cannot interleave.
    ///
    /// Lock order, outermost first:
    ///
    /// 1. `SharedState::translate_lock`, when the caller holds it
    ///    (translation, and the buffer flush that follows
    ///    `BufferFull`).  `chain` never takes it.
    /// 2. `chain_lock`.
    /// 3. A per-TB `jmp` mutex, one at a time; never two at once and
    ///    never held while taking `chain_lock`.
    ///
    /// `hash` and `page_heads` are never held across a `chain_lock`
    /// acquisition and never taken inside it: `invalidate` leaves the
    /// critical section before it unlinks the TB, and
    /// `invalidate_phys_page` copies the page list out before it
    /// invalidates anything.  The `atomic_lock` spin lock is held only
    /// while a TB runs, never while `chain_lock` is held.  The order
    /// therefore has no cycle.
    chain_lock: Mutex<()>,
}

/// Result of [`TbStore::chain`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChainOutcome {
    /// The branch was patched and the edge registered.
    Patched,
    /// The branch already targets the destination.
    Already,
    /// Nothing was done: the source has no such slot or the
    /// destination is no longer valid.
    Skipped,
}

// SAFETY:
// - tbs Vec is pre-allocated (no realloc). New entries are
//   appended under translate_lock, then len is published
//   with Release. Readers use Acquire on len.
// - hash is protected by its own Mutex.
unsafe impl Sync for TbStore {}
unsafe impl Send for TbStore {}

impl TbStore {
    pub fn new() -> Self {
        Self::new_inner(None)
    }

    /// Create a `TbStore` linked to a platform-wide [`CodePageRegistry`].
    pub fn with_code_page_registry(registry: Arc<CodePageRegistry>) -> Self {
        Self::new_inner(Some(registry))
    }

    fn new_inner(registry: Option<Arc<CodePageRegistry>>) -> Self {
        let mut v = Vec::with_capacity(MAX_TBS);
        // Ensure capacity is reserved upfront.
        assert!(v.capacity() >= MAX_TBS);
        v.clear();
        let mut cp = Vec::with_capacity(CODE_REFCOUNT_PAGES);
        for _ in 0..CODE_REFCOUNT_PAGES {
            cp.push(AtomicU8::new(0));
        }
        Self {
            tbs: UnsafeCell::new(v),
            len: AtomicUsize::new(0),
            hash: Mutex::new(vec![None; TB_HASH_SIZE]),
            code_pages: cp,
            has_high_pages: AtomicBool::new(false),
            pages: Mutex::new(HashMap::new()),
            registry,
            global_gen: AtomicUsize::new(1),
            chain_lock: Mutex::new(()),
        }
    }

    /// Chain the `slot` exit of TB `src` directly to TB `dst`.
    ///
    /// The destination generation check, the incoming-edge
    /// registration and the branch patch all run under
    /// `chain_lock`.  `patch_jump` goes through
    /// `CodeBuffer::patch_scope`, which finishes the instruction
    /// cache maintenance for the patched range before it returns,
    /// so the lock is released only after the new instruction word
    /// is visible to instruction fetch.
    ///
    /// A vCPU that is executing the branch concurrently sees either
    /// the old word or the new one.  Both are safe: the old word
    /// targets the reset stub or the previous destination, and an
    /// invalidated TB's code is only reused after every vCPU has
    /// stopped at a buffer flush, so the old target still holds
    /// valid code until then.
    pub fn chain<B: HostCodeGen>(
        &self,
        src: usize,
        slot: usize,
        dst: usize,
        code_buf: &CodeBuffer,
        backend: &B,
    ) -> ChainOutcome {
        let src_tb = self.get(src);
        let jmp_off = match src_tb.jmp_insn_offset[slot] {
            Some(off) => off as usize,
            None => return ChainOutcome::Skipped,
        };
        let dst_tb = self.get(dst);
        // Atomic and single-step TBs must enter and exit through
        // cpu_exec_loop so locking and single-step isolation hold.
        if src_tb.contains_atomic
            || dst_tb.contains_atomic
            || src_tb.cflags != 0
            || dst_tb.cflags != 0
        {
            return ChainOutcome::Skipped;
        }

        let _chain = self.chain_lock.lock().unwrap();
        if dst_tb.invalid.load(Ordering::Acquire)
            || dst_tb.gen.load(Ordering::Acquire) != self.global_gen()
        {
            return ChainOutcome::Skipped;
        }
        let old = {
            let mut src_jmp = src_tb.jmp.lock().unwrap();
            if src_jmp.jmp_dest[slot] == Some(dst) {
                return ChainOutcome::Already;
            }
            src_jmp.jmp_dest[slot].replace(dst)
        };
        if let Some(old) = old {
            // Re-chaining to a new destination: drop the stale
            // incoming edge so a later invalidate of `old` does not
            // reset the new branch.
            self.get(old)
                .jmp
                .lock()
                .unwrap()
                .jmp_list
                .retain(|&(s, n)| !(s == src && n == slot));
        }
        dst_tb.jmp.lock().unwrap().jmp_list.push((src, slot));
        backend.patch_jump(code_buf, jmp_off, dst_tb.host_offset);
        ChainOutcome::Patched
    }

    /// Allocate a new TB. Must be called under translate_lock.
    ///
    /// # Safety
    /// Caller must hold the translate_lock to ensure exclusive
    /// write access to the tbs Vec.
    pub unsafe fn alloc(
        &self,
        pc: u64,
        flags: u32,
        cflags: u32,
    ) -> Option<usize> {
        let tbs = &mut *self.tbs.get();
        let idx = tbs.len();
        if idx >= MAX_TBS {
            return None;
        }
        tbs.push(TranslationBlock::new(pc, flags, cflags));
        // Publish the new length so readers can see it.
        self.len.store(tbs.len(), Ordering::Release);
        Some(idx)
    }

    /// Get a shared reference to a TB by index (crate-internal so callers
    /// cannot hold `&TranslationBlock` across `reset_code_cache`).
    #[inline]
    pub(crate) fn get(&self, idx: usize) -> &TranslationBlock {
        let len = self.len.load(Ordering::Acquire);
        assert!(idx < len, "TB index {idx} out of bounds (len {len})");
        // SAFETY: `idx < len`, and the entry was written before `len` was
        // published with Release ordering in `alloc`. Callers hold
        // `code_cache_lock.read()` or exclusive `translate_lock`.
        unsafe {
            let tbs = &*self.tbs.get();
            &tbs[idx]
        }
    }

    /// Return the host code-buffer offset of TB `idx`, if in bounds.
    #[must_use]
    pub fn host_offset(&self, idx: usize) -> Option<usize> {
        let len = self.len.load(Ordering::Acquire);
        if idx >= len {
            return None;
        }
        // SAFETY: `idx < len` and `host_offset` is immutable after publish.
        unsafe {
            let tbs = &*self.tbs.get();
            Some(tbs[idx].host_offset)
        }
    }

    /// Return whether TB `idx` has been marked invalid, or `None` if out of
    /// bounds.
    #[must_use]
    pub fn is_invalid(&self, idx: usize) -> Option<bool> {
        let len = self.len.load(Ordering::Acquire);
        if idx >= len {
            return None;
        }
        // SAFETY: `idx < len` and `invalid` is an atomic field.
        unsafe {
            let tbs = &*self.tbs.get();
            Some(tbs[idx].invalid.load(Ordering::Acquire))
        }
    }

    /// Get a mutable reference to a TB by index.
    ///
    /// # Safety
    /// Caller must ensure exclusive access (e.g. under
    /// translate_lock for immutable fields, or per-TB jmp lock
    /// for chaining fields).
    #[allow(clippy::mut_from_ref)]
    pub unsafe fn get_mut(&self, idx: usize) -> &mut TranslationBlock {
        let len = self.len.load(Ordering::Acquire);
        assert!(idx < len, "TB index out of bounds");
        &mut (&mut *self.tbs.get())[idx]
    }

    /// Lookup a valid TB by (pc, flags) with `cflags == 0` in the hash table.
    pub fn lookup(&self, pc: u64, flags: u32) -> Option<usize> {
        self.lookup_with_cflags(pc, flags, 0)
    }

    /// Lookup a valid TB by `(pc, flags, cflags)` in the hash table.
    /// Checks `tb.invalid`, generation mismatch, and exact `cflags` match so
    /// single-step TBs never collide with multi-instruction TBs.
    pub fn lookup_with_cflags(
        &self,
        pc: u64,
        flags: u32,
        cflags: u32,
    ) -> Option<usize> {
        let gen = self.global_gen.load(Ordering::Acquire);
        let hash = self.hash.lock().unwrap();
        let bucket = TranslationBlock::hash(pc, flags);
        let mut cur = hash[bucket];
        while let Some(idx) = cur {
            let tb = self.get(idx);
            if !tb.invalid.load(Ordering::Acquire)
                && tb.gen.load(Ordering::Acquire) == gen
                && tb.pc == pc
                && tb.flags == flags
                && tb.cflags == cflags
            {
                return Some(idx);
            }
            cur = tb.hash_next;
        }
        None
    }

    /// Insert a TB into the hash table (prepend to bucket).
    pub fn insert(&self, tb_idx: usize) {
        let tb = self.get(tb_idx);
        let pc = tb.pc;
        let flags = tb.flags;
        let bucket = TranslationBlock::hash(pc, flags);
        let mut hash = self.hash.lock().unwrap();
        // SAFETY: we need to set hash_next on the TB. This is
        // only called under translate_lock.
        unsafe {
            let tb_mut = self.get_mut(tb_idx);
            tb_mut.hash_next = hash[bucket];
        }
        hash[bucket] = Some(tb_idx);
    }

    /// Mark a TB as invalid, unlink all chained jumps, and
    /// remove it from the hash chain.
    pub fn invalidate<B: HostCodeGen>(
        &self,
        tb_idx: usize,
        code_buf: &CodeBuffer,
        backend: &B,
    ) {
        let tb = self.get(tb_idx);

        // Marking the TB invalid, resetting every branch into it and
        // removing its outgoing edges form one critical section under
        // `chain_lock`, the same lock `chain` holds across its
        // generation check and its patch.  A concurrent `chain` thus
        // either completes first and is undone here, or sees the TB
        // invalid and does nothing.  Each reset is patched, with its
        // instruction cache maintenance, before the lock is released.
        {
            let _chain = self.chain_lock.lock().unwrap();
            if tb.invalid.swap(true, Ordering::AcqRel) {
                return;
            }

            // 1. Unlink incoming edges.
            let jmp_list = {
                let mut jmp = tb.jmp.lock().unwrap();
                std::mem::take(&mut jmp.jmp_list)
            };
            for (src, slot) in jmp_list {
                let src_tb = self.get(src);
                Self::reset_jump(src_tb, code_buf, backend, slot);
                src_tb.jmp.lock().unwrap().jmp_dest[slot] = None;
            }

            // 2. Unlink outgoing edges.
            for slot in 0..2 {
                let dst = tb.jmp.lock().unwrap().jmp_dest[slot].take();
                if let Some(dst) = dst {
                    self.get(dst)
                        .jmp
                        .lock()
                        .unwrap()
                        .jmp_list
                        .retain(|&(s, n)| !(s == tb_idx && n == slot));
                }
            }
        }

        // Unlink from per-page lists and update code-page refcounts.
        let page1 = tb.phys_pc >> 12;
        self.unlink_and_dec_code_page(page1, tb_idx);
        if let Some(p2) = tb.phys_pc2 {
            let page2 = p2 >> 12;
            if page2 != page1 {
                self.unlink_and_dec_code_page(page2, tb_idx);
            }
        }

        // 3. Remove from hash chain.
        let pc = tb.pc;
        let flags = tb.flags;
        let bucket = TranslationBlock::hash(pc, flags);
        let mut hash = self.hash.lock().unwrap();
        let mut prev: Option<usize> = None;
        let mut cur = hash[bucket];
        while let Some(idx) = cur {
            if idx == tb_idx {
                let next = self.get(idx).hash_next;
                if let Some(p) = prev {
                    unsafe {
                        self.get_mut(p).hash_next = next;
                    }
                } else {
                    hash[bucket] = next;
                }
                unsafe {
                    self.get_mut(idx).hash_next = None;
                }
                return;
            }
            prev = cur;
            cur = self.get(idx).hash_next;
        }
    }

    /// Reset a goto_tb jump back to its original target.
    fn reset_jump<B: HostCodeGen>(
        tb: &TranslationBlock,
        code_buf: &CodeBuffer,
        backend: &B,
        slot: usize,
    ) {
        if let (Some(jmp_off), Some(reset_off)) =
            (tb.jmp_insn_offset[slot], tb.jmp_reset_offset[slot])
        {
            backend.patch_jump(code_buf, jmp_off as usize, reset_off as usize);
        }
    }

    /// Invalidate all valid TBs in O(1) by bumping the
    /// global generation counter. TB lookup and execution
    /// paths check generation mismatch to detect stale TBs.
    /// The hash table and per-page lists retain stale
    /// entries that are filtered by generation checks
    /// during lookup and invalidation.
    pub fn invalidate_all<B: HostCodeGen>(
        &self,
        _code_buf: &CodeBuffer,
        _backend: &B,
    ) {
        // Bump generation: all existing TBs become stale.
        let old = self.global_gen.fetch_add(1, Ordering::Release);
        // Avoid wrap-around to 0 (reserved for new TBs).
        if old + 1 == 0 {
            self.global_gen.store(1, Ordering::Release);
        }
        // Clear all active code pages and notify the shared registry.
        self.clear_all_code_pages();
    }

    /// Invalidate all TBs whose phys_pc falls within the
    /// given physical page. Uses per-page linked list for
    /// O(k) traversal where k = TBs on that page. Falls
    /// back to full scan if the page is marked active but
    /// the linked list is empty.
    pub fn invalidate_phys_page<B: HostCodeGen>(
        &self,
        phys_page: u64,
        code_buf: &CodeBuffer,
        backend: &B,
    ) {
        let gen = self.global_gen.load(Ordering::Acquire);
        let len = self.len.load(Ordering::Acquire);
        // Fast path: per-page TB index list.
        let tb_list: Vec<usize> = {
            let pages = self.pages.lock().unwrap();
            let mut list = Vec::new();
            if let Some(entry) = pages.get(&phys_page) {
                for &idx in &entry.tbs {
                    if idx < len {
                        let tb = self.get(idx);
                        if !tb.invalid.load(Ordering::Acquire)
                            && tb.gen.load(Ordering::Acquire) == gen
                        {
                            list.push(idx);
                        }
                    }
                }
            }
            list
        };
        if !tb_list.is_empty() {
            for idx in tb_list {
                self.invalidate(idx, code_buf, backend);
            }
            return;
        }
        // Fallback: full scan if refcount says there are
        // TBs on this page but the list was empty.
        if self.is_code_page(phys_page) {
            for i in 0..len {
                let tb = self.get(i);
                let matches_page = (tb.phys_pc >> 12) == phys_page
                    || tb.phys_pc2.is_some_and(|p2| (p2 >> 12) == phys_page);
                if !tb.invalid.load(Ordering::Acquire)
                    && tb.gen.load(Ordering::Acquire) == gen
                    && matches_page
                {
                    self.invalidate(i, code_buf, backend);
                }
            }
        }
    }

    /// Flush all TBs and reset the hash table.
    ///
    /// # Safety
    /// Caller must ensure no other threads are accessing TBs.
    pub unsafe fn flush(&self) {
        let tbs = &mut *self.tbs.get();
        tbs.clear();
        self.len.store(0, Ordering::Release);
        self.hash.lock().unwrap().fill(None);
        self.clear_all_code_pages();
    }

    // ── Code-page refcount ──────────────────────────

    /// Record a TB on `phys_page` and mark the page in the local bitmap
    /// and shared registry when transitioning from 0 to 1 active TBs.
    /// Returns `true` when `phys_page` newly transitioned from 0 to 1.
    pub fn mark_code_page(&self, phys_page: u64, tb_idx: usize) -> bool {
        let mut pages = self.pages.lock().unwrap();
        let entry = pages
            .entry(phys_page)
            .or_insert_with(|| PageEntry { tbs: Vec::new() });
        let was_empty = entry.tbs.is_empty();
        if !entry.tbs.contains(&tb_idx) {
            entry.tbs.push(tb_idx);
        }
        if was_empty {
            let idx = phys_page as usize;
            if idx < self.code_pages.len() {
                self.code_pages[idx].store(1, Ordering::Release);
            } else {
                self.has_high_pages.store(true, Ordering::Release);
            }
            if let Some(ref reg) = self.registry {
                reg.mark_code_page(phys_page);
            }
        }
        was_empty
    }

    /// Clear every active page tracked by this store and unmark each in
    /// the shared registry.
    fn clear_all_code_pages(&self) {
        let drained: Vec<u64> = {
            let mut pages = self.pages.lock().unwrap();
            let list: Vec<u64> = pages.keys().copied().collect();
            pages.clear();
            for &phys_page in &list {
                let idx = phys_page as usize;
                if idx < self.code_pages.len() {
                    self.code_pages[idx].store(0, Ordering::Release);
                }
            }
            self.has_high_pages.store(false, Ordering::Release);
            list
        };
        if let Some(ref reg) = self.registry {
            for phys_page in drained {
                reg.unmark_code_page(phys_page);
            }
        }
    }

    /// Check whether a physical page contains code TBs in this store.
    /// Lock-free for pages below 4 GiB.
    pub fn is_code_page(&self, phys_page: u64) -> bool {
        let idx = phys_page as usize;
        if idx < self.code_pages.len() {
            return self.code_pages[idx].load(Ordering::Acquire) > 0;
        }
        if !self.has_high_pages.load(Ordering::Acquire) {
            return false;
        }
        self.pages.lock().unwrap().contains_key(&phys_page)
    }

    /// Remove a TB from its per-page list and unmark the page when empty.
    fn unlink_and_dec_code_page(&self, phys_page: u64, tb_idx: usize) {
        let mut pages = self.pages.lock().unwrap();
        let Some(entry) = pages.get_mut(&phys_page) else {
            return;
        };
        let before = entry.tbs.len();
        entry.tbs.retain(|&idx| idx != tb_idx);
        if entry.tbs.len() == before {
            return;
        }
        if entry.tbs.is_empty() {
            pages.remove(&phys_page);
            let idx = phys_page as usize;
            if idx < self.code_pages.len() {
                self.code_pages[idx].store(0, Ordering::Release);
            } else if !pages
                .keys()
                .any(|&p| (p as usize) >= self.code_pages.len())
            {
                self.has_high_pages.store(false, Ordering::Release);
            }
            if let Some(ref reg) = self.registry {
                reg.unmark_code_page(phys_page);
            }
        }
    }

    /// Return a raw pointer to the code_pages array for
    /// embedding in the CPU struct (store helper lookup).
    pub fn code_pages_ptr(&self) -> *const AtomicU8 {
        self.code_pages.as_ptr()
    }

    /// Number of bytes in the code-page bitmap.
    pub fn code_pages_len(&self) -> usize {
        self.code_pages.len()
    }

    /// Read the current global generation counter.
    pub fn global_gen(&self) -> usize {
        self.global_gen.load(Ordering::Acquire)
    }

    pub fn len(&self) -> usize {
        self.len.load(Ordering::Acquire)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl Drop for TbStore {
    fn drop(&mut self) {
        self.clear_all_code_pages();
    }
}

impl Default for TbStore {
    fn default() -> Self {
        Self::new()
    }
}
