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
use crate::handover::{ENOUGH, Handover};
use crate::quality::{Quality, Wish};
use crate::transport::{Incoming, Outgoing, Request};
use crate::video::{Coding, Encoded, Result, Settings, Source, Viewer, fit};

/// How long the numbers in a report look back.
const WINDOW: i64 = 10_000_000;
/// A shared window that changes its size ends the capture. Opening it again gets the new size.
const REOPEN: usize = 5;
const REOPEN_WITHIN: Duration = Duration::from_secs(3);
/// The video engine has to deliver its first picture within this time.
const TAKES_OVER_WITHIN: Duration = Duration::from_secs(5);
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

/// Starts sending once the viewer is connected. The screen or camera is not touched before. It begins on the CPU; with
/// `engine` the video engine takes over once the line is good, for which the source is open twice for a moment. That is not
/// possible with a camera.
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
    let mut handover = Handover::new(engine);
    // The CPU cannot do it at all: the codec is missing, or the desktop keeps its pictures inside the GPU. Says why.
    let mut only_engine: Option<String> = None;
    let mut failed: VecDeque<Instant> = VecDeque::new();
    let mut stage = Stage::new(Worker::start(shared, open, quality.settings(), false));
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
                    quality.network(if only_engine.is_some() { bitrate.max(ENOUGH) } else { bitrate });
                }
                Request::Keyframe | Request::Connected => keyframe = true,
            }
        }
        let now = Instant::now();
        quality.processor(stage.now.cost(), now);

        if !shared.paused.load(Ordering::Relaxed) && only_engine.is_none() {
            let wanted = quality.for_engine();
            let engine = handover.decide(&stage.now.real(wanted, original), quality.full(), now);
            if engine == stage.now.engine {
                // No longer needed.
                stage.next(None);
            } else if let Some(next) = &mut stage.next {
                next.ask(if engine { wanted } else { quality.settings() });
                if engine && next.since.elapsed() > TAKES_OVER_WITHIN {
                    crate::note("the video engine does not begin");
                    handover.impossible();
                    stage.next(None);
                }
            } else {
                if !engine {
                    quality.software(cores);
                }
                let settings = if engine { wanted } else { quality.settings() };
                stage.next(Some(Worker::start(shared, open, settings, engine)));
            }
        }
        // While the CPU is taking over the video engine goes on as it was: what the line needs now is not for it.
        if !(stage.now.engine && stage.next.is_some()) {
            stage.now.ask(if stage.now.engine { quality.for_engine() } else { quality.settings() });
            if keyframe {
                stage.now.keyframe();
            }
        }

        let mut picture = None;
        match stage.next.as_mut().and_then(Worker::news) {
            Some(Made::Picture(first)) if first.keyframe => {
                stage.take_over();
                if stage.now.engine {
                    quality.engine();
                }
                crate::note(&format!("{} from now on: {}", now_us() / 1000, stage.now.state.engine));
                picture = Some(first);
            }
            Some(Made::Failed(problem)) => {
                crate::note(&format!("no change of the encoder: {problem}"));
                let engine = stage.next.as_ref().is_some_and(|next| next.engine);
                stage.next(None);
                if engine {
                    handover.impossible();
                } else {
                    quality.engine();
                    quality.network(quality.for_engine().bitrate.max(ENOUGH));
                    only_engine = Some(problem);
                }
            }
            _ => match stage.now.wait(NEWS) {
                Some(Made::Picture(next)) => picture = Some(next),
                Some(Made::Failed(problem)) => {
                    failed.retain(|at| now.duration_since(*at) < REOPEN_WITHIN);
                    failed.push_back(now);
                    let never = stage.now.asked == stage.now.state.answered && !stage.now.worked;
                    let was_engine = stage.now.engine;
                    if only_engine.is_none() && !was_engine && engine && never && failed.len() > 1 {
                        crate::note(&format!("the CPU cannot encode this: {problem}"));
                        quality.engine();
                        quality.network(quality.for_engine().bitrate.max(ENOUGH));
                        only_engine = Some(problem);
                        failed.clear();
                    } else if failed.len() > REOPEN || only_engine.is_some() && !stage.now.worked {
                        return Err(only_engine.unwrap_or(problem));
                    } else {
                        crate::note(&format!("opening the picture again: {problem}"));
                        if was_engine {
                            handover.ended(now);
                            quality.software(cores);
                        }
                    }
                    let alone = only_engine.is_some();
                    let settings = if alone { quality.for_engine() } else { quality.settings() };
                    // A camera can only be opened after it has been closed.
                    stage.close();
                    stage = Stage::new(Worker::start(shared, open, settings, alone));
                }
                None => {}
            },
        }

        let state = &stage.now.state;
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
            // Two sources can overlap by a picture.
            picture.taken = picture.taken.max(last.saturating_add(1));
            let first = last == i64::MIN;
            last = picture.taken;
            {
                let mut counter = shared.counter();
                counter.add(picture.taken);
                counter.bytes(picture.data.len());
            }
            if first {
                events(Event::Started(stage.now.state.engine));
            }
            if link.pictures.blocking_send(picture).is_err() {
                return Ok(Some("the other person left".into()));
            }
        }
    }
}

/// The source whose pictures are sent, and the one that is to take over.
struct Stage {
    now: Worker,
    next: Option<Worker>,
    /// They are closing. That may take a moment, which the pictures do not wait for.
    leaving: Vec<JoinHandle<()>>,
}

impl Stage {
    fn new(now: Worker) -> Stage {
        Stage { now, next: None, leaving: Vec::new() }
    }

    fn next(&mut self, next: Option<Worker>) {
        if let Some(mut old) = std::mem::replace(&mut self.next, next) {
            self.leaving.extend(old.leave());
        }
    }

    fn take_over(&mut self) {
        if let Some(next) = self.next.take() {
            let mut old = std::mem::replace(&mut self.now, next);
            self.leaving.extend(old.leave());
        }
        self.leaving.retain(|thread| !thread.is_finished());
    }

    /// Returns when nothing is open any more.
    fn close(&mut self) {
        self.next(None);
        self.leaving.extend(self.now.leave());
        for thread in self.leaving.drain(..) {
            let _ = thread.join();
        }
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        self.close();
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
    /// The video engine is meant to do the work.
    engine: bool,
    since: Instant,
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
            engine,
            since: Instant::now(),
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

    /// With the size the pictures would really have. `original` may be out of date, because windows change.
    fn real(&self, wanted: Settings, original: (u32, u32)) -> Settings {
        let smaller = self.state.settings.filter(|now| {
            self.state.answered == self.asked && now.width < self.settings.width && now.height < self.settings.height
        });
        let original = smaller.map_or(original, |now| (now.width, now.height));
        let (width, height) = fit(original, (wanted.width, wanted.height));
        Settings { width, height, ..wanted }
    }

    fn keyframe(&self) {
        let _ = self.asks.send(Ask::Keyframe);
    }

    /// CPU time per picture, zero while it is not known for the present settings.
    fn cost(&self) -> Duration {
        if self.state.answered == self.asked { self.state.cost } else { Duration::ZERO }
    }

    fn news(&mut self) -> Option<Made> {
        self.wait(Duration::ZERO)
    }

    fn wait(&mut self, limit: Duration) -> Option<Made> {
        let (state, made) = self.made.as_ref()?.recv_timeout(limit).ok()?;
        self.state = state;
        self.worked |= matches!(made, Some(Made::Picture(_)));
        made
    }

    /// Ends the thread, which closes the source. It does not wait for a reader any more.
    fn leave(&mut self) -> Option<JoinHandle<()>> {
        self.stop.store(true, Ordering::Relaxed);
        self.made = None;
        self.thread.take()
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
