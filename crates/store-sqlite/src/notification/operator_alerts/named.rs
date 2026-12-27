//! The chat an alert names now: a row `inbox:named:<alert id>:<chat id>` beside the openings
//! (`seen`), as the last event that counted said it. Marker 1: Core starts it, 2: it is only named.
use crate::*;

type Tx<'a> = sqlx::Transaction<'a, sqlx::Sqlite>;

/// SQL: such a key. `;` is the character after `:`.
const KEY: &str = "entry_key>='inbox:named:' AND entry_key<'inbox:named;'";

pub(super) async fn write(
    tx: &mut Tx<'_>,
    owner: &str,
    alert: &str,
    chat: Option<&ConversationId>,
    name_only: bool,
    now: i64,
) -> Result<()> {
    sqlx::query(&format!(
        "DELETE FROM sidebar_read_marks WHERE owner_id=? AND {KEY} AND substr(entry_key,13,36)=?"
    ))
    .bind(owner)
    .bind(alert)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    if let Some(chat) = chat {
        sqlx::query(
            "INSERT INTO sidebar_read_marks(owner_id,entry_key,marker,updated_at_ms) VALUES(?,?,?,?)",
        )
        .bind(owner)
        .bind(format!("inbox:named:{alert}:{chat}"))
        .bind(if name_only { 2 } else { 1 })
        .bind(now)
        .execute(&mut **tx)
        .await
        .map_err(db)?;
    }
    Ok(())
}

/// The chats that are only named: (alert, chat, its name).
pub(super) async fn read(tx: &mut Tx<'_>, owner: &str) -> Result<Vec<(String, String, String)>> {
    sqlx::query_as(&format!(
        "SELECT substr(entry_key,13,36),n.conversation_id,n.name FROM sidebar_read_marks m
         JOIN conversation_directory n ON n.conversation_id=substr(m.entry_key,50)
         WHERE m.owner_id=? AND {KEY} AND m.marker=2"
    ))
    .bind(owner)
    .fetch_all(&mut **tx)
    .await
    .map_err(db)
}

/// Forgets those of alerts that no longer exist.
pub(super) async fn prune(tx: &mut Tx<'_>, owner: &str) -> Result<()> {
    sqlx::query(&format!(
        "DELETE FROM sidebar_read_marks WHERE owner_id=?1 AND {KEY}
           AND substr(entry_key,13,36) NOT IN (SELECT id FROM operator_alerts WHERE owner_id=?1)"
    ))
    .bind(owner)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}
