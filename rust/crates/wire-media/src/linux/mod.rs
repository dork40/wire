//! Linux: ext-image-copy-capture, VA-API through FFmpeg, and a Wayland window.
pub mod gpu;
pub mod screen;
pub mod share;
pub mod viewer;
pub mod window;

use std::fs::File;
use std::time::{Duration, Instant};

use rustix::event::{PollFd, PollFlags, Timespec, poll};
use wayland_client::EventQueue;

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
                guard.read().map_err(|e| text(&e))?;
            }
            Err(rustix::io::Errno::INTR) => {}
            Err(error) => return Err(text(&error)),
        }
    }
}
