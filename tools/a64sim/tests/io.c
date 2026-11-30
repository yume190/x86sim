#include <errno.h>
#include <fcntl.h>
#include <arpa/inet.h>
#include <mach/mach.h>
#include <mach/mach_error.h>
#include <mach/mach_traps.h>
#include <mach/mig.h>
#include <spawn.h>
#include <sys/wait.h>
#include <sys/resource.h>
#include <sys/mman.h>
#include <time.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/attr.h>
#include <sys/select.h>
#include <sys/socket.h>
#include <sys/uio.h>
#include <unistd.h>

#define CHECK(e) do { if (!(e)) { fprintf(stderr, "line %d: %s errno=%d\n", __LINE__, #e, errno); exit(1); } } while (0)
static void handler(int sig) { (void)sig; }
typedef struct { void *head; long generation; } AtomicQueue;
extern void OSAtomicEnqueue(AtomicQueue *, void *, size_t);
extern void *OSAtomicDequeue(AtomicQueue *, size_t);
extern int kpersona_pidinfo(pid_t, void *);
extern int proc_name(int, void *, unsigned int);
extern int proc_get_dirty(pid_t, unsigned int *);
extern int proc_pid_rusage(int, int, rusage_info_t *);
extern char **environ;
// The simulator exports these APIs, but the iOS SDK intentionally omits their declarations.
extern kern_return_t mach_vm_allocate(vm_map_t, mach_vm_address_t *, mach_vm_size_t, int);
extern kern_return_t mach_vm_deallocate(vm_map_t, mach_vm_address_t, mach_vm_size_t);
extern kern_return_t mach_vm_map(vm_map_t, mach_vm_address_t *, mach_vm_size_t, mach_vm_offset_t, int,
    mem_entry_name_port_t, memory_object_offset_t, boolean_t, vm_prot_t, vm_prot_t, vm_inherit_t);
extern kern_return_t mach_vm_read_overwrite(vm_map_t, mach_vm_address_t, mach_vm_size_t, mach_vm_address_t, mach_vm_size_t *);

static void wait_child(pid_t pid) {
    int status;
    CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

typedef struct {
    mach_msg_header_t h;
    mach_msg_body_t body;
    mach_msg_port_descriptor_t port;
    mach_msg_max_trailer_t trailer;
} memory_message;

static void receive_message(memory_message *msg, mach_port_t port) {
    memset(msg, 0, sizeof(*msg));
    CHECK(mach_msg(&msg->h, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof(*msg), port, 10000, MACH_PORT_NULL) == KERN_SUCCESS);
}

static int memory_child(const char *mode, const char *name) {
    if (!strcmp(mode, "shm-child")) {
        int fd = shm_open(name, O_RDWR, 0);
        CHECK(fd >= 0);
        unsigned int *words = mmap(NULL, 16384, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
        CHECK(words != MAP_FAILED && words[0] == 0x12345678);
        words[1] = 0xaabbccdd;
        CHECK(munmap(words, 16384) == 0 && close(fd) == 0);
        return 0;
    }
    mach_port_t bootstrap, inbox;
    CHECK(task_get_special_port(mach_task_self(), TASK_BOOTSTRAP_PORT, &bootstrap) == KERN_SUCCESS);
    CHECK(mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &inbox) == KERN_SUCCESS);
    mach_msg_header_t ready = {.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND),
        .msgh_size = sizeof(ready), .msgh_remote_port = bootstrap, .msgh_local_port = inbox, .msgh_id = 800};
    CHECK(mach_msg(&ready, MACH_SEND_MSG, sizeof(ready), 0, MACH_PORT_NULL, 0, MACH_PORT_NULL) == KERN_SUCCESS);
    memory_message msg;
    receive_message(&msg, inbox);
    CHECK(msg.h.msgh_id == 801 && msg.body.msgh_descriptor_count == 1);
    mach_vm_address_t address = 0;
    CHECK(mach_vm_map(mach_task_self(), &address, 16384, 0, VM_FLAGS_ANYWHERE, msg.port.name, 0, FALSE,
        VM_PROT_READ | VM_PROT_WRITE, VM_PROT_READ | VM_PROT_WRITE, VM_INHERIT_NONE) == KERN_SUCCESS);
    unsigned int *words = (unsigned int *)address;
    CHECK(words[0] == 0x12345678 && words[2] == 0x33445566);
    words[1] = 0x87654321;
    CHECK(mach_port_deallocate(mach_task_self(), msg.port.name) == KERN_SUCCESS);
    CHECK(words[1] == 0x87654321);
    CHECK(mach_vm_deallocate(mach_task_self(), address, 16384) == KERN_SUCCESS);
    ready = (mach_msg_header_t){.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0),
        .msgh_size = sizeof(ready), .msgh_remote_port = bootstrap, .msgh_id = 802};
    CHECK(mach_msg(&ready, MACH_SEND_MSG, sizeof(ready), 0, MACH_PORT_NULL, 0, MACH_PORT_NULL) == KERN_SUCCESS);
    return 0;
}

static void shared_memory(const char *executable) {
    char name[32];
    snprintf(name, sizeof(name), "/a64sim-io-%d", getpid());
    int fd = shm_open(name, O_CREAT | O_EXCL | O_RDWR, 0600);
    CHECK(fd >= 0 && ftruncate(fd, 16384) == 0);
    unsigned int *words = mmap(NULL, 16384, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    CHECK(words != MAP_FAILED && close(fd) == 0);
    words[0] = 0x12345678;
    char *shm_argv[] = {(char *)executable, "shm-child", name, NULL};
    pid_t pid;
    CHECK(posix_spawn(&pid, executable, NULL, NULL, shm_argv, environ) == 0);
    wait_child(pid);
    CHECK(words[1] == 0xaabbccdd);
    CHECK(shm_unlink(name) == 0 && munmap(words, 16384) == 0);
    puts("shm_open two-process shared page round trip");

    mach_vm_address_t source = 0, alias = 0, second_alias = 0, private = 0;
    CHECK(mach_vm_allocate(mach_task_self(), &source, 16384, VM_FLAGS_ANYWHERE) == KERN_SUCCESS);
    words = (unsigned int *)source;
    words[0] = 0x12345678;
    mach_port_t entry, second_entry;
    memory_object_size_t size = 16384;
    CHECK(mach_make_memory_entry_64(mach_task_self(), &size, source, VM_PROT_READ | VM_PROT_WRITE, &entry, MACH_PORT_NULL) == KERN_SUCCESS);
    CHECK(mach_vm_map(mach_task_self(), &alias, 16384, 0, VM_FLAGS_ANYWHERE, entry, 0, FALSE,
        VM_PROT_READ | VM_PROT_WRITE, VM_PROT_READ | VM_PROT_WRITE, VM_INHERIT_NONE) == KERN_SUCCESS);
    ((unsigned int *)alias)[2] = 0x33445566;
    CHECK(words[2] == 0x33445566);
    CHECK(mach_make_memory_entry_64(mach_task_self(), &size, source, VM_PROT_READ | VM_PROT_WRITE, &second_entry, MACH_PORT_NULL) == KERN_SUCCESS);
    CHECK(mach_vm_map(mach_task_self(), &second_alias, 16384, 0, VM_FLAGS_ANYWHERE, second_entry, 0, FALSE,
        VM_PROT_READ | VM_PROT_WRITE, VM_PROT_READ | VM_PROT_WRITE, VM_INHERIT_NONE) == KERN_SUCCESS);
    ((unsigned int *)second_alias)[3] = 0x11223344;
    CHECK(((unsigned int *)alias)[3] == 0x11223344 && words[3] == 0x11223344);
    CHECK(mach_vm_map(mach_task_self(), &private, 16384, 0, VM_FLAGS_ANYWHERE, entry, 0, TRUE,
        VM_PROT_READ | VM_PROT_WRITE, VM_PROT_READ | VM_PROT_WRITE, VM_INHERIT_NONE) == KERN_SUCCESS);
    ((unsigned int *)private)[0] = 0xdeadbeef;
    CHECK(words[0] == 0x12345678);
    CHECK(mach_vm_deallocate(mach_task_self(), private, 16384) == KERN_SUCCESS);

    mach_port_t inbox;
    CHECK(mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &inbox) == KERN_SUCCESS);
    CHECK(mach_port_insert_right(mach_task_self(), inbox, inbox, MACH_MSG_TYPE_MAKE_SEND) == KERN_SUCCESS);
    posix_spawnattr_t attr;
    CHECK(posix_spawnattr_init(&attr) == 0);
    CHECK(posix_spawnattr_setspecialport_np(&attr, inbox, TASK_BOOTSTRAP_PORT) == 0);
    char *mach_argv[] = {(char *)executable, "memory-child", "", NULL};
    CHECK(posix_spawn(&pid, executable, NULL, &attr, mach_argv, environ) == 0);
    CHECK(posix_spawnattr_destroy(&attr) == 0);
    memory_message msg;
    receive_message(&msg, inbox);
    CHECK(msg.h.msgh_id == 800);
    mach_port_t child_inbox = msg.h.msgh_remote_port;
    msg = (memory_message){.h = {.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0) | MACH_MSGH_BITS_COMPLEX,
        .msgh_size = offsetof(memory_message, trailer), .msgh_remote_port = child_inbox, .msgh_id = 801},
        .body = {.msgh_descriptor_count = 1}, .port = {.name = entry, .disposition = MACH_MSG_TYPE_COPY_SEND, .type = MACH_MSG_PORT_DESCRIPTOR}};
    CHECK(mach_msg(&msg.h, MACH_SEND_MSG, msg.h.msgh_size, 0, MACH_PORT_NULL, 0, MACH_PORT_NULL) == KERN_SUCCESS);
    receive_message(&msg, inbox);
    CHECK(msg.h.msgh_id == 802);
    wait_child(pid);
    CHECK(words[1] == 0x87654321 && ((unsigned int *)alias)[1] == 0x87654321);
    CHECK(mach_port_deallocate(mach_task_self(), entry) == KERN_SUCCESS);
    CHECK(mach_port_deallocate(mach_task_self(), second_entry) == KERN_SUCCESS);
    CHECK(words[0] == 0x12345678 && ((unsigned int *)alias)[3] == 0x11223344);
    vm_offset_t snapshot;
    mach_msg_type_number_t count;
    CHECK(vm_read(mach_task_self(), source, 16, &snapshot, &count) == KERN_SUCCESS && count == 16);
    CHECK(!memcmp((void *)snapshot, (void *)source, 16));
    CHECK(vm_deallocate(mach_task_self(), snapshot, count) == KERN_SUCCESS);
    unsigned int copied[4];
    mach_vm_size_t copied_size;
    CHECK(mach_vm_read_overwrite(mach_task_self(), source, sizeof(copied), (mach_vm_address_t)copied, &copied_size) == KERN_SUCCESS);
    CHECK(copied_size == sizeof(copied) && !memcmp(copied, (void *)source, sizeof(copied)));
    CHECK(mach_vm_deallocate(mach_task_self(), source, 16384) == KERN_SUCCESS);
    CHECK(mach_vm_deallocate(mach_task_self(), alias, 16384) == KERN_SUCCESS);
    CHECK(mach_vm_deallocate(mach_task_self(), second_alias, 16384) == KERN_SUCCESS);
    CHECK(mach_port_deallocate(mach_task_self(), child_inbox) == KERN_SUCCESS);
    CHECK(mach_port_destruct(mach_task_self(), inbox, -1, 0) == KERN_SUCCESS);
    mach_port_t named, subentry;
    size = 32768;
    CHECK(mach_make_memory_entry_64(mach_task_self(), &size, 0, MAP_MEM_NAMED_CREATE | VM_PROT_READ | VM_PROT_WRITE,
        &named, MACH_PORT_NULL) == KERN_SUCCESS);
    size = 16384;
    CHECK(mach_make_memory_entry_64(mach_task_self(), &size, 16384, VM_PROT_READ | VM_PROT_WRITE,
        &subentry, named) == KERN_SUCCESS);
    alias = second_alias = 0;
    CHECK(mach_vm_map(mach_task_self(), &alias, 16384, 0, VM_FLAGS_ANYWHERE, named, 16384, FALSE,
        VM_PROT_READ | VM_PROT_WRITE, VM_PROT_READ | VM_PROT_WRITE, VM_INHERIT_NONE) == KERN_SUCCESS);
    CHECK(mach_vm_map(mach_task_self(), &second_alias, 16384, 0, VM_FLAGS_ANYWHERE, subentry, 0, FALSE,
        VM_PROT_READ | VM_PROT_WRITE, VM_PROT_READ | VM_PROT_WRITE, VM_INHERIT_NONE) == KERN_SUCCESS);
    ((unsigned int *)alias)[0] = 0x76543210;
    CHECK(((unsigned int *)second_alias)[0] == 0x76543210);
    CHECK(mach_port_deallocate(mach_task_self(), named) == KERN_SUCCESS);
    CHECK(mach_port_deallocate(mach_task_self(), subentry) == KERN_SUCCESS);
    CHECK(mach_vm_deallocate(mach_task_self(), alias, 16384) == KERN_SUCCESS);
    CHECK(mach_vm_deallocate(mach_task_self(), second_alias, 16384) == KERN_SUCCESS);
    puts("Mach memory entry sent to child; shared aliases, copy, vm_read round trips");
}
static long long now_ns(void) {
    struct timespec t;
    CHECK(clock_gettime(CLOCK_MONOTONIC, &t) == 0);
    return (long long)t.tv_sec * 1000000000 + t.tv_nsec;
}
static void *delayed_write(void *arg) {
    usleep(12000);
    CHECK(write(*(int *)arg, "!", 1) == 1);
    return NULL;
}

int main(int argc, char **argv) {
    if (argc == 3) return memory_child(argv[1], argv[2]);
    int fds[2];
    CHECK(pipe(fds) == 0);
    struct pollfd p = { .fd = fds[0], .events = POLLIN };
    long long started = now_ns();
    CHECK(poll(&p, 1, 4) == 0 && p.revents == 0);
    CHECK(now_ns() - started >= 3000000);
    fd_set readset;
    FD_ZERO(&readset); FD_SET(fds[0], &readset);
    struct timeval tv = {0, 4000};
    started = now_ns();
    CHECK(select(fds[0] + 1, &readset, NULL, NULL, &tv) == 0);
    CHECK(now_ns() - started >= 3000000);
    CHECK(!FD_ISSET(fds[0], &readset));
    struct timespec ts = {0, 4000000};
    FD_SET(fds[0], &readset);
    CHECK(pselect(fds[0] + 1, &readset, NULL, NULL, &ts, NULL) == 0);
    puts("pipe timeouts poll=0 select=0 pselect=0");
    struct pollfd bad[2] = {{.fd = -1, .events = POLLIN}, {.fd = 10000, .events = POLLIN}};
    CHECK(poll(bad, 2, 0) == 1 && bad[0].revents == 0 && bad[1].revents == POLLNVAL);

    struct iovec out[2] = {{"hello", 5}, {" world", 6}};
    CHECK(writev(fds[1], out, 2) == 11);
    CHECK(poll(&p, 1, 10) == 1 && (p.revents & POLLIN));
    FD_ZERO(&readset); FD_SET(fds[0], &readset);
    tv = (struct timeval){0, 0};
    CHECK(select(fds[0] + 1, &readset, NULL, NULL, &tv) == 1 && FD_ISSET(fds[0], &readset));
    char a[6] = {0}, b[7] = {0};
    struct iovec in[2] = {{a, 5}, {b, 6}};
    CHECK(readv(fds[0], in, 2) == 11);
    printf("vectors %s%s\n", a, b);

    pthread_t t;
    CHECK(pthread_create(&t, NULL, delayed_write, &fds[1]) == 0);
    CHECK(poll(&p, 1, 1000) == 1 && (p.revents & POLLIN));
    char ch;
    CHECK(read(fds[0], &ch, 1) == 1 && ch == '!');
    CHECK(pthread_join(t, NULL) == 0);
    CHECK(pthread_create(&t, NULL, delayed_write, &fds[1]) == 0);
    FD_ZERO(&readset); FD_SET(fds[0], &readset);
    tv = (struct timeval){1, 0};
    CHECK(select(fds[0] + 1, &readset, NULL, NULL, &tv) == 1);
    CHECK(read(fds[0], &ch, 1) == 1 && ch == '!');
    CHECK(pthread_join(t, NULL) == 0);
    puts("cooperative poll/select ready");

    // A blocking read must let the other pthread run, without a poll/select in the caller first.
    CHECK(read(fds[0], NULL, 0) == 0);
    CHECK(pthread_create(&t, NULL, delayed_write, &fds[1]) == 0);
    CHECK(read(fds[0], &ch, 1) == 1 && ch == '!');
    CHECK(pthread_join(t, NULL) == 0);
    int readflags = fcntl(fds[0], F_GETFL);
    CHECK(readflags >= 0 && fcntl(fds[0], F_SETFL, readflags | O_NONBLOCK) == 0);
    errno = 0;
    CHECK(read(fds[0], &ch, 1) == -1 && errno == EAGAIN);
    CHECK(fcntl(fds[0], F_SETFL, readflags) == 0);
    int stream[2];
    CHECK(socketpair(AF_UNIX, SOCK_STREAM, 0, stream) == 0);
    CHECK(pthread_create(&t, NULL, delayed_write, &stream[1]) == 0);
    CHECK(read(stream[0], &ch, 1) == 1 && ch == '!');
    CHECK(pthread_join(t, NULL) == 0);
    CHECK(shutdown(stream[1], SHUT_WR) == 0 && read(stream[0], &ch, 1) == 0);
    CHECK(close(stream[0]) == 0 && close(stream[1]) == 0);
    puts("cooperative read pipe/socket; nonblocking, zero-count and EOF");

    int sockets[2];
    CHECK(socketpair(AF_UNIX, SOCK_DGRAM, 0, sockets) == 0);
    char control[CMSG_SPACE(sizeof(int))] = {0};
    struct iovec payload = {"fd", 2};
    struct msghdr msg = {.msg_iov = &payload, .msg_iovlen = 1, .msg_control = control, .msg_controllen = sizeof(control)};
    struct cmsghdr *cm = CMSG_FIRSTHDR(&msg);
    cm->cmsg_level = SOL_SOCKET; cm->cmsg_type = SCM_RIGHTS; cm->cmsg_len = CMSG_LEN(sizeof(int));
    memcpy(CMSG_DATA(cm), &fds[1], sizeof(int));
    CHECK(sendmsg(sockets[0], &msg, 0) == 2);
    int sent;
    memcpy(&sent, CMSG_DATA(cm), sizeof(int));
    CHECK(sent == fds[1]);
    close(fds[1]);
    char data[3] = {0};
    payload = (struct iovec){data, 2};
    memset(control, 0, sizeof(control));
    msg.msg_controllen = sizeof(control);
    CHECK(recvmsg(sockets[1], &msg, 0) == 2);
    cm = CMSG_FIRSTHDR(&msg);
    CHECK(cm && cm->cmsg_level == SOL_SOCKET && cm->cmsg_type == SCM_RIGHTS);
    int received;
    memcpy(&received, CMSG_DATA(cm), sizeof(int));
    CHECK(write(received, "R", 1) == 1);
    CHECK(read(fds[0], &ch, 1) == 1 && ch == 'R');
    printf("SCM_RIGHTS %s pipe=%c\n", data, ch);
    msg.msg_controllen = sizeof(control);
    errno = 0;
    CHECK(recvmsg(sockets[1], &msg, MSG_DONTWAIT) == -1 && errno == EAGAIN);
    close(received); close(sockets[0]); close(sockets[1]); close(fds[0]);

    int server = socket(AF_INET, SOCK_STREAM, 0), client = socket(AF_INET, SOCK_STREAM, 0);
    CHECK(server >= 0 && client >= 0);
    struct sockaddr_in addr = {.sin_len = sizeof(addr), .sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)};
    CHECK(bind(server, (struct sockaddr *)&addr, sizeof(addr)) == 0 && listen(server, 1) == 0);
    socklen_t len = sizeof(addr);
    CHECK(getsockname(server, (struct sockaddr *)&addr, &len) == 0 && addr.sin_port != 0);
    CHECK(connect(client, (struct sockaddr *)&addr, sizeof(addr)) == 0);
    struct sockaddr_in peer;
    len = sizeof(peer);
    int accepted = accept(server, (struct sockaddr *)&peer, &len);
    CHECK(accepted >= 0 && peer.sin_family == AF_INET);
    len = sizeof(peer);
    CHECK(getpeername(client, (struct sockaddr *)&peer, &len) == 0 && peer.sin_port == addr.sin_port);
    CHECK(write(client, "S", 1) == 1 && read(accepted, &ch, 1) == 1 && ch == 'S');
    close(accepted); close(client); close(server);
    puts("accept getsockname/getpeername TCP round trip");

    char path[] = "/tmp/a64sim-io-XXXXXX";
    int file = mkstemp(path);
    CHECK(file >= 0);
    struct attrlist setattrs = {.bitmapcount = ATTR_BIT_MAP_COUNT, .commonattr = ATTR_CMN_ACCESSMASK};
    struct { uint32_t length, mode; } modebuf;
    uint32_t mode = 0604;
    CHECK(setattrlist(path, &setattrs, &mode, sizeof(mode), 0) == 0);
    CHECK(fgetattrlist(file, &setattrs, &modebuf, sizeof(modebuf), 0) == 0 && (modebuf.mode & 0777) == mode);
    mode = 0640;
    CHECK(fsetattrlist(file, &setattrs, &mode, sizeof(mode), 0) == 0);
    CHECK(fgetattrlist(file, &setattrs, &modebuf, sizeof(modebuf), 0) == 0 && (modebuf.mode & 0777) == mode);
    errno = 0;
    CHECK(fsetattrlist(99999, &setattrs, &mode, sizeof(mode), 0) == -1 && errno == EBADF);
    CHECK(unlink(path) == 0);
    CHECK(pwritev(file, out, 2, 3) == 11);
    memset(a, 0, sizeof(a)); memset(b, 0, sizeof(b));
    CHECK(preadv(file, in, 2, 3) == 11);
    CHECK(lseek(file, 0, SEEK_CUR) == 0);
    printf("positioned %s%s offset=0\n", a, b);
    struct attrlist attrs = {.bitmapcount = ATTR_BIT_MAP_COUNT, .commonattr = ATTR_CMN_OBJTYPE | ATTR_CMN_OWNERID};
    unsigned char attrbuf[64];
    CHECK(fgetattrlist(file, &attrs, attrbuf, sizeof(attrbuf), 0) == 0);
    CHECK(ftruncate(file, 16384) == 0);
    char *shared = mmap(NULL, 16384, PROT_READ | PROT_WRITE, MAP_SHARED, file, 0);
    CHECK(shared != MAP_FAILED);
    shared[0] = 'M';
    CHECK(pread(file, &ch, 1, 0) == 1 && ch == 'M');
    char *private = mmap(NULL, 16384, PROT_READ | PROT_WRITE, MAP_PRIVATE, file, 0);
    CHECK(private != MAP_FAILED);
    private[0] = 'P';
    CHECK(pread(file, &ch, 1, 0) == 1 && ch == 'M');
    CHECK(munmap(shared, 16384) == 0 && munmap(private, 16384) == 0);
    puts("mmap shared writes visible; private writes isolated");
    puts("getattrlist common attributes; setattrlist modes 0604/0640");
    close(file);

    struct sigaction action = {.sa_handler = handler, .sa_flags = SA_RESTART}, previous, fetched;
    sigemptyset(&action.sa_mask); sigaddset(&action.sa_mask, SIGUSR2);
    CHECK(sigaction(SIGUSR1, &action, &previous) == 0);
    CHECK(sigaction(SIGUSR1, NULL, &fetched) == 0);
    CHECK(fetched.sa_handler == handler && (fetched.sa_flags & SA_RESTART));
    CHECK(sigismember(&fetched.sa_mask, SIGUSR2) == 1);
    CHECK(sigaction(SIGUSR1, &previous, &fetched) == 0 && fetched.sa_handler == handler);
    sigset_t mask, oldmask, current;
    sigemptyset(&mask); sigaddset(&mask, SIGUSR1);
    CHECK(sigprocmask(SIG_BLOCK, &mask, &oldmask) == 0);
    CHECK(pthread_sigmask(SIG_SETMASK, NULL, &current) == 0 && sigismember(&current, SIGUSR1) == 1);
    CHECK(sigprocmask(SIG_SETMASK, &oldmask, NULL) == 0);
    puts("sigaction handler/mask/flags round trip; sigmask round trip");
    int oldpolicy = getiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS);
    CHECK(oldpolicy >= 0);
    CHECK(setiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS, IOPOL_PASSIVE) == 0);
    CHECK(getiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS) == IOPOL_PASSIVE);
    CHECK(setiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS, oldpolicy) == 0);
    // Native processes may start with a task voucher. An existing voucher disposition always prevents set.
    mach_msg_header_t header = {.msgh_bits = MACH_MSGH_BITS_SET_PORTS(0, 0, MACH_MSG_TYPE_COPY_SEND)};
    CHECK(voucher_mach_msg_set(&header) == 0 && header.msgh_voucher_port == MACH_PORT_NULL);
    header.msgh_bits = 0;
    voucher_mach_msg_state_t state = voucher_mach_msg_adopt(&header);
    CHECK(state == VOUCHER_MACH_MSG_STATE_UNCHANGED);
    voucher_mach_msg_revert(state);
    AtomicQueue queue = {0};
    struct item { int value; void *next; } one = {1, NULL}, two = {2, NULL};
    OSAtomicEnqueue(&queue, &one, __builtin_offsetof(struct item, next));
    OSAtomicEnqueue(&queue, &two, __builtin_offsetof(struct item, next));
    CHECK(OSAtomicDequeue(&queue, __builtin_offsetof(struct item, next)) == &two);
    CHECK(OSAtomicDequeue(&queue, __builtin_offsetof(struct item, next)) == &one);
    CHECK(OSAtomicDequeue(&queue, __builtin_offsetof(struct item, next)) == NULL);
    puts("I/O policy, no-voucher state, OSAtomic queue round trips");
    char copied[8];
    memset(copied, 'X', sizeof(copied));
    CHECK(mig_strncpy_zerofill(copied, "hi", sizeof(copied)) == 3);
    CHECK(!memcmp(copied, "hi\0\0\0\0\0\0", sizeof(copied)));
    CHECK(mig_strncpy_zerofill(copied, "abcdef", 4) == 4 && !strcmp(copied, "abc"));
    CHECK(mig_strncpy_zerofill(copied, NULL, sizeof(copied)) == 0);
    for (size_t j = 0; j < sizeof(copied); ++j) CHECK(copied[j] == 0);
    char process_name[64];
    CHECK(proc_name(getpid(), process_name, sizeof(process_name)) == 2 && !strcmp(process_name, "io"));
    unsigned int dirty = ~0u;
    CHECK(proc_get_dirty(getpid(), &dirty) == 0 && dirty == 0);
    struct { struct rusage_info_v0 info; unsigned char tail[8]; } usage;
    memset(&usage, 0xa5, sizeof(usage));
    CHECK(proc_pid_rusage(getpid(), RUSAGE_INFO_V0, (rusage_info_t *)&usage.info) == 0);
    for (size_t j = 0; j < sizeof(usage.tail); ++j) CHECK(usage.tail[j] == 0xa5);
    unsigned char persona[348] = {2};
    errno = 0;
    CHECK(kpersona_pidinfo(getpid(), persona) == -1 && errno == ESRCH);
    uint64_t activity1, activity2;
    CHECK(mach_generate_activity_id(mach_task_self(), 4, &activity1) == KERN_SUCCESS);
    CHECK(mach_generate_activity_id(mach_task_self(), 1, &activity2) == KERN_SUCCESS);
    CHECK(activity1 != 0 && activity2 >= activity1 + 4);
    CHECK(mach_generate_activity_id(mach_task_self(), 0, &activity2) == KERN_INVALID_ARGUMENT);
    CHECK(!strcmp(mach_error_string(KERN_SUCCESS), "(os/kern) successful"));
    puts("MIG zero-fill, process metadata, persona absence, activity IDs");
    shared_memory(argv[0]);
    return 0;
}
