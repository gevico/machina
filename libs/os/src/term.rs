//! Host terminal raw-mode management.

#[cfg(unix)]
static SAVED_TERMIOS: std::sync::Mutex<Option<libc::termios>> =
    std::sync::Mutex::new(None);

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
            if let Ok(mut g) = SAVED_TERMIOS.lock() {
                *g = Some(orig);
            }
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

/// Restore terminal from raw mode. Safe to call multiple times or from exit
/// paths.
pub fn restore_terminal() {
    #[cfg(unix)]
    if let Ok(guard) = SAVED_TERMIOS.lock() {
        if let Some(ref t) = *guard {
            // SAFETY: `t` was saved from a successful `tcgetattr(0, ...)`.
            unsafe {
                libc::tcsetattr(0, libc::TCSANOW, t);
            }
        }
    }
}
