// Native cold-block tier for a64sim. Faults and unsupported instructions return to its Wasm translator.
#include <cstring>

#include "abi.h"
#include "dynarmic/backend/x64/a64_interp.h"
#include "dynarmic/backend/x64/a64_jitstate.h"
#include "dynarmic/interface/A64/config.h"

namespace {
using namespace Dynarmic;
namespace abi = a64wasm::abi;
struct Fault {};

struct Memory final : A64::UserCallbacks {
    uint8_t *base = nullptr;
    // A pair store must not leave half an instruction committed if its second access faults.
    struct Write { uint8_t *dst; uint8_t value[16]; size_t size; } writes[2];
    size_t pending = 0;

    uint8_t *at(uint64_t address, size_t size) const {
        const uint64_t guest = address & abi::kTbiMask;
        if (guest < abi::dyn::kWindowLo || guest > abi::dyn::kWindowHi - size) throw Fault{};
        return base + guest;
    }
    void commit() {
        for (size_t i = 0; i < pending; ++i) std::memcpy(writes[i].dst, writes[i].value, writes[i].size);
        pending = 0;
    }
    template <typename T> T read(uint64_t address) const {
        T value;
        std::memcpy(&value, at(address, sizeof value), sizeof value);
        return value;
    }
    template <typename T> void write(uint64_t address, T value) {
        uint8_t *dst = at(address, sizeof value);
        Write &w = writes[pending++];
        w.dst = dst;
        w.size = sizeof value;
        std::memcpy(w.value, &value, sizeof value);
    }
    std::optional<uint32_t> MemoryReadCode(uint64_t address) override {
        commit(); // The preceding instruction has completed, including its register writeback.
        if (address < abi::dyn::kWindowLo || address > abi::dyn::kWindowHi - 4) return std::nullopt;
        return read<uint32_t>(address);
    }
    uint8_t MemoryRead8(uint64_t a) override { return read<uint8_t>(a); }
    uint16_t MemoryRead16(uint64_t a) override { return read<uint16_t>(a); }
    uint32_t MemoryRead32(uint64_t a) override { return read<uint32_t>(a); }
    uint64_t MemoryRead64(uint64_t a) override { return read<uint64_t>(a); }
    A64::Vector MemoryRead128(uint64_t a) override { return read<A64::Vector>(a); }
    void MemoryWrite8(uint64_t a, uint8_t v) override { write(a, v); }
    void MemoryWrite16(uint64_t a, uint16_t v) override { write(a, v); }
    void MemoryWrite32(uint64_t a, uint32_t v) override { write(a, v); }
    void MemoryWrite64(uint64_t a, uint64_t v) override { write(a, v); }
    void MemoryWrite128(uint64_t a, A64::Vector v) override { write(a, v); }
    // InterpretBlock stops before instructions requiring these callbacks.
    void InterpreterFallback(uint64_t, size_t) override {}
    void CallSVC(uint32_t) override {}
    void ExceptionRaised(uint64_t, A64::Exception) override {}
    void AddTicks(uint64_t) override {}
    uint64_t GetTicksRemaining() override { return ~0ull; }
    uint64_t GetCNTPCT() override { return 0; }
};
}

// Returns 0 after a branch, 1 when translation must resume at the saved PC. No C++ exceptions cross the FFI.
extern "C" int a64sim_interp_block(uint8_t *base) {
    namespace abi = a64wasm::abi;
    using namespace Dynarmic::Backend::X64;
    // Guest processes run on distinct host threads; no callbacks reenter the interpreter.
    thread_local A64JitState st;
    Memory mem;
    mem.base = base;
    uint8_t *state = base + abi::dyn::kState;
    std::memcpy(st.reg.data(), state + abi::kX, 31 * 8);
    std::memcpy(&st.sp, state + abi::kSP, 8);
    std::memcpy(&st.pc, state + abi::kPC, 8);
    uint32_t nzcv;
    std::memcpy(&nzcv, state + abi::kNZCV, 4);
    st.cpsr_nzcv = NZCV::ToX64(nzcv);
    std::memcpy(st.vec.data(), state + abi::kQ, 32 * 16);
    size_t executed = 0;
    int fallback = 1;
    try {
        fallback = InterpretBlock(st, &mem, 1024, executed) == InterpStop::Unsupported;
        mem.commit();
    } catch (const Fault &) {
        // The current instruction has not committed its registers; discard its pending stores.
    }
    std::memcpy(state + abi::kX, st.reg.data(), 31 * 8);
    std::memcpy(state + abi::kSP, &st.sp, 8);
    std::memcpy(state + abi::kPC, &st.pc, 8);
    nzcv = NZCV::FromX64(st.cpsr_nzcv);
    std::memcpy(state + abi::kNZCV, &nzcv, 4);
    std::memcpy(state + abi::kQ, st.vec.data(), 32 * 16);
    return fallback;
}
