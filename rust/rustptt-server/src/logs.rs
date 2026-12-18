//! Log uploads from radios and phones: stored as gzip files under
//! `<data_dir>/logs/<name>/<YYYY-MM-DD>/<HHMMSS>-<reason>.log.gz` (UTC+8), pruned by age and
//! total size, plus remote log requests queued as files in `<data_dir>/requests/`.

use crate::location::utc8_date;
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tracing::{debug, info, warn};

/// Largest accepted `data` of one upload.
pub const MAX_UPLOAD: usize = 900 * 1024;
/// Uploads accepted per person per hour.
pub const MAX_UPLOADS_PER_HOUR: u32 = 12;
/// Uploads accepted per hour across all names (names are client-chosen, so this bounds a rotator).
pub const MAX_UPLOADS_PER_HOUR_TOTAL: u32 = 120;
/// Logs older than this are deleted.
pub const RETENTION_DAYS: i64 = 14;
/// Total size cap of the logs directory; the oldest files go first.
pub const MAX_TOTAL: u64 = 500 * 1024 * 1024;
/// A request for a person who never comes online is dropped after this long.
pub const REQUEST_TTL_MS: i64 = 24 * 3_600_000;

const UTC8_MS: i64 = 8 * 3_600_000;
const DAY_MS: i64 = 86_400_000;
const HOUR_MS: i64 = 3_600_000;

/// `reason` reduced to `[a-z0-9_-]`, at most 16 characters, `unknown` when nothing is left.
pub fn sanitize_reason(r: &str) -> String {
    let s: String = r
        .to_lowercase()
        .chars()
        .filter(|c| matches!(c, 'a'..='z' | '0'..='9' | '_' | '-'))
        .take(16)
        .collect();
    if s.is_empty() { "unknown".into() } else { s }
}

/// The directory name for a person: lowercase, with anything that could escape the logs
/// directory (separators, a leading dot, control characters) replaced.
pub fn dir_name(name: &str) -> String {
    let mut s: String = name
        .to_lowercase()
        .chars()
        .map(|c| if c.is_control() || matches!(c, '/' | '\\' | ':') { '_' } else { c })
        .collect();
    if s.starts_with('.') {
        s.replace_range(..1, "_");
    }
    if s.is_empty() { "unknown".into() } else { s }
}

fn hms(now_ms: i64) -> String {
    let s = (now_ms + UTC8_MS).rem_euclid(DAY_MS) / 1000;
    format!("{:02}{:02}{:02}", s / 3600, s % 3600 / 60, s % 60)
}

pub fn log_path(data_dir: &Path, name: &str, now_ms: i64, reason: &str) -> PathBuf {
    data_dir
        .join("logs")
        .join(dir_name(name))
        .join(utc8_date(now_ms))
        .join(format!("{}-{}.log.gz", hms(now_ms), sanitize_reason(reason)))
}

/// Writes one upload (directories 0700, file 0600); a second file in the same second gets
/// `-2`, `-3`, ... before the extension.
pub async fn save_log(data_dir: &Path, name: &str, reason: &str, data: &[u8], now_ms: i64) -> anyhow::Result<PathBuf> {
    use tokio::io::AsyncWriteExt;
    let first = log_path(data_dir, name, now_ms, reason);
    let dir = first.parent().expect("log path has a parent").to_path_buf();
    let mut b = tokio::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    b.mode(0o700);
    b.create(&dir).await?;
    let stem = first.file_name().and_then(|f| f.to_str()).and_then(|f| f.strip_suffix(".log.gz")).unwrap_or("log").to_string();
    for n in 1..=1000u32 {
        let path = if n == 1 { first.clone() } else { dir.join(format!("{stem}-{n}.log.gz")) };
        let mut o = tokio::fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        o.mode(0o600);
        match o.open(&path).await {
            Ok(mut f) => {
                let r = async {
                    f.write_all(data).await?;
                    f.flush().await
                }
                .await;
                if let Err(e) = r {
                    drop(f);
                    let _ = tokio::fs::remove_file(&path).await;
                    return Err(e.into());
                }
                return Ok(path);
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e.into()),
        }
    }
    anyhow::bail!("too many logs in one second")
}

struct LogFile {
    date: String,
    file: String,
    path: PathBuf,
    size: u64,
}

async fn subdirs(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    let Ok(mut rd) = tokio::fs::read_dir(dir).await else { return out };
    while let Ok(Some(e)) = rd.next_entry().await {
        if e.file_type().await.is_ok_and(|t| t.is_dir()) {
            out.push((e.file_name().to_string_lossy().into_owned(), e.path()));
        }
    }
    out
}

/// Deletes date directories older than 14 days, then the oldest files until the total is at
/// most `max_total` bytes. Empty directories are removed. Returns the bytes left.
pub async fn prune_logs(data_dir: &Path, now_ms: i64, max_total: u64) -> u64 {
    let root = data_dir.join("logs");
    let cutoff = utc8_date(now_ms - RETENTION_DAYS * DAY_MS);
    let mut files: Vec<LogFile> = Vec::new();
    let mut name_dirs = Vec::new();
    let mut date_dirs = Vec::new();
    for (_, name_dir) in subdirs(&root).await {
        for (date, date_dir) in subdirs(&name_dir).await {
            let dated = date.len() == 10 && date.as_bytes()[4] == b'-' && date.as_bytes()[7] == b'-';
            if dated && date < cutoff {
                if let Err(e) = tokio::fs::remove_dir_all(&date_dir).await {
                    warn!("logs: removing {}: {e}", date_dir.display());
                }
                continue;
            }
            if let Ok(mut rd) = tokio::fs::read_dir(&date_dir).await {
                while let Ok(Some(e)) = rd.next_entry().await {
                    if let Ok(md) = e.metadata().await {
                        if md.is_file() {
                            files.push(LogFile { date: date.clone(), file: e.file_name().to_string_lossy().into_owned(), path: e.path(), size: md.len() });
                        }
                    }
                }
            }
            date_dirs.push(date_dir);
        }
        name_dirs.push(name_dir);
    }
    let mut total: u64 = files.iter().map(|f| f.size).sum();
    if total > max_total {
        files.sort_by(|a, b| (&a.date, &a.file, &a.path).cmp(&(&b.date, &b.file, &b.path)));
        for f in &files {
            if total <= max_total {
                break;
            }
            match tokio::fs::remove_file(&f.path).await {
                Ok(()) => total = total.saturating_sub(f.size),
                Err(e) => warn!("logs: removing {}: {e}", f.path.display()),
            }
        }
    }
    // remove_dir only succeeds on empty directories.
    for d in date_dirs.iter().chain(name_dirs.iter()) {
        let _ = tokio::fs::remove_dir(d).await;
    }
    total
}

/// Books `n` more bytes against `total` (the running size of the logs). Over `cap`, prunes
/// right away (`pruning` keeps it to one at a time) and refuses (false) when it still would
/// not fit.
pub async fn reserve(data_dir: &Path, total: &AtomicU64, pruning: &AtomicBool, cap: u64, n: u64, now_ms: i64) -> bool {
    let book = || {
        let mut cur = total.load(Ordering::Acquire);
        loop {
            let Some(next) = cur.checked_add(n).filter(|&s| s <= cap) else { return false };
            match total.compare_exchange_weak(cur, next, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return true,
                Err(now) => cur = now,
            }
        }
    };
    if book() {
        return true;
    }
    while pruning.swap(true, Ordering::AcqRel) {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    let left = prune_logs(data_dir, now_ms, cap.saturating_sub(n)).await;
    total.store(left, Ordering::Release);
    pruning.store(false, Ordering::Release);
    book()
}

/// Bytes stored under `<data_dir>/logs` (blocking; call it off the async workers).
pub fn scan_total(data_dir: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![data_dir.join("logs")];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            let Ok(md) = e.metadata() else { continue };
            if md.is_dir() {
                stack.push(e.path());
            } else if md.is_file() {
                total += md.len();
            }
        }
    }
    total
}

/// A queued request for one person's log, as stored in `requests/log-<request_id>.json`.
#[derive(Serialize, Deserialize)]
struct RequestFile {
    name: String,
    request_id: String,
    created_ms: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    pub name: String,
    pub request_id: String,
    pub path: PathBuf,
}

#[cfg(unix)]
fn chown_like(reference: &Path, path: &Path) {
    use std::os::unix::fs::MetadataExt;
    let (Ok(r), Ok(p)) = (std::fs::metadata(reference), std::fs::metadata(path)) else { return };
    // Only differs when run as root; then the server (running as the data owner) can delete it.
    if (r.uid(), r.gid()) != (p.uid(), p.gid()) {
        if let Err(e) = std::os::unix::fs::chown(path, Some(r.uid()), Some(r.gid())) {
            debug!("logs: chown {}: {e}", path.display());
        }
    }
}

/// Queues a request (for the CLI, so synchronous): `requests/log-<id>.json`, 0644, owned like
/// `data_dir`. Returns `(request_id, path)`.
pub fn write_request(data_dir: &Path, name: &str, now_ms: i64) -> anyhow::Result<(String, PathBuf)> {
    let dir = data_dir.join("requests");
    #[cfg(unix)]
    let existed = dir.is_dir();
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    if !existed {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755))?;
        chown_like(data_dir, &dir);
    }
    let mut id = [0u8; 8];
    rand::thread_rng().fill_bytes(&mut id);
    let request_id = hex::encode(id);
    let body = serde_json::to_vec(&RequestFile { name: name.to_string(), request_id: request_id.clone(), created_ms: now_ms })?;
    // Written under a name the server ignores, then renamed, so it never reads half a file.
    let tmp = dir.join(format!(".tmp-{request_id}"));
    let path = dir.join(format!("log-{request_id}.json"));
    {
        use std::io::Write;
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o644);
        let mut f = o.open(&tmp)?;
        f.write_all(&body)?;
    }
    #[cfg(unix)]
    chown_like(data_dir, &tmp);
    std::fs::rename(&tmp, &path)?;
    Ok((request_id, path))
}

/// The queued requests; those older than 24 hours are deleted on the way and not returned.
pub async fn pending_requests(data_dir: &Path, now_ms: i64) -> Vec<Request> {
    let dir = data_dir.join("requests");
    let mut out = Vec::new();
    let Ok(mut rd) = tokio::fs::read_dir(&dir).await else { return out };
    while let Ok(Some(e)) = rd.next_entry().await {
        let fname = e.file_name().to_string_lossy().into_owned();
        if !(fname.starts_with("log-") && fname.ends_with(".json")) {
            continue;
        }
        let path = e.path();
        let Ok(bytes) = tokio::fs::read(&path).await else { continue };
        let Ok(r) = serde_json::from_slice::<RequestFile>(&bytes) else {
            debug!("logs: unreadable request {}", path.display());
            continue;
        };
        if now_ms - r.created_ms > REQUEST_TTL_MS {
            info!("logs: request {} for {} expired", r.request_id, r.name);
            let _ = tokio::fs::remove_file(&path).await;
            continue;
        }
        out.push(Request { name: r.name, request_id: r.request_id, path });
    }
    out
}

/// Uploads per lowercase name in fixed one-hour windows that start at the first accepted
/// upload. Refused uploads are not counted.
pub struct RateLimiter {
    windows: HashMap<String, (i64, u32)>,
    /// The same fixed-window count over all names.
    global: (i64, u32),
    max_global: u32,
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self { windows: HashMap::new(), global: (0, 0), max_global: MAX_UPLOADS_PER_HOUR_TOTAL }
    }
}

impl RateLimiter {
    pub fn try_acquire(&mut self, name: &str, now_ms: i64) -> bool {
        if now_ms - self.global.0 >= HOUR_MS || now_ms < self.global.0 {
            self.global = (now_ms, 0);
        }
        if self.global.1 >= self.max_global {
            return false;
        }
        if self.windows.len() > 256 {
            self.windows.retain(|_, (start, _)| now_ms - *start < HOUR_MS);
        }
        let e = self.windows.entry(name.to_lowercase()).or_insert((now_ms, 0));
        if now_ms - e.0 >= HOUR_MS || now_ms < e.0 {
            *e = (now_ms, 0);
        }
        if e.1 >= MAX_UPLOADS_PER_HOUR {
            return false;
        }
        e.1 += 1;
        self.global.1 += 1;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOON: i64 = 1_797_566_400_000; // 2026-12-18 12:00:00 UTC+8

    #[test]
    fn reason_is_sanitized() {
        assert_eq!(sanitize_reason("Crash!"), "crash");
        assert_eq!(sanitize_reason(""), "unknown");
        assert_eq!(sanitize_reason("!!!"), "unknown");
        assert_eq!(sanitize_reason(&"a".repeat(40)), "a".repeat(16));
        assert_eq!(sanitize_reason("../x"), "x");
    }

    #[test]
    fn path_layout() {
        let p = log_path(Path::new("/d"), "Hiyoko", NOON, "crash");
        assert_eq!(p, Path::new("/d").join("logs").join("hiyoko").join("2026-12-18").join("120000-crash.log.gz"));
        assert_eq!(dir_name("../x/Y"), "_._x_y");
        assert_eq!(dir_name(".."), "_.");
    }

    #[tokio::test]
    async fn save_twice_in_one_second() {
        let d = tempfile::tempdir().unwrap();
        let a = save_log(d.path(), "Hiyoko", "crash", b"one", NOON).await.unwrap();
        let b = save_log(d.path(), "Hiyoko", "crash", b"two", NOON).await.unwrap();
        let c = save_log(d.path(), "Hiyoko", "crash", b"three", NOON).await.unwrap();
        assert!(a.ends_with("120000-crash.log.gz"));
        assert!(b.ends_with("120000-crash-2.log.gz"));
        assert!(c.ends_with("120000-crash-3.log.gz"));
        assert_eq!(std::fs::read(&b).unwrap(), b"two");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&a), 0o600);
            assert_eq!(mode(a.parent().unwrap()), 0o700);
            assert_eq!(mode(a.parent().unwrap().parent().unwrap()), 0o700);
        }
    }

    fn put(d: &Path, name: &str, date: &str, file: &str, size: usize) -> PathBuf {
        let dir = d.join("logs").join(name).join(date);
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join(file);
        std::fs::write(&p, vec![0u8; size]).unwrap();
        p
    }

    #[tokio::test]
    async fn prune_by_age() {
        let d = tempfile::tempdir().unwrap();
        let old = put(d.path(), "a", &utc8_date(NOON - 15 * DAY_MS), "010101-x.log.gz", 10);
        let edge = put(d.path(), "a", &utc8_date(NOON - 14 * DAY_MS), "010101-x.log.gz", 10);
        let new = put(d.path(), "a", &utc8_date(NOON), "010101-x.log.gz", 10);
        prune_logs(d.path(), NOON, u64::MAX).await;
        assert!(!old.exists() && !old.parent().unwrap().exists());
        assert!(edge.exists() && new.exists());
    }

    #[tokio::test]
    async fn prune_by_total_size_oldest_first() {
        let d = tempfile::tempdir().unwrap();
        let a = put(d.path(), "a", "2026-12-10", "100000-x.log.gz", 100);
        let b = put(d.path(), "b", "2026-12-11", "090000-x.log.gz", 100);
        let c = put(d.path(), "a", "2026-12-11", "100000-x.log.gz", 100);
        let e = put(d.path(), "b", "2026-12-17", "100000-x.log.gz", 100);
        prune_logs(d.path(), NOON, 250).await;
        assert!(!a.exists() && !b.exists(), "two oldest are gone");
        assert!(c.exists() && e.exists());
        assert!(!d.path().join("logs/a/2026-12-10").exists(), "empty date dir removed");
        prune_logs(d.path(), NOON, 0).await;
        assert!(!c.exists() && !e.exists());
    }

    #[tokio::test]
    async fn requests_round_trip_and_expire() {
        let d = tempfile::tempdir().unwrap();
        let (id, path) = write_request(d.path(), "Hiyoko", NOON).unwrap();
        assert_eq!(id.len(), 16);
        assert!(id.chars().all(|c| c.is_ascii_hexdigit()));
        assert_eq!(path, d.path().join("requests").join(format!("log-{id}.json")));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o644);
        }
        let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(v["name"], "Hiyoko");
        assert_eq!(v["request_id"], id.as_str());
        assert_eq!(v["created_ms"], NOON);
        let got = pending_requests(d.path(), NOON + 1000).await;
        assert_eq!(got, vec![Request { name: "Hiyoko".into(), request_id: id.clone(), path: path.clone() }]);
        assert!(pending_requests(d.path(), NOON + REQUEST_TTL_MS + 1).await.is_empty());
        assert!(!path.exists(), "expired request deleted");
        assert!(pending_requests(d.path(), NOON).await.is_empty());
    }

    #[tokio::test]
    async fn reserve_prunes_then_refuses_over_the_cap() {
        let d = tempfile::tempdir().unwrap();
        let old = put(d.path(), "a", "2026-12-10", "100000-x.log.gz", 100);
        let new = put(d.path(), "a", "2026-12-17", "100000-x.log.gz", 100);
        let (total, pruning) = (AtomicU64::new(scan_total(d.path())), AtomicBool::new(false));
        assert!(reserve(d.path(), &total, &pruning, 250, 40, NOON).await, "240 fits, no prune");
        assert!(old.exists());
        // 240 + 100 > 250: pruning down to 150 drops the oldest file and makes room.
        assert!(reserve(d.path(), &total, &pruning, 250, 100, NOON).await);
        assert!(!old.exists() && new.exists());
        assert_eq!(total.load(Ordering::Acquire), 200, "rescanned 100 plus the booking");
        assert!(!reserve(d.path(), &total, &pruning, 250, 300, NOON).await, "bigger than the cap itself");
        assert!(!new.exists(), "everything was pruned trying");
        assert!(!pruning.load(Ordering::Acquire), "guard released");
    }

    #[test]
    fn global_hourly_cap_spans_names() {
        let mut r = RateLimiter::default();
        for i in 0..MAX_UPLOADS_PER_HOUR_TOTAL {
            assert!(r.try_acquire(&format!("n{i}"), NOON), "upload {i}");
        }
        assert!(!r.try_acquire("fresh", NOON + 1000), "121st refused whatever the name");
        assert!(r.try_acquire("fresh", NOON + HOUR_MS), "new window");
    }

    #[tokio::test]
    async fn scan_total_matches_prune_result() {
        let d = tempfile::tempdir().unwrap();
        assert_eq!(scan_total(d.path()), 0);
        put(d.path(), "a", "2026-12-10", "100000-x.log.gz", 100);
        put(d.path(), "b", "2026-12-17", "100000-x.log.gz", 50);
        assert_eq!(scan_total(d.path()), 150);
        assert_eq!(prune_logs(d.path(), NOON, 100).await, 50);
        assert_eq!(scan_total(d.path()), 50);
    }

    #[test]
    fn rate_limit_is_per_name_and_window() {
        let mut r = RateLimiter::default();
        for _ in 0..12 {
            assert!(r.try_acquire("Hiyoko", NOON));
        }
        assert!(!r.try_acquire("hiyoko", NOON + 1000), "case-insensitive, 13th refused");
        assert!(!r.try_acquire("hiyoko", NOON + 2000), "refused ones are not counted");
        assert!(r.try_acquire("Sam", NOON));
        assert!(r.try_acquire("Hiyoko", NOON + HOUR_MS), "new window");
    }
}
