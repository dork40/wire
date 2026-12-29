//! Whole shares between two connections on this computer, with made-up pictures and without a window.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use wire_media::quality::Wish;
use wire_media::session::{self, Event, Events, OpenSource, OpenViewer, Running};
use wire_media::synthetic::{Hidden, MadeUp, Seen};
use wire_media::transport;
use wire_media::video::{Encoded, Result, Settings, Source};
use wire_p2p::network::IceServers;

const LIMIT: Duration = Duration::from_secs(20);
const SIZE: (u32, u32) = (1920, 1080);

fn events() -> (Events, mpsc::Receiver<Event>) {
    let (sender, receiver) = mpsc::channel();
    let sender = Mutex::new(sender);
    (Arc::new(move |event| drop(sender.lock().unwrap().send(event))), receiver)
}

fn wait_for(events: &mpsc::Receiver<Event>, wanted: impl Fn(&Event) -> bool) -> Event {
    loop {
        let event = events.recv_timeout(LIMIT).expect("nothing more happened");
        if wanted(&event) {
            return event;
        }
    }
}

struct Pair {
    sender: Option<Running>,
    viewer: Option<Running>,
    sending: mpsc::Receiver<Event>,
    watching: mpsc::Receiver<Event>,
    seen: Arc<Mutex<Seen>>,
    damaged: Arc<tokio::sync::Notify>,
}

async fn pair(open: OpenSource, wish: Wish) -> Pair {
    let servers = IceServers::default();
    let (pending, offer) = transport::offer(&servers, 10_000_000, false).await.unwrap();
    let (incoming, answer) = transport::answer(&offer, &servers).await.unwrap();
    let outgoing = pending.accept(&answer).unwrap();
    let damaged = incoming.damaged.clone();
    let (tell_sender, sending) = events();
    let (tell_viewer, watching) = events();
    let seen = Arc::new(Mutex::new(Seen::default()));
    let inside = seen.clone();
    let viewer: OpenViewer = Box::new(move |_, coding| Ok(Box::new(Hidden::open(inside.clone(), coding)?)));
    Pair {
        sender: Some(session::send(outgoing, open, wish, SIZE, false, tell_sender)),
        viewer: Some(session::watch(incoming, viewer, tell_viewer)),
        sending,
        watching,
        seen,
        damaged,
    }
}

fn made_up() -> OpenSource {
    Arc::new(|settings, _, _| Ok(Box::new(MadeUp::open(SIZE, settings)?)))
}

const SMALL: Wish = Wish { size: Some((960, 540)), fps: Some(30), bitrate: Some(4_000_000) };

#[tokio::test(flavor = "multi_thread")]
async fn pictures_go_from_one_to_the_other_until_the_sender_stops() {
    let mut pair = pair(made_up(), SMALL).await;
    wait_for(&pair.watching, |event| matches!(event, Event::Started(_)));
    tokio::time::sleep(Duration::from_secs(3)).await;
    let report = pair.viewer.as_ref().unwrap().report();
    assert!((25.0..=31.0).contains(&report.total_fps), "{report:?}");
    drop(pair.sender.take());
    assert_eq!(pair.sending.try_iter().last(), Some(Event::Ended(None)));
    let ended = wait_for(&pair.watching, |event| matches!(event, Event::Ended(_)));
    assert_eq!(ended, Event::Ended(Some("the other person ended it".into())));
    let seen = pair.seen.lock().unwrap();
    assert_eq!(seen.size, (960, 540));
    assert!(seen.stamps.len() > 70 && seen.stamps.is_sorted(), "{} readable stamps", seen.stamps.len());
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_the_window_ends_the_share_on_both_sides() {
    let pair = pair(made_up(), SMALL).await;
    wait_for(&pair.watching, |event| matches!(event, Event::Started(_)));
    pair.seen.lock().unwrap().close = true;
    assert_eq!(wait_for(&pair.watching, |event| matches!(event, Event::Ended(_))), Event::Ended(None));
    let ended = wait_for(&pair.sending, |event| matches!(event, Event::Ended(_)));
    assert_eq!(ended, Event::Ended(Some("the other person left".into())));
}

/// Counts how often it is open, like a camera with a light.
struct Lamp {
    inner: MadeUp,
    on: Arc<AtomicBool>,
    fail_at: Option<Instant>,
}

impl Drop for Lamp {
    fn drop(&mut self) {
        self.on.store(false, Ordering::SeqCst);
    }
}

impl Source for Lamp {
    fn next(&mut self, limit: Duration) -> Result<Option<Encoded>> {
        if self.fail_at.is_some_and(|at| at <= Instant::now()) {
            return Err("the window has a new size".into());
        }
        self.inner.next(limit)
    }
    fn want_keyframe(&mut self) {
        self.inner.want_keyframe();
    }
    fn change(&mut self, settings: Settings) -> Result<()> {
        self.inner.change(settings)
    }
    fn settings(&self) -> Settings {
        self.inner.settings()
    }
    fn software(&self) -> bool {
        true
    }
    fn cost(&self) -> Duration {
        self.inner.cost()
    }
    fn engine(&self) -> &'static str {
        "lamp"
    }
}

fn lamp(on: &Arc<AtomicBool>, opened: Arc<Mutex<u32>>) -> OpenSource {
    let on = on.clone();
    Arc::new(move |settings, _, _| {
        let mut opened = opened.lock().unwrap();
        *opened += 1;
        assert!(!on.swap(true, Ordering::SeqCst), "opened twice at the same time");
        let fail_at = (*opened == 1).then(|| Instant::now() + Duration::from_secs(1));
        Ok(Box::new(Lamp { inner: MadeUp::open(SIZE, settings)?, on: on.clone(), fail_at }))
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn a_source_that_fails_is_opened_again_and_released_at_the_end() {
    let (on, opened) = (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(0)));
    let mut pair = pair(lamp(&on, opened.clone()), SMALL).await;
    wait_for(&pair.watching, |event| matches!(event, Event::Started(_)));
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert_eq!((*opened.lock().unwrap(), on.load(Ordering::SeqCst)), (2, true));
    let last = *pair.seen.lock().unwrap().stamps.last().unwrap();
    assert!((wire_media::clock::now_us() / 1000) as u32 - last < 500, "the picture stands still");
    drop(pair.sender.take());
    assert!(!on.load(Ordering::SeqCst), "still open after the share ended");
}

#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_captured_before_the_viewer_is_connected() {
    let (on, opened) = (Arc::new(AtomicBool::new(false)), Arc::new(Mutex::new(0)));
    let servers = IceServers::default();
    let (pending, offer) = transport::offer(&servers, 10_000_000, false).await.unwrap();
    let (incoming, answer) = transport::answer(&offer, &servers).await.unwrap();
    drop(incoming);
    let (tell, sending) = events();
    let sender = session::send(pending.accept(&answer).unwrap(), lamp(&on, opened.clone()), SMALL, SIZE, false, tell);
    assert!(sending.recv_timeout(Duration::from_secs(2)).is_err());
    assert_eq!((*opened.lock().unwrap(), on.load(Ordering::SeqCst)), (0, false));
    let asked = Instant::now();
    drop(sender);
    assert!(asked.elapsed() < Duration::from_millis(200));
}

/// Its keyframes do not come through between two moments, as on a line that is full.
struct Lossy(MadeUp, Instant);

impl Source for Lossy {
    fn next(&mut self, limit: Duration) -> Result<Option<Encoded>> {
        self.0.next(limit)
    }
    fn want_keyframe(&mut self) {
        if !(Duration::from_secs(3)..Duration::from_millis(4600)).contains(&self.1.elapsed()) {
            self.0.want_keyframe();
        }
    }
    fn change(&mut self, settings: Settings) -> Result<()> {
        // The new encoder would begin with a keyframe.
        if self.1.elapsed() > Duration::from_millis(4600) { self.0.change(settings) } else { Ok(()) }
    }
    fn settings(&self) -> Settings {
        self.0.settings()
    }
    fn software(&self) -> bool {
        true
    }
    fn cost(&self) -> Duration {
        self.0.cost()
    }
    fn engine(&self) -> &'static str {
        "lossy"
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_sender_learns_that_the_picture_stands_still_over_there_and_sends_less() {
    let open: OpenSource =
        Arc::new(|settings, _, _| Ok(Box::new(Lossy(MadeUp::open(SIZE, settings)?, Instant::now()))));
    let pair = pair(open, SMALL).await;
    wait_for(&pair.watching, |event| matches!(event, Event::Started(_)));
    tokio::time::sleep(Duration::from_millis(3200)).await;
    let sender = pair.sender.as_ref().unwrap();
    assert_eq!(sender.report().far.unwrap().waits, 0);
    // The viewer lost something.
    pair.damaged.notify_one();
    tokio::time::sleep(Duration::from_millis(2500)).await;
    let (report, watching) = (sender.report(), pair.viewer.as_ref().unwrap().report());
    let far = report.far.unwrap();
    println!("{far:?}, the viewer says {:.0} ms", watching.longest_gap_ms);
    assert_eq!(far.waits, 1);
    let wait = far.longest_wait.as_secs_f64() * 1000.0;
    assert!(
        wait > 800.0 && (wait - watching.longest_gap_ms).abs() < 300.0,
        "{wait}, really {}",
        watching.longest_gap_ms
    );
    assert!(report.settings.unwrap().bitrate < 2_000_000, "{:?}", report.settings);
    assert!(watching.far.is_none());
}

/// One picture, then nothing moves.
struct Still(MadeUp, bool);

impl Source for Still {
    fn next(&mut self, limit: Duration) -> Result<Option<Encoded>> {
        if std::mem::replace(&mut self.1, true) {
            std::thread::sleep(limit);
            return Ok(None);
        }
        self.0.next(limit)
    }
    fn want_keyframe(&mut self) {
        self.0.want_keyframe();
        self.1 = false;
    }
    fn change(&mut self, settings: Settings) -> Result<()> {
        self.0.change(settings)
    }
    fn settings(&self) -> Settings {
        self.0.settings()
    }
    fn software(&self) -> bool {
        true
    }
    fn cost(&self) -> Duration {
        self.0.cost()
    }
    fn engine(&self) -> &'static str {
        "still"
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_picture_that_does_not_move_for_long_is_no_reason_to_end_the_share() {
    let open: OpenSource = Arc::new(|settings, _, _| Ok(Box::new(Still(MadeUp::open(SIZE, settings)?, false))));
    let pair = pair(open, SMALL).await;
    wait_for(&pair.watching, |event| matches!(event, Event::Started(_)));
    tokio::time::sleep(Duration::from_secs(25)).await;
    let ended = |events: &mpsc::Receiver<Event>| events.try_iter().any(|event| matches!(event, Event::Ended(_)));
    assert!(!ended(&pair.sending) && !ended(&pair.watching));
}
