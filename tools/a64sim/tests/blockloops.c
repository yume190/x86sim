// Native/guest oracle for byte-scan control flow and cooperative block-budget yields.
// --fault is guest-only: stdout gives the exact exported block PC for stderr checks.
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#define CHECK(e) do { if (!(e)) { fprintf(stderr, "line %d: %s\n", __LINE__, #e); exit(1); } } while (0)

struct scan_result { uint64_t sum, classes, hash; };
struct handshake { _Atomic uint32_t request, reply; };
extern uint64_t blockloops_scan(const unsigned char *, uint64_t, struct scan_result *);
extern void blockloops_handshake(struct handshake *, uint32_t);
extern unsigned blockloops_fault(const unsigned char *);
extern const unsigned char blockloops_fault_load[];

// The loop returns to Lscan_limit, not the function entry. Classification has
// nested branches sharing NZCV across block boundaries, including exact edges.
__asm__(
    ".text\n"
    ".p2align 2\n"
    ".globl _blockloops_scan\n"
    "_blockloops_scan:\n"
    "mov x3, #0\n"
    "mov x4, #0\n"
    "mov x5, #0\n"
    "mov x8, #0\n"
    "b Lscan_limit\n"
    "Lscan_advance:\n"
    "add x3, x3, #1\n"
    "Lscan_limit:\n"
    "cmp x3, x1\n"
    "b.hs Lscan_done\n"
    "ldrb w6, [x0, x3]\n"
    "cbz w6, Lscan_done\n"
    "add x4, x4, x6\n"
    "add x8, x8, x8, lsl #5\n"
    "add x8, x8, x6\n"
    "cmp w6, #128\n"
    "b.hs Lscan_high\n"
    "cmp w6, #64\n"
    "b.lt Lscan_small\n"
    "b.eq Lscan_64\n"
    "add x5, x5, #3\n"
    "b Lscan_advance\n"
    "Lscan_small:\n"
    "add x5, x5, #1\n"
    "b Lscan_advance\n"
    "Lscan_64:\n"
    "add x5, x5, #2\n"
    "b Lscan_advance\n"
    "Lscan_high:\n"
    "b.eq Lscan_128\n"
    "cmp w6, #192\n"
    "b.lo Lscan_mid_high\n"
    "b.eq Lscan_192\n"
    "add x5, x5, #7\n"
    "b Lscan_advance\n"
    "Lscan_128:\n"
    "add x5, x5, #4\n"
    "b Lscan_advance\n"
    "Lscan_mid_high:\n"
    "add x5, x5, #5\n"
    "b Lscan_advance\n"
    "Lscan_192:\n"
    "add x5, x5, #6\n"
    "b Lscan_advance\n"
    "Lscan_done:\n"
    "str x4, [x2]\n"
    "str x5, [x2, #8]\n"
    "str x8, [x2, #16]\n"
    "mov x0, x3\n"
    "ret\n"

    ".p2align 2\n"
    ".globl _blockloops_handshake\n"
    "_blockloops_handshake:\n"
    "add x2, x0, #4\n"
    "stlr w1, [x0]\n"
    // No calls or syscalls after publishing request. The guest must exhaust a
    // block budget to let the other pthread observe it and publish its reply.
    "Lhandshake_wait:\n"
    "ldar w3, [x2]\n"
    "cmp w3, w1\n"
    "b.ne Lhandshake_wait\n"
    "ret\n"

    ".p2align 2\n"
    ".globl _blockloops_fault\n"
    "_blockloops_fault:\n"
    "mov x1, #7\n"
    "b _blockloops_fault_load\n"
    ".globl _blockloops_fault_load\n"
    "_blockloops_fault_load:\n"
    "ldrb w0, [x0]\n"
    "add w0, w0, w1\n"
    "ret\n"
);

static void scan(const char *name, const unsigned char *bytes, size_t length) {
    struct scan_result actual, expected = {0};
    size_t stop = 0;
    while (stop < length && bytes[stop]) {
        unsigned b = bytes[stop++];
        expected.sum += b;
        expected.classes += b < 64 ? 1 : b == 64 ? 2 : b < 128 ? 3 :
                            b == 128 ? 4 : b < 192 ? 5 : b == 192 ? 6 : 7;
        expected.hash = expected.hash * 33 + b;
    }
    CHECK(blockloops_scan(bytes, length, &actual) == stop);
    CHECK(actual.sum == expected.sum);
    CHECK(actual.classes == expected.classes);
    CHECK(actual.hash == expected.hash);
    printf("scan %s n=%zu stop=%zu sum=%llu classes=%llu hash=%016llx\n", name, length, stop,
           (unsigned long long)actual.sum, (unsigned long long)actual.classes,
           (unsigned long long)actual.hash);
}

static struct handshake exchange;
enum { ROUNDS = 8 };
static void *responder(void *unused) {
    (void)unused;
    for (uint32_t round = 1; round <= ROUNDS; ++round) {
        while (atomic_load_explicit(&exchange.request, memory_order_acquire) != round) {}
        atomic_store_explicit(&exchange.reply, round, memory_order_release);
    }
    return NULL;
}

int main(int argc, char **argv) {
    if (argc == 2 && strcmp(argv[1], "--fault") == 0) {
        printf("fault blockloops_fault_load=0x%llx\n",
               (unsigned long long)(uintptr_t)blockloops_fault_load);
        CHECK(fflush(stdout) == 0);
        (void)blockloops_fault((const unsigned char *)(uintptr_t)UINT64_C(0xfffffffffffff000));
        fputs("fault load unexpectedly returned\n", stderr);
        return 1;
    }
    CHECK(argc == 1);
    unsigned char bytes[4098];
    scan("empty", NULL, 0);
    memset(bytes, 0, sizeof(bytes));
    scan("zero", bytes, 33);
    memset(bytes, 1, sizeof(bytes));
    scan("ones", bytes, 33);
    memset(bytes, 255, sizeof(bytes));
    scan("high", bytes, 33);
    const unsigned char edges[] = {1, 63, 64, 65, 127, 128, 129, 191, 192, 193, 255};
    scan("edges", edges, sizeof(edges));

    const size_t lengths[] = {1, 2, 3, 4, 5, 15, 16, 17, 63, 64, 65, 191, 192, 193,
                              255, 256, 257, 4095, 4096, 4097};
    for (size_t i = 0; i < sizeof(bytes); ++i) bytes[i] = (unsigned char)((i * 73 + 19) % 255 + 1);
    for (size_t i = 0; i < sizeof(lengths) / sizeof(lengths[0]); ++i)
        scan("bounded", bytes, lengths[i]);
    const size_t zeros[] = {0, 1, 16, 191, 256, 4096};
    for (size_t i = 0; i < sizeof(zeros) / sizeof(zeros[0]); ++i) {
        unsigned char saved = bytes[zeros[i]];
        bytes[zeros[i]] = 0;
        scan("embedded", bytes, sizeof(bytes));
        bytes[zeros[i]] = saved;
    }

    pthread_t thread;
    CHECK(pthread_create(&thread, NULL, responder, NULL) == 0);
    for (uint32_t round = 1; round <= ROUNDS; ++round) {
        blockloops_handshake(&exchange, round);
        CHECK(atomic_load_explicit(&exchange.reply, memory_order_acquire) == round);
    }
    CHECK(pthread_join(thread, NULL) == 0);
    printf("handshake rounds=%u request=%u reply=%u\n", ROUNDS,
           atomic_load(&exchange.request), atomic_load(&exchange.reply));
    return 0;
}
