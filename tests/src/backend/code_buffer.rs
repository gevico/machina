use machina_accel::code_buffer::CodeBuffer;

#[test]
fn test_emit_and_read() {
    let mut buf = CodeBuffer::new(4096).unwrap();
    buf.write_scope(|b| {
        b.emit_u8(0x90); // NOP
        b.emit_u32(0xDEADBEEF);
    });
    assert_eq!(buf.offset(), 5);
    assert_eq!(buf.as_slice()[0], 0x90);
    assert_eq!(buf.read_u32(1), 0xDEADBEEF);
}

#[test]
fn test_patch() {
    let mut buf = CodeBuffer::new(4096).unwrap();
    buf.write_scope(|b| b.emit_u32(0));
    buf.patch_scope(0, 4, |b| b.patch_u32(0, 0x12345678));
    assert_eq!(buf.read_u32(0), 0x12345678);
}

#[test]
fn test_permissions() {
    let buf = CodeBuffer::new(4096).unwrap();
    buf.set_executable().unwrap();
    buf.set_writable().unwrap();
    // Leave the thread in execute mode so subsequent JIT tests on
    // macOS arm64 (MAP_JIT per-thread write protection) stay valid.
    buf.set_executable().unwrap();
}

#[test]
fn test_write_scope_returns_closure_value() {
    let mut buf = CodeBuffer::new(4096).unwrap();
    let value = buf.write_scope(|b| {
        b.emit_u8(0x90); // NOP
        42
    });
    assert_eq!(value, 42);
    assert_eq!(buf.offset(), 1);
    assert_eq!(buf.as_slice()[0], 0x90);
}

#[test]
fn test_write_scope_bytes_read_back() {
    let mut buf = CodeBuffer::new(4096).unwrap();
    buf.write_scope(|b| {
        b.emit_u32(0xDEADBEEF);
        b.emit_u8(0xC3); // RET
    });
    assert_eq!(buf.offset(), 5);
    assert_eq!(buf.read_u32(0), 0xDEADBEEF);
    assert_eq!(buf.as_slice()[4], 0xC3);
}

#[test]
fn test_write_scope_offset_may_move_backwards() {
    let mut buf = CodeBuffer::new(4096).unwrap();
    buf.write_scope(|b| {
        b.emit_u32(0xAAAAAAAA);
        b.set_offset(0);
        b.emit_u32(0x55555555);
    });
    assert_eq!(buf.offset(), 4);
    assert_eq!(buf.read_u32(0), 0x55555555);
}

#[test]
fn test_patch_scope_runs_closure_and_patches() {
    let mut buf = CodeBuffer::new(4096).unwrap();
    buf.write_scope(|b| b.emit_u32(0));
    let value = buf.patch_scope(0, 4, |b| {
        b.patch_u32(0, 0x12345678);
        7
    });
    assert_eq!(value, 7);
    assert_eq!(buf.read_u32(0), 0x12345678);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn test_nested_scopes_write_and_execute() {
    let mut buf = CodeBuffer::new(4096).unwrap();
    // write_scope containing a patch_scope; nesting must work
    // and leave the per-thread scope depth at zero.
    let value = buf.write_scope(|b| {
        b.emit_u8(0xb8); // mov eax, imm32
        b.emit_u32(0);
        b.emit_u8(0xc3); // ret
        b.patch_scope(1, 4, |inner| {
            inner.patch_u32(1, 0x00005678);
            3
        })
    });
    assert_eq!(value, 3);
    // A scope after the nested ones must still work: depth is
    // back to zero, so this one re-enters the write hooks.
    buf.patch_scope(1, 4, |b| {
        b.patch_u32(1, 0x00009abc);
    });
    assert_eq!(buf.read_u32(1), 0x9abc);
    buf.set_executable().unwrap();
    // SAFETY: the buffer holds exactly the bytes emitted above
    // (mov eax, imm32; ret), is executable after set_executable,
    // and is not written again, so transmuting the base pointer
    // to a C fn returning u32 and calling it is sound.
    let f: extern "C" fn() -> u32 = unsafe {
        std::mem::transmute::<*const u8, extern "C" fn() -> u32>(buf.base_ptr())
    };
    assert_eq!(f(), 0x9abc);
}

#[cfg(target_arch = "x86_64")]
#[test]
fn code_buffer_reuse_across_threads_runs_fresh_code() {
    const THREADS: usize = 16;
    const ITERS: usize = 5000;

    // Regression test for the Rosetta 2 stale-translation bug:
    // once a code address is freed, a later allocation that reuses
    // it must not execute stale translations. Each thread
    // repeatedly allocates a code buffer, emits a unique
    // `mov eax, imm32; ret`, runs it, and frees it, stressing
    // address reuse across threads.
    std::thread::scope(|scope| {
        for tid in 0..THREADS {
            scope.spawn(move || {
                for iter in 0..ITERS {
                    let imm = (tid as u32) << 16 | iter as u32;
                    let mut buf = CodeBuffer::new(4096).unwrap();
                    buf.write_scope(|b| {
                        b.emit_u8(0xb8); // mov eax, imm32
                        b.emit_u32(imm);
                        b.emit_u8(0xc3); // ret
                    });
                    buf.set_executable().unwrap();
                    // SAFETY: the buffer holds exactly the bytes
                    // emitted above (mov eax, imm32; ret), is
                    // executable after set_executable, and is not
                    // aliased or written again, so transmuting the
                    // base pointer to a C fn returning u32 and
                    // calling it is sound.
                    let f: extern "C" fn() -> u32 = unsafe {
                        std::mem::transmute::<*const u8, extern "C" fn() -> u32>(
                            buf.base_ptr(),
                        )
                    };
                    assert_eq!(f(), imm);
                }
            });
        }
    });
}

#[test]
fn test_nested_patch_range_is_part_of_the_scope_union() {
    use machina_accel::code_buffer::{write_scope_depth, write_scope_range};

    let mut buf = CodeBuffer::new(4096).unwrap();
    buf.write_scope(|b| b.emit_u64(0));
    // The outer scope appends [8, 12); the nested patch rewrites
    // [0, 4).  The finished union must cover both.
    buf.write_scope(|b| {
        b.emit_u32(0);
        b.patch_scope(0, 4, |inner| inner.patch_u32(0, 1));
        assert_eq!(write_scope_depth(), 1);
    });
    assert_eq!(write_scope_depth(), 0);
    assert_eq!(write_scope_range(), Some((0, 12)));
}

#[test]
fn test_scope_depth_is_restored_after_a_panic() {
    use machina_accel::code_buffer::write_scope_depth;

    let mut buf = CodeBuffer::new(4096).unwrap();
    let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        buf.write_scope(|b| {
            b.emit_u32(0);
            panic!("scope body failed");
        })
    }));
    assert!(r.is_err());
    assert_eq!(write_scope_depth(), 0);
    // The thread can open a fresh scope afterwards.
    buf.write_scope(|b| b.emit_u32(0x1234_5678));
    assert_eq!(buf.read_u32(4), 0x1234_5678);
}

#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "outside a write scope")]
fn test_emit_outside_a_scope_is_rejected() {
    let mut buf = CodeBuffer::new(4096).unwrap();
    buf.emit_u8(0x90);
}

#[cfg(debug_assertions)]
#[test]
#[should_panic(expected = "outside a write scope")]
fn test_patch_outside_a_scope_is_rejected() {
    let mut buf = CodeBuffer::new(4096).unwrap();
    buf.write_scope(|b| b.emit_u32(0));
    buf.patch_u32(0, 1);
}

#[test]
fn test_cache_lines_cover_a_range_that_crosses_a_line_boundary() {
    use machina_accel::plat::cache_line_starts;

    let lines = |start, len, line| -> Vec<usize> {
        cache_line_starts(start, len, line).collect()
    };
    // Aligned range inside one line.
    assert_eq!(lines(64, 4, 64), [64]);
    // Starts inside a line and ends inside the next one: both
    // lines must be maintained.
    assert_eq!(lines(124, 8, 64), [64, 128]);
    // Starts mid-line, stays within it.
    assert_eq!(lines(100, 8, 64), [64]);
    // Ends exactly on a boundary: the next line is untouched.
    assert_eq!(lines(120, 8, 64), [64]);
    // One byte into the following line.
    assert_eq!(lines(120, 9, 64), [64, 128]);
    // A long range covers every line.
    assert_eq!(lines(1, 200, 64), [0, 64, 128, 192]);
    // Smaller instruction-cache line size.
    assert_eq!(lines(60, 8, 16), [48, 64]);
    assert!(lines(64, 0, 64).is_empty());
}
