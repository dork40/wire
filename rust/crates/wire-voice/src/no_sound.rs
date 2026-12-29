//! For systems whose sound devices nobody has written yet.
use crate::device::List;
use crate::engine::Result;

const MISSING: &str = "sound does not work on this system yet";

pub enum What<'a> {
    Microphone(Option<&'a str>),
    Played,
}

pub struct Recording;
pub struct Playback;

impl Recording {
    pub fn moved(&self) -> bool {
        false
    }
}

impl Playback {
    pub fn moved(&self) -> bool {
        false
    }
}

pub fn list() -> Result<List> {
    Err(MISSING.into())
}

pub fn record(_: What<'_>, _: u8, _: impl FnMut(&[u8]) + Send + 'static) -> Result<Recording> {
    Err(MISSING.into())
}

pub fn play(_: Option<&str>, _: u8, _: impl FnMut(&mut [u8]) + Send + 'static) -> Result<Playback> {
    Err(MISSING.into())
}
