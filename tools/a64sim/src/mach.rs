//! Mach IPC (XNU osfmk/ipc) for the guest task: ports with their receive, send and send-once rights, the task's name
//! space, port sets, messages (mach_msg, mach_msg_overwrite, mach_msg2: inline data, port, OOL and OOL-ports
//! descriptors, format-0 trailers), no-senders, send-once and dead-name notifications, and the receive half of
//! EVFILT_MACHPORT (kq.rs delivers; `kevent_receive` receives straight into the event's buffer as filt_machportprocess
//! does).
//!
//! A message is kept as its bytes plus the rights it carries (taken out of the sender's names at send, "copyin");
//! receiving names them in the receiver's space ("copyout"). Rights are counted on the port as XNU does: `sends` is
//! the number of send rights (a name holding several user references counts once; rights in messages count each),
//! and the last one going away sends the no-senders notification.
//!
//! Every process's task has a space; the kernel's own ports (task, thread, host, the special ports; sys.rs names
//! them) are send rights to ports the kernel receives on (a message to them fails with MACH_SEND_INVALID_DEST),
//! and ports the host serves (`Service`) are answered at send.

use crate::kernel::Task;
use crate::mem::{Arena, Mem};
use crate::sys::{ret, x};
use crate::thread::{self, Wait};
use crate::vm::Host;
use std::collections::{BinaryHeap, HashMap, VecDeque};
use std::cmp::Reverse;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};
use wasmtime::{Caller, Result};

// dispositions (mach_msg_type_name_t)
const MOVE_RECEIVE: u32 = 16;
const MOVE_SEND: u32 = 17;
const MOVE_SEND_ONCE: u32 = 18;
const COPY_SEND: u32 = 19;
const MAKE_SEND: u32 = 20;
const MAKE_SEND_ONCE: u32 = 21;
// mach_port_right_t
const RIGHT_SEND: u32 = 0;
const RIGHT_RECEIVE: u32 = 1;
const RIGHT_SEND_ONCE: u32 = 2;
const RIGHT_PORT_SET: u32 = 3;
const RIGHT_DEAD_NAME: u32 = 4;

const KERN_SUCCESS: u64 = 0;
const KERN_INVALID_ARGUMENT: u64 = 4;
const KERN_ALREADY_IN_SET: u64 = 11;
const KERN_NOT_IN_SET: u64 = 12;
const KERN_NAME_EXISTS: u64 = 13;
const KERN_INVALID_NAME: u64 = 15;
const KERN_INVALID_RIGHT: u64 = 17;
const KERN_INVALID_VALUE: u64 = 18;

const MACH_SEND_MSG: u64 = 0x1;
const MACH_RCV_MSG: u64 = 0x2;
const MACH_RCV_LARGE: u64 = 0x4;
const MACH_RCV_LARGE_IDENTITY: u64 = 0x8;
const MACH_RCV_TIMEOUT: u64 = 0x100;
const MACH64_MSG_VECTOR: u64 = 0x1_0000_0000;

const MACH_MSG_VM_KERNEL: u32 = 0x400;
const MACH_SEND_MSG_TOO_SMALL: u32 = 0x1000_0008;
const MACH_SEND_INVALID_DEST: u32 = 0x1000_0003;
const MACH_SEND_INVALID_REPLY: u32 = 0x1000_0009;
const MACH_SEND_INVALID_RIGHT: u32 = 0x1000_000a;
const MACH_SEND_INVALID_TYPE: u32 = 0x1000_000f;
const MACH_RCV_INVALID_NAME: u32 = 0x1000_4002;
pub const MACH_RCV_TIMED_OUT: u32 = 0x1000_4003;
const MACH_RCV_PORT_CHANGED: u32 = 0x1000_4006;
pub const MACH_RCV_TOO_LARGE: u32 = 0x1000_4004;

const BITS_COMPLEX: u32 = 0x8000_0000;
const PORT_DEAD: u32 = u32::MAX;

const NOTIFY_PORT_DELETED: u32 = 0x41;
const NOTIFY_SEND_POSSIBLE: u32 = 0x42;
const NOTIFY_PORT_DESTROYED: u32 = 0x45;
const NOTIFY_NO_SENDERS: u32 = 0x46;
const NOTIFY_SEND_ONCE: u32 = 0x47;
const NOTIFY_DEAD_NAME: u32 = 0x48;

/// names of IPC rights: apart from the fixed names sys.rs and thread.rs give kernel ports and semaphores
const NAME_BASE: u32 = 0x0100_0003;

// Enable Mach message diagnostics independently of instruction/import tracing.
static TRACE_MACH: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var_os("A64SIM_MACH_TRACE").is_some());
static TRACE_DISPLAY_MIG: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| std::env::var_os("A64SIM_DISPLAY_MIG_TRACE").is_some());

/// CADisplayStateControl's display-id registration: preserve the wire data, including reply rights and audit trailer.
fn trace_display_mig(task: u32, phase: &str, bytes: &[u8]) {
    if bytes.len() >= 24 && matches!(rd32(bytes, 20), 40275 | 40375) {
        eprintln!("a64sim: display_mig task={task} phase={phase} id={} bytes={:02x?}", rd32(bytes, 20), &bytes[..bytes.len().min(128)]);
    }
}

type PortId = usize;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Right {
    Send,
    SendOnce,
    Receive,
}
/// a right in a message: None is MACH_PORT_NULL / MACH_PORT_DEAD as sent
type Carried = Option<(PortId, Right)>;

enum Desc {
    Port { off: usize, r: Carried },
    Ool { off: usize, data: Vec<u8> },
    OolPorts { off: usize, rs: Vec<Carried> },
}

struct Msg {
    /// header and body as sent (the header's names are rewritten at receive)
    bytes: Vec<u8>,
    dest: Right,
    reply: Carried,
    descs: Vec<Desc>,
    /// global send order: a port set hands out its members' messages oldest first
    order: u64,
    /// the sending task (the audit token of the trailer)
    sender: Task,
}

#[derive(Default)]
struct Port {
    alive: bool,
    destroying: bool,
    reclaimed: bool,
    q: VecDeque<Msg>,
    /// A receive right can belong to several CFRunLoop mode port sets at once.
    sets: smallvec::SmallVec<[usize; 1]>,
    /// the receive right's name in `receiver`'s space (None while it travels in a message)
    recv_name: Option<u32>,
    receiver: Task,
    sends: u32,
    sonces: u32,
    mscount: u32,
    seqno: u32,
    ctx: u64,
    qlimit: u32,
    /// no-senders notification: the send-once right it goes to
    nsreq: Option<PortId>,
    /// Per-name death requests, including unarmed send-possible requests: (task, name, send-once notify right).
    dnreqs: Vec<(Task, u32, PortId)>,
    /// a port the kernel holds the receive right of: its fixed name (task, host, thread, special ports)
    kobj: Option<u32>,
    /// A task-name port can identify another guest task without granting its control right.
    task: Option<Task>,
    /// a port the host serves (its messages are handled at send)
    service: Option<Service>,
    /// mk_timer ports: Some(0) is disarmed; otherwise an absolute mach time in nanoseconds.
    timer: Option<u64>,
    /// A memory-entry right owns its backing fd until its last send right is released.
    memory: Option<(OwnedFd, MemoryEntry)>,
    /// A notification object retains the wake port supplied at registration.
    iokit_notification: Vec<Desc>,
    /// a fileport (fileport_makeport): the host file it stands for, a send right travelling in messages
    fileport: Option<OwnedFd>,
}

/// Metadata travels with the port, so transferred send rights describe the same shared-memory range.
#[derive(Clone)]
pub struct MemoryEntry {
    pub offset: u64,
    pub object_offset: u64,
    pub size: u64,
    pub data_offset: u64,
    /// XNU's entry-list flavor (MAP_MEM_VM_COPY or MAP_MEM_VM_SHARE), rather than a single VM object.
    pub is_copy: bool,
    pub protection: u32,
    pub access: u8,
    pub name: crate::mem::ObjectName,
}

/// ports the host serves in place of a process
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Service {
    /// CoreSimulator's side of launchd_sim's bootstrap (x86Sim host/simhost): MIG 708 hands out the receive right of
    /// the port launchd_sim serves the device's domain on
    SimHost,
    /// Receives launchd_sim's MIG 800 acknowledgement of the host's bootstrap-done request.
    SimHostReply,
    Iokit(crate::iokit::Object),
}

#[derive(Default, Clone, Copy)]
struct Entry {
    port: Option<PortId>,
    set: Option<usize>,
    recv: bool,
    send: u32,
    sonce: bool,
    dead: u32,
}
impl Entry {
    fn empty(&self) -> bool {
        !self.recv && self.send == 0 && !self.sonce && self.dead == 0 && self.set.is_none()
    }
}

/// a task's names
#[derive(Default)]
struct Space {
    names: HashMap<u32, Entry>,
    by_port: HashMap<PortId, u32>,
    next_name: u32,
}

#[derive(Clone, Copy, Default)]
pub struct MessageTraffic {
    pub messages: u64,
    pub inline_bytes: u64,
    pub complex: u64,
}

/// The kernel's IPC state, shared by every process (kernel.rs locks it). `names`, `by_port` and `next_name` are the
/// space of the task that holds the lock (`cur`); the other tasks' spaces wait in `spaces`.
#[derive(Default)]
pub struct Mach {
    ports: Vec<Port>,
    free_ports: Vec<PortId>,
    /// port sets: their member ports (None: destroyed)
    sets: Vec<Option<Vec<PortId>>>,
    names: HashMap<u32, Entry>,
    /// the name holding the receive or send rights of a port
    by_port: HashMap<PortId, u32>,
    next_name: u32,
    cur: Task,
    spaces: HashMap<Task, Space>,
    /// XNU itk_registered: kernel-held send rights, inherited at task creation and kept across exec.
    registered: HashMap<Task, [Carried; 3]>,
    order: u64,
    // (the threads' MIG and special reply ports live in their TSD, as libsyscall keeps them: see the reply ports)
    /// a blocked receive's deadline, kept across its wakeups
    deadlines: HashMap<(Task, usize), Instant>,
    receiving: HashMap<(Task, usize), u32>,
    /// tasks with a new message on one of their ports since the lock was taken (kernel.rs rings their bells)
    pub rung: Vec<Task>,
    pub sent: u64,
    /// Guest sends by sender, receiving task and message ID, enabled only with wait-graph IPC counts.
    traffic: HashMap<(Task, Task, u32), MessageTraffic>,
    /// launchd_sim's service port (CoreSimulator keeps a send right to it)
    sim_service: Option<PortId>,
    pub iokit: crate::iokit::Registry,
    iokit_ports: [Option<PortId>; 5],
    /// Only armed timers, ordered by deadline within each task; cancelled timers leave no stale entries.
    timers: HashMap<Task, BinaryHeap<Reverse<(u64, PortId)>>>,
    /// XNU's one task-name port per task: every task_name_for_pid of a task names the same port, so clients that
    /// obtain it separately (CoreAnimation's context owner, a HID event-system connection) compare equal
    task_names: HashMap<Task, PortId>,
}

// ---- the name space ------------------------------------------------------------------------------------------------

impl Mach {
    /// makes `t`'s space the current one
    pub fn enter(&mut self, t: Task) {
        if t == self.cur {
            return;
        }
        let mine = Space { names: std::mem::take(&mut self.names), by_port: std::mem::take(&mut self.by_port), next_name: self.next_name };
        self.spaces.insert(self.cur, mine);
        let s = self.spaces.remove(&t).unwrap_or_default();
        self.names = s.names;
        self.by_port = s.by_port;
        self.next_name = s.next_name;
        self.cur = t;
    }
    /// task `t` ended: its send and send-once rights are released and its receive rights destroyed (no-senders
    /// and dead-name notifications go out), and its names go away
    pub fn destroy_space(&mut self, t: Task) {
        self.enter(t);
        if let Some(ports) = self.registered.remove(&t) {
            for r in ports {
                self.drop_carried(r);
            }
        }
        let entries: Vec<(u32, Entry)> = self.names.iter().map(|(n, e)| (*n, *e)).collect();
        let mut receive = Vec::new();
        for (n, e) in entries {
            let Some(p) = e.port else { continue };
            if e.recv {
                receive.push(p);
            }
            if self.ports[p].kobj.is_some() && self.ports[p].service.is_none() {
                continue;
            }
            if e.send > 0 || e.sonce {
                let mut e2 = e;
                e2.send = 0;
                e2.sonce = false;
                self.put(n, e2);
                if e.send > 0 {
                    self.release_send(p);
                }
                if e.sonce {
                    self.release_sonce(p);
                }
            }
        }
        for p in receive {
            self.destroy_port(p);
        }
        self.names.clear();
        self.by_port.clear();
        self.timers.remove(&t);
        if let Some(p) = self.task_names.remove(&t) {
            self.destroy_port(p);
        }
    }
    /// a new port served by the host
    pub fn service_port(&mut self, s: Service) -> u32 {
        let p = self.new_port();
        self.ports[p].service = Some(s);
        self.ports[p].sends = 1;
        let n = self.new_name();
        self.names.insert(n, Entry { port: Some(p), send: 1, ..Entry::default() });
        self.by_port.insert(p, n);
        n
    }
    fn iokit_right(&mut self, object: crate::iokit::Object) -> Carried {
        use crate::iokit::Object;
        let index = match object { Object::Master => Some(0), Object::Node(n) => Some(n.index()), _ => None };
        let p = if let Some(p) = index.and_then(|i| self.iokit_ports[i]) { p } else {
            let p = self.new_port();
            self.ports[p].kobj = Some(0);
            self.ports[p].service = Some(Service::Iokit(object));
            if let Some(i) = index { self.iokit_ports[i] = Some(p); }
            p
        };
        self.ports[p].sends += 1;
        Some((p, Right::Send))
    }
    pub fn iokit_master(&mut self) -> u32 {
        let right = self.iokit_right(crate::iokit::Object::Master);
        self.copyout(right)
    }
    /// fileport_makeport: a new port standing for host file `fd` (its own duplicate), a send right in the current
    /// space
    pub fn fileport(&mut self, fd: OwnedFd) -> u32 {
        let p = self.new_port();
        self.ports[p].fileport = Some(fd);
        self.ports[p].kobj = Some(0);
        self.ports[p].sends = 1;
        let n = self.new_name();
        self.names.insert(n, Entry { port: Some(p), send: 1, ..Entry::default() });
        self.by_port.insert(p, n);
        n
    }
    /// the host file of the fileport `name` names in the current space (a duplicate the caller owns)
    pub fn fileport_fd(&self, name: u32) -> Option<OwnedFd> {
        let p = self.entry(name)?.port?;
        self.ports[p].fileport.as_ref()?.try_clone().ok()
    }
    /// a send right to the port `from` names in task `from_task`'s space, at `name` in the current space (a
    /// special port a new process inherits)
    pub fn inherit_send(&mut self, from_task: Task, from: u32, name: u32) -> bool {
        let me = self.cur;
        self.enter(from_task);
        let p = self.entry(from).and_then(|e| e.port);
        self.enter(me);
        let Some(p) = p else { return false };
        self.ports[p].sends += 1;
        self.names.insert(name, Entry { port: Some(p), send: 1, ..Entry::default() });
        self.by_port.insert(p, name);
        true
    }
    /// A child gets its own kernel-held send rights, independent of the parent's later registrations.
    pub fn inherit_registered(&mut self, parent: Task, child: Task) {
        let ports = self.registered.get(&parent).copied().unwrap_or([None; 3]);
        for (p, _) in ports.iter().flatten() {
            self.ports[*p].sends += 1;
        }
        self.registered.insert(child, ports);
    }
    /// The task a task-name right identifies (task_self's fixed port identifies the current task).
    pub fn task_for_name(&self, name: u32) -> Option<Task> {
        let p = self.entry(name)?.port?;
        self.ports[p].task.or_else(|| (self.ports[p].kobj == Some(crate::sys::TASK_PORT as u32)).then_some(self.cur))
    }
    /// A Mach API returning a send right adds a user reference even when its name coalesces with an existing one.
    pub fn copy_send_name(&mut self, name: u32) -> Option<u32> {
        let right = self.copyin(name, COPY_SEND).ok()?;
        Some(self.copyout(right))
    }
    /// Takes ownership of the backing fd; the resulting send right can travel through ordinary IPC descriptors.
    pub fn memory_entry_port(&mut self, fd: i32, entry: MemoryEntry) -> u32 {
        let p = self.new_port();
        self.ports[p].memory = Some((unsafe { OwnedFd::from_raw_fd(fd) }, entry));
        self.ports[p].sends = 1;
        self.copyout(Some((p, Right::Send)))
    }
    /// The caller owns the duplicate, so mappings remain safe after releasing the Mach lock.
    pub fn memory_entry(&self, name: u32) -> Option<(OwnedFd, MemoryEntry)> {
        let entry = self.entry(name)?;
        if entry.send == 0 { return None; }
        let (fd, info) = self.ports[entry.port?].memory.as_ref()?;
        let copy = unsafe { libc::dup(fd.as_raw_fd()) };
        (copy >= 0).then(|| (unsafe { OwnedFd::from_raw_fd(copy) }, info.clone()))
    }
    /// MAP_MEM_ONLY changes an object's cache access without creating another memory-entry right.
    pub fn memory_entry_cache(&mut self, name: u32, access: u8) -> u64 {
        let Some(e) = self.entry(name).filter(|e| e.send != 0) else { return 4; };
        let Some((_, info)) = e.port.and_then(|p| self.ports[p].memory.as_mut()) else { return 4; };
        if info.is_copy { return 4; }
        if access != info.access && info.protection & 2 == 0 { return 17; }
        if access != 0 { info.access = access; }
        0
    }
    fn new_name(&mut self) -> u32 {
        loop {
            let n = NAME_BASE.wrapping_add(self.next_name.wrapping_mul(0x100));
            self.next_name = self.next_name.wrapping_add(1);
            if !self.names.contains_key(&n) && n != PORT_DEAD {
                return n;
            }
        }
    }
    fn new_port(&mut self) -> PortId {
        let port = Port { alive: true, qlimit: 5, ..Port::default() };
        if let Some(p) = self.free_ports.pop() {
            self.ports[p] = port;
            p
        } else {
            self.ports.push(port);
            self.ports.len() - 1
        }
    }
    /// a kernel port: a send right at its fixed name (sys.rs / thread.rs give the names); the kernel never lets the
    /// task drop it
    pub fn kernel_name(&mut self, name: u32) {
        if self.names.contains_key(&name) {
            return;
        }
        let p = self.new_port();
        self.ports[p].kobj = Some(name);
        self.ports[p].sends = 1;
        self.names.insert(name, Entry { port: Some(p), send: 1, ..Entry::default() });
        self.by_port.insert(p, name);
    }
    /// a new receive right, named `name` (or a fresh name)
    fn alloc_receive(&mut self, name: Option<u32>) -> u32 {
        let p = self.new_port();
        let n = name.unwrap_or_else(|| self.new_name());
        self.names.insert(n, Entry { port: Some(p), recv: true, ..Entry::default() });
        self.by_port.insert(p, n);
        self.ports[p].recv_name = Some(n);
        self.ports[p].receiver = self.cur;
        n
    }
    fn entry(&self, name: u32) -> Option<Entry> {
        self.names.get(&name).copied()
    }
    fn put(&mut self, name: u32, e: Entry) {
        if e.empty() {
            self.names.remove(&name);
            if let Some(p) = e.port {
                if self.by_port.get(&p) == Some(&name) {
                    self.by_port.remove(&p);
                }
                if let Some(i) = self.ports[p].dnreqs.iter().position(|&(task, n, _)| task == self.cur && n == name) {
                    let notify = self.ports[p].dnreqs.remove(i).2;
                    let mut body = ndr();
                    body.extend_from_slice(&name.to_le_bytes());
                    self.notify(notify, NOTIFY_PORT_DELETED, &body);
                }
            }
        } else {
            self.names.insert(name, e);
        }
    }

    /// takes the right `disp` names out of the space for a message (ipc_object_copyin); Ok(None) for MACH_PORT_NULL
    /// and MACH_PORT_DEAD
    fn copyin(&mut self, name: u32, disp: u32) -> std::result::Result<Carried, ()> {
        if name == 0 || name == PORT_DEAD {
            return Ok(None);
        }
        let mut e = self.entry(name).ok_or(())?;
        if e.dead > 0 && e.port.is_none() {
            // a dead name: sent as MACH_PORT_DEAD (MOVE_* consume a user reference)
            if disp == MOVE_SEND || disp == MOVE_SEND_ONCE {
                e.dead -= 1;
                self.put(name, e);
            }
            return if matches!(disp, MOVE_SEND | MOVE_SEND_ONCE | COPY_SEND) { Ok(None) } else { Err(()) };
        }
        let p = e.port.ok_or(())?;
        let r = match disp {
            MOVE_RECEIVE if e.recv => {
                e.recv = false;
                self.ports[p].recv_name = None;
                self.leave_sets(p);
                Right::Receive
            }
            COPY_SEND if e.send > 0 => {
                self.ports[p].sends += 1;
                Right::Send
            }
            MOVE_SEND if e.send > 0 && self.ports[p].kobj.is_some() && self.ports[p].service.is_none() => {
                self.ports[p].sends += 1;
                Right::Send
            }
            MOVE_SEND if e.send > 0 => {
                e.send -= 1;
                if e.send > 0 {
                    self.ports[p].sends += 1; // the name keeps its right too
                }
                Right::Send
            }
            MAKE_SEND if e.recv => {
                self.ports[p].sends += 1;
                self.ports[p].mscount += 1;
                Right::Send
            }
            MAKE_SEND_ONCE if e.recv => {
                self.ports[p].sonces += 1;
                Right::SendOnce
            }
            MOVE_SEND_ONCE if e.sonce => {
                e.sonce = false;
                Right::SendOnce
            }
            _ => return Err(()),
        };
        self.put(name, e);
        Ok(Some((p, r)))
    }

    /// names a right from a message in the space (ipc_object_copyout); MACH_PORT_DEAD for a dead port's send rights
    fn copyout(&mut self, r: Carried) -> u32 {
        let Some((p, r)) = r else { return 0 };
        match r {
            Right::Receive => {
                let n = match self.by_port.get(&p) {
                    Some(&n) => n,
                    None => self.new_name(),
                };
                let mut e = self.entry(n).unwrap_or(Entry { port: Some(p), ..Entry::default() });
                e.recv = true;
                self.names.insert(n, e);
                self.by_port.insert(p, n);
                self.ports[p].recv_name = Some(n);
                self.timer_receiver(p, self.cur);
                n
            }
            _ if !self.ports[p].alive => {
                // a right to a dead port arrives as MACH_PORT_DEAD; the right goes away
                self.drop_carried(Some((p, r)));
                PORT_DEAD
            }
            Right::Send => match self.by_port.get(&p).copied() {
                Some(n) => {
                    let mut e = self.entry(n).unwrap();
                    if e.send > 0 {
                        self.ports[p].sends -= 1; // merged into the name's right
                    }
                    e.send += 1;
                    self.names.insert(n, e);
                    n
                }
                None => {
                    let n = self.new_name();
                    self.names.insert(n, Entry { port: Some(p), send: 1, ..Entry::default() });
                    self.by_port.insert(p, n);
                    n
                }
            },
            Right::SendOnce => {
                let n = self.new_name();
                self.names.insert(n, Entry { port: Some(p), sonce: true, ..Entry::default() });
                n
            }
        }
    }

    // ---- rights going away -----------------------------------------------------------------------------------

    /// a right carried in a message that is destroyed instead of received
    fn drop_carried(&mut self, r: Carried) {
        match r {
            Some((p, Right::Send)) => self.release_send(p),
            Some((p, Right::SendOnce)) => self.release_sonce(p),
            Some((p, Right::Receive)) => self.destroy_port(p),
            None => {}
        }
    }
    fn release_send(&mut self, p: PortId) {
        let port = &mut self.ports[p];
        port.sends = port.sends.saturating_sub(1);
        if port.sends == 0 && port.alive && (port.memory.is_some() || port.fileport.is_some() || matches!(port.service,
            Some(Service::Iokit(crate::iokit::Object::Iterator { .. } | crate::iokit::Object::Notification { .. }
                | crate::iokit::Object::Connection { .. })))) {
            self.destroy_port(p);
            return;
        }
        if port.sends == 0 && port.alive {
            if let Some(nt) = port.nsreq.take() {
                let ms = port.mscount;
                let mut body = ndr();
                body.extend_from_slice(&ms.to_le_bytes());
                self.notify(nt, NOTIFY_NO_SENDERS, &body);
            }
        }
        self.reclaim_port(p);
    }
    /// a send-once right destroyed unused: the send-once notification goes to its port
    fn release_sonce(&mut self, p: PortId) {
        self.ports[p].sonces = self.ports[p].sonces.saturating_sub(1);
        if self.ports[p].alive {
            self.enqueue(p, header(NOTIFY_SEND_ONCE, 0, &[]), Right::SendOnce, None, Vec::new());
            self.ports[p].sonces += 1; // enqueue's dest right is consumed at receive
        }
        self.reclaim_port(p);
    }
    /// a notification message to a send-once right (consumed)
    fn notify(&mut self, to: PortId, id: u32, body: &[u8]) {
        if self.ports[to].alive {
            self.enqueue(to, header(id, 0, body), Right::SendOnce, None, Vec::new());
        } else {
            self.ports[to].sonces = self.ports[to].sonces.saturating_sub(1);
            self.reclaim_port(to);
        }
    }
    /// A dead object may still have rights in messages; their final release makes its slot reusable.
    fn reclaim_port(&mut self, p: PortId) {
        let port = &self.ports[p];
        if port.alive || port.destroying || port.reclaimed || port.sends != 0 || port.sonces != 0 || !port.q.is_empty()
            || self.sim_service == Some(p) || self.iokit_ports.contains(&Some(p)) {
            return;
        }
        self.ports[p] = Port { reclaimed: true, ..Port::default() };
        self.free_ports.push(p);
    }
    /// Spending a message's destination right does not generate a send-once notification.
    fn consume_dest(&mut self, p: PortId, right: Right) {
        match right {
            Right::Send => self.release_send(p),
            Right::SendOnce => {
                self.ports[p].sonces = self.ports[p].sonces.saturating_sub(1);
                self.reclaim_port(p);
            }
            Right::Receive => unreachable!(),
        }
    }
    fn leave_sets(&mut self, p: PortId) {
        for s in self.ports[p].sets.drain(..) {
            if let Some(Some(m)) = self.sets.get_mut(s) {
                m.retain(|&q| q != p);
            }
        }
    }
    /// the receive right is destroyed: queued messages are destroyed, send rights become dead names (dead-name
    /// notifications), a pending no-senders request is dropped
    fn destroy_port(&mut self, p: PortId) {
        if !self.ports[p].alive {
            return;
        }
        if self.ports[p].timer.is_some() { self.set_timer(p, 0); }
        self.ports[p].alive = false;
        self.ports[p].destroying = true;
        self.leave_sets(p);
        if self.ports[p].recv_name.take().is_some() && !self.rung.contains(&self.ports[p].receiver) {
            self.rung.push(self.ports[p].receiver);
        }
        let q = std::mem::take(&mut self.ports[p].q);
        for m in q {
            self.consume_dest(p, m.dest);
            self.destroy_msg(m);
        }
        if let Some(nt) = self.ports[p].nsreq.take() {
            self.release_sonce(nt);
        }
        // names holding send / send-once rights to it are dead names now, in every space
        let (mut sends, mut sonces) = (0, 0);
        let mut revoke = |names: &mut HashMap<u32, Entry>, by_port: &mut HashMap<PortId, u32>| {
            names.retain(|_, e| {
                if e.port == Some(p) {
                    sends += u32::from(e.send != 0);
                    sonces += u32::from(e.sonce);
                    e.dead += e.send + u32::from(e.sonce);
                    e.recv = false;
                    e.send = 0;
                    e.sonce = false;
                    e.port = None;
                }
                !e.empty()
            });
            by_port.remove(&p);
        };
        revoke(&mut self.names, &mut self.by_port);
        for space in self.spaces.values_mut() {
            revoke(&mut space.names, &mut space.by_port);
        }
        self.ports[p].sends = self.ports[p].sends.saturating_sub(sends);
        self.ports[p].sonces = self.ports[p].sonces.saturating_sub(sonces);
        for (_, name, nt) in std::mem::take(&mut self.ports[p].dnreqs) {
            let mut body = ndr();
            body.extend_from_slice(&name.to_le_bytes());
            self.notify(nt, NOTIFY_DEAD_NAME, &body);
        }
        let descs = std::mem::take(&mut self.ports[p].iokit_notification);
        self.destroy_msg(Msg { bytes: Vec::new(), dest: Right::Send, reply: None, descs, order: 0, sender: 0 });
        self.ports[p].destroying = false;
        self.reclaim_port(p);
    }
    fn destroy_msg(&mut self, m: Msg) {
        self.drop_carried(m.reply);
        for d in m.descs {
            match d {
                Desc::Port { r, .. } => self.drop_carried(r),
                Desc::OolPorts { rs, .. } => rs.into_iter().for_each(|r| self.drop_carried(r)),
                Desc::Ool { .. } => {}
            }
        }
    }

    // ---- queues --------------------------------------------------------------------------------------------

    fn enqueue(&mut self, p: PortId, bytes: Vec<u8>, dest: Right, reply: Carried, descs: Vec<Desc>) {
        if !self.ports[p].alive {
            self.consume_dest(p, dest);
            self.destroy_msg(Msg { bytes, dest, reply, descs, order: 0, sender: self.cur });
            return;
        }
        self.order += 1;
        self.sent += 1;
        let m = Msg { bytes, dest, reply, descs, order: self.order, sender: self.cur };
        self.ports[p].q.push_back(m);
        if self.ports[p].recv_name.is_some() {
            let t = self.ports[p].receiver;
            if !self.rung.contains(&t) {
                self.rung.push(t);
            }
        }
    }
    /// the port a receive on `name` takes its next message from: Err(()) for an invalid name, Ok(None) when empty
    fn source(&self, name: u32) -> std::result::Result<Option<PortId>, ()> {
        let e = self.entry(name).ok_or(())?;
        if let Some(s) = e.set {
            let m = self.sets.get(s).and_then(|m| m.as_ref()).ok_or(())?;
            return Ok(m.iter().copied().filter(|&p| !self.ports[p].q.is_empty()).min_by_key(|&p| self.ports[p].q[0].order));
        }
        match e.port {
            Some(p) if e.recv => Ok((!self.ports[p].q.is_empty()).then_some(p)),
            _ => Err(()),
        }
    }
    /// a message is waiting on the port or port set `name` (EVFILT_MACHPORT)
    pub fn has_message(&self, name: u32) -> bool {
        matches!(self.source(name), Ok(Some(_)))
    }
    /// a name's rights in the current space, for traces
    pub fn describe(&self, name: u32) -> String {
        match self.entry(name) {
            None => "(no such name)".into(),
            Some(e) => format!("(recv {} send {} sonce {} dead {} port {:?}{})", e.recv, e.send, e.sonce, e.dead, e.port,
                               e.port.map_or(String::new(), |p| {
                                   let port = &self.ports[p];
                                   let rcv = if port.recv_name.is_some() {
                                       format!(" receiver pid {}", port.receiver)
                                   } else if port.service.is_some() {
                                       " host service".into()
                                   } else if port.kobj.is_some() {
                                       " kernel".into()
                                   } else {
                                       // which queued message carries the receive right, and who would receive that
                                       let held = self.ports.iter().enumerate().find_map(|(q, qp)| {
                                           qp.q.iter().find(|m| m.reply == Some((p, Right::Receive)) || m.descs.iter().any(|d| match d {
                                               Desc::Port { r, .. } => *r == Some((p, Right::Receive)),
                                               Desc::OolPorts { rs, .. } => rs.contains(&Some((p, Right::Receive))),
                                               Desc::Ool { .. } => false,
                                           })).map(|m| (q, m.bytes.get(20..24).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap()))))
                                       });
                                       match held {
                                           Some((q, id)) => format!(" in transit in msg id {id:#x} queued on port {q} (receiver pid {}, recv {:?})",
                                                                    self.ports[q].receiver, self.ports[q].recv_name),
                                           None => " in transit (no queued message holds it)".into(),
                                       }
                                   };
                                   format!(" alive {}{rcv}", port.alive)
                               })),
        }
    }
    pub fn port_counts(&self) -> (usize, usize, usize) {
        (self.ports.iter().filter(|p| p.alive).count(), self.ports.len(), self.free_ports.len())
    }
    /// every port with messages waiting: who would receive them (A64SIM_WAITGRAPH)
    pub fn queued_report(&self) -> Vec<String> {
        let (live, slots, free) = self.port_counts();
        std::iter::once(format!("ports live={live} slots={slots} free={free} retained_dead={}", slots - live - free))
            .chain(self.ports.iter().enumerate().filter(|(_, p)| !p.q.is_empty()).map(|(i, p)| {
            let ids: Vec<String> = p.q.iter().take(6).map(|m| {
                format!("{:#x}(from pid {})", m.bytes.get(20..24).map_or(0, |b| u32::from_le_bytes(b.try_into().unwrap())), m.sender)
            }).collect();
            let owner = if let Some(name) = p.recv_name { format!("receiver pid {} name {name:#x}", p.receiver) } else { "no receiver (in transit or dead)".into() };
            format!("port {i} {owner} sets {:?}: {} messages, ids {}", p.sets, p.q.len(), ids.join(" "))
        })).collect()
    }
    pub fn traffic_snapshot(&self) -> Vec<((Task, Task, u32), MessageTraffic)> {
        let mut rows: Vec<_> = self.traffic.iter().map(|(key, counts)| (*key, *counts)).collect();
        rows.sort_unstable_by_key(|(key, _)| *key);
        rows
    }
    fn remove_timer(&mut self, p: PortId) {
        if self.ports[p].timer.is_some_and(|at| at != 0) {
            if let Some(heap) = self.timers.get_mut(&self.ports[p].receiver) {
                heap.retain(|Reverse((_, port))| *port != p);
            }
        }
    }
    fn set_timer(&mut self, p: PortId, at: u64) {
        self.remove_timer(p);
        self.ports[p].timer = Some(at);
        if at != 0 {
            self.timers.entry(self.ports[p].receiver).or_default().push(Reverse((at, p)));
        }
    }
    fn timer_receiver(&mut self, p: PortId, owner: Task) {
        if self.ports[p].receiver == owner { return; }
        self.remove_timer(p);
        self.ports[p].receiver = owner;
        if let Some(at) = self.ports[p].timer.filter(|&at| at != 0) {
            self.timers.entry(owner).or_default().push(Reverse((at, p)));
        }
    }
    /// Expired Mach timers enqueue the kernel's 48-byte mk_timer_expire_msg, including when in a port set.
    pub fn pump_timers(&mut self) {
        let now = crate::sys::mach_now();
        while let Some(Reverse((at, p))) = self.timers.get_mut(&self.cur).and_then(|heap| {
            if heap.peek().is_some_and(|Reverse((at, _))| *at <= now) { heap.pop() } else { None }
        }) {
            let port = &mut self.ports[p];
            if port.alive && port.receiver == self.cur && port.timer == Some(at) {
                port.timer = Some(0);
                port.sends += 1;
                let mut msg = header(0, 0, &[0; 24]);
                wr32(&mut msg, 0, MOVE_SEND);
                self.enqueue(p, msg, Right::Send, None, Vec::new());
            }
        }
    }
    pub fn next_timer_deadline(&self) -> Option<Instant> {
        let Reverse((at, _)) = self.timers.get(&self.cur)?.peek()?;
        let at = *at;
        Some(Instant::now() + Duration::from_nanos(at.saturating_sub(crate::sys::mach_now())))
    }
}

const NDR_RECORD: [u8; 8] = [0, 0, 0, 0, 1, 0, 0, 0];
fn ndr() -> Vec<u8> {
    NDR_RECORD.to_vec()
}
/// a kernel-made message: header (dest send-once, no reply) and body; the names are filled at receive
fn header(id: u32, bits_other: u32, body: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(24 + body.len());
    b.extend_from_slice(&(MOVE_SEND_ONCE | bits_other).to_le_bytes());
    b.extend_from_slice(&((24 + body.len()) as u32).to_le_bytes());
    b.extend_from_slice(&[0; 12]);
    b.extend_from_slice(&id.to_le_bytes());
    b.extend_from_slice(body);
    b
}

// ---- send ----------------------------------------------------------------------------------------------------------

fn rd32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes(b[o..o + 4].try_into().unwrap())
}
fn wr32(b: &mut [u8], o: usize, v: u32) {
    b[o..o + 4].copy_from_slice(&v.to_le_bytes());
}

/// sends a message: `bytes` is header + body (the header as the caller gave it)
fn send(mach: &mut Mach, mem: Mem, bytes: Vec<u8>) -> u32 {
    if bytes.len() < 24 || bytes.len() % 4 != 0 {
        return MACH_SEND_MSG_TOO_SMALL;
    }
    let bits = rd32(&bytes, 0);
    let (remote, local) = (rd32(&bytes, 8), rd32(&bytes, 12));
    let (rdisp, ldisp) = (bits & 0x1f, (bits >> 8) & 0x1f);
    // the destination: a live port; a kernel port's messages go to the host
    let dest = match mach.entry(remote) {
        Some(e) if e.port.map_or(false, |p| mach.ports[p].alive) => match mach.copyin(remote, rdisp) {
            Ok(Some((p, r))) if r != Right::Receive => (p, r),
            Ok(Some(r)) => {
                mach.drop_carried(Some(r));
                return MACH_SEND_INVALID_DEST;
            }
            _ => return MACH_SEND_INVALID_DEST,
        },
        _ => return MACH_SEND_INVALID_DEST,
    };
    if (mach.ports[dest.0].kobj.is_some() && mach.ports[dest.0].service.is_none()) || mach.ports[dest.0].memory.is_some() {
        mach.drop_carried(Some(dest));
        return MACH_SEND_INVALID_DEST;
    }
    let reply = if local != 0 && ldisp != 0 {
        match mach.copyin(local, ldisp) {
            Ok(r) => r,
            Err(()) => {
                mach.drop_carried(Some(dest));
                return MACH_SEND_INVALID_REPLY;
            }
        }
    } else {
        None
    };
    let mut descs = Vec::new();
    if bits & BITS_COMPLEX != 0 && bytes.len() >= 28 {
        let n = rd32(&bytes, 24) as usize;
        let mut off = 28;
        let mut bad = 0;
        let mut physical_bytes = 0;
        for _ in 0..n {
            if off + 12 > bytes.len() {
                bad = MACH_SEND_MSG_TOO_SMALL;
                break;
            }
            let (ty, disp) = (bytes[off + 11] as u32, bytes[off + 10] as u32);
            match ty {
                0 => {
                    match mach.copyin(rd32(&bytes, off), disp) {
                        Ok(r) => descs.push(Desc::Port { off, r }),
                        Err(()) => bad = MACH_SEND_INVALID_RIGHT,
                    }
                    off += 12;
                }
                1 | 3 => {
                    let (a, size) = (u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap()), rd32(&bytes, off + 12));
                    // ipc_kmsg_copyin_body reserves one 8 MiB IPC copy map; arm64's small kalloc limit is 32 KiB.
                    if size > 32 * 1024 && bytes[off + 9] == 0 && bytes[off + 8] == 0 {
                        physical_bytes += crate::mem::page_up(size as u64);
                        if physical_bytes > 8 * 1024 * 1024 { bad = MACH_MSG_VM_KERNEL; break; }
                    }
                    let data = if a != 0 && size != 0 { mem.bytes(a, size as usize).to_vec() } else { Vec::new() };
                    descs.push(Desc::Ool { off, data });
                    off += 16;
                }
                2 => {
                    let (a, count) = (u64::from_le_bytes(bytes[off..off + 8].try_into().unwrap()), rd32(&bytes, off + 12));
                    let mut rs = Vec::new();
                    for k in 0..count as u64 {
                        match mach.copyin(mem.r32(a + 4 * k), disp) {
                            Ok(r) => rs.push(r),
                            Err(()) => bad = MACH_SEND_INVALID_RIGHT,
                        }
                    }
                    descs.push(Desc::OolPorts { off, rs });
                    off += 16;
                }
                4 => {
                    // guarded port: { context u64, flags u16, disposition u8, type u8, name u32 }
                    match mach.copyin(rd32(&bytes, off + 12), disp) {
                        Ok(r) => descs.push(Desc::Port { off, r }),
                        Err(()) => bad = MACH_SEND_INVALID_RIGHT,
                    }
                    off += 16;
                }
                _ => bad = MACH_SEND_INVALID_TYPE,
            }
            if bad != 0 {
                break;
            }
        }
        if bad != 0 {
            mach.destroy_msg(Msg { bytes: Vec::new(), dest: dest.1, reply, descs, order: 0, sender: 0 });
            mach.drop_carried(Some(dest));
            return bad;
        }
    }
    let (p, r) = dest;
    if let Some(s) = mach.ports[p].service {
        mach.serve(p, s, r, mem, bytes, reply, descs);
        mach.consume_dest(p, r);
        return 0;
    }
    if crate::kernel::IPC_COUNTS.is_some() {
        let key = (mach.cur, mach.ports[p].receiver, rd32(&bytes, 20));
        let counts = mach.traffic.entry(key).or_default();
        counts.messages += 1;
        counts.inline_bytes += bytes.len() as u64;
        counts.complex += u64::from(bits & BITS_COMPLEX != 0);
    }
    mach.enqueue(p, bytes, r, reply, descs);
    0
}

// ---- ports the host serves -------------------------------------------------------------------------------------

const SIM_GET_SERVICE_PORT: u32 = 708;

impl Mach {
    /// a message to a host-served port: answered here (the destination right it used is spent)
    fn serve(&mut self, port: PortId, s: Service, dest: Right, mem: Mem, bytes: Vec<u8>, reply: Carried, descs: Vec<Desc>) {
        let id = rd32(&bytes, 20);
        match (s, id) {
            (Service::Iokit(mut object), _) => {
                use crate::iokit::{Object, Reply};
                let result = self.iokit.request(&mut object, id, &bytes);
                if matches!(result, Reply::Error(e) if e == (-303i32) as u32) {
                    eprintln!("a64sim: IOKit {object:?}: unimplemented MIG request {id}");
                }
                self.ports[port].service = Some(Service::Iokit(object));
                let mut out_descs = Vec::new();
                let response = match result {
                    Reply::Port(object) => {
                        let right = object.and_then(|o| self.iokit_right(o));
                        if matches!(object, Some(Object::Notification { .. })) {
                            if let Some((p, _)) = right {
                                self.ports[p].iokit_notification = descs;
                            }
                        } else {
                            self.destroy_msg(Msg { bytes: Vec::new(), dest, reply: None, descs, order: 0, sender: 0 });
                        }
                        let mut body = [0; 16];
                        body[0] = 1;
                        body[14] = MOVE_SEND as u8;
                        out_descs = vec![Desc::Port { off: 28, r: right }];
                        header(id + 100, BITS_COMPLEX, &body)
                    }
                    Reply::Connection(object, result) => {
                        self.destroy_msg(Msg { bytes: Vec::new(), dest, reply: None, descs, order: 0, sender: 0 });
                        let right = object.and_then(|o| self.iokit_right(o));
                        let mut body = [0; 28];
                        body[0] = 1;
                        body[14] = MOVE_SEND as u8;
                        body[16..24].copy_from_slice(&NDR_RECORD);
                        body[24..28].copy_from_slice(&result.to_le_bytes());
                        out_descs = vec![Desc::Port { off: 28, r: right }];
                        header(id + 100, BITS_COMPLEX, &body)
                    }
                    Reply::Bytes(data) => {
                        self.destroy_msg(Msg { bytes: Vec::new(), dest, reply: None, descs, order: 0, sender: 0 });
                        let len = 40 + data.len().next_multiple_of(4);
                        let mut response = vec![0; len];
                        wr32(&mut response, 4, len as u32);
                        wr32(&mut response, 20, id + 100);
                        response[24..32].copy_from_slice(&NDR_RECORD);
                        wr32(&mut response, 36, data.len() as u32);
                        response[40..40 + data.len()].copy_from_slice(&data);
                        response
                    }
                    Reply::Properties { mut data, buffer } => {
                        self.destroy_msg(Msg { bytes: Vec::new(), dest, reply: None, descs, order: 0, sender: 0 });
                        let written = buffer.filter(|&(a, size)| a != 0 && size >= data.len() as u64).map_or(0, |(a, _)| {
                            mem.write(a, &data);
                            let len = data.len();
                            data.clear();
                            len as u64
                        });
                        let mut body = [0; 40];
                        body[0] = 1;
                        body[12] = 1; // deallocate
                        body[13] = 1; // MACH_MSG_VIRTUAL_COPY
                        body[15] = 1; // MACH_MSG_OOL_DESCRIPTOR
                        body[16..20].copy_from_slice(&(data.len() as u32).to_le_bytes());
                        body[20..28].copy_from_slice(&NDR_RECORD);
                        let len = if buffer.is_some() {
                            body[28..36].copy_from_slice(&written.to_le_bytes());
                            body[36..40].copy_from_slice(&(data.len() as u32).to_le_bytes());
                            40
                        } else {
                            body[28..32].copy_from_slice(&(data.len() as u32).to_le_bytes());
                            32
                        };
                        out_descs = vec![Desc::Ool { off: 28, data }];
                        header(id + 100, BITS_COMPLEX, &body[..len])
                    }
                    result => {
                        self.destroy_msg(Msg { bytes: Vec::new(), dest, reply: None, descs, order: 0, sender: 0 });
                        let mut body = [0; 148]; // NDR, RetCode, and a variable io_name_t (at most 128 bytes).
                        body[..8].copy_from_slice(&NDR_RECORD);
                        body[8..12].copy_from_slice(&match result { Reply::Error(e) => e, _ => 0 }.to_le_bytes());
                        let len = match result {
                            Reply::U64(n) => { body[12..20].copy_from_slice(&n.to_le_bytes()); 20 }
                            Reply::Bool(b) => { body[12..16].copy_from_slice(&(b as u32).to_le_bytes()); 16 }
                            Reply::Text(s) => {
                                body[16..20].copy_from_slice(&((s.len() + 1) as u32).to_le_bytes());
                                body[20..20 + s.len()].copy_from_slice(s.as_bytes());
                                20 + (s.len() + 1).next_multiple_of(4)
                            }
                            _ => 12,
                        };
                        header(id + 100, 0, &body[..len])
                    }
                };
                if let Some((p, r)) = reply { self.enqueue(p, response, r, None, out_descs); }
                else { self.destroy_msg(Msg { bytes: response, dest, reply: None, descs: out_descs, order: 0, sender: 0 }); }
            }
            (Service::SimHost, SIM_GET_SERVICE_PORT) if reply.is_some() => {
                // launchd_sim's first request: the receive right of the port it serves the device's domain on; the
                // host keeps a send right (CoreSimulator's)
                let p = self.new_port();
                self.ports[p].sends = 1;
                self.sim_service = Some(p);
                let mut b = header(id + 100, BITS_COMPLEX, &[]);
                b.extend_from_slice(&1u32.to_le_bytes());
                b.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, MOVE_RECEIVE as u8, 0]);
                let len = b.len() as u32;
                wr32(&mut b, 4, len);
                let (rp, rr) = reply.unwrap();
                self.enqueue(rp, b, rr, None, vec![Desc::Port { off: 28, r: Some((p, Right::Receive)) }]);
                eprintln!("a64sim: simhost: gave launchd_sim its service port (MIG {id})");
                self.destroy_msg(Msg { bytes: Vec::new(), dest, reply: None, descs, order: 0, sender: 0 });
                // CoreSimulator ends the system domain's bootstrap mode with subsystem 700's MIG 700.
                // Its descriptor is a send right to a host-held receive right; launchd watches the host's death.
                let task = self.cur;
                self.enter(0);
                let host_name = self.alloc_receive(None);
                let host = self.names[&host_name].port.unwrap();
                self.ports[host].sends += 1;
                self.ports[host].mscount += 1;
                let ack = self.new_port();
                self.ports[ack].service = Some(Service::SimHostReply);
                self.ports[ack].sonces = 1;
                self.enter(task);
                let mut request = header(700, BITS_COMPLEX, &[]);
                request.extend_from_slice(&1u32.to_le_bytes());
                request.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, MAKE_SEND as u8, 0]);
                let len = request.len() as u32;
                wr32(&mut request, 4, len);
                self.ports[p].sends += 1;
                self.enqueue(p, request, Right::Send, Some((ack, Right::SendOnce)),
                             vec![Desc::Port { off: 28, r: Some((host, Right::Send)) }]);
                eprintln!("a64sim: simhost: sent bootstrap done (MIG 700)");
            }
            (Service::SimHostReply, 800) if bytes.len() >= 36 => {
                eprintln!("a64sim: simhost: bootstrap done reply id {id} ret {}", rd32(&bytes, 32));
                self.destroy_msg(Msg { bytes: Vec::new(), dest, reply, descs, order: 0, sender: 0 });
            }
            _ => {
                eprintln!("a64sim: {s:?}: unhandled request id {id} ({} bytes)", bytes.len());
                self.destroy_msg(Msg { bytes: Vec::new(), dest, reply, descs, order: 0, sender: 0 });
            }
        }
    }
}

// ---- receive ---------------------------------------------------------------------------------------------------

/// trailer size for MACH_RCV_TRAILER_ELEMENTS
fn trailer_size(opts: u64) -> usize {
    match (opts >> 24) & 0xf {
        0 => 8,
        1 => 12,
        2 => 20,
        3 => 52,
        4 => 60,
        5..=7 => 68,
        _ => 72,
    }
}

enum Rcv {
    Done(u32, usize, u32), // result, message + trailer size, receiving port's name
    Empty,
}

/// receives the next message of port / port set `name` into `buf` (`size` bytes)
fn receive(mach: &mut Mach, mem: Mem, arena: &mut Arena, name: u32, opts: u64, buf: u64, size: u64) -> Rcv {
    let p = match mach.source(name) {
        Err(()) => return Rcv::Done(MACH_RCV_INVALID_NAME, 0, 0),
        Ok(None) => return Rcv::Empty,
        Ok(Some(p)) => p,
    };
    let tsize = trailer_size(opts);
    let need = mach.ports[p].q[0].bytes.len() + tsize;
    let rname = mach.ports[p].recv_name.unwrap_or(0);
    if need as u64 > size {
        if opts & MACH_RCV_LARGE != 0 {
            if size >= 8 && buf != 0 {
                mem.w32(buf + 4, (need - tsize) as u32); // the message's own size (hardware: no trailer)
                if opts & MACH_RCV_LARGE_IDENTITY != 0 && size >= 16 {
                    mem.w32(buf + 12, rname);
                }
            }
        } else {
            let m = mach.ports[p].q.pop_front().unwrap();
            mach.consume_dest(p, m.dest);
            mach.destroy_msg(m);
        }
        return Rcv::Done(MACH_RCV_TOO_LARGE, need, rname);
    }
    let m = mach.ports[p].q.pop_front().unwrap();
    let sender = m.sender;
    let mut b = m.bytes;
    let bits = rd32(&b, 0);
    let reply_type = match m.reply {
        Some((_, Right::Send)) => MOVE_SEND,
        Some((_, Right::SendOnce)) => MOVE_SEND_ONCE,
        Some((_, Right::Receive)) => MOVE_RECEIVE,
        None => 0,
    };
    let dest_type = if m.dest == Right::SendOnce { MOVE_SEND_ONCE } else { MOVE_SEND };
    let reply = mach.copyout(m.reply);
    // the destination right the message carried is used up
    mach.consume_dest(p, m.dest);
    wr32(&mut b, 0, reply_type | dest_type << 8 | (bits & BITS_COMPLEX));
    let len = b.len() as u32;
    wr32(&mut b, 4, len);
    wr32(&mut b, 8, if reply_type == 0 { 0 } else { reply });
    wr32(&mut b, 12, rname);
    wr32(&mut b, 16, 0); // no vouchers
    for d in m.descs {
        match d {
            Desc::Port { off, r } => {
                let n = mach.copyout(r);
                let disp = match r {
                    Some((_, Right::Send)) => MOVE_SEND,
                    Some((_, Right::SendOnce)) => MOVE_SEND_ONCE,
                    Some((_, Right::Receive)) => MOVE_RECEIVE,
                    // A null name still carries the normalized disposition (ipc_kmsg_copyout_body).
                    None => match b[off + 10] as u32 {
                        MOVE_RECEIVE => MOVE_RECEIVE,
                        MOVE_SEND_ONCE | MAKE_SEND_ONCE => MOVE_SEND_ONCE,
                        _ => MOVE_SEND,
                    },
                };
                if b[off + 11] == 4 {
                    // a guarded port arrives as a guarded port: context 0
                    b[off..off + 8].fill(0);
                    wr32(&mut b, off + 12, n);
                } else {
                    wr32(&mut b, off, n);
                    wr32(&mut b, off + 4, 0);
                }
                b[off + 10] = disp as u8;
            }
            Desc::Ool { off, data } => {
                let a = if data.is_empty() { 0 } else {
                    let a = arena.alloc(mem, data.len() as u64);
                    mem.write(a, &data);
                    a
                };
                b[off..off + 8].copy_from_slice(&a.to_le_bytes());
                b[off + 8] = 0; // deallocate
                b[off + 9] = 1; // MACH_MSG_VIRTUAL_COPY
                wr32(&mut b, off + 12, data.len() as u32);
            }
            Desc::OolPorts { off, rs } => {
                let names: Vec<u32> = rs.iter().map(|&r| mach.copyout(r)).collect();
                let a = if names.is_empty() { 0 } else { arena.alloc(mem, 4 * names.len() as u64) };
                for (k, n) in names.iter().enumerate() {
                    mem.w32(a + 4 * k as u64, *n);
                }
                let disp = match rs.iter().flatten().next() {
                    Some((_, Right::SendOnce)) => MOVE_SEND_ONCE,
                    Some((_, Right::Receive)) => MOVE_RECEIVE,
                    _ => MOVE_SEND,
                };
                b[off..off + 8].copy_from_slice(&a.to_le_bytes());
                b[off + 8] = 0;
                b[off + 10] = disp as u8;
                wr32(&mut b, off + 12, names.len() as u32);
            }
        }
    }
    let _ = &mach;
    let len = b.len();
    mem.write(buf, &b);
    // format-0 trailer: type, size, seqno, sender token, audit token, context, ad, labels
    let port = &mut mach.ports[p];
    let seq = port.seqno;
    port.seqno = port.seqno.wrapping_add(1);
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    let mut t = Vec::with_capacity(72);
    for v in [0, tsize as u32, seq, uid, gid, uid, uid, gid, uid, gid, sender, sender, 1] {
        t.extend_from_slice(&v.to_le_bytes());
    }
    t.extend_from_slice(&port.ctx.to_le_bytes());
    t.extend_from_slice(&[0; 8]);
    mem.write(buf + len as u64, &t[..tsize]);
    Rcv::Done(0, len + tsize, rname)
}

// ---- mach_msg ----------------------------------------------------------------------------------------------------

/// mach_msg(msg, option, send_size, rcv_size, rcv_name, timeout, notify) / mach_msg_overwrite(..., rcv_msg,
/// rcv_limit) / mach_msg2_internal(data, option64, bits | send_size << 32, remote | local << 32, voucher | id << 32,
/// descriptors | rcv_name << 32, rcv_size | priority << 32, timeout). A receive that has to wait blocks the thread
/// with the send half cleared from the options, so it runs again as a receive only.
pub fn h_mach_msg(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let name = c.data().sys.thunks[i as usize].name.clone();
    let m = c.data().mem;
    let msg2 = name.contains("msg2");
    let opts = if msg2 { x(c, 1) } else { x(c, 1) & 0xffff_ffff };
    let (sbuf, ssize, rbuf, rsize, rname, timeout);
    if msg2 {
        let data = x(c, 0);
        if opts & MACH64_MSG_VECTOR != 0 {
            // mach_msg_vector_t { data, rcv_addr, send_size, rcv_size }: [0] the message, [1] auxiliary data
            sbuf = m.r64(data);
            let ra = m.r64(data + 8);
            rbuf = if ra != 0 { ra } else { sbuf };
            ssize = m.r32(data + 16) as u64;
            rsize = m.r32(data + 20) as u64;
            if x(c, 6) as u32 >= 2 && opts & MACH_RCV_MSG != 0 {
                let aux = m.r64(data + 24 + 8);
                let aux = if aux != 0 { aux } else { m.r64(data + 24) };
                if aux != 0 {
                    m.w32(aux, 0); // no auxiliary data
                }
            }
        } else {
            sbuf = data;
            rbuf = data;
            ssize = x(c, 2) >> 32;
            rsize = x(c, 6) & 0xffff_ffff;
        }
        rname = (x(c, 5) >> 32) as u32;
        timeout = x(c, 7);
    } else {
        sbuf = x(c, 0);
        ssize = x(c, 2) & 0xffff_ffff;
        rsize = x(c, 3) & 0xffff_ffff;
        rname = x(c, 4) as u32;
        timeout = x(c, 5) & 0xffff_ffff;
        rbuf = if name.contains("overwrite") && x(c, 7) != 0 { x(c, 7) } else { sbuf };
    }
    let (woken, timed_out) = thread::take_wake(c);
    let _ = woken;
    if opts & MACH_SEND_MSG != 0 {
        let mut bytes = m.bytes(sbuf, ssize as usize).to_vec();
        if msg2 && bytes.len() >= 24 {
            // mach_msg2 passes the header in registers
            wr32(&mut bytes, 0, x(c, 2) as u32);
            wr32(&mut bytes, 4, ssize as u32);
            wr32(&mut bytes, 8, x(c, 3) as u32);
            wr32(&mut bytes, 12, (x(c, 3) >> 32) as u32);
            wr32(&mut bytes, 16, x(c, 4) as u32);
            wr32(&mut bytes, 20, (x(c, 4) >> 32) as u32);
        }
        let id = if bytes.len() >= 24 { rd32(&bytes, 20) } else { 0 };
        if id == 0x4000_0325 && *crate::kernel::PROFILE && bytes.windows(b"com.apple.lsd.mapdb\0".len()).any(|w| w == b"com.apple.lsd.mapdb\0") {
            crate::kernel::profile_once(c.data().sys.task, "lsd_mapdb_checkin");
        }
        let dest = if bytes.len() >= 24 { rd32(&bytes, 8) } else { 0 };
        let (bits, local) = if bytes.len() >= 24 { (rd32(&bytes, 0), rd32(&bytes, 12)) } else { (0, 0) };
        let task = c.data().sys.task;
        let trace = c.data().trace || *TRACE_MACH;
        let watch = trace || crate::kernel::WAITGRAPH.is_some();
        let (local_state, dest_state) = if watch {
            let mm = crate::kernel::mach(task);
            (if local != 0 { mm.describe(local) } else { String::new() }, mm.describe(dest))
        } else {
            (String::new(), String::new())
        };
        // XPC messages (ids 0x1000_0000 / 0x4000_0000 and up): the readable strings of the body (service names, keys)
        let strings = if watch && id & 0xf000_0000 != 0 {
            let mut out = Vec::new();
            let mut cur = String::new();
            for &b in bytes.iter().skip(24) {
                if (0x20..0x7f).contains(&b) {
                    cur.push(b as char);
                } else {
                    if cur.len() >= 5 {
                        out.push(std::mem::take(&mut cur));
                    }
                    cur.clear();
                }
            }
            if out.is_empty() { String::new() } else { format!(" strings {out:?}") }
        } else {
            String::new()
        };
        // complex messages: each descriptor's (type, disposition), 0 = port, 1 = OOL, 2 = OOL ports, 4 = guarded port
        let strings = if watch && bits & BITS_COMPLEX != 0 && bytes.len() >= 28 {
            let n = rd32(&bytes, 24) as usize;
            let mut off = 28;
            let mut d = Vec::new();
            for _ in 0..n.min(16) {
                if off + 12 > bytes.len() {
                    break;
                }
                let (ty, disp) = (bytes[off + 11], bytes[off + 10]);
                d.push((ty, disp));
                off += if ty == 0 { 12 } else { 16 };
            }
            format!("{strings} descs {d:?}")
        } else {
            strings
        };
        // small XPC messages and requests to kernel objects (MIG: IOKit, host): their bytes too (replies that carry
        // no strings, e.g. an empty or error dictionary; IOKit's matching XML)
        let strings = if trace && (id & 0xf000_0000 != 0 || (2800..2900).contains(&id) || dest_state.ends_with(" kernel)")) && bytes.len() <= 1024 {
            let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
            format!("{strings} hex {hex}")
        } else {
            strings
        };
        if *TRACE_DISPLAY_MIG { trace_display_mig(task, "send", &bytes); }
        let r = send(&mut crate::kernel::mach(task), m, bytes);
        if trace {
            eprintln!("a64sim:    mach_msg pid {task} send to {dest:#x} {dest_state} id {id:#x} ({ssize} bytes) bits {bits:#x} reply {local:#x} {local_state}: {r:#x}{strings}");
        }
        if r != 0 {
            if r == MACH_SEND_INVALID_DEST && c.data_mut().sys.missing_logged.insert(format!("mach_msg dest {dest:#x}")) {
                eprintln!("a64sim: mach_msg to {dest:#x} (msgh_id {id}): not a port of this task (MACH_SEND_INVALID_DEST; lr {:#x})", x(c, 30));
            }
            ret(c, r as u64);
            return Ok(());
        }
        if crate::kernel::WAITGRAPH.is_some() {
            let (t, th) = (c.data().sys.task, c.data().sys.th.cur);
            let reply_port = if bits >> 8 & 0xff != 0 { local } else { 0 };
            crate::kernel::note_send(t, th, id, reply_port, format!("to {dest:#x} {dest_state}{strings}"));
        }
        if opts & MACH_RCV_MSG != 0 {
            c.data().set_x(1, opts & !MACH_SEND_MSG);
        }
    }
    if opts & MACH_RCV_MSG == 0 {
        ret(c, 0);
        return Ok(());
    }
    let key = (c.data().sys.task, c.data().sys.th.cur);
    let r = {
        let h = c.data_mut();
        let mut mm = crate::kernel::mach(h.sys.task);
        let pending = mm.receiving.remove(&key).is_some();
        let r = match receive(&mut mm, h.mem, &mut h.sys.arena, rname, opts, rbuf, rsize) {
            Rcv::Done(MACH_RCV_INVALID_NAME, size, name) if pending => Rcv::Done(MACH_RCV_PORT_CHANGED, size, name),
            r => r,
        };
        if matches!(r, Rcv::Done(..)) {
            mm.deadlines.remove(&key);
        }
        r
    };
    match r {
        Rcv::Done(r, size, received_name) => {
            if crate::kernel::WAITGRAPH.is_some() {
                crate::kernel::note_done(key.0, key.1);
                if r == 0 { crate::kernel::note_reply(key.0, key.1, received_name); }
            }
            if *TRACE_DISPLAY_MIG && r == 0 {
                trace_display_mig(key.0, "receive", m.bytes(rbuf, (size as u64).min(rsize).min(128) as usize));
            }
            if c.data().trace {
                eprintln!("a64sim:    mach_msg receive on {rname:#x}: {r:#x} id {:#x}", m.r32(rbuf + 20));
            }
            ret(c, r as u64);
        }
        Rcv::Empty => {
            if crate::kernel::WAITGRAPH.is_some() && !(opts & MACH_RCV_TIMEOUT != 0 && timeout == 0) {
                crate::kernel::note_wait(key.0, key.1, rname);
            }
            if c.data().trace {
                eprintln!("a64sim: mach_msg empty thread {} rname {rname:#x} opts {opts:#x} timeout {timeout} lr {:#x}",
                          c.data().sys.th.cur, x(c, 30));
            }
            let deadline = if opts & MACH_RCV_TIMEOUT != 0 {
                let d = *crate::kernel::mach(key.0).deadlines.entry(key).or_insert_with(|| Instant::now() + Duration::from_millis(timeout));
                Some(d)
            } else {
                None
            };
            if timed_out || deadline.map_or(false, |d| d <= Instant::now()) {
                crate::kernel::mach(key.0).deadlines.remove(&key);
                ret(c, MACH_RCV_TIMED_OUT as u64);
            } else {
                crate::kernel::mach(key.0).receiving.insert(key, rname);
                thread::block(c, Wait::Mach, deadline);
            }
        }
    }
    Ok(())
}

/// EVFILT_MACHPORT delivery (filt_machportprocess): with MACH_RCV_MSG in the knote's fflags the message is received
/// into ext[0] / ext[1], or, without a buffer there, into `out` (address, bytes left), which advances; otherwise the
/// event only names the port with a message. Returns (fflags, data, ext0, ext1), None if nothing is waiting.
pub fn kevent_receive(h: &mut Host, name: u32, sfflags: u32, ext0: u64, ext1: u64, out: &mut (u64, u64)) -> Option<(u32, i64, u64, u64)> {
    let keep = MACH_RCV_MSG | MACH_RCV_LARGE | MACH_RCV_LARGE_IDENTITY | 0x0f00_0000 | 0xf000_0000;
    let mut opts = sfflags as u64 & keep;
    let (mut addr, mut max, mut carve) = (0, 0, false);
    if opts & MACH_RCV_MSG != 0 {
        addr = ext0;
        max = ext1;
        if max == 0 {
            (addr, max, carve) = (out.0, out.1, true);
            opts |= MACH_RCV_LARGE | MACH_RCV_LARGE_IDENTITY;
        }
    } else {
        opts = MACH_RCV_LARGE;
    }
    let r = {
        let mut mm = crate::kernel::mach(h.sys.task);
        receive(&mut mm, h.mem, &mut h.sys.arena, name, opts, addr, max)
    };
    match r {
        Rcv::Empty => None,
        Rcv::Done(r, size, rname) => {
            if opts & MACH_RCV_MSG == 0 {
                // only the port's name (in data); ext[] stay as registered
                let _ = size;
                return Some((0, rname as i64, ext0, ext1));
            }
            if r == 0 && crate::kernel::WAITGRAPH.is_some() {
                crate::kernel::note_reply(h.sys.task, h.sys.th.cur, rname);
            }
            if *TRACE_DISPLAY_MIG && r == 0 {
                trace_display_mig(h.sys.task, "kevent_receive", h.mem.bytes(addr, (size as u64).min(max).min(128) as usize));
            }
            let data = if r == MACH_RCV_TOO_LARGE && opts & MACH_RCV_LARGE_IDENTITY != 0 { rname as i64 } else { 0 };
            let mut e0 = ext0;
            if carve && r != MACH_RCV_TOO_LARGE {
                e0 = out.0;
                let used = (size as u64 + 7) & !7;
                out.0 += used;
                out.1 = out.1.saturating_sub(used);
            }
            Some((r, data, e0, size as u64))
        }
    }
}

// ---- mach_port_* ---------------------------------------------------------------------------------------------------

fn mach(c: &Caller<'_, Host>) -> crate::kernel::MachGuard {
    crate::kernel::mach(c.data().sys.task)
}

/// mach_ports_register(task, ports, count): the task holds three slots, padding unused ones with null rights.
fn h_ports_register(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (task, at, count) = (x(c, 0), x(c, 1), x(c, 2));
    if task != crate::sys::TASK_PORT || count > 3 || (count != 0 && at == 0) {
        ret(c, KERN_INVALID_ARGUMENT);
        return Ok(());
    }
    let m = c.data().mem;
    let mut mm = mach(c);
    let mut ports = [None; 3];
    for i in 0..count as usize {
        match mm.copyin(m.r32(at + i as u64 * 4), COPY_SEND) {
            Ok(r) => ports[i] = r,
            Err(()) => {
                for r in ports {
                    mm.drop_carried(r);
                }
                ret(c, KERN_INVALID_RIGHT);
                return Ok(());
            }
        }
    }
    let task = c.data().sys.task;
    if let Some(old) = mm.registered.insert(task, ports) {
        for r in old {
            mm.drop_carried(r);
        }
    }
    ret(c, KERN_SUCCESS);
    Ok(())
}

/// mach_ports_lookup(task, *ports, *count): copy send rights into the caller's space and return a VM array.
fn h_ports_lookup(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (task, at, count) = (x(c, 0), x(c, 1), x(c, 2));
    if task != crate::sys::TASK_PORT || at == 0 || count == 0 {
        ret(c, KERN_INVALID_ARGUMENT);
        return Ok(());
    }
    let m = c.data().mem;
    let array = c.data_mut().sys.arena.alloc(m, 12);
    let mut mm = mach(c);
    let ports = mm.registered.get(&c.data().sys.task).copied().unwrap_or([None; 3]);
    for (i, r) in ports.into_iter().enumerate() {
        if let Some((p, _)) = r {
            mm.ports[p].sends += 1;
        }
        let name = mm.copyout(r);
        m.w32(array + i as u64 * 4, name);
    }
    m.w64(at, array);
    m.w32(count, 3);
    ret(c, KERN_SUCCESS);
    Ok(())
}

/// mach_port_allocate(task, right, *name) / mach_port_allocate_name(task, right, name)
pub(crate) fn h_allocate(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let named = c.data().sys.thunks[i as usize].name.contains("allocate_name");
    let (right, at) = (x(c, 1) as u32, x(c, 2));
    let want = named.then_some(at as u32);
    let mut g = mach(c);
    let mm = &mut *g;
    if let Some(n) = want {
        if mm.names.contains_key(&n) {
            ret(c, KERN_NAME_EXISTS);
            return Ok(());
        }
    }
    let n = match right {
        RIGHT_RECEIVE => mm.alloc_receive(want),
        RIGHT_PORT_SET => {
            mm.sets.push(Some(Vec::new()));
            let s = mm.sets.len() - 1;
            let n = want.unwrap_or_else(|| mm.new_name());
            mm.names.insert(n, Entry { set: Some(s), ..Entry::default() });
            n
        }
        RIGHT_DEAD_NAME => {
            let n = want.unwrap_or_else(|| mm.new_name());
            mm.names.insert(n, Entry { dead: 1, ..Entry::default() });
            n
        }
        _ => {
            ret(c, KERN_INVALID_VALUE);
            return Ok(());
        }
    };
    if !named {
        c.data().mem.w32(at, n);
    }
    ret(c, KERN_SUCCESS);
    Ok(())
}

/// mach_port_construct(task, options, context, *name): options { flags, qlimit, ... }; MPO_INSERT_SEND_RIGHT (0x10)
pub(crate) fn h_construct(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (opt, ctx, at) = (x(c, 1), x(c, 2), x(c, 3));
    let m = c.data().mem;
    let (flags, qlimit) = if opt != 0 { (m.r32(opt), m.r32(opt + 4)) } else { (0, 0) };
    let mut g = mach(c);
    let mm = &mut *g;
    let n = mm.alloc_receive(None);
    let p = mm.names[&n].port.unwrap();
    mm.ports[p].ctx = ctx;
    if flags & 0x2 != 0 && qlimit != 0 {
        mm.ports[p].qlimit = qlimit;
    }
    if flags & 0x10 != 0 {
        let e = mm.names.get_mut(&n).unwrap();
        e.send = 1;
        mm.ports[p].sends += 1;
        mm.ports[p].mscount += 1;
    }
    m.w32(at, n);
    ret(c, KERN_SUCCESS);
    Ok(())
}

/// mach_port_destruct(task, name, srdelta, guard): drops -srdelta send references and the receive right
pub(crate) fn h_destruct(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (n, srd) = (x(c, 1) as u32, x(c, 2) as i64);
    let mut g = mach(c);
    let mm = &mut *g;
    let Some(mut e) = mm.entry(n) else {
        ret(c, KERN_INVALID_NAME);
        return Ok(());
    };
    let Some(p) = e.port.filter(|_| e.recv) else {
        ret(c, KERN_INVALID_RIGHT);
        return Ok(());
    };
    if srd < 0 && e.send > 0 {
        let d = ((-srd) as u32).min(e.send);
        e.send -= d;
        mm.put(n, e);
        if e.send == 0 {
            mm.release_send(p);
        }
    }
    mm.destroy_port(p);
    ret(c, KERN_SUCCESS);
    Ok(())
}

/// mach_port_mod_refs(task, name, right, delta)
fn mod_refs(mm: &mut Mach, n: u32, right: u32, delta: i64) -> u64 {
    if n == 0 || n == PORT_DEAD {
        return KERN_SUCCESS;
    }
    let Some(mut e) = mm.entry(n) else {
        // names of kernel objects that are no IPC ports here (semaphores, clocks)
        return if n < NAME_BASE { KERN_SUCCESS } else { KERN_INVALID_NAME };
    };
    if right == RIGHT_SEND && e.port.map_or(false, |p| mm.ports[p].kobj.is_some() && mm.ports[p].service.is_none()) {
        return KERN_SUCCESS; // kernel ports stay
    }
    match right {
        RIGHT_RECEIVE => match e.port {
            Some(p) if e.recv => {
                if delta < 0 {
                    mm.destroy_port(p);
                }
                KERN_SUCCESS
            }
            _ => KERN_INVALID_RIGHT,
        },
        RIGHT_SEND => {
            if e.send == 0 {
                // a send right whose port died is a dead name now
                if e.dead > 0 {
                    e.dead = (e.dead as i64 + delta).max(0) as u32;
                    mm.put(n, e);
                    return KERN_SUCCESS;
                }
                return if delta == 0 { KERN_SUCCESS } else { KERN_INVALID_RIGHT };
            }
            let v = e.send as i64 + delta;
            if v < 0 {
                return KERN_INVALID_VALUE;
            }
            e.send = v as u32;
            mm.put(n, e);
            if v == 0 {
                mm.release_send(e.port.unwrap());
            }
            KERN_SUCCESS
        }
        RIGHT_SEND_ONCE => {
            if !e.sonce {
                return if e.dead > 0 { mod_refs(mm, n, RIGHT_DEAD_NAME, delta) } else { KERN_INVALID_RIGHT };
            }
            if delta < 0 {
                e.sonce = false;
                mm.put(n, e);
                mm.release_sonce(e.port.unwrap());
            }
            KERN_SUCCESS
        }
        RIGHT_PORT_SET => match e.set {
            Some(s) => {
                if delta < 0 {
                    for p in mm.sets[s].take().unwrap_or_default() {
                        mm.ports[p].sets.retain(|set| *set != s);
                    }
                    e.set = None;
                    mm.put(n, e);
                }
                KERN_SUCCESS
            }
            None => KERN_INVALID_RIGHT,
        },
        RIGHT_DEAD_NAME => {
            if e.dead == 0 {
                return KERN_INVALID_RIGHT;
            }
            e.dead = (e.dead as i64 + delta).max(0) as u32;
            mm.put(n, e);
            KERN_SUCCESS
        }
        _ => KERN_INVALID_VALUE,
    }
}
fn h_mod_refs(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (n, right, delta) = (x(c, 1) as u32, x(c, 2) as u32, x(c, 3) as i32 as i64);
    let r = mod_refs(&mut mach(c), n, right, delta);
    ret(c, r);
    Ok(())
}
/// mach_port_deallocate(task, name): one user reference of a send, send-once or dead-name right
pub(crate) fn h_deallocate(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let n = x(c, 1) as u32;
    let mut g = mach(c);
    let mm = &mut *g;
    let r = match mm.entry(n) {
        None if n == 0 || n == PORT_DEAD => KERN_SUCCESS,
        None if n < NAME_BASE => KERN_SUCCESS,
        None => KERN_INVALID_NAME,
        Some(e) if e.send > 0 => mod_refs(mm, n, RIGHT_SEND, -1),
        Some(e) if e.sonce => mod_refs(mm, n, RIGHT_SEND_ONCE, -1),
        Some(e) if e.dead > 0 => mod_refs(mm, n, RIGHT_DEAD_NAME, -1),
        Some(_) => KERN_INVALID_RIGHT,
    };
    ret(c, r);
    Ok(())
}
/// mach_port_insert_right(task, name, poly, disposition): the right goes to `name` (usually poly's own name)
pub(crate) fn h_insert_right(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (n, poly, disp) = (x(c, 1) as u32, x(c, 2) as u32, x(c, 3) as u32);
    let mut g = mach(c);
    let mm = &mut *g;
    let r = match mm.copyin(poly, disp) {
        Err(()) => KERN_INVALID_RIGHT,
        Ok(None) => KERN_INVALID_VALUE,
        Ok(Some((p, r))) => {
            let e = mm.entry(n);
            match (e, r) {
                (Some(mut e), Right::Send) if e.port == Some(p) => {
                    if e.send > 0 {
                        mm.ports[p].sends -= 1;
                    }
                    e.send += 1;
                    mm.put(n, e);
                    mm.by_port.insert(p, n);
                    KERN_SUCCESS
                }
                (None, _) => {
                    let mut e = Entry { port: Some(p), ..Entry::default() };
                    match r {
                        Right::Send => e.send = 1,
                        Right::SendOnce => e.sonce = true,
                        Right::Receive => {
                            e.recv = true;
                            mm.ports[p].recv_name = Some(n);
                        }
                    }
                    mm.names.insert(n, e);
                    if r != Right::SendOnce {
                        mm.by_port.insert(p, n);
                    }
                    KERN_SUCCESS
                }
                (_, r) => {
                    mm.drop_carried(Some((p, r)));
                    KERN_NAME_EXISTS
                }
            }
        }
    };
    ret(c, r);
    Ok(())
}
/// mach_port_extract_right(task, name, disposition, *poly, *polyPoly)
fn h_extract_right(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (n, disp, at, att) = (x(c, 1) as u32, x(c, 2) as u32, x(c, 3), x(c, 4));
    let mut g = mach(c);
    let mm = &mut *g;
    match mm.copyin(n, disp) {
        Ok(Some(r)) => {
            let name = mm.copyout(Some(r));
            let ty = match r.1 { Right::Send => MOVE_SEND, Right::SendOnce => MOVE_SEND_ONCE, Right::Receive => MOVE_RECEIVE };
            let m = c.data().mem;
            m.w32(at, name);
            m.w32(att, ty);
            ret(c, KERN_SUCCESS);
        }
        _ => ret(c, KERN_INVALID_RIGHT),
    }
    Ok(())
}
/// mach_port_move_member(task, member, after) / mach_port_insert_member(task, member, set) /
/// mach_port_extract_member(task, member, set)
fn h_member(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let name = c.data().sys.thunks[i as usize].name.clone();
    let (member, set) = (x(c, 1) as u32, x(c, 2) as u32);
    let mut g = mach(c);
    let mm = &mut *g;
    let Some(p) = mm.entry(member).filter(|e| e.recv).and_then(|e| e.port) else {
        ret(c, KERN_INVALID_RIGHT);
        return Ok(());
    };
    let insert = name.contains("insert_member");
    let extract = name.contains("extract_member");
    if set == 0 && (insert || extract) {
        ret(c, KERN_INVALID_RIGHT);
        return Ok(());
    }
    let s = if set == 0 { None } else {
        match mm.entry(set).and_then(|e| e.set) {
            Some(s) => Some(s),
            None => {
                ret(c, KERN_INVALID_RIGHT);
                return Ok(());
            }
        }
    };
    let r = if extract {
        if let Some(s) = s.filter(|s| mm.ports[p].sets.contains(s)) {
            mm.ports[p].sets.retain(|set| *set != s);
            mm.sets[s].as_mut().unwrap().retain(|&q| q != p);
            KERN_SUCCESS
        } else {
            KERN_NOT_IN_SET
        }
    } else if insert && s.is_some_and(|s| mm.ports[p].sets.contains(&s)) {
        KERN_ALREADY_IN_SET
    } else if s.is_none() && mm.ports[p].sets.is_empty() {
        KERN_NOT_IN_SET
    } else {
        if !insert { mm.leave_sets(p); }
        if let Some(s) = s {
            mm.ports[p].sets.push(s);
            mm.sets[s].get_or_insert_with(Vec::new).push(p);
        }
        KERN_SUCCESS
    };
    ret(c, r);
    Ok(())
}
/// mach_port_request_notification(task, name, msgid, sync, notify, notify_disposition, *previous)
fn h_request_notification(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (n, id, sync, notify, ndisp, prev) = (x(c, 1) as u32, x(c, 2) as u32, x(c, 3) as u32, x(c, 4) as u32, x(c, 5) as u32, x(c, 6));
    let m = c.data().mem;
    let mut g = mach(c);
    let mm = &mut *g;
    let Some(e) = mm.entry(n) else {
        ret(c, KERN_INVALID_NAME);
        return Ok(());
    };
    let nt = match mm.copyin(notify, ndisp) {
        Ok(Some((p, Right::SendOnce))) => Some(p),
        Ok(None) => None,
        Ok(Some(r)) => {
            mm.drop_carried(Some(r));
            ret(c, KERN_INVALID_VALUE);
            return Ok(());
        }
        Err(()) => {
            ret(c, KERN_INVALID_RIGHT);
            return Ok(());
        }
    };
    let mut old = None;
    let r = match id {
        NOTIFY_NO_SENDERS => match e.port {
            Some(p) if e.recv => {
                old = std::mem::replace(&mut mm.ports[p].nsreq, nt);
                if nt.is_some() && mm.ports[p].sends == 0 && sync <= mm.ports[p].mscount {
                    // already no senders: at once
                    mm.ports[p].sends = 1;
                    mm.release_send(p);
                }
                KERN_SUCCESS
            }
            _ => KERN_INVALID_RIGHT,
        },
        NOTIFY_DEAD_NAME | NOTIFY_SEND_POSSIBLE => match e.port {
            Some(p) => {
                let me = mm.cur;
                let pos = mm.ports[p].dnreqs.iter().position(|&(t, nn, _)| t == me && nn == n);
                if let Some(k) = pos {
                    old = Some(mm.ports[p].dnreqs.remove(k).2);
                }
                if let Some(t) = nt {
                    if id == NOTIFY_SEND_POSSIBLE && sync != 0 {
                        // A non-sync request stays unarmed; libdispatch only wants a death watch until send blocks.
                        // Guest sends currently have no queue backpressure, so an explicitly armed request can fire.
                        let mut body = ndr();
                        body.extend_from_slice(&n.to_le_bytes());
                        mm.notify(t, NOTIFY_SEND_POSSIBLE, &body);
                    } else {
                        mm.ports[p].dnreqs.push((me, n, t));
                    }
                }
                KERN_SUCCESS
            }
            None if e.dead > 0 => {
                // already dead: notified at once
                if let Some(t) = nt {
                    let mut body = ndr();
                    body.extend_from_slice(&n.to_le_bytes());
                    mm.notify(t, NOTIFY_DEAD_NAME, &body);
                }
                KERN_SUCCESS
            }
            None => KERN_INVALID_RIGHT,
        },
        NOTIFY_PORT_DESTROYED => {
            // a receive right is never destroyed with a port-destroyed request honoured: dropped
            if let Some(t) = nt {
                mm.release_sonce(t);
            }
            KERN_SUCCESS
        }
        _ => KERN_INVALID_VALUE,
    };
    let pn = mm.copyout(old.map(|p| (p, Right::SendOnce)));
    if prev != 0 {
        m.w32(prev, pn);
    }
    ret(c, r);
    Ok(())
}
/// mach_port_get_attributes(task, name, flavor, info, *count)
fn h_get_attributes(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (n, flavor, info, cnt) = (x(c, 1) as u32, x(c, 2) as u32, x(c, 3), x(c, 4));
    let m = c.data().mem;
    let mut g = mach(c);
    let mm = &mut *g;
    let Some(e) = mm.entry(n) else {
        ret(c, KERN_INVALID_NAME);
        return Ok(());
    };
    let Some(p) = e.port.filter(|_| e.recv) else {
        ret(c, KERN_INVALID_RIGHT);
        return Ok(());
    };
    let port = &mm.ports[p];
    // mach_port_status_t: pset, seqno, mscount, qlimit, msgcount, sorights, srights, pdrequest, nsrequest, flags
    let status = [(!port.sets.is_empty()) as u32, port.seqno, port.mscount, port.qlimit, port.q.len() as u32, port.sonces,
                  (port.sends > 0) as u32, 0, port.nsreq.is_some() as u32, 0];
    let words: Vec<u32> = match flavor {
        1 => vec![port.qlimit],              // MACH_PORT_LIMITS_INFO
        2 => status.to_vec(),                // MACH_PORT_RECEIVE_STATUS
        3 => vec![port.dnreqs.len() as u32], // MACH_PORT_DNREQUESTS_SIZE
        4 | 5 | 6 => vec![0],                // TEMPOWNER, IMPORTANCE_RECEIVER, DENAP_RECEIVER
        7 => { let mut v = status.to_vec(); v.extend([0; 7]); v } // MACH_PORT_INFO_EXT
        8 => vec![0, 0],                     // MACH_PORT_GUARD_INFO
        _ => {
            ret(c, KERN_INVALID_ARGUMENT);
            return Ok(());
        }
    };
    let room = m.r32(cnt) as usize;
    for (k, w) in words.iter().take(room).enumerate() {
        m.w32(info + 4 * k as u64, *w);
    }
    m.w32(cnt, words.len().min(room) as u32);
    ret(c, KERN_SUCCESS);
    Ok(())
}
/// mach_port_set_attributes(task, name, flavor, info, count): MACH_PORT_LIMITS_INFO kept, others accepted
fn h_set_attributes(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (n, flavor, info) = (x(c, 1) as u32, x(c, 2) as u32, x(c, 3));
    let q = if flavor == 1 && info != 0 { Some(c.data().mem.r32(info)) } else { None };
    let mut g = mach(c);
    let mm = &mut *g;
    let r = match mm.entry(n).and_then(|e| e.port) {
        Some(p) => {
            if let Some(q) = q {
                mm.ports[p].qlimit = q;
            }
            KERN_SUCCESS
        }
        None if mm.names.contains_key(&n) => KERN_INVALID_RIGHT,
        None => KERN_INVALID_NAME,
    };
    ret(c, r);
    Ok(())
}
/// mach_port_get_context(task, name, *ctx) / set_context(task, name, ctx) / guard(task, name, guard, strict) /
/// unguard(task, name, guard) / swap_guard(task, name, old, new) / guard_with_flags(task, name, guard, flags)
fn h_context(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let name = c.data().sys.thunks[i as usize].name.clone();
    let n = x(c, 1) as u32;
    let (a2, a3) = (x(c, 2), x(c, 3));
    let m = c.data().mem;
    let mut g = mach(c);
    let mm = &mut *g;
    let Some(p) = mm.entry(n).filter(|e| e.recv).and_then(|e| e.port) else {
        let r = if mm.names.contains_key(&n) { KERN_INVALID_RIGHT } else { KERN_INVALID_NAME };
        ret(c, r);
        return Ok(());
    };
    if name.contains("get_context") {
        m.w64(a2, mm.ports[p].ctx);
    } else if name.contains("unguard") {
        mm.ports[p].ctx = 0;
    } else if name.contains("swap_guard") {
        mm.ports[p].ctx = a3;
    } else {
        mm.ports[p].ctx = a2; // set_context, guard, guard_with_flags
    }
    ret(c, KERN_SUCCESS);
    Ok(())
}
/// mach_port_type(task, name, *type)
fn h_type(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (n, at) = (x(c, 1) as u32, x(c, 2));
    let Some(e) = mach(c).entry(n) else {
        ret(c, KERN_INVALID_NAME);
        return Ok(());
    };
    let t = (e.send > 0) as u32 * (1 << 16) | (e.recv as u32) << 17 | (e.sonce as u32) << 18
        | (e.set.is_some() as u32) << 19 | ((e.dead > 0) as u32) << 20;
    c.data().mem.w32(at, t);
    ret(c, KERN_SUCCESS);
    Ok(())
}
/// mach_port_get_refs(task, name, right, *refs)
fn h_get_refs(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (n, right, at) = (x(c, 1) as u32, x(c, 2) as u32, x(c, 3));
    let Some(e) = mach(c).entry(n) else {
        ret(c, KERN_INVALID_NAME);
        return Ok(());
    };
    let v = match right {
        RIGHT_SEND => e.send,
        RIGHT_RECEIVE => e.recv as u32,
        RIGHT_SEND_ONCE => e.sonce as u32,
        RIGHT_PORT_SET => e.set.is_some() as u32,
        RIGHT_DEAD_NAME => e.dead,
        _ => 0,
    };
    c.data().mem.w32(at, v);
    ret(c, KERN_SUCCESS);
    Ok(())
}

// ---- reply ports, mach_msg_destroy ------------------------------------------------------------------------------

/// mach_reply_port(): a new receive right
fn h_reply_port(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let n = mach(c).alloc_receive(None);
    ret(c, n as u64);
    Ok(())
}
/// TSD slots libsyscall keeps reply ports in (libsyscall/os/tsd.h): __TSD_MIG_REPLY, __TSD_MACH_SPECIAL_REPLY
const TSD_MIG_REPLY: u64 = 2;
const TSD_MACH_SPECIAL_REPLY: u64 = 8;

/// thread_get_special_reply_port(): as XNU's trap, a new special reply port each call (callers cache it: libsyscall
/// and libdispatch in TSD slot 8)
fn h_thread_special_reply_port(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let n = mach(c).alloc_receive(None);
    ret(c, n as u64);
    Ok(())
}
/// mig_get_special_reply_port() (libsyscall mach_port.c): the port in TSD slot 8, made when there is none
fn h_mig_get_special_reply_port(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let slot = c.data().sys.tsd + 8 * TSD_MACH_SPECIAL_REPLY;
    let m = c.data().mem;
    let mut srp = m.r64(slot) as u32;
    if srp == 0 || srp == PORT_DEAD {
        srp = mach(c).alloc_receive(None);
        m.w64(slot, srp as u64);
    }
    ret(c, srp as u64);
    Ok(())
}
/// mig_get_reply_port() (libsyscall mig_reply_setup): the MIG reply port in TSD slot 2, made when there is none
fn h_mig_get_reply_port(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let slot = c.data().sys.tsd + 8 * TSD_MIG_REPLY;
    let m = c.data().mem;
    let mut port = m.r64(slot) as u32;
    if port == 0 {
        port = mach(c).alloc_receive(None);
        m.w64(slot, port as u64);
    }
    ret(c, port as u64);
    Ok(())
}
/// mig_dealloc_reply_port(port): the MIG reply port in TSD slot 2 is destroyed (a reply may come late) and the slot
/// cleared
fn h_mig_dealloc_reply_port(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let slot = c.data().sys.tsd + 8 * TSD_MIG_REPLY;
    let m = c.data().mem;
    let port = m.r64(slot) as u32;
    if port != 0 {
        m.w64(slot, 0);
        mod_refs(&mut mach(c), port, RIGHT_RECEIVE, -1);
    }
    Ok(())
}

/// mig_dealloc_special_reply_port(migport) (libsyscall mach_port.c): the thread's special reply port (TSD slot 8)
/// is destroyed, receive and send rights, and the slot cleared, so the next user (MIG or libdispatch, which share the
/// slot) makes a new one; a different migport loses one reference
fn h_mig_dealloc_special_reply_port(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let migport = x(c, 0) as u32;
    let slot = c.data().sys.tsd + 8 * TSD_MACH_SPECIAL_REPLY;
    let m = c.data().mem;
    let srp = m.r64(slot) as u32;
    if srp != 0 && srp != PORT_DEAD {
        let mut g = mach(c);
        let mm = &mut *g;
        if mm.entry(srp).is_some_and(|e| e.send > 0) {
            mod_refs(mm, srp, RIGHT_SEND, -(mm.entry(srp).unwrap().send as i64));
        }
        mod_refs(mm, srp, RIGHT_RECEIVE, -1);
        if migport != srp {
            if let Some(e) = mm.entry(migport) {
                let right = if e.send > 0 { RIGHT_SEND } else if e.sonce { RIGHT_SEND_ONCE } else { RIGHT_DEAD_NAME };
                mod_refs(mm, migport, right, -1);
            }
        }
        drop(g);
        m.w64(slot, 0);
    }
    Ok(())
}

fn h_timer(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let name = c.data().sys.thunks[i as usize].name.clone();
    let mut mm = mach(c);
    if name.ends_with("create") {
        let n = mm.alloc_receive(None);
        let p = mm.names[&n].port.unwrap();
        mm.ports[p].timer = Some(0);
        ret(c, n as u64);
        return Ok(());
    }
    let n = x(c, 0) as u32;
    let Some(p) = mm.entry(n).filter(|e| e.recv).and_then(|e| e.port).filter(|&p| mm.ports[p].timer.is_some()) else {
        ret(c, KERN_INVALID_ARGUMENT);
        return Ok(());
    };
    if name.ends_with("destroy") {
        mm.destroy_port(p);
    } else if name.ends_with("cancel") {
        let at = x(c, 1);
        if at != 0 { c.data().mem.w64(at, mm.ports[p].timer.unwrap()); }
        mm.set_timer(p, 0);
    } else {
        let at = x(c, if name.ends_with("leeway") { 2 } else { 1 });
        mm.set_timer(p, at.max(1));
    }
    ret(c, KERN_SUCCESS);
    Ok(())
}

/// libdispatch destroys a special reply receive right to interrupt another thread's synchronous receive.
fn h_destruct_special_reply_port(c: &mut Caller<'_, Host>, i: u32) -> Result<()> {
    let (name, rights) = (x(c, 0), x(c, 1));
    c.data().set_x(0, crate::sys::TASK_PORT);
    c.data().set_x(1, name);
    match rights {
        0 | 1 => {
            c.data().set_x(2, if rights == 0 { u64::MAX } else { 0 });
            c.data().set_x(3, 0);
            h_destruct(c, i)
        }
        2 => h_deallocate(c, i),
        _ => {
            ret(c, KERN_INVALID_ARGUMENT);
            Ok(())
        }
    }
}

/// task_name_for_pid(task, pid, *name): launchd receives a task-name right when its child execs.
fn h_task_name_for_pid(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (pid, at) = (x(c, 1) as Task, x(c, 2));
    let alive = crate::kernel::procs(|ps| ps.get(&pid).is_some_and(|p| p.status.is_none()));
    if at == 0 || !alive {
        if at != 0 { c.data().mem.w32(at, 0); }
        ret(c, 5); // KERN_FAILURE, like task_name_for_pid for a nonexistent pid
        return Ok(());
    }
    let mut mm = mach(c);
    let p = match mm.task_names.get(&pid) {
        Some(&p) => p,
        None => {
            let p = mm.new_port();
            mm.ports[p].kobj = Some(crate::sys::TASK_PORT as u32);
            mm.ports[p].task = Some(pid);
            mm.task_names.insert(pid, p);
            p
        }
    };
    mm.ports[p].sends += 1;
    let name = mm.copyout(Some((p, Right::Send)));
    c.data().mem.w32(at, name);
    ret(c, KERN_SUCCESS);
    Ok(())
}

/// task_threads returns send rights to the live threads in this task, with a VM-backed array like XNU.
fn h_task_threads(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (task, at, count) = (x(c, 0) as u32, x(c, 1), x(c, 2));
    let mut mm = mach(c);
    if mm.task_for_name(task) != Some(c.data().sys.task) || at == 0 || count == 0 {
        ret(c, KERN_INVALID_ARGUMENT);
        return Ok(());
    }
    let n = c.data().sys.th.list.iter().filter(|t| t.status != thread::Status::Done).count();
    let m = c.data().mem;
    let array = c.data_mut().sys.arena.alloc(m, n as u64 * 4);
    for (i, t) in c.data().sys.th.list.iter().filter(|t| t.status != thread::Status::Done).enumerate() {
        let r = mm.copyin(t.port, COPY_SEND).unwrap();
        let name = mm.copyout(r);
        m.w32(array + i as u64 * 4, name);
    }
    m.w64(at, array);
    m.w32(count, n as u32);
    ret(c, KERN_SUCCESS);
    Ok(())
}

/// fileport_makeport(fd, *port): a send right to a new fileport for this process's fd (XPC passes files this way)
fn h_fileport_makeport(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let (fd, at) = (x(c, 0) as i32, x(c, 1));
    let h = c.data().sys.fds.host(fd);
    let dup = if h < 0 { -1 } else { unsafe { libc::dup(h) } };
    if dup < 0 {
        crate::sys::fail(c, libc::EBADF);
        return Ok(());
    }
    let name = mach(c).fileport(unsafe { OwnedFd::from_raw_fd(dup) });
    c.data().mem.w32(at, name);
    ret(c, 0);
    Ok(())
}
/// fileport_makefd(port): a new fd of this process for the file a fileport stands for
fn h_fileport_makefd(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let name = x(c, 0) as u32;
    let file = mach(c).fileport_fd(name);
    match file {
        Some(f) => {
            use std::os::fd::IntoRawFd;
            let g = c.data_mut().sys.fds.add(f.into_raw_fd(), 0);
            ret(c, g as u64);
        }
        None => crate::sys::fail(c, libc::EINVAL),
    }
    Ok(())
}

/// MIG's OOL buffers use the same deallocation semantics as vm_deallocate (sys.rs).
fn h_mig_deallocate(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    if x(c, 1) != 0 {
        let base = x(c, 0) & !(crate::mem::PAGE - 1);
        let end = crate::mem::page_up(x(c, 0) + x(c, 1));
        let h = c.data_mut();
        h.mem.zero_map(base, end - base);
        h.sys.arena.regions.unmap(base, end - base);
        h.sys.io.forget_mapping(base, end - base);
    }
    ret(c, KERN_SUCCESS);
    Ok(())
}
fn h_noop(_: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    Ok(())
}
/// mach_msg_destroy(msg): the rights and memory a received message carries are released
pub(crate) fn h_msg_destroy(c: &mut Caller<'_, Host>, _: u32) -> Result<()> {
    let a = x(c, 0);
    let m = c.data().mem;
    let bits = m.r32(a);
    let mut g = mach(c);
    let mm = &mut *g;
    let release = |mm: &mut Mach, n: u32, ty: u32| {
        if n == 0 || n == PORT_DEAD { return; }
        if matches!(ty, MAKE_SEND | MAKE_SEND_ONCE) {
            // libsyscall creates and releases a make-right; it never consumes an existing send reference.
            if let Ok(right) = mm.copyin(n, ty) { mm.drop_carried(right); }
            return;
        }
        let right = match ty {
            MOVE_SEND => RIGHT_SEND,
            MOVE_SEND_ONCE => RIGHT_SEND_ONCE,
            MOVE_RECEIVE => RIGHT_RECEIVE,
            _ => return,
        };
        mod_refs(mm, n, right, -1);
    };
    release(mm, m.r32(a + 8), bits & 0x1f);
    release(mm, m.r32(a + 16), (bits >> 16) & 0x1f);
    if bits & BITS_COMPLEX != 0 {
        let n = m.r32(a + 24);
        let mut off = a + 28;
        for _ in 0..n {
            let (ty, disp) = (m.r8(off + 11) as u32, m.r8(off + 10) as u32);
            match ty {
                0 => {
                    release(mm, m.r32(off), disp);
                    off += 12;
                }
                2 => {
                    let (arr, count) = (m.r64(off), m.r32(off + 12));
                    for k in 0..count as u64 {
                        release(mm, m.r32(arr + 4 * k), disp);
                    }
                    off += 16;
                }
                4 => {
                    release(mm, m.r32(off + 12), disp);
                    off += 16;
                }
                _ => off += 16,
            }
        }
    }
    Ok(())
}

pub fn handler(b: &str) -> Option<crate::sys::Handler> {
    Some(match b {
        "mach_ports_register" => h_ports_register,
        "mach_ports_lookup" => h_ports_lookup,
        "mig_deallocate" => h_mig_deallocate,
        "fileport_makeport" => h_fileport_makeport,
        "fileport_makefd" => h_fileport_makefd,
        "mk_timer_create" | "mk_timer_destroy" | "mk_timer_arm" | "mk_timer_arm_leeway" | "mk_timer_cancel" => h_timer,
        "mig_get_special_reply_port" => h_mig_get_special_reply_port,
        "mig_dealloc_special_reply_port" => h_mig_dealloc_special_reply_port,
        "thread_destruct_special_reply_port" => h_destruct_special_reply_port,
        "task_name_for_pid" => h_task_name_for_pid,
        "task_threads" => h_task_threads,
        "mach_msg" | "mach_msg_overwrite" | "mach_msg2_internal" | "mach_msg2" | "mach_msg_trap" | "mach_msg_overwrite_trap"
        | "mach_msg2_trap" => h_mach_msg,
        "mach_port_allocate" | "mach_port_allocate_name" => h_allocate,
        "mach_port_construct" => h_construct,
        "mach_port_destruct" => h_destruct,
        "mach_port_mod_refs" => h_mod_refs,
        "mach_port_deallocate" => h_deallocate,
        "mach_port_insert_right" => h_insert_right,
        "mach_port_extract_right" => h_extract_right,
        "mach_port_move_member" | "mach_port_insert_member" | "mach_port_extract_member" => h_member,
        "mach_port_request_notification" => h_request_notification,
        "mach_port_get_attributes" => h_get_attributes,
        "mach_port_set_attributes" => h_set_attributes,
        "mach_port_get_context" | "mach_port_set_context" | "mach_port_guard" | "mach_port_unguard"
        | "mach_port_swap_guard" | "mach_port_guard_with_flags" => h_context,
        "mach_port_type" => h_type,
        "mach_port_get_refs" => h_get_refs,
        "mach_reply_port" => h_reply_port,
        "mig_get_reply_port" => h_mig_get_reply_port,
        "thread_get_special_reply_port" => h_thread_special_reply_port,
        "mig_dealloc_reply_port" => h_mig_dealloc_reply_port,
        "mig_put_reply_port" => h_noop,
        "mach_msg_destroy" => h_msg_destroy,
        _ => return None,
    })
}
