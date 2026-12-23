//! camera list
//! camera run <number> <seconds> [WIDTHxHEIGHT]   switches this camera on for that time, 10 seconds at most
//!
//! The way of `/camera`, on any system. Prints speed, size and how bright the pictures are, and how long it takes to switch the
//! camera on and off. No picture is kept or shown. WIRE_DEBUG=1 tells which mode was chosen; GPU=0 encodes on the processor.
use std::time::{Duration, Instant};

use wire_media::clock::{cpu_us, now_us};
use wire_media::desktop::{cameras, open_camera};
use wire_media::software::SoftDecoder;
use wire_media::video::{Result, Settings};

fn main() -> Result<()> {
    let words: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let cameras = cameras();
    let (number, seconds, size) = match words[..] {
        ["run", number, seconds] => (number, seconds, "1280x720"),
        ["run", number, seconds, size] => (number, seconds, size),
        _ => {
            for (number, camera) in cameras.iter().enumerate() {
                println!("{}. {}", number + 1, camera.name);
            }
            println!("{} cameras", cameras.len());
            return Ok(());
        }
    };
    let number: usize = number.parse().map_err(|_| "which one?")?;
    let camera = cameras.get(number.wrapping_sub(1)).ok_or("no such camera")?;
    let limit = Duration::from_secs(seconds.parse::<u64>().map_err(|_| "seconds?")?.min(10));
    let (width, height) = size.split_once('x').ok_or("size?")?;
    let side = |text: &str| text.parse::<u32>().map_err(|_| "size?".to_owned());
    let settings =
        Settings { width: side(width)?, height: side(height)?, fps: 30, bitrate: 2_500_000, high_profile: true };
    let mut decoder = SoftDecoder::new()?;
    let software = std::env::var("GPU").is_ok_and(|word| word == "0");
    let opening = Instant::now();
    let mut source = open_camera(&camera.id, settings, software)?;
    println!("opened after {} ms", opening.elapsed().as_millis());
    let (mut taken, mut bright, mut ages, mut bytes, mut changed) = (Vec::new(), Vec::new(), Vec::new(), 0, 0);
    let (mut start, mut cpu, mut before, mut spare) = (None, 0, Vec::new(), None);
    while start.map_or(opening.elapsed() < Duration::from_secs(10), |start: Instant| start.elapsed() < limit) {
        let Some(picture) = source.next(Duration::from_millis(100))? else { continue };
        ages.push(now_us() - picture.taken);
        if start.is_none() {
            println!("first picture after {} ms, by the {}", opening.elapsed().as_millis(), source.engine());
            (start, cpu) = (Some(Instant::now()), cpu_us());
        }
        taken.push(picture.taken);
        bytes += picture.data.len();
        if let Some(decoded) = decoder.decode(&picture.data, spare.take())? {
            // A coarse look is enough: the average of green, and of 64 parts to see whether anything moves.
            let green: Vec<usize> =
                decoded.data.iter().skip(1).step_by(4 * 7).map(|value| usize::from(*value)).collect();
            let parts: Vec<usize> = green
                .chunks(green.len().div_ceil(64))
                .map(|part| part.iter().sum::<usize>() * 16 / part.len())
                .collect();
            changed += usize::from(parts != before);
            before = parts;
            bright.push(green.iter().sum::<usize>() / green.len());
            spare = Some(decoded);
        }
    }
    let start = start.ok_or("no picture within 10 seconds")?;
    let time = start.elapsed().as_secs_f64();
    let gap = taken.windows(2).map(|pair| pair[1] - pair[0]).max().unwrap_or(0);
    ages.sort_unstable();
    println!(
        "{:?}: {:.1} pictures per second, longest gap {:.0} ms, {:.1} Mbit/s, {:.1} ms from the camera to encoded, CPU {:.0} % of a core with decoding",
        source.settings(),
        taken.len() as f64 / time,
        gap as f64 / 1000.0,
        bytes as f64 * 8.0 / 1e6 / time,
        ages[ages.len() / 2] as f64 / 1000.0,
        (cpu_us() - cpu) as f64 / 1e4 / time,
    );
    println!(
        "brightness {:?} to {:?} of 255, {changed} of {} pictures differ from the one before",
        bright.iter().min().unwrap_or(&0),
        bright.iter().max().unwrap_or(&0),
        bright.len()
    );
    let closing = Instant::now();
    drop(source);
    println!("off after {} ms", closing.elapsed().as_millis());
    Ok(())
}
