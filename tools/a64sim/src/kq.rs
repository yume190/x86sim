//! kqueues and kevents (XNU's bsd/kern/kern_event.c, for the filters the runtime uses so far), including the
//! workqueue's own kqueue: what libdispatch registers with KEVENT_FLAG_WORKQ is delivered by starting a kevent worker
//! thread (libpthread's _pthread_wqthread with WQ_FLAG_THREAD_KEVENT) that calls libdispatch's kevent function with
//! the events; when it returns, the changes it leaves in its event list are applied (WQOPS_THREAD_KEVENT_RETURN).
//!
//! Filters: EVFILT_USER, EVFILT_TIMER, EVFILT_READ / EVFILT_WRITE on host fds (polled), EVFILT_MACHPORT (a port or
//! port set with a message; with MACH_RCV_MSG the message is received into the event's buffer, mach.rs), and
//! EVFILT_PROC exit notifications. Other filters are registered but do not yet fire.

use crate::sys::{fail, ret, x};
use crate::thread::{self, Status, Wait};
use crate::vm::Host;
use std::time::{Duration, Instant};
use wasmtime::{Caller, Result};

static TRACE_WORKLOOP: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var_os("A64SIM_WORKLOOP_TRACE").is_some());

fn trace_workloop(h: &Host, action: &str, kq: i64, worker: usize, ev: &Kev) {
    if *TRACE_WORKLOOP && (h.trace || h.sys.echo) {
        let state = if ev.filter == EVFILT_WORKLOOP && ev.ext[1] != 0 { h.mem.r64(ev.ext[1]) } else { 0 };
        eprintln!("a64sim: wlh {action} task={} kq={kq:#x} worker={worker} current={} filter={} ident={:#x} flags={:#x} fflags={:#x} state={state:#x} mask={:#x} expected={:#x} binding={:x?}",
            h.sys.task, h.sys.th.cur, ev.filter, ev.ident, ev.flags, ev.fflags, ev.ext[2], ev.ext[3], h.sys.kq.workloops.iter().find(|w| w.id == kq));
    }
}

const EVFILT_READ: i16 = -1;
const EVFILT_WRITE: i16 = -2;
const EVFILT_PROC: i16 = -5;
const EVFILT_TIMER: i16 = -7;
const EVFILT_MACHPORT: i16 = -8;
const EVFILT_USER: i16 = -10;
const EVFILT_WORKLOOP: i16 = -17;
const NOTE_WL_THREAD_REQUEST: u32 = 0x1;
const NOTE_WL_SYNC_WAIT: u32 = 0x4;
const NOTE_WL_SYNC_WAKE: u32 = 0x8;
const NOTE_WL_DISCOVER_OWNER: u32 = 0x80;
const NOTE_WL_END_OWNERSHIP: u32 = 0x20;
const NOTE_WL_IGNORE_ESTALE: u32 = 0x100;

const EV_ADD: u16 = 0x1;
const EV_DELETE: u16 = 0x2;
const EV_ENABLE: u16 = 0x4;
const EV_DISABLE: u16 = 0x8;
const EV_ONESHOT: u16 = 0x10;
const EV_CLEAR: u16 = 0x20;
const EV_RECEIPT: u16 = 0x40;
const EV_DISPATCH: u16 = 0x80;
const EV_UDATA_SPECIFIC: u16 = 0x100;
const EV_EOF: u16 = 0x8000;
const EV_ERROR: u16 = 0x4000;

const NOTE_TRIGGER: u32 = 0x0100_0000;
const NOTE_FFCTRLMASK: u32 = 0xc000_0000;
const NOTE_FFLAGSMASK: u32 = 0x00ff_ffff;
const NOTE_SECONDS: u32 = 0x1;
const NOTE_USECONDS: u32 = 0x2;
const NOTE_NSECONDS: u32 = 0x4;
const NOTE_ABSOLUTE: u32 = 0x8;
const NOTE_MACH_CONTINUOUS_TIME: u32 = 0x80;
const NOTE_MACHTIME: u32 = 0x100;
const NOTE_EXIT: u32 = 0x8000_0000;
const NOTE_EXEC: u32 = 0x2000_0000;
const NOTE_EXITSTATUS: u32 = 0x0400_0000;
const NOTE_EXIT_DETAIL: u32 = 0x0200_0000;

const KEVENT_FLAG_IMMEDIATE: u32 = 0x1;
const KEVENT_FLAG_ERROR_EVENTS: u32 = 0x2;
const KEVENT_FLAG_WORKQ: u32 = 0x20;
const KEVENT_FLAG_WORKLOOP: u32 = 0x400;

const PRIO_EVENT_MANAGER: u64 = 0x0200_0000;
const PRIO_NEEDS_UNBIND: u64 = 0x0100_0000;

/// the workqueue's kqueue
pub const WORKQ_KQ: i64 = -1;
/// events a kevent worker is started with (its buffer after the 768 TSD slots holds 85)
const WORKER_EVENTS: usize = 16;
/// a kevent worker's buffer for the messages its EVFILT_MACHPORT events receive (XNU: the worker's stack)
const WORKER_MSG_BUF: u64 = 0x1_0000;

/// one event, in the widest layout (kevent_qos_s)
#[derive(Clone, Copy, Default, Debug)]
struct Kev {
    ident: u64,
    filter: i16,
    flags: u16,
    qos: i32,
    udata: u64,
    fflags: u32,
    data: i64,
    ext: [u64; 4],
}

#[derive(Clone, Copy, PartialEq)]
enum Layout {
    Kevent,   // struct kevent: 32 bytes
    Kevent64, // struct kevent64_s: 48
    Qos,      // struct kevent_qos_s: 72
}
impl Layout {
    fn size(self) -> u64 {
        match self {
            Layout::Kevent => 32,
            Layout::Kevent64 => 48,
            Layout::Qos => 72,
        }
    }
    fn read(self, m: crate::mem::Mem, a: u64) -> Kev {
        let mut k = Kev { ident: m.r64(a), filter: m.r32(a + 8) as u16 as i16, flags: (m.r32(a + 8) >> 16) as u16, ..Kev::default() };
        match self {
            Layout::Kevent => {
                k.fflags = m.r32(a + 12);
                k.data = m.r64(a + 16) as i64;
                k.udata = m.r64(a + 24);
            }
            Layout::Kevent64 => {
                k.fflags = m.r32(a + 12);
                k.data = m.r64(a + 16) as i64;
                k.udata = m.r64(a + 24);
                k.ext[0] = m.r64(a + 32);
                k.ext[1] = m.r64(a + 40);
            }
            Layout::Qos => {
                k.qos = m.r32(a + 12) as i32;
                k.udata = m.r64(a + 16);
                k.fflags = m.r32(a + 24);
                k.data = m.r64(a + 32) as i64;
                for i in 0..4 {
                    k.ext[i] = m.r64(a + 40 + 8 * i as u64);
                }
            }
        }
        k
    }
    fn write(self, m: crate::mem::Mem, a: u64, k: &Kev) {
        m.w64(a, k.ident);
        m.w32(a + 8, k.filter as u16 as u32 | (k.flags as u32) << 16);
        match self {
            Layout::Kevent => {
                m.w32(a + 12, k.fflags);
                m.w64(a + 16, k.data as u64);
                m.w64(a + 24, k.udata);
            }
            Layout::Kevent64 => {
                m.w32(a + 12, k.fflags);
                m.w64(a + 16, k.data as u64);
                m.w64(a + 24, k.udata);
                m.w64(a + 32, k.ext[0]);
                m.w64(a + 40, k.ext[1]);
            }
            Layout::Qos => {
                m.w32(a + 12, k.qos as u32);
                m.w64(a + 16, k.udata);
                m.w32(a + 24, k.fflags);
                m.w32(a + 28, 0);
                m.w64(a + 32, k.data as u64);
                for i in 0..4 {
                    m.w64(a + 40 + 8 * i as u64, k.ext[i]);
                }
            }
        }
    }
}

struct Knote {
    kq: i64,
    ev: Kev,
    enabled: bool,
    active: bool,
    /// delivered to a kevent worker that has not returned yet
    inflight: bool,
    deadline: Option<Instant>,
    interval: Option<Duration>,
    /// The requested process events, kept separately from the returned fflags (XNU kn_sfflags).
    proc_fflags: u32,
    proc_execs: u64,
    /// XNU KN_DEFERDELETE: an EV_DISPATCH2 (EV_DISPATCH | EV_UDATA_SPECIFIC) knote whose drop waits for the owner: a
    /// delivered EV_ONESHOT one stays (disabled) until its EV_DELETE; one deleted while enabled goes after its delivery
    deferdelete: bool,
}

#[derive(Debug)]
struct Workloop {
    id: i64,
    /// Mach thread name from the user lock word, without its two lock bits; zero means unowned.
    owner: u32,
    servicer: Option<usize>,
}

#[derive(Default)]
pub struct Kqueues {
    notes: Vec<Knote>,
    /// fds of kqueue() (a host /dev/null fd keeps the number)
    fds: Vec<i64>,
    /// Explicit or implicit workloops, each with XNU's exclusive owner and bound servicer.
    workloops: Vec<Workloop>,
    pub kevent_cb: u64,
    pub workloop_cb: u64,
    pub deliveries: u64,
    /// message buffers of kevent workers: free ones, and the one each running worker has (by thread)
    msg_bufs: Vec<u64>,
    worker_buf: Vec<(usize, u64)>,
}

impl Kqueues {
    fn workloop(&mut self, id: i64) -> &mut Workloop {
        let i = match self.workloops.iter().position(|w| w.id == id) {
            Some(i) => i,
            None => {
                self.workloops.push(Workloop { id, owner: 0, servicer: None });
                self.workloops.len() - 1
            }
        };
        &mut self.workloops[i]
    }
}

/// Opt-in parked-thread diagnostics: report only workloops this thread owns, services or waits on.
pub(crate) fn describe_thread_workloops(h: &Host, thread: usize) -> String {
    let t = &h.sys.th.list[thread];
    let mut text = String::new();
    for wl in &h.sys.kq.workloops {
        if wl.owner != t.port & !3 && wl.servicer != Some(thread)
            && !matches!(t.status, Status::Blocked(Wait::WorkloopSync(id, _), _) if id == wl.id) {
            continue;
        }
        let owner = h.sys.th.list.iter().position(|t| wl.owner != 0 && t.port & !3 == wl.owner);
        let owner_status = owner.map(|i| h.sys.th.list[i].status);
        let servicer_status = wl.servicer.map(|i| h.sys.th.list[i].status);
        text += &format!("; workloop={:#x} owner_port={:#x} owner_thread={owner:?} owner_status={owner_status:?} servicer={:?} servicer_status={servicer_status:?} sync_notes=[",
            wl.id, wl.owner, wl.servicer);
        let notes = h.sys.kq.notes.iter().filter(|n| n.kq == wl.id && n.ev.filter == EVFILT_WORKLOOP);
        for n in notes.take(8) {
            text += &format!(" ident={:#x}/fflags={:#x}/enabled={}/active={}/inflight={}/state_addr={:#x};",
                n.ev.ident, n.ev.fflags, n.enabled, n.active, n.inflight, n.ev.ext[1]);
        }
        text.push(']');
    }
    text
}

fn same(n: &Knote, kq: i64, k: &Kev) -> bool {
    n.kq == kq && n.ev.ident == k.ident && n.ev.filter == k.filter
        && (n.ev.flags & EV_UDATA_SPECIFIC == 0 && k.flags & EV_UDATA_SPECIFIC == 0 || n.ev.udata == k.udata)
}

/// mach_absolute_time units are ns; a timer's data in its unit
fn unit_ns(fflags: u32) -> u64 {
    if fflags & NOTE_SECONDS != 0 {
        1_000_000_000
    } else if fflags & NOTE_USECONDS != 0 {
        1_000
    } else if fflags & (NOTE_NSECONDS | NOTE_MACHTIME | NOTE_MACH_CONTINUOUS_TIME) != 0 {
        1
    } else {
        1_000_000
    }
}

fn arm_timer(n: &mut Knote) {
    let f = n.ev.fflags;
    let v = n.ev.data.max(0) as u64;
    if f & NOTE_ABSOLUTE != 0 {
        let now = Instant::now();
        n.deadline = Some(if f & (NOTE_MACHTIME | NOTE_MACH_CONTINUOUS_TIME) != 0 {
            now + Duration::from_nanos(v.saturating_sub(crate::sys::mach_now()))
        } else {
            let real = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
            now + Duration::from_nanos(v.saturating_mul(unit_ns(f))).saturating_sub(real)
        });
        n.interval = None;
    } else {
        let d = Duration::from_nanos(v.saturating_mul(unit_ns(f)));
        n.deadline = Some(Instant::now() + d);
        n.interval = (n.ev.flags & EV_ONESHOT == 0 && !d.is_zero()).then_some(d);
    }
    n.active = false;
}

/// applies one change; Err(errno). EVFILT_WORKLOOP changes carry a condition (XNU filt_wlupdate): the u64 at
/// ext[1] masked with ext[2] must equal ext[3] masked, else ESTALE (silently nothing with NOTE_WL_IGNORE_ESTALE).
/// Ok(false) is an ignored stale update: ownership can end, but the knote must not wake or register a waiter.
fn apply(k: &mut Kqueues, m: crate::mem::Mem, th: &thread::Threads, kq: i64, ch: &mut Kev) -> std::result::Result<bool, i32> {
    let pos = k.notes.iter().position(|n| same(n, kq, ch));
    if !pos.is_some_and(|i| k.notes[i].deferdelete) && ch.filter == EVFILT_WORKLOOP {
        let value = if ch.ext[1] != 0 { m.r64(ch.ext[1]) } else { 0 };
        let stale = ch.ext[1] != 0 && value & ch.ext[2] != ch.ext[3] & ch.ext[2];
        if ch.ext[1] != 0 { ch.ext[3] = value; } // XNU EV_EXTIDX_WL_VALUE is copyout even when the comparison fails.
        let wl = k.workloop(kq);
        let mut owner = wl.owner;
        if !stale && ch.ext[1] != 0 && ch.fflags & NOTE_WL_DISCOVER_OWNER != 0 {
            let name = value as u32 & !3;
            if name != 0 {
                if !th.list.iter().any(|t| t.port & !3 == name && t.port_alive()) {
                    return Err(105); // XNU EOWNERDEAD (also on a Linux host)
                }
                owner = name;
            }
        }
        if ch.fflags & NOTE_WL_END_OWNERSHIP != 0 && owner == th.list[th.cur].port & !3 {
            owner = 0;
        }
        // XNU never installs its bound servicer as a separate owner of the same workloop.
        if wl.servicer.is_some_and(|t| owner == th.list[t].port & !3) {
            owner = 0;
        }
        wl.owner = owner;
        // END_OWNERSHIP still releases the caller's ownership when the state comparison is stale.
        if stale {
            return if ch.fflags & NOTE_WL_IGNORE_ESTALE != 0 { Ok(false) } else { Err(libc::ESTALE) };
        }
    }
    if ch.flags & EV_DELETE != 0 {
        return match pos {
            // XNU defers a disabled EV_DISPATCH2 deletion unless EV_ENABLE explicitly acknowledges its owner.
            Some(i) if ch.flags & EV_ENABLE == 0 && dispatch2(&k.notes[i].ev) && !k.notes[i].enabled => {
                k.notes[i].deferdelete = true;
                Err(libc::EINPROGRESS)
            }
            Some(i) => {
                k.notes.swap_remove(i);
                Ok(true)
            }
            None => Err(libc::ENOENT),
        };
    }
    let i = match pos {
        Some(i) => i,
        None if ch.flags & EV_ADD != 0 => {
            let mut proc_execs = 0;
            if ch.filter == EVFILT_PROC {
                if ch.fflags & 0x7 != 0 {
                    return Err(libc::ENOTSUP); // NOTE_TRACK / NOTE_TRACKERR / NOTE_CHILD
                }
                proc_execs = crate::kernel::procs(|ps| ps.get(&(ch.ident as u32)).filter(|p| !p.reaped).map(|p| p.execs)).ok_or(libc::ESRCH)?;
            }
            k.notes.push(Knote { kq, ev: *ch, enabled: true, active: false, inflight: false, deadline: None, interval: None, proc_fflags: 0, proc_execs, deferdelete: false });
            let n = k.notes.last_mut().unwrap();
            n.ev.fflags = 0;
            n.ev.data = 0;
            k.notes.len() - 1
        }
        None => return Err(libc::ENOENT),
    };
    let n = &mut k.notes[i];
    if n.deferdelete {
        // A dying knote cannot be touched or reattached. Enabling requests its synthetic final deletion event.
        if ch.flags & EV_ENABLE != 0 { n.enabled = true; n.active = true; }
        if ch.flags & EV_DISABLE != 0 { n.enabled = false; }
        return Ok(true);
    }
    if ch.flags & EV_ADD != 0 {
        n.ev.flags = ch.flags & (EV_ONESHOT | EV_CLEAR | EV_DISPATCH | EV_UDATA_SPECIFIC);
        n.ev.udata = ch.udata;
        n.ev.qos = ch.qos;
        n.ev.ext = ch.ext;
        n.enabled = ch.flags & EV_DISABLE == 0;
    }
    if ch.flags & EV_ENABLE != 0 {
        n.enabled = true;
    }
    if ch.flags & EV_DISABLE != 0 {
        n.enabled = false;
    }
    match ch.filter {
        EVFILT_PROC => {
            n.proc_fflags = ch.fflags;
            n.ev.flags |= EV_CLEAR;
        }
        EVFILT_USER => {
            let ff = ch.fflags & NOTE_FFLAGSMASK;
            n.ev.fflags = if pos.is_none() { ch.fflags } else {
                match ch.fflags & NOTE_FFCTRLMASK {
                    0x4000_0000 => n.ev.fflags & ff,
                    0x8000_0000 => n.ev.fflags | ff,
                    0xc000_0000 => ff,
                    _ => n.ev.fflags,
                }
            };
            if ch.fflags & NOTE_TRIGGER != 0 {
                n.active = true;
            }
        }
        EVFILT_TIMER if ch.flags & EV_ADD != 0 => {
            n.ev.fflags = ch.fflags;
            n.ev.data = ch.data;
            arm_timer(n);
        }
        // a workloop's thread request: a workloop worker runs it (delivered as an event); sync waiters never fire but
        // remember a NOTE_WL_SYNC_WAKE that came first
        EVFILT_WORKLOOP => {
            n.ev.fflags = ch.fflags | (n.ev.fflags & NOTE_WL_SYNC_WAKE);
            if ch.fflags & NOTE_WL_THREAD_REQUEST != 0 {
                n.ev.flags |= EV_CLEAR; // XNU filt_wlattach: a delivered request requires an explicit touch to fire again.
                n.active = true;
                n.inflight = false;
            }
        }
        // the receive options (MACH_RCV_MSG, trailer elements) stay in the knote's fflags
        EVFILT_MACHPORT if ch.flags & EV_ADD != 0 => n.ev.fflags = ch.fflags,
        _ => {}
    }
    Ok(true)
}

/// fires timers and polls fds; wakes threads waiting in kevent on a kqueue that has events; starts kevent workers
/// for the workqueue's kqueue
pub fn pump(h: &mut Host) {
    let now = Instant::now();
    let (k, mut mach, fds) = (&mut h.sys.kq, crate::kernel::mach(h.sys.task), &h.sys.fds);
    mach.pump_timers();
    for n in k.notes.iter_mut() {
        if n.deferdelete { continue; }
        match n.ev.filter {
            EVFILT_TIMER => {
                if let Some(d) = n.deadline {
                    if d <= now {
                        n.active = true;
                        n.ev.data += 1;
                        n.deadline = n.interval.map(|i| now + i);
                    }
                }
            }
            EVFILT_READ | EVFILT_WRITE => {
                let mut p = libc::pollfd { fd: fds.host(n.ev.ident as i32), events: if n.ev.filter == EVFILT_READ { libc::POLLIN } else { libc::POLLOUT }, revents: 0 };
                n.active = unsafe { libc::poll(&mut p, 1, 0) } > 0;
            }
            EVFILT_MACHPORT => n.active = mach.has_message(n.ev.ident as u32),
            EVFILT_PROC if !n.active => {
                if let Some((status, execs)) = crate::kernel::procs(|ps| ps.get(&(n.ev.ident as u32)).map(|p| (p.status, p.execs))) {
                    if execs != n.proc_execs {
                        n.ev.fflags |= n.proc_fflags & NOTE_EXEC;
                        n.proc_execs = execs;
                    }
                    if let Some(status) = status {
                        n.ev.fflags |= n.proc_fflags & (NOTE_EXIT | NOTE_EXITSTATUS | NOTE_EXIT_DETAIL);
                        n.ev.data = if n.proc_fflags & NOTE_EXITSTATUS != 0 { status as i64 } else { 0 };
                        n.ev.flags |= EV_EOF | EV_ONESHOT;
                    }
                    n.active = n.ev.fflags != 0;
                }
            }
            _ => {}
        }
    }
    drop(mach);
    let ready: Vec<i64> = k.notes.iter().filter(|n| n.active && n.enabled && !n.inflight).map(|n| n.kq).collect();
    if ready.is_empty() {
        return;
    }
    // threads in kevent() on a kqueue fd (workloop sync waiters wait for NOTE_WL_SYNC_WAKE instead)
    let fds = h.sys.kq.fds.clone();
    for (i, t) in h.sys.th.list.iter_mut().enumerate() {
        if let Status::Blocked(Wait::Kqueue(q), _) = t.status {
            if ready.contains(&q) && fds.contains(&q) {
                t.status = Status::Runnable;
                t.wake();
                if crate::kernel::WAITGRAPH.is_some() { crate::kernel::note_done(h.sys.task, i); }
            }
        }
    }
    if ready.contains(&WORKQ_KQ) && h.sys.kq.kevent_cb != 0 {
        for manager in [true, false] {
            let evs = collect(&mut h.sys.kq, WORKQ_KQ, WORKER_EVENTS, true,
                              |e| ((e.qos as u64) & PRIO_EVENT_MANAGER != 0) == manager);
            if !evs.is_empty() {
                start_worker(h, WORKQ_KQ, evs, manager);
            }
        }
    }
    let mut wls: Vec<i64> = ready.into_iter().filter(|q| *q > 0 && !fds.contains(q)).collect();
    wls.sort_unstable();
    wls.dedup();
    // a workloop with an active knote needs a servicer: libdispatch's thread request, or (as XNU's kqworkloop does
    // on its own) any other event of it, e.g. a MACHPORT source
    for wl in wls {
        let request = h.sys.kq.workloop(wl);
        if request.owner == 0 && request.servicer.is_none() && h.sys.kq.workloop_cb != 0 {
            let evs = collect(&mut h.sys.kq, wl, WORKER_EVENTS, true, |_| true);
            if !evs.is_empty() { start_worker(h, wl, evs, false); }
        }
    }
}

/// the earliest timer deadline
pub fn next_deadline(h: &Host) -> Option<Instant> {
    h.sys.kq.notes.iter().filter(|n| n.enabled && !n.inflight).filter_map(|n| n.deadline)
        .chain(crate::kernel::mach(h.sys.task).next_timer_deadline()).min()
}

/// EVFILT_MACHPORT activity right now (a receive since the last pump may have emptied a port)
fn refresh_machports(h: &mut Host) {
    let (k, mach) = (&mut h.sys.kq, crate::kernel::mach(h.sys.task));
    for n in k.notes.iter_mut().filter(|n| n.ev.filter == EVFILT_MACHPORT) {
        if !n.deferdelete { n.active = mach.has_message(n.ev.ident as u32); }
    }
}

/// completes collected EVFILT_MACHPORT events: receives their messages (into ext[0] / ext[1], or into `out`)
fn machport_events(h: &mut Host, evs: &mut Vec<Kev>, out: &mut (u64, u64)) {
    evs.retain_mut(|e| {
        if e.filter != EVFILT_MACHPORT || e.flags & EV_DELETE != 0 {
            return true;
        }
        match crate::mach::kevent_receive(h, e.ident as u32, e.fflags, e.ext[0], e.ext[1], out) {
            Some((ff, data, e0, e1)) => {
                e.fflags = ff;
                e.data = data;
                e.ext[0] = e0;
                e.ext[1] = e1;
                e.ext[3] = 0;
                true
            }
            None => false,
        }
    });
}

/// takes up to `max` deliverable events of `kq` (EV_ONESHOT deletes, EV_DISPATCH disables, EV_CLEAR resets);
/// `inflight`: delivered to a worker, not again until it returns
fn collect(k: &mut Kqueues, kq: i64, max: usize, inflight: bool, filter: impl Fn(&Kev) -> bool) -> Vec<(usize, Kev)> {
    let mut out = Vec::new();
    for (i, n) in k.notes.iter_mut().enumerate() {
        if out.len() == max {
            break;
        }
        if n.kq != kq || !n.active || !n.enabled || n.inflight || !filter(&n.ev) {
            continue;
        }
        let mut ev = n.ev;
        ev.flags &= !(EV_ADD | EV_ENABLE | EV_DISABLE);
        if n.deferdelete {
            ev.flags |= EV_DELETE | EV_ONESHOT;
            ev.fflags = 0;
            ev.data = 0;
        }
        out.push((i, ev));
        n.inflight = inflight;
        if n.ev.filter == EVFILT_WORKLOOP {
            n.active = false; // the request is taken by this thread
        }
        if n.ev.flags & EV_DISPATCH != 0 {
            n.enabled = false;
        }
        if n.ev.flags & (EV_CLEAR | EV_DISPATCH | EV_ONESHOT) != 0 || n.ev.filter == EVFILT_TIMER {
            n.active = false;
            if n.ev.filter == EVFILT_TIMER {
                n.ev.data = 0;
            }
            if (n.ev.filter == EVFILT_USER && n.ev.flags & EV_CLEAR != 0) || n.ev.filter == EVFILT_PROC {
                n.ev.fflags = 0;
            }
        }
    }
    // oneshot notes go away once delivered, except EV_DISPATCH2 ones (XNU: "defer dropping non-delete oneshot
    // dispatch2 events": disabled until the owner's EV_DELETE); notes already deleted while in flight go now
    let mut gone = Vec::new();
    for &(i, _) in &out {
        let n = &mut k.notes[i];
        if n.deferdelete || (n.ev.flags & EV_ONESHOT != 0 && !dispatch2(&n.ev)) {
            gone.push(i);
        } else if n.ev.flags & EV_ONESHOT != 0 {
            n.deferdelete = true;
            n.enabled = false;
        }
    }
    gone.sort_unstable_by(|a, b| b.cmp(a));
    for i in gone {
        k.notes.swap_remove(i);
    }
    out
}

/// EV_DISPATCH2: EV_DISPATCH | EV_UDATA_SPECIFIC (libdispatch's unotes)
fn dispatch2(ev: &Kev) -> bool {
    ev.flags & (EV_DISPATCH | EV_UDATA_SPECIFIC) == EV_DISPATCH | EV_UDATA_SPECIFIC
}

/// a worker thread for events of the workqueue's kqueue (libdispatch's kevent function, x0 = &list, x1 = &nevents)
/// or of a workloop (its workloop function, x0 = &workloop id, x1 = &list, x2 = &nevents)
fn start_worker(h: &mut Host, kq: i64, evs: Vec<(usize, Kev)>, manager: bool) {
    let qos = evs.iter().map(|(_, e)| e.qos as u64 & 0x00ff_ffff).max().unwrap_or(0);
    let pp = PRIO_NEEDS_UNBIND | if manager { PRIO_EVENT_MANAGER } else { qos };
    let cb = if kq == WORKQ_KQ { h.sys.kq.kevent_cb } else { h.sys.kq.workloop_cb };
    let mut evs: Vec<Kev> = evs.into_iter().map(|(_, e)| e).collect();
    let id = thread::spawn(h, cb, 0, 0, true);
    if kq != WORKQ_KQ { h.sys.kq.workloop(kq).servicer = Some(id); }
    if evs.iter().any(|e| e.filter == EVFILT_MACHPORT && e.flags & EV_DELETE == 0) {
        let m = h.mem;
        let buf = match h.sys.kq.msg_bufs.pop() {
            Some(b) => b,
            None => h.sys.arena.alloc(m, WORKER_MSG_BUF),
        };
        h.sys.kq.worker_buf.push((id, buf));
        machport_events(h, &mut evs, &mut (buf, WORKER_MSG_BUF));
    }
    let t = &h.sys.th.list[id];
    let (self_, tsd) = (t.self_, t.tsd);
    let m = h.mem;
    // Keep the event list after all 768 TSD slots (self_+0x1000..self_+0x2800).
    let (kqp, argp, np, list) = (self_ + 0xf8, self_ + 0x100, self_ + 0x108, self_ + 0x2800);
    for (k, e) in evs.iter().enumerate() {
        Layout::Qos.write(m, list + 72 * k as u64, e);
    }
    m.w64(kqp, kq as u64);
    m.w64(argp, list);
    m.w32(np, evs.len() as u32);
    m.w64(tsd + 8 * 4, pp); // _PTHREAD_TSD_SLOT_PTHREAD_QOS_CLASS
    if kq == WORKQ_KQ {
        h.sys.th.set_args(id, argp, np);
    } else {
        h.sys.th.set_args(id, kqp, argp);
        h.sys.th.list[id].state[16..24].copy_from_slice(&np.to_le_bytes());
    }
    h.sys.th.list[id].kevent_return = Some((argp, np));
    h.sys.kq.deliveries += 1;
    for ev in &evs { trace_workloop(h, "deliver", kq, id, ev); }
    if h.trace {
        let what = if kq != WORKQ_KQ { format!(" (workloop {kq:#x})") } else if manager { " (event manager)".into() } else { String::new() };
        eprintln!("a64sim: kevent worker {id}{what}: {} events {:x?}", evs.len(), evs.iter().map(|e| (e.filter, e.ident)).collect::<Vec<_>>());
    }
}

/// a kevent / workloop worker returned: the events libdispatch left in its list are changes to its kqueue
/// (WQOPS_THREAD_KEVENT_RETURN, WQOPS_THREAD_WORKLOOP_RETURN); its events can be delivered again
pub fn worker_return(h: &mut Host, argp: u64, np: u64) {
    let m = h.mem;
    let cur = h.sys.th.cur;
    // libdispatch may rewrite *workloop_id on return; unbind the workloop the kernel actually assigned this thread.
    let binding = h.sys.kq.workloops.iter().position(|w| w.servicer == Some(cur));
    let kq = binding.map(|i| h.sys.kq.workloops[i].id).unwrap_or_else(|| m.r64(argp - 8) as i64);
    let (list, n) = (m.r64(argp), m.r32(np) as i32);
    if let Some(i) = h.sys.kq.worker_buf.iter().position(|(t, _)| *t == cur) {
        let (_, b) = h.sys.kq.worker_buf.swap_remove(i);
        h.sys.kq.msg_bufs.push(b);
    }
    for nt in h.sys.kq.notes.iter_mut().filter(|nt| nt.kq == kq) {
        nt.inflight = false;
    }
    for k in 0..n.max(0) as u64 {
        let mut ev = Layout::Qos.read(m, list + 72 * k);
        trace_workloop(h, "return", kq, cur, &ev);
        if h.trace {
            eprintln!("a64sim:    worker return kq {kq:#x} change {ev:x?}");
        }
        if apply(&mut h.sys.kq, m, &h.sys.th, kq, &mut ev) == Ok(true) && ev.filter == EVFILT_WORKLOOP && ev.fflags & NOTE_WL_SYNC_WAKE != 0 {
            thread::wake(h, Wait::WorkloopSync(kq, ev.ident), 1);
        }
    }
    if let Some(i) = binding { h.sys.kq.workloops[i].servicer = None; }
}


/// kqueue()
fn h_kqueue(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let fd = unsafe { libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY) };
    if fd < 0 {
        fail(c, libc::EMFILE);
        return Ok(());
    }
    let g = c.data_mut().sys.fds.add(fd, 0);
    c.data_mut().sys.kq.fds.push(g as i64);
    ret(c, g as u64);
    Ok(())
}

fn h_workloop_create(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let id = x(c, 0) as i64;
    let kq = &mut c.data_mut().sys.kq;
    let result = if id == 0 {
        libc::EINVAL
    } else if kq.workloops.iter().any(|w| w.id == id) {
        libc::EEXIST
    } else {
        kq.workloop(id);
        0
    };
    ret(c, result as u64);
    Ok(())
}

/// kevent(kq, changes, n, events, n, timespec*) / kevent64(kq, changes, n, events, n, flags, timespec*) /
/// kevent_qos(kq, changes, n, events, n, data_out, data_available, flags) /
/// kevent_id(id, changes, n, events, n, data_out, data_available, flags)
fn h_kevent(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let name = c.data().sys.thunks[i as usize].name.clone();
    let layout = if name.contains("kevent64") { Layout::Kevent64 } else if name.contains("kevent_qos") || name.contains("kevent_id") { Layout::Qos } else { Layout::Kevent };
    let (kqa, chl, nch, evl, nev) = (x(c, 0) as i64, x(c, 1), x(c, 2) as i32, x(c, 3), x(c, 4) as i32);
    let (flags, ts) = match layout {
        Layout::Kevent => (0, x(c, 5)),
        Layout::Kevent64 => (x(c, 5) as u32, x(c, 6)),
        Layout::Qos => (x(c, 7) as u32, 0),
    };
    if c.data().trace {
        let m = c.data().mem;
        for k in 0..nch.max(0) as u64 {
            eprintln!("a64sim:    {name} kq {kqa:#x} flags {flags:#x} change {:x?}", layout.read(m, chl + layout.size() * k));
        }
    }
    let kq = if flags & KEVENT_FLAG_WORKLOOP != 0 {
        kqa
    } else if flags & KEVENT_FLAG_WORKQ != 0 || kqa == -1 {
        WORKQ_KQ
    } else {
        kqa
    };
    if flags & (KEVENT_FLAG_WORKLOOP | KEVENT_FLAG_WORKQ) == 0 && kq != WORKQ_KQ && !c.data().sys.kq.fds.contains(&kq) {
        fail(c, libc::EBADF);
        return Ok(());
    }
    let m = c.data().mem;
    let (woken, timed_out) = thread::take_wake(c);
    // changes (on a retry after blocking, nchanges was set to 0)
    let mut out: Vec<Kev> = Vec::new();
    let mut sync_wait = None;
    for k in 0..nch.max(0) as u64 {
        let mut ch = layout.read(m, chl + layout.size() * k);
        trace_workloop(c.data(), "change", kq, c.data().sys.th.cur, &ch);
        let h = c.data_mut();
        let r = apply(&mut h.sys.kq, m, &h.sys.th, kq, &mut ch);
        if ch.filter == EVFILT_WORKLOOP && r == Ok(true) {
            if ch.fflags & NOTE_WL_SYNC_WAKE != 0 {
                thread::wake(c.data_mut(), Wait::WorkloopSync(kq, ch.ident), 1);
            } else if ch.fflags & NOTE_WL_SYNC_WAIT != 0 && ch.flags & EV_DELETE == 0 {
                // already woken (the wake came first): no wait
                let woke = c.data().sys.kq.notes.iter()
                    .any(|n| n.kq == kq && n.ev.ident == ch.ident && n.ev.fflags & NOTE_WL_SYNC_WAKE != 0);
                sync_wait = (!woke).then_some(ch.ident);
            }
        }
        if r.is_err() || ch.flags & EV_RECEIPT != 0 {
            let mut e = ch;
            e.flags = EV_ERROR;
            e.data = r.err().unwrap_or(0) as i64;
            if (out.len() as i32) < nev {
                out.push(e);
            } else if let Err(errno) = r {
                fail(c, errno);
                return Ok(());
            }
        }
    }
    if let Some(ident) = sync_wait {
        // XNU waits on knote_filt_wev64(kn): only this knote's SYNC_WAKE can resume the caller.
        c.data().set_x(2, 0);
        thread::block(c, Wait::WorkloopSync(kq, ident), None);
        return Ok(());
    }
    if nch > 0 {
        pump(c.data_mut());
    }
    if flags & KEVENT_FLAG_ERROR_EVENTS == 0 && (out.len() as i32) < nev {
        let room = nev as usize - out.len();
        refresh_machports(c.data_mut());
        let mut evs: Vec<Kev> = collect(&mut c.data_mut().sys.kq, kq, room, false, |_| true).into_iter().map(|(_, e)| e).collect();
        if evs.iter().any(|e| e.filter == EVFILT_MACHPORT && e.flags & EV_DELETE == 0) {
            // kevent_qos / kevent_id: data_out (x5) and *data_available (x6) hold received messages
            let (dout, davail) = if layout == Layout::Qos { (x(c, 5), x(c, 6)) } else { (0, 0) };
            let mut buf = if dout != 0 && davail != 0 { (dout, m.r64(davail)) } else { (0, 0) };
            machport_events(c.data_mut(), &mut evs, &mut buf);
            if dout != 0 && davail != 0 {
                m.w64(davail, buf.1);
            }
        }
        out.extend(evs);
    }
    let immediate = flags & (KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS) != 0 || kq == WORKQ_KQ || nev <= 0
        || (ts != 0 && m.r64(ts) == 0 && m.r64(ts + 8) == 0);
    if out.is_empty() && !immediate && !timed_out {
        let _ = woken;
        let deadline = (ts != 0).then(|| Instant::now() + Duration::from_secs(m.r64(ts)) + Duration::from_nanos(m.r64(ts + 8)));
        c.data().set_x(2, 0); // the changes are applied: not again when the call runs again
        thread::block(c, Wait::Kqueue(kq), deadline);
        return Ok(());
    }
    for (k, e) in out.iter().enumerate() {
        layout.write(m, evl + layout.size() * k as u64, e);
    }
    ret(c, out.len() as u64);
    Ok(())
}

/// pthread_workqueue_setup(cfg, size): { u32 flags, version; kevent_cb; workloop_cb; workq_cb; serialno_offs; label_offs }
fn h_wq_setup(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (cfg, m) = (x(c, 0), c.data().mem);
    let (kev, wl, wq) = (m.r64(cfg + 8), m.r64(cfg + 16), m.r64(cfg + 24));
    if c.data().trace {
        eprintln!("a64sim:    workqueue setup: kevent {kev:#x} workloop {wl:#x} workq {wq:#x} (flags {:#x} version {})",
                  m.r32(cfg), m.r32(cfg + 4));
    }
    let h = c.data_mut();
    h.sys.kq.kevent_cb = kev;
    h.sys.kq.workloop_cb = wl;
    h.sys.th.set_workq_cb(wq);
    ret(c, 0);
    Ok(())
}
/// _pthread_workqueue_init_with_kevent(queue_func, kevent_func, offset, flags) /
/// _pthread_workqueue_init_with_workloop(queue_func, kevent_func, workloop_func, offset, flags)
fn h_wq_init_kevent(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let wl = c.data().sys.thunks[i as usize].name.contains("workloop");
    let (q, k, w) = (x(c, 0), x(c, 1), if wl { x(c, 2) } else { 0 });
    let h = c.data_mut();
    h.sys.th.set_workq_cb(q);
    h.sys.kq.kevent_cb = k;
    h.sys.kq.workloop_cb = w;
    ret(c, 0);
    Ok(())
}

pub fn handler(b: &str) -> Option<crate::sys::Handler> {
    Some(match b {
        "kqueue" => h_kqueue,
        "pthread_workloop_create" => h_workloop_create,
        "kevent" | "kevent64" | "kevent_qos" | "kevent_id" => h_kevent,
        "pthread_workqueue_setup" => h_wq_setup,
        "pthread_workqueue_init_with_kevent" | "pthread_workqueue_init_with_workloop" => h_wq_init_kevent,
        _ => return None,
    })
}
