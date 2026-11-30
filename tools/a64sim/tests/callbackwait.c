// Hosted once/TSD callbacks must let another guest pthread run while they wait.
// Sorting and process-exit callbacks exercise the ordinary guest callback paths too.
#include <mach/mach.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>

extern void _os_once(long *, void *, void (*)(void *));
struct alloc_once { long once; void *ptr; };
extern void *_os_alloc_once(struct alloc_once *, size_t, void (*)(void *));
extern int __cxa_atexit(void (*)(void *), void *, void *);
#define CHECK(c) do { if (!(c)) { fprintf(stderr, "line %d: %s\n", __LINE__, #c); exit(1); } } while (0)

static semaphore_t ready, release;
static pthread_once_t once = PTHREAD_ONCE_INIT;
static long os_once;
static struct alloc_once allocation;
static pthread_key_t key;
static atomic_int initialized, calls, destructors, comparisons;
static pthread_t exit_worker;

static void blocking(void *ptr) {
    atomic_fetch_add(&calls, 1);
    CHECK(semaphore_signal(ready) == KERN_SUCCESS);
    CHECK(semaphore_wait(release) == KERN_SUCCESS);
    if (ptr) *(int *)ptr = 7;
    atomic_store(&initialized, 7);
}
static void initialize(void) { blocking(NULL); }
static void destroy(void *ptr) {
    CHECK(ptr == (void *)(uintptr_t)23);
    CHECK(pthread_getspecific(key) == NULL);
    int n = atomic_fetch_add(&destructors, 1) + 1;
    if (n == 1) blocking(NULL);
    if (n < 4) CHECK(pthread_setspecific(key, ptr) == 0);
}
static int compare(const void *a, const void *b) {
    if (atomic_fetch_add(&comparisons, 1) == 0) blocking(NULL);
    return (*(const int *)a > *(const int *)b) - (*(const int *)a < *(const int *)b);
}
static void perform(int mode) {
    switch (mode) {
    case 0: CHECK(pthread_once(&once, initialize) == 0); break;
    case 1: _os_once(&os_once, NULL, blocking); break;
    case 2: {
        int *p = _os_alloc_once(&allocation, sizeof(int), blocking);
        CHECK(p && *p == 7);
        break;
    }
    case 3: case 4:
        CHECK(pthread_setspecific(key, (void *)(uintptr_t)23) == 0);
        if (mode == 4) pthread_exit((void *)(uintptr_t)17);
        break;
    case 5: {
        int a[] = {3, 1, 2};
        qsort(a, 3, sizeof(int), compare);
        CHECK(a[0] == 1 && a[1] == 2 && a[2] == 3);
        break;
    }
    case 6: {
        int a[] = {1, 2, 3}, needle = 2;
        CHECK(bsearch(&needle, a, 3, sizeof(int), compare) == a + 1);
        break;
    }
    }
}
static void *worker(void *arg) {
    perform((int)(uintptr_t)arg);
    return (void *)(uintptr_t)17;
}
static void *release_exit(void *unused) {
    (void)unused;
    for (int i = 0; i < 2; ++i) {
        CHECK(semaphore_wait(ready) == KERN_SUCCESS);
        CHECK(atomic_load(&initialized) == 0);
        CHECK(semaphore_signal(release) == KERN_SUCCESS);
    }
    return NULL;
}
static void exit_context(void *arg) {
    CHECK(arg == (void *)(uintptr_t)37);
    atomic_store(&initialized, 0);
    atomic_store(&calls, 0);
    blocking(NULL);
    printf("cxa_atexit initialized=%d calls=%d\n", atomic_load(&initialized), atomic_load(&calls));
}
static void exit_plain(void) {
    atomic_store(&initialized, 0);
    atomic_store(&calls, 0);
    blocking(NULL);
    CHECK(pthread_join(exit_worker, NULL) == 0);
    printf("atexit initialized=%d calls=%d\n", atomic_load(&initialized), atomic_load(&calls));
    CHECK(semaphore_destroy(mach_task_self(), ready) == KERN_SUCCESS);
    CHECK(semaphore_destroy(mach_task_self(), release) == KERN_SUCCESS);
}
int main(void) {
    const char *names[] = {"pthread_once", "os_once", "os_alloc_once", "tsd_return", "tsd_exit", "qsort", "bsearch"};
    CHECK(semaphore_create(mach_task_self(), &ready, SYNC_POLICY_FIFO, 0) == KERN_SUCCESS);
    CHECK(semaphore_create(mach_task_self(), &release, SYNC_POLICY_FIFO, 0) == KERN_SUCCESS);
    CHECK(pthread_key_create(&key, destroy) == 0);
    for (int mode = 0; mode < 7; ++mode) {
        atomic_store(&initialized, 0);
        atomic_store(&calls, 0);
        atomic_store(&destructors, 0);
        atomic_store(&comparisons, 0);
        pthread_t thread;
        CHECK(pthread_create(&thread, NULL, worker, (void *)(uintptr_t)mode) == 0);
        CHECK(semaphore_wait(ready) == KERN_SUCCESS);
        CHECK(atomic_load(&initialized) == 0 && atomic_load(&calls) == 1);
        CHECK(semaphore_signal(release) == KERN_SUCCESS);
        // A second once caller must see the finished initialization, including its allocation's contents.
        if (mode < 3) { perform(mode); CHECK(atomic_load(&initialized) == 7); }
        void *result = NULL;
        CHECK(pthread_join(thread, &result) == 0 && result == (void *)(uintptr_t)17);
        CHECK(atomic_load(&initialized) == 7 && atomic_load(&calls) == 1);
        CHECK(atomic_load(&destructors) == ((mode == 3 || mode == 4) ? 4 : 0));
        printf("%s initialized=%d calls=%d destructors=%d\n", names[mode], atomic_load(&initialized), atomic_load(&calls), atomic_load(&destructors));
    }
    CHECK(pthread_key_delete(key) == 0);
    CHECK(atexit(exit_plain) == 0);
    CHECK(__cxa_atexit(exit_context, (void *)(uintptr_t)37, NULL) == 0);
    CHECK(pthread_create(&exit_worker, NULL, release_exit, NULL) == 0);
    return 0;
}
