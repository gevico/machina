//! Host terminal raw-mode management.

#[cfg(unix)]
mod unix_term {
    use std::cell::UnsafeCell;
    use std::mem::MaybeUninit;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;

    struct SavedTermios {
        valid: AtomicBool,
        init_lock: Mutex<()>,
        data: UnsafeCell<MaybeUninit<libc::termios>>,
    }

    // SAFETY: `data` is written only once under `init_lock` before `valid` is
    // published with `Ordering::Release`, and only read after observing
    // `valid == true` with `Ordering::Acquire`.
    unsafe impl Sync for SavedTermios {}

    static SAVED_TERMIOS: SavedTermios = SavedTermios {
        valid: AtomicBool::new(false),
        init_lock: Mutex::new(()),
        data: UnsafeCell::new(MaybeUninit::uninit()),
    };

    pub(super) fn save_once(orig: libc::termios) {
        if SAVED_TERMIOS.valid.load(Ordering::Acquire) {
            return;
        }
        let Ok(_guard) = SAVED_TERMIOS.init_lock.lock() else {
            return;
        };
        if !SAVED_TERMIOS.valid.load(Ordering::Relaxed) {
            // SAFETY: `init_lock` serializes the single initialization before
            // `valid` transitions to `true`.
            unsafe {
                (*SAVED_TERMIOS.data.get()).write(orig);
            }
            SAVED_TERMIOS.valid.store(true, Ordering::Release);
        }
    }

    /// Async-signal-safe terminal restore using only an atomic load and
    /// `tcsetattr(3)`.
    pub(crate) fn restore_async_signal_safe() {
        if SAVED_TERMIOS.valid.load(Ordering::Acquire) {
            // SAFETY: `valid == true` with `Acquire` guarantees `data` was
            // initialized once and is never mutated again; `tcsetattr` is
            // async-signal-safe per POSIX.1-2008.
            unsafe {
                let ptr = (*SAVED_TERMIOS.data.get()).as_ptr();
                libc::tcsetattr(0, libc::TCSANOW, ptr);
            }
        }
    }
}

/// RAII guard restoring the terminal attributes when dropped.
pub struct RawTermGuard {
    #[cfg(unix)]
    orig: libc::termios,
}

impl Drop for RawTermGuard {
    fn drop(&mut self) {
        #[cfg(unix)]
        // SAFETY: `self.orig` was populated by `tcgetattr(0, ...)`.
        unsafe {
            libc::tcsetattr(0, libc::TCSANOW, &self.orig);
        }
    }
}

/// Put stdin (fd 0) into raw mode and return an RAII guard that restores it.
/// Returns `None` if stdin is not a TTY or on non-Unix hosts.
#[must_use]
pub fn enable_raw_mode() -> Option<RawTermGuard> {
    #[cfg(unix)]
    {
        // SAFETY: `termios` is a plain C struct initialized by `tcgetattr`.
        unsafe {
            let mut orig: libc::termios = std::mem::zeroed();
            if libc::tcgetattr(0, &mut orig) != 0 {
                return None;
            }
            unix_term::save_once(orig);
            let mut raw = orig;
            raw.c_lflag &= !(libc::ICANON | libc::ECHO | libc::ISIG);
            raw.c_iflag &=
                !(libc::IXON | libc::ICRNL | libc::INLCR | libc::IGNCR);
            raw.c_cc[libc::VMIN] = 1;
            raw.c_cc[libc::VTIME] = 0;
            if libc::tcsetattr(0, libc::TCSANOW, &raw) != 0 {
                return None;
            }
            Some(RawTermGuard { orig })
        }
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Restore terminal from raw mode. Safe to call multiple times, from exit
/// paths, or from signal handlers.
pub fn restore_terminal() {
    #[cfg(unix)]
    unix_term::restore_async_signal_safe();
}
