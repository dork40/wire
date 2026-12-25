//! `/call` and `/voice`: who is in the call, and the sound behind it.
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use wire_core::settings::microphone;
use wire_core::store::{DataDir, Local};
use wire_core::voice::VoiceSignal;
use wire_core::{Error, Result, printable};
use wire_p2p::client::Client;
use wire_voice::device::{self, Choice, Info, Running};
use wire_voice::engine::{self, Effects, Engine};
use wire_voice::sounds::Playing;

use crate::notify;

pub const USAGE: &str = "use: /voice stats | devices | input <n> | output <n> | mode open|ptt | ptt off | talk on|off | mute | unmute | \
deafen | undeafen | volume <name> <0-200> | echo on|off | noise 0-3 | gain on|off";
/// As for the camera.
const OFFER_LASTS: Duration = Duration::from_secs(90);
const EVERY: Duration = Duration::from_secs(2);

fn invalid(text: impl Into<String>) -> Error {
    Error::Media(text.into())
}

/// Something that happened next to the user's commands.
pub enum News {
    /// Time to tell the others how they arrive.
    Tick,
    Say(String),
    /// From `wire talk on|off|toggle`, for keys bound in the desktop.
    Talk(Option<bool>),
}

type Routes = Arc<Mutex<HashMap<String, mpsc::Sender<Vec<u8>>>>>;

struct Call {
    engine: Engine,
    /// Dropping it switches the microphone off.
    _running: Running,
    routes: Routes,
    /// By lower-case name, the name as they write it.
    partners: HashMap<String, String>,
    ticker: tokio::task::JoinHandle<()>,
    start: Instant,
}

impl Drop for Call {
    fn drop(&mut self) {
        self.ticker.abort();
    }
}

fn routes(routes: &Routes) -> MutexGuard<'_, HashMap<String, mpsc::Sender<Vec<u8>>>> {
    routes.lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct Calls {
    news: mpsc::UnboundedSender<News>,
    call: Option<Call>,
    /// Who wants to talk with us, and whether they know Opus.
    offered: HashMap<String, bool>,
    /// Whom we have asked. Nobody else can switch our microphone on by "accepting".
    asked: HashMap<String, Instant>,
    /// Someone in our call has named them.
    mesh: HashSet<String>,
    muted: bool,
    deafened: bool,
    talking: bool,
    ringing: Option<Playing>,
}

struct Settings {
    push_to_talk: bool,
    effects: Effects,
    volumes: HashMap<String, f32>,
    devices: Choice,
}

fn data() -> Result<DataDir> {
    Ok(DataDir::new(DataDir::default_path()?))
}

impl Settings {
    /// The meaning and the defaults of the Python client, except that the microphone is open.
    fn load() -> Result<Settings> {
        let (settings, local) = (data()?.settings()?, data()?.local()?);
        let push_to_talk = data()?.checked_settings()?.push_to_talk();
        let switch =
            |name: &str, default: bool| settings.get(name).and_then(|value| value.as_bool()).unwrap_or(default);
        let effects = switch("voice_effects", true);
        let noise = settings.get("voice_noise").and_then(|value| value.as_u64()).unwrap_or(if effects { 2 } else { 0 });
        let volumes = settings.get("voice_volumes").and_then(|value| value.as_object());
        let volumes = volumes
            .into_iter()
            .flatten()
            .filter_map(|(name, percent)| Some((name.clone(), percent.as_f64()? as f32 / 100.0)));
        let name = |name: String| (!name.is_empty()).then_some(name);
        Ok(Settings {
            push_to_talk,
            effects: Effects {
                echo: switch("voice_echo", effects),
                noise: noise.min(3) as u8,
                gain: switch("voice_gain", true),
            },
            volumes: volumes.collect(),
            devices: Choice { microphone: name(local.microphone), speaker: name(local.speaker) },
        })
    }
}

impl Calls {
    pub fn new() -> (Calls, mpsc::UnboundedReceiver<News>) {
        let (news, receiver) = mpsc::unbounded_channel();
        let calls = Calls {
            news,
            call: None,
            offered: HashMap::new(),
            asked: HashMap::new(),
            mesh: HashSet::new(),
            muted: false,
            deafened: false,
            talking: false,
            ringing: None,
        };
        (calls, receiver)
    }

    pub fn active(&self) -> bool {
        self.call.is_some() || !self.asked.is_empty()
    }

    /// The microphone is on.
    pub fn connected(&self) -> bool {
        self.call.is_some()
    }

    /// Quiet, as soon as nobody waits for an answer or one has been given.
    fn answered(&mut self) {
        if self.offered.is_empty() || self.connected() {
            self.ringing = None;
        }
    }

    /// Asks these people. Those already in the call are left out.
    pub async fn ask(&mut self, client: &Client, names: &[String]) -> Result<()> {
        for name in names {
            let key = name.to_lowercase();
            if self.call.as_ref().is_some_and(|call| call.partners.contains_key(&key)) {
                say!("{name} is already in the call");
                continue;
            }
            self.asked.insert(key, Instant::now());
            client.voice_signal(name, VoiceSignal::Offer { opus: true, mesh: false }).await?;
            say!("calling {name}; waiting for them to accept");
        }
        Ok(())
    }

    /// Nobody shall be surprised by a microphone that goes on because an old question is answered.
    fn waiting_for(&self, key: &str) -> bool {
        self.asked.get(key).is_some_and(|at| at.elapsed() < OFFER_LASTS)
    }

    pub async fn accept(&mut self, client: &Client, name: &str) -> Result<()> {
        let key = name.to_lowercase();
        let opus = *self.offered.get(&key).ok_or(Error::Invalid("no voice call request from that person"))?;
        // When there is no microphone the offer stays, and the other side is not told a lie.
        self.join(client, name, opus).await?;
        self.offered.remove(&key);
        self.answered();
        client.voice_signal(name, VoiceSignal::Accept { opus: true }).await?;
        self.tell_everyone(client).await
    }

    pub async fn decline(&mut self, client: &Client, name: &str) -> Result<()> {
        self.offered.remove(&name.to_lowercase()).ok_or(Error::Invalid("no voice call request from that person"))?;
        self.answered();
        client.voice_signal(name, VoiceSignal::End).await?;
        say!("voice call declined");
        Ok(())
    }

    /// Without a name the whole call.
    pub async fn hang_up(&mut self, client: &Client, name: Option<&str>) -> Result<()> {
        let only = name.map(str::to_lowercase);
        let mut names: Vec<String> = self.asked.keys().cloned().collect();
        names.extend(self.call.iter().flat_map(|call| call.partners.values().cloned()));
        names.retain(|name| only.as_ref().is_none_or(|only| *only == name.to_lowercase()));
        if names.is_empty() {
            return Err(Error::Invalid("no active voice call"));
        }
        for name in names {
            client.voice_signal(&name, VoiceSignal::End).await?;
            if !self.leave(&name).await {
                say!("no longer calling {name}");
            }
        }
        Ok(())
    }

    pub async fn signal(&mut self, client: &Client, peer: &str, signal: VoiceSignal) {
        if let Err(error) = self.react(client, peer, signal).await {
            say!("voice call with {peer} failed: {error}");
            let _ = client.voice_signal(peer, VoiceSignal::End).await;
        }
    }

    async fn react(&mut self, client: &Client, peer: &str, signal: VoiceSignal) -> Result<()> {
        let key = peer.to_lowercase();
        let partner = self.call.as_ref().is_some_and(|call| call.partners.contains_key(&key));
        match signal {
            VoiceSignal::Offer { opus, mesh } => {
                self.offered.insert(key.clone(), opus);
                // They have pressed "call" as well, or someone in our call has added them: nobody has to be asked.
                if self.waiting_for(&key) || (mesh && self.call.is_some() && self.mesh.contains(&key)) {
                    return self.accept(client, peer).await;
                }
                // A second caller only writes: everybody in the call would hear the ringing.
                self.ringing = if self.connected() { None } else { notify::ring() };
                notify::toast(&format!("{peer} is calling"));
                say!("{peer} wants a voice call. Type /acceptcall {peer} or /declinecall {peer}");
            }
            VoiceSignal::Accept { opus } if self.waiting_for(&key) => {
                self.asked.remove(&key);
                self.offered.remove(&key);
                self.join(client, peer, opus).await?;
                self.tell_everyone(client).await?;
            }
            VoiceSignal::Accept { .. } if !partner => {
                self.asked.remove(&key);
                say!("{peer} answered too late; /call to try again");
                client.voice_signal(peer, VoiceSignal::End).await?;
            }
            VoiceSignal::End => {
                let asked = self.asked.remove(&key).is_some();
                if self.offered.remove(&key).is_some() {
                    say!("{peer} no longer wants to call");
                } else if !self.leave(peer).await && asked {
                    say!("{peer} declined the voice call");
                }
            }
            VoiceSignal::Roster(names) if partner => self.complete(client, names).await?,
            VoiceSignal::Ping(t) if partner => client.voice_signal(peer, VoiceSignal::Pong(t)).await?,
            VoiceSignal::Pong(t) => {
                if let Some(call) = &self.call {
                    call.engine.round_trip(&key, (call.start.elapsed().as_secs_f64() - t) * 1000.0);
                }
            }
            VoiceSignal::Report { loss, jitter } => {
                if let Some(call) = &self.call {
                    call.engine.their_report(&key, loss, jitter);
                }
            }
            _ => {}
        }
        self.answered();
        Ok(())
    }

    /// Everyone shall hear everyone, not only the one who added them.
    async fn complete(&mut self, client: &Client, names: Vec<String>) -> Result<()> {
        let me = client.name().to_lowercase();
        for name in names {
            let known = self.call.as_ref().is_some_and(|call| call.partners.contains_key(&name));
            if name == me || known {
                continue;
            }
            self.mesh.insert(name.clone());
            // One side calls, so that two offers never cross.
            if me < name && !self.waiting_for(&name) {
                self.asked.insert(name.clone(), Instant::now());
                client.voice_signal(&name, VoiceSignal::Offer { opus: true, mesh: true }).await?;
            }
        }
        Ok(())
    }

    async fn tell_everyone(&self, client: &Client) -> Result<()> {
        let Some(call) = self.call.as_ref().filter(|call| call.partners.len() > 1) else { return Ok(()) };
        let mut names: Vec<String> = call.partners.keys().cloned().collect();
        names.push(client.name().to_lowercase());
        names.sort();
        for name in call.partners.values() {
            client.voice_signal(name, VoiceSignal::Roster(names.clone())).await?;
        }
        Ok(())
    }

    async fn join(&mut self, client: &Client, name: &str, opus: bool) -> Result<()> {
        let (key, settings) = (name.to_lowercase(), Settings::load()?);
        if self.call.is_none() {
            self.call = Some(self.open(&settings).await?);
        }
        let Some(call) = &mut self.call else { return Ok(()) };
        let volume = settings.volumes.get(&key).copied().unwrap_or(1.0);
        call.engine.add(&key, opus, volume).map_err(Error::Media)?;
        let (engine, from) = (call.engine.clone(), key.clone());
        let route = client.voice_route(name, Box::new(move |sound| engine.received(&from, &sound))).await;
        match route {
            Ok(route) => drop(routes(&call.routes).insert(key.clone(), route)),
            Err(error) => {
                call.engine.remove(&key);
                if call.partners.is_empty() {
                    self.close().await;
                }
                return Err(error);
            }
        }
        call.partners.insert(key, name.to_owned());
        let how = match () {
            () if call.engine.muted() => "MUTED, /unmute to talk",
            () if settings.push_to_talk => "push-to-talk, /voice talk on",
            () => "on, /mute or Ctrl+T to mute",
        };
        let codec = if opus { "opus" } else { "raw sound, their Wire is older" };
        say!("voice call connected with {name} ({codec}); microphone: {how}; /hangup to end, /voice stats");
        Ok(())
    }

    /// Switches microphone and speaker on.
    async fn open(&mut self, settings: &Settings) -> Result<Call> {
        let table = Routes::default();
        let outgoing = table.clone();
        let send = move |name: &str, sound: &[u8]| {
            if let Some(route) = routes(&outgoing).get(name) {
                let _ = route.try_send(sound.to_vec());
            }
        };
        let (effects, choice) = (settings.effects, settings.devices.clone());
        let news = self.news.clone();
        let notify = move |text: &str| drop(news.send(News::Say(text.to_owned())));
        // Opening waits for the sound server.
        let opened = tokio::task::spawn_blocking(move || {
            let (engine, microphone, speaker) = engine::start(effects, send)?;
            device::open(choice, microphone, speaker, notify).map(|running| (engine, running))
        });
        let (engine, running) = opened.await.map_err(|_| Error::Invalid("internal error"))?.map_err(Error::Media)?;
        engine.push_to_talk(settings.push_to_talk);
        self.talking = false;
        engine.mute(self.muted);
        engine.deafen(self.deafened);
        let news = self.news.clone();
        let ticker = tokio::spawn(async move {
            while news.send(News::Tick).is_ok() {
                tokio::time::sleep(EVERY).await;
            }
        });
        let (partners, start) = (HashMap::new(), Instant::now());
        Ok(Call { engine, _running: running, routes: table, partners, ticker, start })
    }

    async fn close(&mut self) {
        if let Some(call) = self.call.take() {
            // Waits until the microphone is off.
            let _ = tokio::task::spawn_blocking(move || drop(call)).await;
        }
        self.mesh.clear();
        self.talking = false;
        // The next call begins like any other. Somebody asked during this one may still answer, though, and whoever has muted
        // themselves would not expect to be heard then.
        self.asked.retain(|_, at| at.elapsed() < OFFER_LASTS);
        if self.asked.is_empty() {
            (self.muted, self.deafened) = (false, false);
        }
    }

    /// False when they were not in the call.
    async fn leave(&mut self, name: &str) -> bool {
        let key = name.to_lowercase();
        self.asked.remove(&key);
        let Some(call) = &mut self.call else { return false };
        if call.partners.remove(&key).is_none() {
            return false;
        }
        call.engine.remove(&key);
        routes(&call.routes).remove(&key);
        say!("voice call with {name} ended");
        if call.partners.is_empty() {
            self.close().await;
        }
        true
    }

    /// The connection with this person is gone.
    pub async fn peer_left(&mut self, name: &str) {
        self.offered.remove(&name.to_lowercase());
        self.answered();
        self.leave(name).await;
    }

    pub async fn news(&mut self, client: &Client, news: News) {
        match news {
            News::Say(text) => say!("{text}"),
            News::Talk(on) => {
                let on = on.unwrap_or(!self.talking);
                if self.call.is_some() && on != self.talking {
                    self.talk(on);
                }
            }
            News::Tick => {
                let Some(call) = &self.call else { return };
                for report in call.engine.reports() {
                    let Some(name) = call.partners.get(&report.name) else { continue };
                    let round = |value: f64, digits: f64| (value * digits).round() / digits;
                    let arrives =
                        VoiceSignal::Report { loss: round(report.loss, 100.0), jitter: round(report.jitter_ms, 10.0) };
                    let _ = client.voice_signal(name, VoiceSignal::Ping(call.start.elapsed().as_secs_f64())).await;
                    let _ = client.voice_signal(name, arrives).await;
                }
            }
        }
    }

    /// The state of the microphone and who is speaking, for the line above the prompt. Empty without a call.
    pub fn label(&self) -> String {
        let Some(call) = &self.call else { return String::new() };
        let microphone = match () {
            () if call.engine.muted() => "MUTED (Ctrl+T)",
            () if !call.engine.waits_for_key() => "microphone on (Ctrl+T mutes)",
            () if self.talking => "push-to-talk: talking",
            () => "push-to-talk: silent",
        };
        let mut names: Vec<String> = call.engine.reports().into_iter().filter(|r| r.speaking).map(|r| r.name).collect();
        names.extend((call.engine.speaking() && !call.engine.muted()).then(|| "you".into()));
        let deafened = if call.engine.deafened() { ", deafened" } else { "" };
        let speaking = if names.is_empty() { String::new() } else { format!("  {} speaking", names.join(", ")) };
        format!(" call: {microphone}{deafened}{speaking}")
    }

    /// After the menu: a call that is going on follows.
    pub fn settings_changed(&mut self) {
        let applied = self.apply();
        if let (Ok(()), Some(call), Ok(settings)) = (applied, &self.call, Settings::load()) {
            call._running.choose(settings.devices);
        }
    }

    fn talk(&mut self, on: bool) {
        self.talking = on;
        if let Some(call) = &self.call {
            call.engine.talk(on);
        }
    }

    /// Ctrl+T: mutes, or ends that.
    pub async fn switch_microphone(&mut self) -> Result<()> {
        if !self.active() {
            return Err(Error::Invalid("no active voice call"));
        }
        self.command(&[if self.muted || self.deafened { "unmute" } else { "mute" }]).await
    }

    pub async fn command(&mut self, words: &[&str]) -> Result<()> {
        let on = |word: &str| match word {
            "on" => Ok(true),
            "off" => Ok(false),
            _ => Err(Error::Invalid("say on or off")),
        };
        match words {
            [] | ["stats"] => self.stats(),
            ["devices"] => show_devices(&list().await?),
            [which @ ("input" | "output"), number] => {
                let list = list().await?;
                let devices = if *which == "input" { &list.microphones } else { &list.speakers };
                let device = pick(devices, number)?;
                let local = data()?.local()?;
                let name = device.map(|device| device.name.clone()).unwrap_or_default();
                data()?.save_local(&if *which == "input" {
                    Local { microphone: name, ..local }
                } else {
                    Local { speaker: name, ..local }
                })?;
                if let Some(call) = &self.call {
                    call._running.choose(Settings::load()?.devices);
                }
                say!(
                    "voice {which}: {}",
                    device.map_or("what the system uses".into(), |device| printable(&device.label))
                );
            }
            // Python takes the key here and watches the keyboard. A terminal on Wayland cannot.
            ["ptt", key] => {
                let mode = if *key == "off" { "open" } else { "ptt" };
                return Box::pin(self.command(&["mode", mode])).await;
            }
            ["open"] => return Box::pin(self.command(&["mode", "open"])).await,
            ["mode", mode @ ("open" | "ptt")] => {
                let choice = microphone(*mode == "open").map(|(name, value)| (name.to_owned(), value));
                data()?.change_settings(|settings| settings.extend(choice))?;
                self.apply()?;
                say!("{}", if *mode == "open" { "voice is always on" } else { PUSH_TO_TALK });
            }
            ["talk", word] => {
                if self.call.is_none() {
                    return Err(Error::Invalid("no active voice call"));
                }
                self.talk(on(word)?);
                say!("voice: {}", if self.talking { "talking" } else { "silent" });
            }
            ["mute" | "unmute" | "deafen" | "undeafen"] => {
                match words[0] {
                    "mute" => self.muted = true,
                    // Whoever switches the microphone on wants to take part again.
                    "unmute" => (self.muted, self.deafened) = (false, false),
                    "deafen" => self.deafened = true,
                    _ => self.deafened = false,
                }
                if let Some(call) = &self.call {
                    call.engine.mute(self.muted);
                    call.engine.deafen(self.deafened);
                }
                let push_to_talk = self.call.as_ref().is_some_and(|call| call.engine.waits_for_key());
                let microphone = match () {
                    () if self.deafened => "muted, deafened; /unmute to take part again",
                    () if self.muted => "muted, nobody hears you; /unmute to talk again",
                    () if push_to_talk => "no longer muted; push-to-talk, /voice talk on",
                    () => "microphone on",
                };
                say!("voice: {microphone}{}", if self.call.is_some() { "" } else { " (from your next call on)" });
            }
            ["volume", name, percent] => {
                let percent: u32 = percent
                    .trim_end_matches('%')
                    .parse()
                    .ok()
                    .filter(|percent| *percent <= 200)
                    .ok_or(Error::Invalid("use: /voice volume <name> <0-200>"))?;
                let key = name.to_lowercase();
                data()?.change_settings(|settings| {
                    let volumes = settings.entry("voice_volumes").or_insert_with(|| serde_json::json!({}));
                    volumes[&key] = percent.into();
                })?;
                if let Some(call) = &self.call {
                    call.engine.set_volume(&key, percent as f32 / 100.0);
                }
                say!("voice volume for {name}: {percent}%");
            }
            [what @ ("echo" | "gain"), word] => {
                let on = on(word)?;
                data()?.change_settings(|settings| drop(settings.insert(format!("voice_{what}"), on.into())))?;
                self.apply()?;
                say!("{}: {word}", if *what == "echo" { "echo cancellation" } else { "auto volume" });
            }
            ["noise", level] => {
                let level = level
                    .parse()
                    .ok()
                    .filter(|level: &usize| *level <= 3)
                    .ok_or(Error::Invalid("use: /voice noise 0-3 (off, light, normal, strong)"))?;
                data()?.change_settings(|settings| drop(settings.insert("voice_noise".into(), level.into())))?;
                self.apply()?;
                say!("noise removal: {}", ["off", "light", "normal", "strong"][level]);
            }
            _ => return Err(invalid(USAGE)),
        }
        Ok(())
    }

    fn apply(&mut self) -> Result<()> {
        if let Some(call) = &self.call {
            let settings = Settings::load()?;
            call.engine.push_to_talk(settings.push_to_talk);
            call.engine.set_effects(settings.effects);
        }
        Ok(())
    }

    fn stats(&self) {
        let Some(call) = &self.call else { return say!("no active voice call") };
        let state = match () {
            () if call.engine.muted() => "muted",
            () if call.engine.speaking() => "talking",
            () => "silent",
        };
        say!("voice: opus 48 kHz, {state}{}", if call.engine.deafened() { ", deafened" } else { "" });
        for report in call.engine.reports() {
            let counts = report.counts;
            say!(
                "  {}: {} {}, {} packets, loss {:.1}% (repaired {}, concealed {}), jitter {:.1} ms, round trip {}, buffer {:.0} ms, volume {:.0}%",
                call.partners.get(&report.name).map_or(report.name.as_str(), String::as_str),
                if report.opus { "opus" } else { "raw sound" },
                if report.speaking { "speaking" } else { "silent" },
                counts.received,
                report.loss,
                counts.repaired,
                counts.concealed,
                report.jitter_ms,
                report.round_trip_ms.map_or("?".into(), |ms| format!("{ms:.0} ms")),
                report.buffer_ms,
                report.volume * 100.0,
            );
        }
    }
}

const PUSH_TO_TALK: &str =
    "voice is push-to-talk: /voice talk on|off, or bind keys in your desktop to \"wire talk on\" and \"wire talk off\"";

async fn list() -> Result<device::List> {
    let listed = tokio::task::spawn_blocking(device::list).await;
    listed.map_err(|_| Error::Invalid("internal error"))?.map_err(Error::Media)
}

/// 0 is the system's choice.
fn pick<'a>(devices: &'a [Info], number: &str) -> Result<Option<&'a Info>> {
    match number.parse::<usize>() {
        Ok(0) => Ok(None),
        Ok(number) if number <= devices.len() => Ok(Some(&devices[number - 1])),
        _ => Err(Error::Invalid("no such device; /voice devices lists them")),
    }
}

fn show_devices(list: &device::List) {
    let local = data().and_then(|data| data.local()).unwrap_or_default();
    for (title, devices, chosen, command) in [
        ("MICROPHONES", &list.microphones, &local.microphone, "input"),
        ("SPEAKERS", &list.speakers, &local.speaker, "output"),
    ] {
        say!("{title}  (/voice {command} <number>, 0 for what the system uses)");
        for (number, info) in devices.iter().enumerate() {
            let used = if chosen.is_empty() { info.default } else { info.name == *chosen };
            say!("  {}{}  {}", if used { "* " } else { "  " }, number + 1, printable(&info.label));
        }
    }
}

/// `wire talk on|off|toggle`, for a key binding: one letter for the running program.
fn letter(word: &str) -> Result<u8> {
    match word {
        "on" => Ok(b'1'),
        "off" => Ok(b'0'),
        "toggle" => Ok(b't'),
        _ => Err(Error::Invalid("use: wire talk on|off|toggle")),
    }
}

fn order(letter: &[u8]) -> Option<News> {
    match letter {
        b"1" => Some(News::Talk(Some(true))),
        b"0" => Some(News::Talk(Some(false))),
        b"t" => Some(News::Talk(None)),
        _ => None,
    }
}

#[cfg(unix)]
mod remote {
    use std::os::unix::net::UnixDatagram;
    use std::path::PathBuf;

    use super::*;

    /// In a folder that only this user can enter.
    fn path() -> Result<PathBuf> {
        let folder =
            std::env::var_os("XDG_RUNTIME_DIR").ok_or(Error::Invalid("there is no folder for running programs"))?;
        Ok(PathBuf::from(folder).join("wire-talk"))
    }

    pub fn talk(word: &str) -> Result<()> {
        let letter = letter(word)?;
        let socket = UnixDatagram::unbound()?;
        socket.send_to(&[letter], path()?).map_err(|_| Error::Invalid("Wire is not running"))?;
        Ok(())
    }

    /// The program started last gets the keys.
    pub fn listen(news: mpsc::UnboundedSender<News>) -> Result<()> {
        let path = path()?;
        let _ = std::fs::remove_file(&path);
        let socket = UnixDatagram::bind(&path)?;
        std::thread::spawn(move || {
            let mut data = [0; 8];
            while let Ok(length) = socket.recv(&mut data) {
                if order(&data[..length]).is_some_and(|order| news.send(order).is_err()) {
                    return;
                }
            }
        });
        Ok(())
    }
}

#[cfg(windows)]
mod remote {
    use std::io::Write;

    use tokio::io::AsyncReadExt;
    use tokio::net::windows::named_pipe::ServerOptions;

    use super::*;

    /// Windows lets only the user who made a pipe (and administrators) write to it, and nobody from the network with
    /// tokio's settings.
    fn path() -> String {
        format!(r"\\.\pipe\wire-talk-{}", std::env::var("USERNAME").unwrap_or_default())
    }

    pub fn talk(word: &str) -> Result<()> {
        let letter = letter(word)?;
        let pipe = std::fs::OpenOptions::new().write(true).open(path());
        pipe.and_then(|mut pipe| pipe.write_all(&[letter])).map_err(|_| Error::Invalid("Wire is not running"))
    }

    /// The program started first gets the keys. Needs the runtime.
    pub fn listen(news: mpsc::UnboundedSender<News>) -> Result<()> {
        let mut pipe = ServerOptions::new().access_outbound(false).first_pipe_instance(true).create(path())?;
        tokio::spawn(async move {
            while pipe.connect().await.is_ok() {
                let mut data = [0; 1];
                let read = pipe.read(&mut data).await.unwrap_or(0);
                if order(&data[..read]).is_some_and(|order| news.send(order).is_err()) || pipe.disconnect().is_err() {
                    return;
                }
            }
        });
        Ok(())
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[tokio::test(flavor = "multi_thread")]
        async fn keys_reach_the_running_program() {
            assert!(talk("on").is_err(), "nobody listens yet");
            let (news, mut received) = mpsc::unbounded_channel();
            listen(news).unwrap();
            for (word, wanted) in [("on", Some(true)), ("off", Some(false)), ("toggle", None)] {
                // Between two keys the pipe is busy for a moment.
                while talk(word).is_err() {
                    tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                }
                assert!(matches!(received.recv().await, Some(News::Talk(on)) if on == wanted), "{word}");
            }
            assert!(talk("nonsense").is_err());
        }
    }
}

pub use remote::talk;

impl Calls {
    pub fn listen_for_keys(&self) {
        // Without it the commands still work.
        let _ = remote::listen(self.news.clone());
    }
}
