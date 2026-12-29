//! Each offer owns a separate callback mailbox. An old capture can finish
//! after reconnection; it must not publish a frame or revoke its successor.
use super::*;
use std::{net::SocketAddr, sync::atomic::AtomicBool};

pub(super) struct Media {
    pub sender: Arc<oink_video::Sender>,
    pub sdp: String,
}

pub(super) struct Startup {
    id: String,
    epoch: u32,
    snapshot: Arc<Mutex<Snapshot>>,
    updates: Arc<Mutex<CaptureUpdate>>,
    wake: Arc<tokio::sync::Notify>,
    pointer: Arc<AtomicBool>,
}

impl Owner {
    pub(super) fn media_start(&mut self, id: &str, epoch: u32) -> ApiResult<Startup> {
        self.updates = Default::default();
        Ok(Startup {
            id: id.to_owned(),
            epoch,
            snapshot: self.handle.snapshot.clone(),
            updates: self.updates.clone(),
            wake: self.update_wake.clone(),
            pointer: self.node.input_thread()?.begin_display_pointer(),
        })
    }
}

/// Only connectivity failures qualify. In particular, permission, monitor,
/// decoder, codec and synthetic-frame errors never reopen a capture.
pub(super) fn transient(error: &str) -> bool {
    matches!(
        error,
        "window video connection was interrupted"
            | "window video connection closed"
            | "window video track ended"
            | "window video send timed out"
            | "window video connection timed out"
    )
}

impl Startup {
    pub(super) async fn open(
        self,
        display: u32,
        geometry: WindowGeometry,
        fps: u32,
        address: SocketAddr,
        visible: bool,
    ) -> Result<Media, String> {
        let Self {
            id,
            epoch,
            snapshot,
            updates,
            wake,
            pointer,
        } = self;
        let frames = updates.clone();
        let frame_wake = wake.clone();
        let session = id.clone();
        let on_geometry = Arc::new(move |geometry| {
            lock(&frames).geometry = Some((session.clone(), geometry));
            frame_wake.notify_one();
        });
        let on_error = Arc::new(move |error: String| {
            lock(&snapshot).capture_fault(&id, epoch, transient(&error));
            lock(&updates).error = Some((id.clone(), error));
            wake.notify_one();
        });
        let sender = Arc::new(
            oink_video::Sender::start(
                display,
                geometry,
                fps,
                address,
                oink_input::owns_cursor_hide,
                pointer,
                on_geometry,
                on_error,
            )
            .await
            .map_err(|e| e.to_string())?,
        );
        let offer = async {
            if !visible {
                sender.set_viewer_visible(false).map_err(|e| e.to_string())?;
            }
            let sdp = sender.offer().await.map_err(|e| e.to_string())?;
            if !wire::valid_sdp(&sdp) {
                return Err("The video offer exceeds the supported size".to_string());
            }
            Ok(sdp)
        }
        .await;
        match offer {
            Ok(sdp) => Ok(Media { sender, sdp }),
            Err(error) => {
                sender.close().await;
                Err(error)
            }
        }
    }
}
