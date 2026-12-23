#pragma once

/* LP64 Core Audio device and stream interfaces for macOS. These are ABI
 * declarations, not an implementation. See NOTICE for interface references. */
#include <CoreFoundation/CoreFoundation.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef SInt32 pid_t;
typedef float Float32;
typedef double Float64;
typedef UInt32 FourCharCode;
typedef FourCharCode OSType;
typedef UInt32 AudioFormatID;
typedef UInt32 AudioFormatFlags;
typedef UInt32 AudioTimeStampFlags;
typedef UInt32 SMPTETimeType;
typedef UInt32 SMPTETimeFlags;

typedef struct AudioValueRange {
    Float64 mMinimum, mMaximum;
} AudioValueRange;

typedef struct AudioBuffer {
    UInt32 mNumberChannels, mDataByteSize;
    void *mData;
} AudioBuffer;

typedef struct AudioBufferList {
    UInt32 mNumberBuffers;
    AudioBuffer mBuffers[1];
} AudioBufferList;

typedef struct AudioStreamBasicDescription {
    Float64 mSampleRate;
    AudioFormatID mFormatID;
    AudioFormatFlags mFormatFlags;
    UInt32 mBytesPerPacket, mFramesPerPacket, mBytesPerFrame;
    UInt32 mChannelsPerFrame, mBitsPerChannel, mReserved;
} AudioStreamBasicDescription;

typedef struct AudioStreamRangedDescription {
    AudioStreamBasicDescription mFormat;
    AudioValueRange mSampleRateRange;
} AudioStreamRangedDescription;

typedef struct SMPTETime {
    SInt16 mSubframes, mSubframeDivisor;
    UInt32 mCounter;
    SMPTETimeType mType;
    SMPTETimeFlags mFlags;
    SInt16 mHours, mMinutes, mSeconds, mFrames;
} SMPTETime;

typedef struct AudioTimeStamp {
    Float64 mSampleTime;
    UInt64 mHostTime;
    Float64 mRateScalar;
    UInt64 mWordClockTime;
    SMPTETime mSMPTETime;
    AudioTimeStampFlags mFlags;
    UInt32 mReserved;
} AudioTimeStamp;

typedef UInt32 AudioObjectID;
typedef AudioObjectID AudioDeviceID;
typedef UInt32 AudioObjectPropertySelector;
typedef UInt32 AudioObjectPropertyScope;
typedef UInt32 AudioObjectPropertyElement;
typedef struct AudioObjectPropertyAddress {
    AudioObjectPropertySelector mSelector;
    AudioObjectPropertyScope mScope;
    AudioObjectPropertyElement mElement;
} AudioObjectPropertyAddress;

enum {
    kAudioFormatLinearPCM = 0x6c70636d,
    kAudioFormatFlagIsFloat = 1 << 0,
    kAudioFormatFlagIsPacked = 1 << 3,
    kAudioHardwareNoError = 0,
    kAudioObjectSystemObject = 1,
    kAudioObjectPropertyScopeGlobal = 0x676c6f62,
    kAudioObjectPropertyScopeInput = 0x696e7074,
    kAudioObjectPropertyScopeOutput = 0x6f757470,
    kAudioObjectPropertyElementMain = 0,
    kAudioObjectPropertyElementMaster = kAudioObjectPropertyElementMain,
    kAudioObjectPropertyElementWildcard = 0xffffffffU,
    kAudioObjectPropertyName = 0x6c6e616d,
    kAudioHardwarePropertyDevices = 0x64657623,
    kAudioHardwarePropertyDefaultInputDevice = 0x64496e20,
    kAudioHardwarePropertyDefaultOutputDevice = 0x644f7574,
    kAudioDevicePropertyScopeOutput = kAudioObjectPropertyScopeOutput,
    kAudioDevicePropertyDeviceNameCFString = kAudioObjectPropertyName,
    kAudioDevicePropertyDeviceIsAlive = 0x6c69766e,
    kAudioDevicePropertyNominalSampleRate = 0x6e737274,
    kAudioDevicePropertyAvailableNominalSampleRates = 0x6e737223,
    kAudioDevicePropertyHogMode = 0x6f696e6b,
    kAudioDevicePropertyBufferFrameSize = 0x6673697a,
    kAudioDevicePropertyBufferFrameSizeRange = 0x66737a23,
    kAudioDevicePropertyStreamConfiguration = 0x736c6179,
    kAudioDevicePropertyStreamFormat = 0x73666d74,
    kAudioStreamPropertyPhysicalFormat = 0x70667420,
    kAudioStreamPropertyAvailablePhysicalFormats = 0x70667461
};

typedef OSStatus (*AudioObjectPropertyListenerProc)(AudioObjectID, UInt32, const AudioObjectPropertyAddress *, void *);
extern OSStatus AudioObjectGetPropertyDataSize(AudioObjectID, const AudioObjectPropertyAddress *, UInt32, const void *, UInt32 *);
extern OSStatus AudioObjectGetPropertyData(AudioObjectID, const AudioObjectPropertyAddress *, UInt32, const void *, UInt32 *, void *);
extern OSStatus AudioObjectSetPropertyData(AudioObjectID, const AudioObjectPropertyAddress *, UInt32, const void *, UInt32, const void *);
extern OSStatus AudioObjectAddPropertyListener(AudioObjectID, const AudioObjectPropertyAddress *, AudioObjectPropertyListenerProc, void *);
extern OSStatus AudioObjectRemovePropertyListener(AudioObjectID, const AudioObjectPropertyAddress *, AudioObjectPropertyListenerProc, void *);
extern UInt64 AudioGetCurrentHostTime(void);
extern UInt64 AudioConvertHostTimeToNanos(UInt64);

#ifdef __cplusplus
}
#endif
