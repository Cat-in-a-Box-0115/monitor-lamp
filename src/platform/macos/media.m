#import <AppKit/AppKit.h>
#import <CoreServices/CoreServices.h>
#import <ImageIO/ImageIO.h>
#include <math.h>

// Terms come from Music.sdef and Spotify.sdef, the apps' AppleScript dictionaries.
enum { Music, Spotify };
enum { Idle = 1, TrackChanged = 2, SeekUnavailable = 3 };
enum { PlayPause, Next, Previous, Seek };

typedef void (*ReceiveBytes)(void *, const void *, size_t);

static NSString *bundle_id(int player) {
    return player == Music ? @"com.apple.Music" : @"com.spotify.client";
}

int detent_media_pid(int player) {
    @autoreleasepool {
        return [NSRunningApplication runningApplicationsWithBundleIdentifier:bundle_id(player)]
            .firstObject.processIdentifier;
    }
}

static NSAppleEventDescriptor *target(int player, int pid) {
    if (pid <= 0) return nil;
    NSRunningApplication *app = [NSRunningApplication runningApplicationWithProcessIdentifier:pid];
    if (app.terminated || ![app.bundleIdentifier isEqualToString:bundle_id(player)]) return nil;
    return [NSAppleEventDescriptor descriptorWithProcessIdentifier:pid];
}

int detent_media_allow(int player, int pid) {
    @autoreleasepool {
        NSAppleEventDescriptor *app = target(player, pid);
        return app ? AEDeterminePermissionToAutomateTarget(app.aeDesc, kAECoreSuite, kAEGetData, true)
                   : procNotFound;
    }
}

static double now(void) {
    return NSProcessInfo.processInfo.systemUptime;
}

static NSAppleEventDescriptor *specifier(DescType class, NSAppleEventDescriptor *container,
                                         DescType form, NSAppleEventDescriptor *key) {
    NSAppleEventDescriptor *root = container ?: [NSAppleEventDescriptor nullDescriptor];
    AEDesc object;
    OSErr result = CreateObjSpecifier(class, (AEDesc *)root.aeDesc, form, (AEDesc *)key.aeDesc, false, &object);
    return result == noErr ? [[NSAppleEventDescriptor alloc] initWithAEDescNoCopy:&object] : nil;
}

static NSAppleEventDescriptor *property(OSType code, NSAppleEventDescriptor *container) {
    return specifier(cProperty, container, formPropertyID, [NSAppleEventDescriptor descriptorWithTypeCode:code]);
}

static NSAppleEventDescriptor *send_event(NSAppleEventDescriptor *app, AEEventClass suite,
                                           AEEventID code, NSAppleEventDescriptor *object,
                                           NSAppleEventDescriptor *data, double deadline, int *status) {
    NSAppleEventDescriptor *event = [NSAppleEventDescriptor appleEventWithEventClass:suite eventID:code
        targetDescriptor:app returnID:kAutoGenerateReturnID transactionID:kAnyTransactionID];
    if (object) [event setParamDescriptor:object forKeyword:keyDirectObject];
    if (data) [event setParamDescriptor:data forKeyword:keyAEData];
    double remaining = deadline - now();
    // Apple Event timeouts are expressed internally in 60 Hz ticks.
    if (remaining < 1.0 / 60.0) {
        *status = errAETimeout;
        return nil;
    }
    NSError *error = nil;
    NSAppleEventDescriptor *reply = [event sendEventWithOptions:NSAppleEventSendWaitForReply |
        kAENeverInteract | kAEDoNotPromptForUserConsent timeout:remaining error:&error];
    *status = reply ? [reply paramDescriptorForKeyword:keyErrorNumber].int32Value
                    : (int)(error.code ?: errAEEventNotHandled);
    return *status == noErr ? reply : nil;
}

static NSAppleEventDescriptor *get(NSAppleEventDescriptor *app, OSType code,
                                    NSAppleEventDescriptor *container, double deadline, int *status) {
    NSAppleEventDescriptor *object = property(code, container);
    if (!object) {
        *status = memFullErr;
        return nil;
    }
    return [send_event(app, kAECoreSuite, kAEGetData, object, nil, deadline, status)
        paramDescriptorForKeyword:keyDirectObject];
}

static NSArray<NSString *> *identity(NSAppleEventDescriptor *app, int player, double deadline) {
    int status;
    NSAppleEventDescriptor *track = property('pTrk', nil);
    if (!track) return nil;
    NSAppleEventDescriptor *name = get(app, 'pnam', track, deadline, &status);
    if (name.descriptorType == typeType && name.typeCodeValue == 'msng') return nil;
    NSString *title = name.stringValue;
    if (!title.length) return nil;
    NSString *artist = get(app, 'pArt', track, deadline, &status).stringValue ?: @"";
    NSString *identifier = get(app, player == Music ? 'pPIS' : 'ID  ', track, deadline, &status).stringValue;
    return @[identifier ?: @"", title, artist];
}

static NSArray *expected_identity(const void *json, size_t length) {
    return [NSJSONSerialization JSONObjectWithData:[NSData dataWithBytes:json length:length]
        options:0 error:NULL];
}

static NSNumber *number(NSAppleEventDescriptor *value) {
    NSAppleEventDescriptor *real = [value coerceToDescriptorType:typeIEEE64BitFloatingPoint];
    double result = real.doubleValue;
    return real && isfinite(result) && result >= 0 ? @(result) : nil;
}

static bool active_state(OSType state) {
    return state == 'kPSP' || state == 'kPSp' || state == 'kPSF' || state == 'kPSR';
}

int detent_media_read(int player, int pid, ReceiveBytes receive, void *context) {
    @autoreleasepool {
        NSAppleEventDescriptor *app = target(player, pid);
        if (!app) return procNotFound;
        double deadline = now() + 0.6;
        int status;
        OSType state = get(app, 'pPlS', nil, deadline, &status).enumCodeValue;
        if (status != noErr) return status;
        if (state == 'kPSS') return Idle;
        if (!active_state(state)) return errAEEventNotHandled;

        NSArray<NSString *> *before = identity(app, player, deadline);
        NSAppleEventDescriptor *track = property('pTrk', nil);
        if (!before || !track) return errAENoSuchObject;
        if (player == Music) {
            OSType kind = get(app, 'pMdK', track, deadline, &status).enumCodeValue;
            if (kind == 'kVdV' || kind == 'kVdM' || kind == 'kVdT') return Idle;
        }
        NSNumber *duration = number(get(app, 'pDur', track, deadline, &status));
        NSNumber *position = number(get(app, 'pPos', nil, deadline, &status));
        double position_at = now();
        if (![before isEqualToArray:identity(app, player, deadline)]) return TrackChanged;
        NSMutableDictionary *sample = [@{@"identity": before, @"playing": @(state != 'kPSp')} mutableCopy];
        sample[@"duration"] = duration;
        sample[@"position"] = position;
        if (position) {
            double age = now() - position_at;
            if (isfinite(age) && age > 0) sample[@"position_age"] = @(age);
        }
        NSData *json = [NSJSONSerialization dataWithJSONObject:sample options:0 error:NULL];
        if (!json) return errAECoercionFail;
        receive(context, json.bytes, json.length);
        return noErr;
    }
}

int detent_media_command(int player, int pid, const void *identity_json, size_t length,
                          int command, double seconds, double timeout) {
    @autoreleasepool {
        double deadline = now() + timeout;
        NSAppleEventDescriptor *app = target(player, pid);
        if (!app) return procNotFound;
        NSArray *expected = expected_identity(identity_json, length);
        int status;
        OSType state = get(app, 'pPlS', nil, deadline, &status).enumCodeValue;
        if (status != noErr) return status;
        if (!active_state(state) || ![expected isEqualToArray:identity(app, player, deadline)]) {
            return TrackChanged;
        }

        if (command == Seek) {
            NSAppleEventDescriptor *position = property('pPos', nil);
            if (!position) return memFullErr;
            send_event(app, kAECoreSuite, kAESetData, position,
                       [NSAppleEventDescriptor descriptorWithDouble:seconds], deadline, &status);
            if (status == errAEEventNotHandled || status == errAENotModifiable || status == errAEWriteDenied) {
                return SeekUnavailable;
            }
        } else {
            const AEEventID commands[] = {'PlPs', 'Next', 'Prev'};
            if (command < PlayPause || command > Previous) return errAEEventNotHandled;
            send_event(app, player == Music ? 'hook' : 'spfy', commands[command], nil, nil, deadline, &status);
        }
        return status;
    }
}

static NSData *png_thumbnail(NSData *raw) {
    if (raw.length == 0 || raw.length > (8 << 20)) return nil;
    CGImageSourceRef source = CGImageSourceCreateWithData((__bridge CFDataRef)raw, NULL);
    if (!source) return nil;
    NSDictionary *options = @{
        (__bridge NSString *)kCGImageSourceCreateThumbnailFromImageAlways: @YES,
        (__bridge NSString *)kCGImageSourceCreateThumbnailWithTransform: @YES,
        (__bridge NSString *)kCGImageSourceThumbnailMaxPixelSize: @300,
    };
    CGImageRef thumbnail = CGImageSourceCreateThumbnailAtIndex(source, 0, (__bridge CFDictionaryRef)options);
    CFRelease(source);
    if (!thumbnail) return nil;
    NSMutableData *png = [NSMutableData data];
    CGImageDestinationRef output = CGImageDestinationCreateWithData((__bridge CFMutableDataRef)png,
        CFSTR("public.png"), 1, NULL);
    if (output) {
        CGImageDestinationAddImage(output, thumbnail, NULL);
        if (!CGImageDestinationFinalize(output)) png = nil;
        CFRelease(output);
    }
    CGImageRelease(thumbnail);
    return png.length ? png : nil;
}

void detent_media_art(int player, int pid, const void *identity_json, size_t length,
                     ReceiveBytes receive, void *context) {
    @autoreleasepool {
        NSAppleEventDescriptor *app = target(player, pid);
        if (!app) return;
        double deadline = now() + 0.6;
        NSArray *expected = expected_identity(identity_json, length);
        if (![expected isEqualToArray:identity(app, player, deadline)]) return;
        NSAppleEventDescriptor *track = property('pTrk', nil);
        if (!track) return;
        int status;
        NSData *data;
        if (player == Music) {
            NSAppleEventDescriptor *art = specifier('cArt', track, formAbsolutePosition,
                [NSAppleEventDescriptor descriptorWithInt32:1]);
            if (!art) return;
            NSData *raw = get(app, 'pRaw', art, deadline, &status).data;
            if (!raw.length || ![expected isEqualToArray:identity(app, player, deadline)]) return;
            data = png_thumbnail(raw);
        } else {
            NSString *url = get(app, 'aUrl', track, deadline, &status).stringValue;
            if (!url.length || ![expected isEqualToArray:identity(app, player, deadline)]) return;
            data = [url dataUsingEncoding:NSUTF8StringEncoding];
        }
        if (data.length) receive(context, data.bytes, data.length);
    }
}
