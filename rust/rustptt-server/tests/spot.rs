//! Spot reclaim notice: a fake metadata service, a real server and a logged-in radio.
mod common;
use common::*;
use rustptt_server::spot::{self, Target, Timing};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Serves `answers[i]` to the i-th request (the last one again after that); counts requests.
async fn metadata(answers: Vec<String>) -> (Target, Arc<AtomicUsize>) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let h = hits.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = l.accept().await else { return };
            let n = h.fetch_add(1, Ordering::SeqCst);
            let a = answers[n.min(answers.len() - 1)].clone();
            tokio::spawn(async move {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf).await;
                let _ = s.write_all(a.as_bytes()).await;
            });
        }
    });
    (Target::parse(&format!("http://127.0.0.1:{port}/latest/meta-data/instance/spot/termination-time")).unwrap(), hits)
}

fn not_found() -> String {
    "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n".into()
}

fn reclaim_in(secs: i64) -> String {
    let t = spot::now_ms() / 1000 + secs;
    let (days, rem) = (t.div_euclid(86_400), t.rem_euclid(86_400));
    // civil_from_days (Howard Hinnant)
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    let body = format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", rem / 3600, rem % 3600 / 60, rem % 60);
    format!("HTTP/1.0 200 OK\r\nContent-Length: {}\r\n\r\n{body}", body.len())
}

fn fast(stop_before: u64) -> Timing {
    Timing { every: Duration::from_millis(50), stop_before: Duration::from_secs(stop_before), unknown_lead: Duration::from_secs(1) }
}

#[tokio::test]
async fn a_reclaim_notice_drops_every_radio_and_refuses_new_ones() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let mut radio = connect_tls(srv.addr, &Identity::new()).await;
    radio.login("Hiyoko", "").await.unwrap();
    // No notice for a while, then a reclaim 10 s out: within the 15 s margin, so it acts at once.
    let (target, hits) = metadata(vec![not_found(), not_found(), not_found(), reclaim_in(10)]).await;
    let at = tokio::time::timeout(Duration::from_secs(5), spot::watch(target, srv.shutdown.clone(), fast(15), spot::now_ms))
        .await
        .expect("acted on the notice")
        .expect("reclaim time");
    assert!(hits.load(Ordering::SeqCst) >= 4);
    assert!((at - spot::now_ms() - 10_000).abs() < 3_000, "reclaim time read from the notice");
    assert!(srv.shutdown.is_cancelled());
    assert!(radio.expect_closed().await, "the logged-in radio sees the drop");
    tokio::time::timeout(Duration::from_secs(10), srv.join).await.unwrap().unwrap();
    assert!(try_connect_tls(srv.addr, &Identity::new()).await.is_none(), "no new connections on a machine about to go");
}

#[tokio::test]
async fn the_server_keeps_serving_until_shortly_before_the_reclaim() {
    let dir = tempfile::tempdir().unwrap();
    let srv = start(test_config(dir.path())).await;
    let (target, hits) = metadata(vec![reclaim_in(60)]).await;
    let w = tokio::spawn(spot::watch(target, srv.shutdown.clone(), fast(15), spot::now_ms));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!srv.shutdown.is_cancelled(), "45 s left before the margin: still serving");
    assert!(hits.load(Ordering::SeqCst) >= 2, "keeps reading the notice");
    let mut late = connect_tls(srv.addr, &Identity::new()).await;
    late.login("Sam", "").await.expect("new logins still work during the notice");
    srv.shutdown.cancel(); // a SIGTERM: the watch ends without a reclaim time
    assert_eq!(tokio::time::timeout(Duration::from_secs(2), w).await.unwrap().unwrap(), None);
}

#[tokio::test]
async fn no_notice_or_a_broken_answer_changes_nothing_but_an_unreadable_notice_acts() {
    let (target, hits) = metadata(vec![not_found(), "HTTP/1.0 500 Oops\r\n\r\n".into(), "garbage".into(), not_found()]).await;
    let stop = tokio_util::sync::CancellationToken::new();
    let w = tokio::spawn(spot::watch(target, stop.clone(), fast(15), spot::now_ms));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(!stop.is_cancelled());
    assert!(hits.load(Ordering::SeqCst) >= 4);
    stop.cancel();
    assert_eq!(w.await.unwrap(), None);

    // 200 with a time it cannot read: taken as a reclaim `unknown_lead` (1 s here) out.
    let (target, _) = metadata(vec!["HTTP/1.0 200 OK\r\n\r\nterminate".into()]).await;
    let stop = tokio_util::sync::CancellationToken::new();
    let t0 = std::time::Instant::now();
    let at = tokio::time::timeout(Duration::from_secs(5), spot::watch(target, stop.clone(), fast(0), spot::now_ms)).await.unwrap();
    assert!(at.is_some() && stop.is_cancelled());
    assert!(t0.elapsed() >= Duration::from_millis(800), "waited for the assumed reclaim time");
}

#[tokio::test]
async fn an_unreachable_metadata_service_is_not_a_notice() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    drop(l); // nothing listens: connection refused
    let stop = tokio_util::sync::CancellationToken::new();
    let w = tokio::spawn(spot::watch(
        Target::parse(&format!("http://127.0.0.1:{port}/x")).unwrap(),
        stop.clone(),
        fast(15),
        spot::now_ms,
    ));
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!stop.is_cancelled());
    stop.cancel();
    assert_eq!(w.await.unwrap(), None);
}
