/* a64wasm dynamic translation C API (docs/WASM.md): arm64 code -> WebAssembly modules while the program runs.
 * Used by tools/a64sim. A batch starts at a pc and follows the static successors of its function (branch targets,
 * side exits, call return addresses; not into callees) up to max_blocks blocks; the result is one module that
 * imports env.memory (memory64: guest address == linear address), env.table (funcref), env.table_base (i32) and
 * a64.die(i32, i64), a64.svc(i32), a64.cntpct() -> i64, and puts block i at table element table_base + i. It depends
 * only on the instruction words read, so one module serves every process: the caller grows the table, instantiates
 * the module with table_base = the first new element and enters each block pc into the pc hash table (abi.h, abi::dyn). */
#pragma once
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct a64wasm_batch a64wasm_batch;
/* reads the instruction word at a guest address; 0 if not readable (the block ends before it) */
typedef int (*a64wasm_read32_fn)(void *ctx, uint64_t addr, uint32_t *out);

/* checked: bounds-check guest accesses against [kWindowLo, kWindowHi) (a fault instead of touching runtime state) */
a64wasm_batch *a64wasm_translate(void *ctx, a64wasm_read32_fn read32, uint64_t pc, uint32_t max_blocks, int checked);
/* the runtime module: no imports, exports the pure helpers every batch imports from "rt" (umulh, smulh, udiv32,
 * udiv64, sdiv32, sdiv64, bswap32, bswap64); compile and instantiate it once, before the first batch */
const uint8_t *a64wasm_runtime_wasm(size_t *len);
const uint8_t *a64wasm_batch_wasm(const a64wasm_batch *b, size_t *len);
size_t a64wasm_batch_blocks(const a64wasm_batch *b);
uint64_t a64wasm_batch_pc(const a64wasm_batch *b, size_t i);
size_t a64wasm_batch_guest_insns(const a64wasm_batch *b);
/* blocks whose code stops the run (an IR opcode the backend does not lower): pc and opcode name */
size_t a64wasm_batch_unsupported(const a64wasm_batch *b);
uint64_t a64wasm_batch_unsupported_pc(const a64wasm_batch *b, size_t i);
const char *a64wasm_batch_unsupported_op(const a64wasm_batch *b, size_t i);
/* non-null if translation itself failed */
const char *a64wasm_batch_error(const a64wasm_batch *b);
void a64wasm_batch_free(a64wasm_batch *b);

/* Helpers the runtime provides to dynamic modules as imports, implemented with dynarmic's own reference code:
 *   a64.vop(op, a, b) -> v128: op 0 AESD round, 1 AESE round, 2 AESIMC, 3 AESMC (on a; b unused), 4 PMULL.1Q
 *     (lower 64 bits), 5 PMUL.16B, 6 PMULL.8H (lower 8 bytes), 7 the SM4 S-box on every byte of a
 *   a64.crc32(op, crc, value) -> i32: op = (castagnoli ? 4 : 0) | log2 bytes */
void a64wasm_vop(int op, const uint8_t a[16], const uint8_t b[16], uint8_t out[16]);
/* a64.fp(op, a, b, c) -> i64: ARM floating point by dynarmic's soft-float code, with the guest's FPCR; the
 * cumulative exception bits it raises are ORed into *fpsr. op: bits 0-7 kind (A64WASM_FP_*), 8-9 operand size and
 * 10-11 result size (0 half, 1 single, 2 double), 12-14 rounding (FP::RoundingMode), 15 exact / unsigned,
 * 16-22 fbits. a, b, c: operands (bit patterns, zero-extended). CMPEQ gives all ones if equal, else 0. */
enum {
    A64WASM_FP_MULADD = 1, A64WASM_FP_MULSUB, A64WASM_FP_RECPE, A64WASM_FP_RSQRTE, A64WASM_FP_RECPS, A64WASM_FP_RSQRTS,
    A64WASM_FP_RECPX, A64WASM_FP_ROUNDINT, A64WASM_FP_CONVERT, A64WASM_FP_TOFIXED, A64WASM_FP_CMPEQ,
    A64WASM_FP_ADD, A64WASM_FP_SUB, A64WASM_FP_MUL, A64WASM_FP_DIV, A64WASM_FP_SQRT,
    A64WASM_FP_MIN, A64WASM_FP_MAX, A64WASM_FP_MINNUM, A64WASM_FP_MAXNUM, A64WASM_FP_MULX,
    A64WASM_FP_CMPGT, A64WASM_FP_CMPGE, A64WASM_FP_COMPARE, A64WASM_FP_FROMFIXED
};
uint64_t a64wasm_fp(uint32_t op, uint64_t a, uint64_t b, uint64_t c, uint32_t fpcr, uint32_t *fpsr);
/* a64.fpv(op, a, b, c) -> v128: a64.fp on every lane of the operand size (CONVERT: the lower 4 lanes, half <-> single,
 * the rest of the result zero) */
void a64wasm_fpv(uint32_t op, const uint8_t a[16], const uint8_t b[16], const uint8_t c[16], uint8_t out[16],
                 uint32_t fpcr, uint32_t *fpsr);
/* a64.vint(op, a, b) -> v128: integer NEON lane by lane (saturating ops by the ARM pseudocode, with infinite
 * precision); returns 1 if a lane saturated (the caller sets FPSR.QC). op: bits 0-7 kind (A64WASM_VI_*), 8-9 lane
 * size (0 8, 1 16, 2 32, 3 64 bits; narrowing and SQDMULL: the source lanes), 16-23 the SQSHLU immediate.
 * Register shifts take the signed low byte of b's lane. SUQADD/USQADD: a = Vn, b = Vd (the accumulator). */
enum {
    A64WASM_VI_SQADD = 1, A64WASM_VI_SQSUB, A64WASM_VI_UQADD, A64WASM_VI_UQSUB, A64WASM_VI_SQABS, A64WASM_VI_SQNEG,
    A64WASM_VI_SUQADD, A64WASM_VI_USQADD, A64WASM_VI_SQDMULH, A64WASM_VI_SQRDMULH, A64WASM_VI_SQDMULL,
    A64WASM_VI_SQXTN, A64WASM_VI_SQXTUN, A64WASM_VI_UQXTN, A64WASM_VI_SQSHL, A64WASM_VI_UQSHL, A64WASM_VI_SQSHLU,
    A64WASM_VI_SRSHL, A64WASM_VI_URSHL, A64WASM_VI_URECPE, A64WASM_VI_URSQRTE
};
int a64wasm_vint(uint32_t op, const uint8_t a[16], const uint8_t b[16], uint8_t out[16]);
uint32_t a64wasm_crc32(int op, uint32_t crc, uint64_t value);

#ifdef __cplusplus
}
#endif
