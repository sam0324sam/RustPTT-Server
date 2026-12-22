//! A minimal RustPTT-like test client speaking the same protocol subset as the Android app.
#![allow(dead_code)]

use bytes::Bytes;
use prost::Message;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};
use rustptt_server::crypt::CryptState;
use rustptt_server::proto::{frame, mp, MsgType};
use rustptt_server::{voice, Config, RunningServer};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadHalf, WriteHalf};
use tokio::net::{TcpStream, UdpSocket};
use tokio_rustls::client::TlsStream;

pub const SU_PASSWORD: &str = "su-secret";
pub const WAIT: Duration = Duration::from_secs(3);

pub fn test_config(dir: &std::path::Path) -> Config {
    Config {
        bind: "127.0.0.1:0".parse().unwrap(),
        data_dir: dir.to_path_buf(),
        ota_dir: dir.join("ota"),
        superuser_password: Some(SU_PASSWORD.into()),
        denoise: false, // tests/denoise.rs turns it on
        ..Config::default()
    }
}

pub async fn start(cfg: Config) -> RunningServer {
    rustptt_server::start(cfg).await.expect("server starts")
}

#[derive(Debug)]
struct AnyServerCert;

impl ServerCertVerifier for AnyServerCert {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }
    fn verify_tls12_signature(&self, _: &[u8], _: &CertificateDer<'_>, _: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn verify_tls13_signature(&self, _: &[u8], _: &CertificateDer<'_>, _: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        #[allow(deprecated)]
        rustls::crypto::ring::default_provider().signature_verification_algorithms.supported_schemes()
    }
}

/// A client identity (self-signed certificate), like the app's PKCS#12 certificate.
#[derive(Clone)]
pub struct Identity {
    cert: CertificateDer<'static>,
    key: Vec<u8>,
}

impl Identity {
    pub fn new() -> Self {
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["client".into()]).unwrap().self_signed(&key).unwrap();
        Self { cert: cert.der().clone(), key: key.serialize_der() }
    }
}

pub struct TestClient {
    rd: ReadHalf<TlsStream<TcpStream>>,
    wr: WriteHalf<TlsStream<TcpStream>>,
    pub server_addr: SocketAddr,
    pub session: u32,
    pub permissions: u64,
    pub crypt: Option<CryptState>,
    pub udp: Option<UdpSocket>,
    /// Messages received during login (before ServerSync), in order.
    pub login: Vec<(MsgType, Bytes)>,
}

fn client_config(id: &Identity) -> rustls::ClientConfig {
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyServerCert))
        .with_client_auth_cert(vec![id.cert.clone()], PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(id.key.clone())))
        .unwrap()
}

pub async fn connect_tls(addr: SocketAddr, id: &Identity) -> TestClient {
    try_connect_tls(addr, id).await.expect("TLS connection")
}

/// Like `connect_tls`, but None when the server drops the connection before or during the
/// TLS handshake (or it does not finish within the wait time).
pub async fn try_connect_tls(addr: SocketAddr, id: &Identity) -> Option<TestClient> {
    try_connect_tls_with(addr, id, None).await
}

/// Like `connect_tls`, with a small TCP receive buffer: a client that stops reading stalls the
/// server's writer after a few KiB instead of after megabytes of kernel buffering.
pub async fn connect_tls_small_rcvbuf(addr: SocketAddr, id: &Identity) -> TestClient {
    try_connect_tls_with(addr, id, Some(4096)).await.expect("TLS connection")
}

async fn try_connect_tls_with(addr: SocketAddr, id: &Identity, rcvbuf: Option<u32>) -> Option<TestClient> {
    let connect = async {
        let tcp = match rcvbuf {
            None => TcpStream::connect(addr).await.ok()?,
            Some(size) => {
                let sock = if addr.is_ipv4() { tokio::net::TcpSocket::new_v4() } else { tokio::net::TcpSocket::new_v6() };
                let sock = sock.ok()?;
                sock.set_recv_buffer_size(size).ok()?;
                sock.connect(addr).await.ok()?
            }
        };
        tokio_rustls::TlsConnector::from(Arc::new(client_config(id)))
            .connect(ServerName::try_from("localhost").unwrap(), tcp)
            .await
            .ok()
    };
    let tls = tokio::time::timeout(WAIT, connect).await.ok().flatten()?;
    let (rd, wr) = tokio::io::split(tls);
    Some(TestClient { rd, wr, server_addr: addr, session: 0, permissions: 0, crypt: None, udp: None, login: vec![] })
}

impl TestClient {
    pub async fn send<M: Message>(&mut self, ty: MsgType, m: &M) {
        self.wr.write_all(&frame(ty, m)).await.unwrap();
        self.wr.flush().await.unwrap();
    }

    pub async fn send_raw(&mut self, ty: MsgType, body: &[u8]) {
        self.send_type(ty as u16, body).await;
    }

    /// A frame with any type id, also one the protocol does not have.
    pub async fn send_type(&mut self, ty: u16, body: &[u8]) {
        let mut buf = Vec::with_capacity(6 + body.len());
        buf.extend_from_slice(&ty.to_be_bytes());
        buf.extend_from_slice(&(body.len() as u32).to_be_bytes());
        buf.extend_from_slice(body);
        self.wr.write_all(&buf).await.unwrap();
        self.wr.flush().await.unwrap();
    }

    /// Next frame, or None on EOF/timeout.
    pub async fn recv(&mut self) -> Option<(MsgType, Bytes)> {
        let read = async {
            let mut hdr = [0u8; 6];
            self.rd.read_exact(&mut hdr).await.ok()?;
            let ty = u16::from_be_bytes([hdr[0], hdr[1]]);
            let len = u32::from_be_bytes([hdr[2], hdr[3], hdr[4], hdr[5]]) as usize;
            let mut body = vec![0u8; len];
            self.rd.read_exact(&mut body).await.ok()?;
            Some((MsgType::from_u16(ty)?, Bytes::from(body)))
        };
        tokio::time::timeout(WAIT, read).await.ok().flatten()
    }

    /// Reads until a frame of type `ty` arrives (skipping others).
    pub async fn expect(&mut self, ty: MsgType) -> Bytes {
        loop {
            match self.recv().await {
                Some((t, b)) if t == ty => return b,
                Some(_) => continue,
                None => panic!("expected {ty:?}, got EOF/timeout"),
            }
        }
    }

    pub async fn expect_msg<M: Message + Default>(&mut self, ty: MsgType) -> M {
        M::decode(self.expect(ty).await).unwrap()
    }

    /// True if the server closes the connection within the wait time.
    pub async fn expect_closed(&mut self) -> bool {
        loop {
            match self.recv().await {
                Some(_) => continue,
                None => return true,
            }
        }
    }

    /// Asserts no frame of type `ty` arrives within `dur`.
    pub async fn expect_none(&mut self, ty: MsgType, dur: Duration) {
        let deadline = tokio::time::Instant::now() + dur;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            if left.is_zero() {
                return;
            }
            let mut hdr = [0u8; 6];
            match tokio::time::timeout(left, self.rd.read_exact(&mut hdr)).await {
                Err(_) => return,
                Ok(Err(_)) => return,
                Ok(Ok(_)) => {
                    let t = u16::from_be_bytes([hdr[0], hdr[1]]);
                    let len = u32::from_be_bytes([hdr[2], hdr[3], hdr[4], hdr[5]]) as usize;
                    let mut body = vec![0u8; len];
                    self.rd.read_exact(&mut body).await.unwrap();
                    assert_ne!(MsgType::from_u16(t), Some(ty), "unexpected {ty:?}");
                }
            }
        }
    }

    /// Version + Authenticate, then collects everything up to ServerSync.
    pub async fn login(&mut self, name: &str, password: &str) -> Result<(), mp::Reject> {
        self.login_as(name, password, 0).await
    }

    /// `login` declaring a RustPTT role (0 = stock client, 1 = radio, 2 = phone).
    pub async fn login_as(&mut self, name: &str, password: &str, role: u32) -> Result<(), mp::Reject> {
        self.send(MsgType::Version, &mp::Version { version_v1: Some(0x010205), release: Some("test".into()), ..Default::default() }).await;
        self.send(
            MsgType::Authenticate,
            &mp::Authenticate {
                username: Some(name.into()),
                password: Some(password.into()),
                opus: Some(true),
                rustptt_role: (role != 0).then_some(role),
                ..Default::default()
            },
        )
        .await;
        loop {
            let (ty, body) = self.recv().await.expect("login reply");
            match ty {
                MsgType::Reject => return Err(mp::Reject::decode(body).unwrap()),
                MsgType::CryptSetup => {
                    let m = mp::CryptSetup::decode(body.clone()).unwrap();
                    let arr = |v: Vec<u8>| -> [u8; 16] { v.try_into().unwrap() };
                    self.crypt = Some(CryptState::with_keys(arr(m.key.unwrap()), arr(m.client_nonce.unwrap()), arr(m.server_nonce.unwrap())));
                }
                MsgType::ServerSync => {
                    let m = mp::ServerSync::decode(body.clone()).unwrap();
                    self.session = m.session.unwrap();
                    self.permissions = m.permissions.unwrap_or(0);
                    self.login.push((ty, body));
                    return Ok(());
                }
                _ => {}
            }
            self.login.push((ty, body));
        }
    }

    pub async fn udp_socket(&mut self) -> &UdpSocket {
        if self.udp.is_none() {
            let s = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            s.connect(self.server_addr).await.unwrap();
            self.udp = Some(s);
        }
        self.udp.as_ref().unwrap()
    }

    pub async fn udp_send_plain(&mut self, plain: &[u8]) {
        let enc = self.crypt.as_mut().unwrap().encrypt(plain);
        self.udp_socket().await.send(&enc).await.unwrap();
    }

    /// Receives and decrypts one UDP packet within `wait`, of any type.
    pub async fn udp_recv_any(&mut self, wait: Duration) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; 2048];
        let n = tokio::time::timeout(wait, self.udp.as_ref()?.recv(&mut buf)).await.ok()?.ok()?;
        self.crypt.as_mut().unwrap().decrypt(&buf[..n]).ok()
    }

    /// Receives and decrypts one UDP packet that is not a floor message (those are skipped).
    pub async fn udp_recv(&mut self) -> Option<Vec<u8>> {
        self.udp_recv_within(WAIT).await
    }

    /// [`Self::udp_recv`] with its own time limit.
    pub async fn udp_recv_within(&mut self, wait: Duration) -> Option<Vec<u8>> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let p = self.udp_recv_any(left).await?;
            if p.first().map(|b| b >> 5) != Some(voice::TYPE_FLOOR) {
                return Some(p);
            }
        }
    }

    /// The next floor message over UDP (other datagrams are skipped).
    pub async fn udp_recv_floor(&mut self) -> Option<mp::RustpttFloor> {
        self.udp_recv_floor_within(WAIT).await
    }

    pub async fn udp_recv_floor_within(&mut self, wait: Duration) -> Option<mp::RustpttFloor> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let p = self.udp_recv_any(left).await?;
            if p.first() == Some(&(voice::TYPE_FLOOR << 5)) {
                return Some(mp::RustpttFloor::decode(&p[1..]).expect("a floor datagram decodes"));
            }
        }
    }

    /// Sends a floor message over UDP only (header `TYPE_FLOOR << 5`, then the protobuf).
    pub async fn udp_send_floor(&mut self, m: &mp::RustpttFloor) {
        let mut p = vec![voice::TYPE_FLOOR << 5];
        m.encode(&mut p).unwrap();
        self.udp_send_plain(&p).await;
    }

    /// Sends an encrypted UDP ping and waits for its echo (switches this client to UDP).
    pub async fn udp_ping(&mut self, ts: u64) -> bool {
        let mut p = vec![voice::TYPE_PING << 5];
        rustptt_server::varint::encode(ts, &mut p);
        self.udp_send_plain(&p).await;
        matches!(self.udp_recv().await, Some(r) if r == p)
    }

    pub async fn tunnel(&mut self, packet: &[u8]) {
        self.send_raw(MsgType::UdpTunnel, packet).await;
    }

    /// REQUEST the floor of the current channel and wait for GRANTED (only the floor holder's
    /// target-0 voice is relayed).
    pub async fn take_floor(&mut self) {
        use mp::rustptt_floor::Kind;
        // A new request_id per press: the server answers a repeated one without arbitrating.
        static NEXT_REQUEST: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(1);
        let id = NEXT_REQUEST.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let req = mp::RustpttFloor { kind: Some(Kind::Request as i32), request_id: Some(id), ..Default::default() };
        self.send(MsgType::RustpttFloor, &req).await;
        loop {
            let m: mp::RustpttFloor = self.expect_msg(MsgType::RustpttFloor).await;
            match m.kind() {
                Kind::Granted => return,
                Kind::Denied => panic!("floor denied: {m:?}"),
                _ => {}
            }
        }
    }

    pub async fn join(&mut self, channel: u32) {
        self.send(MsgType::UserState, &mp::UserState { channel_id: Some(channel), ..Default::default() }).await;
    }
}

/// Parses a relayed packet: (sender session, seq, opus payload, terminator).
pub fn parse_relayed(p: &[u8]) -> (u32, u64, Vec<u8>, bool) {
    assert_eq!(p[0] >> 5, voice::TYPE_OPUS);
    let (session, n) = rustptt_server::varint::decode(&p[1..]).unwrap();
    let mut client_form = vec![p[0]];
    client_form.extend_from_slice(&p[1 + n..]);
    let o = voice::parse_opus(&client_form).unwrap();
    (session as u32, o.seq, o.opus.to_vec(), o.terminator)
}
