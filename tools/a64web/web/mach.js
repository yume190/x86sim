// Shared Mach IPC, ported from tools/a64sim/src/mach.rs. Messages own the rights copied out of the sender's
// name space until receive gives them names again. Each task has its own names; ports and queues are global.

const MOVE_RECEIVE = 16, MOVE_SEND = 17, MOVE_SEND_ONCE = 18, COPY_SEND = 19, MAKE_SEND = 20, MAKE_SEND_ONCE = 21;
const RIGHT_SEND = 0, RIGHT_RECEIVE = 1, RIGHT_SEND_ONCE = 2, RIGHT_PORT_SET = 3, RIGHT_DEAD_NAME = 4;
const SUCCESS = 0, INVALID_ARGUMENT = 4, ALREADY_IN_SET = 11, NOT_IN_SET = 12, NAME_EXISTS = 13, INVALID_NAME = 15,
  INVALID_RIGHT = 17, INVALID_VALUE = 18;
const SEND_MSG = 1n, RCV_MSG = 2n, RCV_LARGE = 4n, RCV_LARGE_IDENTITY = 8n, RCV_TIMEOUT = 0x100n,
  MSG_VECTOR = 0x1_0000_0000n;
const SEND_TOO_SMALL = 0x10000008, SEND_INVALID_DEST = 0x10000003, SEND_INVALID_REPLY = 0x10000009,
  SEND_INVALID_RIGHT = 0x1000000a, SEND_INVALID_TYPE = 0x1000000f;
const RCV_INVALID_NAME = 0x10004002, RCV_TIMED_OUT = 0x10004003, RCV_TOO_LARGE = 0x10004004;
const COMPLEX = 0x80000000, PORT_DEAD = 0xffffffff, NAME_BASE = 0x01000003;
const NOTIFY_SEND_POSSIBLE = 0x42, NOTIFY_PORT_DESTROYED = 0x45, NOTIFY_NO_SENDERS = 0x46,
  NOTIFY_SEND_ONCE = 0x47, NOTIFY_DEAD_NAME = 0x48;
const low = (n) => Number(BigInt.asUintN(32, n));
const view = (b) => new DataView(b.buffer, b.byteOffset, b.byteLength);
const rd32 = (b, o) => view(b).getUint32(o, true);
const wr32 = (b, o, v) => view(b).setUint32(o, v >>> 0, true);
const rd64 = (b, o) => view(b).getBigUint64(o, true);
const wr64 = (b, o, v) => view(b).setBigUint64(o, BigInt(v), true);
const disposition = (r) => r ? r[1] : 0;
const entry = (fields = {}) => ({ port: null, set: null, recv: false, send: 0, sonce: false, dead: 0, ...fields });
const empty = (e) => !e.recv && !e.send && !e.sonce && !e.dead && e.set === null;
const thunkName = (c, i) => c.thunks[i].name;
const STATE_FIELDS = ['ports', 'sets', 'names', 'byPort', 'nextName', 'cur', 'spaces', 'registered', 'order', 'sent'];

function notificationBody(value) {
  const b = new Uint8Array(12);
  b[4] = 1; // NDR_record, little endian
  wr32(b, 8, value);
  return b;
}
function header(id, body) {
  const b = new Uint8Array(24 + body.length);
  wr32(b, 0, MOVE_SEND_ONCE);
  wr32(b, 4, b.length);
  wr32(b, 20, id);
  b.set(body, 24);
  return b;
}
function trailerSize(opts) {
  const n = Number((opts >> 24n) & 15n);
  return n === 0 ? 8 : n === 1 ? 12 : n === 2 ? 20 : n === 3 ? 52 : n === 4 ? 60 : n <= 7 ? 68 : 72;
}

export class Mach {
  constructor(c) {
    this.c = c;
    this.ports = [];
    this.sets = [];
    this.names = new Map();
    this.byPort = new Map();
    this.nextName = 0;
    this.cur = c.pid ?? 4242;
    this.spaces = new Map();
    this.registered = new Map();
    this.rung = new Set();
    this.active = false;
    this.initializing = true;
    this.order = 0;
    this.sent = 0;
    this.migReply = new Map();
    this.specialReply = new Map();
    this.deadlines = new Map();
    for (const name of [0x203, 0x303, 0x403, 0x603]) this.kernelName(name);
    this.initializing = false;
  }

  // Only IPC data crosses the broker boundary. Guest memory and per-thread state stay in this Worker.
  exportState() {
    const state = {};
    for (const key of STATE_FIELDS) state[key] = this[key];
    return state;
  }
  importState(state) {
    for (const key of STATE_FIELDS) this[key] = state[key];
  }
  withKernel(fn) {
    if (!this.c.kernel || this.active || this.initializing) return fn();
    const state = this.c.kernel.rpc('mach.begin', {});
    this.active = true;
    this.rung.clear();
    try {
      this.importState(state);
      this.enter(this.c.pid);
      return fn();
    } finally {
      try {
        this.c.kernel.rpc('mach.commit', { state: this.exportState(), rung: [...this.rung] });
      } finally {
        this.active = false;
        this.rung.clear();
      }
    }
  }
  enter(pid) {
    if (pid === this.cur) return;
    this.spaces.set(this.cur, { names: this.names, byPort: this.byPort, nextName: this.nextName });
    const space = this.spaces.get(pid);
    this.spaces.delete(pid);
    this.names = space?.names ?? new Map();
    this.byPort = space?.byPort ?? new Map();
    this.nextName = space?.nextName ?? 0;
    this.cur = pid;
  }
  initializeTask(pid) {
    this.enter(pid);
    for (const name of [0x203, 0x303, 0x403, 0x603]) this.kernelName(name);
  }
  inheritSend(parent, from, name) {
    const me = this.cur;
    this.enter(parent);
    const p = this.entry(from)?.port;
    this.enter(me);
    if (p === null || p === undefined) return false;
    const old = this.entry(name);
    if (old?.port === p && old.send) return true;
    if (old?.port !== null && old?.port !== undefined) {
      if (this.byPort.get(old.port) === name) this.byPort.delete(old.port);
      if (old.send) this.releaseSend(old.port);
      if (old.sonce) this.releaseSonce(old.port);
    }
    this.ports[p].sends++;
    this.names.set(name, entry({ port: p, send: 1 }));
    this.byPort.set(p, name);
    return true;
  }
  inheritRegistered(parent, child) {
    const ports = (this.registered.get(parent) ?? [null, null, null]).map((r) => r && [...r]);
    for (const r of ports) if (r) this.ports[r[0]].sends++;
    this.registered.set(child, ports);
  }
  ring(pid) {
    this.rung.add(pid);
    if (pid === (this.c.pid ?? 4242)) this.c.th?.wake('Mach');
  }

  newName() {
    for (;;) {
      const n = (NAME_BASE + Math.imul(this.nextName, 0x100)) >>> 0;
      this.nextName = (this.nextName + 1) >>> 0;
      if (!this.names.has(n) && n !== PORT_DEAD) return n;
    }
  }
  newPort() {
    this.ports.push({ alive: true, q: [], sets: [], recvName: null, receiver: this.cur, sends: 0, sonces: 0, mscount: 0,
      seqno: 0, ctx: 0n, qlimit: 5, nsreq: null, dnreqs: [], kobj: null });
    return this.ports.length - 1;
  }
  kernelName(name) {
    if (this.c.kernel && !this.active && !this.initializing) return this.withKernel(() => this.kernelName(name));
    name = Number(name) >>> 0;
    if (this.names.has(name)) return;
    const p = this.newPort();
    this.ports[p].kobj = name;
    this.ports[p].sends = 1;
    this.names.set(name, entry({ port: p, send: 1 }));
    this.byPort.set(p, name);
  }
  allocReceive(name = null) {
    const p = this.newPort(), n = name ?? this.newName();
    this.names.set(n, entry({ port: p, recv: true }));
    this.byPort.set(p, n);
    this.ports[p].recvName = n;
    this.ports[p].receiver = this.cur;
    return n;
  }
  entry(name) {
    const e = this.names.get(name);
    return e ? { ...e } : null;
  }
  put(name, e) {
    if (empty(e)) {
      this.names.delete(name);
      if (e.port !== null && this.byPort.get(e.port) === name) this.byPort.delete(e.port);
    } else this.names.set(name, e);
  }

  // undefined is a bad right; null is a successfully copied MACH_PORT_NULL / MACH_PORT_DEAD.
  copyin(name, disp) {
    if (name === 0 || name === PORT_DEAD) return null;
    const e = this.entry(name);
    if (!e) return undefined;
    if (e.dead && e.port === null) {
      if (disp === MOVE_SEND || disp === MOVE_SEND_ONCE) {
        e.dead--;
        this.put(name, e);
      }
      return [MOVE_SEND, MOVE_SEND_ONCE, COPY_SEND].includes(disp) ? null : undefined;
    }
    const p = e.port;
    if (p === null) return undefined;
    const port = this.ports[p];
    let r;
    if (disp === MOVE_RECEIVE && e.recv) {
      e.recv = false;
      port.recvName = null;
      this.leaveSets(p);
      r = MOVE_RECEIVE;
    } else if (disp === COPY_SEND && e.send > 0) {
      port.sends++;
      r = MOVE_SEND;
    } else if (disp === MOVE_SEND && e.send > 0) {
      if (port.kobj !== null) port.sends++;
      else {
        e.send--;
        if (e.send > 0) port.sends++;
      }
      r = MOVE_SEND;
    } else if (disp === MAKE_SEND && e.recv) {
      port.sends++;
      port.mscount = (port.mscount + 1) >>> 0;
      r = MOVE_SEND;
    } else if (disp === MAKE_SEND_ONCE && e.recv) {
      port.sonces++;
      r = MOVE_SEND_ONCE;
    } else if (disp === MOVE_SEND_ONCE && e.sonce) {
      e.sonce = false;
      r = MOVE_SEND_ONCE;
    } else return undefined;
    this.put(name, e);
    return [p, r];
  }
  copyout(carried) {
    if (!carried) return 0;
    const [p, r] = carried, port = this.ports[p];
    if (r === MOVE_RECEIVE) {
      const n = this.byPort.get(p) ?? this.newName();
      const e = this.entry(n) ?? entry({ port: p });
      e.recv = true;
      this.names.set(n, e);
      this.byPort.set(p, n);
      port.recvName = n;
      port.receiver = this.cur;
      if (port.q.length) this.ring(this.cur);
      return n;
    }
    if (!port.alive) {
      this.dropCarried(carried);
      return PORT_DEAD;
    }
    if (r === MOVE_SEND) {
      const n = this.byPort.get(p);
      if (n !== undefined) {
        const e = this.entry(n);
        if (e.send > 0) port.sends--;
        e.send = (e.send + 1) >>> 0;
        this.names.set(n, e);
        return n;
      }
      const fresh = this.newName();
      this.names.set(fresh, entry({ port: p, send: 1 }));
      this.byPort.set(p, fresh);
      return fresh;
    }
    const n = this.newName();
    this.names.set(n, entry({ port: p, sonce: true }));
    return n;
  }
  dropCarried(r) {
    if (!r) return;
    if (r[1] === MOVE_SEND) this.releaseSend(r[0]);
    else if (r[1] === MOVE_SEND_ONCE) this.releaseSonce(r[0]);
    else this.destroyPort(r[0]);
  }
  releaseSend(p) {
    const port = this.ports[p];
    port.sends = Math.max(0, port.sends - 1);
    if (!port.sends && port.alive && port.nsreq !== null) {
      const nt = port.nsreq;
      port.nsreq = null;
      this.notify(nt, NOTIFY_NO_SENDERS, notificationBody(port.mscount));
    }
  }
  releaseSonce(p) {
    const port = this.ports[p];
    port.sonces = Math.max(0, port.sonces - 1);
    if (port.alive) {
      this.enqueue(p, header(NOTIFY_SEND_ONCE, new Uint8Array(0)), MOVE_SEND_ONCE, null, []);
      port.sonces++; // the notification carries a destination right, consumed on receive
    }
  }
  notify(to, id, body) {
    const port = this.ports[to];
    if (port.alive) this.enqueue(to, header(id, body), MOVE_SEND_ONCE, null, []);
    else port.sonces = Math.max(0, port.sonces - 1);
  }
  leaveSets(p) {
    for (const s of this.ports[p].sets) {
      if (this.sets[s] !== null) this.sets[s] = this.sets[s].filter((q) => q !== p);
    }
    this.ports[p].sets = [];
  }
  destroyPort(p) {
    const port = this.ports[p];
    if (!port.alive) return;
    port.alive = false;
    this.leaveSets(p);
    if (port.recvName !== null) {
      const me = this.cur, n = port.recvName;
      this.ring(port.receiver);
      this.enter(port.receiver);
      const e = this.entry(n);
      port.recvName = null;
      if (e) {
        e.recv = false;
        this.put(n, e);
      }
      this.enter(me);
    }
    const q = port.q;
    port.q = [];
    for (const msg of q) this.destroyMessage(msg);
    if (port.nsreq !== null) {
      const nt = port.nsreq;
      port.nsreq = null;
      this.releaseSonce(nt);
    }
    const me = this.cur, tasks = [...this.spaces.keys(), me];
    for (const pid of tasks) {
      this.enter(pid);
      for (const [n, value] of this.names) {
        if (value.port !== p) continue;
        const e = { ...value };
        e.dead = (e.dead + e.send + Number(e.sonce)) >>> 0;
        e.send = 0;
        e.sonce = false;
        e.port = null;
        this.put(n, e);
      }
      this.byPort.delete(p);
    }
    this.enter(me);
    const requests = port.dnreqs;
    port.dnreqs = [];
    for (const [, name, nt] of requests) this.notify(nt, NOTIFY_DEAD_NAME, notificationBody(name));
  }
  destroyMessage(msg) {
    this.dropCarried(msg.reply);
    for (const d of msg.descs) {
      if (d.type === 'port') this.dropCarried(d.r);
      else if (d.type === 'ports') for (const r of d.rs) this.dropCarried(r);
    }
  }
  destroySpace(pid = this.cur) {
    this.enter(pid);
    const registered = this.registered.get(pid) ?? [];
    this.registered.delete(pid);
    for (const r of registered) this.dropCarried(r);
    const receives = [];
    for (const [n, value] of Array.from(this.names)) {
      const e = { ...value }, p = e.port;
      if (p === null) continue;
      if (e.recv) receives.push(p);
      if (this.ports[p].kobj !== null) continue;
      if (e.send || e.sonce) {
        const send = e.send, sonce = e.sonce;
        e.send = 0;
        e.sonce = false;
        this.put(n, e);
        if (send) this.releaseSend(p);
        if (sonce) this.releaseSonce(p);
      }
    }
    for (const p of receives) this.destroyPort(p);
    this.names.clear();
    this.byPort.clear();
  }

  enqueue(p, bytes, dest, reply, descs) {
    this.ports[p].q.push({ bytes, dest, reply, descs, order: ++this.order, sender: this.cur });
    this.sent++;
    if (this.ports[p].recvName !== null) this.ring(this.ports[p].receiver);
  }
  // -1 is an invalid receive name; null means a valid but empty receive right / set.
  source(name) {
    const e = this.names.get(name);
    if (!e) return -1;
    if (e.set !== null) {
      const members = this.sets[e.set];
      if (!members) return -1;
      let source = null, order = Infinity;
      for (const p of members) {
        const first = this.ports[p].q[0];
        if (first && first.order < order) {
          source = p;
          order = first.order;
        }
      }
      return source;
    }
    return e.recv && e.port !== null ? (this.ports[e.port].q.length ? e.port : null) : -1;
  }
  ready(name) {
    if (this.c.kernel && !this.active) return this.withKernel(() => this.ready(name));
    const p = this.source(Number(name) >>> 0);
    return p === null || p === -1 ? null : [this.ports[p].recvName ?? 0, this.ports[p].q[0].bytes.length];
  }

  send(bytes) {
    const mem = this.c.mem;
    if (bytes.length < 24 || bytes.length % 4) return SEND_TOO_SMALL;
    const bits = rd32(bytes, 0), remote = rd32(bytes, 8), local = rd32(bytes, 12);
    const e = this.entry(remote);
    if (!e || e.port === null || !this.ports[e.port].alive) return SEND_INVALID_DEST;
    const dest = this.copyin(remote, bits & 31);
    if (!dest) return SEND_INVALID_DEST;
    if (dest[1] === MOVE_RECEIVE || this.ports[dest[0]].kobj !== null) {
      this.dropCarried(dest);
      return SEND_INVALID_DEST;
    }
    let reply = null;
    if (local && ((bits >>> 8) & 31)) {
      reply = this.copyin(local, (bits >>> 8) & 31);
      if (reply === undefined) {
        this.dropCarried(dest);
        return SEND_INVALID_REPLY;
      }
    }
    const descs = [];
    if ((bits & COMPLEX) && bytes.length >= 28) {
      const count = rd32(bytes, 24);
      let off = 28, bad = 0;
      for (let k = 0; k < count; k++) {
        if (off + 12 > bytes.length) { bad = SEND_TOO_SMALL; break; }
        const ty = bytes[off + 11], disp = bytes[off + 10];
        if ((ty === 1 || ty === 2 || ty === 3 || ty === 4) && off + 16 > bytes.length) {
          bad = SEND_TOO_SMALL;
          break;
        }
        if (ty === 0 || ty === 4) {
          const r = this.copyin(rd32(bytes, off + (ty === 4 ? 12 : 0)), disp);
          if (r === undefined) bad = SEND_INVALID_RIGHT;
          else descs.push({ type: 'port', off, r });
          off += ty === 4 ? 16 : 12;
        } else if (ty === 1 || ty === 3) {
          const a = Number(rd64(bytes, off)), size = rd32(bytes, off + 12);
          const data = a && size ? mem.bytes(a, size).slice() : new Uint8Array(0);
          descs.push({ type: 'ool', off, data });
          off += 16;
        } else if (ty === 2) {
          const a = Number(rd64(bytes, off)), n = rd32(bytes, off + 12), rs = [];
          for (let j = 0; j < n; j++) {
            const r = this.copyin(mem.r32(a + 4 * j), disp);
            if (r === undefined) bad = SEND_INVALID_RIGHT;
            else rs.push(r);
          }
          descs.push({ type: 'ports', off, rs });
          off += 16;
        } else bad = SEND_INVALID_TYPE;
        if (bad) break;
      }
      if (bad) {
        this.destroyMessage({ reply, descs });
        this.dropCarried(dest);
        return bad;
      }
    }
    this.enqueue(dest[0], bytes, dest[1], reply, descs);
    return SUCCESS;
  }

  // null means empty; otherwise [Mach result, message + trailer bytes, receiving port name].
  receive(name, opts, buf, size) {
    opts = BigInt(opts);
    buf = Number(buf);
    size = Number(size);
    const p = this.source(name);
    if (p === -1) return [RCV_INVALID_NAME, 0, 0];
    if (p === null) return null;
    const port = this.ports[p], tsize = trailerSize(opts), need = port.q[0].bytes.length + tsize;
    const rname = port.recvName ?? 0, mem = this.c.mem;
    if (need > size) {
      if (opts & RCV_LARGE) {
        if (size >= 8 && buf) {
          mem.w32(buf + 4, need - tsize);
          if ((opts & RCV_LARGE_IDENTITY) && size >= 16) mem.w32(buf + 12, rname);
        }
      } else this.destroyMessage(port.q.shift());
      return [RCV_TOO_LARGE, need, rname];
    }
    const msg = port.q.shift(), b = msg.bytes, bits = rd32(b, 0);
    const replyType = disposition(msg.reply), reply = this.copyout(msg.reply);
    const destType = msg.dest === MOVE_SEND_ONCE ? MOVE_SEND_ONCE : MOVE_SEND;
    if (msg.dest === MOVE_SEND) this.releaseSend(p);
    else port.sonces = Math.max(0, port.sonces - 1);
    wr32(b, 0, replyType | (destType << 8) | (bits & COMPLEX));
    wr32(b, 4, b.length);
    wr32(b, 8, replyType ? reply : 0);
    wr32(b, 12, rname);
    wr32(b, 16, 0); // no vouchers
    for (const d of msg.descs) {
      const off = d.off;
      if (d.type === 'port') {
        const n = this.copyout(d.r);
        if (b[off + 11] === 4) {
          b.fill(0, off, off + 8);
          wr32(b, off + 12, n);
        } else {
          wr32(b, off, n);
          wr32(b, off + 4, 0);
        }
        const disp = b[off + 10];
        b[off + 10] = d.r ? disposition(d.r)
          : disp === MOVE_RECEIVE ? MOVE_RECEIVE
          : disp === MOVE_SEND_ONCE || disp === MAKE_SEND_ONCE ? MOVE_SEND_ONCE : MOVE_SEND;
      } else if (d.type === 'ool') {
        const a = d.data.length ? this.c.arena.alloc(mem, d.data.length) : 0;
        if (a) mem.write(a, d.data);
        wr64(b, off, a);
        b[off + 8] = 0;
        b[off + 9] = 1; // MACH_MSG_VIRTUAL_COPY
        wr32(b, off + 12, d.data.length);
      } else {
        const names = d.rs.map((r) => this.copyout(r));
        const a = names.length ? this.c.arena.alloc(mem, 4 * names.length) : 0;
        for (let k = 0; k < names.length; k++) mem.w32(a + 4 * k, names[k]);
        const first = d.rs.find((r) => r !== null);
        const disp = first && (first[1] === MOVE_RECEIVE || first[1] === MOVE_SEND_ONCE) ? first[1] : MOVE_SEND;
        wr64(b, off, a);
        b[off + 8] = 0;
        b[off + 10] = disp;
        wr32(b, off + 12, names.length);
      }
    }
    mem.write(buf, b);
    // Format-0 trailer: type, size, seqno, security token, audit token, context, ad, labels.
    const t = new Uint8Array(72);
    const words = [0, tsize, port.seqno, 501, 20, 501, 501, 20, 501, 20, msg.sender, msg.sender, 1];
    for (let k = 0; k < words.length; k++) wr32(t, 4 * k, words[k]);
    port.seqno = (port.seqno + 1) >>> 0;
    wr64(t, 52, port.ctx);
    mem.write(buf + b.length, t.subarray(0, tsize));
    return [SUCCESS, b.length + tsize, rname];
  }

  keventReceive(name, sfflags, ext0, ext1, out) {
    if (this.c.kernel && !this.active) {
      return this.withKernel(() => this.keventReceive(name, sfflags, ext0, ext1, out));
    }
    const keep = RCV_MSG | RCV_LARGE | RCV_LARGE_IDENTITY | 0x0f000000n | 0xf0000000n;
    let opts = BigInt(sfflags) & keep, addr = 0, max = 0, carve = false;
    if (opts & RCV_MSG) {
      addr = Number(ext0);
      max = Number(ext1);
      if (!max) {
        [addr, max] = out;
        carve = true;
        opts |= RCV_LARGE | RCV_LARGE_IDENTITY;
      }
    } else opts = RCV_LARGE;
    const r = this.receive(Number(name) >>> 0, opts, addr, max);
    if (!r) return null;
    const [result, size, rname] = r;
    if (!(opts & RCV_MSG)) return [0, rname, ext0, ext1];
    const data = result === RCV_TOO_LARGE && (opts & RCV_LARGE_IDENTITY) ? rname : 0;
    let e0 = ext0;
    if (carve && result !== RCV_TOO_LARGE) {
      e0 = out[0];
      const used = Math.ceil(size / 8) * 8;
      out[0] += used;
      out[1] = Math.max(0, out[1] - used);
    }
    return [result, data, e0, size];
  }

  modRefs(n, right, delta) {
    if (n === 0 || n === PORT_DEAD) return SUCCESS;
    const e = this.entry(n);
    if (!e) return n < NAME_BASE ? SUCCESS : INVALID_NAME;
    if (right === RIGHT_SEND && e.port !== null && this.ports[e.port].kobj !== null) return SUCCESS;
    switch (right) {
      case RIGHT_RECEIVE:
        if (e.port === null || !e.recv) return INVALID_RIGHT;
        if (delta < 0) this.destroyPort(e.port);
        return SUCCESS;
      case RIGHT_SEND: {
        if (!e.send) {
          if (e.dead) {
            e.dead = Math.max(0, e.dead + delta) >>> 0;
            this.put(n, e);
            return SUCCESS;
          }
          return delta === 0 ? SUCCESS : INVALID_RIGHT;
        }
        const v = e.send + delta;
        if (v < 0) return INVALID_VALUE;
        e.send = v >>> 0;
        this.put(n, e);
        if (!v) this.releaseSend(e.port);
        return SUCCESS;
      }
      case RIGHT_SEND_ONCE:
        if (!e.sonce) return e.dead ? this.modRefs(n, RIGHT_DEAD_NAME, delta) : INVALID_RIGHT;
        if (delta < 0) {
          e.sonce = false;
          this.put(n, e);
          this.releaseSonce(e.port);
        }
        return SUCCESS;
      case RIGHT_PORT_SET:
        if (e.set === null) return INVALID_RIGHT;
        if (delta < 0) {
          for (const p of this.sets[e.set] ?? []) this.ports[p].sets = this.ports[p].sets.filter((s) => s !== e.set);
          this.sets[e.set] = null;
          e.set = null;
          this.put(n, e);
        }
        return SUCCESS;
      case RIGHT_DEAD_NAME:
        if (!e.dead) return INVALID_RIGHT;
        e.dead = Math.max(0, e.dead + delta) >>> 0;
        this.put(n, e);
        return SUCCESS;
      default: return INVALID_VALUE;
    }
  }
  deallocate(n) {
    const e = this.entry(n);
    if (!e) return n === 0 || n === PORT_DEAD || n < NAME_BASE ? SUCCESS : INVALID_NAME;
    const right = e.send ? RIGHT_SEND : e.sonce ? RIGHT_SEND_ONCE : e.dead ? RIGHT_DEAD_NAME : -1;
    return right < 0 ? INVALID_RIGHT : this.modRefs(n, right, -1);
  }
}

function hMachMsg(c, i) {
  const mm = c.mach, mem = c.mem, name = thunkName(c, i), msg2 = name.includes('msg2');
  const opts = msg2 ? c.x(1) : c.x(1) & 0xffffffffn;
  let sbuf, ssize, rbuf, rsize, rname, timeout;
  if (msg2) {
    const data = Number(c.x(0));
    if (opts & MSG_VECTOR) {
      sbuf = Number(mem.r64(data));
      rbuf = Number(mem.r64(data + 8)) || sbuf;
      ssize = mem.r32(data + 16);
      rsize = mem.r32(data + 20);
      if (low(c.x(6)) >= 2 && (opts & RCV_MSG)) {
        const aux = Number(mem.r64(data + 32)) || Number(mem.r64(data + 24));
        if (aux) mem.w32(aux, 0);
      }
    } else {
      sbuf = rbuf = data;
      ssize = Number(c.x(2) >> 32n);
      rsize = low(c.x(6));
    }
    rname = low(c.x(5) >> 32n);
    timeout = Number(c.x(7));
  } else {
    sbuf = Number(c.x(0));
    ssize = low(c.x(2));
    rsize = low(c.x(3));
    rname = low(c.x(4));
    timeout = low(c.x(5));
    rbuf = name.includes('overwrite') && c.x(7) !== 0n ? Number(c.x(7)) : sbuf;
  }
  const [, timedOut] = c.th.takeWake();
  if (opts & SEND_MSG) {
    const b = mem.bytes(sbuf, ssize).slice();
    if (msg2 && b.length >= 24) {
      wr32(b, 0, low(c.x(2)));
      wr32(b, 4, ssize);
      wr32(b, 8, low(c.x(3)));
      wr32(b, 12, low(c.x(3) >> 32n));
      wr32(b, 16, low(c.x(4)));
      wr32(b, 20, low(c.x(4) >> 32n));
    }
    const result = mm.send(b);
    if (result) { c.ret(result); return; }
    if (opts & RCV_MSG) c.vm.setX(1, opts & ~SEND_MSG);
  }
  if (!(opts & RCV_MSG)) { c.ret(0); return; }
  const key = c.th.cur, r = mm.receive(rname, opts, rbuf, rsize);
  if (r) {
    mm.deadlines.delete(key);
    c.ret(r[0]);
    return;
  }
  let deadline = null;
  if (opts & RCV_TIMEOUT) {
    if (!mm.deadlines.has(key)) mm.deadlines.set(key, performance.now() + timeout);
    deadline = mm.deadlines.get(key);
  }
  if (timedOut || (deadline !== null && deadline <= performance.now())) {
    mm.deadlines.delete(key);
    c.ret(RCV_TIMED_OUT);
  } else c.th.block('Mach', 0, deadline);
}

function hAllocate(c, i) {
  const mm = c.mach, named = thunkName(c, i).includes('allocate_name'), right = low(c.x(1));
  const at = c.x(2), want = named ? low(at) : null;
  if (want !== null && mm.names.has(want)) { c.ret(NAME_EXISTS); return; }
  let n;
  if (right === RIGHT_RECEIVE) n = mm.allocReceive(want);
  else if (right === RIGHT_PORT_SET) {
    const s = mm.sets.length;
    mm.sets.push([]);
    n = want ?? mm.newName();
    mm.names.set(n, entry({ set: s }));
  } else if (right === RIGHT_DEAD_NAME) {
    n = want ?? mm.newName();
    mm.names.set(n, entry({ dead: 1 }));
  } else { c.ret(INVALID_VALUE); return; }
  if (!named) c.mem.w32(at, n);
  c.ret(SUCCESS);
}
function hConstruct(c) {
  const mm = c.mach, mem = c.mem, opt = Number(c.x(1)), ctx = c.x(2), at = c.x(3);
  const flags = opt ? mem.r32(opt) : 0, qlimit = opt ? mem.r32(opt + 4) : 0;
  const n = mm.allocReceive(), e = mm.names.get(n), port = mm.ports[e.port];
  port.ctx = ctx;
  if ((flags & 2) && qlimit) port.qlimit = qlimit;
  if (flags & 0x10) { e.send = 1; port.sends++; port.mscount++; }
  mem.w32(at, n);
  c.ret(SUCCESS);
}
function hDestruct(c) {
  const mm = c.mach, n = low(c.x(1)), srd = BigInt.asIntN(64, c.x(2)), e = mm.entry(n);
  if (!e) { c.ret(INVALID_NAME); return; }
  if (e.port === null || !e.recv) { c.ret(INVALID_RIGHT); return; }
  const p = e.port;
  if (srd < 0n && e.send > 0) {
    e.send -= Math.min(low(-srd), e.send);
    mm.put(n, e);
    if (!e.send) mm.releaseSend(p);
  }
  mm.destroyPort(p);
  c.ret(SUCCESS);
}
function hModRefs(c) { c.ret(c.mach.modRefs(low(c.x(1)), low(c.x(2)), c.xi(3))); }
function hDeallocate(c) { c.ret(c.mach.deallocate(low(c.x(1)))); }
function hInsertRight(c) {
  const mm = c.mach, n = low(c.x(1)), r = mm.copyin(low(c.x(2)), low(c.x(3)));
  if (r === undefined) { c.ret(INVALID_RIGHT); return; }
  if (r === null) { c.ret(INVALID_VALUE); return; }
  const [p, ty] = r;
  let e = mm.entry(n);
  if (e && ty === MOVE_SEND && e.port === p) {
    if (e.send) mm.ports[p].sends--;
    e.send = (e.send + 1) >>> 0;
    mm.put(n, e);
    mm.byPort.set(p, n);
  } else if (!e) {
    e = entry({ port: p });
    if (ty === MOVE_SEND) e.send = 1;
    else if (ty === MOVE_SEND_ONCE) e.sonce = true;
    else { e.recv = true; mm.ports[p].recvName = n; mm.ports[p].receiver = mm.cur; }
    mm.names.set(n, e);
    if (ty !== MOVE_SEND_ONCE) mm.byPort.set(p, n);
  } else {
    mm.dropCarried(r);
    c.ret(NAME_EXISTS);
    return;
  }
  c.ret(SUCCESS);
}
function hExtractRight(c) {
  const mm = c.mach, r = mm.copyin(low(c.x(1)), low(c.x(2)));
  if (!r) { c.ret(INVALID_RIGHT); return; }
  const n = mm.copyout(r);
  c.mem.w32(c.x(3), n);
  c.mem.w32(c.x(4), r[1]);
  c.ret(SUCCESS);
}
function hMember(c, i) {
  const mm = c.mach, member = low(c.x(1)), set = low(c.x(2)), e = mm.entry(member);
  if (!e || !e.recv || e.port === null) { c.ret(INVALID_RIGHT); return; }
  const name = thunkName(c, i), insert = name.includes('insert_member'), extract = name.includes('extract_member');
  if (!set && (insert || extract)) { c.ret(INVALID_RIGHT); return; }
  const p = e.port, s = set ? mm.entry(set)?.set : null;
  if (set && (s === null || s === undefined)) { c.ret(INVALID_RIGHT); return; }
  if (extract) {
    if (!mm.ports[p].sets.includes(s)) { c.ret(NOT_IN_SET); return; }
    mm.ports[p].sets = mm.ports[p].sets.filter((q) => q !== s);
    mm.sets[s] = mm.sets[s].filter((q) => q !== p);
  } else if (insert && mm.ports[p].sets.includes(s)) {
    c.ret(ALREADY_IN_SET);
    return;
  } else if (s === null && !mm.ports[p].sets.length) {
    c.ret(NOT_IN_SET);
    return;
  } else {
    if (!insert) mm.leaveSets(p);
    if (s !== null) {
      mm.ports[p].sets.push(s);
      (mm.sets[s] ??= []).push(p);
    }
  }
  c.ret(SUCCESS);
}
function hRequestNotification(c) {
  const mm = c.mach, n = low(c.x(1)), id = low(c.x(2)), sync = low(c.x(3));
  const notify = low(c.x(4)), disp = low(c.x(5)), prev = c.x(6), e = mm.entry(n);
  if (!e) { c.ret(INVALID_NAME); return; }
  const r = mm.copyin(notify, disp);
  if (r === undefined) { c.ret(INVALID_RIGHT); return; }
  if (r && r[1] !== MOVE_SEND_ONCE) { mm.dropCarried(r); c.ret(INVALID_VALUE); return; }
  const nt = r ? r[0] : null;
  let old = null, result = SUCCESS;
  if (id === NOTIFY_NO_SENDERS) {
    if (e.port === null || !e.recv) result = INVALID_RIGHT;
    else {
      const port = mm.ports[e.port];
      old = port.nsreq;
      port.nsreq = nt;
      if (nt !== null && !port.sends && sync <= port.mscount) {
        port.sends = 1;
        mm.releaseSend(e.port);
      }
    }
  } else if (id === NOTIFY_DEAD_NAME) {
    if (e.port !== null) {
      const requests = mm.ports[e.port].dnreqs;
      const pos = requests.findIndex(([pid, name]) => pid === mm.cur && name === n);
      if (pos >= 0) old = requests.splice(pos, 1)[0][2];
      if (nt !== null) requests.push([mm.cur, n, nt]);
    } else if (e.dead) {
      if (nt !== null) mm.notify(nt, NOTIFY_DEAD_NAME, notificationBody(n));
    } else result = INVALID_RIGHT;
  } else if (id === NOTIFY_SEND_POSSIBLE) {
    if (nt !== null) mm.notify(nt, NOTIFY_SEND_POSSIBLE, notificationBody(n));
  } else if (id === NOTIFY_PORT_DESTROYED) {
    // Like the native runner, no port-destroyed request intercepts destruction of a receive right.
    if (nt !== null) mm.releaseSonce(nt);
  } else result = INVALID_VALUE;
  const previous = mm.copyout(old === null ? null : [old, MOVE_SEND_ONCE]);
  if (prev !== 0n) c.mem.w32(prev, previous);
  c.ret(result);
}
function hGetAttributes(c) {
  const mm = c.mach, n = low(c.x(1)), flavor = low(c.x(2)), info = Number(c.x(3)), cnt = c.x(4);
  const e = mm.entry(n);
  if (!e) { c.ret(INVALID_NAME); return; }
  if (e.port === null || !e.recv) { c.ret(INVALID_RIGHT); return; }
  const p = mm.ports[e.port];
  const status = [Number(p.sets.length > 0), p.seqno, p.mscount, p.qlimit, p.q.length, p.sonces,
    Number(p.sends > 0), 0, Number(p.nsreq !== null), 0];
  let words;
  switch (flavor) {
    case 1: words = [p.qlimit]; break;
    case 2: words = status; break;
    case 3: words = [p.dnreqs.length]; break;
    case 4: case 5: case 6: words = [0]; break;
    case 7: words = [...status, 0, 0, 0, 0, 0, 0, 0]; break;
    case 8: words = [0, 0]; break;
    default: c.ret(INVALID_ARGUMENT); return;
  }
  const count = Math.min(c.mem.r32(cnt), words.length);
  for (let k = 0; k < count; k++) c.mem.w32(info + 4 * k, words[k]);
  c.mem.w32(cnt, count);
  c.ret(SUCCESS);
}
function hSetAttributes(c) {
  const mm = c.mach, e = mm.entry(low(c.x(1)));
  if (!e) { c.ret(INVALID_NAME); return; }
  if (e.port === null) { c.ret(INVALID_RIGHT); return; }
  if (low(c.x(2)) === 1 && c.x(3) !== 0n) mm.ports[e.port].qlimit = c.mem.r32(c.x(3));
  c.ret(SUCCESS);
}
function hContext(c, i) {
  const mm = c.mach, n = low(c.x(1)), e = mm.entry(n), name = thunkName(c, i);
  if (!e) { c.ret(INVALID_NAME); return; }
  if (!e.recv || e.port === null) { c.ret(INVALID_RIGHT); return; }
  const port = mm.ports[e.port];
  if (name.includes('get_context')) c.mem.w64(c.x(2), port.ctx);
  else if (name.includes('unguard')) port.ctx = 0n;
  else if (name.includes('swap_guard')) port.ctx = c.x(3);
  else port.ctx = c.x(2);
  c.ret(SUCCESS);
}
function hType(c) {
  const e = c.mach.entry(low(c.x(1)));
  if (!e) { c.ret(INVALID_NAME); return; }
  const type = (Number(e.send > 0) << 16) | (Number(e.recv) << 17) | (Number(e.sonce) << 18)
    | (Number(e.set !== null) << 19) | (Number(e.dead > 0) << 20);
  c.mem.w32(c.x(2), type);
  c.ret(SUCCESS);
}
function hGetRefs(c) {
  const e = c.mach.entry(low(c.x(1)));
  if (!e) { c.ret(INVALID_NAME); return; }
  const values = [e.send, Number(e.recv), Number(e.sonce), Number(e.set !== null), e.dead];
  c.mem.w32(c.x(3), values[low(c.x(2))] ?? 0);
  c.ret(SUCCESS);
}
function hReplyPort(c) { c.ret(c.mach.allocReceive()); }
function hThreadReplyPort(c, i) {
  const mm = c.mach, replies = thunkName(c, i).includes('special') ? mm.specialReply : mm.migReply;
  const key = c.th.cur;
  let n = replies.get(key);
  if (n === undefined || !mm.entry(n)?.recv) {
    n = mm.allocReceive();
    replies.set(key, n);
  }
  c.ret(n);
}
function hDeallocReplyPort(c) {
  const mm = c.mach, key = c.th.cur, n = mm.migReply.get(key);
  if (n !== undefined) {
    mm.migReply.delete(key);
    mm.modRefs(n, RIGHT_RECEIVE, -1);
  }
}
// libdispatch uses this to interrupt a synchronous receive on another thread's special reply port.
function hDestructSpecialReplyPort(c) {
  const name = c.x(0), rights = c.xn(1);
  c.vm.setX(0, 0x203n); c.vm.setX(1, name);
  if (rights === 0 || rights === 1) {
    c.vm.setX(2, rights === 0 ? 0xffffffffffffffffn : 0n); c.vm.setX(3, 0n);
    hDestruct(c);
  } else if (rights === 2) hDeallocate(c);
  else c.ret(INVALID_ARGUMENT);
  c.th.wake('Mach');
}
function hNoop() {}
function hMsgDestroy(c) {
  const a = Number(c.x(0)), mem = c.mem, mm = c.mach, bits = mem.r32(a);
  const release = (n, ty) => {
    let right;
    if ([MOVE_SEND, COPY_SEND, MAKE_SEND, 25].includes(ty)) right = RIGHT_SEND;
    else if ([MOVE_SEND_ONCE, MAKE_SEND_ONCE, 26].includes(ty)) right = RIGHT_SEND_ONCE;
    else if (ty === MOVE_RECEIVE || ty === 24) right = RIGHT_RECEIVE;
    else return;
    mm.modRefs(n, right, -1);
  };
  release(mem.r32(a + 8), bits & 31);
  release(mem.r32(a + 16), (bits >>> 16) & 31);
  if (bits & COMPLEX) {
    const count = mem.r32(a + 24);
    let off = a + 28;
    for (let k = 0; k < count; k++) {
      const ty = mem.r8(off + 11), disp = mem.r8(off + 10);
      if (ty === 0) {
        release(mem.r32(off), disp);
        off += 12;
      } else if (ty === 2) {
        const arr = Number(mem.r64(off)), n = mem.r32(off + 12);
        for (let j = 0; j < n; j++) release(mem.r32(arr + 4 * j), disp);
        off += 16;
      } else if (ty === 4) {
        release(mem.r32(off + 12), disp);
        off += 16;
      } else off += 16;
    }
  }
  // Arena mappings are never reused; OOL storage follows the same lifetime as native Arena allocations.
}

function hPortsRegister(c) {
  const mm = c.mach, at = Number(c.x(1)), count = c.x(2);
  if (c.x(0) !== 0x203n || count > 3n || (count !== 0n && !at)) {
    c.ret(INVALID_ARGUMENT);
    return;
  }
  const ports = [null, null, null];
  for (let k = 0; k < Number(count); k++) {
    const r = mm.copyin(c.mem.r32(at + 4 * k), COPY_SEND);
    if (r === undefined) {
      for (const port of ports) mm.dropCarried(port);
      c.ret(INVALID_RIGHT);
      return;
    }
    ports[k] = r;
  }
  const old = mm.registered.get(mm.cur) ?? [];
  mm.registered.set(mm.cur, ports);
  for (const r of old) mm.dropCarried(r);
  c.ret(SUCCESS);
}
function hPortsLookup(c) {
  const mm = c.mach, at = c.x(1), count = c.x(2);
  if (c.x(0) !== 0x203n || at === 0n || count === 0n) {
    c.ret(INVALID_ARGUMENT);
    return;
  }
  const array = c.arena.alloc(c.mem, 12);
  const ports = mm.registered.get(mm.cur) ?? [null, null, null];
  for (let k = 0; k < 3; k++) {
    const r = ports[k];
    if (r) mm.ports[r[0]].sends++;
    c.mem.w32(array + 4 * k, mm.copyout(r));
  }
  c.mem.w64(at, array);
  c.mem.w32(count, 3);
  c.ret(SUCCESS);
}

export function handler(b) {
  const h = localHandler(b);
  return h && ((c, i) => c.mach.withKernel(() => h(c, i)));
}

function localHandler(b) {
  switch (b) {
    case 'mach_ports_register': return hPortsRegister;
    case 'mach_ports_lookup': return hPortsLookup;
    case 'mach_msg': case 'mach_msg_overwrite': case 'mach_msg2_internal': case 'mach_msg2':
    case 'mach_msg_trap': case 'mach_msg_overwrite_trap': case 'mach_msg2_trap': return hMachMsg;
    case 'mach_port_allocate': case 'mach_port_allocate_name': return hAllocate;
    case 'mach_port_construct': return hConstruct;
    case 'mach_port_destruct': return hDestruct;
    case 'mach_port_mod_refs': return hModRefs;
    case 'mach_port_deallocate': return hDeallocate;
    case 'mach_port_insert_right': return hInsertRight;
    case 'mach_port_extract_right': return hExtractRight;
    case 'mach_port_move_member': case 'mach_port_insert_member': case 'mach_port_extract_member': return hMember;
    case 'mach_port_request_notification': return hRequestNotification;
    case 'mach_port_get_attributes': return hGetAttributes;
    case 'mach_port_set_attributes': return hSetAttributes;
    case 'mach_port_get_context': case 'mach_port_set_context': case 'mach_port_guard': case 'mach_port_unguard':
    case 'mach_port_swap_guard': case 'mach_port_guard_with_flags': return hContext;
    case 'mach_port_type': return hType;
    case 'mach_port_get_refs': return hGetRefs;
    case 'mach_reply_port': return hReplyPort;
    case 'mig_get_reply_port': case 'thread_get_special_reply_port': return hThreadReplyPort;
    case 'mig_dealloc_reply_port': return hDeallocReplyPort;
    case 'thread_destruct_special_reply_port': return hDestructSpecialReplyPort;
    case 'mig_put_reply_port': return hNoop;
    case 'mach_msg_destroy': return hMsgDestroy;
    default: return null;
  }
}
