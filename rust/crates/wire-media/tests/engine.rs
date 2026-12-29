//! Who encodes a share: the CPU, or the video engine for those who asked for it. No graphics card has any part in this: both encoders are made up,
//! and the test plays the network.
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use tokio::sync::mpsc as tokio_mpsc;
use wire_media::clock::now_us;
use wire_media::quality::Wish;
use wire_media::session::{self, Event, OpenSource, Running};
use wire_media::transport::{Outgoing, Request};
use wire_media::video::{Encoded, Result, Settings, Source, fit};

const SCREEN: (u32, u32) = (1920, 1080);

/// What happened to a made-up encoder. True for the video engine.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Did {
    Open(bool, Settings),
    Change(bool, Settings),
    Keyframe(bool),
    Close(bool),
}

type Log = Arc<Mutex<Vec<(Instant, Did)>>>;

/// How the made-up video engine behaves.
#[derive(Clone, Copy, Default)]
struct Engine {
    missing: bool,
    begins_after: Duration,
    stops_after: Option<Duration>,
    /// The CPU cannot do it.
    alone: bool,
}

struct Fake {
    engine: bool,
    size: (u32, u32),
    settings: Settings,
    keyframe: bool,
    due: Instant,
    ends: Option<Instant>,
    log: Log,
}

fn fitted(size: (u32, u32), settings: Settings) -> Settings {
    let (width, height) = fit(size, (settings.width, settings.height));
    Settings { width, height, ..settings }
}

impl Fake {
    fn note(&self, did: Did) {
        self.log.lock().unwrap().push((Instant::now(), did));
    }
}

impl Drop for Fake {
    fn drop(&mut self) {
        self.note(Did::Close(self.engine));
    }
}

impl Source for Fake {
    fn next(&mut self, _: Duration) -> Result<Option<Encoded>> {
        if self.ends.is_some_and(|at| at <= Instant::now()) {
            return Err("the window has a new size".into());
        }
        std::thread::sleep(self.due.saturating_duration_since(Instant::now()));
        self.due = Instant::now() + Duration::from_secs(1) / self.settings.fps;
        let keyframe = std::mem::replace(&mut self.keyframe, false);
        Ok(Some(Encoded { data: vec![u8::from(self.engine)], keyframe, taken: now_us() }))
    }
    fn want_keyframe(&mut self) {
        self.note(Did::Keyframe(self.engine));
        self.keyframe = true;
    }
    fn change(&mut self, settings: Settings) -> Result<()> {
        let settings = fitted(self.size, settings);
        self.note(Did::Change(self.engine, settings));
        self.keyframe |= self.engine || (settings.width, settings.fps) != (self.settings.width, self.settings.fps);
        self.settings = settings;
        Ok(())
    }
    fn settings(&self) -> Settings {
        self.settings
    }
    fn software(&self) -> bool {
        !self.engine
    }
    fn cost(&self) -> Duration {
        if self.engine { Duration::ZERO } else { Duration::from_millis(5) }
    }
    fn engine(&self) -> &'static str {
        if self.engine { "GPU (made up)" } else { "CPU (made up)" }
    }
}

struct Share {
    running: Option<Running>,
    requests: tokio_mpsc::UnboundedSender<Request>,
    pictures: tokio_mpsc::Receiver<Encoded>,
    events: mpsc::Receiver<Event>,
    log: Log,
}

fn share(size: (u32, u32), engine: Engine, asked_for: bool) -> Share {
    let log = Log::default();
    let inside = log.clone();
    let open: OpenSource = Arc::new(move |settings, software, _| {
        let settings = fitted(size, settings);
        if software && engine.alone {
            return Err("no codec".into());
        }
        inside.lock().unwrap().push((Instant::now(), Did::Open(!software, settings)));
        let works = !software && !engine.missing;
        if works {
            std::thread::sleep(engine.begins_after);
        }
        let ends = engine.stops_after.filter(|_| works).map(|after| Instant::now() + after);
        let (due, log) = (Instant::now(), inside.clone());
        Ok(Box::new(Fake { engine: works, size, settings, keyframe: true, due, ends, log }))
    });
    let (to_network, pictures) = tokio_mpsc::channel(2);
    let (requests, asked) = tokio_mpsc::unbounded_channel();
    let link = Outgoing {
        pictures: to_network,
        sound: tokio_mpsc::channel(1).0,
        requests: asked,
        high_profile: true,
        start: 1_000_000,
        far: Arc::default(),
    };
    let (tell, events) = mpsc::channel();
    let running =
        session::send(link, open, Wish::default(), size, asked_for, Arc::new(move |event| drop(tell.send(event))));
    requests.send(Request::Connected).unwrap();
    Share { running: Some(running), requests, pictures, events, log }
}

/// What the viewer gets, for some time: longest gap in ms, and when the video engine made the first and the last picture.
#[derive(Debug, Default)]
struct Got {
    longest: u128,
    engine: Option<u128>,
    cpu: Option<u128>,
    cpu_last: Option<u128>,
    engine_last: Option<u128>,
}

impl Share {
    fn bitrate(&self, megabits: f64) {
        self.requests.send(Request::Bitrate((megabits * 1e6) as u32)).unwrap();
    }

    /// The network gets better as on a good line: 8 Mbit/s after 1.7 s.
    fn climb(&mut self) -> Got {
        let start = Instant::now();
        let mut got = Got::default();
        for (at, megabits) in [(300, 2.0), (1000, 4.0), (1700, 8.0), (2400, 16.0), (3100, 20.0), (3600, 20.0)] {
            self.watch(start, at, &mut got);
            self.bitrate(megabits);
        }
        got
    }

    fn during(&mut self, ms: u64) -> Got {
        let mut got = Got::default();
        self.watch(Instant::now(), ms, &mut got);
        got
    }

    /// Checks what always has to be true.
    fn watch(&mut self, start: Instant, until: u64, got: &mut Got) {
        let mut last = Instant::now();
        let mut before: Option<(u8, i64)> = None;
        while start.elapsed() < Duration::from_millis(until) {
            let Ok(picture) = self.pictures.try_recv() else {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            };
            got.longest = got.longest.max(last.elapsed().as_millis());
            last = Instant::now();
            let who = picture.data[0];
            if let Some((old, taken)) = before {
                assert!(picture.taken > taken, "time goes back");
                assert!(old == who || picture.keyframe, "another encoder without a keyframe");
            }
            before = Some((who, picture.taken));
            let now = start.elapsed().as_millis();
            let (first, last) =
                if who == 1 { (&mut got.engine, &mut got.engine_last) } else { (&mut got.cpu, &mut got.cpu_last) };
            first.get_or_insert(now);
            *last = Some(now);
        }
        got.longest = got.longest.max(last.elapsed().as_millis());
    }

    fn log(&self) -> Vec<Did> {
        self.log.lock().unwrap().iter().map(|(_, did)| *did).collect()
    }

    fn opened(&self, engine: bool) -> usize {
        self.log().iter().filter(|did| matches!(did, Did::Open(who, _) if *who == engine)).count()
    }

    /// Ends the share: nothing may stay open, and the video engine was never asked for something small.
    fn end(mut self) -> Vec<Did> {
        drop(self.running.take());
        let log = self.log();
        let count = |wanted: fn(&Did) -> bool| log.iter().filter(|did| wanted(did)).count();
        let (opened, closed) = (count(|did| matches!(did, Did::Open(..))), count(|did| matches!(did, Did::Close(_))));
        assert_eq!(opened, closed, "{log:?}");
        for did in &log {
            if let Did::Open(true, settings) | Did::Change(true, settings) = did {
                let enough = settings.bitrate >= 3_000_000 && settings.width * settings.height >= 800_000;
                assert!(enough, "the video engine was asked for {settings:?}");
            }
        }
        log
    }
}

#[test]
fn nobody_gets_the_video_engine_without_asking_for_it() {
    let mut share = share(SCREEN, Engine::default(), false);
    let got = share.climb();
    assert!(got.cpu.unwrap() < 300 && got.engine.is_none() && got.longest < 200, "{got:?}");
    assert!(share.during(4000).engine.is_none());
    assert_eq!((share.opened(true), share.opened(false)), (0, 1));
    let settings = share.running.as_ref().unwrap().report().settings.unwrap();
    assert_eq!((settings.width, settings.height), (1920, 1080), "5 ms per picture are enough for that: {settings:?}");
    share.end();
}

#[test]
fn also_a_missing_codec_does_not_bring_the_video_engine() {
    let mut share = share(SCREEN, Engine { alone: true, ..Engine::default() }, false);
    assert!(share.during(1500).engine.is_none());
    assert_eq!(share.opened(true), 0);
    assert_eq!(share.events.try_iter().last(), Some(Event::Ended(Some("no codec".into()))));
}

#[test]
fn whoever_asked_for_the_video_engine_has_it_from_the_beginning() {
    let mut share = share(SCREEN, Engine::default(), true);
    let got = share.climb();
    assert!(got.engine.unwrap() < 300 && got.cpu.is_none(), "{got:?}");
    let settings = share.running.as_ref().unwrap().report().settings.unwrap();
    assert_eq!((settings.width, settings.height, settings.fps, settings.bitrate), (1920, 1080, 60, 20_000_000));
    share.end();
}

#[test]
fn a_line_that_stays_weak_gets_the_cpu_for_the_rest_of_the_share() {
    let mut share = share(SCREEN, Engine::default(), true);
    share.climb();
    share.bitrate(1.2);
    let got = share.during(7000);
    println!("{got:?}");
    assert!((4900..6000).contains(&got.cpu.unwrap()) && got.longest < 300, "{got:?}");
    share.bitrate(20.0);
    assert!(share.during(3000).engine.is_none());
    assert_eq!(share.opened(true), 1);
    share.end();
}

#[test]
fn a_computer_without_a_video_engine_uses_the_cpu_and_looks_only_once() {
    let mut share = share(SCREEN, Engine { missing: true, ..Engine::default() }, true);
    let got = share.climb();
    assert!(got.cpu.unwrap() < 500 && got.engine.is_none(), "{got:?}");
    assert_eq!(share.opened(true), 1);
    share.end();
}

#[test]
fn small_windows_are_no_work_for_the_video_engine() {
    let mut share = share((900, 600), Engine::default(), true);
    assert!(share.climb().engine.is_none());
    assert_eq!(share.opened(true), 0);
    share.end();
}
