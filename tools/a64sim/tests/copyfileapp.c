// libcopyfile uses statx_np's extended stat/ACL syscalls while staging an app directory.
#include <copyfile.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/time.h>
#include <sys/xattr.h>
#include <unistd.h>

#define CHECK(e) do { if (!(e)) { fprintf(stderr, "line %d: %s errno=%d\n", __LINE__, #e, errno); exit(1); } } while (0)

static void put(const char *path, const char *text, mode_t mode) {
    int fd = open(path, O_WRONLY | O_CREAT | O_EXCL, 0600);
    CHECK(fd >= 0);
    CHECK(write(fd, text, strlen(text)) == (ssize_t)strlen(text));
    CHECK(fchmod(fd, mode) == 0);
    CHECK(close(fd) == 0);
}

static int contents(const char *path, const char *text) {
    char buffer[128];
    int fd = open(path, O_RDONLY);
    if (fd < 0) return 0;
    ssize_t n = read(fd, buffer, sizeof(buffer));
    close(fd);
    return n == (ssize_t)strlen(text) && !memcmp(buffer, text, n);
}

static int link_contents(const char *path) {
    char buffer[64];
    const char *target = "Resources/payload.txt";
    ssize_t n = readlink(path, buffer, sizeof(buffer));
    return n == (ssize_t)strlen(target) && !memcmp(buffer, target, n);
}

static void remove_app(const char *app) {
    char path[1024];
    const char *files[] = {"SingleApp", "Info.plist", "Resources/payload.txt", "CurrentResource"};
    for (unsigned i = 0; i < sizeof(files) / sizeof(files[0]); i++) {
        snprintf(path, sizeof(path), "%s/%s", app, files[i]);
        CHECK(unlink(path) == 0);
    }
    snprintf(path, sizeof(path), "%s/Resources", app);
    CHECK(rmdir(path) == 0);
    CHECK(rmdir(app) == 0);
}

int main(void) {
    char root[] = "/tmp/a64sim-copyfileapp-XXXXXX";
    CHECK(mkdtemp(root) != NULL);
    char source[1024], destination[1024], staging[1024], path[1024];
    snprintf(source, sizeof(source), "%s/SingleApp.app", root);
    snprintf(staging, sizeof(staging), "%s/PromiseStaging", root);
    snprintf(destination, sizeof(destination), "%s/PromiseStaging/SingleApp.app", root);
    CHECK(mkdir(source, 0755) == 0);
    CHECK(mkdir(staging, 0755) == 0);
    snprintf(path, sizeof(path), "%s/Resources", source);
    CHECK(mkdir(path, 0755) == 0);
    snprintf(path, sizeof(path), "%s/SingleApp", source);
    put(path, "app executable\n", 0751);
    snprintf(path, sizeof(path), "%s/Info.plist", source);
    put(path, "<plist><dict><key>CFBundleIdentifier</key><string>com.x86sim.copyfileapp</string></dict></plist>\n", 0644);
    snprintf(path, sizeof(path), "%s/Resources/payload.txt", source);
    put(path, "bundled resource\n", 0640);
    const char *attribute = "com.x86sim.copyfileapp";
    const char *metadata = "resource metadata";
    CHECK(setxattr(path, attribute, metadata, strlen(metadata), 0, 0) == 0);
    const struct timeval times[2] = {{1700000000, 0}, {1700000001, 0}};
    CHECK(utimes(path, times) == 0);
    snprintf(path, sizeof(path), "%s/CurrentResource", source);
    CHECK(symlink("Resources/payload.txt", path) == 0);

    // Non-null filesec forces all three extended stat variants, including fd translation.
    filesec_t security = filesec_init();
    CHECK(security != NULL);
    struct stat st = {0};
    CHECK(lstatx_np(path, &st, security) == 0);
    int symlink_type = S_ISLNK(st.st_mode);
    CHECK(statx_np(source, &st, security) == 0);
    int directory_type = S_ISDIR(st.st_mode);
    snprintf(path, sizeof(path), "%s/SingleApp", source);
    int fd = open(path, O_RDONLY);
    CHECK(fd >= 0);
    CHECK(fstatx_np(fd, &st, security) == 0);
    mode_t security_mode = 0;
    CHECK(filesec_get_property(security, FILESEC_MODE, &security_mode) == 0);
    int regular_type = S_ISREG(st.st_mode) && (security_mode & 0777) == 0751;
    CHECK(close(fd) == 0);
    errno = 0;
    int missing = statx_np(destination, &st, security), missing_errno = errno;
    filesec_free(security);
    printf("extended stat: regular=%d directory=%d symlink=%d missing=%d errno=%d\n",
        regular_type, directory_type, symlink_type, missing, missing_errno);

    errno = 0;
    int copied = copyfile(source, destination, NULL, COPYFILE_ALL | COPYFILE_RECURSIVE | COPYFILE_NOFOLLOW);
    int copy_errno = copied < 0 ? errno : 0;
    printf("recursive copy: result=%d errno=%d\n", copied, copy_errno);
    CHECK(copied == 0);
    snprintf(path, sizeof(path), "%s/SingleApp", destination);
    int executable = contents(path, "app executable\n");
    int mode = stat(path, &st) == 0 && (st.st_mode & 0777) == 0751;
    snprintf(path, sizeof(path), "%s/Info.plist", destination);
    int plist = contents(path, "<plist><dict><key>CFBundleIdentifier</key><string>com.x86sim.copyfileapp</string></dict></plist>\n");
    snprintf(path, sizeof(path), "%s/Resources/payload.txt", destination);
    int resource = contents(path, "bundled resource\n");
    char value[64];
    ssize_t size = getxattr(path, attribute, value, sizeof(value), 0, 0);
    int attributes = size == (ssize_t)strlen(metadata) && !memcmp(value, metadata, size);
    int timestamp = stat(path, &st) == 0 && st.st_mtime == times[1].tv_sec && (st.st_mode & 0777) == 0640;
    snprintf(path, sizeof(path), "%s/CurrentResource", destination);
    int link = link_contents(path);
    printf("copied app: executable=%d plist=%d resource=%d symlink=%d mode=%d xattr=%d timestamp=%d\n",
        executable, plist, resource, link, mode, attributes, timestamp);
    snprintf(path, sizeof(path), "%s/Resources/payload.txt", source);
    int intact = contents(path, "bundled resource\n");
    printf("source intact=%d\n", intact);

    remove_app(destination);
    remove_app(source);
    CHECK(rmdir(staging) == 0);
    CHECK(rmdir(root) == 0);
    return regular_type && directory_type && symlink_type && missing == -1 && missing_errno == ENOENT
        && executable && plist && resource && link && mode && attributes && timestamp && intact ? 0 : 1;
}
