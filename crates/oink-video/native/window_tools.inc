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
        }) || result.items[0].id != display || result.n < 2 || result.n > capacity
            || !CGRectEqualToRect(shuttle_rect(result.items[0].bounds), shuttle_rect(expected))) return ShuttleDisplay;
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

// Routine scans never query application labels or window contents. The
// launch stamp fences PID reuse across application restarts.
static BOOL shuttle_record(NSDictionary *record, ShuttleWindow *out) {
    CGRect frame = CGRectZero;
    pid_t pid = [record[(id)kCGWindowOwnerPID] intValue];
    CGWindowID number = [record[(id)kCGWindowNumber] unsignedIntValue];
    if (!number || pid <= 0 || pid == getpid() || [record[(id)kCGWindowLayer] intValue] != 0
        || [record[(id)kCGWindowSharingState] intValue] == kCGWindowSharingNone
        || !([record[(id)kCGWindowAlpha] doubleValue] > 0)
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
static AXUIElementRef shuttle_copy_window(ShuttleKey key, CFAbsoluteTime deadline, bool *single);

static int32_t shuttle_focus(int32_t allowedPID, BOOL allowPanel, ShuttleWindow *out) {
    @autoreleasepool {
        OinkGetWindow getWindow = window_id_function();
        if ([NSThread isMainThread] || !getWindow) return ShuttleUnsupported;
        if (!AXIsProcessTrusted()) return ShuttlePermission;
        NSRunningApplication *front = NSWorkspace.sharedWorkspace.frontmostApplication;
        if (!front) return ShuttleUnavailable;
        if (shuttle_own(front)) {
            // Invoking the Operate menu can make the Oink panel key. The
            // frontmost ordinary app behind it is the recent candidate. Never
            // fall through to a background window when a different app is key.
            if (!allowPanel) return ShuttleUnavailable;
            CFAbsoluteTime deadline = CFAbsoluteTimeGetCurrent() + 0.3;
            pid_t recent = 0;
            for (NSDictionary *record in shuttle_records()) {
                if (CFAbsoluteTimeGetCurrent() >= deadline) break;
                if (!shuttle_record(record, out)) continue;
                if (!recent) recent = out->key.pid;
                if (allowedPID && recent != allowedPID) return ShuttleUnavailable;
                if (recent != out->key.pid) continue;
                AXUIElementRef window = shuttle_copy_window(out->key, deadline, NULL);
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
        if (pid <= 0 || (allowedPID && pid != allowedPID)
            || front.activationPolicy != NSApplicationActivationPolicyRegular) return ShuttleUnavailable;
        AXUIElementRef app = AXUIElementCreateApplication(pid);
        if (AXUIElementSetMessagingTimeout(app, ShuttleTimeout) != kAXErrorSuccess) {
            CFRelease(app);
            return ShuttleUnavailable;
        }
        CFTypeRef value = NULL;
        AXError status = AXUIElementCopyAttributeValue(app, kAXFocusedWindowAttribute, &value);
        CGWindowID number = 0;
        if (status == kAXErrorSuccess && value && CFGetTypeID(value) == AXUIElementGetTypeID()) {
            AXUIElementRef window = (AXUIElementRef)value;
            pid_t owner = 0;
            if (AXUIElementSetMessagingTimeout(window, ShuttleTimeout) != kAXErrorSuccess
                || AXUIElementGetPid(window, &owner) != kAXErrorSuccess || owner != pid
                || getWindow(window, &number) != kAXErrorSuccess) number = 0;
        }
        if (value) CFRelease(value);
        CFRelease(app);
        if (!number || !shuttle_record(window_record(number), out) || out->key.pid != pid) return ShuttleUnavailable;
        return 0;
    }
}

int32_t oink_shuttle_focus(int32_t allowedPID, ShuttleWindow *out) {
    return shuttle_focus(allowedPID, !allowedPID, out);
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

static BOOL shuttle_bound(AXUIElementRef window, ShuttleKey key) {
    pid_t pid = 0;
    CGWindowID number = 0;
    OinkGetWindow getWindow = window_id_function();
    return getWindow && AXUIElementGetPid(window, &pid) == kAXErrorSuccess && pid == key.pid
        && getWindow(window, &number) == kAXErrorSuccess && number == key.number;
}

static CFArrayRef shuttle_copy_windows(pid_t pid) {
    AXUIElementRef app = AXUIElementCreateApplication(pid);
    CFArrayRef windows = AXUIElementSetMessagingTimeout(app, ShuttleTimeout) == kAXErrorSuccess
        ? copy_ax_windows(app) : NULL;
    CFRelease(app);
    return windows;
}

// No title or geometry fallback if the exact AX/CG binding disappeared.
static AXUIElementRef shuttle_copy_window(ShuttleKey key, CFAbsoluteTime deadline, bool *single) {
    CFArrayRef windows = shuttle_copy_windows(key.pid);
    if (single) *single = windows && CFArrayGetCount(windows) == 1;
    AXUIElementRef match = NULL;
    for (id candidate in (__bridge NSArray *)windows) {
        if (CFAbsoluteTimeGetCurrent() >= deadline) break;
        if (CFGetTypeID((__bridge CFTypeRef)candidate) != AXUIElementGetTypeID()) continue;
        AXUIElementRef window = (__bridge AXUIElementRef)candidate;
        if (AXUIElementSetMessagingTimeout(window, ShuttleTimeout) == kAXErrorSuccess && shuttle_bound(window, key)) {
            match = (AXUIElementRef)CFRetain(window);
            break;
        }
    }
    if (windows) CFRelease(windows);
    return match;
}

static BOOL shuttle_current(ShuttleKey key, const CGRect *frame) {
    ShuttleWindow live;
    return shuttle_record(window_record(key.number), &live) && shuttle_same(key, live.key)
        && (!frame || CGRectEqualToRect(*frame, shuttle_rect(live.frame)));
}

static BOOL shuttle_same_display(ShuttleScreen a, ShuttleScreen b) {
    return a.id == b.id && CGRectEqualToRect(shuttle_rect(a.bounds), shuttle_rect(b.bounds));
}

// Focus can change Dock insets during the very move being verified. Insets
// are not monitor identity. Never tolerate an ID or bounds change, and still
// require explicit arrangements to fit the current destination work area.
bool oink_shuttle_resolve(ShuttleScreen extension, ShuttleScreen from, ShuttleScreen to,
                          const ShuttleScreen *screens, int32_t n, const OinkRect *target, OinkRect *area) {
    if (n < 2 || !shuttle_same_display(extension, screens[0])) return false;
    bool source = false;
    const ShuttleScreen *destination = NULL;
    for (int32_t i = 0; i < n; i++) {
        if (shuttle_same_display(from, screens[i])) source = true;
        if (shuttle_same_display(to, screens[i])) destination = &screens[i];
    }
    if (!source || !destination) return false;
    if (target && !CGRectContainsRect(shuttle_rect(destination->visible), shuttle_rect(*target))) return false;
    if (area) *area = destination->visible;
    return true;
}

// oink_shuttle_screens revalidates isolation even for a Mac-to-Mac scene.
static BOOL shuttle_arranged(ShuttleScreen extension, ShuttleScreen from, ShuttleScreen to,
                              const OinkRect *target, OinkRect *area) {
    ShuttleScreen screens[32];
    int32_t n = oink_shuttle_screens(extension.id, extension.bounds, screens, 32);
    return oink_shuttle_resolve(extension, from, to, screens, n, target, area);
}

static int32_t shuttle_open(ShuttleWindow subject, CFAbsoluteTime deadline, AXUIElementRef *out, bool *single) {
    if ([NSThread isMainThread] || !window_id_function()) return ShuttleUnsupported;
    if (!AXIsProcessTrusted()) return ShuttlePermission;
    CGRect frame = shuttle_rect(subject.frame);
    if (NSEvent.pressedMouseButtons || !shuttle_current(subject.key, &frame)) return ShuttleUnavailable;
    *out = shuttle_copy_window(subject.key, deadline, single);
    return *out ? 0 : ShuttleUnavailable;
}

// Do not choose between instances, even if the other instance is hidden or
// currently has no visible windows. An identifier is never used to launch.
static NSRunningApplication *shuttle_instance(NSString *bundle) {
    if (!bundle.length) return nil;
    NSArray<NSRunningApplication *> *apps = [NSRunningApplication runningApplicationsWithBundleIdentifier:bundle];
    NSRunningApplication *app = apps.count == 1 ? apps.firstObject : nil;
    if (!app || app.terminated || app.hidden || app.processIdentifier <= 0 || shuttle_own(app)
        || app.activationPolicy != NSApplicationActivationPolicyRegular
        || ![bundle isEqualToString:app.bundleIdentifier]) return nil;
    return app;
}

// Explicit restart recovery only. Require a single AX window, independently
// of any cap, visibility filter or race in the agent's earlier Quartz scan.
int32_t oink_shuttle_replacement(const uint8_t *bytes, size_t length, ShuttleKey *out) {
    @autoreleasepool {
        OinkGetWindow getWindow = window_id_function();
        if ([NSThread isMainThread] || !getWindow) return ShuttleUnsupported;
        if (!AXIsProcessTrusted()) return ShuttlePermission;
        NSString *bundle = [[NSString alloc] initWithBytes:bytes length:length encoding:NSUTF8StringEncoding];
        NSRunningApplication *app = shuttle_instance(bundle);
        if (!app) return 0;
        CFArrayRef windows = shuttle_copy_windows(app.processIdentifier);
        if (!windows) return 0;
        CGWindowID number = 0;
        if (CFArrayGetCount(windows) == 1) {
            AXUIElementRef window = (AXUIElementRef)CFArrayGetValueAtIndex(windows, 0);
            if (CFGetTypeID(window) != AXUIElementGetTypeID()
                || AXUIElementSetMessagingTimeout(window, ShuttleTimeout) != kAXErrorSuccess
                || getWindow(window, &number) != kAXErrorSuccess) number = 0;
        }
        CFRelease(windows);
        ShuttleWindow live;
        if (!number || !shuttle_record(window_record(number), &live) || live.key.pid != app.processIdentifier
            || ![app isEqual:shuttle_instance(bundle)]) return 0;
        *out = live.key;
        return 1;
    }
}

// Read only. An eligibility result is never a capability to move this window.
// The picker asks for a display label; a named scene asks for an unambiguous
// bundle identity. Neither ever reads AX titles, URLs or document attributes.
int32_t oink_shuttle_eligible(ShuttleWindow subject, ShuttleScreen from, ShuttleScreen extension,
                             bool label, char *text, size_t capacity) {
    @autoreleasepool {
        if (!oink_vdisplay_window_on(subject.frame, from.bounds)) return ShuttleDisplay;
        CFAbsoluteTime deadline = CFAbsoluteTimeGetCurrent() + 0.3;
        AXUIElementRef window = NULL;
        bool single = false;
        int32_t status = shuttle_open(subject, deadline, &window, &single);
        if (status) return status;
        CGRect frame = CGRectZero;
        BOOL movable = CFAbsoluteTimeGetCurrent() < deadline && shuttle_ordinary(window)
            && CFAbsoluteTimeGetCurrent() < deadline && ax_movable_frame(window, &frame);
        CFRelease(window);
        if (!movable) return ShuttleUnsupported;
        if (!CGRectEqualToRect(frame, shuttle_rect(subject.frame)) || CFAbsoluteTimeGetCurrent() >= deadline)
            return ShuttleUnavailable;
        if (!shuttle_arranged(extension, from, from, NULL, NULL)) return ShuttleDisplay;
        NSString *value = nil;
        if (text && (label || single)) {
            NSRunningApplication *app = [NSRunningApplication runningApplicationWithProcessIdentifier:subject.key.pid];
            if (label) value = app.localizedName;
            else if ([app isEqual:shuttle_instance(app.bundleIdentifier)]) value = app.bundleIdentifier;
        }
        if (!AXIsProcessTrusted()) return ShuttlePermission;
        if (!shuttle_current(subject.key, &frame) || NSEvent.pressedMouseButtons || CFAbsoluteTimeGetCurrent() >= deadline)
            return ShuttleUnavailable;
        NSUInteger length = [value lengthOfBytesUsingEncoding:NSUTF8StringEncoding];
        if (!length || length >= capacity || ![value getCString:text maxLength:capacity encoding:NSUTF8StringEncoding])
            return 0;
        return (int32_t)length;
    }
}

typedef struct {
    const ShuttleMove *move;
    ShuttleScreen extension;
    AXUIElementRef window;
    ShuttleActive active;
    const void *context;
    CFAbsoluteTime deadline;
    bool arrange;
    OinkRect visible;
} ShuttleJob;

// Synchronous worker only. While a move is in flight the CG frame may lag
// AX; both must agree exactly before the first write and at settlement.
static int32_t shuttle_ready(ShuttleJob *job, BOOL exact, CGRect *frame) {
    const ShuttleMove *move = job->move;
    if (!job->active(job->context) || NSEvent.pressedMouseButtons) return ShuttleCancelled;
    if (CFAbsoluteTimeGetCurrent() >= job->deadline) return ShuttleFailed;
    if (!shuttle_bound(job->window, move->window.key)) return ShuttleUnavailable;
    if (!shuttle_ordinary(job->window) || !ax_movable_frame(job->window, frame)) return ShuttleUnsupported;
    if (move->focused) {
        ShuttleWindow focused;
        if (shuttle_focus(move->window.key.pid, YES, &focused) != 0
            || !shuttle_same(move->window.key, focused.key)) return ShuttleUnavailable;
    }
    if (!shuttle_arranged(job->extension, move->from, move->to,
                          job->arrange ? &move->target : NULL, &job->visible)) return ShuttleDisplay;
    if (!shuttle_current(move->window.key, exact ? frame : NULL)) return ShuttleUnavailable;
    if (CFAbsoluteTimeGetCurrent() >= job->deadline) return ShuttleFailed;
    if (NSEvent.pressedMouseButtons || !job->active(job->context)) return ShuttleCancelled;
    return 0;
}

// Don't position a wide window halfway onto an adjacent display while
// shrinking it, or leave a minimum-width app hanging over the right edge.
// A transfer, unlike an arrangement, preserves a partially off-screen home.
static CGPoint shuttle_origin(const ShuttleJob *job, CGSize size) {
    CGRect frame = shuttle_rect(job->move->target);
    if (!job->arrange) return frame.origin;
    frame.size = size;
    OinkRect area = job->visible;
    return shuttle_rect(oink_vdisplay_return_frame(shuttle_frame(frame), area, area)).origin;
}

// Carrying a portrait-height window into a shorter display can trigger
// AppKit's own fit while AX is restoring its width. Shrink it in place
// first when possible. Never grow a window against the source limits.
bool oink_shuttle_shrink_first(OinkRect start, OinkRect target, OinkRect destination) {
    return (start.width > destination.width || start.height > destination.height)
        && target.width <= start.width && target.height <= start.height
        && target.width <= destination.width && target.height <= destination.height;
}

static int32_t shuttle_resize(ShuttleJob *job, CGRect *frame) {
    AXError resized = ax_set_size(job->window, shuttle_rect(job->move->target).size);
    if (job->arrange && resized != kAXErrorSuccess && resized != kAXErrorAttributeUnsupported)
        return ShuttleFailed;
    return shuttle_ready(job, NO, frame);
}

static int32_t shuttle_apply(ShuttleJob *job, OinkRect *actual) {
    const ShuttleMove *move = job->move;
    CGRect frame = CGRectZero, target = shuttle_rect(move->target);
    int32_t status = shuttle_ready(job, YES, &frame);
    if (status) return status;
    if (!CGRectEqualToRect(frame, shuttle_rect(move->window.frame))) return ShuttleUnavailable;
    BOOL resizing = !CGSizeEqualToSize(frame.size, target.size);
    if (resizing && move->from.id != move->to.id
        && oink_shuttle_shrink_first(move->window.frame, move->target, job->visible)) {
        status = shuttle_resize(job, &frame);
        if (status) return status;
    }
    CGPoint origin = shuttle_origin(job, frame.size);
    if (!CGPointEqualToPoint(frame.origin, origin)) {
        if (ax_set_point(job->window, origin) != kAXErrorSuccess) return ShuttleFailed;
        if (resizing) {
            status = shuttle_ready(job, NO, &frame);
            if (status) return status;
        }
    }
    if (resizing) {
        // Moving to a smaller screen may itself have changed the size.
        if (!CGSizeEqualToSize(frame.size, target.size)) {
            status = shuttle_resize(job, &frame);
            if (status) return status;
        }
        origin = shuttle_origin(job, frame.size);
        if (!CGPointEqualToPoint(frame.origin, origin) && ax_set_point(job->window, origin) != kAXErrorSuccess)
            return ShuttleFailed;
    }

    BOOL mayReanchor = job->arrange && resizing;
    CGRect previous = CGRectNull;
    for (int i = 0; i < 10 && CFAbsoluteTimeGetCurrent() < job->deadline; i++) {
        [NSThread sleepForTimeInterval:0.02];
        if (NSEvent.pressedMouseButtons || !job->active(job->context)) return ShuttleCancelled;
        if (!ax_rect(job->window, &frame)) return ShuttleFailed;
        if (!oink_vdisplay_window_on(shuttle_frame(frame), move->to.bounds) || !shuttle_current(move->window.key, &frame)) {
            previous = CGRectNull;
            continue;
        }
        if (CGRectEqualToRect(previous, frame)) {
            status = shuttle_ready(job, YES, &frame);
            if (status) return status;
            if (CGRectEqualToRect(previous, frame)) {
                // An asynchronous resize may have settled after the last AX
                // write, e.g. fill -> right. Only correct our own old origin,
                // once, when the measured size now requires a different one.
                if (mayReanchor && CGPointEqualToPoint(frame.origin, origin)) {
                    CGPoint fitted = shuttle_origin(job, frame.size);
                    if (!CGPointEqualToPoint(fitted, origin)) {
                        if (ax_set_point(job->window, fitted) != kAXErrorSuccess) return ShuttleFailed;
                        mayReanchor = NO;
                        previous = CGRectNull;
                        continue;
                    }
                }
                *actual = shuttle_frame(frame);
                return 0;
            }
            previous = CGRectNull;
            continue;
        }
        previous = frame;
    }
    return ShuttleFailed;
}

static int32_t shuttle_move(const ShuttleMove *move, ShuttleScreen extension, bool arrange,
                            ShuttleActive active, const void *context, OinkRect *actual) {
    @autoreleasepool {
        if (!active(context)) return ShuttleCancelled;
        if (extension.id != move->display || !valid_rect(shuttle_rect(move->target))
            || !oink_vdisplay_window_on(move->target, move->to.bounds)
            || !oink_vdisplay_window_on(move->window.frame, move->from.bounds)) return ShuttleDisplay;
        ShuttleJob job = { move, extension, NULL, active, context, CFAbsoluteTimeGetCurrent() + 0.8, arrange, move->to.visible };
        int32_t status = shuttle_open(move->window, job.deadline, &job.window, NULL);
        if (status) return status;
        status = shuttle_apply(&job, actual);
        CFRelease(job.window);
        return status;
    }
}

int32_t oink_shuttle_place(const ShuttleMove *move, ShuttleActive active, const void *context, OinkRect *actual) {
    BOOL sending = move->to.id == move->display;
    if (sending == (move->from.id == move->display)) return ShuttleDisplay;
    return shuttle_move(move, sending ? move->to : move->from, false, active, context, actual);
}

int32_t oink_shuttle_arrange(const ShuttleMove *move, ShuttleScreen extension, ShuttleActive active,
                              const void *context, OinkRect *actual) {
    if ((move->focused && move->to.id != extension.id)
        || !CGRectContainsRect(shuttle_rect(move->to.visible), shuttle_rect(move->target))) return ShuttleDisplay;
    return shuttle_move(move, extension, true, active, context, actual);
}
