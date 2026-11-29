// Present through the same SimFramebuffer swapchain API QuartzCore's SimDisplay uses.
// argv: Linux-built SimFramebuffer dylib, ring path ("-" for native Darwin), BGRA dump path.
#include "../../../host/simfb/SimFramebuffer.h"
#include <dlfcn.h>
#include <inttypes.h>
#include <mach/mach_time.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define LOAD(name) \
    __typeof__(&name) p_##name = (__typeof__(&name))dlsym(library, #name); \
    if (!p_##name) { fprintf(stderr, "%s: %s\n", #name, dlerror()); return 1; }

static void number(CFMutableDictionaryRef properties, CFStringRef key, int value) {
    CFNumberRef n = CFNumberCreate(NULL, kCFNumberIntType, &value);
    CFDictionarySetValue(properties, key, n);
    CFRelease(n);
}

int main(int argc, char **argv) {
    if (argc != 4) {
        fprintf(stderr, "usage: simfb <SimFramebuffer dylib> <ring path|-> <BGRA dump path>\n");
        return 2;
    }
    // IOSurface's in-process allocator is the existing software-display mode of x86Sim.
    setenv("IOSURFACE_REMOTE_EMULATED", "1", 1);
    setenv("SIMFB_RING", strcmp(argv[2], "-") ? argv[2] : "/dev/null/a64sim-simfb.ring", 1);
    setenv("SIMFB_OUT", argv[3], 1);
    setenv("SIMFB_HZ", "0", 1);
    setenv("SIMFB_RING_IDLE_MS", "0", 1);
    unlink(argv[3]);
    if (strcmp(argv[2], "-")) unlink(argv[2]);
    void *library = dlopen(argv[1], RTLD_NOW | RTLD_LOCAL);
    if (!library) { fprintf(stderr, "dlopen: %s\n", dlerror()); return 1; }
    LOAD(SFBConnectionCreate);
    LOAD(SFBConnectionConnect);
    LOAD(SFBConnectionCopyDisplays);
    LOAD(SFBDisplayCreateSwapchain);
    LOAD(SFBSwapchainSwapBegin);
    LOAD(SFBSwapchainSwapAddSurface);
    LOAD(SFBSwapchainSwapSetCallback);
    LOAD(SFBSwapchainSwapSubmit);

    CFErrorRef error = NULL;
    SFBConnectionRef connection = p_SFBConnectionCreate(NULL, CFSTR("a64sim display test"));
    if (!connection || !p_SFBConnectionConnect(connection, &error)) return 1;
    CFArrayRef displays = p_SFBConnectionCopyDisplays(connection, &error);
    if (!displays || !CFArrayGetCount(displays)) return 1;
    printf("displays=%ld\n", CFArrayGetCount(displays));
    SFBDisplayRef display = (SFBDisplayRef)CFArrayGetValueAtIndex(displays, 0);
    SFBSwapchainRef swapchain = p_SFBDisplayCreateSwapchain(display, 2, NULL, &error, CGSizeMake(64, 48));
    if (!swapchain) return 1;

    CFMutableDictionaryRef properties = CFDictionaryCreateMutable(NULL, 0,
        &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
    number(properties, kIOSurfaceWidth, 64);
    number(properties, kIOSurfaceHeight, 48);
    number(properties, kIOSurfaceBytesPerElement, 4);
    number(properties, kIOSurfaceBytesPerRow, 256);
    number(properties, kIOSurfacePixelFormat, 'BGRA');
    IOSurfaceRef surface = IOSurfaceCreate(properties);
    CFRelease(properties);
    if (!surface) { fprintf(stderr, "IOSurfaceCreate failed\n"); return 1; }
    if (IOSurfaceLock(surface, 0, NULL)) return 1;
    unsigned char *pixels = IOSurfaceGetBaseAddress(surface);
    size_t stride = IOSurfaceGetBytesPerRow(surface);
    printf("surface=%zux%zu stride=%zu\n", IOSurfaceGetWidth(surface), IOSurfaceGetHeight(surface), stride);
    for (unsigned y = 0; y < 48; ++y) {
        for (unsigned x = 0; x < 64; ++x) {
            unsigned char *p = pixels + y * stride + 4 * x;
            p[0] = (x ^ y) * 3;
            p[1] = y * 5;
            p[2] = x * 4;
            p[3] = 255;
        }
    }
    if (IOSurfaceUnlock(surface, 0, NULL)) return 1;
    CGRect bounds = CGRectMake(0, 0, 64, 48);
    if (!p_SFBSwapchainSwapBegin(swapchain, mach_absolute_time(), &error) ||
        !p_SFBSwapchainSwapAddSurface(swapchain, surface, 0, 0, &error, bounds, bounds)) return 1;
    dispatch_semaphore_t completion = dispatch_semaphore_create(0);
    __block bool callback_ok = false;
    p_SFBSwapchainSwapSetCallback(swapchain, NULL, NULL,
        ^(CFErrorRef e, SFBSwapchainRef sc, uint64_t begin, uint64_t end, void *context) {
            callback_ok = !e && sc == swapchain && end > begin && !context;
            dispatch_semaphore_signal(completion);
        });
    if (!p_SFBSwapchainSwapSubmit(swapchain, &error)) return 1;
    if (dispatch_semaphore_wait(completion, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC)) || !callback_ok) {
        fprintf(stderr, "presentation callback failed\n"); return 1;
    }

    // The callback acknowledges submission; the separate dump queue must also finish its pixel copy.
    FILE *dump = NULL;
    for (unsigned i = 0; i < 5000 && !dump; ++i) {
        dump = fopen(argv[3], "rb");
        if (!dump) usleep(1000);
    }
    if (!dump) { fprintf(stderr, "frame dump timed out\n"); return 1; }
    uint32_t header[4];
    if (fread(header, sizeof(header), 1, dump) != 1 || header[0] != 64 || header[1] != 48 ||
        header[2] != stride || header[3] != 1) return 1;
    uint64_t hash = UINT64_C(14695981039346656037);
    for (size_t y = 0; y < 48; ++y) {
        for (size_t x = 0; x < stride; ++x) {
            int byte = fgetc(dump);
            if (byte == EOF) return 1;
            if (x < 64 * 4) {
                hash ^= (unsigned char)byte;
                hash *= UINT64_C(1099511628211);
            }
        }
    }
    fclose(dump);
    printf("present=ok callback=ok dump=ok\nfnv1a=%016" PRIx64 "\n", hash);
    dispatch_release(completion);
    CFRelease(surface);
    CFRelease(swapchain);
    CFRelease(displays);
    CFRelease(connection);
    // The framework retains its display and asynchronous timer state until process exit.
    return 0;
}
