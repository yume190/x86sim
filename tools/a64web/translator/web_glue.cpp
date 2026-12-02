// a64web translator glue: a64wasm's dynamic C API (tools/a64wasm/include/a64wasm_dyn.h) as a wasm32 reactor whose
// callback (read a guest word) is imported from JS. See web/translator.js.
#include <stdint.h>
#include <stdexcept>
#include <stdlib.h>
#include <string.h>

#include "a64wasm_dyn.h"

#define IMPORT(name) __attribute__((import_module("env"), import_name(name)))
#define EXPORT(name) __attribute__((export_name(name)))

// env.host_read32(addr, out): writes the u32 instruction word at guest address addr to *out, returns 1; 0 if unreadable
IMPORT("host_read32") extern "C" int host_read32(uint64_t addr, uint32_t *out);

static int read32_cb(void *, uint64_t addr, uint32_t *out) { return host_read32(addr, out); }

// scratch the helper adapter (helpers.wat) passes v128 operands through: a, b, c, out (16 bytes each), then fpsr
extern "C" { uint8_t a64_scratch[128]; }

extern "C" EXPORT("a64_malloc") void *a64_malloc(size_t n) { return malloc(n); }
extern "C" EXPORT("a64_free") void a64_free(void *p) { free(p); }

// Browser capability guard: never run lazy mappings with an older translator that ignores the residency flag.
extern "C" EXPORT("a64_lazy_cache_version") uint32_t a64_lazy_cache_version() { return 1; }
extern "C" EXPORT("a64_translate") a64wasm_batch *a64_translate(uint64_t pc, uint32_t max_blocks, int checked) {
    return a64wasm_translate(nullptr, read32_cb, pc, max_blocks, checked);
}
extern "C" EXPORT("a64_runtime_wasm") const uint8_t *a64_runtime_wasm() {
    size_t n;
    return a64wasm_runtime_wasm(&n);
}
extern "C" EXPORT("a64_runtime_len") uint32_t a64_runtime_len() {
    size_t n;
    a64wasm_runtime_wasm(&n);
    return uint32_t(n);
}
extern "C" EXPORT("a64_batch_wasm") const uint8_t *a64_batch_wasm(const a64wasm_batch *b) {
    size_t n;
    return a64wasm_batch_wasm(b, &n);
}
extern "C" EXPORT("a64_batch_len") uint32_t a64_batch_len(const a64wasm_batch *b) {
    size_t n;
    a64wasm_batch_wasm(b, &n);
    return uint32_t(n);
}
extern "C" EXPORT("a64_batch_blocks") uint32_t a64_batch_blocks(const a64wasm_batch *b) { return uint32_t(a64wasm_batch_blocks(b)); }
extern "C" EXPORT("a64_batch_pc") uint64_t a64_batch_pc(const a64wasm_batch *b, uint32_t i) { return a64wasm_batch_pc(b, i); }
extern "C" EXPORT("a64_batch_guest_insns") uint32_t a64_batch_guest_insns(const a64wasm_batch *b) { return uint32_t(a64wasm_batch_guest_insns(b)); }
extern "C" EXPORT("a64_batch_unsupported") uint32_t a64_batch_unsupported(const a64wasm_batch *b) { return uint32_t(a64wasm_batch_unsupported(b)); }
extern "C" EXPORT("a64_batch_unsupported_pc") uint64_t a64_batch_unsupported_pc(const a64wasm_batch *b, uint32_t i) { return a64wasm_batch_unsupported_pc(b, i); }
extern "C" EXPORT("a64_batch_unsupported_op") const char *a64_batch_unsupported_op(const a64wasm_batch *b, uint32_t i) { return a64wasm_batch_unsupported_op(b, i); }
extern "C" EXPORT("a64_batch_error") const char *a64_batch_error(const a64wasm_batch *b) { return a64wasm_batch_error(b); }
extern "C" EXPORT("a64_batch_free") void a64_batch_free(a64wasm_batch *b) { a64wasm_batch_free(b); }

// helpers: thin exports of the C helpers (pointers into this memory) for helpers.wat
extern "C" EXPORT("a64_vop") void a64_vop(int op, const uint8_t *a, const uint8_t *b, uint8_t *out) { a64wasm_vop(op, a, b, out); }
extern "C" EXPORT("a64_crc32") uint32_t a64_crc32(int op, uint32_t crc, uint64_t v) { return a64wasm_crc32(op, crc, v); }
extern "C" EXPORT("a64_fp") uint64_t a64_fp(uint32_t op, uint64_t a, uint64_t b, uint64_t c, uint32_t fpcr, uint32_t *fpsr) { return a64wasm_fp(op, a, b, c, fpcr, fpsr); }
extern "C" EXPORT("a64_fpv") void a64_fpv(uint32_t op, const uint8_t *a, const uint8_t *b, const uint8_t *c, uint8_t *out, uint32_t fpcr, uint32_t *fpsr) { a64wasm_fpv(op, a, b, c, out, fpcr, fpsr); }
extern "C" EXPORT("a64_vint") int a64_vint(uint32_t op, const uint8_t *a, const uint8_t *b, uint8_t *out) { return a64wasm_vint(op, a, b, out); }

// self-test of C++ exception handling (-fwasm-exceptions): a throw unwinding through frames is caught; returns the length of what()
__attribute__((noinline)) static void thrower(volatile int depth) {
    if (depth > 0) { thrower(depth - 1); return; }
    throw std::runtime_error("a64web exception self-test");
}
extern "C" EXPORT("a64_selftest_exceptions") int a64_selftest_exceptions() {
    try { thrower(3); } catch (const std::exception &e) { return int(strlen(e.what())); }
    return -1;
}
