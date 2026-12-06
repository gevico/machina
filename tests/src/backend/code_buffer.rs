use machina_accel::code_buffer::CodeBuffer;

#[test]
fn test_emit_and_read() {
    let mut buf = CodeBuffer::new(4096).unwrap();
    buf.emit_u8(0x90); // NOP
    buf.emit_u32(0xDEADBEEF);
    assert_eq!(buf.offset(), 5);
    assert_eq!(buf.as_slice()[0], 0x90);
    assert_eq!(buf.read_u32(1), 0xDEADBEEF);
}

#[test]
fn test_patch() {
    let mut buf = CodeBuffer::new(4096).unwrap();
    buf.emit_u32(0);
    buf.patch_u32(0, 0x12345678);
    assert_eq!(buf.read_u32(0), 0x12345678);
}

#[test]
fn test_permissions() {
    let buf = CodeBuffer::new(4096).unwrap();
    buf.set_executable().unwrap();
    buf.set_writable().unwrap();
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
                    buf.emit_u8(0xb8); // mov eax, imm32
                    buf.emit_u32(imm);
                    buf.emit_u8(0xc3); // ret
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
