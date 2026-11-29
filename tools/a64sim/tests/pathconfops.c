#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <unistd.h>

int main(void) {
    const int selectors[] = {_PC_NAME_MAX, _PC_PATH_MAX, _PC_CASE_SENSITIVE, _PC_CASE_PRESERVING, _PC_ASYNC_IO, _PC_SYMLINK_MAX, _PC_PRIO_IO, _PC_REC_MAX_XFER_SIZE};
    int fd = open("/tmp", O_RDONLY);
    if (fd < 0) return 1;
    for (unsigned i = 0; i < sizeof selectors / sizeof selectors[0]; i++) {
        errno = EDOM;
        long r = pathconf("/tmp", selectors[i]);
        printf("path %d: value=%ld errno=%d\n", selectors[i], r, errno);
        errno = EDOM;
        r = fpathconf(fd, selectors[i]);
        printf("fd %d: value=%ld errno=%d\n", selectors[i], r, errno);
    }
    errno = 0;
    long r = pathconf("/tmp/a64sim-nonexistent-pathconf", _PC_NAME_MAX);
    printf("missing: value=%ld errno=%d\n", r, errno);
    errno = 0;
    r = pathconf("/tmp", -1);
    printf("selector: value=%ld errno=%d\n", r, errno);
    errno = 0;
    r = fpathconf(-1, _PC_NAME_MAX);
    printf("bad fd: value=%ld errno=%d\n", r, errno);
    return close(fd) != 0;
}
