//! One running share, from the picture to the network or from the network to the window, on a thread of its own.
//! Capture, encoder, decoder and window never leave that thread.
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tokio::runtime::Handle;
use tokio::sync::mpsc::error::TryRecvError;
use tokio::time::timeout;

use crate::clock::now_us;
use crate::feedback::Far;
use crate::quality::{Quality, Wish};
use crate::transport::{Incoming, Outgoing, Request};
use crate::video::{Coding, Result, Settings, Source, Viewer};

/// How long the numbers in a report look back.
const WINDOW: i64 = 10_000_000;
/// A shared window that changes its size ends the capture. Opening it again gets the new size.
const REOPEN: usize = 5;
const REOPEN_WITHIN: Duration = Duration::from_secs(3);
/// Pictures in a row the video engine may refuse before the CPU takes over.
const REFUSED: usize = 3;

#[derive(Debug, PartialEq)]
pub enum Event {
    /// The first picture has been sent or shown. The text says what does the coding.
    Started(&'static str),
    /// The size or speed was adapted.
    Changed(Settings),
    /// Nothing follows. `None` when this side has ended it.
    Ended(Option<String>),
}

/// Numbers for people.
#[derive(Clone, Debug, Default)]
pub struct Report {
    pub engine: &'static str,
    pub settings: Option<Settings>,
    /// Pictures sent or really shown: per second, and the longest time without a new one, over the last seconds.
    pub fps: f64,
    pub longest_gap_ms: f64,
    /// Since the beginning, without the first second.
    pub total_fps: f64,
    pub total_longest_gap_ms: f64,
    pub total: u64,
    pub megabits: f64,
    /// Only when sending: what is known about the picture on the other side.
    pub far: Option<Far>,
}

#[derive(Default)]
struct Counter {
    recent: VecDeque<i64>,
    bytes: VecDeque<(i64, usize)>,
    first: Option<i64>,
    last: i64,
    longest: i64,
    count: u64,
    engine: &'static str,
    settings: Option<Settings>,
    far: Option<Arc<Mutex<Far>>>,
}

impl Counter {
    fn bytes(&mut self, bytes: usize) {
        let now = now_us();
        self.bytes.push_back((now, bytes));
        while self.bytes.front().is_some_and(|(old, _)| *old < now - WINDOW) {
            self.bytes.pop_front();
        }
    }

    fn add(&mut self, at: i64) {
        self.recent.push_back(at);
        while self.recent.front().is_some_and(|old| *old < at - WINDOW) {
            self.recent.pop_front();
        }
        // The first second belongs to the connection.
        if at - *self.first.get_or_insert(at) > 1_000_000 {
            if self.count > 0 {
                self.longest = self.longest.max(at - self.last);
            }
            self.count += 1;
        }
        self.last = at;
    }

    fn report(&self) -> Report {
        let span = |from: Option<i64>, to: i64| (to - from.unwrap_or(to)).max(1) as f64 / 1e6;
        let recent = span(self.recent.front().copied(), self.last);
        let gaps = self.recent.iter().zip(self.recent.iter().skip(1)).map(|(a, b)| b - a);
        Report {
            engine: self.engine,
            far: self.far.as_ref().map(|far| *far.lock().unwrap_or_else(PoisonError::into_inner)),
            settings: self.settings,
            fps: self.recent.len().saturating_sub(1) as f64 / recent,
            longest_gap_ms: gaps.max().unwrap_or(0) as f64 / 1000.0,
            total_fps: self.count as f64 / span(self.first.map(|first| first + 1_000_000), self.last).max(0.001),
            total_longest_gap_ms: self.longest as f64 / 1000.0,
            total: self.count,
            megabits: self.bytes.iter().map(|(_, bytes)| bytes * 8).sum::<usize>() as f64
                / 1e6
                / span(self.bytes.front().map(|(at, _)| *at), now_us()),
        }
    }
}

#[derive(Default)]
struct Shared {
    stop: AtomicBool,
    paused: AtomicBool,
    counter: Mutex<Counter>,
}

impl Shared {
    fn counter(&self) -> MutexGuard<'_, Counter> {
        self.counter.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }
}

/// Handle of a running share. Dropping it ends the share and waits until its screen, camera or window is released.
pub struct Running {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Running {
    fn start(work: impl FnOnce(&Shared) -> Result<Option<String>> + Send + 'static, events: Events) -> Running {
        let shared = Arc::new(Shared::default());
        let inside = shared.clone();
        let thread = std::thread::spawn(move || {
            let ended = work(&inside).unwrap_or_else(Some);
            events(Event::Ended(ended.filter(|_| !inside.stopped())));
        });
        Running { shared, thread: Some(thread) }
    }

    /// Freezes the picture on the other side.
    pub fn pause(&self, paused: bool) {
        self.shared.paused.store(paused, Ordering::Relaxed);
    }

    pub fn report(&self) -> Report {
        self.shared.counter().report()
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

pub type Events = Arc<dyn Fn(Event) + Send + Sync>;
/// Opens a screen, window or camera. The flag asks for encoding without the video engine. This may have to wait for the
/// user; the last argument says when to give up.
pub type OpenSource = Box<dyn Fn(Settings, bool, &dyn Fn() -> bool) -> Result<Box<dyn Source>> + Send>;
/// Opens a window. The flag asks for decoding without the video engine.
pub type OpenViewer = Box<dyn Fn(bool, Coding) -> Result<Box<dyn Viewer>> + Send>;

/// Starts sending once the viewer is connected. The screen or camera is not touched before.
pub fn send(link: Outgoing, open: OpenSource, wish: Wish, original: (u32, u32), events: Events) -> Running {
    let tell = events.clone();
    Running::start(move |shared| sending(shared, link, &open, wish, original, &tell), events)
}

fn sending(
    shared: &Shared,
    mut link: Outgoing,
    open: &OpenSource,
    wish: Wish,
    original: (u32, u32),
    events: &Events,
) -> Result<Option<String>> {
    loop {
        match link.requests.try_recv() {
            Ok(Request::Connected) => break,
            Err(TryRecvError::Disconnected) => return Err("no connection to the other person".into()),
            _ if shared.stopped() => return Ok(None),
            _ => std::thread::sleep(Duration::from_millis(5)),
        }
    }
    shared.counter().far = Some(link.far.clone());
    let cores = std::thread::available_parallelism().map_or(1, usize::from);
    let mut quality = Quality::new(wish, original, link.high_profile);
    quality.network(link.start);
    let mut software = false;
    let mut reopened: VecDeque<Instant> = VecDeque::new();
    let mut started = false;
    loop {
        let mut source = open(quality.settings(), software, &|| shared.stopped())?;
        if source.software() {
            quality.software(cores);
            source.change(quality.settings())?;
        }
        {
            let mut counter = shared.counter();
            counter.engine = source.engine();
            counter.settings = Some(source.settings());
        }
        let problem = loop {
            if shared.stopped() {
                return Ok(None);
            }
            if link.pictures.is_closed() {
                return Ok(Some("the other person left".into()));
            }
            let mut change = false;
            while let Ok(request) = link.requests.try_recv() {
                match request {
                    Request::Bitrate(bitrate) => {
                        quality.network(bitrate);
                        change = true;
                    }
                    Request::Keyframe | Request::Connected => source.want_keyframe(),
                }
            }
            change |= quality.processor(source.cost(), Instant::now());
            if change {
                let before = source.settings();
                if let Err(problem) = source.change(quality.settings()) {
                    break problem;
                }
                let after = source.settings();
                shared.counter().settings = Some(after);
                if (before.width, before.height, before.fps) != (after.width, after.height, after.fps) {
                    events(Event::Changed(after));
                }
            }
            if shared.paused.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(50));
                continue;
            }
            match source.next(Duration::from_millis(100)) {
                Ok(None) => {}
                Ok(Some(picture)) => {
                    {
                        let mut counter = shared.counter();
                        counter.add(picture.taken);
                        counter.bytes(picture.data.len());
                    }
                    if !started {
                        started = true;
                        events(Event::Started(source.engine()));
                    }
                    if link.pictures.blocking_send(picture).is_err() {
                        return Ok(Some("the other person left".into()));
                    }
                }
                Err(problem) => break problem,
            }
        };
        drop(source);
        let now = Instant::now();
        reopened.retain(|at| now.duration_since(*at) < REOPEN_WITHIN);
        reopened.push_back(now);
        if reopened.len() > REOPEN {
            if software {
                return Err(problem);
            }
            software = true;
            reopened.clear();
        }
        crate::note(&format!("opening the picture again: {problem}"));
    }
}

/// Shows a share in a window until it ends or the window is closed. Call it inside the Tokio runtime.
pub fn watch(link: Incoming, open: OpenViewer, events: Events) -> Running {
    let (tell, runtime) = (events.clone(), Handle::current());
    Running::start(move |shared| watching(shared, &runtime, link, &open, &tell), events)
}

fn watching(
    shared: &Shared,
    runtime: &Handle,
    mut link: Incoming,
    open: &OpenViewer,
    events: &Events,
) -> Result<Option<String>> {
    let mut viewer = open(false, link.coding)?;
    // Only H.264 can be tried in two ways.
    let (mut software, mut refused, mut started) = (link.coding != Coding::H264, 0, false);
    while !shared.stopped() {
        if viewer.closed() {
            return Ok(None);
        }
        let wait = viewer.due().unwrap_or(Duration::MAX).min(Duration::from_millis(5));
        match runtime.block_on(async { timeout(wait, link.pictures.recv()).await }) {
            Err(_) => {}
            Ok(None) => return Ok(Some(link.why_over().into())),
            Ok(Some(picture)) => {
                shared.counter().bytes(picture.data.len());
                match viewer.add(&picture) {
                    Ok(()) => refused = 0,
                    Err(problem) => {
                        crate::note(&format!("a picture could not be decoded: {problem}"));
                        refused += 1;
                        link.damaged.notify_one();
                    }
                }
            }
        }
        if refused >= REFUSED && !software {
            software = true;
            refused = 0;
            viewer = open(true, link.coding)?;
        }
        viewer.idle(Duration::ZERO)?;
        let shown = viewer.shown();
        if shown.is_empty() {
            continue;
        }
        let mut counter = shared.counter();
        counter.engine = viewer.engine();
        shown.iter().for_each(|shown| counter.add(shown.at));
        drop(counter);
        if !started {
            started = true;
            events(Event::Started(viewer.engine()));
        }
    }
    Ok(None)
}
