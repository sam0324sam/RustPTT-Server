//! End-to-end tests of floor control (RustpttFloor, type 103), the terminator resend over UDP
//! and the UDP proof rule.

mod common;

use common::*;
use rustptt_server::proto::{mp, MsgType};
use rustptt_server::server::UDP_PROOF;
use rustptt_server::voice;
use std::time::Duration;

use mp::rustptt_floor::Kind;

async fn logged_in(addr: std::net::SocketAddr, name: &str) -> TestClient {
    let mut c = connect_tls(addr, &Identity::new()).await;
    c.login(name, "").await.expect("login ok");
    c
}

async fn next_floor(c: &mut TestClient) -> mp::RustpttFloor {
    c.expect_msg(MsgType::RustpttFloor).await
}

/// Floor messages up to and including the first of `kind`.
async fn floor_until(c: &mut TestClient, kinds: &[Kind]) -> mp::RustpttFloor {
    loop {
        let m = next_floor(c).await;
        if kinds.contains(&m.kind()) {
            return m;
        }
    }
}

fn request(id: u32) -> mp::RustpttFloor {
    mp::RustpttFloor { kind: Some(Kind::Request as i32), request_id: Some(id), ..Default::default() }
}

fn release(id: u32) -> mp::RustpttFloor {
    mp::RustpttFloor { kind: Some(Kind::Release as i32), request_id: Some(id), ..Default::default() }
}

/// Alice and Bob in the root channel, both past their login snapshot (IDLE).
async fn pair(addr: std::net::SocketAddr) -> (TestClient, TestClient) {
    let mut a = logged_in(addr, "Alice").await;
    let snap = next_floor(&mut a).await;
    assert_eq!((snap.kind(), snap.channel_id, snap.session), (Kind::Idle, Some(0), None));
    let mut b = logged_in(addr, "Bob").await;
    assert_eq!(next_floor(&mut b).await.kind(), Kind::Idle);
    (a, b)
}

#[tokio::test]
async fn simultaneous_requests_grant_exactly_one_then_release_goes_idle() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let (mut a, mut b) = pair(srv.addr).await;

    let (ra, rb) = (request(11), request(22));
    tokio::join!(a.send(MsgType::RustpttFloor, &ra), b.send(MsgType::RustpttFloor, &rb));
    let fa = floor_until(&mut a, &[Kind::Granted, Kind::Denied]).await;
    let fb = floor_until(&mut b, &[Kind::Granted, Kind::Denied]).await;
    // Each reply echoes its own request_id.
    assert_eq!((fa.request_id, fb.request_id), (Some(11), Some(22)));
    let (winner, loser, w_reply, l_reply) = match fa.kind() {
        Kind::Granted => (&mut a, &mut b, fa, fb),
        _ => (&mut b, &mut a, fb, fa),
    };
    assert_eq!(w_reply.kind(), Kind::Granted);
    assert_eq!(l_reply.kind(), Kind::Denied, "exactly one is granted");
    assert_eq!(l_reply.session, Some(winner.session));
    assert_eq!(l_reply.reason.as_deref(), Some("busy"));

    let id = w_reply.request_id.unwrap();
    winner.send(MsgType::RustpttFloor, &release(id)).await;
    let idle = floor_until(loser, &[Kind::Idle]).await;
    assert_eq!(idle.session, Some(winner.session));
    let idle = floor_until(winner, &[Kind::Idle]).await;
    assert_eq!(idle.session, Some(winner.session));
    srv.shutdown.cancel();
}

#[tokio::test]
async fn non_holder_voice_is_dropped_and_denied_and_terminator_goes_idle() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let (mut a, mut b) = pair(srv.addr).await;

    a.send(MsgType::RustpttFloor, &request(1)).await;
    assert_eq!(floor_until(&mut a, &[Kind::Granted]).await.request_id, Some(1));
    assert_eq!(floor_until(&mut b, &[Kind::Taken]).await.session, Some(a.session));

    // Bob talks over Alice: dropped, and DENIED once for the spurt.
    b.tunnel(&voice::build_opus(0, 1, &[9; 30], false)).await;
    b.tunnel(&voice::build_opus(0, 2, &[9; 30], false)).await;
    let denied = floor_until(&mut b, &[Kind::Denied]).await;
    assert_eq!((denied.session, denied.reason.as_deref()), (Some(a.session), Some("busy")));
    a.expect_none(MsgType::UdpTunnel, Duration::from_millis(200)).await;
    b.expect_none(MsgType::RustpttFloor, Duration::from_millis(100)).await;

    // The holder's voice is relayed; its terminator is relayed, then IDLE.
    a.tunnel(&voice::build_opus(0, 10, &[7; 40], false)).await;
    a.tunnel(&voice::build_opus(0, 11, &[], true)).await;
    assert_eq!(parse_relayed(&b.expect(MsgType::UdpTunnel).await), (a.session, 10, vec![7; 40], false));
    assert_eq!(parse_relayed(&b.expect(MsgType::UdpTunnel).await), (a.session, 11, vec![], true));
    assert_eq!(floor_until(&mut b, &[Kind::Idle]).await.session, Some(a.session));
    srv.shutdown.cancel();
}

#[tokio::test]
async fn voice_without_request_is_dropped_and_silence_revokes_the_holder() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let (mut a, mut b) = pair(srv.addr).await;

    // Only an explicit REQUEST gets the floor: voice on a free floor is dropped, DENIED "no_floor".
    a.tunnel(&voice::build_opus(0, 1, &[5; 30], false)).await;
    a.tunnel(&voice::build_opus(0, 2, &[5; 30], false)).await;
    let d = floor_until(&mut a, &[Kind::Denied]).await;
    assert_eq!((d.reason.as_deref(), d.session), (Some("no_floor"), None));
    b.expect_none(MsgType::UdpTunnel, Duration::from_millis(200)).await;
    a.expect_none(MsgType::RustpttFloor, Duration::from_millis(100)).await;

    // A holder that goes quiet for 3 s: REVOKED "silence", then IDLE.
    a.take_floor().await;
    a.tunnel(&voice::build_opus(0, 3, &[5; 30], false)).await;
    b.expect(MsgType::UdpTunnel).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;
    let r = floor_until(&mut a, &[Kind::Revoked]).await;
    assert_eq!(r.reason.as_deref(), Some("silence"));
    assert_eq!(floor_until(&mut b, &[Kind::Idle]).await.session, Some(a.session));
    srv.shutdown.cancel();
}

#[tokio::test]
async fn holder_moving_away_is_revoked_and_gets_the_new_channel_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut su = connect_tls(srv.addr, &Identity::new()).await;
    su.login("SuperUser", SU_PASSWORD).await.unwrap();
    su.send(MsgType::ChannelState, &mp::ChannelState { parent: Some(0), name: Some("團隊1".into()), ..Default::default() }).await;
    let team = su.expect_msg::<mp::ChannelState>(MsgType::ChannelState).await.channel_id.unwrap();
    let (mut a, mut b) = pair(srv.addr).await;

    a.send(MsgType::RustpttFloor, &request(1)).await;
    floor_until(&mut a, &[Kind::Granted]).await;
    a.join(team).await;
    let r = floor_until(&mut a, &[Kind::Revoked]).await;
    assert_eq!(r.reason.as_deref(), Some("moved"));
    let snap = next_floor(&mut a).await;
    assert_eq!((snap.kind(), snap.channel_id, snap.session), (Kind::Idle, Some(team), None));
    assert_eq!(floor_until(&mut b, &[Kind::Idle]).await.session, Some(a.session));

    // Bob takes the root floor; Alice moving back gets TAKEN with Bob as the snapshot.
    b.send(MsgType::RustpttFloor, &request(2)).await;
    floor_until(&mut b, &[Kind::Granted]).await;
    a.join(0).await;
    let snap = floor_until(&mut a, &[Kind::Taken]).await;
    assert_eq!((snap.channel_id, snap.session), (Some(0), Some(b.session)));
    srv.shutdown.cancel();
}

#[tokio::test]
async fn holder_disconnecting_frees_the_floor() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let (mut a, mut b) = pair(srv.addr).await;
    a.send(MsgType::RustpttFloor, &request(1)).await;
    floor_until(&mut a, &[Kind::Granted]).await;
    let holder = a.session;
    drop(a);
    assert_eq!(floor_until(&mut b, &[Kind::Idle]).await.session, Some(holder));
    b.send(MsgType::RustpttFloor, &request(2)).await;
    assert_eq!(floor_until(&mut b, &[Kind::Granted, Kind::Denied]).await.kind(), Kind::Granted);
    srv.shutdown.cancel();
}

#[tokio::test]
async fn unknown_message_types_are_ignored() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut a = logged_in(srv.addr, "Alice").await;
    // Type 250 does not exist; a server-only floor kind from a client is ignored too.
    a.send_type(250, &[1, 2, 3]).await;
    a.send(MsgType::RustpttFloor, &mp::RustpttFloor { kind: Some(Kind::Granted as i32), ..Default::default() }).await;
    a.send(MsgType::Ping, &mp::Ping { timestamp: Some(9), ..Default::default() }).await;
    let pong: mp::Ping = a.expect_msg(MsgType::Ping).await;
    assert_eq!(pong.timestamp, Some(9));
    srv.shutdown.cancel();
}

#[tokio::test]
async fn terminator_over_udp_is_sent_three_times() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let (mut a, mut b) = pair(srv.addr).await;
    assert!(a.udp_ping(1).await);
    assert!(b.udp_ping(2).await);
    a.take_floor().await;

    a.udp_send_plain(&voice::build_opus(0, 100, &[3; 60], false)).await;
    a.udp_send_plain(&voice::build_opus(0, 101, &[], true)).await;
    let mut got = vec![];
    for _ in 0..4 {
        got.push(parse_relayed(&b.udp_recv().await.expect("voice over UDP")));
    }
    assert_eq!(got[0], (a.session, 100, vec![3; 60], false));
    for p in &got[1..] {
        assert_eq!(*p, (a.session, 101, vec![], true));
    }
    // Exactly two extra copies, and none over the tunnel (the IDLE datagrams are skipped).
    let extra = b.udp_recv_within(Duration::from_millis(200)).await;
    assert!(extra.is_none(), "a fourth terminator arrived");
    b.expect_none(MsgType::UdpTunnel, Duration::from_millis(100)).await;
    srv.shutdown.cancel();
}

#[tokio::test]
async fn receiver_without_recent_udp_gets_the_tunnel() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let (mut a, mut b) = pair(srv.addr).await;
    assert!(b.udp_ping(2).await);
    // Bob's UDP then goes silent (blocked) for longer than the proof window.
    a.take_floor().await;
    tokio::time::sleep(UDP_PROOF + Duration::from_millis(300)).await;
    a.tunnel(&voice::build_opus(0, 1, &[1; 20], false)).await;
    a.tunnel(&voice::build_opus(0, 2, &[], true)).await;
    assert_eq!(parse_relayed(&b.expect(MsgType::UdpTunnel).await), (a.session, 1, vec![1; 20], false));
    assert_eq!(parse_relayed(&b.expect(MsgType::UdpTunnel).await), (a.session, 2, vec![], true));
    // A fresh UDP packet from Bob proves UDP again.
    assert!(b.udp_ping(3).await);
    a.take_floor().await;
    a.tunnel(&voice::build_opus(0, 3, &[2; 20], false)).await;
    assert_eq!(parse_relayed(&b.udp_recv().await.expect("UDP again")), (a.session, 3, vec![2; 20], false));
    srv.shutdown.cancel();
}

#[tokio::test]
async fn udp_request_is_answered_on_both_paths_and_a_repeat_gets_the_same_answer() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let (mut a, mut b) = pair(srv.addr).await;
    assert!(a.udp_ping(1).await);
    assert!(b.udp_ping(2).await);

    a.udp_send_floor(&request(5)).await;
    let g_udp = a.udp_recv_floor().await.expect("GRANTED over UDP");
    let g_tcp = floor_until(&mut a, &[Kind::Granted, Kind::Denied]).await;
    assert_eq!(g_udp, g_tcp, "the UDP copy is the TCP message byte for byte");
    assert_eq!((g_udp.kind(), g_udp.request_id, g_udp.session), (Kind::Granted, Some(5), Some(a.session)));
    let seq = g_udp.seq.expect("seq set");
    // Bob: TAKEN on TCP, and on UDP twice (the 20 ms resend), all with the grant's seq.
    let t_tcp = floor_until(&mut b, &[Kind::Taken]).await;
    assert_eq!((t_tcp.session, t_tcp.seq), (Some(a.session), Some(seq)));
    for _ in 0..2 {
        assert_eq!(b.udp_recv_floor().await.expect("TAKEN over UDP"), t_tcp);
    }

    // The TCP copy of the same REQUEST: GRANTED again on TCP only; nothing new for Bob.
    a.send(MsgType::RustpttFloor, &request(5)).await;
    assert_eq!(floor_until(&mut a, &[Kind::Granted, Kind::Denied]).await, g_tcp);
    assert!(a.udp_recv_floor_within(Duration::from_millis(200)).await.is_none());
    // A UDP repeat: GRANTED again on UDP only.
    a.udp_send_floor(&request(5)).await;
    assert_eq!(a.udp_recv_floor().await.expect("repeat over UDP"), g_udp);
    a.expect_none(MsgType::RustpttFloor, Duration::from_millis(200)).await;
    b.expect_none(MsgType::RustpttFloor, Duration::from_millis(100)).await;
    assert!(b.udp_recv_floor_within(Duration::from_millis(100)).await.is_none());

    // Bob asks over UDP while Alice holds it: DENIED on both paths; a repeat is DENIED again.
    b.udp_send_floor(&request(7)).await;
    let d = b.udp_recv_floor().await.expect("DENIED over UDP");
    assert_eq!((d.kind(), d.request_id, d.session, d.seq), (Kind::Denied, Some(7), Some(a.session), Some(seq)));
    assert_eq!(floor_until(&mut b, &[Kind::Denied]).await, d);
    b.udp_send_floor(&request(7)).await;
    assert_eq!(b.udp_recv_floor().await.expect("DENIED again"), d);

    // RELEASE over UDP: IDLE with the next seq, on TCP and UDP to both.
    a.udp_send_floor(&release(5)).await;
    let idle = floor_until(&mut b, &[Kind::Idle]).await;
    assert_eq!((idle.session, idle.seq), (Some(a.session), Some(seq + 1)));
    assert_eq!(b.udp_recv_floor().await.expect("IDLE over UDP"), idle);
    assert_eq!(floor_until(&mut a, &[Kind::Idle]).await, idle);
    // Its repeat changes nothing.
    a.udp_send_floor(&release(5)).await;
    b.expect_none(MsgType::RustpttFloor, Duration::from_millis(200)).await;
    srv.shutdown.cancel();
}

#[tokio::test]
async fn stale_release_does_not_free_a_newer_grant() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let (mut a, mut b) = pair(srv.addr).await;
    a.send(MsgType::RustpttFloor, &request(1)).await;
    floor_until(&mut a, &[Kind::Granted]).await;
    // Press 2 (RELEASE 1 lost), then RELEASE 1 arrives late.
    a.send(MsgType::RustpttFloor, &request(2)).await;
    assert_eq!(floor_until(&mut a, &[Kind::Granted]).await.request_id, Some(2));
    a.send(MsgType::RustpttFloor, &release(1)).await;
    b.send(MsgType::RustpttFloor, &request(9)).await;
    let d = floor_until(&mut b, &[Kind::Granted, Kind::Denied]).await;
    assert_eq!((d.kind(), d.session), (Kind::Denied, Some(a.session)), "the floor is still Alice's");
    a.send(MsgType::RustpttFloor, &release(2)).await;
    assert_eq!(floor_until(&mut b, &[Kind::Idle]).await.session, Some(a.session));
    srv.shutdown.cancel();
}

#[tokio::test]
async fn floor_datagram_that_fails_crypto_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let (mut a, _b) = pair(srv.addr).await;
    assert!(a.udp_ping(1).await);
    // A REQUEST in plaintext (no crypto) from Alice's own address.
    let mut p = vec![voice::TYPE_FLOOR << 5];
    prost::Message::encode(&request(3), &mut p).unwrap();
    a.udp_socket().await.send(&p).await.unwrap();
    a.expect_none(MsgType::RustpttFloor, Duration::from_millis(300)).await;
    assert!(a.udp_recv_floor_within(Duration::from_millis(100)).await.is_none());
    srv.shutdown.cancel();
}
