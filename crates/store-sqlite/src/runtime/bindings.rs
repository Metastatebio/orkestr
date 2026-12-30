use super::*;

pub(super) async fn ensure(
    store: &Store,
    owner: &OwnerId,
    conversation: &ConversationId,
) -> Result<RoleBindings> {
    let mut tx = store.pool.begin_with("BEGIN IMMEDIATE").await.map_err(db)?;
    store.check_context_in(&mut tx, owner).await?;
    scope(&mut tx, owner, conversation).await?;
    let mut records = Vec::new();
    // Historical unit fixtures run pre-80 schemas; production always migrates.
    #[cfg(test)]
    let canonical = if sqlx::query_scalar::<_, i64>(
        "SELECT count(*) FROM pragma_table_info('session_bindings') WHERE name='fast_slot'",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(db)?
        == 0
    {
        ""
    } else {
        " AND fast_slot=0"
    };
    #[cfg(not(test))]
    let canonical = " AND fast_slot=0";
    // Only the canonical Deep lineage (slot 0); a read-only parallel slot
    // never becomes the conversation's Deep binding. Fast rows are always
    // Deep slot 0 (schema CHECK).
    let deep = if crate::production_runtime::parallel_deep::present(&mut tx).await? {
        " AND deep_slot=0"
    } else {
        ""
    };
    for role in ["fast", "deep"] {
        // Only the canonical slot-0 lineage; auxiliary window slots never
        // become a conversation's Fast binding.
        let existing = sqlx::query(&format!("SELECT * FROM session_bindings WHERE owner_id=? AND conversation_id=? AND role=? AND state <> 'retired'{canonical}{deep}"))
            .bind(owner.to_string()).bind(conversation.to_string()).bind(role)
            .fetch_optional(&mut *tx).await.map_err(db)?;
        let row = match existing {
            Some(row) => row,
            None => sqlx::query("INSERT INTO session_bindings(id,owner_id,conversation_id,role) VALUES (?,?,?,?) RETURNING *")
                .bind(Uuid::new_v4().to_string()).bind(owner.to_string()).bind(conversation.to_string()).bind(role)
                .fetch_one(&mut *tx).await.map_err(db)?,
        };
        records.push(binding(&row)?);
    }
    let deep = records.pop().ok_or(RuntimeStoreError::Unavailable)?;
    let fast = records.pop().ok_or(RuntimeStoreError::Unavailable)?;
    tx.commit().await.map_err(db)?;
    Ok(RoleBindings { fast, deep })
}
