//! linux-capture list
//! linux-capture monitor <name> <fps> <seconds>
//! linux-capture window <part of the title> <fps> <seconds>
//! linux-capture camera <device> <seconds>          switches the webcam on for that time
//!
//! Prints frame rate, CPU use and latency. Encoded frames are counted and thrown away.
mod gpu;
mod screen;

use std::time::Duration;

use gpu::{Camera, Encoder, Gpu, Result, Settings, cpu_us, now_us};
use screen::{Screen, Wanted};

const BITRATE: i64 = 20_000_000;

fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let result = match words[..] {
        ["list"] => list(),
        [kind @ ("monitor" | "window"), name, fps, seconds] => capture(kind, name, number(fps), number(seconds)),
        ["camera", device, seconds] => camera(device, number(seconds)),
        _ => Err("see the top of src/main.rs for the commands".into()),
    };
    if let Err(error) = result {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}

fn number(text: &str) -> u32 {
    text.parse().unwrap_or_else(|_| panic!("{text} is not a number"))
}

fn list() -> Result<()> {
    let screen = Screen::connect()?;
    println!("monitors: {:?}\nwindows: {}", screen.monitors(), screen.windows().len());
    Ok(())
}

/// The render node of the GPU with this device number.
fn render_node(device: u64) -> Result<String> {
    let same_gpu = |number: u64| std::fs::canonicalize(format!("/sys/dev/char/{}:{}/device", libc::major(number), libc::minor(number)));
    let wanted = same_gpu(device).map_err(|error| error.to_string())?;
    (128..144)
        .find(|minor| same_gpu(libc::makedev(226, *minor)).is_ok_and(|path| path == wanted))
        .map(|minor| format!("/dev/dri/renderD{minor}"))
        .ok_or("no render node for the compositor's GPU".into())
}

#[derive(Default)]
struct Report {
    latencies: Vec<i64>,
    encodes: Vec<i64>,
    shown: Vec<i64>,
    bytes: usize,
    keyframes: usize,
}

impl Report {
    fn print(mut self, what: &str, started: i64, cpu: i64) {
        let seconds = (now_us() - started) as f64 / 1e6;
        let cpu = (cpu_us() - cpu) as f64 / 1e4 / seconds;
        let gap = self.shown.windows(2).map(|pair| pair[1] - pair[0]).max().unwrap_or(0);
        let mut percentile = |list: fn(&mut Report) -> &mut Vec<i64>, share: usize| {
            let list = list(&mut self);
            list.sort_unstable();
            list.get(list.len().saturating_sub(1) * share / 100).map_or(0.0, |us| *us as f64 / 1000.0)
        };
        let latency = [50, 95].map(|share| percentile(|r| &mut r.latencies, share));
        let encode = [50, 95].map(|share| percentile(|r| &mut r.encodes, share));
        println!(
            "{what}: {:.1} fps, longest gap {:.1} ms, CPU {cpu:.1} % of one core, picture to encoded frame {:.1} ms (p95 {:.1}), \
             of that scale+encode {:.1} ms (p95 {:.1}), {:.1} Mbit/s, {} keyframes",
            self.shown.len() as f64 / seconds,
            gap as f64 / 1000.0,
            latency[0], latency[1], encode[0], encode[1],
            self.bytes as f64 * 8.0 / 1e6 / seconds,
            self.keyframes,
        );
    }

    fn add(&mut self, shown: i64, encode_started: i64, (bytes, keyframe): (usize, bool)) {
        let now = now_us();
        self.latencies.push(now - shown);
        self.encodes.push(now - encode_started);
        self.shown.push(shown);
        self.bytes += bytes;
        self.keyframes += usize::from(keyframe);
    }
}

fn capture(kind: &str, name: &str, fps: u32, seconds: u32) -> Result<()> {
    let mut screen = Screen::connect()?;
    let wanted = if kind == "monitor" { screen.select_monitor(name)? } else { screen.select_window(name)? };
    let Wanted { width, height, device, mut modifiers } = wanted;
    let node = render_node(device)?;
    let gpu = Gpu::open(&node)?;
    let images = gpu.images(width, height, &mut modifiers, 3)?;
    let modifier = images.planes(0)[0].modifier;
    println!("{width}x{height} on {node}, layout {modifier:#x}, {} plane(s)", images.planes(0).len());
    // H.264 needs even sizes; window sizes can be odd.
    let settings = Settings { width: width & !1, height: height & !1, fps, bitrate: BITRATE };
    let mut encoder = Encoder::for_images(&images, &settings)?;
    screen.use_images(&images);

    let interval = 1_000_000 / i64::from(fps);
    let (started, cpu) = (now_us(), cpu_us());
    let mut report = Report::default();
    let (mut index, mut due) = (0, started);
    screen.request(index)?;
    while now_us() - started < i64::from(seconds) * 1_000_000 {
        let shown = screen.wait()?;
        let current = index;
        index = (index + 1) % images.len();
        // The next request goes out before encoding, so capture and encoder overlap.
        due = (due + interval).max(now_us() - interval);
        let early = due - now_us();
        if early <= 0 {
            screen.request(index)?;
        }
        let encode_started = now_us();
        // A keyframe on demand in the middle: what a viewer asks for after losing packets.
        let keyframe = report.shown.len() == 100;
        report.add(shown, encode_started, encoder.encode(&images, current, keyframe)?);
        if early > 0 {
            std::thread::sleep(Duration::from_micros((due - now_us()).max(0) as u64));
            screen.request(index)?;
        }
    }
    report.print(kind, started, cpu);
    Ok(())
}

fn camera(device: &str, seconds: u32) -> Result<()> {
    if seconds > 10 {
        return Err("at most 10 seconds".into());
    }
    let gpu = Gpu::open("/dev/dri/renderD128")?;
    let opened = now_us();
    let mut camera = Camera::open(&gpu, device, "1280x720", 30)?;
    let (first, _) = camera.next()?;
    println!("camera on after {} ms", (now_us() - opened) / 1000);
    let settings = Settings { width: 1280, height: 720, fps: 30, bitrate: 4_000_000 };
    let mut encoder = camera.encoder(&first, &settings)?;
    drop(first);
    let (started, cpu) = (now_us(), cpu_us());
    let mut report = Report::default();
    while now_us() - started < i64::from(seconds) * 1_000_000 {
        let (picture, taken) = camera.next()?;
        let encode_started = now_us();
        report.add(taken, encode_started, encoder.encode_picture(&picture, false)?);
    }
    report.print("camera", started, cpu);
    drop(camera);
    println!("camera off");
    Ok(())
}
