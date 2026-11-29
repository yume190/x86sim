// libproc's audited executable-path lookup validates the process generation and libproc buffer-size limits.
#include <errno.h>
#include <mach/mach.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

extern int proc_pidpath(int pid, void *buffer, uint32_t size);
extern int proc_pidpath_audittoken(audit_token_t *token, void *buffer, uint32_t size);

int main(int argc, char **argv) {
    (void)argc;
    char expected[4096], path[4097];
    if (!realpath(argv[0], expected)) return 1;
    audit_token_t token = {0};
    mach_msg_type_number_t count = TASK_AUDIT_TOKEN_COUNT;
    task_info(mach_task_self(), TASK_AUDIT_TOKEN, (task_info_t)&token, &count);
    memset(path, 0xa5, sizeof path);
    errno = 0;
    int n = proc_pidpath(getpid(), path, 4096);
    printf("pid path: ok=%d errno=%d path=%d length=%d\n", n > 0, errno, n > 0 && !strcmp(path, expected), n > 0 && n == (int)strlen(expected));
    memset(path, 0xa5, sizeof path);
    errno = 0;
    n = proc_pidpath_audittoken(&token, path, 4096);
    printf("audit path: ok=%d errno=%d path=%d length=%d\n", n > 0, errno, n > 0 && !strcmp(path, expected), n > 0 && n == (int)strlen(expected));
    token.val[7] ^= 1;
    memset(path, 0xa5, sizeof path);
    errno = 0;
    n = proc_pidpath_audittoken(&token, path, 4096);
    printf("stale token: n=%d errno=%d untouched=%d\n", n, errno, (unsigned char)path[0] == 0xa5);
    token.val[7] ^= 1;
    memset(path, 0xa5, sizeof path);
    errno = 0;
    n = proc_pidpath_audittoken(&token, path, 16);
    printf("short buffer: n=%d errno=%d untouched=%d\n", n, errno, (unsigned char)path[0] == 0xa5);
    errno = 0;
    n = proc_pidpath_audittoken(&token, path, 4097);
    printf("large buffer: n=%d errno=%d\n", n, errno);
    token.val[5] = 0x7fffffff;
    errno = 0;
    n = proc_pidpath_audittoken(&token, path, 4096);
    printf("missing pid: n=%d errno=%d\n", n, errno);
    return 0;
}
