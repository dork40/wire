//! A webcam as a source of pictures. It is on exactly as long as the value exists.
use std::path::Path;
use std::time::{Duration, Instant};

use super::gpu::{CameraInput, Decoder, Encoder, Frame, Gpu, now_us};
use crate::desktop::{CAMERA_SIZE, Camera};
use crate::software::{Pixels, SoftEncoder};
use crate::video::{Encoded, Result, Settings, Source, fit};

const FPS: u32 = 30;
/// Longer without a picture means that the camera is stuck.
const SILENCE: Duration = Duration::from_secs(5);
/// How often to look for a picture.
const LOOK: Duration = Duration::from_millis(1);

/// The cameras of this computer. Does not open them.
pub fn list() -> Vec<Camera> {
    let Ok(folder) = std::fs::read_dir("/sys/class/video4linux") else { return Vec::new() };
    let mut cameras: Vec<(u32, Camera)> = folder
        .flatten()
        .filter_map(|entry| {
            let read = |file: &str| std::fs::read_to_string(entry.path().join(file)).ok();
            let node = entry.file_name().into_string().ok()?;
            let number = node.strip_prefix("video")?.parse().ok()?;
            // Webcams have a second device for metadata.
            if read("index")?.trim() != "0" {
                return None;
            }
            Some((number, Camera { id: format!("/dev/{node}"), name: read("name")?.trim().to_owned() }))
        })
        .collect();
    cameras.sort_by_key(|(number, _)| *number);
    cameras.into_iter().map(|(_, camera)| camera).collect()
}

enum Engine {
    /// The encoder needs the first picture to know what comes in.
    Gpu {
        decoder: Decoder,
        encoder: Option<Encoder>,
    },
    Cpu {
        decoder: Decoder,
        encoder: Box<SoftEncoder>,
        pixels: Vec<u8>,
        cost: Duration,
    },
}

pub struct CameraSource {
    input: CameraInput,
    engine: Engine,
    settings: Settings,
    keyframe: bool,
    /// Something has been encoded: the engine works.
    proven: bool,
    /// Pictures before this time are left out, for less than the camera's own speed.
    due: i64,
    last: Instant,
}

impl CameraSource {
    pub fn open(device: &str, wanted: Settings, software: bool) -> Result<CameraSource> {
        // Uncompressed pictures are slow over USB, so JPEG first.
        let jpeg = CameraInput::open(device, Some("mjpeg"), CAMERA_SIZE, FPS);
        let input = match jpeg {
            Ok(input) => input,
            Err(error) => {
                crate::note(&format!("no JPEG from the camera: {error}"));
                CameraInput::open(device, None, (640, 480), FPS)?
            }
        };
        let settings = limited(wanted);
        let on_the_gpu = || -> Result<Engine> {
            let mut nodes = (128..144).map(|minor| format!("/dev/dri/renderD{minor}"));
            let gpu = nodes.find_map(|node| Path::new(&node).exists().then(|| Gpu::open(&node).ok())?);
            Ok(Engine::Gpu { decoder: input.decoder(Some(&gpu.ok_or("no video engine")?))?, encoder: None })
        };
        let engine = if software { Err("switched off".into()) } else { on_the_gpu() };
        let engine = engine.or_else(|error: String| {
            crate::note(&format!("camera without the video engine: {error}"));
            cpu(&input, &settings)
        })?;
        Ok(CameraSource { input, engine, settings, keyframe: true, proven: false, due: 0, last: Instant::now() })
    }

    fn encode(&mut self, data: &[u8], taken: i64) -> Result<Option<Encoded>> {
        match &mut self.engine {
            Engine::Gpu { decoder, encoder } => {
                let Some(picture) = decoder.decode(data)? else { return Ok(None) };
                self.settings = sized(&picture, self.settings);
                let encoder = match encoder {
                    Some(encoder) => encoder,
                    None => encoder.insert(Encoder::for_pictures(&picture, &self.settings)?),
                };
                encoder.encode_picture(&picture, self.keyframe, taken).map(Some)
            }
            Engine::Cpu { decoder, encoder, pixels, cost } => {
                let started = Instant::now();
                let Some(picture) = decoder.decode(data)? else { return Ok(None) };
                let settings = sized(&picture, self.settings);
                if (settings.width, settings.height) != (self.settings.width, self.settings.height) {
                    **encoder = SoftEncoder::new(&settings)?;
                    self.settings = settings;
                }
                let yuv = picture.yuv()?;
                yuv.to_pixels(pixels);
                let (width, height) = (yuv.width, yuv.height);
                let picture = Pixels { data: pixels, stride: width * 4, width, height };
                let coded = encoder.encode(picture, self.keyframe, taken)?;
                *cost = if cost.is_zero() { started.elapsed() } else { (*cost * 7 + started.elapsed()) / 8 };
                Ok(coded)
            }
        }
    }
}

fn cpu(input: &CameraInput, settings: &Settings) -> Result<Engine> {
    let encoder = Box::new(SoftEncoder::new(settings)?);
    Ok(Engine::Cpu { decoder: input.decoder(None)?, encoder, pixels: Vec::new(), cost: Duration::ZERO })
}

fn limited(settings: Settings) -> Settings {
    let (width, height) = fit(CAMERA_SIZE, (settings.width, settings.height));
    Settings { width, height, fps: settings.fps.min(FPS), ..settings }
}

/// Not larger than what the camera really sends, and of the same shape.
fn sized(picture: &Frame, settings: Settings) -> Settings {
    let (width, height) = fit(picture.size(), (settings.width, settings.height));
    Settings { width, height, ..settings }
}

impl Source for CameraSource {
    fn next(&mut self, limit: Duration) -> Result<Option<Encoded>> {
        let end = Instant::now() + limit;
        loop {
            let Some((data, taken)) = self.input.read()? else {
                if self.last.elapsed() > SILENCE {
                    return Err("the camera sends no pictures".into());
                }
                if Instant::now() >= end {
                    return Ok(None);
                }
                std::thread::sleep(LOOK);
                continue;
            };
            self.last = Instant::now();
            let now = now_us();
            // Some drivers use another clock.
            let taken = if (now - 1_000_000..=now).contains(&taken) { taken } else { now };
            let interval = 1_000_000 / i64::from(self.settings.fps);
            // A little early is fine: the camera's rhythm is not exact.
            if taken < self.due - interval / 4 {
                continue;
            }
            self.due = (self.due + interval).max(taken);
            let mut coded = self.encode(&data, taken);
            if let Err(error) = &coded {
                if self.proven {
                    // Webcams send a broken picture now and then.
                    crate::note(&format!("left out a camera picture: {error}"));
                    return Ok(None);
                }
                if matches!(self.engine, Engine::Gpu { .. }) {
                    crate::note(&format!("camera without the video engine: {error}"));
                    self.engine = cpu(&self.input, &self.settings)?;
                    coded = self.encode(&data, taken);
                }
            }
            let coded = coded?;
            if coded.is_some() {
                self.keyframe = false;
                self.proven = true;
            }
            return Ok(coded);
        }
    }

    fn want_keyframe(&mut self) {
        self.keyframe = true;
    }

    fn change(&mut self, settings: Settings) -> Result<()> {
        self.settings = limited(settings);
        self.keyframe = true;
        match &mut self.engine {
            Engine::Gpu { encoder, .. } => *encoder = None,
            Engine::Cpu { encoder, cost, .. } => {
                **encoder = SoftEncoder::new(&self.settings)?;
                *cost = Duration::ZERO;
            }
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
