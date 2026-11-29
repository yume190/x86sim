// XNU filt_wlupdate: ignored stale changes neither register nor wake a sync waiter.
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/event.h>

struct kevent_qos_s {
    uint64_t ident;
    int16_t filter;
    uint16_t flags;
    int32_t qos;
    uint64_t udata;
    uint32_t fflags, xflags;
    int64_t data;
    uint64_t ext[4];
};
extern int kevent_id(uint64_t, const struct kevent_qos_s *, int, struct kevent_qos_s *, int,
    void *, size_t *, unsigned int);
#define CHECK(e) do { if (!(e)) { fprintf(stderr, "line %d: %s\n", __LINE__, #e); exit(1); } } while (0)
#define WL_OPTIONS (0x400 | KEVENT_FLAG_ERROR_EVENTS | KEVENT_FLAG_IMMEDIATE)

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    const uint64_t queue = 0x776c7374616c65;
    struct kevent_qos_s anchor = { .ident = 2, .filter = EVFILT_USER, .flags = EV_ADD | EV_DISABLE };
    CHECK(kevent_id(queue, &anchor, 1, NULL, 0, NULL, NULL, WL_OPTIONS) == 0);
    uint64_t state = 2;
    const uint32_t commands[] = { 4 | 0x100, 8 | 0x100, 4, 8 | 0x100 };
    for (unsigned i = 0; i < sizeof commands / sizeof commands[0]; ++i) {
        struct kevent_qos_s in = {
            .ident = 1, .filter = -17, .flags = EV_ADD | EV_DISABLE | (i == 3 ? EV_RECEIPT : 0),
            .fflags = commands[i], .ext = { 0, (uintptr_t)&state, 2, 0 },
        }, out = {0};
        errno = 0;
        int n = kevent_id(queue, &in, 1, &out, 1, NULL, NULL, WL_OPTIONS);
        CHECK(n >= 0);
        printf("stale %s%s: n=%d error=%lld observed=%d\n", (commands[i] & 4) ? "wait" : "wake",
            i == 3 ? " receipt" : (commands[i] & 0x100) ? " ignored" : " error", n,
            (long long)(n ? out.data : 0), n ? out.ext[3] == state : 0);
    }
    struct kevent_qos_s del = { .ident = 1, .filter = -17, .flags = EV_DELETE | EV_ENABLE }, out = {0};
    CHECK(kevent_id(queue, &del, 1, &out, 1, NULL, NULL, WL_OPTIONS) == 1);
    printf("ignored changes leave no waiter: error=%lld\n", (long long)out.data);
    CHECK(out.data == ENOENT);
    anchor.flags = EV_DELETE;
    CHECK(kevent_id(queue, &anchor, 1, NULL, 0, NULL, NULL, WL_OPTIONS) == 0);
    return 0;
}
