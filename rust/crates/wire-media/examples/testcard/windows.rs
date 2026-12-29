use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use wire_media::clock::now_us;
use wire_media::desktop::{Target, size, targets};
use wire_media::software::Pixels;
use wire_media::stamp;
use wire_media::video::Result;
use wire_media::windows::gpu::Gpu;
use wire_media::windows::window::{Screen, Window, wait_for_desktop};

use super::{HEIGHT, STRIDE, WIDTH};

/// Always draws by its own clock, 60 times a second when nothing else is asked for.
pub fn run(title: &str, free: Option<i64>, scenery: &[u8]) -> Result<()> {
    let interval = 1_000_000 / free.unwrap_or(60);
    // FULL=1 covers the main monitor in its own size. The pictures are scaled to that.
    let full = std::env::var_os("FULL").is_some();
    let (place, size) = match targets()?.monitors.first() {
        Some(name) if full => ((0, 0), size(&Target::Monitor(name.clone()))?),
        // Not at the edge, where the mouse pointer may rest and hide the stamp.
        _ => ((240, 120), (WIDTH as u32, HEIGHT as u32)),
    };
    let window = Window::open_bare(title, place, size)?;
    let gpu = Gpu::open()?;
    let mut screen = Screen::new(&gpu, &window)?;
    // The scenery is handed over once and only moved, so the test does not slow down the desktop.
    let high = gpu.picture((WIDTH as u32, HEIGHT as u32 * 3))?;
    gpu.fill(&high, Pixels { data: scenery, stride: STRIDE, width: WIDTH, height: HEIGHT * 3 })?;
    let whole = gpu.picture((WIDTH as u32, HEIGHT as u32))?;
    let small = gpu.picture((stamp::WIDTH as u32, stamp::ROWS as u32))?;
    let mut pixels = vec![0; stamp::WIDTH * 4 * stamp::ROWS];
    let (mut due, mut count) = (now_us(), 0);
    let (mut shown, mut said, mut before) = (0, now_us(), 0);
    let desktop = Arc::new(AtomicU32::new(0));
    let counter = desktop.clone();
    std::thread::spawn(move || {
        while wait_for_desktop() {
            counter.fetch_add(1, Ordering::Relaxed);
        }
    });
    while !window.closed() {
        due = (due + interval).max(now_us() - interval);
        std::thread::sleep(Duration::from_micros((due - now_us()).max(0) as u64));
        shown += usize::from(screen.shown().is_some());
        if now_us() - said > 5_000_000 {
            println!(
                "{:.1} per second drawn, {:.1} seen on the screen; the desktop is put together {:.1} times per second, monitor {:.1} Hz",
                (count - before) as f64 / 5.0,
                shown as f64 / 5.0,
                desktop.swap(0, Ordering::Relaxed) as f64 / 5.0,
                1e6 / window.refresh() as f64
            );
            (shown, said, before) = (0, now_us(), count);
        }
        if !screen.ready() {
            continue;
        }
        stamp::draw(&mut pixels, stamp::WIDTH * 4, (now_us() / 1000) as u32);
        gpu.fill(&small, Pixels { data: &pixels, stride: stamp::WIDTH * 4, width: stamp::WIDTH, height: stamp::ROWS })?;
        gpu.copy_rows(&high.texture, (count * 6 % (HEIGHT * 2)) as u32, &whole.texture, whole.size);
        gpu.copy_rows(&small.texture, 0, &whole.texture, small.size);
        screen.show(&gpu, &window, &whole, count as u64)?;
        count += 1;
    }
    Ok(())
}
