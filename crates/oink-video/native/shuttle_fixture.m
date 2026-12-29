// Built only for the test-support example. The child owns a single empty
// window. Its parent must pin the child's PID before any AX request.
#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#include <stdio.h>

bool oink_shuttle_fixture_allowed(void) {
    return AXIsProcessTrusted(); // Never prompt or change TCC settings.
}

int oink_shuttle_fixture_run(void) {
    @autoreleasepool {
        NSApplication *app = NSApplication.sharedApplication;
        if (![app setActivationPolicy:NSApplicationActivationPolicyRegular]) return 1;
        NSWindow *window = [[NSWindow alloc] initWithContentRect:NSMakeRect(160, 240, 480, 280)
            styleMask:NSWindowStyleMaskTitled | NSWindowStyleMaskResizable |
                      NSWindowStyleMaskMiniaturizable | NSWindowStyleMaskClosable
            backing:NSBackingStoreBuffered defer:NO];
        window.title = @"Oink-H · Window transfer test";
        window.releasedWhenClosed = NO;
        [window center];
        // A child may be launched by an unfocused terminal. Do not pretend
        // another app's key window is ours if activation was denied.
        dispatch_async(dispatch_get_main_queue(), ^{
            [window makeKeyAndOrderFront:nil];
            [app activate];
        });
        __block BOOL ready = NO;
        NSTimer *check = [NSTimer scheduledTimerWithTimeInterval:0.05 repeats:YES block:^(NSTimer *timer) {
            if (window.isKeyWindow && app.isActive) {
                ready = YES;
                puts("ready");
                fflush(stdout);
                [timer invalidate];
            }
        }];
        dispatch_async(dispatch_get_global_queue(QOS_CLASS_UTILITY, 0), ^{
            (void)getchar(); // Parent closes the pipe on success or error.
            dispatch_async(dispatch_get_main_queue(), ^{ [app terminate:nil]; });
        });
        dispatch_after(dispatch_time(DISPATCH_TIME_NOW, 8 * NSEC_PER_SEC), dispatch_get_main_queue(), ^{
            [app terminate:nil];
        });
        [app run];
        [check invalidate];
        return ready ? 0 : 1;
    }
}
