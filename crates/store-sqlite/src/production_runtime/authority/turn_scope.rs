//! What every per-conversation grant checks before it lets a running turn act.
use super::*;
use crate::ResourceError;
use orkestr_v2_contracts::ConversationId;

type R<T> = std::result::Result<T, ResourceError>;

fn unavailable(error: impl std::any::Any) -> ResourceError {
    crate::store_diagnostics::unavailable(&error, concat!(module_path!(), "::unavailable"));
    ResourceError::Unavailable
}
/// Bounded single-line label for composed texts.
fn label(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| if c.is_control() || c == '"' { ' ' } else { c })
        .collect();
    let mut out: String = clean.trim().chars().take(80).collect();
    if out.is_empty() {
        out.push_str("Assistant");
    }
    out
}

pub(super) async fn name(tx: &mut SqliteConnection, conversation: &str) -> R<String> {
    let value: Option<String> =
        sqlx::query_scalar("SELECT name FROM conversation_directory WHERE conversation_id=?")
            .bind(conversation)
            .fetch_optional(tx)
            .await
            .map_err(unavailable)?;
    Ok(label(value.as_deref().unwrap_or("Assistant")))
}

/// The conversation's dispatched Deep run: `(run, input message)`.
pub(super) async fn running_deep(
    tx: &mut SqliteConnection,
    owner: &OwnerId,
    conversation: &ConversationId,
) -> R<Option<(String, String)>> {
    // Only the canonical lineage asks; a read-only parallel run never does.
    let canonical = if crate::production_runtime::parallel_deep::present(&mut *tx)
        .await
        .map_err(|_| ResourceError::Unavailable)?
    {
        format!(
            " AND {}",
            crate::production_runtime::parallel_deep::canonical_run("production_runs")
        )
    } else {
        String::new()
    };
    let row = sqlx::query(&format!("SELECT id,message_id FROM production_runs WHERE owner_id=? AND conversation_id=? AND role='deep' AND state IN ('starting','running') AND dispatch_state='delivery_unknown'{canonical} ORDER BY rowid DESC LIMIT 1"))
        .bind(owner.to_string()).bind(conversation.to_string())
        .fetch_optional(tx).await.map_err(unavailable)?;
    Ok(row.map(|r| (r.get("id"), r.get("message_id"))))
}

pub(crate) async fn unavailable_conversation(
    tx: &mut SqliteConnection,
    owner: &OwnerId,
    conversation: &str,
) -> R<bool> {
    let n: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM restricted_threads WHERE conversation_id=?1 AND enabled=1",
    )
    .bind(conversation)
    .fetch_one(&mut *tx)
    .await
    .map_err(unavailable)?;
    Ok(n != 0
        || crate::conversation::archive::archived_in(tx, &owner.to_string(), conversation)
            .await
            .map_err(unavailable)?)
}
