//! Passive delegated comments and retry receipts, independent of input admission.
use super::{bridge_conversations_on, journal, principal_on, secret_hash, Access, ChangeKind};
use crate::{db, Store};
use orkestr_v2_application::{Result, StoreError};
use orkestr_v2_contracts::{ConversationId, OwnerId};
use serde::Serialize;
use sqlx::Row;
use uuid::Uuid;

pub struct CommentRequest<'a> {
    pub thread_id: &'a str,
    pub request_id: &'a str,
    pub text: &'a str,
    pub caused_by_message_id: Option<&'a str>,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CommentReceipt {
    pub message_id: String,
    pub duplicate: bool,
}

#[derive(Debug, sqlx::FromRow)]
pub struct Comment {
    pub message_id: String,
    pub agent_id: String,
    pub text: String,
    pub created_at_ms: i64,
}

#[derive(Debug)]
pub enum CommentError {
    Unauthorized,
    InsufficientScope,
    ThreadNotFound,
    Invalid,
    CauseInvalid,
    Conflict,
    Store(StoreError),
}

impl From<StoreError> for CommentError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

/// JavaScript's String.trim and length govern the V1 tool contract.
fn js_trim(text: &str) -> &str {
    text.trim_matches(|c: char| (c.is_whitespace() && c != '\u{0085}') || c == '\u{feff}')
}

fn identifier(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

impl Store {
    pub async fn mcp_bridge_comment(
        &self,
        bearer: &str,
        resource: &str,
        request: CommentRequest<'_>,
        now_ms: i64,
    ) -> std::result::Result<CommentReceipt, CommentError> {
        let mut tx = self.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
        let principal = principal_on(&mut tx, bearer, resource, now_ms)
            .await?
            .ok_or(CommentError::Unauthorized)?;
        if !principal
            .scopes
            .iter()
            .any(|scope| scope == "threads:comment")
        {
            return Err(CommentError::InsufficientScope);
        }
        let grant = principal.grant;
        let thread = bridge_conversations_on(&mut tx, &grant, Access::Reply)
            .await?
            .into_iter()
            .find(|thread| {
                thread.v1_thread_id == request.thread_id && identifier(request.thread_id)
            })
            .ok_or(CommentError::ThreadNotFound)?;
        let text = js_trim(request.text);
        let cause = request
            .caused_by_message_id
            .filter(|value| !value.is_empty());
        if text.is_empty()
            || request.text.encode_utf16().count() > 16_000
            || !identifier(request.request_id)
            || !cause.is_none_or(identifier)
        {
            return Err(CommentError::Invalid);
        }
        if let Some(cause) = cause {
            if !grant.observe.allows(request.thread_id) {
                return Err(CommentError::ThreadNotFound);
            }
            // Imported comments cannot serve as causes, even when visible in
            // history. A caller may reference a visible input or final answer.
            let visible: bool = sqlx::query_scalar(
                "SELECT EXISTS(SELECT 1 FROM archived_history_messages m
                 JOIN archived_history_sources s ON s.row_sequence=m.source_row
                 WHERE s.owner_id=?1 AND s.conversation_id=?2 AND m.source_message_id=?3
                   AND coalesce(m.source_kind,'')<>'thread_bridge_agent'
                   AND (m.role IN ('owner','user') OR (m.role='assistant'
                        AND coalesce(nullif(m.state,''),'completed')='completed'
                        AND coalesce(nullif(m.phase,''),'final_answer')='final_answer'
                        AND trim(m.text,char(32,9,10,13))<>'NO_REPLY')))
                 OR EXISTS(SELECT 1 FROM messages WHERE owner_id=?1 AND conversation_id=?2 AND id=?3
                     AND NOT EXISTS(SELECT 1 FROM message_revisions WHERE target_message_id=?3 AND kind='delete' AND part=0))",
            )
            .bind(&grant.owner_id)
            .bind(&thread.conversation_id)
            .bind(cause)
            .fetch_one(&mut *tx)
            .await
            .map_err(db)?;
            if !visible {
                let owner =
                    OwnerId(Uuid::parse_str(&grant.owner_id).map_err(|_| StoreError::Invalid)?);
                let conversation = ConversationId(
                    Uuid::parse_str(&thread.conversation_id).map_err(|_| StoreError::Invalid)?,
                );
                let final_answer = crate::production_runtime::accepted_quote(
                    &mut tx,
                    &owner,
                    &conversation,
                    cause,
                )
                .await
                .map_err(db)?
                .flatten();
                if final_answer
                    .is_none_or(|text| js_trim(&text).is_empty() || js_trim(&text) == "NO_REPLY")
                {
                    return Err(CommentError::CauseInvalid);
                }
            }
        }

        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct Payload<'a> {
            text: &'a str,
            caused_by_message_id: Option<&'a str>,
        }
        let hash = secret_hash(
            &serde_json::to_string(&Payload {
                text,
                caused_by_message_id: cause,
            })
            .map_err(|_| StoreError::Invalid)?,
        );
        let existing = sqlx::query(
            "SELECT message_id,request_hash FROM mcp_bridge_comments
             WHERE owner_id=? AND conversation_id=? AND agent_id=? AND grant_id=? AND request_id=?",
        )
        .bind(&grant.owner_id)
        .bind(&thread.conversation_id)
        .bind(&grant.agent_id)
        .bind(&grant.grant_id)
        .bind(request.request_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db)?;
        if let Some(existing) = existing {
            if existing.get::<&str, _>("request_hash") != hash {
                return Err(CommentError::Conflict);
            }
            return Ok(CommentReceipt {
                message_id: existing.get("message_id"),
                duplicate: true,
            });
        }
        let id = Uuid::new_v4().to_string();
        sqlx::query(
            "INSERT INTO mcp_bridge_comments(message_id,owner_id,conversation_id,agent_id,
             grant_id,request_id,request_hash,text,caused_by_message_id,created_at_ms)
             VALUES (?,?,?,?,?,?,?,?,?,?)",
        )
        .bind(&id)
        .bind(&grant.owner_id)
        .bind(&thread.conversation_id)
        .bind(&grant.agent_id)
        .bind(&grant.grant_id)
        .bind(request.request_id)
        .bind(hash)
        .bind(text)
        .bind(cause)
        .bind(now_ms)
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        if text != "NO_REPLY" {
            journal::record(
                &mut tx,
                &grant.owner_id,
                request.thread_id,
                &id,
                ChangeKind::Created,
                Some(&grant.agent_id),
            )
            .await?;
        }
        tx.commit().await.map_err(db)?;
        Ok(CommentReceipt {
            message_id: id,
            duplicate: false,
        })
    }

    pub async fn mcp_bridge_comments(
        &self,
        owner: &str,
        conversation: &str,
    ) -> Result<Vec<Comment>> {
        sqlx::query_as(
            "SELECT message_id,agent_id,text,created_at_ms FROM mcp_bridge_comments
             WHERE owner_id=? AND conversation_id=? ORDER BY created_at_ms,message_id",
        )
        .bind(owner)
        .bind(conversation)
        .fetch_all(&self.pool)
        .await
        .map_err(db)
    }
}
