//! Windows Graphics Capture for a monitor or one window. The `windows-capture` crate does the calls into Windows; its
//! thread leaves the newest picture here and the encoder takes it at its own pace.
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use windows_capture::capture::{CaptureControl, Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame;
use windows_capture::graphics_capture_api::InternalCaptureControl;
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings, GraphicsCaptureItemType,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings as CaptureSettings,
};
use windows_capture::window::Window;

use crate::clock::now_us;
use crate::desktop::{self, Target, Targets};
use crate::software::{Pixels, SoftEncoder};
use crate::video::{Encoded, Result, Settings, Source, fit};

/// A still picture is sent this many more times. The first one is coarse, since it has to fit the bitrate.
const SHARPEN: u32 = 8;

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn id(window: &Window) -> String {
    format!("{:x}", window.as_raw_hwnd() as usize)
}

/// What can be shared right now.
pub fn targets() -> Result<Targets> {
    let monitors = Monitor::enumerate().map_err(text)?;
    let windows = Window::enumerate().map_err(text)?.into_iter().filter_map(|window| {
        let title = window.title().ok().filter(|title| !title.is_empty())?;
        // Hidden system windows have no size.
        window.width().ok().filter(|width| *width > 0)?;
        Some(desktop::Window { id: id(&window), title, app: window.process_name().unwrap_or_default() })
    });
    let mut windows: Vec<desktop::Window> = windows.collect();
    windows.sort_by_key(|window| (window.title.to_lowercase(), window.id.clone()));
    Ok(Targets { monitors: monitors.iter().filter_map(|monitor| monitor.device_name().ok()).collect(), windows })
}

fn monitor(name: &str) -> Result<Monitor> {
    let mut monitors = Monitor::enumerate().map_err(text)?.into_iter();
    monitors.find(|monitor| monitor.device_name().is_ok_and(|found| found == name)).ok_or("no such monitor".into())
}

fn window(wanted: &str) -> Result<Window> {
    let mut windows = Window::enumerate().map_err(text)?.into_iter();
    windows.find(|window| id(window) == wanted).ok_or("the window is closed".into())
}

/// Size of a monitor or window. Nothing is captured yet.
pub fn size(target: &Target) -> Result<(u32, u32)> {
    let (width, height) = match target {
        Target::Monitor(name) => {
            let monitor = monitor(name)?;
            (monitor.width().map_err(text)?, monitor.height().map_err(text)?)
        }
        Target::Window(id) => {
            let window = window(id)?;
            let side = |side: i32| side.max(0) as u32;
            (side(window.width().map_err(text)?), side(window.height().map_err(text)?))
        }
    };
    if width < 2 || height < 2 { Err("the window is minimised".into()) } else { Ok((width, height)) }
}

#[derive(Default)]
struct Latest {
    data: Vec<u8>,
    stride: usize,
    size: (usize, usize),
    taken: i64,
    fresh: bool,
    closed: bool,
}

#[derive(Default)]
struct Shared {
    latest: Mutex<Latest>,
    arrived: Condvar,
}

impl Shared {
    fn latest(&self) -> MutexGuard<'_, Latest> {
        self.latest.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct Handler(Arc<Shared>);

impl GraphicsCaptureApiHandler for Handler {
    type Flags = Arc<Shared>;
    type Error = String;

    fn new(context: Context<Arc<Shared>>) -> Result<Handler> {
        Ok(Handler(context.flags))
    }

    fn on_frame_arrived(&mut self, frame: &mut Frame<'_>, _: InternalCaptureControl) -> Result<()> {
        let taken = now_us();
        let mut buffer = frame.buffer().map_err(text)?;
        let (width, height, stride) = (buffer.width(), buffer.height(), buffer.row_pitch() as usize);
        let mut latest = self.0.latest();
        latest.data.clear();
        latest.data.extend_from_slice(buffer.as_raw_buffer());
        (latest.stride, latest.size) = (stride, (width as usize, height as usize));
        (latest.taken, latest.fresh) = (taken, true);
        self.0.arrived.notify_one();
        Ok(())
    }

    fn on_closed(&mut self) -> Result<()> {
        self.0.latest().closed = true;
        self.0.arrived.notify_one();
        Ok(())
    }
}

pub struct ScreenSource {
    control: Option<CaptureControl<Handler, String>>,
    shared: Arc<Shared>,
    picture: Latest,
    encoder: SoftEncoder,
    settings: Settings,
    keyframe: bool,
    repeats: u32,
    due: i64,
    cost: Duration,
}

impl ScreenSource {
    /// `wanted` holds the largest size; the picture keeps its shape.
    pub fn open(target: &Target, wanted: Settings) -> Result<ScreenSource> {
        let settings = fitted(size(target)?, wanted);
        let shared = Arc::new(Shared::default());
        let control = match target {
            Target::Monitor(name) => start(monitor(name)?, shared.clone())?,
            Target::Window(id) => start(window(id)?, shared.clone())?,
        };
        Ok(ScreenSource {
            control: Some(control),
            shared,
            picture: Latest::default(),
            encoder: SoftEncoder::new(&settings)?,
            settings,
            keyframe: true,
            repeats: 0,
            due: now_us(),
            cost: Duration::ZERO,
        })
    }

    /// Puts the newest picture into `self.picture`. False when there is none within the limit.
    fn take(&mut self, limit: Duration) -> Result<bool> {
        let latest = self.shared.latest();
        let waiting = |latest: &mut Latest| !latest.fresh && !latest.closed;
        let waited = self.shared.arrived.wait_timeout_while(latest, limit, waiting);
        let (mut latest, _) = waited.unwrap_or_else(PoisonError::into_inner);
        if latest.closed {
            return Err("the window is closed".into());
        }
        if !latest.fresh {
            let ended = self.control.as_ref().is_none_or(CaptureControl::is_finished);
            return if ended { Err("Windows ended the capture".into()) } else { Ok(false) };
        }
        latest.fresh = false;
        std::mem::swap(&mut *latest, &mut self.picture);
        // Only the memory of the old picture goes back.
        (latest.fresh, latest.closed) = (false, false);
        Ok(true)
    }

    fn encode(&mut self, taken: i64) -> Result<Option<Encoded>> {
        let started = Instant::now();
        let size = (self.picture.size.0 as u32, self.picture.size.1 as u32);
        let settings = fitted(size, self.settings);
        if (settings.width, settings.height) != (self.settings.width, self.settings.height) {
            // The window has another shape now.
            self.encoder = SoftEncoder::new(&settings)?;
            self.settings = settings;
        }
        let Latest { data, stride, size: (width, height), .. } = &self.picture;
        let picture = Pixels { data, stride: *stride, width: *width, height: *height };
        let coded = self.encoder.encode(picture, self.keyframe, taken)?;
        self.keyframe &= coded.is_none();
        let spent = started.elapsed();
        self.cost = if self.cost.is_zero() { spent } else { (self.cost * 7 + spent) / 8 };
        Ok(coded)
    }
}

fn start<T>(item: T, shared: Arc<Shared>) -> Result<CaptureControl<Handler, String>>
where
    T: TryInto<GraphicsCaptureItemType> + Send + 'static,
{
    let settings = CaptureSettings::new(
        item,
        CursorCaptureSettings::Default,
        // Windows marks what is being captured with a coloured border. That is good to see for the one who shares.
        DrawBorderSettings::Default,
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        shared,
    );
    Handler::start_free_threaded(settings).map_err(text)
}

fn fitted(size: (u32, u32), settings: Settings) -> Settings {
    let (width, height) = fit(size, (settings.width, settings.height));
    Settings { width, height, ..settings }
}

impl Source for ScreenSource {
    fn next(&mut self, limit: Duration) -> Result<Option<Encoded>> {
        std::thread::sleep(Duration::from_micros((self.due - now_us()).max(0) as u64));
        let interval = 1_000_000 / i64::from(self.settings.fps);
        if self.take(limit)? {
            self.repeats = 0;
            // After a pause the rhythm starts again instead of catching up.
            self.due = (self.due + interval).max(now_us() - interval);
            return self.encode(self.picture.taken);
        }
        if self.picture.data.is_empty() || !(self.keyframe || self.repeats < SHARPEN) {
            return Ok(None);
        }
        self.repeats += 1;
        self.encode(now_us())
    }

    fn want_keyframe(&mut self) {
        self.keyframe = true;
    }

    fn change(&mut self, settings: Settings) -> Result<()> {
        self.settings = settings;
        self.settings = match self.picture.size {
            (0, _) | (_, 0) => settings,
            (width, height) => fitted((width as u32, height as u32), settings),
        };
        self.encoder = SoftEncoder::new(&self.settings)?;
        self.keyframe = true;
        self.cost = Duration::ZERO;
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
        "CPU (OpenH264)"
    }
}

impl Drop for ScreenSource {
    fn drop(&mut self) {
        if let Some(control) = self.control.take() {
            let _ = control.stop();
        }
    }
}
