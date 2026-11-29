// Floating point: the backend has no FP lowering yet. The test expects a clean refusal (exit 122, the block's pc),
// never a wrong number. Natively it prints "fp 2499975000".
#include "rt.h"

__attribute__((noinline)) static double accumulate(int n) {
    double s = 0;
    for (int i = 0; i < n; i++) s += i * 0.5;
    return s;
}

int main(void) {
    puts_("fp ");
    put_dec((s64)(accumulate(100000) * 1.0));
    puts_("\n");
    return 0;
}
