#!/usr/bin/env python3
"""Localhost-only static server for a64web (python3 standard library only).

  serve.py --root <iOS simulator RuntimeRoot> [--bin DIR] [--expected DIR] [--dist DIR] [--port N]

  /                      tools/a64web/web/*, then the translator build dir (/a64translate.wasm, /a64helpers.wasm)
  /root/<path>           files of the RuntimeRoot given on the command line (GET with Range, HEAD)
  /bin/<name>            guest executables (default tools/a64sim/target/tests)
  /expected/<name>       expected outputs (default tools/a64sim/tests/expected)
  /stat?path=/root/...   JSON metadata for any file or directory below those mounts (follow=0: lstat)
  /list?path=/root/...   JSON directory entries, including . and ..
  /readlink?path=/root/... JSON symlink target without following the final component

Binds 127.0.0.1 only and answers only requests whose Host header is a loopback name (no DNS rebinding). The
RuntimeRoot is the user's own installed Apple runtime, read in place; it is never copied or redistributed.
"""
import argparse
import json
import os
import posixpath
import socket
import stat as st
import sys
from http import HTTPStatus
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import parse_qs, unquote, urlsplit

HERE = os.path.dirname(os.path.abspath(__file__))
TYPES = {
    '.html': 'text/html; charset=utf-8', '.js': 'text/javascript; charset=utf-8', '.mjs': 'text/javascript; charset=utf-8',
    '.css': 'text/css; charset=utf-8', '.wasm': 'application/wasm', '.json': 'application/json',
    '.out': 'text/plain; charset=utf-8', '.rc': 'text/plain; charset=utf-8', '.txt': 'text/plain; charset=utf-8',
}


class Gone(Exception):
    def __init__(self, errno):
        self.errno = errno


def resolve(base, rel, follow=True):
    """Resolves rel below base like a chroot: symlinks (absolute ones too) are followed inside base, ".." never leaves
    it. Returns (path on disk, canonical path below base starting with '/'). Raises Gone(errno)."""
    pending = [p for p in rel.split('/') if p and p != '.']
    stack = []
    hops = 0
    while pending:
        p = pending.pop(0)
        if p == '..':
            if stack:
                stack.pop()
            continue
        cur = os.path.join(base, *stack, p)
        try:
            is_link = os.path.islink(cur)
        except OSError:
            is_link = False
        if is_link and (follow or pending):
            hops += 1
            if hops > 40:
                raise Gone(62)  # ELOOP
            target = os.readlink(cur)
            if target.startswith('/'):
                stack = []
            pending = [q for q in target.split('/') if q and q != '.'] + pending
            continue
        if pending and not os.path.isdir(cur):
            raise Gone(20 if os.path.exists(cur) else 2)  # ENOTDIR / ENOENT
        stack.append(p)
    return os.path.join(base, *stack), '/' + '/'.join(stack)


class Handler(BaseHTTPRequestHandler):
    protocol_version = 'HTTP/1.1'
    server_version = 'a64web'
    mounts = {}  # '/root' -> directory
    web_dirs = []

    def end_headers(self):
        # The guest scheduler parks the worker with Atomics.wait on a shared doorbell.
        self.send_header('Cross-Origin-Opener-Policy', 'same-origin')
        self.send_header('Cross-Origin-Embedder-Policy', 'require-corp')
        super().end_headers()

    def log_message(self, fmt, *args):
        if self.server.verbose:
            sys.stderr.write('%s - %s\n' % (self.address_string(), fmt % args))

    # ---- plumbing
    def host_ok(self):
        h = (self.headers.get('Host') or '').rsplit(':', 1)[0].strip('[]').lower()
        return h in ('127.0.0.1', 'localhost', '::1')

    def send_bytes(self, code, body, ctype='text/plain; charset=utf-8', cache='no-store', head=False, extra=None):
        self.send_response(code)
        self.send_header('Content-Type', ctype)
        self.send_header('Content-Length', str(len(body)))
        self.send_header('Cache-Control', cache)
        for k, v in (extra or {}).items():
            self.send_header(k, v)
        self.end_headers()
        if not head:
            self.wfile.write(body)

    def send_error_json(self, code, errno, head=False):
        self.send_bytes(code, json.dumps({'errno': errno}).encode(), 'application/json', head=head)

    def do_HEAD(self):
        self.route(True)

    def do_GET(self):
        self.route(False)

    def route(self, head):
        try:
            if not self.host_ok():
                return self.send_bytes(HTTPStatus.FORBIDDEN, b'forbidden host\n', head=head)
            u = urlsplit(self.path)
            path = posixpath.normpath(unquote(u.path))
            if u.path.endswith('/') and path != '/':
                path += '/'
            if path == '/stat':
                return self.do_stat(parse_qs(u.query), head)
            if path == '/list':
                return self.do_list(parse_qs(u.query), head)
            if path == '/readlink':
                return self.do_readlink(parse_qs(u.query), head)
            for prefix, base in self.mounts.items():
                if path.startswith(prefix + '/'):
                    return self.do_file(base, path[len(prefix):], head, cache='no-store')
            if path in ('/', '/index.html'):
                path = '/index.html'
            for d in self.web_dirs:
                real = os.path.realpath(os.path.join(d, path.lstrip('/')))
                if real.startswith(os.path.realpath(d) + os.sep) and os.path.isfile(real):
                    return self.send_file(real, head, cache='no-cache')
            self.send_bytes(HTTPStatus.NOT_FOUND, b'not found\n', head=head)
        except (BrokenPipeError, ConnectionResetError):
            self.close_connection = True

    def mount_of(self, p):
        for prefix, base in self.mounts.items():
            if p.startswith(prefix + '/') or p == prefix:
                return base, p[len(prefix):]
        return None, None

    # ---- /stat
    def do_stat(self, q, head):
        p = (q.get('path') or [''])[0]
        follow = (q.get('follow') or ['1'])[0] != '0'
        base, rel = self.mount_of(p)
        if base is None:
            return self.send_error_json(404, 2, head)
        try:
            disk, real = resolve(base, rel, follow)
            s = os.stat(disk) if follow else os.lstat(disk)
        except Gone as e:
            return self.send_error_json(404, e.errno, head)
        except OSError as e:
            return self.send_error_json(404, e.errno or 2, head)
        def ts(t_ns):
            return [t_ns // 1_000_000_000, t_ns % 1_000_000_000]
        body = {
            'dev': s.st_dev & 0xffffffff, 'mode': s.st_mode, 'nlink': s.st_nlink, 'ino': s.st_ino, 'size': s.st_size,
            'blocks': s.st_blocks, 'blksize': s.st_blksize, 'rdev': s.st_rdev & 0xffffffff,
            'atime': ts(s.st_atime_ns), 'mtime': ts(s.st_mtime_ns), 'ctime': ts(s.st_ctime_ns),
            'birthtime': ts(int(getattr(s, 'st_birthtime', s.st_ctime) * 1e9)),
            'real': real, 'isdir': st.S_ISDIR(s.st_mode),
        }
        self.send_bytes(200, json.dumps(body).encode(), 'application/json', head=head)

    def do_list(self, q, head):
        p = (q.get('path') or [''])[0]
        base, rel = self.mount_of(p)
        if base is None:
            return self.send_error_json(404, 2, head)
        try:
            disk, real = resolve(base, rel)
            parent, _ = resolve(base, real + '/..')
            entries = [{'name': '.', 'ino': os.stat(disk).st_ino, 'type': 4},
                       {'name': '..', 'ino': os.stat(parent).st_ino, 'type': 4}]
            types = {st.S_IFDIR: 4, st.S_IFREG: 8, st.S_IFLNK: 10}
            with os.scandir(disk) as children:
                for child in sorted(children, key=lambda entry: entry.name):
                    s = child.stat(follow_symlinks=False)
                    entries.append({'name': child.name, 'ino': s.st_ino, 'type': types.get(st.S_IFMT(s.st_mode), 0)})
        except Gone as e:
            return self.send_error_json(404, e.errno, head)
        except OSError as e:
            return self.send_error_json(404, e.errno or 2, head)
        self.send_bytes(200, json.dumps(entries).encode(), 'application/json', head=head)

    def do_readlink(self, q, head):
        p = (q.get('path') or [''])[0]
        base, rel = self.mount_of(p)
        if base is None:
            return self.send_error_json(404, 2, head)
        try:
            disk, _ = resolve(base, rel, follow=False)
            target = os.readlink(disk)
        except Gone as e:
            return self.send_error_json(404, e.errno, head)
        except OSError as e:
            return self.send_error_json(404, e.errno or 2, head)
        self.send_bytes(200, json.dumps(target).encode(), 'application/json', head=head)

    # ---- files with Range
    def do_file(self, base, rel, head, cache):
        try:
            disk, _ = resolve(base, rel, True)
        except Gone:
            return self.send_bytes(HTTPStatus.NOT_FOUND, b'not found\n', head=head)
        if not os.path.isfile(disk):
            return self.send_bytes(HTTPStatus.NOT_FOUND, b'not found\n', head=head)
        self.send_file(disk, head, cache)

    def send_file(self, disk, head, cache):
        size = os.path.getsize(disk)
        ctype = TYPES.get(os.path.splitext(disk)[1], 'application/octet-stream')
        start, end, code = 0, size - 1, 200
        rng = self.headers.get('Range')
        if rng and rng.startswith('bytes=') and ',' not in rng:
            a, _, b = rng[6:].partition('-')
            try:
                if a == '':
                    start = max(0, size - int(b))
                else:
                    start = int(a)
                    end = min(int(b), size - 1) if b else size - 1
            except ValueError:
                return self.send_bytes(HTTPStatus.BAD_REQUEST, b'bad range\n', head=head)
            if start >= size or start > end:
                return self.send_bytes(416, b'', extra={'Content-Range': f'bytes */{size}'}, head=head)
            code = 206
        n = end - start + 1
        self.send_response(code)
        self.send_header('Content-Type', ctype)
        self.send_header('Content-Length', str(n))
        self.send_header('Accept-Ranges', 'bytes')
        self.send_header('Cache-Control', cache)
        if code == 206:
            self.send_header('Content-Range', f'bytes {start}-{end}/{size}')
        self.end_headers()
        if head:
            return
        with open(disk, 'rb') as f:
            # plain writes: socket.sendfile here put the body before the headers already written to wfile
            f.seek(start)
            while n > 0:
                b = f.read(min(n, 1 << 20))
                if not b:
                    break
                self.wfile.write(b)
                n -= len(b)


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument('--root', required=True, help='iOS simulator RuntimeRoot (…/iOS NN.simruntime/Contents/Resources/RuntimeRoot)')
    ap.add_argument('--bin', default=os.path.join(HERE, '..', 'a64sim', 'target', 'tests'), help='directory of guest executables')
    ap.add_argument('--frameworks', default=os.path.join(HERE, '..', '..', 'host', 'simfb', 'arm64'), help='Linux-built guest frameworks')
    ap.add_argument('--expected', default=os.path.join(HERE, '..', 'a64sim', 'tests', 'expected'), help='expected outputs')
    ap.add_argument('--dist', default=os.path.join(HERE, 'build'), help='translator build directory (a64translate.wasm, a64helpers.wasm)')
    ap.add_argument('--port', type=int, default=8000)
    ap.add_argument('-v', '--verbose', action='store_true')
    a = ap.parse_args()
    for name, d in (('--root', a.root), ('--bin', a.bin), ('--expected', a.expected)):
        if not os.path.isdir(d):
            sys.exit(f'serve.py: {name} {d}: not a directory')
    Handler.mounts = {'/root': os.path.realpath(a.root), '/bin': os.path.realpath(a.bin),
                      '/expected': os.path.realpath(a.expected), '/frameworks': os.path.realpath(a.frameworks)}
    Handler.web_dirs = [os.path.join(HERE, 'web'), os.path.realpath(a.dist)]
    srv = ThreadingHTTPServer(('127.0.0.1', a.port), Handler)
    srv.daemon_threads = True
    srv.verbose = a.verbose
    print(f'a64web: http://127.0.0.1:{srv.server_address[1]}/  (root {a.root})', flush=True)
    try:
        srv.serve_forever()
    except KeyboardInterrupt:
        pass


if __name__ == '__main__':
    main()
