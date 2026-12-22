//! The clock that pictures are marked with.

/// CLOCK_MONOTONIC in microseconds, the clock of the compositor and the camera driver.
#[cfg(unix)]
pub fn now_us() -> i64 {
    let time = rustix::time::clock_gettime(rustix::time::ClockId::Monotonic);
    time.tv_sec * 1_000_000 + time.tv_nsec / 1000
}

/// Microseconds since the first call.
#[cfg(not(unix))]
pub fn now_us() -> i64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START.get_or_init(std::time::Instant::now).elapsed().as_micros() as i64
}
