//! Direct3D 11 and Media Foundation: scaling, colour conversion, H.264 in both directions. Media Foundation finds the
//! video engine of whatever GPU is there (NVIDIA, AMD, Intel), so nothing here knows one of them.
//!
//! Rules that keep it sound:
//! - COM objects are owned by the values of the `windows` crate, which count the references;
//! - every result is checked before what it returned is used;
//! - pointers handed to Windows point to locals that outlive the call.
#![allow(unsafe_code)]
use std::mem::ManuallyDrop;
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{E_FAIL, HMODULE, LUID, RECT};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
};
use windows::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{Error, GUID, Interface, Result as Win, w};

use crate::software::Pixels;
use crate::stamp;
use crate::video::{Encoded, Result, Settings};

/// Pictures between conversion and encoder.
const RING: usize = 4;
/// A video engine that needs longer for one picture is stuck, or wants more pictures first.
const ENCODE_LIMIT: Duration = Duration::from_millis(100);

pub fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn nothing() -> Error {
    Error::new(E_FAIL, "Windows returned nothing")
}

/// COM for this thread. Never switched off again.
pub fn com() {
    // SAFETY: plain call. An answer that COM is already there in another mode is fine too.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
}

/// COM for this thread, Media Foundation for the program. Has to come before anything else of Media Foundation: the editions
/// of Windows with an N do not have it, so it is loaded only here (see wire-cli/build.rs), and calling it would end the program.
pub fn start() -> Win<()> {
    static STARTED: OnceLock<Win<()>> = OnceLock::new();
    com();
    let begin = || {
        for library in [w!("mfplat.dll"), w!("mf.dll"), w!("mfreadwrite.dll")] {
            // SAFETY: a constant name, looked for in Windows' own folder only.
            unsafe { LoadLibraryExW(library, None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
                .map_err(|error| Error::new(error.code(), "this edition of Windows has no Media Feature Pack"))?;
        }
        // SAFETY: plain call.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }
    };
    STARTED.get_or_init(begin).clone()
}

#[derive(Clone)]
pub struct Gpu {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
}

impl Gpu {
    /// The GPU, or Windows' own replacement for one, which can copy pictures but not convert or encode them.
    pub fn open() -> Result<Gpu> {
        com();
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;
        let create = |kind, flags| {
            let (mut device, mut context) = (None, None);
            // SAFETY: both pointers are to locals.
            unsafe {
                D3D11CreateDevice(
                    None,
                    kind,
                    HMODULE::default(),
                    flags,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )?;
            }
            Ok::<_, Error>((device.ok_or_else(nothing)?, context.ok_or_else(nothing)?))
        };
        let (device, context) = create(D3D_DRIVER_TYPE_HARDWARE, flags | D3D11_CREATE_DEVICE_VIDEO_SUPPORT)
            .or_else(|_| create(D3D_DRIVER_TYPE_HARDWARE, flags))
            .or_else(|_| create(D3D_DRIVER_TYPE_WARP, flags))
            .map_err(text)?;
        // SAFETY: plain calls. Media Foundation uses the device from threads of its own.
        unsafe {
            let shared: ID3D11Multithread = context.cast().map_err(text)?;
            let _ = shared.SetMultithreadProtected(true);
            // A game must not push the few small jobs of a share to the end of the queue.
            if let Ok(device) = device.cast::<IDXGIDevice>() {
                let _ = device.SetGPUThreadPriority(7);
            }
        }
        Ok(Gpu { device, context })
    }

    fn adapter(&self) -> Win<LUID> {
        // SAFETY: plain calls.
        unsafe { Ok(self.device.cast::<IDXGIDevice>()?.GetAdapter()?.GetDesc()?.AdapterLuid) }
    }

    /// Gives the device to something in Media Foundation.
    fn manager(&self) -> Win<IMFDXGIDeviceManager> {
        let (mut token, mut manager) = (0, None);
        // SAFETY: both pointers are to locals.
        unsafe {
            MFCreateDXGIDeviceManager(&mut token, &mut manager)?;
            let manager = manager.ok_or_else(nothing)?;
            manager.ResetDevice(&self.device, token)?;
            Ok(manager)
        }
    }

    fn texture(&self, size: (u32, u32), format: DXGI_FORMAT, bind: i32, usage: D3D11_USAGE) -> Win<ID3D11Texture2D> {
        let reading = if usage == D3D11_USAGE_STAGING { D3D11_CPU_ACCESS_READ.0 } else { 0 };
        let description = D3D11_TEXTURE2D_DESC {
            Width: size.0,
            Height: size.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: format,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: usage,
            BindFlags: bind as u32,
            CPUAccessFlags: reading as u32,
            MiscFlags: 0,
        };
        let mut texture = None;
        // SAFETY: both pointers are to locals.
        unsafe { self.device.CreateTexture2D(&description, None, Some(&mut texture))? };
        texture.ok_or_else(nothing)
    }

    /// Room for a picture with 4 bytes per pixel.
    pub fn picture(&self, size: (u32, u32)) -> Result<Picture> {
        let bind = D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0;
        let texture = self.texture(size, DXGI_FORMAT_B8G8R8A8_UNORM, bind, D3D11_USAGE_DEFAULT).map_err(text)?;
        Ok(Picture { texture, index: 0, size, yuv: false, _used: None })
    }

    /// Copies the top left part, as much as fits into `to`.
    pub fn copy(&self, from: &ID3D11Texture2D, to: &Picture) {
        self.copy_rows(from, 0, &to.texture, to.size);
    }

    /// Copies a part that begins at row `top`.
    pub fn copy_rows(&self, from: &ID3D11Texture2D, top: u32, to: &ID3D11Texture2D, size: (u32, u32)) {
        let part = D3D11_BOX { left: 0, top, front: 0, right: size.0, bottom: top + size.1, back: 1 };
        // SAFETY: the box is a local; Direct3D ignores what is outside of a texture.
        unsafe { self.context.CopySubresourceRegion(to, 0, 0, 0, 0, from, 0, Some(&part)) }
    }

    /// Puts pixels into a picture of the same size.
    pub fn fill(&self, picture: &Picture, pixels: Pixels<'_>) -> Result<()> {
        let fits = (pixels.width as u32, pixels.height as u32) == picture.size
            && !picture.yuv
            && pixels.stride >= pixels.width * 4
            && pixels.data.len() >= pixels.stride * pixels.height;
        if !fits {
            return Err("the picture is incomplete".into());
        }
        // SAFETY: checked above that every row Direct3D reads is inside the slice.
        unsafe {
            self.context.UpdateSubresource(
                &picture.texture,
                0,
                None,
                pixels.data.as_ptr().cast(),
                pixels.stride as u32,
                0,
            );
        }
        Ok(())
    }

    /// Hands the pixels of a picture to `use_them`. Waits for the GPU.
    pub fn read<T>(&self, picture: &Picture, use_them: impl FnOnce(Pixels<'_>) -> T) -> Result<T> {
        let copy = self.texture(picture.size, DXGI_FORMAT_B8G8R8A8_UNORM, 0, D3D11_USAGE_STAGING).map_err(text)?;
        let (width, height) = (picture.size.0 as usize, picture.size.1 as usize);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        if picture.yuv {
            return Err("only for pictures with 4 bytes per pixel".into());
        }
        // SAFETY: a mapped texture has RowPitch bytes in each of its rows until Unmap, and the slice ends before.
        unsafe {
            self.context.CopyResource(&copy, &picture.texture);
            self.context.Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).map_err(text)?;
            let stride = mapped.RowPitch as usize;
            let data = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), stride * height);
            let result = use_them(Pixels { data, stride, width, height });
            self.context.Unmap(&copy, 0);
            Ok(result)
        }
    }
}

impl Gpu {
    /// Reads the stamp of a decoded picture. For measuring.
    pub fn stamp(&self, picture: &Picture) -> Result<Option<u32>> {
        // NV12 has to be copied as a whole.
        let copy = self.texture(whole(&picture.texture), DXGI_FORMAT_NV12, 0, D3D11_USAGE_STAGING).map_err(text)?;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: as in `read`; the brightness comes first and has more rows than are used.
        unsafe {
            self.context.CopySubresourceRegion(&copy, 0, 0, 0, 0, &picture.texture, picture.index, None);
            self.context.Map(&copy, 0, D3D11_MAP_READ, 0, Some(&mut mapped)).map_err(text)?;
            let stride = mapped.RowPitch as usize;
            let rows = std::slice::from_raw_parts(mapped.pData.cast::<u8>(), stride * stamp::ROWS);
            let value = stamp::read(rows, stride, picture.size.0 as usize);
            self.context.Unmap(&copy, 0);
            Ok(value)
        }
    }
}

/// A picture inside the GPU.
pub struct Picture {
    pub texture: ID3D11Texture2D,
    /// Decoders keep their pictures in one texture with many layers.
    index: u32,
    pub size: (u32, u32),
    yuv: bool,
    /// While this exists the decoder does not write into the texture again.
    _used: Option<Rc<()>>,
}

/// The size with the invisible rows that fill the last blocks.
fn whole(texture: &ID3D11Texture2D) -> (u32, u32) {
    let mut description = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: the pointer is to a local.
    unsafe { texture.GetDesc(&mut description) };
    (description.Width, description.Height)
}

/// Scales pictures and converts their colours.
pub struct Converter {
    device: ID3D11VideoDevice,
    context: ID3D11VideoContext1,
    kinds: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    pub from: (u32, u32),
    pub to: (u32, u32),
}

impl Converter {
    pub fn new(gpu: &Gpu, from: (u32, u32), to: (u32, u32)) -> Result<Converter> {
        let rate = DXGI_RATIONAL { Numerator: 60, Denominator: 1 };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: from.0,
            InputHeight: from.1,
            OutputFrameRate: rate,
            OutputWidth: to.0,
            OutputHeight: to.1,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_SPEED,
        };
        let create = || -> Win<Converter> {
            // SAFETY: the description is a local.
            unsafe {
                let device: ID3D11VideoDevice = gpu.device.cast()?;
                let context: ID3D11VideoContext1 = gpu.context.cast()?;
                let kinds = device.CreateVideoProcessorEnumerator(&content)?;
                let processor = device.CreateVideoProcessor(&kinds, 0)?;
                // Drivers would otherwise "improve" the picture, which costs time and changes it.
                context.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
                context.VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
                Ok(Converter { device, context, kinds, processor, from, to })
            }
        };
        create().map_err(|error| format!("the GPU cannot convert pictures: {error}"))
    }

    /// Draws `from` into the middle of `to`, as large as fits. The rest is black.
    pub fn run(&self, from: &Picture, to: &Picture) -> Result<()> {
        self.draw(from, &to.texture, to.yuv).map_err(text)
    }

    fn draw(&self, from: &Picture, to: &ID3D11Texture2D, yuv: bool) -> Win<()> {
        let input = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: from.index },
            },
        };
        let output = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 { Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 } },
        };
        let colours = |yuv| {
            if yuv { DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709 } else { DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709 }
        };
        let whole = RECT { left: 0, top: 0, right: from.size.0 as i32, bottom: from.size.1 as i32 };
        let place = middle(from.size, self.to);
        let (mut read, mut write) = (None, None);
        // SAFETY: all pointers are to locals. The view inside the stream description is released by hand below,
        // because the structure of the C interface does not do it.
        unsafe {
            self.device.CreateVideoProcessorInputView(&from.texture, &self.kinds, &input, Some(&mut read))?;
            self.device.CreateVideoProcessorOutputView(to, &self.kinds, &output, Some(&mut write))?;
            let write = write.ok_or_else(nothing)?;
            self.context.VideoProcessorSetStreamColorSpace1(&self.processor, 0, colours(from.yuv));
            self.context.VideoProcessorSetOutputColorSpace1(&self.processor, colours(yuv));
            self.context.VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&whole));
            self.context.VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(&place));
            let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(read),
                ..Default::default()
            }];
            let done = self.context.VideoProcessorBlt(&self.processor, &write, 0, &streams);
            ManuallyDrop::drop(&mut streams[0].pInputSurface);
            done
        }
    }

    /// Draws into the picture a window shows next.
    pub fn to_window(&self, from: &Picture, window: &ID3D11Texture2D) -> Result<()> {
        self.draw(from, window, false).map_err(text)
    }
}

/// Where a picture goes in a larger or smaller one of another shape.
pub fn middle(from: (u32, u32), to: (u32, u32)) -> RECT {
    let scale = (f64::from(to.0) / f64::from(from.0)).min(f64::from(to.1) / f64::from(from.1));
    let side = |from: u32, to: u32| {
        let length = ((f64::from(from) * scale).round() as i32).clamp(1, to as i32);
        let start = (to as i32 - length) / 2;
        (start, start + length)
    };
    let ((left, right), (top, bottom)) = (side(from.0, to.0), side(from.1, to.1));
    RECT { left, top, right, bottom }
}

pub(super) fn pair(high: u32, low: u32) -> u64 {
    u64::from(high) << 32 | u64::from(low)
}

pub(super) fn kind(subtype: &GUID) -> Win<IMFMediaType> {
    // SAFETY: plain calls with pointers to constants and locals.
    unsafe {
        let kind = MFCreateMediaType()?;
        kind.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        kind.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        kind.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        Ok(kind)
    }
}

/// Converts pictures of one size and encodes them with the video engine.
pub struct Encoder {
    converter: Converter,
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    codec: ICodecAPI,
    ring: Vec<Picture>,
    next: usize,
    /// How many pictures the engine has asked for, and how many it has finished.
    wanted: u32,
    finished: u32,
    settings: Settings,
}

impl Encoder {
    /// `from` is the size of the original.
    pub fn new(gpu: &Gpu, from: (u32, u32), settings: &Settings) -> Result<Encoder> {
        start().map_err(text)?;
        let converter = Converter::new(gpu, from, (settings.width, settings.height))?;
        let bind = D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_VIDEO_ENCODER.0;
        let ring = (0..RING).map(|_| {
            let size = (settings.width, settings.height);
            let texture = gpu.texture(size, DXGI_FORMAT_NV12, bind, D3D11_USAGE_DEFAULT).map_err(text)?;
            Ok(Picture { texture, index: 0, size, yuv: true, _used: None })
        });
        let ring = ring.collect::<Result<Vec<Picture>>>()?;
        let mut problem = "this GPU has no H.264 encoder".to_owned();
        for engine in engines(gpu).map_err(text)? {
            match prepare(gpu, &engine, settings) {
                Ok((transform, events, codec)) => {
                    let settings = *settings;
                    return Ok(Encoder {
                        converter,
                        transform,
                        events,
                        codec,
                        ring,
                        next: 0,
                        wanted: 0,
                        finished: 0,
                        settings,
                    });
                }
                Err(error) => problem = format!("the video engine does not start: {error}"),
            }
        }
        Err(problem)
    }

    pub fn from(&self) -> (u32, u32) {
        self.converter.from
    }

    /// Another bitrate without starting again. False when the engine cannot do that.
    pub fn bitrate(&mut self, bitrate: u32) -> bool {
        self.settings.bitrate = bitrate;
        set_bitrate(&self.codec, bitrate).is_ok()
    }

    /// Waits until the engine has finished. `None` when it wants more pictures first.
    pub fn encode(&mut self, picture: &Picture, keyframe: bool, taken: i64) -> Result<Option<Encoded>> {
        let input = &self.ring[self.next];
        self.next = (self.next + 1) % RING;
        self.converter.run(picture, input)?;
        let sample = sample_of(&input.texture, taken, self.settings.fps).map_err(text)?;
        if keyframe {
            set(&self.codec, &CODECAPI_AVEncVideoForceKeyFrame, 1_u32).map_err(text)?;
        }
        let end = Instant::now() + ENCODE_LIMIT;
        while self.wanted == 0 {
            if !self.wait(end)? {
                return Err("the video engine is stuck".into());
            }
        }
        self.wanted -= 1;
        // SAFETY: plain call.
        unsafe { self.transform.ProcessInput(0, &sample, 0) }.map_err(text)?;
        while self.finished == 0 {
            if !self.wait(end)? {
                return Ok(None);
            }
        }
        self.finished -= 1;
        self.take().map_err(text)
    }

    /// Handles what the engine says next. False when the time is up first.
    fn wait(&mut self, end: Instant) -> Result<bool> {
        loop {
            // SAFETY: plain calls.
            match unsafe { self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT).and_then(|event| event.GetType()) } {
                Ok(kind) if kind == METransformNeedInput.0 as u32 => self.wanted += 1,
                Ok(kind) if kind == METransformHaveOutput.0 as u32 => self.finished += 1,
                Ok(kind) if kind == MEError.0 as u32 => return Err("the video engine failed".into()),
                Ok(_) => {}
                Err(error) if error.code() == MF_E_NO_EVENTS_AVAILABLE => {
                    if Instant::now() >= end {
                        return Ok(false);
                    }
                    std::thread::sleep(Duration::from_micros(200));
                    continue;
                }
                Err(error) => return Err(text(error)),
            }
            return Ok(true);
        }
    }

    fn take(&mut self) -> Win<Option<Encoded>> {
        let Some(sample) = output(&self.transform)? else { return Ok(None) };
        let mut data = bytes(&sample)?;
        let keyframe = has_unit(&data, 5);
        if keyframe && !has_unit(&data, 7) {
            // Some engines give the parameter sets only once, apart from the pictures.
            // SAFETY: the length asked for first is the length of the buffer.
            unsafe {
                let kind = self.transform.GetOutputCurrentType(0)?;
                let mut sets = vec![0; kind.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)? as usize];
                kind.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut sets, None)?;
                sets.append(&mut data);
                data = sets;
            }
        }
        // SAFETY: plain call.
        let taken = unsafe { sample.GetSampleTime()? } / 10;
        Ok(Some(Encoded { data, keyframe, taken }))
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: plain calls. Without Shutdown an engine in use by nobody would keep a session.
        unsafe {
            let _ = self.transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            if let Ok(object) = self.transform.cast::<IMFShutdown>() {
                let _ = object.Shutdown();
            }
        }
    }
}

/// Whether there is a NAL unit of this kind.
fn has_unit(data: &[u8], kind: u8) -> bool {
    data.windows(4).any(|bytes| bytes[..3] == [0, 0, 1] && bytes[3] & 0x1f == kind)
}

/// The H.264 encoders in hardware, first those of the GPU that has the pictures.
fn engines(gpu: &Gpu) -> Win<Vec<IMFActivate>> {
    let wanted = MFT_REGISTER_TYPE_INFO { guidMajorType: MFMediaType_Video, guidSubtype: MFVideoFormat_H264 };
    let flags = MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER;
    let (mut attributes, mut list, mut count) = (None, std::ptr::null_mut(), 0);
    let LUID { LowPart, HighPart } = gpu.adapter()?;
    let adapter = [LowPart.to_ne_bytes(), HighPart.to_ne_bytes()].concat();
    // SAFETY: Windows returns an array of `count` objects, each of which is taken over once, and its memory is freed.
    unsafe {
        MFCreateAttributes(&mut attributes, 1)?;
        let attributes = attributes.ok_or_else(nothing)?;
        attributes.SetBlob(&MFT_ENUM_ADAPTER_LUID, &adapter)?;
        MFTEnum2(MFT_CATEGORY_VIDEO_ENCODER, flags, None, Some(&wanted), &attributes, &mut list, &mut count)?;
        let engines = (0..count as usize).filter_map(|index| list.add(index).read()).collect();
        CoTaskMemFree(Some(list.cast()));
        Ok(engines)
    }
}

fn set(codec: &ICodecAPI, what: &GUID, value: impl Into<VARIANT>) -> Win<()> {
    let value = value.into();
    // SAFETY: both pointers are to locals or constants.
    unsafe { codec.SetValue(what, &value) }
}

fn set_bitrate(codec: &ICodecAPI, bitrate: u32) -> Win<()> {
    // In bytes: 50 ms. This limits keyframes. With 400 ms one took as long as nine pictures, and everything behind it came late.
    let _ = set(codec, &CODECAPI_AVEncCommonBufferSize, bitrate / 160);
    let _ = set(codec, &CODECAPI_AVEncCommonMaxBitRate, bitrate);
    set(codec, &CODECAPI_AVEncCommonMeanBitRate, bitrate)
}

fn prepare(
    gpu: &Gpu,
    engine: &IMFActivate,
    settings: &Settings,
) -> Win<(IMFTransform, IMFMediaEventGenerator, ICodecAPI)> {
    // SAFETY: plain calls; pointers are to constants and locals. The transform keeps its own reference to the manager.
    unsafe {
        let transform: IMFTransform = engine.ActivateObject()?;
        let attributes = transform.GetAttributes()?;
        attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)?;
        let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);
        transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, gpu.manager()?.as_raw() as usize)?;
        let codec: ICodecAPI = transform.cast()?;
        // Not every engine knows every setting, and none of these is worth giving up for.
        let _ = set(&codec, &CODECAPI_AVEncCommonRateControlMode, eAVEncCommonRateControlMode_CBR.0 as u32);
        let _ = set(&codec, &CODECAPI_AVLowLatencyMode, true);
        let _ = set(&codec, &CODECAPI_AVEncMPVDefaultBPictureCount, 0_u32);
        // Keyframes only on request.
        let _ = set(&codec, &CODECAPI_AVEncMPVGOPSize, u32::MAX);
        let _ = set_bitrate(&codec, settings.bitrate);
        let profile = if settings.high_profile { eAVEncH264VProfile_High } else { eAVEncH264VProfile_ConstrainedBase };
        let describe = |subtype: &GUID| -> Win<IMFMediaType> {
            let kind = kind(subtype)?;
            kind.SetUINT64(&MF_MT_FRAME_SIZE, pair(settings.width, settings.height))?;
            kind.SetUINT64(&MF_MT_FRAME_RATE, pair(settings.fps, 1))?;
            kind.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
            kind.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
            kind.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
            kind.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
            kind.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
            Ok(kind)
        };
        let coded = describe(&MFVideoFormat_H264)?;
        coded.SetUINT32(&MF_MT_AVG_BITRATE, settings.bitrate)?;
        coded.SetUINT32(&MF_MT_MPEG2_PROFILE, profile.0 as u32)?;
        transform.SetOutputType(0, &coded, 0)?;
        transform.SetInputType(0, &describe(&MFVideoFormat_NV12)?, 0)?;
        transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
        transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        let events = transform.cast()?;
        Ok((transform, events, codec))
    }
}

fn sample_of(texture: &ID3D11Texture2D, taken: i64, fps: u32) -> Win<IMFSample> {
    // SAFETY: plain calls.
    unsafe {
        let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)?;
        buffer.SetCurrentLength(buffer.cast::<IMF2DBuffer>()?.GetContiguousLength()?)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(taken * 10)?;
        sample.SetSampleDuration(10_000_000 / i64::from(fps.max(1)))?;
        Ok(sample)
    }
}

/// The next finished sample. `None` when there is none, or when the format has changed.
fn output(transform: &IMFTransform) -> Win<Option<IMFSample>> {
    // SAFETY: the structure of the C interface owns two references which are released by hand on every path.
    unsafe {
        let info = transform.GetOutputStreamInfo(0)?;
        let provides =
            info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
        let own = if provides == 0 {
            let sample = MFCreateSample()?;
            sample.AddBuffer(&MFCreateMemoryBuffer(info.cbSize)?)?;
            Some(sample)
        } else {
            None
        };
        let mut result = [MFT_OUTPUT_DATA_BUFFER { pSample: ManuallyDrop::new(own), ..Default::default() }];
        let mut status = 0;
        let code = transform.ProcessOutput(0, &mut result, &mut status);
        let sample = ManuallyDrop::take(&mut result[0].pSample);
        ManuallyDrop::drop(&mut result[0].pEvents);
        match code {
            Ok(()) => Ok(sample),
            Err(error) if error.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
            Err(error) => Err(error),
        }
    }
}

fn bytes(sample: &IMFSample) -> Win<Vec<u8>> {
    let (mut start, mut length) = (std::ptr::null_mut(), 0);
    // SAFETY: a locked buffer has `length` bytes until Unlock; they are copied before.
    unsafe {
        let buffer = sample.ConvertToContiguousBuffer()?;
        buffer.Lock(&mut start, None, Some(&mut length))?;
        let data = std::slice::from_raw_parts(start, length as usize).to_vec();
        buffer.Unlock()?;
        Ok(data)
    }
}

/// Decodes with the video engine, through the decoder that comes with Windows.
pub struct Decoder {
    gpu: Gpu,
    transform: IMFTransform,
    /// Copies of decoded pictures. Windows' decoder has about six of its own, and waits forever inside of a call when
    /// all of them are held by a viewer. So it gets them back at once.
    copies: Vec<(ID3D11Texture2D, Rc<()>)>,
    size: (u32, u32),
    clock: i64,
}

impl Decoder {
    pub fn new(gpu: &Gpu) -> Result<Decoder> {
        start().map_err(text)?;
        let create = || -> Win<IMFTransform> {
            // SAFETY: plain calls; pointers are to constants and locals.
            unsafe {
                let transform: IMFTransform = CoCreateInstance(&CLSID_MSH264DecoderMFT, None, CLSCTX_INPROC_SERVER)?;
                let attributes = transform.GetAttributes()?;
                if attributes.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) == 0 {
                    return Err(Error::new(E_FAIL, "this Windows decodes without the GPU"));
                }
                attributes.SetUINT32(&MF_LOW_LATENCY, 1)?;
                if let Ok(codec) = transform.cast::<ICodecAPI>() {
                    let _ = set(&codec, &CODECAPI_AVLowLatencyMode, true);
                }
                transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, gpu.manager()?.as_raw() as usize)?;
                transform.SetInputType(0, &kind(&MFVideoFormat_H264)?, 0)?;
                choose_nv12(&transform)?;
                transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
                transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
                Ok(transform)
            }
        };
        // A GPU that cannot convert pictures could not show them either.
        Converter::new(gpu, (1920, 1080), (1920, 1080))?;
        let transform = create().map_err(|error| format!("no decoder in hardware: {error}"))?;
        Ok(Decoder { gpu: gpu.clone(), transform, copies: Vec::new(), size: (0, 0), clock: 0 })
    }

    /// Decodes one picture. `None` when the decoder needs more data first.
    pub fn decode(&mut self, data: &[u8]) -> Result<Option<Picture>> {
        self.feed(data).and_then(|()| self.take()).map_err(text)
    }

    fn feed(&mut self, data: &[u8]) -> Win<()> {
        let length = u32::try_from(data.len()).map_err(|_| nothing())?;
        let mut start = std::ptr::null_mut();
        // SAFETY: the buffer was made with room for `length` bytes.
        unsafe {
            let buffer = MFCreateMemoryBuffer(length)?;
            buffer.Lock(&mut start, None, None)?;
            std::ptr::copy_nonoverlapping(data.as_ptr(), start, data.len());
            buffer.Unlock()?;
            buffer.SetCurrentLength(length)?;
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            // Only the order counts here.
            self.clock += 10_000;
            sample.SetSampleTime(self.clock)?;
            self.transform.ProcessInput(0, &sample, 0)
        }
    }

    fn take(&mut self) -> Win<Option<Picture>> {
        let mut newest = None;
        loop {
            let sample = match output(&self.transform) {
                Ok(Some(sample)) => sample,
                Ok(None) => return Ok(newest),
                Err(error) if error.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.size = choose_nv12(&self.transform)?;
                    continue;
                }
                Err(error) => return Err(error),
            };
            let mut texture: Option<ID3D11Texture2D> = None;
            // SAFETY: GetResource writes one owned reference of the type asked for.
            let index = unsafe {
                let buffer: IMFDXGIBuffer = sample.GetBufferByIndex(0)?.cast()?;
                buffer.GetResource(&ID3D11Texture2D::IID, (&raw mut texture).cast())?;
                buffer.GetSubresourceIndex()?
            };
            let texture = texture.ok_or_else(nothing)?;
            newest = Some(self.copy(&texture, index)?);
        }
    }
}

impl Decoder {
    fn copy(&mut self, from: &ID3D11Texture2D, index: u32) -> Win<Picture> {
        let whole = whole(from);
        self.copies.retain(|(texture, _)| self::whole(texture) == whole);
        let free = self.copies.iter().position(|(_, used)| Rc::strong_count(used) == 1);
        let free = match free {
            Some(free) => free,
            None => {
                let bind = D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0;
                let texture = self.gpu.texture(whole, DXGI_FORMAT_NV12, bind, D3D11_USAGE_DEFAULT)?;
                self.copies.push((texture, Rc::new(())));
                self.copies.len() - 1
            }
        };
        let (texture, used) = self.copies[free].clone();
        // SAFETY: both textures have the same size and format.
        unsafe { self.gpu.context.CopySubresourceRegion(&texture, 0, 0, 0, 0, from, index, None) };
        Ok(Picture { texture, index: 0, size: self.size, yuv: true, _used: Some(used) })
    }
}

/// Picks NV12 and returns the size of the visible part.
fn choose_nv12(transform: &IMFTransform) -> Win<(u32, u32)> {
    // SAFETY: plain calls. MFVideoArea is plain data and the buffer has its size.
    unsafe {
        let mut index = 0;
        let kind = loop {
            let kind = transform.GetOutputAvailableType(0, index)?;
            if kind.GetGUID(&MF_MT_SUBTYPE)? == MFVideoFormat_NV12 {
                break kind;
            }
            index += 1;
        };
        transform.SetOutputType(0, &kind, 0)?;
        let mut area = [0; size_of::<MFVideoArea>()];
        if kind.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut area, None).is_ok() {
            let area = area.as_ptr().cast::<MFVideoArea>().read_unaligned();
            return Ok((area.Area.cx as u32, area.Area.cy as u32));
        }
        let size = kind.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
        Ok(((size >> 32) as u32, size as u32))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::software::{SoftDecoder, SoftEncoder};
    use crate::synthetic::Scenery;

    const SIZE: (usize, usize) = (1920, 1080);
    const COLOURS: [[u8; 4]; 4] = [[200, 40, 30, 0], [30, 200, 60, 0], [40, 60, 220, 0], [235, 235, 235, 0]];

    fn picture(value: u32) -> Vec<u8> {
        let mut pixels: Vec<u8> = (0..SIZE.0 * SIZE.1).flat_map(|i| COLOURS[i % SIZE.0 * 4 / SIZE.0]).collect();
        stamp::draw(&mut pixels, SIZE.0 * 4, value);
        pixels
    }

    fn pixels(data: &[u8]) -> Pixels<'_> {
        Pixels { data, stride: SIZE.0 * 4, width: SIZE.0, height: SIZE.1 }
    }

    fn check(pixels: Pixels<'_>, stamp: u32) {
        let green: Vec<u8> = pixels.data.iter().skip(1).step_by(4).copied().collect();
        assert_eq!(stamp::read(&green, pixels.stride / 4, pixels.width), Some(stamp));
        for (column, wanted) in COLOURS.iter().enumerate() {
            let at = pixels.height / 2 * pixels.stride + pixels.width * (2 * column + 1) / 8 * 4;
            let found = &pixels.data[at..at + 3];
            assert!(found.iter().zip(wanted).all(|(a, b)| a.abs_diff(*b) <= 6), "{found:?} instead of {wanted:?}");
        }
    }

    fn settings(width: u32, height: u32) -> Settings {
        Settings { width, height, fps: 60, bitrate: 8_000_000, high_profile: true }
    }

    /// A computer without a video engine has nothing to test here.
    fn gpu() -> Option<Gpu> {
        let gpu = Gpu::open().and_then(|gpu| {
            Encoder::new(&gpu, (1920, 1080), &settings(1920, 1080))?;
            Ok(gpu)
        });
        gpu.map_err(|problem| eprintln!("skipped: {problem}")).ok()
    }

    #[test]
    fn the_engine_encodes_one_picture_at_a_time_with_keyframes_only_on_request() {
        let Some(gpu) = gpu() else { return };
        let original = gpu.picture((1920, 1080)).unwrap();
        for (width, height) in [(1920, 1080), (1280, 720)] {
            let mut encoder = Encoder::new(&gpu, original.size, &settings(width, height)).unwrap();
            let mut decoder = SoftDecoder::new().unwrap();
            for number in 0..200 {
                gpu.fill(&original, pixels(&picture(number))).unwrap();
                if number == 50 {
                    assert!(encoder.bitrate(3_000_000));
                }
                let taken = 1_000_000 + i64::from(number) * 16_667;
                let coded = encoder.encode(&original, number == 100, taken).unwrap().expect("one in, one out");
                assert_eq!((coded.keyframe, coded.taken), (number % 100 == 0, taken), "picture {number}");
                let decoded = decoder.decode(&coded.data, None).unwrap().expect("no delay in the stream");
                assert_eq!((decoded.width, decoded.height), (width as usize, height as usize));
                let stride = decoded.width * 4;
                check(Pixels { data: &decoded.data, stride, width: decoded.width, height: decoded.height }, number);
            }
        }
    }

    /// A large keyframe holds up everything behind it.
    #[test]
    fn a_keyframe_is_not_larger_than_a_few_pictures() {
        let Some(gpu) = gpu() else { return };
        let original = gpu.picture((1920, 1080)).unwrap();
        let scenery = Scenery::new(1920, 1080);
        let settings = Settings { bitrate: 20_000_000, ..settings(1920, 1080) };
        let mut encoder = Encoder::new(&gpu, original.size, &settings).unwrap();
        let mut sizes = Vec::new();
        for number in 0..240 {
            gpu.fill(&original, pixels(scenery.at(number * 6))).unwrap();
            let coded = encoder.encode(&original, number % 60 == 0, number as i64 * 16_667).unwrap().unwrap();
            sizes.push(coded.data.len());
        }
        let usual = 20_000_000 / 8 / 60;
        let keyframes: Vec<usize> = sizes.iter().copied().step_by(60).collect();
        let all: usize = sizes.iter().sum();
        println!("keyframes {keyframes:?}, a picture's share is {usual}, all {} kbit/s", all * 8 / 4 / 1000);
        assert!(keyframes.iter().all(|size| *size < usual * 5), "{keyframes:?}");
    }

    #[test]
    fn the_engine_decodes_streams_of_other_encoders_without_delay() {
        let Some(gpu) = gpu() else { return };
        let mut decoder = Decoder::new(&gpu).unwrap();
        // The size changes in the middle, as when the quality adapts.
        for (width, height) in [(1920, 1080), (1280, 720)] {
            let mut encoder = SoftEncoder::new(&settings(width, height)).unwrap();
            let converter = Converter::new(&gpu, (width, height), (1920, 1080)).unwrap();
            let screen = gpu.picture((1920, 1080)).unwrap();
            let mut held = Vec::new();
            for number in 0..40 {
                let coded = encoder
                    .encode(pixels(&picture(number)), false, i64::from(number) * 16_667)
                    .unwrap()
                    .expect("not left out");
                let decoded = decoder.decode(&coded.data).unwrap().expect("one in, one out");
                assert_eq!(decoded.size, (width, height));
                converter.run(&decoded, &screen).unwrap();
                gpu.read(&screen, |pixels| check(pixels, number)).unwrap();
                held.push(decoded);
                // More than the decoder has itself.
                if held.len() > 20 {
                    held.remove(0);
                }
            }
        }
        assert!(decoder.decode(&[0, 0, 0, 1, 0x65, 1, 2, 3]).is_ok_and(|picture| picture.is_none()));
    }

    #[test]
    fn pictures_are_put_in_the_middle() {
        let place = middle((1920, 1200), (1920, 1080));
        assert_eq!((place.left, place.top, place.right, place.bottom), (96, 0, 1824, 1080));
    }
}
