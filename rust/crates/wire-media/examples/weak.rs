//! One share with made-up pictures through the whole sending side (automatic quality, CPU encoder), for a viewer that finds it through files:
//!
//!     weak <seconds> <folder> [<width>x<height>]   writes `offer`, reads `answer`; a size turns the automatic quality off
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use wire_media::quality::Wish;
use wire_media::session::{self, Event};
use wire_media::synthetic::MadeUp;
use wire_media::transport;
use wire_p2p::network::IceServers;

const SCREEN: (u32, u32) = (1920, 1080);

fn main() {
    let words: Vec<String> = std::env::args().skip(1).collect();
    let (seconds, folder) = (words[0].parse::<u64>().expect("seconds"), Path::new(&words[1]));
    let size = words.get(2).map(|size| size.split_once('x').expect("a size"));
    let size = size.map(|(width, height)| (width.parse().expect("a number"), height.parse().expect("a number")));
    let wish = Wish { size, fps: size.map(|_| 30), bitrate: None };
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(1).enable_all().build().unwrap();
    let (pending, offer) = runtime
        .block_on(transport::offer_carefully(&IceServers::default(), wish.highest_bitrate(SCREEN), false))
        .unwrap();
    std::fs::write(folder.join("offer.part"), offer).unwrap();
    std::fs::rename(folder.join("offer.part"), folder.join("offer")).unwrap();
    let answer = loop {
        if let Ok(answer) = std::fs::read_to_string(folder.join("answer")) {
            break answer;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let link = runtime.block_on(async { pending.accept(&answer) }).unwrap();
    let events = Arc::new(|event: Event| eprintln!("event {} {event:?}", wire_media::clock::now_us() / 1000));
    let open = Arc::new(|settings, _, _: &dyn Fn() -> bool| {
        MadeUp::open(SCREEN, settings).map(|source| Box::new(source) as Box<dyn wire_media::video::Source>)
    });
    let running = session::send(link, open, wish, SCREEN, false, events);
    std::thread::sleep(Duration::from_secs(seconds));
    let report = running.report();
    println!(
        "sender: {:.1} fps, longest gap {:.0} ms, far {:?}",
        report.total_fps, report.total_longest_gap_ms, report.far
    );
}
