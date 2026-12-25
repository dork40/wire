//! One peer-to-peer connection carrying a reliable byte stream.
//!
//! str0m does the protocol work without touching a socket. The task in this file owns the network and
//! the clock, so every datagram we send passes through here.
use std::collections::VecDeque;
use std::io;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::channel::{ChannelConfig, ChannelId, Reliability};
use str0m::net::{Protocol, Receive};
use str0m::{Event, IceConnectionState, Input, Output, Rtc, RtcError};
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::time::{sleep_until, timeout};
use wire_core::frame::Decoder;
use wire_core::{Error, Result};

use crate::network::{Datagram, IceServers, Network};

const MAIN_CHANNEL: &str = "wire";
const VOICE_CHANNEL: &str = "wire-voice";
/// The largest message every WebRTC stack accepts.
const PIECE: usize = 16 * 1024;
const SEND_BUFFER: usize = 1024 * 1024;
const LOW_WATER: usize = 256 * 1024;
/// ICE may lose the path for a moment (Wi-Fi roaming) and find it again.
const RECONNECT_GRACE: Duration = Duration::from_secs(15);
/// The same with a peer who follows us into another network, and we them (`MOVES` in the hello). Time to get there.
const MOVING_GRACE: Duration = Duration::from_secs(120);
/// While there is no path, all of them are tried again this often.
const TRY_AGAIN: Duration = Duration::from_secs(4);
/// Messages the owner has not taken yet. Above this we stop reading and SCTP slows the peer down.
const INCOMING_LIMIT: usize = 512;
/// The largest voice message the Python client takes.
const MAX_VOICE: usize = 8 * 1024;
/// What waits longer than this is too late to be heard.
const VOICE_BUFFER: usize = 32 * 1024;
const CLOSE_DRAIN: Duration = Duration::from_secs(2);

/// An open connection. Dropping it closes the connection after sending what is queued.
pub struct Link {
    /// Bytes to the peer. Waits while the peer is slower than we are.
    pub sender: mpsc::Sender<Vec<u8>>,
    /// Bytes from the peer, in order. `None` means the connection is over.
    pub receiver: mpsc::Receiver<Vec<u8>>,
    /// Bytes already taken from `receiver` that belong to frames after the handshake.
    pub(crate) unread: Decoder,
    /// The packets go through a TURN server, ours or the peer's.
    pub relayed: bool,
    pub voice: Voice,
    pub(crate) path: Path,
    /// Bytes given to `sender` so far, for comparing with `Path::arrived`.
    pub(crate) given: u64,
}

/// What the owner and the task of a connection tell each other about the way to the peer.
#[derive(Clone, Default)]
pub(crate) struct Path(Arc<PathState>);

#[derive(Default)]
struct PathState {
    patient: AtomicBool,
    lost: AtomicBool,
    changed: Notify,
    /// How many of the bytes from `Link::sender` have arrived for certain.
    arrived: AtomicU64,
}

impl Path {
    /// The peer can follow us into another network: worth waiting for.
    pub fn be_patient(&self) {
        self.0.patient.store(true, Ordering::Relaxed);
    }

    pub fn lost(&self) -> bool {
        self.0.lost.load(Ordering::Relaxed)
    }

    /// Resolves when `lost` may have changed.
    pub async fn changed(&self) {
        self.0.changed.notified().await;
    }

    pub fn arrived(&self) -> u64 {
        self.0.arrived.load(Ordering::Relaxed)
    }

    pub(crate) fn set_lost(&self, lost: bool) {
        if self.0.lost.swap(lost, Ordering::Relaxed) != lost {
            self.0.changed.notify_one();
        }
    }
}

#[cfg(test)]
impl Link {
    /// Without a network: what we send comes out of the receiver, and the sender is the peer.
    pub(crate) fn for_test() -> (Link, mpsc::Receiver<Vec<u8>>, mpsc::Sender<Vec<u8>>) {
        let ((sender, sent), (to_us, receiver)) = (mpsc::channel(4), mpsc::channel(64));
        let (voice_sender, _) = mpsc::channel(8);
        let (_, voice_receiver) = mpsc::channel(8);
        let (ready, wanted) = (Arc::default(), Arc::default());
        let voice = Voice { sender: voice_sender, receiver: voice_receiver, ready, wanted };
        let path = Path::default();
        (Link { sender, receiver, unread: Decoder::default(), relayed: false, voice, path, given: 0 }, sent, to_us)
    }
}

/// A second channel that loses packets rather than repeating them. Both ends exist from the start, but nothing goes through
/// before `ready`.
pub struct Voice {
    pub sender: mpsc::Sender<Vec<u8>>,
    pub receiver: mpsc::Receiver<Vec<u8>>,
    ready: Arc<AtomicBool>,
    wanted: Arc<Notify>,
}

impl Voice {
    /// Only after both have said that they know this channel: older clients take the first one they see for the main one. The
    /// side that made the offer opens it; on the other side this does nothing.
    pub fn open(&self) {
        self.wanted.notify_one();
    }

    pub fn ready(&self) -> bool {
        self.ready.load(Ordering::Relaxed)
    }
}

pub struct PendingOffer {
    endpoint: Endpoint,
    pending: SdpPendingOffer,
}

/// Signalling is done; the connection is being established.
pub struct Connecting(oneshot::Receiver<Link>);

struct Endpoint {
    offerer: bool,
    rtc: Rtc,
    network: Network,
    /// The peer's addresses at a TURN server.
    peer_relays: Vec<SocketAddr>,
}

fn relays_in(sdp: &str) -> Vec<SocketAddr> {
    let address = |line: &str| {
        // candidate:<foundation> <component> udp <priority> <address> <port> typ relay ...
        let words: Vec<&str> = line.strip_prefix("a=candidate:")?.split_whitespace().collect();
        (words.get(7) == Some(&"relay")).then_some(())?;
        Some(SocketAddr::new(words[4].parse().ok()?, words[5].parse().ok()?))
    };
    sdp.lines().filter_map(address).collect()
}

fn failed(error: RtcError) -> Error {
    Error::Io(io::Error::other(error))
}

impl Endpoint {
    async fn new(servers: &IceServers) -> Result<Endpoint> {
        let network = Network::open(servers).await?;
        let mut rtc = Rtc::builder().set_sctp_max_buffered_amount(SEND_BUFFER).build(Instant::now());
        network.add_candidates(&mut rtc);
        Ok(Endpoint { offerer: false, rtc, network, peer_relays: Vec::new() })
    }

    fn start(self) -> Connecting {
        let (opened, waiting) = oneshot::channel();
        tokio::spawn(async move {
            // An error ends this connection only; the closed channels tell the owner.
            let _ = Driver::new(self, opened).run().await;
        });
        Connecting(waiting)
    }
}

/// Creates the offer. All addresses are in the SDP, Wire has no trickle ICE.
pub async fn offer(servers: &IceServers) -> Result<(PendingOffer, String)> {
    let mut endpoint = Endpoint { offerer: true, ..Endpoint::new(servers).await? };
    let mut change = endpoint.rtc.sdp_api();
    change.add_channel(MAIN_CHANNEL.into());
    let (offer, pending) = change.apply().ok_or(Error::Invalid("could not create an offer"))?;
    Ok((PendingOffer { endpoint, pending }, offer.to_sdp_string()))
}

impl PendingOffer {
    pub fn accept(mut self, answer: &str) -> Result<Connecting> {
        self.endpoint.peer_relays = relays_in(answer);
        let answer = SdpAnswer::from_sdp_string(answer).map_err(|_| Error::Invalid("invalid answer"))?;
        self.endpoint.rtc.sdp_api().accept_answer(self.pending, answer).map_err(failed)?;
        Ok(self.endpoint.start())
    }
}

pub async fn answer(offer: &str, servers: &IceServers) -> Result<(Connecting, String)> {
    let peer_relays = relays_in(offer);
    let offer = SdpOffer::from_sdp_string(offer).map_err(|_| Error::Invalid("invalid offer"))?;
    let mut endpoint = Endpoint { peer_relays, ..Endpoint::new(servers).await? };
    let answer = endpoint.rtc.sdp_api().accept_offer(offer).map_err(failed)?;
    Ok((endpoint.start(), answer.to_sdp_string()))
}

impl Connecting {
    /// Giving up drops the receiver, which also ends the connection attempt.
    pub async fn open(self, limit: Duration) -> Result<Link> {
        timeout(limit, self.0).await.map_err(|_| Error::Timeout)?.map_err(|_| Error::Closed)
    }
}

enum Step {
    Datagram(Datagram),
    Send(Option<Vec<u8>>),
    OpenVoice,
    Speak(Option<Vec<u8>>),
    Deliver,
    Tick,
    Look,
    GiveUp,
}

struct Driver {
    rtc: Rtc,
    network: Network,
    peer_relays: Vec<SocketAddr>,
    opened: Option<oneshot::Sender<Link>>,
    link: Option<Link>,
    channel: Option<ChannelId>,
    offerer: bool,
    voice: Option<ChannelId>,
    voice_ready: Arc<AtomicBool>,
    voice_wanted: Arc<Notify>,
    /// `None` when the owner has gone.
    voice_from_owner: Option<mpsc::Receiver<Vec<u8>>>,
    voice_to_owner: mpsc::Sender<Vec<u8>>,
    from_owner: mpsc::Receiver<Vec<u8>>,
    to_owner: mpsc::Sender<Vec<u8>>,
    outgoing: VecDeque<u8>,
    incoming: VecDeque<Vec<u8>>,
    lost_at: Option<Instant>,
    tried: Instant,
    path: Path,
    /// Bytes taken from the owner.
    taken: u64,
    /// Set when the owner has gone.
    close_by: Option<Instant>,
    said_goodbye: bool,
    closed: bool,
}

impl Driver {
    fn new(endpoint: Endpoint, opened: oneshot::Sender<Link>) -> Driver {
        // Few, because a message waits behind everything in here, and pieces of files are large.
        let (sender, from_owner) = mpsc::channel(4);
        let (to_owner, receiver) = mpsc::channel(64);
        // Sound that nobody takes in time is dropped.
        let (voice_sender, voice_from_owner) = mpsc::channel(8);
        let (voice_to_owner, voice_receiver) = mpsc::channel(32);
        let (voice_ready, voice_wanted) = (Arc::new(AtomicBool::new(false)), Arc::new(Notify::new()));
        let voice = Voice {
            sender: voice_sender,
            receiver: voice_receiver,
            ready: voice_ready.clone(),
            wanted: voice_wanted.clone(),
        };
        let path = Path::default();
        Driver {
            offerer: endpoint.offerer,
            voice: None,
            voice_ready,
            voice_wanted,
            voice_from_owner: Some(voice_from_owner),
            voice_to_owner,
            rtc: endpoint.rtc,
            network: endpoint.network,
            peer_relays: endpoint.peer_relays,
            opened: Some(opened),
            link: Some(Link {
                sender,
                receiver,
                unread: Decoder::default(),
                relayed: false,
                voice,
                path: path.clone(),
                given: 0,
            }),
            path,
            taken: 0,
            tried: Instant::now(),
            channel: None,
            from_owner,
            to_owner,
            outgoing: VecDeque::new(),
            incoming: VecDeque::new(),
            lost_at: None,
            close_by: None,
            said_goodbye: false,
            closed: false,
        }
    }

    async fn run(mut self) -> std::result::Result<(), RtcError> {
        // Connectivity checks only start with the first tick. Without it the answering side waits to be
        // called, which never happens when both people are behind a router.
        self.rtc.handle_input(Input::Timeout(Instant::now()))?;
        loop {
            let deadline = self.drain().await?;
            if self.closed || !self.rtc.is_alive() {
                return Ok(());
            }
            // One change, then drain again: str0m's contract.
            if self.write_piece()? || self.finish_closing()? {
                continue;
            }
            self.note_arrived();
            let patience = if self.path.0.patient.load(Ordering::Relaxed) { MOVING_GRACE } else { RECONNECT_GRACE };
            let give_up = self.close_by.or(self.lost_at.map(|at| at + patience));
            let look = self.network.next_look();
            let step = tokio::select! {
                datagram = self.network.receive(), if self.incoming.len() < INCOMING_LIMIT => Step::Datagram(datagram),
                data = self.from_owner.recv(), if self.channel.is_some() && self.close_by.is_none() && self.outgoing.is_empty() => Step::Send(data),
                () = self.voice_wanted.notified(), if self.offerer && self.voice.is_none() && self.channel.is_some() => Step::OpenVoice,
                sound = next_sound(&mut self.voice_from_owner), if self.voice_from_owner.is_some() => Step::Speak(sound),
                permit = self.to_owner.reserve(), if !self.incoming.is_empty() => {
                    if let (Ok(permit), Some(data)) = (permit, self.incoming.pop_front()) {
                        permit.send(data);
                    }
                    Step::Deliver
                }
                () = sleep_until(give_up.unwrap_or(deadline).into()), if give_up.is_some() => Step::GiveUp,
                () = abandoned(&mut self.opened), if self.opened.is_some() => Step::GiveUp,
                () = sleep_until(look.into()), if self.channel.is_some() => Step::Look,
                () = sleep_until(deadline.into()) => Step::Tick,
            };
            match step {
                Step::Datagram(Datagram { source, local, data }) => {
                    // Anything can arrive on a UDP port; what is not ours is ignored.
                    if let Ok(contents) = data.as_slice().try_into() {
                        let receive = Receive { proto: Protocol::Udp, source, destination: local, contents };
                        self.rtc.handle_input(Input::Receive(Instant::now(), receive))?;
                        // The peer has moved. The old path would look usable for another 20 s.
                        if self.rtc.take_new_address() && self.channel.is_some() {
                            self.try_all_paths();
                        }
                    }
                }
                Step::Send(Some(data)) => {
                    self.taken += data.len() as u64;
                    self.outgoing.extend(data);
                }
                Step::Send(None) => self.close_by = Some(Instant::now() + CLOSE_DRAIN),
                Step::OpenVoice => {
                    let reliability = Reliability::MaxRetransmits { retransmits: 0 };
                    let label = VOICE_CHANNEL.to_owned();
                    let config = ChannelConfig { label, ordered: false, reliability, ..Default::default() };
                    self.voice = Some(self.rtc.direct_api().create_data_channel(config));
                }
                Step::Speak(Some(sound)) => {
                    let ready = self.voice_ready.load(Ordering::Relaxed);
                    if let Some(mut channel) = self.voice.filter(|_| ready).and_then(|id| self.rtc.channel(id))
                        && channel.buffered_amount() < VOICE_BUFFER
                        && sound.len() <= MAX_VOICE
                    {
                        channel.write(true, &sound)?;
                    }
                }
                Step::Speak(None) => self.voice_from_owner = None,
                Step::Deliver => {}
                Step::Tick => self.rtc.handle_input(Input::Timeout(Instant::now()))?,
                Step::Look => {
                    let moved = self.network.look(&mut self.rtc).await;
                    if moved || (self.lost_at.is_some() && self.tried.elapsed() > TRY_AGAIN) {
                        self.try_all_paths();
                    }
                }
                // The peer is too slow to take the rest. Say goodbye, or it waits for the connection to time out.
                Step::GiveUp if self.close_by.is_some() && !self.said_goodbye => {
                    self.said_goodbye = true;
                    self.rtc.close()?;
                }
                Step::GiveUp => return Ok(()),
            }
        }
    }

    /// Sends and reports everything str0m has ready. Returns when it wants to be called again.
    async fn drain(&mut self) -> std::result::Result<Instant, RtcError> {
        loop {
            match self.rtc.poll_output()? {
                Output::Timeout(deadline) => return Ok(deadline),
                Output::Transmit(packet) => {
                    if let Some(link) = &mut self.link {
                        link.relayed = self.network.relayed() == Some(packet.source)
                            || self.peer_relays.contains(&packet.destination);
                    }
                    self.network.send(&packet).await;
                }
                Output::Event(event) => self.event(event),
            }
        }
    }

    fn event(&mut self, event: Event) {
        match event {
            Event::ChannelOpen(id, label) if self.channel.is_none() && label != VOICE_CHANNEL => {
                self.channel = Some(id);
                self.rtc.take_new_address(); // Those of the beginning are no news.
                if let Some(mut channel) = self.rtc.channel(id) {
                    channel.set_buffered_amount_low_threshold(LOW_WATER);
                }
                if let (Some(opened), Some(link)) = (self.opened.take(), self.link.take()) {
                    self.closed |= opened.send(link).is_err();
                }
            }
            Event::ChannelOpen(id, label) if label == VOICE_CHANNEL && self.voice.is_none_or(|voice| voice == id) => {
                self.voice = Some(id);
                self.voice_ready.store(true, Ordering::Relaxed);
            }
            Event::ChannelData(data) if Some(data.id) == self.channel => self.incoming.push_back(data.data),
            Event::ChannelData(data) if Some(data.id) == self.voice && data.data.len() <= MAX_VOICE => {
                let _ = self.voice_to_owner.try_send(data.data);
            }
            Event::ChannelClose(id) if Some(id) == self.voice => {
                // What is said from now on goes through the main channel.
                self.voice_ready.store(false, Ordering::Relaxed);
            }
            Event::ChannelClose(id) if Some(id) == self.channel => self.closed = true,
            Event::Closed => self.closed = true,
            Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                self.lost_at.get_or_insert_with(Instant::now);
                self.path.set_lost(true);
            }
            Event::IceConnectionStateChange(IceConnectionState::Connected | IceConnectionState::Completed) => {
                self.lost_at = None;
                self.path.set_lost(false);
            }
            _ => {}
        }
    }

    fn try_all_paths(&mut self) {
        self.tried = Instant::now();
        self.rtc.check_paths_again();
    }

    /// Everything taken so far has arrived when SCTP waits for no confirmation any more.
    fn note_arrived(&mut self) {
        let waiting = self.channel.and_then(|id| self.rtc.channel(id)).map(|mut channel| channel.buffered_amount());
        if waiting == Some(0) && self.outgoing.is_empty() {
            self.path.0.arrived.store(self.taken, Ordering::Relaxed);
        }
    }

    /// Hands one message to SCTP. `false` means nothing is waiting or its buffer is full.
    fn write_piece(&mut self) -> std::result::Result<bool, RtcError> {
        let Some(mut channel) = self.channel.and_then(|id| self.rtc.channel(id)) else { return Ok(false) };
        if self.outgoing.is_empty() {
            return Ok(false);
        }
        let size = self.outgoing.len().min(PIECE);
        let piece: Vec<u8> = self.outgoing.iter().take(size).copied().collect();
        let written = channel.write(true, &piece)?;
        if written {
            self.outgoing.drain(..size);
        }
        Ok(written)
    }

    /// The owner is gone: once SCTP has delivered what is queued, say goodbye to the peer.
    fn finish_closing(&mut self) -> std::result::Result<bool, RtcError> {
        let unsent =
            self.channel.and_then(|id| self.rtc.channel(id)).map_or(0, |mut channel| channel.buffered_amount());
        let ready = self.close_by.is_some() && !self.said_goodbye && self.outgoing.is_empty() && unsent == 0;
        if ready {
            self.said_goodbye = true;
            self.rtc.close()?;
        }
        Ok(ready)
    }
}

async fn next_sound(sounds: &mut Option<mpsc::Receiver<Vec<u8>>>) -> Option<Vec<u8>> {
    match sounds {
        Some(sounds) => sounds.recv().await,
        None => std::future::pending().await,
    }
}

/// Resolves when nobody waits for this connection any more.
async fn abandoned(opened: &mut Option<oneshot::Sender<Link>>) {
    match opened {
        Some(opened) => opened.closed().await,
        None => std::future::pending().await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_peers_relays_are_recognised() {
        let sdp = "v=0\r\na=candidate:1 1 udp 9 10.0.0.1 5000 typ host\r\n\
                   a=candidate:2 1 udp 8 203.0.113.1 6000 typ relay raddr 0.0.0.0 rport 0\r\na=candidate:x\r\n";
        assert_eq!(relays_in(sdp), ["203.0.113.1:6000".parse().unwrap()]);
    }
}
