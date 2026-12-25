//! Two halves of a share for measuring, which find each other through files in a folder:
//!
//!     share send window|monitor <name> <fps> <Mbit/s> <seconds> <folder>
//!     share view <folder>
//!
//! `made-up <width>x<height>` instead of a window sends pictures of our own through the video engine (Linux only).
//!
//!     share clock <own port> <address:port of the other computer>
//!
//!     share path <own port> <address:port> <Mbit/s> <seconds>   what the network does to plain packets
//!
//! `clock` tells how much the other clock is ahead, in ms. Run it on both sides at once, and give the
//! viewer the number it printed as CLOCK, or its "drawn to shown" compares two clocks. WIDTH and HEIGHT limit the picture.
//!
//! With the testcard as the shared window the viewer reports what was really on the screen.
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use wire_media::clock::{cpu_us, now_us};
use wire_media::desktop::{self, Target};
use wire_media::transport::{self, Request};
use wire_media::video::{Result, Settings, Source};
use wire_p2p::network::IceServers;

fn read(path: PathBuf) -> String {
    loop {
        if let Ok(text) = std::fs::read_to_string(&path) {
            return text;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn write(path: PathBuf, text: &str) {
    let temporary = path.with_extension("part");
    std::fs::write(&temporary, text).unwrap();
    std::fs::rename(temporary, path).unwrap();
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();
    // The network runs on its own thread; capture, encoder, decoder and window stay on this one.
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let words: Vec<String> = std::env::args().skip(1).collect();
    let words: Vec<&str> = words.iter().map(String::as_str).collect();
    match words[..] {
        ["send", kind, name, fps, mbit, seconds, folder] => {
            let what = if kind == "made-up" { Err(name) } else { Ok(target(kind, name)?) };
            let numbers = [fps, mbit, seconds].map(|word| word.parse().expect("a number"));
            send(&runtime, &what, numbers, Path::new(folder))
        }
        ["clock", port, other] => clock(port, other),
        ["path", port, other, mbit, seconds] => path(port, other, number(mbit), number(seconds)),
        ["view", folder] => view(&runtime, Path::new(folder)),
        _ => Err("see the top of examples/share.rs".into()),
    }
}

fn target(kind: &str, name: &str) -> Result<Target> {
    let targets = desktop::targets()?;
    if kind == "monitor" {
        let monitor = targets.monitors.into_iter().find(|monitor| monitor == name);
        return monitor.map(Target::Monitor).ok_or("no such monitor".into());
    }
    let window = targets.windows.into_iter().find(|window| window.title.contains(name));
    window.map(|window| Target::Window(window.id)).ok_or("no such window".into())
}

/// The size of made-up pictures stands in for a target.
type What<'a> = std::result::Result<Target, &'a str>;

fn open(what: &What<'_>, settings: Settings) -> Result<Box<dyn Source>> {
    match what {
        Ok(target) => desktop::open_source(target, settings, false),
        #[cfg(target_os = "linux")]
        Err(size) => {
            let (width, height) = size.split_once('x').ok_or("size?")?;
            wire_media::synthetic::open_on_gpu((number(width), number(height)), settings)
        }
        #[cfg(not(target_os = "linux"))]
        Err(_) => Err("only on Linux".into()),
    }
}

fn send(
    runtime: &tokio::runtime::Runtime,
    what: &What<'_>,
    [fps, mbit, seconds]: [u32; 3],
    folder: &Path,
) -> Result<()> {
    let bitrate = mbit * 1_000_000;
    let (pending, offer) = runtime.block_on(transport::offer(&IceServers::default(), bitrate, false))?;
    write(folder.join("offer"), &offer);
    let answer = read(folder.join("answer"));
    let mut link = runtime.block_on(async { pending.accept(&answer) })?;
    let side = |name, usual| std::env::var(name).map_or(usual, |side| side.parse().expect("a number"));
    let (width, height) = (side("WIDTH", 1920), side("HEIGHT", 1200));
    let settings = Settings { width, height, fps, bitrate, high_profile: link.high_profile };
    let mut source = open(what, settings)?;
    println!("sender: {} {:?}", source.engine(), source.settings());
    if link.requests.blocking_recv() != Some(Request::Connected) {
        return Err("no connection".into());
    }
    let (started, cpu) = (now_us(), cpu_us());
    let (mut pictures, mut bytes, mut keyframes, mut steps, mut taken) = (0_u64, 0, 0, Vec::new(), Vec::new());
    while now_us() - started < i64::from(seconds) * 1_000_000 {
        while let Ok(request) = link.requests.try_recv() {
            match request {
                Request::Bitrate(bitrate) => {
                    steps.push(f64::from(bitrate) / 1e6);
                    source.change(Settings { bitrate, ..source.settings() })?;
                }
                Request::Keyframe | Request::Connected => source.want_keyframe(),
            }
        }
        let Some(picture) = source.next(Duration::from_millis(100))? else { continue };
        pictures += 1;
        taken.push(picture.taken);
        bytes += picture.data.len();
        keyframes += u32::from(picture.keyframe);
        if link.pictures.blocking_send(picture).is_err() {
            println!("sender: the viewer left");
            break;
        }
    }
    let time = (now_us() - started) as f64 / 1e6;
    let first = taken.first().map_or(0, |first| (first - started) / 1000);
    let mut gaps: Vec<f64> = taken.windows(2).map(|pair| (pair[1] - pair[0]) as f64 / 1000.0).collect();
    gaps.sort_by(f64::total_cmp);
    println!(
        "sender: first picture after {first} ms, gaps p99 {:.0} ms, longest {:.0} ms",
        percentile(&gaps, 99),
        percentile(&gaps, 100)
    );
    println!(
        "sender: {:.1} fps, {:.1} Mbit/s, {keyframes} keyframes, CPU {:.1} % of a core, high profile {}, bitrate steps {steps:.1?}",
        pictures as f64 / time,
        bytes as f64 * 8.0 / 1e6 / time,
        (cpu_us() - cpu) as f64 / 1e4 / time,
        link.high_profile,
    );
    drop(link);
    std::thread::sleep(Duration::from_millis(300)); // let the goodbye out
    Ok(())
}

fn slow(what: &str, begin: i64) {
    let took = (now_us() - begin) / 1000;
    if took > 30 {
        eprintln!("{} {what} took {took} ms", now_us() / 1000);
    }
}

/// Both sides ask and answer. The answer with the shortest way tells the most about the other clock.
fn clock(port: &str, other: &str) -> Result<()> {
    let text = |error: std::io::Error| error.to_string();
    let socket = std::net::UdpSocket::bind(format!("0.0.0.0:{port}")).map_err(text)?;
    socket.set_read_timeout(Some(Duration::from_millis(5))).map_err(text)?;
    let (mut best, mut asked, begin) = ((i64::MAX, 0), 0, now_us());
    let mut data = [0; 24];
    while now_us() - begin < 6_000_000 {
        if now_us() - asked > 10_000 {
            asked = now_us();
            let _ = socket.send_to(&[asked.to_be_bytes(), [0; 8]].concat(), other);
        }
        let Ok((length, from)) = socket.recv_from(&mut data) else { continue };
        let number = |at: usize| i64::from_be_bytes(data[at..at + 8].try_into().unwrap());
        if length == 16 {
            let _ = socket.send_to(&[number(0).to_be_bytes(), now_us().to_be_bytes(), [0; 8]].concat(), from);
        } else if length == 24 {
            let trip = now_us() - number(0);
            best = best.min((trip, number(8) - number(0) - trip / 2));
        }
    }
    println!("{:.2} (round trip {:.2} ms)", best.1 as f64 / 1000.0, best.0 as f64 / 1000.0);
    Ok(())
}

fn number(word: &str) -> u32 {
    word.parse().expect("a number")
}

/// Sends packets evenly and looks at what comes from the other side: loss, and how much longer than usual they take.
fn path(port: &str, other: &str, mbit: u32, seconds: u32) -> Result<()> {
    const SIZE: usize = 1200;
    let text = |error: std::io::Error| error.to_string();
    let socket = std::net::UdpSocket::bind(format!("0.0.0.0:{port}")).map_err(text)?;
    let (receiver, begin) = (socket.try_clone().map_err(text)?, now_us());
    receiver.set_read_timeout(Some(Duration::from_millis(20))).map_err(text)?;
    let end = begin + i64::from(seconds) * 1_000_000;
    let reading = std::thread::spawn(move || {
        let (mut data, mut seen) = ([0; SIZE], Vec::new());
        while now_us() < end + 300_000 {
            if receiver.recv(&mut data).is_ok_and(|length| length == SIZE) {
                let number = |at: usize| i64::from_be_bytes(data[at..at + 8].try_into().unwrap());
                seen.push((number(0), now_us() - number(8), now_us()));
            }
        }
        seen
    });
    let mut sent = 0_i64;
    while now_us() < end {
        while sent < (now_us() - begin) * i64::from(mbit) / 8 / SIZE as i64 {
            let mut data = [0; SIZE];
            data[..8].copy_from_slice(&sent.to_be_bytes());
            data[8..16].copy_from_slice(&now_us().to_be_bytes());
            let _ = socket.send_to(&data, other);
            sent += 1;
        }
        std::thread::sleep(Duration::from_micros(300));
    }
    let seen = reading.join().map_err(|_| "reading failed")?;
    let first = seen.iter().map(|(number, ..)| *number).min().unwrap_or(0);
    let last = seen.iter().map(|(number, ..)| *number).max().unwrap_or(0);
    let mut late: Vec<f64> = seen.iter().map(|(_, delay, _)| *delay as f64 / 1000.0).collect();
    late.sort_by(f64::total_cmp);
    let usual = percentile(&late, 5);
    let mut gaps: Vec<f64> = seen.windows(2).map(|pair| (pair[1].2 - pair[0].2) as f64 / 1000.0).collect();
    gaps.sort_by(f64::total_cmp);
    println!(
        "received {}, lost {}, later than usual: median {:.1} ms, p99 {:.1}, worst {:.1}; gaps worst {:.1} ms, over 50 ms: {}",
        seen.len(),
        last - first + 1 - seen.len() as i64,
        percentile(&late, 50) - usual,
        percentile(&late, 99) - usual,
        percentile(&late, 100) - usual,
        percentile(&gaps, 100),
        gaps.iter().filter(|gap| **gap > 50.0).count()
    );
    Ok(())
}

fn percentile(sorted: &[f64], share: usize) -> f64 {
    sorted.get(sorted.len().saturating_sub(1) * share / 100).copied().unwrap_or(0.0)
}

fn view(runtime: &tokio::runtime::Runtime, folder: &Path) -> Result<()> {
    let offer = read(folder.join("offer"));
    let title = std::env::var("WIRE_VIEW_TITLE").unwrap_or("wire-rs share".into());
    let stamps = Rc::new(RefCell::new(HashMap::new()));
    let seen = stamps.clone();
    let mut viewer = if std::env::var_os("WIRE_VIEW_PLAIN").is_some() {
        desktop::open_viewer(&title, false, Default::default())?
    } else {
        desktop::open_measuring_viewer(&title, move |number, stamp| {
            seen.borrow_mut().insert(number, stamp);
        })?
    };
    let (mut link, answer) = runtime.block_on(transport::answer(&offer, &IceServers::default()))?;
    write(folder.join("answer"), &answer);
    let mut shown = Vec::new();
    let mut times = [Vec::new(), Vec::new()];
    let mut started = None;
    let mut cpu = 0;
    while !viewer.closed() {
        let wait = viewer.due().unwrap_or(Duration::MAX).min(Duration::from_millis(5));
        match runtime.block_on(async { tokio::time::timeout(wait, link.pictures.recv()).await }) {
            Ok(Some(picture)) => {
                started.get_or_insert_with(|| {
                    cpu = cpu_us();
                    now_us()
                });
                let begin = now_us();
                viewer.add(&picture)?;
                slow("decoding", begin);
                times[0].push((now_us() - begin) as f64 / 1000.0);
            }
            Ok(None) => break,
            Err(_) => {}
        }
        let begin = now_us();
        viewer.idle(Duration::ZERO)?;
        slow("showing", begin);
        times[1].push((now_us() - begin) as f64 / 1000.0);
        shown.extend(viewer.shown());
    }
    let mut stats = transport::Stats::default();
    while let Ok(latest) = link.stats.try_recv() {
        stats = latest;
    }
    for (what, mut times) in ["decoding", "showing"].into_iter().zip(times) {
        times.sort_by(f64::total_cmp);
        let at = |share| percentile(&times, share);
        println!("viewer: {what} median {:.1} ms, p95 {:.1}, worst {:.1}", at(50), at(95), at(100));
    }
    let started = started.ok_or("no picture arrived")?;
    let cpu = (cpu_us() - cpu) as f64 / 1e4 / ((now_us() - started) as f64 / 1e6);
    // The first second belongs to the connection.
    let stamps = stamps.borrow();
    let mut news: Vec<(u32, i64)> = Vec::new();
    for picture in shown.iter().filter(|picture| picture.at > started + 1_000_000) {
        if let Some(stamp) = stamps.get(&picture.picture)
            && news.last().is_none_or(|(last, _)| last != stamp)
        {
            news.push((*stamp, picture.at));
        }
    }
    let decoded: std::collections::HashSet<u32> = stamps.values().copied().collect();
    println!(
        "viewer: {} pictures decoded, {} different, {} reached the screen, {} replaced before that",
        stamps.len(),
        decoded.len(),
        shown.len(),
        viewer.skipped()
    );
    let time = news.last().zip(news.first()).map_or(1.0, |(last, first)| (last.1 - first.1) as f64 / 1e6);
    let sorted = |mut list: Vec<f64>| {
        list.sort_by(f64::total_cmp);
        list
    };
    let gaps = sorted(news.windows(2).map(|pair| (pair[1].1 - pair[0].1) as f64 / 1000.0).collect());
    let ahead: f64 = std::env::var("CLOCK").map_or(0.0, |ms| ms.parse().expect("a number"));
    let ages = sorted(news.iter().map(|(stamp, at)| *at as f64 / 1000.0 - f64::from(*stamp) + ahead).collect());
    println!(
        "viewer: {:.1} different pictures shown per second, gaps p99 {:.0} ms, longest {:.0} ms, over 100 ms: {}, \
         drawn to shown {:.0} ms (p95 {:.0}), CPU {cpu:.1} % of a core, {stats:?}",
        news.len().saturating_sub(1) as f64 / time,
        percentile(&gaps, 99),
        percentile(&gaps, 100),
        gaps.iter().filter(|gap| **gap > 100.0).count(),
        percentile(&ages, 50),
        percentile(&ages, 95),
    );
    Ok(())
}
