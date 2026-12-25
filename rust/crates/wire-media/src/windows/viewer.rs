//! Decodes and shows a share in a window: with the video engine, or on the CPU.
use std::time::Duration;

use super::gpu::{Decoder, Gpu, Picture};
use super::window::{Screen, Window, now_us};
use crate::playout::Queue;
use crate::software::{Decoded, SoftDecoder};
use crate::stamp;
use crate::video::{Coding, Encoded, Result, Shown, Viewer};

/// How often to ask whether a picture has reached the desktop.
const LOOK: Duration = Duration::from_millis(1);
const SIZE: (u32, u32) = (1280, 720);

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

/// How long one refresh of the monitor takes. The window can be moved to another one.
struct Refresh {
    interval: i64,
    asked: i64,
}

impl Refresh {
    fn new(window: &Window) -> Refresh {
        Refresh { interval: window.refresh(), asked: now_us() }
    }

    fn get(&mut self, window: &Window) -> i64 {
        if now_us() - self.asked > 1_000_000 {
            *self = Refresh::new(window);
        }
        self.interval
    }
}

/// Sees every decoded picture and its number. For measuring.
pub type Inspector = Box<dyn FnMut(&Gpu, &Picture, u64)>;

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
    viewer.inspect(Box::new(move |gpu, picture, number| {
        if let Ok(Some(stamp)) = gpu.stamp(picture) {
            tell(number, stamp);
        }
    }));
    Ok(Box::new(viewer))
}

pub struct GpuViewer {
    gpu: Gpu,
    decoder: Decoder,
    waiting: Queue<Picture>,
    // Goes before the window it shows pictures in.
    screen: Screen,
    window: Window,
    refresh: Refresh,
    shown: Vec<Shown>,
    inspect: Option<Inspector>,
}

impl GpuViewer {
    pub fn open(title: &str) -> Result<GpuViewer> {
        let gpu = Gpu::open()?;
        let decoder = Decoder::new(&gpu)?;
        let window = Window::open(title, SIZE)?;
        let screen = Screen::new(&gpu, &window)?;
        let refresh = Refresh::new(&window);
        let waiting = Queue::default();
        Ok(GpuViewer { gpu, decoder, waiting, screen, window, refresh, shown: Vec::new(), inspect: None })
    }

    pub fn inspect(&mut self, inspector: Inspector) {
        self.inspect = Some(inspector);
    }

    fn show_due(&mut self) -> Result<()> {
        self.shown.extend(self.screen.shown());
        if !self.screen.ready() {
            return Ok(());
        }
        let refresh = self.refresh.get(&self.window);
        let Some((number, picture)) = self.waiting.take(now_us(), refresh) else { return Ok(()) };
        self.screen.show(&self.gpu, &self.window, &picture, number)
    }
}

impl Viewer for GpuViewer {
    fn add(&mut self, picture: &Encoded) -> Result<()> {
        let Some(decoded) = self.decoder.decode(&picture.data)? else { return Ok(()) };
        if let Some(inspect) = &mut self.inspect {
            inspect(&self.gpu, &decoded, self.waiting.next_number());
        }
        self.waiting.add(picture.taken, now_us(), decoded);
        self.show_due()
    }

    fn idle(&mut self, limit: Duration) -> Result<()> {
        self.show_due()?;
        std::thread::sleep(limit);
        Ok(())
    }

    fn due(&self) -> Option<Duration> {
        let due = self.waiting.due(now_us()).map(|left| Duration::from_micros(left as u64));
        // Often enough to notice when the desktop has taken the last one.
        if self.screen.ready() { due } else { Some(LOOK) }
    }

    fn closed(&self) -> bool {
        self.window.closed()
    }

    fn shown(&mut self) -> Vec<Shown> {
        std::mem::take(&mut self.shown)
    }

    fn skipped(&self) -> usize {
        self.waiting.replaced()
    }

    fn engine(&self) -> &'static str {
        "GPU (Direct3D 11)"
    }
}

/// Sees every decoded picture and its number. For measuring.
pub type SoftInspector = Box<dyn FnMut(&Decoded, u64)>;

pub struct SoftViewer {
    window: Window,
    decoder: SoftDecoder,
    waiting: Queue<Decoded>,
    /// The picture that was drawn last. The next one is decoded into its memory.
    spare: Option<Decoded>,
    /// The size of the window it was drawn for.
    size: Option<(u32, u32)>,
    refresh: Refresh,
    /// Drawn, and on the screen from the time in it unless something else is drawn before.
    drawn: Option<Shown>,
    shown: Vec<Shown>,
    skipped: usize,
    inspect: Option<SoftInspector>,
}

impl SoftViewer {
    pub fn open(title: &str, coding: Coding) -> Result<SoftViewer> {
        let window = Window::open(title, SIZE)?;
        Ok(SoftViewer {
            refresh: Refresh::new(&window),
            window,
            decoder: SoftDecoder::open(coding)?,
            waiting: Queue::default(),
            spare: None,
            size: None,
            drawn: None,
            shown: Vec::new(),
            skipped: 0,
            inspect: None,
        })
    }

    pub fn inspect(&mut self, inspector: SoftInspector) {
        self.inspect = Some(inspector);
    }

    fn show_due(&mut self) -> Result<()> {
        self.shown.extend(self.drawn.take_if(|drawn| drawn.at <= now_us()));
        let refresh = self.refresh.get(&self.window);
        let Some((number, picture)) = self.waiting.take(now_us(), refresh) else {
            // A picture that stands still follows a new size of the window.
            if self.window.size() != self.size
                && let Some(picture) = &self.spare
            {
                self.size = self.window.size();
                self.window.draw(picture)?;
            }
            return Ok(());
        };
        self.size = self.window.size();
        let at = self.window.draw(&picture)?;
        if let Some(before) = self.drawn.replace(Shown { picture: number, at }) {
            // Drawing takes time: the one before may have made it meanwhile.
            if before.at < at {
                self.shown.push(before);
            } else {
                self.skipped += 1;
            }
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
        std::thread::sleep(limit);
        Ok(())
    }

    fn due(&self) -> Option<Duration> {
        self.waiting.due(now_us()).map(|left| Duration::from_micros(left as u64))
    }

    fn closed(&self) -> bool {
        self.window.closed()
    }

    fn shown(&mut self) -> Vec<Shown> {
        std::mem::take(&mut self.shown)
    }

    fn skipped(&self) -> usize {
        self.skipped
    }

    fn engine(&self) -> &'static str {
        self.decoder.name()
    }
}
