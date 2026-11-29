// PROC_PIDPLATFORMINFO is queried across processes when containermanagerd verifies an XPC client's identity.
#include <errno.h>
#include <signal.h>
#include <spawn.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;
extern int proc_pidinfo(int pid, int flavor, uint64_t arg, void *buffer, int size);
#define PROC_PIDPLATFORMINFO 30

static void platform(const char *label, pid_t pid, int size) {
    uint32_t value = 0xfeedface;
    errno = 0;
    int n = proc_pidinfo(pid, PROC_PIDPLATFORMINFO, 0, &value, size);
    printf("%s: n=%d errno=%d platform=%u unchanged=%d\n", label, n, errno, n > 0 ? value : 0, value == 0xfeedface);
}

int main(int argc, char **argv) {
    if (argc > 1) return 0;
    platform("self", getpid(), sizeof(uint32_t));
    posix_spawnattr_t attr;
    posix_spawnattr_init(&attr);
    posix_spawnattr_setflags(&attr, POSIX_SPAWN_START_SUSPENDED);
    char *args[] = {argv[0], "child", NULL};
    pid_t pid = 0;
    int result = posix_spawn(&pid, argv[0], NULL, &attr, args, environ);
    posix_spawnattr_destroy(&attr);
    printf("spawn: %d\n", result);
    if (result != 0) return 1;
    platform("child", pid, sizeof(uint32_t));
    platform("short", pid, sizeof(uint32_t) - 1);
    platform("missing", 0x7fffffff, sizeof(uint32_t));
    kill(pid, SIGCONT);
    int status = 0;
    waitpid(pid, &status, 0);
    printf("child exit: %d\n", WIFEXITED(status) && WEXITSTATUS(status) == 0);
    return 0;
}
