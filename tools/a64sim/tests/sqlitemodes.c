// SQLite creates WAL/-shm files through guarded opens; another connection must be able to reopen them.
#include <errno.h>
#include <fcntl.h>
#include <sqlite3.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <unistd.h>

#define CHECK(e) do { if (!(e)) { fprintf(stderr, "line %d: %s\n", __LINE__, #e); exit(1); } } while (0)

static void print_mode(const char *label, const char *path) {
    struct stat st;
    CHECK(stat(path, &st) == 0);
    printf("%s: mode=%03o\n", label, st.st_mode & 0777);
}

static int value(void *context, int count, char **values, char **names) {
    (void)names;
    if (count == 1 && values[0]) *(int *)context = atoi(values[0]);
    return 0;
}

int main(void) {
    mode_t previous = umask(022);
    char directory[96], path[128], wal[136], shm[136];
    snprintf(directory, sizeof directory, "/tmp/a64-sqlitemodes-%u", (unsigned)getpid());
    CHECK(mkdir(directory, 0700) == 0);
    snprintf(path, sizeof path, "%s/test.sqlite3", directory);
    snprintf(wal, sizeof wal, "%s-wal", path);
    snprintf(shm, sizeof shm, "%s-shm", path);
    int fd = open(path, O_CREAT | O_EXCL | O_RDWR, 0600);
    CHECK(fd >= 0 && close(fd) == 0);
    sqlite3 *first = NULL, *second = NULL;
    CHECK(sqlite3_open_v2(path, &first, SQLITE_OPEN_READWRITE, NULL) == SQLITE_OK);
    CHECK(sqlite3_exec(first, "PRAGMA journal_mode=WAL; CREATE TABLE sample(value); INSERT INTO sample VALUES(7);",
        NULL, NULL, NULL) == SQLITE_OK);
    print_mode("database", path);
    print_mode("wal", wal);
    print_mode("shm", shm);
    int opened = sqlite3_open_v2(path, &second, SQLITE_OPEN_READWRITE, NULL);
    int result = -1;
    int queried = opened ? opened : sqlite3_exec(second, "SELECT value FROM sample", value, &result, NULL);
    printf("second connection: open=%d query=%d value=%d\n", opened, queried, result);
    CHECK(sqlite3_close(second) == SQLITE_OK);
    CHECK(sqlite3_close(first) == SQLITE_OK);
    CHECK(unlink(path) == 0);
    CHECK(unlink(wal) == 0 || errno == ENOENT);
    CHECK(unlink(shm) == 0 || errno == ENOENT);
    CHECK(rmdir(directory) == 0);
    umask(previous);
    return 0;
}
