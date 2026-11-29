#!/bin/sh
# Builds the browser translator: a64translate.wasm (a64wasm's dynamic translator + dynarmic's A64 frontend, wasm32-wasip1
# reactor with wasm exceptions, guest window top 16 GB, the commpage moved to its last page) and a64helpers.wasm
# (helpers.wat, needs wasm-tools).
# usage: build.sh <wasi-sdk dir> <dynarmic dir> <boost include dir> [out dir (default tools/a64web/build)]
# wasm-tools: $WASM_TOOLS, else `wasm-tools` on PATH, else third_party/bin/wasm-tools.
set -eu
HERE=$(cd "$(dirname "$0")" && pwd)
ROOT=$(cd "$HERE/../../.." && pwd)
SDK=${1:?usage: build.sh <wasi-sdk dir> <dynarmic dir> <boost include> [out dir]}
DYN=${2:?dynarmic dir}
BOOST=${3:?boost include dir}
OUT=${4:-$HERE/../build}
rm -rf "$OUT/obj"; mkdir -p "$OUT/obj"
OUT=$(cd "$OUT" && pwd)
A64=$ROOT/tools/a64wasm
D=$DYN/src/dynarmic
if [ -n "${WASM_TOOLS:-}" ]; then WT=$WASM_TOOLS
elif command -v wasm-tools >/dev/null 2>&1; then WT=wasm-tools
else WT=$ROOT/third_party/bin/wasm-tools; fi

SRCS="$A64/src/translate.cpp $A64/src/wasm_backend.cpp $A64/src/dyn.cpp $HERE/web_glue.cpp
$(ls "$D"/frontend/A64/translate/impl/*.cpp)
$D/frontend/A64/a64_ir_emitter.cpp $D/frontend/A64/a64_location_descriptor.cpp $D/frontend/A64/a64_types.cpp
$D/frontend/A64/translate/a64_translate.cpp $D/frontend/imm.cpp
$D/ir/basic_block.cpp $D/ir/ir_emitter.cpp $D/ir/location_descriptor.cpp $D/ir/microinstruction.cpp $D/ir/opcodes.cpp
$D/ir/type.cpp $D/ir/value.cpp
$D/ir/opt/a64_get_set_elimination_pass.cpp $D/ir/opt/constant_propagation_pass.cpp $D/ir/opt/dead_code_elimination_pass.cpp
$D/ir/opt/identity_removal_pass.cpp $D/ir/opt/polyfill_pass.cpp $D/ir/opt/verification_pass.cpp
$D/common/math_util.cpp $D/common/memory_pool.cpp $D/common/u128.cpp $D/frontend/A32/a32_types.cpp
$D/common/crypto/aes.cpp $D/common/crypto/crc32.cpp $D/common/crypto/sm4.cpp
$D/common/fp/fused.cpp $D/common/fp/process_exception.cpp $D/common/fp/process_nan.cpp $D/common/fp/unpacked.cpp
$D/common/fp/op/FPCompare.cpp $D/common/fp/op/FPConvert.cpp $D/common/fp/op/FPMulAdd.cpp $D/common/fp/op/FPRecipEstimate.cpp
$D/common/fp/op/FPRecipExponent.cpp $D/common/fp/op/FPRecipStepFused.cpp $D/common/fp/op/FPRoundInt.cpp
$D/common/fp/op/FPRSqrtEstimate.cpp $D/common/fp/op/FPRSqrtStepFused.cpp $D/common/fp/op/FPToFixed.cpp
$DYN/externals/mcl/src/assert.cpp"
# three dynarmic sources are not wasm32-clean (size_t / function pointers assumed 64-bit); build patched copies, dynarmic
# stays untouched. Without them double-precision FRECPX and vector FNEG .2d (its sign mask truncated to 0) are wrong.
mkdir -p "$OUT/patched"
sed 's/FPT DetermineExponentValue(size_t value)/FPT DetermineExponentValue(u64 value)/' "$D/common/fp/op/FPRecipExponent.cpp" > "$OUT/patched/FPRecipExponent.cpp"
sed 's/mcl::bit_cast<u64>(fn)/u64(uintptr_t(fn))/' "$D/ir/ir_emitter.cpp" > "$OUT/patched/ir_emitter.cpp"
sed 's/const size_t mask_value = esize == 64/const u64 mask_value = esize == 64/' \
    "$D/frontend/A64/translate/impl/simd_two_register_misc.cpp" > "$OUT/patched/simd_two_register_misc.cpp"
for f in FPRecipExponent ir_emitter simd_two_register_misc; do
    cmp -s "$OUT/patched/$f.cpp" "$(echo "$D"/common/fp/op/$f.cpp "$D"/ir/$f.cpp "$D"/frontend/A64/translate/impl/$f.cpp | tr ' ' '\n' | while read p; do [ -f "$p" ] && echo "$p"; done)" \
        && { echo "build.sh: the wasm32 patch of $f.cpp no longer applies" >&2; exit 1; }
done
SRCS=$(echo "$SRCS" | tr ' ' '\n' | sort -u | grep -v -e "/common/fp/op/FPRecipExponent.cpp" -e "/ir/ir_emitter.cpp" \
    -e "/translate/impl/simd_two_register_misc.cpp")
SRCS="$SRCS
$OUT/patched/FPRecipExponent.cpp
$OUT/patched/ir_emitter.cpp
$OUT/patched/simd_two_register_misc.cpp"

# -wasm-use-legacy-eh=false: wasi-sdk's eh/ libc++ uses the standard exception handling (try_table); a module that
# mixes it with the legacy instructions is rejected by V8 (Chromium)
CXXFLAGS="--target=wasm32-wasip1 --sysroot=$SDK/share/wasi-sysroot -std=c++20 -O2 -fwasm-exceptions -mllvm -wasm-use-legacy-eh=false -fno-rtti -msimd128
 -include cstdlib -include vector -include memory -include string -include algorithm -DFMT_HEADER_ONLY
 -DA64WASM_WINDOW_HI=0x400000000ull -DA64WASM_COMMPAGE_AT=0x3FFFFC000ull -w
 -I$A64/include -I$A64/src -I$DYN/src -I$DYN/externals/mcl/include -I$DYN/externals/fmt/include -I$BOOST"
JOBS=$(getconf _NPROCESSORS_ONLN 2>/dev/null || echo 4)
# one object per source, in parallel
echo "$SRCS" | xargs -P "$JOBS" -I{} sh -c 'o="$1/obj/$(echo "$2" | cksum | cut -d" " -f1)_$(basename "$2" .cpp).o"; "$3/bin/clang++" $4 -c "$2" -o "$o"' _ "$OUT" {} "$SDK" "$CXXFLAGS"
"$SDK/bin/clang++" --target=wasm32-wasip1 --sysroot="$SDK/share/wasi-sysroot" -fwasm-exceptions -mexec-model=reactor \
    -Wl,--strip-debug -Wl,--initial-memory=67108864 -Wl,--max-memory=2147483648 -Wl,--export-memory \
    -Wl,--export=a64_scratch "$OUT"/obj/*.o -lunwind -o "$OUT/a64translate.wasm"
"$WT" parse "$HERE/helpers.wat" -o "$OUT/a64helpers.wasm"
ls -l "$OUT/a64translate.wasm" "$OUT/a64helpers.wasm"
