//! Feeds the systemd watchdog only while the server is really working: the world lock can be
//! taken in time and the UDP loop is still turning. A hung server stops pinging and systemd
//! kills and restarts it (`WatchdogSec=` in the unit).

use crate::sdnotify;
use crate::server::{Server, World};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};
use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;
use tracing::warn;

/// How long the check may wait for the world lock before calling the server hung.
pub const WORLD_LOCK_BUDGET: Duration = Duration::from_secs(2);

struct Health {
    world_ok: bool,
    udp_ok: bool,
    beat: u64,
}

/// Whether `world` can be taken within the budget. Polls with `try_lock` and times itself, so it
/// neither needs the tokio timer (a worker blocked on the same lock can stall timers) nor leaves
/// a thread stuck on a lock that never frees.
fn world_lock_free(world: &Mutex<World>, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        match world.try_lock() {
            Ok(_) | Err(TryLockError::Poisoned(_)) => return true,
            Err(TryLockError::WouldBlock) if Instant::now() >= deadline => return false,
            Err(TryLockError::WouldBlock) => std::thread::sleep(Duration::from_millis(5)),
        }
    }
}

async fn check(server: &Arc<Server>, prev_beat: u64) -> Health {
    let world = server.world.clone();
    // On the blocking pool, so waiting for the lock never stalls an async worker.
    let probe = tokio::task::spawn_blocking(move || world_lock_free(&world, WORLD_LOCK_BUDGET));
    let world_ok = matches!(probe.await, Ok(true));
    let beat = server.udp_beat.load(Ordering::Relaxed);
    Health { world_ok, udp_ok: beat != prev_beat, beat }
}

/// One liveness check: healthy when the world lock is free within [`WORLD_LOCK_BUDGET`] and the
/// UDP loop has beaten since `prev_beat`. Returns the beat to pass to the next check.
pub async fn check_once(server: &Arc<Server>, prev_beat: u64) -> (bool, u64) {
    let h = check(server, prev_beat).await;
    (h.world_ok && h.udp_ok, h.beat)
}

/// Sends `WATCHDOG=1` to systemd every `every` while the server is healthy.
pub async fn run(server: Arc<Server>, every: Duration, shutdown: CancellationToken) {
    run_with(server, every, shutdown, |state| {
        if let Err(e) = sdnotify::notify(state) {
            warn!("sd_notify {state} failed: {e}");
        }
    })
    .await
}

/// [`run`] with the notification sink passed in (tests). `every` must exceed the UDP beat
/// period (5 s) for a healthy server to pass every check; systemd gives 10 s.
///
/// Once `shutdown` fires the UDP loop stops beating, but the stop itself is bounded by `main`,
/// so this keeps pinging unconditionally and never returns: dropping the runtime ends it.
pub async fn run_with<F: FnMut(&str)>(server: Arc<Server>, every: Duration, shutdown: CancellationToken, mut send: F) {
    // First check after one period: the UDP loop has beaten by then.
    let mut tick = tokio::time::interval_at(tokio::time::Instant::now() + every, every);
    tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut prev_beat = 0;
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            _ = tick.tick() => {
                let h = check(&server, prev_beat).await;
                prev_beat = h.beat;
                if h.world_ok && h.udp_ok {
                    send("WATCHDOG=1");
                } else {
                    warn!(
                        world_lock = if h.world_ok { "ok" } else { "stuck" },
                        udp_loop = if h.udp_ok { "ok" } else { "stuck" },
                        "watchdog: server looks hung; withholding the systemd ping"
                    );
                }
            }
        }
    }
    // systemd stops enforcing the watchdog after STOPPING=1 anyway; these pings only make sure a
    // clean stop is never mistaken for a hang.
    loop {
        send("WATCHDOG=1");
        tick.tick().await;
    }
}
