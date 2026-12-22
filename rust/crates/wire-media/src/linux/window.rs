//! A plain Wayland window that shows GPU images as they are, and learns from the compositor when each
//! one reached the screen.
use std::fs::File;
use std::os::fd::AsFd;
use std::time::Duration;

use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer::{self, WlBuffer},
    wl_callback::{self, WlCallback},
    wl_compositor::WlCompositor,
    wl_registry::{self, WlRegistry},
    wl_shm::{self, WlShm},
    wl_shm_pool::WlShmPool,
    wl_subcompositor::WlSubcompositor,
    wl_subsurface::WlSubsurface,
    wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::{Flags, ZwpLinuxBufferParamsV1},
    zwp_linux_dmabuf_feedback_v1::{self, ZwpLinuxDmabufFeedbackV1},
    zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};
use wayland_protocols::wp::presentation_time::client::{
    wp_presentation::WpPresentation,
    wp_presentation_feedback::{self, WpPresentationFeedback},
};
use wayland_protocols::wp::viewporter::client::{wp_viewport::WpViewport, wp_viewporter::WpViewporter};
use wayland_protocols::xdg::shell::client::{
    xdg_surface::{self, XdgSurface},
    xdg_toplevel::{self, XdgToplevel},
    xdg_wm_base::{self, XdgWmBase},
};

use super::gpu::{Plane, Result};
use super::screen::XRGB8888;
use super::wait_for_events;
use crate::video::Shown;

pub struct Overlay {
    surface: WlSurface,
    _part: WlSubsurface,
    _viewport: WpViewport,
}

impl Overlay {
    pub fn set(&self, buffer: &WlBuffer) {
        self.surface.attach(Some(buffer), 0, 0);
        self.surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
        self.surface.commit();
    }
}

#[derive(Default)]
struct State {
    size: Option<(i32, i32)>,
    configured: bool,
    closed: bool,
    /// The compositor wants a new picture.
    ready: bool,
    released: Vec<usize>,
    shown: Vec<Shown>,
    /// Pictures the compositor replaced before showing them.
    skipped: usize,
    gpu: Option<u64>,
    refresh: i64,
}

pub struct Window {
    queue: EventQueue<State>,
    state: State,
    compositor: WlCompositor,
    subcompositor: WlSubcompositor,
    viewporter: WpViewporter,
    surface: WlSurface,
    toplevel: XdgToplevel,
    viewport: WpViewport,
    presentation: WpPresentation,
    dmabuf: Option<ZwpLinuxDmabufV1>,
    shm: WlShm,
    _shell: (XdgWmBase, XdgSurface),
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

impl Window {
    pub fn open(title: &str, app: &str, size: (i32, i32)) -> Result<Window> {
        let connection = Connection::connect_to_env().map_err(text)?;
        let (globals, mut queue) = registry_queue_init::<State>(&connection).map_err(text)?;
        let handle = queue.handle();
        let compositor: WlCompositor = globals.bind(&handle, 4..=6, ()).map_err(text)?;
        let shell: XdgWmBase = globals.bind(&handle, 1..=6, ()).map_err(text)?;
        let viewporter: WpViewporter = globals.bind(&handle, 1..=1, ()).map_err(text)?;
        let surface = compositor.create_surface(&handle, ());
        let shell_surface = shell.get_xdg_surface(&surface, &handle, ());
        let toplevel = shell_surface.get_toplevel(&handle, ());
        toplevel.set_title(title.into());
        toplevel.set_app_id(app.into());
        surface.commit();
        let mut state = State { size: Some(size), ready: true, ..State::default() };
        // Missing when the compositor draws without a GPU.
        let dmabuf: Option<ZwpLinuxDmabufV1> = globals.bind(&handle, 4..=5, ()).ok();
        let feedback = dmabuf.as_ref().map(|dmabuf| dmabuf.get_default_feedback(&handle, ()));
        let ready = |state: &State| state.configured && (state.gpu.is_some() || feedback.is_none());
        let ready = wait_for_events(&mut queue, &mut state, Duration::from_secs(5), ready)?;
        if let Some(feedback) = &feedback {
            feedback.destroy();
        }
        if !ready {
            return Err("the desktop did not open the window".into());
        }
        Ok(Window {
            viewport: viewporter.get_viewport(&surface, &handle, ()),
            presentation: globals.bind(&handle, 1..=1, ()).map_err(text)?,
            dmabuf,
            shm: globals.bind(&handle, 1..=1, ()).map_err(text)?,
            subcompositor: globals.bind(&handle, 1..=1, ()).map_err(text)?,
            compositor,
            viewporter,
            queue,
            state,
            surface,
            toplevel,
            _shell: (shell, shell_surface),
        })
    }

    /// Device number of the GPU the compositor uses.
    pub fn gpu(&self) -> Result<u64> {
        self.state.gpu.ok_or("the desktop does not name its GPU".into())
    }

    pub fn set_title(&self, title: &str) {
        self.toplevel.set_title(title.into());
    }

    /// Makes a GPU image showable. `slot` comes back from `released`.
    pub fn import(&self, planes: &[Plane<'_>], size: (u32, u32), slot: usize) -> Result<WlBuffer> {
        let handle = self.queue.handle();
        let dmabuf = self.dmabuf.as_ref().ok_or("the desktop takes no GPU images")?;
        let params = dmabuf.create_params(&handle, ());
        for (number, plane) in planes.iter().enumerate() {
            let (high, low) = ((plane.modifier >> 32) as u32, plane.modifier as u32);
            params.add(plane.fd, number as u32, plane.offset, plane.stride, high, low);
        }
        let buffer = params.create_immed(size.0 as i32, size.1 as i32, XRGB8888, Flags::empty(), &handle, slot);
        params.destroy();
        Ok(buffer)
    }

    /// Images in ordinary memory, one after the other in `file`. The first one gets the number `first`.
    pub fn import_file(&self, file: &File, size: (i32, i32), count: usize, first: usize) -> Vec<WlBuffer> {
        let handle = self.queue.handle();
        let bytes = size.0 * size.1 * 4;
        let pool = self.shm.create_pool(file.as_fd(), bytes * count as i32, &handle, ());
        let buffers = (0..count)
            .map(|slot| {
                let format = wl_shm::Format::Xrgb8888;
                pool.create_buffer(bytes * slot as i32, size.0, size.1, size.0 * 4, format, &handle, first + slot)
            })
            .collect();
        pool.destroy();
        buffers
    }

    /// A small second picture on top of the main one, `size` buffer pixels, at the top left. `scale` turns
    /// buffer pixels into window units. It changes together with the next `show`.
    pub fn overlay(&self, size: (i32, i32), scale: f64) -> Overlay {
        let handle = self.queue.handle();
        let surface = self.compositor.create_surface(&handle, ());
        let part = self.subcompositor.get_subsurface(&surface, &self.surface, &handle, ());
        let viewport = self.viewporter.get_viewport(&surface, &handle, ());
        let side = |side: i32| ((f64::from(side) * scale).round() as i32).max(1);
        viewport.set_destination(side(size.0), side(size.1));
        Overlay { surface, _part: part, _viewport: viewport }
    }

    /// Shows only a part of the picture: from `top` on, `height` rows.
    pub fn show_rows(&mut self, buffer: &WlBuffer, width: u32, top: u32, height: u32, picture: u64) -> Result<()> {
        self.viewport.set_source(0.0, f64::from(top), f64::from(width), f64::from(height));
        self.show(buffer, (width, height), picture)
    }

    /// Puts a picture into the window, as large as fits without distortion.
    pub fn show(&mut self, buffer: &WlBuffer, size: (u32, u32), picture: u64) -> Result<()> {
        let handle = self.queue.handle();
        let (width, height) = self.state.size.unwrap_or((size.0 as i32, size.1 as i32));
        let scale = (f64::from(width) / f64::from(size.0)).min(f64::from(height) / f64::from(size.1));
        let fitted = |side: u32| ((f64::from(side) * scale).round() as i32).max(1);
        self.viewport.set_destination(fitted(size.0), fitted(size.1));
        self.surface.attach(Some(buffer), 0, 0);
        self.surface.damage_buffer(0, 0, size.0 as i32, size.1 as i32);
        self.presentation.feedback(&self.surface, &handle, picture);
        self.surface.frame(&handle, ());
        self.state.ready = false;
        self.surface.commit();
        self.queue.flush().map_err(text)
    }

    /// Handles events until `done` or the time is up.
    pub fn wait(&mut self, limit: Duration, done: impl Fn(&Window) -> bool) -> Result<bool> {
        // wait_for_events borrows queue and state separately, `done` wants both: check in small steps.
        let deadline = std::time::Instant::now() + limit;
        loop {
            if done(self) {
                return Ok(true);
            }
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            let first = std::cell::Cell::new(true);
            wait_for_events(&mut self.queue, &mut self.state, left, |_| !first.replace(false))?;
            if left.is_zero() {
                return Ok(done(self));
            }
        }
    }

    /// The compositor is ready for the next picture.
    pub fn ready(&self) -> bool {
        self.state.ready
    }

    pub fn closed(&self) -> bool {
        self.state.closed
    }

    /// Slots the compositor no longer reads from.
    pub fn released(&mut self) -> Vec<usize> {
        std::mem::take(&mut self.state.released)
    }

    pub fn shown(&mut self) -> Vec<Shown> {
        std::mem::take(&mut self.state.shown)
    }

    /// Time between two refreshes of the monitor in microseconds, 0 until a picture was shown.
    pub fn refresh(&self) -> i64 {
        self.state.refresh
    }

    pub fn skipped(&self) -> usize {
        self.state.skipped
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<XdgWmBase, ()> for State {
    fn event(
        _: &mut Self,
        shell: &XdgWmBase,
        event: xdg_wm_base::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_wm_base::Event::Ping { serial } = event {
            shell.pong(serial);
        }
    }
}

impl Dispatch<XdgSurface, ()> for State {
    fn event(
        state: &mut Self,
        surface: &XdgSurface,
        event: xdg_surface::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let xdg_surface::Event::Configure { serial } = event {
            surface.ack_configure(serial);
            state.configured = true;
        }
    }
}

impl Dispatch<XdgToplevel, ()> for State {
    fn event(
        state: &mut Self,
        _: &XdgToplevel,
        event: xdg_toplevel::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            xdg_toplevel::Event::Configure { width, height, .. } if width > 0 && height > 0 => {
                state.size = Some((width, height));
            }
            xdg_toplevel::Event::Close => state.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<WlCallback, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlCallback,
        event: wl_callback::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        state.ready |= matches!(event, wl_callback::Event::Done { .. });
    }
}

impl Dispatch<WlBuffer, usize> for State {
    fn event(
        state: &mut Self,
        _: &WlBuffer,
        event: wl_buffer::Event,
        slot: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if matches!(event, wl_buffer::Event::Release) {
            state.released.push(*slot);
        }
    }
}

impl Dispatch<WpPresentationFeedback, u64> for State {
    fn event(
        state: &mut Self,
        _: &WpPresentationFeedback,
        event: wp_presentation_feedback::Event,
        picture: &u64,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use wp_presentation_feedback::Event;
        match event {
            Event::Presented { tv_sec_hi, tv_sec_lo, tv_nsec, refresh, .. } => {
                let seconds = (i64::from(tv_sec_hi) << 32) | i64::from(tv_sec_lo);
                state.refresh = i64::from(refresh) / 1000;
                state.shown.push(Shown { picture: *picture, at: seconds * 1_000_000 + i64::from(tv_nsec) / 1000 });
            }
            Event::Discarded => state.skipped += 1,
            _ => {}
        }
    }
}

impl Dispatch<ZwpLinuxDmabufFeedbackV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwpLinuxDmabufFeedbackV1,
        event: zwp_linux_dmabuf_feedback_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwp_linux_dmabuf_feedback_v1::Event::MainDevice { device } = event {
            state.gpu = device.try_into().ok().map(u64::from_ne_bytes);
        }
    }
}

delegate_noop!(State: WlCompositor);
delegate_noop!(State: WlSubcompositor);
delegate_noop!(State: WlSubsurface);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: WlShmPool);
delegate_noop!(State: ignore ZwpLinuxDmabufV1);
delegate_noop!(State: ignore ZwpLinuxBufferParamsV1);
delegate_noop!(State: ignore WpPresentation);
delegate_noop!(State: WpViewporter);
delegate_noop!(State: WpViewport);
