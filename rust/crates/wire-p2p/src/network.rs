//! The sockets of one WebRTC connection: a UDP socket per network address, the public addresses found
//! through STUN, and a TURN relay for when no direct path exists.
use std::collections::VecDeque;
use std::future::pending;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rtc_turn::client::{Client as TurnClient, ClientConfig, Event as TurnEvent};
use rustls::pki_types::CertificateDer;
use rustls::pki_types::pem::PemObject as _;
use sansio::Protocol as _;
use str0m::net::Transmit;
use str0m::{Candidate, Rtc};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket, lookup_host};
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{sleep_until, timeout, timeout_at};
use wire_core::directory::Turn;
use wire_core::{Error, Result};

/// How long the search for our public addresses may hold up a connection.
const STUN_LIMIT: Duration = Duration::from_secs(2);
/// Once one socket has its answer the others are only given this long. Virtual networks never answer.
const STUN_REST: Duration = Duration::from_millis(250);
const TURN_LIMIT: Duration = Duration::from_secs(4);
const DATAGRAMS: usize = 1024;
/// How often to look whether this computer is in another network now.
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// An address that has been away this long is given up when there are others.
const GONE_LIMIT: Duration = Duration::from_secs(5);
/// Packets for a peer the relay has not opened for yet.
const WAITING: usize = 16;
/// A picture arrives as a burst of packets; the system default can be too small for one.
const SOCKET_BUFFER: usize = 4 * 1024 * 1024;

/// Helpers for finding a path, as the user or the directory configured them.
#[derive(Clone, Debug, Default)]
pub struct IceServers {
    /// `host:port`
    pub stun: Option<String>,
    pub turn: Option<Turn>,
}

impl IceServers {
    /// The same rules as the Python client: Google's STUN server, and TURN from the environment or else from
    /// the directory. `WIRE_STUN` replaces the STUN server; empty turns it off.
    pub fn from_environment(directory: Option<Turn>) -> IceServers {
        let get = |name: &str| std::env::var(name).unwrap_or_default().trim().to_owned();
        let stun = std::env::var("WIRE_STUN").unwrap_or_else(|_| "stun.l.google.com:19302".into());
        let own = Turn {
            urls: vec![get("WIRE_TURN_URL")],
            username: get("WIRE_TURN_USERNAME"),
            credential: get("WIRE_TURN_CREDENTIAL"),
        };
        IceServers {
            stun: Some(stun).filter(|stun| !stun.trim().is_empty()),
            turn: if own.urls[0].is_empty() { directory } else { Some(own) },
        }
    }
}

/// A datagram for `Rtc::handle_input`.
pub struct Datagram {
    pub source: SocketAddr,
    pub local: SocketAddr,
    pub data: Vec<u8>,
}

pub struct Network {
    sockets: Vec<Socket>,
    reflexive: Vec<(SocketAddr, SocketAddr)>,
    received: mpsc::Receiver<Datagram>,
    /// For the readers of sockets opened later.
    arriving: mpsc::Sender<Datagram>,
    relay: Option<Relay>,
    turn: Option<Turn>,
    /// A relay for the network we have moved to.
    next_relay: Option<JoinHandle<Option<Relay>>>,
    looked: Instant,
}

struct Socket {
    socket: Arc<UdpSocket>,
    local: SocketAddr,
    reader: JoinHandle<()>,
    /// Since when this computer does not have the address any more.
    gone: Option<Instant>,
}

impl Socket {
    fn new(socket: Arc<UdpSocket>, out: mpsc::Sender<Datagram>) -> Option<Socket> {
        let local = socket.local_addr().ok()?;
        Some(Socket { reader: tokio::spawn(read_socket(socket.clone(), local, out)), socket, local, gone: None })
    }
}

impl Drop for Socket {
    fn drop(&mut self) {
        self.reader.abort();
    }
}

/// The addresses of this computer that others may reach.
fn own_addresses() -> std::io::Result<Vec<IpAddr>> {
    let usable = |interface: &if_addrs::Interface| !interface.is_loopback() && !interface.is_link_local();
    Ok(if_addrs::get_if_addrs()?.iter().filter(|interface| usable(interface)).map(if_addrs::Interface::ip).collect())
}

async fn open_relay(turn: &Turn) -> Option<Relay> {
    for url in &turn.urls {
        if let Ok(Ok(relay)) = timeout(TURN_LIMIT, Relay::open(url, turn)).await {
            return Some(relay);
        }
    }
    None
}

/// Which kinds of addresses others could reach us at: `host`, `srflx` (found through STUN) and `relay`.
pub async fn kinds_of_addresses(servers: &IceServers) -> Result<Vec<&'static str>> {
    let network = Network::open(servers).await?;
    let mut kinds = vec!["host"];
    kinds.extend((!network.reflexive.is_empty()).then_some("srflx"));
    kinds.extend(network.relay.is_some().then_some("relay"));
    Ok(kinds)
}

impl Network {
    /// Opens the sockets and finds the addresses. Helpers that do not answer are left out.
    pub async fn open(servers: &IceServers) -> Result<Network> {
        let mut addresses = own_addresses()?;
        if addresses.is_empty() {
            addresses.push(Ipv4Addr::LOCALHOST.into()); // offline: both people on this computer
        }
        // An interface can disappear between listing and binding.
        let sockets: Vec<_> = addresses.iter().filter_map(|ip| bind((*ip, 0).into()).ok()).collect();
        if sockets.is_empty() {
            return Err(Error::Invalid("no usable network address"));
        }
        let relay = async { open_relay(servers.turn.as_ref()?).await };
        let (reflexive, relay) = tokio::join!(public_addresses(&sockets, servers.stun.as_deref()), relay);
        let (arriving, received) = mpsc::channel(DATAGRAMS);
        let sockets = sockets.into_iter().filter_map(|socket| Socket::new(socket, arriving.clone())).collect();
        let (turn, looked) = (servers.turn.clone(), Instant::now());
        Ok(Network { sockets, reflexive, received, arriving, relay, turn, next_relay: None, looked })
    }

    /// When `look` wants to be called again.
    pub fn next_look(&self) -> Instant {
        self.looked + LOOK_EVERY
    }

    /// Looks whether this computer has moved to another network, and if so goes on from there. True when there is something new
    /// to try. Nobody has to be told: the peer learns our new address from the first packet that comes from it.
    pub async fn look(&mut self, rtc: &mut Rtc) -> bool {
        self.looked = Instant::now();
        let Ok(addresses) = own_addresses() else { return false };
        let mut news = false;
        for ip in &addresses {
            if self.sockets.iter().all(|socket| socket.local.ip() != *ip)
                && let Some(socket) = bind((*ip, 0).into()).ok().and_then(|new| Socket::new(new, self.arriving.clone()))
            {
                if let Ok(candidate) = Candidate::host(socket.local, "udp") {
                    rtc.add_local_candidate(candidate);
                }
                self.sockets.push(socket);
                news = true;
            }
        }
        // The same address often comes back a moment later, and routers then still know its port. It is given up when there is
        // another one to use.
        self.sockets.retain_mut(|socket| {
            let here = socket.local.ip().is_loopback() || addresses.contains(&socket.local.ip());
            socket.gone = if here { None } else { socket.gone.or(Some(Instant::now())) };
            let over = socket.gone.is_some_and(|at| news || (!addresses.is_empty() && at.elapsed() > GONE_LIMIT));
            if over && let Ok(candidate) = Candidate::host(socket.local, "udp") {
                rtc.direct_api().invalidate_candidate(&candidate);
            }
            !over
        });
        news | self.look_after_relay(rtc, &addresses).await
    }

    async fn look_after_relay(&mut self, rtc: &mut Rtc, addresses: &[IpAddr]) -> bool {
        let Some(turn) = &self.turn else { return false };
        let works = self.relay.as_ref().is_some_and(|relay| addresses.contains(&relay.local.ip()));
        if works || addresses.is_empty() {
            return false;
        }
        match self.next_relay.take_if(|opening| opening.is_finished()) {
            Some(opened) => {
                let Ok(Some(relay)) = opened.await else { return false };
                let candidate = |relay: &Relay| Candidate::relayed(relay.address, relay.address, "udp");
                if let Some(Ok(old)) = self.relay.as_ref().map(candidate) {
                    rtc.direct_api().invalidate_candidate(&old);
                }
                if let Ok(new) = candidate(&relay) {
                    rtc.add_local_candidate(new);
                }
                self.relay = Some(relay);
                true
            }
            None => {
                if self.next_relay.is_none() {
                    let turn = turn.clone();
                    self.next_relay = Some(tokio::spawn(async move { open_relay(&turn).await }));
                }
                false
            }
        }
    }

    pub fn add_candidates(&self, rtc: &mut Rtc) {
        let hosts = self.sockets.iter().map(|socket| Candidate::host(socket.local, "udp"));
        let public = self.reflexive.iter().map(|(public, base)| Candidate::server_reflexive(*public, *base, "udp"));
        let relayed = self.relay.iter().map(|relay| Candidate::relayed(relay.address, relay.address, "udp"));
        for candidate in hosts.chain(public).chain(relayed).flatten() {
            rtc.add_local_candidate(candidate);
        }
    }

    /// Our address at the relay, if there is one.
    pub fn relayed(&self) -> Option<SocketAddr> {
        self.relay.as_ref().map(|relay| relay.address)
    }

    /// The next datagram from a peer. Nothing is lost when the wait is cancelled.
    pub async fn receive(&mut self) -> Datagram {
        loop {
            if let Some(datagram) = self.relay.as_mut().and_then(|relay| relay.arrived.pop_front()) {
                return datagram;
            }
            let timer = self.relay.as_mut().and_then(|relay| relay.client.poll_timeout());
            tokio::select! {
                Some(datagram) = self.received.recv() => return datagram,
                Some(data) = async { self.relay.as_mut()?.transport.incoming().recv().await }, if self.relay.is_some() => {
                    if let Some(relay) = &mut self.relay {
                        relay.handle(data);
                    }
                }
                () = async { match timer { Some(at) => sleep_until(at.into()).await, None => pending().await } } => {
                    if let Some(relay) = &mut self.relay {
                        let _ = relay.client.handle_timeout(Instant::now());
                        relay.flush();
                    }
                }
            }
        }
    }

    /// A send error (no route, full buffer) equals a lost packet and is repaired as one.
    pub async fn send(&mut self, packet: &Transmit) {
        if let Some(relay) = self.relay.as_mut().filter(|relay| relay.address == packet.source) {
            relay.send(&packet.contents, packet.destination);
        } else if let Some(socket) = self.sockets.iter().find(|socket| socket.local == packet.source) {
            let _ = socket.socket.send_to(&packet.contents, packet.destination).await;
        }
    }
}

fn bind(address: SocketAddr) -> std::io::Result<Arc<UdpSocket>> {
    let socket = std::net::UdpSocket::bind(address)?;
    socket.set_nonblocking(true)?;
    let options = socket2::SockRef::from(&socket);
    // The system may allow less. That is slower under load, not an error.
    let _ = options.set_recv_buffer_size(SOCKET_BUFFER);
    let _ = options.set_send_buffer_size(SOCKET_BUFFER);
    Ok(Arc::new(UdpSocket::from_std(socket)?))
}

async fn read_socket(socket: Arc<UdpSocket>, local: SocketAddr, out: mpsc::Sender<Datagram>) {
    let mut buffer = vec![0; 2048];
    loop {
        match socket.recv_from(&mut buffer).await {
            Ok((size, source)) => {
                if out.send(Datagram { source, local, data: buffer[..size].to_vec() }).await.is_err() {
                    return;
                }
            }
            // Windows reports an unreachable peer here. That is not the end of the socket.
            Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
        }
    }
}

// -- STUN ------------------------------------------------------------------------------------

/// Pairs of public address and the socket it belongs to.
async fn public_addresses(sockets: &[Arc<UdpSocket>], server: Option<&str>) -> Vec<(SocketAddr, SocketAddr)> {
    let mut deadline = tokio::time::Instant::now() + STUN_LIMIT;
    let Some(server) = server else { return Vec::new() };
    let Ok(Ok(servers)) = timeout_at(deadline, lookup_host(server)).await else { return Vec::new() };
    let servers: Vec<_> = servers.collect();
    let mut asked = JoinSet::new();
    for socket in sockets {
        let Ok(local) = socket.local_addr() else { continue };
        if let Some(server) = servers.iter().find(|server| server.is_ipv4() == local.is_ipv4()) {
            asked.spawn(public_address(socket.clone(), *server));
        }
    }
    let mut found: Vec<(SocketAddr, SocketAddr)> = Vec::new();
    while let Ok(Some(answer)) = timeout_at(deadline, asked.join_next()).await {
        if let Ok(Ok((public, base))) = answer
            && public != base
            && found.iter().all(|(known, _)| *known != public)
        {
            found.push((public, base));
            deadline = deadline.min(tokio::time::Instant::now() + STUN_REST);
        }
    }
    found
}

async fn public_address(socket: Arc<UdpSocket>, server: SocketAddr) -> Result<(SocketAddr, SocketAddr)> {
    let local = socket.local_addr()?;
    let mut client = turn_client(local, None, "", "")?;
    client.send_binding_request_to(Instant::now(), server).map_err(turn_error)?;
    let mut buffer = [0; 1500];
    loop {
        while let Some(packet) = client.poll_write() {
            socket.send_to(&packet.message, server).await?;
        }
        while let Some(event) = client.poll_event() {
            match event {
                TurnEvent::BindingResponse(_, public) => return Ok((public, local)),
                TurnEvent::BindingError(..) | TurnEvent::TransactionTimeout(_) => return Err(Error::Timeout),
                _ => {}
            }
        }
        let wake = client.poll_timeout().unwrap_or_else(|| Instant::now() + STUN_LIMIT);
        match timeout_at(wake.into(), socket.recv_from(&mut buffer)).await {
            Ok(received) => {
                let (size, source) = received?;
                let _ = client.handle_read(tagged(&buffer[..size], source, local));
            }
            Err(_) => client.handle_timeout(Instant::now()).map_err(turn_error)?,
        }
    }
}

fn turn_error(error: rtc_shared::error::Error) -> Error {
    Error::Io(std::io::Error::other(error))
}

fn turn_client(local: SocketAddr, server: Option<SocketAddr>, username: &str, password: &str) -> Result<TurnClient> {
    let config = ClientConfig {
        turn_serv_addr: server.map(|server| server.to_string()).unwrap_or_default(),
        local_addr: local,
        username: username.to_owned(),
        password: password.to_owned(),
        ..ClientConfig::default()
    };
    TurnClient::new(config, Arc::new(rtc_crypto::providers::AwsLcRsProvider::new())).map_err(turn_error)
}

fn tagged(data: &[u8], source: SocketAddr, local: SocketAddr) -> rtc_shared::TaggedBytesMut {
    rtc_shared::TransportMessage {
        now: Instant::now(),
        transport: rtc_shared::TransportContext {
            local_addr: local,
            peer_addr: source,
            transport_protocol: rtc_shared::TransportProtocol::UDP,
            ecn: None,
        },
        message: data.into(),
    }
}

// -- TURN ------------------------------------------------------------------------------------

#[derive(Debug, PartialEq)]
struct TurnUrl {
    host: String,
    port: u16,
    tcp: bool,
    tls: bool,
}

impl TurnUrl {
    /// `turn:host[:port][?transport=udp|tcp]` or `turns:...`, IPv6 addresses in brackets.
    fn parse(url: &str) -> Option<TurnUrl> {
        let (scheme, rest) = url.split_once(':')?;
        let tls = match scheme {
            "turn" => false,
            "turns" => true,
            _ => return None,
        };
        let (place, query) = rest.split_once('?').unwrap_or((rest, ""));
        let tcp = match query {
            "" => tls,
            "transport=udp" if !tls => false,
            "transport=tcp" => true,
            _ => return None,
        };
        let (host, port) = match place.strip_prefix('[').and_then(|place| place.split_once(']')) {
            Some((host, port)) => (host, port.strip_prefix(':')),
            None => place.split_once(':').map_or((place, None), |(host, port)| (host, Some(port))),
        };
        let port = port.map_or(Some(if tls { 5349 } else { 3478 }), |port| port.parse().ok())?;
        (!host.is_empty()).then(|| TurnUrl { host: host.to_owned(), port, tcp, tls })
    }
}

/// How we reach the relay. Relayed packets are UDP on the other side in every case.
enum Transport {
    Udp { socket: Arc<UdpSocket>, incoming: mpsc::Receiver<Vec<u8>>, reader: JoinHandle<()> },
    Stream { outgoing: mpsc::Sender<Vec<u8>>, incoming: mpsc::Receiver<Vec<u8>> },
}

impl Transport {
    fn incoming(&mut self) -> &mut mpsc::Receiver<Vec<u8>> {
        match self {
            Transport::Udp { incoming, .. } | Transport::Stream { incoming, .. } => incoming,
        }
    }

    async fn udp(server: SocketAddr) -> Result<(Transport, SocketAddr)> {
        let any: SocketAddr = if server.is_ipv4() { ([0; 4], 0).into() } else { ([0_u16; 8], 0).into() };
        let socket = bind(any)?;
        socket.connect(server).await?;
        let local = socket.local_addr()?;
        let (sender, incoming) = mpsc::channel(DATAGRAMS);
        let reading = socket.clone();
        let reader = tokio::spawn(async move {
            let mut buffer = vec![0; 2048];
            loop {
                match reading.recv(&mut buffer).await {
                    Ok(size) => {
                        if sender.send(buffer[..size].to_vec()).await.is_err() {
                            return;
                        }
                    }
                    Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
                }
            }
        });
        Ok((Transport::Udp { socket, incoming, reader }, local))
    }

    async fn stream(server: SocketAddr, tls: Option<&str>) -> Result<(Transport, SocketAddr)> {
        let tcp = TcpStream::connect(server).await?;
        tcp.set_nodelay(true)?;
        let local = tcp.local_addr()?;
        let (outgoing, to_write) = mpsc::channel(DATAGRAMS);
        let (arrived, incoming) = mpsc::channel(DATAGRAMS);
        match tls {
            None => drop(tokio::spawn(run_stream(tcp, to_write, arrived))),
            Some(host) => {
                let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
                let mut roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
                // For a relay with a certificate of one's own; OpenSSL, and so the Python client, reads it as well.
                if let Some(file) = std::env::var_os("SSL_CERT_FILE") {
                    let more = CertificateDer::pem_file_iter(file).into_iter().flatten().flatten();
                    roots.add_parsable_certificates(more);
                }
                let config = rustls::ClientConfig::builder_with_provider(provider)
                    .with_safe_default_protocol_versions()
                    .map_err(|_| Error::Invalid("TLS is not available"))?
                    .with_root_certificates(roots)
                    .with_no_client_auth();
                let name = rustls::pki_types::ServerName::try_from(host.to_owned())
                    .map_err(|_| Error::Invalid("invalid TURN server name"))?;
                let stream = tokio_rustls::TlsConnector::from(Arc::new(config)).connect(name, tcp).await?;
                tokio::spawn(run_stream(stream, to_write, arrived));
            }
        }
        Ok((Transport::Stream { outgoing, incoming }, local))
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        if let Transport::Udp { reader, .. } = self {
            reader.abort();
        }
    }
}

/// Size of the first TURN message in a byte stream, once enough of it is there to tell.
fn message_size(buffer: &[u8]) -> Option<usize> {
    let body = usize::from(u16::from_be_bytes([*buffer.get(2)?, *buffer.get(3)?]));
    // Channel data (01 in the top bits) is padded to 4 bytes on a stream; STUN messages always are.
    Some(if buffer[0] >> 6 == 1 { 4 + body.next_multiple_of(4) } else { 20 + body })
}

async fn run_stream(
    stream: impl tokio::io::AsyncRead + tokio::io::AsyncWrite,
    mut outgoing: mpsc::Receiver<Vec<u8>>,
    arrived: mpsc::Sender<Vec<u8>>,
) {
    let (mut reader, mut writer) = tokio::io::split(stream);
    let write = async {
        while let Some(data) = outgoing.recv().await {
            if writer.write_all(&data).await.is_err() || (outgoing.is_empty() && writer.flush().await.is_err()) {
                return;
            }
        }
        let _ = writer.shutdown().await;
    };
    let read = async {
        let mut buffer = Vec::new();
        loop {
            while let Some(size) = message_size(&buffer).filter(|size| *size <= buffer.len()) {
                if arrived.send(buffer.drain(..size).collect()).await.is_err() {
                    return pending().await; // The owner is gone; the writer ends this task.
                }
            }
            if matches!(reader.read_buf(&mut buffer).await, Ok(0) | Err(_)) {
                return;
            }
        }
    };
    tokio::select! { () = write => {}, () = read => {} }
}

struct Relay {
    client: TurnClient,
    transport: Transport,
    server: SocketAddr,
    local: SocketAddr,
    /// Where peers reach us.
    address: SocketAddr,
    arrived: VecDeque<Datagram>,
    waiting: VecDeque<(SocketAddr, Vec<u8>)>,
}

impl Relay {
    async fn open(url: &str, turn: &Turn) -> Result<Relay> {
        let url = TurnUrl::parse(url).ok_or(Error::Invalid("invalid TURN address"))?;
        let servers: Vec<_> = lookup_host((url.host.as_str(), url.port)).await?.collect();
        // Peers are most likely to have IPv4.
        let server = servers.iter().find(|server| server.is_ipv4()).or(servers.first());
        let server = *server.ok_or(Error::Invalid("unknown TURN server"))?;
        let (transport, local) = if url.tcp {
            Transport::stream(server, url.tls.then_some(url.host.as_str())).await?
        } else {
            Transport::udp(server).await?
        };
        let mut client = turn_client(local, Some(server), &turn.username, &turn.credential)?;
        client.allocate(Instant::now()).map_err(turn_error)?;
        let (arrived, waiting) = (VecDeque::new(), VecDeque::new());
        let mut relay = Relay { client, transport, server, local, address: server, arrived, waiting };
        loop {
            relay.write();
            while let Some(event) = relay.client.poll_event() {
                match event {
                    TurnEvent::AllocateResponse(_, address) => {
                        relay.address = address;
                        return Ok(relay);
                    }
                    TurnEvent::AllocateError(_, error) => return Err(turn_error(error)),
                    TurnEvent::TransactionTimeout(_) => return Err(Error::Timeout),
                    _ => {}
                }
            }
            let wake = relay.client.poll_timeout().unwrap_or_else(|| Instant::now() + TURN_LIMIT);
            match timeout_at(wake.into(), relay.transport.incoming().recv()).await {
                Ok(data) => {
                    let _ = relay.client.handle_read(tagged(&data.ok_or(Error::Closed)?, server, local));
                }
                Err(_) => relay.client.handle_timeout(Instant::now()).map_err(turn_error)?,
            }
        }
    }

    fn send(&mut self, data: &[u8], peer: SocketAddr) {
        let now = Instant::now();
        let Ok(mut relay) = self.client.relay(self.address) else { return };
        // The relay forwards only for addresses we have named. Naming one takes a round trip.
        if relay.send_to(now, data, peer).is_err() && relay.create_permission(now, peer).is_ok() {
            if self.waiting.len() == WAITING {
                self.waiting.pop_front();
            }
            self.waiting.push_back((peer, data.to_vec()));
        }
        self.write();
    }

    fn handle(&mut self, data: Vec<u8>) {
        // Whatever cannot be understood is dropped like any other damaged packet.
        let _ = self.client.handle_read(tagged(&data, self.server, self.local));
        self.flush();
    }

    fn flush(&mut self) {
        while let Some(event) = self.client.poll_event() {
            match event {
                TurnEvent::DataIndicationOrChannelData(_, source, data) => {
                    self.arrived.push_back(Datagram { source, local: self.address, data: data.to_vec() });
                }
                TurnEvent::CreatePermissionResponse(_, allowed) => {
                    for (peer, data) in std::mem::take(&mut self.waiting) {
                        if peer.ip() == allowed.ip() {
                            self.send(&data, peer);
                        } else {
                            self.waiting.push_back((peer, data));
                        }
                    }
                }
                _ => {}
            }
        }
        self.write();
    }

    /// Never waits: a full buffer drops the packet, as the network would.
    fn write(&mut self) {
        while let Some(packet) = self.client.poll_write() {
            match &self.transport {
                Transport::Udp { socket, .. } => drop(socket.try_send(&packet.message)),
                Transport::Stream { outgoing, .. } => drop(outgoing.try_send(packet.message.to_vec())),
            }
        }
    }
}

impl Drop for Network {
    fn drop(&mut self) {
        self.next_relay.iter().for_each(JoinHandle::abort);
    }
}

impl Drop for Relay {
    /// Gives the address back instead of leaving it to time out.
    fn drop(&mut self) {
        if let Ok(mut relay) = self.client.relay(self.address) {
            let _ = relay.close(Instant::now());
            self.write();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_addresses() {
        let url = |host: &str, port, tcp, tls| Some(TurnUrl { host: host.into(), port, tcp, tls });
        assert_eq!(TurnUrl::parse("turn:relay.example"), url("relay.example", 3478, false, false));
        assert_eq!(TurnUrl::parse("turn:relay.example:99?transport=tcp"), url("relay.example", 99, true, false));
        assert_eq!(TurnUrl::parse("turns:relay.example"), url("relay.example", 5349, true, true));
        assert_eq!(TurnUrl::parse("turn:[::1]:99?transport=udp"), url("::1", 99, false, false));
        for wrong in ["", "turn:", "stun:x", "turn:x:port", "turn:x?transport=sctp", "turns:x?transport=udp"] {
            assert_eq!(TurnUrl::parse(wrong), None, "{wrong}");
        }
    }

    #[test]
    fn messages_in_a_stream() {
        assert_eq!(message_size(&[0, 1, 0]), None);
        assert_eq!(message_size(&[0, 1, 0, 8, 0]), Some(28));
        assert_eq!(message_size(&[0x40, 0, 0, 5]), Some(12));
        assert_eq!(message_size(&[0x40, 0, 0, 8]), Some(12));
    }
}
