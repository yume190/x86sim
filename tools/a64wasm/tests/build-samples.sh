#!/bin/sh
# Builds the sample arm64 Mach-Os with clang + ld64.lld (Linux or macOS; no Apple SDK: the samples link no
# libSystem). Output: $OUT/<name>.macos (platform macOS: also runs natively on an arm64 Mac, the comparison) and
# $OUT/hello.iossim (platform iOS simulator, same code). Usage: build-samples.sh <out dir>
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
OUT=${1:?usage: build-samples.sh <out dir>}
CC=${CC:-clang}
LD=${LD:-ld64.lld}
mkdir -p "$OUT"
# integer code only (-fno-vectorize/-fno-slp-vectorize), no libc calls synthesized (-ffreestanding), no pointer auth
CFLAGS="-O2 -ffreestanding -fno-builtin -fno-vectorize -fno-slp-vectorize -fno-stack-protector -fno-unwind-tables
        -fno-asynchronous-unwind-tables -Xclang -target-feature -Xclang -pauth"
build() {  # build <name> <target triple> <ld platform> <suffix> [cflags]
    "$CC" -target "$2" $CFLAGS ${5:-} -c "$HERE/samples/$1.c" -o "$OUT/$1.$4.o"
    v=13.0; [ "$3" = ios-simulator ] && v=17.0
    "$LD" -arch arm64 -platform_version "$3" $v $v -e _start "$OUT/$1.$4.o" -o "$OUT/$1.$4"
    rm -f "$OUT/$1.$4.o"
}
for s in hello calls fp; do build $s arm64-apple-macos13 macos macos; done
build bench arm64-apple-macos13 macos macos "-DSCALE=${BENCH_SCALE:-20}"
# the test suite's copy of the benchmark: one round
"$CC" -target arm64-apple-macos13 $CFLAGS -DSCALE=1 -c "$HERE/samples/bench.c" -o "$OUT/bench_small.o"
"$LD" -arch arm64 -platform_version macos 13.0 13.0 -e _start "$OUT/bench_small.o" -o "$OUT/bench_small.macos"
rm -f "$OUT/bench_small.o"
build hello arm64-apple-ios17-simulator ios-simulator iossim -Wno-incompatible-sysroot
# imports write() from libSystem (flat lookup, no SDK): the translator must refuse it
"$CC" -target arm64-apple-macos13 $CFLAGS -c "$HERE/samples/dylib_import.c" -o "$OUT/dylib_import.o"
"$LD" -arch arm64 -platform_version macos 13.0 13.0 -e _start -undefined dynamic_lookup "$OUT/dylib_import.o" -o "$OUT/dylib_import.macos"
rm -f "$OUT/dylib_import.o"
# instruction semantics: generated cases (gen-insn.py, fixed seed) + a C driver that prints every result
python3 "$HERE/insn/gen-insn.py" > "$OUT/insn_cases.S"
"$CC" -target arm64-apple-macos13 -c "$OUT/insn_cases.S" -o "$OUT/insn_cases.o"
"$CC" -target arm64-apple-macos13 $CFLAGS -I"$HERE/samples" -c "$HERE/insn/insn_main.c" -o "$OUT/insn_main.o"
"$LD" -arch arm64 -platform_version macos 13.0 13.0 -e _start "$OUT/insn_main.o" "$OUT/insn_cases.o" -o "$OUT/insn.macos"
rm -f "$OUT/insn_main.o" "$OUT/insn_cases.o"
