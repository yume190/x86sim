// a64wasm: ahead-of-time discovery and translation of guest blocks with dynarmic's A64 frontend.
// Each block is A64::Translate's IR::Block (one entry, ends at a branch), run through dynarmic's backend-independent
// passes. Discovery follows the IR's static successors; indirect targets are seeded from symbols, return addresses,
// code addresses materialized as constants and pointers into __TEXT found in the data segments.
#pragma once
#include <cstdint>
#include <map>
#include <memory>
#include <set>
#include <string>

#include "dynarmic/ir/basic_block.h"
#include "macho.h"

#include <functional>
#include <optional>
#include <vector>

namespace a64wasm {

struct Translation {
    std::map<uint64_t, std::unique_ptr<Dynarmic::IR::Block>> blocks;  // by guest pc
    std::map<std::string, size_t> seeds_by_kind;                       // how many start pcs each heuristic found
    size_t guest_instructions = 0;                                     // translated (counted per block)
    double translate_ms = 0;                                           // A64::Translate + passes
};

struct TranslateOptions {
    bool seed_symbols = true, seed_data_pointers = true, seed_constants = true;
    bool optimize = true;  // dynarmic's get/set elimination, constant propagation, dead code elimination
};

Translation translate_program(const MachO &m, const TranslateOptions &opt);

// guest pc of a location descriptor value as the IR carries it (PushRSB, terminals)
uint64_t pc_of_location(uint64_t unique_hash);

// One block from pc (dynarmic's A64::Translate + the backend-free passes)
std::unique_ptr<Dynarmic::IR::Block> translate_block(uint64_t pc, const std::function<std::optional<uint32_t>(uint64_t)> &read_code,
                                                     bool optimize);
// Statically known successors; call_targets optionally receives direct callees independently of into_calls.
void static_successors(const Dynarmic::IR::Block &block, std::vector<uint64_t> &out, bool into_calls = true,
                       std::vector<uint64_t> *call_targets = nullptr);

}  // namespace a64wasm
