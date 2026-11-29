#!/bin/sh
# a64wasm tests: every sample Mach-O through every execution path, stdout and exit status compared with what real
# arm64 hardware printed (tests/expected/<name>.out, <name>.rc: recorded by running the same Mach-Os natively on an
# arm64 Mac; on an arm64 Mac this script also re-runs them natively and checks the recording).
#   A64WASM / A64INTERP  the built tools (default: $BUILD/a64wasm, $BUILD/a64interp)
#   WASMTIME             wasmtime CLI (>= tail calls + exceptions proposals)
#   INTERP_WASM          the interpreter module (interp/build-wasm.sh)
# usage: run-tests.sh <build dir> <samples dir (build-samples.sh output)>
set -u
HERE=$(cd "$(dirname "$0")" && pwd)
BUILD=${1:?usage: run-tests.sh <build dir> <samples dir>}
SAMPLES=${2:?samples dir}
A64WASM=${A64WASM:-$BUILD/a64wasm}
A64INTERP=${A64INTERP:-$BUILD/a64interp}
WASMTIME=${WASMTIME:-wasmtime}
INTERP_WASM=${INTERP_WASM:-$BUILD/a64interp.wasm}
OUT=$BUILD/test-out
mkdir -p "$OUT"
pass=0 fail=0 skip=0

check() {  # check <label> <name> <command...>: stdout + status against the expectation
    label=$1 name=$2; shift 2
    "$@" > "$OUT/$label.out" 2> "$OUT/$label.err"
    rc=$?
    if [ "$rc" = "$(cat "$HERE/expected/$name.rc")" ] && cmp -s "$OUT/$label.out" "$HERE/expected/$name.out"; then
        pass=$((pass + 1)); echo "ok   $label"
    else
        fail=$((fail + 1)); echo "FAIL $label (status $rc)"; head -3 "$OUT/$label.err"
        diff "$HERE/expected/$name.out" "$OUT/$label.out" | head -5
    fi
}
run_wasm() { "$WASMTIME" run -W tail-call=y,exceptions=y "$@"; }

native=0
[ "$(uname -s)-$(uname -m)" = Darwin-arm64 ] && native=1
for name in hello hello_iossim calls insn bench_small; do
    exe=$SAMPLES/$name.macos
    [ "$name" = hello_iossim ] && exe=$SAMPLES/hello.iossim
    [ "$native" = 1 ] && [ "$name" != hello_iossim ] && check "$name.native" "$name" "$exe"
    if [ "$name" = insn ]; then
        skip=$((skip + 1)); echo "skip $name.interp-native (the A64 interpreter does not run MSR/MRS NZCV)"
    else
        check "$name.interp-native" "$name" "$A64INTERP" "$exe"
    fi
    for mode in aot aot-unchecked aot-notail hybrid hybrid-drop3 interp; do
        case $mode in
            aot) flags="--mode aot" ;; aot-unchecked) flags="--mode aot --unchecked" ;;
            aot-notail) flags="--mode aot --no-tailcall" ;; hybrid) flags="--mode hybrid" ;;
            hybrid-drop3) flags="--mode hybrid --drop-every 3" ;; interp) flags="--mode interp" ;;
        esac
        if [ "$mode" = interp ] && [ "$name" = insn ]; then  # msr/mrs nzcv: not in the interpreter
            skip=$((skip + 1)); echo "skip $name.$mode (the A64 interpreter does not run MSR/MRS NZCV)"; continue
        fi
        if [ "$mode" = hybrid-drop3 ] && [ "$name" = insn ]; then
            skip=$((skip + 1)); echo "skip $name.$mode (dropped blocks hold MSR/MRS NZCV)"; continue
        fi
        wasm=$OUT/$name.$mode.wasm
        if ! "$A64WASM" "$exe" -o "$wasm" $flags 2> "$OUT/$name.$mode.translate"; then
            fail=$((fail + 1)); echo "FAIL $name.$mode (translation)"; cat "$OUT/$name.$mode.translate"; continue
        fi
        case $mode in
            hybrid*|interp) check "$name.$mode" "$name" run_wasm --preload "a64interp=$INTERP_WASM" "$wasm" ;;
            *) check "$name.$mode" "$name" run_wasm "$wasm" ;;
        esac
    done
done
# what the translator refuses and reports: an arm64 binary that imports from dylibs
if [ -f "$SAMPLES/dylib_import.macos" ]; then
    if "$A64WASM" "$SAMPLES/dylib_import.macos" -o "$OUT/dylib_import.wasm" 2> "$OUT/dylib_import.err"; then
        fail=$((fail + 1)); echo "FAIL dylib_import (translated a binary with unresolved imports)"
    elif grep -q "dynamic linking is not implemented" "$OUT/dylib_import.err"; then
        pass=$((pass + 1)); echo "ok   dylib_import (refused: $(cut -c1-80 "$OUT/dylib_import.err"))"
    else
        fail=$((fail + 1)); echo "FAIL dylib_import"; cat "$OUT/dylib_import.err"
    fi
fi
# floating point: no WASM lowering yet; the block falls back and the run stops with a clear error, not wrong output
if [ -f "$SAMPLES/fp.macos" ]; then
    "$A64WASM" "$SAMPLES/fp.macos" -o "$OUT/fp.wasm" 2> "$OUT/fp.translate"
    run_wasm "$OUT/fp.wasm" > "$OUT/fp.out" 2> "$OUT/fp.err"
    rc=$?
    if [ "$rc" = 122 ] && grep -q "unsupported IR" "$OUT/fp.err" && grep -q "unsupported FP" "$OUT/fp.translate"; then
        pass=$((pass + 1)); echo "ok   fp.aot (refused at run time: $(head -1 "$OUT/fp.err"))"
    else
        fail=$((fail + 1)); echo "FAIL fp.aot (status $rc)"; head -3 "$OUT/fp.err"
    fi
fi
echo "a64wasm tests: $pass passed, $fail failed, $skip skipped"
[ "$fail" = 0 ]
