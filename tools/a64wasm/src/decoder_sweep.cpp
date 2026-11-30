// Read-only coverage census: every instruction word in every executable Mach-O section of a dyld cache.
#include <algorithm>
#include <cstdio>
#include <cstring>
#include <filesystem>
#include <map>
#include <string>
#include <vector>
#include <fcntl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>
#include "dynarmic/frontend/A64/decoder/a64.h"
#include "dynarmic/frontend/A64/translate/impl/impl.h"

struct File {
    std::string path;
    const unsigned char *bytes;
    size_t size;
};
struct Mapping { uint64_t address, size, offset; size_t file; };
struct Count { uint64_t all = 0, focus = 0, pc = 0; std::string image; };
int main(int argc, char **argv) {
    if (argc != 2) { std::fprintf(stderr, "usage: decoder_sweep <dyld_sim_shared_cache_arm64>\n"); return 2; }
    auto u32 = [](const unsigned char *p) { uint32_t v; std::memcpy(&v, p, 4); return v; };
    auto u64 = [](const unsigned char *p) { uint64_t v; std::memcpy(&v, p, 8); return v; };
    std::vector<File> files;
    std::vector<Mapping> mappings;
    for (unsigned part = 0; part < 100; ++part) {
        char suffix[16] = {}; if (part) std::snprintf(suffix, sizeof suffix, ".%02u", part);
        const std::string path = std::string(argv[1]) + suffix;
        const int fd = open(path.c_str(), O_RDONLY);
        if (fd < 0) { if (!part) return 2; break; }
        struct stat st; if (fstat(fd, &st)) return 2;
        const auto *p = static_cast<const unsigned char *>(mmap(nullptr, st.st_size, PROT_READ, MAP_PRIVATE, fd, 0)); close(fd);
        if (p == MAP_FAILED) return 2;
        const size_t index = files.size(); files.push_back({path, p, size_t(st.st_size)});
        const uint32_t off = u32(p + 16), count = u32(p + 20);
        for (uint32_t i = 0; i < count; ++i) {
            const auto *m = p + off + i * 32;
            mappings.push_back({u64(m), u64(m + 8), u64(m + 16), index});
        }
    }
    auto read = [&](uint64_t address, uint64_t size) -> const unsigned char * {
        for (const auto &m : mappings) if (address >= m.address && address - m.address <= m.size && size <= m.size - (address - m.address)) {
            const auto &f = files[m.file]; const uint64_t off = m.offset + address - m.address;
            if (off <= f.size && size <= f.size - off) return f.bytes + off;
        }
        return nullptr;
    };
    const auto *header = files[0].bytes;
    const uint32_t images_offset = u32(header + 0x1c0), images_count = u32(header + 0x1c4);
    std::map<uint32_t, Count> unknown;
    uint64_t words = 0, sections = 0;
    for (uint32_t image = 0; image < images_count; ++image) {
        const auto *entry = header + images_offset + image * 32;
        const uint64_t base = u64(entry); const std::string name(reinterpret_cast<const char *>(header + u32(entry + 24)));
        const bool focus = name.find("RenderBox") != std::string::npos || name.find("SwiftUI") != std::string::npos || name.find("UIKitCore") != std::string::npos || name.find("QuartzCore") != std::string::npos || name.find("SpringBoard") != std::string::npos || name.find("BackBoard") != std::string::npos;
        const auto *mh = read(base, 32); if (!mh || u32(mh) != 0xfeedfacf) continue;
        const auto *commands = read(base + 32, u32(mh + 20)); if (!commands) continue;
        size_t lc = 0;
        for (uint32_t i = 0; i < u32(mh + 16); ++i) {
            const auto *cmd = commands + lc; const uint32_t length = u32(cmd + 4); if (length < 8 || lc + length > u32(mh + 20)) return 3;
            if (u32(cmd) == 0x19 && length >= 72 && (u32(cmd + 60) & 4)) {
                for (uint32_t j = 0; j < u32(cmd + 64); ++j) {
                    const auto *section = cmd + 72 + j * 80; if (section + 80 > cmd + length) return 3;
                    if (!(u32(section + 64) & 0x80000400)) continue;
                    const uint64_t address = u64(section + 32), size = u64(section + 40);
                    const auto *code = read(address, size); if (!code) continue;
                    ++sections;
                    for (uint64_t offset = 0; offset + 4 <= size; offset += 4) {
                        ++words; const uint32_t word = u32(code + offset);
                        if (Dynarmic::A64::Decode<Dynarmic::A64::TranslatorVisitor>(word)) continue;
                        auto &c = unknown[word]; ++c.all; c.focus += focus;
                        if (!c.pc || (focus && c.focus == 1)) { c.pc = address + offset; c.image = name; }
                    }
                }
            }
            lc += length;
        }
    }
    std::fprintf(stderr, "images=%u sections=%llu words=%llu undecoded_unique=%zu\n", images_count, (unsigned long long)sections, (unsigned long long)words, unknown.size());
    for (const auto &[word, count] : unknown) std::printf("%08x\t%llu\t%llu\t%llx\t%s\n", word, (unsigned long long)count.all, (unsigned long long)count.focus, (unsigned long long)count.pc, count.image.c_str());
    for (const auto &file : files) munmap(const_cast<unsigned char *>(file.bytes), file.size);
}
