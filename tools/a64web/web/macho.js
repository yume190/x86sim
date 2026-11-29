// Mach-O pieces the loader needs (port of tools/a64sim/src/macho.rs): segments and entry point of an image file,
// export tries (read and write), images of the dyld shared cache, and the stub dylibs that stand in for the host's
// libsystem_kernel/platform/pthread (the iOS simulator cache only has header-only placeholders for them).
// Addresses are Numbers: every address of the cache, the executables and the 16 GB guest is far below 2^53.

export const LC_SEGMENT_64 = 0x19;
export const LC_UNIXTHREAD = 0x5;
export const LC_MAIN = 0x8000_0028;
export const LC_DYLD_EXPORTS_TRIE = 0x8000_0033;
const CPU_ARM64 = 0x0100_000c;

const dvOf = (b) => new DataView(b.buffer, b.byteOffset, b.byteLength);
const u32at = (b, o) => dvOf(b).getUint32(o, true);
const u64at = (b, o) => Number(dvOf(b).getBigUint64(o, true));
function name16(b, o) {
  let e = o;
  while (e < o + 16 && b[e] !== 0) e++;
  return new TextDecoder().decode(b.subarray(o, e));
}

/** header + load commands of an arm64 (thin or fat) Mach-O file given as bytes (at least the header region).
 *  Returns {slice, segments, unixthreadPc, mainOff, lo(), hi()} */
export function parse(file) {
  let slice = 0;
  const dv = dvOf(file);
  if (file.length >= 8 && dv.getUint32(0, false) === 0xcafe_babe) {
    const n = dv.getUint32(4, false);
    let found = false;
    for (let i = 0; i < n; i++) {
      const e = 8 + 20 * i;
      if (dv.getUint32(e, false) === CPU_ARM64) {
        slice = dv.getUint32(e + 8, false);
        found = true;
      }
    }
    if (!found) throw new Error('fat file without an arm64 slice');
  }
  const h = file.subarray(slice);
  if (u32at(h, 0) !== 0xfeed_facf || u32at(h, 4) !== CPU_ARM64) throw new Error('not an arm64 Mach-O');
  if ((u32at(h, 8) & 0xff) === 2) throw new Error('arm64e is not supported');
  const img = {
    slice, segments: [], unixthreadPc: null, mainOff: null,
    lo() { return Math.min(...this.segments.map((s) => s.vmaddr)); },
    hi() { return Math.max(...this.segments.map((s) => s.vmaddr + s.vmsize)); },
  };
  const ncmds = u32at(h, 16);
  let lc = 32;
  for (let i = 0; i < ncmds; i++) {
    const cmd = u32at(h, lc), size = u32at(h, lc + 4);
    if (cmd === LC_SEGMENT_64) {
      const s = {
        name: name16(h, lc + 8), vmaddr: u64at(h, lc + 24), vmsize: u64at(h, lc + 32),
        fileoff: u64at(h, lc + 40), filesize: u64at(h, lc + 48), initprot: u32at(h, lc + 60),
      };
      if (!(s.initprot === 0 && s.filesize === 0)) img.segments.push(s);
    } else if (cmd === LC_UNIXTHREAD) {
      img.unixthreadPc = u64at(h, lc + 16 + 32 * 8); // ARM_THREAD_STATE64 pc
    } else if (cmd === LC_MAIN) {
      img.mainOff = u64at(h, lc + 8);
    }
    lc += size;
  }
  return img;
}

// ---- export tries ------------------------------------------------------------------------------------------------

function uleb(b, p) { // p: {i}
  let r = 0, mul = 1;
  for (;;) {
    const c = b[p.i++];
    r += (c & 0x7f) * mul;
    mul *= 128;
    if (c < 0x80) return r;
  }
}
function putUleb(o, v) {
  for (;;) {
    let c = v % 128;
    v = Math.floor(v / 128);
    if (v !== 0) c |= 0x80;
    o.push(c);
    if (v === 0) break;
  }
}
function ulebLen(v) {
  let n = 1;
  while (v >= 0x80) { v = Math.floor(v / 128); n++; }
  return n;
}

export function cmpBytes(a, b) {
  const n = Math.min(a.length, b.length);
  for (let i = 0; i < n; i++) if (a[i] !== b[i]) return a[i] - b[i];
  return a.length - b.length;
}

/** every export of a trie: Map name -> image offset (null for re-exports), in byte order of the names */
export function readTrie(t) {
  const out = new Map();
  const dec = new TextDecoder();
  function walk(p, prefix, depth) {
    if (p >= t.length || depth > 512) return;
    const q = { i: p };
    const ts = uleb(t, q);
    if (ts !== 0) {
      const r = { i: q.i };
      const flags = uleb(t, r);
      const v = (flags & 8) ? null : uleb(t, r);
      out.set(dec.decode(Uint8Array.from(prefix)), v);
    }
    q.i += ts;
    const n = t[q.i++];
    for (let k = 0; k < n; k++) {
      let len = 0;
      while (t[q.i + len] !== 0) len++;
      const s = t.subarray(q.i, q.i + len);
      q.i += len + 1;
      const off = uleb(t, q);
      const keep = prefix.length;
      for (const c of s) prefix.push(c);
      walk(off, prefix, depth + 1);
      prefix.length = keep;
    }
  }
  walk(0, [], 0);
  const enc = new TextEncoder();
  return new Map([...out].sort((a, b) => cmpBytes(enc.encode(a[0]), enc.encode(b[0]))));
}

/** a trie of (name, value) regular exports -> Uint8Array */
export function writeTrie(entries) {
  const enc = new TextEncoder();
  const v = entries.map(([n, x]) => [enc.encode(n), x]);
  v.sort((a, b) => cmpBytes(a[0], b[0]) || a[1] - b[1]);
  const nodes = [];
  function build(lo, hi, depth) {
    const id = nodes.length;
    nodes.push({ term: null, edges: [], offset: 0 });
    if (lo < hi && v[lo][0].length === depth) {
      nodes[id].term = v[lo][1];
      lo++;
    }
    while (lo < hi) {
      const c = v[lo][0][depth];
      let j = lo;
      while (j < hi && v[j][0][depth] === c) j++;
      const a = v[lo][0], b = v[j - 1][0];
      let l = depth;
      while (l < a.length && l < b.length && a[l] === b[l]) l++;
      const label = a.subarray(depth, l);
      const child = build(lo, j, l);
      nodes[id].edges.push([label, child]);
      lo = j;
    }
    return id;
  }
  build(0, v.length, 0);
  // preorder = creation order; offsets depend on uleb sizes of other offsets: iterate to a fixpoint
  for (;;) {
    let changed = false, off = 0;
    for (const n of nodes) {
      if (n.offset !== off) { n.offset = off; changed = true; }
      const ts = n.term === null ? 0 : 1 + ulebLen(n.term);
      off += ulebLen(ts) + ts + 1;
      for (const [l, c] of n.edges) off += l.length + 1 + ulebLen(nodes[c].offset);
    }
    if (!changed) break;
  }
  const out = [];
  for (const n of nodes) {
    if (n.term !== null) {
      putUleb(out, 1 + ulebLen(n.term));
      putUleb(out, 0);
      putUleb(out, n.term);
    } else {
      out.push(0);
    }
    out.push(n.edges.length);
    for (const [l, c] of n.edges) {
      for (const b of l) out.push(b);
      out.push(0);
      putUleb(out, nodes[c].offset);
    }
  }
  while (out.length % 8 !== 0) out.push(0);
  return Uint8Array.from(out);
}

// ---- the dyld shared cache -----------------------------------------------------------------------------------------

/** The cache's files (main + .01, .02, ...), read through `fs.readRange(path, off, len)` / `fs.statSize(path)` (sync):
 *  only the pieces needed for looking up images are read. */
export class Cache {
  /** fs: {size(path) -> number|null, read(path, off, len) -> Uint8Array}. */
  static open(fs, path) {
    const files = [];
    for (let i = 0; i < 16; i++) {
      const p = i === 0 ? path : `${path}.${String(i).padStart(2, '0')}`;
      const size = fs.size(p);
      if (size === null) break;
      files.push({ path: p, size, head: null });
    }
    if (files.length === 0) throw new Error(`cannot open the shared cache ${path}`);
    return new Cache(fs, files);
  }
  constructor(fs, files) {
    this.fs = fs;
    this.files = files;
    // the first file's header region holds the mappings and the images table with its path strings (< 0x4b500)
    for (const f of files) f.head = fs.read(f.path, 0, Math.min(f.size, f === files[0] ? 0x100000 : 0x4000));
  }
  platform() { return u32at(this.files[0].head, 0xd8); }
  /** [file, file offset] of a cache address */
  locate(addr) {
    for (const f of this.files) {
      const mo = u32at(f.head, 0x10), mc = u32at(f.head, 0x14);
      for (let i = 0; i < mc; i++) {
        const m = mo + 32 * i;
        const a = u64at(f.head, m), sz = u64at(f.head, m + 8), fo = u64at(f.head, m + 16);
        if (addr >= a && addr < a + sz) return [f, fo + addr - a];
      }
    }
    return null;
  }
  /** n bytes at a cache address */
  read(addr, n) {
    const loc = this.locate(addr);
    if (!loc) return null;
    return this.fs.read(loc[0].path, loc[1], n);
  }
  /** load address of the image with this install path */
  image(path) {
    const h = this.files[0].head;
    const io = u32at(h, 0x1c0), ic = u32at(h, 0x1c4);
    const want = new TextEncoder().encode(path);
    for (let i = 0; i < ic; i++) {
      const e = io + 32 * i;
      const po = u32at(h, e + 24);
      let n = 0;
      while (h[po + n] !== 0) n++;
      if (n === want.length && cmpBytes(h.subarray(po, po + n), want) === 0) return u64at(h, e);
    }
    return null;
  }
  /** the export trie of the image at addr: Map name -> absolute address (null: re-export) */
  exports(addr) {
    let mh = this.read(addr, 32);
    if (!mh) throw new Error('image header not in the cache');
    mh = this.read(addr, 32 + u32at(mh, 20));
    const ncmds = u32at(mh, 16);
    let le = 0, toff = 0, tsize = 0, lc = 32;
    for (let i = 0; i < ncmds; i++) {
      const cmd = u32at(mh, lc), size = u32at(mh, lc + 4);
      if (cmd === LC_SEGMENT_64 && name16(mh, lc + 8) === '__LINKEDIT') le = u64at(mh, lc + 24) - u64at(mh, lc + 40);
      if (cmd === LC_DYLD_EXPORTS_TRIE) { toff = u32at(mh, lc + 8); tsize = u32at(mh, lc + 12); }
      lc += size;
    }
    if (tsize === 0) throw new Error('no export trie');
    const t = this.read(le + toff, tsize);
    if (!t) throw new Error('trie not in the cache');
    const out = new Map();
    for (const [k, v] of readTrie(t)) out.set(k, v === null ? null : v + addr);
    return out;
  }
}

// ---- stub dylibs ---------------------------------------------------------------------------------------------------

/** An MH_DYLIB for `install`: function exports are "svc #thunk; ret" in __TEXT, data exports are bytes in __DATA.
 *  funcs: [name, thunk index][]; data: [name, Uint8Array][]. platform: the cache's (7 = iOS simulator). */
export function stubDylib(install, funcs, data, platform) {
  const PAGE = 0x4000, CODE = 0x1000;
  const up = (v) => Math.ceil(v / PAGE) * PAGE;
  const code = [];
  const entries = [];
  for (const [name, idx] of funcs) {
    entries.push([name, CODE + 4 * code.length]);
    code.push((0xd400_0001 | (idx << 5)) >>> 0); // svc #idx
    code.push(0xd65f_03c0);
  }
  const textSize = up(CODE + 4 * code.length);
  const dseg = [];
  for (const [name, bytes] of data) {
    while (dseg.length % 16 !== 0) dseg.push(0);
    entries.push([name, textSize + dseg.length]);
    for (const b of bytes) dseg.push(b);
  }
  const dataSize = Math.max(up(dseg.length), PAGE);
  const trie = writeTrie(entries);
  const leOff = textSize + dataSize;
  const strOff = leOff + trie.length;
  const leSize = trie.length + 8;
  const f = new Uint8Array(leOff + leSize);
  const fdv = new DataView(f.buffer);

  const cmds = [];
  let ncmds = 0;
  const add = (c) => { for (const b of c) cmds.push(b); ncmds++; };
  const pu32 = (a, v) => { a.push(v & 0xff, (v >>> 8) & 0xff, (v >>> 16) & 0xff, (v >>> 24) & 0xff); };
  const pu64 = (a, v) => { pu32(a, v % 0x1_0000_0000); pu32(a, Math.floor(v / 0x1_0000_0000)); };
  const seg = (name, vm, vms, fo, fs, prot, nsects) => {
    const c = [];
    pu32(c, LC_SEGMENT_64);
    pu32(c, 72 + 80 * nsects);
    const n = new Uint8Array(16);
    n.set(new TextEncoder().encode(name));
    for (const b of n) c.push(b);
    for (const x of [vm, vms, fo, fs]) pu64(c, x);
    pu32(c, prot);
    pu32(c, prot);
    pu32(c, nsects);
    pu32(c, 0);
    return c;
  };
  {
    const t = seg('__TEXT', 0, textSize, 0, textSize, 5, 1);
    const s = new Uint8Array(80);
    const sv = new DataView(s.buffer);
    s.set(new TextEncoder().encode('__text'), 0);
    s.set(new TextEncoder().encode('__TEXT'), 16);
    sv.setBigUint64(32, BigInt(CODE), true);
    sv.setBigUint64(40, BigInt(4 * code.length), true);
    sv.setUint32(48, CODE, true);
    sv.setUint32(52, 2, true);
    sv.setUint32(64, 0x8000_0400, true); // pure + some instructions
    for (const b of s) t.push(b);
    add(t);
  }
  add(seg('__DATA', textSize, dataSize, textSize, dataSize, 3, 0));
  add(seg('__LINKEDIT', leOff, up(leSize), leOff, leSize, 1, 0));
  {
    const ib = new TextEncoder().encode(install);
    const padded = (ib.length + 8) & ~7;
    const c = [];
    for (const v of [0xd, 24 + padded, 24, 1, 0x10000, 0x10000]) pu32(c, v); // LC_ID_DYLIB
    const s = new Uint8Array(padded);
    s.set(ib);
    for (const b of s) c.push(b);
    add(c);
  }
  {
    const c = [];
    for (const v of [LC_DYLD_EXPORTS_TRIE, 16, leOff, trie.length]) pu32(c, v);
    add(c);
  }
  {
    const c = [];
    for (const v of [0x2, 24, strOff, 0, strOff, 8]) pu32(c, v); // LC_SYMTAB, no symbols
    add(c);
  }
  {
    const c = new Array(80).fill(0); // LC_DYSYMTAB, empty
    c[0] = 0xb;
    c[4] = 80;
    add(c);
  }
  {
    const c = [];
    pu32(c, 0x1b); // LC_UUID
    pu32(c, 24);
    const u = new Uint8Array(16);
    const ib = new TextEncoder().encode(install);
    for (let k = 0; k < ib.length; k++) u[k % 16] ^= (Math.imul(ib[k], 31) + k) & 0xff;
    u[6] = (u[6] & 0x0f) | 0x40;
    for (const b of u) c.push(b);
    add(c);
  }
  {
    const c = [];
    for (const v of [0x32, 24, platform, 0x1b0000, 0x1b0000, 0]) pu32(c, v); // LC_BUILD_VERSION
    add(c);
  }
  if (32 + cmds.length > CODE) throw new Error('stub dylib header overflow');
  const hdr = [0xfeed_facf, CPU_ARM64, 0, 6 /* MH_DYLIB */, ncmds, cmds.length,
               0x1 | 0x4 | 0x80 | 0x100000 /* NOUNDEFS DYLDLINK TWOLEVEL NO_REEXPORTED_DYLIBS */, 0];
  hdr.forEach((v, i) => fdv.setUint32(4 * i, v >>> 0, true));
  f.set(cmds, 32);
  code.forEach((w, i) => fdv.setUint32(CODE + 4 * i, w, true));
  f.set(dseg, textSize);
  f.set(trie, leOff);
  f[strOff] = 0x20; // b' '
  return f;
}
