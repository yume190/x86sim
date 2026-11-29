// Serial dispatch_sync chains under workqueue churn must preserve each live pthread's Mach identity.
#include <dispatch/dispatch.h>
#include <mach/mach.h>
#include <pthread.h>
#include <stdatomic.h>
#include <stdio.h>

#define JOBS 8
#define WAVES 8
#define STEPS 32

static dispatch_queue_t outer[4], inner[4];
static mach_port_t active[JOBS];
static pthread_mutex_t guard = PTHREAD_MUTEX_INITIALIZER;
static atomic_int failures, calls;

static void enter(int index, mach_port_t port) {
    pthread_mutex_lock(&guard);
    for (int i = 0; i < JOBS; ++i) {
        if (active[i] != MACH_PORT_NULL && active[i] == port) atomic_fetch_add(&failures, 1);
    }
    active[index] = port;
    pthread_mutex_unlock(&guard);
}

static void leave(int index) {
    pthread_mutex_lock(&guard);
    active[index] = MACH_PORT_NULL;
    pthread_mutex_unlock(&guard);
}

int main(void) {
    for (int i = 0; i < 4; ++i) {
        outer[i] = dispatch_queue_create("dispatchsync.outer", DISPATCH_QUEUE_SERIAL);
        inner[i] = dispatch_queue_create("dispatchsync.inner", DISPATCH_QUEUE_SERIAL);
    }
    dispatch_group_t group = dispatch_group_create();
    for (int wave = 0; wave < WAVES; ++wave) {
        for (int job = 0; job < JOBS; ++job) {
            dispatch_group_async(group, dispatch_get_global_queue(QOS_CLASS_DEFAULT, 0), ^{
                mach_port_t port = pthread_mach_thread_np(pthread_self());
                enter(job, port);
                for (int step = 0; step < STEPS; ++step) {
                    dispatch_sync(outer[job % 4], ^{
                        dispatch_sync(inner[job % 4], ^{
                            atomic_fetch_add(&calls, 1);
                        });
                    });
                    if (pthread_mach_thread_np(pthread_self()) != port) atomic_fetch_add(&failures, 1);
                }
                leave(job);
            });
        }
        dispatch_group_wait(group, DISPATCH_TIME_FOREVER);
    }
    int count = atomic_load(&calls), errors = atomic_load(&failures);
    printf("dispatch sync chains: calls=%d expected=%d errors=%d\n", count, JOBS * WAVES * STEPS, errors);
    dispatch_release(group);
    for (int i = 0; i < 4; ++i) {
        dispatch_release(outer[i]);
        dispatch_release(inner[i]);
    }
    return count == JOBS * WAVES * STEPS && errors == 0 ? 0 : 1;
}
