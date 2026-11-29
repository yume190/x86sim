// a64wasm: arm64 Mach-O -> WebAssembly (WASI command module). See docs/WASM.md.
// usage: a64wasm <in.macho> -o <out.wasm> [--mode aot|hybrid|interp] [--unchecked] [--no-tailcall] [--count]
//                [--dump-ir] [--allow-imports] [--argv a,b,c]
#include <cstdio>
#include <cstring>
#include <fstream>
#include <string>

#include "dynarmic/ir/basic_block.h"
#include "macho.h"
#include "translate.h"
#include "wasm_backend.h"

using namespace a64wasm;

int main(int argc, char **argv) {
    std::string in, out;
    BackendOptions bo;
    TranslateOptions to;
    bool dump_ir = false, allow_imports = false;
    for (int i = 1; i < argc; i++) {
        const std::string a = argv[i];
        if (a == "-o" && i + 1 < argc) out = argv[++i];
        else if (a == "--mode" && i + 1 < argc) {
            const std::string m = argv[++i];
            bo.mode = m == "hybrid" ? Mode::Hybrid : m == "interp" ? Mode::Interp : Mode::Aot;
        } else if (a == "--unchecked") bo.checked_memory = false;
        else if (a == "--no-tailcall") bo.tail_calls = false;
        else if (a == "--count") bo.count_blocks = true;
        else if (a == "--drop-every" && i + 1 < argc) bo.drop_every = size_t(atoi(argv[++i]));
        else if (a == "--dump-ir") dump_ir = true;
        else if (a == "--allow-imports") allow_imports = true;
        else if (a == "--argv" && i + 1 < argc) {
            bo.argv.clear();
            std::string s = argv[++i];
            for (size_t p = 0; p <= s.size();) { size_t q = std::min(s.find(',', p), s.size()); bo.argv.push_back(s.substr(p, q - p)); p = q + 1; }
        } else if (in.empty()) in = a;
        else { fprintf(stderr, "a64wasm: unexpected argument %s\n", a.c_str()); return 2; }
    }
    if (in.empty() || (out.empty() && !dump_ir)) {
        fprintf(stderr, "usage: a64wasm <in.macho> -o <out.wasm> [--mode aot|hybrid|interp] [--unchecked] [--no-tailcall] [--count] [--dump-ir]\n");
        return 2;
    }
    try {
        const MachO m = load_macho(in);
        if (!m.imports.empty() && !allow_imports) {
            fprintf(stderr, "a64wasm: %s imports %zu symbols (first: %s); dynamic linking is not implemented (--allow-imports: leave them 0)\n",
                    in.c_str(), m.imports.size(), m.imports[0].c_str());
            return 1;
        }
        const Translation t = translate_program(m, to);
        if (dump_ir)
            for (auto &[pc, b] : t.blocks) printf("%s\n", Dynarmic::IR::DumpBlock(*b).c_str());
        if (out.empty()) return 0;
        BackendStats st;
        const auto bytes = emit_module(m, t, bo, st);
        std::ofstream(out, std::ios::binary).write((const char *)bytes.data(), std::streamsize(bytes.size()));
        fprintf(stderr, "a64wasm: %s: platform %u, entry %#llx, %zu rebases; %zu blocks (%zu guest insns) translated in %.1f ms, "
                        "%zu as fallback; module %zu bytes (code %zu) in %.1f ms\n",
                in.c_str(), m.platform, (unsigned long long)m.entry, m.rebases, t.blocks.size(), t.guest_instructions,
                t.translate_ms, st.fallback_blocks, st.wasm_bytes, st.code_bytes, st.emit_ms);
        for (auto &[op, n] : st.unsupported) fprintf(stderr, "a64wasm:   unsupported %s in %zu blocks\n", op.c_str(), n);
    } catch (const std::exception &e) {
        fprintf(stderr, "a64wasm: %s\n", e.what());
        return 1;
    }
    return 0;
}
