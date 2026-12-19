//! Server-side DPDFNet denoising (build feature `denoise`), ported from the C++ server's
//! sharded worker pool:
//!
//! - One worker thread per shard; a speaker always maps to the same shard, so its packets stay in
//!   order and its denoise state needs no lock.
//! - Bounded queue per shard: when full, the oldest non-final packet is dropped, so latency never
//!   snowballs and the network tasks never block.
//! - The model graph is loaded once (~0.1 s) and shared; a new speaker only allocates its own
//!   Opus codecs and recurrent state.
//! - The duplicate/stale guard, 1.5 s utterance reset, model-state reset and the 100 ms CPU-debt
//!   bypass live in rustptt-denoise.

use std::borrow::Cow;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::JoinHandle;

use rustptt_denoise::{DenoiseConfig, Model, Outcome, Speaker, MAX_OPUS_PACKET};
use tokio::net::UdpSocket;
use tracing::{debug, info, warn};

pub use crate::server::DenoiseCounts;
use crate::server::{deliver_voice, Client};
use crate::voice;

const MAX_SHARD_QUEUE: usize = 64;

enum Task {
    Voice { sender: u32, packet: Vec<u8>, last: bool, receivers: Vec<Arc<Client>> },
    EndUtterance(u32),
    Forget(u32),
}

impl Task {
    /// Only non-final voice packets may be dropped under overload: losing a final packet would
    /// leave receivers showing the speaker as talking and the speaker's state mid-utterance.
    fn droppable(&self) -> bool {
        matches!(self, Task::Voice { last: false, .. })
    }
}

#[derive(Default)]
struct Queue {
    tasks: VecDeque<Task>,
    stopping: bool,
}

#[derive(Default)]
struct Shard {
    queue: Mutex<Queue>,
    ready: Condvar,
}

/// Running totals; `take_counts` hands out the part since its previous call.
#[derive(Default)]
struct Counters {
    processed: AtomicU64,
    bypassed: AtomicU64,
    passthrough: AtomicU64,
    overload_dropped: AtomicU64,
}

pub struct DenoisePool {
    shards: Vec<Arc<Shard>>,
    workers: Vec<JoinHandle<()>>,
    counters: Arc<Counters>,
}

impl DenoisePool {
    /// Starts `workers` threads (0 = CPU count clamped to 2..=16) on the shared model (loaded by
    /// the first, ~0.1 s) and blocks until all are ready. Fails if the model fails to load.
    pub fn start(cfg: DenoiseConfig, workers: usize, udp: Arc<UdpSocket>) -> Result<Self, String> {
        let n = match workers {
            0 => std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(2, 16),
            n => n,
        };
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let mut pool = Self { shards: Vec::with_capacity(n), workers: Vec::with_capacity(n), counters: Arc::default() };
        for i in 0..n {
            let shard = Arc::new(Shard::default());
            pool.shards.push(shard.clone());
            let (udp, ready_tx, counters) = (udp.clone(), ready_tx.clone(), pool.counters.clone());
            let handle = std::thread::Builder::new()
                .name(format!("denoise-{i}"))
                .spawn(move || match Model::new(cfg) {
                    Ok(model) => {
                        let _ = ready_tx.send(Ok(()));
                        drop(ready_tx);
                        run(&shard, &model, &udp, &counters);
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                    }
                })
                .map_err(|e| format!("spawning denoise worker: {e}"))?;
            pool.workers.push(handle);
        }
        drop(ready_tx);
        for _ in 0..n {
            ready_rx.recv().map_err(|_| "denoise worker exited during startup".to_string())??;
        }
        info!(
            workers = n,
            bitrate = cfg.bitrate,
            "denoise: DPDFNet loaded"
        );
        Ok(pool)
    }

    /// Packets handled and dropped since the previous call.
    pub fn take_counts(&self) -> DenoiseCounts {
        let c = &self.counters;
        DenoiseCounts {
            processed: c.processed.swap(0, Ordering::Relaxed),
            bypassed: c.bypassed.swap(0, Ordering::Relaxed),
            passthrough: c.passthrough.swap(0, Ordering::Relaxed),
            overload_dropped: c.overload_dropped.swap(0, Ordering::Relaxed),
        }
    }

    /// Queues one client voice packet (legacy format, decrypted) for denoising and delivery.
    pub fn submit(&self, sender: u32, packet: Vec<u8>, last: bool, receivers: Vec<Arc<Client>>) {
        self.push(sender, Task::Voice { sender, packet, last, receivers });
    }

    /// The speaker's utterance ended without being denoised (nobody was listening).
    pub fn end_utterance(&self, session: u32) {
        self.push(session, Task::EndUtterance(session));
    }

    /// The speaker disconnected: free its state.
    pub fn forget(&self, session: u32) {
        self.push(session, Task::Forget(session));
    }

    fn push(&self, session: u32, task: Task) {
        let shard = &self.shards[session as usize % self.shards.len()];
        let mut q = shard.queue.lock().unwrap();
        if q.stopping {
            return;
        }
        while q.tasks.len() >= MAX_SHARD_QUEUE {
            let Some(i) = q.tasks.iter().position(Task::droppable) else { break };
            q.tasks.remove(i);
            self.counters.overload_dropped.fetch_add(1, Ordering::Relaxed);
            debug!(session, "denoise: shard overloaded, dropped oldest voice packet");
        }
        q.tasks.push_back(task);
        drop(q);
        shard.ready.notify_one();
    }
}

impl Drop for DenoisePool {
    fn drop(&mut self) {
        for shard in &self.shards {
            shard.queue.lock().unwrap().stopping = true;
            shard.ready.notify_one();
        }
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
    }
}

fn run(shard: &Shard, model: &Model, udp: &UdpSocket, counters: &Counters) {
    let mut speakers: HashMap<u32, Speaker> = HashMap::new();
    let mut out = vec![0u8; MAX_OPUS_PACKET];
    loop {
        let task = {
            let mut q = shard.queue.lock().unwrap();
            loop {
                if q.stopping {
                    return;
                }
                if let Some(t) = q.tasks.pop_front() {
                    break t;
                }
                q = shard.ready.wait(q).unwrap();
            }
        };
        match task {
            Task::EndUtterance(session) => {
                if let Some(s) = speakers.get_mut(&session) {
                    s.reset_utterance();
                }
            }
            Task::Forget(session) => {
                speakers.remove(&session);
            }
            Task::Voice { sender, packet, last, receivers } => {
                let forward = denoise_packet(model, &mut speakers, counters, sender, &packet, &mut out);
                if last {
                    if let Some(s) = speakers.get_mut(&sender) {
                        s.reset_utterance();
                    }
                }
                if let Some(pkt) = forward {
                    let relayed = voice::relay(&pkt, 0, sender);
                    for r in receivers.iter().filter(|r| !r.cancel.is_cancelled()) {
                        deliver_voice(udp, r, &relayed);
                    }
                }
            }
        }
    }
}

/// What to forward for one client voice packet: the denoised packet; the original one (an empty
/// final packet, undecodable audio, or no speaker state); or nothing (duplicate or stale).
fn denoise_packet<'a>(
    model: &Model,
    speakers: &mut HashMap<u32, Speaker>,
    counters: &Counters,
    sender: u32,
    packet: &'a [u8],
    out: &mut [u8],
) -> Option<Cow<'a, [u8]>> {
    let Some(p) = voice::parse_opus(packet) else { return Some(Cow::Borrowed(packet)) };
    if p.opus.is_empty() {
        return Some(Cow::Borrowed(packet));
    }
    let speaker = match speakers.entry(sender) {
        Entry::Occupied(e) => e.into_mut(),
        Entry::Vacant(e) => match model.speaker() {
            Ok(s) => e.insert(s),
            Err(err) => {
                warn!(session = sender, "denoise: speaker init failed, relaying raw: {err}");
                return Some(Cow::Borrowed(packet));
            }
        },
    };
    let bypassed_before = speaker.bypassed_packets();
    match speaker.process(p.seq, p.opus, out) {
        Outcome::Encoded(n) => {
            counters.processed.fetch_add(1, Ordering::Relaxed);
            // Approximate: a packet whose utterance reset inside `process` is not counted.
            if speaker.bypassed_packets() > bypassed_before {
                counters.bypassed.fetch_add(1, Ordering::Relaxed);
            }
            Some(Cow::Owned(voice::replace_opus(&p, &out[..n])))
        }
        Outcome::Drop => None,
        Outcome::Passthrough => {
            counters.passthrough.fetch_add(1, Ordering::Relaxed);
            Some(Cow::Borrowed(packet))
        }
    }
}
