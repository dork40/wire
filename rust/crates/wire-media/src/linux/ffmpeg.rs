//! FFmpeg, loaded when video is used for the first time and not with the program: chat has to work on a computer without
//! it. The types come from `ffmpeg-sys-next`, whose build reads the headers; its functions are replaced by the ones
//! below, which have the same names and call into the loaded libraries. So nothing is linked.
//!
//! Structures differ between major versions. Only the version this was built with is loaded, by its full name.
#![allow(unsafe_code, clippy::too_many_arguments)]
use std::ffi::{c_char, c_int, c_uint, c_void};
use std::sync::OnceLock;

pub use ffmpeg_sys_next::*;
use libloading::Library;

static LOADED: OnceLock<Result<Functions, String>> = OnceLock::new();

/// What people call this version: libavcodec 63 is FFmpeg 9.
const VERSION: i32 = LIBAVCODEC_VERSION_MAJOR - 54;

/// Has to succeed before any function here is called. The answer stays the same while the program runs.
pub fn load() -> Result<(), String> {
    LOADED.get_or_init(open).as_ref().map(|_| ()).map_err(Clone::clone)
}

fn functions() -> &'static Functions {
    match LOADED.get() {
        Some(Ok(functions)) => functions,
        _ => panic!("FFmpeg is used without having been loaded"),
    }
}

fn library(name: &str, version: i32) -> Result<Library, String> {
    // SAFETY: these are FFmpeg's libraries. Their start-up code only sets up tables.
    unsafe { Library::new(format!("lib{name}.so.{version}")) }.map_err(|error| {
        crate::note(&error.to_string());
        format!("FFmpeg {VERSION} is not installed")
    })
}

macro_rules! functions {
    ($($library:ident $version:ident { $(fn $name:ident($($argument:ident: $kind:ty),*) $(-> $result:ty)?;)* })*) => {
        struct Functions {
            $($($name: unsafe extern "C" fn($($kind),*) $(-> $result)?,)*)*
            // The functions above are only valid while the libraries are loaded.
            _libraries: Vec<Library>,
        }

        $($(
            /// # Safety
            /// As FFmpeg says, and after `load` has succeeded.
            pub unsafe fn $name($($argument: $kind),*) $(-> $result)? {
                // SAFETY: the caller keeps FFmpeg's rules.
                unsafe { (functions().$name)($($argument),*) }
            }
        )*)*

        fn open() -> Result<Functions, String> {
            $(let $library = library(stringify!($library), $version)?;)*
            Ok(Functions {
                // SAFETY: the types are FFmpeg's own, see the test. A missing function is an error.
                $($($name: *unsafe { $library.get(concat!(stringify!($name), "\0").as_bytes()) }
                    .map_err(|error| error.to_string())?,)*)*
                _libraries: vec![$($library),*],
            })
        }

        /// Only has to compile: every type above is the one in FFmpeg's headers.
        #[cfg(test)]
        #[test]
        fn types_are_those_of_the_headers() {
            $($(let _: unsafe extern "C" fn($($kind),*) $(-> $result)? = ffmpeg_sys_next::$name;)*)*
        }
    };
}

functions! {
    avutil LIBAVUTIL_VERSION_MAJOR {
        fn av_buffer_create(data: *mut u8, size: usize, free: Option<unsafe extern "C" fn(*mut c_void, *mut u8)>, opaque: *mut c_void, flags: c_int) -> *mut AVBufferRef;
        fn av_buffer_ref(buf: *const AVBufferRef) -> *mut AVBufferRef;
        fn av_buffer_unref(buf: *mut *mut AVBufferRef);
        fn av_dict_free(m: *mut *mut AVDictionary);
        fn av_dict_set(pm: *mut *mut AVDictionary, key: *const c_char, value: *const c_char, flags: c_int) -> c_int;
        fn av_frame_alloc() -> *mut AVFrame;
        fn av_frame_free(frame: *mut *mut AVFrame);
        fn av_free(ptr: *mut c_void);
        fn av_hwdevice_ctx_create(device_ctx: *mut *mut AVBufferRef, type_: AVHWDeviceType, device: *const c_char, opts: *mut AVDictionary, flags: c_int) -> c_int;
        fn av_hwframe_ctx_alloc(device_ctx: *mut AVBufferRef) -> *mut AVBufferRef;
        fn av_hwframe_ctx_init(ref_: *mut AVBufferRef) -> c_int;
        fn av_hwframe_get_buffer(hwframe_ctx: *mut AVBufferRef, frame: *mut AVFrame, flags: c_int) -> c_int;
        fn av_hwframe_map(dst: *mut AVFrame, src: *const AVFrame, flags: c_int) -> c_int;
        fn av_hwframe_transfer_data(dst: *mut AVFrame, src: *const AVFrame, flags: c_int) -> c_int;
        fn av_log_set_level(level: c_int);
        fn av_opt_set(obj: *mut c_void, name: *const c_char, val: *const c_char, search_flags: c_int) -> c_int;
        fn av_strerror(errnum: c_int, errbuf: *mut c_char, errbuf_size: usize) -> c_int;
    }
    avcodec LIBAVCODEC_VERSION_MAJOR {
        fn av_new_packet(pkt: *mut AVPacket, size: c_int) -> c_int;
        fn av_packet_alloc() -> *mut AVPacket;
        fn av_packet_free(pkt: *mut *mut AVPacket);
        fn av_packet_unref(pkt: *mut AVPacket);
        fn avcodec_alloc_context3(codec: *const AVCodec) -> *mut AVCodecContext;
        fn avcodec_find_decoder(id: AVCodecID) -> *const AVCodec;
        fn avcodec_find_encoder_by_name(name: *const c_char) -> *const AVCodec;
        fn avcodec_free_context(avctx: *mut *mut AVCodecContext);
        fn avcodec_open2(avctx: *mut AVCodecContext, codec: *const AVCodec, options: *mut *mut AVDictionary) -> c_int;
        fn avcodec_parameters_to_context(codec: *mut AVCodecContext, par: *const AVCodecParameters) -> c_int;
        fn avcodec_receive_frame(avctx: *mut AVCodecContext, frame: *mut AVFrame) -> c_int;
        fn avcodec_receive_packet(avctx: *mut AVCodecContext, avpkt: *mut AVPacket) -> c_int;
        fn avcodec_send_frame(avctx: *mut AVCodecContext, frame: *const AVFrame) -> c_int;
        fn avcodec_send_packet(avctx: *mut AVCodecContext, avpkt: *const AVPacket) -> c_int;
    }
    avfilter LIBAVFILTER_VERSION_MAJOR {
        fn av_buffersink_get_frame(ctx: *mut AVFilterContext, frame: *mut AVFrame) -> c_int;
        fn av_buffersink_get_hw_frames_ctx(ctx: *const AVFilterContext) -> *mut AVBufferRef;
        fn av_buffersrc_add_frame_flags(buffer_src: *mut AVFilterContext, frame: *mut AVFrame, flags: c_int) -> c_int;
        fn av_buffersrc_parameters_alloc() -> *mut AVBufferSrcParameters;
        fn av_buffersrc_parameters_set(ctx: *mut AVFilterContext, param: *mut AVBufferSrcParameters) -> c_int;
        fn avfilter_get_by_name(name: *const c_char) -> *const AVFilter;
        fn avfilter_graph_alloc() -> *mut AVFilterGraph;
        fn avfilter_graph_alloc_filter(graph: *mut AVFilterGraph, filter: *const AVFilter, name: *const c_char) -> *mut AVFilterContext;
        fn avfilter_graph_config(graphctx: *mut AVFilterGraph, log_ctx: *mut c_void) -> c_int;
        fn avfilter_graph_create_filter(filt_ctx: *mut *mut AVFilterContext, filt: *const AVFilter, name: *const c_char, args: *const c_char, opaque: *mut c_void, graph_ctx: *mut AVFilterGraph) -> c_int;
        fn avfilter_graph_free(graph: *mut *mut AVFilterGraph);
        fn avfilter_init_str(ctx: *mut AVFilterContext, args: *const c_char) -> c_int;
        fn avfilter_link(src: *mut AVFilterContext, srcpad: c_uint, dst: *mut AVFilterContext, dstpad: c_uint) -> c_int;
    }
    avformat LIBAVFORMAT_VERSION_MAJOR {
        fn av_find_input_format(short_name: *const c_char) -> *const AVInputFormat;
        fn av_read_frame(s: *mut AVFormatContext, pkt: *mut AVPacket) -> c_int;
        fn avformat_alloc_context() -> *mut AVFormatContext;
        fn avformat_close_input(s: *mut *mut AVFormatContext);
        fn avformat_open_input(ps: *mut *mut AVFormatContext, url: *const c_char, fmt: *const AVInputFormat, options: *mut *mut AVDictionary) -> c_int;
    }
    avdevice LIBAVDEVICE_VERSION_MAJOR {
        fn avdevice_register_all();
    }
}
