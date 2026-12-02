// Session kernel: one guest Worker/memory per process, a shared Mach broker, and shared atomic doorbells.
import { MachBroker } from './mach-broker.js';
import { encode } from './kernel-client.js';
const MEMORY_BYTES = 16 * 2 ** 30;
const post = m => self.postMessage(m);

class Session {
  constructor(request) {
    this.request = request;
    this.started = performance.now();
    this.procs = new Map();
    this.nextPid = 4242;
    this.nextReply = 0;
    this.replies = new Map();
    this.peakProcesses = 0;
    this.closed = false;
    this.mach = new MachBroker(pid => this.ring(pid));
  }
  ring(pid) {
    const p = this.procs.get(pid);
    if (!p || p.status !== null) return;
    Atomics.add(p.bell, 0, 1); Atomics.notify(p.bell, 0);
  }
  ringAll() { for (const pid of this.procs.keys()) this.ring(pid); }
  counts() {
    const alive = [...this.procs.values()].filter(p => p.status === null).length;
    this.peakProcesses = Math.max(this.peakProcesses, alive);
    for (const p of this.procs.values()) Atomics.store(p.bell, 3, alive);
  }
  async start() {
    const path = `/bin/${this.request.program}`;
    await this.create({ path, argv: [path, ...this.request.args], env: null, files: null, flags: 0 }, 0);
  }
  async create(spec, parent) {
    const pid = this.nextPid++, doorbell = new SharedArrayBuffer(16), bell = new Int32Array(doorbell);
    const p = { pid, parent, path: spec.path, spec, doorbell, bell, status: null, reaped: false,
      suspended: Boolean(spec.flags & 0x80), execs: 0, stats: {}, images: [], worker: null };
    Atomics.store(bell, 2, p.suspended ? 1 : 0);
    this.procs.set(pid, p); this.counts();
    if (parent) {
      const boot = spec.special?.find(([which]) => which === 4)?.[1] ?? 0x603;
      await this.mach.inherit(parent, pid, boot);
    }
    this.launch(p);
    return pid;
  }
  launch(p) {
    const worker = new Worker('main.js', { type: 'module' });
    p.worker = worker;
    worker.onmessage = ({ data }) => {
      if (!this.closed && p.worker === worker) this.message(p, data).catch(error => this.fail(error));
    };
    worker.onerror = event => { event.preventDefault(); this.fail(new Error(`process ${p.pid}: ${event.message}`)); };
    const name = p.spec.path.slice(p.spec.path.lastIndexOf('/') + 1);
    worker.postMessage({ program: name, path: p.spec.path, args: p.spec.argv?.slice(1) ?? [],
      argv: p.spec.argv, env: p.spec.env, files: p.spec.files, pid: p.pid, ppid: p.parent || 1,
      doorbell: p.doorbell, trace: this.request.trace, cache: this.request.cache });
  }
  reply(mailbox, result) {
    const data = encode(result), control = new Int32Array(mailbox, 0, 4);
    if (data.length > mailbox.byteLength - 16) {
      const token = ++this.nextReply;
      this.replies.set(token, data);
      Atomics.store(control, 1, data.length); Atomics.store(control, 2, token); Atomics.store(control, 0, 2);
    } else {
      new Uint8Array(mailbox, 16, data.length).set(data);
      Atomics.store(control, 1, data.length); Atomics.store(control, 0, 1);
    }
    Atomics.notify(control, 0);
  }
  oversizedReply(m) {
    const data = this.replies.get(m.token), control = new Int32Array(m.mailbox, 0, 4);
    if (!data) { this.reply(m.mailbox, { ok: false, error: 'expired kernel reply' }); return; }
    if (data.length > m.mailbox.byteLength - 16) throw new Error('kernel reply buffer is too small');
    this.replies.delete(m.token);
    new Uint8Array(m.mailbox, 16, data.length).set(data);
    Atomics.store(control, 1, data.length); Atomics.store(control, 0, 1); Atomics.notify(control, 0);
  }
  async message(p, m) {
    if (m.type === 'kernel') {
      try { this.reply(m.mailbox, { ok: true, value: await this.call(p, m.op, m.args) }); }
      catch (error) { this.reply(m.mailbox, { ok: false, error: error.stack || String(error) }); }
      return;
    }
    if (m.type === 'kernel-reply') { this.oversizedReply(m); return; }
    if (m.type === 'process-ready') {
      p.stats = m.stats;
      post({ type: 'process-ready', pid: p.pid, parent: p.parent, stats: m.stats });
      return;
    }
    if (m.type === 'exec') {
      if (!p.pendingExec) throw new Error('process requested exec without an accepted image');
      p.worker.terminate(); p.worker = null;
      p.spec = p.pendingExec; p.pendingExec = null;
      this.launch(p);
      p.images.push(m.stats);
      return;
    }
    if (m.type === 'error') { this.fail(new Error(`process ${p.pid}: ${m.message}`), m.stats); return; }
    if (m.type === 'exit') {
      p.stats = m.stats;
      await this.exit(p, m.status < 0 ? -m.status : (m.status & 255) << 8);
      if (!p.parent) {
        const processes = [...this.procs.values()].map(proc => ({ pid: proc.pid, parent: proc.parent, path: proc.path,
          status: proc.status, execs: proc.execs, images: proc.images, ...proc.stats }));
        const stats = { ...m.stats, totalMs: performance.now() - this.started, processes,
          peakProcesses: this.peakProcesses, peakMemory64Bytes: this.peakProcesses * MEMORY_BYTES };
        post({ type: 'exit', status: m.status, stats }); this.stop();
      }
      return;
    }
    post({ ...m, pid: p.pid });
  }
  async exit(p, status) {
    if (p.status !== null) return;
    p.status = status; p.suspended = false;
    p.worker?.terminate(); p.worker = null;
    await this.mach.exit(p.pid);
    this.counts(); this.ringAll();
  }
  info(p) {
    return p ? { pid: p.pid, parent: p.parent || 1, path: p.path, status: p.status,
      suspended: p.suspended, reaped: p.reaped, execs: p.execs } : null;
  }
  async call(p, op, args = {}) {
    switch (op) {
      case 'mach.begin': return this.mach.begin(p.pid);
      case 'mach.commit': await this.mach.commit(p.pid, args); return null;
      case 'proc.spawn': return { errno: 0, pid: await this.create(args, p.pid) };
      case 'proc.exec': {
        const boot = args.special?.find(([which]) => which === 4)?.[1] ?? 0x603;
        await this.mach.exec(p.pid, boot);
        p.path = args.path; p.execs++; p.pendingExec = args;
        this.ringAll(); return { errno: 0 };
      }
      case 'proc.wait': {
        const children = [...this.procs.values()].filter(child => child.parent === p.pid && !child.reaped
          && (args.pid <= 0 || child.pid === args.pid));
        if (!children.length) return { errno: 10, pid: -1, status: 0, waiting: false };
        const child = children.find(child => child.status !== null);
        if (child) { child.reaped = true; return { errno: 0, pid: child.pid, status: child.status, waiting: false }; }
        return { errno: 0, pid: 0, status: 0, waiting: !(args.options & 1) };
      }
      case 'proc.kill': {
        const target = this.procs.get(args.pid === 0 ? p.pid : args.pid);
        if (!target || target.status !== null) return 3;
        const signal = args.signal;
        if (signal === 0) return 0;
        if (signal === 19) { target.suspended = false; Atomics.store(target.bell, 2, 0); }
        else if (![16, 20, 28, 29].includes(signal)) Atomics.store(target.bell, 1, signal);
        this.ring(target.pid); return 0;
      }
      case 'proc.resume': {
        const target = this.procs.get(args.pid);
        if (!target || target.status !== null) return 3;
        target.suspended = false; Atomics.store(target.bell, 2, 0); this.ring(target.pid); return 0;
      }
      case 'proc.info': return this.info(this.procs.get(args.pid || p.pid));
      case 'proc.list': return [...this.procs.values()].map(proc => this.info(proc));
      default: throw new Error(`unknown kernel operation ${op}`);
    }
  }
  fail(error, stats = {}) {
    if (this.closed) return;
    post({ type: 'error', message: error.stack || String(error), stats: { ...stats, totalMs: performance.now() - this.started } });
    this.stop();
  }
  stop() {
    this.closed = true;
    for (const p of this.procs.values()) { p.worker?.terminate(); p.worker = null; }
    this.replies.clear();
  }
}
let session;
self.onmessage = ({ data }) => {
  session?.stop(); session = new Session(data); session.start().catch(error => session.fail(error));
};
