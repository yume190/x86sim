// Mach IPC inside one task (a64sim mach.rs): messages with inline data, reply ports, trailers, timeouts, too-large
// receives, port / OOL / OOL-ports descriptors, no-senders and dead-name notifications, port sets, a receive that
// blocks a thread, a MACH_RECV dispatch source, and a send+receive RPC. Prints only what is the same on every run.
#include <dispatch/dispatch.h>
#include <mach/mach.h>
#include <pthread.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define TASK mach_task_self()
#define CHECK(e) do { if (!(e)) { fprintf(stderr, "line %d: %s\n", __LINE__, #e); exit(1); } } while (0)

typedef struct {
    mach_msg_header_t h;
    char data[64];
} simple_t;
typedef struct {
    mach_msg_header_t h;
    char data[64];
    mach_msg_audit_trailer_t t;
} simple_rcv_t;
typedef struct {
    mach_msg_header_t h;
    mach_msg_body_t body;
    mach_msg_port_descriptor_t port;
    mach_msg_ool_descriptor_t ool;
    mach_msg_ool_ports_descriptor_t ports;
} complex_t;
typedef struct {
    complex_t m;
    mach_msg_trailer_t t;
} complex_rcv_t;
typedef struct {
    mach_msg_header_t h;
    NDR_record_t ndr;
    uint32_t value;
    mach_msg_trailer_t t;
} notify_rcv_t;

static mach_port_t receive_right(void) {
    mach_port_t p = MACH_PORT_NULL;
    mach_port_allocate(TASK, MACH_PORT_RIGHT_RECEIVE, &p);
    return p;
}
static mach_port_t port_with_send(void) {
    mach_port_t p = receive_right();
    mach_port_insert_right(TASK, p, p, MACH_MSG_TYPE_MAKE_SEND);
    return p;
}
static kern_return_t send_simple(mach_port_t to, mach_msg_type_name_t disp, mach_port_t reply, mach_msg_type_name_t rdisp,
                                 int id, const char *text) {
    simple_t m;
    memset(&m, 0, sizeof m);
    m.h.msgh_bits = MACH_MSGH_BITS(disp, rdisp);
    m.h.msgh_size = sizeof m;
    m.h.msgh_remote_port = to;
    m.h.msgh_local_port = reply;
    m.h.msgh_id = id;
    strcpy(m.data, text);
    return mach_msg(&m.h, MACH_SEND_MSG, sizeof m, 0, MACH_PORT_NULL, 0, MACH_PORT_NULL);
}
static kern_return_t receive(mach_port_t on, void *buf, mach_msg_size_t size, mach_msg_option_t extra, mach_msg_timeout_t ms) {
    return mach_msg((mach_msg_header_t *)buf, MACH_RCV_MSG | extra, 0, size, on, ms, MACH_PORT_NULL);
}

static void *blocked_receiver(void *arg) {
    simple_rcv_t r;
    kern_return_t kr = receive((mach_port_t)(uintptr_t)arg, &r, sizeof r, 0, 0);
    return (void *)(intptr_t)(kr == KERN_SUCCESS ? r.h.msgh_id : -1);
}

// an RPC server: one request, answered on its send-once reply right
static void *rpc_server(void *arg) {
    simple_rcv_t r;
    if (receive((mach_port_t)(uintptr_t)arg, &r, sizeof r, 0, 0) != KERN_SUCCESS)
        return NULL;
    send_simple(r.h.msgh_remote_port, MACH_MSG_TYPE_MOVE_SEND_ONCE, MACH_PORT_NULL, 0, r.h.msgh_id + 100, "pong");
    return NULL;
}

// CFRunLoop shares a wake-up port between mode portsets: insert must not behave like move.
static void shared_port_sets(void) {
    mach_port_t p = port_with_send(), a, b, c;
    CHECK(mach_port_allocate(TASK, MACH_PORT_RIGHT_PORT_SET, &a) == KERN_SUCCESS);
    CHECK(mach_port_allocate(TASK, MACH_PORT_RIGHT_PORT_SET, &b) == KERN_SUCCESS);
    CHECK(mach_port_allocate(TASK, MACH_PORT_RIGHT_PORT_SET, &c) == KERN_SUCCESS);
    CHECK(mach_port_insert_member(TASK, p, a) == KERN_SUCCESS);
    CHECK(mach_port_insert_member(TASK, p, b) == KERN_SUCCESS);
    kern_return_t duplicate = mach_port_insert_member(TASK, p, a);
    CHECK(duplicate == KERN_ALREADY_IN_SET);
    simple_rcv_t r;
    CHECK(send_simple(p, MACH_MSG_TYPE_COPY_SEND, MACH_PORT_NULL, 0, 901, "a") == KERN_SUCCESS);
    CHECK(receive(a, &r, sizeof r, MACH_RCV_TIMEOUT, 0) == KERN_SUCCESS);
    int first = r.h.msgh_id;
    CHECK(first == 901 && r.h.msgh_local_port == p);
    CHECK(send_simple(p, MACH_MSG_TYPE_COPY_SEND, MACH_PORT_NULL, 0, 902, "b") == KERN_SUCCESS);
    CHECK(receive(b, &r, sizeof r, MACH_RCV_TIMEOUT, 0) == KERN_SUCCESS);
    int second = r.h.msgh_id;
    CHECK(second == 902 && r.h.msgh_local_port == p);
    CHECK(mach_port_extract_member(TASK, p, a) == KERN_SUCCESS);
    kern_return_t missing = mach_port_extract_member(TASK, p, a);
    CHECK(missing == KERN_NOT_IN_SET);
    CHECK(send_simple(p, MACH_MSG_TYPE_COPY_SEND, MACH_PORT_NULL, 0, 903, "remaining") == KERN_SUCCESS);
    CHECK(receive(a, &r, sizeof r, MACH_RCV_TIMEOUT, 0) == MACH_RCV_TIMED_OUT);
    CHECK(receive(b, &r, sizeof r, MACH_RCV_TIMEOUT, 0) == KERN_SUCCESS);
    int remaining = r.h.msgh_id;
    CHECK(remaining == 903);
    CHECK(mach_port_insert_member(TASK, p, a) == KERN_SUCCESS);
    CHECK(mach_port_mod_refs(TASK, a, MACH_PORT_RIGHT_PORT_SET, -1) == KERN_SUCCESS);
    CHECK(send_simple(p, MACH_MSG_TYPE_COPY_SEND, MACH_PORT_NULL, 0, 904, "survives") == KERN_SUCCESS);
    CHECK(receive(b, &r, sizeof r, MACH_RCV_TIMEOUT, 0) == KERN_SUCCESS);
    int survives = r.h.msgh_id;
    CHECK(survives == 904);
    CHECK(mach_port_allocate(TASK, MACH_PORT_RIGHT_PORT_SET, &a) == KERN_SUCCESS);
    CHECK(mach_port_insert_member(TASK, p, a) == KERN_SUCCESS);
    CHECK(mach_port_move_member(TASK, p, c) == KERN_SUCCESS);
    CHECK(send_simple(p, MACH_MSG_TYPE_COPY_SEND, MACH_PORT_NULL, 0, 905, "moved") == KERN_SUCCESS);
    CHECK(receive(a, &r, sizeof r, MACH_RCV_TIMEOUT, 0) == MACH_RCV_TIMED_OUT);
    CHECK(receive(b, &r, sizeof r, MACH_RCV_TIMEOUT, 0) == MACH_RCV_TIMED_OUT);
    CHECK(receive(c, &r, sizeof r, MACH_RCV_TIMEOUT, 0) == KERN_SUCCESS);
    int moved = r.h.msgh_id;
    CHECK(moved == 905);
    CHECK(mach_port_move_member(TASK, p, MACH_PORT_NULL) == KERN_SUCCESS);
    CHECK(send_simple(p, MACH_MSG_TYPE_COPY_SEND, MACH_PORT_NULL, 0, 906, "detached") == KERN_SUCCESS);
    CHECK(receive(c, &r, sizeof r, MACH_RCV_TIMEOUT, 0) == MACH_RCV_TIMED_OUT);
    CHECK(receive(p, &r, sizeof r, MACH_RCV_TIMEOUT, 0) == KERN_SUCCESS);
    CHECK(r.h.msgh_id == 906);
    printf("port sets shared: duplicate=%d first=%d second=%d missing=%d remaining=%d\n", duplicate, first, second, missing, remaining);
    printf("port sets lifetime: survives=%d moved=%d detached=%d\n", survives, moved, r.h.msgh_id);
    CHECK(mach_port_mod_refs(TASK, a, MACH_PORT_RIGHT_PORT_SET, -1) == KERN_SUCCESS);
    CHECK(mach_port_mod_refs(TASK, b, MACH_PORT_RIGHT_PORT_SET, -1) == KERN_SUCCESS);
    CHECK(mach_port_mod_refs(TASK, c, MACH_PORT_RIGHT_PORT_SET, -1) == KERN_SUCCESS);
    CHECK(mach_port_destruct(TASK, p, -1, 0) == KERN_SUCCESS);
}

int main(void) {
    kern_return_t kr;

    // 1. a simple message with a send-once reply right, and the reply
    mach_port_t p = port_with_send(), reply = receive_right();
    kr = send_simple(p, MACH_MSG_TYPE_COPY_SEND, reply, MACH_MSG_TYPE_MAKE_SEND_ONCE, 1234, "hello mach");
    simple_rcv_t r;
    memset(&r, 0, sizeof r);
    kr |= receive(p, &r, sizeof r, MACH_RCV_TRAILER_TYPE(MACH_MSG_TRAILER_FORMAT_0) | MACH_RCV_TRAILER_ELEMENTS(MACH_RCV_TRAILER_AUDIT), 0);
    printf("simple: kr=%d id=%d size=%u data=%s local_is_port=%d bits=%#x trailer=%u pid_ok=%d\n", kr, r.h.msgh_id,
           r.h.msgh_size, r.data, r.h.msgh_local_port == p, r.h.msgh_bits, r.t.msgh_trailer_size,
           (int)r.t.msgh_audit.val[5] == getpid());
    kr = send_simple(r.h.msgh_remote_port, MACH_MSG_TYPE_MOVE_SEND_ONCE, MACH_PORT_NULL, 0, 1235, "reply");
    simple_rcv_t rr;
    kr |= receive(reply, &rr, sizeof rr, 0, 0);
    printf("reply: kr=%d id=%d data=%s local_is_reply=%d bits=%#x\n", kr, rr.h.msgh_id, rr.data, rr.h.msgh_local_port == reply,
           rr.h.msgh_bits);

    // 2. a receive that times out
    kr = receive(p, &r, sizeof r, MACH_RCV_TIMEOUT, 50);
    printf("timeout: %#x\n", kr);

    // 3. too large: destroyed without MACH_RCV_LARGE, kept with it
    send_simple(p, MACH_MSG_TYPE_COPY_SEND, MACH_PORT_NULL, 0, 7, "big");
    kr = receive(p, &r, 32, 0, 0);
    kern_return_t kr2 = receive(p, &r, sizeof r, MACH_RCV_TIMEOUT, 0);
    send_simple(p, MACH_MSG_TYPE_COPY_SEND, MACH_PORT_NULL, 0, 8, "big");
    simple_rcv_t big;
    kern_return_t kr3 = receive(p, &big, 32, MACH_RCV_LARGE, 0);
    mach_msg_size_t need = big.h.msgh_size;
    kern_return_t kr4 = receive(p, &r, sizeof r, 0, 0);
    printf("too large: %#x then %#x; large: %#x need=%u then %#x id=%d\n", kr, kr2, kr3, need, kr4, r.h.msgh_id);

    // 4. descriptors: a send right, 100000 bytes out of line, three send rights out of line
    mach_port_t q = port_with_send();
    enum { OOL = 100000 };
    unsigned char *ool = malloc(OOL);
    for (int i = 0; i < OOL; i++)
        ool[i] = (unsigned char)(i * 7);
    mach_port_t qs[3] = {q, q, q};
    complex_t c;
    memset(&c, 0, sizeof c);
    c.h.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0) | MACH_MSGH_BITS_COMPLEX;
    c.h.msgh_size = sizeof c;
    c.h.msgh_remote_port = p;
    c.h.msgh_id = 42;
    c.body.msgh_descriptor_count = 3;
    c.port = (mach_msg_port_descriptor_t){.name = q, .disposition = MACH_MSG_TYPE_COPY_SEND, .type = MACH_MSG_PORT_DESCRIPTOR};
    c.ool = (mach_msg_ool_descriptor_t){.address = ool, .size = OOL, .deallocate = 0, .copy = MACH_MSG_VIRTUAL_COPY,
                                        .type = MACH_MSG_OOL_DESCRIPTOR};
    c.ports = (mach_msg_ool_ports_descriptor_t){.address = qs, .count = 3, .deallocate = 0, .copy = MACH_MSG_PHYSICAL_COPY,
                                                .disposition = MACH_MSG_TYPE_COPY_SEND, .type = MACH_MSG_OOL_PORTS_DESCRIPTOR};
    kr = mach_msg(&c.h, MACH_SEND_MSG, sizeof c, 0, MACH_PORT_NULL, 0, MACH_PORT_NULL);
    complex_rcv_t cr;
    memset(&cr, 0, sizeof cr);
    kr |= receive(p, &cr, sizeof cr, 0, 0);
    unsigned long sum = 0, want = 0;
    unsigned char *got = cr.m.ool.address;
    for (int i = 0; i < OOL; i++) {
        sum += got[i] * (unsigned long)(i + 1);
        want += ool[i] * (unsigned long)(i + 1);
    }
    mach_port_t *names = cr.m.ports.address;
    mach_port_urefs_t refs = 0;
    mach_port_get_refs(TASK, q, MACH_PORT_RIGHT_SEND, &refs);
    printf("complex: kr=%d id=%d complex=%d count=%u port_same=%d disp=%u ool_size=%u ool_ok=%d ool_moved=%d ports=%u same=%d,%d,%d refs=%u\n",
           kr, cr.m.h.msgh_id, (cr.m.h.msgh_bits & MACH_MSGH_BITS_COMPLEX) != 0, cr.m.body.msgh_descriptor_count,
           cr.m.port.name == q, cr.m.port.disposition, cr.m.ool.size, sum == want, cr.m.ool.address != ool, cr.m.ports.count,
           names[0] == q, names[1] == q, names[2] == q, refs);

    // 5. no-senders: the last send right of r goes away
    mach_port_t ns = port_with_send(), notify = receive_right(), prev = MACH_PORT_NULL;
    kr = mach_port_request_notification(TASK, ns, MACH_NOTIFY_NO_SENDERS, 0, notify, MACH_MSG_TYPE_MAKE_SEND_ONCE, &prev);
    kr |= mach_port_deallocate(TASK, ns);
    notify_rcv_t n;
    memset(&n, 0, sizeof n);
    kr |= receive(notify, &n, sizeof n, MACH_RCV_TIMEOUT, 1000);
    printf("no senders: kr=%d id=%d mscount=%u prev_null=%d\n", kr, n.h.msgh_id, n.value, prev == MACH_PORT_NULL);

    // 6. dead name: the receive right of d is destroyed while a send-once right names it
    mach_port_t d = receive_right(), so = MACH_PORT_NULL;
    mach_msg_type_name_t sot = 0;
    kr = mach_port_extract_right(TASK, d, MACH_MSG_TYPE_MAKE_SEND_ONCE, &so, &sot);
    kr |= mach_port_request_notification(TASK, so, MACH_NOTIFY_DEAD_NAME, 0, notify, MACH_MSG_TYPE_MAKE_SEND_ONCE, &prev);
    kr |= mach_port_mod_refs(TASK, d, MACH_PORT_RIGHT_RECEIVE, -1);
    memset(&n, 0, sizeof n);
    kr |= receive(notify, &n, sizeof n, MACH_RCV_TIMEOUT, 1000);
    mach_port_type_t ty = 0;
    mach_port_type(TASK, so, &ty);
    printf("dead name: kr=%d sot=%u id=%d names_so=%d dead=%d\n", kr, sot, n.h.msgh_id, n.value == so,
           ty == MACH_PORT_TYPE_DEAD_NAME);

    // 7. a port set gives its members' messages oldest first
    mach_port_t set = MACH_PORT_NULL, a = port_with_send(), b = port_with_send();
    kr = mach_port_allocate(TASK, MACH_PORT_RIGHT_PORT_SET, &set);
    kr |= mach_port_move_member(TASK, a, set);
    kr |= mach_port_move_member(TASK, b, set);
    send_simple(b, MACH_MSG_TYPE_COPY_SEND, MACH_PORT_NULL, 0, 71, "b");
    send_simple(a, MACH_MSG_TYPE_COPY_SEND, MACH_PORT_NULL, 0, 72, "a");
    simple_rcv_t s1, s2;
    kr |= receive(set, &s1, sizeof s1, 0, 0);
    kr |= receive(set, &s2, sizeof s2, 0, 0);
    printf("port set: kr=%d first=%d from_b=%d second=%d from_a=%d\n", kr, s1.h.msgh_id, s1.h.msgh_local_port == b, s2.h.msgh_id,
           s2.h.msgh_local_port == a);
    shared_port_sets();

    // 8. a thread blocked in a receive gets a message sent later
    mach_port_t t = port_with_send();
    pthread_t th;
    pthread_create(&th, NULL, blocked_receiver, (void *)(uintptr_t)t);
    usleep(20000);
    send_simple(t, MACH_MSG_TYPE_COPY_SEND, MACH_PORT_NULL, 0, 88, "wake");
    void *rv = NULL;
    pthread_join(th, &rv);
    printf("blocked receive: %d\n", (int)(intptr_t)rv);

    // 9. a MACH_RECV dispatch source
    mach_port_t ds = port_with_send();
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    __block int got_id = -1;
    dispatch_source_t src = dispatch_source_create(DISPATCH_SOURCE_TYPE_MACH_RECV, ds, 0, dispatch_get_global_queue(0, 0));
    dispatch_source_set_event_handler(src, ^{
        simple_rcv_t m;
        if (receive(ds, &m, sizeof m, MACH_RCV_TIMEOUT, 0) == KERN_SUCCESS) {
            got_id = m.h.msgh_id;
            dispatch_semaphore_signal(sem);
        }
    });
    dispatch_resume(src);
    send_simple(ds, MACH_MSG_TYPE_COPY_SEND, MACH_PORT_NULL, 0, 99, "source");
    long w = dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC));
    printf("dispatch source: wait=%ld id=%d\n", w, got_id);
    dispatch_source_cancel(src);

    // 10. an RPC: send and receive in one mach_msg, the reply on the thread's MIG reply port
    mach_port_t srv = port_with_send();
    pthread_create(&th, NULL, rpc_server, (void *)(uintptr_t)srv);
    mach_port_t rp = mig_get_reply_port();
    union {
        simple_t s;
        simple_rcv_t r;
    } u;
    memset(&u, 0, sizeof u);
    u.s.h.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND_ONCE);
    u.s.h.msgh_size = sizeof u.s;
    u.s.h.msgh_remote_port = srv;
    u.s.h.msgh_local_port = rp;
    u.s.h.msgh_id = 500;
    strcpy(u.s.data, "ping");
    kr = mach_msg(&u.s.h, MACH_SEND_MSG | MACH_RCV_MSG, sizeof u.s, sizeof u.r, rp, 0, MACH_PORT_NULL);
    pthread_join(th, NULL);
    printf("rpc: kr=%d id=%d data=%s\n", kr, u.r.h.msgh_id, u.r.data);
    return 0;
}
