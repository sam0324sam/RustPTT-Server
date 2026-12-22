//! Sockets and per-connection tasks.

use crate::config::Config;
use crate::guard::{ip_key, LogGate, PreAuthGuard};
use crate::loc_io::{self, LocDir};
use crate::proto::MAX_FRAME_LEN;
use crate::server::{
    Flow, Out, OutQueue, Server, FLOOR_TICK, LOG_GATE_EVERY, OUT_QUEUE, STATE_FLUSH_WAIT, STATUS_INTERVAL, VOICE_MAX_AGE,
};
use crate::state::Store;
use crate::tls;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// `"abort"` in release builds (Cargo.toml `panic = "abort"`): a panic anywhere ends the process
/// and systemd restarts it, instead of leaving a half-dead server. Logged at startup.
pub const PANIC_STRATEGY: &str = if cfg!(panic = "abort") { "abort" } else { "unwind" };

/// How often the UDP loop bumps `Server::udp_beat` for the watchdog.
pub const UDP_BEAT_EVERY: Duration = Duration::from_secs(5);
/// How long shutdown waits for latest.json to be written.
pub const LOC_FLUSH_WAIT: Duration = Duration::from_secs(3);
/// How long `main` waits for the server task after cancelling it: the location flush, then the
/// state flush, plus slack. Kept well inside the unit's `TimeoutStopSec` (20 s; a test checks it).
pub const SHUTDOWN_WAIT: Duration =
    LOC_FLUSH_WAIT.saturating_add(STATE_FLUSH_WAIT).saturating_add(Duration::from_secs(2));

pub struct RunningServer {
    pub addr: SocketAddr,
    pub server: Arc<Server>,
    pub shutdown: CancellationToken,
    pub join: JoinHandle<()>,
}

/// Binds TCP and UDP on the same port (port 0 picks a free one, for tests).
async fn bind(addr: SocketAddr) -> anyhow::Result<(TcpListener, UdpSocket)> {
    if addr.port() != 0 {
        return Ok((TcpListener::bind(addr).await?, UdpSocket::bind(addr).await?));
    }
    for _ in 0..20 {
        let tcp = TcpListener::bind(addr).await?;
        let local = tcp.local_addr()?;
        if let Ok(udp) = UdpSocket::bind(local).await {
            return Ok((tcp, udp));
        }
    }
    anyhow::bail!("could not bind TCP and UDP on the same port")
}

pub async fn start(cfg: Config) -> anyhow::Result<RunningServer> {
    let store = Store::new(&cfg.data_dir);
    let state = store.load_or_create()?;
    let acceptor = TlsAcceptor::from(tls::server_config(&state.certificate_pem, &state.key_pem)?);
    let (tcp, udp) = bind(cfg.bind).await?;
    let addr = tcp.local_addr()?;
    let udp = Arc::new(udp);
    // An operator-given directory must already carry the marker; our own default we create.
    let loc_dir = match &cfg.location_dir {
        Some(dir) => LocDir::Guarded(dir.clone()),
        None => LocDir::Owned(cfg.data_dir.join("locations")),
    };
    #[allow(unused_mut)]
    let mut server = Server::new(cfg, state, store, udp.clone(), loc_dir)?;
    if server.cfg.denoise {
        #[cfg(feature = "denoise")]
        {
            let (dcfg, workers, out) =
                (rustptt_denoise::DenoiseConfig::from_env(), server.cfg.denoise_workers, server.voice_out.clone());
            match tokio::task::spawn_blocking(move || crate::denoise::DenoisePool::start(dcfg, workers, out)).await? {
                Ok(pool) => server.denoise = Some(pool),
                Err(e) => warn!("denoise disabled, relaying voice unprocessed: {e}"),
            }
        }
        #[cfg(not(feature = "denoise"))]
        info!("built without the denoise feature: relaying voice unprocessed");
    }
    {
        let dir = server.cfg.data_dir.clone();
        let total = tokio::task::spawn_blocking(move || crate::logs::scan_total(&dir)).await?;
        server.log_total.store(total, std::sync::atomic::Ordering::Release);
    }
    let server = Arc::new(server);
    let shutdown = CancellationToken::new();
    info!(
        %addr,
        timeout_s = server.cfg.timeout.as_secs(),
        channels = server.world.lock().unwrap().channels.len(),
        panic = %PANIC_STRATEGY,
        "RustPTT-Server {} listening",
        env!("CARGO_PKG_VERSION")
    );

    let join = tokio::spawn({
        let server = server.clone();
        let shutdown = shutdown.clone();
        async move {
            let udp_task = tokio::spawn(udp_loop(server.clone(), udp, shutdown.clone()));
            let sweep_task = tokio::spawn(sweep_loop(server.clone(), shutdown.clone()));
            let mut refused_log = LogGate::default();
            loop {
                tokio::select! {
                    _ = shutdown.cancelled() => break,
                    accepted = tcp.accept() => match accepted {
                        Ok((stream, peer)) => {
                            // Too many unauthenticated connections from this address: drop it
                            // before the TLS handshake costs anything.
                            let Some(preauth) = server.preauth.try_acquire(ip_key(peer.ip())) else {
                                drop(stream);
                                if let Some(suppressed) = refused_log.allow(Instant::now(), LOG_GATE_EVERY) {
                                    warn!(
                                        %peer,
                                        limit = server.cfg.max_preauth_per_ip,
                                        suppressed,
                                        "too many unauthenticated connections from this address; refusing"
                                    );
                                }
                                continue;
                            };
                            let _ = stream.set_nodelay(true);
                            tokio::spawn(connection(server.clone(), acceptor.clone(), stream, peer, preauth, shutdown.clone()));
                        }
                        Err(e) => {
                            warn!("accept failed: {e}");
                            tokio::time::sleep(Duration::from_millis(100)).await;
                        }
                    }
                }
            }
            udp_task.abort();
            sweep_task.abort();
            let _ = udp_task.await;
            let _ = sweep_task.await;
            // Write latest.json before `join` completes; the wait blocks, so keep it off the
            // async workers.
            let srv = server.clone();
            let flushed = tokio::task::spawn_blocking(move || srv.loc_writer.flush_blocking(LOC_FLUSH_WAIT)).await;
            if !matches!(flushed, Ok(true)) && server.loc_writer.is_disk_mode() {
                warn!("locations: latest.json not written at shutdown");
            }
            server.flush_state().await;
        }
    });
    Ok(RunningServer { addr, server, shutdown, join })
}

async fn udp_loop(server: Arc<Server>, udp: Arc<UdpSocket>, shutdown: CancellationToken) {
    let mut buf = vec![0u8; 2048];
    // First tick fires at once. A loop stuck in `handle_udp` stops beating; the watchdog sees it.
    let mut beat = tokio::time::interval(UDP_BEAT_EVERY);
    beat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = beat.tick() => {
                server.udp_beat.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            r = udp.recv_from(&mut buf) => match r {
                Ok((n, from)) => server.handle_udp(&buf[..n], from),
                // ICMP port-unreachable surfaces as ConnectionReset on some platforms.
                Err(e) => debug!("udp recv: {e}"),
            }
        }
    }
}

async fn sweep_loop(server: Arc<Server>, shutdown: CancellationToken) {
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    // First tick fires at once: prune at startup, then hourly.
    let mut prune = tokio::time::interval(Duration::from_secs(3600));
    let mut floor_tick = tokio::time::interval(FLOOR_TICK);
    floor_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut ticks = 0u64;
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => return,
            _ = floor_tick.tick() => server.floor_tick(),
            _ = tick.tick() => {
                server.sweep_timeouts();
                server.location_tick(loc_io::now_ms());
                server.ota_tick(ticks);
                server.log_tick(loc_io::now_ms());
                if ticks > 0 && ticks.is_multiple_of(STATUS_INTERVAL.as_secs()) {
                    for line in server.status_lines() {
                        info!("{line}");
                    }
                }
                ticks += 1;
            }
            _ = prune.tick() => {
                server.loc_writer.prune(loc_io::now_ms());
                server.log_prune(loc_io::now_ms());
            }
        }
    }
}

async fn connection(
    server: Arc<Server>,
    acceptor: TlsAcceptor,
    stream: TcpStream,
    peer: SocketAddr,
    preauth: PreAuthGuard,
    shutdown: CancellationToken,
) {
    let tls = match tokio::time::timeout(server.cfg.handshake_timeout, acceptor.accept(stream)).await {
        Ok(Ok(s)) => s,
        Ok(Err(e)) => {
            debug!(%peer, "TLS handshake failed: {e}");
            return;
        }
        Err(_) => {
            debug!(%peer, "TLS handshake timeout");
            return;
        }
    };
    let cert_hash = tls
        .get_ref()
        .1
        .peer_certificates()
        .and_then(|c| c.first())
        .map(|c| tls::cert_hash(c.as_ref()))
        .unwrap_or_default();

    let (tx, rx) = mpsc::channel::<Out>(OUT_QUEUE);
    let client = server.register(peer, cert_hash, tx, Some(preauth));
    let (mut rd, wr) = tokio::io::split(tls);
    let writer = spawn_writer(wr, rx, client.queue());

    client.send(Server::version_frame());

    let reason: &'static str = loop {
        let mut hdr = [0u8; 6];
        let read = async {
            rd.read_exact(&mut hdr).await?;
            let ty = u16::from_be_bytes([hdr[0], hdr[1]]);
            let len = u32::from_be_bytes([hdr[2], hdr[3], hdr[4], hdr[5]]) as usize;
            if len > MAX_FRAME_LEN {
                return Err(std::io::Error::new(std::io::ErrorKind::InvalidData, "frame too large"));
            }
            let mut body = vec![0u8; len];
            rd.read_exact(&mut body).await?;
            Ok::<_, std::io::Error>((ty, body))
        };
        tokio::select! {
            _ = client.cancel.cancelled() => break "disconnected by server",
            _ = shutdown.cancelled() => break "server shutting down",
            r = read => match r {
                Ok((ty, body)) => match server.handle(&client, ty, &body) {
                    Flow::Continue => {}
                    Flow::Close(why) => break why,
                    // Awaited here, so a kick, timeout or shutdown still ends the connection
                    // while it waits for the SuperUser password check.
                    Flow::Authenticate(m) => {
                        let flow = tokio::select! {
                            _ = client.cancel.cancelled() => break "disconnected by server",
                            _ = shutdown.cancelled() => break "server shutting down",
                            flow = server.authenticate(&client, *m) => flow,
                        };
                        if let Flow::Close(why) = flow {
                            break why;
                        }
                    }
                },
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break "closed by client",
                Err(_) => break "connection error",
            }
        }
    };

    server.unregister(&client, reason);
    client.release_preauth();
    client.close();
    if !finish_writer(writer, WRITER_GRACE).await {
        debug!(session = client.session, "writer did not finish in time; aborted");
    }
}

/// How long a closing connection's writer may take to flush before it is aborted.
pub(crate) const WRITER_GRACE: Duration = Duration::from_secs(2);

/// Writes a connection's queued frames to `wr` until `Out::Close` or a write error.
pub(crate) fn spawn_writer<W: AsyncWrite + Unpin + Send + 'static>(
    mut wr: W,
    mut rx: mpsc::Receiver<Out>,
    queue: Arc<OutQueue>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Some(out) = rx.recv().await {
            queue.dequeued(&out);
            let (f, permit) = match out {
                // Voice that waited this long is no use to the listener: skip it rather than
                // delay everything behind it.
                Out::Voice(_, queued_at) if queued_at.elapsed() > VOICE_MAX_AGE => {
                    queue.count_voice_drop();
                    (None, None)
                }
                Out::Frame(f) | Out::Voice(f, _) => (Some(f), None),
                Out::Bulk(f, permit) => (Some(f), Some(permit)),
                Out::Close => break,
            };
            if let Some(f) = f {
                let written = wr.write_all(&f).await;
                // A bulk frame's permit is released once it is written, which lets the next one in.
                drop(permit);
                if written.is_err() {
                    break;
                }
            }
            // Flush once the queue is drained, so bursts become one TLS write.
            if rx.is_empty() && wr.flush().await.is_err() {
                break;
            }
        }
        let _ = wr.flush().await;
        let _ = wr.shutdown().await;
    })
}

/// Waits up to `grace` for a closing connection's writer. True if it ended by itself, false
/// if it was aborted (the peer stopped reading).
pub(crate) async fn finish_writer(mut writer: JoinHandle<()>, grace: Duration) -> bool {
    if tokio::time::timeout(grace, &mut writer).await.is_ok() {
        return true;
    }
    writer.abort();
    // Wait for the abort, so the writer's half of the stream is dropped before we return.
    let _ = writer.await;
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::Client;
    use bytes::Bytes;

    /// A `Key=<seconds>` setting of the shipped systemd unit.
    fn unit_secs(key: &str) -> Duration {
        let unit = include_str!("../deploy/vps/rustptt-server.service");
        let value = unit
            .lines()
            .find_map(|l| l.trim().strip_prefix(key)?.strip_prefix('='))
            .unwrap_or_else(|| panic!("{key}= missing from rustptt-server.service"));
        Duration::from_secs(value.trim().parse().unwrap_or_else(|_| panic!("{key}={value} is not whole seconds")))
    }

    #[test]
    fn shutdown_wait_covers_both_flushes_and_fits_the_stop_timeout() {
        // main waits this long for the server task, which flushes locations, then state.
        assert!(SHUTDOWN_WAIT >= LOC_FLUSH_WAIT + STATE_FLUSH_WAIT + Duration::from_secs(1));
        // Then the runtime drops and the process exits: leave systemd's stop timeout some room.
        assert!(SHUTDOWN_WAIT + Duration::from_secs(5) <= unit_secs("TimeoutStopSec"));
    }

    #[test]
    fn unit_watchdog_leaves_room_for_two_udp_beats() {
        // Each check needs a new UDP beat; two beats per ping period keep a healthy server passing.
        let usec = unit_secs("WatchdogSec").as_micros().to_string();
        let every = crate::sdnotify::interval_from(Some(&usec), None, 1).unwrap();
        assert!(every >= 2 * UDP_BEAT_EVERY, "ping every {every:?}, UDP beat every {UDP_BEAT_EVERY:?}");
    }

    #[test]
    fn panic_strategy_names_the_build() {
        // cargo always builds tests with unwind; the release binary aborts (checked by the VPS sim).
        assert_eq!(PANIC_STRATEGY, "unwind");
    }

    #[tokio::test]
    async fn writer_is_aborted_after_grace_when_peer_stops_reading() {
        let (ours, mut peer) = tokio::io::duplex(1024);
        let (tx, rx) = mpsc::channel(OUT_QUEUE);
        let c = Client::new(1, "127.0.0.1:1".parse().unwrap(), String::new(), tx, Instant::now());
        let writer = spawn_writer(ours, rx, c.queue());
        c.send(Bytes::from(vec![0u8; 64 * 1024]));
        c.close();
        assert!(!finish_writer(writer, Duration::from_millis(200)).await, "a stuck writer must be aborted");
        // The aborted writer dropped its end: the peer sees what fit in the pipe, then EOF.
        let mut rest = Vec::new();
        let n = tokio::time::timeout(Duration::from_secs(2), peer.read_to_end(&mut rest)).await.unwrap().unwrap();
        assert!(n <= 1024);
    }

    #[tokio::test]
    async fn writer_skips_voice_older_than_one_second() {
        let (ours, mut peer) = tokio::io::duplex(1024);
        let (tx, rx) = mpsc::channel(OUT_QUEUE);
        let c = Client::new(1, "127.0.0.1:1".parse().unwrap(), String::new(), tx.clone(), Instant::now());
        let q = c.queue();
        let voice = Bytes::from_static(b"stale voice");
        // Reserved as `send_voice` would, but enqueued two seconds ago.
        assert!(q.reserve_voice(voice.len()));
        let queued_at = Instant::now().checked_sub(Duration::from_secs(2)).unwrap();
        tx.send(Out::Voice(voice, queued_at)).await.unwrap();
        let writer = spawn_writer(ours, rx, q.clone());
        c.send(Bytes::from_static(b"ctrl"));
        c.close();
        assert!(finish_writer(writer, Duration::from_secs(2)).await);
        let mut rest = Vec::new();
        peer.read_to_end(&mut rest).await.unwrap();
        assert_eq!(rest, b"ctrl");
        assert_eq!(q.voice_dropped(), 1);
        // The stale frame's budget was released: a full budget fits again.
        for _ in 0..crate::server::VOICE_QUEUE_MAX_FRAMES {
            assert!(q.reserve_voice(1));
        }
    }

    #[tokio::test]
    async fn writer_writes_fresh_voice() {
        let (ours, mut peer) = tokio::io::duplex(1024);
        let (tx, rx) = mpsc::channel(OUT_QUEUE);
        let c = Client::new(1, "127.0.0.1:1".parse().unwrap(), String::new(), tx, Instant::now());
        let writer = spawn_writer(ours, rx, c.queue());
        assert!(c.send_voice(Bytes::from_static(b"fresh")));
        c.close();
        assert!(finish_writer(writer, Duration::from_secs(2)).await);
        let mut rest = Vec::new();
        peer.read_to_end(&mut rest).await.unwrap();
        assert_eq!(rest, b"fresh");
        assert_eq!(c.queue().voice_dropped(), 0);
    }

    #[tokio::test]
    async fn writer_that_finishes_is_not_aborted() {
        let (ours, mut peer) = tokio::io::duplex(1024);
        let (tx, rx) = mpsc::channel(OUT_QUEUE);
        let c = Client::new(1, "127.0.0.1:1".parse().unwrap(), String::new(), tx, Instant::now());
        let writer = spawn_writer(ours, rx, c.queue());
        c.send(Bytes::from_static(b"bye"));
        c.close();
        assert!(finish_writer(writer, Duration::from_secs(2)).await);
        let mut rest = Vec::new();
        peer.read_to_end(&mut rest).await.unwrap();
        assert_eq!(rest, b"bye");
    }
}
