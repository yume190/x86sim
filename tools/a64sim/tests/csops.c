// Code-signing queries used by containermanagerd for a simulator client's identity and signing status.
#include <CommonCrypto/CommonDigest.h>
#include <errno.h>
#include <mach/mach.h>
#include <mach-o/loader.h>
#include <signal.h>
#include <spawn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/wait.h>
#include <unistd.h>

extern char **environ;
extern int csops(pid_t pid, unsigned int op, void *out, size_t size);
extern int csops_audittoken(pid_t pid, unsigned int op, void *out, size_t size, audit_token_t *token);

static uint32_t be32(const unsigned char *b) {
    return (uint32_t)b[0] << 24 | (uint32_t)b[1] << 16 | (uint32_t)b[2] << 8 | b[3];
}

static int cdhash_matches(const char *path, const unsigned char hash[20]) {
    FILE *file = fopen(path, "rb");
    if (!file) return 0;
    struct mach_header_64 header;
    if (fread(&header, sizeof header, 1, file) != 1) { fclose(file); return 0; }
    long command = sizeof header;
    int match = 0;
    for (unsigned i = 0; i < header.ncmds; i++) {
        struct linkedit_data_command lc;
        fseek(file, command, SEEK_SET);
        if (fread(&lc, sizeof lc, 1, file) != 1) break;
        if (lc.cmd == LC_CODE_SIGNATURE) {
            unsigned char *blob = malloc(lc.datasize);
            fseek(file, lc.dataoff, SEEK_SET);
            if (blob && fread(blob, lc.datasize, 1, file) == 1) {
                for (unsigned j = 0; j < be32(blob + 8); j++) {
                    if (be32(blob + 12 + 8 * j) != 0) continue;
                    const unsigned char *cd = blob + be32(blob + 16 + 8 * j);
                    unsigned char digest[CC_SHA256_DIGEST_LENGTH];
                    CC_SHA256(cd, be32(cd + 4), digest);
                    match = !memcmp(hash, digest, 20);
                    break;
                }
            }
            free(blob);
            break;
        }
        command += lc.cmdsize;
    }
    fclose(file);
    return match;
}

static void inspect_entitlements(const char *label, pid_t pid) {
    unsigned char blob[65536];
    for (unsigned op = 7; op <= 16; op += 9) {
        memset(blob, 0xa5, sizeof blob);
        errno = 0;
        int r = csops(pid, op, blob, 8);
        int empty = blob[0] == 0xa5;
        printf("%s ent%u header: r=%d errno=%d magic=%x length=%u empty=%d\n", label, op, r, errno,
               empty ? 0 : be32(blob), empty ? 0 : be32(blob + 4), empty);
        memset(blob, 0xa5, sizeof blob);
        errno = 0;
        r = csops(pid, op, blob, sizeof blob);
        empty = blob[0] == 0xa5;
        printf("%s ent%u full: r=%d errno=%d magic=%x length=%u empty=%d", label, op, r, errno,
               empty ? 0 : be32(blob), empty ? 0 : be32(blob + 4), empty);
        if (!empty && r == 0 && be32(blob + 4) <= sizeof blob) {
            unsigned char digest[CC_SHA256_DIGEST_LENGTH];
            CC_SHA256(blob, be32(blob + 4), digest);
            printf(" sha256=");
            for (unsigned i = 0; i < sizeof digest; i++) printf("%02x", digest[i]);
        }
        puts("");
    }
}

static void inspect(const char *label, const char *path, pid_t pid, int apple) {
    uint32_t flags = 0;
    errno = 0;
    int r = csops(pid, 0, &flags, sizeof flags);
    printf("%s status: r=%d errno=%d flags=%x\n", label, r, errno, flags);
    unsigned char hash[21];
    memset(hash, 0xa5, sizeof hash);
    errno = 0;
    r = csops(pid, 5, hash, 20);
    printf("%s cdhash: r=%d errno=%d matches=%d tail=%d\n", label, r, errno, r == 0 && cdhash_matches(path, hash), hash[20] == 0xa5);
    memset(hash, 0xa5, sizeof hash);
    errno = 0;
    r = csops(pid, 5, hash, 19);
    printf("%s cdhash short: r=%d errno=%d untouched=%d\n", label, r, errno, hash[0] == 0xa5);
    errno = 0;
    r = csops(pid, 5, hash, 21);
    printf("%s cdhash long: r=%d errno=%d untouched=%d\n", label, r, errno, hash[0] == 0xa5);
    inspect_entitlements(label, pid);
    unsigned char blob[1032];
    memset(blob, 0xa5, sizeof blob);
    errno = 0;
    r = csops(pid, 11, blob, sizeof blob);
    printf("%s identity: r=%d errno=%d magic=%u length=%u name=%d\n", label, r, errno, be32(blob), be32(blob + 4),
           r == 0 && (apple ? !strcmp((char *)blob + 8, apple == 1 ? "com.apple.xpc.proxy" : "com.apple.lsd") : !strncmp((char *)blob + 8, "csops-", 6)));
    memset(blob, 0xa5, sizeof blob);
    errno = 0;
    r = csops(pid, 11, blob, 8);
    printf("%s identity header: r=%d errno=%d magic=%u length=%u payload_untouched=%d\n", label, r, errno, be32(blob), be32(blob + 4), blob[8] == 0xa5);
    memset(blob, 0xa5, sizeof blob);
    errno = 0;
    r = csops(pid, 14, blob, sizeof blob);
    printf("%s team: r=%d errno=%d untouched=%d\n", label, r, errno, blob[0] == 0xa5);
    mach_port_t task = MACH_PORT_NULL;
    task_name_for_pid(mach_task_self(), pid, &task);
    audit_token_t token = {0};
    mach_msg_type_number_t count = TASK_AUDIT_TOKEN_COUNT;
    task_info(task, TASK_AUDIT_TOKEN, (task_info_t)&token, &count);
    flags = 0;
    errno = 0;
    r = csops_audittoken(pid, 0, &flags, sizeof flags, &token);
    printf("%s audit status: r=%d errno=%d flags=%x\n", label, r, errno, flags);
    memset(blob, 0xa5, sizeof blob);
    errno = 0;
    r = csops_audittoken(pid, 7, blob, sizeof blob, &token);
    int empty = blob[0] == 0xa5;
    printf("%s audit XML: r=%d errno=%d magic=%x length=%u empty=%d\n", label, r, errno,
           empty ? 0 : be32(blob), empty ? 0 : be32(blob + 4), empty);
    token.val[7] ^= 1;
    errno = 0;
    r = csops_audittoken(pid, 0, &flags, sizeof flags, &token);
    printf("%s stale token: r=%d errno=%d\n", label, r, errno);
    mach_port_deallocate(mach_task_self(), task);
}

int main(int argc, char **argv) {
    (void)argc;
    inspect("self", argv[0], getpid(), 0);
    char path[4096];
    for (int apple = 1; apple <= 2; apple++) {
        snprintf(path, sizeof path, "%s/usr/libexec/%s", getenv("DYLD_ROOT_PATH"), apple == 1 ? "xpcproxy_sim" : "lsd");
        char *args[] = {path, "a64sim.csops.probe", NULL};
        posix_spawnattr_t attr;
        posix_spawnattr_init(&attr);
        posix_spawnattr_setflags(&attr, POSIX_SPAWN_START_SUSPENDED);
        pid_t pid = 0;
        int r = posix_spawn(&pid, path, NULL, &attr, args, environ);
        posix_spawnattr_destroy(&attr);
        printf("spawn %s client: %d\n", apple == 1 ? "Apple" : "entitlement", r);
        if (r != 0) return 1;
        inspect(apple == 1 ? "Apple child" : "lsd child", path, pid, apple);
        kill(pid, SIGKILL);
        int status = 0;
        waitpid(pid, &status, 0);
        printf("suspended child killed: %d\n", WIFSIGNALED(status) && WTERMSIG(status) == SIGKILL);
    }
    errno = 0;
    uint32_t flags = 0;
    int r = csops(0x7fffffff, 0, &flags, sizeof flags);
    printf("missing: r=%d errno=%d\n", r, errno);
    return 0;
}
