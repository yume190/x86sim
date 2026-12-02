// a64wasm: dynarmic IR -> WebAssembly backend. One WASM function per guest block; blocks link to each other with
// tail calls (return_call for direct successors, return_call_indirect through the pc lookup table for indirect
// branches and returns). Guest registers live in linear memory (abi.h); IR values in WASM locals.
#pragma once
#include <cstdint>
#include <map>
#include <string>
#include <unordered_map>
#include <vector>

#include "macho.h"
#include "translate.h"

namespace a64wasm {

enum class Mode {
    Aot,     // translated blocks only; an untranslated pc or unsupported IR is a runtime error
    Hybrid,  // translated blocks; misses and blocks with unsupported IR run in the A64 interpreter module
    Interp,  // no translated blocks: everything runs in the interpreter module (the "interpreter in WASM" baseline)
};

struct BackendOptions {
    Mode mode = Mode::Aot;
    bool checked_memory = true;  // bounds-check every guest access against the window (fault instead of aliasing)
    bool lazy_cache = false;     // browser only: fault absent file pages through a64.pagein before any access
    bool tail_calls = true;      // block linking; off: every block returns to the dispatcher loop
    bool count_blocks = false;   // CpuState.block_count += 1 per block entered
    size_t drop_every = 0;       // test of the hybrid path: every Nth translated block gets no WASM code (0: none)
    uint64_t stack_size = 8u << 20;
    std::vector<std::string> argv{"a.out"};
};

struct BackendStats {
    size_t blocks = 0, fallback_blocks = 0, dropped_blocks = 0, wasm_bytes = 0, code_bytes = 0;
    std::map<std::string, size_t> unsupported;  // IR opcode -> blocks that use it
    std::map<std::string, size_t> opcodes;      // IR opcode histogram of the translated blocks
    uint64_t window_lo = 0, window_size = 0;
    uint32_t guest_base = 0, rt_base = 0, memory_pages = 0;
    bool uses_hostcall = false;
    double emit_ms = 0;
};

std::vector<uint8_t> emit_module(const MachO &m, const Translation &t, const BackendOptions &opt, BackendStats &stats);

// Dynamic mode (a64sim): a module for a batch of blocks found while the program runs. It imports env.memory (memory64,
// guest address == linear address), env.table (funcref), env.table_base (i32: where its blocks go in the table) and
// a64.{die,svc,cntpct}; block i is table element table_base + i. Branches to blocks of this batch are direct tail
// calls; anything else goes through the pc hash table and back to the host when not translated. The wasm depends
// only on the guest code, so it can be cached and shared by every process.
struct DynModule {
    std::vector<uint8_t> wasm;
    std::vector<uint64_t> pcs;                                  // block i's guest pc
    std::vector<std::pair<uint64_t, std::string>> unsupported;  // blocks that stop the run: pc, IR opcode
};
// Only the first entry_blocks are table entries; appended leaf callees are emitted directly in their callers.
DynModule emit_dyn_module(const std::vector<std::pair<uint64_t, Dynarmic::IR::Block *>> &blocks, const BackendOptions &opt,
                          size_t entry_blocks);
// The module every batch imports "rt" (umulh, smulh, the divisions, bswap32/64) from: instantiate it once per store.
std::vector<uint8_t> emit_dyn_runtime();

// svc immediate the backend routes to the host interface import a64.hostcall(func = x16, state) (tools/mtlgpu)
constexpr uint32_t kHostcallSvc = 0x100;

}  // namespace a64wasm
