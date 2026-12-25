//! A webcam as a source of pictures, through Media Foundation. It is on exactly as long as the value exists.
//!
//! Rules that keep it sound: as in `gpu`. The callback runs on threads of Windows and shares nothing but `Shared`.
#![allow(unsafe_code)]
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{E_ACCESSDENIED, E_FAIL};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::core::{Error, GUID, HRESULT, HSTRING, Interface, PWSTR, Ref, Result as Win, implement};

use super::gpu::{Gpu, Picture, kind, pair, start};
use super::share::Engine;
use crate::camera::{Mode, Rhythm, SILENCE, best, limited, summary};
use crate::desktop::Camera;
use crate::software::Pixels;
use crate::video::{Encoded, Result, Settings, Source, fit};

const STREAM: u32 = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;

fn words(error: Error) -> String {
    match error.code() {
        E_ACCESSDENIED => "Windows' privacy settings do not allow it (Settings, Privacy, Camera)".into(),
        MF_E_HW_MFT_FAILED_START_STREAMING | MF_E_VIDEO_RECORDING_DEVICE_PREEMPTED => {
            "the camera is in use by another program".into()
        }
        MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED => "the camera has been unplugged".into(),
        _ => format!("the camera does not work: {error}"),
    }
}

fn attributes(count: u32) -> Win<IMFAttributes> {
    let mut attributes = None;
    // SAFETY: the pointer is to a local.
    unsafe { MFCreateAttributes(&mut attributes, count)? };
    attributes.ok_or_else(|| Error::from(E_FAIL))
}

fn string(from: &IMFActivate, key: &GUID) -> Win<String> {
    let (mut value, mut length) = (PWSTR::null(), 0);
    // SAFETY: Windows makes a string that ends with a zero; it is copied and freed once.
    unsafe {
        from.GetAllocatedString(key, &mut value, &mut length)?;
        let copy = String::from_utf16_lossy(value.as_wide());
        CoTaskMemFree(Some(value.0.cast()));
        Ok(copy)
    }
}

/// The cameras of this computer. Does not switch them on.
pub fn list() -> Vec<Camera> {
    let find = || -> Win<Vec<Camera>> {
        start()?;
        let wanted = attributes(1)?;
        let (mut list, mut count) = (std::ptr::null_mut(), 0);
        // SAFETY: Windows returns an array of `count` objects, each of which is taken over once, and its memory is freed.
        let found: Vec<IMFActivate> = unsafe {
            wanted.SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID)?;
            MFEnumDeviceSources(&wanted, &mut list, &mut count)?;
            let found = (0..count as usize).filter_map(|index| list.add(index).read()).collect();
            CoTaskMemFree(Some(list.cast()));
            found
        };
        let camera = |device: &IMFActivate| {
            let id = string(device, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK).ok()?;
            let name = string(device, &MF_DEVSOURCE_ATTRIBUTE_FRIENDLY_NAME).unwrap_or_else(|_| "camera".into());
            Some(Camera { id, name })
        };
        Ok(found.iter().filter_map(camera).collect())
    };
    find().unwrap_or_else(|error| {
        crate::note(&format!("the cameras cannot be listed: {error}"));
        Vec::new()
    })
}

/// A picture as Windows gave it.
struct Raw {
    data: Vec<u8>,
    /// When it was taken, in microseconds, or 0.
    taken: i64,
}

#[derive(Default)]
struct Arrived {
    picture: Option<Raw>,
    /// Nothing is under way: Windows wants to be asked for the next one.
    idle: bool,
    /// Size or layout are different from now on.
    changed: bool,
    problem: Option<Error>,
}

#[derive(Default)]
struct Shared {
    arrived: Mutex<Arrived>,
    news: Condvar,
}

impl Shared {
    fn arrived(&self) -> MutexGuard<'_, Arrived> {
        self.arrived.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[implement(IMFSourceReaderCallback)]
struct Callback(Arc<Shared>);

fn unpack(sample: &IMFSample) -> Win<Raw> {
    let (mut start, mut length) = (std::ptr::null_mut(), 0);
    // SAFETY: a locked buffer has `length` bytes until Unlock.
    unsafe {
        // Counted by the same clock as ours, in units of 100 ns.
        let taken = sample.GetUINT64(&MFSampleExtension_DeviceTimestamp).unwrap_or(0) / 10;
        let buffer = sample.ConvertToContiguousBuffer()?;
        buffer.Lock(&mut start, None, Some(&mut length))?;
        let data = if start.is_null() { &[][..] } else { std::slice::from_raw_parts(start, length as usize) }.to_vec();
        buffer.Unlock()?;
        Ok(Raw { data, taken: taken as i64 })
    }
}

impl IMFSourceReaderCallback_Impl for Callback_Impl {
    fn OnReadSample(&self, status: HRESULT, _: u32, flags: u32, _: i64, sample: Ref<'_, IMFSample>) -> Win<()> {
        let is = |flag: MF_SOURCE_READER_FLAG| flags & flag.0 as u32 != 0;
        let picture = sample.as_ref().map(unpack).transpose();
        let mut arrived = self.0.arrived();
        arrived.idle = true;
        arrived.changed |= is(MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED);
        match (status.ok(), picture) {
            (Err(error), _) | (_, Err(error)) => arrived.problem = Some(error),
            _ if is(MF_SOURCE_READERF_ERROR) || is(MF_SOURCE_READERF_ENDOFSTREAM) => {
                arrived.problem = Some(MF_E_VIDEO_RECORDING_DEVICE_INVALIDATED.into());
            }
            // Without a picture it only says that time has passed.
            (Ok(()), Ok(picture)) => arrived.picture = picture.or(arrived.picture.take()),
        }
        drop(arrived);
        self.0.news.notify_one();
        Ok(())
    }

    fn OnFlush(&self, _: u32) -> Win<()> {
        Ok(())
    }

    fn OnEvent(&self, _: u32, _: Ref<'_, IMFMediaEvent>) -> Win<()> {
        Ok(())
    }
}

/// How the pixels lie in memory.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Layout {
    size: (u32, u32),
    /// Bytes from one row to the next. Negative when the lowest row comes first.
    stride: i32,
}

impl Layout {
    /// The rows from top to bottom. `turned` is memory for pictures that arrive upside down.
    fn pixels<'a>(&self, data: &'a [u8], turned: &'a mut Vec<u8>) -> Result<Pixels<'a>> {
        let (width, height) = (self.size.0 as usize, self.size.1 as usize);
        let stride = self.stride.unsigned_abs() as usize;
        // The last row may end without the bytes that fill it up.
        if height == 0 || stride < width * 4 || data.len() < stride * (height - 1) + width * 4 {
            return Err("the picture is incomplete".into());
        }
        if self.stride > 0 && data.len() >= stride * height {
            return Ok(Pixels { data, stride, width, height });
        }
        turned.clear();
        for row in 0..height {
            let row = if self.stride < 0 { height - 1 - row } else { row };
            turned.extend_from_slice(&data[row * stride..][..width * 4]);
        }
        Ok(Pixels { data: turned, stride: width * 4, width, height })
    }
}

/// The camera itself. Dropping it switches it off.
struct Input {
    source: IMFMediaSource,
    reader: IMFSourceReader,
    shared: Arc<Shared>,
    layout: Layout,
}

impl Drop for Input {
    fn drop(&mut self) {
        // SAFETY: plain call. After this the light is off, also when Windows is still working on a picture.
        let _ = unsafe { self.source.Shutdown() };
    }
}

fn halves(value: u64) -> (u32, u32) {
    ((value >> 32) as u32, value as u32)
}

/// Every way this camera can send pictures.
fn modes(reader: &IMFSourceReader) -> Vec<(IMFMediaType, Mode)> {
    let mode = |kind: &IMFMediaType| {
        // SAFETY: plain calls with pointers to constants.
        unsafe {
            let subtype = kind.GetGUID(&MF_MT_SUBTYPE)?;
            let (count, time) = halves(kind.GetUINT64(&MF_MT_FRAME_RATE)?);
            Ok::<_, Error>(Mode {
                size: halves(kind.GetUINT64(&MF_MT_FRAME_SIZE)?),
                fps: f64::from(count) / f64::from(time.max(1)),
                compressed: ![MFVideoFormat_NV12, MFVideoFormat_YUY2, MFVideoFormat_RGB32].contains(&subtype),
            })
        }
    };
    // SAFETY: plain call; behind the last one is an error.
    let kinds = (0..).map_while(|index| unsafe { reader.GetNativeMediaType(STREAM, index) }.ok());
    kinds.filter_map(|kind| mode(&kind).ok().map(|mode| (kind, mode))).collect()
}

impl Input {
    fn open(id: &str) -> Win<Input> {
        start()?;
        let shared = Arc::new(Shared::default());
        shared.arrived().idle = true;
        // SAFETY: plain calls with pointers to constants and locals.
        let mut input = unsafe {
            let device = attributes(2)?;
            device.SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID)?;
            device.SetString(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_SYMBOLIC_LINK, &HSTRING::from(id))?;
            let source = MFCreateDeviceSource(&device)?;
            let options = attributes(2)?;
            let callback: IMFSourceReaderCallback = Callback(shared.clone()).into();
            options.SetUnknown(&MF_SOURCE_READER_ASYNC_CALLBACK, &callback)?;
            // Windows decodes and converts the colours, whatever the camera sends.
            options.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)?;
            let reader = MFCreateSourceReaderFromMediaSource(&source, &options).inspect_err(|_| {
                let _ = source.Shutdown();
            })?;
            Input { source, reader, shared, layout: Layout { size: (0, 0), stride: 0 } }
        };
        input.choose()?;
        Ok(input)
    }

    fn choose(&mut self) -> Win<()> {
        let modes = modes(&self.reader);
        let all: Vec<Mode> = modes.iter().map(|(_, mode)| *mode).collect();
        let (native, mode) = &modes[best(&all).ok_or(MF_E_INVALIDMEDIATYPE)?];
        crate::note(&format!("camera mode: {mode:?}, one of {}: {}", all.len(), summary(&all)));
        // SAFETY: plain calls with pointers to constants.
        unsafe {
            self.reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false)?;
            self.reader.SetStreamSelection(STREAM, true)?;
            self.reader.cast::<IMFSourceReaderEx>()?.SetNativeMediaType(STREAM, native)?;
            let wanted = kind(&MFVideoFormat_RGB32)?;
            wanted.SetUINT64(&MF_MT_FRAME_SIZE, pair(mode.size.0, mode.size.1))?;
            self.reader.SetCurrentMediaType(STREAM, None, &wanted)?;
        }
        self.look_at_layout()
    }

    fn look_at_layout(&mut self) -> Win<()> {
        // SAFETY: plain calls with pointers to constants.
        unsafe {
            let kind = self.reader.GetCurrentMediaType(STREAM)?;
            let size = halves(kind.GetUINT64(&MF_MT_FRAME_SIZE)?);
            // The number is stored without its sign.
            let stride = match kind.GetUINT32(&MF_MT_DEFAULT_STRIDE) {
                Ok(stride) => stride as i32,
                Err(_) => MFGetStrideForBitmapInfoHeader(MFVideoFormat_RGB32.data1, size.0)?,
            };
            self.layout = Layout { size, stride };
        }
        Ok(())
    }

    /// The newest picture, `None` when there was none within the limit. Never waits for the camera itself.
    fn read(&mut self, limit: Duration) -> Win<Option<Raw>> {
        let end = Instant::now() + limit;
        loop {
            let mut arrived = self.shared.arrived();
            if let Some(problem) = arrived.problem.take() {
                return Err(problem);
            }
            let ask = std::mem::take(&mut arrived.idle);
            let changed = std::mem::take(&mut arrived.changed);
            let picture = arrived.picture.take();
            // Windows may call back before ReadSample returns.
            drop(arrived);
            if changed {
                self.look_at_layout()?;
            }
            if ask {
                // SAFETY: plain call; with a callback the results go there.
                unsafe { self.reader.ReadSample(STREAM, 0, None, None, None, None)? };
            }
            let left = end.saturating_duration_since(Instant::now());
            if picture.is_some() || left.is_zero() {
                return Ok(picture);
            }
            let quiet = |arrived: &mut Arrived| arrived.picture.is_none() && !arrived.idle && arrived.problem.is_none();
            drop(self.shared.news.wait_timeout_while(self.shared.arrived(), left, quiet));
        }
    }
}

pub struct CameraSource {
    input: Input,
    gpu: Gpu,
    engine: Engine,
    /// For the video engine.
    picture: Option<Picture>,
    turned: Vec<u8>,
    settings: Settings,
    keyframe: bool,
    /// Something has been encoded: the engine works.
    proven: bool,
    rhythm: Rhythm,
    last: Instant,
}

fn sized(size: (u32, u32), settings: Settings) -> Settings {
    let (width, height) = fit(size, (settings.width, settings.height));
    Settings { width, height, ..settings }
}

impl CameraSource {
    pub fn open(id: &str, wanted: Settings, software: bool) -> Result<CameraSource> {
        let gpu = Gpu::open()?;
        let input = Input::open(id).map_err(words)?;
        let settings = sized(input.layout.size, limited(wanted));
        Ok(CameraSource {
            engine: Engine::open(&gpu, input.layout.size, &settings, software)?,
            input,
            gpu,
            picture: None,
            turned: Vec::new(),
            settings,
            keyframe: true,
            proven: false,
            rhythm: Rhythm::default(),
            last: Instant::now(),
        })
    }

    fn encode(&mut self, data: &[u8], taken: i64) -> Result<Option<Encoded>> {
        let pixels = self.input.layout.pixels(data, &mut self.turned)?;
        if self.engine.software() {
            return self.engine.encode_here(pixels, self.keyframe, taken);
        }
        let picture = match &mut self.picture {
            Some(picture) => picture,
            None => self.picture.insert(self.gpu.picture(self.input.layout.size)?),
        };
        self.gpu.fill(picture, pixels)?;
        self.engine.encode(&self.gpu, picture, self.keyframe, taken)
    }

    fn begin_again(&mut self, software: bool) -> Result<()> {
        self.picture = None;
        self.keyframe = true;
        self.settings = sized(self.input.layout.size, self.settings);
        self.engine = Engine::open(&self.gpu, self.input.layout.size, &self.settings, software)?;
        Ok(())
    }
}

impl Source for CameraSource {
    fn next(&mut self, limit: Duration) -> Result<Option<Encoded>> {
        let end = Instant::now() + limit;
        loop {
            let size = self.input.layout.size;
            let Some(raw) = self.input.read(end.saturating_duration_since(Instant::now())).map_err(words)? else {
                if self.last.elapsed() > SILENCE {
                    return Err("the camera sends no pictures".into());
                }
                return Ok(None);
            };
            self.last = Instant::now();
            if size != self.input.layout.size {
                self.begin_again(self.engine.software())?;
            }
            let Some(taken) = self.rhythm.next(raw.taken, self.settings.fps) else { continue };
            let mut coded = self.encode(&raw.data, taken);
            if let Err(error) = &coded {
                if self.proven {
                    // Webcams send a broken picture now and then.
                    crate::note(&format!("left out a camera picture: {error}"));
                    return Ok(None);
                }
                if !self.engine.software() {
                    crate::note(&format!("camera without the video engine: {error}"));
                    self.begin_again(true)?;
                    coded = self.encode(&raw.data, taken);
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
        let settings = sized(self.input.layout.size, limited(settings));
        let only_bitrate = settings == Settings { bitrate: settings.bitrate, ..self.settings };
        self.settings = settings;
        if only_bitrate && self.engine.bitrate(settings.bitrate) {
            return Ok(());
        }
        self.begin_again(self.engine.software())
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

/// The video engine for encoding, by trying it.
pub fn engine() -> Result<String> {
    let settings = Settings { width: 640, height: 360, fps: 30, bitrate: 1_000_000, high_profile: false };
    super::gpu::Encoder::new(&Gpu::open()?, (640, 360), &settings).map(|_| "GPU (Media Foundation)".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_that_arrive_upside_down_are_turned() {
        // Two pixels per row, four bytes that fill it up.
        let data: Vec<u8> = (0..3_u8).flat_map(|row| [row; 12]).collect();
        let (mut turned, layout) = (Vec::new(), |stride| Layout { size: (2, 3), stride });
        let rows = |pixels: Pixels<'_>| {
            (0..pixels.height).map(|row| pixels.data[row * pixels.stride..][..8].to_vec()).collect::<Vec<_>>()
        };
        let upright = [[0; 8], [1; 8], [2; 8]];
        assert_eq!(rows(layout(12).pixels(&data, &mut turned).unwrap()), upright);
        assert_eq!(rows(layout(12).pixels(&data[..32], &mut turned).unwrap()), upright, "the last row is short");
        assert_eq!(rows(layout(-12).pixels(&data, &mut turned).unwrap()), [[2; 8], [1; 8], [0; 8]]);
        for (stride, length) in [(12, 31), (4, 36), (0, 36), (i32::MIN, 36)] {
            assert!(layout(stride).pixels(&data[..length], &mut turned).is_err(), "{stride} {length}");
        }
    }

    /// Not opened: that is only done when somebody is there and wants it.
    #[test]
    fn a_camera_that_does_not_exist_is_a_plain_error() {
        let settings = Settings { width: 1280, height: 720, fps: 30, bitrate: 1_000_000, high_profile: false };
        println!("{} cameras", list().len());
        assert!(CameraSource::open(r"\\?\usb#nothing", settings, true).is_err());
    }
}
