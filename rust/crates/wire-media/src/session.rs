//! One running share, from the picture to the network or from the network to the window, on a thread of its own.
//! Decoder and window never leave that thread. Capture and encoder have another one, so that a second pair can get ready while the first goes on.
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tokio::runtime::Handle;
use tokio::sync::mpsc::error::TryRecvError;
use tokio::time::timeout;

use crate::clock::now_us;
use crate::feedback::Far;
use crate::quality::{Quality, Wish};
use crate::transport::{Incoming, Outgoing, Request};
use crate::video::{Coding, Encoded, Result, Settings, Source, Viewer};

/// How long the numbers in a report look back.
const WINDOW: i64 = 10_000_000;
/// A shared window that changes its size ends the capture. Opening it again gets the new size.
const REOPEN: usize = 5;
const REOPEN_WITHIN: Duration = Duration::from_secs(3);
/// Bits per second and pixels the video engine is never asked for less of: that of an AMD card hung twice right after a new
/// encoder for a small picture with little bitrate.
const ENOUGH: u32 = 4_000_000;
const SMALLEST: u32 = 800_000;
/// A line that carries less for so long gets the CPU for the rest of the share.
const TOO_LITTLE: u32 = 3_000_000;
const WEAK_FOR: Duration = Duration::from_secs(5);
/// How long to wait for a picture before looking at the network again.
const NEWS: Duration = Duration::from_millis(5);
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
    fn start(work: impl FnOnce(&Arc<Shared>) -> Result<Option<String>> + Send + 'static, events: Events) -> Running {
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
pub type OpenSource = Arc<dyn Fn(Settings, bool, &dyn Fn() -> bool) -> Result<Box<dyn Source>> + Send + Sync>;
/// Opens a window. The flag asks for decoding without the video engine.
pub type OpenViewer = Box<dyn Fn(bool, Coding) -> Result<Box<dyn Viewer>> + Send>;

/// Starts sending once the viewer is connected. The screen or camera is not touched before. The CPU encodes, or with
/// `engine` the video engine, until that fails or the line is too weak for it.
pub fn send(
    link: Outgoing,
    open: OpenSource,
    wish: Wish,
    original: (u32, u32),
    engine: bool,
    events: Events,
) -> Running {
    let tell = events.clone();
    Running::start(move |shared| sending(shared, link, &open, (wish, original), engine, &tell), events)
}

fn sending(
    shared: &Arc<Shared>,
    mut link: Outgoing,
    open: &OpenSource,
    (wish, original): (Wish, (u32, u32)),
    engine: bool,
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
    quality.software(cores);
    // The video engine only when the user has asked for it, and never for small pictures (DECISIONS.md, section 17).
    let mut engine = engine && original.0 * original.1 >= SMALLEST;
    let wanted = |quality: &mut Quality, engine: bool| {
        if engine { quality.for_engine(ENOUGH) } else { quality.settings() }
    };
    let mut failed: VecDeque<Instant> = VecDeque::new();
    let mut weak: Option<Instant> = None;
    let mut worker = Worker::start(shared, open, wanted(&mut quality, engine), engine);
    let mut shown: Option<Settings> = None;
    let mut last = i64::MIN;
    loop {
        if shared.stopped() {
            return Ok(None);
        }
        if link.pictures.is_closed() {
            return Ok(Some("the other person left".into()));
        }
        let mut keyframe = false;
        while let Ok(request) = link.requests.try_recv() {
            match request {
                Request::Bitrate(bitrate) => {
                    quality.network(bitrate);
                    if bitrate >= TOO_LITTLE {
                        weak = None;
                    } else {
                        weak.get_or_insert_with(Instant::now);
                    }
                }
                Request::Keyframe | Request::Connected => keyframe = true,
            }
        }
        let now = Instant::now();
        if engine {
            if weak.is_some_and(|since| now.duration_since(since) > WEAK_FOR) {
                crate::note("the line is too weak for the video engine; the CPU goes on");
                engine = false;
                worker.close();
                worker = Worker::start(shared, open, quality.settings(), false);
            }
        } else {
            quality.processor(worker.cost(), now);
        }
        worker.ask(wanted(&mut quality, engine));
        if keyframe {
            worker.keyframe();
        }

        let mut picture = None;
        match worker.wait(NEWS) {
            Some(Made::Picture(next)) => picture = Some(next),
            Some(Made::Failed(problem)) => {
                failed.retain(|at| now.duration_since(*at) < REOPEN_WITHIN);
                failed.push_back(now);
                if engine && !worker.worked {
                    crate::note(&format!("no video engine, the CPU goes on: {problem}"));
                    engine = false;
                    failed.clear();
                } else if failed.len() > REOPEN {
                    return Err(problem);
                } else {
                    crate::note(&format!("opening the picture again: {problem}"));
                }
                // A camera can only be opened after it has been closed.
                worker.close();
                worker = Worker::start(shared, open, wanted(&mut quality, engine), engine);
            }
            None => {}
        }

        let state = &worker.state;
        if let Some(settings) = state.settings {
            {
                let mut counter = shared.counter();
                (counter.engine, counter.settings) = (state.engine, Some(settings));
            }
            let looks = |settings: Settings| (settings.width, settings.height, settings.fps);
            if shown.replace(settings).is_some_and(|before| looks(before) != looks(settings)) {
                events(Event::Changed(settings));
            }
        }
        if let Some(mut picture) = picture {
            // One source after another.
            picture.taken = picture.taken.max(last.saturating_add(1));
            let first = last == i64::MIN;
            last = picture.taken;
            {
                let mut counter = shared.counter();
                counter.add(picture.taken);
                counter.bytes(picture.data.len());
            }
            if first {
                events(Event::Started(worker.state.engine));
            }
            if link.pictures.blocking_send(picture).is_err() {
                return Ok(Some("the other person left".into()));
            }
        }
    }
}

enum Ask {
    Settings(Settings, u32),
    Keyframe,
}

enum Made {
    Picture(Encoded),
    /// It has closed the source.
    Failed(String),
}

#[derive(Clone, Copy, Default)]
struct State {
    /// `None` until the source is open.
    settings: Option<Settings>,
    engine: &'static str,
    cost: Duration,
    /// The last wish it knew.
    answered: u32,
}

/// One open source on a thread of its own.
struct Worker {
    settings: Settings,
    asked: u32,
    worked: bool,
    state: State,
    asks: mpsc::Sender<Ask>,
    /// Holds one, so that the encoder never gets ahead of the network.
    made: Option<mpsc::Receiver<(State, Option<Made>)>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl Worker {
    fn start(shared: &Arc<Shared>, open: &OpenSource, settings: Settings, engine: bool) -> Worker {
        let (asks, asked) = mpsc::channel();
        let (out, made) = mpsc::sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let (shared, open, inside) = (shared.clone(), open.clone(), stop.clone());
        let thread = std::thread::spawn(move || {
            let stopped = || inside.load(Ordering::Relaxed) || shared.stopped();
            let mut state = State::default();
            let problem = match open(settings, !engine, &stopped) {
                Ok(source) if engine && source.software() => Err("there is no video engine for this".into()),
                Ok(source) => work(source, &mut state, &asked, &out, (&stopped, &shared.paused)),
                Err(problem) => Err(problem),
            };
            if let Err(problem) = problem {
                let _ = out.send((state, Some(Made::Failed(problem))));
            }
        });
        Worker {
            settings,
            asked: 0,
            worked: false,
            state: State::default(),
            asks,
            made: Some(made),
            stop,
            thread: Some(thread),
        }
    }

    /// Asking for the same again does nothing: with a video engine it would cost a new encoder.
    fn ask(&mut self, settings: Settings) {
        if settings != self.settings {
            self.settings = settings;
            self.asked += 1;
            let _ = self.asks.send(Ask::Settings(settings, self.asked));
        }
    }

    fn keyframe(&self) {
        let _ = self.asks.send(Ask::Keyframe);
    }

    /// CPU time per picture, zero while it is not known for the present settings.
    fn cost(&self) -> Duration {
        if self.state.answered == self.asked { self.state.cost } else { Duration::ZERO }
    }

    fn wait(&mut self, limit: Duration) -> Option<Made> {
        let (state, made) = self.made.as_ref()?.recv_timeout(limit).ok()?;
        self.state = state;
        self.worked |= matches!(made, Some(Made::Picture(_)));
        made
    }

    /// Returns when the source is closed.
    fn close(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.made = None;
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.close();
    }
}

fn work(
    mut source: Box<dyn Source>,
    state: &mut State,
    asked: &mpsc::Receiver<Ask>,
    out: &mpsc::SyncSender<(State, Option<Made>)>,
    (stopped, paused): (&dyn Fn() -> bool, &AtomicBool),
) -> Result<()> {
    let look = |source: &dyn Source, answered| State {
        settings: Some(source.settings()),
        engine: source.engine(),
        cost: source.cost(),
        answered,
    };
    *state = look(&*source, 0);
    let mut news = true;
    while !stopped() {
        // Only the newest settings count.
        let mut settings = None;
        while let Ok(ask) = asked.try_recv() {
            match ask {
                Ask::Settings(wanted, number) => settings = Some((wanted, number)),
                Ask::Keyframe => source.want_keyframe(),
            }
        }
        if let Some((wanted, number)) = settings {
            source.change(wanted)?;
            *state = look(&*source, number);
            news = true;
        }
        if news && out.send((*state, None)).is_err() {
            return Ok(());
        }
        news = false;
        if paused.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(50));
            continue;
        }
        if let Some(picture) = source.next(Duration::from_millis(100))? {
            *state = look(&*source, state.answered);
            if out.send((*state, Some(Made::Picture(picture)))).is_err() {
                return Ok(());
            }
        }
    }
    Ok(())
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
