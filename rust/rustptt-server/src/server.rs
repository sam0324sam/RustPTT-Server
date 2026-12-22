//! Shared server state and control-message handling.

use crate::config::Config;
use crate::crypt::{CryptState, DecryptError};
use crate::floor::{Action, Floors, Requested};
use crate::guard::{ip_key, AuthThrottle, LogGate, PreAuthGuard, PreAuthLimiter, AUTH_THROTTLE_MAX_IPS};
use crate::loc_io::{LocDir, LocWriter};
use crate::location::LocationStore;
use crate::logs::{self, RateLimiter};
use crate::ota::{self, OtaStore};
use crate::proto::{frame, mp, perm, MsgType};
use crate::state::{constant_time_eq, ChannelRecord, PasswordHash, State, Store};
use crate::voice;
use crate::voice_out::VoiceOut;
use bytes::Bytes;
use prost::Message;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, OwnedSemaphorePermit, Semaphore};
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

pub const SERVER_VERSION: u32 = crate::proto::version_v1(1, 2, 5);
pub const SUPERUSER_ID: u32 = 0;
pub const SUPERUSER_NAME: &str = "SuperUser";
const MAX_TEXT_LEN: usize = 5000;
const MAX_NAME_LEN: usize = 100;
/// Voice goes to a receiver over UDP only if a valid UDP datagram from that receiver arrived
/// this recently; otherwise over the TCP tunnel, which cannot silently lose a whole spurt.
pub const UDP_PROOF: Duration = Duration::from_secs(5);
/// How often the floor timeouts are checked.
pub const FLOOR_TICK: Duration = Duration::from_millis(100);
/// Sent to a session replaced by a newer login with the same name (shown on the kicked device).
const REPLACED_REASON: &str = "此名稱已在其他裝置登入";
/// Reject text (sent as `RejectType::None`) for logins from an address banned for failed
/// logins. The wait is the ban length rounded up to whole minutes, so the two never disagree.
pub fn banned_reason(ban: Duration) -> String {
    let minutes = ban.as_millis().div_ceil(60_000).max(1);
    format!("登入失敗次數過多，請 {minutes} 分鐘後再試")
}
/// Concurrent SuperUser password checks (PBKDF2 on the blocking pool).
pub(crate) const SU_VERIFY_PERMITS: usize = 1;
/// Rate-limited warnings log at most one line per this interval, with a suppressed count.
pub const LOG_GATE_EVERY: Duration = Duration::from_secs(60);
/// How often the server logs its `status:` lines (a multiple of the one-second sweep tick).
pub const STATUS_INTERVAL: Duration = Duration::from_secs(300);
/// How long shutdown waits for queued state writes (see `net::SHUTDOWN_WAIT`).
pub const STATE_FLUSH_WAIT: Duration = Duration::from_secs(5);
/// At most one location `UPDATE` per member per this interval; more are merged and sent later.
const UPDATE_INTERVAL: Duration = Duration::from_secs(1);
/// Each `SNAPSHOT` batch encodes to at most this many bytes.
const SNAPSHOT_MAX_BYTES: usize = 256 * 1024;
/// Outgoing queue depth per client. Control messages that do not fit disconnect the client
/// (it is not reading); voice that does not fit, or is over the voice budget, is dropped.
pub const OUT_QUEUE: usize = 1024;
/// Control bytes (`Out::Frame`) that may wait in one client's queue. A client over this is not
/// reading and is disconnected. Bulk frames (OTA, map snapshots) and voice are not counted.
/// Location `UPDATE`s are control frames and can each carry up to a day's track (~70 KB) after
/// an outage, so a stalled phone would hit this only with ~30 radios replaying full days at once.
pub const OUT_QUEUE_MAX_BYTES: usize = 2 * 1024 * 1024;
/// `TextMessage`s naming more `session` or `channel_id` targets than this are ignored.
pub const MAX_TEXT_TARGETS: usize = 256;

/// Bulk frames (OTA data, map snapshots) that may sit in one client's queue at the same time.
pub const BULK_PERMITS: usize = 2;

/// TCP-tunnelled voice frames that may wait in one client's queue (about 500 ms of 20 ms Opus).
/// More are dropped, so a slow link never builds a backlog of stale voice.
pub const VOICE_QUEUE_MAX_FRAMES: usize = 25;
/// TCP-tunnelled voice bytes that may wait in one client's queue; whichever budget fills first
/// drops the frame.
pub const VOICE_QUEUE_MAX_BYTES: usize = 64 * 1024;
/// A queued voice frame older than this when the writer reaches it is skipped, not written.
pub const VOICE_MAX_AGE: Duration = Duration::from_secs(1);

pub enum Out {
    /// A control frame, counted toward `OUT_QUEUE_MAX_BYTES` until the writer takes it.
    Frame(Bytes),
    /// A voice frame over the TCP tunnel and the time it was queued. Counted toward the voice
    /// budget (`VOICE_QUEUE_MAX_FRAMES` / `VOICE_QUEUE_MAX_BYTES`) until the writer takes it,
    /// never toward the control cap; skipped by the writer once older than `VOICE_MAX_AGE`.
    Voice(Bytes, Instant),
    /// A bulk frame; the writer drops the permit once the frame is written.
    Bulk(Bytes, OwnedSemaphorePermit),
    Close,
}

/// Byte accounting for one client's outgoing queue, shared by the client handle and its writer.
#[derive(Default)]
pub struct OutQueue {
    ctrl: AtomicUsize,
    /// Queued voice: frame count in the high 32 bits, bytes in the low 32 bits, so one
    /// compare-and-swap checks both budgets.
    voice: AtomicU64,
    voice_dropped: AtomicU64,
    /// `voice_dropped` as of the last `voice_dropped_delta` call.
    voice_dropped_reported: AtomicU64,
}

impl OutQueue {
    /// Control bytes queued and not yet taken by the writer.
    pub fn ctrl_bytes(&self) -> usize {
        self.ctrl.load(Ordering::Acquire)
    }

    /// Voice frames dropped so far because the queue was full, the voice budget was used up, or
    /// the frame was too old when the writer reached it. Frames sent to an already-closed
    /// connection are not counted: nothing was lost that the connection could still have played.
    pub fn voice_dropped(&self) -> u64 {
        self.voice_dropped.load(Ordering::Relaxed)
    }

    /// Voice frames dropped since the previous call (the status line's per-user numbers).
    pub fn voice_dropped_delta(&self) -> u64 {
        let now = self.voice_dropped.load(Ordering::Relaxed);
        now.saturating_sub(self.voice_dropped_reported.swap(now, Ordering::Relaxed))
    }

    /// The writer calls this for every item it receives, before writing it.
    pub(crate) fn dequeued(&self, out: &Out) {
        match out {
            Out::Frame(f) => self.release(f.len()),
            Out::Voice(f, _) => self.release_voice(f.len()),
            Out::Bulk(..) | Out::Close => {}
        }
    }

    /// Reserves one frame of `len` bytes against the voice budget; false if either budget
    /// would be exceeded.
    pub(crate) fn reserve_voice(&self, len: usize) -> bool {
        let len = len as u64;
        let mut cur = self.voice.load(Ordering::Acquire);
        loop {
            let (frames, bytes) = (cur >> 32, cur & u64::from(u32::MAX));
            if frames + 1 > VOICE_QUEUE_MAX_FRAMES as u64 || bytes + len > VOICE_QUEUE_MAX_BYTES as u64 {
                return false;
            }
            let next = ((frames + 1) << 32) | (bytes + len);
            match self.voice.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return true,
                Err(actual) => cur = actual,
            }
        }
    }

    fn release_voice(&self, len: usize) {
        let len = len as u64;
        let mut cur = self.voice.load(Ordering::Acquire);
        loop {
            let (frames, bytes) = (cur >> 32, cur & u64::from(u32::MAX));
            debug_assert!(frames >= 1 && bytes >= len, "voice released ({len} B) exceeds that queued ({frames}, {bytes} B)");
            // Saturating, like the control count.
            let next = (frames.saturating_sub(1) << 32) | bytes.saturating_sub(len);
            match self.voice.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return,
                Err(actual) => cur = actual,
            }
        }
    }

    pub(crate) fn count_voice_drop(&self) {
        self.voice_dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// Adds `len` control bytes; returns the new total.
    fn reserve(&self, len: usize) -> usize {
        self.ctrl.fetch_add(len, Ordering::AcqRel) + len
    }

    fn release(&self, len: usize) {
        // Saturating, so an accounting slip can never wrap into a huge backlog.
        let mut cur = self.ctrl.load(Ordering::Acquire);
        debug_assert!(cur >= len, "control bytes released ({len}) exceed those queued ({cur})");
        while let Err(actual) =
            self.ctrl.compare_exchange_weak(cur, cur.saturating_sub(len), Ordering::AcqRel, Ordering::Acquire)
        {
            cur = actual;
        }
    }
}

/// Connection-level handle shared between the connection task, the UDP loop and the router.
pub struct Client {
    pub session: u32,
    pub peer: SocketAddr,
    pub cert_hash: String,
    tx: mpsc::Sender<Out>,
    bulk: Arc<Semaphore>,
    pub cancel: CancellationToken,
    /// The running OTA download, if any (one per connection).
    ota_task: Mutex<Option<tokio::task::AbortHandle>>,
    pub crypt: Mutex<CryptState>,
    pub udp_addr: Mutex<Option<SocketAddr>>,
    /// The client uses UDP (true) or tunnels its voice over TCP (false).
    pub udp_active: AtomicBool,
    pub connected_at: Instant,
    /// Last valid UDP datagram from this client, in ms since `connected_at` (`u64::MAX`: never).
    last_udp_rx_ms: AtomicU64,
    last_activity_ms: AtomicU64,
    /// This connection's per-IP pre-auth slot, held until it authenticates or becomes a probe.
    preauth: Mutex<Option<PreAuthGuard>>,
    queue: Arc<OutQueue>,
    /// The task sending the latest map snapshot, if any (one per connection).
    snapshot_task: Mutex<Option<tokio::task::AbortHandle>>,
    /// Times the voice path flipped between UDP and the TCP tunnel.
    path_switches: AtomicU64,
    /// Crypt resyncs, whether the server asked or the client sent its nonce.
    resyncs: AtomicU64,
    path_gate: Mutex<LogGate>,
    resync_gate: Mutex<LogGate>,
}

impl Client {
    pub fn new(session: u32, peer: SocketAddr, cert_hash: String, tx: mpsc::Sender<Out>, epoch: Instant) -> Self {
        let now = Instant::now();
        Self {
            session,
            peer,
            cert_hash,
            tx,
            bulk: Arc::new(Semaphore::new(BULK_PERMITS)),
            cancel: CancellationToken::new(),
            ota_task: Mutex::new(None),
            crypt: Mutex::new(CryptState::new_random()),
            udp_addr: Mutex::new(None),
            udp_active: AtomicBool::new(false),
            connected_at: now,
            last_udp_rx_ms: AtomicU64::new(u64::MAX),
            last_activity_ms: AtomicU64::new(now.duration_since(epoch).as_millis() as u64),
            preauth: Mutex::new(None),
            queue: Arc::new(OutQueue::default()),
            snapshot_task: Mutex::new(None),
            path_switches: AtomicU64::new(0),
            resyncs: AtomicU64::new(0),
            path_gate: Mutex::new(LogGate::default()),
            resync_gate: Mutex::new(LogGate::default()),
        }
    }

    /// Chooses the voice path (UDP when `on`, else the TCP tunnel). True if that changed it; a
    /// change is counted and logged (at most one line per `LOG_GATE_EVERY`).
    pub fn set_udp_active(&self, on: bool) -> bool {
        if self.udp_active.swap(on, Ordering::Relaxed) == on {
            return false;
        }
        self.path_switches.fetch_add(1, Ordering::Relaxed);
        let allowed =
            self.path_gate.lock().unwrap_or_else(PoisonError::into_inner).allow(Instant::now(), LOG_GATE_EVERY);
        if let Some(suppressed) = allowed {
            let path = if on { "udp" } else { "tcp" };
            info!(session = self.session, peer = %self.peer, path, suppressed, "voice path switched");
        }
        true
    }

    /// A valid UDP datagram from this client just arrived: proof that its UDP works.
    pub fn note_udp_rx(&self) {
        self.last_udp_rx_ms.store(self.connected_at.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    /// True if a valid UDP datagram from this client arrived within [`UDP_PROOF`].
    pub fn udp_proven(&self) -> bool {
        let last = self.last_udp_rx_ms.load(Ordering::Relaxed);
        last != u64::MAX
            && (self.connected_at.elapsed().as_millis() as u64).saturating_sub(last) <= UDP_PROOF.as_millis() as u64
    }

    /// Where to send this client's voice over UDP: its UDP address, if it uses UDP and its UDP
    /// is proven; `None` means the TCP tunnel.
    pub fn udp_target(&self) -> Option<SocketAddr> {
        if !self.udp_active.load(Ordering::Relaxed) || !self.udp_proven() {
            return None;
        }
        *self.udp_addr.lock().unwrap()
    }

    /// Counts a crypt resync (`by_server`: the server asked the client to resync).
    pub fn note_resync(&self, by_server: bool) {
        self.resyncs.fetch_add(1, Ordering::Relaxed);
        let allowed =
            self.resync_gate.lock().unwrap_or_else(PoisonError::into_inner).allow(Instant::now(), LOG_GATE_EVERY);
        if let Some(suppressed) = allowed {
            let by = if by_server { "server" } else { "client" };
            info!(session = self.session, by, suppressed, "crypt resync");
        }
    }

    pub fn path_switches(&self) -> u64 {
        self.path_switches.load(Ordering::Relaxed)
    }

    pub fn resyncs(&self) -> u64 {
        self.resyncs.load(Ordering::Relaxed)
    }

    /// The byte accounting this client's writer must update (`OutQueue::dequeued`).
    pub fn queue(&self) -> Arc<OutQueue> {
        self.queue.clone()
    }

    /// Frees the per-IP pre-auth slot (the connection left `Pending`, or is closing).
    pub fn release_preauth(&self) {
        let guard = self.preauth.lock().unwrap_or_else(PoisonError::into_inner).take();
        drop(guard);
    }

    /// Queues a control frame. A client whose queue is full, or whose queued control frames
    /// would exceed `OUT_QUEUE_MAX_BYTES`, is not reading and is disconnected.
    pub fn send(&self, frame: Bytes) {
        let len = frame.len();
        // Counted before the send: the writer may take the frame (and subtract it) at once.
        let queued_bytes = self.queue.reserve(len);
        if queued_bytes > OUT_QUEUE_MAX_BYTES {
            self.queue.release(len);
            // Broadcasts may still reach it before it unregisters: warn once.
            if !self.cancel.is_cancelled() {
                warn!(session = self.session, queued_bytes, "outgoing control backlog over 2 MiB, disconnecting");
                self.cancel.cancel();
            }
            return;
        }
        if let Err(e) = self.tx.try_send(Out::Frame(frame)) {
            self.queue.release(len);
            if matches!(e, mpsc::error::TrySendError::Full(_)) && !self.cancel.is_cancelled() {
                warn!(session = self.session, "outgoing queue full, disconnecting");
                self.cancel.cancel();
            }
        }
    }

    /// Queues a bulk frame, waiting for room instead of disconnecting a slow client. At most
    /// `BULK_PERMITS` bulk frames are outstanding (queued or being written) per connection, so
    /// bulk data never builds a deep queue ahead of voice. Returns false once the connection is
    /// closed or cancelled.
    pub async fn send_wait(&self, frame: Bytes) -> bool {
        let Some(permit) = self.until_cancelled(self.bulk.clone().acquire_owned()).await else { return false };
        let Ok(permit) = permit else { return false };
        matches!(self.until_cancelled(self.tx.send(Out::Bulk(frame, permit))).await, Some(Ok(())))
    }

    async fn until_cancelled<F: std::future::Future>(&self, f: F) -> Option<F::Output> {
        tokio::select! {
            biased;
            _ = self.cancel.cancelled() => None,
            r = f => Some(r),
        }
    }

    /// Makes `handle` the connection's OTA download, aborting the previous one.
    pub fn set_ota_task(&self, handle: tokio::task::AbortHandle) {
        let old = self.ota_task.lock().unwrap_or_else(PoisonError::into_inner).replace(handle);
        if let Some(old) = old {
            old.abort();
        }
    }

    pub fn abort_ota(&self) {
        if let Some(old) = self.ota_task.lock().unwrap_or_else(PoisonError::into_inner).take() {
            old.abort();
        }
    }

    /// Makes `h` the connection's map snapshot sender, aborting the previous one.
    pub fn set_snapshot_task(&self, h: tokio::task::AbortHandle) {
        let old = self.snapshot_task.lock().unwrap_or_else(PoisonError::into_inner).replace(h);
        if let Some(old) = old {
            old.abort();
        }
    }

    pub fn abort_snapshot(&self) {
        if let Some(old) = self.snapshot_task.lock().unwrap_or_else(PoisonError::into_inner).take() {
            old.abort();
        }
    }

    /// Queues a voice frame over TCP. True if it was queued; false if it was dropped because
    /// the voice budget is used up, the queue is full or the connection is gone. Voice never
    /// disconnects a client.
    pub fn send_voice(&self, frame: Bytes) -> bool {
        let len = frame.len();
        // Reserved before the send: the writer may take the frame (and release it) at once.
        if self.queue.reserve_voice(len) {
            match self.tx.try_send(Out::Voice(frame, Instant::now())) {
                Ok(()) => return true,
                Err(e) => {
                    self.queue.release_voice(len);
                    // A closed connection is going away, not dropping voice.
                    if matches!(e, mpsc::error::TrySendError::Closed(_)) {
                        return false;
                    }
                }
            }
        }
        self.queue.count_voice_drop();
        false
    }

    pub fn close(&self) {
        let _ = self.tx.try_send(Out::Close);
    }

    pub fn touch(&self, epoch: Instant) {
        self.last_activity_ms.store(epoch.elapsed().as_millis() as u64, Ordering::Relaxed);
    }

    pub fn idle_ms(&self, epoch: Instant) -> u64 {
        (epoch.elapsed().as_millis() as u64).saturating_sub(self.last_activity_ms.load(Ordering::Relaxed))
    }
}

#[derive(Clone, Debug)]
pub struct UserInfo {
    pub name: String,
    pub user_id: Option<u32>,
    pub channel: u32,
    pub self_mute: bool,
    pub self_deaf: bool,
    /// Declared RustPTT role: 0 = stock client, 1 = radio, 2 = phone. Reporters are 1 and 2.
    pub role: u32,
    /// Phone subscribed to location updates (map screen open).
    pub subscribed: bool,
}

impl UserInfo {
    fn is_admin(&self) -> bool {
        self.user_id == Some(SUPERUSER_ID)
    }

    fn perms(&self) -> u32 {
        if self.is_admin() { perm::ADMIN } else { perm::USER }
    }
}

pub enum Phase {
    Pending,
    Probe,
    Authed(UserInfo),
}

pub struct Conn {
    pub client: Arc<Client>,
    pub phase: Phase,
}

#[derive(Clone, Debug)]
pub struct Channel {
    pub parent: Option<u32>,
    pub name: String,
    pub position: i32,
}

pub struct World {
    pub channels: BTreeMap<u32, Channel>,
    pub conns: HashMap<u32, Conn>,
    next_session: u32,
    state: State,
    /// Who holds the floor of each channel.
    pub floor: Floors,
    /// For the UDP copies of floor messages.
    voice_out: Arc<VoiceOut>,
}

impl World {
    fn authed(&self) -> impl Iterator<Item = (&Arc<Client>, &UserInfo)> {
        self.conns.values().filter_map(|c| match &c.phase {
            Phase::Authed(u) => Some((&c.client, u)),
            _ => None,
        })
    }

    fn user(&self, session: u32) -> Option<&UserInfo> {
        match &self.conns.get(&session)?.phase {
            Phase::Authed(u) => Some(u),
            _ => None,
        }
    }

    fn user_mut(&mut self, session: u32) -> Option<&mut UserInfo> {
        match &mut self.conns.get_mut(&session)?.phase {
            Phase::Authed(u) => Some(u),
            _ => None,
        }
    }

    fn broadcast(&self, frame: &Bytes) {
        for (c, _) in self.authed() {
            c.send(frame.clone());
        }
    }

    fn authed_client(&self, session: u32) -> Option<&Arc<Client>> {
        let conn = self.conns.get(&session)?;
        matches!(conn.phase, Phase::Authed(_)).then_some(&conn.client)
    }

    fn members(&self, channel: u32) -> impl Iterator<Item = &Arc<Client>> {
        self.authed().filter(move |(_, u)| u.channel == channel).map(|(c, _)| c)
    }

    /// Sends what the floor arbiter decided: on TCP, and a UDP copy to every recipient whose
    /// UDP is proven (the same rule as voice). TAKEN and IDLE, which every listener needs at
    /// once, get one more UDP copy 20 ms later.
    fn emit_floor(&self, actions: Vec<Action>) {
        use mp::rustptt_floor::Kind;
        for a in actions {
            match a {
                Action::Granted { to, channel, request_id, seq } => {
                    debug!(session = to, channel, request_id, seq, "floor granted");
                    if let Some(c) = self.authed_client(to) {
                        self.send_floor(c, &FloorMsg::new(Kind::Granted, channel, Some(to), request_id, None, seq), false);
                    }
                }
                Action::Denied { to, channel, request_id, holder, reason, seq } => {
                    debug!(session = to, channel, holder, reason, "floor denied");
                    if let Some(c) = self.authed_client(to) {
                        let m = FloorMsg::new(Kind::Denied, channel, holder, request_id, Some(reason), seq);
                        self.send_floor(c, &m, false);
                    }
                }
                Action::Taken { channel, holder, seq } => {
                    let m = FloorMsg::new(Kind::Taken, channel, Some(holder), None, None, seq);
                    for c in self.members(channel).filter(|c| c.session != holder) {
                        self.send_floor(c, &m, true);
                    }
                }
                Action::Idle { channel, holder, seq } => {
                    let m = FloorMsg::new(Kind::Idle, channel, Some(holder), None, None, seq);
                    for c in self.members(channel) {
                        self.send_floor(c, &m, true);
                    }
                }
                Action::Revoked { to, channel, reason, seq } => {
                    info!(session = to, channel, reason, "floor revoked");
                    if let Some(c) = self.authed_client(to) {
                        self.send_floor(c, &FloorMsg::new(Kind::Revoked, channel, Some(to), None, Some(reason), seq), false);
                    }
                }
            }
        }
    }

    /// One floor message to one client: TCP, plus UDP when its UDP is proven.
    fn send_floor(&self, to: &Arc<Client>, m: &FloorMsg, resend: bool) {
        to.send(m.tcp.clone());
        let resends: &[Duration] = if resend { &FLOOR_UDP_RESENDS } else { &[] };
        self.voice_out.send_datagram(to, &m.udp, resends);
    }

    /// The answer to a repeated REQUEST, again, on the path the repeat came by only.
    fn resend_answer(&self, to: &Arc<Client>, a: Action, via_udp: bool) {
        use mp::rustptt_floor::Kind;
        let m = match a {
            Action::Granted { channel, request_id, seq, .. } => {
                FloorMsg::new(Kind::Granted, channel, Some(to.session), request_id, None, seq)
            }
            Action::Denied { channel, request_id, holder, reason, seq, .. } => {
                FloorMsg::new(Kind::Denied, channel, holder, request_id, Some(reason), seq)
            }
            _ => return,
        };
        debug!(session = to.session, via_udp, "floor answer repeated");
        if via_udp {
            self.voice_out.send_datagram(to, &m.udp, &[]);
        } else {
            to.send(m.tcp);
        }
    }

    /// `session` (still connected) moved out of channel `old`: release the floor it held there,
    /// then tell it the floor state of its new channel.
    fn floor_moved(&mut self, old: u32, session: u32) {
        let actions = self.floor.leave(old, session, true, Instant::now());
        self.emit_floor(actions);
        if let Some(c) = self.authed_client(session).cloned() {
            self.send_floor_snapshot(&c);
        }
    }

    /// The floor state of `client`'s channel: TAKEN with the holder, or IDLE.
    fn send_floor_snapshot(&self, client: &Client) {
        use mp::rustptt_floor::Kind;
        let Some(u) = self.user(client.session) else { return };
        let seq = self.floor.seq(u.channel);
        let f = match self.floor.holder(u.channel) {
            Some(h) => FloorMsg::new(Kind::Taken, u.channel, Some(h), None, None, seq),
            None => FloorMsg::new(Kind::Idle, u.channel, None, None, None, seq),
        };
        client.send(f.tcp);
    }

    /// Channels in tree order (parents before children).
    fn channels_tree_order(&self) -> Vec<u32> {
        let mut out = vec![0];
        let mut i = 0;
        while i < out.len() {
            let parent = out[i];
            let mut kids: Vec<(i32, &str, u32)> = self
                .channels
                .iter()
                .filter(|(_, c)| c.parent == Some(parent))
                .map(|(id, c)| (c.position, c.name.as_str(), *id))
                .collect();
            kids.sort();
            out.extend(kids.into_iter().map(|(_, _, id)| id));
            i += 1;
        }
        out
    }

    fn subtree(&self, root: u32) -> Vec<u32> {
        let mut out = vec![root];
        let mut i = 0;
        while i < out.len() {
            let p = out[i];
            out.extend(self.channels.iter().filter(|(_, c)| c.parent == Some(p)).map(|(id, _)| *id));
            i += 1;
        }
        out
    }
}

fn channel_state(id: u32, c: &Channel) -> mp::ChannelState {
    mp::ChannelState {
        channel_id: Some(id),
        parent: c.parent,
        name: Some(c.name.clone()),
        position: Some(c.position),
        ..Default::default()
    }
}

fn user_state(client: &Client, u: &UserInfo) -> mp::UserState {
    mp::UserState {
        session: Some(client.session),
        name: Some(u.name.clone()),
        user_id: u.user_id,
        channel_id: Some(u.channel),
        self_mute: u.self_mute.then_some(true),
        self_deaf: u.self_deaf.then_some(true),
        hash: (!client.cert_hash.is_empty()).then(|| client.cert_hash.clone()),
        ..Default::default()
    }
}

/// One RustpttFloor, encoded once for both paths: the TCP frame (type 103) and the plaintext UDP
/// datagram (header `TYPE_FLOOR << 5`, then the same protobuf bytes).
pub(crate) struct FloorMsg {
    pub tcp: Bytes,
    pub udp: Vec<u8>,
}

impl FloorMsg {
    pub(crate) fn new(
        kind: mp::rustptt_floor::Kind,
        channel: u32,
        session: Option<u32>,
        request_id: Option<u32>,
        reason: Option<&str>,
        seq: u32,
    ) -> Self {
        let m = mp::RustpttFloor {
            kind: Some(kind as i32),
            request_id,
            session,
            channel_id: Some(channel),
            reason: reason.map(Into::into),
            seq: Some(seq),
        };
        let mut udp = Vec::with_capacity(1 + m.encoded_len());
        udp.push(voice::TYPE_FLOOR << 5);
        m.encode(&mut udp).expect("a Vec grows");
        Self { tcp: frame(MsgType::RustpttFloor, &m), udp }
    }
}

/// When the UDP copy of a TAKEN or IDLE is sent once more (after the first).
pub const FLOOR_UDP_RESENDS: [Duration; 1] = [Duration::from_millis(20)];

fn reject(kind: mp::reject::RejectType, reason: &str) -> Bytes {
    frame(MsgType::Reject, &mp::Reject { r#type: Some(kind as i32), reason: Some(reason.into()) })
}

fn deny(permission: u32, channel: u32, session: u32) -> Bytes {
    frame(
        MsgType::PermissionDenied,
        &mp::PermissionDenied {
            permission: Some(permission),
            channel_id: Some(channel),
            session: Some(session),
            r#type: Some(mp::permission_denied::DenyType::Permission as i32),
            ..Default::default()
        },
    )
}

fn deny_kind(kind: mp::permission_denied::DenyType, reason: &str) -> Bytes {
    frame(
        MsgType::PermissionDenied,
        &mp::PermissionDenied { r#type: Some(kind as i32), reason: Some(reason.into()), ..Default::default() },
    )
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.chars().count() <= MAX_NAME_LEN && !name.chars().any(char::is_control)
}

/// Result of handling one control message.
pub enum Flow {
    Continue,
    /// Close the connection (after flushing anything already queued).
    Close(&'static str),
    /// A pending connection sent `Authenticate`: the connection task awaits
    /// `Server::authenticate` (which may wait for the SuperUser password check).
    Authenticate(Box<mp::Authenticate>),
}

/// Server-side denoise activity since the previous `take_counts` (all zero when denoise is off).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct DenoiseCounts {
    /// Packets denoised and forwarded.
    pub processed: u64,
    /// Of `processed`, those the CPU-debt bypass handled without the model.
    pub bypassed: u64,
    /// Packets relayed unchanged because they could not be decoded or encoded.
    pub passthrough: u64,
    /// Packets dropped because a shard queue was overloaded.
    pub overload_dropped: u64,
}

/// Counters of disconnected clients and what the last `status:` line already reported, so the
/// line's numbers are deltas that survive clients leaving.
#[derive(Default)]
struct StatusTotals {
    retired_voice_dropped: u64,
    retired_resyncs: u64,
    retired_path_switches: u64,
    reported_resyncs: u64,
    reported_path_switches: u64,
}

pub struct Server {
    pub cfg: Config,
    pub epoch: Instant,
    pub world: Arc<Mutex<World>>,
    store: Arc<Store>,
    /// Generation of the last state snapshot taken (bumped under `world`, so it follows the order of changes).
    state_gen: AtomicU64,
    /// State writes queued or running on the blocking pool (waited on at shutdown).
    state_writes: Arc<AtomicUsize>,
    pub udp: Arc<UdpSocket>,
    /// Voice delivery (UDP or tunnel) and the terminator resend; shared with the denoise workers.
    pub voice_out: Arc<VoiceOut>,
    udp_map: Mutex<HashMap<SocketAddr, Arc<Client>>>,
    /// Everyone's latest location and today's track. Lock order: world -> locations; never
    /// take world (or do I/O) while holding this.
    pub locations: Arc<Mutex<LocationStore>>,
    /// Writes locations to disk on its own thread; every call except the flush never blocks.
    pub loc_writer: LocWriter,
    /// The APK on offer; shared by `CHECK`/`GET` and the periodic check.
    pub ota: Arc<OtaStore>,
    ota_checking: Arc<AtomicBool>,
    /// Log uploads per person per hour. Never held with world, and never across an await.
    log_rate: Mutex<RateLimiter>,
    /// A remote-log-request round (or the hourly prune) is still running.
    log_requesting: Arc<AtomicBool>,
    log_pruning: Arc<AtomicBool>,
    /// Bytes of stored logs: scanned at startup, added to per accepted upload, reset by every prune.
    pub(crate) log_total: Arc<AtomicU64>,
    /// Coalesces location `UPDATE`s to one per member per second. Never held with world.
    pending_updates: Mutex<PendingUpdates>,
    /// When the last accepted `LOCATE_NOW` went out (one server-wide cooldown).
    last_locate_now: Mutex<Option<Instant>>,
    /// Per-IP-key slots for connections that have not authenticated yet (taken at accept).
    pub(crate) preauth: Arc<PreAuthLimiter>,
    /// Failed logins per IP key and the resulting bans. Never held together with world.
    auth_throttle: Mutex<AuthThrottle>,
    /// Bounds concurrent SuperUser PBKDF2 checks (run on the blocking pool).
    su_verify: Arc<Semaphore>,
    /// Totals behind the `status:` deltas. Taken while holding world (never the other way round).
    status: Mutex<StatusTotals>,
    /// Bumped by the UDP loop every 5 s; the watchdog treats a stalled count as a hung loop.
    pub udp_beat: AtomicU64,
    /// Set once at startup when server-side denoising is built in, enabled and its model loaded.
    #[cfg(feature = "denoise")]
    pub(crate) denoise: Option<crate::denoise::DenoisePool>,
}

impl Server {
    pub fn new(cfg: Config, mut state: State, store: Store, udp: Arc<UdpSocket>, loc_dir: LocDir) -> anyhow::Result<Self> {
        if let Some(pw) = &cfg.superuser_password {
            if crate::state::set_superuser_password(&mut state, pw) {
                store.save(&state)?;
                info!("SuperUser password set from MUMBLE_SUPERUSER_PASSWORD");
            } else {
                info!("SuperUser password unchanged");
            }
        }
        let channels = state
            .channels
            .iter()
            .map(|c| (c.id, Channel { parent: c.parent, name: c.name.clone(), position: c.position }))
            .collect();
        let locations = Arc::new(Mutex::new(LocationStore::new()));
        let loc_writer = LocWriter::spawn(loc_dir, locations.clone());
        let ota_dir = cfg.ota_dir.clone();
        let preauth = PreAuthLimiter::new(cfg.max_preauth_per_ip);
        let auth_throttle =
            AuthThrottle::new(cfg.auth_fail_limit, cfg.auth_fail_window, cfg.auth_ban, AUTH_THROTTLE_MAX_IPS);
        let voice_out = Arc::new(VoiceOut::new(udp.clone()));
        Ok(Self {
            cfg,
            epoch: Instant::now(),
            world: Arc::new(Mutex::new(World {
                channels,
                conns: HashMap::new(),
                next_session: 1,
                state,
                floor: Floors::default(),
                voice_out: voice_out.clone(),
            })),
            store: Arc::new(store),
            state_gen: AtomicU64::new(0),
            state_writes: Arc::new(AtomicUsize::new(0)),
            voice_out,
            udp,
            udp_map: Mutex::new(HashMap::new()),
            locations,
            loc_writer,
            ota: Arc::new(OtaStore::new(ota_dir)),
            ota_checking: Arc::new(AtomicBool::new(false)),
            log_rate: Mutex::new(RateLimiter::default()),
            log_requesting: Arc::new(AtomicBool::new(false)),
            log_pruning: Arc::new(AtomicBool::new(false)),
            log_total: Arc::new(AtomicU64::new(0)),
            pending_updates: Mutex::new(PendingUpdates::default()),
            last_locate_now: Mutex::new(None),
            preauth,
            auth_throttle: Mutex::new(auth_throttle),
            su_verify: Arc::new(Semaphore::new(SU_VERIFY_PERMITS)),
            status: Mutex::new(StatusTotals::default()),
            udp_beat: AtomicU64::new(0),
            #[cfg(feature = "denoise")]
            denoise: None,
        })
    }

    /// The location store. A panic elsewhere must not stop location reports, so poison is ignored.
    fn locations(&self) -> MutexGuard<'_, LocationStore> {
        self.locations.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn pending_updates(&self) -> MutexGuard<'_, PendingUpdates> {
        self.pending_updates.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The failed-login throttle. Never take world while holding it (or the reverse).
    fn auth_throttle(&self) -> MutexGuard<'_, AuthThrottle> {
        self.auth_throttle.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Drops a speaker's denoise state (disconnected or replaced session).
    fn forget_speaker(&self, _session: u32) {
        #[cfg(feature = "denoise")]
        if let Some(pool) = &self.denoise {
            pool.forget(_session);
        }
    }

    /// Snapshots the channel list into the state while `world` is held (cheap, no I/O), then
    /// writes and fsyncs it on the blocking pool. Writers are ordered by generation, so an older
    /// snapshot never lands after a newer one. Failure is logged, not reported to the caller.
    fn persist(&self, w: &mut World) {
        w.state.channels = w
            .channels
            .iter()
            .map(|(id, c)| ChannelRecord { id: *id, parent: c.parent, name: c.name.clone(), position: c.position })
            .collect();
        let snapshot = w.state.clone();
        let generation = self.state_gen.fetch_add(1, Ordering::Relaxed) + 1;
        let store = self.store.clone();
        let writes = self.state_writes.clone();
        writes.fetch_add(1, Ordering::AcqRel);
        tokio::task::spawn_blocking(move || {
            if let Err(e) = store.save_generation(generation, &snapshot) {
                warn!("saving state failed: {e:#}");
            }
            writes.fetch_sub(1, Ordering::AcqRel);
        });
    }

    /// Waits (up to [`STATE_FLUSH_WAIT`]) for queued state writes to finish; called at shutdown.
    pub async fn flush_state(&self) {
        let deadline = tokio::time::Instant::now() + STATE_FLUSH_WAIT;
        while self.state_writes.load(Ordering::Acquire) != 0 {
            if tokio::time::Instant::now() >= deadline {
                warn!("state write still pending at shutdown");
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// Registers a new TLS connection; returns its client handle. `preauth` is the connection's
    /// pre-auth slot, released once it authenticates or becomes a probe.
    pub fn register(
        &self,
        peer: SocketAddr,
        cert_hash: String,
        tx: mpsc::Sender<Out>,
        preauth: Option<PreAuthGuard>,
    ) -> Arc<Client> {
        let mut client = Client::new(0, peer, cert_hash, tx, self.epoch);
        *client.preauth.get_mut().unwrap_or_else(PoisonError::into_inner) = preauth;
        let mut w = self.world.lock().unwrap();
        let mut session = w.next_session;
        while session == 0 || w.conns.contains_key(&session) {
            session = session.wrapping_add(1);
        }
        w.next_session = session.wrapping_add(1);
        client.session = session;
        let client = Arc::new(client);
        w.conns.insert(session, Conn { client: client.clone(), phase: Phase::Pending });
        client
    }

    /// Removes a connection (idempotent; only removes the exact handle given).
    pub fn unregister(&self, client: &Arc<Client>, reason: &str) {
        client.abort_ota();
        client.abort_snapshot();
        let mut w = self.world.lock().unwrap();
        let Some(conn) = w.conns.get(&client.session) else { return };
        if !Arc::ptr_eq(&conn.client, client) {
            return;
        }
        let conn = w.conns.remove(&client.session).unwrap();
        self.udp_map.lock().unwrap().retain(|_, c| !Arc::ptr_eq(c, client));
        let offline_name = match conn.phase {
            Phase::Authed(u) => {
                let actions = w.floor.leave(u.channel, client.session, false, Instant::now());
                w.emit_floor(actions);
                let (voice_dropped, resyncs, path_switches) =
                    (client.queue.voice_dropped(), client.resyncs(), client.path_switches());
                {
                    let mut st = self.status.lock().unwrap_or_else(PoisonError::into_inner);
                    st.retired_voice_dropped += client.queue.voice_dropped_delta();
                    st.retired_resyncs += resyncs;
                    st.retired_path_switches += path_switches;
                }
                info!(
                    session = client.session,
                    name = %u.name,
                    voice_dropped,
                    resyncs,
                    path_switches,
                    "disconnected: {reason}"
                );
                self.forget_speaker(client.session);
                w.broadcast(&frame(
                    MsgType::UserRemove,
                    &mp::UserRemove { session: client.session, ..Default::default() },
                ));
                Some(u.name)
            }
            Phase::Probe => {
                info!(session = client.session, peer = %client.peer, "keepalive probe closed: {reason}");
                None
            }
            Phase::Pending => {
                debug!(session = client.session, peer = %client.peer, "connection closed: {reason}");
                None
            }
        };
        drop(w); // never hold world while waiting for locations; publish takes world itself
        let offline = offline_name.and_then(|name| self.locations().member(&name, 0));
        if let Some(member) = offline {
            self.publish(member);
        }
    }

    /// The periodic `status:` log lines; empty when nobody is authenticated. Every counter is a
    /// delta since the previous call. World is held only to copy numbers out.
    pub fn status_lines(&self) -> Vec<String> {
        struct Row {
            name: String,
            session: u32,
            udp: bool,
            dropped: u64,
        }
        let (rows, resyncs, path_switches, retired_drops) = {
            let w = self.world.lock().unwrap();
            let rows: Vec<Row> = w
                .authed()
                .map(|(c, u)| Row {
                    name: u.name.clone(),
                    session: c.session,
                    udp: c.udp_active.load(Ordering::Relaxed),
                    dropped: c.queue.voice_dropped_delta(),
                })
                .collect();
            let mut st = self.status.lock().unwrap_or_else(PoisonError::into_inner);
            let live_resyncs: u64 = w.authed().map(|(c, _)| c.resyncs()).sum();
            let live_switches: u64 = w.authed().map(|(c, _)| c.path_switches()).sum();
            let (total_resyncs, total_switches) =
                (live_resyncs + st.retired_resyncs, live_switches + st.retired_path_switches);
            let resyncs = total_resyncs.saturating_sub(std::mem::replace(&mut st.reported_resyncs, total_resyncs));
            let path_switches =
                total_switches.saturating_sub(std::mem::replace(&mut st.reported_path_switches, total_switches));
            (rows, resyncs, path_switches, std::mem::take(&mut st.retired_voice_dropped))
        };
        // Taken even when nobody is on, so every interval reports only its own counts.
        #[cfg(feature = "denoise")]
        let d = self.denoise.as_ref().map(|p| p.take_counts()).unwrap_or_default();
        #[cfg(not(feature = "denoise"))]
        let d = DenoiseCounts::default();
        if rows.is_empty() {
            return Vec::new();
        }
        let udp = rows.iter().filter(|r| r.udp).count();
        let dropped: u64 = rows.iter().map(|r| r.dropped).sum::<u64>() + retired_drops;
        let mut lines = vec![format!(
            "status: users={} udp={} tcp={} voice_dropped={} resyncs={} path_switches={} denoise_processed={} denoise_bypassed={} denoise_overload_dropped={}",
            rows.len(),
            udp,
            rows.len() - udp,
            dropped,
            resyncs,
            path_switches,
            d.processed,
            d.bypassed,
            d.overload_dropped
        )];
        lines.extend(
            rows.iter()
                .filter(|r| r.dropped > 0)
                .map(|r| format!("voice drops: name={} session={} dropped={}", r.name, r.session, r.dropped)),
        );
        lines
    }

    pub fn version_frame() -> Bytes {
        frame(
            MsgType::Version,
            &mp::Version {
                version_v1: Some(SERVER_VERSION),
                release: Some(format!("RustPTT-Server {}", env!("CARGO_PKG_VERSION"))),
                os: Some(std::env::consts::OS.into()),
                os_version: Some(String::new()),
                ..Default::default()
            },
        )
    }

    /// Handles one control message from `client`. A pending connection's `Authenticate` is
    /// returned as `Flow::Authenticate` for the caller to await `authenticate` on.
    pub fn handle(&self, client: &Arc<Client>, ty: u16, body: &[u8]) -> Flow {
        client.touch(self.epoch);
        let Some(ty) = MsgType::from_u16(ty) else {
            debug!(session = client.session, ty, "unknown message type ignored");
            return Flow::Continue;
        };
        let phase = {
            let w = self.world.lock().unwrap();
            match w.conns.get(&client.session).map(|c| &c.phase) {
                Some(Phase::Pending) => 0,
                Some(Phase::Probe) => 1,
                Some(Phase::Authed(_)) => 2,
                None => return Flow::Close("removed"),
            }
        };
        match (phase, ty) {
            (0, MsgType::Version) => Flow::Continue,
            (0, MsgType::Authenticate) => match mp::Authenticate::decode(body) {
                Ok(m) => Flow::Authenticate(Box::new(m)),
                Err(_) => Flow::Close("bad Authenticate"),
            },
            (0 | 1, MsgType::Ping) => match mp::Ping::decode(body) {
                Ok(m) if m.rustptt_probe() => self.probe_ping(client, m, phase == 0),
                _ => Flow::Continue, // stock behaviour: pre-auth pings are ignored
            },
            (2, _) => self.handle_authed(client, ty, body),
            _ => Flow::Continue,
        }
    }

    fn probe_ping(&self, client: &Arc<Client>, m: mp::Ping, first: bool) -> Flow {
        if first {
            let mut w = self.world.lock().unwrap();
            let probes: Vec<IpAddr> = w
                .conns
                .values()
                .filter(|c| matches!(c.phase, Phase::Probe))
                .map(|c| c.client.peer.ip())
                .collect();
            let same_ip = probes.iter().filter(|ip| **ip == client.peer.ip()).count();
            if probes.len() >= self.cfg.max_probes || same_ip >= self.cfg.max_probes_per_ip {
                warn!(peer = %client.peer, "keepalive probe rejected (limit)");
                return Flow::Close("probe limit");
            }
            if let Some(c) = w.conns.get_mut(&client.session) {
                c.phase = Phase::Probe;
            }
            client.release_preauth(); // probes are limited by max_probes_per_ip instead
            info!(session = client.session, peer = %client.peer, "keepalive probe connection");
        }
        client.send(frame(
            MsgType::Ping,
            &mp::Ping {
                timestamp: m.timestamp,
                rustptt_probe: Some(true),
                rustptt_timeout_s: Some(self.cfg.timeout.as_secs() as u32),
                ..Default::default()
            },
        ));
        Flow::Continue
    }

    /// Checks a pending connection's login. The password checks run without `world`; the
    /// SuperUser PBKDF2 runs on the blocking pool behind `su_verify`. Failed logins count toward
    /// a per-IP ban; successful ones never do.
    pub async fn authenticate(self: &Arc<Self>, client: &Arc<Client>, m: mp::Authenticate) -> Flow {
        use mp::reject::RejectType;
        let name = m.username().trim().to_string();
        if !valid_name(&name) {
            client.send(reject(RejectType::InvalidUsername, "Invalid username"));
            return Flow::Close("invalid username");
        }
        let key = ip_key(client.peer.ip());
        if self.auth_throttle().is_banned(key, Instant::now()) {
            debug!(peer = %client.peer, "auth refused: address banned after failed logins");
            client.send(reject(RejectType::None, &banned_reason(self.cfg.auth_ban)));
            return Flow::Close("auth throttled");
        }
        let is_su = name.eq_ignore_ascii_case(SUPERUSER_NAME);
        let ok = if is_su {
            // Clone the hash under a short world lock; never verify while holding it.
            let hash = self.world.lock().unwrap().state.superuser.clone();
            match hash {
                Some(hash) => self.verify_superuser(hash, m.password().to_owned()).await,
                None => false,
            }
        } else {
            self.cfg.server_password.as_ref().is_none_or(|sp| constant_time_eq(m.password().as_bytes(), sp.as_bytes()))
        };
        if !ok {
            if self.auth_throttle().record_failure(key, Instant::now()) {
                warn!(
                    ip = %key,
                    failures = self.cfg.auth_fail_limit,
                    ban_s = self.cfg.auth_ban.as_secs(),
                    "auth: too many failed logins; refusing this address"
                );
            }
            return if is_su {
                client.send(reject(RejectType::WrongUserPw, "Wrong certificate or password for existing user"));
                Flow::Close("wrong SuperUser password")
            } else {
                client.send(reject(RejectType::WrongServerPw, "Invalid server password"));
                Flow::Close("wrong server password")
            };
        }
        self.finish_auth(client, name, is_su, m.rustptt_role())
    }

    /// Verifies the SuperUser password on the blocking pool, one check at a time. The permit
    /// moves into the blocking task, so an abandoned login cannot start a second PBKDF2 early.
    async fn verify_superuser(&self, hash: PasswordHash, password: String) -> bool {
        let Ok(permit) = self.su_verify.clone().acquire_owned().await else { return false };
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            hash.verify(&password)
        })
        .await
        .unwrap_or(false)
    }

    /// Admits an authenticated connection (synchronous, under `world`).
    fn finish_auth(&self, client: &Arc<Client>, name: String, is_su: bool, role: u32) -> Flow {
        use mp::reject::RejectType;
        let mut w = self.world.lock().unwrap();
        // The connection may have been dropped (timeout, shutdown) while the password was checked.
        match w.conns.get(&client.session) {
            Some(c) if Arc::ptr_eq(&c.client, client) => {}
            _ => return Flow::Close("removed"),
        }
        client.release_preauth();

        // Same name already connected: the newer login wins, like commercial PoC radios. The
        // password was checked above, so this needs no client certificate (radios have none).
        // It covers ghosts left behind by a dead network path (switching Wi-Fi/4G) and a second
        // device using the same name; the kicked client is told why so it stops reconnecting.
        let existing = w
            .authed()
            .find(|(c, u)| c.session != client.session && u.name.eq_ignore_ascii_case(&name))
            .map(|(c, u)| (c.clone(), u.channel));
        if let Some((old, old_channel)) = existing {
            info!(old = old.session, new = client.session, name = %name, peer = %client.peer, "newer login replaces session");
            w.conns.remove(&old.session);
            let actions = w.floor.leave(old_channel, old.session, false, Instant::now());
            w.emit_floor(actions);
            self.udp_map.lock().unwrap().retain(|_, c| !Arc::ptr_eq(c, &old));
            self.forget_speaker(old.session);
            old.send(frame(
                MsgType::UserRemove,
                &mp::UserRemove { session: old.session, reason: Some(REPLACED_REASON.into()), ..Default::default() },
            ));
            w.broadcast(&frame(MsgType::UserRemove, &mp::UserRemove { session: old.session, ..Default::default() }));
            old.close();
            old.cancel.cancel();
        }

        if w.authed().count() as u32 >= self.cfg.max_users {
            client.send(reject(RejectType::ServerFull, "Server is full"));
            return Flow::Close("server full");
        }

        let info = UserInfo {
            name: name.clone(),
            user_id: is_su.then_some(SUPERUSER_ID),
            channel: 0,
            self_mute: false,
            self_deaf: false,
            role,
            subscribed: false,
        };
        let perms = info.perms();
        if let Some(c) = w.conns.get_mut(&client.session) {
            c.phase = Phase::Authed(info.clone());
        }

        // Crypt keys, codec, channel tree, users, then sync.
        {
            let cs = client.crypt.lock().unwrap();
            client.send(frame(
                MsgType::CryptSetup,
                &mp::CryptSetup {
                    key: Some(cs.key.to_vec()),
                    client_nonce: Some(cs.decrypt_iv.to_vec()),
                    server_nonce: Some(cs.encrypt_iv.to_vec()),
                },
            ));
        }
        client.send(frame(
            MsgType::CodecVersion,
            &mp::CodecVersion { alpha: 0x8000_000Bu32 as i32, beta: 0, prefer_alpha: true, opus: Some(true) },
        ));
        for id in w.channels_tree_order() {
            client.send(frame(MsgType::ChannelState, &channel_state(id, &w.channels[&id])));
        }
        for (c, u) in w.authed().filter(|(c, _)| c.session != client.session) {
            client.send(frame(MsgType::UserState, &user_state(c, u)));
        }
        w.broadcast(&frame(MsgType::UserState, &user_state(client, &info)));
        client.send(frame(
            MsgType::ServerSync,
            &mp::ServerSync {
                session: Some(client.session),
                max_bandwidth: Some(self.cfg.bandwidth),
                welcome_text: Some(self.cfg.welcome_text.clone()),
                permissions: Some(u64::from(perms)),
            },
        ));
        // Floor capability: one snapshot right after ServerSync.
        w.send_floor_snapshot(client);
        client.send(frame(
            MsgType::ServerConfig,
            &mp::ServerConfig {
                allow_html: Some(true),
                message_length: Some(MAX_TEXT_LEN as u32),
                image_message_length: Some(0),
                max_users: Some(self.cfg.max_users),
                ..Default::default()
            },
        ));
        info!(session = client.session, name = %name, peer = %client.peer, admin = is_su, "authenticated");
        // Release world before locking locations (a SUBSCRIBE may hold it while cloning the
        // store) and before publish, which takes world itself.
        drop(w);
        let online = self.locations().member(&name, client.session);
        if let Some(member) = online {
            self.publish(member);
        }
        Flow::Continue
    }

    fn handle_authed(&self, client: &Arc<Client>, ty: MsgType, body: &[u8]) -> Flow {
        match ty {
            MsgType::Ping => {
                let Ok(m) = mp::Ping::decode(body) else { return Flow::Continue };
                // Ordinary heartbeats (and stock clients) never touch the location store.
                let ack = if m.rustptt_fixes.is_empty() && m.rustptt_health.is_none() {
                    None
                } else {
                    self.ingest_location(client, &m)
                };
                let s = client.crypt.lock().unwrap().stats;
                client.send(frame(
                    MsgType::Ping,
                    &mp::Ping {
                        timestamp: m.timestamp,
                        good: Some(s.good),
                        late: Some(s.late),
                        lost: Some(s.lost),
                        resync: Some(s.resync),
                        rustptt_fix_ack: ack,
                        ..Default::default()
                    },
                ));
            }
            MsgType::UdpTunnel => {
                client.set_udp_active(false);
                self.route_voice(client, body);
            }
            MsgType::CryptSetup => {
                let Ok(m) = mp::CryptSetup::decode(body) else { return Flow::Continue };
                let mut cs = client.crypt.lock().unwrap();
                match m.client_nonce {
                    Some(nonce) => {
                        let resynced = cs.set_decrypt_iv(&nonce);
                        drop(cs); // the crypt lock is on the voice path: never log under it
                        if resynced {
                            client.note_resync(false);
                        }
                    }
                    None => client.send(frame(
                        MsgType::CryptSetup,
                        &mp::CryptSetup { server_nonce: Some(cs.encrypt_iv.to_vec()), ..Default::default() },
                    )),
                }
            }
            MsgType::UserState => {
                if let Ok(m) = mp::UserState::decode(body) {
                    self.user_state(client, m);
                }
            }
            MsgType::ChannelState => {
                if let Ok(m) = mp::ChannelState::decode(body) {
                    self.channel_state(client, m);
                }
            }
            MsgType::ChannelRemove => {
                if let Ok(m) = mp::ChannelRemove::decode(body) {
                    self.channel_remove(client, m.channel_id);
                }
            }
            MsgType::TextMessage => {
                if let Ok(m) = mp::TextMessage::decode(body) {
                    self.text_message(client, m);
                }
            }
            MsgType::RustpttLocation => match mp::RustpttLocation::decode(body) {
                Ok(m) => self.location_request(client, m),
                Err(_) => debug!(session = client.session, "undecodable RustpttLocation ignored"),
            },
            MsgType::RustpttOta => match mp::RustpttOta::decode(body) {
                Ok(m) => self.ota_request(client, m),
                Err(_) => debug!(session = client.session, "undecodable RustpttOta ignored"),
            },
            MsgType::RustpttLog => match mp::RustpttLog::decode(body) {
                Ok(m) => self.log_upload(client, m),
                Err(_) => debug!(session = client.session, "undecodable RustpttLog ignored"),
            },
            MsgType::RustpttFloor => match mp::RustpttFloor::decode(body) {
                Ok(m) => self.floor_message(client, m, false),
                Err(_) => debug!(session = client.session, "undecodable RustpttFloor ignored"),
            },
            MsgType::PermissionQuery => {
                let Ok(m) = mp::PermissionQuery::decode(body) else { return Flow::Continue };
                let w = self.world.lock().unwrap();
                let channel = m.channel_id.unwrap_or(0);
                if let (Some(u), true) = (w.user(client.session), w.channels.contains_key(&channel)) {
                    client.send(frame(
                        MsgType::PermissionQuery,
                        &mp::PermissionQuery { channel_id: Some(channel), permissions: Some(u.perms()), flush: None },
                    ));
                }
            }
            _ => {}
        }
        Flow::Continue
    }

    /// REQUEST and RELEASE, from TCP or (`via_udp`) the UDP copy; every other kind is
    /// server-to-client and ignored. The channel is the one the server has for the client,
    /// whatever `channel_id` says. A copy of a REQUEST already answered gets that answer again,
    /// only on the path the copy came by.
    fn floor_message(&self, client: &Arc<Client>, m: mp::RustpttFloor, via_udp: bool) {
        use mp::rustptt_floor::Kind;
        let mut w = self.world.lock().unwrap();
        let Some(channel) = w.user(client.session).map(|u| u.channel) else { return };
        let now = Instant::now();
        let actions = match m.kind() {
            Kind::Request => match w.floor.request(channel, client.session, m.request_id, now) {
                Requested::Fresh(actions) => actions,
                Requested::Duplicate(answer) => {
                    if let Some(a) = answer {
                        w.resend_answer(client, a, via_udp);
                    }
                    return;
                }
            },
            Kind::Release => w.floor.release_request(channel, client.session, m.request_id, now),
            _ => return,
        };
        w.emit_floor(actions);
    }

    /// Floor timeouts (silence, tot); called every [`FLOOR_TICK`].
    pub fn floor_tick(&self) {
        let mut w = self.world.lock().unwrap();
        let actions = w.floor.tick(Instant::now());
        if !actions.is_empty() {
            w.emit_floor(actions);
        }
    }

    /// `CHECK` and `GET` from radios and phones; everything else (and stock clients) is ignored.
    fn ota_request(&self, client: &Arc<Client>, m: mp::RustpttOta) {
        use mp::rustptt_ota::Kind;
        let kind = m.kind.and_then(|k| Kind::try_from(k).ok()).unwrap_or(Kind::Unspecified);
        if !matches!(kind, Kind::Check | Kind::Get) {
            return;
        }
        let role = self.world.lock().unwrap().user(client.session).map_or(0, |u| u.role);
        if role != 1 && role != 2 {
            debug!(session = client.session, role, ?kind, "RustpttOta from a stock client ignored");
            return;
        }
        let (store, c) = (self.ota.clone(), client.clone());
        if kind == Kind::Check {
            tokio::spawn(ota::answer_check(store, c));
        } else {
            let task = tokio::spawn(ota::answer_get(store, c, m.sha256.unwrap_or_default(), m.offset.unwrap_or(0)));
            client.set_ota_task(task.abort_handle());
        }
    }

    /// Called from the 1 s tick: every 30 s looks at the OTA files (stat only unless they
    /// changed), so a new APK is verified and announced without waiting for a `CHECK`.
    pub fn ota_tick(&self, tick: u64) {
        if !tick.is_multiple_of(30) || self.ota_checking.swap(true, Ordering::AcqRel) {
            return;
        }
        let ota = self.ota.clone();
        let flag = self.ota_checking.clone();
        tokio::spawn(async move {
            ota.current().await;
            flag.store(false, Ordering::Release);
        });
    }

    /// `UPLOAD` from radios and phones: checked, stored off the async workers, then `ACK`ed
    /// (with the `request_id` it carried). Everything else, and stock clients, is ignored.
    fn log_upload(&self, client: &Arc<Client>, m: mp::RustpttLog) {
        use mp::rustptt_log::Kind;
        let kind = m.kind.and_then(|k| Kind::try_from(k).ok()).unwrap_or(Kind::Unspecified);
        if kind != Kind::Upload {
            return;
        }
        let (name, role) = match self.world.lock().unwrap().user(client.session) {
            Some(u) => (u.name.clone(), u.role),
            None => return,
        };
        if role != 1 && role != 2 {
            debug!(session = client.session, role, "RustpttLog from a stock client ignored");
            return;
        }
        let request_id = m.request_id.unwrap_or_default();
        let ack = move |error: Option<&str>| {
            frame(
                MsgType::RustpttLog,
                &mp::RustpttLog {
                    kind: Some(Kind::Ack as i32),
                    request_id: Some(request_id.clone()),
                    error: error.map(str::to_string),
                    ..Default::default()
                },
            )
        };
        let data = m.data.unwrap_or_default();
        let now = crate::loc_io::now_ms();
        if data.len() > logs::MAX_UPLOAD {
            warn!(%name, size = data.len(), "log upload refused: too large");
            client.send(ack(Some("too large")));
            return;
        }
        let allowed = self.log_rate.lock().unwrap_or_else(PoisonError::into_inner).try_acquire(&name, now);
        if !allowed {
            warn!(%name, "log upload refused: rate limited");
            client.send(ack(Some("rate limited")));
            return;
        }
        let reason = m.reason.unwrap_or_default();
        let dir = self.cfg.data_dir.clone();
        let client = client.clone();
        let (total, pruning, cap) = (self.log_total.clone(), self.log_pruning.clone(), self.cfg.log_max_total);
        tokio::spawn(async move {
            let n = data.len() as u64;
            if !logs::reserve(&dir, &total, &pruning, cap, n, now).await {
                warn!(%name, "log upload refused: storage full");
                client.send(ack(Some("storage full")));
                return;
            }
            match logs::save_log(&dir, &name, &reason, &data, now).await {
                Ok(path) => {
                    info!(%name, path = %path.display(), size = data.len(), "log stored");
                    client.send(ack(None));
                }
                Err(e) => {
                    total.fetch_sub(n, Ordering::AcqRel);
                    warn!(%name, "log write failed: {e:#}");
                    client.send(ack(Some("write failed")));
                }
            }
        });
    }

    /// Called from the 1 s tick: sends queued log requests to people who are online (radios
    /// and phones) and deletes those request files. A round is skipped while the previous one
    /// is still running; world is only locked to collect the matching connections.
    pub fn log_tick(self: &Arc<Self>, now_ms: i64) {
        if self.log_requesting.swap(true, Ordering::AcqRel) {
            return;
        }
        let srv = self.clone();
        tokio::spawn(async move {
            srv.send_log_requests(now_ms).await;
            srv.log_requesting.store(false, Ordering::Release);
        });
    }

    async fn send_log_requests(&self, now_ms: i64) {
        let pending = logs::pending_requests(&self.cfg.data_dir, now_ms).await;
        for req in pending {
            let want = req.name.to_lowercase();
            let targets: Vec<Arc<Client>> = {
                let w = self.world.lock().unwrap();
                w.authed().filter(|(_, u)| matches!(u.role, 1 | 2) && u.name.to_lowercase() == want).map(|(c, _)| c.clone()).collect()
            };
            if targets.is_empty() {
                continue;
            }
            let f = frame(
                MsgType::RustpttLog,
                &mp::RustpttLog {
                    kind: Some(mp::rustptt_log::Kind::Request as i32),
                    reason: Some("remote".into()),
                    request_id: Some(req.request_id.clone()),
                    ..Default::default()
                },
            );
            for c in &targets {
                c.send(f.clone());
            }
            info!(name = %req.name, id = %req.request_id, to = targets.len(), "log requested");
            if let Err(e) = tokio::fs::remove_file(&req.path).await {
                warn!("logs: removing {}: {e}", req.path.display());
            }
        }
    }

    /// Hourly: drops logs past retention or over the size cap, off the async workers' critical path.
    pub fn log_prune(self: &Arc<Self>, now_ms: i64) {
        if self.log_pruning.swap(true, Ordering::AcqRel) {
            return;
        }
        let srv = self.clone();
        tokio::spawn(async move {
            let left = logs::prune_logs(&srv.cfg.data_dir, now_ms, srv.cfg.log_max_total).await;
            srv.log_total.store(left, Ordering::Release);
            srv.log_pruning.store(false, Ordering::Release);
        });
    }

    fn user_state(&self, client: &Arc<Client>, m: mp::UserState) {
        let mut w = self.world.lock().unwrap();
        let actor = client.session;
        let target = m.session.unwrap_or(actor);
        let Some(actor_info) = w.user(actor).cloned() else { return };
        if w.user(target).is_none() {
            return;
        }
        let mut update = mp::UserState { session: Some(target), actor: Some(actor), ..Default::default() };
        let mut changed = false;
        let mut moved_from = None;

        if target == actor {
            let u = w.user_mut(actor).unwrap();
            if let Some(deaf) = m.self_deaf {
                u.self_deaf = deaf;
                if deaf {
                    u.self_mute = true;
                }
                changed = true;
            }
            if let Some(mute) = m.self_mute {
                u.self_mute = mute;
                if !mute {
                    u.self_deaf = false;
                }
                changed = true;
            }
            if changed {
                update.self_mute = Some(u.self_mute);
                update.self_deaf = Some(u.self_deaf);
            }
        }

        if let Some(channel) = m.channel_id {
            let needed = if target == actor { perm::ENTER } else { perm::MOVE };
            if !w.channels.contains_key(&channel) {
                return;
            }
            if actor_info.perms() & needed == 0 {
                client.send(deny(needed, channel, target));
                return;
            }
            let u = w.user_mut(target).unwrap();
            if u.channel != channel {
                moved_from = Some(u.channel);
                u.channel = channel;
                update.channel_id = Some(channel);
                changed = true;
                info!(actor, target, channel, "moved");
            }
        }

        if changed {
            w.broadcast(&frame(MsgType::UserState, &update));
        }
        if let Some(old) = moved_from {
            w.floor_moved(old, target);
        }
    }

    fn channel_state(&self, client: &Arc<Client>, m: mp::ChannelState) {
        use mp::permission_denied::DenyType;
        if m.channel_id.is_some() {
            return; // editing existing channels is not supported by the app
        }
        let mut w = self.world.lock().unwrap();
        let Some(u) = w.user(client.session).cloned() else { return };
        let Some(parent) = m.parent.filter(|p| w.channels.contains_key(p)) else { return };
        if u.perms() & perm::MAKE_CHANNEL == 0 {
            client.send(deny(perm::MAKE_CHANNEL, parent, client.session));
            return;
        }
        let name = m.name().trim().to_string();
        if !valid_name(&name) {
            client.send(deny_kind(DenyType::ChannelName, "Invalid channel name"));
            return;
        }
        if w.channels.values().any(|c| c.parent == Some(parent) && c.name.eq_ignore_ascii_case(&name)) {
            client.send(deny_kind(DenyType::ChannelName, "A channel with this name already exists"));
            return;
        }
        let id = w.channels.keys().max().copied().unwrap_or(0) + 1;
        let ch = Channel { parent: Some(parent), name: name.clone(), position: m.position.unwrap_or(0) };
        let msg = frame(MsgType::ChannelState, &channel_state(id, &ch));
        w.channels.insert(id, ch);
        self.persist(&mut w);
        w.broadcast(&msg);
        info!(actor = client.session, id, parent, name = %name, "channel created");
    }

    fn channel_remove(&self, client: &Arc<Client>, channel: u32) {
        let mut w = self.world.lock().unwrap();
        let Some(u) = w.user(client.session).cloned() else { return };
        let Some(target) = w.channels.get(&channel).cloned() else { return };
        let Some(dest) = target.parent else { return }; // root cannot be removed
        if u.perms() & perm::WRITE == 0 {
            client.send(deny(perm::WRITE, channel, client.session));
            return;
        }
        let doomed = w.subtree(channel);
        let doomed_set: HashSet<u32> = doomed.iter().copied().collect();
        let moved: Vec<(u32, u32)> =
            w.authed().filter(|(_, u)| doomed_set.contains(&u.channel)).map(|(c, u)| (c.session, u.channel)).collect();
        for &(s, _) in &moved {
            w.user_mut(s).unwrap().channel = dest;
            w.broadcast(&frame(
                MsgType::UserState,
                &mp::UserState { session: Some(s), actor: Some(client.session), channel_id: Some(dest), ..Default::default() },
            ));
        }
        for (s, old) in moved {
            w.floor_moved(old, s);
        }
        for id in doomed.iter().rev() {
            w.channels.remove(id);
            w.broadcast(&frame(MsgType::ChannelRemove, &mp::ChannelRemove { channel_id: *id }));
        }
        self.persist(&mut w);
        info!(actor = client.session, channel, removed = doomed.len(), "channel removed");
    }

    fn text_message(&self, client: &Arc<Client>, m: mp::TextMessage) {
        use mp::permission_denied::DenyType;
        if m.session.len() > MAX_TEXT_TARGETS || m.channel_id.len() > MAX_TEXT_TARGETS {
            debug!(
                session = client.session,
                sessions = m.session.len(),
                channels = m.channel_id.len(),
                "TextMessage with too many targets ignored"
            );
            return;
        }
        let w = self.world.lock().unwrap();
        let Some(u) = w.user(client.session) else { return };
        if u.perms() & perm::TEXT_MESSAGE == 0 {
            return;
        }
        if m.message.len() > MAX_TEXT_LEN {
            client.send(deny_kind(DenyType::TextTooLong, "Message too long"));
            return;
        }
        let channels: HashSet<u32> = m.channel_id.iter().copied().collect();
        let sessions: HashSet<u32> = m.session.iter().copied().collect();
        let out = frame(
            MsgType::TextMessage,
            &mp::TextMessage {
                actor: Some(client.session),
                session: m.session.clone(),
                channel_id: m.channel_id.clone(),
                tree_id: vec![],
                message: m.message.clone(),
            },
        );
        for (c, ru) in w.authed() {
            if c.session != client.session && (sessions.contains(&c.session) || channels.contains(&ru.channel)) {
                c.send(out.clone());
            }
        }
    }

    /// Routes one client voice packet (legacy format, already decrypted) to its listeners.
    /// Normal channel talk goes through the floor arbiter: a non-holder's voice is dropped.
    pub fn route_voice(&self, sender: &Arc<Client>, packet: &[u8]) {
        if voice::packet_type(packet) != Some(voice::TYPE_OPUS) {
            return;
        }
        let target = voice::target(packet).unwrap_or(0);
        let terminator = voice::parse_opus(packet).is_some_and(|p| p.terminator);
        let (receivers, floor_actions) = {
            let mut w = self.world.lock().unwrap();
            let Some(u) = w.user(sender.session) else { return };
            if u.self_mute {
                return;
            }
            let channel = u.channel;
            match target {
                voice::TARGET_NORMAL => {
                    let (relay, actions) = w.floor.voice(channel, sender.session, terminator, Instant::now());
                    if !relay {
                        w.emit_floor(actions);
                        return;
                    }
                    let receivers: Vec<Arc<Client>> = w
                        .authed()
                        .filter(|(c, ru)| c.session != sender.session && ru.channel == channel && !ru.self_deaf)
                        .map(|(c, _)| c.clone())
                        .collect();
                    (receivers, actions)
                }
                voice::TARGET_LOOPBACK => (vec![sender.clone()], vec![]),
                _ => return, // whisper/shout targets are not supported
            }
        };
        self.relay_voice(sender, packet, terminator, receivers);
        // IDLE follows the relayed terminator.
        if !floor_actions.is_empty() {
            self.world.lock().unwrap().emit_floor(floor_actions);
        }
    }

    fn relay_voice(&self, sender: &Arc<Client>, packet: &[u8], terminator: bool, receivers: Vec<Arc<Client>>) {
        #[cfg(feature = "denoise")]
        if let Some(pool) = &self.denoise {
            if receivers.is_empty() {
                // Nobody listening: skip the neural work, but end the utterance cleanly.
                if terminator {
                    pool.end_utterance(sender.session);
                }
            } else if voice::parse_opus(packet).is_some() {
                pool.submit(sender.session, packet.to_vec(), terminator, receivers);
            }
            return;
        }
        if receivers.is_empty() {
            return;
        }
        let out = voice::relay(packet, 0, sender.session);
        for r in &receivers {
            self.voice_out.deliver(r, &out, terminator);
        }
    }

    /// Handles one UDP datagram.
    pub fn handle_udp(&self, data: &[u8], from: SocketAddr) {
        if self.cfg.allow_ping {
            let users = self.world.lock().unwrap().authed().count() as u32;
            if let Some(reply) = voice::info_ping_reply(data, SERVER_VERSION, users, self.cfg.max_users, self.cfg.bandwidth) {
                let _ = self.udp.try_send_to(&reply, from);
                return;
            }
        }

        let known = self.udp_map.lock().unwrap().get(&from).cloned();
        let (client, plain) = match known {
            Some(c) => {
                let res = c.crypt.lock().unwrap().decrypt(data);
                match res {
                    Ok(p) => (c, p),
                    Err(DecryptError::NeedResync) => {
                        c.note_resync(true);
                        c.send(frame(MsgType::CryptSetup, &mp::CryptSetup::default()));
                        return;
                    }
                    Err(DecryptError::Invalid) => return,
                }
            }
            None => match self.match_unknown_udp(data, from) {
                Some(x) => x,
                None => return,
            },
        };

        client.note_udp_rx();
        client.set_udp_active(true);
        match voice::packet_type(&plain) {
            Some(voice::TYPE_PING) => {
                let enc = client.crypt.lock().unwrap().encrypt(&plain);
                let _ = self.udp.try_send_to(&enc, from);
            }
            Some(voice::TYPE_OPUS) => self.route_voice(&client, &plain),
            Some(voice::TYPE_FLOOR) => match mp::RustpttFloor::decode(&plain[1..]) {
                Ok(m) => self.floor_message(&client, m, true),
                Err(_) => debug!(session = client.session, "undecodable UDP RustpttFloor ignored"),
            },
            _ => {}
        }
    }

    /// A datagram from an address we have not seen: find the authenticated user whose key
    /// decrypts it (same IP first), then remember the address.
    fn match_unknown_udp(&self, data: &[u8], from: SocketAddr) -> Option<(Arc<Client>, Vec<u8>)> {
        let mut candidates: Vec<Arc<Client>> = {
            let w = self.world.lock().unwrap();
            w.authed().map(|(c, _)| c.clone()).collect()
        };
        candidates.sort_by_key(|c| c.peer.ip() != from.ip());
        for c in candidates {
            let res = c.crypt.lock().unwrap().decrypt(data);
            if let Ok(plain) = res {
                let mut map = self.udp_map.lock().unwrap();
                map.retain(|_, x| !Arc::ptr_eq(x, &c));
                map.insert(from, c.clone());
                *c.udp_addr.lock().unwrap() = Some(from);
                info!(session = c.session, %from, "UDP address learned");
                return Some((c, plain));
            }
        }
        None
    }

    /// Disconnects connections past their handshake or inactivity timeout.
    pub fn sweep_timeouts(&self) {
        let w = self.world.lock().unwrap();
        let timeout_ms = self.cfg.timeout.as_millis() as u64;
        for conn in w.conns.values() {
            let c = &conn.client;
            let expired = match conn.phase {
                Phase::Pending => c.connected_at.elapsed() > self.cfg.handshake_timeout,
                Phase::Probe | Phase::Authed(_) => c.idle_ms(self.epoch) > timeout_ms,
            };
            if expired {
                info!(session = c.session, peer = %c.peer, "timeout");
                c.cancel.cancel();
            }
        }
    }

    /// Stores the fixes and health carried by a heartbeat, queues them for disk and pushes them
    /// to subscribed phones. Returns the ack for the Ping reply.
    fn ingest_location(&self, client: &Arc<Client>, m: &mp::Ping) -> Option<u64> {
        let name = self.world.lock().unwrap().user(client.session)?.name.clone();
        let now = crate::loc_io::now_ms();
        let (ingest, member) = {
            let mut store = self.locations();
            let mut ingest = store.ingest(&name, &m.rustptt_fixes, m.rustptt_health.as_ref(), now);
            let member = if ingest.changed {
                store.member(&name, client.session).map(|mut mm| {
                    mm.track = std::mem::take(&mut ingest.today);
                    mm
                })
            } else {
                None
            };
            (ingest, member)
        }; // locations released before anything below takes world
        self.loc_writer.append(&name, &ingest.accepted);
        if ingest.changed {
            self.loc_writer.mark_dirty();
            if let Some(member) = member {
                self.publish(member);
            }
        }
        ingest.ack
    }

    /// A phone's map request: `SUBSCRIBE`, `UNSUBSCRIBE` or `LOCATE_NOW`. Anything else, and any
    /// of these from a connection that is not a phone (role 2), is ignored.
    fn location_request(&self, client: &Arc<Client>, m: mp::RustpttLocation) {
        use mp::rustptt_location::Kind;
        let kind = m.kind.and_then(|k| Kind::try_from(k).ok()).unwrap_or(Kind::Unspecified);
        if !matches!(kind, Kind::Subscribe | Kind::Unsubscribe | Kind::LocateNow) {
            debug!(session = client.session, kind = m.kind, "RustpttLocation kind ignored");
            return;
        }
        // Role gate, the subscription flag and who to send to, in one world scope.
        let (online, reporters) = {
            let mut w = self.world.lock().unwrap();
            let Some(u) = w.user_mut(client.session) else { return };
            if u.role != 2 {
                debug!(session = client.session, role = u.role, ?kind, "RustpttLocation from a non-phone ignored");
                return;
            }
            match kind {
                Kind::Subscribe => {
                    // Subscribed before the snapshot is read, so a point stored meanwhile is in
                    // the snapshot or pushed as an UPDATE. That UPDATE can reach the phone
                    // before the snapshot (the snapshot is sent on the bulk path after the locks
                    // are released).
                    u.subscribed = true;
                    let online: HashMap<String, u32> =
                        w.authed().map(|(c, u)| (u.name.to_lowercase(), c.session)).collect();
                    (Some(online), Vec::new())
                }
                Kind::Unsubscribe => {
                    u.subscribed = false;
                    client.abort_snapshot();
                    return;
                }
                _ => {
                    let reporters: Vec<Arc<Client>> =
                        w.authed().filter(|(_, u)| matches!(u.role, 1 | 2)).map(|(c, _)| c.clone()).collect();
                    (None, reporters)
                }
            }
        }; // world released

        if let Some(online) = online {
            let members = self.locations().members(&online, m.since_ms());
            let sent: Vec<(String, u32)> = members.iter().map(|m| (m.name().to_string(), m.session())).collect();
            let chunks = crate::location::snapshot_chunks(members, SNAPSHOT_MAX_BYTES);
            debug!(session = client.session, batches = chunks.len(), "location snapshot");
            let frames: Vec<Bytes> = chunks.iter().map(|chunk| frame(MsgType::RustpttLocation, chunk)).collect();
            // On the bulk path: a large snapshot waits for the phone to read instead of filling
            // the control queue. A newer SUBSCRIBE replaces a snapshot still being sent (aborted
            // before the new one starts, so an old batch cannot follow the new reconcile).
            client.abort_snapshot();
            let (c, world, locations) = (client.clone(), self.world.clone(), self.locations.clone());
            let task = tokio::spawn(async move {
                for f in frames {
                    if !c.send_wait(f).await {
                        return;
                    }
                }
                reconcile_snapshot(&world, &locations, &c, &sent);
            });
            client.set_snapshot_task(task.abort_handle());
            return;
        }

        {
            let mut last = self.last_locate_now.lock().unwrap_or_else(PoisonError::into_inner);
            let now = Instant::now();
            if last.is_some_and(|t| now.duration_since(t) < self.cfg.locate_now_cooldown) {
                debug!(session = client.session, "LOCATE_NOW inside the cooldown ignored");
                return;
            }
            *last = Some(now);
        }
        info!(session = client.session, reporters = reporters.len(), "locate now");
        let f = frame(
            MsgType::RustpttLocation,
            &mp::RustpttLocation { kind: Some(Kind::ReportNow as i32), ..Default::default() },
        );
        for c in &reporters {
            c.send(f.clone());
        }
    }

    /// Connections subscribed to location updates.
    fn subscribers(&self) -> Vec<Arc<Client>> {
        let w = self.world.lock().unwrap();
        w.authed().filter(|(_, u)| u.subscribed).map(|(c, _)| c.clone()).collect()
    }

    /// Pushes one member's new state to every subscribed phone, at most once a second per
    /// member; anything sooner is merged and sent by `location_tick`. Must not be called while
    /// holding the locations lock (it takes world).
    pub fn publish(&self, member: mp::RustpttMember) {
        let targets = self.subscribers();
        if targets.is_empty() {
            return;
        }
        let key = member.name().to_lowercase();
        let now = Instant::now();
        {
            let mut p = self.pending_updates();
            if let Some(pending) = p.pending.get_mut(&key) {
                merge_update(pending, member);
                return;
            }
            if p.last_sent.get(&key).is_some_and(|t| now.duration_since(*t) < UPDATE_INTERVAL) {
                p.pending.insert(key, member);
                return;
            }
            p.last_sent.insert(key, now);
        }
        send_update(&targets, member);
    }

    /// Once a second: roll the location day and send merged updates that are due.
    pub fn location_tick(&self, now_ms: i64) {
        self.locations().roll_day(now_ms);
        let now = Instant::now();
        let due: Vec<mp::RustpttMember> = {
            let mut p = self.pending_updates();
            let PendingUpdates { last_sent, pending } = &mut *p;
            let keys: Vec<String> = pending
                .keys()
                .filter(|k| last_sent.get(*k).is_none_or(|t| now.duration_since(*t) >= UPDATE_INTERVAL))
                .cloned()
                .collect();
            let due = keys
                .into_iter()
                .filter_map(|k| {
                    let m = pending.remove(&k)?;
                    last_sent.insert(k, now);
                    Some(m)
                })
                .collect();
            last_sent.retain(|k, t| pending.contains_key(k) || now.duration_since(*t) < UPDATE_INTERVAL);
            due
        };
        if due.is_empty() {
            return;
        }
        let targets = self.subscribers();
        for m in due {
            send_update(&targets, m);
        }
    }
}

/// Location `UPDATE` coalescing state, keyed by lowercase member name.
#[derive(Default)]
struct PendingUpdates {
    /// When each member's last `UPDATE` went out.
    last_sent: HashMap<String, Instant>,
    /// Updates waiting for their member's interval to pass.
    pending: HashMap<String, mp::RustpttMember>,
}

/// Folds a newer update into a pending one: new points appended (deduplicated by seq and
/// time), and the newest name, session, last seen and health.
fn merge_update(into: &mut mp::RustpttMember, newer: mp::RustpttMember) {
    let seen: HashSet<(u64, i64)> = into.track.iter().map(|f| (f.seq(), f.time_ms())).collect();
    into.track.extend(newer.track.into_iter().filter(|f| !seen.contains(&(f.seq(), f.time_ms()))));
    into.track.sort_by_key(|f| f.time_ms());
    if newer.name.is_some() {
        into.name = newer.name;
    }
    if newer.session.is_some() {
        into.session = newer.session;
    }
    if newer.last_seen_ms.is_some() {
        into.last_seen_ms = newer.last_seen_ms;
    }
    if newer.health.is_some() {
        into.health = newer.health;
    }
}

/// Runs right after a snapshot's last batch is queued. Control `UPDATE`s overtake queued bulk
/// batches, so a login or logout during the drain may have reached the phone before the batch
/// that still names the old session. For every member whose session differs from the one in
/// the snapshot (`sent`: name, session), queue `member(name, current session)` behind the last
/// batch. The client queue is one FIFO, so these arrive after every batch. Done under `world`
/// (with the non-blocking `send`), so a later login or logout publishes its own `UPDATE` after
/// these.
fn reconcile_snapshot(world: &Mutex<World>, locations: &Mutex<LocationStore>, client: &Arc<Client>, sent: &[(String, u32)]) {
    let w = world.lock().unwrap();
    let online: HashMap<String, u32> = w.authed().map(|(c, u)| (u.name.to_lowercase(), c.session)).collect();
    let changed: Vec<(&str, u32)> = sent
        .iter()
        .filter_map(|(name, then)| {
            let now = online.get(&name.to_lowercase()).copied().unwrap_or(0);
            (now != *then).then_some((name.as_str(), now))
        })
        .collect();
    if changed.is_empty() {
        return;
    }
    // Lock order world -> locations.
    let members: Vec<mp::RustpttMember> = {
        let locs = locations.lock().unwrap_or_else(PoisonError::into_inner);
        changed.iter().filter_map(|(name, session)| locs.member(name, *session)).collect()
    };
    debug!(session = client.session, members = members.len(), "location snapshot reconciled");
    for m in members {
        send_update(std::slice::from_ref(client), m);
    }
    drop(w);
}

fn send_update(targets: &[Arc<Client>], member: mp::RustpttMember) {
    let f = frame(
        MsgType::RustpttLocation,
        &mp::RustpttLocation {
            kind: Some(mp::rustptt_location::Kind::Update as i32),
            members: vec![member],
            ..Default::default()
        },
    );
    for c in targets {
        c.send(f.clone());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fix(seq: u64, t: i64) -> mp::RustpttFix {
        mp::RustpttFix { seq: Some(seq), time_ms: Some(t), ..Default::default() }
    }

    #[test]
    fn banned_reason_rounds_the_ban_up_to_whole_minutes() {
        let mins = |secs| banned_reason(Duration::from_secs(secs));
        assert_eq!(mins(300), "登入失敗次數過多，請 5 分鐘後再試");
        assert!(mins(301).contains("請 6 分鐘"));
        assert!(mins(1).contains("請 1 分鐘"));
        assert!(banned_reason(Duration::ZERO).contains("請 1 分鐘"));
    }

    #[test]
    fn merged_update_dedups_points_and_keeps_the_newest_state() {
        let health = |b| Some(mp::RustpttHealth { battery_pct: Some(b), ..Default::default() });
        let mut into = mp::RustpttMember {
            name: Some("hiyoko".into()),
            session: Some(3),
            last_seen_ms: Some(1_000),
            track: vec![fix(1, 100), fix(2, 200)],
            health: health(80),
        };
        let newer = mp::RustpttMember {
            name: Some("Hiyoko".into()),
            session: Some(4),
            last_seen_ms: Some(2_000),
            track: vec![fix(2, 200), fix(3, 300)],
            health: None,
        };
        merge_update(&mut into, newer);
        let pts: Vec<(u64, i64)> = into.track.iter().map(|f| (f.seq(), f.time_ms())).collect();
        assert_eq!(pts, vec![(1, 100), (2, 200), (3, 300)]);
        assert_eq!((into.name(), into.session(), into.last_seen_ms()), ("Hiyoko", 4, 2_000));
        assert_eq!(into.health, health(80)); // no newer health: keep the last one
    }

    fn client(cap: usize) -> (Client, mpsc::Receiver<Out>) {
        let (tx, rx) = mpsc::channel(cap);
        (Client::new(1, "127.0.0.1:1".parse().unwrap(), String::new(), tx, Instant::now()), rx)
    }

    #[tokio::test]
    async fn send_wait_returns_false_when_connection_is_gone() {
        let (c, rx) = client(4);
        assert!(c.send_wait(Bytes::from_static(b"a")).await);
        drop(rx);
        assert!(!c.send_wait(Bytes::from_static(b"b")).await);
    }

    #[tokio::test]
    async fn send_wait_returns_false_when_cancelled_while_waiting() {
        let (c, _rx) = client(4);
        assert!(c.send_wait(Bytes::from_static(b"a")).await);
        assert!(c.send_wait(Bytes::from_static(b"b")).await);
        let c = Arc::new(c);
        let c2 = c.clone();
        let t = tokio::spawn(async move { c2.send_wait(Bytes::from_static(b"c")).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!t.is_finished());
        c.cancel.cancel();
        assert!(!t.await.unwrap());
    }

    #[tokio::test]
    async fn at_most_two_bulk_frames_outstanding_and_queue_full_does_not_disconnect() {
        let (c, mut rx) = client(1);
        let c = Arc::new(c);
        assert!(c.send_wait(Bytes::from_static(b"1")).await);
        let c2 = c.clone();
        // Queue (capacity 1) is full; the second frame waits for room, not for a permit.
        let t2 = tokio::spawn(async move { c2.send_wait(Bytes::from_static(b"2")).await });
        let c3 = c.clone();
        let t3 = tokio::spawn(async move { c3.send_wait(Bytes::from_static(b"3")).await });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!t2.is_finished() && !t3.is_finished());
        let Some(Out::Bulk(f, p1)) = rx.recv().await else { panic!("expected a bulk frame") };
        assert_eq!(&f[..], b"1");
        // Frame 1's permit is still held (not yet written), so only frame 2 can be queued.
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(t2.is_finished() ^ t3.is_finished(), "exactly one more frame fits in the queue");
        assert_eq!(c.bulk.available_permits(), 0);
        drop(p1);
        let Some(Out::Bulk(_, p2)) = rx.recv().await else { panic!("expected a bulk frame") };
        drop(p2);
        let Some(Out::Bulk(_, _p3)) = rx.recv().await else { panic!("expected a bulk frame") };
        assert!(t2.await.unwrap() && t3.await.unwrap());
        assert!(!c.cancel.is_cancelled(), "a full queue must not disconnect the client");
    }

    #[tokio::test]
    async fn control_backlog_over_cap_disconnects() {
        let (c, _rx) = client(1024);
        let mib = Bytes::from(vec![0u8; 1024 * 1024]);
        c.send(mib.clone());
        c.send(mib.clone());
        assert!(!c.cancel.is_cancelled(), "exactly 2 MiB is allowed");
        assert_eq!(c.queue().ctrl_bytes(), OUT_QUEUE_MAX_BYTES);
        c.send(mib);
        assert!(c.cancel.is_cancelled());
        assert_eq!(c.queue().ctrl_bytes(), OUT_QUEUE_MAX_BYTES, "the refused frame is not counted");
    }

    #[tokio::test]
    async fn bulk_frames_do_not_count_toward_control_cap() {
        let (c, _rx) = client(1024);
        let big = Bytes::from(vec![0u8; 1536 * 1024]);
        assert!(c.send_wait(big.clone()).await);
        assert!(c.send_wait(big).await);
        let small = Bytes::from_static(b"small control frame");
        c.send(small.clone());
        assert!(!c.cancel.is_cancelled());
        assert_eq!(c.queue().ctrl_bytes(), small.len());
    }

    #[tokio::test]
    async fn voice_frames_do_not_count_toward_control_cap() {
        let (c, mut rx) = client(1024);
        c.send_voice(Bytes::from_static(b"voice"));
        assert_eq!(c.queue().ctrl_bytes(), 0);
        let out = rx.recv().await.unwrap();
        c.queue().dequeued(&out);
        assert_eq!(c.queue().ctrl_bytes(), 0);
    }

    #[tokio::test]
    async fn voice_beyond_frame_budget_is_dropped_without_disconnect() {
        let (c, mut rx) = client(1024);
        for _ in 0..30 {
            c.send_voice(Bytes::from_static(&[0u8; 100]));
        }
        let mut n = 0;
        while let Ok(Out::Voice(..)) = rx.try_recv() {
            n += 1;
        }
        assert_eq!((n, c.queue().voice_dropped(), c.cancel.is_cancelled()), (25, 5, false));
    }

    #[tokio::test]
    async fn voice_beyond_byte_budget_is_dropped() {
        let (c, mut rx) = client(1024);
        let frame = Bytes::from(vec![0u8; 30 * 1024]);
        assert!(c.send_voice(frame.clone()));
        assert!(c.send_voice(frame.clone()));
        assert!(!c.send_voice(frame), "a third 30 KiB frame exceeds the 64 KiB voice budget");
        let mut n = 0;
        while let Ok(Out::Voice(..)) = rx.try_recv() {
            n += 1;
        }
        assert_eq!((n, c.queue().voice_dropped(), c.cancel.is_cancelled()), (2, 1, false));
    }

    #[tokio::test]
    async fn voice_budget_is_released_when_the_writer_takes_a_frame() {
        let (c, mut rx) = client(1024);
        for _ in 0..VOICE_QUEUE_MAX_FRAMES {
            assert!(c.send_voice(Bytes::from_static(&[0u8; 100])));
        }
        assert!(!c.send_voice(Bytes::from_static(&[0u8; 100])));
        let out = rx.recv().await.unwrap();
        c.queue().dequeued(&out);
        assert!(c.send_voice(Bytes::from_static(&[0u8; 100])), "one frame taken frees one slot");
        assert_eq!(c.queue().voice_dropped(), 1);
    }

    #[tokio::test]
    async fn voice_to_a_closed_connection_is_released_but_not_counted_as_dropped() {
        let (c, rx) = client(1024);
        drop(rx);
        for _ in 0..VOICE_QUEUE_MAX_FRAMES + 5 {
            assert!(!c.send_voice(Bytes::from_static(&[0u8; 100])));
        }
        assert_eq!(c.queue().voice_dropped(), 0);
        assert!(!c.cancel.is_cancelled());
    }

    #[tokio::test]
    async fn voice_dropped_delta_is_the_drops_since_the_previous_call() {
        let (c, _rx) = client(1024);
        for _ in 0..VOICE_QUEUE_MAX_FRAMES + 3 {
            c.send_voice(Bytes::from_static(&[0u8; 100]));
        }
        assert_eq!(c.queue().voice_dropped_delta(), 3);
        assert_eq!(c.queue().voice_dropped_delta(), 0);
        c.send_voice(Bytes::from_static(&[0u8; 100]));
        assert_eq!((c.queue().voice_dropped_delta(), c.queue().voice_dropped()), (1, 4));
    }

    #[tokio::test]
    async fn set_udp_active_reports_only_transitions() {
        let (c, _rx) = client(1024);
        assert!(c.set_udp_active(true));
        assert!(!c.set_udp_active(true));
        assert!(c.set_udp_active(false));
        assert!(!c.set_udp_active(false));
        assert_eq!(c.path_switches(), 2);
    }

    #[tokio::test]
    async fn note_resync_counts_every_resync() {
        let (c, _rx) = client(1024);
        c.note_resync(true);
        c.note_resync(false);
        assert_eq!(c.resyncs(), 2);
    }

    #[tokio::test]
    async fn queued_voice_never_causes_a_control_disconnect() {
        let (c, mut rx) = client(26);
        for _ in 0..40 {
            c.send_voice(Bytes::from_static(&[0u8; 100]));
        }
        let control = Bytes::from_static(b"control frame");
        c.send(control.clone());
        assert!(!c.cancel.is_cancelled());
        let mut found = false;
        while let Ok(out) = rx.try_recv() {
            if let Out::Frame(f) = out {
                found |= f == control;
            }
        }
        assert!(found, "the control frame must be queued behind the voice");
        assert_eq!(c.queue().voice_dropped(), 15);
    }

    #[tokio::test]
    async fn writer_releases_control_budget_as_it_writes() {
        use tokio::io::AsyncReadExt;
        let (c, rx) = client(1024);
        let (ours, mut peer) = tokio::io::duplex(64 * 1024);
        let writer = crate::net::spawn_writer(ours, rx, c.queue());
        let mib = Bytes::from(vec![7u8; 1024 * 1024]);
        c.send(mib.clone());
        c.send(mib.clone());
        let mut got = vec![0u8; 2 * 1024 * 1024];
        tokio::time::timeout(Duration::from_secs(10), peer.read_exact(&mut got)).await.unwrap().unwrap();
        assert!(got.iter().all(|&b| b == 7));
        assert_eq!(c.queue().ctrl_bytes(), 0);
        // Without the writer's release this would make 3 MiB and disconnect.
        c.send(mib);
        assert!(!c.cancel.is_cancelled());
        writer.abort();
    }

    #[tokio::test]
    async fn new_snapshot_task_aborts_the_previous_one() {
        let (c, _rx) = client(4);
        let first = tokio::spawn(std::future::pending::<()>());
        c.set_snapshot_task(first.abort_handle());
        let second = tokio::spawn(std::future::pending::<()>());
        c.set_snapshot_task(second.abort_handle());
        assert!(first.await.unwrap_err().is_cancelled());
        c.abort_snapshot();
        assert!(second.await.unwrap_err().is_cancelled());
    }
}
