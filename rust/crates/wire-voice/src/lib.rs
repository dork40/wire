//! Voice calls. `engine` turns microphone sound into packets for every call partner and their packets back into sound; it knows
//! neither sockets nor sound cards. `device` connects it to the real ones. The packets are those of the Python client.
pub mod device;
pub mod engine;
pub mod jitter;
pub mod mixer;
pub mod packet;
#[cfg(target_os = "linux")]
mod pulse;
pub mod speech;
#[cfg(target_os = "linux")]
pub mod system;
#[cfg(not(target_os = "linux"))]
#[path = "system_missing.rs"]
pub mod system;

pub const RATE: usize = 48_000;
/// 20 ms, mono.
pub const FRAME: usize = 960;
pub const FRAME_MS: f64 = 20.0;

pub type Sound = [i16; FRAME];
pub const SILENCE: Sound = [0; FRAME];

/// Details for whoever looks for a fault. WIRE_DEBUG=1 shows them.
fn note(text: &str) {
    if std::env::var_os("WIRE_DEBUG").is_some() {
        eprintln!("wire: {text}");
    }
}
