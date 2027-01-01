#import <AppKit/AppKit.h>
#import <ApplicationServices/ApplicationServices.h>
#import <IOKit/pwr_mgt/IOPMLib.h>
#import <ScreenCaptureKit/ScreenCaptureKit.h>
#import <VideoToolbox/VideoToolbox.h>
#import <stdatomic.h>
#import <math.h>
#import <dlfcn.h>
#import <errno.h>
#import <mach/mach_time.h>
#import <os/lock.h>
#import <signal.h>

typedef struct {
    uint64_t revision;
    double x, y, width_points, height_points;
    uint32_t width, height;
} OinkVideoGeometry;
typedef void (*OinkVideoFrame)(void *, const uint8_t *, size_t, uint32_t,
                              const uint8_t *, size_t, uint64_t, uint64_t, uint64_t,
                              OinkVideoGeometry, uint32_t);
typedef void (*OinkVideoError)(void *, const char *);

static void set_error(char **out, NSString *message) {
    if (out) *out = strdup((message ?: @"window capture failed").UTF8String);
}
static char *json_string(id value, char **error) {
    NSError *failure = nil;
    NSData *data = [NSJSONSerialization dataWithJSONObject:value options:0 error:&failure];
    if (!data) { set_error(error, failure.localizedDescription); return NULL; }
    char *result = malloc(data.length + 1);
    if (!result) { set_error(error, @"window capture allocation failed"); return NULL; }
    memcpy(result, data.bytes, data.length);
    result[data.length] = 0;
    return result;
}
static BOOL valid_rect(CGRect rect) {
    return isfinite(rect.origin.x) && isfinite(rect.origin.y)
        && isfinite(rect.size.width) && isfinite(rect.size.height)
        && rect.size.width > 1 && rect.size.height > 1
        && rect.size.width <= 32768 && rect.size.height <= 32768
        && fabs(rect.origin.x) <= 1000000 && fabs(rect.origin.y) <= 1000000;
}
static NSDictionary *rect_object(CGRect rect) {
    return @{ @"x": @(rect.origin.x), @"y": @(rect.origin.y),
              @"width": @(rect.size.width), @"height": @(rect.size.height) };
}
static NSString *bounded_string(NSString *value, NSUInteger maximumBytes) {
    NSString *result = value ?: @"";
    if ([result lengthOfBytesUsingEncoding:NSUTF8StringEncoding] <= maximumBytes) return result;
    // Metadata is only a display label. Truncate at Unicode character boundaries.
    while (result.length && [result lengthOfBytesUsingEncoding:NSUTF8StringEncoding] > maximumBytes) {
        NSRange last = [result rangeOfComposedCharacterSequenceAtIndex:result.length - 1];
        result = [result substringToIndex:last.location];
    }
    return result;
}
static BOOL shareable(SCWindow *window) {
    SCRunningApplication *app = window.owningApplication;
    NSString *owner = NSBundle.mainBundle.bundleIdentifier ?: @"io.github.harryhuang0719.oink-h";
    return window.windowID != 0 && window.windowLayer == 0 && valid_rect(window.frame)
        && app.processID > 0 && app.processID != getpid()
        && ![app.bundleIdentifier isEqualToString:owner]
        && ![app.bundleIdentifier hasPrefix:[owner stringByAppendingString:@"."]];
}

@interface OinkContentResult : NSObject
@property dispatch_semaphore_t done;
@property SCShareableContent *content;
@property NSError *error;
@end
@implementation OinkContentResult
@end

// access.rs: the current Screen Recording grant, never a prompt.
extern bool oink_video_recording_allowed(void);
extern bool oink_video_refresh_recording_allowed(void);
static NSString *const RECORDING_REQUIRED =
    @"screen_recording_permission_required: allow Oink-H in System Settings > Privacy & Security > Screen Recording";
static NSString *const RECORDING_NEEDS_REOPEN =
    @"screen_recording_reopen_required: reopen Oink-H to use the Screen Recording permission";

static SCShareableContent *get_content(char **error) {
    if ([NSThread isMainThread]) {
        set_error(error, @"window capture must run outside the main thread");
        return nil;
    }
    // Asking ScreenCaptureKit without the grant can show the system's prompt.
    if (!oink_video_recording_allowed()) { set_error(error, RECORDING_REQUIRED); return nil; }
    OinkContentResult *result = [OinkContentResult new];
    result.done = dispatch_semaphore_create(0);
    [SCShareableContent getShareableContentExcludingDesktopWindows:YES onScreenWindowsOnly:NO
        completionHandler:^(SCShareableContent *content, NSError *failure) {
            result.content = content;
            result.error = failure;
            dispatch_semaphore_signal(result.done);
        }];
    if (dispatch_semaphore_wait(result.done, dispatch_time(DISPATCH_TIME_NOW, 10 * NSEC_PER_SEC)) != 0) {
        set_error(error, @"window enumeration timed out");
        return nil;
    }
    if (!result.content) {
        BOOL declined = [result.error.domain isEqualToString:SCStreamErrorDomain]
            && result.error.code == SCStreamErrorUserDeclined;
        // The switch was turned off, or this process has to start again to use it.
        if (declined) set_error(error, oink_video_refresh_recording_allowed() ? RECORDING_NEEDS_REOPEN : RECORDING_REQUIRED);
        else set_error(error, result.error.localizedDescription ?: @"window enumeration failed");
    }
    return result.content;
}

static NSDictionary<NSNumber *, NSValue *> *ax_window_frames(pid_t pid);

// Lists windows that sharing can actually take: ScreenCaptureKit also reports
// windows no application exposes for control (for example a browser's offscreen
// helper strips), which the share would then reject. With Accessibility, keep
// exactly the windows the owning process exposes by window id, wherever they
// are (background, minimized, Stage Manager strip), and report their real frame
// rather than a strip thumbnail's; full-screen windows stay listed because the
// share explains how to make them movable. Without Accessibility the share itself asks
// for the permission, so the list stays unfiltered.
char *oink_video_windows(char **error) {
    @autoreleasepool {
        SCShareableContent *content = get_content(error);
        if (!content) return NULL;
        NSMutableArray *windows = [NSMutableArray array];
        NSMutableDictionary<NSNumber *, id> *controllable = [NSMutableDictionary dictionary];
        for (SCWindow *window in content.windows) {
            if (!shareable(window)) continue;
            NSNumber *pid = @(window.owningApplication.processID);
            if (!controllable[pid]) controllable[pid] = ax_window_frames(pid.intValue) ?: (id)[NSNull null];
            CGRect frame = window.frame;
            if ([controllable[pid] isKindOfClass:NSDictionary.class]) {
                NSValue *axFrame = ((NSDictionary *)controllable[pid])[@(window.windowID)];
                if (!axFrame) continue;
                frame = axFrame.rectValue;
            }
            [windows addObject:@{ @"id": @(window.windowID), @"pid": pid,
                @"app_name": bounded_string(window.owningApplication.applicationName, 1024),
                @"title": bounded_string(window.title, 4096), @"rect": rect_object(frame) }];
            if (windows.count == 256) break;
        }
        return json_string(windows, error);
    }
}

static NSDictionary *window_record(CGWindowID windowID) {
    NSArray *windows = CFBridgingRelease(CGWindowListCopyWindowInfo(kCGWindowListOptionIncludingWindow, windowID));
    for (NSDictionary *window in windows) {
        if ([window[(id)kCGWindowNumber] unsignedIntValue] == windowID) return window;
    }
    return nil;
}
static BOOL record_rect(NSDictionary *record, CGRect *rect) {
    NSDictionary *bounds = record[(id)kCGWindowBounds];
    return bounds && CGRectMakeWithDictionaryRepresentation((__bridge CFDictionaryRef)bounds, rect) && valid_rect(*rect);
}
static BOOL ax_rect(AXUIElementRef window, CGRect *rect) {
    CFTypeRef position = NULL, size = NULL;
    CGPoint origin = CGPointZero;
    CGSize dimensions = CGSizeZero;
    AXError a = AXUIElementCopyAttributeValue(window, kAXPositionAttribute, &position);
    AXError b = AXUIElementCopyAttributeValue(window, kAXSizeAttribute, &size);
    BOOL ok = a == kAXErrorSuccess && b == kAXErrorSuccess
        && position && size && CFGetTypeID(position) == AXValueGetTypeID() && CFGetTypeID(size) == AXValueGetTypeID()
        && AXValueGetValue((AXValueRef)position, kAXValueCGPointType, &origin)
        && AXValueGetValue((AXValueRef)size, kAXValueCGSizeType, &dimensions);
    if (position) CFRelease(position);
    if (size) CFRelease(size);
    *rect = CGRectMake(origin.x, origin.y, dimensions.width, dimensions.height);
    return ok && valid_rect(*rect);
}

static BOOL ax_is_focused(AXUIElementRef app, AXUIElementRef window) {
    CFTypeRef frontmost = NULL;
    AXError status = AXUIElementCopyAttributeValue(app, kAXFrontmostAttribute, &frontmost);
    BOOL active = status == kAXErrorSuccess && frontmost
        && CFGetTypeID(frontmost) == CFBooleanGetTypeID() && CFBooleanGetValue(frontmost);
    if (frontmost) CFRelease(frontmost);
    if (!active) return NO;
    CFTypeRef focused = NULL;
    status = AXUIElementCopyAttributeValue(app, kAXFocusedWindowAttribute, &focused);
    active = status == kAXErrorSuccess && focused && CFEqual(focused, window);
    if (focused) CFRelease(focused);
    return active;
}

// ───────────── Window placement (Accessibility) ─────────────

// Error messages start with a stable code the UI maps to localized guidance.
#define WINDOW_UNAVAILABLE @"window_unavailable: the shared window is no longer available"
#define WINDOW_NOT_CONTROLLABLE @"window_not_controllable: the shared window cannot be controlled through Accessibility"

// The AX window's CG window id. Resolved at run time: without the SPI, window
// identity falls back to the CG record, frame and title.
typedef AXError (*OinkGetWindow)(AXUIElementRef, CGWindowID *);
static OinkGetWindow window_id_function(void) {
    static OinkGetWindow function = NULL;
    static dispatch_once_t once;
    dispatch_once(&once, ^{ function = (OinkGetWindow)dlsym(RTLD_DEFAULT, "_AXUIElementGetWindow"); });
    return function;
}

static AXUIElementRef copy_ax_application(pid_t pid) {
    AXUIElementRef app = AXUIElementCreateApplication(pid);
    // A hung application must not stall the picker or the share.
    AXUIElementSetMessagingTimeout(app, 1.0f);
    return app;
}

static CFArrayRef copy_ax_windows(AXUIElementRef app) {
    CFTypeRef value = NULL;
    AXError status = AXUIElementCopyAttributeValue(app, kAXWindowsAttribute, &value);
    if (status != kAXErrorSuccess || !value || CFGetTypeID(value) != CFArrayGetTypeID()) {
        if (value) CFRelease(value);
        return NULL;
    }
    return (CFArrayRef)value;
}

// A window sharing can take: its frame is readable and its position settable.
// The picker and the share use this same test, so the list never offers a
// window the share would then refuse.
static BOOL ax_movable_frame(AXUIElementRef window, CGRect *frame) {
    Boolean settable = false;
    return ax_rect(window, frame)
        && AXUIElementIsAttributeSettable(window, kAXPositionAttribute, &settable) == kAXErrorSuccess && settable;
}

// Window id -> AX frame for every window `pid` exposes for control, or nil when
// controllability cannot be determined (no Accessibility trust or no SPI).
static NSDictionary<NSNumber *, NSValue *> *ax_window_frames(pid_t pid) {
    OinkGetWindow getWindow = window_id_function();
    if (!getWindow || !AXIsProcessTrusted() || pid <= 0) return nil;
    NSMutableDictionary<NSNumber *, NSValue *> *frames = [NSMutableDictionary dictionary];
    AXUIElementRef app = copy_ax_application(pid);
    CFArrayRef windows = copy_ax_windows(app);
    for (id candidate in (__bridge NSArray *)windows) {
        CGWindowID windowID = 0;
        if (getWindow((__bridge AXUIElementRef)candidate, &windowID) != kAXErrorSuccess || windowID == 0) continue;
        CGRect frame = CGRectZero;
        if (!ax_movable_frame((__bridge AXUIElementRef)candidate, &frame)) continue;
        frames[@(windowID)] = [NSValue valueWithRect:frame];
    }
    if (windows) CFRelease(windows);
    CFRelease(app);
    return frames;
}

// Locates exactly the AX window behind `windowID` in process `expectedPID`.
// Never substitutes another window. On success the caller owns (and releases)
// *appOut and *windowOut; *frameOut is the window's AX frame.
static BOOL copy_ax_window(CGWindowID windowID, pid_t expectedPID, AXUIElementRef *appOut,
                           AXUIElementRef *windowOut, CGRect *frameOut, char **error) {
    if (!AXIsProcessTrusted()) {
        set_error(error, @"accessibility_permission_required: allow Oink-H to control this Mac in System Settings > Privacy & Security");
        return NO;
    }
    if (windowID == 0 || expectedPID <= 0 || expectedPID == getpid()) { set_error(error, WINDOW_UNAVAILABLE); return NO; }
    AXUIElementRef app = copy_ax_application(expectedPID);
    CFArrayRef windows = copy_ax_windows(app);
    if (!windows) {
        CFRelease(app);
        // A process that exited has no windows left to share.
        set_error(error, kill(expectedPID, 0) == 0 || errno == EPERM ? WINDOW_NOT_CONTROLLABLE : WINDOW_UNAVAILABLE);
        return NO;
    }
    AXUIElementRef target = NULL;
    OinkGetWindow getWindow = window_id_function();
    if (getWindow) {
        // Window ids are unique, so a missing id means the chosen window is gone
        // (or never was controllable); stage and minimize state do not matter.
        for (id candidate in (__bridge NSArray *)windows) {
            CGWindowID candidateID = 0;
            if (getWindow((__bridge AXUIElementRef)candidate, &candidateID) == kAXErrorSuccess && candidateID == windowID) {
                target = (__bridge AXUIElementRef)candidate; break;
            }
        }
        if (!target) { CFRelease(windows); CFRelease(app); set_error(error, WINDOW_UNAVAILABLE); return NO; }
    } else {
        // Without the SPI: the window's own CG record, then one AX window with
        // the same frame and title in the same process.
        NSDictionary *record = window_record(windowID);
        CGRect expected = CGRectZero;
        if (!record_rect(record, &expected) || [record[(id)kCGWindowOwnerPID] intValue] != expectedPID) {
            CFRelease(windows); CFRelease(app); set_error(error, WINDOW_UNAVAILABLE); return NO;
        }
        NSString *title = record[(id)kCGWindowName] ?: @"";
        NSUInteger matches = 0;
        for (id candidate in (__bridge NSArray *)windows) {
            AXUIElementRef window = (__bridge AXUIElementRef)candidate;
            CGRect frame = CGRectZero;
            if (!ax_rect(window, &frame) || fabs(frame.origin.x - expected.origin.x) > 2
                || fabs(frame.origin.y - expected.origin.y) > 2 || fabs(frame.size.width - expected.size.width) > 2
                || fabs(frame.size.height - expected.size.height) > 2) continue;
            CFTypeRef axTitle = NULL;
            AXUIElementCopyAttributeValue(window, kAXTitleAttribute, &axTitle);
            BOOL titleMatches = title.length == 0 || (axTitle && CFGetTypeID(axTitle) == CFStringGetTypeID()
                && [title isEqualToString:(__bridge NSString *)axTitle]);
            if (axTitle) CFRelease(axTitle);
            if (titleMatches) { target = window; matches++; }
        }
        if (matches != 1) {
            CFRelease(windows); CFRelease(app);
            set_error(error, matches ? @"window_ambiguous: the shared window cannot be identified unambiguously" : WINDOW_NOT_CONTROLLABLE);
            return NO;
        }
    }
    CGRect frame = CGRectZero;
    if (!ax_movable_frame(target, &frame)) { CFRelease(windows); CFRelease(app); set_error(error, WINDOW_NOT_CONTROLLABLE); return NO; }
    CFRetain(target);
    CFRelease(windows);
    *appOut = app;
    *windowOut = target;
    if (frameOut) *frameOut = frame;
    return YES;
}

static BOOL ax_bool(AXUIElementRef element, CFStringRef attribute) {
    CFTypeRef value = NULL;
    AXUIElementCopyAttributeValue(element, attribute, &value);
    BOOL result = value && CFGetTypeID(value) == CFBooleanGetTypeID() && CFBooleanGetValue(value);
    if (value) CFRelease(value);
    return result;
}

static AXError ax_set_point(AXUIElementRef window, CGPoint point) {
    AXValueRef value = AXValueCreate(kAXValueCGPointType, &point);
    AXError status = AXUIElementSetAttributeValue(window, kAXPositionAttribute, value);
    CFRelease(value);
    return status;
}

static AXError ax_set_size(AXUIElementRef window, CGSize size) {
    AXValueRef value = AXValueCreate(kAXValueCGSizeType, &size);
    AXError status = AXUIElementSetAttributeValue(window, kAXSizeAttribute, value);
    CFRelease(value);
    return status;
}

// Applications clamp a new size to the screen that currently holds the window,
// so move first, resize on the destination, then settle the final origin.
static BOOL ax_set_frame(AXUIElementRef window, CGRect frame) {
    AXError a = ax_set_point(window, frame.origin);
    AXError b = ax_set_size(window, frame.size);
    AXError c = ax_set_point(window, frame.origin);
    return a == kAXErrorSuccess && c == kAXErrorSuccess && (b == kAXErrorSuccess || b == kAXErrorAttributeUnsupported);
}

// Brings the window's application to the front and raises the window, which
// also puts it on the current Stage Manager stage of the display holding it.
static BOOL ax_activate(AXUIElementRef app, AXUIElementRef window) {
    if (ax_is_focused(app, window)) return YES;
    AXError status = AXUIElementSetAttributeValue(app, kAXFrontmostAttribute, kCFBooleanTrue);
    if (status == kAXErrorSuccess) status = AXUIElementPerformAction(window, kAXRaiseAction);
    if (status == kAXErrorSuccess) (void)AXUIElementSetAttributeValue(window, kAXMainAttribute, kCFBooleanTrue);
    BOOL active = NO;
    for (int attempt = 0; status == kAXErrorSuccess && attempt < 20 && !active; attempt++) {
        active = ax_is_focused(app, window);
        if (!active) [NSThread sleepForTimeInterval:0.01];
    }
    return active;
}

static BOOL rect_inside(CGRect inner, CGRect outer) {
    return CGRectContainsRect(CGRectInset(outer, -1, -1), inner);
}

// Moves one window onto the display rectangle (global points), keeps its size
// unless it does not fit, activates it there and returns its previous frame.
char *oink_window_move_to_display(uint32_t windowID, int32_t expectedPID, double x, double y,
                                  double width, double height, char **error) {
    @autoreleasepool {
        CGRect display = CGRectMake(x, y, width, height);
        if (!valid_rect(display)) { set_error(error, @"invalid virtual display bounds"); return NULL; }
        AXUIElementRef app = NULL, window = NULL;
        CGRect original = CGRectZero;
        // AX reports the real frame even for a Stage Manager thumbnail.
        if (!copy_ax_window(windowID, expectedPID, &app, &window, &original, error)) return NULL;
        char *result = NULL;
        do {
            if (ax_bool(window, CFSTR("AXFullScreen"))) {
                set_error(error, @"window_full_screen: exit full screen on the Mac before sharing this window"); break;
            }
            if (ax_bool(window, kAXMinimizedAttribute)) {
                AXUIElementSetAttributeValue(window, kAXMinimizedAttribute, kCFBooleanFalse);
                [NSThread sleepForTimeInterval:0.3];
            }
            // Leave room for the menu bar that macOS draws on every display.
            const double top = 32.0;
            CGSize size = CGSizeMake(fmin(original.size.width, display.size.width),
                                     fmin(original.size.height, display.size.height - top));
            CGRect target = CGRectMake(display.origin.x + floor((display.size.width - size.width) / 2.0),
                                       display.origin.y + top + floor((display.size.height - top - size.height) / 2.0),
                                       size.width, size.height);
            if (!ax_set_frame(window, target)) { set_error(error, @"window_move_failed: the shared window could not be moved"); break; }
            CGRect placed = CGRectZero;
            BOOL moved = NO;
            for (int attempt = 0; attempt < 50 && !moved; attempt++) {
                [NSThread sleepForTimeInterval:0.02];
                moved = ax_rect(window, &placed) && rect_inside(placed, display);
            }
            if (!moved) { set_error(error, @"window_move_failed: the shared window did not move to the extended display"); break; }
            // Stage Manager shelves a window that just changed displays until its
            // application is activated there.
            ax_activate(app, window);
            result = json_string(rect_object(original), error);
        } while (0);
        CFRelease(window); CFRelease(app);
        return result;
    }
}

// Restores a window to a previous frame. Missing windows are not an error:
// they may have been closed during the share.
bool oink_window_restore(uint32_t windowID, int32_t expectedPID, double x, double y, double width, double height) {
    @autoreleasepool {
        CGRect frame = CGRectMake(x, y, width, height);
        if (!valid_rect(frame)) return false;
        AXUIElementRef app = NULL, window = NULL;
        if (!copy_ax_window(windowID, expectedPID, &app, &window, NULL, NULL)) return false;
        BOOL ok = ax_set_frame(window, frame);
        CFRelease(window); CFRelease(app);
        return ok;
    }
}

// ───────────── Virtual display (private CoreGraphics API) ─────────────

// Only the dedicated display holder and standalone probe use this event
// loop. The main backend already has its own application and menu bar.
bool oink_display_application_init(void) {
    @autoreleasepool {
        if (![NSThread isMainThread]) return false;
        NSApplication *app = [NSApplication sharedApplication];
        return app && (app.activationPolicy != NSApplicationActivationPolicyRegular
            || [app setActivationPolicy:NSApplicationActivationPolicyAccessory]);
    }
}

void oink_display_application_run(void) {
    @autoreleasepool { [NSApp run]; }
}

void oink_display_application_stop(void) {
    dispatch_async(dispatch_get_main_queue(), ^{
        [NSApp stop:nil];
        // stop: is observed only after dispatching an NSEvent.
        NSEvent *wake = [NSEvent otherEventWithType:NSEventTypeApplicationDefined location:NSZeroPoint
            modifierFlags:0 timestamp:0 windowNumber:0 context:nil subtype:0 data1:0 data2:0];
        [NSApp postEvent:wake atStart:YES];
    });
}

@class CGVirtualDisplay;
@interface CGVirtualDisplayDescriptor : NSObject
@property (retain, nonatomic) dispatch_queue_t queue;
@property (retain, nonatomic) NSString *name;
@property (nonatomic) unsigned int maxPixelsHigh;
@property (nonatomic) unsigned int maxPixelsWide;
@property (nonatomic) CGSize sizeInMillimeters;
@property (nonatomic) unsigned int serialNum;
@property (nonatomic) unsigned int productID;
@property (nonatomic) unsigned int vendorID;
@end
@interface CGVirtualDisplayMode : NSObject
- (instancetype)initWithWidth:(NSUInteger)width height:(NSUInteger)height refreshRate:(CGFloat)refreshRate;
@end
@interface CGVirtualDisplaySettings : NSObject
@property (retain, nonatomic) NSArray *modes;
@property (nonatomic) unsigned int hiDPI;
@end
@interface CGVirtualDisplay : NSObject
@property (readonly, nonatomic) CGDirectDisplayID displayID;
- (instancetype)initWithDescriptor:(CGVirtualDisplayDescriptor *)descriptor;
- (BOOL)applySettings:(CGVirtualDisplaySettings *)settings;
@end

typedef struct { double x, y, width, height; } OinkRect;

static const uint32_t OinkMinPoints[2] = { 640, 400 };
static const uint32_t OinkMaxSide = 4096;
// Do not start ScreenCaptureKit on a 30 Hz source while waiting for the viewer's mode.
static const uint32_t OinkFallbackPanelHz = 60;
// At this capture budget use the panel's native cadence, not a second timer.
static const uint32_t OinkNativeCaptureHz = 120;

static bool valid_fps(uint32_t fps) {
    return fps >= 30 && fps <= 240;
}

// A zero rate is unknown on some macOS versions. It may keep the legacy 60 Hz
// configuration usable, but cannot establish support for a different rate.
bool oink_video_refresh_matches(double reported, uint32_t requested) {
    if (!valid_fps(requested)) return false;
    if (reported == 0) return requested == OinkFallbackPanelHz;
    return isfinite(reported) && round(reported) == requested;
}

// Portrait and ultrawide displays share the 4K pixel budget. Include partially
// filled H.264 macroblocks in both of the level 5.2 limits at 60 Hz.
bool oink_video_valid_pixels(uint32_t width, uint32_t height) {
    if (width < 2 || height < 2 || width > OinkMaxSide || height > OinkMaxSide
        || width * height > 3840 * 2160) return false;
    uint32_t blocks = ((width + 15) / 16) * ((height + 15) / 16);
    return blocks <= 36864 && blocks * 60 <= 2073600;
}

static BOOL mode_matches(CGDisplayModeRef mode, uint32_t width, uint32_t height, uint32_t density, uint32_t hz) {
    return mode && CGDisplayModeGetWidth(mode) == width && CGDisplayModeGetHeight(mode) == height
        && CGDisplayModeGetPixelWidth(mode) == width * density && CGDisplayModeGetPixelHeight(mode) == height * density
        && oink_video_refresh_matches(CGDisplayModeGetRefreshRate(mode), hz);
}

// CoreGraphics refreshes display modes and bounds for this process through the
// main run loop; configuration and mode queries therefore run there. Never
// blocks forever: an unresponsive main thread is not a mode rejection.
static BOOL on_main(double seconds, dispatch_block_t block) {
    if ([NSThread isMainThread]) { block(); return YES; }
    dispatch_semaphore_t done = dispatch_semaphore_create(0);
    dispatch_async(dispatch_get_main_queue(), ^{ block(); dispatch_semaphore_signal(done); });
    return dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, (int64_t)(seconds * NSEC_PER_SEC))) == 0;
}

static BOOL display_dedicated(CGDirectDisplayID display);
#define NOT_DEDICATED @"extended_display_not_dedicated: the extended display is mirrored or overlaps another screen; turn off mirroring for it in System Settings > Displays"

typedef enum { ModeFailed = -1, ModeUnsupported = 0, ModeApplied = 1, ModePending } ModeResult;

@interface OinkVirtualScreen : NSObject
@property (strong) CGVirtualDisplay *display;
@property CGDirectDisplayID displayID;
/// Committed mode, independent of the video encoder's rate.
@property uint32_t refreshRate;
/// Keeps the Mac's displays from idle sleep while the extended display exists.
@property IOPMAssertionID awake;
@end
// WindowServer can still coalesce updates at 120 Hz. Three refresh slots
// per 60 fps deadline reduce long gaps while preserving integer pacing. Only
// the virtual panel runs faster; the viewer and codec still cap the stream.
uint32_t oink_vdisplay_source_hz(uint32_t fps) {
    if (fps < OinkFallbackPanelHz) return OinkFallbackPanelHz;
    if (fps == OinkFallbackPanelHz) return 3 * fps;
    // Higher-rate probes need at least 121 Hz for the faster compositor path.
    return fps <= 120 ? 121 : fps;
}

// Read back the active mode only on the main thread at a validated display
// transition. A requested rate or a zero Quartz result is not a measurement.
static uint32_t panel_refresh(CGDirectDisplayID display) {
    CGDisplayModeRef mode = CGDisplayCopyDisplayMode(display);
    if (!mode) return 0;
    double hz = CGDisplayModeGetRefreshRate(mode);
    CGDisplayModeRelease(mode);
    return isfinite(hz) && hz >= 1 && hz < 240.5 ? (uint32_t)lround(hz) : 0;
}

// Refresh this process's Quartz mode cache for a newly-created or resized
// panel. Reassert only its current origin, never move it from its owner.
static BOOL publish_modes(CGDirectDisplayID display) {
    CGRect own = CGDisplayBounds(display);
    if (!valid_rect(own)) return NO;
    CGDisplayConfigRef config = NULL;
    if (CGBeginDisplayConfiguration(&config) != kCGErrorSuccess) return NO;
    if (CGConfigureDisplayOrigin(config, display, (int32_t)lround(own.origin.x),
                                 (int32_t)lround(own.origin.y)) != kCGErrorSuccess) {
        CGCancelDisplayConfiguration(config);
        return NO;
    }
    return CGCompleteDisplayConfiguration(config, kCGConfigureForSession) == kCGErrorSuccess;
}

@implementation OinkVirtualScreen
// Idle display sleep turns the extended display off with the Mac's own screens,
// which ends its capture ("no display or window to capture") and the session,
// while someone may be watching it on the other computer without touching the
// Mac. Putting the Mac or its displays to sleep on purpose still ends it.
- (BOOL)keepAwake {
    if (self.awake != kIOPMNullAssertionID) return YES;
    IOPMAssertionID awake = kIOPMNullAssertionID;
    if (IOPMAssertionCreateWithName(kIOPMAssertionTypePreventUserIdleDisplaySleep, kIOPMAssertionLevelOn,
            CFSTR("Oink-H extended display"), &awake) != kIOReturnSuccess) return NO;
    self.awake = awake;
    return YES;
}
- (void)allowSleep {
    IOPMAssertionID awake = self.awake;
    self.awake = kIOPMNullAssertionID;
    if (awake != kIOPMNullAssertionID) IOPMAssertionRelease(awake);
}
- (void)dealloc {
    [self allowSleep];
}
- (CGVirtualDisplaySettings *)settingsWidth:(uint32_t)width height:(uint32_t)height hiDPI:(BOOL)hiDPI hz:(uint32_t)hz {
    Class settingsClass = NSClassFromString(@"CGVirtualDisplaySettings");
    Class modeClass = NSClassFromString(@"CGVirtualDisplayMode");
    CGVirtualDisplaySettings *settings = [settingsClass new];
    settings.hiDPI = hiDPI ? 1 : 0;
    NSMutableArray *modes = [NSMutableArray array];
    for (int scale = hiDPI ? 2 : 1; scale >= 1; scale--) {
        CGVirtualDisplayMode *mode = [[modeClass alloc] initWithWidth:width * scale height:height * scale refreshRate:hz];
        if (!mode) return nil;
        [modes addObject:mode];
    }
    settings.modes = modes;
    return settings;
}
// Main thread only. Select by both logical and backing dimensions.
- (ModeResult)selectWidth:(uint32_t)width height:(uint32_t)height density:(uint32_t)density hz:(uint32_t)hz {
    NSDictionary *options = @{ (__bridge NSString *)kCGDisplayShowDuplicateLowResolutionModes: @YES };
    CFArrayRef all = CGDisplayCopyAllDisplayModes(self.displayID, (__bridge CFDictionaryRef)options);
    CGDisplayModeRef pick = NULL;
    for (CFIndex i = 0; all && i < CFArrayGetCount(all); i++) {
        CGDisplayModeRef mode = (CGDisplayModeRef)CFArrayGetValueAtIndex(all, i);
        if (mode_matches(mode, width, height, density, hz)) {
            pick = mode; break;
        }
    }
    ModeResult result = ModeFailed;
    if (pick) {
        CGDisplayConfigRef config = NULL;
        if (CGBeginDisplayConfiguration(&config) == kCGErrorSuccess) {
            if (CGConfigureDisplayWithDisplayMode(config, self.displayID, pick, NULL) != kCGErrorSuccess) {
                CGCancelDisplayConfiguration(config);
            } else if (CGCompleteDisplayConfiguration(config, kCGConfigureForSession) == kCGErrorSuccess) {
                result = ModeApplied;
            }
        }
    } else if (all && CFArrayGetCount(all) > 0) {
        result = ModeUnsupported;
    }
    if (all) CFRelease(all);
    return result;
}
- (BOOL)matchesWidth:(uint32_t)width height:(uint32_t)height density:(uint32_t)density hz:(uint32_t)hz {
    CGRect bounds = CGDisplayBounds(self.displayID);
    if (lround(bounds.size.width) != width || lround(bounds.size.height) != height) return NO;
    CGDisplayModeRef mode = CGDisplayCopyDisplayMode(self.displayID);
    BOOL matches = mode_matches(mode, width, height, density, hz);
    if (mode) CGDisplayModeRelease(mode);
    return matches;
}
// Even a single 1x mode can produce several scaled system modes. A 2560x1384
// request, for instance, can default to 1280x692 until explicitly selected.
- (ModeResult)setWidth:(uint32_t)width height:(uint32_t)height density:(uint32_t)density hz:(uint32_t)hz error:(char **)error {
    CGVirtualDisplaySettings *settings = [self settingsWidth:width height:height hiDPI:density == 2 hz:hz];
    if (!settings) {
        set_error(error, @"the extended display settings could not be created");
        return ModeFailed;
    }
    if (![self.display applySettings:settings]) return ModeUnsupported;
    int attempts = hz == OinkFallbackPanelHz ? 30 : 10;
    for (int attempt = 0; attempt < attempts; attempt++) {
        [NSThread sleepForTimeInterval:0.1];
        __block BOOL dedicated = NO;
        __block ModeResult result = ModeFailed;
        if (!on_main(2.0, ^{
            if (!self.display) return;
            dedicated = display_dedicated(self.displayID);
            if (!dedicated) return;
            if ([self matchesWidth:width height:height density:density hz:hz]) {
                result = ModeApplied;
                return;
            }
            if (!publish_modes(self.displayID)) return;
            dedicated = display_dedicated(self.displayID);
            if (!dedicated) return;
            if ([self matchesWidth:width height:height density:density hz:hz]) {
                result = ModeApplied;
                return;
            }
            result = [self selectWidth:width height:height density:density hz:hz];
            if (result == ModeApplied) {
                dedicated = display_dedicated(self.displayID);
                if (![self matchesWidth:width height:height density:density hz:hz]) result = ModePending;
            }
        })) {
            set_error(error, @"extended_display_busy: the Mac did not respond while configuring the extended display");
            return ModeFailed;
        }
        // A newly allocated display may not have appeared in Quartz yet.
        // Unknown, mirrored and stale never qualify for a fallback.
        if (dedicated && result == ModeApplied) {
            self.refreshRate = hz;
            [self keepAwake];
            return ModeApplied;
        }
        if (dedicated && result == ModeFailed) {
            set_error(error, @"extended_display_busy: the Mac could not configure the extended display");
            return ModeFailed;
        }
        if (attempt + 1 == attempts) {
            if (!dedicated) set_error(error, NOT_DEDICATED);
            else if (result == ModeUnsupported) return ModeUnsupported;
            else set_error(error, @"extended_display_busy: the Mac did not confirm the extended display mode");
        }
    }
    return ModeFailed;
}
@end

// Do not claim an existing Meldow or Oink display, even for the same paired computer.
static const uint32_t OinkDisplayVendor = 0x4f4844; // OHD
static const uint32_t OinkDisplayModel = 0x5753;

// Never acquire an upstream screen. A previous owner stuck in a display
// transaction can still block Quartz, and is not a destination for windows.
static BOOL extension_display(CGDirectDisplayID id) {
    uint32_t vendor = CGDisplayVendorNumber(id);
    uint32_t model = CGDisplayModelNumber(id);
    return (vendor == OinkDisplayVendor && model == OinkDisplayModel)
        || (vendor == 0x4d454c && model == 0x5753)
        || (vendor == 0x4f494e && model == 0x5653);
}

// An extension display left online by a process that died mid-configuration cannot be
// removed until logout, and display transactions touching it never complete.
// Do not treat a different product’s active session as a stale display.
typedef enum { ScreenCheckFailed, ScreenFree, ScreenOccupied, ScreenStale } ScreenStatus;
static ScreenStatus virtual_display_status(void) {
    __block ScreenStatus status = ScreenCheckFailed;
    BOOL done = on_main(2.0, ^{
        CGDirectDisplayID ids[32];
        uint32_t n = 0;
        if (CGGetOnlineDisplayList(32, ids, &n) != kCGErrorSuccess || n == 32) return;
        ScreenStatus found = ScreenFree;
        for (uint32_t i = 0; i < n; i++) {
            if (!extension_display(ids[i])) continue;
            if (CGDisplayVendorNumber(ids[i]) == OinkDisplayVendor) {
                found = ScreenStale;
                break;
            }
            found = ScreenOccupied;
        }
        status = found;
    });
    return done ? status : ScreenCheckFailed;
}

static BOOL valid_points(uint32_t width, uint32_t height) {
    return width >= OinkMinPoints[0] && height >= OinkMinPoints[1] && oink_video_valid_pixels(width, height);
}

// Allocate only. The owner immediately applies the requested initial settings
// to this same handle before exposing its ID. macOS picks the initial position.
void *oink_vdisplay_alloc(uint32_t serial, uint32_t width, uint32_t height, uint32_t *displayID, char **error) {
    @autoreleasepool {
        if ([NSThread isMainThread]) { set_error(error, @"virtual displays must be created outside the main thread"); return NULL; }
        Class descriptorClass = NSClassFromString(@"CGVirtualDisplayDescriptor");
        Class displayClass = NSClassFromString(@"CGVirtualDisplay");
        if (!descriptorClass || !displayClass || !NSClassFromString(@"CGVirtualDisplaySettings")
            || !NSClassFromString(@"CGVirtualDisplayMode")) {
            set_error(error, @"virtual_display_unavailable: this macOS version does not support extended displays");
            return NULL;
        }
        if (!serial || !valid_points(width, height) || !displayID) {
            set_error(error, @"invalid virtual display request"); return NULL;
        }
        ScreenStatus status = virtual_display_status();
        if (status != ScreenFree) {
            if (status == ScreenOccupied) {
                set_error(error, @"extended_display_in_use_by_other_app: stop the extended display in the other app first");
            } else if (status == ScreenStale) {
                set_error(error, @"stale_extended_display: an earlier extended display is still registered; restart the Mac to clear it");
            } else {
                set_error(error, @"extended_display_busy: the Mac did not respond while preparing the extended display");
            }
            return NULL;
        }
        CGVirtualDisplayDescriptor *descriptor = [descriptorClass new];
        descriptor.queue = dispatch_queue_create("io.github.harryhuang0719.oink-h.virtual-display", DISPATCH_QUEUE_SERIAL);
        descriptor.name = @"Oink-H Virtual Display";
        descriptor.maxPixelsWide = OinkMaxSide;
        descriptor.maxPixelsHigh = OinkMaxSide;
        // About 110 points per inch: macOS uses the physical size for its default scaling.
        descriptor.sizeInMillimeters = CGSizeMake(width * 25.4 / 110.0, height * 25.4 / 110.0);
        descriptor.vendorID = OinkDisplayVendor;
        descriptor.productID = OinkDisplayModel;
        // A stable serial per peer keeps the display UUID, and its per-screen state, stable.
        descriptor.serialNum = serial;
        CGVirtualDisplay *display = [[displayClass alloc] initWithDescriptor:descriptor];
        if (!display || display.displayID == 0) { set_error(error, @"the extended display could not be created"); return NULL; }
        OinkVirtualScreen *screen = [OinkVirtualScreen new];
        screen.display = display;
        screen.displayID = display.displayID;
        *displayID = screen.displayID;
        return (__bridge_retained void *)screen;
    }
}

int32_t oink_vdisplay_set_mode(void *handle, uint32_t width, uint32_t height, uint32_t density, uint32_t hz, char **error) {
    @autoreleasepool {
        OinkVirtualScreen *screen = (__bridge OinkVirtualScreen *)handle;
        if (!screen || !valid_points(width, height) || (density != 1 && density != 2) || !valid_fps(hz)
            || !oink_video_valid_pixels(width * density, height * density)) {
            set_error(error, @"invalid virtual display mode"); return ModeFailed;
        }
        if (screen.refreshRate) {
            __block BOOL dedicated = NO, matches = NO;
            if (!on_main(2.0, ^{
                dedicated = display_dedicated(screen.displayID);
                matches = dedicated && [screen matchesWidth:width height:height density:density hz:hz];
            }) || !dedicated) {
                set_error(error, NOT_DEDICATED);
                return ModeFailed;
            }
            if (matches) return ModeApplied;
        }
        return [screen setWidth:width height:height density:density hz:hz error:error];
    }
}

bool oink_vdisplay_keeps_awake(void *handle) {
    OinkVirtualScreen *screen = (__bridge OinkVirtualScreen *)handle;
    return screen && screen.awake != kIOPMNullAssertionID;
}

OinkRect oink_vdisplay_bounds(uint32_t displayID) {
    __block OinkRect result = { 0, 0, 0, 0 };
    on_main(2.0, ^{
        if (CGDisplayIsActive(displayID) != 1) return;
        CGRect b = CGDisplayBounds(displayID);
        result = (OinkRect){ b.origin.x, b.origin.y, b.size.width, b.size.height };
    });
    return result;
}

// The owner has verified the mode. The host's Quartz cache can still hold
// the previous bounds AND mode, even after a successful resize. Re-publish
// once on this transition only, never while merely reading the arrangement.
// -1: not observed; 0: standard panel mode but Quartz reports an unknown
// clock. Only a positive result establishes the requested refresh rate.
int32_t oink_vdisplay_host_mode(uint32_t displayID, uint32_t width, uint32_t height, uint32_t density, uint32_t hz, bool refresh) {
    __block int32_t observed = -1;
    BOOL done = on_main(2.0, ^{
        if (!display_dedicated(displayID)) return;
        CGRect b = CGDisplayBounds(displayID);
        CGDisplayModeRef mode = CGDisplayCopyDisplayMode(displayID);
        if (b.size.width == width && b.size.height == height && mode_matches(mode, width, height, density, hz))
            observed = (int32_t)lround(CGDisplayModeGetRefreshRate(mode));
        if (mode) CGDisplayModeRelease(mode);
        if (observed < 0 && refresh) publish_modes(displayID);
    });
    return done ? observed : -1;
}

// The extended display's rectangle shares no area with any other screen's;
// a mirror has the same rectangle as the screen it mirrors.
bool oink_vdisplay_rect_clear(OinkRect own, const OinkRect *others, uint32_t count) {
    CGRect mine = CGRectMake(own.x, own.y, own.width, own.height);
    for (uint32_t i = 0; i < count; i++) {
        CGRect shared = CGRectIntersection(mine, CGRectMake(others[i].x, others[i].y, others[i].width, others[i].height));
        if (!CGRectIsNull(shared) && shared.size.width > 0 && shared.size.height > 0) return false;
    }
    return true;
}

// Whether a window's current frame still belongs to the extended display.
bool oink_vdisplay_window_on(OinkRect window, OinkRect display) {
    return CGRectContainsPoint(CGRectMake(display.x, display.y, display.width, display.height),
                               CGPointMake(window.x + window.width / 2, window.y + window.height / 2));
}

// Main thread only. True only for Oink-H’s own extended display while it shows
// nothing but itself: not mirrored either way and not overlapping another
// screen. Anything else could put the real desktop in the picture, or make
// "windows on the extended display" include windows on a physical screen.
static BOOL display_dedicated(CGDirectDisplayID display) {
    if (display == 0 || CGDisplayVendorNumber(display) != OinkDisplayVendor || CGDisplayModelNumber(display) != OinkDisplayModel
        || CGDisplayIsActive(display) != 1 || CGDisplayIsInMirrorSet(display)
        || CGDisplayMirrorsDisplay(display) != kCGNullDirectDisplay) return NO;
    CGRect own = CGDisplayBounds(display);
    if (!valid_rect(own)) return NO;
    CGDirectDisplayID ids[32];
    uint32_t n = 0, count = 0;
    if (CGGetOnlineDisplayList(32, ids, &n) != kCGErrorSuccess || n == 32) return NO;
    // A query for a removed ID can return -1, not false. Require the actual
    // display to occur in a complete list before trusting its cached bounds.
    BOOL present = NO;
    OinkRect others[32];
    for (uint32_t i = 0; i < n; i++) {
        if (ids[i] == display) { present = YES; continue; }
        if (CGDisplayMirrorsDisplay(ids[i]) == display) return NO;
        CGRect b = CGDisplayBounds(ids[i]);
        others[count++] = (OinkRect){ b.origin.x, b.origin.y, b.size.width, b.size.height };
    }
    return present && oink_vdisplay_rect_clear((OinkRect){ own.origin.x, own.origin.y, own.size.width, own.size.height }, others, count);
}

// Off the main thread. An unanswered check counts as not dedicated. The block
// writes only storage it owns, so a late run after the timeout is harmless.
bool oink_vdisplay_is_dedicated(uint32_t displayID) {
    __block bool dedicated = false;
    return on_main(2.0, ^{ dedicated = display_dedicated(displayID); }) && dedicated;
}

// A cursor snapshot never includes a position on another display, including
// during a reconfiguration while the source still holds its previous bounds.
// -1 means unreadable, 0 means hidden, and 1 means the position was written.
int oink_video_cursor_position(uint32_t display, OinkVideoGeometry geometry, double *x, double *y) {
    CGRect bounds = CGDisplayBounds(display);
    CGRect expected = CGRectMake(geometry.x, geometry.y, geometry.width_points, geometry.height_points);
    if (CGDisplayIsActive(display) != 1 || CGDisplayIsInMirrorSet(display) || !CGRectEqualToRect(bounds, expected)) return 0;
    CGEventRef event = CGEventCreate(NULL);
    if (!event) return -1;
    CGPoint point = CGEventGetLocation(event);
    CFRelease(event);
    if (!isfinite(point.x) || !isfinite(point.y)) return -1;
    if (!CGRectContainsPoint(bounds, point)) return 0;
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
    // An application hid the cursor. The caller does not ask at all while a
    // KVM handoff keeps the Mac cursor hidden.
    if (!CGCursorIsVisible()) return 0;
#pragma clang diagnostic pop
    *x = point.x;
    *y = point.y;
    return 1;
}

// currentCursor is specific to this process. The system query also returns
// cursor images set by the applications displayed on the extended screen.
static NSCursor *system_cursor(void) {
#pragma clang diagnostic push
#pragma clang diagnostic ignored "-Wdeprecated-declarations"
    return [NSCursor currentSystemCursor];
#pragma clang diagnostic pop
}

bool oink_video_cursor_available(void) {
    @autoreleasepool {
        NSImage *image = system_cursor().image;
        return image.isValid && [image CGImageForProposedRect:NULL context:nil hints:nil] != NULL;
    }
}

bool oink_video_cursor_bitmap(double scale, uint8_t *pixels, size_t capacity,
                              uint16_t *width, uint16_t *height, uint16_t *hot_x, uint16_t *hot_y) {
    @autoreleasepool {
        NSCursor *cursor = system_cursor();
        NSImage *image = cursor.image;
        NSSize size = image.size;
        NSPoint hotspot = cursor.hotSpot;
        if (!image.isValid || !isfinite(size.width) || !isfinite(size.height) || size.width <= 0 || size.height <= 0
            || !isfinite(hotspot.x) || !isfinite(hotspot.y) || !isfinite(scale) || scale <= 0) return false;

        const double max_dimension = 64.0;
        scale = fmin(scale, max_dimension / fmax(size.width, size.height));
        uint16_t w = (uint16_t)fmax(1.0, fmin(max_dimension, ceil(size.width * scale)));
        uint16_t h = (uint16_t)fmax(1.0, fmin(max_dimension, ceil(size.height * scale)));
        size_t stride = (size_t)w * 4;
        if (capacity < stride * h) return false;
        NSRect proposed = NSMakeRect(0, 0, w, h);
        CGImageRef bitmap = [image CGImageForProposedRect:&proposed context:nil hints:nil];
        if (!bitmap) return false;

        CGColorSpaceRef srgb = CGColorSpaceCreateWithName(kCGColorSpaceSRGB);
        if (!srgb) return false;
        CGContextRef context = CGBitmapContextCreate(pixels, w, h, 8, stride, srgb,
            kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little);
        CGColorSpaceRelease(srgb);
        if (!context) return false;
        CGRect rect = CGRectMake(0, 0, w, h);
        CGContextClearRect(context, rect);
        CGContextSetInterpolationQuality(context, kCGInterpolationHigh);
        CGContextDrawImage(context, rect, bitmap);
        CGContextRelease(context);
        *width = w;
        *height = h;
        *hot_x = (uint16_t)fmin(w - 1, fmax(0, round(hotspot.x * scale)));
        *hot_y = (uint16_t)fmin(h - 1, fmax(0, round(hotspot.y * scale)));
        return true;
    }
}

// Where a window from the extended display lands in the destination's visible
// area: the same offset from the top-left corner, shrunk and pulled in to fit.
OinkRect oink_vdisplay_return_frame(OinkRect window, OinkRect from, OinkRect to) {
    double width = fmin(window.width, to.width), height = fmin(window.height, to.height);
    double dx = fmax(0, fmin(window.x - from.x, to.width - width));
    double dy = fmax(0, fmin(window.y - from.y, to.height - height));
    return (OinkRect){ to.x + dx, to.y + dy, width, height };
}

// The extended display's rectangle and the main display's area below the menu
// bar and beside the Dock, in global points (another physical display if the
// extended one was made main). Only while the extended display is dedicated.
// The main-thread block fills its own storage; the caller copies it out only
// after the block has finished, never after a timeout.
static BOOL return_plan(CGDirectDisplayID source, CGRect *from, CGRect *to) {
    __block CGRect own = CGRectNull, visible = CGRectNull;
    __block BOOL ready = NO;
    BOOL done = on_main(1.0, ^{
        if (!display_dedicated(source)) return;
        CGDirectDisplayID ids[32];
        uint32_t n = 0;
        if (CGGetOnlineDisplayList(32, ids, &n) != kCGErrorSuccess) return;
        CGDirectDisplayID target = CGMainDisplayID();
        if (extension_display(target)) {
            target = 0;
            for (uint32_t i = 0; i < n && !target; i++)
                if (!extension_display(ids[i]) && CGDisplayIsActive(ids[i]) == 1) target = ids[i];
        }
        if (!target) return;
        own = CGDisplayBounds(source);
        visible = CGDisplayBounds(target);
        NSArray<NSScreen *> *screens = NSScreen.screens;
        double primary = screens.count ? screens[0].frame.size.height : 0;
        for (NSScreen *screen in screens) {
            if ([screen.deviceDescription[@"NSScreenNumber"] unsignedIntValue] != target) continue;
            NSRect area = screen.visibleFrame;
            visible = CGRectMake(area.origin.x, primary - area.origin.y - area.size.height, area.size.width, area.size.height);
        }
        ready = valid_rect(own) && valid_rect(visible);
    });
    if (!done || !ready) return NO;
    *from = own;
    *to = visible;
    return YES;
}

// Accessibility messaging limits while windows return. Timeouts apply per
// element (an application's does not carry over to its windows), so each one
// gets its own; the whole pass has a budget, after which the display is
// released anyway and macOS relocates what is left.
static const float OinkReturnElementTimeout = 0.25f;
static const CFAbsoluteTime OinkReturnBudget = 3.0;

enum { OinkReturnDone = 0, OinkReturnNotDedicated = 1, OinkReturnOutOfTime = 2, OinkReturnSkipped = 3 };

// Brings ordinary windows on the extended display back to the main display
// before it is removed. Best effort: windows Accessibility cannot move (full
// screen, panels, no permission, unresponsive applications) are left to macOS,
// which relocates whatever remains when the display goes away. Oink's own
// windows are left to macOS too: messaging this process from here could wait on
// it. Never runs on the main thread, where an unresponsive application would
// stall the interface.
int32_t oink_vdisplay_return_windows(uint32_t displayID, uint32_t *moved, uint32_t *left) {
    @autoreleasepool {
        *moved = 0; *left = 0;
        OinkGetWindow getWindow = window_id_function();
        if ([NSThread isMainThread] || !displayID || !getWindow || !AXIsProcessTrusted()) return OinkReturnSkipped;
        CFAbsoluteTime deadline = CFAbsoluteTimeGetCurrent() + OinkReturnBudget;
        CGRect from = CGRectZero, to = CGRectZero;
        if (!return_plan(displayID, &from, &to)) return OinkReturnNotDedicated;
        NSArray *records = CFBridgingRelease(CGWindowListCopyWindowInfo(
            kCGWindowListOptionAll | kCGWindowListExcludeDesktopElements, kCGNullWindowID));
        NSMutableDictionary<NSNumber *, NSMutableSet<NSNumber *> *> *byProcess = [NSMutableDictionary dictionary];
        for (NSDictionary *record in records) {
            CGRect frame = CGRectZero;
            pid_t pid = [record[(id)kCGWindowOwnerPID] intValue];
            if ([record[(id)kCGWindowLayer] intValue] != 0 || pid <= 0 || pid == getpid() || !record_rect(record, &frame)
                || !CGRectContainsPoint(from, CGPointMake(CGRectGetMidX(frame), CGRectGetMidY(frame)))) continue;
            NSMutableSet *ids = byProcess[@(pid)] ?: (byProcess[@(pid)] = [NSMutableSet set]);
            [ids addObject:record[(id)kCGWindowNumber]];
        }
        OinkRect source = { from.origin.x, from.origin.y, from.size.width, from.size.height };
        OinkRect destination = { to.origin.x, to.origin.y, to.size.width, to.size.height };
        int32_t outcome = OinkReturnDone;
        for (NSNumber *pid in byProcess) {
            NSMutableSet<NSNumber *> *ids = byProcess[pid];
            // The arrangement may have changed since the snapshot: once the
            // display is mirrored or overlaps a screen, touch nothing more.
            if (outcome == OinkReturnDone && CFAbsoluteTimeGetCurrent() >= deadline) outcome = OinkReturnOutOfTime;
            if (outcome == OinkReturnDone && !return_plan(displayID, &from, &to)) outcome = OinkReturnNotDedicated;
            if (outcome != OinkReturnDone) { *left += (uint32_t)ids.count; continue; }
            // Judge and place this application's windows with the arrangement just read.
            source = (OinkRect){ from.origin.x, from.origin.y, from.size.width, from.size.height };
            destination = (OinkRect){ to.origin.x, to.origin.y, to.size.width, to.size.height };
            AXUIElementRef app = AXUIElementCreateApplication(pid.intValue);
            AXUIElementSetMessagingTimeout(app, OinkReturnElementTimeout);
            CFArrayRef windows = copy_ax_windows(app);
            for (id candidate in (__bridge NSArray *)windows) {
                if (CFAbsoluteTimeGetCurrent() >= deadline) { outcome = OinkReturnOutOfTime; break; }
                AXUIElementRef window = (__bridge AXUIElementRef)candidate;
                AXUIElementSetMessagingTimeout(window, OinkReturnElementTimeout);
                CGWindowID windowID = 0;
                if (getWindow(window, &windowID) != kAXErrorSuccess || ![ids containsObject:@(windowID)]) continue;
                [ids removeObject:@(windowID)];
                CGRect frame = CGRectZero;
                if (ax_bool(window, CFSTR("AXFullScreen")) || !ax_movable_frame(window, &frame)) { (*left)++; continue; }
                // The snapshot is only a candidate list: a window dragged back to
                // a physical screen since then stays exactly where it is.
                OinkRect current = { frame.origin.x, frame.origin.y, frame.size.width, frame.size.height };
                if (!oink_vdisplay_window_on(current, source)) continue;
                OinkRect target = oink_vdisplay_return_frame(current, source, destination);
                if (ax_set_frame(window, CGRectMake(target.x, target.y, target.width, target.height))) (*moved)++;
                else (*left)++;
            }
            *left += (uint32_t)ids.count;
            if (windows) CFRelease(windows);
            CFRelease(app);
        }
        return outcome;
    }
}

void oink_vdisplay_destroy(void *handle) {
    @autoreleasepool {
        OinkVirtualScreen *screen = (__bridge_transfer OinkVirtualScreen *)handle;
        [screen allowSleep];
        // Also exit the owner process: after a mode change WindowServer can
        // keep a virtual display online past the final ARC release.
        screen.display = nil;
    }
}

#include "window_tools.inc"

// ───────────── Display capture and encoding ─────────────

typedef struct {
    OinkVideoGeometry geometry;
    uint64_t pts_us;
    uint64_t duration_us;
    uint64_t captured_us; // WindowServer uptime; zero for a retained or untimed image.
    uint64_t viewerEpoch;
} OinkFrameContext;

// Capture and encode independently of the virtual display's refresh. A static
// screen repeats its last picture at a low rate so the receiver stays live.
static const uint64_t OinkIdleRepeatUs = 250000;

// Geometry and frame rate can arrive as two ordered configuration changes.
// Keep even the intermediate combination within level 5.2.
uint32_t oink_video_capped_fps(uint32_t width, uint32_t height, uint32_t fps) {
    if (!valid_fps(fps) || !oink_video_valid_pixels(width, height)) return 0;
    uint32_t blocks = ((width + 15) / 16) * ((height + 15) / 16);
    uint32_t limit = 2073600 / blocks;
    return fps < limit ? fps : limit;
}

// Admit slightly early arrivals while keeping the established 2.5 ms allowance
// at 60 Hz. The allowance scales down to 625 us at 240 Hz.
static uint64_t min_frame_us(uint32_t fps) {
    return 1000000 / fps - 150000 / fps;
}

static uint64_t late_frame_us(uint32_t fps) {
    return 300000 / fps;
}

typedef struct {
    uint64_t slot;    // Nominal slot to commit only after a successful submission.
    uint64_t retryAt; // Absolute deadline for the latest picture if slot is zero.
} OinkFreshPlan;

// One decision for a fresh arrival, a delayed retry, or a freed encoder slot.
// Only the pacing clock is corrected; the codec and input timing keep real times.
OinkFreshPlan oink_video_plan_fresh(uint32_t clock, uint32_t fps, uint64_t now,
                                    uint64_t previous, uint64_t submitted) {
    if (!valid_fps(fps)) return (OinkFreshPlan){0};
    uint64_t period = 1000000 / fps;
    bool aligned = clock > fps && clock % fps == 0;
    // An oversampled panel can deliver a cluster after missing one whole
    // deadline. Preserve at most one period of phase, never a queue of frames.
    // On that path measure a real pause from the last actual submission.
    // A late nominal slot must not make a second short gap look like idle.
    if (!previous || (aligned ? now >= submitted + 3 * period : now >= previous + 2 * period))
        return (OinkFreshPlan){ .slot = now };

    uint64_t early = previous + min_frame_us(fps);
    uint64_t roundedUp = previous + (1000000 + fps - 1) / fps;
    // During recovery shorten a gap by at most a third of a frame (one
    // panel tick at 180 -> 60). Keep the ordinary jitter window otherwise.
    uint64_t gap = aligned ? 2000000 / (3 * fps) : min_frame_us(fps) - late_frame_us(fps);
    if (now < early || now < submitted + gap) {
        // A new panel picture can use the short gap above. For an older
        // retained picture, wait at least 3/4 period to avoid compressing
        // consecutive timer retries. A live callback can still beat the timer.
        uint64_t retry = aligned ? MAX(roundedUp, submitted + 750000 / fps) : MAX(early, submitted + gap);
        return (OinkFreshPlan){ .retryAt = retry };
    }
    // Choose floor or ceil from the observed clock instead of subtracting
    // 2/3 us every 60 Hz tick. Do not shift phase by the callback's lateness.
    uint64_t next = previous + period;
    if (now > next) next = MAX(roundedUp, now - period);
    return (OinkFreshPlan){ .slot = next };
}

typedef struct {
    uint32_t targetFps;
    uint32_t captureFps;
    bool updateStream;
} OinkCapturePlan;

// A 30 fps SCK interval (even with the early-arrival allowance) admits only
// every other 60 Hz refresh. Never lower the stream's clock on an encoder
// downshift, nor on a simultaneous cursor/size change. Only pace the codec.
OinkCapturePlan oink_video_capture_plan(uint32_t width, uint32_t height, uint32_t requested,
                                       uint32_t appliedCaptureFps, bool formatChanged) {
    uint32_t target = oink_video_capped_fps(width, height, requested);
    if (!target) return (OinkCapturePlan){0};
    uint32_t minimum = target == OinkFallbackPanelHz ? OinkNativeCaptureHz : MAX(target, OinkFallbackPanelHz);
    uint32_t clock = MAX(appliedCaptureFps, minimum);
    return (OinkCapturePlan){ target, clock, formatChanged || clock != appliedCaptureFps };
}

// A fresh object for every update: never mutate the configuration currently
// owned by the stream. Publish the new clock only on successful completion.
static SCStreamConfiguration *stream_configuration(OinkVideoGeometry geometry, uint32_t clock, BOOL showsCursor) {
    SCStreamConfiguration *configuration = [SCStreamConfiguration new];
    configuration.width = geometry.width; configuration.height = geometry.height;
    // At double cadence let WindowServer deliver on native refresh. A second
    // independent throttle here skips slightly early updates. Only encodeLatest
    // controls the output rate. Leave the legacy capture path bounded.
    BOOL nativeCadence = clock >= OinkNativeCaptureHz;
    configuration.minimumFrameInterval = nativeCadence ? kCMTimeZero : CMTimeMake(2, (int32_t)clock * 3);
    configuration.pixelFormat = kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
    // The viewer shows the levels as they are. Asked for ITU-R 709, macOS
    // rewrites them for a display with a steeper curve: a grey of 21 left
    // here as 33, so dark windows looked washed out on the other computer.
    configuration.colorSpaceName = kCGColorSpaceSRGB;
    configuration.colorMatrix = kCVImageBufferYCbCrMatrix_ITU_R_709_2;
    // SCK surface pool, not a FIFO of video to transmit. Allow for two VT
    // submissions in flight plus the latest retained picture and compositor.
    configuration.queueDepth = nativeCadence ? 5 : 3;
    configuration.showsCursor = showsCursor;
    configuration.capturesAudio = NO;
    configuration.streamName = @"Oink-H Extended Display";
    return configuration;
}

// Owned by the capture queue. Keep the true display time with the retained
// surface through pacing retries; neither submission nor output is capture.
typedef struct {
    uint64_t newest, eligibleSince, pending, lastDisplayUs;
    bool fresh;
} OinkPictureClock;

void oink_video_picture_reset(OinkPictureClock *clock, uint64_t since) {
    clock->eligibleSince = since;
    clock->pending = 0;
    clock->lastDisplayUs = 0;
    clock->fresh = false;
}

bool oink_video_picture_arrived(OinkPictureClock *clock, uint64_t displayTime, uint64_t arrival) {
    // An untimed picture is still usable, but cannot erase the dedup watermark.
    if (displayTime && displayTime <= clock->newest) return false;
    if (displayTime) clock->newest = displayTime;
    // On a virtual panel the scheduled scanout can be *after* the SCK
    // callback. Input received in between cannot have caused this picture.
    // Use the raw display clock for ordering but fence input at receipt.
    uint64_t observed = MIN(displayTime, arrival);
    clock->pending = observed >= clock->eligibleSince ? observed : 0;
    clock->fresh = true;
    return true;
}

static uint64_t ticks_to_us(uint64_t ticks, uint32_t numer, uint32_t denom) {
    return (uint64_t)((__uint128_t)ticks * numer / ((uint64_t)denom * 1000));
}

uint64_t oink_video_picture_submitted(OinkPictureClock *clock, uint32_t numer, uint32_t denom) {
    if (!clock->fresh) return 0;
    clock->fresh = false;
    // SCStreamFrameInfoDisplayTime uses mach_absolute_time ticks. Convert once
    // to CGEvent's raw uptime; defer the 32-bit wrap until after the FFI.
    if (!clock->pending || !denom) return 0;
    return ticks_to_us(clock->pending, numer, denom);
}

// Cumulative, monotonic counts; Rust turns them into per-window rates.
typedef struct {
    uint64_t screen_frames;   // new screen pictures accepted from ScreenCaptureKit
    uint64_t submitted;       // pictures handed to the encoder (includes repeats)
    uint64_t repeated;        // idle repeats of an unchanged picture
    uint64_t encoded;         // encoded frames delivered to the sender
    uint64_t encoder_dropped; // frames the encoder dropped or failed
    uint64_t encoder_busy;    // new pictures that waited because two were in flight
    uint64_t sps_level;       // level_idc of the latest encoded SPS (0 before the first)
    uint64_t target_bps;      // current AverageBitRate accepted by VideoToolbox
    uint64_t target_fps;      // cadence of the stream, independent of the display
    uint64_t encode_time_us;  // submission to output, for delivered frames
    uint64_t panel_hz;        // verified Quartz mode, zero if unknown
    uint64_t intervals, interval_us, gaps_over_25ms;
    uint64_t callback_samples, callback_us;
} OinkVideoCounters;

// Count new pictures independently of submissions. The clock pair is in
// uptime microseconds. Missing timestamps, long idle periods and resets break
// the interval chain. An early scanout prediction is not a callback delay.
void oink_video_measure_picture(OinkPictureClock *clock, OinkVideoCounters *out, uint64_t display, uint64_t arrival) {
    out->screen_frames++;
    uint64_t previous = clock->lastDisplayUs;
    clock->lastDisplayUs = display;
    if (!display) return;
    if (previous && display > previous && display - previous <= 125000) {
        uint64_t interval = display - previous;
        out->intervals++;
        out->interval_us += interval;
        if (interval > 25000) out->gaps_over_25ms++;
    }
    if (arrival >= display && arrival - display <= 60000000) {
        out->callback_samples++;
        out->callback_us += arrival - display;
    }
}

@interface OinkDisplayCapture : NSObject <SCStreamOutput, SCStreamDelegate> {
@public
    atomic_bool stopping;
    atomic_bool forceKeyframe;
    // Odd while minimized. Reject late hardware callbacks even across a fast
    // hide/show. Independent of the security hold during display changes.
    atomic_uint_fast64_t viewerEpoch;
    // Capture queue only. A requested restore is not ready until that queue
    // has invalidated the hidden picture's timing and requested a new IDR.
    uint64_t readyViewerEpoch;
    atomic_uint inFlight;
    atomic_bool waitingForSlot;
    atomic_bool failed;
    /// Frames are dropped while the display arrangement changes and until it
    /// is confirmed that the captured display is still a dedicated extended one.
    atomic_bool held;
    atomic_bool checking;
    atomic_bool configuring, changingFormat;
    atomic_uint_fast64_t encoderDropped, encoderBusy, spsLevel;
    atomic_uint_fast64_t targetBps, targetFps;
    atomic_uint panelHz;
    // Publish each count together with its sum/subset. Never hold this
    // across native calls, dispatch, or a callback into the Rust sender.
    os_unfair_lock countersLock;
    OinkVideoCounters totals;
    OinkPictureClock picture;
    mach_timebase_info_data_t timebase;
}
@property dispatch_queue_t queue;
@property dispatch_queue_t configurationQueue;
/// Published by the main-thread display guard. A reader on the input path
/// must never dispatch synchronously to AppKit during a layout transaction.
@property (atomic, assign) CGRect confirmedBounds;
@property dispatch_source_t timer;
@property SCStream *stream;
@property SCStreamConfiguration *configuration;
@property NSLock *callbackLock;
@property void *callbackContext;
@property OinkVideoFrame onFrame;
@property OinkVideoError onError;
@property VTCompressionSessionRef encoder;
/// Owned by the capture queue. Survives encoder replacement on a resize.
@property uint32_t bitratePercent;
@property uint32_t requestedFps;
/// Last applied SCK clock, independent of whether an encoder exists.
@property uint32_t captureFps;
/// Largest cadence for which this encoder and its SPS were configured.
@property uint32_t encoderCeiling;
@property BOOL boundedEncoder;
@property CVPixelBufferRef latest;
@property OinkVideoGeometry geometry;
@property BOOL started;
/// A cursor-mode change also invalidates frames already queued by ScreenCaptureKit.
@property uint64_t earliestDisplayTime;
@property CMTime lastPTS;
/// Last reserved slot for a new picture. Keepalives only advance lastPTS.
@property uint64_t freshSlotUs;
@property uint64_t freshSubmittedUs;
/// A queued pacing retry only belongs to the slot that scheduled it.
@property uint64_t retrySlotUs;
/// The fresh picture was already counted as waiting for the encoder.
@property BOOL waited;
@property CGDirectDisplayID displayID;
@property NSUInteger ticks;
/// Registered for display reconfiguration; kept alive by its unregistration.
@property id displayGuard;
- (instancetype)initWithGeometry:(OinkVideoGeometry)geometry fps:(uint32_t)fps;
- (void)report:(NSString *)message;
- (void)holdFrames;
- (void)verifyDisplay:(BOOL)release;
- (BOOL)makeEncoder:(NSString **)error;
- (void)encodeLatest;
- (NSString *)configureGeometry:(const OinkVideoGeometry *)geometry embeddedCursor:(NSNumber *)embeddedCursor fps:(uint32_t)fps;
- (void)cleanup;
- (void)stop;
- (void)encoded:(CMSampleBufferRef)sample status:(OSStatus)status flags:(VTEncodeInfoFlags)flags context:(OinkFrameContext *)context;
@end

static void encoded_callback(void *output, void *source, OSStatus status, VTEncodeInfoFlags flags, CMSampleBufferRef sample) {
    @autoreleasepool {
        OinkDisplayCapture *capture = (__bridge OinkDisplayCapture *)output;
        [capture encoded:sample status:status flags:flags context:(OinkFrameContext *)source];
        atomic_fetch_sub(&capture->inFlight, 1);
        free(source);
        // A fresh picture can use either slot. A requested IDR of a retained
        // surface must wait for the last outstanding encode, not the next tick.
        if (atomic_load(&capture->waitingForSlot) && atomic_exchange(&capture->waitingForSlot, false)) {
            dispatch_async(capture.queue, ^{
                if (capture->picture.fresh || atomic_load(&capture->forceKeyframe)) [capture encodeLatest];
            });
        }
    }
}

// Also exercised by the Rust native timing regression without capturing a screen.
uint64_t oink_video_frame_duration(uint64_t pts_us, uint64_t previous_us, uint32_t fps) {
    if (!valid_fps(fps)) return 0;
    if (previous_us == 0 || pts_us <= previous_us || pts_us - previous_us > 1000000) return 1000000 / fps;
    return pts_us - previous_us;
}

bool oink_video_repeat_due(uint64_t elapsed_us, uint32_t in_flight, bool keyframe) {
    return !in_flight && (keyframe || elapsed_us >= OinkIdleRepeatUs);
}

// Preserve the 60 fps desktop budget. Additional inter frames have less
// motion between them, so charge half the per-frame budget above 60 fps.
int64_t oink_video_bitrate(uint32_t width, uint32_t height, uint32_t percent, uint32_t fps) {
    if (percent < 50 || percent > 100 || !valid_fps(fps)) return 0;
    double weighted = fps > 60 ? 60 + (fps - 60) * 0.5 : fps;
    double bits = (double)width * (double)height * weighted / 8;
    double ceiling = fps > 60 ? fmin(60000000.0, 45000000.0 + (fps - 60) * 250000.0) : 45000000.0;
    int64_t full = (int64_t)fmin(ceiling, fmax(6000000.0, bits));
    return full * percent / 100;
}

static BOOL valid_geometry(OinkVideoGeometry g) {
    return g.revision > 0 && valid_rect(CGRectMake(g.x, g.y, g.width_points, g.height_points))
        && oink_video_valid_pixels(g.width, g.height) && g.width % 2 == 0 && g.height % 2 == 0;
}

// Display reconfiguration callbacks hold the capture as soon as a change
// begins (before mirroring or a move can reach the picture) and verify the
// display once it completes. The guard only weakly refers to the capture.
@interface OinkDisplayGuard : NSObject
@property (weak) OinkDisplayCapture *capture;
@end
@implementation OinkDisplayGuard
@end
static void display_reconfigured(__unused CGDirectDisplayID display, CGDisplayChangeSummaryFlags flags, void *info) {
    OinkDisplayCapture *capture = ((__bridge OinkDisplayGuard *)info).capture;
    if (!capture) return;
    if (flags & kCGDisplayBeginConfigurationFlag) { [capture holdFrames]; return; }
    __weak OinkDisplayCapture *weak = capture;
    dispatch_block_t verify = ^{ [weak verifyDisplay:YES]; };
    if ([NSThread isMainThread]) verify(); else dispatch_async(dispatch_get_main_queue(), verify);
}

@implementation OinkDisplayCapture
- (instancetype)initWithGeometry:(OinkVideoGeometry)geometry fps:(uint32_t)fps {
    self = [super init];
    if (self) {
        atomic_init(&stopping, false); atomic_init(&forceKeyframe, true); atomic_init(&inFlight, 0); atomic_init(&failed, false);
        atomic_init(&waitingForSlot, false);
        // Held until the display is confirmed dedicated after the reconfiguration
        // callback is registered; no sample reaches the encoder before that.
        atomic_init(&held, true); atomic_init(&checking, false);
        atomic_init(&viewerEpoch, 0);
        atomic_init(&configuring, false); atomic_init(&changingFormat, false);
        countersLock = OS_UNFAIR_LOCK_INIT;
        atomic_init(&panelHz, 0);
        atomic_init(&encoderDropped, 0); atomic_init(&encoderBusy, 0); atomic_init(&spsLevel, 0);
        atomic_init(&targetBps, 0);
        OinkCapturePlan plan = oink_video_capture_plan(geometry.width, geometry.height, fps, 0, false);
        atomic_init(&targetFps, plan.targetFps);
        _geometry = geometry;
        _requestedFps = fps;
        _captureFps = plan.captureFps;
        _configuration = stream_configuration(geometry, plan.captureFps, YES);
        mach_timebase_info(&timebase);
        _bitratePercent = 100;
        dispatch_queue_attr_t delivery = dispatch_queue_attr_make_with_qos_class(DISPATCH_QUEUE_SERIAL, QOS_CLASS_USER_INITIATED, 0);
        _queue = dispatch_queue_create("io.github.harryhuang0719.oink-h.display-capture", delivery);
        _configurationQueue = dispatch_queue_create("io.github.harryhuang0719.oink-h.display-configuration", DISPATCH_QUEUE_SERIAL);
        _callbackLock = [NSLock new];
        _lastPTS = kCMTimeInvalid;
    }
    return self;
}
- (void)report:(NSString *)message {
    if (atomic_exchange(&failed, true)) return;
    [self.callbackLock lock];
    if (self.onError && !atomic_load(&stopping)) self.onError(self.callbackContext, message.UTF8String);
    [self.callbackLock unlock];
}
- (void)holdFrames {
    atomic_store(&held, true);
    dispatch_async(self.queue, ^{ [self pauseFrames]; });
}
// Main thread only. A display that is no longer dedicated ends the capture;
// only the end of a reconfiguration may release a hold set at its beginning.
- (void)verifyDisplay:(BOOL)release {
    if (atomic_load(&stopping) || atomic_load(&failed)) return;
    if (display_dedicated(self.displayID)) {
        self.confirmedBounds = CGDisplayBounds(self.displayID);
        if (release) {
            atomic_store(&panelHz, panel_refresh(self.displayID));
            atomic_store(&held, false);
        }
        return;
    }
    [self holdFrames];
    [self report:NOT_DEDICATED];
}
- (void)clearLatest {
    if (self.latest) { CVPixelBufferRelease(self.latest); self.latest = NULL; }
}
- (void)pauseFrames {
    [self clearLatest];
    oink_video_picture_reset(&picture, mach_absolute_time());
    self.lastPTS = kCMTimeInvalid;
    self.freshSlotUs = 0;
    self.retrySlotUs = 0;
    atomic_store(&forceKeyframe, true);
}
- (void)clearEncoder {
    if (self.encoder) {
        VTCompressionSessionCompleteFrames(self.encoder, kCMTimeInvalid);
        VTCompressionSessionInvalidate(self.encoder);
        CFRelease(self.encoder);
        self.encoder = NULL;
        atomic_store(&targetBps, 0);
    }
}
typedef NS_ENUM(NSUInteger, OinkRateControl) {
    OinkRateControlBounded,
    OinkRateControlLowLatency,
    OinkRateControlDefault,
};
static OSStatus set_burst_limit(VTCompressionSessionRef encoder, int64_t bitrate, uint32_t percent) {
    // DataRateLimits is bytes per window, not the average bit rate. Leave
    // room for an IDR, but trim burst headroom from 100% to 33% under pressure.
    int64_t peakBps = percent < 100 ? 4 * bitrate / 3 : 2 * bitrate;
    NSArray *limits = @[@(peakBps / 8), @1.0];
    return VTSessionSetProperty(encoder, kVTCompressionPropertyKey_DataRateLimits, (__bridge CFArrayRef)limits);
}
- (BOOL)prepareEncoderWithRateControl:(OinkRateControl)mode error:(NSString **)error {
    NSMutableDictionary *specification = [@{
        (id)kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder: @YES
    } mutableCopy];
    if (mode == OinkRateControlLowLatency) {
        specification[(id)kVTVideoEncoderSpecification_EnableLowLatencyRateControl] = @YES;
    }
    VTCompressionSessionRef encoder = NULL;
    OSStatus status = VTCompressionSessionCreate(kCFAllocatorDefault, self.geometry.width, self.geometry.height,
        kCMVideoCodecType_H264, (__bridge CFDictionaryRef)specification, NULL, NULL,
        encoded_callback, (__bridge void *)self, &encoder);
    if (status != noErr || !encoder) {
        *error = [NSString stringWithFormat:@"hardware H.264 encoder is unavailable (%d)", (int)status]; return NO;
    }
    uint32_t fps = (uint32_t)atomic_load(&targetFps);
    int64_t bitrate = oink_video_bitrate(self.geometry.width, self.geometry.height, self.bitratePercent, fps);
    NSDictionary *properties = @{
        (id)kVTCompressionPropertyKey_RealTime: @YES,
        (id)kVTCompressionPropertyKey_AllowFrameReordering: @NO,
        // WebRTC's constrained-baseline flags; the level follows the frame size
        // and the SPS check below bounds it.
        (id)kVTCompressionPropertyKey_ProfileLevel: (id)kVTProfileLevel_H264_ConstrainedBaseline_AutoLevel,
        (id)kVTCompressionPropertyKey_ExpectedFrameRate: @(fps),
        // Keyframes only on request: the receiver asks for one when it cannot
        // decode, and start, resize and resume force one. At 1600×900 a keyframe
        // measured 155 to 238 KB against 4 KB for the frames around it, so one per
        // second arrived late every second.
        (id)kVTCompressionPropertyKey_MaxKeyFrameInterval: @(INT32_MAX),
        (id)kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration: @0,
        (id)kVTCompressionPropertyKey_AverageBitRate: @(bitrate),
    };
    for (NSString *key in properties) {
        status = VTSessionSetProperty(encoder, (__bridge CFStringRef)key, (__bridge CFTypeRef)properties[key]);
        if (status != noErr) break;
    }
    if (status == noErr && mode == OinkRateControlBounded) {
        status = set_burst_limit(encoder, bitrate, self.bitratePercent);
    }
    if (status == noErr) status = VTCompressionSessionPrepareToEncodeFrames(encoder);
    BOOL delayed = NO;
    if (status == noErr && mode == OinkRateControlBounded) {
        // Never trade a faster encode for an extra frame of lookahead.
        CFTypeRef delay = NULL;
        status = VTSessionCopyProperty(encoder, kVTCompressionPropertyKey_MaxFrameDelayCount, NULL, &delay);
        delayed = ![CFBridgingRelease(delay) isEqual:@0];
    }
    if (status != noErr || delayed) {
        VTCompressionSessionInvalidate(encoder); CFRelease(encoder);
        *error = status != noErr ? [NSString stringWithFormat:@"H.264 encoder configuration failed (%d)", (int)status]
                                 : @"H.264 encoder requires frame buffering";
        return NO;
    }
    self.encoder = encoder;
    self.encoderCeiling = fps;
    self.boundedEncoder = mode == OinkRateControlBounded;
    atomic_store(&targetBps, bitrate);
    atomic_store(&forceKeyframe, true);
    return YES;
}
- (BOOL)makeEncoder:(NSString **)error {
    [self clearEncoder];
    NSString *failure = nil;
#if defined(__arm64__)
    if (atomic_load(&targetFps) <= 60 &&
        [self prepareEncoderWithRateControl:OinkRateControlBounded error:&failure]) return YES;
#endif
    // Retain both previous hardware paths for unsupported rate controls,
    // without relaxing the H.264 profile or reducing physical resolution.
    if ([self prepareEncoderWithRateControl:OinkRateControlLowLatency error:&failure]) return YES;
    return [self prepareEncoderWithRateControl:OinkRateControlDefault error:error];
}
- (void)stream:(SCStream *)stream didOutputSampleBuffer:(CMSampleBufferRef)sample ofType:(SCStreamOutputType)type {
    if (atomic_load(&stopping) || atomic_load(&failed) || atomic_load(&held) || type != SCStreamOutputTypeScreen || !CMSampleBufferIsValid(sample)) return;
    uint64_t arrival = mach_absolute_time();
    NSArray *attachments = (__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(sample, false);
    NSDictionary *info = attachments.firstObject;
    NSNumber *status = info[SCStreamFrameInfoStatus];
    if (!status) return;
    switch (status.integerValue) {
        case SCFrameStatusIdle: return; // The retained frame remains current.
        case SCFrameStatusBlank:
        case SCFrameStatusSuspended:
        case SCFrameStatusStopped:
            [self pauseFrames];
            return;
        case SCFrameStatusStarted:
        case SCFrameStatusComplete: break;
        default: return;
    }
    if (atomic_load(&configuring)) return;
    NSNumber *displayTime = info[SCStreamFrameInfoDisplayTime];
    if (displayTime && displayTime.unsignedLongLongValue < self.earliestDisplayTime) return;
    CVPixelBufferRef image = CMSampleBufferGetImageBuffer(sample);
    if (!image) return;
    // Frames produced before a resize took effect belong to the old geometry.
    if (CVPixelBufferGetWidth(image) != self.geometry.width || CVPixelBufferGetHeight(image) != self.geometry.height) return;
    uint64_t timestamp = displayTime.unsignedLongLongValue;
    if (!oink_video_picture_arrived(&picture, timestamp, arrival)) return;
    if (!self.encoder) {
        NSString *failure = nil;
        if (![self makeEncoder:&failure]) { [self report:failure]; return; }
    }
    CVPixelBufferRetain(image);
    [self clearLatest];
    self.latest = image;
    self.waited = NO;
    if (!(atomic_load(&viewerEpoch) & 1)) {
        uint64_t displayedUs = ticks_to_us(timestamp, timebase.numer, timebase.denom);
        uint64_t arrivedUs = ticks_to_us(arrival, timebase.numer, timebase.denom);
        os_unfair_lock_lock(&countersLock);
        oink_video_measure_picture(&picture, &totals, displayedUs, arrivedUs);
        os_unfair_lock_unlock(&countersLock);
    }
    // Encode now: waiting for the next timer tick would add up to one frame of
    // latency and, with two independent 60 Hz clocks, duplicate or skip frames.
    [self encodeLatest];
}
// Capture queue only. Align retries and the guard cadence with the new rate.
- (void)scheduleTimer:(uint32_t)fps {
    if (!self.timer || atomic_load(&stopping) || atomic_load(&failed)) return;
    self.ticks = 0;
    uint64_t leeway = MIN(NSEC_PER_MSEC, NSEC_PER_SEC / (16 * fps));
    dispatch_source_set_timer(self.timer, DISPATCH_TIME_NOW, NSEC_PER_SEC / fps, leeway);
}
// Capture queue only. A rate or congestion change must not leave the peak
// bound pinned to a previous budget. Legacy paths only set the average.
- (OSStatus)applyBitrate:(int64_t)bitrate percent:(uint32_t)percent {
    OSStatus status = VTSessionSetProperty(self.encoder, kVTCompressionPropertyKey_AverageBitRate,
                                           (__bridge CFNumberRef)@(bitrate));
    if (status != noErr) return status;
    if (self.boundedEncoder) {
        status = set_burst_limit(self.encoder, bitrate, percent);
        if (status != noErr) {
            // Keep the previous accepted budget on rejection. If rollback
            // fails, the next frame needs a fresh encoder at that budget.
            int64_t previous = atomic_load(&targetBps);
            if (VTSessionSetProperty(self.encoder, kVTCompressionPropertyKey_AverageBitRate,
                                     (__bridge CFNumberRef)@(previous)) != noErr) [self clearEncoder];
            return status;
        }
    }
    atomic_store(&targetBps, bitrate);
    return noErr;
}
// Capture queue only. Retune the codec in place when its SPS allows it.
// Rebuilding on every pressure downshift would create a large IDR burst.
- (NSString *)applyFrameRate:(uint32_t)fps {
    if (fps == atomic_load(&targetFps)) return nil;
    if (self.encoder && fps <= self.encoderCeiling) {
        int64_t bps = oink_video_bitrate(self.geometry.width, self.geometry.height, self.bitratePercent, fps);
        OSStatus changed = VTSessionSetProperty(self.encoder, kVTCompressionPropertyKey_ExpectedFrameRate,
                                               (__bridge CFNumberRef)@(fps));
        if (changed == noErr) changed = [self applyBitrate:bps percent:self.bitratePercent];
        if (changed != noErr) [self clearEncoder];
    } else if (self.encoder) {
        [self clearEncoder];
    }
    atomic_store(&targetFps, fps);
    self.freshSlotUs = 0;
    self.retrySlotUs = 0;
    [self scheduleTimer:fps];
    // With no new picture after a rate change, the retained surface must
    // still be available for the replacement encoder's first IDR.
    if (!self.encoder && self.latest && !atomic_load(&stopping) && !atomic_load(&held) && !atomic_load(&failed)) {
        NSString *error = nil;
        if (![self makeEncoder:&error]) {
            [self report:error];
            return error;
        }
    }
    return nil;
}
// Switching cursor compositing invalidates pictures, not the codec. Drain
// while callbacks are gated, then start the new mode with the forced IDR from
// pauseFrames. Never reuse an encoder across a size change or a failed drain.
- (void)pauseForFormatChange:(BOOL)sizeChanged {
    [self pauseFrames];
    if (sizeChanged || (self.encoder && atomic_load(&inFlight)
        && VTCompressionSessionCompleteFrames(self.encoder, kCMTimeInvalid) != noErr)) {
        [self clearEncoder];
    }
}
// Configuration queue only. Wait outside the capture queue so it can continue
// discarding old samples until ScreenCaptureKit has applied the change.
- (NSString *)configureGeometry:(const OinkVideoGeometry *)geometry embeddedCursor:(NSNumber *)embeddedCursor fps:(uint32_t)fps {
    if (atomic_load(&stopping) || atomic_load(&failed)) return @"display capture has stopped";
    __block dispatch_semaphore_t done = nil;
    __block NSString *problem = nil;
    dispatch_sync(self.queue, ^{
        OinkVideoGeometry current = self.geometry;
        OinkVideoGeometry next = geometry ? *geometry : current;
        BOOL showsCursor = embeddedCursor ? embeddedCursor.boolValue : self.configuration.showsCursor;
        BOOL cursorChanged = showsCursor != self.configuration.showsCursor;
        BOOL sizeChanged = current.width != next.width || current.height != next.height;
        BOOL formatChanged = cursorChanged || sizeChanged;
        if (fps) self.requestedFps = fps;
        OinkCapturePlan plan = oink_video_capture_plan(next.width, next.height, self.requestedFps,
                                                      self.captureFps, formatChanged);
        if (!formatChanged && next.revision != current.revision) {
            // A retained picture can restore a static desktop, but must not
            // measure input across a layout change, even on a clock upgrade.
            oink_video_picture_reset(&self->picture, mach_absolute_time());
            atomic_store(&self->forceKeyframe, true);
        }
        if (!plan.updateStream) {
            self.geometry = next;
            problem = [self applyFrameRate:plan.targetFps];
            return;
        }
        atomic_store(&self->changingFormat, formatChanged);
        atomic_store(&self->configuring, true);
        if (formatChanged) [self pauseForFormatChange:sizeChanged];
        SCStreamConfiguration *configuration = stream_configuration(next, plan.captureFps, showsCursor);
        done = dispatch_semaphore_create(0);
        [self.stream updateConfiguration:configuration completionHandler:^(NSError *failure) {
            uint64_t applied = cursorChanged ? mach_absolute_time() : 0;
            dispatch_async(self.queue, ^{
                if (failure) {
                    problem = failure.localizedDescription ?: @"display capture configuration failed";
                    [self report:problem];
                } else if (atomic_load(&self->stopping) || atomic_load(&self->failed)) {
                    problem = @"display capture has stopped";
                } else {
                    self.configuration = configuration;
                    self.captureFps = plan.captureFps;
                    self.geometry = next;
                    if (cursorChanged) self.earliestDisplayTime = applied;
                    problem = [self applyFrameRate:plan.targetFps];
                }
                atomic_store(&self->configuring, false);
                atomic_store(&self->changingFormat, false);
                dispatch_semaphore_signal(done);
            });
        }];
    });
    if (done && dispatch_semaphore_wait(done, dispatch_time(DISPATCH_TIME_NOW, 5 * NSEC_PER_SEC)) != 0) {
        // The framework may still apply the update later. Stop delivering frames
        // so the viewer never combines an unknown cursor mode with its overlay.
        NSString *timeout = @"display capture configuration timed out";
        [self report:timeout];
        return timeout;
    }
    return problem;
}
// Capture queue only: on each new screen picture, and from the pacing timer to
// retry a picture that waited for the encoder or to repeat a static screen.
- (void)encodeLatest {
    uint64_t epoch = atomic_load(&viewerEpoch);
    if ((epoch & 1) || epoch != readyViewerEpoch || atomic_load(&stopping) || atomic_load(&failed)
        || atomic_load(&held) || atomic_load(&configuring) || !self.latest || !self.encoder) return;
    CMTime pts = CMClockGetTime(CMClockGetHostTimeClock());
    if (!CMTIME_IS_NUMERIC(pts) || (CMTIME_IS_VALID(self.lastPTS) && CMTimeCompare(pts, self.lastPTS) <= 0)) return;
    uint64_t pts_us = (uint64_t)CMTimeConvertScale(pts, 1000000, kCMTimeRoundingMethod_Default).value;
    uint64_t previous_us = CMTIME_IS_VALID(self.lastPTS)
        ? (uint64_t)CMTimeConvertScale(self.lastPTS, 1000000, kCMTimeRoundingMethod_Default).value : 0;
    BOOL repeat = !picture.fresh;
    uint32_t fps = (uint32_t)atomic_load(&targetFps);
    uint64_t slot = 0;
    if (repeat) {
        // Leave room for the first update after idle. A recovery request on a
        // static screen must not have to wait for the next keepalive.
        bool requested = atomic_load(&forceKeyframe);
        if (!oink_video_repeat_due(pts_us - previous_us, atomic_load(&inFlight), requested)) {
            if (!requested) return;
            // Arm before rechecking: the last callback can finish concurrently.
            atomic_store(&waitingForSlot, true);
            if (atomic_load(&inFlight)) return;
            atomic_store(&waitingForSlot, false);
        }
    } else {
        uint64_t previous = self.freshSlotUs;
        uint32_t clock = atomic_load(&panelHz) ?: self.captureFps;
        OinkFreshPlan plan = oink_video_plan_fresh(clock, fps, pts_us, previous, self.freshSubmittedUs);
        slot = plan.slot;
        if (!slot) {
            // An arrival may use the slot before the scheduled retry. Never
            // let that old retry run against a newer slot or a new cadence.
            if (self.retrySlotUs != previous) {
                self.retrySlotUs = previous;
                uint64_t delayUs = plan.retryAt - pts_us;
                __weak OinkDisplayCapture *weak = self;
                dispatch_after(dispatch_time(DISPATCH_TIME_NOW, (int64_t)(delayUs * NSEC_PER_USEC)), self.queue, ^{
                    OinkDisplayCapture *current = weak;
                    if (!current || current.retrySlotUs != previous) return;
                    current.retrySlotUs = 0;
                    if (current->picture.fresh) [current encodeLatest];
                });
            }
            return;
        }
    }
    self.retrySlotUs = 0;
    // Keep only the latest raw picture, never discard a reference P-frame.
    // Recheck after arming so a concurrent completion cannot lose the wakeup.
    if (atomic_load(&inFlight) >= 2) {
        atomic_store(&waitingForSlot, true);
        if (atomic_load(&inFlight) >= 2) {
            if (!self.waited) { self.waited = YES; atomic_fetch_add(&encoderBusy, 1); }
            return;
        }
        atomic_store(&waitingForSlot, false);
    }
    if (!repeat && !self.freshSlotUs && fps == (atomic_load(&panelHz) ?: self.captureFps) && picture.pending) {
        // Applying a live rate change can block the first full-rate sample.
        // Don't shift every following deadline by that setup delay. Use the
        // same lateness allowance as for an established cadence, and only
        // adjust pacing, never the delivered timestamp or encoder duration.
        CMTime displayed = CMClockMakeHostTimeFromSystemUnits(picture.pending);
        int64_t displayedUs = CMTimeConvertScale(displayed, 1000000, kCMTimeRoundingMethod_Default).value;
        if (displayedUs > 0 && (uint64_t)displayedUs < pts_us) {
            slot -= MIN(pts_us - (uint64_t)displayedUs, late_frame_us(fps));
        }
    }
    uint64_t duration_us = oink_video_frame_duration(pts_us, previous_us, fps);
    CMTime duration = CMTimeMake((int64_t)duration_us, 1000000);
    // Sleep, a suspended capture or a stalled encoder starts a fresh keyframe
    // cadence. A multi-second pause is not the duration of the resumed frame.
    if (previous_us == 0 || pts_us - previous_us > 1000000) {
        atomic_store(&forceKeyframe, true);
    }
    OinkFrameContext *context = calloc(1, sizeof(*context));
    if (!context) { [self report:@"capture frame allocation failed"]; return; }
    context->geometry = self.geometry;
    context->viewerEpoch = epoch;
    context->pts_us = pts_us;
    context->duration_us = duration_us;
    context->captured_us = oink_video_picture_submitted(&picture, timebase.numer, timebase.denom);
    BOOL keyframe = atomic_exchange(&forceKeyframe, false);
    NSDictionary *options = keyframe ? @{ (id)kVTEncodeFrameOptionKey_ForceKeyFrame: @YES } : nil;
    atomic_fetch_add(&inFlight, 1);
    OSStatus status = VTCompressionSessionEncodeFrame(self.encoder, self.latest, pts, duration,
        (__bridge CFDictionaryRef)options, context, NULL);
    if (status != noErr) {
        atomic_fetch_sub(&inFlight, 1); free(context);
        atomic_store(&forceKeyframe, true);
        [self report:[NSString stringWithFormat:@"H.264 frame encoding failed (%d)", (int)status]];
    } else {
        self.lastPTS = pts;
        if (!repeat) {
            self.freshSlotUs = slot;
            self.freshSubmittedUs = pts_us;
        }
        os_unfair_lock_lock(&countersLock);
        totals.submitted++;
        if (repeat) totals.repeated++;
        os_unfair_lock_unlock(&countersLock);
    }
}
- (void)encoded:(CMSampleBufferRef)sample status:(OSStatus)status flags:(VTEncodeInfoFlags)flags context:(OinkFrameContext *)context {
    if (atomic_load(&stopping)) return;
    CMTime now = CMClockGetTime(CMClockGetHostTimeClock());
    int64_t callbackUs = CMTimeConvertScale(now, 1000000, kCMTimeRoundingMethod_Default).value;
    // A picture encoded before a hold began must not leave once the display may
    // have changed; the next delivered frame after the hold is a keyframe.
    if (atomic_load(&viewerEpoch) != context->viewerEpoch || atomic_load(&held) || atomic_load(&failed) || atomic_load(&configuring)) {
        atomic_store(&forceKeyframe, true);
        return;
    }
    if (status != noErr || !sample || (flags & kVTEncodeInfo_FrameDropped) || !CMSampleBufferDataIsReady(sample)) {
        atomic_fetch_add(&encoderDropped, 1);
        atomic_store(&forceKeyframe, true);
        if (status != noErr) [self report:[NSString stringWithFormat:@"H.264 output failed (%d)", (int)status]];
        return;
    }
    CMFormatDescriptionRef format = CMSampleBufferGetFormatDescription(sample);
    size_t parameterCount = 0;
    int nalLength = 0;
    const uint8_t *first = NULL; size_t firstLength = 0;
    status = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format, 0, &first, &firstLength, &parameterCount, &nalLength);
    // RFC 6184 constrained baseline at or below level 5.2. Browsers decode the
    // level the frame size needs; validate the actual SPS, not the VT constant.
    if (status != noErr || !first || firstLength < 4 || (first[0] & 31) != 7
        || first[1] != 0x42 || (first[2] & 0x4f) != 0x40 || first[3] > 0x34
        || !((nalLength == 1) || (nalLength == 2) || (nalLength == 4))) {
        NSString *profile = first && firstLength >= 4 ? [NSString stringWithFormat:@"%02x", first[1]] : @"unavailable";
        NSString *constraints = first && firstLength >= 4 ? [NSString stringWithFormat:@"%02x", first[2]] : @"unavailable";
        NSString *level = first && firstLength >= 4 ? [NSString stringWithFormat:@"%02x", first[3]] : @"unavailable";
        [self report:[NSString stringWithFormat:
            @"hardware encoder output does not match constrained-baseline H.264 (profile=%@, constraints=%@, level=%@, nal_length=%d)",
            profile, constraints, level, nalLength]];
        return;
    }
    atomic_store(&spsLevel, first[3]);
    NSArray *attachments = (__bridge NSArray *)CMSampleBufferGetSampleAttachmentsArray(sample, false);
    BOOL sync = ![attachments.firstObject[(id)kCMSampleAttachmentKey_NotSync] boolValue];
    NSMutableData *parameters = nil;
    if (sync) {
        parameters = [NSMutableData data];
        static const uint8_t startCode[] = { 0, 0, 0, 1 };
        if (parameterCount > 16) { [self report:@"invalid H.264 parameter set count"]; return; }
        for (size_t i = 0; i < parameterCount; i++) {
            const uint8_t *parameter = NULL; size_t length = 0;
            status = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(format, i, &parameter, &length, NULL, NULL);
            if (status != noErr || !parameter || length == 0 || parameters.length + length + 4 > 65536) {
                [self report:@"invalid H.264 parameter set"]; return;
            }
            [parameters appendBytes:startCode length:4];
            [parameters appendBytes:parameter length:length];
        }
    }
    CMBlockBufferRef buffer = CMSampleBufferGetDataBuffer(sample);
    size_t length = buffer ? CMBlockBufferGetDataLength(buffer) : 0;
    if (length == 0 || length > 8 * 1024 * 1024) { [self report:@"invalid H.264 encoded frame size"]; return; }
    // Rust consumes the AVCC bytes synchronously, copying the NALs into its
    // owned Annex-B frame before this sample goes out of scope. Only flatten
    // if the entire access unit cannot be borrowed as one contiguous span.
    char *bytes = NULL;
    size_t contiguous = 0;
    NSMutableData *flattened = nil;
    if (CMBlockBufferGetDataPointer(buffer, 0, &contiguous, NULL, &bytes) != noErr || contiguous < length) {
        flattened = [NSMutableData dataWithLength:length];
        status = CMBlockBufferCopyDataBytes(buffer, 0, length, flattened.mutableBytes);
        if (status != noErr) { [self report:@"could not copy H.264 encoded frame"]; return; }
    }
    [self.callbackLock lock];
    if (self.onFrame && !atomic_load(&stopping) && !atomic_load(&failed) && !atomic_load(&held)
        && !atomic_load(&configuring) && atomic_load(&viewerEpoch) == context->viewerEpoch) {
        os_unfair_lock_lock(&countersLock);
        if (callbackUs > 0 && (uint64_t)callbackUs >= context->pts_us)
            totals.encode_time_us += (uint64_t)callbackUs - context->pts_us;
        totals.encoded++;
        os_unfair_lock_unlock(&countersLock);
        self.onFrame(self.callbackContext,
            flattened ? flattened.bytes : (const uint8_t *)bytes, length, (uint32_t)nalLength, parameters.bytes, parameters.length,
            context->pts_us, context->duration_us, context->captured_us, context->geometry, (uint32_t)atomic_load(&targetFps));
    }
    [self.callbackLock unlock];
}
- (void)stream:(SCStream *)stream didStopWithError:(NSError *)error {
    [self report:error.localizedDescription ?: @"display capture stopped"];
    dispatch_async(self.queue, ^{ [self pauseFrames]; });
}
- (void)cleanup {
    if (self.timer) { dispatch_source_cancel(self.timer); self.timer = nil; }
    [self clearLatest];
    [self clearEncoder];
    if (self.stream) {
        NSError *ignored = nil;
        [self.stream removeStreamOutput:self type:SCStreamOutputTypeScreen error:&ignored];
        self.stream = nil;
    }
}
- (void)stop {
    atomic_store(&stopping, true);
    id displayGuard = self.displayGuard;
    if (displayGuard) {
        self.displayGuard = nil;
        // The block keeps the guard alive until it is unregistered, even if
        // this wait times out; callbacks and unregistration share the main thread.
        on_main(2.0, ^{ CGDisplayRemoveReconfigurationCallback(display_reconfigured, (__bridge void *)displayGuard); });
    }
    // Once this lock is acquired, all Rust callbacks have returned. Revoking
    // the pointers makes even a late framework callback safe for Rust Drop.
    [self.callbackLock lock];
    self.onFrame = NULL; self.onError = NULL; self.callbackContext = NULL;
    [self.callbackLock unlock];
    dispatch_sync(self.configurationQueue, ^{});
    if (self.started) {
        dispatch_semaphore_t done = dispatch_semaphore_create(0);
        [self.stream stopCaptureWithCompletionHandler:^(__unused NSError *error) { dispatch_semaphore_signal(done); }];
        dispatch_semaphore_wait(done, DISPATCH_TIME_FOREVER);
    }
    dispatch_sync(self.queue, ^{ [self cleanup]; });
}
@end

// A display created moments ago may take a short while to become shareable.
static SCDisplay *shareable_display(CGDirectDisplayID displayID, char **error) {
    for (int attempt = 0; attempt < 20; attempt++) {
        char *problem = NULL;
        SCShareableContent *content = get_content(&problem);
        if (!content) { if (error) *error = problem; else free(problem); return nil; }
        for (SCDisplay *display in content.displays) if (display.displayID == displayID) return display;
        [NSThread sleepForTimeInterval:0.1];
    }
    set_error(error, @"the extended display is not available for capture");
    return nil;
}

void *oink_video_start_display(uint32_t displayID, OinkVideoGeometry geometry, uint32_t initialFps, void *context,
                               OinkVideoFrame onFrame, OinkVideoError onError, char **error) {
    @autoreleasepool {
        if (!valid_geometry(geometry)) { set_error(error, @"invalid display capture geometry"); return NULL; }
        if (!valid_fps(initialFps)) { set_error(error, @"invalid display capture frame rate"); return NULL; }
        // Capture only ever starts on a dedicated Oink-H extended display.
        if (!oink_vdisplay_is_dedicated(displayID)) { set_error(error, NOT_DEDICATED); return NULL; }
        SCDisplay *display = shareable_display(displayID, error);
        if (!display) return NULL;
        OinkDisplayCapture *capture = [[OinkDisplayCapture alloc] initWithGeometry:geometry fps:initialFps];
        capture.callbackContext = context; capture.onFrame = onFrame; capture.onError = onError;
        capture.displayID = displayID;
        OinkDisplayGuard *displayGuard = [OinkDisplayGuard new];
        displayGuard.capture = capture;
        __block BOOL guarded = NO;
        on_main(2.0, ^{ guarded = CGDisplayRegisterReconfigurationCallback(display_reconfigured, (__bridge void *)displayGuard) == kCGErrorSuccess; });
        if (!guarded) {
            on_main(2.0, ^{ CGDisplayRemoveReconfigurationCallback(display_reconfigured, (__bridge void *)displayGuard); });
            set_error(error, @"extended_display_busy: the Mac did not respond while preparing the extended display");
            return NULL;
        }
        capture.displayGuard = displayGuard;
        SCContentFilter *filter = [[SCContentFilter alloc] initWithDisplay:display excludingWindows:@[]];
        capture.stream = [[SCStream alloc] initWithFilter:filter configuration:capture.configuration delegate:capture];
        NSError *failure = nil;
        if (![capture.stream addStreamOutput:capture type:SCStreamOutputTypeScreen sampleHandlerQueue:capture.queue error:&failure]) {
            [capture stop]; set_error(error, failure.localizedDescription); return NULL;
        }
        dispatch_semaphore_t started = dispatch_semaphore_create(0);
        __block NSError *startFailure = nil;
        [capture.stream startCaptureWithCompletionHandler:^(NSError *problem) {
            startFailure = problem;
            dispatch_semaphore_signal(started);
        }];
        // A dedicated blocking worker owns startup; no main-queue wait or UI
        // run-loop dependency is introduced here.
        dispatch_semaphore_wait(started, DISPATCH_TIME_FOREVER);
        if (startFailure) { [capture stop]; set_error(error, startFailure.localizedDescription); return NULL; }
        capture.started = YES;
        // The arrangement may have changed between the first check and the
        // callback registration without a callback for it: confirm the current
        // state before any frame is delivered. Releasing on the main thread
        // keeps this ordered with reconfiguration callbacks.
        __block BOOL confirmed = NO;
        __weak OinkDisplayCapture *confirming = capture;
        BOOL answered = on_main(2.0, ^{
            OinkDisplayCapture *current = confirming;
            if (!current || !display_dedicated(current.displayID)) return;
        current.confirmedBounds = CGDisplayBounds(current.displayID);
        atomic_store(&current->panelHz, panel_refresh(current.displayID));
        atomic_store(&current->held, false);
            confirmed = YES;
        });
        if (!answered || !confirmed) {
            [capture stop];
            set_error(error, answered ? NOT_DEDICATED
                : @"extended_display_busy: the Mac did not respond while preparing the extended display");
            return NULL;
        }
        dispatch_sync(capture.queue, ^{
            capture.timer = dispatch_source_create(DISPATCH_SOURCE_TYPE_TIMER, 0, 0, capture.queue);
            [capture scheduleTimer:(uint32_t)atomic_load(&capture->targetFps)];
            __weak OinkDisplayCapture *weakCapture = capture;
            dispatch_source_set_event_handler(capture.timer, ^{
                OinkDisplayCapture *strong = weakCapture;
                if (!strong) return;
                if (!strong.retrySlotUs || !strong->picture.fresh) [strong encodeLatest];
                // A safety net beside the reconfiguration callback, about twice a
                // second; it never releases a hold, only ends a lost display.
                if (++strong.ticks % (atomic_load(&strong->targetFps) / 2) == 0 && !atomic_exchange(&strong->checking, true)) {
                    dispatch_async(dispatch_get_main_queue(), ^{
                        OinkDisplayCapture *current = weakCapture;
                        if (!current) return;
                        [current verifyDisplay:NO];
                        atomic_store(&current->checking, false);
                    });
                }
            });
            dispatch_resume(capture.timer);
        });
        return (__bridge_retained void *)capture;
    }
}
// Return no rectangle while a move is in progress. CoreGraphics can expose
// new bounds before the main-thread callback has verified they are dedicated.
OinkRect oink_video_confirmed_bounds(void *handle) {
    OinkDisplayCapture *capture = (__bridge OinkDisplayCapture *)handle;
    if (!capture || atomic_load(&capture->held) || atomic_load(&capture->changingFormat)
        || atomic_load(&capture->stopping) || atomic_load(&capture->failed)) return (OinkRect){0};
    CGRect bounds = capture.confirmedBounds;
    if (!CGRectEqualToRect(bounds, CGDisplayBounds(capture.displayID)) || atomic_load(&capture->held))
        return (OinkRect){0};
    return (OinkRect){ bounds.origin.x, bounds.origin.y, bounds.size.width, bounds.size.height };
}
bool oink_video_resize(void *handle, OinkVideoGeometry geometry) {
    OinkDisplayCapture *capture = (__bridge OinkDisplayCapture *)handle;
    if (!capture || !valid_geometry(geometry)) return false;
    dispatch_async(capture.configurationQueue, ^{ [capture configureGeometry:&geometry embeddedCursor:nil fps:0]; });
    return true;
}
bool oink_video_set_frame_rate(void *handle, uint32_t fps) {
    OinkDisplayCapture *capture = (__bridge OinkDisplayCapture *)handle;
    if (!capture || !valid_fps(fps) || atomic_load(&capture->stopping) || atomic_load(&capture->failed)) return false;
    dispatch_async(capture.configurationQueue, ^{ [capture configureGeometry:NULL embeddedCursor:nil fps:fps]; });
    return true;
}
// Adapt in place. Rebuilding the encoder here would induce another IDR burst
// precisely when the receiver is already asking for recovery.
bool oink_video_set_bitrate_percent(void *handle, uint32_t percent, void (*rejected)(uint32_t, int32_t)) {
    OinkDisplayCapture *capture = (__bridge OinkDisplayCapture *)handle;
    if (!capture || percent < 50 || percent > 100 || atomic_load(&capture->stopping)
        || atomic_load(&capture->failed)) return false;
    dispatch_async(capture.queue, ^{
        if (atomic_load(&capture->stopping) || atomic_load(&capture->failed) || capture.bitratePercent == percent) return;
        if (capture.encoder) {
            uint32_t fps = (uint32_t)atomic_load(&capture->targetFps);
            int64_t bitrate = oink_video_bitrate(capture.geometry.width, capture.geometry.height, percent, fps);
            OSStatus status = [capture applyBitrate:bitrate percent:percent];
            if (status != noErr) {
                if (rejected) rejected(percent, status);
                return;
            }
        }
        // An update between clearEncoder and makeEncoder sets the next initial rate.
        capture.bitratePercent = percent;
    });
    return true;
}
bool oink_video_set_embedded_cursor(void *handle, bool embedded, char **error) {
    @autoreleasepool {
        OinkDisplayCapture *capture = (__bridge OinkDisplayCapture *)handle;
        if (!capture || [NSThread isMainThread]) {
            set_error(error, @"display capture must be configured outside the main thread");
            return false;
        }
        __block NSString *problem = nil;
        dispatch_sync(capture.configurationQueue, ^{
            problem = [capture configureGeometry:NULL embeddedCursor:@(embedded) fps:0];
        });
        if (problem) set_error(error, problem);
        return problem == nil;
    }
}
void oink_video_counters(void *handle, OinkVideoCounters *out) {
    OinkDisplayCapture *capture = (__bridge OinkDisplayCapture *)handle;
    if (!capture || !out) return;
    os_unfair_lock_lock(&capture->countersLock);
    *out = capture->totals;
    os_unfair_lock_unlock(&capture->countersLock);
    out->encoder_dropped = atomic_load(&capture->encoderDropped);
    out->encoder_busy = atomic_load(&capture->encoderBusy);
    out->sps_level = atomic_load(&capture->spsLevel);
    out->target_bps = atomic_load(&capture->targetBps);
    out->target_fps = atomic_load(&capture->targetFps);
    out->panel_hz = atomic_load(&capture->panelHz);
}
// Keep the latest dedicated-display surface while minimized, but encode
// neither changing frames nor idle repeats. A still desktop on restore may
// never deliver another ScreenCaptureKit update, so force its IDR here.
void oink_video_viewer_visible(void *handle, bool visible) {
    OinkDisplayCapture *capture = (__bridge OinkDisplayCapture *)handle;
    if (!capture) return;
    // Revoke in-flight callbacks immediately, even if the capture queue is
    // busy and the sender has already processed a rapid hide/show pair.
    uint_fast64_t previous = atomic_load(&capture->viewerEpoch);
    do {
        if (((previous & 1) == 0) == visible) return;
    } while (!atomic_compare_exchange_weak(&capture->viewerEpoch, &previous, previous + 1));
    uint64_t epoch = previous + 1;
    dispatch_async(capture.queue, ^{
        if (atomic_load(&capture->stopping) || atomic_load(&capture->failed)
            || atomic_load(&capture->viewerEpoch) != epoch) return;
        capture->readyViewerEpoch = epoch;
        // Restoration may re-encode a hidden surface, or receive an older
        // frame already queued by SCK. Neither is a post-restore measurement.
        oink_video_picture_reset(&capture->picture, visible ? mach_absolute_time() : UINT64_MAX);
        if (!visible) return;
        capture.lastPTS = kCMTimeInvalid;
        capture.freshSlotUs = 0;
        capture.retrySlotUs = 0;
        atomic_store(&capture->forceKeyframe, true);
        [capture encodeLatest];
    });
}
void oink_video_keyframe(void *handle) {
    OinkDisplayCapture *capture = (__bridge OinkDisplayCapture *)handle;
    if (!capture || atomic_exchange(&capture->forceKeyframe, true)) return;
    // A static desktop may never produce another SCK callback. Coalesce
    // requests and let a fresh picture consume the request first if it wins.
    dispatch_async(capture.queue, ^{
        if (atomic_load(&capture->forceKeyframe)) [capture encodeLatest];
    });
}
void oink_video_stop(void *handle) {
    @autoreleasepool {
        OinkDisplayCapture *capture = (__bridge_transfer OinkDisplayCapture *)handle;
        [capture stop];
    }
}
void oink_video_free(char *value) { free(value); }
