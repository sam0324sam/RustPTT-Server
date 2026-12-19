//! Location files and the writer thread: the only location code that touches disk.
//!
//! Voice comes first (the VPS has one vCPU), so every file operation runs on one dedicated
//! `std::thread`, never on a tokio thread, and never while the store mutex is held: the mutex
//! is taken only around `merge`, `export` and `remove_stale`.
//!
//! Layout of `<loc_dir>`:
//! - `.rustptt-locations`: marker file holding a disk ID. Files are written only while it is
//!   present and unchanged since the writer entered disk mode.
//! - `YYYY-MM-DD.jsonl`: accepted fixes by the fix's own UTC+8 date, one JSON object per line
//!   (see [`jsonl_line`]), fsynced after every batch.
//! - `latest.json`: everyone's last-known state ([`LatestFile`]), at most every 5 s, written to a
//!   temporary file, fsynced, renamed, then the directory fsynced.
//!
//! The writer is either in disk mode or memory-only mode. Memory-only keeps up to 20,000 jsonl
//! lines and checks for the marker every poll interval (30 s). When it appears the writer loads
//! the disk, merges it into the store, appends the buffered lines that are not on disk yet, and
//! rewrites `latest.json`. Startup goes through the same path. Errors are logged, never fatal.

use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
#[cfg(unix)]
use std::fs::Permissions;
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Context;
use serde::{Deserialize, Serialize};
use tracing::{debug, info, warn};

use crate::location::{utc8_date, LatestFile, LocationStore};
use crate::proto::mp;

/// Marker file name. Its content is an opaque disk ID.
const MARKER: &str = ".rustptt-locations";
const LATEST: &str = "latest.json";
const LATEST_TMP: &str = "latest.json.tmp";
/// `latest.json` is rewritten at most this often (flush and prune bypass it).
const LATEST_INTERVAL: Duration = Duration::from_secs(5);
/// jsonl lines kept in memory-only mode; the oldest are dropped beyond this.
const MAX_BUFFER: usize = 20_000;
/// Files and members older than this many days are pruned.
const RETAIN_DAYS: i64 = 14;
const DAY_MS: i64 = 86_400_000;
// Unix modes; on other systems (Windows) the files inherit the data directory's ACL.
#[cfg(unix)]
const DIR_MODE: u32 = 0o700;
#[cfg(unix)]
const FILE_MODE: u32 = 0o600;
/// How long dropping the writer waits for its thread to finish.
const DROP_WAIT: Duration = Duration::from_secs(2);

/// Wall-clock time in UTC epoch milliseconds.
pub(crate) fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

/// Where location files go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LocDir {
    /// `<data_dir>/locations`: the server creates the directory (0700) and the marker (0600).
    Owned(PathBuf),
    /// `RUSTPTT_LOCATION_DIR`: written only while the marker already exists. The server never
    /// creates the marker or the directory.
    Guarded(PathBuf),
}

impl LocDir {
    pub fn path(&self) -> &Path {
        match self {
            LocDir::Owned(p) | LocDir::Guarded(p) => p,
        }
    }
}

/// One jsonl row: the member's display name plus the proto fields of the fix.
#[derive(Serialize, Deserialize)]
struct JsonlRow {
    name: String,
    seq: u64,
    time_ms: i64,
    lat_e7: i32,
    lon_e7: i32,
    acc_dm: u32,
    alt_m: i32,
    source: u32,
}

/// One jsonl line for `name`'s fix, without the trailing newline. The member key is
/// `name.to_lowercase()`.
pub fn jsonl_line(name: &str, f: &mp::RustpttFix) -> String {
    let row = JsonlRow {
        name: name.to_string(),
        seq: f.seq(),
        time_ms: f.time_ms(),
        lat_e7: f.lat_e7(),
        lon_e7: f.lon_e7(),
        acc_dm: f.acc_dm(),
        alt_m: f.alt_m(),
        source: f.source(),
    };
    serde_json::to_string(&row).expect("plain struct serializes")
}

/// Parse jsonl text into `(name, fix)` rows; returns the rows and how many lines were skipped.
fn parse_rows(text: &str) -> (Vec<(String, mp::RustpttFix)>, usize) {
    let mut rows = Vec::new();
    let mut bad = 0;
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        match serde_json::from_str::<JsonlRow>(line) {
            Ok(r) => rows.push((
                r.name,
                mp::RustpttFix {
                    seq: Some(r.seq),
                    time_ms: Some(r.time_ms),
                    lat_e7: Some(r.lat_e7),
                    lon_e7: Some(r.lon_e7),
                    acc_dm: Some(r.acc_dm),
                    alt_m: Some(r.alt_m),
                    source: Some(r.source),
                },
            )),
            Err(_) => bad += 1,
        }
    }
    (rows, bad)
}

/// Read a whole jsonl file; a missing file is empty. Unparsable lines are skipped with one warning.
fn read_rows(path: &Path) -> io::Result<Vec<(String, mp::RustpttFix)>> {
    let bytes = match fs::read(path) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let (rows, bad) = parse_rows(&String::from_utf8_lossy(&bytes));
    if bad > 0 {
        warn!(path = %path.display(), skipped = bad, "locations: skipped unreadable jsonl lines");
    }
    Ok(rows)
}

fn jsonl_path(dir: &Path, date: &str) -> PathBuf {
    dir.join(format!("{date}.jsonl"))
}

/// Read `latest.json` and today's (UTC+8) jsonl. An unparsable `latest.json` is renamed to
/// `latest.json.corrupt-<now_ms>` and an empty state is returned; unparsable jsonl lines are
/// skipped. Missing files are empty.
pub fn load(dir: &Path, now_ms: i64) -> anyhow::Result<(LatestFile, Vec<(String, mp::RustpttFix)>)> {
    let latest_path = dir.join(LATEST);
    let latest = match fs::read(&latest_path) {
        Ok(bytes) => match serde_json::from_slice::<LatestFile>(&bytes) {
            Ok(l) => l,
            Err(e) => {
                let aside = dir.join(format!("{LATEST}.corrupt-{now_ms}"));
                warn!(error = %e, to = %aside.display(), "locations: latest.json is corrupt, setting it aside");
                fs::rename(&latest_path, &aside).context("set aside corrupt latest.json")?;
                LatestFile::default()
            }
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => LatestFile::default(),
        Err(e) => return Err(e).context("read latest.json"),
    };
    let rows = read_rows(&jsonl_path(dir, &utc8_date(now_ms))).context("read today's jsonl")?;
    Ok((latest, rows))
}

/// Create a file that must not exist yet with mode 0600 (chmod again so umask does not matter).
fn create_private(path: &Path) -> io::Result<File> {
    let mut o = OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    o.mode(FILE_MODE);
    let f = o.open(path)?;
    #[cfg(unix)]
    f.set_permissions(Permissions::from_mode(FILE_MODE))?;
    Ok(f)
}

/// fsync a directory so a new or renamed entry in it is durable. Unix only: Windows cannot open
/// a directory as a file (File::open fails with "access denied"), and NTFS journals the entry.
#[cfg(unix)]
fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> io::Result<()> {
    Ok(())
}

/// Append `text` (whole lines, each ending in `\n`) to `path`, creating it 0600, then fsync.
/// A last line cut short (power loss) is closed first so the new rows stay parseable.
fn append_text(dir: &Path, path: &Path, text: &str) -> io::Result<()> {
    let mut o = OpenOptions::new();
    o.read(true).append(true).create(true);
    #[cfg(unix)]
    o.mode(FILE_MODE);
    let mut f = o.open(path)?;
    let meta = f.metadata()?;
    #[cfg(unix)]
    if meta.permissions().mode() & 0o777 != FILE_MODE {
        f.set_permissions(Permissions::from_mode(FILE_MODE))?;
    }
    let mut buf = String::with_capacity(text.len() + 1);
    if meta.len() > 0 {
        let mut last = [0u8; 1];
        f.seek(SeekFrom::Start(meta.len() - 1))?;
        f.read_exact(&mut last)?;
        if last[0] != b'\n' {
            buf.push('\n');
        }
    }
    buf.push_str(text);
    f.write_all(buf.as_bytes())?;
    f.sync_data()?;
    if meta.len() == 0 {
        sync_dir(dir)?; // new file: make its directory entry durable too
    }
    Ok(())
}

/// A jsonl line waiting to be written, with its date and dedup key.
struct Line {
    date: String,
    key: String,
    seq: u64,
    time_ms: i64,
    text: String,
}

impl Line {
    fn new(name: &str, f: &mp::RustpttFix) -> Self {
        Line {
            date: utc8_date(f.time_ms()),
            key: name.to_lowercase(),
            seq: f.seq(),
            time_ms: f.time_ms(),
            text: jsonl_line(name, f),
        }
    }
}

enum Cmd {
    /// Display name and accepted fixes; the lines are built on the writer thread.
    Append(String, Vec<mp::RustpttFix>),
    Dirty,
    Prune(i64),
    Flush(Sender<bool>),
}

/// Handle to the location writer thread. Every method only sends a message and returns at once,
/// except `flush_blocking` and `shutdown`.
pub struct LocWriter {
    tx: Option<Sender<Cmd>>,
    disk: Arc<AtomicBool>,
    /// Disconnects (returns `Err`) when the thread has ended. In a `Mutex` only so the writer
    /// is `Sync` (a `Receiver` is not) and can live in the shared `Server`; only `stop` uses it.
    done: Mutex<Option<Receiver<()>>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl LocWriter {
    /// Start the writer, checking for the marker every 30 s while in memory-only mode.
    pub fn spawn(dir: LocDir, store: Arc<Mutex<LocationStore>>) -> LocWriter {
        Self::spawn_with_poll(dir, store, Duration::from_secs(30))
    }

    /// `spawn` with a custom marker poll interval (tests use a short one).
    pub fn spawn_with_poll(dir: LocDir, store: Arc<Mutex<LocationStore>>, poll: Duration) -> LocWriter {
        let (tx, rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let disk = Arc::new(AtomicBool::new(false));
        let worker = Worker {
            dir,
            store,
            disk: disk.clone(),
            poll,
            marker: None,
            buffer: VecDeque::new(),
            buffer_warned: false,
            dirty: false,
            last_latest: None,
            next_check: Instant::now(),
        };
        let thread = std::thread::Builder::new()
            .name("loc-writer".into())
            .spawn(move || {
                let _done = done_tx; // dropped when the thread ends
                worker.run(rx);
            });
        match thread {
            Ok(h) => LocWriter { tx: Some(tx), disk, done: Mutex::new(Some(done_rx)), thread: Some(h) },
            Err(e) => {
                warn!(error = %e, "locations: memory-only, cannot start the writer thread");
                LocWriter { tx: None, disk, done: Mutex::new(None), thread: None }
            }
        }
    }

    fn send(&self, cmd: Cmd) {
        if let Some(tx) = &self.tx {
            let _ = tx.send(cmd);
        }
    }

    /// Queue accepted fixes for the jsonl file of each fix's UTC+8 date. Never blocks.
    pub fn append(&self, name: &str, fixes: &[mp::RustpttFix]) {
        if !fixes.is_empty() {
            self.send(Cmd::Append(name.to_string(), fixes.to_vec()));
        }
    }

    /// `latest.json` needs rewriting; the writer does it at most every 5 s.
    pub fn mark_dirty(&self) {
        self.send(Cmd::Dirty);
    }

    /// Delete jsonl files dated more than 14 days before `now_ms`, forget members not seen for
    /// 14 days, and rewrite `latest.json` if anyone was removed.
    pub fn prune(&self, now_ms: i64) {
        self.send(Cmd::Prune(now_ms));
    }

    /// Write `latest.json` now and wait for it, at most `timeout` (for shutdown). Everything
    /// queued before is handled first. Returns `true` if `latest.json` was written; in
    /// memory-only mode it returns `false` at once without writing.
    pub fn flush_blocking(&self, timeout: Duration) -> bool {
        let (tx, rx) = mpsc::channel();
        self.send(Cmd::Flush(tx));
        rx.recv_timeout(timeout).unwrap_or(false)
    }

    /// Whether the writer is currently writing to disk.
    pub fn is_disk_mode(&self) -> bool {
        self.disk.load(Ordering::SeqCst)
    }

    /// Stop the thread after it handles what is queued (a pending `latest.json` is written in
    /// disk mode). Returns `true` if it ended within `timeout`.
    pub fn shutdown(mut self, timeout: Duration) -> bool {
        self.stop(timeout)
    }

    fn stop(&mut self, timeout: Duration) -> bool {
        self.tx = None;
        let ended = match self.done.get_mut().unwrap_or_else(PoisonError::into_inner).take() {
            Some(done) => matches!(done.recv_timeout(timeout), Err(RecvTimeoutError::Disconnected)),
            None => true,
        };
        if let Some(h) = self.thread.take() {
            if ended {
                let _ = h.join();
            } else {
                warn!("locations: writer thread still busy, leaving it to finish");
            }
        }
        ended
    }
}

impl Drop for LocWriter {
    fn drop(&mut self) {
        if self.tx.is_some() {
            self.stop(DROP_WAIT);
        }
    }
}

enum Marker {
    Present(Vec<u8>),
    Absent(String),
}

enum Attempt {
    Entered,
    NoMarker(String),
    Failed(anyhow::Error),
}

struct Worker {
    dir: LocDir,
    store: Arc<Mutex<LocationStore>>,
    disk: Arc<AtomicBool>,
    poll: Duration,
    /// Marker content seen when disk mode was entered; `Some` exactly in disk mode.
    marker: Option<Vec<u8>>,
    /// Memory-only mode: lines not yet on disk, oldest first.
    buffer: VecDeque<Line>,
    buffer_warned: bool,
    dirty: bool,
    last_latest: Option<Instant>,
    /// Memory-only mode: when to look for the marker next.
    next_check: Instant,
}

impl Worker {
    fn store(&self) -> MutexGuard<'_, LocationStore> {
        self.store.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn dir(&self) -> &Path {
        self.dir.path()
    }

    fn run(mut self, rx: Receiver<Cmd>) {
        match self.try_disk(&rx) {
            Attempt::Entered => {}
            Attempt::NoMarker(reason) => self.memory_only(&reason),
            Attempt::Failed(e) => self.memory_only(&format!("{e:#}")),
        }
        loop {
            match rx.recv_timeout(self.wait()) {
                Ok(cmd) => self.handle(cmd),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    if self.marker.is_some() && self.dirty {
                        self.save_latest();
                    }
                    return;
                }
            }
            self.tick(&rx);
        }
    }

    /// How long to wait for the next command before `tick` has work to do.
    fn wait(&self) -> Duration {
        let now = Instant::now();
        if self.marker.is_none() {
            self.next_check.saturating_duration_since(now)
        } else if self.dirty {
            self.last_latest.map_or(Duration::ZERO, |t| (t + LATEST_INTERVAL).saturating_duration_since(now))
        } else {
            Duration::from_secs(3600)
        }
    }

    fn tick(&mut self, rx: &Receiver<Cmd>) {
        let now = Instant::now();
        if self.marker.is_none() {
            if now >= self.next_check {
                match self.try_disk(rx) {
                    Attempt::Entered => {}
                    Attempt::NoMarker(reason) => debug!(reason, "locations: still memory-only"),
                    Attempt::Failed(e) => {
                        warn!(error = %format!("{e:#}"), "locations: marker found but the disk cannot be used, still memory-only")
                    }
                }
                if self.marker.is_none() {
                    self.next_check = Instant::now() + self.poll;
                }
            }
        } else if self.dirty && self.last_latest.is_none_or(|t| now >= t + LATEST_INTERVAL) {
            self.save_latest();
        }
    }

    fn handle(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Append(name, fixes) => self.append(&name, &fixes),
            Cmd::Dirty => self.dirty = true,
            Cmd::Prune(now_ms) => self.prune(now_ms),
            Cmd::Flush(reply) => {
                let wrote = self.marker.is_some() && self.save_latest();
                let _ = reply.send(wrote);
            }
        }
    }

    fn append(&mut self, name: &str, fixes: &[mp::RustpttFix]) {
        let lines: Vec<Line> = fixes.iter().map(|f| Line::new(name, f)).collect();
        if self.marker.is_some() {
            match self.check_marker().and_then(|()| self.write_lines(&lines, false)) {
                Ok(()) => return,
                Err(e) => self.memory_only(&format!("{e:#}")),
            }
        }
        self.buffer.extend(lines);
        if self.buffer.len() > MAX_BUFFER {
            let excess = self.buffer.len() - MAX_BUFFER;
            self.buffer.drain(..excess);
            if !self.buffer_warned {
                self.buffer_warned = true;
                warn!(max = MAX_BUFFER, "locations: memory-only buffer full, dropping the oldest points");
            }
        }
    }

    /// Append lines to their date files. With `dedup`, lines whose `(key, seq, time_ms)` is
    /// already in the file are skipped.
    fn write_lines<'a>(&self, lines: impl IntoIterator<Item = &'a Line>, dedup: bool) -> anyhow::Result<()> {
        let dir = self.dir();
        let mut groups: BTreeMap<&str, Vec<&Line>> = BTreeMap::new();
        for l in lines {
            groups.entry(l.date.as_str()).or_default().push(l);
        }
        for (date, group) in groups {
            let path = jsonl_path(dir, date);
            let todo: Vec<&Line> = if dedup {
                let on_disk: HashSet<(String, u64, i64)> = read_rows(&path)
                    .with_context(|| format!("read {}", path.display()))?
                    .into_iter()
                    .map(|(n, f)| (n.to_lowercase(), f.seq(), f.time_ms()))
                    .collect();
                group.into_iter().filter(|l| !on_disk.contains(&(l.key.clone(), l.seq, l.time_ms))).collect()
            } else {
                group
            };
            if todo.is_empty() {
                continue;
            }
            let text: String = todo.iter().map(|l| format!("{}\n", l.text)).collect();
            append_text(dir, &path, &text).with_context(|| format!("append {}", path.display()))?;
        }
        Ok(())
    }

    fn prune(&mut self, now_ms: i64) {
        let before = now_ms - RETAIN_DAYS * DAY_MS;
        let removed = self.store().remove_stale(before);
        let cutoff = utc8_date(before);
        self.buffer.retain(|l| l.date >= cutoff);
        if removed > 0 {
            info!(removed, "locations: forgot members not seen for {RETAIN_DAYS} days");
            self.dirty = true;
        }
        if self.marker.is_none() {
            return;
        }
        if let Err(e) = self.check_marker().and_then(|()| self.delete_old_files(&cutoff)) {
            self.memory_only(&format!("{e:#}"));
            return;
        }
        if removed > 0 {
            self.save_latest();
        }
    }

    /// Delete `YYYY-MM-DD.jsonl` files dated before `cutoff`.
    fn delete_old_files(&self, cutoff: &str) -> anyhow::Result<()> {
        let dir = self.dir();
        for entry in fs::read_dir(dir).context("list location dir")? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(date) = name.to_str().and_then(|n| n.strip_suffix(".jsonl")) else { continue };
            let is_date = date.len() == 10
                && date.bytes().enumerate().all(|(i, b)| if i == 4 || i == 7 { b == b'-' } else { b.is_ascii_digit() });
            if is_date && date < cutoff {
                match fs::remove_file(entry.path()) {
                    Ok(()) => info!(file = %entry.path().display(), "locations: deleted old track file"),
                    Err(e) => warn!(file = %entry.path().display(), error = %e, "locations: cannot delete old track file"),
                }
            }
        }
        Ok(())
    }

    /// Check the marker and write `latest.json`; on failure switch to memory-only. Returns
    /// whether the file was written.
    fn save_latest(&mut self) -> bool {
        match self.check_marker().and_then(|()| self.write_latest()) {
            Ok(()) => {
                self.dirty = false;
                self.last_latest = Some(Instant::now());
                true
            }
            Err(e) => {
                self.memory_only(&format!("{e:#}"));
                false
            }
        }
    }

    /// Export the store (under the lock) and write it atomically (without the lock).
    fn write_latest(&self) -> anyhow::Result<()> {
        let latest = self.store().export();
        let json = serde_json::to_vec(&latest).context("encode latest.json")?;
        let dir = self.dir();
        let tmp = dir.join(LATEST_TMP);
        match fs::remove_file(&tmp) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("remove stale latest.json.tmp"),
        }
        let mut f = create_private(&tmp).context("create latest.json.tmp")?;
        f.write_all(&json).context("write latest.json.tmp")?;
        f.sync_all().context("fsync latest.json.tmp")?;
        drop(f);
        fs::rename(&tmp, dir.join(LATEST)).context("rename latest.json")?;
        sync_dir(dir).context("fsync location dir")?;
        Ok(())
    }

    /// The marker must still hold the content seen when disk mode was entered.
    fn check_marker(&self) -> anyhow::Result<()> {
        let want = self.marker.as_deref().context("not in disk mode")?;
        match fs::read(self.dir().join(MARKER)) {
            Ok(got) if got == want => Ok(()),
            Ok(_) => anyhow::bail!("marker file changed (another disk?)"),
            Err(e) => Err(e).context("marker file missing"),
        }
    }

    /// Owned: make sure the directory and the marker exist (errors are real failures).
    /// Guarded: only read the marker; any read error means the disk is not there.
    fn read_or_create_marker(&self) -> anyhow::Result<Marker> {
        let dir = self.dir();
        let marker = dir.join(MARKER);
        if let LocDir::Owned(_) = self.dir {
            let mut b = DirBuilder::new();
            b.recursive(true);
            #[cfg(unix)]
            b.mode(DIR_MODE);
            b.create(dir).context("create location dir")?;
            #[cfg(unix)]
            {
                let perms = fs::metadata(dir).context("stat location dir")?.permissions();
                if perms.mode() & 0o777 != DIR_MODE {
                    fs::set_permissions(dir, Permissions::from_mode(DIR_MODE)).context("chmod location dir")?;
                }
            }
            if !marker.exists() {
                let id = format!("{:032x}\n", rand::random::<u128>());
                let mut f = create_private(&marker).context("create marker file")?;
                f.write_all(id.as_bytes()).context("write marker file")?;
                f.sync_all().context("fsync marker file")?;
                sync_dir(dir).context("fsync location dir")?;
            }
            let id = fs::read(&marker).context("read marker file")?;
            anyhow::ensure!(!id.is_empty(), "marker file {} is empty", marker.display());
            return Ok(Marker::Present(id));
        }
        Ok(match fs::read(&marker) {
            Ok(id) if !id.is_empty() => Marker::Present(id),
            Ok(_) => Marker::Absent(format!("marker file {} is empty", marker.display())),
            Err(e) => Marker::Absent(format!("no marker file {}: {e}", marker.display())),
        })
    }

    /// Memory-only → disk once the marker is there. Appends already queued are buffered first,
    /// so points the store accepted before the merge are de-duplicated against the disk too.
    /// The first other queued command is handled after the attempt, keeping the order.
    fn try_disk(&mut self, rx: &Receiver<Cmd>) -> Attempt {
        let id = match self.read_or_create_marker() {
            Ok(Marker::Present(id)) => id,
            Ok(Marker::Absent(reason)) => return Attempt::NoMarker(reason),
            Err(e) => return Attempt::Failed(e),
        };
        let mut pending = None;
        while let Ok(cmd) = rx.try_recv() {
            match cmd {
                Cmd::Append(name, fixes) => self.append(&name, &fixes),
                Cmd::Dirty => self.dirty = true,
                other => {
                    pending = Some(other);
                    break;
                }
            }
        }
        let result = self.enter_disk(id);
        if let Some(cmd) = pending {
            self.handle(cmd);
        }
        match result {
            Ok(()) => Attempt::Entered,
            Err(e) => Attempt::Failed(e),
        }
    }

    /// Load, merge, write the buffered lines that are not on disk yet, rewrite `latest.json`.
    /// Leaves the writer memory-only on any error.
    fn enter_disk(&mut self, id: Vec<u8>) -> anyhow::Result<()> {
        let now = now_ms();
        // 1. Read the files, without the store lock.
        let (latest, today) = load(self.dir(), now)?;
        // 2. Merge under the lock, no I/O.
        self.store().merge(latest, today, now);
        // 3. Buffered lines, skipping rows already on disk.
        self.write_lines(self.buffer.iter(), true)?;
        self.buffer.clear();
        self.buffer_warned = false;
        // 4. Export and rewrite latest.json.
        self.write_latest()?;
        self.marker = Some(id);
        self.dirty = false;
        self.last_latest = Some(Instant::now());
        self.disk.store(true, Ordering::SeqCst);
        info!(dir = %self.dir().display(), "locations: disk mode");
        Ok(())
    }

    fn memory_only(&mut self, reason: &str) {
        self.marker = None;
        self.disk.store(false, Ordering::SeqCst);
        self.next_check = Instant::now() + self.poll;
        warn!(dir = %self.dir().display(), reason, "locations: memory-only, keeping points in memory until the marker is back");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::location::{utc8_date, FixRow, LatestMember};
    use std::collections::HashSet;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    const DAY: i64 = 86_400_000;
    const WAIT: Duration = Duration::from_secs(3);
    /// Long enough that a test never sees a re-check of the marker.
    const NO_POLL: Duration = Duration::from_secs(3600);

    fn now() -> i64 {
        super::now_ms()
    }

    fn fix(seq: u64, t: i64) -> mp::RustpttFix {
        mp::RustpttFix {
            seq: Some(seq),
            time_ms: Some(t),
            lat_e7: Some(409_600_000),
            lon_e7: Some(1_154_500_000),
            acc_dm: Some(80),
            alt_m: Some(1_200),
            source: Some(1),
        }
    }

    fn new_store() -> Arc<Mutex<LocationStore>> {
        Arc::new(Mutex::new(LocationStore::new()))
    }

    /// Polls `f` every 10 ms for at most 3 s.
    fn wait_until(f: impl Fn() -> bool) -> bool {
        let end = Instant::now() + WAIT;
        while Instant::now() < end {
            if f() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        f()
    }

    fn jsonl(dir: &Path, t: i64) -> PathBuf {
        dir.join(format!("{}.jsonl", utc8_date(t)))
    }

    fn lines(path: &Path) -> Vec<String> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .filter(|l| !l.is_empty())
            .map(str::to_string)
            .collect()
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn file_names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    fn keys(latest: &LatestFile) -> Vec<String> {
        let mut v: Vec<String> = latest.members.iter().map(|m| m.key.clone()).collect();
        v.sort();
        v
    }

    #[test]
    fn owned_dir_creates_marker_and_restores_after_restart() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("locations");
        let store = new_store();
        let w = LocWriter::spawn_with_poll(LocDir::Owned(dir.clone()), store.clone(), NO_POLL);
        assert!(wait_until(|| w.is_disk_mode()));
        #[cfg(unix)]
        {
            assert_eq!(mode(&dir), 0o700);
            assert_eq!(mode(&dir.join(MARKER)), 0o600);
        }
        assert!(!std::fs::read(dir.join(MARKER)).unwrap().is_empty());

        let t = now();
        let r = store.lock().unwrap().ingest("Hiyoko", &[fix(1, t - 2_000), fix(2, t - 1_000)], None, t);
        assert_eq!(r.accepted.len(), 2);
        w.append("Hiyoko", &r.accepted);
        w.mark_dirty();
        assert!(w.flush_blocking(WAIT));
        drop(w);

        #[cfg(unix)]
        {
            assert_eq!(mode(&dir.join(LATEST)), 0o600);
            assert_eq!(mode(&jsonl(&dir, t)), 0o600);
        }
        let (latest, rows) = load(&dir, now()).unwrap();
        assert_eq!(latest.members.len(), 1);
        let m = &latest.members[0];
        assert_eq!((m.key.as_str(), m.name.as_str(), m.last_seq), ("hiyoko", "Hiyoko", 2));
        assert_eq!(m.last_fix.as_ref().map(|f| (f.seq, f.time_ms)), Some((2, t - 1_000)));
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|(n, _)| n == "Hiyoko"));
        let mut got: Vec<(u64, i64)> = rows.iter().map(|(_, f)| (f.seq(), f.time_ms())).collect();
        got.sort();
        assert_eq!(got, vec![(1, t - 2_000), (2, t - 1_000)]);
        assert_eq!(rows[0].1.lat_e7(), 409_600_000);
        assert_eq!(rows[0].1.alt_m(), 1_200);
    }

    #[test]
    fn restart_keeps_dedup_state() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("locations");
        let t = now();
        let pts = [fix(1, t - 2_000), fix(2, t - 1_000)];
        {
            let a = new_store();
            let w = LocWriter::spawn_with_poll(LocDir::Owned(dir.clone()), a.clone(), NO_POLL);
            let r = a.lock().unwrap().ingest("Hiyoko", &pts, None, t);
            w.append("Hiyoko", &r.accepted);
            w.mark_dirty();
            assert!(w.flush_blocking(WAIT));
        }
        let mut b = LocationStore::new();
        let (latest, rows) = load(&dir, now()).unwrap();
        b.merge(latest, rows, now());
        let r = b.ingest("hiyoko", &pts, None, now());
        assert_eq!(r.accepted.len(), 0);
        assert_eq!(r.ack, Some(2));
    }

    #[test]
    fn appends_land_in_fix_date_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("locations");
        let w = LocWriter::spawn_with_poll(LocDir::Owned(dir.clone()), new_store(), NO_POLL);
        let t = now();
        w.append("Hiyoko", &[fix(1, t - DAY), fix(2, t)]);
        assert!(w.flush_blocking(WAIT));
        let (y, d) = (jsonl(&dir, t - DAY), jsonl(&dir, t));
        assert_ne!(y, d);
        assert_eq!(lines(&y), vec![jsonl_line("Hiyoko", &fix(1, t - DAY))]);
        assert_eq!(lines(&d), vec![jsonl_line("Hiyoko", &fix(2, t))]);
    }

    #[test]
    fn guarded_dir_without_marker_never_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let w = LocWriter::spawn_with_poll(LocDir::Guarded(tmp.path().to_path_buf()), new_store(), NO_POLL);
        w.append("Hiyoko", &[fix(1, now())]);
        w.mark_dirty();
        assert!(!w.flush_blocking(WAIT));
        assert!(file_names(tmp.path()).is_empty());
        assert!(!w.is_disk_mode());
        drop(w);

        // A missing directory is not created either.
        let missing = tmp.path().join("not-mounted");
        let w = LocWriter::spawn_with_poll(LocDir::Guarded(missing.clone()), new_store(), NO_POLL);
        w.append("Hiyoko", &[fix(1, now())]);
        w.mark_dirty();
        assert!(!w.flush_blocking(WAIT));
        assert!(!w.is_disk_mode());
        assert!(!missing.exists());
        assert!(file_names(tmp.path()).is_empty());
    }

    #[test]
    fn memory_mode_then_marker_appears_merges_without_loss() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        let t = now();
        // Already on disk, written by an earlier run: member "Old" with three rows today.
        let old: Vec<mp::RustpttFix> = (1..=3).map(|s| fix(s, t - 10_000 + s as i64)).collect();
        let latest = LatestFile {
            version: 1,
            members: vec![LatestMember {
                key: "old".into(),
                name: "Old".into(),
                last_seq: 3,
                last_time_ms: old[2].time_ms(),
                last_seen_ms: t - 5_000,
                last_fix: Some(FixRow::from_proto(&old[2])),
                ..Default::default()
            }],
        };
        std::fs::write(dir.join(LATEST), serde_json::to_vec(&latest).unwrap()).unwrap();
        let text: String = old.iter().map(|f| jsonl_line("Old", f) + "\n").collect();
        std::fs::write(jsonl(&dir, t), text).unwrap();

        let store = new_store();
        let w = LocWriter::spawn_with_poll(LocDir::Guarded(dir.clone()), store.clone(), Duration::from_millis(50));
        assert!(!w.flush_blocking(WAIT));
        assert!(!w.is_disk_mode());

        let r = store.lock().unwrap().ingest("New", &[fix(1, t - 2_000), fix(2, t - 1_000)], None, t);
        assert_eq!(r.accepted.len(), 2);
        w.append("New", &r.accepted);
        // A resend of a row already on disk: the fresh store accepts it, the merge must not
        // write it twice.
        let r = store.lock().unwrap().ingest("Old", &old[..1], None, t);
        assert_eq!(r.accepted.len(), 1);
        w.append("Old", &r.accepted);
        w.mark_dirty();

        std::fs::write(dir.join(MARKER), "disk-id\n").unwrap();
        assert!(wait_until(|| w.is_disk_mode()));

        let (latest, rows) = load(&dir, now()).unwrap();
        assert_eq!(keys(&latest), vec!["new".to_string(), "old".to_string()]);
        let file = lines(&jsonl(&dir, t));
        assert_eq!(file.len(), 5);
        assert_eq!(rows.len(), 5);
        let uniq: HashSet<(String, u64, i64)> =
            rows.iter().map(|(n, f)| (n.to_lowercase(), f.seq(), f.time_ms())).collect();
        assert_eq!(uniq.len(), 5);
        // The store now knows the disk state too.
        let st = store.lock().unwrap().export();
        assert_eq!(keys(&st), vec!["new".to_string(), "old".to_string()]);
    }

    #[test]
    fn marker_removed_while_running_switches_to_memory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        std::fs::write(dir.join(MARKER), "disk-id\n").unwrap();
        let w = LocWriter::spawn_with_poll(LocDir::Guarded(dir.clone()), new_store(), NO_POLL);
        assert!(wait_until(|| w.is_disk_mode()));
        assert!(dir.join(LATEST).exists());

        std::fs::remove_file(dir.join(MARKER)).unwrap();
        std::fs::remove_file(dir.join(LATEST)).unwrap();
        assert!(file_names(&dir).is_empty());
        w.append("Hiyoko", &[fix(1, now())]);
        w.mark_dirty();
        assert!(!w.flush_blocking(WAIT));
        assert!(!w.is_disk_mode());
        assert!(file_names(&dir).is_empty());
    }

    #[test]
    fn marker_id_change_switches_to_memory() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();
        std::fs::write(dir.join(MARKER), "disk-a\n").unwrap();
        let w = LocWriter::spawn_with_poll(LocDir::Guarded(dir.clone()), new_store(), NO_POLL);
        assert!(wait_until(|| w.is_disk_mode()));

        std::fs::write(dir.join(MARKER), "disk-b\n").unwrap();
        let t = now();
        w.append("Hiyoko", &[fix(1, t)]);
        assert!(!w.flush_blocking(WAIT));
        assert!(!w.is_disk_mode());
        assert!(!jsonl(&dir, t).exists());
    }

    #[test]
    fn corrupt_latest_is_set_aside() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let t = now();
        std::fs::write(dir.join(LATEST), "{garbage").unwrap();
        let good = jsonl_line("Hiyoko", &fix(1, t - 1_000));
        let cut = jsonl_line("Hiyoko", &fix(2, t));
        let cut = &cut[..cut.len() / 2];
        std::fs::write(jsonl(dir, t), format!("{good}\n{cut}")).unwrap();

        let (latest, rows) = load(dir, t).unwrap();
        assert!(latest.members.is_empty());
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].0.as_str(), rows[0].1.seq()), ("Hiyoko", 1));
        let names = file_names(dir);
        assert!(!names.contains(&LATEST.to_string()));
        assert!(names.iter().any(|n| n.starts_with("latest.json.corrupt-")), "{names:?}");
    }

    #[test]
    fn append_after_truncated_line_starts_a_new_line() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("locations");
        let w = LocWriter::spawn_with_poll(LocDir::Owned(dir.clone()), new_store(), NO_POLL);
        assert!(wait_until(|| w.is_disk_mode()));
        let t = now();
        std::fs::write(jsonl(&dir, t), "{\"name\":\"Hiy").unwrap();
        w.append("Hiyoko", &[fix(1, t)]);
        assert!(w.flush_blocking(WAIT));
        let (_, rows) = load(&dir, t).unwrap();
        assert_eq!(rows.len(), 1);
    }

    #[test]
    fn prune_drops_files_and_members_older_than_14_days() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("locations");
        let t = now();
        let store = new_store();
        {
            let mut s = store.lock().unwrap();
            s.ingest("Stale", &[fix(1, t - 15 * DAY)], None, t - 15 * DAY);
            s.ingest("Fresh", &[fix(1, t - 1_000)], None, t);
        }
        let w = LocWriter::spawn_with_poll(LocDir::Owned(dir.clone()), store.clone(), NO_POLL);
        w.append("Stale", &[fix(1, t - 15 * DAY)]);
        w.append("Fresh", &[fix(1, t - 13 * DAY), fix(2, t - 1_000)]);
        assert!(w.flush_blocking(WAIT));
        let (old, kept, today) = (jsonl(&dir, t - 15 * DAY), jsonl(&dir, t - 13 * DAY), jsonl(&dir, t));
        assert!(old.exists() && kept.exists() && today.exists());
        assert_eq!(keys(&load(&dir, t).unwrap().0), vec!["fresh".to_string(), "stale".to_string()]);

        w.prune(t);
        assert!(w.flush_blocking(WAIT));
        assert!(!old.exists());
        assert!(kept.exists());
        assert!(today.exists());
        assert!(dir.join(MARKER).exists());
        assert_eq!(keys(&load(&dir, t).unwrap().0), vec!["fresh".to_string()]);
        assert_eq!(keys(&store.lock().unwrap().export()), vec!["fresh".to_string()]);
    }

    #[test]
    fn shutdown_ends_the_thread_in_both_modes() {
        let tmp = tempfile::tempdir().unwrap();
        let w = LocWriter::spawn_with_poll(LocDir::Owned(tmp.path().join("l")), new_store(), NO_POLL);
        assert!(wait_until(|| w.is_disk_mode()));
        assert!(w.shutdown(WAIT));
        let w = LocWriter::spawn_with_poll(LocDir::Guarded(tmp.path().join("g")), new_store(), NO_POLL);
        assert!(!w.flush_blocking(WAIT));
        assert!(w.shutdown(WAIT));
    }
}
