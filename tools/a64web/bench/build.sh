#!/bin/sh
# Uses the same target, PAC disable, optimization and linker flags as a64sim/tests/build.sh.
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
OUT=${1:-$HERE/build}
SDK=${SDK_IOS:-$(xcrun --sdk iphonesimulator --show-sdk-path)}
CC=${CC:-clang}
mkdir -p "$OUT"
"$CC" -isysroot "$SDK" -target arm64-apple-ios17.0-simulator -Xclang -target-feature -Xclang -pauth -fuse-ld=lld -O1 "$HERE/cpu.c" -o "$OUT/memcall"
"$CC" -isysroot "$SDK" -target arm64-apple-ios17.0-simulator -Xclang -target-feature -Xclang -pauth -fuse-ld=lld -O1 -DOBJC_BENCH "$HERE/cpu.c" -lobjc -o "$OUT/objc"
if command -v codesign >/dev/null 2>&1; then
    for name in memcall objc; do codesign -s - -f "$OUT/$name" 2>/dev/null; done
fi
for name in cgdraw neonfp threads; do
    rm -f "$OUT/$name"
    cp "$HERE/../../a64sim/target/tests/$name" "$OUT/$name"
done
