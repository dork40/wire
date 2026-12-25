//! Moving test picture, 1920x1080, with the time drawn into its corner (see `wire_media::stamp`).
//!
//!     testcard <title> [<fps>]
//!
//! Draws when the desktop asks for a picture, like most programs. With a number it draws that
//! often whether or not anyone looks, like a game without vsync. Use 120 to measure a share at 60: two clocks
//! of 60 drift apart, and the same picture is then taken twice.
#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod system;
#[cfg(windows)]
#[path = "windows.rs"]
mod system;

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

fn main() -> wire_media::video::Result<()> {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let title = arguments.first().map_or("WIRE TEST card", String::as_str);
    system::run(title, arguments.get(1).map(|word| word.parse().expect("a number")), &scenery())
}
