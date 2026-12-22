//! Shares a monitor or a window through the GPU's encoder.
use std::time::Duration;

use super::gpu::{Encoder, Gpu, Images, now_us, render_node};
use super::screen::{Screen, Wanted};
use crate::video::{Encoded, Result, Settings, Source};

/// A still picture is sent this many more times. The first one is coarse, since it has to fit the bitrate.
const SHARPEN: u32 = 8;

pub enum What<'a> {
    /// By its name, such as `eDP-1`.
    Monitor(&'a str),
    /// By a part of its title.
    Window(&'a str),
}

pub struct ScreenSource {
    // Dropped in this order: the encoder and the compositor refer to the images.
    encoder: Encoder,
    screen: Screen,
    images: Images,
    settings: Settings,
    /// The image the compositor fills next, or is filling when `requested`.
    index: usize,
    requested: bool,
    latest: Option<(usize, i64)>,
    due: i64,
    keyframe: bool,
    repeats: u32,
}

impl ScreenSource {
    /// Pictures larger than `limit` are made smaller, keeping their shape.
    pub fn open(
        what: &What<'_>,
        limit: (u32, u32),
        fps: u32,
        bitrate: u32,
        high_profile: bool,
    ) -> Result<ScreenSource> {
        let mut screen = Screen::connect()?;
        let wanted = match what {
            What::Monitor(name) => screen.select_monitor(name)?,
            What::Window(title) => screen.select_window(title)?,
        };
        let Wanted { width, height, device, mut modifiers } = wanted;
        let gpu = Gpu::open(&render_node(device)?)?;
        let images = gpu.images(width, height, &mut modifiers, 3)?;
        let (width, height) = fit((width, height), limit);
        let settings = Settings { width, height, fps, bitrate, high_profile };
        let encoder = Encoder::for_images(&images, &settings)?;
        screen.use_images(&images);
        Ok(ScreenSource {
            encoder,
            screen,
            images,
            settings,
            index: 0,
            requested: false,
            latest: None,
            due: now_us(),
            keyframe: true,
            repeats: 0,
        })
    }

    fn encode(&mut self, index: usize, taken: i64) -> Result<Encoded> {
        let keyframe = std::mem::take(&mut self.keyframe);
        self.encoder.encode(&self.images, index, keyframe, taken)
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
            let Some((index, _)) = self.latest.filter(|_| self.keyframe || self.repeats < SHARPEN) else {
                return Ok(None);
            };
            self.repeats += 1;
            return self.encode(index, now_us()).map(Some);
        };
        let current = self.index;
        self.latest = Some((current, taken));
        self.repeats = 0;
        self.requested = false;
        self.index = (self.index + 1) % self.images.count();
        // After a pause the rhythm starts again instead of catching up.
        self.due = (self.due + interval).max(now_us() - interval);
        if self.due <= now_us() {
            // Late already: let the compositor copy while the encoder works.
            self.request()?;
        }
        self.encode(current, taken).map(Some)
    }

    fn want_keyframe(&mut self) {
        self.keyframe = true;
    }

    fn set_bitrate(&mut self, bitrate: u32) -> Result<()> {
        // FFmpeg cannot change a running VA-API encoder. The new one starts with a keyframe.
        let settings = Settings { bitrate, ..self.settings };
        self.encoder = Encoder::for_images(&self.images, &settings)?;
        self.settings = settings;
        Ok(())
    }

    fn settings(&self) -> Settings {
        self.settings
    }
}

/// H.264 needs even sizes; window sizes can be odd.
fn fit((width, height): (u32, u32), limit: (u32, u32)) -> (u32, u32) {
    let scale = (f64::from(limit.0) / f64::from(width)).min(f64::from(limit.1) / f64::from(height)).min(1.0);
    let side = |side: u32| ((f64::from(side) * scale / 2.0).round() as u32 * 2).max(16).min(side.max(16) & !1);
    (side(width), side(height))
}

#[cfg(test)]
mod tests {
    use super::fit;

    #[test]
    fn sizes_are_even_and_within_the_limit() {
        assert_eq!(fit((1920, 1200), (1920, 1200)), (1920, 1200));
        assert_eq!(fit((2560, 1440), (1920, 1080)), (1920, 1080));
        assert_eq!(fit((1921, 1081), (3840, 2160)), (1920, 1080));
        assert_eq!(fit((1000, 2000), (1920, 1080)), (540, 1080));
    }
}
