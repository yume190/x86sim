#!/bin/sh
# Builds x86Sim's cold-block A64 interpreter (dynarmic fork backend/x64/a64_interp.cpp, unchanged) + interp_glue.cpp
# as a wasm32-wasip1 module "a64interp": export run_block and its memory, which the translated module imports in
# --mode hybrid / interp. No libc++ allocation and no entry point; 512 MB initial memory (the translated module's
# runtime area starts at 16 MB and its guest window above that; its import asks only for a minimum).
# usage: build-wasm.sh <wasi-sdk dir> <dynarmic dir> <out.wasm>
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
SDK=${1:?usage: build-wasm.sh <wasi-sdk dir> <dynarmic dir> <out.wasm>}
DYN=${2:?dynarmic dir}
OUT=${3:?out.wasm}
# -fwasm-exceptions only so that dynarmic's headers compile (mcl's ASSERT throws in constant evaluation); nothing
# throws at run time. Reactor: run_block is exported as is (a command module would wrap every export call).
"$SDK/bin/clang++" --target=wasm32-wasip1 --sysroot="$SDK/share/wasi-sysroot" -std=c++20 -O2 -mexec-model=reactor \
    -fwasm-exceptions -fno-rtti -include cstdlib -DFMT_HEADER_ONLY -w \
    -I"$HERE/../src" -I"$DYN/src" -I"$DYN/externals/mcl/include" -I"$DYN/externals/fmt/include" \
    -Wl,--strip-debug -Wl,--initial-memory=536870912 -Wl,--max-memory=4294967296 \
    "$HERE/interp_glue.cpp" "$DYN/src/dynarmic/backend/x64/a64_interp.cpp" -o "$OUT"
