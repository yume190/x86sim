#pragma once
#include <CoreFoundation/CoreFoundation.h>
#include <stdint.h>

// IOKit private event constructors use Mach boolean_t (32 bits), not CF Boolean (8 bits).
// The distinction also changes packed stack arguments in the Apple arm64 ABI.
typedef struct __IOHIDEvent* IOHIDEventRef;
typedef double IOHIDFloat;
extern IOHIDEventRef IOHIDEventCreateDigitizerEvent(CFAllocatorRef, uint64_t, uint32_t, uint32_t,
    uint32_t, uint32_t, uint32_t, IOHIDFloat, IOHIDFloat, IOHIDFloat, IOHIDFloat, IOHIDFloat,
    boolean_t, boolean_t, uint32_t);
extern IOHIDEventRef IOHIDEventCreateDigitizerFingerEvent(CFAllocatorRef, uint64_t, uint32_t, uint32_t,
    uint32_t, IOHIDFloat, IOHIDFloat, IOHIDFloat, IOHIDFloat, IOHIDFloat, boolean_t, boolean_t, uint32_t);
extern IOHIDEventRef IOHIDEventCreateKeyboardEvent(CFAllocatorRef, uint64_t, uint32_t, uint32_t,
    boolean_t, uint32_t);
