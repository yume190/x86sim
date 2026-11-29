// a64sim test: guest threads. pthread_create/join, a contended mutex, a condition variable, os_unfair_lock,
// libdispatch (global queues on the workqueue, a serial queue, groups, semaphores, dispatch_after) and sleeping.
// Prints only results that do not depend on scheduling.
#include <dispatch/dispatch.h>
#include <os/lock.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>
#include <unistd.h>

static pthread_mutex_t mu = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t cv = PTHREAD_COND_INITIALIZER;
static long counter, ready;
static os_unfair_lock ul = OS_UNFAIR_LOCK_INIT;
static long ucounter;

static void *adder(void *arg) {
    for (int i = 0; i < 100000; i++) {
        pthread_mutex_lock(&mu);
        counter++;
        pthread_mutex_unlock(&mu);
        os_unfair_lock_lock(&ul);
        ucounter++;
        os_unfair_lock_unlock(&ul);
    }
    return (void *)((long)arg * 10);
}

static void *waiter(void *arg) {
    pthread_mutex_lock(&mu);
    while (!ready) pthread_cond_wait(&cv, &mu);
    long r = ready;
    pthread_mutex_unlock(&mu);
    return (void *)(r + 1);
}

int main(void) {
    pthread_t t[4];
    for (long i = 0; i < 4; i++) pthread_create(&t[i], NULL, adder, (void *)i);
    long sum = 0;
    for (int i = 0; i < 4; i++) {
        void *r;
        pthread_join(t[i], &r);
        sum += (long)r;
    }
    printf("pthread: counter=%ld unfair=%ld joined=%ld\n", counter, ucounter, sum);

    pthread_t w;
    pthread_create(&w, NULL, waiter, NULL);
    usleep(20000);
    pthread_mutex_lock(&mu);
    ready = 41;
    pthread_cond_signal(&cv);
    pthread_mutex_unlock(&mu);
    void *wr;
    pthread_join(w, &wr);
    printf("cond: %ld\n", (long)wr);

    __block _Atomic long total = 0;
    dispatch_group_t g = dispatch_group_create();
    for (int i = 1; i <= 100; i++)
        dispatch_group_async(g, dispatch_get_global_queue(QOS_CLASS_DEFAULT, 0), ^{ atomic_fetch_add(&total, i); });
    dispatch_group_wait(g, DISPATCH_TIME_FOREVER);
    printf("dispatch group: %ld\n", (long)total);

    dispatch_queue_t q = dispatch_queue_create("a64sim.serial", DISPATCH_QUEUE_SERIAL);
    __block long order = 0;
    for (int i = 0; i < 10; i++) dispatch_async(q, ^{ order = order * 10 + i % 10; });
    dispatch_sync(q, ^{});
    printf("serial queue: %ld\n", order);

    dispatch_semaphore_t s = dispatch_semaphore_create(0);
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 30 * NSEC_PER_MSEC), dispatch_get_global_queue(0, 0), ^{
        dispatch_semaphore_signal(s);
    });
    long timed_out = dispatch_semaphore_wait(s, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC));
    printf("dispatch_after + semaphore: %s\n", timed_out ? "timed out" : "signalled");
    return 0;
}
