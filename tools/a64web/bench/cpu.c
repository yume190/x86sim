// iOS-simulator CPU probes. Each window has identical work; compare ns/iteration across engines.
#include <inttypes.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <time.h>
#ifdef OBJC_BENCH
#include <objc/message.h>
#include <objc/runtime.h>
static uintptr_t step(id self, SEL cmd, uintptr_t x) {
    (void)self; (void)cmd;
    return (x ^ (x >> 7)) * 1664525u + 1013904223u;
}
static void initialize(id self, SEL cmd) { (void)self; (void)cmd; }
#else
static uint32_t data[16384];
__attribute__((noinline)) static uint32_t step(uint32_t x) {
    uint32_t i = x & 16383;
    uint32_t y = data[i];
    x = (x ^ y) * 1664525u + 1013904223u;
    data[i] = (y << 5 | y >> 27) ^ x;
    return x;
}
#endif
static uint64_t now(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (uint64_t)t.tv_sec * 1000000000ull + t.tv_nsec;
}
int main(int argc, char **argv) {
    unsigned windows = argc > 1 ? (unsigned)strtoul(argv[1], 0, 0) : 12;
    uint64_t iterations = argc > 2 ? strtoull(argv[2], 0, 0) : 1000000;
    uintptr_t x = 123456789;
#ifdef OBJC_BENCH
    Class cls = objc_allocateClassPair(Nil, "A64WebBench", 0);
    SEL sel = sel_registerName("step:");
    class_addMethod(cls, sel, (IMP)step, "Q@:Q");
    class_addMethod(object_getClass((id)cls), sel_registerName("initialize"), (IMP)initialize, "v@:");
    objc_registerClassPair(cls);
    id object = class_createInstance(cls, 0);
    uintptr_t (*send)(id, SEL, uintptr_t) = (void *)objc_msgSend;
    const char *name = "objc";
#else
    for (unsigned i = 0; i < 16384; i++) data[i] = i * 2654435761u;
    const char *name = "memcall";
#endif
    setvbuf(stdout, NULL, _IOLBF, 0);
    for (unsigned w = 0; w < windows; w++) {
        uint64_t start = now();
        for (uint64_t i = 0; i < iterations; i++) {
#ifdef OBJC_BENCH
            x = send(object, sel, x);
#else
            x = step((uint32_t)x);
#endif
        }
        uint64_t elapsed = now() - start;
        printf("WINDOW %s %u %" PRIu64 " %" PRIu64 " %" PRIuPTR "\n", name, w, iterations, elapsed, x);
    }
#ifdef OBJC_BENCH
    object_dispose(object);
#endif
    return 0;
}
