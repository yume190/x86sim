// Darwin arm64 variadic arguments live on the stack, including protected and guarded open modes.
#include <errno.h>
#include <fcntl.h>
#include <semaphore.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/ioctl.h>
#include <sys/mman.h>
#include <sys/stat.h>
#include <unistd.h>

extern int guarded_open_np(const char *, const uint64_t *, unsigned, int, ...);
extern int guarded_open_dprotected_np(const char *, const uint64_t *, unsigned, int, int, int, ...);
extern int guarded_close_np(int, const uint64_t *);

#define CHECK(e) do { if (!(e)) { fprintf(stderr, "line %d: %s errno=%d\n", __LINE__, #e, errno); exit(1); } } while (0)

static void fd_mode(const char *label, int fd) {
    if (fd < 0) { printf("%s: open=-1 errno=%d\n", label, errno); return; }
    struct stat st;
    CHECK(fstat(fd, &st) == 0);
    printf("%s: mode=%03o\n", label, st.st_mode & 0777);
}

static void path_mode(const char *label, const char *path, int result) {
    int saved = errno;
    struct stat st;
    int r = stat(path, &st);
    printf("%s: rc=%d mode=%03o stat=%d errno=%d\n", label, result,
        r == 0 ? st.st_mode & 0777 : 0, r, result < 0 ? saved : 0);
}

int main(void) {
    mode_t oldmask = umask(022);
    char directory[96], path[128], name[32];
    snprintf(directory, sizeof directory, "/tmp/a64-filemodes-%u", (unsigned)getpid());
    CHECK(mkdir(directory, 0700) == 0);
    int dir = open(directory, O_RDONLY | O_DIRECTORY);
    CHECK(dir >= 0);

    snprintf(path, sizeof path, "%s/open", directory);
    int fd = open(path, O_CREAT | O_EXCL | O_RDWR, 0644);
    fd_mode("open", fd);
    if (fd >= 0) CHECK(close(fd) == 0);
    CHECK(unlink(path) == 0);

    fd = openat(dir, "openat", O_CREAT | O_EXCL | O_RDWR, 0666);
    fd_mode("openat", fd);
    if (fd >= 0) CHECK(close(fd) == 0);
    CHECK(unlinkat(dir, "openat", 0) == 0);

    snprintf(path, sizeof path, "%s/protected", directory);
    fd = open_dprotected_np(path, O_CREAT | O_EXCL | O_RDWR, 4, 0, 0666);
    fd_mode("open_dprotected_np", fd);
    if (fd >= 0) { CHECK(close(fd) == 0); CHECK(unlink(path) == 0); }

    const uint64_t guard = UINT64_C(0x123456789abcdef);
    snprintf(path, sizeof path, "%s/guarded", directory);
    fd = guarded_open_np(path, &guard, 3, O_CREAT | O_EXCL | O_RDWR | O_CLOEXEC, 0666);
    fd_mode("guarded_open_np", fd);
    if (fd >= 0) { CHECK(guarded_close_np(fd, &guard) == 0); CHECK(unlink(path) == 0); }

    snprintf(path, sizeof path, "%s/guarded-protected", directory);
    fd = guarded_open_dprotected_np(path, &guard, 3, O_CREAT | O_EXCL | O_RDWR | O_CLOEXEC, 4, 0, 0666);
    fd_mode("guarded_open_dprotected_np", fd);
    if (fd >= 0) { CHECK(guarded_close_np(fd, &guard) == 0); CHECK(unlink(path) == 0); }

    snprintf(path, sizeof path, "%s/subdirectory", directory);
    int r = mkdir(path, 0777);
    path_mode("mkdir", path, r);
    if (r == 0) CHECK(rmdir(path) == 0);
    snprintf(path, sizeof path, "%s/fifo", directory);
    r = mkfifo(path, 0666);
    path_mode("mkfifo", path, r);
    if (access(path, F_OK) == 0) CHECK(unlink(path) == 0);

    snprintf(name, sizeof name, "/a64mode-shm-%u", (unsigned)getpid());
    fd = shm_open(name, O_CREAT | O_EXCL | O_RDWR, 0666);
    fd_mode("shm_open", fd);
    if (fd >= 0) { CHECK(close(fd) == 0); CHECK(shm_unlink(name) == 0); }

    snprintf(name, sizeof name, "/a64mode-sem-%u", (unsigned)getpid());
    sem_t *sem = sem_open(name, O_CREAT | O_EXCL, 0666, 2);
    CHECK(sem != SEM_FAILED);
    int first = sem_trywait(sem), second = sem_trywait(sem);
    errno = 0;
    int third = sem_trywait(sem), error = errno;
    CHECK(sem_post(sem) == 0);
    CHECK(sem_close(sem) == 0);
    sem = sem_open(name, 0);
    CHECK(sem != SEM_FAILED);
    int reopened = sem_trywait(sem);
    printf("sem_open: waits=%d/%d/%d errno=%d reopened=%d\n", first, second, third, error, reopened);
    CHECK(sem_close(sem) == 0);
    CHECK(sem_unlink(name) == 0);

    int pipefd[2];
    CHECK(pipe(pipefd) == 0);
    CHECK(fcntl(pipefd[0], F_SETFL, O_NONBLOCK) == 0);
    CHECK(write(pipefd[1], "abc", 3) == 3);
    int available = -99;
    CHECK(ioctl(pipefd[0], FIONREAD, &available) == 0);
    printf("fcntl/ioctl: nonblock=%d available=%d\n", !!(fcntl(pipefd[0], F_GETFL) & O_NONBLOCK), available);
    CHECK(close(pipefd[0]) == 0 && close(pipefd[1]) == 0);
    CHECK(close(dir) == 0);
    CHECK(rmdir(directory) == 0);
    umask(oldmask);
    return 0;
}
