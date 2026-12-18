#pragma once

/* macOS LP64. ABI facts checked against core-foundation-sys 0.8.7 and
 * objc2-core-foundation 0.3.2, notably the CFIndex-backed enum types. */
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef uint8_t Boolean;
typedef int8_t SInt8;
typedef int16_t SInt16;
typedef int32_t SInt32;
typedef int64_t SInt64;
typedef uint8_t UInt8;
typedef uint16_t UInt16;
typedef uint32_t UInt32;
typedef uint64_t UInt64;
typedef UInt16 UniChar;
typedef SInt32 OSStatus;

typedef long CFIndex;
typedef unsigned long CFTypeID;
typedef unsigned long CFHashCode;
typedef unsigned long CFOptionFlags;
typedef CFIndex CFComparisonResult;
enum { kCFCompareLessThan = -1, kCFCompareEqualTo = 0, kCFCompareGreaterThan = 1 };
#define kCFNotFound ((CFIndex)-1)

typedef struct { CFIndex location, length; } CFRange;
static inline CFRange CFRangeMake(CFIndex location, CFIndex length) {
    CFRange range = { location, length };
    return range;
}

typedef const void *CFTypeRef;
typedef CFTypeRef CFPropertyListRef;
typedef const struct __CFAllocator *CFAllocatorRef;
typedef const struct __CFNull *CFNullRef;
typedef const struct __CFBoolean *CFBooleanRef;
typedef const struct __CFNumber *CFNumberRef;
typedef const struct __CFDate *CFDateRef;
typedef const struct __CFString *CFStringRef;
typedef struct __CFString *CFMutableStringRef;
typedef const struct __CFData *CFDataRef;
typedef struct __CFData *CFMutableDataRef;
typedef const struct __CFArray *CFArrayRef;
typedef struct __CFArray *CFMutableArrayRef;
typedef const struct __CFDictionary *CFDictionaryRef;
typedef struct __CFDictionary *CFMutableDictionaryRef;

/* Ownership and object inspection. */
extern const CFAllocatorRef kCFAllocatorDefault;
extern const CFAllocatorRef kCFAllocatorSystemDefault;
extern const CFAllocatorRef kCFAllocatorMalloc;
extern const CFAllocatorRef kCFAllocatorNull;
extern CFAllocatorRef CFAllocatorGetDefault(void);
extern void *CFAllocatorAllocate(CFAllocatorRef allocator, CFIndex size, CFOptionFlags hint);
extern void *CFAllocatorReallocate(CFAllocatorRef allocator, void *ptr, CFIndex size, CFOptionFlags hint);
extern void CFAllocatorDeallocate(CFAllocatorRef allocator, void *ptr);
extern CFAllocatorRef CFGetAllocator(CFTypeRef object);
extern CFTypeRef CFRetain(CFTypeRef object);
extern void CFRelease(CFTypeRef object);
extern CFIndex CFGetRetainCount(CFTypeRef object);
extern CFTypeID CFGetTypeID(CFTypeRef object);
extern Boolean CFEqual(CFTypeRef lhs, CFTypeRef rhs);
extern CFHashCode CFHash(CFTypeRef object);
extern CFStringRef CFCopyDescription(CFTypeRef object);
extern CFStringRef CFCopyTypeIDDescription(CFTypeID type);
extern void CFShow(CFTypeRef object);
extern const CFNullRef kCFNull;
extern CFTypeID CFNullGetTypeID(void);

typedef double CFTimeInterval;
typedef CFTimeInterval CFAbsoluteTime;
extern const CFTimeInterval kCFAbsoluteTimeIntervalSince1970;
extern CFAbsoluteTime CFAbsoluteTimeGetCurrent(void);
extern CFTypeID CFDateGetTypeID(void);
extern CFDateRef CFDateCreate(CFAllocatorRef allocator, CFAbsoluteTime time);
extern CFAbsoluteTime CFDateGetAbsoluteTime(CFDateRef date);

/* Scalar objects. CFBooleanRef and Boolean are not interchangeable. */
extern const CFBooleanRef kCFBooleanTrue;
extern const CFBooleanRef kCFBooleanFalse;
extern CFTypeID CFBooleanGetTypeID(void);
extern Boolean CFBooleanGetValue(CFBooleanRef value);

typedef CFIndex CFNumberType;
enum {
    kCFNumberSInt8Type = 1, kCFNumberSInt16Type = 2,
    kCFNumberSInt32Type = 3, kCFNumberSInt64Type = 4,
    kCFNumberFloat32Type = 5, kCFNumberFloat64Type = 6,
    kCFNumberCharType = 7, kCFNumberShortType = 8, kCFNumberIntType = 9,
    kCFNumberLongType = 10, kCFNumberLongLongType = 11,
    kCFNumberFloatType = 12, kCFNumberDoubleType = 13,
    kCFNumberCFIndexType = 14, kCFNumberNSIntegerType = 15, kCFNumberCGFloatType = 16
};
extern CFTypeID CFNumberGetTypeID(void);
extern CFNumberRef CFNumberCreate(CFAllocatorRef allocator, CFNumberType type, const void *value);
extern CFNumberType CFNumberGetType(CFNumberRef number);
extern CFIndex CFNumberGetByteSize(CFNumberRef number);
extern Boolean CFNumberIsFloatType(CFNumberRef number);
extern Boolean CFNumberGetValue(CFNumberRef number, CFNumberType type, void *value);
extern CFComparisonResult CFNumberCompare(CFNumberRef lhs, CFNumberRef rhs, void *context);

/* Only expose CFSTR when the compiler can emit a constant CF object. */
#ifdef __has_builtin
#if __has_builtin(__builtin___CFStringMakeConstantString)
#define CFSTR(literal) ((CFStringRef)__builtin___CFStringMakeConstantString(literal))
#endif
#endif

typedef UInt32 CFStringEncoding;
enum {
    kCFStringEncodingMacRoman = 0, kCFStringEncodingASCII = 0x0600,
    kCFStringEncodingISOLatin1 = 0x0201, kCFStringEncodingWindowsLatin1 = 0x0500,
    kCFStringEncodingUTF8 = 0x08000100, kCFStringEncodingUnicode = 0x0100,
    kCFStringEncodingUTF16 = 0x0100, kCFStringEncodingUTF16BE = 0x10000100,
    kCFStringEncodingUTF16LE = 0x14000100, kCFStringEncodingUTF32 = 0x0c000100,
    kCFStringEncodingUTF32BE = 0x18000100, kCFStringEncodingUTF32LE = 0x1c000100
};
typedef CFOptionFlags CFStringCompareFlags;
enum {
    kCFCompareCaseInsensitive = 1, kCFCompareBackwards = 4, kCFCompareAnchored = 8,
    kCFCompareNonliteral = 16, kCFCompareLocalized = 32, kCFCompareNumerically = 64,
    kCFCompareDiacriticInsensitive = 128, kCFCompareWidthInsensitive = 256,
    kCFCompareForcedOrdering = 512
};
extern CFTypeID CFStringGetTypeID(void);
extern CFStringRef CFStringCreateWithCString(CFAllocatorRef allocator, const char *str, CFStringEncoding encoding);
extern CFStringRef CFStringCreateWithBytes(CFAllocatorRef allocator, const UInt8 *bytes, CFIndex length, CFStringEncoding encoding, Boolean external);
extern CFStringRef CFStringCreateWithCharacters(CFAllocatorRef allocator, const UniChar *chars, CFIndex count);
extern CFStringRef CFStringCreateWithFormat(CFAllocatorRef allocator, CFDictionaryRef options, CFStringRef format, ...);
extern CFStringRef CFStringCreateCopy(CFAllocatorRef allocator, CFStringRef str);
extern CFStringRef CFStringCreateWithSubstring(CFAllocatorRef allocator, CFStringRef str, CFRange range);
extern CFIndex CFStringGetLength(CFStringRef str);
extern CFIndex CFStringGetMaximumSizeForEncoding(CFIndex length, CFStringEncoding encoding);
extern Boolean CFStringGetCString(CFStringRef str, char *buffer, CFIndex capacity, CFStringEncoding encoding);
extern const char *CFStringGetCStringPtr(CFStringRef str, CFStringEncoding encoding);
extern CFIndex CFStringGetBytes(CFStringRef str, CFRange range, CFStringEncoding encoding, UInt8 lossByte, Boolean external, UInt8 *buffer, CFIndex capacity, CFIndex *used);
extern UniChar CFStringGetCharacterAtIndex(CFStringRef str, CFIndex index);
extern void CFStringGetCharacters(CFStringRef str, CFRange range, UniChar *buffer);
extern const UniChar *CFStringGetCharactersPtr(CFStringRef str);
extern CFComparisonResult CFStringCompare(CFStringRef lhs, CFStringRef rhs, CFStringCompareFlags flags);
extern CFRange CFStringFind(CFStringRef str, CFStringRef substring, CFStringCompareFlags flags);
extern Boolean CFStringHasPrefix(CFStringRef str, CFStringRef prefix);
extern Boolean CFStringHasSuffix(CFStringRef str, CFStringRef suffix);
extern CFMutableStringRef CFStringCreateMutable(CFAllocatorRef allocator, CFIndex maxLength);
extern CFMutableStringRef CFStringCreateMutableCopy(CFAllocatorRef allocator, CFIndex maxLength, CFStringRef str);
extern void CFStringAppend(CFMutableStringRef str, CFStringRef suffix);
extern void CFStringAppendCString(CFMutableStringRef str, const char *suffix, CFStringEncoding encoding);

extern CFTypeID CFDataGetTypeID(void);
extern CFDataRef CFDataCreate(CFAllocatorRef allocator, const UInt8 *bytes, CFIndex length);
extern CFDataRef CFDataCreateCopy(CFAllocatorRef allocator, CFDataRef data);
extern CFDataRef CFDataCreateWithBytesNoCopy(CFAllocatorRef allocator, const UInt8 *bytes, CFIndex length, CFAllocatorRef deallocator);
extern CFIndex CFDataGetLength(CFDataRef data);
extern const UInt8 *CFDataGetBytePtr(CFDataRef data);
extern void CFDataGetBytes(CFDataRef data, CFRange range, UInt8 *buffer);
extern CFMutableDataRef CFDataCreateMutable(CFAllocatorRef allocator, CFIndex capacity);
extern CFMutableDataRef CFDataCreateMutableCopy(CFAllocatorRef allocator, CFIndex capacity, CFDataRef data);
extern UInt8 *CFDataGetMutableBytePtr(CFMutableDataRef data);
extern void CFDataSetLength(CFMutableDataRef data, CFIndex length);
extern void CFDataAppendBytes(CFMutableDataRef data, const UInt8 *bytes, CFIndex length);

/* Collection callbacks are structs, not pointers to framework objects. */
typedef const void *(*CFArrayRetainCallBack)(CFAllocatorRef, const void *);
typedef void (*CFArrayReleaseCallBack)(CFAllocatorRef, const void *);
typedef CFStringRef (*CFArrayCopyDescriptionCallBack)(const void *);
typedef Boolean (*CFArrayEqualCallBack)(const void *, const void *);
typedef void (*CFArrayApplierFunction)(const void *, void *);
typedef struct {
    CFIndex version;
    CFArrayRetainCallBack retain;
    CFArrayReleaseCallBack release;
    CFArrayCopyDescriptionCallBack copyDescription;
    CFArrayEqualCallBack equal;
} CFArrayCallBacks;

extern const CFArrayCallBacks kCFTypeArrayCallBacks;
extern CFTypeID CFArrayGetTypeID(void);
extern CFArrayRef CFArrayCreate(CFAllocatorRef allocator, const void **values, CFIndex count, const CFArrayCallBacks *callbacks);
extern CFArrayRef CFArrayCreateCopy(CFAllocatorRef allocator, CFArrayRef array);
extern CFIndex CFArrayGetCount(CFArrayRef array);
extern const void *CFArrayGetValueAtIndex(CFArrayRef array, CFIndex index);
extern void CFArrayGetValues(CFArrayRef array, CFRange range, const void **values);
extern Boolean CFArrayContainsValue(CFArrayRef array, CFRange range, const void *value);
extern void CFArrayApplyFunction(CFArrayRef array, CFRange range, CFArrayApplierFunction apply, void *context);
extern CFMutableArrayRef CFArrayCreateMutable(CFAllocatorRef allocator, CFIndex capacity, const CFArrayCallBacks *callbacks);
extern CFMutableArrayRef CFArrayCreateMutableCopy(CFAllocatorRef allocator, CFIndex capacity, CFArrayRef array);
extern void CFArrayAppendValue(CFMutableArrayRef array, const void *value);
extern void CFArraySetValueAtIndex(CFMutableArrayRef array, CFIndex index, const void *value);
extern void CFArrayRemoveValueAtIndex(CFMutableArrayRef array, CFIndex index);
extern void CFArrayRemoveAllValues(CFMutableArrayRef array);

typedef const void *(*CFDictionaryRetainCallBack)(CFAllocatorRef, const void *);
typedef void (*CFDictionaryReleaseCallBack)(CFAllocatorRef, const void *);
typedef CFStringRef (*CFDictionaryCopyDescriptionCallBack)(const void *);
typedef Boolean (*CFDictionaryEqualCallBack)(const void *, const void *);
typedef CFHashCode (*CFDictionaryHashCallBack)(const void *);
typedef void (*CFDictionaryApplierFunction)(const void *, const void *, void *);
typedef struct {
    CFIndex version;
    CFDictionaryRetainCallBack retain;
    CFDictionaryReleaseCallBack release;
    CFDictionaryCopyDescriptionCallBack copyDescription;
    CFDictionaryEqualCallBack equal;
    CFDictionaryHashCallBack hash;
} CFDictionaryKeyCallBacks;
typedef struct {
    CFIndex version;
    CFDictionaryRetainCallBack retain;
    CFDictionaryReleaseCallBack release;
    CFDictionaryCopyDescriptionCallBack copyDescription;
    CFDictionaryEqualCallBack equal;
} CFDictionaryValueCallBacks;

extern const CFDictionaryKeyCallBacks kCFTypeDictionaryKeyCallBacks;
extern const CFDictionaryKeyCallBacks kCFCopyStringDictionaryKeyCallBacks;
extern const CFDictionaryValueCallBacks kCFTypeDictionaryValueCallBacks;
extern CFTypeID CFDictionaryGetTypeID(void);
extern CFDictionaryRef CFDictionaryCreate(CFAllocatorRef allocator, const void **keys, const void **values, CFIndex count, const CFDictionaryKeyCallBacks *keyCallbacks, const CFDictionaryValueCallBacks *valueCallbacks);
extern CFDictionaryRef CFDictionaryCreateCopy(CFAllocatorRef allocator, CFDictionaryRef dict);
extern CFIndex CFDictionaryGetCount(CFDictionaryRef dict);
extern Boolean CFDictionaryContainsKey(CFDictionaryRef dict, const void *key);
extern const void *CFDictionaryGetValue(CFDictionaryRef dict, const void *key);
extern Boolean CFDictionaryGetValueIfPresent(CFDictionaryRef dict, const void *key, const void **value);
extern void CFDictionaryGetKeysAndValues(CFDictionaryRef dict, const void **keys, const void **values);
extern void CFDictionaryApplyFunction(CFDictionaryRef dict, CFDictionaryApplierFunction apply, void *context);
extern CFMutableDictionaryRef CFDictionaryCreateMutable(CFAllocatorRef allocator, CFIndex capacity, const CFDictionaryKeyCallBacks *keyCallbacks, const CFDictionaryValueCallBacks *valueCallbacks);
extern CFMutableDictionaryRef CFDictionaryCreateMutableCopy(CFAllocatorRef allocator, CFIndex capacity, CFDictionaryRef dict);
extern void CFDictionaryAddValue(CFMutableDictionaryRef dict, const void *key, const void *value);
extern void CFDictionarySetValue(CFMutableDictionaryRef dict, const void *key, const void *value);
extern void CFDictionaryRemoveValue(CFMutableDictionaryRef dict, const void *key);
extern void CFDictionaryRemoveAllValues(CFMutableDictionaryRef dict);

/* Run loops, version-zero sources and timers. */
typedef struct __CFRunLoop *CFRunLoopRef;
typedef struct __CFRunLoopSource *CFRunLoopSourceRef;
typedef struct __CFRunLoopTimer *CFRunLoopTimerRef;
typedef CFStringRef CFRunLoopMode;
typedef SInt32 CFRunLoopRunResult;
enum {
    kCFRunLoopRunFinished = 1, kCFRunLoopRunStopped = 2,
    kCFRunLoopRunTimedOut = 3, kCFRunLoopRunHandledSource = 4
};
extern const CFRunLoopMode kCFRunLoopDefaultMode;
extern const CFRunLoopMode kCFRunLoopCommonModes;
extern CFTypeID CFRunLoopGetTypeID(void);
extern CFRunLoopRef CFRunLoopGetCurrent(void);
extern CFRunLoopRef CFRunLoopGetMain(void);
extern CFRunLoopMode CFRunLoopCopyCurrentMode(CFRunLoopRef loop);
extern void CFRunLoopRun(void);
extern CFRunLoopRunResult CFRunLoopRunInMode(CFRunLoopMode mode, CFTimeInterval seconds, Boolean returnAfterSourceHandled);
extern void CFRunLoopStop(CFRunLoopRef loop);
extern void CFRunLoopWakeUp(CFRunLoopRef loop);
extern Boolean CFRunLoopIsWaiting(CFRunLoopRef loop);

typedef struct {
    CFIndex version;
    void *info;
    const void *(*retain)(const void *);
    void (*release)(const void *);
    CFStringRef (*copyDescription)(const void *);
    Boolean (*equal)(const void *, const void *);
    CFHashCode (*hash)(const void *);
    void (*schedule)(void *, CFRunLoopRef, CFRunLoopMode);
    void (*cancel)(void *, CFRunLoopRef, CFRunLoopMode);
    void (*perform)(void *);
} CFRunLoopSourceContext;
extern CFRunLoopSourceRef CFRunLoopSourceCreate(CFAllocatorRef allocator, CFIndex order, CFRunLoopSourceContext *context);
extern void CFRunLoopSourceSignal(CFRunLoopSourceRef source);
extern void CFRunLoopSourceInvalidate(CFRunLoopSourceRef source);
extern Boolean CFRunLoopSourceIsValid(CFRunLoopSourceRef source);
extern void CFRunLoopAddSource(CFRunLoopRef loop, CFRunLoopSourceRef source, CFRunLoopMode mode);
extern void CFRunLoopRemoveSource(CFRunLoopRef loop, CFRunLoopSourceRef source, CFRunLoopMode mode);
extern Boolean CFRunLoopContainsSource(CFRunLoopRef loop, CFRunLoopSourceRef source, CFRunLoopMode mode);

typedef struct {
    CFIndex version;
    void *info;
    const void *(*retain)(const void *);
    void (*release)(const void *);
    CFStringRef (*copyDescription)(const void *);
} CFRunLoopTimerContext;
typedef void (*CFRunLoopTimerCallBack)(CFRunLoopTimerRef, void *);
extern CFRunLoopTimerRef CFRunLoopTimerCreate(CFAllocatorRef allocator, CFAbsoluteTime fireDate, CFTimeInterval interval, CFOptionFlags flags, CFIndex order, CFRunLoopTimerCallBack callback, CFRunLoopTimerContext *context);
extern void CFRunLoopTimerInvalidate(CFRunLoopTimerRef timer);
extern Boolean CFRunLoopTimerIsValid(CFRunLoopTimerRef timer);
extern void CFRunLoopTimerSetNextFireDate(CFRunLoopTimerRef timer, CFAbsoluteTime fireDate);
extern void CFRunLoopAddTimer(CFRunLoopRef loop, CFRunLoopTimerRef timer, CFRunLoopMode mode);
extern void CFRunLoopRemoveTimer(CFRunLoopRef loop, CFRunLoopTimerRef timer, CFRunLoopMode mode);

#ifdef __cplusplus
}
#endif
