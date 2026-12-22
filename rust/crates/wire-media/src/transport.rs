//! Carries a share to one viewer: a WebRTC connection of its own with one H.264 track. str0m packs, paces,
//! repeats and measures; this file decides when to ask for a keyframe and which bitrate to use.
use std::sync::Arc;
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
use crate::rate::Rate;
use crate::video::{Encoded, Result};

const CONNECT_LIMIT: Duration = Duration::from_secs(40);
/// A viewer that is there says something several times per second, or every few seconds while nothing moves. After
/// this long without a word it has crashed, and a camera must not stay on. ICE alone takes half a minute.
const SILENCE: Duration = Duration::from_secs(10);
/// A lost path may come back (Wi-Fi roaming).
const RECONNECT_GRACE: Duration = Duration::from_secs(10);
/// Until a keyframe arrives it is asked for again after this and one and a half round trips. The request or
/// the answer can get lost. The time is what a sender needs to encode and send one.
const KEYFRAME_RETRY: Duration = Duration::from_millis(50);
/// The Python client keeps this many packets for repeating (`RTP_HISTORY_SIZE` in aiortc).
const PYTHON_HISTORY: u64 = 128;
/// Until it is measured.
const FIRST_ROUND_TRIP: Duration = Duration::from_millis(60);
/// The path has become much narrower when packets wait this long to be sent. What waits then is thrown away and
/// the stream starts again with a keyframe: showing the present is worth more than completing the past.
const LATE: Duration = Duration::from_millis(250);
/// The same when the viewer waits for a keyframe anyway.
const LATE_FOR_KEYFRAME: Duration = Duration::from_millis(50);
/// How long to ask for a lost packet, on top of two round trips. Less when everything before the next keyframe
/// is lost anyway.
const PATIENCE: Duration = Duration::from_millis(300);
const PATIENCE_FOR_KEYFRAME: Duration = Duration::from_millis(40);
/// Timers wake us up to a millisecond late, but packets are paced in much smaller steps. What is due
/// within this time is therefore done at once.
const STEP: Duration = Duration::from_millis(1);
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
    pub requests: mpsc::UnboundedReceiver<Request>,
    pub high_profile: bool,
}

/// The watching side. `None` from `pictures` means the share is over.
pub struct Incoming {
    pub pictures: mpsc::Receiver<Encoded>,
    /// The decoder could not use what it got: skip to a new keyframe.
    pub damaged: Arc<Notify>,
    pub stats: mpsc::UnboundedReceiver<Stats>,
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
    bitrate: u32,
}

fn text(error: impl std::fmt::Display) -> String {
    error.to_string()
}

fn builder() -> str0m::RtcConfig {
    Rtc::builder()
        .clear_codecs()
        .enable_h264(true)
        .set_send_buffer_video(HISTORY)
        .set_stats_interval(Some(Duration::from_secs(2)))
        // The first report also tells the receiver the round trip time, which its repeat requests wait for.
        .set_rtcp_report_interval_video(Duration::from_millis(200))
}

/// `bitrate` is the highest one to use.
pub async fn offer(servers: &IceServers, bitrate: u32) -> Result<(PendingShare, String)> {
    let network = Network::open(servers).await.map_err(text)?;
    // Rate keeps a reserve below the estimate; this makes the first estimate just good enough.
    let start = Bitrate::bps(u64::from(bitrate) * 13 / 10);
    let mut rtc = builder().enable_bwe(Some(start)).build(Instant::now());
    network.add_candidates(&mut rtc);
    let mut change = rtc.sdp_api();
    let mid = change.add_media(MediaKind::Video, Direction::SendOnly, None, None, None);
    let (offer, pending) = change.apply().ok_or("could not create an offer")?;
    Ok((PendingShare { rtc, network, pending, mid, bitrate }, offer.to_sdp_string()))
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
            params.spec().codec == Codec::H264 && format.packetization_mode == Some(1) && remote.contains(&params.pt())
        };
        let is_high = |params: &PayloadParams| params.spec().format.profile_level_id.is_some_and(|id| id >> 16 == 0x64);
        let formats = || self.rtc.codec_config().params().iter().filter(usable);
        let format = formats().find(|params| is_high(params)).or(formats().next());
        let format = format.ok_or("the viewer cannot show H.264")?;
        let (pt, high_profile) = (format.pt(), is_high(format));
        let (pictures, from_encoder) = mpsc::channel(2);
        let (to_encoder, requests) = mpsc::unbounded_channel();
        let rate = Rate::new(self.bitrate);
        let driver = Driver::new(self.rtc, self.network);
        tokio::spawn(driver.send((self.mid, pt), from_encoder, to_encoder, rate));
        Ok(Outgoing { pictures, requests, high_profile })
    }
}

pub async fn answer(offer: &str, servers: &IceServers) -> Result<(Incoming, String)> {
    let offer = SdpOffer::from_sdp_string(offer).map_err(text)?;
    let network = Network::open(servers).await.map_err(text)?;
    let mut rtc = builder().build(Instant::now());
    network.add_candidates(&mut rtc);
    let repeats_apart = has_rtx(&offer.to_sdp_string());
    let answer = rtc.sdp_api().accept_offer(offer).map_err(text)?;
    // When something was held up on the way, the pictures behind it come all at once. Decoding takes a fraction of the time
    // showing does, so the decoder catches up. Dropping them would cost a keyframe, which holds things up again.
    let (to_decoder, pictures) = mpsc::channel(32);
    let (stats_out, stats) = mpsc::unbounded_channel();
    let damaged = Arc::new(Notify::new());
    tokio::spawn(Driver::new(rtc, network).receive(to_decoder, stats_out, damaged.clone(), repeats_apart));
    Ok((Incoming { pictures, damaged, stats }, answer.to_sdp_string()))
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
    /// str0m's time, at most a STEP ahead of the real one.
    clock: Instant,
    trace: (i64, i64, i64),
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
            clock: Instant::now(),
            trace: (now_us(), now_us(), now_us()),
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
        let at = now_us();
        if at - self.trace.1 > 70_000 {
            crate::note(&format!("{} TRACE nothing heard for {} ms", at / 1000, (at - self.trace.1) / 1000));
        }
        self.trace.1 = at;
        self.heard = Instant::now();
        self.rtc.handle_input(Input::Receive(now, receive))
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
                Output::Transmit(packet) => {
                    let before = now_us();
                    if before - self.trace.0 > 60_000 {
                        crate::note(&format!(
                            "{} TRACE nothing sent for {} ms",
                            before / 1000,
                            (before - self.trace.0) / 1000
                        ));
                    }
                    self.network.send(&packet).await;
                    self.trace.0 = now_us();
                    if self.trace.0 - before > 10_000 {
                        crate::note(&format!(
                            "{} TRACE sending took {} ms",
                            before / 1000,
                            (self.trace.0 - before) / 1000
                        ));
                    }
                }
                Output::Event(Event::IceConnectionStateChange(state)) => match state {
                    IceConnectionState::Disconnected => self.give_up = Some(Instant::now() + RECONNECT_GRACE),
                    _ if self.connected => self.give_up = None,
                    _ => {}
                },
                Output::Event(event) => {
                    if matches!(event, Event::Connected) {
                        self.connected = true;
                        self.give_up = None;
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
        requests: mpsc::UnboundedSender<Request>,
        mut rate: Rate,
    ) -> std::result::Result<(), RtcError> {
        self.tick()?;
        // Room to repeat packets and to send a keyframe quickly. str0m paces at the estimate, so the
        // estimate has to be allowed to grow well beyond what the pictures need.
        self.rtc.bwe().set_bitrate(Bitrate::ZERO, Bitrate::bps(u64::from(rate.highest()) * 3));
        // After packets were thrown away only a keyframe is of use.
        let mut need_keyframe = false;
        loop {
            let deadline = loop {
                match self.next().await? {
                    Err(deadline) => break deadline,
                    Ok(Event::Connected) => drop(requests.send(Request::Connected)),
                    Ok(Event::KeyframeRequest(_)) => {
                        crate::note(&format!("{} keyframe wanted", now_us() / 1000));
                        need_keyframe |= self.drop_late(mid, LATE_FOR_KEYFRAME);
                        let _ = requests.send(Request::Keyframe);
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
            if self.drop_late(mid, LATE) {
                crate::note(&format!("{} packets wait too long", now_us() / 1000));
                need_keyframe = true;
                // Also a request for a keyframe: the encoder starts again with the new bitrate.
                let _ = requests.send(Request::Bitrate(rate.congested(Instant::now())));
                let _ = requests.send(Request::Keyframe);
            }
            tokio::select! {
                datagram = self.network.receive() => self.arrived(datagram)?,
                picture = pictures.recv() => match picture {
                    Some(picture) if self.connected && (picture.keyframe || !need_keyframe) => {
                        need_keyframe = false;
                        self.write(mid, pt, picture)?;
                    }
                    Some(_) => {}
                    None => {
                        self.goodbye().await;
                        return Ok(());
                    }
                },
                () = sleep_until(deadline.into()) => self.tick()?,
            }
        }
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
        out: mpsc::UnboundedSender<Stats>,
        damaged: Arc<Notify>,
        repeats_apart: bool,
    ) -> std::result::Result<(), RtcError> {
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
                        if now_us() - self.trace.2 > 45_000 {
                            let (gap, size) = ((now_us() - self.trace.2) / 1000, data.data.len());
                            crate::note(&format!(
                                "{} TRACE no picture for {gap} ms, now {size} bytes, key {keyframe}",
                                now_us() / 1000
                            ));
                        }
                        self.trace.2 = now_us();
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
                                    crate::note(&format!("{} TRACE decoder behind", now_us() / 1000));
                                    waiting = true;
                                    stats.dropped += 1;
                                }
                                Err(mpsc::error::TrySendError::Closed(_)) => {
                                    self.goodbye().await;
                                    return Ok(());
                                }
                            }
                        }
                        let _ = out.send(stats);
                    }
                    Ok(Event::MediaIngressStats(stats)) => crate::note(&format!(
                        "{} TRACE nacks {} packets {} loss {:?}",
                        now_us() / 1000,
                        stats.nacks,
                        stats.packets,
                        stats.loss
                    )),
                    Ok(_) => {}
                }
            };
            if self.over() {
                return Ok(());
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
            tokio::select! {
                datagram = self.network.receive() => self.arrived(datagram)?,
                () = damaged.notified() => waiting = true,
                () = pictures.closed() => {
                    self.goodbye().await;
                    return Ok(());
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
        let (_, ours) = offer(&IceServers::default(), 1_000_000).await.unwrap();
        assert!(has_rtx(&ours));
        assert!(!has_rtx("v=0\r\na=rtpmap:99 H264/90000\r\na=fmtp:99 packetization-mode=1\r\n"));
    }
}
