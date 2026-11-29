#include <errno.h>
#include <mach/mach_time.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

#define CHECK(e) do { if (!(e)) { fprintf(stderr, "line %d: %s errno=%d\n", __LINE__, #e, errno); exit(1); } } while (0)
extern uint64_t __thread_selfusage(void);
extern int thread_selfcounts(uint32_t, void *, size_t);
struct counts { uint64_t instructions, cycles, user, system; };
static mach_timebase_info_data_t timebase;
static uint64_t ns(uint64_t ticks) { return ticks * timebase.numer / timebase.denom; }
static uint64_t cpu(void) {
    struct timespec t;
    CHECK(clock_gettime(CLOCK_THREAD_CPUTIME_ID, &t) == 0);
    return (uint64_t)t.tv_sec * 1000000000 + t.tv_nsec;
}
static uint64_t wall(void) { return ns(mach_absolute_time()); }
static volatile uint64_t checksum;
static void burn(uint64_t duration) {
    uint64_t start = cpu(), timeout = wall() + 3000000000;
    while (cpu() - start < duration) {
        for (unsigned i=0;i<20000;++i) checksum = checksum * 1664525 + 1013904223;
        CHECK(wall() < timeout);
    }
}
static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t cv = PTHREAD_COND_INITIALIZER;
static int warmed, go;
static uint64_t busy_cpu, busy_wall, sleep_cpu, sleep_wall;
static void *busy(void *unused) {
    (void)unused;
    burn(2000000);
    pthread_mutex_lock(&mu);
    warmed = 1; pthread_cond_broadcast(&cv);
    while (!go) pthread_cond_wait(&cv, &mu);
    pthread_mutex_unlock(&mu);
    uint64_t c = cpu(), w = wall();
    burn(40000000);
    busy_cpu = cpu() - c; busy_wall = wall() - w;
    return NULL;
}
static void *sleeper(void *unused) {
    (void)unused;
    usleep(1000); (void)cpu();
    pthread_mutex_lock(&mu);
    while (!warmed) pthread_cond_wait(&cv, &mu);
    go = 1; pthread_cond_broadcast(&cv);
    pthread_mutex_unlock(&mu);
    uint64_t c = cpu(), w = wall();
    usleep(120000);
    sleep_cpu = cpu() - c; sleep_wall = wall() - w;
    return NULL;
}
int main(void) {
    CHECK(mach_timebase_info(&timebase) == 0);
    (void)cpu(); (void)__thread_selfusage();
    uint64_t a = ns(__thread_selfusage()), b = cpu(), c = ns(__thread_selfusage());
    CHECK(a <= b && b <= c + 1000000);
    burn(10000000);
    uint64_t d = ns(__thread_selfusage());
    CHECK(d > c && d - c >= 5000000);
    puts("usage/clock monotonic and Mach timebase consistent");

    pthread_t t[2];
    CHECK(pthread_create(&t[0], NULL, busy, NULL) == 0);
    CHECK(pthread_create(&t[1], NULL, sleeper, NULL) == 0);
    CHECK(pthread_join(t[0], NULL) == 0 && pthread_join(t[1], NULL) == 0);
    CHECK(busy_cpu >= 30000000 && busy_cpu <= busy_wall + 10000000);
    CHECK(sleep_wall >= 80000000 && sleep_cpu < busy_cpu / 4 + 10000000);
    puts("busy CPU positive and bounded by wall; sleeping pthread excludes other pthread CPU");

    struct counts first, second;
    CHECK(thread_selfcounts(3, &first, sizeof(first)) == 0);
    burn(5000000);
    CHECK(thread_selfcounts(3, &second, sizeof(second)) == 0);
    CHECK(second.user + second.system > first.user + first.system);
    CHECK(ns(second.user + second.system) <= cpu() + 5000000);
    unsigned char truncated[48]; memset(truncated, 0xa5, sizeof(truncated));
    CHECK(thread_selfcounts(3, truncated, 8) == 0);
    for (unsigned i=8;i<sizeof(truncated);++i) CHECK(truncated[i] == 0xa5);
    CHECK(thread_selfcounts(3, NULL, 0) == 0);
    errno = 0; CHECK(thread_selfcounts(3, NULL, 8) == -1 && errno == EFAULT);
    errno = 0; CHECK(thread_selfcounts(UINT32_MAX, truncated, sizeof(truncated)) == -1 && errno == ENOTSUP);
    puts("selfcounts CPU monotonic; bounded copy; EFAULT/ENOTSUP");
    return 0;
}
