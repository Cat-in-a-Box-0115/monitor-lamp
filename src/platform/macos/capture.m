#import <CoreGraphics/CoreGraphics.h>
#import <CoreMedia/CoreMedia.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>

enum { DetentWidth = 160, DetentHeight = 90 };

API_AVAILABLE(macos(12.3))
@interface DetentCapture : NSObject <SCStreamOutput, SCStreamDelegate>
@property(nonatomic, strong) SCStream *stream;
@property(nonatomic, strong) NSData *frame;
@property(nonatomic, copy) NSString *error;
@end

@implementation DetentCapture
- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    @synchronized (self) { self.error = error.localizedDescription; }
}

- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sample ofType:(SCStreamOutputType)type {
    if (type != SCStreamOutputTypeScreen || !CMSampleBufferIsValid(sample)) return;
    NSArray *attachments = (__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(sample, false);
    NSNumber *status = attachments.firstObject[SCStreamFrameInfoStatus];
    if (!status || status.integerValue != SCFrameStatusComplete) return;
    CVPixelBufferRef pixels = CMSampleBufferGetImageBuffer(sample);
    if (!pixels || CVPixelBufferGetWidth(pixels) != DetentWidth || CVPixelBufferGetHeight(pixels) != DetentHeight ||
        CVPixelBufferGetPixelFormatType(pixels) != kCVPixelFormatType_32BGRA ||
        CVPixelBufferLockBaseAddress(pixels, kCVPixelBufferLock_ReadOnly) != kCVReturnSuccess) return;

    NSMutableData *frame = [NSMutableData dataWithLength:DetentWidth * DetentHeight * 4];
    const uint8_t *base = CVPixelBufferGetBaseAddress(pixels);
    size_t stride = CVPixelBufferGetBytesPerRow(pixels);
    if (base && stride >= DetentWidth * 4) {
        for (size_t row = 0; row < DetentHeight; ++row) {
            memcpy((uint8_t *)frame.mutableBytes + row * DetentWidth * 4, base + row * stride, DetentWidth * 4);
        }
        @synchronized (self) { self.frame = frame; }
    }
    CVPixelBufferUnlockBaseAddress(pixels, kCVPixelBufferLock_ReadOnly);
}
@end

static bool wait_capture(dispatch_semaphore_t ready) {
    return dispatch_semaphore_wait(ready, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC)) == 0;
}

int detent_capture_permission(void) {
    if (@available(macOS 12.3, *)) {
        return CGPreflightScreenCaptureAccess() || CGRequestScreenCaptureAccess() ? 1 : 0;
    }
    return -1;
}

void *detent_capture_open(char **failure) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            dispatch_semaphore_t listed = dispatch_semaphore_create(0);
            __block SCDisplay *display = nil;
            __block NSError *listError = nil;
            CGDirectDisplayID main = CGMainDisplayID();
            [SCShareableContent getShareableContentExcludingDesktopWindows:NO onScreenWindowsOnly:YES
                                                       completionHandler:^(SCShareableContent *content, NSError *error) {
                listError = error;
                for (SCDisplay *candidate in content.displays) {
                    if (candidate.displayID == main) { display = candidate; break; }
                }
                dispatch_semaphore_signal(listed);
            }];
            if (!wait_capture(listed)) {
                *failure = strdup("Timed out looking for the main display.");
                return NULL;
            }
            if (!display) {
                *failure = strdup(listError.localizedDescription.UTF8String ?: "Couldn’t find the main display.");
                return NULL;
            }

            SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:display excludingWindows:@[]];
            SCStreamConfiguration *config = [SCStreamConfiguration new];
            config.width = DetentWidth;
            config.height = DetentHeight;
            config.minimumFrameInterval = CMTimeMake(1, 30);
            config.pixelFormat = kCVPixelFormatType_32BGRA;
            config.showsCursor = NO;
            config.queueDepth = 3;
            DetentCapture *capture = [DetentCapture new];
            capture.stream = [[SCStream alloc] initWithFilter:filter configuration:config delegate:capture];
            NSError *error = nil;
            dispatch_queue_t queue = dispatch_queue_create("detent.capture", DISPATCH_QUEUE_SERIAL);
            if (![capture.stream addStreamOutput:capture type:SCStreamOutputTypeScreen sampleHandlerQueue:queue error:&error]) {
                *failure = strdup(error.localizedDescription.UTF8String ?: "Screen capture could not be configured.");
                return NULL;
            }
            dispatch_semaphore_t started = dispatch_semaphore_create(0);
            __block NSError *startError = nil;
            [capture.stream startCaptureWithCompletionHandler:^(NSError *error) {
                startError = error;
                dispatch_semaphore_signal(started);
            }];
            if (!wait_capture(started)) {
                *failure = strdup("Timed out starting screen capture.");
            } else if (startError) {
                *failure = strdup(startError.localizedDescription.UTF8String ?: "Screen capture failed to start.");
            } else {
                return (__bridge_retained void *)capture;
            }
            [capture.stream removeStreamOutput:capture type:SCStreamOutputTypeScreen error:NULL];
            [capture.stream stopCaptureWithCompletionHandler:nil];
            return NULL;
        }
        *failure = strdup("Screen sync requires macOS 12.3 or later.");
        return NULL;
    }
}

int detent_capture_read(void *handle, uint8_t *bgra, char **failure) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            DetentCapture *capture = (__bridge DetentCapture *)handle;
            NSData *frame;
            @synchronized (capture) {
                if (capture.error) {
                    *failure = strdup(capture.error.UTF8String);
                    return -1;
                }
                frame = capture.frame;
                capture.frame = nil;
            }
            if (!frame) return 0;
            memcpy(bgra, frame.bytes, frame.length);
            return 1;
        }
        return -1;
    }
}

void detent_capture_close(void *handle) {
    @autoreleasepool {
        if (@available(macOS 12.3, *)) {
            DetentCapture *capture = (__bridge_transfer DetentCapture *)handle;
            [capture.stream removeStreamOutput:capture type:SCStreamOutputTypeScreen error:NULL];
            [capture.stream stopCaptureWithCompletionHandler:nil];
        }
    }
}
