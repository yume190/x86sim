// a64interp: runs an arm64 Mach-O natively with x86Sim's cold-block A64 interpreter (interp_glue.cpp), the same
// guest window, CpuState and XNU syscall subset as the WASM runtime. The "existing emulation" baseline of docs/WASM.md:
// dynarmic's JIT itself only targets x86-64/arm64 hosts inside Darling, so it is not run here.
// usage: a64interp <in.macho> [args...]
#include <chrono>
#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <string>
#include <unistd.h>
#include <vector>

#include "abi.h"
#include "interp_glue.h"
#include "macho.h"

using namespace a64wasm;

void a64interp_fault(uint64_t addr) {
    fprintf(stderr, "a64interp: guest memory fault at 0x%016llx\n", (unsigned long long)addr);
    exit(120);  // the WASM runtime's statuses (wasm_backend.cpp kMsgs)
}

int main(int argc, char **argv) {
    if (argc < 2) { fprintf(stderr, "usage: a64interp <in.macho> [args...]\n"); return 2; }
    MachO m;
    try { m = load_macho(argv[1]); } catch (const std::exception &e) { fprintf(stderr, "a64interp: %s\n", e.what()); return 1; }
    const uint64_t lo = m.lo() & ~0xffffull, image_end = (m.hi() + 0xffff) & ~0xffffull;
    const uint64_t stack_top = image_end + (8u << 20), size = stack_top + 0x10000 - lo;
    std::vector<uint8_t> window(size);
    for (auto &s : m.segments) std::memcpy(&window[s.vmaddr - lo], s.bytes.data(), s.bytes.size());
    const uint64_t delta = uint64_t(uintptr_t(window.data())) - lo;
    auto g64 = [&](uint64_t a, uint64_t v) { std::memcpy(&window[a - lo], &v, 8); };

    // argc, argv[], 0, envp[] = 0, apple[] = 0, strings: as the WASM module's _start
    const int gargc = argc - 1;
    const uint64_t area = stack_top, str_base = area + 8 * (gargc + 4);
    uint64_t sp = str_base;
    g64(area, gargc);
    for (int i = 0; i < gargc; i++) {
        g64(area + 8 * (1 + i), sp);
        const size_t n = strlen(argv[1 + i]) + 1;
        std::memcpy(&window[sp - lo], argv[1 + i], n);
        sp += n;
    }
    alignas(16) uint8_t st[abi::kStateSize]{};
    auto x = [&](int r) -> uint64_t & { return *reinterpret_cast<uint64_t *>(st + abi::kX + 8 * r); };
    auto field64 = [&](uint32_t off) -> uint64_t & { return *reinterpret_cast<uint64_t *>(st + off); };
    field64(abi::kSP) = area;
    if (m.entry_is_main) { x(0) = gargc; x(1) = area + 8; x(2) = area + 8 * (gargc + 2); x(3) = area + 8 * (gargc + 3); }
    x(30) = abi::kExitPC;
    field64(abi::kPC) = m.entry;

    const auto t0 = std::chrono::steady_clock::now();
    uint64_t blocks = 0;
    int status = 0;
    for (;;) {
        const uint64_t pc = field64(abi::kPC);
        if (pc == abi::kExitPC) { status = int(x(0)); break; }
        blocks++;
        if (!a64interp_run_block(st, delta, lo, size)) continue;
        uint32_t w = 0;
        if (pc - lo <= size - 4) std::memcpy(&w, &window[pc - lo], 4);
        if ((w & 0xffe0001fu) != 0xd4000001u || ((w >> 5) & 0xffff) != 0x80) {
            fprintf(stderr, "a64interp: the interpreter cannot run pc 0x%llx (%08x)\n", (unsigned long long)pc, w);
            return 125;
        }
        field64(abi::kPC) = pc + 4;
        uint32_t &nzcv = *reinterpret_cast<uint32_t *>(st + abi::kNZCV);
        const uint64_t n = x(16);
        if (n == 1) { status = int(x(0)); break; }
        if (n == 4 && x(2) <= size && x(1) - lo <= size - x(2)) {
            const ssize_t r = write(int(x(0)), &window[x(1) - lo], x(2));
            x(0) = r < 0 ? 5 : uint64_t(r);
            nzcv = r < 0 ? nzcv | (1u << 29) : nzcv & ~(1u << 29);
        } else if (n == 20) {
            x(0) = 1;
            nzcv &= ~(1u << 29);
        } else {
            x(0) = 78;  // ENOSYS
            nzcv |= 1u << 29;
        }
    }
    if (getenv("A64INTERP_STATS"))
        fprintf(stderr, "a64interp: %llu interpreter calls in %.1f ms\n", (unsigned long long)blocks,
                std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - t0).count());
    return status;
}
