//! What the sharing code needs from a video implementation. Hardware and software versions fit behind
//! these, so a computer without a usable GPU only gets a slower one (DECISIONS.md, section 7).
use std::time::Duration;

/// Problems are for people to read; nothing can be decided from them except to try something else.
pub type Result<T> = std::result::Result<T, String>;

/// How the pictures of a share are coded. We only send H.264.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum Coding {
    #[default]
    H264,
    /// What every WebRTC program can send. The CPU decodes it.
    Vp8,
}

/// One picture. H.264 is in Annex B form, and a keyframe starts with its parameter sets.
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

/// A picture reached the screen.
#[derive(Clone, Copy, Debug)]
pub struct Shown {
    /// Pictures are counted from 0 in the order they were decoded.
    pub picture: u64,
    /// See `clock`.
    pub at: i64,
}

/// Capture and encoder in one, because the fast ones hand pictures over inside the GPU.
pub trait Source {
    /// The next picture. `None` when there was nothing new for `limit`.
    fn next(&mut self, limit: Duration) -> Result<Option<Encoded>>;
    /// The next picture has to be a keyframe.
    fn want_keyframe(&mut self);
    /// Another size, speed or bitrate. May cost a keyframe, so not for every small change.
    fn change(&mut self, settings: Settings) -> Result<()>;
    fn settings(&self) -> Settings;
    /// The CPU does the work.
    fn software(&self) -> bool;
    /// CPU time one picture takes, zero while unknown and when the GPU does the work.
    fn cost(&self) -> Duration;
    /// What does the encoding, for people.
    fn engine(&self) -> &'static str;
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
    /// Pictures that have reached the screen since the last call.
    fn shown(&mut self) -> Vec<Shown>;
    /// Pictures the desktop replaced before showing them, since the beginning.
    fn skipped(&self) -> usize;
    /// What does the decoding, for people.
    fn engine(&self) -> &'static str;
}

/// The largest size of the same shape within `limit`, never larger than the original. H.264 needs even sides, and
/// window sizes can be odd.
pub fn fit((width, height): (u32, u32), limit: (u32, u32)) -> (u32, u32) {
    let scale = (f64::from(limit.0) / f64::from(width)).min(f64::from(limit.1) / f64::from(height)).min(1.0);
    let side = |side: u32| ((f64::from(side) * scale / 2.0).round() as u32 * 2).max(16).min(side.max(16) & !1);
    (side(width), side(height))
}

#[cfg(test)]
mod tests {
    use super::fit;

    #[test]
    fn sizes_are_even_and_within_the_limit() {
        assert_eq!(fit((1920, 1200), (1920, 1200)), (1920, 1200));
        assert_eq!(fit((2560, 1440), (1920, 1080)), (1920, 1080));
        assert_eq!(fit((1921, 1081), (3840, 2160)), (1920, 1080));
        assert_eq!(fit((1000, 2000), (1920, 1080)), (540, 1080));
    }
}
