//! Native window capture and a bounded WebRTC media sender.
//!
//! Pairing, session authorization and signaling belong to the agent. This crate
//! never opens a command listener or sends media before WebRTC negotiation.

#[cfg(target_os = "macos")]
pub mod access;
#[cfg(target_os = "macos")]
#[doc(hidden)]
pub mod appkit_host;
pub mod capture;
pub mod cursor;
pub mod receiver;
#[cfg(any(target_os = "macos", windows))]
mod route;
#[cfg(any(target_os = "macos", windows))]
mod runtime;
pub mod sender;
#[cfg(target_os = "macos")]
pub mod window_tools;

pub use sender::Sender;
