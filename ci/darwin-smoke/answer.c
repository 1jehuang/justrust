#if !defined(__APPLE__) || !defined(__MACH__) || !EXPECTED_CPU
#error Expected the requested Darwin CPU, not the build host
#endif

#if defined(__aarch64__) && (!defined(__ARM_NEON) || !defined(__ARM_FEATURE_AES) || !defined(__ARM_FEATURE_SHA2))
#error Expected the Apple Silicon C baseline, not generic Armv8
#endif

int answer(void) { return 42; }

#ifdef CHECK_FRAMEWORK_HEADERS
#include <AudioUnit/AudioUnit.h>
#include <CoreAudio/CoreAudio.h>
#include <CoreFoundation/CoreFoundation.h>
#include <CoreGraphics/CGGeometry.h>
#include <IOKit/IOKitLib.h>
#include <Security/SecRandom.h>
#include <SystemConfiguration/SystemConfiguration.h>
#include <stddef.h>

_Static_assert(sizeof(AudioObjectPropertyAddress) == 12, "AudioObjectPropertyAddress");
_Static_assert(sizeof(AudioStreamBasicDescription) == 40, "AudioStreamBasicDescription");
_Static_assert(sizeof(AudioStreamRangedDescription) == 56, "AudioStreamRangedDescription");
_Static_assert(sizeof(AudioBuffer) == 16 && offsetof(AudioBufferList, mBuffers) == 8, "AudioBufferList");
_Static_assert(sizeof(AudioTimeStamp) == 64 && offsetof(AudioTimeStamp, mFlags) == 56, "AudioTimeStamp");
_Static_assert(sizeof(AudioComponentDescription) == 20, "AudioComponentDescription");
_Static_assert(sizeof(AURenderCallbackStruct) == 16, "AURenderCallbackStruct");

static OSStatus render_silence(void *context, AudioUnitRenderActionFlags *flags,
                               const AudioTimeStamp *time, UInt32 bus, UInt32 frames,
                               AudioBufferList *buffers) {
    *flags |= kAudioUnitRenderAction_OutputIsSilence;
    return context == buffers && time->mSampleTime == 0 && bus == 0 && frames == 1 ? 0 : -1;
}

static int audio_headers(void) {
    // Keep both typed imports live in release builds without calling into audio hardware.
    OSStatus (*volatile get_data)(AudioObjectID, const AudioObjectPropertyAddress *, UInt32,
                                  const void *, UInt32 *, void *) = AudioObjectGetPropertyData;
    OSStatus (*volatile render)(AudioUnit, AudioUnitRenderActionFlags *, const AudioTimeStamp *,
                                UInt32, UInt32, AudioBufferList *) = AudioUnitRender;
    AudioUnitRenderActionFlags flags = 0;
    AudioTimeStamp time = {0};
    AudioBufferList buffers = {0};
    volatile AURenderCallbackStruct callback = {render_silence, &buffers};
    return get_data && render &&
           callback.inputProc(callback.inputProcRefCon, &flags, &time, 0, 1, &buffers) == 0 &&
           flags == (1u << 4);
}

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
           SCNetworkReachabilityGetTypeID() != 0 && audio_headers();
}
#endif
