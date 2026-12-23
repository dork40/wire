//! Made-up moving pictures for tests and measurements, so nothing on the screen and no camera is needed.
use std::fs::File;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use crate::clock::now_us;
use crate::software::{Decoded, Pixels, SoftDecoder, SoftEncoder};
use crate::stamp;
use crate::video::{Coding, Encoded, Result, Settings, Shown, Source, Viewer, fit};

/// Text-like speckle, gradients and hard edges, two screens high.
pub struct Scenery {
    pixels: Vec<u8>,
    width: usize,
    height: usize,
}

impl Scenery {
    pub fn new(width: usize, height: usize) -> Scenery {
        let mut noise = 0x1234_5678_u32;
        let mut pixels = Vec::with_capacity(width * height * 8);
        for y in 0..height * 2 {
            for x in 0..width {
                if x % 3 == 0 {
                    noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                }
                let line = y % 18 < 11 && (x / 400 + y / 300) % 2 == 0;
                pixels.extend(if line && noise >> 30 == 0 {
                    [230, 235, 240, 0]
                } else if (x / 160 + y / 160) % 5 == 0 {
                    [(x * 255 / width) as u8, (y * 255 / height / 2) as u8, 160, 0]
                } else {
                    [46, 34, 30, 0]
                });
            }
        }
        Scenery { pixels, width, height }
    }

    /// The part of the picture that starts `top` rows down.
    pub fn at(&self, top: usize) -> &[u8] {
        let row = self.width * 4;
        &self.pixels[top % self.height * row..][..self.height * row]
    }
}

/// What a `Hidden` viewer has seen, and a way to close it.
#[derive(Default)]
pub struct Seen {
    /// The times read out of the pictures, in milliseconds.
    pub stamps: Vec<u32>,
    pub size: (usize, usize),
    pub close: bool,
}

/// Decodes like a real viewer, but opens no window.
pub struct Hidden {
    decoder: SoftDecoder,
    seen: Arc<Mutex<Seen>>,
    spare: Option<Decoded>,
    shown: Vec<Shown>,
    count: u64,
}

impl Hidden {
    pub fn open(seen: Arc<Mutex<Seen>>, coding: Coding) -> Result<Hidden> {
        Ok(Hidden { decoder: SoftDecoder::open(coding)?, seen, spare: None, shown: Vec::new(), count: 0 })
    }

    fn seen(&self) -> MutexGuard<'_, Seen> {
        self.seen.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Viewer for Hidden {
    fn add(&mut self, picture: &Encoded) -> Result<()> {
        let Some(decoded) = self.decoder.decode(&picture.data, self.spare.take())? else { return Ok(()) };
        let green: Vec<u8> =
            decoded.data[..decoded.width * 4 * stamp::ROWS].iter().skip(1).step_by(4).copied().collect();
        {
            let mut seen = self.seen();
            seen.stamps.extend(stamp::read(&green, decoded.width, decoded.width));
            seen.size = (decoded.width, decoded.height);
        }
        self.spare = Some(decoded);
        self.shown.push(Shown { picture: self.count, at: now_us() });
        self.count += 1;
        Ok(())
    }

    fn idle(&mut self, limit: Duration) -> Result<()> {
        std::thread::sleep(limit);
        Ok(())
    }

    fn due(&self) -> Option<Duration> {
        None
    }

    fn closed(&self) -> bool {
        self.seen().close
    }

    fn shown(&mut self) -> Vec<Shown> {
        std::mem::take(&mut self.shown)
    }

    fn skipped(&self) -> usize {
        0
    }

    fn engine(&self) -> &'static str {
        "no window"
    }
}

/// Scenery with the time in its corner (see `stamp`), encoded on the CPU.
pub struct MadeUp {
    scenery: Scenery,
    encoder: SoftEncoder,
    settings: Settings,
    count: usize,
    due: i64,
    keyframe: bool,
    cost: Duration,
    /// Open for as long as the source, like the device of a camera.
    _device: Option<File>,
}

impl MadeUp {
    /// A picture of `size`, sent no larger than `settings` say.
    pub fn open(size: (u32, u32), settings: Settings) -> Result<MadeUp> {
        let settings = within(size, settings);
        Ok(MadeUp {
            scenery: Scenery::new(size.0 as usize, size.1 as usize),
            encoder: SoftEncoder::new(&settings)?,
            settings,
            count: 0,
            due: now_us(),
            keyframe: true,
            cost: Duration::ZERO,
            _device: None,
        })
    }

    /// Stands in for a camera: keeps `device` open.
    pub fn camera(device: &str, size: (u32, u32), settings: Settings) -> Result<MadeUp> {
        let device = File::open(device).map_err(|error| error.to_string())?;
        Ok(MadeUp { _device: Some(device), ..MadeUp::open(size, settings)? })
    }
}

fn within(size: (u32, u32), settings: Settings) -> Settings {
    let (width, height) = fit(size, (settings.width, settings.height));
    Settings { width, height, ..settings }
}

impl Source for MadeUp {
    fn next(&mut self, _: Duration) -> Result<Option<Encoded>> {
        let now = now_us();
        std::thread::sleep(Duration::from_micros((self.due - now).max(0) as u64));
        self.due = self.due.max(now) + 1_000_000 / i64::from(self.settings.fps);
        let (width, height) = (self.scenery.width, self.scenery.height);
        let mut pixels = self.scenery.at(self.count * 6).to_vec();
        self.count += 1;
        let taken = now_us();
        if width >= stamp::WIDTH {
            stamp::draw(&mut pixels, width * 4, (taken / 1000) as u32);
        }
        let picture = Pixels { data: &pixels, stride: width * 4, width, height };
        let coded = self.encoder.encode(picture, self.keyframe, taken)?;
        self.keyframe &= coded.is_none();
        self.cost = Duration::from_micros((now_us() - taken) as u64);
        Ok(coded)
    }

    fn want_keyframe(&mut self) {
        self.keyframe = true;
    }

    fn change(&mut self, settings: Settings) -> Result<()> {
        self.settings = within((self.scenery.width as u32, self.scenery.height as u32), settings);
        self.encoder = SoftEncoder::new(&self.settings)?;
        Ok(())
    }

    fn settings(&self) -> Settings {
        self.settings
    }

    fn software(&self) -> bool {
        true
    }

    fn cost(&self) -> Duration {
        self.cost
    }

    fn engine(&self) -> &'static str {
        "test pictures"
    }
}

/// The same pictures, handed to the graphics card like those of a desktop that sends them through memory.
#[cfg(target_os = "linux")]
struct Drawn {
    scenery: Scenery,
    pixels: Vec<u8>,
    count: usize,
}

#[cfg(target_os = "linux")]
impl crate::linux::feed::Feed for Drawn {
    fn next(&mut self, _: Duration) -> Result<Option<i64>> {
        self.pixels.clear();
        self.pixels.extend_from_slice(self.scenery.at(self.count * 6));
        self.count += 1;
        let taken = now_us();
        let width = self.scenery.width;
        // Small pictures get one of full size, as from `MadeUp`.
        stamp::draw_in(&mut self.pixels, width * 4, width.max(1920), (taken / 1000) as u32);
        Ok(Some(taken))
    }

    fn view(&self) -> Option<crate::linux::feed::View<'_>> {
        let (width, height) = (self.scenery.width, self.scenery.height);
        let picture = Pixels { data: &self.pixels, stride: width * 4, width, height };
        (self.count > 0).then_some(crate::linux::feed::View::Memory(picture))
    }

    fn size(&self) -> (u32, u32) {
        (self.scenery.width as u32, self.scenery.height as u32)
    }

    fn through_memory(&mut self) {}
}

/// Made-up pictures encoded by the video engine. `size` has to be wide enough for the stamp.
///
/// On a line held at 3 Mbit/s this hung the video engine of an AMD card (1002:7480) (see DECISIONS.md, section 17). Not on a
/// computer that somebody is using.
#[cfg(target_os = "linux")]
pub fn open_on_gpu(size: (u32, u32), settings: Settings) -> Result<Box<dyn Source>> {
    let scenery = Scenery::new(size.0 as usize, size.1 as usize);
    let drawn = Drawn { scenery, pixels: Vec::new(), count: 0 };
    let gpu = crate::linux::feed::any_gpu()?;
    Ok(Box::new(crate::linux::feed::FeedSource::new(Box::new(drawn), Some(gpu), settings)?))
}
