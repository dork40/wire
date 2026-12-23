//! Screens, windows and viewers of whatever desktop this is.
use std::sync::atomic::{AtomicBool, Ordering};

use crate::video::{Coding, Result, Settings, Source, Viewer};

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

/// Whether it is certain before a share begins that the CPU will encode it.
pub fn without_engine() -> bool {
    #[cfg(target_os = "linux")]
    let none = crate::linux::feed::any_gpu().is_err();
    #[cfg(not(target_os = "linux"))]
    let none = false;
    software_only() || none
}

#[cfg(target_os = "linux")]
mod imp {
    use super::*;
    use crate::linux::camera::{self, CameraSource};
    use crate::linux::portal::Chosen;
    use crate::linux::share::{ScreenSource, What, size_of};
    use crate::linux::{feed, screen::Screen, viewer, x11};
    use crate::session::OpenSource;
    use std::sync::{Mutex, PoisonError};

    /// How this desktop lets programs see it.
    enum Way {
        /// By the protocols that Hyprland, Sway and others have.
        Wayland(Box<Screen>),
        /// The desktop asks the user: GNOME, KDE.
        Portal,
        X11,
    }

    fn way() -> Result<Way> {
        let set = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
        match Screen::connect() {
            Ok(screen) => Ok(Way::Wayland(Box::new(screen))),
            Err(_) if set("WAYLAND_DISPLAY") => Ok(Way::Portal),
            Err(_) if set("DISPLAY") => Ok(Way::X11),
            Err(error) => Err(error),
        }
    }

    fn what(target: &Target) -> What {
        match target {
            Target::Monitor(name) => What::Monitor(name.clone()),
            Target::Window(id) => What::Window(id.clone()),
        }
    }

    fn x11_what(target: &Target) -> Result<x11::What> {
        match target {
            Target::Monitor(name) => Ok(x11::What::Monitor(name.clone())),
            Target::Window(id) => x11::What::window(id),
        }
    }

    /// Stands for whatever the user picks in the dialog of the desktop.
    const ASK: &str = "the one you pick when your desktop asks";

    /// What can be shared right now.
    pub fn targets() -> Result<Targets> {
        let (monitors, windows) = match way()? {
            Way::Wayland(screen) => (screen.monitors().into_iter().map(str::to_owned).collect(), screen.windows()),
            Way::X11 => x11::targets()?,
            Way::Portal => {
                let window = Window { id: ASK.into(), title: ASK.into(), app: "any program".into() };
                return Ok(Targets { monitors: vec![ASK.into()], windows: vec![window] });
            }
        };
        let windows = windows.into_iter().filter(|window| !window.title.is_empty());
        let windows = windows.map(|w| Window { id: w.id, title: w.title, app: w.app }).collect();
        Ok(Targets { monitors, windows })
    }

    /// The size of the original. Nothing is captured yet. Where the desktop asks the user it is not known before that; the
    /// pictures then keep their shape within this.
    pub fn size(target: &Target) -> Result<(u32, u32)> {
        match way()? {
            Way::Wayland(_) => size_of(&what(target)),
            Way::Portal => Ok((1920, 1080)),
            Way::X11 => x11::size_of(&x11_what(target)?),
        }
    }

    /// The desktop shows a dialog when the share begins.
    pub fn asks(target: &Target) -> bool {
        matches!(target, Target::Monitor(id) | Target::Window(id) if id == ASK)
    }

    /// Opens it as often as necessary. The user is asked only once: the choice is kept until this is dropped.
    pub fn opener(target: Target, software: bool) -> OpenSource {
        let software = software || software_only();
        let chosen: Mutex<Option<Chosen>> = Mutex::default();
        Box::new(move |settings, without_gpu, stopped| {
            let software = software || without_gpu;
            if asks(&target) {
                let mut chosen = chosen.lock().unwrap_or_else(PoisonError::into_inner);
                let chosen = match &mut *chosen {
                    Some(chosen) => chosen,
                    none => none.insert(Chosen::ask(matches!(target, Target::Window(_)), stopped)?),
                };
                return Ok(Box::new(feed::open(chosen, settings, software)?));
            }
            open_source(&target, settings, software)
        })
    }

    pub fn open_source(target: &Target, settings: Settings, software: bool) -> Result<Box<dyn Source>> {
        let software = software || software_only();
        Ok(match way()? {
            Way::X11 => Box::new(feed::open_x11(x11_what(target)?, settings, software)?),
            _ => Box::new(ScreenSource::open(&what(target), settings, software)?),
        })
    }

    /// The cameras of this computer. None is switched on for this.
    pub fn cameras() -> Vec<Camera> {
        camera::list()
    }

    /// Switches the camera on, until the source is dropped.
    pub fn open_camera(id: &str, settings: Settings, software: bool) -> Result<Box<dyn Source>> {
        Ok(Box::new(CameraSource::open(id, settings, software || software_only())?))
    }

    pub fn open_viewer(title: &str, software: bool, coding: Coding) -> Result<Box<dyn Viewer>> {
        viewer::open(title, software || software_only(), coding)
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
    use crate::session::OpenSource;
    use crate::windows::camera::{self, CameraSource};
    pub use crate::windows::capture::{allow_outline, size, targets};
    use crate::windows::share::ScreenSource;
    use crate::windows::viewer;

    /// The program itself shows what there is.
    pub fn asks(_: &Target) -> bool {
        false
    }

    /// Opens it as often as necessary.
    pub fn opener(target: Target, software: bool) -> OpenSource {
        Box::new(move |settings, without_gpu, _| open_source(&target, settings, software || without_gpu))
    }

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

    pub fn open_viewer(title: &str, software: bool, coding: Coding) -> Result<Box<dyn Viewer>> {
        viewer::open(title, software || software_only(), coding)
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

    pub fn asks(_: &Target) -> bool {
        false
    }

    pub fn opener(target: Target, _: bool) -> crate::session::OpenSource {
        Box::new(move |settings, software, _| open_source(&target, settings, software))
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

    pub fn open_viewer(_: &str, _: bool, _: Coding) -> Result<Box<dyn Viewer>> {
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
pub use imp::{asks, cameras, engine, engine_problem, open_camera, open_source, open_viewer, opener, size, targets};
