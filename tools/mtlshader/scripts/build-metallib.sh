#!/bin/sh
# Mac-only comparison tool: compile shaders/*.metal with Apple's real toolchain into
# target/metallib/*.metallib (+ .air). On Linux the repo fetches Apple's Metal toolchain with
# build/metal-toolchain.py (not run here); the same two commands then run from that toolchain.
set -eu
here=$(cd "$(dirname "$0")/.." && pwd)
out="$here/target/metallib"
mkdir -p "$out"
for src in "$here"/shaders/*.metal; do
    name=$(basename "$src" .metal)
    xcrun -sdk macosx metal -c "$src" -o "$out/$name.air"
    xcrun -sdk macosx metallib "$out/$name.air" -o "$out/$name.metallib"
    echo "built $out/$name.metallib"
done
