//! In-memory location store: validation, ack, dedup, rate limiting, today's tracks and
//! snapshot chunking. Pure logic: no file I/O and no networking. The writer thread and the
//! server wiring live elsewhere and use `export` / `merge` to persist and restore state.

use std::collections::{BTreeMap, HashMap, HashSet};

use prost::encoding::encoded_len_varint;
use prost::Message;
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::proto::mp;

/// Only this many points of one heartbeat are processed; the rest are not acked.
const MAX_POINTS_PER_PING: usize = 50;
/// Rate limit: points accepted per member per window.
const RATE_LIMIT: u32 = 300;
/// Rate limit window length.
const RATE_WINDOW_MS: i64 = 600_000;
/// Points kept per member per day (memory track).
const MAX_TRACK_PER_DAY: usize = 2_000;
/// Members tracked at most.
const MAX_MEMBERS: usize = 200;
/// A fix may be at most this far ahead of the server clock.
const MAX_FUTURE_MS: i64 = 10 * 60_000;
/// A fix may be at most this old.
const MAX_AGE_MS: i64 = 7 * 86_400_000;
const UTC8_MS: i64 = 8 * 3_600_000;
const DAY_MS: i64 = 86_400_000;

/// `"YYYY-MM-DD"` of `time_ms` (UTC epoch ms) in UTC+8.
pub fn utc8_date(time_ms: i64) -> String {
    let days = (time_ms + UTC8_MS).div_euclid(DAY_MS);
    // Howard Hinnant's civil-from-days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp_ = (5 * doy + 2) / 153;
    let d = doy - (153 * mp_ + 2) / 5 + 1;
    let m = if mp_ < 10 { mp_ + 3 } else { mp_ - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}")
}

/// Compact in-memory fix.
#[derive(Clone, Copy, Debug)]
struct Pt {
    seq: u64,
    t: i64,
    lat: i32,
    lon: i32,
    acc: u32,
    alt: i32,
    src: u8,
}

impl Pt {
    fn from_proto(f: &mp::RustpttFix) -> Self {
        Pt {
            seq: f.seq(),
            t: f.time_ms(),
            lat: f.lat_e7(),
            lon: f.lon_e7(),
            acc: f.acc_dm(),
            alt: f.alt_m(),
            src: f.source().min(255) as u8,
        }
    }

    fn to_proto(self) -> mp::RustpttFix {
        mp::RustpttFix {
            seq: Some(self.seq),
            time_ms: Some(self.t),
            lat_e7: Some(self.lat),
            lon_e7: Some(self.lon),
            acc_dm: Some(self.acc),
            alt_m: Some(self.alt),
            source: Some(u32::from(self.src)),
        }
    }

    fn from_row(r: &FixRow) -> Self {
        Pt {
            seq: r.seq,
            t: r.time_ms,
            lat: r.lat_e7,
            lon: r.lon_e7,
            acc: r.acc_dm,
            alt: r.alt_m,
            src: r.source.min(255) as u8,
        }
    }

    fn to_row(self) -> FixRow {
        FixRow {
            seq: self.seq,
            time_ms: self.t,
            lat_e7: self.lat,
            lon_e7: self.lon,
            acc_dm: self.acc,
            alt_m: self.alt,
            source: u32::from(self.src),
        }
    }

    fn valid(&self, now_ms: i64) -> bool {
        (-900_000_000..=900_000_000).contains(&self.lat)
            && (-1_800_000_000..=1_800_000_000).contains(&self.lon)
            && self.t <= now_ms + MAX_FUTURE_MS
            && self.t >= now_ms - MAX_AGE_MS
    }
}

/// serde mirror of `RustpttFix`; JSON keys are the proto field names.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct FixRow {
    pub seq: u64,
    pub time_ms: i64,
    pub lat_e7: i32,
    pub lon_e7: i32,
    pub acc_dm: u32,
    pub alt_m: i32,
    pub source: u32,
}

impl FixRow {
    pub fn from_proto(f: &mp::RustpttFix) -> Self {
        Pt::from_proto(f).to_row()
    }

    pub fn to_proto(&self) -> mp::RustpttFix {
        Pt::from_row(self).to_proto()
    }
}

/// serde mirror of `RustpttHealth`; JSON keys are the proto field names.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HealthRow {
    pub battery_pct: Option<u32>,
    pub charging: Option<bool>,
    pub uptime_s: Option<u32>,
    pub ptt_latency_ms: Option<u32>,
    pub using_udp: Option<bool>,
    pub tcp_rtt_ms: Option<u32>,
    pub udp_rtt_ms: Option<u32>,
    pub reconnects: Option<u32>,
    pub heartbeat_s: Option<u32>,
}

impl HealthRow {
    pub fn from_proto(h: &mp::RustpttHealth) -> Self {
        HealthRow {
            battery_pct: h.battery_pct,
            charging: h.charging,
            uptime_s: h.uptime_s,
            ptt_latency_ms: h.ptt_latency_ms,
            using_udp: h.using_udp,
            tcp_rtt_ms: h.tcp_rtt_ms,
            udp_rtt_ms: h.udp_rtt_ms,
            reconnects: h.reconnects,
            heartbeat_s: h.heartbeat_s,
        }
    }

    pub fn to_proto(&self) -> mp::RustpttHealth {
        mp::RustpttHealth {
            battery_pct: self.battery_pct,
            charging: self.charging,
            uptime_s: self.uptime_s,
            ptt_latency_ms: self.ptt_latency_ms,
            using_udp: self.using_udp,
            tcp_rtt_ms: self.tcp_rtt_ms,
            udp_rtt_ms: self.udp_rtt_ms,
            reconnects: self.reconnects,
            heartbeat_s: self.heartbeat_s,
        }
    }
}

/// One member in `latest.json`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LatestMember {
    pub key: String,
    pub name: String,
    pub last_seq: u64,
    pub last_time_ms: i64,
    pub last_seen_ms: i64,
    pub last_fix: Option<FixRow>,
    pub health: Option<HealthRow>,
    /// Points written to the jsonl per fix date (UTC+8), for the per-day cap.
    pub day_counts: BTreeMap<String, u32>,
}

/// Contents of `latest.json`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct LatestFile {
    pub version: u32,
    pub members: Vec<LatestMember>,
}

/// Result of one `ingest`.
#[derive(Debug, Default)]
pub struct Ingest {
    /// Largest seq among the processed points (dropped ones included); `None` if no points.
    pub ack: Option<u64>,
    /// Every point that was accepted (for the jsonl writer).
    pub accepted: Vec<mp::RustpttFix>,
    /// The accepted points whose fix time is today (UTC+8), for `UPDATE`.
    pub today: Vec<mp::RustpttFix>,
    /// A point entered memory (track or last fix), points were accepted or health was supplied.
    pub changed: bool,
}

#[derive(Default)]
struct Member {
    name: String,
    last_seq: u64,
    last_time_ms: i64,
    last_seen_ms: i64,
    last_fix: Option<Pt>,
    /// Today's accepted points, sorted by time.
    track: Vec<Pt>,
    health: Option<mp::RustpttHealth>,
    window_start: Option<i64>,
    window_count: u32,
    window_warned: bool,
    /// Points put into `accepted` (jsonl) per fix date; only dates inside the validity window.
    day_counts: BTreeMap<String, u32>,
}

impl Member {
    fn new(name: &str) -> Self {
        Member { name: name.to_string(), last_time_ms: i64::MIN, ..Default::default() }
    }

    /// Insert into today's track keeping time order, then trim to the newest 2000.
    fn track_insert(&mut self, p: Pt) {
        let at = self.track.partition_point(|q| q.t <= p.t);
        self.track.insert(at, p);
        self.track_trim();
    }

    fn track_trim(&mut self) {
        if self.track.len() > MAX_TRACK_PER_DAY {
            let excess = self.track.len() - MAX_TRACK_PER_DAY;
            self.track.drain(..excess);
        }
    }

    /// Keep `p` as the last known fix if it is at least as new; returns whether it was kept.
    fn note_last_fix(&mut self, p: Pt) -> bool {
        if self.last_fix.is_none_or(|l| p.t >= l.t) {
            self.last_fix = Some(p);
            return true;
        }
        false
    }
}

/// Everyone's latest state and today's track, in memory.
pub struct LocationStore {
    day: String,
    members: BTreeMap<String, Member>,
}

impl Default for LocationStore {
    fn default() -> Self {
        Self::new()
    }
}

impl LocationStore {
    pub fn new() -> Self {
        LocationStore { day: String::new(), members: BTreeMap::new() }
    }

    /// Clear everyone's today track when the UTC+8 date moves forward (last-known state stays).
    pub fn roll_day(&mut self, now_ms: i64) {
        let d = utc8_date(now_ms);
        if d > self.day {
            if !self.day.is_empty() {
                for m in self.members.values_mut() {
                    m.track.clear();
                }
            }
            self.day = d;
        }
    }

    pub fn ingest(
        &mut self,
        name: &str,
        fixes: &[mp::RustpttFix],
        health: Option<&mp::RustpttHealth>,
        now_ms: i64,
    ) -> Ingest {
        self.roll_day(now_ms);
        let mut out = Ingest::default();
        let key = name.to_lowercase();
        let processed = &fixes[..fixes.len().min(MAX_POINTS_PER_PING)];
        out.ack = processed.iter().map(|f| f.seq()).max();

        if !self.members.contains_key(&key) {
            if self.members.len() >= MAX_MEMBERS {
                warn!(name, "location: member limit reached, dropping report");
                return out;
            }
            self.members.insert(key.clone(), Member::new(name));
        }
        let day = self.day.clone();
        let m = self.members.get_mut(&key).expect("member just ensured");
        m.name = name.to_string();
        m.last_seen_ms = now_ms;
        let oldest = utc8_date(now_ms - MAX_AGE_MS);
        m.day_counts.retain(|d, _| *d >= oldest);

        let mut stored = false;
        for f in processed {
            // A fix without coordinates or time would read as (0,0) / 1970 and could replace
            // the last known position: drop it (still acked) before it touches dedup state.
            if f.lat_e7.is_none() || f.lon_e7.is_none() || f.time_ms.is_none() {
                continue;
            }
            let p = Pt::from_proto(f);
            if !p.valid(now_ms) {
                continue;
            }
            if p.seq <= m.last_seq && p.t <= m.last_time_ms {
                continue; // resend
            }
            // Rate limit: fixed window starting at the first counted point.
            if m.window_start.is_none_or(|s| now_ms - s >= RATE_WINDOW_MS) {
                m.window_start = Some(now_ms);
                m.window_count = 0;
                m.window_warned = false;
            }
            if m.window_count >= RATE_LIMIT {
                if !m.window_warned {
                    m.window_warned = true;
                    warn!(name, "location: rate limit hit, dropping points");
                }
                continue;
            }
            m.window_count += 1;
            // seq <= last_seq with a newer time is a reinstalled device: reset to this seq.
            m.last_seq = p.seq;
            m.last_time_ms = m.last_time_ms.max(p.t);
            stored |= m.note_last_fix(p);
            if utc8_date(p.t) == day {
                m.track_insert(p);
                out.today.push(p.to_proto());
                stored = true;
            }
            // jsonl cap: further points of a full date stay in memory but are not written.
            let n = m.day_counts.entry(utc8_date(p.t)).or_insert(0);
            if (*n as usize) < MAX_TRACK_PER_DAY {
                *n += 1;
                out.accepted.push(p.to_proto());
            }
        }
        if let Some(h) = health {
            m.health = Some(*h);
        }
        out.changed = stored || !out.accepted.is_empty() || health.is_some();
        out
    }

    /// One entry per member: last health plus today's track newer than `since_ms`, always with
    /// the last known fix (added in time order unless the filtered track already holds it, by
    /// `(seq, time_ms)`). `online` maps lowercase name to session.
    pub fn members(&self, online: &HashMap<String, u32>, since_ms: i64) -> Vec<mp::RustpttMember> {
        self.members
            .iter()
            .map(|(key, m)| {
                let mut track: Vec<Pt> = m.track.iter().filter(|p| p.t > since_ms).copied().collect();
                if let Some(l) = m.last_fix {
                    if !track.iter().any(|p| p.seq == l.seq && p.t == l.t) {
                        let at = track.partition_point(|q| q.t <= l.t);
                        track.insert(at, l);
                    }
                }
                let track = track.into_iter().map(Pt::to_proto).collect();
                mp::RustpttMember {
                    name: Some(m.name.clone()),
                    session: Some(online.get(key).copied().unwrap_or(0)),
                    last_seen_ms: Some(m.last_seen_ms),
                    track,
                    health: m.health,
                }
            })
            .collect()
    }

    /// Name, session, last seen and health only (no track), for online/offline updates.
    pub fn member(&self, name: &str, session: u32) -> Option<mp::RustpttMember> {
        let m = self.members.get(&name.to_lowercase())?;
        Some(mp::RustpttMember {
            name: Some(m.name.clone()),
            session: Some(session),
            last_seen_ms: Some(m.last_seen_ms),
            track: Vec::new(),
            health: m.health,
        })
    }

    /// Forget members not heard from since `before_ms` (last report and last fix both older);
    /// returns how many were removed. The fix time counts too, so a member restored only from
    /// jsonl rows (no `last_seen_ms`) is not dropped while its points are recent.
    pub fn remove_stale(&mut self, before_ms: i64) -> usize {
        let n = self.members.len();
        self.members.retain(|_, m| m.last_seen_ms.max(m.last_time_ms) >= before_ms);
        n - self.members.len()
    }

    /// Snapshot of the last-known state, for `latest.json`.
    pub fn export(&self) -> LatestFile {
        LatestFile {
            version: 1,
            members: self
                .members
                .iter()
                .map(|(key, m)| LatestMember {
                    key: key.clone(),
                    name: m.name.clone(),
                    last_seq: m.last_seq,
                    last_time_ms: m.last_time_ms,
                    last_seen_ms: m.last_seen_ms,
                    last_fix: m.last_fix.map(Pt::to_row),
                    health: m.health.as_ref().map(HealthRow::from_proto),
                    day_counts: m.day_counts.clone(),
                })
                .collect(),
        }
    }

    /// Fold persisted state into this store. Same member: the newer last fix wins; `last_seq`,
    /// `last_time_ms` and `last_seen_ms` take the larger value; today's rows are de-duplicated
    /// by `(seq, time_ms)` and sorted by time. Call `roll_day` first so "today" is current.
    pub fn merge(&mut self, latest: LatestFile, today_rows: Vec<(String, mp::RustpttFix)>, now_ms: i64) {
        self.roll_day(now_ms);
        for lm in latest.members {
            let key = if lm.key.is_empty() { lm.name.to_lowercase() } else { lm.key.clone() };
            if !self.members.contains_key(&key) {
                if self.members.len() >= MAX_MEMBERS {
                    continue;
                }
                self.members.insert(key.clone(), Member::new(&lm.name));
            }
            let m = self.members.get_mut(&key).expect("member just ensured");
            let theirs_newer = lm.last_seen_ms > m.last_seen_ms;
            if theirs_newer && !lm.name.is_empty() {
                m.name = lm.name.clone();
            }
            if theirs_newer || m.health.is_none() {
                if let Some(h) = &lm.health {
                    m.health = Some(h.to_proto());
                }
            }
            m.last_seq = m.last_seq.max(lm.last_seq);
            m.last_time_ms = m.last_time_ms.max(lm.last_time_ms);
            m.last_seen_ms = m.last_seen_ms.max(lm.last_seen_ms);
            for (d, c) in &lm.day_counts {
                let e = m.day_counts.entry(d.clone()).or_insert(0);
                *e = (*e).max(*c);
            }
            if let Some(row) = &lm.last_fix {
                m.note_last_fix(Pt::from_row(row));
            }
        }
        let mut seen: HashMap<String, HashSet<(u64, i64)>> = HashMap::new();
        let mut row_counts: HashMap<String, BTreeMap<String, u32>> = HashMap::new();
        for (name, fix) in today_rows {
            let p = Pt::from_proto(&fix);
            let key = name.to_lowercase();
            if !self.members.contains_key(&key) {
                if self.members.len() >= MAX_MEMBERS {
                    continue;
                }
                self.members.insert(key.clone(), Member::new(&name));
            }
            let day = self.day.clone();
            let m = self.members.get_mut(&key).expect("member just ensured");
            m.last_seq = m.last_seq.max(p.seq);
            m.last_time_ms = m.last_time_ms.max(p.t);
            m.note_last_fix(p);
            let date = utc8_date(p.t);
            let set = seen
                .entry(key.clone())
                .or_insert_with(|| m.track.iter().map(|q| (q.seq, q.t)).collect());
            if date == day && set.insert((p.seq, p.t)) {
                m.track.push(p);
            }
            *row_counts.entry(key).or_default().entry(date).or_insert(0) += 1;
        }
        // Seed the per-date jsonl counters from the rows when latest.json lacked them.
        for (key, counts) in row_counts {
            if let Some(m) = self.members.get_mut(&key) {
                for (d, c) in counts {
                    let e = m.day_counts.entry(d).or_insert(0);
                    *e = (*e).max(c);
                }
            }
        }
        for m in self.members.values_mut() {
            m.track.sort_by_key(|p| p.t);
            m.track_trim();
        }
    }
}

/// Split a member list into `SNAPSHOT` messages, each encoding to at most `max_bytes`. A
/// member whose track is too long continues in the next message (repeating name and session).
/// Every message except the last has `more = true`.
pub fn snapshot_chunks(members: Vec<mp::RustpttMember>, max_bytes: usize) -> Vec<mp::RustpttLocation> {
    // Conservative size model: kind (2) + more (2) + slack, then per member a header with a
    // tag and a length prefix, per point its encoded length plus tag and length prefix.
    let budget = max_bytes.saturating_sub(16);
    let mut groups: Vec<Vec<mp::RustpttMember>> = Vec::new();
    let mut cur: Vec<mp::RustpttMember> = Vec::new();
    let mut size = 0usize;

    for mut m in members {
        let track = std::mem::take(&mut m.track);
        let head = m;
        let head_cost = head.encoded_len() + 6;
        let mut cont = mp::RustpttMember {
            name: head.name.clone(),
            session: head.session,
            last_seen_ms: head.last_seen_ms,
            ..Default::default()
        };
        let cont_cost = cont.encoded_len() + 6;
        if !cur.is_empty() && size + head_cost > budget {
            groups.push(std::mem::take(&mut cur));
            size = 0;
        }
        size += head_cost;
        let mut piece = head;
        for f in track {
            let l = f.encoded_len();
            let cost = 1 + encoded_len_varint(l as u64) + l;
            if size + cost > budget {
                if !piece.track.is_empty() {
                    cur.push(std::mem::replace(&mut piece, std::mem::take(&mut cont)));
                    cont = mp::RustpttMember {
                        name: piece.name.clone(),
                        session: piece.session,
                        last_seen_ms: piece.last_seen_ms,
                        ..Default::default()
                    };
                    groups.push(std::mem::take(&mut cur));
                    size = cont_cost;
                } else if !cur.is_empty() {
                    groups.push(std::mem::take(&mut cur));
                    size = head_cost;
                }
            }
            size += cost;
            piece.track.push(f);
        }
        cur.push(piece);
    }
    if !cur.is_empty() || groups.is_empty() {
        groups.push(cur);
    }
    let n = groups.len();
    groups
        .into_iter()
        .enumerate()
        .map(|(i, members)| mp::RustpttLocation {
            kind: Some(mp::rustptt_location::Kind::Snapshot as i32),
            members,
            since_ms: None,
            more: Some(i + 1 < n),
        })
        .collect()
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::proto::mp;
    use std::collections::HashMap;

    const NOW: i64 = 1_797_566_400_000; // 2026-12-18 12:00 UTC+8
    fn fix(seq: u64, t: i64) -> mp::RustpttFix {
        mp::RustpttFix { seq: Some(seq), time_ms: Some(t), lat_e7: Some(409_600_000), lon_e7: Some(1_154_500_000), acc_dm: Some(80), ..Default::default() }
    }
    fn none() -> HashMap<String, u32> { HashMap::new() }

    #[test]
    fn utc8_date_boundaries() {
        assert_eq!(utc8_date(1_766_000_000_000), "2025-12-18");
        assert_eq!(utc8_date(1_797_523_200_000), "2026-12-18");
        assert_eq!(utc8_date(1_797_523_199_999), "2026-12-17");
        assert_eq!(utc8_date(0), "1970-01-01");
    }

    #[test]
    fn remove_stale_drops_members_not_seen_since() {
        let mut s = LocationStore::new();
        s.ingest("Gone", &[fix(1, NOW - 15 * 86_400_000)], None, NOW - 15 * 86_400_000);
        s.ingest("Here", &[fix(1, NOW - 1_000)], None, NOW);
        assert_eq!(s.remove_stale(NOW - 14 * 86_400_000), 1);
        let keys: Vec<String> = s.export().members.into_iter().map(|m| m.key).collect();
        assert_eq!(keys, vec!["here".to_string()]);
        assert_eq!(s.remove_stale(NOW - 14 * 86_400_000), 0);
    }

    #[test]
    fn ingest_acks_max_seq_and_keeps_order() {
        let mut s = LocationStore::new();
        let r = s.ingest("Hiyoko", &[fix(1, NOW - 120_000), fix(2, NOW - 60_000)], None, NOW);
        assert_eq!((r.ack, r.accepted.len(), r.today.len(), r.changed), (Some(2), 2, 2, true));
        let m = &s.members(&none(), 0)[0];
        assert_eq!((m.name(), m.session(), m.track.len()), ("Hiyoko", 0, 2));
    }

    #[test]
    fn resend_with_same_seq_is_not_duplicated() {
        let mut s = LocationStore::new();
        s.ingest("a", &[fix(1, NOW - 1000), fix(2, NOW)], None, NOW);
        let r = s.ingest("A", &[fix(1, NOW - 1000), fix(2, NOW)], None, NOW + 5);
        assert_eq!((r.ack, r.accepted.len()), (Some(2), 0));
        assert_eq!(s.members(&none(), 0)[0].track.len(), 2);
    }

    #[test]
    fn seq_reset_with_newer_time_is_accepted() {
        let mut s = LocationStore::new();
        s.ingest("a", &[fix(50, NOW - 60_000)], None, NOW);
        let r = s.ingest("a", &[fix(1, NOW)], None, NOW);
        assert_eq!((r.ack, r.accepted.len()), (Some(1), 1));
        assert_eq!(s.ingest("a", &[fix(2, NOW + 1000)], None, NOW + 1000).accepted.len(), 1);
    }

    #[test]
    fn bad_time_and_coords_are_dropped_but_acked() {
        let mut s = LocationStore::new();
        let future = fix(1, NOW + 11 * 60_000);
        let ancient = fix(2, NOW - 8 * 86_400_000);
        let mut off_map = fix(3, NOW); off_map.lat_e7 = Some(910_000_000);
        let r = s.ingest("a", &[future, ancient, off_map], None, NOW);
        assert_eq!((r.ack, r.accepted.len()), (Some(3), 0));
    }

    #[test]
    fn dropped_future_point_does_not_poison_dedup() {
        let mut s = LocationStore::new();
        s.ingest("a", &[fix(5, NOW - 60_000), fix(6, NOW + 365 * 86_400_000)], None, NOW);
        // reinstalled device: seq restarts, times are real
        let r = s.ingest("a", &[fix(1, NOW), fix(2, NOW + 1000)], None, NOW + 1000);
        assert_eq!(r.accepted.len(), 2);
    }

    #[test]
    fn backfilled_old_point_goes_to_its_own_day() {
        let mut s = LocationStore::new();
        s.ingest("a", &[fix(10, NOW)], None, NOW);
        let yesterday = NOW - 20 * 3_600_000;
        let r = s.ingest("a", &[fix(11, yesterday)], None, NOW + 1000);
        assert_eq!((r.accepted.len(), r.today.len()), (1, 0));
        let m = &s.members(&none(), 0)[0];
        assert_eq!((m.track.len(), m.track[0].time_ms()), (1, NOW)); // latest stays the newer fix
    }

    #[test]
    fn only_first_50_points_rate_limit_and_2000_per_day() {
        let mut s = LocationStore::new();
        let many: Vec<_> = (1..=60).map(|i| fix(i, NOW + i as i64)).collect();
        let r = s.ingest("a", &many, None, NOW + 100);
        assert_eq!((r.accepted.len(), r.ack), (50, Some(50))); // 51..60 not acked, client resends them
        // 300 per 10 min: the next 250 are accepted, the rest dropped but acked
        for b in 0..6u64 {
            let batch: Vec<_> = (0..50).map(|i| { let q = 100 + b * 50 + i; fix(q, NOW + q as i64) }).collect();
            let r = s.ingest("a", &batch, None, NOW + 200);
            assert_eq!(r.ack, Some(100 + b * 50 + 49));
        }
        assert_eq!(s.members(&none(), 0)[0].track.len(), 300);
        // 2000 per day, across windows, newest kept
        for b in 0..40u64 {
            let t0 = NOW + 600_000 * (b as i64 + 1);
            let batch: Vec<_> = (0..50).map(|i| fix(1000 + b * 50 + i, t0 + i as i64)).collect();
            s.ingest("a", &batch, None, t0 + 100);
        }
        let t = &s.members(&none(), 0)[0].track;
        assert_eq!((t.len(), t.last().unwrap().seq()), (2000, 2999));
    }

    #[test]
    fn health_only_ping_updates_last_seen() {
        let mut s = LocationStore::new();
        s.ingest("a", &[fix(1, NOW)], None, NOW);
        let h = mp::RustpttHealth { battery_pct: Some(42), heartbeat_s: Some(285), ..Default::default() };
        let r = s.ingest("a", &[], Some(&h), NOW + 300_000);
        assert!(r.changed && r.ack.is_none());
        let m = s.member("a", 9).unwrap();
        assert_eq!((m.session(), m.last_seen_ms(), m.health.unwrap().battery_pct()), (9, NOW + 300_000, 42));
    }

    #[test]
    fn day_rollover_keeps_last_known_only() {
        let mut s = LocationStore::new();
        s.ingest("a", &[fix(1, NOW - 1000), fix(2, NOW)], None, NOW);
        s.roll_day(NOW + 13 * 3_600_000); // past midnight UTC+8
        let m = &s.members(&none(), 0)[0];
        assert_eq!((m.track.len(), m.track[0].seq()), (1, 2));
    }

    #[test]
    fn since_ms_filters_todays_track() {
        let mut s = LocationStore::new();
        s.ingest("a", &[fix(1, NOW - 2000), fix(2, NOW - 1000), fix(3, NOW)], None, NOW);
        assert_eq!(s.members(&none(), NOW - 1500)[0].track.len(), 2);
    }

    #[test]
    fn snapshot_chunks_respect_size_and_keep_every_point() {
        let mut s = LocationStore::new();
        for u in 0..100 {
            for b in 0..40u64 {
                let t0 = NOW - 40_000_000 + 600_000 * b as i64;
                let batch: Vec<_> = (0..50).map(|i| fix(b * 50 + i + 1, t0 + i as i64)).collect();
                s.ingest(&format!("u{u}"), &batch, None, t0 + 100);
            }
        }
        let chunks = snapshot_chunks(s.members(&none(), 0), 256 * 1024);
        assert!(chunks.len() > 1);
        assert!(chunks.iter().all(|c| prost::Message::encoded_len(c) <= 256 * 1024));
        assert!(chunks[..chunks.len() - 1].iter().all(|c| c.more()) && !chunks.last().unwrap().more());
        let total: usize = chunks.iter().flat_map(|c| &c.members).map(|m| m.track.len()).sum();
        assert_eq!(total, 100 * 2000);
    }

    #[test]
    fn merge_on_fresh_store_restores_todays_track() {
        let mut s = LocationStore::new();
        s.merge(
            LatestFile::default(),
            vec![("x".into(), fix(1, NOW - 2000)), ("x".into(), fix(2, NOW - 1000))],
            NOW,
        );
        assert_eq!(s.members(&none(), 0)[0].track.len(), 2);
        assert_eq!(s.export().members[0].day_counts.values().sum::<u32>(), 2);
    }

    #[test]
    fn since_after_whole_track_still_sends_last_fix() {
        let mut s = LocationStore::new();
        s.ingest("a", &[fix(1, NOW - 2000), fix(2, NOW - 1000)], None, NOW);
        let m = &s.members(&none(), NOW)[0];
        assert_eq!(m.track.len(), 1);
        assert_eq!((m.track[0].seq(), m.track[0].time_ms()), (2, NOW - 1000));
        // Already inside the filtered track: not added twice.
        assert_eq!(s.members(&none(), NOW - 1500)[0].track.len(), 1);
    }

    #[test]
    fn fix_without_coords_or_time_is_dropped_but_acked() {
        let mut s = LocationStore::new();
        s.ingest("a", &[fix(1, NOW - 1000)], None, NOW);
        let mut no_lat = fix(5, NOW); no_lat.lat_e7 = None;
        let mut no_lon = fix(6, NOW); no_lon.lon_e7 = None;
        let mut no_time = fix(7, NOW); no_time.time_ms = None;
        let r = s.ingest("a", &[no_lat, no_lon, no_time], None, NOW + 1000);
        assert_eq!((r.ack, r.accepted.len(), r.today.len(), r.changed), (Some(7), 0, 0, false));
        let e = &s.export().members[0];
        assert_eq!((e.last_seq, e.last_time_ms), (1, NOW - 1000)); // dedup state untouched
        let l = e.last_fix.as_ref().unwrap();
        assert_eq!((l.seq, l.lat_e7, l.lon_e7), (1, 409_600_000, 1_154_500_000));
        // Missing seq defaults to 0 and is still accepted with real coordinates and time.
        let mut no_seq = fix(0, NOW + 2000); no_seq.seq = None;
        assert_eq!(s.ingest("a", &[no_seq], None, NOW + 2000).accepted.len(), 1);
    }

    #[test]
    fn points_past_the_jsonl_cap_still_count_as_changed() {
        let mut s = LocationStore::new();
        for k in 0..42u64 {
            let batch: Vec<_> = (0..50)
                .map(|i| { let q = k * 50 + i + 1; fix(q, NOW - 20_000_000 + q as i64) })
                .collect();
            let r = s.ingest("a", &batch, None, NOW + 600_000 * (k as i64 / 6));
            if k >= 40 {
                assert_eq!((r.accepted.len(), r.today.len(), r.changed), (0, 50, true));
            }
        }
    }

    #[test]
    fn jsonl_cap_2000_per_date_but_memory_keeps_newest() {
        let mut s = LocationStore::new();
        let mut accepted = 0;
        for k in 0..42u64 {
            let batch: Vec<_> = (0..50)
                .map(|i| { let q = k * 50 + i + 1; fix(q, NOW - 20_000_000 + q as i64) })
                .collect();
            let r = s.ingest("a", &batch, None, NOW + 600_000 * (k as i64 / 6));
            assert_eq!(r.ack, Some(k * 50 + 50));
            accepted += r.accepted.len();
        }
        assert_eq!(accepted, 2000);
        let t = &s.members(&none(), 0)[0].track;
        assert_eq!((t.len(), t[0].seq(), t.last().unwrap().seq()), (2000, 101, 2100));
    }

    #[test]
    fn export_merge_round_trip_keeps_newer_side() {
        let mut a = LocationStore::new();
        a.ingest("x", &[fix(7, NOW - 1000)], None, NOW - 1000);
        let mut b = LocationStore::new();
        b.ingest("x", &[fix(3, NOW)], None, NOW);
        b.merge(a.export(), vec![("x".into(), fix(7, NOW - 1000))], NOW);
        let m = &b.members(&none(), 0)[0];
        assert_eq!((m.track.len(), m.track.last().unwrap().seq()), (2, 3));
        assert_eq!(b.export().members[0].last_seq, 7);
    }
}
