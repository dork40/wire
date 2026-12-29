//! The clock that pictures are marked with.

/// CLOCK_MONOTONIC in microseconds, the clock of the compositor and the camera driver.
#[cfg(unix)]
pub fn now_us() -> i64 {
    let time = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    time.tv_sec * 1_000_000 + time.tv_nsec / 1000
}

#[cfg(windows)]
pub use crate::windows::window::now_us;

/// Microseconds since the first call.
#[cfg(not(any(unix, windows)))]
pub fn now_us() -> i64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_micros() as i64
}

/// CPU time used by this process so far, in microseconds. For measuring.
#[cfg(target_os = "linux")]
pub use crate::linux::gpu::cpu_us;
#[cfg(windows)]
pub use crate::windows::window::cpu_us;
