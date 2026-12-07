use std::cell::Cell;
use std::io;
use std::ptr;
use std::thread_local;

use crate::plat;

thread_local! {
    /// Nesting depth of write/patch scopes on this thread.
    static WRITE_DEPTH: Cell<usize> = const { Cell::new(0) };
    /// Union `[start, end)` of the byte ranges of every scope
    /// nested under the outermost one; `WRITE_RANGE_EMPTY` while
    /// nothing has been recorded.  Only meaningful while
    /// `WRITE_DEPTH > 0`.
    static WRITE_RANGE: Cell<(usize, usize)> =
        const { Cell::new(WRITE_RANGE_EMPTY) };
}

/// Value of `WRITE_RANGE` before any non-empty range is recorded.
const WRITE_RANGE_EMPTY: (usize, usize) = (usize::MAX, 0);

/// Default code buffer size: 16 MiB.
const DEFAULT_CODE_BUF_SIZE: usize = 16 * 1024 * 1024;

/// Safety margin below the code buffer ceiling.  Any
/// single guest instruction's host code must fit within
/// this amount.  Matches QEMU's HIGHWATER concept.
const HIGHWATER_MARGIN: usize = 1024;

/// The code buffer passed its highwater mark during emission.
#[derive(Debug)]
pub struct BufferFull;

/// JIT code buffer backed by OS-managed executable memory.
///
/// Manages a region of memory for writing and executing
/// generated host code.  Includes a *highwater* check:
/// when the write cursor passes `size - HIGHWATER_MARGIN`,
/// [`CodeBuffer::check_highwater`] reports [`BufferFull`]
/// and the translation is retried with fewer guest
/// instructions (QEMU's `tcg_raise_tb_overflow`
/// equivalent).
pub struct CodeBuffer {
    ptr: *mut u8,
    size: usize,
    offset: usize,
}

// SAFETY: CodeBuffer owns its memory exclusively.
// - emit_* methods require &mut self, serialized by translate_lock.
// - patch_* methods use &self; aligned u32 writes are atomic.
// - read methods (ptr_at, base_ptr) are inherently safe.
unsafe impl Send for CodeBuffer {}
unsafe impl Sync for CodeBuffer {}

impl CodeBuffer {
    /// Allocate a new code buffer of the given size
    /// (rounded up to page size).
    pub fn new(size: usize) -> io::Result<Self> {
        let page = plat::page_size();
        let size = (size + page - 1) & !(page - 1);
        if size == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "code buffer size must be non-zero",
            ));
        }
        // SAFETY: size is non-zero and page-aligned.
        let ptr = unsafe { plat::alloc_rwx(size)? };
        Ok(Self {
            ptr,
            size,
            offset: 0,
        })
    }

    /// Allocate with the default size (16 MiB).
    pub fn with_default_size() -> io::Result<Self> {
        Self::new(DEFAULT_CODE_BUF_SIZE)
    }

    /// Current write offset.
    #[inline]
    pub fn offset(&self) -> usize {
        self.offset
    }

    /// Total capacity in bytes.
    #[inline]
    pub fn capacity(&self) -> usize {
        self.size
    }

    /// Remaining writable bytes.
    #[inline]
    pub fn remaining(&self) -> usize {
        self.size - self.offset
    }

    /// Raw pointer to the start of the buffer.
    #[inline]
    pub fn base_ptr(&self) -> *const u8 {
        self.ptr as *const u8
    }

    /// Pointer to the current write position.
    #[inline]
    pub fn current_ptr(&self) -> *const u8 {
        // SAFETY: offset is always <= size.
        unsafe { self.ptr.add(self.offset) as *const u8 }
    }

    /// Pointer at a given offset.
    #[inline]
    pub fn ptr_at(&self, offset: usize) -> *const u8 {
        assert!(offset <= self.size);
        unsafe { self.ptr.add(offset) as *const u8 }
    }

    /// Set the write offset (e.g. to resume writing at a
    /// saved position).
    #[inline]
    pub fn set_offset(&mut self, offset: usize) {
        assert!(offset <= self.size);
        self.offset = offset;
    }

    // -- Write scopes (W^X) --
    //
    // All writes to the code buffer after creation must happen
    // inside a scope: [`CodeBuffer::write_scope`] for appending
    // new code, [`CodeBuffer::patch_scope`] for back-patching an
    // existing range.  Scopes are re-entrant per thread: only the
    // outermost scope calls [`plat::jit_write_begin`], and the
    // outermost scope calls [`plat::jit_write_end`] over the union
    // of all nested ranges.

    /// Run `f` in a write scope over the bytes appended by `f`.
    ///
    /// Records the offset before `f`, runs it, then ends the write
    /// scope over `[min, max)` of the before/after offsets (the
    /// offset may move backwards, e.g. on retry).  All writes to
    /// the code buffer after creation must happen inside a scope.
    pub fn write_scope<R>(
        &mut self,
        f: impl FnOnce(&mut CodeBuffer) -> R,
    ) -> R {
        let start = self.offset();
        let mut guard = ScopeGuard::enter(self.ptr, start, start);
        let result = f(self);
        guard.widen(start, self.offset());
        result
    }

    /// Run `f` in a write scope over the patch range
    /// `[offset, offset + len)`.
    ///
    /// All writes to the code buffer after creation must happen
    /// inside a scope; use this for back-patching emitted code.
    /// Takes `&self`: TB chaining patches the shared code buffer
    /// through `&self` from several vCPU threads, and the scope
    /// depth/range bookkeeping is thread-local state.
    pub fn patch_scope<R>(
        &self,
        offset: usize,
        len: usize,
        f: impl FnOnce(&CodeBuffer) -> R,
    ) -> R {
        let end = offset + len;
        assert!(end <= self.size, "patch scope past the code buffer");
        let _guard = ScopeGuard::enter(self.ptr, offset, end);
        f(self)
    }

    /// Check whether the write cursor has passed the
    /// highwater mark.  Called after emitting each guest
    /// instruction's host code.  Returns [`BufferFull`] when
    /// exceeded so that tb_gen_code can retry with fewer
    /// instructions.
    #[inline]
    pub fn check_highwater(&self) -> Result<(), BufferFull> {
        if self.offset + HIGHWATER_MARGIN > self.size {
            return Err(BufferFull);
        }
        Ok(())
    }

    // -- Emit methods --

    #[inline]
    pub fn emit_u8(&mut self, val: u8) {
        debug_assert_in_write_scope();
        debug_assert!(self.offset < self.size, "code buffer overflow");
        unsafe { self.ptr.add(self.offset).write(val) };
        self.offset += 1;
    }

    #[inline]
    pub fn emit_u16(&mut self, val: u16) {
        debug_assert_in_write_scope();
        debug_assert!(self.offset + 2 <= self.size, "code buffer overflow");
        unsafe { (self.ptr.add(self.offset) as *mut u16).write_unaligned(val) };
        self.offset += 2;
    }

    #[inline]
    pub fn emit_u32(&mut self, val: u32) {
        debug_assert_in_write_scope();
        debug_assert!(self.offset + 4 <= self.size, "code buffer overflow");
        unsafe { (self.ptr.add(self.offset) as *mut u32).write_unaligned(val) };
        self.offset += 4;
    }

    #[inline]
    pub fn emit_u64(&mut self, val: u64) {
        debug_assert_in_write_scope();
        debug_assert!(self.offset + 8 <= self.size, "code buffer overflow");
        unsafe { (self.ptr.add(self.offset) as *mut u64).write_unaligned(val) };
        self.offset += 8;
    }

    #[inline]
    pub fn emit_bytes(&mut self, data: &[u8]) {
        debug_assert_in_write_scope();
        assert!(
            self.offset + data.len() <= self.size,
            "code buffer overflow"
        );
        unsafe {
            ptr::copy_nonoverlapping(
                data.as_ptr(),
                self.ptr.add(self.offset),
                data.len(),
            );
        }
        self.offset += data.len();
    }

    /// Patch a u8 at the given offset (for back-patching
    /// jumps).
    #[inline]
    pub fn patch_u8(&self, offset: usize, val: u8) {
        debug_assert_in_write_scope();
        assert!(offset < self.size);
        unsafe { self.ptr.add(offset).write(val) };
    }

    /// Patch a u32 at the given offset.
    ///
    /// For 4-byte aligned addresses, uses an atomic store
    /// so concurrent readers (executing JIT code) see a
    /// consistent value.  Unaligned writes use a plain
    /// store (caller must ensure no concurrent readers for
    /// unaligned patches).
    #[inline]
    pub fn patch_u32(&self, offset: usize, val: u32) {
        debug_assert_in_write_scope();
        assert!(offset + 4 <= self.size);
        let ptr = unsafe { self.ptr.add(offset) };
        if (ptr as usize).is_multiple_of(4) {
            use std::sync::atomic::{AtomicU32, Ordering};
            // SAFETY: ptr is within our mapped region and
            // 4-byte aligned.
            let atomic = unsafe { &*(ptr as *const AtomicU32) };
            atomic.store(val, Ordering::Release);
        } else {
            unsafe { (ptr as *mut u32).write_unaligned(val) };
        }
    }

    /// Read a u32 at the given offset.
    #[inline]
    pub fn read_u32(&self, offset: usize) -> u32 {
        assert!(offset + 4 <= self.size);
        unsafe { (self.ptr.add(offset) as *const u32).read_unaligned() }
    }

    // -- Permission management (W^X) --

    /// Make the buffer executable and non-writable.
    pub fn set_executable(&self) -> io::Result<()> {
        plat::set_rx(self.ptr, self.size)
    }

    /// Make the buffer writable and non-executable.
    pub fn set_writable(&self) -> io::Result<()> {
        plat::set_rw(self.ptr, self.size)
    }

    /// Get the generated code as a byte slice (up to
    /// current offset).
    pub fn as_slice(&self) -> &[u8] {
        // SAFETY: ptr..ptr+offset has been written.
        unsafe { std::slice::from_raw_parts(self.ptr, self.offset) }
    }
}

/// One live write scope on this thread.
///
/// Entering records `[lo, hi)` in the thread's union range; the
/// outermost scope calls [`plat::jit_write_begin`].  Dropping the
/// guard widens the union by the guard's own range and, for the
/// outermost scope, calls [`plat::jit_write_end`] over the union of
/// every nested scope.  Running the exit from `Drop` restores the
/// thread's execute permission even when the scope body panics.
struct ScopeGuard {
    base: *const u8,
    lo: usize,
    hi: usize,
}

impl ScopeGuard {
    fn enter(base: *const u8, lo: usize, hi: usize) -> Self {
        let outer = WRITE_DEPTH.with(|d| {
            let depth = d.get();
            d.set(depth + 1);
            depth == 0
        });
        if outer {
            WRITE_RANGE.with(|r| r.set(WRITE_RANGE_EMPTY));
            plat::jit_write_begin();
        }
        widen_write_range(lo, hi);
        Self { base, lo, hi }
    }

    /// Extend this scope's range to cover `[lo, hi)` as well; the
    /// bounds may be given in either order.
    fn widen(&mut self, lo: usize, hi: usize) {
        self.lo = self.lo.min(lo).min(hi);
        self.hi = self.hi.max(lo).max(hi);
    }
}

impl Drop for ScopeGuard {
    fn drop(&mut self) {
        widen_write_range(self.lo, self.hi);
        let outer = WRITE_DEPTH.with(|d| {
            let depth = d.get() - 1;
            d.set(depth);
            depth == 0
        });
        if outer {
            let (lo, hi) = WRITE_RANGE.with(Cell::get);
            // Every recorded offset was bounds-checked against the
            // buffer size, so the pointer stays inside the mapping.
            if lo < hi {
                plat::jit_write_end(self.base.wrapping_add(lo), hi - lo);
            } else {
                plat::jit_write_end(self.base, 0);
            }
        }
    }
}

/// Nesting depth of write scopes on the calling thread.
pub fn write_scope_depth() -> usize {
    WRITE_DEPTH.with(Cell::get)
}

/// Union of the byte ranges covered by the outermost write scope
/// that is running, or most recently ran, on the calling thread;
/// `None` when that scope covered no bytes.
pub fn write_scope_range() -> Option<(usize, usize)> {
    let (lo, hi) = WRITE_RANGE.with(Cell::get);
    (lo < hi).then_some((lo, hi))
}

/// Widen the thread's union range by `[lo, hi)`; an empty range
/// records nothing.
fn widen_write_range(lo: usize, hi: usize) {
    if lo >= hi {
        return;
    }
    WRITE_RANGE.with(|r| {
        let (ulo, uhi) = r.get();
        r.set((ulo.min(lo), uhi.max(hi)));
    });
}

/// Assert that the calling thread is inside a write scope.
#[inline]
fn debug_assert_in_write_scope() {
    debug_assert!(
        WRITE_DEPTH.with(Cell::get) > 0,
        "code buffer written outside a write scope"
    );
}

impl Drop for CodeBuffer {
    fn drop(&mut self) {
        if !self.ptr.is_null() {
            // SAFETY: ptr/size were produced by alloc_rwx
            // in `new` and have not been modified since.
            unsafe { plat::free_rwx(self.ptr, self.size) }
        }
    }
}
