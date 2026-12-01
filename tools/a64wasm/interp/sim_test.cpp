// Native tier boundary tests: instruction commit, fallback, memory bounds, TBI and CpuState preservation.
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <sys/mman.h>

#include "abi.h"

extern "C" int a64sim_interp_block(uint8_t *base);
namespace abi = a64wasm::abi;

static void require(bool condition, const char *message) {
    if (!condition) { std::fprintf(stderr, "FAIL: %s\n", message); std::exit(1); }
}

template <typename T> static void put(uint8_t *base, uint64_t address, T value) {
    std::memcpy(base + address, &value, sizeof value);
}
template <typename T> static T get(uint8_t *base, uint64_t address) {
    T value;
    std::memcpy(&value, base + address, sizeof value);
    return value;
}

int main() {
    auto *base = static_cast<uint8_t *>(mmap(nullptr, abi::dyn::kWindowHi, PROT_READ | PROT_WRITE,
                                           MAP_PRIVATE | MAP_ANON, -1, 0));
    require(base != MAP_FAILED, "reserve memory64 guest window");
    uint8_t *state = base + abi::dyn::kState;
    constexpr uint64_t pc = abi::dyn::kWindowLo;
    auto reset = [&] {
        std::memset(state, 0, abi::kStateSize);
        put(state, abi::kPC, pc);
        put(state, abi::kMonitor, uint64_t{0x12345678});
        put(state, abi::kFPCR, uint32_t{0x07000000});
        put(state, abi::kFPSR, uint32_t{0x0800001f});
        put(state, abi::kBudget, uint32_t{20});
    };
    reset();
    put(base, pc, uint32_t{0xd28000e0}); // mov x0, #7
    put(base, pc + 4, uint32_t{0xd4001001}); // svc #0x80
    require(a64sim_interp_block(base) == 1, "SVC falls back after integer prefix");
    require(get<uint64_t>(state, abi::kPC) == pc + 4 && get<uint64_t>(state, 0) == 7,
            "supported prefix commits and fallback PC identifies SVC");
    require(get<uint32_t>(state, abi::kFPCR) == 0x07000000 && get<uint32_t>(state, abi::kFPSR) == 0x0800001f &&
            get<uint64_t>(state, abi::kMonitor) == 0x12345678 && get<uint32_t>(state, abi::kBudget) == 20,
            "interpreter preserves FP environment, exclusive monitor and dispatcher budget");

    reset();
    put(base, pc, uint32_t{0xc85f7c20}); // ldxr x0, [x1]
    require(a64sim_interp_block(base) == 1 && get<uint64_t>(state, abi::kPC) == pc,
            "exclusive load falls back before execution");
    put(base, pc, uint32_t{0x1e602800}); // fadd d0, d0, d0
    require(a64sim_interp_block(base) == 1 && get<uint64_t>(state, abi::kPC) == pc,
            "FP arithmetic falls back before execution");
    put(base, pc, uint32_t{0xd65f03c0}); // ret: supported if code-address TBI is wrongly applied
    put(state, abi::kPC, pc | uint64_t{0xab00000000000000});
    require(a64sim_interp_block(base) == 1 && get<uint64_t>(state, abi::kPC) == (pc | uint64_t{0xab00000000000000}),
            "instruction fetch follows translator bounds without data-address TBI");

    reset();
    put(base, pc, uint32_t{0xa9000440}); // stp x0, x1, [x2]
    put(state, 0, uint64_t{0xfeed});
    put(state, 8, uint64_t{0xbeef});
    put(state, 16, abi::dyn::kWindowHi - 8);
    put(base, abi::dyn::kWindowHi - 8, uint64_t{0x1234});
    require(a64sim_interp_block(base) == 1 && get<uint64_t>(state, abi::kPC) == pc,
            "faulting pair store falls back at the same instruction");
    require(get<uint64_t>(base, abi::dyn::kWindowHi - 8) == 0x1234,
            "faulting pair store commits neither element");

    put(base, pc, uint32_t{0xa9400440}); // ldp x0, x1, [x2]
    require(a64sim_interp_block(base) == 1 && get<uint64_t>(state, 0) == 0xfeed && get<uint64_t>(state, 8) == 0xbeef,
            "faulting pair load preserves both destination registers");
    put(base, pc, uint32_t{0xf8408440}); // ldr x0, [x2], #8
    put(state, 16, uint64_t{0});
    require(a64sim_interp_block(base) == 1 && get<uint64_t>(state, 16) == 0,
            "out-of-window load preserves base writeback");

    reset();
    put(base, pc, uint32_t{0xf9400040}); // ldr x0, [x2]
    put(base, pc + 4, uint32_t{0xf1001c1f}); // cmp x0, #7
    put(base, pc + 8, uint32_t{0xd65f03c0}); // ret
    put(state, 16, uint64_t{0xab00000100004000});
    put(state, 30 * 8, abi::kExitPC);
    put(base, pc + 0x4000, uint64_t{7});
    require(a64sim_interp_block(base) == 0 && get<uint64_t>(state, abi::kPC) == abi::kExitPC &&
            get<uint64_t>(state, 0) == 7 && (get<uint32_t>(state, abi::kNZCV) & 0xf0000000) == 0x60000000,
            "tagged loads, NZCV and return branches preserve the shared ABI");

    reset();
    put(base, pc, uint32_t{0x3dc00040}); // ldr q0, [x2]
    put(base, pc + 4, uint32_t{0x3d800060}); // str q0, [x3]
    put(base, pc + 8, uint32_t{0xd65f03c0}); // ret
    put(state, 16, pc + 0x4000);
    put(state, 24, pc + 0x4010);
    put(state, 30 * 8, abi::kExitPC);
    put(base, pc + 0x4000, uint64_t{0x12345678});
    put(base, pc + 0x4008, uint64_t{0xabcdef01});
    require(a64sim_interp_block(base) == 0 && get<uint64_t>(base, pc + 0x4010) == 0x12345678 &&
            get<uint64_t>(base, pc + 0x4018) == 0xabcdef01 && get<uint64_t>(state, abi::kQ + 8) == 0xabcdef01,
            "vector loads and stores preserve all 128 bits");
    munmap(base, abi::dyn::kWindowHi);
    std::puts("a64sim interpreter boundary tests passed");
}
