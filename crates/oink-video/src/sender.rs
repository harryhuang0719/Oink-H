//! One extended display's video track. Oink's authenticated link carries the SDP;
//! only encrypted WebRTC media uses the peer connection's UDP sockets.

#[cfg(target_os = "macos")]
mod native;
#[cfg(target_os = "macos")]
pub use native::{Sender, VideoCounters};

#[cfg(all(target_os = "macos", feature = "test-support"))]
pub use native::EncodedInput;

#[cfg(not(target_os = "macos"))]
mod unavailable {
    use anyhow::{Result, bail};
    use oink_foundation::window_share::{CapturedPoint, EncoderSample, ViewerSample, WindowGeometry};
    use std::sync::Arc;

    /// This platform can receive extended-display video in its WebView, but cannot
    /// capture a source display through the macOS sender.
    #[derive(Debug)]
    pub struct Sender;

    impl Sender {
        #[allow(clippy::too_many_arguments, reason = "Matches the macOS capture entry point")]
        pub async fn start(
            _display: u32,
            _geometry: WindowGeometry,
            _initial_fps: u32,
            _peer_address: std::net::SocketAddr,
            _owns_cursor_hide: fn() -> bool,
            _viewer_pointer: Arc<std::sync::atomic::AtomicBool>,
            _on_geometry: Arc<dyn Fn(WindowGeometry) + Send + Sync>,
            _on_error: Arc<dyn Fn(String) + Send + Sync>,
        ) -> Result<Self> {
            bail!("window video capture is supported only on macOS")
        }

        pub async fn offer(&self) -> Result<String> {
            bail!("window video capture is supported only on macOS")
        }

        pub async fn answer(&self, _sdp: String) -> Result<()> {
            bail!("window video capture is supported only on macOS")
        }

        pub fn display_bounds(&self) -> Option<oink_foundation::window_share::WindowRect> {
            None
        }

        pub fn resize(&self, _geometry: WindowGeometry) -> Result<()> {
            bail!("window video capture is supported only on macOS")
        }

        pub fn set_viewer_visible(&self, _visible: bool) -> Result<()> {
            bail!("window video capture is supported only on macOS")
        }

        pub fn set_frame_rate(&self, _fps: u32) -> Result<()> {
            bail!("window video capture is supported only on macOS")
        }

        pub fn update_network(&self, _rtt_ms: Option<u32>, _loss_pct: Option<f64>, _viewer: Option<&ViewerSample>) {}

        pub fn drain_presentations(&self, _out: &mut Vec<CapturedPoint>) {}

        pub fn encoder_sample(&self) -> Option<EncoderSample> {
            None
        }

        pub async fn close(&self) {}
    }
}

#[cfg(not(target_os = "macos"))]
pub use unavailable::Sender;
