#pragma once

/* macOS LP64 ABI checked against core-graphics-types 0.2.0,
 * core-graphics2 0.5.2 and objc2-core-graphics 0.3.2. */
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <mach/boolean.h>
#include <CoreFoundation/CoreFoundation.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef double CGFloat;
#define CGFLOAT_IS_DOUBLE 1
typedef struct CGPoint { CGFloat x, y; } CGPoint;
typedef struct CGSize { CGFloat width, height; } CGSize;
typedef struct CGVector { CGFloat dx, dy; } CGVector;
typedef struct CGRect { CGPoint origin; CGSize size; } CGRect;
typedef struct CGAffineTransform { CGFloat a, b, c, d, tx, ty; } CGAffineTransform;

/* Value constructors do not require framework imports. */
static inline CGPoint CGPointMake(CGFloat x, CGFloat y) {
    CGPoint point = { x, y };
    return point;
}
static inline CGSize CGSizeMake(CGFloat width, CGFloat height) {
    CGSize size = { width, height };
    return size;
}
static inline CGVector CGVectorMake(CGFloat dx, CGFloat dy) {
    CGVector vector = { dx, dy };
    return vector;
}
static inline CGRect CGRectMake(CGFloat x, CGFloat y, CGFloat width, CGFloat height) {
    CGRect rect = { { x, y }, { width, height } };
    return rect;
}

extern const CGPoint CGPointZero;
extern const CGSize CGSizeZero;
extern const CGRect CGRectZero;
extern const CGRect CGRectNull;
extern const CGRect CGRectInfinite;
extern CGFloat CGRectGetMinX(CGRect rect);
extern CGFloat CGRectGetMidX(CGRect rect);
extern CGFloat CGRectGetMaxX(CGRect rect);
extern CGFloat CGRectGetMinY(CGRect rect);
extern CGFloat CGRectGetMidY(CGRect rect);
extern CGFloat CGRectGetMaxY(CGRect rect);
extern CGFloat CGRectGetWidth(CGRect rect);
extern CGFloat CGRectGetHeight(CGRect rect);
extern bool CGPointEqualToPoint(CGPoint lhs, CGPoint rhs);
extern bool CGSizeEqualToSize(CGSize lhs, CGSize rhs);
extern bool CGRectEqualToRect(CGRect lhs, CGRect rhs);
extern bool CGRectIsEmpty(CGRect rect);
extern bool CGRectIsNull(CGRect rect);
extern bool CGRectIsInfinite(CGRect rect);
extern bool CGRectContainsPoint(CGRect rect, CGPoint point);
extern bool CGRectContainsRect(CGRect outer, CGRect inner);
extern bool CGRectIntersectsRect(CGRect lhs, CGRect rhs);
extern CGRect CGRectIntersection(CGRect lhs, CGRect rhs);
extern CGRect CGRectUnion(CGRect lhs, CGRect rhs);
extern CGRect CGRectIntegral(CGRect rect);
extern CGRect CGRectStandardize(CGRect rect);
extern CGRect CGRectInset(CGRect rect, CGFloat dx, CGFloat dy);
extern CGRect CGRectOffset(CGRect rect, CGFloat dx, CGFloat dy);

extern const CGAffineTransform CGAffineTransformIdentity;
extern CGAffineTransform CGAffineTransformMake(CGFloat a, CGFloat b, CGFloat c, CGFloat d, CGFloat tx, CGFloat ty);
extern CGAffineTransform CGAffineTransformMakeTranslation(CGFloat tx, CGFloat ty);
extern CGAffineTransform CGAffineTransformMakeScale(CGFloat sx, CGFloat sy);
extern CGAffineTransform CGAffineTransformMakeRotation(CGFloat angle);
extern CGAffineTransform CGAffineTransformConcat(CGAffineTransform first, CGAffineTransform second);
extern CGAffineTransform CGAffineTransformInvert(CGAffineTransform transform);
extern CGPoint CGPointApplyAffineTransform(CGPoint point, CGAffineTransform transform);
extern CGSize CGSizeApplyAffineTransform(CGSize size, CGAffineTransform transform);
extern CGRect CGRectApplyAffineTransform(CGRect rect, CGAffineTransform transform);

typedef struct CGDisplayMode *CGDisplayModeRef;
typedef struct CGColorSpace *CGColorSpaceRef;
typedef struct CGColor *CGColorRef;
typedef struct CGDataProvider *CGDataProviderRef;
typedef struct CGImage *CGImageRef;
typedef struct CGContext *CGContextRef;

/* Display predicates use Mach boolean_t, unlike geometry predicates. */
typedef uint32_t CGDirectDisplayID;
typedef uint32_t CGDisplayCount;
typedef int32_t CGError;
#define kCGNullDirectDisplay ((CGDirectDisplayID)0)
enum {
    kCGErrorSuccess = 0, kCGErrorFailure = 1000, kCGErrorIllegalArgument = 1001,
    kCGErrorInvalidConnection = 1002, kCGErrorInvalidContext = 1003,
    kCGErrorCannotComplete = 1004, kCGErrorNotImplemented = 1006,
    kCGErrorRangeCheck = 1007, kCGErrorTypeCheck = 1008,
    kCGErrorInvalidOperation = 1010, kCGErrorNoneAvailable = 1011
};
extern CGDirectDisplayID CGMainDisplayID(void);
extern CGError CGGetActiveDisplayList(uint32_t capacity, CGDirectDisplayID *displays, uint32_t *count);
extern CGError CGGetOnlineDisplayList(uint32_t capacity, CGDirectDisplayID *displays, uint32_t *count);
extern CGError CGGetDisplaysWithPoint(CGPoint point, uint32_t capacity, CGDirectDisplayID *displays, uint32_t *count);
extern CGError CGGetDisplaysWithRect(CGRect rect, uint32_t capacity, CGDirectDisplayID *displays, uint32_t *count);
extern CGRect CGDisplayBounds(CGDirectDisplayID display);
extern size_t CGDisplayPixelsWide(CGDirectDisplayID display);
extern size_t CGDisplayPixelsHigh(CGDirectDisplayID display);
extern CGSize CGDisplayScreenSize(CGDirectDisplayID display);
extern double CGDisplayRotation(CGDirectDisplayID display);
extern boolean_t CGDisplayIsActive(CGDirectDisplayID display);
extern boolean_t CGDisplayIsOnline(CGDirectDisplayID display);
extern boolean_t CGDisplayIsMain(CGDirectDisplayID display);
extern boolean_t CGDisplayIsBuiltin(CGDirectDisplayID display);
extern uint32_t CGDisplayVendorNumber(CGDirectDisplayID display);
extern uint32_t CGDisplayModelNumber(CGDirectDisplayID display);
extern uint32_t CGDisplaySerialNumber(CGDirectDisplayID display);
extern CGColorSpaceRef CGDisplayCopyColorSpace(CGDirectDisplayID display);
extern CFArrayRef CGDisplayCopyAllDisplayModes(CGDirectDisplayID display, CFDictionaryRef options);
extern CGDisplayModeRef CGDisplayCopyDisplayMode(CGDirectDisplayID display);
extern CGDisplayModeRef CGDisplayModeRetain(CGDisplayModeRef mode);
extern void CGDisplayModeRelease(CGDisplayModeRef mode);
extern size_t CGDisplayModeGetWidth(CGDisplayModeRef mode);
extern size_t CGDisplayModeGetHeight(CGDisplayModeRef mode);
extern size_t CGDisplayModeGetPixelWidth(CGDisplayModeRef mode);
extern size_t CGDisplayModeGetPixelHeight(CGDisplayModeRef mode);
extern double CGDisplayModeGetRefreshRate(CGDisplayModeRef mode);

/* Colors and profiles. */
typedef int32_t CGColorSpaceModel;
enum {
    kCGColorSpaceModelUnknown = -1, kCGColorSpaceModelMonochrome = 0,
    kCGColorSpaceModelRGB = 1, kCGColorSpaceModelCMYK = 2, kCGColorSpaceModelLab = 3,
    kCGColorSpaceModelDeviceN = 4, kCGColorSpaceModelIndexed = 5, kCGColorSpaceModelPattern = 6
};
typedef int32_t CGColorRenderingIntent;
enum {
    kCGRenderingIntentDefault = 0, kCGRenderingIntentAbsoluteColorimetric = 1,
    kCGRenderingIntentRelativeColorimetric = 2, kCGRenderingIntentPerceptual = 3,
    kCGRenderingIntentSaturation = 4
};
extern const CFStringRef kCGColorSpaceSRGB;
extern const CFStringRef kCGColorSpaceGenericRGB;
extern const CFStringRef kCGColorSpaceGenericGray;
extern const CFStringRef kCGColorSpaceDisplayP3;
extern CFTypeID CGColorSpaceGetTypeID(void);
extern CGColorSpaceRef CGColorSpaceCreateDeviceGray(void);
extern CGColorSpaceRef CGColorSpaceCreateDeviceRGB(void);
extern CGColorSpaceRef CGColorSpaceCreateDeviceCMYK(void);
extern CGColorSpaceRef CGColorSpaceCreateWithName(CFStringRef name);
extern CGColorSpaceRef CGColorSpaceRetain(CGColorSpaceRef space);
extern void CGColorSpaceRelease(CGColorSpaceRef space);
extern CGColorSpaceModel CGColorSpaceGetModel(CGColorSpaceRef space);
extern size_t CGColorSpaceGetNumberOfComponents(CGColorSpaceRef space);
extern CFTypeID CGColorGetTypeID(void);
extern CGColorRef CGColorCreate(CGColorSpaceRef space, const CGFloat *components);
extern CGColorRef CGColorCreateGenericRGB(CGFloat red, CGFloat green, CGFloat blue, CGFloat alpha);
extern CGColorRef CGColorRetain(CGColorRef color);
extern void CGColorRelease(CGColorRef color);
extern CGColorSpaceRef CGColorGetColorSpace(CGColorRef color);
extern size_t CGColorGetNumberOfComponents(CGColorRef color);
extern const CGFloat *CGColorGetComponents(CGColorRef color);
extern CGFloat CGColorGetAlpha(CGColorRef color);

/* Images and their backing bytes. */
typedef uint32_t CGImageAlphaInfo;
typedef uint32_t CGBitmapInfo;
enum {
    kCGImageAlphaNone = 0, kCGImageAlphaPremultipliedLast = 1,
    kCGImageAlphaPremultipliedFirst = 2, kCGImageAlphaLast = 3,
    kCGImageAlphaFirst = 4, kCGImageAlphaNoneSkipLast = 5,
    kCGImageAlphaNoneSkipFirst = 6, kCGImageAlphaOnly = 7,
    kCGBitmapAlphaInfoMask = 0x1f, kCGBitmapFloatComponents = 0x100,
    kCGBitmapByteOrderMask = 0x7000, kCGBitmapByteOrderDefault = 0,
    kCGBitmapByteOrder16Little = 0x1000, kCGBitmapByteOrder32Little = 0x2000,
    kCGBitmapByteOrder16Big = 0x3000, kCGBitmapByteOrder32Big = 0x4000
};
#define kCGBitmapByteOrder16Host kCGBitmapByteOrder16Little
#define kCGBitmapByteOrder32Host kCGBitmapByteOrder32Little

typedef void (*CGDataProviderReleaseDataCallback)(void *, const void *, size_t);
extern CGDataProviderRef CGDataProviderCreateWithData(void *info, const void *data, size_t size, CGDataProviderReleaseDataCallback releaseData);
extern CGDataProviderRef CGDataProviderCreateWithCFData(CFDataRef data);
extern CGDataProviderRef CGDataProviderRetain(CGDataProviderRef provider);
extern void CGDataProviderRelease(CGDataProviderRef provider);
extern CFDataRef CGDataProviderCopyData(CGDataProviderRef provider);
extern CFTypeID CGImageGetTypeID(void);
extern CGImageRef CGImageCreate(size_t width, size_t height, size_t bitsPerComponent, size_t bitsPerPixel, size_t bytesPerRow, CGColorSpaceRef space, CGBitmapInfo bitmapInfo, CGDataProviderRef provider, const CGFloat *decode, bool interpolate, CGColorRenderingIntent intent);
extern CGImageRef CGImageCreateCopy(CGImageRef image);
extern CGImageRef CGImageCreateWithImageInRect(CGImageRef image, CGRect rect);
extern CGImageRef CGImageRetain(CGImageRef image);
extern void CGImageRelease(CGImageRef image);
extern size_t CGImageGetWidth(CGImageRef image);
extern size_t CGImageGetHeight(CGImageRef image);
extern size_t CGImageGetBitsPerComponent(CGImageRef image);
extern size_t CGImageGetBitsPerPixel(CGImageRef image);
extern size_t CGImageGetBytesPerRow(CGImageRef image);
extern CGColorSpaceRef CGImageGetColorSpace(CGImageRef image);
extern CGImageAlphaInfo CGImageGetAlphaInfo(CGImageRef image);
extern CGBitmapInfo CGImageGetBitmapInfo(CGImageRef image);
extern CGDataProviderRef CGImageGetDataProvider(CGImageRef image);

/* Bitmap drawing and image conversion. */
extern CGContextRef CGBitmapContextCreate(void *data, size_t width, size_t height, size_t bitsPerComponent, size_t bytesPerRow, CGColorSpaceRef space, CGBitmapInfo bitmapInfo);
extern void *CGBitmapContextGetData(CGContextRef context);
extern size_t CGBitmapContextGetWidth(CGContextRef context);
extern size_t CGBitmapContextGetHeight(CGContextRef context);
extern size_t CGBitmapContextGetBytesPerRow(CGContextRef context);
extern CGImageRef CGBitmapContextCreateImage(CGContextRef context);
extern CGContextRef CGContextRetain(CGContextRef context);
extern void CGContextRelease(CGContextRef context);
extern void CGContextSaveGState(CGContextRef context);
extern void CGContextRestoreGState(CGContextRef context);
extern void CGContextTranslateCTM(CGContextRef context, CGFloat tx, CGFloat ty);
extern void CGContextScaleCTM(CGContextRef context, CGFloat sx, CGFloat sy);
extern void CGContextRotateCTM(CGContextRef context, CGFloat angle);
extern void CGContextSetRGBFillColor(CGContextRef context, CGFloat red, CGFloat green, CGFloat blue, CGFloat alpha);
extern void CGContextSetFillColorWithColor(CGContextRef context, CGColorRef color);
extern void CGContextFillRect(CGContextRef context, CGRect rect);
extern void CGContextClearRect(CGContextRef context, CGRect rect);
extern void CGContextDrawImage(CGContextRef context, CGRect rect, CGImageRef image);

#ifdef __cplusplus
}
#endif
