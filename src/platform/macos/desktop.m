#import <AppKit/AppKit.h>
#import <CoreGraphics/CoreGraphics.h>
#import <UniformTypeIdentifiers/UniformTypeIdentifiers.h>
#import <mach/mach.h>
#import <sys/sysctl.h>

void detent_app_init(void) {
    [[NSApplication sharedApplication] setActivationPolicy:NSApplicationActivationPolicyAccessory];
}

void detent_activate_window(void *view) {
    NSWindow *window = [(__bridge NSView *)view window];
    [NSApp activateIgnoringOtherApps:YES];
    if (window.miniaturized) [window deminiaturize:nil];
    [window makeKeyAndOrderFront:nil];
}

bool detent_window_is_key(void *view) {
    return [(__bridge NSView *)view window].keyWindow;
}

typedef struct { double x, y; } Anchor;

Anchor detent_popup_anchor(void) {
    NSPoint point = NSEvent.mouseLocation;
    return (Anchor){point.x, point.y};
}

void detent_place_popup(void *view, Anchor anchor) {
    NSWindow *window = [(__bridge NSView *)view window];
    NSScreen *screen = NSScreen.mainScreen;
    for (NSScreen *candidate in NSScreen.screens) {
        if (NSPointInRect(NSMakePoint(anchor.x, anchor.y), candidate.frame)) {
            screen = candidate;
            break;
        }
    }
    if (!screen || !window) return;
    NSRect area = screen.visibleFrame;
    NSSize size = window.frame.size;
    double x = MAX(NSMinX(area), MIN(anchor.x - size.width / 2, NSMaxX(area) - size.width));
    [window setFrameOrigin:NSMakePoint(x, MAX(NSMinY(area), NSMaxY(area) - size.height - 6))];
}

char *detent_pick_file(const char *title, const char *extension, bool app) {
    @autoreleasepool {
        NSOpenPanel *panel = NSOpenPanel.openPanel;
        panel.title = @(title);
        panel.allowedContentTypes = @[[UTType typeWithFilenameExtension:@(extension)]];
        if (app) panel.directoryURL = [NSURL fileURLWithPath:@"/Applications" isDirectory:YES];
        return [panel runModal] == NSModalResponseOK ? strdup(panel.URL.fileSystemRepresentation) : NULL;
    }
}

bool detent_open_path(const char *path) {
    @autoreleasepool {
        NSURL *url = [NSURL fileURLWithFileSystemRepresentation:path isDirectory:NO relativeToURL:nil];
        return [NSWorkspace.sharedWorkspace openURL:url];
    }
}

bool detent_login_agent(const char *destination, const char *binary) {
    @autoreleasepool {
        NSString *path = [[NSFileManager defaultManager] stringWithFileSystemRepresentation:destination
                                                                                  length:strlen(destination)];
        NSString *exe = [[NSFileManager defaultManager] stringWithFileSystemRepresentation:binary
                                                                                 length:strlen(binary)];
        NSDictionary *agent = @{@"Label": @"com.detent.Detent", @"ProgramArguments": @[exe, @"--hidden"],
                                @"RunAtLoad": @YES, @"LimitLoadToSessionType": @"Aqua"};
        if ([agent isEqualToDictionary:[NSDictionary dictionaryWithContentsOfFile:path]]) return true;
        return [agent writeToURL:[NSURL fileURLWithPath:path] error:NULL];
    }
}

void detent_observe_session(void (*notify)(int)) {
    NSNotificationCenter *workspace = NSWorkspace.sharedWorkspace.notificationCenter;
    NSArray<NSNotificationName> *events = @[NSWorkspaceWillPowerOffNotification, NSWorkspaceWillSleepNotification,
                                            NSWorkspaceDidWakeNotification, NSWorkspaceSessionDidResignActiveNotification,
                                            NSWorkspaceSessionDidBecomeActiveNotification];
    for (NSUInteger index = 0; index < events.count; ++index) {
        [workspace addObserverForName:events[index] object:nil queue:nil usingBlock:^(__unused NSNotification *event) {
            notify((int)index);
        }];
    }
}

int detent_foreground_pid(void) {
    @autoreleasepool {
        return NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier;
    }
}

char *detent_app_path(int pid) {
    @autoreleasepool {
        NSRunningApplication *app = [NSRunningApplication runningApplicationWithProcessIdentifier:pid];
        const char *path = (app.bundleURL ?: app.executableURL).fileSystemRepresentation;
        return path ? strdup(path) : NULL;
    }
}

void detent_wheel(int expected, int vertical, int horizontal) {
    if (!CGPreflightPostEventAccess() || detent_foreground_pid() != expected) return;
    CGEventRef event = CGEventCreateScrollWheelEvent(NULL, kCGScrollEventUnitLine, 2, vertical, horizontal);
    if (event) {
        CGEventPostToPid(expected, event);
        CFRelease(event);
    }
}

void detent_shortcut(int expected, unsigned short key, unsigned int count) {
    if (!CGPreflightPostEventAccess()) return;
    for (unsigned int i = 0; i < count && detent_foreground_pid() == expected; ++i) {
        for (int down = 1; down >= 0; --down) {
            CGEventRef event = CGEventCreateKeyboardEvent(NULL, key, down);
            if (!event) return;
            CGEventSetFlags(event, kCGEventFlagMaskCommand);
            CGEventPostToPid(expected, event);
            CFRelease(event);
        }
    }
}

bool detent_cpu_ticks(uint64_t *idle, uint64_t *total) {
    host_cpu_load_info_data_t cpu;
    mach_msg_type_number_t count = HOST_CPU_LOAD_INFO_COUNT;
    mach_port_t host = mach_host_self();
    kern_return_t result = host_statistics(host, HOST_CPU_LOAD_INFO, (host_info_t)&cpu, &count);
    mach_port_deallocate(mach_task_self(), host);
    if (result != KERN_SUCCESS) return false;
    *idle = cpu.cpu_ticks[CPU_STATE_IDLE];
    *total = 0;
    for (size_t i = 0; i < CPU_STATE_MAX; ++i) *total += cpu.cpu_ticks[i];
    return true;
}

int detent_ram_percent(void) {
    uint64_t total;
    size_t size = sizeof(total);
    if (sysctlbyname("hw.memsize", &total, &size, NULL, 0) != 0 || !total) return -1;
    vm_statistics64_data_t vm;
    mach_msg_type_number_t count = HOST_VM_INFO64_COUNT;
    mach_port_t host = mach_host_self();
    kern_return_t result = host_statistics64(host, HOST_VM_INFO64, (host_info64_t)&vm, &count);
    vm_size_t page_size;
    kern_return_t page_result = host_page_size(host, &page_size);
    mach_port_deallocate(mach_task_self(), host);
    if (result != KERN_SUCCESS || page_result != KERN_SUCCESS) return -1;
    // Activity Monitor counts wired, compressed, and app memory, excluding purgeable files.
    uint64_t pages = vm.internal_page_count + (uint64_t)vm.wire_count + vm.compressor_page_count;
    pages -= MIN(pages, vm.purgeable_count);
    return (int)MIN(100, pages * page_size * 100 / total);
}
