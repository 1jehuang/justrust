#pragma once

/* Small macOS LP64 Objective-C interface, not a general Foundation SDK.
 * Use the runtime ABI and root class declarations supplied by Zig. */
#include <CoreFoundation/CoreFoundation.h>
#ifdef __OBJC__
#include <objc/NSObject.h>
#include <objc/NSObjCRuntime.h>
#include <objc/runtime.h>

@class NSString, NSArray, NSDictionary, NSError, NSData, NSURL;
typedef double NSTimeInterval;
typedef NSUInteger NSStringEncoding;
enum { NSASCIIStringEncoding = 1, NSUTF8StringEncoding = 4 };

typedef struct _NSRange { NSUInteger location, length; } NSRange;
static inline NSRange NSMakeRange(NSUInteger location, NSUInteger length) {
    NSRange range = {location, length};
    return range;
}

@interface NSString : NSObject
+ (instancetype)stringWithUTF8String:(const char *)text;
+ (instancetype)stringWithFormat:(NSString *)format, ...;
- (instancetype)initWithUTF8String:(const char *)text;
- (instancetype)initWithBytes:(const void *)bytes length:(NSUInteger)len encoding:(NSStringEncoding)encoding;
- (BOOL)isEqualToString:(NSString *)other;
- (BOOL)hasPrefix:(NSString *)prefix;
- (BOOL)hasSuffix:(NSString *)suffix;
- (NSString *)stringByAppendingString:(NSString *)other;
- (NSData *)dataUsingEncoding:(NSStringEncoding)encoding;
@property(readonly) NSUInteger length;
@property(readonly) const char *UTF8String;
@end

@interface NSNumber : NSObject
+ (NSNumber *)numberWithBool:(BOOL)value;
+ (NSNumber *)numberWithInt:(int)value;
+ (NSNumber *)numberWithInteger:(NSInteger)value;
+ (NSNumber *)numberWithUnsignedInteger:(NSUInteger)value;
+ (NSNumber *)numberWithDouble:(double)value;
@property(readonly) NSInteger integerValue;
@property(readonly) double doubleValue;
@property(readonly) int intValue;
@property(readonly) BOOL boolValue;
@end

@interface NSArray<__covariant ObjectType> : NSObject
+ (instancetype)arrayWithObjects:(const ObjectType [])values count:(NSUInteger)count;
- (ObjectType)objectAtIndex:(NSUInteger)index;
- (ObjectType)objectAtIndexedSubscript:(NSUInteger)index;
@property(readonly) NSUInteger count;
@property(readonly) ObjectType firstObject;
@property(readonly) ObjectType lastObject;
@end

@interface NSDictionary<__covariant KeyType, __covariant ObjectType> : NSObject
+ (instancetype)dictionaryWithObjects:(const ObjectType [])values forKeys:(const KeyType [])keys count:(NSUInteger)count;
- (ObjectType)objectForKey:(KeyType)key;
- (ObjectType)objectForKeyedSubscript:(KeyType)key;
@property(readonly) NSUInteger count;
@end

@interface NSData : NSObject
+ (instancetype)dataWithBytes:(const void *)bytes length:(NSUInteger)length;
@property(readonly) const void *bytes;
@property(readonly) NSUInteger length;
@end

@interface NSDate : NSObject
+ (instancetype)date;
@property(readonly) NSTimeInterval timeIntervalSince1970;
@end

@interface NSURL : NSObject
+ (instancetype)fileURLWithPath:(NSString *)path;
+ (instancetype)URLWithString:(NSString *)url;
@property(readonly) NSString *path;
@property(readonly) NSString *absoluteString;
@end

@interface NSError : NSObject
@property(readonly) NSString *localizedDescription;
@property(readonly) NSString *domain;
@property(readonly) NSInteger code;
@end

@interface NSProcessInfo : NSObject
+ (NSProcessInfo *)processInfo;
@property(readonly) NSString *operatingSystemVersionString;
@property(readonly) NSString *processName;
@property(readonly) NSUInteger processorCount;
@end

#ifdef __cplusplus
extern "C" {
#endif
extern void NSLog(NSString *format, ...);
extern NSString *NSHomeDirectory(void);
extern NSString *NSTemporaryDirectory(void);
extern Class NSClassFromString(NSString *name);
extern NSString *NSStringFromClass(Class cls);
extern SEL NSSelectorFromString(NSString *name);
extern NSString *NSStringFromSelector(SEL selector);
#ifdef __cplusplus
}
#endif
#endif
