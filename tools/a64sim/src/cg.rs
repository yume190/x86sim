//! Host calls the graphics stack (CoreGraphics, ImageIO, IOSurface, QuartzCore) needs beyond sys.rs.

use crate::sys::{ret, x};
use crate::vm::Host;
use wasmtime::{Caller, Result};

/// x86Sim's guest helpers (SimFramebuffer, host/openurl) are Linux-built guest code that makes Linux system calls
/// with the libarm64jit trap ABI (x8 contains the syscall number), independently of the host's architecture and
/// Darwin errno. Like a Linux kernel without the call, any other number returns ENOSYS: openurl's inotify watch
/// (inotify_init1, 294) then falls back to polling its request file.
pub(crate) fn linux_svc(c: &mut Caller<'_, Host>) -> Result<()> {
    let nr = x(c, 8);
    let supported = matches!(nr, 202 if x(c, 1) == 1) || matches!(nr, 28 if x(c, 2) == 9);  // futex wake, MADV_REMOVE
    #[cfg(target_os = "linux")]
    let result = if !supported { -38i64 } else { unsafe {
        let addr = crate::sys::p(c, x(c, 0));
        let result = match nr {
            202 => libc::syscall(libc::SYS_futex, addr, libc::FUTEX_WAKE, x(c, 2) as i32),
            28 => libc::madvise(addr.cast(), x(c, 1) as usize, libc::MADV_REMOVE) as libc::c_long,
            _ => unreachable!(),
        };
        if result < 0 { -(std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO) as i64) }
        else { result as i64 }
    } };
    // There are no Linux futex readers or tmpfs MADV_REMOVE on a Darwin host. Report Linux ENOSYS;
    // the publisher still exposes its mmap-backed pixels, and never treats an unsupported wake as success.
    #[cfg(not(target_os = "linux"))]
    let result = { let _ = supported; -38i64 };
    if c.data().trace {
        eprintln!("a64sim: guest Linux syscall {nr}({:#x}, {:#x}, {:#x}) -> {result}", x(c, 0), x(c, 1), x(c, 2));
    }
    ret(c, result as u64);
    Ok(())
}

pub fn handler(b: &str) -> Option<crate::sys::Handler> {
    let _ = b;
    None
}
