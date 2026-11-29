// Green threads on the worker: budget preemption and restartable blocking svc, matching a64sim/thread.rs.
import { STATE, STATE_SIZE, K_SP, K_PC, K_HALT, K_FPCR, K_TPIDRRO, K_MONITOR, K_BUDGET } from './vm.js';

export const SLICE = 20_000;
export const THREAD_EXIT_PC = 0xffff_ffe0n;
const STACK_SIZE = 1 << 20;
const after = (s, ns) => performance.now() + Math.max(0, Number(s)) * 1000 + Math.max(0, Number(ns)) / 1e6;
const realtime = (s, ns) => performance.now() + Math.max(0, Number(s) * 1000 + Number(ns) / 1e6 - Date.now());

export class Threads {
  constructor(c) {
    this.c = c;
    this.list = [];
    this.cur = 0;
    this.sems = new Map();
    this.nextSem = 0;
    this.wqFunc = 0n;
    this.freeStacks = [];
    this.switches = 0;
  }
  get current() { return this.list[this.cur]; }
  addMain() {
    const c = this.c;
    this.list.push(this.makeThread(c.self_, c.stackTop, c.stackSize, 0x303));
  }
  makeThread(self_, stackTop, stackSize, port, worker = false) {
    return { self_, tsd: self_ + 0x1000, errno: self_ + 0x800, stackTop, stackSize, port, worker,
      state: new Uint8Array(STATE_SIZE), status: 'runnable', loops: 0, woken: false, timedOut: false,
      cond: null, retval: 0n, keventReturn: null, deadline: null, wait: null, key: 0 };
  }
  switchTo(to) {
    const c = this.c, m = c.mem;
    if (this.cur !== to) {
      this.current.state.set(m.bytes(STATE, STATE_SIZE));
      m.write(STATE, this.list[to].state);
      this.cur = to;
      this.switches++;
      m.w64(STATE + K_MONITOR, -1n);
    }
    const t = this.current;
    Object.assign(c, { self_: t.self_, tsd: t.tsd, errnoAt: t.errno, stackTop: t.stackTop, stackSize: t.stackSize });
    c.vm.stackTop = t.stackTop;
  }
  schedule(owner) {
    for (;;) {
      const kernel = this.c.kernel;
      if (kernel.signal) this.c.exitProcess(-kernel.signal);
      if (kernel.takeBell()) this.wake('Mach');
      this.c.kq.pump();
      const now = performance.now();
      for (const t of this.list) {
        if (t.status === 'blocked' && t.deadline !== null && t.deadline <= now) {
          t.status = 'runnable'; t.timedOut = true;
        }
      }
      const start = this.cur, n = this.list.length;
      for (let k = 1; k <= n; k++) {
        const i = (start + k) % n, t = this.list[i];
        if (t.status === 'runnable' && (i === owner || t.loops === 0)) {
          this.switchTo(i);
          this.c.mem.w32(STATE + K_BUDGET, SLICE);
          return;
        }
      }
      let deadline = this.c.kq.nextDeadline();
      for (let i = 0; i < n; i++) {
        const t = this.list[i];
        if ((i === owner || t.loops === 0) && t.status === 'blocked' && t.deadline !== null)
          deadline = deadline === null ? t.deadline : Math.min(deadline, t.deadline);
      }
      if (deadline !== null) {
        kernel.wait(Math.max(0, deadline - performance.now()));
        continue;
      }
      if (kernel.processCount > 1) { kernel.wait(); continue; }
      if (this.list.every(t => t.status === 'done')) {
        if (this.c.kq.keventCb === 0n) this.c.exitProcess(0);
        kernel.wait();
        continue;
      }
      throw new Error('every guest thread is blocked for good:' + this.list.map((t, i) =>
        t.status === 'done' ? '' : `\n  thread ${i}${t.worker ? ' (workqueue)' : ''}: ${t.status} ${t.wait}(${t.key})${i !== owner && t.loops ? ' (inside a host callback below)' : ''}`).join(''));
    }
  }
  block(kind, key = 0, deadline = null) {
    const t = this.current, c = this.c;
    Object.assign(t, { status: 'blocked', wait: kind, key: String(key), deadline, woken: false, timedOut: false });
    c.vm.setPc(c.vm.pc() - 4n);
    c.mem.w32(STATE + K_HALT, 1);
  }
  wake(kind, key = 0, n = Infinity) {
    let count = 0;
    for (const t of this.list) {
      if (count === n) break;
      if (t.status === 'blocked' && t.wait === kind && t.key === String(key)) {
        t.status = 'runnable'; t.woken = true; count++;
      }
    }
    return count;
  }
  takeWake() {
    const t = this.current, r = [t.woken, t.timedOut];
    t.woken = false; t.timedOut = false;
    return r;
  }
  yieldNow() {
    this.c.mem.w32(STATE + K_BUDGET, 0);
    this.c.mem.w32(STATE + K_HALT, 1);
  }
  spawn(pc, arg = 0n, arg1 = 0n, worker = false) {
    const c = this.c, m = c.mem;
    let self_, stack;
    if (this.freeStacks.length) {
      [self_, stack] = this.freeStacks.pop();
      m.bytes(self_, 0x4000).fill(0);
    } else {
      self_ = c.arena.alloc(m, 0x4000); stack = c.arena.alloc(m, STACK_SIZE);
    }
    const id = this.list.length, port = 0x10_0003 + 0x100 * id;
    c.mach.kernelName(port);
    const top = Math.floor((stack + STACK_SIZE - 0x100) / 16) * 16;
    const t = this.makeThread(self_, top, STACK_SIZE, port, worker);
    m.w64(t.tsd, self_); m.w64(t.tsd + 8, t.errno); m.w64(t.tsd + 24, port);
    const dv = new DataView(t.state.buffer);
    for (const [off, v] of [[0, arg], [8, arg1], [240, THREAD_EXIT_PC], [K_SP, top], [K_PC, pc],
      [K_TPIDRRO, t.tsd], [K_MONITOR, -1n]]) dv.setBigUint64(off, BigInt.asUintN(64, BigInt(v)), true);
    dv.setUint32(K_FPCR, m.r32(STATE + K_FPCR), true);
    this.list.push(t);
    return id;
  }
  setArgs(id, a0, a1) {
    const dv = new DataView(this.list[id].state.buffer);
    dv.setBigUint64(0, BigInt(a0), true); dv.setBigUint64(8, BigInt(a1), true);
  }
  setWorkqCb(f) { this.wqFunc = BigInt(f); }
  byPthread(p) { return this.list.findLastIndex(t => BigInt(t.self_) === BigInt(p)); }
  end(t, rv) {
    t.status = 'done'; t.retval = rv;
    this.freeStacks.push([t.self_, Math.floor((t.stackTop - t.stackSize + 0x100) / 0x4000) * 0x4000]);
    this.wake('Join', this.list.indexOf(t));
  }
  finishCurrent() {
    const t = this.current;
    if (t.keventReturn) {
      const [argp, np] = t.keventReturn;
      t.keventReturn = null; this.c.kq.workerReturn(argp, np);
    }
    this.end(t, this.c.x(0));
  }
  mutexTry(a) {
    const m = this.c.mem, me = this.cur + 1, owner = m.r32(a + 8);
    if (owner === 0) { m.w32(a + 8, me); m.w32(a + 12, 1); return 0; }
    if (owner === me) {
      const type = m.r32(a + 20) === 0x4d555458 ? m.r32(a + 16) : m.r64(a) === 0x32aaaba2n ? 2 : 0;
      if (type === 2) { m.w32(a + 12, m.r32(a + 12) + 1); return 0; }
      return 11; // EDEADLK
    }
    return null;
  }
  mutexRelease(a, all = false) {
    const m = this.c.mem, n = m.r32(a + 12);
    if (!all && n > 1) { m.w32(a + 12, n - 1); return 1; }
    m.w32(a + 8, 0); m.w32(a + 12, 0); this.wake('Mutex', a, 1);
    return n;
  }
  semSignal(s, all = false) {
    if (!this.sems.has(s)) return false;
    if (this.wake('Semaphore', s, all ? Infinity : 1) === 0 && !all) this.sems.set(s, this.sems.get(s) + 1);
    return true;
  }
}

function h_create(c) {
  const out = c.x(0), id = c.th.spawn(c.x(2), c.x(3));
  if (out) c.mem.w64(out, c.th.list[id].self_);
  c.ret(0);
}
function h_exit(c) {
  if (c.th.current.loops > 1) throw new Error('pthread_exit inside a host callback is not supported');
  c.th.end(c.th.current, c.x(0)); c.mem.w32(STATE + K_HALT, 1);
}
function h_join(c) {
  const id = c.th.byPthread(c.x(0));
  if (id < 0) { c.ret(3); return; }
  c.th.takeWake();
  const t = c.th.list[id];
  if (t.status !== 'done') { c.th.block('Join', id); return; }
  if (c.x(1)) c.mem.w64(c.x(1), t.retval);
  c.ret(0);
}
function threadIndex(c, p) { const i = c.th.byPthread(p); return i < 0 ? c.th.cur : i; }
function h_thread_port(c, i) {
  c.ret(c.th.list[c.thunks[i].name.includes('mach_thread_np') ? threadIndex(c, c.x(0)) : c.th.cur].port);
}
function h_threadid(c) {
  if (c.x(1)) c.mem.w64(c.x(1), 0x1000 + (c.x(0) ? threadIndex(c, c.x(0)) : c.th.cur));
  c.ret(0);
}
function h_mutexattr(c, i) {
  const name = c.thunks[i].name, a = c.xn(0), m = c.mem;
  if (name.endsWith('_init')) { m.w64(a, 0x4d545841); m.w32(a + 8, 0); }
  else if (name.endsWith('settype')) m.w32(a + 8, c.xn(1));
  else if (name.endsWith('gettype') && c.x(1)) m.w32(c.x(1), m.r32(a + 8));
  c.ret(0);
}
function h_mutex_init(c) {
  const a = c.xn(0), attr = c.xn(1), m = c.mem;
  m.w64(a, 0x4d555458); m.w64(a + 8, 0); m.w32(a + 16, attr ? m.r32(attr + 8) : 0); m.w32(a + 20, 0x4d555458);
  c.ret(0);
}
function h_mutex_lock(c, i) {
  const a = c.xn(0); c.th.takeWake();
  const r = c.th.mutexTry(a);
  if (r !== null) c.ret(r);
  else if (c.thunks[i].name.includes('trylock')) c.ret(16);
  else c.th.block('Mutex', a);
}
function h_mutex_unlock(c) {
  const a = c.xn(0);
  if (c.mem.r32(a + 8) !== c.th.cur + 1) { c.ret(1); return; }
  c.th.mutexRelease(a); c.ret(0);
}
function h_cond_wait(c, i) {
  const name = c.thunks[i].name, cv = c.xn(0), mx = c.xn(1), ts = c.xn(2), th = c.th, t = th.current, m = c.mem;
  const [woken, timedOut] = th.takeWake();
  if (t.cond === null) {
    if (m.r32(mx + 8) !== th.cur + 1) { c.ret(1); return; }
    const count = th.mutexRelease(mx, true);
    t.cond = [mx, count];
    const deadline = !ts || name.endsWith('cond_wait') ? null :
      (name.includes('relative') ? after : realtime)(BigInt.asIntN(64, m.r64(ts)), BigInt.asIntN(64, m.r64(ts + 8)));
    th.block('Cond', cv, deadline);
  } else {
    const [a, count] = t.cond;
    if (woken || timedOut) t.timedOut = timedOut;
    const owner = m.r32(a + 8);
    if (owner !== 0 && owner !== th.cur + 1) {
      const to = t.timedOut; th.block('Mutex', a); t.timedOut = to; return;
    }
    const to = t.timedOut;
    m.w32(a + 8, th.cur + 1); m.w32(a + 12, count); t.cond = null; t.timedOut = false;
    c.ret(to ? 60 : 0);
  }
}
function h_cond_signal(c, i) { c.th.wake('Cond', c.xn(0), c.thunks[i].name.includes('broadcast') ? Infinity : 1); c.ret(0); }
function h_rwlock(c, i) {
  const n = c.thunks[i].name, a = c.xn(0), m = c.mem, th = c.th, me = th.cur + 1;
  const w = m.r32(a + 8), r = m.r32(a + 12); th.takeWake();
  if (n.includes('unlock')) {
    if (w === me) m.w32(a + 8, 0); else if (r > 0) m.w32(a + 12, r - 1);
    th.wake('RwLock', a); c.ret(0);
  } else if (n.includes('rdlock') || n.includes('wrlock')) {
    if (w === 0 && (n.includes('rdlock') || r === 0)) {
      if (n.includes('rdlock')) m.w32(a + 12, r + 1); else m.w32(a + 8, me);
      c.ret(0);
    } else if (n.includes('try')) c.ret(16);
    else th.block('RwLock', a);
  } else c.ret(0);
}
function h_unfair(c, i) {
  const n = c.thunks[i].name, a = c.xn(0), m = c.mem, th = c.th, me = th.current.port, held = m.r32(a);
  th.takeWake();
  if (n.includes('recursive')) {
    const count = m.r32(a + 4);
    if (n.includes('unlock')) {
      if (count > 0) m.w32(a + 4, count - 1); else { m.w32(a, 0); th.wake('UnfairLock', a, 1); }
      c.ret(1);
    } else if (held === me) { m.w32(a + 4, count + 1); c.ret(1); }
    else if (held === 0) { m.w32(a, me); c.ret(1); }
    else if (n.includes('trylock')) c.ret(0);
    else th.block('UnfairLock', a);
  } else if (n.includes('unlock')) { m.w32(a, 0); th.wake('UnfairLock', a, 1); c.ret(0); }
  else if (n.includes('trylock')) { if (held === 0) m.w32(a, me); c.ret(held === 0 ? 1 : 0); }
  else if (n.includes('assert')) c.ret(0);
  else if (held === 0) { m.w32(a, n.includes('no_tsd') ? c.xn(2) : me); c.ret(0); }
  else if (held === me) throw new Error(`${n}: lock 0x${a.toString(16)} already held by this thread (deadlock)`);
  else th.block('UnfairLock', a);
}
function ulockError(c, op, e) { if (op & 0x1000000) c.ret(-e); else c.fail(e); }
function h_ulock_wait(c, i) {
  const op = c.xn(0), a = c.xn(1), v = c.x(2), to = c.xn(3), [woken, timedOut] = c.th.takeWake();
  if (timedOut) { ulockError(c, op, 60); return; }
  if (woken) { c.ret(0); return; }
  const wide = [5, 6].includes(op & 255);
  if ((wide ? c.mem.r64(a) : BigInt(c.mem.r32(a))) !== (wide ? v : v & 0xffffffffn)) { c.ret(0); return; }
  c.th.block('Ulock', a, to ? performance.now() + to / (c.thunks[i].name.includes('wait2') ? 1e6 : 1000) : null);
}
function h_ulock_wake(c) {
  const op = c.xn(0), a = c.xn(1), who = c.xn(2);
  let count;
  if (op & 0x200) {
    const t = c.th.list.find(t => t.port === who && t.status === 'blocked' && t.wait === 'Ulock' && t.key === String(a));
    count = t ? 1 : 0;
    if (t) { t.status = 'runnable'; t.woken = true; }
  } else count = c.th.wake('Ulock', a, op & 0x100 ? Infinity : 1);
  if (count) c.ret(0); else ulockError(c, op, 2);
}
function h_sem_create(c) { const s = 0x50003 + 0x100 * c.th.nextSem++; c.th.sems.set(s, c.xi(3)); c.mem.w32(c.x(1), s); c.ret(0); }
function h_sem_destroy(c) { c.th.sems.delete(c.xn(1)); c.ret(0); }
function h_sem_signal(c, i) { c.ret(c.th.semSignal(c.xn(0), c.thunks[i].name.includes('_all')) ? 0 : 4); }
function h_sem_wait(c, i) {
  const n = c.thunks[i].name, s = c.xn(0), [woken, timedOut] = c.th.takeWake();
  if (woken) { c.ret(0); return; }
  if (timedOut) { c.ret(49); return; }
  const signal = n.includes('_signal');
  if (signal) c.th.semSignal(c.xn(1));
  if (!c.th.sems.has(s)) { c.ret(4); return; }
  const value = c.th.sems.get(s);
  if (value > 0) { c.th.sems.set(s, value - 1); c.ret(0); return; }
  let deadline = null;
  if (n.includes('timedwait')) {
    const k = signal ? 2 : 1, ts = c.x(k);
    const sec = Number(ts & 0xffffffffn), ns = n.endsWith('_trap') ? c.xi(k + 1) : Number(BigInt.asIntN(32, ts >> 32n));
    if (!sec && !ns) { c.ret(49); return; }
    deadline = after(sec, ns);
  }
  if (signal) c.vm.setX(1, 0n);
  c.th.block('Semaphore', s, deadline);
}
function h_sleep(c) {
  const [, timedOut] = c.th.takeWake();
  if (timedOut) { c.fail(60); return; }
  c.th.block('Sleep', 0, !c.x(2) ? null : (c.x(3) ? after : realtime)(BigInt.asIntN(64, c.x(4)), BigInt.asIntN(64, c.x(5))));
}
function h_wait_until(c) {
  const [, timedOut] = c.th.takeWake(), now = c.nowNs(), d = c.x(0);
  if (timedOut || d <= now) { c.ret(0); return; }
  c.th.block('Sleep', 0, performance.now() + Number(d - now) / 1e6);
}
function h_addthreads(c) {
  if (!c.th.wqFunc) { c.ret(45); return; }
  const n = c.xi(0), prio = c.x(1);
  for (let k = 0; k < n; k++) {
    const id = c.th.spawn(c.th.wqFunc, prio, 0n, true);
    c.mem.w64(c.th.list[id].tsd + 32, prio);
  }
  c.ret(0);
}
const qosClasses = [0, 5, 9, 0x11, 0x15, 0x19, 0x21];
function h_qos_encode(c) {
  const q = Math.max(0, qosClasses.indexOf(c.xn(0) >>> 0));
  c.ret(((c.xn(2) & 0xff000000) | (q ? 1 << (8 + q - 1) : 0) | ((c.xi(1) - 1) & 255)) >>> 0);
}
function h_qos_decode(c) {
  const pp = c.xn(0), bits = (pp & 0x003fff00) >>> 8;
  const q = bits ? 32 - Math.clz32(bits & -bits) : 0;
  if (c.x(1)) c.mem.w32(c.x(1), ((pp << 24) >> 24) + 1);
  if (c.x(2)) c.mem.w64(c.x(2), BigInt(pp >>> 0) & 0xff000000n);
  c.ret(qosClasses[q] ?? 0);
}
const handlers = {
  pthread_create: h_create, pthread_create_suspended_np: h_create, pthread_create_from_mach_thread: h_create,
  pthread_exit: h_exit, pthread_join: h_join, pthread_detach: c => c.ret(0), pthread_self: c => c.ret(c.self_),
  pthread_main_np: c => c.ret(c.th.cur === 0 ? 1 : 0), pthread_main_thread_np: c => c.ret(c.th.list[0].self_),
  pthread_is_threaded_np: c => c.ret(c.th.list.length > 1 ? 1 : 0), mach_thread_self: h_thread_port,
  thread_self_trap: h_thread_port, pthread_mach_thread_np: h_thread_port, pthread_threadid_np: h_threadid,
  thread_selfid: c => c.ret(0x1000 + c.th.cur),
  pthread_mutexattr_init: h_mutexattr, pthread_mutexattr_settype: h_mutexattr, pthread_mutexattr_gettype: h_mutexattr,
  pthread_mutex_init: h_mutex_init, pthread_mutex_lock: h_mutex_lock, pthread_mutex_trylock: h_mutex_lock, pthread_mutex_unlock: h_mutex_unlock,
  pthread_cond_wait: h_cond_wait, pthread_cond_timedwait: h_cond_wait, pthread_cond_timedwait_relative_np: h_cond_wait,
  pthread_cond_signal: h_cond_signal, pthread_cond_broadcast: h_cond_signal, pthread_cond_signal_thread_np: h_cond_signal,
  ulock_wait: h_ulock_wait, ulock_wait2: h_ulock_wait, ulock_wake: h_ulock_wake,
  semaphore_create: h_sem_create, semaphore_destroy: h_sem_destroy,
  semwait_signal: h_sleep, mach_wait_until: h_wait_until,
  pthread_workqueue_supported: c => c.ret(0xd3), pthread_workqueue_init: c => { c.th.setWorkqCb(c.x(0)); c.ret(0); },
  pthread_workqueue_addthreads: h_addthreads, pthread_qos_class_encode: h_qos_encode, pthread_qos_class_decode: h_qos_decode,
};
export function handler(b) {
  if (handlers[b]) return handlers[b];
  if (['sched_yield', 'pthread_yield_np', 'thread_switch', 'swtch_pri', 'swtch'].includes(b))
    return c => { c.th.yieldNow(); c.ret(0); };
  if (b.startsWith('pthread_rwlock_')) return h_rwlock;
  if (b.startsWith('os_unfair_lock') || b.startsWith('os_unfair_recursive_lock')) return h_unfair;
  if (['semaphore_signal', 'semaphore_signal_trap', 'semaphore_signal_all', 'semaphore_signal_all_trap'].includes(b)) return h_sem_signal;
  if (['semaphore_wait', 'semaphore_wait_trap', 'semaphore_timedwait', 'semaphore_timedwait_trap', 'semaphore_wait_signal',
    'semaphore_wait_signal_trap', 'semaphore_timedwait_signal', 'semaphore_timedwait_signal_trap'].includes(b)) return h_sem_wait;
  return null;
}
