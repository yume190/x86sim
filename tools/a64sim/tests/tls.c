#include <dispatch/dispatch.h>
#include <errno.h>
#include <limits.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

#define CHECK(e) do { if (!(e)) { fprintf(stderr, "line %d: %s\n", __LINE__, #e); exit(1); } } while (0)
#define KEYS 320
#define CALLBACKS 512
#define TIMERS 16
extern void _pthread_setspecific_static(unsigned long, void *);
extern unsigned long _pthread_qos_class_encode(unsigned int, int, unsigned long);
extern unsigned int _pthread_qos_class_decode(unsigned long, int *, unsigned long *);

static pthread_key_t keys[KEYS], reset_key, deleted_key, work_key;
static pthread_mutex_t mutex = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t cond = PTHREAD_COND_INITIALIZER;
static unsigned ready, go;
static _Atomic unsigned resets, deleted_destructors;

static void reset_destructor(void *value) {
    CHECK(value == (void *)1);
    atomic_fetch_add(&resets, 1);
    CHECK(pthread_setspecific(reset_key, value) == 0);
}
static void deleted_destructor(void *value) {
    (void)value;
    atomic_fetch_add(&deleted_destructors, 1);
}
static void *worker(void *arg) {
    uintptr_t id = (uintptr_t)arg;
    for (unsigned i = 0; i < KEYS; ++i)
        CHECK(pthread_setspecific(keys[i], (void *)(id * 1000 + i + 1)) == 0);
    CHECK(pthread_setspecific(reset_key, (void *)1) == 0);
    CHECK(pthread_setspecific(deleted_key, (void *)1) == 0);
    pthread_mutex_lock(&mutex);
    ++ready;
    pthread_cond_broadcast(&cond);
    while (!go) pthread_cond_wait(&cond, &mutex);
    pthread_mutex_unlock(&mutex);
    for (unsigned i = 0; i < KEYS; ++i)
        CHECK(pthread_getspecific(keys[i]) == (void *)(id * 1000 + i + 1));
    if (id == 2) pthread_exit((void *)22);
    return (void *)11;
}

static struct { pthread_t thread; uintptr_t value; } work_threads[CALLBACKS + TIMERS];
static unsigned work_thread_count, work_calls, reused;
static void work(void *unused) {
    (void)unused;
    pthread_t self = pthread_self();
    pthread_mutex_lock(&mutex);
    unsigned i;
    for (i = 0; i < work_thread_count; ++i)
        if (pthread_equal(work_threads[i].thread, self)) break;
    if (i == work_thread_count) {
        CHECK(i < CALLBACKS + TIMERS);
        work_threads[i].thread = self;
        ++work_thread_count;
    } else {
        ++reused;
    }
    CHECK((uintptr_t)pthread_getspecific(work_key) == work_threads[i].value);
    for (unsigned k = 0; k < KEYS; ++k) {
        uintptr_t expected = work_threads[i].value ? (work_threads[i].value << 10) + k + 1 : 0;
        CHECK((uintptr_t)pthread_getspecific(keys[k]) == expected);
    }
    ++work_threads[i].value;
    CHECK(pthread_setspecific(work_key, (void *)work_threads[i].value) == 0);
    for (unsigned k = 0; k < KEYS; ++k)
        CHECK(pthread_setspecific(keys[k], (void *)((work_threads[i].value << 10) + k + 1)) == 0);
    CHECK((uintptr_t)pthread_getspecific(work_key) == work_threads[i].value);
    ++work_calls;
    pthread_mutex_unlock(&mutex);
}

static dispatch_source_t timer_source;
static dispatch_semaphore_t timer_done;
static unsigned timer_calls;
static void timer_event(void *unused) {
    (void)unused;
    if (timer_calls == TIMERS) return;
    work(NULL);
    if (++timer_calls == TIMERS) dispatch_source_cancel(timer_source);
}
static void timer_cancel(void *unused) {
    (void)unused;
    dispatch_semaphore_signal(timer_done);
}

static uint64_t mix(uint64_t digest, uint64_t value) {
    return (digest ^ value) * UINT64_C(1099511628211);
}
int main(void) {
    for (unsigned i = 0; i < KEYS; ++i) {
        CHECK(pthread_key_create(&keys[i], NULL) == 0);
        CHECK(pthread_setspecific(keys[i], (void *)(uintptr_t)(10000 + i)) == 0);
    }
    CHECK(pthread_key_create(&reset_key, reset_destructor) == 0);
    CHECK(pthread_key_create(&deleted_key, deleted_destructor) == 0);
    CHECK(pthread_key_create(&work_key, NULL) == 0);
    pthread_t threads[2];
    CHECK(pthread_create(&threads[0], NULL, worker, (void *)1) == 0);
    CHECK(pthread_create(&threads[1], NULL, worker, (void *)2) == 0);
    pthread_mutex_lock(&mutex);
    while (ready != 2) pthread_cond_wait(&cond, &mutex);
    CHECK(pthread_key_delete(deleted_key) == 0);
    go = 1;
    pthread_cond_broadcast(&cond);
    pthread_mutex_unlock(&mutex);
    void *results[2];
    CHECK(pthread_join(threads[0], &results[0]) == 0);
    CHECK(pthread_join(threads[1], &results[1]) == 0);
    CHECK(results[0] == (void *)11 && results[1] == (void *)22);
    for (unsigned i = 0; i < KEYS; ++i)
        CHECK(pthread_getspecific(keys[i]) == (void *)(uintptr_t)(10000 + i));
    printf("TLS keys=%d threads=2 isolated=1 join=33\n", KEYS);
    CHECK(atomic_load(&resets) == 2 * PTHREAD_DESTRUCTOR_ITERATIONS);
    CHECK(atomic_load(&deleted_destructors) == 0);
    printf("destructors reset=%u deleted=%u\n", atomic_load(&resets), atomic_load(&deleted_destructors));

    void *saved = pthread_getspecific(4);
    _pthread_setspecific_static(4, (void *)(uintptr_t)0x1234);
    void *changed = pthread_getspecific(4);
    _pthread_setspecific_static(4, saved);
    CHECK(changed == (void *)(uintptr_t)0x1234);
    puts("static TLS round trip");

    const unsigned classes[] = {0, 5, 9, 17, 21, 25, 33};
    const int priorities[] = {0, -1, -15};
    const unsigned long flag_values[] = {0, 0x80000000UL};
    uint64_t digest = UINT64_C(1469598103934665603);
    unsigned cases = 0;
    for (unsigned q = 0; q < sizeof(classes) / sizeof(*classes); ++q)
        for (unsigned p = 0; p < sizeof(priorities) / sizeof(*priorities); ++p)
            for (unsigned f = 0; f < sizeof(flag_values) / sizeof(*flag_values); ++f) {
                unsigned long pp = _pthread_qos_class_encode(classes[q], priorities[p], flag_values[f]);
                struct { int value; unsigned guard; } rel = {-999, 0x87654321};
                struct { unsigned long value, guard; } flags = {~0UL, 0x12345678};
                unsigned decoded = _pthread_qos_class_decode(pp, &rel.value, &flags.value);
                CHECK(rel.guard == 0x87654321 && flags.guard == 0x12345678);
                CHECK(_pthread_qos_class_decode(pp, NULL, NULL) == decoded);
                if (classes[q]) CHECK(decoded == classes[q] && rel.value == priorities[p] && flags.value == flag_values[f]);
                digest = mix(mix(mix(mix(digest, pp), decoded), (uint32_t)rel.value), flags.value);
                ++cases;
            }
    printf("QoS cases=%u digest=%016llx\n", cases, (unsigned long long)digest);

    CHECK(work_key >= 512);
    dispatch_group_t group = dispatch_group_create();
    for (unsigned wave = 0; wave < 4; ++wave) {
        for (unsigned i = 0; i < CALLBACKS / 4; ++i)
            dispatch_group_async_f(group, dispatch_get_global_queue(QOS_CLASS_DEFAULT, 0), NULL, work);
        CHECK(dispatch_group_wait(group, DISPATCH_TIME_FOREVER) == 0);
        usleep(5000);
    }
    CHECK(work_calls == CALLBACKS && reused != 0);
    timer_done = dispatch_semaphore_create(0);
    dispatch_queue_t timer_queue = dispatch_queue_create("a64sim.tls.timer", DISPATCH_QUEUE_SERIAL);
    timer_source = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, timer_queue);
    CHECK(timer_source != NULL);
    dispatch_source_set_event_handler_f(timer_source, timer_event);
    dispatch_source_set_cancel_handler_f(timer_source, timer_cancel);
    dispatch_source_set_timer(timer_source, dispatch_time(DISPATCH_TIME_NOW, NSEC_PER_MSEC), NSEC_PER_MSEC, 0);
    dispatch_resume(timer_source);
    CHECK(dispatch_semaphore_wait(timer_done, dispatch_time(DISPATCH_TIME_NOW, 10 * NSEC_PER_SEC)) == 0);
    CHECK(timer_calls == TIMERS && work_calls == CALLBACKS + TIMERS);
    printf("workqueue calls=%d timers=%u isolated=1 reused=1\n", CALLBACKS, timer_calls);
    CHECK(pthread_setspecific((pthread_key_t)-1, (void *)1) == EINVAL);
    puts("invalid TLS setter=EINVAL");
    for (unsigned i = 0; i < KEYS; ++i) CHECK(pthread_key_delete(keys[i]) == 0);
    CHECK(pthread_key_delete(reset_key) == 0 && pthread_key_delete(work_key) == 0);
    return 0;
}
