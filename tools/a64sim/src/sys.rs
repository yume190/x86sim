//! The host side of libsystem_kernel, libsystem_platform and libsystem_pthread (the three libraries the iOS
//! simulator takes from the host), and dyld_sim's SyscallHelpers. Each export of the stub dylibs is "svc #i; ret";
//! svc i lands in the handler registered for that name. Arguments follow Apple's arm64 ABI: x0-x7, variadic
//! arguments in 8-byte stack slots. Guest pointers are guest addresses (identity-mapped into the wasm memory).
//!
//! Guest threads, locks, semaphores and the workqueue are thread.rs. Calls pass through to the host's own syscalls
//! where the layouts are the same as on a Mac (stat, sysctl): this runner is verified on macOS only; a Linux host
//! needs conversions there.

use crate::mem::{Arena, Mem};
use crate::vm::Host;
use std::collections::{HashMap, HashSet};
use std::os::fd::{AsRawFd, IntoRawFd};
use wasmtime::{bail, Caller, Result};

pub type Handler = fn(&mut Caller<'_, Host>, u32) -> Result<()>;

pub struct Thunk {
    pub name: String,
    pub h: Handler,
}

pub const TASK_PORT: u64 = 0x203;
pub const THREAD_PORT: u64 = 0x303;
pub const HOST_PORT: u64 = 0x403;
pub const BOOTSTRAP_PORT: u64 = 0x603;

pub struct Sys {
    pub mem: Mem,
    pub arena: Arena,
    pub thunks: Vec<Thunk>,
    pub missing_logged: HashSet<String>,
    pub self_: u64,       // our pthread_t
    pub tsd: u64,         // its TSD array (tpidrro_el0)
    pub errno: u64,       // the int TSD slot 1 points at
    pub stub_files: HashMap<String, String>, // install name -> host path of the generated stub dylib
    pub stub_fds: HashMap<i32, String>,      // open stub fds (guest numbers) -> their host path (F_GETPATH)
    pub fds: Fds,
    pub io: crate::io::Io,
    /// posix_spawn attributes and file actions (proc.rs)
    pub spawn: crate::proc::SpawnState,
    pub image_infos: u64,                    // dyld_all_image_infos for getProcessInfo
    pub stack_top: u64,
    pub stack_size: u64,
    pub trace: bool,
    /// A64SIM_STDERR=<exe substring>: this process's writes to fd 1 and 2 also go to a64sim's stderr (a launchd
    /// job's stdio is /dev/null; with OS_ACTIVITY_DT_MODE its os_log goes there too)
    pub echo: bool,
    pub next_port: u64,
    /// where this launch saves its dyld snapshot at the "before initializers" helper (dsnap.rs); None: it restored
    /// one, or snapshots are off
    pub dyld_snapshot: Option<std::path::PathBuf>,
    pub th: crate::thread::Threads,
    pub kq: crate::kq::Kqueues,
    /// this process's pid (its Mach task) and the bell its scheduler listens to (kernel.rs)
    pub task: crate::kernel::Task,
    pub bell: std::sync::Arc<crate::kernel::Bell>,
}

impl Sys {
    pub fn add_thunk(&mut self, name: &str, h: Handler) -> u32 {
        self.thunks.push(Thunk { name: name.to_string(), h });
        assert!(self.thunks.len() < 0xff00, "too many thunks");
        (self.thunks.len() - 1) as u32
    }
}

fn h<'a>(c: &'a Caller<'_, Host>) -> &'a Host {
    c.data()
}
pub(crate) fn ret(c: &mut Caller<'_, Host>, v: u64) {
    c.data().set_x(0, v);
}
/// Darwin syscall wrapper failure: -1 and errno
pub(crate) fn fail(c: &mut Caller<'_, Host>, e: i32) {
    let hh = c.data();
    hh.mem.w32(hh.sys.errno, e as u32);
    hh.set_x(0, u64::MAX);
}
/// host call result: r >= 0 is the value, else -1 with the host's errno
pub(crate) fn host_ret(c: &mut Caller<'_, Host>, r: i64) {
    if r < 0 {
        fail(c, std::io::Error::last_os_error().raw_os_error().unwrap_or(5));
    } else {
        ret(c, r as u64);
    }
}
pub(crate) fn p(c: &Caller<'_, Host>, a: u64) -> *mut u8 {
    if a == 0 { std::ptr::null_mut() } else { c.data().mem.ptr(a) }
}
pub(crate) fn x(c: &Caller<'_, Host>, i: usize) -> u64 {
    c.data().x(i)
}

pub fn svc(c: &mut Caller<'_, Host>, imm: u32) -> Result<()> {
    let n = c.data().sys.thunks.len() as u32;
    if imm == 0xfffe {
        return crate::cg::linux_svc(c);
    }
    if imm == 0x80 {
        bail!("raw XNU syscall {} (svc #0x80 at pc {:#x}) is not implemented", x(c, 16) as i64, h(c).pc() - 4);
    }
    if imm >= n {
        bail!("svc #{imm:#x} at pc {:#x}: no such host function", h(c).pc() - 4);
    }
    let f = c.data().sys.thunks[imm as usize].h;
    if c.data().trace {
        let hh = c.data();
        eprintln!("a64sim: -> {}({:#x}, {:#x}, {:#x}, {:#x}) lr {:#x}", hh.sys.thunks[imm as usize].name, hh.x(0), hh.x(1),
                  hh.x(2), hh.x(3), hh.x(30));
    }
    f(c, imm)
}

// ---- generic ----------------------------------------------------------------------------------------------------

fn h_missing(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let name = c.data().sys.thunks[i as usize].name.clone();
    if c.data_mut().sys.missing_logged.insert(name.clone()) {
        eprintln!("a64sim: not implemented: {name} (returns 0; lr {:#x})", x(c, 30));
    }
    ret(c, 0);
    Ok(())
}
fn h_zero(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    ret(c, 0);
    Ok(())
}
fn h_one(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    ret(c, 1);
    Ok(())
}
fn h_noop(_: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    Ok(())
}
fn h_enosys(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    fail(c, libc::ENOSYS);
    Ok(())
}
/// Mach call that fails (KERN_FAILURE)
fn h_kern_failure(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    ret(c, 5);
    Ok(())
}

// ---- files and I/O (host passthrough) -----------------------------------------------------------------------------

/// A process's file descriptors: its numbers -> the host's (every guest process shares a64sim's own table). 0-2
/// start as a64sim's stdio, which a guest close never closes.
pub struct Fds(HashMap<i32, i32>);
impl Default for Fds {
    fn default() -> Self {
        Fds((0..3).map(|i| (i, i)).collect())
    }
}
impl Fds {
    /// the host fd of guest fd `g` (-1: none, so the host call fails with EBADF)
    pub fn host(&self, g: i32) -> i32 {
        self.0.get(&g).copied().unwrap_or(-1)
    }
    /// Diagnostic identity for an fd wait; called only with A64SIM_WAITGRAPH enabled.
    pub(crate) fn describe(&self, g: i32) -> String {
        use std::fmt::Write as _;
        let fd = self.host(g);
        let mut text = format!("fd={g} host_fd={fd}");
        if fd < 0 { return text; }
        #[cfg(target_os = "macos")]
        {
            let mut path = [0u8; 1024];
            if unsafe { libc::fcntl(fd, libc::F_GETPATH, path.as_mut_ptr()) } >= 0 {
                let end = path.iter().position(|&b| b == 0).unwrap_or(path.len());
                let _ = write!(text, " path={:?}", String::from_utf8_lossy(&path[..end]));
            }
        }
        #[cfg(target_os = "linux")]
        if let Ok(path) = std::fs::read_link(format!("/proc/self/fd/{fd}")) {
            let _ = write!(text, " path={path:?}");
        }
        for peer in [false, true] {
            let mut addr: libc::sockaddr_storage = unsafe { std::mem::zeroed() };
            let mut len = std::mem::size_of_val(&addr) as libc::socklen_t;
            let pointer = (&mut addr as *mut libc::sockaddr_storage).cast();
            let result = unsafe {
                if peer { libc::getpeername(fd, pointer, &mut len) }
                else { libc::getsockname(fd, pointer, &mut len) }
            };
            if result == 0 && addr.ss_family as i32 == libc::AF_UNIX {
                let unix = unsafe { &*(&addr as *const libc::sockaddr_storage).cast::<libc::sockaddr_un>() };
                let count = (len as usize).saturating_sub(std::mem::offset_of!(libc::sockaddr_un, sun_path)).min(unix.sun_path.len());
                let path = unsafe { std::slice::from_raw_parts(unix.sun_path.as_ptr().cast::<u8>(), count) };
                let end = path.iter().position(|&b| b == 0).unwrap_or(path.len());
                let _ = write!(text, " {}_unix={:?}", if peer { "peer" } else { "local" }, String::from_utf8_lossy(&path[..end]));
            }
        }
        text
    }
    /// gives host fd `h` the lowest free guest number >= `min`
    pub fn add(&mut self, h: i32, min: i32) -> i32 {
        let mut g = min.max(0);
        while self.0.contains_key(&g) {
            g += 1;
        }
        self.0.insert(g, h);
        g
    }
    /// guest fd `g` becomes host fd `h` (dup2), closing what it was
    pub fn set(&mut self, g: i32, h: i32) {
        self.close(g);
        self.0.insert(g, h);
    }
    pub fn close(&mut self, g: i32) -> bool {
        match self.0.remove(&g) {
            Some(h) => {
                if h > 2 && !self.0.values().any(|&o| o == h) {
                    unsafe { libc::close(h) };
                }
                true
            }
            None => false,
        }
    }
    /// a copy for a new process (each host fd duplicated)
    pub fn fork(&self) -> Fds {
        Fds(self.0.iter().map(|(&g, &h)| (g, if h > 2 { unsafe { libc::dup(h) } } else { h })).collect())
    }
    /// a copy with only `keep` (and stdio) for a new process (POSIX_SPAWN_CLOEXEC_DEFAULT)
    pub fn fork_only(&self, keep: &[i32]) -> Fds {
        Fds(self.0.iter().filter(|(g, _)| **g <= 2 || keep.contains(g))
            .map(|(&g, &h)| (g, if h > 2 { unsafe { libc::dup(h) } } else { h })).collect())
    }
    /// exec: the descriptors marked FD_CLOEXEC go
    pub fn close_on_exec(&mut self) {
        let gone: Vec<i32> = self.0.iter()
            .filter(|(_, &h)| h > 2 && unsafe { libc::fcntl(h, libc::F_GETFD) } & libc::FD_CLOEXEC != 0)
            .map(|(&g, _)| g).collect();
        for g in gone {
            self.close(g);
        }
    }
}
/// the host fd for the guest fd in argument register `i`
pub(crate) fn hfd(c: &Caller<'_, Host>, i: usize) -> i32 {
    c.data().sys.fds.host(x(c, i) as i32)
}
/// a dirfd argument: AT_FDCWD (-2) stays
fn hdirfd(c: &Caller<'_, Host>, i: usize) -> i32 {
    let d = x(c, i) as i32;
    if d == -2 { libc::AT_FDCWD } else { c.data().sys.fds.host(d) }
}

fn h_write(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    note_fd_wait(c, "write");
    let r = unsafe { libc::write(hfd(c, 0), p(c, x(c, 1)) as *const _, x(c, 2) as usize) };
    if (c.data().trace && x(c, 0) > 2) || (c.data().sys.echo && (1..=2).contains(&x(c, 0))) {
        let n = (x(c, 2) as usize).min(if c.data().sys.echo { 4096 } else { 300 });
        eprintln!("a64sim:    write fd {} (pid {}): {:?}", x(c, 0), c.data().sys.task, String::from_utf8_lossy(c.data().mem.bytes(x(c, 1), n)));
    }
    host_ret(c, r as i64);
    finish_fd_wait(c);
    Ok(())
}

/// the C string argument `i` as a host path
fn cpath(c: &Caller<'_, Host>, i: usize) -> std::ffi::CString {
    std::ffi::CString::new(h(c).mem.cstr(x(c, i))).unwrap()
}

/// pathconf/fpathconf may return -1 without changing errno when a limit is indeterminate.
fn h_pathconf(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let by_fd = c.data().sys.thunks[i as usize].name.trim_start_matches('_') == "fpathconf";
    #[cfg(target_os = "macos")]
    let error = unsafe { libc::__error() };
    #[cfg(target_os = "linux")]
    let error = unsafe { libc::__errno_location() };
    unsafe { *error = 0; }
    let value = unsafe {
        if by_fd { libc::fpathconf(hfd(c, 0), x(c, 1) as i32) }
        else { libc::pathconf(p(c, x(c, 0)) as *const _, x(c, 1) as i32) }
    };
    let error = unsafe { *error };
    if value == -1 && error != 0 { fail(c, error); } else { ret(c, value as u64); }
    Ok(())
}
/// path calls passed through to the host: the result is 0 / -1 with errno
fn h_pathcall(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let name = c.data().sys.thunks[i as usize].name.clone();
    let b = name.trim_start_matches('_');
    let b = b.strip_suffix("$NOCANCEL").unwrap_or(b);
    let b = b.strip_suffix("_nocancel").unwrap_or(b);
    let (a1, a2, a3) = (x(c, 1), x(c, 2), x(c, 3));
    let fd_wait = matches!(b, "connect" | "sendto" | "recvfrom");
    if fd_wait { note_fd_wait(c, b); }
    let r: i64 = unsafe {
        match b {
            "mkdir" => libc::mkdir(cpath(c, 0).as_ptr(), a1 as libc::mode_t) as i64,
            "mkdirat" => libc::mkdirat(hdirfd(c, 0), cpath(c, 1).as_ptr(), a2 as libc::mode_t) as i64,
            "mkfifo" => libc::mkfifo(cpath(c, 0).as_ptr(), a1 as libc::mode_t) as i64,
            "rmdir" => libc::rmdir(cpath(c, 0).as_ptr()) as i64,
            "unlink" => libc::unlink(cpath(c, 0).as_ptr()) as i64,
            "unlinkat" => libc::unlinkat(hdirfd(c, 0), cpath(c, 1).as_ptr(), a2 as i32) as i64,
            "rename" => libc::rename(cpath(c, 0).as_ptr(), cpath(c, 1).as_ptr()) as i64,
            "renamex_np" => libc::renamex_np(cpath(c, 0).as_ptr(), cpath(c, 1).as_ptr(), a2 as u32) as i64,
            // extended attributes: (path | fd, name, value, size, position, options)
            "getxattr" => libc::getxattr(cpath(c, 0).as_ptr(), cpath(c, 1).as_ptr(), p(c, a2) as *mut _, a3 as usize, x(c, 4) as u32, x(c, 5) as i32) as i64,
            "fgetxattr" => libc::fgetxattr(hfd(c, 0), cpath(c, 1).as_ptr(), p(c, a2) as *mut _, a3 as usize, x(c, 4) as u32, x(c, 5) as i32) as i64,
            "setxattr" => libc::setxattr(cpath(c, 0).as_ptr(), cpath(c, 1).as_ptr(), p(c, a2) as *const _, a3 as usize, x(c, 4) as u32, x(c, 5) as i32) as i64,
            "fsetxattr" => libc::fsetxattr(hfd(c, 0), cpath(c, 1).as_ptr(), p(c, a2) as *const _, a3 as usize, x(c, 4) as u32, x(c, 5) as i32) as i64,
            "removexattr" => libc::removexattr(cpath(c, 0).as_ptr(), cpath(c, 1).as_ptr(), a2 as i32) as i64,
            "fremovexattr" => libc::fremovexattr(hfd(c, 0), cpath(c, 1).as_ptr(), a2 as i32) as i64,
            "listxattr" => libc::listxattr(cpath(c, 0).as_ptr(), p(c, a1) as *mut _, a2 as usize, a3 as i32) as i64,
            "flistxattr" => libc::flistxattr(hfd(c, 0), p(c, a1) as *mut _, a2 as usize, a3 as i32) as i64,
            "renameat" => libc::renameat(hdirfd(c, 0), cpath(c, 1).as_ptr(), hdirfd(c, 2), cpath(c, 3).as_ptr()) as i64,
            "faccessat" => {
                // Darwin's AT_* flag values differ from Linux, as does AT_FDCWD.
                if a3 & !0x30 != 0 { fail(c, libc::EINVAL); return Ok(()); }
                let flags = if a3 & 0x10 != 0 { libc::AT_EACCESS } else { 0 }
                    | if a3 & 0x20 != 0 { libc::AT_SYMLINK_NOFOLLOW } else { 0 };
                libc::faccessat(hdirfd(c, 0), cpath(c, 1).as_ptr(), a2 as i32, flags) as i64
            }
            "symlink" => libc::symlink(cpath(c, 0).as_ptr(), cpath(c, 1).as_ptr()) as i64,
            "link" => libc::link(cpath(c, 0).as_ptr(), cpath(c, 1).as_ptr()) as i64,
            "readlink" => libc::readlink(cpath(c, 0).as_ptr(), p(c, a1) as *mut _, a2 as usize) as i64,
            "readlinkat" => libc::readlinkat(hdirfd(c, 0), cpath(c, 1).as_ptr(), p(c, a2) as *mut _, a3 as usize) as i64,
            "chmod" => libc::chmod(cpath(c, 0).as_ptr(), a1 as libc::mode_t) as i64,
            "fchmod" => libc::fchmod(hfd(c, 0), a1 as libc::mode_t) as i64,
            "fchmodat" => libc::fchmodat(hdirfd(c, 0), cpath(c, 1).as_ptr(), a2 as libc::mode_t, a3 as i32) as i64,
            "fchflags" => libc::fchflags(hfd(c, 0), a1 as u32) as i64,
            "chflags" => libc::chflags(cpath(c, 0).as_ptr(), a1 as u32) as i64,
            // copy-on-write clones (libcopyfile's first choice for a copy): the host filesystem answers, ENOTSUP
            // included, which makes libcopyfile fall back to copying
            "clonefile" => clonefile(cpath(c, 0).as_ptr(), cpath(c, 1).as_ptr(), a2 as u32) as i64,
            "clonefileat" => clonefileat(hdirfd(c, 0), cpath(c, 1).as_ptr(), hdirfd(c, 2), cpath(c, 3).as_ptr(), x(c, 4) as u32) as i64,
            "fclonefileat" => fclonefileat(hfd(c, 0), hdirfd(c, 1), cpath(c, 2).as_ptr(), a3 as u32) as i64,
            // ownership stays the host user's
            "chown" | "lchown" | "fchown" | "fchownat" => 0,
            "truncate" => libc::truncate(cpath(c, 0).as_ptr(), a1 as libc::off_t) as i64,
            "ftruncate" => libc::ftruncate(hfd(c, 0), a1 as libc::off_t) as i64,
            "fsync" | "fdatasync" => libc::fsync(hfd(c, 0)) as i64,
            "flock" => libc::flock(hfd(c, 0), a1 as i32) as i64,
            "utimes" => libc::utimes(cpath(c, 0).as_ptr(), p(c, a1) as *const libc::timeval) as i64,
            "futimes" => libc::futimes(hfd(c, 0), p(c, a1) as *const libc::timeval) as i64,
            "chdir" => libc::chdir(cpath(c, 0).as_ptr()) as i64,
            "fchdir" => libc::fchdir(hfd(c, 0)) as i64,
            "umask" => libc::umask(x(c, 0) as libc::mode_t) as i64,
            "statfs" | "statfs64" => libc::statfs(cpath(c, 0).as_ptr(), p(c, a1) as *mut libc::statfs) as i64,
            "fstatfs" | "fstatfs64" => libc::fstatfs(hfd(c, 0), p(c, a1) as *mut libc::statfs) as i64,
            // __getdirentries64(fd, buf, size, *basep): the host's (the same struct dirent on a Mac)
            "getdirentries64" => libc::syscall(344, hfd(c, 0), p(c, a1), a2 as usize, p(c, a3)) as i64,
            "socket" => {
                let s = libc::socket(x(c, 0) as i32, a1 as i32, a2 as i32);
                if s >= 0 { c.data_mut().sys.fds.add(s, 0) as i64 } else { -1 }
            }
            "connect" => libc::connect(hfd(c, 0), p(c, a1) as *const libc::sockaddr, a2 as libc::socklen_t) as i64,
            "bind" => libc::bind(hfd(c, 0), p(c, a1) as *const libc::sockaddr, a2 as libc::socklen_t) as i64,
            "listen" => libc::listen(hfd(c, 0), a1 as i32) as i64,
            "sendto" => libc::sendto(hfd(c, 0), p(c, a1) as *const _, a2 as usize, a3 as i32, p(c, x(c, 4)) as *const libc::sockaddr,
                                     x(c, 5) as libc::socklen_t) as i64,
            "recvfrom" => libc::recvfrom(hfd(c, 0), p(c, a1) as *mut _, a2 as usize, a3 as i32, p(c, x(c, 4)) as *mut libc::sockaddr,
                                         p(c, x(c, 5)) as *mut libc::socklen_t) as i64,
            "setsockopt" => libc::setsockopt(hfd(c, 0), a1 as i32, a2 as i32, p(c, a3) as *const _, x(c, 4) as libc::socklen_t) as i64,
            "getsockopt" => libc::getsockopt(hfd(c, 0), a1 as i32, a2 as i32, p(c, a3) as *mut _, p(c, x(c, 4)) as *mut libc::socklen_t) as i64,
            "shutdown" => libc::shutdown(hfd(c, 0), a1 as i32) as i64,
            "pipe" | "socketpair" => {
                let mut fds = [0i32; 2];
                let at = if b == "pipe" { x(c, 0) } else { a3 };
                let r = if b == "pipe" { libc::pipe(fds.as_mut_ptr()) } else { libc::socketpair(x(c, 0) as i32, a1 as i32, a2 as i32, fds.as_mut_ptr()) };
                if r == 0 {
                    let (g0, g1) = (c.data_mut().sys.fds.add(fds[0], 0), c.data_mut().sys.fds.add(fds[1], 0));
                    c.data().mem.w32(at, g0 as u32);
                    c.data().mem.w32(at + 4, g1 as u32);
                }
                r as i64
            }
            _ => unreachable!("{b}"),
        }
    };
    host_ret(c, r);
    if fd_wait { finish_fd_wait(c); }
    Ok(())
}
fn h_read(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let fd = hfd(c, 0);
    // Never park all guest pthreads while one waits for a pipe/socket. Like accept(), retry the svc after a short
    // scheduler sleep. Zero-count reads, EOF/errors and O_NONBLOCK retain the host's result.
    if x(c, 2) != 0 {
        let mut poll = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
        if unsafe { libc::poll(&mut poll, 1, 0) } == 0 {
            let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
            if flags >= 0 && flags & libc::O_NONBLOCK == 0 {
                crate::thread::take_wake(c);
                let guest_fd = x(c, 0) as i32;
                crate::thread::block_described(c, crate::thread::Wait::Sleep,
                    Some(std::time::Instant::now() + std::time::Duration::from_millis(2)),
                    |h| Some(format!("read {}", h.sys.fds.describe(guest_fd))));
                return Ok(());
            }
        }
    }
    note_fd_wait(c, "read");
    let r = unsafe { libc::read(hfd(c, 0), p(c, x(c, 1)) as *mut _, x(c, 2) as usize) };
    host_ret(c, r as i64);
    finish_fd_wait(c);
    Ok(())
}
fn h_pread(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    note_fd_wait(c, "pread");
    let r = unsafe { libc::pread(hfd(c, 0), p(c, x(c, 1)) as *mut _, x(c, 2) as usize, x(c, 3) as libc::off_t) };
    host_ret(c, r as i64);
    finish_fd_wait(c);
    Ok(())
}
fn h_pwrite(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    note_fd_wait(c, "pwrite");
    let r = unsafe { libc::pwrite(hfd(c, 0), p(c, x(c, 1)) as *const _, x(c, 2) as usize, x(c, 3) as libc::off_t) };
    host_ret(c, r as i64);
    finish_fd_wait(c);
    Ok(())
}

pub(crate) fn note_fd_wait(c: &Caller<'_, Host>, operation: &str) {
    if crate::kernel::WAITGRAPH.is_none() { return; }
    let h = c.data();
    crate::kernel::note_block(h.sys.task, h.sys.th.cur, format!("{operation} {}", h.sys.fds.describe(x(c, 0) as i32)));
}
pub(crate) fn finish_fd_wait(c: &Caller<'_, Host>) {
    if crate::kernel::WAITGRAPH.is_some() { crate::kernel::note_done(c.data().sys.task, c.data().sys.th.cur); }
}
fn h_close(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let fd = x(c, 0) as i32;
    c.data_mut().sys.stub_fds.remove(&fd);
    if c.data_mut().sys.fds.close(fd) { ret(c, 0) } else { fail(c, libc::EBADF) }
    Ok(())
}
/// dup2(from, to): onto 0-2 nothing happens (launchd_sim points its stdio at /dev/null; the runner keeps showing it)
fn h_dup2(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (from, to) = (x(c, 0) as i32, x(c, 1) as i32);
    if (0..=2).contains(&to) {
        ret(c, to as u64);
        return Ok(());
    }
    let r = unsafe { libc::dup(hfd(c, 0)) };
    if r < 0 {
        host_ret(c, -1);
        return Ok(());
    }
    let _ = from;
    c.data_mut().sys.fds.set(to, r);
    ret(c, to as u64);
    Ok(())
}
fn open_path(c: &mut Caller<'_, Host>, path: &str, flags: i32, mode: u32, dirfd: Option<i32>) {
    if let Some(stub) = c.data().sys.stub_files.get(path).cloned() {
        let cs = std::ffi::CString::new(stub.clone()).unwrap();
        let fd = unsafe { libc::open(cs.as_ptr(), libc::O_RDONLY) };
        if fd < 0 {
            host_ret(c, -1);
            return;
        }
        let g = c.data_mut().sys.fds.add(fd, 0);
        c.data_mut().sys.stub_fds.insert(g, stub);
        ret(c, g as u64);
        return;
    }
    let cs = std::ffi::CString::new(path).unwrap();
    let fd = unsafe {
        match dirfd {
            Some(d) => libc::openat(d, cs.as_ptr(), flags, mode as libc::c_uint),
            None => libc::open(cs.as_ptr(), flags, mode as libc::c_uint),
        }
    };
    if fd < 0 {
        if c.data().trace {
            eprintln!("a64sim:    open {path} -> -1");
        }
        host_ret(c, -1);
        return;
    }
    let g = c.data_mut().sys.fds.add(fd, 0);
    if c.data().trace {
        eprintln!("a64sim:    open {path} -> {g}");
    }
    ret(c, g as u64);
}
fn h_open(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let path = h(c).mem.cstr(x(c, 0));
    let mode = h(c).stack_arg(0) as u32;
    open_path(c, &path, x(c, 1) as i32, mode, None);
    Ok(())
}
fn h_openat(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let path = h(c).mem.cstr(x(c, 1));
    let mode = h(c).stack_arg(0) as u32;
    let d = hdirfd(c, 0);
    open_path(c, &path, x(c, 2) as i32, mode, Some(d));
    Ok(())
}
fn stat_path(c: &Caller<'_, Host>, a: u64) -> std::ffi::CString {
    let path = h(c).mem.cstr(a);
    let path = c.data().sys.stub_files.get(&path).cloned().unwrap_or(path);
    std::ffi::CString::new(path).unwrap()
}
fn h_stat(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let cs = stat_path(c, x(c, 0));
    let r = unsafe { libc::stat(cs.as_ptr(), p(c, x(c, 1)) as *mut libc::stat) };
    host_ret(c, r as i64);
    Ok(())
}
fn h_lstat(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let cs = stat_path(c, x(c, 0));
    let r = unsafe { libc::lstat(cs.as_ptr(), p(c, x(c, 1)) as *mut libc::stat) };
    host_ret(c, r as i64);
    Ok(())
}
fn h_fstat(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let r = unsafe { libc::fstat(hfd(c, 0), p(c, x(c, 1)) as *mut libc::stat) };
    host_ret(c, r as i64);
    Ok(())
}
fn h_fstatat(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let cs = stat_path(c, x(c, 1));
    let d = hdirfd(c, 0);
    let r = unsafe { libc::fstatat(d, cs.as_ptr(), p(c, x(c, 2)) as *mut libc::stat, x(c, 3) as i32) };
    host_ret(c, r as i64);
    Ok(())
}
/// libcopyfile's statx_np family needs both stat and the variable-length file security buffer.
/// Returning success without either leaves its source type and ACL contents uninitialized.
fn h_stat_extended(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    unsafe extern "C" {
        fn __stat64_extended(path: *const libc::c_char, st: *mut libc::stat, security: *mut libc::c_void, size: *mut usize) -> i32;
        fn __lstat64_extended(path: *const libc::c_char, st: *mut libc::stat, security: *mut libc::c_void, size: *mut usize) -> i32;
        fn __fstat64_extended(fd: i32, st: *mut libc::stat, security: *mut libc::c_void, size: *mut usize) -> i32;
    }
    let name = c.data().sys.thunks[i as usize].name.trim_start_matches('_');
    let st = p(c, x(c, 1)).cast();
    let security = p(c, x(c, 2)).cast();
    let size = p(c, x(c, 3)).cast();
    let r = unsafe { match name {
        "fstat64_extended" => __fstat64_extended(hfd(c, 0), st, security, size),
        "lstat64_extended" => __lstat64_extended(stat_path(c, x(c, 0)).as_ptr(), st, security, size),
        "stat64_extended" => __stat64_extended(stat_path(c, x(c, 0)).as_ptr(), st, security, size),
        _ => unreachable!("{name}"),
    } };
    host_ret(c, r as i64);
    Ok(())
}
unsafe extern "C" {
    fn clonefile(src: *const libc::c_char, dst: *const libc::c_char, flags: u32) -> i32;
    fn clonefileat(src_dirfd: i32, src: *const libc::c_char, dst_dirfd: i32, dst: *const libc::c_char, flags: u32) -> i32;
    fn fclonefileat(src_fd: i32, dst_dirfd: i32, dst: *const libc::c_char, flags: u32) -> i32;
}
/// chmodx_np / fchmodx_np: (path | fd, uid, gid, mode, filesec). uid/gid -1 leave ownership alone; the filesec
/// holds no pointers, so it is passed on as is, apart from the kernel's own markers (KAUTH_FILESEC_NONE 0 and
/// KAUTH_FILESEC_REMOVE 1), which are not addresses.
fn h_chmod_extended(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    unsafe extern "C" {
        fn __chmod_extended(path: *const libc::c_char, uid: u32, gid: u32, mode: u32, security: *mut libc::c_void) -> i32;
        fn __fchmod_extended(fd: i32, uid: u32, gid: u32, mode: u32, security: *mut libc::c_void) -> i32;
    }
    let name = c.data().sys.thunks[i as usize].name.trim_start_matches('_');
    let (uid, gid, mode) = (x(c, 1) as u32, x(c, 2) as u32, x(c, 3) as u32);
    let sec = x(c, 4);
    let security = if sec <= 1 { sec as *mut libc::c_void } else { p(c, sec).cast() };
    let r = unsafe { match name {
        "fchmod_extended" => __fchmod_extended(hfd(c, 0), uid, gid, mode, security),
        "chmod_extended" => __chmod_extended(cpath(c, 0).as_ptr(), uid, gid, mode, security),
        _ => unreachable!("{name}"),
    } };
    host_ret(c, r as i64);
    Ok(())
}
/// ffsctl(fd, request, data, options): the layout of `data` (and any pointers in it) depends on the request, so it
/// cannot be handed to the host kernel. A filesystem that does not know a request answers ENOTTY, which
/// libcopyfile treats as "feature unavailable"; reporting success would claim an effect that never happened.
fn h_ffsctl(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let name = c.data().sys.thunks[i as usize].name.clone();
    if c.data_mut().sys.missing_logged.insert(name.clone()) {
        eprintln!("a64sim: {name}: request {:#x} not forwarded (fails ENOTTY; lr {:#x})", x(c, 1), x(c, 30));
    }
    fail(c, libc::ENOTTY);
    Ok(())
}
fn h_lseek(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let r = unsafe { libc::lseek(hfd(c, 0), x(c, 1) as libc::off_t, x(c, 2) as i32) };
    host_ret(c, r as i64);
    Ok(())
}
/// fcntl(fd, cmd, ...): the argument is the first stack slot
fn h_fcntl(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (fd, cmd, arg) = (x(c, 0) as i32, x(c, 1) as i32, h(c).stack_arg(0));
    if cmd == libc::F_GETPATH {
        if let Some(path) = c.data().sys.stub_fds.get(&fd).cloned() {
            let hh = c.data();
            hh.mem.write(arg, path.as_bytes());
            hh.mem.write(arg + path.len() as u64, &[0]);
            ret(c, 0);
            return Ok(());
        }
    }
    // Code signatures: nothing here is executed natively, and the stub dylibs are unsigned; as under Darling (no
    // code signing) every signature registration and library validation succeeds. F_ADDFILESIGS_RETURN reports the
    // whole file as covered (fsignatures_t.fs_file_start, read back by dyld).
    if matches!(cmd, 59 | 61 | 83 | 97 | 98) {  // F_ADDSIGS F_ADDFILESIGS F_ADDFILESIGS_FOR_DYLD_SIM F_ADDFILESIGS_RETURN F_CHECK_LV
        if cmd == 97 && arg != 0 {
            h(c).mem.w64(arg, i64::MAX as u64);
        }
        ret(c, 0);
        return Ok(());
    }
    let hf = c.data().sys.fds.host(fd);
    if cmd == libc::F_DUPFD || cmd == libc::F_DUPFD_CLOEXEC {
        // a new guest fd >= arg
        let r = unsafe { libc::fcntl(hf, cmd, 0) };
        if r < 0 {
            host_ret(c, -1);
        } else {
            let g = c.data_mut().sys.fds.add(r, arg as i32);
            ret(c, g as u64);
        }
        return Ok(());
    }
    let r = match cmd {
        // Darwin sys/fcntl.h: flock/flocktimeout, allocation/advice, paths, and signature structures.
        7 | 8 | 9 | 10 | 42 | 43 | 44 | 49 | 50 | 59 | 61 | 65 | 66 | 71 | 75 | 83 | 90 | 91 | 92 | 93
        | 97 | 98 | 99 | 100 | 101 | 102 | 103 | 104 | 105 | 111 | 113 => {
            let ptr = if arg == 0 { std::ptr::null_mut() } else { p(c, arg) };
            unsafe { libc::fcntl(hf, cmd, ptr) }
        }
        116 if arg != 0 => { // F_RDADVISEV also contains a pointer to its array of radvisory entries.
            #[repr(C)]
            struct Advice { flags: u32, count: u32, ranges: *mut u8 }
            let m = c.data().mem;
            let ranges = m.r64(arg + 8);
            let advice = Advice { flags: m.r32(arg), count: m.r32(arg + 4),
                ranges: if ranges == 0 { std::ptr::null_mut() } else { p(c, ranges) } };
            unsafe { libc::fcntl(hf, cmd, &advice) }
        }
        116 => unsafe { libc::fcntl(hf, cmd, std::ptr::null::<u8>()) },
        _ => unsafe { libc::fcntl(hf, cmd, arg as libc::c_int) },
    };
    if r < 0 {
        let error = std::io::Error::last_os_error().raw_os_error().unwrap_or(5);
        if c.data().trace {
            eprintln!("a64sim: fcntl pid {} fd {fd} hostfd {hf} cmd {cmd} arg {arg:#x} -> {r} errno {error}", c.data().sys.task);
        }
        fail(c, error);
    } else {
        ret(c, r as u64);
    }
    Ok(())
}
/// ioctl(fd, request, ...): the argument (a pointer for the requests the guest makes) is the first stack slot
fn h_ioctl(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let arg = h(c).stack_arg(0);
    let r = unsafe { libc::ioctl(hfd(c, 0), x(c, 1) as libc::c_ulong, p(c, arg)) };
    host_ret(c, r as i64);
    Ok(())
}
fn h_getcwd(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let r = unsafe { libc::getcwd(p(c, x(c, 0)) as *mut _, x(c, 1) as usize) };
    if r.is_null() { fail(c, libc::ERANGE) } else { ret(c, x(c, 0)) }
    Ok(())
}
fn h_realpath(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let cs = std::ffi::CString::new(h(c).mem.cstr(x(c, 0))).unwrap();
    let out = x(c, 1);
    let r = unsafe { libc::realpath(cs.as_ptr(), p(c, out) as *mut _) };
    if r.is_null() { fail(c, libc::ENOENT) } else { ret(c, out) }
    Ok(())
}
fn h_access(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let cs = stat_path(c, x(c, 0));
    let r = unsafe { libc::access(cs.as_ptr(), x(c, 1) as i32) };
    host_ret(c, r as i64);
    Ok(())
}
/// POSIX named semaphores (sem_open & co.), shared by every process: a sem_t* is a token naming the entry
static NAMED_SEMS: std::sync::LazyLock<std::sync::Mutex<(HashMap<String, u64>, HashMap<u64, i64>)>> =
    std::sync::LazyLock::new(Default::default);
const SEM_TOKEN: u64 = 0x5e5e_0000_0000;
fn h_named_sem(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let name = c.data().sys.thunks[i as usize].name.clone();
    let b = name.trim_start_matches('_');
    let b = b.strip_suffix("$NOCANCEL").unwrap_or(b);
    let mut g = NAMED_SEMS.lock().unwrap();
    let (names, vals) = &mut *g;
    match b {
        // sem_open(name, oflag, ...mode, value): O_CREAT 0x200, O_EXCL 0x800
        "sem_open" => {
            let n = h(c).mem.cstr(x(c, 0));
            let oflag = x(c, 1) as i32;
            if let Some(&t) = names.get(&n) {
                if oflag & 0xa00 == 0xa00 {
                    drop(g);
                    fail(c, libc::EEXIST);
                } else {
                    ret(c, t);
                }
            } else if oflag & 0x200 != 0 {
                let t = SEM_TOKEN + names.len() as u64 + 1;
                names.insert(n, t);
                vals.insert(t, h(c).stack_arg(1) as u32 as i64);
                ret(c, t);
            } else {
                drop(g);
                fail(c, libc::ENOENT);
            }
        }
        "sem_close" => ret(c, 0),
        "sem_unlink" => {
            let n = h(c).mem.cstr(x(c, 0));
            let ok = names.remove(&n).is_some();
            drop(g);
            if ok { ret(c, 0) } else { fail(c, libc::ENOENT) }
        }
        "sem_post" => match vals.get_mut(&x(c, 0)) {
            Some(v) => {
                *v += 1;
                ret(c, 0);
            }
            None => {
                drop(g);
                fail(c, libc::EINVAL);
            }
        },
        // sem_wait blocks: the call runs again a little later (another process may post)
        _ => match vals.get_mut(&x(c, 0)) {
            Some(v) if *v > 0 => {
                *v -= 1;
                ret(c, 0);
            }
            Some(_) if b == "sem_trywait" => {
                drop(g);
                fail(c, libc::EAGAIN);
            }
            Some(_) => {
                let description = crate::kernel::WAITGRAPH.is_some().then(|| {
                    let token = x(c, 0);
                    let name = names.iter().find(|(_, value)| **value == token).map(|(name, _)| name.as_str());
                    format!("named semaphore token={token:#x} name={name:?}")
                });
                drop(g);
                let _ = crate::thread::take_wake(c);
                crate::thread::block_described(c, crate::thread::Wait::Sleep,
                    Some(std::time::Instant::now() + std::time::Duration::from_millis(2)), |_| description);
            }
            None => {
                drop(g);
                fail(c, libc::EINVAL);
            }
        },
    }
    Ok(())
}
/// sched_get_priority_max/min(policy): Darwin's range for every policy (47 / 15)
fn h_sched_priority(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let max = c.data().sys.thunks[i as usize].name.contains("max");
    ret(c, if max { 47 } else { 15 });
    Ok(())
}
/// getfsstat(buf, size, flags): the host's mounted file systems (struct statfs as on a Mac)
fn h_getfsstat(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let r = unsafe { libc::getfsstat(p(c, x(c, 0)) as *mut libc::statfs, x(c, 1) as i32, x(c, 2) as i32) };
    host_ret(c, r as i64);
    Ok(())
}
/// pthread_qos_max_parallelism(qos, flags): the CPUs a QoS class may use (all of the host's)
fn h_max_parallelism(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let n = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(8);
    ret(c, n as u64);
    Ok(())
}
fn h_getentropy(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let r = unsafe { libc::getentropy(p(c, x(c, 0)) as *mut _, x(c, 1) as usize) };
    host_ret(c, r as i64);
    Ok(())
}
fn h_sysctl(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let r = unsafe {
        libc::sysctl(p(c, x(c, 0)) as *mut i32, x(c, 1) as u32, p(c, x(c, 2)) as *mut _, p(c, x(c, 3)) as *mut usize,
                     p(c, x(c, 4)) as *mut _, x(c, 5) as usize)
    };
    host_ret(c, r as i64);
    Ok(())
}
fn sysctlbyname(c: &mut Caller<'_, Host>, name: u64, oldp: u64, oldlenp: u64, newp: u64, newlen: u64) {
    let n = h(c).mem.cstr(name);
    let cs = std::ffi::CString::new(n.clone()).unwrap();
    let r = unsafe { libc::sysctlbyname(cs.as_ptr(), p(c, oldp) as *mut _, p(c, oldlenp) as *mut usize, p(c, newp) as *mut _, newlen as usize) };
    if c.data().trace {
        eprintln!("a64sim:    sysctlbyname {n} -> {r}");
    }
    host_ret(c, r as i64);
}
fn h_sysctlbyname(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    sysctlbyname(c, x(c, 0), x(c, 1), x(c, 2), x(c, 3), x(c, 4));
    Ok(())
}
/// __sysctlbyname(name, namelen, oldp, oldlenp, newp, newlen)
fn h_sysctlbyname_raw(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    sysctlbyname(c, x(c, 0), x(c, 2), x(c, 3), x(c, 4), x(c, 5));
    Ok(())
}
fn h_getrlimit(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let r = unsafe { libc::getrlimit(x(c, 0) as i32, p(c, x(c, 1)) as *mut libc::rlimit) };
    host_ret(c, r as i64);
    Ok(())
}
fn h_gettimeofday(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let tv = x(c, 0);
    let mut t = libc::timeval { tv_sec: 0, tv_usec: 0 };
    unsafe { libc::gettimeofday(&mut t, std::ptr::null_mut()) };
    if tv != 0 {
        let hh = h(c);
        hh.mem.w64(tv, t.tv_sec as u64);
        hh.mem.w32(tv + 8, t.tv_usec as u32);
    }
    ret(c, 0);
    Ok(())
}
/// mach_boottime_usec(): the host's boot time in microseconds since the epoch (the commpage's on XNU)
fn h_boottime_usec(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let mut tv = libc::timeval { tv_sec: 0, tv_usec: 0 };
    let mut len = std::mem::size_of::<libc::timeval>();
    let r = unsafe { libc::sysctlbyname(c"kern.boottime".as_ptr(), &mut tv as *mut _ as *mut _, &mut len, std::ptr::null_mut(), 0) };
    ret(c, if r == 0 { tv.tv_sec as u64 * 1_000_000 + tv.tv_usec as u64 } else { 0 });
    Ok(())
}
/// a call that hands back a new port name through the pointer argument `at` (semaphore_create(task, *sem, ...),
/// host_get_clock_service(host, id, *clock)): a fresh name, never used for IPC
fn new_port_at(c: &mut Caller<'_, Host>, at: u64) {
    let port = c.data().sys.next_port;
    c.data_mut().sys.next_port += 0x100;
    if at != 0 {
        h(c).mem.w32(at, port as u32);
    }
    ret(c, 0);
}
fn h_clock_service(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    new_port_at(c, x(c, 2));
    Ok(())
}
fn h_task_is_self(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    ret(c, (x(c, 0) == TASK_PORT) as u64);
    Ok(())
}
fn h_getpid(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    ret(c, c.data().sys.task as u64);
    Ok(())
}
/// task_info(task, flavor, info, *count): TASK_AUDIT_TOKEN (15) = { auid, euid, egid, ruid, rgid, pid, asid,
/// pidversion } (libxpc's listeners check their own); other flavors fail
fn h_task_info(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (flavor, info, cnt) = (x(c, 1), x(c, 2), x(c, 3));
    let m = h(c).mem;
    if flavor == 15 && info != 0 && cnt != 0 && m.r32(cnt) >= 8 {
        let Some(pid) = crate::kernel::mach(c.data().sys.task).task_for_name(x(c, 0) as u32) else {
            ret(c, 4);
            return Ok(());
        };
        let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
        for (k, v) in [uid, uid, gid, uid, gid, pid, pid, 1].into_iter().enumerate() {
            m.w32(info + 4 * k as u64, v);
        }
        m.w32(cnt, 8);
        ret(c, 0);
    } else {
        ret(c, 4); // KERN_INVALID_ARGUMENT
    }
    Ok(())
}
/// proc_pidinfo(pid, flavor, arg, buf, size) of any process (kernel.rs's table): PROC_PIDTBSDINFO (3, struct
/// proc_bsdinfo, 136 bytes), PROC_PIDT_SHORTBSDINFO (13, proc_bsdshortinfo, 64), PROC_PIDUNIQIDENTIFIERINFO (17,
/// proc_uniqidentifierinfo, 56; libdispatch's "Unable to get the unique pid") and PROC_PIDT_BSDINFOWITHUNIQID (18,
/// both; launchd_sim's "could not get unique pid"), and PROC_PIDPLATFORMINFO (30, the client's Mach-O platform).
/// Returns the bytes written, or zero with errno on failure (the libproc API rather than its BSD syscall).
fn h_proc_pidinfo(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (pid, flavor, buf, size) = (x(c, 0) as i32, x(c, 1) as i32, x(c, 3), x(c, 4) as usize);
    let me = c.data().sys.task;
    let pid = if pid == 0 { me } else { pid as u32 };
    let Some(p) = crate::kernel::procs(|ps| ps.get(&pid).filter(|p| !p.reaped).cloned()) else {
        fail(c, libc::ESRCH);
        ret(c, 0); // libproc's proc_pidinfo reports failure as zero bytes, preserving errno
        return Ok(());
    };
    let need = match flavor {
        3 => 136,
        13 => 64,
        17 => 56,
        18 => 192,
        30 => 4,
        _ => {
            fail(c, libc::EINVAL);
            ret(c, 0);
            return Ok(());
        }
    };
    if buf == 0 || size < need {
        fail(c, libc::ENOMEM);
        ret(c, 0);
        return Ok(());
    }
    let m = h(c).mem;
    m.bytes(buf, need).fill(0);
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    let name = std::path::Path::new(&p.path).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let nb = name.as_bytes();
    let status = if p.status.is_some() { 5 } else { 2 }; // SZOMB, SRUN
    let uniq = |a: u64| {
        m.write(a, &pid.to_le_bytes()); // p_uuid: unique enough
        m.w64(a + 16, 0x1_0000 + pid as u64); // p_uniqueid
        m.w64(a + 24, 0x1_0000 + p.parent as u64); // p_puniqueid
        m.w32(a + 32, 1); // p_idversion
    };
    match flavor {
        13 => {
            for (k, v) in [pid, p.parent, p.pgrp, status].into_iter().enumerate() {
                m.w32(buf + 4 * k as u64, v);
            }
            m.write(buf + 16, &nb[..nb.len().min(15)]);
            for (k, v) in [0, uid, gid, uid, gid, uid, gid].into_iter().enumerate() {
                m.w32(buf + 32 + 4 * k as u64, v);
            }
        }
        17 => uniq(buf),
        30 => m.w32(buf, p.platform),
        _ => {
            for (k, v) in [0, status, 0, pid, p.parent, uid, gid, uid, gid, uid, gid].into_iter().enumerate() {
                m.w32(buf + 4 * k as u64, v);
            }
            m.write(buf + 48, &nb[..nb.len().min(15)]);
            m.write(buf + 64, &nb[..nb.len().min(31)]);
            m.w32(buf + 100, p.pgrp); // pbi_pgid
            if flavor == 18 {
                uniq(buf + 136);
            }
        }
    }
    ret(c, need as u64);
    Ok(())
}

/// A64SIM_CSOPS_TRACE=1 logs kernel-bound XML/DER queries; the simulator's XML section shim can stay in guest code.
static CSOPS_TRACE: std::sync::LazyLock<bool> = std::sync::LazyLock::new(||
    std::env::var("A64SIM_CSOPS_TRACE").is_ok_and(|value| value != "0"));

fn h_csops(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    if !*CSOPS_TRACE { return h_csops_query(c, i); }
    let op = x(c, 1) as u32;
    if !matches!(op, 7 | 16) { return h_csops_query(c, i); }
    let (task, requested_pid, size) = (c.data().sys.task, x(c, 0) as u32, x(c, 3));
    let pid = if requested_pid == 0 { task } else { requested_pid };
    let audit = if c.data().sys.thunks[i as usize].name.contains("audittoken") && x(c, 4) != 0 {
        Some((c.data().mem.r32(x(c, 4) + 20), c.data().mem.r32(x(c, 4) + 28)))
    } else { None };
    let (caller, process) = crate::kernel::procs(|ps| (
        ps.get(&task).map(|p| p.path.clone()).unwrap_or_default(),
        ps.get(&pid).filter(|p| p.status.is_none()).cloned()));
    let result = h_csops_query(c, i);
    let rc = x(c, 0) as i64;
    let errno = if rc == -1 { c.data().mem.r32(c.data().sys.errno) } else { 0 };
    let signature = process.as_ref().and_then(|p| p.signature.get());
    let path = process.as_ref().map_or("<missing>", |p| p.path.as_str());
    let xml_len = signature.and_then(|s| s.xml_entitlements.as_ref()).map(|b| b.len());
    let der_len = signature.and_then(|s| s.der_entitlements.as_ref()).map(|b| b.len());
    let token_mismatch = audit.is_some_and(|(audit_pid, version)| audit_pid != pid || version != 1);
    eprintln!("a64sim: csops task={task} name={} requested_pid={requested_pid} pid={pid} op={op} size={size} audit={audit:?} token_mismatch={token_mismatch} path={path:?} signature_cached={} xml_len={xml_len:?} der_len={der_len:?} rc={rc} errno={errno}",
        caller.rsplit('/').next().unwrap_or(&caller), signature.is_some());
    result
}

/// kern_proc.c csops: status is a native-endian word; identity/team are big-endian blob headers plus a NUL string.
fn h_csops_query(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let (pid, op, out, size) = (x(c, 0) as u32, x(c, 1) as u32, x(c, 2), x(c, 3));
    let pid = if pid == 0 { c.data().sys.task } else { pid };
    let Some(process) = crate::kernel::procs(|ps| ps.get(&pid).filter(|p| p.status.is_none()).cloned()) else {
        fail(c, libc::ESRCH);
        return Ok(());
    };
    let m = c.data().mem;
    if c.data().sys.thunks[i as usize].name.contains("audittoken") {
        let token = x(c, 4);
        if token != 0 && (m.r32(token + 20) != pid || m.r32(token + 28) != 1) {
            fail(c, libc::ESRCH);
            return Ok(());
        }
    }
    if process.signature.get().is_none() {
        match crate::proc::code_signature(&process.path) {
            Ok(signature) => { let _ = process.signature.set(signature); }
            Err(e) => { fail(c, e.raw_os_error().unwrap_or(libc::EINVAL)); return Ok(()); }
        }
    }
    let signature = process.signature.get().unwrap();
    match op {
        0 => {
            if out != 0 { m.w32(out, signature.flags); }
            ret(c, 0);
        }
        5 => {
            if size != 20 { fail(c, libc::EINVAL); return Ok(()); }
            let Some(hash) = signature.cdhash else { fail(c, libc::ENOENT); return Ok(()); };
            if out == 0 { fail(c, libc::EFAULT); return Ok(()); }
            m.write(out, &hash);
            ret(c, 0);
        }
        7 | 16 => {
            if signature.flags & 0x1000_0001 == 0 { fail(c, libc::EINVAL); return Ok(()); }
            let blob = if op == 7 { &signature.xml_entitlements } else { &signature.der_entitlements };
            let Some(blob) = blob else { ret(c, 0); return Ok(()); };
            if size < 8 { fail(c, libc::ERANGE); return Ok(()); }
            if out == 0 { fail(c, libc::EFAULT); return Ok(()); }
            if size < blob.len() as u64 {
                // libsystem_sim_kernel's XML section probe preserves its magic; the DER kernel probe does not.
                m.w32(out, if op == 7 { 0xfade_7171u32.to_be() } else { 0 });
                m.write(out + 4, &(blob.len() as u32).to_be_bytes());
                fail(c, libc::ERANGE);
                return Ok(());
            }
            m.write(out, blob);
            ret(c, 0);
        }
        11 | 14 => {
            if size < 8 { fail(c, libc::ERANGE); return Ok(()); }
            if signature.flags & 0x1000_0001 == 0 { fail(c, libc::EINVAL); return Ok(()); }
            let value = if op == 11 { &signature.identity } else { &signature.team };
            let Some(value) = value else { fail(c, libc::ENOENT); return Ok(()); };
            if out == 0 { fail(c, libc::EFAULT); return Ok(()); }
            let needed = 8 + value.len() as u64 + 1;
            m.w32(out, 0);
            m.write(out + 4, &(needed as u32).to_be_bytes());
            if size < needed { fail(c, libc::ERANGE); return Ok(()); }
            m.write(out + 8, value);
            m.bytes(out + needed - 1, 1)[0] = 0;
            ret(c, 0);
        }
        _ => fail(c, libc::EINVAL),
    }
    Ok(())
}
/// Simulator guests are unsandboxed. The four libsystem_sandbox marshaling entry points have no profile to
/// install or policy to deny; sandbox_check (the observed __sandbox_ms operation 2) consequently succeeds.
fn h_sandbox(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    ret(c, 0);
    Ok(())
}

/// XNU sys_persona.c: a process without an adopted persona has no PIDINFO record (ESRCH).
fn h_persona_pidinfo(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let pid = x(c, 0) as u32;
    let e = if pid != c.data().sys.task && unsafe { libc::getuid() } != 0 { libc::EPERM } else { libc::ESRCH };
    fail(c, e);
    Ok(())
}
/// The other persona calls, answered as macOS's kernel answers a simulator process (measured): it has no persona
/// (kpersona_get, the kpersona_find family: ESRCH, no ids) and may not read or change any (EPERM).
fn h_persona(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    // thunk names carry the symbol's underscore
    let name = c.data().sys.thunks[i as usize].name.clone();
    let (get, find) = (name.ends_with("kpersona_get"), name.contains("kpersona_find"));
    let idlen = if name.ends_with("kpersona_find_by_type") { x(c, 2) } else if find { x(c, 3) } else { 0 };
    if idlen != 0 {
        c.data().mem.w64(idlen, 0);
    }
    fail(c, if get || find { libc::ESRCH } else { libc::EPERM });
    Ok(())
}

fn h_proc_name(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (pid, at, size) = (x(c, 0) as u32, x(c, 1), x(c, 2) as usize);
    let Some(path) = crate::kernel::procs(|ps| ps.get(&pid).map(|p| p.path.clone())) else {
        fail(c, libc::ESRCH);
        return Ok(());
    };
    if at == 0 { fail(c, libc::EFAULT); return Ok(()); }
    if size == 0 { ret(c, 0); return Ok(()); }
    let name = std::path::Path::new(&path).file_name().unwrap_or_default().as_encoded_bytes();
    let n = name.len().min(size - 1);
    c.data().mem.write(at, &name[..n]);
    c.data().mem.bytes(at + n as u64, 1)[0] = 0;
    ret(c, n as u64);
    Ok(())
}

fn h_proc_get_dirty(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    if !crate::kernel::procs(|ps| ps.contains_key(&(x(c, 0) as u32))) { fail(c, libc::ESRCH); }
    else if x(c, 1) == 0 { fail(c, libc::EFAULT); }
    else { c.data().mem.w32(x(c, 1), 0); ret(c, 0); }
    Ok(())
}

/// Darwin rusage_info_v0..v6 grow by appending fields (sys/resource.h). Guest resource accounting starts at zero.
fn h_proc_pid_rusage(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    const SIZES: [usize; 7] = [96, 144, 160, 232, 296, 304, 464];
    if !crate::kernel::procs(|ps| ps.contains_key(&(x(c, 0) as u32))) { fail(c, libc::ESRCH); }
    else if let Some(&size) = SIZES.get(x(c, 1) as usize) {
        if x(c, 2) == 0 { fail(c, libc::EFAULT); }
        else { c.data().mem.bytes(x(c, 2), size).fill(0); ret(c, 0); }
    } else { fail(c, libc::EINVAL); }
    Ok(())
}

fn h_host_io_master(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    crate::kernel::profile_once(c.data().sys.task, "host_get_io_master");
    if x(c, 1) == 0 { ret(c, 4); return Ok(()); }
    let port = crate::kernel::mach(c.data().sys.task).iokit_master();
    c.data().mem.w32(x(c, 1), port);
    ret(c, 0);
    Ok(())
}

fn h_activity_id(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let count = x(c, 1) as i32;
    if !(1..=16).contains(&count) || x(c, 2) == 0 { ret(c, 4); }
    else {
        c.data().mem.w64(x(c, 2), NEXT.fetch_add(count as u64, Ordering::Relaxed));
        ret(c, 0);
    }
    Ok(())
}

/// XNU libsyscall/mach/mig_strncpy.c also zero-fills after the first NUL. A null source copies no characters.
fn h_mig_strncpy(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (dest, src, len) = (x(c, 0), x(c, 1), x(c, 2) as i32);
    if len <= 0 || dest == 0 { ret(c, 0); return Ok(()); }
    let m = c.data().mem;
    let mut copied = 0;
    let mut terminated = src == 0;
    for j in 0..len as u64 - 1 {
        let byte = if terminated { 0 } else { m.r8(src + j) };
        m.bytes(dest + j, 1)[0] = byte;
        if !terminated && byte == 0 { copied = j + 1; terminated = true; }
    }
    m.bytes(dest + len as u64 - 1, 1)[0] = 0;
    if !terminated { copied = len as u64; }
    ret(c, copied);
    Ok(())
}

fn h_mach_error_string(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let message = match x(c, 0) as i32 {
        0 => "(os/kern) successful",
        1 => "(os/kern) invalid address",
        2 => "(os/kern) protection failure",
        3 => "(os/kern) no space available",
        4 => "(os/kern) invalid argument",
        5 => "(os/kern) failure",
        _ => "unknown error code",
    };
    let at = if let Some(&at) = c.data().sys.io.error_strings.get(message) { at } else {
        let h = c.data_mut();
        let at = h.mem.put_cstr(&mut h.sys.arena, message);
        h.sys.io.error_strings.insert(message, at);
        at
    };
    ret(c, at);
    Ok(())
}

/// dup(fd)
fn h_dup(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let r = unsafe { libc::dup(hfd(c, 0)) };
    let r = if r < 0 { r } else { c.data_mut().sys.fds.add(r, 0) };
    host_ret(c, r as i64);
    Ok(())
}
fn h_getuid(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    ret(c, unsafe { libc::getuid() } as u64);
    Ok(())
}
fn h_getgid(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    ret(c, unsafe { libc::getgid() } as u64);
    Ok(())
}
fn h_exit(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let code = x(c, 0) as i32;
    crate::report_stats(c.data());
    Err(crate::proc::Exit(code).into())
}
/// the guest's return addresses along its frame-pointer chain (x29 -> [fp] previous fp, [fp + 8] lr), up to 16, for
/// abort messages: the libc abort's lr alone does not name the code that aborted (crash.py symbolizes each)
pub(crate) fn backtrace(c: &Caller<'_, Host>) -> String {
    let m = c.data().mem;
    let mut fp = x(c, 29);
    let mut s = String::from("\n  frames:");
    for _ in 0..16 {
        if fp == 0 || fp % 8 != 0 || fp < crate::mem::WINDOW_LO || fp + 16 > crate::mem::WINDOW_HI {
            break;
        }
        let (prev, lr) = (m.r64(fp), m.r64(fp + 8));
        if lr == 0 {
            break;
        }
        s += &format!(" {:#x}", lr & 0x00ff_ffff_ffff_ffff);
        if prev <= fp {
            break;
        }
        fp = prev;
    }
    s
}
/// abort_with_payload(namespace, code, payload, size, reason, flags) and friends: the process dies of SIGABRT
fn h_abort_with(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let name = c.data().sys.thunks[i as usize].name.clone();
    let reason = h(c).mem.cstr(x(c, 4));
    eprintln!("a64sim: pid {}: {name}: namespace {} code {:#x}: {reason} (lr {:#x}){}", c.data().sys.task, x(c, 0), x(c, 1),
              x(c, 30), backtrace(c));
    crate::report_stats(c.data());
    Err(crate::proc::Exit(-libc::SIGABRT).into())
}
fn h_abort(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let name = c.data().sys.thunks[i as usize].name.clone();
    eprintln!("a64sim: pid {}: {name} (lr {:#x}){}", c.data().sys.task, x(c, 30), backtrace(c));
    crate::report_stats(c.data());
    Err(crate::proc::Exit(-libc::SIGABRT).into())
}

// ---- memory -----------------------------------------------------------------------------------------------------

fn vm_range(address: u64, size: u64) -> Option<(u64, u64)> {
    let base = address & !(crate::mem::PAGE - 1);
    if size == 0 { return (base <= crate::mem::WINDOW_HI).then_some((base, 0)); }
    let end = address.checked_add(size)?.checked_add(crate::mem::PAGE - 1)? & !(crate::mem::PAGE - 1);
    (end <= crate::mem::WINDOW_HI).then_some((base, end - base))
}

pub(crate) fn vm_file_object(fd: i32) -> u128 {
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd, &mut stat) } != 0 { return 0; }
    ((stat.st_dev as u64 as u128) << 64) | stat.st_ino as u128
}

/// XNU returns the containing map entry, or the next entry above a hole. Guest maps have no nested submaps.
fn h_vm_region(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let recurse = c.data().sys.thunks[i as usize].name.contains("recurse");
    let (address, size, flavor, out, count) = (x(c, 1), x(c, 2), x(c, 3), x(c, 4), x(c, 5));
    let mem = c.data().mem;
    if address == 0 || size == 0 || out == 0 || count == 0 || (recurse && flavor == 0)
        || (!recurse && x(c, 6) == 0) {
        ret(c, 4); return Ok(());
    }
    if crate::kernel::mach(c.data().sys.task).task_for_name(x(c, 0) as u32) != Some(c.data().sys.task) {
        ret(c, 4); return Ok(());
    }
    let available = mem.r32(count);
    let words = if recurse {
        if available >= 21 { 21 } else if available >= 19 { 19 } else if available >= 17 { 17 }
        else if available >= 16 { 16 } else { ret(c, 4); return Ok(()); }
    } else {
        if ![9, 10].contains(&flavor) || available < 9 { ret(c, 4); return Ok(()); }
        9
    };
    let Some((base, region)) = c.data().sys.arena.regions.query(mem.r64(address)) else {
        ret(c, 1); return Ok(());
    };
    let share_mode = c.data().sys.arena.regions.share_mode(&region);
    if c.data().trace {
        eprintln!("a64sim:    vm_region query={:#x} base={base:#x} size={:#x} tag={} recurse={recurse}",
            mem.r64(address), region.end - base, region.user_tag);
    }
    mem.bytes(out, words as usize * 4).fill(0);
    mem.w32(out, region.protection);
    mem.w32(out + 4, region.max_protection);
    mem.w32(out + 8, region.inheritance);
    if recurse {
        mem.w64(out + 12, region.offset);
        mem.w32(out + 20, region.user_tag);
        mem.w32(out + 24, ((region.end - base) / crate::mem::PAGE) as u32);
        mem.w32(out + 40, c.data().sys.arena.regions.references(region.object));
        mem.bytes(out + 46, 2).copy_from_slice(&[region.external_pager as u8, share_mode]);
        let object = if region.object == 0 { base / crate::mem::PAGE } else { region.object as u64 };
        mem.w32(out + 56, object as u32);
        if words >= 19 { mem.w64(out + 68, object); }
        mem.w32(flavor, 0);
    } else {
        mem.w32(out + 12, matches!(share_mode, 4..=6) as u32);
        mem.w64(out + 20, region.offset);
        mem.w32(x(c, 6), 0);
    }
    mem.w64(address, base);
    mem.w64(size, region.end - base);
    mem.w32(count, words);
    ret(c, 0);
    Ok(())
}

fn h_vm_protect(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let posix = c.data().sys.thunks[i as usize].name.trim_start_matches('_') == "mprotect";
    let (address, size, maximum, protection) = if posix { (x(c, 0), x(c, 1), false, x(c, 2) as u32) }
        else { (x(c, 1), x(c, 2), x(c, 3) != 0, x(c, 4) as u32) };
    let kr = if protection & !(7 | 0x10 | 0x40) != 0 { 4 }
        else if let Some((base, size)) = vm_range(address, size) {
            if size == 0 { 0 } else { c.data_mut().sys.arena.regions.protect(base, size, protection, maximum) }
        } else { 4 };
    if kr == 0 && protection & 2 != 0 && size != 0 {
        let (base, len) = vm_range(address, size).unwrap();
        // A previously read-only MAP_SHARED mapping may now admit writes. Other guest protections are metadata.
        unsafe { libc::mprotect(c.data().mem.ptr(base).cast(), len as usize, libc::PROT_READ | libc::PROT_WRITE); }
    }
    if posix && kr != 0 { fail(c, if kr == 1 { libc::ENOMEM } else if kr == 2 { libc::EACCES } else { libc::EINVAL }); }
    else { ret(c, kr); }
    Ok(())
}

fn h_vm_inherit(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let inheritance = x(c, 3) as u32;
    let kr = if inheritance > 2 { 4 }
        else if let Some((base, size)) = vm_range(x(c, 1), x(c, 2)) {
            if size == 0 || c.data_mut().sys.arena.regions.update(base, size, |r| r.inheritance = inheritance) { 0 } else { 1 }
        } else { 4 };
    ret(c, kr);
    Ok(())
}

/// mmap(addr, len, prot, flags, fd, off)
fn h_mmap(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (addr, len, flags, off) = (x(c, 0), x(c, 1), x(c, 3) as i32, x(c, 5));
    if len == 0 || len > crate::mem::WINDOW_HI || (flags & libc::MAP_FIXED != 0 && vm_range(addr, len).is_none()) {
        fail(c, libc::EINVAL); return Ok(());
    }
    let fd = hfd(c, 4);
    let fixed = flags & libc::MAP_FIXED != 0;
    let anon = flags & libc::MAP_ANON != 0;
    let mem = h(c).mem;
    let a = if fixed { addr } else { c.data_mut().sys.arena.reserve(len, crate::mem::PAGE - 1) };
    let ok = if anon {
        mem.zero_map(a, len);
        true
    } else if flags & libc::MAP_SHARED != 0 {
        // SimFramebuffer's ring must share its pages with the display reader, rather than copy on write.
        let prot = libc::PROT_READ | (x(c, 2) as i32 & libc::PROT_WRITE);
        let duplicate = unsafe { libc::dup(fd) };
        if duplicate < 0 { false } else {
            let ok = unsafe { libc::mmap(mem.ptr(a).cast(), crate::mem::page_up(len) as usize, prot,
                libc::MAP_SHARED | libc::MAP_FIXED, duplicate, off as libc::off_t) != libc::MAP_FAILED };
            if ok { c.data_mut().sys.io.remember_mapping(a, crate::mem::page_up(len), duplicate, off); }
            else { unsafe { libc::close(duplicate); } }
            ok
        }
    } else {
        mem.map_file(a, len, fd, off)
    };
    if ok && (anon || flags & libc::MAP_SHARED == 0) { c.data_mut().sys.io.forget_mapping(a, crate::mem::page_up(len)); }
    if ok {
        let mut region = crate::mem::Region::anonymous(if anon { (x(c, 4) >> 24) as u32 & 255 } else { 0 });
        region.protection = x(c, 2) as u32 & 7;
        if flags & libc::MAP_SHARED != 0 {
            region.inheritance = 0;
            region.share_mode = 4;
            if !anon && unsafe { libc::fcntl(fd, libc::F_GETFL) } & libc::O_ACCMODE == libc::O_RDONLY {
                region.max_protection &= !2;
            }
        } else if !anon { region.share_mode = 1; }
        if !anon { region.external_pager = true; region.object = vm_file_object(fd); region.offset = off; }
        c.data_mut().sys.arena.regions.map(a, crate::mem::page_up(len), region);
    } else if !fixed { c.data_mut().sys.arena.regions.unmap(a, crate::mem::page_up(len)); }
    if c.data().trace {
        eprintln!("a64sim:    mmap {addr:#x}+{len:#x} flags {flags:#x} fd {fd} off {off:#x} -> {a:#x} {ok}");
    }
    if ok { ret(c, a) } else { fail(c, libc::EINVAL) }
    Ok(())
}
/// dyld has mapped, fixed up and bound every image and runs initializers next: a launch that restored no snapshot
/// saves one here (dsnap.rs)
fn h_before_initializers(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    if let Some(to) = c.data_mut().sys.dyld_snapshot.take() {
        crate::dsnap::record(c.data(), &to);
    }
    Ok(())
}
fn h_munmap(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let Some((a, len)) = vm_range(x(c, 0), x(c, 1)).filter(|(_, n)| *n != 0) else {
        fail(c, libc::EINVAL); return Ok(());
    };
    h(c).mem.zero_map(a, len);
    c.data_mut().sys.io.forget_mapping(a, len);
    c.data_mut().sys.arena.regions.unmap(a, len);
    ret(c, 0);
    Ok(())
}
/// vm_allocate(task, *addr, size, flags): VM_FLAGS_ANYWHERE (1) or at *addr
fn h_vm_allocate(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (pa, size, flags) = (x(c, 1), x(c, 2), x(c, 3));
    let mem = h(c).mem;
    if pa == 0 { ret(c, 4); return Ok(()); }
    if size == 0 { mem.w64(pa, 0); ret(c, 0); return Ok(()); }
    let a = if flags & 1 != 0 {
        if size > crate::mem::WINDOW_HI { ret(c, 3); return Ok(()); }
        c.data_mut().sys.arena.reserve(size, crate::mem::PAGE - 1)
    } else {
        let Some((a, len)) = vm_range(mem.r64(pa), size) else { ret(c, 4); return Ok(()); };
        if flags & 0x4000 == 0 && c.data().sys.arena.regions.query(a).is_some_and(|(at, _)| at < a + len) {
            ret(c, 3); return Ok(());
        }
        a
    };
    let len = vm_range(a, size).unwrap().1;
    mem.zero_map(a, len);
    c.data_mut().sys.arena.regions.map(a, len, crate::mem::Region::anonymous((flags >> 24) as u32 & 255));
    mem.w64(pa, a);
    c.data_mut().sys.io.forget_mapping(a, crate::mem::page_up(size));
    ret(c, 0);
    Ok(())
}
/// Allocate an unnamed POSIX shared-memory object. Its descriptor survives until the mappings and Mach rights
/// release their own duplicates; unlink immediately so guest exit cannot leave a host namespace object behind.
fn vm_backing(size: u64) -> std::io::Result<i32> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    let mut name = [0i8; 32];
    unsafe {
        libc::snprintf(name.as_mut_ptr(), name.len(), c"/a64sim-%x-%llx".as_ptr(), libc::getpid(), NEXT.fetch_add(1, Ordering::Relaxed));
        let fd = libc::shm_open(name.as_ptr(), libc::O_CREAT | libc::O_EXCL | libc::O_RDWR, 0o600u32);
        if fd < 0 { return Err(std::io::Error::last_os_error()); }
        libc::shm_unlink(name.as_ptr());
        if libc::ftruncate(fd, size as libc::off_t) < 0 {
            let e = std::io::Error::last_os_error();
            libc::close(fd);
            return Err(e);
        }
        Ok(fd)
    }
}

fn h_vm_read(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    if crate::kernel::mach(c.data().sys.task).task_for_name(x(c, 0) as u32) != Some(c.data().sys.task) {
        ret(c, 4); return Ok(());
    }
    let (src, size, out, count) = (x(c, 1), x(c, 2), x(c, 3), x(c, 4));
    let overwrite = c.data().sys.thunks[i as usize].name.contains("overwrite");
    if out == 0 || count == 0 || src.checked_add(size).is_none_or(|end| end > crate::mem::WINDOW_HI)
        || (!overwrite && size > u32::MAX as u64) {
        ret(c, 4); return Ok(());
    }
    let mem = c.data().mem;
    let dest = if overwrite { out } else { c.data_mut().sys.arena.alloc(mem, size) };
    if dest.checked_add(size).is_none_or(|end| end > crate::mem::WINDOW_HI) { ret(c, 1); return Ok(()); }
    unsafe { std::ptr::copy(mem.ptr(src), mem.ptr(dest), size as usize); }
    if overwrite { mem.w64(count, size); } else { mem.w64(out, dest); mem.w32(count, size as u32); }
    ret(c, 0);
    Ok(())
}

/// Named entries retain the page-rounded range and, with MAP_MEM_*_DATA_ADDR, its byte/4K data offset.
/// WIMG cache modes are retained as metadata; WebAssembly memory has no separate hardware cache modes.
fn h_memory_entry(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (sizep, source, permission, out, parent) = (x(c, 1), x(c, 2), x(c, 3) as u32, x(c, 4), x(c, 5) as u32);
    // VM_PROT_ALL / VM_PROT_IS_MASK, MAP_MEM_FLAGS_USER, then GET_MAP_MEM's high-byte cache mode.
    if sizep == 0 || out == 0 || permission & !(7 | 0x40 | 0x00ff_e000 | 0xff00_0000) != 0 {
        ret(c, 4); return Ok(());
    }
    let mem = c.data().mem;
    let requested = mem.r64(sizep);
    let data_flags = permission & 0x900000;
    if permission & 0x010000 != 0 {
        // MAP_MEM_ONLY requires an existing VM-object entry and leaves *size unchanged.
        if data_flags != 0 || source.checked_add(requested).is_none() {
            ret(c, 4); return Ok(());
        }
        let kr = crate::kernel::mach(c.data().sys.task).memory_entry_cache(parent, (permission >> 24) as u8);
        if kr == 0 { mem.w32(out, 0); }
        ret(c, kr);
        return Ok(());
    }
    if permission & 0x020000 != 0 && data_flags != 0 {
        // MAP_MEM_NAMED_CREATE creates an object, rather than preserving bytes at a supplied address.
        ret(c, 4); return Ok(());
    }
    let parent_backing = if parent == 0 { None } else {
        let backing = crate::kernel::mach(c.data().sys.task).memory_entry(parent);
        let Some((fd, info)) = backing else { ret(c, 4); return Ok(()); };
        if info.is_copy { ret(c, 4); return Ok(()); }
        Some((fd, info))
    };
    let use_parent = parent_backing.is_some() && permission & (0x020000 | 0x080000 | 0x200000 | 0x400000) == 0;
    let source = if use_parent && data_flags != 0 {
        let Some(source) = source.checked_add(parent_backing.as_ref().unwrap().1.data_offset) else {
            ret(c, 4); return Ok(());
        };
        source
    } else { source };
    let base = source & !(crate::mem::PAGE - 1);
    let Some(size) = requested.checked_add(source - base).and_then(|s| s.checked_add(crate::mem::PAGE - 1))
        .map(|s| s & !(crate::mem::PAGE - 1)).filter(|&s| s > 0 && s <= crate::mem::WINDOW_HI) else {
        ret(c, 4); return Ok(());
    };
    let data_offset = if permission & 0x800000 != 0 { (source - base) & !0xfff }
        else if data_flags != 0 { source - base } else { 0 };
    let mut protection = permission & 7;
    let mut name = if use_parent { Some(parent_backing.as_ref().unwrap().1.name.clone()) } else { None };
    let mut object_offset = 0;
    let (fd, offset) = if use_parent {
        let (fd, info) = parent_backing.unwrap();
        if base.checked_add(size).is_none_or(|end| end > info.size) {
            ret(c, 4); return Ok(());
        }
        if permission & 0x40 != 0 { protection &= info.protection; }
        if protection & !info.protection != 0 { ret(c, 2); return Ok(()); }
        let Some(offset) = info.offset.checked_add(base) else { ret(c, 4); return Ok(()); };
        object_offset = info.object_offset + base;
        (fd.into_raw_fd(), offset)
    } else {
        drop(parent_backing);
        if permission & 0x020000 != 0 {
            match vm_backing(size) { Ok(fd) => (fd, 0), Err(_) => { ret(c, 3); return Ok(()); } }
        } else {
            if crate::kernel::mach(c.data().sys.task).task_for_name(x(c, 0) as u32) != Some(c.data().sys.task)
                || base.checked_add(size).is_none_or(|end| end > crate::mem::WINDOW_HI) {
                ret(c, 4); return Ok(());
            }
            if permission & 0x200000 == 0 {
                match shared_pages(c, base, size) { Ok(b) => b, Err(kr) => { ret(c, kr); return Ok(()); } }
            } else {
                // MAP_MEM_VM_COPY: a snapshot; the guest pages keep their own memory.
                match snapshot_pages(mem, base, size) { Ok(fd) => (fd, 0), Err(kr) => { ret(c, kr); return Ok(()); } }
            }
        }
    };
    if name.is_none() {
        let snapshot = permission & 0x200000 != 0;
        let object = if permission & 0x020000 != 0 || snapshot { vm_file_object(fd) } else {
            let Some((start, region)) = c.data().sys.arena.regions.query(base).filter(|(at, _)| *at <= base) else {
                unsafe { libc::close(fd); } ret(c, 1); return Ok(());
            };
            object_offset = region.offset + base - start;
            region.object
        };
        name = Some(c.data().sys.arena.regions.name_object(object, !snapshot));
    }
    let info = crate::mach::MemoryEntry { offset, object_offset, size, data_offset, protection, access: (permission >> 24) as u8,
        is_copy: permission & 0x020000 == 0 && permission & 0x600000 != 0, name: name.unwrap() };
    let port = crate::kernel::mach(c.data().sys.task).memory_entry_port(fd, info);
    mem.w32(out, port);
    mem.w64(sizep, size - data_offset);
    ret(c, 0);
    Ok(())
}

/// a new shared-memory object holding the current bytes of guest pages [base, base + size) (an owned descriptor)
fn snapshot_pages(mem: crate::mem::Mem, base: u64, size: u64) -> std::result::Result<i32, u64> {
    let fd = vm_backing(size).map_err(|_| 3u64)?;
    // the current bytes go into the object through a temporary mapping (macOS POSIX shm objects have no read/write,
    // only mmap)
    let tmp = unsafe { libc::mmap(std::ptr::null_mut(), size as usize, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0) };
    if tmp == libc::MAP_FAILED {
        unsafe { libc::close(fd); }
        return Err(3);
    }
    unsafe {
        std::ptr::copy_nonoverlapping(mem.ptr(base), tmp.cast::<u8>(), size as usize);
        libc::munmap(tmp, size as usize);
    }
    Ok(fd)
}

/// The shared backing of guest pages [base, base + size) (an owned descriptor and its offset): the one they already
/// have, or a snapshot of them mapped over them, so every alias (memory entries, vm_remap) observes later writes.
fn shared_pages(c: &mut Caller<'_, Host>, base: u64, size: u64) -> std::result::Result<(i32, u64), u64> {
    if let Some(backing) = c.data().sys.io.shared_backing(base, size) {
        return if backing.0 < 0 { Err(3) } else { Ok(backing) };
    }
    let mem = c.data().mem;
    let fd = snapshot_pages(mem, base, size)?;
    let duplicate = unsafe { libc::dup(fd) };
    if duplicate < 0 || unsafe { libc::mmap(mem.ptr(base).cast(), size as usize, libc::PROT_READ | libc::PROT_WRITE,
        libc::MAP_SHARED | libc::MAP_FIXED, fd, 0) } == libc::MAP_FAILED {
        unsafe { if duplicate >= 0 { libc::close(duplicate); } libc::close(fd); }
        return Err(3);
    }
    c.data_mut().sys.io.remember_mapping(base, size, duplicate, 0);
    Ok((fd, 0))
}

/// vm_remap / mach_vm_remap(target_task, *target_address, size, mask, flags, src_task, src_address, copy,
/// *cur_protection, *max_protection, inheritance), within this task: copy TRUE gives the target a copy of the source's
/// bytes, FALSE makes both ranges the same memory (libobjc's block trampolines remap their code template page).
fn h_vm_remap(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (pa, size, mask, flags, src, copy) = (x(c, 1), x(c, 2), x(c, 3), x(c, 4), x(c, 6), x(c, 7) & 1 != 0);
    let task = c.data().sys.task;
    {
        let mm = crate::kernel::mach(task);
        if mm.task_for_name(x(c, 0) as u32) != Some(task) || mm.task_for_name(x(c, 5) as u32) != Some(task) {
            drop(mm);
            ret(c, 4); return Ok(());
        }
    }
    let base = src & !(crate::mem::PAGE - 1);
    let Some(len) = size.checked_add(src - base).map(crate::mem::page_up)
        .filter(|&l| l > 0 && base.checked_add(l).is_some_and(|end| end <= crate::mem::WINDOW_HI)) else {
        ret(c, 4); return Ok(());
    };
    if pa == 0 || mask >= crate::mem::WINDOW_HI {
        ret(c, 4); return Ok(());
    }
    if !c.data().sys.arena.regions.covers(base, len) { ret(c, 1); return Ok(()); }
    let mem = c.data().mem;
    let a = if flags & 1 != 0 {
        c.data_mut().sys.arena.reserve(len, mask)
    } else { mem.r64(pa) & !(crate::mem::PAGE - 1) };
    if a.checked_add(len).is_none_or(|end| end > crate::mem::WINDOW_HI) || (a < base + len && base < a + len) {
        ret(c, 4); return Ok(());
    }
    if copy {
        mem.zero_map(a, len);
        c.data_mut().sys.io.forget_mapping(a, len);
        unsafe { std::ptr::copy_nonoverlapping(mem.ptr(base), mem.ptr(a), len as usize); }
    } else {
        let (fd, offset) = match shared_pages(c, base, len) { Ok(b) => b, Err(kr) => { ret(c, kr); return Ok(()); } };
        if unsafe { libc::mmap(mem.ptr(a).cast(), len as usize, libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED | libc::MAP_FIXED, fd, offset as libc::off_t) } == libc::MAP_FAILED {
            unsafe { libc::close(fd); }
            ret(c, 3); return Ok(());
        }
        c.data_mut().sys.io.remember_mapping(a, len, fd, offset);
    }
    let inheritance = c.data().stack_arg(2) as u32;
    let mut current_protection = 7;
    let mut maximum_protection = 7;
    let mut cursor = base;
    while cursor < base + len {
        let (region_start, mut region) = c.data().sys.arena.regions.query(cursor).unwrap();
        let chunk = (region.end.min(base + len)) - cursor;
        current_protection &= region.protection;
        maximum_protection &= region.max_protection;
        region.offset += cursor - region_start;
        region.inheritance = inheritance;
        let tag = (flags >> 24) as u32 & 255;
        if tag != 0 { region.user_tag = tag; }
        if copy { region.share_mode = 1; }
        c.data_mut().sys.arena.regions.map(a + cursor - base, chunk, region);
        cursor += chunk;
    }
    let h = c.data();
    // the mapping's first page, or with VM_FLAGS_RETURN_DATA_ADDR the source address's counterpart in it
    mem.w64(pa, if flags & 0x100000 != 0 { a + (src - base) } else { a });
    let (cur, max) = (h.stack_arg(0), h.stack_arg(1));
    if cur != 0 { mem.w32(cur, current_protection); }
    if max != 0 { mem.w32(max, maximum_protection); }
    ret(c, 0);
    Ok(())
}

/// mach_vm_map maps a named entry's pages and optionally returns its preserved byte/4K data address.
fn h_vm_map(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (pa, size, mask, flags, object, offset, copy) = (x(c, 1), x(c, 2), x(c, 3), x(c, 4), x(c, 5), x(c, 6), x(c, 7) != 0);
    if pa == 0 || size == 0 || size > crate::mem::WINDOW_HI || mask >= crate::mem::WINDOW_HI {
        ret(c, 4); return Ok(());
    }
    let backing = if object == 0 { None } else {
        let backing = crate::kernel::mach(c.data().sys.task).memory_entry(object as u32);
        let Some(backing) = backing else { ret(c, 4); return Ok(()); };
        Some(backing)
    };
    let (len, backing_offset, data_offset) = if let Some((_, info)) = &backing {
        let Some(offset) = offset.checked_add(if flags & 0x900000 != 0 { info.data_offset } else { 0 }) else {
            ret(c, 4); return Ok(());
        };
        if offset.checked_add(size).is_none_or(|end| end > info.size) {
            ret(c, 4); return Ok(());
        }
        let data_offset = if flags & 0x900000 == 0 { 0 } else {
            let delta = offset & (crate::mem::PAGE - 1);
            if flags & 0x800000 != 0 { delta & !0xfff } else { delta }
        };
        if info.is_copy {
            // XNU maps an entry-list handle as a whole, even when the caller requests a smaller size.
            (info.size, info.offset, data_offset)
        } else {
            let offset = offset - data_offset;
            if offset % crate::mem::PAGE != 0 { ret(c, 4); return Ok(()); }
            (crate::mem::page_up(size + data_offset), info.offset + offset, data_offset)
        }
    } else { (crate::mem::page_up(size), 0, 0) };
    let mut region = crate::mem::Region::anonymous((flags >> 24) as u32 & 255);
    // Apple's fixed 32-bit arguments after x7 occupy consecutive four-byte stack slots.
    region.protection = c.data().mem.r32(c.data().sp()) & 7;
    region.max_protection = c.data().mem.r32(c.data().sp() + 4) & 7;
    region.inheritance = c.data().mem.r32(c.data().sp() + 8);
    let name = backing.as_ref().map(|(_, info)| info.name.clone());
    if let Some((_, info)) = &backing {
        if region.protection & !info.protection != 0 || region.max_protection & !info.protection != 0 {
            ret(c, 17); return Ok(());
        }
        region.object = info.name.object;
        region.offset = info.object_offset + backing_offset - info.offset;
        region.share_mode = if copy || (info.is_copy && !info.name.shared()) { 1 } else { 2 };
    }
    let mem = h(c).mem;
    let a = if flags & 1 != 0 {
        c.data_mut().sys.arena.reserve(len, mask)
    } else { mem.r64(pa) };
    if a % crate::mem::PAGE != 0 || a.checked_add(len).is_none_or(|end| end > crate::mem::WINDOW_HI) {
        ret(c, 4); return Ok(());
    }
    if let Some((fd, _)) = backing {
        let prot = libc::PROT_READ | (c.data().stack_arg(0) as i32 & libc::PROT_WRITE);
        // Darwin POSIX shm objects accept MAP_SHARED only. A copy mapping takes a private snapshot instead.
        let result = unsafe { libc::mmap(if copy { std::ptr::null_mut() } else { mem.ptr(a).cast() }, len as usize, prot,
            libc::MAP_SHARED | if copy { 0 } else { libc::MAP_FIXED }, fd.as_raw_fd(), backing_offset as libc::off_t) };
        if result == libc::MAP_FAILED { ret(c, 3); return Ok(()); }
        if copy {
            mem.zero_map(a, len);
            unsafe { std::ptr::copy_nonoverlapping(result.cast::<u8>(), mem.ptr(a), len as usize); libc::munmap(result, len as usize); }
            c.data_mut().sys.io.forget_mapping(a, len);
        } else { c.data_mut().sys.io.remember_mapping(a, len, fd.into_raw_fd(), backing_offset); }
    } else {
        mem.zero_map(a, len);
        c.data_mut().sys.io.forget_mapping(a, len);
    }
    if let Some(name) = &name { c.data_mut().sys.arena.regions.import_object(name); }
    c.data_mut().sys.arena.regions.map(a, len, region);
    if c.data().trace {
        eprintln!("a64sim:    vm_map base={a:#x} size={len:#x} flags={flags:#x} tag={} lr={:#x}", region.user_tag, x(c, 30));
    }
    mem.w64(pa, a + data_offset);
    ret(c, 0);
    Ok(())
}
fn h_vm_deallocate(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (addr, size) = (x(c, 1), x(c, 2));
    if size != 0 {
        let base = addr & !(crate::mem::PAGE - 1);
        let Some(end) = addr.checked_add(size).and_then(|end| end.checked_add(crate::mem::PAGE - 1))
            .map(|end| end & !(crate::mem::PAGE - 1)).filter(|&end| end <= crate::mem::WINDOW_HI) else {
            ret(c, 4); return Ok(());
        };
        h(c).mem.zero_map(base, end - base);
        c.data_mut().sys.io.forget_mapping(base, end - base);
        c.data_mut().sys.arena.regions.unmap(base, end - base);
    }
    ret(c, 0);
    Ok(())
}
/// vm_copy(task, src, size, dst)
fn h_vm_copy(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    if !c.data().sys.arena.regions.covers(x(c, 1), x(c, 2))
        || !c.data().sys.arena.regions.covers(x(c, 3), x(c, 2)) {
        ret(c, 1); return Ok(());
    }
    unsafe { std::ptr::copy(p(c, x(c, 1)), p(c, x(c, 3)), x(c, 2) as usize) };
    ret(c, 0);
    Ok(())
}

// ---- Mach -----------------------------------------------------------------------------------------------------------

fn h_task_self(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    ret(c, TASK_PORT);
    Ok(())
}
fn h_host_self(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    ret(c, HOST_PORT);
    Ok(())
}
/// Special-port getters copy a send right, so a temporary lookup can be deallocated without losing bootstrap.
fn h_task_special_port(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (which, at) = (x(c, 1), x(c, 2));
    if at == 0 || which > 16 {
        ret(c, 4); // KERN_INVALID_ARGUMENT
        return Ok(());
    }
    let port = match which {
        1 => TASK_PORT,         // TASK_KERNEL_PORT
        4 => BOOTSTRAP_PORT,    // TASK_BOOTSTRAP_PORT
        w => 0x70_0003 + 0x100 * w,
    };
    let name = crate::kernel::mach(c.data().sys.task).copy_send_name(port as u32);
    if let Some(name) = name {
        h(c).mem.w32(at, name);
        ret(c, 0);
    } else {
        h(c).mem.w32(at, 0);
        ret(c, 17); // KERN_INVALID_RIGHT
    }
    Ok(())
}
/// mach_absolute_time(): nanoseconds on the host's monotonic clock (timebase 1/1)
pub fn mach_now() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut ts) };
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}
/// mach_get_times(*absolute, *continuous, *timespec): the clocks read together (libdispatch's timers)
fn h_mach_get_times(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (abs, cont, ts) = (x(c, 0), x(c, 1), x(c, 2));
    let now = mach_now();
    let m = h(c).mem;
    if abs != 0 {
        m.w64(abs, now);
    }
    if cont != 0 {
        m.w64(cont, now);
    }
    if ts != 0 {
        let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        m.w64(ts, d.as_secs());
        m.w64(ts + 8, d.subsec_nanos() as u64);
    }
    ret(c, 0);
    Ok(())
}
fn h_mach_absolute_time(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    ret(c, mach_now());
    Ok(())
}
fn h_timebase_info(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let a = x(c, 0);
    h(c).mem.w32(a, 1);
    h(c).mem.w32(a + 4, 1);
    ret(c, 0);
    Ok(())
}

// ---- errno, TSD, pthread ----------------------------------------------------------------------------------------

fn h_error(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    ret(c, c.data().sys.errno);
    Ok(())
}
/// pthread_equal(a, b)
fn h_pthread_equal(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let r = (x(c, 0) == x(c, 1)) as u64;
    ret(c, r);
    Ok(())
}
/// pthread_cpu_number_np(size_t *cpu): one guest thread, on cpu 0
fn h_cpu_number(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    if x(c, 0) != 0 {
        h(c).mem.w64(x(c, 0), 0);
    }
    ret(c, 0);
    Ok(())
}
/// pthread_getugid_np(uid*, gid*): ESRCH, as for a thread without its own credentials (the usual case)
fn h_getugid(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    ret(c, 3);
    Ok(())
}
fn h_stacksize(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let size = c.data().sys.th.list.iter().find(|t| t.self_ == x(c, 0)).map_or(0, |t| t.stack_size);
    ret(c, size);
    Ok(())
}
fn h_stackaddr(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let top = c.data().sys.th.list.iter().find(|t| t.self_ == x(c, 0)).map_or(0, |t| t.stack_top + 0x100);
    ret(c, top);
    Ok(())
}
fn h_key_create(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (out, destructor) = (x(c, 0), x(c, 1));
    let keys = &mut c.data_mut().sys.th.keys.0;
    if let Some(key) = (256..keys.len()).find(|&key| keys[key] == 0) {
        keys[key] = !destructor;
        c.data().mem.w64(out, key as u64);
        ret(c, 0);
    } else {
        ret(c, libc::EAGAIN as u64);
    }
    Ok(())
}
fn h_key_delete(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let key = x(c, 0) as usize;
    let h = c.data_mut();
    let keys = &mut h.sys.th.keys.0;
    if key < 256 || key >= keys.len() || keys[key] == 0 {
        ret(c, libc::EINVAL as u64);
        return Ok(());
    }
    keys[key] = 0;
    // Darwin clears this key in every pthread, without invoking its destructor.
    for t in &h.sys.th.list { h.mem.w64(t.tsd + 8 * key as u64, 0); }
    ret(c, 0);
    Ok(())
}
fn h_key_init(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (key, destructor) = (x(c, 0) as usize, x(c, 1));
    if !(10..256).contains(&key) {
        ret(c, libc::EINVAL as u64);
    } else {
        let slot = &mut c.data_mut().sys.th.keys.0[key];
        if *slot == 0 { *slot = !destructor; }
        ret(c, 0);
    }
    Ok(())
}
fn h_getspecific(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let key = x(c, 0);
    let h = c.data();
    let value = if key < 768 { h.mem.r64(h.sys.tsd + 8 * key) } else { 0 };
    ret(c, value);
    Ok(())
}
fn h_setspecific(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let (key, value) = (x(c, 0) as usize, x(c, 1));
    let is_static = c.data().sys.thunks[i as usize].name.contains("static");
    let h = c.data_mut();
    let valid = if is_static { key < 256 }
        else { (10..768).contains(&key) && (key < 256 || h.sys.th.keys.0[key] != 0) };
    if valid {
        h.mem.w64(h.sys.tsd + 8 * key as u64, value);
        if !is_static && key < 256 && h.sys.th.keys.0[key] == 0 { h.sys.th.keys.0[key] = u64::MAX; }
        ret(c, 0);
    } else {
        ret(c, libc::EINVAL as u64);
    }
    Ok(())
}
/// pthread_once(once_t*, fn): our "done" mark is the second word
fn h_pthread_once(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (o, f) = (x(c, 0), x(c, 1));
    if crate::thread::once_wait(c, o + 8) { return Ok(()); }
    if h(c).mem.r64(o + 8) != 0x0d0e {
        crate::thread::begin_once(c.data_mut(), o + 8, 0x0d0e, f, None, 0);
    } else { ret(c, 0); }
    Ok(())
}
/// _os_once(pred*, ctxt, func) / dispatch_once_f style: *pred = ~0 when done
fn h_os_once(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (pred, ctx, f) = (x(c, 0), x(c, 1), x(c, 2));
    if crate::thread::once_wait(c, pred) { return Ok(()); }
    if h(c).mem.r64(pred) != u64::MAX {
        crate::thread::begin_once(c.data_mut(), pred, u64::MAX, f, Some(ctx), 0);
    } else { ret(c, 0); }
    Ok(())
}
/// _os_alloc_once(struct { long once; void *ptr; } *slot, size, init): the slot's zeroed allocation
fn h_os_alloc_once(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (slot, size, init) = (x(c, 0), x(c, 1), x(c, 2));
    if crate::thread::once_wait(c, slot) { return Ok(()); }
    let mem = h(c).mem;
    if mem.r64(slot) != u64::MAX {
        let a = c.data_mut().sys.arena.alloc(mem, size);
        mem.w64(slot + 8, a);
        if init != 0 {
            crate::thread::begin_once(c.data_mut(), slot, u64::MAX, init, Some(a), a);
            return Ok(());
        }
        mem.w64(slot, u64::MAX);
    }
    ret(c, mem.r64(slot + 8));
    Ok(())
}
fn h_qos_default(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    ret(c, 0x15); // QOS_CLASS_DEFAULT
    Ok(())
}

// ---- libplatform: string and memory functions on the host -------------------------------------------------------

fn h_memmove(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    unsafe { std::ptr::copy(p(c, x(c, 1)), p(c, x(c, 0)), x(c, 2) as usize) };
    ret(c, x(c, 0));
    Ok(())
}
fn h_memset(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    unsafe { std::ptr::write_bytes(p(c, x(c, 0)), x(c, 1) as u8, x(c, 2) as usize) };
    ret(c, x(c, 0));
    Ok(())
}
fn h_bzero(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    unsafe { std::ptr::write_bytes(p(c, x(c, 0)), 0, x(c, 1) as usize) };
    Ok(())
}
/// memset_pattern{4,8,16}(dst, pattern, len)
fn h_memset_pattern(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let name = &c.data().sys.thunks[i as usize].name;
    let w: usize = if name.ends_with('4') { 4 } else if name.ends_with('8') { 8 } else { 16 };
    let (d, s, n) = (x(c, 0), x(c, 1), x(c, 2) as usize);
    let mem = h(c).mem;
    let pat = mem.bytes(s, w).to_vec();
    let dst = mem.bytes(d, n);
    for (k, b) in dst.iter_mut().enumerate() {
        *b = pat[k % w];
    }
    Ok(())
}
fn h_memcmp(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let r = unsafe { libc::memcmp(p(c, x(c, 0)) as *const _, p(c, x(c, 1)) as *const _, x(c, 2) as usize) };
    ret(c, r as i64 as u64);
    Ok(())
}
fn h_memchr(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let s = x(c, 0);
    let r = unsafe { libc::memchr(p(c, s) as *const _, x(c, 1) as i32, x(c, 2) as usize) };
    ret(c, if r.is_null() { 0 } else { s + (r as usize - p(c, s) as usize) as u64 });
    Ok(())
}
fn h_strlen(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    ret(c, unsafe { libc::strlen(p(c, x(c, 0)) as *const _) } as u64);
    Ok(())
}
fn h_strnlen(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    ret(c, unsafe { libc::strnlen(p(c, x(c, 0)) as *const _, x(c, 1) as usize) } as u64);
    Ok(())
}
fn h_strcmp(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    ret(c, unsafe { libc::strcmp(p(c, x(c, 0)) as *const _, p(c, x(c, 1)) as *const _) } as i64 as u64);
    Ok(())
}
fn h_strncmp(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    ret(c, unsafe { libc::strncmp(p(c, x(c, 0)) as *const _, p(c, x(c, 1)) as *const _, x(c, 2) as usize) } as i64 as u64);
    Ok(())
}
fn h_strchr(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let s = x(c, 0);
    let r = unsafe { libc::strchr(p(c, s) as *const _, x(c, 1) as i32) };
    ret(c, if r.is_null() { 0 } else { s + (r as usize - p(c, s) as usize) as u64 });
    Ok(())
}
fn h_strcpy(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    unsafe { libc::strcpy(p(c, x(c, 0)) as *mut _, p(c, x(c, 1)) as *const _) };
    ret(c, x(c, 0));
    Ok(())
}
/// strncpy(dst, src, n): copies up to n bytes, zero-filling the rest
fn h_strncpy(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    unsafe { libc::strncpy(p(c, x(c, 0)) as *mut _, p(c, x(c, 1)) as *const _, x(c, 2) as usize) };
    ret(c, x(c, 0));
    Ok(())
}
fn h_strlcpy(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let src = h(c).mem.cstr(x(c, 1));
    let (d, n) = (x(c, 0), x(c, 2) as usize);
    if n > 0 {
        let k = src.len().min(n - 1);
        h(c).mem.write(d, &src.as_bytes()[..k]);
        h(c).mem.write(d + k as u64, &[0]);
    }
    ret(c, src.len() as u64);
    Ok(())
}
fn h_strlcat(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (d, n) = (x(c, 0), x(c, 2) as usize);
    let cur = h(c).mem.cstr(d).len();
    let src = h(c).mem.cstr(x(c, 1));
    if cur < n {
        let k = src.len().min(n - cur - 1);
        h(c).mem.write(d + cur as u64, &src.as_bytes()[..k]);
        h(c).mem.write(d + (cur + k) as u64, &[0]);
    }
    ret(c, (cur.min(n) + src.len()) as u64);
    Ok(())
}
/// ffs / fls family: the 1-based index of the lowest / highest set bit (0 for 0)
fn h_bitscan(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let name = c.data().sys.thunks[i as usize].name.clone();
    let v = x(c, 0);
    let v = if name.ends_with("ll") || name.ends_with('l') { v } else { v & 0xffff_ffff };
    let r = if v == 0 { 0 } else if name.contains("ffs") { v.trailing_zeros() + 1 } else { 64 - v.leading_zeros() };
    ret(c, r as u64);
    Ok(())
}
/// guarded_open_np / guarded_open_dprotected_np: mode is the first variadic argument for both APIs.
/// The guard is not enforced here; file creation still uses Darwin arm64's stack-based vararg ABI.
fn h_guarded_open(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let path = h(c).mem.cstr(x(c, 0));
    let flags = x(c, 3) as i32;
    let mode = if flags & libc::O_CREAT != 0 { h(c).stack_arg(0) as u32 } else { 0 };
    open_path(c, &path, flags, mode, None);
    Ok(())
}
/// guarded_close_np(fd, *guard)
fn h_guarded_close(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let fd = x(c, 0) as i32;
    c.data_mut().sys.stub_fds.remove(&fd);
    if c.data_mut().sys.fds.close(fd) { ret(c, 0) } else { fail(c, libc::EBADF) }
    Ok(())
}
/// guarded_write_np(fd, *guard, buf, n) / guarded_pwrite_np(fd, *guard, buf, n, off)
fn h_guarded_write(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let pw = c.data().sys.thunks[i as usize].name.contains("pwrite");
    let (buf, n) = (p(c, x(c, 2)), x(c, 3) as usize);
    let r = unsafe { if pw { libc::pwrite(hfd(c, 0), buf as *const _, n, x(c, 4) as libc::off_t) } else { libc::write(hfd(c, 0), buf as *const _, n) } };
    host_ret(c, r as i64);
    Ok(())
}
fn h_strstr(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let s = x(c, 0);
    let r = unsafe { libc::strstr(p(c, s) as *const _, p(c, x(c, 1)) as *const _) };
    ret(c, if r.is_null() { 0 } else { s + (r as usize - p(c, s) as usize) as u64 });
    Ok(())
}

// ---- atomics and locks (one thread: plain memory operations) ------------------------------------------------------

/// OSAtomic's intrusive stack: the link is at the caller-supplied offset. No guest can run during a handler.
fn h_atomic_queue(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let m = c.data().mem;
    let head = x(c, 0);
    let first = m.r64(head);
    if c.data().sys.thunks[i as usize].name.contains("Dequeue") {
        if first != 0 { m.w64(head, m.r64(first + x(c, 1))); m.w64(head + 8, m.r64(head + 8).wrapping_add(1)); }
        ret(c, first);
    } else {
        let item = x(c, 1);
        m.w64(item + x(c, 2), first);
        m.w64(head, item);
        m.w64(head + 8, m.r64(head + 8).wrapping_add(1));
        ret(c, 0);
    }
    Ok(())
}

/// OSAtomicCompareAndSwap{32,64,Ptr,Long,Int}[Barrier](old, new, ptr)
fn h_cas(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let name = &c.data().sys.thunks[i as usize].name;
    let wide = !name.contains("32") && !name.contains("Int");
    let (old, new, a) = (x(c, 0), x(c, 1), x(c, 2));
    let mem = h(c).mem;
    let ok = if wide {
        let v = mem.r64(a);
        if v == old { mem.w64(a, new) }
        v == old
    } else {
        let v = mem.r32(a);
        if v == old as u32 { mem.w32(a, new as u32) }
        v == old as u32
    };
    ret(c, ok as u64);
    Ok(())
}
/// OSAtomicAdd{32,64}[Barrier](amount, ptr) -> new value
fn h_atomic_add(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let wide = c.data().sys.thunks[i as usize].name.contains("64");
    let (amt, a) = (x(c, 0), x(c, 1));
    let mem = h(c).mem;
    let v = if wide {
        let v = mem.r64(a).wrapping_add(amt);
        mem.w64(a, v);
        v
    } else {
        let v = mem.r32(a).wrapping_add(amt as u32);
        mem.w32(a, v);
        v as i32 as i64 as u64
    };
    ret(c, v);
    Ok(())
}
/// OSAtomic{Increment,Decrement}{32,64}[Barrier](ptr)
fn h_atomic_incdec(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let name = c.data().sys.thunks[i as usize].name.clone();
    let wide = name.contains("64");
    let d: i64 = if name.contains("Decrement") { -1 } else { 1 };
    let a = x(c, 0);
    let mem = h(c).mem;
    let v = if wide {
        let v = mem.r64(a).wrapping_add(d as u64);
        mem.w64(a, v);
        v
    } else {
        let v = mem.r32(a).wrapping_add(d as u32);
        mem.w32(a, v);
        v as i32 as i64 as u64
    };
    ret(c, v);
    Ok(())
}

// ---- setjmp / longjmp ---------------------------------------------------------------------------------------------
// Our own jmp_buf layout (both sides are ours): x19-x30, sp, d8-d15.

fn h_setjmp(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let hh = h(c);
    let b = hh.x(0);
    for (k, r) in (19..=30).enumerate() {
        hh.mem.w64(b + 8 * k as u64, hh.x(r));
    }
    hh.mem.w64(b + 8 * 12, hh.sp());
    for k in 0..8 {
        hh.mem.w64(b + 8 * (13 + k as u64), hh.d(8 + k));
    }
    hh.set_x(0, 0);
    Ok(())
}
fn h_longjmp(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let hh = h(c);
    let (b, v) = (hh.x(0), hh.x(1) as u32);
    for (k, r) in (19..=30).enumerate() {
        hh.set_x(r, hh.mem.r64(b + 8 * k as u64));
    }
    hh.set_sp(hh.mem.r64(b + 8 * 12));
    for k in 0..8 {
        hh.set_d(8 + k, hh.mem.r64(b + 8 * (13 + k as u64)));
    }
    hh.set_x(0, if v == 0 { 1 } else { v as u64 });
    hh.set_pc(hh.x(30)); // back to setjmp's caller (the svc block then dispatches on the pc)
    Ok(())
}

// ---- dyld_sim helpers --------------------------------------------------------------------------------------------

/// vlog(fmt, va_list) / vwarn: a small printf over Apple's va_list (a pointer to 8-byte slots)
pub fn guest_format(mem: Mem, fmt: &str, mut slot: u64) -> String {
    let mut out = String::new();
    let mut it = fmt.chars().peekable();
    while let Some(ch) = it.next() {
        if ch != '%' {
            out.push(ch);
            continue;
        }
        let mut spec = String::new();
        while let Some(&n) = it.peek() {
            it.next();
            if n.is_ascii_alphabetic() && !"lhqzjt".contains(n) || n == '%' {
                spec.push(n);
                break;
            }
            spec.push(n);
        }
        let conv = spec.chars().last().unwrap_or('%');
        if conv == '%' {
            out.push('%');
            continue;
        }
        let v = mem.r64(slot);
        slot += 8;
        match conv {
            's' => out.push_str(&mem.cstr(v)),
            'd' | 'i' => out.push_str(&(if spec.contains('l') { v as i64 } else { v as i32 as i64 }).to_string()),
            'u' => out.push_str(&v.to_string()),
            'x' | 'X' => out.push_str(&format!("{v:x}")),
            'p' => out.push_str(&format!("{v:#x}")),
            'c' => out.push(v as u8 as char),
            _ => out.push_str(&format!("<%{spec}>")),
        }
    }
    out
}
fn h_vlog(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let s = guest_format(h(c).mem, &h(c).mem.cstr(x(c, 0)), x(c, 1));
    eprint!("{s}");
    Ok(())
}
fn h_process_info(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    ret(c, c.data().sys.image_infos);
    Ok(())
}
fn h_amfi(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    if x(c, 1) != 0 {
        h(c).mem.w64(x(c, 1), 0x7f); // allow everything
    }
    ret(c, 0);
    Ok(())
}
fn h_notify_get(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    if x(c, 1) != 0 {
        h(c).mem.w32(x(c, 1), 0);
    }
    ret(c, 0);
    Ok(())
}

/// dyld_sim's SyscallHelpers (version 18), in its order (x86Sim linux/arm64jit/host.cpp build_syscall_helpers)
pub const DYLD_HELPERS: &[(&str, Handler)] = &[
    ("open", h_open), ("close", h_close), ("pread", h_pread), ("write", h_write), ("mmap", h_mmap),
    ("munmap", h_munmap), ("madvise", h_zero), ("stat", h_stat), ("fcntl", h_fcntl), ("ioctl", h_ioctl),
    ("issetugid", h_zero), ("getcwd", h_getcwd), ("realpath$DARWIN_EXTSN", h_realpath), ("vm_allocate", h_vm_allocate),
    ("vm_deallocate", h_vm_deallocate), ("vm_protect", h_vm_protect), ("vlog", h_vlog), ("vwarn", h_vlog),
    ("pthread_mutex_lock", h_zero), ("pthread_mutex_unlock", h_zero), ("mach_thread_self", crate::thread::h_thread_port),
    ("mach_port_deallocate", crate::mach::h_deallocate), ("task_self_trap", h_task_self), ("mach_timebase_info", h_timebase_info),
    ("OSAtomicCompareAndSwapPtrBarrier", h_cas), ("OSMemoryBarrier", h_noop), ("getProcessInfo", h_process_info),
    ("__error", h_error), ("mach_absolute_time", h_mach_absolute_time), ("thread_switch", h_zero),
    ("opendir_fake", h_zero), ("readdir_r", h_zero), ("closedir", h_zero), ("cs_load_notifier", h_noop),
    ("cs_unload_notifier", h_noop), ("proc_regionfilename", h_zero), ("getpid", h_getpid),
    ("mach_port_insert_right", crate::mach::h_insert_right), ("mach_port_allocate", crate::mach::h_allocate),
    ("mach_msg", crate::mach::h_mach_msg),
    ("abort_with_payload", h_abort_with), ("task_register_dyld_image_infos", h_zero),
    ("task_unregister_dyld_image_infos", h_zero), ("task_get_dyld_image_infos", h_kern_failure),
    ("task_register_dyld_shared_cache_image_info", h_zero), ("task_register_dyld_set_dyld_state", h_zero),
    ("task_register_dyld_get_process_state", h_kern_failure), ("task_info", h_kern_failure), ("thread_info", h_kern_failure),
    ("kdebug_is_enabled", h_zero), ("kdebug_trace", h_zero), ("kdebug_trace_string", h_zero),
    ("amfi_check_dyld_policy_self", h_amfi), ("notifyMonitorOfMainCalled", h_noop),
    ("notifyMonitorOfImageListChanges", h_noop), ("mach_msg_destroy", crate::mach::h_msg_destroy),
    ("mach_port_construct", crate::mach::h_construct), ("mach_port_destruct", crate::mach::h_destruct),
    ("fstat$INODE64", h_fstat), ("vm_copy", h_vm_copy),
    ("task_dyld_process_info_notify_get", h_notify_get), ("fsgetpath", h_enosys), ("getattrlistbulk", h_enosys),
    ("getattrlist", h_enosys), ("getfsstat$INODE64", h_zero), ("notifyMonitorOfDyldBeforeInitializers", h_before_initializers),
    ("sysctlbyname", h_sysctlbyname),
];

/// the handler of a libsystem_kernel/platform/pthread export (trie name, with its leading underscore)
pub fn handler(export: &str) -> Handler {
    let n = export.strip_prefix('_').unwrap_or(export);
    match n {
        "__sysctlbyname" => return h_sysctlbyname_raw,
        "__sysctl" => return h_sysctl,
        _ => {}
    }
    let mut b = n;
    for sfx in ["$NOCANCEL", "$INODE64", "$DARWIN_EXTSN", "$UNIX2003", "_nocancel"] {
        b = b.strip_suffix(sfx).unwrap_or(b);
    }
    let b = b.trim_start_matches('_');
    if b.starts_with("platform_") {
        return crate::io::handler(b).or_else(|| platform(&b["platform_".len()..])).unwrap_or(h_missing);
    }
    // threads, locks, semaphores, the workqueue
    if let Some(f) = crate::thread::handler(b).or_else(|| crate::kq::handler(b)).or_else(|| crate::mach::handler(b))
        .or_else(|| crate::proc::handler(b)).or_else(|| crate::io::handler(b)).or_else(|| crate::cg::handler(b)) {
        return f;
    }
    if let Some(f) = platform(b) {
        return f;
    }
    match b {
        "write" | "write_nocancel" => h_write,
        "read" => h_read,
        "pread" => h_pread,
        "pwrite" => h_pwrite,
        "close" => h_close,
        "dup2" => h_dup2,
        "dup" => h_dup,
        "proc_pidinfo" => h_proc_pidinfo,
        "proc_name" => h_proc_name,
        "proc_get_dirty" => h_proc_get_dirty,
        "proc_pid_rusage" => h_proc_pid_rusage,
        "kpersona_pidinfo" => h_persona_pidinfo,
        "kpersona_get" | "kpersona_info" | "kpersona_getpath" | "kpersona_find" | "kpersona_find_by_type"
        | "kpersona_alloc" | "kpersona_palloc" | "kpersona_dealloc" => h_persona,
        "sandbox_ms" | "sandbox_mm" | "sandbox_me" | "sandbox_msp" => h_sandbox,
        "mach_generate_activity_id" => h_activity_id,
        "mach_error_string" => h_mach_error_string,
        "mig_strncpy_zerofill" => h_mig_strncpy,
        "host_get_io_master" => h_host_io_master,
        "task_info" => h_task_info,
        "open" | "open_dprotected_np" => h_open,
        "openat" => h_openat,
        "stat" | "stat64" => h_stat,
        "lstat" | "lstat64" => h_lstat,
        "fstat" | "fstat64" => h_fstat,
        "stat64_extended" | "lstat64_extended" | "fstat64_extended" => h_stat_extended,
        "chmod_extended" | "fchmod_extended" => h_chmod_extended,
        "ffsctl" | "fsctl" => h_ffsctl,
        "fstatat" | "fstatat64" => h_fstatat,
        "lseek" => h_lseek,
        "fcntl" => h_fcntl,
        "ioctl" => h_ioctl,
        "access" => h_access,
        "pathconf" | "fpathconf" => h_pathconf,
        "faccessat" | "mkdir" | "mkdirat" | "mkfifo" | "rmdir" | "unlink" | "unlinkat" | "rename" | "renameat" | "symlink" | "link" | "readlink"
        | "readlinkat" | "chmod" | "fchmod" | "fchmodat" | "chown" | "lchown" | "fchown" | "fchownat" | "truncate"
        | "ftruncate" | "fsync" | "fdatasync" | "flock" | "utimes" | "futimes" | "chdir" | "fchdir" | "umask" | "statfs"
        | "statfs64" | "fstatfs" | "fstatfs64" | "getdirentries64" | "socket" | "connect" | "bind" | "listen" | "sendto"
        | "recvfrom" | "setsockopt" | "getsockopt" | "shutdown" | "pipe" | "socketpair" | "renamex_np" | "getxattr"
        | "fgetxattr" | "setxattr" | "fsetxattr" | "removexattr" | "fremovexattr" | "listxattr" | "flistxattr" | "fchflags" | "chflags"
        | "clonefile" | "clonefileat" | "fclonefileat" => h_pathcall,
        "guarded_open_np" | "guarded_open_dprotected_np" => h_guarded_open,
        "guarded_close_np" => h_guarded_close,
        "guarded_write_np" | "guarded_pwrite_np" => h_guarded_write,
        "change_fdguard_np" => h_zero,
        "getcwd" => h_getcwd,
        "getentropy" => h_getentropy,
        "sysctl" => h_sysctl,
        "sem_open" | "sem_close" | "sem_unlink" | "sem_post" | "sem_wait" | "sem_trywait" => h_named_sem,
        "sched_get_priority_max" | "sched_get_priority_min" => h_sched_priority,
        "mig_strncpy" => h_mig_strncpy,
        "getfsstat" | "getfsstat64" => h_getfsstat,
        "pthread_qos_max_parallelism" | "pthread_time_constraint_max_parallelism" => h_max_parallelism,
        "sysctlbyname" => h_sysctlbyname,
        "getrlimit" => h_getrlimit,
        "gettimeofday" | "commpage_gettimeofday" => h_gettimeofday,
        "mach_boottime_usec" => h_boottime_usec,
        "host_get_clock_service" => h_clock_service,
        "getpid" => h_getpid,
        "getuid" | "geteuid" => h_getuid,
        "getgid" | "getegid" => h_getgid,
        "csops" | "csops_audittoken" => h_csops,
        "issetugid" | "madvise" | "posix_madvise" | "msync"
        | "disable_threadsignal" | "setrlimit" | "kdebug_trace"
        | "kdebug_trace64" | "kdebug_trace_string" | "kdebug_is_enabled" | "kdebug_typefilter" | "libkernel_init"
        | "libkernel_platform_init" | "libkernel_init_late" | "libkernel_init_after_boot_tasks" | "libkernel_voucher_init"
        | "bsdthread_register" | "proc_set_dirty" | "proc_track_dirty" | "memorystatus_control"
        | "task_set_special_port" | "host_set_special_port" | "workq_open" | "terminate_with_payload" => h_zero,
        "error" => h_error,
        "exit" => h_exit,
        "abort_with_payload" | "abort_with_reason" => h_abort_with,
        "pthread_kill" => h_abort,
        "mmap" => h_mmap,
        "munmap" => h_munmap,
        "vm_allocate" | "mach_vm_allocate" => h_vm_allocate,
        "mach_vm_map" | "vm_map" => h_vm_map,
        "mach_vm_remap" | "vm_remap" => h_vm_remap,
        "vm_deallocate" | "mach_vm_deallocate" => h_vm_deallocate,
        "vm_copy" | "mach_vm_copy" => h_vm_copy,
        "vm_read" | "mach_vm_read" | "vm_read_overwrite" | "mach_vm_read_overwrite" => h_vm_read,
        "mach_vm_region" | "vm_region" | "vm_region_64" | "mach_vm_region_recurse" | "vm_region_recurse" | "vm_region_recurse_64" => h_vm_region,
        "mprotect" | "vm_protect" | "mach_vm_protect" => h_vm_protect,
        "vm_inherit" | "mach_vm_inherit" => h_vm_inherit,
        "mach_make_memory_entry_64" | "mach_make_memory_entry" => h_memory_entry,
        "mach_task_self" | "task_self_trap" => h_task_self,
        "mach_host_self" | "host_self_trap" => h_host_self,
        "mach_absolute_time" | "mach_approximate_time" | "mach_continuous_time" | "mach_continuous_approximate_time" => h_mach_absolute_time,
        "mach_get_times" => h_mach_get_times,
        "mach_timebase_info" => h_timebase_info,
        "task_get_special_port" => h_task_special_port,
        "host_info" | "thread_info" | "host_statistics" | "host_statistics64"
        | "host_get_special_port" => h_kern_failure,
        "mach_task_is_self" => h_task_is_self,
        "fsgetpath" | "proc_info" | "shared_region_check_np" => h_enosys,
        // libpthread (threads and locks: thread.rs)
        "pthread_equal" => h_pthread_equal,
        "pthread_cpu_number_np" => h_cpu_number,
        "pthread_getugid_np" => h_getugid,
        "pthread_install_workgroup_functions_np" | "pthread_workqueue_set_event_manager_priority"
        | "pthread_workqueue_override_start_direct" | "pthread_workqueue_override_reset" => h_zero,
        "pthread_current_stack_contains_np" => h_one,
        "pthread_get_stacksize_np" => h_stacksize,
        "pthread_get_stackaddr_np" => h_stackaddr,
        "pthread_once" => h_pthread_once,
        "pthread_key_create" => h_key_create,
        "pthread_key_delete" => h_key_delete,
        "pthread_key_init_np" => h_key_init,
        "pthread_getspecific" => h_getspecific,
        "pthread_setspecific" | "pthread_setspecific_static" => h_setspecific,
        "qos_class_self" | "qos_class_main" => h_qos_default,
        "pthread_init" | "pthread_late_init" | "pthread_atfork"
        | "pthread_setname_np" | "pthread_set_qos_class_self_np" | "pthread_set_qos_class_np" | "pthread_jit_write_protect_np"
        | "pthread_exit_if_canceled" | "pthread_testcancel" | "pthread_setcancelstate" | "pthread_setcanceltype" => h_zero,
        // pthread attributes: accepted, defaults used (os_lock / OSSpinLock / spin_lock try functions return true on success)
        s if s.starts_with("pthread_mutex") || s.starts_with("pthread_cond") || s.starts_with("pthread_attr")
            || s.starts_with("pthread_condattr") || s.starts_with("pthread_mutexattr")
            || s.starts_with("pthread_rwlockattr") => h_zero,
        s if s.starts_with("os_lock") || s.starts_with("OSSpinLock") || s.starts_with("spin_lock") || s.starts_with("os_log")
            || s.starts_with("os_signpost") => {
            if s.contains("trylock") || s.ends_with("Try") || s == "spin_lock_try" { h_one } else { h_zero }
        }
        _ => h_missing,
    }
}

/// libplatform names, without the "_platform_" prefix
fn platform(b: &str) -> Option<Handler> {
    Some(match b {
        "memmove" | "memcpy" => h_memmove,
        "memset" => h_memset,
        "bzero" => h_bzero,
        "memset_pattern4" | "memset_pattern8" | "memset_pattern16" => h_memset_pattern,
        "memcmp" | "bcmp" => h_memcmp,
        "memchr" => h_memchr,
        "strlen" => h_strlen,
        "strnlen" => h_strnlen,
        "strcmp" => h_strcmp,
        "strncmp" => h_strncmp,
        "strchr" => h_strchr,
        "strcpy" => h_strcpy,
        "strncpy" => h_strncpy,
        "strlcpy" => h_strlcpy,
        "strlcat" => h_strlcat,
        "strstr" => h_strstr,
        "ffs" | "ffsl" | "ffsll" | "fls" | "flsl" | "flsll" => h_bitscan,
        "setjmp" | "_setjmp" | "sigsetjmp" => h_setjmp,
        "longjmp" | "_longjmp" | "siglongjmp" => h_longjmp,
        "os_once" => h_os_once,
        "os_alloc_once" => h_os_alloc_once,
        "libplatform_init" | "sys_icache_invalidate" | "sys_dcache_flush" | "OSMemoryBarrier" => h_zero,
        "OSAtomicEnqueue" | "OSAtomicDequeue" => h_atomic_queue,
        s if s.starts_with("OSAtomicCompareAndSwap") => h_cas,
        s if s.starts_with("OSAtomicAdd") => h_atomic_add,
        s if s.starts_with("OSAtomicIncrement") || s.starts_with("OSAtomicDecrement") => h_atomic_incdec,
        _ => return None,
    })
}

/// data exports of the three libraries (from a Mac's /usr/lib/system copies: the exports in __DATA) and their
/// initial values; everything else of their tries is a function
pub fn data_export(name: &str, caps: u32) -> Option<Vec<u8>> {
    let u32b = |v: u32| v.to_le_bytes().to_vec();
    let u64b = |v: u64| v.to_le_bytes().to_vec();
    Some(match name {
        "_vm_page_size" | "_vm_kernel_page_size" => u64b(0x4000),
        "_vm_page_mask" | "_vm_kernel_page_mask" => u64b(0x3fff),
        "_vm_page_shift" | "_vm_kernel_page_shift" => u32b(14),
        "_mach_task_self_" => u32b(TASK_PORT as u32),
        "_bootstrap_port" => u32b(0),
        "__cpu_capabilities" => u32b(caps),
        "__current_pid" => u32b(0), // libsystem_kernel's getpid cache: 0 = not cached yet
        "_NDR_record" => vec![0, 0, 0, 0, 1, 0, 0, 0],
        "____kernelVersionNumber" => 12377f64.to_le_bytes().to_vec(),
        "____kernelVersionString" => b"@(#)VERSION:Darwin Kernel Version 27.0.0: a64sim\0".to_vec(),
        "__os_alloc_once_table" | "__mach_errors" | "_port_obj_table" => vec![0; 4096],
        "___syscall_logger" | "__cpu_has_altivec" | "__os_xbs_chrooted" | "_denap_boost_assertion_token" | "_errno"
        | "_important_boost_assertion_token" | "_internal_catch_exc_subsystem" | "_mach_error_full_diag"
        | "_non_boost_assertion_token" | "_normal_boost_assertion_token" | "_port_obj_table_size"
        | "_system_version_compat_mode" | "_update_tpidr" | "_vprintf_stderr_func" | "___is_threaded"
        | "_os_script_config_storage" => vec![0; 64],
        s if s.starts_with("__os_lock_type_") => vec![0; 64],
        _ => return None,
    })
}
