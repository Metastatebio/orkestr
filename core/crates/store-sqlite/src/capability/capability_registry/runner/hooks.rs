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
    shadow: bool,
    #[sqlx(default)]
    target: Option<String>,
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
        "{SELECT} WHERE {ACTIVE} AND c.capability_seq=? AND c.generation=? AND c.claim_id=? AND c.shadow=?"
    ))
    .bind(id.capability_seq)
    .bind(id.generation.to_string())
    .bind(id.attempt_id.to_string())
    .bind(id.shadow)
    .fetch_optional(&mut **tx)
    .await
    .map_err(unavailable)
}

pub(super) async fn reap(
    store: &Store,
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    now: i64,
    qualified: &str,
) -> Result<()> {
    let cursors: Vec<Cursor> = sqlx::query_as(&format!(
        "SELECT c.*,v.owner_id,v.manifest,json_extract(q.value,'$.target') target
         FROM capability_hook_cursors c JOIN capability_versions v ON v.seq=c.capability_seq
         {QUALIFIED} WHERE {ACTIVE} AND v.owner_id=?2 AND c.shadow=0 AND (c.lease_until_ms<=?3 OR (
            c.retry_at_ms<=?4 AND EXISTS(
              SELECT 1 FROM capability_effects e
              WHERE e.effect_key=printf('%d:%s:%d',c.capability_seq,c.generation,c.event_seq)
                AND e.unconfirmed_at_ms IS NULL AND e.shadow=0)))
         ORDER BY coalesce(c.lease_until_ms,c.retry_at_ms),c.capability_seq LIMIT ?5"
    ))
    .bind(qualified)
    .bind(owner)
    .bind(now)
    .bind(now.saturating_sub(EFFECT_REPLAY_GRACE_MS))
    .bind(BATCH)
    .fetch_all(&mut **tx)
    .await
    .map_err(unavailable)?;
    for cursor in cursors {
        let manifest = manifest_of(&cursor.manifest)?;
        if cursor.lease_until_ms.is_some() {
            expire(store, tx, &cursor, manifest.v1(), now).await?;
        } else if !reconcile_receipt(store, tx, &cursor, manifest.v1(), now).await? {
            exhaust(
                store,
                tx,
                &cursor,
                manifest.v1(),
                now,
                FailureCode::EffectUnconfirmed,
            )
            .await?;
        }
    }
    Ok(())
}

pub(super) async fn claim(
    store: &Store,
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    now: i64,
    shadow: bool,
    qualified: &str,
) -> Result<Vec<HookDelivery>> {
    let cursors: Vec<Cursor> = sqlx::query_as(&format!(
        "SELECT c.*,v.owner_id,v.manifest,json_extract(q.value,'$.target') target
         FROM capability_hook_cursors c JOIN capability_versions v ON v.seq=c.capability_seq
         {OPTIONAL_QUALIFIED} WHERE {ACTIVE} AND v.owner_id=?2
         AND c.shadow=?3 AND (c.shadow=1 OR q.key IS NOT NULL)
         AND (c.lease_until_ms IS NULL OR c.lease_until_ms<=?4)
         AND (c.retry_at_ms IS NULL OR c.retry_at_ms<=?4)
         AND EXISTS(SELECT 1 FROM capability_events e, json_each(v.manifest,'$.subscribes') sub
           WHERE e.owner_id=v.owner_id AND e.event_name=sub.value AND e.seq>c.last_seq)
         ORDER BY c.last_seq,c.capability_seq LIMIT ?5"
    ))
    .bind(qualified)
    .bind(owner)
    .bind(shadow)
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
            expire(store, tx, &cursor, manifest, now).await?;
            continue;
        }
        if reconcile_receipt(store, tx, &cursor, manifest, now).await? {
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
             retry_at_ms=NULL WHERE capability_seq=? AND generation=?",
        )
        .bind(seq)
        .bind(attempt_id.to_string())
        .bind(deadline)
        .bind(attempt)
        .bind(cursor.capability_seq)
        .bind(&cursor.generation)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
        claims.push(HookDelivery {
            id: ClaimId {
                capability_seq: cursor.capability_seq,
                generation: parsed_uuid(&cursor.generation)?,
                attempt_id,
                kind: ClaimKind::Hook,
                shadow,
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
    store: &Store,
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
        expire(store, tx, &cursor, manifest, now).await?;
        return Ok(Completion::Released);
    }
    match result {
        RunOutcome::Succeeded => {
            effects::require_committed(tx, id, cursor.event_seq).await?;
            succeed(tx, &cursor, manifest, now).await?;
            Ok(Completion::Applied)
        }
        RunOutcome::Failed(code) => fail(store, tx, &cursor, manifest, now, code).await,
    }
}

async fn expire(
    store: &Store,
    tx: &mut Transaction<'_, Sqlite>,
    cursor: &Cursor,
    manifest: &ManifestV1,
    now: i64,
) -> Result<()> {
    if !reconcile_receipt(store, tx, cursor, manifest, now).await? {
        fail(
            store,
            tx,
            cursor,
            manifest,
            now,
            FailureCode::DeadlineExceeded,
        )
        .await?;
    }
    Ok(())
}

async fn reconcile_receipt(
    store: &Store,
    tx: &mut Transaction<'_, Sqlite>,
    cursor: &Cursor,
    manifest: &ManifestV1,
    now: i64,
) -> Result<bool> {
    let Some(slot) = cursor.event_seq.filter(|_| !cursor.shadow) else {
        return Ok(false);
    };
    match effects::receipt(tx, cursor.capability_seq, &cursor.generation, slot).await? {
        effects::Receipt::Committed(at) => succeed(tx, cursor, manifest, at).await?,
        effects::Receipt::Prepared(target)
            if cursor.target.as_ref().is_some_and(|id| id != &target) =>
        {
            exhaust(store, tx, cursor, manifest, now, FailureCode::TargetChanged).await?;
        }
        effects::Receipt::Unconfirmed => {
            exhaust(
                store,
                tx,
                cursor,
                manifest,
                now,
                FailureCode::EffectUnconfirmed,
            )
            .await?;
        }
        _ => return Ok(false),
    }
    Ok(true)
}

async fn succeed(
    tx: &mut Transaction<'_, Sqlite>,
    cursor: &Cursor,
    manifest: &ManifestV1,
    now: i64,
) -> Result<()> {
    advance(tx, cursor).await?;
    if !cursor.shadow {
        record_last_run(tx, cursor.capability_seq, now).await?;
        alerts::resolve(tx, &cursor.owner_id, manifest, "hook_dead_letter", now).await?;
    }
    Ok(())
}

async fn advance(tx: &mut Transaction<'_, Sqlite>, cursor: &Cursor) -> Result<()> {
    sqlx::query(
        "UPDATE capability_hook_cursors SET last_seq=event_seq,event_seq=NULL,claim_id=NULL,
         lease_until_ms=NULL,attempt=0,retry_at_ms=NULL WHERE capability_seq=? AND generation=?",
    )
    .bind(cursor.capability_seq)
    .bind(&cursor.generation)
    .execute(&mut **tx)
    .await
    .map_err(unavailable)?;
    Ok(())
}

async fn fail(
    store: &Store,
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
             WHERE capability_seq=? AND generation=?",
        )
        .bind(retry)
        .bind(cursor.capability_seq)
        .bind(&cursor.generation)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
        return Ok(Completion::RetryAt(retry));
    }
    exhaust(store, tx, cursor, manifest, now, code).await
}

async fn exhaust(
    store: &Store,
    tx: &mut Transaction<'_, Sqlite>,
    cursor: &Cursor,
    manifest: &ManifestV1,
    now: i64,
    code: FailureCode,
) -> Result<Completion> {
    let seq = cursor.event_seq.ok_or(ResourceError::Unavailable)?;
    let status = effects::terminal_receipt(
        store,
        tx,
        cursor.capability_seq,
        &cursor.generation,
        seq,
        cursor.shadow,
        now,
    )
    .await?;
    if let effects::Receipt::Committed(at) = status {
        succeed(tx, cursor, manifest, at).await?;
        return Ok(Completion::Applied);
    }
    let uncertain = matches!(status, effects::Receipt::Unconfirmed);
    effects::abandon(tx, cursor.capability_seq, &cursor.generation, seq, now).await?;
    if !uncertain {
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
    }
    advance(tx, cursor).await?;
    let event_id = format!("{}:{seq}", cursor.generation);
    alerts::raise(
        tx,
        &cursor.owner_id,
        cursor.capability_seq,
        manifest,
        alerts::Incident {
            name: if uncertain {
                "effect_unconfirmed"
            } else {
                "hook_dead_letter"
            },
            id: &event_id,
            summary: if uncertain {
                "Core could not confirm the target receipt"
            } else {
                "Hook delivery attempts exhausted"
            },
            detail: if uncertain {
                FailureCode::EffectUnconfirmed.as_str()
            } else {
                code.as_str()
            },
            urgent: true,
        },
        cursor.shadow,
        now,
    )
    .await?;
    Ok(if uncertain {
        Completion::EffectUnconfirmed
    } else {
        Completion::DeadLettered
    })
}
