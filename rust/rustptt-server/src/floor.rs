//! Per-channel floor arbiter (RustpttFloor: TCP type 103, and the same bytes in UDP type 5): the
//! server is the single judge of who may talk in a channel. Pure state machine; the caller
//! supplies the time and turns the returned [`Action`]s into frames (see `World::emit_floor`).
//!
//! Only normal channel talk (voice target 0) goes through the arbiter; whispers, loopback and
//! other targets are unchanged. Only an explicit REQUEST gets the floor (there is no fallback
//! for clients without floor control): voice from a session that does not hold the floor is
//! never relayed, apart from the releasing holder's own packets still in flight.
//!
//! Floor messages travel on TCP and UDP at once, so every copy may arrive twice and out of
//! order. Hence: a REQUEST whose `request_id` was already answered gets the same answer again
//! and is never re-arbitrated; a RELEASE frees the floor only if it names the holder's granted
//! `request_id`; and every state change of a channel carries the next value of that channel's
//! `seq`, so a client can drop a TAKEN / IDLE / REVOKED older than what it already applied.

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// The holder sent no voice this long after GRANTED: REVOKED "silence". Clients send an
/// explicit RELEASE, so the silence timers are only a dead-man for a holder that crashed or
/// lost its link (a talking client sends ~50 packets/s, no DTX).
pub const GRANT_SILENCE: Duration = Duration::from_millis(5000);
/// The holder sent no voice this long after its last voice packet: REVOKED "silence".
pub const VOICE_SILENCE: Duration = Duration::from_millis(3000);
/// Hard limit on one hold: REVOKED "tot" (the client's own TOT is 60 s).
pub const MAX_HOLD: Duration = Duration::from_secs(65);
/// A non-holder's packets closer together than this are one spurt (one DENIED per spurt).
pub const SPURT_GAP: Duration = Duration::from_millis(1000);
/// After a release, the old holder's voice still in flight (UDP voice can arrive after the
/// TCP RELEASE) is relayed while the floor is free, but never takes the floor again.
pub const RELEASE_TAIL: Duration = Duration::from_millis(500);

pub const REASON_BUSY: &str = "busy";
/// DENIED for voice while the floor is free: the sender never sent REQUEST.
pub const REASON_NO_FLOOR: &str = "no_floor";
pub const REASON_SILENCE: &str = "silence";
pub const REASON_MOVED: &str = "moved";
pub const REASON_TOT: &str = "tot";

/// One message the server must send. Recipients are resolved by the caller from the channel's
/// current members. `seq` is the channel's floor sequence number: GRANTED and its TAKEN share
/// the value of that grant, IDLE and REVOKED each take a new one, and DENIED carries the
/// current one (it changes nothing).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Action {
    /// To `to`: you hold the floor of `channel`.
    Granted { to: u32, channel: u32, request_id: Option<u32>, seq: u32 },
    /// To `to`: you may not talk; `holder` holds the floor of `channel` (`None`: nobody, the
    /// floor was never requested).
    Denied { to: u32, channel: u32, request_id: Option<u32>, holder: Option<u32>, reason: &'static str, seq: u32 },
    /// To every member of `channel` except `holder`: `holder` now holds the floor.
    Taken { channel: u32, holder: u32, seq: u32 },
    /// To every member of `channel`: the floor is free; `holder` just released it.
    Idle { channel: u32, holder: u32, seq: u32 },
    /// To `to` (the holder): the floor was taken away.
    Revoked { to: u32, channel: u32, reason: &'static str, seq: u32 },
}

/// What a REQUEST produced.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Requested {
    /// A new request, arbitrated: send these.
    Fresh(Vec<Action>),
    /// A copy of a request already answered: resend this answer to the requester only (on the
    /// path the copy came by), or nothing when the grant it answered is over.
    Duplicate(Option<Action>),
}

#[derive(Clone, Debug)]
struct Hold {
    session: u32,
    request_id: Option<u32>,
    granted_at: Instant,
    /// Last non-terminator voice packet since GRANTED (`None`: the holder has not spoken yet).
    last_voice_at: Option<Instant>,
}

/// Floor state of every channel.
#[derive(Default, Debug)]
pub struct Floors {
    holds: HashMap<u32, Hold>,
    /// Channel -> (session that just released, when).
    tails: HashMap<u32, (u32, Instant)>,
    /// Non-holder session -> its last dropped packet, while its spurt has been DENIED.
    denied: HashMap<u32, Instant>,
    /// Channel -> its last floor sequence number (never reset while the server runs).
    seqs: HashMap<u32, u32>,
    /// Session -> its last answered REQUEST (request_id and the GRANTED or DENIED sent).
    answers: HashMap<u32, (u32, Action)>,
}

impl Floors {
    /// The holder of `channel`, if any.
    pub fn holder(&self, channel: u32) -> Option<u32> {
        self.holds.get(&channel).map(|h| h.session)
    }

    /// The current floor sequence number of `channel` (for the snapshot).
    pub fn seq(&self, channel: u32) -> u32 {
        self.seqs.get(&channel).copied().unwrap_or(0)
    }

    fn next_seq(&mut self, channel: u32) -> u32 {
        let s = self.seqs.entry(channel).or_insert(0);
        *s = s.wrapping_add(1);
        *s
    }

    fn grant(&mut self, channel: u32, session: u32, request_id: Option<u32>, now: Instant) -> u32 {
        // A tail is kept: the previous holder's voice still in flight is dropped silently.
        self.holds.insert(channel, Hold { session, request_id, granted_at: now, last_voice_at: None });
        self.denied.remove(&session);
        self.next_seq(channel)
    }

    fn release(&mut self, channel: u32, session: u32, now: Instant) -> Action {
        self.holds.remove(&channel);
        self.tails.insert(channel, (session, now));
        Action::Idle { channel, holder: session, seq: self.next_seq(channel) }
    }

    fn revoke(&mut self, channel: u32, session: u32, reason: &'static str) -> Action {
        Action::Revoked { to: session, channel, reason, seq: self.next_seq(channel) }
    }

    fn in_tail(&self, channel: u32, session: u32, now: Instant) -> bool {
        matches!(self.tails.get(&channel), Some(&(s, at)) if s == session && now.duration_since(at) < RELEASE_TAIL)
    }

    /// REQUEST from `session`, a member of `channel`.
    pub fn request(&mut self, channel: u32, session: u32, request_id: Option<u32>, now: Instant) -> Requested {
        if let Some(id) = request_id {
            if let Some((answered, answer)) = self.answers.get(&session) {
                if *answered == id {
                    let again = match answer {
                        // Only while that grant still stands: a GRANTED for a floor already
                        // released or revoked would start a talk nobody relays.
                        Action::Granted { channel: c, .. } => {
                            matches!(self.holds.get(c), Some(h) if h.session == session && h.request_id == request_id)
                                .then(|| answer.clone())
                        }
                        _ => Some(answer.clone()),
                    };
                    return Requested::Duplicate(again);
                }
            }
        }
        let out = match self.holds.get(&channel) {
            Some(h) if h.session != session => {
                let holder = h.session;
                vec![Action::Denied {
                    to: session,
                    channel,
                    request_id,
                    holder: Some(holder),
                    reason: REASON_BUSY,
                    seq: self.seq(channel),
                }]
            }
            // Free, or a new press by the holder (its RELEASE was lost): a fresh grant.
            _ => {
                let seq = self.grant(channel, session, request_id, now);
                vec![Action::Granted { to: session, channel, request_id, seq }, Action::Taken {
                    channel,
                    holder: session,
                    seq,
                }]
            }
        };
        if let Some(id) = request_id {
            self.answers.insert(session, (id, out[0].clone()));
        }
        Requested::Fresh(out)
    }

    /// RELEASE from `session`. Frees the floor only if `session` holds it under the same
    /// `request_id` (a late RELEASE of an older press never frees a newer grant); anything
    /// else, a repeated RELEASE included, is a no-op.
    pub fn release_request(&mut self, channel: u32, session: u32, request_id: Option<u32>, now: Instant) -> Vec<Action> {
        match self.holds.get(&channel) {
            Some(h) if h.session == session && h.request_id == request_id => vec![self.release(channel, session, now)],
            _ => vec![],
        }
    }

    /// One target-0 voice packet from `session` in `channel`. Returns whether to relay it,
    /// and what to send.
    pub fn voice(&mut self, channel: u32, session: u32, terminator: bool, now: Instant) -> (bool, Vec<Action>) {
        match self.holds.get_mut(&channel) {
            Some(h) if h.session == session => {
                if !terminator {
                    h.last_voice_at = Some(now);
                    (true, vec![])
                } else if h.last_voice_at.is_some() {
                    // Relayed first by the caller; then the floor is free.
                    (true, vec![self.release(channel, session, now)])
                } else {
                    // A terminator before any voice of this hold is the previous spurt's, late
                    // in the client's send queue: it must not free the new floor.
                    (false, vec![])
                }
            }
            Some(h) => {
                let holder = h.session;
                if self.in_tail(channel, session, now) {
                    return (false, vec![]);
                }
                (false, self.deny_spurt(channel, session, terminator, Some(holder), REASON_BUSY, now))
            }
            None => {
                if self.in_tail(channel, session, now) {
                    // The releasing holder's last packets (its RELEASE overtook them).
                    if terminator {
                        self.tails.remove(&channel);
                    }
                    return (true, vec![]);
                }
                (false, self.deny_spurt(channel, session, terminator, None, REASON_NO_FLOOR, now))
            }
        }
    }

    /// Dropped voice from a non-holder: DENIED once per spurt (not for a final packet).
    fn deny_spurt(
        &mut self,
        channel: u32,
        session: u32,
        terminator: bool,
        holder: Option<u32>,
        reason: &'static str,
        now: Instant,
    ) -> Vec<Action> {
        let fresh = !matches!(self.denied.get(&session), Some(&at) if now.duration_since(at) < SPURT_GAP);
        if terminator {
            self.denied.remove(&session);
            return vec![];
        }
        self.denied.insert(session, now);
        if fresh {
            vec![Action::Denied { to: session, channel, request_id: None, holder, reason, seq: self.seq(channel) }]
        } else {
            vec![]
        }
    }

    /// `session` left `channel`: it moved (`connected`) or disconnected.
    pub fn leave(&mut self, channel: u32, session: u32, connected: bool, now: Instant) -> Vec<Action> {
        if !connected {
            self.denied.remove(&session);
            self.answers.remove(&session);
        }
        if matches!(self.tails.get(&channel), Some(&(s, _)) if s == session) {
            self.tails.remove(&channel);
        }
        match self.holds.get(&channel) {
            Some(h) if h.session == session => {
                let revoked = connected.then(|| self.revoke(channel, session, REASON_MOVED));
                let idle = self.release(channel, session, now);
                self.tails.remove(&channel);
                revoked.into_iter().chain([idle]).collect()
            }
            _ => vec![],
        }
    }

    /// Timeouts: call often (every 100 ms).
    pub fn tick(&mut self, now: Instant) -> Vec<Action> {
        let expired: Vec<(u32, u32, &'static str)> = self
            .holds
            .iter()
            .filter_map(|(&channel, h)| {
                let reason = if now.duration_since(h.granted_at) >= MAX_HOLD {
                    REASON_TOT
                } else {
                    match h.last_voice_at {
                        None if now.duration_since(h.granted_at) >= GRANT_SILENCE => REASON_SILENCE,
                        Some(at) if now.duration_since(at) >= VOICE_SILENCE => REASON_SILENCE,
                        _ => return None,
                    }
                };
                Some((channel, h.session, reason))
            })
            .collect();
        let mut out = Vec::with_capacity(expired.len() * 2);
        for (channel, session, reason) in expired {
            out.push(self.revoke(channel, session, reason));
            out.push(self.release(channel, session, now));
        }
        self.denied.retain(|_, at| now.duration_since(*at) < SPURT_GAP);
        self.tails.retain(|_, (_, at)| now.duration_since(*at) < RELEASE_TAIL);
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CH: u32 = 7;

    fn t0() -> Instant {
        Instant::now()
    }

    fn ms(t: Instant, n: u64) -> Instant {
        t + Duration::from_millis(n)
    }

    /// A REQUEST that must be fresh (not a duplicate).
    fn req(f: &mut Floors, channel: u32, session: u32, request_id: Option<u32>, now: Instant) -> Vec<Action> {
        match f.request(channel, session, request_id, now) {
            Requested::Fresh(a) => a,
            d => panic!("expected a fresh request, got {d:?}"),
        }
    }

    /// The actions with every `seq` set to 0 (for the tests that are not about ordering).
    fn z(v: Vec<Action>) -> Vec<Action> {
        v.into_iter()
            .map(|mut a| {
                match &mut a {
                    Action::Granted { seq, .. }
                    | Action::Denied { seq, .. }
                    | Action::Taken { seq, .. }
                    | Action::Idle { seq, .. }
                    | Action::Revoked { seq, .. } => *seq = 0,
                }
                a
            })
            .collect()
    }

    fn zv((relay, v): (bool, Vec<Action>)) -> (bool, Vec<Action>) {
        (relay, z(v))
    }

    #[test]
    fn simultaneous_requests_grant_exactly_one() {
        let (mut f, t) = (Floors::default(), t0());
        let a = req(&mut f, CH, 1, Some(10), t);
        let b = req(&mut f, CH, 2, Some(20), t);
        assert_eq!(z(a), vec![
            Action::Granted { to: 1, channel: CH, request_id: Some(10), seq: 0 },
            Action::Taken { channel: CH, holder: 1, seq: 0 }
        ]);
        assert_eq!(z(b), vec![Action::Denied {
            to: 2,
            channel: CH,
            request_id: Some(20),
            holder: Some(1),
            reason: REASON_BUSY, seq: 0 }]);
        assert_eq!(f.holder(CH), Some(1));
    }

    #[test]
    fn channels_are_independent() {
        let (mut f, t) = (Floors::default(), t0());
        req(&mut f, 1, 1, None, t);
        let b = req(&mut f, 2, 2, None, t);
        assert!(matches!(b[0], Action::Granted { to: 2, .. }));
    }

    #[test]
    fn holder_re_request_is_granted_again() {
        let (mut f, t) = (Floors::default(), t0());
        req(&mut f, CH, 1, Some(1), t);
        let again = req(&mut f, CH, 1, Some(2), ms(t, 4900));
        assert!(matches!(again[0], Action::Granted { to: 1, request_id: Some(2), .. }));
        // The new grant restarts the 5 s silence timer.
        assert!(f.tick(ms(t, 5500)).is_empty());
    }

    #[test]
    fn voice_without_request_is_dropped_and_denied_no_floor() {
        let (mut f, t) = (Floors::default(), t0());
        let no_floor = Action::Denied { to: 1, channel: CH, request_id: None, holder: None, reason: REASON_NO_FLOOR, seq: 0 };
        assert_eq!(f.voice(CH, 1, false, t), (false, vec![no_floor.clone()]));
        assert_eq!(f.voice(CH, 1, false, ms(t, 20)), (false, vec![]));
        assert_eq!(f.holder(CH), None, "voice never takes the floor");
        assert_eq!(f.voice(CH, 1, true, ms(t, 40)), (false, vec![]));
        assert_eq!(f.voice(CH, 1, false, ms(t, 100)), (false, vec![no_floor]));
        // Someone else can still REQUEST it.
        assert!(matches!(req(&mut f, CH, 2, None, ms(t, 120))[0], Action::Granted { to: 2, .. }));
    }

    #[test]
    fn non_holder_voice_is_dropped_and_denied_once_per_spurt() {
        let (mut f, t) = (Floors::default(), t0());
        req(&mut f, CH, 1, None, t);
        f.voice(CH, 1, false, t);
        let first = f.voice(CH, 2, false, ms(t, 10));
        let busy = Action::Denied { to: 2, channel: CH, request_id: None, holder: Some(1), reason: REASON_BUSY, seq: 0 };
        assert_eq!(zv(first), (false, vec![busy]));
        assert_eq!(f.voice(CH, 2, false, ms(t, 30)), (false, vec![]));
        assert_eq!(f.voice(CH, 2, true, ms(t, 50)), (false, vec![]));
        // A new spurt after its terminator is denied again.
        assert!(matches!(f.voice(CH, 2, false, ms(t, 200)).1[..], [Action::Denied { .. }]));
        // ... and so is one after a gap without a terminator.
        f.voice(CH, 1, false, ms(t, 1000));
        assert!(matches!(f.voice(CH, 2, false, ms(t, 1300)).1[..], [Action::Denied { .. }]));
        assert_eq!(f.holder(CH), Some(1));
    }

    #[test]
    fn release_by_the_holder_goes_idle() {
        let (mut f, t) = (Floors::default(), t0());
        req(&mut f, CH, 1, None, t);
        assert_eq!(f.release_request(CH, 2, None, t), vec![]);
        assert_eq!(z(f.release_request(CH, 1, None, t)), vec![Action::Idle { channel: CH, holder: 1, seq: 0 }]);
        assert_eq!(f.holder(CH), None);
        assert_eq!(f.release_request(CH, 1, None, t), vec![]);
    }

    #[test]
    fn holder_terminator_is_relayed_then_goes_idle() {
        let (mut f, t) = (Floors::default(), t0());
        req(&mut f, CH, 1, None, t);
        f.voice(CH, 1, false, t);
        assert_eq!(zv(f.voice(CH, 1, true, ms(t, 20))), (true, vec![Action::Idle { channel: CH, holder: 1, seq: 0 }]));
        assert_eq!(f.holder(CH), None);
        // The RELEASE that follows the terminator is a no-op, also once someone else holds it.
        req(&mut f, CH, 2, None, ms(t, 30));
        assert_eq!(f.release_request(CH, 1, None, ms(t, 40)), vec![]);
        assert_eq!(f.holder(CH), Some(2));
    }

    #[test]
    fn late_terminator_before_any_voice_does_not_release_a_new_grant() {
        let (mut f, t) = (Floors::default(), t0());
        req(&mut f, CH, 1, None, t);
        // The previous spurt's terminator arrives after the new GRANTED: dropped, floor kept.
        assert_eq!(f.voice(CH, 1, true, ms(t, 10)), (false, vec![]));
        assert_eq!(f.holder(CH), Some(1));
        // It does not count as voice for the dead-man timer either.
        assert!(matches!(f.tick(ms(t, 5000))[..], [Action::Revoked { to: 1, reason: REASON_SILENCE, .. }, _]));
        // Once the holder has spoken, its terminator releases as before.
        req(&mut f, CH, 1, None, ms(t, 6000));
        f.voice(CH, 1, false, ms(t, 6020));
        assert_eq!(zv(f.voice(CH, 1, true, ms(t, 6040))), (true, vec![Action::Idle { channel: CH, holder: 1, seq: 0 }]));
        assert_eq!(f.holder(CH), None);
    }

    #[test]
    fn voice_in_flight_after_release_does_not_retake_the_floor() {
        let (mut f, t) = (Floors::default(), t0());
        req(&mut f, CH, 1, None, t);
        f.voice(CH, 1, false, t);
        f.release_request(CH, 1, None, ms(t, 10)); // RELEASE overtook the last UDP packets
        assert_eq!(f.voice(CH, 1, false, ms(t, 20)), (true, vec![]));
        assert_eq!(f.voice(CH, 1, true, ms(t, 40)), (true, vec![]));
        assert_eq!(f.holder(CH), None);
        // Someone else takes the floor during the tail: the old holder's tail is dropped silently.
        f.release_request(CH, 1, None, ms(t, 50));
        req(&mut f, CH, 1, None, ms(t, 50));
        f.release_request(CH, 1, None, ms(t, 60));
        req(&mut f, CH, 2, None, ms(t, 70));
        assert_eq!(f.voice(CH, 1, false, ms(t, 80)), (false, vec![]));
        // After the tail, voice from the old holder on a free floor is dropped (no_floor).
        let (mut g, t) = (Floors::default(), t0());
        req(&mut g, CH, 1, None, t);
        g.release_request(CH, 1, None, t);
        let (relay, a) = g.voice(CH, 1, false, ms(t, 600));
        assert!(!relay);
        assert!(matches!(a[..], [Action::Denied { holder: None, reason: REASON_NO_FLOOR, .. }]));
        assert_eq!(g.holder(CH), None);
    }

    #[test]
    fn lone_terminator_on_a_free_floor_is_dropped_silently() {
        let (mut f, t) = (Floors::default(), t0());
        assert_eq!(f.voice(CH, 1, true, t), (false, vec![]));
        assert_eq!(f.holder(CH), None);
    }

    #[test]
    fn no_voice_within_5s_of_granted_is_revoked() {
        let (mut f, t) = (Floors::default(), t0());
        req(&mut f, CH, 1, None, t);
        assert!(f.tick(ms(t, 4999)).is_empty());
        assert_eq!(z(f.tick(ms(t, 5000))), vec![
            Action::Revoked { to: 1, channel: CH, reason: REASON_SILENCE, seq: 0 },
            Action::Idle { channel: CH, holder: 1, seq: 0 }
        ]);
        assert_eq!(f.holder(CH), None);
        assert!(f.tick(ms(t, 6000)).is_empty());
    }

    #[test]
    fn silence_of_3s_after_last_voice_is_revoked() {
        let (mut f, t) = (Floors::default(), t0());
        req(&mut f, CH, 1, None, t);
        f.voice(CH, 1, false, ms(t, 100));
        f.voice(CH, 1, false, ms(t, 4000));
        assert!(f.tick(ms(t, 6999)).is_empty());
        assert_eq!(z(f.tick(ms(t, 7000)))[0], Action::Revoked { to: 1, channel: CH, reason: REASON_SILENCE, seq: 0 });
    }

    #[test]
    fn holding_65s_is_revoked_tot() {
        let (mut f, t) = (Floors::default(), t0());
        req(&mut f, CH, 1, None, t);
        let mut now = t;
        for i in 1..=3249u64 {
            now = ms(t, i * 20);
            f.voice(CH, 1, false, now);
            assert!(f.tick(now).is_empty(), "revoked early at {} ms", i * 20);
        }
        now += Duration::from_millis(20);
        f.voice(CH, 1, false, now);
        assert_eq!(z(f.tick(now)), vec![
            Action::Revoked { to: 1, channel: CH, reason: REASON_TOT, seq: 0 },
            Action::Idle { channel: CH, holder: 1, seq: 0 }
        ]);
    }

    #[test]
    fn holder_moving_away_is_revoked_moved() {
        let (mut f, t) = (Floors::default(), t0());
        req(&mut f, CH, 1, None, t);
        assert_eq!(f.leave(CH, 2, true, t), vec![]);
        assert_eq!(z(f.leave(CH, 1, true, t)), vec![
            Action::Revoked { to: 1, channel: CH, reason: REASON_MOVED, seq: 0 },
            Action::Idle { channel: CH, holder: 1, seq: 0 }
        ]);
        assert_eq!(f.holder(CH), None);
    }

    #[test]
    fn holder_disconnecting_goes_idle_without_revoked() {
        let (mut f, t) = (Floors::default(), t0());
        req(&mut f, CH, 1, None, t);
        assert_eq!(f.voice(CH, 1, false, t), (true, vec![]));
        assert_eq!(z(f.leave(CH, 1, false, ms(t, 10))), vec![Action::Idle { channel: CH, holder: 1, seq: 0 }]);
        assert_eq!(f.holder(CH), None);
        // The next talker gets it at once.
        assert!(matches!(req(&mut f, CH, 2, None, ms(t, 20))[0], Action::Granted { to: 2, .. }));
    }

    #[test]
    fn duplicate_request_gets_the_same_answer_without_re_arbitration() {
        let (mut f, t) = (Floors::default(), t0());
        let granted = Action::Granted { to: 1, channel: CH, request_id: Some(5), seq: 1 };
        assert_eq!(req(&mut f, CH, 1, Some(5), t), vec![granted.clone(), Action::Taken {
            channel: CH,
            holder: 1,
            seq: 1
        }]);
        // The UDP copy (or the TCP one, whichever came second): the same GRANTED, no TAKEN,
        // no new seq, the grant timer is not restarted.
        assert_eq!(f.request(CH, 1, Some(5), ms(t, 300)), Requested::Duplicate(Some(granted.clone())));
        assert_eq!(f.seq(CH), 1);
        assert!(matches!(f.tick(ms(t, 5000))[..], [Action::Revoked { .. }, Action::Idle { .. }]));
        // After the grant is over, a late copy gets nothing (and never a new grant).
        assert_eq!(f.request(CH, 1, Some(5), ms(t, 5100)), Requested::Duplicate(None));
        assert_eq!(f.holder(CH), None);

        // DENIED is repeated as it was, even after the holder let go.
        let (mut g, t) = (Floors::default(), t0());
        req(&mut g, CH, 1, Some(1), t);
        let denied = req(&mut g, CH, 2, Some(9), t);
        assert_eq!(denied, vec![Action::Denied {
            to: 2,
            channel: CH,
            request_id: Some(9),
            holder: Some(1),
            reason: REASON_BUSY,
            seq: 1
        }]);
        g.release_request(CH, 1, Some(1), ms(t, 100));
        assert_eq!(g.request(CH, 2, Some(9), ms(t, 200)), Requested::Duplicate(Some(denied[0].clone())));
        assert_eq!(g.holder(CH), None, "a duplicate never takes the floor");
        // A new request_id is a new press.
        assert!(matches!(req(&mut g, CH, 2, Some(10), ms(t, 300))[0], Action::Granted { to: 2, .. }));
    }

    #[test]
    fn stale_release_does_not_free_a_newer_grant() {
        let (mut f, t) = (Floors::default(), t0());
        req(&mut f, CH, 1, Some(1), t);
        // Press 2 by the same holder (RELEASE 1 was lost), then RELEASE 1 arrives late.
        req(&mut f, CH, 1, Some(2), ms(t, 100));
        assert_eq!(f.release_request(CH, 1, Some(1), ms(t, 200)), vec![]);
        assert_eq!(f.holder(CH), Some(1));
        // The right RELEASE frees it; its UDP or TCP twin is a no-op.
        assert!(matches!(f.release_request(CH, 1, Some(2), ms(t, 300))[..], [Action::Idle { holder: 1, .. }]));
        assert_eq!(f.release_request(CH, 1, Some(2), ms(t, 310)), vec![]);
        // Nor can someone else's request_id release it.
        req(&mut f, CH, 2, Some(2), ms(t, 400));
        assert_eq!(f.release_request(CH, 1, Some(2), ms(t, 410)), vec![]);
        assert_eq!(f.holder(CH), Some(2));
    }

    #[test]
    fn seq_increments_on_every_state_change() {
        let (mut f, t) = (Floors::default(), t0());
        assert_eq!(f.seq(CH), 0);
        let a = req(&mut f, CH, 1, Some(1), t);
        assert!(matches!(a[..], [Action::Granted { seq: 1, .. }, Action::Taken { seq: 1, .. }]));
        // DENIED changes nothing: it carries the current value.
        assert!(matches!(req(&mut f, CH, 2, Some(1), t)[..], [Action::Denied { seq: 1, .. }]));
        assert!(matches!(f.release_request(CH, 1, Some(1), t)[..], [Action::Idle { seq: 2, .. }]));
        req(&mut f, CH, 2, Some(2), t);
        assert_eq!(f.seq(CH), 3);
        // REVOKED then IDLE, each a new value.
        assert!(matches!(f.tick(ms(t, 5000))[..], [Action::Revoked { seq: 4, .. }, Action::Idle { seq: 5, .. }]));
        req(&mut f, CH, 2, Some(3), ms(t, 6000));
        assert!(matches!(f.leave(CH, 2, true, ms(t, 6100))[..], [Action::Revoked { seq: 7, .. }, Action::Idle {
            seq: 8,
            ..
        }]));
        // Other channels count on their own.
        assert_eq!(f.seq(CH + 1), 0);
    }

    #[test]
    fn disconnect_forgets_the_answers() {
        let (mut f, t) = (Floors::default(), t0());
        req(&mut f, CH, 1, Some(1), t);
        f.leave(CH, 1, false, t);
        // A new connection may reuse the session number and the request_id.
        assert!(matches!(f.request(CH, 1, Some(1), ms(t, 10)), Requested::Fresh(_)));
    }
}
