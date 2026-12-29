// ============================================================================
// AGY Computer Use v5.0 — Native macOS Platform Abstraction Layer (Obj-C ARC)
// Statically linked into the single `agy-computer-use` Rust binary via C-FFI.
//
// Subsystems:
// 1. SCKMultiStreamPool : 12-stream event-driven ScreenCaptureKit GPU ring
//                         buffer (~2-5ms hot grab), cached 0..1000 CoreText
//                         coordinate grid (<0.5ms blit), 16x9 tile signature,
//                         zero-poll NSCondition wait_change, ImageIO JPEG.
// 2. VisionOCREngine    : Apple Silicon Neural Engine VNRecognizeTextRequest
//                         Revision 2 (avoids macOS 27 Rev3 28s XPC hang!),
//                         zh-Hans + en-US, <=920px downscale, frameHash cache,
//                         async prewarm on init.
// 3. AXSemanticEngine   : Deep AXUIElement tree walk (AXManualAccessibility +
//                         AXEnhancedUserInterface + container-safe BFS) with
//                         automatic Vision OCR fallback + zero-focus-steal
//                         AXPress/AXConfirm/AXSetValue/AXShowMenu actions.
// 4. NativeWindowInput  : Zero-osascript CGWindowList / NSRunningApplication,
//                         CGEventPostToPid + 35ms micro-stealth focus tap,
//                         foreground kCGHIDEventTap input, NSScreen monitors.
// 5. DynamicIslandHUD   : In-process MacBook Notch Dynamic Island + click-
//                         through Guide Annotations + Double-Esc <5ms stop
//                         + 0.0% idle CPU timer shutdown.
// ============================================================================

#import "macos_pal.h"

#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <Cocoa/Cocoa.h>
#import <CoreGraphics/CoreGraphics.h>
#import <CoreImage/CoreImage.h>
#import <CoreMedia/CoreMedia.h>
#import <CoreText/CoreText.h>
#import <CoreVideo/CoreVideo.h>
#import <Foundation/Foundation.h>
#import <ImageIO/ImageIO.h>
#import <QuartzCore/QuartzCore.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <UniformTypeIdentifiers/UniformTypeIdentifiers.h>
#import <Vision/Vision.h>

#include <arpa/inet.h>
#include <math.h>
#include <netinet/in.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

static const NSInteger kAgyMaxParallelStreams = 12;

// ============================================================================
// MARK: - C String / JSON Utilities
// ============================================================================

static char *agy_json_cstring(id obj) {
    if (!obj) return strdup("null");
    NSError *err = nil;
    NSData *data = [NSJSONSerialization dataWithJSONObject:obj options:0 error:&err];
    if (!data || err) {
        return strdup("{\"ok\":false,\"error\":\"json_serialize_failed\"}");
    }
    char *buf = (char *)malloc(data.length + 1);
    if (!buf) return NULL;
    memcpy(buf, data.bytes, data.length);
    buf[data.length] = '\0';
    return buf;
}

static NSString *agy_nsstring_from_cstr(const char *s) {
    if (!s || s[0] == '\0') return nil;
    return [NSString stringWithUTF8String:s];
}

// ============================================================================
// MARK: - Frame Packet & 16x9 Perceptual Tile Signature (<0.2ms)
// ============================================================================

@interface AgyFramePacket : NSObject {
@public
    uint8_t tiles[144];
}
@property (nonatomic, readonly) CGImageRef cgImage;
@property (nonatomic, assign) NSInteger logicalWidth;
@property (nonatomic, assign) NSInteger logicalHeight;
@property (nonatomic, assign) CFAbsoluteTime timestamp;
@property (nonatomic, copy) NSString *frameHash;

- (instancetype)initWithCGImage:(CGImageRef)img
                   logicalWidth:(NSInteger)lw
                  logicalHeight:(NSInteger)lh
                      frameHash:(NSString *)hash
                          tiles:(const uint8_t *)tilesBuf;
@end

@implementation AgyFramePacket

- (instancetype)initWithCGImage:(CGImageRef)img
                   logicalWidth:(NSInteger)lw
                  logicalHeight:(NSInteger)lh
                      frameHash:(NSString *)hash
                          tiles:(const uint8_t *)tilesBuf {
    self = [super init];
    if (self) {
        _cgImage = img ? CGImageRetain(img) : NULL;
        _logicalWidth = lw;
        _logicalHeight = lh;
        _timestamp = CFAbsoluteTimeGetCurrent();
        _frameHash = [hash copy] ?: @"0000000000000000";
        if (tilesBuf) {
            memcpy(tiles, tilesBuf, 144);
        } else {
            memset(tiles, 0, 144);
        }
    }
    return self;
}

- (void)dealloc {
    if (_cgImage) {
        CGImageRelease(_cgImage);
        _cgImage = NULL;
    }
}

@end

static NSString *agy_compute_tile_sig_from_pixel_buffer(CVPixelBufferRef pb, uint8_t outTiles[144]) {
    memset(outTiles, 0, 144);
    if (!pb) return @"0000000000000000";

    CVPixelBufferLockBaseAddress(pb, kCVPixelBufferLock_ReadOnly);
    size_t width = CVPixelBufferGetWidth(pb);
    size_t height = CVPixelBufferGetHeight(pb);
    size_t bpr = CVPixelBufferGetBytesPerRow(pb);
    const uint8_t *base = (const uint8_t *)CVPixelBufferGetBaseAddress(pb);

    if (width == 0 || height == 0 || !base) {
        CVPixelBufferUnlockBaseAddress(pb, kCVPixelBufferLock_ReadOnly);
        return @"0000000000000000";
    }

    const size_t cols = 16;
    const size_t rows = 9;
    uint64_t hash = 14695981039346656037ULL;

    for (size_t r = 0; r < rows; r++) {
        size_t y0 = (r * height) / rows;
        size_t y1 = ((r + 1) * height) / rows;
        if (y1 <= y0) y1 = y0 + 1;
        size_t sy = (y1 - y0) / 3;
        if (sy < 1) sy = 1;

        for (size_t c = 0; c < cols; c++) {
            size_t x0 = (c * width) / cols;
            size_t x1 = ((c + 1) * width) / cols;
            if (x1 <= x0) x1 = x0 + 1;
            size_t sx = (x1 - x0) / 3;
            if (sx < 1) sx = 1;

            int64_t sum = 0;
            int64_t cnt = 0;
            for (size_t y = y0; y < y1; y += sy) {
                size_t rowOff = y * bpr;
                for (size_t x = x0; x < x1; x += sx) {
                    size_t off = rowOff + x * 4;
                    int b = base[off];
                    int g = base[off + 1];
                    int rv = base[off + 2];
                    sum += (b + g * 6 + rv * 3) / 10;
                    cnt++;
                }
            }
            int meanInt = cnt > 0 ? (int)(sum / cnt) : 0;
            if (meanInt < 0) meanInt = 0;
            if (meanInt > 255) meanInt = 255;
            uint8_t mean = (uint8_t)meanInt;
            outTiles[r * cols + c] = mean;
            hash ^= (uint64_t)(mean >> 2);
            hash *= 1099511628211ULL;
        }
    }

    CVPixelBufferUnlockBaseAddress(pb, kCVPixelBufferLock_ReadOnly);
    return [NSString stringWithFormat:@"%016llx", hash];
}

static NSString *agy_compute_tile_sig_from_cgimage(CGImageRef cgImage, uint8_t outTiles[144]) {
    memset(outTiles, 0, 144);
    if (!cgImage) return @"0000000000000000";

    const size_t cols = 16;
    const size_t rows = 9;
    uint8_t raw[16 * 9 * 4];
    memset(raw, 0, sizeof(raw));

    CGColorSpaceRef cs = CGColorSpaceCreateDeviceRGB();
    CGBitmapInfo bi = kCGBitmapByteOrder32Little | kCGImageAlphaPremultipliedFirst;
    CGContextRef ctx = CGBitmapContextCreate(raw, cols, rows, 8, cols * 4, cs, bi);
    CGColorSpaceRelease(cs);
    if (!ctx) return @"0000000000000000";

    CGContextSetInterpolationQuality(ctx, kCGInterpolationLow);
    CGContextDrawImage(ctx, CGRectMake(0, 0, cols, rows), cgImage);
    CGContextRelease(ctx);

    uint64_t hash = 14695981039346656037ULL;
    for (size_t i = 0; i < cols * rows; i++) {
        size_t off = i * 4;
        int luma = ((int)raw[off] + (int)raw[off + 1] * 6 + (int)raw[off + 2] * 3) / 10;
        if (luma < 0) luma = 0;
        if (luma > 255) luma = 255;
        uint8_t mean = (uint8_t)luma;
        outTiles[i] = mean;
        hash ^= (uint64_t)(mean >> 2);
        hash *= 1099511628211ULL;
    }
    return [NSString stringWithFormat:@"%016llx", hash];
}

static double agy_compute_tile_diff_pct(const uint8_t *a, const uint8_t *b, size_t len) {
    if (!a || !b || len == 0) return 100.0;
    size_t changed = 0;
    for (size_t i = 0; i < len; i++) {
        int diff = (int)a[i] - (int)b[i];
        if (diff < 0) diff = -diff;
        if (diff >= 4) changed++;
    }
    return ((double)changed / (double)len) * 100.0;
}

// ============================================================================
// MARK: - Cached Pre-Rendered 0..1000 Coordinate Grid (<0.5ms composite!)
// Pure CoreGraphics + CoreText: 100% thread-safe off main thread!
// ============================================================================

@interface AgyCGImageBox : NSObject
@property (nonatomic, readonly) CGImageRef image;
- (instancetype)initWithImage:(CGImageRef)img;
@end

@implementation AgyCGImageBox
- (instancetype)initWithImage:(CGImageRef)img {
    self = [super init];
    if (self) {
        _image = img ? CGImageRetain(img) : NULL;
    }
    return self;
}
- (void)dealloc {
    if (_image) {
        CGImageRelease(_image);
        _image = NULL;
    }
}
@end

@interface AgyGridOverlayCache : NSObject
+ (instancetype)shared;
- (CGImageRef)gridImageForWidth:(NSInteger)width height:(NSInteger)height;
@end

@implementation AgyGridOverlayCache {
    NSLock *_lock;
    NSMutableDictionary<NSString *, AgyCGImageBox *> *_cache;
}

+ (instancetype)shared {
    static AgyGridOverlayCache *inst = nil;
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        inst = [[AgyGridOverlayCache alloc] init];
    });
    return inst;
}

- (instancetype)init {
    self = [super init];
    if (self) {
        _lock = [[NSLock alloc] init];
        _cache = [[NSMutableDictionary alloc] init];
    }
    return self;
}

- (CGImageRef)gridImageForWidth:(NSInteger)width height:(NSInteger)height {
    if (width < 32 || height < 32) return NULL;
    NSString *key = [NSString stringWithFormat:@"%ldx%ld", (long)width, (long)height];

    [_lock lock];
    AgyCGImageBox *hit = _cache[key];
    if (hit) {
        CGImageRef img = hit.image;
        [_lock unlock];
        return img;
    }

    CGColorSpaceRef cs = CGColorSpaceCreateDeviceRGB();
    CGBitmapInfo bi = kCGBitmapByteOrder32Little | kCGImageAlphaPremultipliedFirst;
    CGContextRef ctx = CGBitmapContextCreate(NULL, (size_t)width, (size_t)height, 8, 0, cs, bi);
    if (!ctx) {
        CGColorSpaceRelease(cs);
        [_lock unlock];
        return NULL;
    }

    CGFloat wF = (CGFloat)width;
    CGFloat hF = (CGFloat)height;
    CGContextClearRect(ctx, CGRectMake(0, 0, wF, hF));
    CGContextSetLineWidth(ctx, 1.0);
    CGContextSetTextMatrix(ctx, CGAffineTransformIdentity);

    CTFontRef font = CTFontCreateWithName(CFSTR("Menlo-Regular"), 9.0, NULL);
    if (!font) {
        font = CTFontCreateUIFontForLanguage(kCTFontUIFontSystem, 9.0, NULL);
    }
    CGFloat labelComps[4] = {0.22, 0.94, 1.0, 0.95};
    CGColorRef labelColor = CGColorCreate(cs, labelComps);

    for (NSInteger step = 50; step < 1000; step += 50) {
        CGFloat px = round(((CGFloat)step / 1000.0) * (wF - 1.0)) + 0.5;
        CGFloat visY = round(((CGFloat)step / 1000.0) * (hF - 1.0)) + 0.5;
        CGFloat cgY = hF - visY;
        BOOL isMajor = (step % 100 == 0);
        CGFloat tickLen = isMajor ? 9.0 : 5.0;

        CGContextSetRGBStrokeColor(ctx, 0.0, 0.90, 1.0, 0.52);
        // Top & bottom ticks (CG y=hF is visual top, y=0 is visual bottom)
        CGContextMoveToPoint(ctx, px, hF);
        CGContextAddLineToPoint(ctx, px, hF - tickLen);
        CGContextMoveToPoint(ctx, px, tickLen);
        CGContextAddLineToPoint(ctx, px, 0.0);
        // Left & right ticks
        CGContextMoveToPoint(ctx, 0.0, cgY);
        CGContextAddLineToPoint(ctx, tickLen, cgY);
        CGContextMoveToPoint(ctx, wF - tickLen, cgY);
        CGContextAddLineToPoint(ctx, wF, cgY);
        CGContextStrokePath(ctx);

        if (isMajor) {
            CGContextSetRGBStrokeColor(ctx, 0.0, 0.90, 1.0, 0.13);
            CGContextMoveToPoint(ctx, px, tickLen);
            CGContextAddLineToPoint(ctx, px, hF - tickLen);
            CGContextMoveToPoint(ctx, tickLen, cgY);
            CGContextAddLineToPoint(ctx, wF - tickLen, cgY);
            CGContextStrokePath(ctx);

            NSString *label = [NSString stringWithFormat:@"%ld", (long)step];
            NSDictionary *attrs = @{
                (__bridge id)kCTFontAttributeName: (__bridge id)font,
                (__bridge id)kCTForegroundColorAttributeName: (__bridge id)labelColor
            };
            NSAttributedString *attrStr = [[NSAttributedString alloc] initWithString:label attributes:attrs];
            CTLineRef line = CTLineCreateWithAttributedString((__bridge CFAttributedStringRef)attrStr);
            CGFloat ascent = 0, descent = 0, leading = 0;
            double lineW = CTLineGetTypographicBounds(line, &ascent, &descent, &leading);
            CGFloat pw = ceil(lineW) + 6.0;
            CGFloat ph = 12.0;

            // Top pill (visual y = 10 -> CG rect y = hF - 10 - ph)
            CGFloat tx = fmax(2.0, fmin(wF - pw - 2.0, px - pw / 2.0));
            CGFloat topPillCGY = hF - 10.0 - ph;
            CGContextSetRGBFillColor(ctx, 0.04, 0.06, 0.10, 0.74);
            CGContextFillRect(ctx, CGRectMake(tx, topPillCGY, pw, ph));
            CGContextSetTextPosition(ctx, tx + 3.0, topPillCGY + 2.5);
            CTLineDraw(line, ctx);

            // Left pill (visual y = ty -> CG rect y = hF - ty - ph)
            CGFloat visTy = fmax(2.0, fmin(hF - ph - 2.0, visY - ph / 2.0));
            CGFloat leftPillCGY = hF - visTy - ph;
            CGContextSetRGBFillColor(ctx, 0.04, 0.06, 0.10, 0.74);
            CGContextFillRect(ctx, CGRectMake(10.0, leftPillCGY, pw, ph));
            CGContextSetTextPosition(ctx, 13.0, leftPillCGY + 2.5);
            CTLineDraw(line, ctx);

            CFRelease(line);
        }
    }

    CGColorRelease(labelColor);
    if (font) CFRelease(font);
    CGColorSpaceRelease(cs);

    CGImageRef rendered = CGBitmapContextCreateImage(ctx);
    CGContextRelease(ctx);
    if (!rendered) {
        [_lock unlock];
        return NULL;
    }

    if (_cache.count >= 24) {
        [_cache removeAllObjects];
    }
    AgyCGImageBox *box = [[AgyCGImageBox alloc] initWithImage:rendered];
    _cache[key] = box;
    CGImageRelease(rendered);
    CGImageRef ret = box.image;
    [_lock unlock];
    return ret;
}

@end

// ============================================================================
// MARK: - CoreGraphics Resize + Cached Grid Blit + ImageIO Hardware JPEG
// ============================================================================

static BOOL agy_encode_frame_to_jpeg(
    CGImageRef cgImage,
    uint32_t maxDim,
    double quality,
    BOOL drawGrid,
    BOOL drawCursor,
    int32_t cursorX,
    int32_t cursorY,
    BOOL isSilent,
    BOOL hasMarker,
    int32_t markerX,
    int32_t markerY,
    BOOL hasCrop,
    const double crop[4],
    uint8_t **outData,
    size_t *outLen,
    uint32_t *outW,
    uint32_t *outH
) {
    if (!cgImage) return NO;

    CGImageRef workingImage = CGImageRetain(cgImage);
    size_t origW = CGImageGetWidth(cgImage);
    size_t origH = CGImageGetHeight(cgImage);

    if (hasCrop && crop != NULL && origW > 0 && origH > 0) {
        double x1 = fmax(0.0, fmin(999.0, crop[0])) / 1000.0;
        double y1 = fmax(0.0, fmin(999.0, crop[1])) / 1000.0;
        double x2 = fmax(x1 + 0.01, fmin(1.0, crop[2] / 1000.0));
        double y2 = fmax(y1 + 0.01, fmin(1.0, crop[3] / 1000.0));
        size_t rx = (size_t)floor(x1 * (double)origW);
        size_t ry = (size_t)floor(y1 * (double)origH);
        size_t rw = (size_t)fmax(16.0, ceil((x2 - x1) * (double)origW));
        size_t rh = (size_t)fmax(16.0, ceil((y2 - y1) * (double)origH));
        if (rx < origW && ry < origH) {
            if (rw > origW - rx) rw = origW - rx;
            if (rh > origH - ry) rh = origH - ry;
            CGImageRef cropped = CGImageCreateWithImageInRect(cgImage, CGRectMake(rx, ry, rw, rh));
            if (cropped) {
                CGImageRelease(workingImage);
                workingImage = cropped;
            }
        }
    }

    size_t srcW = CGImageGetWidth(workingImage);
    size_t srcH = CGImageGetHeight(workingImage);
    if (srcW == 0 || srcH == 0) {
        CGImageRelease(workingImage);
        return NO;
    }

    size_t maxSide = srcW > srcH ? srcW : srcH;
    double scale = (maxDim > 0 && maxSide > (size_t)maxDim) ? ((double)maxDim / (double)maxSide) : 1.0;
    size_t dstW = (size_t)fmax(1.0, round((double)srcW * scale));
    size_t dstH = (size_t)fmax(1.0, round((double)srcH * scale));

    CGImageRef finalCGImage = NULL;
    if (scale < 0.999 || drawGrid || drawCursor || hasMarker) {
        CGColorSpaceRef cs = CGColorSpaceCreateDeviceRGB();
        CGBitmapInfo bi = kCGBitmapByteOrder32Little | kCGImageAlphaNoneSkipFirst;
        CGContextRef ctx = CGBitmapContextCreate(NULL, dstW, dstH, 8, 0, cs, bi);
        CGColorSpaceRelease(cs);
        if (!ctx) {
            CGImageRelease(workingImage);
            return NO;
        }
        CGContextSetInterpolationQuality(ctx, kCGInterpolationLow);
        CGRect fullRect = CGRectMake(0, 0, (CGFloat)dstW, (CGFloat)dstH);
        CGContextDrawImage(ctx, fullRect, workingImage);

        if (drawGrid) {
            CGImageRef gridImg = [[AgyGridOverlayCache shared] gridImageForWidth:(NSInteger)dstW height:(NSInteger)dstH];
            if (gridImg) {
                CGContextDrawImage(ctx, fullRect, gridImg);
            }
        }

        if (drawCursor || hasMarker) {
            CGContextSaveGState(ctx);
            CGContextTranslateCTM(ctx, 0.0, (CGFloat)dstH);
            CGContextScaleCTM(ctx, 1.0, -1.0);
            CGFloat wF = (CGFloat)dstW;
            CGFloat hF = (CGFloat)dstH;

            if (hasMarker) {
                CGFloat mx = ((CGFloat)markerX / 1000.0) * (wF - 1.0);
                CGFloat my = ((CGFloat)markerY / 1000.0) * (hF - 1.0);
                CGContextSetRGBStrokeColor(ctx, 0.06, 0.73, 0.51, 0.88);
                CGContextSetLineWidth(ctx, 2.0);
                CGContextStrokeEllipseInRect(ctx, CGRectMake(mx - 15.0, my - 15.0, 30.0, 30.0));
                CGContextSetRGBFillColor(ctx, 0.06, 0.73, 0.51, 0.95);
                CGContextFillEllipseInRect(ctx, CGRectMake(mx - 3.0, my - 3.0, 6.0, 6.0));
            }

            if (drawCursor) {
                int32_t ccx = cursorX < 0 ? 0 : (cursorX > 1000 ? 1000 : cursorX);
                int32_t ccy = cursorY < 0 ? 0 : (cursorY > 1000 ? 1000 : cursorY);
                CGFloat cx = ((CGFloat)ccx / 1000.0) * (wF - 1.0);
                CGFloat cy = ((CGFloat)ccy / 1000.0) * (hF - 1.0);
                if (isSilent) {
                    CGContextSetRGBStrokeColor(ctx, 0.13, 0.83, 0.93, 0.95);
                } else {
                    CGContextSetRGBStrokeColor(ctx, 1.0, 0.30, 0.43, 0.92);
                }
                CGContextSetLineWidth(ctx, 1.8);
                CGContextStrokeEllipseInRect(ctx, CGRectMake(cx - 10.0, cy - 10.0, 20.0, 20.0));
                CGContextSetLineWidth(ctx, 1.0);
                CGContextMoveToPoint(ctx, cx - 15.0, cy);
                CGContextAddLineToPoint(ctx, cx + 15.0, cy);
                CGContextMoveToPoint(ctx, cx, cy - 15.0);
                CGContextAddLineToPoint(ctx, cx, cy + 15.0);
                CGContextStrokePath(ctx);
            }
            CGContextRestoreGState(ctx);
        }

        finalCGImage = CGBitmapContextCreateImage(ctx);
        CGContextRelease(ctx);
    } else {
        finalCGImage = CGImageRetain(workingImage);
    }
    CGImageRelease(workingImage);

    if (!finalCGImage) return NO;

    NSMutableData *mutableData = [NSMutableData dataWithCapacity:65536];
    CGImageDestinationRef dest = CGImageDestinationCreateWithData(
        (__bridge CFMutableDataRef)mutableData,
        CFSTR("public.jpeg"),
        1,
        NULL
    );
    if (!dest) {
        CGImageRelease(finalCGImage);
        return NO;
    }

    double clampedQ = fmax(0.35, fmin(0.95, quality));
    NSDictionary *opts = @{
        (__bridge id)kCGImageDestinationLossyCompressionQuality: @(clampedQ)
    };
    CGImageDestinationAddImage(dest, finalCGImage, (__bridge CFDictionaryRef)opts);
    BOOL ok = CGImageDestinationFinalize(dest);
    CFRelease(dest);
    CGImageRelease(finalCGImage);

    if (!ok || mutableData.length == 0) return NO;

    uint8_t *buf = (uint8_t *)malloc(mutableData.length);
    if (!buf) return NO;
    memcpy(buf, mutableData.bytes, mutableData.length);
    *outData = buf;
    *outLen = mutableData.length;
    *outW = (uint32_t)dstW;
    *outH = (uint32_t)dstH;
    return YES;
}

// ============================================================================
// MARK: - 12-Stream Event-Driven ScreenCaptureKit Hot Ring Buffer
// ============================================================================

@interface AgySCKStreamSlot : NSObject <SCStreamOutput, SCStreamDelegate>
@property (nonatomic, copy, readonly) NSString *targetKey;
@property (nonatomic, assign, readonly) BOOL active;

- (instancetype)initWithTargetKey:(NSString *)key;
- (void)touch;
- (BOOL)startWithFilter:(SCContentFilter *)filter
          configuration:(SCStreamConfiguration *)config
           logicalWidth:(NSInteger)logicalWidth
          logicalHeight:(NSInteger)logicalHeight;
- (void)stop;
- (void)waitForInitialFrameTimeout:(double)timeoutSec;
- (AgyFramePacket *)getHotFrameWithSource:(NSString *__autoreleasing *)outSource;
- (void)seedFrame:(AgyFramePacket *)pkt;
- (NSDictionary *)waitForChangeWithBaselineHash:(NSString *)baselineHash
                                  baselineTiles:(const uint8_t *)baselineTiles
                               baselineTilesLen:(size_t)baselineTilesLen
                                      timeoutMs:(double)timeoutMs
                                   minChangePct:(double)minChangePct
                                       settleMs:(double)settleMs;
- (double)idleSeconds;
@end

@implementation AgySCKStreamSlot {
    dispatch_queue_t _sampleQueue;
    CIContext *_ciContext;
    NSCondition *_frameCond;
    SCStream *_stream;
    AgyFramePacket *_latestFrame;
    uint64_t _frameSeq;
    CFAbsoluteTime _lastAccessTime;
    BOOL _active;
    NSInteger _configuredLogicalWidth;
    NSInteger _configuredLogicalHeight;
}

- (instancetype)initWithTargetKey:(NSString *)key {
    self = [super init];
    if (self) {
        _targetKey = [key copy];
        NSString *qName = [NSString stringWithFormat:@"com.agy.sck.slot.%@", key];
        dispatch_queue_attr_t attr = dispatch_queue_attr_make_with_qos_class(DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INTERACTIVE, 0);
        _sampleQueue = dispatch_queue_create([qName UTF8String], attr);
        _ciContext = [CIContext contextWithOptions:@{kCIContextUseSoftwareRenderer: @NO}];
        _frameCond = [[NSCondition alloc] init];
        _lastAccessTime = CFAbsoluteTimeGetCurrent();
        _active = NO;
        _frameSeq = 0;
    }
    return self;
}

- (BOOL)active {
    [_frameCond lock];
    BOOL a = _active;
    [_frameCond unlock];
    return a;
}

- (void)touch {
    [_frameCond lock];
    _lastAccessTime = CFAbsoluteTimeGetCurrent();
    [_frameCond unlock];
}

- (BOOL)startWithFilter:(SCContentFilter *)filter
          configuration:(SCStreamConfiguration *)config
           logicalWidth:(NSInteger)logicalWidth
          logicalHeight:(NSInteger)logicalHeight {
    _configuredLogicalWidth = logicalWidth;
    _configuredLogicalHeight = logicalHeight;
    SCStream *s = [[SCStream alloc] initWithFilter:filter configuration:config delegate:self];
    NSError *addErr = nil;
    if (![s addStreamOutput:self type:SCStreamOutputTypeScreen sampleHandlerQueue:_sampleQueue error:&addErr]) {
        return NO;
    }

    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    __block BOOL ok = NO;
    [s startCaptureWithCompletionHandler:^(NSError * _Nullable error) {
        ok = (error == nil);
        dispatch_semaphore_signal(sem);
    }];
    dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(1.5 * NSEC_PER_SEC)));

    if (ok) {
        [_frameCond lock];
        _stream = s;
        _active = YES;
        _lastAccessTime = CFAbsoluteTimeGetCurrent();
        [_frameCond unlock];
    }
    return ok;
}

- (void)waitForInitialFrameTimeout:(double)timeoutSec {
    [_frameCond lock];
    NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:timeoutSec];
    while (_latestFrame == nil && _active && [deadline timeIntervalSinceNow] > 0) {
        [_frameCond waitUntilDate:deadline];
    }
    [_frameCond unlock];
}

- (void)stop {
    [_frameCond lock];
    SCStream *old = _stream;
    _stream = nil;
    _active = NO;
    _latestFrame = nil;
    [_frameCond broadcast];
    [_frameCond unlock];

    if (old) {
        dispatch_semaphore_t sem = dispatch_semaphore_create(0);
        [old stopCaptureWithCompletionHandler:^(NSError * _Nullable error) {
            (void)error;
            dispatch_semaphore_signal(sem);
        }];
        dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(0.5 * NSEC_PER_SEC)));
    }
}

- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sampleBuffer ofType:(SCStreamOutputType)type {
    if (type != SCStreamOutputTypeScreen) return;
    @autoreleasepool {
        CFArrayRef attachments = CMSampleBufferGetSampleAttachmentsArray(sampleBuffer, false);
        if (!attachments || CFArrayGetCount(attachments) == 0) return;
        NSDictionary *first = (__bridge NSDictionary *)CFArrayGetValueAtIndex(attachments, 0);
        NSNumber *statusNum = first[SCStreamFrameInfoStatus];
        if (!statusNum || statusNum.integerValue != SCFrameStatusComplete) return;

        CVPixelBufferRef pb = CMSampleBufferGetImageBuffer(sampleBuffer);
        if (!pb) return;

        uint8_t tilesBuf[144];
        NSString *hash = agy_compute_tile_sig_from_pixel_buffer(pb, tilesBuf);

        CIImage *ciImage = [CIImage imageWithCVPixelBuffer:pb];
        CGImageRef cgImg = [_ciContext createCGImage:ciImage fromRect:ciImage.extent];
        if (!cgImg) return;

        NSInteger logicalW = _configuredLogicalWidth > 0 ? _configuredLogicalWidth : (NSInteger)CGImageGetWidth(cgImg);
        NSInteger logicalH = _configuredLogicalHeight > 0 ? _configuredLogicalHeight : (NSInteger)CGImageGetHeight(cgImg);
        if (_configuredLogicalWidth <= 0 || _configuredLogicalHeight <= 0) {
            NSDictionary *contentRectDict = first[SCStreamFrameInfoContentRect];
            if (contentRectDict) {
                CGRect rect = CGRectZero;
                if (CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)contentRectDict, &rect)) {
                    if (rect.size.width > 10.0 && rect.size.height > 10.0) {
                        logicalW = (NSInteger)llround(rect.size.width);
                        logicalH = (NSInteger)llround(rect.size.height);
                    }
                }
            }
        }

        AgyFramePacket *pkt = [[AgyFramePacket alloc] initWithCGImage:cgImg
                                                         logicalWidth:logicalW
                                                        logicalHeight:logicalH
                                                            frameHash:hash
                                                                tiles:tilesBuf];
        CGImageRelease(cgImg);

        [_frameCond lock];
        _latestFrame = pkt;
        _frameSeq += 1;
        [_frameCond broadcast];
        [_frameCond unlock];
    }
}

- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    (void)error;
    [_frameCond lock];
    if (_stream == stream) {
        _stream = nil;
        _active = NO;
        [_frameCond broadcast];
    }
    [_frameCond unlock];
}

// Event-driven hot grab: while `_active == YES`, `_latestFrame` is ALWAYS valid regardless of
// static age (never expire hot frames on static windows -> ~2-4ms hot capture!).
- (AgyFramePacket *)getHotFrameWithSource:(NSString *__autoreleasing *)outSource {
    [_frameCond lock];
    _lastAccessTime = CFAbsoluteTimeGetCurrent();
    if (_active && _latestFrame != nil) {
        AgyFramePacket *f = _latestFrame;
        [_frameCond unlock];
        if (outSource) *outSource = @"sck_stream_hot";
        return f;
    }
    if (!_active) {
        [_frameCond unlock];
        return nil;
    }
    NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:0.14];
    while (_latestFrame == nil && _active && [deadline timeIntervalSinceNow] > 0) {
        [_frameCond waitUntilDate:deadline];
    }
    AgyFramePacket *f = _latestFrame;
    [_frameCond unlock];
    if (f) {
        if (outSource) *outSource = @"sck_stream_wait";
        return f;
    }
    return nil;
}

- (void)seedFrame:(AgyFramePacket *)pkt {
    if (!pkt) return;
    [_frameCond lock];
    if (_latestFrame == nil) {
        _latestFrame = pkt;
        _frameSeq += 1;
        [_frameCond broadcast];
    }
    [_frameCond unlock];
}

- (NSDictionary *)waitForChangeWithBaselineHash:(NSString *)baselineHash
                                  baselineTiles:(const uint8_t *)baselineTiles
                               baselineTilesLen:(size_t)baselineTilesLen
                                      timeoutMs:(double)timeoutMs
                                   minChangePct:(double)minChangePct
                                       settleMs:(double)settleMs {
    CFAbsoluteTime t0 = CFAbsoluteTimeGetCurrent();
    double clampedSec = fmax(0.02, fmin(5.0, timeoutMs / 1000.0));
    NSDate *deadline = [NSDate dateWithTimeIntervalSinceNow:clampedSec];
    NSString *baseH = baselineHash ?: @"";
    NSString *lastHash = baseH;
    double bestPct = 0.0;

    [_frameCond lock];
    _lastAccessTime = CFAbsoluteTimeGetCurrent();
    uint64_t lastSeenSeq = _frameSeq;

    while ([deadline timeIntervalSinceNow] > 0) {
        if (_latestFrame != nil) {
            lastHash = _latestFrame.frameHash ?: @"";
            double pct = 0.0;
            if (baselineTiles && baselineTilesLen == 144) {
                pct = agy_compute_tile_diff_pct(baselineTiles, _latestFrame->tiles, 144);
            } else {
                pct = ![lastHash isEqualToString:baseH] ? 100.0 : 0.0;
            }
            if (pct >= minChangePct && ![lastHash isEqualToString:baseH]) {
                bestPct = pct;
                [_frameCond unlock];
                if (settleMs > 0) {
                    useconds_t us = (useconds_t)(fmin(200.0, settleMs) * 1000.0);
                    usleep(us);
                }
                double elapsedMs = (CFAbsoluteTimeGetCurrent() - t0) * 1000.0;
                return @{
                    @"ok": @YES,
                    @"changed": @YES,
                    @"elapsed_ms": @(round(elapsedMs * 10.0) / 10.0),
                    @"frame_hash": lastHash,
                    @"diff_pct": @(round(bestPct * 100.0) / 100.0),
                    @"source": @"sck_stream"
                };
            }
        }
        if (_frameSeq == lastSeenSeq) {
            NSDate *stepDate = [NSDate dateWithTimeIntervalSinceNow:0.02];
            NSDate *waitUntil = ([stepDate compare:deadline] == NSOrderedAscending) ? stepDate : deadline;
            [_frameCond waitUntilDate:waitUntil];
        }
        lastSeenSeq = _frameSeq;
    }
    [_frameCond unlock];

    double elapsedMs = (CFAbsoluteTimeGetCurrent() - t0) * 1000.0;
    return @{
        @"ok": @YES,
        @"changed": @NO,
        @"elapsed_ms": @(round(elapsedMs * 10.0) / 10.0),
        @"frame_hash": lastHash ?: @"",
        @"diff_pct": @(round(bestPct * 100.0) / 100.0),
        @"source": @"sck_stream"
    };
}

- (double)idleSeconds {
    [_frameCond lock];
    double idle = CFAbsoluteTimeGetCurrent() - _lastAccessTime;
    [_frameCond unlock];
    return idle;
}

@end

@interface AgySCKMultiStreamPool : NSObject
+ (instancetype)shared;
- (BOOL)warmStreamForWindowId:(uint32_t)wid monitor:(uint32_t)monitor;
- (void)stopAll;
- (int32_t)activeStreamCount;
- (AgyFramePacket *)grabFrameForWindowId:(uint32_t)wid monitor:(uint32_t)monitor outSource:(NSString *__autoreleasing *)outSource;
- (NSDictionary *)frameSignatureForWindowId:(uint32_t)wid monitor:(uint32_t)monitor;
- (NSDictionary *)waitForChangeWindowId:(uint32_t)wid
                                monitor:(uint32_t)monitor
                           baselineHash:(NSString *)baselineHash
                          baselineTiles:(const uint8_t *)baselineTiles
                       baselineTilesLen:(size_t)baselineTilesLen
                              timeoutMs:(double)timeoutMs
                           minChangePct:(double)minChangePct
                               settleMs:(double)settleMs;
@end

@implementation AgySCKMultiStreamPool {
    NSLock *_poolLock;
    NSMutableDictionary<NSString *, AgySCKStreamSlot *> *_slots;
    NSMutableSet<NSString *> *_warmingTargets;
    SCShareableContent *_cachedContent;
    CFAbsoluteTime _cachedContentTime;
    dispatch_source_t _idleTimer;
}

+ (instancetype)shared {
    static AgySCKMultiStreamPool *inst = nil;
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        inst = [[AgySCKMultiStreamPool alloc] init];
    });
    return inst;
}

- (instancetype)init {
    self = [super init];
    if (self) {
        _poolLock = [[NSLock alloc] init];
        _slots = [[NSMutableDictionary alloc] init];
        _warmingTargets = [[NSMutableSet alloc] init];
        _cachedContentTime = 0;

        dispatch_queue_t q = dispatch_get_global_queue(QOS_CLASS_UTILITY, 0);
        _idleTimer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, q);
        dispatch_source_set_timer(
            _idleTimer,
            dispatch_time(DISPATCH_TIME_NOW, (int64_t)(6.0 * NSEC_PER_SEC)),
            (uint64_t)(6.0 * NSEC_PER_SEC),
            (uint64_t)(1.0 * NSEC_PER_SEC)
        );
        __weak typeof(self) weakSelf = self;
        dispatch_source_set_event_handler(_idleTimer, ^{
            [weakSelf evictIdleSlots];
        });
        dispatch_resume(_idleTimer);
    }
    return self;
}

- (NSString *)keyForWindowId:(uint32_t)wid monitor:(uint32_t)monitor {
    if (wid > 0) {
        return [NSString stringWithFormat:@"w:%u", wid];
    }
    uint32_t mon = monitor > 0 ? monitor : 1;
    return [NSString stringWithFormat:@"d:%u", mon];
}

- (void)evictIdleSlots {
    NSMutableArray<AgySCKStreamSlot *> *toStop = [NSMutableArray array];
    [_poolLock lock];
    NSArray<NSString *> *keys = [_slots allKeys];
    for (NSString *k in keys) {
        AgySCKStreamSlot *slot = _slots[k];
        if ([slot idleSeconds] > 22.0) {
            [toStop addObject:slot];
            [_slots removeObjectForKey:k];
        }
    }
    [_poolLock unlock];
    for (AgySCKStreamSlot *s in toStop) {
        [s stop];
    }
}

- (void)stopAll {
    [_poolLock lock];
    NSArray<AgySCKStreamSlot *> *all = [_slots allValues];
    [_slots removeAllObjects];
    [_warmingTargets removeAllObjects];
    [_poolLock unlock];
    for (AgySCKStreamSlot *s in all) {
        [s stop];
    }
}

- (int32_t)activeStreamCount {
    [_poolLock lock];
    int32_t cnt = (int32_t)_slots.count;
    [_poolLock unlock];
    return cnt;
}

- (SCShareableContent *)fetchShareableContentForceRefresh:(BOOL)forceRefresh {
    [_poolLock lock];
    if (!forceRefresh && _cachedContent != nil && (CFAbsoluteTimeGetCurrent() - _cachedContentTime) < 3.0) {
        SCShareableContent *c = _cachedContent;
        [_poolLock unlock];
        return c;
    }
    [_poolLock unlock];

    __block SCShareableContent *result = nil;
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    [SCShareableContent getShareableContentExcludingDesktopWindows:NO
                                               onScreenWindowsOnly:NO
                                                 completionHandler:^(SCShareableContent * _Nullable content, NSError * _Nullable error) {
        (void)error;
        result = content;
        dispatch_semaphore_signal(sem);
    }];
    dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(1.5 * NSEC_PER_SEC)));

    if (result) {
        [_poolLock lock];
        _cachedContent = result;
        _cachedContentTime = CFAbsoluteTimeGetCurrent();
        [_poolLock unlock];
    }
    return result;
}

- (BOOL)buildFilter:(SCContentFilter *__autoreleasing *)outFilter
             config:(SCStreamConfiguration *__autoreleasing *)outConfig
           logicalW:(NSInteger *)outLW
           logicalH:(NSInteger *)outLH
        forWindowId:(uint32_t)wid
            monitor:(uint32_t)monitor {
    SCShareableContent *content = [self fetchShareableContentForceRefresh:NO];
    if (!content) content = [self fetchShareableContentForceRefresh:YES];
    if (!content) return NO;

    NSMutableArray<SCRunningApplication *> *hudApps = [NSMutableArray array];
    for (SCRunningApplication *app in content.applications) {
        NSString *n = app.applicationName.lowercaseString ?: @"";
        if ([n containsString:@"agy-hud"] || [n containsString:@"agy-native"] || [n containsString:@"agy-computer-use"]) {
            [hudApps addObject:app];
        }
    }

    SCStreamConfiguration *cfg = [[SCStreamConfiguration alloc] init];
    cfg.showsCursor = NO;
    cfg.pixelFormat = kCVPixelFormatType_32BGRA;
    cfg.queueDepth = 3;
    cfg.minimumFrameInterval = CMTimeMake(1, 20);
    cfg.capturesAudio = NO;

    if (wid > 0) {
        SCWindow *targetWin = nil;
        for (SCWindow *w in content.windows) {
            if (w.windowID == wid) {
                targetWin = w;
                break;
            }
        }
        if (!targetWin) {
            SCShareableContent *fresh = [self fetchShareableContentForceRefresh:YES];
            for (SCWindow *w in fresh.windows) {
                if (w.windowID == wid) {
                    targetWin = w;
                    break;
                }
            }
        }
        if (!targetWin) return NO;

        SCContentFilter *filter = [[SCContentFilter alloc] initWithDesktopIndependentWindow:targetWin];
        NSInteger lw = (NSInteger)fmax(16.0, round(targetWin.frame.size.width));
        NSInteger lh = (NSInteger)fmax(16.0, round(targetWin.frame.size.height));
        NSInteger maxSide = lw > lh ? lw : lh;
        double capScale = maxSide > 1280 ? (1280.0 / (double)maxSide) : fmin(1.5, 1280.0 / (double)fmax(1.0, (double)maxSide));
        cfg.width = (size_t)fmax(32.0, round((double)lw * capScale));
        cfg.height = (size_t)fmax(32.0, round((double)lh * capScale));
        if (outFilter) *outFilter = filter;
        if (outConfig) *outConfig = cfg;
        if (outLW) *outLW = lw;
        if (outLH) *outLH = lh;
        return YES;
    } else {
        if (content.displays.count == 0) return NO;
        NSInteger idx = (monitor > 0 ? (NSInteger)monitor : 1) - 1;
        if (idx < 0) idx = 0;
        if (idx >= (NSInteger)content.displays.count) idx = (NSInteger)content.displays.count - 1;
        SCDisplay *disp = content.displays[(NSUInteger)idx];
        SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:disp excludingApplications:hudApps exceptingWindows:@[]];
        NSInteger lw = disp.width > 32 ? disp.width : 32;
        NSInteger lh = disp.height > 32 ? disp.height : 32;
        NSInteger maxSide = lw > lh ? lw : lh;
        double capScale = maxSide > 1280 ? (1280.0 / (double)maxSide) : 1.0;
        cfg.width = (size_t)fmax(32.0, round((double)lw * capScale));
        cfg.height = (size_t)fmax(32.0, round((double)lh * capScale));
        if (outFilter) *outFilter = filter;
        if (outConfig) *outConfig = cfg;
        if (outLW) *outLW = lw;
        if (outLH) *outLH = lh;
        return YES;
    }
}

- (BOOL)warmStreamForWindowId:(uint32_t)wid monitor:(uint32_t)monitor {
    NSString *key = [self keyForWindowId:wid monitor:monitor];

    [_poolLock lock];
    AgySCKStreamSlot *existing = _slots[key];
    if (existing && existing.active) {
        [existing touch];
        [_poolLock unlock];
        return YES;
    }
    if ([_warmingTargets containsObject:key]) {
        [_poolLock unlock];
        return YES;
    }
    [_warmingTargets addObject:key];

    AgySCKStreamSlot *evicted = nil;
    if ((NSInteger)_slots.count >= kAgyMaxParallelStreams) {
        NSString *oldestKey = nil;
        double maxIdle = -1.0;
        for (NSString *k in _slots) {
            double idle = [_slots[k] idleSeconds];
            if (idle > maxIdle) {
                maxIdle = idle;
                oldestKey = k;
            }
        }
        if (oldestKey) {
            evicted = _slots[oldestKey];
            [_slots removeObjectForKey:oldestKey];
        }
    }
    [_poolLock unlock];

    if (evicted) [evicted stop];

    SCContentFilter *filter = nil;
    SCStreamConfiguration *cfg = nil;
    NSInteger lw = 0, lh = 0;
    BOOL built = [self buildFilter:&filter config:&cfg logicalW:&lw logicalH:&lh forWindowId:wid monitor:monitor];
    BOOL ok = NO;
    if (built) {
        AgySCKStreamSlot *slot = [[AgySCKStreamSlot alloc] initWithTargetKey:key];
        ok = [slot startWithFilter:filter configuration:cfg logicalWidth:lw logicalHeight:lh];
        if (ok) {
            [_poolLock lock];
            _slots[key] = slot;
            [_poolLock unlock];
            [slot waitForInitialFrameTimeout:0.12];
        }
    }

    [_poolLock lock];
    [_warmingTargets removeObject:key];
    [_poolLock unlock];
    return ok;
}

- (AgyFramePacket *)grabFrameForWindowId:(uint32_t)wid monitor:(uint32_t)monitor outSource:(NSString *__autoreleasing *)outSource {
    NSString *key = [self keyForWindowId:wid monitor:monitor];
    [_poolLock lock];
    AgySCKStreamSlot *existing = _slots[key];
    [_poolLock unlock];

    if (existing) {
        NSString *src = nil;
        AgyFramePacket *hit = [existing getHotFrameWithSource:&src];
        if (hit) {
            if (outSource) *outSource = src;
            return hit;
        }
    }

    // Cold capture via SCScreenshotManager + async stream warm
    SCContentFilter *filter = nil;
    SCStreamConfiguration *cfg = nil;
    NSInteger lw = 0, lh = 0;
    if (![self buildFilter:&filter config:&cfg logicalW:&lw logicalH:&lh forWindowId:wid monitor:monitor]) {
        return nil;
    }

    __block CGImageRef capturedImg = NULL;
    dispatch_semaphore_t sem = dispatch_semaphore_create(0);
    [SCScreenshotManager captureImageWithFilter:filter
                                  configuration:cfg
                              completionHandler:^(CGImageRef _Nullable sampleBuffer, NSError * _Nullable error) {
        (void)error;
        if (sampleBuffer) {
            capturedImg = CGImageRetain(sampleBuffer);
        }
        dispatch_semaphore_signal(sem);
    }];
    dispatch_semaphore_wait(sem, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(1.5 * NSEC_PER_SEC)));

    __weak typeof(self) weakSelf = self;
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INITIATED, 0), ^{
        @autoreleasepool {
            [weakSelf warmStreamForWindowId:wid monitor:monitor];
        }
    });

    if (!capturedImg) return nil;

    uint8_t tilesBuf[144];
    NSString *hash = agy_compute_tile_sig_from_cgimage(capturedImg, tilesBuf);
    AgyFramePacket *pkt = [[AgyFramePacket alloc] initWithCGImage:capturedImg
                                                     logicalWidth:lw
                                                    logicalHeight:lh
                                                        frameHash:hash
                                                            tiles:tilesBuf];
    CGImageRelease(capturedImg);
    [existing seedFrame:pkt];
    if (outSource) *outSource = @"sck_oneshot";
    return pkt;
}

- (NSDictionary *)frameSignatureForWindowId:(uint32_t)wid monitor:(uint32_t)monitor {
    NSString *key = [self keyForWindowId:wid monitor:monitor];
    [_poolLock lock];
    AgySCKStreamSlot *existing = _slots[key];
    [_poolLock unlock];

    AgyFramePacket *pkt = nil;
    if (existing) {
        pkt = [existing getHotFrameWithSource:nil];
    }
    if (!pkt) {
        pkt = [self grabFrameForWindowId:wid monitor:monitor outSource:nil];
    }
    if (!pkt) {
        return @{@"ok": @NO, @"error": @"no_frame"};
    }
    NSMutableArray<NSNumber *> *tilesArr = [NSMutableArray arrayWithCapacity:144];
    for (int i = 0; i < 144; i++) {
        [tilesArr addObject:@(pkt->tiles[i])];
    }
    return @{
        @"ok": @YES,
        @"frame_hash": pkt.frameHash ?: @"",
        @"tiles": tilesArr
    };
}

- (NSDictionary *)waitForChangeWindowId:(uint32_t)wid
                                monitor:(uint32_t)monitor
                           baselineHash:(NSString *)baselineHash
                          baselineTiles:(const uint8_t *)baselineTiles
                       baselineTilesLen:(size_t)baselineTilesLen
                              timeoutMs:(double)timeoutMs
                           minChangePct:(double)minChangePct
                               settleMs:(double)settleMs {
    NSString *key = [self keyForWindowId:wid monitor:monitor];
    [_poolLock lock];
    AgySCKStreamSlot *slot = _slots[key];
    [_poolLock unlock];

    if (!slot || !slot.active) {
        [self warmStreamForWindowId:wid monitor:monitor];
        [_poolLock lock];
        slot = _slots[key];
        [_poolLock unlock];
    }
    if (!slot) {
        return @{
            @"ok": @YES,
            @"changed": @NO,
            @"elapsed_ms": @(0.0),
            @"frame_hash": baselineHash ?: @"",
            @"diff_pct": @(0.0),
            @"source": @"sck_unavailable"
        };
    }
    return [slot waitForChangeWithBaselineHash:baselineHash
                                 baselineTiles:baselineTiles
                              baselineTilesLen:baselineTilesLen
                                     timeoutMs:timeoutMs
                                  minChangePct:minChangePct
                                      settleMs:settleMs];
}

@end

// ============================================================================
// MARK: - Apple Silicon Neural Engine Vision OCR Revision 2 (WeChat/Qt/Canvas)
// CRITICAL: MUST pin revision = 2 to avoid macOS 27 Rev3's 28s XPC timeout!
// ============================================================================

@interface AgyOCRItem : NSObject
@property (nonatomic, copy) NSString *text;
@property (nonatomic, assign) NSInteger normX;
@property (nonatomic, assign) NSInteger normY;
@property (nonatomic, assign) NSInteger width;
@property (nonatomic, assign) NSInteger height;
@property (nonatomic, assign) float confidence;
@end

@implementation AgyOCRItem
@end

static NSLock *gOCRCacheLock = nil;
static NSMutableDictionary<NSString *, NSArray<AgyOCRItem *> *> *gOCRCache = nil;

static void agy_ensure_ocr_cache(void) {
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        gOCRCacheLock = [[NSLock alloc] init];
        gOCRCache = [[NSMutableDictionary alloc] init];
    });
}

static void agy_prewarm_vision_ocr_async(void) {
    agy_ensure_ocr_cache();
    dispatch_async(dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
        @autoreleasepool {
            CGColorSpaceRef cs = CGColorSpaceCreateDeviceRGB();
            CGBitmapInfo bi = kCGBitmapByteOrder32Little | kCGImageAlphaNoneSkipFirst;
            CGContextRef ctx = CGBitmapContextCreate(NULL, 64, 32, 8, 0, cs, bi);
            CGColorSpaceRelease(cs);
            if (!ctx) return;
            CGImageRef cg = CGBitmapContextCreateImage(ctx);
            CGContextRelease(ctx);
            if (!cg) return;

            VNRecognizeTextRequest *req = [[VNRecognizeTextRequest alloc] init];
            req.revision = VNRecognizeTextRequestRevision2; // CRITICAL: avoids macOS 27 Rev3 28s XPC hang!
            req.recognitionLevel = VNRequestTextRecognitionLevelAccurate;
            req.usesLanguageCorrection = NO;
            req.recognitionLanguages = @[@"zh-Hans", @"en-US"];

            VNImageRequestHandler *handler = [[VNImageRequestHandler alloc] initWithCGImage:cg options:@{}];
            NSError *err = nil;
            [handler performRequests:@[req] error:&err];
            CGImageRelease(cg);
        }
    });
}

static NSArray<AgyOCRItem *> *agy_run_fast_vision_ocr(
    CGImageRef cgImage,
    NSString *frameHash,
    NSInteger logicalWidth,
    NSInteger logicalHeight,
    NSInteger maxItems,
    BOOL *outWasCached
) {
    if (outWasCached) *outWasCached = NO;
    if (!cgImage) return @[];
    agy_ensure_ocr_cache();

    if (frameHash.length > 0) {
        [gOCRCacheLock lock];
        NSArray<AgyOCRItem *> *cached = gOCRCache[frameHash];
        [gOCRCacheLock unlock];
        if (cached) {
            if (outWasCached) *outWasCached = YES;
            NSUInteger cnt = MIN(cached.count, (NSUInteger)MAX(0, maxItems));
            return [cached subarrayWithRange:NSMakeRange(0, cnt)];
        }
    }

    CGImageRef ocrImage = CGImageRetain(cgImage);
    size_t imgW = CGImageGetWidth(cgImage);
    size_t imgH = CGImageGetHeight(cgImage);
    size_t maxSide = imgW > imgH ? imgW : imgH;
    if (maxSide > 1440) {
        double s = 1440.0 / (double)maxSide;
        size_t dw = (size_t)fmax(32.0, round((double)imgW * s));
        size_t dh = (size_t)fmax(32.0, round((double)imgH * s));
        CGColorSpaceRef cs = CGColorSpaceCreateDeviceRGB();
        CGBitmapInfo bi = kCGBitmapByteOrder32Little | kCGImageAlphaNoneSkipFirst;
        CGContextRef ctx = CGBitmapContextCreate(NULL, dw, dh, 8, 0, cs, bi);
        CGColorSpaceRelease(cs);
        if (ctx) {
            CGContextSetInterpolationQuality(ctx, kCGInterpolationHigh);
            CGContextDrawImage(ctx, CGRectMake(0, 0, (CGFloat)dw, (CGFloat)dh), cgImage);
            CGImageRef scaled = CGBitmapContextCreateImage(ctx);
            CGContextRelease(ctx);
            if (scaled) {
                CGImageRelease(ocrImage);
                ocrImage = scaled;
            }
        }
    }

    VNRecognizeTextRequest *req = [[VNRecognizeTextRequest alloc] init];
    req.revision = VNRecognizeTextRequestRevision2; // CRITICAL: avoids macOS 27 Rev3 28s XPC hang!
    req.recognitionLevel = VNRequestTextRecognitionLevelAccurate;
    req.usesLanguageCorrection = NO;
    req.recognitionLanguages = @[@"zh-Hans", @"en-US"];
    req.minimumTextHeight = 0.008f;

    VNImageRequestHandler *handler = [[VNImageRequestHandler alloc] initWithCGImage:ocrImage options:@{}];
    NSError *err = nil;
    BOOL ok = [handler performRequests:@[req] error:&err];
    CGImageRelease(ocrImage);
    if (!ok || !req.results) return @[];

    NSMutableArray<AgyOCRItem *> *items = [NSMutableArray array];
    NSCharacterSet *ws = [NSCharacterSet whitespaceAndNewlineCharacterSet];
    for (VNRecognizedTextObservation *obs in req.results) {
        if (items.count >= 90) break;
        VNRecognizedText *top = [[obs topCandidates:1] firstObject];
        if (!top || top.confidence < 0.22f) continue;
        NSString *txt = [top.string stringByTrimmingCharactersInSet:ws];
        if (txt.length == 0) continue;

        CGRect bb = obs.boundingBox;
        NSInteger cx = (NSInteger)llround((bb.origin.x + bb.size.width / 2.0) * 1000.0);
        NSInteger cy = (NSInteger)llround((1.0 - (bb.origin.y + bb.size.height / 2.0)) * 1000.0);
        NSInteger w = MAX(10, (NSInteger)llround(bb.size.width * (double)logicalWidth));
        NSInteger h = MAX(10, (NSInteger)llround(bb.size.height * (double)logicalHeight));

        if (cx >= 0 && cx <= 1000 && cy >= 0 && cy <= 1000) {
            AgyOCRItem *it = [[AgyOCRItem alloc] init];
            it.text = txt.length > 48 ? [txt substringToIndex:48] : txt;
            it.normX = cx;
            it.normY = cy;
            it.width = w;
            it.height = h;
            it.confidence = top.confidence;
            [items addObject:it];
        }
    }

    [items sortUsingComparator:^NSComparisonResult(AgyOCRItem *a, AgyOCRItem *b) {
        if (labs(a.normY - b.normY) > 18) {
            return a.normY < b.normY ? NSOrderedAscending : NSOrderedDescending;
        }
        if (a.normX == b.normX) return NSOrderedSame;
        return a.normX < b.normX ? NSOrderedAscending : NSOrderedDescending;
    }];

    if (frameHash.length > 0) {
        [gOCRCacheLock lock];
        if (gOCRCache.count >= 32) {
            [gOCRCache removeAllObjects];
        }
        gOCRCache[frameHash] = [items copy];
        [gOCRCacheLock unlock];
    }

    NSUInteger cnt = MIN(items.count, (NSUInteger)MAX(0, maxItems));
    return [items subarrayWithRange:NSMakeRange(0, cnt)];
}

// ============================================================================
// MARK: - Native Window Service (Zero-osascript, ~2-5ms)
// ============================================================================

@interface AgyAXSemanticEngine : NSObject
+ (instancetype)shared;
- (void)raiseWindowForPid:(pid_t)pid windowId:(uint32_t)windowId;
- (NSDictionary *)snapshotForPid:(pid_t)pid
                        windowId:(uint32_t)windowId
                       hasBounds:(BOOL)hasBounds
                    windowBounds:(CGRect)windowBounds
                        maxItems:(NSInteger)maxItems
               includeStaticText:(BOOL)includeStaticText
                        maxDepth:(NSInteger)maxDepth
                        budgetMs:(double)budgetMs
                     ocrFallback:(BOOL)ocrFallback;
- (NSDictionary *)performActionForPid:(pid_t)pid
                             windowId:(uint32_t)windowId
                            hasBounds:(BOOL)hasBounds
                         windowBounds:(CGRect)windowBounds
                                  ref:(NSString *)refStr
                                query:(NSString *)query
                           roleFilter:(NSString *)roleFilter
                               action:(NSString *)action
                                 text:(NSString *)text
                           clearFirst:(BOOL)clearFirst
                           pressEnter:(BOOL)pressEnter
                 allowStealthFallback:(BOOL)allowStealthFallback;
@end

@interface AgyNativeWindowService : NSObject
+ (instancetype)shared;
- (NSArray<NSDictionary *> *)listWindows;
- (NSDictionary *)getWindow:(uint32_t)windowId;
- (BOOL)setVisibilityForPid:(pid_t)pid windowId:(uint32_t)windowId watch:(BOOL)watch;
@end

@implementation AgyNativeWindowService {
    NSSet<NSString *> *_skipOwners;
    NSLock *_stateLock;
    pid_t _previousFrontPid;
}

+ (instancetype)shared {
    static AgyNativeWindowService *inst = nil;
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        inst = [[AgyNativeWindowService alloc] init];
    });
    return inst;
}

- (instancetype)init {
    self = [super init];
    if (self) {
        _skipOwners = [NSSet setWithArray:@[
            @"Window Server", @"Dock", @"Control Center", @"Notification Center",
            @"Spotlight", @"SystemUIServer", @"TextInputMenuAgent", @"CoreServicesUIAgent",
            @"agy-hud", @"agy-native", @"agy-computer-use", @"AGY Computer Use", @"Wallpaper"
        ]];
        _stateLock = [[NSLock alloc] init];
        _previousFrontPid = 0;
    }
    return self;
}

static pid_t agy_topmost_window_pid_live(void) {
    CGWindowListOption opts = kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements;
    CFArrayRef rawList = CGWindowListCopyWindowInfo(opts, kCGNullWindowID);
    if (!rawList) return 0;
    NSArray *list = CFBridgingRelease(rawList);
    pid_t myPid = getpid();
    for (NSDictionary *item in list) {
        NSNumber *layerNum = item[(id)kCGWindowLayer];
        if (!layerNum || layerNum.intValue != 0) continue;
        NSNumber *alphaNum = item[(id)kCGWindowAlpha];
        if (alphaNum && alphaNum.doubleValue <= 0.01) continue;
        NSString *owner = item[(id)kCGWindowOwnerName] ?: @"";
        if (owner.length == 0 ||
            [owner isEqualToString:@"Window Server"] ||
            [owner isEqualToString:@"Dock"] ||
            [owner isEqualToString:@"Control Center"] ||
            [owner isEqualToString:@"SystemUIServer"] ||
            [owner isEqualToString:@"Notification Center"] ||
            [owner isEqualToString:@"Spotlight"] ||
            [owner containsString:@"agy-computer-use"] ||
            [owner containsString:@"agy-hud"]) {
            continue;
        }
        NSDictionary *bounds = item[(id)kCGWindowBounds];
        if (!bounds) continue;
        double w = [bounds[@"Width"] doubleValue];
        double h = [bounds[@"Height"] doubleValue];
        if (w < 120.0 || h < 60.0) continue;
        NSNumber *pidNum = item[(id)kCGWindowOwnerPID];
        if (!pidNum) continue;
        pid_t p = (pid_t)pidNum.intValue;
        if (p > 0 && p != myPid) return p;
    }
    return 0;
}

static pid_t agy_live_frontmost_pid(void) {
    // CRITICAL: In a headless Rust CLI without a running main NSRunLoop,
    // [NSWorkspace sharedWorkspace].frontmostApplication is cached & stale!
    // 1. Try AXSystemWide -> kAXFocusedApplicationAttribute (<0.5ms when responsive).
    AXUIElementRef sysWide = AXUIElementCreateSystemWide();
    if (sysWide) {
        AXUIElementSetMessagingTimeout(sysWide, 0.12f);
        CFTypeRef appRef = NULL;
        if (AXUIElementCopyAttributeValue(sysWide, kAXFocusedApplicationAttribute, &appRef) == kAXErrorSuccess && appRef) {
            pid_t pid = 0;
            AXUIElementGetPid((AXUIElementRef)appRef, &pid);
            CFRelease(appRef);
            CFRelease(sysWide);
            if (pid > 0) return pid;
        }
        CFRelease(sysWide);
    }
    // 2. Live WindowServer Z-order fallback (0.2ms, never stale, never blocked by Qt6/WeChat AX).
    pid_t topPid = agy_topmost_window_pid_live();
    if (topPid > 0) return topPid;
    NSRunningApplication *fg = [NSWorkspace sharedWorkspace].frontmostApplication;
    return fg ? fg.processIdentifier : 0;
}

static BOOL agy_is_pid_frontmost_live(pid_t pid) {
    if (pid <= 0) return NO;
    // Fast direct check via app's own kAXFrontmostAttribute
    AXUIElementRef appEl = AXUIElementCreateApplication(pid);
    if (appEl) {
        AXUIElementSetMessagingTimeout(appEl, 0.10f);
        CFTypeRef val = NULL;
        if (AXUIElementCopyAttributeValue(appEl, kAXFrontmostAttribute, &val) == kAXErrorSuccess && val) {
            BOOL isFront = (CFGetTypeID(val) == CFBooleanGetTypeID() && CFBooleanGetValue((CFBooleanRef)val));
            CFRelease(val);
            CFRelease(appEl);
            if (isFront) return YES;
        } else {
            CFRelease(appEl);
        }
    }
    if (agy_live_frontmost_pid() == pid) return YES;
    return (agy_topmost_window_pid_live() == pid);
}

static BOOL agy_activate_pid_live(pid_t pid, uint32_t windowId) {
    if (pid <= 0) return NO;
    NSRunningApplication *app = [NSRunningApplication runningApplicationWithProcessIdentifier:pid];
    if (!app || app.terminated) return NO;
    [app unhide];
    // 1. Synchronous AXFrontmost works reliably even without an AppKit RunLoop (macOS 14/15/27)!
    AXUIElementRef appEl = AXUIElementCreateApplication(pid);
    if (appEl) {
        AXUIElementSetMessagingTimeout(appEl, 0.05f);
        AXUIElementSetAttributeValue(appEl, kAXFrontmostAttribute, kCFBooleanTrue);
        if (windowId > 0) {
            CFTypeRef winRef = NULL;
            if (AXUIElementCopyAttributeValue(appEl, kAXFocusedWindowAttribute, &winRef) == kAXErrorSuccess && winRef) {
                AXUIElementPerformAction((AXUIElementRef)winRef, kAXRaiseAction);
                CFRelease(winRef);
            } else if (AXUIElementCopyAttributeValue(appEl, kAXMainWindowAttribute, &winRef) == kAXErrorSuccess && winRef) {
                AXUIElementPerformAction((AXUIElementRef)winRef, kAXRaiseAction);
                CFRelease(winRef);
            }
        }
        CFRelease(appEl);
    }
    // 2. Also call NSRunningApplication activation as reinforcement
    [app activateWithOptions:(NSApplicationActivateAllWindows | NSApplicationActivateIgnoringOtherApps)];
    return YES;
}

- (NSArray<NSDictionary *> *)listWindows {
    CGWindowListOption opts = kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements;
    CFArrayRef rawList = CGWindowListCopyWindowInfo(opts, kCGNullWindowID);
    if (!rawList) return @[];

    NSArray *list = CFBridgingRelease(rawList);
    pid_t myPid = getpid();
    pid_t frontPid = agy_live_frontmost_pid();
    NSMutableArray<NSDictionary *> *out = [NSMutableArray array];
    BOOL frontAssigned = NO;

    for (NSDictionary *item in list) {
        NSNumber *layerNum = item[(id)kCGWindowLayer];
        if (!layerNum) continue;
        int layer = layerNum.intValue;
        // Include normal windows (0) plus app floating/modal/sheet windows (1..19, e.g. DaVinci Resolve, NSOpenPanel).
        // Exclude Dock (20), Status/MenuBar (24-25), ScreenSaver/Overlays (>=20), and Desktop (<0).
        if (layer < 0 || layer > 19) continue;

        NSNumber *alphaNum = item[(id)kCGWindowAlpha];
        if (alphaNum && alphaNum.doubleValue <= 0.01) continue;

        NSString *owner = item[(id)kCGWindowOwnerName] ?: @"";
        if (owner.length == 0 || [_skipOwners containsObject:owner]) continue;

        NSNumber *widNum = item[(id)kCGWindowNumber];
        NSNumber *pidNum = item[(id)kCGWindowOwnerPID];
        if (!widNum || !pidNum) continue;
        pid_t pidVal = (pid_t)pidNum.intValue;
        if (pidVal == myPid) continue;

        NSDictionary *bounds = item[(id)kCGWindowBounds];
        if (!bounds) continue;
        double x = [bounds[@"X"] doubleValue];
        double y = [bounds[@"Y"] doubleValue];
        double w = [bounds[@"Width"] doubleValue];
        double h = [bounds[@"Height"] doubleValue];
        if (w < 120.0 || h < 60.0) continue;

        NSString *title = item[(id)kCGWindowName] ?: @"";
        if (title.length == 0) {
            title = (layer > 0) ? [NSString stringWithFormat:@"[Modal] %@", owner] : owner;
        }
        BOOL isFg = NO;
        if (!frontAssigned && frontPid > 0 && pidVal == frontPid) {
            isFg = YES;
            frontAssigned = YES;
        }

        [out addObject:@{
            @"window_id": [NSString stringWithFormat:@"%u", widNum.unsignedIntValue],
            @"pid": @(pidVal),
            @"app": owner,
            @"title": title,
            @"left": @((NSInteger)llround(x)),
            @"top": @((NSInteger)llround(y)),
            @"width": @((NSInteger)llround(w)),
            @"height": @((NSInteger)llround(h)),
            @"is_foreground": @(isFg),
            @"is_minimized": @NO
        }];
    }
    if (!frontAssigned && out.count > 0) {
        NSMutableDictionary *first = [out[0] mutableCopy];
        first[@"is_foreground"] = @YES;
        out[0] = first;
    }
    return out;
}

- (NSDictionary *)getWindow:(uint32_t)windowId {
    if (windowId == 0) return nil;
    NSString *targetStr = [NSString stringWithFormat:@"%u", windowId];
    for (NSDictionary *w in [self listWindows]) {
        if ([w[@"window_id"] isEqualToString:targetStr]) {
            return w;
        }
    }
    return nil;
}

- (BOOL)setVisibilityForPid:(pid_t)pid windowId:(uint32_t)windowId watch:(BOOL)watch {
    if (watch) {
        pid_t curPid = agy_live_frontmost_pid();
        if (curPid > 0 && curPid != pid) {
            [_stateLock lock];
            _previousFrontPid = curPid;
            [_stateLock unlock];
        }
        BOOL ok = agy_activate_pid_live(pid, windowId);
        if (ok && windowId > 0) {
            [[AgyAXSemanticEngine shared] raiseWindowForPid:pid windowId:windowId];
        }
        return ok;
    } else {
        [_stateLock lock];
        pid_t prevPid = _previousFrontPid;
        [_stateLock unlock];

        if (prevPid > 0 && prevPid != pid) {
            if (agy_activate_pid_live(prevPid, 0)) {
                return YES;
            }
        }
        for (NSRunningApplication *app in [NSWorkspace sharedWorkspace].runningApplications) {
            if (app.processIdentifier == pid) continue;
            NSString *n = app.localizedName.lowercaseString ?: @"";
            NSString *b = app.bundleIdentifier.lowercaseString ?: @"";
            if ([n containsString:@"antigravity"] || [b containsString:@"antigravity"] || [b containsString:@"jetski"]) {
                return agy_activate_pid_live(app.processIdentifier, 0);
            }
        }
        for (NSRunningApplication *app in [NSWorkspace sharedWorkspace].runningApplications) {
            if (app.activationPolicy == NSApplicationActivationPolicyRegular &&
                app.processIdentifier != pid && !app.hidden) {
                return agy_activate_pid_live(app.processIdentifier, 0);
            }
        }
        return YES;
    }
}

@end

// ============================================================================
// MARK: - Native CGEvent Input Engine (Silent PID + Micro-Stealth + FG HID)
// ============================================================================

@interface AgyNativeInputEngine : NSObject
+ (instancetype)shared;

// Silent per-window (CGEventPostToPid)
- (BOOL)postClickToPid:(pid_t)pid screenX:(double)sx screenY:(double)sy button:(NSString *)button clicks:(int32_t)clicks;
- (BOOL)postMoveToPid:(pid_t)pid screenX:(double)sx screenY:(double)sy;
- (BOOL)postDragToPid:(pid_t)pid x1:(double)x1 y1:(double)y1 x2:(double)x2 y2:(double)y2;
- (BOOL)postScrollToPid:(pid_t)pid direction:(NSString *)direction ticks:(int32_t)ticks;
- (BOOL)postKeyToPid:(pid_t)pid keys:(NSString *)keys;
- (BOOL)postUnicodeToPid:(pid_t)pid text:(NSString *)text;

// 35ms Micro-Stealth Focus Tap (restores previous frontmost app + cursor)
- (BOOL)stealthClickPid:(pid_t)pid windowId:(uint32_t)wid screenX:(double)sx screenY:(double)sy button:(NSString *)button clicks:(int32_t)clicks;
- (BOOL)stealthKeyPid:(pid_t)pid windowId:(uint32_t)wid keys:(NSString *)keys;
- (BOOL)stealthTypePid:(pid_t)pid windowId:(uint32_t)wid hasXY:(BOOL)hasXY screenX:(double)sx screenY:(double)sy text:(NSString *)text clearFirst:(BOOL)clearFirst pressEnter:(BOOL)pressEnter;

// Foreground desktop HID (kCGHIDEventTap)
- (BOOL)pasteTextViaClipboard:(NSString *)text toPid:(pid_t)pid useHid:(BOOL)useHid;
- (BOOL)fgTypeNoLock:(NSString *)text;
- (BOOL)fgClickX:(double)x y:(double)y button:(NSString *)button clicks:(int32_t)clicks;
- (BOOL)fgMoveX:(double)x y:(double)y;
- (BOOL)fgScrollX:(double)x y:(double)y direction:(NSString *)direction ticks:(int32_t)ticks;
- (BOOL)fgDragSX:(double)sx sy:(double)sy ex:(double)ex ey:(double)ey;
- (BOOL)fgKey:(NSString *)keys;
- (BOOL)fgType:(NSString *)text clearFirst:(BOOL)clearFirst pressEnter:(BOOL)pressEnter;
@end

@implementation AgyNativeInputEngine {
    NSLock *_stealthLock;
    NSDictionary<NSString *, NSNumber *> *_keyCodes;
}

+ (instancetype)shared {
    static AgyNativeInputEngine *inst = nil;
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        inst = [[AgyNativeInputEngine alloc] init];
    });
    return inst;
}

- (instancetype)init {
    self = [super init];
    if (self) {
        _stealthLock = [[NSLock alloc] init];
        _keyCodes = @{
            @"a": @0, @"s": @1, @"d": @2, @"f": @3, @"h": @4, @"g": @5, @"z": @6, @"x": @7, @"c": @8, @"v": @9,
            @"b": @11, @"q": @12, @"w": @13, @"e": @14, @"r": @15, @"y": @16, @"t": @17,
            @"1": @18, @"2": @19, @"3": @20, @"4": @21, @"6": @22, @"5": @23, @"=": @24,
            @"9": @25, @"7": @26, @"-": @27, @"8": @28, @"0": @29, @"]": @30, @"o": @31,
            @"u": @32, @"[": @33, @"i": @34, @"p": @35, @"enter": @36, @"return": @36,
            @"l": @37, @"j": @38, @"'": @39, @"k": @40, @";": @41, @"\\": @42, @",": @43,
            @"/": @44, @"n": @45, @"m": @46, @".": @47, @"tab": @48, @"space": @49, @"`": @50,
            @"backspace": @51, @"esc": @53, @"escape": @53,
            @"command": @55, @"cmd": @55, @"shift": @56, @"capslock": @57,
            @"option": @58, @"alt": @58, @"ctrl": @59, @"control": @59,
            @"delete": @117, @"home": @115, @"end": @119, @"pageup": @116, @"pagedown": @121,
            @"left": @123, @"right": @124, @"down": @125, @"up": @126,
            @"f1": @122, @"f2": @120, @"f3": @99, @"f4": @118, @"f5": @96, @"f6": @97,
            @"f7": @98, @"f8": @100, @"f9": @101, @"f10": @109, @"f11": @103, @"f12": @111
        };
    }
    return self;
}

- (void)parseKeySpec:(NSString *)keys outKeyCode:(CGKeyCode *)outKC outFlags:(CGEventFlags *)outFlags {
    NSString *norm = [keys stringByReplacingOccurrencesOfString:@"-" withString:@"+"];
    NSArray<NSString *> *rawParts = [norm componentsSeparatedByString:@"+"];
    NSMutableArray<NSString *> *parts = [NSMutableArray array];
    NSCharacterSet *ws = [NSCharacterSet whitespaceAndNewlineCharacterSet];
    for (NSString *p in rawParts) {
        NSString *t = [[p stringByTrimmingCharactersInSet:ws] lowercaseString];
        if (t.length > 0) [parts addObject:t];
    }
    if (parts.count == 0) {
        *outKC = 36;
        *outFlags = 0;
        return;
    }
    CGEventFlags flags = 0;
    for (NSUInteger i = 0; i + 1 < parts.count; i++) {
        NSString *mod = parts[i];
        if ([mod isEqualToString:@"cmd"] || [mod isEqualToString:@"command"] ||
            [mod isEqualToString:@"super"] || [mod isEqualToString:@"win"] || [mod isEqualToString:@"meta"]) {
            flags |= kCGEventFlagMaskCommand;
        } else if ([mod isEqualToString:@"shift"]) {
            flags |= kCGEventFlagMaskShift;
        } else if ([mod isEqualToString:@"alt"] || [mod isEqualToString:@"opt"] || [mod isEqualToString:@"option"]) {
            flags |= kCGEventFlagMaskAlternate;
        } else if ([mod isEqualToString:@"ctrl"] || [mod isEqualToString:@"control"]) {
            flags |= kCGEventFlagMaskControl;
        }
    }
    NSNumber *kcNum = _keyCodes[parts.lastObject];
    *outKC = kcNum ? (CGKeyCode)kcNum.unsignedShortValue : 36;
    *outFlags = flags;
}

static void agy_mouse_types_for_button(NSString *button, CGEventType *outDown, CGEventType *outUp, CGMouseButton *outBtn) {
    NSString *b = button.lowercaseString ?: @"left";
    if ([b isEqualToString:@"right"]) {
        *outDown = kCGEventRightMouseDown;
        *outUp = kCGEventRightMouseUp;
        *outBtn = kCGMouseButtonRight;
    } else if ([b isEqualToString:@"middle"]) {
        *outDown = kCGEventOtherMouseDown;
        *outUp = kCGEventOtherMouseUp;
        *outBtn = kCGMouseButtonCenter;
    } else {
        *outDown = kCGEventLeftMouseDown;
        *outUp = kCGEventLeftMouseUp;
        *outBtn = kCGMouseButtonLeft;
    }
}

- (BOOL)postClickToPid:(pid_t)pid screenX:(double)sx screenY:(double)sy button:(NSString *)button clicks:(int32_t)clicks {
    CGPoint pt = CGPointMake(sx, sy);
    CGEventType downType, upType;
    CGMouseButton btn;
    agy_mouse_types_for_button(button, &downType, &upType, &btn);
    int32_t n = clicks < 1 ? 1 : (clicks > 3 ? 3 : clicks);

    for (int32_t idx = 1; idx <= n; idx++) {
        CGEventRef down = CGEventCreateMouseEvent(NULL, downType, pt, btn);
        CGEventRef up = CGEventCreateMouseEvent(NULL, upType, pt, btn);
        if (down && up) {
            CGEventSetIntegerValueField(down, kCGMouseEventClickState, idx);
            CGEventSetIntegerValueField(up, kCGMouseEventClickState, idx);
            CGEventPostToPid(pid, down);
            usleep(8000);
            CGEventPostToPid(pid, up);
            if (idx < n) usleep(15000);
        }
        if (down) CFRelease(down);
        if (up) CFRelease(up);
    }
    return YES;
}

- (BOOL)postMoveToPid:(pid_t)pid screenX:(double)sx screenY:(double)sy {
    CGEventRef ev = CGEventCreateMouseEvent(NULL, kCGEventMouseMoved, CGPointMake(sx, sy), kCGMouseButtonLeft);
    if (!ev) return NO;
    CGEventPostToPid(pid, ev);
    CFRelease(ev);
    return YES;
}

- (BOOL)postDragToPid:(pid_t)pid x1:(double)x1 y1:(double)y1 x2:(double)x2 y2:(double)y2 {
    CGEventRef down = CGEventCreateMouseEvent(NULL, kCGEventLeftMouseDown, CGPointMake(x1, y1), kCGMouseButtonLeft);
    if (down) {
        CGEventPostToPid(pid, down);
        CFRelease(down);
    }
    const int steps = 5;
    for (int i = 1; i <= steps; i++) {
        double t = (double)i / (double)steps;
        CGPoint p = CGPointMake(x1 + (x2 - x1) * t, y1 + (y2 - y1) * t);
        CGEventRef drag = CGEventCreateMouseEvent(NULL, kCGEventLeftMouseDragged, p, kCGMouseButtonLeft);
        if (drag) {
            CGEventPostToPid(pid, drag);
            CFRelease(drag);
            usleep(6000);
        }
    }
    CGEventRef up = CGEventCreateMouseEvent(NULL, kCGEventLeftMouseUp, CGPointMake(x2, y2), kCGMouseButtonLeft);
    if (up) {
        CGEventPostToPid(pid, up);
        CFRelease(up);
    }
    return YES;
}

- (BOOL)postScrollToPid:(pid_t)pid direction:(NSString *)direction ticks:(int32_t)ticks {
    NSString *d = direction.lowercaseString ?: @"down";
    int32_t t = ticks < 1 ? 1 : (ticks > 30 ? 30 : ticks);
    int32_t amt = t * 3;
    int32_t dy = [d isEqualToString:@"down"] ? -amt : ([d isEqualToString:@"up"] ? amt : 0);
    int32_t dx = [d isEqualToString:@"right"] ? -amt : ([d isEqualToString:@"left"] ? amt : 0);
    CGEventRef ev = CGEventCreateScrollWheelEvent(NULL, kCGScrollEventUnitLine, 2, dy, dx);
    if (!ev) return NO;
    CGEventPostToPid(pid, ev);
    CFRelease(ev);
    return YES;
}

- (BOOL)postKeyToPid:(pid_t)pid keys:(NSString *)keys {
    CGKeyCode kc = 36;
    CGEventFlags flags = 0;
    [self parseKeySpec:keys outKeyCode:&kc outFlags:&flags];
    CGEventRef down = CGEventCreateKeyboardEvent(NULL, kc, true);
    CGEventRef up = CGEventCreateKeyboardEvent(NULL, kc, false);
    if (!down || !up) {
        if (down) CFRelease(down);
        if (up) CFRelease(up);
        return NO;
    }
    if (flags != 0) {
        CGEventSetFlags(down, flags);
        CGEventSetFlags(up, flags);
    }
    CGEventPostToPid(pid, down);
    usleep(8000);
    CGEventPostToPid(pid, up);
    CFRelease(down);
    CFRelease(up);
    return YES;
}

- (BOOL)postUnicodeToPid:(pid_t)pid text:(NSString *)text {
    if (text.length == 0) return YES;
    NSUInteger len = text.length;
    const NSUInteger chunkSize = 16;
    UniChar buf[16];
    for (NSUInteger idx = 0; idx < len; idx += chunkSize) {
        NSUInteger cnt = MIN(chunkSize, len - idx);
        [text getCharacters:buf range:NSMakeRange(idx, cnt)];
        CGEventRef down = CGEventCreateKeyboardEvent(NULL, 0, true);
        CGEventRef up = CGEventCreateKeyboardEvent(NULL, 0, false);
        if (down && up) {
            CGEventKeyboardSetUnicodeString(down, cnt, buf);
            CGEventKeyboardSetUnicodeString(up, cnt, buf);
            CGEventPostToPid(pid, down);
            CGEventPostToPid(pid, up);
        }
        if (down) CFRelease(down);
        if (up) CFRelease(up);
    }
    return YES;
}

static NSData *agy_run_pbpaste(void) {
    NSTask *task = [[NSTask alloc] init];
    task.executableURL = [NSURL fileURLWithPath:@"/usr/bin/pbpaste"];
    task.environment = @{@"LANG": @"en_US.UTF-8", @"LC_ALL": @"en_US.UTF-8", @"LC_CTYPE": @"UTF-8"};
    NSPipe *outPipe = [NSPipe pipe];
    task.standardOutput = outPipe;
    task.standardError = [NSPipe pipe];
    NSError *err = nil;
    if (![task launchAndReturnError:&err]) {
        return nil;
    }
    NSData *data = [[outPipe fileHandleForReading] readDataToEndOfFile];
    [task waitUntilExit];
    return data;
}

static BOOL agy_run_pbcopy(NSData *utf8Data) {
    NSTask *task = [[NSTask alloc] init];
    task.executableURL = [NSURL fileURLWithPath:@"/usr/bin/pbcopy"];
    task.environment = @{@"LANG": @"en_US.UTF-8", @"LC_ALL": @"en_US.UTF-8", @"LC_CTYPE": @"UTF-8"};
    NSPipe *inPipe = [NSPipe pipe];
    task.standardInput = inPipe;
    task.standardError = [NSPipe pipe];
    NSError *err = nil;
    if (![task launchAndReturnError:&err]) {
        return NO;
    }
    NSFileHandle *wh = [inPipe fileHandleForWriting];
    if (utf8Data.length > 0) {
        [wh writeData:utf8Data];
    }
    [wh closeFile];
    [task waitUntilExit];
    return (task.terminationStatus == 0);
}

static BOOL agy_sync_pasteboard_set_utf8(NSString *text, NSData *__autoreleasing *outSavedUtf8, BOOL *outHadSaved) {
    if (outSavedUtf8) *outSavedUtf8 = nil;
    if (outHadSaved) *outHadSaved = NO;
    NSData *existing = agy_run_pbpaste();
    if (existing != nil) {
        if (outSavedUtf8) *outSavedUtf8 = existing;
        if (outHadSaved) *outHadSaved = YES;
    }
    NSData *utf8 = [text dataUsingEncoding:NSUTF8StringEncoding] ?: [NSData data];
    return agy_run_pbcopy(utf8);
}

static void agy_sync_pasteboard_restore_utf8(NSData *savedUtf8, BOOL hadSaved, NSString *injectedText) {
    if (!hadSaved) return;
    // Only restore if clipboard still holds what we injected (never clobber user's own Cmd+C!)
    NSData *current = agy_run_pbpaste();
    NSData *expected = [injectedText dataUsingEncoding:NSUTF8StringEncoding] ?: [NSData data];
    if (current && [current isEqualToData:expected]) {
        agy_run_pbcopy(savedUtf8 ?: [NSData data]);
    }
}

- (BOOL)pasteTextViaClipboard:(NSString *)text toPid:(pid_t)pid useHid:(BOOL)useHid {
    if (text.length == 0) return YES;
    // Synchronous /usr/bin/pbcopy + pbpaste (~12ms, ZERO AppKit main-RunLoop hang!).
    // 100% immune to Chinese IME interception and Qt/NSOpenPanel dropping CGEvent unicode keycode=0!
    BOOL pasted = NO;
    [_stealthLock lock];
    @try {
        NSData *savedUtf8 = nil;
        BOOL hadSaved = NO;
        BOOL setOk = agy_sync_pasteboard_set_utf8(text, &savedUtf8, &hadSaved);
        if (setOk) {
            usleep(12000);
            CGEventRef down = CGEventCreateKeyboardEvent(NULL, 9, true);   // 'v'
            CGEventRef up = CGEventCreateKeyboardEvent(NULL, 9, false);
            if (down && up) {
                CGEventSetFlags(down, kCGEventFlagMaskCommand);
                CGEventSetFlags(up, kCGEventFlagMaskCommand);
                if (useHid || pid <= 0) {
                    CGEventPost(kCGHIDEventTap, down);
                    usleep(10000);
                    CGEventPost(kCGHIDEventTap, up);
                } else {
                    CGEventPostToPid(pid, down);
                    usleep(10000);
                    CGEventPostToPid(pid, up);
                }
                pasted = YES;
            }
            if (down) CFRelease(down);
            if (up) CFRelease(up);
            // Allow Qt / AppKit / Electron target to read clipboard before restoring user's clipboard
            usleep(95000);
            agy_sync_pasteboard_restore_utf8(savedUtf8, hadSaved, text);
        }
    } @finally {
        [_stealthLock unlock];
    }
    return pasted;
}

- (BOOL)withMicroStealthFocusPid:(pid_t)pid windowId:(uint32_t)wid body:(dispatch_block_t)body {
    BOOL executed = NO;
    [_stealthLock lock];
    @try {
        pid_t prevPid = agy_live_frontmost_pid();
        CGEventRef curEv = CGEventCreate(NULL);
        BOOL hasPrevCursor = (curEv != NULL);
        CGPoint prevCursor = hasPrevCursor ? CGEventGetLocation(curEv) : CGPointZero;
        if (curEv) CFRelease(curEv);

        BOOL needSwitch = !agy_is_pid_frontmost_live(pid);
        BOOL targetActive = !needSwitch;
        if (needSwitch) {
            if (agy_activate_pid_live(pid, wid)) {
                // Poll LIVE frontmost status via AXFrontmost + AXSystemWide + WindowServer Z-order up to 240ms!
                // SAFETY: NEVER send kCGHIDEventTap clicks/pastes if targetApp failed to activate!
                for (int i = 0; i < 24; i++) {
                    usleep(10000);
                    if (agy_is_pid_frontmost_live(pid)) {
                        targetActive = YES;
                        break;
                    }
                }
                if (targetActive) {
                    usleep(40000);
                }
            }
        }

        if (targetActive) {
            if (body) body();
            executed = YES;
            usleep(25000);
        }

        if (hasPrevCursor) {
            CGWarpMouseCursorPosition(prevCursor);
        }
        if (needSwitch && targetActive && prevPid > 0 && prevPid != pid) {
            agy_activate_pid_live(prevPid, 0);
        }
    } @finally {
        [_stealthLock unlock];
    }
    return executed;
}

- (BOOL)stealthClickPid:(pid_t)pid windowId:(uint32_t)wid screenX:(double)sx screenY:(double)sy button:(NSString *)button clicks:(int32_t)clicks {
    CGPoint pt = CGPointMake(sx, sy);
    CGEventType downType, upType;
    CGMouseButton btn;
    agy_mouse_types_for_button(button, &downType, &upType, &btn);
    int32_t n = clicks < 1 ? 1 : (clicks > 3 ? 3 : clicks);

    return [self withMicroStealthFocusPid:pid windowId:wid body:^{
        for (int32_t idx = 1; idx <= n; idx++) {
            CGEventRef down = CGEventCreateMouseEvent(NULL, downType, pt, btn);
            CGEventRef up = CGEventCreateMouseEvent(NULL, upType, pt, btn);
            if (down && up) {
                CGEventSetIntegerValueField(down, kCGMouseEventClickState, idx);
                CGEventSetIntegerValueField(up, kCGMouseEventClickState, idx);
                CGEventPost(kCGHIDEventTap, down);
                usleep(10000);
                CGEventPost(kCGHIDEventTap, up);
                if (idx < n) usleep(15000);
            }
            if (down) CFRelease(down);
            if (up) CFRelease(up);
        }
    }];
}

- (BOOL)stealthKeyPid:(pid_t)pid windowId:(uint32_t)wid keys:(NSString *)keys {
    CGKeyCode kc = 36;
    CGEventFlags flags = 0;
    [self parseKeySpec:keys outKeyCode:&kc outFlags:&flags];

    return [self withMicroStealthFocusPid:pid windowId:wid body:^{
        CGEventRef down = CGEventCreateKeyboardEvent(NULL, kc, true);
        CGEventRef up = CGEventCreateKeyboardEvent(NULL, kc, false);
        if (down && up) {
            if (flags != 0) {
                CGEventSetFlags(down, flags);
                CGEventSetFlags(up, flags);
            }
            CGEventPost(kCGHIDEventTap, down);
            usleep(10000);
            CGEventPost(kCGHIDEventTap, up);
        }
        if (down) CFRelease(down);
        if (up) CFRelease(up);
    }];
}

- (BOOL)stealthTypePid:(pid_t)pid windowId:(uint32_t)wid hasXY:(BOOL)hasXY screenX:(double)sx screenY:(double)sy text:(NSString *)text clearFirst:(BOOL)clearFirst pressEnter:(BOOL)pressEnter {
    // Note: use inline clipboard save/restore inside withMicroStealthFocusPid (avoid recursive _stealthLock!)
    return [self withMicroStealthFocusPid:pid windowId:wid body:^{
        if (hasXY) {
            CGPoint pt = CGPointMake(sx, sy);
            CGEventRef d = CGEventCreateMouseEvent(NULL, kCGEventLeftMouseDown, pt, kCGMouseButtonLeft);
            CGEventRef u = CGEventCreateMouseEvent(NULL, kCGEventLeftMouseUp, pt, kCGMouseButtonLeft);
            if (d && u) {
                CGEventPost(kCGHIDEventTap, d);
                usleep(10000);
                CGEventPost(kCGHIDEventTap, u);
                usleep(25000);
            }
            if (d) CFRelease(d);
            if (u) CFRelease(u);
        }
        if (clearFirst) {
            [self fgKey:@"cmd+a"];
            usleep(15000);
            [self fgKey:@"backspace"];
            usleep(15000);
        }
        if (text.length > 0) {
            [self fgTypeNoLock:text];
        }
        if (pressEnter) {
            usleep(20000);
            [self fgKey:@"enter"];
        }
    }];
}

// Foreground HID input (kCGHIDEventTap)
- (BOOL)fgClickX:(double)x y:(double)y button:(NSString *)button clicks:(int32_t)clicks {
    CGPoint pt = CGPointMake(x, y);
    CGEventType downType, upType;
    CGMouseButton btn;
    agy_mouse_types_for_button(button, &downType, &upType, &btn);
    int32_t n = clicks < 1 ? 1 : (clicks > 3 ? 3 : clicks);

    CGEventRef mv = CGEventCreateMouseEvent(NULL, kCGEventMouseMoved, pt, kCGMouseButtonLeft);
    if (mv) {
        CGEventPost(kCGHIDEventTap, mv);
        CFRelease(mv);
        usleep(4000);
    }
    for (int32_t idx = 1; idx <= n; idx++) {
        CGEventRef down = CGEventCreateMouseEvent(NULL, downType, pt, btn);
        CGEventRef up = CGEventCreateMouseEvent(NULL, upType, pt, btn);
        if (down && up) {
            CGEventSetIntegerValueField(down, kCGMouseEventClickState, idx);
            CGEventSetIntegerValueField(up, kCGMouseEventClickState, idx);
            CGEventPost(kCGHIDEventTap, down);
            usleep(8000);
            CGEventPost(kCGHIDEventTap, up);
            if (idx < n) usleep(15000);
        }
        if (down) CFRelease(down);
        if (up) CFRelease(up);
    }
    return YES;
}

- (BOOL)fgMoveX:(double)x y:(double)y {
    CGPoint pt = CGPointMake(x, y);
    CGEventRef ev = CGEventCreateMouseEvent(NULL, kCGEventMouseMoved, pt, kCGMouseButtonLeft);
    if (!ev) return NO;
    CGEventPost(kCGHIDEventTap, ev);
    CFRelease(ev);
    return YES;
}

- (BOOL)fgScrollX:(double)x y:(double)y direction:(NSString *)direction ticks:(int32_t)ticks {
    [self fgMoveX:x y:y];
    usleep(5000);
    NSString *d = direction.lowercaseString ?: @"down";
    int32_t t = ticks < 1 ? 1 : (ticks > 30 ? 30 : ticks);
    int32_t amt = t * 3;
    int32_t dy = [d isEqualToString:@"down"] ? -amt : ([d isEqualToString:@"up"] ? amt : 0);
    int32_t dx = [d isEqualToString:@"right"] ? -amt : ([d isEqualToString:@"left"] ? amt : 0);
    CGEventRef ev = CGEventCreateScrollWheelEvent(NULL, kCGScrollEventUnitLine, 2, dy, dx);
    if (!ev) return NO;
    CGEventPost(kCGHIDEventTap, ev);
    CFRelease(ev);
    return YES;
}

- (BOOL)fgDragSX:(double)sx sy:(double)sy ex:(double)ex ey:(double)ey {
    CGEventRef mv = CGEventCreateMouseEvent(NULL, kCGEventMouseMoved, CGPointMake(sx, sy), kCGMouseButtonLeft);
    if (mv) {
        CGEventPost(kCGHIDEventTap, mv);
        CFRelease(mv);
        usleep(5000);
    }
    CGEventRef down = CGEventCreateMouseEvent(NULL, kCGEventLeftMouseDown, CGPointMake(sx, sy), kCGMouseButtonLeft);
    if (down) {
        CGEventPost(kCGHIDEventTap, down);
        CFRelease(down);
        usleep(8000);
    }
    const int steps = 8;
    for (int i = 1; i <= steps; i++) {
        double t = (double)i / (double)steps;
        CGPoint p = CGPointMake(sx + (ex - sx) * t, sy + (ey - sy) * t);
        CGEventRef drag = CGEventCreateMouseEvent(NULL, kCGEventLeftMouseDragged, p, kCGMouseButtonLeft);
        if (drag) {
            CGEventPost(kCGHIDEventTap, drag);
            CFRelease(drag);
            usleep(6000);
        }
    }
    CGEventRef up = CGEventCreateMouseEvent(NULL, kCGEventLeftMouseUp, CGPointMake(ex, ey), kCGMouseButtonLeft);
    if (up) {
        CGEventPost(kCGHIDEventTap, up);
        CFRelease(up);
    }
    return YES;
}

- (BOOL)fgKey:(NSString *)keys {
    CGKeyCode kc = 36;
    CGEventFlags flags = 0;
    [self parseKeySpec:keys outKeyCode:&kc outFlags:&flags];
    CGEventRef down = CGEventCreateKeyboardEvent(NULL, kc, true);
    CGEventRef up = CGEventCreateKeyboardEvent(NULL, kc, false);
    if (!down || !up) {
        if (down) CFRelease(down);
        if (up) CFRelease(up);
        return NO;
    }
    if (flags != 0) {
        CGEventSetFlags(down, flags);
        CGEventSetFlags(up, flags);
    }
    CGEventPost(kCGHIDEventTap, down);
    usleep(8000);
    CGEventPost(kCGHIDEventTap, up);
    CFRelease(down);
    CFRelease(up);
    return YES;
}

- (BOOL)fgTypeNoLock:(NSString *)text {
    if (text.length == 0) return YES;
    NSData *savedUtf8 = nil;
    BOOL hadSaved = NO;
    BOOL setOk = agy_sync_pasteboard_set_utf8(text, &savedUtf8, &hadSaved);
    BOOL ok = NO;
    if (setOk) {
        usleep(12000);
        ok = [self fgKey:@"cmd+v"];
        usleep(95000);
        agy_sync_pasteboard_restore_utf8(savedUtf8, hadSaved, text);
    }
    return ok;
}

- (BOOL)fgType:(NSString *)text clearFirst:(BOOL)clearFirst pressEnter:(BOOL)pressEnter {
    if (clearFirst) {
        [self fgKey:@"cmd+a"];
        usleep(15000);
        [self fgKey:@"backspace"];
        usleep(15000);
    }
    if (text.length > 0) {
        // Atomic clipboard paste completely bypasses Chinese IME mangling and Qt/NSOpenPanel unicode drops!
        [self pasteTextViaClipboard:text toPid:0 useHid:YES];
    }
    if (pressEnter) {
        usleep(18000);
        [self fgKey:@"enter"];
    }
    return YES;
}

@end

// ============================================================================
// MARK: - Deep AXUIElement + Apple Vision OCR Revision 2 Hybrid Engine
// ============================================================================

@interface AgyAXElementRecord : NSObject
@property (nonatomic, assign) NSInteger index;
@property (nonatomic, copy) NSString *ref;
@property (nonatomic, copy) NSString *role;
@property (nonatomic, copy) NSString *rawRole;
@property (nonatomic, copy) NSString *name;
@property (nonatomic, copy) NSString *value;
@property (nonatomic, assign) NSInteger normX;
@property (nonatomic, assign) NSInteger normY;
@property (nonatomic, assign) NSInteger width;
@property (nonatomic, assign) NSInteger height;
@property (nonatomic, assign) double screenX;
@property (nonatomic, assign) double screenY;
@property (nonatomic, copy) NSArray<NSString *> *actions;
@property (nonatomic, assign) BOOL enabled;
@property (nonatomic, assign) BOOL focused;
@property (nonatomic, copy) NSString *source;
@property (nonatomic, assign) AXUIElementRef element;

- (NSDictionary *)toDict;
@end

@implementation AgyAXElementRecord

- (void)setElement:(AXUIElementRef)element {
    if (_element == element) return;
    if (_element) CFRelease(_element);
    _element = element ? (AXUIElementRef)CFRetain(element) : NULL;
}

- (void)dealloc {
    if (_element) {
        CFRelease(_element);
        _element = NULL;
    }
}

- (NSDictionary *)toDict {
    return @{
        @"index": @(_index),
        @"ref": _ref ?: @"",
        @"role": _role ?: @"",
        @"name": _name ?: @"",
        @"value": _value ?: @"",
        @"x": @(_normX),
        @"y": @(_normY),
        @"width": @(_width),
        @"height": @(_height),
        @"actions": _actions ?: @[],
        @"enabled": @(_enabled),
        @"focused": @(_focused),
        @"source": _source ?: @"ax"
    };
}

@end

@implementation AgyAXSemanticEngine {
    NSLock *_lock;
    NSMutableSet<NSNumber *> *_enhancedPids;
    NSMutableDictionary<NSString *, NSDictionary<NSString *, AgyAXElementRecord *> *> *_refCache;
    NSSet<NSString *> *_interactiveRoles;
    NSSet<NSString *> *_containerRoles;
}

+ (instancetype)shared {
    static AgyAXSemanticEngine *inst = nil;
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        inst = [[AgyAXSemanticEngine alloc] init];
    });
    return inst;
}

- (instancetype)init {
    self = [super init];
    if (self) {
        _lock = [[NSLock alloc] init];
        _enhancedPids = [[NSMutableSet alloc] init];
        _refCache = [[NSMutableDictionary alloc] init];
        _interactiveRoles = [NSSet setWithArray:@[
            @"AXButton", @"AXTextField", @"AXTextArea", @"AXSearchField", @"AXComboBox",
            @"AXPopUpButton", @"AXMenuButton", @"AXCheckBox", @"AXRadioButton", @"AXLink",
            @"AXMenuItem", @"AXMenuBarItem", @"AXTab", @"AXSlider", @"AXIncrementor",
            @"AXDisclosureTriangle", @"AXSegmentedControl", @"AXRow", @"AXCell",
            @"AXOutlineRow", @"AXSwitch", @"AXToolbarButton", @"AXStaticText"
        ]];
        _containerRoles = [NSSet setWithArray:@[
            @"AXGroup", @"AXSplitGroup", @"AXScrollArea", @"AXWebArea",
            @"AXLayoutArea", @"AXToolbar", @"AXList", @"AXTable", @"AXOutline",
            @"AXBrowser", @"AXColumn"
        ]];
    }
    return self;
}

- (NSString *)normalizeRole:(NSString *)raw {
    if ([raw isEqualToString:@"AXButton"] || [raw isEqualToString:@"AXToolbarButton"]) return @"button";
    if ([raw isEqualToString:@"AXTextField"]) return @"input";
    if ([raw isEqualToString:@"AXSearchField"]) return @"search";
    if ([raw isEqualToString:@"AXTextArea"]) return @"textarea";
    if ([raw isEqualToString:@"AXLink"]) return @"link";
    if ([raw isEqualToString:@"AXCheckBox"] || [raw isEqualToString:@"AXSwitch"]) return @"checkbox";
    if ([raw isEqualToString:@"AXRadioButton"]) return @"radio";
    if ([raw isEqualToString:@"AXPopUpButton"] || [raw isEqualToString:@"AXComboBox"] || [raw isEqualToString:@"AXMenuButton"]) return @"select";
    if ([raw isEqualToString:@"AXTab"]) return @"tab";
    if ([raw isEqualToString:@"AXMenuItem"] || [raw isEqualToString:@"AXMenuBarItem"]) return @"menu_item";
    if ([raw isEqualToString:@"AXSlider"]) return @"slider";
    if ([raw isEqualToString:@"AXRow"] || [raw isEqualToString:@"AXOutlineRow"]) return @"row";
    if ([raw isEqualToString:@"AXCell"]) return @"cell";
    if ([raw isEqualToString:@"AXStaticText"]) return @"text";
    if ([raw isEqualToString:@"AXDisclosureTriangle"]) return @"toggle";
    if ([raw hasPrefix:@"AX"] && raw.length > 2) {
        return [[raw substringFromIndex:2] lowercaseString];
    }
    return [raw lowercaseString] ?: @"";
}

- (void)enableEnhancedAXIfNeededForPid:(pid_t)pid appElement:(AXUIElementRef)appEl {
    NSNumber *key = @(pid);
    [_lock lock];
    BOOL already = [_enhancedPids containsObject:key];
    if (!already) [_enhancedPids addObject:key];
    [_lock unlock];

    if (!already) {
        AXUIElementSetAttributeValue(appEl, CFSTR("AXManualAccessibility"), kCFBooleanTrue);
        AXUIElementSetAttributeValue(appEl, CFSTR("AXEnhancedUserInterface"), kCFBooleanTrue);
    }
}

- (id)axAttr:(AXUIElementRef)el attr:(CFStringRef)attr {
    CFTypeRef val = NULL;
    AXError err = AXUIElementCopyAttributeValue(el, attr, &val);
    if (err != kAXErrorSuccess || !val) return nil;
    return CFBridgingRelease(val);
}

- (NSString *)axString:(AXUIElementRef)el attr:(CFStringRef)attr {
    id v = [self axAttr:el attr:attr];
    if ([v isKindOfClass:[NSString class]]) return (NSString *)v;
    if ([v isKindOfClass:[NSNumber class]]) return [(NSNumber *)v stringValue];
    return @"";
}

- (BOOL)axBool:(AXUIElementRef)el attr:(CFStringRef)attr defaultVal:(BOOL)def {
    id v = [self axAttr:el attr:attr];
    if ([v isKindOfClass:[NSNumber class]]) return [(NSNumber *)v boolValue];
    return def;
}

- (BOOL)axFrame:(AXUIElementRef)el outRect:(CGRect *)outRect {
    CFTypeRef posVal = NULL;
    CFTypeRef sizeVal = NULL;
    if (AXUIElementCopyAttributeValue(el, kAXPositionAttribute, &posVal) != kAXErrorSuccess || !posVal) {
        return NO;
    }
    if (AXUIElementCopyAttributeValue(el, kAXSizeAttribute, &sizeVal) != kAXErrorSuccess || !sizeVal) {
        CFRelease(posVal);
        return NO;
    }
    BOOL ok = NO;
    if (CFGetTypeID(posVal) == AXValueGetTypeID() && CFGetTypeID(sizeVal) == AXValueGetTypeID()) {
        CGPoint pt = CGPointZero;
        CGSize sz = CGSizeZero;
        if (AXValueGetValue((AXValueRef)posVal, kAXValueCGPointType, &pt) &&
            AXValueGetValue((AXValueRef)sizeVal, kAXValueCGSizeType, &sz)) {
            if (outRect) *outRect = CGRectMake(pt.x, pt.y, sz.width, sz.height);
            ok = YES;
        }
    }
    CFRelease(posVal);
    CFRelease(sizeVal);
    return ok;
}

- (NSArray<NSString *> *)axActions:(AXUIElementRef)el {
    CFArrayRef arr = NULL;
    if (AXUIElementCopyActionNames(el, &arr) == kAXErrorSuccess && arr) {
        return CFBridgingRelease(arr);
    }
    return @[];
}

// Traverse ALL standard macOS/Electron/AppKit child attributes without pruning 0x0 containers!
- (NSArray *)axChildren:(AXUIElementRef)el {
    static CFStringRef childAttrs[6];
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        childAttrs[0] = CFSTR("AXChildrenInNavigationOrder");
        childAttrs[1] = kAXChildrenAttribute;
        childAttrs[2] = kAXVisibleChildrenAttribute;
        childAttrs[3] = kAXContentsAttribute;
        childAttrs[4] = kAXRowsAttribute;
        childAttrs[5] = CFSTR("AXColumns");
    });
    for (int i = 0; i < 6; i++) {
        id v = [self axAttr:el attr:childAttrs[i]];
        if ([v isKindOfClass:[NSArray class]] && [(NSArray *)v count] > 0) {
            return (NSArray *)v;
        }
    }
    return @[];
}

- (id)locateTargetAXWindowForPid:(pid_t)pid
                       hasBounds:(BOOL)hasBounds
                    windowBounds:(CGRect)targetB
                        outFrame:(CGRect *)outFrame {
    AXUIElementRef appEl = AXUIElementCreateApplication(pid);
    if (!appEl) return nil;
    AXUIElementSetMessagingTimeout(appEl, 0.06f);
    [self enableEnhancedAXIfNeededForPid:pid appElement:appEl];

    NSMutableArray *candidates = [NSMutableArray array];
    // 1. Focused window & focused UI element's enclosing window/sheet (highest priority for NSOpenPanel/modals!)
    id focused = [self axAttr:appEl attr:kAXFocusedWindowAttribute];
    if (focused) [candidates addObject:focused];
    id focusedEl = [self axAttr:appEl attr:kAXFocusedUIElementAttribute];
    if (focusedEl) {
        id fWin = [self axAttr:(__bridge AXUIElementRef)focusedEl attr:kAXWindowAttribute];
        if (fWin) {
            BOOL dup = NO;
            for (id c in candidates) {
                if (CFEqual((__bridge CFTypeRef)c, (__bridge CFTypeRef)fWin)) { dup = YES; break; }
            }
            if (!dup) [candidates insertObject:fWin atIndex:0];
        }
    }
    id mainW = [self axAttr:appEl attr:kAXMainWindowAttribute];
    if (mainW) {
        BOOL dup = NO;
        for (id c in candidates) {
            if (CFEqual((__bridge CFTypeRef)c, (__bridge CFTypeRef)mainW)) { dup = YES; break; }
        }
        if (!dup) [candidates addObject:mainW];
    }
    id wins = [self axAttr:appEl attr:kAXWindowsAttribute];
    if ([wins isKindOfClass:[NSArray class]]) {
        for (id w in (NSArray *)wins) {
            BOOL dup = NO;
            for (id c in candidates) {
                if (CFEqual((__bridge CFTypeRef)c, (__bridge CFTypeRef)w)) { dup = YES; break; }
            }
            if (!dup) [candidates addObject:w];
        }
    }
    // 2. Also collect attached macOS modal sheets (NSOpenPanel / NSSavePanel / Alerts)!
    NSArray *baseList = [candidates copy];
    for (id w in baseList) {
        id sheets = [self axAttr:(__bridge AXUIElementRef)w attr:CFSTR("AXSheets")];
        if ([sheets isKindOfClass:[NSArray class]]) {
            for (id sh in (NSArray *)sheets) {
                BOOL dup = NO;
                for (id c in candidates) {
                    if (CFEqual((__bridge CFTypeRef)c, (__bridge CFTypeRef)sh)) { dup = YES; break; }
                }
                if (!dup) [candidates insertObject:sh atIndex:0];
            }
        }
    }
    CFRelease(appEl);

    if (candidates.count == 0) return nil;

    if (hasBounds) {
        id bestEl = candidates[0];
        CGRect bestFrame = targetB;
        [self axFrame:(__bridge AXUIElementRef)bestEl outRect:&bestFrame];
        double bestScore = DBL_MAX;
        for (id w in candidates) {
            CGRect f = CGRectZero;
            if ([self axFrame:(__bridge AXUIElementRef)w outRect:&f]) {
                double score = fabs(f.origin.x - targetB.origin.x)
                    + fabs(f.origin.y - targetB.origin.y)
                    + fabs(f.size.width - targetB.size.width) * 0.5
                    + fabs(f.size.height - targetB.size.height) * 0.5;
                if (score < bestScore) {
                    bestScore = score;
                    bestEl = w;
                    bestFrame = f;
                }
            }
        }
        if (outFrame) *outFrame = bestFrame;
        return bestEl;
    }

    id first = candidates[0];
    CGRect f = CGRectMake(0, 0, 1280, 800);
    [self axFrame:(__bridge AXUIElementRef)first outRect:&f];
    if (outFrame) *outFrame = f;
    return first;
}

- (void)raiseWindowForPid:(pid_t)pid windowId:(uint32_t)windowId {
    NSDictionary *winRec = [[AgyNativeWindowService shared] getWindow:windowId];
    BOOL hasB = (winRec != nil);
    CGRect bounds = hasB ? CGRectMake([winRec[@"left"] doubleValue], [winRec[@"top"] doubleValue],
                                      [winRec[@"width"] doubleValue], [winRec[@"height"] doubleValue]) : CGRectZero;
    id axWin = [self locateTargetAXWindowForPid:pid hasBounds:hasB windowBounds:bounds outFrame:NULL];
    if (axWin) {
        AXUIElementPerformAction((__bridge AXUIElementRef)axWin, kAXRaiseAction);
    }
}

- (NSDictionary *)snapshotForPid:(pid_t)pid
                        windowId:(uint32_t)windowId
                       hasBounds:(BOOL)hasBounds
                    windowBounds:(CGRect)windowBounds
                        maxItems:(NSInteger)maxItems
               includeStaticText:(BOOL)includeStaticText
                        maxDepth:(NSInteger)maxDepth
                        budgetMs:(double)budgetMs
                     ocrFallback:(BOOL)ocrFallback {
    CFAbsoluteTime t0 = CFAbsoluteTimeGetCurrent();
    BOOL axTrusted = AXIsProcessTrusted();

    NSMutableArray<AgyAXElementRecord *> *records = [NSMutableArray array];
    NSString *winTitle = @"";
    NSString *focusedRef = @"";
    NSString *frameHash = @"";
    uint64_t hash = 14695981039346656037ULL;
    NSInteger visitedCount = 0;
    BOOL sawOpaqueListOrBrowser = NO;
    CGRect effBounds = hasBounds ? windowBounds : CGRectMake(0, 0, 1280, 800);

    if (axTrusted) {
        CGRect winFrame = CGRectZero;
        id axWinObj = [self locateTargetAXWindowForPid:pid hasBounds:hasBounds windowBounds:windowBounds outFrame:&winFrame];
        if (axWinObj) {
            if (!hasBounds || windowBounds.size.width <= 20.0 || windowBounds.size.height <= 20.0) {
                effBounds = winFrame;
            }
            double rw = fmax(1.0, (double)effBounds.size.width);
            double rh = fmax(1.0, (double)effBounds.size.height);
            winTitle = [self axString:(__bridge AXUIElementRef)axWinObj attr:kAXTitleAttribute];

            NSMutableArray *queueEls = [NSMutableArray arrayWithObject:axWinObj];
            NSMutableArray<NSNumber *> *queueDepths = [NSMutableArray arrayWithObject:@0];
            NSUInteger qHead = 0;
            CFAbsoluteTime deadline = t0 + (budgetMs / 1000.0);
            const NSInteger maxVisited = 1800;
            NSCharacterSet *ws = [NSCharacterSet whitespaceAndNewlineCharacterSet];

            while (qHead < queueEls.count && (NSInteger)records.count < maxItems && visitedCount < maxVisited) {
                if ((visitedCount % 32 == 0) && CFAbsoluteTimeGetCurrent() > deadline) {
                    break;
                }
                id elObj = queueEls[qHead];
                NSInteger depth = queueDepths[qHead].integerValue;
                qHead++;
                visitedCount++;

                AXUIElementRef el = (__bridge AXUIElementRef)elObj;
                NSString *rawRole = [self axString:el attr:kAXRoleAttribute];
                if ([rawRole isEqualToString:@"AXBrowser"] || [rawRole isEqualToString:@"AXOutline"] ||
                    [rawRole isEqualToString:@"AXTable"] || [rawRole isEqualToString:@"AXList"]) {
                    sawOpaqueListOrBrowser = YES;
                }
                NSString *subrole = [self axString:el attr:kAXSubroleAttribute];
                NSString *roleNorm = [subrole isEqualToString:@"AXSearchField"] ? @"search" : [self normalizeRole:rawRole];

                // ALWAYS enqueue children BEFORE inspecting frame (never prune 0x0 containers!)
                if (depth < maxDepth) {
                    NSArray *kids = [self axChildren:el];
                    NSUInteger limit = MIN(kids.count, (NSUInteger)50);
                    for (NSUInteger i = 0; i < limit; i++) {
                        [queueEls addObject:kids[i]];
                        [queueDepths addObject:@(depth + 1)];
                    }
                }

                if (depth == 0) continue;
                if ([_containerRoles containsObject:rawRole]) continue;

                BOOL isStatic = [rawRole isEqualToString:@"AXStaticText"];
                BOOL isTextInput = ([rawRole isEqualToString:@"AXTextField"] ||
                                    [rawRole isEqualToString:@"AXTextArea"] ||
                                    [rawRole isEqualToString:@"AXSearchField"] ||
                                    [rawRole isEqualToString:@"AXComboBox"]);
                NSArray<NSString *> *actions = [self axActions:el];
                BOOL hasDirectAction = ([actions containsObject:@"AXPress"] ||
                                        [actions containsObject:@"AXConfirm"] ||
                                        [actions containsObject:@"AXShowMenu"]);

                BOOL shouldCollect = NO;
                if (isStatic) {
                    shouldCollect = includeStaticText;
                } else if (isTextInput || hasDirectAction || [_interactiveRoles containsObject:rawRole]) {
                    shouldCollect = YES;
                }
                if (!shouldCollect) continue;

                CGRect f = CGRectZero;
                if (![self axFrame:el outRect:&f] || f.size.width < 8.0 || f.size.height < 8.0) continue;
                if (CGRectGetMaxX(f) < CGRectGetMinX(effBounds) - 4.0 ||
                    CGRectGetMinX(f) > CGRectGetMaxX(effBounds) + 4.0 ||
                    CGRectGetMaxY(f) < CGRectGetMinY(effBounds) - 4.0 ||
                    CGRectGetMinY(f) > CGRectGetMaxY(effBounds) + 4.0) {
                    continue;
                }

                NSString *title = [self axString:el attr:kAXTitleAttribute];
                NSString *desc = [self axString:el attr:kAXDescriptionAttribute];
                NSString *placeholder = [self axString:el attr:kAXPlaceholderValueAttribute];
                NSString *valStr = [self axString:el attr:kAXValueAttribute];
                NSString *helpStr = [self axString:el attr:kAXHelpAttribute];

                NSString *label = title;
                if (label.length == 0) label = desc;
                if (label.length == 0) label = placeholder;
                if (label.length == 0 && (isStatic || [rawRole isEqualToString:@"AXLink"] ||
                                          [rawRole isEqualToString:@"AXCell"] || [rawRole isEqualToString:@"AXMenuItem"])) {
                    label = valStr;
                }
                if (label.length == 0) label = helpStr;
                label = [[label stringByReplacingOccurrencesOfString:@"\n" withString:@" "]
                         stringByTrimmingCharactersInSet:ws];
                if (label.length > 56) {
                    label = [[label substringToIndex:54] stringByAppendingString:@"…"];
                }

                if (label.length == 0 && ([subrole isEqualToString:@"AXCloseButton"] ||
                                          [subrole isEqualToString:@"AXMinimizeButton"] ||
                                          [subrole isEqualToString:@"AXFullScreenButton"])) {
                    label = [subrole stringByReplacingOccurrencesOfString:@"AX" withString:@""];
                }
                if (label.length == 0 && !isTextInput) continue;

                double cx = CGRectGetMidX(f);
                double cy = CGRectGetMidY(f);
                NSInteger nx = (NSInteger)llround(((cx - effBounds.origin.x) / fmax(1.0, rw - 1.0)) * 1000.0);
                NSInteger ny = (NSInteger)llround(((cy - effBounds.origin.y) / fmax(1.0, rh - 1.0)) * 1000.0);
                if (nx < 0 || nx > 1000 || ny < 0 || ny > 1000) continue;

                NSInteger idx = (NSInteger)records.count + 1;
                NSString *ref = [NSString stringWithFormat:@"e%ld", (long)idx];
                BOOL isFocused = [self axBool:el attr:kAXFocusedAttribute defaultVal:NO];
                BOOL isEnabled = [self axBool:el attr:kAXEnabledAttribute defaultVal:YES];
                if (isFocused && focusedRef.length == 0) focusedRef = ref;

                NSString *valClean = [[valStr stringByReplacingOccurrencesOfString:@"\n" withString:@" "]
                                      stringByTrimmingCharactersInSet:ws];
                if (valClean.length > 48) {
                    valClean = [[valClean substringToIndex:46] stringByAppendingString:@"…"];
                }
                if ([valClean isEqualToString:label]) valClean = @"";

                NSMutableArray<NSString *> *filtActs = [NSMutableArray array];
                for (NSString *a in actions) {
                    if ([a isEqualToString:@"AXPress"] || [a isEqualToString:@"AXConfirm"] ||
                        [a isEqualToString:@"AXShowMenu"] || [a isEqualToString:@"AXIncrement"] ||
                        [a isEqualToString:@"AXDecrement"] || [a isEqualToString:@"AXRaise"]) {
                        [filtActs addObject:a];
                    }
                }

                AgyAXElementRecord *rec = [[AgyAXElementRecord alloc] init];
                rec.index = idx;
                rec.ref = ref;
                rec.role = roleNorm;
                rec.rawRole = rawRole;
                rec.name = label;
                rec.value = valClean;
                rec.normX = nx;
                rec.normY = ny;
                rec.width = (NSInteger)llround(f.size.width);
                rec.height = (NSInteger)llround(f.size.height);
                rec.screenX = cx;
                rec.screenY = cy;
                rec.actions = filtActs;
                rec.enabled = isEnabled;
                rec.focused = isFocused;
                rec.source = @"ax";
                rec.element = el;
                [records addObject:rec];

                NSString *sigStr = [NSString stringWithFormat:@"%@:%@:%@:%ld,%ld", roleNorm, label, valClean, (long)(nx / 20), (long)(ny / 20)];
                const char *u = [sigStr UTF8String];
                if (u) {
                    for (const unsigned char *p = (const unsigned char *)u; *p; p++) {
                        hash ^= (uint64_t)(*p);
                        hash *= 1099511628211ULL;
                    }
                }
            }
        }
    }

    // Automatic Vision OCR Revision 2 fallback whenever:
    //  1) meaningful AX elements <= 10 (WeChat / Qt / Canvas), OR
    //  2) central window body (y in [150, 860]) has <= 4 AX elements (DaVinci Resolve, NSOpenPanel,
    //     OpenGL/Metal editors where top/bottom toolbars have AX buttons but the main canvas is opaque!), OR
    //  3) an opaque AXBrowser/AXTable/AXList was encountered with sparse body AX elements.
    BOOL usedOCR = NO;
    BOOL ocrCached = NO;
    NSInteger meaningfulAXCount = 0;
    NSInteger bodyAXCount = 0;
    for (AgyAXElementRecord *r in records) {
        if (r.name.length > 0 &&
            ![r.name isEqualToString:@"CloseButton"] &&
            ![r.name isEqualToString:@"MinimizeButton"] &&
            ![r.name isEqualToString:@"FullScreenButton"] &&
            ![r.name isEqualToString:@"窗口共享"] &&
            ![r.name containsString:@"缩放窗口"]) {
            meaningfulAXCount++;
            if (r.normY >= 150 && r.normY <= 860 && ![r.role isEqualToString:@"browser"]) {
                bodyAXCount++;
            }
        }
    }

    if (ocrFallback && (meaningfulAXCount <= 10 || bodyAXCount <= 4 || (sawOpaqueListOrBrowser && bodyAXCount < 10)) && windowId > 0) {
        AgyFramePacket *pkt = [[AgySCKMultiStreamPool shared] grabFrameForWindowId:windowId monitor:1 outSource:nil];
        if (pkt && pkt.cgImage) {
            frameHash = pkt.frameHash ?: @"";
            NSInteger rem = MAX(16, maxItems - (NSInteger)records.count);
            NSArray<AgyOCRItem *> *ocrItems = agy_run_fast_vision_ocr(
                pkt.cgImage,
                frameHash,
                (NSInteger)effBounds.size.width,
                (NSInteger)effBounds.size.height,
                rem,
                &ocrCached
            );
            if (ocrItems.count > 0) {
                usedOCR = YES;
                NSArray<AgyAXElementRecord *> *existingAX = [records copy];
                for (AgyOCRItem *item in ocrItems) {
                    if ((NSInteger)records.count >= maxItems) break;
                    // Skip OCR items that overlap an already-captured AX control with matching name/position
                    BOOL dup = NO;
                    for (AgyAXElementRecord *axr in existingAX) {
                        if (labs(axr.normX - item.normX) <= 28 && labs(axr.normY - item.normY) <= 22) {
                            dup = YES;
                            break;
                        }
                    }
                    if (dup) continue;
                    NSInteger idx = (NSInteger)records.count + 1;
                    NSString *ref = [NSString stringWithFormat:@"e%ld", (long)idx];
                    double sx = effBounds.origin.x + ((double)item.normX / 1000.0) * effBounds.size.width;
                    double sy = effBounds.origin.y + ((double)item.normY / 1000.0) * effBounds.size.height;

                    AgyAXElementRecord *rec = [[AgyAXElementRecord alloc] init];
                    rec.index = idx;
                    rec.ref = ref;
                    rec.role = @"ocr_text";
                    rec.rawRole = @"VisionOCR";
                    rec.name = item.text;
                    rec.value = @"";
                    rec.normX = item.normX;
                    rec.normY = item.normY;
                    rec.width = item.width;
                    rec.height = item.height;
                    rec.screenX = sx;
                    rec.screenY = sy;
                    rec.actions = @[@"Click"];
                    rec.enabled = YES;
                    rec.focused = NO;
                    rec.source = @"vision_ocr";
                    rec.element = NULL;
                    [records addObject:rec];

                    NSString *sigStr = [NSString stringWithFormat:@"ocr:%@:%ld,%ld", item.text, (long)(item.normX / 20), (long)(item.normY / 20)];
                    const char *u = [sigStr UTF8String];
                    if (u) {
                        for (const unsigned char *p = (const unsigned char *)u; *p; p++) {
                            hash ^= (uint64_t)(*p);
                            hash *= 1099511628211ULL;
                        }
                    }
                }
            }
        }
    }

    NSString *cacheKey = [NSString stringWithFormat:@"%d:%u", pid, windowId];
    NSMutableDictionary<NSString *, AgyAXElementRecord *> *map = [NSMutableDictionary dictionaryWithCapacity:records.count * 3];
    NSMutableArray<NSDictionary *> *elDicts = [NSMutableArray arrayWithCapacity:records.count];
    for (AgyAXElementRecord *r in records) {
        map[r.ref] = r;
        map[[@"@" stringByAppendingString:r.ref]] = r;
        map[[NSString stringWithFormat:@"%ld", (long)r.index]] = r;
        [elDicts addObject:[r toDict]];
    }
    [_lock lock];
    _refCache[cacheKey] = map;
    [_lock unlock];

    double elapsedMs = (CFAbsoluteTimeGetCurrent() - t0) * 1000.0;
    NSString *axHash = [NSString stringWithFormat:@"%016llx", hash];
    NSString *srcLabel = usedOCR ? (meaningfulAXCount > 0 ? @"macos_ax+vision_ocr" : @"macos_vision_ocr") : @"macos_ax";

    return @{
        @"ok": @YES,
        @"source": srcLabel,
        @"window_title": winTitle ?: @"",
        @"ax_hash": axHash,
        @"frame_hash": frameHash.length > 0 ? frameHash : axHash,
        @"focused_ref": focusedRef ?: @"",
        @"count": @(records.count),
        @"visited": @(visitedCount),
        @"ocr_used": @(usedOCR),
        @"ocr_cached": @(ocrCached),
        @"elapsed_ms": @(round(elapsedMs * 10.0) / 10.0),
        @"elements": elDicts
    };
}

- (AgyAXElementRecord *)resolveRecordForPid:(pid_t)pid
                                   windowId:(uint32_t)windowId
                                  hasBounds:(BOOL)hasBounds
                               windowBounds:(CGRect)windowBounds
                                        ref:(NSString *)refStr
                                      query:(NSString *)query
                                 roleFilter:(NSString *)roleFilter
                                     action:(NSString *)action {
    NSString *cacheKey = [NSString stringWithFormat:@"%d:%u", pid, windowId];
    NSCharacterSet *ws = [NSCharacterSet whitespaceAndNewlineCharacterSet];
    NSString *cleanRef = [refStr stringByTrimmingCharactersInSet:ws];

    if (cleanRef.length > 0) {
        NSString *stripped = [cleanRef stringByReplacingOccurrencesOfString:@"@" withString:@""];
        [_lock lock];
        NSDictionary<NSString *, AgyAXElementRecord *> *cachedMap = _refCache[cacheKey];
        AgyAXElementRecord *hit = cachedMap[cleanRef] ?: cachedMap[stripped];
        [_lock unlock];
        if (hit) return hit;
    }

    BOOL needStatic = (query.length > 0);
    [self snapshotForPid:pid
                windowId:windowId
               hasBounds:hasBounds
            windowBounds:windowBounds
                maxItems:75
       includeStaticText:needStatic
                maxDepth:18
                budgetMs:60.0
             ocrFallback:YES];

    [_lock lock];
    NSDictionary<NSString *, AgyAXElementRecord *> *map = _refCache[cacheKey] ?: @{};
    [_lock unlock];

    if (cleanRef.length > 0) {
        NSString *stripped = [cleanRef stringByReplacingOccurrencesOfString:@"@" withString:@""];
        AgyAXElementRecord *hit = map[cleanRef] ?: map[stripped];
        if (hit) return hit;
    }

    NSString *cleanQ = [[query stringByTrimmingCharactersInSet:ws] lowercaseString];
    if (cleanQ.length == 0) return nil;
    NSString *rFilter = [[roleFilter stringByTrimmingCharactersInSet:ws] lowercaseString] ?: @"";
    NSString *actL = (action ?: @"press").lowercaseString;
    BOOL wantsInput = ([actL isEqualToString:@"type"] || [actL isEqualToString:@"fill"] || [actL isEqualToString:@"set_value"]);

    NSMutableSet<NSNumber *> *seen = [NSMutableSet set];
    NSMutableArray<AgyAXElementRecord *> *unique = [NSMutableArray array];
    for (AgyAXElementRecord *rec in [map allValues]) {
        NSNumber *k = @(rec.index);
        if (![seen containsObject:k]) {
            [seen addObject:k];
            [unique addObject:rec];
        }
    }
    [unique sortUsingComparator:^NSComparisonResult(AgyAXElementRecord *a, AgyAXElementRecord *b) {
        if (a.index == b.index) return NSOrderedSame;
        return a.index < b.index ? NSOrderedAscending : NSOrderedDescending;
    }];

    AgyAXElementRecord *best = nil;
    NSInteger bestScore = -1;
    for (AgyAXElementRecord *rec in unique) {
        if (rFilter.length > 0 && ![rec.role isEqualToString:rFilter]) continue;
        NSString *nameL = rec.name.lowercaseString ?: @"";
        NSString *valL = rec.value.lowercaseString ?: @"";
        NSString *roleL = rec.role.lowercaseString ?: @"";
        BOOL isInputRole = ([roleL isEqualToString:@"input"] || [roleL isEqualToString:@"search"] ||
                            [roleL isEqualToString:@"textarea"] || [roleL isEqualToString:@"combobox"]);
        NSInteger score = 0;
        if ([nameL isEqualToString:cleanQ]) {
            score = 100;
        } else if ([nameL hasPrefix:cleanQ]) {
            score = 80;
        } else if ([nameL containsString:cleanQ]) {
            score = 60;
        } else if (wantsInput && isInputRole && ([roleL isEqualToString:cleanQ] || [roleL containsString:cleanQ])) {
            score = 90;
        } else if (valL.length > 0 && [valL containsString:cleanQ]) {
            score = 40;
        } else {
            continue;
        }
        if ([rec.source isEqualToString:@"ax"]) score += 10;
        if (wantsInput) {
            if (isInputRole) {
                score += 45;
            } else if ([roleL isEqualToString:@"button"]) {
                score -= 30;
            }
        } else if ([rec.actions containsObject:@"AXPress"] || [roleL isEqualToString:@"button"] || isInputRole) {
            score += 15;
        }
        if (rec.enabled) score += 5;
        if (score > bestScore) {
            bestScore = score;
            best = rec;
        }
    }
    return best;
}

- (NSDictionary *)performActionForPid:(pid_t)pid
                             windowId:(uint32_t)windowId
                            hasBounds:(BOOL)hasBounds
                         windowBounds:(CGRect)windowBounds
                                  ref:(NSString *)refStr
                                query:(NSString *)query
                           roleFilter:(NSString *)roleFilter
                               action:(NSString *)action
                                 text:(NSString *)text
                           clearFirst:(BOOL)clearFirst
                           pressEnter:(BOOL)pressEnter
                 allowStealthFallback:(BOOL)allowStealthFallback {
    CFAbsoluteTime t0 = CFAbsoluteTimeGetCurrent();
    AgyAXElementRecord *rec = [self resolveRecordForPid:pid
                                               windowId:windowId
                                              hasBounds:hasBounds
                                           windowBounds:windowBounds
                                                    ref:refStr
                                                  query:query
                                             roleFilter:roleFilter
                                                 action:action];
    if (!rec) {
        double ms = (CFAbsoluteTimeGetCurrent() - t0) * 1000.0;
        return @{
            @"ok": @NO,
            @"mode": @"ax_not_found",
            @"action": action ?: @"press",
            @"error": [NSString stringWithFormat:@"No matching AX/OCR element found for ref=%@ query=%@",
                       refStr ?: @"", query ?: @""],
            @"elapsed_ms": @(round(ms * 10.0) / 10.0)
        };
    }

    AgyNativeInputEngine *input = [AgyNativeInputEngine shared];
    NSString *act = (action ?: @"press").lowercaseString;
    NSString *methodUsed = @"";
    BOOL stealthUsed = NO;
    BOOL actionOk = YES;

    if ([act isEqualToString:@"press"] || [act isEqualToString:@"click"]) {
        if (rec.element && AXUIElementPerformAction(rec.element, kAXPressAction) == kAXErrorSuccess) {
            methodUsed = @"ax_press";
        } else if (rec.element && AXUIElementPerformAction(rec.element, kAXConfirmAction) == kAXErrorSuccess) {
            methodUsed = @"ax_confirm";
        } else if (allowStealthFallback) {
            actionOk = [input stealthClickPid:pid windowId:windowId screenX:rec.screenX screenY:rec.screenY button:@"left" clicks:1];
            methodUsed = @"stealth_click";
            stealthUsed = YES;
        } else {
            actionOk = [input postClickToPid:pid screenX:rec.screenX screenY:rec.screenY button:@"left" clicks:1];
            methodUsed = @"cgevent_pid_click";
        }
    } else if ([act isEqualToString:@"set_value"] || [act isEqualToString:@"type"] || [act isEqualToString:@"fill"]) {
        NSString *txt = text ?: @"";
        BOOL setOk = NO;
        BOOL isInputRole = ([rec.role isEqualToString:@"input"] || [rec.role isEqualToString:@"search"] ||
                            [rec.role isEqualToString:@"textarea"] || [rec.role isEqualToString:@"combobox"]);
        if (rec.element && isInputRole) {
            AXUIElementSetAttributeValue(rec.element, kAXFocusedAttribute, kCFBooleanTrue);
            NSString *existingVal = [self axString:rec.element attr:kAXValueAttribute];
            if (clearFirst || existingVal.length == 0) {
                if (AXUIElementSetAttributeValue(rec.element, kAXValueAttribute, (__bridge CFTypeRef)txt) == kAXErrorSuccess) {
                    setOk = YES;
                    methodUsed = @"ax_set_value";
                }
            } else {
                NSString *combined = [existingVal stringByAppendingString:txt];
                if (AXUIElementSetAttributeValue(rec.element, kAXValueAttribute, (__bridge CFTypeRef)combined) == kAXErrorSuccess) {
                    setOk = YES;
                    methodUsed = @"ax_set_value_append";
                }
            }
        }
        if (!setOk) {
            if (allowStealthFallback) {
                actionOk = [input stealthTypePid:pid windowId:windowId hasXY:YES screenX:rec.screenX screenY:rec.screenY
                                            text:txt clearFirst:clearFirst pressEnter:NO];
                methodUsed = @"stealth_type";
                stealthUsed = YES;
            } else {
                [input postClickToPid:pid screenX:rec.screenX screenY:rec.screenY button:@"left" clicks:1];
                usleep(18000);
                if (clearFirst) {
                    [input postKeyToPid:pid keys:@"cmd+a"];
                    [input postKeyToPid:pid keys:@"backspace"];
                }
                actionOk = [input pasteTextViaClipboard:txt toPid:pid useHid:NO];
                methodUsed = @"cgevent_pid_paste";
            }
        }
        if (actionOk && pressEnter) {
            BOOL confirmed = NO;
            if (rec.element && isInputRole) {
                confirmed = (AXUIElementPerformAction(rec.element, kAXConfirmAction) == kAXErrorSuccess);
            }
            if (!confirmed) {
                if (stealthUsed) {
                    [input stealthKeyPid:pid windowId:windowId keys:@"enter"];
                } else {
                    [input postKeyToPid:pid keys:@"enter"];
                }
            }
        }
    } else if ([act isEqualToString:@"focus"]) {
        if (rec.element) {
            AXUIElementSetAttributeValue(rec.element, kAXFocusedAttribute, kCFBooleanTrue);
        }
        methodUsed = @"ax_focus";
    } else if ([act isEqualToString:@"show_menu"] || [act isEqualToString:@"right_click"]) {
        if (rec.element && AXUIElementPerformAction(rec.element, kAXShowMenuAction) == kAXErrorSuccess) {
            methodUsed = @"ax_show_menu";
        } else {
            actionOk = [input postClickToPid:pid screenX:rec.screenX screenY:rec.screenY button:@"right" clicks:1];
            methodUsed = @"cgevent_pid_right_click";
        }
    } else if ([act isEqualToString:@"increment"] && rec.element) {
        AXUIElementPerformAction(rec.element, kAXIncrementAction);
        methodUsed = @"ax_increment";
    } else if ([act isEqualToString:@"decrement"] && rec.element) {
        AXUIElementPerformAction(rec.element, kAXDecrementAction);
        methodUsed = @"ax_decrement";
    } else if (rec.element) {
        AXUIElementPerformAction(rec.element, (__bridge CFStringRef)(action ?: @"AXPress"));
        methodUsed = [NSString stringWithFormat:@"ax_custom_%@", action ?: @""];
    }

    double elapsedMs = (CFAbsoluteTimeGetCurrent() - t0) * 1000.0;
    NSMutableDictionary *out = [@{
        @"ok": @(actionOk),
        @"mode": methodUsed,
        @"action": act,
        @"source": rec.source ?: @"ax",
        @"matched_ref": rec.ref ?: @"",
        @"matched_name": rec.name ?: @"",
        @"matched_role": rec.role ?: @"",
        @"index": @(rec.index),
        @"x": @(rec.normX),
        @"y": @(rec.normY),
        @"stealth_used": @(stealthUsed),
        @"elapsed_ms": @(round(elapsedMs * 10.0) / 10.0)
    } mutableCopy];
    if (!actionOk) {
        out[@"error"] = @"Target window could not be activated; aborted HID input to avoid typing into the wrong app.";
    }
    return out;
}

@end

// ============================================================================
// MARK: - In-Process MacBook Notch Dynamic Island HUD + Guide Annotations
// Ported from v4.0 agy_hud.swift -> Objective-C ARC (0.0% idle CPU + <5ms Esc!)
// ============================================================================

typedef struct {
    CGFloat current;
    CGFloat velocity;
    CGFloat target;
    CGFloat stiffness;
    CGFloat damping;
} AgySpringValue;

static AgySpringValue agy_spring_make(CGFloat initial, CGFloat stiffness, CGFloat damping) {
    AgySpringValue s;
    s.current = initial;
    s.velocity = 0.0;
    s.target = initial;
    s.stiffness = stiffness;
    s.damping = damping;
    return s;
}

static BOOL agy_spring_step(AgySpringValue *s, CGFloat dt) {
    CGFloat clampedDt = fmin(dt, 1.0 / 20.0);
    CGFloat displacement = s->current - s->target;
    CGFloat force = -s->stiffness * displacement - s->damping * s->velocity;
    s->velocity += force * clampedDt;
    s->current += s->velocity * clampedDt;
    if (fabs(displacement) < 0.25 && fabs(s->velocity) < 1.5) {
        s->current = s->target;
        s->velocity = 0.0;
        return NO;
    }
    return YES;
}

typedef struct {
    NSRect screenFrame;
    BOOL hasHardwareNotch;
    CGFloat notchWidth;
    CGFloat notchHeight;
    CGFloat centerX;
} AgyScreenIslandMetrics;

static AgyScreenIslandMetrics agy_current_island_metrics(void) {
    NSScreen *screen = [NSScreen mainScreen] ?: [[NSScreen screens] firstObject];
    NSRect sf = screen ? screen.frame : NSMakeRect(0, 0, 1440, 900);
    CGFloat topInset = 0.0;
    if (@available(macOS 12.0, *)) {
        if (screen) {
            topInset = screen.safeAreaInsets.top;
        }
    }
    if (topInset > 0.0 && screen != nil) {
        CGFloat nh = fmax(30.0, topInset);
        CGFloat nw = 188.0;
        CGFloat cx = NSMidX(sf);
        if (@available(macOS 12.0, *)) {
            NSRect leftArea = screen.auxiliaryTopLeftArea;
            NSRect rightArea = screen.auxiliaryTopRightArea;
            if (!NSIsEmptyRect(leftArea) && !NSIsEmptyRect(rightArea) && NSMinX(rightArea) > NSMaxX(leftArea)) {
                nw = fmax(156.0, fmin(260.0, NSMinX(rightArea) - NSMaxX(leftArea)));
                cx = (NSMaxX(leftArea) + NSMinX(rightArea)) / 2.0;
            }
        }
        AgyScreenIslandMetrics m = {sf, YES, nw, nh, cx};
        return m;
    }
    AgyScreenIslandMetrics m = {sf, NO, 150.0, 0.0, NSMidX(sf)};
    return m;
}

typedef NS_ENUM(NSInteger, AgyIslandMode) {
    AgyIslandModeHidden = 0,
    AgyIslandModeWorking,
    AgyIslandModeAuthRequired,
    AgyIslandModePermissionRequired,
    AgyIslandModeDone,
    AgyIslandModeStopped
};

typedef NS_ENUM(NSInteger, AgyButtonStyle) {
    AgyButtonStyleNeutral = 0,
    AgyButtonStylePrimaryEmerald,
    AgyButtonStyleActiveCyan,
    AgyButtonStyleAmber,
    AgyButtonStyleDanger
};

@interface AgyIslandButtonSpec : NSObject
@property (nonatomic, copy) NSString *btnId;
@property (nonatomic, copy) NSString *title;
@property (nonatomic, assign) AgyButtonStyle style;
@property (nonatomic, assign) NSRect rect;
@end
@implementation AgyIslandButtonSpec
@end

@interface AgyRippleEffect : NSObject
@property (nonatomic, assign) CGFloat x;
@property (nonatomic, assign) CGFloat y;
@property (nonatomic, assign) CFTimeInterval startTime;
@property (nonatomic, assign) CFTimeInterval duration;
@property (nonatomic, assign) BOOL isRightClick;
@end
@implementation AgyRippleEffect
@end

@interface AgyAnnotationSpec : NSObject
@property (nonatomic, assign) NSInteger annotId;
@property (nonatomic, assign) CGFloat nx;
@property (nonatomic, assign) CGFloat ny;
@property (nonatomic, assign) CGFloat nw;
@property (nonatomic, assign) CGFloat nh;
@property (nonatomic, copy) NSString *label;
@property (nonatomic, copy) NSString *colorName;
@property (nonatomic, copy) NSString *kind;
@end
@implementation AgyAnnotationSpec
@end

@interface AgySharedHUDState : NSObject
@property (nonatomic, assign) BOOL watching;
@property (nonatomic, assign) double stopTimestamp;
@property (nonatomic, assign) double authResolvedTimestamp;
@property (nonatomic, assign) BOOL authActive;
@property (nonatomic, assign) pid_t targetPid;
@property (nonatomic, assign) CGWindowID targetWindowId;
@property (nonatomic, copy) NSString *targetAppName;
@property (nonatomic, assign) BOOL hasExplicitBounds;
@property (nonatomic, assign) CGRect explicitBounds;
@property (nonatomic, assign) CGFloat contentInsetTop;
@property (nonatomic, assign) BOOL hasContentSize;
@property (nonatomic, assign) CGSize contentSize;
@property (nonatomic, copy) NSString *permissionSettingURL;
@property (nonatomic, copy, readonly) NSString *stateFilePath;
@property (nonatomic, copy, readonly) NSString *pidFilePath;
- (void)writeStateToDisk;
@end

@implementation AgySharedHUDState
- (instancetype)init {
    self = [super init];
    if (self) {
        _targetAppName = @"";
        _permissionSettingURL = @"x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture";
        uid_t uid = getuid();
        _stateFilePath = [NSString stringWithFormat:@"/tmp/agy_hud_state_%u.json", uid];
        _pidFilePath = [NSString stringWithFormat:@"/tmp/agy_hud_%u.pid", uid];
    }
    return self;
}

- (void)writeStateToDisk {
    NSDictionary *payload = @{
        @"watching": @(_watching),
        @"stop_ts": @(_stopTimestamp),
        @"auth_resolved_ts": @(_authResolvedTimestamp),
        @"auth_active": @(_authActive),
        @"updated_ts": @([[NSDate date] timeIntervalSince1970]),
        @"pid": @((int)getpid())
    };
    NSError *err = nil;
    NSData *data = [NSJSONSerialization dataWithJSONObject:payload options:0 error:&err];
    if (!data || err) return;
    NSString *tmpPath = [_stateFilePath stringByAppendingString:@".tmp"];
    if ([data writeToFile:tmpPath atomically:YES]) {
        rename([tmpPath UTF8String], [_stateFilePath UTF8String]);
    }
}
@end

@interface AgyNotchPanel : NSPanel
@end

@implementation AgyNotchPanel
- (NSRect)constrainFrameRect:(NSRect)frameRect toScreen:(NSScreen *)screen {
    (void)screen;
    return frameRect;
}
- (BOOL)canBecomeKeyWindow { return NO; }
- (BOOL)canBecomeMainWindow { return NO; }
@end

@interface AgyDynamicIslandView : NSView {
@public
    AgyScreenIslandMetrics metrics;
    AgyIslandMode mode;
    AgySpringValue widthSpring;
    AgySpringValue heightSpring;
    AgySpringValue radiusSpring;
    AgySpringValue contentAlphaSpring;
    AgySpringValue expandAlphaSpring;
    CGFloat textSlideProgress;
    CGFloat wavePhase;
    CGFloat glowPhase;
    BOOL isHovered;
}
@property (nonatomic, copy) NSString *phaseTag;
@property (nonatomic, copy) NSString *titleText;
@property (nonatomic, copy) NSString *prevTitleText;
@property (nonatomic, copy) NSString *subtitleText;
@property (nonatomic, copy) NSString *appBadgeText;
@property (nonatomic, copy) NSString *telemetryBadgeText;
@property (nonatomic, strong) NSMutableArray<AgyIslandButtonSpec *> *buttons;
@property (nonatomic, copy) NSString *hoveredButtonId;
@property (nonatomic, copy) NSString *pressedButtonId;
@property (nonatomic, copy) void (^onButtonTap)(NSString *btnId);

- (void)setStatusText:(NSString *)newText;
- (NSRect)currentIslandBodyRect;
@end

@implementation AgyDynamicIslandView

- (BOOL)isFlipped { return YES; }
- (BOOL)acceptsFirstMouse:(NSEvent *)event { (void)event; return YES; }

- (instancetype)initWithFrame:(NSRect)frameRect {
    self = [super initWithFrame:frameRect];
    if (self) {
        metrics = agy_current_island_metrics();
        mode = AgyIslandModeHidden;
        widthSpring = agy_spring_make(metrics.notchWidth, 300.0, 24.0);
        heightSpring = agy_spring_make(fmax(24.0, metrics.notchHeight), 300.0, 24.0);
        radiusSpring = agy_spring_make(18.0, 310.0, 26.0);
        contentAlphaSpring = agy_spring_make(0.0, 280.0, 24.0);
        expandAlphaSpring = agy_spring_make(0.0, 280.0, 24.0);
        textSlideProgress = 1.0;
        wavePhase = 0.0;
        glowPhase = 0.0;
        isHovered = NO;
        _phaseTag = @"work";
        _titleText = @"正在后台执行...";
        _prevTitleText = @"";
        _subtitleText = @"";
        _appBadgeText = @"";
        _telemetryBadgeText = @"";
        _buttons = [NSMutableArray array];
    }
    return self;
}

- (void)setStatusText:(NSString *)newText {
    if (newText.length == 0 || [newText isEqualToString:_titleText]) return;
    _prevTitleText = _titleText;
    _titleText = [newText copy];
    textSlideProgress = 0.0;
}

- (NSRect)currentIslandBodyRect {
    CGFloat w = fmax(120.0, widthSpring.current);
    CGFloat h = fmax(24.0, heightSpring.current);
    CGFloat topY = metrics.hasHardwareNotch ? 0.0 : 7.0;
    return NSMakeRect((self.bounds.size.width - w) / 2.0, topY, w, fmax(22.0, h - topY));
}

- (NSBezierPath *)buildIslandPathForBodyRect:(NSRect)bodyRect bottomRadius:(CGFloat)bottomRadius {
    CGFloat br = fmin(bottomRadius, fmin(bodyRect.size.height / 2.0, bodyRect.size.width / 2.0));
    if (!metrics.hasHardwareNotch) {
        return [NSBezierPath bezierPathWithRoundedRect:bodyRect xRadius:br yRadius:br];
    }
    CGFloat earR = 11.0;
    CGFloat lx = NSMinX(bodyRect);
    CGFloat rx = NSMaxX(bodyRect);
    CGFloat h = NSMaxY(bodyRect);

    NSBezierPath *p = [NSBezierPath bezierPath];
    [p moveToPoint:NSMakePoint(lx - earR, 0.0)];
    [p curveToPoint:NSMakePoint(lx, earR)
      controlPoint1:NSMakePoint(lx - earR * 0.15, 0.0)
      controlPoint2:NSMakePoint(lx, earR * 0.15)];
    [p lineToPoint:NSMakePoint(lx, fmax(earR, h - br))];
    [p curveToPoint:NSMakePoint(lx + br, h)
      controlPoint1:NSMakePoint(lx, h - br * 0.44)
      controlPoint2:NSMakePoint(lx + br * 0.44, h)];
    [p lineToPoint:NSMakePoint(rx - br, h)];
    [p curveToPoint:NSMakePoint(rx, fmax(earR, h - br))
      controlPoint1:NSMakePoint(rx - br * 0.44, h)
      controlPoint2:NSMakePoint(rx, h - br * 0.44)];
    [p lineToPoint:NSMakePoint(rx, earR)];
    [p curveToPoint:NSMakePoint(rx + earR, 0.0)
      controlPoint1:NSMakePoint(rx, earR * 0.15)
      controlPoint2:NSMakePoint(rx + earR * 0.15, 0.0)];
    [p closePath];
    return p;
}

- (void)accentColorA:(NSColor *__autoreleasing *)outA colorB:(NSColor *__autoreleasing *)outB {
    switch (mode) {
        case AgyIslandModeAuthRequired:
        case AgyIslandModePermissionRequired:
            *outA = [NSColor colorWithCalibratedRed:0.98 green:0.75 blue:0.15 alpha:1.0];
            *outB = [NSColor colorWithCalibratedRed:0.98 green:0.45 blue:0.18 alpha:1.0];
            break;
        case AgyIslandModeDone:
            *outA = [NSColor colorWithCalibratedRed:0.16 green:0.88 blue:0.60 alpha:1.0];
            *outB = [NSColor colorWithCalibratedRed:0.13 green:0.83 blue:0.93 alpha:1.0];
            break;
        case AgyIslandModeStopped:
            *outA = [NSColor colorWithCalibratedRed:0.96 green:0.32 blue:0.32 alpha:1.0];
            *outB = [NSColor colorWithCalibratedRed:0.92 green:0.18 blue:0.42 alpha:1.0];
            break;
        default:
            *outA = [NSColor colorWithCalibratedRed:0.13 green:0.83 blue:0.95 alpha:1.0];
            *outB = [NSColor colorWithCalibratedRed:0.51 green:0.55 blue:0.97 alpha:1.0];
            break;
    }
}

- (void)drawRect:(NSRect)dirtyRect {
    (void)dirtyRect;
    CGFloat alpha = fmax(0.0, fmin(1.0, contentAlphaSpring.current));
    if (mode == AgyIslandModeHidden && alpha <= 0.02) return;

    NSRect bodyRect = [self currentIslandBodyRect];
    NSBezierPath *islandPath = [self buildIslandPathForBodyRect:bodyRect bottomRadius:radiusSpring.current];
    NSColor *accentA = nil;
    NSColor *accentB = nil;
    [self accentColorA:&accentA colorB:&accentB];

    BOOL isAlert = (mode == AgyIslandModeAuthRequired || mode == AgyIslandModePermissionRequired);
    CGFloat glowPulse = 0.5 + 0.5 * sin(glowPhase);

    [NSGraphicsContext saveGraphicsState];
    NSShadow *shadow = [[NSShadow alloc] init];
    CGFloat shadowAlpha = isAlert ? (0.42 + 0.20 * glowPulse) : (0.28 + 0.10 * glowPulse);
    shadow.shadowColor = [accentA colorWithAlphaComponent:shadowAlpha * alpha];
    shadow.shadowBlurRadius = isAlert ? 18.0 : 12.0;
    shadow.shadowOffset = NSMakeSize(0.0, 3.0);
    [shadow set];

    [[NSColor colorWithCalibratedWhite:0.0 alpha:0.985 * fmax(0.35, alpha)] setFill];
    [islandPath fill];
    [NSGraphicsContext restoreGraphicsState];

    [NSGraphicsContext saveGraphicsState];
    CGFloat clipTop = metrics.hasHardwareNotch ? 2.0 : 0.0;
    [[NSBezierPath bezierPathWithRect:NSMakeRect(0, clipTop, self.bounds.size.width, self.bounds.size.height - clipTop)] addClip];
    CGFloat borderAlpha = isAlert ? (0.62 + 0.25 * glowPulse) : (0.28 + 0.12 * glowPulse);
    [[accentA colorWithAlphaComponent:borderAlpha * alpha] setStroke];
    islandPath.lineWidth = isAlert ? 1.6 : 1.05;
    [islandPath stroke];
    [NSGraphicsContext restoreGraphicsState];

    if (alpha <= 0.08) return;

    [self drawTopWingsInBodyRect:bodyRect alpha:alpha accentA:accentA accentB:accentB];
    [self drawMainContentInBodyRect:bodyRect alpha:alpha accentA:accentA];
}

- (void)drawTopWingsInBodyRect:(NSRect)bodyRect alpha:(CGFloat)alpha accentA:(NSColor *)accentA accentB:(NSColor *)accentB {
    CGFloat wingCenterY = metrics.hasHardwareNotch
        ? fmin(metrics.notchHeight * 0.52, NSMinY(bodyRect) + 17.0)
        : (NSMinY(bodyRect) + 21.0);
    CGFloat eqOriginX = NSMinX(bodyRect) + 15.0;

    if (mode == AgyIslandModeDone) {
        NSBezierPath *check = [NSBezierPath bezierPath];
        [check moveToPoint:NSMakePoint(eqOriginX + 2.0, wingCenterY + 0.5)];
        [check lineToPoint:NSMakePoint(eqOriginX + 6.5, wingCenterY + 5.0)];
        [check lineToPoint:NSMakePoint(eqOriginX + 15.0, wingCenterY - 4.5)];
        [[accentA colorWithAlphaComponent:alpha] setStroke];
        check.lineWidth = 2.4;
        check.lineCapStyle = NSLineCapStyleRound;
        check.lineJoinStyle = NSLineJoinStyleRound;
        [check stroke];
    } else if (mode == AgyIslandModeAuthRequired || mode == AgyIslandModePermissionRequired) {
        CGFloat pulse = 1.0 + 0.08 * sin(glowPhase * 1.8);
        CGFloat cx = eqOriginX + 8.0;
        CGFloat cy = wingCenterY;
        CGFloat bw = 11.0 * pulse;
        CGFloat bh = 8.5 * pulse;
        [[accentA colorWithAlphaComponent:alpha] setFill];
        [[NSBezierPath bezierPathWithRoundedRect:NSMakeRect(cx - bw / 2.0, cy - 1.0, bw, bh) xRadius:2.5 yRadius:2.5] fill];
        NSBezierPath *shackle = [NSBezierPath bezierPath];
        [shackle appendBezierPathWithArcWithCenter:NSMakePoint(cx, cy - 1.0) radius:3.4 * pulse startAngle:180.0 endAngle:360.0 clockwise:NO];
        [[accentA colorWithAlphaComponent:alpha] setStroke];
        shackle.lineWidth = 1.8;
        [shackle stroke];
    } else {
        const int barCount = 5;
        CGFloat barW = 3.0;
        CGFloat gap = 2.6;
        for (int i = 0; i < barCount; i++) {
            CGFloat t = (CGFloat)i / (CGFloat)(barCount - 1);
            CGFloat wave1 = sin(wavePhase + (CGFloat)i * 0.95);
            CGFloat wave2 = cos(wavePhase * 1.45 - (CGFloat)i * 0.6);
            CGFloat amp = (mode == AgyIslandModeStopped) ? 0.18 : (0.35 + 0.65 * fabs(wave1 * 0.7 + wave2 * 0.3));
            CGFloat barH = fmax(4.0, 14.5 * amp);
            CGFloat bx = eqOriginX + (CGFloat)i * (barW + gap);
            CGFloat by = wingCenterY - barH / 2.0;
            NSColor *barColor = [accentA blendedColorWithFraction:t ofColor:accentB] ?: accentA;
            [[barColor colorWithAlphaComponent:alpha * 0.96] setFill];
            [[NSBezierPath bezierPathWithRoundedRect:NSMakeRect(bx, by, barW, barH) xRadius:1.5 yRadius:1.5] fill];
        }
    }

    if (metrics.hasHardwareNotch || mode == AgyIslandModeAuthRequired || mode == AgyIslandModePermissionRequired || expandAlphaSpring.current > 0.25) {
        NSString *rightBadge = @"";
        switch (mode) {
            case AgyIslandModeAuthRequired:       rightBadge = @"待你授权"; break;
            case AgyIslandModePermissionRequired: rightBadge = @"系统权限"; break;
            case AgyIslandModeDone:               rightBadge = _telemetryBadgeText.length > 0 ? _telemetryBadgeText : @"已完成"; break;
            case AgyIslandModeStopped:            rightBadge = @"已急停"; break;
            default:
                if (_telemetryBadgeText.length > 0) {
                    rightBadge = _telemetryBadgeText;
                } else {
                    rightBadge = _appBadgeText.length > 0 ? _appBadgeText : @"v5 Rust";
                }
                break;
        }
        NSFont *badgeFont = [NSFont monospacedDigitSystemFontOfSize:10.5 weight:NSFontWeightSemibold];
        NSDictionary *badgeAttrs = @{
            NSFontAttributeName: badgeFont,
            NSForegroundColorAttributeName: [accentA colorWithAlphaComponent:0.95 * alpha]
        };
        NSSize bSz = [rightBadge sizeWithAttributes:badgeAttrs];
        CGFloat maxWingRightW = metrics.hasHardwareNotch
            ? fmax(54.0, (bodyRect.size.width - metrics.notchWidth) / 2.0 - 16.0)
            : 96.0;
        if (bSz.width <= maxWingRightW) {
            [rightBadge drawAtPoint:NSMakePoint(NSMaxX(bodyRect) - bSz.width - 14.0, wingCenterY - bSz.height / 2.0)
                     withAttributes:badgeAttrs];
        }
    }
}

- (void)drawMainContentInBodyRect:(NSRect)bodyRect alpha:(CGFloat)alpha accentA:(NSColor *)accentA {
    (void)accentA;
    [_buttons removeAllObjects];

    CGFloat contentTopY = metrics.hasHardwareNotch ? (metrics.notchHeight + 3.0) : (NSMinY(bodyRect) + 11.0);
    CGFloat leftPad = metrics.hasHardwareNotch ? 18.0 : 48.0;
    CGFloat rightPad = 16.0;
    CGFloat availW = fmax(80.0, bodyRect.size.width - leftPad - rightPad);

    BOOL isAlert = (mode == AgyIslandModeAuthRequired || mode == AgyIslandModePermissionRequired);
    NSFont *titleFont = [NSFont systemFontOfSize:(isAlert ? 13.2 : 12.5)
                                          weight:(isAlert ? NSFontWeightSemibold : NSFontWeightMedium)];
    NSMutableParagraphStyle *para = [[NSMutableParagraphStyle alloc] init];
    para.lineBreakMode = NSLineBreakByTruncatingTail;

    CGFloat p = fmax(0.0, fmin(1.0, textSlideProgress));
    if (p < 1.0 && _prevTitleText.length > 0) {
        NSDictionary *oldAttrs = @{
            NSFontAttributeName: titleFont,
            NSForegroundColorAttributeName: [NSColor colorWithCalibratedWhite:0.95 alpha:(1.0 - p) * 0.7 * alpha],
            NSParagraphStyleAttributeName: para
        };
        [_prevTitleText drawInRect:NSMakeRect(NSMinX(bodyRect) + leftPad, contentTopY - p * 7.0, availW, 20.0)
                    withAttributes:oldAttrs];
    }

    NSDictionary *newAttrs = @{
        NSFontAttributeName: titleFont,
        NSForegroundColorAttributeName: [NSColor colorWithCalibratedWhite:0.98 alpha:p * alpha],
        NSParagraphStyleAttributeName: para
    };
    [_titleText drawInRect:NSMakeRect(NSMinX(bodyRect) + leftPad, contentTopY + (1.0 - p) * 7.0, availW, 20.0)
            withAttributes:newAttrs];

    CGFloat expAlpha = fmax(0.0, fmin(1.0, expandAlphaSpring.current)) * alpha;
    if (expAlpha <= 0.06) return;

    CGFloat rowY = contentTopY + 23.0;
    if (isAlert && _subtitleText.length > 0) {
        NSFont *subFont = [NSFont systemFontOfSize:11.4 weight:NSFontWeightRegular];
        NSMutableParagraphStyle *subPara = [[NSMutableParagraphStyle alloc] init];
        subPara.lineBreakMode = NSLineBreakByTruncatingTail;
        NSDictionary *subAttrs = @{
            NSFontAttributeName: subFont,
            NSForegroundColorAttributeName: [NSColor colorWithCalibratedWhite:0.78 alpha:expAlpha],
            NSParagraphStyleAttributeName: subPara
        };
        [_subtitleText drawInRect:NSMakeRect(NSMinX(bodyRect) + 18.0, rowY, bodyRect.size.width - 36.0, 18.0)
                   withAttributes:subAttrs];
        rowY += 25.0;
    } else {
        rowY += 5.0;
    }

    NSMutableArray<AgyIslandButtonSpec *> *specs = [NSMutableArray array];
    void (^addSpec)(NSString *, NSString *, AgyButtonStyle) = ^(NSString *bid, NSString *ttl, AgyButtonStyle st) {
        AgyIslandButtonSpec *s = [[AgyIslandButtonSpec alloc] init];
        s.btnId = bid;
        s.title = ttl;
        s.style = st;
        [specs addObject:s];
    };

    if (mode == AgyIslandModeAuthRequired) {
        addSpec(@"auth_done", @"✓ 我已完成，继续后台执行", AgyButtonStylePrimaryEmerald);
        addSpec(@"pop_win", @"弹出登录窗口", AgyButtonStyleAmber);
        addSpec(@"stop", @"停止", AgyButtonStyleDanger);
    } else if (mode == AgyIslandModePermissionRequired) {
        addSpec(@"open_prefs", @"打开系统隐私设置", AgyButtonStyleAmber);
        addSpec(@"auth_done", @"已开启，继续", AgyButtonStylePrimaryEmerald);
        addSpec(@"hide", @"关闭", AgyButtonStyleNeutral);
    } else if (mode == AgyIslandModeWorking) {
        BOOL watchingNow = [_appBadgeText isEqualToString:@"前台查看中"];
        addSpec(@"toggle_watch", watchingNow ? @"切回后台隐身" : @"查看真实窗口", watchingNow ? AgyButtonStyleActiveCyan : AgyButtonStyleNeutral);
        addSpec(@"manual_auth", @"我来接管/登录", AgyButtonStyleAmber);
        addSpec(@"stop", @"停止 (双击Esc)", AgyButtonStyleDanger);
    }

    if (specs.count == 0) return;

    NSFont *btnFont = [NSFont systemFontOfSize:11.4 weight:NSFontWeightMedium];
    CGFloat btnH = 26.0;
    CGFloat spacing = 8.0;
    CGFloat totalW = 0.0;
    NSMutableArray<NSNumber *> *widths = [NSMutableArray arrayWithCapacity:specs.count];
    for (AgyIslandButtonSpec *s in specs) {
        CGFloat tw = ceil([s.title sizeWithAttributes:@{NSFontAttributeName: btnFont}].width + 20.0);
        [widths addObject:@(tw)];
        totalW += tw;
    }
    totalW += (CGFloat)(specs.count > 1 ? specs.count - 1 : 0) * spacing;

    CGFloat curX = NSMidX(bodyRect) - totalW / 2.0;
    for (NSUInteger i = 0; i < specs.count; i++) {
        AgyIslandButtonSpec *s = specs[i];
        CGFloat w = widths[i].doubleValue;
        s.rect = NSMakeRect(curX, rowY, w, btnH);
        [_buttons addObject:s];
        [self drawButtonSpec:s alpha:expAlpha font:btnFont];
        curX += w + spacing;
    }
}

- (void)drawButtonSpec:(AgyIslandButtonSpec *)btn alpha:(CGFloat)alpha font:(NSFont *)font {
    BOOL hovered = (_hoveredButtonId && [_hoveredButtonId isEqualToString:btn.btnId]);
    BOOL pressed = (_pressedButtonId && [_pressedButtonId isEqualToString:btn.btnId]);
    NSRect drawRect = pressed ? NSInsetRect(btn.rect, 1.0, 0.8) : btn.rect;
    NSBezierPath *path = [NSBezierPath bezierPathWithRoundedRect:drawRect xRadius:13.0 yRadius:13.0];

    NSColor *bg, *border, *fg;
    switch (btn.style) {
        case AgyButtonStylePrimaryEmerald:
            bg = [NSColor colorWithCalibratedRed:0.10 green:0.78 blue:0.52 alpha:(pressed ? 0.52 : (hovered ? 0.40 : 0.28)) * alpha];
            border = [NSColor colorWithCalibratedRed:0.20 green:0.92 blue:0.65 alpha:0.68 * alpha];
            fg = [NSColor colorWithCalibratedRed:0.90 green:1.0 blue:0.95 alpha:alpha];
            break;
        case AgyButtonStyleActiveCyan:
            bg = [NSColor colorWithCalibratedRed:0.08 green:0.72 blue:0.88 alpha:(pressed ? 0.48 : (hovered ? 0.38 : 0.26)) * alpha];
            border = [NSColor colorWithCalibratedRed:0.18 green:0.86 blue:0.96 alpha:0.65 * alpha];
            fg = [NSColor colorWithCalibratedWhite:1.0 alpha:alpha];
            break;
        case AgyButtonStyleAmber:
            bg = [NSColor colorWithCalibratedRed:0.96 green:0.65 blue:0.14 alpha:(pressed ? 0.44 : (hovered ? 0.34 : 0.22)) * alpha];
            border = [NSColor colorWithCalibratedRed:0.98 green:0.78 blue:0.28 alpha:0.60 * alpha];
            fg = [NSColor colorWithCalibratedRed:1.0 green:0.94 blue:0.80 alpha:alpha];
            break;
        case AgyButtonStyleDanger:
            bg = [NSColor colorWithCalibratedRed:0.94 green:0.26 blue:0.26 alpha:(pressed ? 0.44 : (hovered ? 0.34 : 0.20)) * alpha];
            border = [NSColor colorWithCalibratedRed:0.98 green:0.45 blue:0.45 alpha:0.45 * alpha];
            fg = [NSColor colorWithCalibratedRed:1.0 green:0.86 blue:0.86 alpha:alpha];
            break;
        default:
            bg = [NSColor colorWithCalibratedWhite:1.0 alpha:(pressed ? 0.26 : (hovered ? 0.19 : 0.12)) * alpha];
            border = [NSColor colorWithCalibratedWhite:1.0 alpha:0.20 * alpha];
            fg = [NSColor colorWithCalibratedWhite:0.96 alpha:alpha];
            break;
    }

    [bg setFill];
    [path fill];
    [border setStroke];
    path.lineWidth = 1.0;
    [path stroke];

    NSDictionary *attrs = @{NSFontAttributeName: font, NSForegroundColorAttributeName: fg};
    NSSize sz = [btn.title sizeWithAttributes:attrs];
    [btn.title drawAtPoint:NSMakePoint(NSMidX(drawRect) - sz.width / 2.0, NSMidY(drawRect) - sz.height / 2.0)
            withAttributes:attrs];
}

- (NSString *)hitButtonAtPoint:(NSPoint)pt {
    for (AgyIslandButtonSpec *b in _buttons) {
        if (NSPointInRect(pt, b.rect)) return b.btnId;
    }
    return nil;
}

- (void)mouseMoved:(NSEvent *)event {
    NSPoint pt = [self convertPoint:event.locationInWindow fromView:nil];
    NSString *hit = [self hitButtonAtPoint:pt];
    if ((hit == nil && _hoveredButtonId != nil) || (hit != nil && ![hit isEqualToString:_hoveredButtonId])) {
        _hoveredButtonId = hit;
        self.needsDisplay = YES;
    }
}

- (void)mouseDown:(NSEvent *)event {
    NSPoint pt = [self convertPoint:event.locationInWindow fromView:nil];
    NSString *hit = [self hitButtonAtPoint:pt];
    if (hit) {
        _pressedButtonId = hit;
        self.needsDisplay = YES;
    } else if (mode == AgyIslandModeWorking && _onButtonTap) {
        _onButtonTap(@"island_body");
    }
}

- (void)mouseUp:(NSEvent *)event {
    NSPoint pt = [self convertPoint:event.locationInWindow fromView:nil];
    NSString *released = [self hitButtonAtPoint:pt];
    NSString *wasPressed = _pressedButtonId;
    _pressedButtonId = nil;
    self.needsDisplay = YES;
    if (wasPressed && released && [wasPressed isEqualToString:released] && _onButtonTap) {
        _onButtonTap(wasPressed);
    }
}

@end

// MARK: - Click-Through Skydive Screen Guide Annotation Overlay

@interface AgyGuideAnnotationView : NSView
@property (nonatomic, strong) NSArray<AgyAnnotationSpec *> *items;
@property (nonatomic, assign) CGFloat pulsePhase;
@end

@implementation AgyGuideAnnotationView

- (BOOL)isFlipped { return YES; }

- (instancetype)initWithFrame:(NSRect)frameRect {
    self = [super initWithFrame:frameRect];
    if (self) {
        _items = @[];
        _pulsePhase = 0.0;
    }
    return self;
}

- (NSColor *)resolveColor:(NSString *)name {
    NSString *n = name.lowercaseString ?: @"cyan";
    if ([n isEqualToString:@"amber"] || [n isEqualToString:@"yellow"] || [n isEqualToString:@"orange"]) {
        return [NSColor colorWithCalibratedRed:0.98 green:0.72 blue:0.14 alpha:1.0];
    }
    if ([n isEqualToString:@"emerald"] || [n isEqualToString:@"green"]) {
        return [NSColor colorWithCalibratedRed:0.12 green:0.86 blue:0.56 alpha:1.0];
    }
    if ([n isEqualToString:@"red"] || [n isEqualToString:@"crimson"]) {
        return [NSColor colorWithCalibratedRed:0.96 green:0.30 blue:0.34 alpha:1.0];
    }
    return [NSColor colorWithCalibratedRed:0.12 green:0.84 blue:0.96 alpha:1.0];
}

- (void)drawRect:(NSRect)dirtyRect {
    (void)dirtyRect;
    if (_items.count == 0 || self.bounds.size.width <= 20.0 || self.bounds.size.height <= 20.0) return;

    CGFloat pulse = 0.5 + 0.5 * sin(_pulsePhase);
    NSFont *font = [NSFont systemFontOfSize:12.0 weight:NSFontWeightSemibold];
    NSFont *badgeFont = [NSFont monospacedDigitSystemFontOfSize:11.0 weight:NSFontWeightBold];

    for (AgyAnnotationSpec *it in _items) {
        CGFloat cx = (fmax(0.0, fmin(1000.0, it.nx)) / 1000.0) * self.bounds.size.width;
        CGFloat cy = (fmax(0.0, fmin(1000.0, it.ny)) / 1000.0) * self.bounds.size.height;
        NSColor *col = [self resolveColor:it.colorName];

        if ([it.kind isEqualToString:@"box"] && it.nw > 4.0 && it.nh > 4.0) {
            CGFloat bw = (it.nw / 1000.0) * self.bounds.size.width;
            CGFloat bh = (it.nh / 1000.0) * self.bounds.size.height;
            NSRect rect = NSMakeRect(cx - bw / 2.0, cy - bh / 2.0, bw, bh);
            NSBezierPath *boxPath = [NSBezierPath bezierPathWithRoundedRect:rect xRadius:8.0 yRadius:8.0];
            [[col colorWithAlphaComponent:0.14 + 0.08 * pulse] setFill];
            [boxPath fill];
            [[col colorWithAlphaComponent:0.92] setStroke];
            boxPath.lineWidth = 2.4;
            [boxPath stroke];
        } else {
            CGFloat outerR = 18.0 + pulse * 8.0;
            NSBezierPath *outer = [NSBezierPath bezierPathWithOvalInRect:NSMakeRect(cx - outerR, cy - outerR, outerR * 2.0, outerR * 2.0)];
            [[col colorWithAlphaComponent:0.45 * (1.0 - pulse * 0.4)] setStroke];
            outer.lineWidth = 2.0;
            [outer stroke];

            CGFloat innerR = 12.0;
            NSBezierPath *inner = [NSBezierPath bezierPathWithOvalInRect:NSMakeRect(cx - innerR, cy - innerR, innerR * 2.0, innerR * 2.0)];
            [[col colorWithAlphaComponent:0.20] setFill];
            [inner fill];
            [[col colorWithAlphaComponent:0.96] setStroke];
            inner.lineWidth = 2.4;
            [inner stroke];

            [col setFill];
            [[NSBezierPath bezierPathWithOvalInRect:NSMakeRect(cx - 3.5, cy - 3.5, 7.0, 7.0)] fill];
        }

        NSString *numStr = [NSString stringWithFormat:@"%ld", (long)it.annotId];
        NSString *labelStr = it.label ?: @"";
        NSSize labelSz = [labelStr sizeWithAttributes:@{NSFontAttributeName: font}];
        CGFloat pillH = 24.0;
        CGFloat pillW = 22.0 + labelSz.width + 14.0;
        CGFloat px = cx + 18.0;
        CGFloat py = cy - pillH - 8.0;
        if (px + pillW > self.bounds.size.width - 8.0) px = fmax(8.0, cx - pillW - 18.0);
        if (py < 8.0) py = fmin(self.bounds.size.height - pillH - 8.0, cy + 18.0);

        NSRect pillRect = NSMakeRect(px, py, pillW, pillH);
        NSBezierPath *pillPath = [NSBezierPath bezierPathWithRoundedRect:pillRect xRadius:12.0 yRadius:12.0];
        [[NSColor colorWithCalibratedRed:0.05 green:0.08 blue:0.13 alpha:0.92] setFill];
        [pillPath fill];
        [[col colorWithAlphaComponent:0.85] setStroke];
        pillPath.lineWidth = 1.4;
        [pillPath stroke];

        NSRect circleRect = NSMakeRect(px + 4.0, py + 3.0, 18.0, 18.0);
        [col setFill];
        [[NSBezierPath bezierPathWithOvalInRect:circleRect] fill];
        NSSize nSz = [numStr sizeWithAttributes:@{NSFontAttributeName: badgeFont}];
        [numStr drawAtPoint:NSMakePoint(NSMidX(circleRect) - nSz.width / 2.0, NSMidY(circleRect) - nSz.height / 2.0)
             withAttributes:@{NSFontAttributeName: badgeFont, NSForegroundColorAttributeName: [NSColor blackColor]}];

        [labelStr drawAtPoint:NSMakePoint(px + 27.0, py + (pillH - labelSz.height) / 2.0)
               withAttributes:@{NSFontAttributeName: font, NSForegroundColorAttributeName: [NSColor whiteColor]}];
    }
}

@end

// MARK: - Click-Through AI Cursor & Ripple Canvas (Watch Mode)

@interface AgyAICursorCanvasView : NSView
@property (nonatomic, assign) CGPoint cursorStart;
@property (nonatomic, assign) CGPoint cursorCurrent;
@property (nonatomic, assign) CGPoint cursorTarget;
@property (nonatomic, assign) CFTimeInterval moveStartTime;
@property (nonatomic, assign) CFTimeInterval moveDuration;
@property (nonatomic, copy) NSString *cursorBadge;
@property (nonatomic, strong) NSMutableArray<AgyRippleEffect *> *ripples;
@property (nonatomic, assign) BOOL cursorVisible;

- (void)moveToPoint:(CGPoint)point badge:(NSString *)badge spawnClickRipple:(BOOL)spawnClickRipple isRightClick:(BOOL)isRightClick;
- (BOOL)stepAnimationAtTime:(CFTimeInterval)now;
@end

@implementation AgyAICursorCanvasView

- (BOOL)isFlipped { return YES; }

- (instancetype)initWithFrame:(NSRect)frameRect {
    self = [super initWithFrame:frameRect];
    if (self) {
        _cursorStart = CGPointMake(320, 240);
        _cursorCurrent = CGPointMake(320, 240);
        _cursorTarget = CGPointMake(320, 240);
        _moveDuration = 0.16;
        _cursorBadge = @"AI";
        _ripples = [NSMutableArray array];
    }
    return self;
}

- (void)moveToPoint:(CGPoint)point badge:(NSString *)badge spawnClickRipple:(BOOL)spawnClickRipple isRightClick:(BOOL)isRightClick {
    CFTimeInterval now = CACurrentMediaTime();
    if (!_cursorVisible) {
        _cursorCurrent = point;
        _cursorStart = point;
        _cursorTarget = point;
        _cursorVisible = YES;
    } else {
        _cursorStart = _cursorCurrent;
        _cursorTarget = point;
        _moveStartTime = now;
    }
    _cursorBadge = [badge copy] ?: @"AI";
    if (spawnClickRipple) {
        AgyRippleEffect *r = [[AgyRippleEffect alloc] init];
        r.x = point.x;
        r.y = point.y;
        r.startTime = now + 0.05;
        r.duration = 0.44;
        r.isRightClick = isRightClick;
        [_ripples addObject:r];
    }
    self.needsDisplay = YES;
}

- (BOOL)stepAnimationAtTime:(CFTimeInterval)now {
    BOOL animating = NO;
    if (_cursorVisible) {
        CFTimeInterval elapsed = now - _moveStartTime;
        if (elapsed < _moveDuration && _moveDuration > 0) {
            double t = fmax(0.0, fmin(1.0, elapsed / _moveDuration));
            double ease = 1.0 - pow(1.0 - t, 3.0);
            _cursorCurrent = CGPointMake(
                _cursorStart.x + (_cursorTarget.x - _cursorStart.x) * ease,
                _cursorStart.y + (_cursorTarget.y - _cursorStart.y) * ease
            );
            animating = YES;
        } else {
            _cursorCurrent = _cursorTarget;
        }
    }
    NSMutableArray<AgyRippleEffect *> *kept = [NSMutableArray array];
    for (AgyRippleEffect *r in _ripples) {
        if (now - r.startTime <= r.duration) [kept addObject:r];
    }
    _ripples = kept;
    if (_ripples.count > 0) animating = YES;
    if (animating) self.needsDisplay = YES;
    return animating;
}

- (void)drawRect:(NSRect)dirtyRect {
    (void)dirtyRect;
    if (self.bounds.size.width <= 20.0 || self.bounds.size.height <= 20.0) return;

    NSRect frameRect = NSInsetRect(self.bounds, 1.5, 1.5);
    NSBezierPath *borderPath = [NSBezierPath bezierPathWithRoundedRect:frameRect xRadius:11.0 yRadius:11.0];
    [[NSColor colorWithCalibratedRed:0.13 green:0.83 blue:0.93 alpha:0.52] setStroke];
    borderPath.lineWidth = 2.0;
    [borderPath stroke];

    CFTimeInterval now = CACurrentMediaTime();
    for (AgyRippleEffect *r in _ripples) {
        CFTimeInterval dt = now - r.startTime;
        if (dt < 0) continue;
        CGFloat p = fmax(0.0, fmin(1.0, dt / r.duration));
        CGFloat ease = 1.0 - pow(1.0 - p, 2.5);
        CGFloat radius = 5.0 + ease * 28.0;
        CGFloat alpha = (1.0 - p) * 0.90;
        NSColor *color = r.isRightClick
            ? [NSColor colorWithCalibratedRed:0.66 green:0.33 blue:0.97 alpha:alpha]
            : [NSColor colorWithCalibratedRed:0.06 green:0.82 blue:0.95 alpha:alpha];
        NSBezierPath *ring = [NSBezierPath bezierPathWithOvalInRect:NSMakeRect(r.x - radius, r.y - radius, radius * 2.0, radius * 2.0)];
        [color setStroke];
        ring.lineWidth = fmax(1.0, 2.8 * (1.0 - p * 0.6));
        [ring stroke];
    }

    if (!_cursorVisible) return;
    CGFloat cx = fmax(4.0, fmin(self.bounds.size.width - 6.0, _cursorCurrent.x));
    CGFloat cy = fmax(4.0, fmin(self.bounds.size.height - 6.0, _cursorCurrent.y));

    [NSGraphicsContext saveGraphicsState];
    NSShadow *shadow = [[NSShadow alloc] init];
    shadow.shadowColor = [NSColor colorWithCalibratedWhite:0.0 alpha:0.45];
    shadow.shadowBlurRadius = 4.0;
    shadow.shadowOffset = NSMakeSize(0.0, -1.5);
    [shadow set];

    NSBezierPath *arrow = [NSBezierPath bezierPath];
    [arrow moveToPoint:NSMakePoint(cx, cy)];
    [arrow lineToPoint:NSMakePoint(cx, cy + 19.5)];
    [arrow lineToPoint:NSMakePoint(cx + 5.0, cy + 15.2)];
    [arrow lineToPoint:NSMakePoint(cx + 8.8, cy + 22.4)];
    [arrow lineToPoint:NSMakePoint(cx + 11.7, cy + 21.0)];
    [arrow lineToPoint:NSMakePoint(cx + 7.9, cy + 13.9)];
    [arrow lineToPoint:NSMakePoint(cx + 14.3, cy + 13.9)];
    [arrow closePath];

    [[NSColor colorWithCalibratedRed:0.03 green:0.71 blue:0.85 alpha:0.98] setFill];
    [arrow fill];
    [[NSColor whiteColor] setStroke];
    arrow.lineWidth = 1.7;
    arrow.lineJoinStyle = NSLineJoinStyleRound;
    [arrow stroke];

    NSFont *font = [NSFont systemFontOfSize:10.5 weight:NSFontWeightSemibold];
    NSDictionary *attrs = @{NSFontAttributeName: font, NSForegroundColorAttributeName: [NSColor whiteColor]};
    NSSize textSz = [_cursorBadge sizeWithAttributes:attrs];
    CGFloat pillW = textSz.width + 12.0;
    CGFloat pillH = 18.0;
    CGFloat pillX = cx + 14.0;
    CGFloat pillY = cy + 15.0;
    if (pillX + pillW > self.bounds.size.width - 6.0) pillX = cx - pillW - 6.0;
    if (pillY + pillH > self.bounds.size.height - 6.0) pillY = cy - pillH - 4.0;

    NSRect pillRect = NSMakeRect(pillX, pillY, pillW, pillH);
    NSBezierPath *pillPath = [NSBezierPath bezierPathWithRoundedRect:pillRect xRadius:9.0 yRadius:9.0];
    [[NSColor colorWithCalibratedRed:0.05 green:0.45 blue:0.58 alpha:0.94] setFill];
    [pillPath fill];
    [[NSColor colorWithCalibratedWhite:1.0 alpha:0.35] setStroke];
    pillPath.lineWidth = 0.8;
    [pillPath stroke];
    [NSGraphicsContext restoreGraphicsState];

    [_cursorBadge drawAtPoint:NSMakePoint(pillX + 6.0, pillY + (pillH - textSz.height) / 2.0) withAttributes:attrs];
}

@end

// MARK: - Dynamic Island HUD Controller (30fps Adaptive + 0.0% Idle CPU + Double-Esc)

@interface AgyHUDController : NSObject
@property (nonatomic, strong, readonly) AgySharedHUDState *state;
- (void)setupUI;
- (void)handleCommand:(NSDictionary *)msg;
@end

@implementation AgyHUDController {
    CGFloat _canvasWidth;
    CGFloat _canvasHeight;
    AgyNotchPanel *_islandPanel;
    AgyDynamicIslandView *_islandView;
    NSPanel *_overlayPanel;
    AgyAICursorCanvasView *_cursorCanvas;
    NSPanel *_annotationPanel;
    AgyGuideAnnotationView *_annotationView;
    dispatch_block_t _annotationHideBlock;
    NSRunningApplication *_previousFrontApp;
    dispatch_block_t _autoHideBlock;
    NSTimer *_frameTimer;
    CFTimeInterval _lastFrameTime;
    CFTimeInterval _lastActivityTime;
    NSTimer *_windowTrackTimer;
    CFTimeInterval _lastEscTapTime;
    id _escMonitor;
}

- (instancetype)init {
    self = [super init];
    if (self) {
        _state = [[AgySharedHUDState alloc] init];
        _canvasWidth = 560.0;
        _canvasHeight = 210.0;
        _lastFrameTime = CACurrentMediaTime();
        _lastActivityTime = CACurrentMediaTime();
        _lastEscTapTime = 0.0;
    }
    return self;
}

- (void)setupUI {
    AgyScreenIslandMetrics m = agy_current_island_metrics();

    _islandPanel = [[AgyNotchPanel alloc]
        initWithContentRect:NSMakeRect(round(m.centerX - _canvasWidth / 2.0),
                                       round(NSMaxY(m.screenFrame) - _canvasHeight),
                                       _canvasWidth,
                                       _canvasHeight)
                  styleMask:(NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel)
                    backing:NSBackingStoreBuffered
                      defer:NO];
    _islandPanel.level = (NSWindowLevel)(CGWindowLevelForKey(kCGMainMenuWindowLevelKey) + 3);
    _islandPanel.collectionBehavior = (NSWindowCollectionBehaviorCanJoinAllSpaces |
                                       NSWindowCollectionBehaviorFullScreenAuxiliary |
                                       NSWindowCollectionBehaviorStationary |
                                       NSWindowCollectionBehaviorIgnoresCycle);
    _islandPanel.floatingPanel = YES;
    _islandPanel.hidesOnDeactivate = NO;
    _islandPanel.opaque = NO;
    _islandPanel.backgroundColor = [NSColor clearColor];
    _islandPanel.hasShadow = NO;
    _islandPanel.acceptsMouseMovedEvents = YES;
    _islandPanel.ignoresMouseEvents = YES;

    _islandView = [[AgyDynamicIslandView alloc] initWithFrame:NSMakeRect(0, 0, _canvasWidth, _canvasHeight)];
    _islandView->metrics = m;
    _islandView->widthSpring = agy_spring_make(m.notchWidth, 300.0, 24.0);
    _islandView->heightSpring = agy_spring_make(fmax(24.0, m.notchHeight), 300.0, 24.0);
    __weak typeof(self) weakSelf = self;
    _islandView.onButtonTap = ^(NSString *btnId) {
        [weakSelf handleIslandButton:btnId];
    };
    _islandPanel.contentView = _islandView;

    [[NSNotificationCenter defaultCenter]
        addObserverForName:NSApplicationDidChangeScreenParametersNotification
                    object:nil
                     queue:[NSOperationQueue mainQueue]
                usingBlock:^(NSNotification *note) {
        (void)note;
        [weakSelf reanchorToActiveScreen];
    }];

    // AI Cursor watch overlay panel
    _overlayPanel = [[NSPanel alloc]
        initWithContentRect:NSMakeRect(100, 100, 600, 400)
                  styleMask:(NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel)
                    backing:NSBackingStoreBuffered
                      defer:NO];
    _overlayPanel.level = (NSWindowLevel)CGWindowLevelForKey(kCGFloatingWindowLevelKey);
    _overlayPanel.collectionBehavior = (NSWindowCollectionBehaviorCanJoinAllSpaces |
                                        NSWindowCollectionBehaviorFullScreenAuxiliary);
    _overlayPanel.ignoresMouseEvents = YES;
    _overlayPanel.opaque = NO;
    _overlayPanel.backgroundColor = [NSColor clearColor];
    _overlayPanel.hasShadow = NO;
    _overlayPanel.hidesOnDeactivate = NO;

    _cursorCanvas = [[AgyAICursorCanvasView alloc] initWithFrame:_overlayPanel.contentView.bounds];
    _cursorCanvas.autoresizingMask = (NSViewWidthSizable | NSViewHeightSizable);
    [_overlayPanel.contentView addSubview:_cursorCanvas];

    // Click-through Guide Annotation panel
    _annotationPanel = [[NSPanel alloc]
        initWithContentRect:m.screenFrame
                  styleMask:(NSWindowStyleMaskBorderless | NSWindowStyleMaskNonactivatingPanel)
                    backing:NSBackingStoreBuffered
                      defer:NO];
    _annotationPanel.level = (NSWindowLevel)(CGWindowLevelForKey(kCGFloatingWindowLevelKey) + 1);
    _annotationPanel.collectionBehavior = (NSWindowCollectionBehaviorCanJoinAllSpaces |
                                           NSWindowCollectionBehaviorFullScreenAuxiliary |
                                           NSWindowCollectionBehaviorIgnoresCycle);
    _annotationPanel.ignoresMouseEvents = YES;
    _annotationPanel.opaque = NO;
    _annotationPanel.backgroundColor = [NSColor clearColor];
    _annotationPanel.hasShadow = NO;
    _annotationPanel.hidesOnDeactivate = NO;

    _annotationView = [[AgyGuideAnnotationView alloc] initWithFrame:_annotationPanel.contentView.bounds];
    _annotationView.autoresizingMask = (NSViewWidthSizable | NSViewHeightSizable);
    [_annotationPanel.contentView addSubview:_annotationView];

    // Global Double-Esc instant emergency stop (<5ms!)
    _escMonitor = [NSEvent addGlobalMonitorForEventsMatchingMask:NSEventMaskKeyDown handler:^(NSEvent *ev) {
        AgyHUDController *strong = weakSelf;
        if (!strong) return;
        if (ev.keyCode == 53) {
            CFTimeInterval now = CACurrentMediaTime();
            if (now - strong->_lastEscTapTime <= 0.38) {
                strong->_lastEscTapTime = 0.0;
                if (strong->_islandView->mode == AgyIslandModeWorking || strong->_state.watching || strong->_state.authActive) {
                    dispatch_async(dispatch_get_main_queue(), ^{
                        [strong triggerEmergencyStopWithReason:@"双击 Esc · 已紧急急停"];
                    });
                }
            } else {
                strong->_lastEscTapTime = now;
            }
        }
    }];

    [_state writeStateToDisk];
}

- (void)reanchorToActiveScreen {
    AgyScreenIslandMetrics m = agy_current_island_metrics();
    _islandView->metrics = m;
    [_islandPanel setFrame:NSMakeRect(round(m.centerX - _canvasWidth / 2.0),
                                      round(NSMaxY(m.screenFrame) - _canvasHeight),
                                      _canvasWidth,
                                      _canvasHeight)
                   display:YES];
    [self updateSpringTargets];
}

- (void)updateSpringTargets {
    AgyScreenIslandMetrics m = _islandView->metrics;
    CGFloat nh = m.hasHardwareNotch ? m.notchHeight : 7.0;

    switch (_islandView->mode) {
        case AgyIslandModeHidden:
            _islandView->widthSpring.target = m.notchWidth;
            _islandView->heightSpring.target = m.hasHardwareNotch ? m.notchHeight : 26.0;
            _islandView->radiusSpring.target = 16.0;
            _islandView->contentAlphaSpring.target = 0.0;
            _islandView->expandAlphaSpring.target = 0.0;
            break;
        case AgyIslandModeAuthRequired:
        case AgyIslandModePermissionRequired:
            _islandView->widthSpring.target = 486.0;
            _islandView->heightSpring.target = nh + 104.0;
            _islandView->radiusSpring.target = 24.0;
            _islandView->contentAlphaSpring.target = 1.0;
            _islandView->expandAlphaSpring.target = 1.0;
            break;
        case AgyIslandModeDone:
        case AgyIslandModeStopped:
            _islandView->widthSpring.target = 368.0;
            _islandView->heightSpring.target = nh + 36.0;
            _islandView->radiusSpring.target = 19.0;
            _islandView->contentAlphaSpring.target = 1.0;
            _islandView->expandAlphaSpring.target = 0.0;
            break;
        case AgyIslandModeWorking:
            if (_islandView->isHovered) {
                _islandView->widthSpring.target = 472.0;
                _islandView->heightSpring.target = nh + 74.0;
                _islandView->radiusSpring.target = 22.0;
                _islandView->contentAlphaSpring.target = 1.0;
                _islandView->expandAlphaSpring.target = 1.0;
            } else {
                _islandView->widthSpring.target = 392.0;
                _islandView->heightSpring.target = nh + 36.0;
                _islandView->radiusSpring.target = 19.0;
                _islandView->contentAlphaSpring.target = 1.0;
                _islandView->expandAlphaSpring.target = 0.0;
            }
            break;
    }
}

- (void)ensureFrameLoop {
    if (_islandView->mode != AgyIslandModeHidden && !_islandPanel.visible) {
        [self reanchorToActiveScreen];
        [_islandPanel orderFrontRegardless];
    }
    if (_frameTimer != nil) return;
    _lastFrameTime = CACurrentMediaTime();
    __weak typeof(self) weakSelf = self;
    _frameTimer = [NSTimer scheduledTimerWithTimeInterval:(1.0 / 30.0) repeats:YES block:^(NSTimer *t) {
        AgyHUDController *strong = weakSelf;
        if (!strong) {
            [t invalidate];
            return;
        }
        [strong tickFrame];
    }];
}

- (void)tickFrame {
    CFTimeInterval now = CACurrentMediaTime();
    CGFloat dt = fmax(1.0 / 120.0, fmin(0.06, now - _lastFrameTime));
    _lastFrameTime = now;

    // 12s working safety watchdog
    if (_islandView->mode == AgyIslandModeWorking && !_state.authActive && !_islandView->isHovered && !_state.watching) {
        if (now - _lastActivityTime > 12.0) {
            [self suckIntoNotchAndHide];
        }
    }

    // Live non-activating mouse proximity hover detection
    if (_islandView->mode != AgyIslandModeHidden) {
        NSPoint mouseScreen = [NSEvent mouseLocation];
        NSRect winFrame = _islandPanel.frame;
        if (NSPointInRect(mouseScreen, NSInsetRect(winFrame, -20.0, -20.0))) {
            CGFloat localX = mouseScreen.x - NSMinX(winFrame);
            CGFloat localFlippedY = NSMaxY(winFrame) - mouseScreen.y;
            NSRect hitRect = NSInsetRect([_islandView currentIslandBodyRect], -10.0, -6.0);
            BOOL inside = NSPointInRect(NSMakePoint(localX, localFlippedY), hitRect);
            if (inside != _islandView->isHovered) {
                _islandView->isHovered = inside;
                _islandPanel.ignoresMouseEvents = !inside;
                if (!inside) {
                    _islandView.hoveredButtonId = nil;
                    _islandView.pressedButtonId = nil;
                }
                [self updateSpringTargets];
            }
        } else if (_islandView->isHovered || !_islandPanel.ignoresMouseEvents) {
            _islandView->isHovered = NO;
            _islandView.hoveredButtonId = nil;
            _islandView.pressedButtonId = nil;
            _islandPanel.ignoresMouseEvents = YES;
            [self updateSpringTargets];
        }
    } else {
        _islandPanel.ignoresMouseEvents = YES;
    }

    BOOL moving = NO;
    if (agy_spring_step(&_islandView->widthSpring, dt)) moving = YES;
    if (agy_spring_step(&_islandView->heightSpring, dt)) moving = YES;
    if (agy_spring_step(&_islandView->radiusSpring, dt)) moving = YES;
    if (agy_spring_step(&_islandView->contentAlphaSpring, dt)) moving = YES;
    if (agy_spring_step(&_islandView->expandAlphaSpring, dt)) moving = YES;

    if (_islandView->textSlideProgress < 1.0) {
        _islandView->textSlideProgress = fmin(1.0, _islandView->textSlideProgress + dt * 7.0);
        moving = YES;
    }
    if (_islandView->mode != AgyIslandModeHidden) {
        _islandView->wavePhase += dt * 6.8;
        _islandView->glowPhase += dt * 3.2;
        moving = YES;
        _islandView.needsDisplay = YES;
    }

    BOOL cursorAnimating = _state.watching ? [_cursorCanvas stepAnimationAtTime:now] : NO;
    BOOL annotActive = NO;
    if (_annotationView.items.count > 0 && _annotationPanel.visible) {
        _annotationView.pulsePhase += dt * 4.5;
        _annotationView.needsDisplay = YES;
        annotActive = YES;
    }

    // Shut down timer cleanly -> 0.0% idle CPU!
    if (_islandView->mode == AgyIslandModeHidden && !moving && !cursorAnimating && !annotActive &&
        _islandView->contentAlphaSpring.current <= 0.02) {
        [_frameTimer invalidate];
        _frameTimer = nil;
        [_islandPanel orderOut:nil];
    }
}

- (void)scheduleAutoHideAfterSeconds:(double)seconds {
    if (_autoHideBlock) {
        dispatch_block_cancel(_autoHideBlock);
        _autoHideBlock = nil;
    }
    if (seconds <= 0.0) return;
    __weak typeof(self) weakSelf = self;
    dispatch_block_t blk = dispatch_block_create(0, ^{
        AgyHUDController *strong = weakSelf;
        if (!strong) return;
        if (strong->_state.authActive || strong->_islandView->isHovered) {
            [strong scheduleAutoHideAfterSeconds:3.5];
            return;
        }
        if (strong->_state.watching) {
            [strong scheduleAutoHideAfterSeconds:6.0];
            return;
        }
        [strong suckIntoNotchAndHide];
    });
    _autoHideBlock = blk;
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(seconds * NSEC_PER_SEC)), dispatch_get_main_queue(), blk);
}

- (void)suckIntoNotchAndHide {
    if (_autoHideBlock) {
        dispatch_block_cancel(_autoHideBlock);
        _autoHideBlock = nil;
    }
    [self stopWindowTracking];
    _islandView->isHovered = NO;
    _islandPanel.ignoresMouseEvents = YES;
    _islandView->mode = AgyIslandModeHidden;
    [self updateSpringTargets];
    [self ensureFrameLoop];
}

- (void)clearAnnotations {
    if (_annotationHideBlock) {
        dispatch_block_cancel(_annotationHideBlock);
        _annotationHideBlock = nil;
    }
    _annotationView.items = @[];
    [_annotationPanel orderOut:nil];
}

- (void)triggerEmergencyStopWithReason:(NSString *)reason {
    _state.stopTimestamp = [[NSDate date] timeIntervalSince1970];
    _state.authActive = NO;
    _state.watching = NO;
    [_state writeStateToDisk];
    [self stopWindowTracking];
    [self clearAnnotations];
    _islandView->mode = AgyIslandModeStopped;
    _islandView.telemetryBadgeText = @"已急停";
    [_islandView setStatusText:reason ?: @"已急停"];
    [self updateSpringTargets];
    [self ensureFrameLoop];
    [self scheduleAutoHideAfterSeconds:1.4];
}

- (BOOL)queryTargetQuartzBounds:(CGRect *)outRect {
    CGWindowListOption opts = kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements;
    CFArrayRef rawList = CGWindowListCopyWindowInfo(opts, kCGNullWindowID);
    NSArray *infoList = rawList ? CFBridgingRelease(rawList) : nil;
    NSDictionary *bestMatch = nil;

    if (infoList) {
        if (_state.targetWindowId != 0) {
            for (NSDictionary *item in infoList) {
                if ([item[(id)kCGWindowNumber] unsignedIntValue] == _state.targetWindowId) {
                    bestMatch = item;
                    break;
                }
            }
        }
        if (!bestMatch && _state.targetPid > 0) {
            pid_t myPid = getpid();
            for (NSDictionary *item in infoList) {
                pid_t p = (pid_t)[item[(id)kCGWindowOwnerPID] intValue];
                int layer = [item[(id)kCGWindowLayer] intValue];
                NSDictionary *b = item[(id)kCGWindowBounds];
                if (p == _state.targetPid && p != myPid && layer == 0 && b &&
                    [b[@"Width"] doubleValue] >= 180.0 && [b[@"Height"] doubleValue] >= 120.0) {
                    bestMatch = item;
                    _state.targetWindowId = [item[(id)kCGWindowNumber] unsignedIntValue];
                    break;
                }
            }
        }
    }

    if (bestMatch) {
        NSDictionary *b = bestMatch[(id)kCGWindowBounds];
        if (b && outRect) {
            *outRect = CGRectMake([b[@"X"] doubleValue], [b[@"Y"] doubleValue],
                                  [b[@"Width"] doubleValue], [b[@"Height"] doubleValue]);
            return YES;
        }
    }
    if (_state.hasExplicitBounds && outRect) {
        *outRect = _state.explicitBounds;
        return YES;
    }
    return NO;
}

- (NSRect)quartzToAppKit:(CGRect)qRect {
    NSScreen *primary = [[NSScreen screens] firstObject];
    CGFloat primaryH = primary ? primary.frame.size.height : 900.0;
    return NSMakeRect(qRect.origin.x, primaryH - qRect.origin.y - qRect.size.height, qRect.size.width, qRect.size.height);
}

- (void)syncOverlayToTargetWindow {
    CGRect qRect = CGRectZero;
    if (!_state.watching || _state.authActive || ![self queryTargetQuartzBounds:&qRect]) {
        [_overlayPanel orderOut:nil];
        return;
    }
    NSRect nsRect = [self quartzToAppKit:qRect];
    if (!NSEqualRects(_overlayPanel.frame, nsRect)) {
        [_overlayPanel setFrame:nsRect display:YES];
        _cursorCanvas.needsDisplay = YES;
    }
    if (!_overlayPanel.visible) {
        [_overlayPanel orderFrontRegardless];
    }
}

- (void)startWindowTracking {
    [self syncOverlayToTargetWindow];
    if (_windowTrackTimer != nil) return;
    __weak typeof(self) weakSelf = self;
    _windowTrackTimer = [NSTimer scheduledTimerWithTimeInterval:0.12 repeats:YES block:^(NSTimer *t) {
        (void)t;
        [weakSelf syncOverlayToTargetWindow];
    }];
}

- (void)stopWindowTracking {
    [_windowTrackTimer invalidate];
    _windowTrackTimer = nil;
    [_overlayPanel orderOut:nil];
}

- (void)capturePreviousAppIfNeeded {
    pid_t myPid = getpid();
    NSRunningApplication *front = [NSWorkspace sharedWorkspace].frontmostApplication;
    if (front && front.processIdentifier != myPid && front.processIdentifier != _state.targetPid) {
        _previousFrontApp = front;
    }
}

- (void)bringTargetAppToFront {
    [self capturePreviousAppIfNeeded];
    if (_state.targetPid > 0) {
        NSRunningApplication *app = [NSRunningApplication runningApplicationWithProcessIdentifier:_state.targetPid];
        if (app) {
            [app unhide];
            [app activateWithOptions:0];
        }
    } else if (_state.targetAppName.length > 0) {
        for (NSRunningApplication *app in [NSWorkspace sharedWorkspace].runningApplications) {
            if (app.localizedName && [app.localizedName localizedCaseInsensitiveContainsString:_state.targetAppName]) {
                _state.targetPid = app.processIdentifier;
                [app unhide];
                [app activateWithOptions:0];
                break;
            }
        }
    }
    __weak typeof(self) weakSelf = self;
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(0.06 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
        AgyHUDController *strong = weakSelf;
        if (strong) [strong->_islandPanel orderFrontRegardless];
    });
}

- (void)returnFocusToAntigravity {
    if (_previousFrontApp && !_previousFrontApp.terminated) {
        [_previousFrontApp activateWithOptions:0];
        return;
    }
    for (NSRunningApplication *app in [NSWorkspace sharedWorkspace].runningApplications) {
        NSString *n = app.localizedName.lowercaseString ?: @"";
        NSString *b = app.bundleIdentifier.lowercaseString ?: @"";
        if ([n containsString:@"antigravity"] || [b containsString:@"antigravity"] || [b containsString:@"jetski"]) {
            [app activateWithOptions:0];
            return;
        }
    }
}

- (void)applyWatchTransition:(BOOL)watching {
    if (watching) {
        _state.watching = YES;
        [_state writeStateToDisk];
        _islandView.appBadgeText = @"前台查看中";
        [self bringTargetAppToFront];
        __weak typeof(self) weakSelf = self;
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(0.06 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
            [weakSelf startWindowTracking];
        });
    } else {
        _state.watching = NO;
        [_state writeStateToDisk];
        _islandView.appBadgeText = _state.targetAppName ?: @"";
        [self stopWindowTracking];
        [self returnFocusToAntigravity];
        [self scheduleAutoHideAfterSeconds:3.5];
    }
    [self updateSpringTargets];
    [self ensureFrameLoop];
}

- (void)handleIslandButton:(NSString *)btnId {
    if ([btnId isEqualToString:@"toggle_watch"] || [btnId isEqualToString:@"island_body"]) {
        [self applyWatchTransition:!_state.watching];
    } else if ([btnId isEqualToString:@"pop_win"]) {
        [self bringTargetAppToFront];
    } else if ([btnId isEqualToString:@"manual_auth"]) {
        [self enterAuthTakeoverWithTitle:@"已暂停交给你手动登录 / 操作"
                                subtitle:@"在弹出的窗口完成扫码或授权后，点下方「我已完成」切回后台继续"
                               popWindow:YES
                               playChime:NO];
    } else if ([btnId isEqualToString:@"open_prefs"]) {
        NSURL *url = [NSURL URLWithString:_state.permissionSettingURL];
        if (url) [[NSWorkspace sharedWorkspace] openURL:url];
    } else if ([btnId isEqualToString:@"auth_done"]) {
        [self completeAuthTakeoverWithText:@"授权已完成 · 已切回后台继续执行"];
    } else if ([btnId isEqualToString:@"hide"]) {
        _state.authActive = NO;
        [_state writeStateToDisk];
        [self suckIntoNotchAndHide];
    } else if ([btnId isEqualToString:@"stop"]) {
        [self triggerEmergencyStopWithReason:@"已紧急中断 AI 后台操作"];
    }
}

- (void)enterAuthTakeoverWithTitle:(NSString *)title subtitle:(NSString *)subtitle popWindow:(BOOL)popWin playChime:(BOOL)playChime {
    if (_autoHideBlock) {
        dispatch_block_cancel(_autoHideBlock);
        _autoHideBlock = nil;
    }
    _state.authActive = YES;
    [_state writeStateToDisk];
    [self stopWindowTracking];

    _islandView->mode = AgyIslandModeAuthRequired;
    [_islandView setStatusText:title];
    _islandView.subtitleText = subtitle;
    [self updateSpringTargets];
    [self ensureFrameLoop];

    if (playChime) [[NSSound soundNamed:@"Glass"] play];
    if (popWin) [self bringTargetAppToFront];
}

- (void)completeAuthTakeoverWithText:(NSString *)text {
    BOOL shouldRestore = (_previousFrontApp != nil) || _state.watching;
    _state.authActive = NO;
    _state.watching = NO;
    _state.authResolvedTimestamp = [[NSDate date] timeIntervalSince1970];
    [_state writeStateToDisk];
    [self stopWindowTracking];
    if (shouldRestore) {
        [self returnFocusToAntigravity];
        _previousFrontApp = nil;
    }
    _islandView->mode = AgyIslandModeWorking;
    _islandView.appBadgeText = _state.targetAppName ?: @"";
    _islandView.subtitleText = @"";
    [_islandView setStatusText:text];
    [self updateSpringTargets];
    [self ensureFrameLoop];
    [self scheduleAutoHideAfterSeconds:4.0];
}

- (void)handleCommand:(NSDictionary *)msg {
    _lastActivityTime = CACurrentMediaTime();
    NSString *cmd = [msg[@"cmd"] isKindOfClass:[NSString class]] ? msg[@"cmd"] : @"status";

    if ([msg[@"pid"] isKindOfClass:[NSNumber class]] && [msg[@"pid"] intValue] > 0) {
        _state.targetPid = (pid_t)[msg[@"pid"] intValue];
    }
    if ([msg[@"window_id"] isKindOfClass:[NSNumber class]] && [msg[@"window_id"] unsignedIntValue] > 0) {
        _state.targetWindowId = [msg[@"window_id"] unsignedIntValue];
    }
    if ([msg[@"app"] isKindOfClass:[NSString class]] && [msg[@"app"] length] > 0) {
        _state.targetAppName = msg[@"app"];
        if (!_state.watching) _islandView.appBadgeText = msg[@"app"];
    }
    if ([msg[@"bounds"] isKindOfClass:[NSArray class]] && [(NSArray *)msg[@"bounds"] count] == 4) {
        NSArray *b = msg[@"bounds"];
        double bw = [b[2] doubleValue], bh = [b[3] doubleValue];
        if (bw > 20.0 && bh > 20.0) {
            _state.explicitBounds = CGRectMake([b[0] doubleValue], [b[1] doubleValue], bw, bh);
            _state.hasExplicitBounds = YES;
        }
    }
    if ([msg[@"inset_top"] isKindOfClass:[NSNumber class]]) {
        _state.contentInsetTop = fmax(0.0, [msg[@"inset_top"] doubleValue]);
    }
    if ([msg[@"content_size"] isKindOfClass:[NSArray class]] && [(NSArray *)msg[@"content_size"] count] == 2) {
        NSArray *cs = msg[@"content_size"];
        double cw = [cs[0] doubleValue], ch = [cs[1] doubleValue];
        if (cw > 20.0 && ch > 20.0) {
            _state.contentSize = CGSizeMake(cw, ch);
            _state.hasContentSize = YES;
        }
    }
    if ([msg[@"phase"] isKindOfClass:[NSString class]] && [msg[@"phase"] length] > 0) {
        _islandView.phaseTag = msg[@"phase"];
    }

    if ([msg[@"parallel_lanes"] isKindOfClass:[NSNumber class]] && [msg[@"parallel_lanes"] intValue] > 1) {
        _islandView.telemetryBadgeText = [NSString stringWithFormat:@"⚡ %d路并行", [msg[@"parallel_lanes"] intValue]];
    } else if ([msg[@"latency_ms"] isKindOfClass:[NSNumber class]] && [msg[@"latency_ms"] doubleValue] > 0.0) {
        double ms = [msg[@"latency_ms"] doubleValue];
        _islandView.telemetryBadgeText = (ms < 100.0)
            ? [NSString stringWithFormat:@"⚡ %.1fms", ms]
            : [NSString stringWithFormat:@"⚡ %.0fms", ms];
    }

    if ([cmd isEqualToString:@"hide"]) {
        _state.authActive = NO;
        _state.watching = NO;
        [_state writeStateToDisk];
        [self clearAnnotations];
        [self suckIntoNotchAndHide];
    } else if ([cmd isEqualToString:@"clear_annotations"]) {
        [self clearAnnotations];
    } else if ([cmd isEqualToString:@"annotate"]) {
        NSArray *rawItems = [msg[@"items"] isKindOfClass:[NSArray class]] ? msg[@"items"] : @[];
        NSMutableArray<AgyAnnotationSpec *> *specs = [NSMutableArray arrayWithCapacity:rawItems.count];
        for (NSUInteger i = 0; i < rawItems.count; i++) {
            NSDictionary *it = rawItems[i];
            if (![it isKindOfClass:[NSDictionary class]]) continue;
            AgyAnnotationSpec *sp = [[AgyAnnotationSpec alloc] init];
            // Support both v4 (id,x,y,w,h,kind) and v5 AnnotationItem (step,x1,y1,x2,y2,style)
            if ([it[@"id"] isKindOfClass:[NSNumber class]]) {
                sp.annotId = [it[@"id"] integerValue];
            } else if ([it[@"step"] isKindOfClass:[NSNumber class]]) {
                sp.annotId = [it[@"step"] integerValue];
            } else {
                sp.annotId = (NSInteger)(i + 1);
            }

            if ([it[@"x"] isKindOfClass:[NSNumber class]] && [it[@"y"] isKindOfClass:[NSNumber class]]) {
                sp.nx = [it[@"x"] doubleValue];
                sp.ny = [it[@"y"] doubleValue];
                sp.nw = [it[@"w"] isKindOfClass:[NSNumber class]] ? [it[@"w"] doubleValue] : 0.0;
                sp.nh = [it[@"h"] isKindOfClass:[NSNumber class]] ? [it[@"h"] doubleValue] : 0.0;
                sp.kind = [it[@"kind"] isKindOfClass:[NSString class]] ? it[@"kind"] : ((sp.nw > 4.0 && sp.nh > 4.0) ? @"box" : @"ring");
            } else {
                double x1 = [it[@"x1"] doubleValue];
                double y1 = [it[@"y1"] doubleValue];
                double x2 = [it[@"x2"] doubleValue];
                double y2 = [it[@"y2"] doubleValue];
                NSString *style = [it[@"style"] isKindOfClass:[NSString class]] ? it[@"style"] : nil;
                if (x2 > x1 + 4.0 && y2 > y1 + 4.0) {
                    sp.nx = (x1 + x2) / 2.0;
                    sp.ny = (y1 + y2) / 2.0;
                    sp.nw = x2 - x1;
                    sp.nh = y2 - y1;
                    sp.kind = (style.length > 0) ? style : @"box";
                } else {
                    sp.nx = x1;
                    sp.ny = y1;
                    sp.nw = 0.0;
                    sp.nh = 0.0;
                    sp.kind = (style.length > 0) ? style : @"ring";
                }
            }
            sp.label = ([it[@"label"] isKindOfClass:[NSString class]] && [it[@"label"] length] > 0)
                ? it[@"label"]
                : [NSString stringWithFormat:@"#%ld", (long)sp.annotId];
            sp.colorName = [it[@"color"] isKindOfClass:[NSString class]] ? it[@"color"] : @"cyan";
            [specs addObject:sp];
        }

        CGRect qRect = CGRectZero;
        NSRect targetRect;
        if ((_state.targetWindowId != 0 || _state.hasExplicitBounds) && [self queryTargetQuartzBounds:&qRect]) {
            targetRect = [self quartzToAppKit:qRect];
        } else {
            targetRect = agy_current_island_metrics().screenFrame;
        }
        [_annotationPanel setFrame:targetRect display:YES];
        _annotationView.items = specs;
        _annotationView.needsDisplay = YES;
        [_annotationPanel orderFrontRegardless];

        double dur = [msg[@"duration_sec"] isKindOfClass:[NSNumber class]] ? [msg[@"duration_sec"] doubleValue] : 6.0;
        dur = fmax(1.0, fmin(30.0, dur));
        if (_annotationHideBlock) dispatch_block_cancel(_annotationHideBlock);
        __weak typeof(self) weakSelf = self;
        dispatch_block_t hideBlk = dispatch_block_create(0, ^{
            [weakSelf clearAnnotations];
        });
        _annotationHideBlock = hideBlk;
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(dur * NSEC_PER_SEC)), dispatch_get_main_queue(), hideBlk);

        if (!_state.authActive) {
            _islandView->mode = AgyIslandModeWorking;
            _islandView.telemetryBadgeText = @"指引标注";
            [_islandView setStatusText:[msg[@"text"] isKindOfClass:[NSString class]] ? msg[@"text"] : @"屏幕指引标注已亮起"];
            [self updateSpringTargets];
            [self ensureFrameLoop];
            [self scheduleAutoHideAfterSeconds:fmin(dur, 4.5)];
        }
    } else if ([cmd isEqualToString:@"auth"]) {
        NSString *title = [msg[@"title"] isKindOfClass:[NSString class]] ? msg[@"title"] : @"需要你完成登录 / 授权";
        NSString *sub = [msg[@"text"] isKindOfClass:[NSString class]] ? msg[@"text"] : @"完成后点「我已完成」自动切回后台继续执行";
        BOOL popWin = [msg[@"pop_window"] isKindOfClass:[NSNumber class]] ? [msg[@"pop_window"] boolValue] : YES;
        [self enterAuthTakeoverWithTitle:title subtitle:sub popWindow:popWin playChime:YES];
    } else if ([cmd isEqualToString:@"auth_done"]) {
        NSString *txt = [msg[@"text"] isKindOfClass:[NSString class]] ? msg[@"text"] : @"检测到登录已完成 · 继续后台执行";
        [self completeAuthTakeoverWithText:txt];
    } else if ([cmd isEqualToString:@"permission"]) {
        if (_autoHideBlock) {
            dispatch_block_cancel(_autoHideBlock);
            _autoHideBlock = nil;
        }
        _state.authActive = YES;
        if ([msg[@"pref_url"] isKindOfClass:[NSString class]] && [msg[@"pref_url"] length] > 0) {
            _state.permissionSettingURL = msg[@"pref_url"];
        }
        [_state writeStateToDisk];
        _islandView->mode = AgyIslandModePermissionRequired;
        [_islandView setStatusText:[msg[@"title"] isKindOfClass:[NSString class]] ? msg[@"title"] : @"需要开启 macOS 屏幕录制 / 辅助权限"];
        _islandView.subtitleText = [msg[@"text"] isKindOfClass:[NSString class]] ? msg[@"text"] : @"点击下方按钮打开系统设置勾选 Antigravity 后点「已开启」";
        [[NSSound soundNamed:@"Glass"] play];
        [self updateSpringTargets];
        [self ensureFrameLoop];
    } else if ([cmd isEqualToString:@"watch"]) {
        BOOL wantWatch = [msg[@"watching"] isKindOfClass:[NSNumber class]] ? [msg[@"watching"] boolValue] : YES;
        if ([msg[@"text"] isKindOfClass:[NSString class]] && [msg[@"text"] length] > 0) {
            [_islandView setStatusText:msg[@"text"]];
        }
        if (_islandView->mode == AgyIslandModeHidden || _islandView->mode == AgyIslandModeDone) {
            _islandView->mode = AgyIslandModeWorking;
        }
        [self applyWatchTransition:wantWatch];
        [self scheduleAutoHideAfterSeconds:(wantWatch ? 9.0 : 4.0)];
    } else if ([cmd isEqualToString:@"cursor"]) {
        if (!_state.authActive) {
            _islandView->mode = AgyIslandModeWorking;
            if ([msg[@"text"] isKindOfClass:[NSString class]] && [msg[@"text"] length] > 0) {
                [_islandView setStatusText:msg[@"text"]];
            }
            [self updateSpringTargets];
            [self ensureFrameLoop];
            double hideSec = [msg[@"auto_hide_sec"] isKindOfClass:[NSNumber class]] ? [msg[@"auto_hide_sec"] doubleValue] : 4.0;
            [self scheduleAutoHideAfterSeconds:hideSec];
        }
        if (_state.watching && !_state.authActive) {
            [self syncOverlayToTargetWindow];
            CGFloat nx = [msg[@"nx"] isKindOfClass:[NSNumber class]] ? [msg[@"nx"] doubleValue] : 500.0;
            CGFloat ny = [msg[@"ny"] isKindOfClass:[NSNumber class]] ? [msg[@"ny"] doubleValue] : 500.0;
            NSString *kind = [msg[@"kind"] isKindOfClass:[NSString class]] ? msg[@"kind"] : @"move";
            NSString *badge = [msg[@"badge"] isKindOfClass:[NSString class]] ? msg[@"badge"] : @"AI";
            CGFloat winW = fmax(1.0, _overlayPanel.frame.size.width);
            CGFloat winH = fmax(1.0, _overlayPanel.frame.size.height);
            CGFloat topOff = fmin(winH * 0.35, _state.contentInsetTop);
            CGFloat cw = _state.hasContentSize ? _state.contentSize.width : winW;
            CGFloat ch = _state.hasContentSize ? _state.contentSize.height : (winH - topOff);
            CGFloat ox = fmax(0.0, (winW - cw) / 2.0);
            CGFloat px = ox + (fmax(0.0, fmin(1000.0, nx)) / 1000.0) * cw;
            CGFloat py = topOff + (fmax(0.0, fmin(1000.0, ny)) / 1000.0) * ch;
            BOOL isClick = ([kind isEqualToString:@"click"] || [kind isEqualToString:@"double_click"] || [kind isEqualToString:@"right_click"]);
            [_cursorCanvas moveToPoint:CGPointMake(px, py) badge:badge spawnClickRipple:isClick isRightClick:[kind isEqualToString:@"right_click"]];
        }
    } else {
        if (_state.authActive) return;
        BOOL isDone = [msg[@"done"] isKindOfClass:[NSNumber class]] ? [msg[@"done"] boolValue] : NO;
        _islandView->mode = isDone ? AgyIslandModeDone : AgyIslandModeWorking;
        [_islandView setStatusText:[msg[@"text"] isKindOfClass:[NSString class]] ? msg[@"text"] : @"正在后台执行..."];
        [self updateSpringTargets];
        [self ensureFrameLoop];
        double hideSec = [msg[@"auto_hide_sec"] isKindOfClass:[NSNumber class]] ? [msg[@"auto_hide_sec"] doubleValue] : (isDone ? 1.8 : 4.2);
        [self scheduleAutoHideAfterSeconds:hideSec];
        if (_state.watching) [self syncOverlayToTargetWindow];
    }
}

@end

static BOOL agy_hud_start_udp_server(uint16_t port, AgyHUDController *controller) {
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0) return NO;

    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_len = sizeof(addr);
    addr.sin_family = AF_INET;
    addr.sin_port = htons(port);
    addr.sin_addr.s_addr = inet_addr("127.0.0.1");

    if (bind(fd, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
        close(fd);
        return NO;
    }

    dispatch_async(dispatch_get_global_queue(QOS_CLASS_USER_INTERACTIVE, 0), ^{
        uint8_t buf[16384];
        for (;;) {
            ssize_t n = recv(fd, buf, sizeof(buf), 0);
            if (n <= 0) continue;
            @autoreleasepool {
                NSData *data = [NSData dataWithBytes:buf length:(NSUInteger)n];
                id obj = [NSJSONSerialization JSONObjectWithData:data options:0 error:nil];
                if ([obj isKindOfClass:[NSDictionary class]]) {
                    NSDictionary *dict = (NSDictionary *)obj;
                    dispatch_async(dispatch_get_main_queue(), ^{
                        [controller handleCommand:dict];
                    });
                }
            }
        }
    });
    return YES;
}

static void agy_hud_send_udp_packet(uint16_t port, NSDictionary *payload) {
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0) return;

    struct sockaddr_in addr;
    memset(&addr, 0, sizeof(addr));
    addr.sin_len = sizeof(addr);
    addr.sin_family = AF_INET;
    addr.sin_port = htons(port);
    addr.sin_addr.s_addr = inet_addr("127.0.0.1");

    NSData *data = [NSJSONSerialization dataWithJSONObject:payload options:0 error:nil];
    if (data) {
        sendto(fd, data.bytes, data.length, 0, (struct sockaddr *)&addr, sizeof(addr));
    }
    close(fd);
}

static void agy_hud_play_welcome_demo(void (^sendBlock)(NSDictionary *pkt)) {
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(0.12 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
        sendBlock(@{
            @"cmd": @"status",
            @"app": @"AGY v5.0",
            @"text": @"Skydive Rust 毫秒内核已就绪 · ScreenCaptureKit <5ms",
            @"latency_ms": @(3.2),
            @"done": @NO,
            @"auto_hide_sec": @(4.5)
        });
    });
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(1.4 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
        sendBlock(@{
            @"cmd": @"status",
            @"text": @"⚡ 10路并行静默引擎 + 原生 AXUIElement 直控",
            @"parallel_lanes": @10,
            @"done": @NO,
            @"auto_hide_sec": @(4.0)
        });
    });
    dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(2.8 * NSEC_PER_SEC)), dispatch_get_main_queue(), ^{
        sendBlock(@{
            @"cmd": @"status",
            @"text": @"✓ AGY Computer Use v5.0 Rust 已激活（双击 Esc 随时急停）",
            @"latency_ms": @(3.2),
            @"done": @YES,
            @"auto_hide_sec": @(1.6)
        });
    });
}

// ============================================================================
// MARK: - C-FFI Exports (Declared in macos_pal.h)
// ============================================================================

void agy_pal_init(void) {
    static dispatch_once_t onceToken;
    dispatch_once(&onceToken, ^{
        @autoreleasepool {
            (void)[AgyGridOverlayCache shared];
            (void)[AgySCKMultiStreamPool shared];
            (void)[AgyNativeWindowService shared];
            (void)[AgyNativeInputEngine shared];
            (void)[AgyAXSemanticEngine shared];
            agy_prewarm_vision_ocr_async();
        }
    });
}

void agy_pal_shutdown(void) {
    @autoreleasepool {
        [[AgySCKMultiStreamPool shared] stopAll];
    }
}

void agy_free_str(char *ptr) {
    if (ptr) free(ptr);
}

void agy_free_buf(uint8_t *ptr) {
    if (ptr) free(ptr);
}

char *agy_list_windows_json(void) {
    @autoreleasepool {
        NSArray<NSDictionary *> *wins = [[AgyNativeWindowService shared] listWindows];
        return agy_json_cstring(wins);
    }
}

char *agy_get_window_json(uint32_t window_id) {
    @autoreleasepool {
        NSDictionary *win = [[AgyNativeWindowService shared] getWindow:window_id];
        if (!win) return NULL;
        return agy_json_cstring(win);
    }
}

bool agy_set_visibility(int32_t pid, uint32_t window_id, bool watch) {
    @autoreleasepool {
        return [[AgyNativeWindowService shared] setVisibilityForPid:(pid_t)pid windowId:window_id watch:watch ? YES : NO];
    }
}

bool agy_warm_stream(uint32_t window_id, uint32_t monitor) {
    @autoreleasepool {
        return [[AgySCKMultiStreamPool shared] warmStreamForWindowId:window_id monitor:monitor > 0 ? monitor : 1];
    }
}

void agy_stop_all_streams(void) {
    @autoreleasepool {
        [[AgySCKMultiStreamPool shared] stopAll];
    }
}

int32_t agy_active_stream_count(void) {
    @autoreleasepool {
        return [[AgySCKMultiStreamPool shared] activeStreamCount];
    }
}

void agy_capture(const AgyCaptureOptions *opts, AgyCaptureResult *out_res) {
    if (!out_res) return;
    memset(out_res, 0, sizeof(*out_res));
    if (!opts) {
        out_res->ok = false;
        out_res->error = strdup("null_capture_options");
        return;
    }

    @autoreleasepool {
        CFAbsoluteTime t0 = CFAbsoluteTimeGetCurrent();
        NSString *src = @"sck";
        AgyFramePacket *pkt = [[AgySCKMultiStreamPool shared]
            grabFrameForWindowId:opts->window_id
                         monitor:(opts->monitor > 0 ? opts->monitor : 1)
                       outSource:&src];
        if (!pkt || !pkt.cgImage) {
            out_res->ok = false;
            out_res->capture_ms = round((CFAbsoluteTimeGetCurrent() - t0) * 10000.0) / 10.0;
            out_res->error = strdup("sck_capture_failed");
            return;
        }

        const char *hashUTF8 = [pkt.frameHash UTF8String] ?: "";
        strncpy(out_res->frame_hash, hashUTF8, sizeof(out_res->frame_hash) - 1);
        const char *srcUTF8 = [src UTF8String] ?: "sck";
        strncpy(out_res->source, srcUTF8, sizeof(out_res->source) - 1);
        out_res->logical_width = (uint32_t)MAX(1, pkt.logicalWidth);
        out_res->logical_height = (uint32_t)MAX(1, pkt.logicalHeight);
        memcpy(out_res->tiles, pkt->tiles, 144);
        out_res->has_tiles = true;

        if (opts->if_changed_since_hash && opts->if_changed_since_hash[0] != '\0' &&
            strcmp(opts->if_changed_since_hash, out_res->frame_hash) == 0) {
            out_res->ok = true;
            out_res->unchanged = true;
            out_res->image_width = (uint32_t)CGImageGetWidth(pkt.cgImage);
            out_res->image_height = (uint32_t)CGImageGetHeight(pkt.cgImage);
            out_res->capture_ms = round((CFAbsoluteTimeGetCurrent() - t0) * 10000.0) / 10.0;
            return;
        }

        uint8_t *jpegBuf = NULL;
        size_t jpegLen = 0;
        uint32_t dstW = 0, dstH = 0;
        BOOL encOk = agy_encode_frame_to_jpeg(
            pkt.cgImage,
            opts->max_dim,
            opts->quality,
            opts->draw_grid ? YES : NO,
            opts->draw_cursor ? YES : NO,
            opts->cursor_x,
            opts->cursor_y,
            opts->is_silent ? YES : NO,
            opts->has_marker ? YES : NO,
            opts->marker_x,
            opts->marker_y,
            opts->has_crop ? YES : NO,
            opts->crop,
            &jpegBuf,
            &jpegLen,
            &dstW,
            &dstH
        );
        if (!encOk) {
            out_res->ok = false;
            out_res->capture_ms = round((CFAbsoluteTimeGetCurrent() - t0) * 10000.0) / 10.0;
            out_res->error = strdup("jpeg_encode_failed");
            return;
        }

        out_res->ok = true;
        out_res->unchanged = false;
        out_res->jpeg_data = jpegBuf;
        out_res->jpeg_len = jpegLen;
        out_res->image_width = dstW;
        out_res->image_height = dstH;
        out_res->capture_ms = round((CFAbsoluteTimeGetCurrent() - t0) * 10000.0) / 10.0;
    }
}

char *agy_frame_sig_json(uint32_t window_id, uint32_t monitor) {
    @autoreleasepool {
        NSDictionary *res = [[AgySCKMultiStreamPool shared]
            frameSignatureForWindowId:window_id
                              monitor:(monitor > 0 ? monitor : 1)];
        return agy_json_cstring(res);
    }
}

char *agy_wait_change_json(
    uint32_t window_id,
    uint32_t monitor,
    const char *baseline_hash,
    const uint8_t *baseline_tiles,
    size_t baseline_tiles_len,
    double timeout_ms,
    double min_change_pct,
    double settle_ms
) {
    @autoreleasepool {
        NSString *bHash = agy_nsstring_from_cstr(baseline_hash) ?: @"";
        NSDictionary *res = [[AgySCKMultiStreamPool shared]
            waitForChangeWindowId:window_id
                          monitor:(monitor > 0 ? monitor : 1)
                     baselineHash:bHash
                    baselineTiles:baseline_tiles
                 baselineTilesLen:baseline_tiles_len
                        timeoutMs:timeout_ms
                     minChangePct:min_change_pct
                         settleMs:settle_ms];
        return agy_json_cstring(res);
    }
}

char *agy_ax_snapshot_json(
    int32_t pid,
    uint32_t window_id,
    bool has_bounds,
    double bx,
    double by,
    double bw,
    double bh,
    int32_t max_items,
    bool include_static_text,
    int32_t max_depth,
    bool ocr_fallback
) {
    @autoreleasepool {
        CGRect bounds = has_bounds ? CGRectMake(bx, by, bw, bh) : CGRectZero;
        NSInteger items = max_items > 0 ? MIN(120, max_items) : 55;
        NSInteger depth = max_depth > 0 ? MAX(4, MIN(22, max_depth)) : 18;
        NSDictionary *res = [[AgyAXSemanticEngine shared]
            snapshotForPid:(pid_t)pid
                  windowId:window_id
                 hasBounds:has_bounds ? YES : NO
              windowBounds:bounds
                  maxItems:items
         includeStaticText:include_static_text ? YES : NO
                  maxDepth:depth
                  budgetMs:60.0
               ocrFallback:ocr_fallback ? YES : NO];
        return agy_json_cstring(res);
    }
}

char *agy_ax_act_json(
    int32_t pid,
    uint32_t window_id,
    bool has_bounds,
    double bx,
    double by,
    double bw,
    double bh,
    const char *ref_str,
    const char *query,
    const char *role_filter,
    const char *action,
    const char *text,
    bool clear_first,
    bool press_enter,
    bool allow_stealth_fallback
) {
    @autoreleasepool {
        CGRect bounds = has_bounds ? CGRectMake(bx, by, bw, bh) : CGRectZero;
        NSDictionary *res = [[AgyAXSemanticEngine shared]
            performActionForPid:(pid_t)pid
                       windowId:window_id
                      hasBounds:has_bounds ? YES : NO
                   windowBounds:bounds
                            ref:agy_nsstring_from_cstr(ref_str)
                          query:agy_nsstring_from_cstr(query)
                     roleFilter:agy_nsstring_from_cstr(role_filter)
                         action:agy_nsstring_from_cstr(action) ?: @"press"
                           text:agy_nsstring_from_cstr(text)
                     clearFirst:clear_first ? YES : NO
                     pressEnter:press_enter ? YES : NO
           allowStealthFallback:allow_stealth_fallback ? YES : NO];
        return agy_json_cstring(res);
    }
}

bool agy_silent_click(int32_t pid, uint32_t window_id, double screen_x, double screen_y, const char *button, int32_t clicks, bool stealth) {
    @autoreleasepool {
        NSString *btn = agy_nsstring_from_cstr(button) ?: @"left";
        if (stealth) {
            return [[AgyNativeInputEngine shared] stealthClickPid:(pid_t)pid windowId:window_id screenX:screen_x screenY:screen_y button:btn clicks:clicks];
        }
        return [[AgyNativeInputEngine shared] postClickToPid:(pid_t)pid screenX:screen_x screenY:screen_y button:btn clicks:clicks];
    }
}

bool agy_silent_move(int32_t pid, double screen_x, double screen_y) {
    @autoreleasepool {
        return [[AgyNativeInputEngine shared] postMoveToPid:(pid_t)pid screenX:screen_x screenY:screen_y];
    }
}

bool agy_silent_scroll(int32_t pid, const char *direction, int32_t ticks) {
    @autoreleasepool {
        NSString *dir = agy_nsstring_from_cstr(direction) ?: @"down";
        return [[AgyNativeInputEngine shared] postScrollToPid:(pid_t)pid direction:dir ticks:ticks];
    }
}

bool agy_silent_drag(int32_t pid, double x1, double y1, double x2, double y2) {
    @autoreleasepool {
        return [[AgyNativeInputEngine shared] postDragToPid:(pid_t)pid x1:x1 y1:y1 x2:x2 y2:y2];
    }
}

bool agy_silent_key(int32_t pid, uint32_t window_id, const char *keys, bool stealth) {
    @autoreleasepool {
        NSString *k = agy_nsstring_from_cstr(keys) ?: @"";
        if (stealth) {
            return [[AgyNativeInputEngine shared] stealthKeyPid:(pid_t)pid windowId:window_id keys:k];
        }
        return [[AgyNativeInputEngine shared] postKeyToPid:(pid_t)pid keys:k];
    }
}

bool agy_silent_type(
    int32_t pid,
    uint32_t window_id,
    bool has_xy,
    double screen_x,
    double screen_y,
    const char *text,
    bool clear_first,
    bool press_enter,
    bool stealth
) {
    @autoreleasepool {
        NSString *txt = text ? [NSString stringWithUTF8String:text] : @"";
        AgyNativeInputEngine *input = [AgyNativeInputEngine shared];
        if (stealth) {
            return [input stealthTypePid:(pid_t)pid
                                windowId:window_id
                                   hasXY:has_xy ? YES : NO
                                 screenX:screen_x
                                 screenY:screen_y
                                    text:txt
                              clearFirst:clear_first ? YES : NO
                              pressEnter:press_enter ? YES : NO];
        }
        if (has_xy) {
            [input postClickToPid:(pid_t)pid screenX:screen_x screenY:screen_y button:@"left" clicks:1];
            usleep(18000);
        }
        if (clear_first) {
            [input postKeyToPid:(pid_t)pid keys:@"cmd+a"];
            [input postKeyToPid:(pid_t)pid keys:@"backspace"];
        }
        if (txt.length > 0) {
            [input pasteTextViaClipboard:txt toPid:(pid_t)pid useHid:NO];
        }
        if (press_enter) {
            usleep(12000);
            [input postKeyToPid:(pid_t)pid keys:@"enter"];
        }
        return true;
    }
}

char *agy_list_monitors_json(void) {
    @autoreleasepool {
        NSArray<NSScreen *> *screens = [NSScreen screens];
        NSMutableArray<NSDictionary *> *out = [NSMutableArray arrayWithCapacity:screens.count];
        CGFloat primaryH = screens.count > 0 ? screens[0].frame.size.height : 900.0;
        for (NSUInteger i = 0; i < screens.count; i++) {
            NSScreen *s = screens[i];
            NSRect f = s.frame;
            CGFloat scale = fmax(1.0, s.backingScaleFactor);
            double logLeft = f.origin.x;
            double logTop = primaryH - f.origin.y - f.size.height;
            double logW = f.size.width;
            double logH = f.size.height;
            [out addObject:@{
                @"index": @(i + 1),
                @"left": @((NSInteger)llround(logLeft * scale)),
                @"top": @((NSInteger)llround(logTop * scale)),
                @"width": @((NSInteger)llround(logW * scale)),
                @"height": @((NSInteger)llround(logH * scale)),
                @"logical_left": @(logLeft),
                @"logical_top": @(logTop),
                @"logical_width": @(logW),
                @"logical_height": @(logH),
                @"scale_x": @(scale),
                @"scale_y": @(scale)
            }];
        }
        if (out.count == 0) {
            [out addObject:@{
                @"index": @1,
                @"left": @0, @"top": @0, @"width": @1440, @"height": @900,
                @"logical_left": @0.0, @"logical_top": @0.0,
                @"logical_width": @1440.0, @"logical_height": @900.0,
                @"scale_x": @1.0, @"scale_y": @1.0
            }];
        }
        return agy_json_cstring(out);
    }
}

void agy_cursor_pos(int32_t *out_x, int32_t *out_y) {
    CGEventRef ev = CGEventCreate(NULL);
    if (ev) {
        CGPoint pt = CGEventGetLocation(ev);
        CFRelease(ev);
        if (out_x) *out_x = (int32_t)llround(pt.x);
        if (out_y) *out_y = (int32_t)llround(pt.y);
    } else {
        if (out_x) *out_x = 0;
        if (out_y) *out_y = 0;
    }
}

bool agy_fg_click(double x, double y, const char *button, int32_t clicks) {
    @autoreleasepool {
        return [[AgyNativeInputEngine shared] fgClickX:x y:y button:(agy_nsstring_from_cstr(button) ?: @"left") clicks:clicks];
    }
}

bool agy_fg_move(double x, double y) {
    @autoreleasepool {
        return [[AgyNativeInputEngine shared] fgMoveX:x y:y];
    }
}

bool agy_fg_scroll(double x, double y, const char *direction, int32_t ticks) {
    @autoreleasepool {
        return [[AgyNativeInputEngine shared] fgScrollX:x y:y direction:(agy_nsstring_from_cstr(direction) ?: @"down") ticks:ticks];
    }
}

bool agy_fg_drag(double sx, double sy, double ex, double ey) {
    @autoreleasepool {
        return [[AgyNativeInputEngine shared] fgDragSX:sx sy:sy ex:ex ey:ey];
    }
}

bool agy_fg_key(const char *keys) {
    @autoreleasepool {
        return [[AgyNativeInputEngine shared] fgKey:(agy_nsstring_from_cstr(keys) ?: @"")];
    }
}

bool agy_fg_type(const char *text, bool clear_first, bool press_enter) {
    @autoreleasepool {
        NSString *txt = text ? [NSString stringWithUTF8String:text] : @"";
        return [[AgyNativeInputEngine shared] fgType:txt clearFirst:clear_first ? YES : NO pressEnter:press_enter ? YES : NO];
    }
}

bool agy_check_global_stop_hotkey(void) {
    bool ctrl = CGEventSourceKeyState(kCGEventSourceStateCombinedSessionState, 59) ||
                CGEventSourceKeyState(kCGEventSourceStateCombinedSessionState, 62);
    bool alt = CGEventSourceKeyState(kCGEventSourceStateCombinedSessionState, 58) ||
               CGEventSourceKeyState(kCGEventSourceStateCombinedSessionState, 61);
    bool qKey = CGEventSourceKeyState(kCGEventSourceStateCombinedSessionState, 12);
    return ctrl && alt && qKey;
}

char *agy_permissions_status_json(void) {
    @autoreleasepool {
        BOOL sc = CGPreflightScreenCaptureAccess();
        BOOL ax = AXIsProcessTrusted();
        int32_t active = [[AgySCKMultiStreamPool shared] activeStreamCount];
        NSDictionary *res = @{
            @"platform": @"macos",
            @"version": @"5.0.0",
            @"sc_access": sc ? @YES : @NO,
            @"ax_access": ax ? @YES : @NO,
            @"active_streams": @(active),
            @"max_parallel_streams": @(kAgyMaxParallelStreams),
            @"ok": (sc && ax) ? @YES : @NO
        };
        return agy_json_cstring(res);
    }
}

int32_t agy_run_hud_daemon(uint16_t port, int32_t demo) {
    @autoreleasepool {
        uint16_t listenPort = port > 0 ? port : 47866;
        NSApplication *app = [NSApplication sharedApplication];
        [app setActivationPolicy:NSApplicationActivationPolicyAccessory];

        AgyHUDController *controller = [[AgyHUDController alloc] init];
        [controller setupUI];

        if (!agy_hud_start_udp_server(listenPort, controller)) {
            if (demo != 0) {
                agy_hud_play_welcome_demo(^(NSDictionary *pkt) {
                    agy_hud_send_udp_packet(listenPort, pkt);
                });
                [[NSRunLoop mainRunLoop] runUntilDate:[NSDate dateWithTimeIntervalSinceNow:4.6]];
            }
            return 0;
        }

        NSString *pidStr = [NSString stringWithFormat:@"%d\n", (int)getpid()];
        [pidStr writeToFile:controller.state.pidFilePath atomically:YES encoding:NSUTF8StringEncoding error:nil];

        if (demo != 0) {
            agy_hud_play_welcome_demo(^(NSDictionary *pkt) {
                [controller handleCommand:pkt];
            });
        }

        [app run];
        return 0;
    }
}
