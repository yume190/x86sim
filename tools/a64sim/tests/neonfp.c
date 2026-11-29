// Driver of the generated NEON / floating-point cases (gen-neonfp.py): one line per case,
// "<case> <q0 high:low> <x0> <nzcv>" in hex.
#include <stdint.h>
#include <stdio.h>

long run_cases(uint64_t *out);
static uint64_t results[4 * 4096];

int main(void) {
    const long n = run_cases(results);
    for (long i = 0; i < n; i++) {
        const uint64_t *r = &results[4 * i];
        printf("%ld %016llx%016llx %016llx %llx\n", i, (unsigned long long)r[1], (unsigned long long)r[0],
               (unsigned long long)r[2], (unsigned long long)(r[3] >> 28));
    }
    return 0;
}
