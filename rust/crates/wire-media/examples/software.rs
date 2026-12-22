//! software <width> <height> <Mbit/s> [<seconds>]: how fast this computer scales, encodes and decodes on the CPU.
//! The source is a made-up 1920x1080 picture that scrolls like a web page or a game.
use std::time::{Duration, Instant};

use wire_media::software::{Pixels, SoftDecoder, SoftEncoder};
use wire_media::synthetic::Scenery;
use wire_media::video::{Result, Settings};

fn main() -> Result<()> {
    let words: Vec<u32> = std::env::args().skip(1).map(|word| word.parse().expect("a number")).collect();
    let [width, height, mbit, ref rest @ ..] = words[..] else {
        return Err("software <width> <height> <Mbit/s>".into());
    };
    let settings = Settings { width, height, fps: 30, bitrate: mbit * 1_000_000, high_profile: false };
    let scenery = Scenery::new(1920, 1080);
    let mut encoder = SoftEncoder::new(&settings)?;
    let mut decoder = SoftDecoder::new()?;
    let (mut encoding, mut decoding, mut bytes, mut reuse) = (Vec::new(), Vec::new(), 0, None);
    let end = Instant::now() + Duration::from_secs(rest.first().copied().unwrap_or(5).into());
    // STEP=977 makes every picture different from the last, the worst case.
    let step = std::env::var("STEP").map_or(6, |step| step.parse().expect("a number"));
    let (mut number, mut left_out) = (0, 0);
    while Instant::now() < end {
        let start = Instant::now();
        let data = scenery.at(number * step);
        let coded = encoder.encode(
            Pixels { data, stride: 1920 * 4, width: 1920, height: 1080 },
            false,
            number as i64 * 33_333,
        )?;
        encoding.push(start.elapsed());
        number += 1;
        let Some(coded) = coded else {
            left_out += 1;
            continue;
        };
        bytes += coded.data.len();
        let start = Instant::now();
        reuse = decoder.decode(&coded.data, reuse)?;
        decoding.push(start.elapsed());
    }
    let show = |what: &str, list: &mut Vec<Duration>| {
        list.sort_unstable();
        let at = |share: usize| list[(list.len() - 1) * share / 100].as_secs_f64() * 1000.0;
        println!("{what}: median {:.1} ms, p95 {:.1}, worst {:.1}", at(50), at(95), at(100));
    };
    show("scale + encode", &mut encoding);
    show("decode + convert", &mut decoding);
    println!(
        "{:.1} Mbit/s at 30 fps, {left_out} of {number} pictures left out",
        bytes as f64 * 8.0 * 30.0 / 1e6 / number as f64
    );
    Ok(())
}
