//! Checks the line Windows draws around a captured window, with test windows only.
//!
//!     outline
//!
//! A small test window lies on a larger one of a single colour. While the small one is captured, the pixels around its edge
//! are read from the screen into memory, with the outline on, off and on again. Only counts are printed, nothing is
//! saved. Reads nothing outside of the larger window.
#![cfg_attr(windows, allow(unsafe_code))]

#[cfg(not(windows))]
fn main() {
    println!("{}", wire_media::desktop::set_outline(false).unwrap_err());
}

#[cfg(windows)]
fn main() -> wire_media::video::Result<()> {
    windows_only::run()
}

#[cfg(windows)]
mod windows_only {
    use std::time::{Duration, Instant};

    use windows::Win32::Graphics::Gdi::{
        BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleBitmap, CreateCompatibleDC, DIB_RGB_COLORS,
        DeleteDC, DeleteObject, GetDC, GetDIBits, ReleaseDC, SRCCOPY, SelectObject,
    };
    use wire_media::desktop::{self, Target};
    use wire_media::software::Pixels;
    use wire_media::video::{Result, Settings};
    use wire_media::windows::gpu::Gpu;
    use wire_media::windows::window::{Screen, Window};

    const BACK: (i32, i32, u32, u32) = (200, 100, 1000, 800);
    const FRONT: (i32, i32, u32, u32) = (300, 200, 640, 480);
    /// Pixels on both sides of the edge.
    const AROUND: i32 = 12;

    fn fill(gpu: &Gpu, window: &Window, colour: u8, size: (u32, u32)) -> Result<Screen> {
        let mut screen = Screen::new(gpu, window)?;
        let data = vec![colour; (size.0 * size.1 * 4) as usize];
        let picture = gpu.picture(size)?;
        gpu.fill(
            &picture,
            Pixels { data: &data, stride: size.0 as usize * 4, width: size.0 as usize, height: size.1 as usize },
        )?;
        screen.show(gpu, window, &picture, 0)?;
        Ok(screen)
    }

    /// The part of the screen around the small window: blue, green, red, unused.
    fn read() -> Vec<[u8; 4]> {
        let (x, y) = (FRONT.0 - AROUND, FRONT.1 - AROUND);
        let (width, height) = (FRONT.2 as i32 + 2 * AROUND, FRONT.3 as i32 + 2 * AROUND);
        let mut pixels = vec![[0; 4]; (width * height) as usize];
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                ..Default::default()
            },
            ..Default::default()
        };
        // SAFETY: the vector has room for the size in the header, and every object is given back.
        unsafe {
            let screen = GetDC(None);
            let memory = CreateCompatibleDC(Some(screen));
            let bitmap = CreateCompatibleBitmap(screen, width, height);
            let before = SelectObject(memory, bitmap.into());
            let _ = BitBlt(memory, 0, 0, width, height, Some(screen), x, y, SRCCOPY | CAPTUREBLT);
            SelectObject(memory, before);
            let data = Some(pixels.as_mut_ptr().cast());
            GetDIBits(memory, bitmap, 0, height as u32, data, &mut info, DIB_RGB_COLORS);
            let _ = DeleteObject(bitmap.into());
            let _ = DeleteDC(memory);
            ReleaseDC(None, screen);
        }
        pixels
    }

    /// Pixels that are neither the colour of the one window nor of the other, and their average colour.
    fn count(pixels: &[[u8; 4]]) -> (usize, [usize; 3]) {
        let near = |pixel: &[u8; 4], grey: u8| pixel[..3].iter().all(|value| value.abs_diff(grey) <= 3);
        let odd: Vec<&[u8; 4]> = pixels.iter().filter(|pixel| !near(pixel, 40) && !near(pixel, 200)).collect();
        let average = |channel: usize| odd.iter().map(|p| usize::from(p[channel])).sum::<usize>() / odd.len().max(1);
        (odd.len(), [average(2), average(1), average(0)])
    }

    pub fn run() -> Result<()> {
        // For the same pixels as those of the screen.
        let back = Window::open_bare("WIRE TEST outline, back", (BACK.0, BACK.1), (BACK.2, BACK.3))?;
        let gpu = Gpu::open()?;
        let _back = fill(&gpu, &back, 40, (BACK.2, BACK.3))?;
        std::thread::sleep(Duration::from_millis(500));
        let front = Window::open_bare("WIRE TEST outline, front", (FRONT.0, FRONT.1), (FRONT.2, FRONT.3))?;
        let _front = fill(&gpu, &front, 200, (FRONT.2, FRONT.3))?;
        std::thread::sleep(Duration::from_millis(700));
        println!("not captured: {:?} odd pixels (count, average red green blue)", count(&read()));
        let windows = desktop::targets()?.windows;
        let shared = windows.into_iter().find(|window| window.title.contains("outline, front")).ok_or("no window")?;
        let settings = Settings { width: 640, height: 480, fps: 60, bitrate: 2_000_000, high_profile: true };
        let mut source = desktop::open_source(&Target::Window(shared.id), settings, false)?;
        for on in [true, false, true, false] {
            if let Err(problem) = desktop::set_outline(on) {
                println!("{problem}");
            }
            let (begin, mut coded) = (Instant::now(), 0);
            while begin.elapsed() < Duration::from_millis(1200) {
                coded += usize::from(source.next(Duration::from_millis(50))?.is_some());
            }
            let state = if desktop::outline() { "on" } else { "off" };
            println!("captured, outline {state}: {:?} odd pixels, {coded} pictures meanwhile", count(&read()));
        }
        drop(source);
        std::thread::sleep(Duration::from_millis(500));
        println!("ended: {:?} odd pixels", count(&read()));
        Ok(())
    }
}
