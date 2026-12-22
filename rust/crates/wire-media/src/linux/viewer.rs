//! Decodes on the GPU and shows the result in a window.
use std::collections::{HashMap, VecDeque};
use std::time::Duration;

use wayland_client::protocol::wl_buffer::WlBuffer;

use super::gpu::{Converter, Decoder, Frame, Gpu, now_us, render_node};
use super::window::{Shown, Window};
use crate::playout::Playout;
use crate::video::{Encoded, Result, Viewer};

pub struct GpuViewer {
    window: Window,
    decoder: Decoder,
    converter: Option<Converter>,
    /// Pictures the compositor may still read, by the number of their GPU image.
    in_use: HashMap<usize, Frame>,
    /// GPU images the compositor knows already.
    buffers: HashMap<usize, WlBuffer>,
    /// Decoded pictures with their number and when to show them.
    waiting: VecDeque<(i64, u64, Frame)>,
    playout: Playout,
    /// Not before this time, whatever is due.
    next_at: i64,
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
            waiting: VecDeque::new(),
            playout: Playout::default(),
            next_at: 0,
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

    fn show_due(&mut self) -> Result<()> {
        let now = now_us();
        // Of several that are due only the newest would be seen.
        while self.waiting.get(1).is_some_and(|(due, ..)| *due <= now) {
            self.waiting.pop_front();
        }
        // Two pictures within one refresh would cost one of them. Waiting for the compositor to be ready is
        // no use here: it reports that only after the GPU has finished the last picture, and falls behind.
        if self.next_at.max(self.waiting.front().map_or(i64::MAX, |(due, ..)| *due)) > now {
            return Ok(());
        }
        let Some((_, number, decoded)) = self.waiting.pop_front() else { return Ok(()) };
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
        self.window.show(&self.buffers[&image], size, number)?;
        self.in_use.insert(image, shown);
        self.next_at = now + self.window.refresh();
        Ok(())
    }
}

impl Viewer for GpuViewer {
    fn add(&mut self, picture: &Encoded) -> Result<()> {
        let Some(decoded) = self.decoder.decode(&picture.data)? else { return Ok(()) };
        if let Some(inspect) = &mut self.inspect {
            inspect(&decoded, self.count);
        }
        self.waiting.push_back((self.playout.due(picture.taken, now_us()), self.count, decoded));
        self.count += 1;
        self.show_due()
    }

    fn idle(&mut self, limit: Duration) -> Result<()> {
        self.show_due()?;
        self.window.wait(limit, Window::closed)?;
        self.collect();
        Ok(())
    }

    fn due(&self) -> Option<Duration> {
        let (due, ..) = self.waiting.front()?;
        Some(Duration::from_micros(((*due).max(self.next_at) - now_us()).max(0) as u64))
    }

    fn closed(&self) -> bool {
        self.window.closed()
    }
}
