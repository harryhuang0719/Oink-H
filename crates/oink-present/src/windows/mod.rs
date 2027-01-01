//! One thread per stream owns the graphics device, the decoder and the swap
//! chain. Preserve the reference chain, not a queue of pictures to play back.

mod cursor;
mod decoder;
mod surface;
mod window;

use crate::schedule::{Batch, Budget, Ready, Target};
use crate::{CursorOverlay, Event, EventCallback, Frame, Presentation, Rect, Stats};
use anyhow::{Context, Result, anyhow, bail};
use decoder::{Decoder, Picture};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use surface::{Gpu, Output, Swap};
pub(crate) use window::PictureWindow;
use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFSTARTUP_LITE, MFShutdown, MFStartup};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
};

/// How long the thread waits for a frame before checking the window size again.
const IDLE: Duration = Duration::from_millis(100);
/// A window smaller than this in either direction has nothing to draw into.
const MIN_WINDOW: u32 = 8;
/// Consecutive decoder failures, each after a fresh keyframe, before giving up.
const MAX_FAILURES: u32 = 5;
const START_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Default)]
struct Shared {
    stats: Mutex<Stats>,
    // Independent of the packet queue: closing must not decode a backlog.
    stopped: AtomicBool,
}

/// The picture window disappeared: its viewer is closing, which is no failure.
#[derive(Debug)]
struct WindowGone;

impl std::fmt::Display for WindowGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the picture window is gone")
    }
}

impl std::error::Error for WindowGone {}

pub(crate) struct Presenter {
    window: Arc<PictureWindow>,
    commands: mpsc::Sender<Frame>,
    shared: Arc<Shared>,
}

impl Presenter {
    pub fn start(window: PictureWindow, on_event: EventCallback, clock: Option<fn() -> u32>) -> Result<Self> {
        // SAFETY: reading the calling thread's identifier has no preconditions.
        if window.thread() == Some(unsafe { GetCurrentThreadId() }) {
            bail!("the presentation pipeline must not start on the picture window's own thread");
        }
        let window = Arc::new(window);
        let (commands, receiver) = mpsc::channel();
        let (ready, started) = mpsc::sync_channel(1);
        let shared = Arc::new(Shared::default());
        // Detached: the thread ends by itself on disconnect, releases the swap
        // chain and only then lets go of the window, which closes it.
        std::thread::Builder::new()
            .name("oink-present".into())
            .spawn({
                let window = Arc::clone(&window);
                let shared = Arc::clone(&shared);
                move || run(&window, &receiver, &on_event, &shared, &ready, clock)
            })
            .context("the presentation thread could not start")?;
        match started.recv_timeout(START_TIMEOUT) {
            Ok(Ok(())) => Ok(Self {
                window,
                commands,
                shared,
            }),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(anyhow!("the graphics device did not start in time")),
        }
    }

    pub fn submit(&self, frame: Frame) {
        let _ = self.commands.send(frame);
    }

    pub fn set_refresh_hz(&self, hz: u32) {
        self.window.set_refresh_hz(hz);
    }

    pub fn refresh_hz(&self) -> u32 {
        self.window.refresh_hz()
    }

    pub fn cursor_available(&self) -> bool {
        self.window.cursor_available()
    }

    pub fn set_cursor(&self, cursor: Option<CursorOverlay>) {
        self.window.set_cursor(cursor);
    }

    pub fn place(&self, rect: Rect, visible: bool) {
        self.window.place(rect, visible);
    }

    pub fn clip_height(&self, height: Option<i32>) {
        self.window.clip_height(height);
    }

    pub fn hide(&self) {
        self.window.hide();
    }

    pub fn take_stats(&self) -> Stats {
        std::mem::take(&mut *lock(&self.shared.stats))
    }
}

impl Drop for Presenter {
    fn drop(&mut self) {
        // Never waits: the owner may be the window's thread, which the
        // graphics system can message while the pipeline shuts down.
        self.shared.stopped.store(true, Ordering::Release);
        self.window.hide();
    }
}

/// What travels through the decoder with each frame.
struct Meta {
    generation: u64,
    rtp_timestamp: u32,
    size: (u32, u32),
    first_packet: Instant,
    completed: Instant,
    decode_started: Instant,
}

struct Decoded {
    picture: Picture<Meta>,
    ready: Instant,
}

struct Shown {
    picture: Picture<Meta>,
    window: (u32, u32),
}

struct Pipeline<'a> {
    window: &'a PictureWindow,
    on_event: &'a EventCallback,
    stats: &'a Mutex<Stats>,
    clock: Option<fn() -> u32>,
    // Declared before the device so they are released first.
    last: Option<Shown>,
    decoder: Option<(Decoder<Meta>, (u32, u32))>,
    output: Output,
    gpu: Gpu,
    awaiting_keyframe: bool,
    failures: u32,
    /// Consecutive batches that exceeded the backlog limit.
    behind: usize,
    generation: u64,
    budget: Budget,
}

fn run(
    window: &PictureWindow,
    commands: &mpsc::Receiver<Frame>,
    on_event: &EventCallback,
    shared: &Shared,
    ready: &mpsc::SyncSender<Result<()>>,
    clock: Option<fn() -> u32>,
) {
    // SAFETY: this thread initializes COM and Media Foundation for itself and
    // balances both below, after every object created here is released.
    let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if com.is_err() {
        let _ = ready.send(Err(anyhow!("COM could not be initialized ({com:?})")));
        return;
    }
    // SAFETY: as above.
    if let Err(error) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) } {
        let _ = ready.send(Err(anyhow!("Media Foundation is unavailable: {error}")));
        // SAFETY: balances the successful initialization above.
        unsafe { CoUninitialize() };
        return;
    }
    // SAFETY: adjusting this thread's own priority.
    let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL) };
    match Pipeline::new(window, on_event, &shared.stats, clock) {
        Ok(mut pipeline) => {
            let _ = ready.send(Ok(()));
            if let Err(error) = pipeline.serve(commands, &shared.stopped)
                // A failure while the window disappears is the viewer closing.
                && !shared.stopped.load(Ordering::Acquire)
                && !error.is::<WindowGone>()
                && window.client_size().is_some()
            {
                tracing::warn!(error = %format!("{error:#}"), "extended display presentation failed");
                on_event(Event::Failed(format!("{error:#}")));
            }
        }
        Err(error) => {
            let _ = ready.send(Err(error));
        }
    }
    // SAFETY: the pipeline and all its COM objects were dropped above.
    unsafe {
        let _ = MFShutdown();
        CoUninitialize();
    }
}

impl<'a> Pipeline<'a> {
    fn new(
        window: &'a PictureWindow,
        on_event: &'a EventCallback,
        stats: &'a Mutex<Stats>,
        clock: Option<fn() -> u32>,
    ) -> Result<Self> {
        let gpu = Gpu::new()?;
        // Fail now, while the stream can still be shown another way.
        drop(Decoder::<Meta>::new(&gpu.manager, None)?);
        let size = window.client_size().ok_or(WindowGone)?;
        let output = Output::new(&gpu, window.handle(), size)?;
        Ok(Self {
            window,
            on_event,
            stats,
            clock,
            last: None,
            decoder: None,
            output,
            gpu,
            awaiting_keyframe: true,
            failures: 0,
            behind: 0,
            generation: 0,
            budget: Budget::default(),
        })
    }

    fn serve(&mut self, commands: &mpsc::Receiver<Frame>, stopped: &AtomicBool) -> Result<()> {
        let mut batch = Batch::default();
        let mut next = None;
        while !stopped.load(Ordering::Acquire) {
            let first = match next.take().map_or_else(|| commands.recv_timeout(IDLE), Ok) {
                Ok(frame) => frame,
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => {
                    self.follow_window()?;
                    continue;
                }
            };
            batch.push(first);
            while let Ok(frame) = commands.try_recv() {
                if stopped.load(Ordering::Acquire) {
                    return Ok(());
                }
                batch.push(frame);
            }
            let (submitted, behind) = batch.finish(&mut self.behind);
            {
                let mut stats = lock(self.stats);
                stats.submitted += submitted as u64;
                stats.dropped += (submitted - batch.frames.len()) as u64;
            }
            if behind {
                tracing::warn!(waiting = submitted, "extended display decoding stays behind the stream");
                // Keep the decoder: the next IDR resets its reference chain.
                self.awaiting_keyframe = true;
                self.budget.reset();
                (self.on_event)(Event::KeyframeNeeded);
                continue;
            }
            let ready = self.decode(batch.frames.drain(..), submitted > 2, stopped)?;
            // An arrival during decode is already a reason to skip any extra
            // work. Carry it straight into the next wake without waiting.
            next = commands.try_recv().ok();
            if stopped.load(Ordering::Acquire) {
                break;
            }
            let Some((newest, replaced)) = ready.select(next.is_some(), |first, latest| {
                self.show(first, Some(&latest.picture.meta))
            })?
            else {
                continue;
            };
            if replaced {
                lock(self.stats).superseded += 1;
            }
            if stopped.load(Ordering::Acquire) {
                break;
            }
            self.show(newest, None)?;
            self.failures = 0;
        }
        Ok(())
    }

    fn decode(
        &mut self,
        frames: impl Iterator<Item = Frame>,
        burst: bool,
        stopped: &AtomicBool,
    ) -> Result<Ready<Decoded>> {
        let mut ready = Ready::Empty;
        for frame in frames {
            if stopped.load(Ordering::Acquire) {
                return Ok(Ready::Empty);
            }
            if self.awaiting_keyframe && !frame.keyframe {
                lock(self.stats).dropped += 1;
                continue;
            }
            let size = (frame.width, frame.height);
            if frame.keyframe {
                // Even a same-size IDR can drain samples still held from the
                // old chain. They must not become current after recovery.
                self.generation += 1;
                self.budget.reset();
            }
            if frame.keyframe && self.decoder.as_ref().is_none_or(|(_, decoding)| *decoding != size) {
                // A new picture size starts a new decoder; the last picture
                // shown belongs to the old one.
                self.last = None;
                self.decoder = None;
                self.decoder = Some((Decoder::new(&self.gpu.manager, Some(size))?, size));
            }
            let Some((decoder, _)) = self.decoder.as_mut() else {
                bail!("a frame arrived without a decoder");
            };
            let meta = Meta {
                generation: self.generation,
                rtp_timestamp: frame.rtp_timestamp,
                size,
                first_packet: frame.first_packet,
                completed: frame.completed,
                decode_started: Instant::now(),
            };
            let result = decoder.decode(
                &frame.data,
                frame.rtp_timestamp,
                self.window.refresh_hz(),
                meta,
                |picture| {
                    let decoded = Instant::now();
                    let started = picture.meta.decode_started;
                    let generation = picture.meta.generation;
                    let superseded = ready.push(
                        Decoded {
                            picture,
                            ready: decoded,
                        },
                        generation,
                        self.generation,
                        burst,
                    );
                    let mut stats = lock(self.stats);
                    stats.decoded += 1;
                    stats.decode.add(started, decoded);
                    stats.superseded += superseded;
                },
            );
            match result {
                Ok(()) => {
                    self.awaiting_keyframe = false;
                    let held = decoder.held() as u64;
                    if held > 0 {
                        let mut stats = lock(self.stats);
                        stats.decoder_held_max = stats.decoder_held_max.max(held);
                    }
                }
                Err(error) => {
                    self.failures += 1;
                    tracing::warn!(error = %format!("{error:#}"), failures = self.failures, "extended display frame could not be decoded");
                    if self.failures >= MAX_FAILURES {
                        return Err(error.context("the H.264 decoder keeps failing"));
                    }
                    ready = Ready::Empty;
                    self.budget.reset();
                    self.restart();
                }
            }
        }
        Ok(ready)
    }

    /// Drops the decoder's state and asks for a keyframe to continue from.
    fn restart(&mut self) {
        self.decoder = None;
        self.awaiting_keyframe = true;
        (self.on_event)(Event::KeyframeNeeded);
    }

    /// `newer` is present only for the optional first picture of a pair.
    /// Refused optional swaps do not become current or produce events.
    fn show(&mut self, decoded: Decoded, newer: Option<&Meta>) -> Result<bool> {
        let Decoded { picture, ready } = decoded;
        let window = self.window.client_size().ok_or(WindowGone)?;
        let drawn = drawable(window);
        let hz = self.window.refresh_hz();
        let target = self.window.visible_epoch().filter(|_| drawn).map(|visibility| Target {
            visibility,
            client: window,
            hz,
        });
        let started = Instant::now();
        let swap = if let Some(newest) = newer {
            if !target.is_some_and(|target| {
                self.budget.allows(
                    target,
                    picture.meta.first_packet,
                    newest.first_packet,
                    (picture.meta.rtp_timestamp, newest.rtp_timestamp),
                    started,
                )
            }) {
                return Ok(false);
            }
            Swap::SpareRefresh
        } else {
            Swap::Latest
        };
        self.budget.reset();
        // A collapsed window is drawn into once it has a size again.
        let mut stamp = None;
        if drawn {
            if self.output.present(&self.gpu, &picture, window, hz, swap)? {
                // Take both clocks on return, before statistics or event delivery.
                let presented = Instant::now();
                if let Some(target) = target {
                    let at_us = self.clock.map(|clock| clock());
                    if self.window.visible_epoch() == Some(target.visibility) {
                        self.budget.swapped(target, started, presented);
                        stamp = at_us.map(|at_us| Presentation {
                            instant: presented,
                            at_us,
                        });
                    }
                }
                let mut stats = lock(self.stats);
                stats.record_picture(picture.meta.size, window);
                stats.receive.add(picture.meta.first_packet, picture.meta.completed);
                stats.queue.add(picture.meta.completed, picture.meta.decode_started);
                stats.present.add(ready, presented);
                stats.total.add(picture.meta.first_packet, presented);
            } else if swap == Swap::SpareRefresh {
                return Ok(false);
            }
            if self
                .last
                .as_ref()
                .is_none_or(|last| last.picture.meta.size != picture.meta.size || !drawable(last.window))
            {
                self.window.picture_size(picture.meta.size);
            }
        }
        (self.on_event)(Event::Presented {
            width: picture.meta.size.0,
            height: picture.meta.size.1,
            rtp_timestamp: picture.meta.rtp_timestamp,
            stamp,
        });
        self.last = Some(Shown {
            picture,
            window: if drawn { window } else { (0, 0) },
        });
        Ok(true)
    }

    /// A still picture is drawn again when its window changes size.
    fn follow_window(&mut self) -> Result<()> {
        self.budget.reset();
        let window = self.window.client_size().ok_or(WindowGone)?;
        if let Some(shown) = self.last.as_mut()
            && shown.window != window
            && drawable(window)
        {
            self.output.present(
                &self.gpu,
                &shown.picture,
                window,
                self.window.refresh_hz(),
                Swap::Latest,
            )?;
            shown.window = window;
            self.window.picture_size(shown.picture.meta.size);
        }
        Ok(())
    }
}

fn drawable(window: (u32, u32)) -> bool {
    window.0 >= MIN_WINDOW && window.1 >= MIN_WINDOW
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}
