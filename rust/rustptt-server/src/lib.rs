//! RustPTT-Server: a pure-Rust voice server speaking the subset of the Mumble 1.2 protocol
//! that the RustPTT Android client uses (TLS control channel, OCB2-encrypted legacy UDP
//! voice with TCP tunnel fallback, channels, a single SuperUser admin, keepalive probes).

pub mod config;
pub mod crypt;
pub mod guard;
pub mod loc_io;
pub mod location;
pub mod logs;
#[cfg(feature = "denoise")]
pub mod denoise;
pub mod floor;
pub mod net;
pub mod ota;
pub mod proto;
pub mod sdnotify;
pub mod server;
pub mod spot;
pub mod state;
pub mod tls;
pub mod varint;
pub mod voice;
pub mod voice_out;
pub mod watchdog;

pub use config::Config;
pub use net::{start, RunningServer};
