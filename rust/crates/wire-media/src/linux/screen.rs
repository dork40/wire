//! Capture through ext-image-copy-capture-v1: the compositor copies a monitor or a single window
//! into our GPU images. No portal and no picker; Hyprland allows it unless
//! `ecosystem:enforce_permissions` is on, in which case it asks the user itself.
use std::collections::HashMap;
use std::fs::File;
use std::os::fd::AsFd;
use std::time::Duration;

use wayland_client::globals::{GlobalList, GlobalListContents, registry_queue_init};
use wayland_client::protocol::{
    wl_buffer::WlBuffer,
    wl_compositor::WlCompositor,
    wl_output,
    wl_region::WlRegion,
    wl_registry,
    wl_shm::{self, WlShm},
    wl_shm_pool::WlShmPool,
    wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::{
    ext_foreign_toplevel_handle_v1::{self, ExtForeignToplevelHandleV1},
    ext_foreign_toplevel_list_v1::{self, ExtForeignToplevelListV1},
};
use wayland_protocols::ext::image_capture_source::v1::client::{
    ext_foreign_toplevel_image_capture_source_manager_v1::ExtForeignToplevelImageCaptureSourceManagerV1 as WindowSources,
    ext_image_capture_source_v1::ExtImageCaptureSourceV1,
    ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1 as OutputSources,
};
use wayland_protocols::ext::image_copy_capture::v1::client::{
    ext_image_copy_capture_frame_v1::{self, ExtImageCopyCaptureFrameV1},
    ext_image_copy_capture_manager_v1::{ExtImageCopyCaptureManagerV1, Options},
    ext_image_copy_capture_session_v1::{self, ExtImageCopyCaptureSessionV1},
};
use wayland_protocols::wp::linux_dmabuf::zv1::client::{
    zwp_linux_buffer_params_v1::{Flags, ZwpLinuxBufferParamsV1},
    zwp_linux_dmabuf_v1::ZwpLinuxDmabufV1,
};

use wayland_protocols::wp::single_pixel_buffer::v1::client::wp_single_pixel_buffer_manager_v1::WpSinglePixelBufferManagerV1;
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, ZwlrLayerSurfaceV1},
};

use super::gpu::{Images, Result};
use super::wait_for_events;

/// One invisible pixel per monitor. Hyprland copies a shared window only while it draws the monitor, and a
/// window on another workspace does not make it draw. Changing this pixel does.
struct Nudge {
    layer: ZwlrLayerSurfaceV1,
    surface: WlSurface,
    pixel: WlBuffer,
}

/// XRGB8888 as a DRM format code ("XR24"); FFmpeg calls it BGR0.
pub(super) const XRGB8888: u32 = u32::from_le_bytes(*b"XR24");

/// A window that can be shared.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WindowInfo {
    /// Stays the same while the window exists, also when its title changes.
    pub id: String,
    pub title: String,
    /// The program's name for itself, such as `firefox`.
    pub app: String,
}

#[derive(Default)]
struct State {
    outputs: Vec<(wl_output::WlOutput, String)>,
    windows: HashMap<ExtForeignToplevelHandleV1, WindowInfo>,
    size: (u32, u32),
    device: Option<u64>,
    modifiers: Vec<u64>,
    /// The compositor also copies into ordinary memory.
    memory: bool,
    described: bool,
    ended: bool,
    nudges_ready: usize,
    presented_us: i64,
    ready: bool,
    failed: bool,
}

pub struct Screen {
    globals: GlobalList,
    queue: EventQueue<State>,
    state: State,
    manager: ExtImageCopyCaptureManagerV1,
    output_sources: OutputSources,
    window_sources: WindowSources,
    session: Option<ExtImageCopyCaptureSessionV1>,
    frame: Option<ExtImageCopyCaptureFrameV1>,
    buffers: Vec<WlBuffer>,
    nudges: Vec<Nudge>,
}

/// What the compositor wants to be given.
pub struct Wanted {
    pub width: u32,
    pub height: u32,
    /// Device number of the GPU the compositor uses. The images must live there. `None` without a GPU.
    pub device: Option<u64>,
    pub modifiers: Vec<u64>,
    /// Ordinary memory is possible too.
    pub memory: bool,
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

impl Screen {
    pub fn connect() -> Result<Screen> {
        let connection = Connection::connect_to_env().map_err(text)?;
        let (globals, mut queue) = registry_queue_init::<State>(&connection).map_err(text)?;
        let handle = queue.handle();
        let _list: ExtForeignToplevelListV1 = globals.bind(&handle, 1..=1, ()).map_err(text)?;
        let mut state = State::default();
        for global in globals.contents().clone_list() {
            if global.interface == wl_output::WlOutput::interface().name {
                let output = globals.registry().bind(global.name, global.version.min(4), &handle, ());
                state.outputs.push((output, String::new()));
            }
        }
        let mut screen = Screen {
            manager: globals.bind(&handle, 1..=1, ()).map_err(text)?,
            output_sources: globals.bind(&handle, 1..=1, ()).map_err(text)?,
            window_sources: globals.bind(&handle, 1..=1, ()).map_err(text)?,
            globals,
            queue: {
                queue.roundtrip(&mut state).map_err(text)?;
                queue
            },
            state,
            session: None,
            frame: None,
            buffers: Vec::new(),
            nudges: Vec::new(),
        };
        screen.queue.roundtrip(&mut screen.state).map_err(text)?;
        Ok(screen)
    }

    pub fn monitors(&self) -> Vec<&str> {
        self.state.outputs.iter().map(|(_, name)| name.as_str()).collect()
    }

    /// All windows, in a steady order.
    pub fn windows(&self) -> Vec<WindowInfo> {
        let mut windows: Vec<WindowInfo> = self.state.windows.values().cloned().collect();
        windows.sort_by_key(|window| (window.title.to_lowercase(), window.id.clone()));
        windows
    }

    pub fn select_monitor(&mut self, name: &str) -> Result<Wanted> {
        let output = self.state.outputs.iter().find(|(_, known)| known == name).ok_or("no such monitor")?;
        let source = self.output_sources.create_source(&output.0, &self.queue.handle(), ());
        self.begin(&source)
    }

    /// By its id or a part of its title.
    pub fn select_window(&mut self, name: &str) -> Result<Wanted> {
        let find = |fits: &dyn Fn(&WindowInfo) -> bool| self.state.windows.iter().find(|(_, info)| fits(info));
        let window = find(&|info| info.id == name).or_else(|| find(&|info| info.title.contains(name)));
        let window = window.ok_or("no such window")?;
        let source = self.window_sources.create_source(window.0, &self.queue.handle(), ());
        // Without the nudge a window on another workspace updates slowly, which is better than not at all.
        if let Err(error) = self.prepare_nudges() {
            eprintln!("a window on another workspace will update slowly: {error}");
        }
        self.begin(&source)
    }

    fn prepare_nudges(&mut self) -> Result<()> {
        let handle = self.queue.handle();
        let compositor: WlCompositor = self.globals.bind(&handle, 4..=6, ()).map_err(text)?;
        let layers: ZwlrLayerShellV1 = self.globals.bind(&handle, 1..=4, ()).map_err(text)?;
        let pixels: WpSinglePixelBufferManagerV1 = self.globals.bind(&handle, 1..=1, ()).map_err(text)?;
        for (output, _) in &self.state.outputs {
            let surface = compositor.create_surface(&handle, ());
            // No input: clicks go through.
            let nothing = compositor.create_region(&handle, ());
            surface.set_input_region(Some(&nothing));
            nothing.destroy();
            let name = "wire-share".to_owned();
            let layer = layers.get_layer_surface(&surface, Some(output), Layer::Bottom, name, &handle, ());
            layer.set_size(1, 1);
            layer.set_anchor(Anchor::Top | Anchor::Left);
            layer.set_exclusive_zone(-1);
            surface.commit();
            self.nudges.push(Nudge { layer, surface, pixel: pixels.create_u32_rgba_buffer(0, 0, 0, 0, &handle, ()) });
        }
        let count = self.nudges.len();
        let ready = |state: &State| state.nudges_ready >= count;
        if !wait_for_events(&mut self.queue, &mut self.state, Duration::from_secs(2), ready)? {
            self.nudges.clear();
            return Err("the desktop gave no answer".into());
        }
        self.nudge()
    }

    /// Makes the compositor draw, and with it copy the shared window. Does nothing for a monitor.
    fn nudge(&self) -> Result<()> {
        for nudge in &self.nudges {
            nudge.surface.attach(Some(&nudge.pixel), 0, 0);
            nudge.surface.damage_buffer(0, 0, 1, 1);
            nudge.surface.commit();
        }
        self.queue.flush().map_err(text)
    }

    fn begin(&mut self, source: &ExtImageCaptureSourceV1) -> Result<Wanted> {
        self.session = Some(self.manager.create_session(source, Options::PaintCursors, &self.queue.handle(), ()));
        let answered = |state: &State| state.described || state.ended;
        if !wait_for_events(&mut self.queue, &mut self.state, Duration::from_secs(5), answered)? || self.state.ended {
            return Err("the compositor refused to share this".into());
        }
        let (width, height) = self.state.size;
        let device = self.state.device.filter(|_| !self.state.modifiers.is_empty());
        Ok(Wanted { width, height, device, modifiers: self.state.modifiers.clone(), memory: self.state.memory })
    }

    /// Pictures come into ordinary memory from now on: `count` of them, one after the other in `file`.
    pub fn use_file(&mut self, file: &File, count: usize) -> Result<()> {
        let handle = self.queue.handle();
        let shm: WlShm = self.globals.bind(&handle, 1..=1, ()).map_err(text)?;
        let (width, height) = (self.state.size.0 as i32, self.state.size.1 as i32);
        let bytes = width * height * 4;
        let pool = shm.create_pool(file.as_fd(), bytes * count as i32, &handle, ());
        let buffer = |slot| {
            let format = wl_shm::Format::Xrgb8888;
            pool.create_buffer(bytes * slot as i32, width, height, width * 4, format, &handle, ())
        };
        self.buffers = (0..count).map(buffer).collect();
        pool.destroy();
        Ok(())
    }

    /// Pictures come into these images from now on.
    pub fn use_images(&mut self, images: &Images) -> Result<()> {
        let handle = self.queue.handle();
        let dmabuf: ZwpLinuxDmabufV1 = self.globals.bind(&handle, 3..=5, ()).map_err(text)?;
        self.buffers.clear();
        for index in 0..images.count() {
            let params = dmabuf.create_params(&handle, ());
            for (number, plane) in images.planes(index).iter().enumerate() {
                let (high, low) = ((plane.modifier >> 32) as u32, plane.modifier as u32);
                params.add(plane.fd, number as u32, plane.offset, plane.stride, high, low);
            }
            let (width, height) = (images.width as i32, images.height as i32);
            self.buffers.push(params.create_immed(width, height, XRGB8888, Flags::empty(), &handle, ()));
            params.destroy();
        }
        Ok(())
    }

    /// Asks for the next picture. A monitor answers when something on it changed, a window at once.
    pub fn request(&mut self, index: usize) -> Result<()> {
        let session = self.session.as_ref().ok_or("nothing selected")?;
        let frame = session.create_frame(&self.queue.handle(), ());
        frame.attach_buffer(&self.buffers[index]);
        frame.damage_buffer(0, 0, self.state.size.0 as i32, self.state.size.1 as i32);
        frame.capture();
        self.frame = Some(frame);
        self.nudge()
    }

    /// Waits for the requested picture. Returns when it was drawn, CLOCK_MONOTONIC microseconds, or `None`
    /// when nothing on the monitor changed for that long. The request stays open then.
    pub fn wait(&mut self, limit: Duration) -> Result<Option<i64>> {
        let answered = |state: &State| state.ready || state.failed || state.ended;
        if !wait_for_events(&mut self.queue, &mut self.state, limit, answered)? {
            return Ok(None);
        }
        if !self.state.ready {
            return Err("the shared window or monitor changed or is gone".into());
        }
        self.state.ready = false;
        if let Some(frame) = self.frame.take() {
            frame.destroy();
        }
        Ok(Some(self.state.presented_us))
    }
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for State {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(
        state: &mut Self,
        output: &wl_output::WlOutput,
        event: wl_output::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_output::Event::Name { name } = event
            && let Some(entry) = state.outputs.iter_mut().find(|(known, _)| known == output)
        {
            entry.1 = name;
        }
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } = event {
            state.windows.insert(toplevel, WindowInfo::default());
        }
    }

    wayland_client::event_created_child!(State, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for State {
    fn event(
        state: &mut Self,
        window: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            ext_foreign_toplevel_handle_v1::Event::Title { title } => {
                state.windows.entry(window.clone()).or_default().title = title;
            }
            ext_foreign_toplevel_handle_v1::Event::AppId { app_id } => {
                state.windows.entry(window.clone()).or_default().app = app_id;
            }
            ext_foreign_toplevel_handle_v1::Event::Identifier { identifier } => {
                state.windows.entry(window.clone()).or_default().id = identifier;
            }
            ext_foreign_toplevel_handle_v1::Event::Closed => {
                state.windows.remove(window);
            }
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureSessionV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureSessionV1,
        event: ext_image_copy_capture_session_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_session_v1::Event;
        match event {
            Event::BufferSize { width, height } => state.size = (width, height),
            Event::DmabufDevice { device } => {
                state.device = device.try_into().ok().map(u64::from_ne_bytes);
            }
            Event::DmabufFormat { format: XRGB8888, modifiers } => {
                state.modifiers = modifiers.as_chunks::<8>().0.iter().map(|bytes| u64::from_ne_bytes(*bytes)).collect();
            }
            Event::ShmFormat { format: WEnum::Value(wl_shm::Format::Xrgb8888) } => state.memory = true,
            Event::Done => state.described = true,
            Event::Stopped => state.ended = true,
            _ => {}
        }
    }
}

impl Dispatch<ExtImageCopyCaptureFrameV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ExtImageCopyCaptureFrameV1,
        event: ext_image_copy_capture_frame_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        use ext_image_copy_capture_frame_v1::Event;
        match event {
            Event::PresentationTime { tv_sec_hi, tv_sec_lo, tv_nsec } => {
                let seconds = (i64::from(tv_sec_hi) << 32) | i64::from(tv_sec_lo);
                state.presented_us = seconds * 1_000_000 + i64::from(tv_nsec) / 1000;
            }
            Event::Ready => state.ready = true,
            Event::Failed { reason } => {
                eprintln!(
                    "capture failed: {}",
                    match reason {
                        WEnum::Value(v) => format!("{v:?}"),
                        WEnum::Unknown(n) => n.to_string(),
                    }
                );
                state.failed = true;
            }
            _ => {}
        }
    }
}

delegate_noop!(State: ignore ZwpLinuxDmabufV1);
delegate_noop!(State: ignore ZwpLinuxBufferParamsV1);
delegate_noop!(State: ignore WlBuffer);
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: WlShmPool);
delegate_noop!(State: ExtImageCaptureSourceV1);
delegate_noop!(State: OutputSources);
delegate_noop!(State: WindowSources);
delegate_noop!(State: ExtImageCopyCaptureManagerV1);
delegate_noop!(State: WlCompositor);
delegate_noop!(State: WlRegion);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: ZwlrLayerShellV1);
delegate_noop!(State: WpSinglePixelBufferManagerV1);

impl Dispatch<ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_layer_surface_v1::Event::Configure { serial, .. } = event {
            layer.ack_configure(serial);
            state.nudges_ready += 1;
        }
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        for nudge in &self.nudges {
            nudge.layer.destroy();
            nudge.surface.destroy();
        }
        let _ = self.queue.flush();
    }
}
