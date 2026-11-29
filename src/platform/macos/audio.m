#import <AudioToolbox/AudioHardwareService.h>
#import <CoreAudio/CoreAudio.h>
#import <Foundation/Foundation.h>

static AudioObjectPropertyAddress address(AudioObjectPropertySelector selector, AudioObjectPropertyScope scope) {
    return (AudioObjectPropertyAddress){selector, scope, kAudioObjectPropertyElementMain};
}

static bool read_property(AudioObjectID object, AudioObjectPropertyAddress property, void *value, UInt32 size) {
    UInt32 actual = size;
    return AudioObjectGetPropertyData(object, &property, 0, NULL, &actual, value) == noErr && actual == size;
}

static bool writable(AudioObjectID device, AudioObjectPropertyAddress property) {
    Boolean settable = false;
    return AudioObjectIsPropertySettable(device, &property, &settable) == noErr && settable;
}

static AudioDeviceID default_device(bool input) {
    AudioObjectPropertyAddress property = address(input ? kAudioHardwarePropertyDefaultInputDevice :
                                                          kAudioHardwarePropertyDefaultOutputDevice,
                                                  kAudioObjectPropertyScopeGlobal);
    AudioDeviceID device;
    return read_property(kAudioObjectSystemObject, property, &device, sizeof(device)) ? device : kAudioObjectUnknown;
}

static bool output_volume(AudioDeviceID device, AudioObjectPropertyAddress *property, Float32 *value) {
    const AudioObjectPropertySelector selectors[] = {kAudioHardwareServiceDeviceProperty_VirtualMainVolume,
                                                    kAudioDevicePropertyVolumeScalar};
    for (size_t i = 0; i < sizeof(selectors) / sizeof(*selectors); ++i) {
        *property = address(selectors[i], kAudioDevicePropertyScopeOutput);
        if (writable(device, *property) && read_property(device, *property, value, sizeof(*value))) return true;
    }
    return false;
}

bool detent_output_volume(float *volume, bool *muted) {
    AudioDeviceID device = default_device(false);
    AudioObjectPropertyAddress property;
    if (!output_volume(device, &property, volume)) return false;
    UInt32 mute = 0;
    read_property(device, address(kAudioDevicePropertyMute, kAudioDevicePropertyScopeOutput), &mute, sizeof(mute));
    *muted = mute != 0;
    return true;
}

bool detent_set_output_volume(float value) {
    AudioDeviceID device = default_device(false);
    AudioObjectPropertyAddress property;
    Float32 previous;
    if (!output_volume(device, &property, &previous)) return false;
    return AudioObjectSetPropertyData(device, &property, 0, NULL, sizeof(value), &value) == noErr;
}

char *detent_microphone(bool *muted) {
    @autoreleasepool {
        AudioDeviceID device = default_device(true);
        AudioObjectPropertyAddress mute = address(kAudioDevicePropertyMute, kAudioDevicePropertyScopeInput);
        UInt32 value;
        CFStringRef uid = NULL;
        if (!writable(device, mute) || !read_property(device, mute, &value, sizeof(value)) ||
            !read_property(device, address(kAudioDevicePropertyDeviceUID, kAudioObjectPropertyScopeGlobal), &uid, sizeof(uid)) ||
            !uid) return NULL;
        NSString *name = CFBridgingRelease(uid);
        *muted = value != 0;
        return name.UTF8String ? strdup(name.UTF8String) : NULL;
    }
}

bool detent_set_mic_mute(const char *endpoint, bool muted) {
    @autoreleasepool {
        AudioDeviceID device = default_device(true);
        CFStringRef uid = NULL;
        if (!read_property(device, address(kAudioDevicePropertyDeviceUID, kAudioObjectPropertyScopeGlobal), &uid, sizeof(uid)) ||
            !uid) return false;
        NSString *name = CFBridgingRelease(uid);
        if (![name isEqualToString:@(endpoint)] || device != default_device(true)) return false;
        AudioObjectPropertyAddress property = address(kAudioDevicePropertyMute, kAudioDevicePropertyScopeInput);
        UInt32 value = muted;
        return AudioObjectSetPropertyData(device, &property, 0, NULL, sizeof(value), &value) == noErr;
    }
}
