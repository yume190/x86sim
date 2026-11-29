// Registered task ports survive spawn and SETEXEC; an exit knote reports the same status as waitpid.
#include <mach/mach.h>
#include <signal.h>
#include <spawn.h>
#include <stdio.h>
#include <string.h>
#include <sys/event.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;
typedef struct { mach_msg_header_t h; mach_msg_body_t body; mach_msg_port_descriptor_t null_port; unsigned count, padding, refs; } message_t;

static int sender(void) {
    mach_port_array_t ports = NULL;
    mach_msg_type_number_t count = 0;
    if (mach_ports_lookup(mach_task_self(), &ports, &count) != KERN_SUCCESS || count != 3)
        return 10;
    mach_port_urefs_t before = 0, after = 0;
    mach_port_get_refs(mach_task_self(), ports[0], MACH_PORT_RIGHT_SEND, &before);
    mach_port_array_t again = NULL;
    mach_msg_type_number_t n = 0;
    if (mach_ports_lookup(mach_task_self(), &again, &n) != KERN_SUCCESS)
        return 11;
    mach_port_get_refs(mach_task_self(), ports[0], MACH_PORT_RIGHT_SEND, &after);
    message_t msg = {0};
    msg.h.msgh_bits = MACH_MSGH_BITS_COMPLEX | MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0);
    msg.h.msgh_size = sizeof msg;
    msg.h.msgh_remote_port = ports[0];
    msg.h.msgh_id = 91;
    msg.body.msgh_descriptor_count = 1;
    msg.null_port.disposition = MACH_MSG_TYPE_COPY_SEND;
    msg.null_port.type = MACH_MSG_PORT_DESCRIPTOR;
    msg.count = count;
    msg.padding = ports[1] == MACH_PORT_NULL && ports[2] == MACH_PORT_NULL;
    msg.refs = n == 3 && again[0] == ports[0] && after == before + 1;
    kern_return_t kr = mach_msg(&msg.h, MACH_SEND_MSG, sizeof msg, 0, MACH_PORT_NULL, 0, MACH_PORT_NULL);
    for (unsigned i = 0; i < count; i++) {
        if (MACH_PORT_VALID(ports[i])) mach_port_deallocate(mach_task_self(), ports[i]);
        if (MACH_PORT_VALID(again[i])) mach_port_deallocate(mach_task_self(), again[i]);
    }
    vm_deallocate(mach_task_self(), (vm_address_t)ports, count * sizeof *ports);
    vm_deallocate(mach_task_self(), (vm_address_t)again, n * sizeof *again);
    return kr == KERN_SUCCESS ? 7 : 12;
}

int main(int argc, char **argv) {
    if (argc > 1 && !strcmp(argv[1], "sender")) return sender();
    if (argc > 1 && !strcmp(argv[1], "exec")) {
        posix_spawnattr_t attr;
        posix_spawnattr_init(&attr);
        posix_spawnattr_setflags(&attr, POSIX_SPAWN_SETEXEC);
        char *args[] = {argv[0], "sender", NULL};
        posix_spawn(NULL, argv[0], NULL, &attr, args, environ);
        return 13;
    }
    mach_port_t port = MACH_PORT_NULL;
    mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &port);
    mach_port_insert_right(mach_task_self(), port, port, MACH_MSG_TYPE_MAKE_SEND);
    mach_port_t many[] = {port, MACH_PORT_NULL, MACH_PORT_NULL, MACH_PORT_NULL};
    printf("too many: %d\n", mach_ports_register(mach_task_self(), many, 4));
    printf("register: %d\n", mach_ports_register(mach_task_self(), &port, 1));
    posix_spawnattr_t attr;
    posix_spawnattr_init(&attr);
    posix_spawnattr_setflags(&attr, POSIX_SPAWN_START_SUSPENDED);
    char *args[] = {argv[0], "exec", NULL};
    pid_t pid = 0;
    int r = posix_spawn(&pid, argv[0], NULL, &attr, args, environ);
    posix_spawnattr_destroy(&attr);
    printf("spawn: %d pid_ok=%d\n", r, pid > 0 && pid != getpid());
    if (r) return 1;
    int kq = kqueue();
    struct kevent ch, ev;
    EV_SET(&ch, pid, EVFILT_PROC, EV_ADD | EV_ENABLE, NOTE_EXIT | NOTE_EXITSTATUS, 0, NULL);
    printf("watch: %d\n", kevent(kq, &ch, 1, NULL, 0, NULL));
    int execq = kqueue();
    EV_SET(&ch, pid, EVFILT_PROC, EV_ADD | EV_ONESHOT, NOTE_EXEC, 0, NULL);
    kevent(execq, &ch, 1, NULL, 0, NULL);
    printf("clear parent: %d\n", mach_ports_register(mach_task_self(), NULL, 0));
    mach_port_deallocate(mach_task_self(), port);
    kill(pid, SIGCONT);
    struct timespec exec_timeout = {10, 0};
    int exec_event = kevent(execq, NULL, 0, &ev, 1, &exec_timeout);
    printf("exec event: n=%d pid=%d note=%d\n", exec_event, exec_event == 1 && ev.ident == (uintptr_t)pid, exec_event == 1 && !!(ev.fflags & NOTE_EXEC));
    close(execq);
    struct { message_t msg; mach_msg_max_trailer_t trailer; } received = {0};
    kern_return_t kr = mach_msg(&received.msg.h, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof received, port, 10000, MACH_PORT_NULL);
    printf("message: kr=%d id=%d count=%u padding=%u refs=%u\n", kr, received.msg.h.msgh_id, received.msg.count, received.msg.padding, received.msg.refs);
    printf("null descriptor: name=%u disposition=%u\n", received.msg.null_port.name, received.msg.null_port.disposition);
    struct timespec timeout = {10, 0};
    r = kevent(kq, NULL, 0, &ev, 1, &timeout);
    printf("exit event: n=%d pid=%d filter=%d eof=%d oneshot=%d clear=%d notes=%x status=%ld\n", r, r == 1 && ev.ident == (uintptr_t)pid, r == 1 ? ev.filter : 0, r == 1 && !!(ev.flags & EV_EOF), r == 1 && !!(ev.flags & EV_ONESHOT), r == 1 && !!(ev.flags & EV_CLEAR), r == 1 ? ev.fflags : 0, r == 1 ? (long)ev.data : -1L);
    int status = 0;
    pid_t waited = waitpid(pid, &status, 0);
    printf("wait: same=%d exited=%d status=%d\n", waited == pid, WIFEXITED(status), WEXITSTATUS(status));
    timeout = (struct timespec){0};
    printf("oneshot removed: %d\n", kevent(kq, NULL, 0, &ev, 1, &timeout));
    close(kq);
    mach_port_mod_refs(mach_task_self(), port, MACH_PORT_RIGHT_RECEIVE, -1);
    return 0;
}
