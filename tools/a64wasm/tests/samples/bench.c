// Integer benchmark kernels (no FP/SIMD in the source; -fno-vectorize keeps the compiler from adding NEON).
// Each prints a checksum, so a wrong translation shows as a wrong number, not only as a time.
#include "rt.h"

#ifndef SCALE
#define SCALE 1
#endif

__attribute__((noinline)) static u64 fib(u64 n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); }

static u8 sieve_buf[1 << 21];
__attribute__((noinline)) static u64 sieve(u64 n) {
    for (u64 i = 0; i < n; i++) sieve_buf[i] = 1;
    sieve_buf[0] = sieve_buf[1] = 0;
    for (u64 i = 2; i * i < n; i++)
        if (sieve_buf[i])
            for (u64 j = i * i; j < n; j += i) sieve_buf[j] = 0;
    u64 c = 0;
    for (u64 i = 0; i < n; i++) c += sieve_buf[i];
    return c;
}

__attribute__((noinline)) static u32 crc32_bitwise(const u8 *p, u64 n) {
    u32 c = 0xffffffffu;
    for (u64 i = 0; i < n; i++) {
        c ^= p[i];
        for (int k = 0; k < 8; k++) c = (c >> 1) ^ (0xedb88320u & (0u - (c & 1)));
    }
    return ~c;
}

#define MN 96
static s32 ma[MN * MN], mb[MN * MN], mc[MN * MN];
__attribute__((noinline)) static u64 matmul(void) {
    for (int i = 0; i < MN * MN; i++) { ma[i] = (i * 7) % 13 - 6; mb[i] = (i * 5) % 11 - 5; }
    for (int i = 0; i < MN; i++)
        for (int j = 0; j < MN; j++) {
            s32 s = 0;
            for (int k = 0; k < MN; k++) s += ma[i * MN + k] * mb[k * MN + j];
            mc[i * MN + j] = s;
        }
    u64 h = 0;
    for (int i = 0; i < MN * MN; i++) h = h * 31 + (u32)mc[i];
    return h;
}

#define SN 100000
static u32 arr[SN];
__attribute__((noinline)) static void quicksort(u32 *a, s64 lo, s64 hi) {
    while (lo < hi) {
        u32 p = a[(lo + hi) / 2];
        s64 i = lo, j = hi;
        while (i <= j) {
            while (a[i] < p) i++;
            while (a[j] > p) j--;
            if (i <= j) { u32 t = a[i]; a[i] = a[j]; a[j] = t; i++; j--; }
        }
        if (j - lo < hi - i) { quicksort(a, lo, j); lo = i; }
        else { quicksort(a, i, hi); hi = j; }
    }
}
__attribute__((noinline)) static u64 sort_bench(void) {
    u32 x = 12345;
    for (int i = 0; i < SN; i++) { x = x * 1103515245u + 12345u; arr[i] = x >> 1; }
    quicksort(arr, 0, SN - 1);
    u64 h = 0;
    for (int i = 0; i < SN; i += 97) h = h * 1000003u ^ arr[i];
    for (int i = 1; i < SN; i++) if (arr[i - 1] > arr[i]) return 0;  // not sorted
    return h;
}

int main(void) {
    u64 total = 0;
    for (int r = 0; r < SCALE; r++) {
        u64 f = fib(27);
        u64 s = sieve(sizeof sieve_buf);
        u32 c = crc32_bitwise(sieve_buf, 1 << 18);
        u64 m = matmul();
        u64 q = sort_bench();
        if (r == 0) {
            puts_("fib "); put_dec((s64)f);
            puts_(" sieve "); put_dec((s64)s);
            puts_(" crc "); put_hex(c);
            puts_(" mat "); put_hex(m);
            puts_(" sort "); put_hex(q); puts_("\n");
        }
        total += f + s + c + m + q;
    }
    puts_("total "); put_hex(total); puts_("\n");
    return 0;
}
