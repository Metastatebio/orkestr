use super::*;
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use orkestr_v2_contracts::whatsapp_transport::ingress::{
    HoldReason, IngressDisposition, IngressReceipt, RefusalReason, MAX_INGRESS_PAYLOAD_BYTES,
};
use orkestr_v2_contracts::whatsapp_transport::{
    Decimal, FailureCode, InboundChange, Quote, WireId,
};
use sqlx::{Acquire, Sqlite, SqliteConnection, Transaction};

const MAX_MEDIA_FAILURES: usize = 5;
/// The retry record of a file given up on. An older Core reads it as four
/// failures and refuses the message on the next one.
const GAVE_UP: &str = "4:";

pub struct Completion<'a> {
    pub event_id: &'a WireId,
    pub provider_message_id: &'a WireId,
    pub sender_id: &'a WireId,
    pub from_me: bool,
    pub sequence: u64,
    pub change: InboundChange,
}

#[derive(sqlx::FromRow)]
pub(super) struct Binding {
    pub owner_id: String,
    pub conversation_id: String,
    pub state: String,
    pub generation: i64,
    pub intake_held: bool,
    pub attachments_enabled: bool,
    settled_through: String,
    pub allocated_sequence: String,
    pub account_enabled: bool,
}

impl Binding {
    pub(super) fn destination(&self) -> Result<(OwnerId, ConversationId)> {
        Ok((
            OwnerId(crate::parse(self.owner_id.clone())?),
            ConversationId(crate::parse(self.conversation_id.clone())?),
        ))
    }
}

#[derive(Clone, sqlx::FromRow)]
pub(super) struct Event {
    pub event_id: String,
    pub provider_message_id: String,
    pub sender_id: String,
    pub participant_id: String,
    pub author_role: String,
    pub author_label: String,
    pub from_me: bool,
    pub expects_media: bool,
    pub grant_generation: i64,
    pub sequence: String,
    pub kind: String,
    pub state: String,
    reason: Option<String>,
    metadata_sha256: String,
    pub content_sha256: Option<String>,
    pub payload_json: Option<String>,
    pub receipt_json: Option<String>,
    pub alias_active: bool,
}

impl Event {
    pub(super) fn granted(&self, binding: &Binding) -> bool {
        self.grant_generation == binding.generation
            && self.alias_active
            && binding.state != "revoked"
    }

    /// The leaf observed a file, whether or not one is stored or still awaited.
    pub(super) fn has_media(&self) -> Result<bool> {
        Ok(self.metadata_sha256
            == super::reservation::metadata_digest(
                &self.provider_message_id,
                &self.sender_id,
                self.from_me,
                &self.kind,
                true,
            )?)
    }

    /// The payload only stands in for a file that is still awaited.
    fn is_placeholder(&self) -> Result<bool> {
        let pending = self
            .reason
            .as_deref()
            .is_some_and(|reason| reason.starts_with("media_pending"));
        Ok(self.state == "held" && pending && !self.expects_media && self.has_media()?)
    }

    /// The leaf reported that it cannot hand the file over.
    fn gave_up(&self) -> bool {
        self.media_retry_suffix() == Some(GAVE_UP)
    }

    fn payload(&self) -> Result<Option<InboundChange>> {
        if self.is_placeholder()? {
            return Ok(None);
        }
        self.payload_json
            .as_deref()
            .map(serde_json::from_str)
            .transpose()
            .map_err(|_| StoreError::Unavailable)
    }

    fn has_complete_payload(&self, payload: Option<&InboundChange>) -> bool {
        payload.is_some_and(|change| !self.expects_media || !media::attachments(change).is_empty())
    }

    fn media_retry_suffix(&self) -> Option<&str> {
        self.reason
            .as_deref()
            .and_then(|reason| reason.split_once(':'))
            .map(|(_, suffix)| suffix)
    }

    fn receipt(&self) -> Result<Option<IngressReceipt>> {
        self.receipt_json
            .as_ref()
            .map(|body| serde_json::from_str(body).map_err(|_| StoreError::Unavailable))
            .transpose()
    }
}

impl Store {
    pub async fn complete_whatsapp_ingress(
        &self,
        session: &Session<'_>,
        scope: &BindingScope<'_>,
        mut input: Completion<'_>,
    ) -> Result<IngressReceipt> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        verify_session(&mut tx, session).await?;
        let binding = binding(&mut tx, session.account_id, scope).await?;
        if binding.state == "revoked" {
            return Err(StoreError::NotFound);
        }
        let mut event = event_by_id(&mut tx, scope.binding_id, input.event_id.as_str()).await?;
        if event.kind != kind(&input.change).as_str()
            || event.provider_message_id != input.provider_message_id.as_str()
            || event.sender_id != input.sender_id.as_str()
            || event.from_me != input.from_me
            || event.sequence != encode(input.sequence)?
        {
            return Err(StoreError::Conflict);
        }
        let has_media = event.has_media()?;
        if event.state == "refused" && (has_media || event.content_sha256.is_none()) {
            return event.receipt()?.ok_or(StoreError::Unavailable);
        }
        // A W3-02 retry can lose its download after the original commit.
        // Return the existing receipt rather than reopening the completed input.
        if event.state == "admitted"
            && has_media
            && (!event.expects_media || media::attachments(&input.change).is_empty())
        {
            return event.receipt()?.ok_or(StoreError::Unavailable);
        }
        let previous = event.payload()?;
        // Keep the first recorded quote, including the unavailable case.
        if let (
            InboundChange::Message { quote, .. },
            Some(InboundChange::Message { quote: saved, .. }),
        ) = (&mut input.change, &previous)
        {
            let mut first = saved.clone();
            // The recorded quote has no text (`forget_quote_text`); a repeated report brings it again.
            if let (
                Some(Quote::Resolved {
                    provider_message_id: again,
                    text,
                }),
                Some(Quote::Resolved {
                    provider_message_id,
                    text: shown,
                }),
            ) = (&*quote, &mut first)
            {
                if again == provider_message_id {
                    shown.clone_from(text);
                }
            }
            *quote = first;
        }
        let caption = words(&input.change).to_owned();
        let lost = media::take_skipped(&mut input.change);
        if has_media {
            media::use_stored(
                &mut tx,
                scope.binding_id,
                input.event_id.as_str(),
                &mut input.change,
            )
            .await?;
        }
        let no_file = has_media
            && media::attachments(&input.change).is_empty()
            && (!lost.is_empty() || event.gave_up());
        let note = match input.change {
            // An edit changes the caption. The original names its own file.
            InboundChange::Message { .. } if no_file => media::lost_note(&lost),
            _ => String::new(),
        };
        let mut payload = match with_note(&mut input.change, &caption, &note) {
            Ok(payload) => payload,
            Err(StoreError::Invalid) if event.state == "refused" => {
                return event.receipt()?.ok_or(StoreError::Unavailable);
            }
            Err(StoreError::Invalid)
                if event.state != "admitted" && !event.has_complete_payload(previous.as_ref()) =>
            {
                let reason = if event.granted(&binding) {
                    RefusalReason::UnsupportedInput
                } else {
                    RefusalReason::GrantChanged
                };
                refuse(&mut tx, scope.binding_id, &event, reason).await?;
                return self
                    .finish_ingress_event(tx, scope.binding_id, binding, &event)
                    .await;
            }
            Err(error) => return Err(error),
        };
        let mut digest = content_digest(&input.change)?;
        let mut kept = false;
        if let Some(previous_digest) = event
            .content_sha256
            .as_ref()
            .filter(|saved| *saved != &digest)
        {
            if !event.is_placeholder()? {
                let Some((previous, saved)) = previous
                    .filter(|_| has_media)
                    .zip(event.payload_json.as_ref())
                else {
                    return Err(StoreError::Conflict);
                };
                let before = !media::attachments(&previous).is_empty();
                let after = !media::attachments(&input.change).is_empty();
                // A repeated message can come with or without its file. The
                // first complete one stays.
                kept = event.has_complete_payload(Some(&previous)) && !(before && after);
                let same = if kept && !before {
                    media::is_caption(words(&previous), &caption)
                } else {
                    words(&previous) == caption
                };
                if !same || (before && after) {
                    return Err(StoreError::Conflict);
                }
                if kept {
                    input.change = previous;
                    payload.clone_from(saved);
                    digest.clone_from(previous_digest);
                }
            }
        }
        let has_file = !media::attachments(&input.change).is_empty();
        let awaited = has_media && !has_file && !no_file && !kept;
        // The stored row reads the same to an older Core: a message without a
        // file expects none.
        if has_media && !kept && !awaited {
            event.expects_media = has_file;
        }
        if event.state == "admitted" || event.state == "refused" {
            if event.state == "admitted" {
                media::verify_refs(&mut tx, scope.binding_id, &event, &input.change).await?;
            }
            return event.receipt()?.ok_or(StoreError::Unavailable);
        }
        if awaited && !event.expects_media {
            write_placeholder(&mut tx, scope.binding_id, event.clone()).await?;
            return self
                .finish_ingress_event(tx, scope.binding_id, binding, &event)
                .await;
        }
        let ready = media::verify_refs(&mut tx, scope.binding_id, &event, &input.change).await?;
        let earlier = next(&binding.settled_through)? != event.sequence;
        // The leaf takes every other reason as final and would never bring the
        // file again.
        let reason = if !ready {
            HoldReason::MediaPending
        } else if binding.intake_held || binding.state == "paused" {
            HoldReason::IntakeHeld
        } else if earlier {
            HoldReason::EarlierInput
        } else {
            HoldReason::QueueBusy
        };
        write_hold(&mut tx, scope.binding_id, &event, reason, &payload, &digest).await?;
        self.finish_ingress_event(tx, scope.binding_id, binding, &event)
            .await
    }

    pub async fn record_whatsapp_ingress_failure(
        &self,
        session: &Session<'_>,
        scope: &BindingScope<'_>,
        event_id: &WireId,
        failure: FailureCode,
        observed_at_ms: u64,
    ) -> Result<Option<IngressReceipt>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        verify_session(&mut tx, session).await?;
        let binding = binding(&mut tx, session.account_id, scope).await?;
        let item = event_by_id(&mut tx, scope.binding_id, event_id.as_str()).await?;
        if !item.granted(&binding) {
            return Err(StoreError::NotFound);
        }
        if item.state == "admitted" || item.state == "refused" {
            return item.receipt();
        }
        match failure {
            FailureCode::UnsupportedMessageClass => {
                if item.has_complete_payload(item.payload()?.as_ref()) {
                    return item.receipt();
                }
                refuse(
                    &mut tx,
                    scope.binding_id,
                    &item,
                    RefusalReason::UnsupportedInput,
                )
                .await?;
            }
            FailureCode::InvalidAttachment
            | FailureCode::TransportUnavailable
            | FailureCode::TransportTimeout
                if item.has_media()? =>
            {
                if item.has_complete_payload(item.payload()?.as_ref()) {
                    return item.receipt();
                }
                // The event and its attempt timestamp identify the failure
                // across reconnects. Session verification still fences stale peers.
                // The caption follows the failure. Once the file is given up,
                // that completion settles the message without it.
                let retry = if failure == FailureCode::InvalidAttachment {
                    MediaRetry::Pending(GAVE_UP.into())
                } else {
                    media_retry(item.media_retry_suffix(), observed_at_ms)?
                };
                match retry {
                    MediaRetry::Duplicate => return item.receipt(),
                    MediaRetry::Pending(suffix) => {
                        let reason = match item.receipt()?.map(|found| found.disposition) {
                            Some(IngressDisposition::Held { reason }) if suffix != GAVE_UP => {
                                reason
                            }
                            _ => HoldReason::MediaPending,
                        };
                        let found = receipt(&item, IngressDisposition::Held { reason })?;
                        sqlx::query(
                            "UPDATE whatsapp_ingress_events SET state='held',reason=?,receipt_json=?
                             WHERE binding_id=? AND event_id=?",
                        )
                        .bind(held_reason(reason, Some(&suffix))?)
                        .bind(serde_json::to_string(&found).map_err(|_| StoreError::Unavailable)?)
                        .bind(scope.binding_id)
                        .bind(event_id.as_str())
                        .execute(&mut *tx)
                        .await
                        .map_err(db)?;
                    }
                }
            }
            _ => return Ok(None),
        }
        self.finish_ingress_event(tx, scope.binding_id, binding, &item)
            .await
            .map(Some)
    }

    /// The provider shows the message as deleted. If its reservation still waits for the
    /// content, end it without an answer, so that it does not block later inputs.
    pub async fn end_deleted_whatsapp_ingress(
        &self,
        session: &Session<'_>,
        scope: &BindingScope<'_>,
        event_id: &WireId,
    ) -> Result<()> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        verify_session(&mut tx, session).await?;
        let binding = binding(&mut tx, session.account_id, scope).await?;
        let item = event_by_id(&mut tx, scope.binding_id, event_id.as_str()).await?;
        if item.state == "admitted"
            || item.state == "refused"
            || item.has_complete_payload(item.payload()?.as_ref())
        {
            return Ok(());
        }
        let reason = RefusalReason::MutationTarget;
        refuse(&mut tx, scope.binding_id, &item, reason).await?;
        self.finish_ingress_event(tx, scope.binding_id, binding, &item)
            .await
            .map(drop)
    }

    async fn finish_ingress_event(
        &self,
        mut tx: Transaction<'_, Sqlite>,
        binding_id: &str,
        mut binding: Binding,
        item: &Event,
    ) -> Result<IngressReceipt> {
        let conversation = binding.destination()?.1;
        drain(&mut tx, binding_id, &mut binding, &self.whatsapp_chat_rules).await?;
        forget_quote_text(&mut tx, binding_id, &item.event_id).await?;
        let result = event_by_id(&mut tx, binding_id, &item.event_id)
            .await?
            .receipt()?
            .ok_or(StoreError::Unavailable)?;
        self.commit_inbox(tx, &conversation).await.map_err(db)?;
        self.changes.wake_acceptance();
        self.changes.wake_window_intents();
        Ok(result)
    }

    /// The Core scheduler and reviewed operator controls can retry the front
    /// after a restart or release a hold. The owner and immutable destination
    /// are checked in the same transaction used for admission.
    pub async fn drain_whatsapp_ingress(
        &self,
        owner: &OwnerId,
        binding_id: &str,
    ) -> Result<Vec<IngressReceipt>> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let mut binding = sqlx::query_as::<_, Binding>(
            "SELECT b.owner_id,b.conversation_id,b.state,b.grant_generation AS generation,
                    b.intake_held,b.attachments_enabled,b.settled_through,b.allocated_sequence,
                    a.enabled AS account_enabled
             FROM whatsapp_ingress_bindings b JOIN whatsapp_transport_accounts a ON a.account_id=b.account_id
             WHERE b.binding_id=? AND b.owner_id=?",
        )
        .bind(binding_id)
        .bind(owner.to_string())
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?
        .ok_or(StoreError::NotFound)?;
        let conversation = binding.destination()?.1;
        let settled = drain(&mut tx, binding_id, &mut binding, &self.whatsapp_chat_rules).await?;
        self.commit_inbox(tx, &conversation).await.map_err(db)?;
        self.changes.wake_acceptance();
        self.changes.wake_window_intents();
        Ok(settled)
    }
}

pub(super) async fn binding(
    tx: &mut SqliteConnection,
    account_id: &str,
    scope: &BindingScope<'_>,
) -> Result<Binding> {
    sqlx::query_as(
        "SELECT b.owner_id,b.conversation_id,b.state,b.grant_generation AS generation,b.intake_held,
                b.attachments_enabled,b.settled_through,b.allocated_sequence,a.enabled AS account_enabled
         FROM whatsapp_ingress_bindings b JOIN whatsapp_transport_accounts a ON a.account_id=b.account_id
         WHERE b.binding_id=? AND b.account_id=? AND b.chat_id=? AND b.chat_kind=?",
    )
    .bind(scope.binding_id)
    .bind(account_id)
    .bind(scope.chat_id)
    .bind(scope.chat_kind.as_str())
    .fetch_optional(tx)
    .await
    .map_err(db)?
    .ok_or(StoreError::NotFound)
}

const EVENT_FIELDS: &str = "SELECT e.*,a.active AS alias_active FROM whatsapp_ingress_events e
     JOIN whatsapp_ingress_aliases a ON a.binding_id=e.binding_id AND a.sender_id=e.sender_id";

pub(super) async fn event_by_id(
    tx: &mut SqliteConnection,
    binding_id: &str,
    event_id: &str,
) -> Result<Event> {
    sqlx::query_as(&format!(
        "{EVENT_FIELDS} WHERE e.binding_id=? AND e.event_id=?"
    ))
    .bind(binding_id)
    .bind(event_id)
    .fetch_optional(tx)
    .await
    .map_err(db)?
    .ok_or(StoreError::NotFound)
}

fn kind(change: &InboundChange) -> EventKind {
    match change {
        InboundChange::Message { .. } => EventKind::Message,
        InboundChange::Edit { .. } => EventKind::Edit,
        InboundChange::Delete {} => EventKind::Delete,
    }
}

fn words(change: &InboundChange) -> &str {
    match change {
        InboundChange::Message { text, .. } | InboundChange::Edit { text, .. } => text,
        InboundChange::Delete {} => "",
    }
}

fn bounded_payload(change: &InboundChange) -> Result<String> {
    let words = words(change);
    if words.len() > 32 * 1024
        || words.contains('\0')
        || media::attachments(change).len() > media::PER_INPUT
    {
        return Err(StoreError::Invalid);
    }
    let payload = serde_json::to_string(change).map_err(|_| StoreError::Invalid)?;
    if payload.len() > MAX_INGRESS_PAYLOAD_BYTES {
        return Err(StoreError::Invalid);
    }
    Ok(payload)
}

/// The payload with `note` after the caption. A caption that fits alone is
/// shortened as far as the note needs.
fn with_note(change: &mut InboundChange, caption: &str, note: &str) -> Result<String> {
    let mut payload = bounded_payload(change)?;
    if note.is_empty() {
        return Ok(payload);
    }
    let mut keep = caption.len();
    let mut start = caption.to_owned();
    loop {
        if let InboundChange::Message { text, .. } | InboundChange::Edit { text, .. } = change {
            *text = format!("{start}{note}");
        }
        match bounded_payload(change) {
            Ok(fitting) => payload = fitting,
            Err(_) if keep > 0 => {
                keep = keep.saturating_sub(256);
                start = media::shorten(caption, keep);
                continue;
            }
            Err(error) => return Err(error),
        }
        return Ok(payload);
    }
}

/// Hold `event` with a text an older Core can admit as it is. This Core waits
/// for the file instead.
pub(super) async fn write_placeholder(
    tx: &mut SqliteConnection,
    binding_id: &str,
    mut event: Event,
) -> Result<()> {
    event.expects_media = false;
    let change = match event.kind.as_str() {
        "edit" => InboundChange::Edit {
            text: "[An edited WhatsApp caption did not arrive.]".into(),
            attachments: vec![],
            skipped: vec![],
        },
        _ => InboundChange::Message {
            text: media::lost_note(&[]).trim_start().into(),
            attachments: vec![],
            quote: None,
            skipped: vec![],
        },
    };
    write_hold(
        tx,
        binding_id,
        &event,
        HoldReason::MediaPending,
        &bounded_payload(&change)?,
        &content_digest(&change)?,
    )
    .await
}

fn content_digest(change: &InboundChange) -> Result<String> {
    let ordered_refs: Vec<_> = media::attachments(change)
        .iter()
        .map(|attachment| (&attachment.attachment_id, &attachment.content_ref))
        .collect();
    content_digest_for(words(change), &ordered_refs)
}

pub(super) fn content_digest_for(
    words: &str,
    ordered_refs: &[(&WireId, &WireId)],
) -> Result<String> {
    let content = serde_json::to_string(&(words, ordered_refs)).map_err(|_| StoreError::Invalid)?;
    Ok(crate::digest(&content))
}

fn receipt(event: &Event, disposition: IngressDisposition) -> Result<IngressReceipt> {
    let sequence = counter(&event.sequence)?.to_string();
    Ok(IngressReceipt {
        sequence: Decimal::try_from(sequence).map_err(|_| StoreError::Unavailable)?,
        event_id: WireId::try_from(event.event_id.clone()).map_err(|_| StoreError::Unavailable)?,
        disposition,
    })
}

async fn write_hold(
    tx: &mut SqliteConnection,
    binding_id: &str,
    item: &Event,
    reason: HoldReason,
    payload: &str,
    digest: &str,
) -> Result<()> {
    let receipt = receipt(item, IngressDisposition::Held { reason })?;
    sqlx::query(
        "UPDATE whatsapp_ingress_events SET state='held',reason=?,payload_json=?,
             content_sha256=?,receipt_json=?,expects_media=? WHERE binding_id=? AND event_id=?",
    )
    .bind(held_reason(reason, item.media_retry_suffix())?)
    .bind(payload)
    .bind(digest)
    .bind(serde_json::to_string(&receipt).map_err(|_| StoreError::Unavailable)?)
    .bind(item.expects_media)
    .bind(binding_id)
    .bind(&item.event_id)
    .execute(tx)
    .await
    .map_err(db)?;
    Ok(())
}

/// A message that stays held is stored without the text of its quote. An older Core cannot read a
/// row with this field, and the way back to it must need no change to the rows.
async fn forget_quote_text(
    tx: &mut SqliteConnection,
    binding_id: &str,
    event_id: &str,
) -> Result<()> {
    sqlx::query(
        "UPDATE whatsapp_ingress_events SET payload_json=json_remove(payload_json,'$.quote.text')
         WHERE binding_id=? AND event_id=? AND state='held'
           AND json_type(payload_json,'$.quote.text') IS NOT NULL",
    )
    .bind(binding_id)
    .bind(event_id)
    .execute(tx)
    .await
    .map_err(db)?;
    Ok(())
}

async fn refuse(
    tx: &mut SqliteConnection,
    binding_id: &str,
    item: &Event,
    reason: RefusalReason,
) -> Result<()> {
    let found = receipt(item, IngressDisposition::Refused { reason })?;
    persist_disposition(tx, binding_id, item, &found).await
}

fn held_reason(reason: HoldReason, media_retry_suffix: Option<&str>) -> Result<String> {
    let reason = code(&reason)?;
    Ok(match media_retry_suffix {
        Some(suffix) => format!("{reason}:{suffix}"),
        None => reason,
    })
}

enum MediaRetry {
    Duplicate,
    Pending(String),
}

fn media_retry(suffix: Option<&str>, observed_at_ms: u64) -> Result<MediaRetry> {
    // Keep the older count and record at most four exact timestamps in the
    // held reason's 64-byte column. The wire receipt keeps its plain reason.
    let suffix = suffix.unwrap_or("0");
    let (legacy_count, attempts) = suffix.split_once(':').unwrap_or((suffix, ""));
    let legacy_count: usize = legacy_count.parse().map_err(|_| StoreError::Unavailable)?;
    let mut attempts = URL_SAFE_NO_PAD
        .decode(attempts)
        .map_err(|_| StoreError::Unavailable)?;
    let stamp = observed_at_ms.to_be_bytes();
    let mut saved = attempts.chunks_exact(stamp.len());
    if !saved.remainder().is_empty() || legacy_count >= MAX_MEDIA_FAILURES {
        return Err(StoreError::Unavailable);
    }
    let distinct = saved.len();
    if saved.any(|attempt| attempt == stamp) {
        return Ok(MediaRetry::Duplicate);
    }
    if legacy_count + distinct + 1 >= MAX_MEDIA_FAILURES {
        return Ok(MediaRetry::Pending(GAVE_UP.into()));
    }
    attempts.extend_from_slice(&stamp);
    Ok(MediaRetry::Pending(format!(
        "{legacy_count}:{}",
        URL_SAFE_NO_PAD.encode(attempts)
    )))
}

fn code(value: &impl Serialize) -> Result<String> {
    match serde_json::to_value(value).map_err(|_| StoreError::Unavailable)? {
        serde_json::Value::String(value) => Ok(value),
        _ => Err(StoreError::Unavailable),
    }
}

pub(super) async fn drain(
    tx: &mut Transaction<'_, Sqlite>,
    binding_id: &str,
    binding: &mut Binding,
    rules: &super::super::chat_rules::ChatRules,
) -> Result<Vec<IngressReceipt>> {
    let mut settled = Vec::new();
    if binding.state == "paused"
        || (binding.state == "enabled" && (binding.intake_held || !binding.account_enabled))
    {
        return Ok(settled);
    }
    while binding.settled_through < binding.allocated_sequence {
        let item = sqlx::query_as::<_, Event>(&format!(
            "{EVENT_FIELDS} WHERE e.binding_id=? AND e.sequence=?"
        ))
        .bind(binding_id)
        .bind(next(&binding.settled_through)?)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db)?
        .ok_or(StoreError::Unavailable)?;
        if item.state == "refused" {
            advance(tx, binding_id, &item.sequence).await?;
            settled.push(item.receipt()?.ok_or(StoreError::Unavailable)?);
            binding.settled_through = item.sequence;
            continue;
        }
        let outcome = if !item.granted(binding) {
            IngressDisposition::Refused {
                reason: RefusalReason::GrantChanged,
            }
        } else if item.is_placeholder()? {
            break;
        } else if let (Some(payload), Some(digest)) = (&item.payload_json, &item.content_sha256) {
            let change: InboundChange =
                serde_json::from_str(payload).map_err(|_| StoreError::Unavailable)?;
            if !media::verify_refs(tx, binding_id, &item, &change).await? {
                write_hold(
                    tx,
                    binding_id,
                    &item,
                    HoldReason::MediaPending,
                    payload,
                    digest,
                )
                .await?;
                break;
            }
            let mut attempt = tx.begin().await.map_err(db)?;
            match apply::commit_input(&mut attempt, binding_id, binding, &item, &change, rules)
                .await?
            {
                IngressDisposition::Held { reason } => {
                    attempt.rollback().await.map_err(db)?;
                    write_hold(tx, binding_id, &item, reason, payload, digest).await?;
                    break;
                }
                outcome @ IngressDisposition::Refused { .. } => {
                    attempt.rollback().await.map_err(db)?;
                    outcome
                }
                outcome => {
                    attempt.commit().await.map_err(db)?;
                    outcome
                }
            }
        } else {
            break;
        };
        let receipt = receipt(&item, outcome)?;
        persist_disposition(tx, binding_id, &item, &receipt).await?;
        advance(tx, binding_id, &item.sequence).await?;
        let owner_message = match &receipt.disposition {
            IngressDisposition::Admitted { message_id, .. } if item.author_role == "owner" => {
                Some(message_id)
            }
            _ => None,
        };
        // A command never reaches task intake: Core answers it itself.
        let command = match owner_message {
            Some(message_id) => super::command::is_command(tx, message_id).await?,
            None => false,
        };
        if let (Some(message_id), false) = (owner_message, command) {
            let (owner, conversation) = binding.destination()?;
            let words: String = sqlx::query_scalar("SELECT text FROM messages WHERE id=?")
                .bind(message_id.to_string())
                .fetch_one(&mut **tx)
                .await
                .map_err(db)?;
            crate::ledger::task_intake::on_admission(
                tx,
                &owner,
                &conversation,
                message_id.0,
                &words,
            )
            .await?;
        }
        binding.settled_through = item.sequence;
        settled.push(receipt);
    }
    Ok(settled)
}

async fn persist_disposition(
    tx: &mut SqliteConnection,
    binding_id: &str,
    item: &Event,
    receipt: &IngressReceipt,
) -> Result<()> {
    let (state, reason, message_id, event_id, revision_id) = match &receipt.disposition {
        IngressDisposition::Admitted {
            message_id,
            event_id,
        } => (
            "admitted",
            None,
            Some(message_id.to_string()),
            Some(event_id.to_string()),
            None,
        ),
        IngressDisposition::Revised { revision_id } => {
            ("admitted", None, None, None, Some(revision_id.to_string()))
        }
        IngressDisposition::Refused { reason } => {
            media::discard(tx, binding_id, &item.event_id).await?;
            ("refused", Some(code(reason)?), None, None, None)
        }
        IngressDisposition::Held { .. } => return Err(StoreError::Unavailable),
    };
    sqlx::query(
        "UPDATE whatsapp_ingress_events SET state=?,reason=?,message_id=?,accepted_event_id=?,
             revision_id=?,payload_json=NULL,receipt_json=?,expects_media=? WHERE binding_id=? AND event_id=?",
    )
    .bind(state)
    .bind(reason)
    .bind(message_id)
    .bind(event_id)
    .bind(revision_id)
    .bind(serde_json::to_string(receipt).map_err(|_| StoreError::Unavailable)?)
    .bind(item.expects_media || (state == "refused" && item.has_media()?))
    .bind(binding_id)
    .bind(&item.event_id)
    .execute(&mut *tx)
    .await
    .map_err(db)?;
    Ok(())
}

async fn advance(tx: &mut SqliteConnection, binding_id: &str, sequence: &str) -> Result<()> {
    sqlx::query("UPDATE whatsapp_ingress_bindings SET settled_through=? WHERE binding_id=?")
        .bind(sequence)
        .bind(binding_id)
        .execute(tx)
        .await
        .map_err(db)?;
    Ok(())
}
