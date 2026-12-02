#!/usr/bin/env python3
"""summarize.py engine.jsonl chrome.jsonl [chrome-flags.jsonl ...]"""
import json
from pathlib import Path
import statistics
import sys

rows = [json.loads(line) for name in sys.argv[1:] for line in Path(name).read_text().splitlines() if line.startswith('{')]
def windows(r):
    return [int(p[4]) / int(p[3]) for line in r.get('stdout', '').splitlines()
            if (p := line.split()) and p[0] == 'WINDOW']
def one(program, engine, repeat=0, flags=''):
    return next(r for r in rows if r.get('program') == program and r['engine'] == engine
                and r.get('repeat', 0) == repeat and r.get('flags', '') == flags)
def steady(r):
    return statistics.median(windows(r)[-4:])
print('Short programs: process wall ms; Chrome subtracts measured dyld-cache fetch/copy read time.')
print('| Program | Native | Wasmtime cold | Wasmtime warm | Chrome first | Chrome second launch |')
print('|---|---:|---:|---:|---:|---:|')
for p in ['cgdraw', 'neonfp', 'threads']:
    n = one(p, 'native')['wallMs']
    vals = [one(p, e)['wallMs'] for e in ['wasmtime-cold', 'wasmtime-warm']]
    vals += [one(p, 'chrome', rep)['withoutCacheMs'] for rep in [0, 1]]
    print(f'| {p} | {n:.2f} | ' + ' | '.join(f'{v:.2f} ({v/n:.2f}x)' for v in vals) + ' |')
print('\nCPU probes: ns/iteration; cold/warm wasmtime = median last four windows; Chrome first = first window, steady = last four windows of first process.')
print('| Program | Native | Wasmtime cold | Wasmtime warm | Chrome first window | Chrome steady |')
print('|---|---:|---:|---:|---:|---:|')
for p in ['objc', 'memcall']:
    n = steady(one(p, 'native'))
    vals = [steady(one(p, e)) for e in ['wasmtime-cold', 'wasmtime-warm']]
    vals += [windows(one(p, 'chrome'))[0], steady(one(p, 'chrome'))]
    print(f'| {p} | {n:.3f} | ' + ' | '.join(f'{v:.3f} ({v/n:.2f}x)' for v in vals) + ' |')
print('\nCPU process wall ms (native runs 10x the iteration count of translated engines; do not compare these wall times as speed ratios):')
for p in ['objc', 'memcall']:
    print(p, 'native', f"{one(p, 'native')['wallMs']:.2f}",
          'wasmtime cold/warm', *(f"{one(p, e)['wallMs']:.2f}" for e in ['wasmtime-cold', 'wasmtime-warm']),
          'Chrome first/second', *(f"{one(p, 'chrome', rep)['withoutCacheMs']:.2f}" for rep in [0, 1]))
print('\nBrowser phases, ms: cache read / translation / compile / instantiate / residual wall (includes dyld, host, metadata, scheduling, lazy compile).')
for r in rows:
    if r.get('engine') == 'chrome' and 'program' in r:
        s = r['stats']
        print(r['program'], f"flags={r['flags']!r}", f"run={r['repeat']}",
              *(f'{s.get(k, 0):.2f}' for k in ['dyldCacheReadMs', 'translateMs', 'compileOnlyMs', 'instantiateMs']),
              f"{r['residualMs']:.2f}")
        if r.get('ready'):
            b = r['ready']
            main = s['runMs'] - s['dyldMs']
            residual = main - sum(s[k] - b[k] for k in ['translateMs', 'compileMs', 'fsReadMs'])
            print('  main+exit wall / residual:', f'{main:.2f}', f'{residual:.2f}')
print('\nCPU successive windows, ns/iteration:')
for r in rows:
    w = windows(r)
    if w:
        print(r['engine'], r['program'], f"args={r.get('args')}", f"flags={r.get('flags', '')!r}", f"run={r.get('repeat', 0)}", ', '.join(f'{v:.3f}' for v in w))
print('\nBrowser versions:')
for r in rows:
    if r.get('version'):
        print(json.dumps(r))
