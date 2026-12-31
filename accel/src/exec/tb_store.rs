use std::cell::UnsafeCell;
use std::collections::HashMap;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use super::consistency::{CodePageRegistry, CODE_REFCOUNT_PAGES};
use crate::code_buffer::CodeBuffer;
use crate::ir::tb::{TranslationBlock, TB_HASH_SIZE};
use crate::HostCodeGen;

const MAX_TBS: usize = 65536;

struct PageEntry {
    tbs: Vec<usize>,
}

struct TbHashTable {
    buckets: Vec<Option<usize>>,
    next: Vec<Option<usize>>,
}

impl TbHashTable {
    fn new() -> Self {
        Self {
            buckets: vec![None; TB_HASH_SIZE],
            next: vec![None; MAX_TBS],
        }
    }

    fn clear(&mut self) {
        self.buckets.fill(None);
        self.next.fill(None);
    }
}

/// Thread-safe storage and hash-table lookup for TBs.
///
/// Uses a fixed-capacity boxed slice of `UnsafeCell<MaybeUninit<TB>>`
/// slots plus an `AtomicUsize` length so concurrent readers never race
/// against a non-atomic `Vec` length field during `alloc()`, and a
/// `Mutex` for hash table mutations.
///
/// Also maintains a per-page reference count: the count is
/// incremented when a TB is created on that page and
/// decremented when the TB is invalidated.  A count > 0 means
/// the page contains at least one valid TB.  The store helper
/// checks this lock-free to decide whether a write needs dirty
/// tracking -- replacing the old clear-and-rebuild bitmap
/// approach with O(1) incremental updates.
// COUPLED: scripts/gdb/helper/runtime.py
pub struct TbStore {
    tbs: Box<[UnsafeCell<MaybeUninit<TranslationBlock>>]>,
    len: AtomicUsize,
    hash: Mutex<TbHashTable>,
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
    /// Separates concurrent public TB reads/invalidations (`read`) from
    /// destructive `flush()` (`write`), even when `TbStore` is accessed
    /// directly without `SharedState::code_cache_lock`.
    flush_lock: RwLock<()>,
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
// - `tbs` is a fixed-capacity boxed slice of `UnsafeCell<MaybeUninit<TB>>`.
//   `alloc()` writes to `tbs[idx]` under `translate_lock` (and
//   `flush_lock.read()`) before publishing `len = idx + 1` with Release;
//   readers Acquire `len` and only access initialized slots `idx < len`.
// - `flush()` takes `flush_lock.write()` to exclude all concurrent readers
//   and allocators before resetting `len` and dropping initialized slots.
// - `hash` and `pages` are protected by their own Mutexes.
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
        let mut slots = Vec::with_capacity(MAX_TBS);
        for _ in 0..MAX_TBS {
            slots.push(UnsafeCell::new(MaybeUninit::uninit()));
        }
        let mut cp = Vec::with_capacity(CODE_REFCOUNT_PAGES);
        for _ in 0..CODE_REFCOUNT_PAGES {
            cp.push(AtomicU8::new(0));
        }
        Self {
            tbs: slots.into_boxed_slice(),
            len: AtomicUsize::new(0),
            hash: Mutex::new(TbHashTable::new()),
            code_pages: cp,
            has_high_pages: AtomicBool::new(false),
            pages: Mutex::new(HashMap::new()),
            registry,
            global_gen: AtomicUsize::new(1),
            chain_lock: Mutex::new(()),
            flush_lock: RwLock::new(()),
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
        let _flush = self.flush_lock.read().unwrap();
        let len = self.len.load(Ordering::Acquire);
        if src >= len || dst >= len {
            return ChainOutcome::Skipped;
        }
        let src_tb = self.get(src);
        let jmp_off = match src_tb.jmp_insn_offset[slot] {
            Some(off) => off as usize,
            None => return ChainOutcome::Skipped,
        };
        let dst_tb = self.get(dst);
        // Atomic and single-step TBs must enter and exit through
        // cpu_exec_loop so locking and single-step isolation hold.
        // Direct goto_tb chains stay within one 4 KiB page (matching QEMU
        // TCG's use_goto_tb rule) so sfence.vma / satp remappings only need
        // to flush virtual jump caches rather than the entire TB store.
        if src_tb.contains_atomic
            || dst_tb.contains_atomic
            || src_tb.cflags != 0
            || dst_tb.cflags != 0
            || src_tb.ram_id != dst_tb.ram_id
            || src_tb.ram_base != dst_tb.ram_base
            || (src_tb.pc >> 12) != (dst_tb.pc >> 12)
            || (src_tb.phys_pc >> 12) != (dst_tb.phys_pc >> 12)
            || src_tb.phys_pc2.is_some()
            || dst_tb.phys_pc2.is_some()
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
        backend.patch_jump(
            code_buf,
            jmp_off,
            dst_tb.host_offset.load(Ordering::Acquire),
        );
        ChainOutcome::Patched
    }

    /// Return the next TB slot index to be assigned on [`publish`](Self::publish),
    /// without advancing `len` or exposing an uninitialized slot to readers.
    ///
    /// Caller must hold `translate_lock`.
    pub(crate) fn next_slot(&self) -> Option<usize> {
        let idx = self.len.load(Ordering::Relaxed);
        (idx < self.tbs.len()).then_some(idx)
    }

    /// Atomically verify `global_gen == expected_gen`, write a fully
    /// initialized `TranslationBlock` into `expected_idx`, publish `len`, and
    /// (when `mark_pages` is true) register its physical code pages under
    /// `self.pages` lock so a concurrent [`invalidate_all`](Self::invalidate_all)
    /// can neither leave a stale TB published nor lose a newly marked code page.
    ///
    /// Returns `Some((tb_idx, flush_tlb))` on success, or `None` if
    /// `global_gen` advanced before publication (caller must rewind and retry).
    ///
    /// # Safety
    /// Caller must hold `translate_lock` exclusively.
    pub(crate) unsafe fn publish_if_gen(
        &self,
        expected_idx: usize,
        expected_gen: usize,
        tb: TranslationBlock,
        mark_pages: bool,
    ) -> Option<(usize, bool)> {
        let _flush = self.flush_lock.read().unwrap();
        let mut pages = self.pages.lock().unwrap();
        if self.global_gen.load(Ordering::Acquire) != expected_gen {
            return None;
        }
        let idx = self.len.load(Ordering::Relaxed);
        assert_eq!(
            idx, expected_idx,
            "TbStore::publish_if_gen slot mismatch: expected {expected_idx}, got {idx}"
        );
        assert!(idx < self.tbs.len(), "TbStore capacity exceeded");
        let phys_pc = tb.phys_pc;
        let phys_pc2 = tb.phys_pc2;
        (*self.tbs[idx].get()).write(tb);
        self.len.store(idx + 1, Ordering::Release);

        let mut flush_tlb = false;
        if mark_pages {
            let page1 = phys_pc >> 12;
            flush_tlb |= self.mark_code_page_locked(&mut pages, page1, idx);
            if let Some(p2) = phys_pc2 {
                let page2 = p2 >> 12;
                if page2 != page1 {
                    flush_tlb |=
                        self.mark_code_page_locked(&mut pages, page2, idx);
                }
            }
        }
        Some((idx, flush_tlb))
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
        let _flush = self.flush_lock.read().unwrap();
        let idx = self.len.load(Ordering::Relaxed);
        if idx >= self.tbs.len() {
            return None;
        }
        // SAFETY: Caller holds `translate_lock` (unique writer to slot `idx`),
        // `flush_lock.read()` blocks concurrent `flush()`, and `idx >= len` so
        // no reader can access `self.tbs[idx]` until `len` is published below.
        (*self.tbs[idx].get()).write(TranslationBlock::new(pc, flags, cflags));
        // Publish the new length so readers can see slot `idx`.
        self.len.store(idx + 1, Ordering::Release);
        Some(idx)
    }

    /// Get a shared reference to a TB by index (crate-internal so callers
    /// cannot hold `&TranslationBlock` across `reset_code_cache`).
    #[inline]
    pub(crate) fn get(&self, idx: usize) -> &TranslationBlock {
        let len = self.len.load(Ordering::Acquire);
        assert!(idx < len, "TB index {idx} out of bounds (len {len})");
        // SAFETY: `idx < len`, and slot `idx` was initialized before `len` was
        // published with Release ordering in `alloc()`. Callers hold
        // `code_cache_lock.read()`, `flush_lock.read()`, or `translate_lock`.
        unsafe { (*self.tbs[idx].get()).assume_init_ref() }
    }

    /// Return the host code-buffer offset of TB `idx`, if in bounds.
    #[must_use]
    pub fn host_offset(&self, idx: usize) -> Option<usize> {
        let _flush = self.flush_lock.read().unwrap();
        let len = self.len.load(Ordering::Acquire);
        if idx >= len {
            return None;
        }
        // SAFETY: `flush_lock.read()` prevents concurrent `flush()`, `idx < len`
        // guarantees slot `idx` is initialized, and `host_offset` is atomic.
        unsafe {
            Some(
                (*self.tbs[idx].get())
                    .assume_init_ref()
                    .host_offset
                    .load(Ordering::Acquire),
            )
        }
    }

    /// Return whether TB `idx` has been marked invalid, or `None` if out of
    /// bounds.
    #[must_use]
    pub fn is_invalid(&self, idx: usize) -> Option<bool> {
        let _flush = self.flush_lock.read().unwrap();
        let len = self.len.load(Ordering::Acquire);
        if idx >= len {
            return None;
        }
        // SAFETY: `flush_lock.read()` prevents concurrent `flush()`, `idx < len`
        // guarantees slot `idx` is initialized, and `invalid` is atomic.
        unsafe {
            Some(
                (*self.tbs[idx].get())
                    .assume_init_ref()
                    .invalid
                    .load(Ordering::Acquire),
            )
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
        (*self.tbs[idx].get()).assume_init_mut()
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
        self.lookup_inner(pc, flags, cflags, None, None)
    }

    /// Lookup a valid TB by `(pc, flags, cflags)` that also matches exact
    /// guest RAM identity `(ram_id, ram_base)` and physical PC.
    pub(crate) fn lookup_with_cflags_and_ram(
        &self,
        pc: u64,
        flags: u32,
        cflags: u32,
        ram_id: u64,
        ram_base: u64,
        phys_pc: u64,
    ) -> Option<usize> {
        self.lookup_inner(
            pc,
            flags,
            cflags,
            Some((ram_id, ram_base)),
            Some(phys_pc),
        )
    }

    fn lookup_inner(
        &self,
        pc: u64,
        flags: u32,
        cflags: u32,
        ram_identity: Option<(u64, u64)>,
        phys_pc: Option<u64>,
    ) -> Option<usize> {
        let _flush = self.flush_lock.read().unwrap();
        let gen = self.global_gen.load(Ordering::Acquire);
        let hash = self.hash.lock().unwrap();
        let bucket = TranslationBlock::hash(pc, flags);
        let mut cur = hash.buckets[bucket];
        while let Some(idx) = cur {
            let tb = self.get(idx);
            let ram_ok = ram_identity.is_none_or(|(rid, rbase)| {
                tb.ram_id == rid && tb.ram_base == rbase
            });
            let phys_ok = phys_pc.is_none_or(|p| tb.phys_pc == p);
            if tb.gen.load(Ordering::Acquire) == gen
                && !tb.invalid.load(Ordering::Acquire)
                && tb.pc == pc
                && tb.flags == flags
                && tb.cflags == cflags
                && ram_ok
                && phys_ok
            {
                return Some(idx);
            }
            cur = hash.next[idx];
        }
        None
    }

    /// Insert a TB into the hash table (prepend to bucket).
    pub fn insert(&self, tb_idx: usize) {
        let _flush = self.flush_lock.read().unwrap();
        let tb = self.get(tb_idx);
        let pc = tb.pc;
        let flags = tb.flags;
        let bucket = TranslationBlock::hash(pc, flags);
        let mut hash = self.hash.lock().unwrap();
        hash.next[tb_idx] = hash.buckets[bucket];
        hash.buckets[bucket] = Some(tb_idx);
    }

    /// Mark a TB as invalid, unlink all chained jumps, and
    /// remove it from the hash chain.
    pub fn invalidate<B: HostCodeGen>(
        &self,
        tb_idx: usize,
        code_buf: &CodeBuffer,
        backend: &B,
    ) {
        let _flush = self.flush_lock.read().unwrap();
        self.invalidate_locked(tb_idx, code_buf, backend);
    }

    fn invalidate_locked<B: HostCodeGen>(
        &self,
        tb_idx: usize,
        code_buf: &CodeBuffer,
        backend: &B,
    ) {
        if tb_idx >= self.len.load(Ordering::Acquire) {
            return;
        }
        let tb = self.get(tb_idx);
        if tb.gen.load(Ordering::Acquire) == 0 {
            return;
        }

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

        // 3. Remove from hash chain (link storage lives inside `hash` Mutex,
        // avoiding any `&mut TranslationBlock` aliasing concurrent readers).
        let pc = tb.pc;
        let flags = tb.flags;
        let bucket = TranslationBlock::hash(pc, flags);
        let mut hash = self.hash.lock().unwrap();
        let mut prev: Option<usize> = None;
        let mut cur = hash.buckets[bucket];
        while let Some(idx) = cur {
            if idx == tb_idx {
                let next = hash.next[idx];
                if let Some(p) = prev {
                    hash.next[p] = next;
                } else {
                    hash.buckets[bucket] = next;
                }
                hash.next[idx] = None;
                return;
            }
            prev = cur;
            cur = hash.next[idx];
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
        // Hold `pages` across the generation bump and page-table drain so
        // `publish_if_gen` cannot publish a TB with the old generation or have
        // its newly registered code pages wiped by a racing clear.
        let mut pages = self.pages.lock().unwrap();
        let old = self.global_gen.fetch_add(1, Ordering::SeqCst);
        // Avoid wrap-around to 0 (reserved for new TBs).
        if old + 1 == 0 {
            self.global_gen.store(1, Ordering::SeqCst);
        }
        self.clear_all_code_pages_locked(&mut pages);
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
        let _flush = self.flush_lock.read().unwrap();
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
                self.invalidate_locked(idx, code_buf, backend);
            }
            return;
        }
        // Fallback: full scan if refcount says there are
        // TBs on this page but the list was empty.
        // Acquire `tb.gen == gen` BEFORE reading non-atomic `phys_pc`/`phys_pc2`
        // so we establish happens-before with the Release store that publishes
        // a newly translated TB.
        if self.is_code_page(phys_page) {
            for i in 0..len {
                let tb = self.get(i);
                if tb.gen.load(Ordering::Acquire) == gen
                    && !tb.invalid.load(Ordering::Acquire)
                {
                    let matches_page = (tb.phys_pc >> 12) == phys_page
                        || tb
                            .phys_pc2
                            .is_some_and(|p2| (p2 >> 12) == phys_page);
                    if matches_page {
                        self.invalidate_locked(i, code_buf, backend);
                    }
                }
            }
        }
    }

    /// Flush all TBs and reset the hash table.
    ///
    /// # Safety
    /// Caller must ensure no other threads hold borrowed `&TranslationBlock`
    /// references (e.g. via `SharedState::code_cache_lock`) or execute JIT
    /// code referencing the flushed entries.
    pub unsafe fn flush(&self) {
        let _flush = self.flush_lock.write().unwrap();
        let old_len = self.len.swap(0, Ordering::SeqCst);
        for slot in &self.tbs[..old_len] {
            (*slot.get()).assume_init_drop();
        }
        self.hash.lock().unwrap().clear();
        self.clear_all_code_pages();
    }

    // ── Code-page refcount ──────────────────────────

    /// Record a TB on `phys_page` and mark the page in the local bitmap
    /// and shared registry when transitioning from 0 to 1 active TBs.
    /// Returns `true` when `phys_page` newly transitioned from 0 to 1.
    pub fn mark_code_page(&self, phys_page: u64, tb_idx: usize) -> bool {
        let mut pages = self.pages.lock().unwrap();
        self.mark_code_page_locked(&mut pages, phys_page, tb_idx)
    }

    fn mark_code_page_locked(
        &self,
        pages: &mut HashMap<u64, PageEntry>,
        phys_page: u64,
        tb_idx: usize,
    ) -> bool {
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
        let mut pages = self.pages.lock().unwrap();
        self.clear_all_code_pages_locked(&mut pages);
    }

    fn clear_all_code_pages_locked(&self, pages: &mut HashMap<u64, PageEntry>) {
        let list: Vec<u64> = pages.keys().copied().collect();
        pages.clear();
        for &phys_page in &list {
            let idx = phys_page as usize;
            if idx < self.code_pages.len() {
                self.code_pages[idx].store(0, Ordering::Release);
            }
        }
        self.has_high_pages.store(false, Ordering::Release);
        if let Some(ref reg) = self.registry {
            for phys_page in list {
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
        let len = *self.len.get_mut();
        for slot in &mut self.tbs[..len] {
            // SAFETY: `&mut self` guarantees exclusive access and slots
            // `0..len` are initialized.
            unsafe { slot.get_mut().assume_init_drop() };
        }
        self.clear_all_code_pages();
    }
}

impl Default for TbStore {
    fn default() -> Self {
        Self::new()
    }
}
