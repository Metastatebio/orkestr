//! Native projections and input admission for the delegated thread bridge.
use super::{
    bridge_conversations_on, journal, principal_on, Access, BridgeConversation, ChangeKind,
    Principal, THREADS,
};
use crate::{
    archived_history::{selected_mcp_source, MCP_VISIBLE_ARCHIVE},
    sidebar_visibility::UNLISTED_CONVERSATIONS,
    source::intake::{admit_with_request_source_in, queue_admitted_input, IntakeRoute},
    Store,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use orkestr_v2_contracts::{
    parse_v1_source_kind, AcceptanceStatus, ConversationId, EventId, InputAuthor, MessageId,
    MessageInput, OwnerId, Receipt,
};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use sqlx::{Row, SqliteConnection};
use uuid::Uuid;

type ToolResult<T> = Result<T, &'static str>;
const FAILED: &str = "bridge_error";
const THREAD_MISSING: &str = "bridge_thread_not_found";
const MESSAGE_MISSING: &str = "bridge_message_not_found";
const SEND_KEY: &str = "mcp:";
const HOURLY_LIMIT: i64 = 30;

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadSummary {
    pub id: String,
    pub name: String,
    pub kind: &'static str,
    pub parent_thread_id: Option<String>,
    pub updated_at: Option<String>,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct History {
    pub thread_id: String,
    pub messages: Vec<HistoryMessage>,
    pub after: String,
    pub has_more: bool,
}
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryMessage {
    pub id: String,
    pub role: &'static str,
    pub text: String,
    pub created_at: String,
    pub actor: Value,
    pub context_only: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Sent {
    pub thread_id: String,
    pub message_id: String,
    pub state: String,
    pub duplicate: bool,
}

#[derive(Debug)]
pub enum SendError {
    Code(&'static str),
    RateLimited {
        retry_after_seconds: i64,
        limit_per_hour: i64,
    },
}

impl From<&'static str> for SendError {
    fn from(code: &'static str) -> Self {
        Self::Code(code)
    }
}

pub struct SendRequest<'a> {
    pub thread_id: &'a str,
    pub request_id: &'a str,
    pub text: &'a str,
    pub deliver_to_whatsapp: bool,
}

pub(crate) fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| (c.is_whitespace() && c != '\u{0085}') || c == '\u{feff}')
}

pub fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

fn timestamp(ms: i64) -> String {
    jiff::Timestamp::from_millisecond(ms)
        .map(|t| format!("{t:.3}"))
        .unwrap_or_default()
}

async fn target(
    conn: &mut SqliteConnection,
    principal: &Principal,
    access: Access,
    id: &str,
) -> ToolResult<BridgeConversation> {
    if !identifier(id) {
        return Err(THREAD_MISSING);
    }
    bridge_conversations_on(conn, &principal.grant, access)
        .await
        .map_err(|_| FAILED)?
        .into_iter()
        .find(|thread| thread.thread_id == id)
        .ok_or(THREAD_MISSING)
}

fn send_key(agent: &str, request_id: &str, whatsapp: bool) -> String {
    let digest = Sha256::digest(request_id.as_bytes());
    format!(
        "{SEND_KEY}{agent}:{}{}",
        URL_SAFE_NO_PAD.encode(&digest[..15]),
        u8::from(whatsapp)
    )
}

fn file_send_key(agent: &str, request_id: &str) -> String {
    format!("{}f", send_key(agent, request_id, true))
}

fn send_agent(request_key: &str) -> Option<&str> {
    request_key
        .strip_prefix(SEND_KEY)
        .and_then(|rest| rest.split_once(':'))
        .map(|(agent, _)| agent)
}

fn input_state(queue: Option<&str>, run: Option<&str>) -> &'static str {
    match (queue, run) {
        (_, Some("failed" | "blocked")) => "failed",
        (_, Some("cancelled")) => "cancelled",
        (_, Some("succeeded")) => "completed",
        (_, Some("starting" | "running" | "awaiting_acceptance")) | (Some("claimed"), _) => {
            "running"
        }
        (Some("consumed"), _) => "completed",
        _ => "queued",
    }
}

const RUN_FOR_INPUT: &str = "
 LEFT JOIN production_runs r ON r.id=(
    SELECT run.id FROM production_runs run WHERE run.message_id=m.id
    AND run.owner_id=m.owner_id AND run.conversation_id=m.conversation_id
    AND run.role='deep' ORDER BY run.rowid DESC LIMIT 1
 )
 LEFT JOIN reasoning_inbox i ON i.message_id=m.id";

fn duplicate(row: &sqlx::sqlite::SqliteRow, thread: &str) -> Sent {
    let state = input_state(row.get("queue"), row.get("run"));
    Sent {
        thread_id: thread.into(),
        message_id: row.get("id"),
        state: if state == "queued" {
            "pending_delivery"
        } else {
            state
        }
        .into(),
        duplicate: true,
    }
}

/// The visible timeline of one conversation, numbered in reading order.
///
/// Without `automation` it leaves out what the system put into the chat, above
/// all the results of host tools. A note from another chat stays.
fn ordered_history(automation: bool) -> String {
    let system = if automation {
        ""
    } else {
        "AND NOT (coalesce(a.author,'')='v1_agent' AND m.request_key NOT GLOB 'mcp:*'
                    AND m.text NOT GLOB '[[]Note from thread *'
                    AND m.text NOT GLOB '[[]Chat rules v*'||char(10)||'[[]Note from thread *')"
    };
    format!(
            "WITH timeline AS (
               SELECT a.source_message_id AS id, a.text, coalesce(a.created_at,'') AS stamp,
                      a.role, a.source_kind AS source, NULL AS request_key, NULL AS agent,
                      0 AS lane, a.source_position AS position
                 FROM archived_history_messages a
                WHERE a.source_row=?5 AND {MCP_VISIBLE_ARCHIVE}
               UNION ALL
               SELECT m.id, coalesce(v.text,m.text), e.occurred_at, 'user', coalesce(a.author,'api'), m.request_key,
                      NULL, 1, e.sequence
                 FROM messages m JOIN events e ON e.message_id=m.id AND e.kind='message_accepted'
                 LEFT JOIN message_authors a ON a.message_id=m.id
                 LEFT JOIN message_revisions v ON v.id=(SELECT edit.id FROM message_revisions edit
                       WHERE edit.target_message_id=m.id AND edit.part=0 ORDER BY edit.revision DESC LIMIT 1)
                WHERE m.owner_id=?1 AND m.conversation_id=?2 AND coalesce(v.kind,'')<>'delete'
                  AND (m.request_key NOT GLOB 'mcp:*f' OR EXISTS(
                        SELECT 1 FROM reasoning_inbox i WHERE i.message_id=m.id))
                  AND NOT EXISTS(SELECT 1 FROM message_retries retry WHERE retry.retry_of=m.id)
                  {system}
               UNION ALL
               SELECT a.completion_event_id, p.text, e.occurred_at, 'assistant', NULL, NULL, NULL, 1, e.sequence
                 FROM production_acceptances a
                 JOIN events e ON e.id=a.event_id
                 {evidence}
                 JOIN production_payloads p ON p.id=(
                    SELECT payload.id FROM production_payloads payload
                    JOIN production_observations progress ON progress.event_id=payload.event_id
                    WHERE payload.run_id=r.id AND payload.owner_id=?1 AND payload.conversation_id=?2
                      AND progress.run_id=r.id AND progress.kind='progress' AND progress.run_sequence<o.run_sequence
                    ORDER BY progress.run_sequence DESC LIMIT 1)
                WHERE a.owner_id=?1 AND a.conversation_id=?2 AND p.text IS NOT NULL
               UNION ALL
               SELECT c.message_id,c.text,strftime('%Y-%m-%dT%H:%M:%fZ',c.created_at_ms/1000.0,'unixepoch'),
                      'assistant',NULL,NULL,c.agent_id,1,c.rowid
                 FROM mcp_bridge_comments c WHERE c.owner_id=?1 AND c.conversation_id=?2
             ), ordered AS (
               SELECT *,row_number() OVER (ORDER BY lane,CASE WHEN lane=0 THEN position END,
                      CASE WHEN lane=1 THEN stamp END,position,id) AS slot
                 FROM timeline WHERE lane=0 OR role<>'assistant' OR trim(text,char(32,9,10,13))<>'NO_REPLY'
             )",
            evidence=crate::production_runtime::ACCEPTED_RESULT_EVIDENCE
    )
}

/// What the thread list tells about each conversation, in the order given.
pub(super) async fn summaries_on(
    conn: &mut SqliteConnection,
    owner: &str,
    threads: Vec<BridgeConversation>,
) -> ToolResult<Vec<ThreadSummary>> {
    let mut summaries = Vec::with_capacity(threads.len());
    for thread in threads {
        let row = sqlx::query(&format!(
        "SELECT l.source_parent_thread_id,
            max(coalesce((SELECT e.occurred_at FROM events e WHERE e.owner_id=l.owner_id AND e.conversation_id=l.conversation_id ORDER BY e.sequence DESC LIMIT 1),''),
                coalesce((SELECT max(coalesce(m.updated_at,m.created_at)) FROM archived_history_sources s
                 JOIN archived_history_messages m ON m.source_row=s.row_sequence
                 WHERE s.owner_id=l.owner_id AND s.conversation_id=l.conversation_id AND s.source_thread_id=l.thread_id),''),
                coalesce((SELECT strftime('%Y-%m-%dT%H:%M:%fZ',max(c.created_at_ms)/1000.0,'unixepoch') FROM mcp_bridge_comments c
                 WHERE c.owner_id=l.owner_id AND c.conversation_id=l.conversation_id),'')
            ) AS updated
         FROM {THREADS} l WHERE l.owner_id=? AND l.conversation_id=?",
    ))
    .bind(owner)
        .bind(&thread.conversation_id)
    .fetch_one(&mut *conn).await.map_err(|_| FAILED)?;
        let parent: Option<String> = row.get("source_parent_thread_id");
        summaries.push(ThreadSummary {
            id: thread.thread_id,
            name: thread.name,
            kind: if parent.is_some() { "worker" } else { "thread" },
            parent_thread_id: parent,
            updated_at: Some(row.get::<String, _>("updated")).filter(|stamp| !stamp.is_empty()),
        });
    }
    Ok(summaries)
}

/// One page of a conversation's visible history: the newest messages, or those after `after`.
pub(super) async fn history_on(
    conn: &mut SqliteConnection,
    owner: &str,
    target: &BridgeConversation,
    after: &str,
    limit: u32,
    automation: bool,
) -> ToolResult<History> {
    let (conversation, thread) = (&target.conversation_id, target.thread_id.as_str());
    let archive = selected_mcp_source(conn, owner, conversation, thread)
        .await
        .map_err(|_| FAILED)?;
    let ordered = ordered_history(automation);
    let query = format!(
        "{ordered}
         SELECT * FROM ordered WHERE ?3='' OR slot>(SELECT min(slot) FROM ordered WHERE id=?3)
         ORDER BY CASE WHEN ?3='' THEN -slot ELSE slot END LIMIT ?4"
    );
    let mut rows = sqlx::query(&query)
        .bind(owner)
        .bind(conversation)
        .bind(after)
        .bind(limit + 1)
        .bind(archive)
        .fetch_all(&mut *conn)
        .await
        .map_err(|_| FAILED)?;
    if rows.is_empty() && !after.is_empty() {
        let exists: bool = sqlx::query_scalar(&format!(
            "{ordered} SELECT EXISTS(SELECT 1 FROM ordered WHERE id=?3)"
        ))
        .bind(owner)
        .bind(conversation)
        .bind(after)
        .bind(limit + 1)
        .bind(archive)
        .fetch_one(&mut *conn)
        .await
        .map_err(|_| FAILED)?;
        if !exists {
            return Err("bridge_history_reset_required");
        }
    }
    let has_more = !after.is_empty() && rows.len() > limit as usize;
    rows.truncate(limit as usize);
    if after.is_empty() {
        rows.reverse();
    }
    let messages: Vec<HistoryMessage> = rows.into_iter().map(|row| {
        let role = if row.get::<&str,_>("role") == "assistant" { "assistant" } else { "user" };
        let raw_source = row.get::<Option<&str>,_>("source").unwrap_or_default();
        let archived = row.get::<i64, _>("lane") == 0;
        let (source, agent) = if archived {
            let (_, source, agent) = parse_v1_source_kind(raw_source).unwrap_or_default();
            (source, agent)
        } else {
            (raw_source, row.get::<Option<&str>, _>("agent"))
        };
        let source = if archived {
            std::borrow::Cow::Owned(js_trim(source).to_lowercase())
        } else {
            std::borrow::Cow::Borrowed(source)
        };
        let request_key = row.get::<Option<&str>,_>("request_key").unwrap_or_default();
        let actor = if let Some(agent) = send_agent(request_key).or(agent) {
            json!({"kind":"delegated-agent","agentId":agent})
        } else if role == "assistant" { json!({"kind":"assistant"}) }
        else if matches!(source.as_ref(),"whatsapp_inbound"|"whatsapp"|"ui"|"webui"|"web"|"manual"|"mobile"|"telegram_inbound")
            || (!archived && matches!(source.as_ref(), "owner" | "v1_owner")) {
            json!({"kind":"human"})
        } else { json!({"kind":"automation","source":if source.is_empty() { "unknown" } else {source.as_ref()}}) };
        HistoryMessage { id:row.get("id"),role,text:row.get("text"),created_at:row.get("stamp"),actor,context_only:true }
    }).collect();
    Ok(History {
        thread_id: thread.into(),
        after: messages
            .last()
            .map(|m| m.id.as_str())
            .unwrap_or(after)
            .into(),
        messages,
        has_more,
    })
}

#[derive(Debug, sqlx::FromRow)]
pub struct WhatsAppInbound {
    pub conversation_id: String,
    pub chat_id: String,
    pub sender_id: String,
    pub provider_message_id: String,
    pub author_label: String,
    pub media_kind: Option<String>,
    pub observed_ms: i64,
    pub text: String,
}

impl Store {
    /// Whether this enabled WhatsApp account serves a group of this owner, as
    /// `mcp_whatsapp_group_messages` reads them.
    pub async fn mcp_owner_has_whatsapp(&self, owner: &str, account: &str) -> ToolResult<bool> {
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM whatsapp_ingress_bindings b
             JOIN whatsapp_transport_accounts t ON t.account_id=b.account_id
             WHERE b.owner_id=? AND b.account_id=? AND b.chat_kind='group'
               AND b.state='enabled' AND t.enabled=1)",
        )
        .bind(owner)
        .bind(account)
        .fetch_one(&self.pool)
        .await
        .map_err(|_| FAILED)
    }

    pub async fn mcp_whatsapp_group_messages(
        &self,
        owner: &str,
        account: &str,
        since: i64,
        before: i64,
    ) -> ToolResult<Vec<WhatsAppInbound>> {
        sqlx::query_as(&format!(
            "{UNLISTED_CONVERSATIONS}
             SELECT b.conversation_id,b.chat_id,e.sender_id,e.provider_message_id,e.author_label,
                    cast(e.observed_at_ms AS INTEGER) AS observed_ms,m.text,
                    (SELECT a.media_kind FROM whatsapp_ingress_media a
                       WHERE a.binding_id=e.binding_id AND a.event_id=e.event_id ORDER BY a.attachment_id LIMIT 1) AS media_kind
             FROM whatsapp_ingress_events e
             JOIN whatsapp_ingress_bindings b ON b.binding_id=e.binding_id
             JOIN whatsapp_transport_accounts t ON t.account_id=b.account_id
             JOIN messages m ON m.id=e.message_id AND m.owner_id=b.owner_id AND m.conversation_id=b.conversation_id
             JOIN {THREADS} l ON l.owner_id=b.owner_id AND l.conversation_id=b.conversation_id
             WHERE b.owner_id=?1 AND b.account_id=?2 AND b.chat_kind='group' AND b.state='enabled' AND t.enabled=1
               AND NOT EXISTS(SELECT 1 FROM unlisted WHERE id=b.conversation_id)
               AND e.state='admitted' AND e.kind='message' AND e.from_me=0 AND e.author_role='member'
               AND e.observed_at_ms BETWEEN ?3 AND ?4
             ORDER BY e.observed_at_ms DESC LIMIT 10001",
        )).bind(owner).bind(account).bind(format!("{since:019}")).bind(format!("{before:019}"))
          .fetch_all(&self.pool).await.map_err(|_|FAILED)
    }

    pub async fn mcp_thread_summaries(
        &self,
        principal: &Principal,
    ) -> ToolResult<Vec<ThreadSummary>> {
        let mut tx = self.pool.begin().await.map_err(|_| FAILED)?;
        let threads = bridge_conversations_on(&mut tx, &principal.grant, Access::Observe)
            .await
            .map_err(|_| FAILED)?;
        let mut summaries = summaries_on(&mut tx, &principal.grant.owner_id, threads).await?;
        summaries.sort_by(|left, right| right.updated_at.cmp(&left.updated_at));
        Ok(summaries)
    }

    pub async fn mcp_thread_history(
        &self,
        principal: &Principal,
        thread: &str,
        after: &str,
        limit: u32,
    ) -> ToolResult<History> {
        if !(1..=100).contains(&limit) {
            return Err("bridge_limit_invalid");
        }
        let mut tx = self.pool.begin().await.map_err(|_| FAILED)?;
        let target = target(&mut tx, principal, Access::Observe, thread).await?;
        history_on(
            &mut tx,
            &principal.grant.owner_id,
            &target,
            after,
            limit,
            true,
        )
        .await
    }

    pub async fn mcp_has_file_admission(
        &self,
        principal: &Principal,
        thread: &str,
        request: &str,
    ) -> ToolResult<bool> {
        let mut tx = self.pool.begin().await.map_err(|_| FAILED)?;
        let target = target(&mut tx, principal, Access::Message, thread).await?;
        sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM messages WHERE owner_id=? AND conversation_id=? AND request_key=?)",
        )
            .bind(&principal.grant.owner_id)
            .bind(&target.conversation_id)
            .bind(file_send_key(&principal.grant.agent_id, request))
            .fetch_one(&mut *tx)
            .await
            .map_err(|_| FAILED)
    }

    pub async fn mcp_send(
        &self,
        bearer: &str,
        resource: &str,
        request: SendRequest<'_>,
        now: i64,
    ) -> Result<Sent, SendError> {
        self.mcp_admit_send(
            bearer,
            resource,
            request,
            now,
            None::<fn(String) -> std::future::Ready<_>>,
        )
        .await
    }

    pub async fn mcp_send_file<F, Commit>(
        &self,
        bearer: &str,
        resource: &str,
        request: SendRequest<'_>,
        now: i64,
        commit: Commit,
    ) -> Result<Sent, SendError>
    where
        Commit: FnOnce(String) -> F,
        F: std::future::Future<Output = Result<(), &'static str>>,
    {
        self.mcp_admit_send(bearer, resource, request, now, Some(commit))
            .await
    }

    async fn mcp_admit_send<F, Commit>(
        &self,
        bearer: &str,
        resource: &str,
        request: SendRequest<'_>,
        now: i64,
        commit_file: Option<Commit>,
    ) -> Result<Sent, SendError>
    where
        Commit: FnOnce(String) -> F,
        F: std::future::Future<Output = Result<(), &'static str>>,
    {
        let mut tx = self
            .pool
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(|_| FAILED)?;
        let principal = principal_on(&mut tx, bearer, resource, now)
            .await
            .map_err(|_| FAILED)?
            .ok_or("bridge_grant_revoked")?;
        if !principal
            .scopes
            .iter()
            .any(|scope| scope == "threads:message")
        {
            return Err("insufficient_scope".into());
        }
        let thread = target(&mut tx, &principal, Access::Message, request.thread_id).await?;
        if commit_file.is_some() && !principal.grant.files.allows(request.thread_id) {
            return Err("bridge_files_not_granted".into());
        }
        let text = js_trim(request.text);
        if !identifier(request.request_id) {
            return Err("bridge_message_invalid".into());
        }
        let grant = principal.grant;
        let (key, alternate) = if commit_file.is_some() {
            let key = file_send_key(&grant.agent_id, request.request_id);
            (key.clone(), key)
        } else {
            if text.is_empty() || text.encode_utf16().count() > 16_000 {
                return Err("bridge_message_invalid".into());
            }
            (
                send_key(
                    &grant.agent_id,
                    request.request_id,
                    request.deliver_to_whatsapp,
                ),
                send_key(
                    &grant.agent_id,
                    request.request_id,
                    !request.deliver_to_whatsapp,
                ),
            )
        };
        let duplicate_sql = format!(
            "SELECT m.id,m.sequence,m.text,e.id AS event_id,i.state AS queue,r.state AS run
             FROM messages m JOIN events e ON e.message_id=m.id AND e.kind='message_accepted' {RUN_FOR_INPUT}
             WHERE m.owner_id=? AND m.conversation_id=? AND m.request_key IN (?,?)"
        );
        let existing = sqlx::query(&duplicate_sql)
            .bind(&grant.owner_id)
            .bind(&thread.conversation_id)
            .bind(&key)
            .bind(&alternate)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|_| FAILED)?;
        if let Some(row) = existing.as_ref() {
            if commit_file.is_none() || row.get::<Option<&str>, _>("queue").is_some() {
                return Ok(duplicate(row, request.thread_id));
            }
        } else if text.is_empty() || text.encode_utf16().count() > 16_000 {
            return Err("bridge_message_invalid".into());
        }
        let owner = OwnerId(Uuid::parse_str(&grant.owner_id).map_err(|_| FAILED)?);
        let conversation =
            ConversationId(Uuid::parse_str(&thread.conversation_id).map_err(|_| FAILED)?);
        let restricted: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM restricted_threads WHERE conversation_id=? AND enabled=1)",
        )
        .bind(&thread.conversation_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(|_| FAILED)?;
        if restricted {
            return Err(THREAD_MISSING.into());
        }
        let receipt = if let Some(row) = existing.as_ref() {
            Receipt {
                message_id: MessageId(Uuid::parse_str(row.get("id")).map_err(|_| FAILED)?),
                event_id: EventId(Uuid::parse_str(row.get("event_id")).map_err(|_| FAILED)?),
                sequence: row.get("sequence"),
                status: AcceptanceStatus::Accepted,
                disposition: None,
            }
        } else {
            let prefix = format!("{SEND_KEY}{}:", grant.agent_id);
            let (count, oldest): (i64, Option<i64>) = sqlx::query_as(
                "SELECT count(*),min(unixepoch(e.occurred_at)) FROM messages m JOIN events e ON e.message_id=m.id AND e.kind='message_accepted'
                 WHERE m.owner_id=? AND substr(m.request_key,1,?)=? AND e.occurred_at>?",
            ).bind(&grant.owner_id).bind(prefix.len() as i64).bind(prefix)
              .bind(timestamp(now - 3_600_000)).fetch_one(&mut *tx).await.map_err(|_| FAILED)?;
            if count >= HOURLY_LIMIT {
                return Err(SendError::RateLimited {
                    retry_after_seconds: (oldest.unwrap_or(now / 1000) + 3600 - now / 1000).max(1),
                    limit_per_hour: HOURLY_LIMIT,
                });
            }
            let input = MessageInput {
                client_message_id: key.clone(),
                text: text.into(),
            };
            let admitted = admit_with_request_source_in(
                &mut tx,
                &owner,
                &conversation,
                &input,
                None,
                None,
                None,
                Some(InputAuthor::V1Agent),
                None,
                None,
                false,
                if commit_file.is_some() {
                    IntakeRoute::McpFile
                } else {
                    IntakeRoute::Mcp
                },
                None,
            )
            .await
            .map_err(|_| FAILED)?;
            admitted.receipt
        };
        let id = receipt.message_id.to_string();
        if let Some(commit) = commit_file {
            // The durable receipt owns the file before the vault can publish
            // it. The absent inbox row records that delivery still needs to
            // finish, including after process death or a lost vault response.
            tx.commit().await.map_err(|_| FAILED)?;
            let admitted_text = existing
                .as_ref()
                .map_or_else(|| text.to_owned(), |row| row.get("text"));
            commit(admitted_text).await?;
            tx = self
                .pool
                .begin_with("BEGIN IMMEDIATE")
                .await
                .map_err(|_| FAILED)?;
            let queued: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM reasoning_inbox WHERE message_id=?)",
            )
            .bind(&id)
            .fetch_one(&mut *tx)
            .await
            .map_err(|_| FAILED)?;
            if queued {
                return Ok(Sent {
                    thread_id: request.thread_id.into(),
                    message_id: id,
                    state: "pending_delivery".into(),
                    duplicate: true,
                });
            }
            queue_admitted_input(&mut tx, &conversation, &receipt)
                .await
                .map_err(|_| FAILED)?;
        }
        journal::record(
            &mut tx,
            &grant.owner_id,
            request.thread_id,
            &id,
            ChangeKind::Created,
            Some(&grant.agent_id),
        )
        .await
        .map_err(|_| FAILED)?;
        if request.deliver_to_whatsapp {
            crate::whatsapp_egress::delegated::register(
                &mut tx,
                &grant.owner_id,
                &thread.conversation_id,
                &id,
                &grant.grant_id,
            )
            .await
            .map_err(|_| FAILED)?;
        }
        crate::production_runtime::enqueue_trusted_intent(
            &mut tx,
            &owner,
            &conversation,
            receipt.message_id,
            receipt.event_id,
            &key,
            format!("mcp-window:{id}"),
        )
        .await
        .map_err(|_| FAILED)?;
        self.commit_inbox(tx, &conversation)
            .await
            .map_err(|_| FAILED)?;
        self.changes.wake_acceptance();
        self.changes.wake_window_intents();
        Ok(Sent {
            thread_id: request.thread_id.into(),
            message_id: id,
            state: if existing.is_some() {
                "pending_delivery"
            } else {
                "queued"
            }
            .into(),
            duplicate: existing.is_some(),
        })
    }

    pub async fn mcp_sent_state(
        &self,
        principal: &Principal,
        thread: &str,
        message: &str,
    ) -> ToolResult<Value> {
        let mut tx = self.pool.begin().await.map_err(|_| FAILED)?;
        let target = target(&mut tx, principal, Access::Observe, thread).await?;
        let query = format!(
            "SELECT m.id,m.request_key,i.state AS queue,r.state AS run,r.id AS run_id
            FROM messages m {RUN_FOR_INPUT} WHERE m.owner_id=? AND m.conversation_id=? AND m.id=?"
        );
        let row = sqlx::query(&query)
            .bind(&principal.grant.owner_id)
            .bind(&target.conversation_id)
            .bind(message)
            .fetch_optional(&mut *tx)
            .await
            .map_err(|_| FAILED)?
            .ok_or(MESSAGE_MISSING)?;
        if send_agent(row.get("request_key")) != Some(principal.grant.agent_id.as_str()) {
            return Err(MESSAGE_MISSING);
        }
        let state = input_state(row.get("queue"), row.get("run"));
        if let Some(run) = row.get::<Option<String>, _>("run_id") {
            let query = format!(
                "SELECT a.completion_event_id, e.occurred_at, p.text FROM production_acceptances a
                 JOIN events e ON e.id=a.event_id {evidence}
                 LEFT JOIN production_payloads p ON p.id=(
                    SELECT payload.id FROM production_payloads payload
                    JOIN production_observations progress ON progress.event_id=payload.event_id
                    WHERE payload.run_id=r.id AND payload.owner_id=a.owner_id
                      AND payload.conversation_id=a.conversation_id AND progress.run_id=r.id
                      AND progress.kind='progress' AND progress.run_sequence<o.run_sequence
                    ORDER BY progress.run_sequence DESC LIMIT 1)
                  WHERE a.owner_id=? AND a.conversation_id=? AND r.id=?",
                evidence = crate::production_runtime::ACCEPTED_RESULT_EVIDENCE,
            );
            if let Some(final_reply) = sqlx::query(&query)
                .bind(&principal.grant.owner_id)
                .bind(&target.conversation_id)
                .bind(&run)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|_| FAILED)?
            {
                let text = final_reply
                    .get::<Option<String>, _>("text")
                    .unwrap_or_default();
                if js_trim(&text) == "NO_REPLY" {
                    return Ok(
                        json!({"status":"completed_without_reply","inputState":state,"reason":"no_reply"}),
                    );
                }
                if !text.is_empty() {
                    let utf16: Vec<_> = text.encode_utf16().take(16_001).collect();
                    return Ok(json!({"status":"answered","inputState":state,"reply":{
                        "messageId":final_reply.get::<String,_>("completion_event_id"),
                        "createdAt":final_reply.get::<String,_>("occurred_at"),
                        "text":String::from_utf16_lossy(&utf16[..utf16.len().min(16_000)]),
                        "truncated":utf16.len()>16_000
                    }}));
                }
            }
        }
        if matches!(state, "failed" | "cancelled") {
            // V1 reports the input's own error, or turn_failed when the turn
            // failed. Core keeps a closed failure class, never provider text.
            let class: Option<String> = match row.get::<Option<String>, _>("run_id") {
                Some(run) => sqlx::query_scalar(
                    "SELECT class FROM production_failure_classes WHERE run_id=? ORDER BY rowid DESC LIMIT 1",
                )
                .bind(run)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|_| FAILED)?,
                None => None,
            };
            let error = class.or_else(|| (state == "failed").then(|| "turn_failed".to_owned()));
            return Ok(json!({"status":"failed","inputState":state,"error":error}));
        }
        if state == "completed" && row.get::<Option<&str>, _>("run") == Some("succeeded") {
            return Ok(
                json!({"status":"completed_without_reply","inputState":state,"reason":"no_final_answer"}),
            );
        }
        Ok(
            json!({"status":"still_working","inputState":state,"hint":"Call wait_for_reply again, or subscribe to thread.message.created."}),
        )
    }

    /// The conversation's newest active Fast run: (run id, state, provider,
    /// latest model), or none while no Fast run starts or runs.
    pub async fn mcp_fast_role(
        &self,
        principal: &Principal,
        thread: &str,
    ) -> ToolResult<Option<(String, String, String, Option<String>)>> {
        let mut tx = self.pool.begin().await.map_err(|_| FAILED)?;
        let target = target(&mut tx, principal, Access::Observe, thread).await?;
        let row = sqlx::query(
            "SELECT r.id, r.state, r.provider_kind,
                (SELECT m.model FROM production_run_models m WHERE m.run_id=r.id ORDER BY m.sequence DESC LIMIT 1) AS model
             FROM production_runs r
             WHERE r.owner_id=? AND r.conversation_id=? AND r.role='fast'
               AND r.state IN ('starting','running','cancel_requested')
             ORDER BY r.rowid DESC LIMIT 1",
        )
        .bind(&principal.grant.owner_id)
        .bind(&target.conversation_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|_| FAILED)?;
        Ok(row.map(|row| {
            (
                row.get("id"),
                row.get("state"),
                row.get("provider_kind"),
                row.get("model"),
            )
        }))
    }

    pub async fn mcp_native_state(
        &self,
        principal: &Principal,
        thread: &str,
    ) -> ToolResult<(
        BridgeConversation,
        i64,
        Option<String>,
        Option<String>,
        Option<String>,
    )> {
        let mut tx = self.pool.begin().await.map_err(|_| FAILED)?;
        let target = target(&mut tx, principal, Access::Observe, thread).await?;
        let row=sqlx::query(
            "SELECT (SELECT count(*) FROM reasoning_inbox i WHERE i.conversation_id=d.conversation_id AND i.state='queued') AS queued,
                r.state,r.provider_kind, model.model
             FROM conversation_directory d LEFT JOIN production_runs r ON r.id=(
                SELECT x.id FROM production_runs x WHERE x.owner_id=d.owner_id AND x.conversation_id=d.conversation_id AND x.role='deep'
                ORDER BY CASE WHEN x.state IN ('starting','running') THEN 0 ELSE 1 END,x.rowid DESC LIMIT 1
             ) LEFT JOIN production_run_models model ON model.id=(SELECT latest.id FROM production_run_models latest WHERE latest.run_id=r.id ORDER BY latest.sequence DESC LIMIT 1)
             WHERE d.owner_id=? AND d.conversation_id=?",
        ).bind(&principal.grant.owner_id).bind(&target.conversation_id).fetch_one(&mut *tx).await.map_err(|_|FAILED)?;
        Ok((
            target,
            row.get("queued"),
            row.get("state"),
            row.get("provider_kind"),
            row.get("model"),
        ))
    }
}

#[cfg(test)]
mod plan_tests {
    use super::*;

    /// `events.message_id` is indexed only for accepted messages. Without that
    /// condition SQLite reads every event of the store once per message.
    #[tokio::test]
    async fn history_finds_each_message_event_by_index() {
        let case = crate::conversation_resources::tests_settings::Case::new().await;
        let plan: Vec<String> = sqlx::query(&format!(
            "EXPLAIN QUERY PLAN {} SELECT * FROM ordered",
            ordered_history(true)
        ))
        .fetch_all(&case.store.pool)
        .await
        .unwrap()
        .iter()
        .map(|row| row.get("detail"))
        .collect();
        assert!(
            plan.iter()
                .any(|step| step.contains("e USING INDEX message_accepted_event (message_id=?)")),
            "expected the accepted message index: {plan:?}"
        );
        assert!(
            !plan.iter().any(|step| step.starts_with("SCAN e")),
            "unexpected events scan: {plan:?}"
        );
        case.finish().await;
    }
}
