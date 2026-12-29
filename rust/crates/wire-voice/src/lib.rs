//! Voice calls. `engine` turns microphone sound into packets for every call partner and their packets back into sound; it knows
//! neither sockets nor sound cards. `device` connects it to the real ones, through the `backend` of the system. The packets are those of the Python client.
#[cfg_attr(target_os = "linux", path = "pulse.rs")]
#[cfg_attr(windows, path = "wasapi.rs")]
#[cfg_attr(not(any(target_os = "linux", windows)), path = "no_sound.rs")]
mod backend;
pub mod device;
pub mod engine;
pub mod jitter;
pub mod mixer;
pub mod packet;
pub mod sounds;
pub mod speech;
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
