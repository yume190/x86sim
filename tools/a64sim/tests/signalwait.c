// A suspended main thread must let a sibling pthread run, and remain killable by its parent.
#include <errno.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;
#define CHECK(e) do { if (!(e)) { fprintf(stderr, "line %d: %s errno=%d\n", __LINE__, #e, errno); return 1; } } while (0)
static int output;

static void *heartbeat(void *unused) {
    (void)unused;
    usleep(30000);
    if (write(output, "T", 1) != 1) _exit(3);
    return NULL;
}

int main(int argc, char **argv) {
    if (argc == 4 && strcmp(argv[1], "child") == 0) {
        output = atoi(argv[2]);
        close(atoi(argv[3]));
        pthread_t thread;
        CHECK(pthread_create(&thread, NULL, heartbeat, NULL) == 0);
        sigset_t empty;
        sigemptyset(&empty);
        CHECK(write(output, "R", 1) == 1);
        sigsuspend(&empty);
        write(output, "E", 1);
        return 2;
    }
    int fds[2];
    CHECK(pipe(fds) == 0);
    char writer[24], reader[24];
    snprintf(writer, sizeof writer, "%d", fds[1]);
    snprintf(reader, sizeof reader, "%d", fds[0]);
    char *args[] = {argv[0], "child", writer, reader, NULL};
    pid_t child;
    CHECK(posix_spawn(&child, argv[0], NULL, NULL, args, environ) == 0);
    close(fds[1]);
    char seen[2];
    for (int i = 0; i < 2; ++i) {
        struct pollfd fd = {fds[0], POLLIN, 0};
        CHECK(poll(&fd, 1, 10000) == 1);
        CHECK(read(fds[0], &seen[i], 1) == 1);
    }
    CHECK(seen[0] == 'R' && seen[1] == 'T');
    int status;
    CHECK(waitpid(child, &status, WNOHANG) == 0);
    puts("sigsuspend: sibling pthread ran, main stayed suspended");
    CHECK(kill(child, SIGKILL) == 0);
    CHECK(waitpid(child, &status, 0) == child);
    CHECK(WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL);
    close(fds[0]);
    puts("sigsuspend: killed child with SIGKILL");
    return 0;
}
