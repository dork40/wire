//! Carries a share to one viewer: a WebRTC connection of its own with one track, H.264 or, only for watching, VP8. str0m packs, paces,
//! repeats and measures; this file decides when to ask for a keyframe and which bitrate to use.
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use str0m::bwe::{Bitrate, BweKind};
use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::format::{Codec, PayloadParams};
use str0m::media::{Direction, Frequency, KeyframeRequestKind, MediaKind, MediaTime, Mid, Pt};
use str0m::net::{Protocol, Receive};
use str0m::{Event, IceConnectionState, Input, Output, Rtc, RtcError};
use tokio::sync::{Notify, mpsc};
use tokio::time::{sleep_until, timeout};
use wire_p2p::network::{Datagram, IceServers, Network};

use crate::clock::now_us;
use crate::feedback::{Far, Feedback};
use crate::rate::Rate;
use crate::video::{Coding, Encoded, Result};

const CONNECT_LIMIT: Duration = Duration::from_secs(40);
/// A viewer that is there says something several times per second, or every few seconds while nothing moves. After
/// this long without a word it has crashed, and a camera must not stay on. ICE alone takes half a minute.
const SILENCE: Duration = Duration::from_secs(10);
/// A lost path may come back (Wi-Fi roaming).
const RECONNECT_GRACE: Duration = Duration::from_secs(10);
/// Until then all paths are tried again this often.
const TRY_AGAIN: Duration = Duration::from_secs(3);
/// Until a keyframe arrives it is asked for again after this and one and a half round trips. The request or
/// the answer can get lost. The time is what a sender needs to encode and send one.
const KEYFRAME_RETRY: Duration = Duration::from_millis(50);
/// The Python client keeps this many packets for repeating (`RTP_HISTORY_SIZE` in aiortc).
const PYTHON_HISTORY: u64 = 128;
/// Until it is measured.
const FIRST_ROUND_TRIP: Duration = Duration::from_millis(60);
/// The path has become much narrower when packets wait this long to be sent. What waits then is thrown away and
/// the stream starts again with a keyframe: showing the present is worth more than completing the past.
const LATE: Duration = Duration::from_millis(900);
/// With little bandwidth a single keyframe takes this long, and that is no congestion.
const LATE_AT_LOW_RATE: Duration = Duration::from_millis(900);
/// While something waits for so long nothing new is added.
const FULL: Duration = Duration::from_millis(25);
/// Throwing away a keyframe that is half sent only means sending another one.
const LATE_AFTER_KEYFRAME: Duration = Duration::from_millis(900);
/// What has just been sent needs this long to arrive, also through a queue in a router.
const KEYFRAME_ON_ITS_WAY: Duration = Duration::from_millis(200);
/// The same when the viewer waits for a keyframe anyway.
const LATE_FOR_KEYFRAME: Duration = Duration::from_millis(50);
/// How long to ask for a lost packet, on top of two round trips. Less when everything before the next keyframe
/// is lost anyway.
const PATIENCE: Duration = Duration::from_millis(300);
const PATIENCE_FOR_KEYFRAME: Duration = Duration::from_millis(40);
/// Timers wake us up to a millisecond late, but packets are paced in much smaller steps. What is due
/// within this time is therefore done at once.
const STEP: Duration = Duration::from_millis(1);
/// Packets of sound that wait at most, 20 ms each.
const SOUNDS: usize = 16;
const SOUND_SAMPLES: u64 = 960;
/// Pictures that wait for the decoder at most: some seconds. So many can come at once when one packet was missing for long.
const WAITING: usize = 240;
/// Packets kept for repeating: over a second at 50 Mbit/s.
const HISTORY: usize = 6000;

/// What the network needs from the encoder.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Request {
    /// The viewer is there. Nothing sent before arrives.
    Connected,
    Keyframe,
    Bitrate(u32),
}

/// The sharing side. Dropping `pictures` ends the share.
pub struct Outgoing {
    pub pictures: mpsc::Sender<Encoded>,
    /// Opus, stereo, 20 ms each. Nothing comes out when the share was offered without sound.
    pub sound: mpsc::Sender<Vec<u8>>,
    pub requests: mpsc::UnboundedReceiver<Request>,
    pub high_profile: bool,
    /// The bitrate to begin with.
    pub start: u32,
    /// What is known about the picture on the other side.
    pub far: Arc<Mutex<Far>>,
}

/// The watching side. `None` from `pictures` means the share is over.
pub struct Incoming {
    pub pictures: mpsc::Receiver<Encoded>,
    /// Opus packets of the sound, if there is any.
    pub sound: mpsc::Receiver<Vec<u8>>,
    /// The decoder could not use what it got: skip to a new keyframe.
    pub damaged: Arc<Notify>,
    pub stats: mpsc::UnboundedReceiver<Stats>,
    pub coding: Coding,
    over: Arc<OnceLock<&'static str>>,
}

const GOODBYE: &str = "the other person ended it";
const NEVER_CONNECTED: &str = "no connection to the other person";
const LOST: &str = "the connection was lost";
const NO_PICTURE: &str = "it was connected, but no picture ever arrived";

impl Incoming {
    /// For people. Only right after `pictures` has ended.
    pub fn why_over(&self) -> &'static str {
        self.over.get().copied().unwrap_or(GOODBYE)
    }

    /// The sound is played by somebody else than the pictures.
    pub fn split_sound(mut self) -> (Incoming, mpsc::Receiver<Vec<u8>>) {
        let sound = std::mem::replace(&mut self.sound, mpsc::channel(1).1);
        (self, sound)
    }
}

/// Counted since the share began.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub pictures: u64,
    /// Pictures that came after a gap in the stream, or while waiting for a keyframe. Not shown.
    pub dropped: u64,
    pub keyframes: u64,
    pub keyframe_requests: u64,
}

pub struct PendingShare {
    rtc: Rtc,
    network: Network,
    pending: SdpPendingOffer,
    mid: Mid,
    sound: Option<Mid>,
    rate: Rate,
    coding: Coding,
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn builder(coding: Coding) -> str0m::RtcConfig {
    Rtc::builder()
        .clear_codecs()
        .enable_h264(coding == Coding::H264)
        .enable_vp8(coding == Coding::Vp8)
        .enable_opus(true, false)
        .set_send_buffer_video(HISTORY)
        // The first report also tells the receiver the round trip time, which its repeat requests wait for.
        .set_rtcp_report_interval_video(Duration::from_millis(200))
}

/// `bitrate` is the highest one to use. `sound` adds a track for what the computer plays.
pub async fn offer(servers: &IceServers, bitrate: u32, sound: bool) -> Result<(PendingShare, String)> {
    offer_in(Coding::H264, servers, bitrate, sound).await
}

/// The same, but beginning with little and climbing: a line nobody knows yet may be a mobile one. `session::send` keeps the video
/// engine out of it until the line is good.
pub async fn offer_carefully(servers: &IceServers, bitrate: u32, sound: bool) -> Result<(PendingShare, String)> {
    offer_with(Coding::H264, servers, Rate::careful(bitrate), sound).await
}

/// Other than H.264 only for tests: nothing here encodes it.
#[doc(hidden)]
pub async fn offer_in(
    coding: Coding,
    servers: &IceServers,
    bitrate: u32,
    sound: bool,
) -> Result<(PendingShare, String)> {
    offer_with(coding, servers, Rate::new(bitrate), sound).await
}

async fn offer_with(coding: Coding, servers: &IceServers, rate: Rate, sound: bool) -> Result<(PendingShare, String)> {
    let network = Network::open(servers).await.map_err(text)?;
    // Rate keeps a reserve below the estimate; this makes the first estimate just good enough.
    let start = Bitrate::bps(u64::from(rate.current()) * 13 / 10);
    let mut rtc = builder(coding).enable_bwe(Some(start)).set_bwe_smoothing(false).build(Instant::now());
    network.add_candidates(&mut rtc);
    let mut change = rtc.sdp_api();
    let mid = change.add_media(MediaKind::Video, Direction::SendOnly, None, None, None);
    let sound = sound.then(|| change.add_media(MediaKind::Audio, Direction::SendOnly, None, None, None));
    let (offer, pending) = change.apply().ok_or("could not create an offer")?;
    Ok((PendingShare { rtc, network, pending, mid, sound, rate, coding }, offer.to_sdp_string()))
}

impl PendingShare {
    pub fn accept(mut self, answer: &str) -> Result<Outgoing> {
        let answer = SdpAnswer::from_sdp_string(answer).map_err(text)?;
        self.rtc.sdp_api().accept_answer(self.pending, answer).map_err(text)?;
        self.rtc.direct_api().stream_tx_by_mid(self.mid, None).ok_or("the viewer refused the video")?.set_rtx_cache(
            HISTORY,
            Duration::from_secs(3),
            None,
        );
        let remote = self.rtc.media(self.mid).map(|media| media.remote_pts().to_vec()).unwrap_or_default();
        let usable = |params: &&PayloadParams| {
            let format = &params.spec().format;
            let fits = match self.coding {
                Coding::H264 => params.spec().codec == Codec::H264 && format.packetization_mode == Some(1),
                Coding::Vp8 => params.spec().codec == Codec::Vp8,
            };
            fits && remote.contains(&params.pt())
        };
        let is_high = |params: &PayloadParams| params.spec().format.profile_level_id.is_some_and(|id| id >> 16 == 0x64);
        let formats = || self.rtc.codec_config().params().iter().filter(usable);
        let format = formats().find(|params| is_high(params)).or(formats().next());
        let format = format.ok_or("the viewer cannot show H.264")?;
        let (pt, high_profile) = (format.pt(), is_high(format));
        let (pictures, from_encoder) = mpsc::channel(1);
        let (to_encoder, requests) = mpsc::unbounded_channel();
        let (sound, from_speakers) = mpsc::channel(SOUNDS);
        let opus = self.sound.and_then(|mid| {
            let remote = self.rtc.media(mid)?.remote_pts();
            let params = self.rtc.codec_config().params().iter();
            let mut opus = params.filter(|p| p.spec().codec == Codec::Opus && remote.contains(&p.pt()));
            Some((mid, opus.next()?.pt()))
        });
        let rate = self.rate;
        let start = rate.current();
        let driver = Driver::new(self.rtc, self.network);
        let feedback = Feedback::default();
        let far = feedback.far();
        let sound_out = (opus, from_speakers);
        tokio::spawn(driver.send((self.mid, pt), from_encoder, sound_out, to_encoder, (rate, feedback)));
        Ok(Outgoing { pictures, sound, requests, high_profile, far, start })
    }
}

pub async fn answer(offer: &str, servers: &IceServers) -> Result<(Incoming, String)> {
    let offered = video_codecs(offer);
    // One of them only, because the sender takes the first in our answer: phones encode H.264 with little power and VP8
    // with the processor.
    let coding = [(Coding::H264, "H264"), (Coding::Vp8, "VP8")].into_iter().find(|(_, name)| offered.contains(name));
    let Some((coding, _)) = coding else {
        let what = if offered.is_empty() { "no pictures".into() } else { offered.join(" and ") };
        return Err(format!("the other program sends {what}, and wire can show H.264 and VP8"));
    };
    let repeats_apart = has_rtx(offer);
    let offer = SdpOffer::from_sdp_string(offer).map_err(text)?;
    let network = Network::open(servers).await.map_err(text)?;
    let mut rtc = builder(coding).build(Instant::now());
    network.add_candidates(&mut rtc);
    let answer = rtc.sdp_api().accept_offer(offer).map_err(text)?;
    // When something was held up on the way, the pictures behind it come all at once. Decoding takes a fraction of the time
    // showing does, so the decoder catches up. Dropping them would cost a keyframe, which holds things up again.
    let (to_decoder, pictures) = mpsc::channel(WAITING);
    let (stats_out, stats) = mpsc::unbounded_channel();
    let damaged = Arc::new(Notify::new());
    let (to_speakers, sound) = mpsc::channel(SOUNDS);
    let driver = Driver::new(rtc, network);
    let over = Arc::new(OnceLock::new());
    let (why, needed, open) = (over.clone(), damaged.clone(), to_decoder.clone());
    tokio::spawn(async move {
        let ended = driver.receive(to_decoder, to_speakers, stats_out, needed, repeats_apart).await;
        let _ = why.set(ended.unwrap_or(LOST));
        // Only now does the viewer notice, and can ask why.
        drop(open);
    });
    Ok((Incoming { pictures, sound, damaged, stats, coding, over }, answer.to_sdp_string()))
}

/// Names of the video formats in an offer, without those that only repair or repeat.
fn video_codecs(offer: &str) -> Vec<&str> {
    let mut names = Vec::new();
    let mut video = false;
    for line in offer.lines() {
        if line.starts_with("m=") {
            video = line.starts_with("m=video ");
        }
        let Some((_, format)) = line.strip_prefix("a=rtpmap:").filter(|_| video).and_then(|l| l.split_once(' ')) else {
            continue;
        };
        let name = format.split('/').next().unwrap_or(format);
        // It is shown to people, and a stranger wrote it.
        let known = ["H264", "H265", "H266", "VP8", "VP9", "AV1"].into_iter().find(|k| k.eq_ignore_ascii_case(name));
        if let Some(known) = known.filter(|known| !names.contains(known)) {
            names.push(known);
        }
    }
    names
}

/// Whether the sender repeats packets in a stream of their own.
fn has_rtx(offer: &str) -> bool {
    offer.lines().any(|line| line.starts_with("a=rtpmap:") && line.to_ascii_lowercase().contains(" rtx/"))
}

struct Driver {
    rtc: Rtc,
    network: Network,
    connected: bool,
    give_up: Option<Instant>,
    heard: Instant,
    /// When all paths were last tried again.
    tried: Instant,
    /// str0m's time, at most a STEP ahead of the real one.
    clock: Instant,
    #[cfg(windows)]
    _timers: crate::windows::timers::ExactTimers,
}

impl Driver {
    fn new(rtc: Rtc, network: Network) -> Driver {
        Driver {
            rtc,
            network,
            connected: false,
            give_up: Some(Instant::now() + CONNECT_LIMIT),
            heard: Instant::now(),
            tried: Instant::now(),
            clock: Instant::now(),
            #[cfg(windows)]
            _timers: crate::windows::timers::ExactTimers::new(),
        }
    }

    fn over(&self) -> bool {
        !self.rtc.is_alive() || self.give_up.is_some_and(|at| at <= Instant::now())
    }

    fn tick(&mut self) -> std::result::Result<(), RtcError> {
        let now = self.now();
        self.rtc.handle_input(Input::Timeout(now))
    }

    fn now(&mut self) -> Instant {
        self.clock = self.clock.max(Instant::now());
        self.clock
    }

    fn arrived(&mut self, Datagram { source, local, data }: Datagram) -> std::result::Result<(), RtcError> {
        // Anything can arrive on a UDP port; what is not ours is ignored.
        let Ok(contents) = data.as_slice().try_into() else { return Ok(()) };
        let receive = Receive { proto: Protocol::Udp, source, destination: local, contents };
        let now = self.now();
        self.heard = Instant::now();
        self.rtc.handle_input(Input::Receive(now, receive))?;
        // The other side is in another network now. ICE alone would hold on to the old path for 20 s.
        if self.rtc.take_new_address() && self.connected {
            self.try_all_paths();
        }
        Ok(())
    }

    fn try_all_paths(&mut self) {
        self.tried = Instant::now();
        self.rtc.check_paths_again();
    }

    /// Goes on in another network when this computer has moved there.
    async fn look(&mut self) {
        let moved = self.network.look(&mut self.rtc).await;
        if self.connected && (moved || (self.give_up.is_some() && self.tried.elapsed() > TRY_AGAIN)) {
            self.try_all_paths();
        }
    }

    /// Sends what is ready. Returns the next event, or when str0m wants to be called again.
    async fn next(&mut self) -> std::result::Result<std::result::Result<Event, Instant>, RtcError> {
        loop {
            match self.rtc.poll_output()? {
                Output::Timeout(at) if at <= Instant::now() + STEP => {
                    self.clock = self.clock.max(at);
                    self.tick()?;
                }
                Output::Timeout(at) => return Ok(Err(at)),
                Output::Transmit(packet) => self.network.send(&packet).await,
                Output::Event(Event::IceConnectionStateChange(state)) => match state {
                    IceConnectionState::Disconnected => self.give_up = Some(Instant::now() + RECONNECT_GRACE),
                    IceConnectionState::Connected | IceConnectionState::Completed if self.connected => {
                        self.give_up = None
                    }
                    _ => {}
                },
                Output::Event(event) => {
                    if matches!(event, Event::Connected) {
                        self.connected = true;
                        self.give_up = None;
                        self.rtc.take_new_address(); // Those of the beginning are no news.
                    }
                    return Ok(Ok(event));
                }
            }
        }
    }

    /// Tells the other side, so it does not have to wait for a timeout.
    async fn goodbye(mut self) {
        let _ = self.rtc.close();
        let drain = async { while let Ok(Ok(_)) = self.next().await {} };
        let _ = timeout(Duration::from_millis(500), drain).await;
    }

    async fn send(
        mut self,
        (mid, pt): (Mid, Pt),
        mut pictures: mpsc::Receiver<Encoded>,
        (opus, mut sound): (Option<(Mid, Pt)>, mpsc::Receiver<Vec<u8>>),
        requests: mpsc::UnboundedSender<Request>,
        (mut rate, mut feedback): (Rate, Feedback),
    ) -> std::result::Result<(), RtcError> {
        self.tick()?;
        // Room to repeat packets and to send a keyframe quickly. str0m paces at the estimate, so the
        // estimate has to be allowed to grow well beyond what the pictures need.
        let desired = Bitrate::bps(u64::from(rate.highest()) * 3);
        self.rtc.bwe().set_bitrate(Bitrate::ZERO, desired);
        // After packets were thrown away only a keyframe is of use.
        let mut need_keyframe = false;
        let mut sounds: u64 = 0;
        let mut keyframe_sent = None;
        // When the last packet left.
        let mut drained = Instant::now();
        loop {
            let deadline = loop {
                match self.next().await? {
                    Err(deadline) => break deadline,
                    Ok(Event::Connected) => {
                        feedback.connected(Instant::now());
                        let _ = requests.send(Request::Connected);
                    }
                    Ok(Event::KeyframeRequest(_)) => {
                        feedback.asked(Instant::now());
                        crate::note(&format!("{} keyframe wanted", now_us() / 1000));
                        // One is on its way: another would only push it back, again and again on a slow line.
                        if keyframe_sent.is_none_or(|at: Instant| at.elapsed() > LATE_AFTER_KEYFRAME)
                            || (!self.waiting(mid) && drained.elapsed() > KEYFRAME_ON_ITS_WAY)
                        {
                            need_keyframe |= self.drop_late(mid, LATE_FOR_KEYFRAME);
                            let _ = requests.send(Request::Keyframe);
                        }
                    }
                    Ok(Event::EgressBitrateEstimate(
                        BweKind::Twcc { estimate, .. } | BweKind::Remb { estimate, .. },
                    )) => {
                        if let Some(bitrate) = rate.estimate(estimate.as_u64(), Instant::now()) {
                            crate::note(&format!("{} estimate {estimate}, bitrate {bitrate}", now_us() / 1000));
                            let _ = requests.send(Request::Bitrate(bitrate));
                        }
                    }
                    Ok(_) => {}
                }
            };
            if self.over() || self.connected && self.heard.elapsed() > SILENCE {
                return Ok(());
            }
            if let Some(bitrate) = rate.decide(Instant::now()) {
                crate::note(&format!("{} bitrate {bitrate}", now_us() / 1000));
                let _ = requests.send(Request::Bitrate(bitrate));
            }
            if let Some(time) = self.rtc.direct_api().stream_tx_by_mid(mid, None).and_then(|tx| tx.round_trip()) {
                feedback.round_trip(time, Instant::now());
            }
            if self.connected && feedback.jammed(Instant::now()) && !rate.lowest() {
                crate::note(&format!("{} the line is jammed", now_us() / 1000));
                self.drop_late(mid, Duration::ZERO);
                need_keyframe = true;
                let _ = requests.send(Request::Bitrate(rate.congested(Instant::now())));
                let _ = requests.send(Request::Keyframe);
            }
            if self.connected && rate.ask_for_more(Instant::now()) {
                // str0m sends a short burst at up to twice its estimate whenever more is desired than before.
                self.rtc.bwe().set_bitrate(Bitrate::ZERO, Bitrate::kbps(1));
                self.tick()?;
                self.rtc.bwe().set_bitrate(Bitrate::ZERO, desired);
                self.tick()?;
            }
            if self.waiting(mid) {
                drained = Instant::now();
            }
            let limit = if keyframe_sent.is_some_and(|at: Instant| at.elapsed() < LATE_AFTER_KEYFRAME) {
                LATE_AFTER_KEYFRAME
            } else if rate.low() {
                LATE_AT_LOW_RATE
            } else {
                LATE
            };
            if self.drop_late(mid, limit) {
                crate::note(&format!("{} packets wait too long", now_us() / 1000));
                need_keyframe = true;
                // Also a request for a keyframe: the encoder starts again with the new bitrate.
                let _ = requests.send(Request::Bitrate(rate.congested(Instant::now())));
                let _ = requests.send(Request::Keyframe);
            }
            let look = self.network.next_look();
            tokio::select! {
                datagram = self.network.receive() => self.arrived(datagram)?,
                // One that cannot leave yet stays with the encoder, which then makes fewer. Thrown away here it would cost a keyframe.
                picture = pictures.recv(), if !self.connected || !self.waiting_for(mid, FULL) => match picture {
                    Some(picture) if self.connected && (picture.keyframe || !need_keyframe) => {
                        need_keyframe = false;
                        if picture.keyframe {
                            keyframe_sent = Some(Instant::now());
                        }
                        self.write(mid, pt, picture)?;
                    }
                    Some(_) => {}
                    None => {
                        self.goodbye().await;
                        return Ok(());
                    }
                },
                () = sleep_until(look.into()) => self.look().await,
                Some(packet) = sound.recv() => {
                    sounds += 1;
                    if let Some((mid, pt)) = opus.filter(|_| self.connected) {
                        let now = self.now();
                        let time = MediaTime::new(sounds * SOUND_SAMPLES, Frequency::FORTY_EIGHT_KHZ);
                        if let Some(writer) = self.rtc.writer(mid) {
                            writer.write(pt, now, time, packet)?;
                        }
                    }
                }
                () = sleep_until(deadline.into()) => self.tick()?,
            }
        }
    }

    /// Whether the oldest packet has waited for longer than `limit`.
    fn waiting_for(&mut self, mid: Mid, limit: Duration) -> bool {
        let mut api = self.rtc.direct_api();
        let queue = api.stream_tx_by_mid(mid, None).and_then(|stream| stream.queue_info());
        queue.and_then(|queue| queue.first_unsent()).is_some_and(|at| at.elapsed() > limit)
    }

    /// Whether packets still wait to be sent.
    fn waiting(&mut self, mid: Mid) -> bool {
        let mut api = self.rtc.direct_api();
        let queue = api.stream_tx_by_mid(mid, None).and_then(|stream| stream.queue_info());
        queue.is_some_and(|queue| queue.first_unsent().is_some())
    }

    /// Throws away what has waited for longer than `limit`. True when something was.
    fn drop_late(&mut self, mid: Mid, limit: Duration) -> bool {
        let now = Instant::now();
        let mut api = self.rtc.direct_api();
        let Some(stream) = api.stream_tx_by_mid(mid, None) else { return false };
        let oldest = stream.queue_info().and_then(|queue| queue.first_unsent());
        let late = oldest.is_some_and(|at| now.saturating_duration_since(at) > limit);
        if late {
            stream.drop_unsent();
        }
        late
    }

    fn write(&mut self, mid: Mid, pt: Pt, picture: Encoded) -> std::result::Result<(), RtcError> {
        let now = self.now();
        let Some(writer) = self.rtc.writer(mid) else { return Ok(()) };
        let time = MediaTime::new((picture.taken * 9 / 100) as u64, Frequency::NINETY_KHZ);
        writer.write(pt, now, time, picture.data)
    }

    async fn receive(
        mut self,
        pictures: mpsc::Sender<Encoded>,
        sound: mpsc::Sender<Vec<u8>>,
        out: mpsc::UnboundedSender<Stats>,
        damaged: Arc<Notify>,
        repeats_apart: bool,
    ) -> std::result::Result<&'static str, RtcError> {
        self.tick()?;
        let mut stats = Stats::default();
        let mut video = None;
        // Pictures build on earlier ones: after a gap only a keyframe helps.
        let mut waiting = true;
        let mut asked: Option<Instant> = None;
        loop {
            let mut deadline = loop {
                match self.next().await? {
                    Err(deadline) => break deadline,
                    Ok(Event::MediaAdded(added)) if added.kind == MediaKind::Audio => {}
                    // Nobody listens, or not fast enough: late sound is of no use.
                    Ok(Event::MediaData(data)) if Some(data.mid) != video => drop(sound.try_send(data.data.to_vec())),
                    Ok(Event::MediaAdded(added)) => {
                        video = Some(added.mid);
                        // Without a separate stream for repeats (RTX) str0m does not ask for any. The Python
                        // client offers none, but repeats packets in the main stream.
                        if let Some(stream) = self.rtc.direct_api().stream_rx_by_mid(added.mid, None) {
                            stream.suppress_nack(false);
                            stream.set_repeat_history((!repeats_apart).then_some(PYTHON_HISTORY));
                        }
                    }
                    Ok(Event::MediaData(data)) => {
                        let keyframe = data.is_keyframe();
                        if !data.contiguous && !waiting {
                            crate::note(&format!("{} a picture is missing", now_us() / 1000));
                        }
                        waiting = !keyframe && (waiting || !data.contiguous);
                        stats.pictures += 1;
                        stats.keyframes += u64::from(keyframe);
                        let taken = (data.time.numer() * 100 / 9) as i64;
                        let picture = Encoded { data: data.data.to_vec(), keyframe, taken };
                        if waiting {
                            stats.dropped += 1;
                        } else {
                            match pictures.try_send(picture) {
                                Ok(()) => asked = None,
                                Err(mpsc::error::TrySendError::Full(_)) => {
                                    crate::note(&format!("{} the decoder is behind", now_us() / 1000));
                                    waiting = true;
                                    stats.dropped += 1;
                                }
                                Err(mpsc::error::TrySendError::Closed(_)) => {
                                    self.goodbye().await;
                                    return Ok(GOODBYE);
                                }
                            }
                        }
                        let _ = out.send(stats);
                    }
                    Ok(_) => {}
                }
            };
            if self.over() {
                return Ok(match () {
                    () if !self.connected => NEVER_CONNECTED,
                    () if stats.pictures == 0 => NO_PICTURE,
                    () if self.rtc.is_alive() => LOST,
                    () => GOODBYE,
                });
            }
            let mut round_trip = FIRST_ROUND_TRIP;
            if let Some(mid) = video
                && let Some(stream) = self.rtc.direct_api().stream_rx_by_mid(mid, None)
            {
                round_trip = stream.round_trip().unwrap_or(FIRST_ROUND_TRIP);
                let patience = if waiting { PATIENCE_FOR_KEYFRAME } else { PATIENCE };
                stream.set_repeat_patience(Some(patience + round_trip * 2));
            }
            if waiting
                && self.connected
                && let Some(mid) = video
            {
                let now = Instant::now();
                let retry = KEYFRAME_RETRY + round_trip * 3 / 2;
                if asked.is_none_or(|at| at + retry <= now) {
                    asked = Some(now);
                    if let Some(mut writer) = self.rtc.writer(mid)
                        && writer.request_keyframe(None, KeyframeRequestKind::Pli).is_ok()
                    {
                        stats.keyframe_requests += 1;
                    }
                    continue;
                }
                deadline = deadline.min(asked.unwrap_or(now) + retry);
            }
            let look = self.network.next_look();
            tokio::select! {
                datagram = self.network.receive() => self.arrived(datagram)?,
                () = sleep_until(look.into()) => self.look().await,
                () = damaged.notified() => waiting = true,
                () = pictures.closed() => {
                    self.goodbye().await;
                    return Ok(GOODBYE);
                }
                () = sleep_until(deadline.into()) => self.tick()?,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn our_own_offer_has_a_stream_for_repeats_and_the_python_one_does_not() {
        let (_, ours) = offer(&IceServers::default(), 1_000_000, false).await.unwrap();
        assert!(has_rtx(&ours));
        assert!(!has_rtx("v=0\r\na=rtpmap:99 H264/90000\r\na=fmtp:99 packetization-mode=1\r\n"));
    }
}
