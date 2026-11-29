// a64wasm samples: a freestanding runtime. No libSystem: XNU BSD syscalls straight through "svc #0x80" (x16 =
// syscall number, x0-x5 arguments, carry set on error), so the same Mach-O runs natively on an arm64 Mac and
// through a64wasm, which implements these syscalls in its runtime layer.
#pragma once

typedef unsigned long u64;
typedef long s64;
typedef unsigned int u32;
typedef int s32;
typedef unsigned char u8;

static inline long xnu_syscall3(long n, long a, long b, long c) {
    register long x16 __asm__("x16") = n;
    register long x0 __asm__("x0") = a;
    register long x1 __asm__("x1") = b;
    register long x2 __asm__("x2") = c;
    __asm__ volatile("svc #0x80" : "+r"(x0), "+r"(x1) : "r"(x16), "r"(x2) : "memory", "cc");
    return x0;
}
#define SYS_exit 1
#define SYS_write 4

__attribute__((noreturn)) static inline void sys_exit(int code) {
    xnu_syscall3(SYS_exit, code, 0, 0);
    __builtin_unreachable();
}
static inline long sys_write(int fd, const void *p, u64 n) { return xnu_syscall3(SYS_write, fd, (long)p, (long)n); }

static inline u64 rt_strlen(const char *s) { u64 n = 0; while (s[n]) n++; return n; }
static inline void puts_(const char *s) { sys_write(1, s, rt_strlen(s)); }
static inline void put_hex(u64 v) {
    char b[17];
    for (int i = 15; i >= 0; i--) { b[i] = "0123456789abcdef"[v & 15]; v >>= 4; }
    b[16] = 0;
    puts_(b);
}
static inline void put_dec(s64 v) {
    char b[24];
    int i = 23;
    b[i] = 0;
    u64 u = v < 0 ? -(u64)v : (u64)v;
    do { b[--i] = '0' + u % 10; u /= 10; } while (u);
    if (v < 0) b[--i] = '-';
    puts_(b + i);
}

#ifndef RT_NO_START
int main(void);
// LC_MAIN entry: dyld (native) or a64wasm calls it; no libSystem to return to, so exit here.
__attribute__((used, noreturn)) void start(void) { sys_exit(main()); }
#endif
