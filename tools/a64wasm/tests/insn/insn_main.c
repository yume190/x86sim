// Driver of the generated instruction cases (gen-insn.py): one line per case, "<x0> <nzcv>" in hex.
#include "rt.h"

long run_cases(u64 *out);
static u64 results[2 * 4096];

int main(void) {
    const long n = run_cases(results);
    for (long i = 0; i < n; i++) {
        put_hex(results[2 * i]);
        puts_(" ");
        put_hex(results[2 * i + 1] >> 28);
        puts_("\n");
    }
    return 0;
}
