//! `/share`: what the user typed, and the shares that are going on.
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use unicode_width::UnicodeWidthStr;
use wire_core::settings::Settings;
use wire_core::share::{ShareKind, ShareOffer, ShareSignal};
use wire_core::store::{DataDir, Local};
use wire_core::{Error, Result, new_id, printable};
use wire_media::codec;
use wire_media::desktop::{self, CAMERA_SIZE, Camera, Target, Targets};
use wire_media::feedback::Far;
use wire_media::quality::Wish;
use wire_media::session::{self, Event, Events, OpenSource, OpenViewer, Report, Running};
use wire_media::software::VP8_ENGINE;
use wire_media::synthetic::{Hidden, MadeUp, Seen};
use wire_media::transport::{self, PendingShare};
use wire_media::video::fit;
use wire_p2p::client::Client;
use wire_voice::system::{self, Listening, Playing};

use crate::screen;

const USAGE: &str = "use: /share [--window <n|title>] [--monitor <n|name>] [--quality auto|manual] \
[--res 720p|1080p|1440p|WxH] [--fps 15|24|30|60] [--audio|--no-audio] | /share windows | /share accept|decline <code> | \
/share pause|resume|stop|leave|stats|status | /share outline on|off";
const SIZES: [(u32, u32); 7] =
    [(640, 360), (854, 480), (1280, 720), (1600, 900), (1920, 1080), (2560, 1440), (3840, 2160)];
const SPEEDS: [u32; 4] = [15, 24, 30, 60];
const CAMERA_USAGE: &str = "use: /camera on [n] | off | list | pick <n> | accept|decline <code> | leave | stats";
/// Enough for 720p30 of a face.
const CAMERA_BITRATE: u32 = 2_500_000;
/// Nobody shall be surprised by a camera that goes on because an old offer is accepted.
const CAMERA_OFFER_LASTS: Duration = Duration::from_secs(90);
/// The first characters of an id that people type.
const CODE: usize = 6;
const MOST_OFFERS: usize = 16;
/// Columns of a window's title in the list, at least and at most.
const MOST_TITLE: (usize, usize) = (16, 60);
/// Titles of our own viewers, which are not offered for sharing.
const VIEWER_TITLE: &str = "Wire screen share - ";
const CAMERA_TITLE: &str = "Wire camera - ";

fn invalid(text: impl Into<String>) -> Error {
    Error::Media(text.into())
}

/// Splits like a shell, so titles with spaces can be quoted.
fn words(text: &str) -> Vec<String> {
    let (mut words, mut word, mut quote) = (Vec::new(), None::<String>, None);
    for c in text.chars() {
        match (quote, c) {
            (Some(open), _) if c == open => quote = None,
            (None, '"' | '\'') => {
                quote = Some(c);
                word.get_or_insert_default();
            }
            (None, _) if c.is_whitespace() => words.extend(word.take()),
            _ => word.get_or_insert_default().push(c),
        }
    }
    words.extend(word);
    words
}

#[derive(Debug, Default, PartialEq)]
struct Options {
    wish: Wish,
    target: Option<Target>,
    sound: bool,
}

/// Titles of windows and the number of displays, for the settings menu.
pub fn sources() -> (Vec<String>, usize) {
    let targets = targets().unwrap_or_default();
    (shareable(&targets).into_iter().map(|window| window.title.clone()).collect(), targets.monitors.len())
}

fn parse(words: &[String], targets: &Targets, settings: &Settings) -> Result<Options> {
    let mut options = Options { sound: settings.on("stream_system_audio"), ..Options::default() };
    let mut manual = settings.text("stream_profile") != "auto";
    let mut rest = words.iter();
    while let Some(word) = rest.next() {
        if word == "--audio" || word == "--no-audio" {
            options.sound = word == "--audio";
            continue;
        }
        let value = rest.next().ok_or_else(|| invalid(USAGE))?;
        match word.trim_start_matches("--") {
            "quality" => match value.to_lowercase().as_str() {
                "auto" => manual = false,
                "manual" => manual = true,
                _ => return Err(invalid("--quality must be auto or manual")),
            },
            "res" => options.wish.size = Some(size(value)?),
            "fps" => {
                let fps = value.parse().ok().filter(|fps| SPEEDS.contains(fps));
                options.wish.fps = Some(fps.ok_or_else(|| invalid("--fps must be 15, 24, 30 or 60"))?);
            }
            "monitor" => {
                let number = value.parse().ok().and_then(|n: usize| targets.monitors.get(n.wrapping_sub(1)));
                let name = number.or_else(|| targets.monitors.iter().find(|name| name.eq_ignore_ascii_case(value)));
                let name =
                    name.ok_or_else(|| invalid(format!("no such display; there {}", listed(&targets.monitors))))?;
                options.target = Some(Target::Monitor(name.clone()));
            }
            "window" => options.target = Some(Target::Window(window(value, targets)?.id.clone())),
            _ => return Err(invalid(USAGE)),
        }
    }
    if manual {
        options.wish.size.get_or_insert(settings.size());
        options.wish.fps.get_or_insert(settings.fps());
        options.wish.bitrate = Some(settings.bitrate() * 1_000_000);
    } else if options.wish.size.is_some() || options.wish.fps.is_some() {
        options.wish.fps.get_or_insert(60);
        options.wish.size.get_or_insert((1920, 1200));
    }
    if options.target.is_none() {
        let monitor = targets.monitors.get(settings.number("stream_monitor") - 1);
        options.target = if settings.text("stream_source") == "window" {
            let title = settings.text("stream_window");
            let window = targets.windows.iter().find(|window| !title.is_empty() && window.title == title);
            let window =
                window.ok_or(Error::Invalid("the selected share window is no longer open; see /share windows"))?;
            Some(Target::Window(window.id.clone()))
        } else {
            monitor.or(targets.monitors.first()).map(|name| Target::Monitor(name.clone()))
        };
    }
    Ok(options)
}

fn listed(names: &[String]) -> String {
    match names {
        [] => "are none".into(),
        [one] => format!("is {one}"),
        many => format!("are {}", many.join(", ")),
    }
}

fn size(value: &str) -> Result<(u32, u32)> {
    let value = value.to_lowercase();
    let known = |(width, height): &&(u32, u32)| value == format!("{height}p") || value == format!("{width}x{height}");
    let names = SIZES.map(|(_, height)| format!("{height}p")).join(", ");
    SIZES.iter().find(known).copied().ok_or_else(|| invalid(format!("--res must be one of {names}")))
}

/// A number from the list, the whole title, a part of it, or the program's name.
fn window<'a>(value: &str, targets: &'a Targets) -> Result<&'a desktop::Window> {
    let windows = shareable(targets);
    if let Some(window) = value.parse().ok().and_then(|n: usize| windows.get(n.wrapping_sub(1))) {
        return Ok(window);
    }
    let value = value.to_lowercase();
    let whole = windows.iter().find(|window| window.title.to_lowercase() == value);
    let part = || windows.iter().find(|window| window.title.to_lowercase().contains(&value));
    let app = || windows.iter().find(|window| window.app.to_lowercase().contains(&value));
    let found = whole.or_else(part).or_else(app);
    found.copied().ok_or_else(|| invalid("no open window matches that; see /share windows"))
}

fn shareable(targets: &Targets) -> Vec<&desktop::Window> {
    targets.windows.iter().filter(|window| !own(&window.title)).collect()
}

fn own(title: &str) -> bool {
    title.starts_with(VIEWER_TITLE) || title.starts_with(CAMERA_TITLE)
}

/// Made-up pictures and no windows, for automated tests. The value is the beginning of the names of two files that
/// stand in for cameras.
fn made_up() -> bool {
    std::env::var_os("WIRE_TEST_MEDIA").is_some()
}

/// The user wants the graphics card to encode. A setting of this computer, because it depends on its card.
fn on_the_card() -> bool {
    let local = DataDir::default_path().and_then(|path| DataDir::new(path).local());
    !desktop::software_only() && local.is_ok_and(|local| local.share_with_gpu)
}

const MADE_UP: (u32, u32) = (1280, 720);

fn targets() -> Result<Targets> {
    if made_up() {
        let window = |id: &str| desktop::Window { id: id.into(), title: format!("Test {id}"), app: "test".into() };
        return Ok(Targets { monitors: vec!["TEST-1".into()], windows: vec![window("one"), window("two")] });
    }
    desktop::targets().map_err(Error::Media)
}

fn cameras() -> Vec<Camera> {
    if let Ok(file) = std::env::var("WIRE_TEST_MEDIA") {
        let camera = |n: &str| Camera { id: format!("{file}{n}"), name: format!("Test camera {n}") };
        return vec![camera("1"), camera("2")];
    }
    desktop::cameras()
}

struct Ours {
    id: String,
    peer: String,
    kind: ShareKind,
    size: (u32, u32),
    wish: Wish,
    offered: Instant,
    waiting: Option<(PendingShare, OpenSource)>,
    running: Option<Running>,
    /// With sound: where its packets go, and what records them.
    sound: Option<mpsc::Sender<Vec<u8>>>,
    wants_sound: bool,
    paused: Arc<AtomicBool>,
    listening: Option<Listening>,
}

struct Watching {
    peer: String,
    kind: ShareKind,
    running: Option<Running>,
}

impl Ours {
    /// Records what the speakers play, from the moment somebody sees the picture.
    async fn listen(&mut self) {
        let Some(sound) = self.sound.take() else { return };
        let paused = self.paused.clone();
        let send = move |packet| {
            if !paused.load(Ordering::Relaxed) {
                let _ = sound.try_send(packet);
            }
        };
        match tokio::task::spawn_blocking(move || system::listen(send)).await {
            Ok(Ok(listening)) => self.listening = Some(listening),
            Ok(Err(problem)) => say!("sharing without sound: {problem}"),
            Err(_) => {}
        }
    }
}

/// Plays the sound of a share until it ends. The speaker is opened when there is something to hear.
fn hear(mut sound: mpsc::Receiver<Vec<u8>>) {
    std::thread::spawn(move || {
        let Some(first) = sound.blocking_recv() else { return };
        let local = DataDir::default_path().and_then(|path| DataDir::new(path).local()).unwrap_or_default();
        let speaker = (!local.speaker.is_empty()).then_some(local.speaker.as_str());
        match Playing::open(speaker) {
            Ok(mut playing) => {
                playing.add(&first);
                while let Some(packet) = sound.blocking_recv() {
                    playing.add(&packet);
                }
            }
            Err(problem) => say!("the share has sound, but it cannot be played: {problem}"),
        }
    });
}

/// Something that happened to a share, by its id.
pub enum News {
    Media(String, Event),
}

pub struct Shares {
    news: mpsc::UnboundedSender<News>,
    ours: Vec<Ours>,
    /// Offers nobody has answered yet, with who made them.
    offers: Vec<(String, ShareOffer)>,
    watching: HashMap<String, Watching>,
    /// Which camera to use, by its device. Only for as long as the program runs.
    camera: Option<String>,
}

impl Shares {
    pub fn new() -> (Shares, mpsc::UnboundedReceiver<News>) {
        let (news, receiver) = mpsc::unbounded_channel();
        (Shares { news, ours: Vec::new(), offers: Vec::new(), watching: HashMap::new(), camera: None }, receiver)
    }

    fn events(&self, id: &str) -> Events {
        let (news, id) = (self.news.clone(), id.to_owned());
        Arc::new(move |event| drop(news.send(News::Media(id.clone(), event))))
    }

    /// Everything after `/share`. `room` is the person in the open room.
    pub async fn command(&mut self, client: &Client, room: Option<&str>, line: &str) -> Result<()> {
        let words = words(line);
        match words.iter().map(String::as_str).collect::<Vec<_>>()[..] {
            ["windows"] => list(&targets()?),
            ["accept", code] => self.accept(client, code).await?,
            ["decline", code] => self.decline(client, code).await?,
            ["stop" | "close"] => self.stop(client, false).await?,
            ["leave"] => self.leave(client, None, false).await?,
            ["leave", name] => self.leave(client, Some(name), false).await?,
            ["pause"] => self.pause(true)?,
            ["resume"] => self.pause(false)?,
            ["stats"] => self.stats(),
            ["status"] => {
                self.stats();
                say!("{}", outline_status());
            }
            ["outline"] => say!("{}", outline_status()),
            ["outline", word @ ("on" | "off")] => self.outline(word == "on").await?,
            [first, ..] if !first.starts_with("--") => return Err(invalid(USAGE)),
            _ => {
                let room = room.ok_or(Error::Invalid("open a room with someone first"))?;
                self.start(client, room, &words).await?;
            }
        }
        Ok(())
    }

    /// Everything after `/camera`.
    pub async fn camera(&mut self, client: &Client, room: Option<&str>, line: &str) -> Result<()> {
        match words(line).iter().map(String::as_str).collect::<Vec<_>>()[..] {
            ["on"] => self.camera_on(client, room).await?,
            ["on", number] => {
                self.pick(number)?;
                self.camera_on(client, room).await?;
            }
            ["off"] => self.stop(client, true).await?,
            ["list"] | ["pick"] => {
                let cameras = cameras();
                if cameras.is_empty() {
                    say!("no camera found");
                }
                for (number, camera) in cameras.iter().enumerate() {
                    let picked = self.camera.as_ref().map_or(number == 0, |id| *id == camera.id);
                    say!("{} {}. {}", if picked { "*" } else { " " }, number + 1, printable(&camera.name));
                }
            }
            ["pick", number] => {
                let name = self.pick(number)?;
                say!("camera: {}", printable(&name));
                if self.ours.iter().any(|ours| ours.kind == ShareKind::Camera) {
                    say!("the running camera stays; /camera off and /camera on changes it");
                }
            }
            ["accept", code] => self.accept(client, code).await?,
            ["decline", code] => self.decline(client, code).await?,
            ["leave"] => self.leave(client, None, true).await?,
            ["stats"] => self.stats(),
            _ => return Err(invalid(CAMERA_USAGE)),
        }
        Ok(())
    }

    /// Only the line around the original. Who sees what is always said here, whatever this is set to.
    async fn outline(&mut self, on: bool) -> Result<()> {
        // Windows may ask the user first.
        let done = tokio::task::spawn_blocking(move || desktop::set_outline(on)).await;
        done.map_err(|_| Error::Invalid("internal error"))?.map_err(Error::Media)?;
        let data = DataDir::new(DataDir::default_path()?);
        data.save_local(&Local { share_outline: on, ..data.local()? })?;
        say!("{}", outline_status());
        Ok(())
    }

    /// What was chosen last time. Windows has to be asked again each time the program runs.
    async fn use_saved_outline(&mut self) {
        let saved = DataDir::default_path().and_then(|path| DataDir::new(path).local());
        if desktop::outline()
            && saved.is_ok_and(|local| !local.share_outline)
            && let Ok(Err(problem)) = tokio::task::spawn_blocking(|| desktop::set_outline(false)).await
        {
            say!("{problem}");
        }
    }

    fn pick(&mut self, number: &str) -> Result<String> {
        let cameras = cameras();
        let camera = number.parse().ok().and_then(|n: usize| cameras.get(n.wrapping_sub(1)));
        let camera = camera.ok_or(Error::Invalid("no camera with that number; see /camera list"))?;
        self.camera = Some(camera.id.clone());
        Ok(camera.name.clone())
    }

    async fn camera_on(&mut self, client: &Client, room: Option<&str>) -> Result<()> {
        let peer = room.ok_or(Error::Invalid("open a room with someone first"))?;
        if self.ours.iter().any(|ours| ours.kind == ShareKind::Camera) {
            return Err(Error::Invalid("your camera is already on or offered; /camera off ends that"));
        }
        let cameras = cameras();
        let picked = self.camera.as_ref().and_then(|id| cameras.iter().find(|camera| camera.id == *id));
        if self.camera.is_some() && picked.is_none() {
            // Not silently another one.
            return Err(Error::Invalid("the picked camera is gone; see /camera list"));
        }
        let id = picked.or(cameras.first()).ok_or(Error::Invalid("no camera found"))?.id.clone();
        if !client.share_route(peer).await?.camera {
            return Err(invalid(format!("{peer}'s version of Wire does not support the camera")));
        }
        let open: OpenSource = if made_up() {
            Arc::new(move |settings, _, _| Ok(Box::new(MadeUp::camera(&id, MADE_UP, settings)?)))
        } else {
            Arc::new(move |settings, software, _| desktop::open_camera(&id, settings, software))
        };
        let wish = Wish { bitrate: Some(CAMERA_BITRATE), ..Wish::default() };
        self.offer(client, peer, ShareKind::Camera, CAMERA_SIZE, (wish, false), open).await?;
        say!("camera offered to {peer}; it goes on when they accept");
        Ok(())
    }

    async fn decline(&mut self, client: &Client, code: &str) -> Result<()> {
        let (peer, offer) = self.take_offer(code)?;
        client.share_signal(&peer, &ShareSignal::Declined { id: offer.id }).await?;
        say!("{} declined", title(offer.kind));
        Ok(())
    }

    async fn start(&mut self, client: &Client, peer: &str, words: &[String]) -> Result<()> {
        if self.ours.iter().any(|ours| ours.kind != ShareKind::Camera) {
            return Err(Error::Invalid("you are already sharing; /share stop ends that"));
        }
        self.use_saved_outline().await;
        let targets = targets()?;
        let settings = DataDir::new(DataDir::default_path()?).checked_settings()?;
        let Options { wish, target, sound } = parse(words, &targets, &settings)?;
        let target = target.ok_or(Error::Invalid("no display found"))?;
        let processor = !on_the_card();
        let size = if made_up() { MADE_UP } else { desktop::size(&target).map_err(Error::Media)? };
        let kind = if matches!(target, Target::Window(_)) { ShareKind::Window } else { ShareKind::Screen };
        let asks = !made_up() && desktop::asks(&target);
        let open: OpenSource = if made_up() {
            Arc::new(|settings, _software, _| {
                #[cfg(target_os = "linux")]
                if !_software && std::env::var_os("WIRE_TEST_MEDIA_GPU").is_some() {
                    return wire_media::synthetic::open_on_gpu(MADE_UP, settings);
                }
                Ok(Box::new(MadeUp::open(MADE_UP, settings)?))
            })
        } else {
            desktop::opener(target, processor)
        };
        self.offer(client, peer, kind, size, (wish, sound), open).await?;
        let with = if sound { " with the sound of this computer" } else { "" };
        say!("screen share{with} offered to {peer}; waiting for them to accept");
        if asks {
            say!("your desktop will ask you what to share as soon as they do");
        }
        Ok(())
    }

    async fn offer(
        &mut self,
        client: &Client,
        peer: &str,
        kind: ShareKind,
        size: (u32, u32),
        (wish, sound): (Wish, bool),
        open: OpenSource,
    ) -> Result<()> {
        let route = client.share_route(peer).await?;
        let bitrate = wish.highest_bitrate(size);
        // Every share begins on the CPU, which may need Cisco's file first. Whether that worked shows when the share begins.
        std::thread::spawn(|| drop(wire_media::codec::api()));
        let offered = transport::offer_carefully(&route.servers, bitrate, sound).await;
        let (pending, mut sdp) = offered.map_err(Error::Media)?;
        // A test wants an offer nobody here can show.
        if std::env::var("WIRE_TEST_MEDIA").is_ok_and(|file| std::path::Path::new(&(file + "-only-vp9")).exists()) {
            sdp = sdp.replace("H264/90000", "VP9/90000");
        }
        let id = new_id()?;
        let announced = wish.size.map_or(size, |limit| fit(size, limit));
        let fps = wish.fps.unwrap_or(if kind == ShareKind::Camera { 30 } else { 60 });
        let offer = ShareOffer { id: id.clone(), sdp, kind, size: announced, fps, bitrate, sound };
        client.share_signal(peer, &ShareSignal::Offer(offer)).await?;
        let waiting = Some((pending, open));
        let offered = Instant::now();
        self.ours.push(Ours {
            id,
            peer: peer.to_owned(),
            kind,
            size,
            wish,
            offered,
            waiting,
            running: None,
            sound: None,
            wants_sound: sound,
            paused: Arc::default(),
            listening: None,
        });
        Ok(())
    }

    fn take_offer(&mut self, code: &str) -> Result<(String, ShareOffer)> {
        let code = code.to_lowercase();
        let mut found = self.offers.iter().enumerate().filter(|(_, (_, offer))| offer.id.starts_with(&code));
        match (found.next(), found.next()) {
            (Some((index, _)), None) => Ok(self.offers.remove(index)),
            _ => Err(Error::Invalid("no pending screen share with that code")),
        }
    }

    async fn accept(&mut self, client: &Client, code: &str) -> Result<()> {
        let (peer, offer) = self.take_offer(code)?;
        let route = client.share_route(&peer).await?;
        say!("opening encrypted {} viewer...", title(offer.kind));
        let (link, sdp) = match transport::answer(&offer.sdp, &route.servers).await {
            Ok(done) => done,
            Err(problem) => {
                // Or the other side goes on waiting.
                client.share_signal(&peer, &ShareSignal::Declined { id: offer.id }).await?;
                return Err(invalid(format!("this {} cannot be shown here: {problem}", what(offer.kind))));
            }
        };
        client.share_signal(&peer, &ShareSignal::Answer { id: offer.id.clone(), sdp }).await?;
        let camera = offer.kind == ShareKind::Camera;
        let title = format!("{}{peer}", if camera { CAMERA_TITLE } else { VIEWER_TITLE });
        let settings = DataDir::default_path().and_then(|path| DataDir::new(path).checked_settings());
        let processor = settings.is_ok_and(|settings| !settings.on("stream_hardware"));
        let open: OpenViewer = if made_up() {
            Box::new(|_, coding| Ok(Box::new(Hidden::open(Arc::new(Mutex::new(Seen::default())), coding)?)))
        } else {
            Box::new(move |software, coding| desktop::open_viewer(&title, software || processor, coding))
        };
        let (link, sound) = link.split_sound();
        if offer.sound {
            hear(sound);
        }
        let running = session::watch(link, open, self.events(&offer.id));
        self.watching.insert(offer.id, Watching { peer, kind: offer.kind, running: Some(running) });
        Ok(())
    }

    /// Ends only what this side shares: the camera, or the screen.
    async fn stop(&mut self, client: &Client, camera: bool) -> Result<()> {
        let ours: Vec<Ours> = self.ours.extract_if(.., |ours| (ours.kind == ShareKind::Camera) == camera).collect();
        if ours.is_empty() {
            say!("{}", if camera { "your camera is off" } else { "you are not sharing" });
            return Ok(());
        }
        for Ours { id, peer, running, .. } in ours {
            // At the same time: whoever only sees the connection end cannot tell why. The room may be closed already.
            let stopped = ShareSignal::Stopped { id };
            let _ = tokio::join!(client.share_signal(&peer, &stopped), finish(running));
        }
        say!("{}", if camera { "camera off" } else { "screen share stopped" });
        Ok(())
    }

    /// Stops watching. The other person's share ends, ours goes on.
    async fn leave(&mut self, client: &Client, name: Option<&str>, camera: bool) -> Result<()> {
        let fits = |watching: &Watching| {
            (watching.kind == ShareKind::Camera) == camera
                && name.is_none_or(|name| watching.peer.eq_ignore_ascii_case(name))
        };
        let ids: Vec<String> = self.watching.iter().filter(|(_, w)| fits(w)).map(|(id, _)| id.clone()).collect();
        if ids.is_empty() {
            return Err(Error::Invalid("you are not watching a share"));
        }
        for id in ids {
            let Some(Watching { peer, running, .. }) = self.watching.remove(&id) else { continue };
            let stopped = ShareSignal::Stopped { id };
            let _ = tokio::join!(client.share_signal(&peer, &stopped), finish(running));
            say!("no longer watching {peer}{}", if camera { "'s camera" } else { "" });
        }
        Ok(())
    }

    fn pause(&self, paused: bool) -> Result<()> {
        let screens = self.ours.iter().filter(|ours| ours.kind != ShareKind::Camera);
        let mut running = screens.filter_map(|ours| ours.running.as_ref()).peekable();
        if running.peek().is_none() {
            return Err(Error::Invalid("you are not sharing"));
        }
        running.for_each(|running| running.pause(paused));
        self.ours.iter().for_each(|ours| ours.paused.store(paused, Ordering::Relaxed));
        say!("{}", if paused { "screen share paused" } else { "screen share resumed" });
        Ok(())
    }

    fn stats(&self) {
        if self.ours.is_empty() && self.watching.is_empty() {
            say!("no active screen share");
        }
        for ours in &self.ours {
            let doing = if ours.kind == ShareKind::Camera { "camera for" } else { "sharing with" };
            match &ours.running {
                Some(running) => {
                    let paused = ours.kind != ShareKind::Camera && ours.paused.load(Ordering::Relaxed);
                    let paused = if paused { " (paused)" } else { "" };
                    say!("{doing} {}{paused}: {}", ours.peer, describe(&running.report(), "sent"));
                }
                None => say!("{doing} {}: waiting for them to accept", ours.peer),
            }
        }
        for watching in self.watching.values() {
            if let Some(running) = &watching.running {
                let whose = if watching.kind == ShareKind::Camera { "'s camera" } else { "" };
                say!("watching {}{whose}: {}", watching.peer, describe(&running.report(), "shown"));
            }
        }
    }

    /// Something the other person's client said about a share.
    pub async fn signal(&mut self, client: &Client, peer: &str, signal: ShareSignal) {
        match signal {
            ShareSignal::Offer(offer) => {
                let (code, (width, height)) = (&offer.id[..CODE], offer.size);
                let (doing, command) = match offer.kind {
                    ShareKind::Camera => ("show you their camera", "camera"),
                    _ => ("share their screen", "share"),
                };
                say!("{peer} wants to {doing} ({width}x{height}).");
                say!("Type /{command} accept {code} or /{command} decline {code}");
                self.offers.push((peer.to_owned(), offer));
                // Nobody can pile them up.
                if self.offers.len() > MOST_OFFERS {
                    self.offers.remove(0);
                }
            }
            ShareSignal::Answer { id, sdp } => {
                let events = self.events(&id);
                let Some(ours) = self.ours.iter_mut().find(|ours| ours.id == id && same(&ours.peer, peer)) else {
                    return;
                };
                let Some((pending, open)) = ours.waiting.take() else { return };
                if ours.kind == ShareKind::Camera && ours.offered.elapsed() > CAMERA_OFFER_LASTS {
                    say!("{peer} accepted your camera after a long time, so it stays off; /camera on asks again");
                    self.ours.retain(|ours| ours.id != id);
                    let _ = client.share_signal(peer, &ShareSignal::Stopped { id }).await;
                    return;
                }
                match pending.accept(&sdp) {
                    Ok(link) => {
                        ours.sound = ours.wants_sound.then(|| link.sound.clone());
                        // The small pictures of a camera are no work for it.
                        let engine = ours.kind != ShareKind::Camera && on_the_card();
                        ours.running = Some(session::send(link, open, ours.wish, ours.size, engine, events));
                    }
                    Err(problem) => {
                        say!("{} failed: {problem}", title(ours.kind));
                        self.ours.retain(|ours| ours.id != id);
                    }
                }
            }
            ShareSignal::Declined { id } => {
                if let Some(ours) = self.take_ours(&id, peer) {
                    finish(ours.running).await;
                    say!("{} declined by the other person", title(ours.kind));
                }
            }
            ShareSignal::Stopped { id } => {
                let offer = self.offers.iter().position(|(from, offer)| offer.id == id && same(from, peer));
                let offer = offer.map(|index| self.offers.remove(index).1);
                let (kind, running) = match self.take_ours(&id, peer) {
                    Some(ours) => (ours.kind, ours.running),
                    None if self.watching.get(&id).is_some_and(|watching| same(&watching.peer, peer)) => {
                        let Some(watching) = self.watching.remove(&id) else { return };
                        (watching.kind, watching.running)
                    }
                    None => match offer {
                        Some(offer) => (offer.kind, None),
                        None => return,
                    },
                };
                finish(running).await;
                say!("{} ended by the other person", title(kind));
            }
        }
    }

    fn take_ours(&mut self, id: &str, peer: &str) -> Option<Ours> {
        let index = self.ours.iter().position(|ours| ours.id == id && same(&ours.peer, peer))?;
        Some(self.ours.remove(index))
    }

    /// We are leaving: everything ends, without a word to those who will notice anyway.
    pub async fn stop_all(&mut self) {
        self.offers.clear();
        for mut ours in std::mem::take(&mut self.ours) {
            ours.listening = None;
            finish(ours.running).await;
        }
        for (_, watching) in std::mem::take(&mut self.watching) {
            finish(watching.running).await;
        }
    }

    /// The room is closed: nothing can be agreed on any more, so nothing keeps running.
    pub async fn peer_left(&mut self, peer: &str) {
        self.offers.retain(|(from, _)| !same(from, peer));
        let gone: Vec<Ours> = self.ours.extract_if(.., |ours| same(&ours.peer, peer)).collect();
        for ours in gone {
            finish(ours.running).await;
            say!("{}", if ours.kind == ShareKind::Camera { "camera off" } else { "screen share stopped" });
        }
        let gone: Vec<Watching> =
            self.watching.extract_if(|_, watching| same(&watching.peer, peer)).map(|(_, watching)| watching).collect();
        for watching in gone {
            finish(watching.running).await;
        }
    }

    pub async fn news(&mut self, client: &Client, News::Media(id, event): News) {
        match event {
            Event::Started(engine) => {
                if engine.starts_with("CPU")
                    && engine != VP8_ENGINE
                    && let Some(problem) = desktop::engine_problem()
                {
                    say!("{problem}, so the processor does the video work and the quality is lower");
                }
                if let Some(ours) = self.ours.iter_mut().find(|ours| ours.id == id) {
                    ours.listen().await;
                    say!("{}: {} sees your {} ({engine})", title(ours.kind), ours.peer, what(ours.kind));
                    if ours.kind != ShareKind::Camera && !desktop::outline() {
                        say!("the outline around it is off; /share status shows what you share, /share stop ends it");
                    }
                } else if let Some(watching) = self.watching.get(&id) {
                    let what = if watching.kind == ShareKind::Camera { "camera" } else { "screen" };
                    say!("{}: showing {}'s {what} ({engine})", title(watching.kind), watching.peer);
                }
            }
            Event::Changed(settings) => {
                let kind = self.ours.iter().find(|ours| ours.id == id).map_or(ShareKind::Screen, |ours| ours.kind);
                say!("{}: now {}x{} at {} fps", title(kind), settings.width, settings.height, settings.fps);
            }
            Event::Ended(reason) => {
                let ours = self.ours.iter().position(|ours| ours.id == id).map(|index| self.ours.remove(index));
                let (peer, kind) = match (ours, self.watching.remove(&id)) {
                    (Some(ours), _) => (ours.peer, ours.kind),
                    (None, Some(watching)) => (watching.peer, watching.kind),
                    (None, None) => return, // Already ended by a command or by the other side's message.
                };
                let _ = client.share_signal(&peer, &ShareSignal::Stopped { id }).await;
                say!("{} ended{}", title(kind), reason.map(|reason| format!(": {reason}")).unwrap_or_default());
            }
        }
    }
}

/// Before anything is shared: where the codec for the CPU is, and whether it may be used.
pub fn use_codec_setting() {
    if let Ok(data) = DataDir::default_path().map(DataDir::new) {
        // An unreadable file does not switch anything on.
        codec::configure(data.codec_folder(), data.local().is_ok_and(|local| local.cisco_codec));
    }
}

/// `/codec`. Cisco's conditions: the user can switch it, and reads whose it is here.
pub fn codec_command(word: Option<&str>) -> Result<()> {
    let data = DataDir::new(DataDir::default_path()?);
    match word {
        None => {}
        Some("on" | "off") => {
            data.save_local(&Local { cisco_codec: word == Some("on"), ..data.local()? })?;
            use_codec_setting();
        }
        Some("licence" | "license") => {
            say!("{}", codec::LICENCE);
            say!("The VP8 decoder in this program:\n\n{}", codec::VP8_LICENCE);
            return Ok(());
        }
        Some(_) => return Err(invalid("use: /codec | /codec on|off | /codec licence")),
    }
    say!("{}", codec::NOTICE);
    say!("It is used where the graphics card cannot do the video work, and is fetched from Cisco when needed first.");
    let state = match (data.local()?.cisco_codec, codec::present()) {
        (false, _) => "off: without a video engine you cannot share or watch",
        (true, true) => "on, already on this computer",
        (true, false) => "on, not needed so far",
    };
    say!("codec: {state}. /codec on|off switches it for new shares, /codec licence shows its licence");
    Ok(())
}

fn outline_status() -> &'static str {
    if cfg!(not(windows)) {
        "outline around what you share: none on this system, nothing to switch"
    } else if desktop::outline() {
        "outline around what you share: on"
    } else {
        "outline around what you share: off"
    }
}

fn same(one: &str, other: &str) -> bool {
    one.to_lowercase() == other.to_lowercase()
}

/// Waits until screen, camera or window is released, without holding up the network.
async fn finish(running: Option<Running>) {
    let done = tokio::task::spawn_blocking(move || drop(running));
    let _ = tokio::time::timeout(Duration::from_secs(3), done).await;
}

fn what(kind: ShareKind) -> &'static str {
    match kind {
        ShareKind::Screen => "screen",
        ShareKind::Window => "window",
        ShareKind::Camera => "camera",
    }
}

fn title(kind: ShareKind) -> &'static str {
    if kind == ShareKind::Camera { "camera" } else { "screen share" }
}

fn list(targets: &Targets) {
    let windows = shareable(targets);
    if windows.is_empty() {
        say!("no shareable windows found");
        return;
    }
    say!("windows you can share:");
    let windows: Vec<_> = windows.iter().map(|window| (printable(&window.title), printable(&window.app))).collect();
    rows(&windows, screen::size().0).iter().for_each(|row| say!("{row}"));
    say!("share one with /share --window <number or part of the title>");
    if targets.monitors.len() > 1 {
        let names: Vec<String> = (1..).zip(&targets.monitors).map(|(n, name)| format!("{n}. {name}")).collect();
        say!("displays, for --monitor: {}", names.join(", "));
    }
}

/// One line for each window, numbered, with the programs below each other.
fn rows(windows: &[(String, String)], width: usize) -> Vec<String> {
    let digits = windows.len().to_string().len();
    let widest = |of: fn(&(String, String)) -> &String| windows.iter().map(|w| of(w).width()).max().unwrap_or(0);
    // "  1. " before the title, "  (" and ")" around the program.
    let room = width.saturating_sub(digits + 8 + widest(|window| &window.1)).clamp(MOST_TITLE.0, MOST_TITLE.1);
    let titles = widest(|window| &window.0).min(room);
    let row = |(number, (title, app)): (usize, &(String, String))| {
        format!("  {number:digits$}. {}  ({app})", screen::pad(&screen::cut(title, room), titles))
    };
    (1..).zip(windows).map(row).collect()
}

fn describe(report: &Report, done: &str) -> String {
    let size = report.settings.map(|s| format!("{}x{} at {} fps, ", s.width, s.height, s.fps)).unwrap_or_default();
    format!(
        "{size}{:.1} pictures {done} per second, longest gap {:.0} ms ({:.1} and {:.0} ms since it began), \
         {:.1} Mbit/s, {}",
        report.fps,
        report.longest_gap_ms,
        report.total_fps,
        report.total_longest_gap_ms,
        report.megabits,
        report.engine
    ) + &report.far.map(over_there).unwrap_or_default()
}

/// What sends well can still arrive badly. Nothing when all is well.
fn over_there(far: Far) -> String {
    let ms = |time: Duration| time.as_millis();
    let mut text = String::new();
    if far.waits > 0 {
        let times = if far.waits == 1 { "once".into() } else { format!("{} times", far.waits) };
        text += &format!("; their picture stood still {times}, up to {} ms", ms(far.longest_wait));
    }
    if far.latest > Duration::from_millis(500) {
        text += &format!("; the line holds pictures up by {} ms now, {} ms at worst", ms(far.late), ms(far.latest));
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;

    fn targets() -> Targets {
        let window =
            |id: &str, title: &str, app: &str| desktop::Window { id: id.into(), title: title.into(), app: app.into() };
        Targets {
            monitors: vec!["eDP-1".into(), "DP-2".into()],
            windows: vec![
                window("a", "Notes", "editor"),
                window("b", "Wire screen share - bob", "wire-share"),
                window("c", "My Notes, long", "browser"),
            ],
        }
    }

    fn parsed(line: &str) -> Result<Options> {
        parse(&words(line), &targets(), &saved(serde_json::json!({})))
    }

    fn saved(value: serde_json::Value) -> Settings {
        Settings::new(value.as_object().unwrap())
    }

    #[test]
    fn saved_choices_count_until_something_else_is_said() {
        let game = saved(serde_json::json!({"stream_profile": "gaming", "stream_resolution": 4, "stream_fps": 3,
            "stream_bitrate": 5, "stream_source": "window", "stream_window": "Notes"}));
        let gaming = Wish { size: Some((1920, 1080)), fps: Some(60), bitrate: Some(20_000_000) };
        let parsed = |line: &str| parse(&words(line), &targets(), &game).unwrap();
        assert_eq!(parsed(""), Options { wish: gaming, target: Some(Target::Window("a".into())), sound: false });
        assert!(parsed("--audio").sound && !parsed("--audio --no-audio").sound);
        assert_eq!(parsed("--quality auto").wish, Wish::default());
        assert_eq!(parsed("--fps 30 --monitor 2").target, Some(Target::Monitor("DP-2".into())));
        let gone = saved(serde_json::json!({"stream_source": "window", "stream_window": "Closed"}));
        assert!(parse(&[], &targets(), &gone).is_err());
        assert_eq!(
            parse(&[], &targets(), &saved(serde_json::json!({"stream_monitor": 9}))).unwrap().target,
            Some(Target::Monitor("eDP-1".into())),
            "that display is not connected"
        );
    }

    #[test]
    fn trouble_on_the_other_side_is_named_and_nothing_else() {
        let ms = Duration::from_millis;
        let far = Far { waits: 0, longest_wait: ms(0), late: ms(80), latest: ms(300) };
        assert_eq!(over_there(far), "");
        let far = Far { waits: 1, longest_wait: ms(700), ..far };
        assert_eq!(over_there(far), "; their picture stood still once, up to 700 ms");
        let far = Far { waits: 3, latest: ms(2100), ..far };
        let late = "; the line holds pictures up by 80 ms now, 2100 ms at worst";
        assert_eq!(over_there(far), format!("; their picture stood still 3 times, up to 700 ms{late}"));
    }

    #[test]
    fn quoted_titles_stay_together() {
        assert_eq!(words(r#"--window "my  notes" --fps 60 '' "#), ["--window", "my  notes", "--fps", "60", ""]);
    }

    #[test]
    fn windows_are_found_by_number_title_part_and_program() {
        let id = |line: &str| match parsed(line).unwrap().target {
            Some(Target::Window(id)) => id,
            other => panic!("{other:?}"),
        };
        assert_eq!(id("--window 1"), "a");
        assert_eq!(id("--window 2"), "c", "our own viewer is not in the list");
        assert_eq!(id("--window notes"), "a", "the whole title wins");
        assert_eq!(id("--window 'notes, L'"), "c");
        assert_eq!(id("--window browser"), "c");
        assert!(parsed("--window 9").is_err());
        assert!(parsed("--window 'screen share'").is_err());
    }

    #[test]
    fn quality_choices_are_the_same_as_in_python() {
        assert_eq!(parsed("").unwrap().wish, Wish::default());
        assert_eq!(parsed("--quality auto").unwrap().wish, Wish::default());
        let wish = |size, fps| Wish { size: Some(size), fps: Some(fps), bitrate: None };
        assert_eq!(
            parsed("--quality manual").unwrap().wish,
            Wish { bitrate: Some(8_000_000), ..wish((1280, 720), 30) }
        );
        assert_eq!(parsed("--res 1080p --fps 24 --no-audio").unwrap().wish, wish((1920, 1080), 24));
        assert_eq!(parsed("--res 2560x1440").unwrap().wish, wish((2560, 1440), 60));
        assert_eq!(parsed("--monitor 2").unwrap().target, Some(Target::Monitor("DP-2".into())));
        assert_eq!(parsed("--monitor edp-1").unwrap().target, Some(Target::Monitor("eDP-1".into())));
        for bad in ["--fps 61", "--fps", "--res 5p", "--quality best", "--monitor 3", "--monitor 0", "--what 1"] {
            assert!(parsed(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn windows_are_listed_in_columns() {
        let window = |title: &str, app: &str| (title.to_owned(), app.to_owned());
        let mut windows = vec![window("Notes", "editor"), window("Garden plan, a long title", "web")];
        assert_eq!(rows(&windows, 80)[0], "  1. Notes                      (editor)");
        assert_eq!(rows(&windows, 80)[1], "  2. Garden plan, a long title  (web)");
        assert_eq!(rows(&windows, 34)[1], "  2. Garden plan, a lon…  (web)");
        windows.resize(10, window("x", "y"));
        let rows = rows(&windows, usize::MAX);
        assert!(rows[0].starts_with("   1. Notes ") && rows[9].starts_with("  10. x "), "{rows:#?}");
    }
}
