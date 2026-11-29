// Calls and returns, recursion, indirect calls through a pointer table in __DATA (chained-fixup rebases), a switch
// jump table (indirect branch), stack frames, globals, 32/64-bit arithmetic, division, flags.
#include "rt.h"

__attribute__((noinline)) static u64 fib(u64 n) { return n < 2 ? n : fib(n - 1) + fib(n - 2); }
__attribute__((noinline)) static s64 ackermann_lite(s64 m, s64 n) {
    if (m == 0) return n + 1;
    if (n == 0) return ackermann_lite(m - 1, 1);
    return ackermann_lite(m - 1, ackermann_lite(m, n - 1));
}

typedef s64 (*binop)(s64, s64);
__attribute__((noinline)) static s64 op_add(s64 a, s64 b) { return a + b; }
__attribute__((noinline)) static s64 op_sub(s64 a, s64 b) { return a - b; }
__attribute__((noinline)) static s64 op_mul(s64 a, s64 b) { return a * b; }
__attribute__((noinline)) static s64 op_div(s64 a, s64 b) { return b ? a / b : 0; }
__attribute__((noinline)) static s64 op_mod(s64 a, s64 b) { return b ? a % b : 0; }
static binop ops[] = {op_add, op_sub, op_mul, op_div, op_mod};  // pointers: rebased at load
static const char *names[] = {"add", "sub", "mul", "div", "mod"};

__attribute__((noinline)) static int classify(int x) {
    switch (x) {  // dense: a jump table
    case 0: return 11;
    case 1: return 22;
    case 2: return 33;
    case 3: return 44;
    case 4: return 55;
    case 5: return 66;
    case 6: return 77;
    default: return -1;
    }
}

static u64 counter;
__attribute__((noinline)) static void bump(u64 *p, int by) { *p += (u64)by; }

int main(void) {
    puts_("fib(20)="); put_dec((s64)fib(20)); puts_("\n");
    puts_("ack(2,3)="); put_dec(ackermann_lite(2, 3)); puts_("\n");
    for (int i = 0; i < 5; i++) {
        puts_(names[i]); puts_("(-1234567,89)="); put_dec(ops[i](-1234567, 89)); puts_("\n");
    }
    int sum = 0;
    for (int i = -1; i < 9; i++) sum += classify(i);
    puts_("classify sum="); put_dec(sum); puts_("\n");
    for (int i = 0; i < 100; i++) bump(&counter, i);
    puts_("counter="); put_dec((s64)counter); puts_("\n");
    u32 w = 0xdeadbeefu;
    u64 x = 0x0123456789abcdefull;
    puts_("mix="); put_hex((u64)(w * 2654435761u) ^ (x >> 7) ^ (x << 13) ^ (u64)((s64)(s32)w >> 3)); puts_("\n");
    s64 q = -9223372036854775807ll - 1;
    puts_("udiv="); put_hex((u64)q / 7u); puts_(" sdiv="); put_dec(q / 7); puts_("\n");
    return (int)(fib(10) & 0xff);  // 55
}
