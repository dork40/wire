//! Screen, window and camera sharing: capture, encode, send, receive, show.
#[cfg(target_os = "linux")]
pub mod linux;
pub mod playout;
pub mod rate;
pub mod stamp;
pub mod transport;
pub mod video;
