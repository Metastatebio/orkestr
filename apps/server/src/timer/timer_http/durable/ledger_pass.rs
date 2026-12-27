//! Task ledger system continuations in the durable timer pass: a due continuation is
//! admitted with its Core-owned window intent or not at all; refusals never stop timers.

// Task ledger system continuations in the durable timer pass.
// Same trusted supervisor Store, pass, drain pause and window-dispatch choice as timer
// occurrences and thread asks: a due continuation is admitted with its Core-owned window intent
// or not at all. A refusal never stops timers: continuations stay durable and are retried on the
// next pass; a lasting refusal is logged once. While a release cut this process accepted still
// holds inputs of a conversation, its continuations wait (`cut_release::CutReleases`).

use orkestr_v2_store_sqlite::{ledger::GoalSessions, Store};
use std::{sync::Arc, time::Duration};
use tokio::time::Instant;

/// How often goals get their next start and the quota files are read.
const GOALS_EVERY: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct GoalSessionClock {
    pub quota: Option<Arc<crate::provider_quota_http::Source>>,
    spare: GoalSessions,
    next: Option<Instant>,
}

impl GoalSessionClock {
    async fn pass(&mut self, supervisor: &Store, now: i64) {
        if self.next.is_some_and(|next| next > Instant::now()) {
            return;
        }
        self.next = Some(Instant::now() + GOALS_EVERY);
        self.spare = match &self.quota {
            Some(quota) => quota.goal_sessions(now).await,
            None => GoalSessions::default(),
        };
        if let Err(error) = supervisor.schedule_goal_sessions(now).await {
            eprintln!(
                "{}",
                serde_json::json!({"event":"ledger_goal_sessions_refused","reason":format!("{error:?}")})
            );
        }
    }
}

/// One bounded pass; returns how many continuations were admitted.
/// `release_cuts`: `CutReleases::accepted_cuts`.
pub(super) async fn advance(
    supervisor: &Store,
    queue_window: bool,
    release_cuts: &[String],
    goals: &mut GoalSessionClock,
    refusal: &mut Option<String>,
) -> u32 {
    let now = jiff::Timestamp::now().as_millisecond();
    goals.pass(supervisor, now).await;
    match supervisor
        .advance_ledger(queue_window, release_cuts, goals.spare, now)
        .await
    {
        Ok(tick) => {
            *refusal = None;
            tick.admitted
        }
        Err(error) => {
            let reason = format!("{error:?}");
            if refusal.as_deref() != Some(reason.as_str()) {
                eprintln!(
                    "{}",
                    serde_json::json!({"event":"ledger_system_pass_refused","reason":reason,"continuations_remain_durable":true})
                );
                *refusal = Some(reason);
            }
            0
        }
    }
}
