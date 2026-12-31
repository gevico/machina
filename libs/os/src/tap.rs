//! Host network I/O descriptors (Linux TAP, Unix loopback pipe, and poll).

#[cfg(unix)]
use std::io;
#[cfg(unix)]
use std::os::unix::io::RawFd;

/// Wait up to `timeout_ms` milliseconds for `fd` to become readable.
/// Returns `Ok(true)` if `POLLIN` is set, `Ok(false)` on timeout or `EINTR`.
#[cfg(unix)]
pub fn poll_readable(fd: RawFd, timeout_ms: i32) -> io::Result<bool> {
    let mut pfd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: `pfd` is a valid stack-allocated `pollfd` array of length 1.
    let ret = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    if ret < 0 {
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(err);
    }
    Ok(ret > 0 && (pfd.revents & libc::POLLIN) != 0)
}

/// Owned Linux TAP interface descriptor.
#[cfg(target_os = "linux")]
pub struct TapDevice {
    fd: RawFd,
}

#[cfg(target_os = "linux")]
impl TapDevice {
    /// Open or attach to a Linux TAP device named `ifname`.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if `/dev/net/tun` cannot be opened or configured.
    pub fn open(ifname: &str) -> io::Result<Self> {
        // SAFETY: opening `/dev/net/tun` is a standard Linux TAP syscall.
        let fd = unsafe {
            libc::open(
                c"/dev/net/tun".as_ptr(),
                libc::O_RDWR | libc::O_CLOEXEC | libc::O_NONBLOCK,
            )
        };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }

        let mut ifr = [0u8; 40];
        let name_bytes = ifname.as_bytes();
        let copy_len = name_bytes.len().min(15);
        ifr[..copy_len].copy_from_slice(&name_bytes[..copy_len]);
        let flags: u16 = 0x0002 | 0x1000; // IFF_TAP | IFF_NO_PI
        ifr[16..18].copy_from_slice(&flags.to_le_bytes());

        // SAFETY: `TUNSETIFF` configures `fd` and writes back the resolved
        // interface name into the 40-byte `ifreq` buffer; `as _` adapts the
        // request width across glibc (`c_ulong`) and musl (`c_int`).
        let ret =
            unsafe { libc::ioctl(fd, 0x4004_54ca_u64 as _, ifr.as_mut_ptr()) };
        if ret < 0 {
            let err = io::Error::last_os_error();
            // SAFETY: `fd` is owned and not yet wrapped in `Self`.
            unsafe { libc::close(fd) };
            return Err(err);
        }

        Ok(Self { fd })
    }

    #[must_use]
    pub fn raw_fd(&self) -> RawFd {
        self.fd
    }

    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        // SAFETY: reads into `buf` from owned TAP descriptor.
        let n = unsafe {
            libc::read(
                self.fd,
                buf.as_mut_ptr().cast::<libc::c_void>(),
                buf.len(),
            )
        };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    }

    pub fn write(&self, buf: &[u8]) -> io::Result<usize> {
        // SAFETY: writes from `buf` to owned non-blocking TAP descriptor.
        let n = unsafe {
            libc::write(self.fd, buf.as_ptr().cast::<libc::c_void>(), buf.len())
        };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::WouldBlock {
                return Ok(0);
            }
            Err(err)
        } else {
            Ok(n as usize)
        }
    }
}

#[cfg(target_os = "linux")]
impl Drop for TapDevice {
    fn drop(&mut self) {
        // SAFETY: `self.fd` is exclusively owned by `TapDevice`.
        unsafe { libc::close(self.fd) };
    }
}

/// Owned Unix pipe pair for loopback network testing.
#[cfg(unix)]
pub struct PipePair {
    read_fd: RawFd,
    write_fd: RawFd,
}

#[cfg(unix)]
impl PipePair {
    /// Create a connected Unix pipe pair.
    ///
    /// # Errors
    ///
    /// Returns an I/O error if `pipe(2)` fails.
    pub fn new() -> io::Result<Self> {
        let mut fds = [0i32; 2];
        // SAFETY: `pipe(2)` initializes the 2-element `fds` array.
        let ret = unsafe { libc::pipe(fds.as_mut_ptr()) };
        if ret < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self {
            read_fd: fds[0],
            write_fd: fds[1],
        })
    }

    #[must_use]
    pub fn read_fd(&self) -> RawFd {
        self.read_fd
    }

    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        // SAFETY: reads into `buf` from owned pipe read end.
        let n = unsafe {
            libc::read(
                self.read_fd,
                buf.as_mut_ptr().cast::<libc::c_void>(),
                buf.len(),
            )
        };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    }

    pub fn write(&self, buf: &[u8]) -> io::Result<usize> {
        // SAFETY: writes from `buf` to owned pipe write end.
        let n = unsafe {
            libc::write(
                self.write_fd,
                buf.as_ptr().cast::<libc::c_void>(),
                buf.len(),
            )
        };
        if n < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(n as usize)
        }
    }
}

#[cfg(unix)]
impl Drop for PipePair {
    fn drop(&mut self) {
        // SAFETY: both ends are exclusively owned by `PipePair`.
        unsafe {
            libc::close(self.read_fd);
            libc::close(self.write_fd);
        }
    }
}
