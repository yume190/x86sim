// Workloop handoffs through independent, workloop-targeted, main and main-targeted serial queues.
#include <CoreFoundation/CoreFoundation.h>
#include <dispatch/dispatch.h>
#include <stdatomic.h>
#include <stdio.h>

#define PAIRS 8
#define WAVES 8
#define JOBS 32

static dispatch_workloop_t first[PAIRS], second[PAIRS];
static dispatch_queue_t root_serial[PAIRS], targeted[PAIRS], main_targeted[PAIRS];
static atomic_int calls;
static atomic_ulong sum;
static atomic_int active_second[PAIRS], overlap;

static void record(unsigned value) {
    atomic_fetch_add(&calls, 1);
    atomic_fetch_add(&sum, value);
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    for (unsigned i = 0; i < PAIRS; ++i) {
        first[i] = dispatch_workloop_create("workhandoff.first");
        second[i] = dispatch_workloop_create("workhandoff.second");
        root_serial[i] = dispatch_queue_create("workhandoff.root", DISPATCH_QUEUE_SERIAL);
        targeted[i] = dispatch_queue_create_with_target("workhandoff.target", DISPATCH_QUEUE_SERIAL, (dispatch_queue_t)second[i]);
        main_targeted[i] = dispatch_queue_create_with_target("workhandoff.main", DISPATCH_QUEUE_SERIAL, dispatch_get_main_queue());
    }
    dispatch_group_t group = dispatch_group_create();
    unsigned long expected = 0;
    for (unsigned wave = 0; wave < WAVES; ++wave) {
        for (unsigned job = 0; job < JOBS; ++job) {
            unsigned pair = job % PAIRS, value = wave * JOBS + job + 1;
            expected += 6 * value;
            dispatch_group_enter(group);
            dispatch_async((dispatch_queue_t)first[pair], ^{
                record(value);
                dispatch_async_and_wait((dispatch_queue_t)second[pair], ^{
                    record(value);
                    if (atomic_fetch_add(&active_second[pair], 1)) atomic_store(&overlap, 1);
                    dispatch_sync(root_serial[pair], ^{ record(value); });
                    atomic_fetch_sub(&active_second[pair], 1);
                });
                dispatch_group_leave(group);
            });
            dispatch_group_async(group, dispatch_get_global_queue(QOS_CLASS_DEFAULT, 0), ^{
                dispatch_sync(targeted[pair], ^{
                    record(value);
                    if (atomic_fetch_add(&active_second[pair], 1)) atomic_store(&overlap, 1);
                    dispatch_sync(dispatch_get_main_queue(), ^{ record(value); });
                    atomic_fetch_sub(&active_second[pair], 1);
                });
                dispatch_sync(main_targeted[pair], ^{ record(value); });
            });
        }
        while (dispatch_group_wait(group, DISPATCH_TIME_NOW) != 0)
            CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.001, true);
    }
    int count = atomic_load(&calls);
    unsigned long total = atomic_load(&sum);
    int concurrent = atomic_load(&overlap);
    printf("workloop handoffs: calls=%d expected=%d sum=%lu expected=%lu overlap=%d\n", count, WAVES * JOBS * 6, total, expected, concurrent);
    dispatch_release(group);
    for (unsigned i = 0; i < PAIRS; ++i) {
        dispatch_release(targeted[i]);
        dispatch_release(root_serial[i]);
        dispatch_release(main_targeted[i]);
        dispatch_release(first[i]);
        dispatch_release(second[i]);
    }
    return count == WAVES * JOBS * 6 && total == expected && !concurrent ? 0 : 1;
}
