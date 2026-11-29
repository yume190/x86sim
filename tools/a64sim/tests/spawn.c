// Processes (a64sim proc.rs, kernel.rs): posix_spawn of this program as a child whose bootstrap port is a port the
// parent receives on (posix_spawnattr_setspecialport_np, as launchd gives its jobs theirs), a Mach message from the
// child to the parent, the child's exit status (waitpid), and a child ended by kill(SIGTERM).
#include <mach/mach.h>
#include <signal.h>
#include <spawn.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;

typedef struct {
    mach_msg_header_t h;
    char text[32];
} msg_t;
typedef struct {
    msg_t m;
    mach_msg_trailer_t t;
} msg_rcv_t;

static int child(void) {
    mach_port_t bp = MACH_PORT_NULL;
    task_get_special_port(mach_task_self(), TASK_BOOTSTRAP_PORT, &bp);
    msg_t m;
    memset(&m, 0, sizeof m);
    m.h.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0);
    m.h.msgh_size = sizeof m;
    m.h.msgh_remote_port = bp;
    m.h.msgh_id = 77;
    strcpy(m.text, "hello from the child");
    kern_return_t kr = mach_msg(&m.h, MACH_SEND_MSG, sizeof m, 0, MACH_PORT_NULL, 0, MACH_PORT_NULL);
    return kr == KERN_SUCCESS ? 5 : 9;
}

int main(int argc, char **argv) {
    if (argc > 1 && strcmp(argv[1], "child") == 0)
        return child();
    if (argc > 1 && strcmp(argv[1], "sleeper") == 0) {
        for (;;)
            sleep(1);
    }

    mach_port_t port = MACH_PORT_NULL;
    mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &port);
    mach_port_insert_right(mach_task_self(), port, port, MACH_MSG_TYPE_MAKE_SEND);
    posix_spawnattr_t attr;
    posix_spawnattr_init(&attr);
    posix_spawnattr_setspecialport_np(&attr, port, TASK_BOOTSTRAP_PORT);
    char *cargv[] = {argv[0], "child", NULL};
    pid_t pid = 0;
    int r = posix_spawn(&pid, argv[0], NULL, &attr, cargv, environ);
    posix_spawnattr_destroy(&attr);
    printf("spawn: %d pid_ok=%d\n", r, pid > 0 && pid != getpid());

    msg_rcv_t m;
    memset(&m, 0, sizeof m);
    kern_return_t kr = mach_msg(&m.m.h, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof m, port, 10000, MACH_PORT_NULL);
    printf("message: kr=%d id=%d text=%s\n", kr, m.m.h.msgh_id, m.m.text);

    int st = 0;
    pid_t w = waitpid(pid, &st, 0);
    printf("waitpid: same=%d exited=%d status=%d\n", w == pid, WIFEXITED(st), WEXITSTATUS(st));

    char *sargv[] = {argv[0], "sleeper", NULL};
    pid_t sp = 0;
    r = posix_spawn(&sp, argv[0], NULL, NULL, sargv, environ);
    usleep(200000);
    int k = kill(sp, SIGTERM);
    w = waitpid(sp, &st, 0);
    printf("kill: spawn=%d kill=%d same=%d signaled=%d sig=%d\n", r, k, w == sp, WIFSIGNALED(st), WTERMSIG(st));
    w = waitpid(-1, &st, WNOHANG);
    printf("no more children: %d\n", w);
    return 0;
}
