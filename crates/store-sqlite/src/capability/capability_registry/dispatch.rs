//! Store boundary for the private Root broker. Raw arguments and credentials
//! never enter the receipt. The broker owns systemd admission and stop proof.
use super::{access::TURN_REFUSALS, *};
use crate::production_runtime::agent_grant_turn;
use orkestr_v2_contracts::capability::{OperationName, SchemaPath};
use serde::{Deserialize, Serialize};
use sqlx::SqliteConnection;
use std::collections::BTreeMap;
use uuid::Uuid;

mod alerts;
pub(super) mod recovery;
pub use alerts::DispatchAlert;
pub use recovery::{AbandonEvidence, DispatchAbandon, DispatchSettlement};

pub(super) const OPERATOR_ALERT_PERMISSION: &str = "core:deliver:operator-alert";
pub(super) const OWNER_NOTICE_PERMISSION: &str = "host:deliver:owner-notice";

/// A permission a scheduled watcher may hold: a read, or an effect that reaches only
/// the owner or the operator. The runner mounts only exact pinned files for a watcher.
pub(super) fn watcher_permission(permission: &str) -> bool {
    permission.starts_with("core:read:")
        || permission.starts_with("fs:read:")
        || permission == OPERATOR_ALERT_PERMISSION
        || permission == OWNER_NOTICE_PERMISSION
}

const MAX_DISPATCH_MS: i64 = 25_000;
pub const BROKER_HEADER: &str = "x-orkestr-capability-broker";
pub const SETTLE_TOKEN_HEADER: &str = "x-orkestr-capability-settle-token";
pub const ABANDON_PATH: &str = "/internal/v1/capability-dispatch/abandon";
pub const START_PATH: &str = "/internal/v1/capability-dispatch/start";
pub const SETTLE_PATH: &str = "/internal/v1/capability-dispatch/settle";

impl Store {
    pub async fn dispatch_migration_applied(&self) -> Result<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM _sqlx_migrations WHERE version=139 AND success=1)",
        )
        .fetch_one(&self.pool)
        .await
        .map_err(unavailable)
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DispatchScope {
    pub owner: OwnerId,
    pub conversation: ConversationId,
    pub run: Uuid,
    pub fence: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watcher: Option<Uuid>,
}

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct WatcherBinding {
    pub owner: OwnerId,
    pub conversation: ConversationId,
    pub id: CapabilityId,
    pub version: PackageVersion,
    pub target: Uuid,
    pub operation: OperationName,
}

#[derive(Serialize)]
pub struct WatcherDispatch {
    pub scope: DispatchScope,
    pub deadline_at_ms: i64,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DispatchStart {
    pub scope: DispatchScope,
    pub invocation: Uuid,
    pub id: CapabilityId,
    pub version: PackageVersion,
    pub operation: OperationName,
    pub schema: Option<SchemaPath>,
    pub schema_sha256: Option<EvidenceDigest>,
    pub snapshot_sha256: EvidenceDigest,
    pub argument_sha256: EvidenceDigest,
    pub package: PackageEvidence,
    pub deadline_at_ms: i64,
    pub watcher_target: Option<Uuid>,
    #[serde(default)]
    pub replay_only: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub recovery_sha256: Option<EvidenceDigest>,
}

pub enum DispatchAuthorization {
    Start {
        credentials: Vec<String>,
        core_read: Option<read::ReadToken>,
        settle_token: String,
        operator_alerts: bool,
    },
    Recorded(DispatchReceipt),
    Unrecorded,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DispatchSettle {
    pub scope: DispatchScope,
    pub invocation: Uuid,
    pub outcome: InvocationOutcome,
    pub stop: StopEvidence,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub operator_alerts: Vec<DispatchAlert>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct StopEvidence {
    pub unit: String,
    pub boot_id: Uuid,
    pub admission_closed: bool,
    pub cgroup_empty: bool,
    pub observed_at_ms: i64,
}

#[derive(FromRow)]
struct StoredAdmission {
    request_sha256: String,
    broker_id: String,
    deployment_id: String,
    chat_grant_generation: i64,
    grant_event_seq: i64,
    deadline_at_ms: i64,
    outcome: String,
    alert_status: Option<String>,
    alert_post_ids: Option<String>,
}

type AlertPostIds = BTreeMap<String, Uuid>;

fn decode_alert_post_ids(value: Option<&str>) -> Result<Option<AlertPostIds>> {
    value
        .map(serde_json::from_str)
        .transpose()
        .map_err(unavailable)
}

#[derive(Serialize)]
pub struct DispatchReceipt {
    pub deadline_at_ms: i64,
    pub outcome: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alert_status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub alert_post_ids: Option<AlertPostIds>,
}

/// Constructed by Core's private listener from its Root-managed policy, never
/// from the request body. Only a current policy entry can instantiate this.
pub struct DispatchBroker {
    pub deployment: Uuid,
    pub id: Uuid,
    pub owner: OwnerId,
}

fn settle_digest(value: &str) -> String {
    crate::digest(&format!("orkestr-capability-dispatch-settle-v1:{value}"))
}

fn receipt_token_digest(deployment: &str, value: &str) -> String {
    crate::digest(&format!(
        "orkestr-capability-dispatch-receipt-v1:{deployment}:{value}"
    ))
}

pub fn broker_digest(value: &str) -> String {
    crate::digest(&format!("orkestr-capability-dispatch-broker-v1:{value}"))
}

pub(super) fn grant_digest(value: &str) -> String {
    crate::digest(&format!("orkestr-v2-agent-timer-grant:{value}"))
}

fn outcome(value: InvocationOutcome) -> &'static str {
    match value {
        InvocationOutcome::Succeeded => "succeeded",
        InvocationOutcome::Failed => "failed",
        InvocationOutcome::TimedOut => "timed_out",
        InvocationOutcome::Cancelled => "cancelled",
    }
}

async fn live_turn(
    tx: &mut Transaction<'_, Sqlite>,
    broker: &DispatchBroker,
    grant: &str,
    scope: &DispatchScope,
    now: i64,
) -> Result<(i64, i64)> {
    if scope.owner != broker.owner
        || scope.run.is_nil()
        || scope.fence <= 0
        || scope.watcher.is_some()
    {
        return Err(ResourceError::Unauthorized);
    }
    let (owner, run, _) = agent_grant_turn(tx, grant, &scope.conversation, TURN_REFUSALS).await?;
    if owner != scope.owner || run != scope.run.to_string() {
        return Err(ResourceError::Unauthorized);
    }
    sqlx::query_as(
        "SELECT g.generation,r.lease_deadline_ms
         FROM production_runs r JOIN agent_timer_grants g
           ON g.owner_id=r.owner_id AND g.conversation_id=r.conversation_id
         WHERE r.id=? AND r.owner_id=? AND r.conversation_id=? AND r.dispatch_fence=?
           AND r.lease_deadline_ms>? AND g.grant_hash=?",
    )
    .bind(run)
    .bind(scope.owner.to_string())
    .bind(scope.conversation.to_string())
    .bind(scope.fence)
    .bind(now)
    .bind(grant_digest(grant))
    .fetch_optional(&mut **tx)
    .await
    .map_err(unavailable)?
    .ok_or(ResourceError::Unauthorized)
}

pub(super) async fn capability_grant(
    tx: &mut SqliteConnection,
    seq: i64,
    conversation: &ConversationId,
) -> Result<i64> {
    sqlx::query_scalar(
        "SELECT coalesce((SELECT max(seq) FROM capability_audit WHERE capability_seq=?1
          AND conversation_id=?2 AND event IN ('grant_issued','grant_revoked')),0)
         FROM capability_chat_grants WHERE capability_seq=?1 AND conversation_id=?2 AND enabled=1",
    )
    .bind(seq)
    .bind(conversation.to_string())
    .fetch_optional(tx)
    .await
    .map_err(unavailable)?
    .ok_or(ResourceError::NotFound)
}

impl Store {
    pub async fn dispatch_ready(
        &self,
        broker: &DispatchBroker,
        grant: &str,
        scope: &DispatchScope,
    ) -> Result<()> {
        self.check_capability_lock_operations()?;
        let mut tx = self.pool.begin().await.map_err(unavailable)?;
        live_turn(&mut tx, broker, grant, scope, now_ms()).await?;
        Ok(())
    }

    pub async fn start_capability_dispatch(
        &self,
        broker: &DispatchBroker,
        bearer: &str,
        grant: &str,
        call: &DispatchStart,
        boot_id: Uuid,
    ) -> Result<DispatchAuthorization> {
        if call.id.as_str() == "orkestr.whatsapp-model-switch" {
            return Err(ResourceError::NotFound);
        }
        self.check_capability_lock_operations()?;
        if boot_id.is_nil()
            || call.invocation.is_nil()
            || (call.scope.watcher.is_some() && call.invocation != call.scope.run)
            || call.scope.watcher.is_some() != call.watcher_target.is_some()
        {
            return Err(ResourceError::Invalid);
        }
        let mut tx = self.registry_write().await?;
        let now = now_ms();
        let row = version(&mut tx, &broker.owner, &call.id, &call.version).await?;
        let (generation, lease_deadline) = if let Some(activation) = call.scope.watcher {
            self.watcher_dispatch_fence(&mut tx, broker, grant, call, row.seq, activation)
                .await?
        } else {
            live_turn(&mut tx, broker, grant, &call.scope, now).await?
        };
        let epoch = capability_grant(&mut tx, row.seq, &call.scope.conversation).await?;
        let blocked: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM capability_dispatch_no_receipt WHERE invocation_id=?)",
        )
        .bind(call.invocation.to_string())
        .fetch_one(&mut *tx)
        .await
        .map_err(unavailable)?;
        if blocked {
            return Err(ResourceError::Conflict("capability_dispatch_cancelled"));
        }
        // The deadline and recovery key belong to the first admission attempt.
        // A transport retry binds the same request without renewing either.
        let mut original = call.clone();
        original.replay_only = false;
        original.deadline_at_ms = 0;
        original.recovery_sha256 = None;
        let request_hash = crate::digest(&json(&original)?);
        let receipt: Option<StoredAdmission> = sqlx::query_as(
            "SELECT d.request_sha256,d.broker_id,d.deployment_id,d.chat_grant_generation,
                    d.grant_event_seq,a.deadline_at_ms,a.outcome,
                    json_extract(d.stop_evidence,'$.alert_status') AS alert_status,
                    json_extract(d.stop_evidence,'$.alert_post_ids') AS alert_post_ids
             FROM capability_dispatch_bindings d JOIN capability_audit a ON a.seq=d.receipt_seq
             WHERE a.invocation_id=? AND d.owner_id=? AND a.conversation_id=?",
        )
        .bind(call.invocation.to_string())
        .bind(call.scope.owner.to_string())
        .bind(call.scope.conversation.to_string())
        .fetch_optional(&mut *tx)
        .await
        .map_err(unavailable)?;
        if let Some(receipt) = receipt {
            if receipt.request_sha256 != request_hash
                || receipt.broker_id != broker.id.to_string()
                || receipt.deployment_id != broker.deployment.to_string()
                || receipt.chat_grant_generation != generation
                || receipt.grant_event_seq != epoch
            {
                return Err(ResourceError::Conflict("capability_request_id_conflict"));
            }
            return Ok(DispatchAuthorization::Recorded(DispatchReceipt {
                deadline_at_ms: receipt.deadline_at_ms,
                outcome: receipt.outcome,
                alert_status: receipt.alert_status,
                alert_post_ids: decode_alert_post_ids(receipt.alert_post_ids.as_deref())?,
            }));
        }
        if call.replay_only {
            return Ok(DispatchAuthorization::Unrecorded);
        }
        if call.deadline_at_ms <= now
            || call.deadline_at_ms > (now + MAX_DISPATCH_MS).min(lease_deadline)
        {
            return Err(ResourceError::Conflict("capability_deadline_invalid"));
        }
        let manifest = row.manifest()?;
        let status = row.status(manifest.v1(), now)?;
        if !row.current_install
            || status.lifecycle != CapabilityLifecycle::Active
            || !lifecycle::healthy(status.health)
            || row.package()?.as_ref() != Some(&call.package)
        {
            return Err(ResourceError::NotFound);
        }
        let (permissions, operation) = match &manifest.v1().kind {
            CapabilityKind::HostTool { operations, .. } if call.scope.watcher.is_none() => {
                let operation = operations
                    .iter()
                    .find(|op| {
                        op.name == call.operation && Some(&op.input_schema) == call.schema.as_ref()
                    })
                    .filter(|_| call.schema_sha256.is_some())
                    .ok_or(ResourceError::NotFound)?;
                (&operation.permissions, Some(operation))
            }
            CapabilityKind::Watcher { .. }
                if call.scope.watcher.is_some()
                    && call.schema.is_none()
                    && call.schema_sha256.is_none()
                    && call.argument_sha256.as_str() == crate::digest("{}")
                    && manifest
                        .v1()
                        .permissions
                        .iter()
                        .all(|p| watcher_permission(p.as_str())) =>
            {
                (&manifest.v1().permissions, None)
            }
            _ => return Err(ResourceError::NotFound),
        };
        let credentials = if permissions
            .iter()
            .any(|p| p.as_str() == "credential:read:granted")
        {
            manifest
                .v1()
                .secrets
                .iter()
                .map(|name| name.as_str().to_owned())
                .collect()
        } else {
            Vec::new()
        };

        let recovery_hash = call
            .recovery_sha256
            .as_ref()
            .ok_or(ResourceError::Invalid)?;
        let settle_token = crate::runtime::ledger::secret();
        let receipt: i64 = sqlx::query_scalar(
            "INSERT INTO capability_audit(capability_seq,conversation_id,event,operation,argument_sha256,
                 outcome,at_ms,invocation_id,deadline_at_ms,invocation_package_sha256)
             VALUES(?,?,'invocation',?,?,'running',?,?,?,?) RETURNING seq",
        )
        .bind(row.seq)
        .bind(call.scope.conversation.to_string())
        .bind(call.operation.as_str())
        .bind(call.argument_sha256.as_str())
        .bind(now)
        .bind(call.invocation.to_string())
        .bind(call.deadline_at_ms)
        .bind(crate::digest(&json(&call.package)?))
        .fetch_one(&mut *tx)
        .await
        .map_err(unavailable)?;
        sqlx::query(
            "INSERT INTO capability_dispatch_bindings(receipt_seq,owner_id,deployment_id,broker_id,
                 broker_hash,chat_grant_hash,chat_grant_generation,grant_event_seq,run_id,
                 dispatch_fence,watcher_activation,snapshot_sha256,schema_sha256,request_sha256,
                 boot_id,settle_token_hash,recovery_token_hash)
             VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?,?)",
        )
        .bind(receipt)
        .bind(broker.owner.to_string())
        .bind(broker.deployment.to_string())
        .bind(broker.id.to_string())
        .bind(broker_digest(bearer))
        .bind(grant_digest(grant))
        .bind(generation)
        .bind(epoch)
        .bind(call.scope.run.to_string())
        .bind(call.scope.fence.to_string())
        .bind(call.scope.watcher.map(|watcher| watcher.to_string()))
        .bind(call.snapshot_sha256.as_str())
        .bind(call.schema_sha256.as_ref().map(EvidenceDigest::as_str))
        .bind(request_hash)
        .bind(boot_id.to_string())
        .bind(receipt_token_digest(
            &broker.deployment.to_string(),
            &settle_token,
        ))
        .bind(recovery_hash.as_str())
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?;
        let core_read = if let Some(operation) = operation {
            read::mint(&mut tx, receipt, &call.scope.run.to_string(), operation).await?
        } else {
            read::mint_watcher(&mut tx, receipt, permissions).await?
        };
        let operator_alerts = permissions
            .iter()
            .any(|permission| permission.as_str() == OPERATOR_ALERT_PERMISSION);
        self.commit_registry_write(tx).await?;
        Ok(DispatchAuthorization::Start {
            credentials,
            core_read,
            settle_token,
            operator_alerts,
        })
    }
}
