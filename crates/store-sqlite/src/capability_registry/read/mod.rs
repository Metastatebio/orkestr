//! Receipt-bound projections. Only Core authenticates, scopes and opens the store.
//! Read requests change only their audit trail.
mod projections;

use super::*;
use orkestr_v2_contracts::capability::Operation;
use serde::Deserialize;
use serde_json::Value;
use sqlx::SqliteConnection;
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

pub const TOKEN_HEADER: &str = "x-orkestr-capability-token";
const MAX_AGE_MS: i64 = 30 * 24 * 60 * 60 * 1000;
const INPUT_AGE_MS: i64 = 7 * 24 * 60 * 60 * 1000;

/// Deliberately neither Debug nor Serialize. The trusted dispatch path must
/// explicitly transfer this to runner credential custody.
pub struct ReadToken(String);

impl ReadToken {
    pub fn expose_to_trusted_gateway(&self) -> &str {
        &self.0
    }
}

pub(super) async fn mint(
    tx: &mut SqliteConnection,
    receipt: i64,
    run: &str,
    operation: &Operation,
) -> Result<Option<ReadToken>> {
    let domains: Vec<_> = operation
        .permissions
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
            )
        })
        .collect();
    if domains.is_empty() {
        return Ok(None);
    }
    let raw = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());
    let saved = sqlx::query(
        "INSERT INTO capability_read_tokens(
             receipt_seq,token_hash,agent_grant_generation,run_id,dispatch_fence,lease_generation,domains)
         SELECT a.seq,?1,g.generation,r.id,r.dispatch_fence,r.lease_generation,?2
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
}

impl Route {
    fn audit_name(self) -> &'static str {
        match self {
            Self::Conversations => "conversations",
            Self::Conversation => "conversation",
            Self::Bindings => "bindings",
            Self::RunHealth => "run-health",
            Self::DeadlineCuts => "deadline-cuts",
            Self::Windows => "windows",
            Self::WindowQueue => "window-queue",
            Self::Inputs => "inputs",
            Self::Posts => "posts",
            Self::Activity => "activity",
            Self::Message => "message-by-key",
            Self::Timers => "timers",
            Self::TimerPauses => "timer-pauses",
            Self::GrantCheck => "grant-check",
            Self::ProviderPolicy => "provider-policy",
        }
    }

    fn permission(self) -> &'static str {
        match self {
            Self::Conversations => ALL_CONVERSATIONS,
            Self::Conversation | Self::ProviderPolicy => CONVERSATION,
            Self::Bindings => ALL_BINDINGS,
            Self::RunHealth | Self::DeadlineCuts => ALL_RUNS,
            Self::Windows | Self::WindowQueue => ALL_WINDOWS,
            Self::Inputs | Self::Message => INPUTS,
            Self::Posts => ALL_POSTS,
            Self::Activity => ALL_ACTIVITY,
            Self::Timers | Self::TimerPauses => ALL_TIMERS,
            Self::GrantCheck => GRANT_STATE,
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
        )
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Query {
    pub after: Option<i64>,
    pub after_position: Option<i64>,
    pub limit: Option<i64>,
    pub state: Option<String>,
    pub since_ms: Option<i64>,
    pub human: Option<bool>,
    pub author: Option<String>,
    pub conversation: Option<ConversationId>,
    pub min_days: Option<i64>,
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
    pub message_key: Option<String>,
    pub query: Query,
    pub grant: Option<GrantCheck>,
}

impl ReadRequest {
    fn validate(&self) -> Result<()> {
        let q = &self.query;
        let route = self.route;
        let valid = self.chat.is_some() == route.needs_conversation()
            && self.message_key.is_some() == matches!(route, Route::Message)
            && self.grant.is_some() == matches!(route, Route::GrantCheck)
            && self.chat.as_ref().is_none_or(|id| !id.0.is_nil())
            && q.conversation.as_ref().is_none_or(|id| !id.0.is_nil())
            && self
                .message_key
                .as_ref()
                .is_none_or(|k| (1..=128).contains(&k.len()))
            && self
                .grant
                .as_ref()
                .is_none_or(|check| hex64(&check.file_sha256))
            && q.after.is_none_or(|n| n >= 0)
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
                Route::Conversation | Route::Message | Route::GrantCheck
            ) || (q.after.is_none() && q.limit.is_none()));
        valid.then_some(()).ok_or(ResourceError::Invalid)
    }

    fn max_limit(&self) -> i64 {
        match self.route {
            Route::Inputs => 8,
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
        self.query.limit.unwrap_or(self.max_limit())
    }

    fn since(&self, now: i64) -> i64 {
        let age = match self.route {
            Route::Inputs => INPUT_AGE_MS,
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
    receipt_seq: i64,
    owner_id: String,
    conversation_id: String,
    domains: String,
    eligible: bool,
}

async fn token_scope(tx: &mut SqliteConnection, token_hash: &str, now: i64) -> Result<Scope> {
    sqlx::query_as(
            "SELECT a.seq AS receipt_seq,v.owner_id,a.conversation_id,t.domains,
             (t.revoked=0 AND a.outcome='running' AND a.deadline_at_ms>?2
              AND v.lifecycle='active' AND v.current_install=1
              AND v.health_ok=1 AND v.health_observed_at_ms<=?2 AND v.health_valid_until_ms>?2
              AND cg.enabled IS 1 AND ag.grant_hash IS NOT NULL AND ag.generation=t.agent_grant_generation
              AND r.state IN ('starting','running') AND r.dispatch_state='delivery_unknown'
              AND r.dispatch_fence=t.dispatch_fence AND r.lease_generation=t.lease_generation
              AND r.lease_deadline_ms>?2
              AND NOT EXISTS(SELECT 1 FROM restricted_threads WHERE conversation_id=a.conversation_id AND enabled=1)
              AND NOT EXISTS(SELECT 1 FROM whatsapp_chat_provisions
                  WHERE owner_id=v.owner_id AND conversation_id=a.conversation_id AND archived=1)) AS eligible
             FROM capability_read_tokens t JOIN capability_audit a ON a.seq=t.receipt_seq
             JOIN capability_versions v ON v.seq=a.capability_seq
             JOIN production_runs r ON r.id=t.run_id AND r.owner_id=v.owner_id AND r.conversation_id=a.conversation_id
             LEFT JOIN capability_chat_grants cg ON cg.capability_seq=v.seq AND cg.conversation_id=a.conversation_id
             LEFT JOIN agent_timer_grants ag ON ag.owner_id=v.owner_id AND ag.conversation_id=a.conversation_id
             WHERE t.token_hash=?1",
        )
        .bind(token_hash)
        .bind(now)
        .fetch_optional(tx)
        .await
        .map_err(unavailable)?
        .ok_or(ResourceError::NotFound)
}

impl Store {
    pub async fn capability_read(&self, token: &str, request: &ReadRequest) -> Result<Value> {
        if !hex64(token) || self.check_capability_lock_operations().is_err() {
            return Err(ResourceError::NotFound);
        }
        let token_hash = crate::digest(token);
        let mut snapshot = self.pool.begin().await.map_err(unavailable)?;
        let started_at = now_ms();
        let scope = token_scope(&mut snapshot, &token_hash, started_at).await?;
        let mut result = read(&mut snapshot, &scope, request, started_at).await;
        snapshot.commit().await.map_err(unavailable)?;

        // Keep projection work out of Core's writer lock. Revalidate under
        // the audit lock before returning any result from the read snapshot.
        let mut tx = self.registry_write().await?;
        let now = now_ms();
        let current = token_scope(&mut tx, &token_hash, now).await?;
        if !current.eligible || current.receipt_seq != scope.receipt_seq {
            result = Err(ResourceError::NotFound);
        }
        sqlx::query(
            "INSERT INTO capability_read_audit(receipt_seq,route,outcome,at_ms) VALUES(?,?,?,?)",
        )
        .bind(scope.receipt_seq)
        .bind(request.route.audit_name())
        .bind(match &result {
            Ok(_) => "allowed",
            Err(ResourceError::Invalid) => "invalid",
            Err(ResourceError::Unavailable) => "unavailable",
            Err(_) => "denied",
        })
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?;
        self.commit_registry_write(tx).await?;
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
    if !scope.eligible || (!has(route.permission()) && !global_conversation) {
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
