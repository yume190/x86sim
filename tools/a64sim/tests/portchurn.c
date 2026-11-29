#include <mach/mach.h>
#include <mach/mig.h>
#include <mach/notify.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>

#define CHECK(e) do { if (!(e)) { fprintf(stderr, "line %d: %s\n", __LINE__, #e); exit(1); } } while (0)
static mach_port_t receive_port(int send) {
    mach_port_t p = 0;
    CHECK(mach_port_allocate(mach_task_self(), MACH_PORT_RIGHT_RECEIVE, &p) == KERN_SUCCESS);
    if (send) CHECK(mach_port_insert_right(mach_task_self(), p, p, MACH_MSG_TYPE_MAKE_SEND) == KERN_SUCCESS);
    return p;
}
struct packet { mach_msg_header_t h; mach_msg_body_t body; mach_msg_port_descriptor_t port; mach_msg_max_trailer_t trailer; };
static void send_refs(mach_port_t port, mach_port_urefs_t wanted) {
    mach_port_urefs_t refs = 0;
    CHECK(mach_port_get_refs(mach_task_self(), port, MACH_PORT_RIGHT_SEND, &refs) == KERN_SUCCESS);
    CHECK(refs == wanted);
}
static int notification_id(mach_port_t notify) {
    union { mach_msg_header_t header; unsigned char bytes[256]; } message = {0};
    CHECK(mach_msg(&message.header, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof message, notify, 1000, 0) == KERN_SUCCESS);
    return message.header.msgh_id;
}
static void send_possible_notifications(void) {
    mach_port_t port = receive_port(1), inbox = receive_port(1), notify = receive_port(0), previous = 0;
    CHECK(mach_port_request_notification(mach_task_self(), port, MACH_NOTIFY_SEND_POSSIBLE, 0, notify,
        MACH_MSG_TYPE_MAKE_SEND_ONCE, &previous) == KERN_SUCCESS);
    CHECK(previous == MACH_PORT_NULL);
    union { mach_msg_header_t header; unsigned char bytes[256]; } empty = {0};
    CHECK(mach_msg(&empty.header, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof empty, notify, 0, 0) == MACH_RCV_TIMED_OUT);
    CHECK(mach_port_request_notification(mach_task_self(), port, MACH_NOTIFY_SEND_POSSIBLE, 0, notify,
        MACH_MSG_TYPE_MAKE_SEND_ONCE, &previous) == KERN_SUCCESS);
    CHECK(previous != MACH_PORT_NULL);
    CHECK(mach_port_deallocate(mach_task_self(), previous) == KERN_SUCCESS);
    CHECK(notification_id(notify) == MACH_NOTIFY_SEND_ONCE);
    CHECK(mach_port_request_notification(mach_task_self(), port, MACH_NOTIFY_SEND_POSSIBLE, 1, notify,
        MACH_MSG_TYPE_MAKE_SEND_ONCE, &previous) == KERN_SUCCESS);
    CHECK(previous != MACH_PORT_NULL);
    CHECK(mach_port_deallocate(mach_task_self(), previous) == KERN_SUCCESS);
    int first = notification_id(notify), second = notification_id(notify);
    CHECK((first == MACH_NOTIFY_SEND_POSSIBLE && second == MACH_NOTIFY_SEND_ONCE) ||
        (second == MACH_NOTIFY_SEND_POSSIBLE && first == MACH_NOTIFY_SEND_ONCE));
    CHECK(mach_port_request_notification(mach_task_self(), port, MACH_NOTIFY_SEND_POSSIBLE, 0, MACH_PORT_NULL,
        MACH_MSG_TYPE_MOVE_SEND_ONCE, &previous) == KERN_SUCCESS);
    CHECK(previous == MACH_PORT_NULL);
    CHECK(mach_port_request_notification(mach_task_self(), port, MACH_NOTIFY_SEND_POSSIBLE, 0, notify,
        MACH_MSG_TYPE_MAKE_SEND_ONCE, &previous) == KERN_SUCCESS);
    struct packet moved = {0};
    moved.h.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0) | MACH_MSGH_BITS_COMPLEX;
    moved.h.msgh_size = offsetof(struct packet, trailer);
    moved.h.msgh_remote_port = inbox;
    moved.body.msgh_descriptor_count = 1;
    moved.port.name = port;
    moved.port.disposition = MACH_MSG_TYPE_MOVE_RECEIVE;
    moved.port.type = MACH_MSG_PORT_DESCRIPTOR;
    CHECK(mach_msg(&moved.h, MACH_SEND_MSG, moved.h.msgh_size, 0, 0, 0, 0) == KERN_SUCCESS);
    CHECK(mach_port_deallocate(mach_task_self(), port) == KERN_SUCCESS);
    CHECK(notification_id(notify) == MACH_NOTIFY_PORT_DELETED);
    CHECK(mach_msg(&moved.h, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof moved, inbox, 1000, 0) == KERN_SUCCESS);
    mach_msg_destroy(&moved.h);
    CHECK(mach_port_mod_refs(mach_task_self(), notify, MACH_PORT_RIGHT_RECEIVE, -1) == KERN_SUCCESS);
    CHECK(mach_port_mod_refs(mach_task_self(), inbox, MACH_PORT_RIGHT_RECEIVE, -1) == KERN_SUCCESS);
    CHECK(mach_port_deallocate(mach_task_self(), inbox) == KERN_SUCCESS);
    puts("send-possible: unarmed quiet; replace/arm/cancel/port-deleted correct");
}
static void copied_send_rights(void) {
    mach_port_t port = receive_port(1), inbox = receive_port(1), notify = receive_port(0), previous = 0;
    CHECK(mach_port_request_notification(mach_task_self(), port, MACH_NOTIFY_NO_SENDERS, 1, notify,
        MACH_MSG_TYPE_MAKE_SEND_ONCE, &previous) == KERN_SUCCESS);
    CHECK(previous == MACH_PORT_NULL);
    const unsigned dispositions[] = {MACH_MSG_TYPE_COPY_SEND, MACH_MSG_TYPE_MAKE_SEND, MACH_MSG_TYPE_MOVE_SEND};
    for (unsigned mode = 0; mode < 3; mode++) {
        for (unsigned i = 0; i < 128; i++) {
            struct packet message = {0};
            if (dispositions[mode] == MACH_MSG_TYPE_MOVE_SEND)
                CHECK(mach_port_mod_refs(mach_task_self(), port, MACH_PORT_RIGHT_SEND, 1) == KERN_SUCCESS);
            message.h.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0) | MACH_MSGH_BITS_COMPLEX;
            message.h.msgh_size = offsetof(struct packet, trailer);
            message.h.msgh_remote_port = inbox;
            message.body.msgh_descriptor_count = 1;
            message.port.name = port;
            message.port.disposition = dispositions[mode];
            message.port.type = MACH_MSG_PORT_DESCRIPTOR;
            CHECK(mach_msg(&message.h, MACH_SEND_MSG, message.h.msgh_size, 0, 0, 0, 0) == KERN_SUCCESS);
            send_refs(port, 1);
            CHECK(mach_msg(&message.h, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof message, inbox, 1000, 0) == KERN_SUCCESS);
            CHECK(message.port.name == port);
            send_refs(port, 2);
            mach_msg_destroy(&message.h);
            send_refs(port, 1);
            send_refs(inbox, 1);
            mach_port_type_t type = 0;
            CHECK(mach_port_type(mach_task_self(), port, &type) == KERN_SUCCESS);
            CHECK((type & (MACH_PORT_TYPE_SEND | MACH_PORT_TYPE_RECEIVE)) == (MACH_PORT_TYPE_SEND | MACH_PORT_TYPE_RECEIVE));
        }
    }
    for (unsigned mode = 0; mode < 2; mode++) {
        struct packet unsent = {0};
        unsent.h.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_MOVE_SEND_ONCE, 0) | MACH_MSGH_BITS_COMPLEX;
        unsent.h.msgh_size = offsetof(struct packet, trailer);
        unsent.h.msgh_remote_port = MACH_PORT_DEAD;
        unsent.body.msgh_descriptor_count = 1;
        unsent.port.name = port;
        unsent.port.disposition = dispositions[mode];
        unsent.port.type = MACH_MSG_PORT_DESCRIPTOR;
        CHECK(mach_msg(&unsent.h, MACH_SEND_MSG, unsent.h.msgh_size, 0, 0, 0, 0) == MACH_SEND_INVALID_DEST);
        mach_msg_destroy(&unsent.h);
        send_refs(port, 1);
    }
    puts("unsent COPY_SEND/MAKE_SEND destroys preserve the original send right");
    union { mach_no_senders_notification_t note; unsigned char bytes[256]; } message = {0};
    CHECK(mach_msg(&message.note.not_header, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof message, notify, 0, 0) == MACH_RCV_TIMED_OUT);
    CHECK(mach_port_deallocate(mach_task_self(), port) == KERN_SUCCESS);
    CHECK(mach_msg(&message.note.not_header, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof message, notify, 1000, 0) == KERN_SUCCESS);
    CHECK(message.note.not_header.msgh_id == MACH_NOTIFY_NO_SENDERS);
    printf("send copies: 128 COPY_SEND/MAKE_SEND/MOVE_SEND destroys preserve rights; no-senders count=%u\n", message.note.not_count);
    CHECK(mach_port_mod_refs(mach_task_self(), port, MACH_PORT_RIGHT_RECEIVE, -1) == KERN_SUCCESS);
    CHECK(mach_port_mod_refs(mach_task_self(), notify, MACH_PORT_RIGHT_RECEIVE, -1) == KERN_SUCCESS);
    CHECK(mach_port_mod_refs(mach_task_self(), inbox, MACH_PORT_RIGHT_RECEIVE, -1) == KERN_SUCCESS);
    CHECK(mach_port_deallocate(mach_task_self(), inbox) == KERN_SUCCESS);
}
static void in_transit_dead_right(void) {
    mach_port_t p = receive_port(1), inbox = receive_port(1);
    struct packet m = {0};
    m.h.msgh_bits = MACH_MSGH_BITS(MACH_MSG_TYPE_COPY_SEND, 0) | MACH_MSGH_BITS_COMPLEX;
    m.h.msgh_size = offsetof(struct packet, trailer);
    m.h.msgh_remote_port = inbox;
    m.body.msgh_descriptor_count = 1;
    m.port.name = p;
    m.port.disposition = MACH_MSG_TYPE_COPY_SEND;
    m.port.type = MACH_MSG_PORT_DESCRIPTOR;
    CHECK(mach_msg(&m.h, MACH_SEND_MSG, m.h.msgh_size, 0, 0, 0, 0) == KERN_SUCCESS);
    CHECK(mach_port_mod_refs(mach_task_self(), p, MACH_PORT_RIGHT_RECEIVE, -1) == KERN_SUCCESS);
    for (int i = 0; i < 64; i++) {
        mach_port_t other = receive_port(0);
        CHECK(mach_port_mod_refs(mach_task_self(), other, MACH_PORT_RIGHT_RECEIVE, -1) == KERN_SUCCESS);
    }
    CHECK(mach_msg(&m.h, MACH_RCV_MSG | MACH_RCV_TIMEOUT, 0, sizeof m, inbox, 1000, 0) == KERN_SUCCESS);
    CHECK(m.port.name == MACH_PORT_DEAD);
    CHECK(mach_port_deallocate(mach_task_self(), p) == KERN_SUCCESS);
    CHECK(mach_port_mod_refs(mach_task_self(), inbox, MACH_PORT_RIGHT_RECEIVE, -1) == KERN_SUCCESS);
    CHECK(mach_port_deallocate(mach_task_self(), inbox) == KERN_SUCCESS);
    puts("in-transit send right becomes dead after receive destruction");
}
int main(void) {
    in_transit_dead_right();
    copied_send_rights();
    send_possible_notifications();
    for (int round = 1; round <= 3; round++) {
        for (int i = 0; i < 2048; i++) {
            mach_port_t p = receive_port(1);
            CHECK(mach_port_mod_refs(mach_task_self(), p, MACH_PORT_RIGHT_SEND, -1) == KERN_SUCCESS);
            CHECK(mach_port_mod_refs(mach_task_self(), p, MACH_PORT_RIGHT_RECEIVE, -1) == KERN_SUCCESS);
            mach_port_options_t options = {0};
            CHECK(mach_port_construct(mach_task_self(), &options, 0, &p) == KERN_SUCCESS);
            CHECK(mach_port_destruct(mach_task_self(), p, 0, 0) == KERN_SUCCESS);
            mach_port_t reply = mig_get_reply_port();
            CHECK(reply != 0);
            mig_dealloc_reply_port(reply);
        }
        printf("port lifecycle round %d: allocate/mod_refs/destruct/MIG reply OK\n", round);
    }
    return 0;
}
