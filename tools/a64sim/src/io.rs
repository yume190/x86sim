//! I/O multiplexing, signal state and message sockets. Darwin structures can pass through to a Darwin host,
//! but every embedded pointer and descriptor belongs to the guest process and must be translated first.

use crate::sys::{fail, hfd, host_ret, p, ret, x};
use crate::thread::{self, Wait};
use crate::vm::Host;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::sync::Arc;
use wasmtime::{Caller, Result};

#[derive(Default)]
pub struct Io {
    actions: HashMap<i32, [u64; 2]>,
    masks: HashMap<usize, u32>,
    suspended_masks: HashMap<usize, u32>,
    altstacks: HashMap<usize, [u64; 3]>,
    disk_policies: HashMap<(i32, usize), i32>,
    pub(crate) error_strings: HashMap<&'static str, u64>,
    shared: Vec<SharedMapping>,
    /// Absolute timeout survives svc retries; scheduler polling deadlines are only short wakeups.
    waits: HashMap<usize, Option<Instant>>,
}

struct SharedMapping {
    addr: u64,
    size: u64,
    fd: Arc<OwnedFd>,
    offset: u64,
}

impl Io {
    /// Invalidate only the overwritten part; surviving subranges still refer to the same shared object.
    pub(crate) fn forget_mapping(&mut self, addr: u64, size: u64) {
        let end = addr.saturating_add(size);
        let mut i = 0;
        while i < self.shared.len() {
            let map = &mut self.shared[i];
            let map_end = map.addr + map.size;
            if addr >= map_end || end <= map.addr { i += 1; continue; }
            if addr > map.addr {
                let right = (end < map_end).then(|| SharedMapping {
                    addr: end, size: map_end - end, fd: map.fd.clone(), offset: map.offset + end - map.addr,
                });
                map.size = addr - map.addr;
                if let Some(right) = right { self.shared.push(right); }
                i += 1;
            } else if end < map_end {
                map.offset += end - map.addr;
                map.addr = end;
                map.size = map_end - end;
                i += 1;
            } else { self.shared.swap_remove(i); }
        }
    }

    /// Adopts a duplicate descriptor, independent of guest close() and of the Mach entry's send rights.
    pub(crate) fn remember_mapping(&mut self, addr: u64, size: u64, fd: i32, offset: u64) {
        self.forget_mapping(addr, size);
        self.shared.push(SharedMapping { addr, size, fd: Arc::new(unsafe { OwnedFd::from_raw_fd(fd) }), offset });
    }

    pub(crate) fn shared_backing(&self, addr: u64, size: u64) -> Option<(i32, u64)> {
        self.shared.iter().find(|map| addr >= map.addr && addr.checked_add(size).is_some_and(|end| end <= map.addr + map.size))
            .map(|map| (unsafe { libc::dup(map.fd.as_raw_fd()) }, map.offset + addr - map.addr))
    }
}

fn name<'a>(c: &'a Caller<'_, Host>, i: u32) -> &'a str {
    c.data().sys.thunks[i as usize].name.trim_start_matches('_')
        .split('$').next().unwrap().trim_end_matches("_nocancel")
}

fn h_sigaction(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let (sig, new, old) = (x(c, 0) as i32, x(c, 1), x(c, 2));
    if !(1..32).contains(&sig) || (new != 0 && (sig == libc::SIGKILL || sig == libc::SIGSTOP)) {
        fail(c, libc::EINVAL);
        return Ok(());
    }
    let m = c.data().mem;
    // __sigaction is the kernel boundary form, with an extra trampoline after the handler.
    let off = if c.data().sys.thunks[i as usize].name == "___sigaction" { 16 } else { 8 };
    let new = (new != 0).then(|| [m.r64(new), m.r64(new + off)]);
    let previous = c.data().sys.io.actions.get(&sig).copied().unwrap_or([0; 2]);
    if old != 0 { m.w64(old, previous[0]); m.w64(old + 8, previous[1]); }
    if let Some(mut action) = new {
        action[1] &= !((1u64 << (libc::SIGKILL - 1)) | (1u64 << (libc::SIGSTOP - 1)));
        c.data_mut().sys.io.actions.insert(sig, action);
    }
    ret(c, 0);
    Ok(())
}

fn h_sigmask(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let (how, set, old) = (x(c, 0) as i32, x(c, 1), x(c, 2));
    let cur = c.data().sys.th.cur;
    let previous = c.data().sys.io.masks.get(&cur).copied().unwrap_or(0);
    let mask = (set != 0).then(|| c.data().mem.r32(set));
    if mask.is_some() && ![libc::SIG_BLOCK, libc::SIG_UNBLOCK, libc::SIG_SETMASK].contains(&how) {
        if name(c, i) == "pthread_sigmask" { ret(c, libc::EINVAL as u64); } else { fail(c, libc::EINVAL); }
        return Ok(());
    }
    if old != 0 { c.data().mem.w32(old, previous); }
    if let Some(mask) = mask {
        let mask = match how { libc::SIG_BLOCK => previous | mask, libc::SIG_UNBLOCK => previous & !mask, _ => mask };
        c.data_mut().sys.io.masks.insert(cur, mask & !((1 << (libc::SIGKILL - 1)) | (1 << (libc::SIGSTOP - 1))));
    }
    ret(c, 0);
    Ok(())
}

fn h_sigsuspend(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let cur = c.data().sys.th.cur;
    let (woken, _) = thread::take_wake(c);
    if let Some(previous) = c.data().sys.io.suspended_masks.get(&cur).copied() {
        if woken {
            c.data_mut().sys.io.suspended_masks.remove(&cur);
            c.data_mut().sys.io.masks.insert(cur, previous);
            fail(c, libc::EINTR);
            return Ok(());
        }
    } else {
        let set = x(c, 0);
        if set == 0 { fail(c, libc::EFAULT); return Ok(()); }
        let mask = c.data().mem.r32(set) & !((1 << (libc::SIGKILL - 1)) | (1 << (libc::SIGSTOP - 1)));
        let previous = c.data().sys.io.masks.get(&cur).copied().unwrap_or(0);
        c.data_mut().sys.io.suspended_masks.insert(cur, previous);
        c.data_mut().sys.io.masks.insert(cur, mask);
    }
    // Signal delivery is not implemented yet. Stay asleep until one is delivered rather than returning success
    // and spinning dispatch_main's _dispatch_sigsuspend loop. Process termination still interrupts schedule().
    thread::block(c, Wait::Signal, None);
    Ok(())
}

fn h_sigaltstack(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (new, old) = (x(c, 0), x(c, 1));
    let cur = c.data().sys.th.cur;
    let m = c.data().mem;
    let value = (new != 0).then(|| [m.r64(new), m.r64(new + 8), m.r32(new + 16) as u64]);
    if let Some(v) = value {
        if v[2] != 0 && v[2] != libc::SS_DISABLE as u64 { fail(c, libc::EINVAL); return Ok(()); }
        if v[2] == 0 && v[1] < libc::MINSIGSTKSZ as u64 { fail(c, libc::ENOMEM); return Ok(()); }
    }
    let prev = c.data().sys.io.altstacks.get(&cur).copied().unwrap_or([0, 0, libc::SS_DISABLE as u64]);
    if old != 0 { m.w64(old, prev[0]); m.w64(old + 8, prev[1]); m.w32(old + 16, prev[2] as u32); }
    if let Some(v) = value { c.data_mut().sys.io.altstacks.insert(cur, v); }
    ret(c, 0);
    Ok(())
}

fn h_sigpending(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    if x(c, 0) == 0 { fail(c, libc::EFAULT); } else { c.data().mem.w32(x(c, 0), 0); ret(c, 0); }
    Ok(())
}

/// Polling never parks the host thread: a short scheduler sleep lets other guest threads make descriptors ready.
fn retry(c: &mut Caller<'_, Host>, timeout: Option<Duration>, describe: impl FnOnce(&Host) -> String) -> bool {
    let cur = c.data().sys.th.cur;
    thread::take_wake(c);
    let now = Instant::now();
    let deadline = *c.data_mut().sys.io.waits.entry(cur).or_insert_with(|| timeout.and_then(|t| now.checked_add(t)));
    if deadline.is_some_and(|d| d <= now) {
        c.data_mut().sys.io.waits.remove(&cur);
        false
    } else {
        thread::block_described(c, Wait::Sleep,
            Some(deadline.map_or(now + Duration::from_millis(2), |d| d.min(now + Duration::from_millis(2)))),
            |h| Some(describe(h)));
        true
    }
}

fn finish_wait(c: &mut Caller<'_, Host>) {
    let cur = c.data().sys.th.cur;
    c.data_mut().sys.io.waits.remove(&cur);
    thread::take_wake(c);
}

fn h_poll(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (at, n, ms) = (x(c, 0), x(c, 1), x(c, 2) as i32);
    if n > 10240 { fail(c, libc::EINVAL); return Ok(()); }
    if n != 0 && at == 0 { fail(c, libc::EFAULT); return Ok(()); }
    let m = c.data().mem;
    let mut invalid = 0;
    let mut fds: Vec<libc::pollfd> = (0..n).map(|j| {
        let g = m.r32(at + j * 8) as i32;
        let fd = c.data().sys.fds.host(g);
        let bad = g >= 0 && fd < 0;
        if bad { invalid += 1; }
        libc::pollfd { fd, events: m.r32(at + j * 8 + 4) as i16, revents: if bad { libc::POLLNVAL } else { 0 } }
    }).collect();
    let r = unsafe { libc::poll(fds.as_mut_ptr(), n as libc::nfds_t, 0) };
    if r == 0 && invalid == 0 && ms != 0 && retry(c, (ms >= 0).then(|| Duration::from_millis(ms as u64)), |h| {
        use std::fmt::Write as _;
        let mut text = format!("poll timeout_ms={ms} fds=[");
        for j in 0..n {
            let fd = m.r32(at + j * 8) as i32;
            if fd >= 0 { let _ = write!(text, "{} events={:#x}; ", h.sys.fds.describe(fd), m.r32(at + j * 8 + 4) & 0xffff); }
        }
        text.push(']');
        text
    }) { return Ok(()); }
    finish_wait(c);
    if r >= 0 {
        for (j, fd) in fds.iter().enumerate() {
            let bad = m.r32(at + j as u64 * 8) as i32 >= 0 && fd.fd < 0;
            unsafe { (m.ptr(at + j as u64 * 8 + 6) as *mut i16).write_unaligned(if bad { libc::POLLNVAL } else { fd.revents }); }
        }
        ret(c, (r + invalid) as u64);
    } else { host_ret(c, -1); }
    Ok(())
}

fn h_select(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let (n, ts) = (x(c, 0) as i32, x(c, 4));
    if n < 0 || n > 1024 { fail(c, libc::EINVAL); return Ok(()); }
    let m = c.data().mem;
    let pselect = name(c, i) == "pselect";
    let timeout = if ts == 0 { None } else {
        let (sec, frac) = (m.r64(ts) as i64, if pselect { m.r64(ts + 8) as i64 } else { m.r32(ts + 8) as i32 as i64 });
        let scale = if pselect { 1_000_000_000 } else { 1_000_000 };
        if sec < 0 || frac < 0 || frac >= scale { fail(c, libc::EINVAL); return Ok(()); }
        Some(Duration::from_secs(sec as u64).saturating_add(Duration::from_nanos(frac as u64 * (1_000_000_000 / scale as u64))))
    };
    let sets = [x(c, 1), x(c, 2), x(c, 3)];
    // Host descriptor numbers are a64sim's (compiled-module mmaps keep thousands open), not the guest's: the host
    // sets are sized to the highest host fd and passed to Darwin's unlimited select, never bounded by FD_SETSIZE.
    unsafe extern "C" {
        #[link_name = "select$DARWIN_EXTSN"]
        fn select_unlimited(n: i32, r: *mut u32, w: *mut u32, e: *mut u32, tv: *mut libc::timeval) -> i32;
    }
    let mut wanted = Vec::new();
    let mut max = -1;
    for g in 0..n {
        for (j, at) in sets.iter().enumerate() {
            if *at != 0 && m.r32(*at + (g / 32 * 4) as u64) & (1 << (g % 32)) != 0 {
                let fd = c.data().sys.fds.host(g);
                if fd < 0 { finish_wait(c); fail(c, libc::EBADF); return Ok(()); }
                wanted.push((j, fd));
                max = max.max(fd);
            }
        }
    }
    let words = ((max + 32) / 32).max(1) as usize;
    let mut hostsets = [vec![0u32; words], vec![0u32; words], vec![0u32; words]];
    for &(j, fd) in &wanted { hostsets[j][fd as usize / 32] |= 1 << (fd % 32); }
    let isset = |set: &[u32], fd: i32| fd >= 0 && (fd as usize) < set.len() * 32 && set[fd as usize / 32] & (1 << (fd % 32)) != 0;
    let mut tv = libc::timeval { tv_sec: 0, tv_usec: 0 };
    let [r0, r1, r2] = &mut hostsets;
    let r = unsafe { select_unlimited(max + 1, r0.as_mut_ptr(), r1.as_mut_ptr(), r2.as_mut_ptr(), &mut tv) };
    if r == 0 && timeout != Some(Duration::ZERO) && retry(c, timeout, |h| {
        use std::fmt::Write as _;
        let mut text = format!("{} timeout={timeout:?} fds=[", if pselect { "pselect" } else { "select" });
        for fd in 0..n {
            for (j, at) in sets.iter().enumerate() {
                if *at != 0 && m.r32(*at + (fd / 32 * 4) as u64) & (1 << (fd % 32)) != 0 {
                    let _ = write!(text, "{} {}; ", ["read", "write", "except"][j], h.sys.fds.describe(fd));
                }
            }
        }
        text.push(']');
        text
    }) { return Ok(()); }
    finish_wait(c);
    if r < 0 { host_ret(c, -1); return Ok(()); }
    // Only requested guest bits are written back; host descriptor numbers never escape into fd_sets.
    let mut count = 0;
    for (j, at) in sets.iter().enumerate() {
        if *at == 0 { continue; }
        for word in 0..(n + 31) / 32 {
            let input = m.r32(*at + (word * 4) as u64);
            let mut output = 0;
            for bit in 0..32 {
                let g = word * 32 + bit;
                if g < n && input & (1 << bit) != 0 && isset(&hostsets[j], c.data().sys.fds.host(g)) {
                    output |= 1 << bit;
                    count += 1;
                }
            }
            m.w32(*at + (word * 4) as u64, output);
        }
    }
    ret(c, count);
    Ok(())
}

fn iovecs(c: &Caller<'_, Host>, at: u64, n: i32) -> std::result::Result<Vec<libc::iovec>, i32> {
    if n < 0 || n > 1024 { return Err(libc::EINVAL); }
    if n != 0 && at == 0 { return Err(libc::EFAULT); }
    let m = c.data().mem;
    Ok((0..n as u64).map(|j| libc::iovec { iov_base: p(c, m.r64(at + j * 16)).cast(), iov_len: m.r64(at + j * 16 + 8) as usize }).collect())
}

fn h_iov(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let iov = match iovecs(c, x(c, 1), x(c, 2) as i32) { Ok(v) => v, Err(e) => { fail(c, e); return Ok(()); } };
    crate::sys::note_fd_wait(c, name(c, i));
    let r = unsafe { match name(c, i) {
        "readv" => libc::readv(hfd(c, 0), iov.as_ptr(), iov.len() as i32),
        "writev" => libc::writev(hfd(c, 0), iov.as_ptr(), iov.len() as i32),
        "preadv" => libc::preadv(hfd(c, 0), iov.as_ptr(), iov.len() as i32, x(c, 3) as libc::off_t),
        _ => libc::pwritev(hfd(c, 0), iov.as_ptr(), iov.len() as i32, x(c, 3) as libc::off_t),
    } };
    if c.data().sys.echo && name(c, i) == "writev" && (1..=2).contains(&x(c, 0)) {
        let text: Vec<u8> = iov.iter().flat_map(|v| unsafe { std::slice::from_raw_parts(v.iov_base as *const u8, v.iov_len) }.iter().copied()).take(4096).collect();
        eprintln!("a64sim:    writev fd {} (pid {}): {:?}", x(c, 0), c.data().sys.task, String::from_utf8_lossy(&text));
    }
    host_ret(c, r as i64);
    crate::sys::finish_fd_wait(c);
    Ok(())
}

/// Darwin CMSG_ALIGN is four bytes, including on arm64. Payload descriptors may therefore be unaligned.
fn rights(control: &mut [u8], mut translate: impl FnMut(i32) -> std::result::Result<i32, i32>) -> std::result::Result<(), i32> {
    let mut off = 0;
    while off + 12 <= control.len() {
        let len = u32::from_ne_bytes(control[off..off + 4].try_into().unwrap()) as usize;
        if len < 12 || len > control.len() - off { return Err(libc::EINVAL); }
        let level = i32::from_ne_bytes(control[off + 4..off + 8].try_into().unwrap());
        let ty = i32::from_ne_bytes(control[off + 8..off + 12].try_into().unwrap());
        if level == libc::SOL_SOCKET && ty == libc::SCM_RIGHTS {
            if (len - 12) % 4 != 0 { return Err(libc::EINVAL); }
            for at in (off + 12..off + len).step_by(4) {
                let fd = i32::from_ne_bytes(control[at..at + 4].try_into().unwrap());
                control[at..at + 4].copy_from_slice(&translate(fd)?.to_ne_bytes());
            }
        }
        off += (len + 3) & !3;
    }
    Ok(())
}

fn h_msg(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let at = x(c, 1);
    if at == 0 { fail(c, libc::EFAULT); return Ok(()); }
    let m = c.data().mem;
    let mut iov = match iovecs(c, m.r64(at + 16), m.r32(at + 24) as i32) { Ok(v) => v, Err(e) => { fail(c, e); return Ok(()); } };
    let recv = name(c, i) == "recvmsg";
    let control_at = m.r64(at + 32);
    let control_len = m.r32(at + 40) as usize;
    if control_len != 0 && control_at == 0 { fail(c, libc::EFAULT); return Ok(()); }
    let mut control = if control_len == 0 { Vec::new() } else if recv { vec![0; control_len] } else { m.bytes(control_at, control_len).to_vec() };
    if !recv {
        if let Err(e) = rights(&mut control, |g| {
            let h = c.data().sys.fds.host(g);
            if h < 0 { Err(libc::EBADF) } else { Ok(h) }
        }) { fail(c, e); return Ok(()); }
    }
    let mut msg = libc::msghdr {
        msg_name: p(c, m.r64(at)).cast(), msg_namelen: m.r32(at + 8),
        msg_iov: iov.as_mut_ptr(), msg_iovlen: iov.len() as i32,
        msg_control: if control.is_empty() { std::ptr::null_mut() } else { control.as_mut_ptr().cast() },
        msg_controllen: control.len() as libc::socklen_t, msg_flags: 0,
    };
    let flags = x(c, 2) as i32;
    crate::sys::note_fd_wait(c, if recv { "recvmsg" } else { "sendmsg" });
    let r = unsafe { if recv { libc::recvmsg(hfd(c, 0), &mut msg, flags | libc::MSG_DONTWAIT) }
                    else { libc::sendmsg(hfd(c, 0), &msg, flags | libc::MSG_DONTWAIT) } };
    if r < 0 {
        let e = std::io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO);
        crate::sys::finish_fd_wait(c);
        let fdflags = unsafe { libc::fcntl(hfd(c, 0), libc::F_GETFL) };
        if e == libc::EAGAIN && flags & libc::MSG_DONTWAIT == 0 && fdflags >= 0 && fdflags & libc::O_NONBLOCK == 0 {
            thread::take_wake(c);
            let fd = x(c, 0) as i32;
            thread::block_described(c, Wait::Sleep, Some(Instant::now() + Duration::from_millis(2)),
                |h| Some(format!("{} {}", if recv { "recvmsg" } else { "sendmsg" }, h.sys.fds.describe(fd))));
        } else { fail(c, e); }
        return Ok(());
    }
    crate::sys::finish_fd_wait(c);
    if recv {
        let len = (msg.msg_controllen as usize).min(control.len());
        // The kernel validates and constructs received cmsgs. Install every received right exactly once.
        if let Err(e) = rights(&mut control[..len], |fd| Ok(c.data_mut().sys.fds.add(fd, 0))) { fail(c, e); return Ok(()); }
        if len != 0 { m.write(control_at, &control[..len]); }
        m.w32(at + 8, msg.msg_namelen);
        m.w32(at + 40, msg.msg_controllen);
        m.w32(at + 44, msg.msg_flags as u32);
    }
    thread::take_wake(c);
    ret(c, r as u64);
    Ok(())
}

fn h_socketname(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let r = unsafe { if name(c, i) == "getpeername" { libc::getpeername(hfd(c, 0), p(c, x(c, 1)).cast(), p(c, x(c, 2)).cast()) }
                    else { libc::getsockname(hfd(c, 0), p(c, x(c, 1)).cast(), p(c, x(c, 2)).cast()) } };
    host_ret(c, r as i64);
    Ok(())
}

fn h_accept(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let flags = if name(c, i) == "accept4" { x(c, 3) as i32 } else { 0 };
    // Darwin's SOCK_NONBLOCK/SOCK_CLOEXEC flag values (accept4 is absent on older hosts).
    if flags & !(0x2000_0000 | 0x1000_0000) != 0 { fail(c, libc::EINVAL); return Ok(()); }
    let fd = hfd(c, 0);
    let mut poll = libc::pollfd { fd, events: libc::POLLIN, revents: 0 };
    let ready = unsafe { libc::poll(&mut poll, 1, 0) };
    if fd >= 0 && ready == 0 {
        if unsafe { libc::fcntl(fd, libc::F_GETFL) } & libc::O_NONBLOCK != 0 { fail(c, libc::EAGAIN); }
        else {
            thread::take_wake(c);
            let guest_fd = x(c, 0) as i32;
            thread::block_described(c, Wait::Sleep, Some(Instant::now() + Duration::from_millis(2)),
                |h| Some(format!("accept {}", h.sys.fds.describe(guest_fd))));
        }
        return Ok(());
    }
    crate::sys::note_fd_wait(c, "accept");
    let r = unsafe { libc::accept(fd, p(c, x(c, 1)).cast(), p(c, x(c, 2)).cast()) };
    if r < 0 { host_ret(c, -1); } else {
        unsafe {
            if flags & 0x2000_0000 != 0 { libc::fcntl(r, libc::F_SETFL, libc::O_NONBLOCK); }
            if flags & 0x1000_0000 != 0 { libc::fcntl(r, libc::F_SETFD, libc::FD_CLOEXEC); }
        }
        let g = c.data_mut().sys.fds.add(r, 0);
        ret(c, g as u64);
    }
    crate::sys::finish_fd_wait(c);
    Ok(())
}

fn h_getattrlist(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let r = unsafe { match name(c, i) {
        "fgetattrlist" => libc::fgetattrlist(hfd(c, 0), p(c, x(c, 1)).cast(), p(c, x(c, 2)).cast(), x(c, 3) as usize, x(c, 4) as u32),
        "getattrlistbulk" => libc::getattrlistbulk(hfd(c, 0), p(c, x(c, 1)).cast(), p(c, x(c, 2)).cast(), x(c, 3) as usize, x(c, 4)),
        _ => {
            let path = std::ffi::CString::new(c.data().mem.cstr(x(c, 0))).unwrap();
            libc::getattrlist(path.as_ptr(), p(c, x(c, 1)).cast(), p(c, x(c, 2)).cast(), x(c, 3) as usize, x(c, 4) as u32)
        }
    } };
    host_ret(c, r as i64);
    Ok(())
}
/// XNU thread_selfusage returns Mach CPU ticks; the guest Mach timebase is nanoseconds (1/1).
fn h_thread_selfusage(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    ret(c, c.data().sys.th.current_cpu_ns());
    Ok(())
}

/// THSC_TIME_CPI permits unavailable hardware counters and kernel time to be zero. The virtual CPU
/// accounts its execution as user time; hardware-only and per-performance-level requests are unsupported.
fn h_thread_selfcounts(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let size = match x(c, 0) as u32 {
        3 => 32, // struct thsc_time_cpi
        5 => 40, // struct thsc_time_energy_cpi
        _ => { fail(c, libc::ENOTSUP); return Ok(()); }
    };
    let n = (x(c, 2) as usize).min(size);
    let dst = x(c, 1);
    if n != 0 && dst == 0 { fail(c, libc::EFAULT); return Ok(()); }
    let mut counts = [0u8; 40];
    counts[16..24].copy_from_slice(&c.data().sys.th.current_cpu_ns().to_le_bytes());
    if n != 0 { c.data().mem.bytes(dst, n).copy_from_slice(&counts[..n]); }
    ret(c, 0);
    Ok(())
}

fn h_setattrlist(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let r = unsafe {
        if name(c, i) == "fsetattrlist" {
            libc::fsetattrlist(hfd(c, 0), p(c, x(c, 1)).cast(), p(c, x(c, 2)).cast(), x(c, 3) as usize, x(c, 4) as u32)
        } else {
            let path = std::ffi::CString::new(c.data().mem.cstr(x(c, 0))).unwrap();
            libc::setattrlist(path.as_ptr(), p(c, x(c, 1)).cast(), p(c, x(c, 2)).cast(), x(c, 3) as usize, x(c, 4) as u32)
        }
    };
    host_ret(c, r as i64);
    Ok(())
}
fn h_shm(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let path = std::ffi::CString::new(c.data().mem.cstr(x(c, 0))).unwrap();
    if name(c, i) == "shm_unlink" {
        let r = unsafe { libc::shm_unlink(path.as_ptr()) };
        host_ret(c, r as i64);
    } else {
        let fd = unsafe { libc::shm_open(path.as_ptr(), x(c, 1) as i32, c.data().stack_arg(0) as libc::c_uint) };
        if fd < 0 { host_ret(c, -1); }
        else { let guest = c.data_mut().sys.fds.add(fd, 0); ret(c, guest as u64); }
    }
    Ok(())
}


/// XNU kern_resource.c's disk policy state, isolated from the runner and its other guest processes.
fn h_iopolicy(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let (ty, scope, policy) = (x(c, 0) as i32, x(c, 1) as i32, x(c, 2) as i32);
    if ty != 0 { fail(c, libc::ENOTSUP); return Ok(()); }
    if !(0..=2).contains(&scope) { fail(c, libc::EINVAL); return Ok(()); }
    let key = (scope, if scope == 1 { c.data().sys.th.cur } else { 0 });
    let default = if scope == 2 { 4 } else { 1 };
    if name(c, i) == "getiopolicy_np" {
        ret(c, c.data().sys.io.disk_policies.get(&key).copied().unwrap_or(default) as u64);
    } else if !(0..=5).contains(&policy) || (scope == 2 && ![0, 3, 4].contains(&policy)) {
        fail(c, libc::EINVAL);
    } else {
        c.data_mut().sys.io.disk_policies.insert(key, if policy == 0 { default } else { policy });
        ret(c, 0);
    }
    Ok(())
}

fn h_voucher(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    // There is no current voucher. set returns false without changing the caller's message header.
    if name(c, i) == "voucher_mach_msg_clear" {
        let at = x(c, 0);
        let m = c.data().mem;
        if at != 0 && matches!((m.r32(at) >> 16) & 0xff, 17 | 19) {
            m.w32(at + 16, 0);
            m.w32(at, m.r32(at) & !0x00ff_0000);
        }
    }
    ret(c, if name(c, i) == "voucher_mach_msg_adopt" { u64::MAX } else { 0 });
    Ok(())
}

fn h_fdset_check(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    unsafe extern "C" { fn __darwin_check_fd_set_overflow(fd: i32, set: *const libc::c_void, unlimited: i32) -> i32; }
    let r = unsafe { __darwin_check_fd_set_overflow(x(c, 0) as i32, p(c, x(c, 1)).cast(), x(c, 2) as i32) };
    ret(c, r as u64);
    Ok(())
}

pub fn handler(b: &str) -> Option<crate::sys::Handler> {
    Some(match b {
        "sigaction" | "platform_sigaction" => h_sigaction,
        "sigprocmask" | "pthread_sigmask" => h_sigmask,
        "sigsuspend" => h_sigsuspend,
        "sigaltstack" => h_sigaltstack,
        "sigpending" => h_sigpending,
        "shm_open" | "shm_unlink" => h_shm,
        "setiopolicy_np" | "getiopolicy_np" => h_iopolicy,
        "thread_selfusage" => h_thread_selfusage,
        "thread_selfcounts" => h_thread_selfcounts,
        "darwin_check_fd_set_overflow" => h_fdset_check,
        "poll" => h_poll,
        "select" | "pselect" => h_select,
        "readv" | "writev" | "preadv" | "pwritev" => h_iov,
        "sendmsg" | "recvmsg" => h_msg,
        "getpeername" | "getsockname" => h_socketname,
        "accept" | "accept4" => h_accept,
        "getattrlist" | "fgetattrlist" | "getattrlistbulk" => h_getattrlist,
        "setattrlist" | "fsetattrlist" => h_setattrlist,
        "voucher_mach_msg_set" | "voucher_mach_msg_clear" | "voucher_mach_msg_adopt" | "voucher_mach_msg_revert" => h_voucher,
        _ => return None,
    })
}
