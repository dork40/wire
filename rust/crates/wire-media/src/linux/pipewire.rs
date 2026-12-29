//! Pictures from PipeWire, which is how GNOME, KDE and others hand over what they share.
//!
//! Rules that keep it sound:
//! - PipeWire's thread runs the callbacks and holds the lock of its loop while it does; every other call into
//!   PipeWire happens under that lock (`Locked`);
//! - a buffer is only looked at under that lock, and pixels in ordinary memory are copied out there. Pictures inside the
//!   GPU are used through file descriptors of our own;
//! - `Inner` has a fixed address and outlives the stream, whose callbacks point to it.
#![allow(unsafe_code)]
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::os::fd::{BorrowedFd, IntoRawFd, OwnedFd};
use std::ptr;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use super::pipewire_library::*;
use super::pod::{self, Answer, Format};
use super::portal::Stream;
use crate::clock::now_us;
use crate::video::Result;

struct State {
    format: Option<Format>,
    /// The newest picture that nobody has taken, and the one that is being used. Null when there is none. Both belong to
    /// us until they are queued again or PipeWire removes them.
    latest: *mut Buffer,
    held: *mut Buffer,
    problem: Option<String>,
}

struct Inner {
    pw: &'static Functions,
    stream: *mut Opaque,
    state: Mutex<State>,
    news: Condvar,
}

impl Inner {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn fail(&self, problem: String) {
        self.state().problem.get_or_insert(problem);
        self.news.notify_one();
    }

    /// # Safety
    /// Only under the lock of the loop.
    unsafe fn update(&self, params: &[Vec<u64>]) -> c_int {
        let mut pointers: Vec<*const u64> = params.iter().map(|pod| pod.as_ptr()).collect();
        // SAFETY: PipeWire copies the parameters before it returns.
        unsafe { (self.pw.pw_stream_update_params)(self.stream, pointers.as_mut_ptr(), pointers.len() as u32) }
    }
}

/// Whether there is a picture in it at all.
///
/// # Safety
/// Only for a buffer that was just taken from the queue.
unsafe fn usable(buffer: *mut Buffer) -> bool {
    // SAFETY: its pointers and counts are PipeWire's.
    unsafe {
        let spa = &*(*buffer).buffer;
        if spa.datas == 0 || header(spa).is_some_and(|header| header.flags & CORRUPTED != 0) {
            return false;
        }
        let data = &*spa.data;
        let chunk = &*data.chunk;
        // Nothing but a moved mouse has no size. GPU images do not always say one.
        chunk.flags & CHUNK_CORRUPTED == 0 && (chunk.size > 0 || data.kind == DMABUF)
    }
}

/// # Safety
/// As for `usable`.
unsafe fn header(spa: &SpaBuffer) -> Option<&Header> {
    if spa.metas == 0 {
        return None;
    }
    // SAFETY: `metas` entries are there, each with `size` bytes behind its pointer.
    unsafe {
        let metas = std::slice::from_raw_parts(spa.meta, spa.metas as usize);
        let fits =
            |meta: &&Meta| meta.kind == HEADER && meta.size as usize >= size_of::<Header>() && !meta.data.is_null();
        metas.iter().find(fits).map(|meta| &*meta.data.cast::<Header>())
    }
}

unsafe extern "C" fn state_changed(inner: *mut c_void, _: c_int, new: c_int, error: *const c_char) {
    // SAFETY: `inner` outlives the stream; the text is PipeWire's and ends with a zero.
    let (inner, error) = unsafe { (&*inner.cast::<Inner>(), (!error.is_null()).then(|| CStr::from_ptr(error))) };
    match new {
        STATE_ERROR => {
            inner.fail(format!("PipeWire: {}", error.map_or("unknown problem".into(), CStr::to_string_lossy)));
        }
        STATE_UNCONNECTED => inner.fail("sharing was ended in the desktop".into()),
        _ => {}
    }
}

unsafe extern "C" fn param_changed(inner: *mut c_void, id: u32, param: *const u8) {
    if id != pod::FORMAT || param.is_null() {
        return;
    }
    // SAFETY: `inner` outlives the stream. A pod begins with the length of what follows its head of 8 bytes.
    let (inner, param) = unsafe {
        let length = param.cast::<u32>().read_unaligned() as usize + 8;
        (&*inner.cast::<Inner>(), std::slice::from_raw_parts(param, length))
    };
    let format = match pod::format(param) {
        Some(Answer::Settled(format)) => format,
        Some(Answer::Open) => return,
        None => return inner.fail("the desktop sends pictures of an unknown kind".into()),
    };
    crate::note(&format!("the desktop sends {format:?}"));
    inner.state().format = Some(format);
    inner.news.notify_one();
    let kinds = if format.modifier.is_some() { 1 << DMABUF } else { 1 << MEMORY | 1 << MEMORY_FILE };
    // SAFETY: callbacks run under the lock of the loop.
    unsafe { inner.update(&[pod::buffers(kinds), pod::header(size_of::<Header>())]) };
}

unsafe extern "C" fn remove_buffer(inner: *mut c_void, buffer: *mut Buffer) {
    // SAFETY: `inner` outlives the stream.
    let mut state = unsafe { &*inner.cast::<Inner>() }.state();
    if state.latest == buffer {
        state.latest = ptr::null_mut();
    }
    if state.held == buffer {
        state.held = ptr::null_mut();
    }
}

unsafe extern "C" fn process(inner: *mut c_void) {
    // SAFETY: `inner` outlives the stream, and callbacks run under the lock of the loop. Buffers that are not kept go back
    // at once, so PipeWire always has some to fill.
    unsafe {
        let inner = &*inner.cast::<Inner>();
        let mut state = inner.state();
        loop {
            let buffer = (inner.pw.pw_stream_dequeue_buffer)(inner.stream);
            if buffer.is_null() {
                break;
            }
            let back = if usable(buffer) { std::mem::replace(&mut state.latest, buffer) } else { buffer };
            if !back.is_null() {
                (inner.pw.pw_stream_queue_buffer)(inner.stream, back);
            }
        }
        drop(state);
        inner.news.notify_one();
    }
}

static EVENTS: StreamEvents = StreamEvents {
    version: 2,
    destroy: None,
    state_changed: Some(state_changed),
    control_info: None,
    io_changed: None,
    param_changed: Some(param_changed),
    add_buffer: None,
    remove_buffer: Some(remove_buffer),
    process: Some(process),
    drained: None,
    command: None,
    trigger_done: None,
};

/// The lock of PipeWire's loop.
struct Locked<'a>(&'a Capture);

impl Drop for Locked<'_> {
    fn drop(&mut self) {
        // SAFETY: made by `Capture::lock`, on this thread.
        unsafe { (self.0.pw.pw_thread_loop_unlock)(self.0.main) }
    }
}

/// One plane of a picture inside the GPU.
pub struct Plane {
    pub fd: OwnedFd,
    pub offset: u32,
    pub stride: u32,
}

pub enum Place {
    /// In `Capture::pixels`.
    Memory,
    Gpu {
        planes: Vec<Plane>,
        modifier: u64,
    },
}

pub struct Picture {
    pub size: (u32, u32),
    /// See `clock`.
    pub taken: i64,
    pub place: Place,
}

/// A running capture. Dropping it ends that.
pub struct Capture {
    pw: &'static Functions,
    main: *mut Opaque,
    context: *mut Opaque,
    core: *mut Opaque,
    stream: *mut Opaque,
    inner: *mut Inner,
    hook: *mut Hook,
    fps: u32,
    pixels: Vec<u8>,
}

/// PipeWire's session manager finds the target by its serial number. Without one there is only the older way by number.
fn about(from: &Stream) -> (CString, u32) {
    let target = from.serial.map(|serial| format!(", target.object = \"{serial}\"")).unwrap_or_default();
    let text = format!("{{ media.type = Video, media.category = Capture, media.role = Screen{target} }}");
    let node = if from.serial.is_some() { ANY } else { from.node };
    (CString::new(text).unwrap_or_default(), node)
}

/// Everything we would take: first inside the GPU, then in memory.
fn formats(modifiers: &[u64], fps: u32) -> Vec<Vec<u64>> {
    let inside = [pod::BGRX, pod::BGRA].map(|format| pod::wanted(format, modifiers, fps));
    let memory = [pod::BGRX, pod::BGRA].map(|format| pod::wanted(format, &[], fps));
    inside.into_iter().filter(|_| !modifiers.is_empty()).chain(memory).collect()
}

impl Capture {
    /// `remote` is a connection to PipeWire, `from` who sends the pictures there. `modifiers` are the layouts of pictures
    /// inside the GPU that the encoder may understand; without any, pictures come through ordinary memory.
    pub fn open(remote: OwnedFd, from: &Stream, modifiers: &[u64], fps: u32) -> Result<Capture> {
        let pw = functions()?;
        // Built up in place, so an early return frees what exists already.
        let mut capture = Capture {
            pw,
            main: ptr::null_mut(),
            context: ptr::null_mut(),
            core: ptr::null_mut(),
            stream: ptr::null_mut(),
            inner: ptr::null_mut(),
            hook: Box::into_raw(Box::new(Hook([0; 6]))),
            fps,
            pixels: Vec::new(),
        };
        let failed = || "PipeWire does not answer".to_owned();
        // SAFETY: each object is checked before use. The thread starts last, so nothing else runs until then, and all that
        // PipeWire keeps pointers to is freed after it has stopped (see Drop). Properties and the connection are handed over.
        unsafe {
            capture.main = (pw.pw_thread_loop_new)(c"wire-share".as_ptr(), ptr::null());
            if capture.main.is_null() {
                return Err(failed());
            }
            let inner_loop = (pw.pw_thread_loop_get_loop)(capture.main);
            capture.context = (pw.pw_context_new)(inner_loop, ptr::null_mut(), 0);
            if capture.context.is_null() {
                return Err(failed());
            }
            capture.core = (pw.pw_context_connect_fd)(capture.context, remote.into_raw_fd(), ptr::null_mut(), 0);
            if capture.core.is_null() {
                return Err(failed());
            }
            let (about, node) = about(from);
            let about = (pw.pw_properties_new_string)(about.as_ptr());
            capture.stream = (pw.pw_stream_new)(capture.core, c"wire".as_ptr(), about);
            if capture.stream.is_null() {
                return Err(failed());
            }
            let state = State { format: None, latest: ptr::null_mut(), held: ptr::null_mut(), problem: None };
            let inner = Inner { pw, stream: capture.stream, state: Mutex::new(state), news: Condvar::new() };
            capture.inner = Box::into_raw(Box::new(inner));
            (pw.pw_stream_add_listener)(capture.stream, capture.hook, &EVENTS, capture.inner.cast());
            let formats = formats(modifiers, fps);
            let mut pointers: Vec<*const u64> = formats.iter().map(|pod| pod.as_ptr()).collect();
            let flags = AUTOCONNECT | MAP_BUFFERS;
            let count = pointers.len() as u32;
            let code = (pw.pw_stream_connect)(capture.stream, INPUT, node, flags, pointers.as_mut_ptr(), count);
            if code < 0 || (pw.pw_thread_loop_start)(capture.main) < 0 {
                return Err(failed());
            }
        }
        Ok(capture)
    }

    fn inner(&self) -> &Inner {
        // SAFETY: set in `open` before anyone can get here, and freed in Drop only.
        unsafe { &*self.inner }
    }

    fn lock(&self) -> Locked<'_> {
        // SAFETY: the loop exists as long as `self`.
        unsafe { (self.pw.pw_thread_loop_lock)(self.main) };
        Locked(self)
    }

    /// Waits until the desktop has said how large its pictures are.
    pub fn size(&self, limit: Duration) -> Result<(u32, u32)> {
        let waiting = |state: &mut State| state.format.is_none() && state.problem.is_none();
        let inner = self.inner();
        let waited = inner.news.wait_timeout_while(inner.state(), limit, waiting);
        let (state, _) = waited.unwrap_or_else(PoisonError::into_inner);
        match (&state.format, &state.problem) {
            (Some(format), _) => Ok(format.size),
            (None, Some(problem)) => Err(problem.clone()),
            (None, None) => Err("the desktop sends no pictures".into()),
        }
    }

    /// The encoder cannot use pictures inside the GPU after all.
    pub fn through_memory(&mut self) {
        self.release();
        let _locked = self.lock();
        // SAFETY: under the lock.
        unsafe { self.inner().update(&formats(&[], self.fps)) };
    }

    /// The newest picture. It stays valid until there is another one. `None` when nothing has changed within the limit.
    pub fn next(&mut self, limit: Duration) -> Result<Option<Picture>> {
        {
            let inner = self.inner();
            let waiting = |state: &mut State| state.latest.is_null() && state.problem.is_none();
            let waited = inner.news.wait_timeout_while(inner.state(), limit, waiting);
            let (state, _) = waited.unwrap_or_else(PoisonError::into_inner);
            if let Some(problem) = &state.problem {
                return Err(problem.clone());
            }
            if state.latest.is_null() {
                return Ok(None);
            }
        }
        self.release();
        let mut pixels = std::mem::take(&mut self.pixels);
        let picture = {
            let _locked = self.lock();
            let mut state = self.inner().state();
            state.held = std::mem::replace(&mut state.latest, ptr::null_mut());
            match state.format.filter(|_| !state.held.is_null()) {
                // SAFETY: we hold the buffer, and under the lock nobody removes it.
                Some(format) => unsafe { unpack(state.held, format, &mut pixels) }.map(Some),
                // Taken back in between.
                None => Ok(None),
            }
        };
        self.pixels = pixels;
        picture
    }

    /// Of the last picture, when it came through memory: 4 bytes per pixel, without gaps.
    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }

    fn release(&mut self) {
        let _locked = self.lock();
        let held = std::mem::replace(&mut self.inner().state().held, ptr::null_mut());
        if !held.is_null() {
            // SAFETY: under the lock, and `remove_buffer` would have cleared it if it were gone.
            unsafe { (self.pw.pw_stream_queue_buffer)(self.stream, held) };
        }
    }
}

/// # Safety
/// The caller holds the buffer and the lock of the loop.
unsafe fn unpack(buffer: *mut Buffer, format: Format, pixels: &mut Vec<u8>) -> Result<Picture> {
    let odd = "the desktop sent an incomplete picture";
    // SAFETY: `datas` entries are there, each with a chunk, and mapped memory has `max_size` bytes. Everything read is
    // checked against that. The descriptors stay open while we copy them.
    unsafe {
        let spa = &*(*buffer).buffer;
        let taken = header(spa).map_or(0, |header| header.pts / 1000);
        let now = now_us();
        // Not every desktop uses this clock.
        let taken = if (now - 1_000_000..=now).contains(&taken) { taken } else { now };
        let datas = std::slice::from_raw_parts(spa.data, spa.datas as usize);
        let first = datas.first().ok_or(odd)?;
        let place = if first.kind == DMABUF {
            let plane = |data: &Data| {
                let fd = c_int::try_from(data.fd).ok().filter(|fd| *fd >= 0).ok_or(odd)?;
                let fd = BorrowedFd::borrow_raw(fd).try_clone_to_owned().map_err(|error| error.to_string())?;
                let chunk = &*data.chunk;
                Ok::<_, String>(Plane {
                    fd,
                    offset: chunk.offset,
                    stride: u32::try_from(chunk.stride).map_err(|_| odd)?,
                })
            };
            let planes = datas.iter().take(4).map(plane).collect::<Result<_>>()?;
            Place::Gpu { planes, modifier: format.modifier.ok_or(odd)? }
        } else {
            let (row, height) = (format.size.0 as usize * 4, format.size.1 as usize);
            let chunk = &*first.chunk;
            let stride = usize::try_from(chunk.stride).map_err(|_| odd)?;
            let start = chunk.offset.checked_rem(first.max_size).ok_or(odd)? as usize;
            let end = stride.checked_mul(height - 1).and_then(|rows| rows.checked_add(start + row)).ok_or(odd)?;
            if first.data.is_null() || stride < row || end > first.max_size as usize {
                return Err(odd.into());
            }
            pixels.clear();
            pixels.reserve(row * height);
            for line in 0..height {
                pixels.extend_from_slice(std::slice::from_raw_parts(first.data.add(start + line * stride), row));
            }
            Place::Memory
        };
        Ok(Picture { size: format.size, taken, place })
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        // SAFETY: once the thread has stopped nobody else uses any of this. In the order PipeWire wants: the stream and
        // the connection before the context, the loop last. What the callbacks point to goes after the stream.
        unsafe {
            if !self.main.is_null() {
                (self.pw.pw_thread_loop_stop)(self.main);
            }
            if !self.stream.is_null() {
                (self.pw.pw_stream_destroy)(self.stream);
            }
            if !self.core.is_null() {
                (self.pw.pw_core_disconnect)(self.core);
            }
            if !self.context.is_null() {
                (self.pw.pw_context_destroy)(self.context);
            }
            if !self.main.is_null() {
                (self.pw.pw_thread_loop_destroy)(self.main);
            }
            if !self.inner.is_null() {
                drop(Box::from_raw(self.inner));
            }
            drop(Box::from_raw(self.hook));
        }
    }
}
