//! Shares a monitor or a window, encoded by the GPU or, when that does not work, by the CPU.
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::time::{Duration, Instant};

use super::gpu::{Encoder, Gpu, Images, now_us, render_node};
use super::memory_file;
use super::screen::{Screen, Wanted};
use crate::software::{Pixels, SoftEncoder};
use crate::video::{Encoded, Result, Settings, Source};

/// A still picture is sent this many more times. The first one is coarse, since it has to fit the bitrate.
const SHARPEN: u32 = 8;
/// Pictures the compositor and the encoder pass between them.
const IMAGES: usize = 3;

#[derive(Clone, Debug)]
pub enum What {
    /// By its name, such as `eDP-1`.
    Monitor(String),
    /// By its id or a part of its title.
    Window(String),
}

/// Where pictures are and who encodes them.
enum Engine {
    // The encoder refers to the images and has to go first.
    Gpu { encoder: Encoder, images: Images },
    Cpu { encoder: Box<SoftEncoder>, file: File, pixels: Vec<u8>, size: (usize, usize), cost: Duration },
}

impl Engine {
    /// See `SoftEncoder::reduced`.
    fn reduced(&self) -> bool {
        matches!(self, Engine::Cpu { encoder, .. } if encoder.reduced())
    }

    fn gpu(wanted: &Wanted, settings: &Settings) -> Result<Engine> {
        let device = wanted.device.ok_or("the desktop shares no GPU images")?;
        let gpu = Gpu::open(&render_node(device)?)?;
        let images = gpu.images(wanted.width, wanted.height, &mut wanted.modifiers.clone(), IMAGES)?;
        Ok(Engine::Gpu { encoder: Encoder::for_images(&images, settings)?, images })
    }

    fn cpu(wanted: &Wanted, settings: &Settings) -> Result<Engine> {
        if !wanted.memory {
            return Err("the desktop shares pictures only inside the GPU".into());
        }
        let size = (wanted.width as usize, wanted.height as usize);
        let pixels = vec![0; size.0 * size.1 * 4];
        let file = memory_file("wire-share", pixels.len() * IMAGES)?;
        Ok(Engine::Cpu { encoder: Box::new(SoftEncoder::new(settings)?), file, pixels, size, cost: Duration::ZERO })
    }

    fn encode(&mut self, index: usize, keyframe: bool, taken: i64) -> Result<Option<Encoded>> {
        match self {
            Engine::Gpu { encoder, images } => encoder.encode(images, index, keyframe, taken).map(Some),
            Engine::Cpu { encoder, file, pixels, size: (width, height), cost } => {
                let started = Instant::now();
                let start = (index * pixels.len()) as u64;
                file.read_exact_at(pixels, start).map_err(|error| error.to_string())?;
                let picture = Pixels { data: pixels, stride: *width * 4, width: *width, height: *height };
                let coded = encoder.encode(picture, keyframe, taken)?;
                *cost = if cost.is_zero() { started.elapsed() } else { (*cost * 7 + started.elapsed()) / 8 };
                Ok(coded)
            }
        }
    }

    /// The new encoder starts with a keyframe.
    fn change(&mut self, settings: &Settings) -> Result<()> {
        match self {
            // FFmpeg cannot change a running VA-API encoder.
            Engine::Gpu { encoder, images } => *encoder = Encoder::for_images(images, settings)?,
            Engine::Cpu { encoder, cost, .. } => {
                **encoder = SoftEncoder::new(settings)?;
                *cost = Duration::ZERO;
            }
        }
        Ok(())
    }
}

pub struct ScreenSource {
    // Dropped in this order: the compositor refers to the images.
    screen: Screen,
    engine: Engine,
    /// Size of the monitor or window.
    size: (u32, u32),
    settings: Settings,
    /// The image the compositor fills next, or is filling when `requested`.
    index: usize,
    requested: bool,
    latest: Option<(usize, i64)>,
    due: i64,
    keyframe: bool,
    repeats: u32,
}

/// Size of a monitor or window. An error when it does not exist or may not be shared.
pub fn size_of(what: &What) -> Result<(u32, u32)> {
    let wanted = select(&mut Screen::connect()?, what)?;
    Ok((wanted.width, wanted.height))
}

fn select(screen: &mut Screen, what: &What) -> Result<Wanted> {
    match what {
        What::Monitor(name) => screen.select_monitor(name),
        What::Window(name) => screen.select_window(name),
    }
}

impl ScreenSource {
    /// `settings` holds the largest size; the picture keeps its shape. `software` skips the GPU.
    pub fn open(what: &What, settings: Settings, software: bool) -> Result<ScreenSource> {
        let mut screen = Screen::connect()?;
        let wanted = select(&mut screen, what)?;
        let size = (wanted.width, wanted.height);
        let settings = fitted(size, settings);
        let on_the_gpu = if software { Err("switched off".into()) } else { Engine::gpu(&wanted, &settings) };
        let engine = match on_the_gpu {
            Ok(engine) => engine,
            Err(error) => {
                crate::note(&format!("sharing without the video engine: {error}"));
                Engine::cpu(&wanted, &settings)?
            }
        };
        match &engine {
            Engine::Gpu { images, .. } => screen.use_images(images)?,
            Engine::Cpu { file, .. } => screen.use_file(file, IMAGES)?,
        }
        Ok(ScreenSource {
            screen,
            engine,
            size,
            settings,
            index: 0,
            requested: false,
            latest: None,
            due: now_us(),
            keyframe: true,
            repeats: 0,
        })
    }

    fn encode(&mut self, index: usize, taken: i64) -> Result<Option<Encoded>> {
        let coded = self.engine.encode(index, self.keyframe, taken)?;
        self.keyframe &= coded.is_none();
        Ok(coded)
    }

    fn request(&mut self) -> Result<()> {
        self.requested = true;
        self.screen.request(self.index)
    }
}

impl Source for ScreenSource {
    fn next(&mut self, limit: Duration) -> Result<Option<Encoded>> {
        let interval = 1_000_000 / i64::from(self.settings.fps);
        if !self.requested {
            std::thread::sleep(Duration::from_micros((self.due - now_us()).max(0) as u64));
            self.request()?;
        }
        let Some(taken) = self.screen.wait(limit)? else {
            let Some((index, _)) =
                self.latest.filter(|_| self.keyframe || self.repeats < SHARPEN || self.engine.reduced())
            else {
                return Ok(None);
            };
            self.repeats += 1;
            return self.encode(index, now_us());
        };
        let current = self.index;
        self.latest = Some((current, taken));
        self.repeats = 0;
        self.requested = false;
        self.index = (self.index + 1) % IMAGES;
        // After a pause the rhythm starts again instead of catching up.
        self.due = (self.due + interval).max(now_us() - interval);
        if self.due <= now_us() {
            // Late already: let the compositor copy while the encoder works.
            self.request()?;
        }
        self.encode(current, taken)
    }

    fn want_keyframe(&mut self) {
        self.keyframe = true;
    }

    fn change(&mut self, settings: Settings) -> Result<()> {
        let settings = fitted(self.size, settings);
        self.engine.change(&settings)?;
        self.settings = settings;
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

fn fitted(size: (u32, u32), settings: Settings) -> Settings {
    let (width, height) = crate::video::fit(size, (settings.width, settings.height));
    Settings { width, height, ..settings }
}
