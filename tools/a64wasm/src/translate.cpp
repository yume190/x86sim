// a64wasm: block discovery and translation (see translate.h).
#include "translate.h"

#include <chrono>
#include <cstring>
#include <deque>
#include <optional>

#include "dynarmic/frontend/A64/a64_location_descriptor.h"
#include "dynarmic/frontend/A64/translate/a64_translate.h"
#include "dynarmic/ir/microinstruction.h"
#include "dynarmic/ir/opcodes.h"
#include "dynarmic/ir/opt/passes.h"
#include "dynarmic/ir/terminal.h"

namespace a64wasm {

using namespace Dynarmic;

uint64_t pc_of_location(uint64_t unique_hash) {
    return A64::LocationDescriptor{IR::LocationDescriptor{unique_hash}}.PC();
}

namespace {

void terminal_successors(const IR::Terminal &t, std::vector<uint64_t> &out) {
    using namespace IR::Term;
    if (auto *l = boost::get<LinkBlock>(&t)) out.push_back(pc_of_location(l->next.Value()));
    else if (auto *f = boost::get<LinkBlockFast>(&t)) out.push_back(pc_of_location(f->next.Value()));
    else if (auto *i = boost::get<Interpret>(&t)) out.push_back(pc_of_location(i->next.Value()));
    else if (auto *c = boost::get<If>(&t)) { terminal_successors(c->then_, out); terminal_successors(c->else_, out); }
    else if (auto *b = boost::get<CheckBit>(&t)) { terminal_successors(b->then_, out); terminal_successors(b->else_, out); }
    else if (auto *h = boost::get<CheckHalt>(&t)) terminal_successors(h->else_, out);
}

}  // namespace

std::unique_ptr<IR::Block> translate_block(uint64_t pc, const std::function<std::optional<uint32_t>(uint64_t)> &read_code, bool optimize) {
    A64::TranslationOptions topts;
    topts.define_unpredictable_behaviour = true;
    topts.wall_clock_cntpct = true;
    topts.hook_hint_instructions = false;
    auto block = std::make_unique<IR::Block>(A64::Translate(A64::LocationDescriptor{pc, FP::FPCR{0}, false}, read_code, topts));
    // SHA256H/H2/SU0/SU1 become ordinary vector IR (dynarmic's own polyfill), so no backend needs them
    Optimization::PolyfillOptions poly;
    poly.sha256 = true;
    Optimization::PolyfillPass(*block, poly);
    if (optimize) {
        Optimization::A64GetSetElimination(*block);
        Optimization::DeadCodeElimination(*block);
        Optimization::ConstantPropagation(*block);
        Optimization::DeadCodeElimination(*block);
    }
    Optimization::IdentityRemovalPass(*block);
#ifndef NDEBUG
    Optimization::VerificationPass(*block);
#endif
    return block;
}

void static_successors(const IR::Block &block, std::vector<uint64_t> &out, bool into_calls,
                       std::vector<uint64_t> *call_targets) {
    bool call = false;
    for (const IR::Inst &inst : block) {
        switch (inst.GetOpcode()) {
        case IR::Opcode::PushRSB: out.push_back(pc_of_location(inst.GetArg(0).GetU64())); call = true; break;  // a call's return
        case IR::Opcode::A64SideExitIf: out.push_back(pc_of_location(inst.GetArg(1).GetU64())); break;
        case IR::Opcode::A64SideExitIfBit: out.push_back(pc_of_location(inst.GetArg(2).GetU64())); break;
        default: break;
        }
    }
    if (call && call_targets) terminal_successors(block.GetTerminal(), *call_targets);
    if (into_calls || !call) terminal_successors(block.GetTerminal(), out);  // a call block's terminal: the callee
}

Translation translate_program(const MachO &m, const TranslateOptions &opt) {
    Translation tr;
    std::deque<uint64_t> work;
    std::set<uint64_t> queued;
    auto in_text = [&](uint64_t a) { return a >= m.text_lo && a < m.text_hi && !(a & 3); };
    auto seed = [&](uint64_t pc, const char *kind) {
        if (!in_text(pc) || !queued.insert(pc).second) return;
        work.push_back(pc);
        tr.seeds_by_kind[kind]++;
    };
    seed(m.entry, "entry");
    if (opt.seed_symbols)
        for (auto &s : m.symbols) seed(s.addr, "symbol");
    if (opt.seed_data_pointers)  // function pointer tables, vtables, jump tables of absolute addresses
        for (auto &s : m.segments) {
            if (s.initprot & 4) continue;
            for (uint64_t off = 0; off + 8 <= s.bytes.size(); off += 8) {
                uint64_t v;
                std::memcpy(&v, &s.bytes[off], 8);
                seed(v, "data pointer");
            }
        }

    const auto read_code = [&](uint64_t pc) -> std::optional<uint32_t> {
        uint32_t w;
        if (!in_text(pc) || !m.read32(pc, w)) return std::nullopt;
        return w;
    };
    const auto t0 = std::chrono::steady_clock::now();
    while (!work.empty()) {
        const uint64_t pc = work.front();
        work.pop_front();
        auto block = translate_block(pc, read_code, opt.optimize);
        tr.guest_instructions += block->CycleCount();

        std::vector<uint64_t> next;
        static_successors(*block, next);
        for (auto n : next) seed(n, "branch target");
        for (const IR::Inst &inst : *block)  // ADR/ADRP+ADD of a code address (an indirect call or branch to come)
            if (inst.GetOpcode() == IR::Opcode::A64SetX && opt.seed_constants && inst.GetArg(1).IsImmediate())
                seed(inst.GetArg(1).GetImmediateAsU64(), "code constant");
        tr.blocks.emplace(pc, std::move(block));
    }
    tr.translate_ms = std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - t0).count();
    return tr;
}

}  // namespace a64wasm
