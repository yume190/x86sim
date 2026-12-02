// The execution engine (port of tools/a64sim/src/vm.rs): translation on demand, the dispatcher, host -> guest calls
// and the imports of translated code. Translated code lives in many small wasm modules (one per batch, from
// translator.js) sharing env.memory and env.table. A block runs until it reaches a pc no module has: it stores that
// pc in the CpuState and returns to the dispatcher here, which translates a batch from there, enters its blocks into
// the pc hash table that translated code probes (abi::dyn::kHash) and calls the block. Everything is synchronous
// (WebAssembly.Module / Instance in a worker): a host function called from guest code may call guest code again.

import { WINDOW_LO, WINDOW_HI } from './mem.js';
import { THREAD_EXIT_PC } from './thread.js';

// tools/a64wasm/src/abi.h
export const STATE = 0x10000;
export const HASH = 0x100000;
const HASH_BITS = 22n;
const HASH_MUL = 0x9E37_79B9_7F4A_7C15n;
export const K_SP = 31 * 8;
export const K_PC = 32 * 8;
export const K_HALT = 268;
export const K_FPCR = 276;
export const K_FPSR = 280;
export const K_TPIDRRO = 296;
export const K_Q = 320;
/** Blocks a guest thread may enter before returning to the green-thread scheduler. */
export const K_MONITOR = 832;
export const K_BUDGET = 840;
export const STATE_SIZE = 848;
/** LR of host -> guest calls: returning there ends the call (never translated: __PAGEZERO) */
export const EXIT_PC = 0xffff_fff0n;

const hex = (v) => '0x' + BigInt.asUintN(64, BigInt(v)).toString(16);

export class Vm {
  /** mem: Mem over memory (16 GB memory64); translator: translator.js; trace: log each batch */
  constructor(mem, memory, translator, trace, log) {
    this.mem = mem;
    this.translator = translator;
    this.trace = trace;
    this.log = log;
    this.sys = null; // set by main
    this.table = new WebAssembly.Table({ element: 'anyfunc', initial: 1 }); // index 0: not translated
    this.funcs = [null];
    this.known = new Map(); // guest pc (BigInt) -> table index
    this.unsupported = new Map(); // pc -> IR opcode
    this.depth = 0;
    this.stackTop = 0;
    this.stats = { batches: 0, blocks: 0, guestInsns: 0, wasmBytes: 0, translateMs: 0, compileMs: 0, compileOnlyMs: 0, instantiateMs: 0, entries: 0, svcs: 0 };
    const helpers = translator.helperImports(memory);
    this.imports = {
      env: { memory, table: this.table },
      rt: new WebAssembly.Instance(new WebAssembly.Module(translator.runtimeWasm())).exports,
      a64: {
        die: (msg, v) => { throw new Error(this.dieMessage(msg, v)); },
        // CNTVCT_EL0 at the 24 MHz CNTFRQ the translated code reports
        cntpct: () => BigInt(Math.floor(performance.now() * 24000)),
        svc: (imm) => { this.stats.svcs++; this.sys.svc(imm >>> 0); },
        pagein: (a, n) => mem.ensure(Number(a), n),
        ...helpers,
      },
    };
  }

  dieMessage(msg, v) {
    switch (msg) {
      case 0: return `guest memory fault at ${hex(v)} (pc of the block ${hex(this.pc())}, lr ${hex(this.x(30))})`;
      case 2: return `unsupported instruction in the block at ${hex(v)}: ${this.unsupported.get(BigInt.asUintN(64, v)) ?? 'undecodable instruction'}`;
      case 4: return `guest exception (brk/udf/undefined) at ${hex(v)}`;
      default: return `runtime error ${msg} at ${hex(v)}`;
    }
  }

  // ---- the CpuState
  x(i) { return this.mem.r64(STATE + 8 * i); }
  setX(i, v) { this.mem.w64(STATE + 8 * i, v); }
  sp() { return this.mem.r64(STATE + K_SP); }
  setSp(v) { this.mem.w64(STATE + K_SP, v); }
  pc() { return this.mem.r64(STATE + K_PC); }
  setPc(v) { this.mem.w64(STATE + K_PC, v); }
  /** d register i (low 64 bits of v[i]) */
  d(i) { return this.mem.r64(STATE + K_Q + 16 * i); }
  setD(i, v) { this.mem.w64(STATE + K_Q + 16 * i, v); this.mem.w64(STATE + K_Q + 16 * i + 8, 0n); }
  /** variadic / 9th+ argument k: the k-th 8-byte stack slot at the call */
  stackArg(k) { return this.mem.r64(this.sp() + BigInt(8 * k)); }

  hashInsert(pc, idx) {
    const mask = (1n << HASH_BITS) - 1n;
    let s = BigInt.asUintN(64, (pc >> 2n) * HASH_MUL) >> (64n - HASH_BITS);
    for (;;) {
      const e = HASH + 16 * Number(s);
      const k = this.mem.r64(e);
      if (k === 0n || k === pc) {
        this.mem.w32(e + 8, idx);
        this.mem.w64(e, pc);
        return;
      }
      s = (s + 1n) & mask;
    }
  }

  /** table index of the block at pc, translating a batch from there if needed */
  blockAt(pc) {
    const have = this.known.get(pc);
    if (have !== undefined) return have;
    const t0 = performance.now();
    const base = this.table.length;
    const mem = this.mem;
    const t = this.translator.translate(pc,
      (a) => (a >= BigInt(WINDOW_LO) && a + 4n <= BigInt(WINDOW_HI) ? mem.r32(a) : null), mem.lazyCache);
    const n = t.pcs.length;
    const t1 = performance.now();
    let module;
    try {
      module = new WebAssembly.Module(t.wasm);
    } catch (e) {
      throw new Error(`compiling the batch at ${hex(pc)}: ${e.message}`);
    }
    const compiled = performance.now();
    this.table.grow(n);
    // the batch's blocks go to the new elements: env.table_base (the module itself has no table position)
    const tableBase = new WebAssembly.Global({ value: 'i32', mutable: false }, base);
    new WebAssembly.Instance(module, { ...this.imports, env: { ...this.imports.env, table_base: tableBase } });
    const t2 = performance.now();
    for (let i = 0; i < n; i++) {
      const idx = base + i;
      this.known.set(t.pcs[i], idx);
      this.hashInsert(t.pcs[i], idx);
      this.funcs[idx] = this.table.get(idx);
    }
    for (const [upc, op] of t.unsupported) this.unsupported.set(upc, op);
    const s = this.stats;
    s.batches++;
    s.blocks += n;
    s.guestInsns += t.guestInsns;
    s.wasmBytes += t.wasm.length;
    s.translateMs += t1 - t0;
    s.compileMs += t2 - t1;
    s.compileOnlyMs += compiled - t1;
    s.instantiateMs += t2 - compiled;
    if (this.trace) this.log(`a64sim: batch at ${hex(pc)}: ${n} blocks, ${t.wasm.length} bytes`);
    return this.known.get(pc);
  }

  /** Runs until the calling thread reaches stopPc; eligible green threads share this dispatcher. */
  runUntil(stopPc) {
    const th = this.sys.th, owner = th.cur;
    th.list[owner].loops++;
    try {
      for (;;) {
        this.mem.w32(STATE + K_HALT, 0);
        const pc = this.pc(), runnable = th.current.status === 'runnable';
        if (th.cur === owner && pc === stopPc && runnable) return;
        if (pc === THREAD_EXIT_PC && th.cur !== owner && runnable) th.finishCurrent();
        if (th.current.status !== 'runnable' || (this.mem.r32(STATE + K_BUDGET) | 0) <= 0) {
          th.schedule(owner);
          continue;
        }
        const idx = this.blockAt(this.pc());
        const f = this.funcs[idx];
        if (!f) throw new Error(`no function at ${idx}`);
        this.stats.entries++;
        f();
      }
    } finally {
      th.list[owner].loops--;
    }
  }

  /** calls the guest function at pc with integer arguments (9th+ on the stack) and returns x0. The whole CpuState is
   *  restored afterwards, so a handler of the caller's svc can call into the guest (callbacks, initializers). */
  callGuest(pc, args) {
    const mem = this.mem;
    const saved = mem.bytes(STATE, STATE_SIZE).slice();
    let sp = this.depth === 0 ? BigInt(this.stackTop) : (this.sp() - 128n) & ~15n;
    const extra = Math.max(0, args.length - 8);
    sp = (sp - BigInt(8 * extra)) & ~15n;
    args.forEach((a, i) => {
      if (i < 8) this.setX(i, BigInt(a));
      else mem.w64(sp + BigInt(8 * (i - 8)), BigInt(a));
    });
    this.setX(30, EXIT_PC);
    this.setSp(sp);
    this.setPc(BigInt(pc));
    this.depth++;
    try {
      this.runUntil(EXIT_PC);
    } finally {
      this.depth--;
    }
    const x0 = this.x(0);
    mem.write(STATE, saved);
    return x0;
  }
}
