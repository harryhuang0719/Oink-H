//! Standalone AppKit event loop for a process without the main application UI.
use std::ffi::c_void;

#[link(name = "AppKit", kind = "framework")]
unsafe extern "C" {
    fn NSApplicationLoad() -> bool;
}
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFRunLoopDefaultMode: *const c_void;
    static kCFRunLoopCommonModes: *const c_void;
    fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, return_after_source: u8) -> i32;
    fn CFRunLoopGetMain() -> *mut c_void;
    fn CFAbsoluteTimeGetCurrent() -> f64;
    fn CFRunLoopTimerCreate(
        allocator: *const c_void,
        fire_date: f64,
        interval: f64,
        flags: usize,
        order: isize,
        callout: extern "C" fn(*mut c_void, *mut c_void),
        context: *mut c_void,
    ) -> *mut c_void;
    fn CFRunLoopAddTimer(run_loop: *mut c_void, timer: *mut c_void, mode: *const c_void);
}

extern "C" fn keep_alive(_timer: *mut c_void, _info: *mut c_void) {}
#[link(name = "objc")]
unsafe extern "C" {
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
}

struct Pool(*mut c_void);
impl Pool {
    fn new() -> Self {
        // SAFETY: The pool is pushed and popped on this same main thread.
        Self(unsafe { objc_autoreleasePoolPush() })
    }
}
impl Drop for Pool {
    fn drop(&mut self) {
        // SAFETY: This unique guard consumes its thread-local pool exactly once.
        unsafe { objc_autoreleasePoolPop(self.0) };
    }
}

/// Process Quartz callbacks on the main thread while the display owner or
/// manual capture probe performs blocking operations on its worker.
pub fn run(work: impl FnOnce() -> anyhow::Result<()> + Send + 'static) -> anyhow::Result<()> {
    let _outer_pool = Pool::new();
    anyhow::ensure!(
        // SAFETY: Rust main calls this before creating workers. NSApplicationLoad
        // is the public AppKit initializer for non-Cocoa entry points and is idempotent.
        unsafe { NSApplicationLoad() },
        "could not initialize the AppKit capture host"
    );
    // A run loop without sources returns immediately and never drains the
    // main dispatch queue, which extended-display configuration relies on.
    // SAFETY: Main-thread CoreFoundation calls; the timer lives for the process.
    unsafe {
        let timer = CFRunLoopTimerCreate(
            std::ptr::null(),
            CFAbsoluteTimeGetCurrent() + 1.0,
            1.0,
            0,
            0,
            keep_alive,
            std::ptr::null_mut(),
        );
        CFRunLoopAddTimer(CFRunLoopGetMain(), timer, kCFRunLoopCommonModes);
    }
    let worker = std::thread::Builder::new()
        .name("oink-display-worker".into())
        .spawn(work)?;
    while !worker.is_finished() {
        let _pool = Pool::new();
        // SAFETY: The exported mode is a process-lifetime CFString; this runs
        // only the main thread's default mode, in bounded 100 ms intervals.
        let result = unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, 0.1, 0) };
        if result == 1 {
            // kCFRunLoopRunFinished: no installed sources yet; avoid spinning.
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
    }
    match worker.join() {
        Ok(result) => result,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}
