use super::*;
use crate::{
    conversation_resources::owned,
    production_runtime::{agent_grant_turn, unavailable_conversation},
};
#[cfg(test)]
use orkestr_v2_contracts::capability::{Operation, OperationName};
#[cfg(test)]
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[cfg(test)]
const MAX_INVOCATION_TIMEOUT_MS: i64 = 5 * 60 * 1000;
const DENIED: ResourceError = ResourceError::NotFound;
pub(super) const TURN_REFUSALS: (&str, &str) =
    ("capability_chat_unavailable", "capability_no_running_turn");

pub enum RegistryViewer<'a> {
    OwnerBrowser(&'a str),
    RunningAgent(&'a str),
}

/// Historical registry fixture input. Production uses the broker binding.
#[cfg(test)]
pub struct CapabilityCall<'a> {
    /// Stable caller-generated ID, retained before asking Core to dispatch.
    pub request_id: Uuid,
    /// The trusted runner must fence the work and all its effects by this budget.
    pub timeout_ms: i64,
    pub id: &'a CapabilityId,
    pub version: &'a PackageVersion,
    pub operation: &'a OperationName,
    pub installed_package: &'a PackageEvidence,
    pub arguments: &'a [u8],
}

#[cfg(test)]
pub struct AuthorizedInvocation {
    pub id: Uuid,
    pub deadline_at_ms: i64,
    pub operation: Operation,
    pub package: PackageEvidence,
    pub core_read: Option<read::ReadToken>,
}

#[cfg(test)]
pub enum InvocationAuthorization {
    Start(AuthorizedInvocation),
    /// Core already recorded this request. A replay has no dispatch authority.
    Recorded(InvocationReceipt),
}

#[cfg(test)]
#[derive(FromRow)]
pub struct InvocationReceipt {
    capability_seq: i64,
    conversation_id: String,
    operation: String,
    argument_sha256: String,
    invocation_package_sha256: String,
    at_ms: i64,
    pub deadline_at_ms: i64,
    pub outcome: String,
}

impl Store {
    pub async fn change_capability_grant(
        &self,
        credential: &str,
        id: &CapabilityId,
        revision: &PackageVersion,
        conversation: &ConversationId,
        change: CapabilityGrantChange,
    ) -> Result<CapabilityGrantStatus> {
        let (mut tx, owner) = self.registry_owner(credential, true).await?;
        owned(&mut tx, &owner, conversation).await?;
        let row = version(&mut tx, &owner, id, revision).await?;
        let conversation_id = conversation.to_string();
        let updated = if change.enabled {
            let manifest = row.manifest()?;
            let eligible_chat = chat_ref(conversation);
            let declared = &manifest.v1().grants.chats;
            let whatsapp_owner_scope = matches!(
                id.as_str(),
                "orkestr.whatsapp-model-switch" | "orkestr.coordinator-lanes"
            ) && declared
                .iter()
                .any(|chat| chat.as_str() == "chat:whatsapp-owner")
                && sqlx::query_scalar::<_, bool>(
                    "SELECT EXISTS(SELECT 1 FROM whatsapp_ingress_bindings
                        WHERE owner_id=? AND conversation_id=? AND state='enabled')",
                )
                .bind(owner.to_string())
                .bind(&conversation_id)
                .fetch_one(&mut *tx)
                .await
                .map_err(unavailable)?;
            if !row.current_install
                || row.lifecycle()? == CapabilityLifecycle::Retired
                || !(whatsapp_owner_scope
                    || declared.iter().any(|chat| chat.as_str() == eligible_chat))
                || unavailable_conversation(&mut tx, &owner, &conversation_id).await?
            {
                return Err(ResourceError::Conflict("capability_grant_scope"));
            }
            sqlx::query(
                "INSERT INTO capability_chat_grants(capability_seq,conversation_id,enabled) VALUES(?,?,1)
                 ON CONFLICT(capability_seq,conversation_id) DO UPDATE SET enabled=1 WHERE enabled=0",
            )
            .bind(row.seq).bind(&conversation_id).execute(&mut *tx).await
        } else {
            sqlx::query("UPDATE capability_chat_grants SET enabled=0 WHERE capability_seq=? AND conversation_id=? AND enabled=1")
                .bind(row.seq).bind(&conversation_id).execute(&mut *tx).await
        };
        if updated.map_err(unavailable)?.rows_affected() != 0 {
            event(
                &mut tx,
                row.seq,
                Some(conversation),
                if change.enabled {
                    "grant_issued"
                } else {
                    "grant_revoked"
                },
            )
            .await?;
        }
        self.commit_registry_write(tx).await?;
        Ok(CapabilityGrantStatus {
            conversation: conversation.clone(),
            enabled: change.enabled,
        })
    }

    pub async fn chat_capabilities(
        &self,
        viewer: RegistryViewer<'_>,
        conversation: &ConversationId,
        after: i64,
    ) -> Result<ChatCapabilityPage> {
        if after < 0 {
            return Err(ResourceError::Invalid);
        }
        let (mut tx, owner) = match viewer {
            RegistryViewer::OwnerBrowser(credential) => {
                let (mut tx, owner) = self.registry_owner(credential, false).await?;
                owned(&mut tx, &owner, conversation).await?;
                if unavailable_conversation(&mut tx, &owner, &conversation.to_string()).await? {
                    return Err(DENIED);
                }
                (tx, owner)
            }
            RegistryViewer::RunningAgent(grant) => {
                let mut tx = self.pool.begin().await.map_err(unavailable)?;
                let (owner, _, _) =
                    agent_grant_turn(&mut tx, grant, conversation, TURN_REFUSALS).await?;
                (tx, owner)
            }
        };
        let now = now_ms();
        let for_agent = matches!(viewer, RegistryViewer::RunningAgent(_));
        let mut rows: Vec<VersionRow> = sqlx::query_as(
            "SELECT v.* FROM capability_chat_grants g JOIN capability_versions v ON v.seq=g.capability_seq
             WHERE g.conversation_id=? AND g.enabled=1 AND v.owner_id=? AND v.current_install=1
               AND v.lifecycle<>'retired' AND v.seq>?
               AND (NOT ? OR (v.lifecycle='active' AND
                 (json_extract(v.manifest,'$.kind')='skill'
                  OR (v.health_ok=1 AND v.health_observed_at_ms<=? AND v.health_valid_until_ms>?))))
             ORDER BY v.seq LIMIT ?",
        )
        .bind(conversation.to_string()).bind(owner.to_string()).bind(after)
        .bind(for_agent).bind(now).bind(now).bind(REGISTRY_PAGE_SIZE as i64 + 1)
        .fetch_all(&mut *tx).await.map_err(unavailable)?;
        tx.commit().await.map_err(unavailable)?;
        let next_after = page_cursor(&mut rows);
        let capabilities = rows
            .iter()
            .map(|row| row.status(row.manifest()?.v1(), now))
            .collect::<Result<_>>()?;
        Ok(ChatCapabilityPage {
            capabilities,
            next_after,
        })
    }

    /// Check all gates and append the start receipt in one transaction at
    /// dispatch time. A revoke/disable committed before this check takes
    /// effect immediately. In-flight work must settle before finalization.
    #[cfg(test)]
    pub async fn authorize_capability_call(
        &self,
        grant: &str,
        conversation: &ConversationId,
        call: CapabilityCall<'_>,
    ) -> Result<InvocationAuthorization> {
        self.check_capability_lock_operations()?;
        if call.arguments.len() > REGISTRY_BODY_MAX
            || call.request_id.is_nil()
            || !(1..=MAX_INVOCATION_TIMEOUT_MS).contains(&call.timeout_ms)
        {
            return Err(ResourceError::Invalid);
        }
        let mut tx = self.registry_write().await?;
        let (owner, run_id, _) =
            agent_grant_turn(&mut tx, grant, conversation, TURN_REFUSALS).await?;
        let row = version(&mut tx, &owner, call.id, call.version).await?;
        let hash = format!("{:x}", Sha256::digest(call.arguments));
        let package_hash = crate::digest(&json(call.installed_package)?);
        let receipt: Option<InvocationReceipt> = sqlx::query_as(
            "SELECT capability_seq,conversation_id,operation,argument_sha256,invocation_package_sha256,
                    at_ms,deadline_at_ms,outcome FROM capability_audit WHERE invocation_id=?",
        )
        .bind(call.request_id.to_string())
        .fetch_optional(&mut *tx).await.map_err(unavailable)?;
        if let Some(receipt) = receipt {
            if receipt.capability_seq != row.seq
                || receipt.conversation_id != conversation.to_string()
                || receipt.operation != call.operation.as_str()
                || receipt.argument_sha256 != hash
                || receipt.invocation_package_sha256 != package_hash
                || receipt.deadline_at_ms - receipt.at_ms != call.timeout_ms
            {
                return Err(ResourceError::Conflict("capability_request_id_conflict"));
            }
            return if receipt.outcome == "denied" {
                Err(DENIED)
            } else {
                Ok(InvocationAuthorization::Recorded(receipt))
            };
        }
        let granted: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM capability_chat_grants WHERE capability_seq=? AND conversation_id=? AND enabled=1)",
        )
        .bind(row.seq).bind(conversation.to_string()).fetch_one(&mut *tx).await.map_err(unavailable)?;
        let manifest = row.manifest()?;
        let now = now_ms();
        let status = row.status(manifest.v1(), now)?;
        let operation = match &manifest.v1().kind {
            CapabilityKind::HostTool { operations, .. } => {
                operations.iter().find(|op| &op.name == call.operation)
            }
            _ => None,
        };
        let eligible = granted
            && row.current_install
            && status.lifecycle == CapabilityLifecycle::Active
            && lifecycle::healthy(status.health)
            && row.package()?.as_ref() == Some(call.installed_package);
        let allowed = operation.filter(|_| eligible);
        let deadline = now + call.timeout_ms;
        let receipt_seq: i64 = sqlx::query_scalar(
            "INSERT INTO capability_audit(capability_seq,conversation_id,event,operation,argument_sha256,outcome,
             at_ms,invocation_id,duration_ms,deadline_at_ms,invocation_package_sha256)
             VALUES(?,?,'invocation',?,?,?,?,?,?,?,?) RETURNING seq",
        )
        .bind(row.seq).bind(conversation.to_string()).bind(call.operation.as_str())
        .bind(hash).bind(if allowed.is_some() { "running" } else { "denied" })
        .bind(now).bind(call.request_id.to_string())
        .bind(allowed.is_none().then_some(0_i64))
        .bind(deadline).bind(package_hash)
        .fetch_one(&mut *tx).await.map_err(unavailable)?;
        let core_read = match allowed {
            Some(operation) => read::mint(&mut tx, receipt_seq, &run_id, operation).await?,
            None => None,
        };
        self.commit_registry_write(tx).await?;
        let operation = allowed.ok_or(DENIED)?;
        Ok(InvocationAuthorization::Start(AuthorizedInvocation {
            id: call.request_id,
            deadline_at_ms: deadline,
            operation: operation.clone(),
            package: call.installed_package.clone(),
            core_read,
        }))
    }

    /// Reconcile legacy registry-only receipts. The legacy gateway had no
    /// start route. A dispatch binding always requires broker stop evidence.
    pub async fn reconcile_expired_capability_calls(&self) -> Result<u64> {
        let mut tx = self.registry_write().await?;
        let now = now_ms();
        let expired = sqlx::query(
            "UPDATE capability_audit SET outcome='timed_out',duration_ms=deadline_at_ms-at_ms
             WHERE outcome='running' AND deadline_at_ms<=? AND NOT EXISTS (
                 SELECT 1 FROM capability_dispatch_bindings d WHERE d.receipt_seq=capability_audit.seq)",
        )
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(unavailable)?
        .rows_affected();
        super::dispatch::recovery::alert_overdue(&mut tx, now).await?;
        self.commit_registry_write(tx).await?;
        Ok(expired)
    }

    /// Complete a Core-issued receipt. Trusted callers settle cancelled work
    /// only once the runner is known to have stopped. Replays are idempotent.
    #[cfg(test)]
    pub async fn finish_capability_call(&self, id: Uuid, result: InvocationOutcome) -> Result<()> {
        let result = match result {
            InvocationOutcome::Succeeded => "succeeded",
            InvocationOutcome::Failed => "failed",
            InvocationOutcome::TimedOut => "timed_out",
            InvocationOutcome::Cancelled => "cancelled",
        };
        let mut tx = self.registry_write().await?;
        let now = now_ms();
        let id = id.to_string();
        let updated: Option<i64> = sqlx::query_scalar(
            "UPDATE capability_audit SET outcome=?,duration_ms=max(0,?-at_ms)
             WHERE invocation_id=? AND outcome='running' AND deadline_at_ms>? AND NOT EXISTS (
                 SELECT 1 FROM capability_dispatch_bindings d WHERE d.receipt_seq=capability_audit.seq) RETURNING capability_seq",
        )
        .bind(result)
        .bind(now)
        .bind(&id)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await
        .map_err(unavailable)?;
        if let Some(seq) = updated {
            sqlx::query("UPDATE capability_versions SET last_run_at_ms=max(coalesce(last_run_at_ms,0),?) WHERE seq=?")
                .bind(now).bind(seq).execute(&mut *tx).await.map_err(unavailable)?;
        } else {
            let recorded: Option<String> =
                sqlx::query_scalar("SELECT outcome FROM capability_audit WHERE invocation_id=?")
                    .bind(id)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(unavailable)?;
            match recorded.as_deref() {
                Some(outcome) if outcome == result => (),
                Some(_) => return Err(ResourceError::Conflict("capability_invocation_settled")),
                None => return Err(ResourceError::NotFound),
            }
        }
        self.commit_registry_write(tx).await?;
        Ok(())
    }

    pub async fn capability_audit(
        &self,
        credential: &str,
        id: &CapabilityId,
        revision: &PackageVersion,
        after: i64,
    ) -> Result<Vec<CapabilityAuditRecord>> {
        if after < 0 {
            return Err(ResourceError::Invalid);
        }
        let (mut tx, owner) = self.registry_owner(credential, false).await?;
        let row = version(&mut tx, &owner, id, revision).await?;
        let rows: Vec<AuditRow> = sqlx::query_as(
            "SELECT seq,at_ms,conversation_id,event,operation,argument_sha256,outcome,duration_ms,invocation_id
             FROM capability_audit WHERE capability_seq=? AND seq>? ORDER BY seq LIMIT ?",
        )
        .bind(row.seq).bind(after).bind(REGISTRY_PAGE_SIZE as i64)
        .fetch_all(&mut *tx).await.map_err(unavailable)?;
        tx.commit().await.map_err(unavailable)?;
        rows.into_iter().map(AuditRow::record).collect()
    }
}

#[derive(FromRow)]
struct AuditRow {
    seq: i64,
    at_ms: i64,
    conversation_id: Option<String>,
    event: String,
    operation: Option<String>,
    argument_sha256: Option<String>,
    outcome: String,
    duration_ms: Option<i64>,
    invocation_id: Option<String>,
}
impl AuditRow {
    fn record(self) -> Result<CapabilityAuditRecord> {
        Ok(CapabilityAuditRecord {
            sequence: self.seq,
            at_ms: self.at_ms,
            conversation: self
                .conversation_id
                .as_deref()
                .map(Uuid::parse_str)
                .transpose()
                .map_err(unavailable)?
                .map(ConversationId),
            event: self.event,
            operation: self.operation.as_deref().map(parse_text).transpose()?,
            argument_sha256: self
                .argument_sha256
                .map(TryInto::try_into)
                .transpose()
                .map_err(unavailable)?,
            result: self.outcome,
            duration_ms: self.duration_ms,
            invocation: self
                .invocation_id
                .as_deref()
                .map(Uuid::parse_str)
                .transpose()
                .map_err(unavailable)?,
        })
    }
}
