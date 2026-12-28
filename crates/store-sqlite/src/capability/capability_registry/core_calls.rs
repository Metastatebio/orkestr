//! Durable run-less calls from Core observers to the Root capability broker.

use super::*;
use orkestr_v2_contracts::MessageId;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

pub const MAX_RESULT: usize = 4 * 1024 * 1024;
pub(super) const MODEL: &str = "orkestr.whatsapp-model-switch";
pub(super) const LANES: &str = "orkestr.coordinator-lanes";
const CALL_NAMESPACE: Uuid = Uuid::from_u128(0xb22b07d1fa2a4d5fb779ead54f6a8f67);

#[derive(Clone, Copy)]
pub enum CallSource {
    Command,
    ModelRecovery,
}

impl CallSource {
    fn name(self) -> &'static str {
        match self {
            Self::Command => "whatsapp_command",
            Self::ModelRecovery => "whatsapp_model_recovery",
        }
    }
}

pub struct CoreCallRequest<'a> {
    pub owner: &'a OwnerId,
    pub conversation: &'a ConversationId,
    pub binding_id: &'a str,
    pub message: &'a MessageId,
    pub source: CallSource,
    pub capability: &'a str,
    pub operation: &'a str,
    pub arguments: &'a Value,
    pub timeout_seconds: u64,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct FrozenCoreArguments {
    binding_id: String,
    generation: i64,
    arguments: Value,
}

#[derive(FromRow)]
struct StoredCoreCall {
    state: String,
    deadline_at_ms: i64,
    argument_json: String,
    outcome: Option<String>,
    result_json: Option<String>,
}

pub enum CoreCallStatus {
    Pending,
    Unavailable,
    Finished(InvocationOutcome, Option<Value>),
}

#[derive(Serialize)]
pub struct ClaimedCoreCall {
    pub id: Uuid,
    pub owner: OwnerId,
    pub conversation: ConversationId,
    pub capability: String,
    pub operation: String,
    pub arguments: Value,
    pub package: PackageEvidence,
    pub deadline_ms: i64,
    pub claim: Uuid,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CoreCallSettlement {
    pub id: Uuid,
    pub claim: Uuid,
    pub outcome: InvocationOutcome,
    pub result: Option<Value>,
}

fn allowed(request: &CoreCallRequest<'_>) -> bool {
    match (request.capability, request.operation, request.source) {
        (MODEL, "history", _) | (LANES, "read", CallSource::Command) => {
            request
                .arguments
                .as_object()
                .is_some_and(|args| args.is_empty())
                && request.timeout_seconds == if request.capability == LANES { 10 } else { 45 }
        }
        (MODEL, "run", CallSource::ModelRecovery) => request.timeout_seconds == 45,
        (MODEL, "run", CallSource::Command) => matches!(request.timeout_seconds, 45 | 90 | 180),
        _ => false,
    }
}

impl Store {
    pub async fn request_core_call(&self, request: CoreCallRequest<'_>) -> Result<CoreCallStatus> {
        if !allowed(&request) {
            return Err(ResourceError::Invalid);
        }
        let argument = json(request.arguments)?;
        if argument.len() > 65_280 {
            return Err(ResourceError::Invalid);
        }
        if self.check_capability_lock_operations().is_err() {
            return Ok(CoreCallStatus::Unavailable);
        }
        let mut tx = self.registry_write().await?;
        let owner = request.owner.to_string();
        let conversation = request.conversation.to_string();
        let message = request.message.to_string();
        let source: Option<(i64, String, String, String)> = sqlx::query_as(
            "SELECT b.generation,m.text,e.author_label,e.content_sha256 FROM whatsapp_ingress_events e
             JOIN messages m ON m.id=e.message_id
             JOIN whatsapp_ingress_bindings i USING(binding_id)
             JOIN whatsapp_egress_bindings b USING(binding_id)
             JOIN whatsapp_sender_accounts a ON a.account_id=b.account_id
             WHERE (e.binding_id,e.message_id,i.owner_id,i.conversation_id)=(?1,?2,?3,?4)
               AND e.author_role='owner' AND e.kind='message' AND e.state='admitted'
               AND i.state='enabled' AND i.grant_generation=b.generation
               AND (b.owner_id,b.conversation_id,b.account_id,b.chat_id,b.chat_kind)
                   =(i.owner_id,i.conversation_id,i.account_id,i.chat_id,i.chat_kind)
               AND b.enabled=1 AND a.owner_kind='core'
               AND EXISTS(SELECT 1 FROM whatsapp_ingress_aliases s
                          WHERE s.binding_id=e.binding_id AND s.sender_id=e.sender_id AND s.active=1)
               AND (EXISTS(SELECT 1 FROM owner_input_retirements r
                           WHERE r.message_id=e.message_id AND r.reason='whatsapp_command')
                    = (?5='whatsapp_command'))",
        )
        .bind(request.binding_id)
        .bind(&message)
        .bind(&owner)
        .bind(&conversation)
        .bind(request.source.name())
        .fetch_optional(&mut *tx)
        .await
        .map_err(unavailable)?;
        let Some((generation, text, author_label, ingress_digest)) = source else {
            return Ok(CoreCallStatus::Unavailable);
        };
        if matches!(request.source, CallSource::Command)
            && crate::whatsapp_ingress::host_call_kind(&text, &author_label, &ingress_digest)
                != Some(request.capability)
        {
            return Ok(CoreCallStatus::Unavailable);
        }
        let frozen = json(&FrozenCoreArguments {
            binding_id: request.binding_id.to_owned(),
            generation,
            arguments: request.arguments.clone(),
        })?;
        let candidate: Option<VersionRow> = sqlx::query_as(
            "SELECT v.* FROM capability_versions v JOIN capability_chat_grants g ON g.capability_seq=v.seq
             WHERE (v.owner_id,g.conversation_id,v.capability_id)=(?,?,?)
               AND g.enabled=1 AND v.lifecycle='active' AND v.current_install=1",
        )
        .bind(&owner).bind(&conversation).bind(request.capability)
        .fetch_optional(&mut *tx).await.map_err(unavailable)?;
        let Some(version) = candidate else {
            return Ok(CoreCallStatus::Unavailable);
        };
        let manifest = version.manifest()?;
        let CapabilityKind::HostTool { operations, .. } = &manifest.v1().kind else {
            return Ok(CoreCallStatus::Unavailable);
        };
        let now = now_ms();
        let status = version.status(manifest.v1(), now)?;
        if !lifecycle::healthy(status.health)
            || self.live_runner(&version, manifest.v1())?.is_none()
            || !operations
                .iter()
                .any(|op| op.name.as_str() == request.operation)
        {
            return Ok(CoreCallStatus::Unavailable);
        }
        let digest = crate::digest(&argument);
        use sha2::{Digest, Sha256};
        let identity = json(&(
            CALL_NAMESPACE,
            &message,
            request.source.name(),
            request.capability,
            request.operation,
            &digest,
        ))?;
        let hash = Sha256::digest(identity.as_bytes());
        let id = uuid::Builder::from_custom_bytes(hash[..16].try_into().expect("SHA-256 size"))
            .into_uuid()
            .to_string();
        let existing: Option<StoredCoreCall> = sqlx::query_as(
            "SELECT c.state,c.deadline_at_ms,c.argument_json,r.outcome,r.result_json FROM capability_core_calls c
             LEFT JOIN capability_core_call_results r USING(call_id) WHERE c.call_id=?",
        )
        .bind(&id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(unavailable)?;
        if let Some(stored) = existing {
            if stored.argument_json != frozen {
                return Ok(CoreCallStatus::Unavailable);
            }
            return match (stored.state.as_str(), stored.outcome) {
                ("settled", Some(outcome)) => Ok(CoreCallStatus::Finished(
                    parse_text(&outcome)?,
                    stored.result_json.as_deref().map(parse_json).transpose()?,
                )),
                ("requested" | "claimed", _) if now < stored.deadline_at_ms => {
                    Ok(CoreCallStatus::Pending)
                }
                _ => Ok(CoreCallStatus::Finished(InvocationOutcome::TimedOut, None)),
            };
        }
        let deadline = now + request.timeout_seconds as i64 * 1000;
        let package = version.package()?.ok_or(EVIDENCE)?;
        let audit: i64 = sqlx::query_scalar(
            "INSERT INTO capability_audit(capability_seq,conversation_id,event,operation,argument_sha256,
                 outcome,at_ms,invocation_id,deadline_at_ms,invocation_package_sha256)
             VALUES(?,?,'core_call',?,?,'requested',?,?,?,?) RETURNING seq",
        ).bind(version.seq).bind(&conversation).bind(request.operation).bind(&digest).bind(now)
         .bind(&id).bind(deadline).bind(package.package_sha256.as_str())
         .fetch_one(&mut *tx).await.map_err(unavailable)?;
        sqlx::query(
            "INSERT INTO capability_core_calls(call_id,owner_id,conversation_id,capability_seq,
             operation,source_kind,source_message_id,argument_json,argument_sha256,deadline_at_ms,state,audit_seq)
             VALUES(?,?,?,?,?,?,?,?,?,?,'requested',?)",
        ).bind(&id).bind(&owner).bind(&conversation).bind(version.seq).bind(request.operation)
         .bind(request.source.name()).bind(&message).bind(&frozen).bind(&digest)
         .bind(deadline).bind(audit).execute(&mut *tx).await.map_err(unavailable)?;
        self.commit_registry_write(tx).await?;
        Ok(CoreCallStatus::Pending)
    }

    pub async fn model_recovery_plan(
        &self,
        owner: &OwnerId,
        conversation: &ConversationId,
        message: &MessageId,
    ) -> Result<Option<Value>> {
        let plan: Option<String> = sqlx::query_scalar(
            "SELECT json_extract(argument_json,'$.arguments.recovery_plan') FROM capability_core_calls
             WHERE (owner_id,conversation_id,source_message_id)=(?,?,?)
               AND source_kind='whatsapp_model_recovery' AND operation='run'
             ORDER BY audit_seq DESC LIMIT 1",
        )
        .bind(owner.to_string())
        .bind(conversation.to_string())
        .bind(message.to_string())
        .fetch_optional(&self.pool)
        .await
        .map_err(unavailable)?
        .flatten();
        plan.as_deref().map(parse_json).transpose()
    }

    /// The private Root broker claims a request once. A lost claim is never run again.
    pub async fn claim_core_call(&self, owner: &OwnerId) -> Result<Option<ClaimedCoreCall>> {
        self.check_capability_lock_operations()?;
        let mut tx = self.registry_write().await?;
        let now = now_ms();
        let row: Option<(String, String, String, String, String, String, i64)> = sqlx::query_as(
            "SELECT c.call_id,c.conversation_id,v.capability_id,c.operation,c.argument_json,v.package,c.deadline_at_ms
             FROM capability_core_calls c JOIN capability_versions v ON v.seq=c.capability_seq
             JOIN capability_chat_grants g ON (g.capability_seq,g.conversation_id)=(v.seq,c.conversation_id)
             WHERE c.owner_id=? AND c.state='requested' AND c.deadline_at_ms>?
               AND v.owner_id=c.owner_id AND v.lifecycle='active' AND v.current_install=1
               AND v.health_ok=1 AND v.health_valid_until_ms>? AND g.enabled=1
               AND EXISTS(SELECT 1 FROM whatsapp_ingress_events e JOIN whatsapp_ingress_bindings i USING(binding_id)
                          JOIN whatsapp_egress_bindings b USING(binding_id)
                          JOIN whatsapp_sender_accounts a ON a.account_id=b.account_id
                          WHERE e.message_id=c.source_message_id AND i.owner_id=c.owner_id
                            AND i.conversation_id=c.conversation_id AND i.state='enabled'
                            AND (b.binding_id,b.generation)=(json_extract(c.argument_json,'$.binding_id'),
                                json_extract(c.argument_json,'$.generation'))
                            AND b.enabled=1 AND b.generation=i.grant_generation AND a.owner_kind='core'
                            AND (b.owner_id,b.conversation_id,b.account_id,b.chat_id,b.chat_kind)
                               =(i.owner_id,i.conversation_id,i.account_id,i.chat_id,i.chat_kind)
                            AND e.state='admitted' AND e.author_role='owner'
                            AND EXISTS(SELECT 1 FROM whatsapp_ingress_aliases s
                                       WHERE s.binding_id=e.binding_id AND s.sender_id=e.sender_id AND s.active=1)
                            AND v.package IS NOT NULL AND json_extract(v.package,'$.package_sha256')=
                                (SELECT invocation_package_sha256 FROM capability_audit WHERE seq=c.audit_seq))
             ORDER BY c.deadline_at_ms,c.call_id LIMIT 1",
        ).bind(owner.to_string()).bind(now).bind(now)
         .fetch_optional(&mut *tx).await.map_err(unavailable)?;
        let Some((id, conversation, capability, operation, arguments, package, deadline_ms)) = row
        else {
            return Ok(None);
        };
        let claim = Uuid::new_v4();
        let updated = sqlx::query_scalar::<_, i64>(
            "UPDATE capability_core_calls SET state='claimed',claim_token_hash=?,claimed_at_ms=?
             WHERE call_id=? AND state='requested' RETURNING audit_seq",
        )
        .bind(crate::digest(&claim.to_string()))
        .bind(now)
        .bind(&id)
        .fetch_one(&mut *tx)
        .await
        .map_err(unavailable)?;
        sqlx::query("UPDATE capability_audit SET outcome='core_running' WHERE seq=?")
            .bind(updated)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
        let mut arguments = parse_json::<FrozenCoreArguments>(&arguments)?.arguments;
        if let Some(fields) = arguments.as_object_mut() {
            fields.remove("recovery_plan");
        }
        let result = ClaimedCoreCall {
            id: id.parse().map_err(unavailable)?,
            owner: owner.clone(),
            conversation: ConversationId(conversation.parse().map_err(unavailable)?),
            capability,
            operation,
            arguments,
            package: parse_json(&package)?,
            deadline_ms,
            claim,
        };
        self.commit_registry_write(tx).await?;
        Ok(Some(result))
    }

    pub async fn settle_core_call(&self, owner: &OwnerId, input: CoreCallSettlement) -> Result<()> {
        let result = input.result.as_ref().map(json).transpose()?;
        if result
            .as_ref()
            .is_some_and(|value| value.len() > MAX_RESULT)
            || (input.outcome == InvocationOutcome::Succeeded && result.is_none())
        {
            return Err(ResourceError::Invalid);
        }
        let digest = result.as_deref().map(crate::digest);
        let mut tx = self.registry_write().await?;
        let row: Option<(String, i64, i64, i64)> = sqlx::query_as(
            "SELECT state,audit_seq,claimed_at_ms,deadline_at_ms FROM capability_core_calls
             WHERE (call_id,owner_id,claim_token_hash)=(?,?,?) AND state IN ('claimed','settled')",
        )
        .bind(input.id.to_string())
        .bind(owner.to_string())
        .bind(crate::digest(&input.claim.to_string()))
        .fetch_optional(&mut *tx)
        .await
        .map_err(unavailable)?;
        let (state, audit, claimed, deadline) = row.ok_or(ResourceError::Unauthorized)?;
        let outcome = match input.outcome {
            InvocationOutcome::Succeeded => "succeeded",
            InvocationOutcome::Failed => "failed",
            InvocationOutcome::TimedOut => "timed_out",
            InvocationOutcome::Cancelled => "cancelled",
        };
        if state == "settled" {
            let existing: (String, Option<String>) = sqlx::query_as(
                "SELECT outcome,result_sha256 FROM capability_core_call_results WHERE call_id=?",
            )
            .bind(input.id.to_string())
            .fetch_one(&mut *tx)
            .await
            .map_err(unavailable)?;
            return if existing == (outcome.to_owned(), digest) {
                Ok(())
            } else {
                Err(EVIDENCE)
            };
        }
        let now = now_ms();
        if input.outcome == InvocationOutcome::Succeeded && now >= deadline {
            return Err(ResourceError::Conflict("core_call_deadline"));
        }
        sqlx::query("INSERT INTO capability_core_call_results VALUES(?,?,?,?,?)")
            .bind(input.id.to_string())
            .bind(outcome)
            .bind(result)
            .bind(digest)
            .bind(now)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
        sqlx::query("UPDATE capability_core_calls SET state='settled' WHERE call_id=?")
            .bind(input.id.to_string())
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
        sqlx::query("UPDATE capability_audit SET outcome=?,duration_ms=? WHERE seq=?")
            .bind(outcome)
            .bind(now.saturating_sub(claimed))
            .bind(audit)
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?;
        self.commit_registry_write(tx).await
    }
}
