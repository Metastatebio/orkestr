//! The owner's one list. All groups come from one read snapshot; a group that
//! fails is `None`, so the page never shows it as empty.
use super::{now_ms, signals, sql, unavailable, Conn, Result, Store};
use crate::ledger::{enrollment, goals::LINKED_PAUSE, query, task_wait_label::current_wait};
use crate::production_runtime::{broken_turn, cut_release::occurred_ms, not_started};
use orkestr_v2_contracts::{
    ledger::{
        BlockedOn, GoalBlocker, GoalState, RecordedCondition, ResponsibleParty, LEDGER_PAGE_MAX,
    },
    task_center::{
        ActionAlert, Blocked, BrokenRun, Finished, NeedsOwner, NotInList, NotStarted,
        OwnerQuestion, RunningChat, SignalKind, StuckChat, TaskCenterConversation, Today,
    },
    ConversationId, MessageId, OwnerId,
};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;

const ALERTS: i64 = 20;
const FINISHED: usize = 50;
const DAY_MS: i64 = 24 * 60 * 60 * 1000;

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
        let stuck = stuck(c, &me, now, &cuts, &names).await.ok();
        let running = running(c, &me, &names).await.ok();
        let not_in_list = not_in_list(c, &me).await.ok();
        let blocked = blocked(c, &me, now, &names).await.ok();
        let finished = finished(c, &me, now, &names).await.ok();
        tx.commit().await.map_err(unavailable)?;

        // One line per chat: a question goes before a message that never started,
        // that before a fault, a fault before work.
        let (needs_you, mut listed) = needs_you.unzip();
        let listed = listed.get_or_insert_with(HashSet::new);
        let not_started = not_started.map(|mut rows| {
            rows.retain(|row| !listed.contains(&row.conversation.id.0));
            rows
        });
        listed.extend((not_started.iter().flatten()).map(|row| row.conversation.id.0));
        let stuck = stuck.map(|mut rows| {
            rows.retain(|row| !listed.contains(&row.conversation.id.0));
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
            blocked,
            not_in_list,
            finished,
        })
    }
}

/// What needs the owner and what blocks the goals, for a caller that checked
/// the owner in this transaction.
pub(crate) async fn waiting(
    c: &mut Conn,
    owner: &str,
    now: i64,
) -> Result<(Option<NeedsOwner>, Option<Vec<Blocked>>)> {
    let names = names(c, owner).await?;
    let needs_you = needs_you(c, owner, now).await.ok();
    let blocked = blocked(c, owner, now, &names).await.ok();
    Ok((needs_you.map(|(needs, _)| needs), blocked))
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

/// The questions, and every chat that has one, also the chats not shown.
async fn needs_you(c: &mut Conn, owner: &str, now: i64) -> Result<(NeedsOwner, HashSet<Uuid>)> {
    // Answers given in a chat hide only optional reminders, and only required
    // questions are read here. So that slow search is left out.
    let answered = "{}";
    let first = query::first_questions(c, owner, now, answered).await?;
    let ids: Vec<_> = (first.iter().take(LEDGER_PAGE_MAX as usize))
        .map(|(id, _, _)| id)
        .collect();
    let ids = serde_json::to_string(&ids).map_err(unavailable)?;
    let mut cards = query::needs_you(c, owner, query::OLDEST_FIRST, answered, Some(&ids)).await?;
    query::attach_question_anchors(c, owner, &mut cards).await?;
    query::fit_card_bytes(&mut cards)?;
    let more: HashMap<_, _> = (first.iter())
        .map(|(id, more, _)| (id.as_str(), *more))
        .collect();
    let remaining = (first.len() - cards.len()) as u32;
    let requests = (cards.into_iter())
        .map(|item| OwnerQuestion {
            more: more
                .get(item.request.id.to_string().as_str())
                .copied()
                .unwrap_or_default(),
            item,
        })
        .collect();
    let chats = (first.iter())
        .map(|(_, _, chat)| Uuid::parse_str(chat).map_err(unavailable))
        .collect::<Result<_>>()?;
    let alerts: Vec<(String, String, Option<String>, i64)> = sqlx::query_as(&format!(
        "SELECT id,title,action,first_seen FROM operator_alerts WHERE owner_id=?1 AND {}
         ORDER BY severity='crit' DESC,last_seen DESC,id LIMIT ?2",
        crate::operator_alerts::needs_owner()
    ))
    .bind(owner)
    .bind(ALERTS)
    .fetch_all(c)
    .await
    .map_err(unavailable)?;
    let needs = NeedsOwner {
        requests,
        remaining,
        alerts: alerts
            .into_iter()
            .map(|(id, title, action, since_ms)| ActionAlert {
                id,
                title,
                action,
                since_ms,
            })
            .collect(),
    };
    Ok((needs, chats))
}

/// What blocks each active goal, and what goals and tasks wait for. Each blocker, wait and
/// condition is its own row: nothing says that two of them are the same. A wait past its date is in `stuck`.
async fn blocked(
    c: &mut Conn,
    owner: &str,
    now: i64,
    names: &HashMap<Uuid, String>,
) -> Result<Vec<Blocked>> {
    let goals: Vec<(String, String)> = sqlx::query_as(&format!(
        "SELECT g.conversation_id,g.state
         FROM ledger_goals g JOIN ledger_enrollments USING(owner_id,conversation_id)
         WHERE g.owner_id=? AND json_extract(g.state,'$.status')='active'
           AND json_array_length(g.state,'$.blockers')>0 AND NOT ({LINKED_PAUSE})"
    ))
    .bind(owner)
    .fetch_all(&mut *c)
    .await
    .map_err(unavailable)?;
    let mut rows = Vec::new();
    for (id, state) in goals {
        let id = Uuid::parse_str(&id).map_err(unavailable)?;
        let Some(name) = names.get(&id) else { continue };
        let state: GoalState = serde_json::from_str(&state).map_err(unavailable)?;
        for blocker in state.blockers {
            let (on, since_ms) = match &blocker {
                GoalBlocker::Named(note) => (note.on(), note.since_ms),
                GoalBlocker::Legacy(_) => (None, None),
            };
            rows.push(Blocked {
                conversation: conversation(id, name),
                title: state.title.clone(),
                text: blocker.text().to_owned(),
                checked_ms: state.blockers_checked_ms.filter(|_| on.is_some()),
                on,
                since_ms,
                until_ms: None,
            });
        }
    }
    let waits: Vec<(String, String, String, i64, i64, Option<i64>)> = sqlx::query_as(concat!(
        "SELECT t.conversation_id,t.title,w.description,w.created_ms,w.updated_ms,w.until_ms
         FROM ledger_dependencies w JOIN ledger_tasks t ON t.id=w.task_id AND t.owner_id=w.owner_id
         JOIN ledger_enrollments n ON n.owner_id=t.owner_id AND n.conversation_id=t.conversation_id
         WHERE w.owner_id=?1 AND w.state='waiting'
           AND t.lifecycle IN ('active','planned') AND t.control<>'paused' AND t.created_by<>'system'
           AND (w.until_ms IS NULL OR w.until_ms>?2) AND ",
        current_wait!()
    ))
    .bind(owner)
    .bind(now)
    .fetch_all(&mut *c)
    .await
    .map_err(unavailable)?;
    for (id, title, text, since_ms, updated_ms, until_ms) in waits {
        let id = Uuid::parse_str(&id).map_err(unavailable)?;
        let Some(name) = names.get(&id) else { continue };
        rows.push(Blocked {
            conversation: conversation(id, name),
            title,
            text,
            on: None,
            since_ms: Some(since_ms),
            until_ms,
            checked_ms: Some(updated_ms),
        });
    }
    // What the chat recorded as the conditions of a wait, and who must act on each.
    let recorded: Vec<(String, String, String, Option<i64>)> = sqlx::query_as(&format!(
        "SELECT f.conversation_id,f.title,j.value,f.at FROM (
           SELECT w.owner_id,w.conversation_id,t.title,w.fields,(SELECT max(e.occurred_ms) FROM ledger_events e
               WHERE e.owner_id=w.owner_id AND e.entity='task' AND e.entity_id=w.task_id
                 AND e.event='work.fields.update') AS at
           FROM ledger_work_fields w JOIN ledger_tasks t ON t.id=w.task_id AND t.owner_id=w.owner_id
           WHERE t.lifecycle IN ('active','planned') AND t.control<>'paused'
           UNION ALL
           SELECT w.owner_id,w.conversation_id,json_extract(g.state,'$.title'),w.fields,
             (SELECT max(e.occurred_ms) FROM ledger_goal_events e
               WHERE e.owner_id=w.owner_id AND e.goal_id=w.goal_id AND e.event='work.fields.update')
           FROM ledger_work_fields w JOIN ledger_goals g ON g.id=w.goal_id AND g.owner_id=w.owner_id
           WHERE json_extract(g.state,'$.status')='active' AND NOT ({LINKED_PAUSE})) f
         JOIN ledger_enrollments USING(owner_id,conversation_id), json_each(f.fields,'$.wait.conditions') j
         WHERE f.owner_id=? AND json_extract(f.fields,'$.wait.kind')='conditions'"
    ))
    .bind(owner)
    .fetch_all(c)
    .await
    .map_err(unavailable)?;
    for (id, title, condition, at) in recorded {
        let id = Uuid::parse_str(&id).map_err(unavailable)?;
        let Some(name) = names.get(&id) else { continue };
        let condition: RecordedCondition = serde_json::from_str(&condition).map_err(unavailable)?;
        rows.push(Blocked {
            conversation: conversation(id, name),
            title,
            text: condition.condition,
            on: match condition.actor {
                ResponsibleParty::Owner => Some(BlockedOn::Owner),
                ResponsibleParty::Agent { conversation_id }
                | ResponsibleParty::Thread { conversation_id } => {
                    names.get(&conversation_id.0).cloned().map(BlockedOn::Chat)
                }
                ResponsibleParty::External { label } => Some(BlockedOn::Person(label)),
                ResponsibleParty::Unknown => None,
            },
            since_ms: at,
            until_ms: None,
            checked_ms: at,
        });
    }
    rows.sort_by(|a, b| (a.since_ms, &a.text).cmp(&(b.since_ms, &b.text)));
    Ok(rows)
}

async fn not_in_list(c: &mut Conn, owner: &str) -> Result<Vec<NotInList>> {
    let rows = enrollment::outside(c, owner, None).await?.into_iter();
    rows.map(|(id, name, opted_out)| {
        let id = Uuid::parse_str(&id).map_err(unavailable)?;
        Ok(NotInList {
            conversation: conversation(id, &name),
            opted_out,
        })
    })
    .collect()
}

/// What chats finished in the last 24 hours. Core's own tasks are left out.
async fn finished(
    c: &mut Conn,
    owner: &str,
    now: i64,
    names: &HashMap<Uuid, String>,
) -> Result<Vec<Finished>> {
    // `updated_ms` is never older than the completion and has an index.
    let rows: Vec<(String, String, i64)> = sqlx::query_as(
        "SELECT conversation_id,title,json_extract(completion,'$.completed_ms') AS done
         FROM ledger_tasks
         WHERE owner_id=?1 AND lifecycle='completed' AND created_by<>'system'
           AND updated_ms>?2 AND done>?2 ORDER BY done DESC,id",
    )
    .bind(owner)
    .bind(now - DAY_MS)
    .fetch_all(c)
    .await
    .map_err(unavailable)?;
    let mut finished = Vec::new();
    for (id, title, finished_ms) in rows {
        let id = Uuid::parse_str(&id).map_err(unavailable)?;
        let Some(name) = names.get(&id) else { continue };
        finished.push(Finished {
            conversation: conversation(id, name),
            title,
            finished_ms,
        });
        if finished.len() == FINISHED {
            break;
        }
    }
    Ok(finished)
}

/// The first fault of each chat. A turn that broke goes first: the owner can start it again.
async fn stuck(
    c: &mut Conn,
    owner: &str,
    now: i64,
    cuts: &str,
    names: &HashMap<Uuid, String>,
) -> Result<Vec<StuckChat>> {
    let left_out: HashSet<String> = (enrollment::outside(c, owner, None).await?.into_iter())
        .map(|(id, _, _)| id)
        .collect();
    let turns = broken_turn::broken_turns(c, owner, now, None)
        .await
        .map_err(unavailable)?;
    let runs = turns.iter().map(|turn| turn.run_id.to_string()).collect();
    let signals = signals::stuck(c, owner, now, cuts, &runs).await?;
    let mut rows: Vec<StuckChat> = (signals.into_iter())
        .filter_map(|(id, (kind, since_ms, more))| {
            Some(StuckChat {
                conversation: conversation(id, names.get(&id)?),
                kind,
                since_ms,
                more,
                broken: None,
            })
        })
        .collect();
    for turn in turns {
        let id = Uuid::parse_str(&turn.conversation_id).map_err(unavailable)?;
        let Some(name) = names.get(&id) else { continue };
        if left_out.contains(&turn.conversation_id) {
            continue;
        }
        let other = rows.iter().position(|row| row.conversation.id.0 == id);
        let more = other.map_or(0, |at| rows.swap_remove(at).more + 1);
        rows.push(StuckChat {
            conversation: conversation(id, name),
            kind: SignalKind::ExecutionFailed,
            since_ms: turn.at_ms,
            more,
            broken: Some(BrokenRun {
                run_id: turn.run_id,
                cause: turn.cause,
                paused: turn.paused,
                can_start: turn.can_start,
            }),
        });
    }
    Ok(rows)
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
            can_start: input.can_start,
            can_drop: input.can_drop,
            attempt: input.attempt,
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
