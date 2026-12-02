#!/bin/sh
# RR, PLAYWRIGHT_MODULE and CHROMIUM must identify the installed runtime and local Chromium.
# A fresh OUT preserves an independent second-run wasmtime cache. No Apple runtime is copied.
set -eu
: "${RR:?set RR to the installed iOS simulator RuntimeRoot}"
HERE=$(cd "$(dirname "$0")" && pwd)
OUT=${OUT:-$(mktemp -d /tmp/a64web-speed.XXXXXX)}
PORT=${PORT:-8786}
mkdir -p "$OUT"
sh "$HERE/build.sh"
cp -R "${WEB_SNAPSHOT:-$HERE/../web}" "$OUT/web"
python3 "$HERE/engines.py" --root "$RR" --out "$OUT" > "$OUT/engines.jsonl"
python3 "$HERE/server.py" --root "$RR" --web "$OUT/web" --port "$PORT" > "$OUT/server.log" 2>&1 &
server_pid=$!
trap 'kill "$server_pid" 2>/dev/null || true' EXIT INT TERM
python3 - "$PORT" <<'PY'
import socket, sys, time
for attempt in range(100):
    try:
        with socket.create_connection(('127.0.0.1', int(sys.argv[1])), timeout=.1): break
    except OSError: time.sleep(.05)
else: raise RuntimeError('benchmark server did not start')
PY
node "$HERE/browser.mjs" "http://127.0.0.1:$PORT/" "$OUT/cases.json" > "$OUT/chrome.jsonl"
python3 - "$OUT" <<'PY'
import json, pathlib, sys
out = pathlib.Path(sys.argv[1])
cases = json.loads((out / 'cases.json').read_text())
(out / 'cpu-cases.json').write_text(json.dumps([dict(c, repeats=1) for c in cases if c['program'] in ['objc', 'memcall']]))
(out / 'tierup-cases.json').write_text(json.dumps([dict(program=p, args=['24', '10000'], repeats=1) for p in ['objc', 'memcall']]))
PY
for flags in --no-liftoff --wasm-tiering-budget=10000 --liftoff-only --no-wasm-memory64-trap-handling; do
    node "$HERE/browser.mjs" "http://127.0.0.1:$PORT/" "$OUT/cpu-cases.json" "$flags" > "$OUT/chrome${flags}.jsonl"
done
node "$HERE/browser.mjs" "http://127.0.0.1:$PORT/" "$OUT/tierup-cases.json" > "$OUT/tierup-default.jsonl"
node "$HERE/browser.mjs" "http://127.0.0.1:$PORT/" "$OUT/tierup-cases.json" --wasm-tiering-budget=10000 > "$OUT/tierup-early.jsonl"
python3 "$HERE/summarize.py" "$OUT/engines.jsonl" "$OUT/chrome.jsonl" "$OUT"/chrome--*.jsonl "$OUT"/tierup-*.jsonl > "$OUT/results.txt"
cat "$OUT/results.txt"
printf '\nFull output: %s\n' "$OUT"
