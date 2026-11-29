#!/usr/bin/env python3
"""Lists the NEON / FP cases whose a64sim output differs from the hardware's, with their instructions.
usage: diff-cases.py <neonfp_cases.S> <expected> <actual>"""
import collections
import re
import sys

src, exp, act = sys.argv[1:4]
bodies, cur = {}, None
for line in open(src):
    m = re.match(r"\s*// case (\d+)", line)
    if m:
        cur = int(m.group(1))
        bodies[cur] = []
        continue
    s = line.strip()
    if cur is not None and s and not re.match(r"(ldp|ldr) [qx]\d, |msr nzcv|mov v0\.16b, v3\.16b|mov x0, x3$|mrs x12|str q0|stp x0, x12", s):
        bodies[cur].append(s)
e = dict(l.split(" ", 1) for l in open(exp).read().splitlines())
a = dict(l.split(" ", 1) for l in open(act).read().splitlines())
by_op = collections.Counter()
for k in sorted(e, key=int):
    if e[k] != a.get(k):
        body = "; ".join(bodies[int(k)])
        by_op[body.split()[0] if body else "?"] += 1
        print(f"case {k}: {body}\n  hw   {e[k]}\n  wasm {a.get(k)}")
print("differing cases by first instruction:", dict(by_op))
