//! The only module with `unsafe`: FFmpeg's C API for GPU images, scaling and encoding.
//!
//! Rules that keep it sound:
//! - every FFmpeg object is owned by exactly one Rust value and freed in its `Drop`;
//! - return codes are checked before a pointer is used, and null pointers are errors;
//! - nothing here is `Send`: all objects stay on the thread that made them.
#![allow(unsafe_code)]
use std::ffi::{CStr, CString};
use std::os::fd::{BorrowedFd, RawFd};
use std::ptr;

use ffmpeg_sys_next as ff;

pub type Result<T> = std::result::Result<T, String>;

/// Pictures carry no useful time; the transport has its own clock.
const TIME_BASE: ff::AVRational = ff::AVRational { num: 1, den: 1000 };

fn check(what: &str, code: i32) -> Result<i32> {
    if code >= 0 {
        return Ok(code);
    }
    let mut text = [0; 128];
    // SAFETY: the buffer and its length match; FFmpeg always terminates the string.
    let text = unsafe {
        ff::av_strerror(code, text.as_mut_ptr(), text.len());
        CStr::from_ptr(text.as_ptr())
    };
    Err(format!("{what}: {}", text.to_string_lossy()))
}

fn c(text: &str) -> CString {
    CString::new(text).expect("no NUL in our own strings")
}

struct Buffer(*mut ff::AVBufferRef);

impl Buffer {
    fn share(&self) -> *mut ff::AVBufferRef {
        // SAFETY: self.0 is a live reference; the new one belongs to the caller.
        unsafe { ff::av_buffer_ref(self.0) }
    }
}

impl Drop for Buffer {
    fn drop(&mut self) {
        // SAFETY: we own this reference.
        unsafe { ff::av_buffer_unref(&mut self.0) }
    }
}

pub struct Frame(*mut ff::AVFrame);

impl Frame {
    fn new() -> Result<Frame> {
        // SAFETY: plain allocation, checked for null.
        let frame = unsafe { ff::av_frame_alloc() };
        if frame.is_null() { Err("out of memory".into()) } else { Ok(Frame(frame)) }
    }
}

impl Frame {
    pub fn size(&self) -> (u32, u32) {
        // SAFETY: we own the frame.
        unsafe { ((*self.0).width as u32, (*self.0).height as u32) }
    }

    /// Identifies the GPU memory. Pools use the same few images again and again.
    pub fn image_id(&self) -> usize {
        // SAFETY: we own the frame. VA-API frames keep the surface number in data[3]; it is not followed.
        unsafe { (*self.0).data[3] as usize }
    }

    fn input(&self) -> Input {
        // SAFETY: we own the frame.
        unsafe { Input { size: self.size(), space: (*self.0).colorspace, range: (*self.0).color_range } }
    }

    fn pool(&self) -> Result<Buffer> {
        // SAFETY: the reference is shared, not taken.
        unsafe {
            if (*self.0).hw_frames_ctx.is_null() {
                return Err("the picture is not on the GPU".into());
            }
            Ok(Buffer(ff::av_buffer_ref((*self.0).hw_frames_ctx)))
        }
    }

    /// False when parts of the picture were missing or refer to missing pictures.
    pub fn intact(&self) -> bool {
        // SAFETY: we own the frame.
        unsafe { (*self.0).decode_error_flags == 0 && (*self.0).flags & ff::AV_FRAME_FLAG_CORRUPT == 0 }
    }

    pub fn export(&self) -> Result<Exported> {
        let export = Frame::new()?;
        // SAFETY: the mapping holds its own reference to the picture and owns its file descriptors.
        unsafe {
            (*export.0).format = ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as i32;
            check("export picture", ff::av_hwframe_map(export.0, self.0, ff::AV_HWFRAME_MAP_READ as i32))?;
        }
        Ok(Exported { export })
    }

    /// Copies the top rows of the brightness plane to the CPU. Slow; only for measuring.
    pub fn brightness(&self, rows: usize) -> Result<(Vec<u8>, usize)> {
        let copy = Frame::new()?;
        // SAFETY: the copy is NV12 (the decoder's format), so data[0] holds height * linesize[0] bytes.
        unsafe {
            (*copy.0).format = ff::AVPixelFormat::AV_PIX_FMT_NV12 as i32;
            check("read picture", ff::av_hwframe_transfer_data(copy.0, self.0, 0))?;
            let stride = usize::try_from((*copy.0).linesize[0]).map_err(|_| "unexpected picture layout")?;
            let rows = rows.min((*copy.0).height as usize);
            Ok((std::slice::from_raw_parts((*copy.0).data[0], stride * rows).to_vec(), stride))
        }
    }
}

impl Drop for Frame {
    fn drop(&mut self) {
        // SAFETY: we own the frame.
        unsafe { ff::av_frame_free(&mut self.0) }
    }
}

pub struct Gpu(Buffer);

impl Gpu {
    pub fn open(node: &str) -> Result<Gpu> {
        let mut device = ptr::null_mut();
        let kind = ff::AVHWDeviceType::AV_HWDEVICE_TYPE_VAAPI;
        // SAFETY: the log level is a plain number inside FFmpeg.
        unsafe { ff::av_log_set_level(ff::AV_LOG_ERROR) };
        // SAFETY: `device` receives a new reference on success.
        let code = unsafe { ff::av_hwdevice_ctx_create(&mut device, kind, c(node).as_ptr(), ptr::null_mut(), 0) };
        check("open GPU", code)?;
        Ok(Gpu(Buffer(device)))
    }

    /// Images the compositor can draw into. `modifiers` are the layouts it accepts.
    pub fn images(&self, width: u32, height: u32, modifiers: &mut [u64], count: usize) -> Result<Images> {
        // SAFETY: the context is initialised field by field before av_hwframe_ctx_init reads it. The
        // attribute list and the modifier list it points to outlive every use, which is inside init
        // and av_hwframe_get_buffer below; FFmpeg copies the attributes in init, so the pointer to
        // `modifiers` is only followed while this function runs (all buffers are allocated here).
        unsafe {
            let pool = ff::av_hwframe_ctx_alloc(self.0.0);
            if pool.is_null() {
                return Err("out of memory".into());
            }
            let pool = Buffer(pool);
            let context = &mut *(*pool.0).data.cast::<ff::AVHWFramesContext>();
            context.format = ff::AVPixelFormat::AV_PIX_FMT_VAAPI;
            context.sw_format = ff::AVPixelFormat::AV_PIX_FMT_BGR0;
            context.width = width as i32;
            context.height = height as i32;
            let mut list =
                va::DrmFormatModifierList { count: modifiers.len() as u32, modifiers: modifiers.as_mut_ptr() };
            let mut attribute = va::modifier_attribute(&mut list);
            let vaapi = &mut *context.hwctx.cast::<va::AVVAAPIFramesContext>();
            vaapi.attributes = &mut attribute;
            vaapi.nb_attributes = 1;
            check("prepare images", ff::av_hwframe_ctx_init(pool.0))?;
            let mut images = Vec::new();
            for _ in 0..count {
                let image = Frame::new()?;
                check("allocate image", ff::av_hwframe_get_buffer(pool.0, image.0, 0))?;
                (*image.0).colorspace = ff::AVColorSpace::AVCOL_SPC_RGB;
                (*image.0).color_range = ff::AVColorRange::AVCOL_RANGE_JPEG;
                let export = Frame::new()?;
                (*export.0).format = ff::AVPixelFormat::AV_PIX_FMT_DRM_PRIME as i32;
                let flags = ff::AV_HWFRAME_MAP_READ as i32 | ff::AV_HWFRAME_MAP_WRITE as i32;
                check("export image", ff::av_hwframe_map(export.0, image.0, flags))?;
                images.push(Image { image, export });
            }
            vaapi.attributes = ptr::null_mut();
            vaapi.nb_attributes = 0;
            Ok(Images { pool, images, width, height })
        }
    }
}

/// The two libva structures FFmpeg's bindings leave out. Layout from va/va.h and
/// libavutil/hwcontext_vaapi.h (checked by the real allocation in the pipeline test).
mod va {
    use std::ffi::{c_int, c_void};

    #[repr(C)]
    pub struct DrmFormatModifierList {
        pub count: u32,
        pub modifiers: *mut u64,
    }

    #[repr(C)]
    pub union Value {
        pub i: i32,
        pub f: f32,
        pub p: *mut c_void,
    }

    #[repr(C)]
    pub struct GenericValue {
        pub kind: c_int,
        pub value: Value,
    }

    #[repr(C)]
    pub struct SurfaceAttrib {
        pub kind: c_int,
        pub flags: u32,
        pub value: GenericValue,
    }

    #[repr(C)]
    pub struct AVVAAPIFramesContext {
        pub attributes: *mut SurfaceAttrib,
        pub nb_attributes: c_int,
        pub surface_ids: *mut u32,
        pub nb_surfaces: c_int,
    }

    const SURFACE_ATTRIB_DRM_FORMAT_MODIFIERS: c_int = 9;
    const SURFACE_ATTRIB_SETTABLE: u32 = 2;
    const VALUE_POINTER: c_int = 3;

    pub fn modifier_attribute(list: &mut DrmFormatModifierList) -> SurfaceAttrib {
        SurfaceAttrib {
            kind: SURFACE_ATTRIB_DRM_FORMAT_MODIFIERS,
            flags: SURFACE_ATTRIB_SETTABLE,
            value: GenericValue { kind: VALUE_POINTER, value: Value { p: ptr_of(list) } },
        }
    }

    fn ptr_of(list: &mut DrmFormatModifierList) -> *mut c_void {
        std::ptr::from_mut(list).cast()
    }
}

pub struct Images {
    pool: Buffer,
    images: Vec<Image>,
    pub width: u32,
    pub height: u32,
}

struct Image {
    image: Frame,
    /// Keeps the exported file descriptors open.
    export: Frame,
}

/// Where one colour plane is, in the terms of linux-dmabuf.
pub struct Plane<'a> {
    pub fd: BorrowedFd<'a>,
    pub offset: u32,
    pub stride: u32,
    pub modifier: u64,
}

impl Images {
    pub fn count(&self) -> usize {
        self.images.len()
    }

    pub fn planes(&self, index: usize) -> Vec<Plane<'_>> {
        planes(&self.images[index].export)
    }
}

fn planes(export: &Frame) -> Vec<Plane<'_>> {
    // SAFETY: only called with DRM_PRIME frames made in this file. They carry an AVDRMFrameDescriptor in
    // data[0] for as long as the frame lives, and the result borrows the frame.
    unsafe {
        let descriptor = &*(*export.0).data[0].cast::<ff::AVDRMFrameDescriptor>();
        let layers = descriptor.layers[..descriptor.nb_layers as usize].iter();
        layers
            .flat_map(|layer| &layer.planes[..layer.nb_planes as usize])
            .map(|plane| {
                let object = &descriptor.objects[plane.object_index as usize];
                let fd: RawFd = object.fd;
                Plane {
                    fd: BorrowedFd::borrow_raw(fd),
                    offset: plane.offset as u32,
                    stride: plane.pitch as u32,
                    modifier: object.format_modifier,
                }
            })
            .collect()
    }
}

/// Size and colours of the pictures going into a filter.
struct Input {
    size: (u32, u32),
    space: ff::AVColorSpace,
    range: ff::AVColorRange,
}

/// GPU colour conversion and scaling.
struct Filter {
    graph: *mut ff::AVFilterGraph,
    source: *mut ff::AVFilterContext,
    sink: *mut ff::AVFilterContext,
}

impl Filter {
    /// `output` is a format and its options in FFmpeg's words.
    fn new(input: &Buffer, from: &Input, to: (u32, u32), output: &str) -> Result<Filter> {
        // Built up in place, so an early return frees whatever exists already.
        let mut filter = Filter { graph: ptr::null_mut(), source: ptr::null_mut(), sink: ptr::null_mut() };
        // SAFETY: each object is checked before use; the graph owns its filters; references put into
        // FFmpeg structures come from `share` and are released here once FFmpeg has taken its own.
        unsafe {
            filter.graph = ff::avfilter_graph_alloc();
            if filter.graph.is_null() {
                return Err("out of memory".into());
            }
            let find = |name: &str| ff::avfilter_get_by_name(c(name).as_ptr());
            filter.source = ff::avfilter_graph_alloc_filter(filter.graph, find("buffer"), c("in").as_ptr());
            let parameters = ff::av_buffersrc_parameters_alloc();
            if filter.source.is_null() || parameters.is_null() {
                ff::av_free(parameters.cast());
                return Err("out of memory".into());
            }
            (*parameters).format = ff::AVPixelFormat::AV_PIX_FMT_VAAPI as i32;
            (*parameters).width = from.size.0 as i32;
            (*parameters).height = from.size.1 as i32;
            (*parameters).color_space = from.space;
            (*parameters).color_range = from.range;
            (*parameters).time_base = TIME_BASE;
            (*parameters).hw_frames_ctx = input.share();
            let code = ff::av_buffersrc_parameters_set(filter.source, parameters);
            ff::av_buffer_unref(&mut (*parameters).hw_frames_ctx);
            ff::av_free(parameters.cast());
            check("filter input", code)?;
            check("filter input", ff::avfilter_init_str(filter.source, ptr::null()))?;

            let graph = filter.graph;
            let create = |context: &mut *mut ff::AVFilterContext, name: &str, arguments: Option<&CString>| {
                let arguments = arguments.map_or(ptr::null(), |text| text.as_ptr());
                ff::avfilter_graph_create_filter(
                    context,
                    find(name),
                    c(name).as_ptr(),
                    arguments,
                    ptr::null_mut(),
                    graph,
                )
            };
            let mut scale = ptr::null_mut();
            let arguments = format!("w={}:h={}:format={output}", to.0, to.1);
            check("scaler", create(&mut scale, "scale_vaapi", Some(&c(&arguments))))?;
            check("filter output", create(&mut filter.sink, "buffersink", None))?;
            check("connect filters", ff::avfilter_link(filter.source, 0, scale, 0))?;
            check("connect filters", ff::avfilter_link(scale, 0, filter.sink, 0))?;
            check("start filters", ff::avfilter_graph_config(graph, ptr::null_mut()))?;
        }
        Ok(filter)
    }

    fn run(&mut self, input: &Frame) -> Result<Frame> {
        // SAFETY: all pointers were checked in `new`; KEEP_REF leaves the input frame to its owner.
        unsafe {
            let keep = ff::AV_BUFFERSRC_FLAG_KEEP_REF as i32;
            check("scale", ff::av_buffersrc_add_frame_flags(self.source, input.0, keep))?;
            let output = Frame::new()?;
            check("scale", ff::av_buffersink_get_frame(self.sink, output.0))?;
            Ok(output)
        }
    }
}

impl Drop for Filter {
    fn drop(&mut self) {
        // SAFETY: we own the graph, and it owns its filters. FFmpeg accepts null here.
        unsafe { ff::avfilter_graph_free(&mut self.graph) }
    }
}

/// Turns decoded pictures into the RGB images a compositor can show.
pub struct Converter {
    filter: Filter,
    size: (u32, u32),
}

impl Converter {
    pub fn new(first: &Frame) -> Result<Converter> {
        let size = first.size();
        Ok(Converter { filter: Filter::new(&first.pool()?, &first.input(), size, "bgr0")?, size })
    }

    /// False when the picture size has changed and a new converter is needed.
    pub fn fits(&self, picture: &Frame) -> bool {
        self.size == picture.size()
    }

    pub fn convert(&mut self, picture: &Frame) -> Result<Frame> {
        self.filter.run(picture)
    }
}

/// GPU colour conversion and scaling followed by the hardware H.264 encoder.
pub struct Encoder {
    filter: Filter,
    codec: *mut ff::AVCodecContext,
    packet: *mut ff::AVPacket,
    frames: i64,
}

/// One H.264 picture in Annex B form. A keyframe starts with its parameter sets.
pub struct Encoded {
    pub data: Vec<u8>,
    pub keyframe: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Settings {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate: i64,
}

impl Encoder {
    pub fn for_images(images: &Images, settings: &Settings) -> Result<Encoder> {
        let (space, range) = (ff::AVColorSpace::AVCOL_SPC_RGB, ff::AVColorRange::AVCOL_RANGE_JPEG);
        Encoder::new(&images.pool, &Input { size: (images.width, images.height), space, range }, settings)
    }

    pub fn for_pictures(first: &Frame, settings: &Settings) -> Result<Encoder> {
        Encoder::new(&first.pool()?, &first.input(), settings)
    }

    fn new(input: &Buffer, from: &Input, settings: &Settings) -> Result<Encoder> {
        let to = (settings.width, settings.height);
        let filter = Filter::new(input, from, to, "nv12:out_color_matrix=bt709:out_range=limited")?;
        let mut encoder = Encoder { filter, codec: ptr::null_mut(), packet: ptr::null_mut(), frames: 0 };
        // SAFETY: each object is checked before use, and an early return frees what exists already.
        unsafe {
            let codec = ff::avcodec_find_encoder_by_name(c("h264_vaapi").as_ptr());
            if codec.is_null() {
                return Err("FFmpeg has no h264_vaapi encoder".into());
            }
            encoder.codec = ff::avcodec_alloc_context3(codec);
            encoder.packet = ff::av_packet_alloc();
            if encoder.codec.is_null() || encoder.packet.is_null() {
                return Err("out of memory".into());
            }
            let context = &mut *encoder.codec;
            context.width = settings.width as i32;
            context.height = settings.height as i32;
            context.pix_fmt = ff::AVPixelFormat::AV_PIX_FMT_VAAPI;
            context.time_base = ff::AVRational { num: 1, den: settings.fps as i32 };
            context.framerate = ff::AVRational { num: settings.fps as i32, den: 1 };
            context.bit_rate = settings.bitrate;
            context.rc_max_rate = settings.bitrate;
            context.rc_buffer_size = (settings.bitrate / 10) as i32;
            context.max_b_frames = 0;
            context.colorspace = ff::AVColorSpace::AVCOL_SPC_BT709;
            context.color_primaries = ff::AVColorPrimaries::AVCOL_PRI_BT709;
            context.color_trc = ff::AVColorTransferCharacteristic::AVCOL_TRC_BT709;
            context.color_range = ff::AVColorRange::AVCOL_RANGE_MPEG;
            context.gop_size = i32::from(i16::MAX); // keyframes only on request
            context.hw_frames_ctx = ff::av_buffer_ref(ff::av_buffersink_get_hw_frames_ctx(encoder.filter.sink));
            // One frame in, one frame out: no queue inside the encoder.
            ff::av_opt_set(context.priv_data, c("async_depth").as_ptr(), c("1").as_ptr(), 0);
            ff::av_opt_set(context.priv_data, c("rc_mode").as_ptr(), c("CBR").as_ptr(), 0);
            check("start encoder", ff::avcodec_open2(encoder.codec, codec, ptr::null_mut()))?;
        }
        Ok(encoder)
    }

    /// Waits until the GPU has finished.
    pub fn encode(&mut self, images: &Images, index: usize, keyframe: bool) -> Result<Encoded> {
        self.encode_picture(&images.images[index].image, keyframe)
    }

    pub fn encode_picture(&mut self, input: &Frame, keyframe: bool) -> Result<Encoded> {
        let scaled = self.filter.run(input)?;
        // SAFETY: all pointers were checked in `new`; the packet's bytes are copied before it is reused.
        unsafe {
            (*scaled.0).pts = self.frames;
            self.frames += 1;
            (*scaled.0).pict_type =
                if keyframe { ff::AVPictureType::AV_PICTURE_TYPE_I } else { ff::AVPictureType::AV_PICTURE_TYPE_NONE };
            check("encode", ff::avcodec_send_frame(self.codec, scaled.0))?;
            check("encode", ff::avcodec_receive_packet(self.codec, self.packet))?;
            let data = std::slice::from_raw_parts((*self.packet).data, (*self.packet).size as usize).to_vec();
            let keyframe = (*self.packet).flags & ff::AV_PKT_FLAG_KEY != 0;
            ff::av_packet_unref(self.packet);
            Ok(Encoded { data, keyframe })
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        // SAFETY: we own both; FFmpeg accepts null here.
        unsafe {
            ff::av_packet_free(&mut self.packet);
            ff::avcodec_free_context(&mut self.codec);
        }
    }
}

/// Hardware H.264 decoder. Pictures stay on the GPU.
pub struct Decoder {
    codec: *mut ff::AVCodecContext,
    packet: *mut ff::AVPacket,
}

impl Decoder {
    pub fn new(gpu: &Gpu) -> Result<Decoder> {
        let mut decoder = Decoder { codec: ptr::null_mut(), packet: ptr::null_mut() };
        // SAFETY: as in Encoder::new.
        unsafe {
            let codec = ff::avcodec_find_decoder(ff::AVCodecID::AV_CODEC_ID_H264);
            decoder.codec = ff::avcodec_alloc_context3(codec);
            decoder.packet = ff::av_packet_alloc();
            if decoder.codec.is_null() || decoder.packet.is_null() {
                return Err("out of memory".into());
            }
            let context = &mut *decoder.codec;
            context.hw_device_ctx = gpu.0.share();
            context.get_format = Some(only_vaapi);
            context.flags |= ff::AV_CODEC_FLAG_LOW_DELAY as i32;
            context.thread_count = 1;
            // Pictures the window still holds on top of the decoder's own references.
            context.extra_hw_frames = 8;
            check("start decoder", ff::avcodec_open2(decoder.codec, codec, ptr::null_mut()))?;
        }
        Ok(decoder)
    }

    /// Decodes one picture. `None` when the decoder needs more data first.
    pub fn decode(&mut self, data: &[u8]) -> Result<Option<Frame>> {
        let size = i32::try_from(data.len()).map_err(|_| "picture too large")?;
        // SAFETY: av_new_packet allocates `size` bytes plus the padding decoders may read.
        unsafe {
            check("decode", ff::av_new_packet(self.packet, size))?;
            ptr::copy_nonoverlapping(data.as_ptr(), (*self.packet).data, data.len());
            let code = ff::avcodec_send_packet(self.codec, self.packet);
            ff::av_packet_unref(self.packet);
            check("decode", code)?;
            let frame = Frame::new()?;
            let code = ff::avcodec_receive_frame(self.codec, frame.0);
            if code == ff::AVERROR(libc::EAGAIN) {
                return Ok(None);
            }
            check("decode", code)?;
            Ok(Some(frame))
        }
    }
}

impl Drop for Decoder {
    fn drop(&mut self) {
        // SAFETY: we own both.
        unsafe {
            ff::av_packet_free(&mut self.packet);
            ff::avcodec_free_context(&mut self.codec);
        }
    }
}

/// A decoded picture as GPU memory another program can show without a copy.
pub struct Exported {
    export: Frame,
}

impl Exported {
    pub fn planes(&self) -> Vec<Plane<'_>> {
        planes(&self.export)
    }
}

/// The webcam: compressed JPEG from USB, decoded by the GPU.
pub struct Camera {
    input: *mut ff::AVFormatContext,
    decoder: *mut ff::AVCodecContext,
    packet: *mut ff::AVPacket,
}

/// Tells the decoder to stay on the GPU. Without this it would silently decode on the CPU.
unsafe extern "C" fn only_vaapi(_: *mut ff::AVCodecContext, formats: *const ff::AVPixelFormat) -> ff::AVPixelFormat {
    let mut format = formats;
    // SAFETY: FFmpeg passes a list that ends with AV_PIX_FMT_NONE.
    unsafe {
        while *format != ff::AVPixelFormat::AV_PIX_FMT_NONE {
            if *format == ff::AVPixelFormat::AV_PIX_FMT_VAAPI {
                return *format;
            }
            format = format.add(1);
        }
    }
    ff::AVPixelFormat::AV_PIX_FMT_NONE
}

impl Camera {
    /// Switches the camera on. Dropping the value switches it off.
    pub fn open(gpu: &Gpu, device: &str, size: &str, fps: u32) -> Result<Camera> {
        let mut camera = Camera { input: ptr::null_mut(), decoder: ptr::null_mut(), packet: ptr::null_mut() };
        // SAFETY: as in Encoder::new.
        unsafe {
            ff::avdevice_register_all();
            let format = ff::av_find_input_format(c("video4linux2").as_ptr());
            let mut options = ptr::null_mut();
            for (key, value) in [("input_format", "mjpeg"), ("video_size", size), ("framerate", &fps.to_string())] {
                ff::av_dict_set(&mut options, c(key).as_ptr(), c(value).as_ptr(), 0);
            }
            let code = ff::avformat_open_input(&mut camera.input, c(device).as_ptr(), format, &mut options);
            ff::av_dict_free(&mut options);
            check("open camera", code)?;
            let codec = ff::avcodec_find_decoder(ff::AVCodecID::AV_CODEC_ID_MJPEG);
            camera.decoder = ff::avcodec_alloc_context3(codec);
            camera.packet = ff::av_packet_alloc();
            if camera.decoder.is_null() || camera.packet.is_null() {
                return Err("out of memory".into());
            }
            let stream = *(*camera.input).streams;
            check("camera format", ff::avcodec_parameters_to_context(camera.decoder, (*stream).codecpar))?;
            (*camera.decoder).hw_device_ctx = gpu.0.share();
            (*camera.decoder).get_format = Some(only_vaapi);
            check("start decoder", ff::avcodec_open2(camera.decoder, codec, ptr::null_mut()))?;
        }
        Ok(camera)
    }

    /// Waits for the next picture. Also returns when the driver captured it, in CLOCK_MONOTONIC
    /// microseconds (0 if the driver uses another clock).
    pub fn picture(&mut self) -> Result<(Frame, i64)> {
        // SAFETY: pointers were checked in `open`.
        unsafe {
            check("camera", ff::av_read_frame(self.input, self.packet))?;
            let taken = (*self.packet).pts;
            let code = ff::avcodec_send_packet(self.decoder, self.packet);
            ff::av_packet_unref(self.packet);
            check("decode", code)?;
            let frame = Frame::new()?;
            check("decode", ff::avcodec_receive_frame(self.decoder, frame.0))?;
            Ok((frame, taken))
        }
    }
}

impl Drop for Camera {
    fn drop(&mut self) {
        // SAFETY: we own all three. Closing the input closes /dev/videoN.
        unsafe {
            ff::av_packet_free(&mut self.packet);
            ff::avcodec_free_context(&mut self.decoder);
            ff::avformat_close_input(&mut self.input);
        }
    }
}

/// CLOCK_MONOTONIC in microseconds, the clock of the compositor and the camera driver.
pub fn now_us() -> i64 {
    let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
    // SAFETY: `time` is a valid timespec.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) };
    time.tv_sec * 1_000_000 + time.tv_nsec / 1000
}

/// CPU time used by this process so far, in microseconds.
pub fn cpu_us() -> i64 {
    // SAFETY: an all-zero rusage is valid and getrusage fills it in.
    let usage = unsafe {
        let mut usage: libc::rusage = std::mem::zeroed();
        libc::getrusage(libc::RUSAGE_SELF, &mut usage);
        usage
    };
    [usage.ru_utime, usage.ru_stime].iter().map(|t| t.tv_sec * 1_000_000 + t.tv_usec).sum()
}

/// The render node of the GPU with this device number.
pub fn render_node(device: u64) -> Result<String> {
    let same_gpu = |number: u64| {
        std::fs::canonicalize(format!("/sys/dev/char/{}:{}/device", libc::major(number), libc::minor(number)))
    };
    let wanted = same_gpu(device).map_err(|error| error.to_string())?;
    (128..144)
        .find(|minor| same_gpu(libc::makedev(226, *minor)).is_ok_and(|path| path == wanted))
        .map(|minor| format!("/dev/dri/renderD{minor}"))
        .ok_or("no render node for the compositor's GPU".into())
}
