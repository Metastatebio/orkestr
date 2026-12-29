//! Which owner API messages start a turn whose answer belongs in the chat
//! although the message itself never does, from Core's own records: host tool
//! results, and notes from another thread or the operator session.
//!
//! A note came through an owner's own session as an agent's message, has the
//! note tool's request key and starts with its header. A local input came
//! through a service's session and has its own group copy. A participant's message has
//! a WhatsApp ingress record and a person as its author, whatever it says.
//!
//! A host result starts a turn whose answer belongs in the chat, while the
//! result itself never does. Core admits one only through the host tool
//! broker, and its store proves that: the broker's own service credential
//! (the owner names it at issue; a service cannot change it), the operation
//! Core itself recorded for this conversation, the agent author and the
//! fence to a run of this conversation.
use super::*;

/// The kind of the answers to host results and notes ([`parse_effect`]).
pub const HOST_RESULT_ANSWER: &str = "host_result_answer";

/// From when on such messages are answered in the chat, in milliseconds;
/// without a time none of that sort is.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AnswersSince {
    pub host_results: Option<i64>,
    pub notes: Option<i64>,
    /// The messages of connected apps, shown together with their answers.
    pub connected_apps: Option<i64>,
}

/// The binding `?3` is the only enabled chat of conversation `?2`.
pub(super) const ONLY_CHAT: &str = "EXISTS(SELECT 1 FROM whatsapp_egress_bindings b
      WHERE b.binding_id=?3 AND b.owner_id=?1 AND b.conversation_id=?2 AND b.enabled=1)
  AND NOT EXISTS(SELECT 1 FROM whatsapp_egress_bindings b
      WHERE b.binding_id!=?3 AND b.owner_id=?1 AND b.conversation_id=?2 AND b.enabled=1)";

/// Whether `text` starts with a note header, after the chat rules line the
/// note tool may put before it.
fn note(text: &str) -> bool {
    let text = match text.split_once('\n') {
        Some((line, rest)) if line.starts_with("[Chat rules ") => rest.trim_start(),
        _ => text,
    };
    ["[Note from thread ", "[Peer note pn-"]
        .iter()
        .any(|header| text.starts_with(header))
}

/// One host result or note the chat may still get an answer to.
#[derive(Clone, Debug, Eq, PartialEq, sqlx::FromRow)]
pub struct HostResult {
    pub message_id: String,
    pub admitted_ms: i64,
}

async fn host_results(
    conn: &mut sqlx::SqliteConnection,
    owner: &str,
    conversation: &str,
    binding_id: &str,
    since: AnswersSince,
) -> Result<Vec<HostResult>> {
    let mut found: Vec<HostResult> = sqlx::query_as(&format!(
        "SELECT m.id AS message_id,
                CAST(round(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER) AS admitted_ms
         FROM messages m
         JOIN events e ON e.message_id=m.id AND e.kind='message_accepted'
         JOIN message_authors a ON a.message_id=m.id AND a.author='v1_agent'
         JOIN message_request_sources s ON s.message_id=m.id AND s.owner_id=m.owner_id
          AND s.session_kind='service_browser'
         JOIN service_credentials k ON k.id=s.service_credential_id AND k.owner_id=m.owner_id
          AND k.label GLOB 'orkestr-service/root-source/*'
         JOIN managed_operations o ON o.id=substr(m.request_key,23,36)
          AND o.owner_id=m.owner_id AND o.conversation_id=m.conversation_id
          AND o.operation='root_request_submit'
         JOIN source_admission_fences f ON f.message_id=m.id
         JOIN production_runs r ON r.id=f.source_run_id AND r.owner_id=m.owner_id
          AND r.conversation_id=m.conversation_id
         WHERE m.owner_id=?1 AND m.conversation_id=?2
           AND m.request_key>='automatic-host-result-' AND m.request_key<'automatic-host-result.'
           AND unixepoch(e.occurred_at,'subsec')*1000>=?4
           AND {ONLY_CHAT}"
    ))
    .bind(owner)
    .bind(conversation)
    .bind(binding_id)
    .bind(since.host_results)
    .fetch_all(&mut *conn)
    .await
    .map_err(db)?;
    let notes: Vec<(String, i64, String)> = sqlx::query_as(&format!(
        "SELECT m.id,CAST(round(unixepoch(e.occurred_at,'subsec')*1000) AS INTEGER),m.text
         FROM messages m
         JOIN events e ON e.message_id=m.id AND e.kind='message_accepted'
         JOIN message_authors a ON a.message_id=m.id AND a.author='v1_agent'
         JOIN message_request_sources s ON s.message_id=m.id AND s.owner_id=m.owner_id
          AND s.service_credential_id IS NULL
         WHERE m.owner_id=?1 AND m.conversation_id=?2
           AND m.request_key>='peer-note-' AND m.request_key<'peer-note.'
           AND unixepoch(e.occurred_at,'subsec')*1000>=?4
           AND NOT EXISTS(SELECT 1 FROM whatsapp_ingress_events w WHERE w.message_id=m.id)
           AND {ONLY_CHAT}"
    ))
    .bind(owner)
    .bind(conversation)
    .bind(binding_id)
    .bind(since.notes)
    .fetch_all(&mut *conn)
    .await
    .map_err(db)?;
    found.extend(notes.into_iter().filter(|(_, _, text)| note(text)).map(
        |(message_id, admitted_ms, _)| HostResult {
            message_id,
            admitted_ms,
        },
    ));
    Ok(found)
}

/// The host results and notes of `conversation` whose answers `binding_id`
/// gets, however old they are.
pub(crate) async fn answered_inputs(
    conn: &mut sqlx::SqliteConnection,
    owner: &str,
    conversation: &str,
    binding_id: &str,
) -> Result<Vec<String>> {
    let since = AnswersSince {
        host_results: Some(0),
        notes: Some(0),
        connected_apps: None,
    };
    let found = host_results(conn, owner, conversation, binding_id, since).await?;
    Ok(found.into_iter().map(|input| input.message_id).collect())
}

impl Store {
    /// The host results and notes of `conversation` admitted since their
    /// start whose answers may be sent to `binding_id`. Empty unless that
    /// binding is the conversation's only enabled chat. Discovery and the
    /// send gate both decide by this one read.
    pub async fn whatsapp_host_results(
        &self,
        owner: &str,
        conversation: &str,
        binding_id: &str,
        since: AnswersSince,
    ) -> Result<Vec<HostResult>> {
        let mut conn = self.pool.acquire().await.map_err(db)?;
        host_results(&mut conn, owner, conversation, binding_id, since).await
    }

    /// Whether `message` is an input the chat is never shown: written by an
    /// agent or by Core itself.
    pub async fn whatsapp_internal_input(
        &self,
        owner: &str,
        conversation: &str,
        message: &str,
    ) -> Result<bool> {
        let input: Option<(String, Option<String>)> = sqlx::query_as(
            "SELECT m.request_key,a.author FROM messages m
             LEFT JOIN message_authors a ON a.message_id=m.id
             WHERE m.id=? AND m.owner_id=? AND m.conversation_id=?",
        )
        .bind(message)
        .bind(owner)
        .bind(conversation)
        .fetch_optional(&self.pool)
        .await
        .map_err(db)?;
        Ok(input.is_some_and(|(key, author)| {
            author.as_deref() == Some("v1_agent")
                || !matches!(crate::intake::message_origin(&key), "web" | "api")
        }))
    }

    /// Whether a part of this send's export already left Core: the rest of
    /// a message on its way is not cut off.
    pub async fn whatsapp_export_started(&self, send_id: &str) -> Result<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM whatsapp_export_parts p
               JOIN whatsapp_export_parts q ON q.plan_id=p.plan_id
               JOIN whatsapp_sends s ON s.send_id=q.send_id
             WHERE p.send_id=? AND s.state NOT IN ('queued','retry_wait','refused'))",
        )
        .bind(send_id)
        .fetch_one(&self.pool)
        .await
        .map_err(db)
    }
}
