//! Standalone AppKit event loop for a process without the main application UI.
unsafe extern "C" {
    fn oink_display_application_init() -> bool;
    fn oink_display_application_run();
    fn oink_display_application_stop();
}

struct StopOnExit;
impl Drop for StopOnExit {
    fn drop(&mut self) {
        // SAFETY: Schedules a process-local wake on the initialized main loop.
        unsafe { oink_display_application_stop() }
    }
}

/// Pump WindowServer events on the main thread. A bare CFRunLoop services
/// dispatch blocks but can miss another process's display reconfigurations.
pub fn run(work: impl FnOnce() -> anyhow::Result<()> + Send + 'static) -> anyhow::Result<()> {
    // SAFETY: The native entry checks that this is the main thread.
    let initialized = unsafe { oink_display_application_init() };
    anyhow::ensure!(initialized, "could not initialize display event handling");
    let worker = std::thread::Builder::new()
        .name("oink-display-worker".into())
        .spawn(move || {
            let _stop = StopOnExit;
            work()
        })?;
    // SAFETY: We initialized the private, windowless application above.
    unsafe { oink_display_application_run() };
    match worker.join() {
        Ok(result) => result,
        Err(panic) => std::panic::resume_unwind(panic),
    }
}
