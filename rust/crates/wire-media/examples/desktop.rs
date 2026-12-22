//! desktop list
//! desktop monitor|window <number or part of the title> <seconds>
//!
//! Captures and encodes through the same code as `/share`, on any system, decodes again and prints speed and the
//! average colour of the last picture; with a testcard also its pictures and their age. Pictures are thrown away.
use std::time::{Duration, Instant};

use wire_media::clock::{cpu_us, now_us};
use wire_media::desktop::{Target, open_source, size, targets};
use wire_media::software::SoftDecoder;
use wire_media::stamp;
use wire_media::video::{Result, Settings};

fn main() -> Result<()> {
    let words: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    let targets = targets()?;
    let (target, seconds) = match words[..] {
        ["monitor", number, seconds] => {
            let index = number.parse::<usize>().map_err(|error| error.to_string())?;
            (Target::Monitor(targets.monitors.get(index - 1).ok_or("no such monitor")?.clone()), seconds)
        }
        ["window", title, seconds] => {
            let window = targets.windows.iter().find(|window| window.title.contains(title)).ok_or("no such window")?;
            (Target::Window(window.id.clone()), seconds)
        }
        _ => {
            println!("monitors: {:?}, {} windows", targets.monitors, targets.windows.len());
            return Ok(());
        }
    };
    let limit = Duration::from_secs(seconds.parse().map_err(|_| "seconds?")?);
    println!("original: {:?}", size(&target)?);
    let fps = std::env::var("FPS").map_or(30, |fps| fps.parse().expect("a number"));
    let side = |name, usual| std::env::var(name).map_or(usual, |side| side.parse().expect("a number"));
    let settings = Settings {
        width: side("WIDTH", 1920),
        height: side("HEIGHT", 1440),
        fps,
        bitrate: 12_000_000,
        high_profile: true,
    };
    let mut source = open_source(&target, settings, false)?;
    let mut decoder = SoftDecoder::new()?;
    let (mut taken, mut bytes, mut colour, mut spare) = (Vec::new(), 0, [0; 3], None);
    let decode = std::env::var("DECODE").map_or(true, |word| word != "0");
    let (mut stamps, mut ages, mut latencies) = (Vec::new(), Vec::new(), Vec::new());
    let start = Instant::now();
    let cpu = cpu_us();
    while start.elapsed() < limit {
        let Some(picture) = source.next(Duration::from_millis(100))? else { continue };
        taken.push(picture.taken);
        let ready = now_us();
        latencies.push(ready - picture.taken);
        // Decoding takes its time too; DECODE=0 measures the speed without it.
        if !decode {
            bytes += picture.data.len();
            continue;
        }
        bytes += picture.data.len();
        if let Some(decoded) = decoder.decode(&picture.data, spare.take())? {
            if let Some(stamp) = stamp::read_pixels(&decoded.data, decoded.width * 4, decoded.width) {
                stamps.push(stamp);
                ages.push(ready / 1000 - i64::from(stamp));
            }
            let pixels = decoded.width * decoded.height;
            let sum = |c: usize| decoded.data.iter().skip(c).step_by(4).map(|value| usize::from(*value)).sum::<usize>();
            colour = [sum(0) / pixels, sum(1) / pixels, sum(2) / pixels];
            spare = Some(decoded);
        }
    }
    let gap = taken.windows(2).map(|pair| pair[1] - pair[0]).max().unwrap_or(0);
    let seconds = start.elapsed().as_secs_f64();
    println!(
        "{:.1} pictures per second, longest gap {:.0} ms, {:.1} ms CPU each, {:.1} Mbit/s, {:?}, average blue, green, red {colour:?}",
        taken.len() as f64 / seconds,
        gap as f64 / 1000.0,
        source.cost().as_secs_f64() * 1000.0,
        bytes as f64 * 8.0 / 1e6 / seconds,
        source.settings(),
    );
    println!(
        "engine: {}, CPU {:.1} % of a core with decoding",
        source.engine(),
        (cpu_us() - cpu) as f64 / 1e4 / seconds
    );
    latencies.sort_unstable();
    let latency = |share: usize| latencies.get(latencies.len() * share / 100).map_or(0.0, |us| *us as f64 / 1000.0);
    println!("captured to encoded {:.1} ms (p95 {:.1})", latency(50), latency(95));
    let read = stamps.len();
    stamps.dedup();
    ages.sort_unstable();
    if let (Some(typical), Some(late)) = (ages.get(ages.len() / 2), ages.get(ages.len() * 95 / 100)) {
        let gap = stamps.windows(2).map(|pair| pair[1].saturating_sub(pair[0])).max().unwrap_or(0);
        println!(
            "{read} of {} stamps read, {:.1} different test pictures per second, longest gap {gap} ms, drawn to encoded {typical} ms (p95 {late})",
            taken.len(),
            stamps.len() as f64 / seconds
        );
    }
    let closing = Instant::now();
    drop(source);
    println!("ended after {} ms", closing.elapsed().as_millis());
    Ok(())
}
