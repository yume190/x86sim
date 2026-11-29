#!/bin/sh
# a64wasm benchmark: the same arm64 Mach-O (samples/bench.c, BENCH_SCALE rounds) through every execution path.
# Prints a markdown table: best of $RUNS wall times, peak RSS, and for the WASM paths the translation time, module
# size and wasmtime's compile time (run time is measured on the precompiled module, so it excludes compilation).
# Native arm64 only on an arm64 host (an arm64 Mac).
# usage: bench.sh <build dir> <samples dir>   (WASMTIME, INTERP_WASM, RUNS as in run-tests.sh)
set -eu
BUILD=${1:?usage: bench.sh <build dir> <samples dir>}
SAMPLES=${2:?samples dir}
WASMTIME=${WASMTIME:-wasmtime}
INTERP_WASM=${INTERP_WASM:-$BUILD/a64interp.wasm}
RUNS=${RUNS:-3}
OUT=$BUILD/bench-out
mkdir -p "$OUT"
EXE=$SAMPLES/bench.macos
EXPECT=$OUT/expect.txt
WT="$WASMTIME run -W tail-call=y,exceptions=y --allow-precompiled"

# measure <label> <command...>: best wall time (s) and its peak RSS (MB); the output must match the first run's
now() { python3 -c 'import time; print(time.perf_counter())'; }
rss_of() {  # peak RSS in MB of one run, from time(1)
    if [ "$(uname -s)" = Darwin ]; then /usr/bin/time -l "$@" 2>&1 >/dev/null | awk '/maximum resident/ {printf "%.1f", $1 / 1048576}'
    else /usr/bin/time -v "$@" 2>&1 >/dev/null | awk '/Maximum resident/ {printf "%.1f", $6 / 1024}'; fi
}
best() {
    b=""
    for _ in $(seq "$RUNS"); do
        t0=$(now); "$@" > "$OUT/run.txt"; t1=$(now)
        cmp -s "$OUT/run.txt" "$EXPECT" || { echo "bench: wrong output from $*" >&2; exit 1; }
        b=$(python3 -c "print(min(float('${b:-1e9}'), $t1 - $t0))")
    done
    echo "$b"
}
row() { printf '| %s | %s | %s | %s | %s | %s | %s |\n' "$@"; }

if [ "$(uname -s)-$(uname -m)" = Darwin-arm64 ]; then "$EXE" > "$EXPECT"; else "$BUILD/a64interp" "$EXE" > "$EXPECT"; fi
echo "| path | run (s, best of $RUNS) | vs native | peak RSS (MB) | translate (ms) | module (bytes) | wasmtime compile (s) |"
echo "|---|---|---|---|---|---|---|"
native=""
if [ "$(uname -s)-$(uname -m)" = Darwin-arm64 ]; then
    native=$(best "$EXE")
    row "native arm64" "$native" "1.0" "$(rss_of "$EXE")" "-" "-" "-"
fi
ratio() { [ -n "$native" ] && python3 -c "print(f'{$1 / $native:.1f}')" || echo "-"; }
t=$(best "$BUILD/a64interp" "$EXE")
row "x86Sim A64 interpreter, native" "$t" "$(ratio "$t")" "$(rss_of "$BUILD/a64interp" "$EXE")" "-" "-" "-"
for mode in interp aot aot-unchecked aot-notail hybrid; do
    case $mode in
        interp) flags="--mode interp" label="x86Sim A64 interpreter in WASM" ;;
        aot) flags="--mode aot" label="AOT arm64->WASM (bounds-checked)" ;;
        aot-unchecked) flags="--mode aot --unchecked" label="AOT arm64->WASM (unchecked)" ;;
        aot-notail) flags="--mode aot --no-tailcall" label="AOT, no block linking" ;;
        hybrid) flags="--mode hybrid" label="hybrid (AOT + interpreter module)" ;;
    esac
    wasm=$OUT/bench.$mode.wasm
    tr=$("$BUILD/a64wasm" "$EXE" -o "$wasm" $flags 2>&1 | sed -n 's/.*translated in \([0-9.]*\) ms.*/\1/p')
    size=$(wc -c < "$wasm" | tr -d ' ')
    t0=$(now); $WASMTIME compile -W tail-call=y,exceptions=y "$wasm" -o "$wasm.cwasm"; t1=$(now)
    ct=$(python3 -c "print(f'{$t1 - $t0:.3f}')")
    pre=""
    case $mode in
        interp|hybrid)
            [ -f "$INTERP_WASM.cwasm" ] || $WASMTIME compile -W tail-call=y,exceptions=y "$INTERP_WASM" -o "$INTERP_WASM.cwasm"
            pre="--preload a64interp=$INTERP_WASM.cwasm" ;;
    esac
    t=$(best $WT $pre "$wasm.cwasm")
    row "$label" "$t" "$(ratio "$t")" "$(rss_of $WT $pre "$wasm.cwasm")" "$tr" "$size" "$ct"
done
