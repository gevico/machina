//! Platform-level consistency primitives shared across JIT engines.
//!
//! Multiple execution engines (for example, heterogeneous RISC-V and
//! LoongArch clusters sharing guest RAM) share one [`AtomicTbLock`] to
//! serialize guest atomic operations and one [`CodePageRegistry`] to
//! track code pages and broadcast self-modifying-code invalidations.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, Weak};

/// Number of 4 KiB physical pages covered by the lock-free bitmap
/// (1M pages = 4 GiB).
pub const CODE_REFCOUNT_PAGES: usize = 1 << 20;

static NEXT_THREAD_ID: AtomicU64 = AtomicU64::new(1);

thread_local! {
    static CURRENT_THREAD_ID: u64 =
        NEXT_THREAD_ID.fetch_add(1, Ordering::Relaxed);
}

#[inline]
fn current_thread_id() -> u64 {
    CURRENT_THREAD_ID.with(|&id| id)
}

/// Weak exit-request callback registered for a sibling hart.
type PeerWaker = Weak<dyn Fn() + Send + Sync>;

/// Platform-wide spin lock serializing guest atomic operations across
/// all engines and clusters, plus a shared LR/SC reservation table.
pub struct AtomicTbLock {
    /// Owning thread ID (0 = unlocked, nonzero = locked by that thread).
    owner: AtomicU64,
    /// Number of currently active LR/SC reservations (fast-path check).
    active_reservations: AtomicU64,
    /// Monotonically incremented whenever a new reservation is installed
    /// so sibling harts flush writable TLB tags on reserved pages.
    reservation_epoch: AtomicU64,
    /// Active `(owner_key, cache_line_pa)` reservations.
    reservations: Mutex<Vec<(u64, u64)>>,
    /// Weak exit-request handles of sibling harts to break goto_tb chains
    /// when a new reservation is installed.
    peer_wakers: Mutex<Vec<(u64, PeerWaker)>>,
}

/// Guard releasing an [`AtomicTbLock`] when dropped.
pub struct AtomicTbLockGuard<'a> {
    lock: &'a AtomicTbLock,
}

/// Shareable handle to a platform-wide [`AtomicTbLock`].
pub type SharedAtomicLock = Arc<AtomicTbLock>;

/// Reservation granule size (64-byte cache line).
pub const RESERVATION_GRANULE_MASK: u64 = !63u64;

impl AtomicTbLock {
    pub fn new() -> Self {
        Self {
            owner: AtomicU64::new(0),
            active_reservations: AtomicU64::new(0),
            reservation_epoch: AtomicU64::new(0),
            reservations: Mutex::new(Vec::new()),
            peer_wakers: Mutex::new(Vec::new()),
        }
    }

    /// Register a hart's exit-request handle so installing an LR reservation
    /// on another hart can interrupt running goto_tb loops and force writable
    /// TLB entries on the reserved page through the store helper.
    pub fn register_peer_waker(
        &self,
        owner_key: u64,
        waker: Weak<dyn Fn() + Send + Sync>,
    ) {
        let mut peers = self.peer_wakers.lock().unwrap();
        peers.retain(|(k, w)| *k != owner_key && w.strong_count() > 0);
        peers.push((owner_key, waker));
    }

    /// Return current reservation epoch for fast TLB staleness checks.
    #[inline]
    pub fn reservation_epoch(&self) -> u64 {
        self.reservation_epoch.load(Ordering::SeqCst)
    }

    /// Return true if any hart currently holds a live LR/SC reservation.
    #[inline]
    pub fn has_active_reservations(&self) -> bool {
        self.active_reservations.load(Ordering::Acquire) != 0
    }

    /// Return true if any active reservation lies within the 4 KiB page
    /// `phys_page` (`pa >> 12`).
    pub fn is_page_reserved(&self, phys_page: u64) -> bool {
        if !self.has_active_reservations() {
            return false;
        }
        let table = self.reservations.lock().unwrap();
        table.iter().any(|&(_, line)| (line >> 12) == phys_page)
    }

    /// Bump the shared reservation/TLB epoch and wake all sibling harts so
    /// cached writable TLB entries for newly translated code pages are
    /// invalidated and refilled with `TLB_NOTDIRTY_BIT`.
    pub fn notify_tlb_write_flush(&self) {
        self.reservation_epoch.fetch_add(1, Ordering::SeqCst);
        let targets: Vec<Arc<dyn Fn() + Send + Sync>> = {
            let mut peers = self.peer_wakers.lock().unwrap();
            let mut live = Vec::new();
            peers.retain(|(_, weak)| match weak.upgrade() {
                Some(cb) => {
                    live.push(cb);
                    true
                }
                None => false,
            });
            live
        };
        for cb in targets {
            cb();
        }
    }

    /// Record or replace the LR reservation for `owner_key` at `phys_addr`.
    pub fn reserve(&self, owner_key: u64, phys_addr: u64) {
        let line = phys_addr & RESERVATION_GRANULE_MASK;
        {
            let mut table = self.reservations.lock().unwrap();
            if let Some(entry) = table.iter_mut().find(|(k, _)| *k == owner_key)
            {
                entry.1 = line;
            } else {
                table.push((owner_key, line));
                self.active_reservations
                    .store(table.len() as u64, Ordering::Release);
            }
        }
        self.reservation_epoch.fetch_add(1, Ordering::SeqCst);
        // Wake sibling harts so they flush writable TLB tags on this page.
        let targets: Vec<Arc<dyn Fn() + Send + Sync>> = {
            let mut peers = self.peer_wakers.lock().unwrap();
            let mut live = Vec::new();
            peers.retain(|(k, weak)| match weak.upgrade() {
                Some(cb) => {
                    if *k != owner_key {
                        live.push(cb);
                    }
                    true
                }
                None => false,
            });
            live
        };
        for cb in targets {
            cb();
        }
    }

    /// Return true if `owner_key` currently holds an uninvalidated reservation
    /// covering `phys_addr`'s 64-byte granule, without consuming it.
    ///
    /// Used by SC implementations while holding the lock so
    /// `active_reservations` remains non-zero across the read-compare-write
    /// critical section until `clear_reservation` runs at completion.
    pub fn has_reservation(&self, owner_key: u64, phys_addr: u64) -> bool {
        let line = phys_addr & RESERVATION_GRANULE_MASK;
        let table = self.reservations.lock().unwrap();
        table
            .iter()
            .any(|&(k, reserved_line)| k == owner_key && reserved_line == line)
    }

    /// Check and consume `owner_key`'s reservation for `phys_addr`.
    /// Returns true only if `owner_key` still holds an uninvalidated
    /// reservation on `phys_addr`'s 64-byte granule.
    pub fn consume_reservation(&self, owner_key: u64, phys_addr: u64) -> bool {
        let line = phys_addr & RESERVATION_GRANULE_MASK;
        let mut table = self.reservations.lock().unwrap();
        let mut matched = false;
        table.retain(|&(k, reserved_line)| {
            if k == owner_key {
                if reserved_line == line {
                    matched = true;
                }
                false
            } else {
                true
            }
        });
        self.active_reservations
            .store(table.len() as u64, Ordering::Release);
        matched
    }

    /// Clear any reservation held by `owner_key`.
    pub fn clear_reservation(&self, owner_key: u64) {
        if !self.has_active_reservations() {
            return;
        }
        let mut table = self.reservations.lock().unwrap();
        table.retain(|&(k, _)| k != owner_key);
        self.active_reservations
            .store(table.len() as u64, Ordering::Release);
    }

    /// Invalidate all reservations covering `phys_addr`'s 64-byte granule.
    pub fn invalidate_line(&self, phys_addr: u64) {
        if !self.has_active_reservations() {
            return;
        }
        let line = phys_addr & RESERVATION_GRANULE_MASK;
        let mut table = self.reservations.lock().unwrap();
        table.retain(|&(_, reserved_line)| reserved_line != line);
        self.active_reservations
            .store(table.len() as u64, Ordering::Release);
    }

    /// Invalidate all 64-byte reservation granules overlapping `[pa, pa + len)`.
    pub fn invalidate_range(&self, pa: u64, len: usize) {
        if len == 0 || !self.has_active_reservations() {
            return;
        }
        let first = pa & RESERVATION_GRANULE_MASK;
        let last =
            pa.saturating_add((len - 1) as u64) & RESERVATION_GRANULE_MASK;
        let mut table = self.reservations.lock().unwrap();
        table.retain(|&(_, reserved_line)| {
            reserved_line < first || reserved_line > last
        });
        self.active_reservations
            .store(table.len() as u64, Ordering::Release);
    }

    /// Acquire the lock exclusively. Non-reentrant.
    pub fn lock(&self) -> AtomicTbLockGuard<'_> {
        let tid = current_thread_id();
        let mut spins = 0usize;
        while self
            .owner
            .compare_exchange(0, tid, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            std::hint::spin_loop();
            spins = spins.wrapping_add(1);
            if spins.is_multiple_of(64) {
                std::thread::yield_now();
            }
        }
        AtomicTbLockGuard { lock: self }
    }

    /// Attempt to acquire the lock without blocking. Fails if held by
    /// any thread, including the current thread.
    pub fn try_lock(&self) -> Result<AtomicTbLockGuard<'_>, &'static str> {
        let tid = current_thread_id();
        self.owner
            .compare_exchange(0, tid, Ordering::Acquire, Ordering::Relaxed)
            .map(|_| AtomicTbLockGuard { lock: self })
            .map_err(|_| "WouldBlock")
    }

    /// Return true if the current thread currently holds this lock.
    pub fn is_held_by_current_thread(&self) -> bool {
        self.owner.load(Ordering::Relaxed) == current_thread_id()
    }

    /// Acquire the lock unless the current thread already holds it.
    ///
    /// Used by JIT helpers (such as RISC-V LR/SC/AMO) that normally run
    /// inside an atomic TB already protected by `cpu_exec_loop`, while
    /// still synchronizing direct helper invocations outside the loop.
    pub fn lock_if_not_held(&self) -> Option<AtomicTbLockGuard<'_>> {
        if self.is_held_by_current_thread() {
            None
        } else {
            Some(self.lock())
        }
    }

    pub(crate) fn force_unlock(&self) {
        self.owner.store(0, Ordering::Release);
    }
}

impl Default for AtomicTbLock {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for AtomicTbLockGuard<'_> {
    fn drop(&mut self) {
        self.lock.force_unlock();
    }
}

/// Engine endpoint notified by [`CodePageRegistry`] when a tracked
/// guest physical page is modified.
pub trait CodePageInvalidator: Send + Sync {
    /// Invalidate all TBs covering `phys_page` in this engine.
    fn invalidate_code_page(&self, phys_page: u64);
}

/// Platform-wide registry tracking guest physical pages that hold
/// translated code in any registered engine.
///
/// Store helpers inspect the lock-free bitmap (`bitmap_ptr` /
/// `bitmap_len`) to detect writes to pages translated by *any* engine.
/// When a tracked page is written, [`CodePageRegistry::notify_write`]
/// broadcasts invalidation to every live registered engine.
pub struct CodePageRegistry {
    /// Per-page count of engines with active TBs on pages < 4 GiB.
    code_pages: Vec<AtomicU8>,
    /// Fast flag set whenever any page >= `CODE_REFCOUNT_PAGES` is active.
    has_high_pages: AtomicBool,
    /// Per-page engine count for physical pages >= `CODE_REFCOUNT_PAGES`.
    high_pages: Mutex<HashMap<u64, u32>>,
    /// Registered engines kept as weak references to avoid Arc cycles.
    engines: Mutex<Vec<Weak<dyn CodePageInvalidator>>>,
}

impl CodePageRegistry {
    pub fn new() -> Self {
        let mut cp = Vec::with_capacity(CODE_REFCOUNT_PAGES);
        for _ in 0..CODE_REFCOUNT_PAGES {
            cp.push(AtomicU8::new(0));
        }
        Self {
            code_pages: cp,
            has_high_pages: AtomicBool::new(false),
            high_pages: Mutex::new(HashMap::new()),
            engines: Mutex::new(Vec::new()),
        }
    }

    /// Register an engine to receive cross-engine code-page invalidations.
    pub fn register(&self, engine: Weak<dyn CodePageInvalidator>) {
        let mut engines = self.engines.lock().unwrap();
        engines.retain(|entry| entry.strong_count() > 0);
        engines.push(engine);
    }

    /// Number of live engines currently registered.
    pub fn registered_count(&self) -> usize {
        let mut engines = self.engines.lock().unwrap();
        engines.retain(|entry| entry.strong_count() > 0);
        engines.len()
    }

    /// Record that one more engine now has translated code on `phys_page`.
    pub fn mark_code_page(&self, phys_page: u64) {
        let idx = phys_page as usize;
        if idx < self.code_pages.len() {
            let atom = &self.code_pages[idx];
            let mut cur = atom.load(Ordering::Relaxed);
            while let Err(actual) = atom.compare_exchange_weak(
                cur,
                cur.saturating_add(1),
                Ordering::Release,
                Ordering::Relaxed,
            ) {
                cur = actual;
            }
            return;
        }
        let mut high = self.high_pages.lock().unwrap();
        let entry = high.entry(phys_page).or_insert(0);
        *entry = entry.saturating_add(1);
        self.has_high_pages.store(true, Ordering::Release);
    }

    /// Record that an engine no longer has translated code on `phys_page`.
    pub fn unmark_code_page(&self, phys_page: u64) {
        let idx = phys_page as usize;
        if idx < self.code_pages.len() {
            let atom = &self.code_pages[idx];
            let mut cur = atom.load(Ordering::Relaxed);
            while let Err(actual) = atom.compare_exchange_weak(
                cur,
                cur.saturating_sub(1),
                Ordering::Release,
                Ordering::Relaxed,
            ) {
                cur = actual;
            }
            return;
        }
        let mut high = self.high_pages.lock().unwrap();
        if let Some(count) = high.get_mut(&phys_page) {
            if *count <= 1 {
                high.remove(&phys_page);
            } else {
                *count -= 1;
            }
        }
        if high.is_empty() {
            self.has_high_pages.store(false, Ordering::Release);
        }
    }

    /// Return true if any engine currently holds translated code on
    /// `phys_page`. Lock-free for pages below 4 GiB.
    pub fn is_code_page(&self, phys_page: u64) -> bool {
        let idx = phys_page as usize;
        if idx < self.code_pages.len() {
            return self.code_pages[idx].load(Ordering::Acquire) > 0;
        }
        if !self.has_high_pages.load(Ordering::Acquire) {
            return false;
        }
        self.high_pages.lock().unwrap().contains_key(&phys_page)
    }

    /// Notify all live registered engines that `phys_page` was written.
    ///
    /// Releases the internal registry lock before invoking any engine
    /// callback to preserve lock ordering and prevent deadlocks.
    pub fn notify_write(&self, phys_page: u64) {
        let targets: Vec<Arc<dyn CodePageInvalidator>> = {
            let mut engines = self.engines.lock().unwrap();
            let mut live = Vec::with_capacity(engines.len());
            engines.retain(|weak| match weak.upgrade() {
                Some(arc) => {
                    live.push(arc);
                    true
                }
                None => false,
            });
            live
        };
        for engine in targets {
            engine.invalidate_code_page(phys_page);
        }
    }

    /// Notify all live registered engines that every tracked code page
    /// overlapping `[start_pa, end_pa)` was replaced (for example, when guest
    /// RAM backing is swapped at the same physical base address).
    pub fn invalidate_phys_range(&self, start_pa: u64, end_pa: u64) {
        if end_pa <= start_pa {
            return;
        }
        let first_page = start_pa >> 12;
        let last_page = (end_pa - 1) >> 12;
        let mut active_pages = Vec::new();

        let low_cap = self.code_pages.len() as u64;
        if first_page < low_cap {
            let low_end = last_page.min(low_cap - 1);
            for page in first_page..=low_end {
                if self.code_pages[page as usize].load(Ordering::Acquire) > 0 {
                    active_pages.push(page);
                }
            }
        }

        if last_page >= low_cap && self.has_high_pages.load(Ordering::Acquire) {
            let high = self.high_pages.lock().unwrap();
            for (&page, &count) in high.iter() {
                if count > 0 && page >= first_page && page <= last_page {
                    active_pages.push(page);
                }
            }
        }

        for page in active_pages {
            self.notify_write(page);
        }
    }

    /// Raw pointer to the lock-free code-page bitmap for JIT store helpers.
    pub fn bitmap_ptr(&self) -> *const AtomicU8 {
        self.code_pages.as_ptr()
    }

    /// Number of entries in the lock-free code-page bitmap.
    pub fn bitmap_len(&self) -> usize {
        self.code_pages.len()
    }
}

impl Default for CodePageRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// Platform-level consistency handles shared by all engines in a machine.
#[derive(Clone)]
pub struct PlatformConsistency {
    pub atomic_lock: SharedAtomicLock,
    pub code_pages: Arc<CodePageRegistry>,
}

impl PlatformConsistency {
    pub fn new() -> Self {
        Self {
            atomic_lock: Arc::new(AtomicTbLock::new()),
            code_pages: Arc::new(CodePageRegistry::new()),
        }
    }

    pub fn from_parts(
        atomic_lock: SharedAtomicLock,
        code_pages: Arc<CodePageRegistry>,
    ) -> Self {
        Self {
            atomic_lock,
            code_pages,
        }
    }
}

impl Default for PlatformConsistency {
    fn default() -> Self {
        Self::new()
    }
}
