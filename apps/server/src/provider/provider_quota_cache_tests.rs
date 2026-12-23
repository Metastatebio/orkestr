use super::*;
use crate::{
    desktop_broker::Broker,
    provider_quota_http::{cache, Source},
};
use orkestr_v2_contracts::OwnerId;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::oneshot,
};

fn snapshot(percent: f64) -> Snapshot {
    serde_json::from_value(serde_json::json!({
        "quota":{"codex":{"weeklyRemainingPct":percent},"claude":{}},
        "staleAfterMs":120000
    }))
    .unwrap()
}
fn new_source(address: std::net::SocketAddr) -> Arc<Source> {
    Arc::new(Source {
        broker: Broker::new(&format!("http://{address}"), "a".repeat(24)).unwrap(),
        owner: OwnerId(uuid::Uuid::new_v4()),
        legacy_owner: "synthetic-owner".into(),
        cache: cache::Cache::default(),
    })
}
fn seed(source: &Source, age: Duration) {
    source.cache.value.send_replace(Some(Cached {
        snapshot: snapshot(42.0),
        received: Instant::now() - age,
    }));
}
async fn respond(socket: &mut tokio::net::TcpStream, body: &str) {
    let mut request = Vec::new();
    loop {
        request.push(socket.read_u8().await.unwrap());
        if request.ends_with(b"\r\n\r\n") {
            break;
        }
    }
    socket
        .write_all(
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn warm_requests_return_during_one_blocked_refresh_and_then_update() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source = new_source(listener.local_addr().unwrap());
    seed(&source, REFRESH_AFTER + Duration::from_secs(1));
    let (release, held) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        held.await.unwrap();
        respond(
            &mut socket,
            &serde_json::to_string(&snapshot(17.0)).unwrap(),
        )
        .await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), listener.accept())
                .await
                .is_err()
        );
    });
    let mut updates = source.cache.value.subscribe();
    let requests = (0..20)
        .map(|_| {
            let source = source.clone();
            tokio::spawn(async move { source.snapshot().await.unwrap() })
        })
        .collect::<Vec<_>>();
    // The upstream is still blocked: all these responses must finish independently.
    for request in requests {
        let value = tokio::time::timeout(Duration::from_millis(200), request)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(value.quota.codex.weekly_remaining_pct, Some(42.0));
        assert!(value.quota.codex.stale);
    }
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(1), updates.changed())
        .await
        .unwrap()
        .unwrap();
    let value = source.snapshot().await.unwrap();
    assert_eq!(value.quota.codex.weekly_remaining_pct, Some(17.0));
    assert!(!value.quota.codex.stale);
    server.await.unwrap();
}

#[tokio::test]
async fn cold_timeout_keeps_refresh_alive_and_expired_data_is_never_returned() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source = new_source(listener.local_addr().unwrap());
    seed(&source, RETAIN_FOR);
    let (release, held) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        held.await.unwrap();
        respond(
            &mut socket,
            &serde_json::to_string(&snapshot(11.0)).unwrap(),
        )
        .await;
    });
    let mut updates = source.cache.value.subscribe();
    assert!(
        tokio::time::timeout(Duration::from_millis(450), source.snapshot())
            .await
            .unwrap()
            .is_err()
    );
    release.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(1), updates.changed())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        source
            .snapshot()
            .await
            .unwrap()
            .quota
            .codex
            .weekly_remaining_pct,
        Some(11.0)
    );
    server.await.unwrap();
}

#[tokio::test]
async fn invalid_refresh_preserves_last_good_data_and_backs_off() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source = new_source(listener.local_addr().unwrap());
    seed(&source, REFRESH_AFTER);
    let (finished, done) = oneshot::channel();
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        respond(
            &mut socket,
            &serde_json::to_string(&snapshot(101.0)).unwrap(),
        )
        .await;
        finished.send(()).unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(100), listener.accept())
                .await
                .is_err()
        );
    });
    source.refresh_if_due();
    done.await.unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while source.cache.refresh.lock().unwrap().running {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    for _ in 0..3 {
        let value = source.snapshot().await.unwrap();
        assert_eq!(value.quota.codex.weekly_remaining_pct, Some(42.0));
        assert!(value.quota.codex.stale);
    }
    server.await.unwrap();
}

#[tokio::test]
async fn fresh_cache_does_not_call_upstream_and_expiry_is_bounded() {
    let source = new_source("127.0.0.1:9".parse().unwrap());
    seed(&source, Duration::ZERO);
    assert!(!source.snapshot().await.unwrap().quota.codex.stale);
    assert!(source.cache.refresh.lock().unwrap().attempted.is_none());
    let other = new_source("127.0.0.1:9".parse().unwrap());
    assert!(other.cache.value.borrow().is_none());
}

fn codex(snapshot: Option<Snapshot>) -> Option<(f64, bool)> {
    let codex = snapshot?.quota.codex;
    Some((codex.weekly_remaining_pct?, codex.stale))
}

/// An upstream that accepts the read and never answers.
async fn hung() -> (Arc<Source>, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source = new_source(listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let mut open = Vec::new();
        loop {
            open.push(listener.accept().await.unwrap());
        }
    });
    (source, server)
}

#[test]
fn a_footer_reading_is_current_for_five_minutes_and_kept_for_sixty() {
    let shown = |seconds: u64| {
        let cached = Cached {
            snapshot: snapshot(42.0),
            received: Instant::now(),
        };
        codex(cached.for_footer(Duration::from_secs(seconds)))
    };
    assert_eq!(shown(0), Some((42.0, false)));
    assert_eq!(shown(299), Some((42.0, false)));
    assert_eq!(shown(300), Some((42.0, true)));
    assert_eq!(shown(3600), Some((42.0, true)));
    assert_eq!(shown(3601), None);
}

/// 2026-12-23: the first message after a quiet spell read "no data",
/// because the read took 581 ms and the footer waited 250 ms.
#[tokio::test]
async fn a_footer_waits_for_a_slow_read_and_shows_its_value() {
    for seeded in [false, true] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let source = new_source(listener.local_addr().unwrap());
        if seeded {
            seed(&source, FOOTER_STALE_AFTER);
        }
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_millis(600)).await;
            let body = serde_json::to_string(&snapshot(17.0)).unwrap();
            respond(&mut socket, &body).await;
        });
        assert_eq!(codex(source.footer_snapshot().await), Some((17.0, false)));
        server.await.unwrap();
    }
}

#[tokio::test]
async fn a_hung_read_delays_footers_by_two_seconds_in_total() {
    let (source, server) = hung().await;
    seed(&source, FOOTER_STALE_AFTER);
    let started = Instant::now();
    assert_eq!(codex(source.footer_snapshot().await), Some((42.0, true)));
    let waited = started.elapsed();
    assert!(
        waited >= FOOTER_WAIT - Duration::from_millis(100) && waited < Duration::from_millis(2500),
        "{waited:?}"
    );
    // The same read is still running: later sends do not wait for it again.
    let again = Instant::now();
    for _ in 0..5 {
        assert_eq!(codex(source.footer_snapshot().await), Some((42.0, true)));
    }
    assert!(again.elapsed() < Duration::from_millis(200));
    server.abort();
}

#[tokio::test]
async fn a_current_footer_reading_is_used_at_once_while_a_read_hangs() {
    let (source, server) = hung().await;
    seed(&source, REFRESH_AFTER);
    let started = Instant::now();
    assert_eq!(codex(source.footer_snapshot().await), Some((42.0, false)));
    assert!(started.elapsed() < Duration::from_millis(200));
    assert!(source.cache.refresh.lock().unwrap().running);
    server.abort();
}

#[tokio::test]
async fn a_failed_read_ends_the_wait_and_keeps_the_last_reading() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let source = new_source(listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        // Out of range: refused by the snapshot check.
        let body = serde_json::to_string(&snapshot(101.0)).unwrap();
        respond(&mut socket, &body).await;
    });
    seed(&source, FOOTER_STALE_AFTER);
    let started = Instant::now();
    assert_eq!(codex(source.footer_snapshot().await), Some((42.0, true)));
    assert!(started.elapsed() < Duration::from_secs(1));
    server.await.unwrap();
    // Nothing known and the read just failed: "no data", without a wait.
    source.cache.value.send_replace(None);
    let started = Instant::now();
    assert!(source.footer_snapshot().await.is_none());
    assert!(started.elapsed() < Duration::from_millis(200));
}
