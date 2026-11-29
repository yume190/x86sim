#!/bin/sh
# Builds guest/triangle.c as a freestanding arm64 Mach-O (clang + ld64.lld, no Apple SDK; same flags as
# tools/a64wasm/tests/build-samples.sh). usage: build.sh <out dir>
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
OUT=${1:?usage: build.sh <out dir>}
CC=${CC:-clang}
LD=${LD:-ld64.lld}
mkdir -p "$OUT"
"$CC" -target arm64-apple-macos13 -O2 -ffreestanding -fno-builtin -fno-vectorize -fno-slp-vectorize \
    -fno-stack-protector -fno-unwind-tables -fno-asynchronous-unwind-tables -Xclang -target-feature -Xclang -pauth \
    -I"$HERE/../../a64wasm/tests/samples" -I"$HERE/../../mtlgpu/include" -c "$HERE/triangle.c" -o "$OUT/triangle.o"
"$LD" -arch arm64 -platform_version macos 13.0 13.0 -e _start "$OUT/triangle.o" -o "$OUT/triangle.macos"
rm -f "$OUT/triangle.o"
