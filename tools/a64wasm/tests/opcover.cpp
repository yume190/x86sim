// a64opcover: which IR opcodes the WASM backend does not lower, and the instructions that produce them. Every A64
// decoder pattern of dynarmic (frontend/A64/decoder/a64.inc) is instantiated 48 times with random operand bits and
// translated through the dynamic C API (a64wasm_dyn.h); instructions dynarmic itself does not decode (the commented
// INST lines) are not tried. Prints nothing below the count when everything is lowered.
//   a64opcover external/dynarmic/src/dynarmic/frontend/A64/decoder/a64.inc
#include <cstdio>
#include <fstream>
#include <map>
#include <random>
#include <regex>
#include <set>
#include <string>

#include "a64wasm_dyn.h"

static uint32_t g_word;
static int read_word(void *, uint64_t a, uint32_t *out) {
    if (a == 0x100000000ull) { *out = g_word; return 1; }
    if (a == 0x100000004ull) { *out = 0xd65f03c0; return 1; }  // ret
    return 0;
}
static uint32_t known(void *, uint64_t) { return 0; }

int main(int argc, char **argv) {
    if (argc != 2) {
        std::fprintf(stderr, "usage: a64opcover <dynarmic frontend/A64/decoder/a64.inc>\n");
        return 2;
    }
    std::ifstream f(argv[1]);
    const std::regex re(R"(^INST\((\w+),\s*"[^"]*",\s*"([01a-zA-Z]{32})\"\))");
    std::mt19937_64 rng(0xA64);
    std::map<std::string, std::set<std::string>> by_op;  // opcode -> instructions
    std::map<std::string, int> errors;
    std::string line;
    int patterns = 0;
    while (std::getline(f, line)) {
        std::smatch m;
        if (!std::regex_search(line, m, re)) continue;
        patterns++;
        const std::string name = m[1], bits = m[2];
        for (int k = 0; k < 48; k++) {
            uint32_t w = 0;
            for (int b = 0; b < 32; b++) {
                const char ch = bits[b];
                w |= uint32_t(ch == '1' ? 1 : ch == '0' ? 0 : rng() & 1) << (31 - b);
            }
            g_word = w;
            a64wasm_batch *batch = a64wasm_translate(nullptr, read_word, known, 0x100000000ull, 1, 1, 1);
            if (const char *e = a64wasm_batch_error(batch)) errors[name + ": " + e]++;
            for (size_t u = 0; u < a64wasm_batch_unsupported(batch); u++) by_op[a64wasm_batch_unsupported_op(batch, u)].insert(name);
            a64wasm_batch_free(batch);
        }
    }
    std::printf("%d instruction patterns, %zu IR opcodes not lowered\n", patterns, by_op.size());
    for (auto &[op, names] : by_op) {
        std::printf("%-40s", op.c_str());
        for (auto &s : names) std::printf(" %s", s.c_str());
        std::printf("\n");
    }
    for (auto &[e, n] : errors) std::printf("translation error x%d: %s\n", n, e.c_str());
    return by_op.empty() && errors.empty() ? 0 : 1;
}
