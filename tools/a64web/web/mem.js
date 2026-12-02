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
// Host-only residency metadata. Must match the optional browser backend check in wasm_backend.cpp.
export const ABSENT_BITMAP = 0x05000000;

export const pageUp = (v) => Math.ceil(v / PAGE) * PAGE;

const TOP_BYTE_MASK = 0x00ff_ffff_ffff_ffffn;

/** guest address (Number or BigInt) -> linear offset as a Number (the top byte of a tagged pointer is ignored) */
export function lin(a) {
  if (typeof a === 'bigint') return Number(a & TOP_BYTE_MASK);
  return a;
}

export class Mem {
  constructor(memory, lazyCache = false, faultBytes = 0x10000) {
    this.memory = memory;
    this.buffer = memory.buffer;
    this.u8 = new Uint8Array(this.buffer);
    this.dv = new DataView(this.buffer);
    // ranges ever handed to the guest (zero_map / map_file / arena): everything outside is still pristine zero
    // wasm memory, so zero_map only has to clear what overlaps these
    this.touched = []; // sorted, disjoint [lo, hi)
    this.lazyCache = lazyCache;
    this.demandCache = lazyCache;
    this.faultBytes = Math.max(PAGE, pageUp(faultBytes));
    this.absent = new Uint8Array(this.buffer, ABSENT_BITMAP, WINDOW_HI / PAGE);
    this.fileMaps = [];
    this.cacheStats = { cacheMappedBytes: 0, cacheCopiedBytes: 0, cacheFaults: 0, cacheFaultMs: 0 };
  }

  r64(a) { const o = lin(a); this.ensure(o, 8); return this.dv.getBigUint64(o, true); }
  r32(a) { const o = lin(a); this.ensure(o, 4); return this.dv.getUint32(o, true); }
  r16(a) { const o = lin(a); this.ensure(o, 2); return this.dv.getUint16(o, true); }
  r8(a) { const o = lin(a); this.ensure(o, 1); return this.u8[o]; }
  w64(a, v) { const o = lin(a); this.ensure(o, 8); this.dv.setBigUint64(o, BigInt.asUintN(64, BigInt(v)), true); }
  w32(a, v) { const o = lin(a); this.ensure(o, 4); this.dv.setUint32(o, Number(v) >>> 0, true); }
  w16(a, v) { const o = lin(a); this.ensure(o, 2); this.dv.setUint16(o, v & 0xffff, true); }
  w8(a, v) { const o = lin(a); this.ensure(o, 1); this.u8[o] = v; }

  /** live view of n bytes at a; host reads and writes must fault in pages just like translated accesses */
  bytes(a, n) { const o = lin(a); this.ensure(o, n); return this.u8.subarray(o, o + n); }
  write(a, b) { this.bytes(a, b.length).set(b); }

  ensure(a, n) {
    if (!this.lazyCache || n === 0) return;
    const lo = Math.floor(a / PAGE), hi = Math.floor((a + n - 1) / PAGE);
    for (let p = lo; p <= hi; p++) if (this.absent[p]) this.pageIn(p * PAGE);
  }

  pageIn(a) {
    const m = this.fileMaps.find(m => a >= m.lo && a < m.hi);
    if (!m) throw new Error(`absent cache page without backing at ${a.toString(16)}`);
    const t0 = performance.now();
    const stop = Math.min(m.hi, Math.floor(a / this.faultBytes) * this.faultBytes + this.faultBytes);
    // Never refetch resident pages: they may contain private dyld fixups or guest writes.
    let end = a + PAGE;
    while (end < stop && this.absent[end / PAGE]) end += PAGE;
    const off = m.off + a - m.lo;
    const expected = Math.max(0, Math.min(end - a, m.bytesEnd - a, m.size - off));
    if (expected) {
      const got = m.readInto(off, expected, this.u8.subarray(a, a + expected));
      if (got !== expected) throw new Error(`short cache fault read at ${off}: ${got}/${expected}`);
    }
    this.u8.fill(0, a + expected, end);
    // Publish only after the entire read succeeds; an HTTP error unwinds the guest access instead of reading zeros.
    this.absent.fill(0, a / PAGE, end / PAGE);
    this.markTouched(a, end);
    this.cacheStats.cacheCopiedBytes += expected;
    this.cacheStats.cacheFaults++;
    this.cacheStats.cacheFaultMs += performance.now() - t0;
  }

  dropFileMaps(lo, hi) {
    this.absent.fill(0, lo / PAGE, hi / PAGE);
    this.fileMaps = this.fileMaps.flatMap(m => {
      if (m.hi <= lo || m.lo >= hi) return [m];
      const keep = [];
      if (m.lo < lo) keep.push({ ...m, hi: lo });
      if (m.hi > hi) keep.push({ ...m, lo: hi, off: m.off + hi - m.lo });
      return keep;
    });
  }

  /** NUL-terminated string at a (UTF-8); "(null)" for a null pointer, as the native host prints it */
  cstr(a) {
    const o = lin(a);
    if (o === 0) return '(null)';
    return new TextDecoder().decode(this.bytes(o, this.strlen(o)));
  }
  strlen(a) {
    const o = lin(a);
    let e = o;
    while (true) {
      const end = e + PAGE - e % PAGE;
      this.ensure(e, end - e);
      while (e < end) {
        if (this.u8[e] === 0) return e - o;
        e++;
      }
    }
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
    this.dropFileMaps(lo, hi);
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
  mapFile(a, n, off, readInto, file = null) {
    const o = lin(a);
    if (o % PAGE !== 0 || off % PAGE !== 0) return false;
    const end = pageUp(o + Number(n));
    if (end > WINDOW_HI) return false;
    const isCache = file?.path.includes('/com.apple.dyld/dyld_sim_shared_cache_');
    this.dropFileMaps(o, end);
    if (isCache) this.cacheStats.cacheMappedBytes += Number(n);
    if (isCache && this.demandCache) {
      // Do not clear a large anonymous reservation here. The absent bits hide all old contents, and pageIn
      // overwrites every byte (including the file tail) before publishing residency, even after MAP_FIXED.
      this.fileMaps.push({ lo: o, hi: end, off, readInto, size: file.size, bytesEnd: o + Number(n) });
      this.absent.fill(1, o / PAGE, end / PAGE);
      return true;
    }
    const got = readInto(off, Number(n), this.u8.subarray(o, o + Number(n)));
    if (isCache) this.cacheStats.cacheCopiedBytes += got;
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
