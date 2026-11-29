// a64wasm: x86Sim's cold-block A64 interpreter (dynarmic fork backend/x64/a64_interp.cpp, unchanged) behind the
// a64wasm runtime ABI (src/abi.h). The same file is built natively (a64interp, the "existing emulation" baseline) and
// for wasm32-wasip1 (interp/build-wasm.sh), where the translated module calls it for blocks it has no code for.
#pragma once
#include <cstdint>

// Runs guest code from the pc in the CpuState at `state` until a branch (taken or not) or an instruction the
// interpreter does not run. Guest address g (top byte ignored) is at host/linear address g + delta and must lie in
// [lo, lo + size). Returns 0 if at least one instruction ran, 1 if the first one is unsupported (pc unchanged).
// wasm32 signature (export "run_block"): (i32 state, i64 delta, i64 lo, i64 size) -> i32
extern "C" int a64interp_run_block(uint8_t *state, uint64_t delta, uint64_t lo, uint64_t size);

// platform part: report a guest memory fault and exit (no unwinding through the interpreter)
[[noreturn]] void a64interp_fault(uint64_t addr);
