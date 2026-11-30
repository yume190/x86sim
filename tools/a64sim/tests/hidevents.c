#include "../../../host/simhid/hid_events.h"
#include <stdio.h>
#include <stdlib.h>
extern CFIndex IOHIDEventGetIntegerValue(IOHIDEventRef, uint32_t);
#define CHECK(e) do { if (!(e)) { fprintf(stderr, "line %d: %s\n", __LINE__, #e); exit(1); } } while (0)
static void digitizer(const char *kind, int down, IOHIDEventRef event) {
    CHECK(event);
    CFIndex range = IOHIDEventGetIntegerValue(event, (11u << 16) | 8);
    CFIndex touch = IOHIDEventGetIntegerValue(event, (11u << 16) | 9);
    CHECK(range == down && touch == down);
    printf("%s %s range=%ld touch=%ld\n", kind, down ? "down" : "up", (long)range, (long)touch);
    CFRelease(event);
}
int main(void) {
    for (int down = 1; down >= 0; --down) {
        digitizer("hand", down, IOHIDEventCreateDigitizerEvent(kCFAllocatorDefault, 123456789, 3, 0, 0,
            0x27, 0, .8499, .4844, 0, down, 0, down, down, 0));
        digitizer("finger", down, IOHIDEventCreateDigitizerFingerEvent(kCFAllocatorDefault, 123456789, 1, 3,
            0x27, .8499, .4844, 0, down, 0, down, down, 0));
    }
    for (int down = 1; down >= 0; --down) {
        IOHIDEventRef event = IOHIDEventCreateKeyboardEvent(kCFAllocatorDefault, 123456789, 7, 4, down, 0);
        CHECK(event);
        CFIndex actual = IOHIDEventGetIntegerValue(event, (3u << 16) | 2);
        CHECK(actual == down);
        printf("keyboard %s down=%ld\n", down ? "down" : "up", (long)actual);
        CFRelease(event);
    }
    return 0;
}
