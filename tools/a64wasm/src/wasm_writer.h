// a64wasm: a small WebAssembly binary encoder (core spec + tail calls + SIMD128; no dependencies).
#pragma once
#include <cstdint>
#include <cstring>
#include <string>
#include <utility>
#include <vector>

namespace a64wasm::wasm {

enum ValType : uint8_t { I32 = 0x7f, I64 = 0x7e, F32 = 0x7d, F64 = 0x7c, V128 = 0x7b, FuncRef = 0x70 };

struct Buf {
    std::vector<uint8_t> b;
    void byte(uint8_t v) { b.push_back(v); }
    void uleb(uint64_t v) {
        do { uint8_t c = v & 0x7f; v >>= 7; if (v) c |= 0x80; b.push_back(c); } while (v);
    }
    void sleb(int64_t v) {
        for (;;) {
            uint8_t c = v & 0x7f;
            v >>= 7;
            const bool done = (v == 0 && !(c & 0x40)) || (v == -1 && (c & 0x40));
            if (!done) c |= 0x80;
            b.push_back(c);
            if (done) break;
        }
    }
    void name(const std::string &s) { uleb(s.size()); b.insert(b.end(), s.begin(), s.end()); }
    void append(const Buf &o) { b.insert(b.end(), o.b.begin(), o.b.end()); }
    void sized(const Buf &o) { uleb(o.b.size()); append(o); }
    size_t size() const { return b.size(); }
};

// Instruction stream of one function body.
struct Code : Buf {
    // Dynamic batches compact imports and signatures after emission; retain the affected call immediates.
    struct CallIndex { size_t offset; bool indirect; };
    bool track_calls = false;
    std::vector<CallIndex> calls;
    // control
    void block(uint8_t bt = 0x40) { byte(0x02); byte(bt); }
    void loop(uint8_t bt = 0x40) { byte(0x03); byte(bt); }
    void if_(uint8_t bt = 0x40) { byte(0x04); byte(bt); }
    void else_() { byte(0x05); }
    void end() { byte(0x0b); }
    void br(uint32_t d) { byte(0x0c); uleb(d); }
    void br_if(uint32_t d) { byte(0x0d); uleb(d); }
    void ret() { byte(0x0f); }
    void unreachable() { byte(0x00); }
    void call(uint32_t f) { byte(0x10); if (track_calls) calls.push_back({b.size(), false}); uleb(f); }
    void call_indirect(uint32_t type, uint32_t table = 0) {
        byte(0x11); if (track_calls) calls.push_back({b.size(), true}); uleb(type); uleb(table);
    }
    void return_call(uint32_t f) { byte(0x12); if (track_calls) calls.push_back({b.size(), false}); uleb(f); }
    void return_call_indirect(uint32_t type, uint32_t table = 0) {
        byte(0x13); if (track_calls) calls.push_back({b.size(), true}); uleb(type); uleb(table);
    }
    void drop() { byte(0x1a); }
    void select() { byte(0x1b); }
    // variables
    void get(uint32_t l) { byte(0x20); uleb(l); }
    void set(uint32_t l) { byte(0x21); uleb(l); }
    void tee(uint32_t l) { byte(0x22); uleb(l); }
    void gget(uint32_t g) { byte(0x23); uleb(g); }
    void gset(uint32_t g) { byte(0x24); uleb(g); }
    // memory: opcode, natural alignment log2, offset
    void mem(uint8_t op, uint32_t align, uint64_t offset) { byte(op); uleb(align); uleb(offset); }
    void i32_load(uint64_t o = 0) { mem(0x28, 2, o); }
    void i64_load(uint64_t o = 0) { mem(0x29, 3, o); }
    void i32_store(uint64_t o = 0) { mem(0x36, 2, o); }
    void i64_store(uint64_t o = 0) { mem(0x37, 3, o); }
    void v128_load(uint64_t o = 0) { byte(0xfd); uleb(0); uleb(4); uleb(o); }
    void v128_store(uint64_t o = 0) { byte(0xfd); uleb(11); uleb(4); uleb(o); }
    // constants
    void i32c(int32_t v) { byte(0x41); sleb(v); }
    void i64c(int64_t v) { byte(0x42); sleb(v); }
    void f32c(float v) { byte(0x43); uint32_t u; std::memcpy(&u, &v, 4); for (int i = 0; i < 4; i++) byte(uint8_t(u >> (8 * i))); }
    void f64c(double v) { byte(0x44); uint64_t u; std::memcpy(&u, &v, 8); for (int i = 0; i < 8; i++) byte(uint8_t(u >> (8 * i))); }
    void v128c(uint64_t lo, uint64_t hi) {
        byte(0xfd); uleb(12);
        for (int i = 0; i < 8; i++) byte(uint8_t(lo >> (8 * i)));
        for (int i = 0; i < 8; i++) byte(uint8_t(hi >> (8 * i)));
    }
    void op(uint8_t o) { byte(o); }
    void simd(uint32_t o) { byte(0xfd); uleb(o); }
    void simd_lane(uint32_t o, uint8_t lane) { simd(o); byte(lane); }
};

// numeric opcodes used by the backend
namespace op {
constexpr uint8_t i32_eqz = 0x45, i32_eq = 0x46, i32_ne = 0x47, i32_lt_s = 0x48, i32_lt_u = 0x49, i32_gt_s = 0x4a,
                  i32_gt_u = 0x4b, i32_le_s = 0x4c, i32_le_u = 0x4d, i32_ge_s = 0x4e, i32_ge_u = 0x4f;
constexpr uint8_t i64_eqz = 0x50, i64_eq = 0x51, i64_ne = 0x52, i64_lt_s = 0x53, i64_lt_u = 0x54, i64_gt_s = 0x55,
                  i64_gt_u = 0x56, i64_le_s = 0x57, i64_le_u = 0x58, i64_ge_s = 0x59, i64_ge_u = 0x5a;
constexpr uint8_t i32_clz = 0x67, i32_ctz = 0x68, i32_popcnt = 0x69, i32_add = 0x6a, i32_sub = 0x6b, i32_mul = 0x6c,
                  i32_div_s = 0x6d, i32_div_u = 0x6e, i32_rem_s = 0x6f, i32_rem_u = 0x70, i32_and = 0x71,
                  i32_or = 0x72, i32_xor = 0x73, i32_shl = 0x74, i32_shr_s = 0x75, i32_shr_u = 0x76,
                  i32_rotl = 0x77, i32_rotr = 0x78;
constexpr uint8_t i64_clz = 0x79, i64_ctz = 0x7a, i64_popcnt = 0x7b, i64_add = 0x7c, i64_sub = 0x7d, i64_mul = 0x7e,
                  i64_div_s = 0x7f, i64_div_u = 0x80, i64_rem_s = 0x81, i64_rem_u = 0x82, i64_and = 0x83,
                  i64_or = 0x84, i64_xor = 0x85, i64_shl = 0x86, i64_shr_s = 0x87, i64_shr_u = 0x88,
                  i64_rotl = 0x89, i64_rotr = 0x8a;
constexpr uint8_t i32_wrap_i64 = 0xa7, i64_extend_i32_s = 0xac, i64_extend_i32_u = 0xad;
constexpr uint8_t i32_extend8_s = 0xc0, i32_extend16_s = 0xc1, i64_extend8_s = 0xc2, i64_extend16_s = 0xc3,
                  i64_extend32_s = 0xc4;
// loads/stores (opcode, natural align)
constexpr uint8_t i32_load8_u = 0x2d, i32_load16_u = 0x2f, i64_load8_u = 0x31, i64_load16_u = 0x33,
                  i64_load32_u = 0x35, i32_store8 = 0x3a, i32_store16 = 0x3b, i64_store8 = 0x3c,
                  i64_store16 = 0x3d, i64_store32 = 0x3e;
}  // namespace op

struct FuncType {
    std::vector<ValType> params, results;
    bool operator==(const FuncType &o) const { return params == o.params && results == o.results; }
};

struct Function {
    uint32_t type = 0;
    std::vector<ValType> locals;  // beyond the params
    Code code;                    // without the final end (added by the module writer)
    std::string name;
};

struct Import {
    std::string module, field;
    uint32_t type;
};

struct DataSegment {
    uint32_t offset;
    std::vector<uint8_t> bytes;
};

struct Global {
    ValType type;
    bool mut;
    int64_t init;
    std::string export_name;  // empty: not exported
};

struct Module {
    std::vector<FuncType> types;
    std::vector<Import> imports;  // functions only; they take the first function indices
    std::vector<Function> funcs;
    std::vector<Global> globals;
    std::vector<uint32_t> table;  // function indices of table 0, element i at index table_offset + i
    uint32_t table_offset = 0;
    std::string table_import_module, table_import_field;  // non-empty: table 0 imported (min table_offset + size)
    // non-empty: the element segment's offset is this imported immutable i32 global (global 0) instead of table_offset,
    // so the same module can fill any part of an imported table (a64sim's batches: one module per batch, cached)
    std::string table_base_import_module, table_base_import_field;
    uint64_t memory_pages = 1;
    bool memory64 = false;  // i64 addresses (memory64 proposal)
    std::string memory_import_module, memory_import_field;  // non-empty: memory imported instead of defined
    std::vector<std::pair<std::string, uint32_t>> func_exports;
    bool export_memory = true;
    std::vector<DataSegment> data;

    uint32_t type(const FuncType &t) {
        for (uint32_t i = 0; i < types.size(); i++) if (types[i] == t) return i;
        types.push_back(t);
        return uint32_t(types.size() - 1);
    }
    uint32_t import_func(const std::string &m, const std::string &f, const FuncType &t) {
        imports.push_back({m, f, type(t)});
        return uint32_t(imports.size() - 1);  // only valid before any defined function is referenced by index
    }
    uint32_t func_index(size_t defined) const { return uint32_t(imports.size() + defined); }
    // All call indices must be tracked during emission; compact once, immediately before encode().
    void prune_unused_imports() {
        auto index_at = [](const Code &c, size_t &at) {
            uint32_t value = 0, shift = 0;
            uint8_t byte;
            do { byte = c.b[at++]; value |= uint32_t(byte & 0x7f) << shift; shift += 7; } while (byte & 0x80);
            return value;
        };
        std::vector<uint32_t> remap(imports.size() + funcs.size(), ~0u);
        std::vector<uint32_t> type_remap(types.size(), ~0u);
        auto mark = [&](uint32_t i) { if (i < imports.size()) remap[i] = 0; };
        for (const auto &f : funcs) {
            type_remap[f.type] = 0;
            for (const auto &call : f.code.calls) {
                size_t at = call.offset;
                uint32_t index = index_at(f.code, at);
                if (call.indirect) type_remap[index] = 0;
                else mark(index);
            }
        }
        for (uint32_t i : table) mark(i);
        for (const auto &e : func_exports) mark(e.second);
        uint32_t kept = 0;
        for (size_t i = 0; i < imports.size(); ++i) {
            if (remap[i] != ~0u) {
                remap[i] = kept;
                if (kept != i) imports[kept] = std::move(imports[i]);
                ++kept;
            }
        }
        for (size_t i = 0; i < funcs.size(); ++i) remap[imports.size() + i] = kept + uint32_t(i);
        imports.resize(kept);
        for (uint32_t &i : table) i = remap[i];
        for (auto &e : func_exports) e.second = remap[e.second];
        for (const auto &i : imports) type_remap[i.type] = 0;
        kept = 0;
        for (size_t i = 0; i < types.size(); ++i) {
            if (type_remap[i] == ~0u) continue;
            type_remap[i] = kept;
            if (kept != i) types[kept] = std::move(types[i]);
            ++kept;
        }
        types.resize(kept);
        for (auto &i : imports) i.type = type_remap[i.type];
        for (auto &f : funcs) f.type = type_remap[f.type];
        for (auto &f : funcs) {
            Code &c = f.code;
            size_t read = 0, write = 0;
            for (const auto &call : c.calls) {
                const size_t at = call.offset;
                const size_t n = at - read;
                if (write != read) std::memmove(c.b.data() + write, c.b.data() + read, n);
                write += n;
                read = at;
                const uint32_t old = index_at(c, read);
                uint32_t value = call.indirect ? type_remap[old] : remap[old];
                do {
                    uint8_t byte = value & 0x7f;
                    value >>= 7;
                    c.b[write++] = byte | (value ? 0x80 : 0);
                } while (value);
            }
            const size_t n = c.b.size() - read;
            if (write != read) std::memmove(c.b.data() + write, c.b.data() + read, n);
            c.b.resize(write + n);
            c.calls.clear();
        }
    }

    std::vector<uint8_t> encode() const;
};

inline std::vector<uint8_t> Module::encode() const {
    Buf out;
    const uint8_t hdr[] = {0x00, 0x61, 0x73, 0x6d, 0x01, 0x00, 0x00, 0x00};
    out.b.assign(hdr, hdr + 8);
    auto section = [&](uint8_t id, const Buf &body) { out.byte(id); out.sized(body); };
    {  // types
        Buf s; s.uleb(types.size());
        for (auto &t : types) {
            s.byte(0x60);
            s.uleb(t.params.size()); for (auto v : t.params) s.byte(v);
            s.uleb(t.results.size()); for (auto v : t.results) s.byte(v);
        }
        section(1, s);
    }
    {  // imports
        const bool tbl_imp = !table_import_module.empty(), base_imp = !table_base_import_module.empty();
        Buf s; s.uleb(imports.size() + (memory_import_module.empty() ? 0 : 1) + (tbl_imp ? 1 : 0) + (base_imp ? 1 : 0));
        for (auto &i : imports) { s.name(i.module); s.name(i.field); s.byte(0x00); s.uleb(i.type); }
        if (!memory_import_module.empty()) {
            s.name(memory_import_module); s.name(memory_import_field); s.byte(0x02); s.byte(memory64 ? 0x04 : 0x00); s.uleb(memory_pages);
        }
        if (tbl_imp) {
            s.name(table_import_module); s.name(table_import_field); s.byte(0x01); s.byte(FuncRef); s.byte(0x00);
            s.uleb((base_imp ? 0 : table_offset) + table.size());
        }
        if (base_imp) { s.name(table_base_import_module); s.name(table_base_import_field); s.byte(0x03); s.byte(I32); s.byte(0); }
        section(2, s);
    }
    { Buf s; s.uleb(funcs.size()); for (auto &f : funcs) s.uleb(f.type); section(3, s); }
    if (table_import_module.empty()) {
        Buf s; s.uleb(1); s.byte(FuncRef); s.byte(0x01); s.uleb(table_offset + table.size()); s.uleb(table_offset + table.size()); section(4, s);
    }
    if (memory_import_module.empty()) { Buf s; s.uleb(1); s.byte(memory64 ? 0x04 : 0x00); s.uleb(memory_pages); section(5, s); }
    if (!globals.empty()) {
        Buf s; s.uleb(globals.size());
        for (auto &g : globals) {
            s.byte(g.type); s.byte(g.mut ? 1 : 0);
            if (g.type == I32) { s.byte(0x41); s.sleb(int32_t(g.init)); } else { s.byte(0x42); s.sleb(g.init); }
            s.byte(0x0b);
        }
        section(6, s);
    }
    {  // exports
        Buf s;
        // memory 0 is exported also when imported: WASI functions use the calling module's "memory" export
        size_t n = func_exports.size() + (export_memory ? 1 : 0);
        for (auto &g : globals) if (!g.export_name.empty()) n++;
        s.uleb(n);
        for (auto &[name, idx] : func_exports) { s.name(name); s.byte(0x00); s.uleb(idx); }
        if (export_memory) { s.name("memory"); s.byte(0x02); s.uleb(0); }
        const uint32_t first_global = table_base_import_module.empty() ? 0 : 1;  // imported globals come first
        for (uint32_t i = 0; i < globals.size(); i++)
            if (!globals[i].export_name.empty()) { s.name(globals[i].export_name); s.byte(0x03); s.uleb(first_global + i); }
        section(7, s);
    }
    if (!table.empty()) {  // one active element segment at table_offset (or at the imported table base, global 0)
        Buf s; s.uleb(1); s.uleb(0);
        if (table_base_import_module.empty()) { s.byte(0x41); s.sleb(int32_t(table_offset)); } else { s.byte(0x23); s.uleb(0); }
        s.byte(0x0b);
        s.uleb(table.size()); for (auto f : table) s.uleb(f);
        section(9, s);
    }
    { Buf s; s.uleb(data.size()); section(12, s); }  // data count
    {  // code
        Buf s; s.uleb(funcs.size());
        for (auto &f : funcs) {
            Buf body;
            // run-length locals
            std::vector<std::pair<uint32_t, ValType>> runs;
            for (auto v : f.locals) {
                if (!runs.empty() && runs.back().second == v) runs.back().first++;
                else runs.push_back({1, v});
            }
            body.uleb(runs.size());
            for (auto &[n, v] : runs) { body.uleb(n); body.byte(v); }
            body.append(f.code);
            body.byte(0x0b);
            s.sized(body);
        }
        section(10, s);
    }
    {  // data: active segments in memory 0
        Buf s; s.uleb(data.size());
        for (auto &d : data) {
            s.uleb(0);
            if (memory64) { s.byte(0x42); s.sleb(int64_t(d.offset)); } else { s.byte(0x41); s.sleb(int32_t(d.offset)); }
            s.byte(0x0b);
            s.uleb(d.bytes.size()); s.b.insert(s.b.end(), d.bytes.begin(), d.bytes.end());
        }
        section(11, s);
    }
    {  // custom "name" section: function names (debuggers, profilers, wasm-tools print)
        Buf names; names.uleb(imports.size() + funcs.size());
        for (uint32_t i = 0; i < imports.size(); i++) { names.uleb(i); names.name(imports[i].module + "." + imports[i].field); }
        for (uint32_t i = 0; i < funcs.size(); i++) { names.uleb(func_index(i)); names.name(funcs[i].name); }
        Buf s; s.name("name"); s.byte(1); s.sized(names);
        section(0, s);
    }
    return out.b;
}

}  // namespace a64wasm::wasm
