//! Shares pictures that somebody else hands over at his own pace: PipeWire or an X server. They are encoded by the GPU,
//! copied there first when they are in ordinary memory, or by the CPU when nothing else works.
use std::os::fd::{AsFd, OwnedFd};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::gpu::{Encoder, Frame, Gpu, Imports, Plane, now_us, render_node};
use super::pipewire::{Capture, Place};
use super::portal::{Chosen, Stream};
use super::{layouts, pipewire, x11};
use crate::software::{Pixels, SoftEncoder};
use crate::video::{Encoded, Result, Settings, Source, fit};

/// A still picture is sent this many more times. The first one is coarse, since it has to fit the bitrate.
const SHARPEN: u32 = 8;
/// Before the first picture the desktop may have to start something.
const FIRST: Duration = Duration::from_secs(5);
const FASTEST: u32 = 60;

/// Where the newest picture is.
pub enum View<'a> {
    Memory(Pixels<'a>),
    Gpu(Vec<Plane<'a>>),
}

pub trait Feed {
    /// Waits for a new picture and says when it was drawn. `None` when nothing has changed; then the last one is still there.
    fn next(&mut self, limit: Duration) -> Result<Option<i64>>;
    /// Of the last picture. `None` before the first.
    fn view(&self) -> Option<View<'_>>;
    /// Of the last picture, or the next one.
    fn size(&self) -> (u32, u32);
    /// Pictures inside the GPU are of no use.
    fn through_memory(&mut self);
}

enum Engine {
    // Frames and the encoder refer to `imports`.
    Gpu { encoder: Option<Encoder>, frame: Option<Frame>, imports: Imports },
    Cpu { encoder: Box<SoftEncoder>, cost: Duration },
}

impl Engine {
    /// See `SoftEncoder::reduced`.
    fn reduced(&self) -> bool {
        matches!(self, Engine::Cpu { encoder, .. } if encoder.reduced())
    }
}

pub struct FeedSource {
    engine: Engine,
    gpu: Option<Gpu>,
    feed: Box<dyn Feed>,
    size: (u32, u32),
    settings: Settings,
    due: i64,
    keyframe: bool,
    /// Something has been encoded: this way works.
    proven: bool,
    repeats: u32,
}

fn fitted(size: (u32, u32), settings: Settings) -> Settings {
    let (width, height) = fit(size, (settings.width, settings.height));
    Settings { width, height, ..settings }
}

fn cpu(settings: &Settings) -> Result<Engine> {
    Ok(Engine::Cpu { encoder: Box::new(SoftEncoder::new(settings)?), cost: Duration::ZERO })
}

/// The first graphics card that programs may use.
pub fn any_gpu() -> Result<Gpu> {
    let mut nodes = (128..144).map(|minor| format!("/dev/dri/renderD{minor}"));
    nodes.find_map(|node| Path::new(&node).exists().then(|| Gpu::open(&node).ok())?).ok_or("no video engine".into())
}

/// For pictures of this size. Forgets a GPU that does not work.
fn begin(gpu: &mut Option<Gpu>, size: (u32, u32), settings: &Settings) -> Result<Engine> {
    match gpu.as_ref().map(|gpu| Imports::new(gpu, size)) {
        Some(Ok(imports)) => return Ok(Engine::Gpu { encoder: None, frame: None, imports }),
        Some(Err(error)) => crate::note(&format!("sharing without the video engine: {error}")),
        None => {}
    }
    *gpu = None;
    cpu(settings)
}

impl FeedSource {
    /// `gpu` is the one that encodes; without it the CPU does.
    pub fn new(feed: Box<dyn Feed>, mut gpu: Option<Gpu>, wanted: Settings) -> Result<FeedSource> {
        let size = feed.size();
        let settings = fitted(size, wanted);
        Ok(FeedSource {
            engine: begin(&mut gpu, size, &settings)?,
            gpu,
            feed,
            size,
            settings,
            due: now_us(),
            keyframe: true,
            proven: false,
            repeats: 0,
        })
    }

    /// A new engine for the size the pictures have now.
    fn begin(&mut self) -> Result<()> {
        self.keyframe = true;
        self.engine = begin(&mut self.gpu, self.size, &self.settings)?;
        Ok(())
    }

    /// `new` is false when the same picture is sent once more.
    fn encode(&mut self, new: bool, taken: i64) -> Result<Option<Encoded>> {
        let Some(view) = self.feed.view() else { return Ok(None) };
        let coded = match &mut self.engine {
            Engine::Gpu { encoder, frame, imports } => {
                if new || frame.is_none() {
                    // The old one goes back first, so that a few images are enough.
                    *frame = None;
                    *frame = Some(match &view {
                        View::Gpu(planes) => imports.dmabuf(planes)?,
                        View::Memory(pixels) => imports.upload(pixels)?,
                    });
                }
                let frame = frame.as_ref().ok_or("no picture")?;
                let encoder = match encoder {
                    Some(encoder) => encoder,
                    None => encoder.insert(Encoder::for_pictures(frame, &self.settings)?),
                };
                Some(encoder.encode_picture(frame, self.keyframe, taken)?)
            }
            Engine::Cpu { encoder, cost } => {
                let View::Memory(pixels) = view else { return Err("the picture is only inside the GPU".into()) };
                let started = Instant::now();
                let coded = encoder.encode(pixels, self.keyframe, taken)?;
                *cost = if cost.is_zero() { started.elapsed() } else { (*cost * 7 + started.elapsed()) / 8 };
                coded
            }
        };
        self.keyframe &= coded.is_none();
        self.proven |= coded.is_some();
        Ok(coded)
    }

    /// The first pictures decide which way works on this computer.
    fn try_encode(&mut self, new: bool, taken: i64) -> Result<Option<Encoded>> {
        let error = match self.encode(new, taken) {
            Err(error) if !self.proven => error,
            result => return result,
        };
        if matches!(self.feed.view(), Some(View::Gpu(_))) {
            crate::note(&format!("pictures through memory: {error}"));
            self.feed.through_memory();
            self.begin()?;
            return Ok(None);
        }
        if self.gpu.is_none() {
            return Err(error);
        }
        crate::note(&format!("sharing without the video engine: {error}"));
        self.gpu = None;
        self.begin()?;
        self.encode(true, taken)
    }
}

impl Source for FeedSource {
    fn next(&mut self, limit: Duration) -> Result<Option<Encoded>> {
        std::thread::sleep(Duration::from_micros((self.due - now_us()).max(0) as u64));
        let Some(taken) = self.feed.next(limit)? else {
            if !(self.keyframe || self.repeats < SHARPEN || self.engine.reduced()) {
                return Ok(None);
            }
            self.repeats += 1;
            return self.try_encode(false, now_us());
        };
        let interval = 1_000_000 / i64::from(self.settings.fps);
        // After a pause the rhythm starts again instead of catching up.
        self.due = (self.due + interval).max(now_us() - interval);
        self.repeats = 0;
        if self.feed.size() != self.size {
            // A window has another shape now.
            self.size = self.feed.size();
            self.settings = fitted(self.size, self.settings);
            self.begin()?;
        }
        self.try_encode(true, taken)
    }

    fn want_keyframe(&mut self) {
        self.keyframe = true;
    }

    fn change(&mut self, settings: Settings) -> Result<()> {
        self.settings = fitted(self.size, settings);
        match &mut self.engine {
            Engine::Gpu { encoder, .. } => {
                *encoder = None;
                self.keyframe = true;
            }
            Engine::Cpu { encoder, .. } => encoder.change(&self.settings)?,
        }
        Ok(())
    }

    fn settings(&self) -> Settings {
        self.settings
    }

    fn software(&self) -> bool {
        matches!(self.engine, Engine::Cpu { .. })
    }

    fn cost(&self) -> Duration {
        match &self.engine {
            Engine::Gpu { .. } => Duration::ZERO,
            Engine::Cpu { cost, .. } => *cost,
        }
    }

    fn engine(&self) -> &'static str {
        match &self.engine {
            Engine::Gpu { .. } => "GPU (VA-API)",
            Engine::Cpu { .. } => "CPU (OpenH264)",
        }
    }
}

/// What the desktop sends after the user has chosen it in the dialog.
struct Desktop {
    capture: Capture,
    last: Option<pipewire::Picture>,
    size: (u32, u32),
    ended: Arc<AtomicBool>,
}

impl Feed for Desktop {
    fn next(&mut self, limit: Duration) -> Result<Option<i64>> {
        if self.ended.load(Ordering::Relaxed) {
            return Err("sharing was ended in the desktop".into());
        }
        let Some(picture) = self.capture.next(limit)? else { return Ok(None) };
        self.size = picture.size;
        let taken = picture.taken;
        self.last = Some(picture);
        Ok(Some(taken))
    }

    fn view(&self) -> Option<View<'_>> {
        let picture = self.last.as_ref()?;
        let (width, height) = (picture.size.0 as usize, picture.size.1 as usize);
        Some(match &picture.place {
            Place::Memory => View::Memory(Pixels { data: self.capture.pixels(), stride: width * 4, width, height }),
            Place::Gpu { planes, modifier } => View::Gpu(
                planes
                    .iter()
                    .map(|plane| Plane {
                        fd: plane.fd.as_fd(),
                        offset: plane.offset,
                        stride: plane.stride,
                        modifier: *modifier,
                    })
                    .collect(),
            ),
        })
    }

    fn size(&self) -> (u32, u32) {
        self.size
    }

    fn through_memory(&mut self) {
        self.last = None;
        self.capture.through_memory();
    }
}

/// The GPU the desktop draws with, and which picture layouts both it and the encoder know.
fn shared_layouts() -> Result<(Gpu, Vec<u64>)> {
    let (device, known) = layouts::of_the_desktop()?;
    let gpu = Gpu::open(&render_node(device)?)?;
    // What the driver can make for its encoder it can also take from others.
    let usable = known.into_iter().filter(|modifier| gpu.images(256, 256, &mut [*modifier], 1).is_ok()).collect();
    Ok((gpu, usable))
}

/// Size of what was chosen, in real pixels: what the portal says is smaller on a desktop that enlarges everything.
pub fn size_of(chosen: &Chosen) -> Result<(u32, u32)> {
    let first = Capture::open(chosen.remote()?, &chosen.stream, &[], FASTEST).and_then(|capture| capture.size(FIRST));
    first.or_else(|error| chosen.stream.size.ok_or(error))
}

pub fn open(chosen: &Chosen, settings: Settings, software: bool) -> Result<FeedSource> {
    open_stream(chosen.remote()?, &chosen.stream, chosen.ended(), settings, software)
}

/// `ended` becomes true when the pictures are over.
pub fn open_stream(
    remote: OwnedFd,
    stream: &Stream,
    ended: Arc<AtomicBool>,
    settings: Settings,
    software: bool,
) -> Result<FeedSource> {
    let (gpu, layouts) = if software {
        (None, Vec::new())
    } else {
        match shared_layouts() {
            Ok((gpu, layouts)) => (Some(gpu), layouts),
            Err(error) => {
                crate::note(&format!("pictures through memory: {error}"));
                (any_gpu().ok(), Vec::new())
            }
        }
    };
    let capture = Capture::open(remote, stream, &layouts, FASTEST)?;
    let size = capture.size(FIRST)?;
    let feed = Desktop { capture, last: None, size, ended };
    FeedSource::new(Box::new(feed), gpu, settings)
}

/// Something on an X server.
pub fn open_x11(what: x11::What, settings: Settings, software: bool) -> Result<FeedSource> {
    let gpu = if software { None } else { any_gpu().ok() };
    FeedSource::new(Box::new(x11::Screen::open(what)?), gpu, settings)
}
