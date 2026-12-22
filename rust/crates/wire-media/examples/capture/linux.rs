use std::time::{Duration, Instant};

use wire_media::desktop::{self, Target, open_camera};
use wire_media::linux::gpu::{Decoder, Encoded, Encoder, Gpu, Result, Settings, cpu_us, now_us, render_node};
use wire_media::linux::portal::{Chosen, Stream};
use wire_media::linux::screen::{Screen, Wanted};
use wire_media::linux::{feed, x11};
use wire_media::software::SoftDecoder;
use wire_media::stamp;
use wire_media::video::Source;

const BITRATE: u32 = 20_000_000;

pub fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = arguments.iter().map(String::as_str).collect();
    let result = match words[..] {
        ["list"] => list(),
        [kind @ ("monitor" | "window"), name, fps, seconds] => capture(kind, name, number(fps), number(seconds), false),
        // Also decodes and reads the testcard's stamp. Costs CPU, so not for measuring CPU.
        [kind @ ("monitor" | "window"), name, fps, seconds, "stamps"] => {
            capture(kind, name, number(fps), number(seconds), true)
        }
        ["portal", kind @ ("monitor" | "window"), way @ ("gpu" | "cpu"), seconds] => {
            portal(kind == "window", way == "cpu", number(seconds))
        }
        ["share", kind @ ("monitor" | "window"), seconds] => share(kind == "window", number(seconds)),
        ["cancel"] => cancel(),
        ["x11", part, way @ ("gpu" | "cpu"), seconds] => x11(part, way == "cpu", number(seconds)),
        ["node", way @ ("gpu" | "cpu"), seconds, node] => stream(number(node), way == "cpu", number(seconds)),
        ["camera", device, seconds] => camera(device, number(seconds)),
        _ => Err("see the top of examples/capture.rs for the commands".into()),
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

#[derive(Default)]
struct Report {
    /// Now, if not set.
    ended: Option<i64>,
    latencies: Vec<i64>,
    encodes: Vec<i64>,
    shown: Vec<i64>,
    bytes: usize,
    keyframes: usize,
    stamps: Vec<u32>,
}

impl Report {
    fn print(mut self, what: &str, started: i64, cpu: i64) {
        let seconds = (self.ended.unwrap_or_else(now_us) - started) as f64 / 1e6;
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
            latency[0],
            latency[1],
            encode[0],
            encode[1],
            self.bytes as f64 * 8.0 / 1e6 / seconds,
            self.keyframes,
        );
        self.stamps.dedup();
        if !self.stamps.is_empty() {
            let gap = self.stamps.windows(2).map(|pair| pair[1].saturating_sub(pair[0])).max().unwrap_or(0);
            println!(
                "  different test pictures: {:.1} per second, longest gap {gap} ms",
                self.stamps.len() as f64 / seconds
            );
        }
    }

    fn add(&mut self, shown: i64, encode_started: i64, picture: &Encoded) {
        let now = now_us();
        self.latencies.push(now - shown);
        self.encodes.push(now - encode_started);
        self.shown.push(shown);
        self.bytes += picture.data.len();
        self.keyframes += usize::from(picture.keyframe);
    }
}

fn capture(kind: &str, name: &str, fps: u32, seconds: u32, stamps: bool) -> Result<()> {
    let mut screen = Screen::connect()?;
    let wanted = if kind == "monitor" { screen.select_monitor(name)? } else { screen.select_window(name)? };
    let Wanted { width, height, device, mut modifiers, .. } = wanted;
    let node = render_node(device.ok_or("no GPU images")?)?;
    let gpu = Gpu::open(&node)?;
    let images = gpu.images(width, height, &mut modifiers, 3)?;
    let modifier = images.planes(0)[0].modifier;
    println!("{width}x{height} on {node}, layout {modifier:#x}, {} plane(s)", images.planes(0).len());
    // H.264 needs even sizes; window sizes can be odd.
    let settings = Settings { width: width & !1, height: height & !1, fps, bitrate: BITRATE, high_profile: true };
    let mut encoder = Encoder::for_images(&images, &settings)?;
    screen.use_images(&images)?;

    let interval = 1_000_000 / i64::from(fps);
    let (started, cpu) = (now_us(), cpu_us());
    // Python's viewer leaves a margin on scaled screens: WIRE_STAMP_WIDTH is the width of the picture in it.
    let stamp_width = std::env::var("WIRE_STAMP_WIDTH").ok().map(|width| width.parse::<usize>().expect("a number"));
    let mut decoder = Decoder::new(&gpu)?;
    let mut report = Report::default();
    let (mut index, mut due) = (0, started);
    screen.request(index)?;
    while now_us() - started < i64::from(seconds) * 1_000_000 {
        let Some(shown) = screen.wait(Duration::from_millis(200))? else { continue };
        let current = index;
        index = (index + 1) % images.count();
        // The next request goes out before encoding, so capture and encoder overlap.
        due = (due + interval).max(now_us() - interval);
        let early = due - now_us();
        if early <= 0 {
            screen.request(index)?;
        }
        let encode_started = now_us();
        // A keyframe on demand in the middle: what a viewer asks for after losing packets.
        let keyframe = report.shown.len() == 100;
        let picture = encoder.encode(&images, current, keyframe, shown)?;
        report.add(shown, encode_started, &picture);
        if stamps && let Some(decoded) = decoder.decode(&picture.data)? {
            let (brightness, stride) = decoded.brightness(stamp::ROWS)?;
            report.stamps.extend(stamp::read(&brightness, stride, stamp_width.unwrap_or(decoded.size().0 as usize)));
        }
        if early > 0 {
            std::thread::sleep(Duration::from_micros((due - now_us()).max(0) as u64));
            screen.request(index)?;
        }
    }
    report.print(kind, started, cpu);
    Ok(())
}

/// What the user picks in the dialog of the desktop, the way `/share` does it.
fn portal(window: bool, software: bool, seconds: u32) -> Result<()> {
    let chosen = Chosen::ask(window, &|| false)?;
    println!("{:?}", chosen.stream);
    let size = feed::size_of(&chosen)?;
    println!("pictures are {size:?}");
    let settings = Settings { width: 1920, height: 1080, fps: 60, bitrate: BITRATE, high_profile: true };
    watch(&mut feed::open(&chosen, settings, software)?, seconds)
}

/// The way of `/share`, whatever desktop this is: the first monitor or window.
fn share(window: bool, seconds: u32) -> Result<()> {
    let targets = desktop::targets()?;
    println!("{targets:?}");
    let first = if window {
        targets.windows.first().map(|window| Target::Window(window.id.clone()))
    } else {
        targets.monitors.first().map(|name| Target::Monitor(name.clone()))
    };
    let target = first.ok_or("nothing to share")?;
    println!("size {:?}, asks: {}", desktop::size(&target)?, desktop::asks(&target));
    let open = desktop::opener(target, false);
    let settings = Settings { width: 1920, height: 1080, fps: 60, bitrate: BITRATE, high_profile: true };
    // Again without the video engine, as after a failure. Nobody may be asked twice.
    for software in [false, true] {
        watch(&mut *open(settings, software, &|| false)?, seconds)?;
    }
    Ok(())
}

/// Gives up while the dialog of the desktop is open.
fn cancel() -> Result<()> {
    let begun = Instant::now();
    let stop = Duration::from_secs(3);
    let answer = Chosen::ask(true, &|| begun.elapsed() > stop).map(drop);
    println!("cancelled: {answer:?}, {:?} after the wish to stop", begun.elapsed().saturating_sub(stop));
    Ok(())
}

/// The window whose title contains `part`, or the first monitor for "monitor".
fn x11(part: &str, software: bool, seconds: u32) -> Result<()> {
    let (monitors, windows) = x11::targets()?;
    println!("{monitors:?}, {:?}", windows.iter().map(|w| (&w.id, &w.title, &w.app)).collect::<Vec<_>>());
    let what = if part == "monitor" {
        x11::What::Monitor(monitors.first().ok_or("no monitor")?.clone())
    } else {
        x11::What::window(&windows.iter().find(|window| window.title.contains(part)).ok_or("no such window")?.id)?
    };
    println!("size {:?}", x11::size_of(&what)?);
    let settings = Settings { width: 1920, height: 1080, fps: 60, bitrate: BITRATE, high_profile: true };
    watch(&mut feed::open_x11(what, settings, software)?, seconds)
}

/// A stream that somebody else has asked for, from the PipeWire of this user.
fn stream(node: u32, software: bool, seconds: u32) -> Result<()> {
    let folder = std::env::var("XDG_RUNTIME_DIR").map_err(|error| error.to_string())?;
    let remote = std::os::unix::net::UnixStream::connect(format!("{folder}/pipewire-0"));
    let remote = remote.map_err(|error| error.to_string())?.into();
    let stream = Stream { node, serial: None, size: None };
    let settings = Settings { width: 1920, height: 1080, fps: 60, bitrate: BITRATE, high_profile: true };
    watch(&mut feed::open_stream(remote, &stream, Default::default(), settings, software)?, seconds)
}

fn watch(source: &mut dyn Source, seconds: u32) -> Result<()> {
    // Decoding here takes longer than everything that is measured, so on a thread of its own.
    let (pictures, received) = std::sync::mpsc::channel::<Encoded>();
    let decoding = std::thread::spawn(move || {
        let mut decoder = SoftDecoder::new()?;
        let (mut stamps, mut size, mut late) = (Vec::new(), (0, 0), Vec::new());
        while let Ok(picture) = received.recv() {
            let Some(decoded) = decoder.decode(&picture.data, None)? else { continue };
            size = (decoded.width, decoded.height);
            // The testcard may have a border above it.
            let top = &decoded.data[..size.0 * 4 * (size.1 / 4)];
            let green: Vec<u8> = top.iter().skip(1).step_by(4).copied().collect();
            let row = |top: usize| stamp::read(&green[top * size.0..], size.0, size.0);
            if let Some(stamp) = (0..size.1 / 4).step_by(4).find_map(row) {
                stamps.push(stamp);
                late.push(picture.taken / 1000 - i64::from(stamp));
            }
        }
        late.sort_unstable();
        Ok::<_, String>((stamps, size, late.get(late.len() / 2).copied()))
    });
    let (started, cpu) = (now_us(), cpu_us());
    let mut report = Report::default();
    while now_us() - started < i64::from(seconds) * 1_000_000 {
        if report.shown.len() == 100 {
            source.want_keyframe();
        }
        let encode_started = now_us();
        let Some(picture) = source.next(Duration::from_millis(100))? else { continue };
        report.add(picture.taken, encode_started, &picture);
        let _ = pictures.send(picture);
    }
    drop(pictures);
    report.ended = Some(now_us());
    let engine = source.engine();
    let decoded = decoding.join().map_err(|_| "the decoder crashed")?;
    let (stamps, size, late) = decoded?;
    report.stamps = stamps;
    println!("{engine} sends {size:?}; program drew to desktop said drawn: {late:?} ms (median)");
    report.print("fed (CPU includes decoding)", started, cpu);
    Ok(())
}

fn camera(device: &str, seconds: u32) -> Result<()> {
    if seconds > 10 {
        return Err("at most 10 seconds".into());
    }
    let opened = now_us();
    let settings = Settings { width: 1280, height: 720, fps: 30, bitrate: 2_500_000, high_profile: true };
    let mut camera = open_camera(device, settings, false)?;
    let mut decoder = SoftDecoder::new()?;
    let (mut report, mut colours) = (Report::default(), [0; 3]);
    let (mut started, mut cpu) = (0, 0);
    while started == 0 || now_us() - started < i64::from(seconds) * 1_000_000 {
        let encode_started = now_us();
        let Some(picture) = camera.next(Duration::from_millis(100))? else { continue };
        if started == 0 {
            println!("first picture after {} ms, by the {}", (now_us() - opened) / 1000, camera.engine());
            (started, cpu) = (now_us(), cpu_us());
        }
        report.add(picture.taken, encode_started, &picture);
        // The average colour, to compare the GPU with the CPU. The picture itself is thrown away.
        if std::env::var_os("COLOURS").is_some()
            && let Some(decoded) = decoder.decode(&picture.data, None)?
        {
            let pixels = decoded.width * decoded.height;
            colours = [0, 1, 2]
                .map(|c| decoded.data.iter().skip(c).step_by(4).map(|v| usize::from(*v)).sum::<usize>() / pixels);
        }
    }
    report.print("camera", started, cpu);
    println!("average blue, green, red: {colours:?}, {:?}", camera.settings());
    drop(camera);
    println!("camera off");
    Ok(())
}
