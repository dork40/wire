//! Two halves of a share for measuring, which find each other through files in a folder:
//!
//!     share send window|monitor <name> <fps> <Mbit/s> <seconds> <folder>
//!     share view <folder>
//!
//! With the testcard as the shared window the viewer reports what was really on the screen.
use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use wire_media::linux::gpu::{cpu_us, now_us};
use wire_media::linux::share::{ScreenSource, What};
use wire_media::linux::viewer::{GpuViewer, SoftViewer};
use wire_media::stamp;
use wire_media::transport::{self, Request};
use wire_media::video::{Result, Settings, Source, Viewer};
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
            let what = if kind == "window" { What::Window(name.into()) } else { What::Monitor(name.into()) };
            let numbers = [fps, mbit, seconds].map(|word| word.parse().expect("a number"));
            send(&runtime, &what, numbers, Path::new(folder))
        }
        ["view", folder] => view(&runtime, Path::new(folder)),
        _ => Err("see the top of examples/share.rs".into()),
    }
}

fn send(runtime: &tokio::runtime::Runtime, what: &What, [fps, mbit, seconds]: [u32; 3], folder: &Path) -> Result<()> {
    let bitrate = mbit * 1_000_000;
    let (pending, offer) = runtime.block_on(transport::offer(&IceServers::default(), bitrate))?;
    write(folder.join("offer"), &offer);
    let answer = read(folder.join("answer"));
    let mut link = runtime.block_on(async { pending.accept(&answer) })?;
    let mut source = ScreenSource::open(
        what,
        Settings { width: 1920, height: 1200, fps, bitrate, high_profile: link.high_profile },
        std::env::var_os("WIRE_SOFTWARE_VIDEO").is_some(),
    )?;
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

fn percentile(sorted: &[f64], share: usize) -> f64 {
    sorted.get(sorted.len().saturating_sub(1) * share / 100).copied().unwrap_or(0.0)
}

fn view(runtime: &tokio::runtime::Runtime, folder: &Path) -> Result<()> {
    let offer = read(folder.join("offer"));
    let title = std::env::var("WIRE_VIEW_TITLE").unwrap_or("wire-rs share".into());
    let stamps = Rc::new(RefCell::new(HashMap::new()));
    let plain = std::env::var_os("WIRE_VIEW_PLAIN").is_some();
    let seen = stamps.clone();
    let mut viewer: Box<dyn Viewer> = if std::env::var_os("WIRE_SOFTWARE_VIDEO").is_some() {
        let mut viewer = SoftViewer::open(&title)?;
        viewer.inspect(Box::new(move |picture, number| {
            let rows = picture.data.iter().take(picture.width * 4 * stamp::ROWS);
            let green: Vec<u8> = rows.skip(1).step_by(4).copied().collect();
            if let Some(value) = stamp::read(&green, picture.width, picture.width) {
                seen.borrow_mut().insert(number, value);
            }
        }));
        Box::new(viewer)
    } else {
        let mut viewer = GpuViewer::open(&title)?;
        if !plain {
            // Costs CPU: the picture is copied out of the GPU to read the stamp.
            viewer.inspect(Box::new(move |frame, number| {
                if let Ok((brightness, stride)) = frame.brightness(stamp::ROWS)
                    && let Some(value) = stamp::read(&brightness, stride, frame.size().0 as usize)
                {
                    seen.borrow_mut().insert(number, value);
                }
            }));
        }
        Box::new(viewer)
    };
    let (mut link, answer) = runtime.block_on(transport::answer(&offer, &IceServers::default()))?;
    write(folder.join("answer"), &answer);
    let mut shown = Vec::new();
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
                viewer.add(&picture)?;
            }
            Ok(None) => break,
            Err(_) => {}
        }
        viewer.idle(Duration::ZERO)?;
        shown.extend(viewer.shown());
    }
    let mut stats = transport::Stats::default();
    while let Ok(latest) = link.stats.try_recv() {
        stats = latest;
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
    let ages = sorted(news.iter().map(|(stamp, at)| *at as f64 / 1000.0 - f64::from(*stamp)).collect());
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
