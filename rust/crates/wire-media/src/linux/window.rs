//! A plain Wayland window that shows GPU images as they are, and learns from the compositor when each
//! one reached the screen.
use std::fs::File;
use std::os::fd::AsFd;
use std::os::unix::fs::FileExt;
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
use wayland_protocols::xdg::decoration::zv1::client::{
    zxdg_decoration_manager_v1::ZxdgDecorationManagerV1,
    zxdg_toplevel_decoration_v1::{Mode, ZxdgToplevelDecorationV1},
};
use wayland_protocols::xdg::shell::client::{
    xdg_surface::{self, XdgSurface},
    xdg_toplevel::{self, XdgToplevel},
    xdg_wm_base::{self, XdgWmBase},
};

use super::gpu::{Plane, Result};
use super::screen::XRGB8888;
use super::{memory_file, wait_for_events};
use crate::card;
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

/// Carries the picture where it does not fill the window. The window itself is black then.
struct Front {
    surface: WlSurface,
    part: WlSubsurface,
    viewport: WpViewport,
    black: WlBuffer,
}

/// What the window shows.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Content {
    /// That the first picture is still to come.
    Card,
    /// A picture of this size.
    Picture((u32, u32)),
}

/// The largest size of the same shape as `from` within `window`, and where it begins, so that it is in the middle.
fn middle(from: (u32, u32), window: (i32, i32)) -> ((i32, i32), (i32, i32)) {
    let scale = (f64::from(window.0) / f64::from(from.0)).min(f64::from(window.1) / f64::from(from.1));
    let side = |from: u32, window: i32| {
        let side = ((f64::from(from) * scale).round() as i32).max(1);
        // Rounding shall not leave a line at the edge.
        if (window - side).abs() <= 1 { window } else { side }
    };
    let size = (side(from.0, window.0), side(from.1, window.1));
    (size, ((window.0 - size.0) / 2, (window.1 - size.1) / 2))
}

impl Content {
    /// Its size in the window, and where it begins.
    fn place(self, window: (i32, i32)) -> ((i32, i32), (i32, i32)) {
        match self {
            Content::Picture(size) => middle(size, window),
            Content::Card => {
                let (width, height) = card::size(card::dot(window.0.max(0) as u32));
                let size = (width as i32, height as i32);
                (size, ((window.0 - size.0) / 2, (window.1 - size.1) / 2))
            }
        }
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
    _decoration: Option<ZxdgToplevelDecorationV1>,
    front: Option<Front>,
    /// What is shown, for which size of the window, and whether `front` carries it.
    placed: Option<(Content, (i32, i32), bool)>,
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
        // Without being asked, KDE leaves away the title and the button that closes the window.
        let decorations: Option<ZxdgDecorationManagerV1> = globals.bind(&handle, 1..=1, ()).ok();
        let decoration = decorations.map(|manager| manager.get_toplevel_decoration(&toplevel, &handle, ()));
        if let Some(decoration) = &decoration {
            decoration.set_mode(Mode::ServerSide);
        }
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
            _decoration: decoration,
            front: None,
            placed: None,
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
        self.put(buffer, Content::Picture((width, height)), Some(top), Some(picture))
    }

    /// Puts a picture into the middle of the window, as large as fits without distortion.
    pub fn show(&mut self, buffer: &WlBuffer, size: (u32, u32), picture: u64) -> Result<()> {
        self.put(buffer, Content::Picture(size), None, Some(picture))
    }

    /// Opens the window before there is a picture, and says in it that one is coming.
    pub fn show_card(&mut self) -> Result<()> {
        let (width, _) = self.window();
        // Twice as fine as the window, for monitors that enlarge everything.
        let card = card::connecting(card::dot(width.max(0) as u32) * 2);
        let buffer = self.still(&card.pixels, (card.width as i32, card.height as i32))?;
        self.put(&buffer, Content::Card, None, None)
    }

    fn window(&self) -> (i32, i32) {
        self.state.size.unwrap_or((1, 1))
    }

    fn put(&mut self, buffer: &WlBuffer, content: Content, top: Option<u32>, picture: Option<u64>) -> Result<()> {
        let handle = self.queue.handle();
        let window = self.window();
        let (size, place) = content.place(window);
        // A picture that fills the window is alone in it, so the desktop has as little to do as possible.
        let in_front = size != window;
        if in_front && self.front.is_none() {
            let surface = self.compositor.create_surface(&handle, ());
            let part = self.subcompositor.get_subsurface(&surface, &self.surface, &handle, ());
            part.place_above(&self.surface);
            let viewport = self.viewporter.get_viewport(&surface, &handle, ());
            self.front = Some(Front { part, viewport, black: self.still(&[0; 4], (1, 1))?, surface });
        }
        let before = self.placed.replace((content, window, in_front));
        let (surface, viewport) = match &self.front {
            Some(front) if in_front => {
                if before.is_none_or(|(_, size, in_front)| size != window || !in_front) {
                    self.viewport.set_source(-1.0, -1.0, -1.0, -1.0);
                    self.viewport.set_destination(window.0, window.1);
                    self.surface.attach(Some(&front.black), 0, 0);
                    self.surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
                }
                front.part.set_position(place.0, place.1);
                (&front.surface, &front.viewport)
            }
            front => {
                if let (Some(front), Some((_, _, true))) = (front, before) {
                    front.surface.attach(None, 0, 0);
                    front.surface.commit();
                }
                (&self.surface, &self.viewport)
            }
        };
        match (content, top) {
            (Content::Picture((width, height)), Some(top)) => {
                viewport.set_source(0.0, f64::from(top), f64::from(width), f64::from(height));
            }
            _ => viewport.set_source(-1.0, -1.0, -1.0, -1.0),
        }
        viewport.set_destination(size.0, size.1);
        surface.attach(Some(buffer), 0, 0);
        surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
        if let Some(picture) = picture {
            self.presentation.feedback(surface, &handle, picture);
            self.surface.frame(&handle, ());
            self.state.ready = false;
        }
        if in_front {
            // Waits for the commit of the window, so both change at once.
            surface.commit();
        }
        self.surface.commit();
        self.queue.flush().map_err(text)
    }

    /// An image that stays as it is. `released` does not tell of it.
    fn still(&self, pixels: &[u8], size: (i32, i32)) -> Result<WlBuffer> {
        let handle = self.queue.handle();
        let file = memory_file("wire-still", pixels.len())?;
        file.write_all_at(pixels, 0).map_err(text)?;
        let pool = self.shm.create_pool(file.as_fd(), pixels.len() as i32, &handle, ());
        let buffer = pool.create_buffer(0, size.0, size.1, size.0 * 4, wl_shm::Format::Xrgb8888, &handle, ());
        pool.destroy();
        Ok(buffer)
    }

    /// After a new size of the window, what is in front moves to the middle without a new picture.
    fn follow(&mut self) -> Result<()> {
        let window = self.window();
        let (Some((content, before, true)), Some(front)) = (self.placed, &self.front) else { return Ok(()) };
        if before == window {
            return Ok(());
        }
        let (size, place) = content.place(window);
        self.viewport.set_destination(window.0, window.1);
        front.part.set_position(place.0, place.1);
        front.viewport.set_destination(size.0, size.1);
        front.surface.commit();
        self.surface.commit();
        self.placed = Some((content, window, true));
        self.queue.flush().map_err(text)
    }

    /// The window has another size since the last picture, and only showing one again brings it into place.
    pub fn outgrown(&self) -> bool {
        self.placed.is_some_and(|(_, window, in_front)| !in_front && window != self.window())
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
            self.follow()?;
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
delegate_noop!(State: ZxdgDecorationManagerV1);
delegate_noop!(State: ignore ZxdgToplevelDecorationV1);
delegate_noop!(State: ignore WlBuffer);

#[cfg(test)]
mod tests {
    use super::middle;

    #[test]
    fn a_picture_is_in_the_middle_as_large_as_fits() {
        assert_eq!(middle((1920, 1080), (1280, 720)), ((1280, 720), (0, 0)));
        assert_eq!(middle((960, 1200), (1280, 720)), ((576, 720), (352, 0)));
        assert_eq!(middle((1280, 720), (1000, 1000)), ((1000, 563), (0, 218)));
        // Off by a pixel: no line at the edge.
        assert_eq!(middle((1366, 768), (1280, 720)), ((1280, 720), (0, 0)));
        assert_eq!(middle((1920, 1080), (1, 1)), ((1, 1), (0, 0)));
    }
}
