// Named memory entries: data-address preservation, cache attributes and tiny shared mappings.
#include <mach/mach.h>
#include <mach/memory_object_types.h>
#include <mach/vm_statistics.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <spawn.h>
#include <sys/wait.h>
#include <unistd.h>
// iPhoneSimulator exports these entry points but deliberately omits their header.
extern kern_return_t mach_vm_allocate(vm_map_t, mach_vm_address_t *, mach_vm_size_t, int);
extern kern_return_t mach_vm_deallocate(vm_map_t, mach_vm_address_t, mach_vm_size_t);
extern kern_return_t mach_vm_map(vm_map_t, mach_vm_address_t *, mach_vm_size_t, mach_vm_offset_t,
    int, mem_entry_name_port_t, memory_object_offset_t, boolean_t, vm_prot_t, vm_prot_t, vm_inherit_t);
extern char **environ;
extern int posix_spawnattr_setspecialport_np(posix_spawnattr_t *, mach_port_t, int);

#define CHECK(e) do { if (!(e)) { fprintf(stderr, "line %d: %s\n", __LINE__, #e); exit(1); } } while (0)
struct entry_case { const char *name; unsigned offset; unsigned flags; unsigned parent; };
static const struct entry_case cases[] = {
    { "base", 0, 0 },
    { "legacy-unaligned", 17, 0 },
    { "data-aligned", 0, MAP_MEM_USE_DATA_ADDR },
    { "data-unaligned", 17, MAP_MEM_USE_DATA_ADDR },
    { "data-cross-page", 16383, MAP_MEM_USE_DATA_ADDR },
    { "data-share", 17, MAP_MEM_USE_DATA_ADDR | MAP_MEM_VM_SHARE },
    { "data-share-cross-page", 16383, MAP_MEM_USE_DATA_ADDR | MAP_MEM_VM_SHARE },
    { "display-state", 0, MAP_MEM_USE_DATA_ADDR | MAP_MEM_VM_SHARE },
    { "4k-unaligned", 4097, MAP_MEM_4K_DATA_ADDR },
    { "4k-data", 4097, MAP_MEM_4K_DATA_ADDR | MAP_MEM_USE_DATA_ADDR },
    { "parent-data", 5, MAP_MEM_USE_DATA_ADDR, 1 },
    { "parent-base", 5, 0, 1 },
    { "parent-4k", 4097, MAP_MEM_4K_DATA_ADDR, 1 },
    { "only", 17, MAP_MEM_ONLY },
    { "only-copyback", 17, MAP_MEM_ONLY | (MAP_MEM_COPYBACK << 24) },
    { "copyback", 17, MAP_MEM_USE_DATA_ADDR | (MAP_MEM_COPYBACK << 24) },
    { "io", 17, MAP_MEM_USE_DATA_ADDR | (MAP_MEM_IO << 24) },
    { "wthru", 17, MAP_MEM_USE_DATA_ADDR | (MAP_MEM_WTHRU << 24) },
    { "wcomb", 17, MAP_MEM_USE_DATA_ADDR | (MAP_MEM_WCOMB << 24) },
    { "innerwback", 17, MAP_MEM_USE_DATA_ADDR | (MAP_MEM_INNERWBACK << 24) },
    { "posted", 17, MAP_MEM_USE_DATA_ADDR | (MAP_MEM_POSTED << 24) },
    { "realtime", 17, MAP_MEM_USE_DATA_ADDR | (MAP_MEM_RT << 24) },
    { "reordered", 17, MAP_MEM_USE_DATA_ADDR | (MAP_MEM_POSTED_REORDERED << 24) },
    { "combined", 17, MAP_MEM_USE_DATA_ADDR | (MAP_MEM_POSTED_COMBINED_REORDERED << 24) },
};
static const unsigned map_flags[] = { 0, VM_FLAGS_RETURN_DATA_ADDR, VM_FLAGS_RETURN_4K_DATA_ADDR };
static const char *map_names[] = { "base", "data", "4k" };
static unsigned char pattern(size_t i) { return (unsigned char)(i % 191 + 1); }

struct request {
    mach_msg_header_t h;
    mach_msg_body_t body;
    mach_msg_port_descriptor_t entry;
    unsigned mode;
    uint64_t entry_size;
    unsigned range_copy;
};
struct response {
    mach_msg_header_t h;
    int kr;
    unsigned first, last;
    uint64_t offset;
    unsigned mutual;
};
struct inbox {
    union { mach_msg_header_t h; struct request request; struct response response; } message;
    char trailer[128];
};

static void send_message(mach_msg_header_t *h) {
    CHECK(mach_msg(h, MACH_SEND_MSG, h->msgh_size, 0, MACH_PORT_NULL, 0, MACH_PORT_NULL) == MACH_MSG_SUCCESS);
}

static void receive_message(mach_port_t port, struct inbox *inbox) {
    CHECK(mach_msg(&inbox->message.h, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0,
        sizeof *inbox, port, 30000, MACH_PORT_NULL) == MACH_MSG_SUCCESS);
}

static int child(void) {
    mach_port_t server = MACH_PORT_NULL, receive = MACH_PORT_NULL;
    CHECK(task_get_special_port(mach_task_self(), TASK_BOOTSTRAP_PORT, &server) == KERN_SUCCESS);
    CHECK(mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &receive) == KERN_SUCCESS);
    mach_msg_header_t ready = {0};
    ready.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND);
    ready.msgh_size = sizeof ready;
    ready.msgh_remote_port = server;
    ready.msgh_local_port = receive;
    ready.msgh_id = 600;
    send_message(&ready);
    for (;;) {
        struct inbox inbox;
        receive_message(receive, &inbox);
        if (inbox.message.h.msgh_id == 699) break;
        CHECK(inbox.message.h.msgh_id == 601 && inbox.message.h.msgh_size == sizeof(struct request));
        struct request *q = &inbox.message.request;
        mach_port_t entry = q->entry.name;
        unsigned range_copy = q->range_copy;
        uint64_t entry_size = q->entry_size;
        mach_vm_address_t mapped = 0;
        struct response r = {0};
        r.h.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0);
        r.h.msgh_size = sizeof r;
        r.h.msgh_remote_port = server;
        r.h.msgh_id = 603;
        r.kr = mach_vm_map(mach_task_self(), &mapped, 7, 0, VM_FLAGS_ANYWHERE | map_flags[q->mode],
            entry, 0, FALSE, VM_PROT_READ | VM_PROT_WRITE, VM_PROT_READ | VM_PROT_WRITE, VM_INHERIT_NONE);
        if (!r.kr) {
            unsigned char *alias = (void *)mapped;
            r.first = alias[0];
            r.last = alias[6];
            r.offset = mapped & 16383;
            alias[6] = 0xe7;
            send_message(&r.h);
            receive_message(receive, &inbox);
            CHECK(inbox.message.h.msgh_id == 602);
            r.mutual = alias[6] == 0xa3;
            if (range_copy) {
                // XNU maps a VM_SHARE entry's entire range even when the requested size is seven bytes.
                CHECK(mach_vm_deallocate(mach_task_self(), mapped & ~(mach_vm_address_t)16383, entry_size) == KERN_SUCCESS);
            } else {
                CHECK(mach_vm_deallocate(mach_task_self(), mapped, 7) == KERN_SUCCESS);
            }
        }
        CHECK(mach_port_deallocate(mach_task_self(), entry) == KERN_SUCCESS);
        send_message(&r.h);
    }
    CHECK(mach_port_mod_refs(mach_task_self(), receive, MACH_PORT_RIGHT_RECEIVE, -1) == KERN_SUCCESS);
    return 0;
}

static void cache_only(mach_vm_address_t source) {
    const struct { const char *name; unsigned protection, parent_flags, flags; } operations[] = {
        { "only-parent", 3, 0, 0 },
        { "only-parent-data", 3, MAP_MEM_USE_DATA_ADDR, 0 },
        { "only-with-data", 3, 0, MAP_MEM_USE_DATA_ADDR },
        { "only-with-4k", 3, 0, MAP_MEM_4K_DATA_ADDR },
        { "only-parent-share", 3, MAP_MEM_VM_SHARE, 0 },
        { "only-parent-copyback", 3, 0, MAP_MEM_COPYBACK << 24 },
        { "only-readonly-noop", 1, 0, 0 },
        { "only-readonly-copyback", 1, 0, MAP_MEM_COPYBACK << 24 },
        { "only-readonly-cache-noop", 1, MAP_MEM_COPYBACK << 24, 0 },
        { "only-readonly-cache-same", 1, MAP_MEM_COPYBACK << 24, MAP_MEM_COPYBACK << 24 },
    };
    for (unsigned i = 0; i < sizeof operations / sizeof operations[0]; ++i) {
        memory_object_size_t size = 7;
        mach_port_t parent = MACH_PORT_NULL, port = MACH_PORT_NULL;
        CHECK(mach_make_memory_entry_64(mach_task_self(), &size, source + 17,
            operations[i].protection | operations[i].parent_flags, &parent, MACH_PORT_NULL) == KERN_SUCCESS);
        size = 7;
        kern_return_t kr = mach_make_memory_entry_64(mach_task_self(), &size, 17,
            VM_PROT_READ | VM_PROT_WRITE | MAP_MEM_ONLY | operations[i].flags, &port, parent);
        printf("%s: kr=%d size=%llu port=%d\n", operations[i].name, kr, (unsigned long long)size, port != MACH_PORT_NULL);
        if (port) CHECK(mach_port_deallocate(mach_task_self(), port) == KERN_SUCCESS);
        CHECK(mach_port_deallocate(mach_task_self(), parent) == KERN_SUCCESS);
    }
}

int main(int argc, char **argv) {
    if (argc > 1) return child();
    setvbuf(stdout, NULL, _IONBF, 0);
    mach_port_t server = MACH_PORT_NULL;
    CHECK(mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &server) == KERN_SUCCESS);
    CHECK(mach_port_insert_right(mach_task_self(), server, server, MACH_MSG_TYPE_MAKE_SEND) == KERN_SUCCESS);
    posix_spawnattr_t attr;
    CHECK(posix_spawnattr_init(&attr) == 0);
    CHECK(posix_spawnattr_setspecialport_np(&attr, server, TASK_BOOTSTRAP_PORT) == 0);
    char *child_argv[] = { argv[0], "child", NULL };
    pid_t pid;
    CHECK(posix_spawn(&pid, argv[0], NULL, &attr, child_argv, environ) == 0);
    CHECK(posix_spawnattr_destroy(&attr) == 0);
    struct inbox inbox;
    receive_message(server, &inbox);
    CHECK(inbox.message.h.msgh_id == 600);
    mach_port_t peer = inbox.message.h.msgh_remote_port;
    const size_t length = 4 * 16384;
    mach_vm_address_t source = 0;
    CHECK(mach_vm_allocate(mach_task_self(), &source, length, VM_FLAGS_ANYWHERE) == KERN_SUCCESS);
    unsigned char *bytes = (void *)source;
    for (unsigned c = 0; c < sizeof cases / sizeof cases[0]; ++c) {
        for (size_t i = 0; i < length; ++i) bytes[i] = pattern(i);
        memory_object_size_t size = 7;
        mach_port_t port = MACH_PORT_NULL;
        mach_port_t parent = MACH_PORT_NULL;
        if (cases[c].parent) {
            memory_object_size_t parent_size = 7;
            CHECK(mach_make_memory_entry_64(mach_task_self(), &parent_size, source + 17,
                VM_PROT_READ | VM_PROT_WRITE | MAP_MEM_USE_DATA_ADDR, &parent, MACH_PORT_NULL) == KERN_SUCCESS);
        }
        kern_return_t kr = mach_make_memory_entry_64(mach_task_self(), &size,
            (cases[c].parent ? 0 : source) + cases[c].offset,
            VM_PROT_READ | VM_PROT_WRITE | cases[c].flags, &port, parent);
        if (parent) CHECK(mach_port_deallocate(mach_task_self(), parent) == KERN_SUCCESS);
        printf("%s entry: kr=%d size=%llu port=%d\n", cases[c].name, kr, (unsigned long long)size, port != MACH_PORT_NULL);
        if (kr || port == MACH_PORT_NULL) continue;
        for (unsigned mode = 0; mode < 3; ++mode) {
            struct request q = {0};
            q.h.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0) | MACH_MSGH_BITS_COMPLEX;
            q.h.msgh_size = sizeof q;
            q.h.msgh_remote_port = peer;
            q.h.msgh_id = 601;
            q.body.msgh_descriptor_count = 1;
            q.entry.name = port;
            q.entry.disposition = MACH_MSG_TYPE_COPY_SEND;
            q.entry.type = MACH_MSG_PORT_DESCRIPTOR;
            q.mode = mode;
            q.entry_size = (size + 16383) & ~(uint64_t)16383;
            q.range_copy = (cases[c].flags & (MAP_MEM_VM_COPY | MAP_MEM_VM_SHARE)) != 0;
            send_message(&q.h);
            receive_message(server, &inbox);
            CHECK(inbox.message.h.msgh_id == 603);
            struct response *r = &inbox.message.response;
            kr = r->kr;
            printf("  map %s: kr=%d", map_names[mode], kr);
            if (!kr) {
                unsigned first = r->first, last = r->last;
                uint64_t offset = r->offset;
                size_t changed = 0;
                while (changed < length && bytes[changed] != 0xe7) ++changed;
                CHECK(changed < length);
                bytes[changed] = 0xa3;
                mach_msg_header_t next = {0};
                next.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0);
                next.msgh_size = sizeof next;
                next.msgh_remote_port = peer;
                next.msgh_id = 602;
                send_message(&next);
                receive_message(server, &inbox);
                CHECK(inbox.message.h.msgh_id == 603);
                printf(" offset=%llu bytes=%u/%u shared_at=%zu mutual=%d", (unsigned long long)offset, first, last, changed, inbox.message.response.mutual);
                bytes[changed] = pattern(changed);
            }
            putchar('\n');
        }
        CHECK(mach_port_deallocate(mach_task_self(), port) == KERN_SUCCESS);
    }
    cache_only(source);
    mach_msg_header_t stop = {0};
    stop.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0);
    stop.msgh_size = sizeof stop;
    stop.msgh_remote_port = peer;
    stop.msgh_id = 699;
    send_message(&stop);
    int status = 0;
    CHECK(waitpid(pid, &status, 0) == pid);
    printf("child: exited=%d code=%d\n", WIFEXITED(status), WEXITSTATUS(status));
    CHECK(mach_port_deallocate(mach_task_self(), peer) == KERN_SUCCESS);
    CHECK(mach_port_mod_refs(mach_task_self(), server, MACH_PORT_RIGHT_RECEIVE, -1) == KERN_SUCCESS);
    CHECK(mach_port_deallocate(mach_task_self(), server) == KERN_SUCCESS);
    CHECK(mach_vm_deallocate(mach_task_self(), source, length) == KERN_SUCCESS);
    return 0;
}
