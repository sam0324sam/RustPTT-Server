//! End-to-end tests for heartbeat-carried location reports.

mod common;

use common::*;
use rustptt_server::proto::{mp, MsgType};

fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as i64
}

fn fix(seq: u64, time_ms: i64) -> mp::RustpttFix {
    mp::RustpttFix {
        seq: Some(seq),
        time_ms: Some(time_ms),
        lat_e7: Some(250_330_000),
        lon_e7: Some(1_215_650_000),
        acc_dm: Some(50),
        alt_m: Some(10),
        source: Some(0),
    }
}

#[tokio::test]
async fn heartbeat_fixes_are_acked_and_resends_do_not_duplicate() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut radio = connect_tls(srv.addr, &Identity::new()).await;
    radio.login_as("Hiyoko", "", 1).await.unwrap();
    let now = now_ms();
    let fixes = vec![fix(1, now - 60_000), fix(2, now)];
    radio.send(MsgType::Ping, &mp::Ping { timestamp: Some(5), rustptt_fixes: fixes.clone(), ..Default::default() }).await;
    let r: mp::Ping = radio.expect_msg(MsgType::Ping).await;
    assert_eq!((r.timestamp, r.rustptt_fix_ack), (Some(5), Some(2)));
    radio.send(MsgType::Ping, &mp::Ping { timestamp: Some(6), rustptt_fixes: fixes, ..Default::default() }).await;
    assert_eq!(radio.expect_msg::<mp::Ping>(MsgType::Ping).await.rustptt_fix_ack, Some(2));
    // A plain ping gets no ack field.
    radio.send(MsgType::Ping, &mp::Ping { timestamp: Some(7), ..Default::default() }).await;
    assert_eq!(radio.expect_msg::<mp::Ping>(MsgType::Ping).await.rustptt_fix_ack, None);
    srv.shutdown.cancel();
    srv.join.await.unwrap(); // shutdown flushes latest.json
    let total: usize = std::fs::read_dir(dir.path().join("locations"))
        .unwrap()
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().is_some_and(|x| x == "jsonl"))
        .map(|e| std::fs::read_to_string(e.path()).unwrap().lines().count())
        .sum();
    assert_eq!(total, 2); // summed over day files, so a run near UTC+8 midnight still passes
    // latest.json is also written (empty) at startup, so check it holds the ingested state:
    // only the shutdown flush can have written that within the 5 s save interval.
    let (latest, _) = rustptt_server::loc_io::load(&dir.path().join("locations"), now).unwrap();
    let m = latest.members.iter().find(|m| m.key == "hiyoko").expect("hiyoko in latest.json");
    assert_eq!((m.last_seq, m.last_time_ms), (2, now));
}
