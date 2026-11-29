// Browser counterparts of a64sim's filesystem/metadata host calls. Device writes stay in the Worker.
import { lin } from './mem.js';
const enc = new TextEncoder();
const failOrRet = (c, e) => e ? c.fail(e) : c.ret(0);

function hReadlink(c) {
  const path = c.statPath(c.mem.cstr(c.x(0))), st = c.fs.stat(path, false);
  if (!st) { c.fail(2); return; }
  const target = c.fs.readlink(path);
  if (target === null) { c.fail(22); return; }
  const b = enc.encode(target).subarray(0, c.xn(2));
  c.mem.write(c.x(1), b); c.ret(b.length);
}
function hGetdirentries(c) {
  const ent = c.fds.get(c.xi(0)), m = c.mem, buf = lin(c.x(1)), cap = c.xn(2), base = c.x(3);
  if (!ent) { c.fail(9); return; }
  if (!ent.st.isdir) { c.fail(20); return; }
  ent.entries ??= c.fs.list(ent.path);
  if (ent.entries === null) { c.fail(2); return; }
  let used = 0;
  if (base) m.w64(base, ent.pos);
  while (ent.pos < ent.entries.length) {
    const e = ent.entries[ent.pos], name = enc.encode(e.name), len = Math.ceil((22 + name.length) / 8) * 8;
    if (used + len > cap) break;
    const a = buf + used;
    m.bytes(a, len).fill(0);
    m.w64(a, e.ino); m.w64(a + 8, ent.pos + 1); m.w16(a + 16, len); m.w16(a + 18, name.length);
    m.w8(a + 20, e.type); m.write(a + 21, name);
    ent.pos++; used += len;
  }
  if (!used && ent.pos < ent.entries.length) { c.fail(22); return; }
  c.ret(used);
}
function hTruncate(c, i) {
  const fd = c.thunks[i].name.includes('ftruncate');
  const ent = fd ? c.fds.get(c.xi(0)) : null;
  const node = fd ? ent?.node : c.fs.files.get(c.statPath(c.mem.cstr(c.x(0))));
  if (fd && (!ent || (ent.flags & 3) === 0)) { c.fail(9); return; }
  if (!node) { c.fail(fd ? 9 : 2); return; }
  const size = Number(BigInt.asIntN(64, c.x(1)));
  if (size < 0) { c.fail(22); return; }
  failOrRet(c, c.fs.truncateNode(node, size));
}
function hMkdir(c) { failOrRet(c, c.fs.mkdir(c.absPath(c.mem.cstr(c.x(0))), c.xn(1))); }
function hUnlink(c) { failOrRet(c, c.fs.unlink(c.absPath(c.mem.cstr(c.x(0))))); }
function hRename(c) { failOrRet(c, c.fs.rename(c.absPath(c.mem.cstr(c.x(0))), c.absPath(c.mem.cstr(c.x(1))))); }
function hSync(c) { if (c.fds.has(c.xi(0))) c.ret(0); else c.fail(9); }
function hProcPidinfo(c) {
  const pid = c.xn(0) || c.pid, flavor = c.xn(1), buf = lin(c.x(3)), size = c.xn(4), m = c.mem;
  const process = c.kernel.rpc('proc.info', { pid });
  if (!process) { c.fail(3); return; }
  const need = {3: 136, 13: 64, 17: 56, 18: 192}[flavor];
  if (!need) { c.fail(22); return; }
  if (!buf || size < need) { c.fail(12); return; }
  m.bytes(buf, need).fill(0);
  const name = enc.encode(process.path.split('/').pop());
  const uniq = a => { m.w32(a, pid); m.w64(a + 16, 0x10000 + pid); m.w64(a + 24, 0x10000 + process.parent); m.w32(a + 32, 1); };
  if (flavor === 17) uniq(buf);
  else if (flavor === 13) {
    [pid, process.parent, pid, process.status === null ? 2 : 5].forEach((v, k) => m.w32(buf + k * 4, v));
    m.write(buf + 16, name.subarray(0, 15));
    [0, 501, 20, 501, 20, 501, 20].forEach((v, k) => m.w32(buf + 32 + k * 4, v));
  } else {
    [0, process.status === null ? 2 : 5, 0, pid, process.parent, 501, 20, 501, 20, 501, 20].forEach((v, k) => m.w32(buf + k * 4, v));
    m.write(buf + 48, name.subarray(0, 15)); m.write(buf + 64, name.subarray(0, 31)); m.w32(buf + 100, pid);
    if (flavor === 18) uniq(buf + 136);
  }
  c.ret(need);
}
function hTaskInfo(c) {
  if (c.xn(0) !== 0x203 || c.xn(1) !== 15 || !c.x(2) || !c.x(3) || c.mem.r32(c.x(3)) < 8) { c.ret(4); return; }
  [501, 501, 20, 501, 20, c.pid, c.pid, 1].forEach((v, k) => c.mem.w32(lin(c.x(2)) + k * 4, v));
  c.mem.w32(c.x(3), 8); c.ret(0);
}
function hStrncpy(c) {
  const dst = lin(c.x(0)), src = lin(c.x(1)), n = c.xn(2), m = c.mem;
  let count = 0;
  while (count < n && m.r8(src + count)) { m.w8(dst + count, m.r8(src + count)); count++; }
  m.bytes(dst + count, n - count).fill(0); c.ret(dst);
}
function hFlsl(c) {
  let v = c.x(0), n = 0;
  while (v) { v >>= 1n; n++; }
  c.ret(n);
}
function hVoucher(c, i) {
  const name = c.thunks[i].name;
  if (name.includes('clear') && c.x(0)) {
    const a = lin(c.x(0)), bits = c.mem.r32(a);
    if ([17, 19].includes((bits >>> 16) & 255)) { c.mem.w32(a + 16, 0); c.mem.w32(a, bits & ~0x00ff0000); }
  }
  c.ret(name.includes('adopt') ? -1n : 0);
}
const handlers = {
  getdirentries64: hGetdirentries, readlink: hReadlink, mkdir: hMkdir, unlink: hUnlink, rename: hRename,
  ftruncate: hTruncate, truncate: hTruncate, fsync: hSync, fsync_nocancel: hSync,
  proc_pidinfo: hProcPidinfo, task_info: hTaskInfo,
  strncpy: hStrncpy, platform_strncpy: hStrncpy, flsl: hFlsl,
  // No host sockets are exposed to the page: socket creation fails with EAFNOSUPPORT.
  socket: c => c.fail(47), connect: c => c.fail(9), sendto: c => c.fail(9),
  voucher_mach_msg_set: hVoucher, voucher_mach_msg_clear: hVoucher, voucher_mach_msg_adopt: hVoucher,
};
export function handler(b) { return handlers[b] ?? null; }
