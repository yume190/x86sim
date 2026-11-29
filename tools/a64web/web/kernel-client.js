// Shared synchronous RPC wire for guest Workers and the supervisor. JSON carries a tagged graph so Mach
// rights, byte payloads, and aliases survive serialization; tags never overlap ordinary guest arrays/objects.
const encoder = new TextEncoder(), decoder = new TextDecoder();

/** Encode the serializable kernel state, including BigInt, Map, Set, Uint8Array, and shared references. */
export function encode(value) {
  const seen = new Map();
  const pack = v => {
    if (v === undefined) return [0];
    if (typeof v === 'bigint') return [1, v.toString()];
    if (typeof v === 'number' && (!Number.isFinite(v) || Object.is(v, -0)))
      return [2, Object.is(v, -0) ? '-0' : String(v)];
    if (v === null || typeof v !== 'object') {
      if (typeof v === 'function' || typeof v === 'symbol') throw new TypeError('unsupported kernel wire value');
      return v;
    }
    if (seen.has(v)) return [3, seen.get(v)];
    const id = seen.size;
    seen.set(v, id);
    if (Array.isArray(v)) return [4, id, Array.from(v, pack)];
    if (v instanceof Map) return [6, id, Array.from(v, ([k, x]) => [pack(k), pack(x)])];
    if (v instanceof Set) return [7, id, Array.from(v, pack)];
    if (v instanceof Uint8Array) {
      let text = '';
      for (let p = 0; p < v.length; p += 0x8000)
        text += String.fromCharCode(...v.subarray(p, p + 0x8000));
      return [8, id, btoa(text)];
    }
    if (Object.getPrototypeOf(v) !== Object.prototype && Object.getPrototypeOf(v) !== null)
      throw new TypeError('unsupported kernel wire object');
    return [5, id, Object.entries(v).map(([k, x]) => [k, pack(x)])];
  };
  return encoder.encode(JSON.stringify(pack(value)));
}

/** Decode bytes produced by encode(), retaining graph identity as well as the original value types. */
export function decode(bytes) {
  const refs = [];
  const unpack = v => {
    if (!Array.isArray(v)) return v;
    const [tag, id, data] = v;
    if (tag === 0) return undefined;
    if (tag === 1) return BigInt(id);
    if (tag === 2) return Number(id);
    if (tag === 3) return refs[id];
    let result;
    if (tag === 4) result = [];
    else if (tag === 5) result = {};
    else if (tag === 6) result = new Map();
    else if (tag === 7) result = new Set();
    else if (tag === 8) result = Uint8Array.from(atob(data), c => c.charCodeAt(0));
    else throw new Error(`unknown kernel wire tag ${tag}`);
    refs[id] = result;
    if (tag === 4) for (const x of data) result.push(unpack(x));
    else if (tag === 5) for (const [k, x] of data)
      Object.defineProperty(result, k, { value: unpack(x), enumerable: true, writable: true, configurable: true });
    else if (tag === 6) for (const [k, x] of data) result.set(unpack(k), unpack(x));
    else if (tag === 7) for (const x of data) result.add(unpack(x));
    return result;
  };
  return unpack(JSON.parse(decoder.decode(bytes.buffer instanceof SharedArrayBuffer ? bytes.slice() : bytes)));
}

export class KernelClient {
  constructor({ pid, ppid, doorbell }) {
    this.pid = pid;
    this.ppid = ppid;
    this.doorbell = new Int32Array(doorbell, 0, 4);
    this.generation = Atomics.load(this.doorbell, 0);
    this.mailbox = new SharedArrayBuffer(64 << 10);
  }

  rpc(op, args = {}) {
    let control = new Int32Array(this.mailbox, 0, 4);
    control.fill(0);
    self.postMessage({ type: 'kernel', op, args, mailbox: this.mailbox });
    for (;;) {
      while (Atomics.load(control, 0) === 0) Atomics.wait(control, 0, 0);
      const status = Atomics.load(control, 0), len = Atomics.load(control, 1);
      if (status === 2) {
        const token = Atomics.load(control, 2);
        this.mailbox = new SharedArrayBuffer(Math.max(this.mailbox.byteLength * 2, 16 + len));
        control = new Int32Array(this.mailbox, 0, 4);
        // Fetch the already completed reply. Replaying op could send a Mach message or reap a child twice.
        self.postMessage({ type: 'kernel-reply', token, mailbox: this.mailbox });
        continue;
      }
      if (status !== 1) throw new Error(`invalid kernel mailbox status ${status}`);
      const reply = decode(new Uint8Array(this.mailbox, 16, len));
      if (reply.ok) return reply.value;
      const detail = reply.error;
      const error = new Error(typeof detail === 'string' ? detail : detail?.message ?? String(detail));
      if (detail && typeof detail === 'object') Object.assign(error, detail);
      throw error;
    }
  }

  takeBell() {
    const generation = Atomics.load(this.doorbell, 0);
    const changed = generation !== this.generation;
    this.generation = generation;
    return changed;
  }
  get signal() { return Atomics.load(this.doorbell, 1); }
  get suspended() { return Atomics.load(this.doorbell, 2) !== 0; }
  get processCount() { return Atomics.load(this.doorbell, 3); }

  /** Wait on the last generation consumed by takeBell(), so a ring before Atomics.wait cannot be lost.
   *  Does not consume a ring: the scheduler must call takeBell() before handling its Mach/lifecycle wakes. */
  wait(timeoutMs = null) {
    return Atomics.wait(this.doorbell, 0, this.generation, timeoutMs === null ? Infinity : Math.max(0, timeoutMs));
  }
}
