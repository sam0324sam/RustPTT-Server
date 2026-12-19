//! Persistent server state: one JSON file (server certificate, channels, SuperUser password).
//! Written atomically (temp file + rename) on every change.

use anyhow::Context;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const STATE_FILE: &str = "rustptt-server.json";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ChannelRecord {
    pub id: u32,
    /// None only for the root channel (id 0).
    pub parent: Option<u32>,
    pub name: String,
    #[serde(default)]
    pub position: i32,
}

/// PBKDF2-HMAC-SHA384 password hash, same parameters as Mumble so hashes can be imported.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PasswordHash {
    pub hash_hex: String,
    pub salt_hex: String,
    pub iterations: u32,
}

impl PasswordHash {
    const DEFAULT_ITERATIONS: u32 = 16_000;

    pub fn new(password: &str) -> Self {
        use rand::RngCore;
        let mut salt = [0u8; 8];
        rand::thread_rng().fill_bytes(&mut salt);
        let iterations = Self::DEFAULT_ITERATIONS;
        Self { hash_hex: derive(password, &salt, iterations), salt_hex: hex::encode(salt), iterations }
    }

    pub fn verify(&self, password: &str) -> bool {
        let Ok(salt) = hex::decode(&self.salt_hex) else { return false };
        let computed = derive(password, &salt, self.iterations);
        constant_time_eq(computed.as_bytes(), self.hash_hex.to_ascii_lowercase().as_bytes())
    }
}

fn derive(password: &str, salt: &[u8], iterations: u32) -> String {
    let mut out = [0u8; 48];
    pbkdf2::pbkdf2_hmac::<sha2::Sha384>(password.as_bytes(), salt, iterations, &mut out);
    hex::encode(out)
}

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct State {
    pub version: u32,
    pub certificate_pem: String,
    pub key_pem: String,
    pub superuser: Option<PasswordHash>,
    pub channels: Vec<ChannelRecord>,
}

impl State {
    pub fn new_default() -> anyhow::Result<Self> {
        let key = rcgen::KeyPair::generate()?;
        let mut params = rcgen::CertificateParams::new(vec!["RustPTT-Server".to_string()])?;
        params.distinguished_name.push(rcgen::DnType::CommonName, "RustPTT-Server");
        params.not_before = rcgen::date_time_ymd(2024, 1, 1);
        params.not_after = rcgen::date_time_ymd(2124, 1, 1);
        let cert = params.self_signed(&key)?;
        Ok(Self {
            version: 1,
            certificate_pem: cert.pem(),
            key_pem: key.serialize_pem(),
            superuser: None,
            channels: vec![ChannelRecord { id: 0, parent: None, name: "Root".into(), position: 0 }],
        })
    }
}

/// Owns the on-disk location of the state file.
pub struct Store {
    path: PathBuf,
    /// Newest generation written by `save_generation`; also serializes those writes.
    written: std::sync::Mutex<u64>,
}

impl Store {
    pub fn new(data_dir: &Path) -> Self {
        Self { path: data_dir.join(STATE_FILE), written: std::sync::Mutex::new(0) }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Loads the state, creating (and saving) a fresh one with a new certificate if missing.
    pub fn load_or_create(&self) -> anyhow::Result<State> {
        if self.path.exists() {
            let text = std::fs::read_to_string(&self.path)
                .with_context(|| format!("reading {}", self.path.display()))?;
            let state: State = serde_json::from_str(&text)
                .with_context(|| format!("parsing {}", self.path.display()))?;
            anyhow::ensure!(state.channels.iter().any(|c| c.id == 0), "state has no root channel");
            Ok(state)
        } else {
            let state = State::new_default()?;
            self.save(&state)?;
            tracing::info!("created new server state with a fresh certificate at {}", self.path.display());
            Ok(state)
        }
    }

    pub fn save(&self, state: &State) -> anyhow::Result<()> {
        if let Some(dir) = self.path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        // A stale temp file would keep its old mode; start from a fresh 0600 one.
        let _ = std::fs::remove_file(&tmp);
        if let Err(e) = self.write_and_swap(&tmp, state) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        // From here the new state is in place; a directory-sync failure is reported but not undone.
        #[cfg(unix)]
        if let Some(dir) = self.path.parent() {
            std::fs::File::open(dir)?.sync_all()?;
        }
        Ok(())
    }

    fn write_and_swap(&self, tmp: &Path, state: &State) -> anyhow::Result<()> {
        use std::io::Write;
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        let mut f = o.open(tmp)?;
        f.write_all(&serde_json::to_vec_pretty(state)?)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(tmp, &self.path)?;
        Ok(())
    }

    /// Saves `state` unless a newer generation was already written, so an older snapshot can
    /// never land after a newer one. Returns whether this call wrote. Blocking (fsync): call off
    /// the async workers.
    pub fn save_generation(&self, generation: u64, state: &State) -> anyhow::Result<bool> {
        let mut last = self.written.lock().unwrap_or_else(|p| p.into_inner());
        if generation <= *last {
            return Ok(false);
        }
        self.save(state)?;
        *last = generation;
        Ok(true)
    }
}

/// Sets the SuperUser password. Returns false, changing nothing, when the stored hash already
/// verifies `password` (so a restart does not rewrite the state file with a new salt).
pub fn set_superuser_password(state: &mut State, password: &str) -> bool {
    if state.superuser.as_ref().is_some_and(|h| h.verify(password)) {
        return false;
    }
    state.superuser = Some(PasswordHash::new(password));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn password_hash_roundtrip() {
        let h = PasswordHash::new("secret");
        assert!(h.verify("secret"));
        assert!(!h.verify("Secret"));
    }

    #[test]
    fn stored_hash_format() {
        // Same shape as Mumble's users.password_hash: 48-byte SHA-384 PBKDF2 output as hex.
        // (Compatibility with real Mumble hashes is verified when importing the NAS database.)
        let h = PasswordHash {
            hash_hex: derive("test", &hex::decode("0011223344556677").unwrap(), 1000),
            salt_hex: "0011223344556677".into(),
            iterations: 1000,
        };
        assert_eq!(h.hash_hex.len(), 96);
        assert!(h.verify("test"));
    }

    #[test]
    fn unchanged_superuser_password_is_not_rehashed() {
        let mut s = State::new_default().unwrap();
        assert!(set_superuser_password(&mut s, "a"));
        let before = s.superuser.clone();
        assert!(!set_superuser_password(&mut s, "a"));
        assert_eq!(s.superuser, before);
        assert!(set_superuser_password(&mut s, "b"));
    }

    #[test]
    fn save_leaves_no_temp_file_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let mut s = store.load_or_create().unwrap();
        store.save(&s).unwrap();
        s.channels.push(ChannelRecord { id: 1, parent: Some(0), name: "x".into(), position: 0 });
        store.save(&s).unwrap();
        let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert!(names.iter().all(|n| !n.to_string_lossy().ends_with(".json.tmp")), "{names:?}");
        assert_eq!(store.load_or_create().unwrap().channels.len(), 2);
    }

    #[test]
    fn older_generation_never_overwrites_a_newer_one() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let mut s = store.load_or_create().unwrap();
        let old = s.clone();
        s.channels.push(ChannelRecord { id: 1, parent: Some(0), name: "x".into(), position: 0 });
        assert!(store.save_generation(2, &s).unwrap());
        assert!(!store.save_generation(1, &old).unwrap());
        assert!(!store.save_generation(2, &old).unwrap());
        assert_eq!(store.load_or_create().unwrap().channels.len(), 2);
        assert!(store.save_generation(3, &old).unwrap());
        assert_eq!(store.load_or_create().unwrap().channels.len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn saved_file_is_0600_even_over_a_stale_temp_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let tmp = store.path().with_extension("json.tmp");
        std::fs::write(&tmp, b"stale").unwrap();
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o644)).unwrap();
        store.load_or_create().unwrap();
        let mode = std::fs::metadata(store.path()).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(!tmp.exists());
    }

    #[test]
    fn store_creates_and_reloads() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path());
        let a = store.load_or_create().unwrap();
        let b = store.load_or_create().unwrap();
        assert_eq!(a.certificate_pem, b.certificate_pem);
        assert_eq!(b.channels.len(), 1);
    }
}
