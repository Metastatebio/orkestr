//! Which release cut's queue holds this process releases, and when.

// Core lists the candidate cuts, made by a guarded `release-…` or `forced-release…` Stop
// (`Store::cut_release_candidates`). This process accepts a candidate as the update's cut only
// with one of these anchors:
//
// - a `release-…` cut: its Root record names the run. Which release it was does not matter:
//   after a second release or a rollback this process still owes the first one's inputs;
// - a `forced-release…` cut has no record: the deploy drain it was made under, which the
//   previous process was stopped in (startup) or which ended while this process lives.
//
// Deadline, budget, shutdown, runtime and operator (`lead-…`) cuts are never candidates, and
// a cut long past its record's expiry is not taken on: their holds stay.
//
// Ordering: a recorded cut's turn resumes once per cut. Until its continuation is queued, the
// WhatsApp recovery has decided against one, or the wait is over, nothing else starts in its chat (`awaits_turn`): the continuation
// takes the first place and the session, then come the held inputs and the new ones. Until a later Deep turn of the conversation
// was admitted (that resume, or a newer message), at most [`RESUME_WAIT_MS`] and never past
// the record's expiry, the cut's held inputs stay held and are parked: the window dispatcher
// skips their queued intents instead of withdrawing them. Then they are released in queue
// order, each once (`Store::release_cut_holds`): every one that never started, whoever sent
// it. An input that may have run, or whose source refuses it, keeps the later ones parked
// until the same deadline; after it, it is passed over with an ALERT: it stays held and never
// runs, and the rest follows in order. A refused restore is logged once and retried with a
// growing backoff. A cut is dropped (and unparked) [`SLACK_MS`] after its record expired.
use crate::deploy_drain::DrainEpisode;
use crate::release_interruption::{RecordedCut, ReleaseInterruptions};
use orkestr_v2_contracts::{ConversationId, RunId};
pub use orkestr_v2_store_sqlite::CUT_RELEASE_SLACK_MS as SLACK_MS;
use orkestr_v2_store_sqlite::{
    CutCandidate, CutPassRule, CutTurn, ReleasedContinuation, Store, CUT_INPUT_OUTDATED,
};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    sync::{Arc, Mutex},
};

/// Longest wait for the cut turn's resume, by the WhatsApp recovery or by
/// Core itself (`Store::continue_cut_turn`).
pub const RESUME_WAIT_MS: i64 = 6 * 60 * 1000;
/// Inputs released per cut and pass.
const BATCH: u32 = 200;
/// Candidate cuts read per acceptance.
const CANDIDATES: u32 = 500;
const RETRY_FIRST_MS: i64 = 5_000;
const RETRY_MAX_MS: i64 = 10 * 60 * 1000;

type SettleFuture = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// An accepted cut and its deadlines (unix ms).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Accepted {
    /// Until when its resume is awaited (0: not at all).
    pub resume_until_ms: i64,
    /// Until when an input that cannot be released blocks the later ones
    /// (they stay parked); after it, such an input is passed over.
    pub block_until_ms: i64,
    /// When this process stops working on the cut at all.
    pub until_ms: i64,
    /// When the cut was made: an older cut's inputs come first.
    pub cut_ms: i64,
}

/// A cut turn that has to go on before anything else of its chat.
struct Turn {
    conversation: String,
    grant: ReleasedContinuation,
    until_ms: i64,
}

/// Whether `cut` is an update's cut (see the module notes). `record`: the
/// Root record of its run; `episodes`: the drains that may contain it.
pub(crate) fn accept(
    cut: &CutCandidate,
    record: Option<&RecordedCut>,
    episodes: &[DrainEpisode],
    now_ms: i64,
) -> Option<Accepted> {
    let drained = episodes
        .iter()
        .any(|e| e.since_ms <= cut.cut_ms && cut.cut_ms <= e.until_ms);
    let block_until_ms = now_ms.saturating_add(RESUME_WAIT_MS);
    if cut.forced {
        return drained.then_some(Accepted {
            resume_until_ms: 0,
            block_until_ms,
            until_ms: now_ms.saturating_add(SLACK_MS),
            cut_ms: cut.cut_ms,
        });
    }
    let record = record?;
    // The record's expiry plus the slack bounds the cut's life.
    let until_ms = record.expires_at_ms.saturating_add(SLACK_MS);
    (now_ms <= until_ms).then(|| Accepted {
        resume_until_ms: record.expires_at_ms.min(block_until_ms),
        block_until_ms,
        until_ms,
        cut_ms: cut.cut_ms,
    })
}

/// Delay before the next restore attempt after `refusals` refusals.
pub(crate) fn retry_after_ms(refusals: u32) -> i64 {
    (RETRY_FIRST_MS << refusals.saturating_sub(1).min(10)).min(RETRY_MAX_MS)
}

#[derive(Default)]
struct Retry {
    refusals: u32,
    due_ms: i64,
}

#[derive(Default)]
struct State {
    accepted: BTreeMap<String, Accepted>,
    /// Parked input event -> its cut.
    parked: HashMap<String, String>,
    retries: HashMap<String, Retry>,
    /// Cut turns without a continuation yet, with the grant of their Root
    /// record and until when (unix ms) their chats wait for it.
    turns: Vec<Turn>,
    /// (cut, input) blocks already logged.
    blocked: HashSet<(String, String)>,
}

/// The release cuts this process accepted, shared by the startup pass, the
/// drain settle hook, the ledger observer's ticks and the window dispatcher.
#[derive(Default)]
pub struct CutReleases {
    state: Mutex<State>,
}

impl CutReleases {
    /// Whether the dispatcher must leave this input's intent queued.
    pub fn is_parked(&self, event: &str) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| state.parked.contains_key(event))
    }

    /// Whether a cut turn of this chat still has to go on first.
    pub fn awaits_turn(&self, conversation: &ConversationId) -> bool {
        self.state.lock().is_ok_and(|state| {
            !state.turns.is_empty() && {
                let id = conversation.to_string();
                state.turns.iter().any(|turn| turn.conversation == id)
            }
        })
    }

    /// The Stop boundaries of the cuts this process accepted and still works
    /// on. The timer supervisor's ledger pass admits no system continuation
    /// of a conversation one of them still holds inputs of (ORK-896): its
    /// turn would run ahead of them and count as the cut turn's resume.
    pub fn accepted_cuts(&self) -> Vec<String> {
        self.state
            .lock()
            .map(|state| state.accepted.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Test-only: accept `cut` with these deadlines, as `accept_from` does.
    #[cfg(test)]
    pub(crate) fn accept_for_tests(&self, cut: &str, accepted: Accepted) {
        self.state
            .lock()
            .unwrap()
            .accepted
            .insert(cut.into(), accepted);
    }

    /// Test-only: a cut turn of this chat has no continuation yet.
    #[cfg(test)]
    pub(crate) fn await_turn_for_tests(&self, conversation: &ConversationId, waits: bool) {
        let mut state = self.state.lock().unwrap();
        state.turns.clear();
        if waits {
            state.turns.push(Turn {
                conversation: conversation.to_string(),
                grant: ReleasedContinuation {
                    source_run_id: RunId(uuid::Uuid::new_v4()),
                    provider_generation: 0,
                },
                until_ms: i64::MAX,
            });
        }
    }

    /// Test-only: park `event` for `cut`, as a pass awaiting the resume does.
    #[cfg(test)]
    pub(crate) fn park_for_tests(&self, event: &str, cut: &str) {
        self.state
            .lock()
            .unwrap()
            .parked
            .insert(event.into(), cut.into());
    }

    /// Accept the candidates cut in `[since_ms, before_ms)` that have an
    /// anchor. Returns how many were newly accepted.
    pub(crate) async fn accept_from(
        &self,
        store: &Store,
        records: Option<&ReleaseInterruptions>,
        episodes: &[DrainEpisode],
        (since_ms, before_ms): (Option<i64>, i64),
        now_ms: i64,
    ) -> usize {
        let candidates = match store
            .cut_release_candidates(since_ms, before_ms, CANDIDATES)
            .await
        {
            Ok(candidates) => candidates,
            Err(error) => {
                eprintln!("orkestr-v2-server cut_release_candidates_failed error={error:?}");
                return 0;
            }
        };
        let mut accepted = 0;
        for cut in &candidates {
            let record = if cut.forced {
                None
            } else {
                record_of(records, cut)
            };
            let Some(decision) = accept(cut, record.as_ref(), episodes, now_ms) else {
                continue;
            };
            let Ok(mut state) = self.state.lock() else {
                return accepted;
            };
            if state
                .accepted
                .insert(cut.boundary_event_id.clone(), decision)
                .is_none()
            {
                accepted += 1;
                eprintln!(
                    "orkestr-v2-server cut_release_accepted conversation={} run={} boundary={} stop={} resume_wait_ms={}",
                    cut.conversation_id,
                    cut.run_id,
                    cut.boundary_event_id,
                    if cut.forced { "forced-release" } else { "release" },
                    (decision.resume_until_ms - now_ms).max(0)
                );
            }
        }
        accepted
    }

    /// Take on the cut turns of `[since_ms, before_ms)`
    /// (`Store::cut_turn_candidates`), by the same rule as their holds.
    async fn accept_turns(
        &self,
        store: &Store,
        records: Option<&ReleaseInterruptions>,
        episodes: &[DrainEpisode],
        (since_ms, before_ms): (Option<i64>, i64),
        now_ms: i64,
    ) {
        let Some(records) = records else { return };
        let turns = match store
            .cut_turn_candidates(since_ms, before_ms, CANDIDATES)
            .await
        {
            Ok(turns) => turns,
            Err(error) => {
                eprintln!("ALERT orkestr-v2-server cut_turn_candidates_failed error={error:?}");
                return;
            }
        };
        for cut in &turns {
            let record = record_of(Some(records), cut);
            let Some(decision) = accept(cut, record.as_ref(), episodes, now_ms) else {
                continue;
            };
            let (Ok(conversation), Ok(run)) = (cut.conversation_id.parse(), cut.run_id.parse())
            else {
                continue;
            };
            // None: the record has expired.
            if let Some(grant) = records.grant(&ConversationId(conversation), &RunId(run), now_ms) {
                if let Ok(mut state) = self.state.lock() {
                    state.turns.push(Turn {
                        conversation: conversation.to_string(),
                        grant,
                        until_ms: decision.resume_until_ms,
                    });
                }
            }
        }
    }

    /// Continue the accepted cut turns, each once. Returns how many chats need
    /// not wait for one any more.
    async fn continue_turns(&self, store: &Store, now_ms: i64) -> usize {
        // Their chats keep waiting while this pass works on them.
        let turns: Vec<_> = self
            .state
            .lock()
            .map(|state| {
                let turns = state.turns.iter();
                turns.map(|t| (t.grant.clone(), t.until_ms)).collect()
            })
            .unwrap_or_default();
        let mut settled = Vec::new();
        for (grant, until_ms) in turns {
            let run = grant.source_run_id.clone();
            match store.continue_cut_turn(&grant).await {
                Ok(CutTurn::Continued(message)) => {
                    eprintln!("orkestr-v2-server cut_turn_continued run={run} message={message}");
                }
                Ok(CutTurn::Over) => {
                    eprintln!("orkestr-v2-server cut_turn_settled run={run}: its continuation or a later turn has the session, or the owner stopped it");
                }
                answer if now_ms >= until_ms => {
                    eprintln!(
                        "ALERT orkestr-v2-server cut_turn_not_continued run={run} last={answer:?}"
                    );
                }
                _ => continue,
            }
            settled.push(run);
        }
        if let Ok(mut state) = self.state.lock() {
            state
                .turns
                .retain(|turn| !settled.contains(&turn.grant.source_run_id));
        }
        settled.len()
    }

    /// One pass over every accepted cut: its turn first, then its held inputs.
    /// Returns how many chats or inputs may go on (the dispatcher looks again).
    pub async fn pass(&self, store: &Store, now_ms: i64) -> usize {
        let queued = self.continue_turns(store, now_ms).await;
        let (cuts, skip) = match self.state.lock() {
            Ok(state) => (
                state
                    .accepted
                    .iter()
                    .map(|(cut, accepted)| (cut.clone(), *accepted))
                    .collect::<Vec<_>>(),
                state
                    .retries
                    .iter()
                    .filter(|(_, retry)| retry.due_ms > now_ms)
                    .map(|(event, _)| event.clone())
                    .collect::<HashSet<_>>(),
            ),
            Err(_) => return queued,
        };
        let mut total = queued;
        let mut cuts = cuts;
        cuts.sort_by_key(|(_, accepted)| accepted.cut_ms);
        for (cut, accepted) in cuts {
            if now_ms > accepted.until_ms {
                self.drop_cut(&cut);
                continue;
            }
            let rule = CutPassRule {
                wait_for_resume: accepted.resume_until_ms > now_ms,
                pass_blockers: now_ms >= accepted.block_until_ms,
            };
            let pass = match store.release_cut_holds(&cut, rule, &skip, BATCH).await {
                Ok(pass) => pass,
                Err(error) => {
                    eprintln!(
                        "orkestr-v2-server cut_hold_release_failed boundary={cut} error={error:?}"
                    );
                    continue;
                }
            };
            for hold in &pass.released {
                eprintln!(
                    "orkestr-v2-server cut_hold_released conversation={} message={} boundary={} intent={}",
                    hold.conversation_id,
                    hold.message_id,
                    hold.boundary_event_id,
                    if hold.restored_intent { "restored" } else { "queued" }
                );
            }
            total += pass.released.len();
            let Ok(mut state) = self.state.lock() else {
                return total;
            };
            state.parked.retain(|_, parked_cut| parked_cut != &cut);
            for event in &pass.parked {
                state.parked.insert(event.clone(), cut.clone());
            }
            for hold in &pass.released {
                state.retries.remove(&hold.event_id);
            }
            for event in &pass.refused {
                let retry = state.retries.entry(event.clone()).or_default();
                retry.refusals += 1;
                retry.due_ms = now_ms.saturating_add(retry_after_ms(retry.refusals));
                if retry.refusals == 1 {
                    eprintln!(
                        "ALERT orkestr-v2-server cut_hold_restore_refused boundary={cut} event={event}; retried with backoff, logged once"
                    );
                }
            }
            for hold in &pass.skipped {
                if state
                    .blocked
                    .insert((cut.clone(), format!("skip:{}", hold.event_id)))
                {
                    eprintln!(
                        "{}orkestr-v2-server cut_hold_passed_over conversation={} message={} boundary={cut} reason={:?}",
                        if hold.disposition == Some(CUT_INPUT_OUTDATED) { "" } else { "ALERT " },
                        hold.conversation_id, hold.message_id,
                        hold.disposition.unwrap_or("input held after the release deadline")
                    );
                }
            }
            if let Some(blocked) = &pass.blocked {
                let key = (cut.clone(), blocked.event_id.clone());
                if !pass.refused.contains(&blocked.event_id) && state.blocked.insert(key) {
                    eprintln!(
                        "orkestr-v2-server cut_hold_kept conversation={} message={} boundary={cut}: it stays held and keeps the later inputs of this cut",
                        blocked.conversation_id, blocked.message_id
                    );
                }
            }
            if pass.remaining == 0 {
                drop(state);
                self.drop_cut(&cut);
            }
        }
        total
    }

    /// Stop working on `cut`: nothing of it stays parked.
    fn drop_cut(&self, cut: &str) {
        if let Ok(mut state) = self.state.lock() {
            let parked = state.parked.len();
            state.parked.retain(|_, parked_cut| parked_cut != cut);
            if state.parked.len() < parked {
                eprintln!(
                    "ALERT orkestr-v2-server cut_hold_unparked boundary={cut}: its deadline passed; its held inputs stay held"
                );
            }
            state.accepted.remove(cut);
            state.blocked.retain(|(blocked_cut, _)| blocked_cut != cut);
        }
    }
}

fn record_of(records: Option<&ReleaseInterruptions>, cut: &CutCandidate) -> Option<RecordedCut> {
    let records = records?;
    let conversation = ConversationId(cut.conversation_id.parse().ok()?);
    let run = RunId(cut.run_id.parse().ok()?);
    records.recorded(&conversation, &run)
}

impl crate::AppState {
    /// Trusted startup, before serving: accept the update's cut(s) and run
    /// the first pass, so the dispatcher finds their intents queued (or
    /// parked). Registers the drain settle hook for a train that aborts while
    /// this process lives. Returns the shared state for the observer's ticks.
    pub async fn start_cut_release(&self, started_ms: i64) -> Arc<CutReleases> {
        let releases = self.cut_releases.clone();
        let previous = self.deploy_drain.take_previous_episode();
        releases
            .accept_from(
                &self.store,
                self.release_interruptions.as_deref(),
                previous.as_slice(),
                (None, started_ms),
                started_ms,
            )
            .await;
        releases
            .accept_turns(
                &self.store,
                self.release_interruptions.as_deref(),
                previous.as_slice(),
                (None, started_ms),
                started_ms,
            )
            .await;
        releases.pass(&self.store, started_ms).await;
        let (store, records, settled, wake) = (
            self.store.clone(),
            self.release_interruptions.clone(),
            releases.clone(),
            self.ledger_dispatch_wake(),
        );
        self.deploy_drain
            .set_settle_hook(Arc::new(move |episode: DrainEpisode| -> SettleFuture {
                let (store, records, releases, wake) = (
                    store.clone(),
                    records.clone(),
                    settled.clone(),
                    wake.clone(),
                );
                Box::pin(async move {
                    let now = crate::deploy_drain::now_ms();
                    releases
                        .accept_from(
                            &store,
                            records.as_deref(),
                            &[episode],
                            (Some(episode.since_ms), episode.until_ms.saturating_add(1)),
                            now,
                        )
                        .await;
                    releases
                        .accept_turns(
                            &store,
                            records.as_deref(),
                            &[episode],
                            (Some(episode.since_ms), episode.until_ms.saturating_add(1)),
                            now,
                        )
                        .await;
                    if releases.pass(&store, now).await > 0 {
                        if let Some(wake) = &wake {
                            wake();
                        }
                    }
                })
            }));
        releases
    }
}

#[cfg(test)]
#[path = "cut_release_tests.rs"]
mod tests;
