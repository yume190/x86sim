// a64wasm: arm64 Mach-O reader. Reads an MH_EXECUTE (thin or the arm64 slice of a fat file) into memory images of
// its segments, applies its rebases for a load at the link address (slide 0) and finds the entry point.
// Not a dyld: imports (binds) are listed, never resolved; the caller decides whether that is fatal.
#pragma once
#include <cstdint>
#include <string>
#include <vector>

namespace a64wasm {

struct Segment {
    std::string name;
    uint64_t vmaddr = 0, vmsize = 0;
    uint32_t initprot = 0;            // VM_PROT_READ 1, WRITE 2, EXECUTE 4
    std::vector<uint8_t> bytes;       // vmsize bytes: file contents, then zero fill
};

struct Symbol {
    std::string name;
    uint64_t addr = 0;
};

struct MachO {
    std::vector<Segment> segments;    // without __PAGEZERO
    std::vector<Symbol> symbols;      // defined N_SECT symbols, sorted by address
    std::vector<std::string> imports; // symbols the image needs from dylibs (binds)
    std::vector<std::string> dylibs;  // LC_LOAD_DYLIB names
    uint64_t entry = 0;               // first guest instruction
    bool entry_is_main = false;       // LC_MAIN: entry is main(argc, argv, envp, apple), returns the exit status
    uint32_t platform = 0;            // LC_BUILD_VERSION platform (1 macOS, 2 iOS, 7 iOS simulator, ...)
    uint64_t text_lo = 0, text_hi = 0;  // executable sections
    size_t rebases = 0;               // pointers fixed for slide 0

    uint64_t lo() const;              // lowest mapped address
    uint64_t hi() const;              // end of the highest mapped segment
    // a guest word at addr if a segment holds it
    bool read32(uint64_t addr, uint32_t &out) const;
    bool read64(uint64_t addr, uint64_t &out) const;
    const Symbol *symbol_at(uint64_t addr) const;  // exact match
};

// Throws std::runtime_error with the reason (not arm64, arm64e, not an executable, malformed).
MachO load_macho(const std::string &path);

}  // namespace a64wasm
