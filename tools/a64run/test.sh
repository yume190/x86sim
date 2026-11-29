#!/bin/sh
# End-to-end test: arm64 Mach-O (guest/triangle.c) -> a64wasm -> WebAssembly -> a64run (wasmtime + WASI + mtlgpu
# host calls) -> wgpu. Checks the guest's own read-back (center = the red triangle, corner = the clear color, in the
# layer's BGRA8 layout), the frame count, that every GPU object was released, and writes the frame as a PNG.
# usage: test.sh <a64wasm build dir (a64wasm, a64interp.wasm)> <out dir> [--window]
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
BUILD=${1:?usage: test.sh <a64wasm build dir> <out dir> [--window]}
OUT=${2:?out dir}
RUN=${A64RUN:-$HERE/target/release/a64run}
sh "$HERE/guest/build.sh" "$OUT"
fail=0
expect() {  # expect <label> <file> <pattern>
    if grep -q "$3" "$2"; then echo "ok   $1"; else echo "FAIL $1: no '$3' in"; cat "$2"; fail=1; fi
}
for mode in aot hybrid-drop2; do
    case $mode in
        aot) "$BUILD/a64wasm" "$OUT/triangle.macos" -o "$OUT/triangle.$mode.wasm" 2>/dev/null; pre="" ;;
        hybrid-drop2) "$BUILD/a64wasm" "$OUT/triangle.macos" -o "$OUT/triangle.$mode.wasm" --mode hybrid --drop-every 2 2>/dev/null
                      pre="--interp $BUILD/a64interp.wasm" ;;
    esac
    A64RUN_STATS=1 "$RUN" $pre --png "$OUT/triangle.$mode.png" "$OUT/triangle.$mode.wasm" > "$OUT/triangle.$mode.txt" 2>&1 || true
    expect "$mode: center pixel red (BGRA 00 00 ff ff)" "$OUT/triangle.$mode.txt" "center 00000000ffff0000"
    expect "$mode: corner pixel = clear color (BGRA 80 00 00 ff)" "$OUT/triangle.$mode.txt" "corner 00000000ff000080"
    expect "$mode: 3 frames" "$OUT/triangle.$mode.txt" "frames presented: 3"
    expect "$mode: exit 0, no live GPU objects" "$OUT/triangle.$mode.txt" "exit 0, .*devices: 0, queues: 0, buffers: 0, textures: 0, libraries: 0, pipelines: 0, command_buffers: 0, encoders: 0, drawables: 0"
    [ -s "$OUT/triangle.$mode.png" ] && echo "ok   $mode: $OUT/triangle.$mode.png" || { echo "FAIL $mode: no PNG"; fail=1; }
done
if [ "${3:-}" = --window ]; then  # needs a display; 120 frames to a window surface
    "$BUILD/a64wasm" "$OUT/triangle.macos" -o "$OUT/triangle.window.wasm" --argv triangle,120 2>/dev/null
    A64RUN_STATS=1 "$RUN" --window "$OUT/triangle.window.wasm" > "$OUT/triangle.window.txt" 2>&1 || true
    expect "window: 120 frames presented" "$OUT/triangle.window.txt" "frames presented: 120"
    expect "window: exit 0, no live GPU objects" "$OUT/triangle.window.txt" "exit 0, .*drawables: 0"
fi
[ "$fail" = 0 ] && echo "a64run tests passed"
exit $fail
