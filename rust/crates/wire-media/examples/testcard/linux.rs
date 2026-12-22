use std::fs::File;
use std::os::unix::fs::FileExt;
use std::time::Duration;

use wire_media::linux::gpu::{Result, now_us};
use wire_media::linux::window::Window;
use wire_media::stamp;

use super::{HEIGHT, WIDTH};

const STAMP_STRIDE: usize = stamp::WIDTH * 4;

pub fn run(title: &str, free: Option<i64>, scenery: &[u8]) -> Result<()> {
    let interval = 1_000_000 / free.unwrap_or(60);
    let mut window = Window::open(title, "wire-rs-test", (1536, 864))?;
    // The scenery is handed over once and only moved, so the test does not slow down the desktop.
    let file = |bytes: &[u8]| {
        let flags = rustix::fs::MemfdFlags::CLOEXEC;
        let file = File::from(rustix::fs::memfd_create("testcard", flags).map_err(|e| e.to_string())?);
        file.write_all_at(bytes, 0).map_err(|e| e.to_string())?;
        Ok::<_, String>(file)
    };
    let scenery = window.import_file(&file(scenery)?, (WIDTH as i32, HEIGHT as i32 * 3), 1, 0).remove(0);
    const STAMPS: usize = 8;
    let stamp_bytes = STAMP_STRIDE * stamp::ROWS;
    let stamp_file = file(&vec![0; stamp_bytes * STAMPS])?;
    let stamp_size = (stamp::WIDTH as i32, stamp::ROWS as i32);
    let stamps = window.import_file(&stamp_file, stamp_size, STAMPS, 0);
    let overlay = window.overlay(stamp_size, 1536.0 / WIDTH as f64);
    let mut due = now_us();
    let mut count = 0;
    while !window.closed() {
        due = (due + interval).max(now_us() - interval);
        let left = Duration::from_micros((due - now_us()).max(0) as u64);
        window.wait(left, |_| false)?;
        if free.is_none() {
            window.wait(Duration::from_secs(1), Window::ready)?;
            if !window.ready() {
                continue;
            }
        }
        window.released();
        window.shown();
        let mut pixels = vec![0; stamp_bytes];
        stamp::draw(&mut pixels, STAMP_STRIDE, (now_us() / 1000) as u32);
        let slot = count % STAMPS;
        stamp_file.write_all_at(&pixels, (slot * stamp_bytes) as u64).map_err(|e| e.to_string())?;
        overlay.set(&stamps[slot]);
        let top = count * 6 % (HEIGHT * 2);
        window.show_rows(&scenery, WIDTH as u32, top as u32, HEIGHT as u32, count as u64)?;
        count += 1;
    }
    Ok(())
}
