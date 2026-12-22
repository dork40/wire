//! The sound of a screen share, on systems where it is not written yet.
use crate::engine::Result;

const MISSING: &str = "sharing sound does not work on this system yet";

pub struct Listening;

pub fn listen(_: impl FnMut(Vec<u8>) + Send + 'static) -> Result<Listening> {
    Err(MISSING.into())
}

pub struct Playing;

impl Playing {
    pub fn open(_: Option<&str>) -> Result<Playing> {
        Err(MISSING.into())
    }

    pub fn add(&mut self, _: &[u8]) {}
}
