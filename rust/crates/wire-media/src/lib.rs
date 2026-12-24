//! Screen, window and camera sharing: capture, encode, send, receive, show.
mod camera;
pub mod clock;
pub mod codec;
pub mod desktop;
pub mod feedback;
pub mod handover;
#[cfg(target_os = "linux")]
pub mod linux;
mod live_rate;
pub mod playout;
pub mod quality;
pub mod rate;
pub mod session;
pub mod software;
pub mod stamp;
pub mod synthetic;
pub mod transport;
pub mod video;
#[cfg(windows)]
pub mod windows;

/// Something for finding problems, not for users. Goes to stderr when WIRE_DEBUG is set.
fn note(text: &str) {
    if debugging() {
        eprintln!("wire: {text}");
    }
}

fn debugging() -> bool {
    std::env::var_os("WIRE_DEBUG").is_some()
}
