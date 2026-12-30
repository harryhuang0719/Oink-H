// Only the test-support example creates these disposable blank windows.
// The parent pins the child's PID before making any AX request.
#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#include <stdio.h>
#include <libproc.h>
#include <unistd.h>

bool oink_shuttle_fixture_allowed(void) {
    return AXIsProcessTrusted(); // Never prompt or change TCC settings.
}

// A background shell cannot yield its user's active app to a subprocess.
// Request focus only for our direct, un-reaped fixture child. Success is
// established independently by the child and the shuttle's focused-PID check.
bool oink_shuttle_fixture_focus(pid_t child) {
    struct proc_bsdinfo info;
    if (child <= 0 || proc_pidinfo(child, PROC_PIDTBSDINFO, 0, &info, sizeof(info)) != sizeof(info)
        || info.pbi_pid != (uint32_t)child || info.pbi_ppid != (uint32_t)getpid()) return false;
    AXUIElementRef app = AXUIElementCreateApplication(child);
    if (!app) return false;
    AXUIElementSetMessagingTimeout(app, 0.5f);
    AXError result = AXUIElementSetAttributeValue(app, kAXFrontmostAttribute, kCFBooleanTrue);
    CFRelease(app);
    return result == kAXErrorSuccess;
}

int oink_shuttle_fixture_run(bool workspace) {
    @autoreleasepool {
        NSApplication *app = NSApplication.sharedApplication;
        if (![app setActivationPolicy:NSApplicationActivationPolicyRegular]) return 1;
        // A just-attached virtual display can be the key app's current
        // screen. Put the test subject on the physical primary explicitly.
        NSScreen *primary = NSScreen.screens.firstObject;
        NSNumber *primaryID = primary.deviceDescription[@"NSScreenNumber"];
        if (!primaryID) return 1;
        NSRect area = primary.visibleFrame;
        NSMutableArray<NSWindow *> *subjects = [NSMutableArray array];
        for (int i = 0; i < (workspace ? 4 : 1); i++) {
            NSRect rect = NSMakeRect(NSMinX(area) + 32 + 22 * i, NSMinY(area) + 32 + 22 * i,
                                    MIN(480, area.size.width - 128), MIN(280, area.size.height - 160));
            NSWindow *subject = [[NSWindow alloc] initWithContentRect:rect
                styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskResizable |
                          NSWindowStyleMaskMiniaturizable | NSWindowStyleMaskClosable
                backing:NSBackingStoreBuffered defer:NO screen:primary];
            subject.title = [NSString stringWithFormat:@"Oink-H · Window transfer test %d", i + 1];
            subject.releasedWhenClosed = NO;
            subject.tabbingMode = NSWindowTabbingModeDisallowed;
            subject.animationBehavior = NSWindowAnimationBehaviorNone;
            [subjects addObject:subject];
        }
        dispatch_async(dispatch_get_main_queue(), ^{
            for (NSWindow *subject in subjects) [subject orderFront:nil];
            [subjects.firstObject makeKeyAndOrderFront:nil];
            [app activate];
        });
        __block BOOL ready = NO, requested = NO, choseKey = NO;
        __block NSWindow *settledWindow = nil;
        __block NSRect settled = NSZeroRect;
        NSTimer *check = [NSTimer scheduledTimerWithTimeInterval:0.05 repeats:YES block:^(NSTimer *timer) {
            // AppKit may choose a sibling on activation and replace NSScreen
            // objects on a mode change. Pin the actual key and display number.
            BOOL front = app.isActive && NSWorkspace.sharedWorkspace.frontmostApplication.processIdentifier == getpid();
            NSWindow *window = app.keyWindow;
            if (front && !window && !choseKey) {
                choseKey = YES;
                [subjects.firstObject makeKeyAndOrderFront:nil];
                return;
            }
            BOOL visible = YES;
            for (NSWindow *subject in subjects) {
                if (!subject.isVisible || ![primaryID isEqual:subject.screen.deviceDescription[@"NSScreenNumber"]])
                    visible = NO;
            }
            BOOL active = front && visible && window.isKeyWindow && [subjects containsObject:window];
            if (active && settledWindow == window && NSEqualRects(settled, window.frame)) {
                ready = YES;
                puts("ready");
                fflush(stdout);
                [timer invalidate];
                return;
            }
            settledWindow = active ? window : nil;
            settled = active ? window.frame : NSZeroRect;
            if (!front && !requested && subjects.firstObject.isVisible && NSRunningApplication.currentApplication.isFinishedLaunching) {
                requested = YES;
                puts("visible");
                fflush(stdout);
            }
        }];
        dispatch_async(dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
            (void)getchar(); // Parent closes the pipe on success or error.
            dispatch_async(dispatch_get_main_queue(), ^{ [app terminate:nil]; });
        });
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 15 * NSEC_PER_SEC), dispatch_get_main_queue(), ^{
            if (!ready) fprintf(stderr, "Fixture readiness: active=%d keyIsFixture=%d visibleOnPrimary=%d\n",
                app.isActive, app.keyWindow && [subjects containsObject:app.keyWindow],
                [primaryID isEqual:subjects.firstObject.screen.deviceDescription[@"NSScreenNumber"]]);
            [app terminate:nil];
        });
        [app run];
        [check invalidate];
        return ready ? 0 : 1;
    }
}
