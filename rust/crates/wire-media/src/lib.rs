//! Screen, window and camera sharing: capture, encode, send, receive, show.
#[cfg(target_os = "linux")]
pub mod linux;
pub mod stamp;
