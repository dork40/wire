//! Screens, windows and viewers of whatever desktop this is.
use crate::video::{Result, Settings, Source, Viewer};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Window {
    /// Stays the same while the window exists.
    pub id: String,
    pub title: String,
    /// The program's name for itself.
    pub app: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// By name.
    Monitor(String),
    /// By id.
    Window(String),
}

#[derive(Clone, Debug, Default)]
pub struct Targets {
    pub monitors: Vec<String>,
    pub windows: Vec<Window>,
}

/// WIRE_SOFTWARE_VIDEO keeps away from the video engine, for tests and for broken drivers.
pub fn software_only() -> bool {
    std::env::var_os("WIRE_SOFTWARE_VIDEO").is_some()
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use crate::linux::share::{ScreenSource, What, size_of};
    use crate::linux::{screen::Screen, viewer};

    fn what(target: &Target) -> What {
        match target {
            Target::Monitor(name) => What::Monitor(name.clone()),
            Target::Window(id) => What::Window(id.clone()),
        }
    }

    /// What can be shared right now.
    pub fn targets() -> Result<Targets> {
        let screen = Screen::connect()?;
        let windows = screen.windows().into_iter().filter(|window| !window.title.is_empty());
        Ok(Targets {
            monitors: screen.monitors().into_iter().map(str::to_owned).collect(),
            windows: windows.map(|w| Window { id: w.id, title: w.title, app: w.app }).collect(),
        })
    }

    /// The size of the original. Nothing is captured yet.
    pub fn size(target: &Target) -> Result<(u32, u32)> {
        size_of(&what(target))
    }

    pub fn open_source(target: &Target, settings: Settings, software: bool) -> Result<Box<dyn Source>> {
        Ok(Box::new(ScreenSource::open(&what(target), settings, software || software_only())?))
    }

    pub fn open_viewer(title: &str, software: bool) -> Result<Box<dyn Viewer>> {
        viewer::open(title, software || software_only())
    }
}

#[cfg(not(target_os = "linux"))]
mod imp {
    use super::*;

    const MISSING: &str = "screen sharing is not available on this system yet";

    /// What can be shared right now.
    pub fn targets() -> Result<Targets> {
        Err(MISSING.into())
    }

    /// The size of the original. Nothing is captured yet.
    pub fn size(_: &Target) -> Result<(u32, u32)> {
        Err(MISSING.into())
    }

    pub fn open_source(_: &Target, _: Settings, _: bool) -> Result<Box<dyn Source>> {
        Err(MISSING.into())
    }

    pub fn open_viewer(_: &str, _: bool) -> Result<Box<dyn Viewer>> {
        Err(MISSING.into())
    }
}

pub use imp::{open_source, open_viewer, size, targets};
