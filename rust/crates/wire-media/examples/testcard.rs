//! Moving test picture, 1920x1080, with the time drawn into its corner (see `wire_media::stamp`).
//!
//!     testcard <title> [<fps>]
//!
//! Draws when the compositor asks for a picture, like most programs. With a number it draws that
//! often whether or not anyone looks, like a game without vsync. Use 120 to measure a share at 60: two clocks
//! of 60 drift apart, and the same picture is then taken twice.
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::time::Duration;

use wire_media::linux::gpu::{Result, now_us};
use wire_media::linux::window::Window;
use wire_media::stamp;

const WIDTH: usize = 1920;
const HEIGHT: usize = 1080;
const STRIDE: usize = WIDTH * 4;
const STAMP_STRIDE: usize = stamp::WIDTH * 4;

/// Three screens high: text-like speckle, gradients and hard edges.
fn scenery() -> Vec<u8> {
    let mut noise = 0x1234_5678_u32;
    let mut pixels = Vec::with_capacity(STRIDE * HEIGHT * 3);
    for y in 0..HEIGHT * 3 {
        for x in 0..WIDTH {
            if x % 3 == 0 {
                noise = noise.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            }
            let line = y % 18 < 11 && (x / 400 + y / 300) % 2 == 0;
            let colour = if line && noise >> 30 == 0 {
                [230, 235, 240, 0]
            } else if (x / 160 + y / 160) % 5 == 0 {
                [(x * 255 / WIDTH) as u8, (y / 13) as u8, 160, 0]
            } else {
                [46, 34, 30, 0]
            };
            pixels.extend(colour);
        }
    }
    pixels
}

fn main() -> Result<()> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let title = arguments.first().map_or("wire-rs testcard", String::as_str);
    let free: Option<i64> = arguments.get(1).map(|word| word.parse().expect("a number"));
    let interval = 1_000_000 / free.unwrap_or(60);
    let mut window = Window::open(title, "wire-rs-test", (1536, 864))?;
    // The scenery is handed over once and only moved, so the test does not slow down the desktop.
    let file = |bytes: &[u8]| {
        let flags = rustix::fs::MemfdFlags::CLOEXEC;
        let file = File::from(rustix::fs::memfd_create("testcard", flags).map_err(|e| e.to_string())?);
        file.write_all_at(bytes, 0).map_err(|e| e.to_string())?;
        Ok::<_, String>(file)
    };
    let scenery = window.import_file(&file(&scenery())?, (WIDTH as i32, HEIGHT as i32 * 3), 1, 0).remove(0);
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
