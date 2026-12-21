//! Spot-reclaim notice. A spot instance is told a few minutes before the cloud takes it back
//! (Aliyun about 5 min, Tencent about 2 min): its instance metadata answers 404 until then and
//! the reclaim time after. When the machine just vanishes, a radio on a long 4G heartbeat does not
//! notice; it only finds the rebuilt server at its next heartbeat, minutes later, and hears nothing
//! until then. So the server keeps serving through the notice and, shortly before the reclaim,
//! takes the same path as a clean stop: every client connection is closed and the listener is
//! dropped. Every radio sees the drop at once, over the same connection voice arrives on, and keeps
//! retrying until the rebuilt server answers.

use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

/// After the drop, a process still alive this long past the reclaim time was not reclaimed after
/// all: `main` exits and systemd starts the server again.
pub const RESTART_AFTER: Duration = Duration::from_secs(180);
const FETCH_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_ANSWER: usize = 4096;

#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// How often the metadata is read.
    pub every: Duration,
    /// How long before the reclaim time every client is dropped.
    pub stop_before: Duration,
    /// A notice whose time cannot be read is taken as a reclaim this far out (Tencent's notice).
    pub unknown_lead: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self { every: Duration::from_secs(5), stop_before: Duration::from_secs(15), unknown_lead: Duration::from_secs(120) }
    }
}

/// An `http://host[:port]/path` URL (instance metadata is plain HTTP on a link-local address).
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub host: String,
    pub port: u16,
    pub path: String,
}

impl Target {
    pub fn parse(url: &str) -> Option<Self> {
        let rest = url.trim().strip_prefix("http://")?;
        let (authority, path) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let (host, port) = match authority.rsplit_once(':') {
            Some((h, p)) => (h, p.parse().ok()?),
            None => (authority, 80),
        };
        if host.is_empty() || host.contains(['@', ' ']) || path.contains([' ', '\r', '\n']) {
            return None;
        }
        Some(Self { host: host.to_string(), port, path: path.to_string() })
    }
}

#[derive(Debug, PartialEq)]
pub enum Answer {
    /// 404: no notice.
    Clear,
    /// The reclaim time, in Unix milliseconds.
    At(i64),
    /// A notice whose time could not be read.
    Unreadable,
}

/// Reads a raw HTTP/1.x response. `None` for anything but 200 or 404 (a metadata hiccup).
pub fn parse_answer(raw: &[u8]) -> Option<Answer> {
    let text = String::from_utf8_lossy(raw);
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let code = head.lines().next()?.split_whitespace().nth(1)?;
    match code {
        "404" => Some(Answer::Clear),
        "200" => Some(parse_utc_ms(body.trim()).map_or(Answer::Unreadable, Answer::At)),
        _ => None,
    }
}

/// `YYYY-MM-DDTHH:MM:SS[.frac][Z]` (a space instead of `T` too), always UTC, to Unix milliseconds.
pub fn parse_utc_ms(s: &str) -> Option<i64> {
    let s = s.trim().trim_end_matches('Z');
    let (date, time) = s.split_once(['T', ' '])?;
    let mut d = date.split('-').map(|p| p.parse::<i64>().ok());
    let (y, m, day) = (d.next()??, d.next()??, d.next()??);
    let time = time.split('.').next()?;
    let mut t = time.split(':').map(|p| p.parse::<i64>().ok());
    let (h, min, sec) = (t.next()??, t.next()??, t.next()??);
    if d.next().is_some() || t.next().is_some() || !(1..=12).contains(&m) || !(1..=31).contains(&day)
        || h > 23 || min > 59 || sec > 60
    {
        return None;
    }
    Some((days_from_civil(y, m, day) * 86_400 + h * 3600 + min * 60 + sec) * 1000)
}

/// Days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

async fn fetch(t: &Target) -> anyhow::Result<Vec<u8>> {
    tokio::time::timeout(FETCH_TIMEOUT, async {
        let mut s = TcpStream::connect((t.host.as_str(), t.port)).await?;
        let req = format!("GET {} HTTP/1.0\r\nHost: {}\r\nConnection: close\r\n\r\n", t.path, t.host);
        s.write_all(req.as_bytes()).await?;
        let mut raw = Vec::new();
        (&mut s).take(MAX_ANSWER as u64).read_to_end(&mut raw).await?;
        Ok(raw)
    })
    .await?
}

/// Reads the notice every `timing.every` until a reclaim is due within `timing.stop_before`, then
/// cancels `stop` (the server's shutdown token: every client is dropped, the listener closed) and
/// returns the reclaim time in Unix ms. Returns `None` if `stop` was cancelled by something else.
pub async fn watch(t: Target, stop: CancellationToken, timing: Timing, now: fn() -> i64) -> Option<i64> {
    info!(host = %t.host, path = %t.path, "watching the spot reclaim notice");
    let mut reclaim_at: Option<i64> = None;
    let mut failing = false;
    loop {
        match fetch(&t).await.map(|raw| parse_answer(&raw)) {
            Ok(Some(answer)) => {
                failing = false;
                let at = match answer {
                    Answer::Clear => None,
                    Answer::At(at) => Some(at),
                    Answer::Unreadable => Some(reclaim_at.unwrap_or_else(|| now() + timing.unknown_lead.as_millis() as i64)),
                };
                if let (Some(at), None) = (at, reclaim_at) {
                    warn!(in_s = (at - now()) / 1000, "spot reclaim notice: every client is dropped {} s before the reclaim",
                        timing.stop_before.as_secs());
                }
                // A notice is never withdrawn; a later 404 is a metadata hiccup, so keep the time.
                reclaim_at = at.or(reclaim_at);
            }
            Ok(None) => debug!("spot notice: unexpected metadata answer"),
            Err(e) => {
                if !failing {
                    warn!("spot notice: metadata not reachable: {e}");
                }
                failing = true;
            }
        }
        let mut wait = timing.every;
        if let Some(at) = reclaim_at {
            let left = at - timing.stop_before.as_millis() as i64 - now();
            if left <= 0 {
                warn!("spot reclaim due: dropping every client and refusing new connections");
                stop.cancel();
                return Some(at);
            }
            wait = wait.min(Duration::from_millis(left as u64));
        }
        tokio::select! {
            _ = stop.cancelled() => return None,
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_metadata_urls() {
        assert_eq!(
            Target::parse("http://100.100.100.200/latest/meta-data/instance/spot/termination-time"),
            Some(Target { host: "100.100.100.200".into(), port: 80, path: "/latest/meta-data/instance/spot/termination-time".into() })
        );
        assert_eq!(Target::parse("http://127.0.0.1:8080").unwrap().path, "/");
        assert_eq!(Target::parse("http://127.0.0.1:8080/x").unwrap().port, 8080);
        for bad in ["https://a/b", "a/b", "http://", "http://h:port/x", "http://u@h/x", "http://h/a b"] {
            assert_eq!(Target::parse(bad), None, "{bad}");
        }
    }

    #[test]
    fn parses_reclaim_times_as_utc() {
        assert_eq!(parse_utc_ms("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(parse_utc_ms("2015-01-05T18:02:00Z"), Some(1_420_480_920_000));
        assert_eq!(parse_utc_ms("2015-01-05 18:02:00"), Some(1_420_480_920_000));
        assert_eq!(parse_utc_ms("2026-12-24T00:00:00.123Z"), Some(1_798_070_400_000));
        assert_eq!(parse_utc_ms("2024-02-29T12:00:00Z"), Some(1_709_208_000_000));
        for bad in ["", "soon", "2015-13-01T00:00:00Z", "2015-01-05T25:00:00Z", "2015-01-05", "2015-01-05T18:02"] {
            assert_eq!(parse_utc_ms(bad), None, "{bad}");
        }
    }

    #[test]
    fn reads_the_answer() {
        assert_eq!(parse_answer(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n"), Some(Answer::Clear));
        assert_eq!(parse_answer(b"HTTP/1.0 200 OK\r\n\r\n2015-01-05T18:02:00Z\n"), Some(Answer::At(1_420_480_920_000)));
        assert_eq!(parse_answer(b"HTTP/1.0 200 OK\r\n\r\nterminate"), Some(Answer::Unreadable));
        assert_eq!(parse_answer(b"HTTP/1.0 500 Oops\r\n\r\n"), None);
        assert_eq!(parse_answer(b""), None);
    }
}
