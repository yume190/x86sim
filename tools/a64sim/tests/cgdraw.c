// Exercise the simulator's software drawing stack, including CoreText and PNG encoding.
#include <CoreFoundation/CoreFoundation.h>
#include <CoreGraphics/CoreGraphics.h>
#include <CoreText/CoreText.h>
#include <ImageIO/ImageIO.h>
#include <inttypes.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

int main(int argc, char **argv) {
    enum { width = 400, height = 300, stride = width * 4 };
    unsigned char *pixels = calloc(height, stride);
    CGColorSpaceRef rgb = CGColorSpaceCreateDeviceRGB();
    CGContextRef ctx = CGBitmapContextCreate(pixels, width, height, 8, stride, rgb,
        kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big);
    if (!ctx) {
        fprintf(stderr, "CGBitmapContextCreate failed\n");
        free(pixels);
        CGColorSpaceRelease(rgb);
        return 1;
    }
    CGContextSetRGBFillColor(ctx, 0.125, 0.25, 0.5, 1);
    CGContextFillRect(ctx, CGRectMake(0, 0, width, height));
    CGContextSetRGBFillColor(ctx, 0.9, 0.2, 0.1, 1);
    CGContextFillRect(ctx, CGRectMake(20, 20, 100, 70));
    CGContextSetRGBFillColor(ctx, 0.1, 0.8, 0.3, 0.65);
    CGContextFillRect(ctx, CGRectMake(70, 55, 95, 60));

    CGMutablePathRef path = CGPathCreateMutable();
    CGPathMoveToPoint(path, NULL, 15, 140);
    CGPathAddCurveToPoint(path, NULL, 75, 225, 125, 95, 190, 175);
    CGPathAddQuadCurveToPoint(path, NULL, 230, 235, 260, 145);
    CGContextAddPath(ctx, path);
    CGContextSetRGBStrokeColor(ctx, 1, 0.85, 0.2, 1);
    CGContextSetLineWidth(ctx, 5);
    CGContextStrokePath(ctx);
    CGPathRelease(path);

    const CGFloat stops[] = {0, 1};
    const CGFloat colors[] = {0.05, 0.1, 0.9, 1, 0.9, 0.15, 0.65, 1};
    CGGradientRef gradient = CGGradientCreateWithColorComponents(rgb, colors, stops, 2);
    CGContextSaveGState(ctx);
    CGContextClipToRect(ctx, CGRectMake(220, 25, 150, 90));
    CGContextDrawLinearGradient(ctx, gradient, CGPointMake(220, 25),
        CGPointMake(370, 115), 0);
    CGContextRestoreGState(ctx);
    CGGradientRelease(gradient);

    unsigned char tile[] = {
        255, 0, 0, 255, 0, 255, 0, 255,
        0, 0, 255, 255, 255, 255, 255, 255
    };
    CGContextRef tile_ctx = CGBitmapContextCreate(tile, 2, 2, 8, 8, rgb,
        kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big);
    CGImageRef image = CGBitmapContextCreateImage(tile_ctx);
    CGContextSaveGState(ctx);
    CGContextTranslateCTM(ctx, 320, 175);
    CGContextRotateCTM(ctx, 0.3);
    CGContextScaleCTM(ctx, 1.25, 0.8);
    CGContextSetInterpolationQuality(ctx, kCGInterpolationNone);
    CGContextDrawImage(ctx, CGRectMake(-30, -30, 60, 60), image);
    CGContextRestoreGState(ctx);
    CGImageRelease(image);
    CGContextRelease(tile_ctx);

    CTFontRef font = CTFontCreateWithName(CFSTR("Helvetica"), 22, NULL);
    const CGFloat ink[] = {0.95, 0.95, 0.95, 1};
    CGColorRef color = CGColorCreate(rgb, ink);
    const void *keys[] = {kCTFontAttributeName, kCTForegroundColorAttributeName};
    const void *values[] = {font, color};
    CFDictionaryRef attributes = CFDictionaryCreate(NULL, keys, values, 2,
        &kCFTypeDictionaryKeyCallBacks, &kCFTypeDictionaryValueCallBacks);
    CFAttributedStringRef text = CFAttributedStringCreate(NULL,
        CFSTR("CoreText: Hello, iOS!"), attributes);
    CTLineRef line = CTLineCreateWithAttributedString(text);
    CGContextSetTextPosition(ctx, 20, 255);
    CTLineDraw(line, ctx);
    CFRelease(line);
    CFRelease(text);
    CFRelease(attributes);
    CGColorRelease(color);
    CFRelease(font);

    CGContextFlush(ctx);
    uint64_t hash = UINT64_C(14695981039346656037);
    for (size_t i = 0; i < height * stride; ++i) {
        hash ^= pixels[i];
        hash *= UINT64_C(1099511628211);
    }
    printf("fnv1a=%016" PRIx64 "\n", hash);
    const unsigned samples[][2] = {{0, 0}, {30, 230}, {90, 220}, {290, 230}, {320, 125}, {40, 35}};
    for (size_t i = 0; i < sizeof(samples) / sizeof(samples[0]); ++i) {
        unsigned x = samples[i][0], y = samples[i][1];
        const unsigned char *p = pixels + y * stride + x * 4;
        printf("pixel(%u,%u)=%02x%02x%02x%02x\n", x, y, p[0], p[1], p[2], p[3]);
    }

    const char *output = argc > 1 ? argv[1] : "/tmp/a64sim-cgdraw.png";
    CFURLRef url = CFURLCreateFromFileSystemRepresentation(NULL,
        (const UInt8 *)output, strlen(output), false);
    CGImageDestinationRef destination = CGImageDestinationCreateWithURL(url, CFSTR("public.png"), 1, NULL);
    CGImageRef result = CGBitmapContextCreateImage(ctx);
    bool ok = false;
    if (destination) {
        CGImageDestinationAddImage(destination, result, NULL);
        ok = CGImageDestinationFinalize(destination);
        CFRelease(destination);
    }
    printf("png=%s\n", ok ? "ok" : "failed");
    CGImageRelease(result);
    CFRelease(url);
    CGContextRelease(ctx);
    CGColorSpaceRelease(rgb);
    free(pixels);
    return ok ? 0 : 1;
}
