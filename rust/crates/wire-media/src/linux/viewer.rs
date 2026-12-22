//! Decodes on the GPU and shows the result in a window.
use std::collections::HashMap;
use std::time::Duration;

use wayland_client::protocol::wl_buffer::WlBuffer;

use super::gpu::{Converter, Decoder, Frame, Gpu, render_node};
use super::window::{Shown, Window};
use crate::video::{Encoded, Result, Viewer};

pub struct GpuViewer {
    window: Window,
    decoder: Decoder,
    converter: Option<Converter>,
    /// Pictures the compositor may still read, by the number of their GPU image.
    in_use: HashMap<usize, Frame>,
    /// GPU images the compositor knows already.
    buffers: HashMap<usize, WlBuffer>,
    count: u64,
    inspect: Option<Inspector>,
}

/// Sees every decoded picture and its number. For measuring.
pub type Inspector = Box<dyn FnMut(&Frame, u64)>;

impl GpuViewer {
    pub fn open(title: &str) -> Result<GpuViewer> {
        let window = Window::open(title, "wire-share", (1280, 720))?;
        let gpu = Gpu::open(&render_node(window.gpu()?)?)?;
        Ok(GpuViewer {
            decoder: Decoder::new(&gpu)?,
            window,
            converter: None,
            in_use: HashMap::new(),
            buffers: HashMap::new(),
            count: 0,
            inspect: None,
        })
    }

    pub fn inspect(&mut self, inspector: Inspector) {
        self.inspect = Some(inspector);
    }

    /// Pictures that have reached the screen since the last call.
    pub fn shown(&mut self) -> Vec<Shown> {
        self.window.shown()
    }

    /// Pictures the compositor replaced before showing them.
    pub fn skipped(&self) -> usize {
        self.window.skipped()
    }

    fn collect(&mut self) {
        for image in self.window.released() {
            self.in_use.remove(&image);
        }
    }
}

impl Viewer for GpuViewer {
    fn show(&mut self, picture: &Encoded) -> Result<()> {
        let Some(decoded) = self.decoder.decode(&picture.data)? else { return Ok(()) };
        if let Some(inspect) = &mut self.inspect {
            inspect(&decoded, self.count);
        }
        if !self.converter.as_ref().is_some_and(|converter| converter.fits(&decoded)) {
            self.converter = Some(Converter::new(&decoded)?);
            // The old images are gone with the old converter; their numbers can come back.
            self.buffers.drain().for_each(|(_, buffer)| buffer.destroy());
        }
        let Some(converter) = &mut self.converter else { return Ok(()) };
        let shown = converter.convert(&decoded)?;
        let (image, size) = (shown.image_id(), shown.size());
        if !self.buffers.contains_key(&image) {
            self.buffers.insert(image, self.window.import(&shown.export()?.planes(), size, image));
        }
        self.window.show(&self.buffers[&image], size, self.count)?;
        self.in_use.insert(image, shown);
        self.count += 1;
        self.idle(Duration::ZERO)
    }

    fn idle(&mut self, limit: Duration) -> Result<()> {
        self.window.wait(limit, Window::closed)?;
        self.collect();
        Ok(())
    }

    fn closed(&self) -> bool {
        self.window.closed()
    }
}
