#pragma once

/* macOS Audio Components and Audio Units. See NOTICE for ABI references. */
#include <CoreAudio/CoreAudio.h>

#ifdef __cplusplus
extern "C" {
#endif

typedef struct OpaqueAudioComponent *AudioComponent;
typedef struct OpaqueAudioComponentInstance *AudioComponentInstance;
typedef AudioComponentInstance AudioUnit;
typedef UInt32 AudioUnitPropertyID;
typedef UInt32 AudioUnitScope;
typedef UInt32 AudioUnitElement;
typedef UInt32 AudioUnitRenderActionFlags;

typedef struct AudioComponentDescription {
    OSType componentType, componentSubType, componentManufacturer;
    UInt32 componentFlags, componentFlagsMask;
} AudioComponentDescription;

typedef OSStatus (*AURenderCallback)(void *, AudioUnitRenderActionFlags *, const AudioTimeStamp *, UInt32, UInt32, AudioBufferList *);
typedef struct AURenderCallbackStruct {
    AURenderCallback inputProc;
    void *inputProcRefCon;
} AURenderCallbackStruct;

enum {
    kAudioUnitManufacturer_Apple = 0x6170706c,
    kAudioUnitProperty_SampleRate = 2,
    kAudioUnitProperty_StreamFormat = 8,
    kAudioUnitProperty_SetRenderCallback = 23,
    kAudioOutputUnitProperty_CurrentDevice = 2000,
    kAudioOutputUnitProperty_EnableIO = 2003,
    kAudioOutputUnitProperty_SetInputCallback = 2005,
    kAudioUnitRenderAction_PreRender = 1 << 2,
    kAudioUnitRenderAction_PostRender = 1 << 3,
    kAudioUnitRenderAction_OutputIsSilence = 1 << 4,
    kAudioOfflineUnitRenderAction_Preflight = 1 << 5,
    kAudioOfflineUnitRenderAction_Render = 1 << 6,
    kAudioOfflineUnitRenderAction_Complete = 1 << 7,
    kAudioUnitRenderAction_PostRenderError = 1 << 8,
    kAudioUnitRenderAction_DoNotCheckRenderArgs = 1 << 9
};

extern AudioComponent AudioComponentFindNext(AudioComponent, const AudioComponentDescription *);
extern OSStatus AudioComponentInstanceNew(AudioComponent, AudioComponentInstance *);
extern OSStatus AudioComponentInstanceDispose(AudioComponentInstance);
extern OSStatus AudioOutputUnitStart(AudioUnit);
extern OSStatus AudioOutputUnitStop(AudioUnit);
extern OSStatus AudioUnitInitialize(AudioUnit);
extern OSStatus AudioUnitUninitialize(AudioUnit);
extern OSStatus AudioUnitGetProperty(AudioUnit, AudioUnitPropertyID, AudioUnitScope, AudioUnitElement, void *, UInt32 *);
extern OSStatus AudioUnitSetProperty(AudioUnit, AudioUnitPropertyID, AudioUnitScope, AudioUnitElement, const void *, UInt32);
extern OSStatus AudioUnitRender(AudioUnit, AudioUnitRenderActionFlags *, const AudioTimeStamp *, UInt32, UInt32, AudioBufferList *);

#ifdef __cplusplus
}
#endif
