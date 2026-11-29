#include <dispatch/dispatch.h>
#include <mach/mach.h>
#include <mach/mig.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>

#define CHECK(e) do { if (!(e)) { fprintf(stderr, "line %d: %s\n", __LINE__, #e); exit(1); } } while (0)
static void check_reply(pthread_key_t key) {
    mach_port_t reply = mig_get_reply_port();
    mach_port_type_t type = 0;
    CHECK(mach_port_type(mach_task_self(), reply, &type) == KERN_SUCCESS);
    CHECK((type & MACH_PORT_TYPE_RECEIVE) != 0);
    mach_port_t cached = (mach_port_t)(uintptr_t)pthread_getspecific(key);
    CHECK(cached == 0 || cached == reply);
    CHECK(pthread_setspecific(key, (void *)(uintptr_t)reply) == 0);
}
int main(void) {
    pthread_key_t key;
    CHECK(pthread_key_create(&key, NULL) == 0);
    dispatch_queue_t queue = dispatch_queue_create("workchurn", DISPATCH_QUEUE_SERIAL);
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    for (int round = 1; round <= 3; round++) {
        __block unsigned calls = 0;
        dispatch_source_t timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, queue);
        CHECK(timer != NULL);
        dispatch_source_set_timer(timer, dispatch_time(DISPATCH_TIME_NOW, 1000000), 1000000, 0);
        dispatch_source_set_event_handler(timer, ^{
            CHECK(!pthread_main_np());
            check_reply(key);
            if (++calls == 128) {
                dispatch_source_cancel(timer);
                dispatch_semaphore_signal(done);
            }
        });
        dispatch_resume(timer);
        CHECK(dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 10000000000LL)) == 0);
        CHECK(calls == 128);
        dispatch_release(timer);
        printf("workqueue timer round %d: 128 callbacks, reply cache intact\n", round);
    }
    for (int round = 1; round <= 3; round++) {
        dispatch_workloop_t workloop = dispatch_workloop_create("workchurn.workloop");
        CHECK(workloop != NULL);
        dispatch_queue_t serial = dispatch_queue_create("workchurn.workloop.serial", DISPATCH_QUEUE_SERIAL);
        dispatch_set_target_queue(serial, (dispatch_queue_t)workloop);
        __block unsigned calls = 0;
        for (unsigned i = 0; i < 128; i++) {
            dispatch_async(serial, ^{ check_reply(key); calls++; });
            dispatch_sync(serial, ^{ check_reply(key); if (i % 16 == 0) CHECK(usleep(1000) == 0); });
        }
        CHECK(calls == 128);
        mach_port_t inbox = MACH_PORT_NULL;
        CHECK(mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &inbox) == KERN_SUCCESS);
        CHECK(mach_port_insert_right(mach_task_self(), inbox, inbox, MACH_MSG_TYPE_MAKE_SEND) == KERN_SUCCESS);
        dispatch_source_t source = dispatch_source_create(DISPATCH_SOURCE_TYPE_MACH_RECV, inbox, 0, serial);
        CHECK(source != NULL);
        __block unsigned messages = 0;
        dispatch_source_set_event_handler(source, ^{
            struct { mach_msg_header_t header; mach_msg_trailer_t trailer; } message = {0};
            CHECK(mach_msg(&message.header, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof message, inbox, 0, 0) == KERN_SUCCESS);
            CHECK(message.header.msgh_id == (int)messages);
            check_reply(key);
            messages++;
            dispatch_semaphore_signal(done);
        });
        dispatch_resume(source);
        for (unsigned i = 0; i < 128; i++) {
            mach_msg_header_t message = {0};
            message.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0);
            message.msgh_size = sizeof message;
            message.msgh_remote_port = inbox;
            message.msgh_id = i;
            CHECK(mach_msg(&message, MACH_SEND_MSG, sizeof message, 0, 0, 0, 0) == KERN_SUCCESS);
            CHECK(dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 10000000000LL)) == 0);
        }
        CHECK(messages == 128);
        dispatch_source_cancel(source);
        dispatch_sync(serial, ^{});
        dispatch_release(source);
        CHECK(mach_port_mod_refs(mach_task_self(), inbox, MACH_PORT_RIGHT_RECEIVE, -1) == KERN_SUCCESS);
        CHECK(mach_port_deallocate(mach_task_self(), inbox) == KERN_SUCCESS);
        dispatch_release(serial);
        dispatch_release(workloop);
        printf("workloop round %d: 128 async/sync handoffs and Mach receives, reply cache intact\n", round);
    }
    dispatch_release(done);
    dispatch_release(queue);
    CHECK(pthread_key_delete(key) == 0);
    return 0;
}
