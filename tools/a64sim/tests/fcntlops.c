#include <errno.h>
#include <fcntl.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;
#define CHECK(e) do { if (!(e)) { fprintf(stderr, "line %d: %s errno=%d\n", __LINE__, #e, errno); exit(1); } } while (0)

static struct flock region(short type) {
    return (struct flock){.l_start = 8, .l_len = 16, .l_type = type, .l_whence = SEEK_SET};
}

static void attempt(int fd, int command, int blocked, const char *label) {
    struct flock lock = region(F_WRLCK);
    errno = 0;
    int r = fcntl(fd, command, &lock);
    printf("%s: r=%d errno=%d\n", label, r, errno);
    CHECK(blocked ? r == -1 && (errno == EACCES || errno == EAGAIN) : r == 0);
    if (!blocked) {
        lock.l_type = F_UNLCK;
        CHECK(fcntl(fd, command, &lock) == 0);
    }
}

static void child(const char *executable, const char *path, int blocked) {
    char *args[] = {(char *)executable, (char *)path, blocked ? "blocked" : "free", NULL};
    pid_t pid;
    CHECK(posix_spawn(&pid, executable, NULL, NULL, args, environ) == 0);
    int status;
    CHECK(waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == 0);
}

int main(int argc, char **argv) {
    if (argc == 3) {
        int fd = open(argv[1], O_RDWR);
        CHECK(fd >= 0);
        int blocked = !strcmp(argv[2], "blocked");
        attempt(fd, F_SETLK, blocked, blocked ? "child POSIX blocked" : "child POSIX free");
        attempt(fd, F_OFD_SETLK, blocked, blocked ? "child OFD blocked" : "child OFD free");
        CHECK(close(fd) == 0);
        return 0;
    }
    char path[] = "/tmp/a64sim-fcntl-XXXXXX";
    int first = mkstemp(path);
    CHECK(first >= 0);
    int second = open(path, O_RDWR);
    CHECK(second >= 0);
    attempt(first, F_SETLK, 0, "POSIX acquire/unlock");
    struct flocktimeout timed = {.fl = region(F_WRLCK), .timeout = {0, 5000000}};
    CHECK(fcntl(first, F_SETLKWTIMEOUT, &timed) == 0);
    timed.fl.l_type = F_UNLCK;
    CHECK(fcntl(first, F_SETLKWTIMEOUT, &timed) == 0);
    puts("POSIX timeout acquire/unlock");

    off_t size = 4096;
    errno = 0;
    int resize = fcntl(first, F_SETSIZE, &size);
    printf("setsize: r=%d errno=%d\n", resize, errno);
    CHECK(resize == -1 && errno == EACCES);
    CHECK(ftruncate(first, size) == 0);
    struct stat st;
    CHECK(fstat(first, &st) == 0 && st.st_size == size);
    struct radvisory advice = {.ra_offset = 0, .ra_count = 4096};
    CHECK(fcntl(first, F_RDADVISE, &advice) == 0);
    struct radvisoryv advicev = {.rav_count = 1, .rav_ranges = &advice};
    CHECK(fcntl(first, F_RDADVISEV, &advicev) == 0);
    char resolved[4096];
    CHECK(fcntl(first, F_GETPATH_NOFIRMLINK, resolved) == 0 && strstr(resolved, "a64sim-fcntl-"));
    puts("setsize, read advice/vector, path pointers");

    struct flock lock = region(F_WRLCK);
    CHECK(fcntl(first, F_OFD_SETLKW, &lock) == 0);
    struct flock query = region(F_WRLCK);
    CHECK(fcntl(second, F_OFD_GETLK, &query) == 0);
    printf("OFD query: type=%d start=%lld length=%lld owner=%d\n", query.l_type, query.l_start, query.l_len, query.l_pid);
    CHECK(query.l_type == F_WRLCK && query.l_start == 8 && query.l_len == 16 && query.l_pid == -1);
    attempt(second, F_OFD_SETLK, 1, "second fd OFD blocked");
    timed.fl = region(F_WRLCK);
    errno = 0;
    int r = fcntl(second, F_OFD_SETLKWTIMEOUT, &timed);
    printf("OFD timeout conflict: r=%d errno=%d\n", r, errno);
    CHECK(r == -1 && errno == ETIMEDOUT);
    child(argv[0], path, 1);
    lock.l_type = F_UNLCK;
    CHECK(fcntl(first, F_OFD_SETLK, &lock) == 0);
    attempt(second, F_OFD_SETLK, 0, "second fd OFD free");
    child(argv[0], path, 0);
    CHECK(close(second) == 0 && close(first) == 0 && unlink(path) == 0);
    return 0;
}
