//! Runtime configuration from environment variables. Accepts the same `MUMBLE_CONFIG_*`
//! names as the C++ image's entrypoint so existing compose files keep working.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct Config {
    pub bind: SocketAddr,
    /// Inactivity timeout for authenticated users and keepalive probes.
    pub timeout: Duration,
    /// Unauthenticated connections are dropped after this long.
    pub handshake_timeout: Duration,
    pub max_users: u32,
    /// Max bandwidth per user in bits/s (sent in ServerSync).
    pub bandwidth: u32,
    pub welcome_text: String,
    pub server_password: Option<String>,
    /// If set, (re)sets the SuperUser password on start.
    pub superuser_password: Option<String>,
    pub data_dir: PathBuf,
    pub max_probes: usize,
    pub max_probes_per_ip: usize,
    pub allow_ping: bool,
    /// Server-side DPDFNet denoising (`RUSTPTT_DENOISE_ENABLED`); needs the `denoise`
    /// build feature. The model settings are read by rustptt-denoise (`RUSTPTT_DENOISE_*`).
    pub denoise: bool,
    /// Denoise worker threads (`RUSTPTT_DENOISE_WORKERS`); 0 = CPU count clamped to 2..=16.
    pub denoise_workers: usize,
    /// Minimum gap between two "locate now" broadcasts. Fixed, not read from the environment.
    pub locate_now_cooldown: Duration,
    /// Directory for location track files (`RUSTPTT_LOCATION_DIR`, e.g. a separate data disk);
    /// written only while its `.rustptt-locations` marker exists, which the server never creates.
    /// `None` (unset or empty) means `<data_dir>/locations`, where the server creates the
    /// directory and the marker itself.
    pub location_dir: Option<PathBuf>,
    /// Directory the server serves APK updates from (`RUSTPTT_OTA_DIR`; unset or empty means
    /// `<data_dir>/ota`). The server only reads it.
    pub ota_dir: PathBuf,
    /// Cap on the total size of stored logs (not an env setting; tests lower it).
    pub log_max_total: u64,
    /// Failed authentications per IP key within `auth_fail_window` that start a ban. Fixed.
    pub auth_fail_limit: u32,
    pub auth_fail_window: Duration,
    /// How long an IP key stays banned after reaching the limit.
    pub auth_ban: Duration,
    /// Concurrent pre-auth connections (handshake or probe) per IP key. Fixed.
    pub max_preauth_per_ip: usize,
    /// The cloud's spot-reclaim notice (`RUSTPTT_SPOT_NOTICE_URL`, an `http://` instance-metadata
    /// URL that answers 404 until the instance is about to be reclaimed, then its UTC reclaim time).
    /// install.sh sets it on Aliyun and Tencent; `None` (unset or empty) turns the watch off.
    pub spot_notice_url: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            bind: "0.0.0.0:64738".parse().unwrap(),
            timeout: Duration::from_secs(900),
            handshake_timeout: Duration::from_secs(10),
            max_users: 100,
            bandwidth: 558_000,
            welcome_text: String::new(),
            server_password: None,
            superuser_password: None,
            data_dir: PathBuf::from("/data"),
            max_probes: 64,
            max_probes_per_ip: 4,
            allow_ping: true,
            denoise: true,
            denoise_workers: 0,
            locate_now_cooldown: Duration::from_secs(60),
            location_dir: None,
            ota_dir: PathBuf::from("/data/ota"),
            log_max_total: crate::logs::MAX_TOTAL,
            auth_fail_limit: 10,
            auth_fail_window: Duration::from_secs(600),
            auth_ban: Duration::from_secs(300),
            max_preauth_per_ip: 8,
            spot_notice_url: None,
        }
    }
}

/// Settings the C++ server understood that this server intentionally ignores
/// (logged once at start so a migrated compose file does not fail silently).
const IGNORED: &[&str] = &[
    "AUTOBANATTEMPTS", "AUTOBANTIMEFRAME", "AUTOBANTIME", "REMEMBERCHANNEL", "BONJOUR",
    "LISTENERSPERCHANNEL", "LISTENERSPERUSER", "DATABASE", "ICE", "REGISTERNAME",
    "REGISTERPASSWORD", "REGISTERURL", "REGISTERHOSTNAME", "MESSAGELIMIT", "MESSAGEBURST",
    "OPUSTHRESHOLD", "CERTREQUIRED", "SENDVERSION", "SUGGESTVERSION", "SUGGESTPOSITIONAL",
    "SUGGESTPUSHTOTALK", "LOGDAYS", "DEFAULTCHANNEL", "USERNAME", "CHANNELNAME",
];

impl Config {
    pub fn from_env() -> anyhow::Result<Self> {
        Self::from_vars(std::env::vars())
    }

    pub fn from_vars(vars: impl IntoIterator<Item = (String, String)>) -> anyhow::Result<Self> {
        let mut cfg = Config::default();
        let mut port: u16 = 64738;
        let mut host = String::from("0.0.0.0");
        let mut ota_dir: Option<PathBuf> = None;
        for (k, v) in vars {
            if let Some(name) = k.strip_prefix("MUMBLE_CONFIG_") {
                let name = name.replace('_', "").to_ascii_uppercase();
                match name.as_str() {
                    "PORT" => port = v.parse()?,
                    "HOST" if !v.is_empty() => host = v,
                    "TIMEOUT" => cfg.timeout = Duration::from_secs(v.parse()?),
                    "USERS" => cfg.max_users = v.parse()?,
                    "BANDWIDTH" => cfg.bandwidth = v.parse()?,
                    "WELCOMETEXT" => cfg.welcome_text = v,
                    "SERVERPASSWORD" => cfg.server_password = Some(v).filter(|s| !s.is_empty()),
                    "ALLOWPING" => cfg.allow_ping = matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes"),
                    other if IGNORED.contains(&other) => {
                        tracing::info!("ignoring unsupported setting MUMBLE_CONFIG_{name}")
                    }
                    _ => tracing::warn!("unknown setting {k}"),
                }
            } else if k == "MUMBLE_SUPERUSER_PASSWORD" {
                cfg.superuser_password = Some(v).filter(|s| !s.is_empty());
            } else if k == "RUSTPTT_DATA_DIR" {
                cfg.data_dir = PathBuf::from(v);
            } else if k == "RUSTPTT_LOCATION_DIR" {
                cfg.location_dir = Some(PathBuf::from(v)).filter(|p| !p.as_os_str().is_empty());
            } else if k == "RUSTPTT_OTA_DIR" {
                ota_dir = Some(PathBuf::from(v)).filter(|p| !p.as_os_str().is_empty());
            } else if k == "RUSTPTT_DENOISE_ENABLED" {
                cfg.denoise = !matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "off" | "no");
            } else if k == "RUSTPTT_DENOISE_WORKERS" {
                cfg.denoise_workers = v.parse::<usize>()?.min(32);
            } else if k == "RUSTPTT_SPOT_NOTICE_URL" {
                cfg.spot_notice_url = Some(v).filter(|s| !s.trim().is_empty());
            }
        }
        cfg.ota_dir = ota_dir.unwrap_or_else(|| cfg.data_dir.join("ota"));
        cfg.bind = format!("{host}:{port}").parse()?;
        anyhow::ensure!(cfg.timeout >= Duration::from_secs(30), "timeout must be >= 30s");
        if let Some(url) = &cfg.spot_notice_url {
            anyhow::ensure!(crate::spot::Target::parse(url).is_some(), "RUSTPTT_SPOT_NOTICE_URL must be http://host[:port]/path");
        }
        Ok(cfg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mumble_env_names() {
        let cfg = Config::from_vars([
            ("MUMBLE_CONFIG_TIMEOUT".into(), "600".into()),
            ("MUMBLE_CONFIG_PORT".into(), "64739".into()),
            ("MUMBLE_CONFIG_BANDWIDTH".into(), "72000".into()),
            ("MUMBLE_CONFIG_REMEMBERCHANNEL".into(), "true".into()),
            ("MUMBLE_SUPERUSER_PASSWORD".into(), "pw".into()),
            ("RUSTPTT_DATA_DIR".into(), "/tmp/x".into()),
        ])
        .unwrap();
        assert_eq!(cfg.timeout, Duration::from_secs(600));
        assert_eq!(cfg.bind.port(), 64739);
        assert_eq!(cfg.bandwidth, 72000);
        assert_eq!(cfg.superuser_password.as_deref(), Some("pw"));
        assert_eq!(cfg.data_dir, PathBuf::from("/tmp/x"));
    }

    #[test]
    fn default_timeout_lets_the_cellular_heartbeat_reach_435s() {
        // RustPTT caps its learned 4G standby heartbeat at (timeout - 30) / 2.
        let t = Config::default().timeout.as_secs();
        assert_eq!(t, 900);
        assert_eq!((t - 30) / 2, 435);
    }

    #[test]
    fn location_settings() {
        let cfg = Config::from_vars([("RUSTPTT_LOCATION_DIR".into(), "/mnt/loc".into())]).unwrap();
        assert_eq!(cfg.location_dir, Some(PathBuf::from("/mnt/loc")));
        let cfg = Config::from_vars([]).unwrap();
        assert_eq!(cfg.location_dir, None);
        let cfg = Config::from_vars([("RUSTPTT_LOCATION_DIR".into(), "".into())]).unwrap();
        assert_eq!(cfg.location_dir, None);
        assert_eq!(cfg.locate_now_cooldown, Duration::from_secs(60));
    }

    #[test]
    fn ota_dir_defaults_to_data_dir_ota() {
        let cfg = Config::from_vars([("RUSTPTT_DATA_DIR".into(), "/tmp/x".into())]).unwrap();
        assert_eq!(cfg.ota_dir, PathBuf::from("/tmp/x").join("ota"));
        // Order of the variables does not matter.
        let cfg = Config::from_vars([
            ("RUSTPTT_OTA_DIR".into(), "/srv/ota".into()),
            ("RUSTPTT_DATA_DIR".into(), "/tmp/x".into()),
        ])
        .unwrap();
        assert_eq!(cfg.ota_dir, PathBuf::from("/srv/ota"));
        let cfg = Config::from_vars([
            ("RUSTPTT_DATA_DIR".into(), "/tmp/x".into()),
            ("RUSTPTT_OTA_DIR".into(), "".into()),
        ])
        .unwrap();
        assert_eq!(cfg.ota_dir, PathBuf::from("/tmp/x").join("ota"));
        assert_eq!(Config::from_vars([]).unwrap().ota_dir, PathBuf::from("/data").join("ota"));
    }
}
