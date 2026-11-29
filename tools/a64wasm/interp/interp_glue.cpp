// a64wasm: see interp_glue.h. No allocation: in wasm32 the interpreter shares its linear memory with the translated
// module, whose runtime area starts at 16 MB (wasm_backend.cpp), so this module must not grow a heap into it.
#include "interp_glue.h"

#include <cstring>
#include <new>

#include "abi.h"
#include "dynarmic/backend/x64/a64_interp.h"
#include "dynarmic/backend/x64/a64_jitstate.h"
#include "dynarmic/backend/x64/nzcv_util.h"
#include "dynarmic/interface/A64/config.h"

using namespace Dynarmic;
namespace abi = a64wasm::abi;

namespace {

struct Mem final : A64::UserCallbacks {
    uint64_t delta = 0, lo = 0, size = 0;
    uint8_t *at(uint64_t a, uint64_t n) const {
        const uint64_t g = (a & abi::kTbiMask) - lo;
        if (g > size - n) a64interp_fault(a);
        return reinterpret_cast<uint8_t *>(static_cast<uintptr_t>((a & abi::kTbiMask) + delta));
    }
    template <typename T> T rd(uint64_t a) const { T v; std::memcpy(&v, at(a, sizeof v), sizeof v); return v; }
    template <typename T> void wr(uint64_t a, T v) const { std::memcpy(at(a, sizeof v), &v, sizeof v); }

    std::optional<uint32_t> MemoryReadCode(uint64_t a) override {
        const uint64_t g = (a & abi::kTbiMask) - lo;
        if (g > size - 4) return std::nullopt;
        return rd<uint32_t>(a);
    }
    uint8_t MemoryRead8(uint64_t a) override { return rd<uint8_t>(a); }
    uint16_t MemoryRead16(uint64_t a) override { return rd<uint16_t>(a); }
    uint32_t MemoryRead32(uint64_t a) override { return rd<uint32_t>(a); }
    uint64_t MemoryRead64(uint64_t a) override { return rd<uint64_t>(a); }
    A64::Vector MemoryRead128(uint64_t a) override { return rd<A64::Vector>(a); }
    void MemoryWrite8(uint64_t a, uint8_t v) override { wr(a, v); }
    void MemoryWrite16(uint64_t a, uint16_t v) override { wr(a, v); }
    void MemoryWrite32(uint64_t a, uint32_t v) override { wr(a, v); }
    void MemoryWrite64(uint64_t a, uint64_t v) override { wr(a, v); }
    void MemoryWrite128(uint64_t a, A64::Vector v) override { wr(a, v); }
    // the interpreter stops before these (svc, exceptions, timers): never called
    void InterpreterFallback(uint64_t, size_t) override {}
    void CallSVC(uint32_t) override {}
    void ExceptionRaised(uint64_t, A64::Exception) override {}
    void AddTicks(uint64_t) override {}
    uint64_t GetTicksRemaining() override { return ~0ull; }
    uint64_t GetCNTPCT() override { return 0; }
};

// constructed on the first call, not by a static constructor: the wasm32 module has no entry point that would run
// one (a reactor whose _initialize the embedder may not call)
alignas(Mem) unsigned char g_mem_buf[sizeof(Mem)];
alignas(Backend::X64::A64JitState) unsigned char g_st_buf[sizeof(Backend::X64::A64JitState)];
bool g_ready;

}  // namespace

#ifdef __wasm__
#define A64_EXPORT __attribute__((export_name("run_block")))
#else
#define A64_EXPORT
#endif
extern "C" A64_EXPORT int a64interp_run_block(uint8_t *state, uint64_t delta, uint64_t lo, uint64_t size) {
    if (!g_ready) {
        new (g_mem_buf) Mem;
        new (g_st_buf) Backend::X64::A64JitState;
        g_ready = true;
    }
    Mem &g_mem = *std::launder(reinterpret_cast<Mem *>(g_mem_buf));
    Backend::X64::A64JitState &g_st = *std::launder(reinterpret_cast<Backend::X64::A64JitState *>(g_st_buf));
    g_mem.delta = delta;
    g_mem.lo = lo;
    g_mem.size = size;
    std::memcpy(g_st.reg.data(), state + abi::kX, 31 * 8);
    std::memcpy(&g_st.sp, state + abi::kSP, 8);
    std::memcpy(&g_st.pc, state + abi::kPC, 8);
    uint32_t nzcv;
    std::memcpy(&nzcv, state + abi::kNZCV, 4);
    g_st.cpsr_nzcv = Backend::X64::NZCV::ToX64(nzcv);
    std::memcpy(g_st.vec.data(), state + abi::kQ, 32 * 16);
    size_t executed = 0;
    Backend::X64::InterpretBlock(g_st, &g_mem, 1u << 20, executed);
    if (!executed) return 1;
    std::memcpy(state + abi::kX, g_st.reg.data(), 31 * 8);
    std::memcpy(state + abi::kSP, &g_st.sp, 8);
    std::memcpy(state + abi::kPC, &g_st.pc, 8);
    nzcv = Backend::X64::NZCV::FromX64(g_st.cpsr_nzcv);
    std::memcpy(state + abi::kNZCV, &nzcv, 4);
    std::memcpy(state + abi::kQ, g_st.vec.data(), 32 * 16);
    return 0;
}

#ifdef __wasm__
#include <wasi/api.h>
void a64interp_fault(uint64_t addr) {
    static const char hex[] = "0123456789abcdef";
    char msg[64] = "a64interp: guest memory fault at 0x";
    size_t n = std::strlen(msg);
    for (int i = 60; i >= 0; i -= 4) msg[n++] = hex[(addr >> i) & 15];
    msg[n++] = '\n';
    __wasi_ciovec_t iov{reinterpret_cast<const uint8_t *>(msg), n};
    size_t written;
    __wasi_fd_write(2, &iov, 1, &written);
    __wasi_proc_exit(120);  // as the translated module's guest memory fault (wasm_backend.cpp kMsgs)
}
#endif
