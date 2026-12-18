use super::*;
use crate::operator_alerts::record_core_alert;
use orkestr_v2_contracts::operator_alerts::{AlertEvent, Severity};

pub(super) enum Destination<'a> {
    OwnerThread(&'a str),
    OwnerDigest,
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn raise(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    manifest: &ManifestV1,
    name: &str,
    id: &str,
    summary: &str,
    detail: &str,
    urgent: bool,
    now: i64,
) -> Result<()> {
    let dest = if urgent {
        Destination::OwnerThread(manifest.owner.thread.as_str())
    } else {
        Destination::OwnerDigest
    };
    let default = manifest.alert_route.default;
    let severity = match (urgent, default) {
        (true, Severity::Info | Severity::Ok) => Severity::Warn,
        (false, Severity::Ok) => Severity::Info,
        (_, severity) => severity,
    };
    let event = AlertEvent {
        source: format!("capability:{}", manifest.id.as_str()),
        name: name.into(),
        event_id: id.into(),
        severity,
        action_item: urgent,
        case_id: None,
        title: format!("{} · {summary}", manifest.id.as_str()),
        what: Some(detail.into()),
        impact: None,
        action: None,
        link: None,
        occurred_at: Some(now),
        first_seen: None,
    };
    if record_core_alert(tx, owner, &event, now)
        .await
        .map_err(unavailable)?
    {
        if let Destination::OwnerThread(thread) = dest {
            let key = crate::digest(&format!("{owner}/{}:{name}:{id}", event.source));
            sqlx::query(
                "INSERT INTO capability_thread_alerts(delivery_key,owner_id,thread,text,at_ms)
                 VALUES(?,?,?,?,?) ON CONFLICT(delivery_key) DO NOTHING",
            )
            .bind(format!("cap-alert:{key}"))
            .bind(owner)
            .bind(thread)
            .bind(format!("{}\n{}", event.title, detail))
            .bind(now)
            .execute(&mut **tx)
            .await
            .map_err(unavailable)?;
        }
    }
    Ok(())
}

pub(super) async fn dispatch(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    now: i64,
) -> Result<()> {
    // A native conversation ID wins over an alias. An alias must resolve
    // unambiguously to an active conversation owned by this account.
    let deliveries: Vec<(String, String, String)> = sqlx::query_as(
        "WITH links AS (
           SELECT owner_id,source_thread_id AS thread,conversation_id FROM conversation_lineage WHERE owner_id=?1
           UNION
           SELECT owner_id,source_thread_id,conversation_id FROM archived_history_sources WHERE owner_id=?1
           UNION
           SELECT owner_id,v1_thread_id,conversation_id FROM whatsapp_chat_provisions WHERE owner_id=?1 AND archived=0
         )
         SELECT a.delivery_key,a.text,c.id FROM capability_thread_alerts a
         JOIN conversations c ON c.owner_id=a.owner_id AND c.id=coalesce(
           (SELECT direct.id FROM conversations direct WHERE direct.owner_id=a.owner_id AND direct.id=substr(a.thread,8)),
           (SELECT min(link.conversation_id) FROM links link
            WHERE link.owner_id=a.owner_id AND link.thread=substr(a.thread,8)
            HAVING count(*)=1))
         WHERE a.owner_id=?1 AND NOT EXISTS(SELECT 1 FROM whatsapp_chat_provisions w
           WHERE w.owner_id=a.owner_id AND w.conversation_id=c.id AND w.archived=1)
         ORDER BY a.at_ms,a.delivery_key LIMIT ?2",
    )
    .bind(owner)
    .bind(BATCH)
    .fetch_all(&mut **tx)
    .await
    .map_err(unavailable)?;
    for (key, text, conversation) in deliveries {
        crate::conversation_posts::insert_core_alert_post(
            tx,
            owner,
            &conversation,
            &key,
            &text,
            now,
        )
        .await?;
        sqlx::query("DELETE FROM capability_thread_alerts WHERE delivery_key=?")
            .bind(key)
            .execute(&mut **tx)
            .await
            .map_err(unavailable)?;
    }
    Ok(())
}

pub(super) async fn resolve(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    manifest: &ManifestV1,
    name: &str,
    now: i64,
) -> Result<()> {
    let source = format!("capability:{}", manifest.id.as_str());
    let firing: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM operator_alerts WHERE owner_id=? AND source=? AND name=? AND state='firing')",
    )
    .bind(owner)
    .bind(&source)
    .bind(name)
    .fetch_one(&mut **tx)
    .await
    .map_err(unavailable)?;
    if firing {
        let event = AlertEvent {
            source,
            name: name.into(),
            event_id: format!("resolved:{}", Uuid::new_v4()),
            severity: Severity::Ok,
            action_item: false,
            case_id: None,
            title: format!("{} recovered", manifest.id.as_str()),
            what: None,
            impact: None,
            action: None,
            link: None,
            occurred_at: Some(now),
            first_seen: None,
        };
        record_core_alert(tx, owner, &event, now)
            .await
            .map_err(unavailable)?;
    }
    Ok(())
}

pub(super) async fn health(tx: &mut Transaction<'_, Sqlite>, owner: &str, now: i64) -> Result<()> {
    let rows: Vec<VersionRow> = sqlx::query_as(&format!(
        "SELECT v.* FROM capability_versions v WHERE {ACTIVE} AND owner_id=?
         AND json_extract(manifest,'$.kind') IN ('watcher','hook')",
    ))
    .bind(owner)
    .fetch_all(&mut **tx)
    .await
    .map_err(unavailable)?;
    for row in rows {
        let manifest = row.manifest()?;
        let manifest = manifest.v1();
        match row.status(manifest, now)?.health {
            CapabilityHealth::Failed | CapabilityHealth::Stale => {
                let id = format!(
                    "{}:{}",
                    row.seq,
                    row.health_observed_at_ms.unwrap_or_default()
                );
                raise(
                    tx,
                    owner,
                    manifest,
                    "health_failed",
                    &id,
                    "Health probe is not passing",
                    "The latest health observation failed or is stale.",
                    false,
                    now,
                )
                .await?;
            }
            CapabilityHealth::Healthy => resolve(tx, owner, manifest, "health_failed", now).await?,
            _ => {}
        }
    }
    Ok(())
}
