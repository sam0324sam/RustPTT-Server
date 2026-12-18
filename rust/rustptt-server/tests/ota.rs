//! End-to-end tests for APK updates over the Mumble connection.

mod common;

use common::*;
use mp::rustptt_ota::Kind;
use rustptt_server::ota::OtaInfo;
use rustptt_server::proto::{mp, MsgType};
use sha2::{Digest, Sha256};
use std::path::Path;
use std::time::Duration;

const CHUNK: usize = 256 * 1024;

fn pattern(len: usize, seed: u8) -> Vec<u8> {
    (0..len).map(|i| (i as u8).wrapping_mul(31) ^ ((i >> 8) as u8) ^ seed).collect()
}

/// Writes `latest.apk` and the matching `latest.json` into `dir/ota`, each atomically
/// (temp file + rename), apk first.
fn write_ota_v(dir: &Path, bytes: &[u8], version_code: u32) -> OtaInfo {
    let ota = dir.join("ota");
    std::fs::create_dir_all(&ota).unwrap();
    let info = OtaInfo {
        version_code,
        version_name: format!("1.{version_code}"),
        sha256: hex::encode(Sha256::digest(bytes)),
        size: bytes.len() as u64,
    };
    std::fs::write(ota.join("latest.apk.tmp"), bytes).unwrap();
    std::fs::rename(ota.join("latest.apk.tmp"), ota.join("latest.apk")).unwrap();
    let json = format!(
        r#"{{"version_code":{},"version_name":"{}","sha256":"{}","size":{},"commit":"abc1234"}}"#,
        info.version_code, info.version_name, info.sha256, info.size
    );
    std::fs::write(ota.join("latest.json.tmp"), json).unwrap();
    std::fs::rename(ota.join("latest.json.tmp"), ota.join("latest.json")).unwrap();
    info
}

fn write_ota(dir: &Path, bytes: &[u8]) -> OtaInfo {
    write_ota_v(dir, bytes, 7)
}

async fn radio(srv: &rustptt_server::RunningServer, name: &str) -> TestClient {
    let mut c = connect_tls(srv.addr, &Identity::new()).await;
    c.login_as(name, "", 1).await.unwrap();
    c
}

async fn check(c: &mut TestClient) -> mp::RustpttOta {
    c.send(MsgType::RustpttOta, &mp::RustpttOta { kind: Some(Kind::Check as i32), ..Default::default() }).await;
    c.expect_msg(MsgType::RustpttOta).await
}

async fn get(c: &mut TestClient, sha: &str, offset: u64) {
    c.send(
        MsgType::RustpttOta,
        &mp::RustpttOta { kind: Some(Kind::Get as i32), sha256: Some(sha.into()), offset: Some(offset), ..Default::default() },
    )
    .await;
}

/// Collects DATA messages until `want` bytes arrived; asserts chunk size and contiguity.
async fn read_data(c: &mut TestClient, start: u64, want: usize, pause: Option<Duration>) -> Vec<u8> {
    let mut got = Vec::with_capacity(want);
    while got.len() < want {
        let m: mp::RustpttOta = c.expect_msg(MsgType::RustpttOta).await;
        assert_eq!(m.kind, Some(Kind::Data as i32), "unexpected {m:?}");
        let data = m.data.unwrap();
        assert!(data.len() <= CHUNK && !data.is_empty());
        assert_eq!(m.offset, Some(start + got.len() as u64));
        got.extend_from_slice(&data);
        if let Some(p) = pause {
            tokio::time::sleep(p).await;
        }
    }
    got
}

#[tokio::test]
async fn check_without_files_reports_size_zero() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut c = radio(&srv, "Hiyoko").await;
    let r = check(&mut c).await;
    assert_eq!(r.kind, Some(Kind::Info as i32));
    assert_eq!(r.size, Some(0));
    assert!(r.sha256.is_none() && r.version_name.is_none());
}

#[tokio::test]
async fn check_reports_current_version() {
    let dir = tempfile::tempdir().unwrap();
    let info = write_ota(dir.path(), &pattern(1 << 20, 1));
    let srv = start(test_config(dir.path())).await;
    let mut c = radio(&srv, "Hiyoko").await;
    let r = check(&mut c).await;
    assert_eq!(r.kind, Some(Kind::Info as i32));
    assert_eq!(r.version_code, Some(info.version_code));
    assert_eq!(r.version_name.as_deref(), Some(info.version_name.as_str()));
    assert_eq!(r.sha256.as_deref(), Some(info.sha256.as_str()));
    assert_eq!(r.size, Some(info.size));
}

#[tokio::test]
async fn get_from_zero_streams_whole_file() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = pattern(CHUNK * 2 + 12_345, 2);
    let info = write_ota(dir.path(), &bytes);
    let srv = start(test_config(dir.path())).await;
    let mut c = radio(&srv, "Hiyoko").await;
    get(&mut c, &info.sha256, 0).await;
    assert_eq!(read_data(&mut c, 0, bytes.len(), None).await, bytes);
}

#[tokio::test]
async fn get_from_offset_resumes_exactly() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = pattern(1 << 20, 3);
    let info = write_ota(dir.path(), &bytes);
    let srv = start(test_config(dir.path())).await;
    let mut c = radio(&srv, "Hiyoko").await;
    get(&mut c, &info.sha256, 300_000).await;
    assert_eq!(read_data(&mut c, 300_000, bytes.len() - 300_000, None).await, bytes[300_000..]);
    // offset == size sends nothing; offset > size is an error.
    get(&mut c, &info.sha256, info.size).await;
    c.expect_none(MsgType::RustpttOta, Duration::from_millis(300)).await;
    get(&mut c, &info.sha256, info.size + 1).await;
    let e: mp::RustpttOta = c.expect_msg(MsgType::RustpttOta).await;
    assert_eq!((e.kind, e.error.as_deref()), (Some(Kind::Error as i32), Some("bad offset")));
}

#[tokio::test]
async fn wrong_sha_gets_changed() {
    let dir = tempfile::tempdir().unwrap();
    write_ota(dir.path(), &pattern(100_000, 4));
    let srv = start(test_config(dir.path())).await;
    let mut c = radio(&srv, "Hiyoko").await;
    get(&mut c, &"0".repeat(64), 0).await;
    let e: mp::RustpttOta = c.expect_msg(MsgType::RustpttOta).await;
    assert_eq!((e.kind, e.error.as_deref()), (Some(Kind::Error as i32), Some("changed")));
}

#[tokio::test]
async fn get_without_files_is_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut c = radio(&srv, "Hiyoko").await;
    get(&mut c, &"0".repeat(64), 0).await;
    let e: mp::RustpttOta = c.expect_msg(MsgType::RustpttOta).await;
    assert_eq!((e.kind, e.error.as_deref()), (Some(Kind::Error as i32), Some("unavailable")));
}

#[tokio::test]
async fn mismatched_json_is_not_offered() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = pattern(100_000, 5);
    write_ota(dir.path(), &bytes);
    // Same apk, json claiming a different sha256.
    let ota = dir.path().join("ota");
    let json = std::fs::read_to_string(ota.join("latest.json")).unwrap();
    let sha = hex::encode(Sha256::digest(&bytes));
    std::fs::write(ota.join("latest.json"), json.replace(&sha, &"a".repeat(64))).unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut c = radio(&srv, "Hiyoko").await;
    assert_eq!(check(&mut c).await.size, Some(0));
    // Same json sha, wrong size.
    write_ota(dir.path(), &bytes);
    let json = std::fs::read_to_string(ota.join("latest.json")).unwrap();
    std::fs::write(ota.join("latest.json"), json.replace("\"size\":100000", "\"size\":99999")).unwrap();
    assert_eq!(check(&mut c).await.size, Some(0));
}

#[tokio::test]
async fn replaced_apk_mid_stream_finishes_old_then_changed() {
    let dir = tempfile::tempdir().unwrap();
    let old = pattern(4 << 20, 6);
    let old_info = write_ota_v(dir.path(), &old, 7);
    let srv = start(test_config(dir.path())).await;
    let mut c = radio(&srv, "Hiyoko").await;
    get(&mut c, &old_info.sha256, 0).await;
    let mut got = read_data(&mut c, 0, 1, None).await;
    assert!(got.len() < old.len());
    let new = pattern((4 << 20) + 777, 9);
    let new_info = write_ota_v(dir.path(), &new, 8);
    // The stream keeps the old file open: the remaining bytes still come from the OLD apk.
    let rest = read_data(&mut c, got.len() as u64, old.len() - got.len(), None).await;
    got.extend_from_slice(&rest);
    assert_eq!(got, old);
    // The old sha is now stale; the new one is served.
    get(&mut c, &old_info.sha256, 0).await;
    let e: mp::RustpttOta = c.expect_msg(MsgType::RustpttOta).await;
    assert_eq!((e.kind, e.error.as_deref()), (Some(Kind::Error as i32), Some("changed")));
    assert_eq!(check(&mut c).await.sha256.as_deref(), Some(new_info.sha256.as_str()));
}

#[tokio::test]
async fn large_stream_does_not_disconnect() {
    let dir = tempfile::tempdir().unwrap();
    let bytes = pattern(8 << 20, 7);
    let info = write_ota(dir.path(), &bytes);
    let srv = start(test_config(dir.path())).await;
    let mut a = radio(&srv, "Hiyoko").await;
    let mut b = radio(&srv, "Sam").await;
    get(&mut a, &info.sha256, 0).await;
    // Read slowly (5 ms per frame) so the socket buffers fill and the sender must wait.
    let first = read_data(&mut a, 0, CHUNK * 4, Some(Duration::from_millis(5))).await;
    // While the download is far from done, another client's ping is still answered.
    assert!(first.len() < bytes.len());
    b.send(MsgType::Ping, &mp::Ping { timestamp: Some(42), ..Default::default() }).await;
    let pong: mp::Ping = b.expect_msg(MsgType::Ping).await;
    assert_eq!(pong.timestamp, Some(42));
    let rest = read_data(&mut a, first.len() as u64, bytes.len() - first.len(), Some(Duration::from_millis(5))).await;
    let mut all = first;
    all.extend_from_slice(&rest);
    assert!(all == bytes);
    // Still connected and served.
    a.send(MsgType::Ping, &mp::Ping { timestamp: Some(43), ..Default::default() }).await;
    assert_eq!(a.expect_msg::<mp::Ping>(MsgType::Ping).await.timestamp, Some(43));
}

#[tokio::test]
async fn stock_client_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let info = write_ota(dir.path(), &pattern(100_000, 8));
    let srv = start(test_config(dir.path())).await;
    let mut c = connect_tls(srv.addr, &Identity::new()).await;
    c.login("Stock", "").await.unwrap();
    c.send(MsgType::RustpttOta, &mp::RustpttOta { kind: Some(Kind::Check as i32), ..Default::default() }).await;
    get(&mut c, &info.sha256, 0).await;
    c.expect_none(MsgType::RustpttOta, Duration::from_millis(300)).await;
}
