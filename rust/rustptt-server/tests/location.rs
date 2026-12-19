//! End-to-end tests for heartbeat-carried location reports.

mod common;

use common::*;
use rustptt_server::proto::{mp, MsgType};
use mp::rustptt_location::Kind;
use rustptt_server::server::Phase;
use std::time::{Duration, Instant};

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

const QUIET: Duration = Duration::from_millis(300);

fn loc(kind: Kind) -> mp::RustpttLocation {
    mp::RustpttLocation { kind: Some(kind as i32), ..Default::default() }
}

/// Sends a heartbeat carrying `fixes` and returns the ack from the reply.
async fn report(c: &mut TestClient, ts: u64, fixes: Vec<mp::RustpttFix>) -> Option<u64> {
    c.send(MsgType::Ping, &mp::Ping { timestamp: Some(ts), rustptt_fixes: fixes, ..Default::default() }).await;
    let r: mp::Ping = c.expect_msg(MsgType::Ping).await;
    assert_eq!(r.timestamp, Some(ts));
    r.rustptt_fix_ack
}

async fn next_loc(c: &mut TestClient) -> mp::RustpttLocation {
    c.expect_msg(MsgType::RustpttLocation).await
}

/// SUBSCRIBE and collect SNAPSHOT batches up to the one with `more = false`.
async fn subscribe(c: &mut TestClient, since_ms: Option<i64>) -> Vec<mp::RustpttLocation> {
    c.send(MsgType::RustpttLocation, &mp::RustpttLocation { since_ms, ..loc(Kind::Subscribe) }).await;
    let mut out = Vec::new();
    loop {
        let m = next_loc(c).await;
        assert_eq!(m.kind(), Kind::Snapshot);
        let more = m.more();
        out.push(m);
        if !more {
            return out;
        }
    }
}

/// True if the connection still answers a plain ping.
async fn alive(c: &mut TestClient) -> bool {
    c.send(MsgType::Ping, &mp::Ping { timestamp: Some(424_242), ..Default::default() }).await;
    loop {
        match c.recv().await {
            Some((MsgType::Ping, b)) => {
                if <mp::Ping as prost::Message>::decode(b).unwrap().timestamp == Some(424_242) {
                    return true;
                }
            }
            Some(_) => continue,
            None => return false,
        }
    }
}

#[tokio::test]
async fn phone_gets_snapshot_then_updates_radio_and_stock_clients_get_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut radio = connect_tls(srv.addr, &Identity::new()).await;
    radio.login_as("Hiyoko", "", 1).await.unwrap();
    let mut stock = connect_tls(srv.addr, &Identity::new()).await;
    stock.login("Stock", "").await.unwrap();
    let now = now_ms();
    assert_eq!(report(&mut radio, 1, vec![fix(1, now - 5_000)]).await, Some(1));

    let mut phone = connect_tls(srv.addr, &Identity::new()).await;
    phone.login_as("Phone", "", 2).await.unwrap();
    let snap = subscribe(&mut phone, None).await;
    assert_eq!(snap.len(), 1);
    assert!(!snap[0].more());
    assert_eq!(snap[0].members.len(), 1);
    let m = &snap[0].members[0];
    assert_eq!((m.name(), m.session(), m.track.len()), ("Hiyoko", radio.session, 1));
    assert_eq!(m.track[0].seq(), 1);

    assert_eq!(report(&mut radio, 2, vec![fix(2, now)]).await, Some(2));
    let u = next_loc(&mut phone).await;
    assert_eq!(u.kind(), Kind::Update);
    assert_eq!(u.members.len(), 1);
    let m = &u.members[0];
    assert_eq!((m.name(), m.session(), m.track.len()), ("Hiyoko", radio.session, 1));
    assert_eq!(m.track[0].seq(), 2);

    stock.expect_none(MsgType::RustpttLocation, QUIET).await;
    radio.expect_none(MsgType::RustpttLocation, QUIET).await;
}

#[tokio::test]
async fn subscribe_since_ms_sends_only_newer_points() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut radio = connect_tls(srv.addr, &Identity::new()).await;
    radio.login_as("Hiyoko", "", 1).await.unwrap();
    let t = now_ms();
    let ack = report(&mut radio, 1, vec![fix(1, t - 2_000), fix(2, t - 1_000), fix(3, t)]).await;
    assert_eq!(ack, Some(3));

    let mut phone = connect_tls(srv.addr, &Identity::new()).await;
    phone.login_as("Phone", "", 2).await.unwrap();
    let snap = subscribe(&mut phone, Some(t - 1_500)).await;
    assert_eq!(snap.len(), 1);
    assert!(!snap[0].more());
    let m = &snap[0].members[0];
    assert_eq!((m.name(), m.session(), m.track.len()), ("Hiyoko", radio.session, 2));
    let seqs: Vec<u64> = m.track.iter().map(|f| f.seq()).collect();
    assert_eq!(seqs, vec![2, 3]);
}

#[tokio::test]
async fn only_phones_may_subscribe_or_locate() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut radio = connect_tls(srv.addr, &Identity::new()).await;
    radio.login_as("Hiyoko", "", 1).await.unwrap();
    let mut stock = connect_tls(srv.addr, &Identity::new()).await;
    stock.login("Stock", "").await.unwrap();
    let mut phone = connect_tls(srv.addr, &Identity::new()).await;
    phone.login_as("Phone", "", 2).await.unwrap();
    let now = now_ms();
    report(&mut radio, 1, vec![fix(1, now - 5_000)]).await;

    for c in [&mut radio, &mut stock] {
        c.send(MsgType::RustpttLocation, &loc(Kind::Subscribe)).await;
        c.send(MsgType::RustpttLocation, &loc(Kind::LocateNow)).await;
    }
    for c in [&mut radio, &mut stock, &mut phone] {
        c.expect_none(MsgType::RustpttLocation, QUIET).await;
    }

    // Unspecified, server-to-phone kinds, an unknown kind and garbage from a phone: all ignored,
    // the phone is not subscribed and stays connected.
    phone.send(MsgType::RustpttLocation, &loc(Kind::Unspecified)).await;
    phone.send(MsgType::RustpttLocation, &mp::RustpttLocation::default()).await;
    phone.send(MsgType::RustpttLocation, &loc(Kind::Snapshot)).await;
    phone.send(MsgType::RustpttLocation, &loc(Kind::ReportNow)).await;
    phone.send(MsgType::RustpttLocation, &mp::RustpttLocation { kind: Some(99), ..Default::default() }).await;
    phone.send_raw(MsgType::RustpttLocation, &[0xff, 0xff, 0xff]).await;
    phone.expect_none(MsgType::RustpttLocation, QUIET).await;
    report(&mut radio, 2, vec![fix(2, now)]).await;
    phone.expect_none(MsgType::RustpttLocation, QUIET).await;
    assert!(alive(&mut phone).await);

    // The ignored LOCATE_NOWs did not start the cooldown: the phone's own one still works.
    phone.send(MsgType::RustpttLocation, &loc(Kind::LocateNow)).await;
    assert_eq!(next_loc(&mut phone).await.kind(), Kind::ReportNow);
    assert_eq!(next_loc(&mut radio).await.kind(), Kind::ReportNow);
    stock.expect_none(MsgType::RustpttLocation, QUIET).await;
}

#[tokio::test]
async fn locate_now_reaches_reporters_once_per_cooldown() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_config(dir.path());
    cfg.locate_now_cooldown = Duration::from_secs(2);
    let srv = start(cfg).await;
    let mut radio = connect_tls(srv.addr, &Identity::new()).await;
    radio.login_as("Hiyoko", "", 1).await.unwrap(); // never sends a fix
    let mut stock = connect_tls(srv.addr, &Identity::new()).await;
    stock.login("Stock", "").await.unwrap();
    let mut phone = connect_tls(srv.addr, &Identity::new()).await;
    phone.login_as("Phone", "", 2).await.unwrap();

    phone.send(MsgType::RustpttLocation, &loc(Kind::LocateNow)).await;
    let r = next_loc(&mut radio).await;
    assert_eq!((r.kind(), r.members.len()), (Kind::ReportNow, 0));
    assert_eq!(next_loc(&mut phone).await.kind(), Kind::ReportNow);
    // Sent before any quiet wait, so it lands well inside the cooldown even on a slow runner.
    phone.send(MsgType::RustpttLocation, &loc(Kind::LocateNow)).await; // inside the cooldown
    stock.expect_none(MsgType::RustpttLocation, QUIET).await;
    radio.expect_none(MsgType::RustpttLocation, QUIET).await;
    phone.expect_none(MsgType::RustpttLocation, QUIET).await;

    tokio::time::sleep(Duration::from_millis(2_200)).await;
    phone.send(MsgType::RustpttLocation, &loc(Kind::LocateNow)).await;
    assert_eq!(next_loc(&mut radio).await.kind(), Kind::ReportNow);
    assert_eq!(next_loc(&mut phone).await.kind(), Kind::ReportNow);
    stock.expect_none(MsgType::RustpttLocation, QUIET).await;
}

#[tokio::test]
async fn unsubscribe_stops_updates() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut radio = connect_tls(srv.addr, &Identity::new()).await;
    radio.login_as("Hiyoko", "", 1).await.unwrap();
    let now = now_ms();
    report(&mut radio, 1, vec![fix(1, now - 5_000)]).await;
    let mut phone = connect_tls(srv.addr, &Identity::new()).await;
    phone.login_as("Phone", "", 2).await.unwrap();
    let snap = subscribe(&mut phone, None).await;
    assert_eq!(snap[0].members[0].track[0].seq(), 1);

    phone.send(MsgType::RustpttLocation, &loc(Kind::Unsubscribe)).await;
    assert!(alive(&mut phone).await); // the UNSUBSCRIBE was handled before the next report
    assert_eq!(report(&mut radio, 2, vec![fix(2, now)]).await, Some(2));
    phone.expect_none(MsgType::RustpttLocation, Duration::from_millis(500)).await;
}

#[tokio::test]
async fn abrupt_phone_disconnect_stops_pushes() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut radio = connect_tls(srv.addr, &Identity::new()).await;
    radio.login_as("Hiyoko", "", 1).await.unwrap();
    let mut phone_a = connect_tls(srv.addr, &Identity::new()).await;
    phone_a.login_as("PhoneA", "", 2).await.unwrap();
    let mut phone_b = connect_tls(srv.addr, &Identity::new()).await;
    phone_b.login_as("PhoneB", "", 2).await.unwrap();
    subscribe(&mut phone_a, None).await;
    subscribe(&mut phone_b, None).await;

    let a_session = phone_a.session;
    drop(phone_a); // no UNSUBSCRIBE
    loop {
        let r: mp::UserRemove = phone_b.expect_msg(MsgType::UserRemove).await;
        if r.session == a_session {
            break;
        }
    }
    report(&mut radio, 1, vec![fix(1, now_ms())]).await;
    let u = next_loc(&mut phone_b).await;
    assert_eq!(u.kind(), Kind::Update);
    assert_eq!((u.members[0].name(), u.members[0].track.len()), ("Hiyoko", 1));
    assert!(alive(&mut phone_b).await);

    let subscribed: Vec<u32> = {
        let w = srv.server.world.lock().unwrap();
        w.conns
            .values()
            .filter(|c| matches!(&c.phase, Phase::Authed(u) if u.subscribed))
            .map(|c| c.client.session)
            .collect()
    };
    // Phone A's push target is gone and phone B was not kicked for a full outgoing queue
    // (that path cancels the connection and removes it here).
    assert_eq!(subscribed, vec![phone_b.session]);
}

#[tokio::test]
async fn flooding_reporter_is_rate_limited_and_coalesced() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut radio = connect_tls(srv.addr, &Identity::new()).await;
    radio.login_as("Hiyoko", "", 1).await.unwrap();
    let mut phone = connect_tls(srv.addr, &Identity::new()).await;
    phone.login_as("Phone", "", 2).await.unwrap();
    subscribe(&mut phone, None).await;

    let base = now_ms() - 10_000;
    for p in 0..40u64 {
        let fixes: Vec<mp::RustpttFix> = (1..=50).map(|i| p * 50 + i).map(|s| fix(s, base + s as i64)).collect();
        assert_eq!(report(&mut radio, p, fixes).await, Some(p * 50 + 50), "ping {p} acked");
    }

    // The flush of merged points rides the 1 s tick, so collect over a 3 s window.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let (mut updates, mut seqs) = (0, Vec::new());
    while let Ok(Some((ty, body))) = tokio::time::timeout_at(deadline, phone.recv()).await {
        if ty == MsgType::RustpttLocation {
            let u = <mp::RustpttLocation as prost::Message>::decode(body).unwrap();
            assert_eq!(u.kind(), Kind::Update);
            updates += 1;
            seqs.extend(u.members.iter().flat_map(|m| m.track.iter().map(|f| f.seq())));
        }
    }
    assert!(updates <= 3, "{updates} updates");
    assert_eq!(seqs.len(), 300);
    seqs.sort_unstable();
    seqs.dedup();
    assert_eq!(seqs.len(), 300, "no duplicate points");
    assert!(alive(&mut phone).await);
}

#[tokio::test]
async fn update_coalesced_to_one_per_second_per_member() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut radio = connect_tls(srv.addr, &Identity::new()).await;
    radio.login_as("Hiyoko", "", 1).await.unwrap();
    let mut phone = connect_tls(srv.addr, &Identity::new()).await;
    phone.login_as("Phone", "", 2).await.unwrap();
    subscribe(&mut phone, None).await;

    let base = now_ms() - 10_000;
    let started = Instant::now();
    report(&mut radio, 1, vec![fix(1, base + 1)]).await;
    report(&mut radio, 2, vec![fix(2, base + 2)]).await;
    report(&mut radio, 3, vec![fix(2, base + 2), fix(3, base + 3)]).await; // resends point 2
    report(&mut radio, 4, vec![fix(4, base + 4)]).await;

    let first = next_loc(&mut phone).await;
    assert_eq!(first.kind(), Kind::Update);
    let seqs: Vec<u64> = first.members[0].track.iter().map(|f| f.seq()).collect();
    assert_eq!(seqs, vec![1]);
    let merged = next_loc(&mut phone).await;
    assert!(started.elapsed() >= Duration::from_millis(900), "merged update came after {:?}", started.elapsed());
    assert_eq!(merged.kind(), Kind::Update);
    assert_eq!(merged.members.len(), 1);
    let m = &merged.members[0];
    assert_eq!((m.name(), m.session()), ("Hiyoko", radio.session));
    let seqs: Vec<u64> = m.track.iter().map(|f| f.seq()).collect();
    assert_eq!(seqs, vec![2, 3, 4]);
    phone.expect_none(MsgType::RustpttLocation, Duration::from_millis(1_500)).await;
}

#[tokio::test]
async fn login_and_logout_push_session_changes() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut radio = connect_tls(srv.addr, &Identity::new()).await;
    radio.login_as("Hiyoko", "", 1).await.unwrap();
    report(&mut radio, 1, vec![fix(1, now_ms())]).await;
    let mut phone = connect_tls(srv.addr, &Identity::new()).await;
    phone.login_as("Phone", "", 2).await.unwrap();
    let snap = subscribe(&mut phone, None).await;
    assert_eq!(snap[0].members[0].session(), radio.session);

    drop(radio);
    let u = next_loc(&mut phone).await;
    assert_eq!(u.kind(), Kind::Update);
    let m = &u.members[0];
    assert_eq!((m.name(), m.session(), m.track.len()), ("Hiyoko", 0, 0));

    let mut radio = connect_tls(srv.addr, &Identity::new()).await;
    radio.login_as("Hiyoko", "", 1).await.unwrap();
    let u = next_loc(&mut phone).await; // may wait for the 1 s merge
    assert_eq!(u.kind(), Kind::Update);
    let m = &u.members[0];
    assert_eq!((m.name(), m.session()), ("Hiyoko", radio.session));
    assert_ne!(radio.session, 0);
}

#[tokio::test]
async fn repeated_subscribe_keeps_the_phone_connected() {
    const RADIOS: usize = 8;
    const POINTS: u64 = 250;
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    // Several members with long tracks, so 50 snapshots add up to well over the 2 MiB control cap.
    let now = now_ms();
    let mut radios = Vec::new();
    for r in 0..RADIOS {
        let mut radio = connect_tls(srv.addr, &Identity::new()).await;
        radio.login_as(&format!("Radio{r}"), "", 1).await.unwrap();
        for batch in 0..POINTS / 50 {
            let fixes = (1..=50)
                .map(|i| {
                    let seq = batch * 50 + i;
                    fix(seq, now - (POINTS as i64 - seq as i64) * 1_000)
                })
                .collect();
            assert_eq!(report(&mut radio, batch + 1, fixes).await, Some((batch + 1) * 50));
        }
        radios.push(radio);
    }
    let mut phone = connect_tls(srv.addr, &Identity::new()).await;
    phone.login_as("Phone", "", 2).await.unwrap();
    for _ in 0..50 {
        phone.send(MsgType::RustpttLocation, &loc(Kind::Subscribe)).await;
    }
    phone.send(MsgType::Ping, &mp::Ping { timestamp: Some(424_242), ..Default::default() }).await;
    // Read everything until the line goes quiet: the ping answer and the last snapshot.
    let (mut pong, mut last) = (false, None::<mp::RustpttLocation>);
    loop {
        match tokio::time::timeout(Duration::from_millis(1_000), phone.recv()).await {
            Ok(Some((MsgType::Ping, b))) => {
                pong |= <mp::Ping as prost::Message>::decode(b).unwrap().timestamp == Some(424_242);
            }
            Ok(Some((MsgType::RustpttLocation, b))) => {
                last = Some(<mp::RustpttLocation as prost::Message>::decode(b).unwrap());
            }
            Ok(Some(_)) => {}
            Ok(None) => panic!("phone was disconnected"),
            Err(_) => break,
        }
    }
    assert!(pong, "the ping was answered");
    let last = last.expect("a snapshot arrived");
    assert_eq!(last.kind(), Kind::Snapshot);
    assert!(!last.more(), "the last snapshot is complete");
    assert_eq!(last.members.len(), RADIOS);
    assert!(last.members.iter().all(|m| m.track.len() == POINTS as usize));
    assert!(alive(&mut phone).await);
    drop(radios);
}

#[tokio::test]
async fn logout_during_a_slow_snapshot_leaves_the_member_offline() {
    const MEMBERS: usize = 64;
    const POINTS: i64 = 2_000;
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    // Full-day tracks for many members, so the snapshot spans several 256 KiB batches.
    let now = now_ms();
    let rows: Vec<(String, mp::RustpttFix)> = (0..MEMBERS)
        .flat_map(|m| (0..POINTS).map(move |i| (format!("Member{m:02}"), fix(i as u64 + 1, now - POINTS + i))))
        .collect();
    srv.server.locations.lock().unwrap().merge(Default::default(), rows, now);
    // "ZzRadio" sorts after every "MemberNN", so it is in the last batch.
    let mut radio = connect_tls(srv.addr, &Identity::new()).await;
    radio.login_as("ZzRadio", "", 1).await.unwrap();
    assert_eq!(report(&mut radio, 1, vec![fix(1, now)]).await, Some(1));
    let radio_session = radio.session;

    // The phone subscribes and stops reading: the snapshot stalls after its first batches.
    let mut phone = connect_tls_small_rcvbuf(srv.addr, &Identity::new()).await;
    phone.login_as("Phone", "", 2).await.unwrap();
    phone.send(MsgType::RustpttLocation, &loc(Kind::Subscribe)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(radio);
    let deadline = Instant::now() + WAIT;
    while srv.server.world.lock().unwrap().conns.contains_key(&radio_session) {
        assert!(Instant::now() < deadline, "the radio's logout was not processed");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // ZzRadio's session in every location message, in arrival order.
    let mut seen: Vec<(Kind, u32)> = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_millis(1_000), phone.recv()).await {
            Ok(Some((MsgType::RustpttLocation, b))) => {
                let m = <mp::RustpttLocation as prost::Message>::decode(b).unwrap();
                seen.extend(m.members.iter().filter(|x| x.name() == "ZzRadio").map(|x| (m.kind(), x.session())));
            }
            Ok(Some(_)) => {}
            Ok(None) => panic!("phone was disconnected"),
            Err(_) => break,
        }
    }
    let snap_at = seen.iter().position(|e| *e == (Kind::Snapshot, radio_session)).expect("the snapshot names the radio online");
    assert!(
        seen[..snap_at].contains(&(Kind::Update, 0)),
        "the logout UPDATE overtook the stalled snapshot (the case under test): {seen:?}"
    );
    assert_eq!(seen.last(), Some(&(Kind::Update, 0)), "the phone must end with the radio offline: {seen:?}");
}

#[tokio::test]
async fn unregister_aborts_the_snapshot_task() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let (tx, _rx) = tokio::sync::mpsc::channel(4);
    let c = srv.server.register("127.0.0.1:1".parse().unwrap(), String::new(), tx, None);
    let task = tokio::spawn(std::future::pending::<()>());
    c.set_snapshot_task(task.abort_handle());
    srv.server.unregister(&c, "test");
    let joined = tokio::time::timeout(WAIT, task).await.expect("the task ends");
    assert!(joined.unwrap_err().is_cancelled());
}
