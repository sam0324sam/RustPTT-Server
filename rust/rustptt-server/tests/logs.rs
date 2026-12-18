mod common;
use common::*;
use mp::rustptt_log::Kind;
use rustptt_server::logs;
use rustptt_server::proto::{mp, MsgType};
use std::path::{Path, PathBuf};
use std::time::Duration;

async fn client(srv: &rustptt_server::RunningServer, name: &str, role: u32) -> TestClient {
    let mut c = connect_tls(srv.addr, &Identity::new()).await;
    c.login_as(name, "", role).await.unwrap();
    c
}

async fn upload(c: &mut TestClient, reason: &str, data: Vec<u8>, request_id: Option<&str>) {
    c.send(
        MsgType::RustpttLog,
        &mp::RustpttLog {
            kind: Some(Kind::Upload as i32),
            reason: Some(reason.into()),
            data: Some(data),
            request_id: request_id.map(Into::into),
            ..Default::default()
        },
    )
    .await;
}

fn files(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            if e.path().is_dir() {
                stack.push(e.path());
            } else {
                out.push(e.path());
            }
        }
    }
    out
}

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64
}

#[tokio::test]
async fn upload_is_stored_and_acked() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut c = client(&srv, "Hiyoko", 1).await;
    let data: Vec<u8> = (0..10 * 1024).map(|i| (i * 7) as u8).collect();
    upload(&mut c, "crash", data.clone(), None).await;
    let ack: mp::RustpttLog = c.expect_msg(MsgType::RustpttLog).await;
    assert_eq!(ack.kind, Some(Kind::Ack as i32));
    assert_eq!(ack.error, None);
    assert_eq!(ack.request_id.unwrap_or_default(), "");
    let stored = files(&dir.path().join("logs").join("hiyoko"));
    assert_eq!(stored.len(), 1, "{stored:?}");
    assert!(stored[0].file_name().unwrap().to_str().unwrap().ends_with("-crash.log.gz"));
    assert_eq!(std::fs::read(&stored[0]).unwrap(), data);
}

#[tokio::test]
async fn oversize_and_rate_limit_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut c = client(&srv, "Hiyoko", 1).await;
    upload(&mut c, "big", vec![0u8; 901 * 1024], None).await;
    let ack: mp::RustpttLog = c.expect_msg(MsgType::RustpttLog).await;
    assert_eq!(ack.error.as_deref(), Some("too large"));
    assert!(files(&dir.path().join("logs")).is_empty());
    // The refused one did not count: twelve more go through, the thirteenth is limited.
    for i in 0..12 {
        upload(&mut c, "x", vec![1u8; 100], None).await;
        let ack: mp::RustpttLog = c.expect_msg(MsgType::RustpttLog).await;
        assert_eq!(ack.error, None, "upload {i}");
    }
    upload(&mut c, "x", vec![1u8; 100], None).await;
    let ack: mp::RustpttLog = c.expect_msg(MsgType::RustpttLog).await;
    assert_eq!(ack.error.as_deref(), Some("rate limited"));
    assert_eq!(files(&dir.path().join("logs")).len(), 12);
}

#[tokio::test]
async fn request_reaches_online_user_and_upload_carries_id() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut c = client(&srv, "Hiyoko", 1).await;
    let (id, path) = logs::write_request(dir.path(), "hiyoko", now_ms()).unwrap();
    let req: mp::RustpttLog = c.expect_msg(MsgType::RustpttLog).await;
    assert_eq!(req.kind, Some(Kind::Request as i32));
    assert_eq!(req.reason.as_deref(), Some("remote"));
    assert_eq!(req.request_id.as_deref(), Some(id.as_str()));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!path.exists(), "request file deleted once sent");
    upload(&mut c, "remote", vec![5u8; 2000], Some(&id)).await;
    let ack: mp::RustpttLog = c.expect_msg(MsgType::RustpttLog).await;
    assert_eq!(ack.kind, Some(Kind::Ack as i32));
    assert_eq!(ack.request_id.as_deref(), Some(id.as_str()));
    assert_eq!(ack.error, None);
}

#[tokio::test]
async fn request_waits_until_user_logs_in() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let (id, path) = logs::write_request(dir.path(), "Hiyoko", now_ms()).unwrap();
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(path.exists(), "kept while nobody is online");
    let mut c = client(&srv, "hiyoko", 2).await;
    let req: mp::RustpttLog = c.expect_msg(MsgType::RustpttLog).await;
    assert_eq!(req.kind, Some(Kind::Request as i32));
    assert_eq!(req.request_id.as_deref(), Some(id.as_str()));
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!path.exists());
}

#[tokio::test]
async fn stock_client_upload_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut c = client(&srv, "Plain", 0).await;
    upload(&mut c, "crash", vec![1u8; 100], None).await;
    c.expect_none(MsgType::RustpttLog, Duration::from_millis(300)).await;
    assert!(files(&dir.path().join("logs")).is_empty());
}

#[tokio::test]
async fn stock_client_gets_no_request() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut c = client(&srv, "Plain", 0).await;
    let (_, path) = logs::write_request(dir.path(), "Plain", now_ms()).unwrap();
    c.expect_none(MsgType::RustpttLog, Duration::from_millis(1500)).await;
    assert!(path.exists());
}
