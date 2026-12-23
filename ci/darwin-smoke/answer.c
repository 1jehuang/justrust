#if !defined(__APPLE__) || !defined(__MACH__) || !EXPECTED_CPU
#error Expected the requested Darwin CPU, not the build host
#endif

#if defined(__aarch64__) && (!defined(__ARM_NEON) || !defined(__ARM_FEATURE_AES) || !defined(__ARM_FEATURE_SHA2))
#error Expected the Apple Silicon C baseline, not generic Armv8
#endif

int answer(void) { return 42; }

#ifdef CHECK_FRAMEWORK_HEADERS
#include <CoreFoundation/CoreFoundation.h>
#include <CoreGraphics/CGGeometry.h>
#include <IOKit/IOKitLib.h>
#include <Security/SecRandom.h>
#include <SystemConfiguration/SystemConfiguration.h>

static const CFStringRef literal = CFSTR("text");

int framework_headers(void) {
    CFStringRef string = CFStringCreateWithCString(kCFAllocatorDefault, "hello", kCFStringEncodingUTF8);
    if (!string)
        return 0;
    CFIndex length = CFStringGetLength(string);
    CFRelease(string);

    // Construct a matching dictionary without looking up any services.
    CFMutableDictionaryRef matching = IOServiceMatching("IOService");
    if (!matching)
        return 0;
    CFRelease(matching);

    unsigned char bytes[16];
    return length == 5 && CFStringGetLength(literal) == 4 &&
           CFAbsoluteTimeGetCurrent() > 0.0 &&
           SecRandomCopyBytes(kSecRandomDefault, sizeof bytes, bytes) == 0 &&
           CGRectContainsPoint(CGRectMake(1, 2, 3, 4), CGPointMake(2, 3)) &&
           SCNetworkReachabilityGetTypeID() != 0;
}
#endif
