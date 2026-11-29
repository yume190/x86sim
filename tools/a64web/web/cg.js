// SimFramebuffer's Linux trap ABI and SFBR ring reader (cli/libexec/fbring.py).
export function linuxSvc(c) {
  const nr = c.xn(8), addr = c.xn(0), len = c.xn(1);
  const mapping = c.sharedMaps.find(m => addr >= m.addr && addr < m.addr + m.len);
  if (nr === 202 && len === 1) { // futex(addr, FUTEX_WAKE, count)
    c.syncSharedFiles();
    const presented = mapping ? present(c, mapping) : false;
    c.ret(presented && c.xn(2) > 0 ? 1 : 0);
  } else if (nr === 28 && c.xn(2) === 9) { // madvise(addr, len, MADV_REMOVE)
    if (!mapping || addr + len > mapping.addr + mapping.len) { c.ret(-22); return; }
    c.mem.bytes(addr, len).fill(0);
    c.syncSharedFiles();
    c.ret(0);
  } else throw new Error(`unsupported SimFramebuffer Linux syscall ${nr} at pc 0x${(c.vm.pc() - 4n).toString(16)}`);
}
function present(c, mapping) {
  const m = c.mem, base = mapping.addr - mapping.offset;
  if (mapping.offset !== 0 || mapping.len < 4096 || m.r32(base) !== 0x52424653) return false;
  const slots = m.r32(base + 8), slotBytes = m.r32(base + 12), seq = m.r64(base + 32), latest = m.r32(base + 40);
  if (!seq || !slots || slots > 4 || latest >= slots) return false;
  const rec = base + 64 + 32 * latest, slotSeq = m.r64(rec);
  const width = m.r32(rec + 16), height = m.r32(rec + 20), stride = m.r32(rec + 24), size = stride * height;
  const pixels = base + 4096 + latest * slotBytes;
  if (!slotSeq || !width || !height || stride < width * 4 || size > slotBytes || pixels + size > base + mapping.len) return false;
  if (mapping.lastFrame === slotSeq) return false;
  const bgra = m.bytes(pixels, size).slice();
  if (m.r64(rec) !== slotSeq) return false;
  mapping.lastFrame = slotSeq;
  c.frames++;
  c.io.frame({ width, height, stride, seq: String(slotSeq), bgra });
  return true;
}
