//! Decodes and shows a share in a window: on the GPU, or on the CPU with pictures in ordinary memory.
use std::collections::HashMap;
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::time::Duration;

use wayland_client::protocol::wl_buffer::WlBuffer;

use super::gpu::{Converter, Decoder, Frame, Gpu, now_us, render_node};
use super::memory_file;
use super::window::Window;
use crate::playout::Queue;
use crate::software::{Decoded, SoftDecoder};
use crate::stamp;
use crate::video::{Coding, Encoded, Result, Shown, Viewer};

/// The best viewer this computer can run. `software` skips the GPU.
pub fn open(title: &str, software: bool, coding: Coding) -> Result<Box<dyn Viewer>> {
    // The GPU part only knows H.264.
    if !software && coding == Coding::H264 {
        match GpuViewer::open(title) {
            Ok(viewer) => return Ok(Box::new(viewer)),
            Err(error) => crate::note(&format!("watching without the video engine: {error}")),
        }
    }
    Ok(Box::new(SoftViewer::open(title, coding)?))
}

/// A viewer that reads the stamp of every picture (see `stamp`) and tells it with the number of the picture. Costs CPU.
pub fn open_measuring(
    title: &str,
    software: bool,
    mut tell: impl FnMut(u64, u32) + 'static,
) -> Result<Box<dyn Viewer>> {
    if software {
        let mut viewer = SoftViewer::open(title, Coding::H264)?;
        viewer.inspect(Box::new(move |picture, number| {
            if let Some(stamp) = stamp::read_pixels(&picture.data, picture.width * 4, picture.width) {
                tell(number, stamp);
            }
        }));
        return Ok(Box::new(viewer));
    }
    let mut viewer = GpuViewer::open(title)?;
    viewer.inspect(Box::new(move |frame, number| {
        if let Ok((brightness, stride)) = frame.brightness(stamp::ROWS)
            && let Some(stamp) = stamp::read(&brightness, stride, frame.size().0 as usize)
        {
            tell(number, stamp);
        }
    }));
    Ok(Box::new(viewer))
}

pub struct GpuViewer {
    window: Window,
    decoder: Decoder,
    converter: Option<Converter>,
    /// Pictures the compositor may still read, by the number of their GPU image.
    in_use: HashMap<usize, Frame>,
    /// GPU images the compositor knows already.
    buffers: HashMap<usize, WlBuffer>,
    waiting: Queue<Frame>,
    inspect: Option<Inspector>,
}

/// Sees every decoded picture and its number. For measuring.
pub type Inspector = Box<dyn FnMut(&Frame, u64)>;

impl GpuViewer {
    pub fn open(title: &str) -> Result<GpuViewer> {
        let mut window = Window::open(title, "wire-share", (1280, 720))?;
        let gpu = Gpu::open(&render_node(window.gpu()?)?)?;
        let decoder = Decoder::new(&gpu)?;
        window.show_card()?;
        Ok(GpuViewer {
            decoder,
            window,
            converter: None,
            in_use: HashMap::new(),
            buffers: HashMap::new(),
            waiting: Queue::default(),
            inspect: None,
        })
    }

    pub fn inspect(&mut self, inspector: Inspector) {
        self.inspect = Some(inspector);
    }

    fn show_due(&mut self) -> Result<()> {
        let Some((number, decoded)) = self.waiting.take(now_us(), self.window.refresh()) else { return Ok(()) };
        if !self.converter.as_ref().is_some_and(|converter| converter.fits(&decoded)) {
            self.converter = Some(Converter::new(&decoded)?);
            // The old images are gone with the old converter; their numbers can come back.
            self.buffers.drain().for_each(|(_, buffer)| buffer.destroy());
        }
        let Some(converter) = &mut self.converter else { return Ok(()) };
        let shown = converter.convert(&decoded)?;
        let (image, size) = (shown.image_id(), shown.size());
        if !self.buffers.contains_key(&image) {
            self.buffers.insert(image, self.window.import(&shown.export()?.planes(), size, image)?);
        }
        self.window.show(&self.buffers[&image], size, number)?;
        self.in_use.insert(image, shown);
        Ok(())
    }
}

impl Viewer for GpuViewer {
    fn add(&mut self, picture: &Encoded) -> Result<()> {
        let Some(decoded) = self.decoder.decode(&picture.data)? else { return Ok(()) };
        if let Some(inspect) = &mut self.inspect {
            inspect(&decoded, self.waiting.next_number());
        }
        self.waiting.add(picture.taken, now_us(), decoded);
        self.show_due()
    }

    fn idle(&mut self, limit: Duration) -> Result<()> {
        self.show_due()?;
        self.window.wait(limit, Window::closed)?;
        for image in self.window.released() {
            self.in_use.remove(&image);
        }
        Ok(())
    }

    fn due(&self) -> Option<Duration> {
        self.waiting.due(now_us()).map(|left| Duration::from_micros(left as u64))
    }

    fn closed(&self) -> bool {
        self.window.closed()
    }

    fn shown(&mut self) -> Vec<Shown> {
        self.window.shown()
    }

    fn skipped(&self) -> usize {
        self.window.skipped()
    }

    fn engine(&self) -> &'static str {
        "GPU (VA-API)"
    }
}

/// Pictures the compositor can hold at once.
const SLOTS: usize = 4;

/// Memory shared with the compositor.
struct Memory {
    file: File,
    size: (usize, usize),
    buffers: Vec<WlBuffer>,
    /// Buffers get new numbers when the size changes, so a late release of an old one is not mistaken.
    first: usize,
    free: Vec<usize>,
}

pub struct SoftViewer {
    window: Window,
    decoder: SoftDecoder,
    memory: Option<Memory>,
    waiting: Queue<Decoded>,
    /// The picture that was shown last. The next one is decoded into its memory.
    spare: Option<Decoded>,
    /// Its number.
    last: u64,
    inspect: Option<SoftInspector>,
}

/// Sees every decoded picture and its number. For measuring.
pub type SoftInspector = Box<dyn FnMut(&Decoded, u64)>;

impl SoftViewer {
    pub fn open(title: &str, coding: Coding) -> Result<SoftViewer> {
        let decoder = SoftDecoder::open(coding)?;
        let mut window = Window::open(title, "wire-share", (1280, 720))?;
        window.show_card()?;
        Ok(SoftViewer { window, decoder, memory: None, waiting: Queue::default(), spare: None, last: 0, inspect: None })
    }

    pub fn inspect(&mut self, inspector: SoftInspector) {
        self.inspect = Some(inspector);
    }

    fn show_due(&mut self) -> Result<()> {
        if let Some((number, picture)) = self.waiting.take(now_us(), self.window.refresh()) {
            self.last = number;
            self.show(picture)?;
        } else if self.window.outgrown()
            && let Some(picture) = self.spare.take()
        {
            // A picture that stands still.
            self.show(picture)?;
        }
        Ok(())
    }

    fn show(&mut self, picture: Decoded) -> Result<()> {
        let (number, size) = (self.last, (picture.width, picture.height));
        if self.memory.as_ref().is_none_or(|memory| memory.size != size) {
            let old = self.memory.take();
            let first = old.as_ref().map_or(0, |old| old.first + SLOTS);
            old.iter().flat_map(|old| &old.buffers).for_each(WlBuffer::destroy);
            let file = memory_file("wire-view", picture.data.len() * SLOTS)?;
            let buffers = self.window.import_file(&file, (size.0 as i32, size.1 as i32), SLOTS, first);
            self.memory = Some(Memory { file, size, buffers, first, free: (0..SLOTS).collect() });
        }
        let Some(memory) = &mut self.memory else { return Ok(()) };
        // With none free the compositor is behind anyway; the next picture replaces this one.
        if let Some(slot) = memory.free.pop() {
            memory.file.write_all_at(&picture.data, (slot * picture.data.len()) as u64).map_err(|e| e.to_string())?;
            self.window.show(&memory.buffers[slot], (size.0 as u32, size.1 as u32), number)?;
        }
        self.spare = Some(picture);
        Ok(())
    }
}

impl Viewer for SoftViewer {
    fn add(&mut self, picture: &Encoded) -> Result<()> {
        let Some(decoded) = self.decoder.decode(&picture.data, self.spare.take())? else { return Ok(()) };
        if let Some(inspect) = &mut self.inspect {
            inspect(&decoded, self.waiting.next_number());
        }
        self.waiting.add(picture.taken, now_us(), decoded);
        self.show_due()
    }

    fn idle(&mut self, limit: Duration) -> Result<()> {
        self.show_due()?;
        self.window.wait(limit, Window::closed)?;
        let released = self.window.released();
        if let Some(memory) = &mut self.memory {
            memory.free.extend(released.iter().filter_map(|number| number.checked_sub(memory.first)));
        }
        Ok(())
    }

    fn due(&self) -> Option<Duration> {
        self.waiting.due(now_us()).map(|left| Duration::from_micros(left as u64))
    }

    fn closed(&self) -> bool {
        self.window.closed()
    }

    fn shown(&mut self) -> Vec<Shown> {
        self.window.shown()
    }

    fn skipped(&self) -> usize {
        self.window.skipped()
    }

    fn engine(&self) -> &'static str {
        self.decoder.name()
    }
}
