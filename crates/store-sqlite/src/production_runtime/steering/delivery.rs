use super::*;

fn frame_limit(delivery: &ConsumedSteering) -> usize {
    use orkestr_v2_contracts::ledger::{WorkContextState, AGENT_WORK_CONTEXT_FRAME_MAX};
    if delivery.work_context.state == WorkContextState::NotEnrolled {
        65_536
    } else {
        // Runtime validates the closed context pair and its legacy envelope
        // before any suffix. Core retains its offset and exact-turn fence.
        AGENT_WORK_CONTEXT_FRAME_MAX + 1 // actual FD write includes newline
    }
}
/// The browser session that sent the steer still holds. One that ended fences
/// the rest of the delivery, its answer included.
/// A message the run took from its queue came through no browser.
async fn signed_in(
    conn: &mut SqliteConnection,
    authority: &CodexSteeringAuthority,
    session: &str,
) -> Result<()> {
    if session.starts_with(FROM_QUEUE) {
        return Ok(());
    }
    let live: i64 = sqlx::query_scalar("SELECT count(*) FROM auth_sessions WHERE token_hash=? AND owner_id=? AND expires_at>unixepoch()")
        .bind(session)
        .bind(authority.provider.run.owner_id.to_string())
        .fetch_one(conn)
        .await
        .map_err(db)?;
    if live != 1 {
        return Err(RuntimeStoreError::Unauthorized);
    }
    Ok(())
}
async fn issued(
    store: &Store,
    conn: &mut SqliteConnection,
    reservation: &SteeringReservation,
) -> Result<sqlx::sqlite::SqliteRow> {
    current(store, conn, &reservation.authority).await?;
    let row=sqlx::query("SELECT s.*,m.text,t.native_turn_id FROM production_steering s JOIN messages m ON m.id=s.message_id JOIN production_steering_turns t ON t.run_id=s.run_id WHERE s.id=? AND s.run_id=?")
        .bind(reservation.id.to_string()).bind(reservation.authority.provider.run.run_id.to_string()).fetch_optional(&mut *conn).await.map_err(db)?.ok_or(RuntimeStoreError::NotFound)?;
    signed_in(conn, &reservation.authority, row.get("browser_token_hash")).await?;
    if row.get::<String, _>("text") != reservation.text
        || row.get::<String, _>("native_turn_id") != reservation.turn
    {
        return Err(RuntimeStoreError::Conflict);
    }
    Ok(row)
}
async fn delivery_current(
    store: &Store,
    conn: &mut SqliteConnection,
    delivery: &ConsumedSteering,
) -> Result<()> {
    let row = issued(store, conn, &delivery.reservation).await?;
    if row.get::<&str, _>("state") != "delivery_unknown"
        || row.get::<Option<String>, _>("delivery_hash")
            != Some(hash("steering-delivery-v1", &[&delivery.nonce]))
        || row.get::<i64, _>("written_bytes") != delivery.offset as i64
    {
        return Err(RuntimeStoreError::Fenced);
    }
    Ok(())
}
/// The holder of this one delivery reports its answer. It grants no write, so
/// the turn may have ended since: an answer can cross the end of its turn.
async fn answered(
    store: &Store,
    conn: &mut SqliteConnection,
    delivery: &ConsumedSteering,
) -> Result<()> {
    let context = store.context()?;
    let authority = &delivery.reservation.authority;
    let session: Option<String> = sqlx::query_scalar("SELECT browser_token_hash FROM production_steering WHERE id=? AND run_id=? AND state='delivery_unknown' AND delivery_hash=? AND written_bytes=?")
        .bind(delivery.reservation.id.to_string())
        .bind(authority.provider.run.run_id.to_string())
        .bind(hash("steering-delivery-v1", &[&delivery.nonce]))
        .bind(delivery.offset as i64)
        .fetch_optional(&mut *conn)
        .await
        .map_err(db)?;
    match session {
        Some(session)
            if context.id == authority.context && context.incarnation == authority.incarnation =>
        {
            signed_in(conn, authority, &session).await
        }
        _ => Err(RuntimeStoreError::Fenced),
    }
}
impl Store {
    /// Irreversible delivery_unknown COMMIT precedes returning any write grant.
    pub async fn consume_codex_steering(
        &self,
        reservation: SteeringReservation,
    ) -> Result<SteeringConsumption> {
        #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
        let workspace = self
            .check_binding_before_writer(&reservation.authority.provider.binding)
            .await?;
        #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
        let store = &*workspace;
        #[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
        let store = self;
        let mut tx = store.begin_writer().await?;
        let row = issued(store, &mut tx, &reservation).await?;
        if matches!(
            row.get::<&str, _>("state"),
            "delivery_unknown" | "acknowledged" | "rejected"
        ) {
            return Ok(SteeringConsumption::ReconciliationRequired);
        }
        if row.get::<&str, _>("state") != "reserved"
            || row.get::<Option<String>, _>("grant_hash")
                != Some(hash("steering-grant-v1", &[&reservation.grant]))
        {
            return Err(RuntimeStoreError::Fenced);
        }
        let run = &reservation.authority.provider.run;
        let work_context = crate::ledger::orientation::capture(
            &mut tx,
            &run.owner_id,
            &run.conversation_id,
            run.run_id.0,
            Uuid::parse_str(row.get("message_id")).map_err(db)?,
            run.role,
            false,
        )
        .await;
        let current_work = crate::ledger::orientation::current_work(&work_context);
        let nonce = secret();
        sqlx::query("UPDATE production_steering SET state='delivery_unknown',grant_hash=NULL,delivery_hash=? WHERE id=? AND state='reserved'")
            .bind(hash("steering-delivery-v1",&[&nonce])).bind(reservation.id.to_string()).execute(&mut *tx).await.map_err(db)?;
        tx.commit().await.map_err(db)?;
        Ok(SteeringConsumption::Deliver(Box::new(ConsumedSteering {
            reservation,
            current_work,
            nonce,
            offset: 0,
            poisoned: false,
            work_context,
            note: None,
            while_writing: false,
        })))
    }
    /// Bounded actual provider-FD write only; no framing queue or ACK wait.
    /// Any error/uncertain commit poisons local authority; no retry after effects.
    pub fn with_codex_steering_fence<E>(
        &self,
        delivery: &mut ConsumedSteering,
        offset: usize,
        offered: usize,
        action: impl FnOnce() -> std::result::Result<usize, E>,
    ) -> Result<std::result::Result<usize, E>> {
        let invalid = delivery.poisoned
            || offset != delivery.offset
            || offered == 0
            || offered > 16384
            || offset
                .checked_add(offered)
                .is_none_or(|n| n > frame_limit(delivery));
        delivery.poisoned = true;
        if invalid {
            return Err(RuntimeStoreError::Fenced);
        }
        let result = {
            let operation = async {
                #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
                let workspace = self
                    .check_binding_before_writer(&delivery.reservation.authority.provider.binding)
                    .await?;
                #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
                let store = &*workspace;
                #[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
                let store = self;
                let mut tx = store.begin_writer().await?;
                delivery_current(store, &mut tx, delivery).await?;
                #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
                store.workspace_effect_once()?;
                let effect = action();
                if let Ok(written) = &effect {
                    if *written > offered {
                        return Err(RuntimeStoreError::Conflict);
                    }
                    sqlx::query("UPDATE production_steering SET written_bytes=? WHERE id=? AND state='delivery_unknown'").bind((offset+written) as i64).bind(delivery.reservation.id.to_string()).execute(&mut *tx).await.map_err(db)?;
                }
                tx.commit().await.map_err(db)?;
                Ok(effect)
            };
            match tokio::runtime::Handle::try_current() {
                Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                    tokio::task::block_in_place(|| h.block_on(operation))
                }
                Ok(_) => Err(RuntimeStoreError::Unavailable),
                Err(_) => match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(h) => h.block_on(operation),
                    Err(e) => Err(db(e)),
                },
            }
        };
        if let Ok(Ok(written)) = &result {
            delivery.offset += written;
            delivery.poisoned = false;
        }
        result
    }
    /// Trusted Runtime must match actual response ID to request_id() and the
    /// same owned child. ACK is delivery evidence only, never completion/acceptance.
    /// An explicit native rejection proves the turn did not take the input: it
    /// returns to the queue in the same commit and gets a turn of its own.
    pub async fn acknowledge_codex_steering(
        &self,
        delivery: ConsumedSteering,
        frame_len: usize,
        accepted: bool,
    ) -> Result<()> {
        // Nothing written: only a refusal can be true of it.
        if delivery.poisoned
            || (frame_len == 0 && accepted)
            || frame_len > frame_limit(&delivery)
            || frame_len != delivery.offset
        {
            return Err(RuntimeStoreError::Fenced);
        }
        #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
        let workspace = self
            .check_binding_before_writer(&delivery.reservation.authority.provider.binding)
            .await?;
        #[cfg(all(target_os = "linux", target_pointer_width = "64"))]
        let store = &*workspace;
        #[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
        let store = self;
        let mut tx = store.begin_writer().await?;
        answered(store, &mut tx, &delivery).await?;
        sqlx::query(
            "UPDATE production_steering SET state=? WHERE id=? AND state='delivery_unknown'",
        )
        .bind(if accepted { "acknowledged" } else { "rejected" })
        .bind(delivery.reservation.id.to_string())
        .execute(&mut *tx)
        .await
        .map_err(db)?;
        if accepted {
            // From here on the turn can answer it (`unanswered.rs`).
            let at = now(&mut tx).await?;
            let writing = if delivery.while_writing { ":w" } else { "" };
            sqlx::query("UPDATE production_steering SET browser_token_hash=browser_token_hash||':'||?||? WHERE id=? AND substr(browser_token_hash,1,length(?))=?")
                .bind(at)
                .bind(writing)
                .bind(delivery.reservation.id.to_string())
                .bind(FROM_QUEUE)
                .bind(FROM_QUEUE)
                .execute(&mut *tx)
                .await
                .map_err(db)?;
        }
        if !accepted {
            let requeued = sqlx::query("UPDATE reasoning_inbox SET state='queued',admitted_run_id=NULL WHERE event_id=(SELECT event_id FROM production_steering WHERE id=?) AND state='consumed' AND (admitted_run_id IS NULL OR admitted_run_id=?)")
                .bind(delivery.reservation.id.to_string())
                .bind(delivery.reservation.authority.provider.run.run_id.to_string())
                .execute(&mut *tx)
                .await
                .map_err(db)?
                .rows_affected();
            if requeued != 1 {
                return Err(RuntimeStoreError::Conflict);
            }
            let event: String =
                sqlx::query_scalar("SELECT event_id FROM production_steering WHERE id=?")
                    .bind(delivery.reservation.id.to_string())
                    .fetch_one(&mut *tx)
                    .await
                    .map_err(db)?;
            waiting::hold_behind_stop(&mut tx, &event).await?;
        }
        let conversation = &delivery.reservation.authority.provider.run.conversation_id;
        self.commit_inbox(tx, conversation).await.map_err(db)
    }
}
