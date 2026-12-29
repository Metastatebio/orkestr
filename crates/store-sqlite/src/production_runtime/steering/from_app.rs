//! What the owner sent to the running task in the app, when the window of that
//! task ends and nothing ever confirmed that the task read it.
//!
//! Core consumed the message when it admitted it (`admission.rs`), and no
//! window lists it. So it goes back in line here, as the messages from the chat
//! do (`waiting.rs`), if not one byte of it was written. One that was written
//! may have been read: it is not run a second time, and the owner is told.
//!
//! A Stop whose boundary is already written holds the message; after a release
//! cut the pass over its holds lets it go (`cut_release.rs`). A platform cut
//! writes its boundary later in the same commit and only for inputs of the
//! window, so there the message is back in line at once.
use super::unanswered::wait_again;
use super::*;
use crate::production_runtime::execution_window::{keep_order, requeue_unheld};

/// Request key prefix of the line about a message nothing confirmed.
const UNCONFIRMED_POST: &str = "steer-unconfirmed:";
/// It names no words of the message: the chat may have other people in it.
const UNCONFIRMED: &str = "The running task may not have read the message you sent to it in the Orkestr app: it ended without confirming it. If its reply does not cover the message, send it again.";

/// Settle such messages of the ending `window` in its closing commit.
pub(super) async fn settle(tx: &mut SqliteConnection, window: &Uuid) -> Result<()> {
    let open: Vec<(String, String, String, String, bool)> = sqlx::query_as(
        "SELECT s.id,s.event_id,s.owner_id,s.conversation_id,s.state='delivery_unknown' AND s.written_bytes>0
          FROM execution_window_inputs wi JOIN production_runs r ON r.event_id=wi.event_id
          JOIN production_steering s ON s.run_id=r.id
          JOIN reasoning_inbox i ON i.event_id=s.event_id AND i.state='consumed'
         WHERE wi.window_id=? AND substr(s.browser_token_hash,1,length(?))!=? AND s.state IN ('reserved','delivery_unknown')
         ORDER BY s.scope_sequence",
    )
    .bind(window.to_string())
    .bind(FROM_QUEUE)
    .bind(FROM_QUEUE)
    .fetch_all(&mut *tx)
    .await
    .map_err(db)?;
    for (id, event, owner, conversation, written) in open {
        if written {
            let at = now(tx).await?;
            crate::conversation_posts::insert_core_alert_post(
                tx,
                &owner,
                &conversation,
                &format!("{UNCONFIRMED_POST}{id}"),
                UNCONFIRMED,
                at,
            )
            .await
            .map_err(|_| RuntimeStoreError::Unavailable)?;
            continue;
        }
        // A reserved one has no delivery yet; its grant ends with it.
        sqlx::query("UPDATE production_steering SET state='rejected',delivery_hash=coalesce(delivery_hash,grant_hash),grant_hash=NULL WHERE id=?")
            .bind(&id)
            .execute(&mut *tx)
            .await
            .map_err(db)?;
        wait_again(tx, &event).await?;
        // Held behind the owner's Stop, it gets no window.
        if requeue_unheld(tx, &event).await? {
            keep_order(tx, &conversation).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "from_app_tests.rs"]
mod tests;
