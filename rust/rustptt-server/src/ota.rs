//! APK updates over the Mumble connection: the server only reads `<ota_dir>/latest.json` and
//! `<ota_dir>/latest.apk` (written by the deploy receiver) and streams the APK to radios and
//! phones on request, resuming from any offset.

use crate::proto::{frame, mp, MsgType};
use crate::server::Client;
use mp::rustptt_ota::Kind;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tracing::{info, warn};

/// Bytes per `DATA` message (the last one may be smaller).
pub const CHUNK: usize = 256 * 1024;

/// A verified update on offer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OtaInfo {
    pub version_code: u32,
    pub version_name: String,
    pub sha256: String,
    pub size: u64,
}

#[derive(Deserialize)]
struct LatestJson {
    version_code: u32,
    version_name: String,
    sha256: String,
    size: u64,
}

/// (json mtime, json len, apk mtime, apk len): when it is unchanged the cached answer stands.
type Key = (Option<SystemTime>, u64, Option<SystemTime>, u64);

#[derive(Default)]
struct Cache {
    key: Option<Key>,
    info: Option<OtaInfo>,
    /// The sha256 last announced with "ota: offering", so a touched-but-identical file is not
    /// announced again.
    announced: Option<String>,
    /// Which of (json, apk) existed when a half-present pair was last warned about.
    warned_partial: Option<(bool, bool)>,
}

pub struct OtaStore {
    dir: PathBuf,
    cache: tokio::sync::Mutex<Cache>,
}

impl OtaStore {
    pub fn new(dir: PathBuf) -> Self {
        Self { dir, cache: tokio::sync::Mutex::new(Cache::default()) }
    }

    pub fn apk_path(&self) -> PathBuf {
        self.dir.join("latest.apk")
    }

    /// The version on offer, or None when there is none or the APK does not match its json.
    /// Stats the two files on every call; reads and hashes only when they changed (hashing runs
    /// off the async workers).
    pub async fn current(&self) -> Option<OtaInfo> {
        let json_path = self.dir.join("latest.json");
        let apk_path = self.apk_path();
        let mut cache = self.cache.lock().await;
        let (jm, am) = (tokio::fs::metadata(&json_path).await, tokio::fs::metadata(&apk_path).await);
        let (Ok(jm), Ok(am)) = (jm.as_ref(), am.as_ref()) else {
            let state = (jm.is_ok(), am.is_ok());
            // Exactly one present: say so once per state, or radios just see size 0 unexplained.
            if state.0 != state.1 && cache.warned_partial != Some(state) {
                warn!("ota: only {} exists in {}, offering nothing", if state.0 { "latest.json" } else { "latest.apk" }, self.dir.display());
            }
            cache.warned_partial = (state.0 != state.1).then_some(state);
            cache.key = None;
            cache.info = None;
            return None;
        };
        cache.warned_partial = None;
        let key: Key = (jm.modified().ok(), jm.len(), am.modified().ok(), am.len());
        if cache.key == Some(key) {
            return cache.info.clone();
        }
        let info = Self::verify(json_path, apk_path).await;
        cache.key = Some(key);
        cache.info = info.clone();
        if let Some(i) = &info {
            if cache.announced.as_deref() != Some(i.sha256.as_str()) {
                info!("ota: offering {} ({} bytes)", i.version_name, i.size);
                cache.announced = Some(i.sha256.clone());
            }
        }
        info
    }

    /// Reads the json and checks the APK's size and sha256 against it. Warns once per content
    /// (this runs only when the files changed).
    async fn verify(json_path: PathBuf, apk_path: PathBuf) -> Option<OtaInfo> {
        let raw = match tokio::fs::read(&json_path).await {
            Ok(r) => r,
            Err(e) => {
                warn!("ota: cannot read {}: {e}", json_path.display());
                return None;
            }
        };
        let meta: LatestJson = match serde_json::from_slice(&raw) {
            Ok(m) => m,
            Err(e) => {
                warn!("ota: bad latest.json, not offering: {e}");
                return None;
            }
        };
        let want_sha = meta.sha256.to_ascii_lowercase();
        let want_size = meta.size;
        let hashed = tokio::task::spawn_blocking(move || -> std::io::Result<(u64, String)> {
            let mut f = std::fs::File::open(apk_path)?;
            let mut h = Sha256::new();
            let mut buf = vec![0u8; 1 << 20];
            let mut total = 0u64;
            loop {
                let n = f.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                h.update(&buf[..n]);
                total += n as u64;
            }
            Ok((total, hex::encode(h.finalize())))
        })
        .await;
        match hashed {
            Ok(Ok((size, sha))) if size == want_size && sha == want_sha && size > 0 => Some(OtaInfo {
                version_code: meta.version_code,
                version_name: meta.version_name,
                sha256: sha,
                size,
            }),
            Ok(Ok((size, sha))) => {
                warn!(
                    "ota: latest.apk does not match latest.json (apk {size} bytes sha256 {sha}; json {want_size} bytes sha256 {want_sha}), not offering"
                );
                None
            }
            Ok(Err(e)) => {
                warn!("ota: cannot read latest.apk: {e}");
                None
            }
            Err(e) => {
                warn!("ota: verification task failed: {e}");
                None
            }
        }
    }
}

fn error_frame(msg: &str) -> bytes::Bytes {
    frame(MsgType::RustpttOta, &mp::RustpttOta { kind: Some(Kind::Error as i32), error: Some(msg.into()), ..Default::default() })
}

/// Answers a `CHECK` with `INFO` (size 0 and nothing else when no version is on offer).
pub async fn answer_check(store: Arc<OtaStore>, client: Arc<Client>) {
    let m = match store.current().await {
        Some(i) => mp::RustpttOta {
            kind: Some(Kind::Info as i32),
            version_code: Some(i.version_code),
            version_name: Some(i.version_name),
            sha256: Some(i.sha256),
            size: Some(i.size),
            ..Default::default()
        },
        None => mp::RustpttOta { kind: Some(Kind::Info as i32), size: Some(0), ..Default::default() },
    };
    client.send(frame(MsgType::RustpttOta, &m));
}

/// Answers a `GET`: validates it against the current version, then streams.
pub async fn answer_get(store: Arc<OtaStore>, client: Arc<Client>, sha256: String, offset: u64) {
    let Some(info) = store.current().await else {
        client.send(error_frame("unavailable"));
        return;
    };
    if !info.sha256.eq_ignore_ascii_case(&sha256) {
        client.send(error_frame("changed"));
        return;
    }
    if offset > info.size {
        client.send(error_frame("bad offset"));
        return;
    }
    if offset == info.size {
        return;
    }
    stream(client, store.apk_path(), offset, info.size).await;
}

/// Sends `path` from `offset` to `size` as `DATA` messages of at most `CHUNK` bytes, waiting for
/// queue room before each (a slow client is never disconnected for it). Returns early when the
/// connection closes. The file is opened once, so a replacement renamed over it mid-stream does
/// not change what this stream sends.
pub async fn stream(client: Arc<Client>, path: PathBuf, offset: u64, size: u64) {
    let mut file = match tokio::fs::File::open(&path).await {
        Ok(f) => f,
        Err(e) => {
            warn!(session = client.session, "ota: cannot open {}: {e}", path.display());
            client.send(error_frame("unavailable"));
            return;
        }
    };
    if offset > 0 {
        if let Err(e) = file.seek(std::io::SeekFrom::Start(offset)).await {
            warn!(session = client.session, "ota: seek failed: {e}");
            client.send(error_frame("unavailable"));
            return;
        }
    }
    let mut pos = offset;
    while pos < size {
        let n = ((size - pos) as usize).min(CHUNK);
        let mut buf = vec![0u8; n];
        if let Err(e) = file.read_exact(&mut buf).await {
            warn!(session = client.session, "ota: read failed at {pos}: {e}");
            client.send(error_frame("changed"));
            return;
        }
        let msg = mp::RustpttOta { kind: Some(Kind::Data as i32), offset: Some(pos), data: Some(buf), ..Default::default() };
        if !client.send_wait(frame(MsgType::RustpttOta, &msg)).await {
            return;
        }
        pos += n as u64;
    }
}
