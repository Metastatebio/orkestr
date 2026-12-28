use super::*;
use crate::operator_alerts::record_core_alert;
use orkestr_v2_contracts::operator_alerts::{AlertEvent, Severity};
use sqlx::Acquire;

const GRACE_MS: i64 = 60_000;
const ALERT_BATCH: i64 = 32;

#[derive(Serialize)]
#[serde(untagged)]
pub enum DispatchSettlement {
    Receipt(DispatchReceipt),
    NoReceipt { state: &'static str },
    Abandoned { state: &'static str },
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DispatchAbandon {
    pub invocation: Uuid,
    pub deployment: Uuid,
    pub expires_at_ms: i64,
    pub evidence: AbandonEvidence,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AbandonEvidence {
    ChangedBoot { boot_id: Uuid },
    Stopped { stop: StopEvidence },
}

#[derive(FromRow)]
pub(super) struct StoredReceipt {
    pub(super) seq: i64,
    pub(super) capability_seq: i64,
    pub(super) owner_id: String,
    deployment_id: String,
    conversation_id: String,
    run_id: String,
    dispatch_fence: String,
    pub(super) watcher_activation: Option<String>,
    pub(super) boot_id: String,
    settle_token_hash: String,
    recovery_token_hash: String,
    overdue_alerted_at_ms: Option<i64>,
    abandoned: bool,
    pub(super) operation: String,
    pub(super) grant_event_seq: i64,
    alert_digest: Option<String>,
    alert_status: Option<String>,
    alert_post_ids: Option<String>,
    at_ms: i64,
    deadline_at_ms: i64,
    outcome: String,
    pub(super) capability_id: String,
}

async fn stored_receipt(
    tx: &mut SqliteConnection,
    invocation: Uuid,
) -> Result<Option<StoredReceipt>> {
    sqlx::query_as(
        "SELECT a.seq,a.capability_seq,d.owner_id,d.deployment_id,a.conversation_id,
                d.run_id,d.dispatch_fence,d.watcher_activation,d.boot_id,d.settle_token_hash,
                d.recovery_token_hash,d.overdue_alerted_at_ms,a.at_ms,a.deadline_at_ms,a.outcome,
                v.capability_id,a.operation,d.grant_event_seq,
                json_type(d.stop_evidence,'$.abandon') IS NOT NULL AS abandoned,
                json_extract(d.stop_evidence,'$.alert_digest') AS alert_digest,
                json_extract(d.stop_evidence,'$.alert_status') AS alert_status,
                json_extract(d.stop_evidence,'$.alert_post_ids') AS alert_post_ids
         FROM capability_audit a JOIN capability_dispatch_bindings d ON d.receipt_seq=a.seq
         JOIN capability_versions v ON v.seq=a.capability_seq WHERE a.invocation_id=?",
    )
    .bind(invocation.to_string())
    .fetch_optional(tx)
    .await
    .map_err(unavailable)
}

impl StopEvidence {
    fn valid(&self, invocation: Uuid) -> bool {
        !self.boot_id.is_nil()
            && self.unit == format!("orkestr-cap-{invocation}.service")
            && self.admission_closed
            && self.cgroup_empty
    }
}

impl Store {
    pub async fn settle_capability_dispatch(
        &self,
        token: &str,
        settlement: &DispatchSettle,
    ) -> Result<DispatchSettlement> {
        let scope = &settlement.scope;
        let invocation = settlement.invocation;
        if invocation.is_nil()
            || scope.run.is_nil()
            || scope.fence <= 0
            || !settlement.stop.valid(invocation)
        {
            return Err(ResourceError::Invalid);
        }
        let mut tx = self.registry_write().await?;
        let token_hash = settle_digest(token);
        let Some(receipt) = stored_receipt(&mut tx, invocation).await? else {
            // This branch is reachable only from the Root listener. A failed
            // credential match for an existing receipt never reaches it.
            if !settlement.operator_alerts.is_empty()
                || settlement.stop.observed_at_ms <= 0
                || settlement.stop.observed_at_ms > now_ms()
            {
                return Err(ResourceError::Invalid);
            }
            let recorded: String = sqlx::query_scalar(
                "INSERT INTO capability_dispatch_no_receipt(invocation_id,recovery_token_hash,at_ms)
                 VALUES(?,?,?) ON CONFLICT(invocation_id) DO UPDATE SET invocation_id=excluded.invocation_id
                 RETURNING recovery_token_hash",
            )
            .bind(invocation.to_string())
            .bind(&token_hash)
            .bind(now_ms())
            .fetch_one(&mut *tx)
            .await
            .map_err(unavailable)?;
            if recorded != token_hash {
                return Err(ResourceError::NotFound);
            }
            self.commit_registry_write(tx).await?;
            return Ok(DispatchSettlement::NoReceipt {
                state: "no_receipt",
            });
        };
        let recovered = receipt.recovery_token_hash == token_hash;
        let receipt_token = receipt_token_digest(&receipt.deployment_id, token);
        if receipt.owner_id != scope.owner.to_string()
            || receipt.conversation_id != scope.conversation.to_string()
            || receipt.run_id != scope.run.to_string()
            || receipt.dispatch_fence != scope.fence.to_string()
            || receipt.watcher_activation != scope.watcher.map(|watcher| watcher.to_string())
            || (receipt.settle_token_hash != receipt_token && !recovered)
        {
            return Err(ResourceError::NotFound);
        }
        if receipt.abandoned && receipt.outcome != outcome(settlement.outcome) {
            return Ok(DispatchSettlement::Abandoned { state: "abandoned" });
        }
        let mut observed = settlement.stop.observed_at_ms;
        if recovered {
            // The broker writes this key before start and replaces it before
            // launching. Admission can commit after the broker closed its gate.
            if !matches!(
                settlement.outcome,
                InvocationOutcome::Cancelled | InvocationOutcome::TimedOut
            ) || observed <= 0
            {
                return Err(ResourceError::Invalid);
            }
            observed = observed.max(receipt.at_ms);
        }
        let effect_digest = if settlement.operator_alerts.is_empty() {
            None
        } else {
            if recovered || settlement.outcome != InvocationOutcome::Succeeded {
                return Err(ResourceError::Invalid);
            }
            Some(alerts::digest_alerts(&settlement.operator_alerts)?)
        };
        if receipt.outcome != "running" {
            if effect_digest != receipt.alert_digest {
                return Err(ResourceError::Conflict(
                    "capability_operator_alert_conflict",
                ));
            }
            if let Some(alert_status) = receipt.alert_status {
                return Ok(DispatchSettlement::Receipt(DispatchReceipt {
                    deadline_at_ms: receipt.deadline_at_ms,
                    outcome: receipt.outcome,
                    alert_status: Some(alert_status),
                    alert_post_ids: decode_alert_post_ids(receipt.alert_post_ids.as_deref())?,
                }));
            }
        }
        if effect_digest.is_some()
            && (observed < receipt.at_ms
                || observed > now_ms()
                || observed > receipt.deadline_at_ms)
        {
            return Err(ResourceError::Invalid);
        }
        let mut outcome = settlement.outcome;
        let mut evidence = serde_json::to_value(&settlement.stop).map_err(unavailable)?;
        let (alert_status, alert_post_ids) = if let Some(digest) = effect_digest {
            let mut effect = tx.begin().await.map_err(unavailable)?;
            let (status, post_ids) =
                match alerts::admit(self, &mut effect, &receipt, settlement, now_ms()).await {
                    Ok(post_ids) => {
                        effect.commit().await.map_err(unavailable)?;
                        ("committed", Some(post_ids))
                    }
                    Err(
                        ResourceError::Invalid
                        | ResourceError::Unauthorized
                        | ResourceError::NotFound
                        | ResourceError::Conflict(_),
                    ) => {
                        effect.rollback().await.map_err(unavailable)?;
                        outcome = InvocationOutcome::Failed;
                        ("refused", None)
                    }
                    Err(error) => return Err(error),
                };
            // Keep the effect identifiers with the digest for authenticated replay.
            evidence["alert_digest"] = digest.into();
            evidence["alert_status"] = status.into();
            if let Some(ids) = &post_ids {
                evidence["alert_post_ids"] = serde_json::to_value(ids).map_err(unavailable)?;
            }
            (Some(status.to_owned()), post_ids)
        } else {
            (None, None)
        };
        let mut saved = self
            .close_dispatch(
                &mut tx,
                &receipt,
                invocation,
                outcome,
                observed,
                json(&evidence)?,
            )
            .await?;
        saved.alert_status = alert_status;
        saved.alert_post_ids = alert_post_ids;
        self.commit_registry_write(tx).await?;
        Ok(DispatchSettlement::Receipt(saved))
    }

    /// The private listener verifies the operator signature, local boot ID
    /// and same-boot unit state before calling this method.
    pub async fn abandon_capability_dispatch(
        &self,
        request: &DispatchAbandon,
        current_boot: Uuid,
        signed_evidence: &serde_json::Value,
    ) -> Result<DispatchReceipt> {
        let mut tx = self.registry_write().await?;
        let receipt = stored_receipt(&mut tx, request.invocation)
            .await?
            .ok_or(ResourceError::NotFound)?;
        let now = now_ms();
        if request.deployment.to_string() != receipt.deployment_id {
            return Err(ResourceError::NotFound);
        }
        if request.expires_at_ms <= now || request.expires_at_ms > now + 300_000 {
            return Err(ResourceError::Invalid);
        }
        if now < receipt.deadline_at_ms + GRACE_MS {
            return Err(ResourceError::Conflict("capability_dispatch_not_overdue"));
        }
        let observed = match &request.evidence {
            AbandonEvidence::ChangedBoot { boot_id }
                if !boot_id.is_nil()
                    && *boot_id == current_boot
                    && boot_id.to_string() != receipt.boot_id =>
            {
                now
            }
            AbandonEvidence::Stopped { stop }
                if stop.valid(request.invocation)
                    && stop.boot_id == current_boot
                    && stop.boot_id.to_string() == receipt.boot_id =>
            {
                stop.observed_at_ms
            }
            _ => return Err(ResourceError::Invalid),
        };
        let saved = self
            .close_dispatch(
                &mut tx,
                &receipt,
                request.invocation,
                InvocationOutcome::TimedOut,
                observed,
                json(signed_evidence)?,
            )
            .await?;
        self.commit_registry_write(tx).await?;
        Ok(saved)
    }

    async fn close_dispatch(
        &self,
        tx: &mut Transaction<'_, Sqlite>,
        receipt: &StoredReceipt,
        invocation: Uuid,
        result: InvocationOutcome,
        observed: i64,
        evidence: String,
    ) -> Result<DispatchReceipt> {
        let deadline_at_ms = receipt.deadline_at_ms;
        if receipt.outcome != "running" {
            return if receipt.outcome == outcome(result) {
                Ok(DispatchReceipt {
                    deadline_at_ms,
                    outcome: receipt.outcome.clone(),
                    alert_status: receipt.alert_status.clone(),
                    alert_post_ids: decode_alert_post_ids(receipt.alert_post_ids.as_deref())?,
                })
            } else {
                Err(ResourceError::Conflict("capability_invocation_settled"))
            };
        }
        let now = now_ms();
        if observed < receipt.at_ms
            || observed > now
            || (result == InvocationOutcome::Succeeded && observed > deadline_at_ms)
        {
            return Err(ResourceError::Invalid);
        }
        sqlx::query("UPDATE capability_dispatch_bindings SET stop_evidence=? WHERE receipt_seq=?")
            .bind(evidence)
            .bind(receipt.seq)
            .execute(&mut **tx)
            .await
            .map_err(unavailable)?;
        let recorded = outcome(result);
        sqlx::query("UPDATE capability_audit SET outcome=?,duration_ms=? WHERE seq=?")
            .bind(recorded)
            .bind(observed - receipt.at_ms)
            .bind(receipt.seq)
            .execute(&mut **tx)
            .await
            .map_err(unavailable)?;
        sqlx::query("UPDATE capability_versions SET last_run_at_ms=max(coalesce(last_run_at_ms,0),?) WHERE seq=?")
            .bind(now).bind(receipt.capability_seq).execute(&mut **tx).await.map_err(unavailable)?;
        if let Some(activation) = &receipt.watcher_activation {
            self.finish_dispatched_watcher(
                tx,
                receipt.capability_seq,
                Uuid::parse_str(activation).map_err(unavailable)?,
                Uuid::parse_str(&receipt.run_id).map_err(unavailable)?,
                result,
                now,
            )
            .await?;
        }
        if receipt.overdue_alerted_at_ms.is_some() {
            dispatch_alert(
                tx,
                &receipt.owner_id,
                &receipt.capability_id,
                &invocation.to_string(),
                &receipt.deployment_id,
                now,
                false,
            )
            .await?;
        }
        Ok(DispatchReceipt {
            deadline_at_ms,
            outcome: recorded.to_owned(),
            alert_status: None,
            alert_post_ids: None,
        })
    }
}

pub(in crate::capability_registry) async fn alert_overdue(
    tx: &mut Transaction<'_, Sqlite>,
    now: i64,
) -> Result<()> {
    let overdue: Vec<(i64, String, String, String, String)> = sqlx::query_as(
        "SELECT a.seq,a.invocation_id,d.owner_id,v.capability_id,d.deployment_id FROM capability_audit a
         JOIN capability_dispatch_bindings d ON d.receipt_seq=a.seq
         JOIN capability_versions v ON v.seq=a.capability_seq
         WHERE a.outcome='running' AND a.deadline_at_ms<=? AND d.overdue_alerted_at_ms IS NULL
         ORDER BY a.deadline_at_ms LIMIT ?",
    )
    .bind(now - GRACE_MS)
    .bind(ALERT_BATCH)
    .fetch_all(&mut **tx)
    .await
    .map_err(unavailable)?;
    for (seq, invocation, owner, capability, deployment) in overdue {
        dispatch_alert(tx, &owner, &capability, &invocation, &deployment, now, true).await?;
        sqlx::query(
            "UPDATE capability_dispatch_bindings SET overdue_alerted_at_ms=? WHERE receipt_seq=?",
        )
        .bind(now)
        .bind(seq)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
    }
    Ok(())
}

async fn dispatch_alert(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    capability: &str,
    invocation: &str,
    deployment: &str,
    now: i64,
    overdue: bool,
) -> Result<()> {
    let event = AlertEvent {
        source: format!("capability:{capability}"),
        name: format!("dispatch_overdue:{invocation}"),
        event_id: if overdue { "overdue" } else { "closed" }.into(),
        severity: if overdue {
            Severity::Warn
        } else {
            Severity::Ok
        },
        action_item: overdue,
        case_id: None,
        title: if overdue {
            "Capability dispatch overdue"
        } else {
            "Capability dispatch closed"
        }
        .into(),
        what: Some(format!(
            "Invocation {invocation} in deployment {deployment}"
        )),
        impact: None,
        action: overdue.then(|| {
            "Recover the broker journal or use Root-signed abandonment with stop evidence.".into()
        }),
        link: None,
        occurred_at: Some(now),
        first_seen: None,
        chat: None,
        name_only: false,
    };
    record_core_alert(tx, owner, &event, now)
        .await
        .map_err(unavailable)?;
    Ok(())
}
