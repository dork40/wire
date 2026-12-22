//! One peer-to-peer connection carrying a reliable byte stream.
//!
//! str0m does the protocol work without touching a socket. The task in this file owns the UDP
//! sockets and the clock, so every datagram we send passes through here.
use std::collections::VecDeque;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::channel::ChannelId;
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc, RtcError};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::{sleep_until, timeout};
use wire_core::frame::Decoder;
use wire_core::{Error, Result};

const MAIN_CHANNEL: &str = "wire";
const VOICE_CHANNEL: &str = "wire-voice";
/// The largest message every WebRTC stack accepts.
const PIECE: usize = 16 * 1024;
const SEND_BUFFER: usize = 1024 * 1024;
const LOW_WATER: usize = 256 * 1024;
/// ICE may lose the path for a moment (Wi-Fi roaming) and find it again.
const RECONNECT_GRACE: Duration = Duration::from_secs(15);
/// Messages the owner has not taken yet. Above this we stop reading and SCTP slows the peer down.
const INCOMING_LIMIT: usize = 512;
const CLOSE_DRAIN: Duration = Duration::from_secs(2);

/// An open connection. Dropping it closes the connection after sending what is queued.
pub struct Link {
    /// Bytes to the peer. Waits while the peer is slower than we are.
    pub sender: mpsc::Sender<Vec<u8>>,
    /// Bytes from the peer, in order. `None` means the connection is over.
    pub receiver: mpsc::Receiver<Vec<u8>>,
    /// Bytes already taken from `receiver` that belong to frames after the handshake.
    pub(crate) unread: Decoder,
}

pub struct PendingOffer {
    endpoint: Endpoint,
    pending: SdpPendingOffer,
}

/// Signalling is done; the connection is being established.
pub struct Connecting(oneshot::Receiver<Link>);

struct Endpoint {
    rtc: Rtc,
    sockets: Vec<Arc<UdpSocket>>,
}

fn failed(error: RtcError) -> Error {
    Error::Io(io::Error::other(error))
}

impl Endpoint {
    async fn new() -> Result<Endpoint> {
        let mut rtc = Rtc::builder().set_sctp_max_buffered_amount(SEND_BUFFER).build(Instant::now());
        let mut addresses: Vec<_> = if_addrs::get_if_addrs()?
            .iter()
            .filter(|interface| !interface.is_loopback() && !interface.is_link_local())
            .map(if_addrs::Interface::ip)
            .collect();
        if addresses.is_empty() {
            addresses.push(Ipv4Addr::LOCALHOST.into()); // offline: both people on this computer
        }
        let mut sockets = Vec::new();
        for address in addresses {
            // An interface can disappear between listing and binding.
            let Ok(socket) = UdpSocket::bind((address, 0)).await else { continue };
            if let Ok(candidate) = Candidate::host(socket.local_addr()?, "udp") {
                rtc.add_local_candidate(candidate);
                sockets.push(Arc::new(socket));
            }
        }
        if sockets.is_empty() {
            return Err(Error::Invalid("no usable network address"));
        }
        Ok(Endpoint { rtc, sockets })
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
pub async fn offer() -> Result<(PendingOffer, String)> {
    let mut endpoint = Endpoint::new().await?;
    let mut change = endpoint.rtc.sdp_api();
    change.add_channel(MAIN_CHANNEL.into());
    let (offer, pending) = change.apply().ok_or(Error::Invalid("could not create an offer"))?;
    Ok((PendingOffer { endpoint, pending }, offer.to_sdp_string()))
}

impl PendingOffer {
    pub fn accept(mut self, answer: &str) -> Result<Connecting> {
        let answer = SdpAnswer::from_sdp_string(answer).map_err(|_| Error::Invalid("invalid answer"))?;
        self.endpoint.rtc.sdp_api().accept_answer(self.pending, answer).map_err(failed)?;
        Ok(self.endpoint.start())
    }
}

pub async fn answer(offer: &str) -> Result<(Connecting, String)> {
    let offer = SdpOffer::from_sdp_string(offer).map_err(|_| Error::Invalid("invalid offer"))?;
    let mut endpoint = Endpoint::new().await?;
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
    Datagram(SocketAddr, SocketAddr, Vec<u8>),
    Send(Option<Vec<u8>>),
    Deliver,
    Tick,
    GiveUp,
}

struct Driver {
    rtc: Rtc,
    sockets: Vec<Arc<UdpSocket>>,
    opened: Option<oneshot::Sender<Link>>,
    link: Option<Link>,
    channel: Option<ChannelId>,
    from_owner: mpsc::Receiver<Vec<u8>>,
    to_owner: mpsc::Sender<Vec<u8>>,
    outgoing: VecDeque<u8>,
    incoming: VecDeque<Vec<u8>>,
    lost_at: Option<Instant>,
    /// Set when the owner has gone.
    close_by: Option<Instant>,
    said_goodbye: bool,
    closed: bool,
}

impl Driver {
    fn new(endpoint: Endpoint, opened: oneshot::Sender<Link>) -> Driver {
        let (sender, from_owner) = mpsc::channel(16);
        let (to_owner, receiver) = mpsc::channel(64);
        Driver {
            rtc: endpoint.rtc,
            sockets: endpoint.sockets,
            opened: Some(opened),
            link: Some(Link { sender, receiver, unread: Decoder::default() }),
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
        let (datagrams, mut received) = mpsc::channel(256);
        let mut readers = JoinSet::new();
        for socket in &self.sockets {
            readers.spawn(read_socket(socket.clone(), datagrams.clone()));
        }
        loop {
            let deadline = self.drain().await?;
            if self.closed || !self.rtc.is_alive() {
                return Ok(());
            }
            // One change, then drain again: str0m's contract.
            if self.write_piece()? || self.finish_closing()? {
                continue;
            }
            let give_up = self.close_by.or(self.lost_at.map(|at| at + RECONNECT_GRACE));
            let step = tokio::select! {
                Some((source, local, data)) = received.recv(), if self.incoming.len() < INCOMING_LIMIT => Step::Datagram(source, local, data),
                data = self.from_owner.recv(), if self.channel.is_some() && self.close_by.is_none() && self.outgoing.is_empty() => Step::Send(data),
                permit = self.to_owner.reserve(), if !self.incoming.is_empty() => {
                    if let (Ok(permit), Some(data)) = (permit, self.incoming.pop_front()) {
                        permit.send(data);
                    }
                    Step::Deliver
                }
                () = sleep_until(give_up.unwrap_or(deadline).into()), if give_up.is_some() => Step::GiveUp,
                () = abandoned(&mut self.opened), if self.opened.is_some() => Step::GiveUp,
                () = sleep_until(deadline.into()) => Step::Tick,
            };
            match step {
                Step::Datagram(source, local, data) => {
                    // Anything can arrive on a UDP port; what is not ours is ignored.
                    if let Ok(contents) = data.as_slice().try_into() {
                        let receive = Receive { proto: Protocol::Udp, source, destination: local, contents };
                        self.rtc.handle_input(Input::Receive(Instant::now(), receive))?;
                    }
                }
                Step::Send(Some(data)) => self.outgoing.extend(data),
                Step::Send(None) => self.close_by = Some(Instant::now() + CLOSE_DRAIN),
                Step::Deliver => {}
                Step::Tick => self.rtc.handle_input(Input::Timeout(Instant::now()))?,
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
                    let socket = self.sockets.iter().find(|s| s.local_addr().is_ok_and(|a| a == packet.source));
                    if let Some(socket) = socket {
                        // A send error (no route, full buffer) equals a lost packet and is repaired as one.
                        let _ = socket.send_to(&packet.contents, packet.destination).await;
                    }
                }
                Output::Event(event) => self.event(event),
            }
        }
    }

    fn event(&mut self, event: Event) {
        match event {
            Event::ChannelOpen(id, label) if self.channel.is_none() && label != VOICE_CHANNEL => {
                self.channel = Some(id);
                if let Some(mut channel) = self.rtc.channel(id) {
                    channel.set_buffered_amount_low_threshold(LOW_WATER);
                }
                if let (Some(opened), Some(link)) = (self.opened.take(), self.link.take()) {
                    self.closed |= opened.send(link).is_err();
                }
            }
            Event::ChannelData(data) if Some(data.id) == self.channel => self.incoming.push_back(data.data),
            Event::ChannelClose(id) if Some(id) == self.channel => self.closed = true,
            Event::Closed => self.closed = true,
            Event::IceConnectionStateChange(IceConnectionState::Disconnected) => {
                self.lost_at.get_or_insert_with(Instant::now);
            }
            Event::IceConnectionStateChange(_) => self.lost_at = None,
            _ => {}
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

/// Resolves when nobody waits for this connection any more.
async fn abandoned(opened: &mut Option<oneshot::Sender<Link>>) {
    match opened {
        Some(opened) => opened.closed().await,
        None => std::future::pending().await,
    }
}

async fn read_socket(socket: Arc<UdpSocket>, out: mpsc::Sender<(SocketAddr, SocketAddr, Vec<u8>)>) {
    let Ok(local) = socket.local_addr() else { return };
    let mut buffer = vec![0; 2048];
    loop {
        match socket.recv_from(&mut buffer).await {
            Ok((size, source)) => {
                if out.send((source, local, buffer[..size].to_vec())).await.is_err() {
                    return;
                }
            }
            // Windows reports an unreachable peer here. That is not the end of the socket.
            Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
        }
    }
}
