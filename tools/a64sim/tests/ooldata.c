// Multi-megabyte OOL/XPC data must survive IPC and tagged VM allocation/copy without changing bytes.
#include <mach/mach.h>
#include <mach/vm_statistics.h>
#include <spawn.h>
#include <stdio.h>
#include <stdint.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>
#include <xpc/xpc.h>

extern char **environ;
extern int posix_spawnattr_setspecialport_np(posix_spawnattr_t *, mach_port_t, int);
extern void *xpc_pipe_create_from_port(mach_port_t, uint64_t);
extern int xpc_pipe_routine(void *, xpc_object_t, xpc_object_t *);
extern int xpc_pipe_receive(mach_port_t, xpc_object_t *, uint64_t);
extern int xpc_pipe_routine_reply(xpc_object_t);

static const size_t sizes[] = {1024, 65536, 8601600};
struct packet {
    mach_msg_header_t h;
    mach_msg_body_t body;
    mach_msg_ool_descriptor_t data;
    uint32_t index;
    uint64_t checksum;
};
struct receive_buffer { struct packet packet; char trailer[128]; };

static uint64_t checksum(const void *p, size_t n) {
    const unsigned char *bytes = p;
    uint64_t hash = UINT64_C(14695981039346656037);
    for (size_t i = 0; i < n; ++i) hash = (hash ^ bytes[i]) * UINT64_C(1099511628211);
    return hash;
}

static void fill(unsigned char *p, size_t n) {
    for (size_t i = 0; i < n; ++i) p[i] = (unsigned char)(i * 29 + (i >> 9) + 17);
}

static int copied(const void *bytes, size_t n) {
    vm_address_t target = 0;
    kern_return_t kr = vm_allocate(mach_task_self(), &target, n + 64, VM_FLAGS_ANYWHERE | VM_MAKE_TAG(43));
    if (kr) return 0;
    memset((void *)target, 0xa5, n + 64);
    kr = vm_copy(mach_task_self(), (vm_address_t)bytes + 17, n - 34, target + 17);
    int ok = kr == KERN_SUCCESS && !memcmp((void *)(target + 17), (const char *)bytes + 17, n - 34)
        && *(unsigned char *)(target + 16) == 0xa5 && *(unsigned char *)(target + n - 17) == 0xa5;
    vm_deallocate(mach_task_self(), target, n + 64);
    return ok;
}

static int child(void) {
    mach_port_t server = MACH_PORT_NULL, reply = MACH_PORT_NULL;
    task_get_special_port(mach_task_self(), TASK_BOOTSTRAP_PORT, &server);
    mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &reply);
    unsigned index = 0;
    for (unsigned s = 0; s < 3; ++s) for (unsigned copy = 0; copy < 2; ++copy) for (unsigned deallocate = 0; deallocate < 2; ++deallocate) {
        size_t n = sizes[s];
        vm_address_t source = 0;
        if (vm_allocate(mach_task_self(), &source, n + 128, VM_FLAGS_ANYWHERE | VM_MAKE_TAG(43))) return 2;
        unsigned char *bytes = (unsigned char *)source + 73;
        fill(bytes, n);
        struct packet p = {0};
        p.h.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND_ONCE) | MACH_MSGH_BITS_COMPLEX;
        p.h.msgh_remote_port = server;
        p.h.msgh_local_port = reply;
        p.h.msgh_size = sizeof(p);
        p.h.msgh_id = 100;
        p.body.msgh_descriptor_count = 1;
        p.data.address = bytes;
        p.data.size = (mach_msg_size_t)n;
        p.data.copy = copy;
        p.data.deallocate = deallocate;
        p.data.type = MACH_MSG_OOL_DESCRIPTOR;
        p.index = index++;
        p.checksum = checksum(bytes, n);
        kern_return_t kr = mach_msg(&p.h, MACH_SEND_MSG | MACH_SEND_TIMEOUT, sizeof(p), 0, 0, 5000, 0);
        if (kr) {
            // XNU's 8 MiB IPC copy map cannot hold the largest physical copy without deallocation.
            p.h.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND_ONCE);
            p.h.msgh_remote_port = server;
            p.h.msgh_local_port = reply;
            p.h.msgh_size = sizeof(p);
            p.body.msgh_descriptor_count = 0;
            p.data.address = NULL;
            p.checksum = kr;
            if (mach_msg(&p.h, MACH_SEND_MSG, sizeof(p), 0, 0, 0, 0)) return 3;
        }
        struct { mach_msg_header_t h; char trailer[128]; } ack = {0};
        do {
            kr = mach_msg(&ack.h, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof(ack), reply, 5000, 0);
            if (kr) return 4;
        } while (ack.h.msgh_id != 101);
        if (!deallocate || p.data.address == NULL) vm_deallocate(mach_task_self(), source, n + 128);
    }
    void *pipe = xpc_pipe_create_from_port(server, 0);
    for (unsigned s = 0; s < 3; ++s) {
        size_t n = sizes[s];
        vm_address_t source = 0;
        if (vm_allocate(mach_task_self(), &source, n, VM_FLAGS_ANYWHERE | VM_MAKE_TAG(43))) return 5;
        fill((unsigned char *)source, n);
        xpc_object_t message = xpc_dictionary_create(NULL, NULL, 0), response = NULL;
        xpc_dictionary_set_data(message, "data", (void *)source, n);
        xpc_dictionary_set_uint64(message, "checksum", checksum((void *)source, n));
        int err = xpc_pipe_routine(pipe, message, &response);
        if (err || !response || !xpc_dictionary_get_bool(response, "ok")) {
            fprintf(stderr, "XPC routine bytes=%zu error=%d response=%d ok=%d\n", n, err, response != NULL,
                response ? xpc_dictionary_get_bool(response, "ok") : 0);
            return 6;
        }
        xpc_release(response);
        xpc_release(message);
        vm_deallocate(mach_task_self(), source, n);
    }
    return 0;
}

int main(int argc, char **argv) {
    setvbuf(stdout, NULL, _IONBF, 0);
    if (argc > 1) return child();
    mach_port_t server = MACH_PORT_NULL;
    mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &server);
    mach_port_insert_right(mach_task_self(), server, server, MACH_MSG_TYPE_MAKE_SEND);
    posix_spawnattr_t attr;
    posix_spawnattr_init(&attr);
    posix_spawnattr_setspecialport_np(&attr, server, TASK_BOOTSTRAP_PORT);
    char *args[] = {argv[0], "child", NULL};
    pid_t pid;
    int err = posix_spawn(&pid, argv[0], NULL, &attr, args, environ);
    posix_spawnattr_destroy(&attr);
    if (err) return 7;
    int errors = 0;
    for (unsigned i = 0; i < 12; ++i) {
        struct receive_buffer buffer = {0};
        kern_return_t kr = mach_msg(&buffer.packet.h, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof(buffer), server, 5000, 0);
        if (kr) { fprintf(stderr, "OOL receive failed: %x\n", kr); return 8; }
        struct packet *p = &buffer.packet;
        if (p->h.msgh_bits & MACH_MSGH_BITS_COMPLEX) {
            int bytes_ok = p->index == i && p->data.size == sizes[i / 4] && checksum(p->data.address, p->data.size) == p->checksum;
            int copy_ok = copied(p->data.address, p->data.size);
            printf("OOL bytes=%u copy=%u deallocate=%u checksum=%d tagged_copy=%d\n", p->data.size, (i / 2) % 2, i % 2, bytes_ok, copy_ok);
            errors += !bytes_ok || !copy_ok;
        } else {
            printf("OOL bytes=%u copy=%u deallocate=%u rejected=%llx\n", p->data.size, (i / 2) % 2, i % 2, (unsigned long long)p->checksum);
            errors += i != 8 || p->checksum != MACH_MSG_VM_KERNEL;
        }
        mach_msg_header_t ack = {0};
        ack.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_MOVE_SEND_ONCE, 0);
        ack.msgh_remote_port = p->h.msgh_remote_port;
        ack.msgh_size = sizeof(ack);
        ack.msgh_id = 101;
        mach_msg(&ack, MACH_SEND_MSG, sizeof(ack), 0, 0, 0, 0);
        if (p->h.msgh_bits & MACH_MSGH_BITS_COMPLEX) vm_deallocate(mach_task_self(), (vm_address_t)p->data.address, p->data.size);
    }
    for (unsigned s = 0; s < 3; ++s) {
        xpc_object_t message = NULL;
        err = xpc_pipe_receive(server, &message, 0);
        if (err || !message) return 9;
        size_t n = 0;
        const void *bytes = xpc_dictionary_get_data(message, "data", &n);
        int bytes_ok = bytes && n == sizes[s] && checksum(bytes, n) == xpc_dictionary_get_uint64(message, "checksum");
        int copy_ok = bytes && copied(bytes, n);
        printf("XPC bytes=%zu checksum=%d tagged_copy=%d\n", n, bytes_ok, copy_ok);
        errors += !bytes_ok || !copy_ok;
        xpc_object_t response = xpc_dictionary_create_reply(message);
        xpc_dictionary_set_bool(response, "ok", bytes_ok && copy_ok);
        err = xpc_pipe_routine_reply(response);
        xpc_release(response);
        xpc_release(message);
        if (err) return 10;
    }
    int status = 0;
    waitpid(pid, &status, 0);
    int ok = WIFEXITED(status) && WEXITSTATUS(status) == 0;
    printf("child exit=%d errors=%d\n", ok, errors);
    return ok && errors == 0 ? 0 : 1;
}
