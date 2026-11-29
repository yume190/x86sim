// Guest process calls, ported from tools/a64sim/src/proc.rs. The supervisor owns lifecycle and IPC;
// this Worker owns opaque spawn attributes/actions, guest pointers, and its descriptor snapshot.
const ENOENT = 2, ESRCH = 3, EBADF = 9, ENOMEM = 12, EINVAL = 22;
const SETEXEC = 0x40, CLOEXEC_DEFAULT = 0x4000, O_CLOEXEC = 0x1000000;
const enc = new TextEncoder();
const STDIO_STAT = { dev: 0, mode: 0o010600, nlink: 1, ino: 0, size: 0, blocks: 0, blksize: 4096, rdev: 0,
  atime: [0, 0], mtime: [0, 0], ctime: [0, 0], birthtime: [0, 0], isdir: false };

/** SETEXEC unwinds the old image; main restarts path with these full argv/env vectors and file snapshot. */
export class ExecSignal extends Error {
  constructor(path, argv, env, files) {
    super(`exec ${path}`);
    this.path = path;
    this.argv = argv;
    this.env = env;
    this.files = files;
  }
}

/** Structured-cloneable fd entries. Clone the graph once so duplicate descriptors retain shared node data. */
export function exportFiles(c, table = c.fds) {
  if (table === c.fds) c.syncSharedFiles();
  return structuredClone(Array.from(table));
}

/** Restore before running the new image, registering inherited writable nodes in its private filesystem. */
export function importFiles(c, files) {
  c.fds = new Map(structuredClone(files ?? []));
  for (const ent of c.fds.values()) {
    if (ent.node) {
      ent.st = ent.node.stat;
      if (ent.node.stat.nlink > 0) c.fs.files.set(ent.path, ent.node);
      c.fs.nextIno = Math.max(c.fs.nextIno, Number(ent.st.ino) + 1);
    }
  }
  return c.fds;
}

function strings(c, at) {
  const result = [];
  if (!at) return result;
  for (let p = Number(at); ; p += 8) {
    const str = c.mem.r64(p);
    if (!str) return result;
    result.push(c.mem.cstr(str));
  }
}

export class ProcessState {
  constructor(c) {
    this.c = c;
    this.next = 0n;
    this.attrs = new Map();
    this.actions = new Map();
    c.proc = this;
  }

  attr(at) { return at ? this.attrs.get(this.c.mem.r64(at)) : undefined; }

  init(fileActions) {
    const id = ++this.next;
    (fileActions ? this.actions : this.attrs).set(id, fileActions ? [] : { flags: 0, special: [] });
    this.c.mem.w64(this.c.x(0), id);
    this.c.ret(0);
  }

  destroy(fileActions) {
    const c = this.c;
    (fileActions ? this.actions : this.attrs).delete(c.mem.r64(c.x(0)));
    c.ret(0);
  }

  flags(get) {
    const c = this.c, attr = this.attr(c.x(0));
    if (!attr) { c.ret(EINVAL); return; }
    if (get) c.mem.w16(c.x(1), attr.flags);
    else attr.flags = c.xn(1) & 0xffff;
    c.ret(0);
  }

  specialPort() {
    const c = this.c, attr = this.attr(c.x(0));
    if (!attr) { c.ret(EINVAL); return; }
    const which = c.xn(2) >>> 0, port = c.xn(1) >>> 0;
    attr.special = attr.special.filter(([w]) => w !== which);
    attr.special.push([which, port]);
    c.ret(0);
  }

  action(op) {
    const c = this.c, actions = this.actions.get(c.mem.r64(c.x(0)));
    if (!actions) { c.ret(EINVAL); return; }
    const action = { op, fd: c.xi(1) };
    if (op === 'open') Object.assign(action, { path: c.mem.cstr(c.x(2)), flags: c.xi(3), mode: c.xn(4) >>> 0 });
    else if (op === 'dup2') action.to = c.xi(2);
    actions.push(action);
    c.ret(0);
  }

  /** Apply actions to a separate fd table. openPath uses the existing filesystem and errno rules, but its
   *  return value/errno and temporary descriptor never touch the parent's registers or descriptor table. */
  files(flags, actions) {
    const c = this.c;
    const table = new Map(Array.from(c.fds, ([fd, ent]) => [fd, { ...ent }]));
    const keep = new Set([0, 1, 2]);
    for (const action of actions) {
      const { op, fd } = action;
      if (fd < 0 || (op === 'dup2' && action.to < 0)) return { errno: EBADF };
      if (op === 'open') {
        // Like the native runner, stdio stays connected to the page even if a job redirects or closes it.
        if (fd <= 2) continue;
        let opened = -1, errno = 0;
        const child = Object.create(c);
        child.fds = table;
        child.ret = value => { opened = Number(value); };
        child.fail = error => { errno = error; };
        child.openPath(action.path, action.flags, action.mode, -2);
        if (errno) return { errno };
        const ent = table.get(opened);
        table.delete(opened);
        table.set(fd, ent);
        keep.add(fd);
      } else if (op === 'dup2') {
        if (action.to <= 2) continue;
        const source = table.get(fd) ?? (fd <= 2 ? {
          path: ['/dev/stdin', '/dev/stdout', '/dev/stderr'][fd], stdio: fd,
          bytes: null, node: null, st: STDIO_STAT, pos: 0, flags: fd === 0 ? 0 : 1,
        } : null);
        if (!source) return { errno: EBADF };
        table.set(action.to, { ...source, flags: source.flags & ~O_CLOEXEC, cloexec: false });
        keep.add(action.to);
      } else if (op === 'close') {
        if (fd > 2) table.delete(fd);
        keep.delete(fd);
      } else if (op === 'inherit') {
        const ent = table.get(fd);
        if (!ent && fd > 2) return { errno: EBADF };
        if (ent) table.set(fd, { ...ent, flags: ent.flags & ~O_CLOEXEC, cloexec: false });
        keep.add(fd);
      }
    }
    // A dup2/inherit action can explicitly save a CLOEXEC source. Filtering after actions also lets
    // CLOEXEC_DEFAULT jobs use an otherwise unlisted fd as a dup2 source, as Darwin does.
    for (const [fd, ent] of table) {
      if (fd > 2 && ((ent.cloexec ?? !!(ent.flags & O_CLOEXEC)) || ((flags & CLOEXEC_DEFAULT) && !keep.has(fd))))
        table.delete(fd);
    }
    return { errno: 0, files: exportFiles(c, table) };
  }

  spawn(search) {
    const c = this.c, pidp = c.x(0), name = c.mem.cstr(c.x(1));
    const argv = strings(c, c.x(4)), env = strings(c, c.x(5));
    let path = c.absPath(name);
    if (search && !name.includes('/')) {
      const searchPath = env.find(value => value.startsWith('PATH='))?.slice(5) ?? '/usr/bin:/bin';
      for (const dir of searchPath.split(':')) {
        const candidate = c.absPath(dir ? `${dir}/${name}` : name);
        const st = c.statOf(candidate);
        if (st && !st.isdir) { path = candidate; break; }
      }
    }
    const st = c.statOf(path);
    if (!st || st.isdir) { c.ret(ENOENT); return; }
    const attr = this.attr(c.x(3)) ?? { flags: 0, special: [] };
    const actions = c.x(2) ? this.actions.get(c.mem.r64(c.x(2))) ?? [] : [];
    c.syncSharedFiles();
    const inherited = this.files(attr.flags, actions);
    if (inherited.errno) { c.ret(inherited.errno); return; }
    const args = { path, argv, env, flags: attr.flags, special: attr.special, files: inherited.files };
    if (c.trace) c.io.trace(`a64sim: pid ${c.pid}: posix_spawn ${path} ${JSON.stringify(argv)} flags 0x${attr.flags.toString(16)}`);
    if (attr.flags & SETEXEC) {
      const result = c.kernel.rpc('proc.exec', args);
      const errno = typeof result === 'number' ? result : result?.errno ?? 0;
      if (errno) { c.ret(errno); return; }
      throw new ExecSignal(path, argv, env, inherited.files);
    }
    const result = c.kernel.rpc('proc.spawn', args);
    if (result.errno) { c.ret(result.errno); return; }
    if (pidp) c.mem.w32(pidp, result.pid);
    c.ret(0);
  }
}

const state = c => c.proc ?? new ProcessState(c);
const zero = c => c.ret(0);

function wait(c, usage) {
  c.th.takeWake();
  const result = c.kernel.rpc('proc.wait', { pid: c.xi(0), options: c.xi(2) });
  if (result.errno) { c.fail(result.errno); return; }
  if (result.waiting) { c.th.block('Mach', 0, null); return; }
  if (result.pid > 0) {
    if (c.x(1)) c.mem.w32(c.x(1), result.status);
    if (usage && c.x(3)) c.mem.bytes(c.x(3), 144).fill(0); // Darwin arm64 struct rusage
  }
  c.ret(result.pid);
}

function kill(c) {
  const pid = c.xi(0), signal = c.xi(1);
  const errno = c.kernel.rpc('proc.kill', { pid, signal });
  if (errno) { c.fail(errno); return; }
  if ((pid === 0 || pid === c.pid) && signal !== 0 && ![19, 20, 16, 28, 29].includes(signal))
    c.exitProcess(-signal);
  c.ret(0);
}

function resume(c) {
  const errno = c.kernel.rpc('proc.resume', { pid: c.xn(0) >>> 0 });
  if (errno) c.fail(errno); else c.ret(0);
}

function pidpath(c) {
  const process = c.kernel.rpc('proc.info', { pid: c.xn(0) >>> 0 });
  if (!process) { c.fail(ESRCH); return; }
  const bytes = enc.encode(process.path);
  if (bytes.length >= c.xn(2)) { c.fail(ENOMEM); return; }
  c.mem.write(c.x(1), bytes);
  c.mem.w8(Number(c.x(1)) + bytes.length, 0);
  c.ret(bytes.length);
}

/** b is the export name after sys.js removes leading underscores and Darwin's syscall suffixes. */
export function handler(b) {
  switch (b) {
    case 'posix_spawn': return c => state(c).spawn(false);
    case 'posix_spawnp': return c => state(c).spawn(true);
    case 'posix_spawnattr_init': return c => state(c).init(false);
    case 'posix_spawn_file_actions_init': return c => state(c).init(true);
    case 'posix_spawnattr_destroy': return c => state(c).destroy(false);
    case 'posix_spawn_file_actions_destroy': return c => state(c).destroy(true);
    case 'posix_spawnattr_setflags': return c => state(c).flags(false);
    case 'posix_spawnattr_getflags': return c => state(c).flags(true);
    case 'posix_spawnattr_setspecialport_np': return c => state(c).specialPort();
    case 'posix_spawn_file_actions_addopen': return c => state(c).action('open');
    case 'posix_spawn_file_actions_adddup2': return c => state(c).action('dup2');
    case 'posix_spawn_file_actions_addclose': return c => state(c).action('close');
    case 'posix_spawn_file_actions_addinherit_np': return c => state(c).action('inherit');
    case 'wait4': return c => wait(c, true);
    case 'waitpid': return c => wait(c, false);
    case 'kill': return kill;
    case 'pid_resume': case 'task_resume': return resume;
    case 'getppid': return c => c.ret(c.ppid ?? 1);
    case 'proc_pidpath': return pidpath;
    default: return b.startsWith('posix_spawnattr_') || b.startsWith('posix_spawn_file_actions_') ? zero : null;
  }
}
