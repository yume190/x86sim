// The guest's file system: no host passthrough. /Device and /tmp live only in memory. RuntimeRoot and guest
// executables are served read-only through synchronous XMLHttpRequest, which a Web Worker may use.
// The interface below is what Sys needs (an injected sync fs API; tests inject a Node one):
//   stat(path, follow) -> {dev, mode, nlink, ino, size, blocks, blksize, rdev, atime, mtime, ctime, birthtime, real, isdir}|null
//   size(path)         -> number|null
//   read(path, off, len, dst?) -> Uint8Array (dst undefined) | bytes copied into dst (a Uint8Array of >= len bytes)
//   realpath(path)     -> canonical virtual path|null
// Paths are canonical absolute virtual paths ('/a/b'); normalize() canonicalizes.

/** the virtual path of the RuntimeRoot (what DYLD_ROOT_PATH says) and of the executables */
export const VIRTUAL_ROOT = '/RuntimeRoot';
export const VIRTUAL_BIN = '/bin';
export const DEVICE_HOME = '/Device/data';
/** virtual prefix -> server prefix */
const MOUNTS = [[VIRTUAL_ROOT, '/root'], [VIRTUAL_BIN, '/bin'], ['/Frameworks', '/frameworks']];
/** file reads are split in requests of this size (the 3.7 GB dyld cache is copied through them) */
export const CHUNK = 64 << 20;

export function normalize(path, cwd = '/') {
  const parts = [];
  for (const p of (path.startsWith('/') ? path : `${cwd}/${path}`).split('/')) {
    if (p === '' || p === '.') continue;
    if (p === '..') parts.pop();
    else parts.push(p);
  }
  return '/' + parts.join('/');
}

function toServer(vpath) {
  for (const [v, s] of MOUNTS) {
    if (vpath === v || vpath.startsWith(v + '/')) return s + vpath.slice(v.length);
  }
  return null;
}
function toVirtual(serverMount, real) {
  for (const [v, s] of MOUNTS) if (s === serverMount) return v + (real === '/' ? '' : real);
  return real;
}

export class ServerFs {
  constructor(base = '') {
    this.base = base;
    this.statCache = new Map();
    this.files = new Map();
    this.nextIno = 1;
    for (const path of ['/', '/Device', DEVICE_HOME, '/tmp', `${DEVICE_HOME}/tmp`, `${DEVICE_HOME}/Library`,
      `${DEVICE_HOME}/Library/Preferences`, `${DEVICE_HOME}/Library/Logs`, `${DEVICE_HOME}/var`,
      `${DEVICE_HOME}/var/run`, `${DEVICE_HOME}/var/mobile`]) this.createNode(path, 0o40755);
    this.createNode(`${DEVICE_HOME}/var/run/memory_warning_simulation`, 0o100644);
    this.requests = 0;
    this.readMs = 0; // file contents fetched (the dyld cache mapped into guest memory is most of it)
    this.readBytes = 0;
    this.dyldCacheReadMs = 0;
    this.dyldCacheReadBytes = 0;
  }

  xhr(method, url, range, binary) {
    const x = new XMLHttpRequest();
    x.open(method, this.base + url, false);
    if (binary) x.responseType = 'arraybuffer';
    if (range) x.setRequestHeader('Range', `bytes=${range[0]}-${range[1]}`);
    x.send();
    this.requests++;
    return x;
  }

  stat(path, follow = true) {
    path = normalize(path);
    const node = this.files.get(path);
    if (node) return node.stat;
    if (this.isWritable(path)) return null;
    const key = (follow ? 'f' : 'l') + path;
    if (this.statCache.has(key)) return this.statCache.get(key);
    const sp = toServer(path);
    let st = null;
    if (sp !== null) {
      const x = this.xhr('GET', `/stat?path=${encodeURIComponent(sp)}&follow=${follow ? 1 : 0}`, null, false);
      if (x.status === 200) {
        st = JSON.parse(x.responseText);
        st.real = toVirtual(MOUNTS.find(([v]) => path === v || path.startsWith(v + '/'))[1], st.real);
      } else if (x.status !== 404) {
        throw new Error(`${path}: stat: HTTP ${x.status}`);
      }
    }
    this.statCache.set(key, st);
    return st;
  }

  size(path) {
    const st = this.stat(path, true);
    return st && !st.isdir ? st.size : null;
  }

  realpath(path) {
    const st = this.stat(path, true);
    return st ? st.real : null;
  }

  read(path, off, len, dst) {
    const t0 = performance.now();
    path = normalize(path);
    const node = this.files.get(path);
    if (node) {
      if (node.stat.isdir) throw new Error(`${path}: read: EISDIR`);
      const bytes = node.bytes.subarray(off, off + len);
      node.stat.atime = this.now();
      this.readMs += performance.now() - t0;
      this.readBytes += bytes.length;
      if (dst) dst.set(bytes);
      return dst ? bytes.length : bytes;
    }
    const sp = toServer(path);
    if (sp === null) throw new Error(`${path}: not a served path`);
    const out = dst || new Uint8Array(len);
    let done = 0;
    while (done < len) {
      const n = Math.min(CHUNK, len - done);
      const x = this.xhr('GET', sp, [off + done, off + done + n - 1], true);
      if (x.status === 416) break; // past the end
      if (x.status !== 206) throw new Error(`${path}: read ${off + done}+${n}: HTTP ${x.status}`);
      const got = new Uint8Array(x.response);
      out.set(got, done);
      done += got.length;
      if (got.length < n) break; // end of file
    }
    const elapsed = performance.now() - t0;
    this.readMs += elapsed;
    if (path.includes('/com.apple.dyld/dyld_sim_shared_cache_')) {
      this.dyldCacheReadMs += elapsed;
      this.dyldCacheReadBytes += done;
    }
    this.readBytes += done;
    return dst ? done : out.subarray(0, done);
  }

  now() {
    const ms = Date.now();
    return [Math.floor(ms / 1000), (ms % 1000) * 1000000];
  }

  createNode(path, mode) {
    const time = this.now();
    const isdir = (mode & 0o170000) === 0o40000;
    const node = { bytes: new Uint8Array(0), stat: {
      dev: 1, mode, nlink: isdir ? 2 : 1, ino: this.nextIno++, size: 0, blocks: 0, blksize: 4096, rdev: 0,
      atime: time, mtime: time, ctime: time, birthtime: time, real: path, isdir,
    } };
    this.files.set(path, node);
    this.touchParent(path, isdir ? 1 : 0);
    return node;
  }

  touchParent(path, links = 0) {
    if (path === '/') return;
    const parent = this.files.get(path.slice(0, path.lastIndexOf('/')) || '/');
    if (parent) {
      parent.stat.mtime = parent.stat.ctime = this.now();
      parent.stat.nlink += links;
    }
  }

  parentError(path) {
    const parts = path.split('/').slice(1, -1);
    let parent = '';
    for (const part of parts) {
      parent += '/' + part;
      const st = this.stat(parent);
      if (!st) return 2;
      if (!st.isdir) return 20;
    }
    return 0;
  }

  isWritable(path) {
    path = normalize(path);
    return path === '/Device' || path.startsWith('/Device/') || path === '/tmp' || path.startsWith('/tmp/');
  }

  openWritable(path, flags, mode = 0o666) {
    path = normalize(path);
    const fail = error => ({ node: null, error });
    if (!this.isWritable(path)) return fail(30);
    const error = this.parentError(path);
    if (error) return fail(error);
    let node = this.files.get(path);
    if (node) {
      if ((flags & 0x200) && (flags & 0x800)) return fail(17);
      if (node.stat.isdir && ((flags & 3) || (flags & 0x400))) return fail(21);
      if (flags & 0x400) this.truncateNode(node, 0);
    } else {
      if (!(flags & 0x200)) return fail(2);
      node = this.createNode(path, 0o100000 | (mode & 0o7777));
    }
    return { node, error: 0 };
  }

  writeNode(node, offset, bytes) {
    const end = offset + bytes.length;
    if (end > node.bytes.length) this.truncateNode(node, end);
    node.bytes.set(bytes, offset);
    node.stat.mtime = node.stat.ctime = this.now();
    return bytes.length;
  }

  truncateNode(node, size) {
    if (node.stat.isdir) return 21;
    if (!Number.isSafeInteger(size) || size < 0) return 22;
    const old = node.bytes;
    if (size !== old.length) {
      if (size <= old.buffer.byteLength) {
        node.bytes = new Uint8Array(old.buffer, 0, size);
        if (size > old.length) node.bytes.fill(0, old.length);
      } else {
        const capacity = Math.max(size, Math.min(old.buffer.byteLength * 2, 0x7fffffff));
        node.bytes = new Uint8Array(new ArrayBuffer(capacity), 0, size);
        node.bytes.set(old);
      }
    }
    node.stat.size = size;
    node.stat.blocks = Math.ceil(size / 512);
    node.stat.mtime = node.stat.ctime = this.now();
    return 0;
  }

  mkdir(path, mode = 0o777) {
    path = normalize(path);
    if (!this.isWritable(path)) return 30;
    const error = this.parentError(path);
    if (error) return error;
    if (this.files.has(path)) return 17;
    this.createNode(path, 0o40000 | (mode & 0o7777));
    return 0;
  }

  unlink(path) {
    path = normalize(path);
    if (!this.isWritable(path)) return 30;
    const error = this.parentError(path);
    if (error) return error;
    const node = this.files.get(path);
    if (!node) return 2;
    if (node.stat.isdir) return 1;
    this.files.delete(path);
    node.stat.nlink = 0;
    node.stat.ctime = this.now();
    this.touchParent(path);
    return 0;
  }

  rename(oldPath, newPath) {
    oldPath = normalize(oldPath);
    newPath = normalize(newPath);
    if (!this.isWritable(oldPath) || !this.isWritable(newPath)) return 30;
    const error = this.parentError(oldPath) || this.parentError(newPath);
    if (error) return error;
    const node = this.files.get(oldPath);
    if (!node) return 2;
    if (oldPath === newPath) return 0;
    if (newPath.startsWith(oldPath + '/')) return 22;
    const dest = this.files.get(newPath);
    if (dest) {
      if (node.stat.isdir && !dest.stat.isdir) return 20;
      if (!node.stat.isdir && dest.stat.isdir) return 21;
      if (dest.stat.isdir && [...this.files.keys()].some(p => p.startsWith(newPath + '/'))) return 66;
      this.files.delete(newPath);
      dest.stat.nlink = 0;
      dest.stat.ctime = this.now();
      this.touchParent(newPath, dest.stat.isdir ? -1 : 0);
    }
    const moved = [...this.files].filter(([p]) => p === oldPath || p.startsWith(oldPath + '/'));
    for (const [path] of moved) this.files.delete(path);
    for (const [path, entry] of moved) {
      const target = newPath + path.slice(oldPath.length);
      entry.stat.real = target;
      entry.stat.ctime = this.now();
      this.files.set(target, entry);
    }
    this.touchParent(oldPath, node.stat.isdir ? -1 : 0);
    this.touchParent(newPath, node.stat.isdir ? 1 : 0);
    return 0;
  }

  list(path) {
    path = normalize(path);
    const node = this.files.get(path);
    if (node) {
      if (!node.stat.isdir) return null;
      const parent = this.files.get(path.slice(0, path.lastIndexOf('/')) || '/');
      const entries = [{ name: '.', ino: node.stat.ino, type: 4 }, { name: '..', ino: parent.stat.ino, type: 4 }];
      const prefix = path === '/' ? '/' : path + '/';
      for (const [p, entry] of this.files) {
        if (p === path || !p.startsWith(prefix)) continue;
        const name = p.slice(prefix.length);
        if (!name.includes('/')) entries.push({ name, ino: entry.stat.ino, type: entry.stat.isdir ? 4 : 8 });
      }
      if (path === '/') {
        for (const [mount] of MOUNTS) {
          const st = this.stat(mount);
          if (st) entries.push({ name: mount.slice(1), ino: st.ino, type: 4 });
        }
      }
      return entries;
    }
    const sp = toServer(path);
    if (sp === null) return null;
    const x = this.xhr('GET', `/list?path=${encodeURIComponent(sp)}`, null, false);
    if (x.status === 200) return JSON.parse(x.responseText);
    if (x.status === 404) return null;
    throw new Error(`${path}: list: HTTP ${x.status}`);
  }

  readlink(path) {
    path = normalize(path);
    const sp = toServer(path);
    if (sp === null) return null;
    const x = this.xhr('GET', `/readlink?path=${encodeURIComponent(sp)}`, null, false);
    if (x.status === 404) return null;
    if (x.status !== 200) throw new Error(`${path}: readlink: HTTP ${x.status}`);
    const target = JSON.parse(x.responseText);
    if (!target.startsWith('/')) return target;
    const mount = MOUNTS.find(([v]) => path === v || path.startsWith(v + '/'));
    return toVirtual(mount[1], target);
  }
}
