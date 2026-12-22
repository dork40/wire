//! Linux: ext-image-copy-capture, VA-API through FFmpeg, and a Wayland window.
pub mod camera;
pub mod feed;
mod ffmpeg;
pub mod gpu;
mod layouts;
pub mod pipewire;
mod pipewire_library;
mod pod;
pub mod portal;
pub mod screen;
pub mod share;
pub mod viewer;
pub mod window;
pub mod x11;

use std::fs::File;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use wayland_client::EventQueue;
use wayland_client::backend::WaylandError;

/// Loads FFmpeg, which the video engine needs.
pub fn video_libraries() -> gpu::Result<()> {
    ffmpeg::load()
}

/// The graphics card that can encode, by trying it with a small picture.
pub fn engine() -> gpu::Result<String> {
    video_libraries()?;
    let settings = crate::video::Settings { width: 640, height: 360, fps: 30, bitrate: 1_000_000, high_profile: false };
    let mut problem = "there is no graphics card for programs".to_owned();
    for number in 128..144 {
        let node = format!("/dev/dri/renderD{number}");
        if !std::path::Path::new(&node).exists() {
            continue;
        }
        let tried = gpu::Gpu::open(&node)
            .and_then(|gpu| gpu.images(640, 360, &mut [0], 1))
            .and_then(|images| gpu::Encoder::for_images(&images, &settings).map(drop));
        match tried {
            Ok(()) => return Ok(format!("GPU (VA-API, {node})")),
            Err(error) => problem = error,
        }
    }
    Err(problem)
}

/// Memory that can be shared with the compositor.
fn memory_file(name: &str, size: usize) -> gpu::Result<File> {
    let file = rustix::fs::memfd_create(name, rustix::fs::MemfdFlags::CLOEXEC).map_err(|error| error.to_string())?;
    let file = File::from(file);
    file.set_len(size as u64).map_err(|error| error.to_string())?;
    Ok(file)
}

/// Handles Wayland events until `done` says so. Returns false when the time is up first.
fn wait_for_events<S: 'static>(
    queue: &mut EventQueue<S>,
    state: &mut S,
    limit: Duration,
    done: impl Fn(&S) -> bool,
) -> gpu::Result<bool> {
    let text = |error: &dyn std::fmt::Display| error.to_string();
    let deadline = Instant::now() + limit;
    loop {
        queue.dispatch_pending(state).map_err(|e| text(&e))?;
        if done(state) {
            return Ok(true);
        }
        queue.flush().map_err(|e| text(&e))?;
        let Some(guard) = queue.prepare_read() else { continue };
        let left = deadline.saturating_duration_since(Instant::now());
        let left = Timespec { tv_sec: left.as_secs() as i64, tv_nsec: left.subsec_nanos().into() };
        let ready = poll(&mut [PollFd::new(&guard.connection_fd(), PollFlags::IN)], Some(&left));
        match ready {
            Ok(0) => return Ok(false),
            Ok(_) => {
                match guard.read() {
                    // Another reader was faster, or it was a false alarm.
                    Err(WaylandError::Io(error)) if error.kind() == std::io::ErrorKind::WouldBlock => {}
                    result => drop(result.map_err(|e| text(&e))?),
                }
            }
            Err(rustix::io::Errno::INTR) => {}
            Err(error) => return Err(text(&error)),
        }
    }
}
