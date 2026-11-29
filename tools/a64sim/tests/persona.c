// The persona calls as macOS's kernel answers a simulator process: no persona of its own (ESRCH, no ids found), no
// right to read, make or remove any (EPERM). containermanagerd reads its account from these at start.
#include <errno.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

// bsd/sys/persona.h (private)
struct kpersona_info {
    uint32_t version, id;
    int type;
    uint32_t gid, ngroups, groups[16], gmuid;
    char name[64];
    uint32_t uid;
};
extern int kpersona_get(uid_t *id);
extern int kpersona_info(uid_t id, struct kpersona_info *info);
extern int kpersona_pidinfo(pid_t pid, struct kpersona_info *info);
extern int kpersona_getpath(uid_t id, char path[1024]);
extern int kpersona_find(const char *name, uid_t uid, uid_t *id, size_t *idlen);
extern int kpersona_find_by_type(int type, uid_t *id, size_t *idlen);
extern int kpersona_alloc(struct kpersona_info *info, uid_t *id);
extern int kpersona_palloc(struct kpersona_info *info, uid_t *id, char path[1024]);
extern int kpersona_dealloc(uid_t id);

#define SHOW(what, r) printf("%-14s %d errno %d\n", what, r, r < 0 ? errno : 0)

int main(void)
{
    struct kpersona_info info;
    memset(&info, 0, sizeof info);
    info.version = 2;
    uid_t id = 12345, ids[4];
    size_t n = 4;
    char path[1024];
    SHOW("get", kpersona_get(&id));
    printf("  id untouched %d\n", id == 12345);
    SHOW("info(uid)", kpersona_info(getuid(), &info));
    SHOW("info(99)", kpersona_info(99, &info));
    SHOW("pidinfo(self)", kpersona_pidinfo(getpid(), &info));
    SHOW("getpath", kpersona_getpath(getuid(), path));
    SHOW("find(uid)", kpersona_find(NULL, getuid(), ids, &n));
    printf("  found %zu\n", n);
    n = 4;
    SHOW("find(name)", kpersona_find("x", (uid_t)-1, ids, &n));
    printf("  found %zu\n", n);
    n = 4;
    SHOW("find_by_type", kpersona_find_by_type(1, ids, &n));
    printf("  found %zu\n", n);
    SHOW("alloc", kpersona_alloc(&info, &id));
    SHOW("palloc", kpersona_palloc(&info, &id, path));
    SHOW("dealloc", kpersona_dealloc(1000));
    return 0;
}
