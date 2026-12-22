//! The connection to the directory server: login, presence, friends and signalling.
use std::sync::Arc;
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, SignatureScheme};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf, split};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use crate::crypto::{self, Key, b64, unb64, unb64_array};
use crate::frame;
use crate::identity::{Account, Identity, Recovery};
use crate::store::DataDir;
use crate::{Error, PROTOCOL_VERSION, Result, harmless_name};

const STEP: Duration = Duration::from_secs(10);

/// An identity vouched for by the directory. Call `verify` before using it.
#[derive(Clone, Debug, Deserialize)]
pub struct SignedIdentity {
    name: String,
    public: String,
    sign_public: String,
    identity_signature: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PeerIdentity {
    pub name: String,
    pub public: Key,
    pub sign_public: Key,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Group {
    pub name: String,
    /// Ids of messages, newest last.
    #[serde(default)]
    pub pins: Vec<String>,
    pub members: Vec<Member>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct Member {
    #[serde(flatten)]
    pub identity: SignedIdentity,
    /// When the list was made.
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub role: String,
}

impl SignedIdentity {
    /// As claimed. Only `verify` tells whether it is true.
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn verify(&self, directory: &Key) -> Result<PeerIdentity> {
        // The server would have to be malicious or broken, but it is not to write into our files even then.
        if !harmless_name(&self.name) {
            return Err(Error::Invalid("the directory sent an impossible username"));
        }
        let (public, sign_public) = (unb64_array(&self.public)?, unb64_array(&self.sign_public)?);
        let signed = crypto::directory_identity_bytes(&self.name, &public, &sign_public);
        crypto::verify(directory, &signed, &unb64(&self.identity_signature)?)?;
        Ok(PeerIdentity { name: self.name.clone(), public, sign_public })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Presence {
    pub name: String,
    #[serde(default)]
    pub online: bool,
    #[serde(default)]
    pub dnd: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerPacket {
    /// Someone wants to open a room with us.
    Request(SignedIdentity),
    Waiting {
        to: String,
    },
    /// A room was accepted; both sides get this.
    Accepted(SignedIdentity),
    P2pSignal {
        from: String,
        id: String,
        kind: String,
        #[serde(default)]
        sdp: String,
    },
    Friends {
        users: Vec<Presence>,
        requests: Vec<String>,
    },
    Discover {
        users: Vec<Presence>,
    },
    FriendRequest {
        from: String,
    },
    FriendRequestSent {
        to: String,
    },
    FriendAdded {
        name: String,
    },
    FriendDeclined {
        name: String,
    },
    FriendRemoved {
        name: String,
    },
    GroupList {
        groups: Vec<Group>,
    },
    GroupInvite {
        group: String,
        from: String,
    },
    GroupLeft {
        group: String,
    },
    GroupKicked {
        group: String,
    },
    IdentityBackupSaved,
    /// Our settings as another of our computers has left them, encrypted.
    SyncState {
        #[serde(default)]
        settings: Option<String>,
    },
    ServerStats(ServerStats),
    Pong {
        id: String,
    },
    Error {
        message: String,
    },
    /// Something this version does not use.
    #[serde(other)]
    Other,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(default)]
pub struct ServerStats {
    pub version: String,
    /// Seconds.
    pub uptime: u64,
    pub online: u64,
    pub accounts: u64,
    pub groups: u64,
    pub queued_packets: u64,
    pub turn: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct Turn {
    pub urls: Vec<String>,
    pub username: String,
    pub credential: String,
}

/// Accepts any certificate but still checks that the server owns its key. The key itself
/// is compared with the pin right after the handshake, before anything is sent.
#[derive(Debug)]
struct PinLater(Arc<CryptoProvider>);

impl ServerCertVerifier for PinLater {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        vec![SignatureScheme::ED25519]
    }
}

fn certificate_key(der: &[u8]) -> Result<Key> {
    let bad = Error::Invalid("directory TLS certificate uses an unsupported key");
    let Ok((_, certificate)) = x509_parser::parse_x509_certificate(der) else { return Err(bad) };
    let key = certificate.public_key();
    if key.algorithm.algorithm != x509_parser::oid_registry::OID_SIG_ED25519 {
        return Err(bad);
    }
    key.subject_public_key.data.as_ref().try_into().map_err(|_| bad)
}

struct Connection {
    stream: TlsStream<TcpStream>,
    key: Key,
}

impl Connection {
    async fn open(data: &DataDir, host: &str, port: u16) -> Result<Connection> {
        let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
        let config = ClientConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(|_| Error::Invalid("TLS is not available"))?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(PinLater(provider)))
            .with_no_client_auth();
        let name = ServerName::try_from(host.to_owned()).map_err(|_| Error::Invalid("invalid server name"))?;
        let stream = step(async {
            let tcp = TcpStream::connect((host, port)).await?;
            tcp.set_nodelay(true)?;
            Ok(TlsConnector::from(Arc::new(config)).connect(name, tcp).await?)
        })
        .await?;
        let certificate = stream.get_ref().1.peer_certificates().and_then(<[_]>::first);
        let key = certificate_key(certificate.ok_or(Error::Invalid("directory sent no certificate"))?)?;
        if let Ok(expected) = std::env::var("WIRE_DIRECTORY_KEY")
            && !expected.is_empty()
            && unb64_array::<32>(&expected)? != key
        {
            return Err(Error::DirectoryChanged);
        }
        data.pin_directory(host, port, &key)?;
        Ok(Connection { stream, key })
    }

    /// Sends one packet and waits for the answer. Only valid before the login is complete.
    async fn ask(&mut self, packet: &Value) -> Result<Value> {
        step(async {
            self.stream.write_all(&frame::encode_json(packet)?).await?;
            self.stream.flush().await?;
            let answer = read_packet(&mut self.stream).await?;
            match answer["type"].as_str() {
                Some("error") => Err(Error::Refused(answer["message"].as_str().unwrap_or("rejected").to_owned())),
                _ => Ok(answer),
            }
        })
        .await
    }
}

async fn step<T>(work: impl Future<Output = Result<T>>) -> Result<T> {
    timeout(STEP, work).await.unwrap_or(Err(Error::Timeout))
}

async fn read_packet(stream: &mut (impl AsyncReadExt + Unpin)) -> Result<Value> {
    let mut prefix = [0; 4];
    stream.read_exact(&mut prefix).await.map_err(closed)?;
    let (size, binary) = frame::parse_length(prefix)?;
    if binary {
        return Err(Error::Invalid("invalid packet size"));
    }
    let mut body = vec![0; size];
    stream.read_exact(&mut body).await.map_err(closed)?;
    Ok(serde_json::from_slice(&body)?)
}

fn closed(error: std::io::Error) -> Error {
    match error.kind() {
        std::io::ErrorKind::UnexpectedEof | std::io::ErrorKind::ConnectionReset => Error::Closed,
        _ => Error::Io(error),
    }
}

/// A completed login.
pub struct Directory {
    pub reader: DirectoryReader,
    pub writer: DirectoryWriter,
    /// Signs the identities the directory hands out.
    pub key: Key,
    pub turn: Option<Turn>,
    pub version: String,
}

pub struct DirectoryReader(ReadHalf<TlsStream<TcpStream>>);
pub struct DirectoryWriter(WriteHalf<TlsStream<TcpStream>>);

impl Directory {
    pub async fn login(data: &DataDir, host: &str, port: u16, me: &Identity) -> Result<Directory> {
        let mut connection = Connection::open(data, host, port).await?;
        let (public, sign_public) = (me.public(), me.sign_public());
        let hello = json!({"type": "hello", "version": PROTOCOL_VERSION, "name": me.name(),
                           "public": b64(&public), "sign_public": b64(&sign_public)});
        let challenge = connection.ask(&hello).await?;
        let field = |name: &str| unb64(challenge[name].as_str().unwrap_or_default());
        if challenge["type"] != "challenge" || field("server_sign_public")? != connection.key {
            return Err(Error::Invalid("directory TLS and signing identities do not match"));
        }
        let nonce = field("nonce")?;
        let proof = crypto::directory_proof_bytes(me.name(), &public, &sign_public, &nonce);
        crypto::verify(&connection.key, &proof, &field("server_signature")?)?;
        let signature = b64(&me.sign(&crypto::login_proof_bytes(me.name(), &nonce)));
        let ready = connection.ask(&json!({"type": "prove", "signature": signature})).await?;
        if ready["type"] != "ready" {
            return Err(Error::Invalid("directory rejected the login"));
        }
        let (reader, writer) = split(connection.stream);
        Ok(Directory {
            reader: DirectoryReader(reader),
            writer: DirectoryWriter(writer),
            key: connection.key,
            turn: Turn::deserialize(&ready["turn"]).ok().filter(Turn::is_valid),
            version: ready["version"].as_str().unwrap_or("unknown").to_owned(),
        })
    }

    /// Fetches and decrypts the account backup, proving the password without sending it.
    pub async fn restore(data: &DataDir, host: &str, port: u16, name: &str, password: &str) -> Result<Account> {
        let mut connection = Connection::open(data, host, port).await?;
        let challenge = connection.ask(&json!({"type": "identity_fetch", "name": name})).await?;
        let password = password.to_owned();
        let answer = tokio::task::spawn_blocking(move || Recovery::answer(&challenge, &password));
        let (recovery, proof) = answer.await.map_err(|_| Error::Invalid("password check failed"))??;
        let reply = connection.ask(&proof).await?;
        recovery.open(&reply["backup"], name)
    }
}

impl Turn {
    fn is_valid(&self) -> bool {
        (1..=4).contains(&self.urls.len())
            && self.urls.iter().all(|url| (url.starts_with("turn:") || url.starts_with("turns:")) && url.len() <= 300)
            && (1..=200).contains(&self.username.len())
            && (1..=300).contains(&self.credential.len())
    }
}

impl DirectoryReader {
    /// Not cancel safe: run it in its own task.
    pub async fn next(&mut self) -> Result<ServerPacket> {
        let packet = read_packet(&mut self.0).await?;
        // One malformed packet is no reason to lose presence and signalling.
        Ok(ServerPacket::deserialize(&packet).unwrap_or(ServerPacket::Other))
    }
}

impl DirectoryWriter {
    pub async fn send(&mut self, packet: &Value) -> Result<()> {
        self.0.write_all(&frame::encode_json(packet)?).await.map_err(closed)?;
        self.0.flush().await.map_err(closed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn server_packets_parse_and_unknown_ones_are_ignored() {
        let parse = |value: Value| ServerPacket::deserialize(&value).unwrap_or(ServerPacket::Other);
        assert!(matches!(parse(json!({"type": "waiting", "to": "Bob"})), ServerPacket::Waiting { to } if to == "Bob"));
        assert!(matches!(parse(json!({"type": "future", "x": 1})), ServerPacket::Other));
        assert!(matches!(parse(json!({"type": "waiting"})), ServerPacket::Other));
        assert!(matches!(parse(json!([1])), ServerPacket::Other));
        let request = json!({"type": "request", "from": "Bob", "name": "Bob", "public": "", "sign_public": "", "identity_signature": ""});
        assert!(matches!(parse(request), ServerPacket::Request(_)));
    }

    #[test]
    fn turn_settings_are_limited() {
        let turn = |url: &str| Turn { urls: vec![url.into()], username: "u".into(), credential: "c".into() };
        assert!(turn("turn:host:3478").is_valid());
        assert!(!turn("http://host").is_valid());
        assert!(!Turn { urls: vec![], ..turn("turn:x") }.is_valid());
    }
}
