// A missing destination must remain missing to faccessat so Foundation chooses the atomic-create path.
#include <CoreFoundation/CoreFoundation.h>
#include <objc/message.h>
#include <objc/runtime.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int save(CFURLRef url, const char *text) {
    CFDataRef data = CFDataCreate(NULL, (const UInt8 *)text, strlen(text));
    id error = nil;
    BOOL ok = ((BOOL (*)(id, SEL, id, unsigned long, id *))objc_msgSend)
        ((id)data, sel_registerName("writeToURL:options:error:"), (id)url, 1, &error);
    CFRelease(data);
    return ok != NO;
}

static int contents(int dirfd, const char *expected) {
    char buffer[32] = {0};
    int fd = openat(dirfd, "saved", O_RDONLY);
    if (fd < 0) return 0;
    ssize_t n = read(fd, buffer, sizeof(buffer) - 1);
    close(fd);
    return n == (ssize_t)strlen(expected) && !strcmp(buffer, expected);
}

int main(void) {
    id pool = ((id (*)(id, SEL))objc_msgSend)((id)objc_getClass("NSAutoreleasePool"), sel_registerName("new"));
    char directory[] = "/tmp/a64sim-fileatomic-XXXXXX";
    if (!mkdtemp(directory)) return 2;
    int dirfd = open(directory, O_RDONLY | O_DIRECTORY);
    if (dirfd < 0) return 3;
    errno = 0;
    int missing = faccessat(dirfd, "saved", F_OK, 0), missing_errno = errno;
    errno = 0;
    int effective = faccessat(dirfd, "saved", F_OK, AT_EACCESS), effective_errno = errno;
    printf("faccessat missing: result=%d errno=%d effective=%d errno=%d\n", missing, missing_errno, effective, effective_errno);
    char path[1024];
    snprintf(path, sizeof(path), "%s/saved", directory);
    CFURLRef url = CFURLCreateFromFileSystemRepresentation(NULL, (const UInt8 *)path, strlen(path), false);
    int created = save(url, "first"), first = contents(dirfd, "first");
    int exists = faccessat(dirfd, "saved", R_OK | W_OK, AT_EACCESS) == 0;
    printf("atomic create: success=%d contents=%d access=%d\n", created, first, exists);
    int replaced = save(url, "second"), second = contents(dirfd, "second");
    printf("atomic replace: success=%d contents=%d\n", replaced, second);
    snprintf(path, sizeof(path), "%s/broken", directory);
    symlink("absent", path);
    errno = 0;
    int follow = faccessat(dirfd, "broken", F_OK, 0), follow_errno = errno;
    int nofollow = faccessat(dirfd, "broken", F_OK, AT_SYMLINK_NOFOLLOW);
    printf("faccessat symlink: follow=%d errno=%d nofollow=%d\n", follow, follow_errno, nofollow);
    CFRelease(url);
    unlinkat(dirfd, "broken", 0);
    unlinkat(dirfd, "saved", 0);
    close(dirfd);
    rmdir(directory);
    ((void (*)(id, SEL))objc_msgSend)(pool, sel_registerName("drain"));
    return missing == -1 && missing_errno == ENOENT && effective == -1 && effective_errno == ENOENT
        && created && first && exists && replaced && second && follow == -1 && follow_errno == ENOENT && nofollow == 0 ? 0 : 1;
}
