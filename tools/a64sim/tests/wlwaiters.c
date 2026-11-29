// XNU EVFILT_WORKLOOP SYNC_WAKE targets one synchronization knote, not every waiter on its workloop.
#include <dispatch/dispatch.h>
#include <mach/mach.h>
#include <errno.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/event.h>
#include <unistd.h>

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
#define OPTIONS (0x400 | KEVENT_FLAG_ERROR_EVENTS)
static const uint64_t queue = 0x776c776169746572;
static atomic_uint ready, returned;

static void *waiter(void *argument) {
    unsigned which = (unsigned)(uintptr_t)argument;
    struct kevent_qos_s in = { .ident = 10 + which, .filter = -17,
        .flags = EV_ADD | EV_DISABLE, .fflags = 4 }, out = {0};
    atomic_fetch_add(&ready, 1);
    int n = kevent_id(queue, &in, 1, &out, 1, NULL, NULL, OPTIONS);
    if (n != 0) fprintf(stderr, "waiter %u: n=%d errno=%d flags=%#x data=%lld\n", which, n, errno, out.flags, (long long)out.data);
    CHECK(n == 0);
    atomic_fetch_or(&returned, 1u << which);
    return NULL;
}

static void wake_one(unsigned which) {
    struct kevent_qos_s in = { .ident = 10 + which, .filter = -17,
        .flags = EV_ADD | EV_DISABLE, .fflags = 8 };
    CHECK(kevent_id(queue, &in, 1, NULL, 0, NULL, NULL, OPTIONS) == 0);
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    struct kevent_qos_s anchor = { .ident = 1, .filter = EVFILT_USER, .flags = EV_ADD | EV_DISABLE };
    CHECK(kevent_id(queue, &anchor, 1, NULL, 0, NULL, NULL, OPTIONS) == 0);
    pthread_t threads[2];
    for (unsigned i = 0; i < 2; ++i) CHECK(pthread_create(&threads[i], NULL, waiter, (void *)(uintptr_t)i) == 0);
    while (atomic_load(&ready) != 2) usleep(1000);
    wake_one(0);
    while (!(atomic_load(&returned) & 1)) usleep(1000);
    usleep(25000);
    unsigned first = atomic_load(&returned);
    printf("first wake: first=%u second=%u\n", first & 1, (first >> 1) & 1);
    wake_one(1);
    for (unsigned i = 0; i < 2; ++i) CHECK(pthread_join(threads[i], NULL) == 0);
    printf("second wake: returned=%u\n", atomic_load(&returned));
    dispatch_semaphore_t parked = dispatch_semaphore_create(0);
    __block mach_port_t worker_port = MACH_PORT_NULL;
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_DEFAULT, 0), ^{
        worker_port = mach_thread_self();
        dispatch_semaphore_signal(parked);
    });
    CHECK(dispatch_semaphore_wait(parked, DISPATCH_TIME_FOREVER) == 0);
    usleep(25000);
    uint64_t owner = (worker_port & ~3u) | 2;
    struct kevent_qos_s discover = { .ident = 20, .filter = -17,
        .flags = EV_ADD | EV_DISABLE, .fflags = 8 | 0x80,
        .ext = { 0, (uintptr_t)&owner, 0, 0 } }, out = {0};
    int n = kevent_id(queue, &discover, 1, &out, 1, NULL, NULL, OPTIONS);
    CHECK(n == 0 || (n == 1 && (out.flags & EV_ERROR)));
    long long error = n ? out.data : 0;
    printf("parked worker owner: error=%lld\n", error);
    CHECK(mach_port_deallocate(mach_task_self(), worker_port) == KERN_SUCCESS);
    dispatch_release(parked);
    anchor.flags = EV_DELETE;
    CHECK(kevent_id(queue, &anchor, 1, NULL, 0, NULL, NULL, OPTIONS) == 0);
    return first == 1 && atomic_load(&returned) == 3 && error == 0 ? 0 : 1;
}
