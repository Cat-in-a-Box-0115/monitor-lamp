#import <AppKit/AppKit.h>

@interface DetentMenuBar : NSObject
@property(nonatomic, strong) NSStatusItem *statusItem;
@property(nonatomic, strong) NSMenu *menu;
@property(nonatomic, strong) NSMenuItem *circadian;
@property(nonatomic) void (*onAction)(size_t);
@property(nonatomic) void (*onClick)(void);
@end

@implementation DetentMenuBar
- (void)selectItem:(NSMenuItem *)item {
    self.onAction(item.tag);
}

- (void)pressStatusItem:(NSStatusBarButton *)button {
    if (NSApp.currentEvent.type == NSEventTypeRightMouseUp) {
        [self.menu popUpMenuPositioningItem:nil atLocation:NSMakePoint(0, NSHeight(button.bounds)) inView:button];
    } else {
        self.onClick();
    }
}
@end

static DetentMenuBar *tray;

bool detent_tray_create(const uint8_t *png, size_t size, const char *const *labels, size_t count,
                        void (*onAction)(size_t), void (*onClick)(void)) {
    @autoreleasepool {
        tray = [DetentMenuBar new];
        tray.onAction = onAction;
        tray.onClick = onClick;
        tray.menu = [NSMenu new];
        for (size_t i = 0; i < count; ++i) {
            if (i == 1 || i == 4 || i == 5) [tray.menu addItem:NSMenuItem.separatorItem];
            NSMenuItem *entry = [[NSMenuItem alloc] initWithTitle:@(labels[i]) action:@selector(selectItem:) keyEquivalent:@""];
            entry.target = tray;
            entry.tag = i;
            [tray.menu addItem:entry];
            if (i == 4) tray.circadian = entry;
        }
        tray.statusItem = [NSStatusBar.systemStatusBar statusItemWithLength:NSVariableStatusItemLength];
        NSStatusBarButton *button = tray.statusItem.button;
        if (!button) return false;
        NSImage *icon = [[NSImage alloc] initWithData:[NSData dataWithBytes:png length:size]];
        icon.size = NSMakeSize(18, 18);
        button.image = icon;
        if (!icon) button.title = @"Detent";
        button.toolTip = @"Detent";
        button.target = tray;
        button.action = @selector(pressStatusItem:);
        [button sendActionOn:NSEventMaskLeftMouseUp | NSEventMaskRightMouseUp];
        return true;
    }
}

void detent_tray_circadian(bool enabled) {
    tray.circadian.state = enabled ? NSControlStateValueOn : NSControlStateValueOff;
}

void detent_tray_close(void) {
    if (tray.statusItem) [NSStatusBar.systemStatusBar removeStatusItem:tray.statusItem];
    tray = nil;
}
