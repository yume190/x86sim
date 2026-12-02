// a64web translator: a64translate.wasm (a64wasm's dynamic translator, tools/a64web/translator) + a64helpers.wasm.
//   const t = await loadTranslator(translatorBytes, helpersBytes);
//   const r = t.translate(pc, readWord);   // { wasm, pcs, guestInsns, unsupported }, throws Error on failure
//   const runtime = t.runtimeWasm();                        // pure helpers for the "rt" import module
//   const imports = t.helperImports(guestMemory);            // { vop, crc32, fp, fpv, vint } for the "a64" import module
const MAX_BLOCKS = 256;
const CHECKED = 1;

export async function loadTranslator(translatorWasmBytes, helpersWasmBytes) {
  const [tmod, hmod] = await Promise.all([WebAssembly.compile(translatorWasmBytes), WebAssembly.compile(helpersWasmBytes)]);
  return Translator.create(tmod, hmod);
}

class Translator {
  static async create(tmod, hmod) {
    const t = new Translator(hmod);
    const wasi = makeWasi(() => t.mem);
    const instance = await WebAssembly.instantiate(tmod, {
      env: {
        host_read32: (addr, out) => {
          const w = t.readWord(addr);
          if (w === null || w === undefined) return 0;
          t.view().setUint32(out, w >>> 0, true);
          return 1;
        },
      },
      wasi_snapshot_preview1: wasi,
    });
    t.x = instance.exports;
    t.mem = t.x.memory;
    t.x._initialize();
    return t;
  }

  constructor(hmod) {
    this.hmod = hmod;
    this.readWord = null;
  }

  view() { return new DataView(this.mem.buffer); }

  cstr(p) {
    const u8 = new Uint8Array(this.mem.buffer);
    let e = p;
    while (u8[e]) e++;
    return new TextDecoder().decode(u8.subarray(p, e));
  }

  runtimeWasm() {
    const p = this.x.a64_runtime_wasm(), len = this.x.a64_runtime_len();
    return new Uint8Array(this.mem.buffer, p, len);
  }

  translate(pc, readWord, lazyCache = false) {
    if (lazyCache && this.x.a64_lazy_cache_version?.() !== 1)
      throw new Error('lazy cache requires a rebuilt browser translator (a64_lazy_cache_version=1)');
    const x = this.x;
    this.readWord = readWord;
    let b;
    try {
      b = x.a64_translate(BigInt.asUintN(64, BigInt(pc)), MAX_BLOCKS, CHECKED | (lazyCache ? 2 : 0));
    } finally {
      this.readWord = null;
    }
    try {
      const err = x.a64_batch_error(b);
      if (err) throw new Error(this.cstr(err));
      const p = x.a64_batch_wasm(b), len = x.a64_batch_len(b);
      const wasm = new Uint8Array(this.mem.buffer, p, len).slice();
      const pcs = [];
      for (let i = 0, n = x.a64_batch_blocks(b); i < n; i++) pcs.push(BigInt.asUintN(64, x.a64_batch_pc(b, i)));
      const unsupported = [];
      for (let i = 0, n = x.a64_batch_unsupported(b); i < n; i++)
        unsupported.push([BigInt.asUintN(64, x.a64_batch_unsupported_pc(b, i)), this.cstr(x.a64_batch_unsupported_op(b, i))]);
      return { wasm, pcs, guestInsns: x.a64_batch_guest_insns(b), unsupported };
    } finally {
      x.a64_batch_free(b);
    }
  }

  // The helper adapter instance for one guest memory: v128 values stay in wasm (they cannot cross the JS boundary).
  helperImports(guestMemory) {
    const inst = new WebAssembly.Instance(this.hmod, {
      env: { guest: guestMemory },
      t: {
        memory: this.mem, a64_scratch: this.x.a64_scratch, a64_vop: this.x.a64_vop, a64_crc32: this.x.a64_crc32,
        a64_fp: this.x.a64_fp, a64_fpv: this.x.a64_fpv, a64_vint: this.x.a64_vint,
      },
    });
    const { vop, crc32, fp, fpv, vint } = inst.exports;
    return { vop, crc32, fp, fpv, vint };
  }
}

// The WASI the reactor imports: stdout/stderr to the console, a clock, no environment, no files.
function makeWasi(mem) {
  const dec = new TextDecoder();
  const pending = { 1: '', 2: '' };
  const flush = (fd, final) => {
    const lines = pending[fd].split('\n');
    pending[fd] = final ? '' : lines.pop();
    for (const l of lines) if (l || final) (fd === 2 ? console.error : console.log)(l);
  };
  const dv = () => new DataView(mem().buffer);
  return {
    environ_sizes_get: (c, s) => { dv().setUint32(c, 0, true); dv().setUint32(s, 0, true); return 0; },
    environ_get: () => 0,
    clock_time_get: (id, _prec, out) => {
      const ns = id === 0 ? BigInt(Date.now()) * 1000000n : BigInt(Math.round(performance.now() * 1e6));
      dv().setBigUint64(out, ns, true);
      return 0;
    },
    fd_close: () => 0,
    fd_fdstat_get: (_fd, out) => { new Uint8Array(mem().buffer, out, 24).fill(0); dv().setUint8(out, 2); return 0; },
    fd_seek: () => 70,  // ESPIPE
    fd_write: (fd, iovs, n, nwritten) => {
      const m = mem(), v = new DataView(m.buffer);
      let total = 0;
      for (let i = 0; i < n; i++) {
        const p = v.getUint32(iovs + i * 8, true), l = v.getUint32(iovs + i * 8 + 4, true);
        if (fd === 1 || fd === 2) pending[fd] += dec.decode(new Uint8Array(m.buffer, p, l), { stream: true });
        total += l;
      }
      if (fd === 1 || fd === 2) flush(fd, false);
      v.setUint32(nwritten, total, true);
      return 0;
    },
    proc_exit: (code) => { throw new Error(`a64translate.wasm called proc_exit(${code})`); },
  };
}
