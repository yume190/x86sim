// a64wasm: dynamic translation C API (include/a64wasm_dyn.h).
#include "a64wasm_dyn.h"

#include <algorithm>
#include <cstring>
#include <deque>
#include <set>
#include <stdexcept>
#include <string>
#include <unordered_map>

#include "dynarmic/common/crypto/aes.h"
#include "dynarmic/common/crypto/crc32.h"
#include "dynarmic/common/crypto/sm4.h"
#include "dynarmic/common/fp/fpcr.h"
#include "dynarmic/common/fp/fpsr.h"
#include "dynarmic/common/fp/op.h"
#include "dynarmic/common/fp/op/FPCompare.h"
#include "dynarmic/common/fp/op/FPHalf.h"
#include "dynarmic/common/math_util.h"
#include "dynarmic/ir/basic_block.h"
#include "dynarmic/ir/microinstruction.h"
#include "dynarmic/ir/opcodes.h"
#include "dynarmic/ir/terminal.h"
#include "translate.h"
#include "wasm_backend.h"

using namespace a64wasm;

struct a64wasm_batch {
    DynModule m;
    size_t guest_insns = 0;
    std::string error;
};

extern "C" a64wasm_batch *a64wasm_translate(void *ctx, a64wasm_read32_fn read32, uint64_t pc, uint32_t max_blocks,
                                            int checked) {
    auto *out = new a64wasm_batch;
    try {
        const auto read_code = [&](uint64_t a) -> std::optional<uint32_t> {
            uint32_t w;
            if ((a & 3) || !read32(ctx, a, &w)) return std::nullopt;
            return w;
        };
        std::vector<std::unique_ptr<Dynarmic::IR::Block>> owned;
        std::vector<std::pair<uint64_t, Dynarmic::IR::Block *>> blocks;
        std::deque<uint64_t> work{pc};
        std::set<uint64_t> seen{pc};
        std::vector<uint64_t> callees;
        // Discover the caller before adding bounded single-block leaf callees. Neither phase consults the host's
        // translated-PC set: the batch remains a pure function of its instruction words.
        while (!work.empty() && blocks.size() < max_blocks) {
            const uint64_t at = work.front();
            work.pop_front();
            uint32_t probe;
            if (at != pc && !read32(ctx, at, &probe)) continue;  // a successor outside readable memory: never entered
            owned.push_back(translate_block(at, read_code, true));
            Dynarmic::IR::Block &b = *owned.back();
            blocks.push_back({at, &b});
            out->guest_insns += b.CycleCount();
            std::vector<uint64_t> next;
            static_successors(b, next, false, &callees);
            for (uint64_t n : next) {
                if (n & 3 || !seen.insert(n).second) continue;
                work.push_back(n);
            }
        }
        const size_t entry_blocks = blocks.size();
        size_t leaf_blocks = 0, leaf_insns = 0;
        for (uint64_t at : callees) {
            if (leaf_blocks == 4 || leaf_insns == 24 || blocks.size() == max_blocks) break;
            if ((at & 3) || !seen.insert(at).second) continue;
            // Avoid translating a large speculative block: an admitted leaf ends in BR or RET within eight words.
            bool small = false;
            for (uint64_t offset = 0; offset < 32; offset += 4) {
                const auto word = read_code(at + offset);
                if (!word) break;
                if ((*word & 0xfffffc1f) == 0xd65f0000 || (*word & 0xfffffc1f) == 0xd61f0000) { small = true; break; }
            }
            if (!small) continue;
            auto leaf = translate_block(at, read_code, true);
            const auto &terminal = leaf->GetTerminal();
            if ((!boost::get<Dynarmic::IR::Term::PopRSBHint>(&terminal) &&
                 !boost::get<Dynarmic::IR::Term::FastDispatchHint>(&terminal)) ||
                leaf->CycleCount() > 8 || leaf->CycleCount() > 24 - leaf_insns) continue;
            bool calls = false;
            for (const auto &inst : *leaf) calls |= inst.GetOpcode() == Dynarmic::IR::Opcode::PushRSB;
            if (calls) continue;
            ++leaf_blocks;
            leaf_insns += leaf->CycleCount();
            out->guest_insns += leaf->CycleCount();
            blocks.push_back({at, leaf.get()});
            owned.push_back(std::move(leaf));
        }
        BackendOptions opt;
        opt.lazy_cache = (checked & 2) != 0;
        opt.checked_memory = checked != 0;
        out->m = emit_dyn_module(blocks, opt, entry_blocks);
    } catch (const std::exception &e) {
        out->error = e.what();
    }
    return out;
}

extern "C" const uint8_t *a64wasm_runtime_wasm(size_t *len) {
    static const std::vector<uint8_t> wasm = emit_dyn_runtime();
    *len = wasm.size();
    return wasm.data();
}
extern "C" const uint8_t *a64wasm_batch_wasm(const a64wasm_batch *b, size_t *len) {
    *len = b->m.wasm.size();
    return b->m.wasm.data();
}
extern "C" size_t a64wasm_batch_blocks(const a64wasm_batch *b) { return b->m.pcs.size(); }
extern "C" uint64_t a64wasm_batch_pc(const a64wasm_batch *b, size_t i) { return b->m.pcs.at(i); }
extern "C" size_t a64wasm_batch_guest_insns(const a64wasm_batch *b) { return b->guest_insns; }
extern "C" size_t a64wasm_batch_unsupported(const a64wasm_batch *b) { return b->m.unsupported.size(); }
extern "C" uint64_t a64wasm_batch_unsupported_pc(const a64wasm_batch *b, size_t i) { return b->m.unsupported.at(i).first; }
extern "C" const char *a64wasm_batch_unsupported_op(const a64wasm_batch *b, size_t i) { return b->m.unsupported.at(i).second.c_str(); }
extern "C" const char *a64wasm_batch_error(const a64wasm_batch *b) { return b->error.empty() ? nullptr : b->error.c_str(); }
extern "C" void a64wasm_batch_free(a64wasm_batch *b) { delete b; }

extern "C" void a64wasm_vop(int op, const uint8_t a[16], const uint8_t *b, uint8_t out[16]) {
    namespace AES = Dynarmic::Common::Crypto::AES;
    auto clmul = [](uint64_t x, uint64_t y, int bits) {  // carry-less product of two bits-wide values
        unsigned __int128 r = 0;
        for (int k = 0; k < bits; k++)
            if (y >> k & 1) r ^= (unsigned __int128)x << k;
        return r;
    };
    if (op == 7) {  // SM4 S-box on every byte
        for (int k = 0; k < 16; k++) out[k] = Dynarmic::Common::Crypto::SM4::AccessSubstitutionBox(a[k]);
        return;
    }
    if (op >= 4) {  // PMULL (64 -> 128 of the lower halves), PMUL (bytes, low 8 bits), PMULL (8 lower bytes -> 16)
        uint64_t lo[2], lb[2];
        std::memcpy(lo, a, 16);
        std::memcpy(lb, b, 16);
        if (op == 4) {
            const unsigned __int128 r = clmul(lo[0], lb[0], 64);
            std::memcpy(out, &r, 16);
        } else if (op == 5) {
            for (int k = 0; k < 16; k++) out[k] = uint8_t(clmul(a[k], b[k], 8));
        } else {
            for (int k = 0; k < 8; k++) {
                const uint16_t r = uint16_t(clmul(a[k], b[k], 8));
                std::memcpy(out + 2 * k, &r, 2);
            }
        }
        return;
    }
    AES::State in, r{};
    std::copy(a, a + 16, in.begin());
    switch (op) {
    case 0: AES::DecryptSingleRound(r, in); break;
    case 1: AES::EncryptSingleRound(r, in); break;
    case 2: AES::InverseMixColumns(r, in); break;
    case 3: AES::MixColumns(r, in); break;
    }
    std::copy(r.begin(), r.end(), out);
}
extern "C" uint32_t a64wasm_crc32(int op, uint32_t crc, uint64_t value) {
    namespace C = Dynarmic::Common::Crypto::CRC32;
    const int len = 1 << (op & 3);
    return op & 4 ? C::ComputeCRC32Castagnoli(crc, value, len) : C::ComputeCRC32ISO(crc, value, len);
}

extern "C" uint64_t a64wasm_fp(uint32_t op, uint64_t a, uint64_t b, uint64_t c, uint32_t fpcr_bits, uint32_t *fpsr_out) {
    using namespace Dynarmic;
    const FP::FPCR fpcr{fpcr_bits};
    FP::FPSR fpsr{0};
    const unsigned kind = op & 0xff, from = (op >> 8) & 3, to = (op >> 10) & 3, fbits = (op >> 16) & 0x7f;
    const auto encoded_rounding = static_cast<FP::RoundingMode>((op >> 12) & 7);
    const auto rounding = encoded_rounding == FP::RoundingMode::Current ? fpcr.RMode() : encoded_rounding;
    const bool flag = op >> 15 & 1;
    // the operation on one FP width (u16 / u32 / u64)
    auto sized = [&](auto f) -> uint64_t {
        switch (from) {
        case 0: return f(uint16_t{});
        case 1: return f(uint32_t{});
        default: return f(uint64_t{});
        }
    };
    uint64_t r = 0;
    switch (kind) {
    case A64WASM_FP_MULADD: r = sized([&](auto t) -> uint64_t { using T = decltype(t); return FP::FPMulAdd<T>(T(a), T(b), T(c), fpcr, fpsr); }); break;
    case A64WASM_FP_MULSUB: r = sized([&](auto t) -> uint64_t { using T = decltype(t); return FP::FPMulSub<T>(T(a), T(b), T(c), fpcr, fpsr); }); break;
    case A64WASM_FP_RECPE: r = sized([&](auto t) -> uint64_t { using T = decltype(t); return FP::FPRecipEstimate<T>(T(a), fpcr, fpsr); }); break;
    case A64WASM_FP_RSQRTE: r = sized([&](auto t) -> uint64_t { using T = decltype(t); return FP::FPRSqrtEstimate<T>(T(a), fpcr, fpsr); }); break;
    case A64WASM_FP_RECPS: r = sized([&](auto t) -> uint64_t { using T = decltype(t); return FP::FPRecipStepFused<T>(T(a), T(b), fpcr, fpsr); }); break;
    case A64WASM_FP_RSQRTS: r = sized([&](auto t) -> uint64_t { using T = decltype(t); return FP::FPRSqrtStepFused<T>(T(a), T(b), fpcr, fpsr); }); break;
    case A64WASM_FP_RECPX: r = sized([&](auto t) -> uint64_t { using T = decltype(t); return FP::FPRecipExponent<T>(T(a), fpcr, fpsr); }); break;
    case A64WASM_FP_ROUNDINT: r = sized([&](auto t) -> uint64_t { using T = decltype(t); return FP::FPRoundInt<T>(T(a), fpcr, rounding, flag, fpsr); }); break;
    case A64WASM_FP_TOFIXED:
        r = sized([&](auto t) -> uint64_t { using T = decltype(t); return FP::FPToFixed<T>(size_t(16) << to, T(a), fbits, flag, fpcr, rounding, fpsr); });
        if (to < 2) r &= (1ull << (16 << to)) - 1;
        break;
    case A64WASM_FP_CONVERT:
        if (from == 0 && to == 1) r = FP::FPConvert<uint32_t, uint16_t>(uint16_t(a), fpcr, rounding, fpsr);
        else if (from == 0 && to == 2) r = FP::FPConvert<uint64_t, uint16_t>(uint16_t(a), fpcr, rounding, fpsr);
        else if (from == 1 && to == 0) r = FP::FPConvert<uint16_t, uint32_t>(uint32_t(a), fpcr, rounding, fpsr);
        else if (from == 1 && to == 2) r = FP::FPConvert<uint64_t, uint32_t>(uint32_t(a), fpcr, rounding, fpsr);
        else if (from == 2 && to == 0) r = FP::FPConvert<uint16_t, uint64_t>(a, fpcr, rounding, fpsr);
        else if (from == 2 && to == 1) r = FP::FPConvert<uint32_t, uint64_t>(a, fpcr, rounding, fpsr);
        break;
    case A64WASM_FP_ADD: r = FP::FPAdd16(u16(a), u16(b), fpcr, fpsr); break;
    case A64WASM_FP_SUB: r = FP::FPSub16(u16(a), u16(b), fpcr, fpsr); break;
    case A64WASM_FP_MUL: r = FP::FPMul16(u16(a), u16(b), fpcr, fpsr); break;
    case A64WASM_FP_DIV: r = FP::FPDiv16(u16(a), u16(b), fpcr, fpsr); break;
    case A64WASM_FP_SQRT: r = FP::FPSqrt16(u16(a), fpcr, fpsr); break;
    case A64WASM_FP_MIN: r = FP::FPMin16(u16(a), u16(b), fpcr, fpsr); break;
    case A64WASM_FP_MAX: r = FP::FPMax16(u16(a), u16(b), fpcr, fpsr); break;
    case A64WASM_FP_MINNUM: r = FP::FPMinNumeric16(u16(a), u16(b), fpcr, fpsr); break;
    case A64WASM_FP_MAXNUM: r = FP::FPMaxNumeric16(u16(a), u16(b), fpcr, fpsr); break;
    case A64WASM_FP_MULX: r = FP::FPMulX16(u16(a), u16(b), fpcr, fpsr); break;
    case A64WASM_FP_CMPGT: r = FP::FPGreater16(u16(a), u16(b), fpcr, fpsr); break;
    case A64WASM_FP_CMPGE: r = FP::FPGreaterEqual16(u16(a), u16(b), fpcr, fpsr); break;
    case A64WASM_FP_COMPARE: r = FP::FPCompare16(u16(a), u16(b), flag, fpcr, fpsr); break;
    case A64WASM_FP_FROMFIXED: r = FP::FPFixedToHalf(a, 16u << from, flag, fbits, rounding, fpcr, fpsr); break;
    case A64WASM_FP_CMPEQ:
        if (from == 0) r = FP::FPEqual16(u16(a), u16(b), fpcr, fpsr);
        else r = sized([&](auto t) -> uint64_t { using T = decltype(t); return FP::FPCompareEQ<T>(T(a), T(b), fpcr, fpsr) ? ~0ull : 0; });
        break;
    }
    *fpsr_out |= fpsr.Value();
    return r;
}
extern "C" void a64wasm_fpv(uint32_t op, const uint8_t a[16], const uint8_t b[16], const uint8_t c[16], uint8_t out[16],
                            uint32_t fpcr, uint32_t *fpsr) {
    const size_t fw = 2u << ((op >> 8) & 3), tw = 2u << ((op >> 10) & 3);  // lane bytes of operands and result
    const size_t lanes = (op & 0xff) == A64WASM_FP_CONVERT ? 4 : 16 / fw;    // half <-> single: the lower 4 halves
    uint8_t r[16] = {};
    for (size_t k = 0; k < lanes; k++) {
        uint64_t x = 0, y = 0, z = 0;
        std::memcpy(&x, a + k * fw, fw);
        std::memcpy(&y, b + k * fw, fw);
        std::memcpy(&z, c + k * fw, fw);
        const uint64_t v = a64wasm_fp(op, x, y, z, fpcr, fpsr);
        std::memcpy(r + k * tw, &v, tw);
    }
    std::memcpy(out, r, 16);
}

extern "C" int a64wasm_vint(uint32_t op, const uint8_t a[16], const uint8_t b[16], uint8_t out[16]) {
    using i128 = __int128;
    const unsigned kind = op & 0xff, e = (op >> 8) & 3, imm = (op >> 16) & 0xff;
    const unsigned w = 8u << e;
    const size_t lb = size_t(1) << e, n = 16 >> e;
    const i128 smax = (i128(1) << (w - 1)) - 1, smin = -(i128(1) << (w - 1)), umax = (i128(1) << w) - 1;
    auto lane = [&](const uint8_t *v, size_t k) { uint64_t x = 0; std::memcpy(&x, v + k * lb, lb); return x; };
    auto sext = [&](uint64_t x, unsigned bits) { return i128(int64_t(x << (64 - bits)) >> (64 - bits)); };
    int qc = 0;
    auto sat = [&](i128 v, i128 lo, i128 hi) {
        if (v < lo) { qc = 1; return lo; }
        if (v > hi) { qc = 1; return hi; }
        return v;
    };
    uint8_t r[16] = {};
    auto put = [&](size_t k, i128 v, size_t bytes) { const uint64_t x = uint64_t(v); std::memcpy(r + k * bytes, &x, bytes); };
    for (size_t k = 0; k < n; k++) {
        const uint64_t ua = lane(a, k), ub = lane(b, k);
        const i128 sa = sext(ua, w), sb = sext(ub, w);
        const int shift = int(int8_t(ub & 0xff));  // register shifts: the signed low byte of b's lane
        switch (kind) {
        case A64WASM_VI_SQADD: put(k, sat(sa + sb, smin, smax), lb); break;
        case A64WASM_VI_SQSUB: put(k, sat(sa - sb, smin, smax), lb); break;
        case A64WASM_VI_UQADD: put(k, sat(i128(ua) + ub, 0, umax), lb); break;
        case A64WASM_VI_UQSUB: put(k, sat(i128(ua) - ub, 0, umax), lb); break;
        case A64WASM_VI_SQABS: put(k, sat(sa < 0 ? -sa : sa, smin, smax), lb); break;
        case A64WASM_VI_SQNEG: put(k, sat(-sa, smin, smax), lb); break;
        case A64WASM_VI_SUQADD: put(k, sat(sb + i128(ua), smin, smax), lb); break;  // b (Vd) signed += a (Vn) unsigned
        case A64WASM_VI_USQADD: put(k, sat(i128(ub) + sa, 0, umax), lb); break;     // b (Vd) unsigned += a (Vn) signed
        case A64WASM_VI_SQDMULH: put(k, sat((2 * sa * sb) >> w, smin, smax), lb); break;
        case A64WASM_VI_SQRDMULH: put(k, sat((2 * sa * sb + (i128(1) << (w - 1))) >> w, smin, smax), lb); break;
        case A64WASM_VI_SQDMULL:  // the lanes of the lower 64 bits, products twice as wide
            if (k < n / 2) put(k, sat(2 * sa * sb, -(i128(1) << (2 * w - 1)), (i128(1) << (2 * w - 1)) - 1), 2 * lb);
            break;
        case A64WASM_VI_SQXTN: put(k, sat(sa, -(i128(1) << (w / 2 - 1)), (i128(1) << (w / 2 - 1)) - 1), lb / 2); break;
        case A64WASM_VI_SQXTUN: put(k, sat(sa, 0, (i128(1) << (w / 2)) - 1), lb / 2); break;
        case A64WASM_VI_UQXTN: put(k, sat(i128(ua), 0, (i128(1) << (w / 2)) - 1), lb / 2); break;
        case A64WASM_VI_SQSHL: case A64WASM_VI_UQSHL: {  // saturating left shift; right shifts truncate
            const bool s = kind == A64WASM_VI_SQSHL;
            const i128 v = s ? sa : i128(ua);
            i128 x;
            if (shift >= 0) x = v == 0 ? 0 : shift >= int(w) ? (v < 0 ? smin - 1 : umax + 1) : v << shift;
            else x = v >> std::min(-shift, int(w));
            put(k, s ? sat(x, smin, smax) : sat(x, 0, umax), lb);
            break;
        }
        case A64WASM_VI_SQSHLU: put(k, sat(sa << imm, 0, umax), lb); break;  // SQSHLU #imm: signed in, unsigned out
        case A64WASM_VI_SRSHL: case A64WASM_VI_URSHL: {  // rounding shift, no saturation: the low w bits
            const i128 v = kind == A64WASM_VI_SRSHL ? sa : i128(ua);
            if (shift >= 0) put(k, shift >= int(w) ? 0 : v << shift, lb);
            else { const int m = std::min(-shift, int(w) + 1); put(k, (v + (i128(1) << (m - 1))) >> m, lb); }
            break;
        }
        case A64WASM_VI_URECPE:
            put(k, ua & 0x80000000u ? i128((0x100u | Dynarmic::Common::RecipEstimate(ua >> 23)) << 23) : 0xffffffff, lb);
            break;
        case A64WASM_VI_URSQRTE:
            put(k, ua & 0xc0000000u ? i128((0x100u | Dynarmic::Common::RecipSqrtEstimate(ua >> 23)) << 23) : 0xffffffff, lb);
            break;
        }
    }
    std::memcpy(out, r, 16);
    return qc;
}
