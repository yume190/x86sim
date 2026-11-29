#!/usr/bin/env python3
"""Interactive a64sim demo: runs demo/paint (an iOS-simulator program) in a64sim on wasmtime and serves a page that
shows its SimFramebuffer ring and sends mouse / touch / keyboard input to it.
    tools/a64sim/demo/serve.py <iOS simulator RuntimeRoot> [port (default 8150)]
then open http://127.0.0.1:<port>/"""
import http.server
import json
import os
import subprocess
import sys
import threading

HERE = os.path.dirname(os.path.abspath(__file__))
REPO = os.path.abspath(os.path.join(HERE, "../../.."))
sys.path.insert(0, os.path.join(REPO, "cli/libexec"))
sys.path.insert(0, os.path.join(REPO, "cli/lib"))
import fbring  # noqa: E402

ROOT = sys.argv[1] if len(sys.argv) > 1 else sys.exit(__doc__)
PORT = int(sys.argv[2]) if len(sys.argv) > 2 else 8150
SIM = os.environ.get("A64SIM", os.path.join(REPO, "tools/a64sim/target/release/a64sim"))
FW = os.path.join(REPO, "host/simfb/arm64/SimFramebuffer.framework/SimFramebuffer")
OUT = os.path.join(REPO, "tools/a64sim/target/demo")
RING = os.path.join(OUT, "paint.ring")

os.makedirs(OUT, exist_ok=True)
proc = subprocess.Popen([SIM, "--root", ROOT, os.path.join(OUT, "paint"), FW, RING], stdin=subprocess.PIPE,
                        stderr=open(os.path.join(OUT, "paint.err"), "w"))
lock = threading.Lock()

PAGE = """<!doctype html><meta charset=utf-8><title>a64sim paint</title>
<style>body{font:14px -apple-system,sans-serif;background:#222;color:#ddd;display:flex;flex-direction:column;
align-items:center;margin:16px}canvas{border-radius:28px;box-shadow:0 8px 40px #000;background:#000;touch-action:none}
p{max-width:560px;text-align:center}</style>
<p>An iOS-simulator program running in <b>a64sim on wasmtime</b>: Apple's CoreGraphics, CoreText, IOSurface from the
iOS 27.2 runtime, shown through SimFramebuffer. Draw with the mouse, pick a color at the top, type on the keyboard,
click the bottom bar to clear the drawing.</p>
<canvas id=c width=480 height=800></canvas><p id=s>starting a64sim...</p>
<script>
const c = document.getElementById('c'), g = c.getContext('2d'), s = document.getElementById('s');
let seq = -1, queue = [], sending = false, frames = 0, t0 = performance.now();
function send(ev) { queue.push(ev); pump(); }
async function pump() {
  if (sending || !queue.length) return;
  sending = true;
  const body = queue.splice(0).join('\\n') + '\\n';
  try { await fetch('/ev', {method: 'POST', body}); } catch (e) {}
  sending = false; pump();
}
function pos(e) { const r = c.getBoundingClientRect(); return [(e.clientX - r.left) * 480 / r.width, (e.clientY - r.top) * 800 / r.height]; }
let down = false, lastMove = 0;
c.onpointerdown = e => { down = true; c.setPointerCapture(e.pointerId); const [x, y] = pos(e); send(`d ${x.toFixed(1)} ${y.toFixed(1)}`); };
c.onpointermove = e => { if (!down) return; const now = performance.now(); if (now - lastMove < 16) return; lastMove = now;
  const [x, y] = pos(e); send(`m ${x.toFixed(1)} ${y.toFixed(1)}`); };
c.onpointerup = e => { down = false; send('u'); };
addEventListener('keydown', e => {
  if (e.metaKey || e.ctrlKey) return;
  if (e.key === 'Backspace') { send('b'); e.preventDefault(); }
  else if (e.key === 'Escape') send('c');
  else if (e.key.length === 1) { send('k ' + e.key); e.preventDefault(); }
});
// Frames: the server answers as soon as the ring has a newer frame (long poll), so the next request goes out at once.
async function poll() {
  try {
    const r = await fetch('/frame?seq=' + seq);
    if (r.status === 200) {
      const w = +r.headers.get('x-w'), h = +r.headers.get('x-h'), stride = +r.headers.get('x-stride');
      seq = +r.headers.get('x-seq');
      const src = new Uint32Array(await r.arrayBuffer()), img = g.createImageData(w, h);
      const dst = new Uint32Array(img.data.buffer), row = stride >> 2;
      for (let y = 0; y < h; y++) for (let x = 0, i = y * row, o = y * w; x < w; x++, i++, o++) {
        const v = src[i];  // BGRA in memory -> RGBA, opaque
        dst[o] = 0xff000000 | ((v & 0xff) << 16) | (v & 0xff00) | ((v >>> 16) & 0xff);
      }
      g.putImageData(img, 0, 0); frames++;
    }
  } catch (e) { s.textContent = 'server gone'; await new Promise(z => setTimeout(z, 1000)); }
  poll();
}
async function status() {
  try {
    const st = await (await fetch('/status')).json();
    s.textContent = st.running ? `a64sim running (pid ${st.pid}) - frame ${seq}` : `a64sim exited (${st.code}): see tools/a64sim/target/demo/paint.err`;
  } catch (e) { s.textContent = 'server gone'; }
}
poll(); setInterval(status, 1000); status();
</script>"""


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *a):
        pass

    def reply(self, code, body=b"", ctype="text/plain", headers=()):
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Cache-Control", "no-store")
        for k, v in headers:
            self.send_header(k, str(v))
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path == "/":
            return self.reply(200, PAGE.encode(), "text/html; charset=utf-8")
        if self.path.startswith("/frame"):
            # long poll: a request for the frame the page already has waits (up to 1 s) for the next one
            have = int(self.path.split("seq=")[-1]) if "seq=" in self.path else -1
            if not os.path.exists(RING):
                return self.reply(204)
            ring = fbring.Ring(RING)
            f = ring.latest()
            if f and f[3] == have:
                ring.wait(have, timeout=1.0)
                f = ring.latest()
            if not f or f[3] == have:
                return self.reply(204)
            w, h, stride, seq, px = f[0], f[1], f[2], f[3], f[5]
            return self.reply(200, bytes(px[:stride * h]), "application/octet-stream",
                              (("x-w", w), ("x-h", h), ("x-stride", stride), ("x-seq", seq)))
        if self.path == "/status":
            code = proc.poll()
            return self.reply(200, json.dumps({"running": code is None, "code": code, "pid": proc.pid}).encode(),
                              "application/json")
        self.reply(404)

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        if self.path == "/ev" and proc.poll() is None:
            with lock:
                proc.stdin.write(body)
                proc.stdin.flush()
        self.reply(204)


print(f"a64sim paint (pid {proc.pid}): open http://127.0.0.1:{PORT}/", flush=True)
try:
    http.server.ThreadingHTTPServer(("127.0.0.1", PORT), Handler).serve_forever()
finally:
    proc.kill()
