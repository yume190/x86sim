// Interactive demo for a64sim: an iOS-simulator program drawn with the runtime's own CoreGraphics and CoreText into an
// IOSurface and presented through x86Sim's SimFramebuffer (the display path QuartzCore uses) into a shared ring.
// Events arrive on stdin, one per line, in screen points from the top left:
//   d X Y (touch down)  m X Y (move)  u (up)  k TEXT (typed text)  b (backspace)  c (clear)
// argv: SimFramebuffer dylib, ring path.
#include "../../../host/simfb/SimFramebuffer.h"
#include <CoreGraphics/CoreGraphics.h>
#include <CoreText/CoreText.h>
#include <dlfcn.h>
#include <mach/mach_time.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

enum { W = 480, H = 800, TOP = 118, BOTTOM = 120 };
static const CGFloat palette[][3] = {
    {0.10, 0.10, 0.12}, {0.90, 0.22, 0.21}, {0.98, 0.60, 0.10}, {0.20, 0.66, 0.33}, {0.13, 0.47, 0.90}, {0.55, 0.30, 0.85},
};
enum { COLORS = sizeof palette / sizeof palette[0] };

static IOSurfaceRef surface;
static CGContextRef ctx;
static int color = 4;
static char text[512];
static int strokes, events;

static void number(CFMutableDictionaryRef d, CFStringRef key, int value) {
    CFNumberRef n = CFNumberCreate(NULL, kCFNumberIntType, &value);
    CFDictionarySetValue(d, key, n);
    CFRelease(n);
}

// one line of text with CoreText at (x, y) (CoreGraphics coordinates: origin at the bottom left)
static void draw_text(const char *s, CGFloat x, CGFloat y, CGFloat size, bool bold, CGFloat gray) {
    CTFontRef font = CTFontCreateWithName(bold ? CFSTR("Helvetica-Bold") : CFSTR("Helvetica"), size, NULL);
    CGColorRef fg = CGColorCreateGenericGray(gray, 1);
    CFStringRef keys[] = {kCTFontAttributeName, kCTForegroundColorAttributeName};
    CFTypeRef values[] = {font, fg};
    CFDictionaryRef attrs = CFDictionaryCreate(NULL, (const void **)keys, (const void **)values, 2,
                                               &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
    CFStringRef str = CFStringCreateWithCString(NULL, s, kCFStringEncodingUTF8);
    if (!str) str = CFStringCreateWithCString(NULL, "?", kCFStringEncodingUTF8);
    CFAttributedStringRef as = CFAttributedStringCreate(NULL, str, attrs);
    CTLineRef line = CTLineCreateWithAttributedString(as);
    CGContextSetTextPosition(ctx, x, y);
    CTLineDraw(line, ctx);
    CFRelease(line); CFRelease(as); CFRelease(str); CFRelease(attrs); CFRelease(fg); CFRelease(font);
}

static void chrome(void) {
    // title bar
    CGContextSetRGBFillColor(ctx, 0.96, 0.96, 0.97, 1);
    CGContextFillRect(ctx, CGRectMake(0, H - TOP, W, TOP));
    draw_text("a64sim paint", 20, H - 40, 22, true, 0.1);
    draw_text("iOS 27.2 CoreGraphics + CoreText on wasmtime", 20, H - 64, 13, false, 0.45);
    // palette
    for (int i = 0; i < COLORS; i++) {
        CGRect r = CGRectMake(W - 6 * 34 - 14 + i * 34, H - TOP + 10, 26, 26);
        if (i == color) {
            CGContextSetRGBFillColor(ctx, 0.2, 0.2, 0.2, 1);
            CGContextFillEllipseInRect(ctx, CGRectInset(r, -3, -3));
        }
        CGContextSetRGBFillColor(ctx, palette[i][0], palette[i][1], palette[i][2], 1);
        CGContextFillEllipseInRect(ctx, r);
    }
    // text box
    CGContextSetRGBFillColor(ctx, 0.96, 0.96, 0.97, 1);
    CGContextFillRect(ctx, CGRectMake(0, 0, W, BOTTOM));
    CGContextSetRGBFillColor(ctx, 1, 1, 1, 1);
    CGContextFillRect(ctx, CGRectMake(16, 44, W - 32, 52));
    char shown[600];
    snprintf(shown, sizeof shown, "%s|", text);
    draw_text(shown, 28, 62, 20, false, 0.1);
    char status[128];
    snprintf(status, sizeof status, "strokes %d  events %d  (type on the keyboard; click 'Clear')", strokes, events);
    draw_text(status, 18, 16, 12, false, 0.5);
}

static void clear_canvas(void) {
    CGContextSetRGBFillColor(ctx, 1, 1, 1, 1);
    CGContextFillRect(ctx, CGRectMake(0, BOTTOM, W, H - TOP - BOTTOM));
}

static SFBSwapchainRef swapchain;
static __typeof__(&SFBSwapchainSwapBegin) p_begin;
static __typeof__(&SFBSwapchainSwapAddSurface) p_add;
static __typeof__(&SFBSwapchainSwapSetCallback) p_callback;
static __typeof__(&SFBSwapchainSwapSubmit) p_submit;
static dispatch_semaphore_t presented;

static void present(void) {
    IOSurfaceUnlock(surface, 0, NULL);
    CFErrorRef error = NULL;
    CGRect bounds = CGRectMake(0, 0, W, H);
    if (p_begin(swapchain, mach_absolute_time(), &error) && p_add(swapchain, surface, 0, 0, &error, bounds, bounds)) {
        p_callback(swapchain, NULL, NULL, ^(CFErrorRef e, SFBSwapchainRef sc, uint64_t b, uint64_t en, void *c) {
            dispatch_semaphore_signal(presented);
        });
        if (p_submit(swapchain, &error))
            dispatch_semaphore_wait(presented, dispatch_time(DISPATCH_TIME_NOW, 2 * NSEC_PER_SEC));
    }
    IOSurfaceLock(surface, 0, NULL);
}

// Applies every complete line of `buf` (events, see the top), then redraws and presents once; returns the bytes used.
static bool down;
static CGPoint last;
static size_t process(const char *buf, size_t len) {
    bool dirty = false, chrome_dirty = false;
    const char *start = buf, *nl;
    char ev[1024];
    while ((nl = memchr(start, '\n', buf + len - start))) {
        size_t l = (size_t)(nl - start) < sizeof ev - 1 ? (size_t)(nl - start) : sizeof ev - 1;
        memcpy(ev, start, l);
        ev[l] = 0;
        start = nl + 1;
        events++;
        double x = 0, y = 0;
        if ((ev[0] == 'd' || ev[0] == 'm') && sscanf(ev + 1, "%lf %lf", &x, &y) == 2) {
            CGPoint p = CGPointMake(x, H - y);
            if (ev[0] == 'd' && y < TOP) {  // palette
                for (int i = 0; i < COLORS; i++)
                    if (x >= W - 6 * 34 - 14 + i * 34 - 4 && x < W - 6 * 34 - 14 + i * 34 + 30) color = i;
                chrome_dirty = true;
            } else if (ev[0] == 'd' && y > H - BOTTOM) {  // the bottom bar clears the drawing
                clear_canvas();
                strokes = 0;
                chrome_dirty = dirty = true;
            } else if (y >= TOP && y <= H - BOTTOM) {
                if (ev[0] == 'd') { down = true; last = p; strokes++; chrome_dirty = true; }
                if (down) {
                    CGContextSaveGState(ctx);
                    CGContextClipToRect(ctx, CGRectMake(0, BOTTOM, W, H - TOP - BOTTOM));
                    CGContextSetRGBStrokeColor(ctx, palette[color][0], palette[color][1], palette[color][2], 1);
                    CGContextSetLineWidth(ctx, 6);
                    CGContextMoveToPoint(ctx, last.x, last.y);
                    CGContextAddLineToPoint(ctx, p.x, p.y);
                    CGContextStrokePath(ctx);
                    CGContextRestoreGState(ctx);
                    last = p;
                    dirty = true;
                }
            }
        } else if (ev[0] == 'u') {
            down = false;
        } else if (ev[0] == 'k' && ev[1] == ' ') {
            strncat(text, ev + 2, sizeof text - strlen(text) - 1);
            chrome_dirty = true;
        } else if (ev[0] == 'b') {
            size_t t = strlen(text);
            while (t && (text[t - 1] & 0xc0) == 0x80) text[--t] = 0;  // a whole UTF-8 character
            if (t) text[t - 1] = 0;
            chrome_dirty = true;
        } else if (ev[0] == 'c') {
            clear_canvas();
            text[0] = 0;
            strokes = 0;
            chrome_dirty = dirty = true;
        }
    }
    if (chrome_dirty) chrome();
    if (dirty || chrome_dirty) present();
    return (size_t)(start - buf);
}

int main(int argc, char **argv) {
    if (argc != 3) {
        fprintf(stderr, "usage: paint <SimFramebuffer dylib> <ring path>\n");
        return 2;
    }
    setenv("IOSURFACE_REMOTE_EMULATED", "1", 1);
    setenv("SIMFB_RING", argv[2], 1);
    setenv("SIMFB_HZ", "0", 1);
    setenv("SIMFB_RING_IDLE_MS", "0", 1);
    unlink(argv[2]);
    void *lib = dlopen(argv[1], RTLD_NOW | RTLD_LOCAL);
    if (!lib) { fprintf(stderr, "dlopen: %s\n", dlerror()); return 1; }
    __typeof__(&SFBConnectionCreate) p_create = dlsym(lib, "SFBConnectionCreate");
    __typeof__(&SFBConnectionConnect) p_connect = dlsym(lib, "SFBConnectionConnect");
    __typeof__(&SFBConnectionCopyDisplays) p_displays = dlsym(lib, "SFBConnectionCopyDisplays");
    __typeof__(&SFBDisplayCreateSwapchain) p_swapchain = dlsym(lib, "SFBDisplayCreateSwapchain");
    p_begin = dlsym(lib, "SFBSwapchainSwapBegin");
    p_add = dlsym(lib, "SFBSwapchainSwapAddSurface");
    p_callback = dlsym(lib, "SFBSwapchainSwapSetCallback");
    p_submit = dlsym(lib, "SFBSwapchainSwapSubmit");
    if (!p_create || !p_connect || !p_displays || !p_swapchain || !p_begin || !p_add || !p_callback || !p_submit) {
        fprintf(stderr, "SimFramebuffer symbols missing\n");
        return 1;
    }
    CFErrorRef error = NULL;
    SFBConnectionRef connection = p_create(NULL, CFSTR("a64sim paint"));
    if (!connection || !p_connect(connection, &error)) return 1;
    CFArrayRef displays = p_displays(connection, &error);
    if (!displays || !CFArrayGetCount(displays)) return 1;
    swapchain = p_swapchain((SFBDisplayRef)CFArrayGetValueAtIndex(displays, 0), 2, NULL, &error, CGSizeMake(W, H));
    if (!swapchain) return 1;
    presented = dispatch_semaphore_create(0);

    CFMutableDictionaryRef props = CFDictionaryCreateMutable(NULL, 0, &kCFTypeDictionaryKeyCallBacks,
                                                             &kCFTypeDictionaryValueCallBacks);
    number(props, kIOSurfaceWidth, W);
    number(props, kIOSurfaceHeight, H);
    number(props, kIOSurfaceBytesPerElement, 4);
    number(props, kIOSurfaceBytesPerRow, W * 4);
    number(props, kIOSurfacePixelFormat, 'BGRA');
    surface = IOSurfaceCreate(props);
    CFRelease(props);
    if (!surface || IOSurfaceLock(surface, 0, NULL)) return 1;
    CGColorSpaceRef space = CGColorSpaceCreateDeviceRGB();
    ctx = CGBitmapContextCreate(IOSurfaceGetBaseAddress(surface), W, H, 8, IOSurfaceGetBytesPerRow(surface), space,
                                kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little);
    CGColorSpaceRelease(space);
    if (!ctx) return 1;
    CGContextSetLineCap(ctx, kCGLineCapRound);
    CGContextSetLineJoin(ctx, kCGLineJoinRound);
    clear_canvas();
    chrome();
    present();

    // Warm-up: every action once before the user's first input, so the first stroke / key / color change doesn't
    // wait for its code to be translated and compiled (that took seconds), then back to a clean screen.
    char warm[2048] = "";
    for (int i = 0; i < COLORS; i++) {
        char ev[160];
        snprintf(ev, sizeof ev, "d %d 30\nd 60 %d\nm 200 %d\nm 400 %d\nu\n", W - 6 * 34 - 14 + i * 34 + 13,
                 200 + i * 40, 230 + i * 40, 210 + i * 40);
        strcat(warm, ev);
    }
    strcat(warm, "k Warm up ABCxyz 0123 !?\nb\nb\nd 240 790\nc\n");
    process(warm, strlen(warm));
    color = 4;
    events = 0;
    process("c\n", 2);
    events = 0;
    chrome();
    present();
    fprintf(stderr, "paint: ready\n");

    char line[1024];
    size_t used = 0;
    for (;;) {
        struct pollfd pfd = {0, POLLIN, 0};
        if (poll(&pfd, 1, -1) <= 0) continue;
        ssize_t n = read(0, line + used, sizeof line - 1 - used);
        if (n <= 0) break;
        used += n;
        size_t done = process(line, used);
        used -= done;
        memmove(line, line + done, used);
    }
    return 0;
}
