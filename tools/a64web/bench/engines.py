#!/usr/bin/env python3
"""Benchmark native and wasmtime; emit JSONL and browser cases with explicit work scaling.
Usage: engines.py --root "$RR" --out /tmp/a64web-bench [--scale 10]
Build first with bench/build.sh. Cold disables interpreter and all caches; warm uses its own cache.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import time

HERE = Path(__file__).resolve().parent
REPO = HERE.parents[2]
ap = argparse.ArgumentParser(description=__doc__)
ap.add_argument('--root', required=True)
ap.add_argument('--out', required=True)
ap.add_argument('--scale', type=int, default=10, help='translated microbenchmark workload divisor; normalize by iteration count')
ap.add_argument('--programs', nargs='+', default=['cgdraw', 'neonfp', 'threads', 'objc', 'memcall'])
a = ap.parse_args()
out = Path(a.out).resolve()
out.mkdir(parents=True, exist_ok=True)
(out / 'device').mkdir(exist_ok=True)
bins = HERE / 'build'
sim = REPO / 'tools/a64sim/target/release/a64sim'
base = dict(os.environ, A64SIM_INTERP='0', DYLD_ROOT_PATH=a.root, SIMULATOR_ROOT=a.root,
            SIMULATOR_SHARED_RESOURCES_DIRECTORY=str(out / 'device'), CFFIXED_USER_HOME=str(out / 'device'))

def run(program, args, engine, cache=None, record=True):
    env = dict(base)
    command = [str(bins / program), *map(str, args)]
    if engine != 'native':
        command = [str(sim), '--root', a.root, *command]
        env['A64SIM_CACHE'] = '0' if engine == 'wasmtime-cold' else '1'
        env['A64SIM_CACHE_DIR'] = str(cache)
    start = time.perf_counter()
    p = subprocess.run(command, env=env, capture_output=True, text=True, timeout=900)
    result = dict(engine=engine, program=program, args=args, wallMs=(time.perf_counter()-start)*1000,
                  status=p.returncode, stdout=p.stdout, stderr=p.stderr, command=command)
    if record:
        print(json.dumps(result), flush=True)
    if p.returncode:
        raise RuntimeError(json.dumps(result))
    return result

cases_path = out / 'cases.json'
cases = json.loads(cases_path.read_text()) if cases_path.exists() else []
for program in a.programs:
    if program in ['objc', 'memcall']:
        probe = run(program, [2, 1000000], 'native', record=False)
        timings = [int(line.split()[4]) for line in probe['stdout'].splitlines() if line.startswith('WINDOW ')]
        iterations = max(1000000, int(3600000000 / (sum(timings) / 2000000) / 12))
        native_args = [12, iterations]
        guest_args = [12, max(1, iterations // a.scale)]
    else:
        native_args = [str(out / 'cgdraw.native.png')] if program == 'cgdraw' else []
        guest_args = [str(out / 'cgdraw.wasm.png')] if program == 'cgdraw' else []
    run(program, native_args, 'native')
    run(program, guest_args, 'wasmtime-cold')
    cache = out / f'cache-{program}'
    run(program, guest_args, 'wasmtime-fill', cache)
    run(program, guest_args, 'wasmtime-warm', cache)
    browser_args = ['/Device/data/tmp/cgdraw.png'] if program == 'cgdraw' else list(map(str, guest_args))
    cases = [case for case in cases if case['program'] != program]
    cases.append(dict(program=program, args=browser_args))
    (out / 'cases.json').write_text(json.dumps(cases, indent=2))
