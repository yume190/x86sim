//! Guest threads. Every guest thread runs on the one host thread (as on a single-core machine): its CpuState lives in
//! the state block (vm::STATE) while it runs and in its `Thread` otherwise. A thread gives up the core
//!   - when its block budget runs out (every translated block entry decrements CpuState.budget; at 0 the block
//!     returns to the dispatcher with its own pc: preemption at block boundaries, abi.h kBudget), or
//!   - when a host call blocks (a lock held by another thread, a semaphore at 0, a sleep): the handler sets the pc
//!     back to the svc instruction and raises CpuState.halt, the block's CheckHalt returns to the dispatcher, and the
//!     thread runs that svc again once woken (the handler then sees `woken` / `timed_out`).
//! The dispatcher (vm::run_until) asks `schedule` for the next thread. Hosted initializers and TSD destructors
//! return through a guest thunk, leaving no nested host dispatcher frame that could prevent another thread running.
//!
//! libsystem_pthread is ours (the simulator takes it from the host), so pthread_create, mutexes, condition variables
//! and the workqueue libdispatch drives are implemented here directly; ulock and Mach semaphores are the kernel's.

use crate::sys::{fail, ret, x, Handler};
use crate::vm::{Host, K_BUDGET, K_HALT, K_MONITOR, K_PC, K_SP, K_TPIDRRO, STATE, STATE_SIZE};
use std::collections::HashMap;
use std::time::{Duration, Instant};
use wasmtime::{bail, Caller, Result};

/// blocks a guest thread may enter before another one gets the core
pub const SLICE: u32 = 20_000;
/// LR of a thread's start function: returning there ends the thread (never translated: __PAGEZERO)
pub const THREAD_EXIT_PC: u64 = 0xffff_ffe0;
/// mach port names of threads: the main thread's is sys::THREAD_PORT
const THREAD_PORT_BASE: u32 = 0x10_0003;
const STACK_SIZE: u64 = 1 << 20;
static WQ_REUSE: std::sync::LazyLock<bool> = std::sync::LazyLock::new(||
    !std::env::var("A64SIM_WQ_REUSE").is_ok_and(|value| value == "0"));

/// A64SIM_WAITGRAPH_STACKS=<executable substring,...>: bounded guest stacks only when a selected process parks.
static WAITGRAPH_STACKS: std::sync::LazyLock<Option<Vec<String>>> = std::sync::LazyLock::new(|| {
    let names: Vec<_> = std::env::var("A64SIM_WAITGRAPH_STACKS").ok()?.split(',')
        .filter(|name| !name.is_empty()).map(str::to_owned).collect();
    (!names.is_empty()).then_some(names)
});

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Wait {
    Mutex(u64),
    Cond(u64),
    RwLock(u64),
    UnfairLock(u64),
    Ulock(u64),
    Semaphore(u32),
    Join(usize),
    Once(u64),
    Sleep,
    Signal,
    Kqueue(i64),
    /// EVFILT_WORKLOOP waits on this knote, independently of ordinary events on the same kqueue.
    WorkloopSync(i64, u64),
    /// mach_msg receive (woken by every send: the receive looks again)
    Mach,
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Status {
    Runnable,
    Blocked(Wait, Option<Instant>),
    Done,
}

enum CallbackKind {
    Once { predicate: u64, done: u64, result: u64 },
    TsdDestructor,
}

struct GuestCallback {
    pc: u64,
    lr: u64,
    kind: CallbackKind,
}

pub struct Thread {
    pub state: Vec<u8>,
    pub status: Status,
    pub self_: u64, // pthread_t
    pub tsd: u64,
    pub errno: u64,
    pub port: u32,
    pub stack_top: u64,
    pub stack_size: u64,
    name: [u8; 64],
    sched_policy: i32,
    sched_priority: i32,
    /// dispatcher loops of this thread on the host stack (call_guest)
    pub loops: u32,
    woken: bool,
    timed_out: bool,
    /// pthread_cond_wait in progress: the mutex and its recursion count to take back
    cond: Option<(u64, u32)>,
    retval: u64,
    worker: bool,
    /// a kevent worker: where its event list pointer and count are (the changes it returns, kq.rs)
    pub kevent_return: Option<(u64, u64)>,
    /// Host CPU consumed while this guest pthread was running; parked workqueue workers retain it.
    pub cpu_ns: u64,
    callbacks: Vec<GuestCallback>,
    /// Destructor round and next key; retained while a destructor runs or blocks in guest code.
    tsd_cleanup: Option<(u8, usize)>,
}

impl Thread {
    pub fn wake(&mut self) {
        self.woken = true;
    }

    /// A returned workqueue callback parks the kernel thread instead of destroying its Mach port.
    pub(crate) fn port_alive(&self) -> bool {
        self.status != Status::Done || self.worker && *WQ_REUSE
    }
}

/// As in libpthread's pthread_tsd.c: zero means free; otherwise the bits encode ~destructor, including NULL.
pub struct TsdKeys(pub [u64; 768]);
impl Default for TsdKeys {
    fn default() -> Self { Self([0; 768]) }
}

#[derive(Default)]
pub struct Threads {
    pub list: Vec<Thread>,
    pub cur: usize,
    pub keys: TsdKeys,
    sems: HashMap<u32, i64>,
    next_sem: u32,
    /// libdispatch's workqueue thread function (_pthread_workqueue_init*)
    wq_func: u64,
    workqueue_kill: bool,
    free_stacks: Vec<(u64, u64)>, // (pthread_t page, stack base) of ended threads
    pub switches: u64,
    cpu_started: Option<u64>,
    callback_return: u64,
    once_active: HashMap<u64, usize>,
    /// Only contended locks enter this map; uncontended unlocks never scan threads.
    lock_waiters: HashMap<Wait, usize>,
    /// when the wait graph last got this process's thread snapshot (A64SIM_WAITGRAPH)
    snapshot_at: Option<Instant>,
    /// Parked stack dumps run at most once per wait-graph reporting interval.
    stack_snapshot_at: Option<Instant>,
}

impl Threads {
    /// the main thread, already running in the state block
    pub fn add_main(&mut self, self_: u64, tsd: u64, errno: u64, stack_top: u64, stack_size: u64) {
        self.list.push(Thread {
            state: vec![0; STATE_SIZE], status: Status::Runnable, self_, tsd, errno, port: crate::sys::THREAD_PORT as u32,
            stack_top, stack_size, loops: 0, woken: false, timed_out: false, cond: None, retval: 0, worker: false,
            kevent_return: None,
            cpu_ns: 0,
            callbacks: Vec::new(), tsd_cleanup: None,
            name: [0; 64],
            sched_policy: libc::SCHED_OTHER, sched_priority: 31,
        });
        self.resume_cpu();
    }
    /// x0 and x1 of a thread that has not run yet
    pub fn set_args(&mut self, t: usize, a0: u64, a1: u64) {
        self.list[t].state[0..8].copy_from_slice(&a0.to_le_bytes());
        self.list[t].state[8..16].copy_from_slice(&a1.to_le_bytes());
    }
    /// libdispatch's thread function for plain thread requests (_pthread_workqueue_addthreads)
    pub fn set_workq_cb(&mut self, f: u64) {
        self.wq_func = f;
    }

    pub(crate) fn current_cpu_ns(&self) -> u64 {
        self.list[self.cur].cpu_ns + self.cpu_started.map_or(0, |start| host_cpu_ns().saturating_sub(start))
    }

    pub(crate) fn pause_cpu(&mut self) {
        if let Some(start) = self.cpu_started.take() {
            self.list[self.cur].cpu_ns += host_cpu_ns().saturating_sub(start);
        }
    }

    pub(crate) fn resume_cpu(&mut self) {
        if self.cpu_started.is_none() && self.list[self.cur].status == Status::Runnable {
            self.cpu_started = Some(host_cpu_ns());
        }
    }
}

/// Native thread CPU excludes time asleep in the process doorbell, unlike a wall or uptime clock.
pub(crate) fn host_cpu_ns() -> u64 {
    let mut ts = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    assert_eq!(unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) }, 0);
    ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64
}

fn thread_id(t: usize) -> u64 {
    0x1000 + t as u64
}

/// Keep lock-owner failures attributable to the pthread whose saved CPU state and TSD are active.
pub fn describe_fault(h: &Host) {
    eprintln!("a64sim: fault current_thread={} sys_tsd={:#x} tpidrro={:#x}",
        h.sys.th.cur, h.sys.tsd, h.mem.r64(STATE + K_TPIDRRO));
    for (i, t) in h.sys.th.list.iter().enumerate().filter(|(_, t)| t.status != Status::Done) {
        eprintln!("a64sim: fault thread {i}: status={:?} worker={} port={:#x} tsd={:#x} slot3={:#x} slots20_23={:#x},{:#x},{:#x},{:#x}",
            t.status, t.worker, t.port, t.tsd, h.mem.r64(t.tsd + 24), h.mem.r64(t.tsd + 160),
            h.mem.r64(t.tsd + 168), h.mem.r64(t.tsd + 176), h.mem.r64(t.tsd + 184));
    }
}

/// A64SIM_WAITGRAPH: the status, nesting and saved PC / LR of every live thread, at most once a second while running
/// and every 100 ms before the process sleeps (so its last state is what the next report shows).
fn publish_threads(h: &mut Host, sleeping: bool) {
    if crate::kernel::WAITGRAPH.is_none() { return; }
    let now = Instant::now();
    let every = std::time::Duration::from_millis(if sleeping { 100 } else { 1000 });
    if sleeping { publish_parked_stacks(h, now); }
    if h.sys.th.snapshot_at.is_some_and(|at| now.duration_since(at) < every) { return; }
    h.sys.th.snapshot_at = Some(now);
    let live = h.mem.bytes(STATE, STATE_SIZE).to_vec();
    let th = &h.sys.th;
    let threads = th.list.iter().enumerate().filter(|(_, t)| t.status != Status::Done).map(|(i, t)| {
        let state = if i == th.cur { &live } else { &t.state };
        let reg = |off: u64| u64::from_le_bytes(state[off as usize..off as usize + 8].try_into().unwrap());
        (i, format!("{:?} loops={} callbacks={} worker={} pc={:#x} lr={:#x} sp={:#x}{}", t.status, t.loops,
            t.callbacks.len(), t.worker, reg(K_PC), reg(30 * 8), reg(K_SP), if i == th.cur { " (current)" } else { "" }))
    }).collect();
    crate::kernel::note_threads(h.sys.task, threads);
}

fn publish_parked_stacks(h: &mut Host, now: Instant) {
    let Some(selected) = WAITGRAPH_STACKS.as_ref() else { return };
    let every = Duration::from_secs(crate::kernel::WAITGRAPH.unwrap_or(1).max(1));
    if h.sys.th.stack_snapshot_at.is_some_and(|at| now.duration_since(at) < every) { return; }
    let matches = crate::kernel::procs(|ps| ps.get(&h.sys.task)
        .is_some_and(|p| selected.iter().any(|name| p.path.contains(name))));
    if !matches { return; }
    h.sys.th.stack_snapshot_at = Some(now);
    for (i, t) in h.sys.th.list.iter().enumerate().filter(|(_, t)| t.status != Status::Done) {
        let reg = |off: u64| if i == h.sys.th.cur { h.mem.r64(STATE + off) }
            else { u64::from_le_bytes(t.state[off as usize..off as usize + 8].try_into().unwrap()) };
        let mut frames = format!("{:#x}", reg(30 * 8) & 0x00ff_ffff_ffff_ffff);
        let mut fp = reg(29 * 8) & 0x00ff_ffff_ffff_ffff;
        for _ in 0..7 {
            if fp & 15 != 0 || !(crate::mem::WINDOW_LO..crate::mem::WINDOW_HI - 16).contains(&fp) { break; }
            let Some((start, region)) = h.sys.arena.regions.query(fp) else { break };
            if fp < start || fp + 16 > region.end || region.protection & 1 == 0 { break; }
            let (next, lr) = (h.mem.r64(fp) & 0x00ff_ffff_ffff_ffff, h.mem.r64(fp + 8) & 0x00ff_ffff_ffff_ffff);
            if lr == 0 { break; }
            frames += &format!(" {lr:#x}");
            if next <= fp { break; }
            fp = next;
        }
        eprintln!("a64sim: parked pid {} thread {i}: {:?} pc={:#x} sp={:#x} frames=[{frames}]{}",
            h.sys.task, t.status, reg(K_PC), reg(K_SP), crate::kq::describe_thread_workloops(h, i));
    }
}

// ---- switching -----------------------------------------------------------------------------------------------------

/// makes thread `to` the running one: the state block and the per-thread fields of Sys follow it
pub fn switch_to(h: &mut Host, to: usize) {
    let from = h.sys.th.cur;
    if from != to {
        let active = h.sys.th.cpu_started.is_some();
        h.sys.th.pause_cpu();
        let live = h.mem.bytes(STATE, STATE_SIZE).to_vec();
        h.sys.th.list[from].state = live;
        h.mem.bytes(STATE, STATE_SIZE).copy_from_slice(&h.sys.th.list[to].state);
        h.sys.th.cur = to;
        h.sys.th.switches += 1;
        if active { h.sys.th.resume_cpu(); }
        // a context switch clears the exclusive monitor (a stxr after it fails and the guest retries)
        h.mem.w64(STATE + K_MONITOR, u64::MAX);
    }
    let t = &h.sys.th.list[to];
    let (s, tsd, e, st, ss) = (t.self_, t.tsd, t.errno, t.stack_top, t.stack_size);
    h.sys.self_ = s;
    h.sys.tsd = tsd;
    h.sys.errno = e;
    h.sys.stack_top = st;
    h.sys.stack_size = ss;
}

/// called by the dispatcher of `owner`'s innermost loop when the running thread cannot or should not go on: picks the
/// next thread (round robin; the running one again if nothing else is runnable) and gives it a fresh budget
pub fn schedule(h: &mut Host, owner: usize) -> Result<()> {
    loop {
        // a message came for one of this process's ports (or a child ended): receives and waits look again; a
        // signal from another process ends this one
        if h.sys.bell.take() {
            wake(h, Wait::Mach, usize::MAX);
        }
        if let Some(sig) = crate::proc::pending_signal(h) {
            return Err(crate::proc::Exit(-sig).into());
        }
        crate::kq::pump(h);
        if h.sys.bell.take() {
            wake(h, Wait::Mach, usize::MAX);
        }
        let kq_deadline = crate::kq::next_deadline(h);
        let now = Instant::now();
        let th = &mut h.sys.th;
        for (i, t) in th.list.iter_mut().enumerate() {
            if let Status::Blocked(_, Some(d)) = t.status {
                if d <= now {
                    t.status = Status::Runnable;
                    t.timed_out = true;
                    if crate::kernel::WAITGRAPH.is_some() {
                        crate::kernel::note_done(h.sys.task, i);
                    }
                }
            }
        }
        let n = th.list.len();
        publish_threads(h, false);
        let th = &mut h.sys.th;
        let eligible = |i: usize, t: &Thread| t.status == Status::Runnable && (i == owner || t.loops == 0);
        let start = th.cur;
        let pick = (1..=n).map(|k| (start + k) % n).find(|&i| eligible(i, &th.list[i]));
        if let Some(next) = pick {
            switch_to(h, next);
            h.mem.w32(STATE + K_BUDGET, SLICE);
            return Ok(());
        }
        // nothing runnable here: wait for the earliest deadline (a thread's or a kqueue timer's), or the program can
        // never go on
        let earliest = th.list.iter().enumerate()
            .filter(|(i, t)| *i == owner || t.loops == 0)
            .filter_map(|(_, t)| match t.status { Status::Blocked(_, d) => d, _ => None })
            .chain(kq_deadline)
            .min();
        match earliest {
            Some(d) => {
                publish_threads(h, true);
                if h.sys.bell.wait(Some(d)) {
                    wake(h, Wait::Mach, usize::MAX);
                }
            }
            // the last thread ended (pthread_exit) and no workqueue can start another: the process exits with 0
            None if th.list.iter().all(|t| t.status == Status::Done) && h.sys.kq.kevent_cb == 0 => {
                use std::io::Write;
                let _ = std::io::stdout().flush();
                return Err(crate::proc::Exit(0).into());
            }
            // another process may send to us; a daemon whose threads all ended (dispatch_main) waits for events as its
            // workqueue threads would, parked in the kernel
            None if crate::kernel::processes() > 1 || th.list.iter().all(|t| t.status == Status::Done)
                || th.list.iter().any(|t| t.status == Status::Blocked(Wait::Signal, None)) => {
                publish_threads(h, true);
                if h.sys.bell.wait(None) {
                    wake(h, Wait::Mach, usize::MAX);
                }
            }
            None => {
                let mut why = String::new();
                for (i, t) in th.list.iter().enumerate() {
                    if t.status != Status::Done {
                        why += &format!("\n  thread {i}{}: {:?}{}", if t.worker { " (workqueue)" } else { "" }, t.status,
                                        if i != owner && t.loops > 0 { " (inside a host callback below)" } else { "" });
                    }
                }
                bail!("every guest thread is blocked for good:{why}");
            }
        }
    }
}

/// the running thread returned from its start function (pc == THREAD_EXIT_PC): x0 is its result; a kevent worker's
/// returned events are changes to the workqueue's kqueue
pub fn finish_current(cx: &mut impl wasmtime::AsContextMut<Data = Host>) -> Result<()> {
    finish_exit(cx.as_context_mut().data_mut());
    Ok(())
}

/// Call as an ordinary guest callee: its ABI preserves SP and callee-saved registers. The return thunk restores
/// the intercepted call's PC/LR, so even mutually waiting callbacks can resume in any scheduling order.
fn begin_callback(h: &mut Host, function: u64, argument: Option<u64>, kind: CallbackKind) {
    if h.sys.th.callback_return == 0 {
        let svc = h.sys.add_thunk("guest_callback_return", h_callback_return);
        let stub = h.sys.arena.alloc(h.mem, 8);
        h.mem.w32(stub, 0xd4000001 | svc << 5);
        h.mem.w32(stub + 4, 0xd65f03c0);
        h.sys.th.callback_return = stub;
    }
    let frame = GuestCallback { pc: h.pc(), lr: h.x(30), kind };
    h.sys.th.list[h.sys.th.cur].callbacks.push(frame);
    if let Some(argument) = argument { h.set_x(0, argument); }
    h.set_x(30, h.sys.th.callback_return);
    h.set_pc(function);
    h.mem.w32(STATE + K_HALT, 1);
}

fn h_callback_return(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let h = c.data_mut();
    let Some(frame) = h.sys.th.list[h.sys.th.cur].callbacks.pop() else {
        bail!("guest callback returned without a continuation");
    };
    h.set_pc(frame.pc);
    h.set_x(30, frame.lr);
    match frame.kind {
        CallbackKind::Once { predicate, done, result } => {
            h.mem.w64(predicate, done);
            h.sys.th.once_active.remove(&predicate);
            wake(h, Wait::Once(predicate), usize::MAX);
            h.set_x(0, result);
        }
        CallbackKind::TsdDestructor => finish_exit(h),
    }
    h.mem.w32(STATE + K_HALT, 1);
    Ok(())
}

/// A once predicate becomes done only after the initializer returns; other callers wait on its owner.
pub(crate) fn once_wait(c: &mut Caller<'_, Host>, predicate: u64) -> bool {
    take_wake(c);
    if c.data().sys.th.once_active.contains_key(&predicate) {
        block(c, Wait::Once(predicate), None);
        true
    } else { false }
}

pub(crate) fn begin_once(h: &mut Host, predicate: u64, done: u64, function: u64, argument: Option<u64>, result: u64) {
    h.sys.th.once_active.insert(predicate, h.sys.th.cur);
    begin_callback(h, function, argument, CallbackKind::Once { predicate, done, result });
}

fn finish_exit(h: &mut Host) {
    let cur = h.sys.th.cur;
    if h.sys.th.list[cur].tsd_cleanup.is_none() {
        h.sys.th.list[cur].retval = h.x(0);
        h.sys.th.list[cur].tsd_cleanup = Some((0, 0));
    }
    if (!h.sys.th.list[cur].worker || !*WQ_REUSE) && cleanup_tsd(h) { return; }
    let rv = h.sys.th.list[cur].retval;
    h.sys.th.list[cur].tsd_cleanup = None;
    if let Some((argp, np)) = h.sys.th.list[cur].kevent_return.take() {
        crate::kq::worker_return(h, argp, np);
    }
    end_thread(h, cur, rv);
}

/// Native libpthread clears each value before calling out, repeating dynamic then static keys for four rounds.
/// Advance the cursor before calling the destructor, which can block or repopulate a key for the next round.
fn cleanup_tsd(h: &mut Host) -> bool {
    let cur = h.sys.th.cur;
    loop {
        let (round, index) = h.sys.th.list[cur].tsd_cleanup.unwrap();
        if round == 4 { return false; }
        if index == 843 {
            h.sys.th.list[cur].tsd_cleanup = Some((round + 1, 0));
            continue;
        }
        let key = if index < 512 { 256 + index } else if index < 597 { 125 + index - 512 } else { 10 + index - 597 };
        h.sys.th.list[cur].tsd_cleanup = Some((round, index + 1));
        let encoded = h.sys.th.keys.0[key];
        let at = h.sys.tsd + 8 * key as u64;
        let value = h.mem.r64(at);
        if encoded != 0 && value != 0 {
            h.mem.w64(at, 0);
            if !encoded != 0 {
                begin_callback(h, !encoded, Some(value), CallbackKind::TsdDestructor);
                return true;
            }
        }
    }
}

fn end_thread(h: &mut Host, t: usize, rv: u64) {
    if h.sys.th.cur == t { h.sys.th.pause_cpu(); }
    let th = &mut h.sys.th;
    th.list[t].status = Status::Done;
    th.list[t].retval = rv;
    if crate::kernel::WAITGRAPH.is_some() {
        crate::kernel::note_thread_exit(h.sys.task, t);
    }
    // A returned workqueue callback parks its pthread; its TLS (reply ports, timers, dispatch state) survives.
    // The main pthread's static storage also remains valid after dispatch_main ends that thread.
    if (!th.list[t].worker || !*WQ_REUSE) && t != 0 {
        let stack_base = th.list[t].stack_top - th.list[t].stack_size + 0x100;
        th.free_stacks.push((th.list[t].self_, stack_base & !0x3fff));
    }
    wake(h, Wait::Join(t), usize::MAX);
}

/// makes up to `n` threads blocked on `w` runnable (FIFO by thread index); returns how many
pub(crate) fn wake(h: &mut Host, w: Wait, n: usize) -> usize {
    let mut k = 0;
    for (i, t) in h.sys.th.list.iter_mut().enumerate() {
        if k == n {
            break;
        }
        if let Status::Blocked(bw, _) = t.status {
            if bw == w {
                t.status = Status::Runnable;
                // Unfair-lock retries only recheck the owner, and may finish in a guest fast stub.
                // Do not leave a wake token that an unrelated later host wait could consume.
                t.woken = !matches!(w, Wait::UnfairLock(_));
                if crate::kernel::WAITGRAPH.is_some() {
                    crate::kernel::note_done(h.sys.task, i);
                }
                k += 1;
            }
        }
    }
    if matches!(w, Wait::Mutex(_) | Wait::UnfairLock(_) | Wait::RwLock(_)) && k != 0 {
        let count = h.sys.th.lock_waiters.get_mut(&w).expect("blocked lock waiter count");
        *count -= k;
        if *count == 0 { h.sys.th.lock_waiters.remove(&w); }
    }
    k
}

fn wake_lock(h: &mut Host, w: Wait, n: usize) {
    if !h.sys.th.lock_waiters.is_empty() && h.sys.th.lock_waiters.contains_key(&w) { wake(h, w, n); }
}

/// blocks the running thread on `w`: its svc runs again when it is woken (or at the deadline)
pub(crate) fn block(c: &mut Caller<'_, Host>, w: Wait, deadline: Option<Instant>) {
    block_described(c, w, deadline, |h| if w == Wait::Mach { None } else { Some(describe_wait(h, w)) });
}

/// A polling handler describes its underlying wait instead of the scheduler's short retry sleep.
pub(crate) fn block_described(c: &mut Caller<'_, Host>, w: Wait, deadline: Option<Instant>,
    describe: impl FnOnce(&Host) -> Option<String>) {
    let h = c.data_mut();
    let cur = h.sys.th.cur;
    if matches!(w, Wait::Mutex(_) | Wait::UnfairLock(_) | Wait::RwLock(_)) {
        *h.sys.th.lock_waiters.entry(w).or_default() += 1;
    }
    let t = &mut h.sys.th.list[cur];
    t.status = Status::Blocked(w, deadline);
    t.woken = false;
    t.timed_out = false;
    if crate::kernel::WAITGRAPH.is_some() {
        crate::kernel::note_blocked(h.sys.task, cur, describe(h), deadline);
    }
    let pc = h.pc();
    h.set_pc(pc - 4);
    h.mem.w32(STATE + K_HALT, 1);
}

/// Capture lock ownership and worker state only when a wait begins, while its guest memory is available.
fn describe_wait(h: &Host, w: Wait) -> String {
    let owner = |index: u32| match index.checked_sub(1).and_then(|i| h.sys.th.list.get(i as usize).map(|t| (i, t))) {
        Some((i, t)) => format!("thread {i} pthread={:#x} port={:#x}", t.self_, t.port),
        None if index == 0 => String::from("none"),
        None => format!("unknown thread index {}", index - 1),
    };
    let mut description = match w {
        Wait::Mutex(a) => format!("mutex addr={a:#x} owner_at_block={} recursion={}", owner(h.mem.r32(a + 8)), h.mem.r32(a + 12)),
        Wait::Cond(a) => {
            let mut text = format!("condition addr={a:#x}");
            if let Some((mutex, recursion)) = h.sys.th.list[h.sys.th.cur].cond {
                text += &format!(" mutex={mutex:#x} mutex_owner_at_block={} saved_recursion={recursion}", owner(h.mem.r32(mutex + 8)));
            }
            text
        }
        Wait::RwLock(a) => format!("rwlock addr={a:#x} writer_at_block={} readers={}", owner(h.mem.r32(a + 8)), h.mem.r32(a + 12)),
        Wait::UnfairLock(a) => {
            let port = h.mem.r32(a) & !UNFAIR_WAITERS;
            let thread = h.sys.th.list.iter().position(|t| t.port == port);
            format!("unfair lock addr={a:#x} owner_port_at_block={port:#x} owner_thread={thread:?}")
        }
        Wait::Ulock(a) => format!("ulock addr={a:#x} value32_at_block={:#x}", h.mem.r32(a)),
        Wait::Semaphore(id) => format!("semaphore id={id:#x} count_at_block={:?}", h.sys.th.sems.get(&id)),
        Wait::Once(a) => format!("once predicate={a:#x} owner_thread={:?}", h.sys.th.once_active.get(&a)),
        Wait::Join(i) => match h.sys.th.list.get(i) {
            Some(t) => format!("join target_thread={i} pthread={:#x} port={:#x} status_at_block={:?}", t.self_, t.port, t.status),
            None => format!("join target_thread={i}"),
        },
        Wait::Sleep => String::from("sleep"),
        Wait::Signal => String::from("signal suspension"),
        Wait::Kqueue(id) => {
            let mut text = format!("kqueue/workloop id={id:#x} ({id}) workers_at_block=[");
            for (i, t) in h.sys.th.list.iter().enumerate() {
                if t.status == Status::Done { continue; }
                if let Some((argp, _)) = t.kevent_return {
                    if h.mem.r64(argp - 8) as i64 == id {
                        text += &format!(" thread {i} {:?};", t.status);
                    }
                }
            }
            text.push(']');
            text
        }
        Wait::WorkloopSync(id, ident) => format!("workloop sync id={id:#x} knote={ident:#x}"),
        Wait::Mach => String::from("Mach receive or event notification"),
    };
    let t = &h.sys.th.list[h.sys.th.cur];
    description += &format!("; pthread={:#x} port={:#x} workqueue_worker={}", t.self_, t.port, t.worker);
    if let Some((argp, _)) = t.kevent_return {
        description += &format!(" worker_kq={:#x}", h.mem.r64(argp - 8));
    }
    description
}

/// gives the core to the next runnable thread; the running one continues after its svc later
fn yield_now(c: &mut Caller<'_, Host>) {
    let h = c.data();
    h.mem.w32(STATE + K_BUDGET, 0);
    h.mem.w32(STATE + K_HALT, 1);
}

/// (woken, timed out) of the running thread's last wait, cleared
pub(crate) fn take_wake(c: &mut Caller<'_, Host>) -> (bool, bool) {
    let h = c.data_mut();
    let cur = h.sys.th.cur;
    let t = &mut h.sys.th.list[cur];
    let r = (t.woken, t.timed_out);
    t.woken = false;
    t.timed_out = false;
    r
}

fn cur(c: &Caller<'_, Host>) -> usize {
    c.data().sys.th.cur
}
fn mem(c: &Caller<'_, Host>) -> crate::mem::Mem {
    c.data().mem
}

// ---- creating threads ----------------------------------------------------------------------------------------------

/// a new runnable thread entering `pc` with x0 = arg (and x1 = arg1), returning to THREAD_EXIT_PC; returns its index
pub(crate) fn spawn(h: &mut Host, pc: u64, arg: u64, arg1: u64, worker: bool) -> usize {
    let mem = h.mem;
    // A thread still unwinding a host callback, or holding the current CPU state, cannot be restarted here.
    let idle = if worker && *WQ_REUSE {
        h.sys.th.list.iter().enumerate().find(|(i, t)| *i != h.sys.th.cur && t.worker
            && t.status == Status::Done && t.loops == 0).map(|(i, _)| i)
    } else { None };
    let id = idle.unwrap_or(h.sys.th.list.len());
    let (self_, stack_top, mut st) = if let Some(id) = idle {
        let thread = &mut h.sys.th.list[id];
        let mut state = std::mem::take(&mut thread.state);
        state.fill(0);
        (thread.self_, thread.stack_top, state)
    } else {
        let (self_, stack) = match h.sys.th.free_stacks.pop() {
            Some((s, st)) => {
                mem.bytes(s, 0x4000).fill(0);
                (s, st)
            }
            None => {
                let guard = h.sys.arena.reserve(STACK_SIZE + 2 * crate::mem::PAGE, crate::mem::PAGE - 1);
                mem.zero_map(guard, STACK_SIZE + 2 * crate::mem::PAGE);
                h.sys.arena.regions.map(guard, crate::mem::PAGE,
                    crate::mem::Region { protection: 0, share_mode: 3, ..crate::mem::Region::anonymous(30) });
                let stack = guard + crate::mem::PAGE;
                let self_ = stack + STACK_SIZE;
                h.sys.arena.regions.map(stack, STACK_SIZE + crate::mem::PAGE, crate::mem::Region::anonymous(30));
                (self_, stack)
            },
        };
        (self_, (stack + STACK_SIZE - 0x100) & !15, vec![0; STATE_SIZE])
    };
    let (tsd, errno) = (self_ + 0x1000, self_ + 0x800);
    let port = THREAD_PORT_BASE + 0x100 * id as u32;
    if idle.is_none() {
        crate::kernel::mach(h.sys.task).kernel_name(port);
        mem.w64(tsd, self_);
        mem.w64(tsd + 8, errno);
        mem.w64(tsd + 24, port as u64);
    }
    // Each callback starts with fresh registers; an existing worker keeps its pthread and thread-local caches.
    let fpcr = mem.r32(STATE + crate::vm::K_FPCR);
    let put = |st: &mut Vec<u8>, off: u64, v: u64| st[off as usize..off as usize + 8].copy_from_slice(&v.to_le_bytes());
    put(&mut st, 0, arg);
    put(&mut st, 8, arg1);
    put(&mut st, 30 * 8, THREAD_EXIT_PC);
    put(&mut st, K_SP, stack_top);
    put(&mut st, K_PC, pc);
    put(&mut st, K_TPIDRRO, tsd);
    put(&mut st, K_MONITOR, u64::MAX);
    st[crate::vm::K_FPCR as usize..crate::vm::K_FPCR as usize + 4].copy_from_slice(&fpcr.to_le_bytes());
    if let Some(id) = idle {
        let thread = &mut h.sys.th.list[id];
        thread.state = st;
        thread.status = Status::Runnable;
        thread.woken = false;
        thread.timed_out = false;
        thread.cond = None;
        thread.retval = 0;
    } else {
        h.sys.th.list.push(Thread {
            state: st, status: Status::Runnable, self_, tsd, errno, port, stack_top, stack_size: STACK_SIZE, loops: 0,
            woken: false, timed_out: false, cond: None, retval: 0, worker, kevent_return: None,
            cpu_ns: 0,
            callbacks: Vec::new(), tsd_cleanup: None,
            name: [0; 64], sched_policy: libc::SCHED_OTHER, sched_priority: 31,
        });
    }
    if h.trace {
        eprintln!("a64sim: thread {id} {} at {pc:#x} (arg {arg:#x}){}", if idle.is_some() { "reused" } else { "created" },
            if worker { ", workqueue" } else { "" });
    }
    id
}

fn by_pthread(c: &Caller<'_, Host>, p: u64) -> Option<usize> {
    // the newest: an ended thread's pthread_t page is reused for a later one
    c.data().sys.th.list.iter().rposition(|t| t.self_ == p)
}

/// pthread_create(*thread, attr, start, arg)
fn h_create(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (out, start, arg) = (x(c, 0), x(c, 2), x(c, 3));
    let id = spawn(c.data_mut(), start, arg, 0, false);
    let s = c.data().sys.th.list[id].self_;
    if out != 0 {
        mem(c).w64(out, s);
    }
    ret(c, 0);
    Ok(())
}
/// pthread_exit(value). The main thread may end too (dispatch_main does): the process goes on with its other threads
/// and exits with status 0 when the last one ends.
fn h_exit_thread(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let h = c.data_mut();
    let cur = h.sys.th.cur;
    // pthread_exit from an initializer abandons that call; another pthread_once caller may initialize again.
    while let Some(frame) = h.sys.th.list[cur].callbacks.pop() {
        if let CallbackKind::Once { predicate, .. } = frame.kind {
            h.sys.th.once_active.remove(&predicate);
            wake(h, Wait::Once(predicate), usize::MAX);
        }
    }
    finish_exit(h);
    h.mem.w32(STATE + K_HALT, 1);
    Ok(())
}
/// pthread_join(thread, *value)
fn h_join(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (p, out) = (x(c, 0), x(c, 1));
    let Some(t) = by_pthread(c, p) else {
        ret(c, libc::ESRCH as u64);
        return Ok(());
    };
    take_wake(c);
    if c.data().sys.th.list[t].status != Status::Done {
        block(c, Wait::Join(t), None);
        return Ok(());
    }
    if out != 0 {
        let rv = c.data().sys.th.list[t].retval;
        mem(c).w64(out, rv);
    }
    ret(c, 0);
    Ok(())
}
fn h_detach(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    ret(c, 0);
    Ok(())
}
fn h_self(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let s = c.data().sys.self_;
    ret(c, s);
    Ok(())
}
fn h_main_np(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let r = (cur(c) == 0) as u64;
    ret(c, r);
    Ok(())
}
fn h_main_thread_np(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let s = c.data().sys.th.list[0].self_;
    ret(c, s);
    Ok(())
}
fn h_is_threaded(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let r = (c.data().sys.th.list.len() > 1) as u64;
    ret(c, r);
    Ok(())
}
/// mach_thread_self() / pthread_mach_thread_np(thread)
pub fn h_thread_port(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let t = if c.data().sys.thunks[i as usize].name.contains("mach_thread_np") {
        by_pthread(c, x(c, 0)).unwrap_or(cur(c))
    } else {
        cur(c)
    };
    let p = c.data().sys.th.list[t].port;
    ret(c, p as u64);
    Ok(())
}

/// XNU's ARM state flavors use counts in 32-bit words, independent of the host's Rust layouts.
fn h_get_state(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (port, flavor, out, count) = (x(c, 0) as u32, x(c, 1) as u32, x(c, 2), x(c, 3));
    let Some(t) = c.data().sys.th.list.iter().position(|t| t.port == port && t.status != Status::Done) else {
        ret(c, 4);
        return Ok(());
    };
    let needed = match flavor {
        1 => 70, // arm_unified_thread_state: header + arm_thread_state64
        6 => 68, // ARM_THREAD_STATE64
        7 | 10 => 4, // ARM_EXCEPTION_STATE64 / _V2
        17 => 132, // ARM_NEON_STATE64 (16-byte struct alignment)
        _ => { ret(c, 4); return Ok(()); }
    };
    let m = mem(c);
    if out == 0 || count == 0 || m.r32(count) < needed {
        ret(c, 4);
        return Ok(());
    }
    let raw: &[u8] = if t == cur(c) { m.bytes(STATE, STATE_SIZE) } else { &c.data().sys.th.list[t].state };
    match flavor {
        1 | 6 => {
            let at = if flavor == 1 {
                m.w32(out, 6);
                m.w32(out + 4, 68);
                out + 8
            } else { out };
            m.write(at, &raw[..268]); // x0-x28, fp, lr, sp, pc, cpsr/NZCV
            m.w32(at + 268, 0);
        }
        7 | 10 => {
            m.write(out, &raw[304..312]); // fault address; no guest exception is pending
            m.w64(out + 8, 0);
        }
        17 => {
            m.write(out, &raw[crate::vm::K_Q as usize..crate::vm::K_Q as usize + 512]);
            m.write(out + 512, &raw[crate::vm::K_FPSR as usize..crate::vm::K_FPSR as usize + 4]);
            m.write(out + 516, &raw[crate::vm::K_FPCR as usize..crate::vm::K_FPCR as usize + 4]);
            m.w64(out + 520, 0);
        }
        _ => unreachable!(),
    }
    m.w32(count, needed);
    ret(c, 0);
    Ok(())
}

fn h_setkill(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    c.data_mut().sys.th.workqueue_kill = x(c, 0) != 0;
    ret(c, 0);
    Ok(())
}

fn h_policy_set(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    ret(c, 0);
    Ok(())
}
/// pthread_threadid_np(thread, *id)
fn h_threadid(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let t = if x(c, 0) == 0 { cur(c) } else { by_pthread(c, x(c, 0)).unwrap_or(cur(c)) };
    if x(c, 1) != 0 {
        mem(c).w64(x(c, 1), thread_id(t));
    }
    ret(c, 0);
    Ok(())
}

/// Darwin thread names are at most 63 bytes plus NUL, and belong to a pthread rather than the host thread.
fn h_thread_name(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let set = c.data().sys.thunks[i as usize].name.contains("setname");
    if set {
        let name = mem(c).cstr(x(c, 0));
        if name.len() >= 64 {
            ret(c, libc::ERANGE as u64);
            return Ok(());
        }
        let t = cur(c);
        let bytes = &mut c.data_mut().sys.th.list[t].name;
        bytes.fill(0);
        bytes[..name.len()].copy_from_slice(name.as_bytes());
    } else {
        let Some(t) = by_pthread(c, x(c, 0)) else {
            ret(c, libc::ESRCH as u64);
            return Ok(());
        };
        let bytes = c.data().sys.th.list[t].name;
        let len = bytes.iter().position(|&b| b == 0).unwrap_or(63) + 1;
        let capacity = x(c, 2) as usize;
        if capacity != 0 {
            let copied = (len - 1).min(capacity - 1);
            mem(c).write(x(c, 1), &bytes[..copied]);
            mem(c).write(x(c, 1) + copied as u64, &[0]);
        }
    }
    ret(c, 0);
    Ok(())
}
fn h_selfid(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let t = cur(c);
    ret(c, thread_id(t));
    Ok(())
}
fn h_yield(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    yield_now(c);
    ret(c, 0);
    Ok(())
}

// ---- pthread mutexes, condition variables, rwlocks ------------------------------------------------------------------
// pthread_mutex_t: { long sig; char opaque[56] }. Ours: +8 owner (thread index + 1), +12 recursion count, +16 type,
// +20 kInit once pthread_mutex_init ran (else the type comes from the static initializer's signature).

const MUTEX_INIT: u32 = 0x4d55_5458;
const MUTEX_NORMAL: u32 = 0;
const MUTEX_ERRORCHECK: u32 = 1;
const MUTEX_RECURSIVE: u32 = 2;

fn mutex_type(m: crate::mem::Mem, a: u64) -> u32 {
    if m.r32(a + 20) == MUTEX_INIT {
        return m.r32(a + 16);
    }
    match m.r64(a) {
        0x32AA_ABA2 => MUTEX_RECURSIVE,
        0x32AA_ABA1 => MUTEX_ERRORCHECK,
        _ => MUTEX_NORMAL,
    }
}
fn h_mutexattr(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let name = c.data().sys.thunks[i as usize].name.clone();
    let (a, m) = (x(c, 0), mem(c));
    if name.ends_with("_init") {
        m.w64(a, 0x4d54_5841);
        m.w32(a + 8, MUTEX_NORMAL);
    } else if name.ends_with("settype") {
        m.w32(a + 8, x(c, 1) as u32);
    } else if name.ends_with("gettype") && x(c, 1) != 0 {
        m.w32(x(c, 1), m.r32(a + 8));
    }
    ret(c, 0);
    Ok(())
}
fn h_mutex_init(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (a, attr, m) = (x(c, 0), x(c, 1), mem(c));
    let ty = if attr != 0 { m.r32(attr + 8) } else { MUTEX_NORMAL };
    m.w64(a, 0x4d55_5458);
    m.w64(a + 8, 0);
    m.w32(a + 16, ty);
    m.w32(a + 20, MUTEX_INIT);
    ret(c, 0);
    Ok(())
}
/// takes the mutex for the running thread: Some(errno result) when done, None when it must wait
fn mutex_try(c: &Caller<'_, Host>, a: u64) -> Option<u64> {
    let (m, me) = (mem(c), cur(c) as u32 + 1);
    let owner = m.r32(a + 8);
    if owner == 0 {
        m.w32(a + 8, me);
        m.w32(a + 12, 1);
        return Some(0);
    }
    if owner == me {
        return Some(match mutex_type(m, a) {
            MUTEX_RECURSIVE => {
                m.w32(a + 12, m.r32(a + 12) + 1);
                0
            }
            _ => libc::EDEADLK as u64,
        });
    }
    None
}
fn h_mutex_lock(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let a = x(c, 0);
    if c.data().sys.th.list[cur(c)].woken { take_wake(c); }
    match mutex_try(c, a) {
        Some(r) => ret(c, r),
        None => block(c, Wait::Mutex(a), None),
    }
    Ok(())
}
fn h_mutex_trylock(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let a = x(c, 0);
    let r = mutex_try(c, a).unwrap_or(libc::EBUSY as u64);
    ret(c, r);
    Ok(())
}
fn mutex_release(h: &mut Host, a: u64, all: bool) -> u32 {
    let m = h.mem;
    let n = m.r32(a + 12);
    if !all && n > 1 {
        m.w32(a + 12, n - 1);
        return 1;
    }
    m.w32(a + 8, 0);
    m.w32(a + 12, 0);
    wake_lock(h, Wait::Mutex(a), 1);
    n
}
fn h_mutex_unlock(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let a = x(c, 0);
    if mem(c).r32(a + 8) != cur(c) as u32 + 1 {
        ret(c, libc::EPERM as u64);
        return Ok(());
    }
    mutex_release(c.data_mut(), a, false);
    ret(c, 0);
    Ok(())
}
/// pthread_cond_wait(cond, mutex) / pthread_cond_timedwait(cond, mutex, abstime) /
/// pthread_cond_timedwait_relative_np(cond, mutex, reltime)
fn h_cond_wait(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let name = c.data().sys.thunks[i as usize].name.clone();
    let (cv, mx, ts) = (x(c, 0), x(c, 1), x(c, 2));
    let t = cur(c);
    let (woken, timed_out) = take_wake(c);
    match c.data().sys.th.list[t].cond {
        None => {
            // first entry: let go of the mutex and wait for a signal
            if mem(c).r32(mx + 8) != t as u32 + 1 {
                ret(c, libc::EPERM as u64);
                return Ok(());
            }
            let count = mutex_release(c.data_mut(), mx, true);
            c.data_mut().sys.th.list[t].cond = Some((mx, count));
            let deadline = if ts == 0 || name.ends_with("cond_wait") {
                None
            } else {
                let (s, ns) = (mem(c).r64(ts) as i64, mem(c).r64(ts + 8) as i64);
                Some(if name.contains("relative") { after(s, ns) } else { at_realtime(s, ns) })
            };
            block(c, Wait::Cond(cv), deadline);
        }
        Some((m, count)) => {
            // signalled (or timed out): take the mutex back, waiting for it if needed
            if woken || timed_out {
                c.data_mut().sys.th.list[t].timed_out = timed_out; // kept until the mutex is ours
            }
            let owner = mem(c).r32(m + 8);
            if owner != 0 && owner != t as u32 + 1 {
                let to = c.data().sys.th.list[t].timed_out;
                block(c, Wait::Mutex(m), None);
                c.data_mut().sys.th.list[t].timed_out = to;
                return Ok(());
            }
            let to = c.data().sys.th.list[t].timed_out;
            mem(c).w32(m + 8, t as u32 + 1);
            mem(c).w32(m + 12, count);
            let th = &mut c.data_mut().sys.th.list[t];
            th.cond = None;
            th.timed_out = false;
            ret(c, if to { libc::ETIMEDOUT as u64 } else { 0 });
        }
    }
    Ok(())
}
fn h_cond_signal(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let all = c.data().sys.thunks[i as usize].name.contains("broadcast");
    let cv = x(c, 0);
    wake(c.data_mut(), Wait::Cond(cv), if all { usize::MAX } else { 1 });
    ret(c, 0);
    Ok(())
}
/// pthread_rwlock_t: +8 writer (thread index + 1), +12 readers
fn h_rwlock(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let name = &c.data().sys.thunks[i as usize].name;
    let (try_, unlock, read, write) = (name.contains("try"), name.contains("unlock"),
        name.contains("rdlock"), name.contains("wrlock"));
    let (a, m, me) = (x(c, 0), mem(c), cur(c) as u32 + 1);
    let (w, r) = (m.r32(a + 8), m.r32(a + 12));
    if c.data().sys.th.list[cur(c)].woken { take_wake(c); }
    if unlock {
        if w == me { m.w32(a + 8, 0) } else if r > 0 { m.w32(a + 12, r - 1) }
        wake_lock(c.data_mut(), Wait::RwLock(a), usize::MAX);
        ret(c, 0);
    } else if read {
        if w == 0 {
            m.w32(a + 12, r + 1);
            ret(c, 0);
        } else if try_ {
            ret(c, libc::EBUSY as u64);
        } else {
            block(c, Wait::RwLock(a), None);
        }
    } else if write {
        if w == 0 && r == 0 {
            m.w32(a + 8, me);
            ret(c, 0);
        } else if try_ {
            ret(c, libc::EBUSY as u64);
        } else {
            block(c, Wait::RwLock(a), None);
        }
    } else {
        ret(c, 0); // init, destroy
    }
    Ok(())
}

// ---- os_unfair_lock (libplatform): the lock word holds the owner's thread port --------------------------------------

// Guest CAS stubs use an unmarked owner port. Mark before blocking so a guest unlock must enter the host.
// A released lock keeps the marker until an acquirer checks the remaining host waiters, even after barging.
const UNFAIR_WAITERS: u32 = 1 << 31;

fn unfair_take(h: &Host, l: u64, owner: u32) {
    let waiters = if h.sys.th.lock_waiters.contains_key(&Wait::UnfairLock(l)) { UNFAIR_WAITERS } else { 0 };
    h.mem.w32(l, owner | waiters);
}

fn unfair_release(h: &mut Host, l: u64) {
    let waiters = if h.sys.th.lock_waiters.contains_key(&Wait::UnfairLock(l)) { UNFAIR_WAITERS } else { 0 };
    h.mem.w32(l, waiters);
    wake_lock(h, Wait::UnfairLock(l), 1);
}

fn unfair_block(c: &mut Caller<'_, Host>, l: u64) {
    mem(c).w32(l, mem(c).r32(l) | UNFAIR_WAITERS);
    block(c, Wait::UnfairLock(l), None);
}

fn h_unfair_acquire(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let l = x(c, 0);
    let (m, me) = (mem(c), c.data().sys.th.list[cur(c)].port);
    let held = m.r32(l) & !UNFAIR_WAITERS;
    if c.data().sys.th.list[cur(c)].woken { take_wake(c); }
    if held == 0 {
        unfair_take(c.data(), l, me);
        ret(c, 0);
    } else if held == me {
        bail!("unfair lock at lr {:#x}: lock {l:#x} already held by this thread (deadlock)", x(c, 30));
    } else {
        unfair_block(c, l);
    }
    Ok(())
}

fn h_unfair_release(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let l = x(c, 0);
    unfair_release(c.data_mut(), l);
    ret(c, 0);
    Ok(())
}

fn h_unfair_lock(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let name = &c.data().sys.thunks[i as usize].name;
    let (recursive, unlock, trylock, assert, no_tsd) = (name.contains("recursive"), name.contains("unlock"),
        name.contains("trylock"), name.contains("assert"), name.contains("no_tsd"));
    let l = x(c, 0);
    let (m, me) = (mem(c), c.data().sys.th.list[cur(c)].port);
    let held = m.r32(l) & !UNFAIR_WAITERS;
    take_wake(c);
    if recursive {  // { os_unfair_lock lock; uint32_t count }
        let count = m.r32(l + 4);
        if unlock {
            if count > 0 {
                m.w32(l + 4, count - 1);
            } else {
                unfair_release(c.data_mut(), l);
            }
            ret(c, 1);
        } else if held == me {
            m.w32(l + 4, count + 1);
            ret(c, 1);
        } else if held == 0 {
            unfair_take(c.data(), l, me);
            ret(c, 1);
        } else if trylock {
            ret(c, 0);
        } else {
            unfair_block(c, l);
        }
    } else if unlock {
        unfair_release(c.data_mut(), l);
        ret(c, 0);
    } else if trylock {
        if held == 0 {
            unfair_take(c.data(), l, me);
        }
        ret(c, (held == 0) as u64);
    } else if assert {
        ret(c, 0);
    } else if held == 0 {
        unfair_take(c.data(), l, if no_tsd { x(c, 2) as u32 } else { me });
        ret(c, 0);
    } else if held == me {
        bail!("{} at lr {:#x}: lock {l:#x} already held by this thread (deadlock)", c.data().sys.thunks[i as usize].name, x(c, 30));
    } else {
        unfair_block(c, l);
    }
    Ok(())
}

// ---- ulock (the kernel's address wait), Mach semaphores, sleeping ----------------------------------------------------

const ULF_WAKE_ALL: u64 = 0x100;
const ULF_WAKE_THREAD: u64 = 0x200;
const ULF_NO_ERRNO: u64 = 0x0100_0000;

fn ulock_err(c: &mut Caller<'_, Host>, op: u64, e: i32) {
    if op & ULF_NO_ERRNO != 0 { ret(c, (-(e as i64)) as u64) } else { fail(c, e) }
}
/// __ulock_wait(op, addr, value, timeout_us) / __ulock_wait2(op, addr, value, timeout_ns, value2)
fn h_ulock_wait(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let two = c.data().sys.thunks[i as usize].name.contains("wait2");
    let (op, a, v, to) = (x(c, 0), x(c, 1), x(c, 2), x(c, 3));
    let (woken, timed_out) = take_wake(c);
    if timed_out {
        ulock_err(c, op, libc::ETIMEDOUT);
        return Ok(());
    }
    if woken {
        ret(c, 0);
        return Ok(());
    }
    let wide = matches!(op & 0xff, 5 | 6);
    let cur_v = if wide { mem(c).r64(a) } else { mem(c).r32(a) as u64 };
    let want = if wide { v } else { v & 0xffff_ffff };
    if cur_v != want {
        ret(c, 0);
        return Ok(());
    }
    let deadline = (to != 0).then(|| Instant::now() + if two { Duration::from_nanos(to) } else { Duration::from_micros(to) });
    block(c, Wait::Ulock(a), deadline);
    Ok(())
}
/// pthread_dependency_init_np(dep, thread, attr) / pthread_dependency_fulfill_np(dep, value) /
/// pthread_dependency_wait_np(dep) (libpthread's private one-shot handoff: CoreMotion's runloop thread publishes its
/// CFRunLoop this way). pthread_dependency_t = { u32 owner; u32 state; u64 value }; state 1 once fulfilled; a waiter
/// blocks on the state word until then and gets the value
fn h_dependency(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let name = c.data().sys.thunks[i as usize].name.clone();
    let dep = x(c, 0);
    let m = mem(c);
    if name.contains("init") {
        m.w32(dep, 0x1000 + by_pthread(c, x(c, 1)).unwrap_or(0) as u32);
        m.w32(dep + 4, 0);
        m.w64(dep + 8, 0);
    } else if name.contains("fulfill") {
        m.w64(dep + 8, x(c, 1));
        m.w32(dep + 4, 1);
        wake(c.data_mut(), Wait::Ulock(dep + 4), usize::MAX);
    } else if m.r32(dep + 4) & 1 != 0 {
        ret(c, m.r64(dep + 8));
    } else {
        block(c, Wait::Ulock(dep + 4), None);
    }
    Ok(())
}
/// __ulock_wake(op, addr, wake_value)
fn h_ulock_wake(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (op, a, who) = (x(c, 0), x(c, 1), x(c, 2));
    let n = if op & ULF_WAKE_THREAD != 0 {
        let th = &mut c.data_mut().sys.th;
        match th.list.iter_mut().enumerate().find(|(_, t)| t.port as u64 == who && matches!(t.status, Status::Blocked(Wait::Ulock(b), _) if b == a)) {
            Some((i, t)) => {
                t.status = Status::Runnable;
                t.woken = true;
                if crate::kernel::WAITGRAPH.is_some() {
                    crate::kernel::note_done(c.data().sys.task, i);
                }
                1
            }
            None => 0,
        }
    } else {
        wake(c.data_mut(), Wait::Ulock(a), if op & ULF_WAKE_ALL != 0 { usize::MAX } else { 1 })
    };
    if n == 0 { ulock_err(c, op, libc::ENOENT) } else { ret(c, 0) }
    Ok(())
}

const KERN_INVALID_ARGUMENT: u64 = 4;
const KERN_OPERATION_TIMED_OUT: u64 = 49;
const SEM_BASE: u32 = 0x5_0003;

/// semaphore_create(task, *sem, policy, value)
fn h_sem_create(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (out, v) = (x(c, 1), x(c, 3) as i32 as i64);
    let th = &mut c.data_mut().sys.th;
    let id = SEM_BASE + 0x100 * th.next_sem;
    th.next_sem += 1;
    th.sems.insert(id, v);
    mem(c).w32(out, id);
    ret(c, 0);
    Ok(())
}
fn h_sem_destroy(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let s = x(c, 1) as u32;
    c.data_mut().sys.th.sems.remove(&s);
    ret(c, 0);
    Ok(())
}
fn sem_signal(h: &mut Host, s: u32, all: bool) -> bool {
    if !h.sys.th.sems.contains_key(&s) {
        return false;
    }
    let n = wake(h, Wait::Semaphore(s), if all { usize::MAX } else { 1 });
    if n == 0 && !all {
        *h.sys.th.sems.get_mut(&s).unwrap() += 1;
    }
    true
}
/// semaphore_signal(sem) / semaphore_signal_all(sem) (and their _trap forms)
fn h_sem_signal(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let all = c.data().sys.thunks[i as usize].name.contains("_all");
    let s = x(c, 0) as u32;
    let ok = sem_signal(c.data_mut(), s, all);
    ret(c, if ok { 0 } else { KERN_INVALID_ARGUMENT });
    Ok(())
}
/// semaphore_wait(sem), semaphore_timedwait(sem, mach_timespec), semaphore_timedwait_trap(sem, sec, nsec),
/// semaphore_wait_signal(wait, signal), semaphore_timedwait_signal(wait, signal, mach_timespec)
fn h_sem_wait(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let name = c.data().sys.thunks[i as usize].name.clone();
    let s = x(c, 0) as u32;
    let (woken, timed_out) = take_wake(c);
    if woken {
        ret(c, 0);
        return Ok(());
    }
    if timed_out {
        ret(c, KERN_OPERATION_TIMED_OUT);
        return Ok(());
    }
    let signal = name.contains("_signal");
    if signal {
        let other = x(c, 1) as u32;
        sem_signal(c.data_mut(), other, false);
    }
    let Some(&v) = c.data().sys.th.sems.get(&s) else {
        ret(c, KERN_INVALID_ARGUMENT);
        return Ok(());
    };
    if v > 0 {
        *c.data_mut().sys.th.sems.get_mut(&s).unwrap() -= 1;
        ret(c, 0);
        return Ok(());
    }
    let deadline = if name.contains("timedwait") {
        let k = if signal { 2 } else { 1 };
        let (sec, nsec) = if name.ends_with("_trap") {
            (x(c, k) as u32 as i64, x(c, k + 1) as i32 as i64)
        } else {
            let ts = x(c, k); // mach_timespec_t by value: { unsigned sec; int nsec } in one register
            ((ts & 0xffff_ffff) as i64, (ts >> 32) as i32 as i64)
        };
        if sec == 0 && nsec == 0 {
            ret(c, KERN_OPERATION_TIMED_OUT);
            return Ok(());
        }
        Some(after(sec, nsec))
    } else {
        None
    };
    // the signal half must not run again when the wait is retried
    if signal {
        c.data().set_x(1, 0);
    }
    block(c, Wait::Semaphore(s), deadline);
    Ok(())
}
/// __semwait_signal(cond_sem, mutex_sem, timeout, relative, tv_sec, tv_nsec): what nanosleep sleeps in
fn h_semwait_signal(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (_, timed_out) = take_wake(c);
    if timed_out {
        fail(c, libc::ETIMEDOUT);
        return Ok(());
    }
    let (timeout, rel, sec, nsec) = (x(c, 2), x(c, 3), x(c, 4) as i64, x(c, 5) as i64);
    let deadline = if timeout == 0 { None } else if rel != 0 { Some(after(sec, nsec)) } else { Some(at_realtime(sec, nsec)) };
    block(c, Wait::Sleep, deadline);
    Ok(())
}
/// mach_wait_until(deadline in mach_absolute_time units: ns)
fn h_wait_until(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (_, timed_out) = take_wake(c);
    if timed_out {
        ret(c, 0);
        return Ok(());
    }
    let now = crate::sys::mach_now();
    let d = x(c, 0);
    if d <= now {
        ret(c, 0);
        return Ok(());
    }
    block(c, Wait::Sleep, Some(Instant::now() + Duration::from_nanos(d - now)));
    Ok(())
}

fn after(sec: i64, nsec: i64) -> Instant {
    Instant::now() + Duration::from_nanos((sec.max(0) as u64).saturating_mul(1_000_000_000).saturating_add(nsec.max(0) as u64))
}
fn at_realtime(sec: i64, nsec: i64) -> Instant {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    let want = Duration::from_secs(sec.max(0) as u64) + Duration::from_nanos(nsec.max(0) as u64);
    Instant::now() + want.saturating_sub(now)
}

// ---- the workqueue (libdispatch's threads) --------------------------------------------------------------------------
// Features: WORKQ_FEATURE_DISPATCHFUNC 0x01, FINEPRIO 0x02, MAINTENANCE 0x10, KEVENT 0x40 (kq.rs delivers the
// workqueue kqueue's events to kevent worker threads), WORKLOOP 0x80 (libdispatch's serial queues use workloops through
// kevent_id even without it; offered so that it registers its workloop function, which kq.rs runs per thread request).

const WQ_FEATURES: u64 = 0x01 | 0x02 | 0x10 | 0x40 | 0x80;

fn h_wq_supported(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    ret(c, WQ_FEATURES);
    Ok(())
}
/// _pthread_workqueue_init(func, offset, flags) / _init_with_kevent(func, kevent, offset, flags) /
/// _init_with_workloop(func, kevent, workloop, offset, flags)
fn h_wq_init(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let f = x(c, 0);
    c.data_mut().sys.th.wq_func = f;
    ret(c, 0);
    Ok(())
}
/// _pthread_workqueue_addthreads(numthreads, priority): that many worker threads, each calling func(priority)
fn h_wq_addthreads(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (n, prio) = (x(c, 0) as i32, x(c, 1));
    let f = c.data().sys.th.wq_func;
    if f == 0 {
        ret(c, libc::ENOTSUP as u64);
        return Ok(());
    }
    for _ in 0..n.max(0) {
        let id = spawn(c.data_mut(), f, prio, 0, true);
        let tsd = c.data().sys.th.list[id].tsd;
        mem(c).w64(tsd + 8 * 4, prio); // _PTHREAD_TSD_SLOT_PTHREAD_QOS_CLASS
    }
    ret(c, 0);
    Ok(())
}

// QoS classes <-> pthread_priority_t (libpthread's qos_private.h encoding)
fn thread_qos_of_class(qc: u64) -> u64 {
    match qc {
        0x21 => 6,
        0x19 => 5,
        0x15 => 4,
        0x11 => 3,
        0x09 => 2,
        0x05 => 1,
        _ => 0,
    }
}
fn class_of_thread_qos(q: u64) -> u64 {
    [0, 0x05, 0x09, 0x11, 0x15, 0x19, 0x21].get(q as usize).copied().unwrap_or(0)
}
/// _pthread_qos_class_encode(qos_class, relpri, flags) -> pthread_priority_t
fn h_qos_encode(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (q, rel, flags) = (thread_qos_of_class(x(c, 0) & 0xffff_ffff), x(c, 1) as i32, x(c, 2));
    let mut pp = flags & 0xff00_0000;
    if q != 0 {
        pp |= 1 << (8 + q - 1);
        pp |= ((rel as u8).wrapping_sub(1)) as u64;
    }
    ret(c, pp);
    Ok(())
}
/// _pthread_qos_class_decode(pp, *relpri, *flags) -> qos_class
fn h_qos_decode(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (pp, rel, fl) = (x(c, 0), x(c, 1), x(c, 2));
    let bits = (pp & 0x003f_ff00) >> 8;
    let q = if bits == 0 { 0 } else { bits.trailing_zeros() as u64 + 1 };
    if rel != 0 {
        let priority = if q == 0 { 0 } else { (pp & 0xff) as u8 as i8 as i32 + 1 };
        mem(c).w32(rel, priority as u32);
    }
    if fl != 0 {
        mem(c).w64(fl, pp & 0xff00_0000);
    }
    ret(c, class_of_thread_qos(q));
    Ok(())
}

fn h_get_qos(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let Some(t) = by_pthread(c, x(c, 0)) else {
        ret(c, libc::ESRCH as u64);
        return Ok(());
    };
    let pp = mem(c).r64(c.data().sys.th.list[t].tsd + 8 * 4);
    let bits = (pp & 0x003f_ff00) >> 8;
    let qos = if bits == 0 { 0x15 } else { class_of_thread_qos(bits.trailing_zeros() as u64 + 1) };
    if x(c, 1) != 0 { mem(c).w32(x(c, 1), qos as u32); }
    if x(c, 2) != 0 { mem(c).w32(x(c, 2), 0); }
    ret(c, 0);
    Ok(())
}

fn h_schedparam(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let Some(t) = by_pthread(c, x(c, 0)) else {
        ret(c, libc::ESRCH as u64);
        return Ok(());
    };
    let set = c.data().sys.thunks[i as usize].name.contains("setsched");
    if set {
        let policy = x(c, 1) as i32;
        let priority = mem(c).r32(x(c, 2)) as i32;
        if ![libc::SCHED_OTHER, libc::SCHED_FIFO, libc::SCHED_RR].contains(&policy) || !(0..=63).contains(&priority) {
            ret(c, libc::EINVAL as u64);
            return Ok(());
        }
        let thread = &mut c.data_mut().sys.th.list[t];
        thread.sched_policy = policy;
        thread.sched_priority = priority;
    } else {
        let thread = &c.data().sys.th.list[t];
        if x(c, 1) != 0 { mem(c).w32(x(c, 1), thread.sched_policy as u32); }
        if x(c, 2) != 0 { mem(c).w32(x(c, 2), thread.sched_priority as u32); }
    }
    ret(c, 0);
    Ok(())
}

fn h_decode_frame(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let fp = x(c, 0);
    let out = x(c, 1);
    if out != 0 { mem(c).w64(out, mem(c).r64(fp + 8)); }
    ret(c, mem(c).r64(fp));
    Ok(())
}

fn h_fixedpriority(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    ret(c, 0);
    Ok(())
}

/// the handlers of this module, by export name (without leading underscores and $ suffixes)
pub fn handler(b: &str) -> Option<Handler> {
    Some(match b {
        "pthread_create" | "pthread_create_suspended_np" | "pthread_create_from_mach_thread" => h_create,
        "pthread_exit" => h_exit_thread,
        "pthread_join" => h_join,
        "pthread_detach" => h_detach,
        "pthread_self" => h_self,
        "pthread_main_np" => h_main_np,
        "pthread_main_thread_np" => h_main_thread_np,
        "pthread_is_threaded_np" => h_is_threaded,
        "mach_thread_self" | "thread_self_trap" | "pthread_mach_thread_np" => h_thread_port,
        "thread_get_state" => h_get_state,
        "thread_policy_set" | "proc_setthread_cpupercent" => h_policy_set,
        "pthread_workqueue_setkill" => h_setkill,
        "pthread_threadid_np" => h_threadid,
        "pthread_getname_np" | "pthread_setname_np" => h_thread_name,
        "pthread_get_qos_class_np" => h_get_qos,
        "pthread_getschedparam" | "pthread_setschedparam" => h_schedparam,
        "pthread_stack_frame_decode_np" => h_decode_frame,
        "pthread_set_fixedpriority_self" => h_fixedpriority,
        "thread_selfid" => h_selfid,
        "sched_yield" | "pthread_yield_np" | "thread_switch" | "swtch_pri" | "swtch" => h_yield,
        "pthread_mutexattr_init" | "pthread_mutexattr_settype" | "pthread_mutexattr_gettype" => h_mutexattr,
        "pthread_mutex_init" => h_mutex_init,
        "pthread_mutex_lock" => h_mutex_lock,
        "pthread_mutex_trylock" => h_mutex_trylock,
        "pthread_mutex_unlock" => h_mutex_unlock,
        "pthread_cond_wait" | "pthread_cond_timedwait" | "pthread_cond_timedwait_relative_np" => h_cond_wait,
        "pthread_cond_signal" | "pthread_cond_broadcast" | "pthread_cond_signal_thread_np" => h_cond_signal,
        s if s.starts_with("pthread_rwlock_") => h_rwlock,
        "os_unfair_lock_lock" | "os_unfair_lock_lock_with_options" | "os_nospin_lock_lock" => h_unfair_acquire,
        "os_unfair_lock_unlock" | "os_nospin_lock_unlock" => h_unfair_release,
        s if s.starts_with("os_unfair_lock") || s.starts_with("os_unfair_recursive_lock") => h_unfair_lock,
        "ulock_wait" | "ulock_wait2" => h_ulock_wait,
        "ulock_wake" => h_ulock_wake,
        "pthread_dependency_init_np" | "pthread_dependency_fulfill_np" | "pthread_dependency_wait_np" => h_dependency,
        "semaphore_create" => h_sem_create,
        "semaphore_destroy" => h_sem_destroy,
        "semaphore_signal" | "semaphore_signal_trap" | "semaphore_signal_all" | "semaphore_signal_all_trap" => h_sem_signal,
        "semaphore_wait" | "semaphore_wait_trap" | "semaphore_timedwait" | "semaphore_timedwait_trap"
        | "semaphore_wait_signal" | "semaphore_wait_signal_trap" | "semaphore_timedwait_signal"
        | "semaphore_timedwait_signal_trap" => h_sem_wait,
        "semwait_signal" => h_semwait_signal,
        "mach_wait_until" => h_wait_until,
        "pthread_workqueue_supported" => h_wq_supported,
        "pthread_workqueue_init" => h_wq_init,
        "pthread_workqueue_addthreads" => h_wq_addthreads,
        "pthread_qos_class_encode" => h_qos_encode,
        "pthread_qos_class_decode" => h_qos_decode,
        _ => return None,
    })
}
