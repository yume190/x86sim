// Guest memory (port of tools/a64sim/src/mem.rs): one wasm memory64 where guest address g is linear address g. The
// browser build is 16 GB (the largest memory64 Chromium accepts: 262144 pages), not the 64 GB of the native a64sim, so
// the window is 4 GB .. 16 GB and the arena (anonymous mappings, stacks, our own guest-visible objects) is 12..16 GB.
// The arm64 commpage (0xFFFFFC000 natively) is the last page: the translator is built with
// -DA64WASM_COMMPAGE_AT=0x3FFFFC000 and moves guest accesses to the native address there (tools/a64wasm/src/abi.h).
// There is no mmap: files are copied into the memory (Sys.mmap through the virtual file system), and "dropping a
// mapping" is zero-filling it. The memory never grows or moves, so one set of views is valid for the whole run.

export const WINDOW_LO = 0x1_0000_0000;
export const WINDOW_HI = 0x4_0000_0000; // 16 GB
export const PAGE = 0x4000;
export const COMMPAGE = 0x3_FFFF_C000;
export const ARENA_LO = 0x3_0000_0000;
export const ARENA_HI = COMMPAGE;
export const MEMORY_PAGES = WINDOW_HI / 0x10000; // 262144 wasm pages

export const pageUp = (v) => Math.ceil(v / PAGE) * PAGE;

const TOP_BYTE_MASK = 0x00ff_ffff_ffff_ffffn;

/** guest address (Number or BigInt) -> linear offset as a Number (the top byte of a tagged pointer is ignored) */
export function lin(a) {
  if (typeof a === 'bigint') return Number(a & TOP_BYTE_MASK);
  return a;
}

export class Mem {
  constructor(memory) {
    this.memory = memory;
    this.buffer = memory.buffer;
    this.u8 = new Uint8Array(this.buffer);
    this.dv = new DataView(this.buffer);
    // ranges ever handed to the guest (zero_map / map_file / arena): everything outside is still pristine zero
    // wasm memory, so zero_map only has to clear what overlaps these
    this.touched = []; // sorted, disjoint [lo, hi)
  }

  r64(a) { return this.dv.getBigUint64(lin(a), true); }
  r32(a) { return this.dv.getUint32(lin(a), true); }
  r16(a) { return this.dv.getUint16(lin(a), true); }
  r8(a) { return this.u8[lin(a)]; }
  w64(a, v) { this.dv.setBigUint64(lin(a), BigInt.asUintN(64, BigInt(v)), true); }
  w32(a, v) { this.dv.setUint32(lin(a), Number(v) >>> 0, true); }
  w16(a, v) { this.dv.setUint16(lin(a), v & 0xffff, true); }
  w8(a, v) { this.u8[lin(a)] = v; }

  /** live view of n bytes at a */
  bytes(a, n) { const o = lin(a); return this.u8.subarray(o, o + n); }
  write(a, b) { this.u8.set(b, lin(a)); }

  /** NUL-terminated string at a (UTF-8); "(null)" for a null pointer, as the native host prints it */
  cstr(a) {
    const o = lin(a);
    if (o === 0) return '(null)';
    let e = o;
    while (this.u8[e] !== 0) e++;
    return new TextDecoder().decode(this.u8.subarray(o, e));
  }
  strlen(a) {
    const o = lin(a);
    let e = o;
    while (this.u8[e] !== 0) e++;
    return e - o;
  }

  /** NUL-terminated copy at a fresh arena address */
  putCstr(arena, s) {
    const b = new TextEncoder().encode(s);
    const a = arena.alloc(this, b.length + 1);
    this.write(a, b);
    return a;
  }

  /** replace [a, a + n) with zero-filled anonymous memory (drops any file mapping there) */
  zeroMap(a, n) {
    const lo = Math.floor(lin(a) / PAGE) * PAGE;
    const hi = pageUp(lin(a) + Number(n));
    if (hi > WINDOW_HI) throw new Error(`zero_map ${lo.toString(16)}+${(hi - lo).toString(16)} beyond the 16 GB memory`);
    this.clear(lo, hi);
    this.markTouched(lo, hi);
  }
  /** zero [lo, hi) where the guest may have written (memory outside `touched` is still pristine zero) */
  clear(lo, hi) {
    for (const [l, h] of this.touched) {
      const s = Math.max(l, lo), e = Math.min(h, hi);
      if (s < e) this.u8.fill(0, s, e);
    }
  }

  markTouched(lo, hi) {
    const t = this.touched;
    let i = 0;
    while (i < t.length && t[i][1] < lo) i++;
    let j = i;
    while (j < t.length && t[j][0] <= hi) {
      lo = Math.min(lo, t[j][0]);
      hi = Math.max(hi, t[j][1]);
      j++;
    }
    t.splice(i, j - i, [lo, hi]);
  }

  /** map n bytes of a file at offset off to guest address a (page-aligned): `readInto(off, n, dst)` copies the file's
   *  bytes into dst (a live view of guest memory) and returns how many it could (a file shorter than n); the rest of
   *  the page range is zeroed. The previous content is overwritten by the copy, not cleared first (the dyld cache is
   *  3.7 GB). */
  mapFile(a, n, off, readInto) {
    const o = lin(a);
    if (o % PAGE !== 0 || off % PAGE !== 0) return false;
    const end = pageUp(o + Number(n));
    if (end > WINDOW_HI) return false;
    const got = readInto(off, Number(n), this.u8.subarray(o, o + Number(n)));
    this.clear(o + got, end);
    this.markTouched(o, end);
    return true;
  }
}

export class Arena {
  constructor() { this.next = ARENA_LO; }
  /** fresh, zeroed, page-aligned guest memory (never reused) */
  alloc(mem, size) {
    size = pageUp(Math.max(Number(size), 1));
    const a = this.next;
    if (a + size > ARENA_HI) throw new Error('guest arena exhausted');
    this.next = a + size + PAGE; // a gap page between allocations
    // never handed out before and never written by the guest: still zero; zeroMap only records it
    mem.zeroMap(a, size);
    return a;
  }
}
