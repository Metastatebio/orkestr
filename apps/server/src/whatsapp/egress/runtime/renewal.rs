//! Keeps the egress machine session valid.
//!
//! What is left of the session decides, never this process's uptime: a host
//! that restarts often would otherwise not renew it at all. It is checked at
//! the start and then every [`CHECK`], and renewed below half its lifetime,
//! which leaves hours to repair a renewal that keeps failing.
use orkestr_v2_application::runtime::RuntimeStoreError;
use orkestr_v2_store_sqlite::{Store, WHATSAPP_EGRESS_SESSION_S};
use std::time::Duration;
use tokio::time::Instant;

const CHECK: Duration = Duration::from_secs(10 * 60);
/// Between two attempts while the check or the renewal fails.
const RETRY: Duration = Duration::from_secs(60);
/// Failures in a row of a store that does not answer before the first alert.
const QUIET_FAILURES: u32 = 3;
/// Failures between two alerts.
const ALERT_EVERY: u32 = 10;

pub(super) struct Renewal {
    due: Instant,
    failures: u32,
}

impl Renewal {
    /// Due at once.
    pub(super) fn new() -> Self {
        Self {
            due: Instant::now(),
            failures: 0,
        }
    }

    /// Check and renew when due; the operator alert of a failure.
    pub(super) async fn keep(&mut self, store: &Store) -> Option<String> {
        if Instant::now() < self.due {
            return None;
        }
        let left = store.whatsapp_egress_credential_left().await;
        let result = match left {
            Ok(left) if left >= WHATSAPP_EGRESS_SESSION_S / 2 => Ok(()),
            Ok(_) => store.renew_whatsapp_egress_credential().await.map(|_| ()),
            Err(error) => Err(error),
        };
        match result {
            Ok(()) => {
                self.failures = 0;
                self.due = Instant::now() + CHECK;
                None
            }
            Err(error) => {
                self.failures += 1;
                self.due = Instant::now() + RETRY;
                alert_due(self.failures, error).then(|| {
                    let left = left.map_or("unknown".to_owned(), |left| (left / 60).to_string());
                    format!(
                        "ALERT whatsapp_egress_credential_not_renewed minutes_left={left} failures={} reason={error:?}",
                        self.failures
                    )
                })
            }
        }
    }
}

/// A refusal alerts at once, a store that does not answer from the third
/// failure on; both again every ten failures.
fn alert_due(failures: u32, error: RuntimeStoreError) -> bool {
    let first = match error {
        RuntimeStoreError::Busy | RuntimeStoreError::Unavailable => QUIET_FAILURES,
        _ => 1,
    };
    failures >= first && (failures - first).is_multiple_of(ALERT_EVERY)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_refusal_alerts_at_once_and_a_silent_store_soon() {
        let alerts = |error| {
            (1..=23)
                .filter(|failures| alert_due(*failures, error))
                .collect::<Vec<_>>()
        };
        assert_eq!(alerts(RuntimeStoreError::Unauthorized), [1, 11, 21]);
        assert_eq!(alerts(RuntimeStoreError::Unavailable), [3, 13, 23]);
    }
}
