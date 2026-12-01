// select on low guest descriptors whose host descriptors are above FD_SETSIZE. Every guest process shares
// a64sim's host descriptor table (warm boots keep thousands of compiled-module mmaps open), so a guest fd 5 can be
// host fd 1100; select must still report it. Natively the same program just selects fds 5 and 6.
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/resource.h>
#include <sys/select.h>
#include <unistd.h>

#define CHECK(e) do { if (!(e)) { fprintf(stderr, "line %d: %s errno=%d\n", __LINE__, #e, errno); exit(1); } } while (0)

static int ready(int n, fd_set *r, fd_set *w) {
    struct timeval zero = {0, 0};
    return select(n, r, w, NULL, &zero);
}

int main(void) {
    struct rlimit limit;
    CHECK(getrlimit(RLIMIT_NOFILE, &limit) == 0);
    if (limit.rlim_cur < 2048) {
        limit.rlim_cur = limit.rlim_max < 2048 ? limit.rlim_max : 2048;
        CHECK(setrlimit(RLIMIT_NOFILE, &limit) == 0);
    }
    // occupy guest (and host) descriptors up past FD_SETSIZE
    int last = -1;
    for (int k = 0; k < 1100; k++) CHECK((last = dup(0)) >= 0);
    int p[2];
    CHECK(pipe(p) == 0);
    printf("pipe above FD_SETSIZE: %d\n", p[0] >= FD_SETSIZE && p[1] >= FD_SETSIZE);
    // move both ends down to 5 and 6: the new descriptions are created before 5 and 6 are released
    CHECK(dup2(p[0], 5) == 5 && dup2(p[1], 6) == 6);
    CHECK(close(p[0]) == 0 && close(p[1]) == 0);

    fd_set r, w;
    FD_ZERO(&r); FD_SET(5, &r);
    FD_ZERO(&w); FD_SET(6, &w);
    int n = ready(7, &r, &w);
    printf("empty pipe: select=%d read5=%d write6=%d\n", n, FD_ISSET(5, &r) != 0, FD_ISSET(6, &w) != 0);

    CHECK(write(6, "x", 1) == 1);
    FD_ZERO(&r); FD_SET(5, &r);
    n = ready(7, &r, NULL);
    printf("after write: select=%d read5=%d\n", n, FD_ISSET(5, &r) != 0);
    char byte;
    CHECK(read(5, &byte, 1) == 1 && byte == 'x');

    FD_ZERO(&r); FD_SET(5, &r);
    n = ready(7, &r, NULL);
    printf("drained: select=%d read5=%d\n", n, FD_ISSET(5, &r) != 0);

    CHECK(close(6) == 0);
    FD_ZERO(&r); FD_SET(5, &r);
    n = ready(7, &r, NULL);
    printf("writer closed: select=%d read5=%d\n", n, FD_ISSET(5, &r) != 0);

    FD_ZERO(&r); FD_SET(6, &r);
    errno = 0;
    n = ready(7, &r, NULL);
    printf("closed fd: select=%d errno=%s\n", n, errno == EBADF ? "EBADF" : "other");
    (void)last;
    return 0;
}
