//! Delivery of relayed voice to one receiver: encrypted UDP when that receiver's UDP is proven,
//! otherwise the TCP tunnel; plus the terminator resend over UDP. Also the UDP copies of floor
//! messages (UDP only; their TCP copy goes on the control stream).
//!
//! Terminator resend: a terminator relayed to a receiver over UDP is sent twice more, 20 ms and
//! 40 ms later, by one timer thread. It is re-encrypted at send time (the receiver's OCB state
//! rejects a replayed datagram), so its nonce follows every packet sent before it and nothing
//! else waits for it. Resends are made after the denoiser, from the packet it already produced:
//! the denoiser never sees them. Never over the TCP tunnel (TCP does not lose the original).

use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;
use tracing::warn;

use crate::proto::tunnel_frame;
use crate::server::Client;

/// Delays of the extra copies of a terminator sent over UDP.
pub const TERMINATOR_RESENDS: [Duration; 2] = [Duration::from_millis(20), Duration::from_millis(40)];
/// Pending resends beyond this are skipped (never reached in practice: one terminator per spurt).
const MAX_PENDING: usize = 4096;

struct Item {
    due: Instant,
    order: u64,
    to: Weak<Client>,
    packet: Arc<[u8]>,
}

impl PartialEq for Item {
    fn eq(&self, other: &Self) -> bool {
        (self.due, self.order) == (other.due, other.order)
    }
}
impl Eq for Item {}
impl PartialOrd for Item {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Item {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        (self.due, self.order).cmp(&(other.due, other.order))
    }
}

#[derive(Default)]
struct Queue {
    heap: BinaryHeap<Reverse<Item>>,
    next_order: u64,
    stopping: bool,
}

#[derive(Default)]
struct Shared {
    queue: Mutex<Queue>,
    ready: Condvar,
}

/// The UDP socket plus the resend timer; shared by the router and the denoise workers.
pub struct VoiceOut {
    pub udp: Arc<UdpSocket>,
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl VoiceOut {
    pub fn new(udp: Arc<UdpSocket>) -> Self {
        let shared = Arc::new(Shared::default());
        let thread = {
            let (shared, udp) = (shared.clone(), udp.clone());
            std::thread::Builder::new()
                .name("voice-resend".into())
                .spawn(move || run(&shared, &udp))
                .map_err(|e| warn!("terminator resend disabled: {e}"))
                .ok()
        };
        Self { udp, shared, thread }
    }

    /// Sends a relayed voice packet (server-to-client legacy format) to one receiver. Safe to
    /// call from any thread. Returns true if it went over UDP.
    pub fn deliver(&self, to: &Arc<Client>, packet: &[u8], terminator: bool) -> bool {
        if let Some(addr) = to.udp_target() {
            let enc = to.crypt.lock().unwrap().encrypt(packet);
            let _ = self.udp.try_send_to(&enc, addr);
            if terminator {
                self.schedule(to, packet, Instant::now(), &TERMINATOR_RESENDS);
            }
            return true;
        }
        to.send_voice(tunnel_frame(packet));
        false
    }

    /// Sends a server-to-client datagram that is not relayed voice (a floor message) over UDP
    /// only, when the receiver's UDP is proven; then again after each of `resends`. Returns
    /// true if it went out. Never over the TCP tunnel: the caller sends the TCP copy itself.
    pub fn send_datagram(&self, to: &Arc<Client>, packet: &[u8], resends: &[Duration]) -> bool {
        let Some(addr) = to.udp_target() else { return false };
        let enc = to.crypt.lock().unwrap().encrypt(packet);
        let _ = self.udp.try_send_to(&enc, addr);
        if !resends.is_empty() {
            self.schedule(to, packet, Instant::now(), resends);
        }
        true
    }

    fn schedule(&self, to: &Arc<Client>, packet: &[u8], now: Instant, delays: &[Duration]) {
        if self.thread.is_none() {
            return;
        }
        let packet: Arc<[u8]> = packet.into();
        let mut q = self.shared.queue.lock().unwrap_or_else(PoisonError::into_inner);
        if q.stopping || q.heap.len() + delays.len() > MAX_PENDING {
            return;
        }
        for &d in delays {
            let order = q.next_order;
            q.next_order += 1;
            q.heap.push(Reverse(Item { due: now + d, order, to: Arc::downgrade(to), packet: packet.clone() }));
        }
        drop(q);
        self.shared.ready.notify_one();
    }

    /// Resends still waiting (for tests).
    pub fn pending_resends(&self) -> usize {
        self.shared.queue.lock().unwrap_or_else(PoisonError::into_inner).heap.len()
    }
}

impl Drop for VoiceOut {
    fn drop(&mut self) {
        self.shared.queue.lock().unwrap_or_else(PoisonError::into_inner).stopping = true;
        self.shared.ready.notify_one();
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

fn run(shared: &Shared, udp: &UdpSocket) {
    let mut q = shared.queue.lock().unwrap_or_else(PoisonError::into_inner);
    loop {
        if q.stopping {
            return;
        }
        let now = Instant::now();
        match q.heap.peek().map(|Reverse(i)| i.due) {
            Some(due) if due <= now => {
                let Reverse(item) = q.heap.pop().expect("peeked");
                drop(q);
                resend(udp, &item);
                q = shared.queue.lock().unwrap_or_else(PoisonError::into_inner);
            }
            Some(due) => {
                q = shared.ready.wait_timeout(q, due - now).unwrap_or_else(PoisonError::into_inner).0;
            }
            None => {
                q = shared.ready.wait(q).unwrap_or_else(PoisonError::into_inner);
            }
        }
    }
}

/// One extra copy, over UDP only: skipped if the receiver is gone or has no UDP address.
fn resend(udp: &UdpSocket, item: &Item) {
    let Some(to) = item.to.upgrade() else { return };
    if to.cancel.is_cancelled() || !to.udp_active.load(Ordering::Relaxed) {
        return;
    }
    let Some(addr) = *to.udp_addr.lock().unwrap() else { return };
    let enc = to.crypt.lock().unwrap().encrypt(&item.packet);
    let _ = udp.try_send_to(&enc, addr);
}
