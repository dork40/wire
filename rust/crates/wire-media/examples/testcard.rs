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
    let scenery = scenery();
    let flags = rustix::fs::MemfdFlags::CLOEXEC;
    let file = File::from(rustix::fs::memfd_create("testcard", flags).map_err(|e| e.to_string())?);
    let bytes = STRIDE * HEIGHT;
    let mut unused: Vec<usize> = (0..4).collect();
    file.set_len((bytes * unused.len()) as u64).map_err(|e| e.to_string())?;
    let buffers = window.import_file(&file, (WIDTH as i32, HEIGHT as i32), unused.len());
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
        unused.extend(window.released());
        window.shown();
        let Some(slot) = unused.pop() else { continue };
        let top = count * 6 % (HEIGHT * 2) * STRIDE;
        let mut first = scenery[top..top + stamp::ROWS * STRIDE].to_vec();
        stamp::draw(&mut first, STRIDE, (now_us() / 1000) as u32);
        let start = (slot * bytes) as u64;
        file.write_all_at(&first, start).map_err(|e| e.to_string())?;
        let rest = &scenery[top + first.len()..top + bytes];
        file.write_all_at(rest, start + first.len() as u64).map_err(|e| e.to_string())?;
        window.show(&buffers[slot], (WIDTH as u32, HEIGHT as u32), count as u64)?;
        count += 1;
    }
    Ok(())
}
