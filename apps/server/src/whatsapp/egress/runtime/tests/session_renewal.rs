//! The egress machine session never runs out while Core restarts.
use super::super::renewal::Renewal;
use super::*;

const HOUR: i64 = 3600;

impl Harness {
    async fn session_left(&self) -> i64 {
        sqlx::query_scalar("SELECT expires_at-unixepoch() FROM auth_sessions")
            .fetch_one(&mut self.db().await)
            .await
            .unwrap()
    }

    /// Time passes for the session only.
    async fn age_session(&self, seconds: i64) {
        sqlx::query("UPDATE auth_sessions SET expires_at=expires_at-?")
            .bind(seconds)
            .execute(&mut self.db().await)
            .await
            .unwrap();
    }

    async fn restart(&self) {
        let route = self.start().await;
        wait_authority(&route).await;
        route.shutdown().await;
    }
}

#[tokio::test]
async fn a_restart_with_little_time_left_renews_at_once() {
    let h = Harness::new().await;
    h.age_session(h.session_left().await - 300).await;
    h.restart().await;
    assert!(h.session_left().await > 11 * HOUR);
}

#[tokio::test]
async fn repeated_restarts_never_let_the_session_expire() {
    let h = Harness::new().await;
    for _ in 0..6 {
        h.age_session(5 * HOUR).await;
        h.restart().await;
        assert!(h.session_left().await > 6 * HOUR - 60);
    }
}

#[tokio::test]
async fn a_session_with_enough_time_left_is_left_alone() {
    let h = Harness::new().await;
    h.age_session(4 * HOUR).await;
    h.restart().await;
    assert!(h.session_left().await <= 8 * HOUR);
}

#[tokio::test]
async fn a_refused_renewal_alerts_hours_before_the_session_ends() {
    let h = Harness::new().await;
    let egress = h
        .store
        .authorize_whatsapp_egress_supervisor(&h.token)
        .await
        .unwrap();
    let mut renewal = Renewal::new();
    assert_eq!(renewal.keep(&egress).await, None);
    h.age_session(7 * HOUR).await;
    assert_eq!(renewal.keep(&egress).await, None, "not due yet");
    egress.retire_whatsapp_egress_supervisor().await.unwrap();
    let alert = Renewal::new().keep(&egress).await.expect("an alert");
    assert!(
        ["299", "300"].iter().any(|left| alert.starts_with(&format!(
            "ALERT whatsapp_egress_credential_not_renewed minutes_left={left} failures=1"
        ))),
        "{alert}"
    );
    assert!(h.session_left().await > 4 * HOUR, "and time to repair it");
}
