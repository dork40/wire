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

/// What is asked of a camera. It may send less.
pub const CAMERA_SIZE: (u32, u32) = (1280, 720);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Camera {
    /// The device.
    pub id: String,
    pub name: String,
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
    use crate::linux::camera::{self, CameraSource};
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

    /// The cameras of this computer. None is switched on for this.
    pub fn cameras() -> Vec<Camera> {
        camera::list()
    }

    /// Switches the camera on, until the source is dropped.
    pub fn open_camera(id: &str, settings: Settings, software: bool) -> Result<Box<dyn Source>> {
        Ok(Box::new(CameraSource::open(id, settings, software || software_only())?))
    }

    pub fn open_viewer(title: &str, software: bool) -> Result<Box<dyn Viewer>> {
        viewer::open(title, software || software_only())
    }

    /// See `viewer::open_measuring`.
    pub fn open_measuring_viewer(title: &str, tell: impl FnMut(u64, u32) + 'static) -> Result<Box<dyn Viewer>> {
        viewer::open_measuring(title, software_only(), tell)
    }

    /// Why this computer can only encode and decode on the CPU, if that is certain and can be changed.
    pub fn engine_problem() -> Option<String> {
        crate::linux::video_libraries().err()
    }
}

#[cfg(windows)]
mod imp {
    pub use super::missing::{cameras, engine_problem, open_camera};
    use super::*;
    pub use crate::windows::capture::{size, targets};
    use crate::windows::share::ScreenSource;
    use crate::windows::viewer;

    pub fn open_source(target: &Target, settings: Settings, software: bool) -> Result<Box<dyn Source>> {
        Ok(Box::new(ScreenSource::open(target, settings, software || software_only())?))
    }

    pub fn open_viewer(title: &str, software: bool) -> Result<Box<dyn Viewer>> {
        viewer::open(title, software || software_only())
    }

    /// See `viewer::open_measuring`.
    pub fn open_measuring_viewer(title: &str, tell: impl FnMut(u64, u32) + 'static) -> Result<Box<dyn Viewer>> {
        viewer::open_measuring(title, software_only(), tell)
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
use missing as imp;

/// What a system cannot do yet.
#[cfg(not(target_os = "linux"))]
#[cfg_attr(windows, allow(dead_code))]
mod missing {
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

    /// The cameras of this computer. None is switched on for this.
    pub fn cameras() -> Vec<Camera> {
        Vec::new()
    }

    pub fn open_camera(_: &str, _: Settings, _: bool) -> Result<Box<dyn Source>> {
        Err("the camera is not available on this system yet".into())
    }

    pub fn open_viewer(_: &str, _: bool) -> Result<Box<dyn Viewer>> {
        Err(MISSING.into())
    }

    /// Why this computer can only encode and decode on the CPU, if that is certain and can be changed.
    pub fn engine_problem() -> Option<String> {
        None
    }
}

#[cfg(any(target_os = "linux", windows))]
pub use imp::open_measuring_viewer;
pub use imp::{cameras, engine_problem, open_camera, open_source, open_viewer, size, targets};
