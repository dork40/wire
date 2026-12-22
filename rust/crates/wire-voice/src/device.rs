//! Microphones and loudspeakers.
/// A microphone or loudspeaker the user can choose.
#[derive(Clone, Debug, PartialEq)]
pub struct Info {
    /// Stays the same, for the settings.
    pub name: String,
    /// For people.
    pub label: String,
    pub default: bool,
}

#[derive(Clone, Debug, Default)]
pub struct List {
    pub microphones: Vec<Info>,
    pub speakers: Vec<Info>,
}

/// `None` is what the system uses by default, also when that changes.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Choice {
    pub microphone: Option<String>,
    pub speaker: Option<String>,
}

#[cfg(target_os = "linux")]
pub use crate::pulse::{Running, list, open};

#[cfg(not(target_os = "linux"))]
mod missing {
    use super::{Choice, List};
    use crate::engine::{Microphone, Result, Speaker};

    const MISSING: &str = "voice calls do not work on this system yet";

    pub struct Running;

    pub fn list() -> Result<List> {
        Err(MISSING.into())
    }

    pub fn open<F: FnMut(&str, &[u8]) + Send + 'static>(
        _: Choice,
        _: Microphone<F>,
        _: Speaker,
        _: impl Fn(&str) + Send + 'static,
    ) -> Result<Running> {
        Err(MISSING.into())
    }

    impl Running {
        pub fn choose(&self, _: Choice) {}
    }
}

#[cfg(not(target_os = "linux"))]
pub use missing::{Running, list, open};
