//! What the processes of one a64sim share, as XNU's kernel holds it: the Mach IPC state (mach.rs: every port, each
//! task's name space) and a doorbell per process. Every guest process runs on its own host thread (its own wasm
//! memory and guest threads, thread.rs); a message for a port another process receives on rings that process's bell,
//! and its scheduler, idle or between slices, wakes its threads waiting in mach_msg and its kqueues look again.

use crate::mach::Mach;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, LazyLock, Mutex, MutexGuard, OnceLock};
use std::time::Instant;

/// a process id; Mach spaces are per task
pub type Task = u32;

pub static PROFILE: LazyLock<bool> = LazyLock::new(|| std::env::var("A64SIM_PROFILE").is_ok_and(|v| v == "1"));

pub fn profile_once(task: Task, event: &'static str) {
    if !*PROFILE { return; }
    static SEEN: LazyLock<Mutex<HashSet<(Task, &'static str)>>> = LazyLock::new(|| Mutex::new(HashSet::new()));
    let first = SEEN.lock().unwrap().insert((task, event));
    if first {
        let wall_us = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_micros();
        eprintln!("a64sim: profile task={task} event={event} wall_us={wall_us}");
    }
}

#[derive(Default)]
pub struct Bell {
    rung: Mutex<bool>,
    cv: Condvar,
}
impl Bell {
    pub fn ring(&self) {
        *self.rung.lock().unwrap() = true;
        self.cv.notify_all();
    }
    /// rung since the last take (clears it)
    pub fn take(&self) -> bool {
        std::mem::take(&mut *self.rung.lock().unwrap())
    }
    /// waits until rung or `until` (forever: None); returns whether it was rung (and clears it)
    pub fn wait(&self, until: Option<Instant>) -> bool {
        let mut g = self.rung.lock().unwrap();
        while !*g {
            match until {
                None => g = self.cv.wait(g).unwrap(),
                Some(d) => {
                    let now = Instant::now();
                    if d <= now {
                        break;
                    }
                    g = self.cv.wait_timeout(g, d - now).unwrap().0;
                }
            }
        }
        std::mem::take(&mut *g)
    }
}

#[derive(Default)]
struct Kernel {
    mach: Mutex<Mach>,
    bells: Mutex<HashMap<Task, Arc<Bell>>>,
    procs: Mutex<HashMap<Task, Proc>>,
}

/// The executable's code-signature identity, retained after exec even if its file is unlinked.
#[derive(Debug, Default)]
pub struct CodeSignature {
    pub flags: u32,
    pub identity: Option<Vec<u8>>,
    pub team: Option<Vec<u8>>,
    pub cdhash: Option<[u8; 20]>,
    pub xml_entitlements: Option<Vec<u8>>,
    pub der_entitlements: Option<Vec<u8>>,
}

/// a process as the kernel keeps it (the zombie stays until its parent reaps it)
#[derive(Clone, Debug, Default)]
pub struct Proc {
    pub parent: Task,
    pub path: String,
    pub session: Task,
    pub pgrp: Task,
    /// Mach-O platform of the simulator task (PROC_PIDPLATFORMINFO).
    pub platform: u32,
    /// Successful image replacements, observed by EVFILT_PROC NOTE_EXEC knotes.
    pub execs: u64,
    pub spawned_at: Option<Instant>,
    pub signature: Arc<OnceLock<CodeSignature>>,
    /// wait status once it ended (exit(n): n << 8; a signal: its number)
    pub status: Option<i32>,
    pub reaped: bool,
    /// POSIX_SPAWN_START_SUSPENDED until resumed
    pub suspended: bool,
    /// a signal sent to it that it has not acted on yet
    pub signal: Option<i32>,
}

static PROCESSES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static NEXT_PID: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
/// guest processes alive (an idle one waits for messages from the others only when there are others)
pub fn processes() -> usize {
    PROCESSES.load(std::sync::atomic::Ordering::SeqCst)
}
/// a pid for a new process (after the first, which has a64sim's own)
pub fn new_pid() -> Task {
    NEXT_PID.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
}
/// registers a process (alive) under `t`
pub fn proc_add(t: Task, mut p: Proc, alive: bool) {
    p.spawned_at = Some(Instant::now());
    let _ = NEXT_PID.compare_exchange(0, t + 1, std::sync::atomic::Ordering::SeqCst, std::sync::atomic::Ordering::SeqCst);
    if alive {
        PROCESSES.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    }
    let mut ps = KERNEL.procs.lock().unwrap();
    if let Some(parent) = ps.get(&p.parent) {
        p.session = parent.session;
        p.pgrp = parent.pgrp;
        p.platform = parent.platform;
    } else {
        p.session = t;
        p.pgrp = t;
    }
    ps.insert(t, p);
}
/// Replacing an image notifies every task that may have attached a NOTE_EXEC knote.
pub fn proc_exec(t: Task, path: &str) {
    forget_task_waits(t);
    procs(|ps| ps.get_mut(&t).map(|p| { p.path = path.to_string(); p.execs += 1; p.signature = Default::default(); }));
    let bells = KERNEL.bells.lock().unwrap();
    for bell in bells.values() {
        bell.ring();
    }
}
/// the process `t` ended with wait status `status`: its parent hears of it (wait4, EVFILT_PROC)
pub fn proc_exit(t: Task, status: i32) {
    forget_task_waits(t);
    let parent = {
        let mut ps = KERNEL.procs.lock().unwrap();
        let Some(p) = ps.get_mut(&t) else { return };
        p.status = Some(status);
        p.parent
    };
    PROCESSES.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    mach(t).destroy_space(t);
    bell(parent).ring();
    // every process with an EVFILT_PROC knote may care
    let all: Vec<Task> = KERNEL.bells.lock().unwrap().keys().copied().collect();
    for o in all {
        bell(o).ring();
    }
}
/// runs `f` on the process table
pub fn procs<R>(f: impl FnOnce(&mut HashMap<Task, Proc>) -> R) -> R {
    f(&mut KERNEL.procs.lock().unwrap())
}

/// A64SIM_WAITGRAPH=<seconds>: periodically report every blocked guest thread and its last send / pending request.
pub static WAITGRAPH: LazyLock<Option<u64>> = LazyLock::new(|| std::env::var("A64SIM_WAITGRAPH").ok()?.parse().ok());

/// With wait graphs, A64SIM_IPC_COUNTS=<executable-name,...> summarizes traffic among the selected processes.
pub static IPC_COUNTS: LazyLock<Option<Vec<String>>> = LazyLock::new(|| {
    WAITGRAPH.as_ref()?;
    let names: Vec<_> = std::env::var("A64SIM_IPC_COUNTS").ok()?.split(',')
        .filter(|name| !name.is_empty()).map(str::to_owned).collect();
    (!names.is_empty()).then_some(names)
});

struct BlockedThread {
    description: String,
    deadline: Option<Instant>,
}

struct LastSend {
    msg_id: u32,
    reply_port: u32,
    description: String,
}

#[derive(Default)]
struct WaitGraph {
    waits: std::collections::BTreeMap<(Task, usize), BlockedThread>,
    sends: HashMap<(Task, usize), LastSend>,
    /// each process's latest thread snapshot (thread.rs publishes it from its scheduler): when, and per thread
    threads: HashMap<Task, (Instant, Vec<(usize, String)>)>,
}

static WAIT_STATE: LazyLock<Mutex<WaitGraph>> = LazyLock::new(Default::default);

/// The last successful send, which may request a reply independently of a combined mach_msg receive.
pub fn note_send(t: Task, thread: usize, msg_id: u32, reply_port: u32, description: String) {
    if WAITGRAPH.is_none() { return; }
    WAIT_STATE.lock().unwrap().sends.insert((t, thread), LastSend { msg_id, reply_port, description });
}

/// A dispatch thread may receive another thread's reply: match the task's reply port, not the receiving thread.
pub fn note_reply(t: Task, _thread: usize, rname: u32) {
    if WAITGRAPH.is_none() || rname == 0 { return; }
    WAIT_STATE.lock().unwrap().sends.retain(|(task, _), sent| *task != t || sent.reply_port != rname);
}

/// Record a blocking operation; the printer appends its current last send / pending request context.
pub fn note_block(t: Task, thread: usize, description: String) {
    note_blocked(t, thread, Some(description), None);
}

/// Generic Mach waits retain the more specific receive / fd / process description recorded by their handler.
pub(crate) fn note_blocked(t: Task, thread: usize, description: Option<String>, deadline: Option<Instant>) {
    if WAITGRAPH.is_none() { return; }
    let mut graph = WAIT_STATE.lock().unwrap();
    let wait = graph.waits.entry((t, thread)).or_insert_with(|| BlockedThread {
        description: String::from("Mach receive or event notification"), deadline: None,
    });
    if let Some(description) = description {
        wait.description = description;
    }
    wait.deadline = deadline;
}

/// The thread blocks receiving on `rname`.
pub fn note_wait(t: Task, thread: usize, rname: u32) {
    if WAITGRAPH.is_none() { return; }
    note_block(t, thread, format!("Mach receive on {rname:#x}"));
}

/// Waking removes the blocked entry, but an outstanding request survives until its reply arrives.
pub fn note_done(t: Task, thread: usize) {
    if WAITGRAPH.is_none() { return; }
    WAIT_STATE.lock().unwrap().waits.remove(&(t, thread));
}

pub(crate) fn note_thread_exit(t: Task, thread: usize) {
    if WAITGRAPH.is_none() { return; }
    let mut graph = WAIT_STATE.lock().unwrap();
    graph.waits.remove(&(t, thread));
    graph.sends.remove(&(t, thread));
}

/// The scheduler's view of a process's threads, so the printer can name threads that are not blocked (runnable but
/// never picked, or waiting where no note_blocked is recorded).
pub(crate) fn note_threads(t: Task, threads: Vec<(usize, String)>) {
    if WAITGRAPH.is_none() { return; }
    WAIT_STATE.lock().unwrap().threads.insert(t, (Instant::now(), threads));
}

fn forget_task_waits(t: Task) {
    if WAITGRAPH.is_none() { return; }
    let mut graph = WAIT_STATE.lock().unwrap();
    graph.waits.retain(|(task, _), _| *task != t);
    graph.sends.retain(|(task, _), _| *task != t);
    graph.threads.remove(&t);
}

/// Starts the printer when A64SIM_WAITGRAPH is set. Formatting occurs on transitions and here, never per slice.
pub fn start_waitgraph() {
    let Some(secs) = *WAITGRAPH else { return };
    std::thread::spawn(move || loop {
        std::thread::sleep(std::time::Duration::from_secs(secs.max(1)));
        let (waits, unblocked): (Vec<_>, Vec<_>) = {
            let graph = WAIT_STATE.lock().unwrap();
            let now = Instant::now();
            let waits = graph.waits.iter().map(|(&(t, th), wait)| {
                let mut description = wait.description.clone();
                match wait.deadline {
                    Some(d) => description += &format!("; deadline={d:?} remaining_ms={}", d.saturating_duration_since(now).as_millis()),
                    None => description.push_str("; deadline=none"),
                }
                if let Some(sent) = graph.sends.get(&(t, th)) {
                    let kind = if sent.reply_port == 0 { "last send" } else { "pending request (last send)" };
                    description += &format!("; {kind}: id={:#x} reply_port={:#x} {}", sent.msg_id, sent.reply_port, sent.description);
                }
                (t, th, description)
            }).collect();
            let blocked = &graph.waits;
            let unblocked = graph.threads.iter().flat_map(|(&t, (at, threads))| {
                let age = now.duration_since(*at).as_millis();
                threads.iter().filter(move |(th, _)| !blocked.contains_key(&(t, *th)))
                    .map(move |(th, s)| (t, *th, format!("{s}; snapshot {age} ms ago")))
            }).collect();
            (waits, unblocked)
        };
        let names: HashMap<Task, String> = procs(|ps| ps.iter().map(|(t, p)| (*t, p.path.rsplit('/').next().unwrap_or("").to_string())).collect());
        eprintln!("a64sim: ---- wait graph ({} blocked threads)", waits.len());
        for (t, th, w) in waits {
            eprintln!("a64sim:   pid {t} {} thread {th}: {w}", names.get(&t).map_or("?", |s| s.as_str()));
        }
        for (t, th, s) in unblocked {
            let name = names.get(&t).map_or("?", |s| s.as_str());
            if IPC_COUNTS.as_ref().is_none_or(|selected| selected.iter().any(|n| n == name)) {
                eprintln!("a64sim:   pid {t} {name} thread {th} (not blocked): {s}");
            }
        }
        for line in mach(0).queued_report() {
            eprintln!("a64sim:   queued: {line}");
        }
        if let Some(selected) = IPC_COUNTS.as_ref() {
            let traffic = mach(0).traffic_snapshot();
            for ((from, to, id), counts) in traffic {
                let (Some(sender), Some(receiver)) = (names.get(&from), names.get(&to)) else { continue; };
                if selected.contains(sender) && selected.contains(receiver) {
                    eprintln!("a64sim:   ipc: pid {from} {sender} -> pid {to} {receiver} id={id:#x} messages={} inline_bytes={} complex={}",
                        counts.messages, counts.inline_bytes, counts.complex);
                }
            }
        }
    });
}
static KERNEL: LazyLock<Kernel> = LazyLock::new(Kernel::default);

/// the bell of task `t`
pub fn bell(t: Task) -> Arc<Bell> {
    KERNEL.bells.lock().unwrap().entry(t).or_default().clone()
}

/// the Mach state with task `t`'s space current; the tasks it queued messages for are rung when it is released
pub fn mach(t: Task) -> MachGuard {
    let mut g = KERNEL.mach.lock().unwrap();
    g.enter(t);
    MachGuard(Some(g))
}

pub struct MachGuard(Option<MutexGuard<'static, Mach>>);
impl std::ops::Deref for MachGuard {
    type Target = Mach;
    fn deref(&self) -> &Mach {
        self.0.as_ref().unwrap()
    }
}
impl std::ops::DerefMut for MachGuard {
    fn deref_mut(&mut self) -> &mut Mach {
        self.0.as_mut().unwrap()
    }
}
impl Drop for MachGuard {
    fn drop(&mut self) {
        let mut g = self.0.take().unwrap();
        let rung = std::mem::take(&mut g.rung);
        drop(g);
        for t in rung {
            bell(t).ring();
        }
    }
}
