//! Shares a monitor or a window, encoded by the video engine or, when that does not work, by the CPU.
use std::time::{Duration, Instant};

use super::capture::{Capture, size};
use super::gpu::{Encoder, Gpu, Picture};
use crate::clock::now_us;
use crate::desktop::Target;
use crate::software::{Pixels, SoftEncoder};
use crate::video::{Encoded, Result, Settings, Source, fit};

/// A still picture is sent this many more times. The first one is coarse, since it has to fit the bitrate.
const SHARPEN: u32 = 8;

/// Who encodes: also for the camera.
pub(super) enum Engine {
    Gpu(Box<Encoder>),
    Cpu { encoder: Box<SoftEncoder>, cost: Duration },
}

impl Engine {
    /// See `SoftEncoder::reduced`.
    fn reduced(&self) -> bool {
        matches!(self, Engine::Cpu { encoder, .. } if encoder.reduced())
    }

    pub(super) fn open(gpu: &Gpu, from: (u32, u32), settings: &Settings, software: bool) -> Result<Engine> {
        let on_the_gpu = if software { Err("switched off".into()) } else { Encoder::new(gpu, from, settings) };
        match on_the_gpu {
            Ok(encoder) => Ok(Engine::Gpu(Box::new(encoder))),
            Err(error) => {
                crate::note(&format!("sharing without the video engine: {error}"));
                Ok(Engine::Cpu { encoder: Box::new(SoftEncoder::new(settings)?), cost: Duration::ZERO })
            }
        }
    }

    /// `picture` has the size the engine was opened for. `None` when it was left out.
    pub(super) fn encode(
        &mut self,
        gpu: &Gpu,
        picture: &Picture,
        keyframe: bool,
        taken: i64,
    ) -> Result<Option<Encoded>> {
        match self {
            Engine::Gpu(encoder) => encoder.encode(picture, keyframe, taken),
            Engine::Cpu { .. } => gpu.read(picture, |pixels| self.encode_here(pixels, keyframe, taken))?,
        }
    }

    /// Only for the CPU: pictures that are in ordinary memory already.
    pub(super) fn encode_here(&mut self, pixels: Pixels<'_>, keyframe: bool, taken: i64) -> Result<Option<Encoded>> {
        let Engine::Cpu { encoder, cost } = self else { return Err("the picture is in the wrong place".into()) };
        let started = Instant::now();
        let coded = encoder.encode(pixels, keyframe, taken)?;
        *cost = if cost.is_zero() { started.elapsed() } else { (*cost * 7 + started.elapsed()) / 8 };
        Ok(coded)
    }

    pub(super) fn software(&self) -> bool {
        matches!(self, Engine::Cpu { .. })
    }

    pub(super) fn cost(&self) -> Duration {
        match self {
            Engine::Gpu(_) => Duration::ZERO,
            Engine::Cpu { cost, .. } => *cost,
        }
    }

    pub(super) fn name(&self) -> &'static str {
        match self {
            Engine::Gpu(_) => "GPU (Media Foundation)",
            Engine::Cpu { .. } => "CPU (OpenH264)",
        }
    }

    /// Another bitrate without a new engine. False when that does not work here.
    pub(super) fn bitrate(&mut self, bitrate: u32) -> bool {
        match self {
            Engine::Gpu(encoder) => encoder.bitrate(bitrate),
            Engine::Cpu { .. } => false,
        }
    }
}

pub struct ScreenSource {
    capture: Capture,
    gpu: Gpu,
    engine: Engine,
    /// Our copy of the last picture: Windows wants its own back, and a still picture is sent again.
    picture: Option<Picture>,
    /// Size of the original.
    size: (u32, u32),
    settings: Settings,
    keyframe: bool,
    repeats: u32,
    due: i64,
}

fn fitted(size: (u32, u32), settings: Settings) -> Settings {
    let (width, height) = fit(size, (settings.width, settings.height));
    Settings { width, height, ..settings }
}

impl ScreenSource {
    /// `wanted` holds the largest size; the picture keeps its shape. `software` skips the video engine.
    pub fn open(target: &Target, wanted: Settings, software: bool) -> Result<ScreenSource> {
        let size = size(target)?;
        let settings = fitted(size, wanted);
        let gpu = Gpu::open()?;
        Ok(ScreenSource {
            engine: Engine::open(&gpu, size, &settings, software)?,
            capture: Capture::open(&gpu, target)?,
            gpu,
            picture: None,
            size,
            settings,
            keyframe: true,
            repeats: 0,
            due: now_us(),
        })
    }

    fn encode(&mut self, taken: i64) -> Result<Option<Encoded>> {
        let Some(picture) = &self.picture else { return Ok(None) };
        let coded = self.engine.encode(&self.gpu, picture, self.keyframe, taken)?;
        self.keyframe &= coded.is_none();
        Ok(coded)
    }
}

impl Source for ScreenSource {
    fn next(&mut self, limit: Duration) -> Result<Option<Encoded>> {
        std::thread::sleep(Duration::from_micros((self.due - now_us()).max(0) as u64));
        let interval = 1_000_000 / i64::from(self.settings.fps);
        let Some(captured) = self.capture.next(limit)? else {
            if self.picture.is_none() || !(self.keyframe || self.repeats < SHARPEN || self.engine.reduced()) {
                return Ok(None);
            }
            self.repeats += 1;
            return self.encode(now_us());
        };
        self.repeats = 0;
        // After a pause the rhythm starts again instead of catching up.
        self.due = (self.due + interval).max(now_us() - interval);
        if captured.size != self.size && captured.size.0 >= 2 && captured.size.1 >= 2 {
            // The window has another shape now.
            self.size = captured.size;
            self.picture = None;
            self.change(self.settings)?;
        }
        let picture = match self.picture.take() {
            Some(picture) => picture,
            None => self.gpu.picture(self.size)?,
        };
        self.gpu.copy(&captured.texture, &picture);
        self.picture = Some(picture);
        let coded = self.encode(captured.taken);
        // Only now: the copy above is a job for the GPU, and Windows draws into the original as soon as it has it back.
        drop(captured);
        coded
    }

    fn want_keyframe(&mut self) {
        self.keyframe = true;
    }

    fn change(&mut self, settings: Settings) -> Result<()> {
        let settings = fitted(self.size, settings);
        let only_bitrate = settings == Settings { bitrate: settings.bitrate, ..self.settings };
        self.settings = settings;
        if let Engine::Gpu(encoder) = &mut self.engine
            && only_bitrate
            && encoder.from() == self.size
            && encoder.bitrate(settings.bitrate)
        {
            return Ok(());
        }
        if let Engine::Cpu { encoder, .. } = &mut self.engine
            && only_bitrate
        {
            return encoder.change(&settings);
        }
        self.engine = Engine::open(&self.gpu, self.size, &settings, self.engine.software())?;
        self.keyframe = true;
        Ok(())
    }

    fn settings(&self) -> Settings {
        self.settings
    }

    fn software(&self) -> bool {
        self.engine.software()
    }

    fn cost(&self) -> Duration {
        self.engine.cost()
    }

    fn engine(&self) -> &'static str {
        self.engine.name()
    }
}
