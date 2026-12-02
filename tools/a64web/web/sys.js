// The host side of libsystem_kernel, libsystem_platform and libsystem_pthread (the three libraries the iOS
// simulator takes from the host), and dyld_sim's SyscallHelpers: port of tools/a64sim/src/sys.rs. Each export of the
// stub dylibs is "svc #i; ret"; svc i lands in the handler registered for that name. Arguments follow Apple's arm64
// ABI: x0-x7, variadic arguments in 8-byte stack slots. Guest pointers are guest addresses.
//
// Guest threads share the worker through thread.js; Mach IPC and events live in mach.js and kq.js. Files come from
// the virtual file system (vfs.js), stdout/stderr go to the page, and host identity/sysctl values below are recorded
// from the development Mac.

import { PAGE, lin, WINDOW_LO } from './mem.js';
import { normalize } from './vfs.js';
import { Threads, handler as threadHandler } from './thread.js';
import { Mach, handler as machHandler } from './mach.js';
import { Kqueues, handler as kqueueHandler } from './kq.js';
import { handler as ioHandler } from './io.js';
import { linuxSvc } from './cg.js';
import { ProcessState, handler as procHandler } from './proc.js';

export const TASK_PORT = 0x203;
export const THREAD_PORT = 0x303;
export const HOST_PORT = 0x403;
export const REPLY_PORT = 0x503;

// Darwin errno values
const EPERM = 1, ENOENT = 2, EIO = 5, EBADF = 9, ENOMEM = 12, EACCES = 13, EISDIR = 21, EINVAL = 22, ENOTTY = 25,
  ESPIPE = 29, EROFS = 30, ERANGE = 34, EAGAIN = 35, ENOSYS = 78;
const O_ACCMODE = 3, O_CREAT = 0x200, O_TRUNC = 0x400;
const MAP_FIXED = 0x10, MAP_ANON = 0x1000;
const F_GETPATH = 50;
const AT_FDCWD = -2; // Darwin's AT_FDCWD

// ---- constants recorded from the development Mac (what the native a64sim's passthrough returned) -------------------
/** getuid/geteuid and getgid/getegid of the user (id: uid=501 gid=20(staff)) */
export const UID = 501, GID = 20;
/** getpid(): any value will do, there is only one process */
export const PID = 4242;
/** kern.boottime of the Mac (sec = 1794762808, usec = 487752): mach_boottime_usec() */
export const BOOT_USEC = 1794762808n * 1_000_000n + 487752n;
/** working directory */
export const CWD = '/';
/** getrlimit: [rlim_cur, rlim_max] per resource (python3 resource.getrlimit on the Mac; RLIM_INFINITY = 2^63-1) */
const INF = 0x7fff_ffff_ffff_ffffn;
export const RLIMITS = {
  0: [INF, INF], // RLIMIT_CPU
  1: [INF, INF], // RLIMIT_FSIZE
  2: [INF, INF], // RLIMIT_DATA
  3: [8372224n, 67092480n], // RLIMIT_STACK
  4: [0n, INF], // RLIMIT_CORE
  5: [INF, INF], // RLIMIT_RSS
  6: [INF, INF], // RLIMIT_MEMLOCK
  7: [6000n, 9000n], // RLIMIT_NPROC
  8: [1048576n, INF], // RLIMIT_NOFILE
};

const hex = (v) => '0x' + BigInt.asUintN(64, BigInt(v)).toString(16);
const enc = new TextEncoder();

/** Exit of the guest process (exit syscall, abort): unwinds out of the translated code to main.js */
export class ExitSignal extends Error {
  constructor(code, message) {
    super(message || `exit(${code})`);
    this.code = code;
  }
}

export class Sys {
  /** vm: the execution engine (vm.js); fs: the injected sync file API (vfs.js); io: {stdout(bytes), stderr(text),
   *  trace(text)}; trace: log every host call */
  constructor(vm, fs, io, trace) {
    this.vm = vm;
    this.mem = vm.mem;
    this.fs = fs;
    this.io = io;
    this.trace = trace;
    this.arena = null; // set by main
    this.thunks = [];
    this.missingLogged = new Set();
    this.self_ = 0; // our pthread_t
    this.tsd = 0; // its TSD array (tpidrro_el0)
    this.errnoAt = 0; // the int TSD slot 1 points at
    this.nextKey = 0x100;
    this.stubFiles = new Map(); // install name -> virtual path of the generated stub dylib
    this.memFiles = new Map(); // virtual path -> {bytes, ino}: files that live in the page (the stub dylibs)
    this.fds = new Map(); // fd -> {path, bytes|null, node|null, st, pos, flags}
    this.imageInfos = 0; // dyld_all_image_infos for getProcessInfo
    this.stackTop = 0;
    this.stackSize = 8 << 20;
    this.nextPort = 0x1003;
    this.lastTime = 0;
    this.pid = PID;
    this.ppid = 1;
    this.kernel = null;
    this.sharedMaps = [];
    this.frames = 0;
    this.th = new Threads(this);
    this.mach = new Mach(this);
    this.kq = new Kqueues(this);
    this.proc = new ProcessState(this);
  }

  addThunk(name, h) {
    this.thunks.push({ name, h });
    if (this.thunks.length >= 0xff00) throw new Error('too many thunks');
    return this.thunks.length - 1;
  }

  addMemFile(path, bytes) {
    this.memFiles.set(path, { bytes, ino: 0x1000 + this.memFiles.size });
  }

  // argument access
  x(i) { return this.vm.x(i); }
  xn(i) { return Number(this.vm.x(i)); }
  xi(i) { return Number(BigInt.asIntN(32, this.vm.x(i))); }
  ret(v) { this.vm.setX(0, BigInt.asUintN(64, BigInt(v))); }
  /** Darwin syscall wrapper failure: -1 and errno */
  fail(e) {
    this.mem.w32(this.errnoAt, e);
    this.vm.setX(0, 0xffff_ffff_ffff_ffffn);
  }
  exitProcess(code) { throw new ExitSignal(code); }
  err(text) { this.io.stderr(text); }

  svc(imm) {
    const vm = this.vm;
    if (imm === 0xfffe) { linuxSvc(this); return; }
    if (imm === 0x80) {
      throw new Error(`raw XNU syscall ${BigInt.asIntN(64, this.x(16))} (svc #0x80 at pc ${hex(vm.pc() - 4n)}) is not implemented`);
    }
    if (imm >= this.thunks.length) throw new Error(`svc #${imm.toString(16)} at pc ${hex(vm.pc() - 4n)}: no such host function`);
    const t = this.thunks[imm];
    if (this.trace) {
      this.io.trace(`-> ${t.name}(${hex(this.x(0))}, ${hex(this.x(1))}, ${hex(this.x(2))}, ${hex(this.x(3))}) lr ${hex(this.x(30))}`);
    }
    t.h(this, imm);
  }

  // ---- the virtual file system
  /** absolute canonical virtual path of a path the guest passed, relative to dirfd (or the working directory) */
  absPath(path, dirfd = AT_FDCWD) {
    if (path.startsWith('/')) return normalize(path);
    let base = CWD;
    if (dirfd !== AT_FDCWD) base = this.fds.get(dirfd)?.path ?? CWD;
    return normalize(path, base);
  }
  /** the stub dylib standing in for an install name, else the path itself */
  statPath(path) {
    return this.stubFiles.get(path) ?? this.absPath(path);
  }
  /** stat record of a virtual path (a file of the page or of the server), or null */
  statOf(vpath, follow = true) {
    const m = this.memFiles.get(vpath);
    if (m) {
      const now = [Math.floor(Date.now() / 1000), 0];
      return { dev: 1, mode: 0o100644, nlink: 1, ino: m.ino, size: m.bytes.length, blocks: Math.ceil(m.bytes.length / 512),
               blksize: 4096, rdev: 0, atime: now, mtime: now, ctime: now, birthtime: now, real: vpath, isdir: false };
    }
    return this.fs.stat(vpath, follow);
  }
  allocFd() {
    let fd = 3;
    while (this.fds.has(fd)) fd++;
    return fd;
  }
  /** writes a struct stat (arm64 macOS, INODE64 layout, 144 bytes) */
  writeStat(a, st) {
    a = lin(a);
    const m = this.mem;
    m.bytes(a, 144).fill(0);
    m.w32(a, st.dev); m.w16(a + 4, st.mode); m.w16(a + 6, st.nlink); m.w64(a + 8, st.ino);
    m.w32(a + 16, UID); m.w32(a + 20, GID); m.w32(a + 24, st.rdev);
    for (const [k, t] of [[32, st.atime], [48, st.mtime], [64, st.ctime], [80, st.birthtime]]) {
      m.w64(a + k, t[0]); m.w64(a + k + 8, t[1]);
    }
    m.w64(a + 96, st.size); m.w64(a + 104, st.blocks); m.w32(a + 112, st.blksize);
  }

  openPath(path, flags, mode, dirfd) {
    const stub = this.stubFiles.get(path);
    const vpath = stub ?? this.absPath(path, dirfd);
    let node = this.fs.files.get(vpath) ?? null;
    if ((flags & O_ACCMODE) !== 0 || (flags & (O_CREAT | O_TRUNC)) !== 0) {
      const result = this.fs.openWritable(vpath, flags, mode);
      if (result.error) { this.fail(result.error); return; }
      node = result.node;
    }
    const st = node?.stat ?? this.statOf(vpath);
    if (!st) {
      if (this.trace) this.io.trace(`   open ${vpath} -> ENOENT`);
      this.fail(ENOENT);
      return;
    }
    const fd = this.allocFd();
    this.fds.set(fd, { path: vpath, bytes: this.memFiles.get(vpath)?.bytes ?? null, node, st, pos: 0, flags });
    if (this.trace) this.io.trace(`   open ${vpath} -> ${fd}`);
    this.ret(fd);
  }

  /** copies up to n bytes of fd's file from off into dst (a Uint8Array view); returns the count */
  readFile(ent, off, n, dst) {
    if (ent.node) this.syncSharedFiles(ent.node);
    const bytes = ent.node?.bytes ?? ent.bytes;
    if (bytes) {
      const count = Math.max(0, Math.min(n, ent.st.size - off));
      dst.set(bytes.subarray(off, off + count));
      return count;
    }
    return this.fs.read(ent.path, off, n, dst);
  }

  /** Writes stay in the Worker's device filesystem; RuntimeRoot and executable mounts remain read-only. */
  writeFd(fd, bytes, offset = null) {
    const inherited = this.fds.get(fd)?.stdio;
    if (inherited !== undefined) return this.writeFd(inherited, bytes, offset);
    if (fd === 1 || fd === 2) {
      if (offset !== null) return -ESPIPE;
      if (fd === 1) this.io.stdout(bytes); else this.io.stderr(bytes);
      return bytes.length;
    }
    const ent = this.fds.get(fd);
    if (!ent?.node || (ent.flags & O_ACCMODE) === 0) return -EBADF;
    if (ent.st.isdir) return -EISDIR;
    const off = offset ?? (ent.flags & 8 ? ent.st.size : ent.pos); // O_APPEND
    if (off < 0) return -EINVAL;
    const count = this.fs.writeNode(ent.node, off, bytes);
    if (offset === null) ent.pos = off + count;
    return count;
  }

  syncSharedFiles(node = null) {
    for (const map of this.sharedMaps) {
      if (node && map.node !== node) continue;
      const count = Math.max(0, Math.min(map.len, map.node.stat.size - map.offset));
      if (count) this.fs.writeNode(map.node, map.offset, this.mem.bytes(map.addr, count));
    }
  }

  // ---- the clock
  /** nanoseconds on a monotonic clock (strictly increasing: the browser's timers are coarse) */
  nowNs() {
    let t = Math.round(performance.now() * 1e6);
    if (t <= this.lastTime) t = this.lastTime + 1;
    this.lastTime = t;
    return BigInt(t);
  }
}

// ---- generic ----------------------------------------------------------------------------------------------------

function h_missing(c, i) {
  const name = c.thunks[i].name;
  if (!c.missingLogged.has(name)) {
    c.missingLogged.add(name);
    c.err(`a64sim: not implemented: ${name} (returns 0; lr ${hex(c.x(30))})\n`);
  }
  c.ret(0);
}
const h_zero = (c) => c.ret(0);
const h_one = (c) => c.ret(1);
const h_noop = () => {};
const h_enosys = (c) => c.fail(ENOSYS);
/** Mach call that fails (KERN_FAILURE) */
const h_kern_failure = (c) => c.ret(5);

// ---- files and I/O (the virtual file system) -------------------------------------------------------------------------

/** write/writev route output either to the page's stdio or to the writable device overlay. */
function h_write(c) {
  const n = c.writeFd(c.xi(0), c.mem.bytes(c.x(1), c.xn(2)));
  if (n < 0) c.fail(-n); else c.ret(n);
}
function h_writev(c) {
  const fd = c.xi(0), iov = c.xn(1), cnt = c.xi(2);
  let total = 0;
  for (let k = 0; k < cnt; k++) {
    const len = Number(c.mem.r64(iov + 16 * k + 8));
    const n = c.writeFd(fd, c.mem.bytes(c.mem.r64(iov + 16 * k), len));
    if (n < 0) { if (total) c.ret(total); else c.fail(-n); return; }
    total += n;
  }
  c.ret(total);
}
function h_read(c) {
  const fd = c.xi(0);
  if (fd === 0) { c.ret(0); return; } // stdin: end of file
  const ent = c.fds.get(fd);
  if (!ent) { c.fail(EBADF); return; }
  if (ent.stdio !== undefined) { if (ent.stdio === 0) c.ret(0); else c.fail(EBADF); return; }
  if ((ent.flags & O_ACCMODE) === 1) { c.fail(EBADF); return; }
  if (ent.st.isdir) { c.fail(EISDIR); return; }
  const n = c.readFile(ent, ent.pos, c.xn(2), c.mem.bytes(c.x(1), c.xn(2)));
  ent.pos += n;
  c.ret(n);
}
function h_pread(c) {
  const ent = c.fds.get(c.xi(0));
  if (!ent) { c.fail(EBADF); return; }
  if (ent.st.isdir) { c.fail(EISDIR); return; }
  const n = c.xn(2);
  c.ret(c.readFile(ent, c.xn(3), n, c.mem.bytes(c.x(1), n)));
}
function h_pwrite(c) {
  const n = c.writeFd(c.xi(0), c.mem.bytes(c.x(1), c.xn(2)), Number(BigInt.asIntN(64, c.x(3))));
  if (n < 0) c.fail(-n); else c.ret(n);
}
function h_close(c) {
  const fd = c.xi(0);
  if (fd <= 2) { c.ret(0); return; } // the guest does not close the page's stdio
  if (!c.fds.delete(fd)) { c.fail(EBADF); return; }
  c.ret(0);
}
function h_open(c) {
  const path = c.mem.cstr(c.x(0));
  c.openPath(path, c.xi(1), Number(c.vm.stackArg(0)) >>> 0, AT_FDCWD);
}
function h_openat(c) {
  const path = c.mem.cstr(c.x(1));
  c.openPath(path, c.xi(2), Number(c.vm.stackArg(0)) >>> 0, c.xi(0));
}
function doStat(c, vpath, out, follow) {
  const st = c.statOf(vpath, follow);
  if (!st) { c.fail(ENOENT); return; }
  c.writeStat(out, st);
  c.ret(0);
}
const h_stat = (c) => doStat(c, c.statPath(c.mem.cstr(c.x(0))), c.x(1), true);
const h_lstat = (c) => doStat(c, c.statPath(c.mem.cstr(c.x(0))), c.x(1), false);
/** stdin/stdout/stderr: the page's pipes (so stdio buffers fully, as under a pipe) */
const STDIO_STAT = { dev: 0, mode: 0o010600, nlink: 1, ino: 0, size: 0, blocks: 0, blksize: 4096, rdev: 0,
                     atime: [0, 0], mtime: [0, 0], ctime: [0, 0], birthtime: [0, 0], isdir: false };
function h_fstat(c) {
  const fd = c.xi(0);
  const ent = c.fds.get(fd);
  const st = (fd >= 0 && fd <= 2) || ent?.stdio !== undefined ? STDIO_STAT : ent?.st;
  if (!st) { c.fail(EBADF); return; }
  c.writeStat(c.x(1), st);
  c.ret(0);
}
function h_fstatat(c) {
  const d = c.xi(0);
  const path = c.mem.cstr(c.x(1));
  const vpath = c.stubFiles.get(path) ?? c.absPath(path, d);
  doStat(c, vpath, c.x(2), (c.xi(3) & 0x20) === 0); // AT_SYMLINK_NOFOLLOW = 0x20
}
function h_lseek(c) {
  const fd = c.xi(0);
  const ent = c.fds.get(fd);
  if (!ent) { c.fail(fd <= 2 ? ESPIPE : EBADF); return; }
  if (ent.stdio !== undefined) { c.fail(ESPIPE); return; }
  const off = Number(BigInt.asIntN(64, c.x(1)));
  const whence = c.xi(2);
  const base = whence === 0 ? 0 : whence === 1 ? ent.pos : whence === 2 ? ent.st.size : -1;
  if (base < 0 || base + off < 0) { c.fail(EINVAL); return; }
  ent.pos = base + off;
  c.ret(ent.pos);
}
/** fcntl(fd, cmd, ...): the argument is the first stack slot */
function h_fcntl(c) {
  const fd = c.xi(0), cmd = c.xi(1), arg = c.vm.stackArg(0);
  const ent = c.fds.get(fd);
  if (cmd === F_GETPATH) {
    if (!ent) { c.fail(EBADF); return; }
    const b = enc.encode(ent.path);
    c.mem.write(arg, b);
    c.mem.w8(Number(arg) + b.length, 0);
    c.ret(0);
    return;
  }
  // Code signatures: nothing here is executed natively, and the stub dylibs are unsigned; as under Darling (no code
  // signing) every signature registration and library validation succeeds. F_ADDFILESIGS_RETURN reports the whole file
  // as covered (fsignatures_t.fs_file_start, read back by dyld).
  if (cmd === 59 || cmd === 61 || cmd === 83 || cmd === 97 || cmd === 98) { // F_ADDSIGS F_ADDFILESIGS F_ADDFILESIGS_FOR_DYLD_SIM F_ADDFILESIGS_RETURN F_CHECK_LV
    if (cmd === 97 && arg !== 0n) c.mem.w64(arg, INF);
    c.ret(0);
    return;
  }
  if (fd > 2 && !ent) { c.fail(EBADF); return; }
  if (cmd === 1) { c.ret(ent?.cloexec ? 1 : 0); return; }
  if (cmd === 2) { if (ent) ent.cloexec = Boolean(arg & 1n); c.ret(0); return; }
  if (cmd === 3) { c.ret(ent?.flags ?? 0); return; }
  if (cmd === 4) { if (ent) ent.flags = (ent.flags & 3) | (Number(arg) & ~3); c.ret(0); return; }
  c.ret(0); // F_NOCACHE/F_RDAHEAD and remaining advisory commands have no effect on the virtual filesystem.
}
/** ioctl: the page's stdio is not a terminal */
function h_ioctl(c) { c.fail(ENOTTY); }
function h_getcwd(c) {
  const b = enc.encode(CWD);
  if (c.xn(1) < b.length + 1) { c.fail(ERANGE); return; }
  c.mem.write(c.x(0), b);
  c.mem.w8(c.xn(0) + b.length, 0);
  c.ret(c.x(0));
}
function h_realpath(c) {
  const out = c.x(1);
  const p = c.stubFiles.get(c.mem.cstr(c.x(0))) ?? c.absPath(c.mem.cstr(c.x(0)));
  const real = c.memFiles.has(p) ? p : c.fs.realpath(p);
  if (real === null) { c.fail(ENOENT); return; }
  const b = enc.encode(real);
  c.mem.write(out, b);
  c.mem.w8(Number(out) + b.length, 0);
  c.ret(out);
}
function h_access(c) {
  const st = c.statOf(c.statPath(c.mem.cstr(c.x(0))));
  if (!st) { c.fail(ENOENT); return; }
  const mode = c.xi(1);
  if (((mode & 2) && !c.fs.isWritable(st.real)) || ((mode & 1) && !(st.mode & 0o111))) { c.fail(EACCES); return; }
  c.ret(0);
}
function h_getentropy(c) {
  const n = c.xn(1);
  if (n > 256) { c.fail(EIO); return; }
  crypto.getRandomValues(c.mem.bytes(c.x(0), n));
  c.ret(0);
}

// ---- sysctl: the values a Mac answers (constants recorded with sysctl(8) on the development Mac) -------------------
const u32b = (v) => { const b = new Uint8Array(4); new DataView(b.buffer).setUint32(0, v, true); return b; };
const u64b = (v) => { const b = new Uint8Array(8); new DataView(b.buffer).setBigUint64(0, BigInt(v), true); return b; };
const strb = (s) => enc.encode(s + '\0');
const hexb = (h) => Uint8Array.from(h.match(/../g).map((x) => parseInt(x, 16)));
/** name -> {oid, value}; oid as the Mac's sysctlnametomib answers (the guest hands it back to read the value) */
export const SYSCTL = new Map();
function sysctl(name, oid, value) { SYSCTL.set(name, { oid, value }); }
sysctl('hw.optional.arm.caps', [6, 0x1b, 0x2a], hexb('ffeffffb9f000e0c0002000000')); // a 13-byte blob
// libSystem start-up reads these (native --trace of hello); sysctl(8) and sysctlnametomib on the Mac (macOS 27.2.1)
sysctl('kern.osrelease', [1, 2], strb('27.2.0'));
sysctl('kern.osproductversion', [1, 154], strb('27.2.1'));
sysctl('hw.ephemeral_storage', [6, 133], u32b(0));
const oidKey = (o) => o.join('.');
const BY_OID = () => new Map([...SYSCTL].map(([n, e]) => [oidKey(e.oid), e]));
let byOid = null;

/** __sysctl(mib, miblen, oldp, oldlenp, newp, newlen): CTL_SYSCTL/NAME2OID (0, 3) and the mibs it handed out */
function doSysctl(c, mibp, miblen, oldp, oldlenp, newp, newlen) {
  const m = c.mem;
  const mib = [];
  for (let k = 0; k < miblen; k++) mib.push(m.r32(Number(mibp) + 4 * k) | 0);
  let ent;
  if (mib.length === 2 && mib[0] === 0 && mib[1] === 3) { // name -> mib
    const name = new TextDecoder().decode(m.bytes(newp, Number(newlen)));
    ent = SYSCTL.get(name);
    if (c.trace) c.io.trace(`   sysctl name2oid ${name} -> ${ent ? 'ok' : 'ENOENT'}`);
    if (!ent) { c.fail(ENOENT); return; }
    const out = new Uint8Array(4 * ent.oid.length);
    ent.oid.forEach((v, k) => new DataView(out.buffer).setInt32(4 * k, v, true));
    return sysctlOut(c, oldp, oldlenp, out);
  }
  byOid ??= BY_OID();
  ent = byOid.get(oidKey(mib));
  if (c.trace) c.io.trace(`   sysctl mib ${oidKey(mib)} -> ${ent ? 'ok' : 'ENOENT'}`);
  if (!ent) { c.fail(ENOENT); return; }
  if (newp !== 0n) { c.fail(EPERM); return; }
  return sysctlOut(c, oldp, oldlenp, ent.value);
}
function sysctlOut(c, oldp, oldlenp, value) {
  const m = c.mem;
  if (oldlenp === 0n) { c.ret(0); return; }
  const cap = oldp === 0n ? 0 : Number(m.r64(oldlenp));
  m.w64(oldlenp, value.length);
  if (oldp === 0n) { c.ret(0); return; } // size query
  if (cap < value.length) { m.write(oldp, value.subarray(0, cap)); c.fail(ENOMEM); return; }
  m.write(oldp, value);
  c.ret(0);
}
const h_sysctl = (c) => doSysctl(c, c.x(0), c.xn(1), c.x(2), c.x(3), c.x(4), c.x(5));
function sysctlbyname(c, name, oldp, oldlenp, newp, newlen) {
  const n = c.mem.cstr(name);
  const ent = SYSCTL.get(n);
  if (c.trace) c.io.trace(`   sysctlbyname ${n} -> ${ent ? 0 : -1}`);
  if (!ent) { c.fail(ENOENT); return; }
  if (newp !== 0n) { c.fail(EPERM); return; }
  sysctlOut(c, oldp, oldlenp, ent.value);
}
const h_sysctlbyname = (c) => sysctlbyname(c, c.x(0), c.x(1), c.x(2), c.x(3), c.x(4));
/** __sysctlbyname(name, namelen, oldp, oldlenp, newp, newlen) */
const h_sysctlbyname_raw = (c) => sysctlbyname(c, c.x(0), c.x(2), c.x(3), c.x(4), c.x(5));

function h_getrlimit(c) {
  const r = RLIMITS[c.xi(0)];
  if (!r) { c.fail(EINVAL); return; }
  c.mem.w64(c.x(1), r[0]);
  c.mem.w64(Number(c.x(1)) + 8, r[1]);
  c.ret(0);
}
function h_gettimeofday(c) {
  const tv = c.x(0);
  const us = Math.floor((performance.timeOrigin + performance.now()) * 1000);
  if (tv !== 0n) {
    c.mem.w64(tv, Math.floor(us / 1e6));
    c.mem.w32(Number(tv) + 8, us % 1e6);
  }
  c.ret(0);
}
/** mach_boottime_usec(): the host's boot time in microseconds since the epoch (the commpage's on XNU) */
const h_boottime_usec = (c) => c.ret(BOOT_USEC);
/** a call that hands back a new port name through the pointer argument `at` (semaphore_create(task, *sem, ...),
 *  host_get_clock_service(host, id, *clock)): a fresh name, never used for IPC */
function newPortAt(c, at) {
  const port = c.nextPort;
  c.nextPort += 0x100;
  if (at !== 0n) c.mem.w32(at, port);
  c.ret(0);
}
const h_clock_service = (c) => newPortAt(c, c.x(2));
const h_task_is_self = (c) => c.ret(c.x(0) === BigInt(TASK_PORT) ? 1 : 0);
const h_getpid = (c) => c.ret(c.pid);
const h_getuid = (c) => c.ret(UID);
const h_getgid = (c) => c.ret(GID);
function h_exit(c) {
  throw new ExitSignal(c.xi(0) & 0xff);
}
/** abort_with_payload(namespace, code, payload, size, reason, flags) and friends */
function h_abort_with(c, i) {
  const name = c.thunks[i].name;
  const reason = c.mem.cstr(c.x(4));
  c.err(`a64sim: ${name}: namespace ${c.x(0)} code ${hex(c.x(1))}: ${reason} (lr ${hex(c.x(30))})\n`);
  throw new ExitSignal(134);
}
function h_abort(c, i) {
  c.err(`a64sim: ${c.thunks[i].name} (lr ${hex(c.x(30))})\n`);
  throw new ExitSignal(134);
}

// ---- memory -----------------------------------------------------------------------------------------------------

/** mmap(addr, len, prot, flags, fd, off): anonymous memory, or a file range copied into the guest memory */
function h_mmap(c) {
  const addr = c.x(0), len = c.xn(1), flags = c.xi(3), fd = c.xi(4), off = c.xn(5);
  const fixed = (flags & MAP_FIXED) !== 0, anon = (flags & MAP_ANON) !== 0;
  const mem = c.mem;
  const a = fixed ? lin(addr) : c.arena.alloc(mem, len);
  let ok, err = EINVAL;
  if (anon) {
    mem.zeroMap(a, len);
    ok = true;
  } else {
    const ent = c.fds.get(fd);
    if (!ent) { ok = false; err = EBADF; }
    else {
      ok = mem.mapFile(a, len, off, (o, n, dst) => c.readFile(ent, o, n, dst), { path: ent.path, size: ent.st.size });
      if (ok && (flags & 1) && ent.node) c.sharedMaps.push({ addr: a, len, offset: off, node: ent.node });
    }
  }
  if (c.trace) c.io.trace(`   mmap ${hex(addr)}+${hex(len)} flags ${hex(flags)} fd ${fd} off ${hex(off)} -> ${hex(a)} ${ok}`);
  if (ok) c.ret(a); else c.fail(err);
}
function h_munmap(c) {
  const start = c.xn(0), end = start + c.xn(1);
  c.syncSharedFiles();
  c.sharedMaps = c.sharedMaps.flatMap(map => {
    if (map.addr >= end || map.addr + map.len <= start) return [map];
    const parts = [];
    if (map.addr < start) parts.push({ ...map, len: start - map.addr });
    if (map.addr + map.len > end) parts.push({ ...map, addr: end, len: map.addr + map.len - end, offset: map.offset + end - map.addr });
    return parts;
  });
  c.mem.zeroMap(c.x(0), c.xn(1));
  c.ret(0);
}
/** vm_allocate(task, *addr, size, flags): VM_FLAGS_ANYWHERE (1) or at *addr */
function h_vm_allocate(c) {
  const pa = c.x(1), size = c.xn(2), flags = c.xn(3);
  const mem = c.mem;
  let a;
  if (flags & 1) {
    a = c.arena.alloc(mem, size);
  } else {
    a = lin(mem.r64(pa));
    mem.zeroMap(a, size);
  }
  mem.w64(pa, a);
  c.ret(0);
}
/** mach_vm_map(task, *addr, size, mask, flags, object, offset, copy, cur, max, inherit): anonymous only */
function h_vm_map(c) {
  const pa = c.x(1), size = c.xn(2), mask = c.xn(3), flags = c.xn(4), object = c.x(5);
  if (object !== 0n) { c.ret(4); return; } // KERN_INVALID_ARGUMENT: memory objects are not supported
  const mem = c.mem;
  let a;
  if (flags & 1) {
    a = c.arena.alloc(mem, size + mask);
    a = Math.ceil(a / (mask + 1)) * (mask + 1); // (a + mask) & ~mask
  } else {
    a = lin(mem.r64(pa));
    mem.zeroMap(a, size);
  }
  mem.w64(pa, a);
  c.ret(0);
}
function h_vm_deallocate(c) {
  if (c.xn(2) !== 0) c.mem.zeroMap(c.x(1), c.xn(2));
  c.ret(0);
}
/** vm_copy(task, src, size, dst) */
function h_vm_copy(c) {
  const src = lin(c.x(1)), dst = lin(c.x(3)), n = c.xn(2);
  c.mem.ensure(src, n); c.mem.ensure(dst, n);
  c.mem.u8.copyWithin(dst, src, src + n);
  c.ret(0);
}

// ---- Mach -----------------------------------------------------------------------------------------------------------

const h_task_self = (c) => c.ret(TASK_PORT);
const h_host_self = (c) => c.ret(HOST_PORT);
const h_mach_absolute_time = (c) => c.ret(c.nowNs());
function h_timebase_info(c) {
  const a = c.x(0);
  c.mem.w32(a, 1);
  c.mem.w32(Number(a) + 4, 1);
  c.ret(0);
}
function h_task_special_port(c) {
  const which = c.xn(1), at = c.x(2);
  if (!at || which > 16) { c.ret(4); return; }
  const port = which === 1 ? TASK_PORT : which === 4 ? 0x603 : 0x700003 + 0x100 * which;
  c.mach.kernelName(port);
  c.mem.w32(at, port); c.ret(0);
}
function h_mach_get_times(c) {
  const now = c.nowNs(), m = c.mem;
  if (c.x(0)) m.w64(c.x(0), now);
  if (c.x(1)) m.w64(c.x(1), now);
  if (c.x(2)) {
    const at = c.xn(2), ms = Date.now();
    m.w64(at, Math.floor(ms / 1000)); m.w64(at + 8, (ms % 1000) * 1e6);
  }
  c.ret(0);
}
function h_cpu_number(c) { if (c.x(0)) c.mem.w64(c.x(0), 0); c.ret(0); }

// ---- errno, TSD, pthread ----------------------------------------------------------------------------------------

const h_error = (c) => c.ret(c.errnoAt);
const h_stacksize = (c) => c.ret(c.stackSize);
const h_stackaddr = (c) => c.ret(c.stackTop);
function h_key_create(c) {
  const k = c.nextKey++;
  c.mem.w64(c.x(0), k);
  c.ret(0);
}
const h_getspecific = (c) => c.ret(c.mem.r64(c.tsd + 8 * c.xn(0)));
function h_setspecific(c) {
  c.mem.w64(c.tsd + 8 * c.xn(0), c.x(1));
  c.ret(0);
}
/** pthread_once(once_t*, fn): our "done" mark is the second word */
function h_pthread_once(c) {
  const o = c.x(0), f = c.x(1);
  const mark = Number(o) + 8;
  if (c.mem.r64(mark) !== 0x0d0en) {
    c.mem.w64(mark, 0x0d0en);
    c.vm.callGuest(f, []);
  }
  c.ret(0);
}
/** _os_once(pred*, ctxt, func) / dispatch_once_f style: *pred = ~0 when done */
function h_os_once(c) {
  const pred = c.x(0), ctx = c.x(1), f = c.x(2);
  if (c.mem.r64(pred) !== 0xffff_ffff_ffff_ffffn) {
    c.mem.w64(pred, 0xffff_ffff_ffff_ffffn);
    c.vm.callGuest(f, [ctx]);
  }
}
/** _os_alloc_once(struct { long once; void *ptr; } *slot, size, init): the slot's zeroed allocation */
function h_os_alloc_once(c) {
  const slot = c.x(0), size = c.xn(1), init = c.x(2);
  const mem = c.mem, s8 = Number(slot) + 8;
  if (mem.r64(slot) !== 0xffff_ffff_ffff_ffffn) {
    const a = c.arena.alloc(mem, size);
    mem.w64(s8, a);
    mem.w64(slot, 0xffff_ffff_ffff_ffffn);
    if (init !== 0n) c.vm.callGuest(init, [BigInt(a)]);
  }
  c.ret(mem.r64(s8));
}
const h_qos_default = (c) => c.ret(0x15); // QOS_CLASS_DEFAULT

// ---- libplatform: string and memory functions ---------------------------------------------------------------------

function h_memmove(c) {
  const d = c.xn(0), s = c.xn(1), n = c.xn(2);
  c.mem.ensure(s, n); c.mem.ensure(d, n);
  c.mem.u8.copyWithin(d, s, s + n);
  c.ret(c.x(0));
}
function h_memset(c) {
  const d = c.xn(0);
  c.mem.bytes(d, c.xn(2)).fill(c.xi(1) & 0xff);
  c.ret(c.x(0));
}
function h_bzero(c) {
  const d = c.xn(0);
  c.mem.bytes(d, c.xn(1)).fill(0);
}
/** memset_pattern{4,8,16}(dst, pattern, len) */
function h_memset_pattern(c, i) {
  const name = c.thunks[i].name;
  const w = name.endsWith('4') ? 4 : name.endsWith('8') ? 8 : 16;
  const d = c.xn(0), s = c.xn(1), n = c.xn(2);
  c.mem.ensure(s, w); c.mem.ensure(d, n);
  const u8 = c.mem.u8;
  const pat = u8.slice(s, s + w);
  for (let k = 0; k < n; k++) u8[d + k] = pat[k % w];
}
function h_memcmp(c) {
  const a = c.xn(0), b = c.xn(1), n = c.xn(2), u8 = c.mem.u8;
  c.mem.ensure(a, n); c.mem.ensure(b, n);
  for (let k = 0; k < n; k++) {
    const d = u8[a + k] - u8[b + k];
    if (d !== 0) { c.ret(d); return; }
  }
  c.ret(0);
}
function h_memchr(c) {
  const s = c.xn(0), ch = c.xi(1) & 0xff, n = c.xn(2);
  const k = c.mem.bytes(s, n).indexOf(ch);
  c.ret(k < 0 ? 0 : s + k);
}
const h_strlen = (c) => c.ret(c.mem.strlen(c.x(0)));
function h_strnlen(c) {
  const s = c.xn(0), n = c.xn(1), u8 = c.mem.u8;
  let k = 0;
  while (k < n) {
    const end = Math.min(n, k + PAGE - (s + k) % PAGE);
    c.mem.ensure(s + k, end - k);
    while (k < end && u8[s + k] !== 0) k++;
    if (k < end) break;
  }
  c.ret(k);
}
function cmpStr(c, a, b, n) {
  const u8 = c.mem.u8;
  let k = 0;
  while (k < n) {
    const end = Math.min(n, k + PAGE - (a + k) % PAGE, k + PAGE - (b + k) % PAGE);
    c.mem.ensure(a + k, end - k); c.mem.ensure(b + k, end - k);
    for (; k < end; k++) {
      const x = u8[a + k], y = u8[b + k];
      if (x !== y) return x - y;
      if (x === 0) return 0;
    }
  }
  return 0;
}
const h_strcmp = (c) => c.ret(cmpStr(c, c.xn(0), c.xn(1), Infinity));
const h_strncmp = (c) => c.ret(cmpStr(c, c.xn(0), c.xn(1), c.xn(2)));
function h_strchr(c) {
  const s = c.xn(0), ch = c.xi(1) & 0xff, u8 = c.mem.u8;
  for (let p = s; ;) {
    const end = p + PAGE - p % PAGE;
    c.mem.ensure(p, end - p);
    for (; p < end; p++) {
      if (u8[p] === ch) { c.ret(p); return; }
      if (u8[p] === 0) { c.ret(0); return; }
    }
  }
}
function h_strcpy(c) {
  const d = c.xn(0), s = c.xn(1), u8 = c.mem.u8;
  const n = c.mem.strlen(s) + 1;
  c.mem.ensure(d, n);
  u8.copyWithin(d, s, s + n);
  c.ret(c.x(0));
}
function h_strlcpy(c) {
  const d = c.xn(0), s = c.xn(1), n = c.xn(2), u8 = c.mem.u8;
  const len = c.mem.strlen(s);
  if (n > 0) {
    const k = Math.min(len, n - 1);
    c.mem.ensure(d, k + 1);
    u8.copyWithin(d, s, s + k);
    u8[d + k] = 0;
  }
  c.ret(len);
}
function h_strlcat(c) {
  const d = c.xn(0), s = c.xn(1), n = c.xn(2), u8 = c.mem.u8;
  const cur = c.mem.strlen(d), len = c.mem.strlen(s);
  if (cur < n) {
    const k = Math.min(len, n - cur - 1);
    c.mem.ensure(d + cur, k + 1);
    u8.copyWithin(d + cur, s, s + k);
    u8[d + cur + k] = 0;
  }
  c.ret(Math.min(cur, n) + len);
}
function h_strstr(c) {
  const s = c.xn(0), t = c.xn(1), u8 = c.mem.u8;
  const hl = c.mem.strlen(s), nl = c.mem.strlen(t);
  for (let k = 0; k + nl <= hl; k++) {
    let j = 0;
    while (j < nl && u8[s + k + j] === u8[t + j]) j++;
    if (j === nl) { c.ret(s + k); return; }
  }
  c.ret(0);
}

// ---- atomics and locks (one thread: plain memory operations) ------------------------------------------------------

/** OSAtomicCompareAndSwap{32,64,Ptr,Long,Int}[Barrier](old, new, ptr) */
function h_cas(c, i) {
  const name = c.thunks[i].name;
  const wide = !name.includes('32') && !name.includes('Int');
  const old = c.x(0), nw = c.x(1), a = c.x(2), mem = c.mem;
  let ok;
  if (wide) {
    const v = mem.r64(a);
    ok = v === old;
    if (ok) mem.w64(a, nw);
  } else {
    const v = mem.r32(a);
    ok = v === Number(old & 0xffff_ffffn);
    if (ok) mem.w32(a, Number(nw & 0xffff_ffffn));
  }
  c.ret(ok ? 1 : 0);
}
/** OSAtomicAdd{32,64}[Barrier](amount, ptr) -> new value */
function h_atomic_add(c, i) {
  const wide = c.thunks[i].name.includes('64');
  const amt = c.x(0), a = c.x(1), mem = c.mem;
  if (wide) {
    const v = BigInt.asUintN(64, mem.r64(a) + amt);
    mem.w64(a, v);
    c.ret(v);
  } else {
    const v = (mem.r32(a) + Number(amt & 0xffff_ffffn)) >>> 0;
    mem.w32(a, v);
    c.ret(v | 0); // as i32 as i64
  }
}
/** OSAtomic{Increment,Decrement}{32,64}[Barrier](ptr) */
function h_atomic_incdec(c, i) {
  const name = c.thunks[i].name;
  const wide = name.includes('64');
  const d = name.includes('Decrement') ? -1 : 1;
  const a = c.x(0), mem = c.mem;
  if (wide) {
    const v = BigInt.asUintN(64, mem.r64(a) + BigInt(d));
    mem.w64(a, v);
    c.ret(v);
  } else {
    const v = (mem.r32(a) + d) >>> 0;
    mem.w32(a, v);
    c.ret(v | 0);
  }
}

// ---- setjmp / longjmp ---------------------------------------------------------------------------------------------
// Our own jmp_buf layout (both sides are ours): x19-x30, sp, d8-d15.

function h_setjmp(c) {
  const vm = c.vm, b = c.xn(0);
  for (let r = 19, k = 0; r <= 30; r++, k++) vm.mem.w64(b + 8 * k, vm.x(r));
  vm.mem.w64(b + 8 * 12, vm.sp());
  for (let k = 0; k < 8; k++) vm.mem.w64(b + 8 * (13 + k), vm.d(8 + k));
  vm.setX(0, 0n);
}
function h_longjmp(c) {
  const vm = c.vm, b = c.xn(0), v = Number(vm.x(1) & 0xffff_ffffn);
  for (let r = 19, k = 0; r <= 30; r++, k++) vm.setX(r, vm.mem.r64(b + 8 * k));
  vm.setSp(vm.mem.r64(b + 8 * 12));
  for (let k = 0; k < 8; k++) vm.setD(8 + k, vm.mem.r64(b + 8 * (13 + k)));
  vm.setX(0, BigInt(v === 0 ? 1 : v));
  vm.setPc(vm.x(30)); // back to setjmp's caller (the svc block then dispatches on the pc)
}

// ---- dyld_sim helpers --------------------------------------------------------------------------------------------

/** vlog(fmt, va_list) / vwarn: a small printf over Apple's va_list (a pointer to 8-byte slots) */
export function guestFormat(mem, fmt, slot) {
  let out = '';
  const chars = [...fmt];
  for (let p = 0; p < chars.length;) {
    const ch = chars[p++];
    if (ch !== '%') { out += ch; continue; }
    let spec = '';
    while (p < chars.length) {
      const n = chars[p++];
      if ((/[A-Za-z]/.test(n) && !'lhqzjt'.includes(n)) || n === '%') { spec += n; break; }
      spec += n;
    }
    const conv = spec.length ? spec[spec.length - 1] : '%';
    if (conv === '%') { out += '%'; continue; }
    const v = mem.r64(slot);
    slot += 8;
    switch (conv) {
      case 's': out += mem.cstr(v); break;
      case 'd': case 'i': out += (spec.includes('l') ? BigInt.asIntN(64, v) : BigInt.asIntN(32, v)).toString(); break;
      case 'u': out += v.toString(); break;
      case 'x': case 'X': out += v.toString(16); break;
      case 'p': out += '0x' + v.toString(16); break;
      case 'c': out += String.fromCharCode(Number(v & 0xffn)); break;
      default: out += `<%${spec}>`;
    }
  }
  return out;
}
function h_vlog(c) {
  c.err(guestFormat(c.mem, c.mem.cstr(c.x(0)), c.xn(1)));
}
const h_process_info = (c) => c.ret(c.imageInfos);
function h_amfi(c) {
  if (c.x(1) !== 0n) c.mem.w64(c.x(1), 0x7fn); // allow everything
  c.ret(0);
}
function h_notify_get(c) {
  if (c.x(1) !== 0n) c.mem.w32(c.x(1), 0);
  c.ret(0);
}

/** dyld_sim's SyscallHelpers (version 18), in its order (x86Sim linux/arm64jit/host.cpp build_syscall_helpers) */
export const DYLD_HELPERS = [
  ['open', h_open], ['close', h_close], ['pread', h_pread], ['write', h_write], ['mmap', h_mmap],
  ['munmap', h_munmap], ['madvise', h_zero], ['stat', h_stat], ['fcntl', h_fcntl], ['ioctl', h_ioctl],
  ['issetugid', h_zero], ['getcwd', h_getcwd], ['realpath$DARWIN_EXTSN', h_realpath], ['vm_allocate', h_vm_allocate],
  ['vm_deallocate', h_vm_deallocate], ['vm_protect', h_zero], ['vlog', h_vlog], ['vwarn', h_vlog],
  ['pthread_mutex_lock', threadHandler('pthread_mutex_lock')], ['pthread_mutex_unlock', threadHandler('pthread_mutex_unlock')],
  ['mach_thread_self', threadHandler('mach_thread_self')], ['mach_port_deallocate', machHandler('mach_port_deallocate')],
  ['task_self_trap', h_task_self], ['mach_timebase_info', h_timebase_info],
  ['OSAtomicCompareAndSwapPtrBarrier', h_cas], ['OSMemoryBarrier', h_noop], ['getProcessInfo', h_process_info],
  ['__error', h_error], ['mach_absolute_time', h_mach_absolute_time], ['thread_switch', threadHandler('thread_switch')],
  ['opendir_fake', h_zero], ['readdir_r', h_zero], ['closedir', h_zero], ['cs_load_notifier', h_noop],
  ['cs_unload_notifier', h_noop], ['proc_regionfilename', h_zero], ['getpid', h_getpid],
  ['mach_port_insert_right', machHandler('mach_port_insert_right')], ['mach_port_allocate', machHandler('mach_port_allocate')],
  ['mach_msg', machHandler('mach_msg')],
  ['abort_with_payload', h_abort_with], ['task_register_dyld_image_infos', h_zero],
  ['task_unregister_dyld_image_infos', h_zero], ['task_get_dyld_image_infos', h_kern_failure],
  ['task_register_dyld_shared_cache_image_info', h_zero], ['task_register_dyld_set_dyld_state', h_zero],
  ['task_register_dyld_get_process_state', h_kern_failure], ['task_info', h_kern_failure], ['thread_info', h_kern_failure],
  ['kdebug_is_enabled', h_zero], ['kdebug_trace', h_zero], ['kdebug_trace_string', h_zero],
  ['amfi_check_dyld_policy_self', h_amfi], ['notifyMonitorOfMainCalled', h_noop],
  ['notifyMonitorOfImageListChanges', h_noop], ['mach_msg_destroy', machHandler('mach_msg_destroy')],
  ['mach_port_construct', machHandler('mach_port_construct')], ['mach_port_destruct', machHandler('mach_port_destruct')],
  ['fstat$INODE64', h_fstat], ['vm_copy', h_vm_copy],
  ['task_dyld_process_info_notify_get', h_notify_get], ['fsgetpath', h_enosys], ['getattrlistbulk', h_enosys],
  ['getattrlist', h_enosys], ['getfsstat$INODE64', h_zero], ['notifyMonitorOfDyldBeforeInitializers', h_noop],
  ['sysctlbyname', h_sysctlbyname],
];

const ZERO_NAMES = new Set([
  'issetugid', 'csops', 'csops_audittoken', 'madvise', 'mprotect', 'msync', 'sigaction', 'platform_sigaction',
  'sigprocmask', 'pthread_sigmask', 'sigaltstack', 'disable_threadsignal', 'setrlimit', 'kdebug_trace',
  'kdebug_trace64', 'kdebug_trace_string', 'kdebug_is_enabled', 'kdebug_typefilter', 'libkernel_init',
  'libkernel_platform_init', 'libkernel_init_late', 'libkernel_init_after_boot_tasks', 'libkernel_voucher_init',
  'bsdthread_register', 'proc_set_dirty', 'proc_track_dirty', 'memorystatus_control',
  'vm_protect', 'mach_vm_protect', 'task_set_special_port', 'host_set_special_port', 'workq_open', 'terminate_with_payload',
]);
const KERN_FAILURE_NAMES = new Set([
  'task_info', 'host_info', 'thread_info', 'host_statistics', 'host_statistics64',
  'host_get_special_port', 'mach_vm_region', 'mach_vm_region_recurse',
]);
const PTHREAD_ZERO_NAMES = new Set([
  'pthread_init', 'pthread_late_init', 'pthread_key_delete', 'pthread_key_init_np', 'pthread_atfork',
  'pthread_setname_np', 'pthread_set_qos_class_self_np', 'pthread_set_qos_class_np', 'pthread_jit_write_protect_np',
  'pthread_exit_if_canceled', 'pthread_testcancel', 'pthread_setcancelstate', 'pthread_setcanceltype',
  'pthread_install_workgroup_functions_np', 'pthread_workqueue_set_event_manager_priority',
  'pthread_workqueue_override_start_direct', 'pthread_workqueue_override_reset',
]);
const starts = (s, ...p) => p.some((x) => s.startsWith(x));

/** the handler of a libsystem_kernel/platform/pthread export (trie name, with its leading underscore) */
export function handler(exportName) {
  const n = exportName.startsWith('_') ? exportName.slice(1) : exportName;
  if (n === '__sysctlbyname') return h_sysctlbyname_raw;
  if (n === '__sysctl') return h_sysctl;
  let b = n;
  for (const sfx of ['$NOCANCEL', '$INODE64', '$DARWIN_EXTSN', '$UNIX2003', '_nocancel']) {
    if (b.endsWith(sfx)) b = b.slice(0, -sfx.length);
  }
  b = b.replace(/^_+/, '');
  const kernel = procHandler(b) ?? threadHandler(b) ?? machHandler(b) ?? kqueueHandler(b) ?? ioHandler(b);
  if (kernel) return kernel;
  if (b.startsWith('platform_')) return platform(b.slice('platform_'.length)) ?? h_missing;
  const pf = platform(b);
  if (pf) return pf;
  switch (b) {
    case 'write': case 'write_nocancel': return h_write;
    case 'writev': return h_writev;
    case 'read': return h_read;
    case 'pread': return h_pread;
    case 'pwrite': return h_pwrite;
    case 'close': return h_close;
    case 'open': case 'open_dprotected_np': return h_open;
    case 'openat': return h_openat;
    case 'stat': case 'stat64': return h_stat;
    case 'lstat': case 'lstat64': return h_lstat;
    case 'fstat': case 'fstat64': return h_fstat;
    case 'fstatat': case 'fstatat64': return h_fstatat;
    case 'lseek': return h_lseek;
    case 'fcntl': return h_fcntl;
    case 'ioctl': return h_ioctl;
    case 'access': return h_access;
    case 'getcwd': return h_getcwd;
    case 'getentropy': return h_getentropy;
    case 'sysctl': return h_sysctl;
    case 'sysctlbyname': return h_sysctlbyname;
    case 'getrlimit': return h_getrlimit;
    case 'gettimeofday': case 'commpage_gettimeofday': return h_gettimeofday;
    case 'mach_boottime_usec': return h_boottime_usec;
    case 'host_get_clock_service': return h_clock_service;
    case 'getpid': return h_getpid;
    case 'getuid': case 'geteuid': return h_getuid;
    case 'getgid': case 'getegid': return h_getgid;
    case 'error': return h_error;
    case 'exit': return h_exit;
    case 'abort_with_payload': case 'abort_with_reason': return h_abort_with;
    case 'pthread_kill': return h_abort;
    case 'mmap': return h_mmap;
    case 'munmap': return h_munmap;
    case 'vm_allocate': case 'mach_vm_allocate': return h_vm_allocate;
    case 'mach_vm_map': case 'vm_map': return h_vm_map;
    case 'vm_deallocate': case 'mach_vm_deallocate': return h_vm_deallocate;
    case 'vm_copy': case 'mach_vm_copy': return h_vm_copy;
    case 'mach_task_self': case 'task_self_trap': return h_task_self;
    case 'mach_host_self': case 'host_self_trap': return h_host_self;
    case 'mach_absolute_time': case 'mach_approximate_time': case 'mach_continuous_time':
    case 'mach_continuous_approximate_time': return h_mach_absolute_time;
    case 'mach_timebase_info': return h_timebase_info;
    case 'task_get_special_port': return h_task_special_port;
    case 'mach_get_times': return h_mach_get_times;
    case 'mach_task_is_self': return h_task_is_self;
    case 'getattrlist': case 'getattrlistbulk': case 'fsgetpath': case 'proc_info': case 'shared_region_check_np': return h_enosys;
    // libpthread
    case 'pthread_equal': return c => c.ret(c.x(0) === c.x(1) ? 1 : 0);
    case 'pthread_cpu_number_np': return h_cpu_number;
    case 'pthread_getugid_np': return c => c.ret(3);
    case 'pthread_current_stack_contains_np': return h_one;
    case 'pthread_get_stacksize_np': return h_stacksize;
    case 'pthread_get_stackaddr_np': return h_stackaddr;
    case 'pthread_once': return h_pthread_once;
    case 'pthread_key_create': return h_key_create;
    case 'pthread_getspecific': return h_getspecific;
    case 'pthread_setspecific': case 'pthread_setspecific_static': return h_setspecific;
    case 'qos_class_self': case 'qos_class_main': return h_qos_default;
    default:
  }
  if (ZERO_NAMES.has(b) || PTHREAD_ZERO_NAMES.has(b)) return h_zero;
  if (KERN_FAILURE_NAMES.has(b)) return h_kern_failure;
  if (starts(b, 'pthread_mutexattr_', 'pthread_mutex_destroy', 'pthread_cond_init', 'pthread_cond_destroy', 'pthread_attr')) return h_zero;
  if (starts(b, 'os_lock', 'OSSpinLock', 'spin_lock', 'os_log', 'os_signpost')) {
    return b.includes('trylock') || b.endsWith('Try') || b === 'spin_lock_try' ? h_one : h_zero;
  }
  return h_missing;
}

/** libplatform names, without the "_platform_" prefix */
function platform(b) {
  switch (b) {
    case 'memmove': case 'memcpy': return h_memmove;
    case 'memset': return h_memset;
    case 'bzero': return h_bzero;
    case 'memset_pattern4': case 'memset_pattern8': case 'memset_pattern16': return h_memset_pattern;
    case 'memcmp': case 'bcmp': return h_memcmp;
    case 'memchr': return h_memchr;
    case 'strlen': return h_strlen;
    case 'strnlen': return h_strnlen;
    case 'strcmp': return h_strcmp;
    case 'strncmp': return h_strncmp;
    case 'strchr': return h_strchr;
    case 'strcpy': return h_strcpy;
    case 'strlcpy': return h_strlcpy;
    case 'strlcat': return h_strlcat;
    case 'strstr': return h_strstr;
    case 'setjmp': case '_setjmp': case 'sigsetjmp': return h_setjmp;
    case 'longjmp': case '_longjmp': case 'siglongjmp': return h_longjmp;
    case 'os_once': return h_os_once;
    case 'os_alloc_once': return h_os_alloc_once;
    case 'libplatform_init': case 'sys_icache_invalidate': case 'sys_dcache_flush': case 'OSMemoryBarrier': return h_zero;
    default:
  }
  if (b.startsWith('OSAtomicCompareAndSwap')) return h_cas;
  if (b.startsWith('OSAtomicAdd')) return h_atomic_add;
  if (b.startsWith('OSAtomicIncrement') || b.startsWith('OSAtomicDecrement')) return h_atomic_incdec;
  return null;
}

/** data exports of the three libraries (from a Mac's /usr/lib/system copies: the exports in __DATA) and their
 *  initial values; everything else of their tries is a function. null: not a data export. */
export function dataExport(name, caps) {
  const f64 = (v) => { const b = new Uint8Array(8); new DataView(b.buffer).setFloat64(0, v, true); return b; };
  switch (name) {
    case '_vm_page_size': case '_vm_kernel_page_size': return u64b(0x4000);
    case '_vm_page_mask': case '_vm_kernel_page_mask': return u64b(0x3fff);
    case '_vm_page_shift': case '_vm_kernel_page_shift': return u32b(14);
    case '_mach_task_self_': return u32b(TASK_PORT);
    case '_bootstrap_port': return u32b(0x603);
    case '__cpu_capabilities': return u32b(caps);
    case '__current_pid': return u32b(0); // libsystem_kernel's getpid cache: 0 = not cached yet
    case '_NDR_record': return Uint8Array.of(0, 0, 0, 0, 1, 0, 0, 0);
    case '____kernelVersionNumber': return f64(12377);
    case '____kernelVersionString': return enc.encode('@(#)VERSION:Darwin Kernel Version 27.0.0: a64sim\0');
    case '__os_alloc_once_table': case '__mach_errors': case '_port_obj_table': return new Uint8Array(4096);
    case '___syscall_logger': case '__cpu_has_altivec': case '__os_xbs_chrooted': case '_denap_boost_assertion_token':
    case '_errno': case '_important_boost_assertion_token': case '_internal_catch_exc_subsystem':
    case '_mach_error_full_diag': case '_non_boost_assertion_token': case '_normal_boost_assertion_token':
    case '_port_obj_table_size': case '_system_version_compat_mode': case '_update_tpidr': case '_vprintf_stderr_func':
    case '___is_threaded': case '_os_script_config_storage': return new Uint8Array(64);
    default:
  }
  if (name.startsWith('__os_lock_type_')) return new Uint8Array(64);
  return null;
}
