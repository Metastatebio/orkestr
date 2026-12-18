//! Receipt-bound projections. Only Core authenticates, scopes and opens the store.
//! Read requests use a separate read-only pool and in-memory counters.
pub mod deadline_effect;
mod projections;
pub mod publication;

#[cfg(test)]
mod budget_tests;

use super::*;
use orkestr_v2_contracts::capability::Operation;
use serde::Deserialize;
use serde_json::Value;
use sqlx::{sqlite::SqlitePoolOptions, Acquire, SqliteConnection};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use std::time::{Duration, Instant};
use uuid::Uuid;

const CONVERSATION: &str = "core:read:conversation";
const ALL_CONVERSATIONS: &str = "core:read:all-conversations";
const ALL_BINDINGS: &str = "core:read:all-bindings";
const ALL_RUNS: &str = "core:read:all-runs";
const ALL_WINDOWS: &str = "core:read:all-windows";
const INPUTS: &str = "core:read:inputs";
const ALL_POSTS: &str = "core:read:all-posts";
const OPERATOR_POSTS: &str = "core:read:operator-posts";
const ALL_ACTIVITY: &str = "core:read:all-activity";
const ALL_TIMERS: &str = "core:read:all-timers";
const GRANT_STATE: &str = "core:read:grant-state";
const EXECUTION: &str = "core:read:execution";
const HELD_INPUTS: &str = "core:read:held-inputs";
const RESULTS: &str = "core:read:accepted-results";
const RESULT_TEXT: &str = "core:read:result-text";
const TIMER: &str = "core:read:timer";
const ALL_POST_PARENTS: &str = "core:read:all-post-parents";
const HANDOFF_STATUS: &str = "core:read:handoff-status";
const ALL_DEADLINE_EXCERPTS: &str = "core:read:all-deadline-excerpts";

// Matches CoreHttp.DISPATCH_VERSION in the gateway. W1-04b supplies the
// attested socket handler and selects a version on both sides.
pub const DISPATCH_VERSION: Option<u32> = Some(1);
pub const TOKEN_HEADER: &str = "x-orkestr-capability-token";
const MAX_AGE_MS: i64 = 30 * 24 * 60 * 60 * 1000;
const BODY_AGE_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// Deliberately neither Debug nor Serialize. The trusted dispatch path must
/// explicitly transfer this to runner credential custody.
pub struct ReadToken(String);

impl ReadToken {
    pub fn expose_to_trusted_gateway(&self) -> &str {
        &self.0
    }
}

fn domains(permissions: &[orkestr_v2_contracts::capability::Permission]) -> Vec<&str> {
    permissions
        .iter()
        .map(|permission| permission.as_str())
        .filter(|permission| {
            matches!(
                *permission,
                CONVERSATION
                    | ALL_CONVERSATIONS
                    | ALL_BINDINGS
                    | ALL_RUNS
                    | ALL_WINDOWS
                    | INPUTS
                    | ALL_POSTS
                    | OPERATOR_POSTS
                    | ALL_ACTIVITY
                    | ALL_TIMERS
                    | GRANT_STATE
                    | EXECUTION
                    | HELD_INPUTS
                    | RESULTS
                    | RESULT_TEXT
                    | TIMER
                    | ALL_POST_PARENTS
                    | HANDOFF_STATUS
                    | ALL_DEADLINE_EXCERPTS
                    | deadline_effect::PERMISSION
                    | publication::PERMISSION
            )
        })
        .collect()
}

pub(super) async fn mint_watcher(
    tx: &mut SqliteConnection,
    receipt: i64,
    permissions: &[orkestr_v2_contracts::capability::Permission],
) -> Result<Option<ReadToken>> {
    let domains = domains(permissions);
    if domains.is_empty() {
        return Ok(None);
    }
    let raw = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    sqlx::query(
        "INSERT INTO capability_watcher_read_tokens(receipt_seq,token_hash,domains) VALUES(?,?,?)",
    )
    .bind(receipt)
    .bind(crate::digest(&raw))
    .bind(json(&domains)?)
    .execute(tx)
    .await
    .map_err(unavailable)?;
    Ok(Some(ReadToken(raw)))
}

pub(super) async fn mint(
    tx: &mut SqliteConnection,
    receipt: i64,
    run: &str,
    operation: &Operation,
) -> Result<Option<ReadToken>> {
    let domains = domains(&operation.permissions);
    if domains.is_empty() {
        return Ok(None);
    }
    let raw = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let saved = sqlx::query(
        "INSERT INTO capability_read_tokens(
             receipt_seq,token_hash,agent_grant_generation,run_id,dispatch_fence,domains)
         SELECT a.seq,?1,g.generation,r.id,r.dispatch_fence,?2
         FROM capability_audit a
         JOIN capability_versions v ON v.seq=a.capability_seq
         JOIN agent_timer_grants g ON g.owner_id=v.owner_id AND g.conversation_id=a.conversation_id
         JOIN production_runs r ON r.id=?3 AND r.owner_id=v.owner_id AND r.conversation_id=a.conversation_id
         WHERE a.seq=?4 AND g.grant_hash IS NOT NULL",
    )
    .bind(crate::digest(&raw))
    .bind(json(&domains)?)
    .bind(run)
    .bind(receipt)
    .execute(tx)
    .await
    .map_err(unavailable)?;
    if saved.rows_affected() != 1 {
        return Err(ResourceError::NotFound);
    }
    Ok(Some(ReadToken(raw)))
}

#[derive(Clone, Copy, Debug)]
pub enum Route {
    Conversations,
    Conversation,
    Bindings,
    RunHealth,
    DeadlineCuts,
    Windows,
    WindowQueue,
    Inputs,
    Posts,
    Activity,
    Message,
    Timers,
    TimerPauses,
    GrantCheck,
    ProviderPolicy,
    Execution,
    HeldInputs,
    AcceptedResults,
    ResultPayload,
    Timer,
    QueueEntry,
    HandoffStatus,
}

impl Route {
    fn permission(self) -> &'static str {
        match self {
            Self::Conversations => ALL_CONVERSATIONS,
            Self::Conversation | Self::ProviderPolicy => CONVERSATION,
            Self::Bindings => ALL_BINDINGS,
            Self::RunHealth | Self::DeadlineCuts => ALL_RUNS,
            Self::Windows | Self::WindowQueue | Self::QueueEntry => ALL_WINDOWS,
            Self::Inputs | Self::Message => INPUTS,
            Self::Posts => ALL_POSTS,
            Self::Activity => ALL_ACTIVITY,
            Self::Timers | Self::TimerPauses => ALL_TIMERS,
            Self::GrantCheck => GRANT_STATE,
            Self::Execution => EXECUTION,
            Self::HeldInputs => HELD_INPUTS,
            Self::AcceptedResults => RESULTS,
            Self::ResultPayload => RESULT_TEXT,
            Self::Timer => TIMER,
            Self::HandoffStatus => HANDOFF_STATUS,
        }
    }

    pub fn needs_conversation(self) -> bool {
        matches!(
            self,
            Self::Conversation
                | Self::Inputs
                | Self::Message
                | Self::GrantCheck
                | Self::ProviderPolicy
                | Self::Execution
                | Self::HeldInputs
                | Self::AcceptedResults
                | Self::ResultPayload
                | Self::HandoffStatus
        )
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    pub after: Option<i64>,
    pub resume: Option<String>,
    pub after_position: Option<i64>,
    pub after_ms: Option<i64>,
    pub limit: Option<i64>,
    pub state: Option<String>,
    pub since_ms: Option<i64>,
    pub human: Option<bool>,
    pub author: Option<String>,
    pub conversation: Option<ConversationId>,
    pub min_days: Option<i64>,
    pub newest: Option<bool>,
    pub include_parent: Option<bool>,
    pub run_id: Option<Uuid>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GrantCheck {
    kind: GrantKind,
    file_sha256: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
enum GrantKind {
    AgentTimer,
    LocalFiles,
}

pub struct ReadRequest {
    pub route: Route,
    pub chat: Option<ConversationId>,
    pub selector: Option<String>,
    pub query: Query,
    pub grant: Option<GrantCheck>,
}

impl ReadRequest {
    fn validate(&self) -> Result<()> {
        let q = &self.query;
        let route = self.route;
        if q.resume.is_some()
            && (!matches!(route, Route::Inputs | Route::AcceptedResults) || q.after.is_some())
        {
            return Err(ResourceError::NotFound);
        }
        let valid = self.chat.is_some() == route.needs_conversation()
            && match (route, self.selector.as_deref()) {
                (Route::Message, Some(key)) => (1..=128).contains(&key.len()),
                (Route::QueueEntry | Route::ResultPayload | Route::Timer, Some(id)) => {
                    Uuid::parse_str(id)
                        .is_ok_and(|value| !value.is_nil() && value.to_string() == id)
                }
                (
                    Route::Message | Route::QueueEntry | Route::ResultPayload | Route::Timer,
                    None,
                )
                | (_, Some(_)) => false,
                (_, None) => true,
            }
            && self.grant.is_some() == matches!(route, Route::GrantCheck)
            && self.chat.as_ref().is_none_or(|id| !id.0.is_nil())
            && q.conversation.as_ref().is_none_or(|id| !id.0.is_nil())
            && self
                .grant
                .as_ref()
                .is_none_or(|check| hex64(&check.file_sha256))
            && q.after.is_none_or(|n| n >= 0)
            && q.after_ms
                .is_none_or(|n| n >= 0 && matches!(route, Route::Posts))
            && (!matches!(route, Route::Posts) || q.after.is_some() == q.after_ms.is_some())
            && q.after_position
                .is_none_or(|n| n >= 0 && matches!(route, Route::WindowQueue) && q.after.is_none())
            && q.limit.is_none_or(|n| (1..=self.max_limit()).contains(&n))
            && q.since_ms.is_none_or(|n| {
                n >= 0
                    && matches!(
                        route,
                        Route::RunHealth | Route::DeadlineCuts | Route::Inputs | Route::Posts
                    )
            })
            && q.human
                .is_none_or(|human| human && matches!(route, Route::Inputs))
            && q.newest.is_none_or(|_| matches!(route, Route::Inputs))
            && q.run_id
                .is_none_or(|id| !id.is_nil() && matches!(route, Route::Execution))
            && q.include_parent.is_none_or(|_| {
                matches!(route, Route::Posts) && q.author.as_deref() == Some("coordinator")
            })
            && q.author.as_deref().is_none_or(|author| {
                matches!(route, Route::Posts)
                    && matches!(author, "agent" | "coordinator" | "operator")
            })
            && q.conversation
                .as_ref()
                .is_none_or(|_| matches!(route, Route::Posts))
            && q.min_days
                .is_none_or(|n| (1..=365).contains(&n) && matches!(route, Route::TimerPauses))
            && q.state.as_deref().is_none_or(|state| match route {
                Route::Bindings => matches!(
                    state,
                    "starting" | "ready" | "busy" | "blocked" | "lost" | "retired"
                ),
                Route::WindowQueue => matches!(state, "queued" | "dispatched" | "withdrawn"),
                Route::Timers => state == "enabled",
                _ => false,
            })
            && (!matches!(
                route,
                Route::Conversation
                    | Route::Message
                    | Route::GrantCheck
                    | Route::Execution
                    | Route::ResultPayload
                    | Route::Timer
                    | Route::QueueEntry
                    | Route::HandoffStatus
            ) || (q.after.is_none() && q.limit.is_none()))
            && (q.newest != Some(true) || q.after != Some(0));
        valid.then_some(()).ok_or(ResourceError::Invalid)
    }

    fn max_limit(&self) -> i64 {
        match self.route {
            Route::Inputs => 8,
            Route::AcceptedResults => 50,
            _ => REGISTRY_PAGE_SIZE as i64,
        }
    }

    fn after(&self) -> i64 {
        self.query
            .after_position
            .or(self.query.after)
            .unwrap_or_default()
    }

    fn limit(&self) -> i64 {
        let requested = self.query.limit.unwrap_or(self.max_limit());
        match self.route {
            // Leave room in the shared SQLite budget for every chat's
            // history, failure classification and backlog counts.
            Route::RunHealth | Route::Activity => requested.min(20),
            // Both the compatible result list and the disposition list can
            // contain 100 bounded request keys per cut.
            Route::DeadlineCuts => requested.min(10),
            _ => requested,
        }
    }

    fn since(&self, now: i64) -> i64 {
        let age = match self.route {
            Route::Inputs | Route::ResultPayload => BODY_AGE_MS,
            _ => MAX_AGE_MS,
        };
        self.query
            .since_ms
            .unwrap_or_default()
            .max(now.saturating_sub(age))
    }
}

fn hex64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|c| matches!(c, b'0'..=b'9' | b'a'..=b'f'))
}

#[derive(FromRow)]
struct Scope {
    owner_id: String,
    conversation_id: String,
    domains: String,
    eligible: bool,
    deadline_watcher_seq: Option<i64>,
}

impl Scope {
    fn deadline_grant(&self) -> Result<Option<i64>> {
        let domains: Vec<String> = parse_json(&self.domains)?;
        Ok(self
            .deadline_watcher_seq
            .filter(|_| domains.iter().any(|entry| entry == ALL_DEADLINE_EXCERPTS)))
    }
}

async fn token_scope(tx: &mut SqliteConnection, token_hash: &str, now: i64) -> Result<Scope> {
    sqlx::query_as(
            "SELECT v.owner_id,a.conversation_id,t.domains,NULL AS deadline_watcher_seq,
             (t.revoked=0 AND a.outcome='running' AND a.deadline_at_ms>?2
              AND v.lifecycle='active' AND v.current_install=1
              AND v.health_ok=1 AND v.health_observed_at_ms<=?2 AND v.health_valid_until_ms>?2
              AND cg.enabled IS 1 AND ag.grant_hash IS NOT NULL AND ag.generation=t.agent_grant_generation
              AND r.state IN ('starting','running') AND r.dispatch_state='delivery_unknown'
              AND r.dispatch_fence=t.dispatch_fence
              AND r.lease_deadline_ms>?2
              AND NOT EXISTS(SELECT 1 FROM restricted_threads WHERE conversation_id=a.conversation_id AND enabled=1)
              AND NOT EXISTS(SELECT 1 FROM whatsapp_chat_provisions
                  WHERE owner_id=v.owner_id AND conversation_id=a.conversation_id AND archived=1)) AS eligible
             FROM capability_read_tokens t JOIN capability_audit a ON a.seq=t.receipt_seq
             JOIN capability_versions v ON v.seq=a.capability_seq
             JOIN production_runs r ON r.id=t.run_id AND r.owner_id=v.owner_id AND r.conversation_id=a.conversation_id
             JOIN conversations c ON c.id=a.conversation_id AND c.owner_id=v.owner_id
             LEFT JOIN capability_chat_grants cg ON cg.capability_seq=v.seq AND cg.conversation_id=a.conversation_id
             LEFT JOIN agent_timer_grants ag ON ag.owner_id=v.owner_id AND ag.conversation_id=a.conversation_id
             WHERE t.token_hash=?1
             UNION ALL
             SELECT d.owner_id,a.conversation_id,t.domains,
               CASE WHEN v.capability_id='platform.deadline-continuation' AND a.operation='watch'
                    THEN v.seq END AS deadline_watcher_seq,
               (t.revoked=0 AND a.outcome='running' AND a.deadline_at_ms>?2
                AND v.lifecycle='active' AND v.current_install=1
                AND v.health_ok=1 AND v.health_observed_at_ms<=?2 AND v.health_valid_until_ms>?2
                AND cg.enabled IS 1 AND ag.grant_hash=d.chat_grant_hash AND ag.generation=d.chat_grant_generation
                AND w.run_id=d.run_id AND w.generation=d.watcher_activation
                AND w.attempt=CAST(d.dispatch_fence AS INTEGER) AND w.deadline_at_ms>?2 AND w.shadow=0
                AND NOT EXISTS(SELECT 1 FROM restricted_threads WHERE conversation_id=a.conversation_id AND enabled=1)
                AND NOT EXISTS(SELECT 1 FROM whatsapp_chat_provisions
                  WHERE owner_id=d.owner_id AND conversation_id=a.conversation_id AND archived=1)) AS eligible
             FROM capability_watcher_read_tokens t JOIN capability_dispatch_bindings d ON d.receipt_seq=t.receipt_seq
             JOIN capability_audit a ON a.seq=d.receipt_seq
             JOIN capability_versions v ON v.seq=a.capability_seq AND v.owner_id=d.owner_id
             JOIN conversations c ON c.id=a.conversation_id AND c.owner_id=d.owner_id
             LEFT JOIN capability_watch_timers w ON w.capability_seq=a.capability_seq AND w.shadow=0
             LEFT JOIN capability_chat_grants cg ON cg.capability_seq=v.seq AND cg.conversation_id=a.conversation_id
             LEFT JOIN agent_timer_grants ag ON ag.owner_id=d.owner_id AND ag.conversation_id=a.conversation_id
             WHERE t.token_hash=?1",
        )
        .bind(token_hash)
        .bind(now)
        .fetch_optional(tx)
        .await
        .map_err(unavailable)?
        .ok_or(ResourceError::NotFound)
}

// Edits and Stop events advance the chat sequence. Retirements can land
// without a new event, so track their append-only version in the same scope.
async fn input_versions(
    tx: &mut SqliteConnection,
    owner: &str,
    chats: &[&str],
) -> Result<Vec<(String, i64, i64)>> {
    if chats.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_as(
        "SELECT c.id,c.sequence,coalesce((
             SELECT rowid FROM owner_input_retirements INDEXED BY capability_read_retirements
             WHERE owner_id=?1 AND conversation_id=c.id ORDER BY rowid DESC LIMIT 1
         ),0)
         FROM (SELECT DISTINCT value FROM json_each(?2)) ids
         CROSS JOIN conversations c ON c.id=ids.value AND c.owner_id=?1
         WHERE NOT EXISTS(SELECT 1 FROM restricted_threads WHERE conversation_id=c.id AND enabled=1)
         ORDER BY c.id",
    )
    .bind(owner)
    .bind(json(&chats)?)
    .fetch_all(tx)
    .await
    .map_err(unavailable)
}

fn input_chats<'a>(
    route: Route,
    invocation_chat: &'a str,
    value: &'a Value,
) -> Result<Vec<&'a str>> {
    match route {
        Route::Inputs => Ok(vec![invocation_chat]),
        Route::DeadlineCuts => value["items"]
            .as_array()
            .ok_or(ResourceError::Unavailable)?
            .iter()
            .map(|item| {
                item["conversation_id"]
                    .as_str()
                    .ok_or(ResourceError::Unavailable)
            })
            .collect(),
        _ => Ok(Vec::new()),
    }
}

async fn deadline_grants(
    tx: &mut SqliteConnection,
    capability: Option<i64>,
    chats: &[&str],
) -> Result<Vec<(String, i64)>> {
    let Some(capability) = capability else {
        return Ok(Vec::new());
    };
    if chats.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_as(
        "SELECT g.conversation_id,coalesce((SELECT max(a.seq) FROM capability_audit a
             WHERE a.capability_seq=g.capability_seq AND a.conversation_id=g.conversation_id
               AND a.event IN ('grant_issued','grant_revoked')),0)
         FROM (SELECT DISTINCT value FROM json_each(?2)) ids
         JOIN capability_chat_grants g ON g.capability_seq=?1 AND g.conversation_id=ids.value
         WHERE g.enabled=1 AND NOT EXISTS(
             SELECT 1 FROM whatsapp_chat_provisions w
             WHERE w.conversation_id=g.conversation_id AND w.archived=1)
         ORDER BY g.conversation_id",
    )
    .bind(capability)
    .bind(json(&chats)?)
    .fetch_all(tx)
    .await
    .map_err(unavailable)
}

#[derive(Default)]
pub(crate) struct ReadRuntime {
    pool: std::sync::OnceLock<sqlx::SqlitePool>,
    // Fixed cardinality, no receipt or request content. Sample at powers of two.
    outcomes: [AtomicU64; 4],
}

impl ReadRuntime {
    fn record(&self, result: &Result<Value>) {
        let (index, outcome) = match result {
            Ok(_) => (0, "allowed"),
            Err(ResourceError::Invalid) => (1, "invalid"),
            Err(ResourceError::Unavailable) => (2, "unavailable"),
            Err(_) => (3, "denied"),
        };
        let count = self.outcomes[index]
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        if count.is_power_of_two() {
            eprintln!("orkestr-v2-server capability_read_count outcome={outcome} count={count}");
        }
    }
}

struct ReadCancellation(Arc<AtomicBool>);

impl Drop for ReadCancellation {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl Store {
    pub async fn capability_read(&self, token: &str, request: &ReadRequest) -> Result<Value> {
        let result = self.capability_read_snapshot(token, request).await;
        self.capability_registry.reads.record(&result);
        result
    }

    pub(crate) fn capability_read_pool(&self) -> &sqlx::SqlitePool {
        self.capability_registry.reads.pool.get_or_init(|| {
            SqlitePoolOptions::new()
                .max_connections(2)
                .acquire_timeout(Duration::from_millis(100))
                .connect_lazy_with(
                    sqlx::sqlite::SqliteConnectOptions::new()
                        .filename(self.pool.connect_options().get_filename())
                        .read_only(true)
                        .busy_timeout(Duration::from_millis(25)),
                )
        })
    }

    async fn capability_read_snapshot(&self, token: &str, request: &ReadRequest) -> Result<Value> {
        if !hex64(token) || self.check_capability_lock_operations().is_err() {
            return Err(ResourceError::NotFound);
        }
        let mut connection = self
            .capability_read_pool()
            .acquire()
            .await
            .map_err(unavailable)?;
        let cancelled = ReadCancellation(Arc::new(AtomicBool::new(false)));
        let signal = cancelled.0.clone();
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut chunks = 3_000;
        connection
            .lock_handle()
            .await
            .map_err(unavailable)?
            .set_progress_handler(1_000, move || {
                chunks = i32::saturating_sub(chunks, 1);
                chunks > 0 && !signal.load(Ordering::Relaxed) && Instant::now() < deadline
            });

        let result = async {
            let hash = crate::digest(token);
            let mut snapshot = connection.begin().await.map_err(unavailable)?;
            let started_at = now_ms();
            let scope = token_scope(&mut snapshot, &hash, started_at).await?;
            let value = read(&mut snapshot, &scope, request, started_at).await?;
            let chats = input_chats(request.route, &scope.conversation_id, &value)?;
            let versions = input_versions(&mut snapshot, &scope.owner_id, &chats).await?;
            let deadline_grant = if matches!(request.route, Route::DeadlineCuts) {
                scope.deadline_grant()?
            } else {
                None
            };
            let grants = deadline_grants(&mut snapshot, deadline_grant, &chats).await?;
            snapshot.commit().await.map_err(unavailable)?;

            // A new read snapshot observes grants, fences and deadlines that
            // changed while the projection was in flight.
            let mut current_snapshot = connection.begin().await.map_err(unavailable)?;
            let current = token_scope(&mut current_snapshot, &hash, now_ms()).await?;
            if !current.eligible
                || current.owner_id != scope.owner_id
                || current.conversation_id != scope.conversation_id
                || current.domains != scope.domains
                || current.deadline_watcher_seq != scope.deadline_watcher_seq
            {
                return Err(ResourceError::NotFound);
            }
            let current_versions =
                input_versions(&mut current_snapshot, &current.owner_id, &chats).await?;
            let current_grants =
                deadline_grants(&mut current_snapshot, deadline_grant, &chats).await?;
            if matches!(request.route, Route::ResultPayload)
                && !projections::payload_still_present(
                    &mut current_snapshot,
                    &current,
                    request,
                    request.since(now_ms()),
                )
                .await?
            {
                return Err(ResourceError::NotFound);
            }
            current_snapshot.commit().await.map_err(unavailable)?;
            if Instant::now() >= deadline
                || current_versions != versions
                || current_grants != grants
            {
                return Err(ResourceError::Unavailable);
            }
            Ok(value)
        }
        .await;
        connection
            .lock_handle()
            .await
            .map_err(unavailable)?
            .remove_progress_handler();
        result
    }
}

async fn read(
    tx: &mut SqliteConnection,
    scope: &Scope,
    request: &ReadRequest,
    now: i64,
) -> Result<Value> {
    let domains: Vec<String> = parse_json(&scope.domains)?;
    let has = |permission: &str| domains.iter().any(|value| value == permission);
    let route = request.route;
    let global_conversation = matches!(route, Route::Conversation) && has(ALL_CONVERSATIONS);
    if !scope.eligible
        || (!has(route.permission()) && !global_conversation)
        || (request.query.include_parent == Some(true) && !has(ALL_POST_PARENTS))
    {
        return Err(ResourceError::NotFound);
    }
    if let Some(chat) = &request.chat {
        if chat.to_string() != scope.conversation_id && !global_conversation {
            return Err(ResourceError::NotFound);
        }
    }
    request.validate()?;
    projections::project(tx, scope, request, now, has(OPERATOR_POSTS), has(INPUTS)).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use orkestr_v2_application::IntakeStore;
    use orkestr_v2_contracts::{ConversationId, ProjectInput};
    use serde_json::json;
    use sqlx::Connection;

    #[tokio::test]
    async fn capability_read_hidden_post_history_has_the_same_bounded_cost_as_missing() {
        let dir = super::super::tests::Scratch::new();
        let store = Store::open(&dir.db()).await.unwrap();
        let invocation = store.setup("post-reader", "fixture-hash").await.unwrap();
        let (owner, _) = store.credentials("post-reader").await.unwrap().unwrap();
        let target = store
            .create_project(
                &owner,
                &ProjectInput {
                    client_request_id: "post-history".into(),
                    name: "Post history".into(),
                },
            )
            .await
            .unwrap()
            .project
            .conversation_id;
        let scope = Scope {
            owner_id: owner.to_string(),
            conversation_id: invocation.to_string(),
            domains: json!([ALL_POSTS, OPERATOR_POSTS]).to_string(),
            eligible: true,
            deadline_watcher_seq: None,
        };
        let mut db = store.pool.acquire().await.unwrap();
        let now = now_ms();
        sqlx::query(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<4096)
             INSERT INTO conversation_posts
                 (id,owner_id,conversation_id,request_key,author,label,text,after_sequence,created_ms)
             SELECT printf('00000000-0000-4000-8000-%012d',i),?1,?2,'request-'||i,
                    'operator','fixture','fixture',0,?3+i%2 FROM n",
        )
        .bind(&scope.owner_id)
        .bind(target.to_string())
        .bind(now)
        .execute(&mut *db)
        .await
        .unwrap();

        let mut request = ReadRequest {
            route: Route::Posts,
            chat: None,
            query: Query {
                conversation: Some(target.clone()),
                limit: Some(1),
                after: Some(0),
                after_ms: Some(now),
                ..Query::default()
            },
            selector: None,
            grant: None,
        };
        let first = read(&mut db, &scope, &request, now).await.unwrap();
        assert_eq!(first["items"][0]["request_key"], "request-2");
        assert_eq!(first["next_after_ms"], now);
        assert!(first["items"][0].get("text").is_none());
        request.query.after = first["next_after"].as_i64();
        let second = read(&mut db, &scope, &request, now).await.unwrap();
        assert_eq!(second["items"][0]["request_key"], "request-4");

        sqlx::query(
            "INSERT INTO restricted_threads
                 (conversation_id,owner_id,enabled,revision,policy_json,session_id,updated_at_ms)
             VALUES(?,?,1,1,'{}','synthetic',0)",
        )
        .bind(target.to_string())
        .bind(&scope.owner_id)
        .execute(&mut *db)
        .await
        .unwrap();

        let missing = ConversationId(Uuid::new_v4());
        for author in [None, Some("operator")] {
            request.query.author = author.map(str::to_owned);
            let mut work = Vec::new();
            for selector in [&missing, &target] {
                request.query.conversation = Some(selector.clone());
                let steps = Arc::new(AtomicU64::new(0));
                let count = steps.clone();
                db.lock_handle()
                    .await
                    .unwrap()
                    .set_progress_handler(1, move || count.fetch_add(1, Ordering::Relaxed) < 100);
                let page = read(&mut db, &scope, &request, now).await;
                db.lock_handle().await.unwrap().remove_progress_handler();
                assert_eq!(
                    page.unwrap(),
                    json!({"items":[],"next_after":null,"next_after_ms":null})
                );
                work.push(steps.load(Ordering::Relaxed));
            }
            // Both paths make the same point lookups. Allow for the SQLite
            // instructions that check matching directory and restriction rows.
            assert!(work[0].abs_diff(work[1]) <= 16, "{work:?}");
        }
    }

    #[tokio::test]
    async fn capability_read_sparse_event_ranges_resume_within_a_fixed_budget() {
        let dir = super::super::tests::Scratch::new();
        let store = Store::open(&dir.db()).await.unwrap();
        let chat = store.setup("sparse-reader", "fixture-hash").await.unwrap();
        let (owner, _) = store.credentials("sparse-reader").await.unwrap().unwrap();
        let scope = Scope {
            owner_id: owner.to_string(),
            conversation_id: chat.to_string(),
            domains: json!([INPUTS, RESULTS]).to_string(),
            eligible: true,
            deadline_watcher_seq: None,
        };
        let mut db = store.pool.acquire().await.unwrap();
        // One recent input at the far end of older timestamps deliberately
        // violates chronological sequence order.
        sqlx::query(
            "WITH RECURSIVE n(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM n WHERE i<=50000)
             INSERT INTO messages(id,owner_id,conversation_id,request_key,payload_digest,text,actor_kind,sequence)
             SELECT printf('10000000-0000-4000-8000-%012d',i),?1,?2,'input-'||i,
                    'fixture','fixture','owner',i FROM n",
        )
        .bind(&scope.owner_id)
        .bind(&scope.conversation_id)
        .execute(&mut *db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO events(id,owner_id,conversation_id,message_id,sequence,occurred_at)
             SELECT printf('20000000-0000-4000-8000-%012d',sequence),owner_id,conversation_id,id,sequence,
                    CASE WHEN sequence=1 THEN '2026-12-17T00:00:00.000Z' ELSE '2000-01-01T00:00:00.000Z' END
             FROM messages WHERE conversation_id=?",
        )
        .bind(&scope.conversation_id)
        .execute(&mut *db)
        .await
        .unwrap();
        sqlx::query(
            "INSERT INTO message_authors VALUES ('10000000-0000-4000-8000-000000000001','owner')",
        )
        .execute(&mut *db)
        .await
        .unwrap();

        let now = 1_797_552_000_000; // 2026-12-18 UTC
        for route in [Route::Inputs, Route::AcceptedResults] {
            let inputs = matches!(route, Route::Inputs);
            let mut request = ReadRequest {
                route,
                chat: Some(chat.clone()),
                query: Query {
                    newest: inputs.then_some(true),
                    ..Query::default()
                },
                selector: None,
                grant: None,
            };
            for page_index in 0..=25 {
                let steps = Arc::new(AtomicU64::new(0));
                let count = steps.clone();
                db.lock_handle()
                    .await
                    .unwrap()
                    .set_progress_handler(100, move || {
                        count.fetch_add(100, Ordering::Relaxed) < 150_000
                    });
                let result = read(&mut db, &scope, &request, now).await;
                db.lock_handle().await.unwrap().remove_progress_handler();
                let result = result.unwrap();
                if page_index < 25 {
                    assert_eq!(result["items"], json!([]));
                    assert_eq!(result["incomplete"], true);
                    assert!(result["next_after"].is_null());
                    let cursor = result["resume_cursor"].as_str().unwrap();
                    if page_index == 0 {
                        if inputs {
                            check_cursor_scope(&mut db, &scope, &mut request, cursor, now).await;
                        } else {
                            request.query.resume = Some(cursor.into());
                            request.route = Route::Inputs;
                            assert_eq!(
                                read(&mut db, &scope, &request, now).await,
                                Err(ResourceError::NotFound)
                            );
                            request.route = Route::AcceptedResults;
                        }
                    }
                    request.query.resume = Some(cursor.into());
                } else {
                    assert_eq!(
                        result["items"].as_array().unwrap().len(),
                        usize::from(inputs)
                    );
                    assert_eq!(result["incomplete"], false);
                    assert!(result["next_after"].is_null() && result["resume_cursor"].is_null());
                }
            }
        }
    }

    async fn check_cursor_scope(
        db: &mut SqliteConnection,
        scope: &Scope,
        request: &mut ReadRequest,
        cursor: &str,
        now: i64,
    ) {
        let mut tampered = cursor.to_owned();
        tampered.replace_range(..1, if cursor.starts_with('0') { "1" } else { "0" });
        for unknown in [
            "20000000-0000-4000-8000-000000048002".into(),
            "20000000-0000-4000-8000-000000000001".into(),
            Uuid::new_v4().to_string(),
            tampered,
        ] {
            request.query.resume = Some(unknown);
            assert_eq!(
                read(db, scope, request, now).await,
                Err(ResourceError::NotFound)
            );
        }
        let upper = cursor.to_ascii_uppercase();
        if upper != cursor {
            request.query.resume = Some(upper);
            assert_eq!(
                read(db, scope, request, now).await,
                Err(ResourceError::NotFound)
            );
        }

        request.query.resume = Some(cursor.into());
        request.query.newest = None;
        assert_eq!(
            read(db, scope, request, now).await,
            Err(ResourceError::NotFound)
        );
        request.query.newest = Some(true);
        request.query.limit = Some(1);
        assert_eq!(
            read(db, scope, request, now).await,
            Err(ResourceError::NotFound)
        );
        request.query.limit = None;
        request.query.since_ms = Some(0);
        assert_eq!(
            read(db, scope, request, now).await,
            Err(ResourceError::NotFound)
        );
        request.query.since_ms = None;

        let mut other = Scope {
            owner_id: Uuid::new_v4().to_string(),
            conversation_id: scope.conversation_id.clone(),
            domains: scope.domains.clone(),
            eligible: true,
            deadline_watcher_seq: None,
        };
        assert_eq!(
            read(db, &other, request, now).await,
            Err(ResourceError::NotFound)
        );
        other.owner_id.clone_from(&scope.owner_id);
        let other_chat = ConversationId(Uuid::new_v4());
        other.conversation_id = other_chat.to_string();
        let original = request.chat.replace(other_chat);
        assert_eq!(
            read(db, &other, request, now).await,
            Err(ResourceError::NotFound)
        );
        request.chat = original;
    }

    #[tokio::test]
    async fn capability_read_versions_follow_only_projected_chats() {
        let mut db = SqliteConnection::connect("sqlite::memory:").await.unwrap();
        sqlx::raw_sql(
            "CREATE TABLE conversations(id TEXT PRIMARY KEY, owner_id TEXT, sequence INTEGER);
             CREATE TABLE restricted_threads(conversation_id TEXT PRIMARY KEY, enabled INTEGER);
             CREATE TABLE owner_input_retirements(owner_id TEXT, conversation_id TEXT);
             CREATE INDEX capability_read_retirements ON owner_input_retirements(owner_id,conversation_id);
             INSERT INTO conversations VALUES
                 ('invocation','reader',1),('cut','reader',2),('off-page','reader',3),('foreign','other',4);",
        )
        .execute(&mut db).await.unwrap();

        let page = json!({"items":[{"conversation_id":"cut"},{"conversation_id":"cut"}]});
        let inputs = input_chats(Route::Inputs, "invocation", &page).unwrap();
        let cuts = input_chats(Route::DeadlineCuts, "invocation", &page).unwrap();
        let input_before = input_versions(&mut db, "reader", &inputs).await.unwrap();
        let cut_before = input_versions(&mut db, "reader", &cuts).await.unwrap();
        assert_eq!(input_before, vec![("invocation".to_owned(), 1, 0)]);
        assert_eq!(cut_before, vec![("cut".to_owned(), 2, 0)]);

        sqlx::query(
            "INSERT INTO owner_input_retirements VALUES ('other','foreign'),('reader','off-page')",
        )
        .execute(&mut db)
        .await
        .unwrap();
        assert_eq!(
            input_versions(&mut db, "reader", &inputs).await.unwrap(),
            input_before
        );
        assert_eq!(
            input_versions(&mut db, "reader", &cuts).await.unwrap(),
            cut_before
        );

        sqlx::query("INSERT INTO owner_input_retirements VALUES ('reader','cut')")
            .execute(&mut db)
            .await
            .unwrap();
        assert_eq!(
            input_versions(&mut db, "reader", &inputs).await.unwrap(),
            input_before
        );
        assert_ne!(
            input_versions(&mut db, "reader", &cuts).await.unwrap(),
            cut_before
        );

        sqlx::raw_sql(
            "INSERT INTO owner_input_retirements VALUES ('reader','invocation');
            INSERT INTO restricted_threads VALUES ('cut',1);",
        )
        .execute(&mut db)
        .await
        .unwrap();
        assert_ne!(
            input_versions(&mut db, "reader", &inputs).await.unwrap(),
            input_before
        );
        assert!(input_versions(&mut db, "reader", &cuts)
            .await
            .unwrap()
            .is_empty());
    }
}
