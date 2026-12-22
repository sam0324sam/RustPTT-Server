//! End-to-end tests: real server on a loopback port, driven by RustPTT-like clients.

mod common;

use common::*;
use prost::Message;
use rustptt_server::proto::{mp, perm, MsgType};
use rustptt_server::voice;
use std::time::Duration;

async fn logged_in(addr: std::net::SocketAddr, name: &str) -> TestClient {
    let mut c = connect_tls(addr, &Identity::new()).await;
    c.login(name, "").await.expect("login ok");
    c
}

async fn superuser(addr: std::net::SocketAddr) -> TestClient {
    let mut c = connect_tls(addr, &Identity::new()).await;
    c.login("SuperUser", SU_PASSWORD).await.expect("SuperUser login ok");
    c
}

#[tokio::test]
async fn login_sequence_matches_client_expectations() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut c = connect_tls(srv.addr, &Identity::new()).await;

    let v: mp::Version = c.expect_msg(MsgType::Version).await;
    assert_eq!(v.version_v1, Some(0x010205));

    c.login("Alice", "").await.unwrap();
    let types: Vec<MsgType> = c.login.iter().map(|(t, _)| *t).collect();
    let pos = |t| types.iter().position(|x| *x == t).unwrap_or_else(|| panic!("missing {t:?}"));
    assert!(pos(MsgType::CryptSetup) < pos(MsgType::ServerSync));
    assert!(pos(MsgType::CodecVersion) < pos(MsgType::ServerSync));
    assert!(pos(MsgType::ChannelState) < pos(MsgType::UserState));

    let codec = c.login.iter().find(|(t, _)| *t == MsgType::CodecVersion).unwrap();
    assert_eq!(mp::CodecVersion::decode(codec.1.clone()).unwrap().opus, Some(true));
    let me = c.login.iter().filter(|(t, _)| *t == MsgType::UserState).map(|(_, b)| mp::UserState::decode(b.clone()).unwrap()).find(|u| u.session == Some(c.session)).unwrap();
    assert_eq!(me.name.as_deref(), Some("Alice"));
    assert_eq!(me.channel_id, Some(0));
    assert_eq!(c.permissions, u64::from(perm::USER));
    assert!(c.crypt.is_some());
    srv.shutdown.cancel();
}

#[tokio::test]
async fn voice_over_tcp_tunnel_reaches_channel_members_only() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut su = superuser(srv.addr).await;
    su.send(MsgType::ChannelState, &mp::ChannelState { parent: Some(0), name: Some("團隊1".into()), ..Default::default() }).await;
    let created: mp::ChannelState = su.expect_msg(MsgType::ChannelState).await;
    let team = created.channel_id.unwrap();

    let mut a = logged_in(srv.addr, "Alice").await;
    let mut b = logged_in(srv.addr, "Bob").await;
    let mut c = logged_in(srv.addr, "Carol").await;
    a.join(team).await;
    b.join(team).await;
    // Wait for both moves to be visible.
    for _ in 0..2 {
        c.expect(MsgType::UserState).await;
    }
    tokio::time::sleep(Duration::from_millis(100)).await;

    a.take_floor().await;
    a.tunnel(&voice::build_opus(0, 10, &[7; 40], false)).await;
    a.tunnel(&voice::build_opus(0, 12, &[], true)).await; // empty terminator must be forwarded

    let p1 = b.expect(MsgType::UdpTunnel).await;
    assert_eq!(parse_relayed(&p1), (a.session, 10, vec![7; 40], false));
    let p2 = b.expect(MsgType::UdpTunnel).await;
    assert_eq!(parse_relayed(&p2), (a.session, 12, vec![], true));

    c.expect_none(MsgType::UdpTunnel, Duration::from_millis(300)).await; // other channel
    a.expect_none(MsgType::UdpTunnel, Duration::from_millis(100)).await; // not echoed to sender
    srv.shutdown.cancel();
}

#[tokio::test]
async fn udp_voice_and_switching_back_to_tcp() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut a = logged_in(srv.addr, "Alice").await;
    let mut b = logged_in(srv.addr, "Bob").await;

    // Encrypted UDP pings are echoed and switch both to UDP delivery.
    assert!(a.udp_ping(1).await);
    assert!(b.udp_ping(2).await);
    a.take_floor().await;

    let mut pkt = voice::build_opus(0, 100, &[3; 60], false);
    a.udp_send_plain(&pkt).await;
    let got = b.udp_recv().await.expect("voice over UDP");
    assert_eq!(parse_relayed(&got), (a.session, 100, vec![3; 60], false));

    // Bob goes to TCP standby (3-byte UDPTunnel), so the next packet arrives tunnelled.
    b.tunnel(&[0, 0, 0]).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    pkt = voice::build_opus(0, 102, &[4; 60], true);
    a.udp_send_plain(&pkt).await;
    let t = b.expect(MsgType::UdpTunnel).await;
    assert_eq!(parse_relayed(&t), (a.session, 102, vec![4; 60], true));

    // Server-side crypt stats are reported in TCP ping replies (client uses `good`).
    a.send(MsgType::Ping, &mp::Ping { timestamp: Some(55), ..Default::default() }).await;
    let pong: mp::Ping = a.expect_msg(MsgType::Ping).await;
    assert_eq!(pong.timestamp, Some(55));
    assert_eq!(pong.good, Some(3));
    srv.shutdown.cancel();
}

#[tokio::test]
async fn muted_sender_and_deafened_receiver_get_no_voice() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut a = logged_in(srv.addr, "Alice").await;
    let mut b = logged_in(srv.addr, "Bob").await;

    a.expect(MsgType::UserState).await; // Bob joined
    b.send(MsgType::UserState, &mp::UserState { self_deaf: Some(true), ..Default::default() }).await;
    let st: mp::UserState = a.expect_msg(MsgType::UserState).await;
    assert_eq!((st.session, st.self_deaf, st.self_mute), (Some(b.session), Some(true), Some(true)));
    a.take_floor().await;
    a.tunnel(&voice::build_opus(0, 1, &[1; 10], false)).await;
    b.expect_none(MsgType::UdpTunnel, Duration::from_millis(300)).await;

    b.send(MsgType::UserState, &mp::UserState { self_mute: Some(false), ..Default::default() }).await;
    let st: mp::UserState = a.expect_msg(MsgType::UserState).await;
    assert_eq!((st.self_deaf, st.self_mute), (Some(false), Some(false)));
    a.send(MsgType::UserState, &mp::UserState { self_mute: Some(true), ..Default::default() }).await;
    a.tunnel(&voice::build_opus(0, 2, &[1; 10], false)).await;
    b.expect_none(MsgType::UdpTunnel, Duration::from_millis(300)).await;
    srv.shutdown.cancel();
}

#[tokio::test]
async fn superuser_manages_channels_and_users_and_state_persists() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;

    let mut bad = connect_tls(srv.addr, &Identity::new()).await;
    let rej = bad.login("SuperUser", "wrong").await.unwrap_err();
    assert_eq!(rej.r#type, Some(mp::reject::RejectType::WrongUserPw as i32));

    let mut su = superuser(srv.addr).await;
    assert_eq!(su.permissions, u64::from(perm::ADMIN));
    let mut bob = logged_in(srv.addr, "Bob").await;

    // Bob may not create channels or move others.
    bob.send(MsgType::ChannelState, &mp::ChannelState { parent: Some(0), name: Some("x".into()), ..Default::default() }).await;
    let d: mp::PermissionDenied = bob.expect_msg(MsgType::PermissionDenied).await;
    assert_eq!(d.permission, Some(perm::MAKE_CHANNEL));
    bob.send(MsgType::PermissionQuery, &mp::PermissionQuery { channel_id: Some(0), ..Default::default() }).await;
    let q: mp::PermissionQuery = bob.expect_msg(MsgType::PermissionQuery).await;
    assert_eq!(q.permissions, Some(perm::USER));

    // SuperUser creates 團隊1 > 小組, moves Bob into 小組, then deletes 團隊1.
    su.send(MsgType::ChannelState, &mp::ChannelState { parent: Some(0), name: Some("團隊1".into()), ..Default::default() }).await;
    let t1: mp::ChannelState = bob.expect_msg(MsgType::ChannelState).await;
    let t1 = t1.channel_id.unwrap();
    su.send(MsgType::ChannelState, &mp::ChannelState { parent: Some(t1), name: Some("小組".into()), ..Default::default() }).await;
    let sub: mp::ChannelState = bob.expect_msg(MsgType::ChannelState).await;
    let sub = sub.channel_id.unwrap();
    // Duplicate sibling name is refused.
    su.send(MsgType::ChannelState, &mp::ChannelState { parent: Some(0), name: Some("團隊1".into()), ..Default::default() }).await;
    let d: mp::PermissionDenied = su.expect_msg(MsgType::PermissionDenied).await;
    assert_eq!(d.r#type, Some(mp::permission_denied::DenyType::ChannelName as i32));

    su.send(MsgType::UserState, &mp::UserState { session: Some(bob.session), channel_id: Some(sub), ..Default::default() }).await;
    let mv: mp::UserState = bob.expect_msg(MsgType::UserState).await;
    assert_eq!((mv.session, mv.channel_id, mv.actor), (Some(bob.session), Some(sub), Some(su.session)));

    su.send(MsgType::ChannelRemove, &mp::ChannelRemove { channel_id: t1 }).await;
    let mv: mp::UserState = bob.expect_msg(MsgType::UserState).await;
    assert_eq!(mv.channel_id, Some(0)); // moved to the removed channel's parent
    let r1: mp::ChannelRemove = bob.expect_msg(MsgType::ChannelRemove).await;
    let r2: mp::ChannelRemove = bob.expect_msg(MsgType::ChannelRemove).await;
    assert_eq!((r1.channel_id, r2.channel_id), (sub, t1)); // children first

    su.send(MsgType::ChannelState, &mp::ChannelState { parent: Some(0), name: Some("團隊2".into()), ..Default::default() }).await;
    let t2: mp::ChannelState = su.expect_msg(MsgType::ChannelState).await;
    srv.shutdown.cancel();
    let _ = srv.join.await;

    // Restart on the same data dir: 團隊2 is still there, removed channels are gone,
    // and the certificate is unchanged.
    let srv2 = start(test_config(dir.path())).await;
    let c = logged_in(srv2.addr, "Carol").await;
    let names: Vec<String> = c
        .login
        .iter()
        .filter(|(t, _)| *t == MsgType::ChannelState)
        .map(|(_, b)| mp::ChannelState::decode(b.clone()).unwrap())
        .filter(|cs| cs.channel_id != Some(0))
        .map(|cs| cs.name.unwrap())
        .collect();
    assert_eq!(names, vec!["團隊2".to_string()]);
    assert_eq!(t2.name.as_deref(), Some("團隊2"));
    srv2.shutdown.cancel();
}

#[tokio::test]
async fn restart_with_same_superuser_password_keeps_state_file_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(rustptt_server::state::STATE_FILE);
    let srv = start(test_config(dir.path())).await;
    srv.shutdown.cancel();
    let _ = srv.join.await;
    let first = std::fs::read(&file).unwrap();
    let srv2 = start(test_config(dir.path())).await;
    srv2.shutdown.cancel();
    let _ = srv2.join.await;
    assert!(first == std::fs::read(&file).unwrap(), "state file was rewritten on an unchanged restart");
}

#[tokio::test]
async fn keepalive_probe_is_answered_and_exempt_from_handshake_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_config(dir.path());
    cfg.handshake_timeout = Duration::from_millis(800);
    let srv = start(cfg).await;
    let id = Identity::new();

    let mut probe = connect_tls(srv.addr, &id).await;
    probe.send(MsgType::Ping, &mp::Ping { timestamp: Some(9), rustptt_probe: Some(true), ..Default::default() }).await;
    let r: mp::Ping = probe.expect_msg(MsgType::Ping).await;
    assert_eq!((r.timestamp, r.rustptt_probe, r.rustptt_timeout_s), (Some(9), Some(true), Some(900)));

    // A plain pending connection is dropped after the handshake timeout; the probe is not.
    let mut idle = connect_tls(srv.addr, &id).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(idle.expect_closed().await);
    probe.send(MsgType::Ping, &mp::Ping { timestamp: Some(10), rustptt_probe: Some(true), ..Default::default() }).await;
    let r: mp::Ping = probe.expect_msg(MsgType::Ping).await;
    assert_eq!(r.timestamp, Some(10));

    // Probes never appear as users.
    let c = logged_in(srv.addr, "Alice").await;
    let users = c.login.iter().filter(|(t, _)| *t == MsgType::UserState).count();
    assert_eq!(users, 1);

    // Pre-auth pings without the probe flag are ignored (stock behaviour).
    let mut plain = connect_tls(srv.addr, &id).await;
    plain.send(MsgType::Ping, &mp::Ping { timestamp: Some(1), ..Default::default() }).await;
    plain.expect_none(MsgType::Ping, Duration::from_millis(300)).await;
    srv.shutdown.cancel();
}

#[tokio::test]
async fn probe_limit_per_ip() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let id = Identity::new();
    let mut probes = Vec::new();
    for i in 0..4 {
        let mut p = connect_tls(srv.addr, &id).await;
        p.send(MsgType::Ping, &mp::Ping { timestamp: Some(i), rustptt_probe: Some(true), ..Default::default() }).await;
        p.expect(MsgType::Ping).await;
        probes.push(p);
    }
    let mut fifth = connect_tls(srv.addr, &id).await;
    fifth.send(MsgType::Ping, &mp::Ping { timestamp: Some(5), rustptt_probe: Some(true), ..Default::default() }).await;
    assert!(fifth.expect_closed().await);
    srv.shutdown.cancel();
}

#[tokio::test]
async fn newer_login_with_same_name_kicks_the_older_one() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut watcher = logged_in(srv.addr, "Watcher").await;

    // Different certificates (radios usually have none): the name alone decides.
    let mut old = logged_in(srv.addr, "Alice").await;
    let old_session = old.session;
    watcher.expect(MsgType::UserState).await;

    let new = logged_in(srv.addr, "alice").await;
    assert_ne!(new.session, old_session);

    // The kicked client is told why, so it can stop auto-reconnecting.
    let kicked: mp::UserRemove = old.expect_msg(MsgType::UserRemove).await;
    assert_eq!(kicked.session, old_session);
    assert!(kicked.reason.as_deref().is_some_and(|r| !r.is_empty()));
    assert!(old.expect_closed().await);

    let gone: mp::UserRemove = watcher.expect_msg(MsgType::UserRemove).await;
    assert_eq!(gone.session, old_session);
    let joined: mp::UserState = watcher.expect_msg(MsgType::UserState).await;
    assert_eq!(joined.session, Some(new.session));

    // Two SuperUser logins: the second replaces the first (single admin account).
    let su1 = superuser(srv.addr).await;
    let su2 = superuser(srv.addr).await;
    let gone: mp::UserRemove = watcher.expect_msg(MsgType::UserRemove).await;
    assert_eq!(gone.session, su1.session);
    assert_ne!(su1.session, su2.session);
    srv.shutdown.cancel();
}

#[tokio::test]
async fn server_password_is_required_except_for_superuser() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_config(dir.path());
    cfg.server_password = Some("5566".into());
    let srv = start(cfg).await;

    let mut wrong = connect_tls(srv.addr, &Identity::new()).await;
    let rej = wrong.login("Alice", "1234").await.unwrap_err();
    assert_eq!(rej.r#type, Some(mp::reject::RejectType::WrongServerPw as i32));

    let mut ok = connect_tls(srv.addr, &Identity::new()).await;
    ok.login("Alice", "5566").await.unwrap();

    // A wrong password must not kick the existing Alice.
    let mut thief = connect_tls(srv.addr, &Identity::new()).await;
    assert!(thief.login("Alice", "").await.is_err());
    ok.expect_none(MsgType::UserRemove, Duration::from_millis(300)).await;

    superuser(srv.addr).await; // SuperUser uses its own password
    srv.shutdown.cancel();
}

#[tokio::test]
async fn idle_users_time_out_and_others_are_told() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = test_config(dir.path());
    cfg.timeout = Duration::from_millis(1500);
    let srv = start(cfg).await;
    let mut a = logged_in(srv.addr, "Alice").await;
    let mut b = logged_in(srv.addr, "Bob").await;
    a.expect(MsgType::UserState).await; // Bob joined
    // Bob keeps pinging, Alice goes silent.
    for i in 0..4 {
        tokio::time::sleep(Duration::from_millis(500)).await;
        b.send(MsgType::Ping, &mp::Ping { timestamp: Some(i), ..Default::default() }).await;
    }
    let gone: mp::UserRemove = b.expect_msg(MsgType::UserRemove).await;
    assert_eq!(gone.session, a.session);
    assert!(a.expect_closed().await);
    srv.shutdown.cancel();
}

#[tokio::test]
async fn text_messages_reach_channel_and_direct_targets() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut a = logged_in(srv.addr, "Alice").await;
    let mut b = logged_in(srv.addr, "Bob").await;
    a.send(MsgType::TextMessage, &mp::TextMessage { channel_id: vec![0], message: "大家好".into(), ..Default::default() }).await;
    let m: mp::TextMessage = b.expect_msg(MsgType::TextMessage).await;
    assert_eq!((m.actor, m.message.as_str()), (Some(a.session), "大家好"));
    b.send(MsgType::TextMessage, &mp::TextMessage { session: vec![a.session], message: "hi".into(), ..Default::default() }).await;
    let m: mp::TextMessage = a.expect_msg(MsgType::TextMessage).await;
    assert_eq!(m.actor, Some(b.session));
    srv.shutdown.cancel();
}

#[tokio::test]
async fn text_message_with_too_many_targets_is_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut a = logged_in(srv.addr, "Alice").await;
    let mut b = logged_in(srv.addr, "Bob").await;
    // 257 targets (one over the cap), B among them: dropped whole.
    let mut session: Vec<u32> = (100_000..100_256).collect();
    session.push(b.session);
    a.send(MsgType::TextMessage, &mp::TextMessage { session, message: "too many".into(), ..Default::default() }).await;
    b.expect_none(MsgType::TextMessage, Duration::from_millis(500)).await;
    let mut channel_id: Vec<u32> = (100_000..100_256).collect();
    channel_id.push(0);
    a.send(MsgType::TextMessage, &mp::TextMessage { channel_id, message: "too many".into(), ..Default::default() }).await;
    b.expect_none(MsgType::TextMessage, Duration::from_millis(500)).await;
    // Exactly 256 targets is still allowed.
    let mut session: Vec<u32> = (100_000..100_255).collect();
    session.push(b.session);
    a.send(MsgType::TextMessage, &mp::TextMessage { session, message: "ok".into(), ..Default::default() }).await;
    let m: mp::TextMessage = b.expect_msg(MsgType::TextMessage).await;
    assert_eq!(m.message, "ok");
    srv.shutdown.cancel();
}

#[tokio::test]
async fn legacy_info_ping_for_healthcheck() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let _a = logged_in(srv.addr, "Alice").await;
    let s = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut req = [0u8; 12];
    req[4..].copy_from_slice(&0xABCDu64.to_be_bytes());
    s.send_to(&req, srv.addr).await.unwrap();
    let mut buf = [0u8; 64];
    let (n, _) = tokio::time::timeout(WAIT, s.recv_from(&mut buf)).await.unwrap().unwrap();
    assert_eq!(n, 24);
    assert_eq!(&buf[4..12], &0xABCDu64.to_be_bytes());
    assert_eq!(u32::from_be_bytes(buf[12..16].try_into().unwrap()), 1);
    srv.shutdown.cancel();
}

#[tokio::test]
async fn crypt_resync_request_and_client_nonce() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut a = logged_in(srv.addr, "Alice").await;
    // Client asks for the server nonce with an empty CryptSetup.
    a.send(MsgType::CryptSetup, &mp::CryptSetup::default()).await;
    let cs: mp::CryptSetup = a.expect_msg(MsgType::CryptSetup).await;
    assert_eq!(cs.server_nonce.map(|n| n.len()), Some(16));
    // Client sends its nonce: server counts a resync.
    let nonce = a.crypt.as_ref().unwrap().encrypt_iv.to_vec();
    a.send(MsgType::CryptSetup, &mp::CryptSetup { client_nonce: Some(nonce), ..Default::default() }).await;
    a.send(MsgType::Ping, &mp::Ping { timestamp: Some(1), ..Default::default() }).await;
    let pong: mp::Ping = a.expect_msg(MsgType::Ping).await;
    assert_eq!(pong.resync, Some(1));
    // UDP still works after the resync.
    assert!(a.udp_ping(7).await);
    srv.shutdown.cancel();
}

fn password_config(dir: &std::path::Path) -> rustptt_server::Config {
    let mut cfg = test_config(dir);
    cfg.server_password = Some("pw".into());
    cfg
}

async fn try_login(addr: std::net::SocketAddr, name: &str, password: &str) -> Result<TestClient, mp::Reject> {
    let mut c = connect_tls(addr, &Identity::new()).await;
    c.login(name, password).await.map(|_| c)
}

async fn fail_logins(addr: std::net::SocketAddr, name: &str, n: usize, expect: mp::reject::RejectType) {
    for i in 0..n {
        let rej = try_login(addr, name, "bad").await.err().unwrap_or_else(|| panic!("login {i} must fail"));
        assert_eq!(rej.r#type, Some(expect as i32), "login {i}");
    }
}

fn assert_banned(rej: mp::Reject, ban: Duration) {
    assert_eq!(rej.r#type, Some(mp::reject::RejectType::None as i32));
    assert_eq!(rej.reason, Some(rustptt_server::server::banned_reason(ban)));
}

#[tokio::test]
async fn ten_wrong_passwords_ban_the_ip_even_for_the_right_one() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(password_config(dir.path())).await;
    fail_logins(srv.addr, "Alice", 10, mp::reject::RejectType::WrongServerPw).await;
    let rej = try_login(srv.addr, "Alice", "pw").await.err().expect("banned");
    // The default 300 s ban must tell the user five minutes.
    assert!(rej.reason.as_deref().is_some_and(|r| r.contains("請 5 分鐘後再試")), "{:?}", rej.reason);
    assert_banned(rej, rustptt_server::Config::default().auth_ban);
    srv.shutdown.cancel();
}

#[tokio::test]
async fn wrong_superuser_passwords_count_toward_the_ban() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    fail_logins(srv.addr, "SuperUser", 10, mp::reject::RejectType::WrongUserPw).await;
    assert_banned(try_login(srv.addr, "SuperUser", SU_PASSWORD).await.err().expect("banned"), rustptt_server::Config::default().auth_ban);
    srv.shutdown.cancel();
}

#[tokio::test]
async fn ban_expires_after_auth_ban() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = password_config(dir.path());
    cfg.auth_ban = Duration::from_secs(1);
    let srv = start(cfg).await;
    fail_logins(srv.addr, "Alice", 10, mp::reject::RejectType::WrongServerPw).await;
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert!(try_login(srv.addr, "Alice", "pw").await.is_ok());
    srv.shutdown.cancel();
}

#[tokio::test]
async fn successful_logins_do_not_count_toward_the_ban() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(password_config(dir.path())).await;
    let mut ok = Vec::new();
    for i in 0..10 {
        ok.push(try_login(srv.addr, &format!("User{i}"), "pw").await.expect("login ok"));
    }
    fail_logins(srv.addr, "Alice", 4, mp::reject::RejectType::WrongServerPw).await;
    assert!(try_login(srv.addr, "Alice", "pw").await.is_ok());
    srv.shutdown.cancel();
}

#[tokio::test]
async fn twenty_sequential_logins_from_one_ip_all_succeed() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut clients = Vec::new();
    for i in 0..20 {
        clients.push(logged_in(srv.addr, &format!("Radio{i}")).await);
    }
    for (i, c) in clients.iter_mut().enumerate() {
        c.send(MsgType::Ping, &mp::Ping { timestamp: Some(i as u64), ..Default::default() }).await;
        let pong: mp::Ping = c.expect_msg(MsgType::Ping).await;
        assert_eq!(pong.timestamp, Some(i as u64), "client {i} still connected");
    }
    srv.shutdown.cancel();
}

#[tokio::test]
async fn ninth_pending_connection_from_one_ip_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut raw = Vec::new();
    for _ in 0..8 {
        raw.push(tokio::net::TcpStream::connect(srv.addr).await.unwrap());
    }
    assert!(try_connect_tls(srv.addr, &Identity::new()).await.is_none());
    drop(raw.pop());
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut c = try_connect_tls(srv.addr, &Identity::new()).await.expect("a slot was freed");
    c.login("Alice", "").await.expect("login ok");
    srv.shutdown.cancel();
}

#[tokio::test]
async fn superuser_login_works_while_others_are_connected() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(password_config(dir.path())).await;
    let mut a = try_login(srv.addr, "Alice", "pw").await.expect("login ok");
    let mut b = try_login(srv.addr, "Bob", "pw").await.expect("login ok");
    a.expect(MsgType::UserState).await; // Bob joined
    let su = superuser(srv.addr).await; // no server password needed
    for c in [&mut a, &mut b] {
        let st: mp::UserState = c.expect_msg(MsgType::UserState).await;
        assert_eq!((st.session, st.name.as_deref()), (Some(su.session), Some("SuperUser")));
    }
    srv.shutdown.cancel();
}

#[tokio::test]
async fn status_lines_report_users_paths_and_drops() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut a = logged_in(srv.addr, "Alice").await;
    let mut b = logged_in(srv.addr, "Bob").await;
    a.expect(MsgType::UserState).await; // Bob joined

    a.take_floor().await;
    a.tunnel(&voice::build_opus(0, 1, &[7; 40], false)).await;
    b.expect(MsgType::UdpTunnel).await;
    let lines = srv.server.status_lines();
    assert!(
        lines[0].starts_with("status: users=2 udp=0 tcp=2 voice_dropped=0"),
        "unexpected status line: {}",
        lines[0]
    );
    assert_eq!(lines.len(), 1, "no user dropped voice: {lines:?}");

    let nonce = b.crypt.as_ref().unwrap().encrypt_iv.to_vec();
    b.send(MsgType::CryptSetup, &mp::CryptSetup { client_nonce: Some(nonce), ..Default::default() }).await;
    b.send(MsgType::Ping, &mp::Ping { timestamp: Some(1), ..Default::default() }).await;
    b.expect(MsgType::Ping).await; // the server handled the CryptSetup before this reply
    let lines = srv.server.status_lines();
    assert!(lines[0].contains("resyncs=1"), "unexpected status line: {}", lines[0]);
    // Deltas: nothing new since the previous call.
    assert!(srv.server.status_lines()[0].contains("resyncs=0"));
    srv.shutdown.cancel();
}

#[tokio::test]
async fn status_lines_empty_when_nobody_is_connected() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    assert!(srv.server.status_lines().is_empty());
    srv.shutdown.cancel();
}

#[tokio::test]
async fn status_line_keeps_the_drops_of_a_user_who_left() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut a = logged_in(srv.addr, "Alice").await;
    let b = logged_in(srv.addr, "Bob").await;
    a.expect(MsgType::UserState).await; // Bob joined
    let bob = srv.server.world.lock().unwrap().conns.values().find(|c| c.client.session == b.session).unwrap().client.clone();
    // The test runtime is single-threaded and nothing awaits in this loop, so Bob's writer cannot
    // drain: 25 frames fit the voice budget and 5 are dropped.
    for _ in 0..30 {
        bob.send_voice(bytes::Bytes::from_static(&[0u8; 100]));
    }
    drop(b);
    for _ in 0..100 {
        if srv.server.world.lock().unwrap().conns.len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let lines = srv.server.status_lines();
    assert!(lines[0].starts_with("status: users=1 udp=0 tcp=1 voice_dropped=5 "), "unexpected: {lines:?}");
    assert_eq!(lines.len(), 1, "Bob is gone, so no per-user drop line: {lines:?}");
    srv.shutdown.cancel();
}

#[tokio::test]
async fn watchdog_check_passes_on_an_idle_server() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let (healthy, beat) = rustptt_server::watchdog::check_once(&srv.server, 0).await;
    assert!(healthy, "an idle server is healthy");
    assert!(beat >= 1, "the UDP loop beats at once: {beat}");
    srv.shutdown.cancel();
}

#[tokio::test]
async fn watchdog_check_fails_when_udp_loop_has_not_beaten() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let beat = srv.server.udp_beat.load(std::sync::atomic::Ordering::Relaxed);
    let (healthy, now) = rustptt_server::watchdog::check_once(&srv.server, beat).await;
    assert!(!healthy, "no beat since the last check");
    assert_eq!(now, beat);
    srv.shutdown.cancel();
}

// Multi-threaded: the sweep loop blocks a worker on the held world lock, like a real hang would.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn watchdog_check_fails_while_world_lock_is_held() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    let world = srv.server.world.clone();
    let (locked_tx, locked_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _w = world.lock().unwrap();
        locked_tx.send(()).unwrap();
        std::thread::sleep(Duration::from_secs(4));
    });
    locked_rx.recv().unwrap();
    let t0 = std::time::Instant::now();
    let (healthy, _) = rustptt_server::watchdog::check_once(&srv.server, 0).await;
    assert!(!healthy, "world lock held past the budget");
    assert!(t0.elapsed() < Duration::from_secs(3), "check took {:?}", t0.elapsed());
    tokio::task::spawn_blocking(move || holder.join().unwrap()).await.unwrap();
    let (healthy, _) = rustptt_server::watchdog::check_once(&srv.server, 0).await;
    assert!(healthy, "healthy again once the lock is free");
    srv.shutdown.cancel();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn watchdog_pings_only_when_healthy_and_keeps_pinging_through_shutdown() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let pings = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let count = |p: &std::sync::Arc<std::sync::Mutex<Vec<String>>>| p.lock().unwrap().len();
    let task = tokio::spawn(rustptt_server::watchdog::run_with(
        srv.server.clone(),
        Duration::from_millis(100),
        srv.shutdown.clone(),
        {
            let pings = pings.clone();
            move |state: &str| pings.lock().unwrap().push(state.to_owned())
        },
    ));
    // The first check (after one interval) sees the UDP loop's first beat and pings.
    let t0 = std::time::Instant::now();
    while count(&pings) == 0 {
        assert!(t0.elapsed() < Duration::from_secs(4), "no ping from a healthy server");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // The next checks see no new beat (it comes every 5 s), so they withhold the ping. A range,
    // not an exact count: on a slow runner the 5 s beat may already have produced a second ping.
    tokio::time::sleep(Duration::from_millis(400)).await;
    let before = count(&pings);
    assert!((1..=2).contains(&before), "pings withheld without a new UDP beat: {:?}", pings.lock().unwrap());
    // Shutting down: the UDP loop stops beating, but the stop is clean and bounded, so keep pinging.
    srv.shutdown.cancel();
    let t0 = std::time::Instant::now();
    while count(&pings) < before + 3 {
        assert!(t0.elapsed() < Duration::from_secs(5), "pings continue during shutdown: {}", count(&pings));
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(pings.lock().unwrap().iter().all(|s| s == "WATCHDOG=1"));
    task.abort();
}
