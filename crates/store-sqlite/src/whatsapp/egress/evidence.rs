use super::{sender::current_peer, *};
#[derive(Clone, Copy)]
pub enum DeliveryState {
    Accepted,
    Delivered,
    Read,
    MarkedRead,
}

/// Authenticated, correlated evidence classified by Core at the wire boundary.
pub enum CorrelatedOutcome {
    Receipt {
        id: String,
        state: DeliveryState,
        provider_message_id: Option<String>,
    },
    Failure {
        code: String,
        dispatch: String,
        retryable_pre_invocation: bool,
    },
}

/// Core IDs the leaf stored with the provider ID before it reported the send.
pub struct AckCorrelation {
    pub binding_id: String,
    pub send_id: String,
    pub attempt_id: String,
}

/// Raw provider ACK as emitted on the local authenticated connection.
pub struct ProviderAck {
    pub chat_id: String,
    pub provider_message_id: String,
    pub observed_ms: i64,
    pub ack: i64,
}

struct Evidence<'a> {
    chat: &'a String,
    provider: Option<&'a str>,
    observed: i64,
    kind: &'static str,
    outcome: &'static str,
    json: String,
}

impl Store {
    pub async fn record_whatsapp_outcome(
        &self,
        peer: &SenderPeer,
        route: &SendScope,
        send: &str,
        attempt: &str,
        observed_ms: i64,
        outcome: &CorrelatedOutcome,
    ) -> Result<()> {
        if route.account_id != peer.account_id || observed_ms < 0 {
            return Err(RuntimeStoreError::Fenced);
        }
        let (key, kind, next, provider, json, retryable) = match outcome {
            CorrelatedOutcome::Receipt {
                id,
                state,
                provider_message_id,
            } => {
                let state = match state {
                    DeliveryState::Accepted => "accepted",
                    DeliveryState::Delivered => "delivered",
                    DeliveryState::Read => "read",
                    DeliveryState::MarkedRead => "marked_read",
                };
                if !valid_id(id)
                    || provider_message_id
                        .as_deref()
                        .is_some_and(|id| !valid_id(id))
                    || (state == "marked_read") != provider_message_id.is_none()
                {
                    return Err(RuntimeStoreError::InvalidInput);
                }
                let key = crate::digest(&serde_json::json!([peer.account_id, id]).to_string());
                let json =
                    serde_json::json!({"state": state, "provider_message_id": provider_message_id});
                (
                    format!("receipt:{key}"),
                    "receipt",
                    state,
                    provider_message_id.as_deref(),
                    json.to_string(),
                    false,
                )
            }
            CorrelatedOutcome::Failure {
                code,
                dispatch,
                retryable_pre_invocation,
            } => {
                if code.is_empty()
                    || code.len() > 64
                    || !code.bytes().all(|c| c.is_ascii_lowercase() || c == b'_')
                {
                    return Err(RuntimeStoreError::InvalidInput);
                }
                // V1 carries no qualified provider proof for a post-invocation negative.
                let state = match dispatch.as_str() {
                    "not_attempted" => "not_attempted",
                    "confirmed_not_sent" | "unknown" => "unknown",
                    _ => return Err(RuntimeStoreError::InvalidInput),
                };
                let json = serde_json::json!({"code":code,"dispatch":dispatch}).to_string();
                let key = crate::digest(
                    &serde_json::json!([peer.account_id, attempt, observed_ms, json]).to_string(),
                );
                (
                    format!("failure:{key}"),
                    "failure",
                    state,
                    None,
                    json,
                    state == "not_attempted" && *retryable_pre_invocation,
                )
            }
        };
        let report = Evidence {
            chat: &route.chat_id,
            provider,
            observed: observed_ms,
            kind,
            outcome: next,
            json,
        };
        let mut tx = self.begin_writer().await?;
        current_peer(&mut tx, peer, false).await?;
        let row = attempt_row(&mut tx, attempt).await?;
        if scope(&row) != *route
            || row.get::<&str, _>("send_id") != send
            || row.get::<i64, _>("sender_epoch") != peer.epoch
        {
            return Err(RuntimeStoreError::Fenced);
        }
        let mut outcome = Ok(());
        match record(&mut tx, peer, &key, Some(attempt), &report).await {
            Ok(true) => {
                outcome = apply(&mut tx, &row, next, provider, retryable).await;
                if next == "not_attempted" && outcome.is_ok() {
                    name_refused_file(&mut tx, send).await?;
                }
                if let Some(provider) = provider.filter(|_| outcome.is_ok()) {
                    outcome =
                        join_early_acks(&mut tx, peer, &route.chat_id, provider, attempt).await;
                }
            }
            Ok(false) => {}
            Err(error) => outcome = Err(error),
        }
        finish_evidence(tx, Some(send), outcome).await
    }

    /// Keep early observations and match only an exact account/chat/provider id.
    /// The current peer may reconcile a known ID previously sent by an older epoch.
    pub async fn record_whatsapp_provider_ack(
        &self,
        peer: &SenderPeer,
        ack: &ProviderAck,
    ) -> Result<()> {
        if ack.observed_ms < 0 || !valid_id(&ack.chat_id) || !valid_id(&ack.provider_message_id) {
            return Err(RuntimeStoreError::InvalidInput);
        }
        let next = match ack.ack {
            1 => "accepted",
            2 => "delivered",
            3 | 4 => "read",
            -1 | 0 => "unknown",
            _ => return Err(RuntimeStoreError::InvalidInput),
        };
        let report = Evidence {
            chat: &ack.chat_id,
            provider: Some(&ack.provider_message_id),
            observed: ack.observed_ms,
            kind: "provider_ack",
            outcome: next,
            json: serde_json::json!({"ack":ack.ack}).to_string(),
        };
        let key = crate::digest(
            &serde_json::json!([
                peer.account_id,
                ack.chat_id,
                ack.provider_message_id,
                peer.epoch,
                ack.ack
            ])
            .to_string(),
        );
        let mut tx = self.begin_writer().await?;
        current_peer(&mut tx, peer, false).await?;
        let attempt: Option<String> = sqlx::query_scalar(
            "SELECT attempt_id FROM whatsapp_send_attempts
             WHERE account_id=? AND chat_id=? AND provider_message_id=?",
        )
        .bind(peer.account_id.as_str())
        .bind(ack.chat_id.as_str())
        .bind(ack.provider_message_id.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        let mut send = None;
        let mut outcome = Ok(());
        if record(
            &mut tx,
            peer,
            &format!("ack:{key}"),
            attempt.as_deref(),
            &report,
        )
        .await?
        {
            if let Some(attempt) = attempt.filter(|_| next != "unknown") {
                let row = attempt_row(&mut tx, &attempt).await?;
                send = Some(row.get::<String, _>("send_id"));
                outcome = apply(
                    &mut tx,
                    &row,
                    next,
                    Some(ack.provider_message_id.as_str()),
                    false,
                )
                .await;
            }
        }
        finish_evidence(tx, send.as_deref(), outcome).await
    }
}

impl Store {
    /// A provider ACK carrying the leaf's durable correlation for an attempt
    /// whose result Core lost, possibly under an earlier epoch. Core binds the
    /// provider ID to that exact attempt once and then joins the ACK by provider
    /// ID. A different provider ID, or a positive ACK for an attempt recorded as
    /// not sent, is contradictory evidence and holds the send.
    pub async fn record_whatsapp_correlated_ack(
        &self,
        peer: &SenderPeer,
        correlation: &AckCorrelation,
        ack: &ProviderAck,
    ) -> Result<()> {
        if ![
            correlation.binding_id.as_str(),
            correlation.send_id.as_str(),
            correlation.attempt_id.as_str(),
            ack.chat_id.as_str(),
            ack.provider_message_id.as_str(),
        ]
        .into_iter()
        .all(valid_id)
            || ack.observed_ms < 0
        {
            return Err(RuntimeStoreError::InvalidInput);
        }
        let mut tx = self.begin_writer().await?;
        current_peer(&mut tx, peer, false).await?;
        let row = sqlx::query(
            "SELECT a.provider_message_id,a.state FROM whatsapp_send_attempts a
             JOIN whatsapp_sends s USING(send_id)
             WHERE a.attempt_id=? AND a.send_id=? AND a.account_id=? AND a.chat_id=?
               AND s.binding_id=?",
        )
        .bind(correlation.attempt_id.as_str())
        .bind(correlation.send_id.as_str())
        .bind(peer.account_id.as_str())
        .bind(ack.chat_id.as_str())
        .bind(correlation.binding_id.as_str())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .ok_or(RuntimeStoreError::Fenced)?;
        let bound: Option<String> = row.get("provider_message_id");
        let state: String = row.get("state");
        let consistent = match bound.as_deref() {
            Some(existing) => existing == ack.provider_message_id,
            None if matches!(state.as_str(), "in_flight" | "unknown") => sqlx::query(
                "UPDATE whatsapp_send_attempts SET provider_message_id=?,
                        updated_ms=max(updated_ms,unixepoch()*1000)
                     WHERE attempt_id=? AND provider_message_id IS NULL",
            )
            .bind(ack.provider_message_id.as_str())
            .bind(correlation.attempt_id.as_str())
            .execute(&mut *tx)
            .await
            .map_err(db)
            .map(|_| true)
            .or_else(|error| match error {
                RuntimeStoreError::Conflict => Ok(false),
                other => Err(other),
            })?,
            None => !matches!(ack.ack, 1..=4),
        };
        if !consistent {
            return finish_evidence(
                tx,
                Some(correlation.send_id.as_str()),
                Err(RuntimeStoreError::Conflict),
            )
            .await;
        }
        tx.commit().await.map_err(db)?;
        self.record_whatsapp_provider_ack(peer, ack).await
    }
}

/// Name a file that will not be sent, in the transaction that refuses it, so
/// a crash cannot lose the line. A send that is tried again is not named.
async fn name_refused_file(
    tx: &mut sqlx::Transaction<'static, sqlx::Sqlite>,
    send: &str,
) -> Result<()> {
    let row = sqlx::query(
        "SELECT s.owner_id,s.conversation_id,s.action_json,f.* FROM whatsapp_sends s
         JOIN whatsapp_send_files f USING(send_id) WHERE s.send_id=? AND s.state='refused'",
    )
    .bind(send)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?;
    let Some(row) = row else {
        return Ok(());
    };
    crate::conversation_posts::insert_core_alert_post(
        tx,
        row.get("owner_id"),
        row.get("conversation_id"),
        &format!("{}{send}", super::queue::FILE_NOT_SENT_POST),
        &super::queue::file_not_sent_line(&super::queue::source_file_name(&row)?),
        crate::conversation_resources::now_ms().max(1),
    )
    .await
    .map_err(|_| RuntimeStoreError::Unavailable)?;
    Ok(())
}

// Retain contradictory observations and make their hold durable.
async fn finish_evidence(
    mut tx: sqlx::Transaction<'static, sqlx::Sqlite>,
    send: Option<&str>,
    outcome: Result<()>,
) -> Result<()> {
    match outcome {
        Ok(()) => tx.commit().await.map_err(db),
        Err(RuntimeStoreError::Conflict) => {
            sqlx::query(
                "UPDATE whatsapp_sends SET state='terminal_unknown',evidence_conflict=1,retry_at_ms=NULL,
                    updated_ms=max(updated_ms,unixepoch()*1000)
                 WHERE send_id=? AND evidence_conflict=0
                   AND state IN ('queued','in_flight','retry_wait','refused','terminal_unknown')",
            )
            .bind(send)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
            tx.commit().await.map_err(db)?;
            outcome
        }
        Err(_) => outcome,
    }
}

async fn attempt_row(tx: &mut SqliteConnection, attempt: &str) -> Result<SqliteRow> {
    sqlx::query(
        "SELECT a.*,s.binding_id,s.chat_kind,s.evidence_conflict,
                json_extract(s.action_json,'$.type') AS action_type
         FROM whatsapp_send_attempts a JOIN whatsapp_sends s USING(send_id) WHERE a.attempt_id=?",
    )
    .bind(attempt)
    .fetch_optional(tx)
    .await
    .map_err(db)?
    .ok_or(RuntimeStoreError::Fenced)
}

async fn record(
    tx: &mut SqliteConnection,
    peer: &SenderPeer,
    key: &str,
    attempt: Option<&str>,
    report: &Evidence<'_>,
) -> Result<bool> {
    let provider = report.provider;
    let account = peer.account_id.as_str();
    let chat = report.chat.as_str();
    let inserted = sqlx::query(
        "INSERT INTO whatsapp_send_evidence(evidence_id,account_id,chat_id,observed_epoch,
          provider_message_id,attempt_id,kind,outcome,observation_json,observed_ms,received_ms)
         VALUES(?,?,?,?,?,?,?,?,?,?,unixepoch()*1000) ON CONFLICT(evidence_id) DO NOTHING",
    )
    .bind(key)
    .bind(account)
    .bind(chat)
    .bind(peer.epoch)
    .bind(provider)
    .bind(attempt)
    .bind(report.kind)
    .bind(report.outcome)
    .bind(&report.json)
    .bind(report.observed)
    .execute(&mut *tx)
    .await
    .map_err(db)?
    .rows_affected();
    if inserted == 1 {
        return Ok(true);
    }
    let same: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM whatsapp_send_evidence WHERE evidence_id=? AND account_id=?
         AND chat_id=? AND observed_epoch=? AND provider_message_id IS ? AND attempt_id IS ?
         AND kind=? AND outcome=? AND observation_json=?)",
    )
    .bind(key)
    .bind(account)
    .bind(chat)
    .bind(peer.epoch)
    .bind(provider)
    .bind(attempt)
    .bind(report.kind)
    .bind(report.outcome)
    .bind(&report.json)
    .fetch_one(tx)
    .await
    .map_err(db)?;
    if same {
        Ok(false)
    } else {
        Err(RuntimeStoreError::Conflict)
    }
}

async fn join_early_acks(
    tx: &mut SqliteConnection,
    peer: &SenderPeer,
    chat: &str,
    provider: &str,
    attempt: &str,
) -> Result<()> {
    let outcomes: Vec<String> = sqlx::query_scalar(
        "UPDATE whatsapp_send_evidence SET attempt_id=?
         WHERE account_id=? AND chat_id=? AND provider_message_id=? AND attempt_id IS NULL
         RETURNING outcome",
    )
    .bind(attempt)
    .bind(peer.account_id.as_str())
    .bind(chat)
    .bind(provider)
    .fetch_all(&mut *tx)
    .await
    .map_err(db)?;
    if let Some(next) = outcomes
        .iter()
        .filter(|o| rank(o) > 0)
        .max_by_key(|o| rank(o))
    {
        let row = attempt_row(tx, attempt).await?;
        apply(tx, &row, next, Some(provider), false).await?;
    }
    Ok(())
}

fn rank(state: &str) -> u8 {
    match state {
        "accepted" | "marked_read" => 1,
        "delivered" => 2,
        "read" => 3,
        _ => 0,
    }
}

async fn apply(
    tx: &mut SqliteConnection,
    row: &SqliteRow,
    next: &str,
    provider: Option<&str>,
    retryable: bool,
) -> Result<()> {
    let old: &str = row.get("state");
    let known: Option<&str> = row.get("provider_message_id");
    if (known.is_some() && provider.is_some() && known != provider)
        || (rank(next) > 0
            && ((next == "marked_read") != (row.get::<&str, _>("action_type") == "mark_read")))
        || (next == "not_attempted" && (old == "unknown" || rank(old) > 0))
        || (matches!(old, "not_attempted" | "confirmed_not_sent") && rank(next) > 0)
    {
        return Err(RuntimeStoreError::Conflict);
    }
    if row.get::<bool, _>("evidence_conflict")
        || (rank(old) > 0 && rank(next) <= rank(old))
        || (old != "in_flight" && next == "unknown")
        || (old == next)
    {
        return Ok(());
    }
    if next == "not_attempted" {
        let has_ack: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM whatsapp_send_evidence
             WHERE kind='provider_ack' AND attempt_id=?)",
        )
        .bind(row.get::<&str, _>("attempt_id"))
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if has_ack {
            return Err(RuntimeStoreError::Conflict);
        }
    }
    let number: i64 = row.get("attempt_number");
    // Nothing waits for a link that is off, e.g. of an archived chat.
    let retryable = retryable
        && sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM whatsapp_sends s JOIN whatsapp_ingress_bindings i USING(binding_id)
             WHERE s.send_id=? AND i.state='enabled')",
        )
        .bind(row.get::<&str, _>("send_id"))
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
    let send_state = match next {
        "unknown" => "terminal_unknown",
        "not_attempted" if retryable && number < 3 => "retry_wait",
        "not_attempted" => "refused",
        _ => next,
    };
    sqlx::query(
        "UPDATE whatsapp_send_attempts SET state=?,provider_message_id=coalesce(provider_message_id,?),
         updated_ms=max(updated_ms,unixepoch()*1000) WHERE attempt_id=?",
    )
    .bind(next).bind(provider).bind(row.get::<&str, _>("attempt_id"))
    .execute(&mut *tx).await.map_err(db)?;
    sqlx::query(
        "UPDATE whatsapp_sends SET state=?,updated_ms=max(updated_ms,unixepoch()*1000),
         retry_at_ms=CASE WHEN ?='retry_wait' THEN unixepoch()*1000 + ?*1000 END WHERE send_id=?",
    )
    .bind(send_state)
    .bind(send_state)
    .bind(number)
    .bind(row.get::<&str, _>("send_id"))
    .execute(tx)
    .await
    .map_err(db)?;
    Ok(())
}
