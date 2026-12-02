// a64wasm: dynarmic IR -> WebAssembly backend (see wasm_backend.h). Semantics of each IR opcode follow dynarmic's
// x64 backend (backend/x64/emit_x64*.cpp), which is the reference the frontend was written against.
#include "wasm_backend.h"

#include <algorithm>
#include <array>
#include <chrono>
#include <cmath>
#include <cstdlib>
#include <cstring>
#include <stdexcept>
#include <unordered_map>

#include "abi.h"
#include "dynarmic/frontend/A64/a64_location_descriptor.h"
#include "dynarmic/frontend/A64/a64_types.h"
#include "dynarmic/interface/A64/config.h"
#include "dynarmic/ir/cond.h"
#include "dynarmic/ir/microinstruction.h"
#include "dynarmic/ir/opcodes.h"
#include "dynarmic/ir/terminal.h"
#include "dynarmic/ir/value.h"
#include "wasm_writer.h"

namespace a64wasm {

using namespace Dynarmic;
using namespace a64wasm::wasm;
using Op = IR::Opcode;

namespace {

uint64_t align_up(uint64_t v, uint64_t a) { return (v + a - 1) & ~(a - 1); }

// Messages of die(msg, value): text, exit status
struct Msg { const char *text; int status; };
constexpr Msg kMsgs[] = {
    // statuses below 126: wasmtime reports a WASI exit status of 126 or more as a trap (its own status 1)
    {"a64wasm: guest memory fault at 0x", 120},
    {"a64wasm: no translation for pc 0x", 121},
    {"a64wasm: unsupported IR in the block at pc 0x", 122},
    {"a64wasm: unsupported svc #0x", 123},
    {"a64wasm: guest exception (brk/udf/undefined) at pc 0x", 124},
    {"a64wasm: the interpreter cannot run pc 0x", 125},
};
enum { kMsgFault, kMsgNoBlock, kMsgUnsupported, kMsgSvc, kMsgException, kMsgInterp };

struct Layout {
    uint32_t rt = 0, state = 0, scratch = 0, lookup = 0, msgs = 0, guest_base = 0, pages = 0;
    uint64_t lo = 0, size = 0, text_lo = 0, text_size = 0, stack_top = 0;
    bool m64 = false;  // dynamic mode: memory64, guest address == linear address, state at abi::dyn::kState
    uint32_t guest_offset() const { return m64 ? 0 : guest_base; }  // memarg offset of a guest access
};

// function indices of the module
struct Funcs {
    uint32_t fd_write = 0, proc_exit = 0, fd_read = 0, hostcall = ~0u, interp = ~0u;
    uint32_t die = 0, ga = 0, svc = 0, lookup = 0, umulh = 0, smulh = 0, udiv32 = 0, udiv64 = 0, sdiv32 = 0,
             sdiv64 = 0, bswap32 = 0, bswap64 = 0, miss = 0, run = 0, start = 0;
    uint32_t t_void = 0;
    uint32_t cntpct = ~0u;  // dynamic mode: host clock (CNTVCT_EL0)
    uint32_t pagein = ~0u;  // browser lazy cache: synchronously make [address, address + size) resident
    uint32_t vop = ~0u;     // dynamic mode: a64.vop(op, a, b) -> v128 (AES rounds; a64wasm_dyn.h)
    uint32_t crc32 = ~0u;   // dynamic mode: a64.crc32(op, crc, value) -> i32
    uint32_t fph = ~0u;     // dynamic mode: a64.fp(op, a, b, c) -> i64 (ARM soft-float; a64wasm_dyn.h)
    uint32_t fpv = ~0u;     // dynamic mode: a64.fpv(op, a, b, c) -> v128 (a64.fp on every lane)
    uint32_t vint = ~0u;    // dynamic mode: a64.vint(op, a, b) -> v128 (saturating integer NEON; a64wasm_dyn.h)
    std::unordered_map<uint64_t, uint32_t> block_func;  // guest pc -> function index (this module)
    std::unordered_map<uint64_t, IR::Block *> leaf_block;  // bounded private callees, emitted in their callers
    // (dynamic mode keeps no table indices of other modules: a batch's wasm depends only on its guest code, so one
    // compiled module serves every process and run; branches out of the batch go through lookup)
};

constexpr uint32_t kHelperCount = 15;  // die .. start

bool block_fusion_enabled(const BackendOptions &opt) {
    static const bool enabled = [] {
        const char *value = std::getenv("A64WASM_BLOCK_FUSION");
        return value && std::strcmp(value, "1") == 0;
    }();
    return opt.tail_calls && enabled;
}

struct FusionBlock { IR::Block *ir; size_t instructions; };
using FusionBlocks = std::unordered_map<uint64_t, FusionBlock>;

// Bound code duplication across both arms of every terminal, not just along one recursion path.
struct Fusion {
    static constexpr size_t kMaxExtraBlocks = 4, kMaxExtraIR = 192;
    const FusionBlocks &blocks;
    uint64_t entry;
    std::array<uint64_t, kMaxExtraBlocks + 1> path;
    size_t depth = 1, blocks_left = kMaxExtraBlocks, ir_left = kMaxExtraIR;
};

struct Emitter {
    const Layout &L;
    const Funcs &F;
    const BackendOptions &opt;
    Function &fn;
    Code &c;
    uint32_t nparams;
    std::unordered_map<const IR::Inst *, uint32_t> loc;
    uint32_t check_bit = ~0u, nzcv_tmp = ~0u;
    // Locals are reused: a value's local returns to the pool after its last use, an instruction's temporaries after
    // the instruction (a block of thousands of instructions would otherwise exceed the engines' local limit, 50000
    // in wasmtime). Every local is written before it is read, so reuse never needs zeroing.
    std::unordered_map<uint8_t, std::vector<uint32_t>> pool;      // ValType -> free locals
    std::vector<std::pair<ValType, uint32_t>> temps;               // this instruction's temporaries
    std::unordered_map<const IR::Inst *, size_t> uses_left;
    struct CheckedAddr { IR::Value value; uint32_t size; };
    std::vector<CheckedAddr> checked_addrs;
    Fusion *fusion = nullptr;
    uint32_t terminal_depth = 0;  // Wasm if labels between this terminal and the function-entry loop
    uint64_t block_pc = 0;
    uint64_t call_return_pc = 0, inline_return_pc = 0;

    Emitter(const Layout &l, const Funcs &f, const BackendOptions &o, Function &fn_, uint32_t np)
        : L(l), F(f), opt(o), fn(fn_), c(fn_.code), nparams(np) {}

    uint32_t fresh(ValType t) { fn.locals.push_back(t); return nparams + uint32_t(fn.locals.size()) - 1; }
    uint32_t take(ValType t) {
        auto &p = pool[t];
        if (p.empty()) return fresh(t);
        const uint32_t l = p.back();
        p.pop_back();
        return l;
    }
    uint32_t local(ValType t) { const uint32_t l = take(t); temps.push_back({t, l}); return l; }  // a temporary
    // one IR instruction, then its temporaries and its arguments' dead locals back to the pool
    void emit(IR::Inst *i) {
        inst(i);
        for (auto &[t, l] : temps) pool[t].push_back(l);
        temps.clear();
        // VectorTable emits nothing: VectorTableLookup reads its arguments later, so they stay live (never pooled)
        if (i->GetOpcode() == Op::VectorTable) return;
        for (size_t k = 0; k < i->NumArgs(); k++) {
            const IR::Value v = i->GetArg(k);
            if (v.IsImmediate()) continue;
            const IR::Inst *a = v.GetInst();
            auto it = uses_left.find(a);
            const size_t left = (it == uses_left.end() ? a->UseCount() : it->second) - 1;
            uses_left[a] = left;
            if (left == 0)
                if (auto l = loc.find(a); l != loc.end()) pool[vt(a->GetType())].push_back(l->second);
        }
    }

    static ValType vt(IR::Type t) {
        switch (t) {
        case IR::Type::U64: return I64;
        case IR::Type::U128: return V128;
        default: return I32;  // U1 U8 U16 U32 NZCV
        }
    }
    void push(const IR::Value &v) {
        if (v.IsImmediate()) {
            switch (v.GetType()) {
            case IR::Type::U1: c.i32c(v.GetU1()); return;
            case IR::Type::U8: c.i32c(v.GetU8()); return;
            case IR::Type::U16: c.i32c(v.GetU16()); return;
            case IR::Type::U32: c.i32c(int32_t(v.GetU32())); return;
            case IR::Type::U64: c.i64c(int64_t(v.GetU64())); return;
            default: throw std::runtime_error("unexpected immediate type");
            }
        }
        c.get(loc.at(v.GetInst()));
    }
    // value of an argument as a 64-bit WASM value (zero-extended)
    void push64(const IR::Value &v) {
        push(v);
        if (vt(v.GetType()) == I32) c.op(op::i64_extend_i32_u);
    }
    uint32_t result(IR::Inst *inst) {
        auto it = loc.find(inst);
        if (it != loc.end()) return it->second;
        return loc[inst] = take(vt(inst->GetType()));
    }
    // ---- state access (address 0 of the memory's index type, then the field as the memarg offset)
    void a0() { if (L.m64) c.i64c(0); else c.i32c(0); }
    void st_load32(uint32_t off) { a0(); c.i32_load(L.state + off); }
    void st_load64(uint32_t off) { a0(); c.i64_load(L.state + off); }
    void st_store64_imm(uint32_t off, uint64_t v) { a0(); c.i64c(int64_t(v)); c.i64_store(L.state + off); }

    // The frontend repeats address arithmetic for an LDR/STR pair. Only look through pure integer operations:
    // separate register reads or memory loads must keep their distinct SSA identities.
    static bool same_addr(const IR::Value &a, const IR::Value &b, unsigned depth = 4) {
        if (a.GetType() != b.GetType() || a.IsImmediate() != b.IsImmediate()) return false;
        if (a.IsImmediate()) return a.GetImmediateAsU64() == b.GetImmediateAsU64();
        const auto *x = a.GetInst(), *y = b.GetInst();
        if (x == y) return true;
        if (!depth || x->GetOpcode() != y->GetOpcode()) return false;
        switch (x->GetOpcode()) {
        case Op::Add64: case Op::And64: case Op::LogicalShiftLeft64: case Op::ZeroExtendWordToLong:
            for (size_t k = 0; k < x->NumArgs(); ++k)
                if (!same_addr(x->GetArg(k), y->GetArg(k), depth - 1)) return false;
            return true;
        default: return false;
        }
    }
    // ---- guest address -> linear address on the stack (i32, or i64 in dynamic mode); the access then uses the memarg
    // offset L.guest_offset()
    void guest_addr(const IR::Value &addr, uint32_t size) {
        // Reuse window proofs only when the linear address is the guest address. Relocated commpage accesses
        // must still run their address conversion on every use.
        const bool reusable = L.m64 && opt.checked_memory && abi::dyn::kCommpageAt == abi::dyn::kCommpage &&
                              !addr.IsImmediate();
        push(addr);
        c.i64c(int64_t(abi::kTbiMask));
        c.op(op::i64_and);
        if (reusable) {
            for (const auto &a : checked_addrs)
                if (a.size >= size && same_addr(a.value, addr)) return;
        }
        if (L.m64) {  // identity: only the window check
            if (!opt.checked_memory && !opt.lazy_cache) return;
            const uint32_t t = local(I64);
            c.tee(t);
            c.i64c(int64_t(abi::dyn::kWindowLo));
            c.op(op::i64_sub);
            c.i64c(int64_t(abi::dyn::kWindowHi - abi::dyn::kWindowLo - size));
            c.op(op::i64_gt_u);
            c.if_();
            if (abi::dyn::kCommpageAt != abi::dyn::kCommpage) {  // the commpage, moved into a smaller window
                c.get(t); c.i64c(int64_t(abi::dyn::kCommpage)); c.op(op::i64_sub);
                c.i64c(int64_t(abi::dyn::kCommpageSize - size)); c.op(op::i64_gt_u);
                c.if_();
                if (block_pc) st_store64_imm(abi::kPC, block_pc);
                c.i32c(kMsgFault); push(addr); c.call(F.die); c.unreachable(); c.end();
                c.get(t); c.i64c(int64_t(abi::dyn::kCommpage - abi::dyn::kCommpageAt)); c.op(op::i64_sub); c.set(t);
            } else {
                if (block_pc) st_store64_imm(abi::kPC, block_pc);
                c.i32c(kMsgFault);
                push(addr);
                c.call(F.die);
                c.unreachable();
            }
            c.end();
            if (opt.lazy_cache) {
                // One absent byte per guest 16 KiB page, in host-only memory below the guest window. Check both
                // ends: an unaligned SIMD access can straddle a page. Stores must fault in the original bytes too.
                constexpr uint32_t bitmap = 0x05000000;
                c.get(t); c.i64c(14); c.op(op::i64_shr_u); c.mem(op::i32_load8_u, 0, bitmap);
                c.get(t); c.i64c(size - 1); c.op(op::i64_add);
                c.i64c(14); c.op(op::i64_shr_u); c.mem(op::i32_load8_u, 0, bitmap);
                c.op(op::i32_or); c.if_();
                c.get(t); c.i32c(size); c.call(F.pagein);
                c.end();
            }
            c.get(t);
            if (reusable) checked_addrs.push_back({addr, size});
            return;
        }
        c.i64c(int64_t(L.lo));
        c.op(op::i64_sub);
        if (opt.checked_memory) {
            const uint32_t t = local(I64);
            c.tee(t);
            c.i64c(int64_t(L.size - size));
            c.op(op::i64_gt_u);
            c.if_();
            if (block_pc) st_store64_imm(abi::kPC, block_pc);
            c.i32c(kMsgFault);
            push(addr);
            c.call(F.die);
            c.end();
            c.get(t);
        }
        c.op(op::i32_wrap_i64);
    }

    // ---- conditions on the guest NZCV (state): pushes i32 0/1
    void cond(IR::Cond cnd) {
        const int cc = int(cnd);
        if (cc >= 14) { c.i32c(1); return; }  // AL, NV
        if (nzcv_tmp == ~0u) nzcv_tmp = fresh(I32);  // kept for the whole block (never pooled)
        st_load32(abi::kNZCV);
        c.set(nzcv_tmp);
        auto bit = [&](int b) { c.get(nzcv_tmp); c.i32c(b); c.op(op::i32_shr_u); };
        auto n_ne_v = [&]() { bit(31); bit(28); c.op(op::i32_xor); };
        switch (cc >> 1) {
        case 0: bit(30); break;  // EQ / NE
        case 1: bit(29); break;  // CS / CC
        case 2: bit(31); break;  // MI / PL
        case 3: bit(28); break;  // VS / VC
        case 4: bit(29); bit(30); c.i32c(-1); c.op(op::i32_xor); c.op(op::i32_and); break;  // HI / LS
        case 5: n_ne_v(); c.i32c(-1); c.op(op::i32_xor); break;                              // GE / LT
        case 6: bit(30); n_ne_v(); c.op(op::i32_or); c.i32c(-1); c.op(op::i32_xor); break;   // GT / LE
        }
        c.i32c(1);
        c.op(op::i32_and);
        if (cc & 1) { c.i32c(1); c.op(op::i32_xor); }
    }

    // NZCV word from a result (local r of width bits) and optional carry/overflow locals (i32 0/1, ~0u = 0)
    void pack_nzcv(uint32_t r, bool is64, uint32_t carry, uint32_t overflow) {
        c.get(r);
        if (is64) { c.i64c(63); c.op(op::i64_shr_u); c.op(op::i32_wrap_i64); } else { c.i32c(31); c.op(op::i32_shr_u); }
        c.i32c(31); c.op(op::i32_shl);
        c.get(r);
        c.op(is64 ? op::i64_eqz : op::i32_eqz);
        c.i32c(30); c.op(op::i32_shl);
        c.op(op::i32_or);
        if (carry != ~0u) { c.get(carry); c.i32c(29); c.op(op::i32_shl); c.op(op::i32_or); }
        if (overflow != ~0u) { c.get(overflow); c.i32c(28); c.op(op::i32_shl); c.op(op::i32_or); }
    }

    void addsub(IR::Inst *inst, bool is64, bool sub) {
        IR::Inst *carry_op = inst->GetAssociatedPseudoOperation(Op::GetCarryFromOp);
        IR::Inst *ovf_op = inst->GetAssociatedPseudoOperation(Op::GetOverflowFromOp);
        IR::Inst *nzcv_op = inst->GetAssociatedPseudoOperation(Op::GetNZCVFromOp);
        const ValType T = is64 ? I64 : I32;
        const uint32_t a = local(T), b = local(T), cin = local(I32), r = result(inst);
        push(inst->GetArg(0)); c.set(a);
        push(inst->GetArg(1));
        if (sub) { if (is64) { c.i64c(-1); c.op(op::i64_xor); } else { c.i32c(-1); c.op(op::i32_xor); } }
        c.set(b);
        push(inst->GetArg(2)); c.set(cin);
        uint32_t carry = ~0u, ovf = ~0u;
        if (is64) {
            c.get(a); c.get(b); c.op(op::i64_add); c.get(cin); c.op(op::i64_extend_i32_u); c.op(op::i64_add); c.set(r);
            if (carry_op || nzcv_op) {  // carry out: r < a, or r == a with carry in
                carry = carry_op ? result(carry_op) : local(I32);
                c.get(r); c.get(a); c.op(op::i64_lt_u);
                c.get(r); c.get(a); c.op(op::i64_eq); c.get(cin); c.op(op::i32_and);
                c.op(op::i32_or); c.set(carry);
            }
            if (ovf_op || nzcv_op) {
                ovf = ovf_op ? result(ovf_op) : local(I32);
                c.get(a); c.get(r); c.op(op::i64_xor); c.get(b); c.get(r); c.op(op::i64_xor); c.op(op::i64_and);
                c.i64c(63); c.op(op::i64_shr_u); c.op(op::i32_wrap_i64); c.set(ovf);
            }
        } else {
            const uint32_t wide = local(I64);
            c.get(a); c.op(op::i64_extend_i32_u); c.get(b); c.op(op::i64_extend_i32_u); c.op(op::i64_add);
            c.get(cin); c.op(op::i64_extend_i32_u); c.op(op::i64_add); c.tee(wide);
            c.op(op::i32_wrap_i64); c.set(r);
            if (carry_op || nzcv_op) {
                carry = carry_op ? result(carry_op) : local(I32);
                c.get(wide); c.i64c(32); c.op(op::i64_shr_u); c.op(op::i32_wrap_i64); c.set(carry);
            }
            if (ovf_op || nzcv_op) {
                ovf = ovf_op ? result(ovf_op) : local(I32);
                c.get(a); c.get(r); c.op(op::i32_xor); c.get(b); c.get(r); c.op(op::i32_xor); c.op(op::i32_and);
                c.i32c(31); c.op(op::i32_shr_u); c.set(ovf);
            }
        }
        if (nzcv_op) { pack_nzcv(r, is64, carry, ovf); c.set(result(nzcv_op)); }
    }

    // binary op with the logic-op flags (N, Z from the result; C = V = 0)
    void logic(IR::Inst *inst, bool is64, uint8_t o, bool invert_b) {
        const uint32_t r = result(inst);
        push(inst->GetArg(0));
        push(inst->GetArg(1));
        if (invert_b) { if (is64) { c.i64c(-1); c.op(op::i64_xor); } else { c.i32c(-1); c.op(op::i32_xor); } }
        c.op(o);
        c.set(r);
        if (IR::Inst *nz = inst->GetAssociatedPseudoOperation(Op::GetNZCVFromOp)) { pack_nzcv(r, is64, ~0u, ~0u); c.set(result(nz)); }
    }

    // shift by an amount of 0..255 (IR U8): amounts >= width give 0 (or the sign for ASR)
    void shift(IR::Inst *inst, bool is64, uint8_t o, bool arith) {
        if (inst->GetAssociatedPseudoOperation(Op::GetCarryFromOp)) throw std::runtime_error("shift carry-out (A32 only)");
        const uint32_t r = result(inst), w = is64 ? 64 : 32;
        const IR::Value amt = inst->GetArg(1);
        if (amt.IsImmediate()) {
            const uint32_t n = amt.GetU8();
            if (n >= w && !arith) { if (is64) c.i64c(0); else c.i32c(0); c.set(r); return; }
            push(inst->GetArg(0));
            if (is64) c.i64c(std::min(n, w - 1)); else c.i32c(int32_t(std::min(n, w - 1)));
            c.op(o);
            c.set(r);
            return;
        }
        const uint32_t n = local(I32);
        push(amt); c.set(n);
        push(inst->GetArg(0));
        c.get(n); c.i32c(int32_t(w - 1)); c.get(n); c.i32c(int32_t(w - 1)); c.op(op::i32_lt_u); c.select();  // min(n, w-1)
        if (is64) c.op(op::i64_extend_i32_u);
        c.op(o);
        if (!arith) {  // n >= w: 0
            if (is64) c.i64c(0); else c.i32c(0);
            c.get(n); c.i32c(int32_t(w)); c.op(op::i32_lt_u);
            c.select();
        }
        c.set(r);
    }

    void un32(IR::Inst *inst, auto body) { push(inst->GetArg(0)); body(); c.set(result(inst)); }

    // sized access at the address on the stack (from guest_addr): loads push the value zero-extended (i32 up to 4
    // bytes, i64 for 8, v128 for 16)
    void ld(uint32_t size) {
        const uint32_t o = L.guest_offset();
        switch (size) {
        case 1: c.mem(op::i32_load8_u, 0, o); break;
        case 2: c.mem(op::i32_load16_u, 0, o); break;
        case 4: c.mem(0x28, 0, o); break;
        case 8: c.mem(0x29, 0, o); break;
        case 16: c.byte(0xfd); c.uleb(0); c.uleb(0); c.uleb(o); break;
        }
    }
    void st(uint32_t size) {
        const uint32_t o = L.guest_offset();
        switch (size) {
        case 1: c.mem(op::i32_store8, 0, o); break;
        case 2: c.mem(op::i32_store16, 0, o); break;
        case 4: c.mem(0x36, 0, o); break;
        case 8: c.mem(0x37, 0, o); break;
        case 16: c.byte(0xfd); c.uleb(11); c.uleb(0); c.uleb(o); break;
        }
    }
    void load(IR::Inst *inst, uint32_t size) {
        guest_addr(inst->GetArg(1), size);
        ld(size);
        c.set(result(inst));
    }
    void store(IR::Inst *inst, uint32_t size) {
        guest_addr(inst->GetArg(1), size);
        push(inst->GetArg(2));
        st(size);
    }
    ValType addr_type() const { return L.m64 ? I64 : I32; }
    // 64-bit load/store of a 1/2/4/8-byte value at the address in local a (zero-extended)
    void ld64(uint32_t a, uint32_t size) {
        c.get(a);
        const uint32_t o = L.guest_offset();
        switch (size) {
        case 1: c.mem(op::i64_load8_u, 0, o); break;
        case 2: c.mem(op::i64_load16_u, 0, o); break;
        case 4: c.mem(op::i64_load32_u, 2, o); break;
        default: c.mem(0x29, 3, o); break;
        }
    }
    void st64(uint32_t a, uint32_t v, uint32_t size) {
        c.get(a); c.get(v);
        const uint32_t o = L.guest_offset();
        switch (size) {
        case 1: c.mem(op::i64_store8, 0, o); break;
        case 2: c.mem(op::i64_store16, 0, o); break;
        case 4: c.mem(op::i64_store32, 2, o); break;
        default: c.mem(0x37, 3, o); break;
        }
    }
    void sext(uint32_t size) {  // i64 on the stack, sign-extended from size bytes
        if (size == 1) c.op(op::i64_extend8_s);
        else if (size == 2) c.op(op::i64_extend16_s);
        else if (size == 4) c.op(op::i64_extend32_s);
    }
    // LSE: (vaddr, operand, op << 4 | log2 size) -> old value zero-extended. op: 0 ADD 1 CLR 2 EOR 3 SET 4 SMAX
    // 5 SMIN 6 UMAX 7 UMIN 8 SWP. One guest thread: a plain read-modify-write is atomic.
    void atomic_rmw(IR::Inst *i) {
        const uint32_t imm = i->GetArg(2).GetU8(), aop = imm >> 4, size = 1u << (imm & 0xf);
        const uint32_t a = local(addr_type()), v = local(I64), old = result(i), nv = local(I64);
        guest_addr(i->GetArg(0), size); c.set(a);
        push64(i->GetArg(1)); c.set(v);
        ld64(a, size); c.set(old);
        auto ext = [&](uint32_t l, bool s) { c.get(l); if (s) sext(size); };
        switch (aop) {
        case 0: c.get(old); c.get(v); c.op(op::i64_add); break;
        case 1: c.get(old); c.get(v); c.i64c(-1); c.op(op::i64_xor); c.op(op::i64_and); break;
        case 2: c.get(old); c.get(v); c.op(op::i64_xor); break;
        case 3: c.get(old); c.get(v); c.op(op::i64_or); break;
        case 4: case 5: case 6: case 7: {
            const bool s = aop == 4 || aop == 5;
            ext(old, s); ext(v, s); ext(old, s); ext(v, s);
            c.op(aop == 4 ? op::i64_gt_s : aop == 5 ? op::i64_lt_s : aop == 6 ? op::i64_gt_u : op::i64_lt_u);
            c.select();  // old if old > v (max) / old < v (min), else v
            break;
        }
        case 8: c.get(v); break;
        default: throw std::runtime_error("AtomicRMW op");
        }
        c.set(nv);
        st64(a, nv, size);
    }
    // (vaddr, expected, desired, log2 size) -> old value zero-extended
    void atomic_cas(IR::Inst *i) {
        const uint32_t size = 1u << i->GetArg(3).GetU8();
        const uint32_t a = local(addr_type()), d = local(I64), old = result(i);
        guest_addr(i->GetArg(0), size); c.set(a);
        push64(i->GetArg(2)); c.set(d);
        ld64(a, size); c.set(old);
        c.get(old); push64(i->GetArg(1));
        if (size < 8) { c.i64c(int64_t((1ull << (8 * size)) - 1)); c.op(op::i64_and); }
        c.op(op::i64_eq);
        c.if_();
        st64(a, d, size);
        c.end();
    }
    void atomic_cas128(IR::Inst *i) {  // CASP (64-bit pair): one guest thread, so a compare and a conditional store
        const uint32_t a = local(addr_type()), old = result(i);
        guest_addr(i->GetArg(0), 16); c.set(a);
        c.get(a); ld(16); c.set(old);
        c.get(old); push(i->GetArg(1)); c.simd(214); c.simd(195);  // i64x2.eq, all_true
        c.if_();
        c.get(a); push(i->GetArg(2)); st(16);
        c.end();
    }
    void monitor_set(const IR::Value &addr) { a0(); push(addr); c.i64_store(L.state + abi::kMonitor); }
    void monitor_clear() { a0(); c.i64c(-1); c.i64_store(L.state + abi::kMonitor); }

    // ---- one IR instruction; throws on an opcode this backend does not implement
    void inst(IR::Inst *i) {
        const Op o = i->GetOpcode();
        auto A = [&](size_t k) { return i->GetArg(k); };
        auto bin = [&](uint8_t wop) { push(A(0)); push(A(1)); c.op(wop); c.set(result(i)); };
        auto call2 = [&](uint32_t f) { push(A(0)); push(A(1)); c.call(f); c.set(result(i)); };
        auto sel = [&](uint8_t cmp) { push(A(0)); push(A(1)); push(A(0)); push(A(1)); c.op(cmp); c.select(); c.set(result(i)); };
        switch (o) {
        case Op::PushRSB: call_return_pc = pc_of_location(A(0).GetU64()); return;
        case Op::Void: case Op::Identity: case Op::A64DataMemoryBarrier:
        case Op::A64DataSynchronizationBarrier: case Op::A64InstructionSynchronizationBarrier:
        case Op::A64InstructionCacheOperationRaised:
        case Op::GetCarryFromOp: case Op::GetOverflowFromOp: case Op::GetNZCVFromOp:  // emitted with their op
            return;
        // ---- context
        case Op::A64GetW: a0(); c.i32_load(L.state + 8 * uint32_t(A(0).GetA64RegRef())); c.set(result(i)); return;
        case Op::A64GetX: a0(); c.i64_load(L.state + 8 * uint32_t(A(0).GetA64RegRef())); c.set(result(i)); return;
        case Op::A64GetSP: st_load64(abi::kSP); c.set(result(i)); return;
        case Op::A64SetW: a0(); push(A(1)); c.op(op::i64_extend_i32_u); c.i64_store(L.state + 8 * uint32_t(A(0).GetA64RegRef())); return;
        case Op::A64SetX: a0(); push(A(1)); c.i64_store(L.state + 8 * uint32_t(A(0).GetA64RegRef())); return;
        case Op::A64SetSP: a0(); push(A(0)); c.i64_store(L.state + abi::kSP); return;
        case Op::A64SetPC: a0(); push(A(0)); c.i64_store(L.state + abi::kPC); return;
        case Op::A64GetNZCVRaw: st_load32(abi::kNZCV); c.set(result(i)); return;
        case Op::A64SetNZCVRaw: a0(); push(A(0)); c.i32c(int32_t(0xf0000000u)); c.op(op::i32_and); c.i32_store(L.state + abi::kNZCV); return;
        case Op::A64SetNZCV: a0(); push(A(0)); c.i32_store(L.state + abi::kNZCV); return;
        case Op::A64GetCFlag: st_load32(abi::kNZCV); c.i32c(29); c.op(op::i32_shr_u); c.i32c(1); c.op(op::i32_and); c.set(result(i)); return;
        case Op::A64SetCheckBit: if (check_bit == ~0u) check_bit = fresh(I32); push(A(0)); c.set(check_bit); return;
        case Op::A64GetS: case Op::A64GetD: case Op::A64GetQ: {
            a0();
            const uint32_t off = L.state + abi::kQ + 16 * uint32_t(A(0).GetA64VecRef());
            if (o == Op::A64GetS) { c.simd(92); c.uleb(2); c.uleb(off); }       // v128.load32_zero
            else if (o == Op::A64GetD) { c.simd(93); c.uleb(3); c.uleb(off); }  // v128.load64_zero
            else c.v128_load(off);
            c.set(result(i));
            return;
        }
        case Op::A64SetS: case Op::A64SetD: case Op::A64SetQ:  // S/D writes clear the rest of the register
            a0(); push(A(1));
            if (o != Op::A64SetQ) { c.v128c(o == Op::A64SetS ? 0xffffffffull : ~0ull, 0); c.simd(78); }
            c.v128_store(L.state + abi::kQ + 16 * uint32_t(A(0).GetA64VecRef()));
            return;
        case Op::A64GetFPCR: st_load32(abi::kFPCR); c.set(result(i)); return;
        case Op::A64SetFPCR: a0(); push(A(0)); c.i32_store(L.state + abi::kFPCR); return;
        case Op::A64GetFPSR: st_load32(abi::kFPSR); c.set(result(i)); return;
        case Op::A64SetFPSR: a0(); push(A(0)); c.i32_store(L.state + abi::kFPSR); return;
        case Op::A64GetTPIDR: st_load64(abi::kTPIDR); c.set(result(i)); return;
        case Op::A64SetTPIDR: a0(); push(A(0)); c.i64_store(L.state + abi::kTPIDR); return;
        case Op::A64GetTPIDRRO: st_load64(abi::kTPIDRRO); c.set(result(i)); return;
        case Op::A64GetCNTFRQ: c.i32c(24000000); c.set(result(i)); return;  // Apple's 24 MHz timebase
        case Op::A64GetCTR: c.i32c(int32_t(0x8444c004u)); c.set(result(i)); return;  // 64-byte lines
        case Op::A64GetDCZID: c.i32c(0x10); c.set(result(i)); return;  // DZP=1: DC ZVA prohibited
        case Op::A64GetCNTPCT:
            if (F.cntpct == ~0u) throw std::runtime_error("A64GetCNTPCT (no host clock in this mode)");
            c.call(F.cntpct); c.set(result(i)); return;
        case Op::A64AtomicRMW: atomic_rmw(i); return;
        case Op::A64AtomicCAS128: atomic_cas128(i); return;
        case Op::A64DataCacheOperationRaised: {  // linear memory has no caches; DC ZVA is prohibited (DCZID.DZP above)
            if (A(1).GetU64() != uint64_t(A64::DataCacheOperation::ZeroByVA)) return;
            c.i32c(kMsgException); c.i64c(int64_t(A64::LocationDescriptor{IR::LocationDescriptor{A(0).GetU64()}}.PC())); c.call(F.die);
            return;
        }
        case Op::SM4AccessSubstitutionBox:  // a64.vop 7: the S-box on every byte of a splat
            if (F.vop == ~0u) throw std::runtime_error(IR::GetNameOf(o));
            c.i32c(7); push(A(0)); c.simd(15); c.v128c(0, 0); c.call(F.vop); c.simd_lane(22, 0); c.set(result(i));
            return;
        case Op::A64AtomicCAS: atomic_cas(i); return;
        case Op::AESDecryptSingleRound: case Op::AESEncryptSingleRound: case Op::AESInverseMixColumns: case Op::AESMixColumns: {
            if (F.vop == ~0u) throw std::runtime_error(IR::GetNameOf(o));
            const int k = o == Op::AESDecryptSingleRound ? 0 : o == Op::AESEncryptSingleRound ? 1 : o == Op::AESInverseMixColumns ? 2 : 3;
            c.i32c(k); push(A(0)); c.v128c(0, 0); c.call(F.vop); c.set(result(i));
            return;
        }
        case Op::VectorPolynomialMultiplyLong64: case Op::VectorPolynomialMultiply8: case Op::VectorPolynomialMultiplyLong8: {
            if (F.vop == ~0u) throw std::runtime_error(IR::GetNameOf(o));
            c.i32c(o == Op::VectorPolynomialMultiplyLong64 ? 4 : o == Op::VectorPolynomialMultiply8 ? 5 : 6);
            push(A(0)); push(A(1)); c.call(F.vop); c.set(result(i));
            return;
        }
        case Op::CRC32ISO8: case Op::CRC32ISO16: case Op::CRC32ISO32: case Op::CRC32ISO64:
        case Op::CRC32Castagnoli8: case Op::CRC32Castagnoli16: case Op::CRC32Castagnoli32: case Op::CRC32Castagnoli64: {
            if (F.crc32 == ~0u) throw std::runtime_error(IR::GetNameOf(o));
            static const std::unordered_map<Op, int> k{{Op::CRC32ISO8, 0}, {Op::CRC32ISO16, 1}, {Op::CRC32ISO32, 2}, {Op::CRC32ISO64, 3},
                {Op::CRC32Castagnoli8, 4}, {Op::CRC32Castagnoli16, 5}, {Op::CRC32Castagnoli32, 6}, {Op::CRC32Castagnoli64, 7}};
            c.i32c(k.at(o)); push(A(0)); push64(A(1)); c.call(F.crc32); c.set(result(i));
            return;
        }
        case Op::A64CallSupervisor: push(A(0)); c.call(F.svc); return;
        case Op::A64ExceptionRaised: c.i32c(kMsgException); push(A(0)); c.call(F.die); return;
        // ---- memory
        case Op::A64ReadMemory8: load(i, 1); return;
        case Op::A64ReadMemory16: load(i, 2); return;
        case Op::A64ReadMemory32: load(i, 4); return;
        case Op::A64ReadMemory64: load(i, 8); return;
        case Op::A64ReadMemory128: load(i, 16); return;
        case Op::A64WriteMemory8: store(i, 1); return;
        case Op::A64WriteMemory16: store(i, 2); return;
        case Op::A64WriteMemory32: store(i, 4); return;
        case Op::A64WriteMemory64: store(i, 8); return;
        case Op::A64WriteMemory128: store(i, 16); return;
        case Op::A64ExclusiveReadMemory8: case Op::A64ExclusiveReadMemory16: case Op::A64ExclusiveReadMemory32:
        case Op::A64ExclusiveReadMemory64: case Op::A64ExclusiveReadMemory128: {
            // one guest thread per module: the monitor is the marked address
            static const std::unordered_map<Op, uint32_t> sz{{Op::A64ExclusiveReadMemory8, 1}, {Op::A64ExclusiveReadMemory16, 2},
                {Op::A64ExclusiveReadMemory32, 4}, {Op::A64ExclusiveReadMemory64, 8}, {Op::A64ExclusiveReadMemory128, 16}};
            monitor_set(A(1));
            load(i, sz.at(o));
            return;
        }
        case Op::A64ExclusiveWriteMemory8: case Op::A64ExclusiveWriteMemory16: case Op::A64ExclusiveWriteMemory32:
        case Op::A64ExclusiveWriteMemory64: case Op::A64ExclusiveWriteMemory128: {
            static const std::unordered_map<Op, uint32_t> sz{{Op::A64ExclusiveWriteMemory8, 1}, {Op::A64ExclusiveWriteMemory16, 2},
                {Op::A64ExclusiveWriteMemory32, 4}, {Op::A64ExclusiveWriteMemory64, 8}, {Op::A64ExclusiveWriteMemory128, 16}};
            const uint32_t r = result(i);
            c.i32c(1); c.set(r);
            a0(); c.i64_load(L.state + abi::kMonitor); push(A(1)); c.op(op::i64_eq);
            c.if_();
            const size_t checked = checked_addrs.size();
            store(i, sz.at(o));
            checked_addrs.resize(checked);  // This conditional store cannot establish a dominating check.
            c.i32c(0); c.set(r);
            c.end();
            monitor_clear();
            return;
        }
        case Op::A64ClearExclusive: monitor_clear(); return;
        // ---- calculations
        case Op::Pack2x32To1x64:
            push64(A(0)); push64(A(1)); c.i64c(32); c.op(op::i64_shl); c.op(op::i64_or); c.set(result(i)); return;
        case Op::Pack2x64To1x128:
            c.v128c(0, 0); push(A(0)); c.simd_lane(30, 0); push(A(1)); c.simd_lane(30, 1); c.set(result(i)); return;
        case Op::LeastSignificantWord: un32(i, [&] { c.op(op::i32_wrap_i64); }); return;
        case Op::LeastSignificantHalf: un32(i, [&] { c.i32c(0xffff); c.op(op::i32_and); }); return;
        case Op::LeastSignificantByte: un32(i, [&] { c.i32c(0xff); c.op(op::i32_and); }); return;
        case Op::MostSignificantWord:
            if (i->GetAssociatedPseudoOperation(Op::GetCarryFromOp)) throw std::runtime_error("MostSignificantWord carry");
            un32(i, [&] { c.i64c(32); c.op(op::i64_shr_u); c.op(op::i32_wrap_i64); }); return;
        case Op::MostSignificantBit: un32(i, [&] { c.i32c(31); c.op(op::i32_shr_u); }); return;
        case Op::IsZero32: un32(i, [&] { c.op(op::i32_eqz); }); return;
        case Op::IsZero64: un32(i, [&] { c.op(op::i64_eqz); }); return;
        case Op::TestBit:
            push(A(0)); push64(A(1)); c.op(op::i64_shr_u); c.i64c(1); c.op(op::i64_and); c.op(op::i32_wrap_i64); c.set(result(i)); return;
        case Op::ConditionalSelect32: case Op::ConditionalSelect64: case Op::ConditionalSelectNZCV:
            push(A(1)); push(A(2)); cond(A(0).GetCond()); c.select(); c.set(result(i)); return;
        case Op::LogicalShiftLeft32: shift(i, false, op::i32_shl, false); return;
        case Op::LogicalShiftLeft64: shift(i, true, op::i64_shl, false); return;
        case Op::LogicalShiftRight32: shift(i, false, op::i32_shr_u, false); return;
        case Op::LogicalShiftRight64: shift(i, true, op::i64_shr_u, false); return;
        case Op::ArithmeticShiftRight32: shift(i, false, op::i32_shr_s, true); return;
        case Op::ArithmeticShiftRight64: shift(i, true, op::i64_shr_s, true); return;
        case Op::RotateRight32:
            if (i->GetAssociatedPseudoOperation(Op::GetCarryFromOp)) throw std::runtime_error("rotate carry-out (A32 only)");
            push(A(0)); push(A(1)); c.op(op::i32_rotr); c.set(result(i)); return;
        case Op::RotateRight64: push(A(0)); push64(A(1)); c.op(op::i64_rotr); c.set(result(i)); return;
        // masked shifts: WASM shifts already take the amount modulo the width
        case Op::LogicalShiftLeftMasked32: bin(op::i32_shl); return;
        case Op::LogicalShiftLeftMasked64: bin(op::i64_shl); return;
        case Op::LogicalShiftRightMasked32: bin(op::i32_shr_u); return;
        case Op::LogicalShiftRightMasked64: bin(op::i64_shr_u); return;
        case Op::ArithmeticShiftRightMasked32: bin(op::i32_shr_s); return;
        case Op::ArithmeticShiftRightMasked64: bin(op::i64_shr_s); return;
        case Op::RotateRightMasked32: bin(op::i32_rotr); return;
        case Op::RotateRightMasked64: bin(op::i64_rotr); return;
        case Op::Add32: addsub(i, false, false); return;
        case Op::Add64: addsub(i, true, false); return;
        case Op::Sub32: addsub(i, false, true); return;
        case Op::Sub64: addsub(i, true, true); return;
        case Op::Mul32: bin(op::i32_mul); return;
        case Op::Mul64: bin(op::i64_mul); return;
        case Op::UnsignedMultiplyHigh64: call2(F.umulh); return;
        case Op::SignedMultiplyHigh64: call2(F.smulh); return;
        case Op::UnsignedDiv32: call2(F.udiv32); return;
        case Op::UnsignedDiv64: call2(F.udiv64); return;
        case Op::SignedDiv32: call2(F.sdiv32); return;
        case Op::SignedDiv64: call2(F.sdiv64); return;
        case Op::And32: logic(i, false, op::i32_and, false); return;
        case Op::And64: logic(i, true, op::i64_and, false); return;
        case Op::AndNot32: logic(i, false, op::i32_and, true); return;
        case Op::AndNot64: logic(i, true, op::i64_and, true); return;
        case Op::Eor32: logic(i, false, op::i32_xor, false); return;
        case Op::Eor64: logic(i, true, op::i64_xor, false); return;
        case Op::Or32: logic(i, false, op::i32_or, false); return;
        case Op::Or64: logic(i, true, op::i64_or, false); return;
        case Op::Not32: case Op::Not64: {
            const bool is64 = o == Op::Not64;
            const uint32_t r = result(i);
            push(A(0));
            if (is64) { c.i64c(-1); c.op(op::i64_xor); } else { c.i32c(-1); c.op(op::i32_xor); }
            c.set(r);
            if (IR::Inst *nz = i->GetAssociatedPseudoOperation(Op::GetNZCVFromOp)) { pack_nzcv(r, is64, ~0u, ~0u); c.set(result(nz)); }
            return;
        }
        case Op::SignExtendByteToWord: un32(i, [&] { c.op(op::i32_extend8_s); }); return;
        case Op::SignExtendHalfToWord: un32(i, [&] { c.op(op::i32_extend16_s); }); return;
        case Op::SignExtendByteToLong: un32(i, [&] { c.op(op::i64_extend_i32_u); c.op(op::i64_extend8_s); }); return;
        case Op::SignExtendHalfToLong: un32(i, [&] { c.op(op::i64_extend_i32_u); c.op(op::i64_extend16_s); }); return;
        case Op::SignExtendWordToLong: un32(i, [&] { c.op(op::i64_extend_i32_s); }); return;
        // U8/U16 values are kept zero-extended in their i32 locals
        case Op::ZeroExtendByteToWord: case Op::ZeroExtendHalfToWord: un32(i, [] {}); return;
        case Op::ZeroExtendByteToLong: case Op::ZeroExtendHalfToLong: case Op::ZeroExtendWordToLong:
            un32(i, [&] { c.op(op::i64_extend_i32_u); }); return;
        case Op::ZeroExtendLongToQuad: c.v128c(0, 0); push(A(0)); c.simd_lane(30, 0); c.set(result(i)); return;
        case Op::ByteReverseWord: push(A(0)); c.call(F.bswap32); c.set(result(i)); return;
        case Op::ByteReverseDual: push(A(0)); c.call(F.bswap64); c.set(result(i)); return;
        case Op::ByteReverseHalf:
            push(A(0)); c.i32c(8); c.op(op::i32_shl); c.i32c(0xff00); c.op(op::i32_and);
            push(A(0)); c.i32c(8); c.op(op::i32_shr_u); c.i32c(0xff); c.op(op::i32_and); c.op(op::i32_or);
            c.set(result(i)); return;
        case Op::CountLeadingZeros32: un32(i, [&] { c.op(op::i32_clz); }); return;
        case Op::CountLeadingZeros64: un32(i, [&] { c.op(op::i64_clz); }); return;
        case Op::ExtractRegister32: case Op::ExtractRegister64: {
            const bool is64 = o == Op::ExtractRegister64;
            const uint32_t lsb = A(2).GetU8(), w = is64 ? 64 : 32;
            push(A(0));
            if (lsb) {
                if (is64) { c.i64c(lsb); c.op(op::i64_shr_u); push(A(1)); c.i64c(w - lsb); c.op(op::i64_shl); c.op(op::i64_or); }
                else { c.i32c(lsb); c.op(op::i32_shr_u); push(A(1)); c.i32c(w - lsb); c.op(op::i32_shl); c.op(op::i32_or); }
            }
            c.set(result(i));
            return;
        }
        case Op::ReplicateBit32:
            c.i32c(0); push(A(0)); push(A(1)); c.op(op::i32_shr_u); c.i32c(1); c.op(op::i32_and); c.op(op::i32_sub); c.set(result(i)); return;
        case Op::ReplicateBit64:
            c.i64c(0); push(A(0)); push64(A(1)); c.op(op::i64_shr_u); c.i64c(1); c.op(op::i64_and); c.op(op::i64_sub); c.set(result(i)); return;
        case Op::MaxSigned32: sel(op::i32_gt_s); return;
        case Op::MaxSigned64: sel(op::i64_gt_s); return;
        case Op::MaxUnsigned32: sel(op::i32_gt_u); return;
        case Op::MaxUnsigned64: sel(op::i64_gt_u); return;
        case Op::MinSigned32: sel(op::i32_lt_s); return;
        case Op::MinSigned64: sel(op::i64_lt_s); return;
        case Op::MinUnsigned32: sel(op::i32_lt_u); return;
        case Op::MinUnsigned64: sel(op::i64_lt_u); return;
        case Op::GetCFlagFromNZCV: un32(i, [&] { c.i32c(29); c.op(op::i32_shr_u); c.i32c(1); c.op(op::i32_and); }); return;
        case Op::NZCVFromPackedFlags: un32(i, [&] { c.i32c(int32_t(0xf0000000u)); c.op(op::i32_and); }); return;
        // ---- the few vector operations integer code needs (register moves, lane access)
        case Op::ZeroVector: c.v128c(0, 0); c.set(result(i)); return;
        case Op::VectorZeroUpper: push(A(0)); c.v128c(~0ull, 0); c.simd(78); c.set(result(i)); return;
        case Op::VectorGetElement8: push(A(0)); c.simd_lane(22, A(1).GetU8()); c.set(result(i)); return;
        case Op::VectorGetElement16: push(A(0)); c.simd_lane(25, A(1).GetU8()); c.set(result(i)); return;
        case Op::VectorGetElement32: push(A(0)); c.simd_lane(27, A(1).GetU8()); c.set(result(i)); return;
        case Op::VectorGetElement64: push(A(0)); c.simd_lane(29, A(1).GetU8()); c.set(result(i)); return;
        case Op::VectorSetElement8: push(A(0)); push(A(2)); c.simd_lane(23, A(1).GetU8()); c.set(result(i)); return;
        case Op::VectorSetElement16: push(A(0)); push(A(2)); c.simd_lane(26, A(1).GetU8()); c.set(result(i)); return;
        case Op::VectorSetElement32: push(A(0)); push(A(2)); c.simd_lane(28, A(1).GetU8()); c.set(result(i)); return;
        case Op::VectorSetElement64: push(A(0)); push(A(2)); c.simd_lane(30, A(1).GetU8()); c.set(result(i)); return;
        default:
            if (fp(i) || vector(i) || fpvector(i) || scalar_sat(i)) return;
            throw std::runtime_error(IR::GetNameOf(o));
        }
    }

    // ---- scalar floating point. IR values are bit patterns (U16/U32/U64). WASM's f32/f64 arithmetic is IEEE 754
    // with round-to-nearest-even, which is ARM's with FPCR = 0 (Darwin's default) except for NaN payloads (ARM
    // propagates the first NaN operand; WASM may return any quiet NaN). The rest goes to a64.fp.
    void freint(bool d) { c.op(d ? 0xbf : 0xbe); }   // bits -> float
    void fbits(bool d) { c.op(d ? 0xbd : 0xbc); }    // float -> bits
    void fhost(IR::Inst *i, uint32_t kind, int from, int to, uint32_t extra, int nargs) {
        if (F.fph == ~0u) throw std::runtime_error(IR::GetNameOf(i->GetOpcode()));
        c.i32c(int32_t(kind | uint32_t(from) << 8 | uint32_t(to) << 10 | extra));
        for (int k = 0; k < 3; k++) {
            if (k < nargs) push64(i->GetArg(k)); else c.i64c(0);
        }
        c.call(F.fph);
        if (to < 2) c.op(op::i32_wrap_i64);
        c.set(result(i));
    }
    bool fp(IR::Inst *i) {
        const std::string n = IR::GetNameOf(i->GetOpcode());
        if (n.rfind("FP", 0) != 0 || n.rfind("FPVector", 0) == 0) return false;
        auto A = [&](size_t k) { return i->GetArg(k); };
        auto ends = [&](const char *s) { const size_t l = strlen(s); return n.size() >= l && n.compare(n.size() - l, l, s) == 0; };
        const int sz = ends("16") ? 0 : ends("32") ? 1 : ends("64") ? 2 : -1;  // operand size of the plain ops
        const bool d = sz == 2;
        auto base = [&](const char *b) { return n.rfind(b, 0) == 0 && n.size() == strlen(b) + 2; };
        auto ld = [&](size_t k) { push(A(k)); freint(d); };
        auto done = [&] { fbits(d); c.set(result(i)); return true; };
        if (base("FPAbs") || base("FPNeg")) {  // sign bit only (also half precision)
            const uint64_t sign = 1ull << ((16 << sz) - 1);
            push(A(0));
            if (d) c.i64c(base("FPAbs") ? int64_t(~sign) : int64_t(sign)); else c.i32c(int32_t(base("FPAbs") ? ~sign : sign));
            c.op(base("FPAbs") ? (d ? op::i64_and : op::i32_and) : (d ? op::i64_xor : op::i32_xor));
            c.set(result(i));
            return true;
        }
        if (sz == 0) {
            static const std::pair<const char *, uint32_t> half[] = {
                {"FPAdd", 12}, {"FPSub", 13}, {"FPMul", 14}, {"FPDiv", 15},
                {"FPMin", 17}, {"FPMax", 18}, {"FPMinNumeric", 19}, {"FPMaxNumeric", 20},
                {"FPMulX", 21}, {"FPEqual", 11}, {"FPGreater", 22}, {"FPGreaterEqual", 23}};
            for (const auto &[name, kind] : half)
                if (base(name)) { fhost(i, kind, 0, 0, 0, 2); return true; }
            if (base("FPSqrt")) { fhost(i, 16, 0, 0, 0, 1); return true; }
        }
        static const std::pair<const char *, std::array<uint8_t, 2>> bin[] = {
            {"FPAdd", {0x92, 0xa0}}, {"FPSub", {0x93, 0xa1}}, {"FPMul", {0x94, 0xa2}}, {"FPDiv", {0x95, 0xa3}},
            {"FPMin", {0x96, 0xa4}}, {"FPMax", {0x97, 0xa5}}};
        for (auto &[b, ops] : bin)
            if (sz > 0 && base(b)) { ld(0); ld(1); c.op(ops[d]); return done(); }
        if (sz > 0 && base("FPSqrt")) { ld(0); c.op(d ? 0x9f : 0x91); return done(); }
        if (sz > 0 && (base("FPMinNumeric") || base("FPMaxNumeric"))) {  // a NaN operand yields the other one
            const bool mx = base("FPMaxNumeric");
            const ValType T = d ? F64 : F32;
            const uint32_t a = local(T), b = local(T), t = local(T);
            ld(0); c.set(a); ld(1); c.set(b);
            // t = isnan(b) ? a : min/max(a, b)
            c.get(a);
            c.get(a); c.get(b); c.op(mx ? (d ? 0xa5 : 0x97) : (d ? 0xa4 : 0x96));
            c.get(b); c.get(b); c.op(d ? 0x62 : 0x5c);  // b != b
            c.select(); c.set(t);
            // isnan(a) ? b : t
            c.get(b); c.get(t);
            c.get(a); c.get(a); c.op(d ? 0x62 : 0x5c);
            c.select();
            return done();
        }
        if (sz > 0 && base("FPMulX")) {  // as FMUL, except 0 x inf (a NaN product of two numbers) = 2 with the sign a^b
            const ValType T = d ? F64 : F32;
            const uint32_t a = local(T), b = local(T), r = local(T);
            ld(0); c.set(a); ld(1); c.set(b);
            c.get(a); c.get(b); c.op(d ? 0xa2 : 0x94); c.set(r);
            if (d) c.f64c(2.0); else c.f32c(2.0f);
            push(A(0)); push(A(1)); c.op(d ? op::i64_xor : op::i32_xor); freint(d);
            c.op(d ? 0xa6 : 0x98);  // copysign
            c.get(r);
            c.get(r); c.get(r); c.op(d ? 0x62 : 0x5c);           // r is NaN
            c.get(a); c.get(a); c.op(d ? 0x61 : 0x5b); c.op(op::i32_and);  // a is a number
            c.get(b); c.get(b); c.op(d ? 0x61 : 0x5b); c.op(op::i32_and);  // b is a number
            c.select();
            return done();
        }
        if (base("FPMulAdd") || base("FPMulSub")) { fhost(i, base("FPMulAdd") ? 1 : 2, sz, sz, 0, 3); return true; }
        if (base("FPRecipEstimate")) { fhost(i, 3, sz, sz, 0, 1); return true; }
        if (base("FPRSqrtEstimate")) { fhost(i, 4, sz, sz, 0, 1); return true; }
        if (base("FPRecipStepFused")) { fhost(i, 5, sz, sz, 0, 2); return true; }
        if (base("FPRSqrtStepFused")) { fhost(i, 6, sz, sz, 0, 2); return true; }
        if (base("FPRecipExponent")) { fhost(i, 7, sz, sz, 0, 1); return true; }
        if (base("FPRoundInt")) {  // (value, rounding, exact)
            const unsigned rm = A(1).GetU8();
            if (sz == 0 || rm > 3) { fhost(i, 8, sz, sz, rm << 12 | uint32_t(A(2).GetU1()) << 15, 1); return true; }
            static const uint8_t f32ops[4] = {0x90, 0x8d, 0x8e, 0x8f}, f64ops[4] = {0x9e, 0x9b, 0x9c, 0x9d};  // nearest ceil floor trunc
            ld(0); c.op(d ? f64ops[rm] : f32ops[rm]); return done();
        }
        if (FpConvert(i, n)) return true;
        throw std::runtime_error(n);
    }
    // FCMP: N Z C V = 0110 equal, 1000 less, 0010 greater, 0011 unordered; conversions between FP widths and integers
    bool FpConvert(IR::Inst *i, const std::string &n) {
        auto A = [&](size_t k) { return i->GetArg(k); };
        if (n == "FPCompare16") {
            fhost(i, 24, 0, 1, uint32_t(A(2).GetU1()) << 15, 2);
            return true;
        }
        if (n == "FPCompare32" || n == "FPCompare64") {
            const bool d = n.back() == '4';
            const uint32_t a = local(d ? F64 : F32), b = local(d ? F64 : F32);
            push(A(0)); freint(d); c.set(a); push(A(1)); freint(d); c.set(b);
            c.i32c(0x60000000); c.i32c(int32_t(0x80000000u)); c.i32c(0x20000000); c.i32c(0x30000000);
            c.get(a); c.get(b); c.op(d ? 0x64 : 0x5e); c.select();  // greater
            c.get(a); c.get(b); c.op(d ? 0x63 : 0x5d); c.select();  // less
            c.get(a); c.get(b); c.op(d ? 0x61 : 0x5b); c.select();  // equal
            c.set(result(i));
            return true;
        }
        auto size_of = [](const std::string &s) { return s == "Half" ? 0 : s == "Single" ? 1 : 2; };
        // FP <-> FP: FP<Half|Single|Double>To<Half|Single|Double>(value, rounding)
        for (const char *from : {"Half", "Single", "Double"})
            for (const char *to : {"Half", "Single", "Double"}) {
                if (n != std::string("FP") + from + "To" + to) continue;
                const int f = size_of(from), t = size_of(to);
                const unsigned rm = A(1).GetU8();
                if (f == 1 && t == 2) { push(A(0)); freint(false); c.op(0xbb); fbits(true); c.set(result(i)); return true; }
                if (f == 2 && t == 1 && rm == 0) { push(A(0)); freint(true); c.op(0xb6); fbits(false); c.set(result(i)); return true; }
                fhost(i, 9, f, t, rm << 12, 1);
                return true;
            }
        // FP -> integer: FP<Half|Single|Double>ToFixed<S|U><16|32|64>(value, fbits, rounding), saturating
        for (const char *from : {"Half", "Single", "Double"}) {
            const std::string pre = std::string("FP") + from + "ToFixed";
            if (n.rfind(pre, 0) != 0) continue;
            const bool uns = n[pre.size()] == 'U';
            const int bits = std::stoi(n.substr(pre.size() + 1)), f = size_of(from), t = bits == 16 ? 0 : bits == 32 ? 1 : 2;
            const unsigned fb = A(1).GetU8(), rm = A(2).GetU8();
            if (f == 0 || t == 0 || rm > 3) { fhost(i, 10, f, t, rm << 12 | uint32_t(uns) << 15 | fb << 16, 1); return true; }
            const bool d = f == 2;
            push(A(0)); freint(d);
            if (fb) { if (d) c.f64c(std::ldexp(1.0, int(fb))); else c.f32c(std::ldexp(1.0f, int(fb))); c.op(d ? 0xa2 : 0x94); }
            static const uint8_t f32ops[4] = {0x90, 0x8d, 0x8e, 0x8f}, f64ops[4] = {0x9e, 0x9b, 0x9c, 0x9d};
            if (rm != 3) c.op(d ? f64ops[rm] : f32ops[rm]);
            c.byte(0xfc); c.uleb((t == 2 ? 4 : 0) + (d ? 2 : 0) + (uns ? 1 : 0));  // i32/i64.trunc_sat_f32/f64_s/u
            c.set(result(i));
            return true;
        }
        // integer -> FP: FPFixed<S|U><16|32|64>To<Single|Double>(value, fbits, rounding)
        if (n.rfind("FPFixed", 0) == 0) {
            const bool uns = n[7] == 'U';
            const size_t to_at = n.find("To");
            const int bits = std::stoi(n.substr(8, to_at - 8));
            const bool d = n.compare(to_at + 2, std::string::npos, "Double") == 0;
            const unsigned fb = A(1).GetU8(), rm = A(2).GetU8();
            if (n.compare(to_at + 2, std::string::npos, "Half") == 0) {
                fhost(i, 25, bits == 16 ? 0 : bits == 32 ? 1 : 2, 0,
                      A(2).GetU8() << 12 | uint32_t(uns) << 15 | A(1).GetU8() << 16, 1);
                return true;
            }
            if (rm != 0) throw std::runtime_error(n + " (rounding mode other than to nearest)");
            push(A(0));
            if (bits == 16 && !uns) c.op(op::i32_extend16_s);
            const bool w = bits == 64;
            c.op(d ? (w ? (uns ? 0xba : 0xb9) : (uns ? 0xb8 : 0xb7)) : (w ? (uns ? 0xb5 : 0xb4) : (uns ? 0xb3 : 0xb2)));
            if (fb) { if (d) c.f64c(std::ldexp(1.0, -int(fb))); else c.f32c(std::ldexp(1.0f, -int(fb))); c.op(d ? 0xa2 : 0x94); }
            fbits(d);
            c.set(result(i));
            return true;
        }
        return false;
    }

    // ---- vector floating point (FPVector*). f32x4 / f64x2 arithmetic, compares, min/max, rounding and conversions
    // are IEEE 754 with round-to-nearest-even, as the scalar ops above (FPCR = 0; NaN payloads may differ); abs and
    // neg are sign-bit operations. Half precision, fused multiply-add, estimates and steps, FRINTA and the other
    // rounding modes go to a64.fpv: dynarmic's soft-float on every lane.
    void fvhost(IR::Inst *i, uint32_t kind, int from, int to, uint32_t extra, int nargs) {
        if (F.fpv == ~0u) throw std::runtime_error(IR::GetNameOf(i->GetOpcode()));
        c.i32c(int32_t(kind | uint32_t(from) << 8 | uint32_t(to) << 10 | extra));
        for (int k = 0; k < 3; k++) {
            if (k < nargs) push(i->GetArg(k)); else c.v128c(0, 0);
        }
        c.call(F.fpv);
        c.set(result(i));
    }
    bool fpvector(IR::Inst *i) {
        const std::string n = IR::GetNameOf(i->GetOpcode());
        if (n.rfind("FPVector", 0) != 0) return false;
        auto A = [&](size_t k) { return i->GetArg(k); };
        const std::string w = n.substr(n.size() - 2), base = n.substr(8, n.size() - 10);  // FPVector<base><16|32|64>
        const int sz = w == "16" ? 0 : w == "32" ? 1 : 2;
        const bool d = sz == 2;
        auto done = [&] { c.set(result(i)); return true; };
        auto splat = [&](double v) { if (d) { c.f64c(v); c.simd(20); } else { c.f32c(float(v)); c.simd(19); } };
        uint64_t sign = 0;  // the sign bit of every lane (in each 64-bit half)
        for (int k = 0; k < 64; k += 16 << sz) sign |= 1ull << (k + (16 << sz) - 1);
        if (base == "Abs") { push(A(0)); c.v128c(~sign, ~sign); c.simd(78); return done(); }
        if (base == "Neg") { push(A(0)); c.v128c(sign, sign); c.simd(81); return done(); }
        const uint32_t isnan = d ? 72 : 66, isnum = d ? 71 : 65;  // x != x, x == x
        if (sz > 0) {
            static const std::pair<const char *, std::array<uint32_t, 2>> bin[] = {
                {"Add", {228, 240}}, {"Sub", {229, 241}}, {"Mul", {230, 242}}, {"Div", {231, 243}}, {"Min", {232, 244}},
                {"Max", {233, 245}}, {"Equal", {65, 71}}, {"Greater", {68, 74}}, {"GreaterEqual", {70, 76}}};
            for (auto &[b, ops] : bin)
                if (base == b) { push(A(0)); push(A(1)); c.simd(ops[d]); return done(); }
            if (base == "Sqrt") { push(A(0)); c.simd(d ? 239 : 227); return done(); }
            if (base == "MinNumeric" || base == "MaxNumeric") {  // a NaN operand yields the other one
                const uint32_t a = local(V128), b = local(V128), t = local(V128);
                push(A(0)); c.set(a); push(A(1)); c.set(b);
                // t = isnan(b) ? a : min/max(a, b); then isnan(a) ? b : t
                c.get(a); c.get(a); c.get(b); c.simd(base == "MaxNumeric" ? (d ? 245 : 233) : (d ? 244 : 232));
                c.get(b); c.get(b); c.simd(isnan); c.simd(82); c.set(t);
                c.get(b); c.get(t); c.get(a); c.get(a); c.simd(isnan); c.simd(82);
                return done();
            }
            if (base == "MulX") {  // as FMUL, except 0 x inf (a NaN product of two numbers) = 2 with the sign a^b
                const uint32_t a = local(V128), b = local(V128), r = local(V128);
                push(A(0)); c.set(a); push(A(1)); c.set(b);
                c.get(a); c.get(b); c.simd(d ? 242 : 230); c.set(r);
                splat(2.0); c.get(a); c.get(b); c.simd(81); c.v128c(sign, sign); c.simd(78); c.simd(80);
                c.get(r);
                c.get(r); c.get(r); c.simd(isnan);
                c.get(a); c.get(a); c.simd(isnum); c.simd(78);
                c.get(b); c.get(b); c.simd(isnum); c.simd(78);
                c.simd(82);
                return done();
            }
            if (base == "PairedAdd" || base == "PairedAddLower") {  // FADDP: pairs of a, then of b (Lower: of a.lo:b.lo, upper 0)
                const int lb = d ? 8 : 4;
                std::array<uint8_t, 16> ev{}, od{};
                for (int k = 0; k < 16 / lb; k++)
                    for (int b = 0; b < lb; b++) { ev[k * lb + b] = uint8_t(2 * k * lb + b); od[k * lb + b] = uint8_t((2 * k + 1) * lb + b); }
                const uint32_t x = local(V128), y = local(V128);
                if (base == "PairedAdd") {
                    push(A(0)); c.set(x); push(A(1)); c.set(y);
                } else {
                    std::array<uint8_t, 16> lo{};
                    for (int k = 0; k < 8; k++) { lo[k] = uint8_t(k); lo[8 + k] = uint8_t(16 + k); }
                    push(A(0)); push(A(1)); shuffle(lo); c.set(x); c.v128c(0, 0); c.set(y);
                }
                c.get(x); c.get(y); shuffle(ev); c.get(x); c.get(y); shuffle(od); c.simd(d ? 240 : 228);
                return done();
            }
            static const uint32_t rnd32[4] = {106, 103, 104, 105}, rnd64[4] = {148, 116, 117, 122};  // nearest ceil floor trunc
            if (base == "RoundInt" && A(1).GetU8() <= 3) { push(A(0)); c.simd(d ? rnd64[A(1).GetU8()] : rnd32[A(1).GetU8()]); return done(); }
            for (bool uns : {false, true}) {  // FCVT*S/U (value, fbits, rounding): scaled, rounded, saturated
                if (base != (uns ? "ToUnsignedFixed" : "ToSignedFixed") || A(2).GetU8() > 3) continue;
                const unsigned fb = A(1).GetU8(), rm = A(2).GetU8();
                if (!d) {
                    push(A(0));
                    if (fb) { splat(std::ldexp(1.0, int(fb))); c.simd(230); }
                    if (rm != 3) c.simd(rnd32[rm]);
                    c.simd(uns ? 249 : 248);  // i32x4.trunc_sat_f32x4_s/u
                    return done();
                }
                static const uint8_t f64ops[4] = {0x9e, 0x9b, 0x9c, 0x9d};
                const uint32_t v = local(V128), r = local(V128);
                push(A(0)); c.set(v); c.v128c(0, 0); c.set(r);
                for (uint8_t k = 0; k < 2; k++) {  // no i64x2 conversion in SIMD128: per lane
                    c.get(r); c.get(v); c.simd_lane(33, k);
                    if (fb) { c.f64c(std::ldexp(1.0, int(fb))); c.op(0xa2); }
                    if (rm != 3) c.op(f64ops[rm]);
                    c.byte(0xfc); c.uleb(uns ? 7 : 6);  // i64.trunc_sat_f64_s/u
                    c.simd_lane(30, k); c.set(r);
                }
                c.get(r);
                return done();
            }
            for (bool uns : {false, true}) {  // SCVTF / UCVTF (value, fbits, rounding)
                if (base != (uns ? "FromUnsignedFixed" : "FromSignedFixed")) continue;
                const unsigned fb = A(1).GetU8();
                if (A(2).GetU8() != 0) throw std::runtime_error(n + " (rounding mode other than to nearest)");
                if (!d) {
                    push(A(0)); c.simd(uns ? 251 : 250);  // f32x4.convert_i32x4_s/u
                } else {
                    const uint32_t v = local(V128), r = local(V128);
                    push(A(0)); c.set(v); c.v128c(0, 0); c.set(r);
                    for (uint8_t k = 0; k < 2; k++) { c.get(r); c.get(v); c.simd_lane(29, k); c.op(uns ? 0xba : 0xb9); c.simd_lane(34, k); c.set(r); }
                    c.get(r);
                }
                if (fb) { splat(std::ldexp(1.0, -int(fb))); c.simd(d ? 242 : 230); }  // exact: a power of two, no underflow
                return done();
            }
        }
        // every lane through a64.fpv (kinds of a64wasm_dyn.h)
        if (base == "MulAdd") { fvhost(i, 1, sz, sz, 0, 3); return true; }
        if (base == "RecipEstimate") { fvhost(i, 3, sz, sz, 0, 1); return true; }
        if (base == "RSqrtEstimate") { fvhost(i, 4, sz, sz, 0, 1); return true; }
        if (base == "RecipStepFused") { fvhost(i, 5, sz, sz, 0, 2); return true; }
        if (base == "RSqrtStepFused") { fvhost(i, 6, sz, sz, 0, 2); return true; }
        if (base == "RoundInt") { fvhost(i, 8, sz, sz, uint32_t(A(1).GetU8()) << 12 | uint32_t(A(2).GetU1()) << 15, 1); return true; }
        if (base == "FromHalf") { fvhost(i, 9, 0, 1, uint32_t(A(1).GetU8()) << 12, 1); return true; }
        if (base == "ToHalf") { fvhost(i, 9, 1, 0, uint32_t(A(1).GetU8()) << 12, 1); return true; }
        if (base == "Equal") { fvhost(i, 11, sz, sz, 0, 2); return true; }
        for (bool uns : {false, true})
            if (base == (uns ? "ToUnsignedFixed" : "ToSignedFixed")) {
                fvhost(i, 10, sz, sz, uint32_t(A(2).GetU8()) << 12 | uint32_t(uns) << 15 | uint32_t(A(1).GetU8()) << 16, 1);
                return true;
            }
        throw std::runtime_error(n);
    }

    // ---- NEON on SIMD128. Lane sizes: index 0..3 = 8, 16, 32, 64 bits. Returns false for an opcode not lowered.
    void shuffle(const std::array<uint8_t, 16> &lanes) { c.simd(13); for (uint8_t l : lanes) c.byte(l); }
    bool vector(IR::Inst *i) {
        const std::string n = IR::GetNameOf(i->GetOpcode());
        if (n.rfind("Vector", 0) != 0) return false;
        auto A = [&](size_t k) { return i->GetArg(k); };
        auto done = [&] { c.set(result(i)); return true; };
        auto esz = [&](const std::string &base) -> int {  // lane size index from the name's suffix after base
            if (n.size() <= base.size() || n.compare(0, base.size(), base) != 0) return -1;
            const std::string s = n.substr(base.size());
            return s == "8" ? 0 : s == "16" ? 1 : s == "32" ? 2 : s == "64" ? 3 : -1;
        };
        auto un = [&](uint32_t sop) { push(A(0)); c.simd(sop); return done(); };
        auto bin = [&](uint32_t sop) { push(A(0)); push(A(1)); c.simd(sop); return done(); };
        auto lanewise = [&](const char *base, std::array<int, 4> ops, bool binary) -> int {
            if (n.rfind(base, 0) != 0) return 0;
            const int e = esz(base);
            if (e < 0 || ops[e] < 0) return -1;
            return (binary ? bin(uint32_t(ops[e])) : un(uint32_t(ops[e]))) ? 1 : -1;
        };
        if (n == "VectorAnd") return bin(78);
        if (n == "VectorAndNot") return bin(79);
        if (n == "VectorOr") return bin(80);
        if (n == "VectorEor") return bin(81);
        if (n == "VectorNot") return un(77);
        if (n == "VectorPopulationCount") return un(98);
        // exact-name families first (their names are prefixes of others)
        static const std::pair<const char *, std::array<int, 4>> binops[] = {
            {"VectorAdd", {110, 142, 174, 206}}, {"VectorSub", {113, 145, 177, 209}}, {"VectorMultiply", {-1, 149, 181, 213}},
            {"VectorEqual", {35, 45, 55, 214}}, {"VectorGreaterS", {39, 49, 59, 217}}, {"VectorMinS", {118, 150, 182, -1}},
            {"VectorMinU", {119, 151, 183, -1}}, {"VectorMaxS", {120, 152, 184, -1}}, {"VectorMaxU", {121, 153, 185, -1}}};
        for (auto &[base, ops] : binops)
            if (esz(base) >= 0 && n.rfind(base, 0) == 0 && ops[esz(base)] >= 0) return lanewise(base, ops, true) > 0;  // else a per-lane form below
        if (esz("VectorAbs") >= 0) return lanewise("VectorAbs", {96, 128, 160, 192}, false) > 0;
        if (esz("VectorBroadcast") >= 0) { push(A(0)); c.simd(15 + esz("VectorBroadcast")); return done(); }
        if (esz("VectorBroadcastLower") >= 0) {
            push(A(0)); c.simd(15 + esz("VectorBroadcastLower")); c.v128c(~0ull, 0); c.simd(78); return done();
        }
        auto lane_bytes = [](int e, int lane, std::array<uint8_t, 16> &out, int at) {
            for (int b = 0; b < (1 << e); b++) out[at * (1 << e) + b] = uint8_t(lane * (1 << e) + b);
        };
        for (const char *base : {"VectorBroadcastElement", "VectorBroadcastElementLower"}) {
            const int e = esz(base);
            if (e < 0) continue;
            const bool lower = std::string(base).back() == 'r';
            std::array<uint8_t, 16> s{};
            const int lanes = 16 >> e;
            for (int k = 0; k < lanes; k++) lane_bytes(e, A(1).GetU8(), s, k);
            push(A(0)); push(A(0)); shuffle(s);
            if (lower) { c.v128c(~0ull, 0); c.simd(78); }
            return done();
        }
        // shifts by an immediate: an amount of the lane width or more is 0 (logical) or all sign bits (arithmetic)
        static const std::pair<const char *, std::array<int, 4>> shifts[] = {
            {"VectorLogicalShiftLeft", {107, 139, 171, 203}}, {"VectorLogicalShiftRight", {109, 141, 173, 205}},
            {"VectorArithmeticShiftRight", {108, 140, 172, 204}}};
        for (auto &[base, ops] : shifts) {
            const int e = esz(base);
            if (e < 0 || n.rfind(base, 0) != 0) continue;
            const unsigned w = 8u << e, amt = A(1).GetU8();
            const bool arith = std::string(base).find("Arith") != std::string::npos;
            if (amt >= w && !arith) { c.v128c(0, 0); return done(); }
            push(A(0)); c.i32c(int32_t(std::min(amt, w - 1))); c.simd(uint32_t(ops[e]));
            return done();
        }
        for (bool upper : {false, true}) {  // ZIP1 / ZIP2
            const std::string base = upper ? "VectorInterleaveUpper" : "VectorInterleaveLower";
            const int e = esz(base);
            if (e < 0) continue;
            std::array<uint8_t, 16> s{};
            const int lanes = 16 >> e;
            for (int k = 0; k < lanes / 2; k++) {
                const int src = k + (upper ? lanes / 2 : 0);
                lane_bytes(e, src, s, 2 * k);
                lane_bytes(e, src + lanes, s, 2 * k + 1);
            }
            push(A(0)); push(A(1)); shuffle(s);
            return done();
        }
        for (bool odd : {false, true}) {  // UZP1 / UZP2: the even (odd) lanes of a, then those of b
            const std::string base = odd ? "VectorDeinterleaveOdd" : "VectorDeinterleaveEven";
            const int e = esz(base);
            if (e < 0) continue;
            std::array<uint8_t, 16> s{};
            const int lanes = 16 >> e;
            for (int k = 0; k < lanes; k++) lane_bytes(e, (k < lanes / 2 ? 2 * k : lanes + 2 * (k - lanes / 2)) + odd, s, k);
            push(A(0)); push(A(1)); shuffle(s);
            return done();
        }
        if (n == "VectorExtract" || n == "VectorExtractLower") {  // EXT: (b:a) >> position bits
            const int p = A(2).GetU8() / 8;
            std::array<uint8_t, 16> s{};
            if (n == "VectorExtract") {
                for (int k = 0; k < 16; k++) s[k] = uint8_t(p + k);
            } else {
                for (int k = 0; k < 16; k++) s[k] = k < 8 ? uint8_t(p + k < 8 ? p + k : 16 + p + k - 8) : 0;
            }
            push(A(0)); push(A(1)); shuffle(s);
            if (n == "VectorExtractLower") { c.v128c(~0ull, 0); c.simd(78); }
            return done();
        }
        static const std::pair<const char *, std::array<int, 4>> widen[] = {
            {"VectorZeroExtend", {137, 169, 201, -1}}, {"VectorSignExtend", {135, 167, 199, -1}}};
        for (auto &[base, ops] : widen) {
            const int e = esz(base);
            if (e < 0 || n.rfind(base, 0) != 0) continue;
            if (e == 3 && base[6] == 'Z') { push(A(0)); c.v128c(~0ull, 0); c.simd(78); return done(); }
            if (ops[e] < 0) return false;
            return un(uint32_t(ops[e]));
        }
        if (esz("VectorNarrow") >= 1) {  // XTN: the low half of each lane into the lower 64 bits, upper zero
            const int e = esz("VectorNarrow") - 1;  // result lane size
            std::array<uint8_t, 16> s{};
            const int lanes = 8 >> e;
            for (int k = 0; k < lanes; k++) lane_bytes(e, 2 * k, s, k);
            for (int k = 8; k < 16; k++) s[k] = 16;  // from the zero vector
            push(A(0)); c.v128c(0, 0); shuffle(s);
            return done();
        }
        // lanes gathered from (a, b) seen as 2N lanes of size e (-1: zero): the two arguments are pushed by the caller
        auto gather = [&](int e, const std::vector<int> &lanes) {
            std::array<uint8_t, 16> s{};
            std::array<uint8_t, 16> keep{};
            bool zeros = false;
            for (size_t k = 0; k < lanes.size(); k++) {
                const int l = lanes[k] < 0 ? 0 : lanes[k];
                lane_bytes(e, l, s, int(k));
                for (int b = 0; b < (1 << e); b++) keep[k * (1 << e) + b] = lanes[k] < 0 ? 0 : 0xff;
                zeros |= lanes[k] < 0;
            }
            shuffle(s);
            if (zeros) {
                uint64_t lo = 0, hi = 0;
                for (int b = 0; b < 8; b++) { lo |= uint64_t(keep[b]) << (8 * b); hi |= uint64_t(keep[8 + b]) << (8 * b); }
                c.v128c(lo, hi); c.simd(78);
            }
        };
        for (bool odd : {false, true}) {  // UZP1 / UZP2 of 64-bit vectors: lower halves only, upper zero
            const std::string base = odd ? "VectorDeinterleaveOddLower" : "VectorDeinterleaveEvenLower";
            const int e = esz(base);
            if (e < 0) continue;
            const int L = 8 >> e, N = 16 >> e;
            std::vector<int> lanes(N, -1);
            for (int k = 0; k < L; k++) lanes[k] = (k < L / 2 ? 2 * k : N + 2 * (k - L / 2)) + odd;
            push(A(0)); push(A(1)); gather(e, lanes);
            return done();
        }
        if (int e = esz("VectorPairedAdd"); e >= 0) {  // ADDP: pairs of a, then pairs of b
            static const uint32_t add[4] = {110, 142, 174, 206};
            const int N = 16 >> e;
            std::vector<int> ev(N), od(N);
            for (int k = 0; k < N; k++) { ev[k] = 2 * k; od[k] = 2 * k + 1; }
            push(A(0)); push(A(1)); gather(e, ev);
            push(A(0)); push(A(1)); gather(e, od);
            c.simd(add[e]);
            return done();
        }
        if (int e = esz("VectorPairedAddLower"); e >= 0) {  // ADDP of 64-bit vectors: pairs of a.lo then b.lo
            static const uint32_t add[4] = {110, 142, 174, 206};
            const int N = 16 >> e, L = 8 >> e;
            std::vector<int> ev(N, -1), od(N, -1);
            for (int k = 0; k < L; k++) {
                const int src = k < L / 2 ? 2 * k : N + 2 * (k - L / 2);
                ev[k] = src; od[k] = src + 1;
            }
            push(A(0)); push(A(1)); gather(e, ev);
            push(A(0)); push(A(1)); gather(e, od);
            c.simd(add[e]);
            return done();
        }
        for (bool sgn : {true, false}) {  // SADDLP / UADDLP: adjacent pairs widened to twice the lane size
            const std::string base = sgn ? "VectorPairedAddSignedWiden" : "VectorPairedAddUnsignedWiden";
            const int e = esz(base);
            if (e < 0) continue;
            if (e < 2) { push(A(0)); c.simd((e == 0 ? 124 : 126) + (sgn ? 0 : 1)); return done(); }
            // 32 -> 64: even lanes widened + odd lanes widened
            push(A(0)); push(A(0)); gather(2, {0, 2, 0, 2}); c.simd(sgn ? 199 : 201);
            push(A(0)); push(A(0)); gather(2, {1, 3, 1, 3}); c.simd(sgn ? 199 : 201);
            c.simd(206);
            return done();
        }
        for (bool sgn : {true, false}) {  // SMULL / UMULL: the lower halves, widened
            const std::string base = sgn ? "VectorMultiplySignedWiden" : "VectorMultiplyUnsignedWiden";
            const int e = esz(base);
            if (e < 0 || e > 2) continue;
            static const uint32_t ext_s[3] = {156, 188, 220}, ext_u[3] = {158, 190, 222};
            push(A(0)); push(A(1)); c.simd(sgn ? ext_s[e] : ext_u[e]);
            return done();
        }
        if (n == "VectorEqual128") {  // all ones if the 128 bits are equal
            c.i32c(0); push(A(0)); push(A(1)); c.simd(35); c.simd(99); c.op(op::i32_sub); c.simd(17);
            return done();
        }
        if (n == "VectorMultiply8") {
            per_lane(0, i, [&](uint32_t a, uint32_t b, bool) { c.get(a); c.get(b); c.op(op::i32_mul); });
            return done();
        }
        if (int e = esz("VectorCountLeadingZeros"); e >= 0 && e < 3) {  // CLZ per lane
            per_lane(e, i, [&](uint32_t a, uint32_t, bool) { c.get(a); c.op(op::i32_clz); c.i32c(32 - (8 << e)); c.op(op::i32_sub); }, true);
            return done();
        }
        if (n == "VectorReverseBits") {  // RBIT: the bits of each byte reversed
            per_lane(0, i, [&](uint32_t a, uint32_t, bool) {
                c.get(a); c.op(op::i64_extend_i32_u); c.i64c(0x0202020202ll); c.op(op::i64_mul);
                c.i64c(0x010884422010ll); c.op(op::i64_and); c.i64c(1023); c.op(op::i64_rem_u); c.op(op::i32_wrap_i64);
            }, true);
            return done();
        }
        if (int e = esz("VectorReduceAdd"); e >= 0) {  // ADDV: the sum of all lanes in lane 0, the rest zero
            static const uint32_t ext[4] = {22, 25, 27, 29}, rep[4] = {23, 26, 28, 30};
            const bool w64 = e == 3;
            const uint32_t v = local(V128);
            push(A(0)); c.set(v);
            c.v128c(0, 0);
            for (int k = 0; k < (16 >> e); k++) {
                c.get(v); c.simd_lane(ext[e], uint8_t(k));
                if (k) c.op(w64 ? op::i64_add : op::i32_add);
            }
            c.simd_lane(rep[e], 0);  // replace_lane keeps the low lane-size bits
            return done();
        }
        // REV16 / REV32 / REV64: lanes of size e reversed inside each 16-, 32- or 64-bit group
        for (auto [base, group] : {std::pair<const char *, int>{"VectorReverseElementsInHalfGroups", 1},
                                   {"VectorReverseElementsInWordGroups", 2}, {"VectorReverseElementsInLongGroups", 3}}) {
            const int e = esz(base);
            if (e < 0 || e >= group) continue;
            const int N = 16 >> e, per = 1 << (group - e);
            std::vector<int> lanes(N);
            for (int k = 0; k < N; k++) lanes[k] = (k / per) * per + (per - 1 - k % per);
            push(A(0)); push(A(0)); gather(e, lanes);
            return done();
        }
        if (n == "VectorRotateWholeVectorRight") {  // the 128 bits rotated right by a multiple of 8
            const int p = A(1).GetU8() / 8;
            std::array<uint8_t, 16> s{};
            for (int k = 0; k < 16; k++) s[k] = uint8_t((k + p) % 16);
            push(A(0)); push(A(0)); shuffle(s);
            return done();
        }
        if (n == "VectorTable") return true;  // no value: VectorTableLookup reads its arguments
        if (n == "VectorTableLookup128") {  // TBL / TBX: byte i = table[idx[i]] if idx[i] < 16 * entries, else default
            IR::Inst *t = A(1).GetInst();
            const uint32_t idx = local(V128), r = local(V128);
            push(A(2)); c.set(idx);
            push(A(0)); c.set(r);
            for (size_t j = 0; j < 4; j++) {
                if (t->GetArg(j).IsEmpty()) continue;
                const uint32_t rel = local(V128);
                c.get(idx); c.i32c(int32_t(16 * j)); c.simd(15); c.simd(113); c.set(rel);  // idx - 16 j
                push(t->GetArg(j)); c.get(rel); c.simd(14);                                // swizzle
                c.get(r);
                c.get(rel); c.i32c(16); c.simd(15); c.simd(38);                            // rel < 16 (unsigned)
                c.simd(82); c.set(r);                                                      // bitselect
            }
            c.get(r);
            return done();
        }
        // per-lane variable shifts (USHL/SSHL): the shift is the signed low byte of b's lane; >= 0 left, < 0 right;
        // a shift of the lane width or more gives 0 (logical) or all sign bits (arithmetic right)
        for (bool arith : {false, true}) {
            const std::string base = arith ? "VectorArithmeticVShift" : "VectorLogicalVShift";
            const int e = esz(base);
            if (e < 0) continue;
            per_lane(e, i, [&](uint32_t a, uint32_t b, bool w64) {
                const int width = 8 << e;
                const uint32_t s = local(I32), v = local(w64 ? I64 : I32);
                c.get(b); if (w64) c.op(op::i32_wrap_i64); c.op(op::i32_extend8_s); c.set(s);
                c.get(a);
                if (arith && !w64) { if (e == 0) c.op(op::i32_extend8_s); else if (e == 1) c.op(op::i32_extend16_s); }
                c.set(v);
                auto amt = [&](bool neg, bool clamp) {
                    if (neg) { c.i32c(0); c.get(s); c.op(op::i32_sub); } else c.get(s);
                    if (clamp) { const uint32_t t = local(I32); c.tee(t); c.i32c(width - 1); c.get(t); c.i32c(width - 1); c.op(op::i32_lt_s); c.select(); }
                    if (w64) c.op(op::i64_extend_i32_u);
                };
                auto zero = [&] { if (w64) c.i64c(0); else c.i32c(0); };
                c.get(v); amt(false, false); c.op(w64 ? op::i64_shl : op::i32_shl); zero(); c.get(s); c.i32c(width); c.op(op::i32_lt_s); c.select();
                c.get(v); amt(true, arith); c.op(arith ? (w64 ? op::i64_shr_s : op::i32_shr_s) : (w64 ? op::i64_shr_u : op::i32_shr_u));
                if (!arith) { zero(); c.i32c(0); c.get(s); c.op(op::i32_sub); c.i32c(width); c.op(op::i32_lt_s); c.select(); }
                c.get(s); c.i32c(0); c.op(op::i32_ge_s); c.select();
            });
            return done();
        }
        // ---- saturating, halving and rounding integer NEON (saturation sets FPSR.QC)
        static const uint32_t addw[4] = {110, 142, 174, 206}, subw[4] = {113, 145, 177, 209}, nev[4] = {36, 46, 56, 215};
        static const uint32_t shr_s[3] = {108, 140, 172}, shr_u[3] = {109, 141, 173};
        static const uint32_t min_s[3] = {118, 150, 182}, min_u[3] = {119, 151, 183}, max_s[3] = {120, 152, 184}, max_u[3] = {121, 153, 185};
        auto lanes_c = [&](int e, uint64_t v) {  // v in every lane of size e
            uint64_t x = 0;
            for (int k = 0; k < 64; k += 8 << e) x |= v << k;
            c.v128c(x, x);
        };
        for (bool uns : {false, true})
            for (bool sub : {false, true}) {  // SQADD / UQADD / SQSUB / UQSUB: 8 and 16 bits in SIMD128, wider by a64.vint
                const int e = esz(std::string("Vector") + (uns ? "Unsigned" : "Signed") + "Saturated" + (sub ? "Sub" : "Add"));
                if (e < 0) continue;
                if (e >= 2) return vihost(i, uns ? (sub ? 4 : 3) : (sub ? 2 : 1), e, 0, 2);
                static const uint32_t sat[2][4] = {{111, 112, 114, 115}, {143, 144, 146, 147}};  // add_sat_s/u sub_sat_s/u
                const uint32_t r = local(V128);
                push(A(0)); push(A(1)); c.simd(sat[e][uns + 2 * sub]); c.set(r);
                c.get(r); push(A(0)); push(A(1)); c.simd(sub ? subw[e] : addw[e]); c.simd(nev[e]); c.simd(83); or_qc();  // != wrapped
                c.get(r);
                return done();
            }
        for (bool uns : {false, true}) {
            const std::string S = uns ? "U" : "S";
            if (int e = esz("VectorHalvingAdd" + S); e >= 0 && e < 3) {  // SHADD / UHADD: (a & b) + ((a ^ b) >> 1)
                push(A(0)); push(A(1)); c.simd(78);
                push(A(0)); push(A(1)); c.simd(81); c.i32c(1); c.simd(uns ? shr_u[e] : shr_s[e]);
                c.simd(addw[e]);
                return done();
            }
            if (int e = esz("VectorHalvingSub" + S); e >= 0 && e < 3) {  // SHSUB / UHSUB: (a >> 1) - (b >> 1) - (~a & b & 1)
                push(A(0)); c.i32c(1); c.simd(uns ? shr_u[e] : shr_s[e]);
                push(A(1)); c.i32c(1); c.simd(uns ? shr_u[e] : shr_s[e]);
                c.simd(subw[e]);
                push(A(1)); push(A(0)); c.simd(79); lanes_c(e, 1); c.simd(78);
                c.simd(subw[e]);
                return done();
            }
            if (int e = esz("VectorRoundingHalvingAdd" + S); e >= 0 && e < 3) {  // SRHADD / URHADD: (a | b) - ((a ^ b) >> 1)
                if (uns && e < 2) { push(A(0)); push(A(1)); c.simd(e ? 155 : 123); return done(); }  // avgr_u
                push(A(0)); push(A(1)); c.simd(80);
                push(A(0)); push(A(1)); c.simd(81); c.i32c(1); c.simd(uns ? shr_u[e] : shr_s[e]);
                c.simd(subw[e]);
                return done();
            }
            if (int e = esz(uns ? "VectorUnsignedAbsoluteDifference" : "VectorSignedAbsoluteDifference"); e >= 0 && e < 3) {
                push(A(0)); push(A(1)); c.simd(uns ? max_u[e] : max_s[e]);  // SABD / UABD: max - min
                push(A(0)); push(A(1)); c.simd(uns ? min_u[e] : min_s[e]);
                c.simd(subw[e]);
                return done();
            }
        }
        if (n == "VectorMaxU64" || n == "VectorMinU64") {  // unsigned compare = signed compare with the sign bits flipped
            const uint64_t sb = 1ull << 63;
            const bool mx = n == "VectorMaxU64";
            push(A(mx ? 0 : 1)); push(A(mx ? 1 : 0));
            push(A(0)); c.v128c(sb, sb); c.simd(81); push(A(1)); c.v128c(sb, sb); c.simd(81); c.simd(217);  // a > b
            c.simd(82);
            return done();
        }
        for (bool mx : {true, false})  // SMAXP / UMINP ...: pairs of a, then of b (Lower: of a.lo then b.lo, upper zero)
            for (bool lower : {false, true})
                for (bool uns : {false, true}) {
                    const int e = esz(std::string("VectorPaired") + (mx ? "Max" : "Min") + (lower ? "Lower" : "") + (uns ? "U" : "S"));
                    if (e < 0 || e > 2) continue;
                    const int N = 16 >> e, L = 8 >> e;
                    std::vector<int> ev(N, -1), od(N, -1);
                    for (int k = 0; k < (lower ? L : N); k++) {
                        const int src = !lower ? 2 * k : k < L / 2 ? 2 * k : N + 2 * (k - L / 2);
                        ev[k] = src; od[k] = src + 1;
                    }
                    push(A(0)); push(A(1)); gather(e, ev);
                    push(A(0)); push(A(1)); gather(e, od);
                    c.simd(mx ? (uns ? max_u[e] : max_s[e]) : (uns ? min_u[e] : min_s[e]));
                    return done();
                }
        if (int e = esz("VectorTranspose"); e >= 0) {  // TRN1 / TRN2: the even (odd) lanes of a and b, interleaved
            const int N = 16 >> e, odd = A(2).GetU1();
            std::vector<int> lanes(N);
            for (int k = 0; k < N; k++) lanes[k] = (k & 1 ? N : 0) + (k & ~1) + odd;
            push(A(0)); push(A(1)); gather(e, lanes);
            return done();
        }
        // SQXTN / SQXTUN / UQXTN: lanes narrowed to half their size into the lower 64 bits (upper zero), saturated
        static const char *narrow[3] = {"VectorSignedSaturatedNarrowToSigned", "VectorSignedSaturatedNarrowToUnsigned",
                                        "VectorUnsignedSaturatedNarrow"};
        for (int k = 0; k < 3; k++) {
            const int e = esz(narrow[k]);  // the source lane size
            if (e < 1) continue;
            if (e == 3) return vihost(i, 12 + k, e, 0, 1);
            const uint32_t src = local(V128), r = local(V128);
            push(A(0)); c.tee(src);
            if (k == 2) { lanes_c(e, (1ull << (4 << e)) - 1); c.simd(min_u[e]); }  // unsigned: clamped first (narrow_u is signed)
            c.v128c(0, 0); c.simd(e == 1 ? (k == 0 ? 101 : 102) : (k == 0 ? 133 : 134)); c.set(r);
            c.get(r); c.simd(e == 1 ? (k == 0 ? 135 : 137) : (k == 0 ? 167 : 169));  // widened back
            c.get(src); c.simd(nev[e]); c.simd(83); or_qc();
            c.get(r);
            return done();
        }
        // the rest lane by lane in the runtime (a64.vint): (name, kind, operands)
        static const std::tuple<const char *, uint32_t, int> helper_ops[] = {
            {"VectorSignedSaturatedAbs", 5, 1}, {"VectorSignedSaturatedNeg", 6, 1},
            {"VectorSignedSaturatedAccumulateUnsigned", 7, 2}, {"VectorUnsignedSaturatedAccumulateSigned", 8, 2},
            {"VectorSignedSaturatedDoublingMultiplyHigh", 9, 2}, {"VectorSignedSaturatedDoublingMultiplyHighRounding", 10, 2},
            {"VectorSignedSaturatedDoublingMultiplyLong", 11, 2}, {"VectorSignedSaturatedShiftLeft", 15, 2},
            {"VectorUnsignedSaturatedShiftLeft", 16, 2}, {"VectorRoundingShiftLeftS", 18, 2}, {"VectorRoundingShiftLeftU", 19, 2}};
        for (auto &[b, k, nargs] : helper_ops)
            if (int e = esz(b); e >= 0) return vihost(i, k, e, 0, nargs);
        if (int e = esz("VectorSignedSaturatedShiftLeftUnsigned"); e >= 0) return vihost(i, 17, e, A(1).GetU8(), 1);
        if (n == "VectorUnsignedRecipEstimate") return vihost(i, 20, 2, 0, 1);
        if (n == "VectorUnsignedRecipSqrtEstimate") return vihost(i, 21, 2, 0, 1);
        return false;
    }
    // i32 condition (0 or 1) on the stack -> FPSR.QC |= condition
    void or_qc() {
        const uint32_t t = local(I32);
        c.set(t);
        a0(); st_load32(abi::kFPSR); c.get(t); c.i32c(27); c.op(op::i32_shl); c.op(op::i32_or); c.i32_store(L.state + abi::kFPSR);
    }
    // a64.vint(kind | lane size << 8 | imm << 16, a, b): a64wasm_dyn.h
    bool vihost(IR::Inst *i, uint32_t kind, int e, uint32_t imm, int nargs) {
        if (F.vint == ~0u) throw std::runtime_error(IR::GetNameOf(i->GetOpcode()));
        c.i32c(int32_t(kind | uint32_t(e) << 8 | imm << 16));
        for (int k = 0; k < 2; k++) {
            if (k < nargs) push(i->GetArg(k)); else c.v128c(0, 0);
        }
        c.call(F.vint);
        c.set(result(i));
        return true;
    }
    // scalar SQADD / SQSUB / UQADD / UQSUB / SQDMULH: lane 0 of the vector form on splat operands (every lane the same,
    // so QC is that lane's)
    bool scalar_sat(IR::Inst *i) {
        const std::string n = IR::GetNameOf(i->GetOpcode());
        static const std::pair<const char *, uint32_t> ops[] = {{"SignedSaturatedAdd", 1}, {"SignedSaturatedSub", 2},
            {"UnsignedSaturatedAdd", 3}, {"UnsignedSaturatedSub", 4}, {"SignedSaturatedDoublingMultiplyReturnHigh", 9}};
        static const uint32_t splat[4] = {15, 16, 17, 18}, ext[4] = {22, 25, 27, 29};
        for (auto &[b, k] : ops) {
            if (n.rfind(b, 0) != 0) continue;
            const std::string s = n.substr(strlen(b));
            const int e = s == "8" ? 0 : s == "16" ? 1 : s == "32" ? 2 : s == "64" ? 3 : -1;
            if (e < 0) continue;
            if (F.vint == ~0u) throw std::runtime_error(n);
            c.i32c(int32_t(k | uint32_t(e) << 8));
            push(i->GetArg(0)); c.simd(splat[e]);
            push(i->GetArg(1)); c.simd(splat[e]);
            c.call(F.vint);
            c.simd_lane(ext[e], 0);
            c.set(result(i));
            return true;
        }
        return false;
    }
    // lane-wise f(a, b) over the U128 arguments 0 and 1 (unary: only 0): lanes extracted zero-extended, f leaves the
    // new lane value (i32, or i64 for 64-bit lanes) on the stack; the result vector is left on the stack
    template <typename F> void per_lane(int e, IR::Inst *i, F f, bool unary = false) {
        static const uint32_t ext[4] = {22, 25, 27, 29}, rep[4] = {23, 26, 28, 30};
        const bool w64 = e == 3;
        const uint32_t va = local(V128), vb = local(V128), r = local(V128), la = local(w64 ? I64 : I32), lb = local(w64 ? I64 : I32);
        push(i->GetArg(0)); c.tee(va); c.set(r);
        if (!unary) { push(i->GetArg(1)); c.set(vb); }
        for (int k = 0; k < (16 >> e); k++) {
            c.get(va); c.simd_lane(ext[e], uint8_t(k)); c.set(la);
            if (!unary) { c.get(vb); c.simd_lane(ext[e], uint8_t(k)); c.set(lb); }
            c.get(r);
            f(la, lb, w64);
            c.simd_lane(rep[e], uint8_t(k)); c.set(r);
        }
        c.get(r);
    }

    void emit_block(IR::Block &block, uint64_t pc) {
        block_pc = pc;
        if (opt.count_blocks) {
            a0(); st_load64(abi::kBlockCount); c.i64c(1); c.op(op::i64_add); c.i64_store(L.state + abi::kBlockCount);
        }
        if (L.m64) {  // Every fused block keeps its original preemption point and resume PC.
            const uint32_t budget = fresh(I32);
            st_load32(abi::kBudget); c.i32c(1); c.op(op::i32_sub); c.set(budget);
            a0(); c.get(budget); c.i32_store(L.state + abi::kBudget);
            c.get(budget); c.i32c(1); c.op(op::i32_lt_s);
            c.if_(); st_store64_imm(abi::kPC, pc); c.ret(); c.end();
        }
        for (IR::Inst &i : block) emit(&i);
        term(block.GetTerminal());
    }

    bool fuse(uint64_t pc) {
        if (!fusion) return false;
        if (pc == fusion->entry) { c.br(terminal_depth); return true; }
        for (size_t i = 0; i < fusion->depth; ++i)
            if (fusion->path[i] == pc) return false;
        const auto found = fusion->blocks.find(pc);
        if (found == fusion->blocks.end() || !fusion->blocks_left || found->second.instructions > fusion->ir_left)
            return false;
        const size_t code_size = c.b.size(), locals_size = fn.locals.size();
        const size_t blocks_left = fusion->blocks_left, ir_left = fusion->ir_left;
        --fusion->blocks_left;
        fusion->ir_left -= found->second.instructions;
        fusion->path[fusion->depth++] = pc;
        try {
            // IR values and reusable locals belong to one block. Keeping a separate emitter also makes a failed
            // inline attempt reversible without copying the parent's register/local maps.
            Emitter child(L, F, opt, fn, nparams);
            child.fusion = fusion;
            child.terminal_depth = terminal_depth;
            child.emit_block(*found->second.ir, pc);
        } catch (const std::runtime_error &) {
            c.b.resize(code_size);
            fn.locals.resize(locals_size);
            fusion->blocks_left = blocks_left;
            fusion->ir_left = ir_left;
            --fusion->depth;
            return false;  // Keep unsupported/hybrid blocks at their original entry and fault boundary.
        }
        --fusion->depth;
        return true;
    }

    bool inline_leaf(uint64_t pc) {
        if (!L.m64 || !opt.tail_calls || !F.block_func.count(call_return_pc)) return false;
        const auto leaf = F.leaf_block.find(pc);
        if (leaf == F.leaf_block.end()) return false;
        const size_t code_size = c.b.size(), calls_size = c.calls.size(), locals_size = fn.locals.size();
        try {
            Emitter child(L, F, opt, fn, nparams);
            child.inline_return_pc = call_return_pc;
            child.emit_block(*leaf->second, pc);
        } catch (const std::runtime_error &) {
            c.b.resize(code_size);
            c.calls.resize(calls_size);
            fn.locals.resize(locals_size);
            return false;
        }
        return true;
    }

    // ---- terminals
    void dispatch_indirect(bool returning = false) {  // pc is in the state
        if (!opt.tail_calls) { c.ret(); return; }
        if (returning && inline_return_pc) {
            st_load64(abi::kPC); c.i64c(int64_t(inline_return_pc)); c.op(op::i64_eq);
            c.if_(); c.return_call(F.block_func.at(inline_return_pc)); c.end();
        }
        if (L.m64) {
            // Keep the probe in the transferring block: a helper call forces another Wasm frame and reloads vmctx.
            namespace dyn = abi::dyn;
            const uint32_t pc = local(I64), slot = local(I64), entry = local(I64), key = local(I64), target = local(I32);
            st_load64(abi::kPC); c.set(pc);
            c.get(pc); c.i64c(2); c.op(op::i64_shr_u); c.i64c(int64_t(dyn::kHashMul)); c.op(op::i64_mul);
            c.i64c(64 - dyn::kHashBits); c.op(op::i64_shr_u); c.set(slot);
            c.loop();
            c.get(slot); c.i64c(4); c.op(op::i64_shl); c.i64c(int64_t(dyn::kHash)); c.op(op::i64_add); c.tee(entry);
            c.i64_load(); c.tee(key); c.get(pc); c.op(op::i64_eq);
            c.if_();
            c.get(entry); c.i32_load(8); c.tee(target); c.op(op::i32_eqz);
            c.if_(); c.ret(); c.end();
            c.get(target); c.return_call_indirect(F.t_void);
            c.end();
            c.get(key); c.op(op::i64_eqz); c.if_(); c.ret(); c.end();
            c.get(slot); c.i64c(1); c.op(op::i64_add); c.i64c(int64_t(dyn::kHashSlots - 1)); c.op(op::i64_and); c.set(slot);
            c.br(0); c.end();
            c.unreachable();
            return;
        }
        st_load64(abi::kPC);
        c.call(F.lookup);
        c.return_call_indirect(F.t_void);
    }
    void link(uint64_t pc) {
        if (inline_leaf(pc)) return;
        if (fuse(pc)) return;
        auto it = F.block_func.find(pc);
        if (opt.tail_calls && it != F.block_func.end()) { c.return_call(it->second); return; }
        st_store64_imm(abi::kPC, pc);
        if (opt.tail_calls && L.m64) {
            dispatch_indirect();  // another batch's block (or not translated yet): the pc hash table finds it
            return;
        }
        c.ret();
    }
    void term(const IR::Terminal &t) {
        using namespace IR::Term;
        if (auto *l = boost::get<LinkBlock>(&t)) link(pc_of_location(l->next.Value()));
        else if (auto *f = boost::get<LinkBlockFast>(&t)) link(pc_of_location(f->next.Value()));
        else if (boost::get<PopRSBHint>(&t)) dispatch_indirect(true);
        else if (boost::get<FastDispatchHint>(&t)) dispatch_indirect();
        else if (boost::get<ReturnToDispatch>(&t)) c.ret();
        else if (auto *ip = boost::get<Interpret>(&t)) {
            st_store64_imm(abi::kPC, pc_of_location(ip->next.Value()));
            fallback(pc_of_location(ip->next.Value()));
        } else if (auto *cf = boost::get<If>(&t)) {
            cond(cf->if_);
            c.if_(); ++terminal_depth;
            term(cf->then_); c.else_(); term(cf->else_);
            --terminal_depth; c.end();
        } else if (auto *cb = boost::get<CheckBit>(&t)) {
            if (check_bit == ~0u) throw std::runtime_error("CheckBit without SetCheckBit");
            c.get(check_bit);
            c.if_(); ++terminal_depth;
            term(cb->then_); c.else_(); term(cb->else_);
            --terminal_depth; c.end();
        } else if (auto *ch = boost::get<CheckHalt>(&t)) {
            st_load32(abi::kHalt);
            c.if_(); c.ret(); c.end();
            term(ch->else_);
        } else {
            throw std::runtime_error("invalid terminal");
        }
    }
    // the interpreter (hybrid) runs from the pc in the state, or the block is a runtime error (AOT)
    void fallback(uint64_t pc) {
        if (F.interp == ~0u) {
            c.i32c(kMsgUnsupported); c.i64c(int64_t(pc)); c.call(F.die);
            return;
        }
        c.i32c(int32_t(L.state));
        c.i64c(int64_t(uint64_t(L.guest_base) - L.lo));
        c.i64c(int64_t(L.lo));
        c.i64c(int64_t(L.size));
        c.call(F.interp);
        c.if_();
        c.i32c(kMsgInterp); c.i64c(int64_t(pc)); c.call(F.die);
        c.end();
        dispatch_indirect();
    }
};

// ---- runtime helper functions (hand-written WASM)
// umulh, smulh, the four divisions and the byte reversals: pure functions, the same in every mode
void emit_math_helpers(Module &mod, const Funcs &F) {
    auto fn = [&](uint32_t idx) -> Function & { return mod.funcs[idx - mod.imports.size()]; };
    {  // umulh(a, b): high 64 bits of the 128-bit product, from 32-bit halves
        Function &f = fn(F.umulh);
        Code &c = f.code;
        f.locals = {I64, I64, I64, I64, I64};  // 2: p0 3: p1 4: p2 5: p3 6: mid
        auto lo = [&](int l) { c.get(l); c.i64c(0xffffffff); c.op(op::i64_and); };
        auto hi = [&](int l) { c.get(l); c.i64c(32); c.op(op::i64_shr_u); };
        lo(0); lo(1); c.op(op::i64_mul); c.set(2);
        lo(0); hi(1); c.op(op::i64_mul); c.set(3);
        hi(0); lo(1); c.op(op::i64_mul); c.set(4);
        hi(0); hi(1); c.op(op::i64_mul); c.set(5);
        hi(2); lo(3); c.op(op::i64_add); lo(4); c.op(op::i64_add); c.set(6);
        c.get(5); hi(3); c.op(op::i64_add); hi(4); c.op(op::i64_add); hi(6); c.op(op::i64_add);
    }
    {  // smulh(a, b) = umulh(a, b) - (a < 0 ? b : 0) - (b < 0 ? a : 0)
        Code &c = fn(F.smulh).code;
        c.get(0); c.get(1); c.call(F.umulh);
        c.get(0); c.i64c(63); c.op(op::i64_shr_s); c.get(1); c.op(op::i64_and); c.op(op::i64_sub);
        c.get(1); c.i64c(63); c.op(op::i64_shr_s); c.get(0); c.op(op::i64_and); c.op(op::i64_sub);
    }
    // divisions: x / 0 = 0 and INT_MIN / -1 = INT_MIN on arm64; WASM traps on both
    for (int k = 0; k < 4; k++) {
        const bool is64 = k & 1, sgn = k >= 2;
        Code &c = fn(sgn ? (is64 ? F.sdiv64 : F.sdiv32) : (is64 ? F.udiv64 : F.udiv32)).code;
        c.get(1); c.op(is64 ? op::i64_eqz : op::i32_eqz);
        c.if_(); if (is64) c.i64c(0); else c.i32c(0); c.ret(); c.end();
        if (sgn) {
            c.get(1); if (is64) c.i64c(-1); else c.i32c(-1); c.op(is64 ? op::i64_eq : op::i32_eq);
            c.if_(); if (is64) { c.i64c(0); c.get(0); c.op(op::i64_sub); } else { c.i32c(0); c.get(0); c.op(op::i32_sub); } c.ret(); c.end();  // x / -1 = -x (wraps at INT_MIN)
        }
        c.get(0); c.get(1);
        c.op(sgn ? (is64 ? op::i64_div_s : op::i32_div_s) : (is64 ? op::i64_div_u : op::i32_div_u));
    }
    {  // bswap32(x) = (rotl(x, 8) & 0x00ff00ff) | (rotr(x, 8) & 0xff00ff00)
        Code &c = fn(F.bswap32).code;
        c.get(0); c.i32c(8); c.op(op::i32_rotl); c.i32c(0x00ff00ff); c.op(op::i32_and);
        c.get(0); c.i32c(8); c.op(op::i32_rotr); c.i32c(int32_t(0xff00ff00u)); c.op(op::i32_and);
        c.op(op::i32_or);
    }
    {  // bswap64(x) = bswap32(lo) << 32 | bswap32(hi)
        Code &c = fn(F.bswap64).code;
        c.get(0); c.op(op::i32_wrap_i64); c.call(F.bswap32); c.op(op::i64_extend_i32_u); c.i64c(32); c.op(op::i64_shl);
        c.get(0); c.i64c(32); c.op(op::i64_shr_u); c.op(op::i32_wrap_i64); c.call(F.bswap32); c.op(op::i64_extend_i32_u);
        c.op(op::i64_or);
    }
}

void emit_helpers(Module &mod, const Layout &L, const Funcs &F, const BackendOptions &opt, bool hybrid) {
    auto fn = [&](uint32_t idx) -> Function & { return mod.funcs[idx - mod.imports.size()]; };
    {  // die(msg i32, value i64): message + hex value on stderr, exit with the message's status
        Function &f = fn(F.die);
        Code &c = f.code;
        f.locals = {I32, I32};  // 2: i, 3: digit
        const uint32_t iov = L.scratch + 0x10, hex = L.scratch + 0x40, res = L.scratch + 0x20;
        // iov = msgs table entry (ptr, len)
        c.i32c(int32_t(iov)); c.get(0); c.i32c(3); c.op(op::i32_shl); c.i32_load(L.msgs); c.i32_store();
        c.i32c(int32_t(iov + 4)); c.get(0); c.i32c(3); c.op(op::i32_shl); c.i32_load(L.msgs + 4); c.i32_store();
        c.i32c(2); c.i32c(int32_t(iov)); c.i32c(1); c.i32c(int32_t(res)); c.call(F.fd_write); c.drop();
        c.i32c(15); c.set(2);
        c.loop();
        c.get(1); c.op(op::i32_wrap_i64); c.i32c(15); c.op(op::i32_and); c.set(3);
        c.get(2); c.i32c(int32_t(hex));  c.op(op::i32_add);
        c.get(3); c.i32c(48); c.op(op::i32_add); c.get(3); c.i32c(9); c.op(op::i32_gt_u); c.i32c(39); c.op(op::i32_mul); c.op(op::i32_add);
        c.mem(op::i32_store8, 0, 0);
        c.get(1); c.i64c(4); c.op(op::i64_shr_u); c.set(1);
        c.get(2); c.i32c(1); c.op(op::i32_sub); c.tee(2); c.i32c(0); c.op(op::i32_ge_s); c.br_if(0);
        c.end();
        c.i32c(int32_t(hex + 16)); c.i32c('\n'); c.mem(op::i32_store8, 0, 0);
        c.i32c(int32_t(iov)); c.i32c(int32_t(hex)); c.i32_store();
        c.i32c(int32_t(iov + 4)); c.i32c(17); c.i32_store();
        c.i32c(2); c.i32c(int32_t(iov)); c.i32c(1); c.i32c(int32_t(res)); c.call(F.fd_write); c.drop();
        c.get(0); c.i32c(3); c.op(op::i32_shl); c.i32_load(L.msgs + 8 * std::size(kMsgs));  // status table after the entries
        c.call(F.proc_exit);
        c.unreachable();
    }
    {  // ga(addr i64, len i64) -> i32: checked linear address of [addr, addr + len)
        Function &f = fn(F.ga);
        Code &c = f.code;
        f.locals = {I64};
        c.get(0); c.i64c(int64_t(abi::kTbiMask)); c.op(op::i64_and); c.i64c(int64_t(L.lo)); c.op(op::i64_sub); c.tee(2);
        c.i64c(int64_t(L.size)); c.op(op::i64_gt_u);
        c.get(1); c.i64c(int64_t(L.size)); c.get(2); c.op(op::i64_sub); c.op(op::i64_gt_u);
        c.op(op::i32_or);
        c.if_(); c.i32c(kMsgFault); c.get(0); c.call(F.die); c.end();
        c.get(2); c.op(op::i32_wrap_i64); c.i32c(int32_t(L.guest_base)); c.op(op::i32_add);
    }
    {  // svc(imm i32): the XNU syscalls of the runtime layer, the host interface, else an error
        Function &f = fn(F.svc);
        Code &c = f.code;
        f.locals = {I64, I32};  // 1: syscall number, 2: errno
        const uint32_t X = L.state, iov = L.scratch, res = L.scratch + 8;
        auto x = [&](int r) { c.i32c(0); c.i64_load(X + 8 * r); };
        auto set_x0 = [&](auto value) { c.i32c(0); value(); c.i64_store(X); };
        auto carry = [&](bool on) {
            c.i32c(0); c.i32c(0); c.i32_load(X + abi::kNZCV);
            if (on) { c.i32c(1 << 29); c.op(op::i32_or); } else { c.i32c(~(1 << 29)); c.op(op::i32_and); }
            c.i32_store(X + abi::kNZCV);
        };
        c.get(0); c.i32c(0x80); c.op(op::i32_eq);
        c.if_();
        x(16); c.set(1);
        // exit(status)
        c.get(1); c.i64c(1); c.op(op::i64_eq);
        c.if_();
        c.i32c(0); c.i32c(abi::kHaltExit); c.i32_store(X + abi::kHalt);
        c.i32c(0); c.i32c(0); c.i32_load(X); c.i32_store(X + abi::kExitCode);
        c.ret();
        c.end();
        // write(fd, buf, n) / read(fd, buf, n)
        for (int which = 0; which < 2; which++) {
            c.get(1); c.i64c(which == 0 ? 4 : 3); c.op(op::i64_eq);
            c.if_();
            c.i32c(int32_t(iov)); x(1); x(2); c.call(F.ga); c.i32_store();
            c.i32c(int32_t(iov + 4)); x(2); c.op(op::i32_wrap_i64); c.i32_store();
            x(0); c.op(op::i32_wrap_i64); c.i32c(int32_t(iov)); c.i32c(1); c.i32c(int32_t(res));
            c.call(which == 0 ? F.fd_write : F.fd_read);
            c.set(2);
            c.get(2);
            c.if_();
            set_x0([&] { c.i64c(5); });  // EIO
            carry(true);
            c.else_();
            set_x0([&] { c.i32c(int32_t(res)); c.i32_load(); c.op(op::i64_extend_i32_u); });
            carry(false);
            c.end();
            c.ret();
            c.end();
        }
        // getpid
        c.get(1); c.i64c(20); c.op(op::i64_eq);
        c.if_(); set_x0([&] { c.i64c(1); }); carry(false); c.ret(); c.end();
        set_x0([&] { c.i64c(78); });  // ENOSYS
        carry(true);
        c.ret();
        c.end();
        if (F.hostcall != ~0u) {
            c.get(0); c.i32c(int32_t(kHostcallSvc)); c.op(op::i32_eq);
            c.if_(); x(16); c.op(op::i32_wrap_i64); c.i32c(int32_t(L.state)); c.call(F.hostcall); c.ret(); c.end();
        }
        c.i32c(kMsgSvc); c.get(0); c.op(op::i64_extend_i32_u); c.call(F.die);
    }
    {  // lookup(pc i64) -> i32 table index of the block at pc (0: none)
        Function &f = fn(F.lookup);
        Code &c = f.code;
        f.locals = {I64};
        c.get(0); c.i64c(int64_t(L.text_lo)); c.op(op::i64_sub); c.tee(1);
        c.i64c(int64_t(L.text_size)); c.op(op::i64_ge_u);
        c.get(1); c.i64c(3); c.op(op::i64_and); c.op(op::i64_eqz); c.op(op::i32_eqz);
        c.op(op::i32_or);
        c.if_(); c.i32c(0); c.ret(); c.end();
        c.get(1); c.op(op::i32_wrap_i64); c.i32_load(L.lookup);
    }
    emit_math_helpers(mod, F);
    // miss (table element 0): back to the dispatcher, which sees the pc has no block
    (void)fn(F.miss);
    {  // run(): the dispatcher loop
        Function &f = fn(F.run);
        Code &c = f.code;
        f.locals = {I64, I32, I32};  // 0: pc 1: index 2: word
        c.block();
        c.loop();
        c.i32c(0); c.i32_load(L.state + abi::kHalt); c.br_if(1);
        c.i32c(0); c.i64_load(L.state + abi::kPC); c.tee(0);
        c.call(F.lookup); c.tee(1);
        c.if_();
        c.get(1); c.call_indirect(F.t_void);
        c.else_();
        c.get(0); c.i64c(int64_t(abi::kExitPC)); c.op(op::i64_eq);
        c.if_();  // main returned
        c.i32c(0); c.i32c(abi::kHaltExit); c.i32_store(L.state + abi::kHalt);
        c.i32c(0); c.i32c(0); c.i32_load(L.state); c.i32_store(L.state + abi::kExitCode);
        c.br(3);
        c.end();
        if (hybrid) {
            c.i32c(int32_t(L.state)); c.i64c(int64_t(uint64_t(L.guest_base) - L.lo)); c.i64c(int64_t(L.lo)); c.i64c(int64_t(L.size));
            c.call(F.interp);
            c.if_();  // nothing ran: an svc is the runtime layer's, anything else is an error
            c.get(0); c.i64c(4); c.call(F.ga); c.i32_load(); c.tee(2);
            c.i32c(int32_t(0xffe0001fu)); c.op(op::i32_and); c.i32c(int32_t(0xd4000001u)); c.op(op::i32_eq);
            c.if_();
            c.i32c(0); c.get(0); c.i64c(4); c.op(op::i64_add); c.i64_store(L.state + abi::kPC);
            c.get(2); c.i32c(5); c.op(op::i32_shr_u); c.i32c(0xffff); c.op(op::i32_and); c.call(F.svc);
            c.else_();
            c.i32c(kMsgInterp); c.get(0); c.call(F.die);
            c.end();
            c.end();
        } else {
            c.i32c(kMsgNoBlock); c.get(0); c.call(F.die);
        }
        c.end();
        c.br(0);
        c.end();
        c.end();
    }
    (void)opt;
}

}  // namespace

std::vector<uint8_t> emit_module(const MachO &m, const Translation &t, const BackendOptions &opt, BackendStats &stats) {
    const auto t0 = std::chrono::steady_clock::now();
    const bool hybrid = opt.mode != Mode::Aot;
    // ---- memory layout
    Layout L;
    L.rt = hybrid ? 0x01000000u : 0x1000u;  // hybrid: above the interpreter module's own data and stack
    L.state = L.rt;
    L.scratch = L.rt + abi::kScratch;
    L.msgs = L.rt + 0x800;
    L.lookup = L.rt + abi::kLookup;
    L.text_lo = m.text_lo;
    L.text_size = align_up(m.text_hi - m.text_lo, 4);
    L.guest_base = uint32_t(align_up(L.lookup + L.text_size, 0x10000));
    L.lo = m.lo() & ~0xffffull;
    const uint64_t image_end = align_up(m.hi(), 0x10000);
    L.stack_top = image_end + opt.stack_size;
    L.size = L.stack_top + 0x10000 - L.lo;  // + 64 KB of argv/envp above the stack
    if (uint64_t(L.guest_base) + L.size > (4ull << 30)) throw std::runtime_error("guest image too large for wasm32");
    L.pages = uint32_t(align_up(L.guest_base + L.size, 0x10000) / 0x10000);

    Module mod;
    Funcs F;
    F.t_void = mod.type({{}, {}});
    // ---- imports (first function indices)
    F.fd_write = mod.import_func("wasi_snapshot_preview1", "fd_write", {{I32, I32, I32, I32}, {I32}});
    F.fd_read = mod.import_func("wasi_snapshot_preview1", "fd_read", {{I32, I32, I32, I32}, {I32}});
    F.proc_exit = mod.import_func("wasi_snapshot_preview1", "proc_exit", {{I32}, {}});
    for (auto &[pc, b] : t.blocks)
        for (const IR::Inst &i : *b)
            if (i.GetOpcode() == Op::A64CallSupervisor && i.GetArg(0).GetU32() == kHostcallSvc) stats.uses_hostcall = true;
    if (stats.uses_hostcall) F.hostcall = mod.import_func("a64", "hostcall", {{I32, I32}, {}});
    if (hybrid) {
        F.interp = mod.import_func("a64interp", "run_block", {{I32, I64, I64, I64}, {I32}});
        mod.memory_import_module = "a64interp";
        mod.memory_import_field = "memory";
    }
    mod.memory_pages = L.pages;
    mod.globals.push_back({I64, false, int64_t(L.lo), "a64_window_lo"});
    mod.globals.push_back({I64, false, int64_t(L.size), "a64_window_size"});
    mod.globals.push_back({I32, false, int64_t(L.guest_base), "a64_guest_base"});
    mod.globals.push_back({I32, false, int64_t(L.state), "a64_state"});

    // ---- defined functions: helpers, then one per block
    const auto i64i64_i64 = mod.type({{I64, I64}, {I64}}), i32i32_i32 = mod.type({{I32, I32}, {I32}});
    struct H { uint32_t *idx; uint32_t type; const char *name; };
    const H helpers[kHelperCount] = {
        {&F.die, mod.type({{I32, I64}, {}}), "die"}, {&F.ga, mod.type({{I64, I64}, {I32}}), "guest_addr"},
        {&F.svc, mod.type({{I32}, {}}), "svc"}, {&F.lookup, mod.type({{I64}, {I32}}), "lookup"},
        {&F.umulh, i64i64_i64, "umulh"}, {&F.smulh, i64i64_i64, "smulh"}, {&F.udiv32, i32i32_i32, "udiv32"},
        {&F.udiv64, i64i64_i64, "udiv64"}, {&F.sdiv32, i32i32_i32, "sdiv32"}, {&F.sdiv64, i64i64_i64, "sdiv64"},
        {&F.bswap32, mod.type({{I32}, {I32}}), "bswap32"}, {&F.bswap64, mod.type({{I64}, {I64}}), "bswap64"},
        {&F.miss, F.t_void, "miss"}, {&F.run, F.t_void, "run"}, {&F.start, F.t_void, "_start"}};
    for (auto &h : helpers) {
        *h.idx = mod.func_index(mod.funcs.size());
        Function f; f.type = h.type; f.name = h.name;
        mod.funcs.push_back(std::move(f));
    }
    std::vector<uint32_t> lookup(L.text_size / 4, 0);
    mod.table.push_back(F.miss);
    // blocks that get WASM code: all of them, none (interp), or (test of the hybrid path) all but every Nth
    std::vector<std::pair<uint64_t, IR::Block *>> emitted;
    if (opt.mode != Mode::Interp) {
        size_t k = 0;
        for (auto &[pc, b] : t.blocks)
            if (!(opt.drop_every && ++k % opt.drop_every == 0 && pc != m.entry)) emitted.push_back({pc, b.get()});
    }
    stats.dropped_blocks = t.blocks.size() - emitted.size();
    for (auto &[pc, b] : emitted) {
        const uint32_t idx = mod.func_index(mod.funcs.size());
        F.block_func[pc] = idx;
        lookup[(pc - L.text_lo) / 4] = uint32_t(mod.table.size());
        mod.table.push_back(idx);
        Function f; f.type = F.t_void;
        char name[64];
        const Symbol *s = m.symbol_at(pc);
        snprintf(name, sizeof name, "b_%llx%s%s", (unsigned long long)pc, s ? "_" : "", s ? s->name.c_str() : "");
        f.name = name;
        mod.funcs.push_back(std::move(f));
    }
    emit_helpers(mod, L, F, opt, hybrid);

    // ---- blocks
    FusionBlocks fusion_blocks;
    if (block_fusion_enabled(opt)) {
        fusion_blocks.reserve(emitted.size());
        for (auto &[pc, b] : emitted) fusion_blocks.emplace(pc, FusionBlock{b, b->size()});
    }
    for (auto &[pc, b] : emitted) {
        Function &f = mod.funcs[F.block_func[pc] - mod.imports.size()];
        for (const IR::Inst &i : *b) stats.opcodes[IR::GetNameOf(i.GetOpcode())]++;
        Emitter e(L, F, opt, f, 0);
        Fusion fusion{fusion_blocks, pc, {pc}};
        if (block_fusion_enabled(opt)) { e.fusion = &fusion; e.c.loop(); }
        try {
            e.emit_block(*b, pc);
            if (block_fusion_enabled(opt)) e.c.end();
            stats.blocks++;
        } catch (const std::runtime_error &err) {  // whole block falls back (interpreter or runtime error)
            stats.unsupported[err.what()]++;
            stats.fallback_blocks++;
            f.locals.clear();
            f.code.b.clear();
            Emitter fb(L, F, opt, f, 0);
            fb.st_store64_imm(abi::kPC, pc);
            fb.fallback(pc);
        }
    }

    // ---- _start: arguments on the guest stack, registers, run, exit
    {
        // argv strings + pointer arrays at the top of the window: argc, argv[], 0, envp[] = 0, apple[] = 0
        std::vector<uint8_t> args;
        const uint64_t area = L.stack_top;  // guest address of the area (16-aligned)
        std::vector<uint64_t> words{opt.argv.size()};
        std::string strings;
        std::vector<uint64_t> str_off;
        for (auto &a : opt.argv) { str_off.push_back(strings.size()); strings += a; strings += '\0'; }
        const uint64_t ptr_words = 1 + opt.argv.size() + 1 + 1 + 1;
        const uint64_t str_base = area + 8 * ptr_words;
        for (auto o : str_off) words.push_back(str_base + o);
        words.push_back(0); words.push_back(0); words.push_back(0);
        args.resize(8 * words.size() + strings.size());
        std::memcpy(args.data(), words.data(), 8 * words.size());
        std::memcpy(args.data() + 8 * words.size(), strings.data(), strings.size());
        mod.data.push_back({uint32_t(L.guest_base + (area - L.lo)), args});

        Code &c = mod.funcs[F.start - mod.imports.size()].code;
        auto set = [&](uint32_t off, uint64_t v) { c.i32c(0); c.i64c(int64_t(v)); c.i64_store(L.state + off); };
        set(abi::kSP, area);
        if (m.entry_is_main) {
            set(abi::kX + 0, opt.argv.size());
            set(abi::kX + 8, area + 8);
            set(abi::kX + 16, area + 8 * (opt.argv.size() + 2));
            set(abi::kX + 24, area + 8 * (opt.argv.size() + 3));
        }
        set(abi::kX + 30 * 8, abi::kExitPC);
        set(abi::kPC, m.entry);
        c.call(F.run);
        c.i32c(0); c.i32_load(L.state + abi::kExitCode);
        c.call(F.proc_exit);
    }
    mod.func_exports.push_back({"_start", F.start});

    // ---- data: guest segments (without trailing zeros), the lookup table, messages
    for (auto &s : m.segments) {
        size_t n = s.bytes.size();
        while (n && !s.bytes[n - 1]) n--;
        if (!n) continue;
        mod.data.push_back({uint32_t(L.guest_base + (s.vmaddr - L.lo)), std::vector<uint8_t>(s.bytes.begin(), s.bytes.begin() + n)});
    }
    {
        std::vector<uint8_t> lk(lookup.size() * 4);
        std::memcpy(lk.data(), lookup.data(), lk.size());
        mod.data.push_back({L.lookup, lk});
        std::vector<uint8_t> msgs(8 * std::size(kMsgs) + 8 * std::size(kMsgs));
        std::string text;
        for (size_t k = 0; k < std::size(kMsgs); k++) {
            const uint32_t ptr = L.msgs + 0x100 + uint32_t(text.size()), len = uint32_t(strlen(kMsgs[k].text));
            std::memcpy(&msgs[8 * k], &ptr, 4);
            std::memcpy(&msgs[8 * k + 4], &len, 4);
            const uint32_t status = uint32_t(kMsgs[k].status);
            std::memcpy(&msgs[8 * std::size(kMsgs) + 8 * k], &status, 4);
            text += kMsgs[k].text;
        }
        if (8 * 2 * std::size(kMsgs) > 0x100 || 0x100 + text.size() > 0x800) throw std::runtime_error("message area overflow");
        mod.data.push_back({L.msgs, msgs});
        mod.data.push_back({L.msgs + 0x100, std::vector<uint8_t>(text.begin(), text.end())});
    }

    std::vector<uint8_t> bytes = mod.encode();
    for (auto &f : mod.funcs) stats.code_bytes += f.code.size();
    stats.wasm_bytes = bytes.size();
    stats.window_lo = L.lo;
    stats.window_size = L.size;
    stats.guest_base = L.guest_base;
    stats.rt_base = L.rt;
    stats.memory_pages = L.pages;
    stats.emit_ms = std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - t0).count();
    return bytes;
}

// the pure helpers a batch imports from the runtime module ("rt"): their index slot in F, type and export name
struct DynHelper { uint32_t *idx; uint32_t type; const char *name; };
static std::vector<DynHelper> dyn_runtime_helpers(Module &mod, Funcs &F) {
    const auto i64i64_i64 = mod.type({{I64, I64}, {I64}}), i32i32_i32 = mod.type({{I32, I32}, {I32}});
    return {{&F.umulh, i64i64_i64, "umulh"}, {&F.smulh, i64i64_i64, "smulh"}, {&F.udiv32, i32i32_i32, "udiv32"},
            {&F.udiv64, i64i64_i64, "udiv64"}, {&F.sdiv32, i32i32_i32, "sdiv32"}, {&F.sdiv64, i64i64_i64, "sdiv64"},
            {&F.bswap32, mod.type({{I32}, {I32}}), "bswap32"}, {&F.bswap64, mod.type({{I64}, {I64}}), "bswap64"}};
}

// The runtime module of dynamic mode: the helpers every batch imports, compiled once per engine.
std::vector<uint8_t> emit_dyn_runtime() {
    Module mod;
    mod.export_memory = false;
    Funcs F;
    for (const auto &h : dyn_runtime_helpers(mod, F)) {
        *h.idx = mod.func_index(mod.funcs.size());
        Function f; f.type = h.type; f.name = h.name;
        mod.funcs.push_back(std::move(f));
        mod.func_exports.push_back({h.name, *h.idx});
    }
    emit_math_helpers(mod, F);
    return mod.encode();
}

// ---- dynamic mode: one module per batch of blocks, translated while the program runs (a64sim)
DynModule emit_dyn_module(const std::vector<std::pair<uint64_t, IR::Block *>> &blocks, const BackendOptions &opt,
                          size_t entry_blocks) {
    namespace dyn = abi::dyn;
    Layout L;
    L.m64 = true;
    L.state = uint32_t(dyn::kState);
    Module mod;
    mod.memory64 = true;
    mod.memory_import_module = "env";
    mod.memory_import_field = "memory";
    mod.memory_pages = dyn::kWindowHi / 0x10000;
    mod.export_memory = false;
    mod.table_import_module = "env";
    mod.table_import_field = "table";
    mod.table_base_import_module = "env";
    mod.table_base_import_field = "table_base";
    Funcs F;
    F.t_void = mod.type({{}, {}});
    F.die = mod.import_func("a64", "die", {{I32, I64}, {}});
    F.svc = mod.import_func("a64", "svc", {{I32}, {}});
    F.cntpct = mod.import_func("a64", "cntpct", {{}, {I64}});
    F.vop = mod.import_func("a64", "vop", {{I32, V128, V128}, {V128}});
    F.crc32 = mod.import_func("a64", "crc32", {{I32, I32, I64}, {I32}});
    F.fph = mod.import_func("a64", "fp", {{I32, I64, I64, I64}, {I64}});
    F.fpv = mod.import_func("a64", "fpv", {{I32, V128, V128, V128}, {V128}});
    F.vint = mod.import_func("a64", "vint", {{I32, V128, V128}, {V128}});
    if (opt.lazy_cache) F.pagein = mod.import_func("a64", "pagein", {{I64, I32}, {}});
    // umulh .. bswap64 live once in the runtime module (emit_dyn_runtime), avoiding their compilation per batch.
    for (const auto &h : dyn_runtime_helpers(mod, F)) *h.idx = mod.import_func("rt", h.name, mod.types[h.type]);
    DynModule out;
    for (size_t k = entry_blocks; k < blocks.size(); ++k) F.leaf_block.emplace(blocks[k].first, blocks[k].second);
    for (size_t k = 0; k < std::min(entry_blocks, blocks.size()); ++k) {
        auto [pc, b] = blocks[k];
        F.block_func[pc] = mod.func_index(mod.funcs.size());
        mod.table.push_back(F.block_func[pc]);
        out.pcs.push_back(pc);
        Function f; f.type = F.t_void;
        f.code.track_calls = true;
        char name[32];
        snprintf(name, sizeof name, "b_%llx", (unsigned long long)pc);
        f.name = name;
        mod.funcs.push_back(std::move(f));
    }
    FusionBlocks fusion_blocks;
    if (block_fusion_enabled(opt)) {
        fusion_blocks.reserve(blocks.size());
        for (auto &[pc, b] : blocks) fusion_blocks.emplace(pc, FusionBlock{b, b->size()});
    }
    for (size_t k = 0; k < std::min(entry_blocks, blocks.size()); ++k) {
        auto [pc, b] = blocks[k];
        Function &f = mod.funcs[F.block_func[pc] - mod.imports.size()];
        Emitter e(L, F, opt, f, 0);
        Fusion fusion{fusion_blocks, pc, {pc}};
        if (block_fusion_enabled(opt)) { e.fusion = &fusion; e.c.loop(); }
        try {
            e.emit_block(*b, pc);
            if (block_fusion_enabled(opt)) e.c.end();
        } catch (const std::runtime_error &err) {  // the block stops the run with its pc; the host reports the opcode
            out.unsupported.push_back({pc, err.what()});
            f.locals.clear();
            f.code.b.clear();
            f.code.calls.clear();
            f.code.i32c(kMsgUnsupported); f.code.i64c(int64_t(pc)); f.code.call(F.die);
        }
    }
    // Wasmtime emits host-call trampolines for declared signatures even when their imports are unused.
    // Compact both imports and types after emission, retaining only the calls this batch actually makes.
    mod.prune_unused_imports();
    out.wasm = mod.encode();
    return out;
}

}  // namespace a64wasm
