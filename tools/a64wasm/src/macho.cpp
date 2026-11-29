// a64wasm: arm64 Mach-O reader (see macho.h). Layouts from <mach-o/loader.h>, <mach-o/nlist.h> and
// <mach-o/fixup-chains.h>; written out here so the tool builds on Linux without Apple headers.
#include "macho.h"

#include <algorithm>
#include <cstring>
#include <fstream>
#include <iterator>
#include <stdexcept>

namespace a64wasm {
namespace {

constexpr uint32_t kMhMagic64 = 0xfeedfacf, kFatMagic = 0xcafebabe;
constexpr uint32_t kCpuArm64 = 0x0100000c, kMhExecute = 2;
constexpr uint32_t kLcSegment64 = 0x19, kLcSymtab = 0x2, kLcUnixThread = 0x5, kLcMain = 0x80000028,
                   kLcLoadDylib = 0xc, kLcLoadWeakDylib = 0x80000018, kLcReexportDylib = 0x8000001f,
                   kLcDyldInfo = 0x22, kLcDyldInfoOnly = 0x80000022, kLcChainedFixups = 0x80000034,
                   kLcBuildVersion = 0x32;
constexpr uint32_t kSectPureInstructions = 0x80000000, kSectSomeInstructions = 0x400;

[[noreturn]] void fail(const std::string &path, const std::string &why) {
    throw std::runtime_error(path + ": " + why);
}

struct Reader {
    const std::vector<uint8_t> &f;
    const std::string &path;
    uint64_t base;  // slice offset
    template <typename T> T at(uint64_t off) const {
        if (base + off + sizeof(T) > f.size()) fail(path, "truncated at offset " + std::to_string(off));
        T v;
        std::memcpy(&v, f.data() + base + off, sizeof v);
        return v;
    }
    std::string cstr(uint64_t off) const {
        std::string s;
        for (uint64_t i = base + off; i < f.size() && f[i]; i++) s += char(f[i]);
        return s;
    }
};

Segment *segment_of(MachO &m, uint64_t addr) {
    for (auto &s : m.segments)
        if (addr >= s.vmaddr && addr < s.vmaddr + s.vmsize) return &s;
    return nullptr;
}

// Chained fixups (LC_DYLD_CHAINED_FIXUPS): rebases are written as plain pointers for slide 0; binds are recorded in
// imports and left 0 (a call through one reaches pc 0, which faults).
void apply_chained_fixups(MachO &m, const Reader &r, uint32_t off, uint32_t size, uint64_t image_base) {
    if (size < 28) fail(r.path, "LC_DYLD_CHAINED_FIXUPS too small");
    const uint32_t starts_off = r.at<uint32_t>(off + 4), imports_off = r.at<uint32_t>(off + 8),
                   symbols_off = r.at<uint32_t>(off + 12), imports_count = r.at<uint32_t>(off + 16),
                   imports_format = r.at<uint32_t>(off + 20);
    for (uint32_t i = 0; i < imports_count; i++) {
        uint64_t name_off;
        if (imports_format == 1 || imports_format == 2) {  // DYLD_CHAINED_IMPORT(_ADDEND): name_offset:23 at bit 9
            const uint32_t e = r.at<uint32_t>(off + imports_off + i * (imports_format == 1 ? 4 : 8));
            name_off = e >> 9;
        } else if (imports_format == 3) {  // DYLD_CHAINED_IMPORT_ADDEND64: name_offset:32 at bit 32
            name_off = r.at<uint64_t>(off + imports_off + i * 16) >> 32;
        } else {
            fail(r.path, "unknown chained import format " + std::to_string(imports_format));
        }
        m.imports.push_back(r.cstr(off + symbols_off + name_off));
    }
    const uint32_t seg_count = r.at<uint32_t>(off + starts_off);
    for (uint32_t s = 0; s < seg_count; s++) {
        const uint32_t seg_info = r.at<uint32_t>(off + starts_off + 4 + 4 * s);
        if (!seg_info) continue;
        const uint64_t si = off + starts_off + seg_info;
        const uint16_t page_size = r.at<uint16_t>(si + 4), format = r.at<uint16_t>(si + 6);
        const uint64_t seg_offset = r.at<uint64_t>(si + 8);
        const uint16_t page_count = r.at<uint16_t>(si + 20);
        // DYLD_CHAINED_PTR_64 (2): target is a vmaddr; DYLD_CHAINED_PTR_64_OFFSET (6): an offset from the image.
        // arm64e formats (1, 9, 12) carry pointer-authentication bits: arm64e is refused earlier.
        if (format != 2 && format != 6) fail(r.path, "chained pointer format " + std::to_string(format) + " not supported");
        for (uint16_t p = 0; p < page_count; p++) {
            const uint16_t start = r.at<uint16_t>(si + 22 + 2 * p);
            if (start == 0xffff) continue;  // DYLD_CHAINED_PTR_START_NONE
            uint64_t addr = image_base + seg_offset + uint64_t(p) * page_size + start;
            for (;;) {
                Segment *seg = segment_of(m, addr);
                if (!seg || addr + 8 > seg->vmaddr + seg->vmsize) fail(r.path, "chained fixup outside a segment");
                uint64_t v;
                std::memcpy(&v, &seg->bytes[addr - seg->vmaddr], 8);
                const uint64_t next = (v >> 51) & 0xfff;
                uint64_t out;
                if (v >> 63) {
                    out = 0;  // bind: unresolved import
                } else {
                    const uint64_t target = v & ((1ull << 36) - 1), high8 = (v >> 36) & 0xff;
                    out = (high8 << 56) | (format == 6 ? image_base + target : target);
                    m.rebases++;
                }
                std::memcpy(&seg->bytes[addr - seg->vmaddr], &out, 8);
                if (!next) break;
                addr += next * 4;
            }
        }
    }
}

// Classic LC_DYLD_INFO: rebases at slide 0 are already the right values; only the imported names are collected.
void collect_dyld_info_binds(MachO &m, const Reader &r, uint32_t off, uint32_t size) {
    for (uint32_t i = 0; i < size; i++) {
        const uint8_t op = r.at<uint8_t>(off + i) & 0xf0;
        if (op == 0x40) {  // BIND_OPCODE_SET_SYMBOL_TRAILING_FLAGS_IMM
            std::string name = r.cstr(off + i + 1);
            i += uint32_t(name.size()) + 1;
            if (std::find(m.imports.begin(), m.imports.end(), name) == m.imports.end()) m.imports.push_back(name);
        }
    }
}

}  // namespace

uint64_t MachO::lo() const {
    uint64_t v = ~0ull;
    for (auto &s : segments) v = std::min(v, s.vmaddr);
    return v;
}
uint64_t MachO::hi() const {
    uint64_t v = 0;
    for (auto &s : segments) v = std::max(v, s.vmaddr + s.vmsize);
    return v;
}
bool MachO::read32(uint64_t addr, uint32_t &out) const {
    for (auto &s : segments)
        if (addr >= s.vmaddr && addr + 4 <= s.vmaddr + s.vmsize) { std::memcpy(&out, &s.bytes[addr - s.vmaddr], 4); return true; }
    return false;
}
bool MachO::read64(uint64_t addr, uint64_t &out) const {
    for (auto &s : segments)
        if (addr >= s.vmaddr && addr + 8 <= s.vmaddr + s.vmsize) { std::memcpy(&out, &s.bytes[addr - s.vmaddr], 8); return true; }
    return false;
}
const Symbol *MachO::symbol_at(uint64_t addr) const {
    auto it = std::lower_bound(symbols.begin(), symbols.end(), addr, [](const Symbol &s, uint64_t a) { return s.addr < a; });
    return it != symbols.end() && it->addr == addr ? &*it : nullptr;
}

MachO load_macho(const std::string &path) {
    std::ifstream in(path, std::ios::binary);
    if (!in) fail(path, "cannot open");
    std::vector<uint8_t> f((std::istreambuf_iterator<char>(in)), std::istreambuf_iterator<char>());
    Reader r{f, path, 0};
    if (f.size() < 32) fail(path, "too small for a Mach-O");
    if (__builtin_bswap32(r.at<uint32_t>(0)) == kFatMagic) {  // fat headers are big-endian
        const uint32_t n = __builtin_bswap32(r.at<uint32_t>(4));
        bool found = false;
        for (uint32_t i = 0; i < n && !found; i++) {
            if (__builtin_bswap32(r.at<uint32_t>(8 + 20 * i)) == kCpuArm64) {
                r.base = __builtin_bswap32(r.at<uint32_t>(8 + 20 * i + 8));
                found = true;
            }
        }
        if (!found) fail(path, "fat file without an arm64 slice");
    }
    if (r.at<uint32_t>(0) != kMhMagic64) fail(path, "not a 64-bit Mach-O");
    if (r.at<uint32_t>(4) != kCpuArm64) fail(path, "not arm64 (cputype " + std::to_string(r.at<uint32_t>(4)) + ")");
    if ((r.at<uint32_t>(8) & 0xff) == 2) fail(path, "arm64e (pointer authentication) is not supported");
    if (r.at<uint32_t>(12) != kMhExecute) fail(path, "not an executable (MH_EXECUTE); dylibs need a loader");
    const uint32_t ncmds = r.at<uint32_t>(16);

    MachO m;
    uint64_t lc = 32, entryoff = 0, unix_pc = 0, image_base = 0;
    bool has_main = false, has_unix = false;
    uint32_t fix_off = 0, fix_size = 0, symoff = 0, nsyms = 0, stroff = 0;
    std::vector<std::pair<uint32_t, uint32_t>> bind_streams;
    for (uint32_t i = 0; i < ncmds; i++) {
        const uint32_t cmd = r.at<uint32_t>(lc), cmdsize = r.at<uint32_t>(lc + 4);
        if (cmdsize < 8) fail(path, "bad load command size");
        if (cmd == kLcSegment64) {
            Segment s;
            char name[17]{};
            for (int k = 0; k < 16; k++) name[k] = char(r.at<uint8_t>(lc + 8 + k));
            s.name = name;
            s.vmaddr = r.at<uint64_t>(lc + 24);
            s.vmsize = r.at<uint64_t>(lc + 32);
            const uint64_t fileoff = r.at<uint64_t>(lc + 40), filesize = r.at<uint64_t>(lc + 48);
            s.initprot = r.at<uint32_t>(lc + 60);
            const uint32_t nsects = r.at<uint32_t>(lc + 64);
            for (uint32_t k = 0; k < nsects; k++) {
                const uint64_t sc = lc + 72 + 80 * k;
                const uint64_t addr = r.at<uint64_t>(sc + 32), size = r.at<uint64_t>(sc + 40);
                const uint32_t flags = r.at<uint32_t>(sc + 64);
                if (flags & (kSectPureInstructions | kSectSomeInstructions)) {
                    m.text_lo = m.text_lo ? std::min(m.text_lo, addr) : addr;
                    m.text_hi = std::max(m.text_hi, addr + size);
                }
            }
            if (s.initprot == 0 && filesize == 0) { lc += cmdsize; continue; }  // __PAGEZERO
            if (fileoff == 0 && filesize) image_base = s.vmaddr;
            if (filesize > s.vmsize || r.base + fileoff + filesize > f.size()) fail(path, "segment " + s.name + " outside the file");
            s.bytes.assign(s.vmsize, 0);
            std::memcpy(s.bytes.data(), f.data() + r.base + fileoff, filesize);
            m.segments.push_back(std::move(s));
        } else if (cmd == kLcMain) {
            entryoff = r.at<uint64_t>(lc + 8);
            has_main = true;
        } else if (cmd == kLcUnixThread) {
            if (r.at<uint32_t>(lc + 8) != 6) fail(path, "LC_UNIXTHREAD is not ARM_THREAD_STATE64");
            unix_pc = r.at<uint64_t>(lc + 16 + 32 * 8);  // x0-x28, fp, lr, sp, pc
            has_unix = true;
        } else if (cmd == kLcSymtab) {
            symoff = r.at<uint32_t>(lc + 8); nsyms = r.at<uint32_t>(lc + 12); stroff = r.at<uint32_t>(lc + 16);
        } else if (cmd == kLcLoadDylib || cmd == kLcLoadWeakDylib || cmd == kLcReexportDylib) {
            m.dylibs.push_back(r.cstr(lc + r.at<uint32_t>(lc + 8)));
        } else if (cmd == kLcChainedFixups) {
            fix_off = r.at<uint32_t>(lc + 8); fix_size = r.at<uint32_t>(lc + 12);
        } else if (cmd == kLcDyldInfo || cmd == kLcDyldInfoOnly) {
            for (int k = 0; k < 3; k++)  // bind, weak_bind, lazy_bind
                bind_streams.push_back({r.at<uint32_t>(lc + 24 + 8 * k), r.at<uint32_t>(lc + 28 + 8 * k)});
        } else if (cmd == kLcBuildVersion) {
            m.platform = r.at<uint32_t>(lc + 8);
        }
        lc += cmdsize;
    }
    if (m.segments.empty()) fail(path, "no segments");
    if (fix_size) apply_chained_fixups(m, r, fix_off, fix_size, image_base);
    for (auto [o, s] : bind_streams) if (s) collect_dyld_info_binds(m, r, o, s);
    if (has_main) { m.entry = image_base + entryoff; m.entry_is_main = true; }
    else if (has_unix) m.entry = unix_pc;
    else fail(path, "no entry point (LC_MAIN or LC_UNIXTHREAD)");
    for (uint32_t i = 0; i < nsyms; i++) {
        const uint64_t e = symoff + 16ull * i;
        const uint8_t type = r.at<uint8_t>(e + 4);
        if ((type & 0xe0) || (type & 0x0e) != 0x0e) continue;  // stabs; only N_SECT
        m.symbols.push_back({r.cstr(stroff + r.at<uint32_t>(e)), r.at<uint64_t>(e + 8)});
    }
    std::sort(m.symbols.begin(), m.symbols.end(), [](const Symbol &a, const Symbol &b) { return a.addr < b.addr; });
    return m;
}

}  // namespace a64wasm
