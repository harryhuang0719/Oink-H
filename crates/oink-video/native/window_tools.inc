#include <libproc.h>

// Included by capture.m after the Quartz/Accessibility helpers. Unlike the
// single-window picker, the shuttle must never unminimize, activate, use a
// title fallback or substitute another window from the same application.
typedef struct { uint32_t number; int32_t pid; uint64_t launched; } ShuttleKey;
typedef struct { ShuttleKey key; OinkRect frame; } ShuttleWindow;
typedef struct { uint32_t id; OinkRect bounds, visible; } ShuttleScreen;
typedef struct {
    ShuttleWindow window;
    ShuttleScreen from, to;
    OinkRect target;
    uint32_t display;
    bool focused;
} ShuttleMove;
typedef bool (*ShuttleActive)(const void *);

enum {
    ShuttlePermission = -1, ShuttleUnavailable = -2, ShuttleUnsupported = -3,
    ShuttleFailed = -4, ShuttleDisplay = -5, ShuttleCancelled = -6
};
static const float ShuttleTimeout = 0.08f;

static CGRect shuttle_rect(OinkRect rect) {
    return CGRectMake(rect.x, rect.y, rect.width, rect.height);
}
static OinkRect shuttle_frame(CGRect rect) {
    return (OinkRect){ rect.origin.x, rect.origin.y, rect.size.width, rect.size.height };
}

// Main-thread reads write only block-owned storage. In particular a timed-out
// query cannot retain a caller's stack, lease callback or AX window.
int32_t oink_shuttle_screens(uint32_t display, OinkRect expected, ShuttleScreen *out, size_t capacity) {
    @autoreleasepool {
        if ([NSThread isMainThread] || !window_id_function()) return ShuttleUnsupported;
        if (!AXIsProcessTrusted()) return ShuttlePermission;
        typedef struct { ShuttleScreen items[32]; size_t n; } Screens;
        __block Screens result = { .n = 1 };
        if (!on_main(0.25, ^{
            if (!display_dedicated(display) || !CGRectEqualToRect(CGDisplayBounds(display), shuttle_rect(expected))) return;
            NSArray<NSScreen *> *screens = NSScreen.screens;
            if (!screens.count || screens.count >= 32) return;
            double height = screens[0].frame.size.height;
            // NSScreen places the primary first, even when another app has focus.
            for (NSScreen *screen in screens) {
                CGDirectDisplayID id = [screen.deviceDescription[@"NSScreenNumber"] unsignedIntValue];
                if (!id || CGDisplayIsActive(id) != 1 || CGDisplayIsInMirrorSet(id)
                    || CGDisplayMirrorsDisplay(id) != kCGNullDirectDisplay || (id != display && extension_display(id))) continue;
                CGRect bounds = CGDisplayBounds(id);
                NSRect area = screen.visibleFrame;
                CGRect visible = CGRectMake(area.origin.x, height - NSMaxY(area), area.size.width, area.size.height);
                if (!valid_rect(bounds) || !valid_rect(visible) || !CGRectContainsRect(bounds, visible)) continue;
                size_t i = id == display ? 0 : result.n++;
                result.items[i] = (ShuttleScreen){ id, shuttle_frame(bounds), shuttle_frame(visible) };
            }
        }) || !result.items[0].id || result.n < 2 || result.n > capacity) return ShuttleDisplay;
        memcpy(out, result.items, result.n * sizeof(*out));
        return (int32_t)result.n;
    }
}

static BOOL shuttle_own(NSRunningApplication *app) {
    NSString *bundle = app.bundleIdentifier;
    return app.processIdentifier == getpid() || [bundle isEqualToString:@"com.hachiwii.oink"]
        || [bundle hasPrefix:@"com.hachiwii.oink."] || [bundle isEqualToString:@"io.github.harryhuang0719.oink-h"]
        || [bundle hasPrefix:@"io.github.harryhuang0719.oink-h."];
}

// Only the WindowServer number, process incarnation and geometry ever leave
// this file. The launch stamp fences PID reuse across application restarts.
static BOOL shuttle_record(NSDictionary *record, ShuttleWindow *out) {
    CGRect frame = CGRectZero;
    pid_t pid = [record[(id)kCGWindowOwnerPID] intValue];
    CGWindowID number = [record[(id)kCGWindowNumber] unsignedIntValue];
    if (!number || pid <= 0 || pid == getpid() || [record[(id)kCGWindowLayer] intValue] != 0
        || ![record[(id)kCGWindowIsOnscreen] boolValue] || !record_rect(record, &frame)) return NO;
    NSRunningApplication *app = [NSRunningApplication runningApplicationWithProcessIdentifier:pid];
    if (!app || app.terminated || app.hidden || app.activationPolicy != NSApplicationActivationPolicyRegular
        || shuttle_own(app)) return NO;
    // LaunchServices can have no launch date for a shell-started GUI app.
    struct proc_bsdinfo info;
    if (proc_pidinfo(pid, PROC_PIDTBSDINFO, 0, &info, sizeof(info)) != sizeof(info)
        || info.pbi_pid != (uint32_t)pid || !info.pbi_start_tvsec) return NO;
    uint64_t launched = info.pbi_start_tvsec * 1000000 + info.pbi_start_tvusec;
    *out = (ShuttleWindow){ { number, pid, launched }, shuttle_frame(frame) };
    return YES;
}

static BOOL shuttle_same(ShuttleKey a, ShuttleKey b) {
    return a.number == b.number && a.pid == b.pid && a.launched == b.launched;
}

static NSArray *shuttle_records(void) {
    return CFBridgingRelease(CGWindowListCopyWindowInfo(
        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements, kCGNullWindowID));
}

// Cheap baseline for manual drags; no AX messages to unselected apps.
size_t oink_shuttle_scan(OinkRect display, bool onDisplay, ShuttleWindow *out, size_t capacity) {
    @autoreleasepool {
        size_t n = 0;
        for (NSDictionary *record in shuttle_records()) {
            if (n == capacity) break;
            CGRect frame = CGRectZero;
            if (!record_rect(record, &frame) || oink_vdisplay_window_on(shuttle_frame(frame), display) != onDisplay) continue;
            if (shuttle_record(record, &out[n])) n++;
        }
        return n;
    }
}

static BOOL shuttle_ordinary(AXUIElementRef window);
static AXUIElementRef shuttle_copy_window(ShuttleKey key, CFAbsoluteTime deadline);

int32_t oink_shuttle_focus(int32_t allowedPID, ShuttleWindow *out) {
    @autoreleasepool {
        OinkGetWindow getWindow = window_id_function();
        if ([NSThread isMainThread] || !getWindow) return ShuttleUnsupported;
        if (!AXIsProcessTrusted()) return ShuttlePermission;
        NSRunningApplication *front = NSWorkspace.sharedWorkspace.frontmostApplication;
        if (!front || (allowedPID && front.processIdentifier != allowedPID)) return ShuttleUnavailable;
        if (shuttle_own(front)) {
            // Invoking the Operate menu can make the Oink panel key. The
            // frontmost ordinary app behind it is the recent candidate. Never
            // fall through to a background window when a different app is key.
            if (allowedPID) return ShuttleUnavailable;
            CFAbsoluteTime deadline = CFAbsoluteTimeGetCurrent() + 0.3;
            pid_t recent = 0;
            for (NSDictionary *record in shuttle_records()) {
                if (CFAbsoluteTimeGetCurrent() >= deadline) break;
                if (!shuttle_record(record, out)) continue;
                if (!recent) recent = out->key.pid;
                if (recent != out->key.pid) continue;
                AXUIElementRef window = shuttle_copy_window(out->key, deadline);
                if (!window) continue;
                CGRect frame = CGRectZero;
                BOOL eligible = shuttle_ordinary(window) && ax_movable_frame(window, &frame)
                    && CGRectEqualToRect(frame, shuttle_rect(out->frame));
                CFRelease(window);
                if (eligible) return 0;
            }
            return recent ? ShuttleUnsupported : ShuttleUnavailable;
        }
        pid_t pid = front.processIdentifier;
        if (pid <= 0 || front.activationPolicy != NSApplicationActivationPolicyRegular) return ShuttleUnavailable;
        AXUIElementRef app = AXUIElementCreateApplication(pid);
        AXUIElementSetMessagingTimeout(app, ShuttleTimeout);
        CFTypeRef value = NULL;
        AXError status = AXUIElementCopyAttributeValue(app, kAXFocusedWindowAttribute, &value);
        CGWindowID number = 0;
        if (status == kAXErrorSuccess && value && CFGetTypeID(value) == AXUIElementGetTypeID()) {
            AXUIElementRef window = (AXUIElementRef)value;
            AXUIElementSetMessagingTimeout(window, ShuttleTimeout);
            if (getWindow(window, &number) != kAXErrorSuccess) number = 0;
        }
        if (value) CFRelease(value);
        CFRelease(app);
        if (!number || !shuttle_record(window_record(number), out) || out->key.pid != pid) return ShuttleUnavailable;
        return 0;
    }
}

static BOOL shuttle_clear(AXUIElementRef window, CFStringRef name, BOOL optional) {
    CFTypeRef value = NULL;
    AXError status = AXUIElementCopyAttributeValue(window, name, &value);
    BOOL clear = (optional && status == kAXErrorAttributeUnsupported)
        || (status == kAXErrorSuccess && value && CFEqual(value, kCFBooleanFalse));
    if (value) CFRelease(value);
    return clear;
}

static BOOL shuttle_ordinary(AXUIElementRef window) {
    CFTypeRef role = NULL;
    AXError status = AXUIElementCopyAttributeValue(window, kAXSubroleAttribute, &role);
    BOOL standard = status == kAXErrorSuccess && role && CFEqual(role, kAXStandardWindowSubrole);
    if (role) CFRelease(role);
    return standard && shuttle_clear(window, kAXMinimizedAttribute, NO)
        && shuttle_clear(window, CFSTR("AXFullScreen"), YES) && shuttle_clear(window, kAXModalAttribute, YES);
}

// No title or geometry fallback if the exact AX/CG binding disappeared.
static AXUIElementRef shuttle_copy_window(ShuttleKey key, CFAbsoluteTime deadline) {
    OinkGetWindow getWindow = window_id_function();
    if (!getWindow) return NULL;
    AXUIElementRef app = AXUIElementCreateApplication(key.pid);
    AXUIElementSetMessagingTimeout(app, ShuttleTimeout);
    CFArrayRef windows = copy_ax_windows(app);
    CFRelease(app);
    AXUIElementRef match = NULL;
    for (id candidate in (__bridge NSArray *)windows) {
        if (CFAbsoluteTimeGetCurrent() >= deadline) break;
        AXUIElementRef window = (__bridge AXUIElementRef)candidate;
        AXUIElementSetMessagingTimeout(window, ShuttleTimeout);
        CGWindowID number = 0;
        if (getWindow(window, &number) == kAXErrorSuccess && number == key.number) {
            match = (AXUIElementRef)CFRetain(window);
            break;
        }
    }
    if (windows) CFRelease(windows);
    return match;
}

static BOOL shuttle_current(ShuttleKey key, CGRect frame) {
    ShuttleWindow live;
    return shuttle_record(window_record(key.number), &live) && shuttle_same(key, live.key)
        && CGRectEqualToRect(frame, shuttle_rect(live.frame));
}

// Verify BOTH displays after the potentially slow AX reads. A stale source
// rectangle cannot turn a physical display or another slot into a target.
static BOOL shuttle_arranged(const ShuttleMove *move) {
    BOOL sending = move->to.id == move->display;
    ShuttleScreen extension = sending ? move->to : move->from;
    ShuttleScreen physical = sending ? move->from : move->to;
    if (extension.id != move->display || physical.id == extension.id) return NO;
    ShuttleScreen screens[32];
    int32_t n = oink_shuttle_screens(move->display, extension.bounds, screens, 32);
    for (int32_t i = 1; i < n; i++) {
        if (screens[i].id == physical.id && CGRectEqualToRect(shuttle_rect(screens[i].bounds), shuttle_rect(physical.bounds))) return YES;
    }
    return NO;
}

static int32_t shuttle_apply(const ShuttleMove *move, AXUIElementRef window, ShuttleActive active,
                             const void *context, CFAbsoluteTime deadline, OinkRect *actual) {
    CGRect before = CGRectZero, target = shuttle_rect(move->target);
    if (!valid_rect(target) || !oink_vdisplay_window_on(move->target, move->to.bounds)
        || !oink_vdisplay_window_on(move->window.frame, move->from.bounds)) return ShuttleDisplay;
    if (!shuttle_ordinary(window) || !ax_movable_frame(window, &before)) return ShuttleUnsupported;
    if (!CGRectEqualToRect(before, shuttle_rect(move->window.frame))) return ShuttleUnavailable;
    if (!shuttle_arranged(move)) return ShuttleDisplay;
    if (move->focused) {
        ShuttleWindow focused;
        if (oink_shuttle_focus(0, &focused) != 0 || !shuttle_same(move->window.key, focused.key)) return ShuttleUnavailable;
    }
    if (!shuttle_current(move->window.key, before) || CGEventSourceButtonState(kCGEventSourceStateCombinedSessionState, kCGMouseButtonLeft)) return ShuttleUnavailable;
    if (CFAbsoluteTimeGetCurrent() >= deadline) return ShuttleFailed;
    if (!active(context)) return ShuttleCancelled;
    // Move before resizing, since applications clamp against the screen they
    // currently occupy. Recheck the lease between synchronous AX writes.
    if (ax_set_point(window, target.origin) != kAXErrorSuccess) return ShuttleFailed;
    if (!CGSizeEqualToSize(before.size, target.size)) {
        if (CGEventSourceButtonState(kCGEventSourceStateCombinedSessionState, kCGMouseButtonLeft) || !active(context)) return ShuttleCancelled;
        AXError resized = ax_set_size(window, target.size);
        if (resized == kAXErrorSuccess) {
            if (CGEventSourceButtonState(kCGEventSourceStateCombinedSessionState, kCGMouseButtonLeft) || !active(context)) return ShuttleCancelled;
            (void)ax_set_point(window, target.origin);
        }
    }
    // Some apps round or clamp an accepted size. Only publish the actual
    // resting frame after AX and WindowServer agree on two successive reads.
    CGRect previous = CGRectNull;
    for (int i = 0; i < 10 && CFAbsoluteTimeGetCurrent() < deadline; i++) {
        [NSThread sleepForTimeInterval:0.02];
        if (CGEventSourceButtonState(kCGEventSourceStateCombinedSessionState, kCGMouseButtonLeft) || !active(context)) return ShuttleCancelled;
        CGRect frame = CGRectZero;
        if (!ax_rect(window, &frame)) return ShuttleFailed;
        if (!oink_vdisplay_window_on(shuttle_frame(frame), move->to.bounds) || !shuttle_current(move->window.key, frame)) {
            previous = CGRectNull;
            continue;
        }
        if (CGRectEqualToRect(previous, frame)) {
            if (!shuttle_arranged(move)) return ShuttleDisplay;
            *actual = shuttle_frame(frame);
            return 0;
        }
        previous = frame;
    }
    return ShuttleFailed;
}

int32_t oink_shuttle_place(const ShuttleMove *move, ShuttleActive active, const void *context, OinkRect *actual) {
    @autoreleasepool {
        if ([NSThread isMainThread] || !window_id_function()) return ShuttleUnsupported;
        if (!AXIsProcessTrusted()) return ShuttlePermission;
        if (!active(context)) return ShuttleCancelled;
        if (!shuttle_current(move->window.key, shuttle_rect(move->window.frame))) return ShuttleUnavailable;
        CFAbsoluteTime deadline = CFAbsoluteTimeGetCurrent() + 0.8;
        AXUIElementRef window = shuttle_copy_window(move->window.key, deadline);
        if (!window) return ShuttleUnavailable;
        int32_t result = shuttle_apply(move, window, active, context, deadline, actual);
        CFRelease(window);
        return result;
    }
}
