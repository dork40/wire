//! libpipewire, loaded when it is used, like FFmpeg: the program starts without it. The functions and structures are the
//! ones of its stable interface (0.3 and all of 1.x) that a capture needs. `pipewire.rs` uses them.
#![allow(unsafe_code)]
use std::ffi::{c_char, c_int, c_void};
use std::ptr;
use std::sync::OnceLock;

use libloading::Library;

use crate::video::Result;

/// Things of PipeWire that are only passed around.
pub type Opaque = c_void;

#[repr(C)]
pub struct Chunk {
    pub offset: u32,
    pub size: u32,
    pub stride: i32,
    pub flags: i32,
}

#[repr(C)]
pub struct Data {
    pub kind: u32,
    pub flags: u32,
    pub fd: i64,
    pub map_offset: u32,
    pub max_size: u32,
    pub data: *mut u8,
    pub chunk: *mut Chunk,
}

#[repr(C)]
pub struct Meta {
    pub kind: u32,
    pub size: u32,
    pub data: *mut c_void,
}

#[repr(C)]
pub struct Header {
    pub flags: u32,
    pub offset: u32,
    /// Nanoseconds.
    pub pts: i64,
    pub dts_offset: i64,
    pub seq: u64,
}

#[repr(C)]
pub struct SpaBuffer {
    pub metas: u32,
    pub datas: u32,
    pub meta: *mut Meta,
    pub data: *mut Data,
}

/// The beginning of `pw_buffer`; there is more behind it.
#[repr(C)]
pub struct Buffer {
    pub buffer: *mut SpaBuffer,
}

/// `spa_hook`, private to PipeWire.
#[repr(C)]
pub struct Hook(pub [usize; 6]);

#[repr(C)]
pub struct StreamEvents {
    pub version: u32,
    pub destroy: Option<unsafe extern "C" fn(*mut c_void)>,
    pub state_changed: Option<unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char)>,
    pub control_info: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void)>,
    pub io_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *mut c_void, u32)>,
    pub param_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *const u8)>,
    pub add_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut Buffer)>,
    pub remove_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut Buffer)>,
    pub process: Option<unsafe extern "C" fn(*mut c_void)>,
    pub drained: Option<unsafe extern "C" fn(*mut c_void)>,
    pub command: Option<unsafe extern "C" fn(*mut c_void, *const c_void)>,
    pub trigger_done: Option<unsafe extern "C" fn(*mut c_void)>,
}

pub const MEMORY: u32 = 1;
pub const MEMORY_FILE: u32 = 2;
pub const DMABUF: u32 = 3;
pub const HEADER: u32 = 1;
pub const CORRUPTED: u32 = 1 << 1;
pub const CHUNK_CORRUPTED: i32 = 1;
pub const INPUT: c_int = 0;
pub const ANY: u32 = u32::MAX;
pub const AUTOCONNECT: c_int = 1;
pub const MAP_BUFFERS: c_int = 4;
pub const STATE_ERROR: c_int = -1;
pub const STATE_UNCONNECTED: c_int = 0;

macro_rules! functions {
    ($(fn $name:ident($($argument:ident: $kind:ty),*) $(-> $result:ty)?;)*) => {
        pub struct Functions {
            $(pub $name: unsafe extern "C" fn($($kind),*) $(-> $result)?,)*
            // The functions are only valid while the library is loaded.
            _library: Library,
        }

        fn open() -> Result<Functions> {
            let missing = "PipeWire is not installed, and this desktop shares the screen only through it";
            // SAFETY: its start-up code sets up nothing but itself, and the types are those of its headers.
            unsafe {
                let library = Library::new("libpipewire-0.3.so.0").map_err(|_| missing)?;
                $(let $name = *library.get(concat!(stringify!($name), "\0").as_bytes()).map_err(|e| e.to_string())?;)*
                let start: unsafe extern "C" fn(*mut c_int, *mut c_void) =
                    *library.get(b"pw_init\0").map_err(|error| error.to_string())?;
                start(ptr::null_mut(), ptr::null_mut());
                Ok(Functions { $($name,)* _library: library })
            }
        }
    };
}

functions! {
    fn pw_thread_loop_new(name: *const c_char, properties: *const c_void) -> *mut Opaque;
    fn pw_thread_loop_destroy(main: *mut Opaque);
    fn pw_thread_loop_start(main: *mut Opaque) -> c_int;
    fn pw_thread_loop_stop(main: *mut Opaque);
    fn pw_thread_loop_lock(main: *mut Opaque);
    fn pw_thread_loop_unlock(main: *mut Opaque);
    fn pw_thread_loop_get_loop(main: *mut Opaque) -> *mut Opaque;
    fn pw_context_new(inner_loop: *mut Opaque, properties: *mut Opaque, extra: usize) -> *mut Opaque;
    fn pw_context_destroy(context: *mut Opaque);
    fn pw_context_connect_fd(context: *mut Opaque, fd: c_int, properties: *mut Opaque, extra: usize) -> *mut Opaque;
    fn pw_core_disconnect(core: *mut Opaque) -> c_int;
    fn pw_properties_new_string(text: *const c_char) -> *mut Opaque;
    fn pw_stream_new(core: *mut Opaque, name: *const c_char, properties: *mut Opaque) -> *mut Opaque;
    fn pw_stream_destroy(stream: *mut Opaque);
    fn pw_stream_add_listener(stream: *mut Opaque, hook: *mut Hook, events: *const StreamEvents, data: *mut c_void);
    fn pw_stream_connect(stream: *mut Opaque, direction: c_int, node: u32, flags: c_int, params: *mut *const u64, count: u32) -> c_int;
    fn pw_stream_update_params(stream: *mut Opaque, params: *mut *const u64, count: u32) -> c_int;
    fn pw_stream_dequeue_buffer(stream: *mut Opaque) -> *mut Buffer;
    fn pw_stream_queue_buffer(stream: *mut Opaque, buffer: *mut Buffer) -> c_int;
}

pub fn functions() -> Result<&'static Functions> {
    static LOADED: OnceLock<Result<Functions>> = OnceLock::new();
    LOADED.get_or_init(open).as_ref().map_err(Clone::clone)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sizes and places from the headers of PipeWire 1.6 on 64 bits.
    #[test]
    fn structures_are_laid_out_as_in_c() {
        assert_eq!(size_of::<StreamEvents>(), 96);
        assert_eq!(std::mem::offset_of!(StreamEvents, state_changed), 16);
        assert_eq!(std::mem::offset_of!(StreamEvents, param_changed), 40);
        assert_eq!(std::mem::offset_of!(StreamEvents, remove_buffer), 56);
        assert_eq!(std::mem::offset_of!(StreamEvents, process), 64);
        assert_eq!((size_of::<Hook>(), size_of::<Header>(), size_of::<Meta>()), (48, 32, 16));
        assert_eq!((size_of::<Chunk>(), size_of::<Data>(), size_of::<SpaBuffer>()), (16, 40, 24));
    }
}
