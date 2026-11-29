// XNU kern_event.c: EV_DISPATCH2 deletion, deferred touches and libdispatch cancellation.
#include <dispatch/dispatch.h>
#include <errno.h>
#include <mach/mach.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/event.h>
#include <unistd.h>

// event_private.h ABI; the public simulator SDK does not expose these entry points.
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
extern int kevent_qos(int, const struct kevent_qos_s *, int, struct kevent_qos_s *, int,
    void *, size_t *, unsigned int);
extern int kevent_id(uint64_t, const struct kevent_qos_s *, int, struct kevent_qos_s *, int,
    void *, size_t *, unsigned int);
#define KEVENT_FLAG_WORKLOOP 0x400
#define CHECK(e) do { if (!(e)) { fprintf(stderr, "line %d: %s\n", __LINE__, #e); exit(1); } } while (0)

static int change(int id_api, uint64_t queue, uint16_t flags, uint32_t fflags) {
    struct kevent_qos_s in = {
        .ident = 1, .filter = EVFILT_USER, .flags = flags | EV_UDATA_SPECIFIC,
        .qos = 0x1000, .udata = 0x1234, .fflags = fflags,
    }, out = {0};
    unsigned int options = KEVENT_FLAG_IMMEDIATE | KEVENT_FLAG_ERROR_EVENTS;
    errno = 0;
    int n = id_api ? kevent_id(queue, &in, 1, &out, 1, NULL, NULL, options | KEVENT_FLAG_WORKLOOP)
                   : kevent_qos((int)queue, &in, 1, &out, 1, NULL, NULL, options);
    if (n == -1) return errno;
    CHECK(n == 0 || (n == 1 && (out.flags & EV_ERROR)));
    return n ? (int)out.data : 0;
}

static void update(int id_api, uint64_t queue, const char *label, uint16_t flags, uint32_t fflags) {
    printf("%s %s: error=%d\n", id_api ? "id" : "qos", label, change(id_api, queue, flags, fflags));
}

static void drain(int queue, const char *label) {
    struct kevent_qos_s out = {0};
    int n = kevent_qos(queue, NULL, 0, &out, 1, NULL, NULL, KEVENT_FLAG_IMMEDIATE);
    CHECK(n >= 0);
    printf("qos %s: n=%d delete=%d oneshot=%d dispatch2=%d fflags=%u data=%lld identity=%d\n",
        label, n, !!(out.flags & EV_DELETE), !!(out.flags & EV_ONESHOT),
        (out.flags & EV_DISPATCH2) == EV_DISPATCH2, out.fflags, (long long)out.data,
        n == 1 && out.ident == 1 && out.udata == 0x1234 && out.filter == EVFILT_USER);
}

static void qos_sequences(void) {
    int queue = kqueue();
    CHECK(queue >= 0);
    update(0, queue, "oneshot add", EV_ADD | EV_ONESHOT | EV_DISPATCH2 | EV_CLEAR,
        NOTE_TRIGGER | NOTE_FFCOPY | 0x12);
    drain(queue, "oneshot delivery");
    update(0, queue, "oneshot owner delete-enable", EV_DELETE | EV_ENABLE, 0);
    update(0, queue, "oneshot missing delete", EV_DELETE | EV_ENABLE, 0);

    update(0, queue, "enabled add", EV_ADD | EV_DISPATCH2 | EV_CLEAR, 0);
    update(0, queue, "enabled delete-enable", EV_DELETE | EV_ENABLE, 0);
    drain(queue, "enabled after delete");
    update(0, queue, "enabled missing delete", EV_DELETE, 0);
    update(0, queue, "plain enabled add", EV_ADD | EV_DISPATCH2 | EV_CLEAR, 0);
    update(0, queue, "plain enabled delete", EV_DELETE, 0);
    update(0, queue, "plain enabled missing", EV_DELETE, 0);

    update(0, queue, "disabled add", EV_ADD | EV_DISPATCH2 | EV_CLEAR | EV_DISABLE, 0);
    update(0, queue, "disabled delete", EV_DELETE, 0);
    update(0, queue, "deferred touch-trigger", 0, NOTE_TRIGGER | NOTE_FFCOPY | 0x34);
    update(0, queue, "deferred disable", EV_DISABLE, 0);
    update(0, queue, "deferred add-disable", EV_ADD | EV_DISPATCH2 | EV_CLEAR | EV_DISABLE, 0);
    drain(queue, "deferred disabled");
    update(0, queue, "deferred enable", EV_ENABLE, 0);
    drain(queue, "deferred delete delivery");
    update(0, queue, "deferred missing delete", EV_DELETE | EV_ENABLE, 0);

    update(0, queue, "oneshot deferred add", EV_ADD | EV_ONESHOT | EV_DISPATCH2 | EV_CLEAR,
        NOTE_TRIGGER | NOTE_FFCOPY | 0x56);
    drain(queue, "oneshot deferred delivery");
    update(0, queue, "oneshot plain delete", EV_DELETE, 0);
    update(0, queue, "oneshot repeated delete", EV_DELETE, 0);
    update(0, queue, "oneshot deferred touch", 0, NOTE_TRIGGER | NOTE_FFCOPY | 0x78);
    update(0, queue, "oneshot deferred disable", EV_DISABLE, 0);
    update(0, queue, "oneshot deferred add", EV_ADD | EV_DISPATCH2 | EV_CLEAR | EV_DISABLE, 0);
    update(0, queue, "oneshot deferred enable", EV_ENABLE, 0);
    drain(queue, "oneshot delete delivery");
    update(0, queue, "oneshot final missing", EV_DELETE | EV_ENABLE, 0);
    CHECK(close(queue) == 0);
}

static void id_sequences(void) {
    // Keep a disabled anchor so the dynamic workloop survives between calls. No asynchronous events are requested.
    const uint64_t queue = 0x6b716465666572;
    struct kevent_qos_s anchor = {
        .ident = 2, .filter = EVFILT_USER, .flags = EV_ADD | EV_DISABLE, .qos = 0x1000,
    };
    CHECK(kevent_id(queue, &anchor, 1, NULL, 0, NULL, NULL,
        KEVENT_FLAG_WORKLOOP | KEVENT_FLAG_ERROR_EVENTS) == 0);
    update(1, queue, "enabled add", EV_ADD | EV_DISPATCH2 | EV_CLEAR, 0);
    update(1, queue, "enabled delete-enable", EV_DELETE | EV_ENABLE, 0);
    update(1, queue, "enabled missing delete", EV_DELETE, 0);
    update(1, queue, "disabled add", EV_ADD | EV_DISPATCH2 | EV_CLEAR | EV_DISABLE, 0);
    update(1, queue, "disabled delete", EV_DELETE, 0);
    update(1, queue, "deferred touch", 0, 0);
    update(1, queue, "deferred disable", EV_DISABLE, 0);
    update(1, queue, "deferred add-disable", EV_ADD | EV_DISPATCH2 | EV_CLEAR | EV_DISABLE, 0);
    update(1, queue, "deferred owner delete-enable", EV_DELETE | EV_ENABLE, 0);
    update(1, queue, "deferred missing delete", EV_DELETE, 0);
    anchor.flags = EV_DELETE;
    CHECK(kevent_id(queue, &anchor, 1, NULL, 0, NULL, NULL,
        KEVENT_FLAG_WORKLOOP | KEVENT_FLAG_ERROR_EVENTS) == 0);
}

static void mach_recv_cancel(int deliver) {
    mach_port_t port = MACH_PORT_NULL;
    CHECK(mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &port) == KERN_SUCCESS);
    CHECK(mach_port_insert_right(mach_task_self(), port, port, MACH_MSG_TYPE_MAKE_SEND) == KERN_SUCCESS);
    dispatch_queue_t queue = dispatch_queue_create("kqdefer.cancel", NULL);
    dispatch_semaphore_t ready = dispatch_semaphore_create(0), cancelled = dispatch_semaphore_create(0);
    dispatch_source_t source = dispatch_source_create(DISPATCH_SOURCE_TYPE_MACH_RECV, port, 0, queue);
    CHECK(source != NULL);
    __block int received = 0;
    dispatch_source_set_registration_handler(source, ^{ dispatch_semaphore_signal(ready); });
    dispatch_source_set_event_handler(source, ^{
        union { mach_msg_header_t header; unsigned char bytes[256]; } message = {0};
        CHECK(mach_msg(&message.header, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof message, port, 0, 0) == KERN_SUCCESS);
        received = message.header.msgh_id;
        // Cancellation while the dispatch2 receive event is disabled waits for its owner to acknowledge it.
        dispatch_source_cancel(source);
    });
    dispatch_source_set_cancel_handler(source, ^{
        CHECK(mach_port_mod_refs(mach_task_self(), port, MACH_PORT_RIGHT_RECEIVE, -1) == KERN_SUCCESS);
        CHECK(mach_port_deallocate(mach_task_self(), port) == KERN_SUCCESS);
        dispatch_semaphore_signal(cancelled);
    });
    dispatch_resume(source);
    CHECK(dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC)) == 0);
    if (deliver) {
        mach_msg_header_t message = {
            .msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0), .msgh_size = sizeof message,
            .msgh_remote_port = port, .msgh_id = 42,
        };
        CHECK(mach_msg(&message, MACH_SEND_MSG | MACH_SEND_TIMEOUT, sizeof message, 0, 0, 1000, 0) == KERN_SUCCESS);
    } else {
        dispatch_source_cancel(source);
    }
    CHECK(dispatch_semaphore_wait(cancelled, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC)) == 0);
    printf("dispatch mach-recv %s cancel: received=%d cancelled=1\n", deliver ? "handler" : "idle", received);
    dispatch_release(source);
    dispatch_release(ready);
    dispatch_release(cancelled);
    dispatch_release(queue);
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    qos_sequences();
    id_sequences();
    mach_recv_cancel(0);
    mach_recv_cancel(1);
    return 0;
}
