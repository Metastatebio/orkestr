//! The chat of an alert: a row `inbox:named:<alert id>:<chat id>` beside the openings (`seen`), marker
//! 1: Core starts it, 2: it is only named. The first report that names a chat sets it. Later reports
//! change nothing until the alert is closed and opens again.
//! `inbox:since:<alert id>` has the opening number of that time. It stays when the alert gets worse,
//! which is new for the owner but no new problem for the chat.
use crate::sidebar_visibility::UNLISTED_CONVERSATIONS;
use crate::*;

type Tx<'a> = sqlx::Transaction<'a, sqlx::Sqlite>;

/// SQL: such a key. `;` is the character after `:`.
const KEY: &str = "entry_key>='inbox:named:' AND entry_key<'inbox:named;'";
/// SQL: such a key or that of its opening. The id of the alert follows.
const KEYS: &str =
    "(entry_key>='inbox:named:' AND entry_key<'inbox:named;' OR entry_key>='inbox:since:' AND entry_key<'inbox:since;')";

/// The alert opened: it has no chat yet.
pub(super) async fn forget(tx: &mut Tx<'_>, owner: &str, alert: &str) -> Result<()> {
    sqlx::query(&format!(
        "DELETE FROM sidebar_read_marks WHERE owner_id=? AND {KEYS} AND substr(entry_key,13,36)=?"
    ))
    .bind(owner)
    .bind(alert)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}

pub(super) async fn write(
    tx: &mut Tx<'_>,
    owner: &str,
    alert: &str,
    chat: &ConversationId,
    name_only: bool,
    now: i64,
) -> Result<()> {
    let first = sqlx::query(
        "INSERT INTO sidebar_read_marks(owner_id,entry_key,marker,updated_at_ms)
         VALUES(?1,'inbox:since:'||?2,coalesce((SELECT marker FROM sidebar_read_marks
           WHERE owner_id=?1 AND entry_key='inbox:open:'||?2),0),?3)
         ON CONFLICT(owner_id,entry_key) DO NOTHING",
    )
    .bind(owner)
    .bind(alert)
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    if first.rows_affected() == 0 {
        return Ok(());
    }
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
    Ok(())
}

/// The chats that are only named: (alert, chat, its name). Not one that is archived or hidden.
pub(super) async fn read(tx: &mut Tx<'_>, owner: &str) -> Result<Vec<(String, String, String)>> {
    sqlx::query_as(&format!(
        "{UNLISTED_CONVERSATIONS} SELECT substr(entry_key,13,36),n.conversation_id,n.name FROM sidebar_read_marks m
         JOIN conversation_directory n ON n.conversation_id=substr(m.entry_key,50) AND n.owner_id=m.owner_id
         WHERE m.owner_id=?1 AND {KEY} AND m.marker=2
           AND n.conversation_id NOT IN (SELECT id FROM unlisted)"
    ))
    .bind(owner)
    .fetch_all(&mut **tx)
    .await
    .map_err(db)
}

/// Every recorded chat, also an archived or restricted one: (alert, chat).
pub(crate) async fn chats(
    c: &mut sqlx::SqliteConnection,
    owner: &str,
) -> Result<Vec<(String, String)>> {
    sqlx::query_as(&format!(
        "SELECT substr(entry_key,13,36),substr(entry_key,50) FROM sidebar_read_marks
         WHERE owner_id=? AND {KEY}"
    ))
    .bind(owner)
    .fetch_all(c)
    .await
    .map_err(db)
}

/// Forgets those of alerts that no longer exist.
pub(super) async fn prune(tx: &mut Tx<'_>, owner: &str) -> Result<()> {
    sqlx::query(&format!(
        "DELETE FROM sidebar_read_marks WHERE owner_id=?1 AND {KEYS}
           AND substr(entry_key,13,36) NOT IN (SELECT id FROM operator_alerts WHERE owner_id=?1)"
    ))
    .bind(owner)
    .execute(&mut **tx)
    .await
    .map_err(db)?;
    Ok(())
}
