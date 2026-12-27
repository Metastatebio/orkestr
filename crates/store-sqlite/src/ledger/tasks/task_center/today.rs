//! The owner's one list. All groups come from one read snapshot; a group that
//! fails is `None`, so the page never shows it as empty.
use super::{now_ms, signals, sql, unavailable, Conn, Result, Store};
use crate::ledger::{enrollment, needs_you_chat, query};
use crate::production_runtime::{cut_release::occurred_ms, not_started};
use orkestr_v2_contracts::{
    task_center::{
        ActionAlert, NeedsOwner, NotInList, NotStarted, RunningChat, StuckChat,
        TaskCenterConversation, Today,
    },
    ConversationId, MessageId, OwnerId,
};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

const ALERTS: i64 = 20;

impl Store {
    pub async fn today(&self, credential: &str, owner: &OwnerId, cuts: &[String]) -> Result<Today> {
        let mut tx = self
            .ledger_session_scope(credential, owner, false, true)
            .await?;
        let c: &mut Conn = &mut tx;
        let (me, now, cuts) = (owner.to_string(), now_ms(), signals::cut_json(cuts)?);
        let names = names(c, &me).await?;
        let needs_you = needs_you(c, &me, now).await.ok();
        let not_started = not_started(c, &me, now, &names).await.ok();
        let stuck = signals::stuck(c, &me, now, &cuts).await.ok();
        let running = running(c, &me, &names).await.ok();
        let not_in_list = not_in_list(c, &me).await.ok();
        tx.commit().await.map_err(unavailable)?;

        // One line per chat: a question goes before a message that never started,
        // that before a fault, a fault before work.
        let mut listed: HashSet<Uuid> = needs_you
            .iter()
            .flat_map(|group| &group.requests)
            .map(|item| item.request.conversation_id)
            .collect();
        let not_started = not_started.map(|mut rows| {
            rows.retain(|row| !listed.contains(&row.conversation.id.0));
            rows
        });
        listed.extend((not_started.iter().flatten()).map(|row| row.conversation.id.0));
        let stuck = stuck.map(|chats| {
            let mut rows: Vec<_> = chats
                .into_iter()
                .filter(|(id, _)| !listed.contains(id))
                .filter_map(|(id, (kind, since_ms, more))| {
                    Some(StuckChat {
                        conversation: conversation(id, names.get(&id)?),
                        kind,
                        since_ms,
                        more,
                    })
                })
                .collect();
            rows.sort_by_key(|row| (row.since_ms, row.conversation.id.0));
            rows
        });
        listed.extend(stuck.iter().flatten().map(|row| row.conversation.id.0));
        Ok(Today {
            read_ms: now,
            needs_you,
            not_started,
            stuck,
            running: running.map(|mut rows| {
                rows.retain(|row| !listed.contains(&row.conversation.id.0));
                rows
            }),
            not_in_list,
        })
    }
}

fn conversation(id: Uuid, name: &str) -> TaskCenterConversation {
    TaskCenterConversation {
        id: ConversationId(id),
        title: Some(name.to_owned()),
    }
}

/// Every chat that is neither archived nor restricted.
async fn names(c: &mut Conn, owner: &str) -> Result<HashMap<Uuid, String>> {
    let rows: Vec<(String, String)> = sqlx::query_as(&sql::visible(
        "SELECT v.conversation_id,v.name FROM visible v WHERE NOT EXISTS(
           SELECT 1 FROM restricted_threads r
           WHERE r.owner_id=?1 AND r.conversation_id=v.conversation_id AND r.enabled=1)",
    ))
    .bind(owner)
    .fetch_all(c)
    .await
    .map_err(unavailable)?;
    rows.into_iter()
        .map(|(id, name)| Ok((Uuid::parse_str(&id).map_err(unavailable)?, name)))
        .collect()
}

async fn needs_you(c: &mut Conn, owner: &str, now: i64) -> Result<NeedsOwner> {
    let answered = needs_you_chat::answered(c, owner, None).await?;
    let mut requests = query::needs_you(c, owner, query::OLDEST_FIRST, &answered).await?;
    requests.retain(|item| item.requires_owner(now));
    query::attach_question_anchors(c, owner, &mut requests).await?;
    query::fit_card_bytes(&mut requests)?;
    let alerts: Vec<(String, String, Option<String>, i64)> = sqlx::query_as(
        "SELECT id,title,action,first_seen FROM operator_alerts
         WHERE owner_id=?1 AND state='firing' AND action_item=1 AND severity IN ('warn','crit')
           AND substr(source,1,6)<>'inbox:'
         ORDER BY severity='crit' DESC,last_seen DESC,id LIMIT ?2",
    )
    .bind(owner)
    .bind(ALERTS)
    .fetch_all(c)
    .await
    .map_err(unavailable)?;
    Ok(NeedsOwner {
        requests,
        alerts: alerts
            .into_iter()
            .map(|(id, title, action, since_ms)| ActionAlert {
                id,
                title,
                action,
                since_ms,
            })
            .collect(),
    })
}

async fn not_in_list(c: &mut Conn, owner: &str) -> Result<Vec<NotInList>> {
    let rows = enrollment::outside(c, owner).await?.into_iter();
    rows.map(|(id, name, opted_out)| {
        let id = Uuid::parse_str(&id).map_err(unavailable)?;
        Ok(NotInList {
            conversation: conversation(id, &name),
            opted_out,
        })
    })
    .collect()
}

/// The oldest message of each chat that never started, and how many more.
async fn not_started(
    c: &mut Conn,
    owner: &str,
    now: i64,
    names: &HashMap<Uuid, String>,
) -> Result<Vec<NotStarted>> {
    let inputs = not_started::not_started(c, owner, now)
        .await
        .map_err(unavailable)?;
    let mut rows: Vec<NotStarted> = Vec::new();
    for input in inputs {
        let id = Uuid::parse_str(&input.conversation_id).map_err(unavailable)?;
        let Some(name) = names.get(&id) else { continue };
        if let Some(first) = rows.iter_mut().find(|row| row.conversation.id.0 == id) {
            first.more += 1;
            continue;
        }
        rows.push(NotStarted {
            conversation: conversation(id, name),
            message_id: MessageId(Uuid::parse_str(&input.message_id).map_err(unavailable)?),
            text: input.text,
            since_ms: input.since_ms,
            can_start: !input.held,
            more: 0,
        });
    }
    Ok(rows)
}

/// Chat, start, waiting for room, and the linked task with its next step.
type Live = (String, i64, bool, Option<String>, Option<String>);

/// Live runs, and accepted work that still waits for a window.
async fn running(
    c: &mut Conn,
    owner: &str,
    names: &HashMap<Uuid, String>,
) -> Result<Vec<RunningChat>> {
    let rows: Vec<Live> = sqlx::query_as(&format!(
        "WITH live AS (
               SELECT r.conversation_id,{started} AS since,0 AS waiting,r.id AS run_id
               FROM production_runs r INDEXED BY production_occupied_session
               JOIN events e ON e.id=r.event_id
               WHERE r.owner_id=?1 AND r.state NOT IN ('cancelled','succeeded')
                 AND r.state IN ('starting','running','awaiting_acceptance','cancel_requested')
               UNION ALL
               SELECT q.conversation_id,q.queued_at_ms,1,NULL
               FROM execution_window_queue q INDEXED BY execution_window_queue_pending
               JOIN reasoning_inbox i ON i.event_id=q.event_id AND i.state='queued'
               WHERE q.owner_id=?1 AND q.state='queued'
                 AND NOT EXISTS(SELECT 1 FROM ordinary_input_holds h WHERE h.event_id=q.event_id)
             ), first AS (
               SELECT *,row_number() OVER (
                 PARTITION BY conversation_id ORDER BY waiting,since,run_id) AS position
               FROM live
             )
             SELECT f.conversation_id,f.since,f.waiting,t.title,t.next_step
             FROM first f LEFT JOIN ledger_tasks t ON t.owner_id=?1
               AND t.id=(SELECT l.task_id FROM ledger_task_runs l
                 WHERE l.run_id=f.run_id AND l.owner_id=?1 LIMIT 1)
             WHERE f.position=1 ORDER BY f.waiting,f.since,f.conversation_id",
        started = occurred_ms("e")
    ))
    .bind(owner)
    .fetch_all(c)
    .await
    .map_err(unavailable)?;
    rows.into_iter()
        .filter_map(|(id, since_ms, waiting_for_room, task, next_step)| {
            let id = match Uuid::parse_str(&id) {
                Ok(id) => id,
                Err(error) => return Some(Err(unavailable(error))),
            };
            Some(Ok(RunningChat {
                conversation: conversation(id, names.get(&id)?),
                since_ms,
                waiting_for_room,
                task,
                next_step: next_step.filter(|next| !next.trim().is_empty()),
            }))
        })
        .collect()
}

#[cfg(test)]
#[path = "tests_today.rs"]
mod tests;
