use super::*;
use crate::operator_alerts::record_core_alert;
use orkestr_v2_application::runtime::RuntimeStoreError;
use orkestr_v2_contracts::operator_alerts::{AlertEvent, Severity};
use orkestr_v2_contracts::MessageInput;
use sqlx::Acquire;

pub(crate) const INPUT_PREFIX: &str = "cap-alert:";

#[derive(Clone, Copy)]
pub(in crate::capability_registry) struct Incident<'a> {
    pub name: &'static str,
    pub id: &'a str,
    pub summary: &'static str,
    pub detail: &'static str,
    pub urgent: bool,
}

pub(in crate::capability_registry) async fn bind_route(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    row: &VersionRow,
    manifest: &ManifestV1,
) -> Result<()> {
    // Persist the reviewed destination. Alias changes cannot retarget an
    // activation or a queued post. Ambiguous and archived routes use fallback.
    let route: Option<String> = sqlx::query_scalar(
        "WITH links AS (
           SELECT source_thread_id AS thread,conversation_id FROM conversation_lineage WHERE owner_id=?1
           UNION
           SELECT source_thread_id,conversation_id FROM archived_history_sources WHERE owner_id=?1
           UNION
           SELECT v1_thread_id,conversation_id FROM whatsapp_chat_provisions WHERE owner_id=?1 AND archived=0
         )
         SELECT c.id FROM conversations c WHERE c.owner_id=?1 AND c.id=coalesce(
           (SELECT id FROM conversations WHERE owner_id=?1 AND id=?2),
           (SELECT min(conversation_id) FROM links WHERE thread=?2 HAVING count(*)=1))
         AND NOT EXISTS(SELECT 1 FROM whatsapp_chat_provisions w
           WHERE w.owner_id=?1 AND w.conversation_id=c.id AND w.archived=1)",
    )
    .bind(owner)
    .bind(&manifest.owner.thread.as_str()["thread:".len()..])
    .fetch_optional(&mut **tx)
    .await
    .map_err(unavailable)?;
    let route = route.filter(|id| {
        row.required_tier >= ReviewTier::T1 as i64
            || row.proposing_conversation_id.as_ref() == Some(id)
    });
    sqlx::query("INSERT INTO capability_alert_routes(capability_seq,conversation_id) VALUES(?,?) ON CONFLICT DO NOTHING")
        .bind(row.seq)
        .bind(route)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
    Ok(())
}

pub(in crate::capability_registry) async fn observe(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    seq: i64,
    manifest: &ManifestV1,
    incident: Incident<'_>,
    live: bool,
    now: i64,
) -> Result<()> {
    raise(tx, owner, seq, manifest, incident, true, now).await?;
    if live {
        raise(tx, owner, seq, manifest, incident, false, now).await?;
    }
    Ok(())
}

fn severity_rank(severity: &str) -> u8 {
    match severity {
        "crit" => 3,
        "warn" => 2,
        "info" => 1,
        _ => 0,
    }
}

pub(in crate::capability_registry) async fn raise(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    seq: i64,
    manifest: &ManifestV1,
    incident: Incident<'_>,
    shadow: bool,
    now: i64,
) -> Result<()> {
    let urgent = incident.urgent || manifest.alert_route.default == Severity::Crit;
    let severity = match (urgent, manifest.alert_route.default) {
        (true, Severity::Info | Severity::Ok) => Severity::Warn,
        (false, Severity::Ok) => Severity::Info,
        (_, severity) => severity,
    };
    if shadow {
        sqlx::query(
            "INSERT INTO capability_shadow_alerts(capability_seq,name,event_id,severity,at_ms)
             VALUES(?,?,?,?,?) ON CONFLICT DO NOTHING",
        )
        .bind(seq)
        .bind(incident.name)
        .bind(incident.id)
        .bind(severity.as_str())
        .bind(now)
        .execute(&mut **tx)
        .await
        .map_err(unavailable)?;
        return Ok(());
    }

    let mut event = AlertEvent {
        source: format!("capability:{}", manifest.id.as_str()),
        name: incident.name.into(),
        event_id: incident.id.into(),
        severity,
        action_item: urgent,
        case_id: None,
        title: format!("{} · {}", manifest.id.as_str(), incident.summary),
        what: Some(incident.detail.into()),
        impact: None,
        action: None,
        link: None,
        occurred_at: Some(now),
        first_seen: None,
        chat: None,
        name_only: false,
    };
    let previous: Option<(String, bool, String, Option<String>)> = sqlx::query_as(
        "SELECT severity,action_item,title,what FROM operator_alerts
         WHERE owner_id=? AND source=? AND name=? AND state='firing'",
    )
    .bind(owner)
    .bind(&event.source)
    .bind(&event.name)
    .fetch_optional(&mut **tx)
    .await
    .map_err(unavailable)?;
    let notify = urgent
        && previous
            .as_ref()
            .is_none_or(|(old_severity, old_action, old_title, _)| {
                !old_action
                    || severity_rank(severity.as_str()) > severity_rank(old_severity)
                    || old_title != &event.title
            });
    // A routine repeat must not replace the material state of an urgent case.
    let mut repeat = event.clone();
    if let Some((_, true, title, what)) = previous.filter(|_| !notify) {
        event.action_item = true;
        event.title = title;
        event.what = what;
    }
    if !record_core_alert(tx, owner, &event, now)
        .await
        .map_err(unavailable)?
    {
        return Ok(());
    }
    if notify {
        let key = crate::digest(&format!(
            "{owner}/{}:{}:{}",
            event.source, event.name, event.event_id
        ));
        let conversation: Option<String> = sqlx::query_scalar(
            "SELECT conversation_id FROM capability_alert_routes WHERE capability_seq=?",
        )
        .bind(seq)
        .fetch_optional(&mut **tx)
        .await
        .map_err(unavailable)?
        .flatten();
        let delivery_key = format!("{INPUT_PREFIX}{key}");
        if let Some(conversation) = conversation {
            sqlx::query(
                "INSERT INTO capability_thread_alerts(delivery_key,owner_id,capability_seq,conversation_id,event_name,severity,text,at_ms)
                 VALUES(?,?,?,?,?,?,?,?) ON CONFLICT(delivery_key) DO NOTHING",
            )
            .bind(delivery_key)
            .bind(owner)
            .bind(seq)
            .bind(conversation)
            .bind(&event.name)
            .bind(severity.as_str())
            .bind(format!("{}\n{}", event.title, incident.detail))
            .bind(now)
            .execute(&mut **tx)
            .await
            .map_err(unavailable)?;
        } else {
            event.event_id = delivery_key;
            fallback(tx, owner, event, now).await?;
        }
    } else if event.action_item {
        repeat.name.push_str("_repeat");
        repeat.action_item = false;
        record_core_alert(tx, owner, &repeat, now)
            .await
            .map_err(unavailable)?;
    }
    Ok(())
}

pub(in crate::capability_registry) async fn dispatch(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    now: i64,
    qualified: &str,
) -> Result<Vec<ConversationId>> {
    #[derive(FromRow)]
    struct Delivery {
        delivery_key: String,
        text: String,
        conversation_id: Option<String>,
        event_name: String,
        severity: String,
        capability_id: String,
    }
    let deliveries: Vec<Delivery> = sqlx::query_as(&format!(
        "SELECT a.delivery_key,a.text,c.id AS conversation_id,a.event_name,a.severity,v.capability_id
         FROM capability_thread_alerts a JOIN capability_versions v ON v.seq=a.capability_seq
         {QUALIFIED}
         LEFT JOIN conversations c ON c.owner_id=a.owner_id AND c.id=a.conversation_id
           AND NOT {}
         WHERE a.owner_id=?2 ORDER BY a.at_ms,a.delivery_key LIMIT ?3",
        crate::conversation::archive::archived_sql("c.owner_id", "c.id")
    ))
    .bind(qualified)
    .bind(owner)
    .bind(BATCH)
    .fetch_all(&mut **tx)
    .await
    .map_err(unavailable)?;
    let mut wake = Vec::new();
    for delivery in deliveries {
        let Delivery {
            delivery_key,
            text,
            conversation_id,
            event_name,
            severity,
            capability_id,
        } = delivery;
        if let Some(conversation) = conversation_id {
            let mut item = tx.begin().await.map_err(unavailable)?;
            let created = crate::conversation_posts::insert_core_alert_post(
                &mut item,
                owner,
                &conversation,
                &delivery_key,
                &text,
                now,
            )
            .await?;
            if created {
                let conversation = ConversationId(parsed_uuid(&conversation)?);
                let owner = OwnerId(parsed_uuid(owner)?);
                let input = MessageInput {
                    client_message_id: delivery_key.clone(),
                    text: format!("Core capability alert for this thread.\n\n{text}"),
                };
                let admission =
                    crate::intake::admit_in_transaction(&mut item, &owner, &conversation, &input)
                        .await
                        .map_err(unavailable)?;
                if admission.duplicate {
                    return Err(ResourceError::Conflict("capability_alert_input_exists"));
                }
                let receipt = admission.receipt;
                let window_key = format!("cap-alert-window:{}", receipt.event_id.0);
                let enqueued = crate::production_runtime::enqueue_trusted_intent(
                    &mut item,
                    &owner,
                    &conversation,
                    receipt.message_id,
                    receipt.event_id,
                    &delivery_key,
                    window_key,
                )
                .await;
                if matches!(enqueued, Err(RuntimeStoreError::Busy)) {
                    item.rollback().await.map_err(unavailable)?;
                    break;
                }
                enqueued.map_err(unavailable)?;
                wake.push(conversation);
            }
            item.commit().await.map_err(unavailable)?;
        } else {
            let mut lines = text.lines();
            let title = lines.next().unwrap_or_default();
            let event = AlertEvent {
                source: format!("capability:{capability_id}"),
                name: event_name,
                event_id: delivery_key.clone(),
                severity: parse_text(&severity)?,
                action_item: false,
                case_id: None,
                title: title.into(),
                what: lines.next().map(str::to_owned),
                impact: None,
                action: None,
                link: None,
                occurred_at: Some(now),
                first_seen: None,
                chat: None,
                name_only: false,
            };
            fallback(tx, owner, event, now).await?;
        }
        sqlx::query("DELETE FROM capability_thread_alerts WHERE delivery_key=?")
            .bind(delivery_key)
            .execute(&mut **tx)
            .await
            .map_err(unavailable)?;
    }
    Ok(wake)
}

async fn fallback(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    mut event: AlertEvent,
    now: i64,
) -> Result<()> {
    event.name.push_str("_route_fallback");
    event.action_item = false;
    record_core_alert(tx, owner, &event, now)
        .await
        .map_err(unavailable)?;
    let operator = AlertEvent {
        name: "alert_route_unavailable".into(),
        title: format!(
            "{} · Owner thread unavailable",
            event.source.trim_start_matches("capability:")
        ),
        what: Some("Core put the alert in the owner digest.".into()),
        action_item: true,
        ..event
    };
    record_core_alert(tx, owner, &operator, now)
        .await
        .map_err(unavailable)?;
    Ok(())
}

pub(in crate::capability_registry) async fn resolve(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    manifest: &ManifestV1,
    name: &str,
    now: i64,
) -> Result<()> {
    let source = format!("capability:{}", manifest.id.as_str());
    for name in [
        name.to_owned(),
        format!("{name}_repeat"),
        format!("{name}_route_fallback"),
    ] {
        let firing: bool = sqlx::query_scalar(
            "SELECT EXISTS(SELECT 1 FROM operator_alerts WHERE owner_id=? AND source=? AND name=? AND state='firing')",
        )
        .bind(owner)
        .bind(&source)
        .bind(&name)
        .fetch_one(&mut **tx)
        .await
        .map_err(unavailable)?;
        if firing {
            let event = AlertEvent {
                source: source.clone(),
                name,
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
                chat: None,
                name_only: false,
            };
            record_core_alert(tx, owner, &event, now)
                .await
                .map_err(unavailable)?;
        }
    }
    Ok(())
}

pub(in crate::capability_registry) async fn health(
    tx: &mut Transaction<'_, Sqlite>,
    owner: &str,
    now: i64,
    shadow: bool,
    qualified: &str,
) -> Result<()> {
    let rows: Vec<VersionRow> = sqlx::query_as(&format!(
        "SELECT v.* FROM capability_versions v {OPTIONAL_QUALIFIED}
         WHERE {ACTIVE} AND owner_id=?2 AND (?3 OR q.key IS NOT NULL)
         AND health_valid_until_ms<=?4 AND health_ok=1",
    ))
    .bind(qualified)
    .bind(owner)
    .bind(shadow)
    .bind(now)
    .fetch_all(&mut **tx)
    .await
    .map_err(unavailable)?;
    for row in rows {
        let manifest = row.manifest()?;
        let id = format!(
            "stale:{}:{}",
            row.seq,
            row.health_observed_at_ms.unwrap_or_default()
        );
        raise(
            tx,
            owner,
            row.seq,
            manifest.v1(),
            Incident {
                name: "health_failed",
                id: &id,
                summary: "Health probe is not passing",
                detail: "The latest health observation is stale.",
                urgent: false,
            },
            shadow,
            now,
        )
        .await?;
    }
    Ok(())
}
