//! Screens, windows and viewers of whatever desktop this is.
use std::sync::atomic::{AtomicBool, Ordering};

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

/// Whether the system draws a line around what is being shared. Running captures follow it.
static OUTLINE: AtomicBool = AtomicBool::new(true);

pub fn outline() -> bool {
    OUTLINE.load(Ordering::Relaxed)
}

/// Switches the line on or off, also for shares that are going on. An error says why it stays as it is. The first time it
/// is switched off Windows may ask the user, so this can take a while.
pub fn set_outline(on: bool) -> Result<()> {
    imp::allow_outline(on)?;
    OUTLINE.store(on, Ordering::Relaxed);
    Ok(())
}

/// A capture could not leave the line out after all.
#[cfg(windows)]
pub(crate) fn outline_stays_on() {
    OUTLINE.store(true, Ordering::Relaxed);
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

    /// Neither wire nor the desktop draws one here.
    pub fn allow_outline(_: bool) -> Result<()> {
        Err("there is no outline to switch: on this system nothing is drawn around what you share".into())
    }

    /// The video engine for encoding, or why there is none.
    pub fn engine() -> Result<String> {
        if software_only() { Err("switched off".into()) } else { crate::linux::engine() }
    }

    /// Why this computer can only encode and decode on the CPU, if that is certain and can be changed.
    pub fn engine_problem() -> Option<String> {
        crate::linux::video_libraries().err()
    }
}

#[cfg(windows)]
mod imp {
    use super::*;
    use crate::windows::camera::{self, CameraSource};
    pub use crate::windows::capture::{allow_outline, size, targets};
    use crate::windows::share::ScreenSource;
    use crate::windows::viewer;

    pub fn open_source(target: &Target, settings: Settings, software: bool) -> Result<Box<dyn Source>> {
        Ok(Box::new(ScreenSource::open(target, settings, software || software_only())?))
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

    /// The video engine for encoding, or why there is none.
    pub fn engine() -> Result<String> {
        if software_only() { Err("switched off".into()) } else { camera::engine() }
    }

    /// Nothing that could be installed is missing here.
    pub fn engine_problem() -> Option<String> {
        None
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
use missing as imp;

/// What a system cannot do yet.
#[cfg(not(any(target_os = "linux", windows)))]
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

    pub fn allow_outline(_: bool) -> Result<()> {
        Err(MISSING.into())
    }

    /// The video engine for encoding, or why there is none.
    pub fn engine() -> Result<String> {
        Err("not checked on this system".into())
    }

    /// Why this computer can only encode and decode on the CPU, if that is certain and can be changed.
    pub fn engine_problem() -> Option<String> {
        None
    }
}

#[cfg(any(target_os = "linux", windows))]
pub use imp::open_measuring_viewer;
pub use imp::{cameras, engine, engine_problem, open_camera, open_source, open_viewer, size, targets};
