use super::*;
use orkestr_v2_contracts::capability::EventName;
use sqlx::QueryBuilder;

const ATTEMPTS: i64 = 5;
const LEASE_MS: i64 = 60_000;
const BACKOFF_MS: i64 = 5_000;

#[derive(Debug, PartialEq, Eq)]
pub struct HookDelivery {
    pub id: ClaimId,
    pub event_seq: i64,
    pub event_name: String,
    pub payload: String,
    pub attempt: i64,
    pub deadline_at_ms: i64,
}

#[derive(FromRow)]
pub(super) struct Cursor {
    pub(super) capability_seq: i64,
    pub(super) generation: String,
    owner_id: String,
    manifest: String,
    last_seq: i64,
    pub(super) event_seq: Option<i64>,
    claim_id: Option<String>,
    pub(super) lease_until_ms: Option<i64>,
    attempt: i64,
}

const SELECT: &str = "SELECT c.*,v.owner_id,v.manifest FROM capability_hook_cursors c
                      JOIN capability_versions v ON v.seq=c.capability_seq";

pub(super) async fn claimed(
    tx: &mut Transaction<'_, Sqlite>,
    id: ClaimId,
) -> Result<Option<Cursor>> {
    sqlx::query_as(&format!(
        "{SELECT} WHERE {ACTIVE} AND c.capability_seq=? AND c.generation=? AND c.claim_id=?"
    ))
    .bind(id.capability_seq)
    .bind(id.generation.to_string())
    .bind(id.attempt_id.to_string())
    .fetch_optional(&mut **tx)
    .await
    .map_err(unavailable)
}

pub(super) async fn claim(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    now: i64,
) -> Result<Vec<HookDelivery>> {
    let cursors: Vec<Cursor> = sqlx::query_as(&format!(
        "{SELECT} WHERE {ACTIVE} AND v.owner_id=?
         AND (c.lease_until_ms IS NULL OR c.lease_until_ms<=?)
         AND (c.retry_at_ms IS NULL OR c.retry_at_ms<=?)
         AND EXISTS(SELECT 1 FROM capability_events e, json_each(v.manifest,'$.subscribes') sub
           WHERE e.owner_id=v.owner_id AND e.event_name=sub.value AND e.seq>c.last_seq)
         ORDER BY c.last_seq,c.capability_seq LIMIT ?"
    ))
    .bind(owner)
    .bind(now)
    .bind(now)
    .bind(BATCH)
    .fetch_all(&mut **tx)
    .await
    .map_err(unavailable)?;
    let mut claims = Vec::new();
    for cursor in cursors {
        let manifest = manifest_of(&cursor.manifest)?;
        let manifest = manifest.v1();
        if cursor.claim_id.is_some() {
            fail(tx, &cursor, manifest, now, FailureCode::DeadlineExceeded).await?;
            continue;
        }
        let CapabilityKind::Hook { subscribes, .. } = &manifest.kind else {
            return Err(ResourceError::Unavailable);
        };
        let Some((seq, name, payload)) = next_event(tx, &cursor, subscribes).await? else {
            continue;
        };
        let attempt_id = Uuid::new_v4();
        let deadline = now.saturating_add(LEASE_MS);
        let attempt = cursor.attempt + 1;
        sqlx::query(
            "UPDATE capability_hook_cursors SET event_seq=?,claim_id=?,lease_until_ms=?,attempt=?,
             retry_at_ms=NULL WHERE capability_seq=?",
        )
        .bind(seq)
        .bind(attempt_id.to_string())
        .bind(deadline)
        .bind(attempt)
        .bind(cursor.capability_seq)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
        claims.push(HookDelivery {
            id: ClaimId {
                capability_seq: cursor.capability_seq,
                generation: parsed_uuid(&cursor.generation)?,
                attempt_id,
                kind: ClaimKind::Hook,
            },
            event_seq: seq,
            event_name: name,
            payload,
            attempt,
            deadline_at_ms: deadline,
        });
    }
    Ok(claims)
}

async fn next_event(
    tx: &mut Transaction<'_, Sqlite>,
    cursor: &Cursor,
    names: &[EventName],
) -> Result<Option<(i64, String, String)>> {
    let mut query =
        QueryBuilder::new("SELECT seq,event_name,payload FROM capability_events WHERE owner_id=");
    query
        .push_bind(&cursor.owner_id)
        .push(" AND seq>")
        .push_bind(cursor.last_seq)
        .push(" AND event_name IN (");
    let mut parameters = query.separated(", ");
    for name in names {
        parameters.push_bind(name.as_str());
    }
    query.push(") ORDER BY seq LIMIT 1");
    query
        .build_query_as()
        .fetch_optional(&mut **tx)
        .await
        .map_err(unavailable)
}

pub(super) async fn complete(
    tx: &mut Transaction<'_, Sqlite>,
    id: ClaimId,
    result: RunOutcome,
    now: i64,
) -> Result<Completion> {
    let Some(cursor) = claimed(tx, id).await? else {
        return Ok(Completion::Released);
    };
    let manifest = manifest_of(&cursor.manifest)?;
    let manifest = manifest.v1();
    if cursor.lease_until_ms.is_none_or(|at| at <= now) {
        fail(tx, &cursor, manifest, now, FailureCode::DeadlineExceeded).await?;
        return Ok(Completion::Released);
    }
    match result {
        RunOutcome::Succeeded => {
            effects::require_committed(tx, id, cursor.event_seq).await?;
            advance(tx, &cursor).await?;
            sqlx::query("UPDATE capability_versions SET last_run_at_ms=? WHERE seq=?")
                .bind(now)
                .bind(cursor.capability_seq)
                .execute(&mut **tx)
                .await
                .map_err(unavailable)?;
            alerts::resolve(tx, &cursor.owner_id, manifest, "hook_dead_letter", now).await?;
            Ok(Completion::Applied)
        }
        RunOutcome::Failed(code) => fail(tx, &cursor, manifest, now, code).await,
    }
}

async fn advance(tx: &mut Transaction<'_, Sqlite>, cursor: &Cursor) -> Result<()> {
    sqlx::query(
        "UPDATE capability_hook_cursors SET last_seq=event_seq,event_seq=NULL,claim_id=NULL,
         lease_until_ms=NULL,attempt=0,retry_at_ms=NULL WHERE capability_seq=?",
    )
    .bind(cursor.capability_seq)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    Ok(())
}

async fn fail(
    tx: &mut Transaction<'_, Sqlite>,
    cursor: &Cursor,
    manifest: &ManifestV1,
    now: i64,
    code: FailureCode,
) -> Result<Completion> {
    if cursor.attempt < ATTEMPTS {
        let retry = now.saturating_add(BACKOFF_MS << (cursor.attempt - 1));
        sqlx::query(
            "UPDATE capability_hook_cursors SET claim_id=NULL,lease_until_ms=NULL,retry_at_ms=?
             WHERE capability_seq=?",
        )
        .bind(retry)
        .bind(cursor.capability_seq)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
        return Ok(Completion::RetryAt(retry));
    }
    let seq = cursor.event_seq.ok_or(ResourceError::Unavailable)?;
    sqlx::query(
        "INSERT INTO capability_hook_failures(capability_seq,generation,event_seq,attempts,failure_code,at_ms)
         VALUES(?,?,?,?,?,?)",
    )
    .bind(cursor.capability_seq)
    .bind(&cursor.generation)
    .bind(seq)
    .bind(cursor.attempt)
    .bind(code.as_str())
    .bind(now)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    advance(tx, cursor).await?;
    let event_id = format!("{}:{seq}", cursor.generation);
    alerts::raise(
        tx,
        &cursor.owner_id,
        manifest,
        "hook_dead_letter",
        &event_id,
        "Hook delivery attempts exhausted",
        code.as_str(),
        true,
        now,
    )
    .await?;
    Ok(Completion::DeadLettered)
}
