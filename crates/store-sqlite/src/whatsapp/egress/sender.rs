use super::*;

/// When, in Unix milliseconds, the unconfirmed send `alias` stops holding the
/// later sends of its chat. It is never dispatched again; the hold only gives
/// its provider ACK time to arrive. A text holds for a minute after its last
/// update. A file may still be uploading in WhatsApp Web, whatever happened to
/// the leaf: it holds for three minutes from the moment it was handed over.
fn hold_ends_ms(alias: &str) -> String {
    format!(
        "(CASE WHEN EXISTS(SELECT 1 FROM whatsapp_send_files f WHERE f.send_id={alias}.send_id)
           THEN COALESCE((SELECT t.created_ms FROM whatsapp_send_attempts t
                          WHERE t.send_id={alias}.send_id ORDER BY t.attempt_number DESC LIMIT 1),
                         {alias}.updated_ms)+180000
           ELSE {alias}.updated_ms+60000 END)"
    )
}

/// Identity supplied by the Core connection owner after authenticating the leaf.
/// The public identifiers here carry no credential or proof on their own.
#[derive(Clone, Debug)]
pub struct SenderPeer {
    pub account_id: String,
    pub grant_id: String,
    pub epoch: i64,
}

/// Created after a committed attempt. Scope and payload come from the Store.
pub struct PendingDispatch {
    dispatch: Dispatch,
}

impl PendingDispatch {
    /// The committed attempt this capability will write.
    pub fn dispatch(&self) -> &Dispatch {
        &self.dispatch
    }
}

#[derive(Clone)]
pub struct Dispatch {
    pub scope: SendScope,
    pub sender_epoch: i64,
    pub send_id: String,
    pub attempt_id: String,
    pub sequence: i64,
    pub action_json: String,
}

pub enum SenderStatus {
    Connecting,
    Ready,
    Disconnected,
    AuthenticationRequired,
}

impl SenderPeer {
    fn valid(&self) -> bool {
        self.epoch > 0 && valid_id(&self.account_id) && valid_id(&self.grant_id)
    }
}

#[derive(Debug)]
pub struct SendMetadata {
    pub scope: SendScope,
    pub owner: orkestr_v2_contracts::OwnerId,
    pub conversation: orkestr_v2_contracts::ConversationId,
    pub effect: String,
}

impl Store {
    pub async fn record_whatsapp_sender_session(
        &self,
        peer: &SenderPeer,
        sequence: i64,
        state: SenderStatus,
    ) -> Result<()> {
        if sequence <= 0 {
            return Err(RuntimeStoreError::InvalidInput);
        }
        let state = match state {
            SenderStatus::Connecting => "connecting",
            SenderStatus::Ready => "ready",
            SenderStatus::Disconnected => "disconnected",
            SenderStatus::AuthenticationRequired => "authentication_required",
        };
        let mut tx = self.begin_writer().await?;
        current_peer(&mut tx, peer, false).await?;
        let affected = sqlx::query(
            "UPDATE whatsapp_sender_accounts SET state=?,last_session_sequence=?
             WHERE account_id=? AND last_session_sequence<?
               AND (state='connecting' OR (state='ready' AND ?!='connecting'))",
        )
        .bind(state)
        .bind(sequence)
        .bind(peer.account_id.as_str())
        .bind(sequence)
        .bind(state)
        .execute(&mut *tx)
        .await
        .map_err(db)?
        .rows_affected();
        if affected == 0 {
            return Err(RuntimeStoreError::Fenced);
        }
        if matches!(state, "disconnected" | "authentication_required") {
            abandon_unresolved(&mut tx, peer).await?;
        }
        tx.commit().await.map_err(db)
    }

    /// Retire the local peer on disconnect before admitting another writer.
    /// On process recovery call this for the persisted previous grant before replacement.
    pub async fn retire_whatsapp_sender(&self, peer: &SenderPeer) -> Result<()> {
        let mut tx = self.begin_writer().await?;
        retire_sender(&mut tx, peer).await?;
        tx.commit().await.map_err(db)
    }

    /// Install a strictly newer authenticated peer for a provisioned Core account.
    /// Retirement of the previous writer and Legacy handoff precede provisioning.
    pub async fn install_whatsapp_sender(&self, peer: &SenderPeer) -> Result<()> {
        let mut tx = self.begin_writer().await?;
        install_sender(&mut tx, peer).await?;
        tx.commit().await.map_err(db)
    }

    /// Read the send's exact scope and effect before rendering an admission decision.
    pub async fn whatsapp_send_metadata(
        &self,
        credential: &str,
        producer: &AutomaticReplyProducer,
        peer: &SenderPeer,
        send_id: &str,
    ) -> Result<SendMetadata> {
        let mut tx = self.pool.begin().await.map_err(db)?;
        let row = dispatch_authority(self, &mut tx, credential, producer, peer, send_id).await?;
        Ok(SendMetadata {
            scope: scope(&row),
            owner: orkestr_v2_contracts::OwnerId(
                row.get::<&str, _>("owner_id")
                    .parse()
                    .map_err(|_| RuntimeStoreError::Unavailable)?,
            ),
            conversation: orkestr_v2_contracts::ConversationId(
                row.get::<&str, _>("conversation_id")
                    .parse()
                    .map_err(|_| RuntimeStoreError::Unavailable)?,
            ),
            effect: row.get("source_effect_id"),
        })
    }

    /// Withdraw this and later unsent parts of an expired work export or weekly overview, of a
    /// status line that is no longer true, or of an answer to a host result
    /// the chat may no longer get.
    pub async fn refuse_whatsapp_work_send(
        &self,
        credential: &str,
        producer: &AutomaticReplyProducer,
        peer: &SenderPeer,
        send_id: &str,
    ) -> Result<()> {
        let mut tx = self.begin_writer().await?;
        let row = dispatch_authority(self, &mut tx, credential, producer, peer, send_id).await?;
        let effect = row.get::<&str, _>("source_effect_id");
        if !parse_effect(effect).is_some_and(|(kind, _)| {
            matches!(
                kind,
                "work_notice" | "post_work_status" | "post_weekly_overview" | HOST_RESULT_ANSWER
            ) || STATUS_LINES.contains(&kind)
        }) {
            return Err(RuntimeStoreError::Fenced);
        }
        sqlx::query(
            "UPDATE whatsapp_sends SET state='refused',retry_at_ms=NULL,updated_ms=max(updated_ms,unixepoch()*1000)
             WHERE binding_id=? AND binding_generation=? AND source_effect_id=?
               AND state IN ('queued','retry_wait')",
        )
        .bind(row.get::<&str, _>("binding_id"))
        .bind(row.get::<i64, _>("binding_generation"))
        .bind(effect)
        .execute(&mut *tx).await.map_err(db)?;
        tx.commit().await.map_err(db)
    }

    /// Record the physical attempt before permitting any bytes on the transport.
    /// An optional provider ID is usable only with a qualified pre-dispatch provider identity.
    pub async fn begin_whatsapp_attempt(
        &self,
        credential: &str,
        producer: &AutomaticReplyProducer,
        peer: &SenderPeer,
        send_id: &str,
        expected_provider_id: Option<&str>,
    ) -> Result<PendingDispatch> {
        let mut tx = self.begin_writer().await?;
        let row = dispatch_authority(self, &mut tx, credential, producer, peer, send_id).await?;
        let state: &str = row.get("state");
        if state != "queued" && !(state == "retry_wait" && row.get::<bool, _>("due")) {
            return Err(RuntimeStoreError::Fenced);
        }
        let sequence: i64 = row.get("sequence");
        let attempt_id = Uuid::new_v4().simple().to_string();
        let action_json: String = row.get("action_json");
        if crate::digest(&action_json) != row.get::<&str, _>("action_sha256")
            || expected_provider_id.is_some_and(|id| !valid_id(id))
        {
            return Err(RuntimeStoreError::Conflict);
        }
        sqlx::query(
            "INSERT INTO whatsapp_send_attempts(attempt_id,send_id,attempt_number,account_id,
                chat_id,sender_epoch,provider_message_id,state,created_ms,updated_ms)
             VALUES(?,?,(SELECT coalesce(max(attempt_number),0)+1 FROM whatsapp_send_attempts WHERE send_id=?),
                    ?,?,?,?,'in_flight',unixepoch()*1000,unixepoch()*1000)",
        )
        .bind(attempt_id.as_str()).bind(send_id).bind(send_id)
        .bind(peer.account_id.as_str()).bind(row.get::<&str, _>("chat_id")).bind(peer.epoch)
        .bind(expected_provider_id).execute(&mut *tx).await.map_err(db)?;
        sqlx::query(
            "UPDATE whatsapp_sends SET state='in_flight',retry_at_ms=NULL,
                    updated_ms=max(updated_ms,unixepoch()*1000) WHERE send_id=?",
        )
        .bind(send_id)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        record_unknown_releases(&mut tx, Some(row.get("binding_id"))).await?;
        let dispatch = Dispatch {
            scope: scope(&row),
            sender_epoch: peer.epoch,
            send_id: send_id.to_owned(),
            attempt_id,
            sequence,
            action_json,
        };
        tx.commit().await.map_err(db)?;
        Ok(PendingDispatch { dispatch })
    }

    /// Consume the one local dispatch capability. The callback may perform one
    /// short, actual nonblocking write on the exclusively owned connection.
    /// A partial write or error requires dropping the connection, with the
    /// committed attempt retained for evidence even if this call is canceled.
    pub async fn transmit_whatsapp<E>(
        &self,
        credential: &str,
        producer: &AutomaticReplyProducer,
        peer: &SenderPeer,
        pending: PendingDispatch,
        write: impl FnOnce(&Dispatch) -> std::result::Result<(), E>,
    ) -> Result<std::result::Result<(), E>> {
        let Dispatch {
            send_id,
            attempt_id,
            ..
        } = &pending.dispatch;
        let mut tx = self.begin_writer().await?;
        let row = dispatch_authority(self, &mut tx, credential, producer, peer, send_id).await?;
        if row.get::<&str, _>("state") != "in_flight" {
            return Err(RuntimeStoreError::Fenced);
        }
        let current: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM whatsapp_send_attempts
               WHERE attempt_id=? AND send_id=? AND sender_epoch=? AND state='in_flight')",
        )
        .bind(attempt_id.as_str())
        .bind(send_id)
        .bind(peer.epoch)
        .fetch_one(&mut *tx)
        .await
        .map_err(db)?;
        if !current {
            return Err(RuntimeStoreError::Fenced);
        }
        let outcome = write(&pending.dispatch);
        tx.commit().await.map_err(db)?;
        Ok(outcome)
    }
}

pub(in crate::whatsapp) async fn install_sender(
    tx: &mut SqliteConnection,
    peer: &SenderPeer,
) -> Result<()> {
    if !peer.valid() {
        return Err(RuntimeStoreError::InvalidInput);
    }
    let affected = sqlx::query(
        "UPDATE whatsapp_sender_accounts SET epoch=?,peer_grant_id=?,state='connecting',
                 last_session_sequence=0
             WHERE account_id=? AND owner_kind='core' AND peer_grant_id IS NULL AND epoch<?
               AND EXISTS(SELECT 1 FROM whatsapp_transport_accounts t
                          WHERE t.account_id=whatsapp_sender_accounts.account_id
                            AND t.peer_id=? AND t.session_epoch=? AND t.session_active=1)",
    )
    .bind(peer.epoch)
    .bind(peer.grant_id.as_str())
    .bind(peer.account_id.as_str())
    .bind(peer.epoch)
    .bind(peer.grant_id.as_str())
    .bind(format!("{:019}", peer.epoch))
    .execute(tx)
    .await
    .map_err(db)?
    .rows_affected();
    if affected != 1 {
        return Err(RuntimeStoreError::Fenced);
    }
    Ok(())
}

pub(super) async fn current_peer(
    tx: &mut SqliteConnection,
    peer: &SenderPeer,
    ready: bool,
) -> Result<()> {
    let current: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM whatsapp_sender_accounts a
           JOIN whatsapp_transport_accounts t USING(account_id)
           WHERE a.account_id=? AND a.epoch=? AND a.peer_grant_id=? AND a.owner_kind='core'
             AND (NOT ? OR a.state='ready') AND t.peer_id=a.peer_grant_id
             AND t.session_epoch=? AND t.session_active=1)",
    )
    .bind(peer.account_id.as_str())
    .bind(peer.epoch)
    .bind(peer.grant_id.as_str())
    .bind(ready)
    .bind(format!("{:019}", peer.epoch))
    .fetch_one(tx)
    .await
    .map_err(db)?;
    if current {
        Ok(())
    } else {
        Err(RuntimeStoreError::Fenced)
    }
}

pub(super) async fn dispatch_authority(
    store: &Store,
    tx: &mut SqliteConnection,
    credential: &str,
    producer: &AutomaticReplyProducer,
    peer: &SenderPeer,
    send_id: &str,
) -> Result<SqliteRow> {
    current_peer(tx, peer, true).await?;
    let row = sqlx::query(&format!(
        "SELECT s.*, coalesce(s.retry_at_ms<=unixepoch()*1000,0) AS due
         FROM whatsapp_sends s
         JOIN whatsapp_egress_bindings b ON b.binding_id=s.binding_id
         JOIN whatsapp_ingress_bindings i ON i.binding_id=s.binding_id
         WHERE s.send_id=? AND s.account_id=? AND b.enabled=1 AND b.generation=s.binding_generation
           AND i.state='enabled' AND i.grant_generation=s.binding_generation
           AND (s.owner_id,s.conversation_id,s.account_id,s.chat_id,s.chat_kind)
               =(b.owner_id,b.conversation_id,b.account_id,b.chat_id,b.chat_kind)
           AND (s.owner_id,s.conversation_id,s.account_id,s.chat_id,s.chat_kind)
               =(i.owner_id,i.conversation_id,i.account_id,i.chat_id,i.chat_kind)
           AND EXISTS(
               SELECT 1 WHERE COALESCE((
                   SELECT p.policy_revision FROM whatsapp_export_parts m
                   JOIN whatsapp_export_plans p USING(plan_id)
                   WHERE (m.send_id,m.account_id,m.chat_id)=(s.send_id,s.account_id,s.chat_id)
                     AND (p.binding_id,p.binding_generation,p.account_id)=(s.binding_id,s.binding_generation,s.account_id)
               ),-1) = COALESCE((
                   SELECT policy.revision FROM whatsapp_egress_policies policy
                   WHERE policy.binding_id=s.binding_id AND policy.owner_id=s.owner_id
                     AND policy.conversation_id=s.conversation_id
                     AND policy.binding_generation=s.binding_generation
               ), CASE WHEN EXISTS(
                   SELECT 1 FROM whatsapp_export_parts m WHERE m.send_id=s.send_id
               ) THEN 0 ELSE -1 END)
           )
           AND NOT EXISTS(SELECT 1 FROM whatsapp_sends predecessor
               WHERE predecessor.binding_id=s.binding_id AND predecessor.sequence<s.sequence
                 AND (predecessor.state IN ('queued','in_flight','retry_wait')
                      OR (predecessor.state='terminal_unknown' AND {}>unixepoch()*1000
                          AND NOT EXISTS(SELECT 1 FROM whatsapp_send_evidence
                                          WHERE evidence_id='unknown-released:' || predecessor.send_id))))",
        hold_ends_ms("predecessor")
    ))
    .bind(send_id)
    .bind(peer.account_id.as_str())
    .fetch_optional(&mut *tx)
    .await
    .map_err(db)?
    .ok_or(RuntimeStoreError::Fenced)?;
    let input = Uuid::parse_str(row.get("automatic_reply_input_id"))
        .map_err(|_| RuntimeStoreError::Unavailable)?;
    let (owner, conversation, revision) = store
        .whatsapp_reply_authority_in(tx, credential, producer, input)
        .await?;
    if row.get::<&str, _>("owner_id") != owner
        || row.get::<&str, _>("conversation_id") != conversation
        || row.get::<i64, _>("permission_revision") != revision
        || producer.account_scope() != peer.account_id.as_str()
    {
        return Err(RuntimeStoreError::Fenced);
    }
    Ok(row)
}

// A release preserves the unknown send and its attempt for later evidence.
fn due_unknowns() -> String {
    format!(
        "FROM whatsapp_sends s JOIN whatsapp_sender_accounts a USING(account_id)
         WHERE a.owner_kind='core' AND s.state='terminal_unknown'
           AND {}<=unixepoch()*1000
           AND NOT EXISTS(SELECT 1 FROM whatsapp_send_evidence
                          WHERE evidence_id='unknown-released:' || s.send_id)",
        hold_ends_ms("s")
    )
}

// The provider can take a send and never confirm it while the leaf stays
// connected; such an attempt has no outcome to wait for.
fn due_in_flight() -> String {
    format!(
        "FROM whatsapp_sends s JOIN whatsapp_sender_accounts a USING(account_id)
         WHERE a.owner_kind='core' AND s.state='in_flight' AND {}<=unixepoch()*1000",
        hold_ends_ms("s")
    )
}

impl Store {
    /// The binding a post about a refused or unconfirmed file belongs to and
    /// whether it is enabled; `None` for any other post of the conversation.
    pub async fn whatsapp_file_post_binding(
        &self,
        conversation: &str,
        request_key: &str,
    ) -> Result<Option<(String, bool)>> {
        let Some(send_id) = [
            super::queue::FILE_UNCONFIRMED_POST,
            super::queue::FILE_NOT_SENT_POST,
        ]
        .iter()
        .find_map(|prefix| request_key.strip_prefix(prefix)) else {
            return Ok(None);
        };
        sqlx::query_as(
            "SELECT b.binding_id,b.enabled FROM whatsapp_sends s
             JOIN whatsapp_egress_bindings b USING(binding_id)
             WHERE s.send_id=? AND s.conversation_id=?",
        )
        .bind(send_id)
        .bind(conversation)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)
    }

    /// Whether a post says that a send is unconfirmed although WhatsApp has
    /// confirmed that send since.
    pub async fn whatsapp_unconfirmed_post_settled(
        &self,
        conversation: &str,
        request_key: &str,
    ) -> Result<bool> {
        let Some(send_id) = [TEXT_UNCONFIRMED_POST, super::queue::FILE_UNCONFIRMED_POST]
            .iter()
            .find_map(|prefix| request_key.strip_prefix(prefix))
        else {
            return Ok(false);
        };
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM whatsapp_sends WHERE send_id=? AND conversation_id=?
               AND state IN ('accepted','delivered','read'))",
        )
        .bind(send_id)
        .bind(conversation)
        .fetch_one(&self.pool)
        .await
        .map_err(db)
    }

    /// Let later sends of a chat go on once the hold of one nobody confirmed
    /// ends ([`hold_ends_ms`]). It stays `terminal_unknown`, is never sent
    /// again, and a late ACK can still settle it.
    pub async fn release_due_whatsapp_unknowns(&self) -> Result<()> {
        let in_flight = due_in_flight();
        // Most ticks need no writer. Repeat the test under the write lock.
        let due: bool = sqlx::query_scalar(&format!(
            "SELECT EXISTS(SELECT 1 {}) OR EXISTS(SELECT 1 {in_flight})",
            due_unknowns()
        ))
        .fetch_one(&self.pool)
        .await
        .map_err(db)?;
        if !due {
            return Ok(());
        }
        let mut tx = self.begin_writer().await?;
        // `updated_ms` stays, so the time in flight counts into the hold.
        for sql in [
            format!(
                "UPDATE whatsapp_send_attempts SET state='unknown',
                    updated_ms=max(updated_ms,unixepoch()*1000)
                 WHERE state='in_flight' AND send_id IN (SELECT s.send_id {in_flight})"
            ),
            format!(
                "UPDATE whatsapp_sends SET state='terminal_unknown'
                 WHERE send_id IN (SELECT s.send_id {in_flight})"
            ),
        ] {
            sqlx::query(&sql).execute(&mut *tx).await.map_err(db)?;
        }
        record_unknown_releases(&mut tx, None).await?;
        tx.commit().await.map_err(db)
    }
}

/// Key prefix of a release and of the post about an unconfirmed text.
const TEXT_UNCONFIRMED_POST: &str = "unknown-released:";

/// Whether the send itself brings such a post to the chat. An unconfirmed one
/// makes no further post: without ACKs each would cause the next.
async fn carries_unconfirmed_post(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    send_id: &str,
) -> Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM whatsapp_sends s JOIN conversation_posts p
             ON p.owner_id=s.owner_id AND p.conversation_id=s.conversation_id
           WHERE s.send_id=?1 AND s.source_effect_id GLOB 'whatsapp-egress:post_operator:*'
             AND p.author='operator'
             AND (p.request_key GLOB ?2 || '*' OR p.request_key GLOB ?3 || '*'
                  OR p.request_key GLOB ?4 || '*')
             AND instr(json_extract(s.action_json,'$.text'),p.text)>0)",
    )
    .bind(send_id)
    .bind(TEXT_UNCONFIRMED_POST)
    .bind(super::queue::FILE_UNCONFIRMED_POST)
    .bind(super::queue::FILE_NOT_SENT_POST)
    .fetch_one(&mut **tx)
    .await
    .map_err(db)
}

/// The original name of the file `send_id` carries, if it carries one.
async fn send_file_name(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    send_id: &str,
) -> Result<Option<String>> {
    sqlx::query(
        "SELECT s.action_json,f.* FROM whatsapp_sends s
         JOIN whatsapp_send_files f USING(send_id) WHERE s.send_id=?",
    )
    .bind(send_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db)?
    .map(|row| super::queue::source_file_name(&row))
    .transpose()
}

async fn record_unknown_releases(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    binding: Option<&str>,
) -> Result<()> {
    let rows = sqlx::query(&format!(
        "SELECT s.send_id,s.account_id,s.chat_id,s.owner_id,s.conversation_id,max(a.epoch,1) AS epoch,
           (SELECT attempt_id FROM whatsapp_send_attempts WHERE send_id=s.send_id
              ORDER BY attempt_number DESC LIMIT 1) AS attempt_id
         {} AND (? IS NULL OR s.binding_id=?)",
        due_unknowns()
    ))
    .bind(binding)
    .bind(binding)
    .fetch_all(&mut **tx)
    .await
    .map_err(db)?;
    let now = crate::conversation_resources::now_ms().max(1);
    for row in rows {
        let send_id: &str = row.get("send_id");
        let key = format!("{TEXT_UNCONFIRMED_POST}{send_id}");
        let (post_key, text) = match send_file_name(tx, send_id).await? {
            Some(name) => (
                format!("{}{send_id}", super::queue::FILE_UNCONFIRMED_POST),
                super::queue::file_unconfirmed_line(&name),
            ),
            None => (
                key.clone(),
                "WhatsApp could not confirm one earlier reply. Later replies can continue."
                    .to_owned(),
            ),
        };
        sqlx::query(
            "INSERT INTO whatsapp_send_evidence(evidence_id,account_id,chat_id,observed_epoch,
              attempt_id,kind,outcome,observation_json,observed_ms,received_ms)
             VALUES(?,?,?,?,?,'failure','unknown',?,unixepoch()*1000,unixepoch()*1000)",
        )
        .bind(&key)
        .bind(row.get::<&str, _>("account_id"))
        .bind(row.get::<&str, _>("chat_id"))
        .bind(row.get::<i64, _>("epoch"))
        .bind(row.get::<Option<&str>, _>("attempt_id"))
        .bind(r#"{"reason":"unknown_released"}"#)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
        if carries_unconfirmed_post(tx, send_id).await? {
            continue;
        }
        crate::conversation_posts::insert_core_alert_post(
            tx,
            row.get("owner_id"),
            row.get("conversation_id"),
            &post_key,
            &text,
            now,
        )
        .await
        .map_err(|_| RuntimeStoreError::Unavailable)?;
    }
    Ok(())
}

pub(in crate::whatsapp) async fn retire_sender(
    tx: &mut SqliteConnection,
    peer: &SenderPeer,
) -> Result<()> {
    if !peer.valid() {
        return Err(RuntimeStoreError::InvalidInput);
    }
    let affected = sqlx::query(
        "UPDATE whatsapp_sender_accounts SET state='disconnected',peer_grant_id=NULL
         WHERE account_id=? AND peer_grant_id=? AND epoch=? AND owner_kind='core'",
    )
    .bind(peer.account_id.as_str())
    .bind(peer.grant_id.as_str())
    .bind(peer.epoch)
    .execute(&mut *tx)
    .await
    .map_err(db)?
    .rows_affected();
    if affected != 1 {
        return Err(RuntimeStoreError::Fenced);
    }
    abandon_unresolved(tx, peer).await
}

async fn abandon_unresolved(tx: &mut SqliteConnection, peer: &SenderPeer) -> Result<()> {
    sqlx::query(
        "UPDATE whatsapp_sends SET state='terminal_unknown',updated_ms=max(updated_ms,unixepoch()*1000)
         WHERE send_id IN (SELECT send_id FROM whatsapp_send_attempts
                           WHERE account_id=? AND sender_epoch=? AND state='in_flight')
           AND state='in_flight'",
    )
    .bind(peer.account_id.as_str()).bind(peer.epoch).execute(&mut *tx).await.map_err(db)?;
    sqlx::query(
        "UPDATE whatsapp_send_attempts SET state='unknown',updated_ms=max(updated_ms,unixepoch()*1000)
         WHERE account_id=? AND sender_epoch=? AND state='in_flight'",
    )
    .bind(peer.account_id.as_str()).bind(peer.epoch).execute(tx).await.map_err(db)?;
    Ok(())
}
