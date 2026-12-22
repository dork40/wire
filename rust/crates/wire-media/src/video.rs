//! What the sharing code needs from a video implementation. Hardware and software versions fit behind
//! these, so a computer without a usable GPU only gets a slower one (DECISIONS.md, section 7).
use std::time::Duration;

/// Problems are for people to read; nothing can be decided from them except to try something else.
pub type Result<T> = std::result::Result<T, String>;

/// One H.264 picture in Annex B form. A keyframe starts with its parameter sets.
#[derive(Clone, Debug)]
pub struct Encoded {
    pub data: Vec<u8>,
    pub keyframe: bool,
    /// When the picture was on the sender's screen or in front of the camera, microseconds of any steady
    /// clock. Only differences count.
    pub taken: i64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Settings {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    /// Bits per second.
    pub bitrate: u32,
    /// CABAC and 8x8 transforms: about a tenth sharper. Otherwise constrained baseline.
    pub high_profile: bool,
}

/// Capture and encoder in one, because the fast ones hand pictures over inside the GPU.
pub trait Source {
    /// The next picture. `None` when there was nothing new for `limit`.
    fn next(&mut self, limit: Duration) -> Result<Option<Encoded>>;
    /// The next picture has to be a keyframe.
    fn want_keyframe(&mut self);
    /// May cost a keyframe, so not for every small change.
    fn set_bitrate(&mut self, bitrate: u32) -> Result<()>;
    fn settings(&self) -> Settings;
}

/// Decoder and window in one, for the same reason.
pub trait Viewer {
    /// Takes the next picture of the stream. It appears when its time has come, during `idle`.
    fn add(&mut self, picture: &Encoded) -> Result<()>;
    /// Shows what is due and handles window events for up to `limit`.
    fn idle(&mut self, limit: Duration) -> Result<()>;
    /// Time until `idle` has to be called again, if a picture is waiting.
    fn due(&self) -> Option<Duration>;
    /// The user has closed the window.
    fn closed(&self) -> bool;
}
