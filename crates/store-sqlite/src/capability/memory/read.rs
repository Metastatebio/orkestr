use super::*;
use sqlx::sqlite::SqliteRow;

pub(super) async fn record(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &OwnerId,
    id: Uuid,
) -> Result<MemoryRecord> {
    let row = sqlx::query("SELECT * FROM memory_records WHERE id=? AND owner_id=?")
        .bind(id.to_string())
        .bind(owner.to_string())
        .fetch_optional(&mut **tx)
        .await
        .map_err(db)?
        .ok_or(MemoryError::NotFound)?;
    decode(row)
}
fn decode(row: SqliteRow) -> Result<MemoryRecord> {
    let candidate: MemoryCandidate = serde_json::from_str(row.get("candidate_json")).map_err(db)?;
    let trust = match row.get::<&str, _>("trust") {
        "owner_authored" => MemoryTrust::OwnerAuthored,
        "owner_confirmed" => MemoryTrust::OwnerConfirmed,
        _ => return Err(MemoryError::Unavailable),
    };
    let owner_id = OwnerId(row.get::<String, _>("owner_id").parse().map_err(db)?);
    let mut operation = MemoryOperation::Create {
        candidate: candidate.clone(),
    };
    validation::normalize(&mut operation).map_err(|_| MemoryError::Unavailable)?;
    if operation
        != (MemoryOperation::Create {
            candidate: candidate.clone(),
        })
        || (trust == MemoryTrust::OwnerAuthored
            && (candidate.source.kind != MemorySourceKind::Owner
                || candidate.source.actor_id != owner_id.to_string()))
    {
        return Err(MemoryError::Unavailable);
    }
    let project: Option<String> = row.get("project_id");
    let expected = match &candidate.scope {
        MemoryScope::Owner => None,
        MemoryScope::Project { project_id } => Some(project_id.to_string()),
    };
    if project != expected {
        return Err(MemoryError::Unavailable);
    }
    Ok(MemoryRecord {
        memory_id: row.get::<String, _>("id").parse().map_err(db)?,
        owner_id,
        revision: row.get::<i64, _>("revision") as u64,
        candidate,
        trust,
        consented_at_ms: row.get("consented_at_ms"),
        updated_at_ms: row.get("updated_at_ms"),
    })
}
impl Store {
    /// Export is complete or fails at the owner bound; it never silently truncates.
    pub async fn export_memories_authenticated(
        &self,
        credential: &str,
    ) -> Result<Vec<MemoryRecord>> {
        let (mut tx, owner) = self.memory_transaction(credential, false, true).await?;
        let rows=sqlx::query("SELECT * FROM memory_records WHERE owner_id=? ORDER BY updated_at_ms DESC,id LIMIT 5001")
            .bind(owner.to_string()).fetch_all(&mut *tx).await.map_err(db)?;
        if rows.len() > 5000 {
            return Err(MemoryError::Limit);
        }
        let records = rows.into_iter().map(decode).collect::<Result<Vec<_>>>()?;
        tx.commit().await.map_err(db)?;
        Ok(records)
    }
    /// Literal Unicode lowercase substring matching; never reads source bodies.
    pub async fn retrieve_memories_authenticated(
        &self,
        credential: &str,
        query: &MemoryQuery,
    ) -> Result<Vec<MemoryRecord>> {
        let (mut tx, owner) = self.memory_transaction(credential, false, true).await?;
        if query.limit == 0 || query.limit > 100 || query.query.len() > 256 {
            return Err(MemoryError::Invalid);
        }
        if let Some(project) = &query.project_id {
            validation::project(&mut tx, &owner, project).await?;
        }
        let project = query.project_id.as_ref().map(ToString::to_string);
        let rows=sqlx::query("SELECT * FROM memory_records WHERE owner_id=? AND (project_id IS NULL OR project_id=?) ORDER BY (project_id IS NOT NULL) DESC,updated_at_ms DESC,id LIMIT 5001")
            .bind(owner.to_string()).bind(project).fetch_all(&mut *tx).await.map_err(db)?;
        if rows.len() > 5000 {
            return Err(MemoryError::Limit);
        }
        let query_text = query.query.trim().to_lowercase();
        let mut records = Vec::new();
        for row in rows {
            let record = decode(row)?;
            // Match structured content values, not JSON keys or provenance.
            let value = serde_json::to_value(&record.candidate.content).map_err(db)?;
            let matches = query_text.is_empty()
                || value
                    .as_object()
                    .ok_or(MemoryError::Unavailable)?
                    .iter()
                    .filter(|(key, _)| key.as_str() != "category")
                    .filter_map(|(_, value)| value.as_str())
                    .any(|text| text.to_lowercase().contains(&query_text));
            if matches && records.len() < query.limit as usize {
                records.push(record);
            }
        }
        tx.commit().await.map_err(db)?;
        Ok(records)
    }
}
