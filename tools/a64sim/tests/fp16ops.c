// Native/guest oracle for FEAT_FP16. Build with -march=armv8.2-a+fp16 -O1.
#include <stdint.h>
#include <stdio.h>
#include <string.h>

typedef struct { uint16_t h[8]; } vector;
typedef struct { vector v; uint32_t fpsr, nzcv; } result;
typedef void (*operation)(const vector *, const vector *, const vector *, uint64_t, uint64_t, result *);
#define OP(name, instruction) \
__attribute__((noinline)) static void name(const vector *a, const vector *b, const vector *d, uint64_t fpcr, uint64_t saved, result *out) { \
    __asm__ volatile( \
        "msr fpcr, %[control]\n isb\n msr fpsr, xzr\n msr nzcv, xzr\n" \
        "ldr q1, [%[a]]\n ldr q2, [%[b]]\n ldr q0, [%[d]]\n" \
        instruction "\n" \
        "str q0, [%[out]]\n mrs x9, fpsr\n str w9, [%[out], #16]\n" \
        "mrs x9, nzcv\n str w9, [%[out], #20]\n msr fpcr, %[saved]\n isb\n" \
        : : [a] "r"(a), [b] "r"(b), [d] "r"(d), [control] "r"(fpcr), [saved] "r"(saved), [out] "r"(out) \
        : "x9", "v0", "v1", "v2", "v10", "v12", "cc", "memory"); \
}
#define BIN(name, asmop) OP(name##4, asmop " v0.4h, v1.4h, v2.4h") OP(name##8, asmop " v0.8h, v1.8h, v2.8h") OP(name##s, asmop " h0, h1, h2")
#define VBIN(name, asmop) OP(name##4, asmop " v0.4h, v1.4h, v2.4h") OP(name##8, asmop " v0.8h, v1.8h, v2.8h")
BIN(add, "fadd") BIN(sub, "fsub") BIN(mul, "fmul") BIN(divide, "fdiv")
BIN(minimum, "fmin") BIN(maximum, "fmax") BIN(minnum, "fminnm") BIN(maxnum, "fmaxnm")
VBIN(mla, "fmla") VBIN(mls, "fmls") BIN(mulx, "fmulx")
BIN(eq, "fcmeq") BIN(gt, "fcmgt") BIN(ge, "fcmge")
BIN(age, "facge") BIN(agt, "facgt") BIN(abdiff, "fabd")
BIN(recps, "frecps") BIN(rsqrts, "frsqrts")
#define UN(name, asmop) OP(name##4, asmop " v0.4h, v1.4h") OP(name##8, asmop " v0.8h, v1.8h") OP(name##s, asmop " h0, h1")
UN(square_root, "fsqrt") UN(absolute, "fabs") UN(negate, "fneg")
UN(reciprocal, "frecpe") UN(rsqrt, "frsqrte")
UN(roundn, "frintn") UN(roundp, "frintp") UN(roundm, "frintm") UN(roundz, "frintz")
UN(rounda, "frinta") UN(roundx, "frintx") UN(roundi, "frinti")
#define CONV(name, asmop) OP(name##4, asmop " v0.4h, v1.4h") OP(name##8, asmop " v0.8h, v1.8h") OP(name##s, asmop " h0, h1")
CONV(cvtns, "fcvtns") CONV(cvtnu, "fcvtnu") CONV(cvtms, "fcvtms") CONV(cvtmu, "fcvtmu")
CONV(cvtps, "fcvtps") CONV(cvtpu, "fcvtpu") CONV(cvtas, "fcvtas") CONV(cvtau, "fcvtau")
CONV(cvtzs, "fcvtzs") CONV(cvtzu, "fcvtzu") CONV(signed_float, "scvtf") CONV(unsigned_float, "ucvtf")
OP(fixed_s4, "scvtf v0.4h, v1.4h, #7") OP(fixed_u8, "ucvtf v0.8h, v1.8h, #16")
OP(fixed_to_s4, "fcvtzs v0.4h, v1.4h, #7") OP(fixed_to_u8, "fcvtzu v0.8h, v1.8h, #16")
OP(fixed_ss, "scvtf h0, h1, #7") OP(fixed_us, "ucvtf h0, h1, #16")
OP(fixed_to_ss, "fcvtzs h0, h1, #7") OP(fixed_to_us, "fcvtzu h0, h1, #16")
#define ZERO(name, asmop) OP(name##4, asmop " v0.4h, v1.4h, #0.0") OP(name##s, asmop " h0, h1, #0.0")
ZERO(zero_eq, "fcmeq") ZERO(zero_gt, "fcmgt") ZERO(zero_ge, "fcmge") ZERO(zero_lt, "fcmlt") ZERO(zero_le, "fcmle")
#define PAIR(name, asmop) VBIN(name, asmop) OP(name##s, asmop " h0, v1.2h")
PAIR(pair_add, "faddp") PAIR(pair_min, "fminp") PAIR(pair_max, "fmaxp")
PAIR(pair_minnum, "fminnmp") PAIR(pair_maxnum, "fmaxnmp")
OP(reduce_min4, "fminv h0, v1.4h") OP(reduce_min8, "fminv h0, v1.8h")
OP(reduce_max4, "fmaxv h0, v1.4h") OP(reduce_max8, "fmaxv h0, v1.8h")
OP(reduce_minnum4, "fminnmv h0, v1.4h") OP(reduce_minnum8, "fminnmv h0, v1.8h")
OP(reduce_maxnum4, "fmaxnmv h0, v1.4h") OP(reduce_maxnum8, "fmaxnmv h0, v1.8h")
OP(fma_scalar, "fmadd h0, h1, h2, h0") OP(fms_scalar, "fmsub h0, h1, h2, h0")
OP(fnma_scalar, "fnmadd h0, h1, h2, h0") OP(fnms_scalar, "fnmsub h0, h1, h2, h0") OP(negative_mul, "fnmul h0, h1, h2")
OP(by_mul4, "fmul v0.4h, v1.4h, v2.h[7]") OP(by_mul8, "fmul v0.8h, v1.8h, v2.h[5]") OP(by_muls, "fmul h0, h1, v2.h[6]")
OP(by_mulx4, "fmulx v0.4h, v1.4h, v2.h[7]") OP(by_mulx8, "fmulx v0.8h, v1.8h, v2.h[5]") OP(by_mulxs, "fmulx h0, h1, v2.h[6]")
OP(by_mla4, "fmla v0.4h, v1.4h, v2.h[7]") OP(by_mla8, "fmla v0.8h, v1.8h, v2.h[5]") OP(by_mlas, "fmla h0, h1, v2.h[6]")
OP(by_mls4, "fmls v0.4h, v1.4h, v2.h[7]") OP(by_mls8, "fmls v0.8h, v1.8h, v2.h[5]") OP(by_mlss, "fmls h0, h1, v2.h[6]")
OP(compare, "fcmp h1, h2") OP(compare_exc, "fcmpe h1, h2")
OP(compare_zero, "fcmp h1, #0.0") OP(compare_zero_exc, "fcmpe h1, #0.0")
OP(cond_false, "cmp xzr, xzr\n fccmpe h1, h2, #0, ne") OP(cond_true, "cmp xzr, xzr\n fccmpe h1, h2, #0, eq")
OP(blocker, "mov v12.16b, v1.16b\n mov v10.16b, v2.16b\n .inst 0x2eca2580")
OP(to_single, "fcvtl v0.4s, v1.4h") OP(to_single_upper, "fcvtl2 v0.4s, v1.8h")
OP(from_single, "fcvtn v0.4h, v1.4s") OP(from_single_upper, "fcvtn2 v0.8h, v1.4s")
OP(scalar_to_single, "fcvt s0, h1") OP(scalar_to_double, "fcvt d0, h1")
OP(scalar_from_single, "fcvt h0, s1") OP(scalar_from_double, "fcvt h0, d1")
OP(int32_s, "ldr w9, [%[a]]\n scvtf h0, w9") OP(int32_u, "ldr w9, [%[a]]\n ucvtf h0, w9")
OP(int64_s, "ldr x9, [%[a]]\n scvtf h0, x9") OP(int64_u, "ldr x9, [%[a]]\n ucvtf h0, x9")
OP(int_fixed_s, "ldr x9, [%[a]]\n scvtf h0, x9, #32") OP(int_fixed_u, "ldr x9, [%[a]]\n ucvtf h0, x9, #48")
OP(to_int32, "fcvtzs w9, h1\n fmov s0, w9") OP(to_int64, "fcvtzu x9, h1\n fmov d0, x9")
OP(to_int_fixed, "fcvtzs x9, h1, #32\n fmov d0, x9")

struct test { const char *name; operation run; unsigned input_bits; };
#define T(name) {#name, name, 16}
#define T3(name) T(name##4), T(name##8), T(name##s)
#define TF(name, bits) {#name, name, bits}
static const struct test tests[] = {
    T3(add), T3(sub), T3(mul), T3(divide), T3(minimum), T3(maximum), T3(minnum), T3(maxnum),
    T(mla4), T(mla8), T(mls4), T(mls8), T3(mulx), T3(eq), T3(gt), T3(ge), T3(age), T3(agt), T3(abdiff),
    T3(recps), T3(rsqrts), T3(square_root), T3(absolute), T3(negate), T3(reciprocal), T3(rsqrt),
    T3(roundn), T3(roundp), T3(roundm), T3(roundz), T3(rounda), T3(roundx), T3(roundi),
    T3(cvtns), T3(cvtnu), T3(cvtms), T3(cvtmu), T3(cvtps), T3(cvtpu), T3(cvtas), T3(cvtau), T3(cvtzs), T3(cvtzu),
    T3(signed_float), T3(unsigned_float), T(fixed_s4), T(fixed_u8), T(fixed_to_s4), T(fixed_to_u8),
    T(fixed_ss), T(fixed_us), T(fixed_to_ss), T(fixed_to_us),
    T(zero_eq4), T(zero_eqs), T(zero_gt4), T(zero_gts), T(zero_ge4), T(zero_ges), T(zero_lt4), T(zero_lts), T(zero_le4), T(zero_les),
    T3(pair_add), T3(pair_min), T3(pair_max), T3(pair_minnum), T3(pair_maxnum),
    T(reduce_min4), T(reduce_min8), T(reduce_max4), T(reduce_max8), T(reduce_minnum4), T(reduce_minnum8), T(reduce_maxnum4), T(reduce_maxnum8),
    T(fma_scalar), T(fms_scalar), T(fnma_scalar), T(fnms_scalar), T(negative_mul),
    T(by_mul4), T(by_mul8), T(by_muls), T(by_mulx4), T(by_mulx8), T(by_mulxs),
    T(by_mla4), T(by_mla8), T(by_mlas), T(by_mls4), T(by_mls8), T(by_mlss),
    T(compare), T(compare_exc), T(compare_zero), T(compare_zero_exc), T(cond_false), T(cond_true), T(blocker),
    T(to_single), T(to_single_upper), TF(from_single, 32), TF(from_single_upper, 32), T(scalar_to_single), T(scalar_to_double),
    TF(scalar_from_single, 32), TF(scalar_from_double, 64), T(int32_s), T(int32_u), T(int64_s), T(int64_u), T(int_fixed_s), T(int_fixed_u),
    T(to_int32), T(to_int64), T(to_int_fixed)
};
static const uint16_t edge[] = {0,0x8000,1,0x8001,0x03ff,0x83ff,0x0400,0x8400,0x3555,0xb555,0x3c00,0xbc00,
    0x3c01,0x3bff,0x4000,0xc000,0x7bff,0xfbff,0x7c00,0xfc00,0x7e01,0xfe55,0x7c01,0xfc55};
static const uint32_t single[] = {0,0x80000000,1,0x80000001,0x3f800000,0x3f801000,0x3f803000,0x38800000,
    0x33000000,0x33800000,0x477fe000,0x477ff000,0x7f800000,0xff800000,0x7fc12345,0x7f812345};
static const uint64_t dual[] = {0,0x8000000000000000ULL,1,0x8000000000000001ULL,0x3ff0000000000000ULL,
    0x3ff0020000000000ULL,0x3ff0060000000000ULL,0x3f10000000000000ULL,0x3e60000000000000ULL,
    0x40effc0000000000ULL,0x7ff0000000000000ULL,0xfff0000000000000ULL,0x7ff8123456789abcULL,0x7ff0123456789abcULL};
static uint64_t hash(uint64_t h, const result *r) {
    const unsigned char *p = (const unsigned char *)r;
    for (size_t i = 0; i < sizeof(*r); ++i) h = (h ^ p[i]) * UINT64_C(1099511628211);
    return h;
}
int main(int argc, char **argv) {
    uint64_t saved; __asm__ volatile("mrs %0, fpcr" : "=r"(saved));
    const int smoke = argc == 2 && strcmp(argv[1], "--smoke") == 0;
    const int renderbox = argc == 2 && strcmp(argv[1], "--renderbox") == 0;
    const int narrow = argc == 2 && strcmp(argv[1], "--narrow") == 0;
    const unsigned rows = smoke ? 4 : sizeof(edge)/sizeof(edge[0]);
    for (unsigned control = 0; control < (smoke ? 1u : 16u); ++control) {
        const uint64_t fpcr = ((uint64_t)(control & 3) << 22) | ((uint64_t)(control >> 2 & 1) << 19) | ((uint64_t)(control >> 3) << 25);
        for (size_t t = 0; t < sizeof(tests)/sizeof(tests[0]); ++t) {
            if (narrow && strcmp(tests[t].name, "from_single") != 0 && strcmp(tests[t].name, "from_single_upper") != 0) continue;
            if (renderbox && strcmp(tests[t].name, "blocker") != 0 &&
                strncmp(tests[t].name, "add", 3) != 0 && strncmp(tests[t].name, "sub", 3) != 0 &&
                strncmp(tests[t].name, "mul", 3) != 0 && strncmp(tests[t].name, "eq", 2) != 0 &&
                strncmp(tests[t].name, "gt", 2) != 0 && strncmp(tests[t].name, "ge", 2) != 0 &&
                strncmp(tests[t].name, "minnum", 6) != 0 && strncmp(tests[t].name, "maxnum", 6) != 0 &&
                strncmp(tests[t].name, "pair_add", 8) != 0) continue;
            uint64_t digest = UINT64_C(14695981039346656037); uint32_t flags = 0;
            for (unsigned i = 0; i < rows; ++i) for (unsigned j = 0; j < rows; ++j) {
                vector a,b,d; result r;
                for (unsigned k = 0; k < 8; ++k) {
                    a.h[k] = edge[(i+k)%24]; b.h[k] = edge[(j+3*k)%24]; d.h[k] = edge[(i+j+5*k)%24];
                }
                if (tests[t].input_bits == 32) for (unsigned k = 0; k < 4; ++k) { uint32_t v = single[(i+j+k)%16]; memcpy(&a.h[2*k], &v, 4); }
                if (tests[t].input_bits == 64) for (unsigned k = 0; k < 2; ++k) { uint64_t v = dual[(i+j+k)%14]; memcpy(&a.h[4*k], &v, 8); }
                tests[t].run(&a,&b,&d,fpcr,saved,&r); digest = hash(digest,&r); flags |= r.fpsr;
            }
            printf("%-20s fpcr=%08llx hash=%016llx fpsr=%08x\n", tests[t].name,(unsigned long long)fpcr,(unsigned long long)digest,flags);
        }
    }
    return 0;
}
