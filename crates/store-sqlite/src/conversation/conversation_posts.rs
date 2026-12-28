//! Conversation posts (migration 0066): assistant-side messages from outside a
//! run. Writing one records a row and nothing else: no message, event, input,
//! wake, steer or execution. The delivery adapter lists pending rows and marks
//! each delivered once its own ledger holds it.
use crate::conversation_resources::{now_ms, unavailable, ResourceError};
use crate::Store;
use orkestr_v2_contracts::{
    valid_post_key, valid_post_label, valid_post_reasoning_effort, valid_post_text,
    valid_post_token, ConversationId, ConversationPost, ConversationPostAuthor,
    ConversationPostRequest, CONVERSATION_POST_PAGE_MAX,
};
use sqlx::{sqlite::SqliteRow, Row};
use uuid::Uuid;

type Result<T> = std::result::Result<T, ResourceError>;

/// Which posts a listing returns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PostListing {
    /// Not yet delivered, oldest first (the delivery adapter).
    Pending,
    /// Created strictly after this time, oldest first.
    After(i64),
    /// The newest ones, returned oldest first (the chat view).
    Latest,
    /// Whose request key starts with this, newest first. No GLOB characters.
    Keyed(&'static str),
}

/// Whether a write created the post or found the identical earlier one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostReceipt {
    pub post: ConversationPost,
    pub created: bool,
}

/// Spoken questions and answers.
pub(crate) const VOICE_PREFIX: &str = "voice-";
pub(crate) const CAPABILITY_NOTIFY_PREFIX: &str = "cap-notify:";

const COLUMNS: &str = "id,conversation_id,request_key,author,label,provider,model,reasoning_effort,text,after_sequence,created_ms,include_needs_you_footer,delivered_ms";

fn post(row: &SqliteRow) -> Result<ConversationPost> {
    let uuid = |name: &str| {
        row.try_get::<String, _>(name)
            .ok()
            .and_then(|v| Uuid::parse_str(&v).ok())
            .ok_or(ResourceError::Unavailable)
    };
    let value = ConversationPost {
        id: uuid("id")?,
        conversation_id: ConversationId(uuid("conversation_id")?),
        request_key: row.try_get("request_key").map_err(unavailable)?,
        author: ConversationPostAuthor::parse(row.try_get("author").map_err(unavailable)?)
            .ok_or(ResourceError::Unavailable)?,
        label: row.try_get("label").map_err(unavailable)?,
        provider: row.try_get("provider").map_err(unavailable)?,
        model: row.try_get("model").map_err(unavailable)?,
        reasoning_effort: row.try_get("reasoning_effort").map_err(unavailable)?,
        include_needs_you_footer: row
            .try_get::<Option<bool>, _>("include_needs_you_footer")
            .map_err(unavailable)?
            .unwrap_or_default(),
        text: row.try_get("text").map_err(unavailable)?,
        after_sequence: row.try_get("after_sequence").map_err(unavailable)?,
        created_ms: row.try_get("created_ms").map_err(unavailable)?,
        delivered_ms: row.try_get("delivered_ms").map_err(unavailable)?,
    };
    value
        .is_valid()
        .then_some(value)
        .ok_or(ResourceError::Unavailable)
}

/// Validate and normalize a request (default label by author).
pub fn normalized(request: &ConversationPostRequest) -> Result<ConversationPostRequest> {
    let label = request
        .label
        .clone()
        .unwrap_or_else(|| request.author.default_label().to_owned());
    let valid = request.author != ConversationPostAuthor::Agent
        && (!request.include_needs_you_footer
            || request.author == ConversationPostAuthor::Coordinator)
        && valid_post_key(&request.request_key)
        && valid_post_label(&label)
        && valid_post_text(&request.text)
        && request.provider.as_deref().is_none_or(valid_post_token)
        && request.model.as_deref().is_none_or(valid_post_token)
        && valid_post_reasoning_effort(
            request.provider.as_deref(),
            request.model.as_deref(),
            request.reasoning_effort.as_deref(),
        )
        && request
            .approval
            .as_ref()
            .is_none_or(|approval| approval.is_valid(&request.text));
    if !valid {
        return Err(ResourceError::Invalid);
    }
    Ok(ConversationPostRequest {
        label: Some(label),
        ..request.clone()
    })
}

fn same(existing: &ConversationPost, request: &ConversationPostRequest) -> bool {
    existing.author == request.author
        && Some(&existing.label) == request.label.as_ref()
        && existing.text == request.text
        && existing.provider == request.provider
        && existing.model == request.model
        && existing.reasoning_effort == request.reasoning_effort
        && existing.include_needs_you_footer == request.include_needs_you_footer
}

impl Store {
    /// Record a post, or return the identical earlier one for the same
    /// `request_key`. A different body under the same key is
    /// `conversation_post_conflict`; a conversation whose WhatsApp chat was
    /// archived is `conversation_archived`. A post with an approval opens the
    /// request with it, or writes nothing.
    pub async fn create_conversation_post(
        &self,
        credential: &str,
        owner: &orkestr_v2_contracts::OwnerId,
        conversation: &ConversationId,
        request: &ConversationPostRequest,
    ) -> Result<PostReceipt> {
        let core = [
            CAPABILITY_NOTIFY_PREFIX,
            crate::ledger::WEEKLY_OVERVIEW_KEY,
            VOICE_PREFIX,
        ];
        if core.iter().any(|key| request.request_key.starts_with(key)) {
            return Err(ResourceError::Invalid);
        }
        let request = normalized(request)?;
        let mut tx = self
            .owner_scope(credential, owner, conversation, true)
            .await?;
        let receipt =
            insert_operator_or_coordinator_post(&mut tx, owner, conversation, &request, now_ms())
                .await?;
        crate::ledger::post_approval::apply(&mut tx, owner, &receipt, request.approval.as_ref())
            .await?;
        tx.commit().await.map_err(unavailable)?;
        Ok(receipt)
    }

    pub async fn conversation_posts(
        &self,
        credential: &str,
        owner: &orkestr_v2_contracts::OwnerId,
        conversation: &ConversationId,
        listing: PostListing,
        limit: u16,
    ) -> Result<Vec<ConversationPost>> {
        if !(1..=CONVERSATION_POST_PAGE_MAX).contains(&limit) {
            return Err(ResourceError::Invalid);
        }
        let mut tx = self
            .owner_scope(credential, owner, conversation, false)
            .await?;
        let base = format!(
            "SELECT rowid AS row_order,{COLUMNS} FROM conversation_posts WHERE owner_id=? AND conversation_id=?"
        );
        let query = match listing {
            PostListing::Pending => {
                format!("{base} AND delivered_ms IS NULL ORDER BY created_ms,rowid LIMIT ?")
            }
            PostListing::After(_) => {
                format!("{base} AND created_ms>? ORDER BY created_ms,rowid LIMIT ?")
            }
            PostListing::Keyed(_) => {
                format!("{base} AND request_key GLOB ?||'*' ORDER BY created_ms DESC LIMIT ?")
            }
            PostListing::Latest => format!(
                "SELECT * FROM ({base} ORDER BY created_ms DESC,rowid DESC LIMIT ?) ORDER BY created_ms,row_order"
            ),
        };
        let mut query = sqlx::query(&query)
            .bind(owner.to_string())
            .bind(conversation.to_string());
        if let PostListing::After(after) = listing {
            query = query.bind(after);
        }
        if let PostListing::Keyed(prefix) = listing {
            query = query.bind(prefix);
        }
        let rows = query
            .bind(i64::from(limit))
            .fetch_all(&mut *tx)
            .await
            .map_err(unavailable)?;
        tx.commit().await.map_err(unavailable)?;
        rows.iter().map(post).collect()
    }

    /// Mark a post as taken over by the delivery adapter. Replays keep the
    /// first time and return the same post.
    pub async fn deliver_conversation_post(
        &self,
        credential: &str,
        owner: &orkestr_v2_contracts::OwnerId,
        conversation: &ConversationId,
        id: Uuid,
    ) -> Result<ConversationPost> {
        let mut tx = self
            .owner_scope(credential, owner, conversation, true)
            .await?;
        let changed = sqlx::query("UPDATE conversation_posts SET delivered_ms=COALESCE(delivered_ms,?) WHERE owner_id=? AND conversation_id=? AND id=?")
            .bind(now_ms().max(1))
            .bind(owner.to_string())
            .bind(conversation.to_string())
            .bind(id.to_string())
            .execute(&mut *tx)
            .await
            .map_err(unavailable)?
            .rows_affected();
        if changed != 1 {
            return Err(ResourceError::NotFound);
        }
        let row = sqlx::query(&format!(
            "SELECT {COLUMNS} FROM conversation_posts WHERE id=?"
        ))
        .bind(id.to_string())
        .fetch_one(&mut *tx)
        .await
        .map_err(unavailable)?;
        let value = post(&row)?;
        tx.commit().await.map_err(unavailable)?;
        Ok(value)
    }
}

/// Insert an already validated post inside the caller's writer transaction.
pub(crate) async fn insert_operator_or_coordinator_post(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    owner: &orkestr_v2_contracts::OwnerId,
    conversation: &ConversationId,
    request: &ConversationPostRequest,
    now: i64,
) -> Result<PostReceipt> {
    let existing = sqlx::query(&format!(
        "SELECT {COLUMNS} FROM conversation_posts WHERE owner_id=? AND conversation_id=? AND request_key=?"
    ))
    .bind(owner.to_string())
    .bind(conversation.to_string())
    .bind(&request.request_key)
    .fetch_optional(&mut **tx)
    .await
    .map_err(unavailable)?;
    if let Some(row) = existing {
        let existing = post(&row)?;
        return if same(&existing, request) {
            Ok(PostReceipt {
                post: existing,
                created: false,
            })
        } else {
            Err(ResourceError::Conflict("conversation_post_conflict"))
        };
    }
    let archived =
        super::archive::archived_in(&mut *tx, &owner.to_string(), &conversation.to_string())
            .await
            .map_err(unavailable)?;
    if archived {
        return Err(ResourceError::Conflict("conversation_archived"));
    }
    let after_sequence: i64 =
        sqlx::query_scalar("SELECT sequence FROM conversations WHERE id=? AND owner_id=?")
            .bind(conversation.to_string())
            .bind(owner.to_string())
            .fetch_one(&mut **tx)
            .await
            .map_err(unavailable)?;
    let value = ConversationPost {
        id: Uuid::new_v4(),
        conversation_id: conversation.clone(),
        request_key: request.request_key.clone(),
        author: request.author,
        label: request.label.clone().unwrap_or_default(),
        provider: request.provider.clone(),
        model: request.model.clone(),
        reasoning_effort: request.reasoning_effort.clone(),
        include_needs_you_footer: request.include_needs_you_footer,
        text: request.text.clone(),
        after_sequence,
        created_ms: now.max(1),
        delivered_ms: None,
    };
    sqlx::query(&format!(
        "INSERT INTO conversation_posts(owner_id,{COLUMNS}) VALUES(?,?,?,?,?,?,?,?,?,?,?,?,?,NULL)"
    ))
    .bind(owner.to_string())
    .bind(value.id.to_string())
    .bind(conversation.to_string())
    .bind(&value.request_key)
    .bind(value.author.as_str())
    .bind(&value.label)
    .bind(&value.provider)
    .bind(&value.model)
    .bind(&value.reasoning_effort)
    .bind(&value.text)
    .bind(value.after_sequence)
    .bind(value.created_ms)
    .bind(value.include_needs_you_footer.then_some(true))
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    Ok(PostReceipt {
        post: value,
        created: true,
    })
}

/// Record the visible post and return whether this delivery is new.
pub(crate) async fn insert_core_alert_post(
    tx: &mut sqlx::Transaction<'_, sqlx::Sqlite>,
    owner: &str,
    conversation: &str,
    key: &str,
    text: &str,
    now: i64,
) -> Result<bool> {
    let result = sqlx::query(
        "INSERT INTO conversation_posts
         (id,owner_id,conversation_id,request_key,author,label,text,after_sequence,created_ms)
         SELECT ?,owner_id,id,?,'operator','Core',?,sequence,? FROM conversations
         WHERE owner_id=? AND id=? ON CONFLICT(owner_id,conversation_id,request_key) DO NOTHING",
    )
    .bind(Uuid::new_v4().to_string())
    .bind(key)
    .bind(text)
    .bind(now)
    .bind(owner)
    .bind(conversation)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    Ok(result.rows_affected() == 1)
}

#[cfg(test)]
#[path = "conversation_posts_tests.rs"]
mod tests;
