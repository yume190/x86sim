// Kqueues and workqueue/workloop kevent workers, ported from tools/a64sim/src/kq.rs.
// Browser descriptors are read-only virtual files; readiness never polls a host fd.
import { lin } from './mem.js';

const EVFILT_READ = -1, EVFILT_WRITE = -2, EVFILT_PROC = -5, EVFILT_TIMER = -7, EVFILT_MACHPORT = -8,
  EVFILT_USER = -10, EVFILT_WORKLOOP = -17;
const NOTE_WL_THREAD_REQUEST = 0x1, NOTE_WL_SYNC_WAIT = 0x4, NOTE_WL_SYNC_WAKE = 0x8,
  NOTE_WL_IGNORE_ESTALE = 0x100;
const EV_ADD = 0x1, EV_DELETE = 0x2, EV_ENABLE = 0x4, EV_DISABLE = 0x8,
  EV_ONESHOT = 0x10, EV_CLEAR = 0x20, EV_RECEIPT = 0x40, EV_DISPATCH = 0x80,
  EV_UDATA_SPECIFIC = 0x100, EV_ERROR = 0x4000;
const NOTE_TRIGGER = 0x0100_0000, NOTE_FFCTRLMASK = 0xc000_0000, NOTE_FFLAGSMASK = 0x00ff_ffff;
const NOTE_SECONDS = 0x1, NOTE_USECONDS = 0x2, NOTE_NSECONDS = 0x4, NOTE_ABSOLUTE = 0x8,
  NOTE_MACH_CONTINUOUS_TIME = 0x80, NOTE_MACHTIME = 0x100;
const NOTE_EXIT = 0x80000000, NOTE_EXEC = 0x20000000, NOTE_EXITSTATUS = 0x04000000, NOTE_EXIT_DETAIL = 0x02000000;
const KEVENT_FLAG_IMMEDIATE = 0x1, KEVENT_FLAG_ERROR_EVENTS = 0x2,
  KEVENT_FLAG_WORKQ = 0x20, KEVENT_FLAG_WORKLOOP = 0x400;
const PRIO_EVENT_MANAGER = 0x0200_0000, PRIO_NEEDS_UNBIND = 0x0100_0000;
const ENOENT = 2, EBADF = 9, ESTALE = 70;
const WORKQ_KQ = -1n, WORKER_EVENTS = 16, WORKER_MSG_BUF = 0x1_0000;
const U64_MAX = 0xffff_ffff_ffff_ffffn;
const KEVENT = 32, KEVENT64 = 48, QOS = 72;

function readEvent(m, a, layout) {
  const packed = m.r32(a + 8);
  const e = {
    ident: m.r64(a), filter: (packed << 16) >> 16, flags: packed >>> 16,
    qos: 0, udata: 0n, fflags: 0, data: 0n, ext: [0n, 0n, 0n, 0n],
  };
  if (layout === QOS) {
    e.qos = m.r32(a + 12) | 0;
    e.udata = m.r64(a + 16);
    e.fflags = m.r32(a + 24);
    e.data = BigInt.asIntN(64, m.r64(a + 32));
    for (let i = 0; i < 4; i++) e.ext[i] = m.r64(a + 40 + 8 * i);
  } else {
    e.fflags = m.r32(a + 12);
    e.data = BigInt.asIntN(64, m.r64(a + 16));
    e.udata = m.r64(a + 24);
    if (layout === KEVENT64) {
      e.ext[0] = m.r64(a + 32);
      e.ext[1] = m.r64(a + 40);
    }
  }
  return e;
}

function writeEvent(m, a, layout, e) {
  m.w64(a, e.ident);
  m.w32(a + 8, (e.filter & 0xffff) | (e.flags << 16));
  if (layout === QOS) {
    m.w32(a + 12, e.qos);
    m.w64(a + 16, e.udata);
    m.w32(a + 24, e.fflags);
    m.w32(a + 28, 0);
    m.w64(a + 32, e.data);
    for (let i = 0; i < 4; i++) m.w64(a + 40 + 8 * i, e.ext[i]);
  } else {
    m.w32(a + 12, e.fflags);
    m.w64(a + 16, e.data);
    m.w64(a + 24, e.udata);
    if (layout === KEVENT64) {
      m.w64(a + 32, e.ext[0]);
      m.w64(a + 40, e.ext[1]);
    }
  }
}

const copyEvent = (e) => ({ ...e, ext: e.ext.slice() });
const same = (n, kq, e) => n.kq === kq && n.ev.ident === e.ident && n.ev.filter === e.filter
  && (((n.ev.flags | e.flags) & EV_UDATA_SPECIFIC) === 0 || n.ev.udata === e.udata);

function unitNs(fflags) {
  if (fflags & NOTE_SECONDS) return 1_000_000_000n;
  if (fflags & NOTE_USECONDS) return 1_000n;
  if (fflags & (NOTE_NSECONDS | NOTE_MACHTIME | NOTE_MACH_CONTINUOUS_TIME)) return 1n;
  return 1_000_000n;
}

function armTimer(n) {
  const f = n.ev.fflags, value = n.ev.data > 0n ? n.ev.data : 0n;
  const product = value * unitNs(f), ns = product > U64_MAX ? U64_MAX : product;
  const ms = Number(ns) / 1e6, now = performance.now();
  if (f & NOTE_ABSOLUTE) {
    const clock = f & (NOTE_MACHTIME | NOTE_MACH_CONTINUOUS_TIME) ? now : performance.timeOrigin + now;
    // Mach absolute timestamps are nanoseconds, as are mach_absolute_time() results.
    const target = f & (NOTE_MACHTIME | NOTE_MACH_CONTINUOUS_TIME) ? Number(value) / 1e6 : ms;
    n.deadline = now + Math.max(0, target - clock);
    n.interval = null;
  } else {
    n.deadline = now + ms;
    n.interval = !(n.ev.flags & EV_ONESHOT) && ns !== 0n ? ms : null;
  }
  n.active = false;
}

export class Kqueues {
  constructor(c) {
    this.c = c;
    this.notes = [];
    this.fds = new Map(); // BigInt fd -> its descriptor, so a closed/reused fd is not a kqueue.
    this.keventCb = 0n;
    this.workloopCb = 0n;
    this.deliveries = 0;
    this.servicing = new Set();
    this.msgBufs = [];
    this.workerBuf = new Map();
    this.syncWaiters = new Map(); // thread id -> workloop; only untimed NOTE_WL_SYNC_WAIT calls
  }

  isFd(kq) {
    const ent = this.fds.get(kq);
    return ent !== undefined && this.c.fds.get(Number(kq)) === ent;
  }

  apply(kq, ch) {
    if (ch.filter === EVFILT_WORKLOOP && ch.ext[1] !== 0n
        && (this.c.mem.r64(ch.ext[1]) & ch.ext[2]) !== (ch.ext[3] & ch.ext[2])) {
      return ch.fflags & NOTE_WL_IGNORE_ESTALE ? 0 : ESTALE;
    }
    let i = this.notes.findIndex((n) => same(n, kq, ch));
    if (ch.flags & EV_DELETE) {
      if (i < 0) return ENOENT;
      this.removeNote(i);
      return 0;
    }
    if (i < 0) {
      if (!(ch.flags & EV_ADD)) return ENOENT;
      const process = ch.filter === EVFILT_PROC ? this.c.kernel.rpc('proc.info', { pid: Number(ch.ident) }) : null;
      if (ch.filter === EVFILT_PROC && !process) return 3;
      const ev = copyEvent(ch);
      ev.fflags = 0;
      ev.data = 0n;
      i = this.notes.length;
      this.notes.push({ kq, ev, enabled: true, active: false, inflight: false, deadline: null, interval: null,
        procFflags: 0, procExecs: process?.execs ?? 0 });
    }
    const n = this.notes[i];
    if (ch.flags & EV_ADD) {
      n.ev.flags = ch.flags & (EV_ONESHOT | EV_CLEAR | EV_DISPATCH | EV_UDATA_SPECIFIC);
      n.ev.udata = ch.udata;
      n.ev.qos = ch.qos;
      n.ev.ext = ch.ext.slice();
      n.enabled = !(ch.flags & EV_DISABLE);
    }
    if (ch.flags & EV_ENABLE) n.enabled = true;
    if (ch.flags & EV_DISABLE) n.enabled = false;
    switch (ch.filter) {
      case EVFILT_PROC:
        n.procFflags = ch.fflags;
        n.ev.flags |= EV_CLEAR;
        break;
      case EVFILT_USER: {
        const ff = ch.fflags & NOTE_FFLAGSMASK;
        switch ((ch.fflags & NOTE_FFCTRLMASK) >>> 0) {
          case 0x4000_0000: n.ev.fflags &= ff; break;
          case 0x8000_0000: n.ev.fflags |= ff; break;
          case 0xc000_0000: n.ev.fflags = ff; break;
        }
        if (ch.fflags & NOTE_TRIGGER) n.active = true;
        break;
      }
      case EVFILT_TIMER:
        if (ch.flags & EV_ADD) {
          n.ev.fflags = ch.fflags;
          n.ev.data = ch.data;
          armTimer(n);
        }
        break;
      case EVFILT_WORKLOOP:
        n.ev.fflags = ch.fflags | (n.ev.fflags & NOTE_WL_SYNC_WAKE);
        if ((ch.fflags & NOTE_WL_THREAD_REQUEST) && (ch.flags & (EV_ADD | EV_ENABLE))) {
          n.active = true;
          n.inflight = false;
        }
        break;
      case EVFILT_MACHPORT:
        if (ch.flags & EV_ADD) n.ev.fflags = ch.fflags;
        break;
    }
    return 0;
  }

  removeNote(i) {
    const last = this.notes.pop();
    if (i < this.notes.length) this.notes[i] = last;
  }

  pump() {
    const c = this.c, now = performance.now();
    for (const n of this.notes) {
      switch (n.ev.filter) {
        case EVFILT_PROC: {
          if (n.active) break;
          const process = c.kernel.rpc('proc.info', { pid: Number(n.ev.ident) });
          if (!process) break;
          if (process.execs !== n.procExecs) {
            n.ev.fflags |= n.procFflags & NOTE_EXEC;
            n.procExecs = process.execs;
          }
          if (process.status !== null) {
            n.ev.fflags |= n.procFflags & (NOTE_EXIT | NOTE_EXITSTATUS | NOTE_EXIT_DETAIL);
            n.ev.data = n.procFflags & NOTE_EXITSTATUS ? BigInt(process.status) : 0n;
            n.ev.flags |= 0x8000 | EV_ONESHOT;
          }
          n.active = n.ev.fflags !== 0;
          break;
        }
        case EVFILT_TIMER:
          if (n.deadline !== null && n.deadline <= now) {
            n.active = true;
            n.ev.data = BigInt.asIntN(64, n.ev.data + 1n);
            n.deadline = n.interval === null ? null : now + n.interval;
          }
          break;
        case EVFILT_READ: {
          const ent = c.fds.get(Number(BigInt.asIntN(32, n.ev.ident)));
          const remaining = ent && !ent.st.isdir && !this.isFd(n.ev.ident)
            ? Math.max(0, Number(ent.bytes ? ent.bytes.length : ent.st.size) - ent.pos) : 0;
          n.ev.data = BigInt(Math.trunc(remaining));
          n.active = remaining > 0;
          break;
        }
        case EVFILT_WRITE:
          n.active = n.ev.ident === 1n || n.ev.ident === 2n;
          break;
        case EVFILT_MACHPORT:
          n.active = c.mach.ready(Number(BigInt.asUintN(32, n.ev.ident))) !== null;
          break;
      }
    }
    const ready = new Set();
    for (const n of this.notes) if (n.active && n.enabled && !n.inflight) ready.add(n.kq);
    for (const q of ready) if (this.isFd(q)) c.th.wake('Kqueue', q);
    if (ready.has(WORKQ_KQ) && this.keventCb !== 0n) {
      for (const manager of [true, false]) {
        const evs = this.collect(WORKQ_KQ, WORKER_EVENTS, true,
          (e) => Boolean(e.qos & PRIO_EVENT_MANAGER) === manager);
        if (evs.length) this.startWorker(WORKQ_KQ, evs, manager);
      }
    }
    const workloops = [...ready].filter((q) => q > 0n && !this.fds.has(q));
    workloops.sort((a, b) => a < b ? -1 : a > b ? 1 : 0);
    for (const wl of workloops) {
      if (this.workloopCb !== 0n && !this.servicing.has(wl)) {
        const evs = this.collect(wl, WORKER_EVENTS, true);
        this.servicing.add(wl);
        this.startWorker(wl, evs, false);
      }
    }
  }

  nextDeadline() {
    let deadline = null;
    for (const n of this.notes) {
      if (n.enabled && !n.inflight && n.deadline !== null && (deadline === null || n.deadline < deadline)) {
        deadline = n.deadline;
      }
    }
    return deadline;
  }

  refreshMachports() {
    for (const n of this.notes) {
      if (n.ev.filter === EVFILT_MACHPORT) {
        n.active = this.c.mach.ready(Number(BigInt.asUintN(32, n.ev.ident))) !== null;
      }
    }
  }

  machportEvents(evs, out) {
    let count = 0;
    for (const e of evs) {
      if (e.filter === EVFILT_MACHPORT) {
        const result = this.c.mach.keventReceive(Number(BigInt.asUintN(32, e.ident)), e.fflags,
          e.ext[0], e.ext[1], out);
        if (result === null) continue;
        e.fflags = result[0];
        e.data = BigInt(result[1]);
        e.ext[0] = BigInt(result[2]);
        e.ext[1] = BigInt(result[3]);
        e.ext[3] = 0n;
      }
      evs[count++] = e;
    }
    evs.length = count;
  }

  collect(kq, max, inflight, filter = () => true) {
    const out = [], gone = [];
    for (let i = 0; i < this.notes.length && out.length < max; i++) {
      const n = this.notes[i];
      if (n.kq !== kq || !n.active || !n.enabled || n.inflight || !filter(n.ev)) continue;
      const ev = copyEvent(n.ev);
      ev.flags &= ~(EV_ADD | EV_ENABLE | EV_DISABLE);
      out.push(ev);
      n.inflight = inflight;
      if (n.ev.filter === EVFILT_WORKLOOP) n.active = false;
      if (n.ev.flags & EV_DISPATCH) n.enabled = false;
      if ((n.ev.flags & (EV_CLEAR | EV_DISPATCH | EV_ONESHOT)) || n.ev.filter === EVFILT_TIMER) {
        n.active = false;
        if (n.ev.filter === EVFILT_TIMER) n.ev.data = 0n;
        if ((n.ev.filter === EVFILT_USER && (n.ev.flags & EV_CLEAR)) || n.ev.filter === EVFILT_PROC) n.ev.fflags = 0;
      }
      if (n.ev.flags & EV_ONESHOT) gone.push(i);
    }
    for (let i = gone.length - 1; i >= 0; i--) this.removeNote(gone[i]);
    return out;
  }

  startWorker(kq, evs, manager) {
    const c = this.c, m = c.mem;
    let qos = 0;
    for (const e of evs) qos = Math.max(qos, e.qos & 0x00ff_ffff);
    const pp = PRIO_NEEDS_UNBIND | (manager ? PRIO_EVENT_MANAGER : qos);
    const id = c.th.spawn(kq === WORKQ_KQ ? this.keventCb : this.workloopCb, 0n, 0n, true);
    if (evs.some((e) => e.filter === EVFILT_MACHPORT)) {
      const buf = this.msgBufs.length ? this.msgBufs.pop() : c.arena.alloc(m, WORKER_MSG_BUF);
      this.workerBuf.set(id, buf);
      this.machportEvents(evs, [buf, WORKER_MSG_BUF]);
    }
    const t = c.th.list[id], self = lin(t.self_), tsd = lin(t.tsd);
    // The pthread page stores the workloop id, list pointer, count, then 16 qos events.
    const kqp = self + 0xf8, argp = self + 0x100, np = self + 0x108, list = self + 0x2000;
    for (let i = 0; i < evs.length; i++) writeEvent(m, list + QOS * i, QOS, evs[i]);
    m.w64(kqp, kq);
    m.w64(argp, list);
    m.w32(np, evs.length);
    m.w64(tsd + 8 * 4, pp);
    if (kq === WORKQ_KQ) c.th.setArgs(id, BigInt(argp), BigInt(np));
    else {
      c.th.setArgs(id, BigInt(kqp), BigInt(argp));
      new DataView(t.state.buffer, t.state.byteOffset, t.state.byteLength).setBigUint64(16, BigInt(np), true);
    }
    t.keventReturn = [argp, np];
    this.deliveries++;
  }

  workerReturn(argp, np) {
    const c = this.c, m = c.mem;
    argp = lin(argp);
    np = lin(np);
    const kq = BigInt.asIntN(64, m.r64(argp - 8)), list = lin(m.r64(argp)), count = m.r32(np) | 0;
    this.servicing.delete(kq);
    if (this.workerBuf.has(c.th.cur)) {
      this.msgBufs.push(this.workerBuf.get(c.th.cur));
      this.workerBuf.delete(c.th.cur);
    }
    for (const n of this.notes) if (n.kq === kq) n.inflight = false;
    for (let i = 0; i < count; i++) {
      const ev = readEvent(m, list + QOS * i, QOS);
      if (this.apply(kq, ev) === 0 && ev.filter === EVFILT_WORKLOOP && (ev.fflags & NOTE_WL_SYNC_WAKE)) {
        this.wakeSyncWaiters(kq);
      }
    }
  }

  wakeSyncWaiters(kq) {
    for (const [id, q] of this.syncWaiters) {
      if (q !== kq) continue;
      const t = this.c.th.list[id];
      if (t.status === 'blocked') {
        t.status = 'runnable';
        t.woken = true;
        t.timedOut = false;
      }
      this.syncWaiters.delete(id);
    }
  }
}

function hKqueue(c) {
  const fd = c.allocFd(), zero = [0, 0];
  const ent = { path: '/dev/null', bytes: new Uint8Array(0), pos: 0,
    st: { dev: 1, mode: 0o020600, nlink: 1, ino: fd, rdev: 0, size: 0, blocks: 0,
      blksize: 4096, atime: zero, mtime: zero, ctime: zero, birthtime: zero, real: '/dev/null', isdir: false } };
  c.fds.set(fd, ent);
  c.kq.fds.set(BigInt(fd), ent);
  c.ret(fd);
}

function hKevent(c, i) {
  const k = c.kq, m = c.mem, name = c.thunks[i].name;
  const layout = name.includes('kevent64') ? KEVENT64
    : name.includes('kevent_qos') || name.includes('kevent_id') ? QOS : KEVENT;
  const kqa = BigInt.asIntN(64, c.x(0)), chl = lin(c.x(1)), nch = c.xi(2), evl = lin(c.x(3)), nev = c.xi(4);
  const flags = layout === QOS ? c.xn(7) >>> 0 : layout === KEVENT64 ? c.xn(5) >>> 0 : 0;
  const ts = layout === QOS ? 0 : lin(c.x(layout === KEVENT64 ? 6 : 5));
  const kq = flags & KEVENT_FLAG_WORKLOOP ? kqa : (flags & KEVENT_FLAG_WORKQ) || kqa === WORKQ_KQ ? WORKQ_KQ : kqa;
  if (!(flags & (KEVENT_FLAG_WORKLOOP | KEVENT_FLAG_WORKQ)) && kq !== WORKQ_KQ && !k.isFd(kq)) {
    c.fail(EBADF);
    return;
  }
  const [, timedOut] = c.th.takeWake();
  k.syncWaiters.delete(c.th.cur);
  const out = [];
  let syncWait = false;
  for (let j = 0; j < nch; j++) {
    const ch = readEvent(m, chl + layout * j, layout), error = k.apply(kq, ch);
    if (ch.filter === EVFILT_WORKLOOP && error === 0) {
      if (ch.fflags & NOTE_WL_SYNC_WAKE) k.wakeSyncWaiters(kq);
      else if ((ch.fflags & NOTE_WL_SYNC_WAIT) && !(ch.flags & EV_DELETE)) {
        syncWait = !k.notes.some((n) => n.kq === kq && n.ev.ident === ch.ident && (n.ev.fflags & NOTE_WL_SYNC_WAKE));
      }
    }
    if (error || (ch.flags & EV_RECEIPT)) {
      ch.flags = EV_ERROR;
      ch.data = BigInt(error);
      if (out.length < nev) out.push(ch);
      else if (error) { c.fail(error); return; }
    }
  }
  if (syncWait) {
    c.vm.setX(2, 0n);
    k.syncWaiters.set(c.th.cur, kq);
    c.th.block('Kqueue', kq);
    return;
  }
  if (nch > 0) k.pump();
  if (!(flags & KEVENT_FLAG_ERROR_EVENTS) && out.length < nev) {
    k.refreshMachports();
    const evs = k.collect(kq, nev - out.length, false);
    if (evs.some((e) => e.filter === EVFILT_MACHPORT)) {
      const dout = layout === QOS ? lin(c.x(5)) : 0, davail = layout === QOS ? lin(c.x(6)) : 0;
      const buf = dout && davail ? [dout, Number(m.r64(davail))] : [0, 0];
      k.machportEvents(evs, buf);
      if (dout && davail) m.w64(davail, buf[1]);
    }
    for (const ev of evs) out.push(ev);
  }
  const immediate = (flags & (KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS)) || kq === WORKQ_KQ || nev <= 0
    || (ts !== 0 && m.r64(ts) === 0n && m.r64(ts + 8) === 0n);
  if (out.length === 0 && !immediate && !timedOut) {
    const deadline = ts === 0 ? null : performance.now() + Number(m.r64(ts)) * 1000 + Number(m.r64(ts + 8)) / 1e6;
    c.vm.setX(2, 0n);
    c.th.block('Kqueue', kq, deadline);
    return;
  }
  for (let j = 0; j < out.length; j++) writeEvent(m, evl + layout * j, layout, out[j]);
  c.ret(out.length);
}

function hWorkqSetup(c) {
  const cfg = lin(c.x(0));
  c.kq.keventCb = c.mem.r64(cfg + 8);
  c.kq.workloopCb = c.mem.r64(cfg + 16);
  c.th.setWorkqCb(c.mem.r64(cfg + 24));
  c.ret(0);
}

function hWorkqInit(c, i) {
  c.th.setWorkqCb(c.x(0));
  c.kq.keventCb = c.x(1);
  c.kq.workloopCb = c.thunks[i].name.includes('workloop') ? c.x(2) : 0n;
  c.ret(0);
}

export function handler(b) {
  switch (b) {
    case 'kqueue': return hKqueue;
    case 'kevent': case 'kevent64': case 'kevent_qos': case 'kevent_id': return hKevent;
    case 'pthread_workqueue_setup': return hWorkqSetup;
    case 'pthread_workqueue_init_with_kevent': case 'pthread_workqueue_init_with_workloop': return hWorkqInit;
    default: return null;
  }
}
